// RAH Web UI settings: forms over the configuration of the built-in plugins
// (model, context, policy, loop), and display preferences. Each form starts from the plugin's current
// configuration, changes only its own fields and saves through
// `/api/settings/{slot}`, so options it does not show are kept and the
// result is written to the configuration file for the next start. Every plugin
// is also available in the shared Plugins workspace.
"use strict";

const MODEL_KINDS = {
  "model-llamacpp": "llama.cpp (local server)",
  "model-openai": "OpenAI",
  "model-anthropic": "Anthropic (Claude)",
  "model-chat-completions": "OpenAI-compatible (DeepSeek, Ollama, vLLM, …)",
  "model-mock": "Mock (for testing)",
};
// Known servers of model-chat-completions; the plugin fills in their
// address, model and key variable.
const CHAT_PROVIDERS = {
  "": "Other server (enter its address)",
  deepseek: "DeepSeek (DEEPSEEK_API_KEY)",
  ollama: "Ollama (local)",
  llamacpp: "llama.cpp server (local)",
  vllm: "vLLM (local)",
};
const LOOP_KINDS = {
  "loop-react": "Standard: answer and use tools step by step",
  "loop-plan": "Plan first, then carry out each step",
};
const EFFORT_LABELS = {
  default: "Model default",
  none: "None",
  minimal: "Minimal",
  low: "Low",
  medium: "Medium",
  high: "High",
  xhigh: "Extra high",
  max: "Max",
};
const ANTHROPIC_EFFORTS = ["low", "medium", "high", "xhigh", "max"];
const CHAT_EFFORTS = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
const DEEPSEEK_EFFORTS = ["none", "low", "high", "max"];
const LEVELS = ["none", "read", "write", "execute"];

const settings = { tab: "model", plugins: [], tools: [], status: null, webSearch: null, features: [] };

function field(label, input, hint) {
  const row = el("label", "field");
  row.append(el("span", "label", label), input);
  if (hint) row.append(el("small", "", hint));
  return row;
}

// Rarely changed fields, folded under "Advanced"; open when one of them
// holds a value, so nothing set is out of sight.
function advanced(...rows) {
  const fold = el("details", "advanced");
  fold.append(el("summary", "", "Advanced"), ...rows);
  fold.open = rows.some((row) => [...row.querySelectorAll("input, select, textarea")]
    .some((input) => (input.type === "checkbox" ? input.checked : input.value !== "")));
  return fold;
}

function textInput(value, placeholder) {
  const input = el("input");
  input.value = value ?? "";
  if (placeholder) input.placeholder = placeholder;
  input.spellcheck = false;
  return input;
}

function numberInput(value, placeholder) {
  const input = textInput(value, placeholder);
  input.type = "number";
  input.min = "1";
  return input;
}

function select(options, value) {
  const node = el("select");
  for (const [key, label] of Object.entries(options)) {
    const option = el("option", "", label);
    option.value = key;
    node.append(option);
  }
  node.value = value;
  return node;
}

function effortOptions(levels) {
  return Object.fromEntries([["", EFFORT_LABELS.default], ...levels.map((level) => [level, EFFORT_LABELS[level]])]);
}

function settingsMessage(text, bad) {
  const node = $("settings-message");
  node.textContent = text || "";
  node.className = `settings-message${bad ? " bad" : ""}`;
  node.hidden = !text;
}

// Sets `key` when `value` is non-empty, removes it otherwise.
function put(config, key, value) {
  if (value === "" || value === null || value === undefined || Number.isNaN(value)) delete config[key];
  else config[key] = value;
}

function numberOrEmpty(input) {
  return input.value.trim() === "" ? "" : Number(input.value);
}

function pluginOfKinds(kinds, preferred) {
  const candidates = settings.plugins.filter((plugin) => kinds.includes(plugin.kind));
  return candidates.find((plugin) => plugin.id === preferred) || candidates.find((p) => p.state === "active") || candidates[0];
}

// Saves the `slot` settings: the server configures `plugin`, replaces it
// when `kind` differs, or mounts one, and remembers the result for the next
// start. `done` is the message shown once the plugin is active again.
async function savePlugin(slot, plugin, kind, config, label, done) {
  const result = await api(`/settings/${slot}`, {
    method: "PUT",
    body: JSON.stringify({ id: plugin?.id ?? null, kind, config }),
  });
  if (slot === "model" && result.state === "active" &&
      (plugin?.kind !== kind || ["model", "provider", "base_url", "endpoint"].some(
        (key) => (plugin.config?.[key] ?? "") !== (config[key] ?? "")))) {
    clearLatestUsage();
  }
  await reloadSettings();
  loadPlugins().catch(() => {});
  // The status may announce the switch itself; refresh it first so that the
  // save's own message, shown last, is the one that stays.
  await loadStatus().catch(() => {});
  if (result.state && result.state !== "active") {
    settingsMessage(`${label} saved, but ${result.id} is ${result.state}${result.detail ? `: ${result.detail}` : ""}`, true);
  } else {
    const kept = result.remembered ? "" : ` It holds until rah restarts, but is not kept: ${result.remember_error || "unknown reason"}.`;
    settingsMessage(`${label} saved.${done ? ` ${done(result.id)}` : ""}${kept}`);
    // Also under the conversation, where it stays after the dialog closes.
    if (done) showInfo(done(result.id));
  }
}

