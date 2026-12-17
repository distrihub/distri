//! Core types for the workflow engine.
//!
//! Two layers:
//!
//! - **Definition** (`WorkflowDefinition`, `WorkflowStep`): the static
//!   template — what this workflow IS. Stored alongside the agent
//!   config; never mutated by execution.
//! - **Run** (`WorkflowRun`, `WorkflowStepRun`): runtime state for one
//!   execution — status, current step pointer, shared context, per-step
//!   result/error/timestamps. Built from a definition via
//!   `WorkflowRun::new(definition)` and then mutated by the engine.
//!
//! Status uses the canonical `distri_types::TaskStatus` everywhere.
//! Workflow-specific concepts that don't have a 1:1 TaskStatus value
//! map as follows:
//!
//! | concept | TaskStatus | extra signal |
//! |---|---|---|
//! | step waiting for input / workflow paused | InputRequired | — |
//! | step skipped (skip_if / entry-point) | Canceled | note appended |
//! | step blocked (missing requirement) | Failed | error explains |
//!
//! Phase 2b will replace `WorkflowStateStore` with the cloud
//! `TaskStore` + a `workflow_step_executions` sidecar so runs flow
//! through the canonical task tree.

use chrono::{DateTime, Utc};
pub use distri_types::TaskStatus;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ============================================================================
// Workflow Definition (template)
// ============================================================================

/// A workflow is a DAG of steps. The definition is the *template* — no
/// runtime state lives here. Use `WorkflowRun::new(definition)` to start
/// an execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    pub id: String,
    pub steps: Vec<WorkflowStep>,
    /// JSON Schema describing required inputs for this workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,
    /// How workflow state is checkpointed between steps.
    #[serde(default)]
    pub checkpoint: CheckpointStrategy,
    /// Named entry points for multi-entry workflows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry_points: Vec<EntryPoint>,
    /// What happens to a paused run when nobody resolves it in time. `None` (default): it waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_deadline: Option<PauseDeadline>,
    /// Whether an agent attached to a paused step may change the workflow's state
    /// (`workflow_state_set`). Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub debug_can_set_state: bool,
    /// What a completed run returns: a JSON template over `{input.*}` and `{steps.<id>.*}`,
    /// evaluated once when the run completes and kept at `context.result`. `None` (default):
    /// the run has no result. Step outputs are included as they are, except a `set_state`
    /// step's `state` (the workflow's shared state document), which is left out (from each
    /// item's output too, with `for_each`); a `code`
    /// step's output is whatever its author returns. It may not read `{env.*}`, `{state.*}`
    /// or `{context.*}` ([`WorkflowDefinition::validate_result`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
}

/// A paused run's deadline: after `after_secs`, the paused step is skipped or the run fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseDeadline {
    pub after_secs: u64,
    pub then: PauseDeadlineAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseDeadlineAction {
    Skip,
    Fail,
}

/// Namespaces a workflow's `result` template may not read.
const RESULT_REFUSED_NAMESPACES: &[&str] = &["env", "state", "context"];

/// Built-in channel commands a workflow may not shadow. Mirrors
/// `distri-gateway` `ChannelCommand::parse`.
pub const BUILTIN_CHANNEL_COMMANDS: &[&str] = &[
    "/start",
    "/stop",
    "/disconnect",
    "/reset",
    "/new",
    "/newsession",
    "/newthread",
    "/status",
    "/debug",
    "/verbose",
    "/help",
    "/switch",
    "/workspace",
    "/context",
    "/ctx",
    "/runs",
    "/memory",
    "/setoutput",
];

impl WorkflowDefinition {
    /// Steps named in a condition's `then` / `else` depend on the condition: add the edge
    /// where the definition leaves it out, so they wait for it and count as reachable from
    /// an entry point that reaches the condition.
    pub fn add_branch_dependencies(&mut self) {
        let mut edges: Vec<(String, String)> = Vec::new();
        for step in &self.steps {
            if let StepKind::Condition {
                then, otherwise, ..
            } = &step.kind
            {
                for target in then.iter().chain(otherwise.iter()) {
                    edges.push((target.clone(), step.id.clone()));
                }
            }
        }
        for (target, cond) in edges {
            if let Some(step) = self.steps.iter_mut().find(|s| s.id == target) {
                if !step.depends_on.contains(&cond) {
                    step.depends_on.push(cond);
                }
            }
        }
    }

