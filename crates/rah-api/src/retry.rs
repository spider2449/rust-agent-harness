//! Retry transient model request failures (ADR 0051).
//! The loops can also retry a provider-marked stream interruption by
//! discarding that attempt's provisional output before opening the request again.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use rah_protocol::{AgentEvent, ModelEvent, ModelRequest, ModelRequestId, SessionId, ToolName};
use tokio_util::sync::CancellationToken;

use rah_kernel::KernelHandle;

use crate::{
    hooks::ModelOverflow,
    model::{ModelError, ModelProvider, ModelStream},
};

/// How often and how long to wait before opening a request again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries after the first attempt; 0 never retries.
    pub retries: u32,
    /// The wait before the first retry; it doubles up to `max_gap`.
    pub base: Duration,
    pub max_gap: Duration,
    /// The longest `Retry-After` honored, so a hostile or buggy value cannot
    /// stall a session for hours.
    pub max_retry_after: Duration,
}

/// Retries a provider may be given at most.
pub const MAX_RETRIES: u32 = 100;
const MAX_OVERFLOW_RESENDS: u32 = 3;

impl RetryPolicy {
    /// Ten retries, waiting 2, 4, 8 and then 10 seconds (about 84 seconds in
    /// all, 67 to 101 with jitter), and honoring `Retry-After` up to 15
    /// minutes.
    pub fn standard() -> Self {
        Self::new(10, Duration::from_secs(2))
    }

    /// `retries` retries, the first after `base`, doubling up to five times
    /// `base`.
    pub fn new(retries: u32, base: Duration) -> Self {
        Self {
            retries: retries.min(MAX_RETRIES),
            base,
            max_gap: base.saturating_mul(5),
            max_retry_after: Duration::from_secs(15 * 60),
        }
    }

    /// The policy a loop's `retries` and `retry_delay_ms` settings describe;
    /// unset values keep [`RetryPolicy::standard`].
    pub fn from_settings(retries: Option<u32>, delay_ms: Option<u64>) -> Result<Self, String> {
        let standard = Self::standard();
        if retries.is_some_and(|retries| retries > MAX_RETRIES) {
            return Err(format!("`retries` must be at most {MAX_RETRIES}"));
        }
        if delay_ms == Some(0) {
            return Err("`retry_delay_ms` must be at least 1".into());
        }
        Ok(Self::new(
            retries.unwrap_or(standard.retries),
            delay_ms.map_or(standard.base, Duration::from_millis),
        ))
    }

    /// The wait before retry number `attempt` (1 for the first), without
    /// jitter. The provider's `Retry-After` can only lengthen it.
    pub fn gap(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let doubling = 1_u32
            .checked_shl(attempt.saturating_sub(1))
            .unwrap_or(u32::MAX);
        let schedule = self.base.saturating_mul(doubling).min(self.max_gap);
        retry_after.map_or(schedule, |asked| {
            schedule.max(asked.min(self.max_retry_after))
        })
    }
}

/// What is about to happen: a retry is waiting.
#[derive(Clone, Copy, Debug)]
pub struct Retrying<'a> {
    /// 1 for the first retry.
    pub attempt: u32,
    pub retries: u32,
    pub delay: Duration,
    pub reason: &'a str,
    /// Whether the caller should discard the failed attempt's provisional output.
    pub discard_partial: bool,
}

fn retryable(error: &ModelError) -> Option<Option<Duration>> {
    match error {
        ModelError::Unavailable { retry_after, .. } => Some(*retry_after),
        ModelError::Transport(_) => Some(None),
        _ => None,
    }
}

/// Up to ±20% so that sessions that failed together do not return together.
/// The wait never gets shorter than the provider asked.
fn jittered(gap: Duration, floor: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let factor = 0.8 + f64::from(nanos % 1000) / 1000.0 * 0.4;
    gap.mul_f64(factor).max(floor)
}

