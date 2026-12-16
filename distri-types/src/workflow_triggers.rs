//! Unified workflow trigger taxonomy.
//!
//! Replaces two earlier trigger types that disagreed about shape and
//! scope (`configuration::Trigger` and `channel_commands::ChannelTrigger`
//! — both now deleted). [`WorkflowTrigger`] folds channel triggers
//! (`Slash`/`Callback`/`Message`), agent-level triggers
//! (`Manual`/`Schedule`), and the spec's new variants — `Webhook`,
//! `Event`, `Tool` (workflow exposed as an A2A skill) — into one
//! enum **attached to entry points**. Every trigger either starts a
//! new run or resumes a parked one (event-correlated-by-task —
//! handled through `WorkflowStore.wait_task_id`).

use crate::channels::ChannelProvider;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

fn default_true() -> bool {
    true
}

/// How a workflow run is reached. Lives on an `EntryPoint` (see
/// `distri-workflow`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowTrigger {
    /// Direct API / UI invocation. The implicit default when no
    /// triggers are declared on an entry point.
    Manual,

    /// Cron-based scheduled execution.
    Schedule {
        /// Cron expression, e.g. "0 * * * *" (every hour).
        cron: String,
        /// IANA timezone, e.g. "America/Los_Angeles". Defaults to UTC.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        #[serde(default = "default_true")]
        enabled: bool,
        /// Default input passed to the workflow on each scheduled run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
        /// Where the run's `Reply` steps are delivered. `None` keeps the
        /// output in the run record only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deliver_to: Option<ScheduleDelivery>,
    },

    /// A channel slash command. `args` names positional params.
    Slash {
        name: String,
        #[serde(default)]
        aliases: Vec<String>,
        /// Restrict to these providers; empty = all.
        #[serde(default)]
        channels: Vec<ChannelProvider>,
        #[serde(default)]
        args: Vec<String>,
    },

    /// A channel callback-button tap. `callback_data` is `wf:<id>`
    /// or `wf:<id>:<value>`; `<value>` becomes `input[arg]`.
    Callback {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arg: Option<String>,
    },

    /// The catch-all for non-command free text on a channel.
    Message {},

    /// Generic inbound HTTP from a 3rd-party service (not a channel
    /// platform's bot webhook). Verified via [`WebhookAuth`].
    Webhook {
        /// URL path suffix mounted at `/v1/workflows/webhook/{path}`.
        path: String,
        /// Methods accepted. Empty = `POST` only.
        #[serde(default)]
        methods: Vec<String>,
        #[serde(default)]
        auth: WebhookAuth,
        #[serde(default)]
        response: WebhookResponse,
        /// Where the run's outcome is posted when it ends (done, failed,
        /// timed out, declined), signed with the named connection's secret.
        /// The host decides which addresses it will reach.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        callback: Option<WebhookCallback>,
    },

    /// Internal event-bus subscription. The workflow starts (or
    /// resumes a parked task waiting on this topic) when a matching
    /// event is published.
    Event {
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filter: Option<serde_json::Value>,
    },

    /// The workflow exposed as an A2A skill on the agent card. An
    /// external agent invokes it with `message/send`; the workflow's
    /// final result is the tool result.
    Tool {
        name: String,
        description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_schema: Option<serde_json::Value>,
    },
}

/// Where a scheduled run sends what it says. A scheduled run has no inbound
/// conversation to answer, so a channel target is named up front.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScheduleDelivery {
    /// Post every `Reply` step to this conversation (`channels.id`).
    Channel { channel_id: uuid::Uuid },
}

