use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

const COMMON_CACHE_IGNORES: &[&str] = &[
    "**/.turbo/**",
    "**/.venv/**",
    "**/venv/**",
    "**/__pycache__/**",
    "**/.pytest_cache/**",
    "**/.mypy_cache/**",
    "**/.ruff_cache/**",
    "**/coverage/**",
    "**/.nyc_output/**",
    "**/.svelte-kit/**",
    "**/.nuxt/**",
    "**/.output/**",
    "**/.vercel/**",
    "**/.expo/**",
    "**/.gradle/**",
    "**/.parcel-cache/**",
    "**/.cache/**",
    "**/*.min.js",
];

/// Build outputs of 3D scene projects (a `scene/` or `blender/` directory at the root).
const SCENE_PROJECT_IGNORES: &[&str] =
    &["scene/out/**", "**/snap-*/**", "work/render-comparison/**"];

/// Settings that are parsed but not read by the engine yet, as key paths. `facet init` leaves
/// them out of the file it writes so the file shows only what has an effect.
pub const RESERVED_KEYS: &[&[&str]] = &[
    &["linkers", "sql", "enabled"],
    &["linkers", "sql", "migration_naming"],
    &["linkers", "sql", "always_attach_rls_policies"],
    &["linkers", "i18n", "enabled"],
    &["linkers", "i18n", "key_functions"],
    &["verify", "syntax"],
    &["verify", "typecheck"],
    &["verify", "tests"],
    &["ssi", "predicate_escalation_limit"],
    &["policy", "seal_anchors_hmac"],
    &["transport"],
];

const MANIFEST_FILES: &[&str] = &[
    "package.json",
    "tsconfig.json",
    "tsconfig.*.json",
    "jsconfig.json",
    "pnpm-workspace.yaml",
    "deno.json",
    "Cargo.toml",
    "pyproject.toml",
    "go.mod",
    "go.work",
];

const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_SIBLING_ENTRIES: usize = 512;

/// Top-level `facet.toml` schema (also synthesized automatically by [`FacetConfig::auto_detect`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FacetConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub workspace: WorkspaceConfig,
    #[serde(default)]
    pub slicing: SlicingConfig,
    #[serde(default)]
    pub linkers: LinkersConfig,
    #[serde(default)]
    pub verify: VerifyConfig,
    #[serde(default)]
    pub ssi: SsiConfig,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub roles: BTreeMap<String, RoleConfig>,
    #[serde(default)]
    pub transport: TransportConfig,
}

const fn default_version() -> u32 {
    1
}

/// External read-only (or optionally writable) reference root mounted under `@ext/<alias>/...`
/// so projects referencing shared toolkits (e.g. `../blender-tools`, shared engine kits) pull
/// `[readonly:boundary]` signatures into slices without duplicating code.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalRootConfig {
    pub alias: String,
    pub path: String,
    #[serde(default = "default_true")]
    pub readonly: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    #[serde(default = "default_workspace_name")]
    pub name: String,
    #[serde(default = "default_ignore_globs")]
    pub ignore: Vec<String>,
    #[serde(default = "default_generated_readonly")]
    pub generated_readonly: Vec<String>,
    /// Maximum byte size for `.json` / `.jsonc` files indexed automatically (default 512 KiB).
    /// Skips giant generated bake manifests (`manifest.json`, `source.json`) unless increased.
    #[serde(default = "default_max_json_bytes")]
    pub max_json_bytes: u64,
    /// Optional external reference roots (e.g. shared engine or Blender `archkit` libraries).
    #[serde(default)]
    pub extra_roots: Vec<ExternalRootConfig>,
}

const fn default_max_json_bytes() -> u64 {
    524_288
}

fn default_workspace_name() -> String {
    "workspace".to_owned()
}

fn default_ignore_globs() -> Vec<String> {
    vec![
        "**/node_modules/**".to_owned(),
        "**/dist/**".to_owned(),
        "**/.next/**".to_owned(),
        "**/target/**".to_owned(),
        "**/.git/**".to_owned(),
        ".facet/**".to_owned(),
    ]
}

