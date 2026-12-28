//! Tools and the [`ToolInvoker`].
//!
//! Tool providers register through [`provide_tools`]; the service key is
//! private, so the only way to reach a tool is [`ToolInvoker::invoke`], which
//! always runs the [`ToolBeforeInvoke`] chain first.

use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use rah_kernel::{KernelHandle, Scope, ScopeError, ServiceKey};
use rah_protocol::{
    IMAGE_MEDIA_TYPES, ImageContent, PermissionLevel, SessionId, ToolCall, ToolCallId, ToolContent,
    ToolDefinition, ToolEffect, ToolName, ToolOutput,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::hooks::{
    ApprovalRequest, ToolAfterInvoke, ToolApproval, ToolBeforeInvoke, ToolCompletion, ToolDecision,
    ToolInputRepair, ToolRequestContext,
};

pub mod text;

/// Service name tool providers declare in their manifest's `provides`.
pub const TOOLS_SERVICE: &str = "tools";

/// The preset tool that selects definitions for a subsequent model request.
pub const TOOL_SELECTION_NAME: &str = "tools.select";

#[async_trait]
pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;

    /// Runs the tool. `input` is model-supplied and untrusted; validate it.
    async fn call(&self, input: Value, cx: ToolContext) -> Result<ToolOutput, ToolError>;
}

#[derive(Clone, Debug)]
pub struct ToolContext {
    pub session: SessionId,
    /// The call's id, as in the `tool.after_invoke` completion (ADR 0060).
    pub call: ToolCallId,
    pub cancel: CancellationToken,
}

/// How a tool call failed. `InvalidInput` and `NotStarted` mean nothing was
/// done, so the effect is `none`; `Execution` and `Cancelled` on a mutating
/// tool leave its effect `uncertain`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The call was refused or could not start (for example a busy or
    /// missing backend); nothing was attempted.
    #[error("not started: {0}")]
    NotStarted(String),
    #[error("execution failed: {0}")]
    Execution(String),
    #[error("cancelled")]
    Cancelled,
}

struct ToolSet(Vec<Arc<dyn Tool>>);

const TOOLS: ServiceKey<ToolSet> = ServiceKey::new(TOOLS_SERVICE);

/// What the model reads when the user declines a call. The model tends to
/// send a declined call again unchanged, which asks the user the same
/// question each time.
const USER_REJECTION: &str =
    "rejected by the user; do not send the same call again, ask what to do instead";

/// Service name of tool admission providers (ADR 0045).
pub const TOOL_ADMISSION_SERVICE: &str = "tool-admission";

/// Tool admission providers. Every mounted instance is asked; the first
/// refusal wins.
pub const TOOL_ADMISSION: ServiceKey<dyn ToolAdmission> = ServiceKey::new(TOOL_ADMISSION_SERVICE);

/// Admits authorized tool calls before they start, for example to bound how
/// many calls run at once. The [`ToolInvoker`] asks every provider after the
/// policy allowed a call and holds the permits while the tool runs, so a
/// count is released however the call ends: completion, failure,
/// cancellation or a dropped invocation.
pub trait ToolAdmission: Send + Sync {
    /// Admits the call or refuses it with a reason. It must not wait; a
    /// refused call is not started and its effect is `none`.
    fn admit(&self, request: &ToolRequestContext) -> Result<ToolPermit, String>;
}

/// Held while an admitted call runs; dropping it releases the admission.
pub struct ToolPermit {
    _guard: Box<dyn std::any::Any + Send + Sync>,
}

impl ToolPermit {
    /// A permit that drops `guard` when the call ends.
    pub fn new(guard: impl std::any::Any + Send + Sync) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

impl std::fmt::Debug for ToolPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ToolPermit")
    }
}

/// Service name of the tool guard expectation (ADR 0072).
pub const TOOL_GUARD_SERVICE: &str = "tool-guard";

/// Whether tool calls must be decided by a policy. The distribution
/// provides it; the [`ToolInvoker`] asks every instance.
pub const TOOL_GUARD: ServiceKey<dyn ToolGuard> = ServiceKey::new(TOOL_GUARD_SERVICE);

/// States that the composition is meant to run with a tool policy. While
/// any provider requires one, a call that no `tool.before_invoke` handler
/// decided is denied instead of allowed, so a policy that is restarting,
/// failed or not mounted yet never leaves tool calls unguarded.
pub trait ToolGuard: Send + Sync {
    /// Whether an undecided call must be denied.
    fn required(&self) -> bool;
}

/// Registers this plugin's tools. The manifest must declare `provides = ["tools"]`.
pub fn provide_tools(scope: &mut Scope, tools: Vec<Arc<dyn Tool>>) -> Result<(), ScopeError> {
    scope.provide(TOOLS, Arc::new(ToolSet(tools)))
}

