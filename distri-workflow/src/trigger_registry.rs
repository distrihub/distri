//! Routing index from declared workflow triggers back to the
//! `(agent_id, entry_point_id)` that should be invoked.
//!
//! Built (or rebuilt) on orchestrator boot from every
//! `WorkflowAgentDefinition` in the agent store, and updated when an
//! agent upserts. The registry is what makes inbound stimuli —
//! `/v1/workflows/webhook/{path}` requests, the scheduler tick,
//! event-bus publishes, A2A `message/send` to a workflow-as-tool —
//! resolve back to a concrete workflow run.
//!
//! Implementations: in-memory (tests + OSS server-cli); Redis-backed
//! follows for the cloud (so multiple cloud processes see the same
//! routing without each having to rebuild on boot).

use crate::types::WorkflowDefinition;
use distri_types::WorkflowTrigger;
use std::collections::HashMap;

/// What a registry hit resolves to.
///
/// `workspace_id` is the tenant the agent belongs to (cloud); `None`
/// for OSS / single-tenant deployments. The webhook / scheduler /
/// event dispatchers use it to set the task-local workspace context
/// before spawning the run.
#[derive(Debug, Clone, PartialEq)]
pub struct TriggerBinding {
    pub agent_id: String,
    pub workspace_id: Option<String>,
    pub entry_point_id: String,
    pub trigger: WorkflowTrigger,
}

/// Persist and query the trigger -> (agent_id, entry_point_id) routing.
///
/// Bindings belong to an agent **within a workspace**: agent names are
/// only unique per workspace, so two workspaces can each register an agent
/// called `daily_report` without touching the other's triggers.
/// `workspace_id` is `None` for OSS / single-tenant deployments.
#[async_trait::async_trait]
pub trait WorkflowTriggerRegistry: Send + Sync {
    /// Register all triggers from an agent's workflow definition.
    /// Overwrites any previous bindings for this agent in this workspace
    /// (call after upsert).
    ///
    /// Webhook paths are **first-writer-only**: a path another owner holds is
    /// never taken over, in the legacy global index (`find_webhook`) or in the
    /// workspace's keyed index (`find_webhook_in`). See
    /// [`register_with_report`](Self::register_with_report) for the warnings.
    async fn register(
        &self,
        agent_id: &str,
        workspace_id: Option<&str>,
        def: &WorkflowDefinition,
    ) -> anyhow::Result<()>;

    /// [`register`](Self::register), saying which webhook paths it could not
    /// take because another owner holds them. The default registers and
    /// reports nothing (for registries written before the report existed).
    async fn register_with_report(
        &self,
        agent_id: &str,
        workspace_id: Option<&str>,
        def: &WorkflowDefinition,
    ) -> anyhow::Result<RegisterReport> {
        self.register(agent_id, workspace_id, def).await?;
        Ok(RegisterReport::default())
    }

    /// Remove all bindings for an agent in a workspace.
    async fn unregister(&self, agent_id: &str, workspace_id: Option<&str>) -> anyhow::Result<()>;

    /// Resolve the binding for a `Webhook { path }` trigger through the
    /// **legacy global index**: the route `/v1/workflows/webhook/{path}`,
    /// where the path is the whole address. The **first** owner to register
    /// a path holds it until it unregisters (or stops declaring the path); a
    /// later owner never overwrites it and is reachable only through
    /// [`find_webhook_in`](Self::find_webhook_in).
    async fn find_webhook(&self, path: &str) -> anyhow::Result<Option<TriggerBinding>>;

    /// Resolve a webhook path **within one workspace**: the route
    /// `/v1/workflows/hooks/{workspace_id}/{path}`. Never returns another
    /// workspace's binding. Within a workspace the first agent to register a
    /// path holds it.
    ///
    /// The default reads the legacy index and keeps the hit only when it
    /// belongs to `workspace_id`: never wrong across workspaces, but blind to
    /// an owner the legacy index refused. Registries override it.
    async fn find_webhook_in(
        &self,
        workspace_id: Option<&str>,
        path: &str,
    ) -> anyhow::Result<Option<TriggerBinding>> {
        Ok(self
            .find_webhook(path)
            .await?
            .filter(|b| b.workspace_id.as_deref() == workspace_id))
    }

