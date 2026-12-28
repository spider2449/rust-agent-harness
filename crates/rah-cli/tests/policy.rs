//! P4 acceptance for `policy-authority`: guarded presets, fail-closed
//! assignments and a boot that refuses to continue without its policy.

mod common;

use common::{TempDir, headless, kernel, new_session, reply, turn};
use rah_api::{
    CancellationToken, Kernel, PluginId,
    hooks::ModelBeforeRequest,
    tools::{Invocation, ToolInvoker},
};
use rah_cli::{BootError, Distribution, PRESETS, Permissions, boot};
use rah_protocol::{
    ContextItem, ModelRequest, ToolCall, ToolCallId, ToolContent, ToolInput, ToolName,
};
use serde_json::json;

#[test]
fn every_preset_except_minimal_mounts_the_policy() {
    for preset in PRESETS {
        let distribution = Distribution::preset(preset.name).unwrap();
        let kinds: Vec<&str> = distribution
            .plugin
            .iter()
            .map(|spec| spec.kind.as_str())
            .collect();
        assert_eq!(
            kinds.first() == Some(&"policy-authority"),
            preset.name != "minimal",
            "{}: {kinds:?}",
            preset.name
        );
        assert_eq!(preset.guarded, preset.name != "minimal");
    }
}

#[test]
fn only_the_guarded_presets_mount_the_shell_and_they_ask_before_it() {
    for preset in PRESETS {
        let distribution = Distribution::preset(preset.name).unwrap();
        let shell = distribution
            .plugin
            .iter()
            .position(|spec| spec.kind == "tools-shell");
        assert_eq!(shell.is_some(), preset.guarded, "{}", preset.name);
        let Some(shell) = shell else { continue };
        let sandbox = distribution
            .plugin
            .iter()
            .position(|spec| spec.kind == "sandbox-process");
        assert!(
            sandbox.is_some_and(|sandbox| sandbox < shell),
            "{}",
            preset.name
        );
        let policy = &distribution.plugin[0].config;
        assert_eq!(
            policy["tools"]["shell.exec"],
            json!("execute"),
            "{}",
            preset.name
        );
        assert!(
            policy["ask"]
                .as_array()
                .unwrap()
                .contains(&json!("execute")),
            "{}",
            preset.name
        );
    }
}

#[tokio::test]
async fn the_dev_preset_is_guarded_and_allows_assigned_built_in_tools() {
    let dir = TempDir::new("policy-guarded");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    assert!(ToolInvoker::new(handle.clone()).is_guarded());
    let session = new_session(&handle).await;
    let events = turn(&handle, &session, "hello").await;
    assert_eq!(reply(&events), "[model-mock] echo returned: hello");
}

#[tokio::test]
async fn the_presets_allow_the_built_in_file_tools_without_asking() {
    let dir = TempDir::new("policy-fs-tools");
    std::fs::create_dir_all(dir.workspace().join("src")).unwrap();
    std::fs::write(dir.workspace().join("src/lib.rs"), "fn found() {}\n").unwrap();
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let invoker = ToolInvoker::new(handle);
    for (tool, input, expected) in [
        ("fs.list", json!({}), "src/"),
        ("fs.glob", json!({ "pattern": "*.rs" }), "src/lib.rs"),
        (
            "fs.grep",
            json!({ "pattern": "found" }),
            "src/lib.rs:1: fn found() {}",
        ),
    ] {
        let call = ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(tool),
            input: ToolInput(input),
        };
        let invocation = Invocation {
            session: session.clone(),
            call,
            cancel: CancellationToken::new(),
        };
        let outcome = invoker.invoke(invocation, || {}).await;
        assert!(outcome.authorized, "{tool}: {outcome:?}");
        assert_eq!(
            outcome.output.content,
            vec![ToolContent::Text(expected.into())],
            "{tool}"
        );
    }
}

