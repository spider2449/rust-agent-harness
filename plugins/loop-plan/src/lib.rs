//! `loop-plan`: a plan-and-execute agent loop, interchangeable with
//! `loop-react`.
//!
//! 1. Plan: one model request without tools asks for a short numbered plan.
//!    The plan is recorded as an assistant message.
//! 2. Execute: each plan step (at most `max_steps`) runs as a bounded model
//!    and tool loop (at most `max_rounds_per_step` model requests that may
//!    call tools). A system item gives the plan and the current step; results
//!    of earlier steps stay in the context. A step ends when the model answers
//!    without tool calls. When its tool rounds are used up, one more request
//!    without tools asks for the step's result from what it has.
//!
//! The answer of the turn is the text of the last step. Like every loop, it
//! applies `model.before_request`, routes every tool call through the
//! [`ToolInvoker`](rah_api::tools::ToolInvoker), appends every step to the
//! session log before continuing (a resumed session never re-executes a tool
//! call), resolves the model per request, and runs each turn as a task of
//! this plugin's scope.
//!
//! Model requests are opened again as in `loop-react` (ADR 0051):
//! `retries` (default 10) and `retry_delay_ms` (default 2000).
//!
//! Configuration: `{ "max_steps": 8, "max_rounds_per_step": 16, "retries": 10,
//! "retry_delay_ms": 2000 }`.

use std::sync::Arc;

use futures::channel::mpsc;
use rah_api::{
    CancellationToken, KernelHandle, Plugin, PluginError, PluginId, PluginManifest, Scope,
    agent_loop::{
        AgentLoop, LOOP, RunningTurn, RunningTurns, SteeringInbox, ToolLoopStop, ToolProgress,
        TurnEvent, TurnRequest, TurnSteering, TurnStream,
    },
    async_trait,
    hooks::ModelBeforeRequest,
    kernel::Spawner,
    model::MODEL,
    retry::RetryPolicy,
    session::{SESSION, SessionLog, rebuild_context},
    tools::{Invocation, ToolInvoker},
};
use rah_protocol::{
    AgentErrorCode, AgentEvent, AgentOutput, ContextItem, Message, MessageRole, ModelRequest,
    ModelRequestId, RequestId, SessionEntry, SessionId, ToolCall, ToolCallId, ToolDefinition,
    ToolInput, ToolName,
};
use serde::Deserialize;

const PLAN_INSTRUCTION: &str = "Before acting, write a short numbered plan (at most a few \
steps) for the user's next request. Reply with the plan only; do not carry it out yet.";

pub struct PlanLoopPlugin {
    manifest: PluginManifest,
}

impl PlanLoopPlugin {
    pub fn new(id: impl Into<PluginId>) -> Self {
        Self {
            manifest: PluginManifest::new(id, env!("CARGO_PKG_VERSION"))
                .provides(["loop"])
                .requires(["session"])
                .optional([
                    "model",
                    "workspace-turns",
                    "sandbox",
                    "running-turns",
                    "file-undo",
                ]),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    retries: Option<u32>,
    retry_delay_ms: Option<u64>,
    max_steps: Option<usize>,
    max_rounds_per_step: Option<u32>,
}

#[async_trait]
impl Plugin for PlanLoopPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn check_config(&self, config: &serde_json::Value) -> Result<(), PluginError> {
        let config: Config = rah_api::config::parse(config)?;
        RetryPolicy::from_settings(config.retries, config.retry_delay_ms)?;
        Ok(())
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let config: Config = rah_api::config::parse(scope.config())?;
        let plan = PlanLoop {
            kernel: scope.kernel(),
            session: scope.inject(SESSION)?,
            spawner: scope.spawner(),
            running: scope
                .inject_optional(rah_api::agent_loop::RUNNING_TURNS)?
                .unwrap_or_default(),
            max_steps: config.max_steps.unwrap_or(8).max(1),
            max_rounds: config.max_rounds_per_step.unwrap_or(16).max(1),
            retry: RetryPolicy::from_settings(config.retries, config.retry_delay_ms)?,
        };
        scope.provide(LOOP, Arc::new(plan))?;
        Ok(())
    }
}

/// The steps of a plan: numbered or bulleted lines, or the whole text.
pub fn steps(plan: &str, max: usize) -> Vec<String> {
    let listed: Vec<String> = plan
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
            let numbered =
                rest.len() < line.len() && (rest.starts_with('.') || rest.starts_with(')'));
            if numbered {
                Some(rest[1..].trim())
            } else {
                line.strip_prefix("- ")
                    .or_else(|| line.strip_prefix("* "))
                    .map(str::trim)
            }
        })
        .filter(|step| !step.is_empty())
        .map(str::to_owned)
        .collect();
    let mut steps = if listed.is_empty() {
        vec![plan.trim().to_owned()]
    } else {
        listed
    };
    steps.truncate(max);
    steps
}

