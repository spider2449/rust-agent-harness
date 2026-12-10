# RAH — Rust Agent Harness

<img src="plugins/frontend-web/assets/logo.svg" alt="RAH — modular R logo" width="96" height="96">

RAH is a Rust agent harness built around a plugin kernel: **everything is a
plugin**. A minimal kernel owns plugin lifecycle, typed services, hooks, events,
scoped resources and configuration. Model providers, the agent loop, tools,
session logs, storage, sandboxes, policy, context, skills, scheduling and
frontends are all plugins that can be swapped or recomposed without patching
the core. RAH orchestrates inference providers; it is not an inference engine.

## Quick start

```powershell
.\scripts\update.ps1           # install/update RAH, LSP and Graphify
rah config edit                # select model, permissions and workspace
rah                            # terminal REPL
rah web                        # Web UI in the browser
rah-desktop                    # the same Web UI in a native window
```

The updater creates a profile when missing and enables LSP and Graphify without
choosing a model. RAH defaults to local llama.cpp at `http://127.0.0.1:8080`.
Use Desktop setup or `rah config edit` to select another model.
For installations made without the updater, `rah config init` asks a few
questions and creates `rah.toml`. A small profile looks like this:

```toml
model       = "llamacpp"                    # local llama.cpp; discovers the server's sole model
permissions = "full"                            # read-only | ask | auto-edit | full
features    = ["web-search"]                   # `rah features` lists them
```

API keys stay in environment variables (`ANTHROPIC_API_KEY`, ...). To try RAH
without a model or key: `rah --model mock`. Options such as `--model`,
`--permissions` and `--root` override the file for one run, and settings saved
in the Web UI are written to it. `rah config show` prints what would run.

To control when RAH asks before running CMD or PowerShell, see
[CMD and PowerShell permissions](docs/CONFIGURATION.md#cmd-and-powershell-permissions).

`.\scripts\update.ps1` installs or updates RAH together with LSP and Graphify,
backs up changed configuration and enables both integrations. A source build
uses prepared `.rah/lsp-runtime` and `.rah/graphify-no-uv-runtime` (or
`.rah/graphify-runtime`); `-LspRuntime` and `-GraphifyRuntime` select other
directories. See [runtime preparation](docs/LSP_PACKAGING.md#update-an-installed-copy).
Release mode requires a combined `graphify-bundled-lsp-bundled` ZIP listed in
`SHA256SUMS.txt`. Auto mode builds the checkout if the release lacks that package.
Without a checkout, a combined release must have been published first:

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/spider2449/rust-agent-harness/master/scripts/update.ps1)))
```

Graphify is an optional experimental graph reference. Its positioning as a
reliable code navigation capability has been withdrawn. Use source search and
source inspection as the primary workflow; graph relationships are incomplete.
See [known limitations](docs/KNOWN_ISSUES.md#graphify-incomplete-python-and-qt-relationships).

The updater enables Graphify on this computer automatically using the bundled
runtime. For other installation methods, run `rah graphify install`
once, then reopen RAH and click the Graphify
status icon (or **Plugins > Plugin pages > Graphify**). This explicit command
prepares the pinned Python package in uv's user cache, installs the integration
scripts embedded in RAH, backs up your configuration and adds the read-only
tools/page. A `graphify-bundled` package includes Node, Python and Graphify and
works offline without installing uv or any separate runtime. The lightweight
package instead requires Node.js 20+ and uv on PATH. Both work without a source checkout;
do not copy another computer's absolute plugin paths or Python cache settings.
Use `--python` for an existing prepared Python environment, or `--runtime-dir`
for a bundle outside the executable directory. In uv mode, `--offline` requires
the pinned environment to be cached. Normal startup never downloads dependencies.
See [Graphify packaging](docs/GRAPHIFY_PACKAGING.md) to build the no-uv variant.

## Build a Windows package with LSP and Graphify

From the repository root, the default command discovers the prepared LSP and
Graphify runtimes under `.rah` and packages both:

```powershell
.\scripts\package.ps1
```

Add `-SkipBuild` to reuse existing release executables:

```powershell
.\scripts\package.ps1 -SkipBuild
```

Both runtime directories must already exist and pass validation; packaging
does not create them. For another build machine, follow [LSP preparation](docs/LSP_PACKAGING.md)
and [Graphify preparation](docs/GRAPHIFY_PACKAGING.md#prepare-a-runtime).
`-LspRuntime` and `-GraphifyRuntime` override the default locations; use
`-Lightweight` to explicitly omit both. Output files are
`dist/rah-VERSION-graphify-bundled-lsp-bundled-setup.exe` and
`dist/rah-VERSION-graphify-bundled-lsp-bundled-portable.zip`. After installing the package,
run `rah graphify install --offline` once and reopen Desktop to enable Graphify.

## Documentation

- [Configuring and running RAH](docs/CONFIGURATION.md): the configuration
  file, commands, the Web UI, features, sandboxes, MCP, providers, plugin
  entries and scripts.
- [Architecture](docs/ARCHITECTURE.md) and the decision records in
  [docs/adr](docs/adr), starting with
  [ADR 0036](docs/adr/0036-plugin-kernel-everything-is-a-plugin.md).
- [Security](docs/SECURITY.md): what the policy, sandboxes and the Web UI do
  and do not guarantee.
- [Process plugins](docs/PROCESS_PLUGINS.md), [WASM plugins](docs/WASM_PLUGINS.md),
  [MCP servers](docs/MCP_SERVERS.md), [harness2](docs/HARNESS2.md).

## Status

`master` has completed phases P0 to P6 of the
[plugin-kernel pivot plan](docs/plans/2026-10-11-plugin-kernel-pivot-plan.md)
(first released as 0.40.0). See the [changelog](CHANGELOG.md) for workspace
version history. RAH runs end to end with
a mock model, OpenAI and llama.cpp through the Responses API, Anthropic
through the Messages API, and Chat Completions servers. Tool calls are guarded
by the fail-closed `policy-authority` plugin. The model plugins are tested
against deterministic local fixtures; the live OpenAI, Anthropic and DeepSeek
APIs have not been verified.

## Legacy line

The authority-first architecture ended with
[v0.35.0](https://github.com/spider2449/rust-agent-harness/releases/tag/v0.35.0)
and is preserved on branch `legacy/authority-first` (reference and critical
fixes only). Its README, architecture, security model, release gates and plans
are archived under [docs/legacy](docs/legacy/README.authority-first.md).

## Validate

```powershell
cargo fmt --check
cargo check --workspace
cargo test --workspace --no-fail-fast
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

The normal suite uses deterministic local fixtures and needs no network access,
credentials, paid API or real model. Some tests need `git` on PATH; the Python
process-plugin example runs only when a Python 3 interpreter is on PATH. The
Web UI browser tests run only when `RAH_TEST_BROWSER` names a Chromium-based
browser (Chrome, Chromium or Edge), for example
`$env:RAH_TEST_BROWSER = "C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"`.

Open problems, local-only test failures and notes for setting up another
development machine are in [Known issues](docs/KNOWN_ISSUES.md).

## Contributing

Read [AGENTS.md](AGENTS.md) before changing code. It defines the kernel,
plugin and trust rules for `master`.

## License

RAH is available under either the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.
