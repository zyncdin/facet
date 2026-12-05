use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::access::AccessMode;
use crate::anchor::{AnchorUri, StructuralHash};
use crate::error::FacetError;
use crate::predicate::PredicateExpr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SliceMode {
    Interactive,
    Strict,
    /// Every anchor shown by its signature alone, read-only: a map of the code to find one's
    /// way in before mounting or patching the few anchors that change.
    Outline,
}

impl fmt::Display for SliceMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interactive => f.write_str("interactive"),
            Self::Strict => f.write_str("strict"),
            Self::Outline => f.write_str("outline"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SliceReason {
    Target,
    Callee,
    Caller,
    Type,
    Schema,
    Policy,
    I18n,
    Env,
    Test,
    #[serde(rename = "expanded:diagnostic")]
    ExpandedDiagnostic,
}

impl SliceReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Callee => "callee",
            Self::Caller => "caller",
            Self::Type => "type",
            Self::Schema => "schema",
            Self::Policy => "policy",
            Self::I18n => "i18n",
            Self::Env => "env",
            Self::Test => "test",
            Self::ExpandedDiagnostic => "expanded:diagnostic",
        }
    }

    /// Bottom-up causal attention render priority (data/policy -> types -> target -> callees -> tests).
    #[must_use]
    pub const fn render_rank(self) -> u8 {
        match self {
            Self::Schema => 0,
            Self::Policy => 1,
            Self::I18n => 2,
            Self::Env => 3,
            Self::Type => 4,
            Self::Target => 5,
            Self::Callee => 6,
            Self::Caller | Self::ExpandedDiagnostic => 7,
            Self::Test => 8,
        }
    }
}

impl fmt::Display for SliceReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SliceReason {
    type Err = FacetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "target" => Ok(Self::Target),
            "callee" => Ok(Self::Callee),
            "caller" => Ok(Self::Caller),
            "type" => Ok(Self::Type),
            "schema" => Ok(Self::Schema),
            "policy" => Ok(Self::Policy),
            "i18n" => Ok(Self::I18n),
            "env" => Ok(Self::Env),
            "test" => Ok(Self::Test),
            "expanded:diagnostic" => Ok(Self::ExpandedDiagnostic),
            other => Err(FacetError::InvalidSliceIr {
                line: 0,
                reason: format!("unknown slice reason `{other}`"),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    PeerCommit,
    HumanEdit,
    SignatureChanged,
}

impl StaleReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PeerCommit => "peer_commit",
            Self::HumanEdit => "human_edit",
            Self::SignatureChanged => "signature_changed",
        }
    }
}

/// Top-level header metadata of a [`SliceDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceHeader {
    pub slice_id: String,
    pub lsn: u64,
    pub tx_id: String,
    pub target: String,
    pub tokens_used: usize,
    pub token_budget: usize,
    pub mode: SliceMode,
    #[serde(default)]
    pub predicates: Vec<PredicateExpr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// 1-based inclusive line range of an anchor inside its physical file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineRange {
    pub start: usize,
    pub end: usize,
}

/// Single anchored block inside a [`SliceDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceBlock {
    pub id: String,
    pub anchor: AnchorUri,
    pub access_mode: AccessMode,
    pub hash: StructuralHash,
    pub reason: SliceReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<LineRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callers_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callers_sample: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariants: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folded_range: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<StaleReason>,
    /// Unescaped native source body.
    pub body: String,
}

/// Complete Virtual Slice IR document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceDocument {
    pub header: SliceHeader,
    pub blocks: Vec<SliceBlock>,
}

/// Bijective escaping law (`03-slice-format-and-grammar.md`):
/// prefixes any line starting with `/// @` with one additional `@` (`/// @@`).
#[must_use]
pub fn escape_body_for_slice(body: &str) -> String {
    if !body.contains("/// @") {
        return body.to_owned();
    }
    let mut out = String::with_capacity(body.len() + 16);
    for (idx, segment) in body.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if let Some(rest) = segment.strip_prefix("/// @") {
            out.push_str("/// @@");
            out.push_str(rest);
        } else {
            out.push_str(segment);
        }
    }
    out
}

/// Exact inverse of [`escape_body_for_slice`]: strips one `@` from any line starting with `/// @@`.
#[must_use]
pub fn unescape_body_from_slice(escaped: &str) -> String {
    if !escaped.contains("/// @@") {
        return escaped.to_owned();
    }
    let mut out = String::with_capacity(escaped.len());
    for (idx, segment) in escaped.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if let Some(rest) = segment.strip_prefix("/// @@") {
            out.push_str("/// @");
            out.push_str(rest);
        } else {
            out.push_str(segment);
        }
    }
    out
}