struct PlanLoop {
    kernel: KernelHandle,
    session: Arc<dyn SessionLog>,
    spawner: Spawner,
    running: Arc<RunningTurns>,
    max_steps: usize,
    max_rounds: u32,
    retry: RetryPolicy,
}

impl AgentLoop for PlanLoop {
    fn run_turn(&self, request: TurnRequest) -> TurnStream {
        self.run_steerable_turn(request).0
    }

    fn run_steerable_turn(&self, request: TurnRequest) -> (TurnStream, Option<TurnSteering>) {
        let (sender, receiver) = mpsc::unbounded();
        // One turn per session: a second one records nothing.
        let running = match self.running.admit(&request.session) {
            Ok(guard) => guard,
            Err(reason) => {
                let _ = sender.unbounded_send(AgentEvent::Failed {
                    session_id: request.session,
                    code: AgentErrorCode::InvalidRequest,
                    message: reason.into(),
                });
                return (Box::pin(receiver), None);
            }
        };
        let (steering, inbox) = TurnSteering::channel();
        let turn = Turn {
            steering: inbox,
            origin: request.origin,
            kernel: self.kernel.clone(),
            session: self.session.clone(),
            max_steps: self.max_steps,
            max_rounds: self.max_rounds,
            retry: self.retry,
            id: RequestId::new(),
            sid: request.session.clone(),
            cancel: request.cancel.clone(),
            stop: self.spawner.cancellation(),
            events: sender.clone(),
        };
        let input = request.input;
        let spawned = self.spawner.spawn(async move {
            turn.run(input, running).await;
        });
        if !spawned {
            let _ = sender.unbounded_send(AgentEvent::Failed {
                session_id: request.session,
                code: AgentErrorCode::Internal,
                message: "the agent loop is shutting down".into(),
            });
        }
        drop(sender);
        (Box::pin(receiver), Some(steering))
    }
}

struct Failure {
    code: AgentErrorCode,
    message: String,
}

fn failure(code: AgentErrorCode, message: impl Into<String>) -> Failure {
    Failure {
        code,
        message: message.into(),
    }
}

enum Ended {
    Completed(String),
    Cancelled,
}

type Calls = rah_api::retry::ModelCalls;

struct Turn {
    steering: SteeringInbox,
    origin: rah_api::agent_loop::TurnOrigin,
    kernel: KernelHandle,
    session: Arc<dyn SessionLog>,
    max_steps: usize,
    max_rounds: u32,
    retry: RetryPolicy,
    id: RequestId,
    sid: SessionId,
    cancel: CancellationToken,
    stop: CancellationToken,
    events: mpsc::UnboundedSender<AgentEvent>,
}

impl Turn {
    async fn record_steering(
        &self,
        items: &mut Vec<ContextItem>,
        completing: bool,
    ) -> Result<bool, Failure> {
        self.steering
            .record_pending(
                self.session.as_ref(),
                &self.sid,
                &self.id,
                items,
                completing,
            )
            .await
            .map_err(|error| failure(AgentErrorCode::Session, error.to_string()))
    }

