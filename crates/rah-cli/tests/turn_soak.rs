//! Opt-in sustained turn checks. All files and logs belong to temporary homes.
mod common;

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use common::{TempDir, headless, kernel, new_session, turn_with};
use futures::future::join_all;
use rah_api::{CancellationToken, KernelHandle, session::SESSION};
use rah_protocol::{AgentEvent, SessionEntry, SessionId, ToolEffect};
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

async fn checked_turn(handle: &KernelHandle, id: &SessionId, prompt: &str) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let events = tokio::time::timeout(
        Duration::from_secs(90),
        turn_with(handle, id, prompt, cancel),
    )
    .await
    .expect("turn timed out");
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
                    let events = checked_turn(&handle, &id, &prompt).await;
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
    items: usize,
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
            t.items = request.items.len();
            std::future::ready(request)
        });
        let timing = self.1.clone();
        scope.on::<rah_api::agent_loop::TurnEvent>(move |event| {
            let mut t = timing.lock().unwrap();
            match event.event {
                AgentEvent::ModelRequestStarted { .. } => t.model = Some(Instant::now()),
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

#[tokio::test]
#[ignore = "live read-only turns, requires RAH_SMALL_MODEL and RAH_SMALL_MODEL_PORT on loopback"]
async fn live_sustained_reads() {
    let port: u16 = std::env::var("RAH_SMALL_MODEL_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let model = std::env::var("RAH_SMALL_MODEL").unwrap();
    assert!(port > 0 && !model.is_empty());
    let dir = TempDir::new("live-soak");
    let mut distribution = isolated(&dir);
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
    let handle = host.handle();
    let id = new_session(&handle).await;
    let mut timings = Vec::new();
    let mut calls = 0;
    let mut correct = 0;
    let mut exact = 0;
    let started = Instant::now();
    // Four model context items per round cross the default 200-item window.
    let turns = std::env::var("RAH_SOAK_TURNS").map_or(64, |v| v.parse::<usize>().unwrap());
    assert!((2..=256).contains(&turns));
    for index in 0..turns {
        let file = format!("record-{index:02}.txt");
        let code = format!("R{:08X}", (index as u32 + 1).wrapping_mul(2654435761));
        std::fs::write(
            dir.workspace().join(&file),
            format!("Verification code: {code}\n"),
        )
        .unwrap();
        let prompt = format!(
            "Use fs.read exactly once on {file}. Reply only with the verification code from that file. Do not call other tools."
        );
        *timing.lock().unwrap() = Timing::default();
        let now = Instant::now();
        let events = checked_turn(&handle, &id, &prompt).await;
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
            t.items,
            t.assembly_us,
            t.tool_response_ms,
            t.first_text_ms
        );
    }
    check_log(&handle, &id, turns, calls).await;
    host.shutdown().await.unwrap();
    timings.sort_unstable();
    eprintln!(
        "model={model} turns={turns} correct={correct} exact_calls={exact} calls={calls} total={:?} p50_ms={} p95_ms={} max_ms={}",
        started.elapsed(),
        timings[turns.div_ceil(2) - 1],
        timings[(turns * 95).div_ceil(100) - 1],
        timings[turns - 1]
    );
    assert_eq!((correct, exact), (turns, turns));
}
