# Known issues

Open problems that are not fixed yet, with what is known about them, so work
can continue on another machine. Remove an entry when it is fixed, and say
in the commit which entry it closes.

## Strata can replace a deferred tool call before RAH sees it

On 2026-12-30, local Strata with MiniCPM-o-5_5 Q4_K_M logged six internal
retries for `fs_read` after the model selected only `repo_list` and
`repo_status`. RAH received more directory listings. After three rounds
of repeated results the loop requested a text answer, and Strata reported
an undeclared `write_file` call. No write ran.

The presets now offer `fs.read` alongside the listing tools when it fits,
and the loop can request a text answer once more with tools disabled.
Other deferred tools can still encounter server-side retries. When the
server returns a different valid call without the original rejection, RAH
cannot offer its usual selection example. Naming the required RAH tools
in the user message makes their available schemas explicit for that turn.

## Serial summaries can dominate turn time without appearing in CLI usage

On 2026-12-28 a 420,985-byte history on local Strata Qwen4 triggered 11 sequential
summary requests at 80%. They took 167.2 s of a 173.9 s turn. The 120 s
timeout applies to each summary request separately. The CLI `--summary`
included the full wall time but reported one model request and 2,745
input tokens. Strata reported 95,211 input tokens across 12 requests.
Reopening the session reused the saved summary without generating a new
one. Track summary progress and usage separately from the main response.

With local Strata token counting enabled on the same 420,985-byte fixture,
the complete prompt fit the 80% budget. Strata counted and processed
90,391 tokens. The turn took 86.1 s without a summary and recalled all
five facts. After a CLI restart the next request included the same message
prefix and tool definitions. Strata reported zero cached tokens and took
81.2 s for the turn, compared with 3.8 s when the CLI reused a saved
summary. These are single observations. Check repeated-turn latency as
well as the first response when choosing a history limit.

## Strata Qwen4 can reread an entire prompt after a reasoning response

On 2026-12-28 the local Strata Q4 Lite profile (MTP off) reported zero
cached tokens when the same completed request was submitted again. A new
user turn that included the previous visible answer could reuse the prompt.
Marking a shared prefix with `strata_prefix` did not help the identical
request or the changed final question in the 469- and 3,460-token probes.

On the 420,985-byte fixture above, `effort = "none"` took 79.41 s for
the first turn. The follow-up after restarting the CLI took 0.92 s.
Strata reported 90,417 cached tokens out of 90,448, matching the server's
own timings. Both effort settings recalled all five facts and the corrected
route. These are single samples, with the same conversation and slightly
different workspace paths. The count endpoint was enabled in both runs.

Across six CLI turns per setting, including three fresh file reads, seven
requests extended the previous messages with unchanged tool definitions.
With `none` all seven had cache hits. With `low` each followed a reasoning
response and none had a hit. A separate five-turn read probe with `low`
reported eight hits in nine extensions. Its only miss followed the only
response with a reasoning signal. The Qwen4 template can include reasoning
in the rendered history. RAH retains visible answers and tool records and
does not persist or replay reasoning. The server's exact reuse criteria
remain unverified. Compare both latency and quality before changing effort.