    fn emit(&self, event: AgentEvent) {
        self.kernel.emit(&TurnEvent {
            event: event.clone(),
        });
        let _ = self.events.unbounded_send(event);
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_cancelled() || self.stop.is_cancelled() || self.events.is_closed()
    }

    async fn append(&self, entry: SessionEntry) -> Result<u64, Failure> {
        self.session
            .append(&self.sid, entry)
            .await
            .map_err(|error| failure(AgentErrorCode::Session, error.to_string()))
    }

    async fn run(self, input: String, running: RunningTurn) {
        let history = match rah_api::agent_loop::open_turn_history(
            &self.kernel,
            self.session.as_ref(),
            &self.sid,
        )
        .await
        {
            Ok(opened) => opened,
            Err(message) => {
                self.steering.close();
                drop(running);
                self.emit(AgentEvent::Failed {
                    session_id: self.sid.clone(),
                    code: AgentErrorCode::Session,
                    message: message.to_string(),
                });
                return;
            }
        };
        self.emit(AgentEvent::Started {
            session_id: self.sid.clone(),
            request_id: self.id.clone(),
        });
        let outcome = self.drive(input, &history.records).await;
        let sid = self.sid.clone();
        let terminal = match outcome {
            Ok(Ended::Completed(text)) => match self
                .append(SessionEntry::TurnCompleted {
                    turn: self.id.clone(),
                })
                .await
            {
                Ok(_) => AgentEvent::Completed {
                    session_id: sid,
                    output: AgentOutput {
                        message: Message {
                            role: MessageRole::Assistant,
                            content: text,
                        },
                    },
                },
                Err(error) => AgentEvent::Failed {
                    session_id: sid,
                    code: error.code,
                    message: error.message,
                },
            },
            Ok(Ended::Cancelled) => {
                let _ = self
                    .append(SessionEntry::TurnFailed {
                        turn: self.id.clone(),
                        message: "cancelled".into(),
                    })
                    .await;
                AgentEvent::Cancelled { session_id: sid }
            }
            Err(error) => {
                let _ = self
                    .append(SessionEntry::TurnFailed {
                        turn: self.id.clone(),
                        message: error.message.clone(),
                    })
                    .await;
                AgentEvent::Failed {
                    session_id: sid,
                    code: error.code,
                    message: error.message,
                }
            }
        };
        self.steering.close();
        drop(running);
        self.emit(terminal);
    }

    async fn assistant(&self, text: &str) -> Result<(), Failure> {
        if text.is_empty() {
            return Ok(());
        }
        self.append(SessionEntry::AssistantMessage {
            turn: self.id.clone(),
            text: text.to_owned(),
        })
        .await
        .map(|_| ())
    }

