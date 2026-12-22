//! `frontend-web`: a loopback HTTP and WebSocket API with an embedded Web UI.
//!
//! The server listens on a loopback address only (default
//! `127.0.0.1:18765`; port `0` picks a free one, and a port already in use
//! falls back to the next free one) and announces
//! `http://<address>/#token=<secret>` with
//! [`FrontendListening`](rah_api::host::FrontendListening). Every `/api`
//! request needs that per-start token (`Authorization: Bearer <token>`, or
//! `?token=` for the WebSocket only), a `Host` naming this server, and, when
//! present, an `Origin` naming this server. The static UI needs no token; it
//! reads it from the URL fragment, which browsers never send.
//!
//! API:
//!
//! - `GET /api/info`: tools and whether a policy guards them.
//! - `GET /api/status`: the workspace root and the Git state of each of its
//!   repositories (through the `sandbox` service), the model and loop the
//!   next turn uses, and whether a policy guards tools. The workspace is
//!   null until a project is selected.
//! - `GET /api/workspace`: the workspace's name and folders (a multi-root
//!   workspace, as in VS Code); the active one is the `sandbox` service's
//!   root, where tools work. `PUT /api/workspace {root, folders, name}` makes
//!   `root` active (with an `admin` service, pointing the workspace plugins
//!   at it when it moves) and sets the folders and name (see [`workspace`]).
//!   `GET /api/fs/dirs?path=` lists a directory's subdirectories (names, and
//!   whether each is a Git repository) for the folder picker.
//! - With a `sandbox` service: `GET /api/files?folder=&path=` lists one
//!   directory of a workspace folder (the active one without `folder`) and
//!   `GET /api/files/content?folder=&path=` returns the start of one file.
//!   `PUT /api/files/content` saves an existing editable file if the original
//!   still matches. Paths are relative to the folder and cannot leave it.
//!   `GET /api/git/changes` (per
//!   repository: the root's and those in folders below it) and
//!   `/api/git/diff?repo=&path=` are read-only Git views of the workspace
//!   (`git` runs through the `sandbox` service). `GET /api/git/branches?repo=`
//!   lists one repository's branches and `POST /api/git/checkout {branch,
//!   repo}` switches to one of them (`git switch`; Git refuses when local
//!   changes are in the way). `repo` is the repository's folder, empty for
//!   the root.
//! - With an `admin` service: `GET|PUT /api/web-search {enabled}` turns
//!   web search on (the policy asks before `web.*`, then `tools-web-search`
//!   is mounted) or off, and keeps the choice in the configuration file as
//!   the `web-search` feature (see [`web_search`]). `PUT /api/settings/{slot}
//!   {id, kind, config}` saves the Settings forms (`model`, `assistant`,
//!   `tools`, `loop`), rolled back when the plugin does not start, and keeps
//!   them in the configuration file through the `admin` service's `persist`
//!   (ADR 0067; see [`settings`]). A reply says `remembered`, and why not in
//!   `remember_error`.
//! - `GET|PUT /api/preferences` reads or replaces the UI's stored preferences.
//!   `PATCH` replaces only the supplied top-level fields. Save a theme with
//!   `{theme: "midnight"}` or follow the system with `{theme: null}`.
//! - With an `admin` service: `GET /api/features` lists the distribution's
//!   features (`{name, summary, enabled}`) and `PUT /api/features/{name}
//!   {enabled}` turns one on or off now and keeps it in the configuration
//!   file (see [`features`]).
//! - `GET /api/layout`: `{layout: {left, right, right_open}, source,
//!   problems, panels}`, the panels of each column from the `ui-layout` service, else
//!   the standard layout, and every panel id a layout can place (ADR 0062;
//!   see [`layout`]). A plugin change that alters it reaches every window
//!   as `{type: "layout"}`.
//! - `GET /api/ui`, `GET /api/ui/{instance}/{view}` and `POST
//!   /api/ui/{instance}/{view}/actions/{action} {input, session}`: views
//!   other plugins contribute through `ui-views` (see [`views`]). A
//!   provider's `UiChanged` event reaches every window as `{type: "ui",
//!   instance, view}`.
//! - `GET /api/docs` (`[{id, title, path}]`) and `GET /api/docs/{id}` (the
//!   same with `markdown`): the documentation built into the binary, shown
//!   by the UI's Help (see [`docs`]).
//! - `GET /api/plugins`: plugin statuses, with kind and configuration when
//!   the distribution's `admin` service knows them.
//! - With an `admin` service: `GET /api/catalog` (`{kinds, examples, help}`,
//!   an example configuration and key help per kind), `POST /api/plugins
//!   {kind, id, config, bind}`, `DELETE /api/plugins/{id}`,
//!   `POST /api/plugins/{id}/restart`, `POST /api/plugins/{id}/stop` and
//!   `/start` (stopped plugins are listed with the state `stopped`),
//!   `PUT /api/plugins/{id}/config
//!   {config}` and `POST /api/plugins/{id}/replace {kind, id, config, bind}`
//!   (mounts the replacement, then unmounts `{id}` once it is active).
//!   Changes that succeed, except stop and start, are kept in the
//!   configuration file (see [`panel`]).
//! - With a `scheduler` service: `GET|POST /api/jobs {input, session,
//!   delay_secs, every_secs}` and `DELETE /api/jobs/{id}`.
//! - `GET /api/sessions/search?q=...`: case-insensitive title, metadata and
//!   user/assistant message search, up to 100 sessions (newest first), with
//!   `{id, seq, snippet}` for the first matching message.
//! - `GET|POST /api/sessions`, `GET|DELETE /api/sessions/{id}`,
//!   `POST /api/sessions/delete {ids}` (several at once, such as a folder of
//!   the session list: forks before the sessions they came from),
//!   `POST /api/sessions/{id}/fork {at}`, `PUT /api/sessions/{id}/title
//!   {title}` (`null` clears it) and `GET
//!   /api/sessions/{id}/export?format=md|json|trace` (a download; see
//!   [`rah_api::session::export`]).
//! - `GET /api/sessions/{id}/changes` (`{available, changes: [{tool, files,
//!   at_ms}]}`, newest first) and `POST /api/sessions/{id}/undo` take back the
//!   session's file changes through the `file-undo` service (ADR 0060; 404
//!   with nothing to undo, 409 when a file changed since). The session's next
//!   turn starts with a note telling the model.
//! - `GET /api/ws`: WebSocket. Client messages: `{type: "turn", session,
//!   input}`, `{type: "cancel"}`, `{type: "approval", id, approve, always,
//!   command}`.
//!   Server messages: `{type: "event", session, event}`, `approval_required`,
//!   `approval_resolved`, `model_settings_changed`, `{type: "theme", theme}`,
//!   `ui`, `error`.
//!
//! The plugin answers `tool.approval` through connected browsers: with none
//! connected it does not answer (a denial), and an unanswered request is
//! denied after `approval_timeout_secs` (300). An approval sent with
//! `always: true` also allows that tool for the rest of the session until the
//! process ends (ADR 0056); a tool that needs `execute` is not remembered
//! (`approval_required` carries `may_remember`). For `shell.exec`, the
//! notice also carries `command`, the exact `[program, args...]`, and an
//! approval sent with `command: true` adds it to the policy's `commands` and
//! keeps the policy like a saved Permissions form (ADR 0066).
//!
//! The loop and session services are resolved per request, so other plugins
//! can be swapped while the server runs. HTTP connections are served by
//! tasks of the HTTP library; WebSocket handlers end when this plugin's scope
//! is disposed.

