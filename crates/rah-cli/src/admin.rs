//! The `distribution` plugin: provides the `admin` service, which mounts and
//! manages catalog plugins at runtime (for frontends such as `frontend-web`).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use rah_api::{
    KernelHandle, MountOptions, Plugin, PluginError, PluginId, PluginManifest, PluginStatus, Scope,
    admin::{
        ADMIN, AdminError, ConfigChange, ConfigKeyHelp, FeatureInfo, ModelEffort, MountRequest,
        PluginAdmin, PluginInstance, Workspace,
    },
    agent_loop::{LOOP, RUNNING_TURNS, RunningTurns, WORKSPACE_TURNS, WorkspaceTurns},
    async_trait,
    model::MODEL,
    tools::{TOOL_GUARD, TOOL_GUARD_SERVICE, ToolGuard},
};
use rah_plugin_host_process::ProcessPlugin;
use rah_plugin_host_wasm::WasmPlugin;
use serde_json::Value;

use crate::{
    FEATURES, Feature, PROCESS_PLUGIN, WASM_PLUGIN, WORKSPACE_PLUGINS, catalog, config_example,
    config_help, features::Mount, resolve_data_paths,
};

/// The id `rah` mounts the distribution plugin under.
pub const DISTRIBUTION_PLUGIN: &str = "distribution";

#[derive(Debug)]
pub(crate) enum BuildError {
    UnknownKind(String),
    Process(String),
}

/// Builds a plugin of `kind`. Process plugins are started once to read their
/// manifest.
pub(crate) async fn construct(
    kind: &str,
    id: PluginId,
    config: &Value,
) -> Result<Arc<dyn Plugin>, BuildError> {
    if kind == WASM_PLUGIN {
        let plugin = WasmPlugin::load(id, config)
            .await
            .map_err(BuildError::Process)?;
        return Ok(Arc::new(plugin));
    }
    if kind == PROCESS_PLUGIN {
        let plugin = ProcessPlugin::describe(id, config)
            .await
            .map_err(BuildError::Process)?;
        return Ok(Arc::new(plugin));
    }
    let constructor = *catalog()
        .get(kind)
        .ok_or_else(|| BuildError::UnknownKind(kind.to_owned()))?;
    Ok(constructor(id))
}

/// Kind and configuration of the plugins `rah` mounted, and whether the
/// composition is meant to run with a tool policy (ADR 0072).
#[derive(Default)]
pub struct Registry {
    records: Mutex<BTreeMap<PluginId, Record>>,
    guard: AtomicBool,
    boot: Option<tokio::sync::watch::Receiver<bool>>,
}

/// How a plugin was mounted, enough to mount it again.
#[derive(Clone)]
struct Record {
    kind: String,
    config: Value,
    bind: BTreeMap<String, String>,
    /// Unmounted by `stop`; `start` mounts it again.
    stopped: bool,
}