function saveButton(label, handler) {
  const button = el("button", "", label);
  setButtonIcon(button, "save", label, true);
  button.type = "button";
  button.addEventListener("click", async () => {
    button.disabled = true;
    settingsMessage("");
    try {
      await handler();
    } catch (error) {
      settingsMessage(error.message, true);
    } finally {
      button.disabled = false;
    }
  });
  // Shown in the dialog header, next to Close, so it stays in reach while
  // the body scrolls. The form itself keeps no placeholder.
  $("settings-actions").append(button);
  return document.createDocumentFragment();
}

// ---- Model ----------------------------------------------------------------

function modelForm() {
  const current = pluginOfKinds(Object.keys(MODEL_KINDS), settings.status?.model?.plugin);
  const config = { ...(current?.config && typeof current.config === "object" ? current.config : {}) };
  const form = el("div", "form");
  const kind = select(MODEL_KINDS, current?.kind || "model-llamacpp");
  form.append(field("Model provider", kind));
  const fields = el("div", "form");
  const contextWindow = textInput("", "Automatic");
  contextWindow.id = "model-context-window";
  contextWindow.inputMode = "numeric";
  form.append(fields, field("Context window (tokens)", contextWindow,
    "Enter the capacity in tokens, for example 32,768. Leave blank for automatic detection."));
  const inputs = {};
  const render = () => {
    const same = kind.value === current?.kind;
    const value = (key) => (same ? config[key] : undefined);
    fields.replaceChildren();
    if (kind.value === "model-llamacpp") {
      inputs.endpoint = textInput(value("endpoint"), "http://127.0.0.1:8080");
      inputs.model = textInput(value("model"), "the model the server runs");
      inputs.connect_timeout_secs = numberInput(value("connect_timeout_secs"), "30");
      inputs.read_timeout_secs = numberInput(value("read_timeout_secs"), "120");
      inputs.request_timeout_secs = numberInput(value("request_timeout_secs"), "600");
      fields.append(
        field("Server address", inputs.endpoint, "llama-server's address, on this machine or the network (such as http://192.168.1.5:8080). A key is sent only over https or to this machine."),
        field("Model name", inputs.model, "Leave empty when the server runs one model."),
        advanced(
          field("Connection timeout (seconds)", inputs.connect_timeout_secs),
          field("Read idle timeout (seconds)", inputs.read_timeout_secs, "Maximum wait for response data between reads."),
          field("Total request timeout (seconds)", inputs.request_timeout_secs, "Includes connection time and the entire streamed response."),
        ),
      );
    } else if (kind.value === "model-openai") {
      inputs.model = textInput(value("model"), "for example gpt-5-mini");
      inputs.api_key_env = textInput(value("api_key_env"), "OPENAI_API_KEY");
      inputs.endpoint = textInput(value("endpoint"), "https://api.openai.com/v1/responses");
      fields.append(
        field("Model", inputs.model, "Required."),
        advanced(
          field("API key variable", inputs.api_key_env, "The name of the environment variable that holds the key, read from rah's environment. The key itself is never stored here."),
          field("Endpoint", inputs.endpoint, "Optional."),
        ),
      );
    } else if (kind.value === "model-anthropic") {
      inputs.model = textInput(value("model"), "claude-opus-5-5");
      inputs.api_key_env = textInput(value("api_key_env"), "ANTHROPIC_API_KEY");
      inputs.effort = select(effortOptions(ANTHROPIC_EFFORTS), value("effort") || "");
      inputs.endpoint = textInput(value("endpoint"), "https://api.anthropic.com/v1/messages");
      fields.append(
        field("Model", inputs.model, "Leave empty for claude-opus-5-5."),
        field("Effort", inputs.effort, "How much the model thinks before answering; higher is slower and costs more."),
        advanced(
          field("API key variable", inputs.api_key_env, "The name of the environment variable that holds the key, read from rah's environment. The key itself is never stored here."),
          field("Endpoint", inputs.endpoint, "Optional."),
        ),
      );
    } else if (kind.value === "model-chat-completions") {
      inputs.provider = select(CHAT_PROVIDERS, value("provider") || "");
      inputs.base_url = textInput(value("base_url"), "https://… or http://host:port/v1");
      inputs.model = textInput(value("model"), "for example deepseek-chat");
      inputs.api_key_env = textInput(value("api_key_env"), "DEEPSEEK_API_KEY");
      const chatEfforts = () => inputs.provider.value === "deepseek" ? DEEPSEEK_EFFORTS : CHAT_EFFORTS;
      inputs.effort = select(effortOptions(chatEfforts()), value("effort") || "");
      inputs.provider.addEventListener("change", () => {
        const levels = chatEfforts();
        const selected = levels.includes(inputs.effort.value) ? inputs.effort.value : "";
        const next = select(effortOptions(levels), selected);
        inputs.effort.replaceChildren(...next.options);
        inputs.effort.value = selected;
      });
      fields.append(
        field("Server", inputs.provider, "A known server fills in the address, model and key variable; the fields below override them."),
        field("Address", inputs.base_url, "The base URL, before /chat/completions. HTTPS or http; a key is sent only over HTTPS or to this machine. Required for another server."),
        field("Model", inputs.model, "Leave empty for the server's default, or when it runs one model."),
        field("Effort", inputs.effort, "The selected server and model must support this reasoning level."),
        advanced(field("API key variable", inputs.api_key_env, "The name of the environment variable that holds the key, read from rah's environment. The key itself is never stored here.")),
      );
    } else {
      inputs.label = textInput(value("label"), "model-mock");
      fields.append(field("Label", inputs.label, "Shown in the mock model's replies."));
    }
    contextWindow.value = value("context_window_tokens") ?? "";
  };
  kind.addEventListener("change", render);
  render();
  form.append(
    saveButton("Save model", async () => {
      const next = kind.value === current?.kind ? { ...config } : {};
      for (const [key, input] of Object.entries(inputs)) {
        if (!input.isConnected) continue;
        if (input.type === "number" && !input.reportValidity()) return;
        put(next, key, input.type === "number" ? numberOrEmpty(input) : input.value.trim());
      }
      const context = contextWindow.value.trim();
      const tokens = Number(context.replaceAll(",", ""));
      if (context && (!/^(?:\d+|\d{1,3}(?:,\d{3})+)$/.test(context) || tokens < 1 || tokens > 4294967295)) {
        contextWindow.focus();
        throw new Error("Enter a whole number from 1 to 4,294,967,295, or leave the context window blank for automatic detection.");
      }
      put(next, "context_window_tokens", context ? tokens : "");
      if (kind.value === "model-openai" && !next.model) throw new Error("Enter the OpenAI model.");
      if (kind.value === "model-chat-completions" && !next.provider && !next.base_url) {
        throw new Error("Choose a server or enter its address.");
      }
      // The provider connects lazily, so the next message is the first
      // request to the new address or model.
      const model = next.model ? ` · ${next.model}` : "";
      await savePlugin("model", current, kind.value, next, "Model", (id) =>
        `Reconnected: ${MODEL_KINDS[kind.value]} as ${id}${model}. The next message uses it.`);
    }),
  );
  return form;
}

