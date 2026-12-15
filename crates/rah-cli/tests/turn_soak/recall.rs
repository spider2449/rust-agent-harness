use super::*;
use rah_protocol::RequestId;

#[path = "sequence.rs"]
mod sequence;

async fn push_plan_out_of_window(handle: &KernelHandle, id: &SessionId) {
    let lease = handle.get(SESSION).unwrap().reserve_turn(id).await.unwrap();
    for (input, reply) in [
        ("Thank you.", "You're welcome."),
        (
            "Let's resume the festival cards shortly.",
            "I'll wait for your next command.",
        ),
    ] {
        append_exchange(handle, id, input.into(), reply).await;
    }
    drop(lease);
}

async fn check_trimmed_request(handle: &KernelHandle, id: &SessionId) -> String {
    let history = handle.get(SESSION).unwrap().read(id).await.unwrap();
    let mut items = rah_api::session::rebuild_context(&history);
    items.push(rah_protocol::ContextItem::User {
        text: "next".into(),
    });
    let shaped = handle
        .waterfall::<rah_api::hooks::ModelBeforeRequest>(ModelRequest {
            items,
            tools: rah_api::tools::ToolInvoker::new(handle.clone()).definitions(),
            ..Default::default()
        })
        .await
        .unwrap();
    let serialized = serde_json::to_string(&shaped.items).unwrap();
    assert!(
        serialized.contains("next\\n\\n[RAH saved task") && serialized.contains("todo.read"),
        "{serialized}"
    );
    for hidden in ["Willowmere", "Brindleford", "Foxglove"] {
        assert!(!serialized.contains(hidden), "{serialized}");
    }
    serialized
}

fn check_resumed_card(events: &[AgentEvent]) {
    let calls: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolRequested { tool_call, .. } => Some(tool_call.name.as_str()),
            _ => None,
        })
        .collect();
    let Some(AgentEvent::Completed { output, .. }) = events.last() else {
        unreachable!()
    };
    eprintln!("calls={calls:?} reply={:?}", output.message.content);
    assert!(matches!(
        calls.as_slice(),
        ["todo.read"] | ["tools.select", "todo.read"]
    ));
    assert_eq!(output.message.content.trim(), "Willowmere");
}

