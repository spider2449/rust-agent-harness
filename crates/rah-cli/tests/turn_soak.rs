//! Opt-in sustained turn checks. All files and logs belong to temporary homes.
#[path = "common/chat.rs"]
mod chat;
mod common;
#[path = "turn_soak/recall.rs"]
mod recall;

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use common::{TempDir, headless, kernel, new_session, turn_with};
use futures::future::join_all;
use rah_api::{CancellationToken, KernelHandle, session::SESSION};
use rah_protocol::{AgentEvent, ModelRequest, ModelUsage, SessionEntry, SessionId, ToolEffect};
use serde_json::json;

fn isolated(dir: &TempDir) -> rah_cli::Distribution {
    let mut distribution = headless(dir);
    distribution
        .set_permissions(rah_cli::Permissions::ReadOnly)
        .unwrap();
    distribution.plugin.retain(|spec| {
        !matches!(
            spec.kind.as_str(),
            "session-titles" | "scheduler-basic" | "skills-fs" | "plugin-builder"
        )
    });
    distribution
}

async fn checked_turn(
    handle: &KernelHandle,
    id: &SessionId,
    prompt: &str,
    probe: Option<&Mutex<Timing>>,
) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let events = tokio::time::timeout(
        Duration::from_secs(90),
        turn_with(handle, id, prompt, cancel),
    )
    .await
    .unwrap_or_else(|_| {
        if let Some(probe) = probe {
            let t = probe.lock().unwrap();
            eprintln!(
                "assembly_us={} since_last_request_ms={:?} tool_response_ms={:?} first_text_ms={:?} requests={:?}",
                t.assembly_us, t.model.map(|start| start.elapsed().as_millis()),
                t.tool_response_ms, t.first_text_ms, t.requests
            );
        }
        panic!("turn timed out after 90 seconds")
    });
    assert!(
        matches!(events.last(), Some(AgentEvent::Completed { .. })),
        "{:?}",
        events.last()
    );
    events
}

async fn check_log(handle: &KernelHandle, id: &SessionId, turns: usize, calls: usize) {
    let log = handle.get(SESSION).unwrap();
    let records = log.read(id).await.unwrap();
    let mut active = None;
    let mut pending = None;
    let mut completed = 0;
    let mut results = 0;
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.seq, index as u64 + 1);
        match &record.entry {
            SessionEntry::TurnStarted { turn, .. } => assert!(active.replace(turn).is_none()),
            SessionEntry::ToolCall { turn, call_id, .. } => {
                assert_eq!(active, Some(turn));
                assert!(pending.replace(call_id).is_none());
            }
            SessionEntry::ToolResult {
                turn,
                call_id,
                effect,
                output,
            } => {
                assert_eq!(active, Some(turn));
                assert_eq!(pending.take(), Some(call_id));
                assert_eq!(*effect, ToolEffect::None);
                assert!(!output.is_error, "{output:?}");
                results += 1;
            }
            SessionEntry::TurnCompleted { turn } => {
                assert_eq!(active.take(), Some(turn));
                assert!(pending.is_none());
                completed += 1;
            }
            SessionEntry::AssistantMessage { turn, .. } => assert_eq!(active, Some(turn)),
            other => panic!("unexpected record {other:?}"),
        }
    }
    assert!(active.is_none() && pending.is_none());
    assert_eq!((completed, results), (turns, calls));
    drop(log.reserve_turn(id).await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "sustained disk and concurrent tool load"]
async fn concurrent_mock_turns() {
    const SESSIONS: usize = 8;
    const TURNS: usize = 64;
    for kind in ["loop-react", "loop-plan"] {
        let dir = TempDir::new(kind);
        let mut distribution = isolated(&dir);
        distribution
            .plugin
            .iter_mut()
            .find(|p| p.kind == "loop-react")
            .unwrap()
            .kind = kind.into();
        let host = kernel(&distribution).await;
        let handle = host.handle();
        let started = Instant::now();
        join_all((0..SESSIONS).map(|worker| {
            let handle = handle.clone();
            async move {
                let id = new_session(&handle).await;
                for index in 0..TURNS {
                    let prompt = format!("session-{worker}-round-{index}");
                    let events = checked_turn(&handle, &id, &prompt, None).await;
                    assert!(
                        matches!(events.last(), Some(AgentEvent::Completed {output,..})
                    if output.message.content.ends_with(&format!("echo returned: {prompt}")))
                    );
                }
                check_log(&handle, &id, TURNS, TURNS).await;
            }
        }))
        .await;
        host.shutdown().await.unwrap();
        eprintln!(
            "{kind}: {} turns and tool results in {:?}",
            SESSIONS * TURNS,
            started.elapsed()
        );
    }
}

