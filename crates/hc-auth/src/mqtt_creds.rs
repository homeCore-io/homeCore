//! MQTT credential store: per-client password + publish/subscribe ACLs.

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Credential record for a single MQTT client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MqttCredential {
    pub client_id: String,
    /// bcrypt hash of the plaintext password.
    pub password_hash: String,
    pub allow_pub: Vec<String>,
    pub allow_sub: Vec<String>,
}

/// In-memory MQTT credential store.
#[derive(Default)]
pub struct MqttCredStore {
    entries: Vec<MqttCredential>,
}

impl MqttCredStore {
    pub fn new(entries: Vec<MqttCredential>) -> Self {
        Self { entries }
    }

    /// Hash a plaintext password with bcrypt and return the hash.
    pub fn hash_password(password: &str) -> Result<String> {
        bcrypt::hash(password, bcrypt::DEFAULT_COST)
            .map_err(|e| anyhow::anyhow!("bcrypt error: {e}"))
    }

    /// Authenticate a client by ID and plaintext password.
    pub fn authenticate(&self, client_id: &str, password: &str) -> bool {
        let Some(cred) = self.entries.iter().find(|c| c.client_id == client_id) else {
            return false;
        };
        bcrypt::verify(password, &cred.password_hash).unwrap_or(false)
    }

    /// Check whether `client_id` may publish to `topic`.
    pub fn can_publish(&self, client_id: &str, topic: &str) -> bool {
        let Some(cred) = self.entries.iter().find(|c| c.client_id == client_id) else {
            return false;
        };
        cred.allow_pub.iter().any(|pat| topic_matches(pat, topic))
    }

    /// Check whether `client_id` may subscribe to `topic_filter`.
    pub fn can_subscribe(&self, client_id: &str, topic_filter: &str) -> bool {
        let Some(cred) = self.entries.iter().find(|c| c.client_id == client_id) else {
            return false;
        };
        cred.allow_sub
            .iter()
            .any(|pat| topic_matches(pat, topic_filter))
    }
}

/// MQTT wildcard matching for ACL patterns.
///
/// `topic` may be a subscription filter, with wildcards of its own. A pattern's
/// `+` stands for one level, so it covers a filter's `+` but never its `#`,
/// which reaches every level below: `a/+` allowing a subscription to `a/#`
/// handed out `a/b/c` and everything deeper.
fn topic_matches(pattern: &str, topic: &str) -> bool {
    let mut pparts = pattern.split('/');
    let mut tparts = topic.split('/');
    loop {
        match (pparts.next(), tparts.next()) {
            (Some("#"), _) => return true,
            (Some("+"), Some(t)) if t != "#" => continue,
            (Some(p), Some(t)) if p == t => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(allow_sub: &[&str]) -> MqttCredStore {
        MqttCredStore::new(vec![MqttCredential {
            client_id: "c".into(),
            password_hash: String::new(),
            allow_pub: allow_sub.iter().map(|s| s.to_string()).collect(),
            allow_sub: allow_sub.iter().map(|s| s.to_string()).collect(),
        }])
    }

    #[test]
    fn a_single_level_wildcard_does_not_cover_a_multi_level_one() {
        let s = store(&["homecore/devices/+/state"]);
        assert!(s.can_subscribe("c", "homecore/devices/lamp/state"));
        assert!(s.can_subscribe("c", "homecore/devices/+/state"));
        assert!(!s.can_subscribe("c", "homecore/devices/#"));
        let s = store(&["homecore/plugins/a/+"]);
        assert!(!s.can_subscribe("c", "homecore/plugins/a/#"));
        assert!(s.can_publish("c", "homecore/plugins/a/x"));
        assert!(!s.can_publish("c", "homecore/plugins/a/x/y"));
        // A pattern's `#` still covers anything below it.
        let s = store(&["homecore/#"]);
        assert!(s.can_subscribe("c", "homecore/plugins/#"));
    }

    #[test]
    fn a_literal_level_does_not_cover_a_wildcard() {
        let s = store(&["homecore/devices/lamp/state"]);
        assert!(!s.can_subscribe("c", "homecore/devices/+/state"));
        assert!(!s.can_subscribe("c", "homecore/#"));
    }
}
