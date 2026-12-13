use crate::core::{FileType, Part, PartMetadata, ToolResponse};
use crate::execution::{ExecutionResult, ExecutionStatus};
use serde_json::json;

fn make_result(parts: Vec<Part>) -> ExecutionResult {
    ExecutionResult {
        step_id: "s1".into(),
        parts,
        status: ExecutionStatus::Success,
        reason: None,
        timestamp: 1000,
    }
}

#[test]
fn compact_for_history_truncates_long_text() {
    let long_text = "x".repeat(5000);
    let result = make_result(vec![Part::Text(long_text)]);
    let compacted = result.compact_for_history();
    match &compacted.parts[0] {
        Part::Text(t) => {
            assert!(t.len() < 5000);
            assert!(t.contains("[truncated"));
        }
        _ => panic!("expected text part"),
    }
}

#[test]
fn compact_for_history_compacts_large_json() {
    let large_json = json!({ "data": "y".repeat(10000) });
    let result = make_result(vec![Part::Data(large_json)]);
    let compacted = result.compact_for_history();
    match &compacted.parts[0] {
        Part::Data(v) => {
            assert!(v.get("truncated").is_some());
            assert!(v.get("summary").is_some());
        }
        _ => panic!("expected data part"),
    }
}

#[test]
fn compact_for_history_strips_images() {
    let result = make_result(vec![Part::Image(FileType::Bytes {
        bytes: "abc".into(),
        mime_type: "image/png".into(),
        name: None,
    })]);
    let compacted = result.compact_for_history();
    match &compacted.parts[0] {
        Part::Text(t) => assert!(t.contains("Image omitted")),
        _ => panic!("expected text part replacing image"),
    }
}

#[test]
fn compact_for_history_keeps_save_false_parts() {
    // The agent's working history (scratchpad) must KEEP `save: false` tool
    // parts: it's re-read in the SAME turn so the agent can act on a
    // human-in-the-loop checkpoint's answer (`{ approved: true, … }`). Stripping
    // it here blinds the agent to the answer the instant it's produced. The
    // `save: false` flag is a persistence/transcript concern, filtered in
    // `add_message_to_task` / `complete_external_tool_call`, not here.
    let mut metadata = std::collections::HashMap::new();
    metadata.insert(
        0,
        PartMetadata {
            save: false,
            ..Default::default()
        },
    );
    metadata.insert(
        1,
        PartMetadata {
            save: true,
            ..Default::default()
        },
    );
    let tool_result = ToolResponse {
        tool_call_id: "tc1".into(),
        tool_name: "test".into(),
        parts: vec![
            Part::Text("ephemeral".into()),
            Part::Text("persistent".into()),
        ],
        parts_metadata: Some(metadata),
    };
    let result = make_result(vec![Part::ToolResult(tool_result)]);
    let compacted = result.compact_for_history();
    match &compacted.parts[0] {
        Part::ToolResult(tr) => {
            // BOTH parts kept — save:false is not stripped from the agent context.
            assert_eq!(tr.parts.len(), 2);
            match (&tr.parts[0], &tr.parts[1]) {
                (Part::Text(a), Part::Text(b)) => {
                    assert_eq!(a, "ephemeral");
                    assert_eq!(b, "persistent");
                }
                _ => panic!("expected two text parts"),
            }
            // parts_metadata dropped from the compacted copy (not needed in the
            // agent's working history; persistence filters the original message).
            assert!(tr.parts_metadata.is_none());
        }
        _ => panic!("expected tool result"),
    }
}

#[test]
fn empty_result_gets_no_output_guard() {
    let result = make_result(vec![]);
    let guarded = result.with_empty_guard();
    assert_eq!(guarded.parts.len(), 1);
    match &guarded.parts[0] {
        Part::Text(t) => assert_eq!(t, "[No output]"),
        _ => panic!("expected guard"),
    }
}

