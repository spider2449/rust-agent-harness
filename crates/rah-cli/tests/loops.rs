//! P6 acceptance for replaceable loops: `loop-plan` runs where `loop-react`
//! ran, from configuration or swapped at runtime, on the same sessions.

mod common;

use common::{TempDir, entries, headless, kernel, kinds, new_session, reply, turn};
use rah_api::{
    PluginId,
    admin::{ADMIN, MountRequest},
};
use rah_protocol::AgentEvent;
use serde_json::{Value, json};

fn answer(events: &[AgentEvent]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Completed { output, .. } => Some(output.message.content.clone()),
            _ => None,
        })
        .expect("the turn completed")
}

#[tokio::test]
async fn loop_plan_plans_then_executes_with_tools() {
    let dir = TempDir::new("loop-plan");
    let mut distribution = headless(&dir);
    for spec in &mut distribution.plugin {
        if spec.kind == "loop-react" {
            spec.kind = "loop-plan".into();
        }
    }
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let events = turn(&handle, &session, "hello").await;
    // The plan request carries the system prompt and the planning instruction.
    assert!(
        reply(&events).starts_with("[model-mock] you said: hello (2 earlier items)"),
        "{}",
        reply(&events)
    );
    assert_eq!(answer(&events), "[model-mock] echo returned: hello");
    assert_eq!(
        kinds(&events),
        [
            "started",
            "model",
            "model",
            "tool-requested",
            "tool-started",
            "tool-finished",
            "model",
            "completed"
        ]
    );
    assert_eq!(
        entries(&handle, &session).await,
        [
            "turn-started",
            "assistant",
            "tool-call",
            "tool-result",
            "assistant",
            "turn-completed"
        ]
    );
}