    pub fn new(steps: Vec<WorkflowStep>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            steps,
            input_schema: None,
            checkpoint: CheckpointStrategy::default(),
            entry_points: vec![],
            pause_deadline: None,
            debug_can_set_state: false,
            result: None,
        }
    }

    pub fn with_id(mut self, id: &str) -> Self {
        self.id = id.to_string();
        self
    }

    /// The ids of `step_id` and every step downstream of it (following `depends_on` forward).
    pub fn downstream_of(&self, step_id: &str) -> std::collections::HashSet<String> {
        self.reachable_from(step_id)
    }

    pub fn with_checkpoint(mut self, strategy: CheckpointStrategy) -> Self {
        self.checkpoint = strategy;
        self
    }

    pub fn with_entry_points(mut self, entry_points: Vec<EntryPoint>) -> Self {
        self.entry_points = entry_points;
        self
    }

    /// Get an entry point by ID.
    pub fn entry_point(&self, id: &str) -> Option<&EntryPoint> {
        self.entry_points.iter().find(|ep| ep.id == id)
    }

    /// Find all step IDs reachable from the given step (inclusive) by following
    /// depends_on forward. Used by entry-point logic to mark unreachable steps
    /// as skipped at run start.
    pub fn reachable_from(&self, start_step_id: &str) -> std::collections::HashSet<String> {
        use std::collections::{HashSet, VecDeque};

        let mut reachable = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(start_step_id.to_string());

        while let Some(current) = queue.pop_front() {
            if !reachable.insert(current.clone()) {
                continue;
            }
            for step in &self.steps {
                if step.depends_on.contains(&current) && !reachable.contains(&step.id) {
                    queue.push_back(step.id.clone());
                }
            }
        }

        reachable
    }

    /// The `result` template names only `{input.*}` and `{steps.<id>.*}`: a reference to
    /// `env` (connection tokens), `state` (shared by every run of the workflow) or the legacy
    /// `context` (which falls back to `env`) is refused. Run at save.
    pub fn validate_result(&self) -> Result<(), String> {
        fn check(value: &serde_json::Value) -> Result<(), String> {
            match value {
                serde_json::Value::String(s) => {
                    let mut rest = s.as_str();
                    while let Some(open) = rest.find('{') {
                        let Some(close) = rest[open..].find('}') else {
                            break;
                        };
                        let reference = rest[open + 1..open + close].trim();
                        let namespace = reference.split('.').next().unwrap_or("");
                        if RESULT_REFUSED_NAMESPACES.contains(&namespace) {
                            return Err(format!(
                                "`result` may not read `{namespace}`; it reads only `input` and `steps`"
                            ));
                        }
                        rest = &rest[open + close + 1..];
                    }
                    Ok(())
                }
                serde_json::Value::Array(items) => items.iter().try_for_each(check),
                serde_json::Value::Object(map) => map.values().try_for_each(check),
                _ => Ok(()),
            }
        }
        match &self.result {
            Some(template) => check(template),
            None => Ok(()),
        }
    }

    /// The run's result: the `result` template resolved against the run's `input` and
    /// `steps` only (never `env` or `state`, whatever the context holds). A `set_state`
    /// step's output loses its `state` key (the shared document every run of the workflow
    /// writes), and so does each item's output of a `set_state` step with `for_each`; `set`
    /// stays. `None` without a template.
    pub fn evaluate_result(&self, context: &serde_json::Value) -> Option<serde_json::Value> {
        let template = self.result.as_ref()?;
        let mut steps = context
            .get("steps")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(outputs) = steps.as_object_mut() {
            for step in &self.steps {
                if !matches!(step.kind, StepKind::SetState { .. }) {
                    continue;
                }
                match outputs.get_mut(&step.id) {
                    Some(serde_json::Value::Object(output)) => {
                        output.remove("state");
                    }
                    // `for_each`: one `{set, state}` per item.
                    Some(serde_json::Value::Array(items)) => {
                        for item in items.iter_mut().filter_map(|i| i.as_object_mut()) {
                            item.remove("state");
                        }
                    }
                    _ => {}
                }
            }
        }
        let scope = serde_json::json!({
            "input": context.get("input").cloned().unwrap_or(serde_json::Value::Null),
            "steps": steps,
        });
        Some(crate::resolve::resolve_value(template, &scope))
    }

    /// Every entry point's triggers pass [`distri_types::WorkflowTrigger::validate`] (a
    /// webhook's `hmac_header` pairing, window and header names; its callback URL). Run at save.
    pub fn validate_triggers(&self) -> Result<(), String> {
        for ep in &self.entry_points {
            for trigger in &ep.triggers {
                trigger
                    .validate()
                    .map_err(|e| format!("entry point `{}`: {e}", ep.id))?;
            }
        }
        Ok(())
    }

    /// Check the `to` and `then.to` of every waiting step (`person`, `client_tool`): each
    /// entry is `members`, `owner` or `<kind>:<value>` with the kind written out; a template
    /// may appear only in the value. Hosts call it when a definition is saved; at run time an
    /// entry written otherwise is dropped (the audience narrows to the owner).
    pub fn validate_audiences(&self) -> Result<(), String> {
        for step in &self.steps {
            let (to, then) = match &step.kind {
                StepKind::Person { to, then, .. } | StepKind::ClientTool { to, then, .. } => {
                    (to, then)
                }
                _ => continue,
            };
            if let Some(to) = to {
                to.check()
                    .map_err(|e| format!("step `{}`: `to`: {e}", step.id))?;
            }
            if let Some(distri_types::DeadlineThen::PassOn(to)) = then {
                to.check()
                    .map_err(|e| format!("step `{}`: `then.to`: {e}", step.id))?;
            }
        }
        Ok(())
    }

    /// Validate the channel-command surface declared by entry-point
    /// triggers. Returns a precise error string on the first problem.
    pub fn validate_channel_surface(&self) -> Result<(), String> {
        use distri_types::WorkflowTrigger;
        use std::collections::HashSet;

        // `wf:op:<task>:<step>:<op>` is the bot's run-operation button (Retry · Skip · Ask
        // agent): it goes to the run, never to an entry point, so a workflow's own buttons may
        // not use it.
        const RESERVED_CALLBACK_PREFIX: &str = "wf:op:";

        let step_ids: HashSet<&str> = self.steps.iter().map(|s| s.id.as_str()).collect();
        let mut slash_names: HashSet<String> = HashSet::new();
        let mut callback_ids: HashSet<String> = HashSet::new();
        let mut message_count = 0usize;

        for ep in &self.entry_points {
            if !step_ids.contains(ep.starts_at.as_str()) {
                return Err(format!(
                    "entry point '{}' starts_at unknown step '{}'",
                    ep.id, ep.starts_at
                ));
            }
            for trigger in &ep.triggers {
                match trigger {
                    WorkflowTrigger::Slash { name, aliases, .. } => {
                        for n in std::iter::once(name).chain(aliases.iter()) {
                            let lower = n.to_lowercase();
                            if BUILTIN_CHANNEL_COMMANDS.contains(&lower.as_str()) {
                                return Err(format!(
                                    "slash command '{n}' shadows a built-in command"
                                ));
                            }
                            if !slash_names.insert(lower.clone()) {
                                return Err(format!(
                                    "entry point '{}': slash command '{}' is already declared",
                                    ep.id, n
                                ));
                            }
                        }
                    }
                    WorkflowTrigger::Callback { id, .. } => {
                        // `wf:<id>:…` is how the button reaches the entry point, so `op`
                        // would read as the reserved `wf:op:` prefix.
                        if id == "op" || id.starts_with("op:") {
                            return Err(format!(
                                "entry point '{}': callback id '{}' is reserved (wf:op: is the bot's run-operation prefix)",
                                ep.id, id
                            ));
                        }
                        if !callback_ids.insert(id.clone()) {
                            return Err(format!(
                                "entry point '{}': callback id '{}' is already declared",
                                ep.id, id
                            ));
                        }
                    }
                    WorkflowTrigger::Message {} => message_count += 1,
                    // Manual / Schedule / Webhook / Event / Tool don't
                    // contribute to channel-command surface validation.
                    _ => {}
                }
            }
        }
        if message_count > 1 {
            return Err(format!(
                "workflow declares {message_count} message catch-all entry \
                 points; at most one is allowed"
            ));
        }
        for step in &self.steps {
            let (rows, template) = match &step.kind {
                StepKind::Reply {
                    buttons,
                    button_template,
                    ..
                } => (buttons.as_slice(), button_template.as_ref()),
                StepKind::Notify { buttons, .. } => (buttons.as_slice(), None),
                _ => (&[][..], None),
            };
            for b in rows.iter().flatten().chain(template) {
                if let distri_types::channel_commands::ReplyButtonSpec::Callback {
                    callback_data,
                    ..
                } = b
                {
                    if callback_data.starts_with(RESERVED_CALLBACK_PREFIX) {
                        return Err(format!(
                            "step '{}': button callback '{}' uses the reserved prefix '{}'",
                            step.id, callback_data, RESERVED_CALLBACK_PREFIX
                        ));
                    }
                }
            }
            if let StepKind::Reply {
                buttons_from,
                button_template,
                ..
            } = &step.kind
            {
                if button_template.is_some() != buttons_from.is_some() {
                    return Err(format!(
                        "reply step '{}': button_template and buttons_from \
                         must be set together",
                        step.id
                    ));
                }
            }
        }
        Ok(())
    }

    /// Detect circular dependencies in the workflow DAG.
    /// Returns `Err` with the cycle description if found.
    pub fn detect_cycles(&self) -> Result<(), String> {
        use std::collections::{HashMap, HashSet};

        let step_ids: HashSet<&str> = self.steps.iter().map(|s| s.id.as_str()).collect();
        let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
        for step in &self.steps {
            adj.insert(
                step.id.as_str(),
                step.depends_on.iter().map(|s| s.as_str()).collect(),
            );
        }

        let mut visited = HashSet::new();
        let mut in_stack = HashSet::new();

        fn dfs<'a>(
            node: &'a str,
            adj: &HashMap<&'a str, Vec<&'a str>>,
            visited: &mut HashSet<&'a str>,
            in_stack: &mut HashSet<&'a str>,
            path: &mut Vec<&'a str>,
        ) -> Result<(), String> {
            visited.insert(node);
            in_stack.insert(node);
            path.push(node);

            if let Some(deps) = adj.get(node) {
                for &dep in deps {
                    if !visited.contains(dep) {
                        dfs(dep, adj, visited, in_stack, path)?;
                    } else if in_stack.contains(dep) {
                        let cycle_start = path.iter().position(|&n| n == dep).unwrap();
                        let cycle: Vec<&str> = path[cycle_start..].to_vec();
                        return Err(format!(
                            "Circular dependency detected: {} → {}",
                            cycle.join(" → "),
                            dep
                        ));
                    }
                }
            }

            in_stack.remove(node);
            path.pop();
            Ok(())
        }

        let mut path = Vec::new();
        for step in &self.steps {
            if !visited.contains(step.id.as_str()) {
                dfs(
                    step.id.as_str(),
                    &adj,
                    &mut visited,
                    &mut in_stack,
                    &mut path,
                )?;
            }
        }

        // Also check for references to non-existent steps
        for step in &self.steps {
            for dep in &step.depends_on {
                if !step_ids.contains(dep.as_str()) {
                    return Err(format!(
                        "Step '{}' depends on '{}' which does not exist",
                        step.id, dep
                    ));
                }
            }
        }

        Ok(())
    }
}