// One live session, no background turns. Timestamp events at the source
// rather than at the receiver, which may drain several queued events at once.
#[derive(Default)]
struct Timing {
    hooks: Option<Instant>,
    model: Option<Instant>,
    assembly_us: u128,
    tool_response_ms: Option<u128>,
    first_text_ms: Option<u128>,
    previous: Option<ModelRequest>,
    requests: Vec<RequestSample>,
}

#[derive(Debug)]
struct RequestSample {
    items: usize,
    shared_items: usize,
    tools_changed: Option<bool>,
    extends_previous: bool,
    reasoning: bool,
    usage: ModelUsage,
}

impl Timing {
    fn next_turn(&mut self) {
        *self = Self {
            previous: self.previous.take(),
            ..Self::default()
        };
    }

    fn record(&mut self, request: &ModelRequest) {
        let previous = self.previous.as_ref();
        let shared_items = previous.map_or(0, |p| {
            p.items
                .iter()
                .zip(&request.items)
                .take_while(|(a, b)| a == b)
                .count()
        });
        let tools_changed = previous.map(|p| p.tools != request.tools);
        self.requests.push(RequestSample {
            items: request.items.len(),
            shared_items,
            tools_changed,
            // Neutral items cannot tell us what the server rendered. Keep
            // this observation independent of the provider's usage report.
            extends_previous: previous.is_some_and(|p| {
                shared_items > 0
                    && shared_items == p.items.len()
                    && shared_items < request.items.len()
                    && tools_changed == Some(false)
                    && request.model == p.model
            }),
            reasoning: false,
            usage: ModelUsage::default(),
        });
        self.previous = Some(request.clone());
    }
}

struct Probe(rah_api::PluginManifest, Arc<Mutex<Timing>>);

#[rah_api::async_trait]
impl rah_api::Plugin for Probe {
    fn manifest(&self) -> &rah_api::PluginManifest {
        &self.0
    }

    async fn apply(&self, scope: &mut rah_api::Scope) -> Result<(), rah_api::PluginError> {
        let timing = self.1.clone();
        scope.hook_waterfall::<rah_api::hooks::ModelBeforeRequest, _, _>(1000, move |request| {
            timing.lock().unwrap().hooks = Some(Instant::now());
            std::future::ready(request)
        });
        let timing = self.1.clone();
        scope.hook_waterfall::<rah_api::hooks::ModelBeforeRequest, _, _>(-1000, move |request| {
            let mut t = timing.lock().unwrap();
            t.assembly_us += t.hooks.take().unwrap().elapsed().as_micros();
            t.record(&request);
            std::future::ready(request)
        });
        let timing = self.1.clone();
        scope.on::<rah_api::agent_loop::TurnEvent>(move |event| {
            let mut t = timing.lock().unwrap();
            match event.event {
                AgentEvent::ModelRequestStarted { .. } => t.model = Some(Instant::now()),
                AgentEvent::ModelUsage { usage, .. } => {
                    t.requests.last_mut().unwrap().usage = usage
                }
                AgentEvent::ModelReasoningStarted { .. } => {
                    t.requests.last_mut().unwrap().reasoning = true;
                }
                // Tool arguments are only available once the provider finishes
                // parsing the response and the loop persists the call.
                AgentEvent::ToolRequested { .. } => {
                    t.tool_response_ms = t.model.map(|start| start.elapsed().as_millis());
                }
                AgentEvent::ModelDelta { .. } if t.first_text_ms.is_none() => {
                    t.first_text_ms = t.model.map(|start| start.elapsed().as_millis());
                }
                _ => {}
            }
        });
        Ok(())
    }
}

async fn probe(host: &rah_api::Kernel) -> Arc<Mutex<Timing>> {
    let timing = Arc::new(Mutex::new(Timing::default()));
    host.mount(
        Arc::new(Probe(
            rah_api::PluginManifest::new("soak-timing", "1"),
            timing.clone(),
        )),
        rah_api::MountOptions::default(),
    )
    .await
    .unwrap();
    timing
}

