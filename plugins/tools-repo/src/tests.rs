//! Runs real Git in temporary repositories through a minimal test sandbox.

use std::{
    path::Path,
    process::Stdio,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use rah_api::{
    CancellationToken,
    sandbox::{ExecError, ExecOutput, ProgramSpec},
};
use rah_protocol::SessionId;

use super::*;

/// Runs specs with `tokio::process` in `root`, with a cleared environment.
struct TestEnv {
    root: PathBuf,
    runs: AtomicUsize,
    last_env: Mutex<BTreeMap<String, String>>,
}

#[async_trait]
impl ExecEnv for TestEnv {
    async fn run(
        &self,
        spec: ProgramSpec,
        _cancel: CancellationToken,
    ) -> Result<ExecOutput, ExecError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        *self.last_env.lock().unwrap() = spec.env.clone();
        let cwd = spec
            .cwd
            .map(|cwd| self.root.join(cwd))
            .unwrap_or_else(|| self.root.clone());
        let mut command = tokio::process::Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(cwd)
            .env_clear()
            .envs(inherited())
            .envs(&spec.env)
            .stdin(Stdio::null());
        let output = command.output().await.map_err(|error| ExecError::Spawn {
            program: spec.program.clone(),
            message: error.to_string(),
        })?;
        let mut stdout = output.stdout;
        let termination = (stdout.len() > spec.limits.stdout_bytes).then(|| {
            stdout.truncate(spec.limits.stdout_bytes);
            rah_api::sandbox::Termination::OutputLimit
        });
        Ok(ExecOutput {
            stdout,
            stderr: output.stderr,
            exit_code: if termination.is_some() {
                None
            } else {
                output.status.code()
            },
            termination,
        })
    }
}

fn inherited() -> Vec<(String, String)> {
    ["PATH", "PATHEXT", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"]
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), std::env::var(name).ok()?)))
        .collect()
}

struct Repo(PathBuf);

