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
    Json(u16, Value),
    Sse(String),
    Status(u16, &'static str),
    /// A status with a `Retry-After: 7` header.
    Limited(u16),
    /// A status with this JSON body.
    Body(u16, &'static str),
    Hold,
}

/// Serves scripted replies to sequential connections and captures requests.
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
                    Reply::Json(status, value) => (status, "application/json", value.to_string()),
                    Reply::Sse(body) => (200, "text/event-stream", body),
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

fn frames(events: &[Value]) -> String {
    events.iter().map(|v| format!("data: {v}\n\n")).collect()
}

fn completed(output: Vec<Value>) -> Value {
    json!({"type":"response.completed","response":{"id":"r","status":"completed","output":output}})
}

fn text_events(text: &str) -> Vec<Value> {
    let item = json!({"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":text}]});
    let mut events = vec![json!({"type":"response.created"})];
    for piece in text.split_inclusive(' ') {
        events.push(json!({"type":"response.output_text.delta","delta":piece}));
    }
    events.push(completed(vec![item]));
    events
}

fn function_events(name: &str, arguments: &str, with_indices: bool) -> Vec<Value> {
    let item = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":name,"arguments":arguments});
    let mut added = item.clone();
    added["arguments"] = json!("");
    let mut events = vec![
        json!({"type":"response.output_item.added","output_index":0,"item":added}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":arguments}),
        json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_1","arguments":arguments}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        completed(vec![item.clone()]),
    ];
    if !with_indices {
        events.retain(|e| e["type"] != "response.function_call_arguments.done");
        for event in &mut events {
            if let Some(map) = event.as_object_mut() {
                map.remove("output_index");
            }
        }
    }
    events
}

fn tool(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: ToolName::new(name),
        description: "test".into(),
        input_schema: json!({"type":"object"}),
        permission: PermissionLevel::Read,
    }
}

fn request(items: Vec<ContextItem>) -> ModelRequest {
    ModelRequest {
        model: None,
        items,
        tools: vec![tool("fs.read")],
    }
}

fn user(text: &str) -> Vec<ContextItem> {
    vec![ContextItem::User { text: text.into() }]
}

fn openai(server: &Server) -> ResponsesModel {
    let endpoint = openai_endpoint(Some(&format!("{}/v1/responses", server.origin))).unwrap();
    ResponsesModel::openai(endpoint, KEY.into(), "gpt-test".into(), None).unwrap()
}

async fn collect(
    model: &ResponsesModel,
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
async fn openai_streams_text_and_sends_a_bounded_request() {
    let server = Server::new(vec![Reply::Sse(frames(&text_events("hello there")))]).await;
    let model = openai(&server);
    let request = request(user("繁體\n\"路徑\""));
    let body_bytes = model.request_body_bytes(&request).await.unwrap();
    let events = collect(&model, request).await.unwrap();
    assert_eq!(text(&events), "hello there");
    assert_eq!(events.last(), Some(&ModelEvent::Completed));

    let (head, body) = &server.requests()[0];
    assert!(head.starts_with("POST /v1/responses HTTP/1.1"));
    assert!(
        head.to_ascii_lowercase()
            .lines()
            .any(|line| line == format!("content-length: {body_bytes}"))
    );
    assert!(head.to_ascii_lowercase().contains(&format!(
        "authorization: bearer {}",
        KEY.to_ascii_lowercase()
    )));
    assert_eq!(body["model"], "gpt-test");
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(
        body["input"],
        json!([{"role":"user","content":"繁體\n\"路徑\""}])
    );
    assert_eq!(body["tools"][0]["name"], "fs_read");
}

#[tokio::test]
async fn a_tool_free_request_omits_the_tools_field() {
    let server = Server::new(vec![Reply::Sse(frames(&text_events("hi")))]).await;
    let mut request = request(user("hi"));
    request.tools.clear();
    let events = collect(&openai(&server), request).await.unwrap();
    assert_eq!(text(&events), "hi");
    let (_, body) = &server.requests()[0];
    assert!(body.get("tools").is_none(), "{body}");
    assert_eq!(body["store"], false);
}

#[tokio::test]
async fn reported_usage_is_sent_before_completed() {
    let mut events = text_events("hi");
    let last = events.len() - 1;
    events[last]["response"]["usage"] = json!({
        "input_tokens": 120,
        "input_tokens_details": { "cached_tokens": 100 },
        "output_tokens": 7,
        "output_tokens_details": { "reasoning_tokens": 2 },
        "total_tokens": 127
    });
    let server = Server::new(vec![
        Reply::Sse(frames(&events)),
        Reply::Sse(frames(&text_events("hi"))),
    ])
    .await;
    let model = openai(&server);
    let events = collect(&model, request(user("hi"))).await.unwrap();
    assert_eq!(
        events[events.len() - 2..],
        [
            ModelEvent::Usage {
                usage: ModelUsage {
                    context_window_tokens: None,
                    input_tokens: Some(120),
                    output_tokens: Some(7),
                    cached_input_tokens: Some(100),
                },
            },
            ModelEvent::Completed
        ]
    );
    // A response without usage sends none.
    let events = collect(&model, request(user("hi"))).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Usage { .. }))
    );
}

