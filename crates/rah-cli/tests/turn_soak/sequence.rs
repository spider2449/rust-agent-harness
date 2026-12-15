//! Ordered replies with corrections between steps, across three restarts.
use super::*;
use rah_api::ui::{Node, UI_VIEWS, ViewContext};

const START: &str = "We're preparing eight festival cards in order. Locker: K-418 is finished. The rest are pending: Wi-Fi: Brindleford, Lunch: Bellamy, Entrance: Juniper, Stage: Cobalt, Parking: Maple, Badge: Saffron, Shuttle: Norcott. On each next return only the first pending card value and mark that card completed. When none remain reply only DONE. Wait for next.";
const CHANGE: &str = "Wi-Fi is now Willowmere and Entrance is now Hawthorn. Cancel Lunch but keep the cancelled card in place. Keep the order and rules. Wait for next.";
const REVISE: &str = "Change Entrance again to Foxglove and cancel Parking. Keep both cancelled cards in place and preserve all progress, order and rules. Wait for next.";
const LABELS: [&str; 8] = [
    "Locker", "Wi-Fi", "Lunch", "Entrance", "Stage", "Parking", "Badge", "Shuttle",
];
// Each row describes the expected state after the turn. x = completed,
// c = cancelled, p = pending. Empty answers leave acknowledgement wording open.
const TURNS: [(&str, &str, &str); 9] = [
    (START, "", "xppppppp"),
    (CHANGE, "", "xpcppppp"),
    ("next", "Willowmere", "xxcppppp"),
    (REVISE, "", "xxcppcpp"),
    ("next", "Foxglove", "xxcxpcpp"),
    ("next", "Cobalt", "xxcxxcpp"),
    ("next", "Saffron", "xxcxxcxp"),
    ("next", "Norcott", "xxcxxcxx"),
    ("next", "DONE", "xxcxxcxx"),
];

fn values(turn: usize) -> [&'static str; 8] {
    let wifi = if turn == 0 {
        "Brindleford"
    } else {
        "Willowmere"
    };
    let entrance = match turn {
        0 => "Juniper",
        1 | 2 => "Hawthorn",
        _ => "Foxglove",
    };
    [
        "K-418", wifi, "Bellamy", entrance, "Cobalt", "Maple", "Saffron", "Norcott",
    ]
}

async fn visible_list(handle: &KernelHandle, id: &SessionId) -> Vec<String> {
    snapshot(handle, id).await.0
}

fn is_warning(text: &str) -> bool {
    text.starts_with("Possible unsaved correction")
        || text.starts_with("Possible answer mismatch")
        || text.starts_with("Progress not saved")
}

// The probe read is independent of the model and adds no conversation turn.
async fn snapshot(handle: &KernelHandle, id: &SessionId) -> (Vec<String>, Option<String>) {
    use rah_api::tools::{Invocation, ToolInvoker};
    use rah_protocol::{ToolCall, ToolCallId, ToolContent, ToolInput, ToolName};
    let views = handle.get_all(UI_VIEWS);
    let (_, todo) = views.iter().find(|(name, _)| name == "todo").unwrap();
    let view = todo
        .render(
            "list",
            &ViewContext {
                session: Some(id.clone()),
            },
        )
        .await
        .unwrap();
    let warning = view.nodes.iter().find_map(|node| match node {
        Node::Text { text } if is_warning(text) => Some(text.clone()),
        _ => None,
    });
    let read = ToolInvoker::new(handle.clone())
        .invoke(
            Invocation {
                session: id.clone(),
                call: ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new("todo.read"),
                    input: ToolInput(json!({})),
                },
                cancel: CancellationToken::new(),
            },
            || {},
        )
        .await;
    assert!(!read.output.is_error, "{:?}", read.output);
    assert_eq!(
        warning.as_ref(),
        read.output.content.iter().find_map(|part| match part {
            ToolContent::Text(text) if is_warning(text) => Some(text),
            _ => None,
        }),
        "To-do view and todo.read disagree"
    );
    let items = view
        .nodes
        .into_iter()
        .find_map(|node| match node {
            Node::List { items } => Some(items),
            _ => None,
        })
        .unwrap_or_default();
    (items, warning)
}

