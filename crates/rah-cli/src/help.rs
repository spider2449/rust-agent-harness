//! Help for the configuration keys of the plugins that do not carry their own
//! (`<Plugin>::CONFIG_HELP`), shown by the Web UI's configuration editor.
//! A test requires a help entry for every key of every plugin's
//! `CONFIG_EXAMPLE`, so a new key cannot go undocumented.

use crate::{PROCESS_PLUGIN, WASM_PLUGIN};

type Help = &'static [(&'static str, &'static str)];

/// Help for `kind`, as `(key, help)` pairs in display order.
pub fn fallback(kind: &str) -> Help {
    match kind {
        "todo" => &[
            (
                "auto_update",
                "Ask the model to maintain the task list on multi-step work, corrections and confirmed progress (true). Disable for manual tracking.",
            ),
            (
                "sequence_reminder",
                "Experimental (off by default). With auto_update enabled, next, go on and continue can advance only the first unfinished item. Save progress after a completed reply. Use a separate request to replace or reorder the list.",
            ),
        ],
        "context-compact" => &[
            (
                "trigger_percent",
                "Compact above this estimated percentage of the model's context window (1–100). When unset or capacity is unknown, use trigger_chars.",
            ),
            (
                "trigger_chars",
                "History size above which old items are summarized (60000).",
            ),
            (
                "keep_chars",
                "Newest history kept as it is after summarizing (20000).",
            ),
            (
                "chunk_chars",
                "Largest piece of history sent to the model per summary request (40000).",
            ),
            ("max_summary_chars", "Longest summary kept (6000)."),
            (
                "timeout_secs",
                "Time limit of one summary request (120). On failure the older summary is kept.",
            ),
            (
                "model",
                "Provider model id used for summaries; the mounted model's default when unset.",
            ),
            (
                "instructions",
                "Replaces the built-in summarizing instructions.",
            ),
        ],
        "context-default" => &[
            (
                "system",
                "System prompt, placed first in every request; a built-in agent prompt when unset, none when empty.",
            ),
            (
                "environment",
                "Append the OS, workspace, date and how `shell.exec` runs programs to the system prompt (true).",
            ),
            (
                "system_file",
                "File holding the system prompt, instead of `system` (relative to the data directory; read at start).",
            ),
            (
                "max_items",
                "Override the automatic history item limit (200 with unknown capacity). The current turn is always kept.",
            ),
            (
                "max_history_tokens",
                "History budget in estimated tokens. Defaults to the model context window. Omit max_chars when set.",
            ),
            (
                "continuation_hint",
                "Experimental (off by default). Help next, go on and continue follow an ordered conversation. Also reinforce plain-text replies and hide tools for recognized no-tools instructions. May reduce prompt cache reuse.",
            ),
            (
                "continuation_aliases",
                r#"With continuation_hint enabled, group equivalent spellings in arrays, e.g. {"identifiers":[["鏡頭編號","Shot ID"]],"subjects":[["project team","製作組"]]}. Omit the name suffix in subjects."#,
            ),
            (
                "window_step_items",
                "Trim older history in groups of up to 40 items by default to keep the prompt prefix stable. Set to 20 for smaller cuts or 1 to retain every complete turn that fits.",
            ),
            (
                "tool_catalog_bytes",
                "Offer schemas on demand above this JSON size (24000 in presets) or when named read lookups can save at least half the catalog. Zero disables selection.",
            ),
            (
                "tool_preload",
                "Map user keywords or exact dotted tool names from the user or latest selection to read-only tools that fit the catalog budget.",
            ),
            (
                "max_chars",
                "Legacy history limit in UTF-8 bytes. With no capacity or explicit limit, RAH uses 200000 bytes.",
            ),
            (
                "earlier_result_bytes",
                "Shorten older tool results to this size (1000) once that saves 40,000 bytes. Skips the current and previous turns and loaded skills. Zero disables this rule.",
            ),
            (
                "shell_output_bytes",
                "Model preview size for each shell.exec stream or termination error, including the current turn (4096 bytes, minimum 512). Zero disables this preview. The session keeps the captured output.",
            ),
            (
                "diff_output_bytes",
                "Model preview size for repo.diff (8192 bytes, minimum 512). Zero disables previews. The session keeps the captured diff.",
            ),
            (
                "memory_dir",
                "Project memory directory, one file per workspace. The default global file is global.md in this directory.",
            ),
            (
                "memory_file",
                "Global memory file. Set this alone for global-only memory or with memory_dir for both scopes.",
            ),
            (
                "max_memory_bytes",
                "Maximum bytes of global and project notes included in a request (16384). Zero disables automatic inclusion.",
            ),
        ],
        "context-instructions" => &[
            (
                "names",
                "Instruction file names looked for in the workspace root; the first that exists is read ([\"AGENTS.md\"]).",
            ),
            (
                "files",
                "More instruction files, such as standing rules (relative to the data directory).",
            ),
            (
                "max_bytes",
                "Largest part of each file sent to the model (32768).",
            ),
        ],
        "frontend-cli" => &[
            ("session", "Session id to resume."),
            ("prompt", "Run this one prompt, then exit."),
            (
                "export",
                "Write `session` as md, json or trace to standard output, then exit.",
            ),
            (
                "summary",
                "With `prompt`: file for a JSON summary of the run (outcome, time, usage, tool calls).",
            ),
        ],
        "frontend-web" => &[
            (
                "bind",
                "Address of the Web UI; loopback only, port 0 or a busy port picks a free one (127.0.0.1:18765).",
            ),
            (
                "restore_workspace",
                "Reopen the latest session with an available project on startup (true). Set false to use the configured root.",
            ),
            (
                "approval_timeout_secs",
                "How long an approval waits for your answer before it is denied (300).",
            ),
        ],
        "format-on-write" => &[
            (
                "root",
                "Workspace directory: only files inside it are formatted.",
            ),
            (
                "defaults",
                "Also try rustfmt, gofmt, ruff, black and clang-format where the project uses them (true).",
            ),
            (
                "formatters",
                "Formatters by name: command (with `$FILE`), extensions, requires, env, disabled. A default's name overrides it; {\"disabled\": true} removes it.",
            ),
            ("timeout_ms", "Time limit of one formatter run (10000)."),
            ("max_files", "Most files formatted per tool call (5)."),
        ],
        "loop-plan" => &[
            ("max_steps", "Most plan steps run (8)."),
            (
                "max_rounds_per_step",
                "Most model requests that may call tools per step (16).",
            ),
            (
                "retries",
                "How many times a model request the provider could not take is opened again (10; 0 turns it off).",
            ),
            (
                "retry_delay_ms",
                "Wait before the first retry, doubling up to five times that (2000).",
            ),
        ],
        "loop-react" => &[
            ("max_rounds", "Most model requests per turn (128)."),
            (
                "retries",
                "How many times a model request the provider could not take is opened again (10; 0 turns it off).",
            ),
            (
                "retry_delay_ms",
                "Wait before the first retry, doubling up to five times that (2000).",
            ),
        ],
        "lsp-diagnostics" => &[
            (
                "root",
                "Workspace directory: servers start with it as their root and only files inside it are checked.",
            ),
            (
                "defaults",
                "Also try rust-analyzer, typescript-language-server, pyright-langserver, gopls and clangd when installed (true).",
            ),
            (
                "servers",
                "Language servers by name: command, extensions, env, initialization, disabled. A default's name overrides it; {\"disabled\": true} removes it.",
            ),
            (
                "severity",
                "Least severe diagnostic shown: error, warning, information or hint (error).",
            ),
            (
                "wait_ms",
                "How long to wait for a server to report on a file (4000).",
            ),
            (
                "start_timeout_ms",
                "Time limit for a server to start (20000).",
            ),
            ("max_files", "Most files checked per tool call (5)."),
            (
                "max_diagnostics",
                "Most diagnostics shown per tool call (20).",
            ),
            (
                "max_message_chars",
                "Longest diagnostic message shown (300).",
            ),
        ],
        "model-anthropic" => &[
            ("model", "Anthropic model id."),
            (
                "api_key_env",
                "Name of the environment variable that holds the API key, not the key itself.",
            ),
            (
                "endpoint",
                "Official endpoint or a loopback URL only; credentials never go elsewhere.",
            ),
            ("max_tokens", "Most tokens in one reply."),
            (
                "effort",
                "Reasoning effort sent with the request; the model's default when unset.",
            ),
            (
                "refusal_fallback",
                "Rerun a declined request on a fallback model where supported (true).",
            ),
        ],
        "model-chat-completions" => &[
            (
                "strata_count_tokens",
                "Verify estimated token limits with a local Strata server before shortening a request. Set false to disable.",
            ),
            (
                "provider",
                "Known server that fills in defaults: `deepseek` or `llamacpp`.",
            ),
            (
                "base_url",
                "Server address; requests go to `<base_url>/chat/completions`.",
            ),
            (
                "model",
                "Model id; leave unset to use the sole served model or the only running llama.cpp model.",
            ),
            (
                "api_key_env",
                "Name of the environment variable that holds the API key, not the key itself.",
            ),
            ("max_tokens", "Most tokens in one reply (8192)."),
            ("temperature", "Sampling temperature (0.7)."),
            (
                "enable_thinking",
                "Optional thinking toggle for compatible templates (such as llama.cpp); unset uses the server default. Disabling can reduce answer quality.",
            ),
            (
                "effort",
                "Optional reasoning effort sent with Chat Completions requests. Available levels depend on the server and model.",
            ),
        ],
        "model-llamacpp" => &[
            (
                "connect_timeout_secs",
                "HTTP connection timeout in seconds (30).",
            ),
            (
                "read_timeout_secs",
                "HTTP read idle timeout in seconds (120).",
            ),
            (
                "request_timeout_secs",
                "Total HTTP request timeout in seconds (600).",
            ),
            (
                "endpoint",
                "llama-server address; a loopback origin only (http://127.0.0.1:8080).",
            ),
            (
                "model",
                "Served model id; the sole served model when unset.",
            ),
            (
                "api_key_env",
                "Name of the environment variable that holds the key (RAH_LLAMA_CPP_API_KEY); optional.",
            ),
        ],
        "model-mock" => &[("label", "Name shown in replies.")],
        "model-openai" => &[
            ("model", "OpenAI model id."),
            (
                "api_key_env",
                "Name of the environment variable that holds the API key, not the key itself.",
            ),
            (
                "endpoint",
                "Official endpoint or a loopback URL only; credentials never go elsewhere.",
            ),
        ],
        "plugin-builder" => &[
            (
                "dir",
                "Where personal plugins are saved, one directory each (plugins, in the data directory).",
            ),
            (
                "python",
                "Python that mount.toml starts plugins with. Default: python (python3 off Windows) looked up on PATH, else the newest uv-managed Python; a name or path you set is used as given. Written as a full path when found.",
            ),
            (
                "node",
                "Node.js that mount.toml starts plugins with (node), looked up on PATH and written as a full path when found.",
            ),
            (
                "max_files",
                "Most files the model sends for one plugin (16).",
            ),
            ("max_file_bytes", "Largest file the model sends (131072)."),
        ],
        "policy-authority" => &[
            (
                "allow",
                "Permission levels run without asking (none, read).",
            ),
            (
                "ask",
                "Permission levels that ask you first (write, execute).",
            ),
            (
                "tools",
                "Permission level per tool: an exact name or `prefix*`. A tool without one is denied.",
            ),
            (
                "decisions",
                "Fixed `allow`, `ask` or `deny` per tool name or `prefix*`; replaces the level rules for it.",
            ),
            (
                "commands",
                "`shell.exec` commands that run without asking: [program, arg, ...]; a last `*` also accepts more arguments.",
            ),
            ("max_in_flight", "Most tool calls running at once (128)."),
        ],
        "scheduler-basic" => &[
            ("max_depth", "How deep subagents may nest (2)."),
            ("max_concurrent", "Most jobs running at once (2)."),
            (
                "delegate_timeout_secs",
                "Time limit of one `agent.delegate` call (600).",
            ),
            (
                "agents_dir",
                "Named subagents, one `<name>.md` each, offered by `agent.delegate` (agents, in the data directory; read at start).",
            ),
            (
                "jobs",
                "Background prompts: `input`, `delay_secs`, `every_secs` and an optional `session`.",
            ),
        ],
        "session-jsonl" => &[(
            "dir",
            "Where session logs are written (sessions, in the data directory).",
        )],
        "session-titles" => &[("timeout_secs", "Time limit of one title request (60).")],
        "skills-fs" => &[
            (
                "dir",
                "Directory of skills, each `<name>/SKILL.md` (skills, in the data directory).",
            ),
            ("max_skills", "Most skills listed to the model (64)."),
            ("max_skill_bytes", "Largest skill file read (65536)."),
        ],
        "storage-fs" => &[
            (
                "dir",
                "Where plugin state is kept, one file per entry (storage, in the data directory).",
            ),
            ("max_value_bytes", "Largest single entry (16777216)."),
        ],
        "telemetry-log" => &[
            (
                "dir",
                "Where daily JSONL files go (telemetry, in the data directory).",
            ),
            (
                "max_file_bytes",
                "Size at which a day's file continues in a new one (10485760).",
            ),
            ("keep_days", "Files older than this are deleted (14)."),
            (
                "include_arguments",
                "Also record tool arguments (false); message text is never recorded.",
            ),
        ],
        "tools-builtin" => &[
            (
                "root",
                "Workspace the file tools can see; they cannot leave it.",
            ),
            (
                "max_bytes",
                "Largest file `fs.read` and `fs.grep` handle (262144).",
            ),
            ("max_results", "Most lines a search returns (500)."),
            ("max_scan", "Most entries a search visits (20000)."),
            (
                "skip_dirs",
                "Directories listed but not searched (.git, target, node_modules).",
            ),
        ],
        "tools-http" => &[
            ("base_url", "Address every tool path is joined to."),
            ("headers", "Fixed request headers."),
            (
                "header_env",
                "Request headers read from environment variables: `{ header = \"VAR\" }`.",
            ),
            ("timeout_secs", "Time limit of one request (15)."),
            ("max_chars", "Longest response kept (20000)."),
            (
                "tools",
                "The tools: `name`, `description`, `method`, `path`, `permission` and typed `params`.",
            ),
        ],
        "tools-mcp" => &[
            (
                "server",
                "Name of the server; tools appear as `mcp.<server>.<tool>`.",
            ),
            ("program", "Server program, started through the sandbox."),
            ("args", "Arguments of the server program."),
            (
                "tools",
                "Tools to expose and the permission level of each; others stay hidden.",
            ),
            ("call_timeout_ms", "Time limit of one call (30000)."),
            (
                "startup_timeout_ms",
                "Time limit for the server to start (10000).",
            ),
            ("cwd", "Working directory, relative to the sandbox root."),
            ("env", "Environment variables passed to the server."),
        ],
        "tools-mcp-http" => &[
            (
                "server",
                "Name of the server; tools appear as `mcp.<server>.<tool>`.",
            ),
            ("url", "Server address: https, or http for a loopback host."),
            (
                "bearer_token_env",
                "Name of the environment variable that holds the token, not the token itself.",
            ),
            (
                "tools",
                "Tools to expose and the permission level of each; others stay hidden.",
            ),
            ("call_timeout_ms", "Time limit of one call (30000)."),
        ],
        "tools-repo" => &[
            ("git", "Git program to run (git)."),
            ("timeout_ms", "Time limit of one Git run (15000)."),
            ("max_output_bytes", "Largest Git output kept (1048576)."),
            ("max_results", "Most paths or lines returned (500)."),
            ("cwd", "Repository directory, relative to the sandbox root."),
        ],
        "tools-repo-write" => &[
            (
                "root",
                "Repository the write tools may change; they cannot leave it.",
            ),
            ("git", "Git program to run (git)."),
            (
                "max_file_bytes",
                "Largest file written or edited (1048576).",
            ),
            ("timeout_ms", "Time limit of one Git run (30000)."),
            ("cwd", "Repository directory, relative to the sandbox root."),
        ],
        "tools-web-search" => &[
            (
                "engines",
                "Search engines in failover order: duckduckgo, bing, searxng.",
            ),
            ("searxng", "SearXNG instance addresses."),
            ("max_results", "Most results per search (8)."),
            ("timeout_secs", "Time limit of one request (15)."),
            ("accept_language", "Language header sent to the engines."),
            (
                "fetch_max_chars",
                "Longest page text `web.fetch` returns (20000).",
            ),
        ],
        "ui-layout-config" => &[
            (
                "left",
                "Panels of the Web UI's left column, as tabs in order: sessions, files, plugins, or a plugin view as instance/view; the Web UI lists them under Panels you can place.",
            ),
            ("right", "Panels of the right column, as tabs in order."),
            (
                "right_open",
                "Whether the right column starts open, until the user chooses (wide windows).",
            ),
        ],
        PROCESS_PLUGIN => &[
            (
                "program",
                "Program that runs the plugin; JSON-RPC over stdio.",
            ),
            ("args", "Arguments of the program."),
            ("plugin", "Settings passed on to the plugin itself."),
        ],
        WASM_PLUGIN => &[
            ("path", "The .wasm file."),
            ("fuel", "Most work one call may do before it is stopped."),
            ("max_memory_mb", "Memory limit in MiB."),
        ],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use crate::{PROCESS_PLUGIN, WASM_PLUGIN, catalog, config_example, config_help};

    #[test]
    fn every_example_key_has_help() {
        let mut kinds: Vec<String> = catalog().keys().map(|kind| kind.to_string()).collect();
        kinds.push(PROCESS_PLUGIN.to_owned());
        kinds.push(WASM_PLUGIN.to_owned());
        for kind in kinds {
            let Some(example) = config_example(&kind) else {
                continue;
            };
            let example: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(example).unwrap();
            let help = config_help(&kind);
            for key in example.keys() {
                assert!(
                    help.iter().any(|(name, _)| name == key),
                    "`{kind}` has no help for `{key}`"
                );
            }
        }
    }
}