#[tokio::test]
async fn function_calls_map_back_to_the_original_tool_name() {
    let server = Server::new(vec![Reply::Sse(frames(&function_events(
        "fs_read",
        "{\"path\":\"a.txt\"}",
        true,
    )))])
    .await;
    let events = collect(&openai(&server), request(user("read")))
        .await
        .unwrap();
    assert_eq!(
        events,
        [
            ModelEvent::ToolCall {
                call_id: "call_1".into(),
                name: ToolName::new("fs.read"),
                arguments: json!({"path":"a.txt"}),
            },
            ModelEvent::Completed
        ]
    );
}

#[tokio::test]
async fn failures_are_typed_and_carry_no_secrets() {
    let truncated = frames(&text_events("cut")[..2]);
    let api_error = frames(&[json!({"type":"error","message":"secret-ish detail"})]);
    let unknown_tool = frames(&function_events("not_offered", "{}", true));
    let server = Server::new(vec![
        Reply::Status(401, "application/json"),
        Reply::Status(500, "application/json"),
        Reply::Status(200, "application/json"),
        Reply::Sse(truncated),
        Reply::Sse(api_error),
        Reply::Sse(unknown_tool),
    ])
    .await;
    let model = openai(&server);
    let mut errors = Vec::new();
    for _ in 0..6 {
        errors.push(collect(&model, request(user("x"))).await.unwrap_err());
    }
    assert!(matches!(&errors[0], ModelError::Rejected(m) if m.contains("authentication")));
    assert!(
        matches!(&errors[1], ModelError::Unavailable { message, .. } if message.contains("500"))
    );
    assert!(matches!(errors[2], ModelError::Protocol(_)));
    assert!(matches!(errors[3], ModelError::Protocol(_)));
    assert!(matches!(errors[4], ModelError::Rejected(_)));
    assert!(matches!(errors[5], ModelError::Protocol(_)));
    for error in &errors {
        let text = format!("{error} {error:?}");
        assert!(
            !text.contains(KEY) && !text.contains("secret-ish"),
            "{text}"
        );
    }
}

#[tokio::test]
async fn cancellation_ends_an_open_stream() {
    let server = Server::new(vec![Reply::Hold]).await;
    let model = openai(&server);
    let cancel = CancellationToken::new();
    let mut stream = model
        .stream(request(user("x")), cancel.clone())
        .await
        .unwrap();
    cancel.cancel();
    assert_eq!(stream.next().await, Some(Err(ModelError::Cancelled)));
}

fn llama_discovery(models: &[&str]) -> Vec<Reply> {
    vec![
        Reply::Json(200, json!({"status":"ok"})),
        Reply::Json(
            200,
            json!({"data": models.iter().map(|id| json!({"id": id, "meta": {"n_ctx": 4096}})).collect::<Vec<_>>()}),
        ),
    ]
}

