use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use crate::error::FacetError;

/// Canonical language or artifact scheme for an [`AnchorUri`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnchorScheme {
    Ts,
    Js,
    Py,
    Rs,
    Go,
    Java,
    Csharp,
    C,
    Cpp,
    Ruby,
    Php,
    Kotlin,
    Swift,
    Bash,
    Hcl,
    Html,
    Css,
    Sql,
    Prisma,
    Graphql,
    Proto,
    Json,
    Toml,
    Yaml,
    I18n,
    Http,
    Env,
    Text,
}

impl AnchorScheme {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ts => "ts",
            Self::Js => "js",
            Self::Py => "py",
            Self::Rs => "rs",
            Self::Go => "go",
            Self::Java => "java",
            Self::Csharp => "cs",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Ruby => "rb",
            Self::Php => "php",
            Self::Kotlin => "kt",
            Self::Swift => "swift",
            Self::Bash => "sh",
            Self::Hcl => "hcl",
            Self::Html => "html",
            Self::Css => "css",
            Self::Sql => "sql",
            Self::Prisma => "prisma",
            Self::Graphql => "graphql",
            Self::Proto => "proto",
            Self::Json => "json",
            Self::Toml => "toml",
            Self::Yaml => "yaml",
            Self::I18n => "i18n",
            Self::Http => "http",
            Self::Env => "env",
            Self::Text => "text",
        }
    }

    /// Infer the default scheme from a workspace-relative POSIX file path.
    #[must_use]
    pub fn from_path(path: &str) -> Self {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".ts")
            || lower.ends_with(".tsx")
            || lower.ends_with(".mts")
            || lower.ends_with(".cts")
        {
            Self::Ts
        } else if lower.ends_with(".js")
            || lower.ends_with(".jsx")
            || lower.ends_with(".mjs")
            || lower.ends_with(".cjs")
        {
            Self::Js
        } else if lower.ends_with(".py") || lower.ends_with(".pyi") {
            Self::Py
        } else if lower.ends_with(".rs") {
            Self::Rs
        } else if lower.ends_with(".go") {
            Self::Go
        } else if lower.ends_with(".java") {
            Self::Java
        } else if lower.ends_with(".cs") {
            Self::Csharp
        } else if lower.ends_with(".c") {
            Self::C
        } else if lower.ends_with(".cpp")
            || lower.ends_with(".cc")
            || lower.ends_with(".cxx")
            || lower.ends_with(".hpp")
            || lower.ends_with(".hh")
            || lower.ends_with(".hxx")
            || lower.ends_with(".h")
        {
            Self::Cpp
        } else if lower.ends_with(".rb") {
            Self::Ruby
        } else if lower.ends_with(".php") {
            Self::Php
        } else if lower.ends_with(".kt") || lower.ends_with(".kts") {
            Self::Kotlin
        } else if lower.ends_with(".swift") {
            Self::Swift
        } else if lower.ends_with(".sh") || lower.ends_with(".bash") || lower.ends_with(".zsh") {
            Self::Bash
        } else if lower.ends_with(".tf") || lower.ends_with(".tfvars") || lower.ends_with(".hcl") {
            Self::Hcl
        } else if lower.ends_with(".html") || lower.ends_with(".htm") {
            Self::Html
        } else if lower.ends_with(".css") {
            Self::Css
        } else if lower.ends_with(".sql") {
            Self::Sql
        } else if lower.ends_with(".prisma") {
            Self::Prisma
        } else if lower.ends_with(".graphql") || lower.ends_with(".gql") {
            Self::Graphql
        } else if lower.ends_with(".proto") {
            Self::Proto
        } else if lower.ends_with(".json") || lower.ends_with(".jsonc") {
            if lower.contains("/messages/")
                || lower.starts_with("messages/")
                || lower.contains("/locales/")
                || lower.starts_with("locales/")
            {
                Self::I18n
            } else {
                Self::Json
            }
        } else if lower.ends_with(".toml") {
            Self::Toml
        } else if lower.ends_with(".yml") || lower.ends_with(".yaml") {
            Self::Yaml
        } else if lower.ends_with(".env") || lower.contains(".env.") {
            Self::Env
        } else {
            Self::Text
        }
    }
}

impl fmt::Display for AnchorScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AnchorScheme {
    type Err = FacetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ts" => Ok(Self::Ts),
            "js" => Ok(Self::Js),
            "py" => Ok(Self::Py),
            "rs" => Ok(Self::Rs),
            "go" => Ok(Self::Go),
            "java" => Ok(Self::Java),
            "cs" | "csharp" => Ok(Self::Csharp),
            "c" => Ok(Self::C),
            "cpp" | "cxx" | "c++" => Ok(Self::Cpp),
            "rb" | "ruby" => Ok(Self::Ruby),
            "php" => Ok(Self::Php),
            "kt" | "kotlin" => Ok(Self::Kotlin),
            "swift" => Ok(Self::Swift),
            "sh" | "bash" => Ok(Self::Bash),
            "hcl" | "tf" => Ok(Self::Hcl),
            "html" | "htm" => Ok(Self::Html),
            "css" => Ok(Self::Css),
            "sql" => Ok(Self::Sql),
            "prisma" => Ok(Self::Prisma),
            "graphql" | "gql" => Ok(Self::Graphql),
            "proto" | "protobuf" => Ok(Self::Proto),
            "json" => Ok(Self::Json),
            "toml" => Ok(Self::Toml),
            "yaml" | "yml" => Ok(Self::Yaml),
            "i18n" => Ok(Self::I18n),
            "http" => Ok(Self::Http),
            "env" => Ok(Self::Env),
            "text" => Ok(Self::Text),
            other => Err(FacetError::InvalidAnchorUri {
                uri: other.to_owned(),
                reason: "unknown anchor scheme".to_owned(),
            }),
        }
    }
}

