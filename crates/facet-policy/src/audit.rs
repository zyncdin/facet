use facet_core::{AccessMode, AnchorUri, StructuralHash};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AuditEventKind {
    TxMounted,
    TxCommitted,
    TxUndone,
    TxAborted,
    PolicyRejected,
    SsiConflict,
    ExternalHumanEdit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutatedAnchorAudit {
    pub anchor: AnchorUri,
    pub mode: AccessMode,
    pub before_hash: StructuralHash,
    pub after_hash: StructuralHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesized_file: Option<String>,
}

/// Single hash-chained immutable audit entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub event: AuditEventKind,
    pub tx_id: String,
    pub agent_id: String,
    pub agent_role: String,
    pub snapshot_lsn: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_lsn: Option<u64>,
    #[serde(default)]
    pub mutated_anchors: Vec<MutatedAnchorAudit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub prev_entry_hash: String,
    pub entry_hash: String,
}

/// In-memory tamper-evident BLAKE3 hash-chained audit ledger (persisted by `facet-mvcc`).
#[derive(Debug, Default, Clone)]
pub struct AuditLedger {
    entries: Vec<AuditEntry>,
}

impl AuditLedger {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn from_entries(entries: Vec<AuditEntry>) -> Self {
        Self { entries }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append(
        &mut self,
        event: AuditEventKind,
        tx_id: impl Into<String>,
        agent_id: impl Into<String>,
        agent_role: impl Into<String>,
        snapshot_lsn: u64,
        commit_lsn: Option<u64>,
        mutated_anchors: Vec<MutatedAnchorAudit>,
        note: Option<String>,
    ) -> &AuditEntry {
        let seq = self.entries.len() as u64 + 1;
        let prev_entry_hash = self
            .entries
            .last()
            .map(|e| e.entry_hash.clone())
            .unwrap_or_else(|| "000000000000".to_owned());
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let mut entry = AuditEntry {
            seq,
            timestamp_ms,
            event,
            tx_id: tx_id.into(),
            agent_id: agent_id.into(),
            agent_role: agent_role.into(),
            snapshot_lsn,
            commit_lsn,
            mutated_anchors,
            note,
            prev_entry_hash,
            entry_hash: String::new(),
        };
        entry.entry_hash = compute_entry_hash(&entry);
        self.entries.push(entry);
        self.entries.last().expect("entry was just pushed")
    }

    #[must_use]
    pub fn entries(&self) -> &[AuditEntry] {
        &self.entries
    }

    /// Verifies cryptographic hash-chain integrity across the full ledger.
    #[must_use]
    pub fn verify_chain(&self) -> bool {
        let mut expected_prev = "000000000000".to_owned();
        for entry in &self.entries {
            if entry.prev_entry_hash != expected_prev {
                return false;
            }
            if compute_entry_hash(entry) != entry.entry_hash {
                return false;
            }
            expected_prev = entry.entry_hash.clone();
        }
        true
    }
}

fn compute_entry_hash(entry: &AuditEntry) -> String {
    let mut clone = entry.clone();
    clone.entry_hash.clear();
    let payload = serde_json::to_vec(&clone).unwrap_or_default();
    let digest = blake3::hash(&payload);
    digest.to_hex().as_str()[..16].to_owned()
}

#[cfg(test)]
mod tests {
    use super::{AuditEventKind, AuditLedger};

    #[test]
    fn hash_chain_validates_and_detects_tamper() {
        let mut ledger = AuditLedger::new();
        ledger.append(
            AuditEventKind::TxMounted,
            "tx_1",
            "agent-1",
            "default_worker",
            1,
            None,
            vec![],
            None,
        );
        ledger.append(
            AuditEventKind::TxCommitted,
            "tx_1",
            "agent-1",
            "default_worker",
            1,
            Some(2),
            vec![],
            None,
        );
        assert!(ledger.verify_chain());

        let mut tampered = ledger.entries().to_vec();
        tampered[0].agent_id = "evil".to_owned();
        assert!(!AuditLedger::from_entries(tampered).verify_chain());
    }
}
