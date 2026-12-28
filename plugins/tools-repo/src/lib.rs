//! `tools-repo`: read-only Git repository tools.
//!
//! - `repo.status`: branch line and changed paths (`git status`).
//! - `repo.diff`: worktree-versus-index diff, or index-versus-HEAD with
//!   `staged`, optionally for one path.
//! - `repo.list`: tracked children of the root or a subdirectory, `depth`
//!   levels deep (default 1, at most 16), so one call can show a tree.
//! - `repo.search`: tracked paths containing `query` (`mode = "path"`), or
//!   tracked lines containing it literally (`mode = "text"`).
//!
//! Git runs through the `sandbox` service with a hardened environment (no
//! system or global configuration, no fsmonitor, no optional locks, literal
//! pathspecs). Every call first checks that the configured directory is the
//! top level of a work tree. Model-supplied paths must be safe
//! repository-relative paths. The tools declare `read` permission. Git still
//! honors the repository's own `.git/config` (for example filter drivers), so
//! the tools are only as inert as the configured repository.
//!
//! Configuration (all optional): `{ "cwd": "<dir relative to the sandbox
//! root>", "git": "git", "timeout_ms": 15000, "max_output_bytes": 1048576,
//! "max_results": 500 }`. `skip_dirs` and `skip_extensions` can replace
//! the default discovery exclusions.

mod discovery;
mod git;

use std::{
    borrow::Cow, collections::BTreeMap, num::NonZeroUsize, path::PathBuf, sync::Arc, time::Duration,
};

use rah_api::{
    Plugin, PluginError, PluginId, PluginManifest, Scope, async_trait,
    sandbox::{ExecEnv, SANDBOX},
    tools::{TOOLS_SERVICE, Tool, ToolContext, ToolError, provide_tools},
};
use rah_protocol::{PermissionLevel, ToolContent, ToolDefinition, ToolName, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    discovery::{Discovery, extensions_schema, include_excluded_schema},
    git::Git,
};

/// Longest accepted repository-relative path or search query, in bytes.
pub const MAX_PATH_BYTES: usize = 1024;

pub struct RepoToolsPlugin {
    manifest: PluginManifest,
}

impl RepoToolsPlugin {
    pub fn new(id: impl Into<PluginId>) -> Self {
        Self {
            manifest: PluginManifest::new(id, env!("CARGO_PKG_VERSION"))
                .provides([TOOLS_SERVICE])
                .requires(["sandbox"]),
        }
    }
}

/// The plugin configuration.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    pub cwd: Option<PathBuf>,
    pub git: Option<String>,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub max_results: Option<usize>,
    pub skip_dirs: Option<Vec<String>>,
    pub skip_extensions: Option<Vec<String>>,
}

#[async_trait]
impl Plugin for RepoToolsPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn check_config(&self, config: &serde_json::Value) -> Result<(), PluginError> {
        let config: RepoConfig = rah_api::config::parse(config)?;
        Discovery::new(
            config.skip_dirs.as_deref(),
            config.skip_extensions.as_deref(),
        )?;
        Ok(())
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let config: RepoConfig = rah_api::config::parse(scope.config())?;
        let sandbox = scope.inject(SANDBOX)?;
        provide_tools(scope, repo_tools(sandbox, config)?)?;
        Ok(())
    }
}

