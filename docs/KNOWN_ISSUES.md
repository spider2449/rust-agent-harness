# Known issues

Open problems that are not fixed yet, with what is known about them, so work
can continue on another machine. Remove an entry when it is fixed, and say
in the commit which entry it closes.

## Web browser smoke test expects an old slash-command count

On 2026-12-08, `the_web_ui_works_in_a_real_browser` stopped at the slash-menu
assertion. The test expects 11 commands and Chrome shows 12, including `/btw`
added in `6ffeeacf`. The failure prevents later smoke test steps from running.

## Web DCC feature test needs Python on Windows

On 2026-11-21, `dcc_switch_mounts_and_remembers_the_embedded_plugin`
returned HTTP 400 while enabling Maya because the test process could not
find `python.exe`. When running from a checkout without a bundled runtime,
put an existing Python installation on the test process's PATH.

## Web API group startup test intermittently times out

On Windows on 2026-11-20, `tools_http_instances_are_api_groups_and_only_one_is_connected`
timed out waiting for groups to disconnect during the full `rah-cli --test web`
suite. An immediate isolated run passed. The test mounts its HTTP plugins
after the frontend. The cause of the timing difference is unconfirmed.

## Windows scheduler integration tests can miss expected state transitions

On 2026-11-21, `jobs_run_in_the_background_and_can_be_cancelled` timed out
waiting for a job state in both the workspace suite and an isolated run.
`a_delegate_timeout_withdraws_the_childs_pending_approval` timed out during
the workspace suite and passed in isolation. The causes are unconfirmed.

## Windows process-plugin storage test can time out

`storage_is_kept_in_the_namespace_of_the_plugin_id` timed out on its first
storage request during the workspace suite. The same test binary passed when
run in isolation. The cause is unconfirmed.

## Bundled Rust diagnostics: detached files without a toolchain

- **Seen:** 2026-11-17, Windows x64, bundled rust-analyzer 2026-11-16.
  Direct LSP smoke checks return syntax errors, including with host tools
  removed from PATH. Through RAH, a detached file without a toolchain timed
  out at 15 and 30 seconds.
- **Fixed separately (2026-11-18):** initial empty publications in a Cargo
  project no longer settle while LSP work progress is active. The real
  `rust_first_write_and_correction_through_the_hook` test reports E0308 on
  the first write and clears it on correction, using the bundled server,
  installed toolchain and offline Cargo. The entire publication wait is bounded.
- **Remaining scope:** detached files without a Cargo project/toolchain are
  not established through RAH. Large projects may exceed the configured wait;
  a timeout is unknown, not a clean compilation result.
- **Workaround:** use an explicit offline `cargo check` for project verification.
- **Pending:** explicit detached-file initialization support and validation.
  See [offline packaging](LSP_PACKAGING.md).

## Directed Graphify views: native Desktop inspection pending

- **Seen:** 2026-11-17. The directed renderer is shared by Web and Desktop.
  Headless Edge checks and screenshots cover arrow shapes, keyboard details,
  filters, multiple instances and maximum-size graphs; they do not establish
  native WebView2 inspection.
- **Pending:** inspect the rebuilt Desktop Graphify page for zoom/pan, keyboard
  access, source text copying, level changes and workspace switching. No installed
  application was refreshed. Dense overview graphs remain crowded; use selection,
  relation filters and bounded expansion. Module-only views are unavailable
  without a verified module hierarchy; file summaries omit endpoints lacking a
  source file and disclose their counts. See
  [the directed-view plan](plans/2026-11-17-graphify-readable-directed-views.md).

## Desktop Chinese IME after title-bar activation: manual verification pending

- **Seen:** 2026-11-16. The user reports Chinese composition outside the input
  after losing focus; clicking page content recovers it, but the title bar does not.
- **Mitigation:** defer native WebView focus recovery until the event batch ends,
  retaining recovery across minimize/restore and cancelling it on deactivation.
- **Pending:** real Windows Chinese IME validation after Alt+Tab, title-bar clicks,
  dragging the title bar, and minimize/restore. Deterministic recovery tests do
  not validate the system IME candidate window. See
  [the focus recovery plan](plans/2026-11-16-desktop-activation-focus.md).