fn default_generated_readonly() -> Vec<String> {
    vec![
        "**/*.generated.ts".to_owned(),
        "**/*.generated.tsx".to_owned(),
        "**/*.generated.js".to_owned(),
        "**/db.d.ts".to_owned(),
        "**/*.pb.go".to_owned(),
    ]
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            name: default_workspace_name(),
            ignore: default_ignore_globs(),
            generated_readonly: default_generated_readonly(),
            max_json_bytes: default_max_json_bytes(),
            extra_roots: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlicingConfig {
    /// Traversal depth used when a mount or `facet slice` request does not give one.
    #[serde(default = "default_depth")]
    pub default_depth: usize,
    /// Token budget used when a request does not give one.
    #[serde(default = "default_token_budget")]
    pub default_token_budget: usize,
    /// Upper bound applied to every requested token budget.
    #[serde(default = "default_max_token_budget")]
    pub max_token_budget: usize,
    #[serde(default = "default_stub_threshold")]
    pub stub_downgrade_threshold: f64,
}

const fn default_depth() -> usize {
    2
}
const fn default_token_budget() -> usize {
    4000
}
const fn default_max_token_budget() -> usize {
    32000
}
const fn default_stub_threshold() -> f64 {
    0.25
}

impl Default for SlicingConfig {
    fn default() -> Self {
        Self {
            default_depth: default_depth(),
            default_token_budget: default_token_budget(),
            max_token_budget: default_max_token_budget(),
            stub_downgrade_threshold: default_stub_threshold(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkersConfig {
    #[serde(default)]
    pub sql: SqlLinkerConfig,
    #[serde(default)]
    pub i18n: I18nLinkerConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlLinkerConfig {
    /// Reserved: parsed and written by `facet init`, but not enforced by the engine yet.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_migrations_dir")]
    pub migrations_dir: String,
    /// Reserved: parsed and written by `facet init`, but not enforced by the engine yet.
    #[serde(default = "default_migration_naming")]
    pub migration_naming: String,
    /// Reserved: parsed and written by `facet init`, but not enforced by the engine yet.
    #[serde(default = "default_true")]
    pub always_attach_rls_policies: bool,
}

fn default_migrations_dir() -> String {
    "db/migrations".to_owned()
}
fn default_migration_naming() -> String {
    "sequential".to_owned()
}
const fn default_true() -> bool {
    true
}

impl Default for SqlLinkerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            migrations_dir: default_migrations_dir(),
            migration_naming: default_migration_naming(),
            always_attach_rls_policies: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct I18nLinkerConfig {
    /// Reserved: parsed and written by `facet init`, but not enforced by the engine yet.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_primary_locale")]
    pub primary_locale: String,
    /// Reserved: parsed and written by `facet init`, but not enforced by the engine yet.
    #[serde(default = "default_i18n_fns")]
    pub key_functions: Vec<String>,
}

fn default_primary_locale() -> String {
    "messages/en.json".to_owned()
}
fn default_i18n_fns() -> Vec<String> {
    vec![
        "t".to_owned(),
        "useTranslations".to_owned(),
        "ValidationError".to_owned(),
        "ProblemDetails".to_owned(),
    ]
}

impl Default for I18nLinkerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            primary_locale: default_primary_locale(),
            key_functions: default_i18n_fns(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyConfig {
    /// Reserved: syntax validation of staged edits always runs, whatever this says.
    #[serde(default = "default_required")]
    pub syntax: String,
    /// Reserved: the compiler check runs only when a write call asks for `compiler_check`.
    #[serde(default = "default_required")]
    pub typecheck: String,
    /// Reserved: scoped tests run only through `facet_test` or a stage call with `run_tests`.
    #[serde(default = "default_targeted")]
    pub tests: String,
    #[serde(default = "default_max_auto_expand")]
    pub max_auto_expand: usize,
    /// Wall-clock limit for one scoped test run; the runner is stopped and reported as
    /// `RUNNER_TIMEOUT` when it is exceeded. `0` disables the limit.
    #[serde(default = "default_test_timeout")]
    pub test_timeout_ms: u64,
    /// How long a tool call that may run a compiler or tests is waited for before it is
    /// handed back as a task, for clients that declared the tasks extension. The call goes on
    /// running either way. `0` makes every such call a task at once.
    #[serde(default = "default_task_after")]
    pub task_after_ms: u64,
    /// Directory for the copy of the repository that `compiler_check` compiles, and for the
    /// build output of those compilations. A relative path is taken from the repository root.
    /// When unset, a per-repository directory in the user's cache is used, so the repository
    /// never holds a second copy of its own sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_dir: Option<String>,
    /// Programs that check the project as a whole, as globs of repository paths. A file one
    /// of them names counts as a test of the code it refers to, and `facet_test` runs it as a
    /// program (`bun run`, `python`) instead of handing it to a test runner. None by default:
    /// running a file is something a project opts into.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qa_scripts: Vec<String>,
}

fn default_required() -> String {
    "required".to_owned()
}
fn default_targeted() -> String {
    "targeted".to_owned()
}
const fn default_max_auto_expand() -> usize {
    8
}
const fn default_test_timeout() -> u64 {
    30_000
}
const fn default_task_after() -> u64 {
    20_000
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            syntax: default_required(),
            typecheck: default_required(),
            tests: default_targeted(),
            max_auto_expand: default_max_auto_expand(),
            test_timeout_ms: default_test_timeout(),
            task_after_ms: default_task_after(),
            shadow_dir: None,
            qa_scripts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SsiConfig {
    /// `false` downgrades commit validation to plain snapshot isolation: write-write
    /// conflicts are still rejected, stale reads no longer abort a commit.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub lock_body_reads: bool,
    /// Reserved: parsed and written by `facet init`, but not enforced by the engine yet.
    #[serde(default = "default_escalation_limit")]
    pub predicate_escalation_limit: usize,
    #[serde(default = "default_lease_ttl")]
    pub tx_lease_ttl_secs: u64,
}

const fn default_escalation_limit() -> usize {
    64
}
const fn default_lease_ttl() -> u64 {
    900
}

impl Default for SsiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            lock_body_reads: false,
            predicate_escalation_limit: default_escalation_limit(),
            tx_lease_ttl_secs: default_lease_ttl(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    /// Reserved: MCP binds anchors to `(tx_id, id)` on the server, so nothing is sealed yet.
    /// [`crate::PolicyEngine::seal_anchor`] exists for a future stateless transport.
    #[serde(default = "default_true")]
    pub seal_anchors_hmac: bool,
    /// Paths hidden from every query, slice and write. A pattern without `/` matches at any
    /// depth (like `.gitignore`); a leading `!` re-allows a path.
    #[serde(default = "default_forbidden")]
    pub forbidden: Vec<String>,
    #[serde(default = "default_readonly_policy")]
    pub readonly_policy: Vec<String>,
    #[serde(default = "default_additive_only")]
    pub additive_only: Vec<String>,
    #[serde(default)]
    pub sql_migrations: SqlMigrationPolicy,
}

fn default_forbidden() -> Vec<String> {
    vec![
        ".env".to_owned(),
        ".env.*".to_owned(),
        "!**/.env.example".to_owned(),
        "**/*.pem".to_owned(),
        "**/*.key".to_owned(),
        "tests/heldout/**".to_owned(),
    ]
}

fn default_readonly_policy() -> Vec<String> {
    vec!["*#policy:*".to_owned(), "**/auth/**/guards/**".to_owned()]
}

fn default_additive_only() -> Vec<String> {
    vec!["db/migrations/**".to_owned(), "**/migrations/**".to_owned()]
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            seal_anchors_hmac: true,
            forbidden: default_forbidden(),
            readonly_policy: default_readonly_policy(),
            additive_only: default_additive_only(),
            sql_migrations: SqlMigrationPolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlMigrationPolicy {
    #[serde(default = "default_true")]
    pub expand_contract: bool,
    #[serde(default)]
    pub allow_destructive: bool,
}

impl Default for SqlMigrationPolicy {
    fn default() -> Self {
        Self {
            expand_contract: true,
            allow_destructive: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoleConfig {
    /// Reserved: every role is evaluated on top of the base policy regardless of this flag.
    #[serde(default = "default_true")]
    pub inherits_base_policy: bool,
    #[serde(default)]
    pub allow_policy_edit: Vec<String>,
    #[serde(default)]
    pub allow_destructive_sql: bool,
    #[serde(default)]
    pub writable_only: Vec<String>,
}

/// Reserved: the CLI takes its bind addresses from `mcp serve --http <addr>` and `ui --port`;
/// these values are not read yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportConfig {
    #[serde(default = "default_mcp_bind")]
    pub mcp_http_bind: String,
    #[serde(default = "default_ui_bind")]
    pub ui_http_bind: String,
}

fn default_mcp_bind() -> String {
    "127.0.0.1:7420".to_owned()
}
fn default_ui_bind() -> String {
    "127.0.0.1:7421".to_owned()
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            mcp_http_bind: default_mcp_bind(),
            ui_http_bind: default_ui_bind(),
        }
    }
}

impl Default for FacetConfig {
    fn default() -> Self {
        Self {
            version: default_version(),
            workspace: WorkspaceConfig::default(),
            slicing: SlicingConfig::default(),
            linkers: LinkersConfig::default(),
            verify: VerifyConfig::default(),
            ssi: SsiConfig::default(),
            policy: PolicyConfig::default(),
            roles: BTreeMap::new(),
            transport: TransportConfig::default(),
        }
    }
}

impl FacetConfig {
    /// Loads `facet.toml` from `repo_root` if present, otherwise synthesizes a zero-config
    /// configuration by probing common workspace conventions.
    pub fn load_or_detect(repo_root: &Path) -> Result<Self, String> {
        let toml_path = repo_root.join("facet.toml");
        if toml_path.exists() {
            let text = std::fs::read_to_string(&toml_path)
                .map_err(|e| format!("failed to read facet.toml: {e}"))?;
            toml::from_str(&text).map_err(|e| format!("invalid facet.toml: {e}"))
        } else {
            Ok(Self::auto_detect(repo_root))
        }
    }

    /// Zero-config stack auto-detection for any existing repository.
    #[must_use]
    pub fn auto_detect(repo_root: &Path) -> Self {
        let mut cfg = Self::default();
        if let Some(name) = repo_root.file_name().and_then(|s| s.to_str()) {
            cfg.workspace.name = name.to_owned();
        }

        // Detect SQL migration directories in priority order.
        for candidate in [
            "db/migrations",
            "supabase/migrations",
            "prisma/migrations",
            "drizzle",
            "migrations",
        ] {
            if repo_root.join(candidate).is_dir() {
                cfg.linkers.sql.migrations_dir = candidate.to_owned();
                break;
            }
        }

        // Detect primary i18n message catalogue.
        for candidate in [
            "messages/en.json",
            "locales/en.json",
            "public/locales/en/common.json",
            "src/messages/en.json",
        ] {
            if repo_root.join(candidate).is_file() {
                cfg.linkers.i18n.primary_locale = candidate.to_owned();
                break;
            }
        }

        // Append common cache/build artifact ignores without altering serde defaults.
        for pattern in COMMON_CACHE_IGNORES {
            if !cfg
                .workspace
                .ignore
                .iter()
                .any(|existing| existing == pattern)
            {
                cfg.workspace.ignore.push((*pattern).to_owned());
            }
        }

        // Auto-detect sibling shared 3D/Blender tooling roots (e.g. `../blender-tools`) in read-only mode.
        if repo_root.join("blender").is_dir() || repo_root.join("scene").is_dir() {
            cfg.workspace
                .ignore
                .extend(SCENE_PROJECT_IGNORES.iter().map(|glob| (*glob).to_owned()));
            if let Some(parent) = repo_root.parent() {
                let sibling_bt = parent.join("blender-tools");
                if sibling_bt.is_dir() {
                    cfg.workspace.extra_roots.push(ExternalRootConfig {
                        alias: "blender-tools".to_owned(),
                        path: "../blender-tools".to_owned(),
                        readonly: true,
                    });
                }
            }
        }

        // Auto-detect sibling directories explicitly referenced from project manifests.
        for sibling in detect_referenced_sibling_roots(repo_root) {
            if !cfg
                .workspace
                .extra_roots
                .iter()
                .any(|existing| existing.alias == sibling.alias)
            {
                cfg.workspace.extra_roots.push(sibling);
            }
        }

        cfg
    }
}

fn detect_referenced_sibling_roots(repo_root: &Path) -> Vec<ExternalRootConfig> {
    let mut manifest_text = String::new();
    for file_name in MANIFEST_FILES {
        let path = repo_root.join(file_name);
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut buf = Vec::new();
        if file.take(MAX_MANIFEST_BYTES).read_to_end(&mut buf).is_ok() && !buf.is_empty() {
            if !manifest_text.is_empty() {
                manifest_text.push('\n');
            }
            manifest_text.push_str(&String::from_utf8_lossy(&buf));
        }
    }

    if manifest_text.is_empty() {
        return Vec::new();
    }

    let resolved_root;
    let effective_root = match repo_root.parent() {
        Some(p) if !p.as_os_str().is_empty() => repo_root,
        _ => match std::fs::canonicalize(repo_root) {
            Ok(canon) => {
                resolved_root = canon;
                resolved_root.as_path()
            }
            Err(_) => return Vec::new(),
        },
    };

    let Some(parent) = effective_root.parent() else {
        return Vec::new();
    };
    let own_name = effective_root
        .file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned);

    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };

    let mut roots = Vec::new();
    for entry in entries.take(MAX_SIBLING_ENTRIES).flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        if own_name.as_deref() == Some(name.as_str()) {
            continue;
        }
        if is_sibling_referenced(&manifest_text, &name) {
            let alias = sanitize_alias(&name);
            roots.push(ExternalRootConfig {
                alias,
                path: format!("../{name}"),
                readonly: true,
            });
        }
    }

    roots.sort_by(|a, b| a.alias.cmp(&b.alias));
    roots
}

fn is_sibling_referenced(manifest_text: &str, name: &str) -> bool {
    let needle = format!("../{name}");
    let bytes = manifest_text.as_bytes();
    for (idx, _) in manifest_text.match_indices(&needle) {
        let after = idx + needle.len();
        match bytes.get(after) {
            None => return true,
            Some(b'/' | b'"' | b'\'' | b'\n' | b'\r' | b' ' | b',' | b'}' | b']') => {
                return true;
            }
            Some(_) => {}
        }
    }
    false
}

fn sanitize_alias(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::FacetConfig;

    #[test]
    fn auto_detect_discovers_referenced_sibling_roots_and_common_cache_ignores() {
        let parent = tempfile::tempdir().expect("tempdir");
        let app = parent.path().join("app");
        let shared = parent.path().join("shared-engine");
        let other = parent.path().join("other");
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::create_dir_all(&shared).expect("mkdir shared-engine");
        std::fs::create_dir_all(&other).expect("mkdir other");
        std::fs::write(
            app.join("package.json"),
            r#"{"name":"app","dependencies":{"engine":"file:../shared-engine"}}"#,
        )
        .expect("write package.json");

        let cfg = FacetConfig::auto_detect(&app);
        assert_eq!(cfg.workspace.extra_roots.len(), 1);
        assert_eq!(cfg.workspace.extra_roots[0].alias, "shared-engine");
        assert_eq!(cfg.workspace.extra_roots[0].path, "../shared-engine");
        assert!(cfg.workspace.extra_roots[0].readonly);
        assert!(
            !cfg.workspace
                .extra_roots
                .iter()
                .any(|root| root.alias == "other"),
            "unreferenced sibling should not be added"
        );
        assert!(
            cfg.workspace.ignore.iter().any(|p| p == "**/.venv/**"),
            "common cache ignores should be appended in auto_detect"
        );
    }
}