/// Builds the four tools over one sandbox.
pub fn repo_tools(
    sandbox: Arc<dyn ExecEnv>,
    config: RepoConfig,
) -> Result<Vec<Arc<dyn Tool>>, String> {
    let timeout_ms = config.timeout_ms.unwrap_or(15_000);
    let max_output_bytes = config.max_output_bytes.unwrap_or(1024 * 1024);
    let max_results = config.max_results.unwrap_or(500);
    if timeout_ms == 0 || max_output_bytes == 0 || max_results == 0 {
        return Err("timeout_ms, max_output_bytes and max_results must be positive".into());
    }
    let discovery = Arc::new(Discovery::new(
        config.skip_dirs.as_deref(),
        config.skip_extensions.as_deref(),
    )?);
    let git = Arc::new(Git {
        sandbox,
        program: config.git.unwrap_or_else(|| "git".to_owned()),
        cwd: config.cwd,
        timeout: Duration::from_millis(timeout_ms),
        max_output_bytes,
    });
    Ok(vec![
        Arc::new(RepoStatus(git.clone())),
        Arc::new(RepoDiff(git.clone())),
        Arc::new(RepoList(git.clone(), max_results, discovery.clone())),
        Arc::new(RepoSearch(git, max_results, discovery)),
    ])
}

fn definition(name: &str, description: &str, input_schema: Value) -> ToolDefinition {
    ToolDefinition {
        name: ToolName::new(name),
        description: description.into(),
        input_schema,
        permission: PermissionLevel::Read,
    }
}

fn path_schema(description: &str) -> Value {
    json!({
        "type": "string",
        "description": description,
        "minLength": 1,
        "maxLength": MAX_PATH_BYTES
    })
}

fn json_output(value: Value) -> ToolOutput {
    ToolOutput {
        content: vec![ToolContent::Json(value)],
        is_error: false,
    }
}

fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, ToolError> {
    serde_json::from_value(input).map_err(|error| ToolError::InvalidInput(error.to_string()))
}

/// Accepts `a/b/c`: nonempty components separated by `/`, without `.`,
/// `..`, `.git`, backslashes, colons, NUL, a leading `-` or a trailing `/`.
pub fn validate_repo_path(path: &str) -> Result<(), ToolError> {
    let valid = !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && !path.starts_with('-')
        && !path.contains(['\\', ':', '\0'])
        && path.split('/').all(|component| {
            !component.is_empty()
                && component != "."
                && component != ".."
                && !component.eq_ignore_ascii_case(".git")
        });
    if valid {
        Ok(())
    } else {
        Err(ToolError::InvalidInput(format!(
            "`{path}` is not a safe repository-relative path (use `a/b`, no `.`, `..`, `.git`, \
             backslashes, colons or a leading `-`)"
        )))
    }
}

fn split_nul(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes
        .split(|b| *b == 0)
        .filter(|record| !record.is_empty())
        .map(|record| String::from_utf8_lossy(record).into_owned())
}

/// Tracked file paths matching the discovery pathspecs.
async fn tracked_files(
    git: &Git,
    pathspecs: &[String],
    has_directory_scope: bool,
    cx: &ToolContext,
) -> Result<(Vec<String>, bool), ToolError> {
    let mut args = vec!["ls-files", "-z", "--full-name", "--"];
    args.extend(pathspecs.iter().map(String::as_str));
    if has_directory_scope
        && pathspecs
            .iter()
            .any(|spec| spec.starts_with(":(top,exclude,"))
    {
        // A scoped positive pathspec can make ls-files prune the index before
        // evaluating exclusions. A positive glob with no fixed prefix prevents
        // that optimization, and Git paths cannot have "." as a filename.
        args.push(":(top,glob)**/[.]");
    }
    let output = git.run_discovery(&args, &[0], cx.cancel.clone()).await?;
    let end = if output.truncated {
        output
            .stdout
            .iter()
            .rposition(|&b| b == 0)
            .map_or(0, |i| i + 1)
    } else {
        output.stdout.len()
    };
    let files = split_nul(&output.stdout[..end]).collect();
    Ok((files, output.truncated))
}

pub struct RepoStatus(Arc<Git>);

