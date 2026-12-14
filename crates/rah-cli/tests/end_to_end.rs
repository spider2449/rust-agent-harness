//! P2 acceptance: tool round trip, session resume and fork, and hot-swapping
//! the model plugin while the loop keeps running.

mod common;

use std::sync::{Arc, Mutex};

use common::{TempDir, entries, headless, kernel, kinds, new_session, reply, turn, turn_with};
use rah_api::{
    CancellationToken, MountOptions, Plugin, PluginError, PluginId, PluginManifest, PluginStatus,
    Scope, admin::ADMIN, async_trait, hooks::ToolApproval, kernel::PluginStatusChanged,
    session::SESSION,
};
use rah_cli::catalog;
use rah_plugin_frontend_cli::{ApprovalPrompt, ReplOptions, RunningTurn, run_repl};
use rah_protocol::{AgentEvent, SessionEntry, ToolEffect};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn tool_round_trip_is_streamed_and_recorded() {
    let dir = TempDir::new("round-trip");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;

    let events = turn(&handle, &session, "hello").await;
    assert_eq!(
        kinds(&events),
        [
            "started",
            "model",
            "tool-requested",
            "tool-started",
            "tool-finished",
            "model",
            "completed"
        ]
    );
    assert_eq!(reply(&events), "[model-mock] echo returned: hello");
    assert_eq!(
        entries(&handle, &session).await,
        [
            "turn-started",
            "tool-call",
            "tool-result",
            "assistant",
            "turn-completed"
        ]
    );
    let records = handle.get(SESSION).unwrap().read(&session).await.unwrap();
    assert!(matches!(
        records[2].entry,
        SessionEntry::ToolResult {
            effect: ToolEffect::None,
            ..
        }
    ));
}

#[tokio::test]
async fn fs_read_is_bounded_to_the_workspace() {
    let dir = TempDir::new("fs-read");
    std::fs::write(dir.workspace().join("notes.txt"), "plugin kernel").unwrap();
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let events = turn(&handle, &session, "read notes.txt").await;
    assert_eq!(
        reply(&events),
        "[model-mock] fs.read returned: plugin kernel"
    );
    let events = turn(&handle, &session, "read ../outside.txt").await;
    assert!(
        reply(&events).contains("must not contain `..`"),
        "{}",
        reply(&events)
    );
}

#[tokio::test]
async fn sessions_resume_after_restart_and_forks_diverge() {
    let dir = TempDir::new("resume-fork");
    let session = {
        let kernel = kernel(&headless(&dir)).await;
        let handle = kernel.handle();
        let session = new_session(&handle).await;
        turn(&handle, &session, "hello").await;
        kernel.shutdown().await.unwrap();
        session
    };

    // A new kernel over the same directory sees the full history.
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let events = turn(&handle, &session, "/notool again").await;
    assert_eq!(
        reply(&events),
        "[model-mock] you said: again (6 earlier items)"
    );

    // Fork after the first turn (records 1-5) and diverge.
    let sessions = handle.get(SESSION).unwrap();
    let fork = sessions.fork(&session, 5).await.unwrap();
    let events = turn(&handle, &fork.id, "/notool forked").await;
    assert_eq!(
        reply(&events),
        "[model-mock] you said: forked (6 earlier items)"
    );
    assert_eq!(sessions.read(&session).await.unwrap().len(), 8);
    let forked = sessions.read(&fork.id).await.unwrap();
    assert_eq!(forked.len(), 8);
    assert_eq!(forked[..5], sessions.read(&session).await.unwrap()[..5]);
    assert!(matches!(
        &forked[5].entry,
        SessionEntry::TurnStarted { input, .. } if input == "/notool forked"
    ));
}

