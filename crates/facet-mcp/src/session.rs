use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

/// Per-connection MCP session state tracking client identity and open transaction ownership
/// so dropped/crashed agent connections automatically abort their orphaned transactions.
pub struct SessionCtx {
    pub session_id: String,
    agent_label: Mutex<String>,
    owned_txs: Mutex<BTreeSet<String>>,
    /// Resource URI -> subscription id, registered through `subscriptions/listen`. The id is
    /// the JSON value the client will see on every notification of that subscription.
    subscriptions: Mutex<BTreeMap<String, serde_json::Value>>,
}

impl SessionCtx {
    #[must_use]
    pub fn new() -> Self {
        let session_id = ulid::Ulid::new().to_string();
        let short = short_suffix(&session_id);
        Self {
            session_id,
            agent_label: Mutex::new(format!("agent-{short}")),
            owned_txs: Mutex::new(BTreeSet::new()),
            subscriptions: Mutex::new(BTreeMap::new()),
        }
    }

    /// Registers `uris` under `subscription_id`; a later subscription to the same URI wins.
    pub fn subscribe(
        &self,
        subscription_id: &serde_json::Value,
        uris: impl IntoIterator<Item = String>,
    ) {
        if let Ok(mut guard) = self.subscriptions.lock() {
            for uri in uris {
                guard.insert(uri, subscription_id.clone());
            }
        }
    }

    /// Ends the subscription to `uri`, if there is one.
    pub fn unsubscribe(&self, uri: &str) {
        if let Ok(mut guard) = self.subscriptions.lock() {
            guard.remove(uri);
        }
    }

    #[must_use]
    pub fn has_subscriptions(&self) -> bool {
        self.subscriptions.lock().is_ok_and(|g| !g.is_empty())
    }

    /// Every subscribed resource URI with its subscription id.
    #[must_use]
    pub fn subscriptions(&self) -> Vec<(String, serde_json::Value)> {
        self.subscriptions
            .lock()
            .map(|g| {
                g.iter()
                    .map(|(uri, id)| (uri.clone(), id.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[must_use]
    pub fn agent_label(&self) -> String {
        self.agent_label
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| format!("agent-{}", short_suffix(&self.session_id)))
    }

    pub fn set_client_name(&self, raw_name: &str) {
        let sanitized = sanitize_client_name(raw_name);
        if sanitized.is_empty() {
            return;
        }
        let short = short_suffix(&self.session_id);
        if let Ok(mut guard) = self.agent_label.lock() {
            *guard = format!("{sanitized}-{short}");
        }
    }

    pub fn track_tx(&self, tx_id: &str) {
        if let Ok(mut guard) = self.owned_txs.lock() {
            guard.insert(tx_id.to_owned());
        }
    }

    pub fn untrack_tx(&self, tx_id: &str) {
        if let Ok(mut guard) = self.owned_txs.lock() {
            guard.remove(tx_id);
        }
    }

    #[must_use]
    pub fn owns(&self, tx_id: &str) -> bool {
        self.owned_txs
            .lock()
            .is_ok_and(|guard| guard.contains(tx_id))
    }

    #[must_use]
    pub fn owned_txs(&self) -> Vec<String> {
        self.owned_txs
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }
}

impl Default for SessionCtx {
    fn default() -> Self {
        Self::new()
    }
}

fn short_suffix(ulid: &str) -> String {
    let start = ulid.len().saturating_sub(6);
    ulid[start..].to_ascii_lowercase()
}

fn sanitize_client_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::SessionCtx;

    #[test]
    fn session_ctx_generates_unique_label_and_tracks_txs() {
        let s = SessionCtx::new();
        assert!(s.agent_label().starts_with("agent-"));

        s.set_client_name("Agent_One/CLI");
        assert!(s.agent_label().starts_with("agent-one-cli-"));

        s.track_tx("tx_1");
        s.track_tx("tx_2");
        assert_eq!(s.owned_txs(), vec!["tx_1".to_owned(), "tx_2".to_owned()]);
        s.untrack_tx("tx_1");
        assert_eq!(s.owned_txs(), vec!["tx_2".to_owned()]);
    }
}
