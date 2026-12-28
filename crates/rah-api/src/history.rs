//! Shared context capacity and the active history window for request hooks.

use std::{
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use rah_kernel::{KernelHandle, ServiceKey};
use rah_protocol::{ContextItem, ModelRequest, ToolContent};
use tokio_util::sync::CancellationToken;

use crate::model::{MODEL, ModelProvider, json_bytes};

pub const HISTORY_WINDOW_SERVICE: &str = "history-window";
pub const HISTORY_WINDOW: ServiceKey<dyn HistoryWindow> = ServiceKey::new(HISTORY_WINDOW_SERVICE);

/// Limits on non-system history before grouping omissions. A summary is a
/// leading system item. The current turn always survives a window cut.
#[derive(Clone, Copy, Debug)]
pub struct HistoryLimits {
    pub max_items: usize,
    pub budget: HistoryBudget,
    pub capacity_tokens: Option<u64>,
}

#[async_trait::async_trait]
pub trait HistoryWindow: Send + Sync {
    async fn limits(&self, request: &ModelRequest) -> HistoryLimits;
}

/// Explicit byte settings and automatic token limits have different units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryBudget {
    Bytes(usize),
    Tokens(usize),
}

impl HistoryBudget {
    pub fn limit(self) -> usize {
        match self {
            Self::Bytes(n) | Self::Tokens(n) => n,
        }
    }

    pub fn cost(self, item: &ContextItem) -> usize {
        match self {
            Self::Bytes(_) => item_bytes(item),
            Self::Tokens(_) => estimated_tokens(item),
        }
    }
}

impl HistoryLimits {
    /// Check the proposed token cut against the provider. A full prompt
    /// that fits the history allowance has room for all of its history.
    pub async fn checked_start(
        self,
        kernel: &KernelHandle,
        request: &ModelRequest,
        history: &[ContextItem],
        stop: &CancellationToken,
    ) -> usize {
        let start = self.first_retained(history);
        if start > 0
            && history.len() <= self.max_items
            // A count must not restore a partial turn at the start of a log.
            && matches!(history.first(), Some(ContextItem::User { .. }))
            && let HistoryBudget::Tokens(tokens) = self.budget
            && provider_confirms_fit(kernel, request, tokens, stop).await
        {
            return 0;
        }
        start
    }

    /// Exact start before grouping omissions. Both hooks must agree on the
    /// user boundary, including when the current turn alone exceeds a limit.
    pub fn first_retained(self, history: &[ContextItem]) -> usize {
        let mut remaining = self.budget.limit();
        let mut start = history.len();
        for (index, item) in history.iter().enumerate().rev().take(self.max_items) {
            let Some(rest) = remaining.checked_sub(self.budget.cost(item)) else {
                break;
            };
            remaining = rest;
            start = index;
        }
        let user = |item: &ContextItem| matches!(item, ContextItem::User { .. });
        history[start..]
            .iter()
            .position(user)
            .map(|i| i + start)
            .or_else(|| history.iter().rposition(user))
            .unwrap_or(start)
    }
}

pub const IMAGE_BYTES: usize = 4_000;
pub const ITEM_FRAMING_TOKENS: usize = 12;

/// Confirm that a conservative estimate would cause an unnecessary cut.
/// Only token-based limits use this check. Never relax the item or byte caps.
pub async fn provider_confirms_fit(
    kernel: &KernelHandle,
    request: &ModelRequest,
    budget: usize,
    stop: &CancellationToken,
) -> bool {
    let Some(model) = kernel.get(MODEL) else {
        return false;
    };
    let cancel = stop.child_token();
    let _guard = cancel.clone().drop_guard();
    tokio::select! {
        biased;
        () = stop.cancelled() => false,
        result = tokio::time::timeout(Duration::from_secs(2), model.count_input_tokens(request, cancel)) =>
            matches!(result, Ok(Some(tokens)) if tokens > 0 && tokens <= budget),
    }
}

pub fn item_bytes(item: &ContextItem) -> usize {
    match item {
        ContextItem::System { text }
        | ContextItem::User { text }
        | ContextItem::UserGuidance { text }
        | ContextItem::Assistant { text } => text.len(),
        ContextItem::ToolCall { arguments, .. } => json_bytes(arguments).unwrap_or_default(),
        ContextItem::ToolResult { output, .. } => output
            .content
            .iter()
            .map(|content| match content {
                ToolContent::Text(text) => text.len(),
                ToolContent::Json(value) => json_bytes(value).unwrap_or_default(),
                ToolContent::Image(_) => IMAGE_BYTES,
            })
            .sum(),
    }
}

/// Provider-neutral estimate, including message framing and tool metadata.
/// Tool output can contain token-dense source, logs or structured data.
pub fn estimated_tokens(item: &ContextItem) -> usize {
    let bytes = item_bytes(item);
    let content = match item {
        ContextItem::ToolCall { call_id, name, .. } => bytes
            .saturating_add(call_id.len())
            .saturating_add(name.as_str().len())
            .div_ceil(2),
        ContextItem::ToolResult { call_id, .. } => bytes.saturating_add(call_id.len().div_ceil(2)),
        _ => bytes.div_ceil(2),
    };
    content.saturating_add(ITEM_FRAMING_TOKENS)
}

/// Scope-owned cache. Replacing the default provider invalidates both
/// successful and unsuccessful probes without keeping the old provider alive.
#[derive(Default)]
pub struct ContextCapacity(tokio::sync::Mutex<Option<Detection>>);

struct Detection {
    provider: Weak<dyn ModelProvider>,
    tokens: Option<u64>,
    checked: Instant,
}

impl ContextCapacity {
    pub async fn tokens(
        &self,
        kernel: &KernelHandle,
        request: &ModelRequest,
        stop: &CancellationToken,
    ) -> Option<u64> {
        // Provider metadata describes the default model only.
        if request.model.is_some() {
            return None;
        }
        let provider = kernel.get(MODEL)?;
        if let Some(tokens) = provider.configured_context_window_tokens() {
            return Some(u64::from(tokens.get()));
        }
        // Coalesce concurrent status requests for the same provider.
        let mut cached = self.0.lock().await;
        let provider_ref = Arc::downgrade(&provider);
        if let Some(entry) = cached.as_ref()
            && entry.provider.ptr_eq(&provider_ref)
            && entry.checked.elapsed() < Duration::from_secs(60)
        {
            return entry.tokens;
        }
        let tokens = provider
            .status(stop.child_token())
            .await
            .detected_context_window_tokens
            .filter(|tokens| *tokens > 0);
        *cached = Some(Detection {
            provider: provider_ref,
            tokens,
            checked: Instant::now(),
        });
        tokens
    }
}