#[test]
fn compact_for_storage_applies_both() {
    let result = make_result(vec![]);
    let stored = result.compact_for_storage();
    assert_eq!(stored.parts.len(), 1);
    match &stored.parts[0] {
        Part::Text(t) => assert_eq!(t, "[No output]"),
        _ => panic!("expected guard"),
    }
}

#[test]
fn tool_result_token_estimation() {
    let result = make_result(vec![Part::Text("short result".into())]);
    let compacted = result.compact_for_storage();
    let text_len: usize = compacted
        .parts
        .iter()
        .map(|p| match p {
            Part::Text(t) => t.len(),
            _ => 0,
        })
        .sum();
    let tokens = (text_len + 3) / 4;
    assert!(tokens < ExecutionResult::MAX_TOOL_RESULT_TOKENS);
}

// ── Tests for storage vs display compaction split ────────────────────────────
//
// These pin the §3 invariant in `docs/execution/scratchpad.md`:
// `compact_for_storage` keeps inline files (the next planning turn might
// read them); `compact_for_history` strips them (used for non-latest entries
// during prompt construction).

#[test]
fn compact_for_storage_keeps_inline_image() {
    // Pre-fix bug: storage stripped images too, so the next planning turn
    // (e.g. an importer worker that just `db_get`-ed an image) saw only
    // a placeholder string and couldn't OCR.
    let result = make_result(vec![Part::Image(FileType::Bytes {
        bytes: "abc123".into(),
        mime_type: "image/png".into(),
        name: Some("page.png".into()),
    })]);
    let stored = result.compact_for_storage();
    match &stored.parts[0] {
        Part::Image(FileType::Bytes {
            bytes, mime_type, ..
        }) => {
            assert_eq!(bytes, "abc123");
            assert_eq!(mime_type, "image/png");
        }
        other => panic!(
            "expected Part::Image kept verbatim at storage; got {:?}",
            other
        ),
    }
}

#[test]
fn compact_for_storage_keeps_inline_file() {
    let result = make_result(vec![Part::File(FileType::Bytes {
        bytes: "PDFBYTES".into(),
        mime_type: "application/pdf".into(),
        name: Some("doc.pdf".into()),
    })]);
    let stored = result.compact_for_storage();
    match &stored.parts[0] {
        Part::File(FileType::Bytes { bytes, .. }) => assert_eq!(bytes, "PDFBYTES"),
        other => panic!(
            "expected Part::File kept verbatim at storage; got {:?}",
            other
        ),
    }
}

#[test]
fn compact_for_storage_still_truncates_long_text() {
    let long = "z".repeat(5000);
    let stored = make_result(vec![Part::Text(long)]).compact_for_storage();
    match &stored.parts[0] {
        Part::Text(t) => {
            assert!(
                t.len() < 5000,
                "long text should still be truncated at storage"
            );
            assert!(t.contains("[truncated"));
        }
        _ => panic!("expected text"),
    }
}

#[test]
fn compact_for_storage_still_truncates_oversized_json() {
    let big = json!({ "data": "y".repeat(10000) });
    let stored = make_result(vec![Part::Data(big)]).compact_for_storage();
    match &stored.parts[0] {
        Part::Data(v) => {
            assert!(
                v.get("truncated").is_some(),
                "JSON should still be truncated at storage"
            );
            assert!(v.get("summary").is_some());
        }
        _ => panic!("expected data part"),
    }
}

#[test]
fn tool_result_inner_image_kept_at_storage() {
    // The Image lives INSIDE a Part::ToolResult. Storage compaction must
    // recurse into the tool_result and keep the inner image too — that's
    // the shape `db_get` returns when a record contains an image data URL.
    let inner_image = Part::Image(FileType::Bytes {
        bytes: "INNER".into(),
        mime_type: "image/jpeg".into(),
        name: None,
    });
    let tool_result = ToolResponse {
        tool_call_id: "tc1".into(),
        tool_name: "db_get".into(),
        parts: vec![Part::Data(json!({"id": "x"})), inner_image],
        parts_metadata: None,
    };
    let stored = make_result(vec![Part::ToolResult(tool_result)]).compact_for_storage();
    match &stored.parts[0] {
        Part::ToolResult(tr) => {
            assert_eq!(tr.parts.len(), 2);
            match &tr.parts[1] {
                Part::Image(FileType::Bytes { bytes, .. }) => assert_eq!(bytes, "INNER"),
                other => panic!(
                    "inner image should survive storage compaction; got {:?}",
                    other
                ),
            }
        }
        _ => panic!("expected tool result"),
    }
}

