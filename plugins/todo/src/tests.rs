use rah_api::{
    CancellationToken, Kernel, MountOptions,
    session::{SessionError, SessionLog},
    tools::{Invocation, InvocationOutcome, ToolInvoker},
};
use rah_protocol::{RequestId, SessionInfo, SessionRecord, ToolCall, ToolCallId, ToolInput};

use super::*;

fn item(content: &str, status: Status) -> Item {
    Item {
        content: content.to_owned(),
        status,
    }
}

#[test]
fn sequence_checks_cleaned_text_and_protects_each_terminal_position() {
    let saved = [
        item("Check card", Status::Completed),
        item("Check card", Status::Cancelled),
        item("Check card", Status::Pending),
    ];
    let mut next = parse_write(json!({"todos":[
        {"content":" Check   card ", "status":"completed"},
        {"content":"Check card", "status":"cancelled"},
        {"content":"Check card", "status":"in_progress"}
    ]}))
    .unwrap()
    .todos;
    check_sequence_update(&[], &saved).unwrap();
    check_sequence_update(&saved, &next).unwrap();
    let mut finished = next.clone();
    finished[2].status = Status::Completed;
    check_sequence_update(&next, &finished).unwrap();
    next.swap(0, 1);
    assert!(check_sequence_update(&saved, &next).is_err());
    next.swap(0, 1);
    next.push(item("Extra card", Status::Pending));
    assert!(check_sequence_update(&saved, &next).is_err());
}

#[test]
fn current_value_preserves_literal_values_and_skips_unlabelled_text() {
    assert_eq!(current_value("Time: 12:30"), Some("12:30"));
    assert_eq!(current_value("入口：紫藤。"), Some("紫藤。"));
    assert_eq!(current_value("Code: A:B!"), Some("A:B!"));
    for item in [
        "12:30",
        "https://example.org",
        r"C:\data",
        "unlabelled",
        "Key: ",
        ": empty",
    ] {
        assert_eq!(current_value(item), None, "{item}");
    }
}

#[test]
fn answer_warning_requires_a_unique_other_value_and_one_completed_item() {
    let before = [
        item("Locker: K-418", Status::Completed),
        item("Wi-Fi: Willowmere", Status::InProgress),
        item("入口：紫藤", Status::Pending),
        item("Desk: Hawthorn", Status::Pending),
    ];
    let mut after = before.clone();
    after[1].status = Status::Completed;
    for (reply, other) in [
        ("K-418", 1),
        ("「紫藤」。", 3),
        ("入口：紫藤", 3),
        ("**Hawthorn**.", 4),
        ("Desk: Hawthorn!", 4),
    ] {
        let warning = answer_mismatch(&before, &after, reply).unwrap();
        assert!(warning.contains(&format!(
            "Item 2 was marked completed, but the reply matches item {other}"
        )));
        assert!(!warning.contains(reply));
    }
    for reply in [
        "Willowmere",
        "**Willowmere**.",
        "Wi-Fi: Willowmere",
        "The next item is Hawthorn.",
        "Unknown",
        "DONE",
        "Willowmere and Hawthorn",
        "",
    ] {
        assert_eq!(answer_mismatch(&before, &after, reply), None, "{reply}");
    }
    assert_eq!(answer_mismatch(&before, &before, "Hawthorn"), None);
    let mut multiple = after.clone();
    multiple[2].status = Status::Completed;
    assert_eq!(answer_mismatch(&before, &multiple, "Hawthorn"), None);
    let mut duplicate = before.clone();
    duplicate[0].content = "Locker: Hawthorn".into();
    after[0] = duplicate[0].clone();
    assert_eq!(answer_mismatch(&duplicate, &after, "Hawthorn"), None);
}

#[test]
fn sequence_finishes_the_active_step_before_later_pending_work() {
    let saved = [
        item("Skipped", Status::Cancelled),
        item("Started", Status::InProgress),
        item("Later", Status::Pending),
    ];
    for (index, status) in [
        (1, Status::Pending),
        (1, Status::Cancelled),
        (2, Status::InProgress),
        (2, Status::Completed),
    ] {
        let mut proposed = saved.clone();
        proposed[index].status = status;
        assert!(check_sequence_update(&saved, &proposed).is_err());
    }
    let mut proposed = saved.clone();
    proposed[1].status = Status::Completed;
    check_sequence_update(&saved, &proposed).unwrap();
    proposed[2].status = Status::InProgress;
    assert!(check_sequence_update(&saved, &proposed).is_err());
}

