pub mod in_process;

#[cfg(test)]
mod tests;

use async_trait::async_trait;
use distri_types::{AgentEvent, AgentEventType};
use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use std::sync::Arc;

use crate::worker::mailbox::{AgentMessage, MailboxReceiver};

// ── CancellationSignal ─────────────────────────────────────────────

/// Trait for cooperative abort signaling across process boundaries.
///
/// Implementations:
/// - `InMemoryCancellationSignal`: wraps tokio CancellationToken (for OSS/CLI)
/// - `RedisCancellationSignal`: checks Redis key (for cloud, cross-node)
#[async_trait]
pub trait CancellationSignal: Send + Sync {
    /// Check if cancellation has been requested.
    async fn is_cancelled(&self) -> bool;

    /// Future that resolves when cancellation is requested.
    /// Used in `tokio::select!` to race against execution.
    async fn cancelled(&self);
}

// ── AgentEventBroadcaster ──────────────────────────────────────────

/// Trait for broadcasting agent events to multiple subscribers.
///
/// Events are keyed by task_id. Publishers emit events for a specific task,
/// and subscribers receive a stream of events for that task.
///
/// Implementations:
/// - `InProcessBroadcaster`: in-memory via tokio broadcast channels (for distri-server)
/// - `RedisBroadcaster`: Redis pub/sub (for distri-cloud, implemented there)
#[async_trait]
pub trait AgentEventBroadcaster: Send + Sync + 'static {
    /// Publish an event for a task. Called by the A2A stream as it processes events.
    async fn publish(&self, task_id: &str, event: AgentEvent) -> anyhow::Result<()>;

    /// Subscribe to events for a task. Returns a stream that yields events
    /// as they are published. The stream closes when the broadcaster is dropped
    /// or the channel is exhausted.
    async fn subscribe(&self, task_id: &str) -> anyhow::Result<BoxStream<'static, AgentEvent>>;

    /// Whether `subscribe` replays the events published before the
    /// subscription (a per-task log). When it doesn't, `tasks/resubscribe`
    /// replays the task's persisted history itself before going live.
    fn replays_history(&self) -> bool {
        false
    }

    /// Record that inner_task_id was spawned by the run identified by outer_run_id.
    /// Used by OtelHooks to parent inner invoke_agent spans under the outer one.
    async fn set_parent_run(&self, inner_task_id: &str, outer_run_id: &str) -> anyhow::Result<()> {
        let _ = (inner_task_id, outer_run_id);
        Ok(())
    }

    /// Look up the outer run_id for a task spawned by a RemoteAgent.
    /// Returns None if this task was not spawned as a subtask.
    async fn get_parent_run(&self, task_id: &str) -> anyhow::Result<Option<String>> {
        let _ = task_id;
        Ok(None)
    }

    /// Subscribe and follow a task to completion.
    ///
    /// Returns a stream that yields all events for the task — including the
    /// terminal `RunFinished` or `RunError` event — and then closes.
    async fn follow_stream(&self, task_id: &str) -> anyhow::Result<BoxStream<'static, AgentEvent>> {
        let inner = self.subscribe(task_id).await?;
        Ok(Box::pin(until_own_terminal(inner, task_id.to_string())))
    }
}

/// Wrap a raw event stream so it auto-closes the moment the SUBSCRIBED
/// task's own `RunFinished` or `RunError` arrives. Sub-agent terminal
/// events (`event.task_id != subscribed_task_id`) flow through but DON'T
/// close the stream — that's load-bearing for parent SSE subscriptions
/// that need to keep receiving events after a fork finishes. Shared
/// between in-memory and Redis broadcaster impls so both have identical
/// terminate semantics.
pub fn until_own_terminal<S>(
    stream: S,
    subscribed_task_id: String,
) -> impl futures_util::Stream<Item = AgentEvent>
where
    S: futures_util::Stream<Item = AgentEvent> + Send + 'static,
{
    async_stream::stream! {
        futures_util::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            let is_own_terminal = event.task_id == subscribed_task_id
                && matches!(
                    &event.event,
                    AgentEventType::RunFinished { .. } | AgentEventType::RunError { .. }
                );
            yield event;
            if is_own_terminal {
                break;
            }
        }
    }
}

// ── AgentTaskCoordinator ───────────────────────────────────────────

