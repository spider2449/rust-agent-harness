use std::time::Duration;

use futures::{Stream, StreamExt};
use rah_api::{
    CancellationToken, async_trait,
    model::{ModelError, ModelHealth, ModelProvider, ModelStatus, ModelStream},
};
use rah_protocol::{ModelEvent, ModelRequest, ToolName};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::{
    error::E,
    sse::{Frame, Sse},
    wire::{self, MAX_BYTES, Response, ToolNames, Update},
};

mod strata;

const MAX_CHUNKS: usize = 65_536;
const DISCOVERY_LIMIT: usize = 256 * 1024;
// The props response can include the entire chat template.
const PROPS_LIMIT: usize = 1024 * 1024;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);

/// Request settings that do not depend on the conversation.
pub(crate) struct Settings {
    pub context_window_tokens: Option<std::num::NonZeroU32>,
    pub strata_count_tokens: bool,
    /// `<base_url>`, without a trailing slash.
    pub base_url: String,
    /// The model to ask; `None` uses the one model the server serves.
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    /// A per-request template setting for servers such as llama.cpp.
    pub enable_thinking: Option<bool>,
    pub effort: Option<String>,
    /// Whether the server is on this machine: no proxy is used.
    pub loopback: bool,
    pub llamacpp: bool,
    /// Custom OpenAI-compatible endpoint, which may front a llama.cpp server.
    pub compatible_props: bool,
}

/// An OpenAI-compatible Chat Completions model. Credentials are never exposed
/// through Debug, Display or errors.
pub struct ChatCompletionsModel {
    client: reqwest::Client,
    key: String,
    settings: Settings,
    /// The served model, discovered lazily when none is configured and
    /// dropped on transport errors.
    discovered: Mutex<Option<String>>,
    /// Last model with a reported capacity or a completed /props lookup.
    capacity: Mutex<Option<(String, Option<u64>)>>,
    counter: strata::Counter,
}

