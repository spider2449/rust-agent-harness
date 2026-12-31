use std::process::Stdio;

use rah_api::{
    CancellationToken,
    sandbox::{ExecOutput, ProgramSpec},
};
use rah_protocol::SessionId;

use super::*;

/// Runs specs with `tokio::process` in `root`.
struct TestEnv(PathBuf);

#[async_trait]
impl ExecEnv for TestEnv {
    async fn run(&self, spec: ProgramSpec, _: CancellationToken) -> Result<ExecOutput, ExecError> {
        let cwd = spec
            .cwd
            .map(|cwd| self.0.join(cwd))
            .unwrap_or_else(|| self.0.clone());
        let output = tokio::process::Command::new(&spec.program)
            .args(&spec.args)
            .current_dir(cwd)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|error| ExecError::Spawn {
                program: spec.program.clone(),
                message: error.to_string(),
            })?;
        Ok(ExecOutput {
            stdout: output.stdout,
            stderr: output.stderr,
            exit_code: output.status.code(),
            termination: None,
        })
    }
}

struct Repo(PathBuf);

impl Repo {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("rah-repo-write-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("src")).unwrap();
        let repo = Self(std::fs::canonicalize(path).unwrap());
        std::fs::write(repo.0.join("src/lib.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        std::fs::write(repo.0.join("crlf.txt"), "one\r\ntwo\r\n").unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&repo.0)
            .status()
            .unwrap();
        assert!(status.success());
        repo
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.0.join(path)).unwrap()
    }

    async fn tools(&self, config: Value) -> BTreeMap<String, Arc<dyn Tool>> {
        let mut config: RepoWriteConfig = serde_json::from_value(config).unwrap();
        config.root.get_or_insert_with(|| self.0.clone());
        write_tools(Arc::new(TestEnv(self.0.clone())), config)
            .await
            .unwrap()
            .into_iter()
            .map(|tool| (tool.definition().name.to_string(), tool))
            .collect()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cx() -> ToolContext {
    ToolContext {
        session: SessionId::new(),
        call: rah_protocol::ToolCallId::new(),
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn create_file_creates_new_files_only_inside_the_root() {
    let repo = Repo::new("create");
    let tools = repo.tools(json!({})).await;
    let create = &tools["repo.create-file"];
    create
        .call(
            json!({ "path": "docs/new/notes.md", "content": "hello" }),
            cx(),
        )
        .await
        .unwrap();
    assert_eq!(repo.read("docs/new/notes.md"), "hello");
    for path in [
        "src/lib.rs",
        "docs/new/notes.md",
        "../escape.txt",
        ".git/config",
        ".rah/storage/frontend-web/settings-tools",
        ".RAH/x",
        "/abs",
        "a\\b",
    ] {
        assert!(
            matches!(
                create
                    .call(json!({ "path": path, "content": "x" }), cx())
                    .await,
                Err(ToolError::InvalidInput(_))
            ),
            "{path}"
        );
    }
    let tools = repo.tools(json!({ "max_file_bytes": 3 })).await;
    assert!(
        tools["repo.create-file"]
            .call(json!({ "path": "big.txt", "content": "four" }), cx())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn edit_files_is_all_or_nothing() {
    let repo = Repo::new("edit");
    let tools = repo.tools(json!({})).await;
    let edit = &tools["repo.edit-files"];
    edit.call(
        json!({ "edits": [
            { "path": "src/lib.rs", "old": "fn alpha() {}", "new": "fn alpha() { 1 }" },
            { "path": "src/lib.rs", "old": "fn beta() {}", "new": "fn gamma() {}" },
            { "path": "crlf.txt", "old": "one\ntwo", "new": "uno\ndos" }
        ] }),
        cx(),
    )
    .await
    .unwrap();
    assert_eq!(repo.read("src/lib.rs"), "fn alpha() { 1 }\nfn gamma() {}\n");
    assert_eq!(repo.read("crlf.txt"), "uno\r\ndos\r\n");

    // The second edit fails, so the first file is not changed either.
    let error = edit
        .call(
            json!({ "edits": [
                { "path": "src/lib.rs", "old": "gamma", "new": "delta" },
                { "path": "crlf.txt", "old": "missing", "new": "x" }
            ] }),
            cx(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ToolError::InvalidInput(m) if m.contains("not found")),
        "{error}"
    );
    assert_eq!(repo.read("src/lib.rs"), "fn alpha() { 1 }\nfn gamma() {}\n");
    std::fs::write(repo.0.join("dup.txt"), "x x").unwrap();
    let error = edit
        .call(
            json!({ "edits": [{ "path": "dup.txt", "old": "x", "new": "y" }] }),
            cx(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("occurs 2 times"), "{error}");
    assert!(
        edit.call(
            json!({ "edits": [{ "path": "missing.rs", "old": "a", "new": "b" }] }),
            cx()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn unchanged_edits_are_rejected_before_writing_or_recording_undo() {
    use rah_api::undo::FileUndo;

    let repo = Repo::new("unchanged");
    let (tools, undo) = repo.with_undo().await;
    let session = SessionId::new();
    let source = repo.read("src/lib.rs");
    for edits in [
        json!([{"path":"crlf.txt","old":"one\ntwo","new":"one\ntwo"}]),
        json!([{"path":"crlf.txt","old":"one\r\ntwo\r\n","new":"one\r\ntwo\r\n","match_entire_file":true}]),
        json!([
            {"path":"src/lib.rs","old":"alpha","new":"gamma"},
            {"path":"crlf.txt","old":"one","new":"three"},
            {"path":"crlf.txt","old":"three","new":"one"}
        ]),
    ] {
        let error = tools["repo.edit-files"]
            .call(json!({"edits":edits}), in_session(&session))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ToolError::InvalidInput(message)
                if message.contains("crlf.txt") && message.contains("unchanged")),
            "{error}"
        );
        assert_eq!(repo.read("src/lib.rs"), source);
        assert_eq!(repo.read("crlf.txt"), "one\r\ntwo\r\n");
        assert!(undo.changes(&session).is_empty());
    }
}

#[tokio::test]
async fn full_file_matching_compares_exact_bytes_before_writing_the_batch() {
    let repo = Repo::new("full-file-match");
    let tools = repo.tools(json!({})).await;
    let edit = &tools["repo.edit-files"];
    let source = repo.read("src/lib.rs");

    let error = edit
        .call(
            json!({"edits":[
                {"path":"src/lib.rs","old":"alpha","new":"gamma"},
                {"path":"crlf.txt","old":"one\ntwo\n","new":"updated\n","match_entire_file":true}
            ]}),
            cx(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ToolError::InvalidInput(message) if message.contains("full `old` snapshot"))
    );
    assert_eq!(repo.read("src/lib.rs"), source);
    assert_eq!(repo.read("crlf.txt"), "one\r\ntwo\r\n");

    edit.call(
        json!({"edits":[
            {"path":"crlf.txt","old":"two","new":"three"},
            {"path":"crlf.txt","old":"one\r\nthree\r\n","new":"updated\n","match_entire_file":true}
        ]}),
        cx(),
    )
    .await
    .unwrap();
    assert_eq!(repo.read("crlf.txt"), "updated\n");
}

#[tokio::test]
async fn patch_applies_checked_diffs_only() {
    let repo = Repo::new("patch");
    let tools = repo.tools(json!({})).await;
    let patch = &tools["repo.patch"];
    let diff = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n fn alpha() {}\n-fn beta() {}\n+fn beta() { 2 }\n";
    patch.call(json!({ "patch": diff }), cx()).await.unwrap();
    assert_eq!(repo.read("src/lib.rs"), "fn alpha() {}\nfn beta() { 2 }\n");
    // The same diff no longer applies; nothing changes.
    let error = patch
        .call(json!({ "patch": diff }), cx())
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::InvalidInput(_)), "{error}");
    let escape = "--- a/../outside.txt\n+++ b/../outside.txt\n@@ -0,0 +1 @@\n+x\n";
    assert!(patch.call(json!({ "patch": escape }), cx()).await.is_err());
    assert!(!repo.0.parent().unwrap().join("outside.txt").exists());
    // Nothing under `.rah/`, also as the new name of a rename.
    for diff in [
        "--- /dev/null
+++ b/.rah/storage/x
@@ -0,0 +1 @@
+x
",
        "diff --git a/src/lib.rs b/.rah/lib.rs
similarity index 100%
rename from src/lib.rs
rename to .rah/lib.rs
",
    ] {
        let error = patch
            .call(json!({ "patch": diff }), cx())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("`.rah/`"), "{error}");
    }
    assert!(!repo.0.join(".rah").exists());
    assert!(repo.0.join("src/lib.rs").exists());

    // A sandbox whose repository is not the configured root is refused.
    let tools = repo
        .tools(json!({ "cwd": "src", "root": repo.0.join("src") }))
        .await;
    let error = tools["repo.patch"]
        .call(json!({ "patch": diff }), cx())
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::NotStarted(_)), "{error}");
}

#[test]
fn definitions_declare_write() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let repo = Repo::new("definitions");
    for tool in runtime.block_on(repo.tools(json!({}))).values() {
        assert_eq!(tool.definition().permission, PermissionLevel::Write);
    }
}

#[tokio::test]
async fn concurrent_edits_of_one_file_are_all_applied() {
    let repo = Repo::new("concurrent");
    let lines: Vec<String> = (0..24).map(|n| format!("line {n}")).collect();
    std::fs::write(repo.0.join("many.txt"), lines.join("\n") + "\n").unwrap();
    let tools = repo.tools(json!({})).await;
    let edit = tools["repo.edit-files"].clone();
    let mut tasks = Vec::new();
    for n in 0..24 {
        let edit = edit.clone();
        tasks.push(tokio::spawn(async move {
            edit.call(
                json!({ "edits": [
                    { "path": "many.txt", "old": format!("line {n}\n"), "new": format!("edited {n}\n") }
                ] }),
                cx(),
            )
            .await
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    let expected: Vec<String> = (0..24).map(|n| format!("edited {n}")).collect();
    assert_eq!(repo.read("many.txt"), expected.join("\n") + "\n");
}

#[tokio::test]
async fn edits_that_name_the_same_files_in_opposite_orders_do_not_wait_for_each_other() {
    let repo = Repo::new("order");
    std::fs::write(repo.0.join("a.txt"), "a0\n<end>\n").unwrap();
    std::fs::write(repo.0.join("b.txt"), "b0\n<end>\n").unwrap();
    let tools = repo.tools(json!({})).await;
    let edit = tools["repo.edit-files"].clone();
    let both = |first: &'static str, second: &'static str, tag: &'static str| {
        let edit = edit.clone();
        tokio::spawn(async move {
            for round in 0..20 {
                let line = format!("{tag}{round}");
                let insert = format!("{line}\n<end>\n");
                edit.call(
                    json!({ "edits": [
                        { "path": first, "old": "<end>\n", "new": insert },
                        { "path": second, "old": "<end>\n", "new": insert },
                    ] }),
                    cx(),
                )
                .await
                .unwrap();
            }
        })
    };
    let (one, two) = (both("a.txt", "b.txt", "x"), both("b.txt", "a.txt", "y"));
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        one.await.unwrap();
        two.await.unwrap();
    })
    .await
    .expect("the edits deadlocked");
    // Every edit landed: 40 inserted lines in each file, plus its own two.
    assert_eq!(repo.read("a.txt").lines().count(), 2 + 40);
    assert_eq!(repo.read("b.txt").lines().count(), 2 + 40);
}

#[tokio::test]
async fn a_byte_order_mark_is_kept_exactly_once() {
    let repo = Repo::new("bom");
    std::fs::write(repo.0.join("bom.txt"), "\u{feff}first\nsecond\n").unwrap();
    let tools = repo.tools(json!({})).await;
    tools["repo.edit-files"]
        .call(
            json!({ "edits": [
                { "path": "bom.txt", "old": "first", "new": "changed" },
                { "path": "bom.txt", "old": "second", "new": "other" },
            ] }),
            cx(),
        )
        .await
        .unwrap();
    let bytes = std::fs::read(repo.0.join("bom.txt")).unwrap();
    assert_eq!(bytes, "\u{feff}changed\nother\n".as_bytes());
    assert_eq!(
        bytes
            .windows(3)
            .filter(|w| *w == [0xEF, 0xBB, 0xBF])
            .count(),
        1
    );
}

#[tokio::test]
async fn a_patch_waits_for_running_edits() {
    let repo = Repo::new("patch-wait");
    let tools = repo.tools(json!({})).await;
    let edit = tools["repo.edit-files"].clone();
    let patch = tools["repo.patch"].clone();
    let diff = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n-fn alpha() {}\n+fn alpha() { 0 }\n fn beta() {}\n";
    let (edited, patched) = tokio::join!(
        edit.call(
            json!({ "edits": [{ "path": "src/lib.rs", "old": "fn beta() {}", "new": "fn beta() { 1 }" }] }),
            cx(),
        ),
        patch.call(json!({ "patch": diff }), cx()),
    );
    // Either order is valid; neither may corrupt the file or fail half way.
    let text = repo.read("src/lib.rs");
    if patched.is_ok() {
        assert!(text.contains("fn alpha() { 0 }"), "{text}");
    }
    if edited.is_ok() {
        assert!(text.contains("fn beta() { 1 }"), "{text}");
    }
    assert!(edited.is_ok() || patched.is_ok());
}

fn invalid(result: Result<ToolOutput, ToolError>) -> bool {
    matches!(result, Err(ToolError::InvalidInput(_)))
}

#[tokio::test]
async fn delete_file_removes_one_regular_file_inside_the_root() {
    let repo = Repo::new("delete");
    let tools = repo.tools(json!({})).await;
    let delete = &tools["repo.delete-file"];
    assert_eq!(
        delete.definition().permission,
        PermissionLevel::Write,
        "deleting a file asks like any write"
    );
    let done = delete
        .call(json!({ "path": "crlf.txt" }), cx())
        .await
        .unwrap();
    assert!(!done.is_error);
    assert!(!repo.0.join("crlf.txt").exists());
    assert!(repo.0.join("src/lib.rs").exists(), "other files are kept");
    for path in [
        "crlf.txt", // already gone
        "src",      // a directory
        "../escape.txt",
        ".git/config",
        ".rah/storage/frontend-web/settings-tools",
        "/abs",
        r"a\b",
    ] {
        assert!(
            invalid(delete.call(json!({ "path": path }), cx()).await),
            "{path}"
        );
    }
    assert!(repo.0.join("src").is_dir());
}

/// Makes `link` in the repository a link to the directory `target` in it: a
/// symbolic link, or on Windows a junction, which needs no privilege.
fn link_dir(repo: &Repo, target: &str, link: &str) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, repo.0.join(link)).unwrap();
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J", link, target])
            .current_dir(&repo.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

/// Every file tool refuses to act on `existing` or to write `new_path`.
async fn assert_writes_refused(
    tools: &BTreeMap<String, Arc<dyn Tool>>,
    existing: &str,
    new_path: &str,
) {
    let refused = |result: Result<ToolOutput, ToolError>, what: &str| {
        assert!(invalid(result), "{what}");
    };
    refused(
        tools["repo.create-file"]
            .call(json!({ "path": new_path, "content": "x" }), cx())
            .await,
        "create",
    );
    refused(
        tools["repo.edit-files"]
            .call(
                json!({ "edits": [{ "path": existing, "old": "keep", "new": "x" }] }),
                cx(),
            )
            .await,
        "edit",
    );
    refused(
        tools["repo.delete-file"]
            .call(json!({ "path": existing }), cx())
            .await,
        "delete",
    );
    refused(
        tools["repo.move-file"]
            .call(json!({ "from": "src/lib.rs", "to": new_path }), cx())
            .await,
        "move into",
    );
    refused(
        tools["repo.move-file"]
            .call(json!({ "from": existing, "to": "moved.txt" }), cx())
            .await,
        "move out of",
    );
}

#[tokio::test]
async fn a_link_cannot_lead_a_write_into_git_or_harness_state() {
    let repo = Repo::new("protected-links");
    std::fs::create_dir_all(repo.0.join(".rah/storage")).unwrap();
    std::fs::write(repo.0.join(".rah/storage/kept"), "keep").unwrap();
    std::fs::write(repo.0.join(".git/hooks/kept"), "keep").unwrap();
    link_dir(&repo, ".git", "to-git");
    link_dir(&repo, ".rah", "to-rah");
    let tools = repo.tools(author()).await;

    assert_writes_refused(&tools, "to-git/hooks/kept", "to-git/hooks/pre-commit").await;
    assert_writes_refused(&tools, "to-rah/storage/kept", "to-rah/storage/settings").await;

    assert!(!repo.0.join(".git/hooks/pre-commit").exists());
    assert!(!repo.0.join(".rah/storage/settings").exists());
    assert_eq!(repo.read(".git/hooks/kept"), "keep");
    assert_eq!(repo.read(".rah/storage/kept"), "keep");
    assert!(repo.0.join("src/lib.rs").exists());

    // A patch and a commit are held to the same place.
    let diff = "--- /dev/null\n+++ b/to-rah/storage/settings\n@@ -0,0 +1 @@\n+x\n";
    let error = tools["repo.patch"]
        .call(json!({ "patch": diff }), cx())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("`.rah/`"), "{error}");
    assert!(!repo.0.join(".rah/storage/settings").exists());
    assert!(invalid(
        tools["repo.commit"]
            .call(
                json!({ "message": "m", "paths": ["to-rah/storage/kept"] }),
                cx()
            )
            .await
    ));

    // A link to an ordinary directory still works.
    link_dir(&repo, "src", "to-src");
    tools["repo.create-file"]
        .call(json!({ "path": "to-src/new.rs", "content": "x" }), cx())
        .await
        .unwrap();
    assert_eq!(repo.read("src/new.rs"), "x");
}

#[cfg(windows)]
#[tokio::test]
async fn a_windows_short_name_cannot_lead_a_write_into_git_or_harness_state() {
    let repo = Repo::new("protected-short");
    std::fs::create_dir_all(repo.0.join(".rah/storage")).unwrap();
    std::fs::write(repo.0.join(".rah/storage/kept"), "keep").unwrap();
    std::fs::write(repo.0.join(".git/hooks/kept"), "keep").unwrap();
    // A volume can have short names turned off; then there is nothing to test.
    if !repo.0.join("git~1").exists() || !repo.0.join("rah~1").exists() {
        return;
    }
    let tools = repo.tools(json!({})).await;

    assert_writes_refused(&tools, "git~1/hooks/kept", "git~1/hooks/pre-commit").await;
    assert_writes_refused(&tools, "rah~1/storage/kept", "rah~1/storage/settings").await;

    assert!(!repo.0.join(".git/hooks/pre-commit").exists());
    assert!(!repo.0.join(".rah/storage/settings").exists());
    assert_eq!(repo.read(".git/hooks/kept"), "keep");
    assert_eq!(repo.read(".rah/storage/kept"), "keep");
    let diff = "--- /dev/null\n+++ b/rah~1/storage/settings\n@@ -0,0 +1 @@\n+x\n";
    assert!(
        tools["repo.patch"]
            .call(json!({ "patch": diff }), cx())
            .await
            .is_err()
    );
    assert!(!repo.0.join(".rah/storage/settings").exists());
}

#[tokio::test]
async fn trailing_dots_and_spaces_do_not_hide_a_protected_name() {
    let repo = Repo::new("protected-spelling");
    let tools = repo.tools(json!({})).await;
    for path in [".git./x", ".git /x", ".GIT../x", ".rah./x", ".rah /x"] {
        assert!(
            invalid(
                tools["repo.create-file"]
                    .call(json!({ "path": path, "content": "x" }), cx())
                    .await
            ),
            "{path}"
        );
    }
    // A name that only starts like one is an ordinary name.
    tools["repo.create-file"]
        .call(json!({ "path": ".github/x", "content": "x" }), cx())
        .await
        .unwrap();
    assert_eq!(repo.read(".github/x"), "x");
}

#[cfg(unix)]
#[tokio::test]
async fn delete_and_move_do_not_touch_symbolic_links() {
    let repo = Repo::new("links");
    std::os::unix::fs::symlink("src/lib.rs", repo.0.join("link.rs")).unwrap();
    let tools = repo.tools(json!({})).await;
    assert!(invalid(
        tools["repo.delete-file"]
            .call(json!({ "path": "link.rs" }), cx())
            .await
    ));
    assert!(invalid(
        tools["repo.move-file"]
            .call(json!({ "from": "link.rs", "to": "moved.rs" }), cx())
            .await
    ));
    assert!(repo.0.join("src/lib.rs").exists());
    assert!(std::fs::symlink_metadata(repo.0.join("link.rs")).is_ok());
}

#[tokio::test]
async fn move_file_renames_without_overwriting() {
    let repo = Repo::new("move");
    let tools = repo.tools(json!({})).await;
    let mv = &tools["repo.move-file"];
    mv.call(
        json!({ "from": "crlf.txt", "to": "deep/er/lines.txt" }),
        cx(),
    )
    .await
    .unwrap();
    assert_eq!(repo.read("deep/er/lines.txt"), "one\r\ntwo\r\n");
    assert!(!repo.0.join("crlf.txt").exists());
    for (from, to) in [
        ("src/lib.rs", "deep/er/lines.txt"), // the target exists
        ("src/lib.rs", "src/lib.rs"),        // the same path
        ("missing.txt", "x.txt"),
        ("src", "other"), // a directory
        ("src/lib.rs", "../escape.txt"),
        ("src/lib.rs", ".git/hooks/pre-commit"),
        ("src/lib.rs", ".rah/storage/x"),
        ("../escape.txt", "x.txt"),
    ] {
        assert!(
            invalid(mv.call(json!({ "from": from, "to": to }), cx()).await),
            "{from} -> {to}"
        );
    }
    assert!(
        repo.0.join("src/lib.rs").exists(),
        "a refused move changes nothing"
    );
}

fn git(repo: &Repo, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(&repo.0)
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn author() -> Value {
    json!({ "commit": { "name": "Test Author", "email": "test@example.com" } })
}

#[tokio::test]
async fn commit_exists_only_with_an_identity_and_asks_at_execute() {
    let repo = Repo::new("commit-config");
    let tools = repo.tools(json!({})).await;
    assert!(!tools.contains_key("repo.commit"));
    let tools = repo.tools(author()).await;
    assert_eq!(
        tools["repo.commit"].definition().permission,
        PermissionLevel::Execute
    );
    for commit in [
        json!({ "name": "", "email": "a@b.c" }),
        json!({ "name": "A", "email": " " }),
        json!({ "name": "A\nB", "email": "a@b.c" }),
        json!({ "name": "A", "email": "<a@b.c>" }),
    ] {
        let config: RepoWriteConfig = serde_json::from_value(json!({ "commit": commit })).unwrap();
        assert!(
            write_tools(Arc::new(TestEnv(repo.0.clone())), config)
                .await
                .is_err(),
            "{commit}"
        );
    }
}

#[tokio::test]
async fn commit_commits_only_the_named_files_as_the_configured_identity() {
    let repo = Repo::new("commit");
    let tools = repo.tools(author()).await;
    let commit = &tools["repo.commit"];
    std::fs::write(repo.0.join("a.txt"), "a").unwrap();
    std::fs::write(repo.0.join("b.txt"), "b").unwrap();
    // Something staged earlier is not swept into the commit.
    git(&repo, &["add", "--", "b.txt"]);
    let done = commit
        .call(
            json!({ "message": "add a\n\nbody", "paths": ["a.txt"] }),
            cx(),
        )
        .await
        .unwrap();
    assert!(!done.is_error);
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%an|%ae|%cn|%ce|%s"]),
        "Test Author|test@example.com|Test Author|test@example.com|add a"
    );
    assert_eq!(
        git(&repo, &["show", "--name-only", "--format=", "HEAD"]),
        "a.txt"
    );
    assert!(git(&repo, &["status", "--porcelain"]).contains("A  b.txt"));

    // Nothing changed for the path: refused, no empty commit.
    assert!(invalid(
        commit
            .call(json!({ "message": "again", "paths": ["a.txt"] }), cx())
            .await
    ));
    assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"]), "1");

    // A deletion is committed too.
    std::fs::remove_file(repo.0.join("a.txt")).unwrap();
    commit
        .call(json!({ "message": "drop a", "paths": ["a.txt"] }), cx())
        .await
        .unwrap();
    assert_eq!(
        git(&repo, &["show", "--name-status", "--format=", "HEAD"]),
        "D\ta.txt"
    );
}

#[tokio::test]
async fn commit_preserves_conflicting_index_content() {
    let repo = Repo::new("commit-staged");
    let tools = repo.tools(author()).await;
    let commit = &tools["repo.commit"];
    let input = json!({"message":"fixture","paths":["src/lib.rs"]});
    commit.call(input.clone(), cx()).await.unwrap();
    let original = repo.read("src/lib.rs");
    let path = repo.0.join("src/lib.rs");
    std::fs::write(&path, "staged content").unwrap();
    git(&repo, &["add", "--", "src/lib.rs"]);
    for text in [original.as_str(), "partial change"] {
        std::fs::write(&path, text).unwrap();
        assert!(invalid(commit.call(input.clone(), cx()).await));
        assert_eq!(git(&repo, &["show", ":src/lib.rs"]), "staged content");
        assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"]), "1");
    }
    std::fs::write(&path, "staged content").unwrap();
    commit.call(input, cx()).await.unwrap();
    assert_eq!(git(&repo, &["show", "HEAD:src/lib.rs"]), "staged content");
    // Staged deletion with a replacement at the same path is reported as
    // two status entries. Neither may overwrite the other.
    git(&repo, &["rm", "--cached", "--", "src/lib.rs"]);
    let before = git(&repo, &["write-tree"]);
    let replacement = json!({"message":"replacement","paths":["src/lib.rs","crlf.txt"]});
    assert!(invalid(commit.call(replacement, cx()).await));
    assert_eq!(git(&repo, &["write-tree"]), before);
    assert_eq!(repo.read("src/lib.rs"), "staged content");
}

#[tokio::test]
async fn commit_rejects_missing_directory_before_staging_any_path() {
    let repo = Repo::new("commit-deleted-dir");
    let tools = repo.tools(author()).await;
    let commit = &tools["repo.commit"];
    std::fs::write(repo.0.join("src/b.txt"), "other").unwrap();
    commit
        .call(
            json!({"message":"fixture","paths":["src/lib.rs","src/b.txt"]}),
            cx(),
        )
        .await
        .unwrap();
    std::fs::rename(repo.0.join("src"), repo.0.join("other")).unwrap();
    for paths in [json!(["src"]), json!(["crlf.txt", "src"])] {
        assert!(invalid(
            commit
                .call(json!({"message":"widen","paths":paths}), cx())
                .await
        ));
        assert!(git(&repo, &["diff", "--cached", "--name-only"]).is_empty());
        assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"]), "1");
    }
    git(&repo, &["add", "--", "src"]);
    let tree = git(&repo, &["write-tree"]);
    assert!(invalid(
        commit
            .call(json!({"message":"widen","paths":["src"]}), cx())
            .await
    ));
    assert_eq!(git(&repo, &["write-tree"]), tree);
    commit
        .call(json!({"message":"one","paths":["src/lib.rs"]}), cx())
        .await
        .unwrap();
    assert_eq!(
        git(&repo, &["show", "--name-only", "--format=", "HEAD"]),
        "src/lib.rs"
    );
    assert_eq!(
        git(&repo, &["diff", "--cached", "--name-only"]),
        "src/b.txt"
    );
}

#[tokio::test]
async fn commit_refuses_patterns_directories_and_unsafe_input() {
    let repo = Repo::new("commit-input");
    let tools = repo.tools(author()).await;
    let commit = &tools["repo.commit"];
    std::fs::write(repo.0.join("a.txt"), "a").unwrap();
    std::fs::write(repo.0.join("b.txt"), "b").unwrap();
    for input in [
        json!({ "message": "x", "paths": ["*.txt"] }), // not a pattern
        json!({ "message": "x", "paths": ["src"] }),   // a directory
        json!({ "message": "x", "paths": [".git/config"] }),
        json!({ "message": "x", "paths": ["../a.txt"] }),
        json!({ "message": "x", "paths": [":(top)a.txt"] }),
        json!({ "message": "x", "paths": [] }),
        json!({ "message": "  ", "paths": ["a.txt"] }),
        json!({ "message": "x", "paths": ["nosuch.txt"] }),
        json!({ "message": "x", "paths": ["a.txt"], "amend": true }),
    ] {
        let result = commit.call(input.clone(), cx()).await;
        assert!(
            matches!(result, Err(ToolError::InvalidInput(_))),
            "{input} {result:?}"
        );
    }
    assert!(
        git(&repo, &["status", "--porcelain"]).contains("?? a.txt"),
        "a refused call stages nothing"
    );
}

impl Repo {
    /// The tools and their undo service.
    async fn with_undo(&self) -> (BTreeMap<String, Arc<dyn Tool>>, Arc<RepoUndo>) {
        let config = RepoWriteConfig {
            root: Some(self.0.clone()),
            ..RepoWriteConfig::default()
        };
        let (tools, undo) = build(Arc::new(TestEnv(self.0.clone())), config)
            .await
            .unwrap();
        let tools = tools
            .into_iter()
            .map(|tool| (tool.definition().name.to_string(), tool))
            .collect();
        (tools, undo)
    }
}

fn in_session(session: &SessionId) -> ToolContext {
    ToolContext {
        session: session.clone(),
        ..cx()
    }
}

#[tokio::test]
async fn every_write_tool_can_be_undone_newest_first() {
    use rah_api::undo::{FileUndo, UndoError};

    let repo = Repo::new("undo");
    let (tools, undo) = repo.with_undo().await;
    let session = SessionId::new();
    let run = |tool: &str, input: Value| {
        let tool = tools[tool].clone();
        let cx = in_session(&session);
        async move { tool.call(input, cx).await.unwrap() }
    };
    run(
        "repo.edit-files",
        json!({ "edits": [{ "path": "src/lib.rs", "old": "alpha", "new": "gamma" }] }),
    )
    .await;
    run(
        "repo.create-file",
        json!({ "path": "new/notes.md", "content": "hi" }),
    )
    .await;
    run("repo.delete-file", json!({ "path": "crlf.txt" })).await;
    run(
        "repo.move-file",
        json!({ "from": "src/lib.rs", "to": "src/moved.rs" }),
    )
    .await;
    let changes = undo.changes(&session);
    let tools_in_order: Vec<&str> = changes.iter().map(|change| change.tool.as_str()).collect();
    assert_eq!(
        tools_in_order,
        [
            "repo.move-file",
            "repo.delete-file",
            "repo.create-file",
            "repo.edit-files"
        ]
    );
    assert_eq!(changes[0].files, ["src/lib.rs", "src/moved.rs"]);
    assert!(undo.changes(&SessionId::new()).is_empty(), "per session");

    let moved_back = undo.undo_last(&session).await.unwrap();
    assert_eq!(moved_back.restored, ["src/lib.rs"]);
    assert_eq!(moved_back.removed, ["src/moved.rs"]);
    assert!(!repo.0.join("src/moved.rs").exists());
    undo.undo_last(&session).await.unwrap();
    assert_eq!(repo.read("crlf.txt"), "one\r\ntwo\r\n", "byte for byte");
    let created = undo.undo_last(&session).await.unwrap();
    assert_eq!(created.removed, ["new/notes.md"]);
    assert!(!repo.0.join("new/notes.md").exists());
    undo.undo_last(&session).await.unwrap();
    assert_eq!(repo.read("src/lib.rs"), "fn alpha() {}\nfn beta() {}\n");
    assert_eq!(
        undo.undo_last(&session).await.unwrap_err(),
        UndoError::Nothing
    );

    // The model hears about each undo once, oldest first.
    let notes = undo.take_notes(&session);
    assert_eq!(notes.len(), 4);
    assert!(notes[0].contains("`repo.move-file`"), "{notes:?}");
    assert!(notes[3].contains("restored src/lib.rs"), "{notes:?}");
    assert!(undo.take_notes(&session).is_empty());
}

#[tokio::test]
async fn a_file_changed_since_refuses_the_undo_and_drops_only_that_change() {
    use rah_api::undo::{FileUndo, UndoError};

    let repo = Repo::new("undo-changed");
    let (tools, undo) = repo.with_undo().await;
    let session = SessionId::new();
    tools["repo.create-file"]
        .call(
            json!({ "path": "a.txt", "content": "a" }),
            in_session(&session),
        )
        .await
        .unwrap();
    tools["repo.edit-files"]
        .call(
            json!({ "edits": [
                { "path": "src/lib.rs", "old": "beta", "new": "delta" },
                { "path": "crlf.txt", "old": "two", "new": "three" }
            ] }),
            in_session(&session),
        )
        .await
        .unwrap();
    // Someone else edits one of the files afterwards.
    std::fs::write(repo.0.join("crlf.txt"), "mine").unwrap();
    let refused = undo.undo_last(&session).await.unwrap_err();
    assert_eq!(
        refused,
        UndoError::Changed {
            tool: "repo.edit-files".into(),
            files: vec!["crlf.txt".into()],
        }
    );
    assert_eq!(repo.read("crlf.txt"), "mine", "nothing is written");
    assert_eq!(
        repo.read("src/lib.rs"),
        "fn alpha() {}\nfn delta() {}\n",
        "not even the file that still matches"
    );
    assert!(undo.take_notes(&session).is_empty());
    // The older change can still be undone.
    assert_eq!(undo.changes(&session).len(), 1);
    undo.undo_last(&session).await.unwrap();
    assert!(!repo.0.join("a.txt").exists());

    // A file the change created that is gone again also refuses.
    tools["repo.create-file"]
        .call(
            json!({ "path": "b.txt", "content": "b" }),
            in_session(&session),
        )
        .await
        .unwrap();
    std::fs::remove_file(repo.0.join("b.txt")).unwrap();
    assert!(matches!(
        undo.undo_last(&session).await,
        Err(UndoError::Changed { .. })
    ));
}

#[tokio::test]
async fn undo_checks_all_resolved_targets_before_restoring_a_move() {
    use rah_api::undo::{FileUndo, UndoError};

    let repo = Repo::new("undo-redirected-move");
    let (tools, undo) = repo.with_undo().await;
    let session = SessionId::new();
    tools["repo.move-file"]
        .call(
            json!({"from":"src/lib.rs","to":"out/lib.rs"}),
            in_session(&session),
        )
        .await
        .unwrap();
    std::fs::rename(repo.0.join("out"), repo.0.join("original")).unwrap();
    std::fs::create_dir(repo.0.join("other")).unwrap();
    std::fs::copy(repo.0.join("original/lib.rs"), repo.0.join("other/lib.rs")).unwrap();
    link_dir(&repo, "other", "out");
    assert!(matches!(
        undo.undo_last(&session).await,
        Err(UndoError::Changed { .. })
    ));
    assert!(!repo.0.join("src/lib.rs").exists());
    assert!(repo.0.join("other/lib.rs").is_file());

    link_dir(&repo, ".git", "protected");
    assert!(undo.0.undo_path("protected/config").await.is_err());
    assert!(undo.0.undo_path("protected/missing/file").await.is_err());
}

#[tokio::test]
async fn late_refresh_cannot_adopt_another_sessions_edit() {
    use rah_api::undo::FileUndo;

    let repo = Repo::new("undo-interleaved");
    let (tools, undo) = repo.with_undo().await;
    let first = SessionId::new();
    let cx = in_session(&first);
    let call = cx.call.clone();
    tools["repo.create-file"]
        .call(json!({"path":"shared.txt","content":"first"}), cx)
        .await
        .unwrap();
    tools["repo.edit-files"]
        .call(
            json!({"edits":[{"path":"shared.txt","old":"first","new":"second"}]}),
            in_session(&SessionId::new()),
        )
        .await
        .unwrap();
    assert!(matches!(
        undo.begin_format(&call, "shared.txt", &repo.0.join("shared.txt"))
            .await,
        rah_api::undo::FormatClaim::Changed
    ));
    undo.refresh(&call).await;
    assert!(undo.undo_last(&first).await.is_err());
    assert_eq!(repo.read("shared.txt"), "second");
}

#[tokio::test]
async fn the_history_follows_a_formatter_that_rewrote_the_file() {
    use rah_api::undo::{FileUndo, UndoError};

    let repo = Repo::new("undo-refresh");
    let (tools, undo) = repo.with_undo().await;
    let session = SessionId::new();
    let edit = |old: &'static str, new: &'static str| {
        let tool = tools["repo.edit-files"].clone();
        let cx = in_session(&session);
        async move {
            let call = cx.call.clone();
            tool.call(
                json!({ "edits": [{ "path": "src/lib.rs", "old": old, "new": new }] }),
                cx,
            )
            .await
            .unwrap();
            call
        }
    };
    // A formatter rewrites the file after the tool, before the call ends.
    let call = edit("alpha", "gamma").await;
    let path = repo.0.join("src/lib.rs");
    let rah_api::undo::FormatClaim::Tracked(record) =
        undo.begin_format(&call, "src/lib.rs", &path).await
    else {
        panic!("the formatter must own the change");
    };
    let before = std::fs::read(&path).unwrap();
    let formatted = b"fn gamma() {}\n\nfn beta() {}\n";
    std::fs::write(&path, formatted).unwrap();
    record(&before, formatted.to_vec());
    undo.refresh(&call).await;
    undo.undo_last(&session).await.unwrap();
    assert_eq!(repo.read("src/lib.rs"), "fn alpha() {}\nfn beta() {}\n");

    // Without the refresh, the formatted file is a change by someone else.
    edit("beta", "delta").await;
    std::fs::write(repo.0.join("src/lib.rs"), "formatted").unwrap();
    assert!(matches!(
        undo.undo_last(&session).await,
        Err(UndoError::Changed { .. })
    ));
}

#[tokio::test]
async fn a_patch_can_be_undone_and_a_large_file_has_no_undo() {
    use rah_api::undo::FileUndo;

    let repo = Repo::new("undo-patch");
    git(&repo, &["add", "--", "src/lib.rs"]);
    let (tools, undo) = repo.with_undo().await;
    let session = SessionId::new();
    let patch = concat!(
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n",
        "-fn alpha() {}\n+fn omega() {}\n fn beta() {}\n",
        "--- /dev/null\n+++ b/added.txt\n@@ -0,0 +1 @@\n+added\n"
    );
    tools["repo.patch"]
        .call(json!({ "patch": patch }), in_session(&session))
        .await
        .unwrap();
    assert_eq!(repo.read("added.txt"), "added\n");
    assert_eq!(undo.changes(&session)[0].files, ["src/lib.rs", "added.txt"]);
    let report = undo.undo_last(&session).await.unwrap();
    assert_eq!(report.restored, ["src/lib.rs"]);
    assert_eq!(report.removed, ["added.txt"]);
    assert_eq!(repo.read("src/lib.rs"), "fn alpha() {}\nfn beta() {}\n");
    assert!(!repo.0.join("added.txt").exists());

    // Over `max_file_bytes`: the call works, without an undo.
    let config = RepoWriteConfig {
        root: Some(repo.0.clone()),
        max_file_bytes: Some(4),
        ..RepoWriteConfig::default()
    };
    let (tools, undo) = build(Arc::new(TestEnv(repo.0.clone())), config)
        .await
        .unwrap();
    let delete = tools
        .iter()
        .find(|tool| tool.definition().name.as_str() == "repo.delete-file")
        .unwrap();
    delete
        .call(json!({ "path": "crlf.txt" }), in_session(&session))
        .await
        .unwrap();
    assert!(!repo.0.join("crlf.txt").exists());
    assert!(undo.changes(&session).is_empty());
}

#[test]
fn patch_paths_lists_old_and_new_names_of_renames() {
    assert_eq!(
        patch_paths("1\t1\tsrc/a.rs\u{0}0\t0\t\u{0}old.txt\u{0}new.txt\u{0}-\t-\tbin.png\u{0}"),
        ["src/a.rs", "old.txt", "new.txt", "bin.png"]
    );
    assert!(patch_paths("").is_empty());
}

#[tokio::test]
async fn edit_groups_case_variants_by_the_resolved_file() {
    use rah_api::undo::FileUndo;
    let repo = Repo::new("edit-case");
    let (tools, undo) = repo.with_undo().await;
    let sid = SessionId::new();
    std::fs::write(repo.0.join("case.txt"), "one two").unwrap();
    let aliases = repo.0.join("CASE.txt").exists();
    if !aliases {
        std::fs::write(repo.0.join("CASE.txt"), "two").unwrap();
    }
    tools["repo.edit-files"]
        .call(
            json!({"edits":[
                {"path":"case.txt","old":"one","new":"1"},
                {"path":"CASE.txt","old":"two","new":"2"}
            ]}),
            in_session(&sid),
        )
        .await
        .unwrap();
    if aliases {
        assert_eq!(repo.read("case.txt"), "1 2");
        assert_eq!(undo.changes(&sid)[0].files.len(), 1);
    } else {
        assert_eq!(repo.read("case.txt"), "1 two");
        assert_eq!(repo.read("CASE.txt"), "2");
    }
    undo.undo_last(&sid).await.unwrap();
    assert_eq!(repo.read("case.txt"), "one two");
}

#[cfg(unix)]
#[tokio::test]
async fn edits_and_undo_preserve_unix_access_bits() {
    use rah_api::undo::FileUndo;
    use std::os::unix::fs::PermissionsExt;
    let repo = Repo::new("edit-mode");
    let (tools, undo) = repo.with_undo().await;
    let sid = SessionId::new();
    let path = repo.0.join("script");
    let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    for expected in [0o755, 0o600] {
        std::fs::write(&path, "original").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(expected)).unwrap();
        tools["repo.edit-files"]
            .call(
                json!({"edits":[{"path":"script","old":"original","new":"changed"}]}),
                in_session(&sid),
            )
            .await
            .unwrap();
        assert_eq!(mode(), expected);
        undo.undo_last(&sid).await.unwrap();
        assert_eq!(mode(), expected);
        tools["repo.delete-file"]
            .call(json!({"path":"script"}), in_session(&sid))
            .await
            .unwrap();
        undo.undo_last(&sid).await.unwrap();
        assert_eq!(mode(), expected);
        assert_eq!(repo.read("script"), "original");
    }
}

#[tokio::test]
async fn acknowledging_a_reserved_batch_keeps_notes_from_later_undos() {
    use rah_api::undo::FileUndo;
    let repo = Repo::new("notes-batch");
    let (tools, undo) = repo.with_undo().await;
    let session = SessionId::new();
    let turn = rah_protocol::RequestId::new();
    let change = async |path: &str| {
        tools["repo.create-file"]
            .call(json!({"path":path,"content":"a"}), in_session(&session))
            .await
            .unwrap();
        undo.undo_last(&session).await.unwrap();
    };
    change("first.txt").await;
    assert!(undo.reserve_notes(&session, &turn, &[])[0].contains("first.txt"));
    change("second.txt").await;
    undo.acknowledge_notes(&session, &turn);
    let notes = undo.reserve_notes(&session, &rah_protocol::RequestId::new(), &[]);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("second.txt"));
}

#[cfg(unix)]
#[tokio::test]
async fn undo_respects_a_later_permission_change() {
    use rah_api::undo::{FileUndo, UndoError};
    use std::os::unix::fs::PermissionsExt;
    let repo = Repo::new("undo-chmod");
    let path = repo.0.join("crlf.txt");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (tools, undo) = repo.with_undo().await;
    let sid = SessionId::new();
    tools["repo.edit-files"]
        .call(
            json!({"edits":[{"path":"crlf.txt","old":"one","new":"changed"}]}),
            in_session(&sid),
        )
        .await
        .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        undo.undo_last(&sid).await,
        Err(UndoError::Changed { .. })
    ));
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
