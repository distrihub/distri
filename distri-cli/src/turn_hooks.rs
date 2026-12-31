//! Turn lifecycle hook reporter for `distri tui` and headless CLI runners.
//!
//! Emits deterministic turn lifecycle notifications (`begin` / `end` / `aborted` / `blocked`)
//! to any configured sink without blocking or failing the user's session:
//!
//! 1. **Canopy `/turn` integration** (auto-detected when `CANOPY_HUB` and `CANOPY_SESSION` are
//!    present in the environment, reading the bearer token from `CANOPY_TOKEN` or
//!    `CANOPY_TOKEN_FILE`).
//! 2. **HTTP webhook** (`DISTRI_TURN_HOOK_URL`): POSTs a JSON payload `{ event, turn_id,
//!    thread_id, task_id, reason, stop_reason, prompt, said, why }`.
//! 3. **Shell command hook** (`DISTRI_TURN_HOOK_CMD`): runs a command with the JSON payload on
//!    stdin and `DISTRI_TURN_EVENT`, `DISTRI_TURN_ID`, `DISTRI_THREAD_ID` in its environment.

use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

const HOOK_TIMEOUT: Duration = Duration::from_secs(3);

/// Canonical turn lifecycle event reported by CLI/TUI runners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TurnHookEvent {
    TurnStarted {
        turn_id: String,
        thread_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    TurnEnded {
        turn_id: String,
        thread_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        success: bool,
        stop_reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        said: Option<String>,
    },
    TurnAborted {
        turn_id: String,
        thread_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        reason: String,
    },
    TurnBlocked {
        turn_id: String,
        thread_id: String,
        why: String,
    },
}

impl TurnHookEvent {
    pub fn event_name(&self) -> &'static str {
        match self {
            TurnHookEvent::TurnStarted { .. } => "turn_started",
            TurnHookEvent::TurnEnded { .. } => "turn_ended",
            TurnHookEvent::TurnAborted { .. } => "turn_aborted",
            TurnHookEvent::TurnBlocked { .. } => "turn_blocked",
        }
    }

    pub fn turn_id(&self) -> &str {
        match self {
            TurnHookEvent::TurnStarted { turn_id, .. }
            | TurnHookEvent::TurnEnded { turn_id, .. }
            | TurnHookEvent::TurnAborted { turn_id, .. }
            | TurnHookEvent::TurnBlocked { turn_id, .. } => turn_id,
        }
    }

    pub fn thread_id(&self) -> &str {
        match self {
            TurnHookEvent::TurnStarted { thread_id, .. }
            | TurnHookEvent::TurnEnded { thread_id, .. }
            | TurnHookEvent::TurnAborted { thread_id, .. }
            | TurnHookEvent::TurnBlocked { thread_id, .. } => thread_id,
        }
    }

    /// Translate into Canopy's `POST /api/v4/sessions/{id}/turn` payload shape.
    pub fn to_canopy_turn_body(&self) -> serde_json::Value {
        match self {
            TurnHookEvent::TurnStarted {
                turn_id, prompt, ..
            } => {
                let mut body = json!({
                    "event": "begin",
                    "turn": turn_id,
                });
                if let Some(p) = prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    body["prompt"] = json!(p);
                }
                body
            }
            TurnHookEvent::TurnEnded { turn_id, said, .. } => {
                let mut body = json!({
                    "event": "end",
                    "turn": turn_id,
                });
                if let Some(s) = said.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    body["said"] = json!(s);
                }
                body
            }
            TurnHookEvent::TurnAborted { turn_id, .. } => json!({
                "event": "aborted",
                "turn": turn_id,
            }),
            TurnHookEvent::TurnBlocked { turn_id, why, .. } => json!({
                "event": "blocked",
                "turn": turn_id,
                "why": why,
            }),
        }
    }
}

#[derive(Debug, Clone)]
struct CanopySink {
    url: String,
    token: Option<String>,
}

/// Configured set of turn-hook sinks (Canopy, HTTP webhook, CLI command).
#[derive(Debug, Clone, Default)]
pub struct TurnHookReporter {
    canopy: Option<CanopySink>,
    webhook_url: Option<String>,
    command: Option<String>,
}

impl TurnHookReporter {
    /// Discover configured sinks from the current process environment.
    pub fn from_env() -> Self {
        let canopy_hub = std::env::var("CANOPY_HUB")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        let canopy_session = std::env::var("CANOPY_SESSION")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let canopy_token = std::env::var("CANOPY_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("CANOPY_TOKEN_FILE")
                    .ok()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });

        let canopy = match (canopy_hub, canopy_session) {
            (Some(hub), Some(session)) => Some(CanopySink {
                url: format!("{hub}/api/v4/sessions/{session}/turn"),
                token: canopy_token,
            }),
            _ => None,
        };

