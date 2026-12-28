//! Strata exposes a non-generating Messages counter alongside Chat Completions.
//! The templates can differ, so this is an advisory check before shortening.

use std::{
    collections::VecDeque,
    hash::{BuildHasher, RandomState},
    time::Instant,
};

use super::*;

const REFRESH: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_millis(1500);
const RESPONSE_LIMIT: usize = 4096;

#[derive(Default)]
pub(super) struct Counter {
    hash: RandomState,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    // A negative discovery is cached too. Never store the prompt itself.
    server: Option<(Instant, Option<String>)>,
    recent: VecDeque<(u64, usize)>,
    failed: Option<Instant>,
}

impl State {
    fn observe(&mut self, model: &str, selected: Option<&Value>) {
        let supported =
            selected.is_some_and(|v| v["owned_by"] == "strata" && model_id(v) == Some(model));
        let id = supported.then(|| model.to_owned());
        if self
            .server
            .as_ref()
            .is_none_or(|(_, previous)| *previous != id)
        {
            self.failed = None;
        }
        self.server = Some((Instant::now(), id));
        self.recent.clear();
    }
}

impl Counter {
    pub(super) async fn observe(&self, model: &str, selected: Option<&Value>) {
        self.state.lock().await.observe(model, selected);
    }

    pub(super) async fn clear(&self) {
        *self.state.lock().await = State::default();
    }

    pub(super) async fn count(
        &self,
        client: &ChatCompletionsModel,
        request: &ModelRequest,
        cancel: CancellationToken,
    ) -> Option<usize> {
        let settings = &client.settings;
        if !settings.strata_count_tokens
            || !settings.loopback
            || !(settings.llamacpp || settings.compatible_props)
            || request.model.is_some()
            || cancel.is_cancelled()
        {
            return None;
        }
        // Coalesce concurrent probes from the window and compaction hooks.
        // Neither a slow counter nor a missing endpoint can stall later turns.
        tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = tokio::time::timeout(TIMEOUT, self.probe(client, request)) => result.ok().flatten(),
        }
    }

    async fn probe(&self, client: &ChatCompletionsModel, request: &ModelRequest) -> Option<usize> {
        let mut state = self.state.lock().await;
        if state.failed.is_some_and(|at| at.elapsed() < REFRESH) {
            return None;
        }
        if state
            .server
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= REFRESH)
        {
            // A manually configured capacity skips the usual status lookup.
            state.failed = Some(Instant::now());
            let url = format!("{}/models", client.settings.base_url);
            let catalog = client.get_json(&url, DISCOVERY_LIMIT).await.ok()?;
            let models = catalog["data"].as_array()?;
            let selected = match client.settings.model.as_deref() {
                Some(id) => models.iter().find(|v| model_id(v) == Some(id)),
                None => default_model(models, client.settings.llamacpp),
            }?;
            state.failed = None;
            state.observe(model_id(selected)?, Some(selected));
        }
        let model = state.server.as_ref()?.1.as_deref()?;
        let body = count_body(model, request, &client.settings)?;
        let key = self.hash.hash_one(&body);
        if let Some((_, count)) = state.recent.iter().find(|(k, _)| *k == key) {
            return Some(*count);
        }
        // Mark the attempt before awaiting I/O so a timeout also backs off.
        state.failed = Some(Instant::now());
        let url = format!("{}/messages/count_tokens", client.settings.base_url);
        let response = client
            .authorized(client.client.post(url))
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .ok()?;
        if response.status() != reqwest::StatusCode::OK {
            return None;
        }
        let result = ChatCompletionsModel::read_json(response, RESPONSE_LIMIT)
            .await
            .ok()?;
        let tokens = usize::try_from(result["input_tokens"].as_u64()?)
            .ok()
            .filter(|n| *n > 0)?;
        state.failed = None;
        state.recent.push_front((key, tokens));
        state.recent.truncate(4);
        Some(tokens)
    }
}

fn count_body(model: &str, request: &ModelRequest, settings: &Settings) -> Option<Vec<u8>> {
    // Start with the actual Chat representation so aliases, tool selections,
    // errors and image descriptions are exactly the ones used for generation.
    let names = ToolNames::new(&request.tools).with_history(&request.items);
    let mut messages = wire::messages(&request.items, &names);
    for message in &mut messages {
        if message["role"] == "tool" {
            *message = json!({"role":"user","content":[{
                "type":"tool_result","tool_use_id":message["tool_call_id"].take(),
                "content":message["content"].take()
            }]});
        } else if let Some(calls) = message.as_object_mut()?.remove("tool_calls") {
            let mut blocks = Vec::new();
            if let Some(text) = message["content"].as_str().filter(|s| !s.is_empty()) {
                blocks.push(json!({"type":"text","text":text}));
            }
            for call in calls.as_array()? {
                let function = &call["function"];
                let input: Value = serde_json::from_str(function["arguments"].as_str()?).ok()?;
                blocks.push(json!({"type":"tool_use","id":call["id"],"name":function["name"],"input":input}));
            }
            message["content"] = blocks.into();
        }
    }
    let tools = wire::tools(&request.tools, &names)
        .ok()?
        .into_iter()
        .map(|mut t| {
            let function = &mut t["function"];
            json!({"name":function["name"].take(),"description":function["description"].take(),
            "input_schema":function["parameters"].take()})
        })
        .collect::<Vec<_>>();
    let mut body = json!({"model":model});
    body["messages"] = messages.into();
    if !tools.is_empty() {
        body["tools"] = tools.into();
    }
    if let Some(effort) = &settings.effort {
        body["output_config"] = json!({"effort":effort});
    } else if let Some(enabled) = settings.enable_thinking {
        body["thinking"] = json!({"type": if enabled { "enabled" } else { "disabled" }});
    }
    let bytes = serde_json::to_vec(&body).ok()?;
    (bytes.len() <= wire::MAX_INPUT_BYTES).then_some(bytes)
}