/// Opens one streamed request, opening it again while the provider cannot
/// take it. `on_retry` is called before each wait. A cancelled `cancel` ends
/// the wait with [`ModelError::Cancelled`]. When the retries are used up, the
/// last error is returned.
///
/// On a context overflow or an oversized HTTP body with a `kernel` given,
/// the `model.overflow` hook may return a smaller request (ADR 0052). Up to three
/// smaller requests can be sent without delay or using the transient retry budget.
pub async fn stream(
    model: &dyn ModelProvider,
    kernel: Option<&KernelHandle>,
    request: ModelRequest,
    cancel: &CancellationToken,
    policy: &RetryPolicy,
    on_retry: impl FnMut(Retrying<'_>) + Send,
) -> Result<ModelStream, ModelError> {
    request_with_retry(
        model,
        kernel,
        request,
        cancel,
        policy,
        on_retry,
        |stream, _| async move { Ok(stream) },
    )
    .await
}

/// Tool calls become eligible for execution once the model stream completes.
pub type ModelCalls = Vec<(String, ToolName, serde_json::Value)>;

/// Completes one logical model request, emitting provisional text as it arrives.
/// Interrupted attempts discard their text and tool calls before retrying.
pub async fn complete(
    model: &dyn ModelProvider,
    kernel: &KernelHandle,
    request: ModelRequest,
    cancel: &CancellationToken,
    policy: &RetryPolicy,
    (session_id, model_request_id): (&SessionId, &ModelRequestId),
    emit: impl Fn(AgentEvent) + Send + Sync,
) -> Result<(String, ModelCalls), ModelError> {
    request_with_retry(
        model,
        Some(kernel),
        request,
        cancel,
        policy,
        |notice| {
            emit(AgentEvent::ModelRetrying {
                session_id: session_id.clone(),
                model_request_id: model_request_id.clone(),
                attempt: notice.attempt,
                retries: notice.retries,
                delay_ms: u64::try_from(notice.delay.as_millis()).unwrap_or(u64::MAX),
                reason: notice.reason.to_owned(),
                discard_partial: notice.discard_partial,
            });
        },
        |stream, tools_offered| {
            collect_attempt(
                stream,
                tools_offered,
                cancel,
                session_id,
                model_request_id,
                &emit,
            )
        },
    )
    .await
}

async fn collect_attempt(
    mut stream: ModelStream,
    tools_offered: bool,
    cancel: &CancellationToken,
    session_id: &SessionId,
    model_request_id: &ModelRequestId,
    emit: &(impl Fn(AgentEvent) + Sync),
) -> Result<(String, ModelCalls), ModelError> {
    let (mut text, mut calls, mut reasoning) = (String::new(), Vec::new(), false);
    loop {
        let event = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ModelError::Cancelled),
            event = stream.next() => event,
        };
        let event = event.ok_or_else(|| {
            ModelError::Protocol("the model stream ended without completing".into())
        })??;
        match event {
            ModelEvent::TextDelta { text: delta } => {
                text.push_str(&delta);
                emit(AgentEvent::ModelDelta {
                    session_id: session_id.clone(),
                    model_request_id: model_request_id.clone(),
                    delta,
                });
            }
            ModelEvent::ReasoningStarted if !reasoning => {
                reasoning = true;
                emit(AgentEvent::ModelReasoningStarted {
                    session_id: session_id.clone(),
                    model_request_id: model_request_id.clone(),
                });
            }
            ModelEvent::ReasoningStarted => {}
            ModelEvent::Usage { usage } => emit(AgentEvent::ModelUsage {
                session_id: session_id.clone(),
                model_request_id: model_request_id.clone(),
                usage,
            }),
            // An adapter may emit calls even for an answer-only request.
            // Reject them before either loop can prepare an invocation.
            ModelEvent::ToolCall { .. } if !tools_offered => {
                return Err(ModelError::ToolCallRejected);
            }
            ModelEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => calls.push((call_id, name, arguments)),
            ModelEvent::Completed => return Ok((text, calls)),
        }
    }
}