    /// Resolve the binding for a `Tool { name }` trigger (workflow
    /// exposed as an A2A skill) in a workspace.
    async fn find_tool(
        &self,
        tool_name: &str,
        workspace_id: Option<&str>,
    ) -> anyhow::Result<Option<TriggerBinding>>;

    /// All bindings for an `Event { topic }` trigger in a workspace.
    /// Returns every subscriber so the event bus can fan-out.
    async fn find_event(
        &self,
        topic: &str,
        workspace_id: Option<&str>,
    ) -> anyhow::Result<Vec<TriggerBinding>>;

    /// All bindings that are `Schedule { … }` triggers. The
    /// scheduler tick walks this list each interval and fires due
    /// runs.
    async fn list_schedules(&self) -> anyhow::Result<Vec<TriggerBinding>>;
}

/// What [`WorkflowTriggerRegistry::register_with_report`] could not do.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RegisterReport {
    pub warnings: Vec<RegisterWarning>,
}

impl RegisterReport {
    pub fn is_clean(&self) -> bool {
        self.warnings.is_empty()
    }
}

/// A webhook path the registering agent declared but does not hold. The
/// warning never names the owner that holds it (it may be another workspace).
#[derive(Debug, Clone, PartialEq)]
pub enum RegisterWarning {
    /// The legacy address `/v1/workflows/webhook/{path}` belongs to another
    /// owner: this binding is reachable only by the workspace-keyed address.
    LegacyWebhookPathHeld {
        path: String,
        entry_point_id: String,
    },
    /// Another agent of the same workspace holds the path: this binding is
    /// not reachable by any webhook address.
    WebhookPathHeldInWorkspace {
        path: String,
        entry_point_id: String,
    },
}

impl RegisterWarning {
    pub fn message(&self) -> String {
        match self {
            RegisterWarning::LegacyWebhookPathHeld {
                path,
                entry_point_id,
            } => format!(
                "webhook path `{path}` (entry point `{entry_point_id}`) is already used at the \
                 legacy address; this trigger is reachable only at its workspace address"
            ),
            RegisterWarning::WebhookPathHeldInWorkspace {
                path,
                entry_point_id,
            } => format!(
                "webhook path `{path}` (entry point `{entry_point_id}`) is already used by \
                 another workflow in this workspace; this trigger is not reachable"
            ),
        }
    }
}

/// The agent a set of bindings belongs to: `(workspace_id, agent_id)`.
type Owner = (Option<String>, String);

fn owner(agent_id: &str, workspace_id: Option<&str>) -> Owner {
    (workspace_id.map(str::to_string), agent_id.to_string())
}

/// In-memory registry: bindings per `(workspace_id, agent_id)`, scanned
/// for tool / event / schedule lookups; webhook paths go through two
/// first-writer-only indices (legacy global, and keyed by workspace). The
/// Redis impl keeps the same ownership with per-kind secondary indices.
#[derive(Default)]
pub struct InMemoryWorkflowTriggerRegistry {
    inner: std::sync::Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    bindings: HashMap<Owner, Vec<TriggerBinding>>,
    /// Legacy `/v1/workflows/webhook/{path}`: path -> the first owner.
    legacy_webhooks: HashMap<String, Owner>,
    /// `/v1/workflows/hooks/{workspace_id}/{path}`: (workspace, path) -> the
    /// first owner in that workspace.
    keyed_webhooks: HashMap<(Option<String>, String), Owner>,
}

fn webhook_path(t: &WorkflowTrigger) -> Option<&str> {
    match t {
        WorkflowTrigger::Webhook { path, .. } => Some(path.as_str()),
        _ => None,
    }
}