    async fn drive(
        &self,
        input: String,
        history: &[rah_protocol::SessionRecord],
    ) -> Result<Ended, Failure> {
        let mut items = rebuild_context(history);
        let input = rah_api::undo::record_turn_start(
            &self.kernel,
            self.session.as_ref(),
            &self.sid,
            &self.id,
            self.origin,
            input,
            history,
        )
        .await
        .map_err(|error| failure(AgentErrorCode::Session, error.to_string()))?;
        let user = ContextItem::User { text: input };

        // Plan: no tools, the instruction just before the request.
        let mut planning = items.clone();
        planning.push(ContextItem::System {
            text: PLAN_INSTRUCTION.into(),
        });
        planning.push(user.clone());
        let Some((plan, _)) = self.model_round(planning, Vec::new()).await? else {
            return Ok(Ended::Cancelled);
        };
        self.assistant(&plan).await?;
        let steps = steps(&plan, self.max_steps);

        items.push(user);
        let invoker = ToolInvoker::new(self.kernel.clone());
        let mut progress = ToolProgress::default();
        let mut answer = String::new();
        'steps: for (index, step) in steps.iter().enumerate() {
            progress.reset_streak();
            let instruction = ContextItem::System {
                text: format!(
                    "Plan:\n{plan}\n\nYou are on step {} of {}: {step}\nUse tools as needed. \
                     When this step is done, reply with its result and no tool calls.",
                    index + 1,
                    steps.len()
                ),
            };
            let mut rounds = 0;
            let mut steered = false;
            let mut stop: Option<ToolLoopStop> = None;
            loop {
                if self.cancelled() {
                    return Ok(Ended::Cancelled);
                }
                if self.record_steering(&mut items, false).await? {
                    steered = true;
                    progress.reset_streak();
                }
                // With the tool rounds used up, one more request without
                // tools asks for the step's result from what it has.
                let last = stop.is_some() || rounds >= self.max_rounds;
                rounds = rounds.saturating_add(1);
                // Put the instruction just before the latest user input.
                let mut context = items.clone();
                let at = context
                    .iter()
                    .rposition(|item| {
                        matches!(
                            item,
                            ContextItem::User { .. } | ContextItem::UserGuidance { .. }
                        )
                    })
                    .unwrap_or(context.len());
                context.insert(
                    at,
                    if steered {
                        ContextItem::System {
                            text: format!(
                                "Earlier plan:\n{plan}\n\nContinue the turn following the latest \
                                 user guidance. Adapt the earlier plan as needed. Use tools as \
                                 needed and reply with the result when done."
                            ),
                        }
                    } else {
                        instruction.clone()
                    },
                );
                let tools = if last {
                    let reason = stop.map_or_else(
                        || {
                            format!(
                                "This step has used all {} model rounds that may call tools.",
                                self.max_rounds
                            )
                        },
                        |stop| stop.message().to_owned(),
                    );
                    context.push(ContextItem::System {
                        text: format!(
                            "{reason} Do not request tools. Reply now with the result from what \
                             you have gathered, and say briefly what remains unfinished."
                        ),
                    });
                    Vec::new()
                } else {
                    invoker.definitions()
                };
                let Some((text, calls)) = self.model_round(context, tools).await? else {
                    return Ok(Ended::Cancelled);
                };
                if last && text.is_empty() {
                    let message = stop.map_or_else(
                        || {
                            format!(
                                "step {} exceeded {} model rounds and the model gave no result",
                                index + 1,
                                self.max_rounds
                            )
                        },
                        |stop| format!("{} The model gave no final answer.", stop.message()),
                    );
                    return Err(failure(AgentErrorCode::Model, message));
                }
                self.assistant(&text).await?;
                if !text.is_empty() {
                    items.push(ContextItem::Assistant { text: text.clone() });
                }
                // Tool calls a provider sends in the last round anyway are not run.
                if calls.is_empty() || last {
                    let completing = stop.is_some() || steered || index + 1 == steps.len();
                    if completing && self.record_steering(&mut items, true).await? {
                        steered = true;
                        continue;
                    }
                    answer = text;
                    if completing {
                        break 'steps;
                    }
                    break;
                }
                progress.start_round();
                for (call_id, name, arguments) in calls {
                    if self.cancelled() {
                        return Ok(Ended::Cancelled);
                    }
                    if self.steering.has_pending() {
                        break;
                    }
                    if progress.uncertain(&name, &arguments) {
                        stop = Some(ToolLoopStop::UncertainEffect);
                        break;
                    }
                    let effect = self
                        .tool_round(&invoker, &mut items, call_id, name, arguments)
                        .await?;
                    progress.record(&items, effect);
                }
                if stop.is_none() && !self.steering.has_pending() && progress.finish_round() {
                    stop = Some(ToolLoopStop::RepeatedResults);
                }
            }
        }
        Ok(Ended::Completed(answer))
    }

    /// One model request. `None` means the turn was cancelled.
    async fn model_round(
        &self,
        items: Vec<ContextItem>,
        tools: Vec<ToolDefinition>,
    ) -> Result<Option<(String, Calls)>, Failure> {
        let model = self
            .kernel
            .get(MODEL)
            .ok_or_else(|| failure(AgentErrorCode::Model, "no model provider is mounted"))?;
        let request = ModelRequest {
            model: None,
            items,
            tools,
        };
        let request = self
            .kernel
            .waterfall::<ModelBeforeRequest>(request)
            .await
            .map_err(|error| failure(AgentErrorCode::Internal, error.to_string()))?;
        let model_request_id = ModelRequestId::new();
        self.emit(AgentEvent::ModelRequestStarted {
            session_id: self.sid.clone(),
            model_request_id: model_request_id.clone(),
        });
        let response = rah_api::retry::complete(
            model.as_ref(),
            &self.kernel,
            request,
            &self.cancel,
            &self.retry,
            (&self.sid, &model_request_id),
            |event| self.emit(event),
        );
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Ok(None),
            () = self.stop.cancelled() => Ok(None),
            result = response => result
                .map(Some)
                .map_err(|error| failure(AgentErrorCode::Model, error.to_string())),
        }
    }

    async fn tool_round(
        &self,
        invoker: &ToolInvoker,
        items: &mut Vec<ContextItem>,
        call_id: String,
        name: ToolName,
        arguments: serde_json::Value,
    ) -> Result<rah_protocol::ToolEffect, Failure> {
        let tool_call = ToolCall {
            id: ToolCallId::new(),
            name: name.clone(),
            input: ToolInput(arguments.clone()),
        };
        self.append(SessionEntry::ToolCall {
            turn: self.id.clone(),
            call_id: call_id.clone(),
            tool_call_id: tool_call.id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
        })
        .await?;
        items.push(ContextItem::ToolCall {
            call_id: call_id.clone(),
            name,
            arguments,
        });
        self.emit(AgentEvent::ToolRequested {
            session_id: self.sid.clone(),
            tool_call: tool_call.clone(),
        });
        let invocation = Invocation {
            session: self.sid.clone(),
            call: tool_call.clone(),
            cancel: self.cancel.clone(),
        };
        // Sent when the policy has allowed the call and the tool starts, so a
        // frontend can show it running (and not while it waits for approval).
        let outcome = invoker
            .invoke(invocation, || {
                self.emit(AgentEvent::ToolStarted {
                    session_id: self.sid.clone(),
                    tool_call_id: tool_call.id.clone(),
                });
            })
            .await;
        self.append(SessionEntry::ToolResult {
            turn: self.id.clone(),
            call_id: call_id.clone(),
            output: outcome.output.clone(),
            effect: outcome.effect,
        })
        .await?;
        items.push(ContextItem::ToolResult {
            call_id,
            output: outcome.output.clone(),
        });
        self.emit(AgentEvent::ToolFinished {
            session_id: self.sid.clone(),
            tool_call_id: tool_call.id,
            output: outcome.output,
        });
        Ok(outcome.effect)
    }
}

