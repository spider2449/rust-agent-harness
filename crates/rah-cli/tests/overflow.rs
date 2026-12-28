//! A request the model's context window cannot hold is sent again with the
//! old history summarized (ADR 0052): the turn goes on, and the session log
//! keeps the whole conversation.

mod common;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};

use common::{TempDir, entries, headless, kernel, new_session, reply, turn};
use rah_api::{
    CancellationToken, Plugin, PluginError, PluginManifest, Scope, async_trait,
    hooks::{ModelBeforeRequest, ModelOverflow},
    kernel::MountOptions,
    model::{MODEL, ModelError, ModelProvider, ModelStream, answer_side_question},
    session::{SESSION, rebuild_context},
    tools::{Tool, ToolContext, ToolError, provide_tools},
};
use rah_protocol::{
    AgentEvent, ContextItem, ModelEvent, ModelRequest, PermissionLevel, RequestId, SessionEntry,
    ToolContent, ToolDefinition, ToolName, ToolOutput,
};
use serde_json::json;

const DIAGNOSTIC_TASK: &str = "Run the long diagnostic and continue.";
const DIAGNOSTIC_BYTES: usize = 40_000;

/// A model whose window holds `window` characters of conversation.
struct SmallWindow {
    window: usize,
    count: AtomicU32,
    count_requests: AtomicU32,
    overflow_during_generation: bool,
    sizes: Mutex<Vec<usize>>,
    side_history_counts: Mutex<Vec<usize>>,
    overflows: AtomicU32,
}

fn chars(request: &ModelRequest) -> usize {
    request
        .items
        .iter()
        .map(|item| match item {
            ContextItem::System { text }
            | ContextItem::User { text }
            | ContextItem::UserGuidance { text }
            | ContextItem::Assistant { text } => text.len(),
            ContextItem::ToolResult { output, .. } => output
                .content
                .iter()
                .map(|part| match part {
                    ToolContent::Text(text) => text.len(),
                    _ => 0,
                })
                .sum(),
            _ => 0,
        })
        .sum()
}

#[async_trait]
impl ModelProvider for SmallWindow {
    async fn count_input_tokens(&self, _: &ModelRequest, _: CancellationToken) -> Option<usize> {
        self.count_requests.fetch_add(1, Ordering::Relaxed);
        let tokens = self.count.load(Ordering::Relaxed);
        (tokens > 0).then_some(tokens as usize)
    }

    fn configured_context_window_tokens(&self) -> Option<std::num::NonZeroU32> {
        std::num::NonZeroU32::new(self.window.min(128_000) as u32)
    }

    async fn stream(
        &self,
        request: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelStream, ModelError> {
        if request.items.iter().any(|item| matches!(item, ContextItem::System { text } if text.starts_with("Answer the side question"))) {
            assert!(request.tools.is_empty());
            let history_count = request.items.iter().filter(
                |item| matches!(item, ContextItem::User { text } if text.starts_with('x'))
            ).count();
            self.side_history_counts.lock().unwrap().push(history_count);
        }
        let size = chars(&request);
        self.sizes.lock().unwrap().push(size);
        if size > self.window {
            self.overflows.fetch_add(1, Ordering::SeqCst);
            let overflow = ModelError::ContextOverflow("too long".into());
            if self.overflow_during_generation {
                return Ok(Box::pin(futures::stream::iter([
                    Ok(ModelEvent::TextDelta {
                        text: "partial".into(),
                    }),
                    Ok(ModelEvent::ToolCall {
                        call_id: "discarded-call".into(),
                        name: ToolName::new("test.diagnostic"),
                        arguments: json!({}),
                    }),
                    Err(overflow),
                ])));
            }
            return Err(overflow);
        }
        if matches!(request.items.last(), Some(ContextItem::User { text }) if text == DIAGNOSTIC_TASK)
        {
            return Ok(Box::pin(futures::stream::iter([
                Ok(ModelEvent::ToolCall {
                    call_id: "diagnostic-1".into(),
                    name: ToolName::new("test.diagnostic"),
                    arguments: json!({}),
                }),
                Ok(ModelEvent::Completed),
            ])));
        }
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(ModelEvent::TextDelta { text: "ok".into() }),
            Ok(ModelEvent::Completed),
        ])))
    }
}

struct SmallWindowPlugin(PluginManifest, Arc<SmallWindow>);

#[async_trait]
impl Plugin for SmallWindowPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        scope.provide(MODEL, self.1.clone() as Arc<dyn ModelProvider>)?;
        Ok(())
    }
}

