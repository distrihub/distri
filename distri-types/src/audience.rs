//! Who may take a call that waits on a person: the `to` of a waiting workflow step (`person`,
//! `client_tool`), the `then` at its deadline, and the host's check.
//!
//! The engine records the audience on the pending call (`request.audience`) and asks the host
//! ([`CallAccess`]) before a claim, an answer or a completion. It never decides access itself:
//! membership, groups and roles are the host's (the cloud resolves them at the moment of the
//! action; the standalone server lets every caller who can read the task act).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::durable::PendingCall;

/// Default deadline of a workflow's `client_tool` step when neither the step nor the run says
/// one: 72 hours (a chat's client tool keeps
/// [`DEFAULT_PENDING_CALL_DEADLINE_SECS`](crate::durable::DEFAULT_PENDING_CALL_DEADLINE_SECS)).
pub const DEFAULT_WORKFLOW_CLIENT_TOOL_DEADLINE_SECS: u64 = 72 * 3600;

/// Default delay before the people in a waiting call's audience are told: 5 minutes.
pub const DEFAULT_NOTIFY_AFTER_SECS: u64 = 300;

/// One entry of an audience.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AudienceEntry {
    /// Every member of the workspace.
    Members,
    /// The workflow's owner (the person who started the run, else the agent's owner).
    Owner,
    /// Members (or end users) in the named group.
    Group(String),
    /// Members with the role (`admin`, `owner`, `member`).
    Role(String),
    /// One member by user id.
    User(String),
    /// One end user by id.
    EndUser(String),
}

impl AudienceEntry {
    /// `members` | `owner` | `group:<name>` | `role:<role>` | `user:<id>` | `end_user:<id>`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        match s {
            "members" => return Ok(AudienceEntry::Members),
            "owner" => return Ok(AudienceEntry::Owner),
            _ => {}
        }
        let (kind, rest) = s
            .split_once(':')
            .ok_or_else(|| format!("unknown audience `{s}`"))?;
        let rest = rest.trim();
        if rest.is_empty() || rest.contains('{') {
            return Err(format!("audience `{s}` names no one"));
        }
        let rest = rest.to_string();
        match kind.trim() {
            "group" => Ok(AudienceEntry::Group(rest)),
            "role" => Ok(AudienceEntry::Role(rest)),
            "user" => Ok(AudienceEntry::User(rest)),
            "end_user" => Ok(AudienceEntry::EndUser(rest)),
            other => Err(format!("unknown audience kind `{other}`")),
        }
    }

    pub fn as_string(&self) -> String {
        match self {
            AudienceEntry::Members => "members".into(),
            AudienceEntry::Owner => "owner".into(),
            AudienceEntry::Group(g) => format!("group:{g}"),
            AudienceEntry::Role(r) => format!("role:{r}"),
            AudienceEntry::User(u) => format!("user:{u}"),
            AudienceEntry::EndUser(e) => format!("end_user:{e}"),
        }
    }
}

impl std::fmt::Display for AudienceEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.as_string())
    }
}

impl Serialize for AudienceEntry {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.as_string())
    }
}

impl<'de> Deserialize<'de> for AudienceEntry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        AudienceEntry::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// The `to` of a waiting step as written: one entry (`"owner"`, the old `person` form) or a
/// list (`["group:support", "user:{input.assignee}"]`). Entries may be templated; they are
/// parsed once resolved ([`resolve_audience`]). Serialized as a list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct AudienceSpec(pub Vec<String>);

/// The kinds an audience entry may name before its `:`.
const ENTRY_KINDS: &[&str] = &["group", "role", "user", "end_user"];

/// An entry as written in a definition: `members`, `owner`, or `<kind>:<value>` whose kind is
/// written out (never templated). A template may appear only in the value of `user:` and
/// `end_user:` (`user:{input.assignee}`), so the input can name one person but never pick the
/// kind (`{input.to}` or `{input.kind}:{input.id}` could make it `members` or `role:owner`), a
/// role (`role:{input.r}` could be `role:member`) or a group.
pub fn check_entry_as_written(raw: &str) -> Result<(), String> {
    let t = raw.trim();
    if t == "members" || t == "owner" {
        return Ok(());
    }
    let Some((kind, value)) = t.split_once(':') else {
        return Err(format!(
            "audience `{t}`: write `members`, `owner` or `<kind>:<value>` with the kind spelled out"
        ));
    };
    if !ENTRY_KINDS.contains(&kind) {
        return Err(format!(
            "audience `{t}`: the kind before `:` must be one of group, role, user, end_user, \
             written out (not templated)"
        ));
    }
    if value.trim().is_empty() {
        return Err(format!("audience `{t}` names no one"));
    }
    if matches!(kind, "group" | "role") && value.contains('{') {
        return Err(format!(
            "audience `{t}`: a {kind} is written out; only `user:` and `end_user:` take a template"
        ));
    }
    Ok(())
}

