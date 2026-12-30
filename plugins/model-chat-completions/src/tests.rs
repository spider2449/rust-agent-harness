//! Deterministic loopback fixture tests; no network, credentials or model.

use std::sync::{Arc, Mutex};

use futures::StreamExt;
use rah_api::{
    CancellationToken, Kernel, MountOptions, PluginStatus,
    model::{ModelError, ModelHealth, ModelProvider},
};
use rah_protocol::{
    ContextItem, ModelEvent, ModelRequest, ModelUsage, PermissionLevel, ToolDefinition, ToolName,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;

const KEY: &str = "FIXTURE-KEY-DO-NOT-EXPOSE";

enum Reply {
    Sse(String),
    Json(u16, Value),
    Status(u16, &'static str),
    /// A status with a `Retry-After: 7` header.
    Limited(u16),
    /// A status with this JSON body.
    Body(u16, &'static str),
    Hold,
}

/// Serves scripted replies to sequential connections and captures requests
/// (head and JSON body).
struct Server {
    origin: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn new(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let task = tokio::spawn(async move {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let header_end = loop {
                    let mut chunk = [0; 4096];
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                    if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                let length = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(|n| n.parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    let mut chunk = [0; 4096];
                    let n = socket.read(&mut chunk).await.unwrap();
                    bytes.extend_from_slice(&chunk[..n]);
                }
                let body = serde_json::from_slice(&bytes[header_end..]).unwrap_or(Value::Null);
                captured.lock().unwrap().push((head, body));
                let (status, kind, body) = match reply {
                    Reply::Sse(body) => (200, "text/event-stream; charset=utf-8", body),
                    Reply::Json(status, body) => (status, "application/json", body.to_string()),
                    Reply::Status(status, kind) => (status, kind, "{}".to_owned()),
                    Reply::Limited(status) => (
                        status,
                        "application/json\r\nRetry-After: 7",
                        "{}".to_owned(),
                    ),
                    Reply::Body(status, body) => (status, "application/json", body.to_owned()),
                    Reply::Hold => {
                        let _ = socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n")
                            .await;
                        let mut byte = [0];
                        let _ = socket.read(&mut byte).await;
                        continue;
                    }
                };
                let header = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if socket.write_all(header.as_bytes()).await.is_err() {
                    continue;
                }
                for chunk in body.as_bytes().chunks(7) {
                    if socket.write_all(chunk).await.is_err() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
        });
        Self {
            origin,
            requests,
            task,
        }
    }

    fn requests(&self) -> Vec<(String, Value)> {
        self.requests.lock().unwrap().clone()
    }
}

/// Frames chunks the way Chat Completions servers do, ending with `[DONE]`.
fn frames(chunks: &[Value]) -> String {
    let mut body: String = chunks.iter().map(|v| format!("data: {v}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    body
}

fn delta(delta: Value) -> Value {
    json!({"id": "c", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]})
}

fn finish(reason: &str) -> Value {
    json!({"id": "c", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
}

fn usage() -> Value {
    json!({"id": "c", "choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15, "prompt_tokens_details": {"cached_tokens": 8}}})
}

fn text_reply(text: &str) -> String {
    frames(&[
        delta(json!({"role": "assistant", "content": ""})),
        delta(json!({"content": text})),
        finish("stop"),
        usage(),
    ])
}

fn tool(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: ToolName::new(name),
        description: "a tool".into(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        permission: PermissionLevel::Read,
    }
}

fn request(items: Vec<ContextItem>, tools: Vec<ToolDefinition>) -> ModelRequest {
    ModelRequest {
        model: None,
        items,
        tools,
    }
}

fn user(text: &str) -> Vec<ContextItem> {
    vec![ContextItem::User { text: text.into() }]
}

fn settings(server: &Server, model: Option<&str>) -> Settings {
    let (base_url, loopback) = base_url(&format!("{}/v1", server.origin)).unwrap();
    Settings {
        base_url,
        model: model.map(str::to_owned),
        max_tokens: None,
        context_window_tokens: None,
        strata_count_tokens: true,
        temperature: None,
        enable_thinking: None,
        effort: None,
        llamacpp: false,
        compatible_props: true,
        loopback,
    }
}

fn model(settings: Settings) -> ChatCompletionsModel {
    ChatCompletionsModel::new(KEY.into(), settings).unwrap()
}

async fn collect(
    model: &ChatCompletionsModel,
    request: ModelRequest,
) -> Result<Vec<ModelEvent>, ModelError> {
    let mut stream = model.stream(request, CancellationToken::new()).await?;
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event?);
    }
    Ok(events)
}

fn text(events: &[ModelEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            ModelEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn thinking_template_parameter_is_sent_only_when_configured() {
    for mode in [None, Some(false), Some(true)] {
        let server = Server::new(vec![Reply::Sse(text_reply("ok"))]).await;
        let mut configured = settings(&server, Some("local-model"));
        configured.enable_thinking = mode;
        let events = collect(&model(configured), request(user("hello"), vec![]))
            .await
            .unwrap();
        assert_eq!(text(&events), "ok");
        let requests = server.requests();
        assert!(requests[0].1.get("reasoning_effort").is_none());
        match mode {
            Some(mode) => assert_eq!(
                requests[0].1["chat_template_kwargs"],
                json!({"enable_thinking": mode})
            ),
            None => assert!(requests[0].1.get("chat_template_kwargs").is_none()),
        }
    }
}

#[tokio::test]
async fn reasoning_effort_is_sent_as_a_top_level_request_option() {
    let server = Server::new(vec![Reply::Sse(text_reply("ok"))]).await;
    let mut configured = settings(&server, Some("local-model"));
    configured.enable_thinking = Some(false);
    configured.effort = Some("high".into());
    let model = model(configured);
    assert_eq!(model.reasoning_effort(), Some("high"));
    let events = collect(&model, request(user("hello"), vec![]))
        .await
        .unwrap();
    assert_eq!(text(&events), "ok");
    let requests = server.requests();
    assert_eq!(requests[0].1["reasoning_effort"], "high");
    assert!(requests[0].1.get("chat_template_kwargs").is_none());
}

#[test]
fn reasoning_effort_is_validated_for_the_configured_provider() {
    let config: Config =
        serde_json::from_value(json!({"provider":"deepseek", "effort":"max"})).unwrap();
    assert_eq!(config.resolve().unwrap().0.effort.as_deref(), Some("max"));
    let config: Config =
        serde_json::from_value(json!({"provider":"deepseek", "effort":"medium"})).unwrap();
    assert!(config.resolve().is_err());
    let config: Config =
        serde_json::from_value(json!({"provider":"llamacpp", "effort":"medium"})).unwrap();
    assert_eq!(
        config.resolve().unwrap().0.effort.as_deref(),
        Some("medium")
    );
}

#[test]
fn thinking_configuration_is_typed_and_preserves_the_server_default() {
    for mode in [json!(false), json!(true)] {
        let config: Config =
            serde_json::from_value(json!({"provider":"llamacpp", "enable_thinking":mode})).unwrap();
        assert_eq!(config.resolve().unwrap().0.enable_thinking, mode.as_bool());
    }
    let default: Config = serde_json::from_value(json!({"provider":"llamacpp"})).unwrap();
    assert_eq!(default.resolve().unwrap().0.enable_thinking, None);
    for invalid in [json!("false"), json!(0), json!({}), json!([])] {
        assert!(
            serde_json::from_value::<Config>(
                json!({"provider":"llamacpp", "enable_thinking":invalid})
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn streams_text_and_sends_a_chat_completions_request() {
    let server = Server::new(vec![Reply::Sse(text_reply("hello there"))]).await;
    let mut configured = settings(&server, Some("deepseek-chat"));
    configured.max_tokens = Some(512);
    configured.temperature = Some(0.25);
    let model = model(configured);
    let history = vec![
        ContextItem::System {
            text: "be brief".into(),
        },
        ContextItem::User {
            text: "繁體\n\"路徑\"".into(),
        },
    ];
    let request = request(history, Vec::new());
    let body_bytes = model.request_body_bytes(&request).await.unwrap();
    let events = collect(&model, request).await.unwrap();
    assert_eq!(text(&events), "hello there");
    assert_eq!(
        events[events.len() - 2],
        ModelEvent::Usage {
            usage: ModelUsage {
                context_window_tokens: None,
                input_tokens: Some(12),
                output_tokens: Some(3),
                cached_input_tokens: Some(8),
            }
        }
    );
    assert_eq!(events.last(), Some(&ModelEvent::Completed));

    let requests = server.requests();
    let (head, body) = &requests[0];
    assert!(head.starts_with("POST /v1/chat/completions "), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .lines()
            .any(|line| line == format!("content-length: {body_bytes}"))
    );
    assert!(
        head.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}",
            KEY.to_ascii_lowercase()
        )),
        "{head}"
    );
    assert_eq!(body["model"], "deepseek-chat");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["max_tokens"], 512);
    assert_eq!(body["temperature"], 0.25);
    assert_eq!(
        body["messages"],
        json!([{"role": "system", "content": "be brief"}, {"role": "user", "content": "繁體\n\"路徑\""}])
    );
    // No tools: the field is left out, since some servers reject `[]`.
    assert!(body.get("tools").is_none(), "{body}");
}

#[tokio::test]
async fn tool_calls_map_back_to_the_original_tool_names() {
    let reply = frames(&[
        delta(json!({"reasoning_content": "Let me look."})),
        delta(json!({"reasoning_content": " More."})),
        delta(json!({"content": "Reading."})),
        delta(
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "fs_read", "arguments": ""}}]}),
        ),
        delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"path\":"}}]})),
        delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"a.txt\"}"}}]})),
        finish("tool_calls"),
    ]);
    let server = Server::new(vec![Reply::Sse(reply)]).await;
    let model = model(settings(&server, Some("m")));
    let events = collect(&model, request(user("read a.txt"), vec![tool("fs.read")]))
        .await
        .unwrap();
    assert_eq!(
        events,
        [
            ModelEvent::ReasoningStarted,
            ModelEvent::TextDelta {
                text: "Reading.".into()
            },
            ModelEvent::ToolCall {
                call_id: "call_1".into(),
                name: ToolName::new("fs.read"),
                arguments: json!({"path": "a.txt"}),
            },
            ModelEvent::Completed,
        ]
    );
    let body = &server.requests()[0].1;
    assert_eq!(body["tools"][0]["function"]["name"], "fs_read");
    assert_eq!(body["tools"][0]["function"]["description"], "a tool");
}