// ============================================================================
// Workflow Run (execution state)
// ============================================================================

fn default_empty_object() -> serde_json::Value {
    serde_json::json!({})
}

fn default_now() -> DateTime<Utc> {
    Utc::now()
}

/// One execution of a `WorkflowDefinition`. Owns the definition plus all
/// runtime state — status, shared context, per-step status / result /
/// error / timestamps. The engine mutates a `WorkflowRun`.
///
/// `step_runs` is parallel to `definition.steps` (same length, same
/// order).
///
/// **Wire shape**: `definition` is flattened, so a `WorkflowRun`
/// serializes as one flat JSON object with the definition fields
/// (`id`, `steps`, `input_schema`, …) alongside the runtime fields
/// (`status`, `current_step`, `context`, `step_runs`, …). This
/// keeps the persisted run row identical to the legacy monolithic
/// shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRun {
    #[serde(flatten)]
    pub definition: WorkflowDefinition,
    #[serde(default)]
    pub status: TaskStatus,
    #[serde(default)]
    pub current_step: usize,
    #[serde(default = "default_empty_object")]
    pub context: serde_json::Value,
    #[serde(default)]
    pub notes: Vec<WorkflowNote>,
    #[serde(default)]
    pub step_runs: Vec<WorkflowStepRun>,
    #[serde(default = "default_now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "default_now")]
    pub updated_at: DateTime<Utc>,
}

/// Per-step runtime state. Parallel to `WorkflowDefinition.steps[i]`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkflowStepRun {
    pub step_id: String,
    #[serde(default)]
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    /// The resolved step spec the step started with (see
    /// `WorkflowStepState::input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    /// See `WorkflowStepState::mark`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<StepMark>,
    /// 1 on the first run, +1 on each rerun (0: never started).
    #[serde(default)]
    pub attempt: u32,
    /// The agent step's own task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_task_id: Option<String>,
    /// The input context a `rerun {input}` gave this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_override: Option<serde_json::Value>,
    /// A breakpoint on this step was already passed (resumed).
    #[serde(default)]
    pub released: bool,
    /// A `for_each` step's items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<ForEachItem>>,
    /// What a `code` step's script asked of the run (`@distri/runtime`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_calls: Vec<distri_types::script_sdk::ScriptCallRecord>,
}

/// What a step's `TaskStatus` does not say on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepMark {
    /// The run is paused at this step (`status = input_required`).
    Paused,
    /// The step finished with `ok: false` in its output (`status = completed`).
    CompletedWithError,
    /// Skipped by an operator (`status = canceled`).
    Skipped,
}

impl StepMark {
    pub fn as_str(&self) -> &'static str {
        match self {
            StepMark::Paused => "paused",
            StepMark::CompletedWithError => "completed_with_error",
            StepMark::Skipped => "skipped",
        }
    }
}

/// The status a list or a view shows for a step: the mark when there is one, else the
/// `TaskStatus` name.
pub fn step_display_status(status: &TaskStatus, mark: Option<StepMark>) -> &'static str {
    if let Some(m) = mark {
        return m.as_str();
    }
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Running => "running",
        TaskStatus::InputRequired => "input_required",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::Canceled => "canceled",
    }
}

/// Whether a step output says it failed (`ok: false`), as `on_failure: continue` writes it.
pub fn output_reports_error(output: Option<&serde_json::Value>) -> bool {
    output
        .and_then(|o| o.get("ok"))
        .and_then(|v| v.as_bool())
        .map(|ok| !ok)
        .unwrap_or(false)
}

