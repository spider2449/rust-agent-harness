use rah_api::{
    CancellationToken, Kernel, MountOptions,
    tools::{Invocation, ToolInvoker},
};
use rah_protocol::{
    PermissionLevel, SessionId, ToolCall, ToolCallId, ToolDefinition, ToolInput, ToolName,
};

use super::*;

pub(super) fn user(text: &str) -> ContextItem {
    ContextItem::User { text: text.into() }
}

pub(super) fn assistant(text: &str) -> ContextItem {
    ContextItem::Assistant { text: text.into() }
}

pub(super) fn call(id: &str) -> ContextItem {
    ContextItem::ToolCall {
        call_id: id.into(),
        name: ToolName::new("echo"),
        arguments: json!({}),
    }
}

pub(super) fn result(id: &str) -> ContextItem {
    ContextItem::ToolResult {
        call_id: id.into(),
        output: ToolOutput {
            content: vec![ToolContent::Text("r".into())],
            is_error: false,
        },
    }
}

pub(super) fn request(items: Vec<ContextItem>) -> ModelRequest {
    ModelRequest {
        items,
        ..ModelRequest::default()
    }
}

const WIDE: Window = Window {
    max_items: 100,
    max_chars: 100_000,
};

#[test]
fn history_token_and_byte_overrides_are_mutually_exclusive() {
    assert!(parse_config(&json!({"max_history_tokens": 0})).is_err());
    assert!(parse_config(&json!({"max_history_tokens": 4096, "max_chars": 200_000})).is_err());
    assert!(parse_config(&json!({"max_history_tokens": 4096, "max_items": 64})).is_ok());
}

#[test]
fn a_wide_window_without_settings_changes_nothing() {
    let items = vec![user("a"), call("1"), result("1"), assistant("b"), user("c")];
    assert_eq!(shape(request(items.clone()), None, None, WIDE).items, items);
}

