//! The workspace, and the folder browser the UI picks its folders with.
//!
//! Like a multi-root workspace in VS Code, a workspace is a list of folders
//! with an optional name. One folder is active: the `sandbox` service's root,
//! where tools work. The file browser shows every folder, and source control
//! reads the active folder through the sandbox (the others only show their
//! checked-out branch, read from Git's `HEAD` file). The folders are kept in
//! `storage` under the key `workspace`. The latest session selects the active
//! folder at startup unless a root was explicitly requested. Without either,
//! the workspace stays empty until the user opens a folder.
//!
//! `GET /api/workspace` describes the workspace. `PUT /api/workspace {root,
//! folders, name}` makes `root` the active folder (asking the distribution's
//! `admin` service to point the workspace plugins at it when it moves) and,
//! with `folders`, sets the workspace's folders and name. `GET
//! /api/fs/dirs?path=` lists the subdirectories of a host directory (names
//! only, never file contents) for the local user, who already holds the
//! access token.

use std::{
    path::{Path, PathBuf},
    sync::PoisonError,
};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use rah_api::{admin::ADMIN, sandbox::SANDBOX, session::SESSION, storage::STORAGE};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ApiError, ApiResult, AppState, Shared, git, status_json};

/// The most directories one listing returns.
const MAX_ENTRIES: usize = 1000;
/// The most folders one workspace holds, and its longest name.
pub(crate) const MAX_FOLDERS: usize = 32;
pub(crate) const MAX_NAME_CHARS: usize = 100;
/// The `storage` key of the workspace's folders.
const STORED: &str = "workspace";

/// The folders of the workspace, as plain canonical paths, and its name.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Folders {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub folders: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<String>,
}

impl Folders {
    fn contains(&self, path: &str) -> bool {
        self.folders.iter().any(|folder| same(folder, path))
    }
}

/// The workspace around the active root: the stored one when the root is one
/// of its folders, otherwise the root alone (no folders without a root).
pub(crate) fn effective(stored: &Folders, root: Option<&str>) -> Folders {
    match root {
        Some(root) if stored.contains(root) => stored.clone(),
        Some(root) => Folders {
            name: None,
            folders: vec![root.to_owned()],
            root: None,
        },
        None => Folders::default(),
    }
}

/// Whether two plain canonical paths name the same folder (ignoring case on
/// Windows, whose file systems usually do).
pub(crate) fn same(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The active folder: the `sandbox` service's root, canonical and plain.
pub(crate) async fn active_root(shared: &Shared) -> Option<String> {
    let root = shared.kernel.get(SANDBOX)?.root()?;
    let canonical = tokio::fs::canonicalize(&root).await.ok()?;
    Some(plain(&canonical))
}

/// The last set of folders can still describe a multi-root session project.
async fn stored(shared: &Shared) -> Folders {
    match shared.kernel.get(STORAGE) {
        Some(storage) => storage
            .get(shared.id.as_str(), STORED)
            .await
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Folders>(&bytes).ok())
            .unwrap_or_default(),
        None => Folders::default(),
    }
}

/// Match the session list's order. Unavailable projects and old sessions
/// without a folder cannot supply a root for file tools.
async fn latest_project(shared: &Shared) -> Option<String> {
    let mut sessions = shared.kernel.get(SESSION)?.list().await.ok()?;
    sessions.sort_by_key(|info| std::cmp::Reverse((info.updated.max(info.created), info.created)));
    let mut checked = std::collections::HashSet::new();
    for path in sessions.into_iter().filter_map(|info| info.workspace) {
        if Path::new(&path).is_absolute()
            && checked.insert(path.clone())
            && let Ok(root) = folder(&path).await
            && same(&root, &path)
        {
            return Some(root);
        }
    }
    None
}

