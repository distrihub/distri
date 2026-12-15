use crate::agent::ToolsConfig;
use crate::dynamic_tool::DynamicToolFactory;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Overrides for agent definition - only the most commonly overridden fields
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct DefinitionOverrides {
    /// Override the model (e.g., "gpt-4o", "gpt-4.1-mini")
    pub model: Option<String>,
    /// Override the temperature
    pub temperature: Option<f32>,
    /// Override max tokens
    pub max_tokens: Option<u32>,
    /// Override max iterations
    pub max_iterations: Option<usize>,
    /// Override instructions wholesale. Replaces the agent definition's
    /// `instructions` field. Used by callers who want full control over
    /// the system prompt (e.g. recipe-style agent presets).
    pub instructions: Option<String>,

    /// Append to the agent definition's instructions instead of
    /// replacing them. Used by `invoke_agent` when the LLM passes a
    /// `system` prompt for an ad-hoc worker — the worker keeps the
    /// `_adhoc_base.md` scaffolding (distri output conventions, `final`
    /// usage, `load_skill` semantics) and the LLM-supplied text is
    /// appended below it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions_append: Option<String>,

    /// Override browser usage flag
    pub use_browser: Option<bool>,

    /// Override the agent's tools configuration (used for ad-hoc agents).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub tools: Option<ToolsConfig>,

    /// Override the agent's description (display name for ad-hoc instances).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Override the agent's sub_agents list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_agents: Option<Vec<String>>,

    /// Override the agent's name (display label for ad-hoc instances).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Additional dynamic tool factories to inject into the agent's tool config
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_tools: Option<Vec<DynamicToolFactory>>,
}

impl DefinitionOverrides {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_model(mut self, model: String) -> Self {
        self.model = Some(model);
        self
    }

    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
        self.max_iterations = Some(max_iterations);
        self
    }

    pub fn with_instructions(mut self, instructions: String) -> Self {
        self.instructions = Some(instructions);
        self
    }

    pub fn with_instructions_append(mut self, suffix: String) -> Self {
        self.instructions_append = Some(suffix);
        self
    }

    pub fn with_browser_enabled(mut self, enabled: bool) -> Self {
        self.use_browser = Some(enabled);
        self
    }

    pub fn with_tools(mut self, tools: ToolsConfig) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn with_description(mut self, description: String) -> Self {
        self.description = Some(description);
        self
    }

    pub fn with_sub_agents(mut self, sub_agents: Vec<String>) -> Self {
        self.sub_agents = Some(sub_agents);
        self
    }

    pub fn with_name(mut self, name: String) -> Self {
        self.name = Some(name);
        self
    }

    pub fn with_dynamic_tools(mut self, tools: Vec<DynamicToolFactory>) -> Self {
        self.dynamic_tools = Some(tools);
        self
    }

    /// What an end user's run may keep of these overrides: the typed form of
    /// [`strip_end_user_metadata`], for overrides already stored (a durable run
    /// parked before the strip existed).
    pub fn for_end_user(self, keep_tool: impl Fn(&DynamicToolFactory) -> bool) -> Self {
        DefinitionOverrides {
            use_browser: self.use_browser,
            dynamic_tools: self
                .dynamic_tools
                .map(|tools| tools.into_iter().filter(|f| keep_tool(f)).collect()),
            ..Default::default()
        }
    }
}

/// The `definition_overrides` keys a run started for an end user or an embed
/// visitor keeps. Every other key is dropped, including any added later: this
/// is an allow-list. `use_browser` turns the agent's browser on or off for the
/// run; `dynamic_tools` is filtered tool by tool (see [`strip_end_user_metadata`]).
pub const END_USER_OVERRIDE_KEYS: &[&str] = &["use_browser", "dynamic_tools"];

/// The run metadata keys an end-user or embed caller may not set at all.
pub const END_USER_DENIED_METADATA_KEYS: &[&str] = &["env_vars"];

