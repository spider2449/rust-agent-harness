//! The Web UI driven in a real headless browser over the Chrome DevTools
//! Protocol: the embedded HTML, JavaScript and CSS under the real
//! Content-Security-Policy, against an in-process `rah` with the mock model.
//!
//! The test runs only when `RAH_TEST_BROWSER` names a Chromium-based browser
//! (Chrome, Chromium or Edge); otherwise it is skipped. It needs no network
//! access: the browser loads only the loopback server.

mod common;

use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use common::{TempDir, from_file};
use futures::{SinkExt, StreamExt};
use rah_api::{Kernel, host::FrontendListening};
use rah_cli::{Distribution, boot};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_tungstenite::tungstenite::Message;

/// How long a page condition may take. Generous: the first run after a
/// build is much slower on Windows.
const TIMEOUT: Duration = Duration::from_secs(30);
/// How long a DevTools command may take. The first page load after a build
/// took over 20 seconds on Windows (likely a scan of the new test binary).
const REPLY_TIMEOUT: Duration = Duration::from_secs(90);

/// One browser test at a time: several headless browsers and kernels at once
/// slowed a fresh build's first run on Windows past the timeouts.
static ONE_BROWSER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A headless browser process with its own profile; killed on drop.
struct Browser {
    child: Child,
    port: u16,
    profile: TempDir,
}

impl Browser {
    fn launch(program: PathBuf, name: &str) -> Self {
        let profile = TempDir::new(&format!("{name}-profile"));
        let mut command = Command::new(program);
        command
            .arg("--headless=new")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.0.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-gpu",
                "--disable-extensions",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--window-size=1280,900",
            ]);
        // CI containers often lack the user namespaces Chrome's sandbox needs.
        // The browser only loads the loopback test server.
        if cfg!(target_os = "linux") {
            command.arg("--no-sandbox");
        }
        let child = command
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("RAH_TEST_BROWSER starts");
        // With port 0 the browser writes the chosen port to this file.
        let active = profile.0.join("DevToolsActivePort");
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let port = loop {
            if let Some(port) = std::fs::read_to_string(&active)
                .ok()
                .and_then(|text| text.lines().next()?.trim().parse().ok())
            {
                break port;
            }
            assert!(
                Instant::now() < deadline,
                "the browser never opened DevTools"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        Self {
            child,
            port,
            profile,
        }
    }

    /// Where downloads go: inside the temporary profile, never the user's
    /// download folder.
    fn downloads(&self) -> PathBuf {
        self.profile.0.join("downloads")
    }

    async fn page(&self) -> Page {
        let targets: Value = reqwest::get(format!("http://127.0.0.1:{}/json/list", self.port))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let url = targets
            .as_array()
            .unwrap()
            .iter()
            .find(|target| target["type"] == "page")
            .and_then(|target| target["webSocketDebuggerUrl"].as_str())
            .expect("the browser has a page")
            .to_owned();
        let socket = tokio_tungstenite::connect_async(url).await.unwrap().0;
        let mut page = Page {
            socket,
            next: 0,
            events: Vec::new(),
        };
        for domain in ["Page", "Runtime", "Log"] {
            page.call(&format!("{domain}.enable"), json!({})).await;
        }
        page.call(
            "Browser.setDownloadBehavior",
            json!({ "behavior": "allow", "downloadPath": self.downloads().display().to_string() }),
        )
        .await;
        page.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": HELPERS }),
        )
        .await;
        page
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One page target: commands in order, events kept for later checks.
struct Page {
    socket: Socket,
    next: u64,
    events: Vec<Value>,
}

impl Page {
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        let message = json!({ "id": id, "method": method, "params": params });
        self.socket
            .send(Message::Text(message.to_string().into()))
            .await
            .unwrap();
        loop {
            let message = tokio::time::timeout(REPLY_TIMEOUT, self.socket.next())
                .await
                .unwrap_or_else(|_| panic!("no reply to {method}; events: {:#?}", self.events))
                .expect("the DevTools connection stays open")
                .unwrap();
            let Message::Text(text) = message else {
                continue;
            };
            let message: Value = serde_json::from_str(&text).unwrap();
            if message["id"] == id {
                assert!(message["error"].is_null(), "{method}: {message}");
                return message["result"].clone();
            }
            if message["method"].is_string() {
                self.events.push(message);
            }
        }
    }

    /// Evaluates `expression` in the page (awaiting a promise) and returns
    /// its JSON value.
    async fn eval(&mut self, expression: &str) -> Value {
        let result = self
            .call(
                "Runtime.evaluate",
                json!({ "expression": expression, "awaitPromise": true, "returnByValue": true }),
            )
            .await;
        assert!(
            result["exceptionDetails"].is_null(),
            "`{expression}` threw: {}",
            result["exceptionDetails"]
        );
        result["result"]["value"].clone()
    }

    /// Polls `expression` until it is truthy; a throw counts as not yet.
    async fn wait(&mut self, what: &str, expression: &str) -> Value {
        let deadline = Instant::now() + TIMEOUT;
        let guarded =
            format!("(() => {{ try {{ return {expression}; }} catch {{ return null; }} }})()");
        loop {
            let value = self.eval(&guarded).await;
            if !matches!(value, Value::Null | Value::Bool(false))
                && value != json!(0)
                && value != json!("")
            {
                return value;
            }
            if Instant::now() >= deadline {
                let snapshot = self.eval(SNAPSHOT).await;
                let errors = self.errors();
                panic!("timed out waiting for {what}; page: {snapshot:#}; errors: {errors:#?}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Page.reload can return before navigation starts. The old document
    /// may already satisfy every assertion about the saved preferences.
    async fn reload(&mut self) {
        self.eval("window.beforeReload = true").await;
        self.call("Page.reload", json!({})).await;
        self.wait(
            "the new document to connect",
            "!window.beforeReload && connected()",
        )
        .await;
    }

    async fn send_message(&mut self, text: &str) {
        let text = serde_json::to_string(text).unwrap();
        self.eval(&format!(
            "byId('input').value = {text}; byId('send').click(); true"
        ))
        .await;
    }

    /// Saves a PNG of the page as `<name>.png` in `RAH_TEST_SCREENSHOT_DIR`,
    /// when it is set, for looking at the UI; otherwise does nothing.
    async fn screenshot(&mut self, name: &str) {
        let Some(dir) = std::env::var_os("RAH_TEST_SCREENSHOT_DIR") else {
            return;
        };
        let shot = self
            .call("Page.captureScreenshot", json!({ "format": "png" }))
            .await;
        let data = shot["data"].as_str().unwrap_or_default();
        let bytes = base64_decode(data);
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.png")), bytes).unwrap();
    }

    /// Page errors: uncaught exceptions, `console.error` and browser log
    /// errors such as CSP violations and failed loads.
    fn errors(&self) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|event| match event["method"].as_str() {
                Some("Runtime.exceptionThrown") => true,
                Some("Runtime.consoleAPICalled") => event["params"]["type"] == "error",
                Some("Log.entryAdded") => event["params"]["entry"]["level"] == "error",
                _ => false,
            })
            .collect()
    }
}

/// Page-side helpers, kept small: the test reads the DOM the way a user sees
/// it (visible elements and their text).
const HELPERS: &str = r#"
window.byId = (id) => document.getElementById(id);
window.shown = (node) => !!node && node.getClientRects().length > 0;
window.connected = () => !!byId('connection') && byId('connection').textContent === 'connected';
window.entries = () => [...document.querySelectorAll('#transcript .entry')];
window.transcript = () => entries().map((entry) => entry.textContent).join('\n');
window.rowOf = (id) => [...document.querySelectorAll('#plugins tr')]
  .find((row) => row.cells[0].firstChild.textContent === id);
window.rowAction = (id, label) => {
  rowOf(id).querySelector('button').click();
  [...byId('plugin-summary').querySelectorAll('button')]
    .find((button) => button.textContent === label).click();
  if (label === 'Configure' || label === 'Replace') {
    byId('editor-format').value = 'json';
    byId('editor-format').dispatchEvent(new Event('change'));
  }
};
window.approval = () => document.querySelector('#approvals .approval');
window.answer = (label) => [...approval().querySelectorAll('button')]
  .find((button) => button.textContent === label).click();
window.idle = () => !byId('send').disabled && !shown(byId('cancel')) && !shown(byId('live')) && !shown(byId('busy'));
window.sessionItems = () => [...document.querySelectorAll('#sessions li.session')];
window.folderItems = () => [...document.querySelectorAll('#sessions li.folder')];
window.treeButton = (path) => document.querySelector(`#tree button[data-path="${path}"]`);
window.changeButton = (path) => document.querySelector(`#git-body .changes button[data-path="${path}"]`);
window.treeNames = () => [...document.querySelectorAll('#tree button')].map((button) => button.dataset.path);
window.headTitle = () => byId('session-title').textContent;
window.metaAction = (label) => [...document.querySelectorAll('#transcript .meta button')]
  .filter((button) => button.dataset.action === label);
// Every notice the page shows, even one that is replaced right away.
window.notices = [];
// The last requests the page made, with their status or how long they have
// been pending, for the timeout report.
window.requests = [];
const pageFetch = window.fetch.bind(window);
window.fetch = (input, init) => {
  const request = { what: `${init?.method || 'GET'} ${String(input).split('?')[0]}`, start: Date.now() };
  requests.push(request);
  if (requests.length > 30) requests.shift();
  return pageFetch(input, init).then(
    (response) => { request.done = `${response.status} after ${Date.now() - request.start} ms`; return response; },
    (error) => { request.done = `${error} after ${Date.now() - request.start} ms`; throw error; },
  );
};
document.addEventListener('DOMContentLoaded', () => {
  new MutationObserver(() => {
    const text = byId('notice-text').textContent;
    if (text) notices.push(text);
  }).observe(byId('notice'), { childList: true, characterData: true, subtree: true });
});
"#;

/// What a timed-out wait reports about the page.
const SNAPSHOT: &str = r#"(async () => ({
  probe: await Promise.race([
    Promise.all([api('/plugins'), api('/info')]).then(([p, i]) => `plugins ${p.length}, tools ${i.tools.length}`, (e) => `error ${e.message}`),
    new Promise((resolve) => setTimeout(() => resolve('hung'), 3000)),
  ]),
  notices: window.notices,
  notice: document.getElementById('notice-text')?.textContent,
  connection: document.getElementById('connection')?.textContent,
  plugins: [...document.querySelectorAll('#plugins tr')].map((row) => [...row.cells].map((cell) => cell.textContent)),
  approvals: document.getElementById('approvals')?.textContent,
  live: document.getElementById('live')?.textContent,
  transcript: [...document.querySelectorAll('#transcript .entry')].map((entry) => entry.textContent),
  session: { current: state.current, running: state.running, starting: !!state.starting, workspace: state.workspace, title: document.getElementById('session-title')?.textContent },
  sessions: [...document.querySelectorAll('#sessions li.session')].map((item) => item.dataset.id + ' ' + item.textContent),
  requests: window.requests.map((r) => `${r.what}: ${r.done || `pending for ${Date.now() - r.start} ms`}`),
}))()"#;

struct Web {
    _kernel: Kernel,
    url: String,
    dir: TempDir,
}

#[derive(Clone)]
struct FooterStatus {
    manifest: rah_api::PluginManifest,
    state: Arc<Mutex<rah_api::ui::StatusState>>,
}

#[rah_api::async_trait]
impl rah_api::Plugin for FooterStatus {
    fn manifest(&self) -> &rah_api::PluginManifest {
        &self.manifest
    }

    async fn apply(&self, scope: &mut rah_api::Scope) -> Result<(), rah_api::PluginError> {
        let provider: Arc<dyn rah_api::ui::UiViews> = Arc::new(self.clone());
        scope.provide(rah_api::ui::UI_VIEWS, provider)?;
        Ok(())
    }
}

#[rah_api::async_trait]
impl rah_api::ui::UiViews for FooterStatus {
    fn views(&self) -> Vec<rah_api::ui::ViewSpec> {
        let mut spec = rah_api::ui::ViewSpec::new("status", "Graphify");
        spec.status_bar = true;
        vec![spec]
    }

    async fn render(
        &self,
        _: &str,
        _: &rah_api::ui::ViewContext,
    ) -> Result<rah_api::ui::View, rah_api::ui::UiError> {
        Ok(rah_api::ui::View {
            nodes: vec![
                rah_api::ui::Node::Text {
                    text: "Automatic graph indexing".into(),
                },
                rah_api::ui::Node::Status {
                    icon: rah_api::ui::StatusIcon::Graph,
                    state: *self.state.lock().unwrap(),
                    label: "Graphify 1/3".into(),
                    detail: "Graphify: indexing workspace".into(),
                },
            ],
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn footer_indicators_update_open_details_and_disappear_on_unmount() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-footer").await;
    let id = rah_api::PluginId::new("graph-status");
    let state = Arc::new(Mutex::new(rah_api::ui::StatusState::Busy));
    web._kernel
        .mount(
            Arc::new(FooterStatus {
                manifest: rah_api::PluginManifest::new(id.clone(), "0")
                    .provides([rah_api::ui::UI_VIEWS_SERVICE]),
                state: state.clone(),
            }),
            rah_api::MountOptions::default(),
        )
        .await
        .unwrap();
    let browser = Browser::launch(PathBuf::from(program), "web-browser-footer");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url":web.url})).await;
    page.wait("the page to connect", "connected()").await;
    page.wait(
        "busy footer indicator",
        "byId('status-plugins').querySelector('[data-state=busy] svg') !== null",
    )
    .await;
    assert_eq!(
        page.eval("byId('status-plugins').textContent").await,
        "Graphify 1/3"
    );
    for (value, expected) in [
        (rah_api::ui::StatusState::Ready, "ready"),
        (rah_api::ui::StatusState::Error, "error"),
    ] {
        *state.lock().unwrap() = value;
        web._kernel.handle().emit(&rah_api::ui::UiChanged {
            instance: "graph-status".into(),
            view: "status".into(),
        });
        page.wait(
            "pushed footer state",
            &format!("byId('status-plugins').querySelector('[data-state={expected}]') !== null"),
        )
        .await;
    }
    page.screenshot("graphify-status-bar").await;
    page.eval("byId('status-plugins').querySelector('button').click(); true")
        .await;
    page.wait(
        "Graphify details",
        "pluginPages.some(p => p.id === 'graph-status/status') && shown(byId('plugin-page')) && byId('plugin-page').textContent.includes('Automatic graph indexing')",
    )
    .await;
    // Both the details and footer still know the view when refresh begins.
    // Deliver their reads to the server only after the provider is gone.
    page.eval(
        r#"{
        const original = window.fetch;
        const gate = new Promise(resolve => { window.releaseReads = resolve; });
        window.pendingReads = [];
        window.fetch = (path, options) => {
            if (!String(path).startsWith('/api/ui/graph-status/status')) return original(path, options);
            const read = gate.then(() => original(path, options));
            pendingReads.push(read);
            return read;
        };
        refreshViews();
        window.fetch = original;
        true
    }"#,
    )
    .await;
    web._kernel.unmount(&id).await.unwrap();
    assert_eq!(
        page.eval("releaseReads(); Promise.all(pendingReads).then(rs => rs.length >= 2 && rs.every(r => r.ok))").await,
        true
    );
    page.wait(
        "removed footer indicator and details",
        "byId('status-plugins').hidden && !byId('status-plugins').children.length && byId('plugin-page').hidden",
    )
    .await;
    for (width, scale) in [(390, 100), (640, 100), (900, 100), (1440, 100), (900, 200)] {
        page.call(
            "Emulation.setDeviceMetricsOverride",
            json!({ "width": width, "height": 740, "deviceScaleFactor": 1, "mobile": false }),
        )
        .await;
        page.eval(&format!(
            "state.prefs.ui_scale = {scale}; applyUiScale(); true"
        ))
        .await;
        let fits = page.eval(r#"(() => {
            const bar = byId('status');
            const plugins = byId('status-plugins');
            plugins.hidden = false;
            plugins.replaceChildren();
            for (let i = 0; i < 4; i++) {
                const node = el('button', 'item link status-indicator');
                paintStatusIndicator({node, title: 'Long plugin name'}, {state: 'ready'});
                plugins.append(node);
            }
            statusItem('status-model', 'long-model-name-'.repeat(5), 'Model details');
            statusItem('status-effort', 'default', 'Reasoning effort', 'link');
            state.current = 'compact-footer';
            state.contextStatus = {context_window_tokens: 65536};
            state.usage.delete(state.current);
            addUsage(state.current, {input_tokens: 8192, output_tokens: 1234});
            renderUsage();
            return bar.scrollWidth <= bar.clientWidth && bar.getBoundingClientRect().right <= innerWidth
                && byId('context-usage').innerText.includes('12.5%')
                && byId('context-usage').title.includes('65,536')
                && [...bar.querySelectorAll('.item:not([hidden])')].every(item => {
                    const rect = item.getBoundingClientRect();
                    const hit = document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2);
                    return item.title && item.contains(hit)
                        && (item.id === 'status-usage' || item.querySelector('svg')?.getBoundingClientRect().width > 0);
                });
        })()"#).await;
        assert_eq!(fits, true, "footer at {width}px and {scale}%");
        page.screenshot(&format!("footer-{width}-{scale}")).await;
    }
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

async fn start(name: &str) -> Web {
    start_with(name, |_, _| {}).await
}

#[tokio::test(flavor = "multi_thread")]
async fn help_filters_topics_and_navigates_sections_at_both_widths() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-help").await;
    let browser = Browser::launch(PathBuf::from(program), "web-help");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait("the composer to become available", "!byId('send').disabled")
        .await;
    page.eval("byId('open-help').click(); true").await;
    page.wait(
        "the overview article and outline",
        "byId('help-article').querySelector('h1')?.textContent.includes('Rust Agent Harness') && byId('help-sections').childElementCount > 0",
    )
    .await;
    assert_eq!(
        page.eval("!byId('help-article').textContent.includes('<img src=')")
            .await,
        true
    );
    assert_eq!(
        page.eval("byId('help-sections').querySelector('button').click(); document.activeElement.textContent").await,
        "Quick start"
    );
    page.eval("[...byId('help-article').querySelectorAll('a')].find(a => a.textContent === 'CMD and PowerShell permissions').click(); true").await;
    page.wait(
        "the linked configuration section",
        "document.activeElement.matches('#help-article h3') && document.activeElement.textContent === 'CMD and PowerShell permissions'",
    )
    .await;
    assert_eq!(page.eval("byId('help-body').scrollTop > 0").await, true);
    page.screenshot("help-desktop").await;

    assert_eq!(
        page.eval("const filter = byId('help-search'); filter.value = 'mcp'; filter.dispatchEvent(new Event('input')); [...byId('help-nav').querySelectorAll('button:not([hidden])')].map(b => b.textContent)").await,
        json!(["MCP servers"])
    );
    assert_eq!(
        page.eval("filter.value = 'no such topic'; filter.dispatchEvent(new Event('input')); !byId('help-no-topics').hidden").await,
        true
    );