// ---- Assistant (context-default) ------------------------------------------

function assistantForm() {
  const plugin = pluginOfKinds(["context-default"]);
  const form = el("div", "form");
  if (!plugin) {
    form.append(el("p", "hint", "No context-default plugin is mounted, so there is no system prompt to set."));
    return form;
  }
  const config = { ...(plugin.config && typeof plugin.config === "object" ? plugin.config : {}) };
  const system = el("textarea");
  system.rows = 8;
  system.value = config.system || "";
  system.placeholder = "Instructions the model gets before every conversation, for example: Answer in Traditional Chinese. Be concise.";
  const maxItems = numberInput(config.max_items, "Automatic");
  const historyTokens = numberInput(config.max_history_tokens, "Model context window");
  historyTokens.id = "assistant-history-tokens";
  const maxChars = numberInput(config.max_chars, "Automatic");
  form.append(
    field("System prompt", system),
    advanced(
      field("History limit (estimated tokens)", historyTokens, "Leave blank to use the model context window. The current turn stays intact."),
      field("History item limit", maxItems, "Includes messages, tool calls and results. Leave blank for automatic sizing."),
      field("Legacy history limit (bytes)", maxChars, "Use this only when the token limit is blank."),
    ),
    saveButton("Save assistant", async () => {
      const next = { ...config };
      put(next, "system", system.value.trim());
      put(next, "max_items", numberOrEmpty(maxItems));
      if (historyTokens.value && maxChars.value) {
        throw new Error("Choose either tokens or bytes for the history limit.");
      }
      put(next, "max_history_tokens", numberOrEmpty(historyTokens));
      put(next, "max_chars", numberOrEmpty(maxChars));
      await savePlugin("assistant", plugin, plugin.kind, next, "Assistant");
    }),
  );
  return form;
}

// ---- Tools (policy-authority) ---------------------------------------------

// The policy's own matching: exact names win, then the longest prefix.
function matchPattern(map, name) {
  if (map && Object.prototype.hasOwnProperty.call(map, name)) return map[name];
  let best = null;
  for (const [pattern, value] of Object.entries(map || {})) {
    if (!pattern.endsWith("*")) continue;
    const prefix = pattern.slice(0, -1);
    if (name.startsWith(prefix) && (!best || prefix.length > best[0].length)) best = [prefix, value];
  }
  return best ? best[1] : undefined;
}

function levelDecision(policy, tool) {
  const assigned = matchPattern(policy.tools, tool.name);
  if (!assigned) return "deny";
  const effective = LEVELS[Math.max(LEVELS.indexOf(assigned), LEVELS.indexOf(tool.permission))];
  if ((policy.allow || ["none", "read"]).includes(effective)) return "allow";
  if ((policy.ask || ["write", "execute"]).includes(effective)) return "ask";
  return "deny";
}

const DECISION_LABELS = { allow: "allowed", ask: "asks first", deny: "off" };
const TOOL_CHOICES = { default: "Default", allow: "Allow", ask: "Ask first", deny: "Off" };
const TOOL_GROUPS = [
  { name: "maya", label: "Maya", description: "Applies to all Maya tools, including Python and MEL execution." },
  { name: "blender", label: "Blender", description: "Applies to all Blender tools, including scene edits." },
];

