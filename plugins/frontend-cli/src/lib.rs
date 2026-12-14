//! `frontend-cli`: a terminal REPL.
//!
//! The loop and session services are resolved per use, so other plugins can
//! be swapped while the REPL keeps running. When the REPL ends it emits
//! [`ExitRequested`](rah_api::host::ExitRequested).
//!
//! Configuration: `{ "session": "<id>", "prompt": "<text>", "export":
//! "md|json|trace" }`. With `session` the REPL resumes that session; with
//! `prompt` it runs one turn and exits. `export` (with `session`, without
//! `prompt`) writes that session to standard output in the format
//! (see [`rah_api::session::export`]) and exits without running a turn.
//! `summary` (with `prompt`) names a file the run's JSON summary is written
//! to, even when the turn fails: how it ended, wall time, model requests and
//! retries, summed token usage (a count no provider reported is `null`) and
//! the turn's tool calls with how many failed, are `uncertain` or have no
//! recorded result.
//!
//! The plugin answers `tool.approval`: while a turn runs, a policy `Ask` is
//! shown on the terminal and approved only by an explicit `y` or `yes`. End
//! of input, any other answer, or a REPL that is no longer running denies it.
//! The answer `a` (or `always`) approves and also allows that tool for the
//! rest of the session without asking again (ADR 0056); a call judged at
//! `execute`, or at no known level, is not offered it (ADR 0074).
//!
//! It also answers `host.interrupt` (Ctrl-C): a running turn is cancelled
//! and the REPL continues. Without a running turn the host exits.
//!
//! `/stop`, `/start` and `/restart` manage plugins through the distribution's
//! `admin` service, when one is mounted. `/changes` and `/undo` list and take
//! back the session's file changes through the `file-undo` service (ADR
//! 0060); the next turn's input starts with a note telling the model.

use std::{
    collections::BTreeSet,
    io::IsTerminal,
    str::FromStr,
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};

use futures::StreamExt;
use rah_api::{
    CancellationToken, KernelHandle, Plugin, PluginError, PluginId, PluginManifest, PluginStatus,
    Scope,
    admin::ADMIN,
    agent_loop::{LOOP, TurnRequest, TurnSteering},
    async_trait,
    hooks::{ApprovalRequest, ToolApproval},
    host::{ExitRequested, Interrupt},
    kernel::PluginStatusChanged,
    model::answer_side_question,
    session::{SESSION, SessionLog, export::ExportFormat},
    tools::describe_image,
    undo,
};
use rah_protocol::{
    AgentEvent, ModelUsage, SessionEntry, SessionId, SessionRecord, ToolContent, ToolEffect,
    ToolOutput,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    sync::{mpsc, oneshot},
};

/// A pending `Ask` confirmation and where to send the answer.
pub type ApprovalPrompt = (ApprovalRequest, oneshot::Sender<bool>);

/// The cancellation token of the turn the REPL is running, if any, and the
/// tools the user allowed for the rest of a session (answer `a`).
#[derive(Clone, Default)]
pub struct RunningTurn {
    token: Arc<Mutex<Option<CancellationToken>>>,
    /// `(session, tool)`. It lives as long as the process: a session that is
    /// started again later asks again.
    allowed: Arc<Mutex<BTreeSet<(String, String)>>>,
}

impl RunningTurn {
    /// Cancels the running turn. Returns whether there was one.
    pub fn interrupt(&self) -> bool {
        match self.lock().as_ref() {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<CancellationToken>> {
        self.token.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_allowed(&self, session: &SessionId, tool: &str) -> bool {
        self.allowed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&(session.to_string(), tool.to_owned()))
    }

    fn allow(&self, session: &SessionId, tool: &str) {
        self.allowed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((session.to_string(), tool.to_owned()));
    }

    /// Registers a new turn; the returned guard clears it when dropped.
    fn begin(&self) -> (CancellationToken, TurnGuard<'_>) {
        let token = CancellationToken::new();
        *self.lock() = Some(token.clone());
        (token, TurnGuard(self))
    }
}

struct TurnGuard<'a>(&'a RunningTurn);

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

pub struct CliFrontendPlugin {
    manifest: PluginManifest,
}

impl CliFrontendPlugin {
    pub fn new(id: impl Into<PluginId>) -> Self {
        Self {
            manifest: PluginManifest::new(id, env!("CARGO_PKG_VERSION"))
                .optional(["loop", "session", "model"]),
        }
    }
}

/// REPL options, also the plugin configuration.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplOptions {
    /// Resume this session instead of creating one.
    pub session: Option<String>,
    /// Run this single prompt and exit.
    pub prompt: Option<String>,
    /// Write `session` in this format (`md`, `json` or `trace`) and exit.
    pub export: Option<String>,
    /// With `prompt`: write a JSON summary of the run to this file.
    pub summary: Option<String>,
    /// List the sessions, newest first, and exit.
    #[serde(default)]
    pub list: bool,
}

impl ReplOptions {
    /// Checks the options against each other; returns the export format.
    fn checked(&self) -> Result<Option<ExportFormat>, String> {
        if self.summary.is_some() && self.prompt.is_none() {
            return Err("`summary` needs a `prompt` to summarize".into());
        }
        if self.list && (self.prompt.is_some() || self.session.is_some() || self.export.is_some()) {
            return Err("`list` cannot be combined with `prompt`, `session` or `export`".into());
        }
        let Some(name) = &self.export else {
            return Ok(None);
        };
        let format = name.parse().map_err(|error| format!("{error}"))?;
        if self.session.is_none() {
            return Err("`export` needs the `session` to export".into());
        }
        if self.prompt.is_some() {
            return Err("`export` cannot be combined with `prompt`".into());
        }
        Ok(Some(format))
    }
}

