# Configuring and running RAH

Everything `rah` runs comes from one file, `rah.toml` in the data directory
(`~/.rah`, `%USERPROFILE%\.rah` on Windows). Command-line options override it
for one run and never write it; settings saved in the Web UI are written to it
([ADR 0067](adr/0067-one-user-facing-configuration.md)). `rah config show`
prints what would run and where each value comes from.

- [Getting started](#getting-started)
- [The configuration file](#the-configuration-file)
- [Commands](#commands)
- [Graphify on another computer](#graphify-on-another-computer)
- [The terminal REPL](#the-terminal-repl)
- [The Web UI](#the-web-ui)
- [Features](#features)
- [Programs and sandboxes](#programs-and-sandboxes)
- [Tools from elsewhere](#tools-from-elsewhere): MCP, web search, HTTP APIs, process plugins
- [Context and prompts](#context-and-prompts)
- [Diagnostics](#diagnostics)
- [Model providers](#model-providers)
- [Data directory](#data-directory)
- [Advanced: plugin entries](#advanced-plugin-entries)
- [Scripts](#scripts)

## Graphify on another computer

Graphify is an optional experimental graph reference. Its positioning as a
reliable code navigation capability has been withdrawn. Use source search and
source inspection as the primary workflow; graph relationships are incomplete.
See [known limitations](KNOWN_ISSUES.md#graphify-incomplete-python-and-qt-relationships).

Graphify is an optional per-computer integration, not a default mounted plugin.
The RAH binary embeds its scripts. A `graphify-bundled` distribution also contains
Node/Python/Graphify and needs no uv, separate runtimes or downloads on the target.
The lightweight package requires Node.js 20+ and uv on PATH. After `rah config init`, run `rah graphify install` and
reopen RAH. The command prefers graphify-runtime beside the executable; in uv
mode it prepares the pinned environment in uv's user cache. It installs versioned integration files under the data home, backs up
rah.toml and adds the MCP query tool, Graphify relationship page/footer and
explicit read assignment. Existing models, workspace, permissions, plugins and
stricter tool policy are preserved. Repeating the command updates the managed
paths without duplicating mounts.

```powershell
rah graphify install
rah --data-dir "D:\RAH profile" graphify install --offline
```

`--python PATH` selects an already prepared Python environment without uv;
`--node PATH` selects its Node executable. `--runtime-dir DIR` selects a bundle
explicitly. Direct Python mode runs in isolation and never installs packages.
`--offline` uses an already cached pinned environment in uv mode. A missing runtime or
cache produces an actionable error and leaves RAH settings unchanged. Dependency
preparation has bounded output, timeout and process supervision; interrupted
downloads may leave uv cache data, and are never automatically replayed.
Starting RAH itself never downloads Graphify. Do not copy the developer's
absolute plugin/Python/cache paths to another computer. Build instructions are
in [Graphify packaging](GRAPHIFY_PACKAGING.md). Use a build containing
this command; a source commit that has not been published is not included in
an older downloaded installer.

## Getting started

```powershell
rah config init        # asks for the model, permissions and workspace; writes rah.toml
rah                    # terminal REPL
rah web                # Web UI in the browser
rah-desktop            # the same Web UI in a native window
```

`rah` without a configuration asks the same questions on a terminal before
it starts, with local llama.cpp preselected. Noninteractive starts use local
llama.cpp directly at `http://127.0.0.1:8080`.
`rah-desktop` without one shows them as a form in its window and starts once
it is answered, also with llama.cpp preselected. Omitting `model` from a
user configuration uses this same default. Explicit file models and `--model`
override it; an unavailable local server does not trigger a cloud or mock
fallback. To write the file without questions:

```powershell
rah config init --model llamacpp --permissions auto-edit --with web-search
```

To install RAH, or update it after pulling changes, run `.\scripts\update.ps1`
from the checkout; see [Scripts](#scripts).

## The configuration file

```toml
model       = "anthropic/claude-sonnet-5-5"   # <provider>/<model id>
permissions = "full"                            # read-only | ask | auto-edit | full
root        = "D:/work/project"                # workspace; default: where rah starts
features    = ["web-search", "shell=git,cargo"]

[model_options]                                # optional, provider-specific
max_tokens = 32000
```

### `model`

| Provider | Plugin | Key variable | Notes |
|---|---|---|---|
| `anthropic` | `model-anthropic` | `ANTHROPIC_API_KEY` | Claude Console key (API billing). Default model `claude-opus-5-5`. |
| `openai` | `model-openai` | `OPENAI_API_KEY` | Responses API. |
| `deepseek` | `model-chat-completions` | `DEEPSEEK_API_KEY` | Default `deepseek-chat`. |
| `openai-compatible` | `model-chat-completions` | `api_key_env` in `model_options` | Any Chat Completions server; `model_options.base_url` names it. |
| `llamacpp` | `model-llamacpp` | `RAH_LLAMA_CPP_API_KEY`, optional | llama-server on `http://127.0.0.1:8080`; without an id, its sole model. |
| `mock` | `model-mock` | none | A canned reply that calls `echo`; for trying RAH out and for tests. |

`<provider>` alone uses the plugin's default model, and the id may contain
`/` (`llamacpp/org/model`). API keys stay in environment variables: the file
names the variable (`model_options.api_key_env`), never the key. Everything
in `model_options` goes to the model plugin's configuration; see
[Model providers](#model-providers).

Set `context_window_tokens` under `[model_options]` to a positive integer
when you want to supply the provider's context capacity yourself. You can
also set **Context window (tokens)** in **Settings → Model**. The bottom
status bar shows the manual capacity as soon as the model is active. With
the field blank, it shows the capacity detected by the status check or
reported with a model request. The provider must be reachable to report its
capacity. For a custom Chat Completions endpoint that lists the selected model
without a runtime capacity, RAH also checks the model's llama.cpp `/props`
without requesting a model load. If neither source reports a capacity, the
status bar shows that the automatic limit is unknown. When input usage and
capacity are available, the gauge shows the latest request's percentage.
Hover over the gauge for exact counts and the source of the limit. The
arrows show session input (↑) and output (↓) tokens since the page opened.
When a request starts or retries, the display waits for its own usage. If the
provider rejects the request without returning usage, only the limit is shown.
The setting does not change the server's context window.
Chat Completions also uses the capacity and the affected request's token counts
to distinguish context exhaustion during generation from a reply that reached
`max_tokens`.

For Basalt, choose **OpenAI-compatible → Other server** and enter the API
base URL ending in `/v1`. Leave **Context window (tokens)** blank. RAH reads
`meta.n_ctx` or `context_length` from the selected entry in `/v1/models`.
The local `llamacpp` Responses provider also supports this discovery.
If Basalt lists several models, RAH can select the only loaded model that
isn't parked in RAM. If several qualify, enter the desired model ID in
**Model**. The `/api-monitor` page lists requests and isn't an API base URL.

### `permissions`

Every tool declares a permission level, and the `policy-authority` plugin
assigns each tool one (`echo` is `none`, `fs.*` and `repo.*` are `read`, the
write tools `write`, `shell.exec` and `repo.commit` `execute`). The mode says
which levels run and which ask first:

| Mode | Runs | Asks first | Denied |
|---|---|---|---|
| `read-only` | none, read | | write, execute |
| `ask` | none, read | write, execute | |
| `auto-edit` | none, read, write | execute | |
| `full` (user settings default) | everything | | |

New user configurations and startup without a file use `full`. The named
guarded presets selected with `extends` use `ask`.

No mode grants a tool the policy has no assignment for: it is denied, and tool
metadata can only make a decision stricter. `full` prints a warning at every
start. A question is answered in the terminal (only `y` or `yes` approves; `a`
also allows that tool for the rest of the session, never one that needs
`execute` or that has no level in `tools`) or in the Web UI.

### `root` and `features`

`root` is the workspace for file tools and programs; without it, the
directory `rah` starts in. [Features](#features) turn on opt-in capabilities.

### Precedence

1. Command-line options (`--model`, `--permissions`, `--root`, `--with`), for
   this run only.
2. `rah.toml` (or `--config <file>`), including what the Web UI saved.
3. The base composition: a small guarded set of 13 plugins (policy, storage,
   sessions, file, repository and shell tools, context, input repair, model,
   loop, frontend; [ADR 0068](adr/0068-a-smaller-base-composition.md)).
   Everything else is a feature.

`rah config show` names the origin of the model, permissions and root, and
`rah config show --plugins` lists every plugin with its configuration.

## Commands

| Command | Does |
|---|---|
| `rah` | Terminal REPL. `--session <id>` resumes a session. |
| `rah run "<prompt>"` | One turn, then exit. `--session <id>` continues a session; `--summary <file>` writes a JSON summary. |
| `rah web` | Web UI. `--bind 127.0.0.1:0` picks a free port. |
| `rah sessions list` | Sessions, newest first, with title and workspace. Needs no model. |
| `rah skills add <name> [--file <file>]` | Create a skill template or import a Markdown file. |
| `rah skills delete <name>` | Remove the named directory's skill and preserve companion files. |
| `rah sessions export <id> --format md\|json\|trace` | One session on standard output, without running a turn. |
| `rah config show [--plugins]` | What would run. |
| `rah config check` | Checks every plugin's configuration as a start would, then starts only the model plugin: a missing API key variable is reported, and llama.cpp and OpenAI-compatible servers are asked whether they answer (no conversation is sent, no tokens are spent). Also prints which `rah` program runs and warns when another `rah` comes first on PATH. Exit 2 on a problem. Starts no tool, loop or frontend. |
| `rah config init` | Writes `rah.toml` (asks, or takes `--model`). Never overwrites. |
| `rah config edit` | Opens the file in `$VISUAL`, `$EDITOR`, or Notepad / vi. |
| `rah config migrate` | Moves settings an earlier Web UI stored in the data directory into the file. |
| `rah features` | Lists the features. |

Global options go before or after the command: `--model`, `--permissions`,
`--root`, `--with <feature>` (repeatable), `--config <file>` and
`--data-dir <dir>`. `rah-desktop` takes the same ones.

`--summary` is written even when the turn fails: `outcome` (`completed`,
`failed`, `cancelled` or `stopped`), `error`, `wall_ms`, `model_requests`,
`model_retries`, `usage` (token counts summed over the provider's reports; a
count no report carried is `null`, not 0) and `tools` (`calls`, `errors`,
`uncertain`, and `unrecorded` for calls without a recorded result).
`--format trace` writes one tagged line per record (`[USER]`, `[ASSISTANT]`,
`[ACTION]`, `[OBSERVATION]`, `[OBSERVATION ERROR]`, `[ERROR]`, long text cut
with a count), for tools that read agent runs ([HARNESS2.md](HARNESS2.md)).

In Windows PowerShell 5.1 a piped `y` may arrive with a byte order mark and be
refused; use `--permissions`, or pipe from Bash.

## The terminal REPL

Type text to run a turn; Ctrl-C cancels it (with no turn running, it exits).
In an interactive terminal, type a message and press `Enter` while a turn is
running to steer it. At a tool approval prompt, enter `/steer <message>` to
add guidance and keep the approval open for your decision.
`/` or `/help` lists the commands: `/new`, `/sessions`, `/resume <id>`,
`/fork <seq>`, `/rename [title]`, `/history`, `/changes` and `/undo` (take
back the session's newest file change while the files are still what it left,
[ADR 0060](adr/0060-undo-the-file-changes-of-a-session.md)), `/plugins`,
`/stop`, `/start` and `/restart <plugin>`. With the mock model,
`/call <tool> <json>` requests a tool and `/notool <text>` answers without
one, for example `/call repo.status {}`.

Between turns, use `/btw <question>` to ask about the current session.
The active model answers from the recorded conversation and tool results within
the configured context window, with overflow recovery when mounted. Open the
session's workspace before asking. Side questions have no tool access, and the
exchange stays out of the session log.

## The Web UI

`rah web` prints the address with a per-start access token; open exactly that
URL. It listens on loopback only and loads nothing from outside. The default
port is 18765; when a port is already in use it tries the next ten, then any
free port, and says so.

- **Sessions** are grouped by the folder they worked in and searchable; with
  the `titles` feature the model names each one after its first turn. They can be renamed, forked,
  exported (Markdown or JSON) and deleted (moved to
  `~/.rah/sessions/deleted/`; `scripts\sessions.ps1` restores them). After
  a running turn ends or is cancelled, retry the deletion. The last
  answer can be regenerated and an earlier message edited, both in a new
  branch. On a failed turn, Retry sends the original message again in the
  same session and keeps the failed attempt and any tool results visible.
  If a tool result is uncertain or missing, Retry asks for confirmation.
  Check the external state before continuing. A second RAH instance sharing
  the JSONL directory must wait until the active turn finishes to start a
  turn in that session or archive it.
  If a turn failed immediately after it started, resending the identical
  input supplies one copy to the model. Any intervening assistant message,
  tool call or user guidance preserves the full exchange.
- **Input history** uses the current session's recorded user messages. Press
  `Up` on the first line of the composer to recall an older message. Press
  `Down` while browsing to move toward newer messages and restore your draft.
- **Side questions** open with `Ctrl+;` (`Cmd+;` on macOS) or `/btw`. Use
  `/btw <question>` to ask immediately. The side question can run while the
  main turn is working and uses the session records available at the time
  with the session's workspace and configured context limits.
  It has no tool access and stays out of the session log. The shortcut
  preserves your draft in the main composer. Press `Esc` or **Close** to
  dismiss it.
- **Steer the current turn** by typing in the main composer and pressing
  `Enter` or clicking **Steer turn** while the agent is working. The message
  appears in the conversation and guides the next model request in the same
  turn. A tool call already in progress can finish, and a tool awaiting
  approval still requires a decision.
- **Approvals** appear in the conversation. **Allow** approves the displayed
  call once. When offered, **Allow for this session** trusts the tool for the
  rest of that session. For program calls, see
  [CMD and PowerShell permissions](#cmd-and-powershell-permissions).
- **Workspace**: the status line shows the workspace, its Git branch and
  changes, the model, and the tool count; it names the loop, or that no
  policy guards tool calls, only when they are not the usual ones. Click
  the folder icon to open another folder or add one; like a multi-root workspace in
  VS Code, tools and Git work in the active folder. Desktop and `rah web`
  reopen the most recently updated session with an available project folder.
  Its folder becomes active before the file tree and Git changes load.
  If none is available, the workspace stays empty. Choose **New session**
  to pick a project or open a folder directly. An explicit `--root` takes
  precedence and limits automatic session selection to that folder.
  The right-hand panel shows files, Git changes and diffs per repository,
  and a collapsible session activity log.
- **Editing files** works in any workspace folder. Open an existing UTF-8
  text file up to 512 KiB and click **Edit**. Use **Save** or **Ctrl+S**
  (**⌘S** on macOS) in the editor. **Done** returns to the preview.
  A dot marks tabs with unsaved edits. Saving refreshes the Git status
  for the active folder. The file tree and the **Git** list show the same
  Git markers, including **M** for modified files and **U** for untracked
  files. To see changes in another workspace folder, make it active.
  Drafts stay in this window while you switch tabs or refresh the tree.
  If the file changed on disk, saving stops
  and your draft stays open. Copy any changes you want to keep before using
  **Discard** to reload the file. Manual saves are outside the agent's undo
  history.
- **Settings** sets the model, the system prompt, the **Permissions** (the
  same four modes as `permissions`, plus a choice per tool under
  *Advanced*, and web search), the **Features** (one switch each, applied
  at once), the loop and the display (formatted or raw Markdown, themes).
  Rarely changed fields (API key variables, endpoints, history and round
  limits) are folded under *Advanced* until one holds a value.
  Saving writes `rah.toml`, keeping its comments; a plugin's entry holds only
  what differs from the base, so additions in later releases still reach it.
  When a change cannot be kept (no configuration file, or a file that lists
  its plugins), the UI says so and the change lasts until the next start.
- **Help** shows this documentation, built into the binary so it matches the
  running version and needs no network, and the slash commands of the
  message box. `/help` opens it. Links between the documents work; links to
  files that are not built in (the decision records, the plans) stay text.
- **Plugins**, a tab of the right-hand panel (the status line's tool count
  opens it), adds, configures, replaces and removes plugins while `rah`
  runs; replacing the model or loop takes effect on the next turn. These
  changes are written to `rah.toml` too. Stopping and starting a plugin is a
  runtime switch and is not kept. The policy and the model cannot be removed
  from the file.

Display preferences, the layout, recent workspaces and the
connected API group are UI state, kept in `storage` for every browser and
`rah-desktop` alike.

### Layout and views

The panels (`sessions`, `files`, `plugins`, and views plugins add, named
`<plugin id>/<view>`) sit in a left and a right column, as tabs.
`ui-layout-config` moves them
([ADR 0062](adr/0062-plugin-contributed-ui-views.md)); a misspelt panel stops
the start, and a panel left out is hidden:

```toml
[[plugin]]
use = "ui-layout-config"
config = { left = ["sessions", "telemetry-log/usage"], right = ["files", "plugins"], right_open = true }
```

Features add views: `telemetry` adds `telemetry-log/usage` (turns, requests,
tokens and tool calls of the process), `plugin-builder` adds
`plugin-builder/plugins` (your personal plugins) and `todo` adds `todo/list`.

## Features

Each feature mounts its plugins and adds the policy entries they need; a
policy entry you wrote is never overwritten, and tools still go through the
policy. Turn them on in `features = [...]`, with `--with` for one run, or
in the Web UI's **Settings → Features**, which applies a switch at once and
writes it to `rah.toml` ([ADR 0069](adr/0069-features-through-the-admin-service.md)).

| Feature | Does |
|---|---|
| `shell[=git,cargo]` | Program execution (`shell.exec`), limited to the named programs when given. On in the base. |
| `web-search` | `web.search`, `web.multi_search`, `web.fetch`; the policy asks before each call. |
| `format` | Runs the project's formatter on files the write tools changed. |
| `lsp` | Appends language server diagnostics to the output of file-writing tools. |
| `compact` | Summarizes old history with the model. On by default in the standard user configuration. |
| `instructions` | Gives the model the workspace's `AGENTS.md` (text only; it grants nothing). |
| `telemetry` | One JSON line per turn, request and tool call; the Web UI's Usage view. |
| `todo` | A [session goal, decisions and task list](#saved-task-state) shown in the Web UI. |
| `plugin-builder` | The model writes personal plugins on request; saving asks, and you enable them in the My plugins panel. |
| `titles` | Names each session from its first turn (one extra model request per session). |
| `skills` | Skills from `~/.rah/skills`, listed to the model and loaded on demand. |
| `scheduler` | Background and repeated jobs, and `agent.delegate` to hand a task to a subagent. |
| `plan` | Plan first, then execute step by step (`loop-plan`). |

## Programs and sandboxes

### CMD and PowerShell permissions

In RAH Desktop and the Web UI, CMD (`cmd.exe`) and PowerShell
(`powershell.exe` or `pwsh.exe`) share the **`shell.exec`** tool.
If the tool is missing from **Settings → Permissions**, enable **shell** in
**Settings → Features** first.

| What you want | What to select |
| --- | --- |
| Run the command shown in the conversation once | On its approval card, select **Allow**. |
| Remember one command, such as a PowerShell query for the running Maya process | On its approval card, select **Always allow this command**. RAH saves the exact program and arguments in `rah.toml` when the configuration is writable. A change to the PowerShell script or its arguments requires a new approval under **Ask** mode. |
| Ask before every program call, including remembered commands | Open **Settings → Permissions → Advanced: a choice per tool**, set **`shell.exec`** to **Ask first**, then select **Save permissions**. |
| Run every program permitted by the shell tool without prompting | In the same panel, set **`shell.exec`** to **Allow** and select **Save permissions**. This applies to every permitted program and all its arguments. |

To use remembered commands alongside prompts for new ones, select the **Ask**
permissions mode, set **`shell.exec`** to **Default**, and select **Save
permissions**. An explicit per-tool choice takes precedence over remembered
commands.

### Shell configuration

The base mounts `tools-shell` over `sandbox-process` (process supervision,
not an OS sandbox), and the policy asks before each `shell.exec`
([ADR 0064](adr/0064-guarded-presets-mount-the-shell.md)). `shell.exec` runs
one program with an argument vector (no shell syntax), with a timeout,
bounded output and process-tree termination. `features = ["shell=git,cargo"]`
limits the programs; `remove = ["tools-shell"]` turns it off.

The `tools-shell` setting `max_output_bytes` defaults to 65,536 bytes per
stream. Exceeding it on either stdout or stderr stops the program and records
its effects as uncertain. For verbose Python scripts, print a summary or
write detailed logs to a workspace file. Check what the program already
did before trying again. The [model preview](#history-window) has a separate
limit and does not change when the program stops.

Commands you always approve can be listed in the policy (ADR 0050). A rule
matches the program and arguments exactly; a last `"*"` accepts any further
arguments, so prefer exact rules:

```toml
[[plugin]]
use = "policy-authority"
config = { commands = [["git", "status"], ["git", "log", "--oneline"], ["cargo", "check", "*"]] }
```

Programs start with a cleared environment refilled from a short list (path,
system, temporary and home directories; on Windows `ProgramData`).
`inherit_env_extra` adds names, `inherit_env` replaces the list:

```toml
[[plugin]]
use = "sandbox-process"
config = { inherit_env_extra = ["CARGO_HOME", "RUSTUP_HOME"] }
```

On Linux (landlock ABI 3, Linux 6.2 or later) `sandbox-os` can take its place
and confine programs: writes only under the root, a private `TMPDIR` and
`writable`, reads under `readable` (default `/`), and no network unless
`network = true`. On Windows it runs programs at Low integrity: writes only
under the root, a private `TEMP` and `writable` (which it labels Low; the
label stays, `icacls "<dir>" /setintegritylevel "(OI)(CI)medium"` removes
it). Reads and the network are not restricted there, so `network = true` is
required. It refuses to start elsewhere; [SECURITY.md](SECURITY.md) lists what
it does not cover.

```toml
remove = ["sandbox-process"]

[[plugin]]
use = "sandbox-os"
config = { writable = ["/home/me/.cargo/registry"], network = false }
```

## Reading files and diffs

Use `fs.grep` with a file `path` and a specific pattern for a single setting.
For tracked files, `repo.search` in text mode searches for a literal string.
Both show up to 300 characters of a long line around the first match. An
ellipsis marks each clipped edge. A match longer than the excerpt is itself
shortened. A clipped `repo.search` match also has `text_truncated = true`.
The top-level `truncated` flag describes the result set.

`fs.read` and `repo.diff` accept optional positive integers `start_line`
(first line is 1) and `line_count` (default through the end). For example,
`{"path":"settings.toml","start_line":25,"line_count":5}` reads lines 25–29.
A start past the end returns empty text. File line endings are preserved.
The configured `tools-builtin.max_bytes` file size limit still applies.

For `repo.diff`, use `path` to focus on one file. Line numbers refer to
the resulting diff, including headers. Git's capture limit still applies.
The [model preview](#history-window) is a separate limit.

## Editing a configured JSON integer

Mount `tools-json-edit` explicitly to expose `json.set-integer` for one
existing unsigned integer in the active workspace. In a configuration that
extends a guarded preset, add these entries or merge the settings into your
existing plugin entries.

```toml
[[plugin]]
use = "tools-json-edit"
config = { path = "settings.json", pointer = "/batch/max_items" }

[[plugin]]
use = "policy-authority"
config = { tools = { "json.set-integer" = "write" } }
```

The model supplies only `{"value": 64}`. The tool replaces the selected integer
token and preserves the rest of the original text. It calls `fs.read` and
`repo.edit-files` through policy, so both must be available and allowed. Each
write is recorded by `repo.edit-files` for the session's undo. The tool uses
two in-flight slots while a nested call runs. When switching workspaces, the
configured path refers to the same relative location in the active workspace.
Configured post-write formatters still apply.

## Tools from elsewhere

**MCP servers** are one `tools-mcp` (stdio) or `tools-mcp-http` (Streamable
HTTP) instance each. Only the tools listed in `tools` are exposed, as
`mcp.<server>.<tool>`, and the policy must assign them. The server starts
through the sandbox and ends with the plugin; [MCP_SERVERS.md](MCP_SERVERS.md)
walks through one.

```toml
[[plugin]]
use = "tools-mcp"
id = "mcp-files"
config = { server = "files", program = "my-mcp-server", args = ["--stdio"], tools = { read_file = "read" } }

[[plugin]]
use = "policy-authority"
config = { tools = { "mcp.files.*" = "read" } }
```

**Web search** (`features = ["web-search"]`, or the switch in **Settings →
Tools**): `web.search` needs no API key and tries DuckDuckGo, Bing, then
configured SearXNG instances until one answers; `time_range` (`day` to
`year`) limits by age. `web.multi_search` asks all engines and merges the
results. `web.fetch` reads one page as text and refuses private and local
addresses, also behind DNS names and redirects. A SearXNG instance you run
(`searxng = ["http://..."]`) is the most reliable backend. Results come back
inside `<untrusted-web-content>`, and queries go to third-party servers:

```toml
[[plugin]]
use = "tools-web-search"
config = { engines = ["duckduckgo", "bing"], max_results = 8 }
```

**Internal HTTP APIs**: every `tools-http` instance is one API with its
endpoints declared in configuration. An "Internal API" selector above the
message box connects one at a time.
Tools default to `GET` and `read`; declare `method = "POST"` and
`permission = "write"` for an endpoint that changes anything.
`examples/http-api/` has a runnable version:

```toml
[[plugin]]
id = "http-ddt"
use = "tools-http"

[plugin.config]
base_url = "https://ddt.example/api"
header_env = { Authorization = "DDT_AUTH" }
tools = [
  { name = "ddt.order", description = "Looks up one order.", path = "/orders/{id}", params = { id = { type = "string", required = true } } },
]
```

**Process plugins** are separate programs in any language speaking JSON-RPC
2.0 on stdio ([protocol v4](PROCESS_PLUGINS.md)); WASM components are
described in [WASM_PLUGINS.md](WASM_PLUGINS.md). The host allows only the
services a plugin lists in `requires`. Examples in `examples/process-plugins/`:
`word_tools.py` (two tools), `tool_guard.py` (denies and redacts through the
tool hooks), `todo_board.py` (a Web UI panel):

```toml
[[plugin]]
use = "process"
id = "word-tools"
config = { program = "python", args = ["examples/process-plugins/word_tools.py"] }
```

**Personal plugins** (`plugin-builder` feature): when you ask for a RAH plugin, the model writes a
process plugin in Python or Node.js (standard library only) with
`plugin-builder`. `plugins.save` checks it and writes it to `plugins/<name>/`
in the data directory. Saving asks first and never mounts or runs anything.
The builder's `dir` defaults to `plugins`; relative values are resolved against
the data directory. With the normal `~/.rah` data home, use `dir = "plugins"`
or omit it. `dir = ".rah/plugins"` explicitly selects `~/.rah/.rah/plugins`.
Changing `dir` does not move saved plugins or update existing process mounts;
back up the configuration and migrate those paths together when relocating.
You manage them in the **My plugins** panel of the Web UI
(`plugin-builder/plugins`, [ADR 0073](adr/0073-personal-plugins-managed-from-their-panel.md)),
without editing `rah.toml` or restarting:

| In the panel | Does |
|---|---|
| **Manage → Enable** | Shows the tools with their permissions; once you tick that you read the files, starts the plugin, assigns its tools in the policy and writes both to `rah.toml`. |
| **Reload** | After the model changed an enabled plugin, the earlier save keeps running until you reload. A plugin that does not start again is left disabled. |
| **Disable** | Stops it and removes its entry and assignments from `rah.toml`. The files stay. |
| **Delete** | Disables it, writes a backup of it, then deletes its directory. You type its name to confirm. |
| **Back up all** / **Restore** | Writes every plugin to a new file in `plugins/backups/`; restore picks one from a list. A restored plugin is not enabled. |
| **Export** / **Import** | A bundle file at a path you choose, to move plugins to another machine. |

Without the Web UI, each plugin's `mount.toml` lists the `[[plugin]]` entry
and the policy assignments to add to `rah.toml` by hand.

## Context and prompts

`context-default` keeps a window of the newest history. Without `system` or `system_file` it
sends a built-in agent prompt and appends the operating system, workspace,
date and how `shell.exec` runs programs
([ADR 0065](adr/0065-built-in-agent-prompt-and-environment.md));
`system = ""` sends none and `environment = false` leaves the facts out.
The built-in prompt asks for fresh reads when the user requests a file,
targeted searches for individual values and batched independent read-only
lookups. Each tool call still passes through the normal policy checks.

### History window

`context-default` uses the model's context window in tokens. A configured
`context_window_tokens` takes precedence over the provider's detected
capacity. Requests for a different model do not inherit this capacity.
With unknown capacity and no overrides, the fallback is 200 items and
200,000 UTF-8 bytes. The current turn stays intact even when it exceeds
the history window. The session log keeps the complete history.

Set **History limit (estimated tokens)** in the assistant settings or use
`max_history_tokens` to override just the history budget. For example,
this leaves space outside the history for other input on a larger model.

```toml
[[plugin]]
use = "context-default"
config = { max_history_tokens = 32768 }
```

The legacy `max_chars` override still counts UTF-8 bytes. Choose either
`max_history_tokens` or `max_chars`. An explicit `max_items` independently
limits messages, tool calls and results. Otherwise the item ceiling follows
the token window, allowing at least one item and counting at least 12
tokens of framing per item. When the compactor is mounted it tries to
summarize complete turns before the window omits them, even below the
normal compaction trigger. If only the window is exceeded it summarizes
just the turns that would be lost. Without compaction, or if summarizing
fails, the window still bounds the request.

For `shell.exec`, `context-default` limits each stdout and stderr preview to
`shell_output_bytes` (4,096 bytes each, including JSON escaping), starting
with the first model request after the call. A termination error with partial
output gets one text preview. RAH keeps the beginning and end, marks the
omitted bytes and preserves the exit code or termination warning. Positive
values below 512 use 512 bytes. Set `shell_output_bytes = 0` to disable these
previews. The session retains the output captured by the sandbox.

`diff_output_bytes` limits each large `repo.diff` preview in the model
request to 8,192 bytes by default. The preview keeps the start and end
and marks the gap. Request a smaller [range](#reading-files-and-diffs)
to see omitted lines. Positive values below 512 use 512 bytes. Zero
disables this preview. The session retains the original tool result.

Tool results from before the previous turn are also shortened to
`earlier_result_bytes` (1,000) each, keeping whole lines from the start
and the end with a note of how much was omitted between them. Changing old
context makes the provider process everything after it again, so RAH waits
until this removes at least 40,000 bytes and then shortens whole turns together.
This rule skips user and assistant messages, tool arguments, loaded skills
and the current and previous turns. Set `earlier_result_bytes = 0` to disable
it. These previews run before `context-compact` measures the history.

Once history needs trimming, `window_step_items` (default 40) groups the
oldest items so consecutive requests can reuse the same beginning. For
example, with four small items per turn the fallback window drops ten
complete turns together, then grows again for nine turns. This reduces
how often a provider must process a new prefix. Set `window_step_items = 20`
to drop five such turns at a time and keep more history after each cut.

The step is capped at a quarter of `max_items` plus the first turn's size
if that turn fits within a quarter of the window. The first evicted turn
already fell outside the exact window. Cuts fall on user messages.
RAH keeps the last preceding turn if it fits. If grouping would discard
more than a quarter of the items that fit (rounded up) or more than 10% of the byte
budget in extra history, RAH halves the step until a group fits or uses
the exact window. Set `window_step_items = 1` in the plugin configuration to
keep every complete turn that fits. Zero also disables grouping. Retries
after a provider context overflow use the exact smaller window.

### Choosing continuation settings

| Use case | Setting | Default |
| --- | --- | --- |
| General chat, coding or open-ended work | Leave both experimental reminders off. | Both off |
| Track a goal and tasks across sessions | Enable the optional To-do feature. | `auto_update = true` when mounted |
| Advance one saved item per short follow-up | In To-do, enable `sequence_reminder` and keep `auto_update` on. | Off |
| Follow a conversational list without saving tasks | In context-default, enable `continuation_hint`. | Off |

The two reminders work independently. Enabling the conversational
reminder also affects recognized plain-text and no-tools instructions,
including on the first turn. If both reminders are on, a saved task
can take precedence when the task tools are available. A recognized
no-tools instruction can prevent those tools from being offered.

### Saved task state

Add `"todo"` to the existing `features` array or enable **To-do** in
Settings. The To-do view and `todo.read` show the last saved state for the
open session.

With `auto_update` enabled (the default for this optional plugin), the model
receives instructions to save multi-step work with `todo.write`, replace
outdated decisions and record cancellations or confirmed progress. It
should skip unchanged plans, casual chat and unrelated questions. Each
write is a normal model tool call subject to policy. A model may miss a
change, so check the To-do view before relying on a saved plan.

With automatic updates, **Possible unsaved correction** in the To-do view
or `todo.read` means a completed turn appeared to acknowledge an edit
that the saved plan may be missing. Check the list and restate the
missing edits. RAH does not retry writes. If you have reviewed the list
and want to keep it as shown, send `Keep the saved plan`, `保留原計畫` or
`保留原计划` as a separate message. The warning clears when that turn
completes. A model reply alone cannot confirm this choice.

This check uses the session log and common English and Chinese phrases.
It looks for an edit mentioning the plan or a saved item label, followed
by a reply such as READY or 已更新. It can miss paraphrases or flag a
request that intentionally left the list unchanged. A changed list does
not guarantee the edit was applied correctly.

Set `auto_update = false` in the `todo` plugin configuration to omit those
instructions and warnings. The tools, view and short continuation reminder remain
available. This setting does not block model-initiated tool calls.

For example, a complete `todo.write` input can look like this.

```json
{
  "goal": "Prepare the festival cards",
  "decisions": ["Use Willowmere for the guest network"],
  "todos": [
    {"content": "Locker card", "status": "completed"},
    {"content": "Lunch card", "status": "cancelled"},
    {"content": "Network card", "status": "pending"}
  ]
}
```

Ordinary writes replace the entire state. Omit superseded decisions. Send
`{"todos":[]}` alone to clear it. The goal and up to 12 decisions are
optional. Each text field holds up to 300 characters. The list holds up to
50 steps, including `in_progress` steps. Cancelled items stay visible and
are excluded from the completion count.

After restart or a fork, the plugin rebuilds state from successful writes
in that session's log. A write counts only when its result matches both
the turn and call ID and reports success without an uncertain effect.
The saved data can outlive the model's recent history. When the reader
is offered and a nonempty write is present
before trimming, the short commands below get a request-only reminder to
use `todo.read`. It takes precedence over the generic continuation hint.
Normal tool permissions apply. Later user instructions override saved notes.

For experiments with ordered answers, set `sequence_reminder = true` in
the `todo` plugin configuration. It defaults to false and requires
`auto_update` and both task tools. Ask the model to save a goal that says
to mark each answer completed and specify what to return at the end.
The planning instructions ask the model to keep each label and value
stable and record progress in the status field. This lets the plugin
recognize which item changed even after earlier turns leave the window.
For a list or sequence, end the planning or edit message with a separate
sentence such as `Wait for next.` or `請等待下一步。`. The plugin then asks
the model to acknowledge the plan and wait. It can quote the first simple
completed pair from the message, such as `Gate: A-7` in `Gate: A-7 is done.`,
to help preserve the label. Check the saved list before continuing.

When the plugin recognizes a correction to a saved plan, it reminds the
model to check the list and save the edit before acknowledging it. The
reminder gives the item count and keeps the goal and decisions separate
from the steps. It stops after a write attempt, including a failed one.

The reminder asks the model to record progress before replying. When the
first unfinished item alone changes to completed, the next model request
highlights that item in the tool result. For `Label: Value` or `標籤：值`,
the result also shows the current value separately, preserving punctuation.
If the last saved continuation left one item unfinished, a matching list
read reminds the model to complete that answer before returning the end
message on the following request, when the goal calls for this behavior.
These hints do not modify the session log or rewrite the model's answer.

With both `sequence_reminder` and `auto_update` enabled, a bare continuation
such as `next`, `go on` or `continue` must preserve an existing nonempty list's size,
order and item text. Whitespace differences are ignored. Only the first
unfinished item in list order at the start of the turn may advance. It
can move from pending to in progress or completed, or from in progress
to completed. This limit applies across all writes in the turn. To change
the list, cancel or reopen work, or complete several steps at once, ask
explicitly in a separate message.

An unresolved correction pauses these continuations across restarts.
The plugin rejects progress writes even if the model skipped `todo.read`.
When the model reads the list on a paused continuation, the request
includes the warning in place of the stale list and asks for clarification.
The To-do view and explicit list queries still show the saved items.
For simple labelled edits such as `Change Entrance to Foxglove and cancel
Parking`, both changes must appear in the saved list. Updating an unrelated
step does not resolve them. More complex wording can require manual
confirmation. This guard controls To-do progress only. It cannot prevent
the model from repeating a value it already saw.

After a rejected progress write, the reminder asks the model to report
that it could not confirm the update. If the completed turn still gives
the pending item's text or value, **Progress not saved** appears in the
To-do view and `todo.read`. Protected continuations pause across restarts.
The plugin does not assume that seeing an answer means the item is done.

- If you received the answer, explicitly ask to mark that item completed.
- To repeat the item, send `Keep the saved plan` (or `保留原計畫`), then
  send `next` separately.

This check recognizes short, matching answers. It can miss a value
embedded in a longer explanation. Check the transcript and saved list
if the outcome is unclear.

On a protected continuation, omitting `goal` keeps the saved goal. Omitting
`decisions` or sending an empty array keeps the saved decisions. A supplied
goal or nonempty decisions array replaces that field in full. Include all
decisions that still apply. To remove a goal or clear decisions, request
that edit explicitly. Ordinary writes and older log entries keep their
original replacement behavior.

The plugin checks the logged call and latest user input in its turn. A
rejected write leaves the list unchanged. The model can read the list and
submit a corrected update in the same turn. The check requires a session
log and matching tool call. It does not validate free-form goals or
decisions, or verify that the reported work actually happened.

For these protected continuations, a successful `todo.write` proposes an
update. The To-do view and `todo.read` keep showing the previous list until
RAH logs a nonempty assistant message after the write and records the
same turn as completed. Failure, cancellation or an interrupted log leaves
the previous step available on the next request. This rule also applies
when reopening or forking the session. Explicit edits still take effect
immediately. No external action is undone or retried.

For ordered items written as `Label: Value` or `標籤：值`, **Possible answer
mismatch** means the reply matches the value of a different item. For
example, if item 2 was marked completed but the model returned item 4's
value, the To-do view and `todo.read` identify both positions. Check the
transcript and explicitly reopen the item if needed. The warning does
not change progress or run another tool.

This check uses the last nonempty assistant message after a protected
write in a completed turn. It recognizes a value alone or with its label,
ignoring common surrounding quotes, Markdown emphasis and final punctuation.
It skips ambiguous values, unmatched answers and free-form explanations.
The warning survives restart and clears when the saved plan changes.

Completion confirms that RAH saved a reply. A disconnected client might
miss that reply. Check the transcript before requesting another step.

### Short continuation requests

Set `continuation_hint = true` in `context-default` to enable an experimental
reminder (off by default). The plugin appends
a reminder to the latest user input in the model request when it consists
of `next`, `go on`, `continue`, `please go on`, `please continue`, `繼續`,
`继续`, `請繼續`, `请继续` or `下一步` and an earlier user input remains
in context. Matching ignores ASCII case, surrounding whitespace
and trailing periods or exclamation marks. Longer requests get no
continuation reminder.

The same setting also reinforces explicit plain-text requests such as
`Reply in plain text.`, `Plain text only.` or `請用純文字回答。`. A plan
can define a quoted start command, for example `When I say 'start reports',
send the first value. Print each value as plain text.` The reminder applies
on the start command and its short follow-ups. It asks the model to omit
Markdown decoration while preserving literal characters. It does not
strip markup from streamed responses or change the session log. A new
task or an explicit `Use Markdown instead.` ends the reminder for that series.

With this setting enabled, a separate sentence such as `Do not use tools.`,
`Please don't use any tools.`, `Answer without tools.` or
`請不要使用任何工具。` removes the tool definitions for that request
and its standalone follow-ups. A new substantive request starts a new
series. An explicit `You may use tools.` or `可以使用工具。` lifts the
restriction subject to the normal permission checks.

To apply a restriction to a named sequence, use `Never use tools for reports.`
and later `Start reports` or `Begin reports`. The full name must match.
Use `You may use tools for reports.` to change the rule for future starts.
In Chinese, use `製作報表時，請不要使用任何工具。` followed by `開始製作報表`.
The plugin checks user input and guidance before both automatic
summarization and window trimming. If the supplied history already
contains only a summary of the restriction, the plugin cannot verify
it. Other phrasings may also be missed. Use the permission policy for
persistent restrictions.
The continuation plugin ignores lines inside fenced Markdown code
examples when matching tool and formatting instructions. The model
still sees the original example.
Both built-in loops reject unsolicited tool calls when a request offers
no tools, even if the provider sends one anyway.

The reminder asks the model to use the latest corrected value,
skip cancelled or completed work and respect the requested format,
stopping condition and any instruction to avoid tools. Tool permissions
are unchanged. It asks for clarification when
progress is unclear. A saved-task reminder from the To-do plugin takes precedence.

For ordered plain-text replies, a short follow-up can include the newest
name from repeated user corrections. For example, after a plan requesting
the project team name, `We renamed the project team to Silver.` followed
by `The project team is now named Maple.` can supply Maple as a reference.
This requires a visible plan with a quoted start command, an order
instruction and two explicit names for the same subject after the plan.
The check handles simple renames with single-token values in a list
introduced by `In order,`, `依序提供`, `依次提供`, `依序回答` or `依次回答`.
It skips the hint if a later mention makes the update unclear, a previous
answer in the series contains one of those names, or an interruption
breaks the direct exchanges. The hint does not decide which item is due.

On a quoted start command, the same option can reinforce the first
field of a comma-separated list. For a request starting with
`In order, return the sample code, color and title.`, two updates about
the same green sample ending in `Its new code is X-1.` and then
`Its new code is X-2.` can supply X-2. Both forms require visible user
messages. They do not recover facts from summaries or fill in missing
updates.

For Chinese lists, use a first field ending in `編號` or `编号` and
separate fields with commas or `、`. For example, send these messages
in order with `continuation_hint` enabled.

1. `請依序提供樣本編號、研究室名稱、集合地點。我說「開始清單」時只回覆第一個值。每次收到「go on」就只回覆下一個值。請用純文字回答。清單時請勿使用工具。`
2. `樣本編號改成 Q-17。研究室改名為白樺。集合地點是南門。`
3. `樣本編號更正為 R-82。研究室名稱改為青杉。`
4. `開始清單`
5. `go on`

The start request can carry R-82 and the follow-up can carry 青杉.
A rename can cross languages when the subject stays the same. For
example, `We renamed the project team to Maple.` followed by
`project team 更名为 Bluebird。` can update `project team名称`.
The following groups also match across updates. Use a complete label
for an identifier. For a named field, append `名稱`, `名称` or `名字`
to the subject in the list.

| Field | Equivalent spellings |
| --- | --- |
| Sample number | 樣本編號, 样本编号, 樣本號碼, 样本号码 |
| Device number | 設備編號, 设备编号 |
| Equipment number | 器材編號, 器材编号 |
| Team | 專案團隊, 专案团队, 項目團隊, 项目团队, project team |
| Laboratory | 實驗室, 实验室 |
| Guest network | 訪客無線網路, 访客无线网络, 訪客 Wi-Fi, 访客 Wi-Fi, guest Wi-Fi network |

To add your own spellings, set `continuation_aliases` in the existing
`context-default` configuration. For example, this creates a new identifier
group and adds 製作組 to the built-in team group.

```toml
[[plugin]]
use = "context-default"
[plugin.config]
continuation_hint = true
[plugin.config.continuation_aliases]
identifiers = [["鏡頭編號", "Shot ID"]]
subjects = [["project team", "製作組"]]
```

Use the complete first field in `identifiers`. In `subjects`, omit the
suffix `名稱`, `名称`, `名字` or the English word `name`. For example,
send these messages in order.

1. `請依序提供鏡頭編號、專案團隊名稱、地點。我說「開始」時只回覆第一個值。每次收到「繼續」就只回覆下一個值。請用純文字回答。`
2. `鏡頭編號改成 X-1。项目团队改名为 Maple。地點是南門。`
3. `Shot ID 更正為 b-22。製作組更名為 BlueSky。`
4. `開始`
5. `繼續`

The reminder for `開始` quotes `b-22` under 鏡頭編號. The reminder for
`繼續` quotes `BlueSky` under 專案團隊.

Each inner array needs at least two distinct spellings. Matching ignores
ASCII case. Use letters, numbers, hyphens and underscores, with a single
space between words. Each word can be up to 64 UTF-8 bytes and the whole
label up to 96. Within each category, keep each spelling in one group.
You can extend a built-in group in one array. Combining different groups
or repeating a spelling causes a configuration error.

If two list fields match the same group, the plugin omits that field's
reminder. A later cancellation using another spelling also suppresses it.
The plugin preserves replacement values exactly. Aliases only affect
these correction reminders when `continuation_hint` is on. They leave the
start command, saved To-do items and session log unchanged.

For unverified sequences the hint counts visible direct replies, including the
reply to the initial request. A new substantive request resets the count.
The count is omitted if the starting request has left the window or
the series contains a missing or blank reply, tool exchange or mid-turn
guidance. The count describes messages only. It cannot establish whether
an answer was correct or an action succeeded.
After two or more visible replies, the hint also asks the model to
separate the last value from the end message when the user requested
one plain value per reply. The plugin leaves the answer text unchanged.
When a plain-text reminder is present, the model also gets a possible
next position. For example, after two replies it checks position three
in the list with cancellations removed. It must check that each reply
actually supplied one value and that every remaining item has a matching
answer before ending. This hint does not update saved progress.

To ask a question or edit the series without advancing it, include a
separate sentence such as `Keep my place.`, `Do not advance.` or
`請不要往下。`. The next continuation excludes that reply from the
count and keeps the series' plain-text and tool restrictions unless
you explicitly change them. A direct lookup, change or cancellation
of a known label in a simple ordered list can also keep your place
without a pause instruction.
An assistant response ending in a question mark suspends the count
unless the exchange was marked as a pause.

For a simple ordered list, the reminder can also identify the next
value after a pause. For example, send these messages in order.

1. `Give the values in order. Gate: Red, Desk: Blue, Hall: Gold. When I say 'start colors', give the first value. Each next gives one value. Print only the value as plain text. After the last value reply DONE. Never use tools for colors.`
2. `start colors`
3. `Cancel Desk and change Hall to Green. Reply only OK.`
4. `next`

The last request includes a hint for Green if the initial reply was Red.
For example, after `start colors` you can ask `What is the value of Hall?`
or `Hall 的值是什麼？`. Even if the model replies Gold, that lookup does
not advance the series. Before any edits the next value is still Blue.
The quoted start command, its plan and the exact label must be available
in the user history. Unknown labels, multiple questions and extra actions
may start a new task.

Other supported forms for step 3 include `Hall is now Green. Please
cancel Desk.`, `Please set Hall to Green and cancel Desk.` and
`請取消 Desk，將 Hall 改成 Green。`. Use an explicit pause for other
interruptions.

You can also send a list on separate lines. For example, send this
entire plan as one message.

```text
請依序提供每個值：
1、入口：Iris
2、櫃台：Elm
3、涼亭：Hazel
4、舞台：Cedar
我說「開始卡片」時只回覆第一個值。每次收到「繼續」就只回覆下一個值。
請用純文字回答。全部給完後再問就只回覆 DONE。卡片時請勿使用工具。
```

Send `開始卡片`. After the reply `Iris`, send
`請將櫃台更正為Violet，取消涼亭。` and then `請問櫃台的值是什麼？`.
That lookup leaves the position unchanged. The next three `繼續`
requests should return `Violet`, `Cedar` and `DONE`.

The same series accepts the following edits without advancing.

| Operation | English | Chinese |
| --- | --- | --- |
| Move a pending item | `Move Hall before Desk.` | `把 Hall 移到 Desk 前。` |
| Insert a new item | `Insert Pass: Blue after Hall.` | `在 Hall 後插入 Pass：Blue。` |
| Restore a cancelled item | `Restore Desk.` | `恢復 Desk。` |

Move and insert accept either `before` or `after` a pending label.
New labels must be unique across the entire series, including answered
and cancelled items. You can use a new label in later edits and lookups.
Cancellation keeps the item's place and its latest value. Restoring it
makes it pending again, even if later items have already been answered.
Answered items stay complete. For example, after step 3 above, send
`Restore Desk. Move Hall before Desk. Insert Pass: White after Hall.`
The next three values are Green, White and Blue.

For a labelled sequence the plugin checks edits against the session
history before automatic summarization and window trimming. When prior
answers match in order, the current request can carry the verified next
value even if the plan leaves the model window. To preserve a literal
end marker, use a single token as in `After the last value reply DONE.`
The plugin reconstructs progress on each request, including after a
restart or a fork. It needs the original plan and exchanges in the
session log. A summary alone cannot establish the next value.

Invalid moves, changes to completed items and attempts to restore an
active item suppress the specific next-value hint. The check does not
modify a saved To-do list.

Ask for values in order, for example `Give me the values in the order
listed`, `請依序提供每個值` or `请依次回答每个值`. Use one block of
2–32 pairs, up to 2,048 bytes. Each label must be unique, ignoring ASCII
case. Both labels and values must be single tokens made up of letters,
digits, hyphens or underscores. Use `:` or `：` between a label and its value.

- On one line, separate pairs with commas, semicolons, `，`, `；` or `、`.
- On separate lines, use one pair per line. Leave the lines unmarked,
  use the same bullet (`-`, `*` or `•`) throughout, or number them from
  one without gaps using a consistent style (`1.`, `1)` or `1、`).

Missing history, a second list, ambiguous edits or mismatched earlier
answers can prevent a specific value hint. Mentioning a label or value
between the plan and its start command can also suppress the hint, since
the list may already have changed. The check does not run tools or
persist a list.

The hint stays with the current turn during tool calls. The session log and later
turns retain the original input. This can reduce prompt cache reuse on
the next turn. In a [local Qwen4 comparison](plans/2026-12-14-review-reliability.md#paired-continuation-measurements-on-2026-12-22),
exact answers on short list follow-ups improved from 4/12 to 12/12,
while median latency rose from 0.35 to 3.81 seconds. Leave the option
off for general use. Consider enabling it for ordered tasks where a
skipped item or a stale value would be especially costly.

### Memory

Ask the agent to remember, list, or forget a note. Specify whether it belongs
to the current project or should apply to every workspace.

- `memory.remember` takes `note` and an optional `scope` (`project` or `global`).
  Save one durable fact or preference per note. Repeating the same note in
  one scope has no effect.
- `memory.list` takes an optional `scope`, `query`, `offset`, and `limit`.
  It searches the stored notes, including those outside the prompt budget.
- `memory.forget` takes the exact `note` text and an optional `scope`. It
  removes matching copies in that scope. Existing session transcripts can
  still contain text from earlier turns.

The default scope is `project` when `memory_dir` is set, or `global` in a
global-only configuration. Preset policy treats listing as a read and both
edits as writes.

The presets keep project notes in `~/.rah/memory/<folder>-<hash>.md`
for the active workspace and share `~/.rah/memory/global.md` across
workspaces. Set `memory_file` to customize the global path. Setting only
`memory_file` enables global memory on its own.

The first turn of a new session includes the active project's unique notes
within the prompt budget. Later turns include project notes with terms
from the current user input or guidance. Global notes are included on
every turn, and a note saved in both places appears once. The combined
`max_memory_bytes` budget defaults to 16,384 bytes, with global notes
receiving space first and newer complete notes preferred within each scope.
Set it to zero to manage notes without including them automatically.
If the model reports a context overflow, the retry leaves out the automatic
memory block to make room for the active turn.

### Request size

Before sizing the catalog, `policy-authority` omits tools explicitly
disabled by a decision or by the effective permission level of an assigned
tool. For example, a read-only session normally skips the write and
execution schemas. Tools requiring confirmation remain available.
`tools.select` itself must be allowed without confirmation. An unassigned
tool with no decision still reports a missing assignment if requested.

Presets use `tool_catalog_bytes = 24000` in `context-default`. When the
serialized catalog exceeds that threshold, the request offers a name index
in `tools.select`, any explicitly named tools and `skills.load` when mounted.
After a successful selection, the next request includes the selected schemas.
The latest selection is always included, even if it exceeds the threshold.
Earlier selections from the same turn stay available, newest first, while
the offered schemas and name index fit within `tool_catalog_bytes`. Overflow
recovery drops these extra schemas. A new user turn clears the selections.
The percentage budget counts the offered schemas after selection. Tool selection and
execution use the normal tool policy. Set `tool_catalog_bytes = 0` to
disable selection and send the full policy-filtered catalog.

When a catalog fits, RAH can still use the index for a lookup naming
read tools such as `fs.read`. The user must name only qualified read tools
(up to eight distinct names), on the first turn or with the same set as
the previous turn. Changing the set keeps the ordinary catalog available
so alternating requests can reuse the prompt prefix. The smaller offer
must save at least half the serialized catalog, including the index,
preloads and selected schemas. Other read tools with the same prefix
(such as `fs.list` and `fs.grep`) join the offer if they fit together
within that limit. A task needing a deferred tool may take an extra
selection round.

With selection enabled, `context-default` can also offer read-only tools before
the model selects them. The presets look for these keywords in the current
user message or follow-up guidance and offer the available tools.

| Keyword | Tools |
| --- | --- |
| Blender | `blender.scene_info`, `blender.scene_objects`, `blender.session`, `blender.stage_info` |
| Maya | `maya.scene_info`, `maya.scene_nodes`, `maya.session`, `maya.mesh_info` |

Matching ignores ASCII case and treats ASCII letters, digits and underscores
as word characters. An attached release year from 2000 through 2099 also
matches, so `Maya2025` and `Maya 2025` both work. Tool results and earlier
turns do not trigger a match. The keyword controls which schemas are offered.
It does not choose the installed application version.

The `tool_preload` table maps each keyword to an ordered list of tool names.
A key containing a period matches an exact tool name in the current user
message, follow-up guidance or latest successful selection. For example,
the presets include `"repo.list" = ["fs.read"]` and `"fs.list" = ["fs.read"]`
so the model can read a file after listing its directory. Preloaded tools
do not trigger additional rules.
Only available definitions marked `read` or `none` qualify. Selected tools
take priority, and optional schemas must fit the catalog budget. Preloading
does not run a tool or grant permission. To disable the Blender rule in a
preset, override its list in the existing context configuration.

```toml
[[plugin]]
use = "context-default"
config = { tool_preload = { blender = [] } }
```

Both loops keep calls from one model response together in the next request.
Tools still run individually through policy and each result is logged before
the next call. Older logs without batch information retain their original order.
Plan mode keeps its active instruction outside the sliding history window.

For structured paginated tool results, `context-default` keeps up to 3 KiB
of item data per page and 8 KiB per request, prioritizing newer pages.
Shortened pages report the omission in `rah_page_preview` and retain the
original paging offsets. The complete pages remain in the session log.

In the standard user configuration, turn off Compact in **Settings → Features
& display** or set `compact = false` in `rah.toml`. A distribution that lists
its own plugins can enable the feature through `features = ["compact"]`.
The `compact` feature (`context-compact`) summarizes the old part of a long
conversation with the model once it passes `trigger_chars`, keeping the
newest `keep_chars`. To trigger at a percentage of the model's context window,
enter a whole number from 1 to 100 in **Settings → Features & display →
Compact at context usage (%)**, or set `trigger_percent` in the
`context-compact` plugin configuration. The percentage applies to model
capacity, independently of a smaller history override. For 262,144 tokens
and an 80% trigger the budget is 209,715 estimated input tokens. The
history window and compactor use the same estimate, rounding each message
up at two UTF-8 bytes per token, counting tool output at one byte per token
and including message framing and call metadata. The percentage check also
counts system text and the selected tool definitions. A final check can
shorten large results before sending. Provider templates and tokenizers
determine the actual count.

For local Strata, RAH can check an estimated token excess before shortening
history, summarizing it or reducing the assembled prompt. This is automatic
for a loopback Chat Completions base URL with the `llamacpp` provider or a
custom provider when the selected model's exact ID in `/models` has
`owned_by = "strata"`. A manually configured capacity can still require a
catalog lookup to identify the server. To disable these extra requests,
set `strata_count_tokens = false` under `[model_options]`.

The check posts the candidate messages, including tool results, and offered
tool definitions to `<base_url>/messages/count_tokens`. A request can be
checked again after system text or tool definitions change. RAH reuses up
to four recent counts and skips counting when the estimate already fits.
If the count fits the token budget, RAH can keep the input. Explicit item
and byte limits still apply. The counter uses the Messages format, so it
can differ from Chat Completions usage. An invalid reply, timeout (1.5 s)
or unavailable counter leaves the estimate in effect. Failed probes back
off for 60 seconds. Normal provider overflow recovery remains available.

The percentage can reduce the amount of recent history kept. An empty field
or unknown window uses `trigger_chars`. RAH caches summaries in `storage`
for reuse and keeps the complete session log. When a provider says a request does not fit,
`context-compact` can summarize more and `context-default` can narrow the
history and shorten tool results, including results from the current turn.
This also applies when Chat Completions reports a truncated generation whose
usage points to context exhaustion.
HTTP providers check the complete serialized JSON body against a 32 MiB
limit. The loop can make up to three smaller resends without re-running tools
(ADR 0052) and verifies progress using the provider's encoded body size when
available. Input token counts still come from the provider.
A busy or rate-limited model is retried by the loop (`retries`,
`retry_delay_ms`).
These settings also govern interrupted llama.cpp and Chat Completions
responses. The loop retains the completed tool results and discards the
interrupted attempt's partial response. Chat Completions can retry an invalid
tool-call response once. The correction follows the original messages and
stays out of the session log. If a rejected name exactly matches a deferred
catalog tool, the correction shows how to select it using the current catalog.
The rejected call is discarded. The model must issue a new valid call to use
a tool. When tools are disabled, a rejected call instead gets one request
for a plain-text answer if retry budget remains. Tools stay disabled. A
second rejection ends the request.

Both built-in loops stop offering tools after three consecutive rounds that
only repeat previously seen calls with the same results. They ask the model
to answer from the work already done. Changed arguments or results count as
progress. If a call may have changed external state, a repeat of that
uncertain call within the turn is skipped and the loop asks for a final answer.
The check includes arguments after input repair. When a result has an
uncertain effect, the model sees a warning with the result both during the
turn and when the history is rebuilt. The saved tool output stays intact.

The `instructions` feature (`context-instructions`, ADR 0061) gives the model
the workspace root's `AGENTS.md` on every request. `names` changes the file
names looked for and `files` adds your own (relative to the data directory).
The text grants nothing, and a repository you did not write can use it to
steer the model ([SECURITY.md](SECURITY.md)).

With the `skills` feature (`skills-fs`), skills live in
`~/.rah/skills/<name>/SKILL.md`, are listed to the model and loaded on demand
with `skills.load`. Use the directory name to manage a skill:

```powershell
rah skills add review-rust
rah skills add release-check --file .\release-check.md
rah skills delete review-rust
```

`add` creates an editable template or copies the supplied UTF-8 Markdown
file. An imported front-matter `name`, when present, must match the directory
name. Add refuses to overwrite an existing skill. Delete removes `SKILL.md`
and removes its directory if empty. Both commands use the configured
`skills-fs.dir` or the data home's `skills` directory. With the `skills`
feature enabled, changes are visible on the next model request.

In the Web UI or desktop app, open **Settings → Skills** and turn on
**Enable skills**. Enter a skill name and Markdown instructions, then choose
**Add skill**. Each installed directory has a **Delete** button that asks
for confirmation. Turning off Skills keeps the installed files.

Under **Skill packages**, enter a public GitHub repository such as
`https://github.com/obra/superpowers` and choose **Preview package**. Select
skills, then **Install selected skills**. The import uses the exact commit
shown in the preview. Each selected `skills/<name>/` directory and its
companion files are kept together in one ZIP under the skills directory's
`.packages` folder. **Remove package** removes that installation. Local skills
and other repositories can use the same directory names.

Package skills appear as `owner/repo:name`. The model can use `skills.load`
with a relative `path` to read a UTF-8 companion file. Binary attachments
are retained in the ZIP. Downloads and selected uncompressed content are
limited to 16 MiB each. The configured skill text limit also applies.

For `obra/superpowers`, selecting `using-superpowers` offers **Include
Superpowers startup instructions**. RAH supplies that skill's body in model
context from the first request onward, including resumed conversations.
This implements the upstream SessionStart context injection in Rust.
Imported shell scripts and provider-specific hooks remain inert.

The `scheduler` feature (`scheduler-basic`) runs
background jobs, and `agent.delegate` hands a task to a subagent in its own
session.

## Diagnostics

The `telemetry` feature (`telemetry-log`) writes one JSON line per turn, model request
and tool call to `~/.rah/telemetry/<date>.jsonl`, with durations, policy
decisions and token usage, never message text or tool output (ADR 0040).
Model-request records include `first_text_ms` and, when reasoning is signalled,
`first_reasoning_ms`, each measured from the request-start event. Compare them
to distinguish time waiting for provider progress from time waiting for visible
text. They include any request retries; they are not server-only inference times.

The `lsp` feature tells a language server about every file a write tool
changed and appends the errors to the tool's output (ADR 0048): it tries
`rust-analyzer`, `typescript-language-server`, `pyright-langserver`, `gopls`
and `clangd`. The `format` feature runs `rustfmt`, `gofmt`, `ruff` or `black`
(where `pyproject.toml` configures them) and `clang-format` (where
`.clang-format` exists) and tells the model which files changed (ADR 0053).
A default server or formatter that cannot start is skipped and reported once
(ADR 0057). `servers` and `formatters` add others or disable one:

```toml
[[plugin]]
use = "format-on-write"
config = { formatters = { zig = { command = ["zig", "fmt", "$FILE"], extensions = [".zig"] } } }
```

The optional [offline LSP bundle](LSP_PACKAGING.md) supplies Rust, TS/JS,
Python and C/C++ servers beside RAH, without changing explicit server commands.

When `lsp` is enabled, Web and Desktop also show an **LSP** status-bar indicator.
Hover for a server summary; click it to open the per-server status page. States
include idle, starting, checking, ready, diagnostics, timed out, failed,
interrupted and disconnected. Servers start only after a matching RAH write;
idle does not mean the language server was tested or found on PATH. Ready means
a server replied, not that the entire project passed validation. Results cover
the most recent file check per server across sessions in that workspace. A
timeout remains an unknown result. Unmounting the plugin removes its indicator.

## Model providers

`model-chat-completions` speaks `<base_url>/chat/completions`, served by
DeepSeek, Ollama, vLLM, llama-server and many gateways. Through
`openai-compatible`, `model_options` sets `base_url`, `api_key_env`,
`max_tokens` and `temperature`:

```toml
model = "openai-compatible/qwen3:8b"

[model_options]
base_url = "http://127.0.0.1:11434/v1"
```

Set `effort` with **Settings → Model → Effort**, the **Effort** status item,
or `/effort <level>`. In Web and Desktop, `/effort` opens the picker.
**Model default** or `/effort default` clears the override. Chat Completions
sends an explicitly selected level as `reasoning_effort`, which takes
precedence over `enable_thinking`. Supported choices depend on the server and
model. The DeepSeek preset lists `none`, `low`, `high`, and `max`.

`base_url` (and `model-llamacpp`'s `endpoint`) may be HTTPS or plain HTTP,
including the local network, but a key is sent only over HTTPS or to
loopback, so it never crosses the network in clear text. Reasoning is not sent
back in later requests, so a thinking model that requires it between tool
calls may reject the request.

For local Strata Qwen4, a follow-up can be much faster when the server can
reuse the previous answer as part of the next prompt. In a
[local comparison](KNOWN_ISSUES.md#strata-qwen4-can-reread-an-entire-prompt-after-a-reasoning-response),
requests following a reasoning response often lost that reuse. For repeated
lookups, you can try **Settings → Model → Effort → none** on a supporting
server. Check answer quality on your own tasks and restore your previous
effort for tasks that need it. Changing effort can itself invalidate a
cached prefix. RAH does not change effort to obtain cache hits.

For llama.cpp or another server/template supporting
`chat_template_kwargs.enable_thinking`, `model-chat-completions` accepts the
optional boolean `enable_thinking`. Leave it unset to use the server's default.
For example, explicitly opt out of thinking for local Chat Completions requests:

```toml
model = "openai-compatible"

[model_options]
base_url = "http://127.0.0.1:8080/v1"
enable_thinking = false
```

This can reduce generated reasoning and response latency, but can lower answer
or tool-use quality. It is not a general guarantee of a fast response and does
not fix template-driven history/cache changes. Support depends on the server
and model template; other servers may ignore or reject it. This option applies
to the Chat Completions plugin, not `model = "llamacpp"` (the Responses plugin).
It changes the individual request, not global server properties.

`model-anthropic` also takes `max_tokens`, `effort` (`low` to `max`) and
`refusal_fallback`. Without an Anthropic key it can run against
llama-server's Anthropic-compatible endpoint (`endpoint =
"http://127.0.0.1:8080/v1/messages"`, `api_key_env` pointing at any non-empty
variable).

The model plugins are tested against deterministic loopback fixtures;
`model-chat-completions` was also run against a live llama-server. The live
OpenAI, Anthropic and DeepSeek APIs have not been verified.

## Data directory

Sessions (`sessions/`), plugin storage (`storage/`), memory notes, skills,
telemetry, personal plugins and `rah.toml` live in one directory, `~/.rah`,
whichever directory `rah` starts in. `--data-dir <dir>` or `RAH_HOME` moves
it. A relative data path in a configuration (`dir`, `memory_dir`,
`memory_file`) is relative to the data directory.

`storage-fs` provides the `storage` service (ADR 0041): each plugin keeps
entries under its own id, one file per entry in `~/.rah/storage`. Process and
WASM plugins that list `storage` in `requires` can keep state there.

## Advanced: plugin entries

The user keys cover most setups. Under them, a configuration is a list of
plugins, and a file with user keys can change that list with `[[plugin]]`
entries and `remove`, as the Web UI does:

```toml
model = "anthropic/claude-sonnet-5-5"
remove = ["session-titles"]        # drop base plugins by instance id

[[plugin]]                         # in the base: changes it in place
use = "loop-react"
config = { max_rounds = 8 }

[[plugin]]                         # tables merge, so the base's assignments stay
use = "policy-authority"
config = { tools = { "mcp.files.*" = "read" } }

[[plugin]]                         # not in the base: added before the frontend
use = "tools-mcp"
id = "mcp-files"
config = { server = "files", program = "my-mcp-server", tools = { read_file = "read" } }
```

A changed plugin keeps the base configuration except the keys written: tables
merge key by key, and a string, number or array replaces. `replace = true` on
an entry starts that plugin's configuration over. To swap a plugin for
another kind, `remove` it and add the new one; `id` names a second instance.

The composition order is fixed: the base, then `model`, `permissions` and
`root`, then `remove` and the entries, then `features`. `rah config check`
reports every configuration problem before anything starts
([ADR 0059](adr/0059-check-every-configuration-before-boot.md)).

A file without user keys is read as before: `extends = "<preset>"` with
changes ([ADR 0058](adr/0058-distribution-file-extends-a-preset.md); presets
`default`, `dev`, `minimal`, `openai`, `anthropic`, `deepseek`), or the whole
plugin list. The Web UI does not write such a file. Leaving
`policy-authority` out runs tool calls unguarded, and `rah` warns
`UNGUARDED` at every start.

```toml
# The whole list: nothing is added for you.
[[plugin]]
use = "policy-authority"
config = { allow = ["none", "read"], ask = ["write", "execute"], tools = { echo = "none", "fs.*" = "read" } }

[[plugin]]
use = "session-jsonl"

[[plugin]]
use = "tools-builtin"

[[plugin]]
use = "model-mock"

[[plugin]]
use = "loop-react"

[[plugin]]
use = "frontend-cli"
```

## Repository discovery

`repo.list` and both modes of `repo.search` operate on Git-tracked files.
The default scan includes source, manifests, documentation and extensionless
files across languages. It skips common dependency, cache and build paths.
Examples include Python virtual environments, JavaScript dependencies and
framework caches, Rust `target`, Gradle and CMake build paths, .NET output
directories under `bin/Debug/net*` and `obj/Release/net*`, and SwiftPM
`.build`. It also skips compiled artifacts and source maps such as `.dll`,
`.exe`, `.so`, `.class`, `.beam` and `.js.map`. These path rules match
case-insensitively at any depth.

- Supply `extensions` to focus a call on any language or combination of
  formats. For example, `repo.list {"depth":4,"extensions":["c","h","cpp","hpp"]}`
  or `repo.search {"mode":"text","query":"import","extensions":["ts","tsx","js","jsx"]}`.
- Use `.gitattributes` to mark custom generated output or vendored dependencies
  with `linguist-generated` or `linguist-vendored` (set or `=true`). For
  example, `third_party/** linguist-vendored`. Generic directories such as
  `build`, `bin`, `dist` and `vendor` may contain project source and are
  scanned unless a more specific rule applies.
- Set `"include_excluded":true` to bypass the exclusions for a call. An
  explicit `extensions` allowlist still applies.

To customize defaults, set `skip_dirs` and/or `skip_extensions` in a
`tools-repo` plugin entry. Each supplied array replaces its corresponding
default rules of that kind. Use directory names without path separators and
extensions without a leading dot. An empty array disables the corresponding
path rules. Git attribute exclusions still apply.

```toml
[[plugin]]
use = "tools-repo"
config = { skip_dirs = ["node_modules", "target", "generated"], skip_extensions = ["dll", "exe", "class", "rlib"] }
```

## Scripts

Windows PowerShell 5.1 or later; if scripts are blocked, run them as
`powershell -ExecutionPolicy Bypass -File .\scripts\start.ps1`.

| Script | Does |
|---|---|
| `scripts\update.ps1` | Installs RAH, LSP and Graphify into `%LOCALAPPDATA%\Programs\RAH`. Uses a checksum-verified combined release ZIP, or a checkout build with prepared runtimes (`-LspRuntime`, `-GraphifyRuntime`). Auto mode builds when the release is older or lacks the combined package. Enables LSP and runs `graphify install --offline`, preserving existing settings and backing up configuration changes; sessions stay untouched. `-DataDir` / `-Config` select another profile. `-Force` closes a running RAH without asking; `-NoShortcuts` avoids PATH/Start Menu changes on a new install. See [preparation and update details](LSP_PACKAGING.md#update-an-installed-copy). |
| `scripts\start.ps1` | For development: runs `rah` from the checkout without installing: the Web UI (opening its URL), `-Cli` for the REPL, `-Desktop` for the window, `-InitConfig` to write `rah.toml`. Options: `-Model`, `-Permissions`, `-Config`, `-Root`, `-DataDir`, `-Bind`, `-Mode`, `-Release`, `-NoBrowser`. |
| `scripts\install.ps1` | Alternative to `update.ps1`: `cargo install` into `~\.cargo\bin`; `-Only Web\|Desktop`, `-Shortcuts` for Start Menu entries, `-Uninstall`. |
| `scripts/install.sh` | Linux: installs `rah`, `rah-desktop` and `rah-web`, menu entries and icon; `--only`, `--prefix`, `--no-menu`, `--uninstall [--purge]`. `rah-desktop` needs `libwebkit2gtk-4.1`. |
| `scripts/package.sh`, `scripts\package.ps1` | For releases only: archives (Linux tarball; Windows installer with Inno Setup 6, and a portable zip). |
| `scripts\check.ps1` | The validation suite, with browser tests when Edge or Chrome is found; `-Quick`, `-Fix`, `-NoBrowser`. |
| `scripts\sessions.ps1` | Lists deleted sessions, `-Restore <id prefix>`, `-Purge [-OlderThanDays n]`. |
