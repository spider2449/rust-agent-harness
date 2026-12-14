//! `session-jsonl`: append-only JSONL session logs.
//!
//! Each session is `<dir>/<session-id>.jsonl`: one header line, then one line
//! per record. A fork writes only a header naming its parent and fork point;
//! reading a fork concatenates the parent prefix with the fork's own records.
//! A torn final line (no trailing newline, as after a crash) is ignored when
//! reading and removed before the next write. Every line is synced to the
//! disk before its append returns; the directory entry of a new session file
//! is not, so a power loss can still lose a session created just before it.
//!
//! Titles are metadata lines (`{"type":"title","title":...}`) appended like
//! records; the last one wins, and records are never rewritten. Deleting a
//! session moves its file to `<dir>/deleted/`, so it can be recovered by
//! moving it back; a session with forks cannot be deleted. Every append emits
//! [`SessionAppended`].
//!
//! Configuration: `{ "dir": "<path>" }`, default `.rah/sessions`.

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use rah_api::{
    KernelHandle, Plugin, PluginError, PluginId, PluginManifest, Scope,
    agent_loop::{RUNNING_TURNS, RunningTurns},
    async_trait,
    sandbox::SANDBOX,
    session::{SESSION, SessionAppended, SessionError, SessionLease, SessionLog},
};
use rah_protocol::{
    ForkPoint, SessionEntry, SessionId, SessionInfo, SessionRecord, normalize_title,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

const FORMAT_VERSION: u32 = 1;
const MAX_FORK_DEPTH: usize = 64;
const PREVIEW_CHARS: usize = 120;
const DELETED_DIR: &str = "deleted";

pub struct JsonlSessionPlugin {
    manifest: PluginManifest,
}

impl JsonlSessionPlugin {
    pub fn new(id: impl Into<PluginId>) -> Self {
        Self {
            manifest: PluginManifest::new(id, env!("CARGO_PKG_VERSION"))
                .provides(["session"])
                .optional(["running-turns"]),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    dir: Option<PathBuf>,
}

#[async_trait]
impl Plugin for JsonlSessionPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn check_config(&self, config: &serde_json::Value) -> Result<(), PluginError> {
        rah_api::config::parse::<Config>(config)?;
        Ok(())
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let config: Config = rah_api::config::parse(scope.config())?;
        let dir = config.dir.unwrap_or_else(|| PathBuf::from(".rah/sessions"));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|error| format!("session directory `{}`: {error}", dir.display()))?;
        let mut sessions = JsonlSessions::new(dir).with_events(scope.kernel());
        sessions.running = scope.inject_optional(RUNNING_TURNS)?;
        scope.provide(SESSION, Arc::new(sessions))?;
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    Header {
        version: u32,
        session: SessionId,
        parent: Option<ForkPoint>,
        created: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    Record {
        seq: u64,
        entry: SessionEntry,
    },
    Title {
        title: Option<String>,
    },
}

struct Parsed {
    info: SessionInfo,
    records: Vec<SessionRecord>,
    /// Byte length of the complete-line prefix, if a torn tail follows it.
    torn_at: Option<u64>,
}

struct History {
    info: SessionInfo,
    records: Vec<SessionRecord>,
    depth: usize,
}

struct AppendCursor {
    next: u64,
    file_len: u64,
}

/// What `list` last read of one session, and the size and modification
/// time of its file then.
struct Listed {
    stamp: (u64, Option<SystemTime>),
    info: SessionInfo,
}

/// JSONL-backed [`SessionLog`]. Writes are serialized; `list` reads beside
/// them.
pub struct JsonlSessions {
    dir: PathBuf,
    /// Cached only while the file length still matches the last local append.
    next_seq: Arc<Mutex<HashMap<SessionId, AppendCursor>>>,
    /// Sessions as last listed. A log only grows, so a file whose size and
    /// modification time are unchanged lists the same.
    listed: std::sync::Mutex<HashMap<SessionId, Listed>>,
    events: Option<KernelHandle>,
    running: Option<Arc<RunningTurns>>,
    /// A fixed workspace for new sessions, instead of the sandbox root.
    workspace: Option<String>,
}

impl JsonlSessions {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            next_seq: Arc::new(Mutex::new(HashMap::new())),
            listed: std::sync::Mutex::new(HashMap::new()),
            events: None,
            running: None,
            workspace: None,
        }
    }

    /// Emits [`SessionAppended`] through `kernel` after each append, and
    /// records the `sandbox` service's root as the workspace of new
    /// sessions.
    pub fn with_events(mut self, kernel: KernelHandle) -> Self {
        self.events = Some(kernel);
        self
    }

    /// Records `workspace` for new sessions instead of the sandbox root.
    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    fn path(&self, session: &SessionId) -> PathBuf {
        self.dir.join(format!("{session}.jsonl"))
    }

    fn listed(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Listed>> {
        self.listed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A broken body must not hide a child's dependency. Only decode the
    /// first complete nonblank line, applying the same header checks as read.
    async fn parent(&self, session: &SessionId) -> Result<Option<ForkPoint>, SessionError> {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let file = tokio::fs::File::open(self.path(session))
            .await
            .map_err(|e| SessionError::Io(e.to_string()))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let bytes = reader
                .read_until(b'\n', &mut line)
                .await
                .map_err(|e| SessionError::Io(e.to_string()))?;
            if bytes == 0 || !std::str::from_utf8(&line).is_ok_and(|text| text.trim().is_empty()) {
                return Ok(decode(session, &line, None)?.info.parent);
            }
        }
    }

    async fn parse(&self, session: &SessionId) -> Result<Parsed, SessionError> {
        let path = self.path(session);
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SessionError::NotFound(session.clone()));
            }
            Err(error) => return Err(SessionError::Io(error.to_string())),
        };
        let modified = tokio::fs::metadata(&path)
            .await
            .ok()
            .and_then(|metadata| modified_secs(&metadata));
        decode(session, &bytes, modified)
    }

    /// Sidecars leave the logs readable on Windows. Never unlink a lock
    /// file while another process could be opening the same path.
    async fn sidecar(&self, name: &str) -> Result<std::fs::File, SessionError> {
        Ok(tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.dir.join(name))
            .await
            .map_err(|e| SessionError::Io(e.to_string()))?
            .into_std()
            .await)
    }

    async fn writer_lock(&self) -> Result<std::fs::File, SessionError> {
        let file = self.sidecar(".writer.lock").await?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(SessionError::Io(e.to_string()));
                }
            }
        }
    }

    /// Runs `work` on a blocking thread with the lock held for all of it.
    /// The lock moves into the work, so a caller that is dropped (a
    /// cancelled turn) cannot release it while a line is still being
    /// written: the next operation always sees whole lines.
    async fn exclusive<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut HashMap<SessionId, AppendCursor>, &Path) -> Result<T, SessionError>
        + Send
        + 'static,
    ) -> Result<T, SessionError> {
        let mut next = self.next_seq.clone().lock_owned().await;
        let dir = self.dir.clone();
        let writer = self.writer_lock().await?;
        tokio::task::spawn_blocking(move || {
            let _writer = writer;
            work(&mut next, &dir)
        })
        .await
        .map_err(|error| SessionError::Io(error.to_string()))?
    }
}