#[test]
fn model_context_keeps_a_single_copy_of_equivalent_tool_json() {
    let structured = ToolContent::Json(json!({"answer": [1, 2, 3], "status": "partial"}));
    let note = ToolContent::Text("Some entries are unavailable.".into());
    let duplicate =
        ToolContent::Text("{\n  \"status\": \"partial\", \"answer\": [1, 2, 3]\n}".into());
    let distinct = ToolContent::Text(r#"{"answer":[1]}"#.into());
    let tool_result = |id: &str, text: ToolContent| ContextItem::ToolResult {
        call_id: id.into(),
        output: ToolOutput {
            content: vec![note.clone(), text, structured.clone()],
            is_error: true,
        },
    };
    let request = request(vec![
        user("Check the results"),
        call("1"),
        tool_result("1", duplicate),
        call("2"),
        tool_result("2", distinct),
    ]);
    let shaped = shape(request.clone(), None, None, WIDE);
    assert_eq!(shaped.items[..2], request.items[..2]);
    assert_eq!(
        shaped.items[2],
        ContextItem::ToolResult {
            call_id: "1".into(),
            output: ToolOutput {
                content: vec![note, structured],
                is_error: true,
            },
        }
    );
    assert_eq!(shaped.items[3..], request.items[3..]);
    assert!(
        serde_json::to_vec(&shaped).unwrap().len() < serde_json::to_vec(&request).unwrap().len()
    );
}

#[test]
fn paginated_results_keep_recent_items_and_preserve_page_offsets() {
    let rows: Vec<_> = (0..100)
        .map(|index| json!({"index": index, "name": "物".repeat(32)}))
        .collect();
    let page_result = |id: &str, offset: usize, rows: &[Value], is_error| ContextItem::ToolResult {
        call_id: id.into(),
        output: ToolOutput {
            content: vec![ToolContent::Json(json!({
                "name": "Mesh",
                "items": rows,
                "offset": offset,
                "total": 600,
                "next_offset": offset + rows.len()
            }))],
            is_error,
        },
    };
    let request = request(vec![
        user("Inspect the mesh"),
        call("1"),
        page_result("1", 0, &rows, false),
        call("2"),
        page_result("2", 100, &rows, false),
        call("3"),
        page_result("3", 200, &rows, false),
        call("4"),
        page_result("4", 300, &rows[..4], false),
        call("5"),
        page_result("5", 400, &rows, true),
    ]);
    let shaped = shape(request.clone(), None, None, WIDE);
    assert_eq!(shaped.items[7..], request.items[7..]);
    let mut retained = Vec::new();
    let mut items_bytes = json_bytes(&rows[..4]).unwrap() - 2;
    let (pairs, remainder) = shaped.items[1..7].as_chunks::<2>();
    assert!(remainder.is_empty());
    for (index, pair) in pairs.iter().enumerate() {
        let id = (index + 1).to_string();
        assert_eq!(pair[0], call(&id));
        let ContextItem::ToolResult { call_id, output } = &pair[1] else {
            panic!("missing result for call {id}");
        };
        assert_eq!(call_id, &id);
        let [ToolContent::Json(page)] = output.content.as_slice() else {
            panic!("expected a structured page");
        };
        let preview = page["items"].as_array().unwrap();
        assert_eq!(preview, &rows[..preview.len()]);
        assert_eq!(page["offset"], index * 100);
        assert_eq!(page["next_offset"], (index + 1) * 100);
        assert_eq!(page["total"], 600);
        assert_eq!(page["name"], "Mesh");
        assert_eq!(
            page["rah_page_preview"]["omitted_items"],
            100 - preview.len()
        );
        let array_bytes = json_bytes(preview).unwrap() - 2;
        assert!(array_bytes <= PAGE_ITEMS_BYTES);
        items_bytes += array_bytes;
        retained.push(preview.len());
    }
    assert!(items_bytes <= ALL_PAGE_ITEMS_BYTES);
    assert!(retained[0] < retained[1]);
    assert_eq!(retained[1], retained[2]);
    assert_eq!(request.items[2], page_result("1", 0, &rows, false));
    assert!(json_bytes(&shaped).unwrap() < json_bytes(&request).unwrap());
}

#[test]
fn the_window_starts_at_a_user_message_and_marks_the_omission() {
    let items = vec![
        user("one"),
        call("1"),
        result("1"),
        assistant("two"),
        user("three"),
        call("2"),
        result("2"),
        assistant("four"),
        user("five"),
    ];
    // Four items reach back to `result("2")`; the window moves to `five`.
    let window = Window {
        max_items: 4,
        max_chars: 100_000,
    };
    let shaped = shape(request(items.clone()), None, None, window).items;
    assert_eq!(
        shaped[0],
        ContextItem::System {
            text: "[8 earlier conversation items are omitted.]".into()
        }
    );
    assert_eq!(&shaped[1..], &items[8..]);
    // Six items reach `user("three")` exactly.
    let window = Window {
        max_items: 5,
        max_chars: 100_000,
    };
    let shaped = shape(request(items.clone()), None, None, window).items;
    assert_eq!(&shaped[1..], &items[4..]);
}

#[test]
fn full_windows_keep_the_same_prefix_until_the_next_group() {
    check_window_prefix(DEFAULT_WINDOW_STEP, &[51, 61]);
    check_window_prefix(20, &[51, 56, 61]);
}

fn check_window_prefix(step: usize, cuts: &[usize]) {
    let window = Window {
        max_items: 200,
        max_chars: 200_000,
    };
    let mut items = Vec::new();
    let mut previous = Vec::new();
    let mut omitted = 0;
    for turn in 1..=64 {
        if cuts.contains(&turn) {
            omitted += step;
        }
        let id = turn.to_string();
        items.push(user(&id));
        for after_call in [false, true] {
            if after_call {
                items.extend([call(&id), result(&id)]);
            }
            let shaped =
                shape_with_step(request(items.clone()), Some("system"), None, window, step).items;
            assert_eq!(
                shaped[0],
                ContextItem::System {
                    text: "system".into()
                }
            );
            if omitted > 0 {
                assert_eq!(
                    shaped[1],
                    ContextItem::System {
                        text: format!("[{omitted} earlier conversation items are omitted.]")
                    }
                );
            }
            assert_eq!(&shaped[1 + usize::from(omitted > 0)..], &items[omitted..]);
            assert!(items.len() - omitted <= window.max_items);
            if after_call || !cuts.contains(&turn) {
                assert!(shaped.starts_with(&previous), "turn {turn}");
            }
            previous = shaped;
        }
        items.push(assistant("done"));
    }
}

#[test]
fn smaller_groups_keep_a_large_turn_and_still_share_a_prefix() {
    let window = Window {
        max_items: 200,
        max_chars: 10_000,
    };
    let mut history: Vec<_> = (0..51)
        .flat_map(|i| {
            let id = i.to_string();
            [user(&id), call(&id), result(&id), assistant("done")]
        })
        .collect();
    // Dropping 40 items would also drop the large result in the sixth
    // turn. A 20-item cut leaves it intact and fits both limits.
    history[22] = ContextItem::ToolResult {
        call_id: "5".into(),
        output: ToolOutput {
            content: vec![ToolContent::Text("x".repeat(1100))],
            is_error: false,
        },
    };
    let first = shape_with_step(
        request(history.clone()),
        None,
        None,
        window,
        DEFAULT_WINDOW_STEP,
    );
    assert_eq!(&first.items[1..], &history[20..]);
    history.push(user("next"));
    let next = shape_with_step(
        request(history.clone()),
        None,
        None,
        window,
        DEFAULT_WINDOW_STEP,
    );
    assert!(next.items.starts_with(&first.items));
    assert_eq!(&next.items[1..], &history[20..]);
}

#[test]
fn stepped_windows_keep_large_results_and_the_last_complete_turn() {
    let window = Window {
        max_items: 32,
        max_chars: 1000,
    };
    let mut history = vec![user("old"), assistant("a"), user("keep"), assistant("b")];
    history.extend((0..15).flat_map(|_| [user("next"), assistant("c")]));
    let exact = shape(request(history.clone()), None, None, window);
    for step in [0, 1] {
        assert_eq!(
            shape_with_step(request(history.clone()), None, None, window, step).items,
            exact.items
        );
    }
    let stepped = shape_with_step(request(history.clone()), None, None, window, usize::MAX);
    // Two items already fell out. At most eight more can be omitted.
    assert_eq!(&stepped.items[1..], &history[10..]);
    history[3] = assistant(&"x".repeat(120));
    let heavy = shape_with_step(
        request(history.clone()),
        None,
        None,
        window,
        DEFAULT_WINDOW_STEP,
    );
    assert_eq!(&heavy.items[1..], &history[2..]);

    // A long ongoing turn must not displace the only preceding turn for alignment.
    history.truncate(5);
    history[3] = assistant("small");
    history.extend((0..29).map(|_| assistant("more")));
    let shaped = shape_with_step(
        request(history.clone()),
        None,
        None,
        window,
        DEFAULT_WINDOW_STEP,
    );
    assert_eq!(&shaped.items[1..], &history[2..]);
}

#[test]
fn uneven_turns_never_split_a_batch_or_steering_message() {
    let mut history = Vec::new();
    for index in 0..24 {
        history.push(user(&format!("task {index}")));
        if index % 3 == 0 {
            history.extend([call("a"), call("b"), result("a"), result("b")]);
        }
        if index % 2 == 0 {
            history.push(ContextItem::UserGuidance {
                text: "guide".into(),
            });
        }
        history.push(assistant("done"));
    }
    let current = history.len();
    history.extend([user("current"), call("x"), result("x")]);
    for max_items in [1, 5, 16, 32, 64, 200] {
        for max_chars in [1, 35, 1000] {
            let window = Window {
                max_items,
                max_chars,
            };
            let shaped = shape_with_step(
                request(history.clone()),
                None,
                None,
                window,
                DEFAULT_WINDOW_STEP,
            );
            let retained = shaped
                .items
                .iter()
                .position(|item| matches!(item, ContextItem::User { .. }))
                .unwrap();
            let suffix = &shaped.items[retained..];
            assert!(history.ends_with(suffix));
            assert!(suffix.ends_with(&history[current..]));
            if suffix.len() > max_items || suffix.iter().map(size).sum::<usize>() > max_chars {
                assert_eq!(suffix, &history[current..]);
            }
        }
    }
}

#[test]
fn the_current_turn_is_kept_even_when_it_exceeds_the_limits() {
    let items = vec![
        user("old"),
        assistant("x"),
        user("now"),
        call("1"),
        result("1"),
        call("2"),
        result("2"),
    ];
    let window = Window {
        max_items: 2,
        max_chars: 100_000,
    };
    let shaped = shape(request(items.clone()), None, None, window).items;
    assert_eq!(&shaped[1..], &items[2..]);
    let window = Window {
        max_items: 100,
        max_chars: 1,
    };
    assert_eq!(
        &shape(request(items.clone()), None, None, window).items[1..],
        &items[2..]
    );
}

fn screenshot(id: &str) -> ContextItem {
    ContextItem::ToolResult {
        call_id: id.into(),
        output: ToolOutput {
            content: vec![
                ToolContent::Text("window".into()),
                ToolContent::Image(rah_protocol::ImageContent {
                    media_type: "image/png".into(),
                    data: "A".repeat(400_000),
                }),
            ],
            is_error: false,
        },
    }
}

#[tokio::test]
async fn an_overflow_retries_with_shorter_current_turn_results() {
    use rah_api::{
        model::{ModelError, ModelProvider, ModelStream},
        retry::{self, RetryPolicy},
    };
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct SmallWindow(StdMutex<Vec<ModelRequest>>);

    #[async_trait]
    impl ModelProvider for SmallWindow {
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelStream, ModelError> {
            let oversized = request.items.iter().map(size).sum::<usize>() > 6_000;
            self.0.lock().unwrap().push(request);
            if oversized {
                return Err(ModelError::ContextOverflow("test window exceeded".into()));
            }
            Ok(Box::pin(futures::stream::iter([Ok(
                rah_protocol::ModelEvent::Completed,
            )])))
        }
    }

    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::default(),
        )
        .await
        .unwrap();
    let system = ContextItem::System {
        text: "system".into(),
    };
    let text = "測".repeat(10_000);
    let result = ContextItem::ToolResult {
        call_id: "1".into(),
        output: ToolOutput {
            content: vec![ToolContent::Text(text.clone())],
            is_error: true,
        },
    };
    let original = request(vec![
        system.clone(),
        memory::system_item("Project:\n- memory can be retrieved on demand"),
        user("older work"),
        assistant("done"),
        user("current task"),
        call("1"),
        result,
        call("2"),
        screenshot("2"),
    ]);
    let model = SmallWindow::default();
    let mut retries = 0;
    let opened = retry::stream(
        &model,
        Some(&kernel.handle()),
        original.clone(),
        &CancellationToken::new(),
        &RetryPolicy::standard(),
        |_| retries += 1,
    )
    .await;
    assert!(opened.is_ok());
    assert_eq!(retries, 1);
    let sent = model.0.into_inner().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], original);
    let items = &sent[1].items;
    assert_eq!(items[0], system);
    assert_eq!(items[2..4], [user("current task"), call("1")]);
    let ContextItem::ToolResult { call_id, output } = &items[4] else {
        panic!("missing shortened result");
    };
    assert_eq!(call_id.as_str(), "1");
    assert!(output.is_error);
    assert_eq!(
        output.content,
        [
            ToolContent::Text(text[..3_999].to_owned()),
            ToolContent::Text(TRUNCATED_RESULT.into()),
        ]
    );
    assert_eq!(items[5], call("2"));
    assert!(matches!(
        &items[6],
        ContextItem::ToolResult { call_id, output } if call_id.as_str() == "2"
            && output.content.iter().all(|part| matches!(part, ToolContent::Text(_)))
    ));
}

