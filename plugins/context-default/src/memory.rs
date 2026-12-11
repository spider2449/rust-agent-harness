use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use rah_api::{
    CancellationToken, KernelHandle, async_trait,
    sandbox::SANDBOX,
    tools::{Tool, ToolContext, ToolError},
};
use rah_protocol::{
    ContextItem, PermissionLevel, ToolContent, ToolDefinition, ToolName, ToolOutput,
};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_NOTE_CHARS: usize = 1000;
const MAX_PAGE_SIZE: usize = 20;
const DEFAULT_PAGE_SIZE: usize = 5;
const PROMPT_HEADER: &str = "Saved memory (reference only):";

pub(super) fn system_item(notes: &str) -> ContextItem {
    ContextItem::System {
        text: format!("{PROMPT_HEADER}\n{}", notes.trim_end()),
    }
}

pub(super) fn is_system_item(item: &ContextItem) -> bool {
    matches!(item, ContextItem::System { text } if text.lines().next() == Some(PROMPT_HEADER))
}

/// The stable file name for a workspace. Keep using the existing paths so
/// previously saved project notes remain available.
pub fn workspace_file_name(root: &Path) -> String {
    let path = root.display().to_string();
    let key = if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    };
    // FNV-1a is stable across runs, unlike the standard hasher.
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    let name: String = root
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let name = if name.is_empty() { "workspace" } else { &name };
    format!("{name}-{:08x}.md", hash >> 32)
}

pub(super) struct Memory {
    global: PathBuf,
    projects: Option<PathBuf>,
    kernel: KernelHandle,
    max_bytes: usize,
}

impl Memory {
    pub(super) fn new(
        global: Option<PathBuf>,
        projects: Option<PathBuf>,
        kernel: KernelHandle,
        max_bytes: u64,
    ) -> Option<Arc<Self>> {
        let global = global.or_else(|| projects.as_ref().map(|dir| dir.join("global.md")))?;
        Some(Arc::new(Self {
            global,
            projects,
            kernel,
            max_bytes: usize::try_from(max_bytes).unwrap_or(usize::MAX),
        }))
    }

    fn path(&self, scope: MemoryScope) -> Option<PathBuf> {
        match scope {
            MemoryScope::Global => Some(self.global.clone()),
            MemoryScope::Project => self.projects.as_ref().map(|dir| {
                let file = self
                    .kernel
                    .get(SANDBOX)
                    .and_then(|sandbox| sandbox.root())
                    .map_or_else(
                        || "default.md".to_owned(),
                        |root| workspace_file_name(&root),
                    );
                dir.join(file)
            }),
        }
    }

    pub(super) fn tools(self: Arc<Self>) -> Vec<Arc<dyn Tool>> {
        [Operation::Remember, Operation::Forget, Operation::List]
            .into_iter()
            .map(|operation| Arc::new(MemoryTool(self.clone(), operation)) as Arc<dyn Tool>)
            .collect()
    }

    pub(super) async fn prompt(&self, items: &[ContextItem]) -> Option<String> {
        if self.max_bytes == 0 {
            return None;
        }
        let project_path = self.path(MemoryScope::Project);
        let global = prompt_file(&self.global).await;
        let mut remaining = self.max_bytes;
        let mut seen = HashSet::new();
        let global = select_notes(&global, "Global", &mut remaining, &mut seen, |_| true);
        let project = if let Some(path) = project_path.filter(|_| remaining > 0) {
            let project = prompt_file(&path).await;
            let terms = project_terms(items);
            select_notes(&project, "Project", &mut remaining, &mut seen, |note| {
                terms
                    .as_ref()
                    .is_none_or(|terms| keywords(note).any(|term| terms.contains(&term)))
            })
        } else {
            String::new()
        };
        let notes = global + &project;
        (!notes.is_empty()).then_some(notes)
    }
}

