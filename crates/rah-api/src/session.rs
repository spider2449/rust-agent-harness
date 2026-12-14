//! The `session` service: append-only session logs with fork and replay.

use async_trait::async_trait;
use rah_kernel::ServiceKey;
use rah_protocol::{
    ContextItem, SessionEntry, SessionId, SessionInfo, SessionRecord, ToolContent, ToolEffect,
    ToolOutput,
};

pub mod export;

pub const SESSION: ServiceKey<dyn SessionLog> = ServiceKey::new("session");

/// Provider-owned reservation. Dropping it releases the session.
pub type SessionLease = Box<dyn Send + Sync>;

#[async_trait]
pub trait SessionLog: Send + Sync {
    async fn create(&self) -> Result<SessionInfo, SessionError>;

    /// Appends one entry and returns its sequence number.
    async fn append(&self, session: &SessionId, entry: SessionEntry) -> Result<u64, SessionError>;

    /// All records visible in a session, including a fork's parent prefix.
    async fn read(&self, session: &SessionId) -> Result<Vec<SessionRecord>, SessionError>;

    /// Reserve the session before loading a writable turn. Providers with
    /// shared storage should also require this lease when archiving a log.
    /// The default relies on the distribution's local RunningTurns guard.
    async fn reserve_turn(&self, _session: &SessionId) -> Result<SessionLease, SessionError> {
        Ok(Box::new(()))
    }

    /// History and recorded workspace for a turn. Older sessions can have no workspace.
    async fn turn_history(
        &self,
        session: &SessionId,
    ) -> Result<(Vec<SessionRecord>, Option<String>), SessionError> {
        let history = self.read(session).await?;
        let workspace = self
            .list()
            .await?
            .into_iter()
            .find(|info| info.id == *session)
            .ok_or_else(|| SessionError::NotFound(session.clone()))?
            .workspace;
        Ok((history, workspace))
    }

    /// Creates a session continuing from `session` after record `at`.
    async fn fork(&self, session: &SessionId, at: u64) -> Result<SessionInfo, SessionError>;

    async fn list(&self) -> Result<Vec<SessionInfo>, SessionError>;

    /// Sets or, with `None`, clears the session's title. Records are never
    /// rewritten; providers store the title as metadata.
    async fn rename(
        &self,
        session: &SessionId,
        title: Option<String>,
    ) -> Result<SessionInfo, SessionError> {
        let _ = (session, title);
        Err(SessionError::Unsupported("rename"))
    }

    /// Sets `title` only if the session has none, so a generated title never
    /// replaces one set meanwhile. Returns whether it was set. Providers
    /// should check and write atomically; this default does not.
    async fn rename_if_untitled(
        &self,
        session: &SessionId,
        title: String,
    ) -> Result<bool, SessionError> {
        let untitled = self
            .list()
            .await?
            .iter()
            .any(|info| info.id == *session && info.title.is_none());
        if untitled {
            self.rename(session, Some(title)).await?;
        }
        Ok(untitled)
    }

    /// Removes the session from the list. Refused while forks of it exist,
    /// since they read its records. Providers that share the host's turn
    /// admission should reserve the session through the deletion. Providers
    /// should keep the data recoverable rather than destroy it.
    async fn delete(&self, session: &SessionId) -> Result<(), SessionError> {
        let _ = session;
        Err(SessionError::Unsupported("delete"))
    }
}

/// Emitted by a session provider after each successful append. Plugins that
/// react to session progress (titles, indexing) subscribe to it.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionAppended {
    pub session: SessionId,
    pub seq: u64,
    pub entry: SessionEntry,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("session `{0}` does not exist")]
    NotFound(SessionId),
    #[error("session `{0}` is in use; wait for the current operation to finish")]
    Busy(SessionId),
    #[error("cannot fork session `{session}` at {at}; it has {last} records")]
    InvalidFork {
        session: SessionId,
        at: u64,
        last: u64,
    },
    #[error("a fork chain can contain at most {0} sessions")]
    ForkDepthLimit(usize),
    #[error("session `{session}` is corrupt: {detail}")]
    Corrupt { session: SessionId, detail: String },
    #[error("session storage failed: {0}")]
    Io(String),
    #[error("session `{session}` has forks; delete them first: {}", forks.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))]
    HasForks {
        session: SessionId,
        forks: Vec<SessionId>,
    },
    #[error("the title is empty")]
    InvalidTitle,
    #[error("this session provider does not support `{0}`")]
    Unsupported(&'static str),
}