impl Registry {
    pub(crate) fn booting() -> (Self, tokio::sync::watch::Sender<bool>) {
        let (done, boot) = tokio::sync::watch::channel(false);
        (
            Self {
                boot: Some(boot),
                ..Self::default()
            },
            done,
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<PluginId, Record>> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn record(
        &self,
        id: PluginId,
        kind: &str,
        config: Value,
        bind: BTreeMap<String, String>,
    ) {
        let record = Record {
            kind: kind.to_owned(),
            config,
            bind,
            stopped: false,
        };
        self.lock().insert(id, record);
    }

    fn is_stopped(&self, id: &PluginId) -> bool {
        self.lock().get(id).is_some_and(|record| record.stopped)
    }

    /// States whether tool calls need a policy. Set before the plugins of a
    /// distribution with a policy are mounted, so no call is allowed before
    /// the policy is active.
    pub(crate) fn expect_guard(&self, expected: bool) {
        self.guard.store(expected, Ordering::SeqCst);
    }

    /// A policy is expected exactly while one is recorded. Called after the
    /// user mounted or removed plugins: removing the last policy is their
    /// decision to run unguarded, and mounting one ends that.
    fn sync_guard(&self) {
        let recorded = self
            .lock()
            .values()
            .any(|record| POLICY_KINDS.contains(&record.kind.as_str()));
        self.expect_guard(recorded);
    }
}

impl ToolGuard for Registry {
    fn required(&self) -> bool {
        self.guard.load(Ordering::SeqCst)
    }
}

/// Kinds that guard tool calls. They cannot be stopped: a stop is meant to
/// be temporary. While one is recorded, a tool call that no policy decides
/// is denied (see [`Registry::sync_guard`]).
pub(crate) const POLICY_KINDS: [&str; 1] = ["policy-authority"];

pub struct DistributionPlugin {
    manifest: PluginManifest,
    registry: Arc<Registry>,
    // Retain a failed consistency check across a restart of the distribution.
    workspace: Arc<tokio::sync::RwLock<bool>>,
    data_home: Option<PathBuf>,
    file: Option<PathBuf>,
}

impl DistributionPlugin {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self {
            manifest: PluginManifest::new(DISTRIBUTION_PLUGIN, env!("CARGO_PKG_VERSION")).provides(
                [
                    "admin",
                    TOOL_GUARD_SERVICE,
                    "workspace-turns",
                    "running-turns",
                ],
            ),
            registry,
            workspace: Arc::new(tokio::sync::RwLock::new(true)),
            data_home: None,
            file: None,
        }
    }

    /// Resolves the data paths of the plugins it mounts or configures
    /// against `data_home` (see [`crate::Distribution::data_home`]).
    pub fn with_data_home(mut self, data_home: Option<PathBuf>) -> Self {
        self.data_home = data_home;
        self
    }

    /// Keeps persisted changes in `file` (see [`PluginAdmin::persist`]).
    pub fn with_file(mut self, file: Option<PathBuf>) -> Self {
        self.file = file;
        self
    }
}

#[async_trait]
impl Plugin for DistributionPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let workspace = self.workspace.clone();
        scope.provide(
            WORKSPACE_TURNS,
            Arc::new(WorkspaceTurns::new(workspace.clone())),
        )?;
        let running = Arc::new(RunningTurns::default());
        scope.provide(RUNNING_TURNS, running.clone())?;
        let admin = Admin {
            running,
            workspace,
            spawner: scope.spawner(),
            kernel: scope.kernel(),
            registry: self.registry.clone(),
            own: scope.id().clone(),
            data_home: self.data_home.clone(),
            file: self.file.clone(),
            writing: Arc::new(Mutex::new(())),
            operations: Arc::default(),
        };
        scope.provide(ADMIN, Arc::new(admin) as Arc<dyn PluginAdmin>)?;
        scope.provide(TOOL_GUARD, self.registry.clone() as Arc<dyn ToolGuard>)?;
        Ok(())
    }
}

#[derive(Clone)]
struct Admin {
    running: Arc<RunningTurns>,
    workspace: Arc<tokio::sync::RwLock<bool>>,
    spawner: rah_api::kernel::Spawner,
    kernel: KernelHandle,
    registry: Arc<Registry>,
    own: PluginId,
    data_home: Option<PathBuf>,
    file: Option<PathBuf>,
    /// One persisted change at a time, so none is lost to another's write.
    writing: Arc<Mutex<()>>,
    operations: Arc<tokio::sync::Mutex<()>>,
}

fn failed(error: impl std::fmt::Display) -> AdminError {
    AdminError::Failed(error.to_string())
}

/// The plugin kind that runs while `feature` is on.
fn feature_kind(feature: &Feature) -> &'static str {
    match feature.mount {
        Mount::Plugin { kind, .. } => kind,
        Mount::Process { .. } => PROCESS_PLUGIN,
        Mount::Replace { to, .. } => to,
    }
}

impl Admin {
    /// Plugins of `kind` this distribution mounted, with whether each is
    /// stopped, sorted by id.
    fn instances(&self, kind: &str) -> Vec<(PluginId, bool)> {
        self.registry
            .lock()
            .iter()
            .filter(|(_, record)| record.kind == kind)
            .map(|(id, record)| (id.clone(), record.stopped))
            .collect()
    }

    fn feature_instances(&self, feature: &Feature) -> Vec<(PluginId, bool)> {
        let mut instances = self.instances(feature_kind(feature));
        if let Mount::Process { id, .. } = feature.mount {
            instances.retain(|(instance, _)| instance.as_str() == id);
        }
        instances
    }