#[tokio::test]
async fn strata_rejected_calls_retry_once_with_the_declared_function_names() {
    use rah_api::retry::{self, RetryPolicy};
    use rah_protocol::{AgentEvent, ModelRequestId, SessionId, ToolContent, ToolOutput};

    let rejected = frames(&[
        delta(
            json!({"content": "<tool_call><function=blender.capture_viewport></function></tool_call>"}),
        ),
        delta(
            json!({"tool_calls":[{"index":0,"id":"discarded","function":{"name":"blender_capture_viewport","arguments":"{}"}}]}),
        ),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
               "strata_rejected_tool_calls":[{"name":"blender.capture_viewport"}]}),
    ]);
    let accepted = frames(&[
        delta(
            json!({"tool_calls":[{"index":0,"id":"actual","function":{"name":"blender_capture_viewport","arguments":"{}"}}]}),
        ),
        finish("tool_calls"),
    ]);
    for repeated in [false, true] {
        let server = Server::new(vec![
            Reply::Sse(rejected.clone()),
            Reply::Sse(if repeated {
                rejected.clone()
            } else {
                accepted.clone()
            }),
        ])
        .await;
        let model = model(settings(&server, Some("m")));
        let mut items = user("Inspect the viewport");
        items.extend([
            ContextItem::ToolCall {
                call_id: "select".into(),
                name: ToolName::new("tools.select"),
                arguments: json!({"names":["blender.capture_viewport"]}),
            },
            ContextItem::ToolResult {
                call_id: "select".into(),
                output: ToolOutput {
                    content: vec![ToolContent::Json(
                        json!({"selected_tools":["blender.capture_viewport"]}),
                    )],
                    is_error: false,
                },
            },
        ]);
        let notices = Mutex::new(Vec::new());
        let result = retry::complete(
            &model,
            &Kernel::new().handle(),
            request(
                items,
                vec![viewport_selector(), tool("blender.capture_viewport")],
            ),
            &CancellationToken::new(),
            &RetryPolicy::standard(),
            (&SessionId::new(), &ModelRequestId::new()),
            |event| {
                if let AgentEvent::ModelRetrying {
                    discard_partial, ..
                } = event
                {
                    notices.lock().unwrap().push(discard_partial);
                }
            },
        )
        .await;
        assert_eq!(notices.into_inner().unwrap(), [true]);
        if repeated {
            assert_eq!(result.unwrap_err(), ModelError::ToolCallRejected);
        } else {
            let (text, calls) = result.unwrap();
            assert!(text.is_empty());
            assert_eq!(
                calls,
                [(
                    "actual".into(),
                    ToolName::new("blender.capture_viewport"),
                    json!({})
                )]
            );
        }
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let first = &requests[0].1;
        assert_eq!(
            first["tools"][1]["function"]["name"],
            "blender_capture_viewport"
        );
        assert_eq!(
            first["tools"][0]["function"]["parameters"]["properties"]["names"]["items"]["enum"],
            json!(["blender_capture_viewport", "blender_capture_viewport_2"])
        );
        let history_arguments: Value = serde_json::from_str(
            first["messages"][1]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            history_arguments,
            json!({"names":["blender_capture_viewport"]})
        );
        let selection = first["messages"][2]["content"].as_str().unwrap();
        assert!(selection.contains("blender_capture_viewport"));
        assert!(!selection.contains("blender.capture_viewport"));
        let second = &requests[1].1;
        assert_eq!(second["tools"], first["tools"]);
        assert_eq!(
            &second["messages"].as_array().unwrap()[..3],
            first["messages"].as_array().unwrap()
        );
        assert!(
            second["messages"][3]["content"]
                .as_str()
                .unwrap()
                .contains("exact function name")
        );
    }
}

