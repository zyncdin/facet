use facet_core::{AccessMode, AnchorUri, FacetError, StructuralHash};
use globset::{Glob, GlobSet, GlobSetBuilder};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::path::{Component, Path, PathBuf};

use crate::config::FacetConfig;

type HmacSha256 = Hmac<Sha256>;

/// Result of evaluating an anchor against [`PolicyEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluation {
    pub access_mode: AccessMode,
    pub matched_rule: Option<String>,
}

/// Deterministic, fail-closed access policy evaluator and cryptographic anchor sealer.
#[derive(Debug, Clone)]
pub struct PolicyEngine {
    config: FacetConfig,
    ignore_globs: GlobSet,
    forbidden_allow: GlobSet,
    forbidden_deny: GlobSet,
    readonly_policy: GlobSet,
    generated_readonly: GlobSet,
    additive_only: GlobSet,
    qa_scripts: GlobSet,
    hmac_secret: [u8; 32],
}

impl PolicyEngine {
    /// Compiles glob patterns from `config` into fast automata.
    pub fn new(config: FacetConfig) -> Result<Self, FacetError> {
        let mut f_deny = GlobSetBuilder::new();
        let mut f_allow = GlobSetBuilder::new();
        for pat in &config.policy.forbidden {
            let (builder, glob) = match pat.strip_prefix('!') {
                Some(neg) => (&mut f_allow, neg),
                None => (&mut f_deny, pat.as_str()),
            };
            add_glob(builder, glob)?;
            // Like `.gitignore`, a pattern with no `/` names a file at any depth, so `.env`
            // also covers `apps/web/.env` instead of only the repository root.
            if !glob.contains('/') {
                add_glob(builder, &format!("**/{glob}"))?;
            }
        }

        let ignore_globs = build_globset(&config.workspace.ignore)?;
        let readonly_policy = build_globset(&config.policy.readonly_policy)?;
        let generated_readonly = build_globset(&config.workspace.generated_readonly)?;
        let additive_only = build_globset(&config.policy.additive_only)?;
        let qa_scripts = build_globset(&config.verify.qa_scripts)?;

        // Per-process key for `seal_anchor`. Nothing in the engine seals anchors yet (see
        // `policy.seal_anchors_hmac`), and this key is not a secret: it must be replaced by
        // real key material before sealing is relied on.
        let seed = format!(
            "facet-policy:{}:{:?}",
            config.workspace.name,
            std::time::SystemTime::now()
        );
        let hmac_secret = *blake3::hash(seed.as_bytes()).as_bytes();

        Ok(Self {
            config,
            ignore_globs,
            forbidden_allow: f_allow.build().map_err(glob_err)?,
            forbidden_deny: f_deny.build().map_err(glob_err)?,
            readonly_policy,
            generated_readonly,
            additive_only,
            qa_scripts,
            hmac_secret,
        })
    }

    #[must_use]
    pub fn config(&self) -> &FacetConfig {
        &self.config
    }

    /// Evaluates whether a workspace-relative path matches `workspace.ignore` globs.
    #[must_use]
    pub fn is_path_ignored(&self, rel_path: &str) -> bool {
        let normalized = rel_path.replace('\\', "/");
        self.ignore_globs.is_match(&normalized)
            || self.ignore_globs.is_match(format!("{normalized}/"))
    }

    /// Evaluates whether a workspace-relative path is `[forbidden]`.
    #[must_use]
    pub fn is_path_forbidden(&self, rel_path: &str) -> bool {
        let normalized = rel_path.replace('\\', "/");
        if self.forbidden_allow.is_match(&normalized) {
            return false;
        }
        self.forbidden_deny.is_match(&normalized)
    }

    /// Whether `rel_path` is one of the project's QA scripts (`verify.qa_scripts`): a program
    /// that checks the project as a whole. A test file (`*.test.*`, `*.spec.*`) is never one,
    /// whatever the globs say: it belongs to its test runner.
    #[must_use]
    pub fn is_qa_script(&self, rel_path: &str) -> bool {
        let normalized = rel_path.replace('\\', "/");
        let name = normalized.rsplit('/').next().unwrap_or(&normalized);
        let lower = name.to_ascii_lowercase();
        if lower.contains(".test.") || lower.contains(".spec.") {
            return false;
        }
        self.qa_scripts.is_match(&normalized)
    }