/// Manages task lifecycle: cancellation, mailbox, name resolution.
///
/// Companion to `AgentEventBroadcaster` for background-first execution.
/// The broadcaster handles event streaming; the coordinator handles task lifecycle.
///
/// Implementations:
/// - `InProcessCoordinator`: DashMap-based, in-memory (OSS/CLI)
/// - `RedisCoordinator`: Redis-backed, cross-node (cloud)
#[async_trait]
pub trait AgentTaskCoordinator: Send + Sync + 'static {
    /// Register a task before execution starts.
    /// Returns a CancellationSignal for cooperative abort by the agent loop.
    /// `thread_id` is required so the coordinator can delegate to TaskStore.
    ///
    /// `workspace_id` scopes `agent_name` (and the task id as a name): two
    /// customers' agents with one name never reach each other's mailbox.
    async fn register_task(
        &self,
        task_id: &str,
        thread_id: &str,
        workspace_id: Option<&str>,
        agent_name: Option<&str>,
    ) -> anyhow::Result<Arc<dyn CancellationSignal>>;

    /// Signal cancellation for a task. Works across nodes in Redis impl.
    async fn cancel(&self, task_id: &str) -> anyhow::Result<()>;

    /// Mark task as completed (cleanup resources).
    async fn complete_task(&self, task_id: &str) -> anyhow::Result<()>;

    /// Check if task is still registered (not completed).
    async fn is_running(&self, task_id: &str) -> bool;

    /// Deliver a message to a running task's mailbox (inter-agent communication).
    async fn deliver_message(&self, task_id: &str, msg: AgentMessage) -> anyhow::Result<()>;

    /// Take the mailbox receiver for a task. Called once after register_task to give
    /// the mailbox receiver to the agent loop.
    async fn take_mailbox(&self, task_id: &str) -> anyhow::Result<Box<dyn MailboxReceiver>>;

    /// Resolve an agent name, or a task id, to a running task of
    /// `workspace_id` (for SendMessage routing). A name or task of another
    /// workspace is not found.
    async fn resolve_name(&self, workspace_id: Option<&str>, name: &str) -> Option<String>;

    /// Register a name → task_id mapping in `workspace_id` (called when an
    /// agent is spawned with a name).
    async fn register_name(
        &self,
        workspace_id: Option<&str>,
        name: &str,
        task_id: &str,
    ) -> anyhow::Result<()>;

    /// Record the active task for a conversation channel so a subsequent
    /// `/stop` from the same channel can find it. `channel_id` is the
    /// `channels.id` UUID. No-op when the caller doesn't have a channel
    /// context (e.g. CLI / web runs).
    async fn set_channel_task(&self, channel_id: &str, task_id: &str) -> anyhow::Result<()> {
        let _ = (channel_id, task_id);
        Ok(())
    }

    /// Look up the active task_id for a channel. Implementations should
    /// return `None` if the stored task is no longer running (the channel
    /// was hit, but the agent finished between pings).
    async fn get_channel_task(&self, channel_id: &str) -> anyhow::Result<Option<String>> {
        let _ = channel_id;
        Ok(None)
    }

    /// Clear the channel → task mapping. Called when a stream drains or the
    /// task enters a terminal state.
    async fn clear_channel_task(&self, channel_id: &str) -> anyhow::Result<()> {
        let _ = channel_id;
        Ok(())
    }

    /// Record a background subtask's completion-notification obligation.
    /// `child_task_id` is the key; `payload_json` is an opaque,
    /// caller-defined JSON blob — this trait doesn't know or care what a
    /// "subtask callback" is (distri-cloud's channel-only `execute_sandbox`
    /// tool / `SubtaskWatcher` is the only caller today). Ephemeral
    /// coordination state, same class as `set_channel_task` — ok to lose on
    /// restart for the in-process impl; the Redis impl should TTL it rather
    /// than keep it forever. No-op by default.
    async fn set_subtask_callback(
        &self,
        child_task_id: &str,
        payload_json: &str,
    ) -> anyhow::Result<()> {
        let _ = (child_task_id, payload_json);
        Ok(())
    }

    /// Look up a previously-set subtask callback payload by id.
    async fn get_subtask_callback(&self, child_task_id: &str) -> anyhow::Result<Option<String>> {
        let _ = child_task_id;
        Ok(None)
    }

    /// Atomically mark a subtask callback as notified. Returns `true` the
    /// first time (the caller should act on it), `false` on every
    /// subsequent call for the same id (already handled) — the
    /// idempotency point that keeps a duplicate wake (e.g. a live watch
    /// racing startup reconciliation) from double-firing.
    async fn mark_subtask_notified(&self, child_task_id: &str) -> anyhow::Result<bool> {
        let _ = child_task_id;
        Ok(false)
    }

    /// Every callback still awaiting notification. Used for startup
    /// reconciliation after a process restart — re-subscribe to each one.
    async fn list_pending_subtask_callbacks(&self) -> anyhow::Result<Vec<String>> {
        Ok(vec![])
    }
}

// ── AgentRuntime ───────────────────────────────────────────────────

/// Unified runtime providing both event broadcasting and task coordination.
///
/// Always initialized — either InProcess (auto-created from TaskStore) or
/// Redis-backed (for cloud). The orchestrator holds a single `Arc<dyn AgentRuntime>`
/// instead of two separate optional fields.
///
/// Implementations:
/// - `InProcessRuntime`: composes InProcessBroadcaster + InProcessCoordinator
/// - `RedisRuntime`: wraps RedisBroadcaster (which already implements both traits)
pub trait AgentRuntime: Send + Sync + 'static {
    fn broadcaster(&self) -> &dyn AgentEventBroadcaster;
    fn coordinator(&self) -> &dyn AgentTaskCoordinator;
    /// Get an owned Arc to the broadcaster (for handing to RemoteAgent, etc.).
    fn broadcaster_arc(&self) -> Arc<dyn AgentEventBroadcaster>;
    /// Get an owned Arc to the coordinator. Used by the channel gateway to
    /// look up the active task for a `/stop` command without borrowing the
    /// whole runtime.
    fn coordinator_arc(&self) -> Arc<dyn AgentTaskCoordinator>;
}

/// The key of agent `name` in `workspace_id`'s name registry
/// (`<workspace>:<name>`; an empty workspace for a run without one).
pub fn workspace_name_key(workspace_id: Option<&str>, name: &str) -> String {
    format!("{}:{}", workspace_id.unwrap_or(""), name)
}