// One switch for web search: the server makes the policy ask before each
// `web.*` call, mounts tools-web-search and remembers the choice.
function webSearchField() {
  const state = settings.webSearch;
  if (!state?.available) return null;
  const box = el("input");
  box.type = "checkbox";
  box.id = "web-search-switch";
  box.checked = Boolean(state.enabled);
  box.addEventListener("change", async () => {
    box.disabled = true;
    settingsMessage("");
    try {
      const result = await api("/web-search", { method: "PUT", body: JSON.stringify({ enabled: box.checked }) });
      await reloadSettings();
      loadPlugins().catch(() => {});
      const kept = result.remembered ? "" : ` It holds until rah restarts, but is not kept: ${result.remember_error || "unknown reason"}.`;
      settingsMessage(result.enabled ? `Web search is on. The model asks before each search or page fetch.${kept}` : "Web search is off.");
    } catch (error) {
      box.checked = !box.checked;
      box.disabled = false;
      settingsMessage(error.message, true);
    }
  });
  const row = el("label", "field switch");
  row.append(box, el("span", "label", "Web search"));
  row.append(el("small", "", "Lets the model search the web (DuckDuckGo, Bing) and read pages. Queries go to those sites, so it asks you before each one."));
  return row;
}

// The permission modes of rah.toml (ADR 0067): which levels run and which
// ask first. A level in neither list is off.
const PERMISSION_MODES = {
  "read-only": { label: "Read-only: reading runs; writing and programs are off", allow: ["none", "read"], ask: [] },
  ask: { label: "Ask: reading runs; writing and programs ask first", allow: ["none", "read"], ask: ["write", "execute"] },
  "auto-edit": { label: "Auto-edit: reading and writing run; programs ask first", allow: ["none", "read", "write"], ask: ["execute"] },
  full: { label: "Full: every allowed tool runs without asking", allow: ["none", "read", "write", "execute"], ask: [] },
};

// The mode a policy's `allow` and `ask` are, or "custom".
function permissionMode(policy) {
  const same = (a, b) => a.length === b.length && a.every((level, i) => level === b[i]);
  const allow = policy.allow || ["none", "read"];
  const ask = policy.ask || ["write", "execute"];
  const found = Object.entries(PERMISSION_MODES).find(([, mode]) => same(allow, mode.allow) && same(ask, mode.ask));
  return found ? found[0] : "custom";
}

function toolsForm() {
  const plugin = pluginOfKinds(["policy-authority"]);
  const form = el("div", "form");
  const webSearch = webSearchField();
  if (webSearch) form.append(webSearch);
  if (!plugin) {
    form.append(el("p", "settings-message bad", "No policy plugin is mounted: every tool call runs without checks. Mount policy-authority in the Plugins panel to control tools here."));
    return form;
  }
  const policy = { ...(plugin.config && typeof plugin.config === "object" ? plugin.config : {}) };
  const current = permissionMode(policy);
  const options = Object.fromEntries(Object.entries(PERMISSION_MODES).map(([name, mode]) => [name, mode.label]));
  if (current === "custom") options.custom = "Custom (as written in rah.toml)";
  const mode = select(options, current);
  mode.id = "permissions-mode";
  form.append(field("Permissions", mode, "What the model may do without asking you. A tool the policy does not know is always off."));

  let tools = [...settings.tools];
  for (const group of TOOL_GROUPS) {
    const prefix = `${group.name}.`;
    if (!settings.tools.some((tool) => tool.name.startsWith(prefix))) continue;
    const rules = Object.keys(policy.decisions || {}).filter((name) => name.startsWith(prefix));
    tools = tools.filter((tool) => !tool.name.startsWith(prefix));
    tools.push({ ...group, permission: "mixed", group: { rule: `${prefix}*`, rules } });
  }

  // A choice per tool, for the few that need one.
  const perTool = el("details", "advanced");
  perTool.append(el("summary", "", "Advanced: a choice per tool"));
  const table = el("table", "tool-table");
  const head = el("tr");
  head.append(el("th", "", "Tool"), el("th", "", "Kind"), el("th", "", "Choice"));
  table.append(head);
  const choices = [];
  const preview = () => {
    const draft = rulesFrom(policy, mode.value);
    for (const { tool, choice } of choices) {
      if (tool.group) continue;
      choice.options[0].textContent = `Default (${DECISION_LABELS[levelDecision(draft, tool)]})`;
    }
  };
  let customized = false;
  for (const tool of tools.sort((a, b) => a.name.localeCompare(b.name))) {
    const row = el("tr");
    const name = el("td", "", tool.name);
    if (tool.description) {
      const description = tool.description.split("\n")[0];
      name.append(el("small", "description", description.length > 120 ? `${description.slice(0, 117)}…` : description));
      name.title = tool.description;
    }
    const rule = tool.group?.rule ?? tool.name;
    const hasOverrides = tool.group?.rules.some((name) => name !== rule);
    const value = hasOverrides ? "custom" : (Object.hasOwn(policy.decisions || {}, rule) ? policy.decisions[rule] : "default");
    const options = hasOverrides ? { ...TOOL_CHOICES, custom: `Custom (existing ${tool.label} tool rules)` } : TOOL_CHOICES;
    const choice = select(options, value);
    if (value !== "default") customized = true;
    choice.setAttribute("aria-label", `Choice for ${tool.name}`);
    choice.dataset.tool = tool.name;
    choices.push({ tool, choice, rule });
    row.append(name, el("td", `level level-${tool.permission}`, tool.permission), el("td", "", ""));
    row.lastChild.append(choice);
    table.append(row);
  }
  perTool.open = customized;
  perTool.append(table);
  mode.addEventListener("change", preview);
  preview();
  form.append(
    perTool,
    saveButton("Save permissions", async () => {
      const next = rulesFrom(policy, mode.value);
      // Keep decisions for patterns and for tools not offered right now.
      const decisions = { ...(policy.decisions || {}) };
      for (const { tool, choice, rule } of choices) {
        if (choice.value === "custom") continue;
        // More specific rules take precedence over the group decision.
        for (const name of tool.group?.rules ?? []) delete decisions[name];
        if (choice.value === "default") delete decisions[rule];
        else decisions[rule] = choice.value;
      }
      put(next, "decisions", Object.keys(decisions).length ? decisions : "");
      if (mode.value === "full" && current !== "full" && !window.confirm("Let the model edit files and run programs without asking?")) return;
      await savePlugin("tools", plugin, plugin.kind, next, "Permissions");
    }),
  );
  return form;
}