#[tokio::test]
async fn strata_rejection_in_a_text_only_round_never_reenables_tools() {
    use rah_api::retry::{self, RetryPolicy};
    use rah_protocol::{AgentEvent, ModelRequestId, SessionId};

    let rejected = frames(&[
        delta(json!({"content":"discard this <tool_call>"})),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
            "strata_rejected_tool_calls":[{"name":"write_file"}]}),
    ]);
    for (retries, repeated) in [(0, false), (1, false), (10, true)] {
        let server = Server::new(vec![
            Reply::Sse(rejected.clone()),
            Reply::Sse(if repeated {
                rejected.clone()
            } else {
                text_reply("unfinished")
            }),
        ])
        .await;
        let notices = Mutex::new(Vec::new());
        let result = retry::complete(
            &model(settings(&server, Some("m"))),
            &Kernel::new().handle(),
            request(user("report progress"), vec![]),
            &CancellationToken::new(),
            &RetryPolicy::new(retries, std::time::Duration::ZERO),
            (&SessionId::new(), &ModelRequestId::new()),
            |event| {
                if let AgentEvent::ModelRetrying {
                    discard_partial,
                    delay_ms,
                    ..
                } = event
                {
                    notices.lock().unwrap().push((discard_partial, delay_ms));
                }
            },
        )
        .await;
        if retries == 0 || repeated {
            assert!(
                matches!(result, Err(ModelError::Protocol(message)) if message.contains("only a text response"))
            );
        } else {
            assert_eq!(result.unwrap(), ("unfinished".into(), vec![]));
        }
        let requests = server.requests();
        assert_eq!(requests.len(), 1 + usize::from(retries > 0));
        assert!(requests.iter().all(|(_, body)| body.get("tools").is_none()));
        let notices = notices.into_inner().unwrap();
        if retries == 0 {
            assert!(notices.is_empty());
            continue;
        }
        assert_eq!(notices, [(true, 0)]);
        let correction = &requests[1].1["messages"][1];
        assert_eq!(correction["role"], "system");
        assert!(
            correction["content"]
                .as_str()
                .unwrap()
                .contains("plain text")
        );
        assert!(!requests[1].1.to_string().contains("write_file"));
        assert!(!requests[1].1.to_string().contains("discard this"));
    }
}

fn viewport_selector() -> ToolDefinition {
    let mut selector = tool("tools.select");
    selector.input_schema = json!({"type":"object","properties":{"names":{"type":"array","items":{"type":"string","enum":["blender.capture_viewport", "blender_capture_viewport"]}}}});
    selector
}

#[tokio::test]
async fn selector_aliases_round_trip_without_enabling_deferred_functions() {
    let selected = frames(&[
        delta(
            json!({"tool_calls":[{"index":0,"id":"selection","function":{"name":"tools_select","arguments":"{\"names\":[\"blender_capture_viewport\",\"blender_capture_viewport_2\"]}"}}]}),
        ),
        finish("tool_calls"),
    ]);
    let deferred_call = frames(&[
        delta(
            json!({"tool_calls":[{"index":0,"id":"deferred","function":{"name":"blender_capture_viewport","arguments":"{}"}}]}),
        ),
        finish("tool_calls"),
    ]);
    let server = Server::new(vec![Reply::Sse(selected), Reply::Sse(deferred_call)]).await;
    let model = model(settings(&server, Some("m")));
    let events = collect(
        &model,
        request(user("Select viewport tools"), vec![viewport_selector()]),
    )
    .await
    .unwrap();
    assert_eq!(
        events,
        [
            ModelEvent::ToolCall {
                call_id: "selection".into(),
                name: ToolName::new("tools.select"),
                arguments: json!({"names":["blender.capture_viewport","blender_capture_viewport"]}),
            },
            ModelEvent::Completed
        ]
    );
    assert!(matches!(
        collect(
            &model,
            request(user("Inspect the viewport"), vec![viewport_selector()])
        )
        .await,
        Err(ModelError::ToolSelectionRequired { .. })
    ));
}