async fn setup(
    name: &str,
    with_compact: bool,
    overflow_during_generation: bool,
    window: usize,
) -> (rah_api::Kernel, TempDir, Arc<SmallWindow>) {
    let dir = TempDir::new(name);
    let mut distribution = headless(&dir);
    // The window sizes below count only the conversation.
    distribution.set_config("context-default", "system", json!(""));
    distribution.set_config("context-default", "environment", json!(false));
    if with_compact {
        distribution.enable("compact").unwrap();
        distribution.set_config("context-compact", "trigger_chars", json!(1_000_000));
        distribution.set_config("context-compact", "keep_chars", json!(1000));
    }
    let kernel = kernel(&distribution).await;
    kernel.unmount(&"model-mock".into()).await.unwrap();
    let model = Arc::new(SmallWindow {
        window,
        count: AtomicU32::new(0),
        count_requests: AtomicU32::new(0),
        overflow_during_generation,
        sizes: Mutex::new(Vec::new()),
        side_history_counts: Mutex::new(Vec::new()),
        overflows: AtomicU32::new(0),
    });
    kernel
        .mount(
            Arc::new(SmallWindowPlugin(
                PluginManifest::new("small-window", "1").provides(["model"]),
                model.clone(),
            )),
            MountOptions::default(),
        )
        .await
        .unwrap();
    (kernel, dir, model)
}

#[tokio::test]
async fn an_overflow_compacts_the_history_and_the_turn_goes_on() {
    let (kernel, _dir, model) = setup("overflow-compact", true, false, 4_000).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let long = "a".repeat(1500);
    for round in 0..2 {
        let events = turn(&handle, &session, &format!("{round} {long}")).await;
        assert!(
            matches!(events.last(), Some(AgentEvent::Completed { .. })),
            "{events:?} sizes {:?}",
            model.sizes.lock().unwrap()
        );
        assert!(reply(&events).contains("ok"));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ModelRetrying { .. })),
            "round {round} fit the window"
        );
    }
    // The third message no longer fits next to the first two.
    let events = turn(&handle, &session, &format!("2 {long}")).await;
    assert!(
        matches!(events.last(), Some(AgentEvent::Completed { .. })),
        "{events:?}"
    );
    let notices: Vec<&String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ModelRetrying { reason, .. } => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "{events:?}");
    assert!(notices[0].contains("context window"), "{}", notices[0]);
    assert_eq!(model.overflows.load(Ordering::SeqCst), 1);
    // The log still holds all three messages.
    let log = entries(&handle, &session).await;
    assert_eq!(
        log.iter().filter(|entry| **entry == "turn-started").count(),
        3
    );
}

#[tokio::test]
async fn an_oversized_user_message_ends_the_turn_with_a_clear_error() {
    let (kernel, _dir, model) = setup("overflow-plain", false, false, 4_000).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let huge = "b".repeat(5000);
    let events = turn(&handle, &session, &huge).await;
    match events.last() {
        Some(AgentEvent::Failed { message, .. }) => {
            assert!(message.contains("context window"), "{message}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    assert_eq!(model.overflows.load(Ordering::SeqCst), 1);
}

struct DiagnosticTool {
    executions: Arc<AtomicU32>,
    bytes: usize,
}

#[async_trait]
impl Tool for DiagnosticTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ToolName::new("test.diagnostic"),
            description: "Returns long diagnostic output".into(),
            input_schema: json!({ "type": "object" }),
            permission: PermissionLevel::None,
        }
    }

    async fn call(&self, _: serde_json::Value, _: ToolContext) -> Result<ToolOutput, ToolError> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput {
            content: vec![ToolContent::Text("x".repeat(self.bytes))],
            is_error: false,
        })
    }
}

struct DiagnosticPlugin(PluginManifest, Arc<DiagnosticTool>);

#[async_trait]
impl Plugin for DiagnosticPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        provide_tools(scope, vec![self.1.clone()])?;
        Ok(())
    }
}

#[tokio::test]
async fn repeated_overflow_recovers_the_same_turn_without_rerunning_the_tool() {
    check_tool_result_overflow("overflow-long-tool-result", false).await;
}

#[tokio::test]
async fn overflow_during_generation_discards_partial_output_and_recovers_the_turn() {
    check_tool_result_overflow("overflow-during-generation", true).await;
}