async fn prompt_file(path: &Path) -> String {
    tokio::fs::read_to_string(path).await.unwrap_or_default()
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn note_text(line: &str) -> String {
    let line = line.trim();
    normalize(line.strip_prefix("- ").unwrap_or(line))
}

/// The most recent complete notes get the budget. Restore file order for
/// stable prompts and suppress duplicates within and across the two scopes.
fn select_notes(
    file: &str,
    label: &str,
    remaining: &mut usize,
    seen: &mut HashSet<String>,
    include: impl Fn(&str) -> bool,
) -> String {
    let heading = format!("{label}:\n");
    if *remaining < heading.len() {
        return String::new();
    }
    let mut budget = *remaining - heading.len();
    let notes: Vec<_> = file
        .lines()
        .rev()
        .map(note_text)
        .filter(|note| {
            let bytes = note.len() + "- \n".len();
            if note.is_empty() || bytes > budget || seen.contains(note) || !include(note) {
                return false;
            }
            budget -= bytes;
            seen.insert(note.clone());
            true
        })
        .collect();
    if notes.is_empty() {
        return String::new();
    }
    *remaining = budget;
    let mut section = heading;
    for note in notes.into_iter().rev() {
        section.push_str("- ");
        section.push_str(&note);
        section.push('\n');
    }
    section
}

/// A new conversation receives its project notes for the first turn. After
/// that, use the current user input and any steering for relevance.
fn project_terms(items: &[ContextItem]) -> Option<HashSet<String>> {
    let mut users = items
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, item)| matches!(item, ContextItem::User { .. }));
    let (current, _) = users.next()?;
    users.next()?;
    Some(
        items[current..]
            .iter()
            .filter_map(|item| match item {
                ContextItem::User { text } | ContextItem::UserGuidance { text } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .flat_map(keywords)
            .collect(),
    )
}

fn cjk(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}' | '\u{20000}'..='\u{323af}')
}

fn keywords(text: &str) -> impl Iterator<Item = String> + '_ {
    let words = text
        .split(|c: char| !c.is_alphanumeric() || cjk(c))
        .filter(|word| word.chars().count() >= 3)
        .map(str::to_lowercase)
        .filter(|word| {
            !matches!(
                word.as_str(),
                "and"
                    | "are"
                    | "can"
                    | "for"
                    | "from"
                    | "how"
                    | "that"
                    | "the"
                    | "this"
                    | "use"
                    | "what"
                    | "when"
                    | "where"
                    | "which"
                    | "with"
                    | "you"
                    | "your"
            )
        });
    // Use adjacent characters for scripts commonly written without spaces.
    let pairs = text
        .chars()
        .zip(text.chars().skip(1))
        .filter(|&(a, b)| cjk(a) && cjk(b))
        .map(|(a, b)| [a, b].into_iter().collect());
    words.chain(pairs)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MemoryScope {
    Global,
    Project,
}

#[derive(Clone, Copy)]
enum Operation {
    Remember,
    Forget,
    List,
}

struct MemoryTool(Arc<Memory>, Operation);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeInput {
    scope: Option<MemoryScope>,
    note: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    scope: Option<MemoryScope>,
    query: Option<String>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

impl MemoryTool {
    fn location(&self, scope: Option<MemoryScope>) -> Result<PathBuf, ToolError> {
        let default = if self.0.projects.is_some() {
            MemoryScope::Project
        } else {
            MemoryScope::Global
        };
        self.0
            .path(scope.unwrap_or(default))
            .ok_or_else(|| ToolError::InvalidInput("project memory requires `memory_dir`".into()))
    }
}

#[async_trait]
impl Tool for MemoryTool {
    fn definition(&self) -> ToolDefinition {
        let (name, description, permission) = match self.1 {
            Operation::Remember => (
                "memory.remember",
                "Save one short, durable preference or project fact. Skip details specific to the current task.",
                PermissionLevel::Write,
            ),
            Operation::Forget => (
                "memory.forget",
                "Delete an exact saved note from one scope when the user asks. Use memory.list to find its text.",
                PermissionLevel::Write,
            ),
            Operation::List => (
                "memory.list",
                "Find saved notes in one scope. Use query to search for text or next_offset to read the next page.",
                PermissionLevel::Read,
            ),
        };
        let scope = if self.0.projects.is_some() {
            json!({ "type": "string", "enum": ["project", "global"], "default": "project" })
        } else {
            json!({ "type": "string", "enum": ["global"], "default": "global" })
        };
        let mut properties = json!({ "scope": scope });
        let required = match self.1 {
            Operation::List => {
                properties["query"] = json!({ "type": "string" });
                properties["offset"] = json!({ "type": "integer", "minimum": 0 });
                properties["limit"] =
                    json!({ "type": "integer", "minimum": 1, "maximum": MAX_PAGE_SIZE });
                json!([])
            }
            operation => {
                properties["note"] = json!({ "type": "string", "minLength": 1 });
                if matches!(operation, Operation::Remember) {
                    properties["note"]["maxLength"] = json!(MAX_NOTE_CHARS);
                }
                json!(["note"])
            }
        };
        ToolDefinition {
            name: ToolName::new(name),
            description: description.into(),
            input_schema: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }),
            permission,
        }
    }

    async fn call(&self, input: Value, cx: ToolContext) -> Result<ToolOutput, ToolError> {
        let invalid = |error: serde_json::Error| ToolError::InvalidInput(error.to_string());
        let content = match self.1 {
            Operation::List => {
                let input: ListInput = serde_json::from_value(input).map_err(invalid)?;
                let path = self.location(input.scope)?;
                let text =
                    missing_is_empty(tokio::fs::read_to_string(path).await).map_err(not_started)?;
                list_notes(&text, input)?
            }
            operation => {
                let input: ChangeInput = serde_json::from_value(input).map_err(invalid)?;
                let remember = matches!(operation, Operation::Remember);
                let note = normalize(&input.note);
                if note.is_empty() || (remember && note.chars().count() > MAX_NOTE_CHARS) {
                    return Err(ToolError::InvalidInput(format!(
                        "expected a non-empty note (at most {MAX_NOTE_CHARS} characters when saving)"
                    )));
                }
                let path = self.location(input.scope)?;
                let status =
                    tokio::task::spawn_blocking(move || update(&path, &note, remember, &cx.cancel))
                        .await
                        .map_err(|error| ToolError::Execution(error.to_string()))??;
                ToolContent::Text(status.into())
            }
        };
        Ok(ToolOutput {
            content: vec![content],
            is_error: false,
        })
    }
}