#[tokio::test]
async fn rejected_catalog_calls_get_one_selection_example_without_replaying_the_call() {
    use rah_api::retry::{self, RetryPolicy};
    use rah_protocol::{ModelRequestId, SessionId};
    let rejected = frames(&[
        delta(json!({"content":"untrusted partial content"})),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
            "strata_rejected_tool_calls":[{"name":"blender.capture_viewport",
                "closest_declared":"untrusted_suggestion","arguments":"untrusted arguments"}]}),
    ]);
    let selection = frames(&[
        delta(json!({"tool_calls":[{"index":0,"id":"fresh","function":{
            "name":"tools_select","arguments":"{\"names\":[\"blender_capture_viewport\"]}"}}]})),
        finish("tool_calls"),
    ]);
    for retries in [0, 1] {
        let server = Server::new(vec![
            Reply::Sse(rejected.clone()),
            Reply::Sse(selection.clone()),
        ])
        .await;
        let model = model(settings(&server, Some("m")));
        let result = retry::complete(
            &model,
            &Kernel::new().handle(),
            request(user("continue"), vec![viewport_selector()]),
            &CancellationToken::new(),
            &RetryPolicy::new(retries, std::time::Duration::ZERO),
            (&SessionId::new(), &ModelRequestId::new()),
            |_| {},
        )
        .await;
        let requests = server.requests();
        if retries == 0 {
            assert!(matches!(
                result,
                Err(ModelError::ToolSelectionRequired { .. })
            ));
            assert_eq!(requests.len(), 1);
            continue;
        }
        assert_eq!(
            result.unwrap(),
            (
                String::new(),
                vec![(
                    "fresh".into(),
                    ToolName::new("tools.select"),
                    json!({"names":["blender.capture_viewport"]})
                )]
            )
        );
        assert_eq!(requests.len(), 2);
        let first = &requests[0].1;
        let second = &requests[1].1;
        assert_eq!(second["tools"], first["tools"]);
        assert_eq!(second["messages"][0], first["messages"][0]);
        assert_eq!(second["messages"][1]["role"], "system");
        let note = second["messages"][1]["content"].as_str().unwrap();
        assert!(note.contains(r#"tools_select with {"names":["blender_capture_viewport"]}"#));
        assert!(!second.to_string().contains("untrusted"));
    }
}

#[tokio::test]
async fn length_is_recoverable_when_usage_points_to_context_exhaustion() {
    for (capacity, max_tokens, output, recoverable) in [
        (Some(65_536), Some(4096), 571, true),
        (Some(65_536), Some(571), 571, false),
        (Some(131_072), None, 571, false),
        (None, None, 571, true),
        (None, Some(571), 571, false),
        (None, None, 8192, false),
    ] {
        let reply = frames(&[
            delta(json!({"content": "partial"})),
            finish("length"),
            json!({"choices": [], "usage": {"prompt_tokens": 64964, "completion_tokens": output}}),
        ]);
        let server = Server::new(vec![Reply::Sse(reply)]).await;
        let mut configured = settings(&server, Some("m"));
        configured.context_window_tokens = capacity.and_then(std::num::NonZeroU32::new);
        configured.max_tokens = max_tokens;
        let mut stream = model(configured)
            .stream(request(user("x"), vec![]), CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(
            stream.next().await,
            Some(Ok(ModelEvent::TextDelta { .. }))
        ));
        assert_eq!(
            stream.next().await,
            Some(Ok(ModelEvent::Usage {
                usage: ModelUsage {
                    context_window_tokens: capacity.map(u64::from),
                    input_tokens: Some(64_964),
                    output_tokens: Some(output),
                    cached_input_tokens: None,
                },
            })),
        );
        let error = stream.next().await.unwrap().unwrap_err();
        if recoverable {
            assert!(matches!(error, ModelError::ContextOverflow(_)), "{error:?}");
        } else {
            assert!(matches!(error, ModelError::Rejected(_)), "{error:?}");
        }
        assert!(stream.next().await.is_none());
    }
}

#[tokio::test]
async fn a_call_to_an_unknown_tool_is_a_tool_call_rejection() {
    let reply = frames(&[
        delta(
            json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "nope", "arguments": "{}"}}]}),
        ),
        finish("tool_calls"),
    ]);
    let server = Server::new(vec![Reply::Sse(reply)]).await;
    let model = model(settings(&server, Some("m")));
    let error = collect(&model, request(user("x"), vec![tool("fs.read")]))
        .await
        .unwrap_err();
    assert_eq!(error, ModelError::ToolCallRejected);
}