#[tokio::test]
async fn llamacpp_discovers_lazily_normalizes_events_and_marks_assistant_messages() {
    let mut replies = vec![Reply::Json(503, json!({"error":"loading"}))];
    replies.extend(llama_discovery(&["qwen"]));
    replies.push(Reply::Sse(frames(&function_events(
        "fs_read",
        "{\"path\":\"b\"}",
        false,
    ))));
    replies.push(Reply::Sse(frames(&text_events("done"))));
    let server = Server::new(replies).await;
    let model = ResponsesModel::llamacpp(
        llamacpp_origin(&server.origin).unwrap(),
        String::new(),
        LlamaConfig::default(),
    )
    .unwrap();

    // The server is still loading: a transport error, and nothing is cached.
    let error = collect(&model, request(user("x"))).await.unwrap_err();
    assert!(
        matches!(&error, ModelError::Transport(m) if m.contains("loading")),
        "{error}"
    );

    let events = collect(&model, request(user("read b"))).await.unwrap();
    assert!(matches!(&events[0], ModelEvent::ToolCall { name, .. } if name.as_str() == "fs.read"));

    let history = vec![
        ContextItem::User { text: "a".into() },
        ContextItem::Assistant { text: "b".into() },
        ContextItem::User { text: "c".into() },
    ];
    let events = collect(&model, request(history)).await.unwrap();
    assert_eq!(text(&events), "done");

    let requests = server.requests();
    assert!(requests[1].0.starts_with("GET /health"));
    assert!(requests[2].0.starts_with("GET /v1/models"));
    assert_eq!(requests[3].1["model"], "qwen");
    // Discovery is cached: the fourth request is the next Responses call.
    assert!(requests[4].0.starts_with("POST /v1/responses"));
    assert_eq!(requests[4].1["input"][1]["type"], "message");
}

#[tokio::test]
async fn llamacpp_reports_the_selected_models_runtime_context_capacity() {
    let mut events = text_events("hi");
    events.last_mut().unwrap()["response"]["usage"] = json!({"input_tokens": 128});
    let server = Server::new(vec![
        Reply::Json(200, json!({"status": "ok"})),
        Reply::Json(
            200,
            json!({"data": [
                {"id": "other", "meta": {"n_ctx": 4096}},
                {"id": "selected", "meta": {"n_ctx": 8192, "n_ctx_train": 131072}}
            ]}),
        ),
        Reply::Sse(frames(&events)),
    ])
    .await;
    let model = ResponsesModel::llamacpp(
        server.origin.clone(),
        String::new(),
        LlamaConfig {
            model: Some("selected".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let events = collect(&model, request(user("hi"))).await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Usage { usage }
        if usage.input_tokens == Some(128) && usage.context_window_tokens == Some(8192)))
    );
}

#[tokio::test]
async fn basalt_status_and_responses_use_the_same_loaded_model_and_limit() {
    let health = json!({"status":"ok", "service":"basalt", "model":"idle", "max_context":131072});
    let catalog = json!({"data":[
        {"id":"idle", "owned_by":"basalt", "status":{"value":"unloaded"}, "meta":{"n_ctx":131072}},
        {"id":"parked", "owned_by":"basalt", "status":{"value":"loaded"}, "parked_mib":8000, "context_length":8192},
        {"id":"active", "owned_by":"basalt", "status":{"value":"loaded"}, "context_length":32768}
    ]});
    let server = Server::new(vec![
        Reply::Json(200, health.clone()),
        Reply::Json(200, catalog),
        Reply::Sse(frames(&text_events("hi"))),
        Reply::Json(200, health),
        Reply::Json(200, json!({"data":[
            {"id":"idle", "owned_by":"basalt", "status":{"value":"loaded"}, "meta":{"n_ctx":0}},
            {"id":"active", "owned_by":"basalt", "status":{"value":"unloaded"}, "context_length":32768}
        ]})),
        Reply::Sse(frames(&text_events("again"))),
    ])
    .await;
    let model =
        ResponsesModel::llamacpp(server.origin.clone(), String::new(), LlamaConfig::default())
            .unwrap();
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.health, ModelHealth::Reachable);
    assert_eq!(status.detected_context_window_tokens, Some(32768));
    let events = collect(&model, request(user("hi"))).await.unwrap();
    assert!(events.iter().any(|event| matches!(
        event, ModelEvent::Usage { usage } if usage.context_window_tokens == Some(32768)
    )));
    assert_eq!(server.requests()[2].1["model"], "active");
    let status = model.status(CancellationToken::new()).await;
    assert_eq!(status.detected_context_window_tokens, Some(131072));
    let events = collect(&model, request(user("again"))).await.unwrap();
    assert!(events.iter().any(|event| matches!(
        event, ModelEvent::Usage { usage } if usage.context_window_tokens == Some(131072)
    )));
    assert_eq!(server.requests()[5].1["model"], "idle");
}