#[async_trait]
impl Tool for RepoStatus {
    fn definition(&self) -> ToolDefinition {
        definition(
            "repo.status",
            "Reports the current branch and the changed, staged and untracked paths of the \
             repository. Pass {}.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        )
    }

    async fn call(&self, input: Value, cx: ToolContext) -> Result<ToolOutput, ToolError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {}
        let Input {} = parse(input)?;
        self.0.ensure_top_level(cx.cancel.clone()).await?;
        let args = [
            "status",
            "--porcelain=v1",
            "-z",
            "--branch",
            "--untracked-files=normal",
            "--ignored=no",
            "--no-renames",
            "--ignore-submodules=all",
        ];
        let output = self.0.run(&args, &[0], cx.cancel).await?;
        let mut branch = None;
        let mut entries = Vec::new();
        for record in split_nul(&output.stdout) {
            if let Some(line) = record.strip_prefix("## ") {
                branch = Some(line.to_owned());
            } else if record.len() > 3 && record.is_char_boundary(3) {
                let (codes, path) = record.split_at(3);
                let mut codes = codes.chars();
                entries.push(json!({
                    "index": codes.next().map(String::from),
                    "worktree": codes.next().map(String::from),
                    "path": path,
                }));
            }
        }
        Ok(json_output(json!({
            "branch": branch,
            "entries": entries,
            "truncated": output.truncated,
        })))
    }
}

pub struct RepoDiff(Arc<Git>);

#[async_trait]
impl Tool for RepoDiff {
    fn definition(&self) -> ToolDefinition {
        definition(
            "repo.diff",
            "Shows the unstaged diff (worktree versus index), or with {\"staged\": true} the \
             staged diff (index versus HEAD). Optionally limited to one repository-relative \
             `path`. Prefer a specific path for a single file. Use line ranges to inspect large diffs.",
            json!({
                "type": "object",
                "properties": {
                    "staged": { "type": "boolean" },
                    "path": path_schema("Optional file or directory, relative to the repository, using `/`."),
                    "start_line": { "type": "integer", "minimum": 1, "description": "First line in the diff output (default 1)." },
                    "line_count": { "type": "integer", "minimum": 1, "description": "Number of diff lines to read." }
                },
                "additionalProperties": false
            }),
        )
    }

    async fn call(&self, input: Value, cx: ToolContext) -> Result<ToolOutput, ToolError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            #[serde(default)]
            staged: bool,
            path: Option<String>,
            start_line: Option<NonZeroUsize>,
            line_count: Option<NonZeroUsize>,
        }
        let input: Input = parse(input)?;
        if let Some(path) = &input.path {
            validate_repo_path(path)?;
        }
        self.0.ensure_top_level(cx.cancel.clone()).await?;
        let mut args = vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
        if input.staged {
            args.push("--cached");
        }
        if let Some(path) = &input.path {
            args.extend(["--", path.as_str()]);
        }
        let output = self.0.run(&args, &[0], cx.cancel).await?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        if text.is_empty() {
            text = "no differences".into();
        } else {
            text = rah_api::tools::text::select_lines(text, input.start_line, input.line_count);
            if output.truncated {
                text.push_str("\n[diff truncated]");
            }
        }
        Ok(ToolOutput {
            content: vec![ToolContent::Text(text)],
            is_error: false,
        })
    }
}

/// The deepest `repo.list` listing.
const MAX_LIST_DEPTH: usize = 16;

pub struct RepoList(Arc<Git>, usize, Arc<Discovery>);