impl AudienceSpec {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Definition-time check: every entry as [`check_entry_as_written`] says.
    pub fn check(&self) -> Result<(), String> {
        self.0.iter().try_for_each(|e| check_entry_as_written(e))
    }

    /// Resolve the templates of a written spec with `render`: only the value after a written-out
    /// kind is rendered. An entry that is not written that way is kept as it is, so it does not
    /// parse and is dropped by [`resolve_audience`] (narrowing, never widening).
    pub fn render_values(&self, render: impl Fn(&str) -> String) -> AudienceSpec {
        AudienceSpec(
            self.0
                .iter()
                .map(|raw| {
                    if check_entry_as_written(raw).is_err() {
                        return raw.clone();
                    }
                    match raw.trim().split_once(':') {
                        Some((kind, value)) => format!("{kind}:{}", render(value.trim()).trim()),
                        None => raw.trim().to_string(),
                    }
                })
                .collect(),
        )
    }
    /// The entries of a resolved `to` value (a string or a list of strings).
    pub fn from_value(v: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(v.clone()).ok()
    }
}

impl<'de> Deserialize<'de> for AudienceSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OneOrMany {
            One(String),
            Many(Vec<String>),
        }
        Ok(match OneOrMany::deserialize(d)? {
            OneOrMany::One(s) => AudienceSpec(vec![s]),
            OneOrMany::Many(v) => AudienceSpec(v),
        })
    }
}

impl From<Vec<AudienceEntry>> for AudienceSpec {
    fn from(v: Vec<AudienceEntry>) -> Self {
        AudienceSpec(v.iter().map(AudienceEntry::as_string).collect())
    }
}

/// The audience when a step names none: everyone in the workspace for a run started by a
/// webhook, a schedule or an event; the owner for a run a person started.
pub fn default_audience(trigger_kind: Option<&str>) -> Vec<AudienceEntry> {
    match trigger_kind {
        Some("webhook" | "schedule" | "event") => vec![AudienceEntry::Members],
        _ => vec![AudienceEntry::Owner],
    }
}

/// Parse a resolved `to`. Only with **no** `to` is it the [`default_audience`]. A `to` that
/// is given but names no one (an empty list, a template that resolved to `[]` or to nothing,
/// entries that do not parse) is the owner alone, never wider. Unparsable entries are dropped
/// (and returned); duplicates are removed.
pub fn resolve_audience(
    spec: Option<&AudienceSpec>,
    trigger_kind: Option<&str>,
) -> (Vec<AudienceEntry>, Vec<String>) {
    let Some(spec) = spec else {
        return (default_audience(trigger_kind), vec![]);
    };
    let mut out: Vec<AudienceEntry> = Vec::new();
    let mut dropped = Vec::new();
    for raw in &spec.0 {
        match AudienceEntry::parse(raw) {
            Ok(e) if !out.contains(&e) => out.push(e),
            Ok(_) => {}
            Err(e) => dropped.push(e),
        }
    }
    if out.is_empty() {
        out.push(AudienceEntry::Owner);
    }
    (out, dropped)
}

/// What happens to a waiting call at its deadline (`then` on the step). Written as
/// `"fail"`, `"skip"`, `{"skip": <value>}` or `{"to": [..]}`.
#[derive(Debug, Clone, PartialEq)]
pub enum DeadlineThen {
    /// The run fails.
    Fail,
    /// The step is done with this output (`null` for a bare `"skip"`) and the run goes on.
    Skip(serde_json::Value),
    /// The call passes to this audience, with a fresh deadline; at that one the run fails.
    PassOn(AudienceSpec),
}