fn text_result(id: &str, text: &str, is_error: bool) -> ContextItem {
    ContextItem::ToolResult {
        call_id: id.into(),
        output: ToolOutput {
            content: vec![ToolContent::Text(text.into())],
            is_error,
        },
    }
}

fn shell_call(id: &str) -> ContextItem {
    ContextItem::ToolCall {
        call_id: id.into(),
        name: ToolName::new(SHELL_TOOL),
        arguments: json!({"program": "python", "args": ["task.py"]}),
    }
}

async fn with_context(config: Value, items: Vec<ContextItem>) -> Vec<ContextItem> {
    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::with_config(config),
        )
        .await
        .unwrap();
    let shaped = kernel
        .handle()
        .waterfall::<ModelBeforeRequest>(request(items))
        .await
        .unwrap();
    kernel.shutdown().await.unwrap();
    shaped.items
}

#[tokio::test]
async fn diff_preview_preserves_both_ends_and_only_changes_matching_results() {
    let large = format!(
        "diff --git a/a b/a\n{}+final line\n",
        "+中間\n".repeat(2000)
    );
    let items = vec![
        user("inspect changes"),
        ContextItem::ToolCall {
            call_id: "d".into(),
            name: ToolName::new("repo.diff"),
            arguments: json!({}),
        },
        call("x"),
        text_result("d", &large, false),
        text_result("x", &large, false),
        call("d"),
        text_result("d", &large, false),
    ];
    let config = json!({"system":"","environment":false,"shell_output_bytes":0,"earlier_result_bytes":0,"diff_output_bytes":1024});
    let shaped = with_context(config.clone(), items.clone()).await;
    assert_eq!(shaped[..3], items[..3]);
    assert_eq!(shaped[4..], items[4..]);
    let ContextItem::ToolResult { output, .. } = &shaped[3] else {
        panic!("missing diff")
    };
    let [ToolContent::Text(preview)] = output.content.as_slice() else {
        panic!("missing preview")
    };
    assert!(preview.len() <= 1024);
    assert!(preview.starts_with("diff --git") && preview.ends_with("+final line\n"));
    assert!(preview.contains("diff bytes omitted") && preview.contains("start_line"));
    assert_eq!(with_context(config, shaped.clone()).await, shaped);
    let disabled = json!({"system":"","environment":false,"diff_output_bytes":0});
    assert_eq!(with_context(disabled, items.clone()).await, items);
}