impl ChatCompletionsModel {
    pub(crate) fn new(key: String, settings: Settings) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            .https_only(settings.base_url.starts_with("https://"))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(30))
            // A local server may take minutes to read a long prompt before it
            // sends the first byte.
            .read_timeout(Duration::from_secs(600))
            .timeout(Duration::from_secs(1800));
        if settings.loopback {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|_| "cannot build the HTTP client".to_owned())?;
        Ok(Self {
            client,
            key,
            settings,
            discovered: Mutex::new(None),
            capacity: Mutex::new(None),
            counter: strata::Counter::default(),
        })
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.key.is_empty() {
            request
        } else {
            request.bearer_auth(&self.key)
        }
    }

    /// The model to ask: the request's, the configured one, or the one the
    /// server serves.
    async fn model(&self, requested: Option<String>) -> Result<String, E> {
        if let Some(model) = requested.or_else(|| self.settings.model.clone()) {
            return Ok(model);
        }
        let mut discovered = self.discovered.lock().await;
        if let Some(model) = discovered.as_ref() {
            return Ok(model.clone());
        }
        let model = tokio::time::timeout(Duration::from_secs(10), self.discover())
            .await
            .map_err(|_| E::Unreachable)??;
        *discovered = Some(model.clone());
        Ok(model)
    }

    /// `GET <base_url>/models`: the sole served or uniquely loaded model.
    async fn discover(&self) -> Result<String, E> {
        let url = format!("{}/models", self.settings.base_url);
        let catalog = self.get_json(&url, DISCOVERY_LIMIT).await?;
        let models = catalog["data"].as_array().ok_or(E::Protocol)?;
        if models.iter().any(|item| model_id(item).is_none()) {
            return Err(E::Protocol);
        }
        let selected = default_model(models, self.settings.llamacpp).ok_or(E::NoModel)?;
        let model = model_id(selected).ok_or(E::NoModel)?;
        if let Some(capacity) = catalog_capacity(selected) {
            self.remember_capacity(model, Some(capacity));
        }
        Ok(model.to_owned())
    }

    async fn get_json(&self, url: &str, limit: usize) -> Result<Value, E> {
        let response = self
            .authorized(self.client.get(url))
            .send()
            .await
            .map_err(|_| E::Unreachable)?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err(E::Authentication),
            status => return Err(E::HttpStatus(status)),
        }
        Self::read_json(response, limit).await
    }

    async fn read_json(response: reqwest::Response, limit: usize) -> Result<Value, E> {
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| E::Unreachable)?;
            if bytes.len() + chunk.len() > limit {
                return Err(E::Protocol);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| E::ChunkJson)
    }

    fn remember_capacity(&self, model: &str, capacity: Option<u64>) {
        if let Ok(mut cache) = self.capacity.try_lock() {
            *cache = capacity.map(|tokens| (model.to_owned(), Some(tokens)));
        }
    }

    async fn context_capacity(&self, model: &str) -> Option<u64> {
        if let Some(capacity) = self.configured_context_window_tokens() {
            return Some(u64::from(capacity.get()));
        }
        let mut cache = self.capacity.lock().await;
        if let Some((id, capacity)) = cache.as_ref()
            && id == model
        {
            return *capacity;
        }
        if !self.settings.llamacpp {
            return None;
        }
        let capacity = self.props_capacity(model, false).await;
        *cache = Some((model.to_owned(), capacity));
        capacity
    }

    async fn props_capacity(&self, model: &str, status_only: bool) -> Option<u64> {
        let base = self
            .settings
            .base_url
            .strip_suffix("/v1")
            .unwrap_or(&self.settings.base_url);
        let mut url =
            reqwest::Url::parse_with_params(&format!("{base}/props"), &[("model", model)]).ok()?;
        if status_only {
            url.query_pairs_mut().append_pair("autoload", "false");
        }
        let props = tokio::time::timeout(
            Duration::from_secs(2),
            self.get_json(url.as_str(), PROPS_LIMIT),
        )
        .await;
        props
            .ok()
            .and_then(Result::ok)
            .and_then(|props| props["default_generation_settings"]["n_ctx"].as_u64())
            .filter(|n| *n > 0)
    }

    async fn status_capacity(&self, response: reqwest::Response) -> Option<u64> {
        let catalog = if response.status().is_success() {
            Self::read_json(response, DISCOVERY_LIMIT).await.ok()
        } else {
            None
        };
        let models = catalog
            .as_ref()
            .and_then(|catalog| catalog["data"].as_array());
        // A Basalt model swap leaves the old id in the catalog. Re-evaluate
        // automatic selection instead of treating that id as configured.
        let discovered = self.discovered.try_lock().ok().and_then(|mut cached| {
            if self.settings.model.is_none()
                && let Some(rows) = models
                && !rows.is_empty()
                && rows
                    .iter()
                    .all(|row| row["owned_by"] == "basalt" && model_id(row).is_some())
            {
                *cached = default_model(rows, self.settings.llamacpp)
                    .and_then(model_id)
                    .map(str::to_owned);
            }
            cached.clone()
        });
        let target = self.settings.model.as_deref().or(discovered.as_deref());
        let selected = models.and_then(|models| match target {
            Some(model) => models.iter().find(|item| item["id"] == model).or_else(|| {
                models.iter().find(|item| {
                    item["aliases"]
                        .as_array()
                        .is_some_and(|aliases| aliases.iter().any(|alias| alias == model))
                })
            }),
            None => default_model(models, self.settings.llamacpp),
        });
        let model = target.or_else(|| selected.and_then(model_id))?;
        self.counter.observe(model, selected).await;
        let reported = selected.and_then(catalog_capacity);
        let capacity = if reported.is_none()
            && (self.settings.llamacpp
                || selected.is_some_and(|item| {
                    self.settings.compatible_props
                        || matches!(item["owned_by"].as_str(), Some("llamacpp" | "basalt"))
                })) {
            self.props_capacity(model, true).await
        } else {
            reported
        };
        // Every status refresh reads the server. A successful probe can also
        // satisfy the next request without another /props lookup.
        self.remember_capacity(model, capacity);
        capacity
    }

    /// Any answer from /models means the server is up, except a refused key.
    async fn probe_status(&self, cancel: CancellationToken, detect_capacity: bool) -> ModelStatus {
        let url = format!("{}/models", self.settings.base_url);
        let send = self.authorized(self.client.get(url)).send();
        let response = tokio::select! {
            biased;
            () = cancel.cancelled() => Err("check cancelled".into()),
            response = tokio::time::timeout(HEALTH_TIMEOUT, send) => match response {
                Ok(Ok(response)) if matches!(response.status().as_u16(), 401 | 403) => {
                    Err(E::Authentication.to_string())
                }
                Ok(Ok(response)) => Ok(response),
                Ok(Err(_)) | Err(_) => Err(E::Unreachable.to_string()),
            },
        };
        let response = match response {
            Ok(response) => response,
            Err(reason) => {
                return ModelStatus {
                    health: ModelHealth::Unavailable(reason),
                    detected_context_window_tokens: None,
                };
            }
        };
        let detected_context_window_tokens = if detect_capacity
            && self.settings.context_window_tokens.is_none()
        {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                capacity = tokio::time::timeout(HEALTH_TIMEOUT, self.status_capacity(response)) => {
                    capacity.ok().flatten()
                }
            }
        } else {
            None
        };
        ModelStatus {
            health: ModelHealth::Reachable,
            detected_context_window_tokens,
        }
    }

    async fn forget_discovery(&self) {
        *self.discovered.lock().await = None;
        *self.capacity.lock().await = None;
        self.counter.clear().await;
    }

    fn body(&self, model: String, request: &ModelRequest, names: &ToolNames) -> Result<Value, E> {
        let mut body = Map::new();
        body.insert("model".into(), model.into());
        body.insert(
            "messages".into(),
            wire::messages(&request.items, names).into(),
        );
        let tools = wire::tools(&request.tools, names)?;
        // Some servers reject an empty list.
        if !tools.is_empty() {
            body.insert("tools".into(), tools.into());
        }
        body.insert("stream".into(), true.into());
        body.insert("stream_options".into(), json!({"include_usage": true}));
        if let Some(max_tokens) = self.settings.max_tokens {
            body.insert("max_tokens".into(), max_tokens.into());
        }
        if let Some(temperature) = self.settings.temperature {
            body.insert("temperature".into(), temperature.into());
        }
        if let Some(effort) = &self.settings.effort {
            body.insert("reasoning_effort".into(), json!(effort));
        } else if let Some(enable_thinking) = self.settings.enable_thinking {
            body.insert(
                "chat_template_kwargs".into(),
                json!({"enable_thinking": enable_thinking}),
            );
        }
        Ok(body.into())
    }
}