#[async_trait]
impl Plugin for CliFrontendPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn check_config(&self, config: &serde_json::Value) -> Result<(), PluginError> {
        let options = rah_api::config::parse::<ReplOptions>(config)?;
        options.checked().map_err(PluginError::from)?;
        Ok(())
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let options: ReplOptions = rah_api::config::parse(scope.config())?;
        options.checked().map_err(PluginError::from)?;
        let kernel = scope.kernel();
        let (prompts, approvals) = mpsc::channel::<ApprovalPrompt>(1);
        scope.hook_bail::<ToolApproval, _, _>(0, move |request| {
            let prompts = prompts.clone();
            async move {
                let (reply, answer) = oneshot::channel();
                prompts.send((request, reply)).await.ok()?;
                Some(answer.await.unwrap_or(false))
            }
        });
        let running = RunningTurn::default();
        let interrupts = running.clone();
        scope.hook_bail::<Interrupt, _, _>(0, move |()| {
            let handled = interrupts.interrupt();
            async move { handled.then_some(()) }
        });
        let id = scope.id().clone();
        scope.spawn(async move {
            // The hooks above take effect when `apply` returns. A `--prompt`
            // turn started before that finds no approver and is denied.
            until_active(&kernel, &id).await;
            let interactive = std::io::stdin().is_terminal();
            let stdin = BufReader::new(tokio::io::stdin());
            let stdout = tokio::io::stdout();
            let repl = run_repl_with_input(
                &kernel,
                stdin,
                stdout,
                options,
                Some(approvals),
                running,
                interactive,
            );
            let code = match repl.await {
                Ok(code) => code,
                Err(error) => {
                    eprintln!("rah: terminal I/O failed: {error}");
                    1
                }
            };
            kernel.emit(&ExitRequested { code });
        });
        Ok(())
    }
}

/// Waits until plugin `id` is active, so its hooks are registered. If it never
/// gets there, its scope is disposed and the waiting task with it.
async fn until_active(kernel: &KernelHandle, id: &PluginId) {
    let changed = Arc::new(tokio::sync::Notify::new());
    let waker = changed.clone();
    // `notify_one` keeps a permit, so a change between the check and the wait
    // is not missed.
    let _subscription = kernel.subscribe(move |_: &PluginStatusChanged| waker.notify_one());
    while kernel.status(id) != Some(PluginStatus::Active) {
        changed.notified().await;
    }
}

/// Slash-prefixed input that is a turn for the model, not a REPL command
/// (`model-mock` reads these).
const TURN_COMMANDS: [&str; 2] = ["/call", "/notool"];

/// REPL commands: usage and description, as `/help` lists them.
const COMMANDS: [(&str, &str); 19] = [
    ("/new", "start a new session"),
    ("/sessions", "list sessions"),
    ("/resume <id>", "switch to a session"),
    (
        "/fork <seq>",
        "fork the current session after record <seq> and switch to it",
    ),
    (
        "/rename [title]",
        "rename the current session (no title clears it)",
    ),
    ("/history", "show the current session log"),
    (
        "/effort [level]",
        "show or set the model's reasoning effort",
    ),
    (
        "/btw <question>",
        "ask a side question using the session history",
    ),
    (
        "/changes",
        "list the file changes of this session that /undo can take back",
    ),
    (
        "/undo",
        "undo the newest file change of this session, if no file changed since",
    ),
    ("/plugins", "show plugin status"),
    ("/stop <plugin>", "stop a plugin, keeping its configuration"),
    ("/start <plugin>", "start a stopped plugin"),
    ("/restart <plugin>", "restart a plugin"),
    (
        "/call <tool> <json>",
        "run a turn that requests a tool (mock model)",
    ),
    ("/notool <text>", "run a turn without tools (mock model)"),
    ("/help", "show this help"),
    ("/quit", "exit"),
    ("/exit", "exit"),
];

fn help() -> String {
    let mut text =
        String::from("commands:\n  <text>                run a turn; Ctrl-C cancels it\n");
    for (usage, description) in COMMANDS {
        text.push_str(&format!("  {usage:<21} {description}\n"));
    }
    text
}

/// Commands starting with `prefix`, for hints on unknown input.
fn suggestions(prefix: &str) -> Vec<&'static str> {
    COMMANDS
        .iter()
        .map(|(usage, _)| *usage)
        .filter(|usage| usage.starts_with(prefix))
        .collect()
}

/// Runs the REPL until EOF or `/quit`. Returns the process exit code.
/// `approvals` delivers `Ask` confirmations, answered from `input` while a
/// turn runs. `running` holds the running turn, so it can be interrupted.
pub async fn run_repl<R, W>(
    kernel: &KernelHandle,
    input: R,
    out: W,
    options: ReplOptions,
    approvals: Option<mpsc::Receiver<ApprovalPrompt>>,
    running: RunningTurn,
) -> std::io::Result<i32>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    run_repl_with_input(kernel, input, out, options, approvals, running, false).await
}