#[tokio::test]
async fn a_strata_incomplete_call_does_not_run_with_empty_arguments() {
    let reply = frames(&[
        delta(
            json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "fs_read", "arguments": ""}}]}),
        ),
        json!({"choices": [{"index":0,"delta":{},"finish_reason":"stop"}],
               "strata_unread_tool_markup":{"reason":"cut_off","chars":0}}),
    ]);
    let server = Server::new(vec![Reply::Sse(reply)]).await;
    let model = model(settings(&server, Some("m")));
    let mut stream = model
        .stream(
            request(user("x"), vec![tool("fs.read")]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stream.next().await, Some(Err(ModelError::ToolCallRejected)));
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn a_stream_that_ends_before_its_finish_reason_can_be_reopened() {
    let incomplete = format!("data: {}\n\n", delta(json!({"content":"partial"})));
    let server = Server::new(vec![Reply::Sse(incomplete)]).await;
    let model = model(settings(&server, Some("m")));
    let error = collect(&model, request(user("x"), vec![]))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ModelError::StreamInterrupted(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn the_sole_served_model_is_discovered_once() {
    let catalog = json!({"object": "list", "data": [{"id": "qwen3-8b", "object": "model"}]});
    let server = Server::new(vec![
        Reply::Json(200, catalog),
        Reply::Sse(text_reply("one")),
        Reply::Sse(text_reply("two")),
    ])
    .await;
    let model = model(settings(&server, None));
    for expected in ["one", "two"] {
        let events = collect(&model, request(user("x"), Vec::new()))
            .await
            .unwrap();
        assert_eq!(text(&events), expected);
    }
    let requests = server.requests();
    assert!(
        requests[0].0.starts_with("GET /v1/models "),
        "{}",
        requests[0].0
    );
    assert_eq!(requests[1].1["model"], "qwen3-8b");
    assert_eq!(requests[2].1["model"], "qwen3-8b");

    // A request's own model wins and needs no discovery.
    let server = Server::new(vec![Reply::Sse(text_reply("x"))]).await;
    let model = self::model(settings(&server, None));
    let mut asked = request(user("x"), Vec::new());
    asked.model = Some("chosen".into());
    collect(&model, asked).await.unwrap();
    assert_eq!(server.requests()[0].1["model"], "chosen");
}

#[tokio::test]
async fn several_served_models_need_a_configured_one() {
    let catalog = json!({"data": [{"id": "a"}, {"id": "b"}]});
    let server = Server::new(vec![Reply::Json(200, catalog)]).await;
    let model = model(settings(&server, None));
    let error = collect(&model, request(user("x"), Vec::new()))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ModelError::Rejected(m) if m.contains("no model is configured")),
        "{error:?}"
    );
}

#[tokio::test]
async fn failures_are_typed_and_carry_no_secrets() {
    let secret =
        json!({"error": {"message": "secret-ish detail", "type": "invalid_request_error"}});
    let replies = vec![
        Reply::Json(401, secret.clone()),
        Reply::Json(400, secret.clone()),
        Reply::Status(200, "application/json"),
        Reply::Sse(frames(std::slice::from_ref(&secret))),
        Reply::Sse(frames(&[delta(json!({"content": "cut"}))])),
        Reply::Sse(
            "data: {\"choices\": [{\"index\": 0, \"delta\": {\"content\": \"torn\"}}]}".into(),
        ),
        Reply::Sse(frames(&[
            delta(json!({"content": "long"})),
            finish("length"),
        ])),
        Reply::Sse(frames(&[finish("content_filter")])),
        Reply::Sse("data: {nope\n\n".into()),
    ];
    let count = replies.len();
    let server = Server::new(replies).await;
    let model = model(settings(&server, Some("m")));
    let mut errors = Vec::new();
    for _ in 0..count {
        errors.push(
            collect(&model, request(user("x"), Vec::new()))
                .await
                .unwrap_err(),
        );
    }
    assert!(matches!(&errors[0], ModelError::Rejected(m) if m.contains("authentication")));
    assert!(matches!(&errors[1], ModelError::Rejected(m) if m.contains("400")));
    assert!(matches!(&errors[2], ModelError::Protocol(_)));
    assert!(matches!(&errors[3], ModelError::Rejected(m) if m.contains("reported a failure")));
    assert!(
        matches!(&errors[4], ModelError::Protocol(_)),
        "{:?}",
        errors[4]
    );
    assert!(
        matches!(&errors[5], ModelError::StreamInterrupted(message) if message.contains("incomplete frame")),
        "{:?}",
        errors[5]
    );
    assert!(matches!(&errors[6], ModelError::Rejected(m) if m.contains("token limit")));
    assert!(matches!(&errors[7], ModelError::Rejected(m) if m.contains("filtered")));
    assert!(matches!(&errors[8], ModelError::Protocol(_)));
    for error in &errors {
        let text = format!("{error} {error:?}");
        assert!(
            !text.contains(KEY) && !text.contains("secret-ish"),
            "{text}"
        );
    }
}

fn strata_catalog() -> Reply {
    Reply::Json(
        200,
        json!({"data":[{"id":"local","owned_by":"strata","meta":{"n_ctx":8192}}]}),
    )
}

#[tokio::test]
async fn strata_counts_the_selected_model_and_preserves_tool_pairs_and_aliases() {
    let server = Server::new(vec![
        strata_catalog(),
        Reply::Json(200, json!({"input_tokens": 137})),
        Reply::Json(200, json!({"input_tokens": 149})),
    ])
    .await;
    let mut config = settings(&server, Some("local"));
    config.effort = Some("low".into());
    let model = model(config);
    assert_eq!(
        model
            .status(CancellationToken::new())
            .await
            .detected_context_window_tokens,
        Some(8192)
    );
    let mut input = request(
        vec![
            ContextItem::System {
                text: "system".into(),
            },
            ContextItem::User {
                text: "read".into(),
            },
            ContextItem::Assistant {
                text: "checking".into(),
            },
            ContextItem::ToolCall {
                call_id: "c1".into(),
                name: ToolName::new("fs.read"),
                arguments: json!({"path":"a"}),
            },
            ContextItem::ToolResult {
                call_id: "c1".into(),
                output: rah_protocol::ToolOutput {
                    content: vec![rah_protocol::ToolContent::Text("contents".into())],
                    is_error: false,
                },
            },
        ],
        vec![tool("fs.read")],
    );
    for _ in 0..2 {
        assert_eq!(
            model
                .count_input_tokens(&input, CancellationToken::new())
                .await,
            Some(137)
        );
    }
    input.items.extend(user("follow up"));
    assert_eq!(
        model
            .count_input_tokens(&input, CancellationToken::new())
            .await,
        Some(149)
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let (head, body) = &requests[1];
    assert!(head.starts_with("POST /v1/messages/count_tokens "));
    assert_eq!(body["model"], "local");
    assert_eq!(body["output_config"]["effort"], "low");
    assert_eq!(body["tools"][0]["name"], "fs_read");
    assert_eq!(
        body["tools"][0]["input_schema"],
        input.tools[0].input_schema
    );
    assert_eq!(
        body["messages"][2]["content"],
        json!([
            {"type":"text","text":"checking"},
            {"type":"tool_use","id":"c1","name":"fs_read","input":{"path":"a"}}
        ])
    );
    assert_eq!(
        body["messages"][3]["content"],
        json!([{
            "type":"tool_result","tool_use_id":"c1","content":"contents"
        }])
    );
    assert!(body.get("stream").is_none());
}

#[tokio::test]
async fn counting_is_local_optional_and_scoped_to_the_advertised_model() {
    let server = Server::new(vec![Reply::Json(
        200,
        json!({"data":[
            {"id":"elsewhere","owned_by":"strata"}, {"id":"local","owned_by":"other"}
        ]}),
    )])
    .await;
    let mut input = request(user("sensitive"), vec![]);
    for change in ["disabled", "remote", "override", "cancelled", "other"] {
        let mut config = settings(&server, Some("local"));
        config.loopback = change != "remote";
        config.strata_count_tokens = change != "disabled";
        input.model = (change == "override").then(|| "elsewhere".into());
        let cancel = CancellationToken::new();
        if change == "cancelled" {
            cancel.cancel();
        }
        assert_eq!(model(config).count_input_tokens(&input, cancel).await, None);
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].0.starts_with("GET /v1/models "));
}

#[tokio::test]
async fn unusable_counts_back_off_and_leave_completions_available() {
    for failure in [
        Reply::Json(503, json!({})),
        Reply::Json(200, json!({"input_tokens":0})),
        Reply::Json(200, json!({"input_tokens":"invalid"})),
        Reply::Json(200, json!({"input_tokens":123,"padding":"x".repeat(5000)})),
    ] {
        let server = Server::new(vec![
            strata_catalog(),
            failure,
            Reply::Sse(text_reply("ok")),
        ])
        .await;
        let mut config = settings(&server, Some("local"));
        config.context_window_tokens = std::num::NonZeroU32::new(10000);
        let model = model(config);
        let input = request(user("test"), vec![]);
        for _ in 0..2 {
            assert_eq!(
                model
                    .count_input_tokens(&input, CancellationToken::new())
                    .await,
                None
            );
        }
        collect(&model, input).await.unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].0.starts_with("POST /v1/chat/completions "));
    }
}

