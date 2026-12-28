# ADR 0052: Context Overflow Recovery

Status: Accepted

Date: 2026-10-17

## Context

`context-compact` (plugin-gaps plan, G2) summarizes old history when it grows
past `trigger_chars`. The thresholds are characters because RAH has no
tokenizer (ADR 0004). A character count only approximates what a model's
context window holds, and a local model with a small window is where the
approximation is worst: a user must guess `trigger_chars` for each model, and
a wrong guess ends the turn with an HTTP 400.

opencode distinguishes three reasons to compact: `auto` (the context is
near its limit), `manual` (the user asked) and `overflow` (the provider just
refused the context as too long). Only `overflow` has an observable fact
behind it; `auto` needs a token count RAH does not have, and `manual` needs a
command surface the frontends do not share.

## Decision

1. **`ModelError::ContextOverflow(String)`** in `rah-api`: the provider says
   the request or its generation ran out of space in the context window. The HTTP
   providers read at most 8 KiB of the body of a 400, 413 or 422 response and
   map it when it contains one of the phrases OpenAI, Anthropic, llama.cpp
   and their imitators use (`rah_api::model::is_context_overflow`). Chat
   Completions also recognizes explicit context errors in HTTP 500 responses
   and streamed error frames. The provider adapter matches the body and
   returns a fixed error message. Chat Completions also checks a
   streamed `length` finish against usage for that same attempt. A configured
   `max_tokens` reached by the output takes precedence. With a known context
   capacity, the combined token count must be within one token of capacity or
   above it. With unknown capacity, a prompt of at least 32,768 tokens and a
   completion of at most 2,048 tokens qualify for a bounded recovery attempt.
   This fallback is heuristic. Missing input or output counts leave the error
   classified as output truncation.
2. **A hook, `model.overflow`** (`rah_api::hooks::ModelOverflow`), takes the
   request and returns a smaller one. `rah_api::retry::stream` (ADR 0051)
   runs it when opening fails with `ContextOverflow`. `rah_api::retry::complete`
   also recovers from this error during generation, discarding provisional
   text and tool calls from the failed attempt. It can send up to
   three progressively smaller requests immediately, outside the transient
   retry budget. Recovery stops if the encoded HTTP body stops shrinking or
   the provider rejects the last attempt. Providers without a body size use
   the compact neutral JSON representation. The HTTP providers also apply a
   32 MiB limit to the complete encoded JSON before posting and use the same
   recovery hook when the limit is exceeded. The loops report
   each resend as an `AgentEvent::ModelRetrying` with the cause and no delay.
3. **`context-compact` attaches to it.** It summarizes with the same
   machinery and cache as the normal path but with limits taken from the
   request: it keeps about a quarter of the history (at most `keep_chars`)
   and asks for the rest to be about half, whatever `trigger_chars` says. If
   the summary fails, this hook leaves the request unchanged. When percentage
   compaction is enabled and the assembled request exceeds its estimated
   budget, the plugin also runs the recovery hooks once before sending
   unless the provider's optional input count confirms the request fits.
   A provider overflow error still triggers recovery regardless of that count.
4. **Not adopted:** an `auto` switch (mounting the plugin is the switch), a
   token `buffer` (there is no token count; usage reported by providers
   arrives after the request), and `manual` compaction (a frontend command,
   not a plugin behavior).

## Consequences

- Successful recovery continues the same turn from the tool results it
  already has. Earlier compaction can reduce the number of refused requests.
- The summarizing request can itself overflow. A later overflow hook can
  still shrink the request for a resend.
- The session log is unchanged, as for normal compaction: the full
  conversation stays, and the summary exists only in the request.
- `context-default` attaches after `context-compact`. It narrows the history
  window and shortens tool output from retained turns, preserving tool call
  and result IDs. This also allows recovery when the current turn alone
  contains a large tool result. Each pass can reduce the budget further.
  User messages in the current turn, system instructions and tool
  definitions still need to fit the provider's window.