#[tokio::test]
async fn a_configured_llama_capacity_overrides_discovery_even_without_usage_counts() {
    for discovered in [Some(8192), None] {
        let server = Server::new(vec![
            Reply::Json(200, json!({"status": "ok"})),
            Reply::Json(
                200,
                json!({"data": [{"id": "selected", "meta": {"n_ctx": discovered}}]}),
            ),
            Reply::Sse(frames(&text_events("hi"))),
        ])
        .await;
        let config: LlamaConfig =
            serde_json::from_value(json!({"context_window_tokens": 32768})).unwrap();
        let model = ResponsesModel::llamacpp(server.origin.clone(), String::new(), config).unwrap();
        assert_eq!(
            model.configured_context_window_tokens().map(|n| n.get()),
            Some(32768)
        );
        let events = collect(&model, request(user("hi"))).await.unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ModelEvent::Usage { usage }
            if usage.context_window_tokens == Some(32768) && usage.input_tokens.is_none()))
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].0.starts_with("POST /v1/responses "));
    }
}

#[tokio::test]
async fn llamacpp_reads_optional_runtime_capacity_from_model_props_once() {
    let mut events = text_events("hi");
    events.last_mut().unwrap()["response"]["usage"] = json!({"input_tokens": 128});
    for (props, expected) in [
        (
            Reply::Json(200, json!({"default_generation_settings":{"n_ctx":8192}})),
            Some(8192),
        ),
        (Reply::Status(404, "application/json"), None),
    ] {
        let server = Server::new(vec![
            Reply::Json(200, json!({"status":"ok"})),
            Reply::Json(
                200,
                json!({"data":[{"id":"org/model","meta":{"n_ctx_train":131072}}]}),
            ),
            props,
            Reply::Sse(frames(&events)),
            Reply::Sse(frames(&events)),
        ])
        .await;
        let model =
            ResponsesModel::llamacpp(server.origin.clone(), KEY.into(), LlamaConfig::default())
                .unwrap();
        for _ in 0..2 {
            let result = collect(&model, request(user("hi"))).await.unwrap();
            assert!(
                result
                    .iter()
                    .any(|event| matches!(event, ModelEvent::Usage { usage }
                if usage.input_tokens == Some(128) && usage.context_window_tokens == expected))
            );
        }
        let requests = server.requests();
        assert!(requests[2].0.starts_with("GET /props?model=org%2Fmodel "));
        assert!(requests[2].0.contains(&format!("Bearer {KEY}")));
        assert_eq!(requests.len(), 5);
    }
}