    /// Computes effective [`AccessMode`] using strictest-wins precedence for `(anchor, role, requested)`.
    #[must_use]
    pub fn evaluate_anchor(
        &self,
        anchor: &AnchorUri,
        agent_role: Option<&str>,
        requested_mode: AccessMode,
    ) -> PolicyEvaluation {
        let path = anchor.path();
        let uri_str = anchor.to_string();
        let path_with_sel = format!("{path}#{}", anchor.selector());

        if self.is_path_forbidden(path) {
            return PolicyEvaluation {
                access_mode: AccessMode::Forbidden,
                matched_rule: Some("policy.forbidden".to_owned()),
            };
        }

        let role_cfg = agent_role.and_then(|r| self.config.roles.get(r));

        // Role `writable_only` allowlist restricts all other paths to ReadonlyBoundary.
        if let Some(role) = role_cfg {
            if !role.writable_only.is_empty() {
                let allowed = role.writable_only.iter().any(|pat| {
                    Glob::new(pat)
                        .ok()
                        .map(|g| g.compile_matcher().is_match(path))
                        .unwrap_or(false)
                });
                if !allowed {
                    return PolicyEvaluation {
                        access_mode: requested_mode.strictest(AccessMode::ReadonlyBoundary),
                        matched_rule: Some("role.writable_only".to_owned()),
                    };
                }
            }
        }

        let mut mode = requested_mode;
        let mut rule = None;

        // Check readonly:policy rules (unless explicitly elevated by role.allow_policy_edit).
        let matches_ro_policy = self.readonly_policy.is_match(&path_with_sel)
            || self.readonly_policy.is_match(path)
            || self.readonly_policy.is_match(&uri_str);
        if matches_ro_policy {
            let role_elevated = role_cfg.is_some_and(|role| {
                role.allow_policy_edit.iter().any(|pat| {
                    Glob::new(pat)
                        .ok()
                        .map(|g| {
                            let m = g.compile_matcher();
                            m.is_match(&path_with_sel) || m.is_match(path) || m.is_match(&uri_str)
                        })
                        .unwrap_or(false)
                })
            });
            if !role_elevated {
                mode = mode.strictest(AccessMode::ReadonlyPolicy);
                rule = Some("policy.readonly_policy".to_owned());
            }
        }

        // External read-only reference roots (`@ext/<alias>/...`) are fail-closed ReadonlyBoundary.
        if let Some(after_ext) = path.strip_prefix("@ext/") {
            let alias = after_ext.split('/').next().unwrap_or("");
            let is_ro = self
                .config
                .workspace
                .extra_roots
                .iter()
                .find(|r| r.alias == alias)
                .is_none_or(|r| r.readonly);
            if is_ro {
                mode = mode.strictest(AccessMode::ReadonlyBoundary);
                if rule.is_none() {
                    rule = Some("workspace.extra_roots.readonly".to_owned());
                }
            }
        }

        // Check generated read-only files.
        if self.generated_readonly.is_match(path) {
            mode = mode.strictest(AccessMode::ReadonlyBoundary);
            if rule.is_none() {
                rule = Some("workspace.generated_readonly".to_owned());
            }
        }

        // Check append-only additive paths (e.g., SQL migration folders).
        if self.additive_only.is_match(path) || self.additive_only.is_match(format!("{path}/")) {
            mode = mode.strictest(AccessMode::WritableAdditive);
            if rule.is_none() {
                rule = Some("policy.additive_only".to_owned());
            }
        }

        PolicyEvaluation {
            access_mode: mode,
            matched_rule: rule,
        }
    }

    /// Validates that a mutation is allowed for `effective_mode`.
    pub fn enforce_writable(
        &self,
        anchor: &AnchorUri,
        effective_mode: AccessMode,
        agent_role: Option<&str>,
    ) -> Result<(), FacetError> {
        if effective_mode.is_writable() {
            Ok(())
        } else {
            Err(FacetError::PolicyViolation {
                anchor: anchor.to_string(),
                mode: effective_mode.to_string(),
                reason: format!(
                    "anchor is immutable for role `{}` under mode `{effective_mode}`",
                    agent_role.unwrap_or("default_worker")
                ),
            })
        }
    }

    /// Computes a 12-hex HMAC-SHA256 seal binding `(tx_id, anchor, mode, hash)` for strict mode.
    #[must_use]
    pub fn seal_anchor(
        &self,
        tx_id: &str,
        anchor: &AnchorUri,
        mode: AccessMode,
        hash: &StructuralHash,
    ) -> String {
        let mut mac =
            HmacSha256::new_from_slice(&self.hmac_secret).expect("HMAC accepts 32-byte key");
        mac.update(tx_id.as_bytes());
        mac.update(b"|");
        mac.update(anchor.to_string().as_bytes());
        mac.update(b"|");
        mac.update(mode.as_ir_str().as_bytes());
        mac.update(b"|");
        mac.update(hash.as_str().as_bytes());
        let bytes = mac.finalize().into_bytes();
        hex_prefix_6(&bytes)
    }