#[tokio::test]
async fn model_plugins_hot_swap_while_the_loop_keeps_running() {
    let dir = TempDir::new("hot-swap");
    let mut distribution = headless(&dir);
    distribution.plugin.retain(|spec| spec.kind != "model-mock");
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let mock = catalog()["model-mock"];
    let mount_model = |id: &'static str, label: &'static str| {
        kernel.mount(
            mock(PluginId::new(id)),
            MountOptions::with_config(json!({ "label": label })),
        )
    };

    let loop_changes = Arc::new(Mutex::new(Vec::new()));
    let _watch = {
        let loop_changes = loop_changes.clone();
        handle.subscribe(move |change: &PluginStatusChanged| {
            if change.plugin.as_str() == "loop-react" {
                loop_changes.lock().unwrap().push(change.status.clone());
            }
        })
    };

    let session = new_session(&handle).await;
    let events = turn(&handle, &session, "/notool one").await;
    assert!(
        matches!(events.last(), Some(AgentEvent::Failed { message, .. }) if message.contains("no model")),
        "{events:?}"
    );

    mount_model("model-a", "A").await.unwrap();
    let events = turn(&handle, &session, "/notool two").await;
    assert_eq!(reply(&events), "[A] you said: two (3 earlier items)");

    kernel.unmount(&PluginId::new("model-a")).await.unwrap();
    mount_model("model-b", "B").await.unwrap();
    let events = turn(&handle, &session, "/notool three").await;
    assert_eq!(reply(&events), "[B] you said: three (5 earlier items)");

    assert_eq!(
        kernel.status(&PluginId::new("loop-react")),
        Some(PluginStatus::Active)
    );
    assert!(
        loop_changes.lock().unwrap().is_empty(),
        "the loop restarted"
    );
    assert_eq!(
        entries(&handle, &session).await,
        [
            "turn-started",
            "turn-failed",
            "turn-started",
            "assistant",
            "turn-completed",
            "turn-started",
            "assistant",
            "turn-completed"
        ]
    );
}

#[tokio::test]
async fn cancelled_turns_are_recorded_and_terminate() {
    let dir = TempDir::new("cancel");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let events = turn_with(&handle, &session, "hello", cancel).await;
    assert_eq!(kinds(&events), ["started", "cancelled"]);
    assert_eq!(
        entries(&handle, &session).await,
        ["turn-started", "turn-failed"]
    );
}

#[tokio::test]
async fn the_loop_plugin_can_be_replaced_without_losing_sessions() {
    let dir = TempDir::new("loop-gone");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    kernel.unmount(&PluginId::new("loop-react")).await.unwrap();
    assert!(handle.get(rah_api::agent_loop::LOOP).is_none());
    // Sessions survive; a remounted loop continues the same session.
    kernel
        .mount(
            catalog()["loop-react"](PluginId::new("loop-react")),
            MountOptions::default(),
        )
        .await
        .unwrap();
    let events = turn(&handle, &session, "/notool back").await;
    assert_eq!(
        reply(&events),
        "[model-mock] you said: back (2 earlier items)"
    );
}