/// Select the project before serving any file, Git or status requests.
pub(crate) async fn open_last(shared: &Shared, restore: bool) {
    let Some(active) = active_root(shared).await else {
        return;
    };
    let root = if restore {
        let Some(project) = latest_project(shared).await else {
            return;
        };
        if !same(&active, &project) {
            let Some(admin) = shared.kernel.get(ADMIN) else {
                return;
            };
            if let Err(error) = admin.set_workspace(Path::new(&project)).await {
                shared.notices.emit(
                    "restore-project",
                    &format!("Cannot reopen {project}: {error}"),
                );
                return;
            }
        }
        project
    } else {
        active
    };
    let saved = stored(shared).await;
    let mut next = effective(&saved, Some(&root));
    next.root = Some(root);
    *shared
        .folders
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(next);
}

pub(crate) fn selected(shared: &Shared) -> Option<Folders> {
    shared
        .folders
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// A sandbox may have a startup directory without a project being open.
pub(crate) async fn current(shared: &Shared) -> (Option<String>, Folders) {
    let Some(selected) = selected(shared) else {
        return (None, Folders::default());
    };
    let root = active_root(shared).await;
    let folders = effective(&selected, root.as_deref());
    (root, folders)
}

/// Keeps `folders` for this process and, with a `storage` service, for the
/// next start. Returns whether they were stored.
async fn remember(shared: &Shared, folders: &Folders) -> bool {
    *shared
        .folders
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(folders.clone());
    match (shared.kernel.get(STORAGE), serde_json::to_vec(folders)) {
        (Some(storage), Ok(bytes)) => storage
            .put(shared.id.as_str(), STORED, &bytes)
            .await
            .is_ok(),
        _ => false,
    }
}

/// `{name, root, folders: [{path, name, active, repos: [{path, branch}]}]}`.
/// `repos` are the folder's own repository (`path` empty) and those in its
/// folders below, with the branch from Git's `HEAD` file.
async fn describe(shared: &Shared) -> Value {
    let (root, workspace) = current(shared).await;
    let mut folders = Vec::new();
    for folder in &workspace.folders {
        let path = Path::new(folder);
        folders.push(json!({
            "path": folder,
            "name": path.file_name().map_or_else(|| folder.clone(), |name| name.to_string_lossy().into_owned()),
            "active": root.as_deref().is_some_and(|root| same(root, folder)),
            "repos": repo_heads(path).await,
        }));
    }
    json!({ "name": workspace.name, "root": root, "folders": folders })
}

/// The repositories of a folder with their checked-out branch, without
/// running Git.
async fn repo_heads(folder: &Path) -> Vec<Value> {
    let mut repos = Vec::new();
    if let Some(branch) = git::head_branch(folder).await {
        repos.push(json!({ "path": "", "branch": branch }));
    }
    for repo in git::nested_repos(folder).await {
        if let Some(branch) = git::head_branch(&folder.join(&repo)).await {
            repos.push(json!({ "path": repo, "branch": branch }));
        }
    }
    repos
}

/// `GET /api/workspace`.
pub(crate) async fn get(State(shared): State<AppState>) -> ApiResult {
    Ok(Json(describe(&shared).await))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetWorkspace {
    /// The folder to make active.
    root: String,
    /// The workspace's folders (`root` is added first when missing). Without
    /// them, `root` stays in the workspace when it is one of its folders;
    /// otherwise the workspace becomes `root` alone, without a name.
    #[serde(default)]
    folders: Option<Vec<String>>,
    /// The workspace's name, with `folders`.
    #[serde(default)]
    name: Option<String>,
}

/// `{root, plugins, workspace}`: the active root, the plugins restarted in
/// it (none when it did not move) and the workspace as `GET` describes it.
pub(crate) async fn set(
    State(shared): State<AppState>,
    Json(request): Json<SetWorkspace>,
) -> ApiResult {
    let (answer, result) = tokio::sync::oneshot::channel();
    let workspace = shared.clone();
    // Keep the root change and its storage write ordered even if the client disconnects.
    shared.spawner.spawn(async move {
        let _ = answer.send(set_owned(workspace, request).await);
    });
    result.await.map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "the frontend stopped".into(),
        )
    })?
}