    /// Verifies an HMAC seal produced by [`Self::seal_anchor`].
    #[must_use]
    pub fn verify_seal(
        &self,
        tx_id: &str,
        anchor: &AnchorUri,
        mode: AccessMode,
        hash: &StructuralHash,
        sig: &str,
    ) -> bool {
        let expected = self.seal_anchor(tx_id, anchor, mode, hash);
        // Constant-time byte comparison on 12-byte ASCII hex.
        if expected.len() != sig.len() {
            return false;
        }
        let mut diff = 0u8;
        for (a, b) in expected.bytes().zip(sig.bytes()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    /// Enforces canonical containment inside `repo_root` and rejects symlinks escaping root
    /// or resolving to `[forbidden]` paths.
    pub fn verify_path_containment(
        &self,
        repo_root: &Path,
        rel_path: &str,
    ) -> Result<PathBuf, FacetError> {
        if self.is_path_forbidden(rel_path) {
            return Err(FacetError::PolicyViolation {
                anchor: rel_path.to_owned(),
                mode: AccessMode::Forbidden.to_string(),
                reason: "target path matches forbidden policy".to_owned(),
            });
        }
        let candidate = repo_root.join(rel_path);
        for comp in Path::new(rel_path).components() {
            if matches!(
                comp,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err(FacetError::PolicyViolation {
                    anchor: rel_path.to_owned(),
                    mode: AccessMode::Forbidden.to_string(),
                    reason: "illegal path traversal component".to_owned(),
                });
            }
        }
        let canon_root = repo_root
            .canonicalize()
            .unwrap_or_else(|_| repo_root.to_path_buf());
        if candidate.exists() {
            let canon_target =
                candidate
                    .canonicalize()
                    .map_err(|e| FacetError::PolicyViolation {
                        anchor: rel_path.to_owned(),
                        mode: AccessMode::Forbidden.to_string(),
                        reason: format!("cannot canonicalize target path: {e}"),
                    })?;
            if !canon_target.starts_with(&canon_root) {
                return Err(FacetError::PolicyViolation {
                    anchor: rel_path.to_owned(),
                    mode: AccessMode::Forbidden.to_string(),
                    reason: "symlink escapes repository root".to_owned(),
                });
            }
        }
        Ok(candidate)
    }
}

fn hex_prefix_6(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(12);
    for &b in bytes.iter().take(6) {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn add_glob(builder: &mut GlobSetBuilder, pat: &str) -> Result<(), FacetError> {
    let glob = Glob::new(pat).map_err(glob_err)?;
    builder.add(glob);
    Ok(())
}

fn build_globset(patterns: &[String]) -> Result<GlobSet, FacetError> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        add_glob(&mut builder, pat)?;
    }
    builder.build().map_err(glob_err)
}

fn glob_err(err: globset::Error) -> FacetError {
    FacetError::Internal(format!("invalid policy glob: {err}"))
}

#[cfg(test)]
mod tests {
    use super::PolicyEngine;
    use crate::config::FacetConfig;
    use facet_core::{AccessMode, AnchorUri, StructuralHash};

    #[test]
    fn forbids_env_but_allows_env_example() {
        let engine = PolicyEngine::new(FacetConfig::default()).expect("compile globs");
        assert!(engine.is_path_forbidden(".env"));
        assert!(engine.is_path_forbidden(".env.production"));
        assert!(!engine.is_path_forbidden(".env.example"));
        assert!(engine.is_path_forbidden("tests/heldout/oracle.test.ts"));
    }

    #[test]
    fn forbids_env_files_in_nested_packages_by_default() {
        let engine = PolicyEngine::new(FacetConfig::default()).expect("compile globs");
        assert!(engine.is_path_forbidden("apps/web/.env"));
        assert!(engine.is_path_forbidden("apps/web/.env.local"));
        assert!(!engine.is_path_forbidden("apps/web/.env.example"));
        assert!(!engine.is_path_forbidden("apps/web/src/env.ts"));
    }

    #[test]
    fn enforces_readonly_policy_on_rls_and_additive_on_migrations() {
        let engine = PolicyEngine::new(FacetConfig::default()).expect("compile globs");

        let rls: AnchorUri = "sql:db/migrations#policy:billing.invoices.tenant_isolation"
            .parse()
            .expect("valid");
        let eval_rls = engine.evaluate_anchor(&rls, None, AccessMode::Writable);
        assert_eq!(eval_rls.access_mode, AccessMode::ReadonlyPolicy);

        let tbl: AnchorUri = "sql:db/migrations#table:billing.invoices"
            .parse()
            .expect("valid");
        let eval_tbl = engine.evaluate_anchor(&tbl, None, AccessMode::Writable);
        assert_eq!(eval_tbl.access_mode, AccessMode::WritableAdditive);
    }

    #[test]
    fn hmac_seal_detects_tampering() {
        let engine = PolicyEngine::new(FacetConfig::default()).expect("compile globs");
        let anchor: AnchorUri = "ts:src/a.ts#foo".parse().expect("valid");
        let hash = StructuralHash::from_str_content("export const foo = 1;");
        let sig = engine.seal_anchor("tx_1", &anchor, AccessMode::Writable, &hash);
        assert!(engine.verify_seal("tx_1", &anchor, AccessMode::Writable, &hash, &sig));
        assert!(!engine.verify_seal("tx_1", &anchor, AccessMode::ReadonlyPolicy, &hash, &sig));
    }
}