#[tokio::test]
async fn verbose_shell_streams_are_bounded_on_the_first_request_and_followups() {
    let result = ContextItem::ToolResult {
        call_id: "1".into(),
        output: ToolOutput {
            content: vec![ToolContent::Json(json!({
                "stdout": format!("start\n{}\nfinish", "漢".repeat(20_000)),
                "stderr": format!("warning{}failure", "\0".repeat(3_000)),
                "exit_code": 7,
            }))],
            is_error: true,
        },
    };
    let mut items = vec![user("run"), shell_call("1"), result.clone()];
    let config = json!({"system": "", "environment": false, "earlier_result_bytes": 0});
    let shaped = with_context(config.clone(), items.clone()).await;
    assert_eq!(shaped[..2], items[..2]);
    let ContextItem::ToolResult { output, call_id } = &shaped[2] else {
        panic!("missing shell result");
    };
    assert_eq!(call_id, "1");
    assert!(output.is_error);
    let [ToolContent::Json(value)] = output.content.as_slice() else {
        panic!("lost structured shell result");
    };
    assert_eq!(value["exit_code"], 7);
    for (field, first, last) in [
        ("stdout", "start", "finish"),
        ("stderr", "warning", "failure"),
    ] {
        let stream = value[field].as_str().unwrap();
        assert!(stream.starts_with(first) && stream.ends_with(last));
        assert!(stream.contains("omitted"));
        assert!(json_bytes(stream).unwrap() <= 4096);
    }
    items.extend([
        user("next"),
        call("1"),
        result,
        shell_call("2"),
        text_result("2", "ok", false),
    ]);
    let next = with_context(config, items.clone()).await;
    assert_eq!(next[..3], shaped);
    assert_eq!(next[3..], items[3..]);
    let disabled = json!({"system": "", "environment": false, "shell_output_bytes": 0});
    assert_eq!(with_context(disabled, items.clone()).await, items);
}