async fn set_owned(shared: AppState, request: SetWorkspace) -> ApiResult {
    let root = request.root.trim();
    if root.is_empty() {
        return Err(bad_request("the folder is empty".into()));
    }
    let root = folder(root).await?;
    let _switch = shared.workspace_switch.lock().await;
    let active = active_root(&shared).await;
    let workspace = selected(&shared).unwrap_or_default();
    let mut next = match request.folders {
        Some(paths) => {
            if paths.len() > MAX_FOLDERS {
                return Err(bad_request(format!(
                    "a workspace holds at most {MAX_FOLDERS} folders"
                )));
            }
            let mut next = Folders {
                name: request
                    .name
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty()),
                folders: Vec::new(),
                root: None,
            };
            if next
                .name
                .as_ref()
                .is_some_and(|name| name.chars().count() > MAX_NAME_CHARS)
            {
                return Err(bad_request("the workspace name is too long".into()));
            }
            for path in paths {
                let path = folder(path.trim()).await?;
                if !next.contains(&path) {
                    next.folders.push(path);
                }
            }
            if !next.contains(&root) {
                next.folders.insert(0, root.clone());
            }
            if next.folders.len() > MAX_FOLDERS {
                return Err(bad_request(format!(
                    "a workspace holds at most {MAX_FOLDERS} folders"
                )));
            }
            next
        }
        None => effective(&workspace, Some(&root)),
    };
    let moved = !active.as_deref().is_some_and(|active| same(active, &root));
    let (root, plugins) = if moved {
        let admin = shared.kernel.get(ADMIN).ok_or_else(|| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "plugin management is not available (no `admin` service)".into(),
            )
        })?;
        let switched = admin.set_workspace(Path::new(&root)).await?;
        let plugins: Vec<Value> = switched
            .plugins
            .iter()
            .map(|(id, status)| {
                let mut entry = status_json(status);
                entry["id"] = json!(id.as_str());
                entry
            })
            .collect();
        (switched.root.display().to_string(), plugins)
    } else {
        (root, Vec::new())
    };
    // The distribution may spell the root differently (case on Windows).
    if let Some(entry) = next.folders.iter_mut().find(|folder| same(folder, &root)) {
        entry.clone_from(&root);
    }
    next.root = Some(root.clone());
    let remembered = remember(&shared, &next).await;
    Ok(Json(json!({
        "root": root,
        "plugins": plugins,
        "workspace": describe(&shared).await,
        "remembered": remembered,
    })))
}

/// An existing directory as a plain canonical path.
async fn folder(path: &str) -> Result<String, ApiError> {
    let canonical = tokio::fs::canonicalize(path)
        .await
        .map_err(|error| bad_request(format!("`{path}`: {error}")))?;
    if !canonical.is_dir() {
        return Err(bad_request(format!("`{path}` is not a directory")));
    }
    Ok(plain(&canonical))
}

/// The canonical path of a workspace folder that the file browser may read:
/// the active root without `folder`, otherwise one of the workspace's folders.
pub(crate) async fn readable_folder(
    shared: &Shared,
    folder: Option<&str>,
) -> Result<PathBuf, ApiError> {
    let unavailable = |message: String| ApiError(StatusCode::SERVICE_UNAVAILABLE, message);
    let (root, workspace) = current(shared).await;
    let wanted = match folder.map(str::trim) {
        Some(folder) if !folder.is_empty() => folder.to_owned(),
        _ => root.ok_or_else(|| unavailable("Open a project to browse files.".into()))?,
    };
    let canonical = tokio::fs::canonicalize(&wanted)
        .await
        .map_err(|error| unavailable(format!("the workspace folder `{wanted}`: {error}")))?;
    if !workspace.contains(&plain(&canonical)) {
        return Err(bad_request(format!(
            "`{wanted}` is not a folder of the workspace"
        )));
    }
    Ok(canonical)
}