mod access;
mod approvals;
mod docs;
mod features;
mod files;
mod git;
mod groups;
mod jobs;
mod layout;
mod manage;
mod panel;
mod session_search;
mod settings;
mod skills;
mod status;
mod undo;
mod views;
mod web_search;
mod workspace;
mod ws;

use std::{
    collections::HashSet,
    net::SocketAddr,
    str::FromStr,
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use rah_api::{
    CancellationToken, KernelHandle, Plugin, PluginError, PluginId, PluginManifest, PluginStatus,
    Scope, async_trait,
    hooks::ToolApproval,
    host::{FrontendListening, HostNotice},
    session::{SESSION, SessionError, SessionLog, export::ExportFormat},
    tools::ToolInvoker,
    ui::{MAX_PANEL_ID_BYTES, UiChanged, ViewSpec},
};
use rah_protocol::SessionId;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::approvals::Approvals;

const INDEX_HTML: &str = include_str!("../assets/index.html");
const APP_JS: &str = include_str!("../assets/app.js");
const GRAPH_JS: &str = include_str!("../assets/graph.js");
const APP_CSS: &str = include_str!("../assets/app.css");
const SETTINGS_JS: &str = include_str!("../assets/settings.js");
const HIGHLIGHT_JS: &str = include_str!("../assets/highlight.js");
const MARKDOWN_JS: &str = include_str!("../assets/markdown.js");
const LOGO_SVG: &str = include_str!("../assets/logo.svg");

/// The page title, with the version of this build (`RAH 0.45.0`).
const TITLE: &str = concat!("RAH ", env!("CARGO_PKG_VERSION"));

/// `index.html` with [`TITLE`] in its `<title>`; the page script reads it
/// from there.
static INDEX_PAGE: LazyLock<String> =
    LazyLock::new(|| INDEX_HTML.replace("<title>RAH</title>", &format!("<title>{TITLE}</title>")));

pub struct WebFrontendPlugin {
    manifest: PluginManifest,
}

impl WebFrontendPlugin {
    pub fn new(id: impl Into<PluginId>) -> Self {
        Self {
            manifest: PluginManifest::new(id, env!("CARGO_PKG_VERSION"))
                .optional(["loop", "session", "model"]),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    bind: Option<String>,
    approval_timeout_secs: Option<u64>,
    restore_workspace: Option<bool>,
}

pub(crate) struct Shared {
    /// This plugin's id, also its `storage` namespace.
    pub id: PluginId,
    pub kernel: KernelHandle,
    pub token: String,
    pub hosts: Vec<String>,
    pub approvals: Approvals,
    /// Cancelled when the plugin scope is disposed.
    pub stop: CancellationToken,
    pub spawner: rah_api::kernel::Spawner,
    /// Notices about changes that hold only until the next start, once per
    /// reason.
    pub notices: rah_api::host::NoticeOnce,
    /// Orders workspace switches and file saves across clients.
    pub workspace_switch: tokio::sync::Mutex<()>,
    /// Keep the read, merge, write and theme notification in order across windows.
    pub preference_writes: tokio::sync::Mutex<()>,
    /// The open project's folders. None until a session or folder is selected.
    pub folders: std::sync::Mutex<Option<workspace::Folders>>,
}

pub(crate) type AppState = Arc<Shared>;

/// Where the server listens without a `bind`.
const DEFAULT_BIND: &str = "127.0.0.1:18765";

/// How many ports after a busy one are tried before any free port.
const NEXT_PORTS: u16 = 10;

/// Listens on `requested`. When its port is already in use, the next
/// [`NEXT_PORTS`] ports on the same address are tried, then any free port:
/// the announced URL names the real address, so the port does not matter.
async fn listen(requested: SocketAddr) -> Result<tokio::net::TcpListener, String> {
    let busy = match tokio::net::TcpListener::bind(requested).await {
        Ok(listener) => return Ok(listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse && requested.port() != 0 => {
            error
        }
        Err(error) => return Err(format!("cannot listen on {requested}: {error}")),
    };
    let next = (1..=NEXT_PORTS).filter_map(|offset| requested.port().checked_add(offset));
    for port in next.chain(std::iter::once(0)) {
        if let Ok(listener) =
            tokio::net::TcpListener::bind(SocketAddr::new(requested.ip(), port)).await
        {
            return Ok(listener);
        }
    }
    Err(format!("cannot listen on {requested}: {busy}"))
}

#[async_trait]
impl Plugin for WebFrontendPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn check_config(&self, config: &serde_json::Value) -> Result<(), PluginError> {
        let config: Config = rah_api::config::parse(config)?;
        access::loopback(config.bind.as_deref().unwrap_or(DEFAULT_BIND))?;
        Ok(())
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let config: Config = rah_api::config::parse(scope.config())?;
        let requested = access::loopback(config.bind.as_deref().unwrap_or(DEFAULT_BIND))?;
        let listener = listen(requested).await?;
        let address = listener
            .local_addr()
            .map_err(|error| format!("cannot read the listening address: {error}"))?;
        let timeout = Duration::from_secs(config.approval_timeout_secs.unwrap_or(300).max(1));
        let spawner = scope.spawner();
        let shared = Arc::new(Shared {
            id: scope.id().clone(),
            kernel: scope.kernel(),
            token: access::new_token(),
            hosts: access::allowed_hosts(address),
            approvals: Approvals::new(timeout),
            stop: spawner.cancellation(),
            spawner,
            notices: rah_api::host::NoticeOnce::new(scope.kernel(), scope.id().clone()),
            workspace_switch: tokio::sync::Mutex::new(()),
            preference_writes: tokio::sync::Mutex::new(()),
            folders: std::sync::Mutex::new(None),
        });
        // What a plugin skips quietly but the user can act on (ADR 0057).
        let notices = shared.clone();
        scope.on::<HostNotice>(move |notice| {
            notices.approvals.notify(serde_json::json!({
                "type": "host_notice",
                "plugin": notice.plugin.to_string(),
                "message": notice.message,
            }));
        });
        // A view changed: windows showing it render it again (ADR 0062).
        let changes = shared.clone();
        scope.on::<UiChanged>(move |changed| {
            if changed.instance.len() <= MAX_PANEL_ID_BYTES && ViewSpec::valid_id(&changed.view) {
                changes.approvals.notify(serde_json::json!({
                    "type": "ui",
                    "instance": changed.instance,
                    "view": changed.view,
                }));
            }
        });
        // A plugin change that alters the layout reaches every window.
        layout::watch(scope, shared.clone());
        let asker = shared.clone();
        scope.hook_bail::<ToolApproval, _, _>(0, move |request| {
            let asker = asker.clone();
            async move { asker.approvals.ask(request).await }
        });
        let app = router(shared.clone());
        let stop = shared.stop.clone();
        let workspace = shared.clone();
        let started = scope.spawn(async move {
            if !settings::restore(&workspace).await {
                return;
            }
            workspace::open_last(&workspace, config.restore_workspace.unwrap_or(true)).await;
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await;
        });
        if !started {
            return Err("the plugin scope is already disposed".into());
        }
        if address != requested && requested.port() != 0 {
            shared.notices.emit(
                "port-in-use",
                &format!("{requested} is in use; the Web UI listens on {address} instead"),
            );
        }
        scope.kernel().emit(&FrontendListening {
            plugin: scope.id().clone(),
            url: format!("http://{address}/#token={}", shared.token),
        });
        Ok(())
    }
}

fn router(shared: AppState) -> Router {
    let api = Router::new()
        .route("/info", get(info))
        .route("/status", get(status::status))
        .route("/workspace", get(workspace::get).put(workspace::set))
        .route("/fs/dirs", get(workspace::list))
        .route("/files", get(files::list))
        .route(
            "/files/content",
            get(files::content)
                .put(files::save)
                .layer(axum::extract::DefaultBodyLimit::max(files::MAX_SAVE_BODY)),
        )
        .route("/git/changes", get(git::changes))
        .route("/git/diff", get(git::diff))
        .route("/git/branches", get(git::branches))
        .route("/git/checkout", post(git::checkout))
        .route("/jobs", get(jobs::list).post(jobs::submit))
        .route("/jobs/{id}", axum::routing::delete(jobs::cancel))
        .route("/web-search", get(web_search::get).put(web_search::set))
        .route("/features", get(features::list))
        .route("/skills", get(skills::list).post(skills::add))
        .route(
            "/skill-packages",
            get(skills::packages).post(skills::install),
        )
        .route("/skill-packages/preview", post(skills::preview))
        .route(
            "/skill-packages/{owner}/{repo}",
            axum::routing::delete(skills::remove_package),
        )
        .route("/skills/{name}", axum::routing::delete(skills::delete))
        .route("/features/{name}", put(features::set))
        .route(
            "/features/blender/{action}",
            post(features::blender_diagnostic),
        )
        .route("/settings/{slot}", put(settings::save))
        .route(
            "/model/effort",
            get(settings::model_effort).put(settings::set_model_effort),
        )
        .route(
            "/preferences",
            get(settings::preferences)
                .put(settings::set_preferences)
                .patch(settings::patch_preferences),
        )
        .route("/layout", get(layout::get))
        .route("/ui", get(views::list))
        .route("/ui/{instance}/{view}", get(views::render))
        .route("/ui/{instance}/{view}/actions/{action}", post(views::act))
        .route("/groups", get(groups::list))
        .route("/group", put(groups::set))
        .route("/catalog", get(manage::catalog))
        .route("/docs", get(docs::list))
        .route("/docs/{id}", get(docs::read))
        .route("/plugins", get(manage::list).post(manage::mount))
        .route("/plugins/{id}", axum::routing::delete(manage::unmount))
        .route("/plugins/{id}/restart", post(manage::restart))
        .route("/plugins/{id}/stop", post(manage::stop))
        .route("/plugins/{id}/start", post(manage::start))
        .route("/plugins/{id}/config", put(manage::configure))
        .route("/plugins/{id}/replace", post(manage::replace))
        .route("/sessions", get(list_sessions).post(create_session))
        .route("/sessions/search", get(session_search::search))
        .route("/sessions/delete", post(delete_sessions))
        .route("/sessions/{id}", get(read_session).delete(delete_session))
        .route("/sessions/{id}/fork", post(fork_session))
        .route("/sessions/{id}/title", put(rename_session))
        .route("/sessions/{id}/export", get(export_session))
        .route("/sessions/{id}/changes", get(undo::changes))
        .route("/sessions/{id}/undo", post(undo::undo))
        .route(SOCKET_ROUTE, get(ws::upgrade))
        .layer(middleware::from_fn_with_state(
            shared.clone(),
            require_token,
        ));
    Router::new()
        .route(
            "/",
            get(|| async { asset("text/html; charset=utf-8", INDEX_PAGE.as_str()) }),
        )
        .route(
            "/app.js",
            get(|| async { asset("text/javascript; charset=utf-8", APP_JS) }),
        )
        .route(
            "/graph.js",
            get(|| async { asset("text/javascript; charset=utf-8", GRAPH_JS) }),
        )
        .route(
            "/settings.js",
            get(|| async { asset("text/javascript; charset=utf-8", SETTINGS_JS) }),
        )
        .route(
            "/highlight.js",
            get(|| async { asset("text/javascript; charset=utf-8", HIGHLIGHT_JS) }),
        )
        .route(
            "/markdown.js",
            get(|| async { asset("text/javascript; charset=utf-8", MARKDOWN_JS) }),
        )
        .route(
            "/logo.svg",
            get(|| async { asset("image/svg+xml", LOGO_SVG) }),
        )
        .route(
            "/app.css",
            get(|| async { asset("text/css; charset=utf-8", APP_CSS) }),
        )
        .nest("/api", api)
        .layer(middleware::from_fn_with_state(shared.clone(), require_host))
        .with_state(shared)
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
        .into_response()
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

async fn require_host(State(shared): State<AppState>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    if !access::host_allowed(&shared.hosts, header_str(headers, header::HOST))
        || !access::origin_allowed(&shared.hosts, header_str(headers, header::ORIGIN))
    {
        return (StatusCode::FORBIDDEN, "forbidden host or origin").into_response();
    }
    next.run(request).await
}

/// The WebSocket route under `/api`.
const SOCKET_ROUTE: &str = "/ws";

async fn require_token(State(shared): State<AppState>, request: Request, next: Next) -> Response {
    let bearer = header_str(request.headers(), header::AUTHORIZATION)
        .and_then(|value| value.strip_prefix("Bearer "));
    // A browser cannot set headers on a WebSocket, so only that route also
    // takes the token from the query. Anywhere else a token in the URL is
    // refused: URLs end up in logs and histories. The path is relative to
    // `/api` here.
    let query = (request.uri().path() == SOCKET_ROUTE)
        .then(|| request.uri().query())
        .flatten()
        .and_then(|query| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix("token="))
        });
    match bearer.or(query) {
        Some(token) if access::token_matches(&shared.token, token) => next.run(request).await,
        _ => (StatusCode::UNAUTHORIZED, "a valid token is required").into_response(),
    }
}

/// An API error as `{error}` with a status code.
pub(crate) struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<SessionError> for ApiError {
    fn from(error: SessionError) -> Self {
        let status = match error {
            SessionError::NotFound(_) => StatusCode::NOT_FOUND,
            SessionError::InvalidFork { .. }
            | SessionError::ForkDepthLimit(_)
            | SessionError::InvalidTitle => StatusCode::BAD_REQUEST,
            SessionError::Busy(_) | SessionError::HasForks { .. } => StatusCode::CONFLICT,
            SessionError::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
            SessionError::Corrupt { .. } | SessionError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, error.to_string())
    }
}

pub(crate) type ApiResult = Result<Json<Value>, ApiError>;

fn sessions(shared: &Shared) -> Result<Arc<dyn SessionLog>, ApiError> {
    shared.kernel.get(SESSION).ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "no session service is mounted".into(),
        )
    })
}