fn modified_secs(metadata: &std::fs::Metadata) -> Option<u64> {
    let modified = metadata.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

fn path_in(dir: &Path, session: &SessionId) -> PathBuf {
    dir.join(format!("{session}.jsonl"))
}

/// A session log's bytes, parsed. `modified` is the file's modification
/// time, which counts as an update.
fn decode(
    session: &SessionId,
    bytes: &[u8],
    modified: Option<u64>,
) -> Result<Parsed, SessionError> {
    let corrupt = |detail: String| SessionError::Corrupt {
        session: session.clone(),
        detail,
    };
    // A crash can tear the last line inside a multi-byte character, so
    // only the complete lines are decoded.
    let complete = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |i| i + 1);
    let torn_at = (complete < bytes.len()).then_some(complete as u64);
    let text = std::str::from_utf8(&bytes[..complete])
        .map_err(|_| corrupt("a complete line is not UTF-8".into()))?;
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header = lines
        .next()
        .ok_or_else(|| corrupt("missing header".into()))?;
    let mut info = match serde_json::from_str(header) {
        Ok(Line::Header {
            version: FORMAT_VERSION,
            session: id,
            parent,
            created,
            workspace,
        }) if id == *session => SessionInfo {
            id,
            parent,
            created,
            title: None,
            updated: created,
            preview: None,
            workspace,
        },
        _ => return Err(corrupt("invalid header".into())),
    };
    let mut records = Vec::new();
    for (index, line) in lines.enumerate() {
        match serde_json::from_str(line) {
            Ok(Line::Record { seq, entry }) => records.push(SessionRecord { seq, entry }),
            Ok(Line::Title { title }) => info.title = title,
            _ => return Err(corrupt(format!("invalid record line {}", index + 2))),
        }
    }
    if let Some(modified) = modified {
        info.updated = info.updated.max(modified);
    }
    Ok(Parsed {
        info,
        records,
        torn_at,
    })
}

/// Parses a session and removes a torn tail, so a new line can follow.
/// Blocking: run inside [`JsonlSessions::exclusive`].
fn repair(dir: &Path, session: &SessionId) -> Result<Parsed, SessionError> {
    let path = path_in(dir, session);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SessionError::NotFound(session.clone()));
        }
        Err(error) => return Err(SessionError::Io(error.to_string())),
    };
    let modified = std::fs::metadata(&path)
        .ok()
        .and_then(|metadata| modified_secs(&metadata));
    let parsed = decode(session, &bytes, modified)?;
    if let Some(length) = parsed.torn_at {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_len(length))
            .map_err(|e| SessionError::Io(e.to_string()))?;
    }
    Ok(parsed)
}

/// Appends one line and waits until it is on the disk, so a record that
/// was acknowledged (a tool call about to run, its result) survives a power
/// loss. Blocking: run inside [`JsonlSessions::exclusive`].
fn write_line(dir: &Path, session: &SessionId, line: &Line) -> Result<u64, SessionError> {
    let mut text = serde_json::to_string(line).map_err(|e| SessionError::Io(e.to_string()))?;
    text.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path_in(dir, session))
        .map_err(|_| SessionError::NotFound(session.clone()))?;
    std::io::Write::write_all(&mut file, text.as_bytes())
        .and_then(|()| file.sync_data())
        .and_then(|()| file.metadata().map(|meta| meta.len()))
        .map_err(|e| SessionError::Io(e.to_string()))
}