fn bad_request(message: String) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message)
}

#[derive(Deserialize)]
pub(crate) struct ListDirs {
    path: Option<String>,
}

/// `{path, parent, dirs: [{name, path, git}], roots}`. Without `path`, the
/// current workspace root (or the process directory).
pub(crate) async fn list(
    State(shared): State<AppState>,
    Query(query): Query<ListDirs>,
) -> ApiResult {
    let requested = match query.path.as_deref().map(str::trim) {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => shared
            .kernel
            .get(SANDBOX)
            .and_then(|sandbox| sandbox.root())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    let path = tokio::fs::canonicalize(&requested).await.map_err(|error| {
        ApiError(
            StatusCode::BAD_REQUEST,
            format!("`{}`: {error}", requested.display()),
        )
    })?;
    let mut reader = tokio::fs::read_dir(&path).await.map_err(|error| {
        ApiError(
            StatusCode::BAD_REQUEST,
            format!("`{}`: {error}", requested.display()),
        )
    })?;
    let mut dirs = Vec::new();
    let mut truncated = false;
    while let Ok(Some(entry)) = reader.next_entry().await {
        let Ok(kind) = entry.file_type().await else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        if dirs.len() >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        let child = entry.path();
        let git = tokio::fs::try_exists(child.join(".git"))
            .await
            .unwrap_or(false);
        dirs.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "path": plain(&child),
            "git": git,
        }));
    }
    dirs.sort_by_key(|dir| dir["name"].as_str().unwrap_or_default().to_lowercase());
    let git = tokio::fs::try_exists(path.join(".git"))
        .await
        .unwrap_or(false);
    Ok(Json(json!({
        "path": plain(&path),
        "parent": path.parent().map(plain),
        "git": git,
        "dirs": dirs,
        "truncated": truncated,
        "roots": roots(),
    })))
}

/// A path for people: without Windows' verbatim `\\?\` prefix.
pub(crate) fn plain(path: &Path) -> String {
    let text = path.display().to_string();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => rest.to_owned(),
        _ => text,
    }
}