impl Serialize for DeadlineThen {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            DeadlineThen::Fail => s.serialize_str("fail"),
            DeadlineThen::Skip(v) => serde_json::json!({ "skip": v }).serialize(s),
            DeadlineThen::PassOn(to) => serde_json::json!({ "to": to }).serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for DeadlineThen {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match &v {
            serde_json::Value::String(s) if s == "fail" => Ok(DeadlineThen::Fail),
            serde_json::Value::String(s) if s == "skip" => {
                Ok(DeadlineThen::Skip(serde_json::Value::Null))
            }
            serde_json::Value::Object(o) if o.len() == 1 && o.contains_key("skip") => {
                Ok(DeadlineThen::Skip(o["skip"].clone()))
            }
            serde_json::Value::Object(o) if o.len() == 1 && o.contains_key("to") => {
                let to: AudienceSpec =
                    serde_json::from_value(o["to"].clone()).map_err(serde::de::Error::custom)?;
                Ok(DeadlineThen::PassOn(to))
            }
            other => Err(serde::de::Error::custom(format!(
                "`then` is \"fail\", \"skip\", {{\"skip\": <value>}} or {{\"to\": [..]}}, not {other}"
            ))),
        }
    }
}

/// Whether a `client_tool` call waits on a person, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitsOnPerson {
    Approval,
    Question,
}

/// A call passed on at its deadline (`then: {to}`): recorded on the new call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Escalation {
    pub from: Vec<AudienceEntry>,
    pub to: Vec<AudienceEntry>,
    pub at: DateTime<Utc>,
    /// The call that expired.
    pub previous_call_id: String,
}

/// What a caller does to a pending call, for [`CallAccess`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallAction {
    /// See it in a list or a feed. The engine's own lists (`list_thread_pending_calls`,
    /// `list_task_pending_calls`) do **not** ask it: a host that shows calls to people filters
    /// its lists and feeds with `View` itself.
    View,
    Claim,
    Renew,
    Release,
    /// Post a client tool's result.
    Complete,
    /// Answer a question or an approval (or a person step).
    Answer,
    /// Skip, rerun or attach a workflow step that waits on its audience (a `person` or a
    /// `client_tool` step). Who may is the host's rule.
    Manage,
}

/// The host's check: may the current caller (the request's identity, which the host holds in
/// its task-local context) take `action` on `call`? Read the call's [`PendingCall::audience`].
/// A refusal is reported by the engine exactly as an unknown call (not found), so it tells the
/// caller nothing. The engine asks it on claim, answer and complete, on a waiting step's
/// `complete` op (`Answer`) and on its `skip`, `rerun` and `attach` ops (`Manage`); it does not
/// filter its own lists with `View`, which the host does.
#[async_trait]
pub trait CallAccess: Send + Sync {
    async fn may_act(&self, call: &PendingCall, action: CallAction) -> bool;

    /// Is the current caller a person (not a run's own token or an execute-only key)? A
    /// question or an approval is answered by a person only, so an agent cannot grant its own
    /// approval. The engine asks it whether or not durable runs are on (it reads the caller's
    /// credential, not the runtime) and refuses when this or the durable runtime's
    /// `ResumeHook::caller_is_person` says no. Default: everyone (the standalone server has
    /// no other kind of caller).
    async fn caller_is_person(&self) -> bool {
        true
    }
}

/// The standalone server's check: every caller who can read the call's task may act (the
/// engine checks that first). There are no members or groups to resolve there. A host with
/// people (the cloud) installs its own.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReadersMayAct;

#[async_trait]
impl CallAccess for ReadersMayAct {
    async fn may_act(&self, _call: &PendingCall, _action: CallAction) -> bool {
        true
    }
}