    page.call(
        "Emulation.setDeviceMetricsOverride",
        json!({ "width": 390, "height": 740, "deviceScaleFactor": 1, "mobile": false }),
    )
    .await;
    page.wait(
        "collapsed navigation on a narrow window",
        "!byId('help-topics').open && !byId('help-outline').open",
    )
    .await;
    page.eval("byId('help-close').click(); byId('open-help').click(); true")
        .await;
    assert_eq!(
        page.eval("filter.value === '' && !byId('help-topics').open")
            .await,
        true
    );
    assert_eq!(
        page.eval("byId('help-topics').querySelector('summary').click(); byId('help-nav').querySelector('[data-doc=commands]').click(); !byId('help-topics').open && document.activeElement.id === 'help-body'").await,
        true
    );
    assert_eq!(
        page.eval("byId('help-article').querySelectorAll('dt').length === SLASH_COMMANDS.length && byId('help-outline').hidden && byId('help-body').scrollWidth === byId('help-body').clientWidth").await,
        true
    );
    page.screenshot("help-narrow").await;
    page.eval("byId('help-close').click(); true").await;
    page.send_message("/help").await;
    page.wait(
        "slash Help opens the command reference",
        "byId('help-dialog').open && byId('help-article').querySelector('h1')?.textContent === 'Slash commands'",
    )
    .await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn lsp_status_coexists_with_graphify_and_opens_live_details() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-lsp-status").await;
    let id = rah_api::PluginId::new("lsp-diagnostics");
    web._kernel
        .mount(
            Arc::new(rah_plugin_lsp_diagnostics::LspDiagnosticsPlugin::new(
                id.clone(),
            )),
            rah_api::MountOptions::with_config(json!({
                "root": web.dir.workspace(), "defaults": false,
                "servers": { "missing-test-server": {
                    "command": [web.dir.workspace().join("missing-lsp.exe")], "extensions": [".rs"]
                }}
            })),
        )
        .await
        .unwrap();
    web._kernel
        .mount(
            Arc::new(FooterStatus {
                manifest: rah_api::PluginManifest::new("graph-status", "0")
                    .provides([rah_api::ui::UI_VIEWS_SERVICE]),
                state: Arc::new(Mutex::new(rah_api::ui::StatusState::Ready)),
            }),
            rah_api::MountOptions::default(),
        )
        .await
        .unwrap();
    let browser = Browser::launch(PathBuf::from(program), "web-lsp-status");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url": web.url})).await;
    page.wait("page connection", "connected()").await;
    let button =
        "byId('status-plugins').querySelector('[data-indicator=\"lsp-diagnostics/status\"]')";
    page.wait(
        "LSP and Graphify indicators",
        &format!(
            "byId('status-plugins').children.length === 2 && {button}?.textContent === 'LSP idle'"
        ),
    )
    .await;
    page.screenshot("lsp-status-idle").await;
    page.eval(&format!("{button}.click(); true")).await;
    page.wait("LSP detail page", "shown(byId('plugin-page')) && byId('plugin-page').textContent.includes('missing-test-server')").await;
    // Deliver a completed-write hook fixture; no model or live server required.
    std::fs::write(web.dir.workspace().join("example.rs"), "fn main() {}\n").unwrap();
    web._kernel
        .handle()
        .waterfall::<rah_api::hooks::ToolAfterInvoke>(rah_api::hooks::ToolCompletion {
            request: rah_api::hooks::ToolRequestContext {
                session: rah_protocol::SessionId::new(),
                call: rah_protocol::ToolCall {
                    id: rah_protocol::ToolCallId::new(),
                    name: rah_protocol::ToolName::new("repo.create-file"),
                    input: rah_protocol::ToolInput(json!({"path": "example.rs"})),
                },
                definition: rah_protocol::ToolDefinition {
                    name: rah_protocol::ToolName::new("repo.create-file"),
                    description: String::new(),
                    input_schema: json!({}),
                    permission: rah_protocol::PermissionLevel::Write,
                },
            },
            output: rah_protocol::ToolOutput {
                content: vec![],
                is_error: false,
            },
            effect: rah_protocol::ToolEffect::Completed,
        })
        .await
        .unwrap();
    page.wait(
        "pushed LSP failure",
        &format!("{button}?.dataset.state === 'error' && {button}.textContent === 'LSP failed'"),
    )
    .await;
    page.wait(
        "updated details",
        "byId('plugin-page').textContent.includes('Failed')",
    )
    .await;
    page.screenshot("lsp-status-failed").await;
    web._kernel.unmount(&id).await.unwrap();
    page.wait("LSP removed, Graphify retained", &format!("!{button} && byId('status-plugins').children.length === 1 && byId('status-plugins').textContent.includes('Graphify')")).await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn relationship_graph_supports_inspection_filter_zoom_pan_and_expansion() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-relationship-graph").await;
    let browser = Browser::launch(PathBuf::from(program), "web-relationship-graph");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url":web.url})).await;
    page.wait("the page to connect", "connected()").await;
    let data = json!({"type":"graph", "title":"Workspace relationships", "select_action":"expand",
        "vertices":[
            {"id":"a", "label":"ToolInvoker", "group":"rah-api", "detail":"crates/rah-api/src/tools.rs L1"},
            {"id":"b", "label":"Loop", "group":"loop-react", "detail":"plugins/loop-react/src/lib.rs L1"},
            {"id":"c", "label":"<img src=x onerror=alert(1)>", "group":"rah-api", "detail":"Untrusted source text"}],
        "edges":[{"source":"b", "target":"a", "label":"uses · EXTRACTED"},
            {"source":"a", "target":"c", "label":"calls · INFERRED"}]});
    page.eval(&format!(r#"(() => {{
      const graph = viewNode({{}}, {data});
      const panel = document.createElement('div'); panel.id = 'graph-test';
      panel.style.cssText = 'position:fixed;inset:20px;z-index:1200;background:white;padding:12px;overflow:auto';
      panel.append(graph); document.body.append(panel);
      return true;
    }})()"#)).await;
    page.wait(
        "graph vertices",
        "document.querySelectorAll('#graph-test .graph-vertex').length === 3",
    )
    .await;
    page.eval("document.querySelector('#graph-test .graph-vertex[data-node-id=a]').dispatchEvent(new MouseEvent('click')); true").await;
    assert!(page.eval("document.querySelector('#graph-test .graph-detail').textContent.includes('crates/rah-api/src/tools.rs')").await.as_bool().unwrap());
    assert!(
        page.eval(
            "document.querySelector('#graph-test .graph-detail').textContent.includes('INFERRED')"
        )
        .await
        .as_bool()
        .unwrap()
    );
    assert_eq!(
        page.eval("document.querySelectorAll('#graph-test img').length")
            .await,
        0
    );
    page.eval("[...document.querySelectorAll('#graph-test .graph-toolbar button')].find(b=>b.textContent==='Zoom in').click(); true")
        .await;
    assert!(page.eval("document.querySelector('#graph-test svg > g').getAttribute('transform').includes('scale(1.25)')").await.as_bool().unwrap());
    let rect = page.eval("(() => {const r=document.querySelector('#graph-test .graph-stage > svg').getBoundingClientRect(); return {x:r.x+20,y:r.y+20};})()").await;
    let x = rect["x"].as_f64().unwrap();
    let y = rect["y"].as_f64().unwrap();
    let before_pan = page
        .eval("document.querySelector('#graph-test svg > g').getAttribute('transform')")
        .await;
    page.call(
        "Input.dispatchMouseEvent",
        json!({"type":"mousePressed","x":x,"y":y,"button":"left","clickCount":1}),
    )
    .await;
    page.call(
        "Input.dispatchMouseEvent",
        json!({"type":"mouseMoved","x":x+40.0,"y":y+20.0,"button":"left","buttons":1}),
    )
    .await;
    page.call(
        "Input.dispatchMouseEvent",
        json!({"type":"mouseReleased","x":x+40.0,"y":y+20.0,"button":"left","clickCount":1}),
    )
    .await;
    assert_ne!(
        page.eval("document.querySelector('#graph-test svg > g').getAttribute('transform')")
            .await,
        before_pan
    );
    let drag_start = page
        .eval(
            r#"(() => {
      const root=document.querySelector('#graph-test');
      const vertex=root.querySelector('[data-node-id=b]');
      const rect=vertex.querySelector('circle').getBoundingClientRect();
      window.dragBefore={node:vertex.getAttribute('transform'),
        path:root.querySelector('.graph-edge > path').getAttribute('d'),
        pan:root.querySelector('svg > g').getAttribute('transform')};
      const target = new DOMPoint(100, 325).matrixTransform(vertex.parentNode.getScreenCTM());
      return {x:rect.x+rect.width/2,y:rect.y+rect.height/2,targetX:target.x,targetY:target.y};
    })()"#,
        )
        .await;
    let dx = drag_start["x"].as_f64().unwrap();
    let dy = drag_start["y"].as_f64().unwrap();
    let target_x = drag_start["targetX"].as_f64().unwrap();
    let target_y = drag_start["targetY"].as_f64().unwrap();
    page.call(
        "Input.dispatchMouseEvent",
        json!({"type":"mousePressed","x":dx,"y":dy,"button":"left","clickCount":1}),
    )
    .await;
    page.call(
        "Input.dispatchMouseEvent",
        json!({"type":"mouseMoved","x":target_x,"y":target_y,"button":"left","buttons":1}),
    )
    .await;
    page.call(
        "Input.dispatchMouseEvent",
        json!({"type":"mouseReleased","x":target_x,"y":target_y,"button":"left","clickCount":1}),
    )
    .await;
    assert_eq!(page.eval(r#"(() => {
      const root=document.querySelector('#graph-test'), vertex=root.querySelector('[data-node-id=b]');
      const moved=vertex.getAttribute('transform');
      const changed=Math.abs(vertex.transform.baseVal.getItem(0).matrix.e-100)<3
        && moved!==dragBefore.node && root.querySelector('.graph-edge > path').getAttribute('d')!==dragBefore.path
        && root.querySelector('svg > g').getAttribute('transform')===dragBefore.pan
        && root.querySelector('[data-node-id=a]').classList.contains('graph-selected');
      vertex.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true}));
      const retained=vertex.getAttribute('transform')===moved;
      [...root.querySelectorAll('button')].find(b=>b.textContent==='Reset positions').click();
      const reset=vertex.getAttribute('transform')!==moved;
      root.querySelector('[data-node-id=a]').dispatchEvent(new MouseEvent('click'));
      return changed && retained && reset && !root.querySelector('.graph-dragging');
    })()"#).await, true);
    page.screenshot("graphify-node-drag").await;
    for event_type in ["mousePressed", "mouseReleased"] {
        page.call(
            "Input.dispatchMouseEvent",
            json!({"type":event_type,"x":x,"y":y,"button":"left","clickCount":1}),
        )
        .await;
    }
    assert_eq!(
        page.eval(
            r#"(() => {
      const root = document.querySelector('#graph-test');
      return !root.querySelector('.graph-selected, .graph-dim, .graph-connected')
        && root.querySelector('.graph-node-list').selectedIndex === -1
        && root.querySelector('.graph-detail').textContent.startsWith('Select a node');
    })()"#
        )
        .await,
        true
    );
    page.eval("document.querySelector('#graph-test .graph-legend input').click(); true")
        .await;
    assert_eq!(
        page.eval("document.querySelectorAll('#graph-test .graph-vertex.graph-hidden').length")
            .await,
        1
    );
    page.eval("document.querySelector('#graph-test input[type=search]').value='ToolInvoker'; document.querySelector('#graph-test input[type=search]').dispatchEvent(new Event('input')); true").await;
    assert_eq!(
        page.eval("document.querySelector('#graph-test .graph-node-list').options.length")
            .await,
        1
    );
    page.eval("[...document.querySelectorAll('#graph-test button')].find(b=>b.textContent==='Expand view').click(); true").await;
    page.screenshot("graphify-relationship-view").await;
    page.eval("document.querySelector('#graph-test .relationship-graph').dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true})); true").await;
    assert_eq!(page.eval("document.querySelector('#graph-test .relationship-graph').classList.contains('graph-expanded')").await, false);
    // The generic component invokes expansion only on an explicit click.
    page.eval(&format!(r#"(() => {{ const root=document.querySelector('#graph-test'); root.replaceChildren(RelationshipGraph.render({data}, (action,input) => window.graphAction={{action,input}})); root.querySelector('.graph-vertex').dispatchEvent(new MouseEvent('click')); return true; }})()"#)).await;
    page.eval("[...document.querySelectorAll('#graph-test button')].find(b=>b.textContent==='Explore connections').click(); true").await;
    assert_eq!(
        page.eval("window.graphAction").await,
        json!({"action":"expand","input":{"node":"a"}})
    );
    // Single, reciprocal, parallel, self, symmetric, unknown and coincident routes.
    assert_eq!(page.eval(r#"(() => {
      const vertices = [{id:'a',label:'A '+ 'long '.repeat(20),group:'one',detail:'Definition: a.rs L1'},
        {id:'b',label:'B',group:'two',detail:'Definition: b.rs L2'}];
      const edge = (source,target,relation,direction='directed') => ({source,target,label:relation,
        metadata:{relation, direction, provenance:'INFERRED', sentence:`${source} ${relation} ${target}`, detail:'Edge evidence unavailable'}});
      const edges=[edge('a','b','calls'),edge('b','a','calls'),edge('a','b','imports'),edge('a','a','calls'),
        edge('a','b','similar','symmetric'),edge('a','b','unknown','unverified')];
      const root=document.querySelector('#graph-test');
      const payload={type:'graph',vertices,edges};
      root.replaceChildren(RelationshipGraph.render(payload,()=>{}),RelationshipGraph.render(payload,()=>{}));
      root.replaceChildren(...viewNodes({body:root},[payload,payload]));
      if(root.querySelectorAll('.relationship-graph').length!==2) return false;
      const ids=[...root.querySelectorAll('marker')].map(n=>n.id);
      const paths=[...root.querySelector('.relationship-graph').querySelectorAll('.graph-edge > path:not(.graph-edge-hit)')];
      root.querySelector('.graph-edge').dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true}));
      const a={x:100,y:100,degree:4}, b={x:100,y:100,degree:4};
      const overlap=RelationshipGraph.routes([{source:'x',target:'y',a,b}]);
      return ids.length===new Set(ids).size && new Set(paths.map(p=>p.getAttribute('d'))).size===6
        && !paths[4].hasAttribute('marker-end') && paths[5].getAttribute('marker-end').includes('unverified')
        && root.querySelector('.graph-detail').textContent.includes('Edge evidence unavailable')
        && [...overlap.values()].every(p=>!p.d.includes('NaN'));
    })()"#).await, true);
    assert_eq!(page.eval(r#"(() => {
      const root=document.querySelector('#graph-test .relationship-graph');
      root.querySelector('[data-node-id=a]').dispatchEvent(new MouseEvent('click'));
      const selects=root.querySelectorAll('.graph-controls > label > select');
      selects[0].value='incoming'; selects[0].dispatchEvent(new Event('change'));
      const incoming=[...root.querySelectorAll('.graph-edge:not(.graph-hidden)')].map(e=>e.getAttribute('aria-label'));
      const text=root.querySelector('.graph-detail').textContent;
      selects[0].value='all'; selects[0].dispatchEvent(new Event('change'));
      root.querySelector('[data-node-id=b]').dispatchEvent(new MouseEvent('click'));
      [...root.querySelectorAll('button')].find(b=>b.textContent==='Back selection').click();
      return incoming.length===2 && incoming.every(t=>t.endsWith(' a')) && text.includes('Incoming:') && text.includes('Outgoing:')
        && text.includes('rendered subset') && root.querySelector('[data-node-id=a]').classList.contains('graph-selected');
    })()"#).await, true);
    page.screenshot("graphify-directed-shapes").await;
    assert_eq!(page.eval(r#"(() => {
      const vertices=Array.from({length:250},(_,i)=>({id:String(i),label:'Node '+i,group:String(i%8),detail:'<img src=x>'}));
      const edges=Array.from({length:750},(_,i)=>({source:String(i%250),target:String((i*7+1)%250),label:'relation '+i}));
      document.querySelector('#graph-test').replaceChildren(RelationshipGraph.render({vertices,edges},()=>{}));
      return document.querySelectorAll('#graph-test .graph-edge').length===750 && !document.querySelector('#graph-test img');
    })()"#).await, true);
    page.screenshot("graphify-directed-maximum").await;
    if let Some(file) = std::env::var_os("RAH_TEST_GRAPH_PREVIEW") {
        let preview: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        page.eval(&format!(
            "document.querySelector('#graph-test').replaceChildren(viewNode({{}}, {preview})); true"
        ))
        .await;
        page.eval("[...document.querySelectorAll('#graph-test button')].find(b=>b.textContent==='Expand view').click(); true").await;
        page.screenshot("graphify-workspace-relations").await;
    }
    assert!(page.errors().is_empty(), "{:?}", page.errors());
}

/// Like [`start`]; `adjust` changes the distribution first (it gets the
/// test's directory too).
async fn start_with(name: &str, adjust: impl FnOnce(&mut Distribution, &TempDir)) -> Web {
    let dir = TempDir::new(name);
    // The ordinary browser fixtures supply a project explicitly, like --root.
    start_in(dir, |distribution, dir| {
        distribution.set_config("frontend-web", "restore_workspace", json!(false));
        adjust(distribution, dir);
    })
    .await
}