impl WorkflowRun {
    /// Build a fresh run from a definition. All step_runs start `Pending`,
    /// context is `{}`, status is `Pending`.
    pub fn new(mut definition: WorkflowDefinition) -> Self {
        definition.add_branch_dependencies();
        let step_runs = definition
            .steps
            .iter()
            .map(|s| WorkflowStepRun {
                step_id: s.id.clone(),
                ..Default::default()
            })
            .collect();
        Self {
            definition,
            status: TaskStatus::Pending,
            current_step: 0,
            context: serde_json::json!({}),
            notes: vec![],
            step_runs,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Convenience for callers that want to skip the explicit
    /// definition struct (mostly tests).
    pub fn from_steps(steps: Vec<WorkflowStep>) -> Self {
        Self::new(WorkflowDefinition::new(steps))
    }

    pub fn with_context(mut self, context: serde_json::Value) -> Self {
        self.context = context;
        self
    }

    pub fn with_id(mut self, id: &str) -> Self {
        self.definition.id = id.to_string();
        self
    }

    pub fn with_checkpoint(mut self, strategy: CheckpointStrategy) -> Self {
        self.definition.checkpoint = strategy;
        self
    }

    pub fn with_entry_points(mut self, entry_points: Vec<EntryPoint>) -> Self {
        self.definition.entry_points = entry_points;
        self
    }

    pub fn id(&self) -> &str {
        &self.definition.id
    }

    pub fn steps(&self) -> &[WorkflowStep] {
        &self.definition.steps
    }

    pub fn step(&self, idx: usize) -> &WorkflowStep {
        &self.definition.steps[idx]
    }

    pub fn step_run(&self, idx: usize) -> &WorkflowStepRun {
        &self.step_runs[idx]
    }

    pub fn step_run_mut(&mut self, idx: usize) -> &mut WorkflowStepRun {
        &mut self.step_runs[idx]
    }

    pub fn step_run_by_id(&self, step_id: &str) -> Option<&WorkflowStepRun> {
        self.step_runs.iter().find(|s| s.step_id == step_id)
    }

    pub fn step_run_by_id_mut(&mut self, step_id: &str) -> Option<&mut WorkflowStepRun> {
        self.step_runs.iter_mut().find(|s| s.step_id == step_id)
    }

    /// Apply an entry point: mark steps not reachable from `starts_at` as
    /// Skipped, pre-populate their results from `preset_results`, and
    /// merge those into context so downstream `{steps.X}` references work.
    pub fn apply_entry_point(mut self, entry_point_id: &str) -> Result<Self, String> {
        let ep = self
            .definition
            .entry_points
            .iter()
            .find(|ep| ep.id == entry_point_id)
            .ok_or_else(|| format!("Entry point '{}' not found", entry_point_id))?
            .clone();

        if !self.definition.steps.iter().any(|s| s.id == ep.starts_at) {
            return Err(format!(
                "Entry point '{}' references step '{}' which does not exist",
                entry_point_id, ep.starts_at
            ));
        }

        let reachable = self.definition.reachable_from(&ep.starts_at);

        for (i, step) in self.definition.steps.iter().enumerate() {
            if !reachable.contains(&step.id) {
                self.step_runs[i].status = TaskStatus::Canceled;
                if let Some(result) = ep.preset_results.get(&step.id) {
                    self.step_runs[i].result = Some(result.clone());
                }
            }
        }

        if let Some(ctx) = self.context.as_object_mut() {
            let steps = ctx
                .entry("steps")
                .or_insert(serde_json::json!({}))
                .as_object_mut()
                .expect("steps must be an object");
            for (step_id, result) in &ep.preset_results {
                steps.insert(step_id.clone(), result.clone());
            }
        }

        Ok(self)
    }

    /// Initialize the run with validated input. Input is validated
    /// against `definition.input_schema` if present, then merged into
    /// `context`. Status flips to Running.
    pub fn with_input(mut self, input: serde_json::Value) -> Result<Self, String> {
        if let Some(ref schema_value) = self.definition.input_schema {
            let validator = jsonschema::validator_for(schema_value)
                .map_err(|e| format!("Invalid input_schema: {e}"))?;

            if !validator.is_valid(&input) {
                let errors: Vec<String> = validator
                    .iter_errors(&input)
                    .map(|e| format!("{}", e))
                    .collect();
                return Err(format!("Input validation failed: {}", errors.join("; ")));
            }
        }

        if let (Some(ctx), Some(inp)) = (self.context.as_object_mut(), input.as_object()) {
            for (k, v) in inp {
                ctx.insert(k.clone(), v.clone());
            }
            ctx.insert("input".to_string(), input.clone());
        }

        self.status = TaskStatus::Running;
        self.updated_at = Utc::now();
        Ok(self)
    }

    /// First pending step, if any.
    pub fn next_pending_step(&self) -> Option<(usize, &WorkflowStep)> {
        self.step_runs
            .iter()
            .enumerate()
            .find(|(_, s)| s.status == TaskStatus::Pending)
            .map(|(i, _)| (i, &self.definition.steps[i]))
    }

    /// All steps that can run now: pending + all dependencies completed.
    /// Pure query — does not mutate.
    pub fn runnable_steps(&self) -> Vec<(usize, &WorkflowStep)> {
        let mut runnable = vec![];
        for (i, step) in self.definition.steps.iter().enumerate() {
            if self.step_runs[i].status != TaskStatus::Pending {
                continue;
            }
            let deps_met = step.depends_on.iter().all(|dep_id| {
                self.definition
                    .steps
                    .iter()
                    .zip(self.step_runs.iter())
                    .any(|(s, sr)| {
                        &s.id == dep_id
                            && matches!(sr.status, TaskStatus::Completed | TaskStatus::Canceled)
                    })
            });
            if deps_met {
                runnable.push((i, step));
            }
        }
        runnable
    }

    pub fn is_complete(&self) -> bool {
        self.step_runs.iter().all(|s| {
            matches!(
                s.status,
                TaskStatus::Completed | TaskStatus::Canceled | TaskStatus::Failed
            )
        })
    }

    pub fn is_waiting_for_input(&self) -> bool {
        self.step_runs
            .iter()
            .any(|s| s.status == TaskStatus::InputRequired)
    }

    pub fn waiting_step(&self) -> Option<(usize, &WorkflowStep)> {
        self.step_runs
            .iter()
            .enumerate()
            .find(|(_, s)| s.status == TaskStatus::InputRequired)
            .map(|(i, _)| (i, &self.definition.steps[i]))
    }

    /// Resume a paused run by providing input for the waiting step.
    pub fn resume_step(
        &mut self,
        step_id: &str,
        result: serde_json::Value,
    ) -> Result<usize, String> {
        let idx = self
            .step_runs
            .iter()
            .position(|s| s.step_id == step_id && s.status == TaskStatus::InputRequired)
            .ok_or_else(|| {
                format!(
                    "Step '{}' not found or not in waiting_for_input state",
                    step_id
                )
            })?;

        self.step_runs[idx].status = TaskStatus::Completed;
        self.step_runs[idx].result = Some(result.clone());
        self.step_runs[idx].completed_at = Some(Utc::now());

        if let Some(ctx) = self.context.as_object_mut() {
            let steps = ctx
                .entry("steps")
                .or_insert(serde_json::json!({}))
                .as_object_mut()
                .expect("steps must be an object");
            steps.insert(step_id.to_string(), result);
        }

        self.status = TaskStatus::Running;
        self.updated_at = Utc::now();
        Ok(idx)
    }

    /// Stuck: blocked steps, nothing running, no path forward.
    pub fn is_stuck(&self) -> bool {
        let has_blocked = self
            .step_runs
            .iter()
            .any(|s| s.status == TaskStatus::Failed);
        let has_pending = self
            .step_runs
            .iter()
            .any(|s| s.status == TaskStatus::Pending);
        let has_running = self
            .step_runs
            .iter()
            .any(|s| s.status == TaskStatus::Running);

        if !has_blocked || has_running {
            return false;
        }

        if !has_pending {
            return true;
        }

        !self
            .definition
            .steps
            .iter()
            .zip(self.step_runs.iter())
            .any(|(step, run)| {
                run.status == TaskStatus::Pending
                    && step.depends_on.iter().all(|dep_id| {
                        self.definition
                            .steps
                            .iter()
                            .zip(self.step_runs.iter())
                            .any(|(s, sr)| {
                                &s.id == dep_id
                                    && matches!(
                                        sr.status,
                                        TaskStatus::Completed
                                            | TaskStatus::Pending
                                            | TaskStatus::Running
                                    )
                            })
                    })
            })
    }

    pub fn has_failed(&self) -> bool {
        self.step_runs
            .iter()
            .any(|s| s.status == TaskStatus::Failed)
    }

    /// Append a note to the run's log.
    pub fn add_note(&mut self, step_id: &str, message: &str) {
        self.notes.push(WorkflowNote {
            step_id: step_id.to_string(),
            message: message.to_string(),
            at: Utc::now(),
        });
        self.updated_at = Utc::now();
    }

    /// Validate the underlying DAG. Convenience that delegates to the
    /// definition's `detect_cycles`.
    pub fn detect_cycles(&self) -> Result<(), String> {
        self.definition.detect_cycles()
    }
}

// ============================================================================
// Entry Point — named starting positions for multi-entry workflows
// ============================================================================

/// A named entry point into a workflow.
/// Allows workflows to be started at different steps depending on context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryPoint {
    /// Unique identifier for this entry point (e.g., "import_from_docs", "grade_only").
    pub id: String,
    /// Human-readable label.
    pub label: String,
    /// Optional description of when to use this entry point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The step ID where execution begins.
    pub starts_at: String,
    /// Pre-populated step results for steps that are skipped.
    /// Maps step_id → result value. These steps are marked Done before execution starts.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub preset_results: HashMap<String, serde_json::Value>,
    /// Required input fields for this entry point (for UI/validation).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_inputs: Vec<String>,
    /// How this entry point is reached. Empty = default `Manual`
    /// only (direct API/UI invocation). Multiple triggers can target
    /// the same entry point — e.g. a slash command and a webhook
    /// both starting the same run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<distri_types::WorkflowTrigger>,
    /// Tags put on the run's task, templated from the input: `["ticket:{input.ticket_id}",
    /// "desk"]`. See [`EntryPoint::resolve_tags`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl EntryPoint {
    /// The entry point's `tags` for a run started with `input`: each one templated against
    /// `{input}`; a tag whose placeholder resolves to nothing (or is left unresolved) is
    /// dropped, the rest are trimmed, capped at 128 characters and deduplicated, in order.
    pub fn resolve_tags(&self, input: &serde_json::Value) -> Vec<String> {
        const MAX_TAG_CHARS: usize = 128;
        let ctx = serde_json::json!({ "input": input });
        let mut out: Vec<String> = Vec::new();
        for raw in &self.tags {
            // A placeholder that is missing, null or empty drops the tag (no `ticket:null`).
            let Some(tag) = crate::resolve::resolve_template_strict(raw, &ctx) else {
                continue;
            };
            let tag = tag.trim();
            if tag.is_empty() || tag.contains('{') || tag.ends_with(':') {
                continue;
            }
            let tag: String = tag.chars().take(MAX_TAG_CHARS).collect();
            if !out.contains(&tag) {
                out.push(tag);
            }
        }
        out
    }
}

// ============================================================================
// Workflow Step (template)
// ============================================================================

/// A single step in a workflow. **Template only** — runtime status /
/// result / timestamps live on `WorkflowStepRun`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStep {
    pub id: String,
    pub label: String,
    pub kind: StepKind,
    /// IDs of steps that must complete before this one can run.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Execution mode for this step.
    #[serde(default)]
    pub execution: StepExecution,
    /// Capabilities required to run this step.
    #[serde(default)]
    pub requires: Vec<StepRequirement>,
    /// Optional explicit input mapping for this step.
    /// Values can reference `{input.X}`, `{steps.step_id.X}`, `{env.X}`.
    /// If omitted, the step receives the full execution context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    /// Skip this step if the expression evaluates to true against the workflow context.
    /// Expression format: `{input.field_name}` — truthy check (field exists and is not null/false/empty).
    /// Supports negation: `!{input.field_name}` — skip if field is absent/falsy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_if: Option<String>,
    /// Run this step only when the expression is true (the inverse of `skip_if`). Evaluated
    /// once the step's dependencies are done, with the same syntax as `skip_if` plus
    /// `&&`, `||`, `<`, `>`, `<=`, `>=` and literals (`true`, `false`, numbers, `"text"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// What a failure of this step does to the run. `fail` (default) ends the run;
    /// `continue` records `{ok: false, error}` as the step's result and carries on.
    #[serde(default, skip_serializing_if = "OnFailure::is_fail")]
    pub on_failure: OnFailure,
    /// Pause the run before this step runs (a breakpoint in the definition).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pause_before: bool,
    /// Whether the step may be re-run without `force`. `None`: by kind (see `is_replay_safe`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_safe: Option<bool>,
    /// Run the step once per element of a list (`"{steps.pick.items}"`, or
    /// `{in, as, max, concurrency}`). The step's output is the array of per-item results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_each: Option<ForEach>,
}