#[tokio::test]
async fn repl_runs_turns_and_commands() {
    let dir = TempDir::new("repl");
    let kernel = kernel(&headless(&dir)).await;
    let input: &[u8] =
        b"hello\n/history\n/plugins\n/rename  My trip \n/fork 5\n/sessions\n/bogus\n/call echo {\"text\":\"called\"}\n\
          /\n/st\n/stop\n/stop policy-authority\n/stop loop-react\n/plugins\nnot run\n/start loop-react\n/quit\n";
    let mut output = Vec::new();
    let code = run_repl(
        &kernel.handle(),
        input,
        &mut output,
        ReplOptions::default(),
        None,
        RunningTurn::default(),
    )
    .await
    .unwrap();
    let text = String::from_utf8(output).unwrap();
    assert_eq!(code, 0);
    for expected in [
        "[tool] echo {\"text\":\"hello\"}",
        "[tool result] hello",
        "[model-mock] echo returned: hello",
        "   1 user: hello",
        "   3 tool result (None): hello",
        "loop-react: active",
        ": My trip",
        "(forked at 5)",
        "(fork of ",
        // `/sessions` names the renamed session; the fork shows its preview.
        "  My trip",
        "  hello",
        "type /help for commands",
        "unknown command /bogus; try /help",
        // `/call` is a turn for the model, not a REPL command.
        "[model-mock] echo returned: called",
        // `/` alone lists the commands.
        "  /stop <plugin>        stop a plugin, keeping its configuration",
        "unknown command /st; did you mean /stop <plugin>, /start <plugin>?",
        "usage: /stop <plugin>  (see /plugins)",
        "error: plugin `policy-authority` guards tool calls and cannot be stopped",
        "loop-react: stopped",
        "error: no agent loop is mounted",
        "loop-react: active",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
    assert!(!text.contains("unknown command /call"), "{text}");
}

#[tokio::test]
async fn repl_side_questions_use_history_without_tools_or_session_records() {
    let dir = TempDir::new("repl-side-question");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let session = new_session(&handle).await;
    let input: &[u8] =
        b"/notool main question\n/btw\n/btw context check\n/btw /call echo {}\n/notool after\n";
    let mut output = Vec::new();
    let code = run_repl(
        &handle,
        input,
        &mut output,
        ReplOptions {
            session: Some(session.to_string()),
            ..ReplOptions::default()
        },
        None,
        RunningTurn::default(),
    )
    .await
    .unwrap();
    assert_eq!(code, 0);
    let output = String::from_utf8(output).unwrap();
    for expected in [
        "usage: /btw <question>",
        "[btw] [model-mock] you said: context check",
        "[btw] [model-mock] tool `echo` is not offered",
        "[model-mock] you said: after (4 earlier items)",
    ] {
        assert!(
            output.contains(expected),
            "missing {expected:?} in {output}"
        );
    }
    assert_eq!(
        entries(&handle, &session).await,
        [
            "turn-started",
            "assistant",
            "turn-completed",
            "turn-started",
            "assistant",
            "turn-completed",
        ]
    );
}

/// Answers `tool.approval` by forwarding each request, like `frontend-cli`.
struct Approver {
    manifest: PluginManifest,
    prompts: tokio::sync::mpsc::Sender<ApprovalPrompt>,
}

#[async_trait]
impl Plugin for Approver {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let prompts = self.prompts.clone();
        scope.hook_bail::<ToolApproval, _, _>(0, move |request| {
            let prompts = prompts.clone();
            async move {
                let (reply, answer) = tokio::sync::oneshot::channel();
                prompts.send((request, reply)).await.ok()?;
                Some(answer.await.unwrap_or(false))
            }
        });
        Ok(())
    }
}

/// Reads `out` until `text` appears; returns everything read.
async fn read_until(out: &mut tokio::io::DuplexStream, seen: &mut String, text: &str) {
    let mut buffer = [0u8; 1024];
    while !seen.contains(text) {
        let read = tokio::time::timeout(std::time::Duration::from_secs(10), out.read(&mut buffer))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {text:?} in:\n{seen}"))
            .unwrap();
        assert!(read > 0, "output ended before {text:?}:\n{seen}");
        seen.push_str(&String::from_utf8_lossy(&buffer[..read]));
    }
}

#[tokio::test]
async fn an_interrupt_cancels_the_running_turn_and_the_repl_continues() {
    let dir = TempDir::new("repl-interrupt");
    let kernel = kernel(&headless(&dir)).await;
    let (prompts, approvals) = tokio::sync::mpsc::channel(1);
    kernel
        .mount(
            Arc::new(Approver {
                manifest: PluginManifest::new("approver", "0"),
                prompts,
            }),
            MountOptions::default(),
        )
        .await
        .unwrap();
    let (mut input, input_end) = tokio::io::duplex(4096);
    let (output_end, mut output) = tokio::io::duplex(65536);
    let running = RunningTurn::default();
    assert!(!running.interrupt(), "no turn is running yet");
    let repl = tokio::spawn({
        let handle = kernel.handle();
        let running = running.clone();
        async move {
            run_repl(
                &handle,
                BufReader::new(input_end),
                output_end,
                ReplOptions::default(),
                Some(approvals),
                running,
            )
            .await
        }
    });
    let mut seen = String::new();
    read_until(&mut output, &mut seen, "> ").await;
    // `repo.create-file` is a `write` tool: the policy asks, and the turn
    // waits for an answer that never comes.
    input
        .write_all(b"/call repo.create-file {\"path\":\"a.txt\",\"content\":\"a\"}\n")
        .await
        .unwrap();
    read_until(&mut output, &mut seen, "Allow? [y/N/a=always] ").await;
    assert!(matches!(
        kernel
            .handle()
            .get(ADMIN)
            .unwrap()
            .restart(&"loop-react".into())
            .await,
        Err(rah_api::admin::AdminError::LoopBusy(_))
    ));
    assert!(running.interrupt(), "the turn is running");
    read_until(&mut output, &mut seen, "[cancelled]").await;
    assert!(seen.contains("[denied]"), "{seen}");
    assert!(!dir.workspace().join("a.txt").exists());
    assert!(!running.interrupt(), "the turn has ended");

    // The REPL keeps running.
    input.write_all(b"hello\n/quit\n").await.unwrap();
    read_until(&mut output, &mut seen, "echo returned: hello").await;
    assert_eq!(repl.await.unwrap().unwrap(), 0);
}