async fn run_repl_with_input<R, W>(
    kernel: &KernelHandle,
    input: R,
    mut out: W,
    options: ReplOptions,
    mut approvals: Option<mpsc::Receiver<ApprovalPrompt>>,
    running: RunningTurn,
    interactive: bool,
) -> std::io::Result<i32>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let Some(sessions) = kernel.get(SESSION) else {
        out.write_all(b"error: no session service is mounted\n")
            .await?;
        return Ok(1);
    };
    match options.checked() {
        Ok(None) if options.list => {
            return match sessions.list().await {
                Ok(list) => {
                    out.write_all(session_list(list).as_bytes()).await?;
                    out.flush().await?;
                    Ok(0)
                }
                Err(error) => {
                    line(&mut out, &format!("error: {error}")).await?;
                    Ok(1)
                }
            };
        }
        Ok(None) => {}
        Ok(Some(format)) => {
            let id = options.session.as_deref().unwrap_or_default();
            return match export(sessions.as_ref(), id, format).await {
                Ok(text) => {
                    out.write_all(text.as_bytes()).await?;
                    out.flush().await?;
                    Ok(0)
                }
                Err(message) => {
                    line(&mut out, &format!("error: {message}")).await?;
                    Ok(1)
                }
            };
        }
        Err(message) => {
            line(&mut out, &format!("error: {message}")).await?;
            return Ok(1);
        }
    }
    let mut current = match &options.session {
        Some(id) => match open(sessions.as_ref(), id).await {
            Ok(id) => id,
            Err(message) => {
                line(&mut out, &format!("error: {message}")).await?;
                return Ok(1);
            }
        },
        None => match sessions.create().await {
            Ok(info) => info.id,
            Err(error) => {
                line(&mut out, &format!("error: {error}")).await?;
                return Ok(1);
            }
        },
    };
    line(&mut out, &format!("session {current}")).await?;
    if options.prompt.is_none() {
        line(&mut out, "type /help for commands").await?;
    }

    let mut lines = input.lines();
    if let Some(prompt) = &options.prompt {
        let mut terminal = Terminal {
            out: &mut out,
            lines: &mut lines,
            approvals: &mut approvals,
            running: &running,
            interactive: false,
        };
        let before = match sessions.read(&current).await {
            Ok(records) => records.last().map_or(0, |record| record.seq),
            Err(_) => 0,
        };
        let started = Instant::now();
        let mut stats = TurnStats::default();
        let completed = turn(kernel, &current, prompt, &mut terminal, &mut stats).await?;
        let mut code = if completed { 0 } else { 1 };
        if let Some(path) = &options.summary {
            let records = sessions.read(&current).await.unwrap_or_default();
            let summary = RunSummary::new(&current, stats, started.elapsed(), &records, before);
            if let Err(error) = summary.write(path).await {
                line(
                    &mut out,
                    &format!("error: cannot write the summary `{path}`: {error}"),
                )
                .await?;
                code = 1;
            }
        }
        return Ok(code);
    }

    loop {
        out.write_all(b"> ").await?;
        out.flush().await?;
        let Some(text) = lines.next_line().await? else {
            break;
        };
        let text = text.trim();
        let (command, argument) = text.split_once(' ').unwrap_or((text, ""));
        match command {
            "" => {}
            "/quit" | "/exit" => break,
            "/" | "/help" => out.write_all(help().as_bytes()).await?,
            "/effort" => {
                let message = if let Some(admin) = kernel.get(ADMIN) {
                    let argument = argument.trim();
                    match admin
                        .model_effort((!argument.is_empty()).then_some(argument))
                        .await
                    {
                        Ok(effort) if argument.is_empty() => format!(
                            "Model effort: {}. Usage: /effort [default|{}]",
                            effort.level,
                            effort.levels.join("|")
                        ),
                        Ok(effort) => match effort.save_error {
                            Some(error) => format!("Model effort set to {}. {error}", effort.level),
                            None => format!("Model effort set to {}.", effort.level),
                        },
                        Err(error) => format!("error: {error}"),
                    }
                } else {
                    "error: model effort is unavailable without the admin service".to_owned()
                };
                line(&mut out, &message).await?;
            }
            "/new" => match sessions.create().await {
                Ok(info) => {
                    current = info.id;
                    line(&mut out, &format!("session {current}")).await?;
                }
                Err(error) => line(&mut out, &format!("error: {error}")).await?,
            },
            "/sessions" => match sessions.list().await {
                Ok(list) => {
                    for info in list {
                        let marker = if info.id == current { "*" } else { " " };
                        let parent = info
                            .parent
                            .map(|p| format!(" (fork of {} at {})", p.session, p.at))
                            .unwrap_or_default();
                        let title = info
                            .title
                            .or(info.preview)
                            .map(|title| format!("  {title}"))
                            .unwrap_or_default();
                        line(&mut out, &format!("{marker} {}{parent}{title}", info.id)).await?;
                    }
                }
                Err(error) => line(&mut out, &format!("error: {error}")).await?,
            },
            "/resume" => match open(sessions.as_ref(), argument.trim()).await {
                Ok(id) => {
                    current = id;
                    line(&mut out, &format!("session {current}")).await?;
                }
                Err(message) => line(&mut out, &format!("error: {message}")).await?,
            },
            "/fork" => match argument.trim().parse::<u64>() {
                Ok(at) => match sessions.fork(&current, at).await {
                    Ok(info) => {
                        current = info.id;
                        line(&mut out, &format!("session {current} (forked at {at})")).await?;
                    }
                    Err(error) => line(&mut out, &format!("error: {error}")).await?,
                },
                Err(_) => line(&mut out, "usage: /fork <seq>").await?,
            },
            "/rename" => {
                let title = argument.trim();
                let title = (!title.is_empty()).then(|| title.to_owned());
                match sessions.rename(&current, title).await {
                    Ok(info) => {
                        let shown = info.title.as_deref().unwrap_or("(no title)");
                        line(&mut out, &format!("session {current}: {shown}")).await?;
                    }
                    Err(error) => line(&mut out, &format!("error: {error}")).await?,
                }
            }
            "/history" => match sessions.read(&current).await {
                Ok(records) => {
                    for record in records {
                        line(
                            &mut out,
                            &format!("{:>4} {}", record.seq, describe(&record.entry)),
                        )
                        .await?;
                    }
                }
                Err(error) => line(&mut out, &format!("error: {error}")).await?,
            },
            "/btw" => {
                let (cancel, _running) = running.begin();
                let answer = match answer_side_question(kernel, &current, argument, cancel).await {
                    Ok(answer) => format!("[btw] {answer}"),
                    Err(error) => format!("[btw] {error}"),
                };
                line(&mut out, &answer).await?;
            }
            "/changes" => {
                let changes = undo::changes(kernel, &current);
                if changes.is_empty() {
                    line(&mut out, "no file changes to undo in this session").await?;
                }
                for change in changes {
                    line(
                        &mut out,
                        &format!("{} {}", change.tool, change.files.join(", ")),
                    )
                    .await?;
                }
            }
            "/undo" => {
                let message = match undo::undo_newest(kernel, &current).await {
                    None => "error: undo is not available (no `file-undo` service)".to_owned(),
                    Some(Ok(report)) => report.summary(),
                    Some(Err(error)) => format!("error: {error}"),
                };
                line(&mut out, &message).await?;
            }
            "/plugins" => {
                let stopped = kernel
                    .get(ADMIN)
                    .map(|admin| admin.stopped())
                    .unwrap_or_default();
                let mut plugins: Vec<(PluginId, String)> = kernel
                    .plugins()
                    .into_iter()
                    .map(|(id, status)| (id, status_text(&status)))
                    .chain(stopped.into_iter().map(|id| (id, "stopped".to_owned())))
                    .collect();
                plugins.sort();
                for (id, status) in plugins {
                    line(&mut out, &format!("{id}: {status}")).await?;
                }
            }
            "/stop" | "/start" | "/restart" => {
                let message = manage(kernel, command, argument.trim()).await;
                line(&mut out, &message).await?;
            }
            _ if command.starts_with('/') && !TURN_COMMANDS.contains(&command) => {
                let close = suggestions(command);
                let hint = if close.is_empty() {
                    "try /help".to_owned()
                } else {
                    format!("did you mean {}?", close.join(", "))
                };
                line(&mut out, &format!("unknown command {command}; {hint}")).await?;
            }
            _ => {
                let text = text.to_owned();
                let mut terminal = Terminal {
                    out: &mut out,
                    lines: &mut lines,
                    approvals: &mut approvals,
                    running: &running,
                    interactive,
                };
                turn(
                    kernel,
                    &current,
                    &text,
                    &mut terminal,
                    &mut TurnStats::default(),
                )
                .await?;
            }
        }
    }
    Ok(0)
}