async fn check_tool_result_overflow(name: &str, overflow_during_generation: bool) {
    let (kernel, _dir, model) = setup(
        name,
        overflow_during_generation,
        overflow_during_generation,
        4_000,
    )
    .await;
    let executions = mount_diagnostic(&kernel, DIAGNOSTIC_BYTES).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;

    let events = turn(&handle, &session, DIAGNOSTIC_TASK).await;
    assert!(
        matches!(events.last(), Some(AgentEvent::Completed { .. })),
        "{events:?}"
    );
    assert_eq!(
        reply(&events),
        if overflow_during_generation {
            "partialpartialok"
        } else {
            "ok"
        }
    );
    assert_eq!(model.overflows.load(Ordering::SeqCst), 2);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    let retries: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ModelRetrying {
                attempt,
                model_request_id,
                discard_partial,
                ..
            } => Some((*attempt, model_request_id, *discard_partial)),
            _ => None,
        })
        .collect();
    assert_eq!(retries.len(), 2);
    assert_eq!((retries[0].0, retries[1].0), (1, 2));
    assert_eq!(retries[0].1, retries[1].1);
    assert!(
        retries
            .iter()
            .all(|retry| retry.2 == overflow_during_generation)
    );
    assert_logged_result(&kernel, &session, DIAGNOSTIC_BYTES).await;
}

async fn mount_diagnostic(kernel: &rah_api::Kernel, bytes: usize) -> Arc<AtomicU32> {
    kernel
        .update_config(
            &"policy-authority".into(),
            json!({ "decisions": { "test.diagnostic": "allow" } }),
        )
        .await
        .unwrap();
    let executions = Arc::new(AtomicU32::new(0));
    kernel
        .mount(
            Arc::new(DiagnosticPlugin(
                PluginManifest::new("test-diagnostic", "1").provides(["tools"]),
                Arc::new(DiagnosticTool {
                    executions: executions.clone(),
                    bytes,
                }),
            )),
            MountOptions::default(),
        )
        .await
        .unwrap();
    executions
}

async fn assert_logged_result(
    kernel: &rah_api::Kernel,
    session: &rah_protocol::SessionId,
    bytes: usize,
) {
    let records = kernel
        .handle()
        .get(SESSION)
        .unwrap()
        .read(session)
        .await
        .unwrap();
    let context = rebuild_context(&records);
    assert!(context.iter().any(|item| matches!(
        item,
        ContextItem::ToolResult { output, .. }
            if matches!(output.content.as_slice(), [ToolContent::Text(text)] if text.len() == bytes)
    )));
    assert!(matches!(context.last(), Some(ContextItem::Assistant { text }) if text == "ok"));
}