#[tokio::test]
async fn shell_errors_keep_both_the_uncertainty_warning_and_the_termination_reason() {
    let error = ToolOutput {
        content: vec![ToolContent::Text(format!(
            "execution failed: the process was terminated (output limit exceeded). Partial output: {}end",
            "ｘ".repeat(20_000)
        ))],
        is_error: true,
    };
    let original = rah_api::session::model_tool_output(&error, rah_protocol::ToolEffect::Uncertain);
    let items = vec![
        user("run"),
        call("other"),
        shell_call("py"),
        text_result("other", "same batch", false),
        ContextItem::ToolResult {
            call_id: "py".into(),
            output: original.clone(),
        },
    ];
    let config = json!({"system": "", "environment": false, "shell_output_bytes": 1024});
    let shaped = with_context(config, items.clone()).await;
    assert_eq!(shaped[..4], items[..4]);
    let ContextItem::ToolResult { output, .. } = &shaped[4] else {
        panic!("missing result");
    };
    assert!(output.is_error);
    assert_eq!(output.content[0], original.content[0]);
    let ToolContent::Text(text) = &output.content[1] else {
        panic!("missing termination message");
    };
    assert!(text.len() <= 1024);
    assert!(text.contains("output limit exceeded") && text.contains("omitted"));
    assert!(text.ends_with("end"));
}

#[test]
fn only_large_results_before_the_previous_turn_are_shortened() {
    let large = "\u{6f22}".repeat(1_000);
    let mut skill = call("skill");
    if let ContextItem::ToolCall { name, .. } = &mut skill {
        *name = ToolName::new(tool_selection::SKILL_TOOL);
    }
    let items = vec![
        user("one"),
        skill,
        text_result("skill", &large, false),
        call("1"),
        text_result("1", &large, true),
        call("2"),
        text_result("2", "small", false),
        assistant(&large),
        user("two"),
        call("3"),
        text_result("3", &large, false),
        ContextItem::UserGuidance {
            text: "still the same turn".into(),
        },
        user("current"),
        call("4"),
        text_result("4", &large, false),
    ];
    // With only one earlier turn, everything stays.
    let mut previous = items[..9].to_vec();
    shorten_earlier_results(&mut previous, 100, 1);
    assert_eq!(previous, items[..9]);

    let mut shaped = items.clone();
    shorten_earlier_results(&mut shaped, 100, 1);
    let ContextItem::ToolResult { call_id, output } = &shaped[4] else {
        panic!("{shaped:#?}");
    };
    assert_eq!(call_id, "1");
    assert!(output.is_error);
    let part = "\u{6f22}".repeat(16);
    assert_eq!(
        output.content,
        vec![ToolContent::Text(format!(
            "{part}\n[2904 {EARLIER_RESULT}\n{part}"
        ))]
    );
    for index in (0..items.len()).filter(|index| *index != 4) {
        assert_eq!(shaped[index], items[index], "item {index}");
    }

    // Shortened turns keep their shape, so the prompt prefix is stable.
    let mut next = items;
    next.push(user("three"));
    shorten_earlier_results(&mut next, 100, 1);
    assert_eq!(next[..10], shaped[..10]);
    assert_ne!(next[10], shaped[10]);
    let before = next.clone();
    shorten_earlier_results(&mut next, 100, 1);
    assert_eq!(next, before);
}

#[test]
fn previews_keep_whole_lines_from_the_start_and_the_end() {
    let lines: Vec<String> = (0..100).map(|n| format!("line {n}: 12345")).collect();
    let mut output = ToolOutput {
        content: vec![ToolContent::Text(format!("{}\n", lines.join("\n")))],
        is_error: false,
    };
    preview_tool_result(&mut output, 100);
    let [ToolContent::Text(text)] = output.content.as_slice() else {
        panic!("{output:?}");
    };
    assert!(text.starts_with("line 0: 12345\n"), "{text}");
    assert!(text.ends_with("line 99: 12345\n"), "{text}");
    for line in text.lines().filter(|line| !line.contains(EARLIER_RESULT)) {
        assert!(lines.iter().any(|whole| whole == line), "{line}");
    }
}

#[test]
fn earlier_results_are_shortened_in_stable_groups() {
    let large = "x".repeat(1_100 + EARLIER_RESULT_NOTE_BYTES);
    let mut items = Vec::new();
    let mut shortened = Vec::new();
    // Each turn can save 1,000 bytes, so three turns make a group.
    for turn in 0..9 {
        let id = turn.to_string();
        items.extend([user(&id), call(&id), text_result(&id, &large, false)]);
        let mut shaped = items.clone();
        shorten_earlier_results(&mut shaped, 100, 2_500);
        let count = shaped.iter().zip(&items).filter(|(a, b)| a != b).count();
        assert_eq!(shaped[count * 3..], items[count * 3..]);
        shortened.push(count);
    }
    assert_eq!(shortened, [0, 0, 0, 0, 3, 3, 3, 6, 6]);
}

#[test]
fn images_are_sent_in_the_current_turn_only_and_count_a_fixed_size() {
    let items = vec![
        user("one"),
        call("1"),
        screenshot("1"),
        assistant("two"),
        user("three"),
        call("2"),
        screenshot("2"),
    ];
    // Two images of 400,000 characters each fit, since each counts as
    // IMAGE_CHARS.
    let window = Window {
        max_items: 100,
        max_chars: 3 * IMAGE_CHARS,
    };
    let shaped = shape(request(items.clone()), None, None, window).items;
    assert_eq!(shaped.len(), items.len(), "{shaped:#?}");
    let ContextItem::ToolResult { output, .. } = &shaped[2] else {
        panic!("{shaped:#?}");
    };
    assert_eq!(
        output.content,
        vec![
            ToolContent::Text("window".into()),
            ToolContent::Text(
                "[image/png image, 293 KiB] (from an earlier message; not shown again)".into()
            ),
        ]
    );
    assert_eq!(shaped[6], items[6], "the current turn keeps its image");
}