/// One requested invocation. `call.id` is host-allocated.
#[derive(Clone, Debug)]
pub struct Invocation {
    pub session: SessionId,
    pub call: ToolCall,
    pub cancel: CancellationToken,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InvocationOutcome {
    pub output: ToolOutput,
    pub effect: ToolEffect,
    /// Whether policy allowed the call (it may still have failed).
    pub authorized: bool,
}

/// The single path from a model tool request to a tool.
#[derive(Clone)]
pub struct ToolInvoker {
    kernel: KernelHandle,
}

/// One resolved tool and its repaired arguments. Only ToolInvoker can run it.
/// Keeping the provider private prevents a second lookup or repair after
/// the loop has checked the effective input.
pub struct PreparedInvocation<'a> {
    invoker: &'a ToolInvoker,
    invocation: Invocation,
    resolved: Option<(Arc<dyn Tool>, ToolRequestContext)>,
}

impl PreparedInvocation<'_> {
    pub fn original(&self) -> &ToolCall {
        &self.invocation.call
    }

    pub(crate) fn effective(&self) -> &ToolCall {
        self.resolved
            .as_ref()
            .map_or(self.original(), |(_, request)| &request.call)
    }

    /// Only repaired calls need a second identity for uncertain effects.
    pub fn repaired_input(&self) -> Option<&Value> {
        let input = &self.effective().input;
        (input != &self.original().input).then_some(&input.0)
    }

    pub async fn invoke(self, on_authorized: impl FnOnce() + Send) -> InvocationOutcome {
        self.invoker.run_prepared(self, on_authorized).await
    }
}

impl ToolInvoker {
    pub fn new(kernel: KernelHandle) -> Self {
        Self { kernel }
    }

    /// Whether any authorization handler is mounted. Hosts must warn loudly
    /// when this is `false`.
    pub fn is_guarded(&self) -> bool {
        self.kernel.has_handlers::<ToolBeforeInvoke>()
    }

    /// Whether a [`ToolGuard`] requires a policy. A call that no handler
    /// decides is then denied.
    pub fn guard_required(&self) -> bool {
        self.kernel
            .get_all(TOOL_GUARD)
            .iter()
            .any(|(_, guard)| guard.required())
    }

    /// Definitions of all mounted tools; on name clashes the oldest provider
    /// wins.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut definitions: Vec<ToolDefinition> = Vec::new();
        for tool in self.tools() {
            let definition = tool.definition();
            if !definitions.iter().any(|d| d.name == definition.name) {
                definitions.push(definition);
            }
        }
        definitions
    }

    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.kernel
            .get_all(TOOLS)
            .into_iter()
            .flat_map(|(_, set)| set.0.clone())
            .collect()
    }

    fn find(&self, name: &ToolName) -> Option<(Arc<dyn Tool>, ToolDefinition)> {
        self.tools().into_iter().find_map(|tool| {
            let definition = tool.definition();
            (definition.name == *name).then_some((tool, definition))
        })
    }

    async fn decide(&self, request: &ToolRequestContext) -> Result<(), String> {
        let decision = match self.kernel.bail::<ToolBeforeInvoke>(request.clone()).await {
            Ok(Some(decision)) => decision,
            // No handler decided: allowed only where no policy is expected.
            Ok(None) if self.guard_required() => {
                return Err("no tool policy is active; the call was not decided".to_owned());
            }
            Ok(None) => ToolDecision::Allow,
            Err(error) => return Err(format!("policy failure: {error}")),
        };
        match decision {
            ToolDecision::Allow => Ok(()),
            ToolDecision::Deny { reason } => Err(reason),
            ToolDecision::Ask { reason, level } => {
                let approval = ApprovalRequest {
                    request: request.clone(),
                    reason,
                    level,
                };
                match self.kernel.bail::<ToolApproval>(approval).await {
                    Ok(Some(true)) => Ok(()),
                    Ok(Some(false)) => Err(USER_REJECTION.to_owned()),
                    Ok(None) => Err("approval required but no approver is available".to_owned()),
                    Err(error) => Err(format!("approval failure: {error}")),
                }
            }
        }
    }

    /// Asks every [`ToolAdmission`] provider; the first refusal wins and
    /// releases the permits already given. A panicking provider refuses.
    fn admit(&self, request: &ToolRequestContext) -> Result<Vec<ToolPermit>, String> {
        let mut permits = Vec::new();
        for (instance, admission) in self.kernel.get_all(TOOL_ADMISSION) {
            let admitted =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| admission.admit(request)))
                    .unwrap_or_else(|_| Err(format!("tool admission `{instance}` panicked")));
            permits.push(admitted?);
        }
        Ok(permits)
    }

    /// Authorizes and runs one call. `on_authorized` runs after the policy
    /// allowed the call and before the tool starts. Never retries.
    pub async fn invoke(
        &self,
        invocation: Invocation,
        on_authorized: impl FnOnce() + Send,
    ) -> InvocationOutcome {
        self.prepare(invocation).await.invoke(on_authorized).await
    }

    /// Resolve and repair once, without authorizing or starting the call.
    pub(crate) async fn prepare(&self, invocation: Invocation) -> PreparedInvocation<'_> {
        let resolved = if let Some((tool, definition)) = self.find(&invocation.call.name) {
            let mut request = ToolRequestContext {
                session: invocation.session.clone(),
                call: invocation.call.clone(),
                definition,
            };
            // Only the input may change. A failed repair leaves it as sent.
            if let Ok(repaired) = self
                .kernel
                .waterfall::<ToolInputRepair>(request.clone())
                .await
            {
                request.call.input = repaired.call.input;
            }
            Some((tool, request))
        } else {
            None
        };
        PreparedInvocation {
            invoker: self,
            invocation,
            resolved,
        }
    }

    async fn run_prepared(
        &self,
        prepared: PreparedInvocation<'_>,
        on_authorized: impl FnOnce() + Send,
    ) -> InvocationOutcome {
        let Invocation {
            session,
            call,
            cancel,
        } = prepared.invocation;
        let Some((tool, request)) = prepared.resolved else {
            return rejected(format!("unknown tool `{}`", call.name));
        };
        let call = request.call.clone();
        // Cancellation while the policy or an approver decides (an approval
        // can wait for minutes) ends the call; nothing has started yet.
        let decision = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            decision = self.decide(&request) => Some(decision),
        };
        match decision {
            Some(Err(reason)) => return rejected(format!("denied: {reason}")),
            None => return rejected("cancelled before the tool started".to_owned()),
            Some(Ok(())) if cancel.is_cancelled() => {
                return rejected("cancelled before the tool started".to_owned());
            }
            Some(Ok(())) => {}
        }
        // Held until the tool has returned or was cancelled; dropping the
        // invocation releases them too.
        let permits = match self.admit(&request) {
            Ok(permits) => permits,
            Err(reason) => return rejected(format!("not started: {reason}")),
        };
        on_authorized();

        let mutating = matches!(
            request.definition.permission,
            PermissionLevel::Write | PermissionLevel::Execute
        );
        let cx = ToolContext {
            session,
            call: call.id.clone(),
            cancel: cancel.clone(),
        };
        // A panicking tool fails its call like any other error, so the turn
        // goes on and a mutating tool's effect is recorded as uncertain.
        let running = std::panic::AssertUnwindSafe(tool.call(call.input.0, cx)).catch_unwind();
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ToolError::Cancelled),
            result = running => result
                .unwrap_or_else(|_| Err(ToolError::Execution("the tool panicked".into()))),
        };
        drop(permits);
        let uncertain = if mutating {
            ToolEffect::Uncertain
        } else {
            ToolEffect::None
        };
        let (output, effect) = match result {
            Ok(output) if mutating => (output, ToolEffect::Completed),
            Ok(output) => (output, ToolEffect::None),
            Err(error @ (ToolError::InvalidInput(_) | ToolError::NotStarted(_))) => {
                (error_output(error.to_string()), ToolEffect::None)
            }
            Err(error) => (error_output(error.to_string()), uncertain),
        };
        let completion = ToolCompletion {
            request,
            output,
            effect,
        };
        let output = match self.kernel.waterfall::<ToolAfterInvoke>(completion).await {
            Ok(completion) => completion.output,
            Err(error) => error_output(format!("output post-processing failed: {error}")),
        };
        InvocationOutcome {
            output,
            effect,
            authorized: true,
        }
    }
}