// The policy with `allow` and `ask` of the permission mode; "custom" keeps
// them as they are.
function rulesFrom(policy, mode) {
  const chosen = PERMISSION_MODES[mode];
  if (!chosen) return { ...policy };
  return { ...policy, allow: [...chosen.allow], ask: [...chosen.ask] };
}
// ---- Loop -----------------------------------------------------------------

function loopForm() {
  const current = pluginOfKinds(Object.keys(LOOP_KINDS), settings.status?.loop?.plugin);
  const config = { ...(current?.config && typeof current.config === "object" ? current.config : {}) };
  const form = el("div", "form");
  const kind = select(LOOP_KINDS, current?.kind || "loop-react");
  kind.id = "loop-kind";
  form.append(field("Loop", kind));
  const fields = el("div", "form");
  form.append(fields);
  const inputs = {};
  const render = () => {
    const same = kind.value === current?.kind;
    const value = (key) => (same ? config[key] : undefined);
    fields.replaceChildren();
    for (const key of Object.keys(inputs)) delete inputs[key];
    if (kind.value === "loop-react") {
      inputs.max_rounds = numberInput(value("max_rounds"), "128");
      fields.append(advanced(field("Most model rounds per message", inputs.max_rounds, "Rounds that may call tools. When they are used up, the model answers from what it has gathered.")));
    } else {
      inputs.max_steps = numberInput(value("max_steps"), "8");
      inputs.max_rounds_per_step = numberInput(value("max_rounds_per_step"), "16");
      fields.append(advanced(
        field("Most plan steps", inputs.max_steps),
        field("Most model rounds per step", inputs.max_rounds_per_step, "Rounds that may call tools. When they are used up, the step ends with what it has gathered."),
      ));
    }
  };
  kind.addEventListener("change", render);
  render();
  form.append(
    saveButton("Save loop", async () => {
      const next = kind.value === current?.kind ? { ...config } : {};
      for (const [key, input] of Object.entries(inputs)) put(next, key, numberOrEmpty(input));
      await savePlugin("loop", current, kind.value, next, "Loop", (id) => `Switched to loop ${id}. The next message uses it.`);
    }),
  );
  return form;
}

// ---- Display ----------------------------------------------------------------

// How the conversation looks. Saved at once on the server, for every browser
// on this rah, and remembered for the next start.
function displayForm() {
  const form = el("div", "form");
  const box = el("input");
  box.type = "checkbox";
  box.id = "raw-markdown";
  box.checked = Boolean(state.prefs.raw_markdown);
  box.addEventListener("change", async () => {
    box.disabled = true;
    settingsMessage("");
    try {
      await patchPrefs({ raw_markdown: box.checked }, "Markdown preference");
      state.prefs.raw_markdown = box.checked;
      await loadTranscript();
      settingsMessage(box.checked ? "Replies are shown as Markdown source." : "Replies are shown formatted.");
    } catch (error) {
      settingsMessage(error.message, true);
    } finally {
      box.disabled = false;
      // The form may have been rendered again meanwhile (a settings reload
      // finishing), from the preferences before this save: show the saved
      // value in whichever box is on the page now.
      const shown = $("raw-markdown");
      if (shown) shown.checked = Boolean(state.prefs.raw_markdown);
      box.checked = Boolean(state.prefs.raw_markdown);
    }
  });
  const row = el("label", "field switch");
  row.append(box, el("span", "label", "Show replies as raw Markdown"));
  row.append(el("small", "", "Off: the model's replies are formatted (headings, lists, tables, code). On: they are shown as the Markdown text the model wrote."));
  form.append(row);

  const themes = el("label", "field");
  themes.append(el("span", "label", "Theme"));
  const select = el("select");
  select.id = "theme";
  for (const [id, label] of THEMES) {
    const option = el("option", "", label);
    option.value = id;
    select.append(option);
  }
  select.value = currentTheme();
  select.disabled = savingTheme;
  select.addEventListener("change", async () => {
    const before = state.prefs.theme;
    savingTheme = true;
    select.disabled = true;
    // Shown at once; kept on the server for every window on this rah.
    state.prefs.theme = select.value === "system" ? undefined : select.value;
    applyTheme();
    const revision = themeRevision;
    settingsMessage("");
    try {
      await patchPrefs({ theme: state.prefs.theme ?? null }, "Theme");
    } catch (error) {
      // Another window may have saved a newer theme while we waited.
      if (revision === themeRevision) {
        state.prefs.theme = before;
        applyTheme();
      }
      if ($("settings-dialog").open) settingsMessage(error.message, true);
      else showNotice(error.message);
    } finally {
      savingTheme = false;
      if ($("theme")) $("theme").disabled = false;
    }
  });
  themes.append(select, el("small", "", "Follow the system, or pick a theme. It applies to every window of this rah, in the browser and on the desktop."));
  form.append(themes);
  const scale = el("select");
  scale.id = "ui-scale";
  const currentScale = currentUiScale();
  const scales = [...new Set([75, 90, 100, 110, 125, 150, 175, 200, currentScale])].sort((a, b) => a - b);
  for (const value of scales) {
    const option = el("option", "", value === 100 ? "100% (original size)" : `${value}%`);
    option.value = String(value);
    scale.append(option);
  }
  scale.value = String(currentScale);
  scale.addEventListener("change", async () => {
    if (!scale.reportValidity()) return;
    const before = currentUiScale();
    state.prefs.ui_scale = Number(scale.value);
    applyUiScale();
    scale.disabled = true;
    settingsMessage("");
    try {
      await patchPrefs({ ui_scale: state.prefs.ui_scale }, "UI scale");
    } catch (error) {
      state.prefs.ui_scale = before;
      applyUiScale();
      scale.value = before;
      settingsMessage(error.message, true);
    } finally {
      scale.disabled = false;
    }
  });
  scale.required = true;
  form.append(field("UI scale (%)", scale, "75-200%. Default: 100% (original size). Scales text, controls and spacing. Saved for the browser and desktop; restored when a window opens."));
  return form;
}