async fn request_with_retry<T, F>(
    model: &dyn ModelProvider,
    kernel: Option<&KernelHandle>,
    mut request: ModelRequest,
    cancel: &CancellationToken,
    policy: &RetryPolicy,
    mut on_retry: impl FnMut(Retrying<'_>) + Send,
    mut consume: impl FnMut(ModelStream, bool) -> F + Send,
) -> Result<T, ModelError>
where
    F: Future<Output = Result<T, ModelError>> + Send,
{
    let mut attempt = 0;
    let mut overflow_resends = 0;
    let mut corrected_tool_call = false;
    loop {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        let (error, opened) = match model.stream_ref(&request, cancel.clone()).await {
            Ok(stream) => match consume(stream, !request.tools.is_empty()).await {
                Ok(result) => return Ok(result),
                Err(error) => (error, true),
            },
            Err(error) => (error, false),
        };
        if opened
            && matches!(
                error,
                ModelError::ToolCallRejected | ModelError::ToolSelectionRequired { .. }
            )
        {
            let answer_only = request.tools.is_empty();
            if corrected_tool_call || attempt >= policy.retries {
                return Err(if answer_only {
                    ModelError::Protocol(
                        "the model requested a tool when only a text response was allowed. \
                         No tool from that response ran."
                            .into(),
                    )
                } else {
                    error
                });
            }
            corrected_tool_call = true;
            attempt += 1;
            // Leave the original prompt prefix intact and put the correction
            // next to the failed generation. It never enters the session log.
            let (text, reason) = match error {
                _ if answer_only => (
                    "Tools are disabled for this response. Reply in plain text using only the \
                     information already available. Do not include tool calls or tool markup. \
                     Report any unfinished work honestly.".into(),
                    "tools are disabled. Retrying for a text response",
                ),
                ModelError::ToolSelectionRequired { guidance } => (guidance,
                    "a catalog tool was not selected; retrying with the selection instructions"),
                _ => ("The last tool call was rejected. Use a structured tool call with the exact function name from the current definitions. Select catalog tools again before calling them. Use plain text for a final answer.".into(),
                    "the provider rejected a tool call; retrying with the declared function names"),
            };
            request
                .items
                .push(rah_protocol::ContextItem::System { text });
            on_retry(Retrying {
                attempt,
                retries: policy.retries,
                delay: Duration::ZERO,
                reason,
                discard_partial: true,
            });
            continue;
        }
        if let (
            ModelError::ContextOverflow(_) | ModelError::RequestBodyTooLarge { .. },
            Some(kernel),
        ) = (&error, kernel)
        {
            if overflow_resends == MAX_OVERFLOW_RESENDS {
                return Err(error);
            }
            let smaller = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ModelError::Cancelled),
                smaller = kernel.waterfall::<ModelOverflow>(request.clone()) => smaller,
            };
            let Ok(mut smaller) = smaller else {
                return Err(error);
            };
            if request.tools.is_empty() {
                smaller.tools.clear();
            }
            if smaller == request {
                return Err(error);
            }
            let shrank = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ModelError::Cancelled),
                shrank = request_shrank(model, &request, &smaller) => shrank,
            };
            if !shrank {
                return Err(error);
            }
            request = smaller;
            overflow_resends += 1;
            on_retry(Retrying {
                attempt: overflow_resends,
                retries: MAX_OVERFLOW_RESENDS,
                delay: Duration::ZERO,
                reason: match (&error, opened) {
                    (ModelError::RequestBodyTooLarge { .. }, _) => {
                        "the JSON request body exceeds the HTTP size limit; continuing with less context"
                    }
                    (_, true) => {
                        "generation ran short of space in the model's context window; \
                                  continuing with less context"
                    }
                    (_, false) => {
                        "the request is larger than the model's context window; \
                                   continuing with less context"
                    }
                },
                discard_partial: opened,
            });
            continue;
        }
        let retry_after = if opened {
            matches!(error, ModelError::StreamInterrupted(_)).then_some(None)
        } else {
            retryable(&error)
        };
        let Some(retry_after) = retry_after else {
            return Err(error);
        };
        if attempt >= policy.retries {
            return Err(error);
        }
        attempt += 1;
        let gap = policy.gap(attempt, retry_after);
        let floor = retry_after.map_or(Duration::ZERO, |asked| asked.min(policy.max_retry_after));
        let delay = jittered(gap, floor);
        on_retry(Retrying {
            attempt,
            retries: policy.retries,
            delay,
            reason: &error.to_string(),
            discard_partial: opened,
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ModelError::Cancelled),
            () = tokio::time::sleep(delay) => {}
        }
    }
}