#[async_trait]
impl Tool for RepoList {
    fn definition(&self) -> ToolDefinition {
        definition(
            "repo.list",
            "Lists the tracked files and directories of the repository root, or of a \
             subdirectory such as {\"path\": \"crates\"}. Pass {} for the root. `depth` \
             lists that many levels at once (default 1, at most 16), so one call with \
             {\"depth\": 4} shows the project structure; entry names are paths relative \
             to `path`. Use for codebase review. Common dependencies, generated files \
             and build artifacts are skipped across languages. Prefer one deeper call over \
             listing directories one by one.",
            json!({
                "type": "object",
                "properties": {
                    "path": path_schema("Optional subdirectory relative to the repository, using `/`."),
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_LIST_DEPTH,
                        "description": "Levels to list; 1 lists direct children only."
                    },
                    "extensions": extensions_schema(),
                    "include_excluded": include_excluded_schema()
                },
                "additionalProperties": false
            }),
        )
    }

    async fn call(&self, input: Value, cx: ToolContext) -> Result<ToolOutput, ToolError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            path: Option<String>,
            depth: Option<usize>,
            #[serde(default)]
            extensions: Vec<String>,
            #[serde(default)]
            include_excluded: bool,
        }
        let input: Input = parse(input)?;
        if let Some(path) = &input.path {
            validate_repo_path(path)?;
        }
        let depth = input.depth.unwrap_or(1);
        if !(1..=MAX_LIST_DEPTH).contains(&depth) {
            return Err(ToolError::InvalidInput(format!(
                "`depth` must be from 1 to {MAX_LIST_DEPTH}"
            )));
        }
        let pathspecs = self
            .2
            .pathspecs(
                input.path.as_deref(),
                &input.extensions,
                input.include_excluded,
            )
            .map_err(ToolError::InvalidInput)?;
        self.0.ensure_top_level(cx.cancel.clone()).await?;
        let (files, mut truncated) =
            tracked_files(&self.0, &pathspecs, input.path.is_some(), &cx).await?;
        let prefix = input
            .path
            .as_ref()
            .map(|p| format!("{p}/"))
            .unwrap_or_default();
        // Every path up to `depth` levels below the prefix: the ancestors of a
        // tracked file are directories.
        let mut children: BTreeMap<&str, &str> = BTreeMap::new();
        for file in &files {
            let Some(rest) = file.strip_prefix(prefix.as_str()) else {
                continue;
            };
            let mut levels = 0;
            for (end, _) in rest.match_indices('/').take(depth) {
                children.insert(&rest[..end], "dir");
                levels += 1;
            }
            if levels < depth {
                children.entry(rest).or_insert("file");
            }
        }
        if children.is_empty()
            && !truncated
            && let Some(path) = &input.path
        {
            // Distinguish a missing directory from one whose contents were filtered.
            let output = self
                .0
                .run_discovery(
                    &[
                        "ls-files",
                        "-z",
                        "--full-name",
                        "--",
                        &format!(":(top,literal){prefix}"),
                    ],
                    &[0],
                    cx.cancel.clone(),
                )
                .await?;
            if output.stdout.is_empty() {
                return Err(ToolError::InvalidInput(format!(
                    "`{path}` is not a directory with tracked files"
                )));
            }
        }
        truncated |= children.len() > self.1;
        let entries: Vec<Value> = children
            .into_iter()
            .take(self.1)
            .map(|(name, kind)| json!({ "name": name, "kind": kind }))
            .collect();
        Ok(json_output(json!({
            "path": input.path,
            "entries": entries,
            "truncated": truncated,
        })))
    }
}

pub struct RepoSearch(Arc<Git>, usize, Arc<Discovery>);