/// Verification scheme for a generic webhook trigger. Reuses the
/// connection model — no separate credential store.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WebhookAuth {
    /// No verification (use only when the source is the public
    /// internet AND the workflow side-effects are safe to trigger).
    #[default]
    None,
    /// HMAC signature in a named header. Secret material comes from
    /// the referenced connection's auth field.
    HmacHeader {
        /// Header name carrying the signature, e.g. `X-Hub-Signature-256`.
        header: String,
        /// Connection whose secret material verifies the header.
        connection_id: uuid::Uuid,
        /// Header carrying the sender's timestamp (unix seconds or milliseconds, or RFC 3339).
        /// The replay window: a delivery older or newer than `tolerance_secs` is refused. It
        /// protects only because the timestamp is signed, so it goes with `signed:
        /// timestamp_dot_body` or `timestamp_body`, never with `body`: with `body` a captured
        /// delivery replays under a fresh timestamp. [`WebhookAuth::validate`] refuses both
        /// mismatched pairs at save.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_header: Option<String>,
        /// What the signature covers. `body` (the default) is today's behaviour and has no
        /// replay window; `timestamp_dot_body` and `timestamp_body` need `timestamp_header`.
        #[serde(default, skip_serializing_if = "HmacSigned::is_body")]
        signed: HmacSigned,
        /// Replay window in seconds, 1 to [`MAX_TOLERANCE_SECS`] (900); none is
        /// [`DEFAULT_TOLERANCE_SECS`] (300). Only with `timestamp_header`. 0 or more than 900 is
        /// refused at save; a host reads the window through [`effective_tolerance_secs`], which
        /// applies the default and clamps to that range before any timestamp arithmetic.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tolerance_secs: Option<u64>,
        /// Header carrying the sender's delivery id. A repeated id is answered with the first
        /// delivery's task and starts nothing. It is not signed, so it is no replay defence: a
        /// host checks it only after the signature (and window) pass, keyed by workspace,
        /// trigger and id, never by the id alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id_header: Option<String>,
    },
    /// Bearer token in `Authorization`. Token comes from the
    /// referenced connection.
    BearerToken { connection_id: uuid::Uuid },
}

/// What an HMAC webhook signature covers.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum HmacSigned {
    /// The raw body only.
    #[default]
    Body,
    /// `<timestamp>.<body>` (Stripe-style).
    TimestampDotBody,
    /// `<timestamp><body>` with nothing between (Zendesk-style).
    TimestampBody,
}

impl HmacSigned {
    pub fn is_body(&self) -> bool {
        matches!(self, HmacSigned::Body)
    }
}

/// Where a webhook-started run posts its outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub struct WebhookCallback {
    /// The address posted to: untrusted input, written by the definition's author. Never
    /// posted to directly (no plain `reqwest::post(url)`). A host:
    /// - takes `https` only, on port 443 unless its admin allows another;
    /// - resolves the host once and refuses it when any address is private, loopback,
    ///   link-local, multicast or unspecified (IPv4, IPv6, and IPv4-mapped IPv6), then
    ///   connects to that same address;
    /// - follows no redirects and gives up after 10 s;
    /// - never logs the full URL.
    ///
    /// It is stored in the definition and shown by its reads, so it carries no credentials:
    /// a URL with userinfo (`https://user:pass@…`) is refused at save
    /// ([`WebhookCallback::validate`]). The secret is the connection's.
    pub url: String,
    /// Connection whose secret signs the callback. A host takes it only when it belongs to
    /// the definition's workspace.
    pub connection_id: uuid::Uuid,
}

/// The longest replay window a webhook may ask for, in seconds.
pub const MAX_TOLERANCE_SECS: u64 = 900;
/// The replay window when a webhook with a `timestamp_header` names no `tolerance_secs`.
pub const DEFAULT_TOLERANCE_SECS: u64 = 300;

/// The replay window to apply for a trigger's `tolerance_secs`: the default when none, and
/// always within 1..=[`MAX_TOLERANCE_SECS`], so a host never does arithmetic on a value
/// outside it (`validate` refuses such a value at save; this holds for stored ones too).
pub fn effective_tolerance_secs(tolerance_secs: Option<u64>) -> u64 {
    tolerance_secs
        .unwrap_or(DEFAULT_TOLERANCE_SECS)
        .clamp(1, MAX_TOLERANCE_SECS)
}

/// An HTTP header name: a non-empty RFC 9110 token.
fn header_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