#[tokio::test]
async fn llamacpp_requires_an_explicit_model_when_several_are_served() {
    let mut replies = llama_discovery(&["a", "b"]);
    replies.extend(llama_discovery(&["a", "b"]));
    let server = Server::new(replies).await;
    let origin = llamacpp_origin(&server.origin).unwrap();
    let ambiguous =
        ResponsesModel::llamacpp(origin.clone(), String::new(), LlamaConfig::default()).unwrap();
    assert!(matches!(
        collect(&ambiguous, request(user("x"))).await,
        Err(ModelError::Rejected(_))
    ));
    let missing = ResponsesModel::llamacpp(
        origin,
        String::new(),
        LlamaConfig {
            model: Some("c".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(matches!(
        collect(&missing, request(user("x"))).await,
        Err(ModelError::Rejected(m)) if m.contains("not served")
    ));
}

#[tokio::test]
async fn llamacpp_health_reads_readiness_and_served_models_only() {
    let mut replies = vec![Reply::Json(503, json!({"error":"loading"}))];
    replies.extend(llama_discovery(&["qwen"]));
    replies.extend(llama_discovery(&["a", "b"]));
    replies.extend(llama_discovery(&["a", "b"]));
    let server = Server::new(replies).await;
    let origin = llamacpp_origin(&server.origin).unwrap();
    let health = |model: Option<&str>| {
        let model = ResponsesModel::llamacpp(
            origin.clone(),
            String::new(),
            LlamaConfig {
                model: model.map(Into::into),
                ..Default::default()
            },
        )
        .unwrap();
        async move { model.health(CancellationToken::new()).await }
    };
    assert!(matches!(health(None).await, ModelHealth::Unavailable(m) if m.contains("loading")));
    assert_eq!(health(None).await, ModelHealth::Reachable);
    assert!(matches!(health(None).await, ModelHealth::Unavailable(m) if m.contains("several")));
    assert!(matches!(
        health(Some("c")).await,
        ModelHealth::Unavailable(m) if m.contains("does not serve `c`") && m.contains("a, b")
    ));
    // Only discovery requests; no conversation was sent.
    assert!(
        server
            .requests()
            .iter()
            .all(|(line, _)| line.starts_with("GET "))
    );

    let openai = openai(&server);
    assert_eq!(
        openai.health(CancellationToken::new()).await,
        ModelHealth::Unknown
    );
}

#[tokio::test]
async fn llamacpp_sends_images_only_to_a_model_listed_with_image_input() {
    let screenshot = vec![
        ContextItem::User {
            text: "look".into(),
        },
        ContextItem::ToolCall {
            call_id: "c1".into(),
            name: ToolName::new("shot"),
            arguments: json!({}),
        },
        ContextItem::ToolResult {
            call_id: "c1".into(),
            output: rah_protocol::ToolOutput {
                content: vec![rah_protocol::ToolContent::Image(
                    rah_protocol::ImageContent {
                        media_type: "image/png".into(),
                        data: "AAAA".into(),
                    },
                )],
                is_error: false,
            },
        },
    ];
    for (vision, expected) in [
        (
            true,
            json!([
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
            ]),
        ),
        (false, json!("[image/png image, 1 KiB]")),
    ] {
        let modalities = if vision {
            json!(["text", "image"])
        } else {
            json!(["text"])
        };
        let server = Server::new(vec![
            Reply::Json(200, json!({"status":"ok"})),
            Reply::Json(
                200,
                json!({"data": [{"id": "m", "meta": {"n_ctx": 4096}, "architecture": {"input_modalities": modalities}}]}),
            ),
            Reply::Sse(frames(&text_events("seen"))),
        ])
        .await;
        let model = ResponsesModel::llamacpp(
            llamacpp_origin(&server.origin).unwrap(),
            String::new(),
            LlamaConfig::default(),
        )
        .unwrap();
        let events = collect(&model, request(screenshot.clone())).await.unwrap();
        assert_eq!(text(&events), "seen");
        let requests = server.requests();
        assert_eq!(
            requests[2].1["input"][2]["output"], expected,
            "vision {vision}"
        );
    }
}

#[test]
fn endpoints_are_bounded_to_official_or_loopback_origins() {
    assert_eq!(
        openai_endpoint(None).unwrap(),
        "https://api.openai.com/v1/responses"
    );
    assert!(openai_endpoint(Some("http://127.0.0.1:9/v1/responses")).is_ok());
    assert!(openai_endpoint(Some("http://[::1]:9/v1/responses")).is_ok());
    for rejected in [
        "https://evil.example/v1/responses",
        "http://user:pw@127.0.0.1/v1/responses",
        "http://127.0.0.1/v1/responses?x=1",
        "file:///etc/passwd",
    ] {
        assert!(openai_endpoint(Some(rejected)).is_err(), "{rejected}");
    }
    assert_eq!(
        llamacpp_origin("http://localhost:8080/").unwrap(),
        "http://localhost:8080"
    );
    assert_eq!(
        llamacpp_origin("http://10.0.0.2:8080").unwrap(),
        "http://10.0.0.2:8080"
    );
    for rejected in [
        "http://127.0.0.1:8080/v1",
        "http://user:pw@10.0.0.2:8080",
        "ftp://127.0.0.1",
    ] {
        assert!(llamacpp_origin(rejected).is_err(), "{rejected}");
    }
}

#[tokio::test]
async fn plugins_fail_closed_on_missing_credentials_and_bad_configuration() {
    let kernel = Kernel::new();
    let status = kernel
        .mount(
            Arc::new(OpenAiResponsesPlugin::new("openai")),
            MountOptions::with_config(json!({"model":"m","api_key_env":"RAH_TEST_UNSET_KEY_7F3A"})),
        )
        .await
        .unwrap();
    assert!(
        matches!(&status, PluginStatus::Failed { message } if message.contains("RAH_TEST_UNSET_KEY_7F3A is not set")),
        "{status:?}"
    );
    let status = kernel
        .mount(
            Arc::new(OpenAiResponsesPlugin::new("no-model")),
            MountOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(status.to_string().contains("configuration needs `model`"));
    // A server on the network is allowed over plain HTTP, but not with a key.
    let status = kernel
        .mount(
            Arc::new(LlamaCppPlugin::new("remote-llama")),
            MountOptions::with_config(json!({"endpoint":"http://192.168.1.5:8080"})),
        )
        .await
        .unwrap();
    assert_eq!(status, PluginStatus::Active);
    let status = kernel
        .mount(
            Arc::new(LlamaCppPlugin::new("remote-llama-key")),
            MountOptions::with_config(
                json!({"endpoint":"http://192.168.1.5:8080","api_key_env":"PATH"}),
            ),
        )
        .await
        .unwrap_err();
    assert!(status.to_string().contains("plain http"), "{status}");
    assert!(check_key_transport("K", "https://192.168.1.5:8080").is_ok());
    assert!(check_key_transport("K", "http://127.0.0.1:8080").is_ok());
    assert!(check_key_transport("K", "http://[::1]:8080").is_ok());
    assert!(check_key_transport("K", "http://192.168.1.5:8080").is_err());
    let status = kernel
        .mount(
            Arc::new(LlamaCppPlugin::new("llama")),
            MountOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(status, PluginStatus::Active);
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
async fn busy_statuses_are_unavailable_and_carry_retry_after() {
    let server = Server::new(vec![
        Reply::Limited(429),
        Reply::Status(503, "application/json"),
        Reply::Status(400, "application/json"),
    ])
    .await;
    let model = openai(&server);
    let mut errors = Vec::new();
    for _ in 0..3 {
        errors.push(collect(&model, request(user("x"))).await.unwrap_err());
    }
    let seven = Some(std::time::Duration::from_secs(7));
    assert!(
        matches!(&errors[0], ModelError::Unavailable { message, retry_after } if message.contains("429") && *retry_after == seven)
    );
    assert!(
        matches!(&errors[1], ModelError::Unavailable { message, retry_after } if message.contains("503") && retry_after.is_none())
    );
    assert!(matches!(&errors[2], ModelError::Rejected(_)));
}

#[tokio::test]
async fn a_request_that_does_not_fit_is_a_context_overflow() {
    let server = Server::new(vec![
        Reply::Body(
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"maximum context length is 8192 tokens"}}"#,
        ),
        Reply::Body(
            400,
            r#"{"error":{"type":"exceed_context_size_error","message":"the request exceeds the available context size"}}"#,
        ),
        Reply::Body(400, r#"{"error":{"message":"bad parameter"}}"#),
    ])
    .await;
    let model = openai(&server);
    let mut errors = Vec::new();
    for _ in 0..3 {
        errors.push(collect(&model, request(user("x"))).await.unwrap_err());
    }
    assert!(matches!(&errors[0], ModelError::ContextOverflow(m) if !m.contains("8192")));
    assert!(matches!(&errors[1], ModelError::ContextOverflow(_)));
    assert!(matches!(&errors[2], ModelError::Rejected(m) if m.contains("400")));
}

#[tokio::test]
async fn llamacpp_distinguishes_idle_and_total_timeouts_in_a_stream() {
    for (read, total, expected) in [
        (1, 30, "read idle timeout"),
        (30, 1, "request total timeout"),
    ] {
        let mut replies = llama_discovery(&["qwen"]);
        replies.push(Reply::Hold);
        let server = Server::new(replies).await;
        let config = serde_json::from_value(json!({
            "read_timeout_secs": read,
            "request_timeout_secs": total
        }))
        .unwrap();
        let model = ResponsesModel::llamacpp(server.origin.clone(), String::new(), config).unwrap();
        let error = collect(&model, request(user("x"))).await.unwrap_err();
        assert!(
            matches!(&error, ModelError::StreamInterrupted(message)
            if message.contains(expected) && message.contains("last response data")),
            "{error}"
        );
    }
}

#[test]
fn llama_timeouts_require_positive_whole_seconds() {
    for key in [
        "connect_timeout_secs",
        "read_timeout_secs",
        "request_timeout_secs",
    ] {
        for invalid in [json!(0), json!(-1), json!(1.5), json!("30")] {
            assert!(serde_json::from_value::<LlamaConfig>(json!({(key): invalid})).is_err());
        }
    }
}