#[tokio::test]
async fn stalled_count_is_bounded_and_not_retried() {
    let server = Server::new(vec![strata_catalog(), Reply::Hold]).await;
    let model = model(settings(&server, Some("local")));
    let input = request(user("test"), vec![]);
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        for _ in 0..2 {
            assert_eq!(
                model
                    .count_input_tokens(&input, CancellationToken::new())
                    .await,
                None
            );
        }
    })
    .await
    .unwrap();
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn llamacpp_chat_uses_the_selected_models_runtime_capacity() {
    let server = Server::new(vec![
        Reply::Json(200, json!({"data":[{"id":"org/model"}]})),
        Reply::Json(200, json!({"default_generation_settings":{"n_ctx":8192}})),
        Reply::Sse(text_reply("hi")),
        Reply::Sse(text_reply("again")),
    ])
    .await;
    let config: Config = serde_json::from_value(json!({
        "provider":"llamacpp", "base_url":format!("{}/proxy/v1", server.origin), "model":"org/model"
    }))
    .unwrap();
    let model = model(config.resolve().unwrap().0);
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.health, ModelHealth::Reachable);
    assert_eq!(status.detected_context_window_tokens, Some(8192));
    for _ in 0..2 {
        let result = collect(&model, request(user("hi"), vec![])).await.unwrap();
        assert!(
            result
                .iter()
                .any(|event| matches!(event, ModelEvent::Usage { usage }
            if usage.input_tokens == Some(12) && usage.context_window_tokens == Some(8192)))
        );
    }
    assert!(
        server.requests()[1]
            .0
            .starts_with("GET /proxy/props?model=org%2Fmodel&autoload=false ")
    );
}

#[tokio::test]
async fn compatible_status_uses_runtime_capacity_for_the_configured_model() {
    let server = Server::new(vec![Reply::Json(
        200,
        json!({"data": [
            {"id": "other", "meta": {"n_ctx": 4096}},
            {"id": "org/model", "aliases": ["llama5090"], "meta": {"n_ctx": 32768, "n_ctx_train": 131072}}
        ]}),
    )])
    .await;
    let model = model(settings(&server, Some("llama5090")));
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.health, ModelHealth::Reachable);
    assert_eq!(status.detected_context_window_tokens, Some(32768));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn basalt_uses_the_only_loaded_models_limit_with_or_without_a_status_probe() {
    let rows = json!([
        {"id":"idle", "owned_by":"basalt", "status":{"value":"unloaded"}, "meta":{"n_ctx":131072}},
        {"id":"parked", "owned_by":"basalt", "status":{"value":"loaded"}, "parked_mib":8000, "context_length":8192},
        {"id":"active", "owned_by":"basalt", "status":{"value":"loaded"}, "meta":{"n_ctx":32768}}
    ]);
    let catalog = json!({"object":"list", "data":rows, "models":rows});
    for probe in [true, false] {
        let server = Server::new(vec![
            Reply::Json(200, catalog.clone()),
            Reply::Sse(text_reply("hi")),
            Reply::Json(200, json!({"data":[
                {"id":"idle", "owned_by":"basalt", "status":{"value":"loaded"}, "meta":{"n_ctx":131072}},
                {"id":"active", "owned_by":"basalt", "status":{"value":"unloaded"}, "meta":{"n_ctx":32768}}
            ]})),
            Reply::Sse(text_reply("again")),
        ]).await;
        let model = model(settings(&server, None));
        if probe {
            let status = model.status(CancellationToken::new()).await;
            assert_eq!(status.detected_context_window_tokens, Some(32768));
        }
        let events = collect(&model, request(user("hi"), vec![])).await.unwrap();
        assert!(events.iter().any(|event| matches!(
            event, ModelEvent::Usage { usage } if usage.context_window_tokens == Some(32768)
        )));
        assert_eq!(server.requests().last().unwrap().1["model"], "active");
        let status = model.status(CancellationToken::new()).await;
        assert_eq!(status.detected_context_window_tokens, Some(131072));
        collect(&model, request(user("again"), vec![]))
            .await
            .unwrap();
        assert_eq!(server.requests()[3].1["model"], "idle");
    }
}

#[tokio::test]
async fn basalt_context_length_follows_the_configured_model_and_refuses_ambiguous_defaults() {
    let catalog = json!({"data":[
        {"id":"a", "owned_by":"basalt", "status":{"value":"loaded"}, "meta":{"n_ctx":8192}},
        {"id":"b", "owned_by":"basalt", "status":{"value":"loaded"}, "context_length":65536}
    ]});
    let server = Server::new(vec![
        Reply::Json(200, catalog.clone()),
        Reply::Json(200, catalog),
        Reply::Sse(text_reply("hi")),
    ])
    .await;
    let ambiguous = model(settings(&server, None));
    let status = ambiguous.status(CancellationToken::new()).await;
    assert_eq!(status.detected_context_window_tokens, None);
    let selected = model(settings(&server, Some("b")));
    let status = selected.status(CancellationToken::new()).await;
    assert_eq!(status.detected_context_window_tokens, Some(65536));
    let events = collect(&selected, request(user("hi"), vec![]))
        .await
        .unwrap();
    assert!(events.iter().any(|event| matches!(
        event, ModelEvent::Usage { usage } if usage.context_window_tokens == Some(65536)
    )));
    assert_eq!(server.requests()[2].1["model"], "b");
}