#[tokio::test]
async fn the_loop_can_be_swapped_at_runtime_on_the_same_session() {
    let dir = TempDir::new("loop-swap");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    assert_eq!(
        answer(&turn(&handle, &session, "first").await),
        "[model-mock] echo returned: first"
    );

    let admin = handle.get(ADMIN).unwrap();
    let (id, _) = admin
        .replace(
            &PluginId::new("loop-react"),
            MountRequest {
                kind: "loop-plan".into(),
                config: Value::Null,
                ..MountRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(id.as_str(), "loop-plan");
    let events = turn(&handle, &session, "/notool second").await;
    // Planning sees the earlier turn plus its instruction.
    assert!(
        reply(&events).contains("(7 earlier items)"),
        "{}",
        reply(&events)
    );
    assert!(
        answer(&events).starts_with("[model-mock] you said: second"),
        "{}",
        answer(&events)
    );
    assert_eq!(entries(&handle, &session).await.len(), 5 + 4);
}

/// Records how many tools each model request offers.
struct RequestTools {
    manifest: rah_api::PluginManifest,
    seen: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
}

#[rah_api::async_trait]
impl rah_api::Plugin for RequestTools {
    fn manifest(&self) -> &rah_api::PluginManifest {
        &self.manifest
    }

    async fn apply(&self, scope: &mut rah_api::Scope) -> Result<(), rah_api::PluginError> {
        let seen = self.seen.clone();
        scope.hook_waterfall::<rah_api::hooks::ModelBeforeRequest, _, _>(-100, move |request| {
            seen.lock().unwrap().push(request.tools.len());
            async move { request }
        });
        Ok(())
    }
}

/// Boots `loop_kind` with `config`, records the tools offered per request,
/// and runs one turn that uses up the tool rounds.
async fn exhaust(
    loop_kind: &str,
    config: Value,
) -> (Vec<AgentEvent>, Vec<&'static str>, Vec<usize>) {
    let dir = TempDir::new(&format!("{loop_kind}-exhaust"));
    let mut distribution = headless(&dir);
    for spec in &mut distribution.plugin {
        if spec.kind == "loop-react" {
            spec.kind = loop_kind.into();
            spec.config = config.clone();
        }
    }
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    kernel
        .mount(
            std::sync::Arc::new(RequestTools {
                manifest: rah_api::PluginManifest::new("request-tools", "0"),
                seen: seen.clone(),
            }),
            rah_api::MountOptions::default(),
        )
        .await
        .unwrap();
    let session = new_session(&handle).await;
    let events = turn(&handle, &session, "hello").await;
    let entries = entries(&handle, &session).await;
    let seen = seen.lock().unwrap().clone();
    (events, entries, seen)
}

#[tokio::test]
async fn loop_react_answers_without_tools_once_its_rounds_are_used_up() {
    // The mock requests `echo` in the only tool round; the extra round
    // offers no tools and ends on the limit note, which the mock answers
    // with `ready`.
    let (events, entries, tools) = exhaust("loop-react", json!({ "max_rounds": 1 })).await;
    assert_eq!(answer(&events), "[model-mock] ready");
    assert!(
        tools.len() == 2 && tools[0] > 0 && tools[1] == 0,
        "{tools:?}"
    );
    // The note is not recorded; the answer is.
    assert_eq!(
        entries,
        [
            "turn-started",
            "tool-call",
            "tool-result",
            "assistant",
            "turn-completed"
        ]
    );
}

#[tokio::test]
async fn loop_plan_ends_a_step_without_tools_once_its_rounds_are_used_up() {
    let (events, entries, tools) = exhaust("loop-plan", json!({ "max_rounds_per_step": 1 })).await;
    assert_eq!(answer(&events), "[model-mock] ready");
    // Plan (no tools), one tool round, then the extra round without tools.
    assert!(
        tools.len() == 3 && tools[0] == 0 && tools[1] > 0 && tools[2] == 0,
        "{tools:?}"
    );
    assert_eq!(
        entries,
        [
            "turn-started",
            "assistant",
            "tool-call",
            "tool-result",
            "assistant",
            "turn-completed"
        ]
    );
}

#[tokio::test]
async fn both_loops_stop_repeated_tool_results_and_allow_progress() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use rah_api::{
        CancellationToken, MountOptions, Plugin, PluginError, PluginManifest, Scope, async_trait,
        model::{MODEL, ModelError, ModelProvider, ModelStream},
        tools::{Tool, ToolContext, ToolError, provide_tools},
    };
    use rah_protocol::{
        ContextItem, ModelEvent, ModelRequest, PermissionLevel, ToolContent, ToolDefinition,
        ToolName, ToolOutput,
    };

    #[derive(Clone, Copy, Debug)]
    enum Pattern {
        Error,
        Stable,
        UnsolicitedFinalCall,
        Alternating,
        Batch,
        ChangedArguments,
        ChangedOutput,
        Uncertain,
        RepairedUncertain,
        RepairedBatch,
    }

    struct Probe {
        pattern: Pattern,
        executions: AtomicUsize,
    }

    #[async_trait]
    impl Tool for Probe {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: ToolName::new("test.loop_probe"),
                description: "A deterministic loop test tool".into(),
                input_schema: json!({"type":"object","properties":{"variant":{"type":"integer"}}}),
                permission: if matches!(
                    self.pattern,
                    Pattern::Uncertain | Pattern::RepairedUncertain | Pattern::RepairedBatch
                ) {
                    PermissionLevel::Write
                } else {
                    PermissionLevel::None
                },
            }
        }

        async fn call(&self, args: Value, _: ToolContext) -> Result<ToolOutput, ToolError> {
            let runs = self.executions.fetch_add(1, Ordering::SeqCst) + 1;
            let output = match self.pattern {
                Pattern::Uncertain | Pattern::RepairedUncertain | Pattern::RepairedBatch => {
                    if args["variant"] != 0 {
                        return Err(ToolError::InvalidInput("expected repaired integer".into()));
                    }
                    return Err(ToolError::Execution("unknown effect".into()));
                }
                Pattern::Error | Pattern::Alternating => {
                    return Err(ToolError::InvalidInput("same failure".into()));
                }
                Pattern::ChangedArguments if args["variant"] == 0 => {
                    return Err(ToolError::InvalidInput("try a different argument".into()));
                }
                Pattern::Batch => args["variant"].to_string(),
                Pattern::ChangedOutput => runs.to_string(),
                _ => "same output".into(),
            };
            Ok(ToolOutput {
                content: vec![ToolContent::Text(output)],
                is_error: false,
            })
        }
    }

    struct LoopFixture(PluginManifest, Arc<Probe>);

    #[async_trait]
    impl Plugin for LoopFixture {
        fn manifest(&self) -> &PluginManifest {
            &self.0
        }

        async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
            scope.provide(MODEL, self.1.clone() as Arc<dyn ModelProvider>)?;
            provide_tools(scope, vec![self.1.clone()])?;
            Ok(())
        }
    }

    #[async_trait]
    impl ModelProvider for Probe {
        async fn stream(
            &self,
            request: ModelRequest,
            _: CancellationToken,
        ) -> Result<ModelStream, ModelError> {
            let has_note = |needle: &str| {
                request.items.iter().any(
                    |item| matches!(item, ContextItem::System { text } if text.contains(needle)),
                )
            };
            let runs = self.executions.load(Ordering::SeqCst);
            if matches!(self.pattern, Pattern::RepairedBatch) && !request.tools.is_empty() {
                let calls = [json!(0), json!("0")]
                    .into_iter()
                    .enumerate()
                    .map(|(i, variant)| {
                        Ok(ModelEvent::ToolCall {
                            call_id: format!("batch-{i}"),
                            name: ToolName::new("test.loop_probe"),
                            arguments: json!({"variant":variant}),
                        })
                    })
                    .chain([Ok(ModelEvent::Completed)]);
                return Ok(Box::pin(futures::stream::iter(calls)));
            }
            if matches!(self.pattern, Pattern::Batch) && !request.tools.is_empty() {
                if runs > 0 {
                    assert!(matches!(
                        request.items.as_slice(),
                        [
                            ..,
                            ContextItem::ToolCall { .. },
                            ContextItem::ToolCall { .. },
                            ContextItem::ToolResult { .. },
                            ContextItem::ToolResult { .. }
                        ]
                    ));
                }
                let calls = (0..2)
                    .map(move |variant| {
                        Ok(ModelEvent::ToolCall {
                            call_id: format!("probe-{runs}-{variant}"),
                            name: ToolName::new("test.loop_probe"),
                            arguments: json!({"variant":variant}),
                        })
                    })
                    .chain([Ok(ModelEvent::Completed)]);
                return Ok(Box::pin(futures::stream::iter(calls)));
            }
            let event = if request.tools.is_empty() {
                let text = if has_note("Before acting, write a short numbered plan") {
                    "1. Run the probe\n2. Report the result"
                } else if has_note("may have taken effect") {
                    assert!(
                        request.items.iter().any(|item| matches!(item,
                        ContextItem::ToolResult { output, .. } if matches!(output.content.first(),
                        Some(ToolContent::Text(message)) if message.contains("Effect uncertain"))))
                    );
                    "stopped after uncertain effect"
                } else {
                    assert!(has_note("returned the same results for three rounds"));
                    if matches!(self.pattern, Pattern::UnsolicitedFinalCall)
                        && !has_note("Tools are disabled")
                    {
                        return Ok(Box::pin(futures::stream::iter([
                            Ok(ModelEvent::ToolCall {
                                call_id: "blocked".into(),
                                name: ToolName::new("test.loop_probe"),
                                arguments: json!({"variant": 1}),
                            }),
                            Ok(ModelEvent::Completed),
                        ])));
                    }
                    "stopped after repeated results"
                };
                ModelEvent::TextDelta { text: text.into() }
            } else if matches!(self.pattern, Pattern::ChangedOutput) && runs == 6
                || matches!(self.pattern, Pattern::ChangedArguments) && runs == 4
            {
                ModelEvent::TextDelta {
                    text: "finished with progress".into(),
                }
            } else {
                let variant = match self.pattern {
                    Pattern::Alternating => runs % 2,
                    Pattern::ChangedArguments => usize::from(runs >= 3),
                    _ => 0,
                };
                ModelEvent::ToolCall {
                    call_id: format!("probe-{runs}"),
                    name: ToolName::new("test.loop_probe"),
                    arguments: if matches!(self.pattern, Pattern::RepairedUncertain) && runs == 0 {
                        json!({"variant": "0"})
                    } else {
                        json!({"variant": variant})
                    },
                }
            };
            Ok(Box::pin(futures::stream::iter([
                Ok(event),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    for loop_kind in ["loop-react", "loop-plan"] {
        for (pattern, expected_calls, expected_answer) in [
            (Pattern::Error, 4, "stopped after repeated results"),
            (Pattern::Batch, 8, "stopped after repeated results"),
            (Pattern::Stable, 4, "stopped after repeated results"),
            (
                Pattern::UnsolicitedFinalCall,
                4,
                "stopped after repeated results",
            ),
            (Pattern::Alternating, 5, "stopped after repeated results"),
            (Pattern::ChangedArguments, 4, "finished with progress"),
            (Pattern::ChangedOutput, 6, "finished with progress"),
            (Pattern::Uncertain, 1, "stopped after uncertain effect"),
            (Pattern::RepairedBatch, 1, "stopped after uncertain effect"),
            (
                Pattern::RepairedUncertain,
                1,
                "stopped after uncertain effect",
            ),
        ] {
            let dir = TempDir::new(&format!("tool-progress-{loop_kind}-{pattern:?}"));
            let mut distribution = headless(&dir);
            // Keep background title generation out of the scripted model.
            distribution
                .plugin
                .retain(|spec| spec.kind != "session-titles");
            for spec in &mut distribution.plugin {
                if spec.kind == "loop-react" {
                    spec.kind = loop_kind.into();
                }
            }
            distribution.set_config(
                "policy-authority",
                "decisions",
                json!({"test.loop_probe": "allow"}),
            );
            let kernel = kernel(&distribution).await;
            kernel.unmount(&"model-mock".into()).await.unwrap();
            let probe = Arc::new(Probe {
                pattern,
                executions: AtomicUsize::new(0),
            });
            kernel
                .mount(
                    Arc::new(LoopFixture(
                        PluginManifest::new("loop-fixture", "1").provides(["model", "tools"]),
                        probe.clone(),
                    )),
                    MountOptions::default(),
                )
                .await
                .unwrap();
            let handle = kernel.handle();
            let session = new_session(&handle).await;
            let events = turn(&handle, &session, "Run the tool and report.").await;
            assert_eq!(answer(&events), expected_answer, "{loop_kind} {pattern:?}");
            assert_eq!(probe.executions.load(Ordering::SeqCst), expected_calls);
            if matches!(pattern, Pattern::UnsolicitedFinalCall) {
                assert_eq!(
                    kinds(&events)
                        .iter()
                        .filter(|&&kind| kind == "retry")
                        .count(),
                    1
                );
            }
            if matches!(pattern, Pattern::RepairedUncertain) {
                let records = handle.get(SESSION).unwrap().read(&session).await.unwrap();
                assert!(records.iter().any(|record| matches!(&record.entry,
                    SessionEntry::ToolCall { arguments, .. } if arguments["variant"] == "0")));
            }
            if matches!(pattern, Pattern::Batch) {
                let records = handle
                    .get(rah_api::session::SESSION)
                    .unwrap()
                    .read(&session)
                    .await
                    .unwrap();
                let items = rah_api::session::rebuild_context(&records);
                let groups = items
                    .windows(4)
                    .filter(|w| {
                        matches!(
                            w,
                            [
                                ContextItem::ToolCall { .. },
                                ContextItem::ToolCall { .. },
                                ContextItem::ToolResult { .. },
                                ContextItem::ToolResult { .. }
                            ]
                        )
                    })
                    .count();
                assert_eq!(groups, 4);
            }
            let history = entries(&handle, &session).await;
            for kind in ["tool-call", "tool-result"] {
                assert_eq!(
                    history.iter().filter(|&&entry| entry == kind).count(),
                    expected_calls,
                    "{loop_kind} {pattern:?}: {history:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_large_catalog_keeps_earlier_selected_schemas_in_the_same_turn() {
    use std::sync::{Arc, Mutex};

    use rah_api::{
        CancellationToken, MountOptions, Plugin, PluginError, PluginManifest, Scope, async_trait,
        model::{MODEL, ModelError, ModelProvider, ModelStream},
    };
    use rah_protocol::{ModelEvent, ModelRequest, ToolName};

    struct SelectingModel {
        manifest: PluginManifest,
        offered: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait]
    impl Plugin for SelectingModel {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
            scope.provide(
                MODEL,
                Arc::new(Self {
                    manifest: self.manifest.clone(),
                    offered: self.offered.clone(),
                }),
            )?;
            Ok(())
        }
    }

    #[async_trait]
    impl ModelProvider for SelectingModel {
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelStream, ModelError> {
            let mut offered = self.offered.lock().unwrap();
            let call = match offered.len() {
                0 => {
                    let selector = request
                        .tools
                        .iter()
                        .find(|tool| tool.name.as_str() == "tools.select")
                        .unwrap();
                    let index = selector.input_schema["properties"]["names"]["items"]["enum"]
                        .as_array()
                        .unwrap();
                    assert!(index.contains(&json!("echo")) && index.contains(&json!("repo.list")));
                    ModelEvent::ToolCall {
                        call_id: "select".into(),
                        name: ToolName::new("tools.select"),
                        arguments: json!({"names": ["echo"]}),
                    }
                }
                1 => ModelEvent::ToolCall {
                    call_id: "select-list".into(),
                    name: ToolName::new("tools.select"),
                    arguments: json!({"names": ["repo.list"]}),
                },
                2 => ModelEvent::ToolCall {
                    call_id: "echo".into(),
                    name: ToolName::new("echo"),
                    arguments: json!({"text": "selected"}),
                },
                _ => ModelEvent::TextDelta {
                    text: "done".into(),
                },
            };
            offered.push(
                request
                    .tools
                    .iter()
                    .map(|tool| tool.name.to_string())
                    .collect(),
            );
            Ok(Box::pin(futures::stream::iter([
                Ok(call),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    let dir = TempDir::new("large-tool-catalog");
    let mut distribution = headless(&dir);
    let context = distribution
        .plugin
        .iter_mut()
        .find(|spec| spec.kind == "context-default")
        .unwrap();
    context.config["tool_catalog_bytes"] = json!(4096);
    let kernel = kernel(&distribution).await;
    kernel.unmount(&PluginId::new("model-mock")).await.unwrap();
    let offered = Arc::new(Mutex::new(Vec::new()));
    kernel
        .mount(
            Arc::new(SelectingModel {
                manifest: PluginManifest::new("selecting-model", "1").provides(["model"]),
                offered: offered.clone(),
            }),
            MountOptions::default(),
        )
        .await
        .unwrap();
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let events = turn(&handle, &session, "Repeat a word").await;
    assert_eq!(answer(&events), "done");
    assert_eq!(
        *offered.lock().unwrap(),
        [
            vec!["tools.select", "skills.load"],
            vec!["tools.select", "echo", "skills.load"],
            vec![
                "tools.select",
                "echo",
                "fs.read",
                "repo.list",
                "skills.load"
            ],
            vec![
                "tools.select",
                "echo",
                "fs.read",
                "repo.list",
                "skills.load"
            ]
        ]
    );
    assert!(events.iter().any(|event| matches!(event, AgentEvent::ToolFinished { output, .. } if output.content == vec![rah_protocol::ToolContent::Text("selected".into())])));
}

/// Provides `gate`, a tool that returns only once it is opened.
struct GateTool {
    manifest: rah_api::PluginManifest,
    open: std::sync::Arc<tokio::sync::Notify>,
}

struct Gate(std::sync::Arc<tokio::sync::Notify>);

#[rah_api::async_trait]
impl rah_api::tools::Tool for Gate {
    fn definition(&self) -> rah_protocol::ToolDefinition {
        rah_protocol::ToolDefinition {
            name: rah_protocol::ToolName::new("gate"),
            description: "returns once the test opens it".into(),
            input_schema: json!({"type": "object"}),
            permission: rah_protocol::PermissionLevel::None,
        }
    }

    async fn call(
        &self,
        _input: Value,
        _cx: rah_api::tools::ToolContext,
    ) -> Result<rah_protocol::ToolOutput, rah_api::tools::ToolError> {
        self.0.notified().await;
        Ok(rah_protocol::ToolOutput {
            content: vec![rah_protocol::ToolContent::Text("opened".into())],
            is_error: false,
        })
    }
}

#[rah_api::async_trait]
impl rah_api::Plugin for GateTool {
    fn manifest(&self) -> &rah_api::PluginManifest {
        &self.manifest
    }

    async fn apply(&self, scope: &mut rah_api::Scope) -> Result<(), rah_api::PluginError> {
        let gate = std::sync::Arc::new(Gate(self.open.clone()));
        rah_api::tools::provide_tools(scope, vec![gate])?;
        Ok(())
    }
}

/// `ToolStarted` arrives while the tool runs, not after it returned: the
/// gate opens only once the event was seen.
#[tokio::test]
async fn both_loops_pin_the_workspace_and_accept_steering_while_a_tool_runs() {
    use futures::StreamExt;
    use rah_api::agent_loop::{LOOP, TurnRequest};

    for loop_kind in ["loop-react", "loop-plan"] {
        let dir = TempDir::new(&format!("tool-started-{loop_kind}"));
        let mut distribution = headless(&dir);
        for spec in &mut distribution.plugin {
            if spec.kind == "loop-react" {
                spec.kind = loop_kind.into();
            }
        }
        distribution.set_config("policy-authority", "decisions", json!({"gate": "allow"}));
        let peer = kernel(&distribution).await;
        let kernel = kernel(&distribution).await;
        let open = std::sync::Arc::new(tokio::sync::Notify::new());
        let gate = GateTool {
            manifest: rah_api::PluginManifest::new("gate", "1").provides(["tools"]),
            open: open.clone(),
        };
        kernel
            .mount(std::sync::Arc::new(gate), rah_api::MountOptions::default())
            .await
            .unwrap();
        let handle = kernel.handle();
        let session = new_session(&handle).await;
        let (mut events, steering) = handle.get(LOOP).unwrap().run_steerable_turn(TurnRequest {
            origin: rah_api::agent_loop::TurnOrigin::User,
            session: session.clone(),
            input: "/call gate {}".into(),
            cancel: rah_api::CancellationToken::new(),
        });
        let steering = steering.unwrap();
        let other = dir.0.join("other");
        std::fs::create_dir(&other).unwrap();
        let admin = handle.get(ADMIN).unwrap();
        let mut seen = Vec::new();
        let mut receipt = None;
        let run = async {
            while let Some(event) = events.next().await {
                match &event {
                    AgentEvent::ToolStarted { .. } => {
                        assert!(admin.set_workspace(&other).await.is_err());
                        let peer = peer.handle();
                        let denied = turn(&peer, &session, "/notool competing").await;
                        assert!(
                            matches!(&denied[..], [AgentEvent::Failed { message, .. }] if message.contains("in use"))
                        );
                        assert!(matches!(
                            peer.get(SESSION).unwrap().delete(&session).await,
                            Err(SessionError::Busy(_))
                        ));
                        let mut pending = steering.send("/notool revised direction").unwrap();
                        assert_eq!(
                            pending.try_recv(),
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                        );
                        receipt = Some(pending);
                        open.notify_one();
                    }
                    AgentEvent::ToolFinished { output, .. } => {
                        assert!(!output.is_error, "{output:?}");
                    }
                    _ => {}
                }
                seen.push(event);
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), run)
            .await
            .unwrap_or_else(|_| panic!("{loop_kind}: no ToolStarted while the tool ran"));
        let kinds = kinds(&seen);
        assert!(kinds.contains(&"tool-started"), "{loop_kind}: {kinds:?}");
        assert_eq!(kinds.last(), Some(&"completed"), "{loop_kind}: {kinds:?}");
        receipt.unwrap().await.unwrap();
        assert!(
            answer(&seen).contains("you said: revised direction"),
            "{loop_kind}"
        );
        let records = handle.get(SESSION).unwrap().read(&session).await.unwrap();
        let SessionEntry::TurnStarted { turn: turn_id, .. } = &records[0].entry else {
            panic!("no turn start")
        };
        let guidance = records.iter().position(|record| matches!(&record.entry, SessionEntry::UserMessage { turn, input } if turn == turn_id && input == "/notool revised direction")).unwrap();
        assert!(matches!(
            records[guidance - 1].entry,
            SessionEntry::ToolResult { .. }
        ));
        let context = rah_api::session::rebuild_context(&records);
        assert!(context.iter().any(|item| matches!(item, rah_protocol::ContextItem::UserGuidance { text } if text == "/notool revised direction")));
        assert!(matches!(
            steering.send("too late"),
            Err(rah_api::agent_loop::SteeringError::Closed)
        ));
        let resumed = turn(&peer.handle(), &session, "/notool resumed").await;
        assert!(matches!(resumed.last(), Some(AgentEvent::Completed { .. })));
        admin.set_workspace(&other).await.unwrap();
        let before = entries(&handle, &session).await;
        let refused = turn(&handle, &session, "/call fs.read {}").await;
        assert!(
            matches!(&refused[..], [AgentEvent::Failed { message, .. }] if message.contains("workspace"))
        );
        assert_eq!(entries(&handle, &session).await, before);
        admin.set_workspace(&dir.workspace()).await.unwrap();
        assert!(matches!(
            turn(&handle, &session, "hello").await.last(),
            Some(AgentEvent::Completed { .. })
        ));
    }
}

#[tokio::test]
async fn planning_and_execution_keep_their_instruction_when_history_is_trimmed() {
    use rah_protocol::ContextItem;
    use std::sync::{Arc, Mutex};
    let dir = TempDir::new("plan-trim");
    let mut distribution = headless(&dir);
    distribution.set_config("context-default", "max_items", json!(1));
    distribution
        .plugin
        .iter_mut()
        .find(|spec| spec.kind == "loop-react")
        .unwrap()
        .kind = "loop-plan".into();
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    turn(&handle, &session, "/notool first").await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let release = Arc::new(tokio::sync::Notify::new());
    release.notify_one();
    kernel
        .mount(
            Arc::new(RequestGate {
                manifest: rah_api::PluginManifest::new("capture-plan", "1"),
                ready: Arc::new(tokio::sync::Notify::new()),
                release,
                requests: requests.clone(),
            }),
            rah_api::MountOptions::default(),
        )
        .await
        .unwrap();
    let events = turn(&handle, &session, "/notool fresh").await;
    assert!(answer(&events).contains("fresh"));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .items
            .iter()
            .any(|i| matches!(i, ContextItem::System { text } if text.contains("Before acting")))
    );
    assert!(
        requests[1]
            .items
            .iter()
            .any(|i| matches!(i, ContextItem::System { text }
                if text.contains("Execute step 1 of 1") && text.matches("fresh").count() == 1))
    );
}

/// Holds the first request so guidance arrives before a text-only reply.
struct RequestGate {
    manifest: rah_api::PluginManifest,
    ready: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
    requests: std::sync::Arc<std::sync::Mutex<Vec<rah_protocol::ModelRequest>>>,
}

#[rah_api::async_trait]
impl rah_api::Plugin for RequestGate {
    fn manifest(&self) -> &rah_api::PluginManifest {
        &self.manifest
    }

    async fn apply(&self, scope: &mut rah_api::Scope) -> Result<(), rah_api::PluginError> {
        let first = std::sync::Mutex::new(Some((self.ready.clone(), self.release.clone())));
        let requests = self.requests.clone();
        scope.hook_waterfall::<rah_api::hooks::ModelBeforeRequest, _, _>(-100, move |request| {
            let first = first.lock().unwrap().take();
            requests.lock().unwrap().push(request.clone());
            async move {
                if let Some((ready, release)) = first {
                    ready.notify_one();
                    release.notified().await;
                }
                request
            }
        });
        Ok(())
    }
}

#[tokio::test]
async fn steering_continues_a_turn_even_when_the_current_reply_has_no_tools() {
    use futures::StreamExt;
    use rah_api::agent_loop::{LOOP, TurnOrigin, TurnRequest};

    let dir = TempDir::new("steer-text-only");
    let kernel = kernel(&headless(&dir)).await;
    let ready = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    kernel
        .mount(
            std::sync::Arc::new(RequestGate {
                manifest: rah_api::PluginManifest::new("request-gate", "1"),
                ready: ready.clone(),
                release: release.clone(),
                requests: Default::default(),
            }),
            rah_api::MountOptions::default(),
        )
        .await
        .unwrap();
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let (events, steering) = handle.get(LOOP).unwrap().run_steerable_turn(TurnRequest {
        origin: TurnOrigin::User,
        session: session.clone(),
        input: "/notool first".into(),
        cancel: rah_api::CancellationToken::new(),
    });
    let steering = steering.unwrap();
    let events: Vec<AgentEvent> = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        ready.notified().await;
        let receipt = steering.send("/notool second").unwrap();
        release.notify_one();
        receipt.await.unwrap();
        events.collect().await
    })
    .await
    .unwrap();
    let text = answer(&events);
    assert!(
        text.contains("you said: first") && text.contains("you said: second"),
        "{text}"
    );
    assert_eq!(
        entries(&handle, &session).await,
        [
            "turn-started",
            "assistant",
            "user-message",
            "assistant",
            "turn-completed"
        ]
    );
}

#[tokio::test]
async fn steering_during_planning_keeps_the_plan_in_the_execution_request() {
    use futures::StreamExt;
    use rah_api::agent_loop::{LOOP, TurnOrigin, TurnRequest};
    use rah_protocol::ContextItem;

    let dir = TempDir::new("steer-during-planning");
    let mut distribution = headless(&dir);
    let spec = distribution
        .plugin
        .iter_mut()
        .find(|spec| spec.kind == "loop-react")
        .unwrap();
    spec.kind = "loop-plan".into();
    let kernel = kernel(&distribution).await;
    let ready = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    kernel
        .mount(
            std::sync::Arc::new(RequestGate {
                manifest: rah_api::PluginManifest::new("request-gate", "1"),
                ready: ready.clone(),
                release: release.clone(),
                requests: requests.clone(),
            }),
            rah_api::MountOptions::default(),
        )
        .await
        .unwrap();
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let (events, steering) = handle.get(LOOP).unwrap().run_steerable_turn(TurnRequest {
        origin: TurnOrigin::User,
        session,
        input: "/notool original plan marker".into(),
        cancel: rah_api::CancellationToken::new(),
    });
    let events: Vec<_> = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        ready.notified().await;
        let receipt = steering.unwrap().send("/notool revised direction").unwrap();
        release.notify_one();
        receipt.await.unwrap();
        events.collect().await
    })
    .await
    .unwrap();
    assert!(answer(&events).contains("you said: revised direction"));
    let requests = requests.lock().unwrap();
    assert!(requests[1].items.iter().any(|item| matches!(
        item, ContextItem::System { text } if text.contains("Earlier plan:\n[model-mock] you said: original plan marker")
    )));
}

/// Inject failures on either side of the durable TurnStarted write.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StartFault {
    None,
    WrongWorkspace,
    BeforeAppend,
    AfterAppend,
}

struct ControlledLog {
    manifest: rah_api::PluginManifest,
    log: std::sync::Arc<dyn rah_api::session::SessionLog>,
}

#[rah_api::async_trait]
impl rah_api::Plugin for ControlledLog {
    fn manifest(&self) -> &rah_api::PluginManifest {
        &self.manifest
    }
    async fn apply(&self, scope: &mut rah_api::Scope) -> Result<(), rah_api::PluginError> {
        scope.provide(rah_api::session::SESSION, self.log.clone())?;
        Ok(())
    }
}

struct FaultyStarts {
    inner: std::sync::Arc<dyn rah_api::session::SessionLog>,
    fault: std::sync::Arc<std::sync::Mutex<StartFault>>,
}
use rah_api::session::{SESSION, SessionError, SessionLog};
use rah_protocol::{SessionEntry, SessionId, SessionInfo, SessionRecord};
#[rah_api::async_trait]
impl SessionLog for FaultyStarts {
    async fn create(&self) -> Result<SessionInfo, SessionError> {
        self.inner.create().await
    }
    async fn read(&self, id: &SessionId) -> Result<Vec<SessionRecord>, SessionError> {
        self.inner.read(id).await
    }
    async fn fork(&self, id: &SessionId, at: u64) -> Result<SessionInfo, SessionError> {
        self.inner.fork(id, at).await
    }
    async fn list(&self) -> Result<Vec<SessionInfo>, SessionError> {
        self.inner.list().await
    }
    async fn turn_history(
        &self,
        id: &SessionId,
    ) -> Result<(Vec<SessionRecord>, Option<String>), SessionError> {
        let (records, mut root) = self.inner.turn_history(id).await?;
        if *self.fault.lock().unwrap() == StartFault::WrongWorkspace {
            root = Some("inactive-workspace".into());
        }
        Ok((records, root))
    }
    async fn append(&self, id: &SessionId, entry: SessionEntry) -> Result<u64, SessionError> {
        let fault = if matches!(entry, SessionEntry::TurnStarted { .. }) {
            *self.fault.lock().unwrap()
        } else {
            StartFault::None
        };
        if fault == StartFault::BeforeAppend {
            return Err(SessionError::Io("injected before append".into()));
        }
        let seq = self.inner.append(id, entry).await?;
        if fault == StartFault::AfterAppend {
            return Err(SessionError::Io("injected after append".into()));
        }
        Ok(seq)
    }
}

#[tokio::test]
async fn user_turns_record_undo_notes_once_across_admission_and_append_failures() {
    use futures::StreamExt;
    use rah_api::agent_loop::{LOOP, TurnOrigin, TurnRequest};
    use std::sync::{Arc, Mutex};
    for kind in ["loop-react", "loop-plan"] {
        let dir = TempDir::new(&format!("notes-{kind}"));
        let mut distribution = headless(&dir);
        distribution.set_config("policy-authority", "approve", json!(["repo.create-file"]));
        let kernel = kernel(&distribution).await;
        let handle = kernel.handle();
        let inner = handle.get(SESSION).unwrap();
        let fault = Arc::new(Mutex::new(StartFault::None));
        kernel
            .mount(
                Arc::new(ControlledLog {
                    manifest: rah_api::PluginManifest::new("controlled-log", "1")
                        .provides(["session"]),
                    log: Arc::new(FaultyStarts {
                        inner: inner.clone(),
                        fault: fault.clone(),
                    }),
                }),
                Default::default(),
            )
            .await
            .unwrap();
        handle
            .get(ADMIN)
            .unwrap()
            .mount(MountRequest {
                kind: kind.into(),
                id: Some("notes-loop".into()),
                bind: [("session".into(), "controlled-log".into())].into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let agent = handle.get_instance(LOOP, "notes-loop").unwrap();
        for failure in [StartFault::BeforeAppend, StartFault::AfterAppend] {
            let sid = new_session(&handle).await;
            turn(
                &handle,
                &sid,
                r#"/call repo.create-file {"path":"note.txt","content":"note"}"#,
            )
            .await;
            rah_api::undo::undo_newest(&handle, &sid)
                .await
                .unwrap()
                .unwrap();
            let start = |origin, input: &str| {
                agent.run_turn(TurnRequest {
                    origin,
                    session: sid.clone(),
                    input: input.into(),
                    cancel: Default::default(),
                })
            };
            let background = start(TurnOrigin::Background, "background");
            let busy: Vec<_> = start(TurnOrigin::User, "busy").collect().await;
            assert!(matches!(busy.as_slice(), [AgentEvent::Failed { .. }]));
            background.collect::<Vec<_>>().await;
            *fault.lock().unwrap() = StartFault::WrongWorkspace;
            let refused = start(TurnOrigin::User, "wrong workspace")
                .collect::<Vec<_>>()
                .await;
            assert!(matches!(refused.last(), Some(AgentEvent::Failed { .. })));
            *fault.lock().unwrap() = failure;
            let failed = start(TurnOrigin::User, "first").collect::<Vec<_>>().await;
            assert!(matches!(failed.last(), Some(AgentEvent::Failed { .. })));
            *fault.lock().unwrap() = StartFault::None;
            assert!(matches!(
                start(TurnOrigin::User, "retry")
                    .collect::<Vec<_>>()
                    .await
                    .last(),
                Some(AgentEvent::Completed { .. })
            ));
            start(TurnOrigin::User, "later").collect::<Vec<_>>().await;
            let inputs: Vec<_> = inner
                .read(&sid)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|r| match r.entry {
                    SessionEntry::TurnStarted { input, .. }
                        if input.contains("[RAH: the user undid") =>
                    {
                        Some(input)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(inputs.len(), 1, "{kind}: {inputs:?}");
            let expected = if failure == StartFault::BeforeAppend {
                "retry"
            } else {
                "first"
            };
            assert!(inputs[0].ends_with(expected), "{kind}: {inputs:?}");
        }
    }
}