/// Runs `/stop`, `/start` or `/restart` through the `admin` service.
async fn manage(kernel: &KernelHandle, command: &str, id: &str) -> String {
    if id.is_empty() || id.contains(' ') {
        return format!("usage: {command} <plugin>  (see /plugins)");
    }
    let Some(admin) = kernel.get(ADMIN) else {
        return "error: plugin management is not available (no `admin` service)".to_owned();
    };
    let id = PluginId::new(id);
    let result = match command {
        "/stop" => admin.stop(&id).await.map(|()| "stopped".to_owned()),
        "/start" => admin.start(&id).await.map(|status| status_text(&status)),
        _ => admin.restart(&id).await.map(|status| status_text(&status)),
    };
    match result {
        Ok(status) => format!("{id}: {status}"),
        Err(error) => format!("error: {error}"),
    }
}

async fn open(sessions: &dyn SessionLog, id: &str) -> Result<SessionId, String> {
    let id = SessionId::from_str(id).map_err(|_| format!("`{id}` is not a session id"))?;
    sessions
        .read(&id)
        .await
        .map_err(|error| error.to_string())?;
    Ok(id)
}

/// One line per session, the most recently updated first: id, last change
/// (UTC), title or preview, and workspace.
fn session_list(mut list: Vec<rah_protocol::SessionInfo>) -> String {
    if list.is_empty() {
        return "no sessions\n".to_owned();
    }
    list.sort_by_key(|info| std::cmp::Reverse(info.updated.max(info.created)));
    let mut text = String::new();
    for info in list {
        let when = utc_minute(info.updated.max(info.created));
        let title = info
            .title
            .or(info.preview)
            .map(|title| title.replace(['\r', '\n'], " "))
            .unwrap_or_default();
        let workspace = info
            .workspace
            .map(|workspace| format!("  [{workspace}]"))
            .unwrap_or_default();
        text.push_str(&format!("{}  {when}  {title}{workspace}\n", info.id));
    }
    text
}

/// `seconds` since the Unix epoch as `YYYY-MM-DD HH:MMZ`.
fn utc_minute(seconds: u64) -> String {
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX / 2);
    let minute_of_day = seconds % 86_400 / 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}Z",
        minute_of_day / 60,
        minute_of_day % 60
    )
}

/// Session `id` in `format`.
async fn export(
    sessions: &dyn SessionLog,
    id: &str,
    format: ExportFormat,
) -> Result<String, String> {
    let id = open(sessions, id).await?;
    let records = sessions
        .read(&id)
        .await
        .map_err(|error| error.to_string())?;
    let info = sessions
        .list()
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|info| info.id == id)
        .ok_or_else(|| format!("session `{id}` is not listed"))?;
    Ok(format.render(&info, &records))
}

async fn line<W: AsyncWrite + Unpin>(out: &mut W, text: &str) -> std::io::Result<()> {
    out.write_all(text.as_bytes()).await?;
    out.write_all(b"\n").await?;
    out.flush().await
}

/// What a running turn needs from the terminal.
struct Terminal<'a, R, W> {
    out: &'a mut W,
    lines: &'a mut Lines<R>,
    approvals: &'a mut Option<mpsc::Receiver<ApprovalPrompt>>,
    running: &'a RunningTurn,
    interactive: bool,
}

#[derive(Default)]
struct TerminalSteering {
    handle: Option<TurnSteering>,
    pending: Vec<(String, oneshot::Receiver<()>)>,
}

impl TerminalSteering {
    async fn send<W: AsyncWrite + Unpin>(
        &mut self,
        out: &mut W,
        text: &str,
    ) -> std::io::Result<()> {
        self.pending
            .retain_mut(|(_, receipt)| receipt.try_recv().is_err());
        let message = match self.handle.as_ref().map(|handle| handle.send(text)) {
            Some(Ok(receipt)) => {
                self.pending.push((text.to_owned(), receipt));
                "[guidance queued for the current turn]".to_owned()
            }
            Some(Err(error)) => format!("[guidance rejected: {error}] {text}"),
            None => format!("[this loop does not accept guidance during a turn] {text}"),
        };
        line(out, &message).await
    }

    async fn report_unrecorded<W: AsyncWrite + Unpin>(
        &mut self,
        out: &mut W,
    ) -> std::io::Result<()> {
        for (text, mut receipt) in self.pending.drain(..) {
            if receipt.try_recv().is_err() {
                line(out, &format!("\n[guidance was not confirmed] {text}")).await?;
            }
        }
        Ok(())
    }
}

/// The next confirmation request; pending forever once there is none.
async fn next_prompt(approvals: &mut Option<mpsc::Receiver<ApprovalPrompt>>) -> ApprovalPrompt {
    if let Some(receiver) = approvals {
        if let Some(prompt) = receiver.recv().await {
            return prompt;
        }
        *approvals = None;
    }
    std::future::pending().await
}

/// Asks the user to confirm one tool call. Only `y` or `yes` approves, and
/// `a` or `always` approves and allows the tool for the rest of the session,
/// except for a call judged at `execute`, which is asked every time.
/// Cancelling the turn denies it.
async fn confirm<R, W>(
    terminal: &mut Terminal<'_, R, W>,
    request: &ApprovalRequest,
    cancel: &CancellationToken,
    steering: &mut TerminalSteering,
) -> std::io::Result<bool>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let call = &request.request.call;
    // A call judged at `execute`, or at no known level, asks every time
    // (ADR 0074).
    let may_remember = request.may_remember();
    let question = format!(
        "[approve] {} {} ({}). Allow? [y/N{}] ",
        call.name,
        call.input.0,
        request.reason,
        if may_remember { "/a=always" } else { "" }
    );
    let answer = loop {
        terminal.out.write_all(question.as_bytes()).await?;
        terminal.out.flush().await?;
        // `next_line` is cancellation safe: a partly typed answer is kept.
        let answer = tokio::select! {
            answer = terminal.lines.next_line() => answer?.unwrap_or_default(),
            () = cancel.cancelled() => String::new(),
        };
        if terminal.interactive
            && let Some(text) = answer.trim().strip_prefix("/steer ")
        {
            steering.send(terminal.out, text).await?;
            continue;
        }
        break answer;
    };
    let answer = answer.trim().to_ascii_lowercase();
    let always = may_remember && matches!(answer.as_str(), "a" | "always");
    let approved = always || matches!(answer.as_str(), "y" | "yes");
    if always {
        terminal
            .running
            .allow(&request.request.session, call.name.as_str());
        line(
            terminal.out,
            &format!("[`{}` is allowed for the rest of this session]", call.name),
        )
        .await?;
    } else if !approved {
        line(terminal.out, "[denied]").await?;
    }
    Ok(approved)
}