// ---- Features --------------------------------------------------------------

// Features with a home of their own elsewhere: web search in Permissions,
// planning under Model > How the assistant works.
const FEATURES_SHOWN_ELSEWHERE = ["web-search", "plan", "skills"];

function featureSwitch(feature, label = feature.name) {
  const box = el("input");
  box.type = "checkbox";
  box.checked = Boolean(feature.enabled);
  box.dataset.feature = feature.name;
  box.addEventListener("change", async () => {
    box.disabled = true;
    settingsMessage("");
    try {
      const result = await api(`/features/${encodeURIComponent(feature.name)}`, {
        method: "PUT",
        body: JSON.stringify({ enabled: box.checked }),
      });
      await reloadSettings();
      loadPlugins().catch(() => {});
      const kept = result.remembered ? "" : ` It holds until rah restarts, but is not kept: ${result.remember_error || "unknown reason"}.`;
      settingsMessage(`${feature.name} is ${result.enabled ? "on" : "off"}.${kept}`);
    } catch (error) {
      box.checked = !box.checked;
      box.disabled = false;
      settingsMessage(error.message, true);
    }
  });
  const row = el("label", "field switch");
  row.append(box, el("span", "label", label), el("small", "", feature.summary));
  return row;
}

// One switch per feature; a switch applies at once and is written to rah.toml.
function featuresForm() {
  const form = el("div", "form");
  const features = settings.features.filter((feature) => !FEATURES_SHOWN_ELSEWHERE.includes(feature.name));
  if (!features.length) {
    form.append(el("p", "hint", "This rah has no features to switch."));
    return form;
  }
  form.append(el("p", "hint", "Extra capabilities. A switch applies at once and is kept in rah.toml."));
  for (const feature of features) {
    form.append(featureSwitch(feature, ({ maya: "Maya", blender: "Blender" })[feature.name] ?? feature.name));
    if (feature.name === "compact" && feature.enabled) {
      const plugin = pluginOfKinds(["context-compact"]);
      if (plugin) form.append(compactSettings(plugin));
    }
    if (feature.name === "blender" && feature.enabled) {
      form.append(blenderFeatureActions());
    }
  }
  return form;
}

function compactSettings(plugin) {
  const config = { ...plugin.config };
  const trigger = numberInput(config.trigger_percent, "Use character limit");
  trigger.id = "compact-trigger-percent";
  trigger.max = "100";
  return sections(["Context compaction", () => {
    const form = el("div", "form");
    form.append(
      field("Compact at context usage (%)", trigger,
        "Enter a whole number from 1 to 100. Leave blank to use the character limit."),
      saveButton("Save compaction", async () => {
        const percent = numberOrEmpty(trigger);
        if (trigger.validity.badInput || (percent !== "" &&
            (!Number.isInteger(percent) || percent < 1 || percent > 100))) {
          throw new Error("Enter a whole percentage from 1 to 100.");
        }
        const next = { ...config };
        put(next, "trigger_percent", percent);
        await savePlugin("compact", plugin, plugin.kind, next, "Compaction");
      }),
    );
    return form;
  }]);
}