impl Inner {
    /// The owner's binding for webhook `path`.
    fn webhook_binding(&self, owner: &Owner, path: &str) -> Option<TriggerBinding> {
        self.bindings
            .get(owner)?
            .iter()
            .find(|b| webhook_path(&b.trigger) == Some(path))
            .cloned()
    }

    /// Drop the owner's holds on webhook paths it no longer declares
    /// (`keep`), in both indices.
    fn release_webhooks(&mut self, owner: &Owner, keep: &[&str]) {
        self.legacy_webhooks
            .retain(|path, o| o != owner || keep.contains(&path.as_str()));
        self.keyed_webhooks
            .retain(|(_, path), o| o != owner || keep.contains(&path.as_str()));
    }
}

impl InMemoryWorkflowTriggerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn collect_bindings(
        agent_id: &str,
        workspace_id: Option<&str>,
        def: &WorkflowDefinition,
    ) -> Vec<TriggerBinding> {
        let mut out = Vec::new();
        for ep in &def.entry_points {
            for trigger in &ep.triggers {
                out.push(TriggerBinding {
                    agent_id: agent_id.to_string(),
                    workspace_id: workspace_id.map(|s| s.to_string()),
                    entry_point_id: ep.id.clone(),
                    trigger: trigger.clone(),
                });
            }
        }
        out
    }
}

#[async_trait::async_trait]
impl WorkflowTriggerRegistry for InMemoryWorkflowTriggerRegistry {
    async fn register(
        &self,
        agent_id: &str,
        workspace_id: Option<&str>,
        def: &WorkflowDefinition,
    ) -> anyhow::Result<()> {
        self.register_with_report(agent_id, workspace_id, def)
            .await
            .map(|_| ())
    }