fn valid_model_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}

fn model_id(item: &Value) -> Option<&str> {
    item["id"].as_str().filter(|id| valid_model_id(id))
}

fn catalog_capacity(item: &Value) -> Option<u64> {
    // Basalt also publishes the same limit in its model menu. Other
    // servers may use context_length for a training limit instead.
    let runtime = item["meta"]["n_ctx"].as_u64().filter(|n| *n > 0);
    if runtime.is_none() && item["owned_by"] == "basalt" {
        return item["context_length"].as_u64().filter(|n| *n > 0);
    }
    runtime
}

fn default_model(models: &[Value], llamacpp: bool) -> Option<&Value> {
    let first = models.first()?;
    let id = model_id(first)?;
    if models.iter().all(|item| model_id(item) == Some(id)) {
        return Some(first);
    }
    // Routers also list models that have no running instance. Basalt's
    // parked models remain in RAM but are not active chat targets.
    let mut ready = models.iter().filter(|item| {
        if item["owned_by"] == "basalt" {
            return item["status"]["value"] == "loaded" && item["parked_mib"].is_null();
        }
        (llamacpp || item["owned_by"] == "llamacpp")
            && matches!(
                item["status"]["value"].as_str(),
                Some("loaded" | "sleeping")
            )
    });
    let model = ready.next()?;
    let id = model_id(model)?;
    ready
        .all(|item| model_id(item) == Some(id))
        .then_some(model)
}