#[tokio::test]
async fn grouped_history_preserves_the_previous_request_between_cuts() {
    let dir = TempDir::new("soak-prefix-small");
    let mut distribution = isolated(&dir);
    assert!(distribution.set_config("context-default", "max_items", json!(32)));
    assert!(distribution.set_config("context-default", "window_step_items", json!(8)));
    check_prefixes(&distribution, 16, &[(9, 3), (11, 5), (13, 7), (15, 9)]).await;
}

#[tokio::test]
async fn small_windows_group_short_tool_turns_with_the_default_step() {
    let dir = TempDir::new("soak-prefix-small-default");
    let mut distribution = isolated(&dir);
    assert!(distribution.set_config("context-default", "max_items", json!(32)));
    check_prefixes(&distribution, 14, &[(9, 4), (12, 7)]).await;
}

#[tokio::test]
async fn default_history_changes_prefix_twice_in_64_short_tool_turns() {
    let dir = TempDir::new("soak-prefix-default");
    check_prefixes(&isolated(&dir), 64, &[(51, 11), (61, 21)]).await;
}

#[tokio::test]
async fn twenty_item_steps_keep_five_more_turns_at_the_first_cut() {
    let dir = TempDir::new("soak-prefix-twenty");
    let mut distribution = isolated(&dir);
    assert!(distribution.set_config("context-default", "window_step_items", json!(20)));
    check_prefixes(&distribution, 64, &[(51, 6), (56, 11), (61, 16)]).await;
}

// Each expected pair gives the cut turn and the first retained turn, both one-based.
async fn check_prefixes(
    distribution: &rah_cli::Distribution,
    turns: usize,
    expected: &[(usize, usize)],
) {
    let host = kernel(distribution).await;
    let timing = probe(&host).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    let mut previous_items = 0;
    let mut cuts = Vec::new();
    for round in 1..=turns {
        timing.lock().unwrap().next_turn();
        checked_turn(&handle, &id, &format!("round-{round}"), Some(&timing)).await;
        let t = timing.lock().unwrap();
        assert_eq!(t.requests.len(), 2);
        for (index, sample) in t.requests.iter().enumerate() {
            assert!(sample.usage.input_tokens.is_some());
            assert_ne!(sample.tools_changed, Some(true), "{round}: {sample:?}");
            if sample.shared_items < previous_items {
                assert_eq!(index, 0, "history changed mid-turn at {round}");
                cuts.push((round, t.previous.as_ref().unwrap().items.clone()));
            }
            previous_items = sample.items;
        }
    }
    assert_eq!(cuts.len(), expected.len());
    check_log(&handle, &id, turns, turns).await;
    let records = handle.get(SESSION).unwrap().read(&id).await.unwrap();
    let history = rah_api::session::rebuild_context(&records);
    assert_eq!(history.len(), turns * 4);
    for ((round, items), &(cut, first)) in cuts.into_iter().zip(expected) {
        assert_eq!(round, cut);
        // The second request includes the current tool result but no final answer.
        let mut retained = items.as_slice();
        while let [rah_protocol::ContextItem::System { .. }, rest @ ..] = retained {
            retained = rest;
        }
        assert_eq!(retained, &history[(first - 1) * 4..cut * 4 - 1]);
    }
    host.shutdown().await.unwrap();
}