/// `for_each` on a step: the list expression, or the list with its options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ForEach {
    /// `"{steps.pick.items}"`: the defaults for everything else.
    Expr(String),
    Spec(ForEachSpec),
}

/// The options of a `for_each`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForEachSpec {
    /// The list expression (a template resolving to an array, or to a JSON string holding one).
    #[serde(rename = "in")]
    pub items: String,
    /// The name an item has in templates (`{item.x}`). Default `item`.
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub as_name: Option<String>,
    /// The most items the step accepts; more fails the step. Default 50.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<usize>,
    /// How many items run at once. Default 1, at most 10.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,
}

/// Default most items of a `for_each`.
pub const FOR_EACH_DEFAULT_MAX: usize = 50;
/// The most items a `for_each` runs at once.
pub const FOR_EACH_MAX_CONCURRENCY: usize = 10;
/// The ceiling on a `for_each`'s `max`: a larger `max` is clamped to it.
pub const FOR_EACH_HARD_MAX: usize = 500;
/// The most bytes of one item's result a step row keeps in `items` (the step's output keeps
/// the whole result).
pub const FOR_EACH_ITEM_RESULT_MAX_BYTES: usize = 2048;

impl ForEach {
    pub fn items_expr(&self) -> &str {
        match self {
            ForEach::Expr(e) => e,
            ForEach::Spec(s) => &s.items,
        }
    }
    pub fn as_name(&self) -> &str {
        match self {
            ForEach::Spec(ForEachSpec {
                as_name: Some(n), ..
            }) if !n.trim().is_empty() => n.trim(),
            _ => "item",
        }
    }
    pub fn max(&self) -> usize {
        match self {
            ForEach::Spec(ForEachSpec { max: Some(m), .. }) => (*m).min(FOR_EACH_HARD_MAX),
            _ => FOR_EACH_DEFAULT_MAX,
        }
    }
    pub fn concurrency(&self) -> usize {
        match self {
            ForEach::Spec(ForEachSpec {
                concurrency: Some(c),
                ..
            }) => (*c).clamp(1, FOR_EACH_MAX_CONCURRENCY),
            _ => 1,
        }
    }
}

/// One item of a `for_each` step, as its row keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForEachItem {
    pub index: usize,
    /// `pending | running | completed | failed | paused`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// An agent item's own task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_task_id: Option<String>,
}

/// What a step's failure does to the run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnFailure {
    #[default]
    Fail,
    Continue,
    /// Park the run at the failed step until someone (an agent or a person) resolves it.
    Pause,
}

impl OnFailure {
    pub fn is_fail(&self) -> bool {
        matches!(self, OnFailure::Fail)
    }
}