impl JsonlSessions {
    /// Visible records, following fork parents.
    async fn history(&self, session: &SessionId) -> Result<History, SessionError> {
        let mut chain = Vec::new();
        let mut parsed = self.parse(session).await?;
        let info = parsed.info.clone();
        let mut limit = None;
        loop {
            let mut own = parsed.records;
            if let Some(at) = limit {
                own.retain(|r: &SessionRecord| r.seq <= at);
            }
            let parent = parsed.info.parent;
            chain.push(own);
            match parent {
                Some(fork) => {
                    limit = Some(limit.map_or(fork.at, |l: u64| l.min(fork.at)));
                    // Older writers could publish one extra child at the limit.
                    if chain.len() > MAX_FORK_DEPTH {
                        return Err(SessionError::Corrupt {
                            session: session.clone(),
                            detail: "fork chain is too deep".into(),
                        });
                    }
                    parsed = self.parse(&fork.session).await?;
                }
                None => break,
            }
        }
        let depth = chain.len();
        Ok(History {
            records: chain.into_iter().rev().flatten().collect(),
            depth,
            info,
        })
    }

    /// Session info with the preview of its first user message.
    async fn described(&self, session: &SessionId) -> Result<SessionInfo, SessionError> {
        let History {
            mut info, records, ..
        } = self.history(session).await?;
        info.preview = records.iter().find_map(|record| match &record.entry {
            SessionEntry::TurnStarted { input, .. } => normalize_title(input)
                .map(|line| line.chars().take(PREVIEW_CHARS).collect::<String>()),
            _ => None,
        });
        Ok(info)
    }

    /// Ids of the sessions stored in the directory (not deleted ones).
    async fn ids(&self) -> Result<Vec<SessionId>, SessionError> {
        let mut entries = tokio::fs::read_dir(&self.dir)
            .await
            .map_err(|e| SessionError::Io(e.to_string()))?;
        let mut ids = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| SessionError::Io(e.to_string()))?
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(id) = name
                .strip_suffix(".jsonl")
                .and_then(|stem| stem.parse::<SessionId>().ok())
            {
                ids.push(id);
            }
        }
        Ok(ids)
    }
}