#[test]
fn write_input_is_checked_and_cleaned() {
    let items = parse_write(json!({ "todos": [
        { "content": "  read   the\n code ", "status": "completed" },
        { "content": "fix it", "status": "in_progress" },
        { "content": "test it", "status": "pending" },
    ]}))
    .unwrap();
    assert_eq!(
        items.todos,
        [
            item("read the code", Status::Completed),
            item("fix it", Status::InProgress),
            item("test it", Status::Pending),
        ]
    );
    assert!(parse_write(json!({ "todos": [] })).unwrap().is_empty());

    let too_many: Vec<Value> = (0..=MAX_ITEMS)
        .map(|n| json!({ "content": format!("step {n}"), "status": "pending" }))
        .collect();
    for bad in [
        json!({}),
        json!({ "todos": "a" }),
        json!({ "todos": [], "extra": 1 }),
        json!({ "todos": [{ "content": "a", "status": "done" }] }),
        json!({ "todos": [{ "content": "a", "status": "pending", "id": 1 }] }),
        json!({ "todos": [{ "content": " \n ", "status": "pending" }] }),
        json!({ "todos": [{ "content": "x".repeat(MAX_ITEM_CHARS + 1), "status": "pending" }] }),
        json!({ "todos": too_many }),
        json!({ "todos": [], "goal": "  " }),
        json!({ "todos": [], "decisions": [""] }),
        json!({ "todos": [], "decisions": vec!["x"; MAX_DECISIONS + 1] }),
        json!({ "todos": [], "decisions": ["x".repeat(MAX_ITEM_CHARS + 1)] }),
    ] {
        assert!(parse_write(bad.clone()).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn current_decisions_replace_old_values_and_cancellations_do_not_count_as_work() {
    let kernel = Kernel::new();
    mount_todo(&kernel).await;
    let id = SessionId::new();
    for value in ["old", "new"] {
        let state = json!({
            "goal":"  Finish\nthe cards ",
            "decisions":[format!("Use  {value}")],
            "todos":[{"content":"first","status":"completed"},
                {"content":"second","status":"cancelled"},
                {"content":"third","status":"pending"}]
        });
        assert!(!invoke(&kernel, &id, WRITE_TOOL, state).await.is_error);
    }
    let read = invoke(&kernel, &id, READ_TOOL, json!({})).await;
    assert_eq!(
        output_text(&read),
        "To-do list (1 of 2 completed, 1 cancelled):\n[goal] Finish the cards\n[decision] Use new\n[x] first\n[cancelled] second\n[ ] third"
    );
    assert_eq!(
        render(&kernel, Some(&id)).await.nodes[1],
        Node::List {
            items: output_text(&read)
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect(),
        }
    );
    invoke(&kernel, &id, WRITE_TOOL, json!({"todos":[]})).await;
    assert_eq!(
        output_text(&invoke(&kernel, &id, READ_TOOL, json!({})).await),
        "To-do list: the list is empty."
    );
    kernel.shutdown().await.unwrap();
}

#[test]
fn go_on_is_a_standalone_continuation() {
    for input in [
        " Go On! ",
        "Please go on.",
        "PLEASE CONTINUE!",
        "請繼續。",
        "请继续",
    ] {
        assert!(is_continuation(input));
    }
    for input in [
        "go on?",
        "go on with another task",
        "don't go on",
        "go online",
    ] {
        assert!(!is_continuation(input));
    }
}

#[test]
fn finished_pair_only_quotes_simple_completed_items() {
    assert_eq!(
        finished_pair("In order. Gate: A-7 is DONE. Wait for next."),
        Some("Gate: A-7")
    );
    assert_eq!(finished_pair("入口：南門已完成。"), Some("入口：南門"));
    for text in [
        "Gate: A-7 is pending.",
        "Gate: A-7 is done?",
        "Gate: A-7, Desk: B is done.",
        "Desk: B: C is done.",
        "Work is done.",
    ] {
        assert_eq!(finished_pair(text), None);
    }
}

#[tokio::test]
async fn planning_reminder_requires_an_explicit_final_wait_instruction() {
    let kernel = Kernel::new();
    mount_todo(&kernel).await;
    let tools = ToolInvoker::new(kernel.handle()).definitions();
    for (input, wait) in [
        ("Set up the list. Wait for next.", true),
        (
            "Change Entrance to Foxglove on the list. Please wait for my next command!",
            true,
        ),
        ("先更新清單。請等待下一步。", true),
        ("按顺序记录。等我说下一步！", true),
        ("Run the build. Wait for next.", false),
        ("Don't wait for next.", false),
        ("Should I wait for next?", false),
        ("Wait for next. Actually, start now.", false),
        ("next", false),
        ("下一步", false),
    ] {
        for enabled in [true, false] {
            let mut request = ModelRequest {
                tools: tools.clone(),
                items: vec![ContextItem::User { text: input.into() }],
                ..Default::default()
            };
            remind_on_resume(&mut request, enabled);
            let ContextItem::User { text } = &request.items[0] else {
                unreachable!()
            };
            assert_eq!(text.ends_with(WAIT_FOR_NEXT), wait && enabled, "{input}");
            assert!(text.starts_with(input));
        }
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_needs_a_nonempty_successful_write_and_an_offered_reader() {
    let kernel = Kernel::new();
    mount_todo(&kernel).await;
    let tools = ToolInvoker::new(kernel.handle()).definitions();
    let mut request = ModelRequest {
        tools,
        ..Default::default()
    };
    let user = |text: &str| ContextItem::User { text: text.into() };
    let write = |arguments| ContextItem::ToolCall {
        call_id: "a".into(),
        name: ToolName::new(WRITE_TOOL),
        arguments,
    };
    let result = |is_error| ContextItem::ToolResult {
        call_id: "a".into(),
        output: ToolOutput {
            content: vec![],
            is_error,
        },
    };
    let state = json!({"goal":"private goal","todos":[]});
    request.items = vec![
        user("plan"),
        write(state.clone()),
        result(false),
        user("繼續"),
    ];
    let mut shaped = request.clone();
    remind_on_resume(&mut shaped, false);
    assert_eq!(shaped.items[3], user(&format!("繼續{RESUME}]")));
    assert_eq!(&shaped.items[..3], &request.items[..3]);
    let mut edit = request.clone();
    edit.items[1] = write(
        json!({"todos":[{"content":"Entrance: Hawthorn","status":"pending"},
        {"content":"Parking: Maple","status":"pending"}]}),
    );
    for (prompt, enabled, remind) in [
        ("Change Entrance to Foxglove.", true, true),
        ("取消 Parking", true, true),
        ("Change Entrance to Foxglove.", false, false),
        ("Don't change Entrance.", true, false),
        ("Change the stylesheet.", true, false),
    ] {
        edit.items[3] = user(prompt);
        let mut shaped = edit.clone();
        remind_on_resume(&mut shaped, enabled);
        let ContextItem::User { text } = &shaped.items[3] else {
            unreachable!()
        };
        assert_eq!(text.contains("The list has 2 items"), remind);
        assert!(!text.contains("Hawthorn"));
    }
    edit.items[3] = user("Change Entrance to Foxglove.");
    for error in [false, true] {
        let mut attempted = edit.clone();
        attempted
            .items
            .extend([write(state.clone()), result(error)]);
        let original = attempted.clone();
        remind_on_resume(&mut attempted, true);
        assert_eq!(attempted, original);
    }
    for suffix in [
        vec![user("continue writing")],
        vec![write(state.clone()), result(true), user("next")],
        vec![write(state.clone()), user("next")],
        vec![
            write(state.clone()),
            user("other"),
            result(false),
            user("next"),
        ],
        vec![
            write(state.clone()),
            result(false),
            user("clear"),
            write(json!({"todos":[]})),
            result(false),
            user("next"),
        ],
        vec![
            write(state.clone()),
            result(false),
            user("next"),
            ContextItem::UserGuidance {
                text: "stop".into(),
            },
        ],
    ] {
        let mut other = request.clone();
        other.items = suffix;
        let original = other.clone();
        remind_on_resume(&mut other, true);
        assert_eq!(other, original);
    }
    request.tools.clear();
    remind_on_resume(&mut request, true);
    assert_eq!(request.items[3], user("繼續"));
    kernel.shutdown().await.unwrap();
}

/// A fixed log for one session; other sessions are not found.
struct Sessions(SessionId, Vec<SessionEntry>);

#[async_trait]
impl SessionLog for Sessions {
    async fn create(&self) -> Result<SessionInfo, SessionError> {
        unreachable!()
    }

    async fn append(&self, _: &SessionId, _: SessionEntry) -> Result<u64, SessionError> {
        unreachable!()
    }

    async fn read(&self, session: &SessionId) -> Result<Vec<SessionRecord>, SessionError> {
        if *session != self.0 {
            return Err(SessionError::NotFound(session.clone()));
        }
        Ok(self
            .1
            .iter()
            .zip(1..)
            .map(|(entry, seq)| SessionRecord {
                seq,
                entry: entry.clone(),
            })
            .collect())
    }

    async fn fork(&self, _: &SessionId, _: u64) -> Result<SessionInfo, SessionError> {
        unreachable!()
    }

    async fn list(&self) -> Result<Vec<SessionInfo>, SessionError> {
        Ok(Vec::new())
    }
}

struct SessionPlugin(PluginManifest, Arc<Sessions>);

#[async_trait]
impl Plugin for SessionPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        scope.provide(SESSION, self.1.clone() as Arc<dyn SessionLog>)?;
        Ok(())
    }
}

async fn mount_todo(kernel: &Kernel) {
    kernel
        .mount(Arc::new(TodoPlugin::new("todo")), MountOptions::default())
        .await
        .unwrap();
}

async fn invoke(kernel: &Kernel, session: &SessionId, name: &str, input: Value) -> ToolOutput {
    invoke_outcome(kernel, session, name, input).await.output
}

async fn invoke_outcome(
    kernel: &Kernel,
    session: &SessionId,
    name: &str,
    input: Value,
) -> InvocationOutcome {
    ToolInvoker::new(kernel.handle())
        .invoke(
            Invocation {
                session: session.clone(),
                call: ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new(name),
                    input: ToolInput(input),
                },
                cancel: CancellationToken::new(),
            },
            || {},
        )
        .await
}

fn output_text(output: &ToolOutput) -> &str {
    match output.content.as_slice() {
        [ToolContent::Text(text)] => text,
        other => panic!("unexpected output {other:?}"),
    }
}

async fn render(kernel: &Kernel, session: Option<&SessionId>) -> View {
    let all = kernel.handle().get_all(UI_VIEWS);
    let (_, views) = all.iter().find(|(id, _)| id == "todo").unwrap();
    let view = views
        .render(
            VIEW,
            &ViewContext {
                session: session.cloned(),
            },
        )
        .await
        .unwrap();
    assert!(view.check().is_ok());
    view
}

#[tokio::test]
async fn the_model_writes_and_reads_a_list_the_view_shows() {
    let kernel = Kernel::new();
    mount_todo(&kernel).await;
    let names: Vec<_> = ToolInvoker::new(kernel.handle())
        .definitions()
        .into_iter()
        .map(|definition| (definition.name.as_str().to_owned(), definition.permission))
        .collect();
    assert_eq!(
        names,
        [
            (WRITE_TOOL.to_owned(), PermissionLevel::None),
            (READ_TOOL.to_owned(), PermissionLevel::None),
        ]
    );
    let changed = Arc::new(Mutex::new(Vec::new()));
    let _subscription = {
        let changed = changed.clone();
        kernel
            .handle()
            .subscribe(move |event: &UiChanged| changed.lock().unwrap().push(event.clone()))
    };

    let session = SessionId::new();
    let other = SessionId::new();
    let output = invoke(
        &kernel,
        &session,
        WRITE_TOOL,
        json!({ "todos": [
            { "content": "read", "status": "completed" },
            { "content": "fix", "status": "in_progress" },
        ]}),
    )
    .await;
    assert!(!output.is_error);
    assert_eq!(
        output_text(&output),
        "To-do list updated (1 of 2 completed):\n[x] read\n[>] fix"
    );
    assert_eq!(
        *changed.lock().unwrap(),
        [UiChanged {
            instance: "todo".into(),
            view: VIEW.into(),
        }]
    );

    let read = invoke(&kernel, &session, READ_TOOL, json!({})).await;
    assert_eq!(
        output_text(&read),
        "To-do list (1 of 2 completed):\n[x] read\n[>] fix"
    );
    let empty = invoke(&kernel, &other, READ_TOOL, json!({})).await;
    assert_eq!(output_text(&empty), "To-do list: the list is empty.");

    assert_eq!(
        render(&kernel, Some(&session)).await.nodes,
        [
            Node::Text {
                text: "1 of 2 completed.".into(),
            },
            Node::List {
                items: vec!["[x] read".into(), "[>] fix".into()],
            },
        ]
    );
    assert!(matches!(
        render(&kernel, Some(&other)).await.nodes.as_slice(),
        [Node::Text { text }] if text.starts_with("No to-do items")
    ));
    assert!(matches!(
        render(&kernel, None).await.nodes.as_slice(),
        [Node::Text { text }] if text.starts_with("Open a session")
    ));

    // A refused write changes nothing.
    let refused = invoke(
        &kernel,
        &session,
        WRITE_TOOL,
        json!({ "todos": [{ "content": "", "status": "pending" }] }),
    )
    .await;
    assert!(refused.is_error);
    let read = invoke(&kernel, &session, READ_TOOL, json!({})).await;
    assert!(output_text(&read).contains("[>] fix"));
    assert_eq!(changed.lock().unwrap().len(), 1);

    // An empty list clears it.
    let cleared = invoke(&kernel, &session, WRITE_TOOL, json!({ "todos": [] })).await;
    assert_eq!(
        output_text(&cleared),
        "To-do list updated: the list is empty."
    );
}

#[tokio::test]
async fn unknown_views_are_refused() {
    let kernel = Kernel::new();
    mount_todo(&kernel).await;
    let all = kernel.handle().get_all(UI_VIEWS);
    let (_, views) = &all[0];
    assert_eq!(views.views(), [ViewSpec::new(VIEW, "To-do")]);
    assert_eq!(
        views.render("other", &ViewContext::default()).await,
        Err(UiError::UnknownView("other".into()))
    );
}

fn write_call(turn: &RequestId, call_id: &str, content: &str) -> SessionEntry {
    SessionEntry::ToolCall {
        continues_batch: false,
        turn: turn.clone(),
        call_id: call_id.to_owned(),
        tool_call_id: ToolCallId::new(),
        name: ToolName::new(WRITE_TOOL),
        arguments: json!({ "todos": [{ "content": content, "status": "pending" }] }),
    }
}

fn result(turn: &RequestId, call_id: &str, is_error: bool, effect: ToolEffect) -> SessionEntry {
    SessionEntry::ToolResult {
        turn: turn.clone(),
        call_id: call_id.to_owned(),
        output: ToolOutput {
            content: Vec::new(),
            is_error,
        },
        effect,
    }
}

#[test]
fn rejected_progress_requires_a_matching_answer_and_completed_turn() {
    let seed = RequestId::new();
    let turn = RequestId::new();
    let replay = |reply: &str, failed: bool, tail: Vec<SessionEntry>| {
        let mut entries = vec![
            write_call(&seed, "a", "Badge: Saffron"),
            result(&seed, "a", false, ToolEffect::None),
            SessionEntry::TurnStarted {
                turn: turn.clone(),
                input: "next".into(),
            },
            write_call(&turn, "a", "Renamed badge"),
            result(&turn, "a", true, ToolEffect::None),
            SessionEntry::AssistantMessage {
                turn: turn.clone(),
                text: reply.into(),
            },
        ];
        entries.push(if failed {
            SessionEntry::TurnFailed {
                turn: turn.clone(),
                message: "cancelled".into(),
            }
        } else {
            SessionEntry::TurnCompleted { turn: turn.clone() }
        });
        let records = entries
            .into_iter()
            .chain(tail)
            .enumerate()
            .map(|(i, entry)| SessionRecord {
                seq: i as u64 + 1,
                entry,
            });
        Lists::replay(records, false, true)
    };
    assert!(!replay("Saffron", true, vec![]).unsaved_answer);
    for reply in [
        "",
        "Norcott",
        "Progress was not saved.",
        "Please check Saffron.",
    ] {
        assert!(!replay(reply, false, vec![]).unsaved_answer, "{reply}");
    }
    for reply in ["Badge: Saffron", "**Saffron**.", "Saffron"] {
        assert!(replay(reply, false, vec![]).unsaved_answer, "{reply}");
    }
    let edit = RequestId::new();
    let save = |status: &str| {
        let mut call = write_call(&edit, "a", "Badge: Saffron");
        if let SessionEntry::ToolCall { arguments, .. } = &mut call {
            arguments["todos"][0]["status"] = json!(status);
            arguments["todos"]
                .as_array_mut()
                .unwrap()
                .push(json!({"content":"Shuttle: Norcott","status":"pending"}));
        }
        vec![
            SessionEntry::TurnStarted {
                turn: edit.clone(),
                input: "Update the plan".into(),
            },
            call,
            result(&edit, "a", false, ToolEffect::None),
            SessionEntry::TurnCompleted { turn: edit.clone() },
        ]
    };
    assert!(replay("Saffron", false, save("pending")).unsaved_answer);
    let completed = replay("Saffron", false, save("completed"));
    assert!(!completed.unsaved_answer);
    assert_eq!(completed.state.todos[0].status, Status::Completed);
}

#[test]
fn missed_edits_require_the_requested_values_and_cancellation() {
    let mut saved = TaskState {
        todos: vec![
            item("Entrance: Hawthorn", Status::Pending),
            item("Parking: Maple", Status::Pending),
            item("Badge: Saffron", Status::Pending),
        ],
        ..Default::default()
    };
    let mut edits = correction::Edits::for_request(
        "Change Entrance again to Foxglove and cancel Parking. Keep all cards in order.",
        &saved,
    )
    .unwrap();
    for (index, change, unresolved) in [
        (2, item("Badge: Blue", Status::Pending), true),
        (0, item("Entrance: Juniper", Status::Pending), true),
        (1, item("Parking: Maple", Status::Completed), true),
        (1, item("Parking: Maple", Status::Cancelled), true),
        (0, item("Entrance: Foxglove", Status::Pending), false),
    ] {
        let before = saved.clone();
        saved.todos[index] = change;
        edits.saved(&before, &saved);
        assert_eq!(edits.unresolved(), unresolved);
    }
    assert!(correction::confirms("Keep the saved plan."));
    assert!(!correction::confirms("Should I keep the saved plan?"));
}

#[test]
fn only_completed_acknowledged_corrections_to_a_saved_plan_raise_a_warning() {
    let original = RequestId::new();
    let turn = RequestId::new();
    let detect = |input: &str,
                  reply: &str,
                  write: Option<(&str, bool, ToolEffect)>,
                  completed: bool,
                  enabled: bool| {
        let mut entries = vec![
            write_call(&original, "a", "Entrance: Hawthorn"),
            result(&original, "a", false, ToolEffect::None),
            SessionEntry::TurnStarted {
                turn: turn.clone(),
                input: input.into(),
            },
        ];
        if let Some((content, error, effect)) = write {
            entries.push(write_call(&turn, "b", content));
            entries.push(result(&turn, "b", error, effect));
        }
        entries.push(SessionEntry::AssistantMessage {
            turn: turn.clone(),
            text: reply.into(),
        });
        entries.push(if completed {
            SessionEntry::TurnCompleted { turn: turn.clone() }
        } else {
            SessionEntry::TurnFailed {
                turn: turn.clone(),
                message: "cancelled".into(),
            }
        });
        let records = entries
            .into_iter()
            .enumerate()
            .map(|(i, entry)| SessionRecord {
                seq: i as u64 + 1,
                entry,
            });
        Lists::replay(records, false, enabled).unsaved
    };
    let edit = "Change Entrance again to Foxglove and cancel Parking.";
    for (input, reply) in [
        (edit, "**READY**"),
        ("請把 Entrance 改成 Foxglove", "已更新。"),
        ("取消待办清单中的入口", "好的"),
    ] {
        assert!(detect(input, reply, None, true, true));
    }
    for (input, reply) in [
        ("Thanks", "OK"),
        ("next", "DONE"),
        ("Update the stylesheet.", "Done."),
        ("Update the planet texture.", "Done."),
        ("Change entrances in the game.", "Done."),
        ("Did you change Entrance?", "Ready"),
        ("Don't change Entrance.", "OK"),
        (edit, "I couldn't save the change."),
        (edit, "Which entrance?"),
    ] {
        assert!(!detect(input, reply, None, true, true), "{input}");
    }
    assert!(!detect(edit, "READY", None, false, true));
    assert!(!detect(edit, "READY", None, true, false));
    for (content, error, effect, warning) in [
        ("Entrance: Hawthorn", false, ToolEffect::None, true),
        ("Entrance: Foxglove", true, ToolEffect::None, true),
        ("Entrance: Foxglove", false, ToolEffect::Uncertain, true),
        ("Entrance: Foxglove", false, ToolEffect::None, false),
    ] {
        assert_eq!(
            detect(edit, "Updated.", Some((content, error, effect)), true, true),
            warning
        );
    }
}

#[test]
fn continuation_retains_only_missing_fields_and_validates_replayed_values() {
    let saved = parse_write(json!({
        "goal":"Answer one card at a time", "decisions":["Use plain text", "Stop at DONE"],
        "todos":[{"content":"Entrance", "status":"pending"}]
    }))
    .unwrap();
    let update = |input: Value, prior: &TaskState| {
        let proposed = parse_write(input.clone()).unwrap();
        let output = staged_reply(&proposed, prior);
        parse_logged_write(input, &output).unwrap()
    };
    let revised = update(
        json!({"goal":"Answer in order", "todos":saved.todos}),
        &saved,
    );
    assert_eq!(revised.goal.as_deref(), Some("Answer in order"));
    assert_eq!(revised.decisions, saved.decisions);
    let changed = update(
        json!({"decisions":["Return JSON"], "todos":saved.todos}),
        &revised,
    );
    assert_eq!(changed.goal, revised.goal);
    assert_eq!(changed.decisions, ["Return JSON"]);
    let input = json!({"todos":saved.todos});
    assert_eq!(update(input.clone(), &changed), changed);

    // Existing logs without retention metadata preserve replacement semantics.
    let mut legacy = text("saved".into());
    legacy
        .content
        .insert(0, ToolContent::Json(json!({"todo_commit":"after_reply"})));
    let restored = parse_logged_write(input.clone(), &legacy).unwrap();
    assert!(restored.goal.is_none() && restored.decisions.is_empty());
    let mut invalid = legacy;
    invalid.content[0] = ToolContent::Json(json!({
        "todo_commit":"after_reply", "retained_goal":"x".repeat(MAX_ITEM_CHARS + 1)
    }));
    assert!(parse_logged_write(input, &invalid).is_err());
}

#[test]
fn staged_progress_needs_a_later_answer_and_a_matching_completed_turn() {
    let initial = RequestId::new();
    let turn = RequestId::new();
    let mut staged = result(&turn, "b", false, ToolEffect::None);
    if let SessionEntry::ToolResult { output, .. } = &mut staged {
        output
            .content
            .push(ToolContent::Json(json!({"todo_commit":"after_reply"})));
    }
    let message = |text: &str| SessionEntry::AssistantMessage {
        turn: turn.clone(),
        text: text.into(),
    };
    let complete = SessionEntry::TurnCompleted { turn: turn.clone() };
    let prefix = [
        write_call(&initial, "a", "original"),
        result(&initial, "a", false, ToolEffect::None),
        SessionEntry::TurnStarted {
            turn: turn.clone(),
            input: "next".into(),
        },
        message("Preparing the answer"),
        write_call(&turn, "b", "advanced"),
        staged,
    ];
    let replay = |tail: Vec<SessionEntry>| {
        let records = prefix
            .iter()
            .cloned()
            .chain(tail)
            .enumerate()
            .map(|(i, entry)| SessionRecord {
                seq: i as u64 + 1,
                entry,
            });
        Lists::from_records(records, false).todos
    };
    for tail in [
        vec![],
        vec![message("Answer")],
        vec![complete.clone()],
        vec![message("  "), complete.clone()],
        vec![
            message("Answer"),
            SessionEntry::TurnFailed {
                turn: turn.clone(),
                message: "cancelled".into(),
            },
        ],
        vec![
            message("Answer"),
            SessionEntry::TurnCompleted {
                turn: RequestId::new(),
            },
        ],
    ] {
        assert_eq!(replay(tail), [item("original", Status::Pending)]);
    }
    assert_eq!(
        replay(vec![message("Answer"), complete]),
        [item("advanced", Status::Pending)]
    );
}

#[tokio::test]
async fn an_unknown_list_is_rebuilt_from_the_session_log() {
    // The effect the invoker records for a successful write: the log holds
    // that, not an effect chosen by this test.
    let written = {
        let kernel = Kernel::new();
        mount_todo(&kernel).await;
        let outcome = invoke_outcome(
            &kernel,
            &SessionId::new(),
            WRITE_TOOL,
            json!({ "todos": [{ "content": "x", "status": "pending" }] }),
        )
        .await;
        assert!(!outcome.output.is_error);
        outcome.effect
    };
    let session = SessionId::new();
    let turn = RequestId::new();
    let later = RequestId::new();
    let log = Sessions(
        session.clone(),
        vec![
            write_call(&turn, "a", "first"),
            result(&turn, "a", false, written),
            write_call(&turn, "b", "kept"),
            result(&turn, "b", false, written),
            // Failed, uncertain and unanswered writes do not count.
            write_call(&turn, "c", "failed"),
            result(&turn, "c", true, written),
            write_call(&turn, "d", "uncertain"),
            result(&turn, "d", false, ToolEffect::Uncertain),
            write_call(&turn, "e", "unanswered"),
            // A later read may reuse the provider call ID after an interruption.
            SessionEntry::ToolCall {
                continues_batch: false,
                turn: later.clone(),
                call_id: "e".into(),
                tool_call_id: ToolCallId::new(),
                name: ToolName::new(READ_TOOL),
                arguments: json!({}),
            },
            result(&later, "e", false, ToolEffect::None),
            // A result without a matching call in its own turn cannot confirm a write.
            write_call(&turn, "f", "unconfirmed"),
            result(&later, "f", false, ToolEffect::None),
        ],
    );
    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(SessionPlugin(
                PluginManifest::new("sessions", "1").provides(["session"]),
                Arc::new(log),
            )),
            MountOptions::default(),
        )
        .await
        .unwrap();
    mount_todo(&kernel).await;

    let read = invoke(&kernel, &session, READ_TOOL, json!({})).await;
    assert_eq!(
        output_text(&read),
        "To-do list (0 of 1 completed):\n[ ] kept"
    );
    // A session the log does not know has an empty list.
    let read = invoke(&kernel, &SessionId::new(), READ_TOOL, json!(null)).await;
    assert_eq!(output_text(&read), "To-do list: the list is empty.");

    // A write replaces the rebuilt list.
    invoke(
        &kernel,
        &session,
        WRITE_TOOL,
        json!({ "todos": [{ "content": "new", "status": "completed" }] }),
    )
    .await;
    assert_eq!(
        render(&kernel, Some(&session)).await.nodes[1],
        Node::List {
            items: vec!["[x] new".into()],
        }
    );
}

#[test]
fn task_maintenance_configuration_is_checked() {
    let plugin = TodoPlugin::new("todo");
    let example: Value = serde_json::from_str(TodoPlugin::CONFIG_EXAMPLE).unwrap();
    assert!(plugin.check_config(&example).is_ok());
    assert!(plugin.check_config(&Value::Null).is_ok());
    assert!(plugin.check_config(&json!({"auto_update":"true"})).is_err());
    assert!(plugin.check_config(&json!({ "x": 1 })).is_err());
}

#[tokio::test]
async fn maintenance_requires_an_offered_writer_and_preserves_input() {
    for (enabled, sequence) in [(true, false), (true, true), (false, true)] {
        let kernel = Kernel::new();
        let config = if !sequence {
            json!({})
        } else {
            json!({"auto_update": enabled, "sequence_reminder": true})
        };
        kernel
            .mount(
                Arc::new(TodoPlugin::new("todo")),
                MountOptions::with_config(config),
            )
            .await
            .unwrap();
        let handle = kernel.handle();
        let tools = ToolInvoker::new(handle.clone()).definitions();
        for writer in [false, true] {
            let request = ModelRequest {
                tools: tools
                    .iter()
                    .filter(|t| writer || t.name.as_str() != WRITE_TOOL)
                    .cloned()
                    .collect(),
                items: vec![ContextItem::User {
                    text: "We cancelled lunch".into(),
                }],
                ..Default::default()
            };
            let mut expected = request.clone();
            if enabled && writer {
                expected.items.insert(
                    0,
                    ContextItem::System {
                        text: if sequence {
                            format!("{MAINTAIN} {PLAN_SEQUENCE}")
                        } else {
                            MAINTAIN.into()
                        },
                    },
                );
            }
            let actual = handle
                .waterfall::<ModelBeforeRequest>(request)
                .await
                .unwrap();
            assert_eq!(actual, expected);
            let resumed = handle
                .waterfall::<ModelBeforeRequest>(ModelRequest {
                    tools: actual.tools,
                    items: vec![
                        ContextItem::ToolCall {
                            call_id: "saved".into(),
                            name: ToolName::new(WRITE_TOOL),
                            arguments: json!({"todos":[{"content":"Return a value","status":"pending"}]}),
                        },
                        ContextItem::ToolResult {
                            call_id: "saved".into(),
                            output: text("saved".into()),
                        },
                        ContextItem::User {
                            text: "next".into(),
                        },
                    ],
                    ..Default::default()
                })
                .await
                .unwrap();
            let Some(ContextItem::User { text }) = resumed.items.last() else {
                unreachable!()
            };
            assert!(text.contains(RESUME));
            assert_eq!(text.contains(RECORD_ANSWER), sequence && enabled && writer);
        }
        kernel.shutdown().await.unwrap();
    }
}
