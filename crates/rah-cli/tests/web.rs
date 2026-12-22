//! P5 acceptance for `frontend-web`: access control, the session API, turns
//! over the WebSocket and `Ask` approvals answered by a browser.

mod common;

use std::sync::{Arc, Mutex};

use common::{TempDir, config_file, from_file, headless};
use futures::{SinkExt, StreamExt};
use rah_api::{
    Kernel, PluginId,
    host::{FrontendListening, HostNotice},
};
use rah_cli::{Distribution, boot};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

struct Web {
    kernel: Kernel,
    address: String,
    token: String,
    dir: TempDir,
}

/// Boots `dir`'s configuration file with the Web UI on a free port.
fn with_web(mut distribution: Distribution) -> Distribution {
    distribution.plugin.push(toml_spec(
        r#"
[[plugin]]
use = "frontend-web"
config = { bind = "127.0.0.1:0" }
"#,
    ));
    distribution
}

/// Starts the Web UI over a configuration file with user keys, where the
/// settings it saves are kept (ADR 0067).
async fn start(name: &str, adjust: impl FnOnce(&mut Distribution)) -> Web {
    // These tests explicitly work in the fixture's workspace, like --root.
    start_in(TempDir::new(name), |distribution| {
        distribution.set_config("frontend-web", "restore_workspace", json!(false));
        adjust(distribution);
    })
    .await
}

async fn start_in(dir: TempDir, adjust: impl FnOnce(&mut Distribution)) -> Web {
    let mut distribution = with_web(from_file(&dir));
    adjust(&mut distribution);
    let kernel = Kernel::new();
    let url = Arc::new(Mutex::new(None));
    let seen = url.clone();
    let _subscription = kernel
        .handle()
        .subscribe(move |listening: &FrontendListening| {
            *seen.lock().unwrap() = Some(listening.url.clone());
        });
    boot(&kernel, &distribution).await.unwrap();
    let url = url
        .lock()
        .unwrap()
        .clone()
        .expect("frontend-web announced its URL");
    let rest = url.strip_prefix("http://").unwrap();
    let (address, token) = rest.split_once("/#token=").unwrap();
    Web {
        kernel,
        address: address.to_owned(),
        token: token.to_owned(),
        dir,
    }
}

fn toml_spec(text: &str) -> rah_cli::PluginSpec {
    Distribution::parse(text).unwrap().plugin.remove(0)
}

impl Web {
    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .get(format!("http://{}{path}", self.address))
            .bearer_auth(&self.token)
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(format!("http://{}{path}", self.address))
            .bearer_auth(&self.token)
    }

    async fn json(&self, request: reqwest::RequestBuilder) -> Value {
        let response = request.send().await.unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        response.json().await.unwrap()
    }

    async fn socket(
        &self,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let url = format!("ws://{}/api/ws?token={}", self.address, self.token);
        tokio_tungstenite::connect_async(url).await.unwrap().0
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_json(socket: &mut Socket) -> Value {
    loop {
        match socket.next().await.unwrap().unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Close(_) => panic!("socket closed"),
            _ => {}
        }
    }
}

async fn send(socket: &mut Socket, message: Value) {
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
}

/// Collects the model text of a turn until its terminal event; answers
/// approvals with `approve`.
async fn run_turn(
    socket: &mut Socket,
    session: &str,
    input: &str,
    approve: Option<bool>,
) -> (String, String) {
    run_turn_with(socket, session, input, approve, false).await
}

/// `always` also allows the tool for the rest of the session (ADR 0056).
async fn run_turn_with(
    socket: &mut Socket,
    session: &str,
    input: &str,
    approve: Option<bool>,
    always: bool,
) -> (String, String) {
    send(
        socket,
        json!({ "type": "turn", "session": session, "input": input }),
    )
    .await;
    let mut text = String::new();
    loop {
        let message = next_json(socket).await;
        match message["type"].as_str().unwrap() {
            "approval_required" => {
                let approve = approve.expect("no approval expected");
                assert_eq!(message["tool"], "echo");
                send(
                    socket,
                    json!({ "type": "approval", "id": message["id"], "approve": approve, "always": always }),
                )
                .await;
            }
            // Pushed to every window; a turn's own messages follow.
            "approval_resolved" | "ui" | "layout" => {}
            "event" => {
                let event = &message["event"];
                match event["type"].as_str().unwrap() {
                    "model_delta" => text.push_str(event["delta"].as_str().unwrap()),
                    terminal @ ("completed" | "failed" | "cancelled") => {
                        return (terminal.to_owned(), text);
                    }
                    _ => {}
                }
            }
            other => panic!("unexpected {other}: {message}"),
        }
    }
}

#[tokio::test]
async fn the_api_requires_the_token_this_host_and_this_origin() {
    let web = start("web-access", |_| {}).await;
    let base = format!("http://{}", web.address);
    let client = reqwest::Client::new();

    let page = client.get(&base).send().await.unwrap();
    assert!(page.status().is_success());
    assert!(
        page.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'self'")
    );
    let title = concat!("<title>RAH ", env!("CARGO_PKG_VERSION"), "</title>");
    assert!(page.text().await.unwrap().contains(title));

    let status = |request: reqwest::RequestBuilder| async move {
        request.send().await.unwrap().status().as_u16()
    };
    assert_eq!(
        status(client.get(format!("{base}/api/sessions"))).await,
        401
    );
    assert_eq!(
        status(
            client
                .get(format!("{base}/api/sessions"))
                .bearer_auth("0".repeat(64))
        )
        .await,
        401
    );
    assert_eq!(status(web.get("/api/sessions")).await, 200);
    // The token in the URL is taken for the WebSocket only.
    let in_url = |path: &str| client.get(format!("{base}{path}?token={}", web.token));
    assert_eq!(status(in_url("/api/sessions")).await, 401);
    assert_eq!(status(in_url("/api/ui/any/ws")).await, 401);
    // Authorized, and then refused as a plain request: not an upgrade.
    assert_ne!(status(in_url("/api/ws")).await, 401);
    assert_eq!(
        status(web.get("/api/sessions").header("Host", "evil.example")).await,
        403
    );
    assert_eq!(
        status(client.get(&base).header("Host", "attacker.test:80")).await,
        403
    );
    assert_eq!(
        status(
            web.post("/api/sessions")
                .header("Origin", "http://evil.example")
        )
        .await,
        403
    );
    assert_eq!(
        status(
            web.post("/api/sessions")
                .header("Origin", format!("http://{}", web.address))
        )
        .await,
        200
    );

    let url = format!("ws://{}/api/ws", web.address)
        .into_client_request()
        .unwrap();
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
}

#[tokio::test]
async fn sessions_turns_and_forks_work_over_http_and_the_socket() {
    let web = start("web-turns", |_| {}).await;
    let info = web.json(web.get("/api/info")).await;
    assert_eq!(info["guarded"], true);
    assert!(
        info["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "echo")
    );
    let plugins = web.json(web.get("/api/plugins")).await;
    assert!(
        plugins
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "frontend-web" && p["state"] == "active"),
        "{plugins}"
    );

    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut socket = web.socket().await;
    let (end, text) = run_turn(&mut socket, &session, "hello", None).await;
    assert_eq!(
        (end.as_str(), text.as_str()),
        ("completed", "[model-mock] echo returned: hello")
    );

    let records = web.json(web.get(&format!("/api/sessions/{session}"))).await;
    assert_eq!(records.as_array().unwrap().len(), 5);
    assert_eq!(records[0]["entry"]["kind"], "turn_started");

    let fork = web
        .json(
            web.post(&format!("/api/sessions/{session}/fork"))
                .json(&json!({ "at": 1 })),
        )
        .await;
    assert_eq!(fork["parent"]["session"], session.as_str());
    let listed = web.json(web.get("/api/sessions")).await;
    assert_eq!(listed.as_array().unwrap().len(), 2);
    let missing = web.get("/api/sessions/not-a-session").send().await.unwrap();
    assert_eq!(missing.status().as_u16(), 400);

    send(
        &mut socket,
        json!({ "type": "turn", "session": "nope", "input": "x" }),
    )
    .await;
    // A view update pushed after the earlier turns may come first.
    let reply = loop {
        let message = next_json(&mut socket).await;
        if !matches!(message["type"].as_str(), Some("ui" | "layout")) {
            break message;
        }
    };
    assert_eq!(reply["type"], "error", "{reply}");
}

#[tokio::test]
async fn ask_decisions_are_answered_by_the_browser() {
    let web = start("web-ask", |distribution| {
        distribution
            .set_permissions(rah_cli::Permissions::Ask)
            .unwrap();
        distribution.set_config(
            "policy-authority",
            "tools",
            json!({ "echo": "write", "fs.read": "read", "repo.*": "read" }),
        );
    })
    .await;
    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut socket = web.socket().await;
    let (_, text) = run_turn(&mut socket, &session, "approved call", Some(true)).await;
    assert_eq!(text, "[model-mock] echo returned: approved call");
    let (_, text) = run_turn(&mut socket, &session, "denied call", Some(false)).await;
    assert!(text.contains("denied: rejected by the user"), "{text}");
}

#[tokio::test]
async fn loop_settings_and_session_deletion_preserve_a_turn_waiting_for_approval() {
    let web = start("web-loop-busy", |distribution| {
        distribution
            .set_permissions(rah_cli::Permissions::Ask)
            .unwrap();
        distribution.set_config("policy-authority", "tools", json!({ "echo": "write" }));
    })
    .await;
    let session = web.json(web.post("/api/sessions")).await;
    let mut socket = web.socket().await;
    send(
        &mut socket,
        json!({ "type": "turn", "session": session["id"], "input": "busy" }),
    )
    .await;
    let approval = loop {
        let message = next_json(&mut socket).await;
        if message["type"] == "approval_required" {
            break message["id"].clone();
        }
        assert_ne!(message["type"], "error", "{message}");
        assert!(
            !matches!(
                message["event"]["type"].as_str(),
                Some("failed" | "cancelled" | "completed")
            ),
            "{message}"
        );
    };
    let replace = || {
        web.request(reqwest::Method::PUT, "/api/settings/loop")
            .json(&json!({ "id": "loop-react", "kind": "loop-plan", "config": {} }))
    };
    assert_eq!(web.status(replace()).await.0, 409);
    let session_path = format!("/api/sessions/{}", session["id"].as_str().unwrap());
    let delete = || web.request(reqwest::Method::DELETE, &session_path);
    assert_eq!(web.status(delete()).await.0, 409);
    let bulk = web
        .json(
            web.post("/api/sessions/delete")
                .json(&json!({ "ids": [session["id"]] })),
        )
        .await;
    assert_eq!(bulk["deleted"], json!([]));
    assert_eq!(bulk["failed"][0]["id"], session["id"]);
    send(
        &mut socket,
        json!({ "type": "approval", "id": approval, "approve": true }),
    )
    .await;
    loop {
        let message = next_json(&mut socket).await;
        assert_ne!(message["type"], "error", "{message}");
        match message["event"]["type"].as_str() {
            Some("completed") => break,
            Some("failed" | "cancelled") => panic!("{message}"),
            _ => {}
        }
    }
    let records = web.json(web.get(&session_path)).await;
    assert!(
        records
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["entry"]["kind"] == "tool_result")
    );
    assert_eq!(web.status(delete()).await.0, 200);
    let job = web
        .json(web.post("/api/jobs").json(&json!({"input":"scheduled"})))
        .await;
    let approval = loop {
        let message = next_json(&mut socket).await;
        if message["type"] == "approval_required" {
            break message["id"].clone();
        }
    };
    assert_eq!(web.status(replace()).await.0, 409);
    let configure = web
        .request(reqwest::Method::PUT, "/api/settings/loop")
        .json(&json!({"id":"loop-react","kind":"loop-react","config":{"max_rounds":3}}));
    assert_eq!(web.status(configure).await.0, 409);
    send(
        &mut socket,
        json!({"type":"approval","id":approval,"approve":true}),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let jobs = web.json(web.get("/api/jobs")).await;
            let state = jobs
                .as_array()
                .unwrap()
                .iter()
                .find(|j| j["id"] == job["id"])
                .unwrap();
            if state["state"] == "done" {
                break;
            }
            assert_eq!(state["state"], "running", "{state}");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(web.json(replace()).await["state"], "active");
}