#[tokio::test]
async fn read_only_policy_filters_schemas_and_index_without_bypassing_invocation() {
    let dir = TempDir::new("policy-model-offer");
    let mut distribution = headless(&dir);
    distribution.set_permissions(Permissions::ReadOnly).unwrap();
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let invoker = ToolInvoker::new(handle.clone());
    let offer = |text: &str| ModelRequest {
        items: vec![ContextItem::User { text: text.into() }],
        tools: invoker.definitions(),
        ..Default::default()
    };
    let regular = handle
        .waterfall::<ModelBeforeRequest>(offer("Check the files."))
        .await
        .unwrap();
    let names: Vec<_> = regular.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"fs.read") && names.contains(&"repo.diff"));
    assert!(!names.contains(&"shell.exec") && !names.contains(&"repo.create-file"));
    let focused = handle
        .waterfall::<ModelBeforeRequest>(offer("Use fs.read for a.txt."))
        .await
        .unwrap();
    let selector = focused
        .tools
        .iter()
        .find(|t| t.name.as_str() == "tools.select")
        .unwrap();
    assert_eq!(
        selector.input_schema["properties"]["names"]["items"]["enum"],
        json!(names)
    );
    assert!(focused.tools.iter().any(|t| t.name.as_str() == "fs.read"));
    assert!(!focused.tools.iter().any(|t| t.name.as_str() == "repo.diff"));
    assert!(
        invoker
            .definitions()
            .iter()
            .any(|t| t.name.as_str() == "repo.create-file")
    );
    let outcome = invoker
        .invoke(
            Invocation {
                session: new_session(&handle).await,
                call: ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new("repo.create-file"),
                    input: ToolInput(json!({"path":"a.txt","content":"blocked"})),
                },
                cancel: CancellationToken::new(),
            },
            || panic!("a denied call must not start"),
        )
        .await;
    assert!(!outcome.authorized && outcome.output.is_error);
    assert!(!dir.workspace().join("a.txt").exists());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn unassigned_tools_are_denied_and_never_run() {
    let dir = TempDir::new("policy-unassigned");
    let mut distribution = headless(&dir);
    // Keep only the `fs.read` assignment: `echo` is no longer assigned.
    distribution.set_config("policy-authority", "tools", json!({ "fs.read": "read" }));
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let events = turn(&handle, &session, "hello").await;
    assert_eq!(
        reply(&events),
        "[model-mock] echo returned: denied: tool `echo` has no permission assignment"
    );
}

#[tokio::test]
async fn an_inactive_policy_aborts_the_boot_before_later_plugins_mount() {
    let dir = TempDir::new("policy-inactive");
    let mut distribution = headless(&dir);
    distribution.set_config("policy-authority", "allow", json!(["read"]));
    distribution.set_config("policy-authority", "ask", json!(["read"]));
    let kernel = Kernel::new();
    let error = boot(&kernel, &distribution).await.unwrap_err();
    assert!(
        matches!(&error, BootError::InvalidConfig(problems)
            if problems.len() == 1 && problems[0].id == PluginId::new("policy-authority")),
        "{error}"
    );
    assert!(
        error.to_string().contains("refusing to run unguarded"),
        "{error}"
    );
    // The policy configuration was refused before the boot mounted anything
    // (ADR 0059).
    assert!(kernel.plugins().is_empty());
}

/// Invokes `echo` outside a turn and returns whether it was authorized and
/// what it answered.
async fn echo(kernel: &Kernel) -> (bool, Vec<ToolContent>) {
    let handle = kernel.handle();
    let invocation = Invocation {
        session: new_session(&handle).await,
        call: ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new("echo"),
            input: ToolInput(json!({ "text": "hi" })),
        },
        cancel: CancellationToken::new(),
    };
    let outcome = ToolInvoker::new(handle).invoke(invocation, || {}).await;
    (outcome.authorized, outcome.output.content)
}

#[tokio::test]
async fn a_policy_that_is_gone_denies_every_call_until_the_user_removes_it() {
    let dir = TempDir::new("policy-gone");
    let kernel = kernel(&headless(&dir)).await;
    let policy = PluginId::new("policy-authority");
    assert!(ToolInvoker::new(kernel.handle()).guard_required());
    assert!(echo(&kernel).await.0);

    // The policy goes away without the user removing it, as when it fails
    // or is between two starts: nothing is allowed.
    kernel.unmount(&policy).await.unwrap();
    let (authorized, output) = echo(&kernel).await;
    assert!(!authorized);
    assert_eq!(
        output,
        vec![ToolContent::Text(
            "denied: no tool policy is active; the call was not decided".into()
        )]
    );

    // Mounting it again through the admin service guards calls again, and
    // removing it there is the user's decision to run unguarded.
    let admin = kernel.handle().get(rah_api::admin::ADMIN).unwrap();
    let request = rah_api::admin::MountRequest {
        kind: "policy-authority".into(),
        config: json!({ "tools": { "echo": "none" } }),
        ..Default::default()
    };
    admin.mount(request).await.unwrap();
    assert!(echo(&kernel).await.0);
    admin.unmount(&policy).await.unwrap();
    let invoker = ToolInvoker::new(kernel.handle());
    assert!(!invoker.guard_required() && !invoker.is_guarded());
    assert!(echo(&kernel).await.0);
}

#[tokio::test]
async fn a_distribution_without_a_policy_requires_no_guard() {
    let dir = TempDir::new("policy-none");
    let mut distribution = headless(&dir);
    distribution
        .plugin
        .retain(|spec| spec.kind != "policy-authority" && spec.kind != "tools-shell");
    let kernel = kernel(&distribution).await;
    assert!(!ToolInvoker::new(kernel.handle()).guard_required());
    assert!(echo(&kernel).await.0);
}