    async fn switch_workspace(
        &self,
        root: PathBuf,
        mut consistent: tokio::sync::OwnedRwLockWriteGuard<bool>,
    ) -> Result<Workspace, AdminError> {
        let value = Value::String(root.display().to_string());
        // Every mounted instance of a workspace kind, sandbox first.
        let targets: Vec<(PluginId, Record)> = WORKSPACE_PLUGINS
            .iter()
            .flat_map(|kind| {
                self.registry
                    .lock()
                    .iter()
                    .filter(|(_, record)| record.kind == *kind)
                    .map(|(id, record)| (id.clone(), record.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        if targets.iter().all(|(_, record)| record.stopped) {
            return Err(failed("no plugin that works in a workspace is mounted"));
        }
        let rooted = |config: &Value| {
            let mut config = match config {
                Value::Object(map) => map.clone(),
                _ => serde_json::Map::new(),
            };
            config.insert("root".to_owned(), value.clone());
            Value::Object(config)
        };
        // The running plugins move together or not at all: programs must
        // not run in one folder while the file tools work in another.
        let previous = *consistent;
        *consistent = false;
        let mut plugins = Vec::new();
        let mut moved: Vec<(&PluginId, &Value)> = Vec::new();
        for (id, record) in targets.iter().filter(|(_, record)| !record.stopped) {
            let configured = self.configure_owned(id, rooted(&record.config)).await;
            if configured.is_ok() {
                moved.push((id, &record.config));
            }
            match configured.and_then(|status| match status {
                PluginStatus::Failed { .. } => Err(failed(format!("{status:?}"))),
                status => Ok(status),
            }) {
                Ok(status) => {
                    plugins.push((id.clone(), status));
                }
                Err(error) => {
                    let mut kept = true;
                    for (id, config) in moved.into_iter().rev() {
                        kept &= self
                            .configure_owned(id, config.clone())
                            .await
                            .is_ok_and(|status| !matches!(status, PluginStatus::Failed { .. }));
                    }
                    *consistent = previous && kept;
                    let outcome = if kept {
                        "the workspace was not changed"
                    } else {
                        "and not every plugin could be moved back; restart rah"
                    };
                    return Err(failed(format!("`{id}`: {error}; {outcome}")));
                }
            }
        }
        // A stopped one takes the new root when it is started again.
        for (id, record) in targets.iter().filter(|(_, record)| record.stopped) {
            if let Some(stored) = self.registry.lock().get_mut(id) {
                stored.config = rooted(&record.config);
            }
        }
        *consistent = true;
        Ok(Workspace { root, plugins })
    }

    fn unlocked(&self, id: &PluginId) -> Result<(), AdminError> {
        if *id == self.own {
            return Err(AdminError::Locked(id.clone()));
        }
        if self.registry.is_stopped(id) {
            return Err(AdminError::Stopped(id.clone()));
        }
        if self.kernel.status(id).is_none() {
            return Err(AdminError::NotMounted(id.clone()));
        }
        Ok(())
    }

    fn resolve(&self, kind: &str, config: &mut Value) {
        if let Some(home) = &self.data_home {
            resolve_data_paths(kind, config, home);
        }
    }

    /// The requested id, or the kind, or the kind with the first free
    /// numeric suffix when `pick_free`. A stopped plugin keeps its id.
    fn new_id(&self, request: &MountRequest, pick_free: bool) -> Result<PluginId, AdminError> {
        let base = request.id.clone().unwrap_or_else(|| request.kind.clone());
        let free = |id: &str| {
            let id = PluginId::new(id);
            self.kernel.status(&id).is_none() && !self.registry.is_stopped(&id)
        };
        if free(&base) {
            return Ok(PluginId::new(base));
        }
        if !pick_free || request.id.is_some() {
            return Err(AdminError::AlreadyMounted(PluginId::new(base)));
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|id| free(id))
            .map(PluginId::new)
            .ok_or_else(|| failed("no free plugin id"))
    }

    async fn mount_as(
        &self,
        id: PluginId,
        mut request: MountRequest,
    ) -> Result<PluginStatus, AdminError> {
        self.resolve(&request.kind, &mut request.config);
        if (request.kind == PROCESS_PLUGIN || request.kind == WASM_PLUGIN) && request.id.is_none() {
            return Err(failed(format!("a `{}` plugin needs an `id`", request.kind)));
        }
        let plugin = construct(&request.kind, id.clone(), &request.config)
            .await
            .map_err(|error| match error {
                BuildError::UnknownKind(kind) => AdminError::UnknownKind(kind),
                BuildError::Process(message) => AdminError::Failed(message),
            })?;
        let mut options = MountOptions::with_config(request.config.clone());
        for (service, instance) in &request.bind {
            options = options.bind(service.as_str(), instance.clone());
        }
        let status = self.kernel.mount(plugin, options).await.map_err(failed)?;
        self.registry
            .record(id, &request.kind, request.config, request.bind);
        self.registry.sync_guard();
        Ok(status)
    }
}

impl Admin {
    /// Kernel lifecycle operations outlive the caller. Keep their registry
    /// updates in the same serialized, distribution-owned task.
    async fn operation<T, F, Fut>(&self, run: F) -> Result<T, AdminError>
    where
        T: Send + 'static,
        F: FnOnce(Admin) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, AdminError>> + Send,
    {
        self.kernel.check_lifecycle_context().map_err(failed)?;
        let admin = self.clone();
        let (answer, result) = tokio::sync::oneshot::channel();
        self.spawner.spawn(async move {
            let _order = admin.operations.clone().lock_owned().await;
            let _ = answer.send(run(admin).await);
        });
        result
            .await
            .map_err(|_| failed("the distribution stopped"))?
    }

    fn loop_change(
        &self,
        id: &PluginId,
    ) -> Result<Option<tokio::sync::OwnedRwLockWriteGuard<()>>, AdminError> {
        match self.kernel.get_instance(LOOP, id.as_str()) {
            Some(_) => Ok(Some(self.running.try_change()?)),
            None => Ok(None),
        }
    }

    async fn mount_owned(
        &self,
        request: MountRequest,
    ) -> Result<(PluginId, PluginStatus), AdminError> {
        let id = self.new_id(&request, false)?;
        let status = self.mount_as(id.clone(), request).await?;
        Ok((id, status))
    }

    async fn unmount_owned(&self, id: &PluginId) -> Result<(), AdminError> {
        let _loop_change = self.loop_change(id)?;
        // A stopped plugin is no longer mounted; forget it.
        if self.registry.is_stopped(id) {
            self.registry.lock().remove(id);
            return Ok(());
        }
        self.unlocked(id)?;
        self.kernel.unmount(id).await.map_err(failed)?;
        self.registry.lock().remove(id);
        self.registry.sync_guard();
        Ok(())
    }

    async fn configure_owned(
        &self,
        id: &PluginId,
        mut config: Value,
    ) -> Result<PluginStatus, AdminError> {
        let _loop_change = self.loop_change(id)?;
        self.unlocked(id)?;
        let kind = self
            .registry
            .lock()
            .get(id)
            .map(|record| record.kind.clone());
        if let Some(kind) = kind {
            self.resolve(&kind, &mut config);
        }
        let status = self
            .kernel
            .update_config(id, config.clone())
            .await
            .map_err(failed)?;
        if let Some(record) = self.registry.lock().get_mut(id) {
            record.config = config;
        }
        Ok(status)
    }

    async fn model_effort_owned(&self, level: Option<&str>) -> Result<ModelEffort, AdminError> {
        let models = self.kernel.get_all(MODEL);
        let Some((id, _)) = models.first() else {
            return Err(failed("No model provider is active."));
        };
        let id = PluginId::new(id);
        let instance = self
            .instance(&id)
            .ok_or_else(|| failed(format!("Model `{id}` does not expose an effort setting.")))?;
        let levels = match instance.kind.as_str() {
            "model-anthropic" => rah_plugin_model_anthropic::EFFORTS,
            "model-chat-completions" => rah_plugin_model_chat_completions::effort_levels(
                instance.config["provider"].as_str(),
            ),
            kind => return Err(failed(format!("Model `{kind}` does not support effort."))),
        };
        let current = instance.config["effort"]
            .as_str()
            .filter(|level| !level.is_empty())
            .unwrap_or("default");
        let Some(level) = level else {
            return Ok(ModelEffort {
                level: current.to_owned(),
                levels,
                save_error: None,
            });
        };
        if level != "default" && !levels.contains(&level) {
            return Err(failed(format!(
                "Usage: /effort [default|{}]",
                levels.join("|")
            )));
        }
        // Restarting the default provider would move it behind the others.
        if models.len() > 1 {
            return Err(failed(
                "Changing effort requires a single active model provider.",
            ));
        }
        let override_level = (level != "default").then(|| level.to_owned());
        if level != current {
            let mut config = instance.config.as_object().cloned().unwrap_or_default();
            match &override_level {
                Some(level) => config.insert("effort".into(), Value::String(level.clone())),
                None => config.remove("effort"),
            };
            let _change = self.running.try_change()?;
            let status = self.configure_owned(&id, Value::Object(config)).await?;
            if status != PluginStatus::Active {
                let restored = self.configure_owned(&id, instance.config).await;
                return Err(failed(format!(
                    "Model `{id}` did not start with the new effort ({status:?}); restoration result: {restored:?}"
                )));
            }
        }
        let save_error = self
            .persist(ConfigChange::ModelEffort {
                id,
                kind: instance.kind,
                level: override_level,
            })
            .await
            .err()
            .map(|error| error.to_string());
        Ok(ModelEffort {
            level: level.to_owned(),
            levels,
            save_error,
        })
    }

    async fn restart_owned(&self, id: &PluginId) -> Result<PluginStatus, AdminError> {
        let _loop_change = self.loop_change(id)?;
        self.unlocked(id)?;
        self.kernel.restart(id).await.map_err(failed)
    }

    async fn stop_owned(&self, id: &PluginId) -> Result<(), AdminError> {
        let _loop_change = self.loop_change(id)?;
        self.unlocked(id)?;
        let kind = self
            .registry
            .lock()
            .get(id)
            .map(|record| record.kind.clone());
        let Some(kind) = kind else {
            // Mounted, but not through this distribution: it could not be
            // started again.
            return Err(failed(format!(
                "plugin `{id}` was not mounted by this distribution and cannot be stopped"
            )));
        };
        if POLICY_KINDS.contains(&kind.as_str()) {
            return Err(failed(format!(
                "plugin `{id}` guards tool calls and cannot be stopped"
            )));
        }
        self.kernel.unmount(id).await.map_err(failed)?;
        if let Some(record) = self.registry.lock().get_mut(id) {
            record.stopped = true;
        }
        Ok(())
    }

    async fn start_owned(&self, id: &PluginId) -> Result<PluginStatus, AdminError> {
        let record = self.registry.lock().get(id).cloned();
        let record = match record {
            Some(record) if record.stopped => record,
            Some(_) => return Err(AdminError::NotStopped(id.clone())),
            None => return Err(AdminError::NotMounted(id.clone())),
        };
        let request = MountRequest {
            kind: record.kind,
            id: Some(id.as_str().to_owned()),
            config: record.config,
            bind: record.bind,
        };
        // On failure the record stays stopped, so the start can be retried.
        self.mount_as(id.clone(), request).await
    }

    async fn replace_owned(
        &self,
        old: &PluginId,
        replacement: MountRequest,
    ) -> Result<(PluginId, PluginStatus), AdminError> {
        let _loop_change = self.loop_change(old)?;
        self.unlocked(old)?;
        let id = self.new_id(&replacement, true)?;
        let status = self
            .mount_as(id.clone(), replacement)
            .await
            .map_err(|error| match error {
                // A refused configuration mounted nothing.
                AdminError::Failed(reason) => failed(format!("{reason}; `{old}` was kept")),
                other => other,
            })?;
        if status != PluginStatus::Active {
            let _ = self.kernel.unmount(&id).await;
            self.registry.lock().remove(&id);
            self.registry.sync_guard();
            return Err(AdminError::ReplacementFailed {
                old: old.clone(),
                id,
                status: format!("{status:?}"),
            });
        }
        self.kernel.unmount(old).await.map_err(failed)?;
        self.registry.lock().remove(old);
        self.registry.sync_guard();
        Ok((id, status))
    }

    async fn set_feature_owned(&self, name: &str, enabled: bool) -> Result<(), AdminError> {
        let feature =
            crate::feature(name).ok_or_else(|| failed(format!("unknown feature `{name}`")))?;
        if !enabled {
            match feature.mount {
                Mount::Plugin { .. } | Mount::Process { .. } => {
                    for (id, _) in self.feature_instances(feature) {
                        // A stopped one is forgotten, a running one unmounted.
                        self.unmount_owned(&id).await?;
                    }
                }
                Mount::Replace { from, to } => {
                    for (id, _) in self.instances(to) {
                        let request = MountRequest {
                            kind: from.to_owned(),
                            ..MountRequest::default()
                        };
                        self.replace_owned(&id, request).await?;
                    }
                }
            }
            return Ok(());
        }
        let running = |kinds: &[&str]| {
            kinds
                .iter()
                .any(|kind| self.instances(kind).iter().any(|(_, stopped)| !stopped))
        };
        if !feature.needs_any.is_empty() && !running(feature.needs_any) {
            return Err(failed(format!(
                "feature `{name}` needs one of these plugins running: {}",
                feature.needs_any.join(", ")
            )));
        }
        if self
            .feature_instances(feature)
            .iter()
            .any(|(_, stopped)| !stopped)
        {
            return Ok(());
        }
        // The policy entries first, so the tools never run without them.
        for (id, stopped) in self.instances(POLICY_KINDS[0]) {
            if stopped {
                continue;
            }
            let Some(record) = self.registry.lock().get(&id).cloned() else {
                continue;
            };
            let mut config = match record.config {
                Value::Object(map) => map,
                _ => serde_json::Map::new(),
            };
            let mut changed = false;
            for (key, entries) in [("tools", feature.tools), ("decisions", feature.decisions)] {
                if entries.is_empty() {
                    continue;
                }
                let table = config
                    .entry(key)
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                if let Value::Object(table) = table {
                    for (pattern, value) in entries {
                        if !table.contains_key(*pattern) {
                            table.insert((*pattern).to_owned(), Value::from(*value));
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                let status = self.configure_owned(&id, Value::Object(config)).await?;
                if status != PluginStatus::Active {
                    return Err(failed(format!(
                        "the policy `{id}` did not restart ({status:?}); `{name}` stays off"
                    )));
                }
            }
        }
        let status = match feature.mount {
            Mount::Plugin { .. } | Mount::Process { .. } => {
                match self.feature_instances(feature).first() {
                    Some((id, _)) => self.start_owned(id).await?,
                    None => {
                        let request = MountRequest {
                            kind: feature_kind(feature).to_owned(),
                            ..MountRequest::default()
                        };
                        let request = if let Mount::Process { id, config } = feature.mount {
                            MountRequest {
                                id: Some(id.into()),
                                config: config(),
                                ..request
                            }
                        } else {
                            request
                        };
                        self.mount_owned(request).await?.1
                    }
                }
            }
            Mount::Replace { from, to } => {
                let Some((old, _)) = self.instances(from).into_iter().find(|(_, s)| !s) else {
                    return Err(failed(format!(
                        "feature `{name}` needs a running `{from}` to replace"
                    )));
                };
                let request = MountRequest {
                    kind: to.to_owned(),
                    ..MountRequest::default()
                };
                self.replace_owned(&old, request).await?.1
            }
        };
        if status != PluginStatus::Active {
            return Err(failed(format!(
                "`{}` did not start: {status:?}",
                feature_kind(feature)
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl PluginAdmin for Admin {
    async fn wait_for_boot(&self) -> bool {
        let Some(mut boot) = self.registry.boot.clone() else {
            return true;
        };
        boot.wait_for(|ready| *ready).await.is_ok()
    }

    fn kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = catalog().keys().map(|kind| (*kind).to_owned()).collect();
        kinds.push(PROCESS_PLUGIN.to_owned());
        kinds.push(WASM_PLUGIN.to_owned());
        kinds.sort();
        kinds
    }

    fn config_example(&self, kind: &str) -> Option<Value> {
        serde_json::from_str(config_example(kind)?).ok()
    }

    fn config_help(&self, kind: &str) -> Vec<ConfigKeyHelp> {
        config_help(kind)
            .iter()
            .map(|(key, help)| ConfigKeyHelp {
                key: (*key).to_owned(),
                help: (*help).to_owned(),
            })
            .collect()
    }

    fn instance(&self, id: &PluginId) -> Option<PluginInstance> {
        if *id == self.own {
            return Some(PluginInstance {
                kind: DISTRIBUTION_PLUGIN.to_owned(),
                config: Value::Null,
                locked: true,
                stopped: false,
            });
        }
        self.registry.lock().get(id).map(|record| PluginInstance {
            kind: record.kind.clone(),
            config: record.config.clone(),
            locked: false,
            stopped: record.stopped,
        })
    }

    async fn mount(&self, request: MountRequest) -> Result<(PluginId, PluginStatus), AdminError> {
        self.operation(move |admin| async move { admin.mount_owned(request).await })
            .await
    }

    async fn unmount(&self, id: &PluginId) -> Result<(), AdminError> {
        let id = id.to_owned();
        self.operation(move |admin| async move { admin.unmount_owned(&id).await })
            .await
    }

    async fn configure(&self, id: &PluginId, config: Value) -> Result<PluginStatus, AdminError> {
        let id = id.to_owned();
        self.operation(move |admin| async move { admin.configure_owned(&id, config).await })
            .await
    }

    async fn model_effort(&self, level: Option<&str>) -> Result<ModelEffort, AdminError> {
        let level = level.map(str::to_owned);
        self.operation(move |admin| async move { admin.model_effort_owned(level.as_deref()).await })
            .await
    }

    async fn restart(&self, id: &PluginId) -> Result<PluginStatus, AdminError> {
        let id = id.to_owned();
        self.operation(move |admin| async move { admin.restart_owned(&id).await })
            .await
    }

    async fn stop(&self, id: &PluginId) -> Result<(), AdminError> {
        let id = id.to_owned();
        self.operation(move |admin| async move { admin.stop_owned(&id).await })
            .await
    }

    async fn start(&self, id: &PluginId) -> Result<PluginStatus, AdminError> {
        let id = id.to_owned();
        self.operation(move |admin| async move { admin.start_owned(&id).await })
            .await
    }

    fn stopped(&self) -> Vec<PluginId> {
        self.registry
            .lock()
            .iter()
            .filter(|(_, record)| record.stopped)
            .map(|(id, _)| id.clone())
            .collect()
    }

    async fn replace(
        &self,
        old: &PluginId,
        replacement: MountRequest,
    ) -> Result<(PluginId, PluginStatus), AdminError> {
        let old = old.to_owned();
        self.operation(move |admin| async move { admin.replace_owned(&old, replacement).await })
            .await
    }

    async fn set_workspace(&self, root: &Path) -> Result<Workspace, AdminError> {
        self.kernel.check_lifecycle_context().map_err(failed)?;
        let canonical = tokio::fs::canonicalize(root)
            .await
            .map_err(|error| failed(format!("`{}`: {error}", root.display())))?;
        if !canonical.is_dir() {
            return Err(failed(format!("`{}` is not a directory", root.display())));
        }
        let consistent = self.workspace.clone().try_write_owned().map_err(|_| {
            failed("a turn or workspace switch is running; try again when it finishes")
        })?;
        let root = plain_path(canonical);
        self.operation(move |admin| async move { admin.switch_workspace(root, consistent).await })
            .await
    }

    fn features(&self) -> Vec<FeatureInfo> {
        FEATURES
            .iter()
            .map(|feature| FeatureInfo {
                name: feature.name.to_owned(),
                summary: feature.summary.to_owned(),
                enabled: self
                    .feature_instances(feature)
                    .iter()
                    .any(|(_, stopped)| !stopped),
            })
            .collect()
    }

    async fn set_feature(&self, name: &str, enabled: bool) -> Result<(), AdminError> {
        let name = name.to_owned();
        self.operation(move |admin| async move { admin.set_feature_owned(&name, enabled).await })
            .await
    }

    async fn persist(&self, change: ConfigChange) -> Result<PathBuf, AdminError> {
        let Some(file) = self.file.clone() else {
            return Err(failed(
                "rah started without a configuration file, so settings are not saved; \
                 `rah config init` writes one",
            ));
        };
        let writing = self.writing.clone();
        let home = self.data_home.clone();
        // File work off the async workers.
        tokio::task::spawn_blocking(move || {
            let _guard = writing.lock().unwrap_or_else(PoisonError::into_inner);
            crate::persist::persist(&file, &change, home.as_deref()).map(|()| file)
        })
        .await
        .map_err(failed)?
        .map_err(AdminError::Failed)
    }
}

/// A canonical path without Windows' verbatim `\\?\` prefix, which other
/// programs (Git among them) and people do not expect.
fn plain_path(path: PathBuf) -> PathBuf {
    let text = path.display().to_string();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn boot_waiters_observe_completion_or_abandonment_even_when_late() {
        for success in [true, false] {
            let kernel = rah_api::Kernel::new();
            let (registry, done) = Registry::booting();
            kernel
                .mount(
                    Arc::new(DistributionPlugin::new(Arc::new(registry))),
                    MountOptions::default(),
                )
                .await
                .unwrap();
            let admin = kernel.handle().get(ADMIN).unwrap();
            let mut waiting = admin.wait_for_boot();
            assert!(futures::poll!(&mut waiting).is_pending());
            if success {
                done.send_replace(true);
            }
            drop(done);
            assert_eq!(waiting.await, success);
            assert_eq!(admin.wait_for_boot().await, success);
            kernel.shutdown().await.unwrap();
        }
    }
}
