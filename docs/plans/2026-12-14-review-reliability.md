# RAH reliability fixes following the 2026-12-14 review

Baseline `f47d3a3`. Keep the kernel, provider wire formats and JSONL schema
unchanged. Use temporary workspaces and mock models. Preserve user edits and
do not commit the changes without authorization.

## Implementation and acceptance

1. **R01 — Effective tool input.** Prepare the call once in ToolInvoker.
   Check the repaired name and input against uncertain calls before starting
   another invocation. Preserve the original request for audit and keep
   policy, admission and cancellation on the existing path. Test both loops
   with identical raw inputs, differently encoded equivalent inputs, changed
   inputs and batched calls. Verify one execution after an uncertain result.
2. **R02 — Git index.** Under the existing write lock, compare the requested
   index entries with HEAD and the working files before staging anything.
   Refuse conflicting staged content, including partial staging. Preserve
   unrelated staged changes. Classify failures after staging conservatively.
   Exercise a real disposable repository, including the initial commit.
3. **R03 — Exact files.** Reject directory prefixes even after removal from
   disk. Validate literal paths against Git's index and HEAD before mutation.
   Test deleted trees, individual deletions and a mixed request where one
   path is invalid. Confirm the index and HEAD remain unchanged on refusal.
4. **R06 — Uncertain outcomes.** Annotate live and rebuilt model results
   without modifying saved output. Warn before retrying a failed turn with
   uncertain or missing results. Verify cancel and explicit continuation,
   ordinary retries and replay. A new explicit turn remains possible.
5. **R04 — Shared sessions.** Add an optional session-provider lease held
   from history loading through terminal persistence and during archive.
   Use nonblocking OS locks for JSONL. Keep side questions read-only and
   independent. Test competing instances, different sessions, release,
   cancellation and archive. Retain the directory lock for atomic appends.
6. **R05 — Fork ancestry.** Inspect headers independently of record bodies
   while holding the writer lock. Refuse deletion if ancestry is unknown.
   Test a broken body, invalid header and unaffected independent branches.
7. **R07 — Delegation.** Bound depth bookkeeping to active delegations with
   drop cleanup on success, error, timeout and cancellation. Verify nested
   limits and that a later independent turn can start from depth zero.

## Closure

Run focused regressions after each change. Update architecture, security and
configuration references for observable behavior. Run formatting, workspace
check and tests, all-feature Clippy, browser retry checks, diff and status
inspection. Record any unresolved failures and distinguish local checks from
live provider validation.

## Sustained validation

The two opt-in tests in `crates/rah-cli/tests/turn_soak.rs` use temporary
workspaces and check log sequence numbers, ownership of each record, matched
tool results and release of session reservations. The live test uses a
loopback Chat Completions endpoint and synthetic files. Set the served model
and port for the local machine. The commands below reproduce the Windows configuration.

```powershell
$env:RAH_SMALL_MODEL = "Qwen4-35B-A3B-Compact"
$env:RAH_SMALL_MODEL_PORT = "8002"
cargo test --offline --locked --workspace --test turn_soak -- --ignored --nocapture --test-threads=1
```

For the mock test alone, run
`cargo test --locked --workspace --test turn_soak concurrent_mock_turns -- --ignored`.

