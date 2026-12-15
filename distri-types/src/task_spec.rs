//! An agent file's `[task]` block: how the agent is started as a task.
//!
//! ```toml
//! [task]
//! kind = "create_lessons"
//! title = "Lessons: unit {{unit}}, {{class}}"
//! tags = ["unit:{{unit}}", "class:{{class}}"]
//! access = ["teacher"]
//! [task.steps]
//! zippy_push_lessons = "Saving the lessons as drafts"
//! ```

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    /// The kind a caller starts (`POST /v1/tasks {kind}`); unique per workspace.
    pub kind: String,
    /// The task's title, `{{input}}` replaced from the start's inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Labels added to every task of this kind, each a template like `title`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Groups of end users who may list and start this kind (a token's
    /// `groups`). Empty: workspace members only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub access: Vec<String>,
    /// The start form: a JSON Schema for the start's `inputs` (`[task.inputs]`), served by
    /// `GET /v1/task-kinds` and checked on start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub inputs: Option<Value>,
    /// A tool's name and the plain words the task's step line shows while it runs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, String>,
    /// Accepted and ignored: the running cap is the server's (distri-cloud: the workspace's
    /// `max_running_tasks_per_user`), not the agent file's. Kept so files that set it load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_running_per_user: Option<u32>,
}

impl TaskSpec {
    /// Whether a caller in `groups` may see and start this kind. Members
    /// (`is_member`) always may; an end user when one of its groups is listed.
    pub fn admits(&self, is_member: bool, groups: &[String]) -> bool {
        is_member || self.access.iter().any(|a| groups.contains(a))
    }

    /// The title for a start with `inputs`, if the block has one.
    pub fn render_title(&self, inputs: &Value) -> Option<String> {
        self.title.as_deref().map(|t| render_template(t, inputs))
    }

    /// The block's tags for a start with `inputs`; a tag whose value came out
    /// empty (`unit:` from a missing input) is dropped.
    pub fn render_tags(&self, inputs: &Value) -> Vec<String> {
        self.tags
            .iter()
            .map(|t| render_template(t, inputs))
            .filter(|t| !t.is_empty() && !t.ends_with(':'))
            .collect()
    }
}

/// `template` with each `{{name}}` (spaces allowed inside the braces)
/// replaced by `inputs[name]`: a string as is, another value as JSON, a
/// missing one by nothing. A dotted name reads nested objects.
pub fn render_template(template: &str, inputs: &Value) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = after[..end].trim();
        let mut value = Some(inputs);
        for part in name.split('.') {
            value = value.and_then(|v| v.get(part));
        }
        match value {
            Some(Value::String(s)) => out.push_str(s),
            Some(Value::Null) | None => {}
            Some(other) => out.push_str(&other.to_string()),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec() -> TaskSpec {
        toml::from_str(
            r#"
kind = "create_lessons"
title = "Lessons: unit {{unit}}, {{ class }}"
tags = ["unit:{{unit}}", "class:{{class}}", "term:{{term}}", "lessons"]
access = ["teacher"]
max_running_per_user = 3
[inputs]
type = "object"
required = ["unit"]
[inputs.properties.unit]
type = "integer"
[steps]
zippy_push_lessons = "Saving the lessons as drafts"
"#,
        )
        .unwrap()
    }

    #[test]
    fn parses_the_block() {
        let s = spec();
        assert_eq!(s.kind, "create_lessons");
        assert_eq!(s.access, vec!["teacher"]);
        assert_eq!(s.max_running_per_user, Some(3));
        assert_eq!(
            s.inputs.as_ref().and_then(|i| i.get("required")),
            Some(&serde_json::json!(["unit"]))
        );
        assert_eq!(
            s.steps.get("zippy_push_lessons").map(String::as_str),
            Some("Saving the lessons as drafts")
        );
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(toml::from_str::<TaskSpec>("kind = \"k\"\naccesss = [\"teacher\"]").is_err());
    }

    #[test]
    fn templates_fill_from_inputs() {
        let s = spec();
        let inputs = json!({"unit": 3, "class": "1A"});
        assert_eq!(
            s.render_title(&inputs).as_deref(),
            Some("Lessons: unit 3, 1A")
        );
        // term is missing: its tag is dropped.
        assert_eq!(
            s.render_tags(&inputs),
            vec!["unit:3", "class:1A", "lessons"]
        );
        assert_eq!(
            render_template("{{a.b}} {{x", &json!({"a": {"b": "c"}})),
            "c {{x"
        );
    }

    #[test]
    fn access_admits_members_and_listed_groups() {
        let s = spec();
        assert!(s.admits(true, &[]));
        assert!(s.admits(false, &["teacher".into()]));
        assert!(!s.admits(false, &["student".into()]));
        assert!(!TaskSpec::default().admits(false, &["teacher".into()]));
    }

    #[test]
    fn outputs_are_read_from_tool_results() {
        use crate::{Part, TaskOutput};
        let parts = vec![
            Part::Text(r#"{"ok":true,"outputs":[{"kind":"lesson","id":42,"title":"Fractions"},{"kind":"x"}]}"#.into()),
            Part::Data(json!({"outputs": [{"kind": "course", "id": "c1", "url": "https://z/c1"}]})),
            Part::Text("not json".into()),
        ];
        let found = TaskOutput::in_parts(&parts);
        assert_eq!(found.len(), 2, "an entry without an id is skipped");
        assert_eq!(found[0].id, "42");
        assert_eq!(found[1].url.as_deref(), Some("https://z/c1"));
        let merged = TaskOutput::merge(
            found.clone(),
            vec![TaskOutput {
                title: Some("New".into()),
                ..found[0].clone()
            }],
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].title.as_deref(), Some("New"));
    }

    #[test]
    fn outputs_keep_only_safe_urls_and_bounded_sizes() {
        use crate::{Part, TaskOutput};
        let long = "x".repeat(TaskOutput::MAX_FIELD + 1);
        let parts = vec![Part::Data(json!({"outputs": [
            {"kind": "a", "id": "1", "url": "javascript:alert(1)"},
            {"kind": "a", "id": "2", "url": "HTTPS://ok/2", "title": long},
            {"kind": "a", "id": long},
            {"kind": "a", "id": "3", "url": "data:text/html,x"},
        ]}))];
        let found = TaskOutput::in_parts(&parts);
        assert_eq!(found.len(), 3, "an id past the limit is skipped");
        assert_eq!(found[0].url, None, "a javascript: url is dropped");
        assert_eq!(found[1].url.as_deref(), Some("HTTPS://ok/2"));
        assert_eq!(
            found[1].title.as_ref().unwrap().chars().count(),
            TaskOutput::MAX_FIELD
        );
        assert_eq!(found[2].url, None);

        let many: Vec<TaskOutput> = (0..TaskOutput::MAX_OUTPUTS + 10)
            .map(|i| TaskOutput {
                kind: "k".into(),
                id: i.to_string(),
                title: None,
                url: None,
            })
            .collect();
        let merged = TaskOutput::merge(vec![], many);
        assert_eq!(merged.len(), TaskOutput::MAX_OUTPUTS);
        let replaced = TaskOutput::merge(
            merged,
            vec![TaskOutput {
                kind: "k".into(),
                id: "0".into(),
                title: Some("t".into()),
                url: None,
            }],
        );
        assert_eq!(
            replaced[0].title.as_deref(),
            Some("t"),
            "a known output is still replaced at the cap"
        );
    }
}