impl WebhookAuth {
    /// The checks an `hmac_header` passes before its definition is saved: valid header names,
    /// distinct from one another; a timestamp header exactly when the signature covers the
    /// timestamp (so a replay window always protects); a window of 1 to 900 seconds, only
    /// with a timestamp header. Errors name the field, never a value.
    pub fn validate(&self) -> Result<(), String> {
        let WebhookAuth::HmacHeader {
            header,
            timestamp_header,
            signed,
            tolerance_secs,
            id_header,
            ..
        } = self
        else {
            return Ok(());
        };
        if !header_name_ok(header) {
            return Err("hmac_header: `header` is not a valid header name".into());
        }
        let mut seen = vec![header.to_ascii_lowercase()];
        for (field, name) in [
            ("timestamp_header", timestamp_header),
            ("id_header", id_header),
        ] {
            let Some(name) = name else { continue };
            if !header_name_ok(name) {
                return Err(format!("hmac_header: `{field}` is not a valid header name"));
            }
            let lower = name.to_ascii_lowercase();
            if seen.contains(&lower) {
                return Err(format!(
                    "hmac_header: `{field}` must differ from the signature header and the other header fields"
                ));
            }
            seen.push(lower);
        }
        match (timestamp_header.is_some(), signed.is_body()) {
            (true, true) => {
                return Err(
                    "hmac_header: `timestamp_header` needs `signed: timestamp_dot_body` or \
                     `timestamp_body`; with `body` the timestamp is not signed and a captured \
                     delivery replays under a fresh one"
                        .into(),
                );
            }
            (false, false) => {
                return Err(
                    "hmac_header: a `signed` that covers the timestamp needs `timestamp_header`"
                        .into(),
                );
            }
            _ => {}
        }
        match tolerance_secs {
            Some(_) if timestamp_header.is_none() => {
                Err("hmac_header: `tolerance_secs` needs `timestamp_header`".into())
            }
            Some(t) if *t == 0 || *t > MAX_TOLERANCE_SECS => Err(format!(
                "hmac_header: `tolerance_secs` must be 1 to {MAX_TOLERANCE_SECS}"
            )),
            _ => Ok(()),
        }
    }
}

impl WebhookCallback {
    /// The checks a callback passes before its definition is saved: an absolute `https` URL
    /// with a host and no userinfo. Errors never repeat the URL. Where it resolves to, and its
    /// port, are the host's checks when it posts.
    pub fn validate(&self) -> Result<(), String> {
        let url = url::Url::parse(self.url.trim())
            .map_err(|_| "callback: `url` is not a valid URL".to_string())?;
        if url.scheme() != "https" {
            return Err("callback: `url` must be https".into());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(
                "callback: `url` must not carry credentials (user:pass@); the secret is the connection's"
                    .into(),
            );
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err("callback: `url` has no host".into());
        }
        Ok(())
    }
}

impl WorkflowTrigger {
    /// The checks a trigger passes before its definition is saved (a webhook's auth and
    /// callback); other kinds have none here.
    pub fn validate(&self) -> Result<(), String> {
        if let WorkflowTrigger::Webhook { auth, callback, .. } = self {
            auth.validate()?;
            if let Some(cb) = callback {
                cb.validate()?;
            }
        }
        Ok(())
    }
}