/// Where browsing can start: the drives on Windows, `/` elsewhere.
fn roots() -> Vec<String> {
    if cfg!(windows) {
        ('A'..='Z')
            .map(|letter| format!("{letter}:\\"))
            .filter(|drive| Path::new(drive).is_dir())
            .collect()
    } else {
        vec!["/".to_owned()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use rah_api::{
        CancellationToken, Kernel, MountOptions, Plugin, PluginError, PluginManifest, Scope,
        async_trait,
        host::NoticeOnce,
        sandbox::{ExecEnv, ExecError, ExecOutput, ProgramSpec},
        storage::{KvStore, MemoryStore, StorageError},
    };
    use tokio::sync::Notify;

    struct Root(PathBuf);

    #[async_trait]
    impl ExecEnv for Root {
        fn root(&self) -> Option<PathBuf> {
            Some(self.0.clone())
        }

        async fn run(&self, _: ProgramSpec, _: CancellationToken) -> Result<ExecOutput, ExecError> {
            Err(ExecError::InvalidSpec("test only provides a root".into()))
        }
    }

    #[derive(Default)]
    struct PausedStorage {
        memory: MemoryStore,
        entered: Notify,
        release: Notify,
        saved: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl KvStore for PausedStorage {
        async fn get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            self.memory.get(namespace, key).await
        }

        async fn put(&self, namespace: &str, key: &str, bytes: &[u8]) -> Result<(), StorageError> {
            let folders: Folders = serde_json::from_slice(bytes).unwrap();
            let name = folders.name.unwrap();
            if name == "first" {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.memory.put(namespace, key, bytes).await?;
            self.saved.lock().unwrap().push(name);
            Ok(())
        }

        async fn delete(&self, namespace: &str, key: &str) -> Result<bool, StorageError> {
            self.memory.delete(namespace, key).await
        }

        async fn list(&self, namespace: &str, prefix: &str) -> Result<Vec<String>, StorageError> {
            self.memory.list(namespace, prefix).await
        }
    }

    struct WorkspaceServices {
        manifest: PluginManifest,
        root: PathBuf,
        storage: Arc<PausedStorage>,
        spawner: Mutex<Option<rah_api::kernel::Spawner>>,
    }

    #[async_trait]
    impl Plugin for WorkspaceServices {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
            scope.provide(
                SANDBOX,
                Arc::new(Root(self.root.clone())) as Arc<dyn ExecEnv>,
            )?;
            scope.provide(STORAGE, self.storage.clone() as Arc<dyn KvStore>)?;
            *self.spawner.lock().unwrap() = Some(scope.spawner());
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_dropped_workspace_request_finishes_saving_before_the_next_update() {
        let root = std::env::current_dir().unwrap();
        let kernel = Kernel::new();
        let services = Arc::new(WorkspaceServices {
            manifest: PluginManifest::new("workspace-test", "1").provides(["sandbox", "storage"]),
            root: root.clone(),
            storage: Arc::new(PausedStorage::default()),
            spawner: Mutex::new(None),
        });
        kernel
            .mount(services.clone(), MountOptions::default())
            .await
            .unwrap();
        let spawner = services.spawner.lock().unwrap().take().unwrap();
        let id = services.manifest.id.clone();
        let shared = Arc::new(Shared {
            id: id.clone(),
            kernel: kernel.handle(),
            token: String::new(),
            hosts: Vec::new(),
            approvals: crate::Approvals::new(std::time::Duration::from_secs(1)),
            stop: spawner.cancellation(),
            spawner,
            notices: NoticeOnce::new(kernel.handle(), id.clone()),
            workspace_switch: tokio::sync::Mutex::new(()),
            preference_writes: tokio::sync::Mutex::new(()),
            folders: Mutex::new(None),
        });
        let update = |name: &str| {
            let root = root.display().to_string();
            set(
                State(shared.clone()),
                Json(SetWorkspace {
                    root: root.clone(),
                    folders: Some(vec![root]),
                    name: Some(name.into()),
                }),
            )
        };
        let mut first = Box::pin(update("first"));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                () = services.storage.entered.notified() => {},
                _ = &mut first => panic!("the request ended before storage was released"),
            }
            drop(first);
            assert!(shared.workspace_switch.try_lock().is_err());
            let mut second = Box::pin(update("second"));
            assert!(futures::poll!(&mut second).is_pending());
            services.storage.release.notify_one();
            assert!(second.await.is_ok());
        })
        .await
        .unwrap();
        assert_eq!(*services.storage.saved.lock().unwrap(), ["first", "second"]);
        let bytes = services
            .storage
            .get(id.as_str(), STORED)
            .await
            .unwrap()
            .unwrap();
        let saved: Folders = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(saved.name.as_deref(), Some("second"));
        assert_eq!(saved.folders, [saved.root.unwrap()]);
        kernel.shutdown().await.unwrap();
    }

    fn folders(name: Option<&str>, paths: &[&str]) -> Folders {
        Folders {
            name: name.map(str::to_owned),
            folders: paths.iter().map(|path| (*path).to_owned()).collect(),
            root: None,
        }
    }

    #[test]
    fn the_stored_workspace_applies_while_the_root_is_one_of_its_folders() {
        let stored = folders(Some("product"), &["/work/api", "/work/web"]);
        assert_eq!(effective(&stored, Some("/work/web")), stored);
        // `rah --root` named another folder: that folder alone.
        assert_eq!(
            effective(&stored, Some("/elsewhere")),
            folders(None, &["/elsewhere"])
        );
        assert_eq!(effective(&stored, None), Folders::default());
    }

    #[test]
    fn folders_compare_like_the_platform() {
        assert!(same("/work/api", "/work/api"));
        assert_eq!(same(r"D:\Work\API", r"d:\work\api"), cfg!(windows));
    }
}