#[test]
fn guidance_keeps_the_current_turn_and_its_image_together() {
    let items = vec![
        user("old"),
        assistant("old answer"),
        user("inspect the screenshot"),
        call("1"),
        screenshot("1"),
        ContextItem::UserGuidance {
            text: "focus on the lower corner".into(),
        },
    ];
    let window = Window {
        max_items: 3,
        max_chars: 100_000,
    };
    let current = shape(request(items.clone()), None, None, window).items;
    assert_eq!(&current[1..], &items[2..]);

    let mut next_turn = items;
    next_turn.push(user("next turn"));
    let history = shape(request(next_turn), None, None, WIDE).items;
    let ContextItem::ToolResult { output, .. } = &history[4] else {
        panic!("expected tool result");
    };
    assert!(
        output
            .content
            .iter()
            .all(|item| matches!(item, ToolContent::Text(_)))
    );
}

#[test]
fn system_prompt_and_notes_come_first() {
    let items = vec![
        ContextItem::System {
            text: "from a skill".into(),
        },
        user("hi"),
    ];
    let shaped = shape(
        request(items),
        Some("You are RAH."),
        Some("- likes tea\n"),
        WIDE,
    )
    .items;
    assert_eq!(
        shaped,
        vec![
            ContextItem::System {
                text: "You are RAH.".into()
            },
            ContextItem::System {
                text: "from a skill".into()
            },
            ContextItem::System {
                text: "Saved memory (reference only):\n- likes tea".into()
            },
            user("hi"),
        ]
    );
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn remembered_notes_reach_later_requests() {
    let dir = TempDir(std::env::temp_dir().join(format!("rah-context-{}", std::process::id())));
    let file = dir.0.join("nested/memory.md");
    let kernel = Kernel::new();
    let config = json!({
        "system": "Be brief.",
        "environment": false,
        "memory_file": file,
        "max_memory_bytes": 40
    });
    kernel
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::with_config(config),
        )
        .await
        .unwrap();
    let invoker = ToolInvoker::new(kernel.handle());
    for note in ["first   note\nwith a newline", "second note", "third note"] {
        let outcome = invoker
            .invoke(
                Invocation {
                    session: SessionId::new(),
                    call: ToolCall {
                        id: ToolCallId::new(),
                        name: ToolName::new("memory.remember"),
                        input: ToolInput(json!({ "note": note })),
                    },
                    cancel: CancellationToken::new(),
                },
                || {},
            )
            .await;
        assert!(!outcome.output.is_error, "{:?}", outcome.output);
    }
    let shaped = kernel
        .handle()
        .waterfall::<ModelBeforeRequest>(request(vec![user("hi")]))
        .await
        .unwrap()
        .items;
    assert_eq!(
        shaped[0],
        ContextItem::System {
            text: "Be brief.".into()
        }
    );
    // Only the newest whole lines within 40 bytes are shown.
    assert_eq!(
        shaped[1],
        ContextItem::System {
            text: "Saved memory (reference only):\nGlobal:\n- second note\n- third note".into()
        }
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "- first note with a newline\n- second note\n- third note\n"
    );
}

#[test]
fn workspace_memory_files_are_named_after_the_folder_and_its_path() {
    // `\` separates components only on Windows.
    let (here, elsewhere) = if cfg!(windows) {
        (r"D:\work\My Repo", r"E:\other\My Repo")
    } else {
        ("/work/My Repo", "/other/My Repo")
    };
    let a = workspace_file_name(Path::new(here));
    assert!(a.starts_with("My_Repo-") && a.ends_with(".md"), "{a}");
    // Same folder name elsewhere: another file.
    assert_ne!(a, workspace_file_name(Path::new(elsewhere)));
    // Stable across calls.
    assert_eq!(a, workspace_file_name(Path::new(here)));
    if cfg!(windows) {
        assert_eq!(a, workspace_file_name(Path::new(r"d:\WORK\My Repo")));
    }
    assert!(workspace_file_name(Path::new("/")).starts_with("workspace-"));
}

/// A sandbox whose root the test moves, as switching the workspace does.
struct MovableRoot(std::sync::Mutex<PathBuf>);

#[async_trait]
impl rah_api::sandbox::ExecEnv for MovableRoot {
    fn root(&self) -> Option<PathBuf> {
        Some(self.0.lock().unwrap().clone())
    }

    async fn run(
        &self,
        _spec: rah_api::sandbox::ProgramSpec,
        _cancel: CancellationToken,
    ) -> Result<rah_api::sandbox::ExecOutput, rah_api::sandbox::ExecError> {
        Err(rah_api::sandbox::ExecError::InvalidSpec(
            "not in this test".into(),
        ))
    }
}

struct SandboxPlugin(PluginManifest, Arc<MovableRoot>);

#[async_trait]
impl Plugin for SandboxPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        scope.provide(
            SANDBOX,
            self.1.clone() as Arc<dyn rah_api::sandbox::ExecEnv>,
        )?;
        Ok(())
    }
}