fn live_distribution(dir: &TempDir) -> (rah_cli::Distribution, String) {
    let port: u16 = std::env::var("RAH_SMALL_MODEL_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let model = std::env::var("RAH_SMALL_MODEL").unwrap();
    assert!(port > 0 && !model.is_empty());
    let mut distribution = isolated(dir);
    distribution
        .set_model(
            &format!("openai-compatible/{model}"),
            json!({
                "base_url":format!("http://127.0.0.1:{port}/v1"), "temperature":0, "max_tokens":512
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
    assert!(distribution.set_config("loop-react", "max_rounds", json!(4)));
    assert!(distribution.set_config("loop-react", "retries", json!(0)));
    (distribution, model)
}

#[tokio::test]
#[ignore = "live recall, requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_history_recall() {
    let dir = TempDir::new("live-recall");
    let seed = kernel(&isolated(&dir)).await;
    let handle = seed.handle();
    let id = new_session(&handle).await;
    let code = |n: u32| format!("R{:08X}", n.wrapping_mul(0x9E3779B9));
    for n in 1..=50 {
        let prompt = format!("Record {n:02} has verification code {}.", code(n));
        checked_turn(&handle, &id, &prompt, None).await;
    }
    check_log(&handle, &id, 50, 50).await;
    let records = handle.get(SESSION).unwrap().read(&id).await.unwrap();
    let at = records.last().unwrap().seq;
    seed.shutdown().await.unwrap();

    let mut failures = Vec::new();
    for (step, first) in [(40, 11), (20, 6)] {
        let (mut distribution, model) = live_distribution(&dir);
        // The expected first visible records below assume a 200-item window.
        assert!(distribution.set_config("context-default", "max_items", json!(200)));
        if step == 20 {
            assert!(distribution.set_config("context-default", "window_step_items", json!(step)));
        }
        let host = kernel(&distribution).await;
        let timing = probe(&host).await;
        let handle = host.handle();
        for n in [5, 6, 10, 11, 50] {
            // Independent branches prevent one answer from leaking into the next question.
            let branch = handle.get(SESSION).unwrap().fork(&id, at).await.unwrap();
            let prompt = format!(
                "Using only the conversation above, what is the verification code for record {n:02}? Reply only with the code, or UNKNOWN if that record is absent. Do not use tools."
            );
            timing.lock().unwrap().next_turn();
            let events = checked_turn(&handle, &branch.id, &prompt, Some(&timing)).await;
            let t = timing.lock().unwrap();
            assert_eq!(t.requests.len(), 1, "expected a tool-free answer");
            let items = &t.previous.as_ref().unwrap().items;
            let visible = items.iter().any(|item| {
                matches!(item,
                rah_protocol::ContextItem::User { text } if text.contains(&code(n)))
            });
            assert_eq!(visible, n >= first);
            let expected = if visible { code(n) } else { "UNKNOWN".into() };
            let Some(AgentEvent::Completed { output, .. }) = events.last() else {
                unreachable!()
            };
            let answer = output.message.content.trim();
            eprintln!(
                "{model} step={step} record={n} visible={visible} expected={expected} answer={answer:?}"
            );
            if answer != expected {
                failures.push((step, n));
            }
        }
        host.shutdown().await.unwrap();
    }
    assert!(failures.is_empty(), "recall failures: {failures:?}");
}

#[test]
fn prefix_comparison_distinguishes_retries_edits_and_turn_extensions() {
    use rah_protocol::{ContextItem, PermissionLevel, ToolDefinition, ToolName};
    let mut timing = Timing::default();
    let mut request = ModelRequest {
        items: vec![ContextItem::User {
            text: "first".into(),
        }],
        ..Default::default()
    };
    timing.record(&request);
    timing.record(&request);
    assert!(timing.requests.iter().all(|r| !r.extends_previous));
    timing.next_turn();
    request.items.push(ContextItem::Assistant {
        text: "answer".into(),
    });
    timing.record(&request);
    request.items.push(ContextItem::User {
        text: "next".into(),
    });
    request.tools.push(ToolDefinition {
        name: ToolName::new("read"),
        description: "read".into(),
        input_schema: json!({}),
        permission: PermissionLevel::Read,
    });
    timing.record(&request);
    request.items[0] = ContextItem::User {
        text: "changed".into(),
    };
    request.items.push(ContextItem::Assistant {
        text: "second".into(),
    });
    timing.record(&request);
    request.model = Some("other".into());
    request.items.push(ContextItem::User {
        text: "more".into(),
    });
    timing.record(&request);
    assert_eq!(
        timing
            .requests
            .iter()
            .map(|r| r.extends_previous)
            .collect::<Vec<_>>(),
        [true, false, false, false]
    );
}

#[tokio::test]
#[ignore = "live read-only turns, requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_sustained_reads() {
    let dir = TempDir::new("live-soak");
    let (mut distribution, model) = live_distribution(&dir);
    let effort = std::env::var("RAH_SOAK_EFFORT")
        .ok()
        .filter(|s| !s.is_empty());
    if let Some(level) = &effort {
        assert!(distribution.set_config("model-chat-completions", "effort", json!(level)));
    }
    if let Ok(items) = std::env::var("RAH_SOAK_MAX_ITEMS") {
        assert!(distribution.set_config(
            "context-default",
            "max_items",
            json!(items.parse::<usize>().unwrap())
        ));
    }
    if let Ok(step) = std::env::var("RAH_SOAK_WINDOW_STEP") {
        assert!(distribution.set_config(
            "context-default",
            "window_step_items",
            json!(step.parse::<usize>().unwrap())
        ));
    }
    let host = kernel(&distribution).await;
    let timing = probe(&host).await;
    let handle = host.handle();
    let id = new_session(&handle).await;
    let mut timings = Vec::new();
    let mut calls = 0;
    let mut correct = 0;
    let mut exact = 0;
    let (mut extensions, mut hits, mut unknown) = (0, 0, 0);
    let mut previous_reasoning = None;
    let started = Instant::now();
    // Four model context items per round cross a 200-item window at turn 51.
    let turns = std::env::var("RAH_SOAK_TURNS").map_or(64, |v| v.parse::<usize>().unwrap());
    assert!((2..=256).contains(&turns));
    // Change the synthetic answers without changing file names or prompts.
    let offset = std::env::var("RAH_SOAK_CODE_OFFSET").map_or(0, |v| v.parse::<u32>().unwrap());
    eprintln!("code_offset={offset} effort={effort:?}");
    for index in 0..turns {
        let file = format!("record-{index:02}.txt");
        let sequence = offset.wrapping_add(index as u32 + 1);
        let code = format!("R{:08X}", sequence.wrapping_mul(2654435761));
        std::fs::write(
            dir.workspace().join(&file),
            format!("Verification code: {code}\n"),
        )
        .unwrap();
        let prompt = format!(
            "Use fs.read exactly once on {file}. Reply only with the verification code from that file. Do not call other tools."
        );
        timing.lock().unwrap().next_turn();
        let now = Instant::now();
        let events = checked_turn(&handle, &id, &prompt, Some(&timing)).await;
        timings.push(now.elapsed().as_millis());
        let tools: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolRequested { tool_call, .. } => Some(tool_call),
                _ => None,
            })
            .collect();
        calls += tools.len();
        let matched = matches!(&tools[..], [tool] if tool.name.as_str() == "fs.read" && tool.input.0["path"] == file);
        let answer = matches!(events.last(), Some(AgentEvent::Completed {output,..})
            if output.message.content.trim() == code);
        correct += usize::from(answer);
        exact += usize::from(matched);
        let t = timing.lock().unwrap();
        eprintln!(
            "round={} elapsed_ms={} correct={answer} exact_call={matched} calls={} items={} assembly_us={} tool_response_ms={:?} first_text_ms={:?}",
            index + 1,
            timings[index],
            tools.len(),
            t.requests.last().unwrap().items,
            t.assembly_us,
            t.tool_response_ms,
            t.first_text_ms
        );
        for (i, sample) in t.requests.iter().enumerate() {
            if sample.extends_previous {
                extensions += 1;
                match sample.usage.cached_input_tokens {
                    Some(0) => {}
                    Some(_) => hits += 1,
                    None => unknown += 1,
                }
            }
            eprintln!(
                "round={} request={} items={} shared_items={} tools_changed={:?} input={:?} cached={:?} output={:?} extends_previous={} reasoning={} previous_reasoning={previous_reasoning:?}",
                index + 1,
                i + 1,
                sample.items,
                sample.shared_items,
                sample.tools_changed,
                sample.usage.input_tokens,
                sample.usage.cached_input_tokens,
                sample.usage.output_tokens,
                sample.extends_previous,
                sample.reasoning
            );
            // The next prompt includes this response's visible output.
            previous_reasoning = Some(sample.reasoning);
        }
    }
    check_log(&handle, &id, turns, calls).await;
    host.shutdown().await.unwrap();
    timings.sort_unstable();
    eprintln!("extensions={extensions} with_cached_tokens={hits} missing_cache_count={unknown}");
    eprintln!(
        "model={model} turns={turns} correct={correct} exact_calls={exact} calls={calls} total={:?} p50_ms={} p95_ms={} max_ms={}",
        started.elapsed(),
        timings[turns.div_ceil(2) - 1],
        timings[(turns * 95).div_ceil(100) - 1],
        timings[turns - 1]
    );
    assert_eq!((correct, exact), (turns, turns));
}