function blenderFeatureActions() {
  const panel = el("div", "form");
  const controls = el("div", "actions");
  const output = el("div", "form");
  output.setAttribute("aria-live", "polite");
  const buttons = [];
  for (const [action, label] of [["doctor", "Check connection"], ["capture", "Capture viewport"], ["bridge", "Download Bridge"]]) {
    const button = el("button", "", label);
    button.type = "button";
    buttons.push(button);
    button.addEventListener("click", async () => {
      buttons.forEach((item) => { item.disabled = true; });
      output.replaceChildren(el("p", "hint", "Waiting for Blender…"));
      try {
        const result = await api(`/features/blender/${action}`, { method: "POST" });
        const data = result.content.find((item) => item.type === "json")?.value;
        if (result.is_error) throw new Error(renderContent(result));
        output.replaceChildren();
        if (action === "bridge") {
          const url = URL.createObjectURL(new Blob([data.source], { type: "text/x-python" }));
          const link = el("a");
          link.href = url;
          link.download = data.filename;
          link.click();
          setTimeout(() => URL.revokeObjectURL(url), 1000);
          output.append(el("p", "hint", "Open the downloaded file in Blender’s Text Editor and click Run Script, or install it from Preferences → Add-ons."));
        } else if (action === "capture") {
          const image = result.content.find((item) => item.type === "image" && item.value.media_type === "image/png");
          if (!image) throw new Error("Blender returned no viewport image.");
          const preview = el("img", "blender-viewport-preview");
          preview.src = `data:image/png;base64,${image.value.data}`;
          preview.alt = "Blender 3D Viewport";
          output.append(preview, el("p", "hint", `${data.width} × ${data.height} · ${data.scene}`));
        } else {
          const session = data.session;
          output.append(el("p", "hint", session.connected
            ? `Connected to Blender ${session.blender} · ${session.scene}${session.bridge_version ? ` · Bridge ${session.bridge_version}` : ""}`
            : session.error || "Blender is disconnected."));
          if (session.instructions) output.append(el("p", "hint", session.instructions));
        }
      } catch (error) {
        output.replaceChildren(el("p", "settings-message bad", error.message));
      } finally {
        buttons.forEach((item) => { item.disabled = false; });
      }
    });
    controls.append(button);
  }
  panel.append(el("p", "hint", "In Blender’s 3D Viewport press N, then choose RAH → Connect."), controls, output);
  return panel;
}

function skillsForm() {
  const page = el("div", "form");
  const feature = settings.features.find((item) => item.name === "skills");
  if (!feature) {
    page.append(el("p", "hint", "Skills are unavailable in this configuration."));
    return page;
  }
  page.append(featureSwitch(feature, "Enable skills"));
  if (!feature.enabled) return page;

  const list = el("div", "form");
  const form = el("form", "form");
  const name = textInput("", "review-rust");
  name.name = "name";
  name.required = true;
  name.maxLength = 64;
  name.pattern = "[a-z0-9_\\-]{1,64}";
  const body = el("textarea");
  body.name = "text";
  body.rows = 5;
  body.required = true;
  const add = el("button", "", "Add skill");
  add.type = "submit";
  form.append(field("Skill name", name, "Use lowercase letters, digits, hyphens or underscores."),
    field("Instructions (Markdown)", body), add);
  page.append(el("h3", "section-title", "Local skills"), list,
    el("h3", "section-title", "Add skill"), form);
  page.append(packageSettings());

  let revision = 0;
  async function refresh() {
    const current = ++revision;
    try {
      const names = await api("/skills");
      if (current !== revision) return;
      list.replaceChildren();
      if (!names.length) list.append(el("p", "hint", "No local skills. Skills installed from repositories appear under Skill packages."));
      for (const skill of names) {
        const row = el("div", "skill-row");
        const remove = el("button", "ghost", "Delete");
        remove.type = "button";
        remove.setAttribute("aria-label", `Delete ${skill}`);
        remove.addEventListener("click", async () => {
          if (!window.confirm(`Delete skill "${skill}"?`)) return;
          remove.disabled = true;
          try {
            await api(`/skills/${encodeURIComponent(skill)}`, { method: "DELETE" });
            if (page.isConnected) settingsMessage(`Deleted ${skill}.`);
            await refresh();
          } catch (error) {
            if (page.isConnected) settingsMessage(error.message, true);
            remove.disabled = false;
          }
        });
        row.append(el("span", "", skill), remove);
        list.append(row);
      }
    } catch (error) {
      if (current === revision) list.replaceChildren(el("p", "settings-message bad", error.message));
    }
  }
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (add.disabled) return;
    name.disabled = body.disabled = add.disabled = true;
    try {
      const skill = await api("/skills", { method: "POST", body: JSON.stringify({ name: name.value, text: body.value }) });
      form.reset();
      if (page.isConnected) settingsMessage(`Added ${skill.name}.`);
      await refresh();
    } catch (error) {
      if (page.isConnected) settingsMessage(error.message, true);
    } finally {
      name.disabled = body.disabled = add.disabled = false;
    }
  });
  refresh();
  return page;
}