#[tokio::test]
async fn llama_router_status_and_requests_use_the_only_loaded_model() {
    let catalog = json!({"data":[
        {"id":"on-disk", "owned_by":"llamacpp", "status":{"value":"unloaded"}, "context_length":131072},
        {"id":"org/loaded", "owned_by":"llamacpp", "status":{"value":"loaded"}}
    ]});
    let server = Server::new(vec![
        Reply::Json(200, catalog.clone()),
        Reply::Json(200, json!({"default_generation_settings":{"n_ctx":8192}})),
        Reply::Json(200, catalog.clone()),
        Reply::Sse(text_reply("hi")),
        Reply::Json(200, catalog),
        Reply::Json(200, json!({"default_generation_settings":{"n_ctx":16384}})),
    ])
    .await;
    let mut configured = settings(&server, None);
    configured.llamacpp = true;
    let model = model(configured);
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.detected_context_window_tokens, Some(8192));
    collect(&model, request(user("hi"), vec![])).await.unwrap();
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.detected_context_window_tokens, Some(16384));
    let requests = server.requests();
    assert_eq!(requests[3].1["model"], "org/loaded");
    for index in [1, 5] {
        assert!(
            requests[index]
                .0
                .starts_with("GET /props?model=org%2Floaded&autoload=false ")
        );
    }
}

#[tokio::test]
async fn compatible_status_can_query_llamacpp_props_without_autoload_or_an_owner() {
    let server = Server::new(vec![
        Reply::Json(200, json!({"data": [{"id": "m"}]})),
        Reply::Json(404, json!({})),
        Reply::Json(200, json!({"data": [{"id": "m"}]})),
        Reply::Json(
            200,
            json!({"default_generation_settings": {"n_ctx": 16384}}),
        ),
    ])
    .await;
    let model = model(settings(&server, None));
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.health, ModelHealth::Reachable);
    assert_eq!(status.detected_context_window_tokens, None);
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.detected_context_window_tokens, Some(16384));
    let requests = server.requests();
    for index in [1, 3] {
        assert!(
            requests[index]
                .0
                .starts_with("GET /props?model=m&autoload=false ")
        );
    }
}

#[tokio::test]
async fn compatible_status_does_not_use_another_models_capacity() {
    let server = Server::new(vec![Reply::Json(
        200,
        json!({"data": [{"id": "other", "meta": {"n_ctx": 4096}}]}),
    )])
    .await;
    let model = model(settings(&server, Some("m")));
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.health, ModelHealth::Reachable);
    assert_eq!(status.detected_context_window_tokens, None);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_unreachable_server_is_a_transport_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let (base_url, loopback) = base_url(&format!("http://{address}/v1")).unwrap();
    let model = model(Settings {
        base_url,
        model: Some("m".into()),
        max_tokens: None,
        context_window_tokens: None,
        strata_count_tokens: true,
        temperature: None,
        enable_thinking: None,
        effort: None,
        llamacpp: false,
        compatible_props: true,
        loopback,
    });
    let error = collect(&model, request(user("x"), Vec::new()))
        .await
        .unwrap_err();
    assert!(matches!(error, ModelError::Transport(_)), "{error:?}");
}

#[tokio::test]
async fn cancellation_ends_an_open_stream() {
    let server = Server::new(vec![Reply::Hold]).await;
    let model = model(settings(&server, Some("m")));
    let cancel = CancellationToken::new();
    let mut stream = model
        .stream(request(user("x"), Vec::new()), cancel.clone())
        .await
        .unwrap();
    cancel.cancel();
    assert_eq!(stream.next().await, Some(Err(ModelError::Cancelled)));
}

#[test]
fn base_urls_need_https_or_a_loopback_address() {
    assert_eq!(
        base_url("https://api.deepseek.com/").unwrap(),
        ("https://api.deepseek.com".to_owned(), false)
    );
    assert_eq!(
        base_url("http://127.0.0.1:11434/v1").unwrap(),
        ("http://127.0.0.1:11434/v1".to_owned(), true)
    );
    assert!(base_url("http://localhost:8080/v1").unwrap().1);
    assert!(base_url("http://[::1]:8080/v1").unwrap().1);
    assert!(base_url("https://gateway.example/openai/v1").is_ok());
    assert_eq!(
        base_url("http://192.168.1.10:8080/v1").unwrap(),
        ("http://192.168.1.10:8080/v1".to_owned(), false)
    );
    for rejected in [
        "http://user:pw@192.168.1.10:8080/v1",
        "https://user:pw@api.deepseek.com",
        "https://api.deepseek.com/v1?x=1",
        "https://api.deepseek.com/#x",
        "file:///etc/passwd",
        "not a url",
    ] {
        assert!(base_url(rejected).is_err(), "{rejected}");
    }
}

#[test]
fn providers_fill_in_defaults_that_the_configuration_overrides() {
    let resolve = |config: Value| serde_json::from_value::<Config>(config).unwrap().resolve();
    let (settings, key) = resolve(json!({"provider": "deepseek"})).unwrap();
    assert_eq!(settings.base_url, "https://api.deepseek.com");
    assert_eq!(settings.model.as_deref(), Some("deepseek-chat"));
    assert!(!settings.loopback);
    assert_eq!(key, Some(("DEEPSEEK_API_KEY".to_owned(), true)));

    let (settings, key) = resolve(
        json!({"provider": "deepseek", "model": "deepseek-reasoner", "api_key_env": "MY_KEY"}),
    )
    .unwrap();
    assert_eq!(settings.model.as_deref(), Some("deepseek-reasoner"));
    assert_eq!(key, Some(("MY_KEY".to_owned(), true)));

    let (settings, key) = resolve(json!({"provider": "llamacpp"})).unwrap();
    assert_eq!(settings.base_url, "http://127.0.0.1:8080/v1");
    assert!(settings.model.is_none() && settings.loopback);
    assert_eq!(key, Some(("RAH_LLAMA_CPP_API_KEY".to_owned(), false)));

    let (settings, key) =
        resolve(json!({"provider": "ollama", "base_url": "http://127.0.0.1:9999/v1"})).unwrap();
    assert_eq!(settings.base_url, "http://127.0.0.1:9999/v1");
    assert_eq!(key, None);

    let (settings, key) = resolve(json!({"base_url": "https://gateway.example/v1"})).unwrap();
    assert!(settings.model.is_none());
    assert_eq!(key, None);

    // A llama-server on the network without a key; the optional key is
    // checked when it is read.
    let (settings, key) =
        resolve(json!({"provider": "llamacpp", "base_url": "http://172.16.3.14:8080/v1"})).unwrap();
    assert!(!settings.loopback && cleartext(&settings));
    assert_eq!(key, Some(("RAH_LLAMA_CPP_API_KEY".to_owned(), false)));

    for (bad, message) in [
        (json!({}), "needs `base_url` or `provider`"),
        (json!({"provider": "nope"}), "provider must be one of"),
        (json!({"base_url": "ftp://10.0.0.1/v1"}), "base_url must be"),
        // A required key is never sent in clear text to another host.
        (
            json!({"base_url": "http://10.0.0.1/v1", "api_key_env": "MY_KEY"}),
            "plain http",
        ),
        (
            json!({"provider": "deepseek", "base_url": "http://api.deepseek.com"}),
            "plain http",
        ),
        (
            json!({"provider": "ollama", "max_tokens": 0}),
            "max_tokens must be",
        ),
        (
            json!({"provider": "ollama", "temperature": 3.0}),
            "temperature must be",
        ),
    ] {
        let error = resolve(bad.clone()).err().unwrap();
        assert!(error.contains(message), "{bad}: {error}");
    }
}