async fn start_in(dir: TempDir, adjust: impl FnOnce(&mut Distribution, &TempDir)) -> Web {
    // A configuration file, so settings saved in the page are kept (ADR 0067).
    let mut distribution = from_file(&dir);
    distribution.plugin.push(
        Distribution::parse(
            r#"
[[plugin]]
use = "frontend-web"
config = { bind = "127.0.0.1:0" }
"#,
        )
        .unwrap()
        .plugin
        .remove(0),
    );
    adjust(&mut distribution, &dir);
    let kernel = Kernel::new();
    let url = Arc::new(Mutex::new(None));
    let seen = url.clone();
    let _subscription = kernel
        .handle()
        .subscribe(move |listening: &FrontendListening| {
            *seen.lock().unwrap() = Some(listening.url.clone());
        });
    boot(&kernel, &distribution).await.unwrap();
    let url = url
        .lock()
        .unwrap()
        .clone()
        .expect("frontend-web announced its URL");
    Web {
        _kernel: kernel,
        url,
        dir,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugins_share_a_settings_workspace_and_preserve_configuration_values() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start_with("web-plugin-settings", |distribution, _| {
        distribution.set_config("model-mock", "label", json!("Before"));
    })
    .await;
    let browser = Browser::launch(PathBuf::from(program), "web-plugin-settings");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("openSettings('plugins'); true").await;
    page.wait(
        "the shared workspace",
        "byId('settings-body').contains(byId('plugin-workspace')) && !!rowOf('model-mock')",
    )
    .await;
    page.eval("rowOf('model-mock').querySelector('button').click(); true")
        .await;
    assert_eq!(page.eval("byId('editor-format').value").await, "fields");
    page.screenshot("unified-plugin-fields").await;
    page.eval(
        "window.format = (value) => { byId('editor-format').value = value; byId('editor-format').dispatchEvent(new Event('change')); }; \
         window.configField = (key) => [...document.querySelectorAll('#editor-fields [data-config-key]')].find((input) => input.dataset.configKey === key); \
         window.editField = (key, value) => { const input = configField(key); input.value = value; input.dispatchEvent(new Event('input', { bubbles: true })); }; true",
    ).await;

    // Round trips preserve unknown keys, nested data, false, zero, null, empty
    // strings and prototype-like keys. Only the edited setting changes.
    page.eval(
        "format('json'); byId('editor-config').value = '{\"label\":\"Before\",\"unknown\":{\"nested\":[1,false,null]},\"off\":false,\"zero\":0,\"empty\":\"\",\"nil\":null,\"__proto__\":{\"safe\":true}}'; \
         window.originalConfig = JSON.parse(byId('editor-config').value); format('fields'); editField('label', 'After'); format('json'); true",
    ).await;
    assert_eq!(
        page.eval("JSON.stringify(JSON.parse(byId('editor-config').value)) === JSON.stringify({ ...originalConfig, label: 'After' })").await,
        true
    );
    // Unset values stay absent; the example never becomes a value by rendering.
    page.eval("byId('editor-config').value = '{}'; format('fields'); true")
        .await;
    assert_eq!(page.eval("configField('label').disabled").await, true);
    assert_eq!(page.eval("byId('editor-config').value").await, "{}");
    page.eval(
        "document.querySelector('#editor-fields input[aria-label=\"Set label\"]').click(); editField('label', 'After'); byId('editor-save').click(); true",
    ).await;
    page.wait(
        "the field save",
        "byId('plugin-message').textContent.includes('configuration saved') && byId('editor').hidden",
    ).await;
    assert_eq!(
        page.eval("api('/plugins').then((plugins) => plugins.find((plugin) => plugin.id === 'model-mock').config.label)").await,
        "After"
    );
    page.eval("rowOf('model-mock').querySelector('button').click(); format('json'); byId('editor-config').value = '{ invalid'; format('fields'); true").await;
    assert_eq!(page.eval("byId('editor-format').value").await, "json");
    assert_eq!(
        page.eval("byId('plugin-message').classList.contains('bad')")
            .await,
        true
    );
    page.eval("byId('editor-config').value = 'false'; format('fields'); true")
        .await;
    assert_eq!(page.eval("byId('editor-format').value").await, "json");
    assert_eq!(page.eval("byId('editor-config').value").await, "false");
    // Server validation is shown locally and keeps both the old config and draft.
    page.eval("byId('editor-config').value = '{\"label\":123}'; byId('editor-save').click(); true")
        .await;
    page.wait("the refused configuration", "byId('plugin-message').classList.contains('bad') && byId('plugin-message').textContent.includes('string')").await;
    assert_eq!(
        page.eval("shown(byId('editor')) && byId('editor-config').value === '{\"label\":123}'")
            .await,
        true
    );
    assert_eq!(page.eval("api('/plugins').then((plugins) => plugins.find((plugin) => plugin.id === 'model-mock').config.label)").await, "After");

    page.eval("byId('plugin-search').value = 'model-mock'; byId('plugin-search').dispatchEvent(new Event('input')); true").await;
    assert_eq!(
        page.eval("rowOf('policy-authority').hidden && !rowOf('model-mock').hidden")
            .await,
        true
    );
    page.screenshot("unified-plugin-settings").await;
    page.call(
        "Emulation.setDeviceMetricsOverride",
        json!({ "width": 390, "height": 844, "deviceScaleFactor": 1, "mobile": false }),
    )
    .await;
    assert_eq!(
        page.eval("document.documentElement.scrollWidth <= innerWidth")
            .await,
        true
    );
    page.screenshot("unified-plugin-settings-mobile").await;
    // Escape/close puts the one workspace back in its layout panel.
    page.eval("byId('settings-dialog').close(); true").await;
    page.wait(
        "the restored workspace",
        "byId('plugins-panel').contains(byId('plugin-workspace'))",
    )
    .await;
    // The fallback remains usable when a layout omits the Plugins panel.
    page.eval("layout.right = layout.right.filter((id) => id !== 'plugins'); layout.left = layout.left.filter((id) => id !== 'plugins'); showPlugins(); true").await;
    page.wait(
        "settings without a Plugins panel",
        "byId('settings-dialog').open && byId('settings-body').contains(byId('plugin-workspace'))",
    )
    .await;
    let exceptions: Vec<_> = page
        .errors()
        .into_iter()
        .filter(|event| event["method"] == "Runtime.exceptionThrown")
        .collect();
    assert!(exceptions.is_empty(), "page exceptions: {exceptions:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn example_personal_plugins_import_enable_configure_and_run_in_the_workspace() {
    use rah_api::tools::{Invocation, ToolInvoker};
    use rah_protocol::{ToolCall, ToolCallId, ToolInput, ToolName};

    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-personal-examples").await;
    let examples =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/personal-plugins");
    let bundle = web.dir.0.join("examples.json");
    let built = Command::new("node")
        .arg(examples.join("bundle.mjs"))
        .arg(&bundle)
        .output()
        .expect("Node.js builds the example bundle");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let browser = Browser::launch(PathBuf::from(program), "web-personal-examples");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("openSettings('plugins'); true").await;
    page.wait("My plugins in the shared workspace", "[...byId('plugin-pages').querySelectorAll('button')].some((button) => button.textContent === 'My plugins')").await;
    page.eval(
        "window.pickPluginPage = (title) => [...byId('plugin-pages').querySelectorAll('button')].find((button) => button.textContent === title).click(); \
         window.pluginPageButton = (label) => [...byId('plugin-page').querySelectorAll('button')].find((button) => button.textContent === label); \
         pickPluginPage('My plugins'); true",
    ).await;
    page.wait(
        "the compact personal library",
        "!!pluginPageButton('Import')",
    )
    .await;
    assert_eq!(
        page.eval("byId('plugin-page').querySelectorAll('form').length")
            .await,
        0
    );
    page.eval("pluginPageButton('Import').click(); true").await;
    page.wait(
        "the import form",
        "!!byId('plugin-page').querySelector('input[name=file]')",
    )
    .await;
    let file = serde_json::to_string(&bundle.display().to_string()).unwrap();
    page.eval(&format!("byId('plugin-page').querySelector('input[name=file]').value = {file}; pluginPageButton('Import').click(); true")).await;
    page.wait("the imported plugins", "!!pluginPageButton('text-lab') && !!pluginPageButton('scratch-note') && !!pluginPageButton('tally-board')").await;
    assert_eq!(
        page.eval("byId('plugin-page').querySelectorAll('.view-row-select').length === 3 && byId('plugin-page').querySelectorAll('form').length === 0 && !byId('plugin-page').textContent.includes('Manage:')").await,
        true
    );
    page.screenshot("compact-personal-library").await;
    page.eval("pluginPageButton('Backups & export').click(); true")
        .await;
    page.wait(
        "the separate transfer page",
        "!!pluginPageButton('Export') && !!pluginPageButton('Back to the list')",
    )
    .await;
    page.eval("pluginPageButton('Back to the list').click(); true")
        .await;
    page.wait(
        "the compact library again",
        "!!pluginPageButton('text-lab')",
    )
    .await;
    page.eval("byId('settings-dialog').close(); showPanel('plugin-builder/plugins'); true")
        .await;
    page.wait("the compact sidebar library", "views.get('plugin-builder/plugins').body.querySelectorAll('.view-row-select').length === 3 && views.get('plugin-builder/plugins').body.querySelectorAll('form').length === 0").await;
    page.screenshot("compact-my-plugins-sidebar").await;
    page.eval("openSettings('plugins'); true").await;
    page.wait(
        "the reopened workspace",
        "byId('settings-body').contains(byId('plugin-workspace'))",
    )
    .await;
    assert_eq!(
        page.eval("!rowOf('text-lab') && !rowOf('scratch-note') && !rowOf('tally-board')")
            .await,
        true,
        "Import never mounts a plugin"
    );
    for name in ["text-lab", "scratch-note", "tally-board"] {
        page.eval(&format!("pluginPageButton('{name}').click(); true"))
            .await;
        page.wait(
            "the enable confirmation",
            "!!byId('plugin-page').querySelector('input[name=read]')",
        )
        .await;
        page.eval("byId('plugin-page').querySelector('input[name=read]').click(); pluginPageButton('Enable').click(); true").await;
        page.wait("the enabled plugin", &format!("!!rowOf('{name}') && rowOf('{name}').cells[1].textContent === 'active' && !!pluginPageButton('Back to the list')")).await;
        page.eval("pluginPageButton('Back to the list').click(); true")
            .await;
        page.wait("the saved plugin list", "!!pluginPageButton('text-lab')")
            .await;
    }
    // Personal plugins use the same field editor, including nested config.
    page.eval("rowOf('text-lab').querySelector('button').click(); true")
        .await;
    page.eval(
        "document.querySelector('#editor-fields input[aria-label=\"Set plugin\"]').click(); \
         { const input = document.querySelector('#editor-fields [data-config-key=plugin]'); input.value = '{\"label\":\"UI test\"}'; input.dispatchEvent(new Event('input')); } \
         byId('editor-save').click(); true",
    ).await;
    page.wait(
        "the personal plugin config save",
        "byId('plugin-message').textContent.includes('configuration saved')",
    )
    .await;
    let handle = web._kernel.handle();
    let session = common::new_session(&handle).await;
    let invocation = |name: &str, input: Value| Invocation {
        session: session.clone(),
        call: ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(name),
            input: ToolInput(input),
        },
        cancel: rah_api::CancellationToken::new(),
    };
    let invoker = ToolInvoker::new(handle.clone());
    let result = invoker
        .invoke(
            invocation("text-lab.inspect", json!({ "text": "hello world" })),
            || {},
        )
        .await;
    assert!(!result.output.is_error, "{result:?}");
    let result = serde_json::to_value(&result.output).unwrap();
    assert!(result.to_string().contains("UI test"), "{result}");
    // Writes remain behind policy: grant this exact test tool read/write
    // levels through the existing admin configuration, never by metadata.
    let admin = handle.get(rah_api::admin::ADMIN).unwrap();
    let policy_id = rah_api::PluginId::new("policy-authority");
    let mut policy = admin.instance(&policy_id).unwrap().config;
    policy["decisions"]["scratch-note.write"] = json!("allow");
    admin.configure(&policy_id, policy).await.unwrap();
    let written = invoker
        .invoke(
            invocation("scratch-note.write", json!({ "text": "A saved test note" })),
            || {},
        )
        .await;
    assert!(!written.output.is_error, "{written:?}");
    admin
        .restart(&rah_api::PluginId::new("scratch-note"))
        .await
        .unwrap();
    let read = invoker
        .invoke(invocation("scratch-note.read", json!({})), || {})
        .await;
    assert!(!read.output.is_error, "{read:?}");
    assert!(
        serde_json::to_value(read.output)
            .unwrap()
            .to_string()
            .contains("A saved test note")
    );
    page.eval("pickPluginPage('Tally board'); true").await;
    page.wait(
        "the personal board",
        "byId('plugin-page').textContent.includes('Count: 0')",
    )
    .await;
    page.eval("pluginPageButton('Add one').click(); true").await;
    page.wait(
        "the board action",
        "byId('plugin-page').textContent.includes('Count: 1')",
    )
    .await;
    assert_eq!(
        page.eval("(() => { const count = [...byId('plugin-page').querySelectorAll('p')].find((node) => node.textContent === 'Count: 1').getBoundingClientRect(); const body = byId('settings-body').getBoundingClientRect(); return count.top >= body.top && count.bottom <= body.bottom; })()")
            .await,
        true,
        "A long plugin list must not scroll the selected page out of sight"
    );
    page.screenshot("personal-test-plugins").await;
    page.eval("pickPluginPage('My plugins'); true").await;
    page.wait("the management list", "!!pluginPageButton('tally-board')")
        .await;
    page.eval("pluginPageButton('tally-board').click(); true")
        .await;
    page.wait("the disable action", "!!pluginPageButton('Disable')")
        .await;
    page.eval("pluginPageButton('Disable').click(); true").await;
    page.wait(
        "the disabled personal plugin",
        "!rowOf('tally-board') && !!pluginPageButton('Enable')",
    )
    .await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn effort_slash_command_uses_model_settings_in_the_browser() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let mut fixture = tokio::task::JoinSet::new();
    fixture.spawn(async move {
        let body = r#"{"max_input_tokens":1000000,"max_tokens":128000}"#;
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            assert!(request.starts_with("GET /v1/models/"), "{request}");
            request.clear();
            while socket.read_line(&mut request).await.unwrap() > 2 {
                request.clear();
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let web = start("web-effort").await;
    let browser = Browser::launch(PathBuf::from(program), "web-effort");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait("the session to open", "idle()").await;
    page.eval(
        "byId('input').value = '/eff'; byId('input').dispatchEvent(new Event('input')); true",
    )
    .await;
    assert_eq!(
        page.eval("byId('slash-menu').querySelector('code')?.textContent")
            .await,
        "/effort [level]"
    );
    assert_eq!(
        page.eval(&format!(
            r#"api("/settings/model", {{
          method: "PUT",
          body: JSON.stringify({{
            kind: "model-anthropic",
            config: {{ api_key_env: "CARGO_PKG_NAME", endpoint: {} }},
          }}),
        }}).then(reply => reply.state)"#,
            json!(endpoint)
        ))
        .await,
        "active"
    );
    page.wait(
        "status before a model request",
        "byId('status-effort').textContent === 'default' &&
         byId('context-usage').ariaLabel === 'Context limit 1,000,000 tokens (auto)'",
    )
    .await;
    page.send_message("/effort high").await;
    page.wait(
        "the effort to be set",
        "notices.includes('Model effort set to high.') && byId('status-effort').textContent === 'high'",
    )
    .await;
    page.send_message("/effort").await;
    page.wait(
        "the selectable current effort",
        "byId('effort-dialog').open && byId('effort-level').value === 'high'",
    )
    .await;
    page.eval("byId('effort-level').value = 'max'; byId('effort-apply').click(); true")
        .await;
    page.wait(
        "the selected effort to be applied",
        "!byId('effort-dialog').open && byId('status-effort').textContent === 'max'",
    )
    .await;
    page.eval("byId('status-effort').click(); true").await;
    page.wait(
        "the status button to open the same picker",
        "byId('effort-dialog').open && byId('effort-level').value === 'max'",
    )
    .await;
    page.eval("byId('effort-cancel').click(); true").await;
    assert_eq!(
        page.eval(
            r#"api('/settings/model', {
            method: 'PUT',
            body: JSON.stringify({ kind: 'model-chat-completions', config: {
                base_url: 'http://127.0.0.1:1/v1', model: 'local-model',
            } }),
        }).then(reply => reply.state)"#
        )
        .await,
        "active",
    );
    page.wait(
        "the Chat Completions status",
        "byId('status-effort').textContent === 'default'",
    )
    .await;
    page.eval("byId('status-effort').click(); true").await;
    page.wait(
        "the Chat Completions effort choices",
        "byId('effort-dialog').open && byId('effort-level').value === 'default' &&
         [...byId('effort-level').options].map(option => option.value).join() === 'default,none,minimal,low,medium,high,xhigh,max'",
    ).await;
    page.eval("byId('effort-cancel').click(); true").await;
    page.eval("openSettings('model').then(() => true)").await;
    assert_eq!(
        page.eval(r#"(() => {
            const fields = [...byId('settings-body').querySelectorAll('label.field')];
            const input = name => fields.find(field => field.querySelector('.label')?.textContent === name).querySelector('select');
            const server = input('Server');
            server.value = 'deepseek';
            server.dispatchEvent(new Event('change'));
            return [...input('Effort').options].map(option => option.value).join();
        })()"#).await,
        ",none,low,high,max",
    );
    page.eval("byId('settings-close').click(); true").await;
    assert_eq!(page.eval("byId('input').value").await, "");
    assert_eq!(
        page.eval("document.querySelector('#transcript .entry.user') === null")
            .await,
        true
    );
    assert!(page.errors().is_empty(), "{:?}", page.errors());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_web_ui_works_in_a_real_browser() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser").await;
    let browser = Browser::launch(PathBuf::from(program), "web-browser");
    let mut page = browser.page().await;

    // Opening the printed URL: the token leaves the address bar and the
    // socket connects.
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    assert_eq!(page.eval("location.hash").await, "");

    // The status line: workspace, Git state (not a repository here) and
    // the providers the next turn uses.
    page.wait(
        "the status line",
        "shown(byId('status')) && byId('status-model').textContent === 'model-mock'",
    )
    .await;
    let status = page
        .eval(
            "['status-root', 'status-git', 'status-agent'] \
             .map((id) => byId(id).textContent)",
        )
        .await;
    assert!(
        status[0].as_str().unwrap().ends_with("workspace"),
        "{status}"
    );
    assert_eq!(status[1], "—", "{status}");
    // The usual loop and a policy are not named; the title tells them.
    let agent = status[2].as_str().unwrap();
    assert!(agent.parse::<usize>().is_ok(), "{status}");
    let title = page.eval("byId('status-agent').title").await;
    let title = title.as_str().unwrap();
    assert!(
        title.contains("loop plugin loop-react") && title.contains("Guarded"),
        "{title}"
    );
    assert_eq!(page.eval("byId('input').disabled").await, true);
    assert_eq!(page.eval("shown(byId('notice'))").await, false);

    assert_eq!(
        page.eval("shown(document.querySelector('#status #context-usage'))")
            .await,
        true
    );
    assert_eq!(
        page.eval("byId('context-usage').ariaLabel").await,
        "Context limit —"
    );

    // A session and a turn with a tool call.
    page.eval("byId('new-session').click(); true").await;
    page.wait(
        "the new session",
        "document.querySelectorAll('#sessions li.session').length === 1 && !byId('input').disabled",
    )
    .await;
    page.send_message("hello").await;
    page.wait(
        "the first reply",
        "transcript().includes('[model-mock] echo returned: hello') && idle()",
    )
    .await;
    let kinds = page
        .eval("entries().map((entry) => entry.querySelector('.meta span').textContent)")
        .await;
    assert_eq!(
        kinds,
        json!(["You", "tool call · echo", "tool result", "Assistant"])
    );
    assert_eq!(page.eval("byId('input').value").await, "");
    // model-mock reports usage for both model requests of the turn.
    assert_eq!(page.eval("shown(byId('status-usage'))").await, true);
    let usage = page.eval("byId('status-usage').textContent").await;
    assert!(
        usage
            .as_str()
            .is_some_and(|text| text.starts_with('↑') && text.contains(" ↓")),
        "{usage}"
    );
    let title = page.eval("byId('status-usage').title").await;
    assert!(
        title
            .as_str()
            .is_some_and(|text| text.ends_with("2 model requests")),
        "{title}"
    );

    // A smaller subsequent prompt (e.g. after compaction) lowers the percentage.
    for (usage, expected) in [
        (
            json!({"input_tokens": 500, "context_window_tokens": 1000}),
            "Context 50.0% · 500 / 1,000 tokens",
        ),
        (
            json!({"input_tokens": 125, "context_window_tokens": 1000}),
            "Context 12.5% · 125 / 1,000 tokens",
        ),
        (
            json!({"context_window_tokens": 1000}),
            "Context limit 1,000 tokens (auto)",
        ),
        (json!({"input_tokens": 42}), "Context 42 tokens"),
        (json!({"output_tokens": 10}), "Context limit —"),
    ] {
        let status = page.eval(&format!(
            "onEvent(state.current, {{type:'model_usage',usage:{usage}}}); byId('context-usage').ariaLabel"
        )).await;
        let status = status.as_str().unwrap();
        assert_eq!(status, expected);
    }
    assert_eq!(
        page.eval(r#"onEvent(state.current, {type:'model_usage',usage:{input_tokens:3000000,output_tokens:91500}}); byId('status-usage').textContent"#)
            .await,
        "↑3M ↓91.5K"
    );
    for event in ["model_request_started", "model_retrying"] {
        let status = page.eval(&format!(
            "onEvent(state.current, {{type:'model_usage',usage:{{input_tokens:500}}}}); \
             onEvent(state.current, {{type:'{event}',attempt:1,retries:3,delay_ms:0,reason:'fixture'}}); \
             byId('context-usage').ariaLabel"
        )).await;
        assert_eq!(status, "Context limit — · input pending");
    }
    assert_eq!(
        page.eval("onEvent(state.current, {type:'cancelled'}); byId('context-usage').ariaLabel")
            .await,
        "Context limit —"
    );

    // Enter sends; the textarea does not keep a newline.
    page.eval(
        "byId('input').value = '/notool second'; \
         byId('input').dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })); true",
    )
    .await;
    page.wait(
        "the Enter reply",
        "transcript().includes('[model-mock] you said: second') && idle()",
    )
    .await;
    assert_eq!(page.eval("entries().length").await, 6);
    assert_eq!(page.eval("byId('input').value").await, "");

    // Fork the first question: answer it once, without a follow-up message.
    let original = page
        .eval("document.querySelector('#sessions li.current').title")
        .await;
    page.eval("metaAction('fork here')[0].click(); true").await;
    page.wait(
        "the fork",
        "document.querySelectorAll('#sessions li.session').length === 2 && idle() && \
         entries().length === 4 && document.querySelectorAll('.entry.user').length === 1 && \
         transcript().includes('[model-mock] echo returned: hello')",
    )
    .await;
    let current = page
        .eval("document.querySelector('#sessions li.current').title")
        .await;
    assert_ne!(current, original);
    assert!(
        page.eval("document.querySelector('#sessions li.current small').textContent")
            .await
            .as_str()
            .unwrap()
            .contains("fork of ")
    );

    // Back to the original session.
    let original_text = serde_json::to_string(&original).unwrap();
    page.eval(&format!(
        "[...document.querySelectorAll('#sessions li.session')].find((item) => item.title === {original_text}).click(); true"
    ))
    .await;
    page.wait("the original transcript", "entries().length === 6")
        .await;

    // The Plugins panel.
    assert_eq!(page.eval("shown(byId('plugins-panel'))").await, false);
    page.eval("byId('status-agent').click(); true").await;
    page.wait(
        "the plugin table",
        "shown(byId('plugins-panel')) && !!rowOf('policy-authority')",
    )
    .await;
    assert_eq!(
        page.eval("rowOf('policy-authority').cells[1].textContent")
            .await,
        "active",
        "{}",
        page.eval("byId('plugins').innerHTML").await
    );
    page.eval("rowOf('distribution').querySelector('button').click(); true")
        .await;
    assert_eq!(
        page.eval("byId('editor').hidden && byId('plugin-summary').querySelectorAll('button').length === 0")
            .await,
        true
    );
    assert_eq!(
        page.eval(
            "[...byId('tools').children].some((item) => item.textContent.startsWith('echo ('))"
        )
        .await,
        true
    );

    // Configure the policy so `echo` asks, through the editor.
    page.eval("rowAction('policy-authority', 'Configure'); true")
        .await;
    page.wait("the editor", "shown(byId('editor'))").await;
    assert_eq!(page.eval("shown(byId('editor-kind-row'))").await, false);
    page.eval(
        "{ const config = JSON.parse(byId('editor-config').value); \
         config.allow = ['none', 'read']; config.ask = ['write', 'execute']; \
         config.tools = { ...config.tools, echo: 'write' }; \
         byId('editor-config').value = JSON.stringify(config); \
         byId('editor-save').click(); true }",
    )
    .await;
    page.wait(
        "the policy to restart",
        "!shown(byId('editor')) && !shown(byId('notice')) && \
         rowOf('policy-authority').cells[1].textContent === 'active'",
    )
    .await;

    // Allow, deny and cancel an approval.
    page.send_message("allowed call").await;
    page.wait(
        "the approval card",
        "shown(approval()) && approval().textContent.includes('Allow echo?')",
    )
    .await;
    assert_eq!(page.eval("shown(byId('cancel'))").await, true);
    // The busy line says what the turn waits for, with a running clock, and
    // the tab title is marked.
    page.wait(
        "the busy line",
        "shown(byId('busy')) && byId('busy-text').textContent === 'Waiting for your approval' && \
         byId('busy').classList.contains('waiting') && /^\\d+s$/.test(byId('busy-time').textContent)",
    )
    .await;
    // Different PowerShell queries can produce the same empty answer.
    let lookup_warning = page.eval(r#"(() => {
        const hidden = () => byId('repeat-lookups').hidden;
        const states = [];
        for (const [id, stdout] of ["", "impl Fonts {", "pub struct Fonts {", " ", "  "].entries()) {
            busyEvent({type: "tool_requested", tool_call: {id: String(id), name: "shell.exec",
                input: {program: "powershell", args: ["-Command", "Select-String -Pattern " + id]}}});
            busyEvent({type: "tool_finished", tool_call_id: String(id), output: {content: [
                {type: "json", value: {exit_code: 0, stderr: "", stdout}}]}});
            states.push(hidden());
        }
        busyEvent({type: "tool_requested", tool_call: {id: "edit", name: "fs.edit", input: {}}});
        states.push(hidden());
        return states;
    })()"#).await;
    assert_eq!(lookup_warning, json!([true, true, true, true, false, true]));
    page.screenshot("busy-approval").await;
    // The title names the version.
    let title = format!("RAH {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(
        page.eval("document.title").await,
        format!("● {title} — working")
    );
    assert_eq!(
        page.eval("approval().querySelector('div').textContent")
            .await,
        "tool `echo` requires `write` permission"
    );
    page.eval("answer('Allow'); true").await;
    page.wait(
        "the allowed reply",
        "transcript().includes('echo returned: allowed call') && idle() && !approval()",
    )
    .await;
    assert_eq!(page.eval("document.title").await, title.as_str());

    page.send_message("denied call").await;
    page.wait("the second approval card", "shown(approval())")
        .await;
    page.eval("answer('Deny'); true").await;
    page.wait(
        "the denied reply",
        "transcript().includes('denied: rejected by the user') && idle() && !approval()",
    )
    .await;

    page.eval("metaAction('fork here')[0].click(); true").await;
    page.wait("the third approval card", "shown(approval())")
        .await;
    let fork_id = page.eval("state.current").await;
    let marked_sessions = "sessionItems().filter(item => shown(item.querySelector('.session-running'))).map(item => item.dataset.id)";
    assert_eq!(page.eval(marked_sessions).await, json!([fork_id]));
    page.eval(&format!("openSession({original_text})")).await;
    assert_eq!(page.eval(marked_sessions).await, json!([fork_id]));
    assert_eq!(
        page.eval(
            "!shown(byId('busy')) && !shown(byId('cancel')) && shown(byId('send')) && \
             byId('send').disabled && !document.title.includes('working')"
        )
        .await,
        true
    );
    page.eval(&format!("openSession({fork_id})")).await;
    assert_eq!(
        page.eval("shown(byId('busy')) && shown(byId('cancel')) && !shown(byId('send'))")
            .await,
        true
    );
    page.eval("byId('cancel').click(); true").await;
    page.wait(
        "the cancelled turn",
        "idle() && !approval() && transcript().includes('cancelled before the tool started')",
    )
    .await;
    assert_eq!(page.eval(marked_sessions).await, json!([]));
    assert_eq!(page.eval("shown(byId('notice'))").await, false);

    // Replace the model through the editor; the next turn uses it.
    page.eval("rowAction('model-mock', 'Replace'); true").await;
    page.wait("the replace editor", "shown(byId('editor-kind-row'))")
        .await;
    assert_eq!(page.eval("byId('editor-kind').value").await, "model-mock");
    page.eval(
        "byId('editor-config').value = JSON.stringify({ label: 'B' }); \
         byId('editor-save').click(); true",
    )
    .await;
    page.wait(
        "the replacement model",
        "!shown(byId('editor')) && !!rowOf('model-mock-2') && !rowOf('model-mock')",
    )
    .await;
    page.wait(
        "the status line to follow the replacement",
        "byId('status-model').textContent === 'model-mock-2'",
    )
    .await;
    page.wait(
        "the reconnect notice",
        "byId('notice-text').textContent === 'Reconnected to model model-mock-2. The next message uses it.'",
    )
    .await;
    page.send_message("/notool after replace").await;
    page.wait(
        "the replacement reply",
        "transcript().includes('[B] you said: after replace') && idle()",
    )
    .await;
    assert_eq!(page.eval("shown(byId('notice'))").await, false);

    // Streaming fragments remain literal text and keep the existing text node.
    let fragments = page
        .eval(
            "(() => { setRunning(false); showLive('first'); \
             const live = byId('live'); const original = live.firstChild; \
             for (let i = 0; i < 1000; i++) showLive('中😀<b>x</b>'); \
             const result = { exact: live.textContent === 'first' + '中😀<b>x</b>'.repeat(1000), \
               reused: live.firstChild === original && live.childNodes.length === 1, \
               literal: live.querySelector('b') === null }; \
             setRunning(false); result.cleared = live.childNodes.length === 0 && live.hidden; \
             showLive('next'); result.nextTurn = live.textContent === 'next'; \
             setRunning(false); return result; })()",
        )
        .await;
    assert_eq!(
        fragments,
        json!({ "exact": true, "reused": true, "literal": true, "cleared": true, "nextTurn": true })
    );

    // Compare DOM mutation cost only; timing is diagnostic, never a test gate.
    let mutation_cost = page
        .eval(
            "(() => { const fragment = 'x'.repeat(64); const count = 3000; \
             const measure = (append) => { const box = document.createElement('pre'); \
               box.append(document.createTextNode('')); let text = ''; \
               const start = performance.now(); \
               for (let i = 0; i < count; i++) { \
                 if (append) box.firstChild.appendData(fragment); \
                 else { text += fragment; box.textContent = text; } \
               } \
               const ms = performance.now() - start; \
               if (box.textContent !== fragment.repeat(count)) throw Error('lost fragment'); \
               return ms; }; \
             measure(false); measure(true); \
             const replacement = []; const append = []; \
             for (let i = 0; i < 3; i++) { \
               if (i % 2) { append.push(measure(true)); replacement.push(measure(false)); } \
               else { replacement.push(measure(false)); append.push(measure(true)); } \
             } \
             return { fragments: count, fragmentBytes: fragment.length, replacementMs: replacement, appendMs: append }; })()",
        )
        .await;
    eprintln!("live output DOM mutation comparison: {mutation_cost}");

    // Long streaming output scrolls inside the conversation: the page does not
    // grow and the status line stays at the bottom of the window.
    let layout = page
        .eval(
            "(() => { showLive('line\\n'.repeat(500)); \
             const live = byId('live'); \
             const result = { \
               pageFits: document.documentElement.scrollHeight <= innerHeight, \
               pageFitsWidth: document.documentElement.scrollWidth <= innerWidth, \
               statusAtBottom: Math.abs(byId('status').getBoundingClientRect().bottom - innerHeight) < 2, \
               followsOutput: live.scrollHeight - live.scrollTop - live.clientHeight < 2, \
             }; \
             live.scrollTop = 0; showLive('more\\n'); \
             result.preservesScroll = live.scrollTop === 0; \
             setRunning(false); return result; })()",
        )
        .await;
    assert_eq!(
        layout,
        json!({ "pageFits": true, "pageFitsWidth": true, "statusAtBottom": true, "followsOutput": true, "preservesScroll": true })
    );

    // Add a plugin, then remove it after the confirmation.
    page.eval("byId('add-plugin').click(); true").await;
    page.wait("the add editor", "shown(byId('editor-id-row'))")
        .await;
    // The empty configuration shows the chosen kind's example as a hint.
    assert_eq!(
        page.eval(
            "const kind = byId('editor-kind'); kind.value = 'loop-react'; \
             kind.dispatchEvent(new Event('change')); \
             byId('editor-config').value === '' && \
             byId('editor-config').placeholder.includes('\"max_rounds\": 128')"
        )
        .await,
        true
    );
    // "Fill in example" copies it; an example value still in angle brackets
    // is refused at save.
    assert_eq!(
        page.eval(
            "byId('editor-example').click(); \
             JSON.parse(byId('editor-config').value).max_rounds === 128"
        )
        .await,
        true
    );
    page.eval(
        "window.confirm = () => true; byId('editor-kind').value = 'context-compact'; \
         byId('editor-kind').dispatchEvent(new Event('change')); \
         byId('editor-id').value = 'example-compaction'; \
         byId('editor-example').click(); pluginMessage(''); byId('editor-save').click(); true",
    )
    .await;
    page.wait(
        "the refused example value",
        "shown(byId('plugin-message')) && byId('plugin-message').textContent.includes('<provider model id>') \
         && shown(byId('editor')) && !rowOf('example-compaction')",
    )
    .await;
    page.eval(
        "byId('editor-kind').value = 'model-mock'; byId('editor-id').value = 'spare'; \
         byId('editor-config').value = '{}'; byId('editor-save').click(); true",
    )
    .await;
    page.wait("the added plugin", "!!rowOf('spare')").await;
    page.eval("window.confirm = () => true; rowAction('spare', 'Remove'); true")
        .await;
    page.wait("the removed plugin", "!rowOf('spare')").await;

    // Invalid JSON in the editor is reported and changes nothing.
    page.eval("rowAction('model-mock-2', 'Configure'); true")
        .await;
    page.eval("byId('editor-config').value = '{ nope'; byId('editor-save').click(); true")
        .await;
    page.wait(
        "the JSON error",
        "shown(byId('plugin-message')) && byId('plugin-message').textContent.includes('not valid JSON')",
    )
    .await;
    page.eval("byId('editor-cancel').click(); true").await;
    let notices = page.eval("notices").await;
    // Editor validation stays beside the editor; only reconnect is global.
    assert_eq!(notices.as_array().unwrap().len(), 1, "notices: {notices:#}");

    // A reload keeps the token for the tab, without the fragment.
    page.reload().await;
    page.wait("the restored transcript", "entries().length > 0")
        .await;
    assert_eq!(
        page.eval("document.querySelectorAll('#sessions li.session').length")
            .await,
        3
    );
    assert_eq!(page.eval("notices").await, json!([]));

    // Flush pending events, then require a clean console.
    page.eval("true").await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");

    // Slash commands: `/` lists them, Tab completes, plugin ids complete
    // after `/stop `, and Enter runs the command in the browser.
    let typing = |text: &str| {
        let text = serde_json::to_string(text).unwrap();
        format!(
            "byId('input').value = {text}; byId('input').dispatchEvent(new Event('input')); true"
        )
    };
    let key = |key: &str| {
        format!(
            "byId('input').dispatchEvent(new KeyboardEvent('keydown', {{ key: '{key}', bubbles: true, cancelable: true }})); true"
        )
    };
    let menu = "[...document.querySelectorAll('#slash-menu .slash-item code')].map((item) => item.textContent)";
    page.eval(&typing("/")).await;
    page.wait("the command menu", "shown(byId('slash-menu'))")
        .await;
    assert_eq!(
        page.eval(&format!(
            "['/effort [level]', '/btw [question]'].every((command) => {menu}.includes(command))"
        ))
        .await,
        true
    );
    page.screenshot("slash-menu").await;
    page.eval(&key("Escape")).await;
    assert_eq!(page.eval("shown(byId('slash-menu'))").await, false);
    page.eval(&typing("/sk")).await;
    assert_eq!(page.eval(menu).await, json!(["/skills"]));
    page.eval(&key("Tab")).await;
    assert_eq!(page.eval("byId('input').value").await, "/skills");
    page.eval(&key("Enter")).await;
    page.wait(
        "Skills settings opened from the composer",
        "byId('settings-dialog').open && document.querySelector('#settings-tabs .current')?.dataset.tab === 'skills' && byId('input').value === ''",
    )
    .await;
    page.eval("byId('settings-close').click(); true").await;
    page.eval(&typing("/st")).await;
    assert_eq!(
        page.eval(menu).await,
        json!(["/stop <plugin>", "/start <plugin>"])
    );
    page.eval(&key("Tab")).await;
    assert_eq!(page.eval("byId('input').value").await, "/stop ");
    page.wait(
        "plugin ids to complete",
        &format!("{menu}.includes('model-mock-2')"),
    )
    .await;
    assert_eq!(
        page.eval(&format!("{menu}.includes('policy-authority')"))
            .await,
        false
    );
    page.eval(&typing("/stop model-mock-2")).await;
    page.eval(&key("Enter")).await;
    page.wait(
        "the stopped plugin",
        "rowOf('model-mock-2').cells[1].textContent === 'stopped' && \
         notices.includes('model-mock-2: stopped') && byId('input').value === ''",
    )
    .await;
    page.eval("rowAction('model-mock-2', 'Start'); true").await;
    page.wait(
        "the started plugin",
        "rowOf('model-mock-2').cells[1].textContent === 'active'",
    )
    .await;
    page.eval(&typing("/bogus")).await;
    assert_eq!(page.eval("shown(byId('slash-menu'))").await, false);
    page.eval(&key("Enter")).await;
    // Shown at least once: a status refresh (such as the model switch
    // above) may replace it right after.
    page.wait(
        "the unknown command notice",
        "notices.includes('Unknown command /bogus. Type / to see the commands.')",
    )
    .await;
    page.eval("true").await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");

    // A tool result shows its raster images; other image types stay text.
    let shown = page
        .eval(
            "(() => { const node = entryNode({ seq: 99, entry: { kind: 'tool_result', effect: 'none', \
             output: { is_error: false, content: [{ type: 'text', value: 'window' }, \
             { type: 'image', value: { media_type: 'image/png', data: 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=' } }, \
             { type: 'image', value: { media_type: 'image/svg+xml', data: 'PHN2Zz4=' } }] } } }); \
             return { text: node.querySelector('pre').textContent, \
             images: [...node.querySelectorAll('img')].map((image) => image.getAttribute('src')) }; })()",
        )
        .await;
    assert_eq!(
        shown,
        json!({
            "text": "window\n[image/png image]\n[image/svg+xml image]",
            "images": ["data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII="]
        })
    );

    // A failed startup request stays reported after the socket connects.
    page.eval("window.confirm = () => true; rowAction('session-jsonl', 'Remove'); true")
        .await;
    page.wait("the removed session plugin", "!rowOf('session-jsonl')")
        .await;
    page.reload().await;
    page.wait(
        "the startup error after connecting",
        "shown(byId('notice')) && \
         byId('notice-text').textContent.includes('no session service is mounted')",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_keeps_the_failed_turn_in_the_same_session() {
    use rah_protocol::{RequestId, SessionEntry};

    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-retry").await;
    let handle = web._kernel.handle();
    let sessions = handle.get(rah_api::session::SESSION).unwrap();
    let session = common::new_session(&handle).await;
    let turn = RequestId::new();
    for entry in [
        SessionEntry::TurnStarted {
            turn: turn.clone(),
            input: "/notool try again".into(),
        },
        SessionEntry::TurnFailed {
            turn,
            message: "provider unavailable".into(),
        },
    ] {
        sessions.append(&session, entry).await.unwrap();
    }
    let browser = Browser::launch(PathBuf::from(program), "web-browser-retry");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait(
        "retry action",
        "connected() && metaAction('retry').length === 1",
    )
    .await;
    page.eval("metaAction('retry')[0].click(); true").await;
    page.wait(
        "the retry reply",
        "idle() && transcript().includes('you said: try again') && transcript().includes('provider unavailable')",
    )
    .await;
    assert_eq!(page.eval("state.current").await, session.to_string());
    assert_eq!(sessions.list().await.unwrap().len(), 1);
    assert_eq!(page.eval("metaAction('retry').length").await, 0);

    let turn = RequestId::new();
    for entry in [
        SessionEntry::TurnStarted {
            turn: turn.clone(),
            input: "/notool verified retry".into(),
        },
        SessionEntry::ToolCall {
            turn: turn.clone(),
            continues_batch: false,
            call_id: "a".into(),
            tool_call_id: rah_protocol::ToolCallId::new(),
            name: rah_protocol::ToolName::new("test.write"),
            arguments: json!({}),
        },
        SessionEntry::ToolResult {
            turn: turn.clone(),
            call_id: "a".into(),
            effect: rah_protocol::ToolEffect::Uncertain,
            output: rah_protocol::ToolOutput {
                content: vec![],
                is_error: true,
            },
        },
        SessionEntry::TurnFailed {
            turn,
            message: "lost response".into(),
        },
    ] {
        sessions.append(&session, entry).await.unwrap();
    }
    page.eval("loadTranscript().then(() => true)").await;
    let before = sessions.read(&session).await.unwrap();
    assert_eq!(page.eval("window.warned = false; window.confirm = () => { window.warned = true; return false; }; metaAction('retry')[0].click(); Promise.resolve().then(() => window.warned && !state.starting)").await, true);
    assert_eq!(sessions.read(&session).await.unwrap(), before);
    assert_eq!(
        page.eval("retryMayRepeatAction([{entry:{turn:1,kind:'tool_call',call_id:'x'}}],1)")
            .await,
        true
    );
    page.eval("window.confirm = () => true; metaAction('retry')[0].click(); true")
        .await;
    page.wait(
        "confirmed retry",
        "idle() && transcript().includes('you said: verified retry')",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_are_named_renamed_branched_exported_and_deleted_in_the_browser() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-sessions").await;
    let browser = Browser::launch(PathBuf::from(program), "web-browser-sessions");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    assert_eq!(page.eval("shown(byId('session-head'))").await, false);

    // The first turn gets a generated title (the mock model's reply line).
    page.eval("byId('new-session').click(); true").await;
    page.wait(
        "the new session",
        "sessionItems().length === 1 && !byId('input').disabled",
    )
    .await;
    page.send_message("hello").await;
    page.wait(
        "the generated title",
        "idle() && headTitle().includes('you said: User: hello') && \
         sessionItems()[0].querySelector('.name').textContent === headTitle()",
    )
    .await;

    // Rename from the header; the next turn keeps the title.
    page.eval("byId('session-rename').click(); true").await;
    page.eval(
        "{ const input = document.querySelector('#session-title .title-input'); \
         input.value = 'Kyoto trip'; \
         input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); true }",
    )
    .await;
    page.wait("the new title", "headTitle() === 'Kyoto trip'")
        .await;
    page.send_message("/notool second").await;
    page.wait(
        "the second reply",
        "idle() && transcript().includes('you said: second')",
    )
    .await;
    assert_eq!(page.eval("headTitle()").await, "Kyoto trip");
    let original = page.eval("state.current").await;

    // Find a later message even though the title and first-message preview differ.
    page.eval("byId('session-search').value = 'SECOND'; byId('session-search').dispatchEvent(new Event('input')); true").await;
    page.wait("a full-history result", "!historySearchPending && document.querySelector('.search-snippet')?.textContent.includes('second')").await;
    page.eval("sessionItems()[0].click(); true").await;
    page.wait(
        "the matching message opens",
        "!byId('input').disabled && entries().length > 2",
    )
    .await;
    page.eval("byId('session-search').value = ''; byId('session-search').dispatchEvent(new Event('input')); true").await;

    // Regenerate the last answer: a new branch with the same title.
    assert_eq!(page.eval("metaAction('regenerate').length").await, 1);
    // Hold the new transcript while its header and session list are already
    // visible. The previous branch must not expose actions in that interval.
    page.eval(
        r#"{
        const old = state.current;
        const originalFetch = window.fetch;
        window.fetch = (path, options) => {
            if (state.current !== old && path === '/api/sessions/' + state.current) {
                window.fetch = originalFetch;
                return new Promise(resolve => {
                    window.releaseBranch = () => resolve(originalFetch(path, options));
                });
            }
            return originalFetch(path, options);
        };
        metaAction('regenerate')[0].click();
        true
    }"#,
    )
    .await;
    page.wait(
        "pending branch transcript",
        "typeof window.releaseBranch === 'function'",
    )
    .await;
    assert_eq!(page.eval("entries().length").await, 0);
    page.eval("window.releaseBranch(); true").await;
    page.wait(
        "the regenerated answer",
        "idle() && sessionItems().length === 2 && entries().length === 6 && \
         transcript().includes('you said: second') && headTitle() === 'Kyoto trip'",
    )
    .await;
    assert_ne!(page.eval("state.current").await, original);

    // Edit the first message and send it again in a new branch.
    page.eval("metaAction('edit')[0].click(); true").await;
    page.eval(
        "{ const editor = document.querySelector('#transcript .edit'); \
         editor.querySelector('textarea').value = '/notool edited'; \
         [...editor.querySelectorAll('button')].find((b) => b.getAttribute('aria-label')?.startsWith('Send the edited message')).click(); true }",
    )
    .await;
    page.wait(
        "the edited branch",
        "idle() && sessionItems().length === 3 && entries().length === 2 && \
         transcript().includes('you said: edited')",
    )
    .await;

    // Search filters the list.
    page.eval(
        "byId('session-search').value = 'no-such-session'; \
         byId('session-search').dispatchEvent(new Event('input')); true",
    )
    .await;
    page.wait("history search completes", "!historySearchPending")
        .await;
    assert_eq!(page.eval("sessionItems().length").await, 0);
    assert_eq!(
        page.eval("byId('sessions').textContent.includes('No matching sessions')")
            .await,
        true
    );
    page.eval(
        "byId('session-search').value = 'KYOTO'; \
         byId('session-search').dispatchEvent(new Event('input')); true",
    )
    .await;
    assert_eq!(page.eval("sessionItems().length").await, 3);
    page.eval(
        "byId('session-search').value = ''; \
         byId('session-search').dispatchEvent(new Event('input')); true",
    )
    .await;

    // Export: the download is produced, and its Markdown starts with the title.
    let markdown = page
        .eval(
            "fetch(`/api/sessions/${state.current}/export?format=md`, \
             { headers: { Authorization: `Bearer ${state.token}` } }).then((r) => r.text())",
        )
        .await;
    assert!(
        markdown.as_str().unwrap().starts_with("# Kyoto trip\n"),
        "{markdown}"
    );
    // The buttons' handler, awaited so the exports finish before the delete.
    // With a save dialog, the file goes where the user picks; the stub
    // records what would be written.
    // They are in the session menu, hidden until it opens.
    assert_eq!(page.eval("shown(byId('export-md'))").await, false);
    assert_eq!(
        page.eval(
            "byId('session-menu').querySelector('summary').click(); \
             shown(byId('export-md')) && shown(byId('export-json'))"
        )
        .await,
        true
    );
    page.screenshot("session-menu").await;
    page.eval(
        "window.saved = [];          window.showSaveFilePicker = async (options) => ({ createWritable: async () => {            const parts = [];            return { write: async (part) => { parts.push(part); }, abort: async () => {},              close: async () => { saved.push({ name: options.suggestedName,                type: Object.keys(options.types[0].accept)[0],                text: await new Blob(parts).text() }); } }; } }); true",
    )
    .await;
    page.eval("Promise.all([exportSession('md'), exportSession('json')]).then(() => true)")
        .await;
    let saved = page.eval("saved").await;
    let current = page.eval("state.current").await;
    let current = current.as_str().unwrap();
    let saved = saved.as_array().unwrap();
    assert_eq!(saved.len(), 2, "{saved:#?}");
    let md = saved
        .iter()
        .find(|file| file["type"] == "text/markdown")
        .unwrap();
    assert_eq!(md["name"], format!("rah-session-{current}.md"));
    assert!(md["text"].as_str().unwrap().starts_with(
        "# Kyoto trip
"
    ));
    let json_file = saved
        .iter()
        .find(|file| file["type"] == "application/json")
        .unwrap();
    assert_eq!(json_file["name"], format!("rah-session-{current}.json"));
    serde_json::from_str::<Value>(json_file["text"].as_str().unwrap()).unwrap();

    // Cancelling the dialog saves nothing and reports nothing.
    page.eval(
        "window.showSaveFilePicker = async () => {            throw new DOMException('The user aborted a request.', 'AbortError'); };          exportSession('md').then(() => true)",
    )
    .await;
    assert_eq!(page.eval("saved.length").await, 2);

    // Without a save dialog, the browser downloads the file.
    page.eval("delete window.showSaveFilePicker; exportSession('md').then(() => true)")
        .await;
    let download = browser
        .downloads()
        .join(format!("rah-session-{current}.md"));
    let deadline = Instant::now() + TIMEOUT;
    let text = loop {
        match std::fs::read_to_string(&download) {
            Ok(text) if !text.is_empty() => break text,
            _ => {
                assert!(
                    Instant::now() < deadline,
                    "no download at {}",
                    download.display()
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };
    assert!(
        text.starts_with(
            "# Kyoto trip
"
        ),
        "{text}"
    );

    // Delete the current branch from the header.
    page.eval("window.confirm = () => true; byId('session-delete').click(); true")
        .await;
    page.wait(
        "the deleted branch",
        "sessionItems().length === 2 && !shown(byId('session-head')) && byId('input').disabled",
    )
    .await;
    page.eval("true").await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
    let notices = page.eval("notices").await;
    assert_eq!(notices, json!([]));

    // A session with forks cannot be deleted; the reason is shown.
    let original_text = serde_json::to_string(&original).unwrap();
    page.eval(&format!(
        "sessionItems().find((item) => item.dataset.id === {original_text}) \
         .querySelector('[aria-label=\"Delete session\"]').click(); true"
    ))
    .await;
    page.wait(
        "the refusal",
        "shown(byId('notice')) && byId('notice-text').textContent.includes('has forks')",
    )
    .await;
    assert_eq!(page.eval("sessionItems().length").await, 2);

    // Switch the workspace with the folder picker.
    // The workspace is a Git repository with one commit, one modified file
    // and one untracked file.
    let workspace = web.dir.workspace();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
            ])
            .args(args)
            .current_dir(&workspace)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    std::fs::create_dir_all(workspace.join("docs")).unwrap();
    std::fs::write(workspace.join("docs").join("guide.md"), "# Guide\n").unwrap();
    git(&["init", "-q", "-b", "trunk"]);
    git(&["add", "docs"]);
    git(&["commit", "-q", "-m", "add the guide"]);
    std::fs::write(
        workspace.join("docs").join("guide.md"),
        "# Guide\nline two\n",
    )
    .unwrap();
    std::fs::write(workspace.join("notes.txt"), "draft").unwrap();
    std::fs::create_dir_all(web.dir.0.join("other").join(".git")).unwrap();
    page.eval("byId('status-root').click(); true").await;
    page.wait(
        "the folder picker",
        "byId('workspace-dialog').open && byId('ws-path').value.endsWith('workspace')",
    )
    .await;
    page.eval("byId('ws-up').click(); true").await;
    page.wait(
        "the parent folder",
        "[...document.querySelectorAll('#ws-dirs button')].some((b) => \n         b.querySelector('.name').textContent === 'other' && !!b.querySelector('.tag'))",
    )
    .await;
    page.eval(
        "[...document.querySelectorAll('#ws-dirs button')] \n         .find((b) => b.querySelector('.name').textContent === 'other').click(); true",
    )
    .await;
    page.wait(
        "the chosen folder",
        "byId('ws-path').value.endsWith('other')",
    )
    .await;
    page.eval("byId('ws-use').click(); true").await;
    page.wait(
        "the switched workspace",
        "!byId('workspace-dialog').open && byId('status-root').textContent.endsWith('other')",
    )
    .await;
    // The picker remembers it.
    page.eval("byId('status-root').click(); true").await;
    page.wait(
        "the recent folders",
        "shown(byId('ws-recent-block')) && byId('ws-recent').textContent.endsWith('other')",
    )
    .await;
    page.eval("byId('ws-cancel').click(); true").await;
    assert_eq!(page.eval("byId('workspace-dialog').open").await, false);
    page.wait(
        "the saved recent folders",
        "api('/preferences').then((p) => p.recent_workspaces?.[0]?.endsWith('other'))",
    )
    .await;

    // Sessions are grouped by folder: the current one (empty) is open, the
    // old one is listed closed, and the open session of the old folder was
    // closed.
    page.wait(
        "the empty folder",
        "sessionItems().length === 0 && folderItems().length === 2 && \
         folderItems()[0].classList.contains('here') && \
         folderItems()[0].dataset.folder.endsWith('other') && \
         byId('sessions').textContent.includes('No sessions in this folder yet') && \
         byId('input').disabled",
    )
    .await;
    // The workspace panel follows the folder.
    page.wait(
        "the other folder's files",
        "byId('tree-root').textContent === 'other' && treeNames().length === 0",
    )
    .await;
    // Opening the old folder lists its sessions; opening one switches back.
    page.eval(
        "folderItems().find((item) => item.dataset.folder.endsWith('workspace')) \
         .querySelector('button').click(); true",
    )
    .await;
    page.wait("the old folder's sessions", "sessionItems().length === 2")
        .await;
    page.eval("sessionItems()[0].click(); true").await;
    page.wait(
        "the session's own folder",
        "byId('status-root').textContent.endsWith('workspace') && \
         byId('notice-text').textContent.includes('Switched the active folder') && \
         !byId('input').disabled && entries().length > 0",
    )
    .await;
    // Its files, folders first, and a highlighted preview.
    page.wait(
        "the workspace files",
        "byId('tree-root').textContent === 'workspace' && \
         treeNames().join() === 'docs,notes.txt'",
    )
    .await;
    // Git state under the tree: the branch and the changes by folder.
    page.wait(
        "the changed files",
        "!!changeButton('docs/guide.md') && !!changeButton('notes.txt') && \
         changeButton('docs/guide.md').textContent.endsWith('M') && \
         changeButton('notes.txt').textContent.endsWith('U') && \
         byId('git-branch').textContent.includes('trunk')",
    )
    .await;
    page.eval("changeButton('docs/guide.md').click(); true")
        .await;
    page.wait(
        "the diff",
        "!shown(byId('edit-file')) && document.querySelector('#file-tabs .file-tab.current')?.dataset.key === 'diff:docs/guide.md' && \
         [...byId('file-view').querySelectorAll('.tok-inserted')].some((s) => s.textContent === '+line two')",
    )
    .await;
    page.eval("byId('close-all').click(); true").await;
    // The splitter moves with the keyboard (and the mouse) and is remembered.
    page.eval(
        "byId('pane-splitter').dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowUp', bubbles: true })); true",
    )
    .await;
    assert_eq!(
        page.eval("byId('tree-pane').style.getPropertyValue('--tree-ratio')")
            .await,
        "0.550"
    );
    // Remembered by the server, with the rest of the preferences.
    page.wait(
        "the saved split",
        "api('/preferences').then((p) => p.side?.tree_ratio === 0.55)",
    )
    .await;
    page.eval("treeButton('docs').click(); true").await;
    page.wait(
        "the opened folder",
        "treeNames().join() === 'docs,docs/guide.md,notes.txt'",
    )
    .await;
    page.eval("treeButton('docs/guide.md').click(); true").await;
    page.wait(
        "the file view",
        "byId('file-view').querySelector('.lines')?.textContent === '# Guide\\nline two' && \
         byId('file-view').querySelector('.gutter').textContent === '1\\n2' && \
         document.querySelector('#file-tabs .file-tab.current')?.title === 'docs/guide.md'",
    )
    .await;
    // Markdown is highlighted; the text itself is unchanged (checked above).
    assert_eq!(
        page.eval("byId('file-view').querySelector('.lines .tok-heading')?.textContent")
            .await,
        "# Guide"
    );
    // Wrapping shows one row per line, the number beside it, and keeps the
    // text and the highlighting; it is remembered with the preferences.
    page.eval("byId('wrap-files').click(); true").await;
    page.wait(
        "the wrapped file",
        "byId('file-view').querySelector('.code.wrap') && \
         [...byId('file-view').querySelectorAll('.row .num')].map((n) => n.textContent).join() === '1,2' && \
         [...byId('file-view').querySelectorAll('.row .text')].map((t) => t.textContent).join('|') === '# Guide|line two' && \
         byId('file-view').querySelector('.row .tok-heading')?.textContent === '# Guide' && \
         byId('wrap-files').getAttribute('aria-pressed') === 'true' && \
         byId('activity').classList.contains('wrap')",
    )
    .await;
    page.wait(
        "the saved wrap",
        "api('/preferences').then((p) => p.wrap_files === true && p.wrap_activity === true)",
    )
    .await;
    page.eval("byId('wrap-files').click(); true").await;
    page.wait(
        "the unwrapped file",
        "!byId('file-view').querySelector('.code.wrap') && byId('file-view').querySelector('.gutter') && \
         !byId('activity').classList.contains('wrap')",
    )
    .await;
    // The activity log starts folded to its heading; unfolding it is kept.
    assert_eq!(page.eval("shown(byId('activity'))").await, false);
    page.eval("byId('activity-toggle').click(); true").await;
    page.wait(
        "the unfolded activity log",
        "shown(byId('activity')) && shown(byId('view-splitter')) && \
         api('/preferences').then((p) => p.side?.activity_open === true)",
    )
    .await;
    page.eval("treeButton('notes.txt').click(); true").await;
    page.wait(
        "a second tab",
        "document.querySelectorAll('#file-tabs .file-tab').length === 2 && \
         byId('file-view').querySelector('.lines')?.textContent === 'draft'",
    )
    .await;
    // A file without a known language stays plain text.
    assert_eq!(
        page.eval("byId('file-view').querySelectorAll('.lines span').length")
            .await,
        0
    );
    page.eval("byId('close-all').click(); true").await;
    page.wait(
        "no open files",
        "document.querySelectorAll('#file-tabs .file-tab').length === 0 && \
         byId('file-view').textContent.includes('Choose a file') && !shown(byId('edit-file'))",
    )
    .await;
    // The activity log lists the session's turns in brief.
    assert_eq!(
        page.eval("byId('activity').textContent.includes('turn completed')")
            .await,
        true,
        "{}",
        page.eval("byId('activity').textContent").await
    );

    // Deleting a folder deletes all its sessions, forks first. The current
    // workspace stays listed, empty.
    assert!(page.eval("state.sessions.length").await.as_u64().unwrap() >= 2);
    let folder = page
        .eval(
            "(() => { const box = folderItems().find((item) => item.dataset.folder.endsWith('workspace'))              .getBoundingClientRect(); return [box.x + box.width / 2, box.y + box.height / 2]; })()",
        )
        .await;
    page.call(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": folder[0], "y": folder[1] }),
    )
    .await;
    page.screenshot("folder-delete").await;
    page.eval(
        "window.confirm = () => true;          folderItems().find((item) => item.dataset.folder.endsWith('workspace'))          .querySelector('[aria-label=\"Delete folder sessions\"]').click(); true",
    )
    .await;
    page.wait(
        "the emptied folder",
        "state.sessions.length === 0 && sessionItems().length === 0 &&          !shown(byId('session-head')) &&          byId('sessions').textContent.includes('No sessions in this folder yet') &&          !folderItems()[0].querySelector('[aria-label=\"Delete folder sessions\"]')",
    )
    .await;
    assert_eq!(
        page.eval("byId('notice-text').textContent.includes('not deleted')")
            .await,
        false
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn several_repositories_get_a_section_each_in_the_browser() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-repos").await;
    // Two repositories in folders of a workspace that is none itself.
    let workspace = web.dir.workspace();
    let git = |dir: &str, args: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
            ])
            .args(args)
            .current_dir(workspace.join(dir))
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    for (dir, branch) in [("api", "main"), ("web", "trunk")] {
        std::fs::create_dir_all(workspace.join(dir).join("src/core")).unwrap();
        git(dir, &["init", "-q", "-b", branch]);
        std::fs::write(workspace.join(dir).join("src/core/lib.rs"), "one\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "first commit"]);
    }
    std::fs::write(workspace.join("api/src/core/lib.rs"), "one\ntwo\n").unwrap();
    std::fs::write(workspace.join("web/src/notes.txt"), "draft").unwrap();

    let browser = Browser::launch(PathBuf::from(program), "web-browser-repos");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    // The status line shows the branch of one repository, the first at
    // first; a click lists that repository's branches.
    page.wait(
        "the first repository's branch in the status line",
        "byId('status-git').textContent === 'main · api ● 1'",
    )
    .await;
    page.eval("byId('status-git').click(); true").await;
    page.wait(
        "the first repository's branches",
        "!byId('branch-menu').hidden && byId('branch-menu').textContent.includes('main') && \
         !byId('branch-menu').textContent.includes('trunk')",
    )
    .await;
    page.eval("closeBranchMenu(); showPanel('files'); true")
        .await;
    page.wait(
        "a section per repository",
        "[...document.querySelectorAll('#git-body .repo-name')].map((n) => n.textContent).join() === 'api,web' && \
         [...document.querySelectorAll('#git-body summary .git-branch')].map((n) => n.textContent).join() === '⎇ main,⎇ trunk' && \
         !!changeButton('api/src/core/lib.rs') && !!changeButton('web/src/notes.txt') && \
         byId('git-branch').textContent === ''",
    )
    .await;
    page.eval("byId('git-tree-view').click(); true").await;
    assert_eq!(
        page.eval(
            "[byId('git-tree-view').getAttribute('aria-pressed'), \
             changeButton('api/src/core/lib.rs').closest('.change-directory').firstElementChild.title, \
             [...document.querySelectorAll('#git-body .changes > .change-directory > button')].map((b) => b.title)]",
        )
        .await,
        json!(["true", "src/core", ["src", "src"]]),
    );
    page.eval(
        "document.querySelector('#git-body .change-directory > button').click(); \
         byId('git-refresh').click(); loadGit().then(() => true)",
    )
    .await;
    assert_eq!(
        page.eval(
            "[shown(changeButton('api/src/core/lib.rs')), shown(changeButton('web/src/notes.txt'))]"
        )
        .await,
        json!([false, true]),
    );
    page.eval("byId('git-tree-view').click(); true").await;
    assert_eq!(
        page.eval("shown(changeButton('api/src/core/lib.rs')) && !document.querySelector('#git-body .change-directory')")
            .await,
        true,
    );
    page.eval(
        "byId('git-tree-view').click(); \
         document.querySelector('#git-body .change-directory > button').click(); true",
    )
    .await;
    // A change opens its diff, read in its own repository.
    page.eval("changeButton('api/src/core/lib.rs').click(); true")
        .await;
    page.wait(
        "the diff",
        "document.querySelector('#file-tabs .file-tab.current')?.dataset.key === 'diff:api/src/core/lib.rs' && \
         [...byId('file-view').querySelectorAll('.tok-inserted')].some((s) => s.textContent === '+two')",
    )
    .await;
    // A section's branch control lists that repository's branches.
    page.eval("document.querySelectorAll('#git-body summary .git-branch')[1].click(); true")
        .await;
    page.wait(
        "the second repository's branches",
        "!byId('branch-menu').hidden && byId('branch-menu').textContent.includes('trunk') && \
         !byId('branch-menu').textContent.includes('main')",
    )
    .await;
    // A file of the other repository makes the status line follow it.
    page.eval("closeBranchMenu(); changeButton('web/src/notes.txt').click(); true")
        .await;
    page.wait(
        "the second repository's branch in the status line",
        "byId('status-git').textContent === 'trunk · web ● 1' && byId('file-view').textContent.includes('draft')",
    )
    .await;
    page.wait(
        "the saved Git view",
        "api('/preferences').then((p) => p.git_tree_view === true)",
    )
    .await;
    page.reload().await;
    page.wait(
        "the reloaded Git view",
        "byId('git-tree-view').getAttribute('aria-pressed') === 'true'",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_editor_preserves_drafts_and_detects_external_changes() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-edit").await;
    let workspace = web.dir.workspace();
    let file = workspace.join("notes.txt");
    std::fs::write(&file, "\u{feff}First\r\nSecond\r\n").unwrap();
    std::fs::write(workspace.join("blob.bin"), [0, 1, 2]).unwrap();
    let browser = Browser::launch(PathBuf::from(program), "web-browser-edit");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("showPanel('files'); true").await;
    page.wait("the workspace", "!!treeButton('notes.txt')")
        .await;
    page.eval("treeButton('notes.txt').click(); true").await;
    page.wait("an editable file", "shown(byId('edit-file'))")
        .await;
    page.screenshot("file-preview").await;
    assert_eq!(
        page.eval("byId('edit-file').click(); window.draft = document.activeElement; \
                   draft.value === 'First\\nSecond\\n' && document.querySelector('.file-edit-bar [aria-label=\"Save\"]').disabled").await,
        true
    );
    page.eval("draft.select(); true").await;
    page.call("Input.insertText", json!({"text": "你好\nSecond\n"}))
        .await;
    page.wait(
        "unsaved changes",
        "!!document.querySelector('.file-tab.dirty')",
    )
    .await;
    page.screenshot("file-editor").await;
    page.eval("byId('wrap-files').click(); treeButton('blob.bin').click(); true")
        .await;
    page.wait(
        "a binary file without editing",
        "!shown(byId('edit-file')) && byId('file-view').textContent.includes('Binary file')",
    )
    .await;
    page.eval(
        "window.confirm = () => false; byId('close-all').click(); \
               document.querySelector('.file-tab.dirty').click(); reloadFiles()",
    )
    .await;
    assert_eq!(
        page.eval("shown(draft) && draft.value === '你好\\nSecond\\n' && draft.wrap === 'soft'")
            .await,
        true
    );
    let can_close = "window.dispatchEvent(new Event('rah:beforeclose', {cancelable: true}))";
    assert_eq!(page.eval(can_close).await, false);
    assert_eq!(
        page.eval(
            "draft.focus(); !draft.dispatchEvent(new KeyboardEvent('keydown', \
                   {key:'s', ctrlKey:true, cancelable:true, bubbles:true}))"
        )
        .await,
        true
    );
    page.wait("the save", "document.querySelector('.edit-state').textContent === 'Saved' && !document.querySelector('.file-tab.dirty')").await;
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "\u{feff}你好\r\nSecond\r\n"
    );
    assert_eq!(page.eval(can_close).await, true);

    // An external write and refresh must not silently rebase the draft.
    page.eval("draft.select(); true").await;
    page.call("Input.insertText", json!({"text": "my draft"}))
        .await;
    std::fs::write(&file, "outside edit").unwrap();
    page.eval("reloadFiles()").await;
    page.eval("document.querySelector('.file-edit-bar [aria-label=\"Save\"]').click(); true")
        .await;
    page.wait("the conflict", "document.querySelector('.file-note')?.textContent.includes('changed on disk') && draft.value === 'my draft'").await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "outside edit");
    page.eval("window.confirm = () => true; document.querySelector('.file-edit-bar .ghost').click(); true").await;
    page.wait(
        "the current file",
        "shown(byId('edit-file')) && byId('file-view').textContent.includes('outside edit')",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_is_empty_or_opens_the_most_recent_session_with_its_project() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let dir = TempDir::new("web-browser-resume");
    let project = dir.0.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("work.txt"), "project file").unwrap();
    std::fs::write(dir.workspace().join("unrelated.txt"), "startup file").unwrap();
    let status = Command::new("git")
        .args(["init", "-q", "-b", "topic"])
        .current_dir(&project)
        .status()
        .unwrap();
    assert!(status.success());
    let web = start_in(dir, |_, _| {}).await;
    let browser = Browser::launch(PathBuf::from(program), "web-browser-resume");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("showPanel('files'); true").await;
    assert_eq!(
        page.eval(
            "!state.workspace && !state.current && !folderItems().length && \
             !treeNames().length && !byId('git-body').textContent && !shown(byId('status-git')) && \
             !requests.some(r => ['GET /api/files', 'GET /api/git/changes'].includes(r.what))"
        )
        .await,
        true
    );
    page.screenshot("workspace-empty").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait(
        "the project picker",
        "byId('workspace-dialog').open && byId('ws-path').value",
    )
    .await;
    page.eval("byId('ws-cancel').click(); true").await;
    assert_eq!(page.eval("api('/sessions')").await, json!([]));
    page.eval("byId('new-session').click(); true").await;
    page.wait(
        "the reopened picker",
        "byId('workspace-dialog').open && !shown(byId('ws-add'))",
    )
    .await;
    page.eval(&format!(
        "byId('ws-path').value = {}; byId('ws-use').click(); true",
        json!(project)
    ))
    .await;
    page.wait(
        "a session in the chosen project",
        "currentInfo()?.workspace.endsWith('project') && !!treeButton('work.txt')",
    )
    .await;
    let recent = page.eval("state.current").await;
    page.eval("api('/sessions/' + state.current + '/title', {method:'PUT', body: JSON.stringify({title:'Resume here'})})").await;
    // A different project was browsed last and has a newer creation, but
    // the first session was updated more recently. Avoid a wall-clock sleep.
    page.eval(&format!(
        "changeWorkspace({{root: {}}})",
        json!(web.dir.workspace())
    ))
    .await;
    page.eval("api('/sessions', {method:'POST'})").await;
    page.call("Page.navigate", json!({"url": "about:blank"}))
        .await;
    web._kernel.shutdown().await.unwrap();
    let log = web
        .dir
        .sessions()
        .join(format!("{}.jsonl", recent.as_str().unwrap()));
    std::fs::File::options()
        .write(true)
        .open(log)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
        .unwrap();

    let web = start_in(web.dir, |_, _| {}).await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait(
        "the latest session, its files and its Git branch",
        "connected() && headTitle() === 'Resume here' && state.sessions.length === 2 && \
         byId('status-root').textContent === 'project' && byId('tree-root').textContent === 'project' && \
         treeNames().join() === 'work.txt' && byId('status-git').textContent === 'topic ● 1' && \
         !!changeButton('work.txt') && !byId('input').disabled",
    ).await;
    assert_eq!(page.eval("state.current").await, recent);
    page.screenshot("workspace-reopened").await;

    // Once the latest project is gone the next available session wins.
    page.call("Page.navigate", json!({"url": "about:blank"}))
        .await;
    web._kernel.shutdown().await.unwrap();
    // Windows can still hold the project directory briefly after shutdown.
    // Only retry a sharing violation while moving this test fixture.
    let moved = web.dir.0.join("moved");
    let deadline = Instant::now() + Duration::from_secs(2);
    while let Err(error) = std::fs::rename(&project, &moved) {
        if !cfg!(windows) || error.raw_os_error() != Some(32) || Instant::now() >= deadline {
            panic!("could not move the test project: {error}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let web = start_in(web.dir, |_, _| {}).await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait(
        "the next available session",
        "connected() && currentInfo()?.workspace.endsWith('workspace') && \
         treeNames().join() === 'unrelated.txt' && !changeButton('work.txt')",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_save_refreshes_git_even_during_an_older_refresh() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-save-git").await;
    let workspace = web.dir.workspace();
    std::fs::write(workspace.join("notes.txt"), "before\n").unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
            ])
            .args(args)
            .current_dir(&workspace)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "-q", "-b", "trunk"]);
    git(&["add", "notes.txt"]);
    git(&["commit", "-q", "-m", "add notes"]);

    let browser = Browser::launch(PathBuf::from(program), "web-browser-save-git");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("showPanel('files'); true").await;
    page.wait(
        "a clean repository",
        "treeButton('notes.txt') && byId('status-git').textContent === 'trunk' && \
         byId('git-body').textContent.includes('No changes')",
    )
    .await;
    page.eval("treeButton('notes.txt').click(); true").await;
    page.wait("an editable file", "shown(byId('edit-file'))")
        .await;
    page.eval(
        "byId('edit-file').click(); window.draft = document.activeElement; draft.select(); true",
    )
    .await;
    page.call("Input.insertText", json!({"text": "after!\n"}))
        .await;
    assert_eq!(
        page.eval(
            "byId('status-git').textContent === 'trunk' && !changeButton('notes.txt') && \
                   !treeButton('notes.txt').querySelector('.badge-status')"
        )
        .await,
        true
    );

    // Hold a real, clean Git listing until the post-save one has arrived.
    page.eval(
        r#"{
        const original = window.fetch;
        window.fetch = async (path, options) => {
            if (path !== '/api/git/changes') return original(path, options);
            window.fetch = original;
            const response = await original(path, options);
            await new Promise(resolve => { window.releaseGit = resolve; });
            return response;
        };
        window.oldGit = loadGit();
        true
    }"#,
    )
    .await;
    page.wait("the pre-save Git response", "!!window.releaseGit")
        .await;
    page.eval("document.querySelector('.file-edit-bar [aria-label=\"Save\"]').click(); true")
        .await;
    page.wait(
        "the post-save Git count",
        "document.querySelector('.edit-state').textContent === 'Saved' && \
         byId('status-git').textContent === 'trunk ● 1'",
    )
    .await;
    page.wait(
        "the post-save Git listing",
        "changeButton('notes.txt')?.querySelector('.badge-status')?.textContent === 'M' && \
         treeButton('notes.txt')?.querySelector('.badge-status')?.textContent === 'M'",
    )
    .await;
    page.eval("releaseGit(); oldGit").await;
    assert_eq!(page.eval("!!changeButton('notes.txt')").await, true);
    page.screenshot("workspace-save-git").await;

    page.eval("changeButton('notes.txt').click(); true").await;
    page.wait(
        "the saved diff",
        "byId('file-view').textContent.includes('+after!')",
    )
    .await;
    page.eval("treeButton('notes.txt').click(); true").await;
    page.wait("the open editor", "shown(draft)").await;

    // Saving the original contents again should clear the modification.
    page.eval("draft.focus(); draft.select(); true").await;
    page.call("Input.insertText", json!({"text": "before\n"}))
        .await;
    page.eval("draft.dispatchEvent(new KeyboardEvent('keydown', {key:'s', ctrlKey:true})); true")
        .await;
    page.wait(
        "a clean working tree after the second save",
        "document.querySelector('.edit-state').textContent === 'Saved' && \
         byId('status-git').textContent === 'trunk' && !changeButton('notes.txt') && \
         byId('git-body').textContent.includes('No changes') && \
         treeButton('notes.txt') && !treeButton('notes.txt').querySelector('.badge-status')",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_of_several_folders_is_shown_in_the_browser() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-folders").await;
    let workspace = web.dir.workspace();
    std::fs::write(workspace.join("here.txt"), "the first folder").unwrap();
    // A second folder, a repository on its own branch.
    let other = web.dir.0.join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("there.txt"), "the second folder").unwrap();
    let output = Command::new("git")
        .args(["init", "-q", "-b", "side"])
        .current_dir(&other)
        .output()
        .unwrap();
    assert!(output.status.success(), "git init: {output:?}");

    let browser = Browser::launch(PathBuf::from(program), "web-browser-folders");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.wait("the status line", "!!state.workspace").await;
    // The folder picker adds the second folder to the workspace.
    page.eval("byId('tree-add').click(); true").await;
    page.wait(
        "the folder picker",
        "byId('workspace-dialog').open && shown(byId('ws-add')) && byId('ws-path').value.endsWith('workspace')",
    )
    .await;
    let other_path = serde_json::to_string(&other.display().to_string()).unwrap();
    page.eval(&format!(
        "byId('ws-path').value = {other_path}; byId('ws-add').click(); true"
    ))
    .await;
    page.wait(
        "the added folder",
        "!byId('workspace-dialog').open && state.workspaceInfo?.folders?.length === 2",
    )
    .await;
    // The active folder did not move; both folders head the tree.
    page.eval("showPanel('files'); true").await;
    page.wait(
        "both folders in the tree",
        "[...document.querySelectorAll('#tree .folder-name')].map((n) => n.textContent).join() === 'workspace,other' && \
         !!treeButton('here.txt') && byId('status-root').textContent.startsWith('2 folders: ') && \
         byId('status-root').textContent.endsWith('workspace')",
    )
    .await;
    // The other folder's files are read from it, without making it active.
    page.eval("document.querySelector('#tree button[data-folder$=\"other\"]').click(); true")
        .await;
    page.wait("the other folder's files", "!!treeButton('there.txt')")
        .await;
    page.eval("treeButton('there.txt').click(); true").await;
    page.wait(
        "the other folder's file",
        "byId('file-view').textContent.includes('the second folder')",
    )
    .await;
    // The same relative name and contents in the active folder must not
    // redirect an edit made in the second folder.
    std::fs::write(workspace.join("there.txt"), "the second folder").unwrap();
    page.eval(
        "byId('edit-file').click(); window.draft = document.activeElement; draft.select(); true",
    )
    .await;
    page.call("Input.insertText", json!({"text": "saved in other"}))
        .await;
    page.eval("document.querySelector('.file-edit-bar [aria-label=\"Save\"]').click(); true")
        .await;
    page.wait(
        "a save to the other folder",
        "document.querySelector('.edit-state').textContent === 'Saved'",
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(other.join("there.txt")).unwrap(),
        "saved in other"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("there.txt")).unwrap(),
        "the second folder"
    );
    page.eval("draft.focus(); draft.select(); true").await;
    page.call("Input.insertText", json!({"text": "pending edit"}))
        .await;
    // Source control names its branch and offers to make it active.
    page.wait(
        "the other folder in source control",
        "!!document.querySelector('#git-body .other-folder') && \
         document.querySelector('#git-body .other-folder').textContent.includes('⎇ side')",
    )
    .await;
    page.eval("document.querySelector('#git-body .other-folder .activate').click(); true")
        .await;
    page.wait(
        "the other folder active",
        "byId('status-root').textContent.endsWith('other') && \
         byId('status-git').textContent.startsWith('side') && \
         state.workspaceInfo.folders.length === 2 && \
         state.workspaceInfo.folders[1].active && \
         !!treeButton('there.txt')?.querySelector('.status-U')",
    )
    .await;
    assert_eq!(
        page.eval(
            "shown(draft) && draft.value === 'pending edit' && \
        document.querySelector('.file-tab.dirty').dataset.key === 'there.txt'"
        )
        .await,
        true
    );
    // The picker remembers the workspace, with its folders.
    page.wait(
        "the remembered workspace",
        "api('/preferences').then((p) => p.recent_workspaces?.[0]?.folders?.length === 2)",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_change_is_undone_from_the_session_header() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-undo").await;
    let file = web.dir.workspace().join("undo.txt");
    let browser = Browser::launch(PathBuf::from(program), "web-browser-undo");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait(
        "the new session",
        "sessionItems().length === 1 && !byId('input').disabled && !shown(byId('session-undo'))",
    )
    .await;
    page.send_message(r#"/call repo.create-file {"path":"undo.txt","content":"u"}"#)
        .await;
    page.wait(
        "the Undo button",
        "idle() && shown(byId('session-undo')) && byId('session-undo').title === 'Undo repo.create-file: undo.txt'",
    )
    .await;
    assert!(file.exists());
    page.screenshot("undo-button").await;
    // Keep the changes response pending while the user opens another session.
    let posts = page
        .eval(
            r#"(async () => {
                const original = state.current;
                const realApi = api;
                const posts = [];
                let release;
                const pending = new Promise(resolve => { release = resolve; });
                api = (path, options) => {
                    if (path === '/sessions/' + original + '/changes') return pending;
                    if (path.endsWith('/undo') && options?.method === 'POST') posts.push(path);
                    return realApi(path, options);
                };
                try {
                    const undo = undoLast();
                    await newSession();
                    release({changes: [{}]});
                    await undo;
                } finally {
                    api = realApi;
                    await openSession(original);
                }
                return posts;
            })()"#,
        )
        .await;
    assert_eq!(posts, json!([]), "switching sessions must abandon undo");
    page.eval("byId('session-undo').click(); true").await;
    page.wait(
        "the undo",
        "!shown(byId('session-undo')) && notices.some((n) => n.startsWith('undid `repo.create-file`: removed undo.txt'))",
    )
    .await;
    assert!(!file.exists());
    // `/undo` with nothing left says so.
    page.send_message("/undo").await;
    page.wait(
        "the refusal",
        "notices.includes('There is no file change to undo in this session.')",
    )
    .await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