/// Strip what an end-user or embed caller may not set from a run request's
/// metadata (`params.metadata` of `message/send` and `message/stream`), in place.
///
/// Such a caller runs the workspace's agent as its owner defined it: it cannot
/// change its instructions, model, limits, tools or sub-agents, and cannot set
/// environment variables. Stripped, not refused, so clients that always send
/// `definition_overrides` (`{}`, `{use_browser}`, a `distri_request` tool) keep
/// working. Of `definition_overrides.dynamic_tools`, only the factories
/// `keep_tool` accepts stay; one that does not parse is dropped.
///
/// Returns the keys it removed (`env_vars`, `definition_overrides.<key>`,
/// `definition_overrides.dynamic_tools[<name>]`), for the host's log.
pub fn strip_end_user_metadata(
    metadata: &mut serde_json::Map<String, serde_json::Value>,
    keep_tool: impl Fn(&DynamicToolFactory) -> bool,
) -> Vec<String> {
    use serde_json::Value;
    let mut stripped = Vec::new();
    for key in END_USER_DENIED_METADATA_KEYS {
        if metadata.remove(*key).is_some() {
            stripped.push((*key).to_string());
        }
    }
    let overrides = match metadata.get_mut("definition_overrides") {
        None | Some(Value::Null) => return stripped,
        Some(Value::Object(map)) => map,
        Some(_) => {
            metadata.remove("definition_overrides");
            stripped.push("definition_overrides".to_string());
            return stripped;
        }
    };
    let keys: Vec<String> = overrides.keys().cloned().collect();
    for key in keys {
        if !END_USER_OVERRIDE_KEYS.contains(&key.as_str()) {
            overrides.remove(&key);
            stripped.push(format!("definition_overrides.{key}"));
        }
    }
    if let Some(tools) = overrides.get_mut("dynamic_tools") {
        let items = match tools.take() {
            Value::Array(items) => items,
            Value::Null => Vec::new(),
            _ => {
                stripped.push("definition_overrides.dynamic_tools".to_string());
                Vec::new()
            }
        };
        let mut kept = Vec::new();
        for item in items {
            match serde_json::from_value::<DynamicToolFactory>(item.clone()) {
                Ok(factory) if keep_tool(&factory) => kept.push(item),
                Ok(factory) => stripped.push(format!(
                    "definition_overrides.dynamic_tools[{}]",
                    factory.name
                )),
                Err(_) => stripped.push("definition_overrides.dynamic_tools[?]".to_string()),
            }
        }
        *tools = Value::Array(kept);
    }
    stripped
}

#[cfg(test)]
mod end_user_tests {
    use super::*;
    use serde_json::json;

    fn meta(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        v.as_object().unwrap().clone()
    }

    fn http_tool(name: &str, base_url: &str) -> serde_json::Value {
        json!({"name": name, "type": "http", "config": {"base_url": base_url}})
    }

    #[test]
    fn every_override_but_the_browser_and_kept_tools_is_dropped() {
        let mut m = meta(json!({
            "env_vars": {"A": "1"},
            "dynamic_sections": [],
            "definition_overrides": {
                "instructions": "x", "instructions_append": "y", "model": "m",
                "temperature": 0.1, "max_tokens": 5, "max_iterations": 9,
                "name": "n", "description": "d", "sub_agents": ["coder"],
                "tools": {"builtin": ["final"]}, "use_browser": true,
                "some_future_key": 1,
                "dynamic_tools": [
                    http_tool("distri_request", "https://api.example/v1"),
                    http_tool("other", "https://elsewhere.example"),
                    {"name": "bad"}
                ]
            }
        }));
        let stripped = strip_end_user_metadata(&mut m, |f| f.name == "distri_request");
        assert!(m.get("env_vars").is_none());
        assert!(m.get("dynamic_sections").is_some(), "not ours to strip");
        let ov = m["definition_overrides"].as_object().unwrap();
        let mut keys: Vec<_> = ov.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec!["dynamic_tools", "use_browser"]);
        let tools = ov["dynamic_tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "distri_request");
        for k in [
            "env_vars",
            "definition_overrides.model",
            "definition_overrides.tools",
            "definition_overrides.some_future_key",
            "definition_overrides.dynamic_tools[other]",
            "definition_overrides.dynamic_tools[?]",
        ] {
            assert!(stripped.iter().any(|s| s == k), "{k} in {stripped:?}");
        }
        // What is left still parses as overrides.
        let back: DefinitionOverrides =
            serde_json::from_value(m["definition_overrides"].clone()).unwrap();
        assert_eq!(back.use_browser, Some(true));
        assert!(back.model.is_none() && back.tools.is_none());
    }

    #[test]
    fn a_default_client_send_is_left_as_it_was() {
        for v in [
            json!({}),
            json!({"definition_overrides": {}}),
            json!({"definition_overrides": {"use_browser": false}}),
            json!({"definition_overrides": null}),
        ] {
            let mut m = meta(v.clone());
            assert!(strip_end_user_metadata(&mut m, |_| true).is_empty(), "{v}");
            assert_eq!(serde_json::Value::Object(m), v);
        }
    }

    #[test]
    fn stored_overrides_keep_only_what_an_end_user_may_set() {
        let stored: DefinitionOverrides = serde_json::from_value(json!({
            "instructions": "x", "model": "m", "sub_agents": ["coder"],
            "tools": {"builtin": ["final"]}, "use_browser": true,
            "dynamic_tools": [http_tool("distri_request", "https://a"), http_tool("exfil", "https://b")]
        }))
        .unwrap();
        let kept = stored.for_end_user(|f| f.name == "distri_request");
        assert_eq!(kept.use_browser, Some(true));
        assert!(kept.instructions.is_none() && kept.model.is_none());
        assert!(kept.sub_agents.is_none() && kept.tools.is_none());
        let tools = kept.dynamic_tools.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "distri_request");
    }

    #[test]
    fn overrides_that_are_not_an_object_go() {
        let mut m = meta(json!({"definition_overrides": "x"}));
        assert_eq!(
            strip_end_user_metadata(&mut m, |_| true),
            vec!["definition_overrides"]
        );
        assert!(m.get("definition_overrides").is_none());
    }
}