See the [reproduction steps](plans/2026-12-14-review-reliability.md#history-window-comparison).

## Compaction can omit the end of a tool result

On 2026-12-28 a local Strata Qwen4 run executed one Python command that
wrote 60,000 bytes to each stream. The shell preview preserved the first
and last codes from both streams. With the same history and question,
the model recalled all four codes at 80% and at a 60,000-byte trigger.
Neither triggered a summary. Forcing one with a 5,000-byte trigger left
only the first stderr code in the summary request and the answer.
An 8,780-byte `fs.read` result also lost its tail code when summarized
at a 7,000-byte trigger. The session retained both complete results.
`context-compact` takes the first 1,500 characters of the rendered result,
which can discard even the tail preserved by the shell preview.

## Estimated overflow can shorten even a fresh, small file read

In a ten-turn Strata test on 2026-12-28, declaring a 10,000-token window
with an 80% trigger and auto-edit permissions forced frequent compaction.
The assembled request exceeded the estimated budget. Overflow handling
kept a quarter of the tool output budget, leaving only `SCAN` or `SCA`
from 16-byte and 15-byte reads. The model read twice in each case and
still missed the value. Both full values remained in the session.
With the detected 262,144-token window and the same prior conversation
records, both answers included the correct value. One still repeated
the read even though the first result reached the model intact.

## Long local sessions can slow down when history starts sliding

On 2026-12-14, the 0.45.55 Windows build completed 64 consecutive read-only
turns with Qwen4-35B-A3B-Compact on local Strata. Each turn made exactly
one correct file read and returned the expected code. Median elapsed time
was 1.52 s for turns 1-50 and 10.48 s for turns 51-64. Four context items
per turn reach the default 200-item window at this boundary. There were
also isolated slow requests before the boundary. Compilation, packaging
and browser tests overlapped this run. The measurement does not establish
how much time came from request assembly, model processing or system load.

The follow-up [window comparison](plans/2026-12-14-review-reliability.md#history-window-comparison)
reproduced the slowdown at turn 9 with a 32-item window. Grouping cuts
reduced how often the first retained message changed. Some requests
were still slow even when the retained prefix did not move. In both
64-turn reruns, turns 52, 55, 58 and 64 took at least nine seconds
without a window shift. The request hooks took milliseconds. Most of the added time elapsed between the first
model request and the recorded tool call. Provider-side processing and
other GPU work have not been measured separately.

An [offline comparison](plans/2026-12-14-review-reliability.md#request-prefix-comparison)
found that the four slow turn numbers retained the entire preceding
message list with synthetic replies. The sustained read probe now records
per-request prefix lengths and provider-reported cache counts. Actual
cache reuse on those live turns remains unknown.

In a [short live check](plans/2026-12-14-review-reliability.md#local-strata-observations)
with intervening traffic, Strata reported zero cached tokens even for
requests retaining the preceding context. A later idle-start test timed
out at 90 seconds on its first prompt. Strata ultimately recorded 155.2
seconds of prompt processing. Short synthetic follow-ups reused 215–216
tokens when consecutive and zero when another request intervened. Check
first-turn latency and provider traffic before repeating the long comparison.

In a [direct GPU check](plans/2026-12-14-review-reliability.md#rtx-3060-memory-and-pcie-observations)
Strata recorded 196.24 seconds processing 1124 uncached tokens after
the client timed out. With 742 tokens reused, a different 1105-token
prompt took 2.40 seconds to process. The GPU had about 200 MiB free.
The contribution of memory pressure remains unresolved.

After a [reserve comparison and reload](plans/2026-12-14-review-reliability.md#vram-reserve-comparison-after-reload)
the original 2048 MiB profile processed that same 1124-token prompt in
1.10 seconds. A [64-turn run](plans/2026-12-14-review-reliability.md#sustained-check-on-the-restored-profile)
then matched 128 consecutive server requests. Nine first requests retained
the full preceding context but reported zero reuse. Median turn time was
9.70 seconds for these nine versus 1.50 seconds with reuse. Investigate
the missed reuse separately from the earlier first-prompt stall.

The [answer comparison](plans/2026-12-14-review-reliability.md#comparing-answers-with-the-following-request)
found a correlation between the preceding answer's MTP draft counters
and lost reuse. In a second run with different codes and no history cuts,
five of 31 transitions lost reuse. The original exact condition missed
two of them. A broader condition matched all four misses in the final
22 transitions after it was revised. Causation remains unverified.

In a [fresh-load MTP comparison](plans/2026-12-14-review-reliability.md#mtp-comparison-with-identical-synthetic-files)
with the same 32 synthetic turns, disabling MTP avoided all four misses
observed with MTP on. Both runs were correct. Elapsed time was 42.88 s
with MTP off and 65.26 s with it on. Disabling MTP is a candidate
workaround for this workload. Memory availability also changed and
the underlying cause remains open. The original MTP setting was restored.

The [64-turn RAH launcher check](plans/2026-12-14-review-reliability.md#64-turns-with-the-rah-launcher)
with MTP off also retained reuse on all 60 transitions without a cut.
The three turns that dropped history still took 7.68–7.82 seconds.
The [40-item default](plans/2026-12-14-review-reliability.md#comparing-20-and-40-item-steps)
reduced the number of cuts to two on this workload. Each still took about
7.7 seconds. Track these separately from misses with unchanged history.

On 2026-12-28 the read-only `live_sustained_reads` probe compared
`40ebbfd` with the smaller tool catalog on local Strata Qwen4 (MTP off,
code offset 1513, step 40). With 32 history items both runs made 14 correct
reads. At turns 9 and 12, the model reused zero tokens in both runs.
First-request input fell from 4,131 and 4,137 tokens to 1,787 and 1,793.
The slowest turn fell from 4.94 s to 2.76 s. Median turn time rose from
1.32 s to 1.39 s. These prompts name `fs.read` on every turn. General
requests can still need the full catalog, and tasks using deferred tools
can require another selection round. Measure cache reuse and tool calls
alongside elapsed time when comparing workloads.

## Local Qwen4 can use a superseded value when continuing with next

On 2026-12-14 the opt-in [card continuation test](plans/2026-12-14-review-reliability.md#continuing-a-task-after-repeated-changes-and-a-cancellation)
failed at both history steps on Strata. After two network renames, Qwen4
returned Brindleford on `next` despite the retained update to Willowmere.
Asking for the latest network name directly on a branch after the first
card returned Willowmere at both steps. One additional reply included
the word "entrance" after the correct name.

The optional [continuation reminder](plans/2026-12-14-review-reliability.md#continuation-reminder-comparison)
produced the latest name in some runs. In another run the model returned
the old name first, delaying subsequent items by one turn. The final
comparison also saw an early DONE that skipped the last card. The reminder
also increased elapsed time in this test and is disabled by default.

On 2026-12-15 the separate [saved sequence test](plans/2026-12-14-review-reliability.md#repeated-next-commands-with-a-saved-sequence)
passed twice with the experimental To-do sequence reminder. This requires
a saved goal and does not resolve continuation without a list. In earlier
trials the model sometimes saved progress before giving a wrong reply.
Check saved progress if an answer is missing or interrupted. One automatic
planning trial also omitted the initial network name from the saved decisions.
In the [item identity check](plans/2026-12-14-review-reliability.md#preserving-item-identity-and-completed-progress)
one live trial proposed a progress update that differed from the expected
list. The revised reminder passed one rerun. A rejected write preserves
the previous list, but the model may still fail to advance.

In the [eight-card trials](plans/2026-12-14-review-reliability.md#eight-cards-across-three-restarts)
on 2026-12-15, three live variants failed strict checks. In one, Qwen4
claimed that a rejected write had succeeded. In another it completed
Wi-Fi but returned the entrance value. The To-do view and `todo.read`
now [warn about a reply matching another item](CONFIGURATION.md#saved-task-state)
when the value is unambiguous. Free-form replies and answers unrelated
to any saved value can still go undetected. Protected updates now retain
omitted goals and decisions. A supplied replacement can still contain
stale details. In the [separate-status rerun](plans/2026-12-14-review-reliability.md#retaining-the-goal-and-decisions-on-progress-writes)
Qwen4 replied READY to the second correction without calling a tool, so
the old entrance and parking status persisted. Automatic tracking now
[warns about some unsaved corrections](CONFIGURATION.md#saved-task-state).
It cannot detect every phrasing or check the meaning of a replacement.
Check both the reply and the To-do view before continuing.

Protected continuations now [pause on detected missing edits](plans/2026-12-14-review-reliability.md#pausing-after-a-missed-edit).
In the [eight-card rerun](plans/2026-12-14-review-reliability.md#eight-card-rerun-with-the-pause-enabled)
all five continuations preserved the list, including one rejected write.
The strict test still failed because the model gave the wrong answer and
missed the correction. Review the saved list before confirming it,
especially for ambiguous labels or corrections expressed in free text.
After [separating the current value and clarifying edits](plans/2026-12-14-review-reliability.md#separating-the-current-answer-from-the-remaining-list),
the separate-status variant passed twice on 2026-12-15. In the
[remaining eight-card trials](plans/2026-12-14-review-reliability.md#comparing-the-remaining-eight-card-prompts),
the explicit waiting prompt passed once. The original prompt still
failed. A rejected write on turn 7 left Badge pending even though the
reply gave its correct value. Neither warning appeared and the next
reply repeated Saffron. Protected continuations now
[pause on a matching answer after a rejected write](plans/2026-12-14-review-reliability.md#answer-delivered-after-a-rejected-write).
The original prompt still gave premature answers and lost the Locker
label on the rerun, even though all six continuation replies matched.
A later [planning reminder that quotes a completed pair](plans/2026-12-14-review-reliability.md#waiting-for-the-first-continuation)
passed all nine turns twice with the original prompt. Other ways of
describing finished items remain unverified.
In [tests without a saved list](plans/2026-12-14-review-reliability.md#short-continuations-without-a-saved-list),
both `next` and `go on` showed sensitivity to reminder wording. Individual
runs returned stale values, skipped an item or made an extra model request.
After [withholding tools on explicit user instructions](plans/2026-12-14-review-reliability.md#withholding-tools-on-explicit-user-instructions),
both commands passed twice at both window steps with the experimental
reminder enabled. Other phrasings and plans missing from the supplied
history may still leave tools available. The reminder is off by default.
For sequences that require reliable progress, check the saved list and
confirm any corrections before continuing.

## Local Qwen4 sometimes adds explanations or formatting to short answers

In the [2026-12-22 paired comparison](plans/2026-12-14-review-reliability.md#paired-continuation-measurements-on-2026-12-22),
both settings of `continuation_hint` read the correct file on all six
file turns per setting. Every code came with extra prose and a code
fence. Both settings also added backticks to `usize`. The reminder
improved list recall, but exact output still needs checking.

On 2026-12-14 the opt-in [history recall test](plans/2026-12-14-review-reliability.md#recall-at-the-first-history-cut)
failed one of ten exact comparisons on Strata. At the default step of 40,
Qwen4 correctly identified record 10 as absent but added an explanation
before the required `UNKNOWN`. All six visible codes matched exactly.

The [workshop correction test](plans/2026-12-14-review-reliability.md#corrections-during-workshop-planning)
on the same day failed three of 12 strict comparisons. The model returned
`**Norcott**` at both window steps and `**UNKNOWN**` for the check-in room
at step 40. All three answers had the expected content.

On 2026-12-15 the [expanded continuation probe](plans/2026-12-14-review-reliability.md#polite-follow-ups-and-compacted-history)
also saw a premature end message and a recap on `Please continue`.
After a reminder change, one step 20 run of `next` used bold markup
for three values, starting with the first answer before any follow-up.
With a [plain-text reminder from the first turn](plans/2026-12-14-review-reliability.md#plain-text-replies-from-the-first-turn),
neither of two runs reproduced the extra markup. One step 20 `next`
turn still returned DONE early and skipped Foxglove. The reminder is
opt-in and leaves the model's output unchanged.
After adding a [position check](plans/2026-12-14-review-reliability.md#checking-the-last-active-item-before-ending),
two runs passed all 60 comparisons on that task. The hint relies on
the model to distinguish actual answers from other replies. A
[separate probe with explicit pauses](plans/2026-12-14-review-reliability.md#clarifications-edits-and-multiple-cancellations)
covered two clarifications, edits and cancellations. A [follow-up probe](plans/2026-12-14-review-reliability.md#direct-label-questions-without-a-pause-instruction)
also covered direct questions about one named value without a pause
instruction. The [natural edit probe](plans/2026-12-14-review-reliability.md#edits-and-cancellations-without-a-pause-instruction)
covered changes and cancellations of pending labels in a simple list.
[Relative moves, insertions and restoration](plans/2026-12-14-review-reliability.md#moving-inserting-and-restoring-items)
also work for simple labelled sequences. The [supported list formats](CONFIGURATION.md#short-continuation-requests)
include numbered and bulleted rows. Free-form lists, arbitrary
permutations and changes to completed items remain outside the supported
next-value check. During the [default settings review](plans/2026-12-14-review-reliability.md#default-settings-review)
the enabled run passed 30/30 and a repeat passed 29/30. In the repeat,
`next` at window step 20 returned the previous network name despite
answering the direct control question correctly.
After [checking repeated user corrections](plans/2026-12-14-review-reliability.md#repeated-name-changes-in-long-conversations),
two further runs passed 60/60. The checks also cover selected
[Chinese and mixed-language corrections](plans/2026-12-14-review-reliability.md#chinese-and-mixed-language-corrections).
They require visible updates with matching subjects or one of the
[built-in or configured aliases](CONFIGURATION.md#short-continuation-requests). Arbitrary
paraphrases, other translations and missing history remain unsupported.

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

## Setting up another development machine

- **Browser tests** run only when `RAH_TEST_BROWSER` names Chrome, Chromium
  or Edge, for example
  `$env:RAH_TEST_BROWSER = "C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"`.
  `scripts\check.ps1` finds Edge or Chrome on its own.
  `RAH_TEST_SCREENSHOT_DIR` makes them save screenshots of the UI.
- **The first test run after a build** can be much slower on Windows (a
  scan of the new binaries); the browser tests allow 30 seconds per page
  condition and 90 seconds per DevTools command for that.
- **The Web DCC feature test needs Python on Windows.** When testing from a
  checkout without a bundled runtime, make `python.exe` available on the test
  process's PATH. The Maya and Blender feature test passed with Python 3.11.15
  on 2026-12-11.
- **Maya 2025 standalone tests** emitted a socket `ResourceWarning` from
  Autodesk's `CommandPort.py` during teardown on Windows on 2026-12-14.
  Both `test_session` and `test_typed_scene_workflow` passed. The separate
  live comparison using a loopback-only fixture exited without this warning.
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