/// The waiting fields a pending call carries in its `request` (`audience`, `notify_at`,
/// `escalation`), so old rows load unchanged: a row without them has no audience recorded.
impl PendingCall {
    /// Who may take the call (empty: the call records none, as every call made before
    /// audiences; the host keeps its old rule for those).
    pub fn audience(&self) -> Vec<AudienceEntry> {
        self.request
            .get("audience")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
            .map(|v| {
                v.iter()
                    .filter_map(|s| AudienceEntry::parse(s).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// When the audience is told, if the call is still open.
    pub fn notify_at(&self) -> Option<DateTime<Utc>> {
        self.request
            .get("notify_at")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// When the call expires (the row's `deadline`).
    pub fn deadline_at(&self) -> Option<DateTime<Utc>> {
        self.deadline
    }

    /// Set when the call was passed on from an expired one.
    pub fn escalation(&self) -> Option<Escalation> {
        self.request
            .get("escalation")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// For a `client_tool` call: whether it waits on a person (`request.waits_on_person`).
    pub fn waits_on_person(&self) -> Option<WaitsOnPerson> {
        self.request
            .get("waits_on_person")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// A call a workflow step parked (its `task_id` is `wfrun:<run task id>`): the run.
    pub fn workflow_run_task_id(&self) -> Option<&str> {
        self.task_id.strip_prefix(WORKFLOW_PAUSE_TASK_PREFIX)
    }
}

/// Prefix of the `task_id` of a pending call a workflow run parked: `wfrun:<run task id>`.
/// Completing such a call does not wake a durable task; the workflow resumes the run.
pub const WORKFLOW_PAUSE_TASK_PREFIX: &str = "wfrun:";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entries_round_trip() {
        for s in [
            "members",
            "owner",
            "group:support",
            "role:admin",
            "user:u1",
            "end_user:e1",
        ] {
            let e = AudienceEntry::parse(s).unwrap();
            assert_eq!(e.as_string(), s);
            let v = serde_json::to_value(&e).unwrap();
            assert_eq!(v, json!(s));
            assert_eq!(serde_json::from_value::<AudienceEntry>(v).unwrap(), e);
        }
        for bad in ["everyone", "group:", "user: ", "team:x", "user:{input.x}"] {
            assert!(AudienceEntry::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_the_value_after_a_written_kind_is_templated() {
        for ok in [
            "members",
            "owner",
            "group:support",
            "user:{input.assignee}",
            "end_user:{input.customer}",
            "role:admin",
        ] {
            assert!(check_entry_as_written(ok).is_ok(), "{ok}");
        }
        for bad in [
            "{input.to}",
            "{input.kind}:{input.id}",
            "team:x",
            "user:",
            "{input.who}",
            "role:{input.role}",
            "group:{input.team}",
            "group:night-{input.shift}",
        ] {
            assert!(check_entry_as_written(bad).is_err(), "{bad}");
        }
        let render = |v: &str| match v {
            "{input.assignee}" => "u7".to_string(),
            "{input.to}" => "members".to_string(),
            "{input.kind}" => "role".to_string(),
            other => other.to_string(),
        };
        let spec = AudienceSpec(vec![
            "user:{input.assignee}".into(),
            "{input.to}".into(),
            "{input.kind}:{input.id}".into(),
        ]);
        let rendered = spec.render_values(render);
        assert_eq!(rendered.0[0], "user:u7");
        let (aud, dropped) = resolve_audience(Some(&rendered), Some("webhook"));
        assert_eq!(aud, vec![AudienceEntry::User("u7".into())]);
        assert_eq!(dropped.len(), 2);
        // Only forged entries: the owner, never members.
        // A templated role or group is not rendered: it stays unparsable and is dropped.
        let role = AudienceSpec(vec!["role:{input.kind}".into()]).render_values(render);
        assert_eq!(role.0, vec!["role:{input.kind}"]);
        assert_eq!(
            resolve_audience(Some(&role), Some("webhook")).0,
            vec![AudienceEntry::Owner]
        );
        let forged = AudienceSpec(vec!["{input.to}".into()]).render_values(render);
        assert_eq!(
            resolve_audience(Some(&forged), Some("webhook")).0,
            vec![AudienceEntry::Owner]
        );
    }

    #[test]
    fn spec_reads_one_or_many() {
        let one: AudienceSpec = serde_json::from_value(json!("owner")).unwrap();
        assert_eq!(one.0, vec!["owner"]);
        let many: AudienceSpec = serde_json::from_value(json!(["group:a", "user:u"])).unwrap();
        assert_eq!(many.0, vec!["group:a", "user:u"]);
        assert_eq!(serde_json::to_value(&one).unwrap(), json!(["owner"]));
    }

    #[test]
    fn default_audience_follows_how_the_run_started() {
        assert_eq!(
            default_audience(Some("webhook")),
            vec![AudienceEntry::Members]
        );
        assert_eq!(
            default_audience(Some("schedule")),
            vec![AudienceEntry::Members]
        );
        assert_eq!(default_audience(Some("manual")), vec![AudienceEntry::Owner]);
        assert_eq!(default_audience(None), vec![AudienceEntry::Owner]);
    }

    #[test]
    fn an_unresolvable_audience_narrows_to_the_owner() {
        let spec = AudienceSpec(vec!["user:".into(), "nobody".into()]);
        let (aud, dropped) = resolve_audience(Some(&spec), Some("webhook"));
        assert_eq!(aud, vec![AudienceEntry::Owner]);
        assert_eq!(dropped.len(), 2);
        let spec = AudienceSpec(vec!["group:a".into(), "group:a".into(), "bad".into()]);
        let (aud, _) = resolve_audience(Some(&spec), None);
        assert_eq!(aud, vec![AudienceEntry::Group("a".into())]);
        // A `to` that is given but empty is not "no `to`": it narrows, never widens.
        let (aud, _) = resolve_audience(Some(&AudienceSpec(vec![])), Some("webhook"));
        assert_eq!(aud, vec![AudienceEntry::Owner]);
        let (aud, _) = resolve_audience(None, Some("webhook"));
        assert_eq!(aud, vec![AudienceEntry::Members]);
    }

    #[test]
    fn then_forms() {
        let cases = [
            (json!("fail"), DeadlineThen::Fail),
            (json!("skip"), DeadlineThen::Skip(serde_json::Value::Null)),
            (
                json!({"skip": {"found": false}}),
                DeadlineThen::Skip(json!({"found": false})),
            ),
            (
                json!({"to": ["role:admin"]}),
                DeadlineThen::PassOn(AudienceSpec(vec!["role:admin".into()])),
            ),
            (
                json!({"to": "owner"}),
                DeadlineThen::PassOn(AudienceSpec(vec!["owner".into()])),
            ),
        ];
        for (v, want) in cases {
            let got: DeadlineThen = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(got, want, "{v}");
            let back: DeadlineThen =
                serde_json::from_value(serde_json::to_value(&got).unwrap()).unwrap();
            assert_eq!(back, want);
        }
        assert!(serde_json::from_value::<DeadlineThen>(json!("explode")).is_err());
        assert!(serde_json::from_value::<DeadlineThen>(json!({"skip": 1, "to": []})).is_err());
    }

    fn call(request: serde_json::Value) -> PendingCall {
        PendingCall {
            id: "c".into(),
            workspace_id: None,
            task_id: "wfrun:run-1".into(),
            thread_id: "t".into(),
            kind: crate::PendingCallKind::ClientTool,
            tool_name: Some("lookup".into()),
            request,
            status: crate::PendingStatus::Pending,
            result: None,
            completed_by: None,
            deadline: None,
            created_at: Utc::now(),
            completed_at: None,
            claimed_by: None,
            claimed_until: None,
        }
    }

    #[test]
    fn pending_call_waiting_fields_round_trip_and_old_rows_load() {
        let at = Utc::now();
        let esc = Escalation {
            from: vec![AudienceEntry::Group("support".into())],
            to: vec![AudienceEntry::Role("admin".into())],
            at,
            previous_call_id: "c0".into(),
        };
        let c = call(json!({
            "tool": "lookup", "input": {}, "waits_on_person": "approval", "background": true,
            "audience": ["group:support", "end_user:e1"],
            "notify_at": at, "escalation": esc,
        }));
        assert_eq!(
            c.audience(),
            vec![
                AudienceEntry::Group("support".into()),
                AudienceEntry::EndUser("e1".into())
            ]
        );
        assert_eq!(c.notify_at(), Some(at));
        assert_eq!(c.escalation(), Some(esc));
        assert_eq!(c.waits_on_person(), Some(WaitsOnPerson::Approval));
        assert_eq!(c.workflow_run_task_id(), Some("run-1"));
        // A whole row survives serde.
        let back: PendingCall = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(back, c);

        // A row from before: no audience, no notify, no escalation.
        let old = call(json!({"step_id": "s", "reason": "person"}));
        assert!(old.audience().is_empty());
        assert!(old.notify_at().is_none());
        assert!(old.escalation().is_none());
        assert!(old.waits_on_person().is_none());
    }
}