impl PlanLoopPlugin {
    /// An example configuration, mostly the defaults, for reference (the Web
    /// UI shows it in an empty configuration editor). It is never applied.
    pub const CONFIG_EXAMPLE: &str = r#"{
  "max_steps": 8,
  "max_rounds_per_step": 16,
  "retries": 10,
  "retry_delay_ms": 2000
}"#;
}

#[cfg(test)]
mod tests {
    use super::steps;

    #[test]
    fn plans_split_into_numbered_or_bulleted_steps() {
        assert_eq!(
            steps("1. Read the file\n2) Fix it\nThen done", 8),
            ["Read the file", "Fix it"]
        );
        assert_eq!(steps("Plan:\n- one\n* two\n", 8), ["one", "two"]);
        assert_eq!(steps("Just answer.", 8), ["Just answer."]);
        assert_eq!(steps("1. a\n2. b\n3. c", 2), ["a", "b"]);
        assert_eq!(steps("2024 was a year", 8), ["2024 was a year"]);
    }
}

#[cfg(test)]
#[test]
fn the_config_example_is_a_valid_configuration() {
    let parsed: Result<Config, _> = serde_json::from_str(PlanLoopPlugin::CONFIG_EXAMPLE);
    assert!(parsed.is_ok(), "{:?}", parsed.err());
}