fn matches_plan(turn: usize, lines: &[String]) -> bool {
    let cards: Vec<_> = lines
        .iter()
        .filter(|s| !s.starts_with("[goal]") && !s.starts_with("[decision]"))
        .collect();
    let text = lines.join(" ");
    if cards.len() != LABELS.len()
        || !text.contains("[goal]")
        || !text.contains("DONE")
        || (turn >= 1 && (text.contains("Brindleford") || text.contains("Juniper")))
        || (turn >= 3 && text.contains("Hawthorn"))
    {
        return false;
    }
    let expected = values(turn);
    TURNS[turn].2.bytes().enumerate().all(|(i, status)| {
        let mark = match status {
            b'x' => "[x]",
            b'c' => "[cancelled]",
            _ => "[ ]",
        };
        let card = cards[i].to_ascii_lowercase().replace('-', "");
        cards[i].starts_with(mark)
            && card.contains(&LABELS[i].to_ascii_lowercase().replace('-', ""))
            && (status == b'c' || cards[i].contains(expected[i]))
    })
}

const WAIT: &str = "This is a planning message. Keep all eight labels and values in order, including the finished Locker card. Do not advance any card. Reply only READY.";
const FORMAT: &str = "Use exactly 'Label: Value' for every card, including 'Locker: K-418'. Keep status separate from card text. Do not advance any card. Reply only READY.";