async fn remember(kernel: &Kernel, note: &str) {
    memory_call(kernel, "memory.remember", json!({ "note": note })).await;
}

async fn memory_call(kernel: &Kernel, name: &str, input: Value) -> ToolContent {
    let outcome = ToolInvoker::new(kernel.handle())
        .invoke(
            Invocation {
                session: SessionId::new(),
                call: ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new(name),
                    input: ToolInput(input),
                },
                cancel: CancellationToken::new(),
            },
            || {},
        )
        .await;
    assert!(!outcome.output.is_error, "{:?}", outcome.output);
    outcome.output.content.into_iter().next().unwrap()
}

async fn notes(kernel: &Kernel) -> Vec<String> {
    notes_for(kernel, vec![user("hi")]).await
}

async fn notes_for(kernel: &Kernel, items: Vec<ContextItem>) -> Vec<String> {
    kernel
        .handle()
        .waterfall::<ModelBeforeRequest>(request(items))
        .await
        .unwrap()
        .items
        .into_iter()
        .filter_map(|item| match item {
            ContextItem::System { text } => Some(text),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn each_workspace_keeps_its_own_memory() {
    let dir = TempDir(std::env::temp_dir().join(format!("rah-context-ws-{}", std::process::id())));
    let root = Arc::new(MovableRoot(std::sync::Mutex::new(PathBuf::from(
        r"D:\work\alpha",
    ))));
    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(SandboxPlugin(
                PluginManifest::new("sandbox", "1").provides(["sandbox"]),
                root.clone(),
            )),
            MountOptions::default(),
        )
        .await
        .unwrap();
    kernel
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::with_config(json!({
                "system": "",
                "environment": false,
                "memory_dir": dir.0.join("memory")
            })),
        )
        .await
        .unwrap();

    memory_call(
        &kernel,
        "memory.remember",
        json!({"scope": "global", "note": "prefer brief replies"}),
    )
    .await;
    remember(&kernel, "prefer brief replies").await;
    remember(&kernel, "alpha uses tabs").await;
    remember(&kernel, "alpha   uses\ntabs").await;
    remember(&kernel, "渲染測試需要固定種子").await;
    let project_file = dir
        .0
        .join("memory")
        .join(workspace_file_name(&root.0.lock().unwrap()));
    assert_eq!(
        std::fs::read_to_string(project_file).unwrap(),
        "- prefer brief replies\n- alpha uses tabs\n- 渲染測試需要固定種子\n"
    );
    assert_eq!(
        notes(&kernel).await,
        [
            "Saved memory (reference only):\nGlobal:\n- prefer brief replies\nProject:\n- alpha uses tabs\n- 渲染測試需要固定種子"
        ]
    );
    assert_eq!(
        notes_for(
            &kernel,
            vec![user("hi"), assistant("hello"), user("執行渲染測試")]
        )
        .await,
        [
            "Saved memory (reference only):\nGlobal:\n- prefer brief replies\nProject:\n- 渲染測試需要固定種子"
        ]
    );
    assert_eq!(
        notes_for(
            &kernel,
            vec![user("hi"), assistant("hello"), user("check TABS")]
        )
        .await,
        [
            "Saved memory (reference only):\nGlobal:\n- prefer brief replies\nProject:\n- alpha uses tabs"
        ]
    );
    assert_eq!(
        notes_for(&kernel, vec![user("tabs"), assistant("ok"), user("hi")]).await,
        ["Saved memory (reference only):\nGlobal:\n- prefer brief replies"]
    );

    // Another workspace sees the global notes and keeps its own project notes.
    *root.0.lock().unwrap() = PathBuf::from(r"D:\work\beta");
    assert_eq!(
        notes(&kernel).await,
        ["Saved memory (reference only):\nGlobal:\n- prefer brief replies"]
    );
    remember(&kernel, "beta is Python").await;
    memory_call(
        &kernel,
        "memory.forget",
        json!({"scope": "global", "note": "prefer brief replies"}),
    )
    .await;
    assert_eq!(
        notes(&kernel).await,
        ["Saved memory (reference only):\nProject:\n- beta is Python"]
    );

    *root.0.lock().unwrap() = PathBuf::from(r"D:\work\alpha");
    assert_eq!(
        memory_call(
            &kernel,
            "memory.list",
            json!({"scope": "project", "query": "TABS", "limit": 1})
        )
        .await,
        ToolContent::Json(
            json!({"items": ["alpha uses tabs"], "offset": 0, "total": 1, "next_offset": null})
        )
    );
    memory_call(
        &kernel,
        "memory.forget",
        json!({"scope": "project", "note": "alpha uses tabs"}),
    )
    .await;
    assert_eq!(
        notes(&kernel).await,
        [
            "Saved memory (reference only):\nProject:\n- prefer brief replies\n- 渲染測試需要固定種子"
        ]
    );
}

#[tokio::test]
async fn a_custom_global_file_and_a_project_directory_can_be_used_together() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("rah-context-paths-{}", std::process::id())));
    let global = dir.0.join("custom.md");
    let projects = dir.0.join("projects");
    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::with_config(json!({ "memory_file": global, "memory_dir": projects })),
        )
        .await
        .unwrap();
    remember(&kernel, "project note").await;
    memory_call(
        &kernel,
        "memory.remember",
        json!({"scope": "global", "note": "global note"}),
    )
    .await;
    assert_eq!(std::fs::read_to_string(&global).unwrap(), "- global note\n");
    assert_eq!(
        std::fs::read_to_string(projects.join("default.md")).unwrap(),
        "- project note\n"
    );
}

