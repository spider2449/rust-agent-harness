use super::*;
use rah_protocol::RequestId;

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
    let lease = handle
        .get(SESSION)
        .unwrap()
        .reserve_turn(&id)
        .await
        .unwrap();
    for (input, reply) in [
        ("Thank you.", "You're welcome."),
        (
            "Let's resume the festival cards shortly.",
            "I'll wait for your next command.",
        ),
    ] {
        append_exchange(&handle, &id, input.into(), reply).await;
    }
    drop(lease);
    seed.shutdown().await.unwrap();

    if live {
        distribution = live_distribution(&dir).0;
        distribution.enable("todo").unwrap();
    }
    assert!(distribution.set_config("context-default", "max_items", json!(6)));
    let host = kernel(&distribution).await;
    let handle = host.handle();
    let history = handle.get(SESSION).unwrap().read(&id).await.unwrap();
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
    assert!(serialized.contains("todo.read"), "{serialized}");
    assert!(!serialized.contains("Willowmere") && !serialized.contains("Brindleford"));
    let events = checked_turn(&handle, &id, "next", None).await;
    if live {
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
