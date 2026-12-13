//! Loop guard: stops a run that calls the same tool with the same arguments
//! over and over.
//!
//! "In a row" means consecutive tool calls in this run's history, across
//! steps. The 3rd identical call in a row is not run; its result is a plain
//! error telling the model to use the result it already has. A 4th identical
//! call in a row ends the run as failed with [`REPEATED_TOOL_CALL_REASON`].
//! Server tools that wait on a person (`waits_on_person` is set, as for
//! `ask_user` and `approval`) are exempt: asking again is their job.

use crate::agent::context_size_manager::{person_tool, PersonTool};
use crate::tools::Tool;
use serde_json::Value;
use std::sync::Arc;

/// The identical call in a row that is refused with an error result.
pub const REPEAT_REFUSE_AT: usize = 3;

/// The identical call in a row that ends the run.
pub const REPEAT_FAIL_AT: usize = 4;

/// Why the run failed when [`REPEAT_FAIL_AT`] is reached.
pub const REPEATED_TOOL_CALL_REASON: &str = "repeated tool call";

/// The error result that replaces a refused call's result.
pub fn repeated_call_error(tool_name: &str) -> String {
    format!("You already called {tool_name} with these arguments; use the result above")
}

/// Whether a call is exempt from the guard: its resolved tool is one of the
/// server's own person tools ([`PersonTool::Server`]: `waits_on_person` is
/// set). Never by name, and never by a client's claim: a client tool that
/// declares `waits_on_person` is guarded like any other, as is an MCP tool or
/// an undeclared client tool called `approval`.
pub fn is_exempt(tool: Option<&Arc<dyn Tool>>) -> bool {
    tool.is_some_and(|t| person_tool(t.as_ref()) == Some(PersonTool::Server))
}

/// What to do with one tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatVerdict {
    /// Run it.
    Run,
    /// Do not run it; answer with [`repeated_call_error`].
    Refuse,
    /// End the run as failed with [`REPEATED_TOOL_CALL_REASON`].
    Fail,
}

/// The last tool call of the run and how many times in a row it was made.
#[derive(Debug, Default, Clone)]
pub struct ToolRepeatGuard {
    last: Option<(String, Value)>,
    count: usize,
}

impl ToolRepeatGuard {
    /// Record the next tool call of the run and say what to do with it. The
    /// arguments compare as JSON values, so key order does not matter.
    pub fn observe(&mut self, tool_name: &str, input: &Value, exempt: bool) -> RepeatVerdict {
        let same = self
            .last
            .as_ref()
            .is_some_and(|(name, args)| name == tool_name && args == input);
        if same {
            self.count += 1;
        } else {
            self.last = Some((tool_name.to_string(), input.clone()));
            self.count = 1;
        }
        if exempt {
            RepeatVerdict::Run
        } else if self.count >= REPEAT_FAIL_AT {
            RepeatVerdict::Fail
        } else if self.count == REPEAT_REFUSE_AT {
            RepeatVerdict::Refuse
        } else {
            RepeatVerdict::Run
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(guard: &mut ToolRepeatGuard, name: &str, args: Value) -> RepeatVerdict {
        // An unresolved name is never exempt, whatever it is.
        guard.observe(name, &args, is_exempt(None))
    }

    #[test]
    fn third_identical_call_is_refused_and_fourth_fails() {
        let mut g = ToolRepeatGuard::default();
        let args = json!({"course": "math-7", "week": 3});
        assert_eq!(
            run(&mut g, "read_course_plan", args.clone()),
            RepeatVerdict::Run
        );
        assert_eq!(
            run(&mut g, "read_course_plan", args.clone()),
            RepeatVerdict::Run
        );
        assert_eq!(
            run(&mut g, "read_course_plan", args.clone()),
            RepeatVerdict::Refuse
        );
        assert_eq!(run(&mut g, "read_course_plan", args), RepeatVerdict::Fail);
        assert_eq!(
            repeated_call_error("read_course_plan"),
            "You already called read_course_plan with these arguments; use the result above"
        );
    }

    #[test]
    fn key_order_does_not_make_a_call_different() {
        let mut g = ToolRepeatGuard::default();
        let a: Value = serde_json::from_str(r#"{"a":1,"b":2}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"b":2,"a":1}"#).unwrap();
        run(&mut g, "t", a.clone());
        run(&mut g, "t", b);
        assert_eq!(run(&mut g, "t", a), RepeatVerdict::Refuse);
    }

    #[test]
    fn a_different_argument_or_tool_resets_the_count() {
        let mut g = ToolRepeatGuard::default();
        let a = json!({"week": 3});
        run(&mut g, "read_course_plan", a.clone());
        run(&mut g, "read_course_plan", a.clone());
        assert_eq!(
            run(&mut g, "read_course_plan", json!({"week": 4})),
            RepeatVerdict::Run
        );
        assert_eq!(
            run(&mut g, "read_course_plan", a.clone()),
            RepeatVerdict::Run
        );
        assert_eq!(
            run(&mut g, "read_course_plan", a.clone()),
            RepeatVerdict::Run
        );
        assert_eq!(run(&mut g, "other_tool", a.clone()), RepeatVerdict::Run);
        assert_eq!(
            run(&mut g, "read_course_plan", a.clone()),
            RepeatVerdict::Run
        );
    }

    #[test]
    fn an_exempt_call_is_never_refused_and_a_name_alone_is_not_exempt() {
        let args = json!({"question": "send it?"});
        let mut g = ToolRepeatGuard::default();
        for i in 0..6 {
            assert_eq!(
                g.observe("approval", &args, true),
                RepeatVerdict::Run,
                "exempt call {i}"
            );
        }
        // `approval` with no resolved person tool behind it is guarded.
        let mut g = ToolRepeatGuard::default();
        run(&mut g, "approval", args.clone());
        run(&mut g, "approval", args.clone());
        assert_eq!(run(&mut g, "approval", args), RepeatVerdict::Refuse);
    }
}