impl WorkflowStep {
    fn new_step(id: &str, label: &str, kind: StepKind) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            kind,
            depends_on: vec![],
            execution: StepExecution::Sequential,
            requires: vec![],
            input: None,
            skip_if: None,
            when: None,
            on_failure: OnFailure::Fail,
            pause_before: false,
            replay_safe: None,
            for_each: None,
        }
    }

    /// Run this step once per element of `items_expr` (see [`ForEach`]).
    pub fn with_for_each(mut self, for_each: ForEach) -> Self {
        self.for_each = Some(for_each);
        self
    }

    /// Whether re-running this step has no side effects worth asking about (A3): the step's own
    /// `replay_safe`, else by kind. `agent_run`, `code`, `condition`, `set_state`, `checkpoint`,
    /// `wait_for_input` and a `GET` `api_call` are safe; `notify`, `reply`, `tool_call`,
    /// `script`, `memory` and other calls are not. `llm` and `person` are safe. A `code` step
    /// whose script made side-effecting SDK calls is not: see [`Self::is_replay_safe_after`].
    pub fn is_replay_safe(&self) -> bool {
        if let Some(v) = self.replay_safe {
            return v;
        }
        match &self.kind {
            StepKind::AgentRun { .. }
            | StepKind::Code { .. }
            | StepKind::Condition { .. }
            | StepKind::SetState { .. }
            | StepKind::Checkpoint { .. }
            | StepKind::WaitForInput { .. }
            | StepKind::Llm { .. }
            | StepKind::Person { .. } => true,
            // A look-up may have run in the client; it ran there, not here.
            StepKind::ClientTool { .. } => false,
            StepKind::ApiCall { method, .. } => method.eq_ignore_ascii_case("GET"),
            StepKind::Notify { .. }
            | StepKind::Reply { .. }
            | StepKind::ToolCall { .. }
            | StepKind::Script { .. }
            | StepKind::Memory { .. } => false,
        }
    }

    /// [`Self::is_replay_safe`], given the script calls the step's last attempt made: a `code`
    /// step that sent a message or ran a tool or an agent is not safe to rerun (unless the step
    /// says `replay_safe: true`).
    pub fn is_replay_safe_after(
        &self,
        calls: &[distri_types::script_sdk::ScriptCallRecord],
    ) -> bool {
        if let Some(v) = self.replay_safe {
            return v;
        }
        self.is_replay_safe() && !distri_types::script_sdk::any_side_effect(calls)
    }

    /// The kinds `for_each` cannot run (they park the run or route it).
    pub fn for_each_refused(&self) -> Option<&'static str> {
        match &self.kind {
            StepKind::Person { .. } => Some("person"),
            StepKind::ClientTool { .. } => Some("client_tool"),
            StepKind::WaitForInput { .. } => Some("wait_for_input"),
            StepKind::Condition { .. } => Some("condition"),
            _ => None,
        }
    }

    pub fn llm(id: &str, prompt: &str) -> Self {
        Self::new_step(
            id,
            id,
            StepKind::Llm {
                prompt: prompt.to_string(),
                system: None,
                model: None,
                output_schema: None,
                temperature: None,
                max_tokens: None,
            },
        )
    }

    pub fn person(id: &str, ask: &str) -> Self {
        Self::new_step(
            id,
            id,
            StepKind::Person {
                ask: ask.to_string(),
                to: None,
                buttons: vec![],
                input_schema: None,
                deadline_secs: None,
                notify_after_secs: None,
                then: None,
            },
        )
    }

    pub fn client_tool(id: &str, tool: &str, input: serde_json::Value) -> Self {
        Self::new_step(
            id,
            id,
            StepKind::ClientTool {
                tool: tool.to_string(),
                input,
                to: None,
                waits_on_person: None,
                notify_after_secs: None,
                deadline_secs: None,
                then: None,
            },
        )
    }

    pub fn pause_on_failure(mut self) -> Self {
        self.on_failure = OnFailure::Pause;
        self
    }

    pub fn with_pause_before(mut self) -> Self {
        self.pause_before = true;
        self
    }

    pub fn api_call(id: &str, label: &str, method: &str, url: &str) -> Self {
        Self::new_step(
            id,
            label,
            StepKind::ApiCall {
                method: method.to_string(),
                url: url.to_string(),
                body: None,
                headers: None,
                expect_status: None,
                timeout_secs: None,
            },
        )
    }

    pub fn agent_run(id: &str, label: &str, agent_id: &str, prompt: &str) -> Self {
        Self::new_step(
            id,
            label,
            StepKind::AgentRun {
                agent_id: agent_id.to_string(),
                prompt: prompt.to_string(),
                tools: vec![],
                skills: vec![],
                model: None,
                max_iterations: None,
            },
        )
    }

    pub fn script(id: &str, label: &str, command: &str) -> Self {
        Self::new_step(
            id,
            label,
            StepKind::Script {
                command: command.to_string(),
                args: vec![],
                cwd: None,
                env: None,
                timeout_secs: None,
                output_format: None,
                shell: None,
            },
        )
    }

    pub fn tool_call(id: &str, label: &str, tool_name: &str, input: serde_json::Value) -> Self {
        Self::new_step(
            id,
            label,
            StepKind::ToolCall {
                tool_name: tool_name.to_string(),
                input,
                agent_id: None,
            },
        )
    }

    pub fn condition(
        id: &str,
        label: &str,
        expression: &str,
        if_true: StepKind,
        if_false: Option<StepKind>,
    ) -> Self {
        Self::new_step(
            id,
            label,
            StepKind::Condition {
                expression: expression.to_string(),
                if_true: Some(Box::new(if_true)),
                if_false: if_false.map(Box::new),
                then: vec![],
                otherwise: vec![],
            },
        )
    }

    pub fn checkpoint(id: &str, label: &str, message: &str) -> Self {
        Self::new_step(
            id,
            label,
            StepKind::Checkpoint {
                message: message.to_string(),
            },
        )
    }

    pub fn wait_for_input(id: &str, label: &str, message: &str) -> Self {
        Self::new_step(
            id,
            label,
            StepKind::WaitForInput {
                message: message.to_string(),
                schema: None,
            },
        )
    }

    pub fn with_body(mut self, body: serde_json::Value) -> Self {
        if let StepKind::ApiCall {
            body: ref mut b, ..
        } = self.kind
        {
            *b = Some(body);
        }
        self
    }

    pub fn with_depends_on(mut self, deps: Vec<&str>) -> Self {
        self.depends_on = deps.into_iter().map(|s| s.to_string()).collect();
        self
    }

    pub fn parallel(mut self) -> Self {
        self.execution = StepExecution::Parallel;
        self
    }

    pub fn with_requires(mut self, requires: Vec<StepRequirement>) -> Self {
        self.requires = requires;
        self
    }

    pub fn with_cwd(mut self, cwd: &str) -> Self {
        if let StepKind::Script { cwd: ref mut c, .. } = self.kind {
            *c = Some(cwd.to_string());
        }
        self
    }

    pub fn with_timeout(mut self, secs: u64) -> Self {
        if let StepKind::Script {
            timeout_secs: ref mut t,
            ..
        } = self.kind
        {
            *t = Some(secs);
        }
        self
    }

    pub fn with_env(mut self, env: HashMap<String, String>) -> Self {
        if let StepKind::Script { env: ref mut e, .. } = self.kind {
            *e = Some(env);
        }
        self
    }

    pub fn with_input_mapping(mut self, input: serde_json::Value) -> Self {
        self.input = Some(input);
        self
    }

    pub fn with_skip_if(mut self, expression: &str) -> Self {
        self.skip_if = Some(expression.to_string());
        self
    }

    pub fn with_when(mut self, expression: &str) -> Self {
        self.when = Some(expression.to_string());
        self
    }

    pub fn continue_on_failure(mut self) -> Self {
        self.on_failure = OnFailure::Continue;
        self
    }

    /// A branch: evaluates `expression`; the steps in `then` run when it is true, the steps
    /// in `otherwise` when it is false. The other branch is skipped, along with every step
    /// that only depends on skipped branch steps.
    pub fn branch(id: &str, expression: &str, then: Vec<&str>, otherwise: Vec<&str>) -> Self {
        Self::new_step(
            id,
            id,
            StepKind::Condition {
                expression: expression.to_string(),
                if_true: None,
                if_false: None,
                then: then.into_iter().map(String::from).collect(),
                otherwise: otherwise.into_iter().map(String::from).collect(),
            },
        )
    }

    pub fn notify(id: &str, to: &str, text: &str) -> Self {
        Self::new_step(
            id,
            id,
            StepKind::Notify {
                to: to.to_string(),
                text: text.to_string(),
                buttons: vec![],
            },
        )
    }

    pub fn code(id: &str, source: &str) -> Self {
        Self::new_step(
            id,
            id,
            StepKind::Code {
                source: Some(source.to_string()),
                module: None,
                timeout_secs: None,
            },
        )
    }

    pub fn set_state(id: &str, values: serde_json::Value) -> Self {
        Self::new_step(id, id, StepKind::SetState { values })
    }
}