/// How the webhook HTTP response is shaped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[derive(Default)]
pub enum WebhookResponse {
    /// 202 returned immediately; the workflow runs async.
    #[default]
    Ack,
    /// Wait for the workflow to run a `RespondToTrigger` step and
    /// return its body; times out after `timeout_secs`.
    Sync {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_trigger_round_trips() {
        let json = serde_json::json!({
            "type": "slash",
            "name": "/join",
            "aliases": ["/continue"],
            "channels": ["telegram"],
            "args": ["code"]
        });
        let t: WorkflowTrigger = serde_json::from_value(json.clone()).unwrap();
        assert!(matches!(t, WorkflowTrigger::Slash { .. }));
        assert_eq!(serde_json::to_value(&t).unwrap(), json);
    }

    #[test]
    fn manual_trigger_round_trips() {
        let json = serde_json::json!({"type": "manual"});
        let t: WorkflowTrigger = serde_json::from_value(json.clone()).unwrap();
        assert!(matches!(t, WorkflowTrigger::Manual));
        assert_eq!(serde_json::to_value(&t).unwrap(), json);
    }

    #[test]
    fn webhook_trigger_round_trips() {
        let wt = WorkflowTrigger::Webhook {
            path: "github".into(),
            methods: vec!["POST".into()],
            auth: WebhookAuth::HmacHeader {
                header: "X-Hub-Signature-256".into(),
                connection_id: uuid::Uuid::new_v4(),
                timestamp_header: None,
                signed: HmacSigned::Body,
                tolerance_secs: None,
                id_header: None,
            },
            response: WebhookResponse::Ack,
            callback: None,
        };
        let json = serde_json::to_value(&wt).unwrap();
        let back: WorkflowTrigger = serde_json::from_value(json).unwrap();
        assert_eq!(back, wt);
    }

    #[test]
    fn old_webhook_definition_loads_and_writes_back_unchanged() {
        let id = uuid::Uuid::new_v4();
        let json = serde_json::json!({
            "type": "webhook",
            "path": "github",
            "methods": ["POST"],
            "auth": {"type": "hmac_header", "header": "X-Hub-Signature-256", "connection_id": id},
            "response": {"type": "ack"}
        });
        let t: WorkflowTrigger = serde_json::from_value(json.clone()).unwrap();
        match &t {
            WorkflowTrigger::Webhook { auth, callback, .. } => {
                assert!(callback.is_none());
                assert_eq!(
                    auth,
                    &WebhookAuth::HmacHeader {
                        header: "X-Hub-Signature-256".into(),
                        connection_id: id,
                        timestamp_header: None,
                        signed: HmacSigned::Body,
                        tolerance_secs: None,
                        id_header: None,
                    }
                );
            }
            other => panic!("not a webhook: {other:?}"),
        }
        assert_eq!(serde_json::to_value(&t).unwrap(), json);
    }

    #[test]
    fn webhook_replay_window_and_callback_round_trip() {
        let json = serde_json::json!({
            "type": "webhook",
            "path": "desk",
            "methods": [],
            "auth": {
                "type": "hmac_header",
                "header": "X-Desk-Signature",
                "connection_id": uuid::Uuid::new_v4(),
                "timestamp_header": "X-Desk-Timestamp",
                "signed": "timestamp_body",
                "tolerance_secs": 600,
                "id_header": "X-Desk-Delivery"
            },
            "response": {"type": "ack"},
            "callback": {"url": "https://desk.example.com/hook", "connection_id": uuid::Uuid::new_v4()}
        });
        let t: WorkflowTrigger = serde_json::from_value(json.clone()).unwrap();
        let WorkflowTrigger::Webhook {
            auth: WebhookAuth::HmacHeader { signed, .. },
            callback,
            ..
        } = &t
        else {
            panic!("not an hmac webhook");
        };
        assert_eq!(*signed, HmacSigned::TimestampBody);
        assert_eq!(
            callback.as_ref().unwrap().url,
            "https://desk.example.com/hook"
        );
        assert_eq!(serde_json::to_value(&t).unwrap(), json);
    }

    fn hmac(extra: serde_json::Value) -> WebhookAuth {
        let mut v = serde_json::json!({
            "type": "hmac_header",
            "header": "X-Desk-Signature",
            "connection_id": uuid::Uuid::new_v4()
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_replay_window_needs_a_signed_timestamp_and_the_reverse() {
        // Today's body-only signature, and a signed timestamp with its header, are fine.
        assert!(hmac(serde_json::json!({})).validate().is_ok());
        assert!(hmac(serde_json::json!({"timestamp_header": "X-Desk-Timestamp", "signed": "timestamp_dot_body",
                          "tolerance_secs": 900, "id_header": "X-Desk-Delivery"}))
        .validate()
        .is_ok());
        // A timestamp header with `signed: body` (explicit or by default) protects nothing.
        for signed in [serde_json::json!("body"), serde_json::Value::Null] {
            let mut extra = serde_json::json!({"timestamp_header": "X-Desk-Timestamp"});
            if !signed.is_null() {
                extra["signed"] = signed;
            }
            let err = hmac(extra).validate().unwrap_err();
            assert!(err.contains("timestamp_header"), "{err}");
        }
        // A signed timestamp with no header to read it from cannot be checked.
        for signed in ["timestamp_dot_body", "timestamp_body"] {
            assert!(hmac(serde_json::json!({"signed": signed}))
                .validate()
                .is_err());
        }
    }

    #[test]
    fn the_effective_tolerance_is_the_default_or_clamped_to_one_to_nine_hundred() {
        assert_eq!(effective_tolerance_secs(None), DEFAULT_TOLERANCE_SECS);
        assert_eq!(effective_tolerance_secs(Some(0)), 1);
        assert_eq!(effective_tolerance_secs(Some(60)), 60);
        assert_eq!(
            effective_tolerance_secs(Some(MAX_TOLERANCE_SECS)),
            MAX_TOLERANCE_SECS
        );
        assert_eq!(effective_tolerance_secs(Some(u64::MAX)), MAX_TOLERANCE_SECS);
    }

    #[test]
    fn an_unknown_signed_value_fails_to_load() {
        for bad in ["timestamp", "Body", "timestamp-dot-body", ""] {
            let auth = serde_json::json!({"type": "hmac_header", "header": "X-Sig",
                "connection_id": uuid::Uuid::new_v4(), "timestamp_header": "X-T", "signed": bad});
            assert!(
                serde_json::from_value::<WebhookAuth>(auth).is_err(),
                "{bad:?} loaded"
            );
        }
        let ok = serde_json::json!({"type": "hmac_header", "header": "X-Sig",
            "connection_id": uuid::Uuid::new_v4(), "timestamp_header": "X-T", "signed": "timestamp_dot_body"});
        assert!(serde_json::from_value::<WebhookAuth>(ok).is_ok());
    }

    #[test]
    fn tolerance_is_one_to_nine_hundred_and_only_with_a_timestamp() {
        let with = |t: u64| {
            hmac(serde_json::json!({"timestamp_header": "X-T", "signed": "timestamp_body", "tolerance_secs": t}))
                .validate()
        };
        assert!(with(1).is_ok());
        assert!(with(MAX_TOLERANCE_SECS).is_ok());
        assert!(with(0).is_err());
        assert!(with(MAX_TOLERANCE_SECS + 1).is_err());
        assert!(with(u64::MAX).is_err());
        assert!(hmac(serde_json::json!({"tolerance_secs": 300}))
            .validate()
            .is_err());
    }

    #[test]
    fn header_names_are_tokens_and_distinct() {
        let ts = |extra: serde_json::Value| {
            let mut v = serde_json::json!({"timestamp_header": "X-T", "signed": "timestamp_body"});
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            hmac(v).validate()
        };
        assert!(ts(serde_json::json!({"id_header": "X-Delivery"})).is_ok());
        assert!(
            ts(serde_json::json!({"timestamp_header": "x-desk-signature"})).is_err(),
            "same as the signature header"
        );
        assert!(
            ts(serde_json::json!({"id_header": "X-T"})).is_err(),
            "same as the timestamp header"
        );
        assert!(ts(serde_json::json!({"id_header": "X Delivery"})).is_err());
        assert!(ts(serde_json::json!({"timestamp_header": ""})).is_err());
        assert!(ts(serde_json::json!({"id_header": "X-Id\r\nX-Evil"})).is_err());
        assert!(hmac(serde_json::json!({"header": "Bad:Name"}))
            .validate()
            .is_err());
    }

    #[test]
    fn a_callback_is_https_with_no_credentials_and_errors_never_repeat_it() {
        let cb = |url: &str| WebhookCallback {
            url: url.into(),
            connection_id: uuid::Uuid::new_v4(),
        };
        assert!(cb("https://desk.example.com/hook?x=1").validate().is_ok());
        for bad in [
            "http://desk.example.com/hook",
            "https://user:hunter2@desk.example.com/hook",
            "https://token@desk.example.com/hook",
            "ftp://desk.example.com",
            "not a url",
            // (`https:///x` is not one: the URL standard reads it as `https://x/`.)
            "https://",
            "https://:443/hook",
        ] {
            let err = cb(bad).validate().unwrap_err();
            assert!(
                !err.contains("hunter2") && !err.contains("desk.example.com"),
                "{err}"
            );
        }
        // Through the trigger.
        let hook = |callback: WebhookCallback| WorkflowTrigger::Webhook {
            path: "desk".into(),
            methods: vec![],
            auth: WebhookAuth::None,
            response: WebhookResponse::default(),
            callback: Some(callback),
        };
        assert!(hook(cb("https://desk.example.com/hook")).validate().is_ok());
        assert!(hook(cb("https://u:p@desk.example.com/hook"))
            .validate()
            .is_err());
    }

    #[test]
    fn tool_trigger_round_trips() {
        let wt = WorkflowTrigger::Tool {
            name: "summarize".into(),
            description: "summarize a document".into(),
            input_schema: Some(serde_json::json!({"type": "object"})),
        };
        let json = serde_json::to_value(&wt).unwrap();
        let back: WorkflowTrigger = serde_json::from_value(json).unwrap();
        assert_eq!(back, wt);
    }

    #[test]
    fn event_trigger_round_trips() {
        let wt = WorkflowTrigger::Event {
            topic: "user.signup".into(),
            filter: Some(serde_json::json!({"plan": "pro"})),
        };
        let json = serde_json::to_value(&wt).unwrap();
        let back: WorkflowTrigger = serde_json::from_value(json).unwrap();
        assert_eq!(back, wt);
    }
}