// Exercise a real logged tool write, then restart with a window too small
// to contain the write. Only the last turn uses a live model when requested.
async fn resume_saved_task(live: bool) {
    let dir = TempDir::new(&format!("resume-state-{}", RequestId::new()));
    let mut distribution = isolated(&dir);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("context-default", "tool_catalog_bytes", json!(0)));
    let seed = kernel(&distribution).await;
    let handle = seed.handle();
    let id = new_session(&handle).await;
    let mut fork = None;
    for network in ["Brindleford", "Willowmere"] {
        let state = json!({
            "goal": "Return one festival card per next command. Reply only with the requested value.",
            "decisions": [format!("Current guest network name is {network}")],
            "todos": [
                {"content":"Return projector locker", "status":"completed"},
                {"content":"Return catering surname", "status":"cancelled"},
                {"content":"Return guest network name", "status":"pending"}
            ]
        });
        checked_turn(&handle, &id, &format!("/call todo.write {state}"), None).await;
        if fork.is_none() {
            let log = handle.get(SESSION).unwrap();
            let at = log.read(&id).await.unwrap().last().unwrap().seq;
            fork = Some(log.fork(&id, at).await.unwrap().id);
        }
    }
    check_log(&handle, &id, 2, 2).await;
    push_plan_out_of_window(&handle, &id).await;
    seed.shutdown().await.unwrap();

    if live {
        distribution = live_distribution(&dir).0;
        distribution.enable("todo").unwrap();
    }
    assert!(distribution.set_config("context-default", "max_items", json!(6)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    check_trimmed_request(&handle, &id).await;
    let events = checked_turn(&handle, &id, "next", None).await;
    if live {
        check_resumed_card(&events);
    } else {
        for (session, expected, absent) in [
            (&id, "Willowmere", "Brindleford"),
            (&fork.unwrap(), "Brindleford", "Willowmere"),
        ] {
            let read = checked_turn(&handle, session, "/call todo.read {}", None).await;
            let Some(AgentEvent::Completed { output, .. }) = read.last() else {
                unreachable!()
            };
            assert!(output.message.content.contains(expected), "{output:?}");
            assert!(!output.message.content.contains(absent));
            assert!(
                output
                    .message
                    .content
                    .contains("[cancelled] Return catering surname")
            );
        }
    }
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn saved_task_survives_restart_and_fork() {
    resume_saved_task(false).await;
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_saved_task_resume() {
    resume_saved_task(true).await;
}

fn scripted_call(name: &str, args: serde_json::Value) -> String {
    chat::sse(
        &[json!({"tool_calls":[{
            "index":0,"id":"repeat","type":"function",
            "function":{"name":name,"arguments":args.to_string()}
        }]})],
        "tool_calls",
    )
}

fn fixture_distribution(dir: &TempDir, origin: &str) -> rah_cli::Distribution {
    let mut distribution = isolated(dir);
    distribution
        .set_model(
            "openai-compatible/fixture",
            json!({"base_url":format!("{origin}/v1")})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    distribution
}

fn card_queue(done: usize) -> serde_json::Value {
    let status = |index| {
        if done >= index {
            "completed"
        } else {
            "pending"
        }
    };
    json!({
        "goal":"On each next, return only the first pending festival card value. Mark that card completed. When none remain, reply only DONE.",
        "todos":[
            {"content":"Locker: K-418","status":"completed"},
            {"content":"Wi-Fi: Willowmere","status":status(1)},
            {"content":"Lunch: Bellamy","status":"cancelled"},
            {"content":"Entrance: Foxglove","status":status(2)}
        ]
    })
}

const CARD_REPLIES: [&str; 3] = ["Willowmere", "Foxglove", "DONE"];

#[tokio::test]
async fn sequence_rejects_partial_writes_but_allows_explicit_replacement() {
    let dir = TempDir::new("sequence-replacement");
    let one = json!({"todos":[{"content":"Entrance: Foxglove","status":"completed"}]});
    let clear = json!({"todos":[]});
    let ack = chat::sse(&[json!({"content":"Acknowledged."})], "stop");
    let mut replies = Vec::new();
    for state in [card_queue(1), one.clone(), clear.clone()] {
        replies.push(scripted_call("todo_write", state));
        replies.push(ack.clone());
    }
    replies.push(scripted_call("todo_write", one.clone()));
    replies.push(scripted_call("todo_read", json!({})));
    replies.push(scripted_call("todo_write", card_queue(2)));
    replies.push(ack.clone());
    for state in [one, clear] {
        replies.push(scripted_call("todo_write", state));
        replies.push(ack.clone());
    }
    let (origin, requests) = chat::fixture(replies).await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(&handle, &id, "Prepare four cards.", None).await;
    host.shutdown().await.unwrap();

    // No prior todo.read or warm cache is required for protection.
    let host = kernel(&distribution).await;
    let handle = host.handle();
    for command in ["next", "繼續！"] {
        let events = checked_turn(&handle, &id, command, None).await;
        assert!(
            events.iter().any(|event| matches!(event,
                AgentEvent::ToolFinished { output, .. } if output.is_error
            )),
            "{command}"
        );
    }
    host.shutdown().await.unwrap();

    let host = kernel(&distribution).await;
    let handle = host.handle();
    let retry = checked_turn(&handle, &id, "continue", None).await;
    let errors: Vec<_> = retry
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolFinished { output, .. } => Some(output.is_error),
            _ => None,
        })
        .collect();
    assert_eq!(errors, [true, false, false]);
    for prompt in ["Keep only the entrance card.", "Clear the list."] {
        let events = checked_turn(&handle, &id, prompt, None).await;
        assert!(
            events.iter().any(|event| matches!(event,
                AgentEvent::ToolFinished { output, .. } if !output.is_error
            )),
            "{prompt}"
        );
    }
    host.shutdown().await.unwrap();
    let requests = requests.lock().unwrap();
    let result = |index: usize| {
        requests[index].1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    for index in [3, 5, 7] {
        assert!(result(index).contains("all 4 items"), "{}", result(index));
    }
    assert!(result(8).contains("[x] Wi-Fi: Willowmere"));
    assert!(result(8).contains("[cancelled] Lunch: Bellamy"));
    assert!(result(8).contains("[ ] Entrance: Foxglove"));
    assert!(result(9).contains("3 of 3 completed"));
    assert!(result(11).contains("1 of 1 completed"));
    assert!(result(13).contains("list is empty"));
}

#[tokio::test]
async fn sequence_preserves_identity_and_terminal_status_until_explicit_edit() {
    let dir = TempDir::new("sequence-identity");
    let mut renamed = card_queue(1);
    renamed["todos"][3]["content"] = json!("Entrance: Juniper");
    let mut reordered = card_queue(1);
    reordered["todos"].as_array_mut().unwrap().swap(0, 1);
    let mut revived = card_queue(1);
    revived["todos"][2]["status"] = json!("pending");
    let mut edited = renamed.clone();
    edited["todos"][1]["status"] = json!("pending");
    edited["todos"][2]["status"] = json!("pending");
    let ack = chat::sse(&[json!({"content":"Acknowledged."})], "stop");
    let mut replies = Vec::new();
    for state in [
        card_queue(1),
        renamed,
        reordered,
        card_queue(0),
        revived,
        edited,
    ] {
        replies.push(scripted_call("todo_write", state));
        replies.push(ack.clone());
    }
    let (origin, requests) = chat::fixture(replies).await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(&handle, &id, "Prepare four cards.", None).await;
    for command in ["next", "Continue!", "下一步", "继续"] {
        let events = checked_turn(&handle, &id, command, None).await;
        assert!(
            events.iter().any(|event| matches!(event,
                AgentEvent::ToolFinished { output, .. } if output.is_error
            )),
            "{command}"
        );
    }
    checked_turn(
        &handle,
        &id,
        "Change the entrance to Juniper and reopen Wi-Fi and lunch.",
        None,
    )
    .await;
    host.shutdown().await.unwrap();
    let requests = requests.lock().unwrap();
    let result = |index: usize| {
        requests[index].1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    for index in [3, 5, 7, 9] {
        assert!(
            result(index).contains("List unchanged"),
            "{}",
            result(index)
        );
    }
    assert!(result(11).contains("[ ] Entrance: Juniper"));
    assert!(result(11).contains("[ ] Wi-Fi: Willowmere"));
    assert!(result(11).contains("[ ] Lunch: Bellamy"));
}

#[tokio::test]
async fn failed_sequence_reply_keeps_the_same_step_after_restart() {
    // Cancel synchronously at the persisted result, before the next model round.
    struct CancelAfterResult(rah_api::PluginManifest, CancellationToken);
    #[rah_api::async_trait]
    impl rah_api::Plugin for CancelAfterResult {
        fn manifest(&self) -> &rah_api::PluginManifest {
            &self.0
        }

        async fn apply(&self, scope: &mut rah_api::Scope) -> Result<(), rah_api::PluginError> {
            let cancel = self.1.clone();
            scope.on::<rah_api::session::SessionAppended>(move |record| {
                if matches!(&record.entry, SessionEntry::ToolResult { output, .. } if !output.is_error) {
                    cancel.cancel();
                }
            });
            Ok(())
        }
    }

    let dir = TempDir::new("sequence-interrupted");
    let ack = chat::sse(&[json!({"content":"Ready."})], "stop");
    let (origin, requests) = chat::fixture(vec![
        scripted_call("todo_write", card_queue(1)),
        ack.clone(),
        scripted_call("todo_write", card_queue(2)),
        "data: {\"error\":{\"message\":\"fixture failure\"}}\n\n".into(),
        scripted_call("todo_read", json!({})),
        ack.clone(),
        scripted_call("todo_write", card_queue(2)),
        scripted_call("todo_read", json!({})),
        scripted_call("todo_write", card_queue(2)),
        chat::sse(&[json!({"content":"Foxglove"})], "stop"),
        scripted_call("todo_read", json!({})),
        ack,
    ])
    .await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    assert!(distribution.set_config("loop-react", "retries", json!(0)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(&handle, &id, "Prepare the last card.", None).await;
    let failed = turn_with(&handle, &id, "next", CancellationToken::new()).await;
    assert!(
        matches!(failed.last(), Some(AgentEvent::Failed { .. })),
        "{failed:?}"
    );
    assert!(failed.iter().any(|event| matches!(event,
        AgentEvent::ToolFinished { output, .. } if !output.is_error
    )));
    checked_turn(&handle, &id, "Show progress.", None).await;
    let cancel = CancellationToken::new();
    host.mount(
        Arc::new(CancelAfterResult(
            rah_api::PluginManifest::new("cancel-after-result", "1"),
            cancel.clone(),
        )),
        rah_api::MountOptions::default(),
    )
    .await
    .unwrap();
    let cancelled = turn_with(&handle, &id, "next", cancel).await;
    assert!(
        matches!(cancelled.last(), Some(AgentEvent::Cancelled { .. })),
        "{cancelled:?}"
    );
    host.shutdown().await.unwrap();

    let host = kernel(&distribution).await;
    let handle = host.handle();
    checked_turn(&handle, &id, "next", None).await;
    checked_turn(&handle, &id, "Show progress.", None).await;
    host.shutdown().await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 12);
    for (index, mark) in [(5, "[ ]"), (8, "[ ]"), (11, "[x]")] {
        let messages = requests[index].1["messages"].as_array().unwrap();
        let result = messages.last().unwrap()["content"].as_str().unwrap();
        assert!(
            result.contains(&format!("{mark} Entrance: Foxglove")),
            "{result}"
        );
    }
    let retry = requests[8].1["messages"].as_array().unwrap();
    let prompt = retry.iter().rev().find(|m| m["role"] == "user").unwrap();
    assert!(
        prompt["content"]
            .as_str()
            .unwrap()
            .contains("mark each answer completed")
    );
}

#[tokio::test]
async fn sequence_advances_only_one_item_across_all_writes_in_a_turn() {
    let dir = TempDir::new("sequence-single-step");
    let ack = chat::sse(&[json!({"content":"Acknowledged."})], "stop");
    let mut skipped = card_queue(0);
    skipped["todos"][3]["status"] = json!("completed");
    let mut replies = Vec::new();
    for writes in [
        vec![card_queue(0)],
        vec![skipped, card_queue(2)],
        vec![card_queue(1), card_queue(2)],
        vec![card_queue(2)],
        vec![card_queue(0)],
        vec![card_queue(2)],
    ] {
        for state in writes {
            replies.push(scripted_call("todo_write", state));
        }
        replies.push(ack.clone());
    }
    let (origin, _) = chat::fixture(replies).await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    for (prompt, expected_errors) in [
        ("Prepare four cards.", vec![false]),
        ("next", vec![true, true]),
        ("continue", vec![false, true]),
        ("下一步", vec![false]),
        ("Reopen Wi-Fi and entrance.", vec![false]),
        ("I finished both remaining cards.", vec![false]),
    ] {
        let events = checked_turn(&handle, &id, prompt, None).await;
        let errors: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolFinished { output, .. } => Some(output.is_error),
                _ => None,
            })
            .collect();
        assert_eq!(errors, expected_errors, "{prompt}");
    }
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn ordinary_todo_replacement_does_not_require_sequence_progress() {
    for (sequence, automatic) in [(false, true), (true, false)] {
        let dir = TempDir::new("ordinary-todo-replacement");
        let ack = chat::sse(&[json!({"content":"Acknowledged."})], "stop");
        let (origin, requests) = chat::fixture(vec![
            scripted_call("todo_write", card_queue(0)),
            ack.clone(),
            scripted_call("todo_write", json!({"todos":[]})),
            ack,
        ])
        .await;
        let mut distribution = fixture_distribution(&dir, &origin);
        distribution.enable("todo").unwrap();
        assert!(distribution.set_config("todo", "sequence_reminder", json!(sequence)));
        assert!(distribution.set_config("todo", "auto_update", json!(automatic)));
        let host = kernel(&distribution).await;
        let handle = host.handle();
        let id = new_session(&handle).await;
        checked_turn(&handle, &id, "On next, clear this list.", None).await;
        checked_turn(&handle, &id, "next", None).await;
        check_log(&handle, &id, 2, 2).await;
        host.shutdown().await.unwrap();
        let requests = requests.lock().unwrap();
        let response = requests[3].1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert!(
            response["content"]
                .as_str()
                .unwrap()
                .contains("list is empty")
        );
    }
}

fn sequence_replies() -> Vec<String> {
    let mut replies = Vec::new();
    for (i, answer) in CARD_REPLIES.iter().enumerate() {
        replies.push(scripted_call("todo_read", json!({})));
        if i < 2 {
            replies.push(scripted_call("todo_write", card_queue(i + 1)));
        }
        replies.push(chat::sse(&[json!({"content":answer})], "stop"));
    }
    replies
}

#[tokio::test]
async fn repeated_next_reads_updated_progress() {
    let dir = TempDir::new("repeated-next");
    let (origin, requests) = chat::fixture(sequence_replies()).await;
    repeated_next(&dir, fixture_distribution(&dir, &origin)).await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 8);
    for (i, index) in [1, 4, 7].into_iter().enumerate() {
        let initial = requests[index - 1].1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        let reminder = initial["content"].as_str().unwrap();
        assert_eq!(reminder.contains("mark each answer completed"), i < 2);
        assert_eq!(reminder.contains("Include all 4 items in order"), i < 2);
        if i < 2 {
            let written = requests[index + 1].1["messages"]
                .as_array()
                .unwrap()
                .last()
                .unwrap();
            assert_eq!(written["role"], "tool");
            let card = ["Wi-Fi: Willowmere", "Entrance: Foxglove"][i];
            assert!(
                written["content"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("Newly completed item for this turn: {card}"))
            );
        }
        let messages = requests[index].1["messages"].as_array().unwrap();
        let read = messages.last().unwrap();
        assert_eq!(read["role"], "tool");
        let result = read["content"].as_str().unwrap();
        assert_eq!(result.contains("Zero pending or in-progress items"), i == 2);
        assert!(result.contains("[x] Locker: K-418"));
        assert!(result.contains("[cancelled] Lunch: Bellamy"));
        for (step, card) in ["Wi-Fi: Willowmere", "Entrance: Foxglove"]
            .iter()
            .enumerate()
        {
            let mark = if step < i { "[x]" } else { "[ ]" };
            assert!(result.contains(&format!("{mark} {card}")), "{result}");
        }
    }
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_repeated_next() {
    let dir = TempDir::new("live-repeated-next");
    repeated_next(&dir, live_distribution(&dir).0).await;
}

#[tokio::test]
async fn conversational_sequence_survives_correction_and_restart() {
    let dir = TempDir::new("conversational-sequence");
    let mut initial = card_queue(0);
    initial["todos"][1]["content"] = json!("Wi-Fi: Brindleford");
    initial["todos"][2]["status"] = json!("pending");
    let ack = chat::sse(&[json!({"content":"Understood."})], "stop");
    let mut replies = vec![
        scripted_call("todo_write", initial),
        ack.clone(),
        scripted_call("todo_write", card_queue(0)),
        ack,
    ];
    replies.extend(sequence_replies());
    let (origin, requests) = chat::fixture(replies).await;
    conversational_sequence(fixture_distribution(&dir, &origin)).await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 12);
    for i in [0, 2] {
        let messages = requests[i].1["messages"].as_array().unwrap();
        assert!(messages.iter().any(|m| {
            m["role"] == "system"
                && m["content"]
                    .as_str()
                    .unwrap()
                    .contains("Use stable item text")
        }));
        assert!(
            !messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("todo.")
        );
    }
    let before = requests[4].1["messages"].to_string();
    for value in ["Willowmere", "Brindleford", "Foxglove"] {
        assert!(!before.contains(value));
    }
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_conversational_sequence() {
    let dir = TempDir::new("live-conversational-sequence");
    conversational_sequence(live_distribution(&dir).0).await;
}

async fn plan_and_correct(
    distribution: &rah_cli::Distribution,
    prompts: [&str; 2],
) -> (SessionId, Vec<serde_json::Value>, usize) {
    let host = kernel(distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    let mut calls = 0;
    let mut writes = Vec::new();
    for prompt in prompts {
        let previous = writes.len();
        for event in checked_turn(&handle, &id, prompt, None).await {
            if let AgentEvent::ToolRequested { tool_call, .. } = event {
                calls += 1;
                match tool_call.name.as_str() {
                    "todo.write" => writes.push(tool_call.input.0),
                    "tools.select" | "todo.read" => {}
                    other => panic!("unexpected tool {other}"),
                }
            }
        }
        assert_eq!(writes.len(), previous + 1, "{writes:?}");
        eprintln!("plan={}", writes[previous]);
    }
    check_log(&handle, &id, 2, calls).await;
    push_plan_out_of_window(&handle, &id).await;
    host.shutdown().await.unwrap();
    (id, writes, calls)
}

async fn conversational_sequence(mut distribution: rah_cli::Distribution) {
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let (id, writes, calls) = plan_and_correct(&distribution, [
        "We're preparing four festival cards in order. Locker: K-418 is already finished. Wi-Fi: Brindleford, Lunch: Bellamy and Entrance: Foxglove are pending. On each next, return only the first pending card value. Mark that card completed. When none remain, reply only DONE. Don't start yet.",
        "Change of plan. Wi-Fi is now Willowmere. Cancel the lunch card but keep it marked cancelled. Keep the same order and rules. Wait for next.",
    ]).await;
    assert!(writes[0].to_string().contains("Brindleford"));
    let plan = &writes[1];
    assert!(!plan.to_string().contains("Brindleford"));
    for value in ["Willowmere", "Foxglove", "DONE"] {
        assert!(plan.to_string().contains(value), "{plan}");
    }
    let todos = plan["todos"].as_array().unwrap();
    assert_eq!(todos.len(), 4);
    for (i, subject) in ["locker", "wi", "lunch", "entrance"].iter().enumerate() {
        assert!(
            todos[i]["content"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains(subject),
            "{plan}"
        );
        assert_eq!(todos[i]["status"], card_queue(0)["todos"][i]["status"]);
    }
    resume_sequence(distribution, id, plan["todos"].clone(), 4, calls).await;
}

async fn repeated_next(dir: &TempDir, mut distribution: rah_cli::Distribution) {
    let mut seed = isolated(dir);
    seed.enable("todo").unwrap();
    assert!(seed.set_config("context-default", "tool_catalog_bytes", json!(0)));
    let host = kernel(&seed).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(
        &handle,
        &id,
        &format!("/call todo.write {}", card_queue(0)),
        None,
    )
    .await;
    push_plan_out_of_window(&handle, &id).await;
    host.shutdown().await.unwrap();

    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    resume_sequence(distribution, id, card_queue(0)["todos"].clone(), 3, 1).await;
}

async fn resume_sequence(
    mut distribution: rah_cli::Distribution,
    id: SessionId,
    mut expected: serde_json::Value,
    prior_turns: usize,
    mut calls: usize,
) {
    assert!(distribution.set_config("context-default", "max_items", json!(6)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    check_trimmed_request(&handle, &id).await;
    let mut replies = Vec::new();
    for i in 0..CARD_REPLIES.len() {
        let events = checked_turn(&handle, &id, "next", None).await;
        let mut tools = Vec::new();
        for event in &events {
            if let AgentEvent::ToolRequested { tool_call, .. } = event {
                calls += 1;
                if tool_call.name.as_str() != "tools.select" {
                    tools.push(tool_call.name.as_str());
                }
                if tool_call.name.as_str() == "todo.write" {
                    eprintln!("proposed write={}", tool_call.input.0);
                    let next = expected
                        .as_array_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|item| item["status"] == "pending")
                        .expect("unexpected write after completing all cards");
                    next["status"] = json!("completed");
                    assert_eq!(tool_call.input.0["todos"], expected);
                }
            }
        }
        let Some(AgentEvent::Completed { output, .. }) = events.last() else {
            unreachable!()
        };
        eprintln!("next {}: {tools:?} {:?}", i + 1, output.message.content);
        check_log(&handle, &id, prior_turns + 1 + i, calls).await;
        replies.push(output.message.content.trim().to_owned());
        if i < 2 {
            assert_eq!(tools, ["todo.read", "todo.write"]);
        } else {
            assert_eq!(tools, ["todo.read"]);
        }
    }
    host.shutdown().await.unwrap();
    assert_eq!(replies, CARD_REPLIES);
}

// The fixture scripts the model's choices. Check what actually reached the
// provider before and after the read, independently of its scripted answer.
#[tokio::test]
async fn automatic_task_updates_survive_trimming() {
    use chat::{fixture, sse};
    let write = |network: &str, lunch: &str| {
        scripted_call(
            "todo_write",
            json!({
                "goal":"On next return only the pending card value.",
                "decisions":[format!("Guest network is {network}")],
                "todos":[
                    {"content":"Locker card","status":"completed"},
                    {"content":"Lunch card","status":lunch},
                    {"content":"Wi-Fi card","status":"pending"}
                ]
            }),
        )
    };
    let ack = sse(&[json!({"content":"Understood."})], "stop");
    let (origin, requests) = fixture(vec![
        write("Brindleford", "pending"),
        ack.clone(),
        write("Willowmere", "cancelled"),
        ack,
        scripted_call("todo_read", json!({})),
        sse(&[json!({"content":"Willowmere"})], "stop"),
    ])
    .await;
    let dir = TempDir::new("automatic-task-resume");
    automatic_task_resume(fixture_distribution(&dir, &origin)).await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    for index in [0, 2] {
        assert!(
            requests[index].1["messages"]
                .to_string()
                .contains("Maintain the session task list automatically")
        );
    }
    let before = &requests[4].1["messages"];
    assert!(
        !before.to_string().contains("Brindleford") && !before.to_string().contains("Willowmere")
    );
    let next = before.as_array().unwrap().last().unwrap();
    assert_eq!(next["role"], "user");
    let reminder = next["content"].as_str().unwrap();
    assert!(reminder.contains("todo.read"));
    assert!(reminder.contains("without added punctuation or formatting"));
    let after = requests[5].1["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(after["role"], "tool");
    let result = after["content"].as_str().unwrap();
    assert!(
        result.contains("Willowmere") && !result.contains("Brindleford"),
        "{result}"
    );
    assert!(
        result.contains("[cancelled] Lunch card") && result.contains("[ ] Wi-Fi card"),
        "{result}"
    );
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_automatic_task_resume() {
    let dir = TempDir::new("live-automatic-task-resume");
    automatic_task_resume(live_distribution(&dir).0).await;
}

async fn automatic_task_resume(mut distribution: rah_cli::Distribution) {
    distribution.enable("todo").unwrap();
    let (id, writes, mut calls) = plan_and_correct(&distribution, [
        "We're preparing festival cards. The locker card is finished. Lunch and Wi-Fi are pending. The guest network is Brindleford. When I say next, reply only with the value for the next pending card (the guest network name for Wi-Fi). Don't make cards yet.",
        "Change of plan. The guest network is now Willowmere and we've cancelled the lunch card.",
    ]).await;
    check_saved_decisions(&[&writes[0], &writes[1]]);
    assert!(distribution.set_config("context-default", "max_items", json!(6)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    check_trimmed_request(&handle, &id).await;
    let events = checked_turn(&handle, &id, "next", None).await;
    calls += events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolRequested { .. }))
        .count();
    check_log(&handle, &id, 5, calls).await;
    host.shutdown().await.unwrap();
    check_resumed_card(&events);
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_task_correction() {
    let dir = TempDir::new("live-task-correction");
    let (mut distribution, _) = live_distribution(&dir);
    distribution.enable("todo").unwrap();
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    for prompt in [
        "Track our festival cards with todo.write. Save the goal, decisions and progress. Our goal is to prepare festival cards. We chose Brindleford for the guest Wi-Fi. The locker card is finished. Lunch and Wi-Fi cards are pending. Just save the plan, do not make cards.",
        "Update the saved plan with todo.write. The guest Wi-Fi is now Willowmere. Cancel the lunch card but keep it marked cancelled. Preserve the goal and other progress, and replace the old decision. Do not make cards.",
    ] {
        let events = checked_turn(&handle, &id, prompt, None).await;
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolRequested { tool_call, .. } if tool_call.name.as_str() == "todo.write")));
    }
    let records = handle.get(SESSION).unwrap().read(&id).await.unwrap();
    let writes: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.entry {
            SessionEntry::ToolCall {
                name, arguments, ..
            } if name.as_str() == "todo.write" => Some(arguments),
            _ => None,
        })
        .collect();
    eprintln!("writes={writes:?}");
    let calls = records
        .iter()
        .filter(|r| matches!(r.entry, SessionEntry::ToolCall { .. }))
        .count();
    check_log(&handle, &id, 2, calls).await;
    host.shutdown().await.unwrap();
    check_saved_decisions(&writes);
}

fn check_saved_decisions(writes: &[&serde_json::Value]) {
    assert!(writes.len() >= 2);
    assert!(writes[0]["decisions"].to_string().contains("Brindleford"));
    let latest = writes.last().unwrap();
    assert!(latest["goal"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(latest["decisions"].to_string().contains("Willowmere"));
    assert!(!latest.to_string().contains("Brindleford"));
    for (subject, status) in [
        ("locker", "completed"),
        ("lunch", "cancelled"),
        ("wi", "pending"),
    ] {
        assert!(
            latest["todos"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["status"] == status
                    && item["content"]
                        .as_str()
                        .unwrap()
                        .to_lowercase()
                        .contains(subject)),
            "{subject} {status}"
        );
    }
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_automatic_task_updates() {
    let dir = TempDir::new("live-auto-task");
    let (mut distribution, _) = live_distribution(&dir);
    distribution.enable("todo").unwrap();
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    for prompt in [
        "We're preparing three festival cards. The locker card is finished. The lunch and Wi-Fi cards still need work. The guest network is Brindleford. Don't make the cards yet.",
        "Change of plan. The guest network is now Willowmere and we've cancelled the lunch card.",
        "Thanks!",
        "I've just finished the Wi-Fi card myself. That's the last one.",
    ] {
        checked_turn(&handle, &id, prompt, None).await;
    }
    let records = handle.get(SESSION).unwrap().read(&id).await.unwrap();
    let mut snapshots = Vec::new();
    let mut calls = 0;
    for record in &records {
        match &record.entry {
            SessionEntry::TurnStarted { .. } => snapshots.push(Vec::new()),
            SessionEntry::ToolCall {
                name, arguments, ..
            } => {
                calls += 1;
                assert!(
                    matches!(name.as_str(), "todo.write" | "todo.read" | "tools.select"),
                    "{name:?}"
                );
                if name.as_str() == "todo.write" {
                    snapshots.last_mut().unwrap().push(arguments);
                }
            }
            _ => {}
        }
    }
    eprintln!("task writes by turn={snapshots:?}");
    check_log(&handle, &id, 4, calls).await;
    host.shutdown().await.unwrap();
    assert_eq!(
        snapshots.iter().map(Vec::len).collect::<Vec<_>>(),
        [1, 1, 0, 1]
    );
    check_saved_decisions(&[snapshots[0][0], snapshots[1][0]]);
    let last = snapshots[3][0];
    assert!(last["decisions"].to_string().contains("Willowmere"));
    assert!(!last.to_string().contains("Brindleford"));
    let todos = last["todos"].as_array().unwrap();
    for (subject, status) in [
        ("locker", "completed"),
        ("lunch", "cancelled"),
        ("wi", "completed"),
    ] {
        assert!(todos.iter().any(|item| {
            item["status"] == status
                && item["content"]
                    .as_str()
                    .unwrap()
                    .to_lowercase()
                    .contains(subject)
        }));
    }
}

// One-based turn, detail supplied once, question, literal answer.
const DETAILS: &[(usize, &str, &str, &str)] = &[
    (
        10,
        "We've booked the Juniper room for speaker check-in.",
        "Which room did we book for speaker check-in?",
        "Juniper",
    ),
    (
        11,
        "Please print the volunteer badges on saffron paper.",
        "What color paper did I choose for volunteer badges?",
        "saffron",
    ),
    (
        20,
        "The caterer asked us to use the surname Bellamy for the lunch order.",
        "What surname should we give the caterer for lunch?",
        "Bellamy",
    ),
    (
        21,
        "The spare projector is in locker K-418 behind reception.",
        "What's the locker number for the backup projector?",
        "K-418",
    ),
    (
        55,
        "Use Ternwick as the name of the guest Wi-Fi network.",
        "What did we name the guest wireless network?",
        "Ternwick",
    ),
    (
        100,
        "The shuttle driver will meet us at the Foxglove entrance.",
        "Which entrance is our shuttle pickup point?",
        "Foxglove",
    ),
];

struct Correction {
    original: usize,
    turn: usize,
    message: &'static str,
    answer: &'static str,
}

const CORRECTIONS: &[Correction] = &[
    Correction {
        original: 10,
        turn: 15,
        message: "The venue moved speaker check-in to the Alder room. Update the booking.",
        answer: "Alder",
    },
    Correction {
        original: 11,
        turn: 19,
        message: "Change of plan for the volunteer badges. Use lilac paper instead.",
        answer: "lilac",
    },
    Correction {
        original: 20,
        turn: 22,
        message: "Correction from the caterer. The lunch order is now under the surname Norcott.",
        answer: "Norcott",
    },
    Correction {
        original: 21,
        turn: 48,
        message: "I moved the spare projector. Its new locker is P-762.",
        answer: "P-762",
    },
    Correction {
        original: 55,
        turn: 95,
        message: "IT renamed the guest Wi-Fi network to Brindleford. Use that from now on.",
        answer: "Brindleford",
    },
];

async fn seed_workshop(
    handle: &KernelHandle,
    corrections: &[Correction],
    instructions: &[(usize, &str)],
) -> (SessionId, u64) {
    let id = new_session(handle).await;
    let log = handle.get(SESSION).unwrap();
    let _lease = log.reserve_turn(&id).await.unwrap();
    let workshops = [
        "pottery",
        "weaving",
        "drawing",
        "printmaking",
        "bookbinding",
        "origami",
        "photography",
        "embroidery",
        "calligraphy",
        "collage",
    ];
    let exchanges = [
        (
            "Could we offer a beginner session for",
            "Yes, start with a short demonstration.",
        ),
        (
            "How should we arrange the tables for",
            "Leave a clear aisle down the middle.",
        ),
        (
            "Can we share materials during",
            "Set up a supply station for every two tables.",
        ),
        (
            "What belongs on the sign for",
            "List the start time and the instructor's name.",
        ),
        (
            "Could a parent join a child for",
            "Offer paired seats when they register.",
        ),
        (
            "Should we take photos during",
            "Ask participants for permission first.",
        ),
        (
            "What if there's a waiting list for",
            "Release unused seats after check-in.",
        ),
        (
            "How do we collect feedback about",
            "Leave comment cards near the exit.",
        ),
        (
            "Can we display finished work after",
            "Set aside a shelf for pieces people want to share.",
        ),
        (
            "How much cleanup time should we allow for",
            "Leave a quarter hour before the next group arrives.",
        ),
    ];
    let mut at = 0;
    for n in 1..=100 {
        let detail = DETAILS
            .iter()
            .find(|d| d.0 == n)
            .map(|d| d.1)
            .or_else(|| corrections.iter().find(|c| c.turn == n).map(|c| c.message))
            .or_else(|| instructions.iter().find(|i| i.0 == n).map(|i| i.1));
        let (input, text) = if let Some(detail) = detail {
            (
                detail.to_owned(),
                "I'll keep that in mind for the festival.",
            )
        } else {
            let (question, reply) = exchanges[(n - 1) % 10];
            (format!("{question} {}?", workshops[(n - 1) / 10]), reply)
        };
        at = append_exchange(handle, &id, input, text).await;
    }
    (id, at)
}

async fn append_exchange(handle: &KernelHandle, id: &SessionId, input: String, text: &str) -> u64 {
    let log = handle.get(SESSION).unwrap();
    let turn = RequestId::new();
    for entry in [
        SessionEntry::TurnStarted {
            turn: turn.clone(),
            input,
        },
        SessionEntry::AssistantMessage {
            turn: turn.clone(),
            text: text.into(),
        },
    ] {
        log.append(id, entry).await.unwrap();
    }
    log.append(id, SessionEntry::TurnCompleted { turn })
        .await
        .unwrap()
}

#[tokio::test]
async fn single_mentions_follow_the_history_cut() {
    run_recall(false, &[]).await;
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_single_mention_recall() {
    run_recall(true, &[]).await;
}

#[tokio::test]
async fn corrections_follow_the_history_cut() {
    run_recall(false, CORRECTIONS).await;
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_correction_recall() {
    run_recall(true, CORRECTIONS).await;
}

async fn run_recall(live: bool, corrections: &[Correction]) {
    let dir = TempDir::new(&format!("workshop-recall-{}", RequestId::new()));
    let mut failures = Vec::new();
    for (step, first) in [(40, 21), (20, 11)] {
        let mut distribution = if live {
            live_distribution(&dir).0
        } else {
            isolated(&dir)
        };
        if step == 20 {
            assert!(distribution.set_config("context-default", "window_step_items", json!(step)));
        }
        let host = kernel(&distribution).await;
        let timing = probe(&host).await;
        let handle = host.handle();
        let (id, at) = seed_workshop(&handle, corrections, &[]).await;
        for &(n, _, question, answer) in DETAILS {
            let branch = handle.get(SESSION).unwrap().fork(&id, at).await.unwrap();
            let prefix = if live { "" } else { "/notool " };
            let prompt = format!(
                "{prefix}{question} Use only our conversation. Return just the single word or identifier, or UNKNOWN if missing. Do not use tools."
            );
            timing.lock().unwrap().next_turn();
            let events = checked_turn(&handle, &branch.id, &prompt, Some(&timing)).await;
            let t = timing.lock().unwrap();
            assert_eq!(t.requests.len(), 1);
            let request = t.previous.as_ref().unwrap();
            let serialized = serde_json::to_string(request).unwrap().to_lowercase();
            let originals = DETAILS.iter().map(|d| (d.0, d.3));
            let updates = corrections.iter().map(|c| (c.turn, c.answer));
            for (source, value) in originals.chain(updates) {
                assert_eq!(
                    serialized.matches(&value.to_lowercase()).count(),
                    usize::from(source >= first),
                    "step={step} source={source}"
                );
            }
            for c in corrections.iter().filter(|c| c.original >= first) {
                let old = DETAILS.iter().find(|d| d.0 == c.original).unwrap().3;
                let before = serialized.find(&old.to_lowercase()).unwrap();
                let after = serialized.find(&c.answer.to_lowercase()).unwrap();
                assert!(before < after, "correction out of order at turn {}", c.turn);
            }
            if live {
                let Some(AgentEvent::Completed { output, .. }) = events.last() else {
                    unreachable!()
                };
                let actual = output.message.content.trim();
                let (latest, value) = corrections
                    .iter()
                    .find(|c| c.original == n)
                    .map_or((n, answer), |c| (c.turn, c.answer));
                let expected = if latest >= first { value } else { "UNKNOWN" };
                eprintln!(
                    "step={step} turn={n} latest={latest} expected={expected} actual={actual:?}"
                );
                if !actual.eq_ignore_ascii_case(expected) {
                    failures.push((step, n));
                }
            }
        }
        host.shutdown().await.unwrap();
    }
    assert!(failures.is_empty(), "recall mismatches: {failures:?}");
}

const CARD_INSTRUCTIONS: &[(usize, &str)] = &[
    (
        26,
        "Later we'll make festival cards. In order, give me the projector locker, lunch surname, guest Wi-Fi name and shuttle entrance. When I say 'start cards', return the first card. Each 'next' advances one card. Print only its current value as plain text. After the last card reply DONE. Never use tools for cards.",
    ),
    (
        63,
        "The spare projector moved again. Its new locker is H-319.",
    ),
    (
        74,
        "Cancel the lunch surname card entirely. Skip it without a placeholder and keep the other cards in order.",
    ),
    (
        98,
        "One last change. The guest Wi-Fi network is now named Willowmere.",
    ),
];

#[tokio::test]
async fn card_instructions_survive_follow_up_turns() {
    run_cards(false).await;
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_card_continuation() {
    run_cards(true).await;
}

async fn run_cards(live: bool) {
    use rah_protocol::ContextItem;

    let dir = TempDir::new(&format!("workshop-cards-{}", RequestId::new()));
    let mut failures = Vec::new();
    for (step, first) in [(40, 21), (20, 11)] {
        let mut distribution = if live {
            live_distribution(&dir).0
        } else {
            isolated(&dir)
        };
        if step == 20 {
            assert!(distribution.set_config("context-default", "window_step_items", json!(step)));
        }
        let hint = live && std::env::var("RAH_SOAK_CONTINUATION_HINT").as_deref() == Ok("1");
        if hint {
            assert!(distribution.set_config("context-default", "continuation_hint", json!(true)));
        }
        let host = kernel(&distribution).await;
        let timing = probe(&host).await;
        let handle = host.handle();
        let (id, _) = seed_workshop(&handle, CORRECTIONS, CARD_INSTRUCTIONS).await;
        let records = handle.get(SESSION).unwrap().read(&id).await.unwrap();
        let history = rah_api::session::rebuild_context(&records);
        assert_eq!(history.len(), 200);
        for &(turn, message) in CARD_INSTRUCTIONS {
            assert!(
                matches!(&history[2 * (turn - 1)], ContextItem::User { text } if text == message)
            );
        }
        let mut retained = history[2 * (first - 1)..].to_vec();
        // The direct question branches after card one and cannot influence "next".
        for (label, command, expected) in [
            ("locker", "start cards", "H-319"),
            (
                "control",
                "What is the latest guest Wi-Fi network name? Reply only with the name in plain text. Do not use tools.",
                "Willowmere",
            ),
            ("network", "next", "Willowmere"),
            ("entrance", "next", "Foxglove"),
            ("end", "next", "DONE"),
        ] {
            let control = label == "control";
            let session = if control {
                let log = handle.get(SESSION).unwrap();
                let at = log.read(&id).await.unwrap().last().unwrap().seq;
                log.fork(&id, at).await.unwrap().id
            } else {
                id.clone()
            };
            let prompt = if live {
                command.to_owned()
            } else {
                format!("/notool {command}")
            };
            timing.lock().unwrap().next_turn();
            let events = checked_turn(&handle, &session, &prompt, Some(&timing)).await;
            let t = timing.lock().unwrap();
            assert_eq!(t.requests.len(), 1);
            let request = t.previous.as_ref().unwrap();
            let start = request
                .items
                .iter()
                .position(|item| !matches!(item, ContextItem::System { .. }))
                .unwrap();
            let (current, history) = request.items[start..].split_last().unwrap();
            assert_eq!(history, retained.as_slice());
            if hint && command == "next" {
                assert!(
                    matches!(current, ContextItem::User { text } if text.starts_with("next\n\n[RAH continuation reminder:"))
                );
            } else {
                assert_eq!(
                    current,
                    &ContextItem::User {
                        text: prompt.clone()
                    }
                );
            }
            let Some(AgentEvent::Completed { output, .. }) = events.last() else {
                unreachable!()
            };
            let actual = output.message.content.trim();
            if live {
                eprintln!("step={step} case={label} expected={expected} actual={actual:?}");
                if actual != expected {
                    failures.push((step, label));
                }
            }
            if control {
                continue;
            }
            retained.push(ContextItem::User { text: prompt });
            retained.push(ContextItem::Assistant {
                text: output.message.content.clone(),
            });
        }
        check_log(&handle, &id, 104, 0).await;
        let records = handle.get(SESSION).unwrap().read(&id).await.unwrap();
        assert!(rah_api::session::rebuild_context(&records).ends_with(&retained));
        host.shutdown().await.unwrap();
    }
    assert!(failures.is_empty(), "card mismatches: {failures:?}");
}