#[test]
fn tool_result_inner_image_stripped_at_history() {
    // Same setup; `compact_for_history` (display path for non-latest) does
    // strip the inner image, replacing it with a placeholder.
    let inner_image = Part::Image(FileType::Bytes {
        bytes: "INNER".into(),
        mime_type: "image/jpeg".into(),
        name: None,
    });
    let tool_result = ToolResponse {
        tool_call_id: "tc1".into(),
        tool_name: "db_get".into(),
        parts: vec![Part::Data(json!({"id": "x"})), inner_image],
        parts_metadata: None,
    };
    let displayed = make_result(vec![Part::ToolResult(tool_result)]).compact_for_history();
    match &displayed.parts[0] {
        Part::ToolResult(tr) => match &tr.parts[1] {
            Part::Text(t) => assert!(t.contains("Image omitted")),
            other => panic!(
                "inner image should be stripped to placeholder at history; got {:?}",
                other
            ),
        },
        _ => panic!("expected tool result"),
    }
}

// ── T5638 (a): storage keeps a tool result whole up to the run's budget ──

fn tool_result(name: &str, data: serde_json::Value) -> Part {
    Part::ToolResult(ToolResponse {
        tool_call_id: "c1".into(),
        tool_name: name.into(),
        parts: vec![Part::Data(data)],
        parts_metadata: None,
    })
}

fn stored_data(result: &ExecutionResult) -> &serde_json::Value {
    match &result.parts[0] {
        Part::ToolResult(r) => match &r.parts[0] {
            Part::Data(d) => d,
            other => panic!("expected data, got {other:?}"),
        },
        other => panic!("expected a tool result, got {other:?}"),
    }
}

/// A course plan of about 4.3k JSON chars, like staging's read_course_plan.
fn course_plan() -> serde_json::Value {
    let lessons: Vec<_> = (0..8)
        .map(|i| json!({"id": i, "title": format!("Lesson {i}: fractions and decimals"), "status": "queued", "notes": "x".repeat(480)}))
        .collect();
    json!({"ok": true, "units": 4, "queued_lessons": lessons})
}

#[test]
fn a_plan_under_the_budget_is_stored_whole() {
    let plan = course_plan();
    let chars = serde_json::to_string(&plan).unwrap().len();
    assert!(
        chars > 4_000,
        "the plan is past the old 4,000-char cut ({chars})"
    );
    let result = make_result(vec![tool_result("read_course_plan", plan.clone())]);

    // The old storage cut it to a 500-char preview.
    let old = result.compact_for_storage();
    assert_eq!(stored_data(&old)["truncated"], json!(true));

    // 5,000 tokens: a quarter of the 20k fallback window.
    let stored = result
        .compact_for_storage_within(crate::execution::CompactLimits::from_tokens(5_000), &|_| {
            None
        });
    assert_eq!(stored_data(&stored), &plan, "stored whole");
}

#[test]
fn a_result_over_the_budget_keeps_a_budget_sized_preview() {
    let plan = course_plan();
    let result = make_result(vec![tool_result("read_course_plan", plan)]);
    let stored = result
        .compact_for_storage_within(crate::execution::CompactLimits::from_tokens(500), &|_| None);
    let data = stored_data(&stored);
    assert_eq!(data["truncated"], json!(true));
    let preview = data["preview"].as_str().unwrap();
    assert!(
        preview.len() >= 2_000,
        "the preview is the budget, not 500 chars"
    );
}