fn list_notes(text: &str, input: ListInput) -> Result<ToolContent, ToolError> {
    let limit = input.limit.unwrap_or(DEFAULT_PAGE_SIZE);
    if !(1..=MAX_PAGE_SIZE).contains(&limit) {
        return Err(ToolError::InvalidInput(format!(
            "limit must be between 1 and {MAX_PAGE_SIZE}"
        )));
    }
    let mut seen = HashSet::new();
    let query = input.query.unwrap_or_default().to_lowercase();
    let notes: Vec<_> = text
        .lines()
        .rev()
        .map(note_text)
        .filter(|note| {
            !note.is_empty() && note.to_lowercase().contains(&query) && seen.insert(note.clone())
        })
        .collect();
    let offset = input.offset.min(notes.len());
    let end = (offset + limit).min(notes.len());
    Ok(ToolContent::Json(json!({
        "items": notes[offset..end],
        "offset": offset,
        "total": notes.len(),
        "next_offset": (end < notes.len()).then_some(end),
    })))
}

fn missing_is_empty(result: io::Result<String>) -> io::Result<String> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other,
    }
}

fn not_started(error: impl std::fmt::Display) -> ToolError {
    ToolError::NotStarted(format!("memory file: {error}"))
}

fn update(
    path: &Path,
    note: &str,
    remember: bool,
    cancel: &CancellationToken,
) -> Result<&'static str, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if remember {
        fs::create_dir_all(dir).map_err(not_started)?;
    } else if !path.try_exists().map_err(not_started)? {
        return Ok("note not found");
    }

    // Lock a separate file so replacing the notes cannot invalidate the
    // lock. A second process can retry a busy edit without losing either edit.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_added_extension("lock"))
        .map_err(not_started)?;
    lock.try_lock().map_err(not_started)?;
    let mut text = missing_is_empty(fs::read_to_string(path)).map_err(not_started)?;
    if remember {
        if text.lines().any(|line| note_text(line) == note) {
            return Ok("already saved");
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("- {note}\n"));
    } else {
        let end = text.len();
        text = text
            .split_inclusive('\n')
            .filter(|line| note_text(line) != note)
            .collect();
        if text.len() == end {
            return Ok("note not found");
        }
    }

    let mut staged = tempfile::NamedTempFile::new_in(dir).map_err(not_started)?;
    staged.write_all(text.as_bytes()).map_err(not_started)?;
    staged.as_file().sync_all().map_err(not_started)?;
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    staged
        .persist(path)
        .map_err(|error| ToolError::Execution(format!("memory file: {error}")))?;
    Ok(if remember { "saved" } else { "deleted" })
}

#[cfg(test)]
#[test]
fn a_busy_edit_preserves_the_notes_and_can_be_retried() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.md");
    fs::write(&path, "- keep\r\n- forget  this\r\n- forget this\r\n").unwrap();
    let lock = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path.with_added_extension("lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let cancel = CancellationToken::new();
    assert!(matches!(
        update(&path, "forget this", false, &cancel),
        Err(ToolError::NotStarted(_))
    ));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "- keep\r\n- forget  this\r\n- forget this\r\n"
    );
    drop(lock);
    assert_eq!(
        update(&path, "forget this", false, &cancel).unwrap(),
        "deleted"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "- keep\r\n");
}