function packageSettings() {
  const panel = el("div", "form");
  const installed = el("div", "form");
  const source = textInput("", "https://github.com/obra/superpowers");
  const preview = el("button", "", "Preview package");
  preview.type = "button";
  const selection = el("div", "form");
  const message = el("p", "hint");
  message.setAttribute("role", "status");
  panel.append(el("h3", "section-title", "Skill packages"), installed,
    field("Public GitHub repository", source), preview, selection, message);

  async function refresh() {
    try {
      const packages = await api("/skill-packages");
      installed.replaceChildren();
      for (const item of packages) {
        const row = el("div", "skill-row");
        const remove = el("button", "ghost", "Remove package");
        remove.type = "button";
        remove.addEventListener("click", async () => {
          if (!window.confirm(`Remove ${item.repository} and its ${Object.keys(item.skills).length} installed skills?`)) return;
          remove.disabled = true;
          try {
            await api("/skill-packages/" + item.repository.split("/").map(encodeURIComponent).join("/"), { method: "DELETE" });
            message.textContent = `Removed ${item.repository}.`;
            await refresh();
          } catch (error) {
            remove.disabled = false;
            message.textContent = error.message;
          }
        });
        const details = el("details");
        details.append(el("summary", "", item.repository), el("p", "hint", item.revision),
          el("p", "", Object.keys(item.skills).join(", ")));
        row.append(details, remove);
        installed.append(row);
      }
    } catch (error) {
      message.textContent = error.message;
    }
  }
  source.addEventListener("input", () => { selection.replaceChildren(); message.textContent = ""; });
  preview.addEventListener("click", async () => {
    source.disabled = preview.disabled = true;
    selection.replaceChildren();
    message.textContent = "Loading package…";
    try {
      const item = await api("/skill-packages/preview", { method: "POST", body: JSON.stringify({ repository: source.value }) });
      message.textContent = "";
      selection.append(el("p", "hint", `${item.repository} · ${item.revision.slice(0, 12)}`));
      const startup = el("input");
      startup.type = "checkbox";
      startup.checked = item.startup;
      const choices = [];
      for (const [name, description] of Object.entries(item.skills)) {
        const box = el("input");
        box.type = "checkbox";
        box.checked = true;
        box.value = name;
        choices.push(box);
        const row = el("label", "field switch");
        row.append(box, el("span", "label", name), el("small", "", description));
        selection.append(row);
        if (item.startup && name === "using-superpowers") box.addEventListener("change", () => {
          startup.disabled = !box.checked;
        });
      }
      if (item.startup) {
        const row = el("label", "field switch");
        row.append(startup, el("span", "label", "Include Superpowers startup instructions"));
        selection.append(row);
      }
      const install = el("button", "", "Install selected skills");
      install.type = "button";
      selection.append(install);
      install.addEventListener("click", async () => {
        const skills = choices.filter((box) => box.checked).map((box) => box.value);
        if (!skills.length) { message.textContent = "Select at least one skill."; return; }
        const useStartup = startup.checked && !startup.disabled;
        const controls = [install, preview, source, ...choices, ...(useStartup ? [startup] : [])];
        controls.forEach((control) => { control.disabled = true; });
        message.textContent = "Installing package…";
        try {
          await api("/skill-packages", { method: "POST", body: JSON.stringify({ repository: item.repository,
            revision: item.revision, skills, startup: useStartup }) });
          selection.replaceChildren();
          message.textContent = `Installed ${skills.length} skills from ${item.repository}.`;
          await refresh();
        } catch (error) { message.textContent = error.message; }
        finally { controls.forEach((control) => { control.disabled = false; }); }
      });
    } catch (error) { message.textContent = error.message; }
    finally { source.disabled = preview.disabled = false; }
  });
  refresh();
  return panel;
}

// ---- Dialog ---------------------------------------------------------------

// A tab of sections, each with a heading and its own form.
function sections(...parts) {
  const page = el("div", "form");
  for (const [title, form] of parts) {
    page.append(el("h3", "section-title", title), form());
  }
  return page;
}

// The shared plugin workspace and task-oriented shortcuts over its settings.
const FORMS = {
  plugins: () => {
    const workspace = $("plugin-workspace");
    loadCatalog().then(() => loadPlugins()).catch(report);
    return workspace;
  },
  model: () => sections(["Model", modelForm], ["How the assistant works", loopForm]),
  assistant: assistantForm,
  skills: skillsForm,
  tools: toolsForm,
  features: () => sections(["Features", featuresForm], ["Display", displayForm]),
};

function renderSettings() {
  restorePluginWorkspace();
  $("settings-dialog").classList.toggle("plugin-settings", settings.tab === "plugins");
  for (const button of document.querySelectorAll("#settings-tabs button")) {
    button.classList.toggle("current", button.dataset.tab === settings.tab);
    button.setAttribute("aria-selected", String(button.dataset.tab === settings.tab));
  }
  // The tab's forms add their save buttons to the header again.
  $("settings-actions").replaceChildren();
  $("settings-body").replaceChildren(FORMS[settings.tab]());
}

// A single editor and draft is shared with the layout's Plugins panel.
function restorePluginWorkspace() {
  const workspace = $("plugin-workspace");
  if (workspace.parentElement !== $("plugins-panel")) $("plugins-panel").append(workspace);
}

async function reloadSettings() {
  const [plugins, info, status, webSearch, features] = await Promise.all([
    api("/plugins"),
    api("/info"),
    api("/status").catch(() => null),
    api("/web-search").catch(() => null),
    api("/features").catch(() => []),
  ]);
  settings.plugins = plugins;
  settings.webSearch = webSearch;
  settings.features = features;
  settings.tools = info.tools;
  settings.status = status;
  renderSettings();
}

async function openSettings(tab) {
  if (tab) settings.tab = tab;
  if (!FORMS[settings.tab]) settings.tab = "model";
  settingsMessage("");
  $("settings-dialog").showModal();
  try {
    await reloadSettings();
  } catch (error) {
    settingsMessage(error.message, true);
  }
}

function setupSettings() {
  $("open-settings").addEventListener("click", () => openSettings());
  $("settings-close").addEventListener("click", () => $("settings-dialog").close());
  $("settings-dialog").addEventListener("close", restorePluginWorkspace);
  for (const button of document.querySelectorAll("#settings-tabs button")) {
    button.addEventListener("click", () => {
      settings.tab = button.dataset.tab;
      settingsMessage("");
      renderSettings();
    });
  }
}