async fn request_shrank(
    model: &dyn ModelProvider,
    before: &ModelRequest,
    after: &ModelRequest,
) -> bool {
    if let Some(before_bytes) = model.request_body_bytes(before).await
        && let Some(after_bytes) = model.request_body_bytes(after).await
    {
        return after_bytes < before_bytes;
    }
    // Plugins with no HTTP size use the same neutral encoding for both requests.
    let bytes = |request: &ModelRequest| crate::model::json_bytes(request).unwrap_or(usize::MAX);
    bytes(after) < bytes(before)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_standard_schedule_doubles_to_ten_seconds() {
        let policy = RetryPolicy::standard();
        let gaps: Vec<u64> = (1..=10).map(|n| policy.gap(n, None).as_secs()).collect();
        assert_eq!(gaps, [2, 4, 8, 10, 10, 10, 10, 10, 10, 10]);
        assert_eq!(gaps.iter().sum::<u64>(), 84);
        assert_eq!(policy.gap(400, None), Duration::from_secs(10));
    }

    #[test]
    fn retry_after_only_lengthens_and_is_bounded() {
        let policy = RetryPolicy::standard();
        let second = Some(Duration::from_secs(1));
        assert_eq!(policy.gap(1, second), Duration::from_secs(2));
        assert_eq!(
            policy.gap(1, Some(Duration::from_secs(30))),
            Duration::from_secs(30)
        );
        assert_eq!(
            policy.gap(1, Some(Duration::from_secs(86_400))),
            Duration::from_secs(900)
        );
    }

    #[test]
    fn the_retry_count_is_bounded() {
        assert_eq!(
            RetryPolicy::new(u32::MAX, Duration::from_millis(1)).retries,
            MAX_RETRIES
        );
    }

    #[test]
    fn jitter_stays_within_a_fifth_and_above_the_floor() {
        for _ in 0..50 {
            let delay = jittered(Duration::from_secs(10), Duration::ZERO);
            assert!(delay >= Duration::from_secs(8) && delay <= Duration::from_secs(12));
        }
        let floor = Duration::from_secs(30);
        assert!(jittered(Duration::from_secs(30), floor) >= floor);
    }

    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    };

    use async_trait::async_trait;
    use rah_protocol::{ModelEvent, ModelRequest};

    #[tokio::test]
    async fn answer_only_attempt_rejects_unsolicited_calls() {
        let stream = || {
            Box::pin(futures::stream::iter([
                Ok(ModelEvent::ToolCall {
                    call_id: "a".into(),
                    name: ToolName::new("echo"),
                    arguments: serde_json::json!({}),
                }),
                Ok(ModelEvent::Completed),
            ]))
        };
        for offered in [false, true] {
            let result = collect_attempt(
                stream(),
                offered,
                &CancellationToken::new(),
                &SessionId::new(),
                &ModelRequestId::new(),
                &|_| {},
            )
            .await;
            if offered {
                assert_eq!(result.unwrap().1.len(), 1);
            } else {
                assert!(matches!(result, Err(ModelError::ToolCallRejected)));
            }
        }
    }

    /// Fails with the scripted errors in order, then opens an empty stream.
    struct Scripted {
        errors: Mutex<Vec<ModelError>>,
        opened: AtomicU32,
        body_bytes: Option<usize>,
    }

    impl Scripted {
        fn new(mut errors: Vec<ModelError>) -> Arc<Self> {
            errors.reverse();
            Arc::new(Self {
                errors: Mutex::new(errors),
                opened: AtomicU32::new(0),
                body_bytes: None,
            })
        }
    }

    #[async_trait]
    impl ModelProvider for Scripted {
        async fn request_body_bytes(&self, _request: &ModelRequest) -> Option<usize> {
            self.body_bytes
        }

        async fn stream(
            &self,
            _request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelStream, ModelError> {
            self.opened.fetch_add(1, Ordering::SeqCst);
            match self.errors.lock().unwrap().pop() {
                Some(error) => Err(error),
                None => Ok(Box::pin(futures::stream::iter(vec![Ok(
                    ModelEvent::Completed,
                )]))),
            }
        }
    }

    fn request() -> ModelRequest {
        ModelRequest {
            model: None,
            items: Vec::new(),
            tools: Vec::new(),
        }
    }

    fn unavailable(retry_after: Option<Duration>) -> ModelError {
        ModelError::Unavailable {
            message: "HTTP 503".into(),
            retry_after,
        }
    }

    fn fast(retries: u32) -> RetryPolicy {
        RetryPolicy::new(retries, Duration::from_millis(1))
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_and_transport_failures_are_opened_again() {
        let model = Scripted::new(vec![
            unavailable(None),
            ModelError::Transport("reset".into()),
            unavailable(Some(Duration::from_secs(30))),
        ]);
        let mut notices = Vec::new();
        let started = tokio::time::Instant::now();
        let opened = stream(
            model.as_ref(),
            None,
            request(),
            &CancellationToken::new(),
            &RetryPolicy::standard(),
            |notice| {
                notices.push((
                    notice.attempt,
                    notice.retries,
                    notice.delay,
                    notice.reason.to_owned(),
                ))
            },
        )
        .await;
        assert!(opened.is_ok());
        assert_eq!(model.opened.load(Ordering::SeqCst), 4);
        assert_eq!(notices.len(), 3);
        assert_eq!(notices[0].0, 1);
        assert_eq!(notices[0].1, 10);
        assert!(notices[0].3.contains("503"), "{}", notices[0].3);
        // The third wait honored the 30 seconds the provider asked for.
        assert!(
            notices[2].2 >= Duration::from_secs(30),
            "{:?}",
            notices[2].2
        );
        assert!(started.elapsed() >= Duration::from_secs(30 + 2));
    }

    #[tokio::test(start_paused = true)]
    async fn rejections_protocol_errors_and_cancellation_are_not_retried() {
        for error in [
            ModelError::Rejected("HTTP 400".into()),
            ModelError::Protocol("bad".into()),
            ModelError::Cancelled,
        ] {
            let model = Scripted::new(vec![error.clone()]);
            let opened = stream(
                model.as_ref(),
                None,
                request(),
                &CancellationToken::new(),
                &fast(5),
                |_| panic!("retried {error:?}"),
            )
            .await;
            assert_eq!(opened.err(), Some(error));
            assert_eq!(model.opened.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_error_is_returned_when_the_retries_are_used_up() {
        let model = Scripted::new(vec![unavailable(None); 10]);
        let mut count = 0;
        let opened = stream(
            model.as_ref(),
            None,
            request(),
            &CancellationToken::new(),
            &fast(3),
            |_| count += 1,
        )
        .await;
        assert!(matches!(opened.err(), Some(ModelError::Unavailable { .. })));
        assert_eq!((count, model.opened.load(Ordering::SeqCst)), (3, 4));

        let none = Scripted::new(vec![unavailable(None)]);
        let opened = stream(
            none.as_ref(),
            None,
            request(),
            &CancellationToken::new(),
            &fast(0),
            |_| panic!("retries are off"),
        )
        .await;
        assert!(opened.is_err());
        assert_eq!(none.opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_ends_the_wait() {
        let model = Scripted::new(vec![unavailable(Some(Duration::from_secs(600)))]);
        let cancel = CancellationToken::new();
        let waiter = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                stream(
                    model.as_ref(),
                    None,
                    request(),
                    &cancel,
                    &RetryPolicy::standard(),
                    |_| {},
                )
                .await
                .err()
            })
        };
        tokio::time::sleep(Duration::from_secs(5)).await;
        cancel.cancel();
        assert_eq!(waiter.await.unwrap(), Some(ModelError::Cancelled));
    }

    use crate::hooks::ModelOverflow;
    use rah_kernel::{Kernel, MountOptions, Plugin, PluginError, PluginManifest, Scope};

    struct Shrinker(PluginManifest, bool);

    #[async_trait]
    impl Plugin for Shrinker {
        fn manifest(&self) -> &PluginManifest {
            &self.0
        }

        async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
            let shrink = self.1;
            scope.hook_waterfall::<ModelOverflow, _, _>(0, move |mut request| async move {
                if shrink
                    && let Some(rah_protocol::ContextItem::User { text }) =
                        request.items.first_mut()
                {
                    text.pop();
                }
                request
            });
            Ok(())
        }
    }

    async fn kernel_with(shrink: bool) -> Kernel {
        let kernel = Kernel::new();
        kernel
            .mount(
                Arc::new(Shrinker(PluginManifest::new("shrinker", "1"), shrink)),
                MountOptions::default(),
            )
            .await
            .unwrap();
        kernel
    }

    fn big_request() -> ModelRequest {
        ModelRequest {
            model: None,
            items: vec![rah_protocol::ContextItem::User {
                text: "long".into(),
            }],
            tools: Vec::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_overflow_is_sent_once_more_with_what_the_hook_returns() {
        let kernel = kernel_with(true).await;
        let handle = kernel.handle();
        let model = Scripted::new(vec![ModelError::ContextOverflow("too long".into())]);
        let mut notices = Vec::new();
        let opened = stream(
            model.as_ref(),
            Some(&handle),
            big_request(),
            &CancellationToken::new(),
            &fast(0),
            |notice| notices.push((notice.attempt, notice.delay, notice.reason.to_owned())),
        )
        .await;
        assert!(opened.is_ok());
        assert_eq!(model.opened.load(Ordering::SeqCst), 2);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].1, Duration::ZERO);
        assert!(notices[0].2.contains("context window"), "{}", notices[0].2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_overflow_the_hook_cannot_shrink_ends_the_request() {
        let kernel = kernel_with(false).await;
        let handle = kernel.handle();
        for kernel in [Some(&handle), None] {
            let model = Scripted::new(vec![ModelError::ContextOverflow("too long".into())]);
            let opened = stream(
                model.as_ref(),
                kernel,
                big_request(),
                &CancellationToken::new(),
                &fast(5),
                |_| panic!("nothing to send again"),
            )
            .await;
            assert!(matches!(opened.err(), Some(ModelError::ContextOverflow(_))));
            assert_eq!(model.opened.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn unchanged_http_body_size_prevents_a_resend_even_when_neutral_context_shrinks() {
        let kernel = kernel_with(true).await;
        let model = Scripted {
            errors: Mutex::new(vec![ModelError::ContextOverflow("too long".into())]),
            opened: AtomicU32::new(0),
            body_bytes: Some(128),
        };
        let result = stream(
            &model,
            Some(&kernel.handle()),
            big_request(),
            &CancellationToken::new(),
            &fast(0),
            |_| panic!("the HTTP body did not shrink"),
        )
        .await;
        assert!(matches!(result.err(), Some(ModelError::ContextOverflow(_))));
        assert_eq!(model.opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_oversized_json_body_uses_the_overflow_hook() {
        let body = serde_json::json!({"input": "繁體\n\"路徑\""});
        let bytes = crate::model::json_bytes(&body).unwrap();
        assert!(crate::model::check_request_body_size(bytes, bytes).is_ok());
        let oversized = crate::model::check_request_body_size(bytes, bytes - 1).unwrap_err();
        assert_eq!(
            oversized,
            ModelError::RequestBodyTooLarge {
                bytes,
                limit: bytes - 1
            }
        );
        let kernel = kernel_with(true).await;
        let model = Scripted::new(vec![oversized]);
        let result = stream(
            model.as_ref(),
            Some(&kernel.handle()),
            big_request(),
            &CancellationToken::new(),
            &fast(0),
            |notice| assert!(notice.reason.contains("HTTP size limit")),
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(model.opened.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_overflow_is_bounded_even_when_the_hook_can_keep_shrinking() {
        let kernel = kernel_with(true).await;
        let handle = kernel.handle();
        let model = Scripted::new(vec![
            ModelError::ContextOverflow("one".into()),
            ModelError::ContextOverflow("two".into()),
            ModelError::ContextOverflow("three".into()),
            ModelError::ContextOverflow("four".into()),
        ]);
        let mut attempts = Vec::new();
        let opened = stream(
            model.as_ref(),
            Some(&handle),
            big_request(),
            &CancellationToken::new(),
            &fast(5),
            |notice| attempts.push(notice.attempt),
        )
        .await;
        assert!(matches!(opened.err(), Some(ModelError::ContextOverflow(m)) if m == "four"));
        assert_eq!(attempts, [1, 2, 3]);
        assert_eq!(model.opened.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn provider_overflow_messages_are_recognized() {
        use crate::model::is_context_overflow;
        for body in [
            r#"{"error":{"code":"context_length_exceeded","message":"x"}}"#,
            "This model's Maximum Context Length is 8192 tokens",
            r#"{"error":{"type":"exceed_context_size_error"}}"#,
            "the request exceeds the available context size (4096)",
            r#"{"type":"error","error":{"message":"prompt is too long: 250000 tokens > 200000"}}"#,
        ] {
            assert!(is_context_overflow(body), "{body}");
        }
        for body in ["", "rate limit reached", r#"{"error":"invalid api key"}"#] {
            assert!(!is_context_overflow(body), "{body}");
        }
    }
}
