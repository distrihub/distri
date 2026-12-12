//! Questions the server asks a person: `ask_user` and `approval`.
//!
//! Under durable runs a call to either becomes a pending call (kind
//! `question` or `approval`) and the step parks until someone answers it
//! (`POST /pending-calls/{id}/answer`, the A2A answer path, or
//! `complete-tool`). The answer is the tool's result:
//! `{text}` or `{choice}` for `ask_user`, `{approved, text?}` for `approval`.
//!
//! Without durable runs nothing could keep the run waiting across restarts,
//! so the tools are refused with an error the model sees as the tool result.

use std::sync::Arc;

use distri_types::{Part, PendingCallKind, Tool, ToolCall, ToolContext};
use serde_json::{json, Value};

pub const ASK_USER_TOOL: &str = "ask_user";
pub const APPROVAL_TOOL: &str = "approval";

fn refused(name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "`{name}` is refused: the server can only ask a person when runs are durable \
         (DISTRI_DURABLE_RUNS), so the task can wait for the answer. Carry on without \
         asking, or say in your final answer what you need."
    )
}

/// Check a call's input before it is recorded: an empty question is an error
/// the model can fix, not something to park on.
pub fn validate_input(name: &str, input: &Value) -> Result<(), String> {
    let non_empty = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    match name {
        ASK_USER_TOOL => {
            if !non_empty("question") {
                return Err("ask_user needs a non-empty `question`".into());
            }
            if let Some(c) = input.get("choices") {
                if !c.is_null()
                    && !c
                        .as_array()
                        .is_some_and(|a| a.iter().all(|v| v.as_str().is_some()))
                {
                    return Err("ask_user `choices` must be a list of strings".into());
                }
            }
            let allow_text = input
                .get("allow_text")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let has_choices = input
                .get("choices")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if !allow_text && !has_choices {
                return Err("ask_user with allow_text=false needs `choices`".into());
            }
            Ok(())
        }
        APPROVAL_TOOL => {
            if !non_empty("summary") {
                return Err("approval needs a non-empty `summary`".into());
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The input as stored on the pending call: `allow_text` made explicit.
pub fn normalized_input(name: &str, input: &Value) -> Value {
    let mut v = input.clone();
    if name == ASK_USER_TOOL {
        if let Some(o) = v.as_object_mut() {
            if !o.get("allow_text").is_some_and(Value::is_boolean) {
                o.insert("allow_text".into(), Value::Bool(true));
            }
        }
    }
    v
}

#[derive(Debug, Clone, Copy)]
pub struct AskUserTool;

#[async_trait::async_trait]
impl Tool for AskUserTool {
    fn get_name(&self) -> String {
        ASK_USER_TOOL.to_string()
    }

    fn get_description(&self) -> String {
        "Ask the person a question and wait for the answer. The task waits (it may be \
         hours); the answer comes back as {\"text\": …} or {\"choice\": …}. Offer `choices` \
         when the answer is one of a few options."
            .to_string()
    }

    fn get_parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": { "type": "string", "description": "The question, in plain words" },
                "choices": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Answers to pick from (optional)"
                },
                "allow_text": {
                    "type": "boolean",
                    "description": "Whether a free-text answer is allowed (default true)",
                    "default": true
                }
            },
            "required": ["question"]
        })
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn waits_on_person(&self) -> Option<PendingCallKind> {
        Some(PendingCallKind::Question)
    }

    async fn execute(
        &self,
        _tool_call: ToolCall,
        _context: Arc<ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        // Reached only when the run is not durable: a durable run parks first.
        Err(refused(ASK_USER_TOOL))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ApprovalTool;

#[async_trait::async_trait]
impl Tool for ApprovalTool {
    fn get_name(&self) -> String {
        APPROVAL_TOOL.to_string()
    }

    fn get_description(&self) -> String {
        "Ask the person to approve something before you do it, and wait. The answer comes \
         back as {\"approved\": true|false, \"text\"?: …}. Do not go ahead unless approved."
            .to_string()
    }

    fn get_parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "summary": { "type": "string", "description": "What is to be approved, in one line" },
                "details": { "type": "string", "description": "More detail (optional)" }
            },
            "required": ["summary"]
        })
    }

    fn waits_on_person(&self) -> Option<PendingCallKind> {
        Some(PendingCallKind::Approval)
    }

    async fn execute(
        &self,
        _tool_call: ToolCall,
        _context: Arc<ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        Err(refused(APPROVAL_TOOL))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_inputs() {
        assert!(validate_input(ASK_USER_TOOL, &json!({"question": "Which game?"})).is_ok());
        assert!(validate_input(ASK_USER_TOOL, &json!({"question": "  "})).is_err());
        assert!(validate_input(ASK_USER_TOOL, &json!({"question": "q", "choices": [1]})).is_err());
        assert!(
            validate_input(ASK_USER_TOOL, &json!({"question": "q", "allow_text": false})).is_err()
        );
        assert!(validate_input(
            ASK_USER_TOOL,
            &json!({"question": "q", "allow_text": false, "choices": ["a"]})
        )
        .is_ok());
        assert!(validate_input(APPROVAL_TOOL, &json!({"summary": "Publish"})).is_ok());
        assert!(validate_input(APPROVAL_TOOL, &json!({})).is_err());
    }

    #[test]
    fn allow_text_defaults_to_true() {
        let v = normalized_input(ASK_USER_TOOL, &json!({"question": "q"}));
        assert_eq!(v["allow_text"], json!(true));
        let v = normalized_input(ASK_USER_TOOL, &json!({"question": "q", "allow_text": false}));
        assert_eq!(v["allow_text"], json!(false));
    }
}
