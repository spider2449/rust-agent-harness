//! `context-compact` in a distribution: it runs before `context-default`,
//! summarizes old turns through the mounted model, keeps the summary in the
//! preset's `storage-fs` and leaves the session log unchanged.

mod common;

use common::{TempDir, headless, kernel, new_session, turn};
use rah_api::{
    hooks::ModelBeforeRequest,
    sandbox::SANDBOX,
    session::{SESSION, rebuild_context},
    storage::STORAGE,
    tools::ToolInvoker,
};
use rah_cli::PluginSpec;
use rah_protocol::{ContextItem, ModelRequest};
use serde_json::json;

#[tokio::test]
async fn named_tool_restriction_is_checked_before_summarizing_old_turns() {
    let dir = TempDir::new("compact-no-tools");
    let mut distribution = headless(&dir);
    assert!(distribution.set_config("context-default", "continuation_hint", json!(true)));
    distribution.plugin.push(PluginSpec {
        kind: "context-compact".into(),
        id: None,
        config: json!({"trigger_chars": 600, "keep_chars": 30}),
        bind: Default::default(),
    });
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let user = |text: &str| ContextItem::User { text: text.into() };
    let answer = |text: &str| ContextItem::Assistant { text: text.into() };
    let mut items = vec![user("製作報表時，請不要使用任何工具。"), answer("OK")];
    for i in 0..100 {
        items.extend([user(&format!("Update {i}")), answer("Recorded.")]);
    }
    items.extend([user("開始製作報表"), answer("First"), user("請繼續。")]);
    let tools = ToolInvoker::new(handle.clone()).definitions();
    assert!(!tools.is_empty());
    for restricted in [true, false] {
        let shaped = handle
            .waterfall::<ModelBeforeRequest>(ModelRequest {
                items: items.clone(),
                tools: tools.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(shaped.items.iter().any(|item| matches!(item, ContextItem::System { text } if text.starts_with("Summary of the "))));
        assert!(!shaped.items.contains(&items[0]));
        assert_eq!(shaped.tools.is_empty(), restricted);
        items.extend([answer("Second"), user("Check an unrelated file.")]);
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn long_sessions_are_summarized_before_the_window_applies() {
    let dir = TempDir::new("compact");
    let mut distribution = headless(&dir);
    distribution.plugin.push(PluginSpec {
        kind: "context-compact".into(),
        id: None,
        config: json!({
            "trigger_chars": 600,
            "keep_chars": 30,
        }),
        bind: Default::default(),
    });
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let root = handle.get(SANDBOX).unwrap().root().unwrap();
    let memory = dir.0.join("memory");
    std::fs::create_dir_all(&memory).unwrap();
    std::fs::write(
        memory.join(rah_plugin_context_default::workspace_file_name(&root)),
        "- rustfmt uses stable Rust\n- frontend snapshots live under fixtures\n",
    )
    .unwrap();
    let session = new_session(&handle).await;
    for index in 0..4 {
        turn(
            &handle,
            &session,
            &format!("turn {index} {}", "x".repeat(150)),
        )
        .await;
    }
    let records = handle.get(SESSION).unwrap().read(&session).await.unwrap();
    let mut items = rebuild_context(&records);
    let logged = items.len();
    items.push(ContextItem::User {
        text: "check rustfmt".into(),
    });
    let shaped = handle
        .waterfall::<ModelBeforeRequest>(ModelRequest {
            items,
            ..ModelRequest::default()
        })
        .await
        .unwrap()
        .items;

    let summaries: Vec<&str> = shaped
        .iter()
        .filter_map(|item| match item {
            ContextItem::System { text } if text.starts_with("Summary of the ") => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(summaries.len(), 1, "{shaped:#?}");
    // The summary came from the mounted model (model-mock).
    assert!(summaries[0].contains("[model-mock]"), "{}", summaries[0]);
    // Only the current user item survives compaction. Memory selection still
    // uses the original history to recognize this as a later turn.
    assert_eq!(
        shaped
            .iter()
            .filter(|item| matches!(item, ContextItem::User { .. }))
            .count(),
        1
    );
    let memory = shaped
        .iter()
        .find_map(|item| match item {
            ContextItem::System { text } if text.starts_with("Saved memory ") => Some(text),
            _ => None,
        })
        .unwrap();
    assert!(memory.contains("rustfmt"));
    assert!(!memory.contains("frontend snapshots"));
    // context-default saw the compacted history: nothing left to omit.
    assert!(
        !shaped.iter().any(|item| matches!(
            item,
            ContextItem::System { text } if text.contains("earlier conversation items are omitted")
        )),
        "{shaped:#?}"
    );
    assert!(shaped.len() < logged + 1, "{shaped:#?}");
    assert_eq!(
        shaped.last(),
        Some(&ContextItem::User {
            text: "check rustfmt".into()
        })
    );
    // The log itself is unchanged.
    let after = handle.get(SESSION).unwrap().read(&session).await.unwrap();
    assert_eq!(after.len(), records.len());
    // The summary was kept by the preset's `storage-fs`, in the namespace
    // of the plugin's id.
    let stored = handle
        .get(STORAGE)
        .unwrap()
        .list("context-compact", "")
        .await
        .unwrap();
    assert!(!stored.is_empty());
    assert!(dir.storage().join("context-compact").is_dir());
}

#[tokio::test]
async fn old_tool_output_is_shortened_before_compaction_measures_history() {
    let dir = TempDir::new("compact-tool-output");
    let mut distribution = headless(&dir);
    distribution.plugin.push(PluginSpec {
        kind: "context-compact".into(),
        id: None,
        config: json!({"trigger_chars": 5_000, "keep_chars": 100}),
        bind: Default::default(),
    });
    let result = |id: &str| ContextItem::ToolResult {
        call_id: id.into(),
        output: rah_protocol::ToolOutput {
            content: vec![rah_protocol::ToolContent::Text("x".repeat(50_000))],
            is_error: false,
        },
    };
    let call = |id: &str| ContextItem::ToolCall {
        call_id: id.into(),
        name: rah_protocol::ToolName::new("repo.read-file"),
        arguments: json!({"path": "a.txt"}),
    };
    let user = |text: &str| ContextItem::User { text: text.into() };
    let old = vec![
        user("read it"),
        call("1"),
        result("1"),
        user("next"),
        user("last"),
    ];
    let is_summary = |item: &ContextItem| matches!(item, ContextItem::System { text } if text.starts_with("Summary of the "));

    let kernel = kernel(&distribution).await;
    let shape = |items: Vec<ContextItem>| {
        let handle = kernel.handle();
        async move {
            handle
                .waterfall::<ModelBeforeRequest>(ModelRequest {
                    items,
                    ..Default::default()
                })
                .await
                .unwrap()
                .items
        }
    };
    let shaped = shape(old.clone()).await;
    assert!(!shaped.iter().any(is_summary), "{shaped:#?}");
    let history = &shaped[shaped.len() - old.len()..];
    assert_eq!(
        (&history[..2], &history[3..]),
        (&old[..2], &old[3..]),
        "messages and calls are unchanged"
    );
    let size = serde_json::to_string(&history[2]).unwrap().len();
    assert!((1_000..1_500).contains(&size), "{size}");
    kernel.shutdown().await.unwrap();
}