#[test]
fn person_tool_results_are_kept_past_the_budget_but_capped() {
    use crate::execution::CompactLimits;
    let answer = json!({"approved": true, "note": "y".repeat(10_000)});
    let result = make_result(vec![
        Part::ToolCall(crate::core::ToolCall {
            tool_call_id: "c1".into(),
            tool_name: "ask_user".into(),
            input: json!({"question": "q".repeat(10_000)}),
        }),
        tool_result("ask_user", answer.clone()),
        tool_result("ask_user", json!({"note": "z".repeat(40_000)})),
    ]);
    // A server person tool: the larger of the budget and PRESERVED_MIN_CHARS.
    let keep_for = |budget: CompactLimits| {
        move |name: &str| {
            (name == "ask_user").then(|| budget.at_least(CompactLimits::PRESERVED_MIN_CHARS))
        }
    };
    // A 100-token budget (400 chars) would cut them; a person tool keeps
    // up to PRESERVED_MIN_CHARS.
    let small = CompactLimits::from_tokens(100);
    let stored = result.compact_for_storage_within(small, &keep_for(small));
    match &stored.parts[0] {
        Part::ToolCall(c) => assert_eq!(c.input["question"].as_str().unwrap().len(), 10_000),
        other => panic!("{other:?}"),
    }
    assert_eq!(stored_part_data(&stored, 1), &answer, "kept whole");
    // Never uncapped: 40k chars is cut to a 16k preview.
    let capped = stored_part_data(&stored, 2);
    assert_eq!(capped["truncated"], json!(true));
    let preview = capped["preview"].as_str().unwrap();
    assert!(
        preview.len() <= CompactLimits::PRESERVED_MIN_CHARS + 100,
        "{}",
        preview.len()
    );

    // A larger budget raises the cap with it.
    let large = CompactLimits::from_tokens(20_000);
    let roomy = result.compact_for_storage_within(large, &keep_for(large));
    assert_eq!(
        stored_part_data(&roomy, 2)["note"].as_str().unwrap().len(),
        40_000
    );
}

/// T5678: a client tool that declares it waits on a person is capped at
/// CLIENT_PERSON_MAX_CHARS whatever the budget, so a page it returns cannot
/// pin more; its small answer is kept whole.
#[test]
fn a_declared_client_person_tool_is_capped_at_16k_whatever_the_budget() {
    use crate::execution::CompactLimits;
    let answer = json!({"approved": true, "plan": "p".repeat(6_000)});
    let page = json!({"page": "x".repeat(60_000)});
    let result = make_result(vec![
        tool_result("confirm_plan", answer.clone()),
        tool_result("confirm_plan", page),
    ]);
    let keep = |name: &str| {
        (name == "confirm_plan")
            .then_some(CompactLimits::total(CompactLimits::CLIENT_PERSON_MAX_CHARS))
    };
    // A 50k-token budget (200k chars) would keep the page whole for an
    // ordinary tool; the declared tool's cap stays 16k.
    let stored = result.compact_for_storage_within(CompactLimits::from_tokens(50_000), &keep);
    assert_eq!(
        stored_part_data(&stored, 0),
        &answer,
        "the answer is kept whole"
    );
    let capped = stored_part_data(&stored, 1);
    assert_eq!(capped["truncated"], json!(true));
    let preview = capped["preview"].as_str().unwrap();
    assert!(
        preview.chars().count() <= CompactLimits::CLIENT_PERSON_MAX_CHARS + 100,
        "{}",
        preview.len()
    );
}