impl Repo {
    /// A repository on branch `main` with `README.md` and `src/lib.rs`
    /// committed, then: `src/lib.rs` modified, `docs/new.md` staged and
    /// `notes.txt` untracked.
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("rah-tools-repo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("src")).unwrap();
        std::fs::create_dir_all(path.join("docs")).unwrap();
        let repo = Self(std::fs::canonicalize(path).unwrap());
        repo.write("README.md", "# Fixture\nplugin kernel\n");
        repo.write("src/lib.rs", "fn alpha() {}\n");
        repo.git(&["init", "--quiet", "--initial-branch=main"]);
        repo.git(&["add", "."]);
        repo.git(&["commit", "--quiet", "-m", "fixture"]);
        repo.write("src/lib.rs", "fn alpha() {}\nfn beta() {}\n");
        repo.write("docs/new.md", "staged text\n");
        repo.git(&["add", "docs/new.md"]);
        repo.write("notes.txt", "untracked\n");
        repo
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.0.join(path), text).unwrap();
    }

    fn git(&self, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=RAH Test",
                "-c",
                "user.email=rah@example.invalid",
            ])
            .args(args)
            .current_dir(&self.0)
            .envs(git::hardened_env())
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn tools(&self, config: Value) -> (Arc<TestEnv>, BTreeMap<String, Arc<dyn Tool>>) {
        let env = Arc::new(TestEnv {
            root: self.0.clone(),
            runs: AtomicUsize::new(0),
            last_env: Mutex::new(BTreeMap::new()),
        });
        let tools = repo_tools(env.clone(), serde_json::from_value(config).unwrap())
            .unwrap()
            .into_iter()
            .map(|tool| (tool.definition().name.to_string(), tool))
            .collect();
        (env, tools)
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

async fn call(
    tools: &BTreeMap<String, Arc<dyn Tool>>,
    name: &str,
    input: Value,
) -> Result<Value, ToolError> {
    let output = tools[name].call(input, cx()).await?;
    assert!(!output.is_error);
    Ok(match output.content.into_iter().next().unwrap() {
        ToolContent::Json(value) => value,
        ToolContent::Text(text) => Value::String(text),
        other => panic!("unexpected content: {other:?}"),
    })
}

#[tokio::test]
async fn status_reports_branch_and_changed_paths() {
    let repo = Repo::new("status");
    let (env, tools) = repo.tools(json!({}));
    let status = call(&tools, "repo.status", json!({})).await.unwrap();
    assert!(
        status["branch"].as_str().unwrap().starts_with("main"),
        "{status}"
    );
    let entries = status["entries"].as_array().unwrap();
    let find = |path: &str| entries.iter().find(|e| e["path"] == path).cloned();
    assert_eq!(find("src/lib.rs").unwrap()["worktree"], "M");
    assert_eq!(find("docs/new.md").unwrap()["index"], "A");
    assert_eq!(find("notes.txt").unwrap()["index"], "?");
    assert_eq!(status["truncated"], false);
    let hardened = env.last_env.lock().unwrap().clone();
    assert_eq!(hardened["GIT_LITERAL_PATHSPECS"], "1");
    assert_eq!(hardened["GIT_CONFIG_NOSYSTEM"], "1");
}

#[tokio::test]
async fn diff_shows_unstaged_staged_and_per_path_changes() {
    let repo = Repo::new("diff");
    let (_, tools) = repo.tools(json!({}));
    let unstaged = call(&tools, "repo.diff", json!({})).await.unwrap();
    assert!(
        unstaged.as_str().unwrap().contains("+fn beta() {}"),
        "{unstaged}"
    );
    assert!(!unstaged.as_str().unwrap().contains("staged text"));
    let staged = call(&tools, "repo.diff", json!({ "staged": true }))
        .await
        .unwrap();
    assert!(
        staged.as_str().unwrap().contains("+staged text"),
        "{staged}"
    );
    let none = call(&tools, "repo.diff", json!({ "path": "README.md" }))
        .await
        .unwrap();
    assert_eq!(none, "no differences");

    let (_, tools) = repo.tools(json!({ "max_output_bytes": 40 }));
    let truncated = call(&tools, "repo.diff", json!({})).await.unwrap();
    assert!(
        truncated.as_str().unwrap().ends_with("[diff truncated]"),
        "{truncated}"
    );
}

#[tokio::test]
async fn list_shows_tracked_direct_children_with_literal_paths() {
    let repo = Repo::new("list");
    let (_, tools) = repo.tools(json!({}));
    let root = call(&tools, "repo.list", json!({})).await.unwrap();
    assert_eq!(
        root["entries"],
        json!([
            { "name": "README.md", "kind": "file" },
            { "name": "docs", "kind": "dir" },
            { "name": "src", "kind": "dir" }
        ])
    );
    let src = call(&tools, "repo.list", json!({ "path": "src" }))
        .await
        .unwrap();
    assert_eq!(
        src["entries"],
        json!([{ "name": "lib.rs", "kind": "file" }])
    );
    // Pathspecs are literal: `s*` is not a glob for `src`.
    for path in ["missing", "s*"] {
        assert!(matches!(
            call(&tools, "repo.list", json!({ "path": path })).await,
            Err(ToolError::InvalidInput(_))
        ));
    }
    let (_, tools) = repo.tools(json!({ "max_results": 1 }));
    let limited = call(&tools, "repo.list", json!({})).await.unwrap();
    assert_eq!(limited["entries"].as_array().unwrap().len(), 1);
    assert_eq!(limited["truncated"], true);
}

#[tokio::test]
async fn list_shows_a_tree_up_to_depth_in_one_call() {
    let repo = Repo::new("list-depth");
    std::fs::create_dir_all(repo.0.join("src/a/b")).unwrap();
    repo.write("src/a/b/deep.rs", "\n");
    repo.git(&["add", "src/a/b/deep.rs"]);
    let (_, tools) = repo.tools(json!({}));
    let tree = call(&tools, "repo.list", json!({ "depth": 2 }))
        .await
        .unwrap();
    assert_eq!(
        tree["entries"],
        json!([
            { "name": "README.md", "kind": "file" },
            { "name": "docs", "kind": "dir" },
            { "name": "docs/new.md", "kind": "file" },
            { "name": "src", "kind": "dir" },
            { "name": "src/a", "kind": "dir" },
            { "name": "src/lib.rs", "kind": "file" }
        ])
    );
    let below = call(&tools, "repo.list", json!({ "path": "src", "depth": 16 }))
        .await
        .unwrap();
    assert_eq!(
        below["entries"],
        json!([
            { "name": "a", "kind": "dir" },
            { "name": "a/b", "kind": "dir" },
            { "name": "a/b/deep.rs", "kind": "file" },
            { "name": "lib.rs", "kind": "file" }
        ])
    );
    for depth in [0, 17] {
        assert!(matches!(
            call(&tools, "repo.list", json!({ "depth": depth })).await,
            Err(ToolError::InvalidInput(_))
        ));
    }
}

#[tokio::test]
async fn diff_ranges_use_diff_line_numbers_and_validate_before_running_git() {
    let repo = Repo::new("diff-range");
    let (env, tools) = repo.tools(json!({}));
    for args in [json!({"start_line":0}), json!({"line_count":-1})] {
        assert!(matches!(
            call(&tools, "repo.diff", args).await,
            Err(ToolError::InvalidInput(_))
        ));
    }
    assert_eq!(env.runs.load(Ordering::SeqCst), 0);
    for staged in [true, false] {
        let full = call(&tools, "repo.diff", json!({"staged":staged}))
            .await
            .unwrap();
        let partial = call(
            &tools,
            "repo.diff",
            json!({"staged":staged,"start_line":2,"line_count":3}),
        )
        .await
        .unwrap();
        let expected: String = full
            .as_str()
            .unwrap()
            .split_inclusive('\n')
            .skip(1)
            .take(3)
            .collect();
        assert_eq!(partial, expected);
    }
}

#[tokio::test]
async fn search_marks_clipped_lines_independently_of_result_count() {
    let repo = Repo::new("long-hit");
    repo.write(
        "src/lib.rs",
        &format!("{}LONG_PIN=VIOLET-951\n", "樹".repeat(774)),
    );
    let (_, tools) = repo.tools(json!({}));
    let result = call(
        &tools,
        "repo.search",
        json!({"mode":"text","query":"LONG_PIN"}),
    )
    .await
    .unwrap();
    assert_eq!(result["truncated"], false);
    let hit = &result["matches"][0];
    assert_eq!(hit["line"], 1);
    assert_eq!(hit["text_truncated"], true);
    let text = hit["text"].as_str().unwrap();
    assert!(text.starts_with('…') && text.ends_with("LONG_PIN=VIOLET-951"));
    assert!(text.chars().count() <= 302);
}

#[tokio::test]
async fn search_finds_paths_and_literal_text() {
    let repo = Repo::new("search");
    let (_, tools) = repo.tools(json!({}));
    let paths = call(
        &tools,
        "repo.search",
        json!({ "mode": "path", "query": "LIB" }),
    )
    .await
    .unwrap();
    assert_eq!(paths["paths"], json!(["src/lib.rs"]));
    let text = call(
        &tools,
        "repo.search",
        json!({ "mode": "text", "query": "beta()" }),
    )
    .await
    .unwrap();
    assert_eq!(
        text["matches"],
        json!([{ "path": "src/lib.rs", "line": 2, "text": "fn beta() {}" }])
    );
    // A query that looks like an option is searched literally.
    let none = call(
        &tools,
        "repo.search",
        json!({ "mode": "text", "query": "--version" }),
    )
    .await
    .unwrap();
    assert_eq!(none["matches"], json!([]));
    let scoped = call(
        &tools,
        "repo.search",
        json!({ "mode": "text", "query": "kernel", "path_prefix": "src" }),
    )
    .await
    .unwrap();
    assert_eq!(scoped["matches"], json!([]));
}

#[tokio::test]
async fn discovery_filters_tracked_artifacts_before_output_limits() {
    let repo = Repo::new("discovery");
    for path in [
        "AAA.DLL",
        "aaa.exe",
        ".venv/fake.py",
        "src/VENV/site-packages/fake.py",
        "src/node_modules/fake.js",
        "src/target/generated.rs",
        "src/scripts[1]/app.PY",
        "src/scripts[1]/nested/types.pyi",
        "src/scripts[1]/notes.txt",
        "src/scripts1/other.py",
    ] {
        std::fs::create_dir_all(repo.0.join(path).parent().unwrap()).unwrap();
        let content = if path.starts_with('a') || path.starts_with('A') {
            "review marker\n".repeat(140)
        } else {
            "review marker\n".into()
        };
        repo.write(path, &content);
    }
    repo.git(&["add", "."]);
    let (_, tools) = repo.tools(json!({ "max_output_bytes": 512 }));
    let listed = call(&tools, "repo.list", json!({ "depth": 5 }))
        .await
        .unwrap();
    let entries = listed["entries"].as_array().unwrap();
    for name in [
        ".venv",
        "AAA.DLL",
        "aaa.exe",
        "src/VENV",
        "src/node_modules",
        "src/target",
    ] {
        assert!(
            !entries.iter().any(|entry| entry["name"] == name),
            "{listed}"
        );
    }
    assert!(
        entries
            .iter()
            .any(|entry| entry["name"] == "src/scripts[1]/app.PY")
    );
    assert_eq!(listed["truncated"], false);

    for mode in ["path", "text"] {
        let query = if mode == "path" {
            "src"
        } else {
            "review marker"
        };
        let result = call(
            &tools,
            "repo.search",
            json!({ "mode": mode, "query": query, "path_prefix": "src/scripts[1]", "extensions": ["py", "pyi"] }),
        )
        .await
        .unwrap();
        let paths = if mode == "path" {
            result["paths"]
                .as_array()
                .unwrap()
                .iter()
                .collect::<Vec<_>>()
        } else {
            result["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| &m["path"])
                .collect()
        };
        assert_eq!(
            paths,
            [
                &json!("src/scripts[1]/app.PY"),
                &json!("src/scripts[1]/nested/types.pyi")
            ]
        );
        assert_eq!(result["truncated"], false);
    }
    let result = call(
        &tools,
        "repo.search",
        json!({ "mode": "text", "query": "review marker" }),
    )
    .await
    .unwrap();
    assert_eq!(result["matches"].as_array().unwrap().len(), 4, "{result}");
    assert_eq!(result["truncated"], false);

    let binaries = call(
        &tools,
        "repo.search",
        json!({ "mode": "path", "query": "aaa" }),
    )
    .await
    .unwrap();
    assert_eq!(binaries["paths"], json!([]));
    let binaries = call(
        &tools,
        "repo.search",
        json!({ "mode": "path", "query": "aaa", "include_excluded": true, "extensions": ["exe"] }),
    )
    .await
    .unwrap();
    assert_eq!(binaries["paths"], json!(["aaa.exe"]));

    let hidden = call(&tools, "repo.list", json!({ "path": "src/VENV" }))
        .await
        .unwrap();
    assert_eq!(hidden["entries"], json!([]));
    let included = call(
        &tools,
        "repo.list",
        json!({ "path": "src/VENV", "depth": 2, "include_excluded": true, "extensions": ["py"] }),
    )
    .await
    .unwrap();
    assert_eq!(
        included["entries"],
        json!([
            { "name": "site-packages", "kind": "dir" },
            { "name": "site-packages/fake.py", "kind": "file" }
        ])
    );
    let listed = call(
        &tools,
        "repo.list",
        json!({ "path": "docs", "extensions": ["rs"] }),
    )
    .await
    .unwrap();
    assert_eq!(listed["entries"], json!([]));
}

#[tokio::test]
async fn discovery_combines_a_long_directory_scope_with_extension_filters() {
    let repo = Repo::new("scoped-discovery");
    let scope = "plugins/tools-repo";
    for file in ["src/mod.rs", "node_modules/generated.rs"] {
        let path = format!("{scope}/{file}");
        std::fs::create_dir_all(repo.0.join(&path).parent().unwrap()).unwrap();
        repo.write(&path, "fixture");
    }
    repo.git(&["add", "plugins"]);
    let (_, tools) = repo.tools(json!({}));

    let listed = call(
        &tools,
        "repo.list",
        json!({ "path": scope, "depth": 2, "extensions": ["rs"] }),
    )
    .await
    .unwrap();
    assert_eq!(
        listed["entries"],
        json!([{ "name": "src", "kind": "dir" }, { "name": "src/mod.rs", "kind": "file" }])
    );
    let searched = call(
        &tools,
        "repo.search",
        json!({ "mode": "path", "path_prefix": scope, "query": ".rs", "extensions": ["rs"] }),
    )
    .await
    .unwrap();
    assert_eq!(searched["paths"], json!(["plugins/tools-repo/src/mod.rs"]));
}

#[tokio::test]
async fn discovery_filters_multiple_ecosystems_and_honors_repository_attributes() {
    let repo = Repo::new("polyglot-discovery");
    let source = [
        "polyglot/Makefile",
        "polyglot/bin/setup",
        "polyglot/build/rules.ninja",
        "polyglot/dist/template.html",
        "polyglot/vendor/owned.c",
        "polyglot/go.mod",
        "polyglot/app.go",
        "polyglot/app.rb",
        "polyglot/App.cs",
        "polyglot/App.kt",
        "polyglot/app.ts",
        "polyglot/main.swift",
        "polyglot/main.ml",
        "polyglot/Main.hs",
        "polyglot/lib.ex",
        "polyglot/src/owned.generated.go",
    ];
    let excluded = [
        "polyglot/.next/server/app.js",
        "polyglot/.yarn/cache/tracked.txt",
        "polyglot/cmake-build-release/model.c",
        "polyglot/CMakeCache.txt",
        "polyglot/obj/Debug/net8.0/App.AssemblyInfo.cs",
        "polyglot/bin/Release/net8.0/App.dll",
        "polyglot/.build/debug/code.swift",
        "polyglot/vendor/composer/autoload.php",
        "polyglot/vendor/bundle/ruby/dependency.rb",
        "polyglot/dist/app.JS.MAP",
        "polyglot/out/libwidget.so.2",
        "polyglot/out/App.class",
        "polyglot/out/app.beam",
        "polyglot/out/Main.hi",
        "polyglot/out/main.cmx",
        "polyglot/out/libfoo.rlib",
        "polyglot/custom-output/protocol.generated.go",
        "polyglot/copied/external.c",
        "polyglot/codegen/output.ts",
        "polyglot/copied/also-external.go",
    ];
    for path in source.into_iter().chain(excluded) {
        std::fs::create_dir_all(repo.0.join(path).parent().unwrap()).unwrap();
        repo.write(path, "polyglot-smoke\n");
    }
    repo.write(
        ".gitattributes",
        "polyglot/custom-output/** linguist-generated\n\
         polyglot/copied/** linguist-vendored=true\n\
         polyglot/codegen/** linguist-generated=true\n\
         polyglot/copied/external.c linguist-vendored\n\
         polyglot/src/owned.generated.go linguist-generated=false\n",
    );
    repo.git(&["add", ".gitattributes", "polyglot"]);
    let (_, tools) = repo.tools(json!({ "max_output_bytes": 1024 }));
    let listed = call(
        &tools,
        "repo.list",
        json!({ "path": "polyglot", "depth": 8 }),
    )
    .await
    .unwrap();
    let files = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "file")
        .map(|entry| entry["name"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    let expected = source
        .iter()
        .map(|path| path.strip_prefix("polyglot/").unwrap())
        .collect();
    assert_eq!(files, expected, "{listed}");
    assert_eq!(listed["truncated"], false);

    let text = call(
        &tools,
        "repo.search",
        json!({ "mode": "text", "query": "polyglot-smoke", "path_prefix": "polyglot" }),
    )
    .await
    .unwrap();
    let hits = text["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(hits, source.into_iter().collect(), "{text}");
    assert_eq!(text["truncated"], false);

    let go = call(
        &tools,
        "repo.search",
        json!({ "mode": "path", "query": "polyglot", "extensions": ["go"], "include_excluded": true }),
    )
    .await
    .unwrap();
    assert_eq!(
        go["paths"],
        json!([
            "polyglot/app.go",
            "polyglot/copied/also-external.go",
            "polyglot/custom-output/protocol.generated.go",
            "polyglot/src/owned.generated.go"
        ])
    );
}

#[tokio::test]
async fn configured_discovery_exclusions_can_be_replaced() {
    let repo = Repo::new("custom-discovery");
    std::fs::create_dir_all(repo.0.join("cache[old]")).unwrap();
    repo.write("cache[old]/index.rs", "fixture");
    repo.write("example.exe", "fixture");
    repo.write("generated.DATA", "fixture");
    repo.git(&["add", "."]);
    let (_, tools) =
        repo.tools(json!({ "skip_dirs": ["cache[old]"], "skip_extensions": ["data"] }));
    let result = call(
        &tools,
        "repo.search",
        json!({ "mode": "path", "query": "." }),
    )
    .await
    .unwrap();
    assert_eq!(
        result["paths"],
        json!([
            "README.md",
            "docs/new.md",
            "example.exe",
            "notes.txt",
            "src/lib.rs"
        ])
    );

    let plugin = RepoToolsPlugin::new("tools-repo");
    assert!(
        plugin
            .check_config(&json!({ "skip_extensions": ["src/rs"] }))
            .is_err()
    );
    assert!(
        plugin
            .check_config(&json!({ "skip_dirs": ["nested/cache"] }))
            .is_err()
    );
}

#[tokio::test]
async fn unsafe_input_is_rejected_before_git_runs() {
    let repo = Repo::new("unsafe");
    let (env, tools) = repo.tools(json!({}));
    for path in [
        "../x",
        "/etc",
        "a\\b",
        ".git/config",
        "src/.GIT",
        "-p",
        "a//b",
        "a/",
        "./a",
        "C:x",
        "",
    ] {
        for (tool, input) in [
            ("repo.list", json!({ "path": path })),
            ("repo.diff", json!({ "path": path })),
            (
                "repo.search",
                json!({ "mode": "path", "query": "x", "path_prefix": path }),
            ),
        ] {
            assert!(
                matches!(
                    call(&tools, tool, input).await,
                    Err(ToolError::InvalidInput(_))
                ),
                "{tool} {path}"
            );
        }
    }
    for input in [
        json!({ "mode": "text", "query": "" }),
        json!({ "mode": "text", "query": "a\nb" }),
        json!({ "mode": "regex", "query": "a" }),
        json!({ "mode": "text", "query": "a", "extra": 1 }),
        json!({ "mode": "text", "query": "a", "extensions": ["*.rs"] }),
    ] {
        assert!(call(&tools, "repo.search", input).await.is_err());
    }
    assert!(
        call(&tools, "repo.status", json!({ "x": 1 }))
            .await
            .is_err()
    );
    assert_eq!(env.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn directories_below_the_top_level_or_outside_a_repository_are_refused() {
    let repo = Repo::new("toplevel");
    let (_, tools) = repo.tools(json!({ "cwd": "src" }));
    let error = call(&tools, "repo.status", json!({})).await.unwrap_err();
    assert!(error.to_string().contains("not the top level"), "{error}");

    let plain = std::env::temp_dir().join(format!("rah-tools-repo-plain-{}", std::process::id()));
    std::fs::create_dir_all(&plain).unwrap();
    let not_repo = Repo(std::fs::canonicalize(&plain).unwrap());
    let (_, tools) = not_repo.tools(json!({}));
    assert!(matches!(
        call(&tools, "repo.list", json!({})).await,
        Err(ToolError::Execution(_))
    ));
}

#[test]
fn definitions_are_read_only_and_closed() {
    let env: Arc<dyn ExecEnv> = Arc::new(TestEnv {
        root: Path::new(".").to_path_buf(),
        runs: AtomicUsize::new(0),
        last_env: Mutex::new(BTreeMap::new()),
    });
    let tools = repo_tools(env.clone(), RepoConfig::default()).unwrap();
    let names: Vec<String> = tools
        .iter()
        .map(|t| t.definition().name.to_string())
        .collect();
    assert_eq!(
        names,
        ["repo.status", "repo.diff", "repo.list", "repo.search"]
    );
    for tool in &tools {
        let definition = tool.definition();
        assert_eq!(definition.permission, PermissionLevel::Read);
        assert_eq!(definition.input_schema["additionalProperties"], false);
    }
    let zero: RepoConfig = serde_json::from_value(json!({ "max_results": 0 })).unwrap();
    assert!(repo_tools(env, zero).is_err());
}