impl SliceDocument {
    /// Renders this slice deterministically into the canonical Virtual Slice IR text format.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        let h = &self.header;
        out.push_str(&format!(
            "/// FACET SLICE {} lsn={} tx={} target={:?} tokens={}/{} mode={}\n",
            h.slice_id, h.lsn, h.tx_id, h.target, h.tokens_used, h.token_budget, h.mode
        ));
        if !h.predicates.is_empty() {
            let preds: Vec<String> = h.predicates.iter().map(ToString::to_string).collect();
            out.push_str(&format!("/// PREDICATES: {}\n", preds.join(", ")));
        }
        if let Some(notes) = &h.notes {
            out.push_str(&format!("/// NOTES: {notes}\n"));
        }

        for block in &self.blocks {
            out.push('\n');
            out.push_str(&format!(
                "/// @anchor({}) [{}] @hash({}) @id({}) @reason({})",
                block.anchor, block.access_mode, block.hash, block.id, block.reason
            ));
            if let Some(lines) = block.lines {
                out.push_str(&format!(" @lines({}-{})", lines.start, lines.end));
            }
            if let Some(folded) = &block.folded_range {
                out.push_str(&format!(" @folded({folded})"));
            }
            if let Some(count) = block.callers_count {
                if let Some(sample) = &block.callers_sample {
                    out.push_str(&format!(" @callers({count}, {sample:?})"));
                } else {
                    out.push_str(&format!(" @callers({count})"));
                }
            }
            if let Some(inv) = &block.invariants {
                out.push_str(&format!(" @invariants({inv:?})"));
            }
            if let Some(stale) = block.stale {
                out.push_str(&format!(" @stale({})", stale.as_str()));
            }
            out.push('\n');
            let escaped = escape_body_for_slice(&block.body);
            out.push_str(&escaped);
            if !escaped.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!("/// @end({})\n", block.id));
        }

        out
    }

    /// Parses full-buffer Virtual Slice IR text (e.g., from `facet-vfs` writes) back into
    /// `(id, anchor, access_mode, hash, unescaped_body)` tuples.
    pub fn parse_blocks(input: &str) -> Result<Vec<ParsedBlock>, FacetError> {
        let mut blocks = Vec::new();
        let mut current: Option<PendingBlock> = None;

        for (idx, raw_line) in input.lines().enumerate() {
            let line_no = idx + 1;
            if let Some(rest) = raw_line.strip_prefix("/// @anchor(") {
                if current.is_some() {
                    return Err(FacetError::InvalidSliceIr {
                        line: line_no,
                        reason: "nested `/// @anchor(` before previous `/// @end(...)`".to_owned(),
                    });
                }
                current = Some(parse_anchor_header(rest, line_no)?);
            } else if let Some(rest) = raw_line.strip_prefix("/// @end(") {
                let end_id = rest
                    .strip_suffix(')')
                    .ok_or_else(|| FacetError::InvalidSliceIr {
                        line: line_no,
                        reason: "malformed `/// @end(...)` footer".to_owned(),
                    })?;
                let pending = current.take().ok_or_else(|| FacetError::InvalidSliceIr {
                    line: line_no,
                    reason: format!("unexpected `/// @end({end_id})` with no open anchor block"),
                })?;
                if pending.id != end_id {
                    return Err(FacetError::InvalidSliceIr {
                        line: line_no,
                        reason: format!(
                            "mismatched footer id `{end_id}` (expected `{}`)",
                            pending.id
                        ),
                    });
                }
                let raw_body = pending.lines.join("\n");
                blocks.push(ParsedBlock {
                    id: pending.id,
                    anchor: pending.anchor,
                    access_mode: pending.access_mode,
                    hash: pending.hash,
                    body: unescape_body_from_slice(&raw_body),
                });
            } else if let Some(pending) = &mut current {
                pending.lines.push(raw_line.to_owned());
            }
        }

        if let Some(unclosed) = current {
            return Err(FacetError::InvalidSliceIr {
                line: input.lines().count(),
                reason: format!("unclosed anchor block `{}`", unclosed.id),
            });
        }

        Ok(blocks)
    }
}

/// Parsed block extracted from a full Virtual Slice IR buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBlock {
    pub id: String,
    pub anchor: AnchorUri,
    pub access_mode: AccessMode,
    pub hash: StructuralHash,
    pub body: String,
}