/// Publishes a synced header without replacing an existing session.
fn write_new(dir: &Path, info: &SessionInfo) -> Result<(), SessionError> {
    let header = Line::Header {
        version: FORMAT_VERSION,
        session: info.id.clone(),
        parent: info.parent.clone(),
        created: info.created,
        workspace: info.workspace.clone(),
    };
    let mut line = serde_json::to_vec(&header).map_err(|e| SessionError::Io(e.to_string()))?;
    line.push(b'\n');
    let mut staging = tempfile::Builder::new();
    staging.prefix(".session-").suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Match the original OpenOptions creation mode, filtered by umask.
        staging.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut staged = staging
        .tempfile_in(dir)
        .map_err(|e| SessionError::Io(e.to_string()))?;
    staged
        .write_all(&line)
        .and_then(|()| staged.as_file().sync_all())
        .map_err(|e| SessionError::Io(e.to_string()))?;
    staged
        .persist_noclobber(path_in(dir, &info.id))
        .map(drop)
        .map_err(|e| SessionError::Io(e.to_string()))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn new_info(parent: Option<ForkPoint>, workspace: Option<String>) -> SessionInfo {
    let created = now();
    SessionInfo {
        id: SessionId::new(),
        parent,
        created,
        title: None,
        updated: created,
        preview: None,
        workspace,
    }
}

fn current_workspace(workspace: Option<String>, kernel: Option<&KernelHandle>) -> Option<String> {
    workspace.or_else(|| {
        let root = kernel?.get(SANDBOX)?.root()?;
        Some(root.display().to_string())
    })
}

#[async_trait]
impl SessionLog for JsonlSessions {
    async fn create(&self) -> Result<SessionInfo, SessionError> {
        let workspace = self.workspace.clone();
        let kernel = self.events.clone();
        self.exclusive(move |_, dir| {
            let info = new_info(None, current_workspace(workspace, kernel.as_ref()));
            write_new(dir, &info)?;
            Ok(info)
        })
        .await
    }

    async fn append(&self, session: &SessionId, entry: SessionEntry) -> Result<u64, SessionError> {
        let id = session.clone();
        let record = entry.clone();
        let seq = self
            .exclusive(move |next, dir| {
                // Forgotten until the line is written: after a failed write
                // the next append reads the log again and removes any torn
                // tail.
                let cached = next.remove(&id).filter(|cursor| {
                    std::fs::metadata(path_in(dir, &id)).is_ok_and(|m| m.len() == cursor.file_len)
                });
                let seq = match cached {
                    Some(cursor) => cursor.next,
                    None => {
                        let parsed = repair(dir, &id)?;
                        let last = parsed
                            .records
                            .last()
                            .map(|r| r.seq)
                            .or(parsed.info.parent.map(|p| p.at))
                            .unwrap_or(0);
                        last + 1
                    }
                };
                let length = write_line(dir, &id, &Line::Record { seq, entry: record })?;
                next.insert(
                    id,
                    AppendCursor {
                        next: seq + 1,
                        file_len: length,
                    },
                );
                Ok(seq)
            })
            .await?;
        if let Some(kernel) = &self.events {
            kernel.emit(&SessionAppended {
                session: session.clone(),
                seq,
                entry,
            });
        }
        Ok(seq)
    }

    async fn read(&self, session: &SessionId) -> Result<Vec<SessionRecord>, SessionError> {
        let _guard = self.next_seq.lock().await;
        Ok(self.history(session).await?.records)
    }

    async fn reserve_turn(&self, session: &SessionId) -> Result<SessionLease, SessionError> {
        let file = self.sidecar(&format!(".turn-{session}.lock")).await?;
        match file.try_lock() {
            Ok(()) => Ok(Box::new(file)),
            Err(std::fs::TryLockError::WouldBlock) => Err(SessionError::Busy(session.clone())),
            Err(std::fs::TryLockError::Error(error)) => Err(SessionError::Io(error.to_string())),
        }
    }

    async fn turn_history(
        &self,
        session: &SessionId,
    ) -> Result<(Vec<SessionRecord>, Option<String>), SessionError> {
        let _guard = self.next_seq.lock().await;
        // A cancelled owner can leave a blocking append finishing under
        // the writer lock. Read the completed prefix after that append.
        let _writer = self.writer_lock().await?;
        let history = self.history(session).await?;
        Ok((history.records, history.info.workspace))
    }

    async fn fork(&self, session: &SessionId, at: u64) -> Result<SessionInfo, SessionError> {
        let guard = self.next_seq.clone().lock_owned().await;
        let writer = self.writer_lock().await?;
        let history = self.history(session).await?;
        if history.depth >= MAX_FORK_DEPTH {
            return Err(SessionError::ForkDepthLimit(MAX_FORK_DEPTH));
        }
        let last = history.records.last().map_or(0, |record| record.seq);
        if at > last {
            return Err(SessionError::InvalidFork {
                session: session.clone(),
                at,
                last,
            });
        }
        // A fork continues the parent's work, in the parent's workspace.
        let info = new_info(
            Some(ForkPoint {
                session: session.clone(),
                at,
            }),
            history
                .info
                .workspace
                .or_else(|| current_workspace(self.workspace.clone(), self.events.as_ref())),
        );
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || {
            let (_guard, _writer) = (guard, writer);
            write_new(&dir, &info)?;
            Ok(info)
        })
        .await
        .map_err(|error| SessionError::Io(error.to_string()))?
    }

    /// Lists without the write lock, so a long list never holds up a
    /// running turn's appends: a reader only decodes complete lines, and a
    /// line being written is simply not listed yet. Only sessions whose
    /// file changed since the last listing are read again.
    async fn list(&self) -> Result<Vec<SessionInfo>, SessionError> {
        let ids = self.ids().await?;
        let mut sessions = Vec::new();
        for id in &ids {
            // Taken before the read, so what is kept is never older than it.
            let Ok(metadata) = tokio::fs::metadata(self.path(id)).await else {
                continue;
            };
            let stamp = (metadata.len(), metadata.modified().ok());
            let known = self
                .listed()
                .get(id)
                .filter(|listed| listed.stamp == stamp)
                .map(|listed| listed.info.clone());
            let info = match known {
                Some(info) => info,
                None => {
                    let Ok(info) = self.described(id).await else {
                        continue;
                    };
                    let listed = Listed {
                        stamp,
                        info: info.clone(),
                    };
                    self.listed().insert(id.clone(), listed);
                    info
                }
            };
            sessions.push(info);
        }
        self.listed().retain(|id, _| ids.contains(id));
        sessions.sort_by_key(|info| (info.created, info.id.to_string()));
        Ok(sessions)
    }

    async fn rename(
        &self,
        session: &SessionId,
        title: Option<String>,
    ) -> Result<SessionInfo, SessionError> {
        let title = match title {
            Some(title) => Some(normalize_title(&title).ok_or(SessionError::InvalidTitle)?),
            None => None,
        };
        let id = session.clone();
        self.exclusive(move |next, dir| {
            repair(dir, &id)?;
            next.remove(&id);
            write_line(dir, &id, &Line::Title { title })
        })
        .await?;
        let _guard = self.next_seq.lock().await;
        self.described(session).await
    }

    async fn rename_if_untitled(
        &self,
        session: &SessionId,
        title: String,
    ) -> Result<bool, SessionError> {
        let title = normalize_title(&title).ok_or(SessionError::InvalidTitle)?;
        let id = session.clone();
        self.exclusive(move |next, dir| {
            if repair(dir, &id)?.info.title.is_some() {
                return Ok(false);
            }
            next.remove(&id);
            write_line(dir, &id, &Line::Title { title: Some(title) })?;
            Ok(true)
        })
        .await
    }

    async fn delete(&self, session: &SessionId) -> Result<(), SessionError> {
        let reservation = self
            .running
            .as_ref()
            .map(|running| {
                running
                    .reserve_session(session)
                    .ok_or_else(|| SessionError::Busy(session.clone()))
            })
            .transpose()?;
        let lease = self.reserve_turn(session).await?;
        let mut next = self.next_seq.clone().lock_owned().await;
        let writer = self.writer_lock().await?;
        let path = self.path(session);
        if !tokio::fs::try_exists(&path)
            .await
            .map_err(|e| SessionError::Io(e.to_string()))?
        {
            return Err(SessionError::NotFound(session.clone()));
        }
        let mut forks = Vec::new();
        for id in self.ids().await? {
            if id != *session
                && self
                    .parent(&id)
                    .await?
                    .is_some_and(|parent| parent.session == *session)
            {
                forks.push(id);
            }
        }
        if !forks.is_empty() {
            return Err(SessionError::HasForks {
                session: session.clone(),
                forks,
            });
        }
        let deleted = self.dir.join(DELETED_DIR);
        tokio::fs::create_dir_all(&deleted)
            .await
            .map_err(|e| SessionError::Io(e.to_string()))?;
        let session = session.clone();
        // The rename can finish after the caller goes away. Keep the writer
        // locks and turn exclusion until the archive move and cache update finish.
        tokio::task::spawn_blocking(move || {
            let (_writer, _reservation, _lease) = (writer, reservation, lease);
            std::fs::rename(path, path_in(&deleted, &session))
                .map_err(|error| SessionError::Io(error.to_string()))?;
            next.remove(&session);
            Ok(())
        })
        .await
        .map_err(|error| SessionError::Io(error.to_string()))?
    }
}