#[tokio::test]
async fn provider_count_can_avoid_an_estimated_cut_but_cannot_override_explicit_limits() {
    let (kernel, _dir, model) = setup("count-before-cut", true, false, 4000).await;
    kernel
        .update_config(
            &"context-compact".into(),
            json!({
                "trigger_percent":80, "chunk_chars": 2000, "keep_chars":100
            }),
        )
        .await
        .unwrap();
    let shape = |bytes: usize| {
        let handle = kernel.handle();
        async move {
            handle
                .waterfall::<ModelBeforeRequest>(ModelRequest {
                    items: vec![
                        ContextItem::User {
                            text: "x".repeat(bytes),
                        },
                        ContextItem::Assistant { text: "OK".into() },
                        ContextItem::User {
                            text: "next".into(),
                        },
                    ],
                    ..Default::default()
                })
                .await
                .unwrap()
                .items
        }
    };
    let summary = |item: &ContextItem| matches!(item, ContextItem::System { text } if text.starts_with("Summary of the "));
    assert_eq!(shape(50).await.len(), 3);
    assert_eq!(model.count_requests.load(Ordering::Relaxed), 0);
    model.count.store(3200, Ordering::Relaxed);
    let partial = kernel
        .handle()
        .waterfall::<ModelBeforeRequest>(ModelRequest {
            items: vec![
                ContextItem::Assistant {
                    text: "partial turn".into(),
                },
                ContextItem::User {
                    text: "next".into(),
                },
            ],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        !partial
            .items
            .iter()
            .any(|item| matches!(item, ContextItem::Assistant { .. }))
    );
    assert_eq!(model.count_requests.load(Ordering::Relaxed), 0);
    model.sizes.lock().unwrap().clear();
    let full = shape(9000).await;
    assert!(matches!(&full[0], ContextItem::User {text} if text.len() == 9000));
    assert!(model.sizes.lock().unwrap().is_empty());
    model.count.store(3201, Ordering::Relaxed);
    assert!(shape(9000).await.iter().any(summary));

    model.count.store(1, Ordering::Relaxed);
    for config in [json!({"max_items":1}), json!({"max_chars":30})] {
        kernel
            .update_config(&"context-default".into(), config)
            .await
            .unwrap();
        assert!(shape(100).await.iter().any(summary));
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn percent_budget_uses_only_the_offered_schemas() {
    let (kernel, _dir, model) = setup("compact-after-selection", true, false, 4096).await;
    kernel
        .update_config(
            &"context-default".into(),
            json!({"system":"", "environment":false, "tool_catalog_bytes":1}),
        )
        .await
        .unwrap();
    kernel
        .update_config(&"context-compact".into(), json!({"trigger_percent":80}))
        .await
        .unwrap();
    let handle = kernel.handle();
    let mut tools = rah_api::tools::ToolInvoker::new(handle.clone()).definitions();
    tools.push(ToolDefinition {
        name: ToolName::new("large.deferred"),
        description: "x".repeat(20_000),
        input_schema: json!({"type":"object"}),
        permission: PermissionLevel::Read,
    });
    let items = vec![
        ContextItem::User {
            text: "first".into(),
        },
        ContextItem::Assistant {
            text: "answer".into(),
        },
        ContextItem::User {
            text: "second".into(),
        },
    ];
    let request = handle
        .waterfall::<ModelBeforeRequest>(ModelRequest {
            model: None,
            items: items.clone(),
            tools,
        })
        .await
        .unwrap();
    assert!(
        request
            .tools
            .iter()
            .any(|t| t.name.as_str() == "tools.select")
    );
    assert!(
        !request
            .tools
            .iter()
            .any(|t| t.name.as_str() == "large.deferred")
    );
    assert_eq!(request.items, items);
    assert!(model.sizes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn percent_budget_reduces_a_large_current_tool_result_before_the_first_send() {
    let (kernel, _dir, model) = setup("percent-budget-tool-result", true, false, 131_072).await;
    kernel
        .update_config(&"context-compact".into(), json!({ "trigger_percent": 80 }))
        .await
        .unwrap();
    let bytes = 236_079;
    let executions = mount_diagnostic(&kernel, bytes).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;

    let events = turn(&handle, &session, DIAGNOSTIC_TASK).await;
    assert!(
        matches!(events.last(), Some(AgentEvent::Completed { .. })),
        "{events:?}"
    );
    assert_eq!(reply(&events), "ok");
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(model.overflows.load(Ordering::SeqCst), 0);
    let sizes = model.sizes.lock().unwrap().clone();
    assert_eq!(sizes.len(), 2);
    assert!(sizes[1] <= 102_400, "{sizes:?}");
    assert_logged_result(&kernel, &session, bytes).await;
}

struct AddTool(PluginManifest);

#[async_trait]
impl Plugin for AddTool {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        async fn add_tool(mut request: ModelRequest) -> ModelRequest {
            request.tools.push(ToolDefinition {
                name: ToolName::new("echo"),
                description: "test".into(),
                input_schema: json!({"type": "object"}),
                permission: PermissionLevel::None,
            });
            request
        }
        scope.hook_waterfall::<ModelBeforeRequest, _, _>(100, add_tool);
        scope.hook_waterfall::<ModelOverflow, _, _>(100, add_tool);
        Ok(())
    }
}

#[tokio::test]
async fn side_questions_use_the_history_window_and_recover_from_model_overflow_without_tools() {
    let (kernel, _dir, model) = setup("side-question-overflow", true, false, 4_000).await;
    kernel
        .update_config(
            &"context-default".into(),
            json!({ "system": "", "environment": false, "max_items": 5 }),
        )
        .await
        .unwrap();
    kernel
        .update_config(
            &"context-compact".into(),
            json!({ "trigger_chars": 1000000, "keep_chars": 1000, "chunk_chars": 2500 }),
        )
        .await
        .unwrap();
    kernel
        .mount(
            Arc::new(AddTool(PluginManifest::new("test-add-tool", "1"))),
            MountOptions::default(),
        )
        .await
        .unwrap();
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let log = handle.get(SESSION).unwrap();
    for _ in 0..3 {
        let turn = RequestId::new();
        log.append(
            &session,
            SessionEntry::TurnStarted {
                turn: turn.clone(),
                input: "x".repeat(2100),
            },
        )
        .await
        .unwrap();
        log.append(
            &session,
            SessionEntry::AssistantMessage {
                turn,
                text: "answer".into(),
            },
        )
        .await
        .unwrap();
    }
    let before = log.read(&session).await.unwrap();
    assert_eq!(
        answer_side_question(&handle, &session, "recap", CancellationToken::new())
            .await
            .unwrap(),
        "ok"
    );
    assert_eq!(*model.side_history_counts.lock().unwrap(), [2, 0]);
    assert_eq!(model.overflows.load(Ordering::SeqCst), 1);
    assert_eq!(log.read(&session).await.unwrap(), before);
}
