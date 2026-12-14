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
and `RAH_SOAK_TURNS=64` to exercise the default window.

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

## Branch switching regression

During the full Edge suite the edit after regeneration timed out. The
request trace contained one successful fork and no second fork. Holding
the new transcript response exposed six old entries under the new session
ID. Clearing the transcript on a session switch removed those stale actions.
The regression test holds and releases that response, then verifies that
the edited branch opens with the expected contents.