impl JsonlSessionPlugin {
    /// An example configuration, mostly the defaults, for reference (the Web
    /// UI shows it in an empty configuration editor). It is never applied.
    pub const CONFIG_EXAMPLE: &str = r#"{
  "dir": "sessions"
}"#;
}

#[cfg(test)]
mod tests {
    use super::*;
    use rah_protocol::RequestId;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("rah-session-jsonl-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn started(input: &str) -> SessionEntry {
        SessionEntry::TurnStarted {
            turn: RequestId::new(),
            input: input.into(),
        }
    }

    fn inputs(records: &[SessionRecord]) -> Vec<(u64, String)> {
        records
            .iter()
            .map(|r| match &r.entry {
                SessionEntry::TurnStarted { input, .. } => (r.seq, input.clone()),
                other => (r.seq, format!("{other:?}")),
            })
            .collect()
    }

    #[tokio::test]
    async fn append_read_and_reopen_continue_the_sequence() {
        let dir = TempDir::new("reopen");
        let log = JsonlSessions::new(dir.0.clone());
        let info = log.create().await.unwrap();
        assert_eq!(log.append(&info.id, started("a")).await.unwrap(), 1);
        assert_eq!(log.append(&info.id, started("b")).await.unwrap(), 2);

        let reopened = JsonlSessions::new(dir.0.clone());
        assert_eq!(reopened.append(&info.id, started("c")).await.unwrap(), 3);
        assert_eq!(
            inputs(&reopened.read(&info.id).await.unwrap()),
            [(1, "a".into()), (2, "b".into()), (3, "c".into())]
        );
        let listed = reopened.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (&listed[0].id, listed[0].preview.as_deref()),
            (&info.id, Some("a"))
        );
        assert!(listed[0].updated >= info.created);
    }

    #[tokio::test]
    async fn independent_turn_leases_exclude_archive_and_release_on_drop() {
        let dir = TempDir::new("turn-lease");
        let first = JsonlSessions::new(dir.0.clone());
        let second = JsonlSessions::new(dir.0.clone());
        let id = first.create().await.unwrap().id;
        let other = first.create().await.unwrap().id;
        let lease = first.reserve_turn(&id).await.unwrap();
        assert!(matches!(
            second.reserve_turn(&id).await,
            Err(SessionError::Busy(_))
        ));
        assert!(matches!(
            second.delete(&id).await,
            Err(SessionError::Busy(_))
        ));
        let _other = second.reserve_turn(&other).await.unwrap();
        first.append(&id, started("busy")).await.unwrap();
        assert_eq!(second.read(&id).await.unwrap().len(), 1);
        drop(lease);
        drop(second.reserve_turn(&id).await.unwrap());
        second.delete(&id).await.unwrap();
    }

    #[tokio::test]
    async fn independent_writers_preserve_fork_boundaries() {
        let dir = TempDir::new("writers");
        let first = JsonlSessions::new(dir.0.clone());
        let second = JsonlSessions::new(dir.0.clone());
        let id = first.create().await.unwrap().id;
        assert_eq!(first.append(&id, started("a")).await.unwrap(), 1);
        assert_eq!(second.append(&id, started("b")).await.unwrap(), 2);
        let fork = second.fork(&id, 2).await.unwrap().id;
        let (left, right) = tokio::join!(
            first.append(&id, started("c")),
            second.append(&id, started("d"))
        );
        let mut assigned = [left.unwrap(), right.unwrap()];
        assigned.sort();
        assert_eq!(assigned, [3, 4]);
        assert_eq!(
            inputs(&first.read(&fork).await.unwrap()),
            [(1, "a".into()), (2, "b".into())]
        );
    }

    #[tokio::test]
    async fn fork_depth_is_checked_before_publishing_the_child() {
        let dir = TempDir::new("depth");
        let store = JsonlSessions::new(dir.0.clone());
        let mut id = store.create().await.unwrap().id;
        for _ in 1..MAX_FORK_DEPTH {
            id = store.fork(&id, 0).await.unwrap().id;
        }
        assert!(store.read(&id).await.unwrap().is_empty());
        assert_eq!(
            store.fork(&id, 0).await,
            Err(SessionError::ForkDepthLimit(MAX_FORK_DEPTH))
        );
        assert_eq!(store.ids().await.unwrap().len(), MAX_FORK_DEPTH);

        // An older version accepted this child. Keep its history accessible.
        let legacy = new_info(Some(ForkPoint { session: id, at: 0 }), None);
        write_new(&store.dir, &legacy).unwrap();
        assert_eq!(store.append(&legacy.id, started("saved")).await.unwrap(), 1);
        assert_eq!(
            inputs(&store.read(&legacy.id).await.unwrap()),
            [(1, "saved".into())]
        );
        assert_eq!(
            store.fork(&legacy.id, 1).await,
            Err(SessionError::ForkDepthLimit(MAX_FORK_DEPTH))
        );
    }

    #[tokio::test]
    async fn forks_share_the_parent_prefix_and_diverge() {
        let dir = TempDir::new("fork");
        let log = JsonlSessions::new(dir.0.clone());
        let parent = log.create().await.unwrap();
        for input in ["a", "b", "c"] {
            log.append(&parent.id, started(input)).await.unwrap();
        }
        let fork = log.fork(&parent.id, 2).await.unwrap();
        assert_eq!(fork.parent.as_ref().map(|p| p.at), Some(2));
        assert_eq!(log.append(&fork.id, started("x")).await.unwrap(), 3);
        let nested = log.fork(&fork.id, 3).await.unwrap();
        log.append(&nested.id, started("y")).await.unwrap();

        assert_eq!(
            inputs(&log.read(&fork.id).await.unwrap()),
            [(1, "a".into()), (2, "b".into()), (3, "x".into())]
        );
        assert_eq!(
            inputs(&log.read(&nested.id).await.unwrap()),
            [
                (1, "a".into()),
                (2, "b".into()),
                (3, "x".into()),
                (4, "y".into())
            ]
        );
        assert_eq!(log.read(&parent.id).await.unwrap().len(), 3);
        assert!(matches!(
            log.fork(&parent.id, 9).await,
            Err(SessionError::InvalidFork { last: 3, .. })
        ));
        let listed = log.list().await.unwrap();
        assert_eq!(listed.len(), 3);
        // A fork previews the first message of its parent prefix.
        assert!(
            listed
                .iter()
                .all(|info| info.preview.as_deref() == Some("a"))
        );
    }

    #[tokio::test]
    async fn torn_tail_is_ignored_and_repaired_before_append() {
        let dir = TempDir::new("torn");
        let log = JsonlSessions::new(dir.0.clone());
        let info = log.create().await.unwrap();
        log.append(&info.id, started("a")).await.unwrap();
        let path = dir.0.join(format!("{}.jsonl", info.id));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, b"{\"type\":\"record\",\"seq\":2,\"en").unwrap();
        drop(file);

        let reopened = JsonlSessions::new(dir.0.clone());
        assert_eq!(reopened.read(&info.id).await.unwrap().len(), 1);
        assert_eq!(reopened.append(&info.id, started("b")).await.unwrap(), 2);
        assert_eq!(
            inputs(&reopened.read(&info.id).await.unwrap()),
            [(1, "a".into()), (2, "b".into())]
        );
    }

    #[tokio::test]
    async fn a_tail_torn_inside_a_character_is_ignored_and_repaired() {
        let dir = TempDir::new("torn-char");
        let log = JsonlSessions::new(dir.0.clone());
        let info = log.create().await.unwrap();
        log.append(&info.id, started("繁體")).await.unwrap();
        let path = dir.0.join(format!("{}.jsonl", info.id));
        let line = "{\"type\":\"record\",\"seq\":2,\"text\":\"繁";
        let torn = &line.as_bytes()[..line.len() - 1];
        assert!(std::str::from_utf8(torn).is_err());
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, torn).unwrap();
        drop(file);

        let reopened = JsonlSessions::new(dir.0.clone());
        assert_eq!(reopened.read(&info.id).await.unwrap().len(), 1);
        assert_eq!(reopened.list().await.unwrap().len(), 1);
        assert_eq!(reopened.append(&info.id, started("b")).await.unwrap(), 2);
        assert_eq!(
            inputs(&reopened.read(&info.id).await.unwrap()),
            [(1, "繁體".into()), (2, "b".into())]
        );
    }

    #[tokio::test]
    async fn invalid_utf8_in_a_complete_line_is_reported_as_corrupt() {
        let dir = TempDir::new("bad-utf8");
        let log = JsonlSessions::new(dir.0.clone());
        let info = log.create().await.unwrap();
        let path = dir.0.join(format!("{}.jsonl", info.id));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, b"\xff\n").unwrap();
        drop(file);
        assert!(matches!(
            log.read(&info.id).await,
            Err(SessionError::Corrupt { .. })
        ));
    }

    #[tokio::test]
    async fn publishing_a_header_preserves_an_existing_session() {
        let dir = TempDir::new("header-collision");
        let log = JsonlSessions::new(dir.0.clone());
        let mut info = log.create().await.unwrap();
        let path = log.path(&info.id);
        let original = std::fs::read(&path).unwrap();
        info.workspace = Some("other workspace".into());
        assert!(matches!(write_new(&dir.0, &info), Err(SessionError::Io(_))));
        assert_eq!(std::fs::read(path).unwrap(), original);
        assert!(std::fs::read_dir(&dir.0).unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|ext| ext != "tmp")
        }));
        assert_eq!(log.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_dropped_publication_keeps_the_writer_lock_until_the_header_is_complete() {
        let dir = TempDir::new("header-cancelled");
        let log = JsonlSessions::new(dir.0.clone());
        let info = new_info(None, None);
        let id = info.id.clone();
        let (entered, running) = tokio::sync::oneshot::channel();
        let (resume, release) = std::sync::mpsc::channel();
        let mut publishing = Box::pin(log.exclusive(move |_, dir| {
            let _ = entered.send(());
            release
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            write_new(dir, &info)
        }));
        tokio::select! {
            result = running => result.unwrap(),
            result = &mut publishing => panic!("publication finished before the barrier: {result:?}"),
        }
        drop(publishing);
        assert!(!log.path(&id).exists());
        let locked = log.next_seq.try_lock().is_err();
        resume.send(()).unwrap();
        assert!(locked);
        assert!(log.read(&id).await.unwrap().is_empty());
        assert_eq!(log.list().await.unwrap()[0].id, id);
    }

    #[tokio::test]
    async fn a_cancelled_append_is_written_whole_or_not_at_all() {
        let dir = TempDir::new("cancelled");
        let log = JsonlSessions::new(dir.0.clone());
        let info = log.create().await.unwrap();
        log.append(&info.id, started("a")).await.unwrap();
        for round in 0..20 {
            // Polled once and dropped, as when a turn's task is cancelled,
            // then followed at once by the next append.
            tokio::select! {
                biased;
                _ = log.append(&info.id, started("lost")) => {}
                () = std::future::ready(()) => {}
            }
            log.append(&info.id, started(&format!("b{round}")))
                .await
                .unwrap();
        }
        // Every line is whole and the sequence has no gap or repeat: a
        // dropped append never interleaves with the one after it.
        let records = inputs(&log.read(&info.id).await.unwrap());
        for (index, (seq, _)) in records.iter().enumerate() {
            assert_eq!(*seq, index as u64 + 1, "{records:?}");
        }
        for round in 0..20 {
            assert!(
                records
                    .iter()
                    .any(|(_, input)| *input == format!("b{round}")),
                "{records:?}"
            );
        }
        assert!(
            records
                .iter()
                .all(|(_, input)| input == "a" || input == "lost" || input.starts_with('b')),
            "{records:?}"
        );
    }

    #[tokio::test]
    async fn missing_and_corrupt_sessions_are_reported() {
        let dir = TempDir::new("errors");
        let log = JsonlSessions::new(dir.0.clone());
        let missing = SessionId::new();
        assert_eq!(
            log.read(&missing).await,
            Err(SessionError::NotFound(missing.clone()))
        );
        assert!(matches!(
            log.append(&missing, started("a")).await,
            Err(SessionError::NotFound(_))
        ));
        assert!(matches!(
            log.rename(&missing, Some("x".into())).await,
            Err(SessionError::NotFound(_))
        ));
        assert!(matches!(
            log.delete(&missing).await,
            Err(SessionError::NotFound(_))
        ));
        let info = log.create().await.unwrap();
        let path = dir.0.join(format!("{}.jsonl", info.id));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, b"not json\n").unwrap();
        assert!(matches!(
            log.read(&info.id).await,
            Err(SessionError::Corrupt { .. })
        ));
    }

    #[tokio::test]
    async fn titles_are_appended_metadata_and_survive_reopening() {
        let dir = TempDir::new("title");
        let log = JsonlSessions::new(dir.0.clone());
        let info = log.create().await.unwrap();
        log.append(&info.id, started("a")).await.unwrap();
        let renamed = log
            .rename(&info.id, Some("  Plan\nthe   trip ".into()))
            .await
            .unwrap();
        assert_eq!(renamed.title.as_deref(), Some("Plan the trip"));
        // Records keep their sequence around a title line.
        assert_eq!(log.append(&info.id, started("b")).await.unwrap(), 2);
        assert_eq!(
            log.rename(&info.id, Some(" \n ".into())).await,
            Err(SessionError::InvalidTitle)
        );

        let reopened = JsonlSessions::new(dir.0.clone());
        assert_eq!(
            reopened.list().await.unwrap()[0].title.as_deref(),
            Some("Plan the trip")
        );
        assert_eq!(reopened.append(&info.id, started("c")).await.unwrap(), 3);
        assert_eq!(reopened.read(&info.id).await.unwrap().len(), 3);
        assert_eq!(
            reopened
                .rename_if_untitled(&info.id, "Generated".into())
                .await,
            Ok(false)
        );
        let cleared = reopened.rename(&info.id, None).await.unwrap();
        assert_eq!(cleared.title, None);
        assert_eq!(
            reopened
                .rename_if_untitled(&info.id, "Generated".into())
                .await,
            Ok(true)
        );
        assert_eq!(
            reopened.list().await.unwrap()[0].title.as_deref(),
            Some("Generated")
        );
        let long = "x".repeat(500);
        let renamed = reopened.rename(&info.id, Some(long)).await.unwrap();
        assert_eq!(
            renamed.title.map(|t| t.chars().count()),
            Some(rah_protocol::MAX_TITLE_CHARS)
        );
    }

    #[tokio::test]
    async fn sessions_record_their_workspace_and_forks_keep_it() {
        let dir = TempDir::new("workspace");
        let first = JsonlSessions::new(dir.0.clone()).with_workspace(r"D:\work\alpha");
        let info = first.create().await.unwrap();
        assert_eq!(info.workspace.as_deref(), Some(r"D:\work\alpha"));
        first.append(&info.id, started("a")).await.unwrap();

        // Another process, now in another workspace: the fork stays where
        // its parent's work happened; a new session takes the new one.
        let second = JsonlSessions::new(dir.0.clone()).with_workspace(r"D:\work\beta");
        let fork = second.fork(&info.id, 1).await.unwrap();
        assert_eq!(fork.workspace.as_deref(), Some(r"D:\work\alpha"));
        let other = second.create().await.unwrap();
        assert_eq!(other.workspace.as_deref(), Some(r"D:\work\beta"));

        let listed = second.list().await.unwrap();
        let workspace = |id: &SessionId| {
            listed
                .iter()
                .find(|listed| listed.id == *id)
                .and_then(|listed| listed.workspace.clone())
        };
        assert_eq!(workspace(&fork.id).as_deref(), Some(r"D:\work\alpha"));
        assert_eq!(workspace(&other.id).as_deref(), Some(r"D:\work\beta"));
        // Without a sandbox or a fixed workspace, none is recorded.
        let unknown = JsonlSessions::new(dir.0.clone()).create().await.unwrap();
        assert_eq!(unknown.workspace, None);
    }

    #[tokio::test]
    async fn archive_checks_fork_headers_even_when_records_are_corrupt() {
        let dir = TempDir::new("archive-corrupt");
        let log = JsonlSessions::new(dir.0.clone());
        let parent = log.create().await.unwrap().id;
        log.append(&parent, started("keep")).await.unwrap();
        let child = log.fork(&parent, 1).await.unwrap().id;
        let unrelated = log.create().await.unwrap().id;
        let path = log.path(&child);
        let header = std::fs::read(&path).unwrap();
        let mut broken = header.clone();
        broken.extend_from_slice(b"\xff\n");
        std::fs::write(&path, broken).unwrap();
        assert!(matches!(
            log.delete(&parent).await,
            Err(SessionError::HasForks { .. })
        ));
        log.delete(&unrelated).await.unwrap();
        std::fs::write(&path, b"bad header\n").unwrap();
        assert!(matches!(
            log.delete(&parent).await,
            Err(SessionError::Corrupt { .. })
        ));
        std::fs::write(&path, header).unwrap();
        assert_eq!(
            inputs(&log.read(&child).await.unwrap()),
            [(1, "keep".into())]
        );
    }

    #[tokio::test]
    async fn deleting_moves_the_log_aside_and_refuses_parents_of_forks() {
        let dir = TempDir::new("delete");
        let log = JsonlSessions::new(dir.0.clone());
        let parent = log.create().await.unwrap();
        log.append(&parent.id, started("a")).await.unwrap();
        let fork = log.fork(&parent.id, 1).await.unwrap();

        match log.delete(&parent.id).await {
            Err(SessionError::HasForks { forks, .. }) => {
                assert_eq!(forks, std::slice::from_ref(&fork.id))
            }
            other => panic!("expected HasForks, got {other:?}"),
        }
        log.delete(&fork.id).await.unwrap();
        log.delete(&parent.id).await.unwrap();
        assert!(log.list().await.unwrap().is_empty());
        assert!(matches!(
            log.read(&parent.id).await,
            Err(SessionError::NotFound(_))
        ));
        let kept = dir.0.join(DELETED_DIR).join(format!("{}.jsonl", parent.id));
        assert!(kept.exists(), "the deleted log is kept for recovery");
    }

    #[tokio::test]
    async fn listing_follows_changes_and_does_not_wait_for_writes() {
        let dir = TempDir::new("list-cache");
        let log = JsonlSessions::new(dir.0.clone());
        let first = log.create().await.unwrap();
        let empty = log.list().await.unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].preview, None);

        // What changed since the last listing is read again: a record, a
        // title, a new fork and a deleted session.
        log.append(&first.id, started("hello")).await.unwrap();
        log.rename(&first.id, Some("Named".into())).await.unwrap();
        let fork = log.fork(&first.id, 1).await.unwrap();
        let listed = log.list().await.unwrap();
        assert_eq!(listed.len(), 2);
        for info in &listed {
            assert_eq!(info.preview.as_deref(), Some("hello"), "{info:?}");
        }
        assert_eq!(
            listed
                .iter()
                .find(|info| info.id == first.id)
                .and_then(|info| info.title.as_deref()),
            Some("Named")
        );
        assert_eq!(log.list().await.unwrap(), listed);
        log.delete(&fork.id).await.unwrap();
        assert_eq!(log.list().await.unwrap().len(), 1);
        assert_eq!(log.listed().len(), 1);

        // A list is answered while a write holds the lock.
        let writing = log.next_seq.clone().lock_owned().await;
        assert_eq!(log.list().await.unwrap().len(), 1);
        drop(writing);
    }
}

#[cfg(test)]
#[test]
fn the_config_example_is_a_valid_configuration() {
    let parsed: Result<Config, _> = serde_json::from_str(JsonlSessionPlugin::CONFIG_EXAMPLE);
    assert!(parsed.is_ok(), "{:?}", parsed.err());
}