pub(crate) fn session_id(id: &str) -> Result<SessionId, ApiError> {
    SessionId::from_str(id).map_err(|_| {
        ApiError(
            StatusCode::BAD_REQUEST,
            format!("`{id}` is not a session id"),
        )
    })
}

fn to_json(value: impl serde::Serialize) -> ApiResult {
    serde_json::to_value(value)
        .map(Json)
        .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

async fn info(State(shared): State<AppState>) -> ApiResult {
    let invoker = ToolInvoker::new(shared.kernel.clone());
    Ok(Json(json!({
        "guarded": invoker.is_guarded(),
        "tools": invoker.definitions(),
        "loop": shared.kernel.get(rah_api::agent_loop::LOOP).is_some(),
        "session": shared.kernel.get(SESSION).is_some(),
    })))
}

pub(crate) fn status_json(status: &PluginStatus) -> Value {
    let names = |items: &[String]| items.join(", ");
    match status {
        PluginStatus::Pending { missing } => json!({
            "state": "pending",
            "detail": names(&missing.iter().map(ToString::to_string).collect::<Vec<_>>()),
        }),
        PluginStatus::DependencyCycle { cycle } => json!({
            "state": "dependency_cycle",
            "detail": names(&cycle.iter().map(ToString::to_string).collect::<Vec<_>>()),
        }),
        PluginStatus::Failed { message } => json!({ "state": "failed", "detail": message }),
        other => json!({ "state": format!("{other:?}").to_lowercase(), "detail": "" }),
    }
}

async fn list_sessions(State(shared): State<AppState>) -> ApiResult {
    to_json(sessions(&shared)?.list().await?)
}

async fn create_session(State(shared): State<AppState>) -> ApiResult {
    to_json(sessions(&shared)?.create().await?)
}

async fn read_session(State(shared): State<AppState>, Path(id): Path<String>) -> ApiResult {
    to_json(sessions(&shared)?.read(&session_id(&id)?).await?)
}

#[derive(Deserialize)]
struct Fork {
    at: u64,
}

async fn fork_session(
    State(shared): State<AppState>,
    Path(id): Path<String>,
    Json(fork): Json<Fork>,
) -> ApiResult {
    to_json(sessions(&shared)?.fork(&session_id(&id)?, fork.at).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    title: Option<String>,
}

async fn rename_session(
    State(shared): State<AppState>,
    Path(id): Path<String>,
    Json(rename): Json<Rename>,
) -> ApiResult {
    to_json(
        sessions(&shared)?
            .rename(&session_id(&id)?, rename.title)
            .await?,
    )
}

async fn delete_session(State(shared): State<AppState>, Path(id): Path<String>) -> ApiResult {
    sessions(&shared)?.delete(&session_id(&id)?).await?;
    Ok(Json(json!({ "id": id, "deleted": true })))
}

/// The most sessions one `POST /api/sessions/delete` takes.
const MAX_DELETE: usize = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteMany {
    ids: Vec<String>,
}

/// `POST /api/sessions/delete {ids}`: deletes the sessions, each fork before
/// the session it was forked from, so a fork tree inside `ids` goes as a
/// whole. A session that still has forks outside `ids` is refused, as with
/// a single delete. Replies with what was deleted and what was not.
async fn delete_sessions(
    State(shared): State<AppState>,
    Json(request): Json<DeleteMany>,
) -> ApiResult {
    if request.ids.len() > MAX_DELETE {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!("at most {MAX_DELETE} sessions at once"),
        ));
    }
    let wanted: HashSet<SessionId> = request
        .ids
        .iter()
        .map(|id| session_id(id))
        .collect::<Result<_, _>>()?;
    let log = sessions(&shared)?;
    let infos = log.list().await?;
    let known: HashSet<&SessionId> = infos.iter().map(|info| &info.id).collect();
    let mut failed: Vec<Value> = wanted
        .iter()
        .filter(|id| !known.contains(id))
        .map(|id| json!({ "id": id, "error": SessionError::NotFound(id.clone()).to_string() }))
        .collect();
    let mut remaining: Vec<(SessionId, Option<SessionId>)> = infos
        .into_iter()
        .filter(|info| wanted.contains(&info.id))
        .map(|info| (info.id, info.parent.map(|parent| parent.session)))
        .collect();
    let mut deleted = Vec::new();
    // Each round deletes the sessions no remaining one was forked from.
    while !remaining.is_empty() {
        let parents: HashSet<SessionId> = remaining
            .iter()
            .filter_map(|(_, parent)| parent.clone())
            .collect();
        let (leaves, rest): (Vec<_>, Vec<_>) = remaining
            .into_iter()
            .partition(|(id, _)| !parents.contains(id));
        remaining = rest;
        if leaves.is_empty() {
            break;
        }
        for (id, _) in leaves {
            match log.delete(&id).await {
                Ok(()) => deleted.push(id),
                Err(error) => failed.push(json!({ "id": id, "error": error.to_string() })),
            }
        }
    }
    Ok(Json(json!({ "deleted": deleted, "failed": failed })))
}