/// Standard base64 (as DevTools returns screenshots), without a dependency.
fn base64_decode(text: &str) -> Vec<u8> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut buffer, mut bits) = (0_u32, 0_u32);
    for sextet in text.bytes().filter_map(value) {
        buffer = (buffer << 6) | u32::from(sextet);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    out
}

#[test]
fn base64_decodes_padded_text() {
    assert_eq!(base64_decode("aGVsbG8="), b"hello");
    assert_eq!(base64_decode("UkFI"), b"RAH");
}

/// Clicks the settings tab `tab`.
const TAB: &str = "[...document.querySelectorAll('#settings-tabs button')].find((b) => b.dataset.tab === '{tab}').click(); true";

/// Clicks the settings button labelled `label`.
fn save(label: &str) -> String {
    format!(
        "[...document.querySelectorAll('#settings-actions button')].find((b) => b.textContent === '{label}').click()"
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires public GitHub access and RAH_TEST_BROWSER"]
async fn import_superpowers_from_github_in_settings() {
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-superpowers").await;
    let browser = Browser::launch(
        std::env::var_os("RAH_TEST_BROWSER").unwrap().into(),
        "web-browser-superpowers",
    );
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("connected", "connected()").await;
    page.eval("byId('open-settings').click(); true").await;
    page.wait(
        "settings loaded",
        "!!document.querySelector('#settings-body select')",
    )
    .await;
    page.eval(&TAB.replace("{tab}", "skills")).await;
    page.eval("{ const input = document.querySelector('input[placeholder*=github]'); input.value = input.placeholder; [...byId('settings-body').querySelectorAll('button')].find(b=>b.textContent==='Preview package').click(); true }").await;
    page.wait(
        "pinned skill selection",
        "!!document.querySelector('input[value=\"using-superpowers\"]')",
    )
    .await;
    page.eval("[...byId('settings-body').querySelectorAll('button')].find(b=>b.textContent==='Install selected skills').click(); true").await;
    page.wait("installed bundle", "!![...byId('settings-body').querySelectorAll('button')].find(b=>b.textContent==='Remove package')").await;
    let request = web
        ._kernel
        .handle()
        .waterfall::<rah_api::hooks::ModelBeforeRequest>(Default::default())
        .await
        .unwrap();
    assert!(request.items.iter().any(|item| matches!(item, rah_protocol::ContextItem::System {text} if text.contains("Superpowers startup instructions") && text.contains("obra/superpowers:systematic-debugging"))));
    page.eval("window.confirm=()=>true; [...byId('settings-body').querySelectorAll('button')].find(b=>b.textContent==='Remove package').click(); true").await;
    page.wait("removed bundle", "byId('settings-body').textContent.includes('Removed obra/superpowers.') && !byId('settings-body').textContent.includes('Remove package')").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_manage_skills_in_the_browser() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-skills").await;
    let browser = Browser::launch(PathBuf::from(program), "web-browser-skills");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("connected", "connected()").await;
    page.eval("byId('open-settings').click(); true").await;
    page.wait(
        "settings loaded",
        "!!document.querySelector('#settings-body select')",
    )
    .await;
    page.eval(&TAB.replace("{tab}", "skills")).await;
    page.wait(
        "skills form",
        "!!document.querySelector('#settings-body form')",
    )
    .await;
    page.eval("document.querySelector('[data-feature=skills]').click(); true")
        .await;
    page.wait("skills disabled", "byId('settings-message').textContent === 'skills is off.' && !document.querySelector('#settings-body form')").await;
    page.eval("document.querySelector('[data-feature=skills]').click(); true")
        .await;
    page.wait("skills enabled", "byId('settings-message').textContent === 'skills is on.' && !!document.querySelector('#settings-body form')").await;
    page.eval("{ const f = document.querySelector('#settings-body form'); f.elements.name.value = 'tea-time'; f.elements.text.value = 'Boil water.\\nSteep the tea.'; f.requestSubmit(); true }").await;
    page.wait(
        "skill listed",
        "!!document.querySelector('[aria-label=\"Delete tea-time\"]')",
    )
    .await;
    page.eval("window.confirm = () => false; document.querySelector('[aria-label=\"Delete tea-time\"]').click(); true").await;
    assert_eq!(
        page.eval("byId('settings-message').textContent").await,
        "Added tea-time."
    );
    page.eval("window.confirm = () => true; document.querySelector('[aria-label=\"Delete tea-time\"]').click(); true").await;
    page.wait("skill deleted", "byId('settings-message').textContent === 'Deleted tea-time.' && !document.querySelector('[aria-label=\"Delete tea-time\"]')").await;
    page.wait(
        "empty local skills list",
        "byId('settings-body').textContent.includes('No local skills. Skills installed from repositories appear under Skill packages.')",
    )
    .await;
    assert!(page.errors().is_empty());
}

async fn choose_theme(page: &mut Page, name: &str) {
    page.eval(&format!(
        "byId('theme').value = '{name}'; byId('theme').dispatchEvent(new Event('change')); true"
    ))
    .await;
    page.wait("theme save to finish", "!byId('theme').disabled")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn theme_changes_reach_other_windows_and_preserve_file_contrast() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-themes").await;
    let first = Browser::launch(PathBuf::from(&program), "web-theme-first");
    let second = Browser::launch(PathBuf::from(program), "web-theme-second");
    let mut page = first.page().await;
    let mut peer = second.page().await;
    for window in [&mut page, &mut peer] {
        window
            .call("Page.navigate", json!({ "url": web.url }))
            .await;
        window.wait("the page to connect", "connected()").await;
        window
            .eval("openSettings('features').then(() => true)")
            .await;
    }
    // Relative luminance of the actual token colors on the file background.
    let low_contrast = r#"(() => {
        const rgb = color => color.match(/\d+/g).map(Number);
        const luminance = color => {
            const [r,g,b] = rgb(color).map(n => n/255).map(v =>
                v <= 0.04045 ? v/12.92 : ((v + 0.055)/1.055) ** 2.4);
            return 0.2126*r + 0.7152*g + 0.0722*b;
        };
        const bg = luminance(getComputedStyle(byId('file-view')).backgroundColor);
        const code = codeView('// comment\n#[test]\nfn run() { let n: i32 = 1; print!("ok"); }', 'test.rs');
        code.append(codeView('key = 1', 'test.toml'));
        byId('file-view').append(code);
        const ratios = {};
        for (const token of code.querySelectorAll('[class^="tok-"]')) {
            const fg = luminance(getComputedStyle(token).color);
            ratios[token.className] = (Math.max(bg,fg)+0.05)/(Math.min(bg,fg)+0.05);
        }
        code.remove();
        return Object.keys(ratios).length === 8 && Object.values(ratios).every(r => r >= 4.5)
            ? null : ratios;
    })()"#;
    for name in ["light", "dark", "sepia", "contrast", "midnight", "system"] {
        choose_theme(&mut page, name).await;
        peer.wait(
            "the other window's theme and selector",
            &format!(
                "(document.documentElement.dataset.theme ?? 'system') === '{name}' && \
                 byId('theme').value === '{name}'"
            ),
        )
        .await;
        assert_eq!(peer.eval(low_contrast).await, Value::Null, "{name}");
        if name == "midnight" {
            assert_eq!(
                peer.eval("getComputedStyle(document.body).backgroundColor")
                    .await,
                "rgb(13, 18, 32)"
            );
            // Even a window that missed the notification must not write its
            // stale theme back with the next unrelated preference.
            peer.eval(
                "state.prefs.theme = 'light'; applyTheme(); byId('wrap-files').click(); true",
            )
            .await;
            peer.wait(
                "Wrap to be stored",
                "api('/preferences').then(p => p.wrap_files)",
            )
            .await;
            assert_eq!(
                peer.eval("api('/preferences').then(p => p.theme)").await,
                name
            );
            peer.reload().await;
            assert_eq!(
                peer.eval("document.documentElement.dataset.theme").await,
                name
            );
            peer.eval("openSettings('features').then(() => true)").await;
        }
    }
    let stored = page.eval("api('/preferences')").await;
    assert!(stored.get("theme").is_none());
    assert_eq!(stored["wrap_files"], true);
    assert!(page.errors().is_empty() && peer.errors().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn theme_save_failure_restores_the_selector_and_warns() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start_with("web-theme-failure", |distribution, _| {
        assert!(distribution.set_config("storage-fs", "max_value_bytes", json!(1)));
    })
    .await;
    let browser = Browser::launch(PathBuf::from(program), "web-theme-failure");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("openSettings('features').then(() => true)").await;
    choose_theme(&mut page, "midnight").await;
    assert_eq!(page.eval("byId('theme').value").await, "system");
    assert_eq!(
        page.eval("document.documentElement.hasAttribute('data-theme')")
            .await,
        false
    );
    assert_eq!(
        page.eval(
            "shown(byId('settings-message')) && \
             byId('settings-message').textContent.includes('Theme could not be saved')"
        )
        .await,
        true
    );
    assert!(page.errors().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_save_and_clear_compact_trigger_percent() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-compact-percent").await;
    let browser = Browser::launch(PathBuf::from(program), "web-compact-percent");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("openSettings('features').then(() => true)").await;
    page.wait("the compaction field", "!!byId('compact-trigger-percent')")
        .await;

    let config_path = common::config_file(&web.dir);
    for (input, expected) in [("75", Some("trigger_percent = 75")), ("", None)] {
        page.eval(&format!(
            "{{ byId('compact-trigger-percent').value = '{input}'; {}; true }}",
            save("Save compaction")
        ))
        .await;
        page.wait(
            "the saved compaction settings",
            "byId('settings-message').textContent",
        )
        .await;
        assert_eq!(
            page.eval("byId('settings-message').textContent").await,
            "Compaction saved."
        );
        assert_eq!(
            page.eval("byId('compact-trigger-percent').value").await,
            input
        );
        let file = std::fs::read_to_string(&config_path).unwrap();
        match expected {
            Some(setting) => assert!(file.contains(setting), "{file}"),
            None => assert!(!file.contains("trigger_percent"), "{file}"),
        }
    }
    assert!(page.errors().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_change_the_model_assistant_tools_and_loop_in_the_browser() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-settings").await;
    let browser = Browser::launch(PathBuf::from(program), "web-browser-settings");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait("the session", "!byId('input').disabled").await;

    // Model: a new label for the mock model takes effect on the next turn.
    page.eval("byId('open-settings').click(); true").await;
    page.wait(
        "the model form",
        "byId('settings-dialog').open && !!document.querySelector('#settings-body select')",
    )
    .await;
    page.screenshot("settings-model").await;
    assert_eq!(
        page.eval("document.querySelector('#settings-body select').value")
            .await,
        "model-mock"
    );
    page.eval(&format!(
        "{{ document.querySelector('#settings-body input').value = 'Z'; {}; true }}",
        save("Save model")
    ))
    .await;
    page.wait(
        "the saved model",
        "byId('settings-message').textContent === \
         'Model saved. Reconnected: Mock (for testing) as model-mock. The next message uses it.'",
    )
    .await;
    // The reconnect is also shown under the conversation, until the next turn.
    assert_eq!(
        page.eval("byId('notice-text').textContent").await,
        "Reconnected: Mock (for testing) as model-mock. The next message uses it."
    );
    page.send_message("/notool hi").await;
    page.wait(
        "the new label",
        "idle() && transcript().includes('[Z] you said: hi')",
    )
    .await;
    assert_eq!(page.eval("byId('notice').hidden").await, true);

    // A model that cannot start is reported, and the old one keeps working.
    page.eval(&format!(
        "{{ const kind = document.querySelector('#settings-body select'); kind.value = 'model-llamacpp'; \
         kind.dispatchEvent(new Event('change')); \
         document.querySelector('#settings-body input').value = 'ftp://example.com'; {}; true }}",
        save("Save model")
    ))
    .await;
    page.wait(
        "the refused model",
        "byId('settings-message').classList.contains('bad') && \
         byId('settings-message').textContent.includes('was kept')",
    )
    .await;
    assert_eq!(
        page.eval("byId('status-model').textContent").await,
        "model-mock"
    );

    // Assistant: the system prompt is saved; other options are kept.
    page.eval(&TAB.replace("{tab}", "assistant")).await;
    page.wait(
        "the assistant form",
        "!!document.querySelector('#settings-body textarea')",
    )
    .await;
    page.screenshot("settings-assistant").await;
    page.eval(&format!(
        "{{ document.querySelector('#settings-body textarea').value = 'Be brief.'; byId('assistant-history-tokens').value = '32768'; {}; true }}",
        save("Save assistant")
    ))
    .await;
    page.wait(
        "the saved assistant",
        "byId('settings-message').textContent === 'Assistant saved.'",
    )
    .await;
    let context = page
        .eval(
            "api('/plugins').then((list) => list.find((p) => p.kind === 'context-default').config)",
        )
        .await;
    assert_eq!(context["system"], "Be brief.", "{context}");
    assert_eq!(context["max_history_tokens"], 32768, "{context}");
    assert!(context.get("max_chars").is_none());
    assert!(context.get("max_items").is_none());
    assert!(context["memory_dir"].is_string(), "{context}");

    // Permissions: one mode for every tool (the base's is `full`), and a
    // choice per tool under "Advanced"; turn `echo` off; the default choice
    // shows what applies.
    page.eval(&TAB.replace("{tab}", "tools")).await;
    page.wait(
        "the tools form",
        "!!document.querySelector('#settings-body select[data-tool=\"echo\"]')",
    )
    .await;
    assert_eq!(page.eval("byId('permissions-mode').value").await, "full");
    page.screenshot("settings-tools").await;
    let choice = |tool: &str| {
        format!("document.querySelector('#settings-body select[data-tool=\"{tool}\"]')")
    };
    assert_eq!(
        page.eval(&format!("{}.options[0].textContent", choice("echo")))
            .await,
        "Default (allowed)"
    );
    assert_eq!(
        page.eval(&format!("{}.options[0].textContent", choice("repo.patch")))
            .await,
        "Default (allowed)"
    );
    page.eval(&format!(
        "{{ {}.value = 'deny'; {}; true }}",
        choice("echo"),
        save("Save permissions")
    ))
    .await;
    page.wait(
        "the saved tools",
        "byId('settings-message').textContent === 'Permissions saved.'",
    )
    .await;
    page.send_message(r#"/call echo {"text":"hello"}"#).await;
    page.wait(
        "the disabled tool to be absent from the model catalog",
        "idle() && transcript().includes('is not offered')",
    )
    .await;
    let policy = page
        .eval("api('/plugins').then((list) => list.find((p) => p.kind === 'policy-authority').config)")
        .await;
    assert_eq!(policy["decisions"]["echo"], "deny", "{policy}");
    assert_eq!(
        policy["tools"]["repo.*"], "read",
        "assignments are kept: {policy}"
    );

    // A mode is the `permissions` key of rah.toml.
    page.eval(&TAB.replace("{tab}", "tools")).await;
    page.wait("the permissions form", "!!byId('permissions-mode')")
        .await;
    page.eval(&format!(
        "{{ byId('permissions-mode').value = 'auto-edit'; {}; true }}",
        save("Save permissions")
    ))
    .await;
    page.wait(
        "the saved mode",
        "byId('settings-message').textContent === 'Permissions saved.'",
    )
    .await;
    let policy = page
        .eval("api('/plugins').then((list) => list.find((p) => p.kind === 'policy-authority').config)")
        .await;
    assert_eq!(
        policy["allow"],
        json!(["none", "read", "write"]),
        "{policy}"
    );
    assert_eq!(policy["ask"], json!(["execute"]), "{policy}");
    let file = std::fs::read_to_string(common::config_file(&web.dir)).unwrap();
    assert!(file.contains("permissions = \"auto-edit\""), "{file}");
    assert!(file.contains("echo = \"deny\""), "{file}");

    // Features: a switch applies at once and is kept in rah.toml.
    page.eval(&TAB.replace("{tab}", "features")).await;
    page.wait(
        "the features form",
        "!!document.querySelector('#settings-body input[data-feature=\"todo\"]')",
    )
    .await;
    assert_eq!(
        page.eval(
            "document.querySelector('#settings-body input[data-feature=\"web-search\"]') === null"
        )
        .await,
        true,
        "web search keeps its switch in Permissions"
    );
    page.eval(
        "document.querySelector('#settings-body input[data-feature=\"todo\"]').click(); true",
    )
    .await;
    page.wait(
        "the switched feature",
        "byId('settings-message').textContent === 'todo is on.'",
    )
    .await;
    let file = std::fs::read_to_string(common::config_file(&web.dir)).unwrap();
    assert!(file.contains("\"todo\""), "{file}");

    // Web search: one switch mounts the tools and makes the policy ask.
    page.eval(&TAB.replace("{tab}", "tools")).await;
    page.wait(
        "the web search switch",
        "!!byId('web-search-switch') && !byId('web-search-switch').checked",
    )
    .await;
    page.eval("byId('web-search-switch').click(); true").await;
    page.wait(
        "web search on",
        "byId('settings-message').textContent.startsWith('Web search is on.') && \
         byId('web-search-switch').checked && \
         !!document.querySelector('#settings-body select[data-tool=\"web.search\"]')",
    )
    .await;
    page.screenshot("settings-web-search").await;
    let policy = page
        .eval("api('/plugins').then((list) => list.find((p) => p.kind === 'policy-authority').config)")
        .await;
    assert_eq!(policy["decisions"]["web.*"], "ask", "{policy}");
    assert_eq!(policy["decisions"]["echo"], "deny", "{policy}");

    // Display: replies are formatted Markdown by default; the source is
    // untrusted, so HTML stays text and only web links become links.
    page.send_message(
        "/notool intro\n# Title\n**bold** and `code` [ok](https://example.com/a) [bad](javascript:alert(1)) <img src=x onerror=alert(1)>\n\n- one\n- [x] done\n\n| a | b |\n|---|--:|\n| 1 | 2 |\n\n```rust\nfn main() {}\n```",
    )
    .await;
    let reply = "[...document.querySelectorAll('.entry.assistant')].pop()";
    page.wait(
        "the formatted reply",
        &format!("idle() && !!{reply}?.querySelector('.md h1')"),
    )
    .await;
    page.eval("byId('settings-close').click(); true").await;
    page.screenshot("markdown-formatted").await;
    page.eval("byId('open-settings').click(); true").await;
    let formatted = page
        .eval(&format!(
            "(() => {{ const r = {reply}; return {{ strong: r.querySelector('strong')?.textContent, \
             code: r.querySelector('p code')?.textContent, links: [...r.querySelectorAll('a')].map((a) => a.href), \
             images: r.querySelectorAll('img').length, text: r.textContent, items: r.querySelectorAll('li').length, \
             checked: r.querySelector('li.task input')?.checked, cells: r.querySelectorAll('td').length, \
             align: r.querySelector('td:last-child')?.style.textAlign, \
             highlighted: r.querySelectorAll('pre.md-code [class^=tok-]').length }}; }})()"
        ))
        .await;
    assert_eq!(formatted["strong"], "bold", "{formatted}");
    assert_eq!(formatted["code"], "code", "{formatted}");
    assert_eq!(
        formatted["links"],
        json!(["https://example.com/a"]),
        "{formatted}"
    );
    assert_eq!(formatted["images"], 0, "{formatted}");
    // The unsafe link keeps only its label, as text.
    assert!(
        formatted["text"].as_str().unwrap().contains("ok bad <img"),
        "{formatted}"
    );
    assert!(
        formatted["text"]
            .as_str()
            .unwrap()
            .contains("<img src=x onerror=alert(1)>"),
        "{formatted}"
    );
    assert_eq!(formatted["items"], 2, "{formatted}");
    assert_eq!(formatted["checked"], true, "{formatted}");
    assert_eq!(formatted["cells"], 2, "{formatted}");
    assert_eq!(formatted["align"], "right", "{formatted}");
    assert!(
        formatted["highlighted"].as_u64().unwrap() > 0,
        "{formatted}"
    );

    // Display is a section of the Features & display tab.
    page.eval(&TAB.replace("{tab}", "features")).await;
    page.wait(
        "the display form",
        "!!byId('raw-markdown') && !byId('raw-markdown').checked",
    )
    .await;
    page.eval("byId('raw-markdown').click(); true").await;
    page.wait(
        "the raw reply",
        &format!(
            "byId('settings-message').textContent === 'Replies are shown as Markdown source.' && \
             byId('raw-markdown').checked && !byId('raw-markdown').disabled && \
             !{reply}.querySelector('.md') && {reply}.querySelector('pre').textContent.includes('**bold**')"
        ),
    )
    .await;
    let preferences = page.eval("api('/preferences')").await;
    assert_eq!(preferences["raw_markdown"], true, "{preferences}");
    page.eval("byId('raw-markdown').click(); true").await;
    page.wait(
        "the formatted reply again",
        &format!("!!{reply}.querySelector('.md strong')"),
    )
    .await;

    // Loop: switch to plan-and-execute.
    // It is a section of the Model tab.
    page.eval(&TAB.replace("{tab}", "model")).await;
    page.wait("the loop form", "!!byId('loop-kind')").await;
    page.eval(&format!(
        "{{ const kind = byId('loop-kind'); kind.value = 'loop-plan'; \
         kind.dispatchEvent(new Event('change')); {}; true }}",
        save("Save loop")
    ))
    .await;
    page.wait(
        "the new loop",
        "byId('settings-message').textContent === \
         'Loop saved. Switched to loop loop-plan. The next message uses it.' && \
         byId('status-agent').textContent.includes('loop-plan')",
    )
    .await;
    // The switch is also shown under the conversation. The save shows it
    // after the status refresh, so a status poll during the save cannot
    // replace it.
    assert_eq!(
        page.eval("byId('notice-text').textContent").await,
        "Switched to loop loop-plan. The next message uses it."
    );
    let notices = page.eval("notices").await;
    assert!(
        !notices
            .as_array()
            .unwrap()
            .iter()
            .any(|notice| notice.as_str().unwrap_or_default().contains("loop-react")),
        "no switch back to the old loop: {notices:#}"
    );
    page.eval("byId('settings-close').click(); true").await;
    assert_eq!(page.eval("byId('settings-dialog').open").await, false);

    // Save llama.cpp timeouts through the same controls used by Desktop.
    page.eval("byId('open-settings').click(); true").await;
    page.eval(&TAB.replace("{tab}", "model")).await;
    page.eval(&format!(
        "{{ const provider = document.querySelector('#settings-body select'); \
         provider.value = 'model-llamacpp'; provider.dispatchEvent(new Event('change')); \
         const fields = document.querySelectorAll('#settings-body input[type=number]'); \
         [30, 300, 1800].forEach((v, i) => fields[i].value = v); \
         byId('model-context-window').value = '32768'; {}; true }}",
        save("Save model")
    ))
    .await;
    page.wait(
        "the saved llama.cpp model",
        "byId('settings-message').textContent.startsWith('Model saved. Reconnected: llama.cpp')",
    )
    .await;
    let file = std::fs::read_to_string(common::config_file(&web.dir)).unwrap();
    for setting in [
        "connect_timeout_secs = 30",
        "read_timeout_secs = 300",
        "request_timeout_secs = 1800",
        "context_window_tokens = 32768",
    ] {
        assert!(file.contains(setting), "{file}");
    }
    assert_eq!(
        page.eval("byId('context-usage').ariaLabel").await,
        "Context limit 32,768 tokens (manual)"
    );
    page.eval(r#"onEvent(state.current, {type: 'model_usage', usage: {input_tokens: 8192, context_window_tokens: 16384}}); true"#).await;
    assert_eq!(
        page.eval("byId('context-usage').ariaLabel").await,
        "Context 25.0% · 8,192 / 32,768 tokens"
    );

    page.eval("true").await;
    // The refused model configuration answers 400; that network error is
    // expected.
    let unexpected: Vec<_> = page
        .errors()
        .into_iter()
        .filter(|event| {
            let entry = &event["params"]["entry"];
            let refused = entry["text"].as_str().unwrap_or_default().contains("400")
                && entry["url"]
                    .as_str()
                    .unwrap_or_default()
                    .ends_with("/api/settings/model");
            !refused
        })
        .collect();
    assert!(unexpected.is_empty(), "page errors: {unexpected:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_context_limit_is_visible_before_the_first_turn() {
    check_context_limit_before_the_first_turn("llamacpp", None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn compatible_model_context_limit_is_visible_before_the_first_turn() {
    check_context_limit_before_the_first_turn("openai-compatible", Some("llamacpp")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn basalt_context_limit_is_visible_before_the_first_turn() {
    check_context_limit_before_the_first_turn("openai-compatible", None).await;
}

async fn check_context_limit_before_the_first_turn(model: &str, chat_provider: Option<&str>) {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let mut fixture = tokio::task::JoinSet::new();
    let compatible = model == "openai-compatible";
    let basalt = compatible && chat_provider.is_none();
    let runtime_capacity = Arc::new(AtomicU32::new(32_768));
    let reported_capacity = runtime_capacity.clone();
    fixture.spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            let body = match request.split_whitespace().nth(1) {
                Some("/health") => r#"{"status":"ok"}"#.to_owned(),
                Some("/v1/models") if basalt => json!({"data":[
                    {"id":"idle","owned_by":"basalt","status":{"value":"unloaded"},"meta":{"n_ctx":131072}},
                    {"id":"fixture","owned_by":"basalt","status":{"value":"loaded"},"context_length":reported_capacity.load(Ordering::Relaxed)}
                ]}).to_string(),
                Some("/v1/models") if compatible => json!({"data":[
                    {"id":"on-disk","owned_by":"llamacpp","status":{"value":"unloaded"},"context_length":131072},
                    {"id":"fixture","owned_by":"llamacpp","status":{"value":"loaded"}}
                ]}).to_string(),
                Some("/v1/models") => r#"{"data":[{"id":"fixture","meta":{"n_ctx_train":131072}}]}"#.to_owned(),
                Some("/props?model=fixture&autoload=false") if compatible => {
                    json!({"default_generation_settings": {"n_ctx": reported_capacity.load(Ordering::Relaxed)}}).to_string()
                }
                Some("/props?model=fixture") if !compatible => {
                    r#"{"default_generation_settings":{"n_ctx":32768}}"#.to_owned()
                }
                _ => panic!("Unexpected request: {request}"),
            };
            let mut line = String::new();
            while socket.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let web = start_with("web-browser-context-limit", |distribution, _| {
        let mut options = if compatible {
            json!({"base_url": format!("{endpoint}/v1")})
        } else {
            json!({"endpoint": endpoint})
        };
        if let Some(provider) = chat_provider {
            options["provider"] = json!(provider);
        }
        distribution
            .set_model(model, options.as_object().unwrap())
            .unwrap();
    })
    .await;
    let program = PathBuf::from(program);
    let browser = Browser::launch(program.clone(), "web-browser-context-limit");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait(
        "automatic capacity without sending a message",
        "byId('context-usage').ariaLabel === 'Context limit 32,768 tokens (auto)'",
    )
    .await;
    assert_eq!(page.eval("state.current").await, Value::Null);
    assert_eq!(
        page.eval(
            "shown(byId('context-usage')) && byId('context-usage').getBoundingClientRect().right <= byId('status').getBoundingClientRect().right"
        )
        .await,
        true
    );

    if compatible {
        let observer_browser = Browser::launch(program, "web-browser-context-observer");
        let mut observer = observer_browser.page().await;
        observer
            .call("Page.navigate", json!({ "url": web.url }))
            .await;
        observer.wait(
            "the second window to connect and show automatic capacity",
            "connected() && byId('context-usage').ariaLabel === 'Context limit 32,768 tokens (auto)'",
        ).await;
        // Disable the polling and visibility fallbacks in this window.
        observer
            .eval("Object.defineProperty(document, 'hidden', {value:true}); true")
            .await;

        page.eval("newSession().then(() => true)").await;
        let usage = "byId('context-usage').ariaLabel";
        assert_eq!(
            page.eval(&format!(
                "onEvent(state.current, {{type:'model_usage',usage:{{input_tokens:8192}}}}); {usage}"
            ))
            .await,
            "Context 25.0% · 8,192 / 32,768 tokens"
        );
        page.eval("openSettings('model').then(() => true)").await;
        let input = "[...byId('settings-body').querySelectorAll('label')].find((label) => label.querySelector('.label').textContent === 'Context window (tokens)').querySelector('input')";
        let save = "byId('settings-actions').querySelector('button').click()";
        assert_eq!(
            page.eval(&format!("{input}.value = '65,536'; {input}.value"))
                .await,
            "65,536"
        );
        page.eval(&format!("{save}; true")).await;
        page.wait(
            "the saved manual capacity",
            "byId('settings-message').textContent.startsWith('Model saved.') && byId('context-usage').ariaLabel === 'Context 12.5% · 8,192 / 65,536 tokens'",
        )
        .await;
        observer
            .wait(
                "the server to refresh manual capacity in the second window",
                "byId('context-usage').ariaLabel === 'Context limit 65,536 tokens (manual)'",
            )
            .await;
        assert_eq!(page.eval(&format!("{input}.value")).await, "65536");
        let path = common::config_file(&web.dir);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("model = \"openai-compatible\""), "{saved}");
        assert!(saved.contains("context_window_tokens = 65536"), "{saved}");

        page.eval(&format!("{input}.value = '32k'; {save}; true"))
            .await;
        assert_eq!(
            page.eval("byId('settings-message').textContent").await,
            "Enter a whole number from 1 to 4,294,967,295, or leave the context window blank for automatic detection."
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);

        // The provider may answer the first automatic probes without a capacity.
        runtime_capacity.store(0, Ordering::Relaxed);
        page.eval("onEvent(state.current, {type:'model_usage',usage:{input_tokens:8192,context_window_tokens:65536}}); true").await;
        page.eval(&format!("{input}.value = ''; {save}; true"))
            .await;
        page.wait(
            "automatic detection pending after clearing the manual value",
            "byId('settings-message').textContent.startsWith('Model saved.') && byId('context-usage').ariaLabel === 'Detecting context limit…'",
        ).await;
        observer
            .wait(
                "automatic detection pending in the second window",
                "byId('context-usage').ariaLabel === 'Detecting context limit…'",
            )
            .await;
        runtime_capacity.store(16_384, Ordering::Relaxed);
        page.wait(
            "automatic capacity restored by clearing the manual value",
            "byId('settings-message').textContent.startsWith('Model saved.') && byId('context-usage').ariaLabel === 'Context 50.0% · 8,192 / 16,384 tokens'",
        )
        .await;
        observer
            .wait(
                "the server to restore automatic capacity in the second window",
                "byId('context-usage').ariaLabel === 'Context limit 16,384 tokens (auto)'",
            )
            .await;
        assert!(
            !std::fs::read_to_string(path)
                .unwrap()
                .contains("context_window_tokens")
        );
        runtime_capacity.store(0, Ordering::Relaxed);
        page.eval("loadStatus().then(() => true)").await;
        assert_eq!(
            page.eval(usage).await,
            "Context 8,192 tokens · limit not reported"
        );
    }

    fixture.shutdown().await;
    page.eval("loadStatus().then(() => true)").await;
    assert_eq!(
        page.eval("byId('context-usage').ariaLabel").await,
        if compatible {
            "Context 8,192 tokens"
        } else {
            "Context limit unavailable"
        }
    );
    assert_eq!(
        page.eval("byId('context-usage').title.includes('Settings → Model')")
            .await,
        true
    );
}

/// Which column holds each panel, and the tab labels of both columns.
const PLACES: &str = r#"({
  sessions: byId('sessions-panel').parentElement.id,
  files: byId('files-view').parentElement.id,
  plugins: byId('plugins-panel').parentElement.id,
  left: [...byId('left-tabs').querySelectorAll('[data-view]')].map((b) => b.textContent),
  right: [...byId('side-tabs').querySelectorAll('[data-view]')].map((b) => b.textContent),
  leftTabs: shown(byId('left-tabs')),
  sideButton: shown(byId('toggle-side')) && byId('toggle-side').getAttribute('aria-label'),
})"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_ui_layout_plugin_moves_panels_and_the_standard_layout_is_kept_without_one() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-layout").await;
    let browser = Browser::launch(PathBuf::from(program), "web-browser-layout");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    assert_eq!(
        page.eval(PLACES).await,
        json!({
            "sessions": "left", "files": "side", "plugins": "side",
            "left": ["Sessions"], "right": ["Workspace", "Plugins", "Usage", "My plugins"],
            "leftTabs": false, "sideButton": "Workspace",
        })
    );
    assert_eq!(page.eval("shown(byId('sessions-panel'))").await, true);

    let id = rah_api::PluginId::new("my-layout");
    common::mount_layout(
        &web._kernel,
        &id,
        json!({ "left": ["sessions", "plugins"], "right": ["files"] }),
    )
    .await;
    // The page applies the new layout by itself, without a reload.
    page.wait(
        "the pushed layout",
        "byId('plugins-panel').parentElement.id === 'left'",
    )
    .await;
    assert_eq!(
        page.eval(PLACES).await,
        json!({
            "sessions": "left", "files": "side", "plugins": "left",
            "left": ["Sessions", "Plugins"], "right": ["Workspace", "Usage", "My plugins"],
            "leftTabs": true, "sideButton": "Workspace",
        })
    );
    // The left column starts on its first panel; its Plugins tab lists them.
    assert_eq!(page.eval("shown(byId('sessions-panel'))").await, true);
    page.eval("[...byId('left-tabs').querySelectorAll('[data-view]')][1].click(); true")
        .await;
    page.wait(
        "the plugins in the left column",
        "shown(byId('plugins-panel')) && !shown(byId('sessions-panel')) && byId('plugins').rows.length > 0",
    )
    .await;
    page.screenshot("layout-plugins-left").await;

    // Removing the plugin brings the standard layout back, without a reload.
    web._kernel.unmount(&id).await.unwrap();
    page.wait(
        "the standard layout",
        "byId('plugins-panel').parentElement.id === 'side' && byId('left-tabs').hidden",
    )
    .await;

    // Adding and configuring `ui-layout-config` as the Plugins panel does:
    // each change applies in every window at once.
    page.eval(
        "api('/plugins', { method: 'POST', body: JSON.stringify({ kind: 'ui-layout-config', \
         config: { left: ['plugins'], right: ['sessions', 'files'] } }) }); true",
    )
    .await;
    page.wait(
        "the added layout plugin",
        "byId('plugins-panel').parentElement.id === 'left' && byId('sessions-panel').parentElement.id === 'side'",
    )
    .await;
    page.eval(
        "api('/plugins/ui-layout-config/config', { method: 'PUT', body: JSON.stringify({ \
         config: { left: ['files', 'sessions'], right: ['plugins'] } }) }); true",
    )
    .await;
    page.wait(
        "the configured layout",
        "byId('files-view').parentElement.id === 'left' && byId('sessions-panel').parentElement.id === 'left' \
         && byId('plugins-panel').parentElement.id === 'side'",
    )
    .await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_view_is_a_tab_that_follows_turns_and_runs_its_actions() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    // The tests turn `telemetry` and `plugin-builder` on, with their views.
    let web = start("web-browser-views").await;
    let browser = Browser::launch(PathBuf::from(program), "web-browser-views");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    assert_eq!(
        page.eval(
            "[...byId('side-tabs').querySelectorAll('[data-view]')].map((b) => b.textContent)"
        )
        .await,
        json!(["Workspace", "Plugins", "Usage", "My plugins"])
    );
    const TURNS: &str = "[...document.querySelectorAll('.view-values dd')][0]?.textContent";
    page.eval("showPanel('telemetry-log/usage'); true").await;
    page.wait(
        "the usage view",
        &format!("{TURNS} === '0 (0 completed, 0 failed, 0 cancelled)'"),
    )
    .await;

    page.eval("byId('new-session').click(); true").await;
    page.wait(
        "the new session",
        "sessionItems().length === 1 && !byId('input').disabled",
    )
    .await;
    page.send_message("hello").await;
    page.wait(
        "the view to follow the turn",
        &format!("idle() && {TURNS} === '1 (1 completed, 0 failed, 0 cancelled)'"),
    )
    .await;
    page.screenshot("usage-view").await;

    page.eval("[...document.querySelectorAll('.view-panel button')].find((b) => b.textContent === 'Reset').click(); true")
        .await;
    page.wait(
        "the reset",
        &format!(
            "{TURNS} === '0 (0 completed, 0 failed, 0 cancelled)' && \
             document.querySelector('.view-message').textContent === 'Usage sums start again from now.'"
        ),
    )
    .await;
    // A turn this window does not follow: only the provider's `UiChanged`
    // tells the page.
    let handle = web._kernel.handle();
    let other = common::new_session(&handle).await;
    common::turn(&handle, &other, "elsewhere").await;
    page.wait(
        "the pushed change",
        &format!("{TURNS} === '1 (1 completed, 0 failed, 0 cancelled)'"),
    )
    .await;

    // Adding a layout plugin lists every panel it can place.
    page.eval(
        "showPanel('plugins'); byId('add-plugin').click();          byId('editor-kind').value = 'ui-layout-config';          byId('editor-kind').dispatchEvent(new Event('change')); true",
    )
    .await;
    let panels = page
        .wait(
            "the panels you can place",
            "(() => { const lines = [...document.querySelectorAll('.panel-ids div')].map((line) => line.textContent);              return lines.length ? lines : null; })()",
        )
        .await;
    assert_eq!(
        panels,
        json!([
            "sessions Sessions (built-in; now left)",
            "files Workspace (built-in; now right)",
            "plugins Plugins (built-in; now right)",
            "telemetry-log/usage Usage (view of telemetry-log; now right)",
            "plugin-builder/plugins My plugins (view of plugin-builder; now right)",
        ])
    );
    page.screenshot("layout-panels").await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shown_view_follows_the_session_that_is_opened() {
    use rah_api::tools::{Invocation, ToolInvoker};
    use rah_protocol::{ToolCall, ToolCallId, ToolInput, ToolName};
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start_with("web-browser-view-session", |distribution, _| {
        distribution.enable("todo").unwrap();
    })
    .await;
    let handle = web._kernel.handle();
    let planned = common::new_session(&handle).await;
    let empty = common::new_session(&handle).await;
    let outcome = ToolInvoker::new(handle.clone())
        .invoke(
            Invocation {
                session: planned.clone(),
                call: ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new("todo.write"),
                    input: ToolInput(
                        json!({ "todos": [{ "content": "fix", "status": "in_progress" }] }),
                    ),
                },
                cancel: rah_api::CancellationToken::new(),
            },
            || {},
        )
        .await;
    assert!(!outcome.output.is_error, "{:?}", outcome.output);

    let browser = Browser::launch(PathBuf::from(program), "web-browser-view-session");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("showPanel('todo/list'); true").await;
    const BODY: &str = "views.get('todo/list').body.textContent";
    // Each switch renders the view for the session just opened.
    for (session, shown) in [
        (&planned, "[>] fix"),
        (&empty, "No to-do items"),
        (&planned, "[>] fix"),
    ] {
        page.eval(&format!("openSession('{session}'); true")).await;
        page.wait(
            "the view of the opened session",
            &format!("state.current === '{session}' && {BODY}.includes('{shown}')"),
        )
        .await;
    }
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

/// A Python 3 interpreter on PATH, if any.
fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|program| {
        Command::new(program)
            .arg("--version")
            .output()
            .is_ok_and(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).starts_with("Python 3")
            })
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_python_view_takes_a_form_and_a_button_in_the_browser() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let Some(python) = python() else {
        eprintln!("skipped: no Python 3 interpreter on PATH");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-python-view").await;
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/process-plugins/todo_board.py");
    let config = json!({ "program": python, "args": [script.display().to_string()] });
    let plugin =
        rah_plugin_host_process::ProcessPlugin::describe(rah_api::PluginId::new("todo"), &config)
            .await
            .unwrap();
    web._kernel
        .mount(Arc::new(plugin), rah_api::MountOptions::with_config(config))
        .await
        .unwrap();
    let browser = Browser::launch(PathBuf::from(program), "web-browser-python-view");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("showPanel('todo/board'); true").await;
    const BOARD: &str = "document.querySelector('[aria-label=\"To-do\"]')";
    page.wait(
        "the board",
        &format!("{BOARD}.querySelector('.view-body p')?.textContent === '0 item(s).'"),
    )
    .await;
    // An empty item is refused by the plugin and the message says why.
    page.eval(&format!(
        "{BOARD}.querySelector('.view-form button').click(); true"
    ))
    .await;
    page.wait(
        "the refusal",
        &format!(
            "{BOARD}.querySelector('.view-message.bad')?.textContent.includes('type an item first')"
        ),
    )
    .await;
    page.eval(&format!(
        "{BOARD}.querySelector('.view-form input').value = 'water the plants'; \
         {BOARD}.querySelector('.view-form button').click(); true"
    ))
    .await;
    page.wait(
        "the added item",
        &format!(
            "[...{BOARD}.querySelectorAll('.view-list li')].map((li) => li.textContent).join() === 'water the plants' \
             && {BOARD}.querySelector('.view-message').textContent === 'Added “water the plants”.'"
        ),
    )
    .await;
    page.screenshot("python-view").await;
    page.eval(&format!(
        "[...{BOARD}.querySelectorAll('button')].find((b) => b.textContent === 'Clear').click(); true"
    ))
    .await;
    page.wait(
        "the cleared board",
        &format!("{BOARD}.querySelector('.view-body p')?.textContent === '0 item(s).'"),
    )
    .await;
    // The refused empty item is a 400, which the browser logs; nothing else.
    let errors: Vec<_> = page
        .errors()
        .into_iter()
        .filter(|error| {
            let entry = &error["params"]["entry"];
            !(entry["url"]
                .as_str()
                .is_some_and(|url| url.ends_with("/actions/add"))
                && entry["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("400")))
        })
        .collect();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn personal_plugins_are_listed_apart_in_their_own_color() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let node_found = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !node_found {
        eprintln!("skipped: no Node.js on PATH");
        return;
    }
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-browser-personal").await;
    // A personal plugin as `plugin-builder` saves it, mounted the way
    // `mount.toml` says, through the admin service like the Plugins panel.
    let plugin_dir = web.dir.0.join("greeter");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let runtime = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/plugin-builder/src/runtime/rah_plugin.mjs");
    std::fs::copy(runtime, plugin_dir.join("rah_plugin.mjs")).unwrap();
    std::fs::write(
        plugin_dir.join("manifest.json"),
        json!({
            "version": "0.1.0",
            "provides": ["tools"],
            "tools": [{
                "name": "greeter.hello",
                "description": "Greets.",
                "input_schema": { "type": "object" },
                "permission": "none"
            }]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("plugin.mjs"),
        "import { Plugin } from \"./rah_plugin.mjs\";\n\
         const plugin = new Plugin(import.meta.url);\n\
         plugin.tool(\"greeter.hello\", async () => \"hello\");\n\
         plugin.run();\n",
    )
    .unwrap();
    let admin = web._kernel.handle().get(rah_api::admin::ADMIN).unwrap();
    admin
        .mount(rah_api::admin::MountRequest {
            kind: "process".into(),
            id: Some("greeter".into()),
            config: json!({
                "program": "node",
                "args": [plugin_dir.join("plugin.mjs").display().to_string()],
                "cwd": plugin_dir.display().to_string(),
                "personal": true
            }),
            ..Default::default()
        })
        .await
        .unwrap();

    let browser = Browser::launch(PathBuf::from(program), "web-browser-personal");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("byId('status-agent').click(); true").await;
    page.wait(
        "the personal plugin",
        "shown(byId('plugins-panel')) && !!rowOf('greeter')",
    )
    .await;
    // The distribution's plugins come first, then the personal group.
    let layout = page
        .eval(
            "(() => { const rows = [...document.querySelectorAll('#plugins tr')]; \
             const group = (label) => rows.findIndex((row) => row.classList.contains('group') && row.textContent === label); \
             return [group('RAH plugins'), group('Personal plugins'), rows.indexOf(rowOf('policy-authority')), rows.indexOf(rowOf('greeter')), rows.length - 1].join(); })()",
        )
        .await;
    let indices: Vec<i64> = layout
        .as_str()
        .unwrap()
        .split(',')
        .map(|n| n.parse().unwrap())
        .collect();
    let [builtin, personal, policy, greeter, last] = indices[..] else {
        panic!("{layout}");
    };
    assert_eq!(builtin, 0, "{layout}");
    assert!(
        policy > builtin && personal > policy && greeter > personal,
        "{layout}"
    );
    assert_eq!(greeter, last, "{layout}");
    // Tagged, and in the theme's personal color; RAH's own rows are not.
    assert_eq!(
        page.eval("rowOf('greeter').querySelector('.personal-tag').textContent")
            .await,
        "Personal"
    );
    let colors = page
        .eval(
            "(() => { const personal = getComputedStyle(document.documentElement).getPropertyValue('--personal').trim(); \
             const probe = document.createElement('span'); probe.style.color = personal; document.body.append(probe); \
             const expected = getComputedStyle(probe).color; probe.remove(); \
             return [expected, getComputedStyle(rowOf('greeter').cells[0]).color, getComputedStyle(rowOf('policy-authority').cells[0]).color].join('|'); })()",
        )
        .await;
    let colors: Vec<&str> = colors.as_str().unwrap().split('|').collect();
    assert_eq!(colors[0], colors[1], "{colors:?}");
    assert_ne!(colors[0], colors[2], "{colors:?}");
    assert!(
        page.eval("!rowOf('policy-authority').querySelector('.personal-tag')")
            .await
            == true
    );
    page.screenshot("personal-plugins").await;
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_with_large_input_keeps_its_buttons_in_view() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        eprintln!("skipped: set RAH_TEST_BROWSER to a Chromium-based browser to run this test");
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start_with("web-browser-large-approval", |distribution, _| {
        distribution
            .set_permissions(rah_cli::Permissions::Ask)
            .unwrap();
    })
    .await;
    let file = web.dir.workspace().join("large.txt");
    let browser = Browser::launch(PathBuf::from(program), "web-browser-large-approval");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({ "url": web.url })).await;
    page.wait("the page to connect", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait(
        "the new session",
        "sessionItems().length === 1 && !byId('input').disabled",
    )
    .await;
    // Far more input than the window is tall, like a whole plugin.
    let content: String = (0..400).map(|n| format!("line {n}\n")).collect();
    let call = format!(
        "/call repo.create-file {}",
        json!({ "path": "large.txt", "content": content })
    );
    page.send_message(&call).await;
    page.wait("the approval card", "shown(approval())").await;
    // Every button is inside the window and is what a click there hits.
    let reachable = page
        .eval(
            "[...approval().querySelectorAll('.buttons button')].every((button) => { \
               const box = button.getBoundingClientRect(); \
               return box.bottom <= innerHeight && box.right <= innerWidth && box.top >= 0 \
                 && document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2) === button; })",
        )
        .await;
    assert_eq!(reachable, true);
    // The input scrolls inside the card.
    assert_eq!(
        page.eval("(() => { const pre = approval().querySelector('pre'); return pre.scrollHeight > pre.clientHeight; })()")
            .await,
        true
    );
    page.screenshot("large-approval").await;
    page.eval("answer('Allow'); true").await;
    page.wait("the written file", "idle() && !approval()").await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), content);
    let errors = page.errors();
    assert!(errors.is_empty(), "page errors: {errors:#?}");
}

#[tokio::test]
async fn side_question_shortcut_preserves_the_draft_and_the_running_turn() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start_with("web-side-question", |distribution, _| {
        distribution
            .set_permissions(rah_cli::Permissions::Ask)
            .unwrap();
        distribution.set_config("policy-authority", "tools", json!({ "echo": "write" }));
    })
    .await;
    let browser = Browser::launch(PathBuf::from(program), "web-side-question");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url":web.url})).await;
    page.wait("connected", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait("composer", "!!state.current && !byId('input').disabled")
        .await;
    page.send_message("main task").await;
    page.wait("pending approval", "approval() && state.running")
        .await;

    page.eval("byId('input').value = 'main draft'; byId('input').focus(); true")
        .await;
    let key = json!({"type":"rawKeyDown", "key":";", "code":"Semicolon", "modifiers":2, "windowsVirtualKeyCode":186});
    page.call("Input.dispatchKeyEvent", key).await;
    page.wait(
        "the shortcut to focus the side question",
        "byId('side-question-dialog').open && document.activeElement === byId('side-question-input')",
    )
    .await;
    page.eval("byId('side-question-input').value = 'side question marker'; byId('side-question-send').click(); true")
        .await;
    page.wait(
        "an independent reply while the turn is waiting for approval",
        "byId('side-question-answer').textContent.includes('you said: side question marker') && approval() && state.running",
    )
    .await;
    page.call(
        "Input.dispatchKeyEvent",
        json!({"type":"rawKeyDown", "key":"Escape", "code":"Escape", "windowsVirtualKeyCode":27}),
    )
    .await;
    page.wait("the dialog to close", "!byId('side-question-dialog').open")
        .await;
    assert_eq!(page.eval("byId('input').value").await, "main draft");

    page.eval("answer('Allow'); true").await;
    page.wait(
        "the main turn to finish",
        "idle() && transcript().includes('echo returned: main task')",
    )
    .await;
    page.send_message("/btw /call echo {}").await;
    page.wait(
        "the slash command to answer without tools",
        "byId('side-question-dialog').open && byId('side-question-answer').textContent.includes('tool echo is not offered')",
    )
    .await;
    let records = page.eval("api(`/sessions/${state.current}`)").await;
    assert_eq!(records.as_array().unwrap().len(), 5);
    assert!(!records.to_string().contains("side question marker"));
    assert!(
        page.errors().is_empty(),
        "page errors: {:#?}",
        page.errors()
    );
}

#[tokio::test]
async fn enter_steers_the_running_turn_without_answering_its_approval() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start_with("web-steering", |distribution, _| {
        distribution
            .set_permissions(rah_cli::Permissions::Ask)
            .unwrap();
        distribution.set_config("policy-authority", "tools", json!({ "echo": "write" }));
    })
    .await;
    let browser = Browser::launch(PathBuf::from(program), "web-steering");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url":web.url})).await;
    page.wait("connected", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait("composer", "!!state.current && !byId('input').disabled")
        .await;
    page.send_message("first instruction").await;
    let approval = page.wait("a pending approval", "approval()?.id").await;
    page.eval("byId('input').value = 'focus on tests'; byId('input').dispatchEvent(new Event('input')); byId('input').focus(); true").await;
    assert_eq!(page.eval("byId('send').textContent").await, "Steer turn");
    page.call(
        "Input.dispatchKeyEvent",
        json!({"type":"rawKeyDown", "key":"Enter", "code":"Enter", "windowsVirtualKeyCode":13}),
    )
    .await;
    page.wait(
        "the guidance to be pending",
        "!!state.steering && byId('send').disabled",
    )
    .await;
    assert_eq!(page.eval("approval()?.id").await, approval);
    page.eval("answer('Allow'); true").await;
    page.wait(
        "the tool from the steered reply to require separate approval",
        "approval()?.textContent.includes('focus on tests') && byId('input').value === ''",
    )
    .await;
    page.eval("answer('Allow'); true").await;
    page.wait(
        "the same turn to finish",
        "idle() && transcript().includes('echo returned: focus on tests')",
    )
    .await;
    let records = page.eval("api(`/sessions/${state.current}`)").await;
    let records = records.as_array().unwrap();
    let kinds: Vec<_> = records
        .iter()
        .map(|record| record["entry"]["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "turn_started",
            "tool_call",
            "tool_result",
            "user_message",
            "tool_call",
            "tool_result",
            "assistant_message",
            "turn_completed"
        ]
    );
    assert_eq!(records[3]["entry"]["turn"], records[0]["entry"]["turn"]);
    assert_eq!(records[3]["entry"]["input"], "focus on tests");

    page.send_message("another task").await;
    page.wait(
        "the next approval",
        "approval()?.textContent.includes('another task')",
    )
    .await;
    page.eval("byId('input').value = 'keep this draft'; byId('input').dispatchEvent(new Event('input')); byId('send').click(); true").await;
    page.wait("the second guidance to be pending", "!!state.steering")
        .await;
    page.eval("byId('cancel').click(); true").await;
    page.wait(
        "the cancelled turn to leave the draft available",
        "idle() && byId('notice-text').textContent.includes('before confirming')",
    )
    .await;
    assert_eq!(page.eval("byId('input').value").await, "keep this draft");
    assert_eq!(
        page.eval("transcript().includes('keep this draft')").await,
        false
    );
    assert!(
        page.errors().is_empty(),
        "page errors: {:#?}",
        page.errors()
    );
}

#[tokio::test]
async fn composer_recovers_focus_and_preserves_ime_confirmation() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-composer-focus").await;
    let browser = Browser::launch(PathBuf::from(program), "web-composer-focus");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url":web.url})).await;
    page.wait("connected", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait("composer", "!!state.current && !byId('input').disabled")
        .await;
    assert_eq!(page.eval("byId('input').blur(); window.dispatchEvent(new Event('focus')); document.activeElement === byId('input')").await, true);
    assert_eq!(page.eval("byId('session-search').focus(); window.dispatchEvent(new Event('focus')); document.activeElement === byId('session-search')").await, true);
    assert_eq!(page.eval("byId('help-dialog').showModal(); const active = document.activeElement; window.dispatchEvent(new Event('focus')); document.activeElement === active").await, true);
    page.eval(
        "byId('help-dialog').close(); byId('input').focus(); byId('input').value = '中文'; true",
    )
    .await;
    for options in ["isComposing: true", "keyCode: 229"] {
        assert_eq!(page.eval(&format!("byId('input').dispatchEvent(new KeyboardEvent('keydown', {{key: 'Enter', bubbles: true, cancelable: true, {options}}})); byId('input').value === '中文' && !state.busy")).await, true);
    }
    assert!(page.errors().is_empty());
}

#[tokio::test]
async fn composer_arrows_recall_recorded_inputs_and_restore_the_draft() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-composer-history").await;
    let browser = Browser::launch(PathBuf::from(program), "web-composer-history");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url":web.url})).await;
    page.wait("connected", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait("composer", "!!state.current && !byId('input').disabled")
        .await;

    for (index, input) in ["/notool 第一筆", "/notool 第二筆\n下一行"]
        .into_iter()
        .enumerate()
    {
        page.send_message(input).await;
        page.wait(
            "recorded user input",
            &format!(
                "idle() && document.querySelectorAll('#transcript .entry.user').length === {}",
                index + 1
            ),
        )
        .await;
    }
    page.eval(r#"
        window.historySession = state.current;
        window.historyKey = (key, modifiers = {}) => {
            const input = byId('input');
            input.dispatchEvent(new KeyboardEvent('keydown', {key, bubbles: true, cancelable: true, ...modifiers}));
            return input.value;
        };
        window.historyDraft = (text, caret = text.length) => {
            const input = byId('input');
            input.value = text;
            input.setSelectionRange(caret, caret);
            input.dispatchEvent(new Event('input'));
        };
        historyDraft('草稿', 1);
        true
    "#).await;
    for (key, expected) in [
        ("ArrowUp", "/notool 第二筆\n下一行"),
        ("ArrowUp", "/notool 第一筆"),
        ("ArrowUp", "/notool 第一筆"),
        ("ArrowDown", "/notool 第二筆\n下一行"),
        ("ArrowDown", "草稿"),
    ] {
        assert_eq!(page.eval(&format!("historyKey('{key}')")).await, expected);
    }
    assert_eq!(page.eval("byId('input').selectionStart").await, 1);
    assert_eq!(
        page.eval("historyKey('ArrowUp', {isComposing: true})")
            .await,
        "草稿"
    );
    assert_eq!(
        page.eval("historyKey('ArrowUp', {shiftKey: true})").await,
        "草稿"
    );
    assert_eq!(
        page.eval("historyDraft('line one\\nline two', 12); historyKey('ArrowUp')")
            .await,
        "line one\nline two"
    );

    assert_eq!(
        page.eval("historyDraft('/'); historyKey('ArrowUp')").await,
        "/"
    );
    assert_eq!(page.eval("!byId('slash-menu').hidden").await, true);
    page.eval("historyKey('Escape'); byId('input').value = ''; byId('new-session').click(); true")
        .await;
    page.wait(
        "a different session",
        "state.current !== historySession && !byId('input').disabled",
    )
    .await;
    assert_eq!(page.eval("historyKey('ArrowUp')").await, "");
    page.eval("openSession(historySession).then(() => true)")
        .await;
    assert_eq!(
        page.eval("historyKey('ArrowUp')").await,
        "/notool 第二筆\n下一行"
    );
    assert_eq!(
        page.eval("document.querySelectorAll('#transcript .entry.user').length")
            .await,
        2
    );
    assert!(page.errors().is_empty(), "{:?}", page.errors());
}

#[tokio::test]
async fn left_panel_and_transcript_entries_collapse_independently() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-collapse").await;
    let browser = Browser::launch(PathBuf::from(program), "web-collapse");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url":web.url})).await;
    page.wait("connected", "connected() && layout.left.length > 0")
        .await;
    assert_eq!(page.eval("[...document.querySelectorAll('button[data-icon]')].every(b => b.querySelector('svg[aria-hidden=\"true\"] path') && b.getAttribute('aria-label') && b.title) && !shown(byId('cancel')) && !shown(byId('close-all'))").await, true);
    page.eval("window.originalConversationWidth = document.querySelector('.conversation').clientWidth; byId('toggle-left').click(); true").await;
    assert_eq!(page.eval("byId('left').hidden && byId('sessions-splitter').hidden && byId('toggle-left').getAttribute('aria-expanded') === 'false' && document.querySelector('.conversation').clientWidth > originalConversationWidth").await, true);
    page.eval("reloadLayout().then(() => true)").await;
    assert_eq!(page.eval("byId('left').hidden").await, true);
    page.eval("byId('toggle-left').click(); byId('new-session').click(); true")
        .await;
    page.wait("session", "!!state.current && !byId('input').disabled")
        .await;
    page.send_message("hello").await;
    page.wait("completed entries", "idle() && entries().length >= 4")
        .await;
    assert_eq!(page.eval("entries().every(e => [...e.querySelectorAll('.entry-toggle, .fork')].every(b => b.querySelector('svg') && b.getAttribute('aria-label') && b.title))").await, true);
    assert_eq!(page.eval("entries().filter(e => e.classList.contains('collapsed')).length === 1 && entries().find(e => e.classList.contains('collapsed')).querySelector('.meta span').textContent.startsWith('tool call')").await, true);
    page.eval("entries().find(e => e.classList.contains('collapsed')).querySelector('.entry-toggle').click(); true").await;
    page.eval("loadTranscript().then(() => true)").await;
    assert_eq!(
        page.eval("entries().every(e => !e.classList.contains('collapsed'))")
            .await,
        true
    );
    page.eval("entries()[0].querySelector('.entry-toggle').click(); true")
        .await;
    assert_eq!(page.eval("entries()[0].querySelector('.entry-toggle').getAttribute('aria-label').startsWith('Expand record ')").await, true);
    assert_eq!(page.eval("!shown(entries()[0].querySelector('pre')) && entries()[0].querySelector('.entry-toggle').getAttribute('aria-expanded') === 'false' && entries().slice(1).every(e => !e.classList.contains('collapsed'))").await, true);
    page.eval("loadTranscript().then(() => true)").await;
    assert_eq!(
        page.eval("entries()[0].classList.contains('collapsed')")
            .await,
        true
    );
    page.eval("entries().forEach(e => { if (!e.classList.contains('collapsed')) e.querySelector('.entry-toggle').click(); }); true").await;
    assert_eq!(page.eval("entries().every(e => [...e.children].filter(c => !c.classList.contains('meta')).every(c => !shown(c)))").await, true);
    page.eval("entries()[0].querySelector('.entry-toggle').focus(); true")
        .await;
    page.call("Input.dispatchKeyEvent", json!({"type":"keyDown", "key":"Enter", "code":"Enter", "windowsVirtualKeyCode":13, "text":"\r"})).await;
    page.call(
        "Input.dispatchKeyEvent",
        json!({"type":"keyUp", "key":"Enter", "code":"Enter", "windowsVirtualKeyCode":13}),
    )
    .await;
    assert_eq!(page.eval("shown(entries()[0].querySelector('pre')) && entries().slice(1).every(e => e.classList.contains('collapsed'))").await, true);
    page.call(
        "Emulation.setDeviceMetricsOverride",
        json!({"width":500,"height":800,"deviceScaleFactor":1,"mobile":false}),
    )
    .await;
    assert_eq!(
        page.eval("shown(byId('left')) && document.documentElement.scrollWidth <= innerWidth")
            .await,
        true
    );
    // The right column gives way once the page notices the narrow window.
    page.wait("the left drawer alone", "!shown(byId('side'))")
        .await;
    page.eval("byId('toggle-left').click(); true").await;
    assert_eq!(
        page.eval("!shown(byId('left')) && shown(byId('input'))")
            .await,
        true
    );
    // On a narrow window the columns are drawers, one open at a time.
    let drawers = "[shown(byId('left')), shown(byId('side'))]";
    page.eval("byId('toggle-side').click(); true").await;
    assert_eq!(page.eval(drawers).await, json!([false, true]));
    page.eval("byId('toggle-left').click(); true").await;
    assert_eq!(page.eval(drawers).await, json!([true, false]));
    page.eval("sessionItems()[0].click(); true").await;
    page.wait(
        "the drawer to close for the chosen session",
        "!shown(byId('left')) && !byId('input').disabled",
    )
    .await;
    // The header holds the session's title and actions, all within reach.
    assert_eq!(
        page.eval(
            "byId('session-head').closest('header.bar') !== null \
             && byId('open-help').getBoundingClientRect().right <= innerWidth \
             && byId('session-title').getBoundingClientRect().width > 0"
        )
        .await,
        true
    );
    page.eval("byId('session-menu').open = true; true").await;
    page.wait(
        "the session menu inside the window",
        "(() => { const box = document.querySelector('#session-menu .menu-items').getBoundingClientRect(); return box.width > 0 && box.left >= 0 && box.right <= innerWidth; })()",
    )
    .await;
    page.eval("byId('session-menu').open = false; true").await;
    // A wide window brings the right column back.
    page.call(
        "Emulation.setDeviceMetricsOverride",
        json!({"width":1280,"height":800,"deviceScaleFactor":1,"mobile":false}),
    )
    .await;
    page.wait("the right column again", "shown(byId('side'))")
        .await;
    assert!(page.errors().is_empty(), "{:?}", page.errors());
    web._kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn user_message_navigation_tracks_scroll_and_session_changes() {
    let Some(program) = std::env::var_os("RAH_TEST_BROWSER") else {
        return;
    };
    let _one = ONE_BROWSER.lock().await;
    let web = start("web-message-navigation").await;
    let browser = Browser::launch(PathBuf::from(program), "web-message-navigation");
    let mut page = browser.page().await;
    page.call("Page.navigate", json!({"url":web.url})).await;
    page.wait("connected", "connected()").await;
    page.eval("byId('new-session').click(); true").await;
    page.wait(
        "empty session",
        "!!state.current && !byId('input').disabled",
    )
    .await;
    assert_eq!(page.eval("byId('message-nav').hidden").await, true);
    assert_eq!(page.eval("byId('scroll-to-bottom').hidden").await, true);
    let original = page.eval("state.current").await;
    for index in 1..=4 {
        let topic = [
            "Find an older conversation by its contents",
            "Jump to a question without scrolling through every reply",
            "Measure search performance with a larger history",
            "Make the conversation map clearer and easier to use",
        ][index - 1];
        let message = format!(
            "{topic}. {} <img src=x onerror=alert(1)>",
            "Additional detail for this question. ".repeat(45)
        );
        page.send_message(&message).await;
        page.wait(
            "navigation includes the completed turn",
            &format!("idle() && byId('message-anchors').children.length === {index}"),
        )
        .await;
    }
    assert_eq!(
        page.eval("byId('message-anchors').querySelectorAll('img').length")
            .await,
        0
    );
    assert_eq!(
        page.eval("byId('message-anchors').firstChild.title.includes('<img src=x')")
            .await,
        true
    );
    assert_eq!(page.eval("byId('scroll-to-bottom').hidden").await, true);
    page.eval("byId('message-anchors').firstChild.focus(); true")
        .await;
    page.call("Input.dispatchKeyEvent", json!({"type":"keyDown", "key":"Enter", "code":"Enter", "windowsVirtualKeyCode":13, "text":"\r"})).await;
    page.call(
        "Input.dispatchKeyEvent",
        json!({"type":"keyUp", "key":"Enter", "code":"Enter", "windowsVirtualKeyCode":13}),
    )
    .await;
    page.wait(
        "first message selected",
        "byId('message-anchors').firstChild.getAttribute('aria-current') === 'location'",
    )
    .await;
    assert_eq!(page.eval("Math.abs(document.querySelector('#transcript .user').getBoundingClientRect().top - byId('transcript').getBoundingClientRect().top - 12) < 2").await, true);
    assert_eq!(
        page.eval(
            "!byId('message-nav-count') && byId('message-nav').getBoundingClientRect().height <= 35 && getComputedStyle(byId('message-nav')).flexDirection === 'row'"
        )
        .await,
        true
    );
    assert_eq!(page.eval("{ const text = document.querySelector('.message-anchor-text'); getComputedStyle(text).whiteSpace === 'nowrap' && getComputedStyle(text).textOverflow === 'ellipsis' && text.scrollWidth > text.clientWidth && text.getBoundingClientRect().height <= 18 }").await, true);
    assert_eq!(page.eval("{ const cards = byId('message-anchors').children; getComputedStyle(cards[0]).getPropertyValue('--question-color') !== getComputedStyle(cards[1]).getPropertyValue('--question-color') }").await, true);
    assert_eq!(page.eval("getComputedStyle(byId('message-anchors').firstChild).backgroundColor !== getComputedStyle(document.querySelector('#transcript .user')).backgroundColor").await, true);
    assert_eq!(page.eval("byId('message-nav-prev').disabled").await, true);
    page.eval("byId('message-nav-next').click(); true").await;
    page.wait(
        "next question selected",
        "byId('message-anchors').children[1].hasAttribute('aria-current')",
    )
    .await;
    page.eval("byId('message-nav-prev').click(); true").await;
    page.wait(
        "previous question selected",
        "byId('message-anchors').firstChild.hasAttribute('aria-current')",
    )
    .await;

    page.eval("byId('message-anchors').lastChild.click(); true")
        .await;
    page.wait(
        "last message selected",
        "byId('message-anchors').lastChild.getAttribute('aria-current') === 'location'",
    )
    .await;
    assert_eq!(page.eval("byId('message-nav-next').disabled").await, true);
    page.eval("byId('transcript').scrollTop = 0; true").await;
    page.wait(
        "manual scroll updates selection",
        "byId('message-anchors').firstChild.getAttribute('aria-current') === 'location' && shown(byId('scroll-to-bottom'))",
    )
    .await;
    page.screenshot("message-navigation-desktop").await;
    page.eval("document.documentElement.dataset.theme = 'dark'; true")
        .await;
    page.screenshot("message-navigation-dark").await;
    page.eval("document.documentElement.dataset.theme = 'light'; true")
        .await;

    page.eval(
        "window.atEnd = id => {
           const pane = byId(id);
           return pane.scrollHeight - pane.scrollTop - pane.clientHeight < 2;
         };
         byId('scroll-to-bottom').click(); true",
    )
    .await;
    page.wait(
        "jump reaches the end of the last reply and updates navigation",
        "byId('scroll-to-bottom').hidden && atEnd('transcript') &&
         byId('message-anchors').lastChild.hasAttribute('aria-current')",
    )
    .await;

    // The streaming pane scrolls independently of the recorded messages.
    page.eval("showLive('line\\n'.repeat(200)); true").await;
    page.wait(
        "growing output keeps the transcript at the bottom",
        "byId('scroll-to-bottom').hidden && atEnd('transcript') && atEnd('live')",
    )
    .await;
    page.eval("byId('live').scrollTop -= 10; true").await;
    page.wait("reading earlier output", "shown(byId('scroll-to-bottom'))")
        .await;
    assert_eq!(
        page.eval("const reading = byId('live').scrollTop; showLive('more\\n'); byId('live').scrollTop === reading").await,
        true
    );
    page.eval("byId('scroll-to-bottom').click(); showLive('latest\\n'); true")
        .await;
    page.wait(
        "jump resumes following live output",
        "byId('scroll-to-bottom').hidden && atEnd('live')",
    )
    .await;
    page.eval("setRunning(false); byId('transcript').scrollTop = 0; true")
        .await;
    page.wait("jump reappears", "shown(byId('scroll-to-bottom'))")
        .await;

    page.call(
        "Emulation.setDeviceMetricsOverride",
        json!({"width":480,"height":800,"deviceScaleFactor":1,"mobile":false}),
    )
    .await;
    page.eval("hideSide(); setLeftOpen(false); true").await;
    page.wait("navigation is visible on a narrow screen", "byId('message-nav').getBoundingClientRect().height > 0 && byId('message-anchors').clientWidth > 0").await;
    assert_eq!(
        page.eval("byId('message-anchors').scrollWidth > byId('message-anchors').clientWidth")
            .await,
        true
    );
    assert_eq!(
        page.eval("document.documentElement.scrollWidth <= innerWidth")
            .await,
        true
    );
    assert_eq!(
        page.eval(
            "(() => {
               const button = byId('scroll-to-bottom');
               const rect = button.getBoundingClientRect();
               const list = byId('transcript').getBoundingClientRect();
               const x = rect.left + rect.width / 2;
               return Math.abs(x - (list.left + list.width / 2)) < 1 && rect.bottom <= list.bottom &&
                      document.elementFromPoint(x, rect.top + rect.height / 2) === button;
             })()"
        )
        .await,
        true
    );
    page.eval("byId('transcript').scrollTop = byId('transcript').scrollHeight; true")
        .await;
    page.wait(
        "scrolling to the end hides the arrow",
        "byId('scroll-to-bottom').hidden",
    )
    .await;
    page.eval("byId('message-anchors').lastChild.focus(); byId('message-anchors').lastChild.click(); true").await;
    page.wait("last summary visible on a narrow screen", "byId('message-anchors').lastChild.getBoundingClientRect().right <= byId('message-anchors').getBoundingClientRect().right + 1").await;
    assert_eq!(page.eval("byId('message-nav').getBoundingClientRect().height <= 35 && document.querySelector('.message-anchor-text').getBoundingClientRect().height <= 18").await, true);
    page.screenshot("message-navigation-narrow").await;
    page.eval("setLeftOpen(true); byId('new-session').click(); true")
        .await;
    page.wait(
        "new session clears navigation",
        "byId('message-nav').hidden && byId('scroll-to-bottom').hidden && !byId('input').disabled",
    )
    .await;
    page.eval(&format!("openSession({original}).then(() => true)"))
        .await;
    page.wait(
        "restored session restores navigation",
        "byId('message-anchors').children.length === 4",
    )
    .await;
    page.eval("closeSession(); true").await;
    assert_eq!(
        page.eval("byId('message-nav').hidden && byId('message-anchors').children.length === 0")
            .await,
        true
    );
    assert!(page.errors().is_empty(), "{:?}", page.errors());
    web._kernel.shutdown().await.unwrap();
}