// ============================================================================
// Step Kind — what the step does
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StepKind {
    /// HTTP API call
    ApiCall {
        method: String,
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        headers: Option<HashMap<String, String>>,
        /// Status codes that count as success. When set, the call never fails on an HTTP
        /// status: the result is `{ok, status, body, latency_ms}` and a network error is
        /// `{ok: false, status: 0, error}`. A health check sets `[200]` and branches on `ok`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_status: Option<Vec<u16>>,
        /// Request timeout (default 30s).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },

    /// Shell script / command
    Script {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<HashMap<String, String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_format: Option<ScriptOutputFormat>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<ShellType>,
    },

    /// Delegate to a Distri agent (sub-agent run). Also read as `{"type": "agent", "agent":
    /// "<name>"}`; the agent may itself be a workflow (a nested DAG, run as the step's child task).
    #[serde(alias = "agent")]
    AgentRun {
        #[serde(alias = "agent")]
        agent_id: String,
        prompt: String,
        #[serde(default)]
        tools: Vec<String>,
        /// Skills to load for this agent step
        #[serde(default)]
        skills: Vec<String>,
        /// Override model for this step
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Limit agent loop iterations
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_iterations: Option<u32>,
    },

    /// Single tool invocation — not a full agent loop
    ToolCall {
        /// Tool name (must be registered)
        tool_name: String,
        /// Tool input parameters
        input: serde_json::Value,
        /// Agent context to execute in (for tools needing agent-scoped permissions)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<String>,
    },

    /// Conditional branch — evaluates `expression` against the context. The result is
    /// `{value: bool}`. Steps listed in `then` run only when it is true and steps listed in
    /// `else` only when it is false; the losing branch (and steps that depend only on it) is
    /// skipped. `if_true` / `if_false` run an inline step kind instead (legacy form).
    Condition {
        expression: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_true: Option<Box<StepKind>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_false: Option<Box<StepKind>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        then: Vec<String>,
        #[serde(default, rename = "else", skip_serializing_if = "Vec::is_empty")]
        otherwise: Vec<String>,
    },

    /// Send a message to a person or a channel through the host's notifier. `to` is
    /// `"owner"` (default: the workflow's owner, e.g. their Telegram chat) or
    /// `"channel:<id>"`. Without a notifier the text is emitted as a channel reply.
    Notify {
        #[serde(default = "default_notify_to")]
        to: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        buttons: Vec<Vec<distri_types::channel_commands::ReplyButtonSpec>>,
    },

    /// Run a `@distri/tool` TypeScript module with Deno through the host's code runner (the
    /// run's sandbox in the cloud). The step's resolved `input` is the module's input; its
    /// output is the step result. Permissions come from the module's frontmatter (`net` only).
    Code {
        /// The module source. `distri apply` and the blueprint loader fill it from `module`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        /// Path of the module relative to the workflow's folder (e.g. `tools/check.ts`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        module: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },

    /// Merge `values` (templated) into the workflow's state, kept between runs and read as
    /// `{state.x}`. A `null` value removes the key.
    SetState { values: serde_json::Value },

    /// No-op / marker step (for documentation or manual checkpoints)
    Checkpoint { message: String },

    /// Pause execution and wait for external/human input before continuing.
    /// The workflow saves state and stops. A resume call provides the input
    /// as the step result and continues from here.
    WaitForInput {
        /// Message to display to the human (what input is needed)
        message: String,
        /// Optional JSON Schema describing the expected input shape
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema: Option<serde_json::Value>,
    },

    /// Emit a channel reply (text + optional buttons). Rendered by the
    /// gateway per channel. `text` / button fields support the standard
    /// `{input.x}` / `{steps.id.x}` interpolation; `button_template`
    /// fields additionally support `{item.x}` per `buttons_from`
    /// element.
    Reply {
        text: String,
        /// Static buttons (rows: outer = top-to-bottom).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        buttons: Vec<Vec<distri_types::channel_commands::ReplyButtonSpec>>,
        /// Context path resolving to an array; one button per element.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        buttons_from: Option<String>,
        /// Template applied per `buttons_from` element.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button_template: Option<distri_types::channel_commands::ReplyButtonSpec>,
    },

    /// One model call, no tools, no loop. `prompt` and `system` are templated. With
    /// `output_schema` (a JSON Schema) the reply is parsed and validated, with one repair call;
    /// the step's output is the parsed value. Without it the output is `{text}`. The model is the
    /// workspace's default unless `model` names another.
    Llm {
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_schema: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        temperature: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_tokens: Option<u32>,
    },

    /// Ask a person and park the run until they answer (a pause with reason `person`).
    /// `to` is who may answer: one entry or a list of `members`, `owner`, `group:<name>`,
    /// `role:<role>`, `user:<id>`, `end_user:<id>` (templated). Default: `members` for a run a
    /// webhook, schedule or event started, `owner` for one a person started. `buttons` are
    /// answer labels. The answer (`complete {output}`) becomes the step's output `{answer, by}`.
    Person {
        ask: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<distri_types::AudienceSpec>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        buttons: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_schema: Option<serde_json::Value>,
        /// Overrides the workflow's `pause_deadline.after_secs` for this question.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_secs: Option<u64>,
        /// Tell the audience after this long if nobody answered (default 300).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notify_after_secs: Option<u64>,
        /// At the deadline: pass the question on (`{to: [..]}`), `fail`, or `{skip: <value>}`.
        /// Default: the workflow's `pause_deadline.then`, else fail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        then: Option<distri_types::DeadlineThen>,
    },

    /// Ask a client (the app a member or an end user has open) to run one of its tools, and park
    /// the run until it answers: a `client_tool` pending call with `request: {tool, input,
    /// waits_on_person, background: true, audience, notify_at}`. Its result is the step's
    /// output. `input` is templated. `to`, `notify_after_secs` and `then` as on `person`; the
    /// deadline is `deadline_secs`, else the workflow's `pause_deadline.after_secs`, else 72 h.
    ClientTool {
        /// The client tool to run. Templated against the run (never a rerun's override): a
        /// template here (`"{input.tool}"`) lets the starting payload pick **which** of the
        /// client's registered tools runs, so write the name out unless that is intended.
        tool: String,
        #[serde(default)]
        input: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<distri_types::AudienceSpec>,
        /// The tool asks a person something (`approval` | `question`); `None`: a look-up any
        /// open client in the audience may run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waits_on_person: Option<distri_types::WaitsOnPerson>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notify_after_secs: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_secs: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        then: Option<distri_types::DeadlineThen>,
    },

    /// Write to agent memory with no LLM call: a **signal** (how an output was received:
    /// `kind` = approved | edited | skipped | outcome | note, with `before`/`after`), an item
    /// (**write**: `uri` as `mem://…` or `folder/slug`, `l0`, `body`, `l1`?, `evidence`?), or a
    /// **forget** (`uri`, `reason`). The space defaults to the workflow's `[memory].space`, then
    /// the workflow's name; the scope to the workflow's `[memory].scope` template, then `"_"`.
    /// Every string field is templated (`{input.x}`, `{steps.id.x}`).
    Memory {
        op: MemoryStepOp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        /// Signal kind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        l0: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        l1: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        evidence: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// What a `memory` step does.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStepOp {
    Signal,
    Write,
    Forget,
}

fn default_notify_to() -> String {
    "owner".to_string()
}

// ============================================================================
// Step Requirement — what a step needs to run
// ============================================================================

/// A capability required to execute a step.
/// Uses namespaced skill identifiers:
/// - `native:shell`, `native:browser`, `native:network` — built-in
/// - `{provider}:{service}` — connections (e.g., `google:drive`, `slack:chat`)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StepRequirement {
    /// Namespaced skill identifier.
    pub skill: String,
    /// Required permissions/scopes within the skill.
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Optional extra constraints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,
}

impl StepRequirement {
    /// Create a native skill requirement (prefixed with "native:").
    pub fn native(skill: &str) -> Self {
        Self {
            skill: format!("native:{}", skill),
            permissions: vec![],
            config: None,
        }
    }

    /// Create a connection requirement (e.g., "google:drive").
    pub fn connection(provider: &str, service: &str) -> Self {
        Self {
            skill: format!("{}:{}", provider, service),
            permissions: vec![],
            config: None,
        }
    }

    pub fn with_permissions(mut self, perms: Vec<&str>) -> Self {
        self.permissions = perms.into_iter().map(|s| s.to_string()).collect();
        self
    }

    /// Get the namespace (part before ':').
    pub fn namespace(&self) -> Option<&str> {
        self.skill.split(':').next()
    }

    /// Get the skill name (part after ':').
    pub fn skill_name(&self) -> Option<&str> {
        self.skill.split(':').nth(1)
    }

    /// Check if this is a native skill.
    pub fn is_native(&self) -> bool {
        self.skill.starts_with("native:")
    }

    /// Validate the requirement. Returns error message if invalid.
    pub fn validate(&self) -> Result<(), String> {
        if !self.skill.contains(':') {
            return Err(format!(
                "Invalid skill identifier '{}': must be namespaced (e.g., 'native:shell', 'google:drive')",
                self.skill
            ));
        }

        if self.is_native() {
            let known = ["shell", "browser", "network", "agent", "tool"];
            if let Some(name) = self.skill_name() {
                if !known.contains(&name) {
                    return Err(format!(
                        "Unknown native skill '{}'. Known: {:?}",
                        name, known
                    ));
                }
            }
        }

        Ok(())
    }
}

// ============================================================================
// Checkpoint Strategy
// ============================================================================

/// How workflow state is checkpointed between steps.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CheckpointStrategy {
    /// Redis-based, thread+task scoped, auto-TTL.
    Internal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_secs: Option<u64>,
    },
    /// Client-registered tool handles persistence.
    /// Tool must support actions: save, load, list.
    External { tool_name: String },
}