#[derive(Deserialize)]
struct Export {
    format: Option<String>,
}

/// `GET /api/sessions/{id}/export?format=md|json|trace`, as a download.
async fn export_session(
    State(shared): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(export): axum::extract::Query<Export>,
) -> Result<Response, ApiError> {
    let id = session_id(&id)?;
    let log = sessions(&shared)?;
    let records = log.read(&id).await?;
    let info = log
        .list()
        .await?
        .into_iter()
        .find(|info| info.id == id)
        .ok_or_else(|| SessionError::NotFound(id.clone()))?;
    let format: ExportFormat = export
        .format
        .as_deref()
        .unwrap_or("md")
        .parse()
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, format!("{error}")))?;
    let body = format.render(&info, &records);
    // The file name uses only the session id, never the (untrusted) title.
    let disposition = format!(
        "attachment; filename=\"rah-session-{id}.{}\"",
        format.extension()
    );
    Ok((
        [
            (header::CONTENT_TYPE, format.content_type().to_owned()),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        body,
    )
        .into_response())
}

impl WebFrontendPlugin {
    /// An example configuration, mostly the defaults, for reference (the Web
    /// UI shows it in an empty configuration editor). It is never applied.
    pub const CONFIG_EXAMPLE: &str = r#"{
  "bind": "127.0.0.1:18765",
  "approval_timeout_secs": 300,
  "restore_workspace": true
}"#;
}

#[cfg(test)]
#[test]
fn the_config_example_is_a_valid_configuration() {
    let parsed: Result<Config, _> = serde_json::from_str(WebFrontendPlugin::CONFIG_EXAMPLE);
    assert!(parsed.is_ok(), "{:?}", parsed.err());
}

#[cfg(test)]
#[tokio::test]
async fn a_busy_port_falls_back_to_another_loopback_port() {
    let held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let busy = held.local_addr().unwrap();
    let listener = listen(busy).await.unwrap();
    let address = listener.local_addr().unwrap();
    assert_ne!(address, busy);
    assert_eq!(address.ip(), busy.ip());
}