/// The 16k cap is one budget for the whole result: 500 text parts of 16k
/// each cannot add up to 8M chars, and an inline image is replaced by a note
/// (a URL reference is kept). The call input shares the cap too.
#[test]
fn the_client_person_cap_covers_the_whole_result() {
    use crate::core::{FileType, ToolResponse};
    use crate::execution::{CompactLimits, INLINE_FILE_OMITTED};
    let cap = CompactLimits::CLIENT_PERSON_MAX_CHARS;
    let mut parts: Vec<Part> = (0..500).map(|_| Part::Text("t".repeat(16_000))).collect();
    parts.insert(
        1,
        Part::Image(FileType::Bytes {
            bytes: "A".repeat(3_000_000),
            mime_type: "image/png".into(),
            name: None,
        }),
    );
    let result = make_result(vec![
        Part::ToolCall(crate::core::ToolCall {
            tool_call_id: "c".into(),
            tool_name: "confirm_plan".into(),
            input: json!({"plan": "q".repeat(100_000)}),
        }),
        Part::ToolResult(ToolResponse {
            tool_call_id: "c".into(),
            tool_name: "confirm_plan".into(),
            parts,
            parts_metadata: None,
        }),
    ]);
    let keep = |name: &str| (name == "confirm_plan").then_some(CompactLimits::total(cap));
    let stored = result.compact_for_storage_within(CompactLimits::from_tokens(50_000), &keep);
    match &stored.parts[0] {
        Part::ToolCall(c) => {
            assert!(serde_json::to_string(&c.input).unwrap().len() <= cap)
        }
        other => panic!("{other:?}"),
    }
    let Part::ToolResult(r) = &stored.parts[1] else {
        panic!()
    };
    let total = serde_json::to_string(&r.parts).unwrap().len();
    assert!(total <= cap + 500, "{total}");
    assert!(
        !r.parts.iter().any(|p| matches!(p, Part::Image(_))),
        "no inline image is kept"
    );
    assert!(
        matches!(&r.parts[0], Part::Text(t) if t.len() == 16_000),
        "the first part fits"
    );
    assert!(
        r.parts
            .iter()
            .any(|p| matches!(p, Part::Text(t) if t.contains("omitted")))
    );

    // Small parts that fit are kept whole, with a URL image, an inline image noted.
    let small = vec![
        Part::Data(json!({"approved": true})),
        Part::Image(FileType::Url {
            url: "https://example.test/a.png".into(),
            mime_type: "image/png".into(),
            name: None,
        }),
        Part::Image(FileType::Bytes {
            bytes: "B".repeat(10),
            mime_type: "image/png".into(),
            name: None,
        }),
    ];
    let capped = crate::execution::cap_parts_total(&small, cap);
    assert_eq!(capped[0], small[0]);
    assert_eq!(capped[1], small[1]);
    assert_eq!(capped[2], Part::Text(INLINE_FILE_OMITTED.to_string()));
}

/// The definition field a client sends: `"waits_on_person": "approval"` or
/// `"question"`; absent means none, and any other value is refused.
#[test]
fn client_tool_definition_parses_waits_on_person() {
    use crate::{ClientPersonWait, ExternalTool};
    let tool: ExternalTool = serde_json::from_value(json!({
        "name": "confirm_plan",
        "description": "the user confirms the plan",
        "parameters": {"type": "object"},
        "waits_on_person": "approval"
    }))
    .unwrap();
    assert_eq!(tool.waits_on_person, Some(ClientPersonWait::Approval));
    let tool: ExternalTool = serde_json::from_value(json!({
        "name": "pick", "description": "", "waits_on_person": "question"
    }))
    .unwrap();
    assert_eq!(tool.waits_on_person, Some(ClientPersonWait::Question));
    let tool: ExternalTool =
        serde_json::from_value(json!({ "name": "pick", "description": "" })).unwrap();
    assert_eq!(tool.waits_on_person, None);
    assert!(
        serde_json::to_value(&tool)
            .unwrap()
            .get("waits_on_person")
            .is_none()
    );
    assert!(
        serde_json::from_value::<ExternalTool>(json!({
            "name": "pick", "description": "", "waits_on_person": "anything"
        }))
        .is_err()
    );
}

fn stored_part_data(result: &ExecutionResult, index: usize) -> &serde_json::Value {
    match &result.parts[index] {
        Part::ToolResult(r) => match &r.parts[0] {
            Part::Data(d) => d,
            other => panic!("expected data, got {other:?}"),
        },
        other => panic!("expected a tool result, got {other:?}"),
    }
}