/// Runs one turn and renders its events, counting them into `stats`.
/// Returns whether it completed.
async fn turn<R, W>(
    kernel: &KernelHandle,
    session: &SessionId,
    input: &str,
    terminal: &mut Terminal<'_, R, W>,
    stats: &mut TurnStats,
) -> std::io::Result<bool>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let Some(agent_loop) = kernel.get(LOOP) else {
        stats.end("stopped", Some("no agent loop is mounted".into()));
        line(terminal.out, "error: no agent loop is mounted").await?;
        return Ok(false);
    };
    let (cancel, _running) = terminal.running.begin();
    let request = TurnRequest {
        origin: rah_api::agent_loop::TurnOrigin::User,
        session: session.clone(),
        input: input.to_owned(),
        cancel: cancel.clone(),
    };
    let (mut events, steering_handle) = if terminal.interactive {
        agent_loop.run_steerable_turn(request)
    } else {
        (agent_loop.run_turn(request), None)
    };
    let mut steering = TerminalSteering {
        handle: steering_handle,
        ..TerminalSteering::default()
    };
    let mut input_open = true;
    loop {
        // Events first: the loop sends `ToolRequested` before it asks for
        // the approval, so a call is shown before its question.
        let event = tokio::select! {
            biased;
            event = events.next() => event,
            (request, reply) = next_prompt(terminal.approvals) => {
                let tool = request.request.call.name.as_str();
                let approved = (request.may_remember()
                    && terminal.running.is_allowed(&request.request.session, tool))
                    || confirm(terminal, &request, &cancel, &mut steering).await?;
                let _ = reply.send(approved);
                continue;
            }
            input = terminal.lines.next_line(), if steering.handle.is_some() && input_open => {
                match input?.as_deref().map(str::trim) {
                    Some("") => {}
                    Some(input) => {
                        if let Some(text) = input.strip_prefix("/steer ") {
                            steering.send(terminal.out, text).await?;
                        } else if input.starts_with('/') {
                            line(terminal.out, "[slash commands are available at the next prompt]").await?;
                        } else {
                            steering.send(terminal.out, input).await?;
                        }
                    }
                    None => input_open = false,
                }
                continue;
            }
        };
        let Some(event) = event else {
            break;
        };
        let out = &mut *terminal.out;
        match event {
            AgentEvent::ModelDelta { delta, .. } => {
                out.write_all(delta.as_bytes()).await?;
                out.flush().await?;
            }
            AgentEvent::ModelReasoningStarted { .. } => line(out, "[thinking]").await?,
            AgentEvent::ModelRequestStarted { .. } => stats.model_requests += 1,
            AgentEvent::ModelUsage { usage, .. } => stats.usage.add(&usage),
            AgentEvent::ModelRetrying {
                attempt,
                retries,
                delay_ms,
                reason,
                discard_partial,
                ..
            } => {
                stats.model_retries += 1;
                if discard_partial {
                    line(out, "\n[partial model output discarded]").await?;
                }
                line(
                    out,
                    &format!(
                        "[model retry {attempt} of {retries} in {} s: {reason}]",
                        delay_ms.div_ceil(1000)
                    ),
                )
                .await?;
            }
            AgentEvent::ToolRequested { tool_call, .. } => {
                line(
                    out,
                    &format!("[tool] {} {}", tool_call.name, tool_call.input.0),
                )
                .await?;
            }
            AgentEvent::ToolFinished { output, .. } => {
                let label = if output.is_error { "error" } else { "result" };
                line(out, &format!("[tool {label}] {}", render(&output))).await?;
            }
            AgentEvent::Completed { .. } => {
                steering.report_unrecorded(out).await?;
                stats.end("completed", None);
                line(out, "").await?;
                return Ok(true);
            }
            AgentEvent::Failed { message, .. } => {
                steering.report_unrecorded(out).await?;
                line(out, &format!("\n[error] {message}")).await?;
                stats.end("failed", Some(message));
                return Ok(false);
            }
            AgentEvent::Cancelled { .. } => {
                steering.report_unrecorded(out).await?;
                stats.end("cancelled", None);
                line(out, "\n[cancelled]").await?;
                return Ok(false);
            }
            _ => {}
        }
    }
    steering.report_unrecorded(terminal.out).await?;
    stats.end(
        "stopped",
        Some("the agent loop stopped before the turn ended".into()),
    );
    line(
        terminal.out,
        "\n[error] the agent loop stopped before the turn ended",
    )
    .await?;
    Ok(false)
}

/// What a turn's events told: model requests, usage and how it ended.
#[derive(Debug, Default)]
struct TurnStats {
    model_requests: u64,
    model_retries: u64,
    usage: UsageTotals,
    outcome: &'static str,
    error: Option<String>,
}

impl TurnStats {
    fn end(&mut self, outcome: &'static str, error: Option<String>) {
        self.outcome = outcome;
        self.error = error;
    }
}

/// Token counts summed over the usage reports. A count no report carried
/// stays unknown (`null`), never 0.
#[derive(Debug, Default, PartialEq, Serialize)]
struct UsageTotals {
    /// How many model requests reported usage at all.
    reports: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
}

impl UsageTotals {
    fn add(&mut self, usage: &ModelUsage) {
        fn sum(total: &mut Option<u64>, count: Option<u64>) {
            if let Some(count) = count {
                *total = Some(total.unwrap_or(0).saturating_add(count));
            }
        }
        self.reports += 1;
        sum(&mut self.input_tokens, usage.input_tokens);
        sum(&mut self.output_tokens, usage.output_tokens);
        sum(&mut self.cached_input_tokens, usage.cached_input_tokens);
    }
}

/// The tool calls a turn recorded in its session.
#[derive(Debug, Default, PartialEq, Serialize)]
struct ToolCounts {
    calls: u64,
    /// Results marked as errors, including denied and rejected calls.
    errors: u64,
    /// Results whose effect is `uncertain`: they may or may not have happened.
    uncertain: u64,
    /// Calls with no recorded result: their effect is unknown too.
    unrecorded: u64,
}

impl ToolCounts {
    /// Counts the records after sequence number `after`.
    fn of(records: &[SessionRecord], after: u64) -> Self {
        let mut counts = Self::default();
        let mut open = BTreeSet::new();
        for record in records.iter().filter(|record| record.seq > after) {
            match &record.entry {
                SessionEntry::ToolCall { call_id, .. } => {
                    counts.calls += 1;
                    open.insert(call_id.as_str());
                }
                SessionEntry::ToolResult {
                    call_id,
                    output,
                    effect,
                    ..
                } => {
                    open.remove(call_id.as_str());
                    counts.errors += u64::from(output.is_error);
                    counts.uncertain += u64::from(*effect == ToolEffect::Uncertain);
                }
                _ => {}
            }
        }
        counts.unrecorded = open.len() as u64;
        counts
    }
}