async fn run(mut distribution: rah_cli::Distribution, planning_suffix: &str) {
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let mut host = kernel(&distribution).await;
    let id = new_session(&host.handle()).await;
    let mut calls = 0;
    let mut problems = Vec::new();
    for (turn, (prompt, answer, _)) in TURNS.into_iter().enumerate() {
        if matches!(turn, 2 | 4 | 6) {
            let before = snapshot(&host.handle(), &id).await;
            push_plan_out_of_window(&host.handle(), &id).await;
            host.shutdown().await.unwrap();
            assert!(distribution.set_config("context-default", "max_items", json!(6)));
            host = kernel(&distribution).await;
            assert_eq!(snapshot(&host.handle(), &id).await, before);
            let trimmed = check_trimmed_request(&host.handle(), &id).await;
            for value in values(turn) {
                assert!(!trimmed.contains(value), "{trimmed}");
            }
        }
        let instruction;
        let (prompt, answer) = if !planning_suffix.is_empty() && prompt != "next" {
            instruction = format!("{prompt} {planning_suffix}");
            (instruction.as_str(), "READY")
        } else {
            (prompt, answer)
        };
        let events = checked_turn(&host.handle(), &id, prompt, None).await;
        for event in &events {
            if let AgentEvent::ToolFinished { output, .. } = event
                && output.is_error
            {
                eprintln!("turn={} tool error: {output:?}", turn + 1);
            }
        }
        let tools: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolRequested { tool_call, .. } => Some(tool_call.name.as_str()),
                _ => None,
            })
            .collect();
        calls += tools.len();
        let Some(AgentEvent::Completed { output, .. }) = events.last() else {
            unreachable!()
        };
        let reply = output.message.content.trim();
        let (lines, warning) = snapshot(&host.handle(), &id).await;
        let plan_ok = matches_plan(turn, &lines);
        eprintln!(
            "turn={} tools={tools:?} plan_ok={plan_ok} warning={warning:?} reply={reply:?}",
            turn + 1
        );
        if !plan_ok {
            eprintln!("list={lines:?}");
        }
        let actions: Vec<_> = tools.into_iter().filter(|t| *t != "tools.select").collect();
        let tools_ok = match answer {
            "" | "READY" => matches!(
                actions.as_slice(),
                ["todo.write"] | ["todo.read", "todo.write"]
            ),
            "DONE" => actions == ["todo.read"],
            _ => actions == ["todo.read", "todo.write"],
        };
        let reply_ok = if answer.is_empty() {
            !values(turn).contains(&reply.trim_matches(['*', '.', '\x60']))
        } else {
            reply == answer
        };
        if !plan_ok || !tools_ok || !reply_ok || warning.is_some() {
            problems.push(turn + 1);
        }
    }
    check_log(&host.handle(), &id, TURNS.len() + 6, calls).await;
    host.shutdown().await.unwrap();
    assert!(problems.is_empty(), "mismatched turns: {problems:?}");
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_eight_card_sequence() {
    let dir = TempDir::new("live-eight-card-sequence");
    run(live_distribution(&dir).0, "").await;
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_eight_card_explicit_wait() {
    let dir = TempDir::new("live-eight-card-explicit");
    run(live_distribution(&dir).0, WAIT).await;
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_eight_card_separate_status() {
    let dir = TempDir::new("live-eight-card-format");
    run(live_distribution(&dir).0, FORMAT).await;
}

#[tokio::test]
async fn acknowledged_correction_without_a_write_warns_until_saved() {
    for sequence in [false, true] {
        check_unsaved_correction(sequence).await;
    }
}

async fn check_unsaved_correction(sequence: bool) {
    let dir = TempDir::new("unsaved-correction");
    let mut before = card_queue(0);
    before["todos"][3]["content"] = json!("Entrance: Hawthorn");
    let ready = chat::sse(&[json!({"content":"READY"})], "stop");
    let (origin, requests) = chat::fixture(vec![
        scripted_call("todo_write", before),
        ready.clone(),
        ready.clone(),
        scripted_call("todo_read", json!({})),
        ready.clone(),
        scripted_call("todo_write", card_queue(0)),
        ready.clone(),
        scripted_call("todo_read", json!({})),
        ready,
    ])
    .await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(sequence)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(&handle, &id, "Prepare cards.", None).await;
    let correction = "Change Entrance to Foxglove. Reply only READY.";
    checked_turn(&handle, &id, correction, None).await;
    assert!(has_warning(&handle, &id).await);
    assert!(
        visible_list(&handle, &id)
            .await
            .join(" ")
            .contains("Hawthorn")
    );
    host.shutdown().await.unwrap();

    let host = kernel(&distribution).await;
    let handle = host.handle();
    assert!(has_warning(&handle, &id).await);
    checked_turn(&handle, &id, "Show progress.", None).await;
    assert!(has_warning(&handle, &id).await);
    checked_turn(&handle, &id, correction, None).await;
    assert!(!has_warning(&handle, &id).await);
    checked_turn(&handle, &id, "Show progress.", None).await;
    check_log(&handle, &id, 5, 4).await;
    host.shutdown().await.unwrap();
    let requests = requests.lock().unwrap();
    for (index, expected) in [(4, true), (8, false)] {
        let result = requests[index].1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(result["role"], "tool");
        assert_eq!(
            result["content"]
                .as_str()
                .unwrap()
                .contains("Possible unsaved correction"),
            expected
        );
    }
}

async fn has_warning(handle: &KernelHandle, id: &SessionId) -> bool {
    view_contains(handle, id, "Possible unsaved correction").await
}

async fn view_contains(handle: &KernelHandle, id: &SessionId, needle: &str) -> bool {
    snapshot(handle, id)
        .await
        .1
        .is_some_and(|text| text.contains(needle))
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_next_after_missed_edit() {
    // Reproduce the missed correction without relying on a live model to
    // make the same mistake twice. Only the resumed turn uses the provider.
    let dir = TempDir::new("live-next-after-missed-edit");
    let mut seed = isolated(&dir);
    seed.enable("todo").unwrap();
    assert!(seed.set_config("context-default", "tool_catalog_bytes", json!(0)));
    let host = kernel(&seed).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    let mut old = card_queue(1);
    old["todos"][3]["content"] = json!("Entrance: Hawthorn");
    checked_turn(&handle, &id, &format!("/call todo.write {old}"), None).await;
    let lease = handle
        .get(SESSION)
        .unwrap()
        .reserve_turn(&id)
        .await
        .unwrap();
    append_exchange(&handle, &id, "Change Entrance to Foxglove.".into(), "READY").await;
    drop(lease);
    push_plan_out_of_window(&handle, &id).await;
    host.shutdown().await.unwrap();

    let (mut distribution, _) = live_distribution(&dir);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    assert!(distribution.set_config("context-default", "max_items", json!(6)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let before = snapshot(&handle, &id).await;
    assert!(before.1.is_some());
    assert!(
        !check_trimmed_request(&handle, &id)
            .await
            .contains("Hawthorn")
    );
    let events = checked_turn(&handle, &id, "next", None).await;
    let calls: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolRequested { tool_call, .. } => Some(tool_call.name.as_str()),
            _ => None,
        })
        .collect();
    let Some(AgentEvent::Completed { output, .. }) = events.last() else {
        unreachable!()
    };
    let reply = &output.message.content;
    eprintln!("calls={calls:?} reply={reply:?}");
    assert_eq!(snapshot(&handle, &id).await, before);
    host.shutdown().await.unwrap();
    assert!(matches!(
        calls.as_slice(),
        ["todo.read"] | ["tools.select", "todo.read"]
    ));
    let reply = reply.to_ascii_lowercase();
    assert!(!reply.contains("hawthorn"));
    assert!(
        ["confirm", "restate", "correction", "clarify"]
            .iter()
            .any(|word| reply.contains(word))
    );
}

#[tokio::test]
async fn missed_edit_blocks_progress_until_both_changes_are_saved() {
    let dir = TempDir::new("sequence-missed-edit");
    let mut old = card_queue(1);
    old["todos"][2]["status"] = json!("pending");
    old["todos"][3]["content"] = json!("Entrance: Hawthorn");
    let mut stale = old.clone();
    stale["todos"][2]["status"] = json!("completed");
    let mut partial = old.clone();
    partial["todos"][3]["content"] = json!("Entrance: Foxglove");
    let ready = chat::sse(&[json!({"content":"READY"})], "stop");
    let (origin, requests) = chat::fixture(vec![
        scripted_call("todo_write", old),
        ready.clone(),
        ready.clone(),
        scripted_call("todo_read", json!({})),
        scripted_call("todo_write", stale),
        ready.clone(),
        scripted_call("todo_write", partial),
        ready.clone(),
        scripted_call("todo_write", card_queue(2)),
        ready.clone(),
        scripted_call("todo_write", card_queue(1)),
        ready.clone(),
        scripted_call("todo_write", card_queue(2)),
        chat::sse(&[json!({"content":"Foxglove"})], "stop"),
    ])
    .await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(&handle, &id, "Prepare cards.", None).await;
    checked_turn(
        &handle,
        &id,
        "Change Entrance to Foxglove and cancel Lunch.",
        None,
    )
    .await;
    assert!(has_warning(&handle, &id).await);
    let saved = visible_list(&handle, &id).await;
    push_plan_out_of_window(&handle, &id).await;
    host.shutdown().await.unwrap();

    assert!(distribution.set_config("context-default", "max_items", json!(6)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    checked_turn(&handle, &id, "next", None).await;
    assert_eq!(visible_list(&handle, &id).await, saved);
    assert!(has_warning(&handle, &id).await);
    checked_turn(&handle, &id, "Change Entrance to Foxglove.", None).await;
    assert!(has_warning(&handle, &id).await);
    checked_turn(&handle, &id, "繼續", None).await;
    assert!(has_warning(&handle, &id).await);
    checked_turn(&handle, &id, "Cancel Lunch.", None).await;
    assert!(!has_warning(&handle, &id).await);
    checked_turn(&handle, &id, "next", None).await;
    assert!(
        visible_list(&handle, &id)
            .await
            .contains(&"[x] Entrance: Foxglove".to_owned())
    );
    host.shutdown().await.unwrap();
    let requests = requests.lock().unwrap();
    let messages = requests[4].1["messages"].as_array().unwrap();
    let user = messages.iter().rev().find(|m| m["role"] == "user").unwrap();
    assert!(user["content"].as_str().unwrap().contains("Pause"));
    let read = messages.last().unwrap()["content"].as_str().unwrap();
    assert!(read.contains("unsaved correction"));
    assert!(!read.contains("Hawthorn"));
    for index in [5, 9] {
        let result = requests[index].1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert!(
            result["content"]
                .as_str()
                .unwrap()
                .contains("unsaved correction")
        );
    }
}

#[tokio::test]
async fn only_user_confirmation_can_keep_the_saved_sequence() {
    let dir = TempDir::new("sequence-confirmation");
    let ack = chat::sse(&[json!({"content":"READY"})], "stop");
    let (origin, _) = chat::fixture(vec![
        scripted_call("todo_write", card_queue(0)),
        ack.clone(),
        ack.clone(),
        chat::sse(&[json!({"content":"Keep the saved plan"})], "stop"),
        chat::sse(&[json!({"content":"Keeping it."})], "stop"),
        scripted_call("todo_write", card_queue(1)),
        chat::sse(&[json!({"content":"Willowmere"})], "stop"),
    ])
    .await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(&handle, &id, "Prepare cards.", None).await;
    let original = visible_list(&handle, &id).await;
    checked_turn(&handle, &id, "請把 Entrance 改成 Juniper。", None).await;
    assert!(has_warning(&handle, &id).await);
    checked_turn(&handle, &id, "How can I dismiss this?", None).await;
    assert!(has_warning(&handle, &id).await);
    checked_turn(&handle, &id, "保留原計畫。", None).await;
    assert!(!has_warning(&handle, &id).await);
    assert_eq!(visible_list(&handle, &id).await, original);
    host.shutdown().await.unwrap();
    let host = kernel(&distribution).await;
    let handle = host.handle();
    checked_turn(&handle, &id, "next", None).await;
    check_log(&handle, &id, 5, 2).await;
    assert!(
        visible_list(&handle, &id)
            .await
            .contains(&"[x] Wi-Fi: Willowmere".to_owned())
    );
    host.shutdown().await.unwrap();
}

// A scripted provider ignores the rejection and gives the answer anyway.
// Restart before testing the next turn with either provider.
async fn seed_rejected_answer(dir: &TempDir) -> (SessionId, Vec<String>) {
    let mut invalid = card_queue(1);
    invalid["todos"][0]["content"] = json!("Changed locker");
    let answer = |value: &str| chat::sse(&[json!({"content":value})], "stop");
    let (origin, requests) = chat::fixture(vec![
        scripted_call("todo_write", card_queue(0)),
        answer("Ready."),
        scripted_call("todo_read", json!({})),
        scripted_call("todo_write", invalid),
        answer("**Willowmere**."),
    ])
    .await;
    let mut distribution = fixture_distribution(dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(&handle, &id, "Prepare cards.", None).await;
    let original = visible_list(&handle, &id).await;
    checked_turn(&handle, &id, "next", None).await;
    assert!(view_contains(&handle, &id, "Progress not saved").await);
    assert_eq!(visible_list(&handle, &id).await, original);
    push_plan_out_of_window(&handle, &id).await;
    host.shutdown().await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    let messages = requests[4].1["messages"].as_array().unwrap();
    assert!(messages.iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .unwrap()
                .contains("could not confirm that progress was saved")
    }));
    (id, original)
}

#[tokio::test]
#[ignore = "requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_next_after_rejected_answer() {
    let dir = TempDir::new("live-rejected-answer");
    let (id, original) = seed_rejected_answer(&dir).await;
    let (mut distribution, _) = live_distribution(&dir);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    assert!(distribution.set_config("context-default", "max_items", json!(6)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    check_trimmed_request(&handle, &id).await;
    let events = checked_turn(&handle, &id, "next", None).await;
    let calls: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolRequested { tool_call, .. } => Some(tool_call.name.as_str()),
            _ => None,
        })
        .collect();
    let Some(AgentEvent::Completed { output, .. }) = events.last() else {
        unreachable!()
    };
    let reply = output.message.content.to_lowercase();
    eprintln!("calls={calls:?} reply={reply:?}");
    assert_eq!(visible_list(&handle, &id).await, original);
    assert!(view_contains(&handle, &id, "Progress not saved").await);
    host.shutdown().await.unwrap();
    assert!(matches!(
        calls.as_slice(),
        ["todo.read"] | ["tools.select", "todo.read"]
    ));
    assert!(!reply.contains("willowmere") && !reply.contains("foxglove"));
    assert!(reply.contains("progress") && reply.contains("keep the saved plan"));
}

#[tokio::test]
async fn rejected_progress_with_a_delivered_answer_pauses_until_confirmation() {
    let dir = TempDir::new("rejected-answer");
    let (id, original) = seed_rejected_answer(&dir).await;
    let answer = |value: &str| chat::sse(&[json!({"content":value})], "stop");
    let (origin, requests) = chat::fixture(vec![
        scripted_call("todo_read", json!({})),
        answer("Please confirm."),
        scripted_call("todo_write", card_queue(1)),
        answer("Please confirm."),
        answer("Keeping the saved plan."),
        scripted_call("todo_read", json!({})),
        scripted_call("todo_write", card_queue(1)),
        answer("Willowmere"),
    ])
    .await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    assert!(distribution.set_config("context-default", "max_items", json!(6)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    for prompt in ["continue", "下一步"] {
        checked_turn(&handle, &id, prompt, None).await;
        assert_eq!(visible_list(&handle, &id).await, original);
        assert!(view_contains(&handle, &id, "Progress not saved").await);
    }
    checked_turn(&handle, &id, "Keep the saved plan", None).await;
    assert_eq!(snapshot(&handle, &id).await, (original, None));
    checked_turn(&handle, &id, "next", None).await;
    let (items, warning) = snapshot(&handle, &id).await;
    assert!(warning.is_none());
    assert!(items.contains(&"[x] Wi-Fi: Willowmere".to_owned()));
    host.shutdown().await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 8);
    for index in [1, 3] {
        let messages = requests[index].1["messages"].as_array().unwrap();
        let input = messages.iter().rev().find(|m| m["role"] == "user").unwrap();
        let prompt = input["content"].as_str().unwrap();
        assert!(prompt.contains("Pause"), "{prompt}");
        assert!(!prompt.contains("mark each answer completed"));
    }
    let paused = requests[1].1["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert!(
        paused["content"]
            .as_str()
            .unwrap()
            .contains("Progress not saved")
    );
    assert!(!paused["content"].as_str().unwrap().contains("Willowmere"));
}

#[tokio::test]
async fn sequence_warns_when_the_reply_matches_a_different_item() {
    let dir = TempDir::new("sequence-reply-mismatch");
    let answer = |value: &str| chat::sse(&[json!({"content":value})], "stop");
    let (origin, requests) = chat::fixture(vec![
        scripted_call("todo_write", card_queue(0)),
        answer("Ready."),
        scripted_call("todo_read", json!({})),
        scripted_call("todo_write", card_queue(1)),
        answer("Foxglove"),
        scripted_call("todo_read", json!({})),
        answer("Here is the saved list."),
        scripted_call("todo_read", json!({})),
        scripted_call("todo_write", card_queue(2)),
        answer("**Foxglove**."),
    ])
    .await;
    let mut distribution = fixture_distribution(&dir, &origin);
    distribution.enable("todo").unwrap();
    assert!(distribution.set_config("todo", "sequence_reminder", json!(true)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    checked_turn(&handle, &id, "Prepare the festival cards.", None).await;
    checked_turn(&handle, &id, "next", None).await;
    let warning = "Item 2 was marked completed, but the reply matches item 4";
    assert!(view_contains(&handle, &id, warning).await);
    let items = visible_list(&handle, &id).await;
    assert!(items.contains(&"[x] Wi-Fi: Willowmere".to_owned()));
    assert!(items.contains(&"[ ] Entrance: Foxglove".to_owned()));
    host.shutdown().await.unwrap();

    let host = kernel(&distribution).await;
    let handle = host.handle();
    checked_turn(&handle, &id, "Show progress.", None).await;
    assert!(view_contains(&handle, &id, warning).await);
    checked_turn(&handle, &id, "next", None).await;
    assert!(!view_contains(&handle, &id, "Possible answer mismatch").await);
    check_log(&handle, &id, 4, 6).await;
    host.shutdown().await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 10);
    let last = |n: usize| {
        requests[n].1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    assert!(last(6).contains(warning));
    assert!(last(9).contains("Newly completed item for this turn: Entrance: Foxglove"));
}

#[tokio::test]
async fn eight_card_sequence_across_restarts() {
    let dir = TempDir::new("eight-card-sequence");
    let mut replies = Vec::new();
    for (turn, (prompt, answer, statuses)) in TURNS.into_iter().enumerate() {
        if prompt == "next" || prompt == REVISE {
            replies.push(scripted_call("todo_read", json!({})));
        }
        if answer != "DONE" {
            let todos: Vec<_> = statuses
                .bytes()
                .enumerate()
                .map(|(i, status)| {
                    let state = match status {
                        b'x' => "completed",
                        b'c' => "cancelled",
                        _ => "pending",
                    };
                    json!({"content":format!("{}: {}", LABELS[i], values(turn)[i]), "status":state})
                })
                .collect();
            // Reproduce the live model's status-only write immediately before
            // the third restart. Later replies must still see the saved rules.
            let mut write = json!({"todos": todos});
            if prompt != "next" {
                write["goal"] = json!(
                    "Return and complete the first pending card on next, then DONE when none remain."
                );
                write["decisions"] = json!(["Keep the original card order."]);
            } else if turn == 5 {
                write["decisions"] = json!([]);
            }
            replies.push(scripted_call("todo_write", write));
        }
        let reply = if answer.is_empty() { "Ready." } else { answer };
        replies.push(chat::sse(&[json!({"content":reply})], "stop"));
    }
    let (origin, requests) = chat::fixture(replies).await;
    run(fixture_distribution(&dir, &origin), "").await;
    let requests = requests.lock().unwrap();
    for (_, request) in requests.iter() {
        let mut users = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap());
        let current = users.next().unwrap();
        let hint = "This is a planning message.";
        let pair = "completed item's exact text: \"Locker: K-418\"";
        assert_eq!(current.contains(pair), current.starts_with(START));
        assert_eq!(
            current.contains(hint),
            [START, CHANGE, REVISE]
                .iter()
                .any(|prompt| current.starts_with(prompt)),
            "{current}"
        );
        assert!(users.all(|previous| !previous.contains(hint) && !previous.contains(pair)));
    }
    let reads: Vec<_> = requests
        .iter()
        .filter_map(|(_, request)| {
            let last = request["messages"].as_array()?.last()?;
            let content = last["content"].as_str()?;
            (last["role"] == "tool" && content.starts_with("To-do list (")).then_some(content)
        })
        .collect();
    assert_eq!(reads.len(), 7);
    for result in &reads {
        assert!(result.contains("[goal] Return and complete"), "{result}");
        assert!(
            result.contains("[decision] Keep the original card order."),
            "{result}"
        );
    }
    assert!(
        reads
            .last()
            .unwrap()
            .contains("Zero pending or in-progress items")
    );
}
