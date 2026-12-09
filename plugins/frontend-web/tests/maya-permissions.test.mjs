import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../assets/settings.js", import.meta.url), "utf8");
const mayaTools = [
  { name: "maya.list", permission: "read" },
  { name: "maya.move", permission: "write" },
  { name: "maya.eval_python", permission: "execute" },
];
const shell = { name: "shell.exec", permission: "execute" };

function settingsForm(decisions, tools = [...mayaTools, shell]) {
  const elements = [];
  const el = (tag, className, text) => {
    const children = [];
    const element = {
      tag, className, text, dataset: {}, children, options: children,
      get lastChild() { return children.at(-1); },
      append: (...nodes) => children.push(...nodes),
      setAttribute() {},
      addEventListener() {},
    };
    elements.push(element);
    return element;
  };
  let save;
  let saved;
  const context = vm.createContext({ el, decisions, tools,
    captureSave: (_label, callback) => { save = callback; },
    captureConfig: (_slot, _plugin, _kind, config) => { saved = JSON.stringify(config); },
  });
  vm.runInContext(source + `
    settings.tools = tools;
    settings.plugins = [{ kind: "policy-authority", config: { decisions } }];
    saveButton = captureSave;
    savePlugin = captureConfig;
    toolsForm();
  `, context);
  return {
    table: elements.find((element) => element.className === "tool-table"),
    maya: elements.find((element) => element.dataset.tool === "maya"),
    blender: elements.find((element) => element.dataset.tool === "blender"),
    async save() {
      await save();
      return JSON.parse(saved).decisions;
    },
  };
}

test("The tool table has one Maya row whose choice applies to the Maya namespace", async () => {
  const form = settingsForm({ "shell.exec": "ask" });
  assert.equal(form.maya.value, "default");
  const controls = form.table.children.slice(1).map((row) => row.lastChild.lastChild);
  assert.deepEqual(controls.map((control) => control.dataset.tool), ["maya", "shell.exec"]);
  assert.equal(controls[0], form.maya);

  for (const decision of ["allow", "ask", "deny"]) {
    form.maya.value = decision;
    const saved = await form.save();
    assert.deepEqual(saved, { "maya.*": decision, "shell.exec": "ask" });
    assert.equal(settingsForm(saved).maya.value, decision);
  }
});

test("Blender and Maya appear as separate groups and save independent rules", async () => {
  const tools = [...mayaTools, { name: "blender.doctor", permission: "read" },
    { name: "blender.prepare_bridge", permission: "write" }, shell];
  const form = settingsForm({ "maya.*": "deny", "blender.prepare_bridge": "ask" }, tools);
  const controls = form.table.children.slice(1).map((row) => row.lastChild.lastChild);
  assert.deepEqual(controls.map((control) => control.dataset.tool), ["blender", "maya", "shell.exec"]);
  assert.equal(form.blender.value, "custom");
  assert.deepEqual(await form.save(), { "maya.*": "deny", "blender.prepare_bridge": "ask" });
  form.blender.value = "ask";
  assert.deepEqual(await form.save(), { "maya.*": "deny", "blender.*": "ask" });
});

test("Maya rules are preserved until a group choice replaces them", async () => {
  const decisions = { "maya.*": "ask", "maya.eval_python": "deny", "maya.skin_*": "allow", "*": "deny" };
  const form = settingsForm(decisions);
  assert.equal(form.maya.value, "custom");
  assert.deepEqual(await form.save(), decisions);

  form.maya.value = "deny";
  assert.deepEqual(await form.save(), { "maya.*": "deny", "*": "deny" });
  form.maya.value = "default";
  assert.deepEqual(await form.save(), { "*": "deny" });

  const unmounted = settingsForm(decisions, [shell]);
  assert.equal(unmounted.maya, undefined);
  assert.deepEqual(await unmounted.save(), decisions);
});
