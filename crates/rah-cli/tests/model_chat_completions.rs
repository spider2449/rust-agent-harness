//! `model-chat-completions` drives the real `rah` binary, loop, policy, tools
//! and session log against a loopback Chat Completions fixture.

#[path = "common/chat.rs"]
mod chat;
mod common;

use chat::{fixture, sse};
use common::TempDir;
use serde_json::json;
use std::process::{Command, Stdio};

const KEY_ENV: &str = "RAH_TEST_CHAT_COMPLETIONS_KEY";

#[tokio::test]
async fn chat_completions_plugin_drives_the_binary_loop_tools_and_session() {
    let echo = sse(
        &[
            json!({"role": "assistant", "content": "Calling echo."}),
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "echo", "arguments": "{\"text\":"}}]}),
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"hello\"}"}}]}),
            json!({"tool_calls": [{"index": 1, "id": "call_2", "type": "function", "function": {"name": "echo", "arguments": "{\"text\":\"world\"}"}}]}),
        ],
        "tool_calls",
    );
    let done = sse(&[json!({"content": "echo said hello"})], "stop");
    let (origin, requests) = fixture(vec![echo, done]).await;

    let dir = TempDir::new("chat-completions-e2e");
    let sessions = dir.sessions().display().to_string().replace('\\', "/");
    let workspace = dir.workspace().display().to_string().replace('\\', "/");
    let config = dir.0.join("rah.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[[plugin]]
use = "policy-authority"
config = {{ allow = ["none"], tools = {{ echo = "none" }} }}

[[plugin]]
use = "session-jsonl"
config = {{ dir = "{sessions}" }}

[[plugin]]
use = "tools-builtin"
config = {{ root = "{workspace}" }}

[[plugin]]
use = "model-chat-completions"
config = {{ base_url = "{origin}/v1", api_key_env = "{KEY_ENV}" }}

[[plugin]]
use = "loop-react"

[[plugin]]
use = "frontend-cli"
config = {{ prompt = "say hello" }}
"#
        ),
    )
    .unwrap();
    let home = dir.0.join("home");
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_rah"))
            .arg("--config")
            .arg(&config)
            .args(["--model", "openai-compatible/fixture-model"])
            .env(KEY_ENV, "fixture-key")
            .env("RAH_HOME", home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("[tool] echo"), "{stdout}");
    assert!(stdout.contains("echo said hello"), "{stdout}");

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].0.starts_with("post /v1/chat/completions "));
    assert!(requests[0].0.contains("authorization: bearer fixture-key"));
    let first = &requests[0].1;
    // `--model` sets the model of a model-chat-completions plugin and keeps
    // its other configuration.
    assert_eq!(first["model"], "fixture-model");
    let tools: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(tools.contains(&"echo"), "{tools:?}");

    // The second request replays the tool round: the call joins the
    // assistant message, and the result is a `tool` message.
    let messages = requests[1].1["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "tool", "tool"], "{messages:?}");
    assert_eq!(messages[1]["content"], "Calling echo.");
    assert_eq!(messages[1]["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        messages[1]["tool_calls"][0]["function"],
        json!({"name": "echo", "arguments": "{\"text\":\"hello\"}"})
    );
    assert_eq!(messages[2]["tool_call_id"], "call_1");
    assert_eq!(messages[2]["content"], "hello");
    assert_eq!(messages[1]["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(messages[1]["tool_calls"][1]["id"], "call_2");
    assert_eq!(messages[3]["tool_call_id"], "call_2");
    assert_eq!(messages[3]["content"], "world");
    assert!(!requests[1].1.to_string().contains("continues_batch"));
}

#[test]
fn deepseek_without_a_key_runs_but_reports_the_inactive_model() {
    let dir = TempDir::new("deepseek-no-key");
    let output = Command::new(env!("CARGO_BIN_EXE_rah"))
        .args(["--model", "deepseek", "run", "hi"])
        .arg("--root")
        .arg(dir.workspace())
        .env_remove("DEEPSEEK_API_KEY")
        .env("RAH_HOME", dir.0.join("home"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("plugin `model-chat-completions` is not active"),
        "{stderr}"
    );
    assert!(stderr.contains("DEEPSEEK_API_KEY is not set"), "{stderr}");
    assert!(stdout.contains("no model provider is mounted"), "{stdout}");
}