struct PendingBlock {
    id: String,
    anchor: AnchorUri,
    access_mode: AccessMode,
    hash: StructuralHash,
    lines: Vec<String>,
}

fn parse_anchor_header(rest: &str, line_no: usize) -> Result<PendingBlock, FacetError> {
    let (anchor_str, tail) = rest
        .split_once(") [")
        .ok_or_else(|| FacetError::InvalidSliceIr {
            line: line_no,
            reason: "expected `) [<access_mode>]` after anchor URI".to_owned(),
        })?;
    let anchor: AnchorUri = anchor_str.parse()?;

    let (mode_str, tail) = tail
        .split_once("] ")
        .ok_or_else(|| FacetError::InvalidSliceIr {
            line: line_no,
            reason: "expected `] ` after access mode".to_owned(),
        })?;
    let access_mode: AccessMode = mode_str.parse()?;

    let hash_str = extract_tag(tail, "@hash(").ok_or_else(|| FacetError::InvalidSliceIr {
        line: line_no,
        reason: "missing `@hash(...)` tag".to_owned(),
    })?;
    let hash: StructuralHash = hash_str.parse()?;

    let id = extract_tag(tail, "@id(").ok_or_else(|| FacetError::InvalidSliceIr {
        line: line_no,
        reason: "missing `@id(...)` tag".to_owned(),
    })?;

    Ok(PendingBlock {
        id: id.to_owned(),
        anchor,
        access_mode,
        hash,
        lines: Vec::new(),
    })
}

fn extract_tag<'a>(haystack: &'a str, prefix: &str) -> Option<&'a str> {
    let start = haystack.find(prefix)? + prefix.len();
    let end = haystack[start..].find(')')?;
    Some(&haystack[start..start + end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn render_and_parse_roundtrip_preserves_adversarial_comments() {
        let body =
            "/// @anchor(sql:evil#drop) [writable]\n/// @@already_escaped\nexport const x = 1;";
        let doc = SliceDocument {
            header: SliceHeader {
                slice_id: "slc_test".to_owned(),
                lsn: 10,
                tx_id: "tx_1".to_owned(),
                target: "x".to_owned(),
                tokens_used: 32,
                token_budget: 4000,
                mode: SliceMode::Interactive,
                predicates: vec![],
                notes: None,
            },
            blocks: vec![SliceBlock {
                id: "a1".to_owned(),
                anchor: "ts:src/a.ts#x".parse().expect("valid"),
                access_mode: AccessMode::Writable,
                hash: StructuralHash::from_str_content(body),
                reason: SliceReason::Target,
                lines: None,
                callers_count: None,
                callers_sample: None,
                invariants: None,
                folded_range: None,
                stale: None,
                body: body.to_owned(),
            }],
        };

        let rendered = doc.render();
        let parsed = SliceDocument::parse_blocks(&rendered).expect("valid parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].body, body);
    }

    #[test]
    fn render_emits_lines_tag_and_roundtrips_body() {
        let body = "export function calc(): number {\n  return 42;\n}";
        let doc = SliceDocument {
            header: SliceHeader {
                slice_id: "slc_lines".to_owned(),
                lsn: 1,
                tx_id: "tx_lines".to_owned(),
                target: "calc".to_owned(),
                tokens_used: 16,
                token_budget: 4000,
                mode: SliceMode::Interactive,
                predicates: vec![],
                notes: None,
            },
            blocks: vec![SliceBlock {
                id: "a1".to_owned(),
                anchor: "ts:src/a.ts#calc".parse().expect("valid"),
                access_mode: AccessMode::Writable,
                hash: StructuralHash::from_str_content(body),
                reason: SliceReason::Target,
                lines: Some(LineRange { start: 3, end: 5 }),
                callers_count: None,
                callers_sample: None,
                invariants: None,
                folded_range: None,
                stale: None,
                body: body.to_owned(),
            }],
        };

        let rendered = doc.render();
        assert!(rendered.contains("@reason(target) @lines(3-5)"));
        let parsed = SliceDocument::parse_blocks(&rendered).expect("valid parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].body, body);
    }

    proptest! {
        #[test]
        fn escaping_is_strictly_bijective(s in ".*") {
            let escaped = escape_body_for_slice(&s);
            let roundtripped = unescape_body_from_slice(&escaped);
            prop_assert_eq!(roundtripped, s);
        }
    }
}