    async fn register_with_report(
        &self,
        agent_id: &str,
        workspace_id: Option<&str>,
        def: &WorkflowDefinition,
    ) -> anyhow::Result<RegisterReport> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let me = owner(agent_id, workspace_id);
        let bindings = Self::collect_bindings(agent_id, workspace_id, def);
        let declared: Vec<&str> = bindings
            .iter()
            .filter_map(|b| webhook_path(&b.trigger))
            .collect();
        guard.release_webhooks(&me, &declared);
        let mut report = RegisterReport::default();
        for b in &bindings {
            let Some(path) = webhook_path(&b.trigger) else {
                continue;
            };
            let keyed = guard
                .keyed_webhooks
                .entry((me.0.clone(), path.to_string()))
                .or_insert_with(|| me.clone());
            if *keyed != me {
                report
                    .warnings
                    .push(RegisterWarning::WebhookPathHeldInWorkspace {
                        path: path.to_string(),
                        entry_point_id: b.entry_point_id.clone(),
                    });
                continue;
            }
            let legacy = guard
                .legacy_webhooks
                .entry(path.to_string())
                .or_insert_with(|| me.clone());
            if *legacy != me {
                report
                    .warnings
                    .push(RegisterWarning::LegacyWebhookPathHeld {
                        path: path.to_string(),
                        entry_point_id: b.entry_point_id.clone(),
                    });
            }
        }
        guard.bindings.insert(me, bindings);
        Ok(report)
    }

    async fn unregister(&self, agent_id: &str, workspace_id: Option<&str>) -> anyhow::Result<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let me = owner(agent_id, workspace_id);
        guard.release_webhooks(&me, &[]);
        guard.bindings.remove(&me);
        Ok(())
    }

    async fn find_webhook(&self, path: &str) -> anyhow::Result<Option<TriggerBinding>> {
        let guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(guard
            .legacy_webhooks
            .get(path)
            .and_then(|o| guard.webhook_binding(o, path)))
    }

    async fn find_webhook_in(
        &self,
        workspace_id: Option<&str>,
        path: &str,
    ) -> anyhow::Result<Option<TriggerBinding>> {
        let guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let key = (workspace_id.map(str::to_string), path.to_string());
        Ok(guard
            .keyed_webhooks
            .get(&key)
            .filter(|o| o.0.as_deref() == workspace_id)
            .and_then(|o| guard.webhook_binding(o, path)))
    }

    async fn find_tool(
        &self,
        tool_name: &str,
        workspace_id: Option<&str>,
    ) -> anyhow::Result<Option<TriggerBinding>> {
        let guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let in_workspace = guard
            .bindings
            .iter()
            .filter(|((ws, _), _)| ws.as_deref() == workspace_id)
            .map(|(_, entries)| entries);
        for entries in in_workspace {
            for binding in entries {
                if let WorkflowTrigger::Tool { name, .. } = &binding.trigger {
                    if name == tool_name {
                        return Ok(Some(binding.clone()));
                    }
                }
            }
        }
        Ok(None)
    }

    async fn find_event(
        &self,
        topic: &str,
        workspace_id: Option<&str>,
    ) -> anyhow::Result<Vec<TriggerBinding>> {
        let guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let mut out = Vec::new();
        let in_workspace = guard
            .bindings
            .iter()
            .filter(|((ws, _), _)| ws.as_deref() == workspace_id)
            .map(|(_, entries)| entries);
        for entries in in_workspace {
            for binding in entries {
                if let WorkflowTrigger::Event { topic: t, .. } = &binding.trigger {
                    if t == topic {
                        out.push(binding.clone());
                    }
                }
            }
        }
        Ok(out)
    }

    async fn list_schedules(&self) -> anyhow::Result<Vec<TriggerBinding>> {
        let guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let mut out = Vec::new();
        for entries in guard.bindings.values() {
            for binding in entries {
                if matches!(&binding.trigger, WorkflowTrigger::Schedule { .. }) {
                    out.push(binding.clone());
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{EntryPoint, WorkflowDefinition, WorkflowStep};
    use distri_types::workflow_triggers::WebhookAuth;

    fn def_with(triggers: Vec<WorkflowTrigger>) -> WorkflowDefinition {
        WorkflowDefinition::new(vec![WorkflowStep::checkpoint("s", "S", "ok")]).with_entry_points(
            vec![EntryPoint {
                id: "main".into(),
                label: "Main".into(),
                description: None,
                starts_at: "s".into(),
                preset_results: Default::default(),
                required_inputs: vec![],
                triggers,
                tags: vec![],
            }],
        )
    }

    #[tokio::test]
    async fn register_then_find_webhook() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        let def = def_with(vec![WorkflowTrigger::Webhook {
            path: "github".into(),
            methods: vec!["POST".into()],
            auth: WebhookAuth::None,
            response: Default::default(),
            callback: None,
        }]);
        reg.register("agent-1", None, &def).await.unwrap();

        let hit = reg.find_webhook("github").await.unwrap().unwrap();
        assert_eq!(hit.agent_id, "agent-1");
        assert_eq!(hit.entry_point_id, "main");

        assert!(reg.find_webhook("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn register_then_find_tool() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        let def = def_with(vec![WorkflowTrigger::Tool {
            name: "summarize".into(),
            description: "summarize a document".into(),
            input_schema: None,
        }]);
        reg.register("wf-summarize", None, &def).await.unwrap();

        let hit = reg.find_tool("summarize", None).await.unwrap().unwrap();
        assert_eq!(hit.agent_id, "wf-summarize");

        assert!(reg.find_tool("nope", None).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn find_event_fans_out() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        let def_a = def_with(vec![WorkflowTrigger::Event {
            topic: "user.signup".into(),
            filter: None,
        }]);
        let def_b = def_with(vec![WorkflowTrigger::Event {
            topic: "user.signup".into(),
            filter: None,
        }]);
        reg.register("agent-a", None, &def_a).await.unwrap();
        reg.register("agent-b", None, &def_b).await.unwrap();

        let hits = reg.find_event("user.signup", None).await.unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[tokio::test]
    async fn list_schedules_returns_only_schedule_triggers() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        let def = def_with(vec![
            WorkflowTrigger::Schedule {
                cron: "0 * * * *".into(),
                timezone: None,
                enabled: true,
                input: None,
                deliver_to: None,
            },
            WorkflowTrigger::Manual,
        ]);
        reg.register("nightly", None, &def).await.unwrap();

        let sched = reg.list_schedules().await.unwrap();
        assert_eq!(sched.len(), 1);
        assert!(matches!(sched[0].trigger, WorkflowTrigger::Schedule { .. }));
    }

    #[tokio::test]
    async fn unregister_clears_bindings() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        let def = def_with(vec![WorkflowTrigger::Webhook {
            path: "stripe".into(),
            methods: vec![],
            auth: WebhookAuth::None,
            response: Default::default(),
            callback: None,
        }]);
        reg.register("billing", None, &def).await.unwrap();
        assert!(reg.find_webhook("stripe").await.unwrap().is_some());

        reg.unregister("billing", None).await.unwrap();
        assert!(reg.find_webhook("stripe").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn register_overwrites_previous_bindings_for_agent() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        let def_v1 = def_with(vec![WorkflowTrigger::Webhook {
            path: "v1".into(),
            methods: vec![],
            auth: WebhookAuth::None,
            response: Default::default(),
            callback: None,
        }]);
        reg.register("api", None, &def_v1).await.unwrap();
        assert!(reg.find_webhook("v1").await.unwrap().is_some());

        // Re-register with a different path — v1 should disappear.
        let def_v2 = def_with(vec![WorkflowTrigger::Webhook {
            path: "v2".into(),
            methods: vec![],
            auth: WebhookAuth::None,
            response: Default::default(),
            callback: None,
        }]);
        reg.register("api", None, &def_v2).await.unwrap();
        assert!(reg.find_webhook("v1").await.unwrap().is_none());
        assert!(reg.find_webhook("v2").await.unwrap().is_some());
    }

    fn nightly() -> WorkflowDefinition {
        def_with(vec![
            WorkflowTrigger::Schedule {
                cron: "0 0 8 * * *".into(),
                timezone: None,
                enabled: true,
                input: None,
                deliver_to: None,
            },
            WorkflowTrigger::Tool {
                name: "brief".into(),
                description: "morning brief".into(),
                input_schema: None,
            },
        ])
    }

    #[tokio::test]
    async fn same_agent_name_in_two_workspaces_stays_apart() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        reg.register("daily", Some("ws-a"), &nightly())
            .await
            .unwrap();
        reg.register("daily", Some("ws-b"), &nightly())
            .await
            .unwrap();

        let mut owners: Vec<_> = reg
            .list_schedules()
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.workspace_id)
            .collect();
        owners.sort();
        assert_eq!(
            owners,
            vec![Some("ws-a".to_string()), Some("ws-b".to_string())]
        );

        let hit = reg.find_tool("brief", Some("ws-b")).await.unwrap().unwrap();
        assert_eq!(hit.workspace_id.as_deref(), Some("ws-b"));
        assert!(reg
            .find_tool("brief", Some("ws-c"))
            .await
            .unwrap()
            .is_none());

        // Removing one workspace's agent leaves the other's schedule.
        reg.unregister("daily", Some("ws-a")).await.unwrap();
        let left = reg.list_schedules().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].workspace_id.as_deref(), Some("ws-b"));
    }

    fn hook(path: &str) -> WorkflowDefinition {
        def_with(vec![WorkflowTrigger::Webhook {
            path: path.into(),
            methods: vec!["POST".into()],
            auth: WebhookAuth::None,
            response: Default::default(),
            callback: None,
        }])
    }

    #[tokio::test]
    async fn legacy_webhook_path_cannot_be_taken_over() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        let first = reg
            .register_with_report("desk", Some("ws-a"), &hook("tickets"))
            .await
            .unwrap();
        assert!(first.is_clean());

        // Workspace B declares the same path: it does not overwrite A, and is told so.
        let second = reg
            .register_with_report("desk", Some("ws-b"), &hook("tickets"))
            .await
            .unwrap();
        assert_eq!(
            second.warnings,
            vec![RegisterWarning::LegacyWebhookPathHeld {
                path: "tickets".into(),
                entry_point_id: "main".into(),
            }]
        );
        let legacy = reg.find_webhook("tickets").await.unwrap().unwrap();
        assert_eq!(legacy.workspace_id.as_deref(), Some("ws-a"));

        // B re-registering (an upsert) still does not take it.
        reg.register("desk", Some("ws-b"), &hook("tickets"))
            .await
            .unwrap();
        let legacy = reg.find_webhook("tickets").await.unwrap().unwrap();
        assert_eq!(legacy.workspace_id.as_deref(), Some("ws-a"));
        // A re-registering keeps its hold.
        reg.register("desk", Some("ws-a"), &hook("tickets"))
            .await
            .unwrap();
        let legacy = reg.find_webhook("tickets").await.unwrap().unwrap();
        assert_eq!(legacy.workspace_id.as_deref(), Some("ws-a"));

        // B is reachable by its keyed address only.
        let b = reg
            .find_webhook_in(Some("ws-b"), "tickets")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b.workspace_id.as_deref(), Some("ws-b"));
    }

    #[tokio::test]
    async fn keyed_webhook_lookup_never_crosses_workspaces() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        reg.register("desk", Some("ws-a"), &hook("tickets"))
            .await
            .unwrap();

        let a = reg
            .find_webhook_in(Some("ws-a"), "tickets")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a.workspace_id.as_deref(), Some("ws-a"));
        assert!(reg
            .find_webhook_in(Some("ws-b"), "tickets")
            .await
            .unwrap()
            .is_none());
        assert!(reg
            .find_webhook_in(None, "tickets")
            .await
            .unwrap()
            .is_none());
        assert!(reg
            .find_webhook_in(Some("ws-a"), "other")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn keyed_path_is_first_writer_within_a_workspace() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        reg.register("desk", Some("ws-a"), &hook("tickets"))
            .await
            .unwrap();
        let report = reg
            .register_with_report("desk2", Some("ws-a"), &hook("tickets"))
            .await
            .unwrap();
        assert_eq!(
            report.warnings,
            vec![RegisterWarning::WebhookPathHeldInWorkspace {
                path: "tickets".into(),
                entry_point_id: "main".into(),
            }]
        );
        let hit = reg
            .find_webhook_in(Some("ws-a"), "tickets")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hit.agent_id, "desk");
        assert_eq!(
            reg.find_webhook("tickets").await.unwrap().unwrap().agent_id,
            "desk"
        );
    }

    #[tokio::test]
    async fn a_released_path_goes_to_the_next_registration() {
        let reg = InMemoryWorkflowTriggerRegistry::new();
        reg.register("desk", Some("ws-a"), &hook("tickets"))
            .await
            .unwrap();
        reg.register("desk", Some("ws-b"), &hook("tickets"))
            .await
            .unwrap();

        // A stops declaring the path: the legacy address is free, and B (which never
        // held it) is not promoted on its own.
        reg.register("desk", Some("ws-a"), &hook("orders"))
            .await
            .unwrap();
        assert!(reg.find_webhook("tickets").await.unwrap().is_none());
        assert!(reg
            .find_webhook_in(Some("ws-a"), "tickets")
            .await
            .unwrap()
            .is_none());

        // B's next registration takes it.
        let report = reg
            .register_with_report("desk", Some("ws-b"), &hook("tickets"))
            .await
            .unwrap();
        assert!(report.is_clean());
        assert_eq!(
            reg.find_webhook("tickets")
                .await
                .unwrap()
                .unwrap()
                .workspace_id
                .as_deref(),
            Some("ws-b")
        );

        // Unregistering releases both indices.
        reg.unregister("desk", Some("ws-b")).await.unwrap();
        assert!(reg.find_webhook("tickets").await.unwrap().is_none());
        assert!(reg
            .find_webhook_in(Some("ws-b"), "tickets")
            .await
            .unwrap()
            .is_none());
    }
}