        let webhook_url = std::env::var("DISTRI_TURN_HOOK_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let command = std::env::var("DISTRI_TURN_HOOK_CMD")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Self {
            canopy,
            webhook_url,
            command,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.canopy.is_some() || self.webhook_url.is_some() || self.command.is_some()
    }

    /// Fire-and-forget emit to all configured sinks. Errors are logged at debug level
    /// and never disrupt the TUI or agent session.
    pub async fn emit(&self, event: &TurnHookEvent) {
        if !self.is_enabled() {
            return;
        }
        let client = reqwest::Client::builder()
            .timeout(HOOK_TIMEOUT)
            .build()
            .ok();

        if let (Some(sink), Some(client)) = (&self.canopy, &client) {
            let mut req = client.post(&sink.url).json(&event.to_canopy_turn_body());
            if let Some(tok) = &sink.token {
                req = req.bearer_auth(tok);
            }
            if let Err(e) = req.send().await {
                tracing::debug!(error = %e, url = %sink.url, "canopy turn hook post failed");
            }
        }

        if let (Some(url), Some(client)) = (&self.webhook_url, &client) {
            if let Err(e) = client.post(url).json(event).send().await {
                tracing::debug!(error = %e, url = %url, "distri turn webhook post failed");
            }
        }

        if let Some(cmd) = &self.command {
            let payload = serde_json::to_vec(event).unwrap_or_default();
            let mut child = match tokio::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .env("DISTRI_TURN_EVENT", event.event_name())
                .env("DISTRI_TURN_ID", event.turn_id())
                .env("DISTRI_THREAD_ID", event.thread_id())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(e) => {
                    tracing::debug!(error = %e, cmd = %cmd, "distri turn hook command failed to spawn");
                    return;
                }
            };
            if let Some(mut stdin) = child.stdin.take() {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(&payload).await;
                let _ = stdin.shutdown().await;
            }
            let _ = tokio::time::timeout(HOOK_TIMEOUT, child.wait()).await;
        }
    }
}

/// Queue a prompt in FIFO order without inserting duplicates of either the active prompt
/// or an already queued prompt (matches Canopy's `AcpSessionBroker::enqueue_unique`).
pub fn enqueue_unique(
    active_prompt: Option<&str>,
    queue: &mut VecDeque<String>,
    prompt: String,
) -> bool {
    if active_prompt == Some(prompt.as_str()) || queue.iter().any(|existing| existing == &prompt) {
        return false;
    }
    queue.push_back(prompt);
    true
}

/// Promote a redirect prompt to the front of the queue, removing any existing duplicate copy first.
pub fn promote_redirect(queue: &mut VecDeque<String>, redirect: String) {
    queue.retain(|existing| existing != &redirect);
    queue.push_front(redirect);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canopy_turn_payload_maps_all_lifecycle_states() {
        let start = TurnHookEvent::TurnStarted {
            turn_id: "t-1".into(),
            thread_id: "th-1".into(),
            prompt: Some("fix tests".into()),
        };
        assert_eq!(
            start.to_canopy_turn_body(),
            json!({"event": "begin", "turn": "t-1", "prompt": "fix tests"})
        );

        let end = TurnHookEvent::TurnEnded {
            turn_id: "t-1".into(),
            thread_id: "th-1".into(),
            task_id: Some("task-1".into()),
            success: true,
            stop_reason: "completed".into(),
            said: Some("All green".into()),
        };
        assert_eq!(
            end.to_canopy_turn_body(),
            json!({"event": "end", "turn": "t-1", "said": "All green"})
        );

        let aborted = TurnHookEvent::TurnAborted {
            turn_id: "t-1".into(),
            thread_id: "th-1".into(),
            task_id: Some("task-1".into()),
            reason: "user_cancelled".into(),
        };
        assert_eq!(
            aborted.to_canopy_turn_body(),
            json!({"event": "aborted", "turn": "t-1"})
        );

        let blocked = TurnHookEvent::TurnBlocked {
            turn_id: "t-1".into(),
            thread_id: "th-1".into(),
            why: "Need approval".into(),
        };
        assert_eq!(
            blocked.to_canopy_turn_body(),
            json!({"event": "blocked", "turn": "t-1", "why": "Need approval"})
        );
    }

    #[test]
    fn enqueue_unique_and_promote_redirect_deduplicate_cleanly() {
        let mut q = VecDeque::new();
        assert!(!enqueue_unique(Some("same"), &mut q, "same".into()));
        assert!(q.is_empty());

        assert!(enqueue_unique(Some("active"), &mut q, "first".into()));
        assert!(!enqueue_unique(Some("active"), &mut q, "first".into()));
        assert!(enqueue_unique(Some("active"), &mut q, "second".into()));
        assert_eq!(q, VecDeque::from(["first".to_string(), "second".to_string()]));

        promote_redirect(&mut q, "second".into());
        assert_eq!(q, VecDeque::from(["second".to_string(), "first".to_string()]));
    }
}