/// Text recorded for a tool call whose result was never logged.
pub const UNRECORDED_RESULT: &str =
    "no result was recorded; the call may or may not have taken effect and is not replayed";

/// Preserve the original output for audit. Put the warning first so a
/// shortened result can still tell the model why repeating it is unsafe.
pub fn model_tool_output(output: &ToolOutput, effect: ToolEffect) -> ToolOutput {
    let mut result = output.clone();
    if effect == ToolEffect::Uncertain {
        result.content.insert(0, ToolContent::Text(
            "Effect uncertain. This action may already have happened. Verify the outcome before repeating it.".into()
        ));
        result.is_error = true;
    }
    result
}

/// Rebuilds model context from session records. Tool calls are never
/// re-executed: a call without a recorded result gets a synthetic error
/// result marking its effect as unknown.
pub fn rebuild_context(records: &[SessionRecord]) -> Vec<ContextItem> {
    context_before(records, None)
}

/// Reconstruct the history just before appending a new user message.
pub fn history_for_input(records: &[SessionRecord], input: &str) -> Vec<ContextItem> {
    context_before(records, Some(input))
}

fn context_before(records: &[SessionRecord], next_input: Option<&str>) -> Vec<ContextItem> {
    let mut items = Vec::with_capacity(records.len());
    let mut batch_results = 0;
    let mut result_turn = None;
    let mut open: Vec<String> = Vec::new();
    let close = |items: &mut Vec<ContextItem>, open: &mut Vec<String>| {
        for call_id in open.drain(..) {
            items.push(ContextItem::ToolResult {
                call_id,
                output: ToolOutput {
                    content: vec![ToolContent::Text(UNRECORDED_RESULT.to_owned())],
                    is_error: true,
                },
            });
        }
    };
    for (index, record) in records.iter().enumerate() {
        let previous_result = result_turn.take();
        match &record.entry {
            SessionEntry::ToolCall {
                call_id,
                name,
                arguments,
                continues_batch,
                turn,
                ..
            } => {
                // Only explicit continuations may cross a preceding result.
                if !continues_batch || previous_result != Some(turn) {
                    batch_results = 0;
                }
                open.push(call_id.clone());
                items.insert(
                    items.len() - batch_results,
                    ContextItem::ToolCall {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    },
                );
            }
            SessionEntry::ToolResult {
                call_id,
                output,
                turn,
                effect,
            } => {
                result_turn = Some(turn);
                batch_results += 1;
                open.retain(|id| id != call_id);
                items.push(ContextItem::ToolResult {
                    call_id: call_id.clone(),
                    output: model_tool_output(output, *effect),
                });
            }
            SessionEntry::TurnStarted { input, turn } => {
                close(&mut items, &mut open);
                // Only collapse a failed opening attempt immediately followed
                // by the same input. Any intervening event preserves the turn.
                if matches!(records.get(index + 1).map(|r| &r.entry),
                    Some(SessionEntry::TurnFailed { turn: failed, .. }) if failed == turn)
                    && match records.get(index + 2).map(|r| &r.entry) {
                        Some(SessionEntry::TurnStarted { input: next, .. }) => next == input,
                        None => next_input == Some(input.as_str()),
                        _ => false,
                    }
                {
                    continue;
                }
                items.push(ContextItem::User {
                    text: input.clone(),
                });
            }
            SessionEntry::UserMessage { input, .. } => {
                close(&mut items, &mut open);
                items.push(ContextItem::UserGuidance {
                    text: input.clone(),
                });
            }
            SessionEntry::AssistantMessage { text, .. } => {
                close(&mut items, &mut open);
                items.push(ContextItem::Assistant { text: text.clone() });
            }
            SessionEntry::TurnCompleted { .. } | SessionEntry::TurnFailed { .. } => {
                close(&mut items, &mut open);
            }
        }
    }
    close(&mut items, &mut open);
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use rah_protocol::{RequestId, ToolCallId, ToolEffect, ToolName};
    use serde_json::json;

    fn record(seq: u64, entry: SessionEntry) -> SessionRecord {
        SessionRecord { seq, entry }
    }

    #[test]
    fn retry_collapses_only_an_empty_failed_attempt() {
        let turn = RequestId::new();
        let start = |id: RequestId| SessionEntry::TurnStarted {
            turn: id,
            input: "hello".into(),
        };
        let mut records = vec![
            record(1, start(turn.clone())),
            record(
                2,
                SessionEntry::TurnFailed {
                    turn: turn.clone(),
                    message: "rejected".into(),
                },
            ),
        ];
        assert!(history_for_input(&records, "hello").is_empty());
        assert_eq!(history_for_input(&records, "different").len(), 1);
        assert_eq!(rebuild_context(&records).len(), 1);
        records.push(record(3, start(RequestId::new())));
        assert_eq!(rebuild_context(&records).len(), 1);
        records[1].entry = SessionEntry::TurnCompleted { turn };
        assert_eq!(rebuild_context(&records).len(), 2);
    }

    #[test]
    fn interrupted_tool_calls_get_an_unknown_effect_result_and_are_not_replayed() {
        let turn = RequestId::new();
        let records = [
            record(
                1,
                SessionEntry::TurnStarted {
                    turn: turn.clone(),
                    input: "write it".into(),
                },
            ),
            record(
                2,
                SessionEntry::ToolCall {
                    continues_batch: false,
                    turn: turn.clone(),
                    call_id: "c1".into(),
                    tool_call_id: ToolCallId::new(),
                    name: ToolName::new("fs.write"),
                    arguments: json!({"path": "a"}),
                },
            ),
            record(
                3,
                SessionEntry::TurnFailed {
                    turn: turn.clone(),
                    message: "crash".into(),
                },
            ),
            record(
                4,
                SessionEntry::TurnStarted {
                    turn: RequestId::new(),
                    input: "again".into(),
                },
            ),
        ];
        let items = rebuild_context(&records);
        assert_eq!(items.len(), 4);
        assert_eq!(history_for_input(&records[..3], "write it"), items[..3]);
        assert!(matches!(&items[0], ContextItem::User { text } if text == "write it"));
        assert!(matches!(&items[1], ContextItem::ToolCall { call_id, .. } if call_id == "c1"));
        assert!(matches!(
            &items[2],
            ContextItem::ToolResult { call_id, output } if call_id == "c1" && output.is_error
        ));
        assert!(matches!(&items[3], ContextItem::User { text } if text == "again"));
    }

    #[test]
    fn uncertain_results_warn_in_live_and_rebuilt_context_without_changing_the_log() {
        let output = ToolOutput {
            content: vec![ToolContent::Text("timeout".into())],
            is_error: true,
        };
        let records = [record(
            1,
            SessionEntry::ToolResult {
                turn: RequestId::new(),
                call_id: "write".into(),
                output: output.clone(),
                effect: ToolEffect::Uncertain,
            },
        )];
        let live = model_tool_output(&output, ToolEffect::Uncertain);
        assert!(
            matches!(&live.content[..], [ToolContent::Text(note), ToolContent::Text(message)]
            if note.contains("Verify") && message == "timeout")
        );
        assert_eq!(
            history_for_input(&records, "continue"),
            vec![ContextItem::ToolResult {
                call_id: "write".into(),
                output: live
            }]
        );
        assert_eq!(model_tool_output(&output, ToolEffect::Completed), output);
        assert!(
            matches!(&records[0].entry, SessionEntry::ToolResult {output: saved,..} if saved == &output)
        );
    }

    #[test]
    fn recorded_results_are_used_verbatim() {
        let turn = RequestId::new();
        let output = ToolOutput {
            content: vec![ToolContent::Text("ok".into())],
            is_error: false,
        };
        let records = [
            record(
                1,
                SessionEntry::ToolCall {
                    continues_batch: false,
                    turn: turn.clone(),
                    call_id: "c1".into(),
                    tool_call_id: ToolCallId::new(),
                    name: ToolName::new("echo"),
                    arguments: json!({}),
                },
            ),
            record(
                2,
                SessionEntry::ToolResult {
                    turn,
                    call_id: "c1".into(),
                    output: output.clone(),
                    effect: ToolEffect::None,
                },
            ),
        ];
        // The original JSONL representation is unchanged for single calls.
        let legacy = serde_json::to_value(&records[0].entry).unwrap();
        assert!(legacy.get("continues_batch").is_none());
        assert_eq!(
            serde_json::from_value::<SessionEntry>(legacy).unwrap(),
            records[0].entry
        );
        let items = rebuild_context(&records);
        assert_eq!(
            items[1],
            ContextItem::ToolResult {
                call_id: "c1".into(),
                output
            }
        );
    }
}