#[async_trait]
impl Tool for RepoSearch {
    fn definition(&self) -> ToolDefinition {
        definition(
            "repo.search",
            "Searches tracked files. mode \"path\" finds file paths containing `query` \
             (case-insensitive); mode \"text\" finds lines containing `query` literally \
             (case-sensitive, binary files skipped). Optional `path_prefix` limits the search \
             to a subdirectory. Use for codebase review. Common dependencies, generated \
             files and build artifacts are skipped across languages.",
            json!({
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["path", "text"] },
                    "query": { "type": "string", "minLength": 1, "maxLength": MAX_PATH_BYTES },
                    "path_prefix": path_schema("Optional subdirectory relative to the repository, using `/`."),
                    "extensions": extensions_schema(),
                    "include_excluded": include_excluded_schema()
                },
                "required": ["mode", "query"],
                "additionalProperties": false
            }),
        )
    }

    async fn call(&self, input: Value, cx: ToolContext) -> Result<ToolOutput, ToolError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum Mode {
            Path,
            Text,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            mode: Mode,
            query: String,
            path_prefix: Option<String>,
            #[serde(default)]
            extensions: Vec<String>,
            #[serde(default)]
            include_excluded: bool,
        }
        let input: Input = parse(input)?;
        if input.query.is_empty()
            || input.query.len() > MAX_PATH_BYTES
            || input.query.contains(['\0', '\n', '\r'])
        {
            return Err(ToolError::InvalidInput(format!(
                "query must be 1 to {MAX_PATH_BYTES} bytes on one line"
            )));
        }
        if let Some(prefix) = &input.path_prefix {
            validate_repo_path(prefix)?;
        }
        let pathspecs = self
            .2
            .pathspecs(
                input.path_prefix.as_deref(),
                &input.extensions,
                input.include_excluded,
            )
            .map_err(ToolError::InvalidInput)?;
        self.0.ensure_top_level(cx.cancel.clone()).await?;
        let limit = self.1;
        match input.mode {
            Mode::Path => {
                let (files, truncated) =
                    tracked_files(&self.0, &pathspecs, input.path_prefix.is_some(), &cx).await?;
                let needle = input.query.to_lowercase();
                let matches: Vec<&String> = files
                    .iter()
                    .filter(|file| file.to_lowercase().contains(&needle))
                    .collect();
                Ok(json_output(json!({
                    "mode": "path",
                    "paths": matches.iter().take(limit).collect::<Vec<_>>(),
                    "truncated": truncated || matches.len() > limit,
                })))
            }
            Mode::Text => {
                let mut args = vec![
                    "grep",
                    "-z",
                    "-n",
                    "-I",
                    "--no-color",
                    "--full-name",
                    "-F",
                    "-e",
                ];
                args.push(&input.query);
                args.push("--");
                args.extend(pathspecs.iter().map(String::as_str));
                // Exit code 1 means no match.
                let output = self.0.run_discovery(&args, &[0, 1], cx.cancel).await?;
                let text = String::from_utf8_lossy(&output.stdout);
                let complete = if output.truncated {
                    text.rsplit_once('\n').map_or("", |(complete, _)| complete)
                } else {
                    &text
                };
                let mut matches = complete.lines().filter_map(|line| {
                    let mut fields = line.splitn(3, '\0');
                    let path = fields.next()?;
                    let number: u64 = fields.next()?.parse().ok()?;
                    let content = fields.next()?;
                    let first = content.find(&input.query)?;
                    let excerpt = rah_api::tools::text::search_excerpt(
                        content,
                        first..first + input.query.len(),
                    );
                    let mut hit = json!({ "path": path, "line": number, "text": excerpt });
                    if matches!(excerpt, Cow::Owned(_)) {
                        hit["text_truncated"] = json!(true);
                    }
                    Some(hit)
                });
                let retained: Vec<_> = matches.by_ref().take(limit).collect();
                let truncated = output.truncated || matches.next().is_some();
                Ok(json_output(json!({
                    "mode": "text",
                    "matches": retained,
                    "truncated": truncated,
                })))
            }
        }
    }
}

impl RepoToolsPlugin {
    /// An example configuration, mostly the defaults, for reference (the Web
    /// UI shows it in an empty configuration editor). It is never applied.
    pub const CONFIG_EXAMPLE: &str = r#"{
  "git": "git",
  "timeout_ms": 15000,
  "max_output_bytes": 1048576,
  "max_results": 500
}"#;
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn the_config_example_is_a_valid_configuration() {
    let parsed: Result<RepoConfig, _> = serde_json::from_str(RepoToolsPlugin::CONFIG_EXAMPLE);
    assert!(parsed.is_ok(), "{:?}", parsed.err());
}