/// The `summary` file of a `prompt` run.
#[derive(Debug, Serialize)]
struct RunSummary {
    session: String,
    /// `completed`, `failed`, `cancelled` or `stopped` (the loop ended the
    /// stream without saying how the turn ended).
    outcome: &'static str,
    error: Option<String>,
    wall_ms: u64,
    model_requests: u64,
    model_retries: u64,
    usage: UsageTotals,
    tools: ToolCounts,
}

impl RunSummary {
    fn new(
        session: &SessionId,
        stats: TurnStats,
        wall: std::time::Duration,
        records: &[SessionRecord],
        after: u64,
    ) -> Self {
        Self {
            session: session.to_string(),
            outcome: if stats.outcome.is_empty() {
                "stopped"
            } else {
                stats.outcome
            },
            error: stats.error,
            wall_ms: u64::try_from(wall.as_millis()).unwrap_or(u64::MAX),
            model_requests: stats.model_requests,
            model_retries: stats.model_retries,
            usage: stats.usage,
            tools: ToolCounts::of(records, after),
        }
    }

    async fn write(&self, path: &str) -> std::io::Result<()> {
        let mut text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        text.push('\n');
        tokio::fs::write(path, text).await
    }
}

fn render(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .map(|content| match content {
            ToolContent::Text(text) => text.clone(),
            ToolContent::Json(value) => value.to_string(),
            ToolContent::Image(image) => describe_image(image),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn describe(entry: &SessionEntry) -> String {
    match entry {
        SessionEntry::TurnStarted { input, .. } | SessionEntry::UserMessage { input, .. } => {
            format!("user: {input}")
        }
        SessionEntry::AssistantMessage { text, .. } => format!("assistant: {text}"),
        SessionEntry::ToolCall {
            name, arguments, ..
        } => format!("tool call: {name} {arguments}"),
        SessionEntry::ToolResult { output, effect, .. } => {
            format!("tool result ({effect:?}): {}", render(output))
        }
        SessionEntry::TurnCompleted { .. } => "turn completed".to_owned(),
        SessionEntry::TurnFailed { message, .. } => format!("turn failed: {message}"),
    }
}

fn status_text(status: &PluginStatus) -> String {
    match status {
        PluginStatus::Pending { missing } => format!(
            "pending (missing {})",
            missing
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        PluginStatus::DependencyCycle { cycle } => format!(
            "dependency cycle ({})",
            cycle
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        PluginStatus::Failed { message } => format!("failed: {message}"),
        other => format!("{other:?}").to_lowercase(),
    }
}

impl CliFrontendPlugin {
    /// An example configuration, mostly the defaults, for reference (the Web
    /// UI shows it in an empty configuration editor). It is never applied.
    pub const CONFIG_EXAMPLE: &str = r#"{
  "session": "<session id>",
  "prompt": "<one prompt, then exit>",
  "export": null,
  "summary": null
}"#;
}

#[cfg(test)]
#[test]
fn the_config_example_is_a_valid_configuration() {
    let parsed: Result<ReplOptions, _> = serde_json::from_str(CliFrontendPlugin::CONFIG_EXAMPLE);
    assert!(parsed.is_ok(), "{:?}", parsed.err());
}

#[cfg(test)]
mod tests {
    use futures::stream;
    use rah_api::{
        Kernel, MountOptions,
        agent_loop::{AgentLoop, TurnStream},
        hooks::ToolRequestContext,
    };
    use rah_protocol::{
        AgentOutput, Message, MessageRole, PermissionLevel, ToolCall, ToolCallId, ToolDefinition,
        ToolInput, ToolName,
    };

    use super::*;

    fn call(tool: &str) -> ToolCall {
        ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(tool),
            input: ToolInput(serde_json::json!({"path": "a.txt"})),
        }
    }

    /// A turn that requests one tool call per entry of `answers` and ends once
    /// every question about them is answered, as a loop does when the tools
    /// wait for their approvals.
    struct ToolCalls {
        session: SessionId,
        tools: Vec<String>,
        answers: Mutex<Option<Vec<oneshot::Receiver<bool>>>>,
        /// What the terminal answered, in the order of the calls.
        seen: Arc<Mutex<Vec<bool>>>,
    }

    impl AgentLoop for ToolCalls {
        fn run_turn(&self, _request: TurnRequest) -> TurnStream {
            let session = self.session.clone();
            let answers = self.answers.lock().unwrap().take().unwrap();
            let requested: Vec<AgentEvent> = self
                .tools
                .iter()
                .map(|tool| AgentEvent::ToolRequested {
                    session_id: session.clone(),
                    tool_call: call(tool),
                })
                .collect();
            let seen = self.seen.clone();
            let completed = async move {
                for answer in answers {
                    let answer = answer.await.unwrap_or(false);
                    seen.lock().unwrap().push(answer);
                }
                AgentEvent::Completed {
                    session_id: session,
                    output: AgentOutput {
                        message: Message {
                            role: MessageRole::Assistant,
                            content: String::new(),
                        },
                    },
                }
            };
            stream::iter(requested)
                .chain(stream::once(completed))
                .boxed()
        }
    }

    struct LoopPlugin(PluginManifest, Arc<ToolCalls>);

    #[async_trait]
    impl Plugin for LoopPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.0
        }

        async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
            scope.provide(LOOP, self.1.clone())?;
            Ok(())
        }
    }

    fn approval(session: &SessionId, tool: &str, permission: PermissionLevel) -> ApprovalRequest {
        ApprovalRequest {
            request: ToolRequestContext {
                session: session.clone(),
                call: call(tool),
                definition: ToolDefinition {
                    name: ToolName::new(tool),
                    description: String::new(),
                    input_schema: serde_json::json!({}),
                    permission,
                },
            },
            reason: "needs `write`".into(),
            level: Some(permission),
        }
    }

    /// Runs one turn that requests every tool in `asked` with its approval
    /// question already waiting, and `typed` on standard input. Returns what
    /// the terminal showed and the answer each question got.
    async fn run_turn(
        running: &RunningTurn,
        session: &SessionId,
        asked: &[(&str, PermissionLevel)],
        typed: &str,
    ) -> (String, Vec<bool>) {
        let requests = asked
            .iter()
            .map(|(tool, permission)| approval(session, tool, *permission))
            .collect();
        run_turn_requests(running, session, requests, typed).await
    }

    #[tokio::test]
    async fn guidance_at_the_approval_prompt_keeps_the_decision_separate() {
        let session = SessionId::new();
        let running = RunningTurn::default();
        let mut out = Vec::new();
        let input = &b"/steer focus on tests\nn\n"[..];
        let mut lines = BufReader::new(input).lines();
        let mut terminal = Terminal {
            out: &mut out,
            lines: &mut lines,
            approvals: &mut None,
            running: &running,
            interactive: true,
        };
        let (handle, inbox) = TurnSteering::channel();
        let mut steering = TerminalSteering {
            handle: Some(handle),
            ..TerminalSteering::default()
        };
        let approved = confirm(
            &mut terminal,
            &approval(&session, "write", PermissionLevel::Write),
            &CancellationToken::new(),
            &mut steering,
        )
        .await
        .unwrap();
        assert!(!approved);
        assert!(inbox.has_pending());
        assert_eq!(steering.pending[0].0, "focus on tests");
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.matches("[approve]").count(), 2);
        assert!(out.contains("[denied]"));
    }

    async fn run_turn_requests(
        running: &RunningTurn,
        session: &SessionId,
        asked: Vec<ApprovalRequest>,
        typed: &str,
    ) -> (String, Vec<bool>) {
        let mut replies = Vec::new();
        let mut answers = Vec::new();
        for _ in &asked {
            let (reply, answer) = oneshot::channel();
            replies.push(reply);
            answers.push(answer);
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let agent_loop = Arc::new(ToolCalls {
            session: session.clone(),
            tools: asked
                .iter()
                .map(|request| request.request.call.name.to_string())
                .collect(),
            answers: Mutex::new(Some(answers)),
            seen: seen.clone(),
        });
        let kernel = Kernel::new();
        let plugin = LoopPlugin(
            PluginManifest::new("loop", "1").provides(["loop"]),
            agent_loop,
        );
        kernel
            .mount(Arc::new(plugin), MountOptions::default())
            .await
            .unwrap();
        let handle = kernel.handle();

        let (prompts, receiver) = mpsc::channel::<ApprovalPrompt>(asked.len().max(1));
        let mut approvals = Some(receiver);
        for (request, reply) in asked.into_iter().zip(replies) {
            prompts.send((request, reply)).await.unwrap();
        }

        let mut out = Vec::new();
        let mut lines = BufReader::new(typed.as_bytes()).lines();
        let mut terminal = Terminal {
            out: &mut out,
            lines: &mut lines,
            approvals: &mut approvals,
            running,
            interactive: false,
        };
        let mut stats = TurnStats::default();
        assert!(
            turn(&handle, session, "go", &mut terminal, &mut stats)
                .await
                .unwrap()
        );
        let got = seen.lock().unwrap().clone();
        (String::from_utf8(out).unwrap(), got)
    }

    /// Spawns a task from `apply` that reports whether the plugin's approval
    /// hook was registered when it started and after `until_active`.
    struct Early(PluginManifest, Arc<Mutex<Vec<bool>>>);

    #[async_trait]
    impl Plugin for Early {
        fn manifest(&self) -> &PluginManifest {
            &self.0
        }

        async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
            scope.hook_bail::<ToolApproval, _, _>(0, |_| async { Some(true) });
            let (kernel, id, seen) = (scope.kernel(), scope.id().clone(), self.1.clone());
            scope.spawn(async move {
                seen.lock()
                    .unwrap()
                    .push(kernel.has_handlers::<ToolApproval>());
                until_active(&kernel, &id).await;
                seen.lock()
                    .unwrap()
                    .push(kernel.has_handlers::<ToolApproval>());
            });
            // The task runs while `apply` is still going.
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_task_spawned_in_apply_waits_until_the_hooks_are_registered() {
        let kernel = Kernel::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        kernel
            .mount(
                Arc::new(Early(PluginManifest::new("early", "1"), seen.clone())),
                MountOptions::default(),
            )
            .await
            .unwrap();
        for _ in 0..10 {
            if seen.lock().unwrap().len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(*seen.lock().unwrap(), [false, true]);
    }

    #[test]
    fn usage_sums_only_reported_counts_and_keeps_unknown_ones_null() {
        let mut totals = UsageTotals::default();
        totals.add(&ModelUsage {
            context_window_tokens: None,
            input_tokens: Some(100),
            output_tokens: Some(20),
            cached_input_tokens: None,
        });
        totals.add(&ModelUsage {
            context_window_tokens: None,
            input_tokens: Some(50),
            output_tokens: None,
            cached_input_tokens: None,
        });
        assert_eq!(
            totals,
            UsageTotals {
                reports: 2,
                input_tokens: Some(150),
                output_tokens: Some(20),
                cached_input_tokens: None,
            }
        );
        let json = serde_json::to_value(&totals).unwrap();
        assert!(json["cached_input_tokens"].is_null(), "{json}");
    }

    #[test]
    fn tool_counts_cover_only_the_new_records_and_every_unclear_effect() {
        use rah_protocol::RequestId;
        let turn = RequestId::new();
        let tool_call = |id: &str| SessionEntry::ToolCall {
            continues_batch: false,
            turn: turn.clone(),
            call_id: id.into(),
            tool_call_id: ToolCallId::new(),
            name: ToolName::new("repo.read"),
            arguments: serde_json::json!({}),
        };
        let result = |id: &str, is_error: bool, effect: ToolEffect| SessionEntry::ToolResult {
            turn: turn.clone(),
            call_id: id.into(),
            output: ToolOutput {
                content: Vec::new(),
                is_error,
            },
            effect,
        };
        let records: Vec<SessionRecord> = [
            // An earlier turn, not counted.
            tool_call("old"),
            result("old", true, ToolEffect::Uncertain),
            tool_call("a"),
            result("a", false, ToolEffect::Completed),
            tool_call("b"),
            result("b", true, ToolEffect::Uncertain),
            tool_call("c"),
            result("c", true, ToolEffect::None),
            tool_call("d"),
        ]
        .into_iter()
        .zip(1..)
        .map(|(entry, seq)| SessionRecord { seq, entry })
        .collect();
        assert_eq!(
            ToolCounts::of(&records, 2),
            ToolCounts {
                calls: 4,
                errors: 2,
                uncertain: 1,
                unrecorded: 1,
            }
        );
    }

    #[test]
    fn the_session_list_is_newest_first_with_utc_times() {
        let info = |id: &str, updated: u64, title: Option<&str>, workspace: Option<&str>| {
            rah_protocol::SessionInfo {
                id: id.parse().unwrap(),
                parent: None,
                created: 0,
                title: title.map(str::to_owned),
                updated,
                preview: Some("first\nline".into()),
                workspace: workspace.map(str::to_owned),
            }
        };
        let text = session_list(vec![
            info("00000000-0000-0000-0000-000000000001", 0, None, None),
            info(
                "00000000-0000-0000-0000-000000000002",
                1_793_970_000,
                Some("Kyoto trip"),
                Some("D:/work"),
            ),
        ]);
        assert_eq!(
            text,
            "00000000-0000-0000-0000-000000000002  2026-11-06 13:00Z  Kyoto trip  [D:/work]\n\
             00000000-0000-0000-0000-000000000001  1970-01-01 00:00Z  first line\n"
        );
        assert_eq!(session_list(Vec::new()), "no sessions\n");
        assert_eq!(utc_minute(951_782_400), "2000-02-29 00:00Z");
        let error = |json: serde_json::Value| {
            serde_json::from_value::<ReplOptions>(json)
                .unwrap()
                .checked()
                .unwrap_err()
        };
        assert!(error(serde_json::json!({ "list": true, "prompt": "p" })).contains("`list`"));
    }

    #[test]
    fn summary_and_export_need_the_options_they_work_on() {
        let options =
            |json: serde_json::Value| -> ReplOptions { serde_json::from_value(json).unwrap() };
        let error = |json| options(json).checked().unwrap_err();
        assert!(error(serde_json::json!({ "summary": "s.json" })).contains("`prompt`"));
        assert!(error(serde_json::json!({ "export": "md" })).contains("`session`"));
        assert!(
            error(serde_json::json!({ "export": "md", "session": "x", "prompt": "p" }))
                .contains("`prompt`")
        );
        assert!(error(serde_json::json!({ "export": "pdf", "session": "x" })).contains("`pdf`"));
        assert_eq!(
            options(serde_json::json!({ "export": "trace", "session": "x" })).checked(),
            Ok(Some(ExportFormat::Trace))
        );
        assert_eq!(
            options(serde_json::json!({ "prompt": "p", "summary": "s.json" })).checked(),
            Ok(None)
        );
    }

    const WRITE: PermissionLevel = PermissionLevel::Write;
    const EXECUTE: PermissionLevel = PermissionLevel::Execute;

    #[tokio::test]
    async fn remembered_approvals_require_current_eligibility() {
        let running = RunningTurn::default();
        let session = SessionId::new();
        let tool = "repo.create-file";
        let request = |level| {
            let mut request = approval(&session, tool, WRITE);
            request.level = level;
            request
        };
        let (shown, answers) = run_turn_requests(
            &running,
            &session,
            vec![
                request(Some(WRITE)),
                request(Some(EXECUTE)),
                request(None),
                request(Some(WRITE)),
            ],
            "a\nn\nn\n",
        )
        .await;
        assert_eq!(answers, [true, false, false, true], "{shown}");
        assert_eq!(shown.matches("[approve]").count(), 3, "{shown}");
    }

    #[tokio::test]
    async fn always_allows_a_tool_for_the_session_and_asks_about_nothing_else() {
        let running = RunningTurn::default();
        let session = SessionId::new();
        // One answer `a` is typed; the second call to the same tool is not
        // asked about, and the other tool still is.
        let (shown, answers) = run_turn(
            &running,
            &session,
            &[("repo.create-file", WRITE), ("repo.create-file", WRITE)],
            "a\n",
        )
        .await;
        assert_eq!(answers, [true, true], "{shown}");
        assert_eq!(shown.matches("[approve]").count(), 1, "{shown}");
        assert!(shown.contains("/a=always]"), "{shown}");
        assert!(
            shown.contains("allowed for the rest of this session"),
            "{shown}"
        );

        // A later turn of the same session is not asked either, another tool
        // and another session are.
        let (shown, answers) = run_turn(
            &running,
            &session,
            &[("repo.create-file", WRITE), ("repo.edit-files", WRITE)],
            "n\n",
        )
        .await;
        assert_eq!(answers, [true, false], "{shown}");
        assert_eq!(shown.matches("[approve]").count(), 1, "{shown}");
        let (shown, answers) = run_turn(
            &running,
            &SessionId::new(),
            &[("repo.create-file", WRITE)],
            "n\n",
        )
        .await;
        assert_eq!(answers, [false], "{shown}");
        assert_eq!(shown.matches("[approve]").count(), 1, "{shown}");
    }

    #[tokio::test]
    async fn an_execute_tool_is_never_offered_always() {
        let running = RunningTurn::default();
        let session = SessionId::new();
        let (shown, answers) = run_turn(
            &running,
            &session,
            &[("shell.exec", EXECUTE), ("shell.exec", EXECUTE)],
            "a\ny\n",
        )
        .await;
        // `a` is no answer there (denied), and nothing was remembered, so the
        // second call asks again and `y` approves it once.
        assert_eq!(answers, [false, true], "{shown}");
        assert_eq!(shown.matches("[approve]").count(), 2, "{shown}");
        assert!(!shown.contains("/a=always"), "{shown}");
        assert!(!running.is_allowed(&session, "shell.exec"));
    }

    #[tokio::test]
    async fn only_a_or_always_is_remembered_and_yes_is_once() {
        let running = RunningTurn::default();
        let session = SessionId::new();
        let (_, answers) = run_turn(
            &running,
            &session,
            &[("repo.create-file", WRITE), ("repo.create-file", WRITE)],
            "yes\nAlways\n",
        )
        .await;
        assert_eq!(answers, [true, true]);
        assert!(running.is_allowed(&session, "repo.create-file"));
        let running = RunningTurn::default();
        let (shown, answers) = run_turn(
            &running,
            &session,
            &[("repo.create-file", WRITE), ("repo.create-file", WRITE)],
            "y\ny\n",
        )
        .await;
        assert_eq!(answers, [true, true]);
        assert_eq!(shown.matches("[approve]").count(), 2, "{shown}");
        assert!(!running.is_allowed(&session, "repo.create-file"));
    }

    #[tokio::test]
    async fn a_tool_call_is_shown_before_its_approval_question() {
        // The question is already waiting when the turn starts, so both the
        // event and the prompt are ready at the first poll. A random choice
        // between them would show the question first in about half the runs.
        for _ in 0..40 {
            let (shown, _) = run_turn(
                &RunningTurn::default(),
                &SessionId::new(),
                &[("repo.create-file", PermissionLevel::Write)],
                "y\n",
            )
            .await;
            let tool = shown.find("[tool] ").expect(&shown);
            let question = shown.find("[approve] ").expect(&shown);
            assert!(tool < question, "{shown}");
        }
    }
}