/// The most base64 characters one image may have (3 MiB of image bytes).
pub const MAX_IMAGE_DATA: usize = 4 * 1024 * 1024;

/// Checks an image from a tool, such as an MCP server or a process plugin,
/// and returns it as content. The media type must be one of
/// [`IMAGE_MEDIA_TYPES`] and the data padded standard base64 of at most
/// [`MAX_IMAGE_DATA`] characters. The bytes themselves are not decoded.
pub fn image(media_type: &str, data: &str) -> Result<ToolContent, String> {
    let media_type = media_type.trim().to_ascii_lowercase();
    if !IMAGE_MEDIA_TYPES.contains(&media_type.as_str()) {
        return Err(format!("unsupported image type `{media_type}`"));
    }
    if data.is_empty() || data.len() > MAX_IMAGE_DATA {
        return Err(format!(
            "the image has {} base64 characters; 1 to {MAX_IMAGE_DATA} are allowed",
            data.len()
        ));
    }
    let body = data.trim_end_matches('=');
    let valid = data.len().is_multiple_of(4)
        && data.len() - body.len() <= 2
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/');
    if !valid {
        return Err("the image data is not standard base64".into());
    }
    Ok(ToolContent::Image(ImageContent {
        media_type,
        data: data.to_owned(),
    }))
}

/// A short text that stands for an image where the image cannot be shown,
/// such as for a model without image input.
pub fn describe_image(image: &ImageContent) -> String {
    let bytes = image.data.len() / 4 * 3;
    let size = if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KiB", bytes.div_ceil(1024))
    };
    format!("[{} image, {size}]", image.media_type)
}

fn error_output(text: String) -> ToolOutput {
    ToolOutput {
        content: vec![ToolContent::Text(text)],
        is_error: true,
    }
}

fn rejected(text: String) -> InvocationOutcome {
    InvocationOutcome {
        output: error_output(text),
        effect: ToolEffect::None,
        authorized: false,
    }
}
