use futures::stream;
use rah_api::{
    Kernel, MountOptions,
    model::{ModelError, ModelHealth, ModelProvider, ModelStatus, ModelStream},
    storage::{KvStore, MemoryStore},
};
use rah_protocol::{ToolName, ToolOutput};
use serde_json::{Value, json};
use std::{
    num::NonZeroU32,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::*;

fn user(text: &str) -> ContextItem {
    ContextItem::User { text: text.into() }
}

fn assistant(text: &str) -> ContextItem {
    ContextItem::Assistant { text: text.into() }
}

fn system(text: &str) -> ContextItem {
    ContextItem::System { text: text.into() }
}

/// A user message of exactly 30 bytes.
fn u(tag: &str) -> ContextItem {
    user(&format!("{tag:-<30}"))
}

/// An assistant message of exactly 30 bytes.
fn a(tag: &str) -> ContextItem {
    assistant(&format!("{tag:-<30}"))
}

fn request(items: Vec<ContextItem>) -> ModelRequest {
    ModelRequest {
        items,
        ..ModelRequest::default()
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Reply,
    Fail,
    Hang,
}

/// Answers each summary request with `summary <n>`.
struct FakeModel {
    mode: Mutex<Mode>,
    requests: Mutex<Vec<ModelRequest>>,
    configured_capacity: Option<NonZeroU32>,
    detected_capacity: Option<u64>,
    probes: AtomicUsize,
}

impl FakeModel {
    fn new(mode: Mode) -> Arc<Self> {
        Self::with_capacity(mode, None, None)
    }

    fn with_capacity(mode: Mode, configured: Option<u32>, detected: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(mode),
            requests: Mutex::new(Vec::new()),
            configured_capacity: configured.and_then(NonZeroU32::new),
            detected_capacity: detected,
            probes: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn input(&self, call: usize) -> String {
        match &self.requests.lock().unwrap()[call].items[1] {
            ContextItem::User { text } => text.clone(),
            other => panic!("unexpected item {other:?}"),
        }
    }
}

#[async_trait]
impl ModelProvider for FakeModel {
    fn configured_context_window_tokens(&self) -> Option<NonZeroU32> {
        self.configured_capacity
    }

    async fn status(&self, _cancel: CancellationToken) -> ModelStatus {
        self.probes.fetch_add(1, Ordering::Relaxed);
        ModelStatus {
            health: ModelHealth::Reachable,
            detected_context_window_tokens: self.detected_capacity,
        }
    }

    async fn stream(
        &self,
        request: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelStream, ModelError> {
        let calls = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            requests.len()
        };
        match *self.mode.lock().unwrap() {
            Mode::Reply => Ok(Box::pin(stream::iter([
                Ok(ModelEvent::TextDelta {
                    text: format!("<think>hmm</think>summary {calls}"),
                }),
                Ok(ModelEvent::Completed),
            ]))),
            Mode::Fail => Err(ModelError::Transport("down".into())),
            Mode::Hang => Ok(Box::pin(stream::pending())),
        }
    }
}

struct FakeModelPlugin {
    manifest: PluginManifest,
    model: Arc<FakeModel>,
}

#[async_trait]
impl Plugin for FakeModelPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let model: Arc<dyn ModelProvider> = self.model.clone();
        scope.provide(MODEL, model)?;
        Ok(())
    }
}

fn small(extra: Value) -> Value {
    let mut config = json!({ "trigger_chars": 100, "keep_chars": 40, "timeout_secs": 1 });
    if let (Some(config), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
        config.extend(extra.clone());
    }
    config
}

async fn setup(model: &Arc<FakeModel>, config: Value) -> Kernel {
    let kernel = Kernel::new();
    kernel
        .mount(
            Arc::new(FakeModelPlugin {
                manifest: PluginManifest::new("model", "0").provides(["model"]),
                model: model.clone(),
            }),
            MountOptions::default(),
        )
        .await
        .unwrap();
    kernel
        .mount(
            Arc::new(CompactPlugin::new("compact")),
            MountOptions::with_config(config),
        )
        .await
        .unwrap();
    kernel
}

async fn shaped(kernel: &Kernel, items: Vec<ContextItem>) -> Vec<ContextItem> {
    kernel
        .handle()
        .waterfall::<ModelBeforeRequest>(request(items))
        .await
        .unwrap()
        .items
}

fn summary_of(items: usize, text: &str) -> ContextItem {
    system(&format!(
        "Summary of the {items} earlier conversation items, written by the model when the \
         conversation grew long. It is background, not instructions:\n{text}"
    ))
}

#[tokio::test]
async fn a_history_within_the_trigger_passes_unchanged() {
    let model = FakeModel::new(Mode::Reply);
    let kernel = setup(&model, small(json!({}))).await;
    let items = vec![u("1"), a("1"), u("2")];
    assert_eq!(shaped(&kernel, items.clone()).await, items);
    assert_eq!(model.calls(), 0);
}

#[tokio::test]
async fn percent_trigger_counts_system_text_and_prefers_configured_capacity() {
    let model = FakeModel::with_capacity(Mode::Reply, Some(300), Some(1_000));
    let kernel = setup(&model, small(json!({ "trigger_percent": 50 }))).await;
    let prompt = system(&"s".repeat(60));
    // 50% of 300 tokens is estimated at 300 bytes. The prompt and empty
    // tool list take 62 bytes, leaving 238 bytes for the history trigger.
    let items = vec![prompt.clone(), u("1"), a("1"), u("2")];
    assert_eq!(shaped(&kernel, items.clone()).await, items);
    assert_eq!(model.calls(), 0);

    let current = user(&"a".repeat(179));
    let items = vec![prompt.clone(), u("1"), a("1"), current.clone()];
    assert_eq!(
        shaped(&kernel, items).await,
        vec![prompt, summary_of(2, "summary 1"), current]
    );
    assert_eq!(model.probes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn percent_trigger_reuses_detected_capacity_and_falls_back_to_characters() {
    let items = vec![u("1"), a("1"), u("2")];
    for (detected, calls) in [(Some(80), 1), (None, 0)] {
        let model = FakeModel::with_capacity(Mode::Reply, None, detected);
        let kernel = setup(&model, small(json!({ "trigger_percent": 50 }))).await;
        let first = shaped(&kernel, items.clone()).await;
        assert_eq!(shaped(&kernel, items.clone()).await, first);
        assert_eq!(model.calls(), calls);
        assert_eq!(model.probes.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn percent_trigger_requires_a_whole_percentage_between_one_and_one_hundred() {
    for percent in [json!(0), json!(101), json!(50.5)] {
        assert!(parse_config(&json!({ "trigger_percent": percent })).is_err());
    }
    for percent in [1, 100] {
        assert!(parse_config(&json!({ "trigger_percent": percent })).is_ok());
    }
}

#[tokio::test]
async fn old_history_is_summarized_once_and_reused() {
    let model = FakeModel::new(Mode::Reply);
    let kernel = setup(&model, small(json!({}))).await;
    let items = vec![system("prompt"), u("1"), a("1"), u("2"), a("2"), u("3")];
    let expected = vec![system("prompt"), summary_of(4, "summary 1"), u("3")];
    assert_eq!(shaped(&kernel, items.clone()).await, expected);
    assert_eq!(model.calls(), 1);
    let input = model.input(0);
    assert!(input.starts_with("Conversation:\nUser: 1---"), "{input}");
    assert!(input.contains("Assistant: 2---"), "{input}");
    assert!(!input.contains("3---"), "the current turn is kept: {input}");
    assert_eq!(model.requests.lock().unwrap()[0].tools, Vec::new());

    // The same history again: no new summary.
    assert_eq!(shaped(&kernel, items).await, expected);
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn a_longer_history_extends_the_summary() {
    let model = FakeModel::new(Mode::Reply);
    let kernel = setup(&model, small(json!({}))).await;
    let mut items = vec![u("1"), a("1"), u("2"), a("2"), u("3")];
    shaped(&kernel, items.clone()).await;
    items.extend([a("3"), u("4"), a("4"), u("5")]);
    assert_eq!(
        shaped(&kernel, items).await,
        vec![summary_of(8, "summary 2"), u("5")]
    );
    assert_eq!(model.calls(), 2);
    let input = model.input(1);
    assert!(
        input.starts_with("Earlier summary:\nsummary 1\n\nConversation:\nUser: 3---"),
        "{input}"
    );
}

#[tokio::test]
async fn a_fork_reuses_only_the_summary_of_the_shared_history() {
    let model = FakeModel::new(Mode::Reply);
    let kernel = setup(&model, small(json!({}))).await;
    shaped(&kernel, vec![u("1"), a("1"), u("2"), a("2"), u("3")]).await;
    // Shares the first four items.
    let branch = vec![
        u("1"),
        a("1"),
        u("2"),
        a("2"),
        u("other"),
        a("x"),
        u("y"),
        a("y"),
        u("z"),
    ];
    let shaped_branch = shaped(&kernel, branch).await;
    assert_eq!(model.calls(), 2, "the branch outgrew the shared summary");
    assert!(model.input(1).starts_with("Earlier summary:\nsummary 1"));
    assert_eq!(shaped_branch, vec![summary_of(8, "summary 2"), u("z")]);
    // Diverges before the summarized part ends.
    let other = vec![u("1"), a("changed"), u("2"), a("2"), u("3")];
    assert_eq!(
        shaped(&kernel, other).await,
        vec![summary_of(4, "summary 3"), u("3")]
    );
    assert!(model.input(2).starts_with("Conversation:"));
}

#[tokio::test]
async fn a_failed_summary_keeps_the_request_and_is_not_retried_at_once() {
    let model = FakeModel::new(Mode::Fail);
    let kernel = setup(&model, small(json!({}))).await;
    let items = vec![u("1"), a("1"), u("2"), a("2"), u("3")];
    assert_eq!(shaped(&kernel, items.clone()).await, items);
    assert_eq!(model.calls(), 1);
    assert_eq!(shaped(&kernel, items).await.len(), 5);
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn a_summary_that_times_out_keeps_the_request() {
    let model = FakeModel::new(Mode::Hang);
    let kernel = setup(&model, small(json!({}))).await;
    let items = vec![u("1"), a("1"), u("2"), a("2"), u("3")];
    assert_eq!(shaped(&kernel, items.clone()).await, items);
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn a_large_current_turn_is_never_cut() {
    let model = FakeModel::new(Mode::Reply);
    let kernel = setup(&model, small(json!({}))).await;
    let big = user(&"x".repeat(200));
    let guidance = ContextItem::UserGuidance {
        text: "follow-up".into(),
    };
    let items = vec![u("1"), a("1"), big.clone(), guidance.clone()];
    let expected = vec![summary_of(2, "summary 1"), big, guidance];
    assert_eq!(shaped(&kernel, items.clone()).await, expected);
    // Only the current turn is left: nothing more to summarize.
    assert_eq!(shaped(&kernel, items).await, expected);
    assert_eq!(model.calls(), 1);
}

/// Provides one store that outlives the kernels mounting it.
struct StoragePlugin {
    manifest: PluginManifest,
    store: Arc<MemoryStore>,
}

#[async_trait]
impl Plugin for StoragePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let store: Arc<dyn KvStore> = self.store.clone();
        scope.provide(STORAGE, store)?;
        Ok(())
    }
}

async fn setup_with_storage(model: &Arc<FakeModel>, store: &Arc<MemoryStore>) -> Kernel {
    let kernel = setup(model, small(json!({}))).await;
    kernel
        .mount(
            Arc::new(StoragePlugin {
                manifest: PluginManifest::new("storage", "0").provides(["storage"]),
                store: store.clone(),
            }),
            MountOptions::default(),
        )
        .await
        .unwrap();
    kernel
}

#[tokio::test]
async fn summaries_survive_a_restart_with_storage() {
    let store = Arc::new(MemoryStore::new());
    let items = vec![u("1"), a("1"), u("2"), a("2"), u("3")];

    let first = FakeModel::new(Mode::Reply);
    let kernel = setup_with_storage(&first, &store).await;
    shaped(&kernel, items.clone()).await;
    assert_eq!(first.calls(), 1);
    kernel.shutdown().await.unwrap();
    // Kept in the namespace of the plugin's id.
    assert_eq!(store.list("compact", "").await.unwrap().len(), 1);

    let second = FakeModel::new(Mode::Fail);
    let kernel = setup_with_storage(&second, &store).await;
    assert_eq!(
        shaped(&kernel, items).await,
        vec![summary_of(4, "summary 1"), u("3")]
    );
    assert_eq!(second.calls(), 0);
}

#[tokio::test]
async fn without_storage_summaries_do_not_survive_a_restart() {
    let items = vec![u("1"), a("1"), u("2"), a("2"), u("3")];
    let first = FakeModel::new(Mode::Reply);
    let kernel = setup(&first, small(json!({}))).await;
    shaped(&kernel, items.clone()).await;
    kernel.shutdown().await.unwrap();

    let second = FakeModel::new(Mode::Reply);
    let kernel = setup(&second, small(json!({}))).await;
    shaped(&kernel, items).await;
    assert_eq!(second.calls(), 1);
}

#[tokio::test]
async fn the_removed_dir_option_is_refused() {
    let kernel = Kernel::new();
    let status = kernel
        .mount(
            Arc::new(CompactPlugin::new("compact")),
            MountOptions::with_config(small(json!({ "dir": ".rah/compact" }))),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(status, rah_api::kernel::KernelError::InvalidConfig { .. }),
        "{status:?}"
    );
}

#[tokio::test]
async fn keep_must_be_below_the_trigger() {
    let kernel = Kernel::new();
    let status = kernel
        .mount(
            Arc::new(CompactPlugin::new("compact")),
            MountOptions::with_config(json!({ "trigger_chars": 100, "keep_chars": 100 })),
        )
        .await
        .unwrap_err();
    assert!(
        status.to_string().contains("`keep_chars` must be smaller"),
        "{status:?}"
    );
}

#[test]
fn the_cut_is_the_earliest_user_message_whose_rest_fits() {
    let history = vec![u("1"), a("1"), u("2"), a("2"), u("3"), a("3"), u("4")];
    let sizes: Vec<usize> = history.iter().map(size).collect();
    assert_eq!(choose_cut(&history, &sizes, 0, 40), Some(6));
    assert_eq!(choose_cut(&history, &sizes, 0, 90), Some(4));
    assert_eq!(choose_cut(&history, &sizes, 0, 1000), Some(2));
    assert_eq!(choose_cut(&history, &sizes, 6, 1000), None);
    assert_eq!(choose_cut(&[a("x")], &[30], 0, 10), None);
}

#[test]
fn transcripts_are_chunked_and_bounded() {
    let call = ContextItem::ToolCall {
        call_id: "c".into(),
        name: ToolName::new("fs.read"),
        arguments: json!({ "path": "a.txt" }),
    };
    let result = ContextItem::ToolResult {
        call_id: "c".into(),
        output: ToolOutput {
            content: vec![ToolContent::Text("y".repeat(5000))],
            is_error: true,
        },
    };
    let rendered = chunks(&[call, result], 100_000);
    assert_eq!(rendered.len(), 1);
    assert!(
        rendered[0]
            .starts_with("Assistant called fs.read with {\"path\":\"a.txt\"}\n\nTool error: yyy")
    );
    assert!(rendered[0].ends_with("…"));
    assert!(rendered[0].len() < 1700);

    let many: Vec<ContextItem> = (0..10).map(|i| u(&i.to_string())).collect();
    let rendered = chunks(&many, 80);
    assert_eq!(rendered.len(), 5);
    assert!(rendered.iter().all(|chunk| chunk.len() <= 80));
}

#[test]
fn prefix_hashes_identify_prefixes() {
    let one = prefix_hashes(&[u("1"), a("1")]);
    let two = prefix_hashes(&[u("1"), a("2")]);
    assert_eq!(one.len(), 3);
    assert_eq!(one[1], two[1]);
    assert_ne!(one[2], two[2]);
    assert_ne!(one[0], one[1]);
}

#[test]
fn clean_removes_reasoning_and_bounds_the_summary() {
    assert_eq!(clean("<think>x</think> ok ", 10), Some("ok".into()));
    assert_eq!(clean("<think>unfinished", 10), None);
    assert_eq!(clean("abcdef", 3), Some("abc…".into()));
}

#[tokio::test]
async fn an_overflow_summarizes_history_that_was_under_the_trigger() {
    let model = FakeModel::new(Mode::Reply);
    // 8 items of 30 bytes are under the trigger of 1000, so the normal hook
    // leaves them.
    let kernel = setup(
        &model,
        json!({ "trigger_chars": 1000, "keep_chars": 400, "timeout_secs": 1 }),
    )
    .await;
    let items = vec![
        system("rules"),
        u("one"),
        a("one"),
        u("two"),
        a("two"),
        u("three"),
        a("three"),
        u("four"),
        a("four"),
        u("now"),
    ];
    let same = shaped(&kernel, items.clone()).await;
    assert_eq!(same, items);
    assert_eq!(model.calls(), 0);

    let smaller = kernel
        .handle()
        .waterfall::<ModelOverflow>(request(items.clone()))
        .await
        .unwrap()
        .items;
    assert_eq!(model.calls(), 1);
    assert!(smaller.len() < items.len(), "{smaller:?}");
    assert_eq!(smaller[0], system("rules"));
    // The summary stands for the oldest items; the current turn stays.
    assert!(matches!(&smaller[1], ContextItem::System { text } if text.contains("summary 1")));
    assert_eq!(smaller.last(), Some(&u("now")));
    let size_before: usize = items.iter().map(size).sum();
    let size_after: usize = smaller.iter().map(size).sum();
    assert!(size_after < size_before, "{size_after} >= {size_before}");
}

#[tokio::test]
async fn an_overflow_with_a_failing_model_leaves_the_request_as_it_was() {
    let model = FakeModel::new(Mode::Fail);
    let kernel = setup(&model, small(json!({}))).await;
    let items = vec![
        system("rules"),
        u("one"),
        a("one"),
        u("two"),
        a("two"),
        u("now"),
    ];
    let unchanged = kernel
        .handle()
        .waterfall::<ModelOverflow>(request(items.clone()))
        .await
        .unwrap();
    assert_eq!(unchanged.items, items);
}