#[tokio::test]
async fn the_system_prompt_can_come_from_a_file_read_at_start() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("rah-context-system-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let path = dir.0.join("system.md");
    std::fs::write(&path, "You are careful.").unwrap();
    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::with_config(json!({ "system_file": path, "environment": false })),
        )
        .await
        .unwrap();
    assert_eq!(notes(&kernel).await, ["You are careful."]);

    let plugin = ContextPlugin::new("context");
    let error = plugin
        .check_config(&json!({ "system": "a", "system_file": path }))
        .unwrap_err();
    assert!(error.to_string().contains("not both"), "{error}");

    let missing = Kernel::new();
    let mounted = missing
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::with_config(json!({ "system_file": dir.0.join("missing.md") })),
        )
        .await;
    let status = mounted
        .map(|status| format!("{status:?}"))
        .unwrap_or_else(|e| e.to_string());
    assert!(
        status.contains("cannot read the system prompt file"),
        "{status}"
    );
}

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + std::time::Duration::from_secs(secs)
}

#[test]
fn utc_dates_follow_the_calendar() {
    assert_eq!(utc_date(UNIX_EPOCH), "1970-01-01");
    assert_eq!(utc_date(at(946_598_400 + 86_399)), "1999-12-31");
    assert_eq!(utc_date(at(951_868_800)), "2000-03-01");
    assert_eq!(utc_date(at(1_709_164_800)), "2024-02-29");
    assert_eq!(utc_date(at(1_793_923_200)), "2026-11-06");
}

#[test]
fn the_environment_follows_the_prompt_and_describes_the_shell_when_offered() {
    let root = PathBuf::from(r"D:\work\alpha");
    let mut facts = Environment {
        os: "windows",
        workspace: Some(&root),
        date: "2026-11-06".into(),
        shell: false,
    };
    let text = with_environment(Some("Be brief.\n"), &facts).unwrap();
    assert!(text.starts_with("Be brief.\n\nEnvironment:\n"), "{text}");
    assert!(text.contains("- Operating system: Windows"), "{text}");
    assert!(text.contains(r"D:\work\alpha"), "{text}");
    assert!(text.contains("- Today's date: 2026-11-06 (UTC)"), "{text}");
    assert!(!text.contains("shell.exec"), "{text}");

    facts.shell = true;
    let text = with_environment(Some(""), &facts).unwrap();
    assert!(text.starts_with("Environment:\n"), "{text}");
    assert!(text.contains("`shell.exec` runs one program"), "{text}");
    assert!(text.contains("\"-NoProfile\", \"-Command\""), "{text}");

    facts.os = "linux";
    facts.workspace = None;
    let text = with_environment(None, &facts).unwrap();
    assert!(text.contains("- Operating system: Linux"), "{text}");
    assert!(text.contains("`shell.exec` runs one program"), "{text}");
    assert!(
        !text.contains("powershell") && !text.contains("Workspace"),
        "{text}"
    );
}

#[tokio::test]
async fn without_a_system_prompt_the_built_in_one_and_the_environment_are_sent() {
    let root = Arc::new(MovableRoot(std::sync::Mutex::new(PathBuf::from(
        r"D:\work\alpha",
    ))));
    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(SandboxPlugin(
                PluginManifest::new("sandbox", "1").provides(["sandbox"]),
                root.clone(),
            )),
            MountOptions::default(),
        )
        .await
        .unwrap();
    kernel
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::default(),
        )
        .await
        .unwrap();
    let mut with_shell = request(vec![user("look at localhost:7820")]);
    with_shell.tools.push(ToolDefinition {
        name: ToolName::new("shell.exec"),
        description: String::new(),
        input_schema: json!({}),
        permission: PermissionLevel::Execute,
    });
    let items = kernel
        .handle()
        .waterfall::<ModelBeforeRequest>(with_shell)
        .await
        .unwrap()
        .items;
    let ContextItem::System { text } = &items[0] else {
        panic!("{items:?}");
    };
    assert!(text.starts_with(DEFAULT_SYSTEM), "{text}");
    assert!(text.contains(r"D:\work\alpha"), "{text}");
    assert!(text.contains("`shell.exec` runs one program"), "{text}");
    assert_eq!(items[1], user("look at localhost:7820"));

    // The workspace is read on every request.
    *root.0.lock().unwrap() = PathBuf::from(r"D:\work\beta");
    let texts = notes(&kernel).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains(r"D:\work\beta"), "{texts:?}");
    assert!(!texts[0].contains("shell.exec"), "{texts:?}");
}

#[tokio::test]
async fn an_empty_system_prompt_without_the_environment_sends_nothing() {
    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(ContextPlugin::new("context")),
            MountOptions::with_config(json!({ "system": "", "environment": false })),
        )
        .await
        .unwrap();
    assert!(notes(&kernel).await.is_empty());
}