#[tokio::test]
async fn plugin_mounts_for_local_servers_and_fails_closed_without_a_required_key() {
    let kernel = Kernel::new();
    let status = kernel
        .mount(
            Arc::new(ChatCompletionsPlugin::new("ollama")),
            MountOptions::with_config(json!({"provider": "ollama"})),
        )
        .await
        .unwrap();
    assert_eq!(status, PluginStatus::Active);

    let status = kernel
        .mount(
            Arc::new(ChatCompletionsPlugin::new("keyed")),
            MountOptions::with_config(
                json!({"provider": "deepseek", "api_key_env": "RAH_TEST_UNSET_KEY_7F3A"}),
            ),
        )
        .await
        .unwrap();
    assert!(
        matches!(&status, PluginStatus::Failed { message } if message.contains("RAH_TEST_UNSET_KEY_7F3A is not set")),
        "{status:?}"
    );
    for (id, config) in [
        ("empty", Value::Null),
        ("typo", json!({"provider": "ollama", "modle": "x"})),
    ] {
        let status = kernel
            .mount(
                Arc::new(ChatCompletionsPlugin::new(id)),
                MountOptions::with_config(config),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(status, rah_api::kernel::KernelError::InvalidConfig { .. }),
            "{status:?}"
        );
    }
}

#[test]
fn a_key_pasted_as_the_variable_name_is_refused_without_echoing_it() {
    let pasted = "sk-abc123-this-is-a-secret-key";
    let error = read_key(pasted, true).unwrap_err();
    assert!(error.contains("NAME of an environment variable"), "{error}");
    assert!(!error.contains(pasted), "{error}");
    let error = read_key(&"a".repeat(80), true).unwrap_err();
    assert!(error.contains("NAME of an environment variable"), "{error}");
}

#[tokio::test]
async fn health_reports_reachable_unauthorized_and_down_servers() {
    let server = Server::new(vec![
        Reply::Json(200, json!({"data": []})),
        Reply::Json(404, json!({})),
        Reply::Json(401, json!({"error": KEY})),
    ])
    .await;
    let up = model(settings(&server, Some("m")));
    let health = || up.health(CancellationToken::new());
    assert_eq!(health().await, ModelHealth::Reachable);
    // A gateway without `/models` is still up.
    assert_eq!(health().await, ModelHealth::Reachable);
    let ModelHealth::Unavailable(reason) = health().await else {
        panic!("a refused key must be unavailable");
    };
    assert!(!reason.contains(KEY), "{reason}");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let (base_url, loopback) = base_url(&format!("http://{address}/v1")).unwrap();
    let down = model(Settings {
        base_url,
        model: None,
        max_tokens: None,
        context_window_tokens: None,
        strata_count_tokens: true,
        temperature: None,
        enable_thinking: None,
        effort: None,
        llamacpp: false,
        compatible_props: true,
        loopback,
    });
    assert!(matches!(
        down.health(CancellationToken::new()).await,
        ModelHealth::Unavailable(_)
    ));
}

#[tokio::test]
async fn busy_statuses_are_unavailable_and_carry_retry_after() {
    let server = Server::new(vec![
        Reply::Limited(429),
        Reply::Status(502, "application/json"),
        Reply::Status(400, "application/json"),
    ])
    .await;
    let model = model(settings(&server, Some("m")));
    let mut errors = Vec::new();
    for _ in 0..3 {
        errors.push(
            collect(&model, request(user("x"), vec![]))
                .await
                .unwrap_err(),
        );
    }
    let seven = Some(std::time::Duration::from_secs(7));
    assert!(
        matches!(&errors[0], ModelError::Unavailable { message, retry_after } if message.contains("429") && *retry_after == seven)
    );
    assert!(
        matches!(&errors[1], ModelError::Unavailable { message, retry_after } if message.contains("502") && retry_after.is_none())
    );
    assert!(matches!(&errors[2], ModelError::Rejected(_)));
}

#[tokio::test]
async fn a_request_that_does_not_fit_is_a_context_overflow() {
    let message = "request exceeds the context window: prompt (236079 tokens) leaves no room to answer in the context (131072); requests are never truncated";
    let overflow = json!({"error": {"message": message}});
    let server = Server::new(vec![
        Reply::Body(
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 65536 tokens"}}"#,
        ),
        Reply::Body(
            400,
            r#"{"error":{"type":"exceed_context_size_error","message":"the request exceeds the available context size"}}"#,
        ),
        Reply::Json(400, overflow.clone()),
        Reply::Json(500, overflow.clone()),
        Reply::Sse(frames(&[overflow])),
        Reply::Limited(500),
        Reply::Body(422, r#"{"error":{"message":"unknown field"}}"#),
    ])
    .await;
    let model = model(settings(&server, Some("m")));
    let mut errors = Vec::new();
    for _ in 0..7 {
        errors.push(
            collect(&model, request(user("x"), vec![]))
                .await
                .unwrap_err(),
        );
    }
    for error in &errors[..5] {
        assert!(
            matches!(error, ModelError::ContextOverflow(m) if !m.contains("65536") && !m.contains("236079")),
            "{error:?}"
        );
    }
    assert!(
        matches!(&errors[5], ModelError::Unavailable { retry_after: Some(delay), .. } if delay.as_secs() == 7)
    );
    assert!(matches!(&errors[6], ModelError::Rejected(m) if m.contains("422")));
}