#[async_trait]
impl ModelProvider for ChatCompletionsModel {
    async fn count_input_tokens(
        &self,
        request: &ModelRequest,
        cancel: CancellationToken,
    ) -> Option<usize> {
        self.counter.count(self, request, cancel).await
    }

    fn reasoning_effort(&self) -> Option<&str> {
        Some(self.settings.effort.as_deref().unwrap_or("default"))
    }

    async fn request_body_bytes(&self, request: &ModelRequest) -> Option<usize> {
        let model = self.model(request.model.clone()).await.ok()?;
        let names = ToolNames::new(&request.tools).with_history(&request.items);
        rah_api::model::json_bytes(&self.body(model, request, &names).ok()?).ok()
    }

    fn configured_context_window_tokens(&self) -> Option<std::num::NonZeroU32> {
        self.settings.context_window_tokens
    }

    async fn health(&self, cancel: CancellationToken) -> ModelHealth {
        self.probe_status(cancel, false).await.health
    }

    async fn status(&self, cancel: CancellationToken) -> ModelStatus {
        self.probe_status(cancel, true).await
    }

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ModelError> {
        self.stream_ref(&request, cancel).await
    }

    async fn stream_ref(
        &self,
        request: &ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ModelError> {
        let model = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ModelError::Cancelled),
            model = self.model(request.model.clone()) => model,
        };
        let model = match model {
            Ok(model) => model,
            Err(error) => {
                self.forget_discovery().await;
                return Err(error.into());
            }
        };
        let names = ToolNames::new(&request.tools).with_history(&request.items);
        let capacity = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ModelError::Cancelled),
            capacity = self.context_capacity(&model) => capacity,
        };
        let body = self.body(model, request, &names)?.to_string();
        rah_api::model::check_request_body_size(body.len(), wire::MAX_INPUT_BYTES)?;
        let post = self
            .authorized(
                self.client
                    .post(format!("{}/chat/completions", self.settings.base_url)),
            )
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "text/event-stream")
            .body(body);
        let response = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ModelError::Cancelled),
            response = post.send() => response,
        };
        let Ok(response) = response else {
            self.forget_discovery().await;
            return Err(E::Transport.into());
        };
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err(E::Authentication.into()),
            status @ (400 | 413 | 422 | 500) => {
                let unavailable = E::unavailable(status, response.headers());
                let body = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(ModelError::Cancelled),
                    body = rah_api::model::error_body(response.bytes_stream(), 8192) => body,
                };
                return Err(if rah_api::model::is_context_overflow(&body) {
                    E::ContextOverflow
                } else if status == 500 {
                    unavailable
                } else {
                    E::HttpStatus(status)
                }
                .into());
            }
            status if rah_api::model::is_unavailable_status(status) => {
                return Err(E::unavailable(status, response.headers()).into());
            }
            status => return Err(E::HttpStatus(status).into()),
        }
        let event_stream = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim() == "text/event-stream");
        if !event_stream {
            return Err(E::Protocol.into());
        }
        Ok(Box::pin(events(
            response,
            names,
            cancel,
            capacity,
            self.settings.max_tokens,
        )))
    }
}