#[tokio::test]
async fn always_allows_a_tool_for_that_session_only() {
    let web = start("web-always", |distribution| {
        distribution
            .set_permissions(rah_cli::Permissions::Ask)
            .unwrap();
        distribution.set_config(
            "policy-authority",
            "tools",
            json!({ "echo": "write", "fs.read": "read", "repo.*": "read" }),
        );
    })
    .await;
    let new_session = || async {
        web.json(web.post("/api/sessions")).await["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (first, second) = (new_session().await, new_session().await);
    let mut socket = web.socket().await;
    // Asked once, and answered with "for this session".
    let (_, text) = run_turn_with(&mut socket, &first, "one", Some(true), true).await;
    assert_eq!(text, "[model-mock] echo returned: one");
    // `None` panics if the browser is asked again: it is not.
    let (_, text) = run_turn(&mut socket, &first, "two", None).await;
    assert_eq!(text, "[model-mock] echo returned: two");
    // Another session is asked, and a plain "allow" remembers nothing.
    let (_, text) = run_turn(&mut socket, &second, "three", Some(true)).await;
    assert_eq!(text, "[model-mock] echo returned: three");
    let (_, text) = run_turn(&mut socket, &second, "four", Some(false)).await;
    assert!(text.contains("denied: rejected by the user"), "{text}");
}

/// Runs a turn and answers each approval with `answer` (`approve`,
/// `command`); returns how many approvals were asked and the reply text.
async fn run_shell_turn(
    socket: &mut Socket,
    session: &str,
    input: &str,
    answer: (bool, bool),
) -> (usize, String) {
    send(
        socket,
        json!({ "type": "turn", "session": session, "input": input }),
    )
    .await;
    let (mut asked, mut text) = (0, String::new());
    loop {
        let message = next_json(socket).await;
        match message["type"].as_str().unwrap() {
            "approval_required" => {
                asked += 1;
                assert_eq!(message["tool"], "shell.exec");
                send(
                    socket,
                    json!({ "type": "approval", "id": message["id"], "approve": answer.0, "command": answer.1 }),
                )
                .await;
            }
            "approval_resolved" | "ui" | "layout" => {}
            "error" => panic!("{message}"),
            "event" => {
                let event = &message["event"];
                match event["type"].as_str().unwrap() {
                    "model_delta" => text.push_str(event["delta"].as_str().unwrap()),
                    "completed" | "failed" | "cancelled" => return (asked, text),
                    _ => {}
                }
            }
            other => panic!("unexpected {other}: {message}"),
        }
    }
}

#[tokio::test]
async fn an_approved_command_can_be_allowed_from_now_on() {
    let web = start("web-allow-command", |distribution| {
        distribution
            .set_permissions(rah_cli::Permissions::Ask)
            .unwrap();
    })
    .await;
    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let version = r#"/call shell.exec {"program":"rustc","args":["--version"]}"#;
    let other = r#"/call shell.exec {"program":"rustc","args":["--print","sysroot"]}"#;
    let mut socket = web.socket().await;

    // Asked, and allowed "from now on": the call runs.
    let (asked, text) = run_shell_turn(&mut socket, &session, version, (true, true)).await;
    assert_eq!(asked, 1, "{text}");
    assert!(text.contains("exit_code"), "{text}");
    let (_, policy) = instance(&web.kernel, "policy-authority").unwrap();
    assert_eq!(policy["commands"], json!([["rustc", "--version"]]));
    // The same command is not asked about again, in any session.
    let session_two = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(wait_active(&web.kernel, "policy-authority").await);
    let (asked, text) = run_shell_turn(&mut socket, &session_two, version, (false, false)).await;
    assert_eq!(asked, 0, "{text}");
    assert!(text.contains("exit_code"), "{text}");
    // Other arguments are still asked about; a denial adds no rule.
    let (asked, text) = run_shell_turn(&mut socket, &session, other, (false, true)).await;
    assert_eq!(asked, 1, "{text}");
    assert!(text.contains("denied: rejected by the user"), "{text}");
    let (_, policy) = instance(&web.kernel, "policy-authority").unwrap();
    assert_eq!(policy["commands"], json!([["rustc", "--version"]]));

    // The rule is kept in the configuration file, so a restart keeps it.
    let text = std::fs::read_to_string(config_file(&web.dir)).unwrap();
    assert!(
        text.contains("commands = [[\"rustc\", \"--version\"]]"),
        "{text}"
    );
    let restarted = from_file(&web.dir);
    let policy = restarted
        .plugin
        .iter()
        .find(|spec| spec.kind == "policy-authority")
        .unwrap();
    assert_eq!(policy.config["commands"], json!([["rustc", "--version"]]));
}

#[tokio::test]
async fn file_changes_are_undone_over_http_and_the_model_is_told() {
    let web = start("web-undo", |distribution| {
        distribution.set_config("policy-authority", "approve", json!(["repo.create-file"]));
    })
    .await;
    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let changes = format!("/api/sessions/{session}/changes");
    let undo = format!("/api/sessions/{session}/undo");
    let file = web.dir.workspace().join("a.txt");
    let mut socket = web.socket().await;
    let create = r#"/call repo.create-file {"path":"a.txt","content":"a"}"#;
    let (end, _) = run_turn(&mut socket, &session, create, None).await;
    assert_eq!(end, "completed");
    assert!(file.exists());

    let listed = web.json(web.get(&changes)).await;
    assert_eq!(listed["available"], true);
    assert_eq!(listed["changes"][0]["tool"], "repo.create-file");
    assert_eq!(listed["changes"][0]["files"], json!(["a.txt"]));
    let done = web.json(web.post(&undo)).await;
    assert_eq!(done["removed"], json!(["a.txt"]));
    assert_eq!(done["remaining"], 0);
    assert!(!file.exists());
    let nothing = web.post(&undo).send().await.unwrap();
    assert_eq!(nothing.status(), 404);

    // The next turn's input starts with the note (the mock echoes it).
    let (_, text) = run_turn(&mut socket, &session, "what now", None).await;
    assert!(
        text.contains("[RAH: the user undid your `repo.create-file` call (removed a.txt)."),
        "{text}"
    );
    assert!(text.ends_with("what now"), "{text}");
    let (_, text) = run_turn(&mut socket, &session, "again", None).await;
    assert!(!text.contains("[RAH:"), "told once: {text}");

    // A file changed since is not touched.
    run_turn(&mut socket, &session, create, None).await;
    std::fs::write(&file, "mine").unwrap();
    let refused = web.post(&undo).send().await.unwrap();
    assert_eq!(refused.status(), 409);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
    assert_eq!(web.json(web.get(&changes)).await["changes"], json!([]));
}

#[tokio::test]
async fn unmounting_the_frontend_closes_its_sockets() {
    let web = start("web-unmount", |_| {}).await;
    let mut socket = web.socket().await;
    web.kernel
        .unmount(&PluginId::new("frontend-web"))
        .await
        .unwrap();
    let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "the socket stayed open after unmount");
}

impl Web {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("http://{}{path}", self.address))
            .bearer_auth(&self.token)
    }

    async fn status(&self, request: reqwest::RequestBuilder) -> (u16, Value) {
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn plugins_are_stopped_and_started_over_http() {
    use reqwest::Method;
    let web = start("web-stop", |_| {}).await;
    let state = |plugins: &Value, id: &str| {
        plugins
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .map(|p| (p["state"].clone(), p["kind"].clone()))
    };
    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut socket = web.socket().await;

    let (status, reply) = web.status(web.post("/api/plugins/model-mock/stop")).await;
    assert_eq!(
        (status, reply["state"].as_str()),
        (200, Some("stopped")),
        "{reply}"
    );
    let plugins = web.json(web.get("/api/plugins")).await;
    assert_eq!(
        state(&plugins, "model-mock"),
        Some((json!("stopped"), json!("model-mock"))),
        "{plugins}"
    );
    let (terminal, _) = run_turn(&mut socket, &session, "one", None).await;
    assert_eq!(terminal, "failed");

    // While stopped: the id stays taken, and only start and remove apply.
    for (method, path, expected) in [
        (Method::POST, "/api/plugins/model-mock/stop", 409),
        (Method::POST, "/api/plugins/model-mock/restart", 409),
        (Method::PUT, "/api/plugins/model-mock/config", 409),
    ] {
        let request = web.request(method, path).json(&json!({ "config": {} }));
        assert_eq!(web.status(request).await.0, expected, "{path}");
    }
    let (status, _) = web
        .status(
            web.post("/api/plugins")
                .json(&json!({ "kind": "model-mock" })),
        )
        .await;
    assert_eq!(status, 409);

    let (status, reply) = web.status(web.post("/api/plugins/model-mock/start")).await;
    assert_eq!(
        (status, reply["state"].as_str()),
        (200, Some("active")),
        "{reply}"
    );
    let (_, text) = run_turn(&mut socket, &session, "two", None).await;
    assert_eq!(text, "[model-mock] echo returned: two");
    assert_eq!(
        web.status(web.post("/api/plugins/model-mock/start"))
            .await
            .0,
        409
    );

    // Policy plugins and the distribution cannot be stopped.
    assert_eq!(
        web.status(web.post("/api/plugins/policy-authority/stop"))
            .await
            .0,
        400
    );
    assert_eq!(
        web.status(web.post("/api/plugins/distribution/stop"))
            .await
            .0,
        403
    );
    assert_eq!(
        web.status(web.post("/api/plugins/missing/stop")).await.0,
        404
    );
    assert_eq!(
        web.status(web.post("/api/plugins/missing/start")).await.0,
        404
    );

    // Removing a stopped plugin forgets it.
    web.status(web.post("/api/plugins/model-mock/stop")).await;
    assert_eq!(
        web.status(web.request(Method::DELETE, "/api/plugins/model-mock"))
            .await
            .0,
        200
    );
    let plugins = web.json(web.get("/api/plugins")).await;
    assert_eq!(state(&plugins, "model-mock"), None);
}

#[tokio::test]
async fn plugins_are_managed_and_the_model_and_loop_switch_without_a_restart() {
    use reqwest::Method;
    let web = start("web-manage", |_| {}).await;
    let catalog = web.json(web.get("/api/catalog")).await;
    let kinds = catalog["kinds"].as_array().unwrap();
    assert!(
        kinds.contains(&json!("model-mock")) && kinds.contains(&json!("process")),
        "{catalog}"
    );
    // Every kind comes with an example configuration for the editor.
    for kind in kinds {
        let example = &catalog["examples"][kind.as_str().unwrap()];
        assert!(example.is_object(), "{kind}: {example}");
    }
    assert_eq!(
        catalog["examples"]["loop-react"],
        json!({ "max_rounds": 128, "retries": 10, "retry_delay_ms": 2000 })
    );
    // Kinds with help describe their keys for the editor.
    let help_keys = |kind: &str| -> Vec<String> {
        catalog["help"][kind]
            .as_array()
            .unwrap_or_else(|| panic!("{kind}: {catalog}"))
            .iter()
            .map(|entry| entry["key"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(help_keys("sandbox-process").contains(&"inherit_env_extra".to_owned()));
    assert!(help_keys("sandbox-os").contains(&"inherit_env_extra".to_owned()));
    assert!(help_keys("tools-shell").contains(&"allow_programs".to_owned()));
    assert!(help_keys("loop-react").contains(&"max_rounds".to_owned()));
    let plugins = web.json(web.get("/api/plugins")).await;
    let find = |plugins: &Value, id: &str| {
        plugins
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .cloned()
    };
    assert_eq!(find(&plugins, "model-mock").unwrap()["kind"], "model-mock");
    assert_eq!(find(&plugins, "distribution").unwrap()["locked"], true);

    // One socket and one session for the whole test: nothing restarts.
    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut socket = web.socket().await;
    let (_, text) = run_turn(&mut socket, &session, "one", None).await;
    assert_eq!(text, "[model-mock] echo returned: one");

    let (status, reply) = web
        .status(
            web.post("/api/plugins/model-mock/replace")
                .json(&json!({ "kind": "model-mock", "config": { "label": "B" } })),
        )
        .await;
    assert_eq!(
        (status, reply["id"].as_str(), reply["state"].as_str()),
        (200, Some("model-mock-2"), Some("active")),
        "{reply}"
    );
    let (_, text) = run_turn(&mut socket, &session, "two", None).await;
    assert_eq!(text, "[B] echo returned: two");

    let (status, reply) = web
        .status(
            web.post("/api/plugins/loop-react/replace").json(
                &json!({ "kind": "loop-react", "id": "loop-b", "config": { "max_rounds": 4 } }),
            ),
        )
        .await;
    assert_eq!(
        (status, reply["id"].as_str()),
        (200, Some("loop-b")),
        "{reply}"
    );
    let (_, text) = run_turn(&mut socket, &session, "/notool three", None).await;
    // Two earlier turns of four context items each: the history survived.
    assert_eq!(text, "[B] you said: three (10 earlier items)");

    let (status, _) = web
        .status(
            web.request(Method::PUT, "/api/plugins/model-mock-2/config")
                .json(&json!({ "config": { "label": "C" } })),
        )
        .await;
    assert_eq!(status, 200);
    let (_, text) = run_turn(&mut socket, &session, "four", None).await;
    assert_eq!(text, "[C] echo returned: four");
    assert_eq!(
        web.status(web.post("/api/plugins/loop-b/restart")).await.0,
        200
    );

    // A replacement with a refused configuration, or one that does not
    // start, keeps the plugin it would replace.
    let (status, reply) = web
        .status(web.post("/api/plugins/model-mock-2/replace").json(
            &json!({ "kind": "model-llamacpp", "config": { "endpoint": "ftp://example.com" } }),
        ))
        .await;
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("invalid configuration"),
        "{reply}"
    );
    let (status, reply) = web
        .status(web.post("/api/plugins/model-mock-2/replace").json(
            &json!({ "kind": "model-llamacpp", "config": { "api_key_env": "RAH_TEST_UNSET_KEY_51E0" } }),
        ))
        .await;
    assert_eq!(status, 409, "{reply}");
    let (_, text) = run_turn(&mut socket, &session, "five", None).await;
    assert_eq!(text, "[C] echo returned: five");

    let (status, _) = web
        .status(
            web.post("/api/plugins")
                .json(&json!({ "kind": "model-mock", "id": "spare", "config": { "label": "S" } })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        web.status(
            web.post("/api/plugins")
                .json(&json!({ "kind": "model-mock", "id": "spare" }))
        )
        .await
        .0,
        409
    );
    assert_eq!(
        web.status(web.request(Method::DELETE, "/api/plugins/spare"))
            .await
            .0,
        200
    );
    let plugins = web.json(web.get("/api/plugins")).await;
    assert!(find(&plugins, "spare").is_none());
    assert!(find(&plugins, "model-mock").is_none() && find(&plugins, "loop-react").is_none());

    assert_eq!(
        web.status(web.request(Method::DELETE, "/api/plugins/distribution"))
            .await
            .0,
        403
    );
    assert_eq!(
        web.status(web.request(Method::DELETE, "/api/plugins/missing"))
            .await
            .0,
        404
    );
    assert_eq!(
        web.status(
            web.post("/api/plugins")
                .json(&json!({ "kind": "model-gpt9" }))
        )
        .await
        .0,
        400
    );
    let unauthorized = reqwest::Client::new()
        .post(format!("http://{}/api/plugins", web.address))
        .json(&json!({ "kind": "model-mock", "id": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status().as_u16(), 401);
}

#[tokio::test]
async fn background_jobs_are_submitted_listed_and_cancelled() {
    use reqwest::Method;
    let web = start("web-jobs", |_| {}).await;
    let job = web
        .json(
            web.post("/api/jobs")
                .json(&json!({ "input": "/notool later", "delay_secs": 3600 })),
        )
        .await;
    assert_eq!(job["state"], "waiting", "{job}");
    let id = job["id"].as_str().unwrap().to_owned();
    let jobs = web.json(web.get("/api/jobs")).await;
    assert!(
        jobs.as_array()
            .unwrap()
            .iter()
            .any(|j| j["id"] == id.as_str())
    );
    assert_eq!(
        web.status(web.request(Method::DELETE, &format!("/api/jobs/{id}")))
            .await
            .0,
        200
    );
    assert_eq!(
        web.status(web.request(Method::DELETE, &format!("/api/jobs/{id}")))
            .await
            .0,
        404
    );
    assert_eq!(
        web.status(web.post("/api/jobs").json(&json!({ "input": "" })))
            .await
            .0,
        400
    );
}

#[tokio::test]
async fn sessions_are_titled_renamed_exported_and_deleted_over_http() {
    use reqwest::Method;
    let web = start("web-session-ops", |_| {}).await;
    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut socket = web.socket().await;
    run_turn(&mut socket, &session, "hello", None).await;

    // `session-titles` names the session after its first turn.
    let find = |list: &Value| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|info| info["id"] == session.as_str())
            .cloned()
            .unwrap()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let titled = loop {
        let info = find(&web.json(web.get("/api/sessions")).await);
        if info["title"].is_string() {
            break info;
        }
        assert!(std::time::Instant::now() < deadline, "no title: {info}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(
        titled["title"], "[model-mock] you said: User: hello",
        "{titled}"
    );
    assert_eq!(titled["preview"], "hello");
    assert!(titled["updated"].as_u64().unwrap() >= titled["created"].as_u64().unwrap());

    let path = format!("/api/sessions/{session}/title");
    let (status, renamed) = web
        .status(
            web.request(Method::PUT, &path)
                .json(&json!({ "title": "  Kyoto\n trip " })),
        )
        .await;
    assert_eq!(
        (status, renamed["title"].as_str()),
        (200, Some("Kyoto trip"))
    );
    assert_eq!(
        web.status(
            web.request(Method::PUT, &path)
                .json(&json!({ "title": " " }))
        )
        .await
        .0,
        400
    );

    let export = web
        .get(&format!("/api/sessions/{session}/export?format=md"))
        .send()
        .await
        .unwrap();
    assert_eq!(export.status().as_u16(), 200);
    assert_eq!(
        export.headers()["content-disposition"],
        format!("attachment; filename=\"rah-session-{session}.md\"").as_str()
    );
    assert!(export.text().await.unwrap().starts_with("# Kyoto trip\n"));
    let json_export = web
        .json(web.get(&format!("/api/sessions/{session}/export?format=json")))
        .await;
    assert_eq!(json_export["session"]["title"], "Kyoto trip");
    assert_eq!(json_export["records"].as_array().unwrap().len(), 5);
    let trace = web
        .get(&format!("/api/sessions/{session}/export?format=trace"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        trace.headers()["content-disposition"],
        format!("attachment; filename=\"rah-session-{session}.txt\"").as_str()
    );
    assert!(trace.text().await.unwrap().starts_with("[USER] hello\n"));
    assert_eq!(
        web.status(web.get(&format!("/api/sessions/{session}/export?format=pdf")))
            .await
            .0,
        400
    );

    // A parent with forks is kept; deleting the fork first allows it.
    let fork = web
        .json(
            web.post(&format!("/api/sessions/{session}/fork"))
                .json(&json!({ "at": 1 })),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, refused) = web
        .status(web.request(Method::DELETE, &format!("/api/sessions/{session}")))
        .await;
    assert_eq!(status, 409, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains(&fork));
    for id in [&fork, &session] {
        assert_eq!(
            web.status(web.request(Method::DELETE, &format!("/api/sessions/{id}")))
                .await
                .0,
            200
        );
    }
    assert_eq!(web.json(web.get("/api/sessions")).await, json!([]));
    assert_eq!(
        web.status(web.request(Method::DELETE, &format!("/api/sessions/{session}")))
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn the_status_line_reports_the_workspace_git_state_and_providers() {
    let web = start("web-status", |_| {}).await;
    let status = web.json(web.get("/api/status")).await;
    assert_eq!(status["model"]["plugin"], "model-mock", "{status}");
    assert_eq!(status["model"]["kind"], "model-mock");
    assert_eq!(status["loop"]["plugin"], "loop-react");
    assert_eq!(status["guarded"], true);
    assert!(status["tools"].as_u64().unwrap() > 0);
    let root = status["workspace"]["root"].as_str().unwrap().to_owned();
    assert!(
        !root.starts_with(r"\?\") && root.ends_with("workspace"),
        "{root}"
    );
    // The temporary workspace is not a Git repository yet.
    assert!(status["workspace"]["git"]["error"].is_string(), "{status}");

    let workspace = std::path::PathBuf::from(&root);
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&workspace)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "-q", "-b", "trunk"]);
    std::fs::write(workspace.join("notes.txt"), "draft").unwrap();
    let git_state = web.json(web.get("/api/status")).await["workspace"]["git"].clone();
    assert_eq!(git_state["branch"], "trunk", "{git_state}");
    assert_eq!(git_state["untracked"], 1, "{git_state}");
    assert_eq!(git_state["changed"], 0);
    assert_eq!(git_state["upstream"], Value::Null);

    // A repository's own configuration cannot start a program through the
    // views, which run without the user asking.
    let marker = web.dir.0.join("fsmonitor-ran");
    let hook = web.dir.0.join("fsmonitor.sh");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\necho ran > '{}'\n",
            marker.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(&[
        "config",
        "core.fsmonitor",
        &hook.display().to_string().replace('\\', "/"),
    ]);
    // The hook works: Git on its own starts it.
    git(&["--no-optional-locks", "status"]);
    assert!(marker.exists(), "the test's hook did not run");
    std::fs::remove_file(&marker).unwrap();

    let git_state = web.json(web.get("/api/status")).await["workspace"]["git"].clone();
    assert_eq!(git_state["branch"], "trunk", "{git_state}");
    web.json(web.get("/api/git/changes")).await;
    web.json(web.get("/api/git/branches")).await;
    assert!(
        !marker.exists(),
        "a view started the configured fsmonitor program"
    );
}

#[tokio::test]
async fn the_workspace_is_browsed_and_switched_without_a_restart() {
    use reqwest::Method;
    let web = start("web-workspace", |_| {}).await;
    let other = web.dir.0.join("other");
    std::fs::create_dir_all(other.join(".git")).unwrap();
    std::fs::write(other.join("note.txt"), "from the other folder").unwrap();

    // The folder browser lists subdirectories and marks Git repositories.
    let base = web.dir.0.display().to_string();
    let listing = web
        .json(web.get(&format!(
            "/api/fs/dirs?path={}",
            base.replace('\\', "%5C").replace(':', "%3A")
        )))
        .await;
    let dirs = listing["dirs"].as_array().unwrap();
    let entry = |name: &str| dirs.iter().find(|dir| dir["name"] == name).cloned();
    assert_eq!(entry("other").unwrap()["git"], true, "{listing}");
    assert_eq!(entry("workspace").unwrap()["git"], false);
    assert!(listing["parent"].is_string());
    assert!(!listing["roots"].as_array().unwrap().is_empty());
    // Without a path it starts at the current workspace.
    let current = web.json(web.get("/api/fs/dirs")).await;
    assert!(
        current["path"].as_str().unwrap().ends_with("workspace"),
        "{current}"
    );

    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut socket = web.socket().await;
    let (status, switched) = web
        .status(
            web.request(Method::PUT, "/api/workspace")
                .json(&json!({ "root": other.display().to_string() })),
        )
        .await;
    assert_eq!(status, 200, "{switched}");
    assert!(
        !switched["root"].as_str().unwrap().starts_with(r"\?\"),
        "{switched}"
    );
    let changed: Vec<&str> = switched["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|plugin| {
            assert_eq!(plugin["state"], "active", "{switched}");
            plugin["id"].as_str().unwrap()
        })
        .collect();
    assert_eq!(
        changed,
        ["sandbox-process", "tools-builtin", "tools-repo-write"]
    );

    // The socket stays connected, but the original session belongs to its old root.
    let (terminal, text) = run_turn(&mut socket, &session, "read note.txt", None).await;
    assert_eq!(terminal, "failed");
    assert!(text.is_empty());

    // The memory notes are the new folder's own: a new session there sees
    // them (one system item before the message).
    let root = switched["root"].as_str().unwrap();
    let memory = web.dir.0.join("memory");
    std::fs::create_dir_all(&memory).unwrap();
    std::fs::write(
        memory.join(rah_plugin_context_default::workspace_file_name(
            std::path::Path::new(root),
        )),
        "- the other folder uses tabs\n",
    )
    .unwrap();
    let fresh = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, text) = run_turn(&mut socket, &fresh, "/notool hi", None).await;
    assert_eq!(text, "[model-mock] you said: hi (3 earlier items)");

    let (terminal, text) = run_turn(&mut socket, &fresh, "read note.txt", None).await;
    assert_eq!(terminal, "completed");
    assert_eq!(text, "[model-mock] fs.read returned: from the other folder");

    let status_line = web.json(web.get("/api/status")).await;
    assert!(
        status_line["workspace"]["root"]
            .as_str()
            .unwrap()
            .ends_with("other"),
        "{status_line}"
    );

    for bad in [
        json!({ "root": web.dir.0.join("missing").display().to_string() }),
        json!({ "root": other.join("note.txt").display().to_string() }),
        json!({ "root": " " }),
    ] {
        assert_eq!(
            web.status(web.request(Method::PUT, "/api/workspace").json(&bad))
                .await
                .0,
            400,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn restarting_follows_the_latest_session_over_the_last_browsed_folder() {
    let web = start("web-reopen", |_| {}).await;
    let other = web.dir.0.join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("project.txt"), "reopened").unwrap();
    let opened = web
        .json(
            web.request(reqwest::Method::PUT, "/api/workspace")
                .json(&json!({
                    "name": "product", "folders": [web.dir.workspace(), other], "root": other,
                })),
        )
        .await;
    assert_eq!(opened["remembered"], true);
    let session = web.json(web.post("/api/sessions")).await;
    assert_eq!(session["workspace"], opened["root"]);
    // A folder visited without starting a session should not win at startup.
    web.json(
        web.request(reqwest::Method::PUT, "/api/workspace")
            .json(&json!({ "root": web.dir.workspace() })),
    )
    .await;
    web.kernel.shutdown().await.unwrap();

    let web = start_in(web.dir, |_| {}).await;
    let file = web
        .json(web.get("/api/files/content?path=project.txt"))
        .await;
    assert_eq!(file["text"], "reopened");
    assert_eq!(
        web.json(web.get("/api/workspace")).await,
        opened["workspace"]
    );
    web.kernel.shutdown().await.unwrap();

    let web = start_in(web.dir, |distribution| {
        distribution.set_config("frontend-web", "restore_workspace", json!(false));
    })
    .await;
    let workspace = web.json(web.get("/api/workspace")).await;
    assert!(workspace["root"].as_str().unwrap().ends_with("workspace"));
    web.json(
        web.request(reqwest::Method::PUT, "/api/workspace")
            .json(&json!({ "root": other })),
    )
    .await;
    web.kernel.shutdown().await.unwrap();

    std::fs::remove_dir_all(other).unwrap();
    let web = start_in(web.dir, |_| {}).await;
    let workspace = web.json(web.get("/api/workspace")).await;
    assert!(workspace["root"].is_null(), "{workspace}");
    assert_eq!(workspace["folders"], json!([]));
    assert!(web.json(web.get("/api/status")).await["workspace"].is_null());
    assert_eq!(
        web.json(web.get("/api/git/changes")).await["repos"],
        json!([])
    );
    web.kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_files_are_listed_and_read_inside_the_workspace_only() {
    let web = start("web-files", |_| {}).await;
    let workspace = web.dir.workspace();
    std::fs::create_dir_all(workspace.join("src").join("ui")).unwrap();
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    std::fs::write(workspace.join("src").join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(workspace.join("README.md"), "# Notes\n").unwrap();
    std::fs::write(workspace.join("blob.bin"), [0_u8, 1, 2, 3]).unwrap();
    std::fs::write(web.dir.0.join("secret.txt"), "outside").unwrap();

    // Folders first, then files; Git's own data is not listed.
    let root = web.json(web.get("/api/files")).await;
    let names: Vec<&str> = root["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["src", "blob.bin", "README.md"], "{root}");
    assert_eq!(root["entries"][0]["dir"], true);
    assert_eq!(root["path"], "");
    assert!(
        root["root"].as_str().unwrap().ends_with("workspace"),
        "{root}"
    );
    let src = web.json(web.get("/api/files?path=src")).await;
    assert_eq!(src["entries"][0]["path"], "src/ui", "{src}");
    assert_eq!(src["entries"][1]["path"], "src/main.rs");

    let file = web
        .json(web.get("/api/files/content?path=src%2Fmain.rs"))
        .await;
    assert_eq!(file["text"], "fn main() {}\n", "{file}");
    assert_eq!(file["folder"], root["root"]);
    assert_eq!(file["editable"], true, "{file}");
    assert_eq!(file["binary"], false);
    assert_eq!(file["truncated"], false);
    let blob = web.json(web.get("/api/files/content?path=blob.bin")).await;
    assert_eq!(blob["binary"], true, "{blob}");
    assert_eq!(blob["editable"], false);
    assert_eq!(blob["text"], "");

    // Nothing outside the workspace, however it is named.
    let absolute = web.dir.0.join("secret.txt").display().to_string();
    for path in [
        "..%2Fsecret.txt",
        "src%2F..%2F..%2Fsecret.txt",
        &absolute
            .replace('\\', "%5C")
            .replace(':', "%3A")
            .replace('/', "%2F"),
    ] {
        let (status, body) = web
            .status(web.get(&format!("/api/files/content?path={path}")))
            .await;
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body["text"].is_null(), "{body}");
    }
    let (status, _) = web.status(web.get("/api/files/content?path=src")).await;
    assert_eq!(status, 400, "a folder is not a file");
    let (status, _) = web.status(web.get("/api/files?path=missing")).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn workspace_editor_saves_only_the_complete_original_in_its_own_folder() {
    use reqwest::Method;
    let web = start("web-file-save", |_| {}).await;
    let workspace = web.dir.workspace();
    let file = workspace.join("note.txt");
    let original = "\u{feff}第一行\r\n";
    std::fs::write(&file, original).unwrap();
    let view = web.json(web.get("/api/files/content?path=note.txt")).await;
    assert_eq!(view["text"], original);
    let save = |text: &str| {
        web.request(Method::PUT, "/api/files/content").json(&json!({
            "folder": view["folder"], "path": view["path"], "original": view["text"], "text": text,
        }))
    };
    // Two editors saving the same version cannot both win, even for edits
    // of exactly the same byte length.
    let a = "\u{feff}第二行\r\n";
    let b = "\u{feff}第三行\r\n";
    let ((first, _), (second, _)) = tokio::join!(web.status(save(a)), web.status(save(b)));
    assert!(matches!((first, second), (200, 409) | (409, 200)));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        if first == 200 { a } else { b }
    );
    assert_eq!(std::fs::read_dir(&workspace).unwrap().count(), 1);

    // A stale tab must never write the same relative name in a new workspace.
    let other = web.dir.0.join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("note.txt"), original).unwrap();
    std::fs::write(&file, original).unwrap();
    web.json(
        web.request(Method::PUT, "/api/workspace")
            .json(&json!({"root": other})),
    )
    .await;
    assert_eq!(web.status(save("wrong folder")).await.0, 400);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    assert_eq!(
        std::fs::read_to_string(other.join("note.txt")).unwrap(),
        original
    );
    web.kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_editor_rejects_unsafe_paths_and_lossy_previews() {
    use reqwest::Method;
    let web = start("web-file-readonly", |_| {}).await;
    let workspace = web.dir.workspace();
    let folder = web.json(web.get("/api/files")).await["root"].clone();
    let save = |path: &str, original: &str, text: &str| {
        web.request(Method::PUT, "/api/files/content").json(&json!({
            "folder": folder, "path": path, "original": original, "text": text,
        }))
    };
    std::fs::write(web.dir.0.join("outside.txt"), "before").unwrap();
    for name in [".git", ".rah", "src"] {
        std::fs::create_dir(workspace.join(name)).unwrap();
        std::fs::write(workspace.join(name).join("data"), "before").unwrap();
    }
    for path in [
        "../outside.txt",
        ".git/data",
        ".rah/data",
        "src",
        "missing",
        "src/data:stream",
    ] {
        assert!(
            (400..500).contains(&web.status(save(path, "before", "after")).await.0),
            "{path}"
        );
    }
    assert!(!workspace.join("missing").exists());
    assert_eq!(
        std::fs::read_to_string(web.dir.0.join("outside.txt")).unwrap(),
        "before"
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("src/data", workspace.join("link")).unwrap();
        assert_eq!(web.status(save("link", "before", "after")).await.0, 403);
    }
    for bytes in [vec![0, 1], vec![0xff], vec![b'x'; 512 * 1024 + 1]] {
        let file = workspace.join("bad.txt");
        std::fs::write(&file, &bytes).unwrap();
        let view = web.json(web.get("/api/files/content?path=bad.txt")).await;
        assert_eq!(view["editable"], false);
        assert_eq!(
            web.status(save("bad.txt", view["text"].as_str().unwrap(), "bad"))
                .await
                .0,
            409
        );
        assert_eq!(std::fs::read(file).unwrap(), bytes);
    }
    for invalid in ["a\0b".to_owned(), "x".repeat(512 * 1024 + 1)] {
        assert_eq!(
            web.status(save("src/data", "before", &invalid)).await.0,
            400
        );
    }
    assert_eq!(
        std::fs::read_to_string(workspace.join("src/data")).unwrap(),
        "before"
    );
    assert_eq!(web.status(save("src/data", "before", "")).await.0, 200);
    assert_eq!(std::fs::read(workspace.join("src/data")).unwrap(), b"");
    web.kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn git_changes_and_diffs_are_shown_and_branches_switched() {
    let web = start("web-git", |_| {}).await;
    let workspace = web.dir.workspace();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
            ])
            .args(args)
            .current_dir(&workspace)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    // Not a repository yet: the view says so.
    let changes = web.json(web.get("/api/git/changes")).await;
    assert!(changes["error"].is_string(), "{changes}");

    git(&["init", "-q", "-b", "trunk"]);
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(workspace.join("src").join("lib.rs"), "one\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "first commit"]);
    std::fs::write(workspace.join("src").join("lib.rs"), "one\ntwo\n").unwrap();
    std::fs::write(workspace.join("notes.txt"), "draft").unwrap();

    let changes = web.json(web.get("/api/git/changes")).await;
    assert_eq!(
        changes["repos"].as_array().map(Vec::len),
        Some(1),
        "{changes}"
    );
    let changes = &changes["repos"][0];
    assert_eq!(changes["path"], "", "{changes}");
    assert_eq!(changes["branch"], "trunk", "{changes}");
    let brief: Vec<(String, String)> = changes["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| {
            (
                change["path"].as_str().unwrap().to_owned(),
                change["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(
        brief.contains(&("src/lib.rs".into(), "M".into())),
        "{changes}"
    );
    assert!(
        brief.contains(&("notes.txt".into(), "U".into())),
        "{changes}"
    );

    let diff = web.json(web.get("/api/git/diff?path=src%2Flib.rs")).await;
    let text = diff["text"].as_str().unwrap();
    assert!(text.contains("\n+two"), "{diff}");
    assert_eq!(diff["truncated"], false);

    // Only plain paths inside the workspace.
    for refused in [
        "/api/git/diff?path=..%2Fsecret",
        "/api/git/diff?path=%2Fetc%2Fpasswd",
        "/api/git/diff?path=",
    ] {
        let (status, body) = web.status(web.get(refused)).await;
        assert_eq!(status, 400, "{refused}: {body}");
    }

    // Branches are listed, and only a listed one can be switched to.
    git(&["branch", "side"]);
    let branches = web.json(web.get("/api/git/branches")).await;
    assert_eq!(branches["current"], "trunk", "{branches}");
    let names: Vec<_> = branches["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|branch| branch["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["side", "trunk"], "{branches}");
    for refused in ["--detach", "HEAD~1", "missing"] {
        let (status, body) = web
            .status(
                web.post("/api/git/checkout")
                    .json(&serde_json::json!({ "branch": refused })),
            )
            .await;
        assert_eq!(status, 400, "{refused}: {body}");
    }
    let switched = web
        .json(
            web.post("/api/git/checkout")
                .json(&serde_json::json!({ "branch": "side" })),
        )
        .await;
    assert_eq!(switched["branch"], "side", "{switched}");
    let changes = web.json(web.get("/api/git/changes")).await;
    assert_eq!(changes["repos"][0]["branch"], "side", "{changes}");
}

#[tokio::test]
async fn git_views_stay_inside_a_project_below_the_repository_root() {
    let web = start("web-project-under-repo", |_| {}).await;
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
            ])
            .args(args)
            .current_dir(&web.dir.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    let project = web.dir.workspace();
    std::fs::write(project.join("inside.txt"), "before\n").unwrap();
    git(&["add", "workspace/inside.txt"]);
    git(&["commit", "-q", "-m", "project file"]);
    std::fs::write(web.dir.0.join("outside.txt"), "unrelated").unwrap();
    std::fs::write(project.join("inside.txt"), "after\n").unwrap();
    std::fs::create_dir(project.join("src")).unwrap();
    std::fs::write(project.join("src/a.rs"), "a").unwrap();
    std::fs::write(project.join("src/b.rs"), "b").unwrap();

    let status = web.json(web.get("/api/status")).await;
    let root = &status["workspace"]["git"];
    assert_eq!(root["changed"], 1, "{status}");
    assert_eq!(root["untracked"], 2, "{status}");
    let listing = web.json(web.get("/api/git/changes")).await;
    let paths: Vec<_> = listing["repos"][0]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["inside.txt", "src/a.rs", "src/b.rs"]);
    let diff = web.json(web.get("/api/git/diff?path=inside.txt")).await;
    let patch = diff["text"].as_str().unwrap();
    assert!(
        patch.contains("+after") && !patch.contains("workspace/"),
        "{patch}"
    );
}

#[tokio::test]
async fn several_repositories_in_one_workspace_are_shown_each() {
    let web = start("web-git-repos", |_| {}).await;
    let workspace = web.dir.workspace();
    let git = |dir: &str, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
            ])
            .args(args)
            .current_dir(workspace.join(dir))
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    // Two repositories in folders of a workspace that is none itself.
    for (dir, branch) in [("api", "main"), ("web", "trunk")] {
        std::fs::create_dir_all(workspace.join(dir).join("src")).unwrap();
        git(dir, &["init", "-q", "-b", branch]);
        std::fs::write(workspace.join(dir).join("src").join("lib.rs"), "one\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "first commit"]);
    }
    std::fs::write(
        workspace.join("api").join("src").join("lib.rs"),
        "one\ntwo\n",
    )
    .unwrap();
    std::fs::write(workspace.join("web").join("notes.txt"), "draft").unwrap();

    let changes = web.json(web.get("/api/git/changes")).await;
    let repos = changes["repos"].as_array().unwrap();
    let brief: Vec<_> = repos
        .iter()
        .map(|repo| {
            (
                repo["path"].as_str().unwrap().to_owned(),
                repo["branch"].as_str().unwrap().to_owned(),
                repo["changes"][0]["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        brief,
        [
            ("api".into(), "main".into(), "api/src/lib.rs".into()),
            ("web".into(), "trunk".into(), "web/notes.txt".into()),
        ],
        "{changes}"
    );

    // A diff is read in its repository, and only for a path inside it.
    let diff = web
        .json(web.get("/api/git/diff?repo=api&path=api%2Fsrc%2Flib.rs"))
        .await;
    assert!(diff["text"].as_str().unwrap().contains("\n+two"), "{diff}");
    for refused in [
        "/api/git/diff?repo=api&path=web%2Fsrc%2Flib.rs",
        "/api/git/diff?repo=..&path=api%2Fsrc%2Flib.rs",
        "/api/git/diff?repo=api&path=api",
    ] {
        let (status, body) = web.status(web.get(refused)).await;
        assert_eq!(status, 400, "{refused}: {body}");
    }

    // Branches belong to one repository; switching changes only that one.
    git("web", &["branch", "side"]);
    let branches = web.json(web.get("/api/git/branches?repo=web")).await;
    assert_eq!(branches["current"], "trunk", "{branches}");
    let switched = web
        .json(
            web.post("/api/git/checkout")
                .json(&serde_json::json!({ "branch": "side", "repo": "web" })),
        )
        .await;
    assert_eq!(switched["branch"], "side", "{switched}");
    let changes = web.json(web.get("/api/git/changes")).await;
    assert_eq!(changes["repos"][0]["branch"], "main", "{changes}");
    assert_eq!(changes["repos"][1]["branch"], "side", "{changes}");

    // The status line has each one's state, to show the one in use.
    let status = web.json(web.get("/api/status")).await;
    let repos = status["workspace"]["git"]["repos"].as_array().unwrap();
    let brief: Vec<_> = repos
        .iter()
        .map(|repo| {
            (
                repo["path"].as_str().unwrap().to_owned(),
                repo["branch"].as_str().unwrap().to_owned(),
                repo["changed"].as_u64().unwrap(),
                repo["untracked"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        brief,
        [
            ("api".into(), "main".into(), 1, 0),
            ("web".into(), "side".into(), 0, 1),
        ],
        "{status}"
    );
    assert_eq!(status["workspace"]["git"]["branch"], Value::Null);
}

#[tokio::test]
async fn the_workspace_folder_limit_includes_the_active_root() {
    use reqwest::Method;

    let web = start("web-folder-limit", |_| {}).await;
    let root = web.dir.workspace();
    let folders: Vec<_> = (0..32)
        .map(|n| {
            let path = web.dir.0.join(format!("folder-{n}"));
            std::fs::create_dir(&path).unwrap();
            path
        })
        .collect();
    let update = |body: Value| web.request(Method::PUT, "/api/workspace").json(&body);
    let (status, accepted) = web
        .status(update(json!({ "root": root, "folders": &folders[..31] })))
        .await;
    assert_eq!(status, 200, "{accepted}");
    let saved = accepted["workspace"].clone();
    let saved_paths: Vec<_> = saved["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|folder| folder["path"].clone())
        .collect();
    assert_eq!(saved_paths.len(), 32);
    assert_eq!(saved_paths[0], saved["root"]);

    let (status, rejected) = web
        .status(update(json!({ "root": root, "folders": folders })))
        .await;
    assert_eq!(status, 400, "{rejected}");
    assert_eq!(web.json(web.get("/api/workspace")).await, saved);

    let (status, preferences) = web
        .status(web.request(Method::PUT, "/api/preferences").json(&json!({
            "recent_workspaces": [{ "folders": saved_paths, "root": saved["root"] }],
        })))
        .await;
    assert_eq!(status, 200, "{preferences}");
}

#[tokio::test]
async fn a_workspace_holds_several_folders_and_one_is_active() {
    use reqwest::Method;
    let web = start("web-folders", |_| {}).await;
    let workspace = web.dir.workspace();
    std::fs::write(workspace.join("here.txt"), "first").unwrap();
    let other = web.dir.0.join("other");
    std::fs::create_dir_all(other.join(".git")).unwrap();
    std::fs::write(other.join(".git").join("HEAD"), "ref: refs/heads/side\n").unwrap();
    std::fs::write(other.join("there.txt"), "second").unwrap();
    let outside = web.dir.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "no").unwrap();
    let query = |path: &std::path::Path| {
        path.display()
            .to_string()
            .replace('%', "%25")
            .replace('\\', "%5C")
            .replace(':', "%3A")
            .replace(' ', "%20")
    };

    // At first the workspace is the root alone.
    let first = web.json(web.get("/api/workspace")).await;
    assert_eq!(
        first["folders"].as_array().map(Vec::len),
        Some(1),
        "{first}"
    );
    assert_eq!(first["folders"][0]["active"], true);
    let root = first["root"].as_str().unwrap().to_owned();

    // A second folder joins; the active folder stays and nothing restarts.
    let (status, added) = web
        .status(web.request(Method::PUT, "/api/workspace").json(&json!({
            "root": root,
            "folders": [root, other.display().to_string()],
            "name": "product",
        })))
        .await;
    assert_eq!(status, 200, "{added}");
    assert_eq!(added["plugins"], json!([]), "{added}");
    let folders = added["workspace"]["folders"].as_array().unwrap();
    assert_eq!(added["workspace"]["name"], "product");
    assert_eq!(
        folders
            .iter()
            .map(|folder| (folder["name"].as_str().unwrap(), folder["active"] == true))
            .collect::<Vec<_>>(),
        [("workspace", true), ("other", false)],
        "{added}"
    );
    // The other folder's branch comes from its `HEAD` file.
    assert_eq!(
        folders[1]["repos"],
        json!([{ "path": "", "branch": "side" }])
    );
    let status_line = web.json(web.get("/api/status")).await;
    assert_eq!(status_line["workspace"]["name"], "product", "{status_line}");
    assert_eq!(status_line["workspace"]["folders"], 2);

    // The file browser reads every folder of the workspace, and no other.
    let listing = web
        .json(web.get(&format!("/api/files?folder={}", query(&other))))
        .await;
    let names: Vec<_> = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["there.txt"], "{listing}");
    let file = web
        .json(web.get(&format!(
            "/api/files/content?folder={}&path=there.txt",
            query(&other)
        )))
        .await;
    assert_eq!(file["text"], "second", "{file}");
    let here = web.json(web.get("/api/files/content?path=here.txt")).await;
    assert_eq!(here["text"], "first", "{here}");
    let (status, refused) = web
        .status(web.get(&format!(
            "/api/files/content?folder={}&path=secret.txt",
            query(&outside)
        )))
        .await;
    assert_eq!(status, 400, "{refused}");

    // Making the other folder active keeps the workspace; tools follow it.
    let (status, switched) = web
        .status(
            web.request(Method::PUT, "/api/workspace")
                .json(&json!({ "root": other.display().to_string() })),
        )
        .await;
    assert_eq!(status, 200, "{switched}");
    assert!(switched["root"].as_str().unwrap().ends_with("other"));
    assert!(!switched["plugins"].as_array().unwrap().is_empty());
    assert_eq!(switched["workspace"]["name"], "product");
    assert_eq!(switched["workspace"]["folders"][1]["active"], true);
    let there = web.json(web.get("/api/files/content?path=there.txt")).await;
    assert_eq!(there["text"], "second", "{there}");

    // Opening a folder alone starts a new workspace.
    let (status, alone) = web
        .status(web.request(Method::PUT, "/api/workspace").json(&json!({
            "root": root,
            "folders": [root],
        })))
        .await;
    assert_eq!(status, 200, "{alone}");
    assert_eq!(alone["workspace"]["name"], Value::Null, "{alone}");
    assert_eq!(
        alone["workspace"]["folders"].as_array().map(Vec::len),
        Some(1)
    );
    let (status, _) = web
        .status(web.get(&format!("/api/files?folder={}", query(&other))))
        .await;
    assert_eq!(status, 400);

    for bad in [
        json!({ "root": root, "folders": [web.dir.0.join("missing").display().to_string()] }),
        json!({ "root": root, "folders": [root], "name": "x".repeat(101) }),
        json!({ "root": root, "folders": vec![root.clone(); 33] }),
    ] {
        assert_eq!(
            web.status(web.request(Method::PUT, "/api/workspace").json(&bad))
                .await
                .0,
            400,
            "{bad}"
        );
    }
}

/// Waits until `kind`'s default instance is active in `kernel`.
async fn wait_active(kernel: &Kernel, id: &str) -> bool {
    for _ in 0..200 {
        let active = kernel.plugins().into_iter().any(|(plugin, status)| {
            plugin.as_str() == id && status == rah_api::PluginStatus::Active
        });
        if active {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn web_search_is_switched_on_asks_first_and_is_remembered() {
    use reqwest::Method;
    let web = start("web-search-switch", |_| {}).await;
    let state = web.json(web.get("/api/web-search")).await;
    assert_eq!(state, json!({ "available": true, "enabled": false }));

    let (status, on) = web
        .status(
            web.request(Method::PUT, "/api/web-search")
                .json(&json!({ "enabled": true })),
        )
        .await;
    assert_eq!(status, 200, "{on}");
    assert_eq!(on["enabled"], true, "{on}");
    assert_eq!(on["remembered"], true, "{on}");
    let plugins = web.json(web.get("/api/plugins")).await;
    let policy = plugins
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["kind"] == "policy-authority")
        .unwrap();
    assert_eq!(policy["config"]["decisions"]["web.*"], "ask", "{policy}");
    // The preset's own rules are kept.
    assert_eq!(policy["config"]["tools"]["fs.*"], "read", "{policy}");
    let info = web.json(web.get("/api/info")).await;
    assert!(
        info["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "web.search"),
        "{info}"
    );

    // A call asks first; refusing it sends nothing anywhere.
    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut socket = web.socket().await;
    let input = r#"/call web.search {"query":"rah"}"#;
    send(
        &mut socket,
        json!({ "type": "turn", "session": session, "input": input }),
    )
    .await;
    let mut asked = false;
    let mut text = String::new();
    loop {
        let message = next_json(&mut socket).await;
        match message["type"].as_str().unwrap() {
            "approval_required" => {
                assert_eq!(message["tool"], "web.search", "{message}");
                asked = true;
                send(
                    &mut socket,
                    json!({ "type": "approval", "id": message["id"], "approve": false }),
                )
                .await;
            }
            "event" => match message["event"]["type"].as_str().unwrap() {
                "model_delta" => text.push_str(message["event"]["delta"].as_str().unwrap()),
                "completed" | "failed" | "cancelled" => break,
                _ => {}
            },
            _ => {}
        }
    }
    assert!(asked);
    assert!(text.contains("denied: rejected by the user"), "{text}");

    // It is the `web-search` feature in the file, so a new start has it.
    let text = std::fs::read_to_string(config_file(&web.dir)).unwrap();
    assert!(text.contains("\"web-search\"]"), "{text}");
    let restarted = Kernel::new();
    boot(&restarted, &with_web(from_file(&web.dir)))
        .await
        .unwrap();
    assert!(wait_active(&restarted, "tools-web-search").await);
    restarted.shutdown().await.unwrap();

    let (status, off) = web
        .status(
            web.request(Method::PUT, "/api/web-search")
                .json(&json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, 200, "{off}");
    assert_eq!(off["enabled"], false, "{off}");
    assert!(
        !web.kernel
            .plugins()
            .iter()
            .any(|(id, _)| id.as_str() == "tools-web-search")
    );
    // Off is kept too.
    let again = Kernel::new();
    boot(&again, &with_web(from_file(&web.dir))).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !again
            .plugins()
            .iter()
            .any(|(id, _)| id.as_str() == "tools-web-search")
    );
}

/// The kind and configuration of `kernel`'s plugin `id`, through `admin`.
fn instance(kernel: &Kernel, id: &str) -> Option<(String, Value)> {
    let admin = kernel.handle().get(rah_api::admin::ADMIN)?;
    let instance = admin.instance(&PluginId::new(id))?;
    Some((instance.kind, instance.config))
}

/// Waits until `kernel` has an active plugin of `kind`; returns its id.
async fn wait_kind(kernel: &Kernel, kind: &str) -> Option<String> {
    for _ in 0..200 {
        let found = kernel.plugins().into_iter().find(|(id, status)| {
            *status == rah_api::PluginStatus::Active
                && instance(kernel, id.as_str()).is_some_and(|(k, _)| k == kind)
        });
        if let Some((id, _)) = found {
            return Some(id.as_str().to_owned());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    None
}

#[tokio::test]
async fn model_effort_api_updates_only_effort_and_checks_the_active_provider() {
    use reqwest::Method;

    let dir = TempDir::new("web-model-effort");
    let config = config_file(&dir);
    std::fs::write(
        &config,
        r#"
model = "anthropic/claude-test"
[model_options]
api_key_env = "CARGO_PKG_NAME"
endpoint = "http://127.0.0.1:1/v1/messages"
max_tokens = 4000

[[plugin]]
use = "model-anthropic"
config = { effort = "low" }
"#,
    )
    .unwrap();
    let web = start_in(dir, |_| {}).await;
    let path = "/api/model/effort";
    let put = |level: &str| {
        web.request(Method::PUT, path)
            .json(&json!({ "level": level }))
    };
    let current = web.json(web.get(path)).await;
    assert_eq!(current["level"], "low");
    assert_eq!(
        current["levels"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );

    let (status, _) = web.status(put("unsupported")).await;
    assert_eq!(status, 400);
    let updated = web.json(put("max")).await;
    assert_eq!(updated["level"], "max");
    assert!(updated["save_error"].is_null(), "{updated}");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("effort = \"max\""), "{text}");
    assert!(text.contains("max_tokens = 4000"), "{text}");

    let reset = web.json(put("default")).await;
    assert!(reset["save_error"].is_null(), "{reset}");
    assert_eq!(web.json(web.get(path)).await["level"], "default");
    assert!(
        !std::fs::read_to_string(&config)
            .unwrap()
            .contains("effort =")
    );

    web.json(
        web.request(Method::PUT, "/api/settings/model")
            .json(&json!({
                "id": "model-anthropic", "kind": "model-mock", "config": {}
            })),
    )
    .await;
    let (status, body) = web.status(put("high")).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "Model `model-mock` does not support effort.");
}

#[tokio::test]
async fn chat_completions_effort_is_selectable_and_persisted() {
    use reqwest::Method;

    let dir = TempDir::new("web-chat-effort");
    let config = config_file(&dir);
    std::fs::write(
        &config,
        r#"
model = "openai-compatible/local-model"
[model_options]
base_url = "http://127.0.0.1:1/v1"
enable_thinking = false
"#,
    )
    .unwrap();
    let web = start_in(dir, |_| {}).await;
    let path = "/api/model/effort";
    let put = |level: &str| {
        web.request(Method::PUT, path)
            .json(&json!({ "level": level }))
    };
    let current = web.json(web.get(path)).await;
    assert_eq!(current["level"], "default");
    assert_eq!(
        current["levels"],
        json!(["none", "minimal", "low", "medium", "high", "xhigh", "max"])
    );
    let updated = web.json(put("high")).await;
    assert_eq!(updated["level"], "high");
    assert!(updated["save_error"].is_null(), "{updated}");
    assert_eq!(
        web.json(web.get("/api/status")).await["model"]["effort"],
        "high"
    );
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("effort = \"high\""), "{text}");
    assert!(text.contains("enable_thinking = false"), "{text}");

    let reset = web.json(put("default")).await;
    assert_eq!(reset["level"], "default");
    assert!(reset["save_error"].is_null(), "{reset}");
    assert!(
        !std::fs::read_to_string(&config)
            .unwrap()
            .contains("effort =")
    );
}

#[tokio::test]
async fn settings_are_saved_rolled_back_when_invalid_and_restored_at_start() {
    use reqwest::Method;
    let web = start("web-settings-saved", |_| {}).await;
    let put = |slot: &str, body: Value| {
        web.request(Method::PUT, &format!("/api/settings/{slot}"))
            .json(&body)
    };

    // The model keeps its kind: configured in place.
    let (status, saved) = web
        .status(put(
            "model",
            json!({ "id": "model-mock", "kind": "model-mock", "config": { "label": "Z" } }),
        ))
        .await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["state"], "active", "{saved}");
    assert_eq!(saved["remembered"], true, "{saved}");
    // The loop changes kind: replaced.
    let (status, saved) = web
        .status(put(
            "loop",
            json!({ "id": "loop-react", "kind": "loop-plan", "config": { "max_steps": 3 } }),
        ))
        .await;
    assert_eq!(status, 200, "{saved}");
    // The policy: one decision changed, the rest kept.
    let (_, policy) = instance(&web.kernel, "policy-authority").unwrap();
    let mut changed = policy.clone();
    changed["decisions"] = json!({ "echo": "deny" });
    let (status, saved) = web
        .status(put(
            "tools",
            json!({ "id": "policy-authority", "kind": "policy-authority", "config": changed }),
        ))
        .await;
    assert_eq!(status, 200, "{saved}");

    // A refused policy configuration is not applied and not remembered;
    // tool calls stay guarded.
    let (status, refused) = web
        .status(put(
            "tools",
            json!({ "id": "policy-authority", "kind": "policy-authority", "config": { "unknown": 1 } }),
        ))
        .await;
    assert_eq!(status, 400, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("invalid configuration for plugin `policy-authority`"),
        "{refused}"
    );
    assert!(wait_active(&web.kernel, "policy-authority").await);
    assert_eq!(
        instance(&web.kernel, "policy-authority").unwrap().1,
        changed
    );
    // Unknown slots and kinds that do not fit a slot are refused.
    let (status, _) = web
        .status(put("nothing", json!({ "kind": "model-mock" })))
        .await;
    assert_eq!(status, 400);
    let (status, _) = web
        .status(put("model", json!({ "kind": "loop-plan" })))
        .await;
    assert_eq!(status, 400);

    // The file keeps all three: the model as its key, the loop swapped and
    // the policy as what differs from the base, so assignments a later
    // release adds still reach it.
    let text = std::fs::read_to_string(config_file(&web.dir)).unwrap();
    assert!(text.starts_with("# written by the tests\n"), "{text}");
    assert!(text.contains("[model_options]\nlabel = \"Z\""), "{text}");
    assert!(text.contains("remove = [\"loop-react\"]"), "{text}");
    assert!(text.contains("decisions = { echo = \"deny\" }"), "{text}");
    assert!(!text.contains("repo.create-file"), "{text}");
    // A new start reads them from the file.
    let restarted = Kernel::new();
    boot(&restarted, &with_web(from_file(&web.dir)))
        .await
        .unwrap();
    let plan = wait_kind(&restarted, "loop-plan").await.expect("loop-plan");
    assert_eq!(
        instance(&restarted, &plan).unwrap().1,
        json!({ "max_steps": 3 })
    );
    assert!(wait_kind(&restarted, "loop-react").await.is_none());
    for _ in 0..200 {
        let model = instance(&restarted, "model-mock").map(|(_, config)| config);
        let policy = instance(&restarted, "policy-authority").map(|(_, config)| config);
        if model == Some(json!({ "label": "Z" })) && policy.as_ref() == Some(&changed) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        instance(&restarted, "model-mock").unwrap().1,
        json!({ "label": "Z" })
    );
    assert_eq!(instance(&restarted, "policy-authority").unwrap().1, changed);
}

#[tokio::test]
async fn preference_patches_merge_concurrent_changes_and_clear_the_theme() {
    use reqwest::Method;
    let web = start("web-preference-patches", |_| {}).await;
    let patch = |changes: Value| {
        web.request(Method::PATCH, "/api/preferences")
            .json(&changes)
    };
    let read = || web.json(web.get("/api/preferences"));
    web.json(patch(json!({"theme":"light", "ui_scale":125})))
        .await;
    let (theme, wrap) = tokio::join!(
        web.json(patch(json!({"theme":"midnight"}))),
        web.json(patch(json!({"wrap_files":true, "wrap_activity":true}))),
    );
    assert_eq!(theme["remembered"], true);
    assert_eq!(wrap["remembered"], true);
    let saved = read().await;
    assert_eq!(saved["theme"], "midnight");
    assert_eq!(saved["wrap_files"], true);
    assert_eq!(saved["ui_scale"], 125);

    for changes in [
        json!({"theme":"Bad name", "wrap_files":false}),
        json!({"unknown":null}),
        json!({"ui_scale":201}),
        json!({"side":{"extra":true}}),
    ] {
        assert_eq!(web.status(patch(changes)).await.0, 400);
    }
    assert_eq!(read().await, saved);
    web.json(patch(json!({"theme":null, "wrap_files":false})))
        .await;
    let cleared = read().await;
    assert!(cleared.get("theme").is_none());
    assert!(cleared.get("wrap_files").is_none());
    assert_eq!(cleared["wrap_activity"], true);
    assert_eq!(cleared["ui_scale"], 125);

    // Unreadable data must not be replaced with a partial set of preferences.
    let path = web.dir.storage().join("frontend-web").join("preferences");
    std::fs::write(&path, "invalid").unwrap();
    assert_eq!(web.status(patch(json!({"theme":"dark"}))).await.0, 500);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "invalid");
}

#[tokio::test]
async fn preferences_are_kept_bounded_and_survive_a_restart() {
    use reqwest::Method;
    let web = start("web-preferences", |_| {}).await;
    let put = |body: Value| web.request(Method::PUT, "/api/preferences").json(&body);
    let recent: Vec<String> = (0..10).map(|n| format!("C:/work/{n}")).collect();
    let (status, saved) = web
        .status(put(json!({
            "raw_markdown": true,
            "folders": { "c:/work/0": false, "": true },
            "recent_workspaces": recent,
            "side": { "open": true, "view": "plugins", "width": 480, "tree_ratio": 0.4, "activity_open": true },
            "layout": { "sessions_width": 300, "view_ratio": 0.6 },
            "wrap_files": true,
            "theme": "midnight",
        })))
        .await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["remembered"], true, "{saved}");
    // Only the latest recent workspaces are kept.
    assert_eq!(saved["recent_workspaces"].as_array().unwrap().len(), 8);

    // Refused: unknown fields, an unknown view, too many folders.
    for body in [
        json!({ "colour": "red" }),
        json!({ "side": { "view": "elsewhere" } }),
        json!({ "theme": "Dark; drop" }),
        json!({ "theme": "" }),
        json!({ "wrap_files": "yes" }),
        json!({ "layout": { "sessions_width": -1 } }),
        json!({ "layout": { "sessions_width": 1e9 } }),
        json!({ "layout": (0..33).map(|n| (n.to_string(), json!(1))).collect::<serde_json::Map<_, _>>() }),
        json!({ "folders": (0..1001).map(|n| (n.to_string(), json!(true))).collect::<serde_json::Map<_, _>>() }),
    ] {
        let (status, refused) = web.status(put(body)).await;
        // 422 from the JSON extractor, 400 from the checks.
        assert!(status == 400 || status == 422, "{status}: {refused}");
    }

    // A new start with the same storage reads them back.
    let mut distribution = headless(&web.dir);
    distribution.plugin.push(toml_spec(
        r#"
[[plugin]]
use = "frontend-web"
config = { bind = "127.0.0.1:0" }
"#,
    ));
    web.kernel.shutdown().await.unwrap();
    let restarted = Kernel::new();
    let url = Arc::new(Mutex::new(None));
    let seen = url.clone();
    let _subscription = restarted
        .handle()
        .subscribe(move |listening: &FrontendListening| {
            *seen.lock().unwrap() = Some(listening.url.clone());
        });
    boot(&restarted, &distribution).await.unwrap();
    let url = url.lock().unwrap().clone().unwrap();
    let (address, token) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/#token=")
        .unwrap();
    let stored: Value = reqwest::Client::new()
        .get(format!("http://{address}/api/preferences"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stored["raw_markdown"], true, "{stored}");
    assert_eq!(stored["folders"], json!({ "c:/work/0": false, "": true }));
    assert_eq!(stored["recent_workspaces"][0], "C:/work/0");
    assert_eq!(stored["side"]["view"], "plugins");
    assert_eq!(
        stored["layout"],
        json!({ "sessions_width": 300.0, "view_ratio": 0.6 })
    );
    assert_eq!(stored["wrap_files"], true, "{stored}");
    assert!(stored.get("wrap_activity").is_none(), "{stored}");
    assert_eq!(stored["theme"], "midnight", "{stored}");
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_panel_changes_are_applied_again_at_the_next_start() {
    use reqwest::Method;
    let web = start("web-panel-kept", |_| {}).await;
    let ok = |(status, body): (u16, Value)| assert_eq!(status, 200, "{body}");

    // Mount a second model, configure one from the distribution, stop one
    // (a runtime switch, not kept) and remove one.
    ok(web
        .status(web.request(Method::POST, "/api/plugins").json(
            &json!({ "kind": "model-mock", "id": "model-extra", "config": { "label": "X" } }),
        ))
        .await);
    ok(web
        .status(
            web.request(Method::PUT, "/api/plugins/model-mock/config")
                .json(&json!({ "config": { "label": "Y" } })),
        )
        .await);
    ok(web
        .status(web.request(Method::POST, "/api/plugins/scheduler-basic/stop"))
        .await);
    ok(web
        .status(web.request(Method::DELETE, "/api/plugins/session-titles"))
        .await);
    // Removing the policy works now, but is not carried to the next start.
    ok(web
        .status(web.request(Method::DELETE, "/api/plugins/policy-authority"))
        .await);
    web.kernel.shutdown().await.unwrap();

    let restarted = Kernel::new();
    boot(&restarted, &with_web(from_file(&web.dir)))
        .await
        .unwrap();
    let admin = restarted.handle().get(rah_api::admin::ADMIN).unwrap();
    let mut applied = false;
    for _ in 0..200 {
        applied = instance(&restarted, "model-extra").map(|(_, c)| c)
            == Some(json!({ "label": "X" }))
            && instance(&restarted, "model-mock").map(|(_, c)| c) == Some(json!({ "label": "Y" }))
            && admin.stopped().is_empty()
            && instance(&restarted, "scheduler-basic").is_some()
            && instance(&restarted, "session-titles").is_none();
        if applied {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(applied, "plugins: {:?}", restarted.plugins());
    assert!(wait_active(&restarted, "policy-authority").await);
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_documentation_is_listed_and_read_with_the_token_only() {
    let web = start("web-docs", |_| {}).await;
    let docs = web.json(web.get("/api/docs")).await;
    let docs = docs.as_array().unwrap();
    let configuration = docs
        .iter()
        .find(|doc| doc["id"] == "configuration")
        .expect("the configuration guide is listed");
    assert_eq!(configuration["path"], "docs/CONFIGURATION.md");
    assert!(configuration.get("markdown").is_none(), "{configuration}");
    for doc in docs {
        let id = doc["id"].as_str().unwrap();
        let read = web.json(web.get(&format!("/api/docs/{id}"))).await;
        assert_eq!(read["title"], doc["title"], "{id}");
        assert!(read["markdown"].as_str().unwrap().starts_with("# "), "{id}");
    }
    let missing = web.get("/api/docs/nothing").send().await.unwrap();
    assert_eq!(missing.status(), 404);
    let anonymous = reqwest::Client::new()
        .get(format!("http://{}/api/docs", web.address))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
}

#[tokio::test]
async fn settings_manage_only_installed_skill_files() {
    use reqwest::Method;
    let web = start("web-skills", |_| {}).await;
    let add = |name: &str, text: &str| {
        web.post("/api/skills")
            .json(&json!({ "name": name, "text": text }))
    };
    let path = web.dir.0.join("skills/tea");
    let anonymous = reqwest::Client::new()
        .post(format!("http://{}/api/skills", web.address))
        .json(&json!({ "name": "tea", "text": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    assert_eq!(web.status(add("../tea", "outside")).await.0, 400);
    assert_eq!(web.status(add("tea", "Boil water.")).await.0, 200);
    assert_eq!(web.status(add("tea", "overwrite")).await.0, 409);
    assert_eq!(
        std::fs::read_to_string(path.join("SKILL.md")).unwrap(),
        "Boil water."
    );
    assert_eq!(web.json(web.get("/api/skills")).await, json!(["tea"]));
    std::fs::write(path.join("notes.md"), "keep").unwrap();
    assert_eq!(
        web.status(web.request(Method::DELETE, "/api/skills/tea"))
            .await
            .0,
        200
    );
    assert!(path.join("notes.md").is_file());
    assert_eq!(web.json(web.get("/api/skills")).await, json!([]));
    assert_eq!(
        web.status(web.request(Method::DELETE, "/api/skills/tea"))
            .await
            .0,
        404
    );
    web.json(
        web.request(Method::PUT, "/api/features/skills")
            .json(&json!({ "enabled": false })),
    )
    .await;
    assert_eq!(web.status(add("tea", "disabled")).await.0, 503);
    assert!(!path.join("SKILL.md").exists());
}

#[tokio::test]
async fn features_are_switched_at_once_and_kept_in_the_file() {
    use reqwest::Method;
    let web = start("web-features", |_| {}).await;
    let features = web.json(web.get("/api/features")).await;
    let enabled = |features: &Value, name: &str| {
        features
            .as_array()
            .unwrap()
            .iter()
            .find(|feature| feature["name"] == name)
            .map(|feature| feature["enabled"].as_bool().unwrap())
    };
    // The tests' file turns `titles` on; `todo` is off.
    assert_eq!(enabled(&features, "titles"), Some(true), "{features}");
    assert_eq!(enabled(&features, "todo"), Some(false), "{features}");
    assert_eq!(enabled(&features, "compact"), Some(true), "{features}");
    assert!(features[0]["summary"].is_string(), "{features}");

    let switch = |name: &str, on: bool| {
        web.request(Method::PUT, &format!("/api/features/{name}"))
            .json(&json!({ "enabled": on }))
    };
    for state in [false, true] {
        let (status, reply) = web.status(switch("compact", state)).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["remembered"], true, "{reply}");
        let features = web.json(web.get("/api/features")).await;
        assert_eq!(enabled(&features, "compact"), Some(state), "{features}");
        assert_eq!(
            from_file(&web.dir)
                .plugin
                .iter()
                .any(|spec| spec.kind == "context-compact"),
            state
        );
    }

    let (status, reply) = web.status(switch("todo", true)).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["remembered"], true, "{reply}");
    assert!(wait_active(&web.kernel, "todo").await);
    // The policy entry came with it, so its tools are not denied.
    let (_, policy) = instance(&web.kernel, "policy-authority").unwrap();
    assert_eq!(policy["tools"]["todo.*"], "none", "{policy}");
    let text = std::fs::read_to_string(config_file(&web.dir)).unwrap();
    assert!(text.contains("\"todo\""), "{text}");
    let features = web.json(web.get("/api/features")).await;
    assert_eq!(enabled(&features, "todo"), Some(true));

    let (status, reply) = web.status(switch("todo", false)).await;
    assert_eq!(status, 200, "{reply}");
    assert!(instance(&web.kernel, "todo").is_none());
    let text = std::fs::read_to_string(config_file(&web.dir)).unwrap();
    assert!(!text.contains("\"todo\""), "{text}");

    // An unknown feature changes nothing.
    let (status, reply) = web.status(switch("teleport", true)).await;
    assert_eq!(status, 400, "{reply}");
    let after = std::fs::read_to_string(config_file(&web.dir)).unwrap();
    assert_eq!(after, text);
}
#[cfg(windows)]
#[tokio::test]
async fn dcc_switch_mounts_and_remembers_the_embedded_plugin() {
    for feature in ["maya", "blender"] {
        let web = start("web-dcc-feature", |_| {}).await;
        for enabled in [true, false] {
            let request = web
                .request(reqwest::Method::PUT, &format!("/api/features/{feature}"))
                .json(&json!({ "enabled": enabled }));
            let (status, reply) = web.status(request).await;
            assert_eq!(status, 200, "{reply}");
            assert_eq!(reply["remembered"], true);
            assert_eq!(
                instance(&web.kernel, &format!("tools-{feature}")).is_some(),
                enabled
            );
            let features = web.json(web.get("/api/features")).await;
            let item = features
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["name"] == feature)
                .unwrap();
            assert_eq!(item["enabled"], enabled);
            let text = std::fs::read_to_string(config_file(&web.dir)).unwrap();
            assert_eq!(text.contains(&format!("\"{feature}\"")), enabled);
            if feature == "blender" {
                let (status, reply) = web
                    .status(web.request(reqwest::Method::POST, "/api/features/blender/bridge"))
                    .await;
                if enabled {
                    assert_eq!(status, 200, "{reply}");
                    assert_eq!(reply["is_error"], false);
                    assert_eq!(
                        reply["content"][0]["value"]["filename"],
                        "rah_blender_bridge.py"
                    );
                    assert!(
                        reply["content"][0]["value"]["source"]
                            .as_str()
                            .unwrap()
                            .contains("RAH Bridge")
                    );
                } else {
                    assert_eq!(status, 503, "{reply}");
                }
            }
        }
    }
}

#[tokio::test]
async fn settings_an_earlier_version_stored_are_reported_not_applied() {
    let dir = TempDir::new("web-legacy");
    let stored = dir.storage().join("frontend-web");
    std::fs::create_dir_all(&stored).unwrap();
    std::fs::write(
        stored.join("settings-model"),
        r#"{"kind":"model-mock","config":{"label":"OLD"}}"#,
    )
    .unwrap();
    let kernel = Kernel::new();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let seen = notices.clone();
    let _subscription = kernel.handle().subscribe(move |notice: &HostNotice| {
        seen.lock().unwrap().push(notice.message.clone());
    });
    boot(&kernel, &with_web(from_file(&dir))).await.unwrap();
    let mut reported = false;
    for _ in 0..200 {
        reported = notices.lock().unwrap().iter().any(|message| {
            message.contains("rah config migrate") && message.contains("settings-model")
        });
        if reported {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(reported, "{:?}", notices.lock().unwrap());
    assert_eq!(instance(&kernel, "model-mock").unwrap().1, Value::Null);
    kernel.shutdown().await.unwrap();
}
#[tokio::test]
async fn several_sessions_are_deleted_at_once_forks_first() {
    let web = start("web-delete-many", |_| {}).await;
    let web = &web;
    let new_session = || async {
        web.json(web.post("/api/sessions")).await["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let fork = |parent: String| async move {
        web.json(
            web.post(&format!("/api/sessions/{parent}/fork"))
                .json(&json!({ "at": 0 })),
        )
        .await["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // root <- child <- grandchild, listed parents first; and a lone session.
    let root = new_session().await;
    let child = fork(root.clone()).await;
    let grandchild = fork(child.clone()).await;
    let lone = new_session().await;
    let kept = new_session().await;

    let reply = web
        .json(
            web.post("/api/sessions/delete")
                .json(&json!({ "ids": [root, child, grandchild, lone] })),
        )
        .await;
    assert_eq!(reply["failed"], json!([]), "{reply}");
    let mut deleted: Vec<&str> = reply["deleted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    // Forks went before the sessions they came from.
    let position = |id: &str| deleted.iter().position(|d| *d == id).unwrap();
    assert!(position(&grandchild) < position(&child));
    assert!(position(&child) < position(&root));
    deleted.sort_unstable();
    let mut expected = vec![
        root.as_str(),
        child.as_str(),
        grandchild.as_str(),
        lone.as_str(),
    ];
    expected.sort_unstable();
    assert_eq!(deleted, expected);
    let listed = web.json(web.get("/api/sessions")).await;
    let ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|info| info["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [kept.as_str()]);

    // A parent whose fork is not in the request is refused; the rest goes.
    let parent = new_session().await;
    let outside = fork(parent.clone()).await;
    let other = new_session().await;
    let reply = web
        .json(
            web.post("/api/sessions/delete")
                .json(&json!({ "ids": [parent, other, "00000000-0000-0000-0000-000000000000"] })),
        )
        .await;
    assert_eq!(reply["deleted"], json!([other]), "{reply}");
    let failed = reply["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 2, "{reply}");
    let refusal = failed.iter().find(|f| f["id"] == parent.as_str()).unwrap();
    assert!(
        refusal["error"].as_str().unwrap().contains(&outside),
        "{reply}"
    );

    // Not a session id: nothing is deleted.
    let (status, _) = web
        .status(
            web.post("/api/sessions/delete")
                .json(&json!({ "ids": [kept, "nope"] })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        web.json(web.get("/api/sessions"))
            .await
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn the_removed_mode_keys_stop_the_start_by_name() {
    // Modes were removed (ADR 0070): an old configuration is refused with
    // the key named, never applied in part.
    for key in [r#"mode = "coding""#, "modes = []"] {
        let dir = TempDir::new("modes-removed");
        let mut distribution = headless(&dir);
        distribution.plugin.push(toml_spec(&format!(
            r#"
[[plugin]]
use = "frontend-web"
config = {{ bind = "127.0.0.1:0", {key} }}
"#
        )));
        let Err(error) = boot(&Kernel::new(), &distribution).await else {
            panic!("`{key}` is no longer configuration");
        };
        let error = error.to_string();
        assert!(error.contains("unknown field `mode"), "{error}");
    }
}

fn add_api_groups(distribution: &mut Distribution) {
    for id in ["http-ddt", "http-crm"] {
        distribution.plugin.push(toml_spec(&format!(
                r#"
[[plugin]]
id = "{id}"
use = "tools-http"

[plugin.config]
base_url = "http://127.0.0.1:9"
tools = [
  {{ name = "{id}.order", description = "Looks up one order.", path = "/orders/{{id}}", params = {{ id = {{ type = "string", required = true }} }} }},
]
"#
            )));
    }
}

#[tokio::test]
async fn the_first_group_list_restores_the_saved_choice_even_for_late_plugins() {
    let dir = TempDir::new("saved-api-groups");
    let stored = dir.storage().join("frontend-web");
    std::fs::create_dir_all(&stored).unwrap();
    std::fs::write(stored.join("groups"), r#"["http-ddt"]"#).unwrap();
    let web = start_in(dir, add_api_groups).await;
    let groups = web.json(web.get("/api/groups")).await;
    assert_eq!(
        groups["groups"],
        json!([
            {"id":"http-crm","label":"crm","active":false},
            {"id":"http-ddt","label":"ddt","active":true}
        ])
    );
    web.kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn tools_http_instances_are_api_groups_and_only_one_is_connected() {
    use reqwest::Method;
    let web = start("api-groups", add_api_groups).await;
    let press = |id: &str, on: bool| {
        web.request(Method::PUT, "/api/group")
            .json(&json!({ "id": id, "on": on }))
    };
    let active = || async {
        let groups = web.json(web.get("/api/groups")).await;
        groups["groups"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|group| group["active"] == true)
            .map(|group| group["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };

    // Groups are labelled without `http-`.
    let groups = web.json(web.get("/api/groups")).await;
    assert_eq!(groups["groups"][0]["label"], "crm", "{groups}");
    assert_eq!(groups["groups"][1]["label"], "ddt", "{groups}");

    // The first response already reflects the disconnected default.
    assert_eq!(groups["groups"][0]["active"], false, "{groups}");
    assert_eq!(groups["groups"][1]["active"], false, "{groups}");

    // Pressing one connects it; pressing another replaces it.
    let (status, reply) = web.status(press("http-ddt", true)).await;
    assert_eq!(status, 200, "{reply}");
    assert!(wait_active(&web.kernel, "http-ddt").await);
    assert_eq!(active().await, ["http-ddt"]);
    let (status, reply) = web.status(press("http-crm", true)).await;
    assert_eq!(status, 200, "{reply}");
    assert!(wait_active(&web.kernel, "http-crm").await);
    assert_eq!(active().await, ["http-crm"]);

    // Pressing it again disconnects it.
    let (status, _) = web.status(press("http-crm", false)).await;
    assert_eq!(status, 200);
    assert!(active().await.is_empty());

    // Only API groups can be pressed.
    let (status, _) = web.status(press("session-jsonl", true)).await;
    assert_eq!(status, 400);

    // A group added in the Plugins panel waits for its choice instead of
    // starting, and starting one by hand replaces the connected group.
    let (status, reply) = web
        .status(web.request(Method::POST, "/api/plugins").json(&json!({
            "kind": "tools-http",
            "id": "http-erp",
            "config": {
                "base_url": "http://127.0.0.1:9",
                "tools": [{ "name": "erp.order", "description": "Looks up one order.", "path": "/orders" }],
            },
        })))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["state"], "stopped", "{reply}");
    assert!(active().await.is_empty());
    web.status(press("http-ddt", true)).await;
    assert!(wait_active(&web.kernel, "http-ddt").await);
    let (status, _) = web
        .status(web.request(Method::POST, "/api/plugins/http-erp/start"))
        .await;
    assert_eq!(status, 200);
    assert_eq!(active().await, ["http-erp"]);
}

#[tokio::test]
async fn a_host_notice_reaches_the_browser() {
    let web = start("web-notice", |_| {}).await;
    let mut socket = web.socket().await;
    web.kernel.handle().emit(&HostNotice {
        plugin: PluginId::new("format-on-write"),
        message: "the default formatter `rustfmt` failed".into(),
    });
    let notice = next_json(&mut socket).await;
    assert_eq!(notice["type"], "host_notice", "{notice}");
    assert_eq!(notice["plugin"], "format-on-write");
    assert!(
        notice["message"].as_str().unwrap().contains("`rustfmt`"),
        "{notice}"
    );
}

#[tokio::test]
async fn the_layout_is_standard_until_a_ui_layout_plugin_replaces_it() {
    let web = start("layout", |_| {}).await;
    let standard = web.json(web.get("/api/layout")).await;
    assert_eq!(
        standard,
        json!({
            // The tests turn `telemetry` and `plugin-builder` on; their views
            // join the right column.
            "layout": {"left": ["sessions"], "right": ["files", "plugins", "telemetry-log/usage", "plugin-builder/plugins"]},
            "source": "standard",
            "problems": [],
            "panels": [
                {"id": "sessions", "title": "Sessions", "kind": "built-in", "column": "left"},
                {"id": "files", "title": "Workspace", "kind": "built-in", "column": "right"},
                {"id": "plugins", "title": "Plugins", "kind": "built-in", "column": "right"},
                {"id": "telemetry-log/usage", "title": "Usage", "kind": "view",
                 "plugin": "telemetry-log", "column": "right"},
                {"id": "plugin-builder/plugins", "title": "My plugins", "kind": "view",
                 "plugin": "plugin-builder", "column": "right"},
            ],
        })
    );

    let id = PluginId::new("my-layout");
    common::mount_layout(
        &web.kernel,
        &id,
        json!({
            "left": ["files", "sessions", "chart"],
            "right": ["plugins", "files"],
            "right_open": true,
        }),
    )
    .await;
    let replaced = web.json(web.get("/api/layout")).await;
    assert_eq!(replaced["source"], "ui-layout", "{replaced}");
    assert_eq!(
        replaced["layout"],
        json!({
            "left": ["files", "sessions"],
            "right": ["plugins", "telemetry-log/usage", "plugin-builder/plugins"],
            "right_open": true,
        })
    );
    assert_eq!(
        replaced["problems"],
        json!(["unknown panel `chart`", "panel `files` is placed twice"])
    );

    web.kernel.unmount(&id).await.unwrap();
    assert_eq!(web.json(web.get("/api/layout")).await, standard);
}

#[tokio::test]
async fn a_layout_written_in_the_distribution_is_served_and_a_misspelt_panel_stops_the_start() {
    let web = start("layout-config", |distribution| {
        distribution.plugin.push(toml_spec(
            r#"
[[plugin]]
use = "ui-layout-config"
config = { left = ["sessions", "plugins"], right = ["files"], right_open = true }
"#,
        ));
    })
    .await;
    let served = web.json(web.get("/api/layout")).await;
    assert_eq!(
        served["layout"],
        json!({
            "left": ["sessions", "plugins"],
            "right": ["files", "telemetry-log/usage", "plugin-builder/plugins"],
            "right_open": true,
        })
    );
    assert_eq!(served["source"], "ui-layout");
    assert_eq!(served["problems"], json!([]));

    let dir = TempDir::new("layout-config-misspelt");
    let mut distribution = headless(&dir);
    distribution.plugin.push(toml_spec(
        r#"
[[plugin]]
use = "ui-layout-config"
config = { left = ["sesions"] }
"#,
    ));
    let Err(error) = boot(&Kernel::new(), &distribution).await else {
        panic!("a misspelt panel stops the start");
    };
    let error = error.to_string();
    assert!(error.contains("unknown panel `sesions`"), "{error}");
}

#[tokio::test]
async fn a_plugin_view_is_listed_placed_rendered_and_acted_on() {
    // The tests turn `telemetry` and `plugin-builder` on, and with them
    // their views.
    let web = start("ui-views", |_| {}).await;
    assert_eq!(
        web.json(web.get("/api/ui")).await,
        json!({ "views": [{
            "id": "telemetry-log/usage", "instance": "telemetry-log", "view": "usage", "title": "Usage",
        }, {
            "id": "plugin-builder/plugins", "instance": "plugin-builder", "view": "plugins",
            "title": "My plugins",
        }] })
    );
    // A view no layout names joins the right column.
    assert_eq!(
        web.json(web.get("/api/layout")).await["layout"],
        json!({ "left": ["sessions"], "right": ["files", "plugins", "telemetry-log/usage", "plugin-builder/plugins"] })
    );

    let handle = web.kernel.handle();
    let session = common::new_session(&handle).await;
    common::turn(&handle, &session, "hello").await;
    let turns = |view: &Value| {
        view["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["type"] == "key_value")
            .unwrap()["items"][0]["value"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let path = format!("/api/ui/telemetry-log/usage?session={session}");
    let mut shown = String::new();
    for _ in 0..200 {
        shown = turns(&web.json(web.get(&path)).await);
        if shown.starts_with('1') {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(shown, "1 (1 completed, 0 failed, 0 cancelled)");

    let reset = web
        .json(
            web.post("/api/ui/telemetry-log/usage/actions/reset")
                .json(&json!({})),
        )
        .await;
    assert_eq!(reset["rerender"], true, "{reset}");
    assert!(turns(&web.json(web.get(&path)).await).starts_with('0'));

    let missing = web.get("/api/ui/telemetry-log/nope").send().await.unwrap();
    assert_eq!(missing.status(), 404);
    let gone = web
        .json(web.get("/api/ui/removed/usage?optional=true"))
        .await;
    assert!(gone.is_null());
    let action = web
        .post("/api/ui/telemetry-log/usage/actions/nope")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(action.status(), 400);
    let bad_session = web
        .get("/api/ui/telemetry-log/usage?session=x")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_session.status(), 400);

    // A layout places the view; a view of a plugin that is not mounted is
    // left out without a problem.
    let id = PluginId::new("my-layout");
    common::mount_layout(
        &web.kernel,
        &id,
        json!({ "left": ["telemetry-log/usage", "sessions", "gone/view"], "right": ["files"] }),
    )
    .await;
    let placed = web.json(web.get("/api/layout")).await;
    assert_eq!(
        placed["layout"],
        json!({ "left": ["telemetry-log/usage", "sessions"], "right": ["files", "plugin-builder/plugins"] })
    );
    assert_eq!(placed["problems"], json!([]));
    // Every panel a layout can place, and where it is now.
    assert_eq!(
        placed["panels"],
        json!([
            {"id": "sessions", "title": "Sessions", "kind": "built-in", "column": "left"},
            {"id": "files", "title": "Workspace", "kind": "built-in", "column": "right"},
            {"id": "plugins", "title": "Plugins", "kind": "built-in", "column": null},
            {"id": "telemetry-log/usage", "title": "Usage", "kind": "view",
             "plugin": "telemetry-log", "column": "left"},
            {"id": "plugin-builder/plugins", "title": "My plugins", "kind": "view",
             "plugin": "plugin-builder", "column": "right"},
        ])
    );
}

#[tokio::test]
async fn a_changed_view_is_announced_to_every_window() {
    use rah_api::ui::UiChanged;
    let web = start("ui-changed", |_| {}).await;
    let mut socket = web.socket().await;
    let handle = web.kernel.handle();
    // Not a view id: not forwarded.
    handle.emit(&UiChanged {
        instance: "telemetry-log".into(),
        view: "Not/A View".into(),
    });
    handle.emit(&UiChanged {
        instance: "telemetry-log".into(),
        view: "usage".into(),
    });
    let message = loop {
        let message = next_json(&mut socket).await;
        if message["type"] == "ui" {
            break message;
        }
    };
    assert_eq!(
        message,
        json!({ "type": "ui", "instance": "telemetry-log", "view": "usage" })
    );
}

/// The next `{type: "layout"}` message, skipping others.
async fn next_layout(socket: &mut Socket) -> Value {
    loop {
        let message = next_json(socket).await;
        if message["type"] == "layout" {
            return message;
        }
    }
}

#[tokio::test]
async fn a_plugin_change_that_alters_the_layout_reaches_every_window() {
    let web = start("layout-push", |_| {}).await;
    let mut socket = web.socket().await;
    let id = PluginId::new("my-layout");
    common::mount_layout(
        &web.kernel,
        &id,
        json!({ "left": ["plugins"], "right": ["sessions", "files"] }),
    )
    .await;
    assert_eq!(next_layout(&mut socket).await, json!({ "type": "layout" }));
    assert_eq!(
        web.json(web.get("/api/layout")).await["layout"]["left"],
        json!(["plugins"])
    );

    web.kernel.unmount(&id).await.unwrap();
    assert_eq!(next_layout(&mut socket).await, json!({ "type": "layout" }));
    assert_eq!(web.json(web.get("/api/layout")).await["source"], "standard");
}

#[tokio::test]
async fn history_search_finds_later_messages_and_record_positions() {
    let web = start("web-history-search", |_| {}).await;
    let session = web.json(web.post("/api/sessions")).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut socket = web.socket().await;
    run_turn(&mut socket, &session, "initial greeting", None).await;
    run_turn(&mut socket, &session, "later SQLite decision", None).await;
    let hits = web.json(web.get("/api/sessions/search?q=SQLITE")).await;
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["id"], session);
    assert!(hits[0]["snippet"].as_str().unwrap().contains("SQLite"));
    assert!(hits[0]["seq"].as_u64().unwrap() > 1);
    assert_eq!(
        web.json(web.get("/api/sessions/search?q=absent-query"))
            .await,
        json!([])
    );
    assert_eq!(
        web.json(web.get("/api/sessions/search?q=%20")).await,
        json!([])
    );
    web.kernel.shutdown().await.unwrap();
}

/// Repeatable local measurement; not a timing assertion in the normal suite.
#[tokio::test]
#[ignore = "synthetic history performance measurement"]
async fn history_search_large_history_latency() {
    let web = start("web-history-search-latency", |_| {}).await;
    let corpus_start = std::time::Instant::now();
    let mut bytes = 0;
    for index in 0..500 {
        let id = rah_protocol::SessionId::new();
        let mut lines = vec![
            json!({"type":"header", "version":1, "session":id, "parent":null, "created":index + 1})
                .to_string(),
        ];
        for seq in 1..=80 {
            let text = if index == 0 && seq == 80 {
                "oldest-history-needle".to_owned()
            } else {
                format!("ordinary history message {}", "context ".repeat(64))
            };
            lines.push(
                json!({"type":"record", "seq":seq, "entry":{
                    "kind":"assistant_message", "turn":rah_protocol::RequestId::new(), "text":text
                }})
                .to_string(),
            );
        }
        let data = lines.join("\n") + "\n";
        bytes += data.len();
        let path = web.dir.sessions().join(format!("{id}.jsonl"));
        std::fs::write(&path, data).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + index),
            )
            .unwrap();
    }
    eprintln!(
        "corpus: 500 sessions, 40000 messages, {bytes} bytes; setup {:?}",
        corpus_start.elapsed()
    );
    for query in [
        "missing-history-needle",
        "oldest-history-needle",
        "missing-history-needle",
    ] {
        let start = std::time::Instant::now();
        let hits = web
            .json(web.get(&format!("/api/sessions/search?q={query}")))
            .await;
        eprintln!(
            "query={query}: {:?}, {} hits",
            start.elapsed(),
            hits.as_array().unwrap().len()
        );
        assert_eq!(
            hits.as_array().unwrap().len(),
            usize::from(query == "oldest-history-needle")
        );
    }
    web.kernel.shutdown().await.unwrap();
}