#[tokio::test]
async fn a_stopped_plugin_keeps_its_configuration_and_its_dependents_wait() {
    let dir = TempDir::new("admin-stop");
    let mut distribution = headless(&dir);
    distribution.set_config("model-mock", "label", json!("L"));
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let admin = handle.get(ADMIN).unwrap();
    let sandbox = PluginId::new("sandbox-process");
    let repo = PluginId::new("tools-repo");
    assert_eq!(handle.status(&repo), Some(PluginStatus::Active));

    admin.stop(&sandbox).await.unwrap();
    assert_eq!(handle.status(&sandbox), None);
    assert_eq!(admin.stopped(), std::slice::from_ref(&sandbox));
    assert!(admin.instance(&sandbox).unwrap().stopped);
    // A dependent waits for the stopped service.
    assert!(
        matches!(handle.status(&repo), Some(PluginStatus::Pending { .. })),
        "{:?}",
        handle.status(&repo)
    );
    // The stopped id stays taken, and only `start` and `unmount` apply.
    let error = admin
        .mount(rah_api::admin::MountRequest {
            kind: "sandbox-process".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, rah_api::admin::AdminError::AlreadyMounted(_)),
        "{error}"
    );
    for error in [
        admin.stop(&sandbox).await.unwrap_err(),
        admin.restart(&sandbox).await.map(|_| ()).unwrap_err(),
    ] {
        assert!(
            matches!(error, rah_api::admin::AdminError::Stopped(_)),
            "{error}"
        );
    }

    assert_eq!(admin.start(&sandbox).await.unwrap(), PluginStatus::Active);
    assert_eq!(handle.status(&repo), Some(PluginStatus::Active));
    assert!(admin.stopped().is_empty());
    let error = admin.start(&sandbox).await.unwrap_err();
    assert!(
        matches!(error, rah_api::admin::AdminError::NotStopped(_)),
        "{error}"
    );

    // The configuration survives a stop and start.
    let model = PluginId::new("model-mock");
    admin.stop(&model).await.unwrap();
    admin.start(&model).await.unwrap();
    let session = new_session(&handle).await;
    assert_eq!(
        reply(&turn(&handle, &session, "/notool x").await),
        "[L] you said: x (2 earlier items)"
    );

    // Policy plugins and the distribution itself cannot be stopped.
    assert!(
        admin
            .stop(&PluginId::new("policy-authority"))
            .await
            .is_err()
    );
    assert!(admin.stop(&PluginId::new("distribution")).await.is_err());
    assert_eq!(
        handle.status(&PluginId::new("policy-authority")),
        Some(PluginStatus::Active)
    );

    // Unmounting a stopped plugin forgets it.
    admin.stop(&model).await.unwrap();
    admin.unmount(&model).await.unwrap();
    assert!(admin.stopped().is_empty() && admin.instance(&model).is_none());
}