## Desktop transcript selection: native verification pending

- **Seen:** 2026-11-17. The user cannot select and copy center-pane text.
- **Mitigation:** limit pointer-triggered native activation to editable elements,
  and preserve selections during automatic composer focus restoration.
- **Pending:** verify drag selection and Ctrl+C in the rebuilt Desktop window,
  including after Alt+Tab, together with Chinese IME recovery. Deterministic
  tests cover focus decisions, not native WebView selection behavior. See
  [the selection plan](plans/2026-11-17-transcript-text-selection.md).

## Graphify: incomplete Python and Qt relationships

- **Reproduced on 2026-11-21:** the managed extractor missed all five
  connection targets in the checked-in synthetic baseline and all 330
  scored napari call sites. The synthetic aliased call and property
  declaration/read were found. CBM 0.12.1 returned four correct synthetic
  callback pairs without line numbers and misresolved the aliased call via
  `unique_name`. See the [reproducible baseline](../examples/graphify/README.md#python-and-qt-navigation-baseline).

- **Reported:** 2026-11-17 in user practical evaluation. The original project
  still awaits a run of the baseline.
- **Missing member access:** the evaluated graph has no reads/writes/attribute
  edges. `mainPage.py:139` reads `switchValue` but has no corresponding edge;
  accesses such as `self.isSetKey` and `partI.swCtl` are also absent.
- **Property classification:** `switchValue` appears as callable
  `.switchValue()` rather than a property, making caller queries misleading.
- **Qt wiring:** `released.connect(self.infoI.selSwCtl_trd)` and
  `triggered.connect(self.menuHelp_triggered)` do not link signals to slots.
  The reported ten connect-related edges point to connect method nodes instead.
  Managed extraction now records individual connection sites and infers
  supported direct and constructor-bound callback targets. Dynamic
  receivers and other unsupported callback forms still have incomplete
  target coverage.
- **Indirect calls:** calls through instance attributes, including
  `self.ik2fk(partI)` and object chains involving `charI.partIs[...]`, are
  largely unresolved. The reported 254 calls concentrate on same-file
  `self.method` and direct calls; counts are specific to that evaluated graph.
- **Decision:** withdraw the reliable code navigation positioning and graph-first
  tool guidance. Retain the integration only as an optional experimental graph
  reference. Use source search and inspection for navigation and verification;
  missing callers or edges never establish absence of use.
- **Partial mitigation:** the managed Python extractor recognizes a direct
  constructor assignment such as `self.callback = self.handle` and emits an
  `INFERRED` call to the same class's method for `self.callback()`. It retains
  the call-site line and skips attributes with multiple observed writes.
  For cross-file calls such as `self.worker.run()` after `self.worker = W()`,
  the managed extractor also handles an unambiguous top-level import such as
  `from worker import Worker as W`. Graphify still requires a unique class,
  an import edge and a matching method. Dynamic dispatch, runtime rebinding
  and more complex receiver chains remain unresolved. Reassessment
  requires representative member-access, property,
  signal/slot and cross-file instance-call fixtures with source-verified results.

## Graphify 0.9.107: UTF-8 BOM Cargo manifests need a compatibility reader

- **Seen:** 2026-11-13 in image-viewer. A leading EF BB BF in Cargo.toml
  makes upstream cargo_introspect's binary tomllib.load fail at line 1,
  column 1; the separate manifest-ingestion path also silently omits pkg_ nodes.
- **Mitigation:** the managed extraction child uses examples/graphify/extract.py
  to read Cargo manifests with utf-8-sig and strip a leading BOM for package
  ingestion. Default child-local PYTHONHASHSEED=0 prevents Graphify re-executing
  itself without the compatibility reader. No source or cached package is edited.
- **Verified:** BOM root/member parser tests, retained pkg_/crate: nodes, the
  RAH managed integration (including invalid TOML rejection), and an installed
  launcher query against image-viewer. Upstream direct CLI calls remain affected;
  recheck both paths before removing the shim after a package upgrade. See
  [the repair report](plans/2026-11-13-graphify-workspace-compatibility.md).

## Graphify 0.9.107: unchanged extraction drops package metadata

- **Seen:** 2026-11-12 during the optional AST-only Graphify evaluation on
  Windows. This is an external evaluation-tool issue, not a RAH runtime failure.
- **Symptom:** repeating `graphify extract` with `--code-only --cargo
  --no-cluster` against unchanged RAH source removed 39 `pkg_*` nodes and
  reduced the edge count by 105. The separate 39 `crate:*` nodes and their
  104 `crate_depends_on` edges remained present.
- **Evidence:** retained exploratory graph snapshots and the result field
  `unchanged_build_drift` are documented in
  [the evaluation report](plans/2026-11-12-graphify-evaluation.md).
  The standalone Python runner has been replaced by
  [native RAH evaluation](plans/2026-11-12-graphify-rah-evaluation.md).
- **Minimal reproduction:** a one-package Cargo fixture loses its `pkg_*`
  node on the second unchanged scan with `--cargo`; the control without that
  flag preserves it. Function replacement and its call edge still update.
- **Open:** determine the affected manifest metadata and upstream cause before
  relying on incremental graphs for dependency analysis. Use source and
  existing architecture tests as the authority; do not infer removed
  dependencies from this graph shrinkage.
- **RAH mitigation:** the managed Graphify MCP launcher builds in fresh staging
  directories and publishes only validated graphs. Native RAH tests confirm
  package metadata survives updates. The upstream incremental issue remains
  reproducible when using Graphify's incremental extraction directly. See
  [automatic indexing](plans/2026-11-12-graphify-auto-index.md).

## Graphify status: current desktop visual verification unavailable

- **Seen:** 2026-11-12 while adding the automatic indexing status page.
- **Environment limit:** Windows Computer Use returned a missing native pipe
  (OS error 2), and no connected browser surfaces were available. An isolated
  background start/stop verification command was rejected by automatic approval
  review (`blocked by policy`) and did not execute.
- **Verified instead:** Node status/protocol tests and the native RAH integration
  test pass, including the authenticated frontend page API, progress, errors,
  notifications, workspace switching and stopped-publisher state. This is not
  a known frontend failure, but current-window pixel verification is pending.
- **Status-bar follow-up:** the real headless Edge test now verifies busy/ready/error
  footer updates, visible click-through and provider removal, with an inspected
  screenshot. Direct inspection of the user's existing desktop window remains
  unavailable. See [the footer report](plans/2026-11-12-graphify-status-bar.md).
- **Follow-up:** restart the existing app to load the installed status-view
  mount, then inspect **Plugins > Plugin pages > Graphify** when UI control is
  available. See [the status implementation report](plans/2026-11-12-graphify-status.md).

## Local repo evaluation: JSON formatting and bounded task completion

- **Seen:** 2026-11-12 in the native RAH Graphify comparison with local
  `ornith-1.5-35b-Q4_K_M.gguf`, thinking enabled, a 1024-token per-request
  output limit and a 120-second turn limit.
- **Symptom:** six completed repo-inspection answers contained correct JSON
  fields inside Markdown fences despite a JSON-only prompt. Two baseline
  authorization turns timed out after reading the correct source. Graphify
  completed four of four turns and baseline two of four, but both methods
  scored zero of four on the strict answer/all-checks rubric. No tool errors
  were recorded; this is not an MCP transport failure.
- **Evidence:** [native evaluation results](plans/2026-11-12-graphify-rah-evaluation.md)
  and the ignored `live_graphify_workspace_evaluation` integration test.
- **Open:** improve output-format compliance and evaluate more representative
  bounded repo tasks before making Graphify a default. Successful harness
  execution is not a quality pass. Model settings and user defaults are unchanged.

## CPU-only 7B JSON integer holdout can reach the turn deadline

The `live_small_model_integer_holdout` benchmark on Windows with llama.cpp
b12658, Qwen2.5-Coder-7B-Instruct Q4_K_M, eight CPU threads, a 4096-token
context and the Qwen3-Coder template reached its 120-second deadline in two
`json.set-integer` samples. One updated the file before the verification
read completed. The other stalled during inference before requesting the
edit. The file was correct in 7 of 8 samples, and 6 of 8 passed end to end.

A focused rerun with the same settings and
`RAH_SMALL_MODEL_CASES=sampling-window,worker-timeout` completed all eight
trials within the deadline. `json.set-integer` passed 4 of 4. Guarded text
edits passed 1 of 4. One failure hit the 256-token tool response cap. The two
earlier turn timeouts did not recur, and their cause is unconfirmed.

## llama.cpp: disabling thinking can add unnecessary tool calls

- **Seen:** 2026-11-11 with ornith-1.5-35b-Q4_K_M.gguf and the optional
  Chat Completions `enable_thinking = false` configuration.
- **Symptom:** a synthetic read-only task explicitly asking for one `fs.read`
  and no other tools instead requested `echo` followed by `fs.read`. The answer
  contained the correct verification code, but the exact tool-plan assertion
  failed in `live_loopback_thinking_mode_comparison`.
- **Measurement:** the initial live comparison failed after 70.83 seconds at
  that assertion. The ignored comparison now records answer correctness and
  exact tool-plan adherence for every probe instead of stopping at a quality
  mismatch. A completed benchmark does not mean all quality probes passed.
- **Follow-up:** a complete rerun passed all four answer/tool-plan probes for
  both modes. This does not erase the first observed extra tool call; it shows
  that the behavior is not consistent across these limited live samples.
- **Broader evaluation:** four work-like synthetic tasks in on/off/off/on
  order (16 turns) passed all strict answer/tool/completion checks for 8/8
  enabled samples and 0/8 disabled samples. Disabled samples included an
  unnecessary `echo`, Markdown instead of required JSON, a wrong timeout
  calculation and one non-timeout incomplete turn. This is a small task set,
  not a population-wide failure rate. See
  `docs/plans/2026-11-11-llm-task-evaluation.md`.
- **Open:** measure representative user tasks before selecting this mode.
  Thinking remains unchanged by default, and existing user configuration is
  never automatically switched. Disabling it is not a guaranteed speedup.
  See `docs/plans/2026-11-11-optional-thinking-mode.md`.

## llama.cpp: model template changes cached prefixes across user turns

- **Seen:** 2026-11-11 with ornith-1.5-35b-Q4_K_M.gguf on the local
  llama-server, using RAH's Chat Completions plugin.
- **Symptom:** a follow-up request with 5363 input tokens reused only 2454
  tokens after the preceding tool-result request had 5331 input tokens.
  The follow-up took 13.03 seconds despite executing no tools.
- **Confirmed:** the served chat template inserts empty `<think>` blocks for
  assistant messages after `last_query_index`, and omits them for messages
  before it. Adding a user message moves this boundary. `/apply-template`
  reproduced a prefix change at an earlier assistant tool-call message with
  otherwise unchanged synthetic history. The exact share of elapsed time
  attributable to this template behavior has not been isolated.
- **Scope:** model-template/cache behavior, not evidence that RAH reordered
  the same history. Reasoning content is deliberately not persisted by RAH.
- **Open:** compare a user-selected template or an explicitly opted-in
  reasoning mode for both cache reuse and answer/tool quality. Do not change
  the server template, replay reasoning text or disable reasoning automatically.
  Measurement: `docs/plans/2026-11-11-rah-turn-latency.md`.

## Windows: sandbox test cannot create a low-integrity token

- **Seen:** 2026-11-11 in the managed Windows development environment while
  running `cargo test --offline -p rah-desktop -p rah-cli --no-fail-fast`.
- **Test:** `sandbox_os::shell_exec_cannot_write_outside_the_workspace`.
- **Symptom:** Windows returns error 87 while setting up the low-integrity
  token. The sandbox plugin fails to start, leaving the shell tool unavailable.
- **Open:** Whether the failure reproduces in a regular Windows terminal.

## Intermittent: "edit and resend" times out in the session browser test

- **Test:** `crates/rah-cli/tests/web_browser.rs`,
  `sessions_are_named_renamed_branched_exported_and_deleted_in_the_browser`,
  step `the edited branch`.
- **Seen:** 2026-10-12, three times locally on Windows 11 with Edge, in about
  20 full runs (`scripts\check.ps1` or `cargo test --workspace`). Never on CI
  (Ubuntu, Chrome) so far. Running the test alone has not reproduced it.
- **Symptom:** the test clicks `edit` on the first user message, sets the
  text and clicks `Send`. The UI should fork before that message, open the
  fork and run the turn (2 entries in a third session). Instead, 30 seconds
  later the page still shows the previous branch (6 entries), no notice was
  shown (`notices: []`) and no turn is running.
- **Ruled out:**
  - Load: it also happened after the browser tests were serialized
    (`ONE_BROWSER` lock), with only one browser running.
  - An error reported by the UI: `resend` reports failures through
    `showNotice`, and no notice appeared.
  - The editor being re-rendered away: the step's `eval` would then have
    thrown (`editor` is null) instead of timing out.
- **Suspects, unconfirmed:** `resend()` in `plugins/frontend-web/assets/app.js`
  returning early (`state.running` still true, or `startTurn` refusing
  because `state.starting` is stuck), or one of its requests (fork, title,
  `/sessions`) never completing. The second fits the symptom better: a
  pending promise shows no notice and changes nothing. `idle()` reads the
  DOM that `setRunning` changes together with `state.running`, so a stuck
  `state.running` would also have failed the previous wait.
- **Diagnostics in place:** a timed-out wait now prints `session`
  (`current`, `running`, `starting`, `workspace`, header title), the session
  list, every page error (uncaught exceptions, console errors, failed
  loads) and `requests`: the page's last 30 requests with their status and
  time, or how long they have been pending. The next failure's output
  should show which of the suspects it is.
- **Not reproduced on 2026-10-13** (Windows 10, Edge): 30 full
  `cargo test --workspace` runs and 10 rounds of three parallel runs of the
  test alone, 60 passes in all. The UI is not changed until a failure shows
  the cause.
- **Not reproduced on 2026-10-14** (Windows 11, Edge, standard user): 11
  full `cargo test --workspace` runs with the browser tests. Those runs did
  find two other intermittent failures, fixed the same day: a `sandbox-os`
  pipe name collision and a refused `storage-fs` rename.
- **Seen again on 2026-11-09** (Windows 10, Edge, v0.45.7 full run), this
  time in `the_web_ui_works_in_a_real_browser`: a wait timed out with the
  page showing "turn failed", the "fork here" control and "cancelled". The
  change under test did not touch `frontend-web`; the test passed three
  times in a row alone right after. The full output was not kept.
- **To reproduce:** run the full suite repeatedly and keep the output, for
  example
  `cargo test --workspace --no-fail-fast 2>&1 | Out-File run.txt`
  with `RAH_TEST_BROWSER` set, then search `run.txt` for `timed out waiting`.

## Setting up another development machine

- **Browser tests** run only when `RAH_TEST_BROWSER` names Chrome, Chromium
  or Edge, for example
  `$env:RAH_TEST_BROWSER = "C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"`.
  `scripts\check.ps1` finds Edge or Chrome on its own.
  `RAH_TEST_SCREENSHOT_DIR` makes them save screenshots of the UI.
- **The first test run after a build** can be much slower on Windows (a
  scan of the new binaries); the browser tests allow 30 seconds per page
  condition and 90 seconds per DevTools command for that.
- **Chrome DevTools startup** intermittently refused the loopback connection
  for `the_context_limit_is_visible_before_the_first_turn` on Windows on
  2026-12-10. Both context-limit tests passed on a rerun with
  `--test-threads=1`.
- **A running `rah` locks `target\debug\rah.exe`,** so `cargo test` fails to
  relink it ("Access is denied"). Stop `rah`, or build the tests elsewhere:
  `$env:CARGO_TARGET_DIR = "target/agent"`.
- **MSVC PDB linking** failed with `LNK1318` for `rah.exe` and `web_browser`
  on Windows on 2026-12-10. Setting `$env:_LINK_ = '/DEBUG:NONE'` for the test
  command bypassed PDB generation and let the browser tests run.
- **Repositories owned by another account** (for example after a Windows
  reinstall) need `git config --global --add safe.directory <path>`. RAH's
  Git tools read that setting since the sandbox passes the home directory.