impl Default for CheckpointStrategy {
    fn default() -> Self {
        CheckpointStrategy::Internal { ttl_secs: None }
    }
}

/// Metadata about a checkpoint snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointMeta {
    pub checkpoint_id: String,
    pub workflow_id: String,
    pub step_id: String,
    pub created_at: DateTime<Utc>,
}

// ============================================================================
// Enums
// ============================================================================

// `TaskStatus` is the single status model for both workflow runs and
// steps — the old `WorkflowStatus` and `StepStatus` enums are gone.
// Two engine-level nuances are recorded where they already are
// recorded:
//   - a *blocked* step (unmet `StepRequirement`) → `TaskStatus::Failed`
//     with the reason in `WorkflowStepRun.error` ("Missing skills: …");
//   - a *skipped* step (`skip_if`, or unreachable from the entry point)
//     → `TaskStatus::Canceled` with a run note.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StepExecution {
    /// Must wait for previous step to complete.
    #[default]
    Sequential,
    /// Can run in parallel with other parallel steps at the same level.
    Parallel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptOutputFormat {
    Text,
    Json,
    Stream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellType {
    Bash,
    Sh,
    Zsh,
}

// ============================================================================
// Step Result
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub status: TaskStatus,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    /// Updates to merge into workflow context for subsequent steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_updates: Option<serde_json::Value>,
    /// What a `code` step's script asked of the run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_calls: Vec<distri_types::script_sdk::ScriptCallRecord>,
}

impl StepResult {
    pub fn done(result: serde_json::Value) -> Self {
        Self {
            status: TaskStatus::Completed,
            result: Some(result),
            error: None,
            context_updates: None,
            script_calls: vec![],
        }
    }

    pub fn done_with_context(result: serde_json::Value, updates: serde_json::Value) -> Self {
        Self {
            status: TaskStatus::Completed,
            result: Some(result),
            error: None,
            context_updates: Some(updates),
            script_calls: vec![],
        }
    }

    pub fn failed(error: &str) -> Self {
        Self {
            status: TaskStatus::Failed,
            result: None,
            error: Some(error.to_string()),
            context_updates: None,
            script_calls: vec![],
        }
    }

    pub fn skipped() -> Self {
        Self {
            status: TaskStatus::Canceled,
            result: None,
            error: None,
            context_updates: None,
            script_calls: vec![],
        }
    }
}

// ============================================================================
// Workflow Note
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowNote {
    pub step_id: String,
    pub message: String,
    pub at: DateTime<Utc>,
}

// ============================================================================
// Workflow Run Summary (returned at end of execution)
// ============================================================================

/// Snapshot of one finished step in a `WorkflowRunSummary`.
///
/// Surfaces `distri_types::TaskStatus` at the boundary — engine-internal
/// `StepStatus` distinctions (Blocked / Skipped) translate via
/// `StepStatus → TaskStatus`. The original phase is still recoverable
/// from the `error` field for Blocked steps.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStepSummary {
    pub id: String,
    pub label: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Final summary of a workflow run — id, terminal status, and one row
/// per step. Returned to callers (e.g. the WorkflowAgent invoke result)
/// instead of an ad-hoc JSON shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunSummary {
    pub workflow_id: String,
    pub status: TaskStatus,
    pub steps: Vec<WorkflowStepSummary>,
    /// The definition's `result` template as evaluated when the run completed
    /// (`context.result`); `null` when the run has no template or did not complete.
    #[serde(default)]
    pub result: Option<serde_json::Value>,
}

impl WorkflowRunSummary {
    /// Build a summary from a finished `WorkflowRun` and its terminal
    /// `WorkflowStatus`. Translates statuses to `TaskStatus` at the
    /// boundary so consumers don't need to know about the engine's
    /// internal enums.
    pub fn from_run(run: &WorkflowRun, status: TaskStatus) -> Self {
        let steps = run
            .steps()
            .iter()
            .zip(run.step_runs.iter())
            .map(|(step, sr)| WorkflowStepSummary {
                id: step.id.clone(),
                label: step.label.clone(),
                status: sr.status.clone(),
                result: sr.result.clone(),
                error: sr.error.clone(),
            })
            .collect();
        let result = match status {
            TaskStatus::Completed => run.context.get("result").cloned(),
            _ => None,
        };
        Self {
            workflow_id: run.id().to_string(),
            status,
            steps,
            result,
        }
    }
}