#[tokio::test]
async fn data_paths_resolve_against_the_data_home_also_for_admin_mounts() {
    let dir = TempDir::new("data-home");
    let home = dir.0.join("home");
    let mut distribution = headless(&dir);
    // The preset's own sessions and memory paths, relative again.
    distribution.set_config("session-jsonl", "dir", json!("logs"));
    distribution.set_config("context-default", "memory_dir", json!("memory"));
    distribution.data_home = Some(home.clone());
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let admin = handle.get(ADMIN).unwrap();
    let under_home = |name: &str| json!(home.join(name).display().to_string());

    let sessions = admin
        .instance(&PluginId::new("session-jsonl"))
        .unwrap()
        .config;
    assert_eq!(sessions["dir"], under_home("logs"));
    new_session(&handle).await;
    assert!(home.join("logs").is_dir());
    let context = admin
        .instance(&PluginId::new("context-default"))
        .unwrap()
        .config;
    assert_eq!(context["memory_dir"], under_home("memory"));

    // Mounted at runtime without a path: the default under the home. (Every
    // preset mounts one already, so this one gets its own id.)
    let (id, status) = admin
        .mount(rah_api::admin::MountRequest {
            kind: "telemetry-log".into(),
            id: Some("telemetry-extra".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(status, PluginStatus::Active);
    assert_eq!(
        admin.instance(&id).unwrap().config["dir"],
        under_home("telemetry")
    );

    // Configured at runtime with a relative path: joined to the home.
    admin
        .configure(&id, json!({ "dir": "diagnostics", "keep_days": 3 }))
        .await
        .unwrap();
    assert_eq!(
        admin.instance(&id).unwrap().config["dir"],
        under_home("diagnostics")
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_cli_lists_and_undoes_the_file_changes_of_its_session() {
    let dir = TempDir::new("cli-undo");
    let mut distribution = headless(&dir);
    distribution.set_config("policy-authority", "approve", json!(["repo.create-file"]));
    let kernel = kernel(&distribution).await;
    let typed = concat!(
        "/call repo.create-file {\"path\":\"a.txt\",\"content\":\"a\"}\n",
        "/changes\n/undo\n/undo\n/changes\nwhat now\n/quit\n"
    );
    let mut out = Vec::new();
    let code = run_repl(
        &kernel.handle(),
        BufReader::new(typed.as_bytes()),
        &mut out,
        ReplOptions::default(),
        None,
        RunningTurn::default(),
    )
    .await
    .unwrap();
    assert_eq!(code, 0);
    let shown = String::from_utf8(out).unwrap();
    assert!(shown.contains("> repo.create-file a.txt\n"), "{shown}");
    assert!(
        shown.contains("undid `repo.create-file`: removed a.txt\n"),
        "{shown}"
    );
    assert!(
        shown.contains("error: there is no file change to undo in this session\n"),
        "{shown}"
    );
    assert!(
        shown.contains("no file changes to undo in this session\n"),
        "{shown}"
    );
    assert!(!dir.workspace().join("a.txt").exists());
    // The next turn tells the model (the mock echoes its input).
    assert!(
        shown.contains(
            "echo returned: [RAH: the user undid your `repo.create-file` call (removed a.txt)."
        ),
        "{shown}"
    );
}

#[tokio::test]
async fn a_session_runs_one_turn_at_a_time() {
    use futures::StreamExt;
    use rah_api::agent_loop::{LOOP, TURN_RUNNING, TurnRequest};

    let dir = TempDir::new("one-turn");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let (session, other) = (new_session(&handle).await, new_session(&handle).await);
    let agent_loop = handle.get(LOOP).unwrap();
    let start = |session: &rah_protocol::SessionId, input: &str| {
        agent_loop.run_turn(TurnRequest {
            origin: rah_api::agent_loop::TurnOrigin::User,
            session: session.clone(),
            input: input.to_owned(),
            cancel: CancellationToken::new(),
        })
    };
    // The first turn has started; a second in the same session is refused
    // and records nothing, while another session runs its own.
    let first = start(&session, "hello");
    let second: Vec<AgentEvent> = start(&session, "again").collect().await;
    assert!(
        matches!(&second[..], [AgentEvent::Failed { message, .. }] if message == TURN_RUNNING),
        "{second:?}"
    );
    let elsewhere: Vec<AgentEvent> = start(&other, "hello").collect().await;
    assert_eq!(kinds(&elsewhere).last(), Some(&"completed"));
    let first: Vec<AgentEvent> = first.collect().await;
    assert_eq!(kinds(&first).last(), Some(&"completed"));
    assert_eq!(
        entries(&handle, &session).await,
        [
            "turn-started",
            "tool-call",
            "tool-result",
            "assistant",
            "turn-completed"
        ]
    );
    // The session is free again once its turn has ended.
    let third = turn(&handle, &session, "/notool more").await;
    assert_eq!(kinds(&third).last(), Some(&"completed"));
}

#[tokio::test]
async fn a_workspace_change_that_fails_moves_no_plugin() {
    use rah_api::sandbox::SANDBOX;

    let dir = TempDir::new("workspace-whole");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let admin = handle.get(ADMIN).unwrap();
    let other = dir.0.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let root = || handle.get(SANDBOX).unwrap().root().unwrap();
    let before = root();

    // The file tools are gone without the admin service knowing, so they
    // cannot be moved: the sandbox, which is moved first, goes back.
    kernel
        .unmount(&PluginId::new("tools-builtin"))
        .await
        .unwrap();
    let error = admin.set_workspace(&other).await.unwrap_err();
    assert!(
        error.to_string().contains("the workspace was not changed"),
        "{error}"
    );
    assert_eq!(root(), before);
    let sandbox = admin.instance(&PluginId::new("sandbox-process")).unwrap();
    assert_eq!(
        sandbox.config["root"],
        json!(dir.workspace().display().to_string())
    );
}

#[tokio::test]
async fn a_dropped_workspace_switch_completes_or_rolls_back() {
    use rah_api::{
        agent_loop::{OpenTurnError, open_turn_history},
        sandbox::SANDBOX,
    };
    use tokio::{sync::Notify, time::timeout};

    struct PausedTools {
        manifest: PluginManifest,
        target: std::path::PathBuf,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        fail: bool,
    }

    #[async_trait]
    impl Plugin for PausedTools {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
            if let Some(root) = scope.config()["root"].as_str()
                && tokio::fs::canonicalize(root).await? == self.target
            {
                self.entered.notify_one();
                self.release.notified().await;
                if self.fail {
                    return Err("injected workspace switch failure".into());
                }
            }
            Ok(())
        }
    }

    for fail in [false, true] {
        timeout(std::time::Duration::from_secs(10), async {
            let dir = TempDir::new("workspace-drop");
            let kernel = kernel(&headless(&dir)).await;
            let handle = kernel.handle();
            let admin = handle.get(ADMIN).unwrap();
            let sessions = handle.get(SESSION).unwrap();
            let old_session = sessions.create().await.unwrap();
            let old = handle.get(SANDBOX).unwrap().root().unwrap();
            let other = dir.0.join("other");
            std::fs::create_dir(&other).unwrap();
            let target = tokio::fs::canonicalize(&other).await.unwrap();
            let active_root = || async {
                let root = handle.get(SANDBOX).unwrap().root().unwrap();
                tokio::fs::canonicalize(root).await.unwrap()
            };
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let id = PluginId::new("tools-builtin");
            kernel.unmount(&id).await.unwrap();
            kernel
                .mount(
                    Arc::new(PausedTools {
                        manifest: PluginManifest::new(id.clone(), "1"),
                        target: target.clone(),
                        entered: entered.clone(),
                        release: release.clone(),
                        fail,
                    }),
                    MountOptions::default(),
                )
                .await
                .unwrap();

            let mut switching = Box::pin(admin.set_workspace(&other));
            tokio::select! {
                () = entered.notified() => {}
                result = &mut switching => panic!("switch ended before the barrier: {result:?}"),
            }
            assert_eq!(active_root().await, target);
            drop(switching);
            release.notify_one();

            loop {
                match open_turn_history(&handle, sessions.as_ref(), &old_session.id).await {
                    Err(OpenTurnError::Switching) => tokio::task::yield_now().await,
                    Err(OpenTurnError::WrongWorkspace(_)) if !fail => break,
                    Ok(_) if fail => break,
                    Err(error) => panic!("workspace did not settle: {error}"),
                    Ok(_) => panic!("switch retained the old workspace"),
                }
            }
            let expected = if fail {
                tokio::fs::canonicalize(old).await.unwrap()
            } else {
                target
            };
            assert_eq!(active_root().await, expected);
            for id in [id, PluginId::new("sandbox-process")] {
                let instance = admin.instance(&id).unwrap();
                let root = instance.config["root"].as_str().unwrap();
                assert_eq!(tokio::fs::canonicalize(root).await.unwrap(), expected);
            }
            let current = sessions.create().await.unwrap();
            assert!(
                open_turn_history(&handle, sessions.as_ref(), &current.id)
                    .await
                    .is_ok()
            );
            kernel.shutdown().await.unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_delegate_timeout_withdraws_the_childs_pending_approval() {
    use std::time::Duration;
    let dir = TempDir::new("delegate-deadline");
    let mut distribution = headless(&dir);
    distribution.set_config("scheduler-basic", "delegate_timeout_secs", json!(60));
    distribution.set_config(
        "policy-authority",
        "decisions",
        json!({"repo.create-file":"ask","agent.delegate":"allow"}),
    );
    let kernel = kernel(&distribution).await;
    let handle = kernel.handle();
    let (prompts, mut requests) = tokio::sync::mpsc::channel(1);
    kernel
        .mount(
            Arc::new(Approver {
                manifest: PluginManifest::new("approver", "1"),
                prompts,
            }),
            MountOptions::default(),
        )
        .await
        .unwrap();
    let parent = new_session(&handle).await;
    let nested = json!({"task": r#"/call repo.create-file {"path":"late.txt","content":"late"}"#});
    let input = format!("/call agent.delegate {nested}");
    let mut run = Box::pin(turn(&handle, &parent, &input));
    let (_, mut answer) = tokio::select! {
        events = &mut run => panic!("turn ended before approval: {events:?}"),
        prompt = tokio::time::timeout(Duration::from_secs(15), requests.recv()) =>
            prompt.expect("child did not request approval").unwrap(),
    };
    // Advance only after the child is blocked on approval. Keep real time
    // for the filesystem work on either side of the deadline.
    assert!(!answer.is_closed());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    let (events, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(run, answer.closed())
    })
    .await
    .expect("turn or approval was still pending after the delegate deadline");
    assert!(answer.send(true).is_err());
    assert!(reply(&events).contains("timed out"), "{events:?}");
    assert!(!dir.workspace().join("late.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_registry_follows_abandoned_lifecycle_operations() {
    use rah_api::admin::MountRequest;
    async fn abandon<T: std::fmt::Debug>(
        handle: &rah_api::KernelHandle,
        id: &PluginId,
        status: PluginStatus,
        operation: impl std::future::Future<Output = T>,
    ) {
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let pause = Mutex::new(Some((entered, wait)));
        let target = id.clone();
        let _watch = handle.subscribe(move |change: &PluginStatusChanged| {
            if change.plugin == target
                && change.status == status
                && let Some((entered, wait)) = pause.lock().unwrap().take()
            {
                let _ = entered.send(());
                let _ = wait.recv_timeout(std::time::Duration::from_secs(10));
            }
        });
        let mut operation = Box::pin(operation);
        tokio::select! {
            result = &mut operation => panic!("operation ended before the pause: {result:?}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(10), ready) => result.unwrap().unwrap(),
        }
        drop(operation);
        release.send(()).unwrap();
        // Queue behind the abandoned operation and its bookkeeping.
        handle
            .get(ADMIN)
            .unwrap()
            .restart(&"model-mock".into())
            .await
            .unwrap();
    }

    let dir = TempDir::new("abandoned-admin");
    let kernel = kernel(&headless(&dir)).await;
    let handle = kernel.handle();
    let admin = handle.get(ADMIN).unwrap();
    let id = PluginId::new("test-mock");
    let request = |id: &PluginId| MountRequest {
        kind: "model-mock".into(),
        id: Some(id.to_string()),
        ..Default::default()
    };
    abandon(
        &handle,
        &id,
        PluginStatus::Starting,
        admin.mount(request(&id)),
    )
    .await;
    assert_eq!(kernel.status(&id), Some(PluginStatus::Active));
    assert!(admin.instance(&id).is_some());
    let config = json!({"label":"updated"});
    abandon(
        &handle,
        &id,
        PluginStatus::Stopping,
        admin.configure(&id, config.clone()),
    )
    .await;
    assert_eq!(admin.instance(&id).unwrap().config, config);
    abandon(&handle, &id, PluginStatus::Stopping, admin.stop(&id)).await;
    assert!(admin.stopped().contains(&id));
    assert_eq!(kernel.status(&id), None);
    abandon(&handle, &id, PluginStatus::Starting, admin.start(&id)).await;
    assert!(!admin.instance(&id).unwrap().stopped);
    let new = PluginId::new("test-replacement");
    abandon(
        &handle,
        &new,
        PluginStatus::Starting,
        admin.replace(&id, request(&new)),
    )
    .await;
    assert!(admin.instance(&id).is_none());
    assert_eq!(kernel.status(&id), None);
    assert_eq!(kernel.status(&new), Some(PluginStatus::Active));
    abandon(&handle, &new, PluginStatus::Stopping, admin.unmount(&new)).await;
    assert!(admin.instance(&new).is_none());
    assert_eq!(kernel.status(&new), None);
}