fn events(
    response: reqwest::Response,
    names: ToolNames,
    cancel: CancellationToken,
    capacity: Option<u64>,
    max_tokens: Option<u32>,
) -> impl Stream<Item = Result<ModelEvent, ModelError>> + Send + 'static {
    async_stream::try_stream! {
        let mut bytes = response.bytes_stream();
        let mut sse = Sse::default();
        let mut parsed = Response::default();
        let mut selection_guidance = None;
        let (mut total, mut count) = (0_usize, 0_usize);
        let (mut reasoning, mut done) = (false, false);
        'read: loop {
            let next = tokio::select! {
                biased;
                () = cancel.cancelled() => Some(Err(None)),
                chunk = bytes.next() => chunk.map(|c| c.map_err(Some)),
            };
            let chunk = match next {
                None => break 'read,
                Some(Err(None)) => Err(ModelError::Cancelled)?,
                Some(Err(Some(_))) => Err(ModelError::StreamInterrupted("HTTP response stopped streaming".into()))?,
                Some(Ok(chunk)) => chunk,
            };
            total += chunk.len();
            if total > MAX_BYTES * 4 {
                Err::<(), _>(ModelError::from(E::Sse))?;
            }
            for frame in sse.push(&chunk).map_err(ModelError::from)? {
                let chunk = match frame {
                    Frame::Done => {
                        done = true;
                        break 'read;
                    }
                    Frame::Chunk(chunk) => chunk,
                };
                count += 1;
                if count > MAX_CHUNKS {
                    Err::<(), _>(ModelError::from(E::Protocol))?;
                }
                if selection_guidance.is_none()
                    && let Some(rejected) = chunk["strata_rejected_tool_calls"].as_array()
                {
                    selection_guidance = rejected.iter().find_map(|call| {
                        names.selection_guidance(call.get("name")?.as_str()?)
                    });
                }
                for update in parsed.chunk(&chunk).map_err(ModelError::from)? {
                    match update {
                        Update::Text(text) => yield ModelEvent::TextDelta { text },
                        Update::Reasoning if !reasoning => {
                            reasoning = true;
                            yield ModelEvent::ReasoningStarted;
                        }
                        Update::Reasoning => {}
                    }
                }
            }
        }
        if !done {
            sse.finish().map_err(|_| ModelError::StreamInterrupted("the SSE response ended in an incomplete frame".into()))?;
        }
        // A finish reason is required; `[DONE]` alone does not complete a
        // response.
        let usage = parsed.usage();
        let finished = if parsed.rejected_tool_calls {
            Err(E::InvalidToolCall)
        } else {
            parsed.finish().and_then(|calls| {
                for (_, wire_name, _) in &calls {
                    if names.original(wire_name).is_none() {
                        selection_guidance = names.selection_guidance(wire_name);
                        return Err(E::InvalidToolCall);
                    }
                }
                Ok(calls)
            })
        };
        let calls = match finished {
            Ok(calls) => calls,
            Err(error) => {
                if let Some(mut usage) = usage {
                    usage.context_window_tokens = capacity;
                    yield ModelEvent::Usage { usage };
                    if error == E::Truncated && ran_short_of_context(usage, capacity, max_tokens) {
                        Err(ModelError::ContextOverflow(
                            "generation ran short of space in the model's context window".into(),
                        ))?;
                    }
                }
                if error == E::MissingFinish && !done {
                    Err(ModelError::StreamInterrupted(error.to_string()))?;
                }
                if error == E::InvalidToolCall && let Some(guidance) = selection_guidance {
                    Err(ModelError::ToolSelectionRequired { guidance })?;
                }
                Err(ModelError::from(error))?
            }
        };
        for (call_id, wire_name, mut arguments) in calls {
            let name = names
                .original(&wire_name)
                .ok_or(ModelError::ToolCallRejected)?;
            if name == rah_api::tools::TOOL_SELECTION_NAME {
                names.decode_selection(&mut arguments);
            }
            yield ModelEvent::ToolCall {
                call_id,
                name: ToolName::new(name),
                arguments,
            };
        }
        if usage.is_some() || capacity.is_some() {
            let mut usage = usage.unwrap_or_default();
            usage.context_window_tokens = capacity;
            yield ModelEvent::Usage { usage };
        }
        yield ModelEvent::Completed;
    }
}

fn ran_short_of_context(
    usage: rah_protocol::ModelUsage,
    capacity: Option<u64>,
    max_tokens: Option<u32>,
) -> bool {
    let (Some(input), Some(output)) = (usage.input_tokens, usage.output_tokens) else {
        return false;
    };
    if input == 0 || max_tokens.is_some_and(|limit| output >= u64::from(limit)) {
        return false;
    }
    match capacity {
        // A backend can stop with one position still reserved.
        Some(window) => input.saturating_add(output) >= window.saturating_sub(1),
        // Some compatible servers advertise no capacity. A short generation
        // after a very long prompt is enough to try the bounded shrink path.
        None => input >= 32_768 && output <= 2_048,
    }
}