The 0.45.55 run on 2026-12-14 passed both tests. ReAct and Plan each ran
eight concurrent sessions of 64 turns, for 1,024 paired tool results.
The live ReAct session took 252.62 s. All 64 turns read exactly the
requested file once and returned the correct code. The nearest-rank p50
was 1,537 ms, p95 was 10,531 ms and the maximum was 11,285 ms. See
[Known issues](../KNOWN_ISSUES.md#long-local-sessions-can-slow-down-when-history-starts-sliding)
for the latency change and measurement limitations.

The workspace gate passed with 928 tests and 36 ignored, including a
browser suite with 31 passed and one ignored. The two opt-in load tests
and the relocated offline Graphify test ran separately. The portable ZIP
passed CRC verification and all 13,251 files matched staging. The extracted
CLI started and resumed a mock session. Bundled servers returned intentional
diagnostics for TypeScript, JavaScript, Python, C++, C and Rust.

## History window comparison

To vary history length without changing the live prompts, use the same model
and port as above. Run one case at a time. Start with exact trimming and
repeat with `RAH_SOAK_WINDOW_STEP` set to `20`. Use `RAH_SOAK_MAX_ITEMS=200`
and `RAH_SOAK_TURNS=64` to exercise the 200-item fallback window explicitly.

```powershell
$env:RAH_SOAK_TURNS = "16"
$env:RAH_SOAK_MAX_ITEMS = "32"
$env:RAH_SOAK_WINDOW_STEP = "1"
cargo test --offline --locked --workspace --test turn_soak live_sustained_reads -- --ignored --nocapture
```

The probe times the model request hooks across each turn in microseconds.
The tool response interval runs from the request event through the recorded
tool request, including provider streaming, parsing and the log append.
The text interval starts at the request emitting the first visible text
and ends at its first text delta. Both intervals are in milliseconds.
The item count describes the final shaped request, including system notes.
Neither interval isolates device time.

To compare cache reuse at different effort levels on a local server that
supports them, keep the model, turn count, code offset and window fixed.
Run the probe once with `$env:RAH_SOAK_EFFORT = "low"` and again with
`$env:RAH_SOAK_EFFORT = "none"`. Remove the override with
`Remove-Item Env:RAH_SOAK_EFFORT` to use the provider default. The option
affects only `live_sustained_reads`.

`extends_previous=true` means that the model identifier and tool definitions
were unchanged and the new RAH request strictly extended the previous list
of context items. Repeated requests and changed tool catalogs do not qualify.
Compare `cached` with `previous_reasoning`, the preceding response's reasoning
signal. The probe does not capture reasoning text. For these extensions,
`with_cached_tokens` counts positive provider reports and
`missing_cache_count` counts absent reports separately. This comparison
cannot determine whether two server-rendered prompts share a token prefix.

On 2026-12-14 the 16-turn runs on local Strata all returned the correct
code with exactly one read per turn. For the same eight requests after
turn 8, the observations were:

| Window | Grouping | Mean turn time | Median request hook time | Median time to tool request |
| --- | --- | ---: | ---: | ---: |
| 200 items, no cuts yet | Exact | 1.43 s | 2.78 ms | 0.96 s |
| 32 items | Exact | 5.52 s | 2.86 ms | 5.00 s |
| 32 items | Eight-item groups | 3.53 s | 2.75 ms | 3.02 s |

On the 32-item grouped run, turns 9, 11, 13 and 15 paid the larger cost.
The other four turns took 1.46 to 1.54 seconds. The first visible answer
text arrived about 0.3 seconds after the second request in all three cases.
Timing varies with system load and provider behavior.

With the 200-item limit and 20-item groups, both 64-turn runs returned
all 64 correct answers with exactly one correct read each. The first
retained turn changed at turns 51, 56 and 61. The final 14 turns showed:

| Run | Mean latency | Median latency | Median hook time |
| --- | ---: | ---: | ---: |
| Original 0.45.55 | 10.51 s | 10.48 s | Unmeasured |
| Grouped, first run | 7.59 s | 6.85 s | 3.80 ms |
| Grouped, repeat | 5.51 s | 5.39 s | 3.67 ms |

The grouped runs took 251.45 s and 517.66 s overall. The second had
substantial delays before the window filled, despite running separately
from the RAH build and browser tests. Both runs also had slow requests on
turns 52, 55, 58 and 64 without a window shift. These timings describe
this machine and workload. They do not establish an end-to-end speedup.

### Request prefix comparison

The sustained read probe now prints one additional line per model request.
`shared_items` counts equal leading context items in consecutive shaped
requests, including the transition from the previous turn. Compare it with
the **preceding** request's `items`. `tools_changed` compares the ordered
definitions separately. Input, cached input and output counts come from
provider usage events. `None` means unreported. Equal items do not guarantee
equal tokens or cache reuse. The probe retains one request in memory and
prints counts only.

On 2026-12-14 a loopback Chat Completions stub answered the same 64 synthetic
reads twice. It returned an `fs_read` call for each requested file and
echoed the code from each tool result. For each POST, the stub compared
the parsed messages with the preceding message list and compared the
remaining JSON fields separately. All 128 reads and answers were correct.
All non-message fields stayed equal within each run.

| 200-item window | Turns where the previous message list was no longer a prefix |
| --- | --- |
| Exact | 51 through 64, first request only |
| 20-item groups | 51, 56 and 61, first request only |

With grouping, the first requests of turns 52, 55, 58 and 64 retained
all 185, 197, 189 and 193 preceding messages respectively. This checks
RAH's request construction with synthetic replies. The stub performs no
inference. To investigate a slow live turn, compare its first request's
shared items and cached input with the preceding request, then check the
provider's prompt processing time if available.

### Local Strata observations

On 2026-12-14 the live probe used the model and port above. Two complete
turns each read exactly one correct file and returned the correct code.
The run was stopped during turn 3 because other traffic was interleaved.
The table matches the client usage events to local Strata metrics by
order and input and output counts. Each adjacent pair of rows had another
request between them on the server.

| Turn | Request | Shared / preceding items | Input tokens | Cached tokens | Prompt ms | Decode ms |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| 1 | Tool | Initial | 3330 | 0 | 7553 | 1746 |
| 1 | Answer | 2 / 2 | 3384 | 0 | 7628 | 1064 |
| 2 | Tool | 4 / 4 | 3433 | 0 | 7755 | 1600 |
| 2 | Answer | 6 / 6 | 3486 | 0 | 7855 | 909 |

Turn times were 28.13 and 31.85 seconds. Request hooks took 2.40 and
2.75 milliseconds in total per turn. The server reported zero reuse even
as the preceding context stayed intact. This does not establish why reuse
failed or explain all the time outside prompt processing and decoding.

A second run began with an idle server. The very first turn hit the probe's
90-second deadline. Strata eventually reported 155.2 seconds of prompt
processing for 3330 tokens, zero output tokens and no decoding. At
39 seconds the GPU reported 100% utilization and about 98% of its memory
in use. These samples do not identify the cause. No history cut was possible
on this first request. The probe now prints the partial request measurements
on timeout. Do not treat either partial run as a 64-turn comparison.

For a smaller control, four synthetic conversations went directly to
the same loopback Chat Completions endpoint without tools or streaming.
Each used a distinct list prompt, temperature zero and a 12-token output
limit. The follow-up appended the assistant reply and a short user message.
In alternating cases, an unrelated synthetic request ran between the two
messages. The server was idle before each submission.

| Case | Intervening request | Follow-up input | Cached tokens | Prompt ms |
| --- | --- | ---: | ---: | ---: |
| A | No | 231 | 216 | 727 |
| B | Yes | 230 | 0 | 712 |
| C | No | 230 | 215 | 625 |
| D | Yes | 230 | 0 | 1435 |

Interleaving reproduced loss of reuse in this small sample. Prompt times
overlap, so this does not quantify the delay in a long session. For a
future long comparison, first establish a stable first-turn latency and
use an otherwise idle provider throughout the run.

### RTX 3060 memory and PCIe observations

On 2026-12-14, the running Strata process used a 2048-token chunk and
a 2048 MiB VRAM reserve. No settings were changed. Windows GPU Process
Memory reported 10984.8 MiB dedicated and 6774 MiB shared for Strata both
at idle and during a slow request. The engine reported 5593 experts on
the GPU and 4647 on the host. Shared memory alone cannot distinguish
planned host allocations from memory pressure. The whole GPU had about
200 MiB free according to NVIDIA's counters.

The test sent synthetic lists directly to the local Chat Completions API,
with no tools, no streaming, temperature zero and at most five output
tokens. Each new list used a different prefix. Each follow-up appended
the two-token answer and a request to reply with END. The server was
idle before submission. NVML samples cover the whole GPU. Rates are
median receive and transmit readings in MiB/s during the estimated prompt
interval, measured from submission for the server-reported prompt duration.

| Input | Reused | Prompt ms | Samples | PCIe RX | PCIe TX |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 215 | 0 | 1316 | 8 | 8437 | 7955 |
| 232 | 217 | 404 | 3 | 7488 | 7981 |
| 524 | 0 | 1851 | 11 | 9367 | 7751 |
| 541 | 526 | 452 | 3 | 7921 | 8477 |

The next fresh prompt had 1124 tokens. The client timed out at 45 seconds.
Across 262 samples during that interval the median PCIe rates were 5114
MiB/s RX and 8108 MiB/s TX at 50.9 W. The GPU stayed busy and the queue
was empty at the 45-second check. The faster 524-token request had a
higher median receive rate. These samples do not establish PCIe saturation
or a GPU memory eviction.

Strata eventually logged **196.24 seconds** of prompt processing for the
1124-token request, with zero reused tokens and zero output tokens. Once
the server became idle, a separate conversation appended four 88-item
synthetic lists one at a time, retaining each previous reply.

| Input | Reused | Newly processed | Prompt ms | Decode ms |
| ---: | ---: | ---: | ---: | ---: |
| 375 | 0 | 375 | 1802 | 270 |
| 740 | 377 | 363 | 848 | 4038 |
| 1105 | 742 | 363 | 2401 | 308 |
| 1470 | 1107 | 363 | 3164 | 569 |

The 1105-token and 1470-token requests both finished prompt processing
in under four seconds. Total context length alone does not predict this
stall. These direct calls bypassed RAH. The prompts differed and the
slow call outlived its client, so the measurements cannot establish a
size threshold or a speedup.

### VRAM reserve comparison after reload

On 2026-12-14 the RTX 3060 ran three fresh loads, in the order shown.
The original controller served the first case. Separate loopback
controllers used temporary copies of the profile for the other two,
with only one model loaded at a time. All used the same model, MTP
speculation setting of 2, 2048-token chunk and int8 KV. Engine logs
showed that MTP raised the 2048 MiB setting to a 2340 MiB floor.

Each load received five synthetic prompts, each followed by a continuation,
using the direct API settings above. The lists contained 48, 120, 240,
240 and 240 entries. Each entry was `item` followed by its zero-based
index, separated by comma and space. Prompts used distinct prefixes
within a run and the same sequence across loads. All 30 responses
matched the expected OK or END. The table shows median server prompt
times over the three 1124-token fresh inputs and their 1141-token
continuations (1126 tokens reused). Free memory is the minimum sampled
with NVIDIA's command-line utility after those six responses, not a
guarantee of available memory during inference.

| Reserve MiB | Effective floor MiB | GPU experts | Free MiB | Fresh ms | Continuation ms |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 2048 | 2340 | 5604 | 566 | 1060.7 | 170.8 |
| 3072 | 3072 | 4681 | 1293 | 1120.1 | 185.6 |
| 4096 | 4096 | 3415 | 2247 | 1255.9 | 233.7 |

The same first 1124-token prompt that previously stalled took 1100.9 ms
after reloading at the original setting. Increasing the reserve was not
necessary for that recovery. At 3072 MiB the measured free memory grew
by 727 MiB and the median fresh prompt took 5.6% longer. This is a
candidate for a shared GPU, pending sustained use with other applications.
One load per setting cannot separate the effects of load order, changing
desktop activity and learned expert placement. The original controller
reloaded the original profile and its file contents were verified unchanged.

### Sustained check on the restored profile

On 2026-12-14 the original controller loaded the 2048 MiB profile again
(5617 GPU experts, 530 MiB free immediately after loading). With 200
items and a 20-item step, all 64 RAH turns read exactly the requested
file once and returned the correct code. Total time was 194.00 seconds,
p50 1522 ms, p95 9891 ms and maximum 10612 ms. All 128 requests matched
consecutive Strata metrics records by input, reused and output token counts.
The tool definitions stayed equal. All 64 second requests reported reuse.

| First request in a turn | Turns | Median prompt ms | Median turn ms |
| --- | ---: | ---: | ---: |
| Initial request | 1 | 3766.0 | 5547 |
| History cut, zero reuse | 3 | 8320.1 | 9799 |
| Complete preceding prefix, zero reuse | 9 | 8401.2 | 9699 |
| Complete preceding prefix, some reuse | 51 | 360.5 | 1502 |

The cuts were at turns 51, 56 and 61. The other misses occurred at
13, 29, 30, 35, 37, 45, 52, 55 and 64. Turn 58 reused 8046 of 8086
input tokens this time. No intervening requests were observed. Equal
provider-neutral items cannot establish that the provider's rendered
tokens, including the previous generated answer, matched its stored
state. The cause of these nine misses remains open. Only the original
profile was tested for 64 turns.

### Comparing answers with the following request

For the restored profile, pair each second request (the verification
code answer) with the next turn's first request. Omit the three window
cuts. All 60 transitions retained the previous item list and identical
tools. The next input count always equalled the preceding input plus its
output plus 39 tokens. Counts alone cannot show token identity.

Using the previous answer's Strata metrics, compute
`output_tokens - drafts_accepted - drafts_offered / 2` with ordinary
division. The divisor reflects the configured MTP speculation setting
of 2. This is an empirical comparison of server counters, not an API
guarantee. No provider-specific rule runs in the harness.

| Difference | Transitions | Following request's cached tokens | Median prompt ms |
| ---: | ---: | --- | ---: |
| 0 | 29 | Previous input plus output | 358.0 |
| 1 | 22 | Previous input plus output minus one | 371.0 |
| −1 | 9 | Zero | 8401.2 |

The exact −1 condition was identified after inspecting those 60 cases.
In a separate short control, 24 synthetic tool replies and their follow-ups
were submitted directly to Strata. All answers matched, all follow-ups
reported reuse and none met the condition. Two earlier plain-text trials
hit their output limits and were excluded from the tool comparison.

For new codes with unchanged file names and user prompts, set
`RAH_SOAK_CODE_OFFSET=1000`, `RAH_SOAK_TURNS=32`,
`RAH_SOAK_MAX_ITEMS=200` and `RAH_SOAK_WINDOW_STEP=20` before running
`live_sustained_reads`. The offset defaults to zero. The first ten turns
showed a counterexample at turn 3. The previous answer had 8 output tokens,
5 accepted drafts and 7 offered drafts. The difference was −0.5 and the
following request reported zero reuse. After inspecting those ten turns,
the comparison was broadened to any negative difference for turns 11–32.

All 32 turns returned the correct code with exactly one correct read.
The 64 requests matched consecutive server records by input, output and
reused counts. There were no cuts or tool changes. All 31 transitions
again added the preceding output plus 39 tokens. The exact −1 condition
identified turns 17, 27 and 30 but missed turns 3 and 29 (both −0.5).
In the remaining 22 transitions, turns 17, 27, 29 and 30 were the only
negative differences and the only misses. Across the full 32-turn run
the median elapsed time was 12.38 seconds for the five misses and 3.05
seconds for the 26 transitions with reuse. The first turn is separate.

This association is specific to the observed model, server and workload.
It does not establish the cause of a cache miss.

### MTP comparison with identical synthetic files

On 2026-12-14 the RTX 3060 ran the 32-turn offset-1000 test above twice.
Each run started with a fresh model load, a 2048 MiB configured reserve,
int8 KV and a 2048-token chunk. The first used a temporary loopback
controller with `drafting` and `qwen4_mtp_mode` set to `off`. The second
used the restored original controller with MTP and speculation setting 2.
Engine status and startup arguments confirmed the respective modes.
The original profile's SHA-256 was unchanged.

Both runs made 32 correct single reads and returned 32 correct answers.
All 64 requests in each run matched consecutive Strata records, with
equal input and output token counts at each position across runs. No
history cuts or tool changes occurred. Exclude turn 1 when counting
cross-turn misses. Include it in elapsed time and nearest-rank percentiles.
Decode throughput is 1242 output tokens divided by summed server decode
seconds. Model loading is excluded.

| Metric | MTP off | MTP on |
| --- | ---: | ---: |
| Zero reuse on the next turn | 0/31 | 4/31 |
| Uncached input tokens across all requests | 5332 | 26985 |
| Total prompt processing | 20.73 s | 42.18 s |
| Total decoding | 20.65 s | 21.58 s |
| Decode tokens per second | 60.15 | 57.57 |
| Turn p50 | 1.244 s | 1.260 s |
| Turn p95 | 1.381 s | 7.309 s |
| Total elapsed | 42.88 s | 65.26 s |
| GPU experts at load | 5934 | 5561 |
| Free GPU memory after run | 1995 MiB | 412 MiB |

With MTP on, turns 3, 27, 29 and 30 reported zero reuse. These were
exactly the four transitions with a negative draft-counter difference.
Turn 17 retained reuse this time. All 32 within-turn continuations reused
tokens in both runs. Prompt processing accounted for 21.45 of the 22.38
additional seconds with MTP on.

For this short, tool-heavy workload, disabling MTP reduced elapsed time
by 34.3%. There was one run per mode in a fixed order. The change also
affected GPU memory availability and expert placement. This comparison
cannot isolate a specific engine defect or predict long-answer throughput.

### 64 turns with the RAH launcher

On 2026-12-14 the separate `start-strata-rah.bat` launcher loaded
`strata-3060-rah.json` on the same RTX 3060. Strata reported drafting
and speculation off, 5932 GPU experts and no offered drafts. The test
used the model and port above, 64 turns, code offset 0, 200 items and
a 20-item step. The comparison uses the earlier
[restored-profile run](#sustained-check-on-the-restored-profile).
The runs were separate, with one load per profile.

Both runs answered all 64 turns correctly with one correct read per turn.
Each run matched 128 consecutive server records. At every request
position, input and output token counts, item counts and shared prefix
lengths matched across runs. Both generated 2491 tokens in total.

| Metric | RAH launcher, MTP off | Original, MTP on |
| --- | ---: | ---: |
| Zero reuse with intact preceding context | 0/60 | 9/60 |
| Zero reuse after a history cut | 3/3 | 3/3 |
| Uncached input tokens | 30903 | 93312 |
| Prompt processing | 59.92 s | 136.84 s |
| Decode tokens per second | 56.88 | 46.90 |
| Turn p50 | 1.340 s | 1.522 s |
| Turn p95 | 4.186 s | 9.891 s |
| Total elapsed | 107.52 s | 194.00 s |

The RAH launcher's elapsed time was 44.6% lower. Its first requests
after the cuts at turns 51, 56 and 61 still had to process the entire
prompt. Those turns took 7.823, 7.675 and 7.756 seconds respectively.
Reuse resumed on the second request of each turn. All 60 turns after
the initial turn without a cut completed in at most 1.482 seconds.
The test service was stopped afterwards. These timings describe short
tool calls and answers on this host. They do not establish the same
benefit for other workloads or isolate MTP from GPU memory placement.

### Comparing 20 and 40 item steps

On 2026-12-14 the same RAH launcher and 64 synthetic reads were used
with `RAH_SOAK_WINDOW_STEP=40` and compared with the preceding 20-item
run. Both had MTP off, a 200-item limit, code offset zero and no
intervening server requests. Each made exactly one correct read and
returned the correct code on every turn. Both generated 2491 tokens.

| Metric | Step 20 | Step 40 |
| --- | ---: | ---: |
| Turns changing the history prefix | 51, 56, 61 | 51, 61 |
| Uncached input tokens | 30903 | 22055 |
| Elapsed time, turns 51–64 | 38.00 s | 31.96 s |
| Elapsed time, all 64 turns | 107.52 s | 100.74 s |
| Turn p50 | 1.340 s | 1.325 s |
| Turn p95 | 4.186 s | 1.515 s |
| Slowest turn | 7.823 s | 7.679 s |

The larger step avoided one full prompt read. The two remaining cuts
took 7.679 and 7.637 seconds. With 64 samples the nearest-rank p95
excludes the three slowest turns, including the initial request in the
40-item run. The main change is how often the delay occurs. Immediately
after the first cut, 40 previous four-item turns remained instead of 45.
The test checks current file reads and does not measure recall of older
information.

The live comparison used explicit steps before rebuilding. After the
default changed to 40, a rebuilt client reproduced both cut schedules
against the loopback stub with the default and an explicit step of 20.
Plugin tests cover smaller groups when the extra omissions would exceed
the byte allowance. The live workload did not need this fallback.

The offline `turn_soak` regression compares the second model request at
each cut with the corresponding slice of the complete session log. Both
64-turn runs preserved all 256 conversation items on disk. With the
default step, the earliest retained turns were 11 and 21 at turns 51
and 61. With a step of 20 they were 6, 11 and 16 at turns 51, 56 and 61.
Each retained slice matched through the current tool result. This checks
what the model receives.

### Recall at the first history cut

On 2026-12-14 the mock model seeded 50 four-item echo turns with distinct
verification codes in a temporary session. Local Qwen4-35B-A3B-Compact
on the RAH launcher answered each question on a separate branch of that
session at turn 51. Each answer took one request without tools. The probe
checked code visibility in the outgoing user messages before scoring.

| Step | Records visible among the five queried | Correct codes | Correctly identified as missing | Exact replies |
| --- | --- | --- | --- | --- |
| Default 40 | 11, 50 | 2/2 | 3/3 | 4/5 |
| 20 | 6, 10, 11, 50 | 4/4 | 1/1 | 5/5 |

The strict test failed for record 10 at step 40. The model explained
that only records 11 through 50 remained before giving `UNKNOWN`.
The missing-record column includes that response after manual review.
The smaller step kept two additional queried codes available. Each code
appeared repeatedly in its echo turn, so this small sample cannot predict
recall of a single mention in natural conversation.

Wait for Strata to report ready, set the model and port as above, then run

```powershell
cargo test -p rah-cli --test turn_soak live_history_recall -- --ignored --nocapture
```

### Single mentions in workshop planning

The `turn_soak` fixture seeds 100 scripted question-and-answer turns about
an arts festival. Six user messages each supply a different detail once.
The replies acknowledge the decisions without repeating them. Each question
starts a separate branch at turn 101, when the new prompt exceeds 200 items.
The offline test and the live probe count all six answer strings in every
serialized RAH model request. Retained answers must appear once and omitted
answers must be absent. The live probe also requires a single request and
compares the trimmed reply with the answer or `UNKNOWN`, ignoring ASCII case.

On 2026-12-14 local Qwen4-35B-A3B-Compact on the RAH launcher completed
all 12 questions in 63.99 seconds.

| Step | First retained turn | Recalled turns | Correct UNKNOWN turns |
| --- | ---: | --- | --- |
| Default 40 | 21 | 21, 55, 100 | 10, 11, 20 |
| 20 | 11 | 11, 20, 21, 55, 100 | 10 |

The smaller step kept the badge color and catering surname available.
Both settings recovered every visible answer. This run used templated
dialogue and short identifiers. It did not test conflicting updates or
multi-step reasoning.

Run the first command offline. For the second, use the loopback model and
port above after Strata reports ready.

```powershell
cargo test -p rah-cli --test turn_soak single_mentions_follow_the_history_cut
cargo test -p rah-cli --test turn_soak live_single_mention_recall -- --ignored --nocapture
```

### Corrections during workshop planning

The second workshop fixture changes five decisions without repeating their
old values. It retains the shuttle pickup as an unchanged control. Questions
and scoring are identical to the single-mention run. Each question starts
from the same 100-turn history on a separate branch. The offline test
checks that each retained value occurs once, that omitted values are absent
and that visible corrections follow their originals.

| Decision | Original turn | Correction turn | Step 40 sees | Step 20 sees |
| --- | ---: | ---: | --- | --- |
| Check-in room | 10 | 15 | Neither | Correction only |
| Badge color | 11 | 19 | Neither | Both |
| Catering surname | 20 | 22 | Correction only | Both |
| Projector locker | 21 | 48 | Both | Both |
| Wi-Fi name | 55 | 95 | Both | Both |
| Shuttle entrance | 100 | None | Original | Original |

On 2026-12-14 local Qwen4-35B-A3B-Compact completed 12 questions in
63.45 seconds. Manual review found the latest value in all six cases
with both versions and both cases with only the correction. Both missing
decisions received UNKNOWN and both controls received Foxglove. The strict
test failed with 4/6 exact replies at step 40 and 5/6 at step 20. The
model wrapped Norcott in Markdown bold at both steps and UNKNOWN for
the room at step 40. This run covers one explicit change per decision.

Run the offline check first. The second command uses the same loopback
settings as the single-mention probe.

```powershell
cargo test -p rah-cli --test turn_soak corrections_follow_the_history_cut
cargo test -p rah-cli --test turn_soak live_correction_recall -- --ignored --nocapture
```

### Continuing a task after repeated changes and a cancellation

At turn 26 the user requests four festival cards in order. They change
the projector locker twice, cancel the lunch card at turn 74 and change
the guest network from Ternwick to Brindleford (95) to Willowmere (98).
After the 100 scripted turns, the main session receives `start cards`
and three successive `next` messages. A separate branch after card one asks
directly for the latest network name. The probe checks each non-system
history against the retained log and actual preceding answers. Both paths
include all three network names in order.

On 2026-12-14 local Qwen4-35B-A3B-Compact gave these replies on Strata.

| Case | Expected | Default 40 | Step 20 |
| --- | --- | --- | --- |
| First card | H-319 | H-319 | H-319 |
| Direct question on fork | Willowmere | Willowmere | Willowmere |
| First next | Willowmere | Brindleford | Brindleford |
| Second next | Foxglove | Foxglove entrance | Foxglove |
| Third next | DONE | DONE | DONE |

Both sequences skipped lunch and stopped on schedule. Seven of ten
replies matched exactly. The extra word on the entrance card accounts
for one mismatch. In an earlier run without the fork both steps also
returned Brindleford on the first continuation. Only step 20 added the
extra word in that run. The results do not establish a benefit from
changing the window step for this task.

Run the first check offline and the second with the loopback settings above.

```powershell
cargo test -p rah-cli --test turn_soak card_instructions_survive_follow_up_turns
cargo test -p rah-cli --test turn_soak live_card_continuation -- --ignored --nocapture
```

### Continuation reminder comparison

On 2026-12-14 the same card probe compared standalone `next` requests
with and without a reminder on local Qwen4-35B-A3B-Compact. The probe
checks the actual model input, the retained history and the rebuilt log.
Only the current command in the model request gets the reminder.
Each run includes five replies per step, including the direct question.

An initial system prompt reminder left both stale names unchanged.
With the selected reminder appended to the current input, the first run
passed 10/10 in 45.41 s. A repeat passed 7/10 in 44.89 s. At step 40 the
model returned Brindleford, then Willowmere, then Foxglove, leaving the
sequence one step behind. A shorter reminder also showed this failure.
The feature remains opt-in. Removing the reminder from prior inputs on
later turns changes the shared prefix. The timings do not isolate the
cost of cache misses.

| Final comparison | Exact replies | Latest network on next | Elapsed |
| --- | ---: | ---: | ---: |
| Off | 6/10 | 0/2 | 24.42 s |
| On | 9/10 | 2/2 | 44.69 s |

Both strict tests failed. With the reminder off, both steps returned
Brindleford and added "entrance" to Foxglove. With it on, step 40
returned DONE one turn early and skipped the entrance. All step 20
replies matched. These are repeated trials of one scripted task.

With the loopback settings above, compare the two modes in PowerShell.
Each command returns a failing test status for any exact mismatch.

```powershell
$env:RAH_SOAK_CONTINUATION_HINT = '0'
cargo test -p rah-cli --test turn_soak live_card_continuation -- --ignored --nocapture
$env:RAH_SOAK_CONTINUATION_HINT = '1'
cargo test -p rah-cli --test turn_soak live_card_continuation -- --ignored --nocapture
Remove-Item Env:RAH_SOAK_CONTINUATION_HINT
```

### Resuming from a saved task

On 2026-12-14 two separate probes passed on local Qwen4-35B-A3B-Compact
with the optional `todo` feature. In the first, the user explicitly asked
the model to save the plan and later replace the network decision and cancel
the lunch card. The two successful writes retained the completed locker
card and pending network card. The final run took 12.24 seconds.

The second probe seeded two successful writes using the mock model, then
restarted the harness with a six-item history limit. Neither network name
appeared in the shaped history before the first call. On `next`, Qwen4
called only `todo.read` and returned Willowmere in 7.53 seconds. The offline
variant also confirmed that a fork taken between writes retained Brindleford.

These probes test explicit updates and retrieval separately. They do not
show that a model will maintain the list without prompting or solve the
earlier continuation failure when no list exists. The feature is optional.

```powershell
cargo test -p rah-cli --test turn_soak saved_task_survives_restart_and_fork
cargo test -p rah-cli --test turn_soak live_task_correction -- --ignored --nocapture
cargo test -p rah-cli --test turn_soak live_saved_task_resume -- --ignored --nocapture
```

### Automatic task updates

On 2026-12-14 the local Qwen4-35B-A3B-Compact probe used four messages
without tool names or requests to save a list. Before the maintenance
instruction the model skipped the initial write, kept both network names
in the correction and attempted an unrelated Git operation in a temporary
directory without a repository.

With the optional `todo` feature and its default `auto_update` setting, two
runs produced one write for the initial plan, one for the correction and
cancellation, none for a thank-you, and one for confirmed completion.
The final run checked logged writes and results in 21.69 seconds. The
last list had two completed items, one cancelled item and the current
network name. The model also retained the instruction to defer making
cards. This test checks the specific decisions and statuses above. It
does not establish that a model will remove every outdated note.

The explicit correction and restart probes also passed with the new
instruction. Run the automatic case with the same loopback settings.

```powershell
cargo test -p rah-cli --test turn_soak live_automatic_task_updates -- --ignored --nocapture
```

### Automatic updates followed by a short continuation

The offline Chat Completions fixture passed the combined scenario on
2026-12-14. Two ordinary user messages described the plan, changed the
network and cancelled lunch. The fixture scripted one write per message,
reusing the same provider call ID. After two filler exchanges and a restart
with a six-item limit, the captured `next` request included the read reminder
and neither network name. The subsequent tool result contained Willowmere,
the cancelled lunch card and the pending Wi-Fi card.

The fixture verifies request shaping and saved state recovery. The opt-in
live version checks whether the model chooses the writes and read itself
and returns only Willowmere.

On 2026-12-15, two runs on local Qwen4-35B-A3B-Compact with the Strata
RAH profile (MTP off) saved the plan and correction, then called only
`todo.read` on `next`. Both failed the strict reply check with `Willowmere.`
including a trailing period. After the resume reminder asked for no added
punctuation or formatting on value-only replies, both reruns returned
exactly `Willowmere` (23.70 s and 23.48 s). The separate seeded restart
test passed in 7.36 s. These trials cover one prompt and model. The
harness does not strip punctuation from the answer.

```powershell
cargo test -p rah-cli --test turn_soak automatic_task_updates_survive_trimming
cargo test -p rah-cli --test turn_soak live_automatic_task_resume -- --ignored --nocapture
```

### Repeated next commands with a saved sequence

On 2026-12-15 a mock write seeded a completed locker card, pending Wi-Fi
card, cancelled lunch and pending entrance. After two filler exchanges,
a restart and a six-item window, the test sends three consecutive `next`
commands. It requires one successful read and write for each answer,
unchanged item contents and order, and only a read at the end. The offline
fixture checks the tool results sent back to the model on all three turns.

With the original reminder, local Qwen4-35B-A3B-Compact returned Willowmere
without saving progress. During development the model sometimes returned
the next value too soon, repeated a value, or added a card after the list
was complete. Some reminder variants also induced a write on a simple
lookup. The experimental `sequence_reminder` is off by default.

With the newly completed item and end of list highlighted in request-only
tool results, two live runs on the RAH Strata profile passed in 31.14 s
and 31.19 s.
The exact replies were Willowmere, Foxglove and DONE. The default automatic
and seeded single-answer tests passed separately in 23.64 s and 7.54 s.
This sequence uses a seeded goal. It does not test whether the model will
create that goal from a conversation.

```powershell
cargo test -p rah-cli --test turn_soak repeated_next_reads_updated_progress
cargo test -p rah-cli --test turn_soak live_repeated_next -- --ignored --nocapture
```

### Repeated next after conversational planning

On 2026-12-15 local Qwen4-35B-A3B-Compact on the Strata RAH profile
received two messages without tool names. The first described four cards
and the rules for advancing. The second changed Brindleford to Willowmere
and cancelled lunch. After two filler exchanges, a restart and a six-item
history window, three consecutive `next` requests exercised the saved plan.

Initially the model included status labels in item text and later rewrote
them. With stable labels requested, one run passed and a repeat replaced
the four cards with only the final card. After adding the list size to the
experimental sequence reminder, two runs passed in 50.16 s and 49.65 s.
Both returned Willowmere, Foxglove and DONE. Each answer write preserved
the four items in order and changed only the expected status in the list.
The final turn read the list without writing. Free-form decisions varied
between runs. These tests cover one conversation and one model.

```powershell
cargo test -p rah-cli --test turn_soak conversational_sequence_survives_correction_and_restart
cargo test -p rah-cli --test turn_soak live_conversational_sequence -- --ignored --nocapture
```

### Protecting a saved sequence from shorter writes

On 2026-12-15 the loopback fixture reproduced a four-item list being
replaced by one item on `next`. With automatic sequence tracking enabled,
the plugin now uses the session log to match the harness call ID to the
turn and check its latest user input. A short continuation rejects any
write with fewer items than the last successful list.

The fixture checked rejection after restart without a preceding read,
an empty replacement on `繼續！`, recovery through a read and full write
on the same `continue` turn, and explicit removal and clearing. Disabling
either setting retained ordinary replacement behavior. The live Qwen4
conversational test passed in 49.52 s with full writes. The fixture alone
exercised rejection and recovery.

### Preserving item identity and completed progress

On 2026-12-15 the loopback test reproduced a same-length rename during
`next`. A protected continuation now compares the position and cleaned
text of each item and preserves completed and cancelled statuses. Tests
cover additions, renaming, reordering, repeated labels, reopening, normal
progress and explicit edits. The model can still revise the goal and
decisions.

The first live conversational run failed the strict comparison on the
first proposed progress update. After the reminder explicitly asked to
copy item text and punctuation, a rerun on local Qwen4 passed in 52.61 s.
It returned Willowmere, Foxglove and DONE. The loopback tests exercise
rejection. The live rerun exercised valid updates only.

### One step per continuation turn

On 2026-12-15 the loopback fixture reproduced a skipped step and two
completions in one write. The To-do plugin now checks each continuation
write against both the list at turn start and the latest successful write
in that turn. Only the first pending or in-progress item in list order
can advance. A second write cannot advance another item until the next
turn. The fixture also checks explicit reopening and bulk completion.

The live conversational test passed on local Qwen4 in 46.54 s. It returned
Willowmere and Foxglove with one successful update each, then DONE with
only a read. The scripted fixture exercised the rejected writes.

### Interrupted sequence replies

On 2026-12-15 the loopback test reproduced a completed card after the
provider failed between a successful write and its reply. Protected
continuations now mark the tool result with `todo_commit: after_reply`.
Replay requires a subsequent nonempty assistant message and matching
`TurnCompleted`. This preserves earlier write semantics for unmarked
results and keeps the rule stable across configuration changes.

The test forced a provider failure, checked the list, then cancelled
another turn immediately after its tool result was appended. After restart
the last card was still pending. A new explicit `next` delivered the
answer and advanced the list. Replay tests also cover a truncated log,
blank answers, earlier assistant text and mismatched completion records.

In the first live trial Qwen4 tried to start the following item while
completing the current one. After the reminder clarified that later items
stay pending, the conversational test passed in 55.71 s with Willowmere,
Foxglove and DONE. The live trial tested successful replies. The fixture
tested interruptions.

### Eight cards across three restarts

On 2026-12-15 the longer probe used eight ordered festival cards. One
started completed. Two corrections changed Wi-Fi once and Entrance twice,
and cancelled Lunch and Parking. The second correction came after the
first answer. Each restart added two filler exchanges, reopened the same
session with a six-item history window and compared the full To-do view
before and after reopening. The test also checks that the current card
values have left the shaped history before resuming.

The loopback fixture passed nine turns. It scripts the model's choices
and verifies the visible plan after every turn. The six expected replies
are Willowmere, Foxglove, Cobalt, Saffron, Norcott and DONE.

Live trials used Qwen4-35B-A3B-Compact on the local Strata RAH profile.
The original conversation failed in 113.05 s. The model gave Brindleford
while asked to wait, dropped the Locker label and omitted the goal after
the first correction. It later returned the five requested values in
order. A trial with revised plugin instructions advanced Wi-Fi during a
correction and cancelled Entrance incorrectly. Those changes were removed.

Requiring READY for planning messages produced correct initial replies
but the model included status words in the card text. On the first
`next`, the guard rejected a change to the first item's text. The reply
claimed success while the To-do view still showed Wi-Fi pending. The
remaining replies lagged one step and ended with Norcott. That run failed
in 132.35 s.

Asking for separate status and label fields produced the expected plan
through turn five, but the first `next` marked Wi-Fi complete while
replying Hawthorn instead of Willowmere. The sixth turn returned Cobalt
and saved the correct statuses while dropping the goal and decisions.
After the third restart the model returned "Badge: Saffron" without
advancing. It ended on Norcott. This run failed on turns 3, 6, 7, 8 and 9
in 120.54 s. The view matched across all three restarts. Each variant
was a single trial, so these comparisons do not establish success rates.

Run the offline fixture or the individual opt-in variants with the
loopback settings above.

```powershell
cargo test -p rah-cli --test turn_soak eight_card_sequence_across_restarts
cargo test -p rah-cli --test turn_soak live_eight_card_sequence -- --ignored --nocapture
cargo test -p rah-cli --test turn_soak live_eight_card_explicit_wait -- --ignored --nocapture
cargo test -p rah-cli --test turn_soak live_eight_card_separate_status -- --ignored --nocapture
```

### Retaining the goal and decisions on progress writes

On 2026-12-15 the eight-card fixture reproduced the missing fields by
submitting only the items during continuation, with an empty decisions
array on turn six. Before the fix, the visible plan lost its goal on
turns 3 and 5–9. Protected writes now record missing fields in the staged
tool result. The original arguments are unchanged. Replay and the
continuation reminder validate the combined fields before using them.
The fixture passed all nine turns and three restarts. All seven reads
contained the goal and saved decision, including the final read.

The live separate-status rerun failed on turns 3–9 in 117.60 s. Qwen4
included labels in its replies and acknowledged the second correction
without a tool call. The saved entrance remained Hawthorn and Parking
remained pending. The last reply was Shuttle: Norcott. The goal and
decisions remained visible. The fixture verifies omitted fields directly.
No saved field can capture a correction the model never submitted.

### Acknowledged corrections without a saved change

The offline fixture replayed an entrance correction followed by READY
without a tool call. The To-do view showed the original entrance and a
warning. After restart, the warning also appeared in `todo.read`. Reading
the plan did not clear it. A later successful correction did. This passed
with sequence reminders both on and off.

Plugin tests cover English and Chinese requests, unchanged writes,
errors, uncertain effects, cancellation, explicit negative instructions,
questions and unrelated chat. These tests use scripted replies. They do
not measure detection rates for live models.

### A reply matches a different saved item

An offline test marked Wi-Fi (item 2) completed and returned Foxglove,
the value of Entrance (item 4). The warning named both positions without
changing either status. After restart, a read still showed the warning.
The next successful step completed Entrance and returned Foxglove with
formatting. The warning cleared and the completion reminder still reached
the provider. Separate tests check repeated values, Chinese punctuation,
free-form replies and writes that do not complete exactly one item.

```powershell
cargo test -p rah-cli --test turn_soak sequence_warns_when_the_reply_matches_a_different_item
```

### Checking both warnings with local Qwen4

On 2026-12-15 the separate-status eight-card test ran with
Qwen4-35B-A3B-Compact on the Strata RAH profile. After each turn and
around each restart, the probe compared the To-do view's warning with
a separate `todo.read` through the tool invoker. Probe reads did not add
conversation turns. This checks the view data without opening a browser.

| Turn | Observation | Warning in both places |
| --- | --- | --- |
| 3 | The model completed Wi-Fi (item 2) but replied Entrance: Hawthorn (item 4). | Possible answer mismatch |
| 4 | The model replied READY without calling a tool after the request to change Entrance to Foxglove and cancel Parking. | Possible unsaved correction |
| 5 | The model completed Entrance using Hawthorn. The progress write cleared the warning. | None |
| 7 | The model completed Parking, which the user had asked to cancel. | None |

Both checks triggered and the view and tool agreed across all three
restarts. The strict sequence test failed on turns 3–9 in 122.61 s.
At the time of that test, both warnings were advisory. A subsequent
progress write cleared the warning while the correction remained unresolved.

### Pausing after a missed edit

The loopback test on 2026-12-15 reproduced a progress write after an
acknowledged but unsaved correction. With sequence protection enabled,
the same write was rejected after restart. Fixing only Entrance left
the cancellation outstanding. A second continuation without a prior
read was also rejected. Saving the cancellation allowed progress.
Another test verified that the user's separate confirmation retained
the existing list across restart. An assistant message could not do so.

The live probe seeded a missed edit, trimmed history, restarted RAH and
sent only the resumed `next` to Qwen4 on local Strata. The first trial
quoted the stale value while asking for confirmation. Hiding the list
in that request stopped the quote, but the next reply did not ask for
clarification. With the revised reminder, two trials passed in 8.20 s
and 8.05 s. Each called only `todo.read`, asked for clarification and
left the list and warning unchanged. The ordinary four-card conversation
also passed in 52.97 s. These trials do not establish eight-card reliability.

```powershell
cargo test -p rah-cli --test turn_soak missed_edit_blocks
cargo test -p rah-cli --test turn_soak only_user_confirmation
cargo test -p rah-cli --test turn_soak live_next_after_missed_edit -- --ignored --nocapture
```

### Eight-card rerun with the pause enabled

On 2026-12-15 the separate-status variant ran all nine turns on local
Qwen4-35B-A3B-Compact with the Strata RAH profile. The strict test failed
in 95.73 s. Turn 3 completed Wi-Fi but returned Hawthorn, the entrance
value. On turn 4 the model acknowledged the new entrance and parking
cancellation with READY without saving either change.

All five subsequent `next` requests returned a clarification request.
Turn 8 attempted a write before reading. The plugin rejected it and
the test's log check reported the tool error. The six list snapshots
from turns 4–9 matched. Entrance and Parking both stayed pending. The
To-do view and `todo.read` agreed throughout, including across the three
restarts. The script deliberately continued to send `next` without
providing the missing correction. This verifies the pause in a live
conversation. Recovery after restating the edits is covered offline.

### Separating the current answer from the remaining list

On 2026-12-15, local Qwen4 on the Strata RAH profile ran the same
separate-status eight-card conversation with three restarts. The strict
test checked replies, tool calls, saved items, and agreement between
the To-do view and tool warnings. The user messages and expected answers
stayed fixed.

| Request change | Observed result | Time |
| --- | --- | ---: |
| Show the just-completed value separately in the tool result | Turn 3 returned Willowmere. Turn 4 missed the correction and later turns paused. | 88.69 s |
| Also remind the model to save corrections before acknowledging | Turn 4 saved both edits but inserted the goal as a ninth item. The guard rejected the following writes. | 145.37 s |
| Include the previous list size and distinguish goal and decisions from steps | All nine turns passed twice, including the final read without a write. | 139.57 s and 126.66 s |

Both passing runs returned Willowmere, Foxglove, Cobalt, Saffron, Norcott
and DONE. These observations cover one conversation. Other trials of
this model have varied despite identical settings.

### Comparing the remaining eight-card prompts

On 2026-12-15 the same local Qwen4 profile ran the original and explicit
waiting prompts in separate temporary sessions. Both used the same
corrections, three restarts, six-item history window after restart and
strict checks as the separate-status runs above.

The original prompt failed in 130.29 s. Qwen4 returned Brindleford and
Willowmere during planning and omitted the Locker label on the completed
card. The first four `next` answers were correct, including Saffron on
turn 7. On that turn the guard rejected a change to item 1's text. Badge
stayed pending and neither warning appeared. The next two replies were
Saffron again and Norcott. The final statuses matched, but the expected
last answer was DONE. A correct reply alone did not demonstrate a saved
update.

The explicit waiting prompt passed all nine turns in 124.23 s. It asked
the model to preserve all labels and values, leave progress unchanged
during planning and reply only READY to those messages. Each of the five
item replies matched the expected value and saved progress. The final
turn only read the list and returned DONE. Both variants preserved their
saved views through all three restarts. Each ran once in this comparison,
so it does not isolate the effect of any one instruction.

### Answer delivered after a rejected write

On 2026-12-15 a scripted provider changed a completed item's text,
received a rejection and replied Willowmere while the Wi-Fi item was
still pending. The To-do view and tool read showed the same warning.
The fixture checked restart, a blocked read-and-write sequence, an
attempted write without a read and a user-confirmed retry. Replay tests
also checked explicit completion, an unrelated edit and cancellation.

After the same scripted failure and a restart, local Qwen4 handled a
fresh `next` in 9.13 s. It called only `todo.read`, explained that progress
had not been saved and offered the two recovery choices. It did not
repeat Willowmere or advance the list. The live model handled only the
resumed turn in this test.

The separate live eight-card run with the original prompt failed the
strict test in 140.79 s. Qwen4 still returned values during planning
and omitted the Locker label. On turn 3 its goal failed length validation.
A second write in that turn succeeded. All six continuation answers
matched, including Saffron, Norcott and DONE. This run did not reproduce
the unresolved turn 7 rejection.

```powershell
cargo test -p rah-cli --test turn_soak rejected_progress_with_a_delivered_answer_pauses_until_confirmation
cargo test -p rah-cli --test turn_soak live_next_after_rejected_answer -- --ignored --nocapture
```

## Waiting for the first continuation

On 2026-12-15 we kept the original eight-card prompt, restarts and
strict checks unchanged. A request-only planning reminder stopped early
answers in three exploratory Qwen4 runs. All three failed the full test.

- In 139.24 s the model kept Locker but left Shuttle in progress and
  returned Norcott again on the final turn.
- With a reminder on the final unfinished item, the model stored
  `K-418: completed` and hit rejected writes on turns 3 and 9 (139.01 s).
- More explicit formatting instructions produced all six correct
  continuation answers but still lost the Locker label (128.84 s).

The opt-in reminder now quotes the first simple completed pair from
the current planning message. The offline restart fixture checks the
quote and the wait instruction across tool rounds and verifies that
neither leaks into earlier user messages. The final-item reminder only
annotates a matching read after a saved continuation. Neither hint
changes stored tasks or executes a tool.

With the quoted pair, `live_eight_card_sequence` passed all nine turns
on local Strata Qwen4 in 134.66 s. The model kept `Locker: K-418` across
edits and restarts. It acknowledged planning turns 1, 2 and 4 and gave
Willowmere, Foxglove, Cobalt, Saffron, Norcott and DONE on the six
continuations. The last turn only read the list. A second run passed
all nine turns in 130.01 s. Both runs used the same prompt and model.

### Short continuations without a saved list

On 2026-12-15 the standalone `go on` command joined `next` and `continue`
in both the To-do and context-default plugins. The offline test
`go_on_uses_visible_history_then_prefers_saved_progress` enables both
reminders. It checks that a visible conversation gets the history hint
and that a later saved sequence gets only the task reminder throughout
the tool rounds. Neither reminder carries over into prior user messages.

The live tests use the same 100-turn history with two window steps and
a direct question on a separate branch. The second test changes the
command in the original instructions and the follow-ups to `go on`.
Both tests require one request per turn, zero tool calls and exact replies.
With an initial newest-to-oldest search hint, `next` returned the stale
network at both steps. At step 40 `go on` returned the stale network and
then made two requests on the entrance turn. The test stopped there.

Asking for the latest value as a direct question gave 10/10 for `next`
and 6/10 for `go on`. At step 40 the latter gave the old value and then
the new one, falling behind. At step 20 it ended early. A broader hint
about revisions gave 10/10 for `go on` but `next` made two requests on
the step 20 network turn. We narrowed the reminder to value corrections
because a revision to a plan can also explicitly add work.

With that narrower wording, `next` again made two requests at the same
point and `go on` scored 6/10. Strata logged an `echo` tool call during
the trial. The reminder now also asks the model to honor a user's
instruction to avoid tools. The probe reports both the request count
and tool result count for the exact command, step and case on failure.

In the final paired run (102.56 s), `go on` passed 10/10. The original
`next` test failed with 7/10. Both commands passed at the default step
of 40. At step 20 `next` returned Brindleford, Willowmere and Foxglove
instead of Willowmere, Foxglove and DONE. All 20 turns used one request
and zero tools. Each score includes two direct control questions and
two initial answers. These results do not establish reliable recall
across runs. The history reminder stays off by default.

```powershell
$env:RAH_SOAK_CONTINUATION_HINT = '1'
cargo test -p rah-cli --test turn_soak live_card_ -- --ignored --nocapture --test-threads=1
Remove-Item Env:RAH_SOAK_CONTINUATION_HINT
```

### Counting direct replies in visible history

On 2026-12-15 the opt-in context reminder began counting consecutive
user and assistant pairs back to the most recent non-continuation
request. The count includes the first response. Only the number is
added to the current request. The plugin does not copy assistant text
into the user message or derive a task status from a reply. The count
is omitted when the starting request is missing or a tool exchange,
blank answer or mid-turn guidance breaks the sequence.

The mixed-command fixture checks counts of one and two on `Go on!`
and `next`, then checks that the saved task takes precedence through
the read and write rounds. The original inputs survive in history.

In the first paired Qwen4 trial (81.42 s), `next` passed 10/10.
`go on` passed all five checks at step 40. At step 20 it passed the
first two checks, then used `echo` on the network turn. The probe
stopped on two requests and one tool result. The user's instruction
to avoid tools remains a prompt constraint in this scenario.
A repeat (91.56 s) reproduced both the 10/10 result for `next` and
the extra tool result at the same point for `go on`. Moving the tool
reminder to the end gave 9/10 for `next` and 7/10 for `go on` in 118.20 s.
Both commands returned an old value in one window setting.

Delaying the count until the second follow-up also failed (87.33 s).
At step 40 both commands fell behind and `go on` used a tool on the
final turn. We retained the first version, which passed all five
checks per command twice at the default step of 40. The extra tool
call at step 20 prompted the next experiment. Acknowledgments count as replies
and need not correspond to finished work.

### Withholding tools on explicit user instructions

The opt-in context hook now reads user messages and guidance before
To-do reminders and context trimming. It removes definitions for a
recognized direct restriction and its short continuations. For a named
restriction, the subject of the start command must match in full.
Neither model text nor tool output can lift a restriction. An explicit
user reversal leaves permission checks in place.

The shared model completion path checks the actual tool list on each
attempt, including overflow resends. If it is empty, an unsolicited call
fails with `ToolCallRejected` before either built-in loop can prepare
an invocation. No service type or wire format changed.

The deterministic tests cover the opt-in setting, a short window,
user guidance, scope changes and unsolicited calls. The live probes now
also assert that each model request offers zero tools when the reminder
is on. The first paired run passed all 20 checks in 49.67 s.
The repeat passed all 20 in 47.05 s. Across both runs each turn used
one model request and zero tool results. Both window steps returned
Willowmere, Foxglove and DONE in order for both commands. These results
cover the tested instructions with the original plan present in history.

### Polite follow-ups and compacted history

The context and To-do plugins recognize standalone `Please continue`,
`Please go on`, `請繼續` and `请继续`. The opt-in context hook also
recognizes explicit restrictions such as `Please don't use any tools`
and named instructions such as `製作報表時，請不要使用任何工具。`.

The offline integration test places the Chinese instruction before
100 exchanges, starts the named series and continues it. The request
contains a generated summary in place of the original instruction and
offers zero tools. A later unrelated request offers tools again. This
works because the hook sees the original user message before compaction.
A separate test supplies a summary in place of the original user turn
at hook entry. Text in that summary cannot establish a tool restriction.

The loopback probe `live_card_please_continue` changes the named restriction
to `Please don't use any tools for cards.` and uses `Please continue`
throughout. It shares the original 100-turn history, corrections,
control branch and strict request, tool and answer checks.

On local Strata Qwen4 the first expanded run scored 28/30 in 110.47 s.
At step 40 `Please continue` combined an early DONE, a recap and the
last value, then repeated that value with DONE. After two visible replies,
the reminder now asks the model to keep a requested single value separate
from the end message. The next run scored 27/30 in 81.87 s. Both
`Please continue` and `go on` passed. At step 20 `next` used Markdown
bold for H-319, Willowmere and Foxglove. The initial H-319 response
preceded the reminder. Both runs had zero tools and one request per turn.
An unchanged repeat passed 30/30 in 73.98 s. Across the two final
runs all 60 requests offered zero tools, produced zero tool results
and returned the expected values in order. Exact output matched 57/60.

### Plain-text replies from the first turn

The initial command precedes any continuation reminder. With
`continuation_hint` enabled, context-default now checks for an explicit
plain-text request or a matching quoted start command before compaction.
It inserts one fixed system message. User and model text are never
copied into that message. Stored responses and streamed output are
unchanged, including literal asterisks and backticks.

The three live card probes now check for exactly one format reminder
in every request, including the start command and the control branch.
The first test caught a missing reminder when a question and a format
instruction shared one message. After fixing that boundary the original
100-turn probes passed all 30 strict checks in 88.53 s on Strata Qwen4.
The repeat scored 29/30 in 75.65 s. At step 20 `next` returned DONE
instead of Foxglove and then returned DONE again. The strict test failed.
All 60 replies were plain text and used no tools. These two trials
do not establish that a reminder guarantees the format or the order.

### Checking the last active item before ending

The existing plain-text reminder and an unbroken series of at least
two visible replies now trigger a position check. The model is asked
to remove cancellations, pair earlier answers with active items in
order and use the next position only if each reply gave one value.
The plugin does not infer completion, change tool permissions or
rewrite answers.

An offline four-item test cancels the second item. After answers A
and C, the hint asks the model to check position three in the filtered
list. After D, it asks the model to check whether a fourth position
exists. The count disappears if the start exchange leaves the window,
even if the plain-text system reminder remains.

On Strata Qwen4 the first 100-turn card trial passed 30/30 in 119.17 s.
The repeat also checks the actual request for each follow-up, including
the position after the cancelled lunch item and the final answer.
It passed 30/30 in 137.10 s. Both runs returned Foxglove before DONE
for all three commands at window steps 40 and 20. Both runs used a
single request per turn and no tools. This covers one ordered task
with one cancellation. The position check remains an opt-in prompt.

### Clarifications, edits and multiple cancellations

The `card_interruptions_preserve_the_sequence` fixture starts after
100 exchanges and runs nine turns at each window step. Two turns ask
about pending values, and two more change a value and cancel a different
item. The user explicitly keeps their place on all four turns. The
fixture checks the visible count, the candidate value, the final end
hint, plain-text instructions, tool availability and session log.

Counting only advancing replies still let Qwen4 return Elm after Desk
was cancelled. Quoting edit clauses alone failed six of 18 comparisons.
The opt-in context hook now checks simple ordered pairs against previous
answers and applies supported edits to pending labels in memory for
that request. It takes labels and values only from user messages.
An unsupported edit or mismatched answer suppresses the specific hint.
The generic count still excludes explicitly paused exchanges.

The first live run with this check passed 18/18 in 28.03 s. A stricter
version also declines to suggest a value when an intervening user message
mentions a label or value before the start command. The offline tests
cover duplicate labels, repeated corrections, attempts to cancel a
completed item, ambiguous edits and mismatched answers.
The combined Strata Qwen4 run passed 48/48 in 120.58 s with this
version. The interrupted sequence returned Iris, Violet, Cedar, Alder
and DONE in order at steps 40 and 20. All 48 turns used one request
and zero tools. These checks cover explicit pauses and simple English
edits to single-token labels and values.

### Direct label questions without a pause instruction

The opt-in context plugin recognizes a short question about a single
label when the quoted start command and the ordered pairs are present
in user history. It checks each label in consecutive questions against
that list. Tool restrictions, plain-text reminders and reply counting
use the same check. An unrelated request breaks the association.

The offline fixture runs both variants of the interrupted sequence.
Unit tests cover consecutive lookups in English and Chinese, near-match
labels, missing and assistant-authored plans, compound requests and task
switches. The live `live_card_side_questions` variant removes the pause
instruction from both questions while retaining the reply format.
The two edits still explicitly preserve progress.

The focused Qwen4 run passed 18/18 in 32.39 s after 100 earlier exchanges.
Looking up Hazel did not consume the subsequent correction to Violet.
Looking up Alder did not skip Cedar or consume the final Alder answer.
The combined repeat passed all 66 comparisons in 208.08 s across five
probes at steps 40 and 20. Each turn offered no tools and made a single
model request. The live questions were in English. Chinese lookup
recognition was checked offline.

### Edits and cancellations without a pause instruction

The third variant of the interrupted card test removes the pause
instructions from both questions and both edits. The first edit cancels
Desk and changes Tent to Violet. The second changes Bus to Alder and
cancels Booth. The replies to these edits do not advance the sequence.
The same label check controls the tool restriction, plain-text hint
and visible reply count. Only pending items can supply a corrected
next-value hint. The plugin reconstructs them from visible user input
and checks prior answers without changing the session log.

Offline tests cover English and Chinese edits, multiple replacements,
unknown labels, mixed requests, completed items and cancelled items.
The focused English `live_card_natural_edits` probe passed 18/18 in
28.22 s on Strata Qwen4 after 100 earlier exchanges. The two window
steps both returned Iris, Violet, Cedar, Alder and DONE in order.

The first combined trial passed 83/84 in 185.65 s. The natural edit
variant passed, but the explicit pause variant at step 20 returned DONE
on turn eight instead of Alder. A prior question had asked for the Bus
value without advancing. The final pending item now gets its own reminder
that a lookup does not deliver the scheduled value. The fixture checks
that the reminder appears only at the last pending value and that the
end message follows a matching reply.
The final combined run passed all 84 comparisons in 167.26 s with
zero tool calls. At both window steps the explicit pause, side question
and natural edit variants returned Alder on turn eight and DONE on
turn nine. This covers the scripted English sequences on one model.

### Moving, inserting and restoring items

The opt-in context plugin reconstructs pending, cancelled and answered
items from visible history for each request. Cancelled entries retain
their position and value. Moving an entry resolves its destination
after removal. A new label becomes available to subsequent edits and
lookups, including changes in the same message. Invalid edits discard
the proposed next-value hint. No stored list or earlier reply changes.

The offline tests cover both move directions, insertions, restoring
an edited item, duplicate labels, missing or inactive targets, and
English, Traditional Chinese and Simplified Chinese commands. The
`live_card_reorder_insert_restore` probe places 100 exchanges before
11 turns at each window step. It moves Stage forward, inserts Pass,
restores Desk after Stage was answered, changes Pass and moves Bus.
The focused English Qwen4 trial passed 22/22 in 39.07 s. The sequence
returned Iris, Cedar, Elm, Coral, Birch, Violet and DONE at both steps.
The combined repeat passed all 106 comparisons across seven English
probes in 209.55 s. Each turn used one model request and zero tools.
Chinese commands were checked offline. The tests cover relative placement
within the pending list and leave completed entries untouched.

### Reordered sequences after restart and compaction

The context plugin checks the complete sequence after saved task
reminders and before automatic compaction. It carries a verified next
value or a single literal end marker on the current request. Generic
reply counts still use the trimmed history. No new state is persisted.

The offline test writes 100 exchanges and the first six scripted turns
to the session log. It forks after the fourth scripted turn, before
the main session restores Desk and changes Pass. A fresh kernel opens
the same storage with `max_items = 1`. Only the current command survives
outside the system messages. The compacted variant also checks for an
actual summary and supplies stale values in its mock summary. The test
checks the original logged inputs, the resumed replies and zero tool
calls on both branches.

The first live attempt passed the window-only checks but the summary
hit the probe's 512-token output cap. The summary assertion failed.
With a 2,048-token cap only in the compaction probe, the expanded
Strata Qwen4 run passed 12/12 in 49.34 s. In both modes the main session
returned Elm, Coral, Birch, Violet and DONE. The earlier fork returned
Opal. These probes restart the RAH kernel and reopen persisted sessions
in the test process. They do not restart the inference server.

A shorter reminder passed the restart test but missed two of the 106
existing comparisons. At step 40 a side question was followed by DONE
and Birch instead of Alder and DONE. Restoring the item-by-item check
while retaining the verified value across compaction passed all 118
comparisons in 240.14 s. The final run checked both the original log
prefix and the unmodified user commands and answers after restart.

### Default settings review

On 2026-12-15 we ran the same three 100-turn probes at steps 40 and
20 on local Strata Qwen4. The first pass omitted `continuation_hint`.
The second enabled it. Each probe checks the starting reply, a control
question on a fork, and three continuations per step.

| Command | Default | Hint enabled |
| --- | --- | --- |
| `next` | 6/10 | 10/10 |
| `go on` | 6/10 | 10/10 |
| `Please continue` | 1/5 at step 40. Step 20 stopped on two requests and a tool result. | 10/10 |

The default run failed all three strict probes. Failures included a
stale value, an extra word and early completion. The enabled pass used
one request and zero tools per turn. The incomplete default run does
not support a timing comparison. All three probes use the same ordered
task and model. They do not measure performance on open-ended coding,
writing or ordinary tool use.

Keep both experimental reminders off by default. Offer the conversational
hint for ordered tasks without a saved list. It also affects tool exposure
and reply formatting, and changes the prompt prefix on later turns.
Fenced examples exposed a false match during this review, so the detector
now skips fenced code when reading tool and format instructions.
After that fix the enabled repeat scored 29/30. At step 20 `next`
returned Brindleford instead of Willowmere, then Foxglove and DONE
in order. The strict `live_card_continuation` test failed. Neither
`go on` nor `Please continue` had a mismatch. The probes contain no
fenced code and do not establish the cause of the variation.

Keep To-do optional with `auto_update` enabled when mounted. Its ordinary
mode allows the user to request a list replacement on the next turn.
The stricter `sequence_reminder` conflicts with that workflow. Offline
tests cover omitted and explicitly disabled settings. The shared rejection
of unsolicited calls on answer-only requests stays unconditional.

### Repeated name changes in long conversations

The step 20 failure in the default settings review retained both names
in user history. The direct control question returned Willowmere, but
the standalone follow-up returned Brindleford. The conversational
plan described the fields in prose, so it had no explicit label/value
list to reconstruct.

For a visible ordered plain-text plan, the opt-in context plugin now
checks user messages between the plan and its quoted start command.
It looks for two explicit renames of the same multi-word subject. It
can also match a field ending in “name” when at least two preceding
words match the subject. The hint quotes only the newest value as
reference data and leaves the original history unchanged. Ambiguous
later mentions, conflicting subjects, fenced examples, earlier answers
and missing plans are covered by offline tests.

The step 20 branch fixture starts with 100 exchanges. It checks that
the main request carries Willowmere while a later rename on the fork
supplies Stonebridge there. Both exclude Brindleford from the new hint.
The live probes keep the original user prompts and strict output checks.
They also check for the update on the network turn and its absence on
the two subsequent turns.

The first rename trial passed 30/30 in 73.57 s. With stronger ambiguity
checks the next run passed 30/30 in 73.43 s. An unchanged repeat scored
29/30 in 92.09 s. The network name stayed correct, but the first locker
reply at step 40 was P-762 instead of H-319. The start command precedes
the first follow-up.

The start command now also checks repeated first-field updates in the
form “Its new field is value”. The preceding sentence must refer to
the same object with the same qualifier on both updates. Conflicting
objects, cancellations and unsupported values suppress the hint.
The live probe checks that the current request cites H-319 and that
the session log retains the original start command.
With both checks enabled, two runs of the same final executable passed
30/30 each in 101.00 s and 83.80 s. All 60 requests offered no tools.
This tests one English task on one model at two history window steps.

### Chinese and mixed-language corrections

The opt-in history reminder recognizes Traditional and Simplified Chinese
order instructions and repeated corrections of a first identifier and
a named field. It uses the subject spelling from the conversation and
preserves the case of the replacement. A different subject, a question,
a cancellation or an ambiguous newer value can suppress the reminder.
It does not infer translations or use model output as correction data.

The offline fixture and `live_card_chinese_corrections` run after 100
exchanges at window steps 40 and 20. Each variant corrects the identifier
and name, then renames an unrelated group. The second variant switches
from an English rename to a Simplified Chinese one for the same subject.
Both use `go on` and `下一步`. The probe checks the actual history cut,
new values in the current request, absence of the superseded values
from the hint, exact replies, a single request per turn and zero tools.
The first Strata Qwen4 run passed 16/16 in 47.54 s.
After adding ambiguity checks, the combined run passed 46/46 in
224.62 s, including the same 16 comparisons and 30 English regression
checks. Both window steps returned R-82, 青杉, 南門 and DONE for the
Traditional Chinese list and R-82, Bluebird, 南门 and DONE for the mixed
list. These examples retain the same subject across corrections.

### Equivalent field names

The reminder now compares complete labels against six groups of
[equivalent spellings](../CONFIGURATION.md#short-continuation-requests).
It keeps the original plan label and replacement value. The same groups
apply when checking for later cancellations. Duplicate fields within a
group suppress the affected reminder. Tests also distinguish the lab
from its manager and the guest network from the employee network.

The third Chinese fixture starts with 樣本編號 and 專案團隊名稱,
corrects 样本号码, and switches from an English project team rename
to 项目团队名字改为 Bluebird. The expected replies at both window
steps are R-82, Bluebird, 南門 and DONE.
The combined Strata Qwen4 run passed 54/54 in 163.04 s with zero tool
calls, including eight checks for equivalent names, sixteen earlier
Chinese and mixed-language checks and thirty English checks.

### Paired continuation measurements on 2026-12-22

**Keep `continuation_hint` off by default.** Enable it for ordered replies
when skipping a field or returning an old value would cost more than
waiting several extra seconds. Both lists improved. The file and
programming tasks showed no accuracy gain.

| Scenario | Exact off | Exact on | Total seconds off / on | Cached input off / on |
| --- | ---: | ---: | ---: | ---: |
| English cards | 4/8 | 8/8 | 16.06 / 30.17 | 74.9% / 0.0% |
| Chinese numbered list | 12/16 | 16/16 | 19.14 / 28.45 | 87.4% / 59.2% |
| Three successive file reads | 0/6 | 0/6 | 19.25 / 28.37 | 83.4% / 66.1% |
| Programming questions | 4/6 | 4/6 | 10.90 / 10.99 | 66.4% / 66.4% |
| All turns | 20/36 | 28/36 | 65.35 / 97.98 | 81.6% / 51.9% |

**Short follow-ups alone.** Across the two lists, each setting received
six `next` and six `繼續` commands. This excludes starts, edits and
lookups. Exact answers rose from 4/12 to 12/12. Median turn time rose
from 0.354 s to 3.813 s. Cached input fell from 70,368 of 70,524 tokens
(99.8%) to 5,578 of 37,046 (15.1%). The model reported zero cached
tokens on ten of the twelve enabled follow-ups. Median request hook time
was 1.58 ms off and 3.11 ms on. This comparison measures the whole
setting, including changes to formatting instructions and tool exposure.
It cannot isolate the cost of any single instruction.

Both passes produced the same answers. Without the hint the model
returned Brindleford instead of Willowmere and added “entrance” to
Foxglove. On the Chinese list it skipped Violet after a lookup and
returned DONE one turn early. Both settings read each expected file
exactly once and included the right code, but added prose and code
fences. Both enclosed `usize` in backticks. No other tools were called.

There were 42 model requests per setting. All reported cache counts.
Total cached input was 164,782 of 201,946 tokens off and 68,874 of
132,616 on. Each pass repeated the same tasks on one local model.
The totals depend on this task mix and do not predict the cost or
accuracy of another provider or an open-ended coding session.

#### Reproducing the comparison

The opt-in [comparison](../../crates/rah-cli/tests/turn_soak/comparison.rs)
runs the same prompts with `continuation_hint` off and on, then reverses
the order for a second pass. Each scenario starts a fresh session. The
English cards and Chinese numbered list each follow 100 synthetic
exchanges with the default 200-item window and 40-item step. The other
sessions start empty. The read task uses three temporary files. The
control asks ordinary programming questions without continuation commands.

The Windows test used a dedicated offline Strata endpoint on an RTX 3060
with Qwen4-35B-A3B-Compact, MTP and thinking off, a 3,584 MiB VRAM reserve,
temperature zero and a 512-token output limit. A short warm-up preceded
the run. To repeat it, point the test at a local model on its listening
port and run it alone.

```powershell
$env:RAH_SMALL_MODEL = 'Qwen4-35B-A3B-Compact'
$env:RAH_SMALL_MODEL_PORT = '18026'
cargo test -p rah-cli --offline --locked --test turn_soak live_continuation_comparison -- --ignored --nocapture --test-threads=1
```

Each `comparison` JSON record scores the trimmed reply against the exact
answer. A strict match also requires one request and no tools, or two
requests and exactly one `fs.read` for the expected path on a file turn.
Mismatches stay in the sample. A successful test exit means the measurements
completed. Turn times include all requests and tool calls, excluding setup
and seeded history. Cache reuse is the sum of provider-reported cached
input tokens divided by the sum of input tokens across requests. Missing
counts should be reported separately.

## Branch switching regression

During the full Edge suite the edit after regeneration timed out. The
request trace contained one successful fork and no second fork. Holding
the new transcript response exposed six old entries under the new session
ID. Clearing the transcript on a session switch removed those stale actions.
The regression test holds and releases that response, then verifies that
the edited branch opens with the expected contents.
