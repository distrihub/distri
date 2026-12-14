//! `[tools] sandbox = false` (distri-cloud T6039): an agent that opts out gets nothing from a
//! sandbox run-tool provider (no Bash/Read/Write/Edit) and keeps its own tools, including the
//! `save_artifact` the sandbox tools would replace; other run-tool providers still apply. An
//! agent that says nothing, or `sandbox = true`, gets the sandbox tools as before.

use std::collections::HashSet;
use std::sync::Arc;

use distri_types::coding_tools::{BASH, EDIT, READ, WRITE};
use distri_types::configuration::AgentConfig;
use distri_types::{Part, Tool, ToolCall};

use crate::agent::{parse_agent_markdown_content, ExecutorContext};
use crate::tests::helpers::test_store_config;
use crate::tools::RunToolProvider;
use crate::AgentOrchestratorBuilder;

#[derive(Debug)]
struct Named(&'static str);

#[async_trait::async_trait]
impl Tool for Named {
    fn get_name(&self) -> String {
        self.0.to_string()
    }
    fn get_description(&self) -> String {
        format!("{} (test)", self.0)
    }
    fn get_parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        _: ToolCall,
        _: Arc<distri_types::tool::ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        Ok(vec![Part::Text("ok".into())])
    }
}

/// Like cloud's sandbox provider: the four coding tools, replacing `save_artifact`.
struct SandboxProvider;

#[async_trait::async_trait]
impl RunToolProvider for SandboxProvider {
    async fn tools_for_run(&self, _: &ExecutorContext) -> Vec<Arc<dyn Tool>> {
        [BASH, READ, WRITE, EDIT]
            .into_iter()
            .map(|n| Arc::new(Named(n)) as Arc<dyn Tool>)
            .collect()
    }
    fn replaces(&self) -> &[&'static str] {
        &["save_artifact"]
    }
    fn is_sandbox(&self) -> bool {
        true
    }
}

/// A run-tool provider that is not a sandbox.
struct OtherProvider;

#[async_trait::async_trait]
impl RunToolProvider for OtherProvider {
    async fn tools_for_run(&self, _: &ExecutorContext) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(Named("other_run_tool"))]
    }
    fn is_sandbox(&self) -> bool {
        false
    }
}

fn agent_md(name: &str, sandbox_line: &str) -> String {
    format!(
        "---\nname = \"{name}\"\ndescription = \"sandbox opt-out test\"\n\
         [model_settings]\nmodel = \"gpt-4.1-mini\"\n\
         [tools]\nbuiltin = [\"final\", \"save_artifact\"]\n{sandbox_line}\n---\nYou help.\n"
    )
}

/// The tool names a run of `md` gets.
async fn run_tools(md: &str) -> HashSet<String> {
    let orch = AgentOrchestratorBuilder::default()
        .with_store_config(test_store_config())
        .with_run_tool_provider(Arc::new(SandboxProvider))
        .with_run_tool_provider(Arc::new(OtherProvider))
        .build()
        .await
        .unwrap();
    let def = parse_agent_markdown_content(md).await.unwrap();
    let ctx = Arc::new(ExecutorContext::default());
    orch.create_agent_from_config(AgentConfig::StandardAgent(def), ctx.clone())
        .await
        .unwrap();
    ctx.get_tools().await.iter().map(|t| t.get_name()).collect()
}

#[tokio::test]
async fn an_agent_with_sandbox_false_gets_no_sandbox_tools_and_keeps_its_own() {
    let tools = run_tools(&agent_md("tutor", "sandbox = false")).await;
    for t in [BASH, READ, WRITE, EDIT] {
        assert!(!tools.contains(t), "{t} in {tools:?}");
    }
    assert!(tools.contains("final"), "{tools:?}");
    assert!(tools.contains("save_artifact"), "its own, not replaced: {tools:?}");
    assert!(tools.contains("other_run_tool"), "{tools:?}");
}

#[tokio::test]
async fn an_agent_that_says_nothing_or_true_gets_the_sandbox_tools() {
    for line in ["", "sandbox = true"] {
        let tools = run_tools(&agent_md("coder", line)).await;
        for t in [BASH, READ, WRITE, EDIT] {
            assert!(tools.contains(t), "{line:?}: {t} missing from {tools:?}");
        }
        assert!(!tools.contains("save_artifact"), "{line:?}: replaced: {tools:?}");
        assert!(tools.contains("other_run_tool"), "{tools:?}");
    }
}

#[tokio::test]
async fn resolve_run_tools_skips_only_sandbox_providers() {
    let orch = AgentOrchestratorBuilder::default()
        .with_store_config(test_store_config())
        .with_run_tool_provider(Arc::new(SandboxProvider))
        .with_run_tool_provider(Arc::new(OtherProvider))
        .build()
        .await
        .unwrap();
    let ctx = ExecutorContext::default();
    let (tools, replaced) = orch.resolve_run_tools(&ctx, false).await;
    let names: Vec<String> = tools.iter().map(|t| t.get_name()).collect();
    assert_eq!(names, vec!["other_run_tool".to_string()]);
    assert!(replaced.is_empty());
    let (tools, replaced) = orch.resolve_run_tools(&ctx, true).await;
    assert_eq!(tools.len(), 5);
    assert_eq!(replaced, vec!["save_artifact"]);
}