/// Structurally addressed identity of a code symbol, folded table, policy, or asset slice:
/// `<scheme>:<posix_rel_path>#<selector>`.
///
/// Rejects path traversal (`..`), Windows backslashes, and absolute paths to enforce
/// fail-closed workspace containment.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AnchorUri {
    scheme: AnchorScheme,
    path: Arc<str>,
    selector: Arc<str>,
}

impl AnchorUri {
    /// Constructs a validated [`AnchorUri`].
    pub fn new(
        scheme: AnchorScheme,
        path: impl Into<String>,
        selector: impl Into<String>,
    ) -> Result<Self, FacetError> {
        let raw_path = path.into();
        let selector = selector.into();
        let normalized_path = normalize_workspace_path(&raw_path, scheme)?;

        if selector.is_empty() || selector.contains('\n') || selector.contains('\r') {
            return Err(FacetError::InvalidAnchorUri {
                uri: format!("{scheme}:{raw_path}#{selector}"),
                reason: "selector must be non-empty single-line text".to_owned(),
            });
        }

        Ok(Self {
            scheme,
            path: Arc::from(normalized_path),
            selector: Arc::from(selector),
        })
    }

    #[must_use]
    pub const fn scheme(&self) -> AnchorScheme {
        self.scheme
    }

    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[must_use]
    pub fn selector(&self) -> &str {
        &self.selector
    }
}

fn normalize_workspace_path(raw: &str, scheme: AnchorScheme) -> Result<String, FacetError> {
    // Virtual HTTP route anchors allow method + path (e.g. `http:POST /v1/invoices#handler`).
    if scheme == AnchorScheme::Http {
        if raw.is_empty() || raw.contains('\n') || raw.contains('\r') {
            return Err(FacetError::InvalidAnchorUri {
                uri: raw.to_owned(),
                reason: "http anchor route cannot be empty".to_owned(),
            });
        }
        return Ok(raw.to_owned());
    }

    let replaced = raw.replace('\\', "/");
    if replaced.is_empty() || replaced.starts_with('/') || replaced.contains('\0') {
        return Err(FacetError::InvalidAnchorUri {
            uri: raw.to_owned(),
            reason: "path must be workspace-relative without leading slash".to_owned(),
        });
    }
    if replaced.contains(':') {
        return Err(FacetError::InvalidAnchorUri {
            uri: raw.to_owned(),
            reason: "path must not contain drive letters or colons".to_owned(),
        });
    }
    for segment in replaced.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(FacetError::InvalidAnchorUri {
                uri: raw.to_owned(),
                reason: format!("illegal path segment `{segment}`"),
            });
        }
    }
    Ok(replaced)
}

impl fmt::Display for AnchorUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}#{}", self.scheme, self.path, self.selector)
    }
}

impl FromStr for AnchorUri {
    type Err = FacetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some((scheme_str, rest)) = s.split_once(':') else {
            return Err(FacetError::InvalidAnchorUri {
                uri: s.to_owned(),
                reason: "missing `<scheme>:` prefix".to_owned(),
            });
        };
        let scheme: AnchorScheme = scheme_str.parse()?;
        let Some((path, selector)) = rest.split_once('#') else {
            return Err(FacetError::InvalidAnchorUri {
                uri: s.to_owned(),
                reason: "missing `#<selector>` fragment".to_owned(),
            });
        };
        Self::new(scheme, path, selector)
    }
}

impl Serialize for AnchorUri {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for AnchorUri {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// First 48 bits (12 lowercase hex chars) of the BLAKE3 digest over a CST subtree.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StructuralHash(String);

impl StructuralHash {
    /// Computes the canonical 12-hex BLAKE3 structural hash of `bytes`.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let digest = blake3::hash(bytes);
        let hex = digest.to_hex();
        Self(hex.as_str()[..12].to_owned())
    }

    /// Computes the canonical 12-hex BLAKE3 structural hash of a UTF-8 snippet.
    #[must_use]
    pub fn from_str_content(content: &str) -> Self {
        Self::from_bytes(content.as_bytes())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StructuralHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for StructuralHash {
    type Err = FacetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 12 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(FacetError::InvalidHash(s.to_owned()));
        }
        Ok(Self(s.to_owned()))
    }
}

impl Serialize for StructuralHash {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for StructuralHash {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::{AnchorScheme, AnchorUri, StructuralHash};

    #[test]
    fn parses_and_formats_anchor_uris() {
        let uri: AnchorUri = "ts:packages/billing/src/service.ts#createInvoice"
            .parse()
            .expect("valid anchor");
        assert_eq!(uri.scheme(), AnchorScheme::Ts);
        assert_eq!(uri.path(), "packages/billing/src/service.ts");
        assert_eq!(uri.selector(), "createInvoice");
        assert_eq!(
            uri.to_string(),
            "ts:packages/billing/src/service.ts#createInvoice"
        );
    }

    #[test]
    fn rejects_path_traversal_and_absolute_paths() {
        assert!("ts:../secrets.ts#key".parse::<AnchorUri>().is_err());
        assert!("ts:/etc/passwd#root".parse::<AnchorUri>().is_err());
        assert!("ts:C:/Windows/win.ini#x".parse::<AnchorUri>().is_err());
        assert!("ts:packages//foo.ts#bar".parse::<AnchorUri>().is_err());
    }

    #[test]
    fn structural_hash_is_deterministic_12_hex() {
        let h1 = StructuralHash::from_str_content("export function a() {}");
        let h2 = StructuralHash::from_str_content("export function a() {}");
        assert_eq!(h1, h2);
        assert_eq!(h1.as_str().len(), 12);
        assert!(h1.as_str().parse::<StructuralHash>().is_ok());
    }
}
