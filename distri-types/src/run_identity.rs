//! Who a run acts as, beyond its owner.
//!
//! A run's `user_id` is its owner: for a run started with an end-user or
//! embed token, that is the admin who issued the token, so it cannot tell two
//! end users of one admin apart. [`RunIdentity`] carries the end user's key,
//! set by the host at its edge from the verified token (never from a request
//! parameter), into every tool call and every child task of the run, and
//! across a durable run's segments (`RunPrincipal::identity`).
//!
//! A run started by the owner itself (a member, an API key, a schedule, a
//! bot) has no end-user key and keeps the owner's scope.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunIdentity {
    /// The host's end-user key (cloud: `user:<provider>:<external id>` or
    /// `embed:<client id>`), or `None` for a run in the owner's own scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_user_key: Option<String>,
}

impl RunIdentity {
    /// The identity of a run started by the end user `key`.
    pub fn end_user(key: impl Into<String>) -> Self {
        Self {
            end_user_key: Some(key.into()),
        }
    }

    /// Whether the run acts for an end user rather than its owner.
    pub fn is_end_user(&self) -> bool {
        self.end_user_key.is_some()
    }

    /// The key a per-user connection session is stored under for this run:
    /// `eu:<sha256 of the end-user key>` for an end user, else the owner's
    /// `user_id`. The end-user key is hashed so it never appears in a store
    /// key, and the `eu:` prefix keeps it apart from every user id.
    pub fn session_user(&self, user_id: &str) -> String {
        match &self.end_user_key {
            Some(key) => end_user_session_key(key),
            None => user_id.to_string(),
        }
    }
}

/// `eu:<hex sha256(key)>`: the session key of the end user `key`.
pub fn end_user_session_key(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut out = String::with_capacity(3 + 64);
    out.push_str("eu:");
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_users_of_one_owner_get_different_session_keys() {
        let a = RunIdentity::end_user("user:zippy:t1").session_user("admin");
        let b = RunIdentity::end_user("user:zippy:t2").session_user("admin");
        assert_ne!(a, b);
        assert!(a.starts_with("eu:") && a.len() == 67);
        assert!(!a.contains("zippy"));
    }

    #[test]
    fn a_durable_principal_keeps_the_end_user() {
        let p = crate::RunPrincipal {
            user_id: "admin".into(),
            identity: RunIdentity::end_user("user:zippy:t1"),
            ..Default::default()
        };
        let back: crate::RunPrincipal =
            serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back.identity, p.identity);
        // A principal stored before the field existed is the owner's.
        let old: crate::RunPrincipal = serde_json::from_str(r#"{"user_id":"admin"}"#).unwrap();
        assert!(!old.identity.is_end_user());
    }

    #[test]
    fn the_owner_keeps_its_user_id() {
        assert_eq!(RunIdentity::default().session_user("admin"), "admin");
    }
}
