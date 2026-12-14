//! Features: the opt-in capabilities a user wants, such as program execution
//! or web search, each described once as the plugins to mount and the policy
//! entries they need. A feature is applied to a [`Distribution`] by name, from
//! `--with <feature>[=<args>]`, from `features = [...]` in `rah.toml`, or
//! both, so a user never edits several plugins by hand.
//!
//! Applying a feature only edits the distribution before boot. It adds no
//! behavior of its own, grants nothing the policy does not ask about, and is
//! idempotent: a plugin that is already mounted stays, and a policy entry that
//! already exists is kept.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::{Distribution, PluginSpec};

/// Where a feature's plugin is inserted in the plugin list.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Place {
    /// Right after the last sandbox plugin, which its tools start through.
    AfterSandbox,
    /// Before the agent loop, which is where tool and context plugins sit.
    BeforeLoop,
    /// After the agent loop, before the frontend: for plugins that use it.
    BeforeFrontend,
}

/// What a feature does to the plugin list.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Mount {
    /// Mounts `kind` unless it is already mounted.
    Plugin { kind: &'static str, place: Place },
    /// A bundled process plugin with a stable instance id.
    Process {
        id: &'static str,
        config: fn() -> Value,
    },
    /// Swaps a mounted plugin for another one.
    Replace {
        from: &'static str,
        to: &'static str,
    },
}

/// One opt-in capability.
#[derive(Debug)]
pub struct Feature {
    pub name: &'static str,
    pub summary: &'static str,
    /// Usage of the argument, when the feature takes one.
    pub argument: Option<&'static str>,
    /// At least one of these plugin kinds must be mounted, when not empty.
    pub(crate) needs_any: &'static [&'static str],
    pub(crate) mount: Mount,
    /// The configuration key the comma-separated argument fills, as a list.
    argument_key: Option<&'static str>,
    /// Policy permission assignments, `(tool pattern, level)`.
    pub(crate) tools: &'static [(&'static str, &'static str)],
    /// Policy decisions, `(tool pattern, decision)`.
    pub(crate) decisions: &'static [(&'static str, &'static str)],
}

/// Every feature, in the order `rah features` shows them.
pub const FEATURES: [Feature; 15] = [
    Feature {
        name: "shell",
        summary: "run programs (`shell.exec`); the policy asks before each call",
        argument: Some("programs, such as git,cargo; any program when omitted"),
        needs_any: &["sandbox-process", "sandbox-os"],
        mount: Mount::Plugin {
            kind: "tools-shell",
            place: Place::AfterSandbox,
        },
        argument_key: Some("allow_programs"),
        tools: &[("shell.exec", "execute")],
        decisions: &[],
    },
    Feature {
        name: "web-search",
        summary: "web search and page reading (`web.*`); the policy asks before each call",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "tools-web-search",
            place: Place::BeforeLoop,
        },
        argument_key: None,
        tools: &[("web.*", "read")],
        decisions: &[("web.*", "ask")],
    },
    Feature {
        name: "maya",
        summary: "work with Maya 2023+ scenes and test Maya plug-ins",
        argument: None,
        needs_any: &["policy-authority"],
        mount: Mount::Process {
            id: "tools-maya",
            config: maya_launch,
        },
        argument_key: None,
        tools: &[
            ("maya.plugin_guide", "read"),
            ("maya.validate_python", "read"),
            ("maya.locate", "read"),
            ("maya.doctor", "read"),
            ("maya.session", "read"),
            ("maya.capture_viewport", "read"),
            ("maya.list", "read"),
            ("maya.inspect", "read"),
            ("maya.scene_info", "read"),
            ("maya.scene_nodes", "read"),
            ("maya.mesh_info", "read"),
            ("maya.uv_info", "read"),
            ("maya.uv_check", "read"),
            ("maya.skin_info", "read"),
            ("maya.skin_check", "read"),
            ("maya.asset_preflight", "read"),
            ("maya.asset_preflight_batch", "read"),
            ("maya.export_fbx", "write"),
            ("maya.export_fbx_batch", "write"),
            ("maya.skin_weights", "read"),
            ("maya.skin_normalize_preview", "read"),
            ("maya.skin_normalize_apply", "write"),
            ("maya.skin_prune_preview", "read"),
            ("maya.skin_prune_apply", "write"),
            ("maya.get_attribute", "read"),
            ("maya.group_nodes", "write"),
            ("maya.reparent_node", "write"),
            ("maya.extrude_faces", "write"),
            ("maya.bevel_edges", "write"),
            ("maya.materials", "read"),
            ("maya.create_material", "write"),
            ("maya.assign_material", "write"),
            ("maya.set_playback_range", "write"),
            ("maya.set_current_frame", "write"),
            ("maya.set_keyframe", "write"),
            ("maya.keyframes", "read"),
            ("maya.select", "write"),
            ("maya.plugin_status", "read"),
            ("maya.help", "read"),
            ("maya.api_help", "read"),
            ("maya.create", "write"),
            ("maya.move", "write"),
            ("maya.rotate", "write"),
            ("maya.scale", "write"),
            ("maya.eval_mel", "execute"),
            ("maya.eval_python", "execute"),
            ("maya.python_paths", "read"),
        ],
        decisions: &[],
    },
    Feature {
        name: "blender",
        summary: "connect Blender 5.3+ and work with scene objects, materials, and animation",
        argument: None,
        needs_any: &["policy-authority"],
        mount: Mount::Process {
            id: "tools-blender",
            config: blender_launch,
        },
        argument_key: None,
        tools: &[
            ("blender.addon_guide", "read"),
            ("blender.locate", "read"),
            ("blender.session", "read"),
            ("blender.list", "read"),
            ("blender.inspect", "read"),
            ("blender.create", "write"),
            ("blender.move", "write"),
            ("blender.doctor", "read"),
            ("blender.bridge_source", "read"),
            ("blender.capture_viewport", "read"),
            ("blender.workflow", "read"),
            ("blender.set_view", "write"),
            ("blender.asset_preflight", "read"),
            ("blender.modifiers", "read"),
            ("blender.add_modifier", "write"),
            ("blender.export_glb", "write"),
            ("blender.export_animation", "write"),
            ("blender.uv_info", "read"),
            ("blender.uv_check", "read"),
            ("blender.project_uv", "write"),
            ("blender.stage_info", "read"),
            ("blender.create_camera", "write"),
            ("blender.activate_camera", "write"),
            ("blender.create_light", "write"),
            ("blender.render_preview", "write"),
            ("blender.render_contact_sheet", "write"),
            ("blender.render_sequence", "write"),
            ("blender.bake_texture", "write"),
            ("blender.transform_batch", "write"),
            ("blender.scene_info", "read"),
            ("blender.scene_objects", "read"),
            ("blender.mesh_info", "read"),
            ("blender.mesh_components", "read"),
            ("blender.edit_mesh", "write"),
            ("blender.create_armature", "write"),
            ("blender.rig_info", "read"),
            ("blender.set_skin_weights", "write"),
            ("blender.materials", "read"),
            ("blender.material_textures", "read"),
            ("blender.set_pbr_texture", "write"),
            ("blender.keyframes", "read"),
            ("blender.animation_info", "read"),
            ("blender.keyframe_batch", "write"),
            ("blender.prepare_bridge", "write"),
            ("blender.create_material", "write"),
            ("blender.assign_material", "write"),
            ("blender.select", "write"),
            ("blender.rotate", "write"),
            ("blender.scale", "write"),
            ("blender.reparent", "write"),
            ("blender.set_playback_range", "write"),
            ("blender.set_current_frame", "write"),
            ("blender.set_keyframe", "write"),
        ],
        decisions: &[],
    },
    Feature {
        name: "format",
        summary: "run the project's formatter on files the write tools changed",
        argument: None,
        needs_any: &["sandbox-process", "sandbox-os"],
        mount: Mount::Plugin {
            kind: "format-on-write",
            place: Place::AfterSandbox,
        },
        argument_key: None,
        tools: &[],
        decisions: &[],
    },
    Feature {
        name: "lsp",
        summary: "append language server diagnostics to the output of file-writing tools",
        argument: None,
        needs_any: &["sandbox-process", "sandbox-os"],
        mount: Mount::Plugin {
            kind: "lsp-diagnostics",
            place: Place::AfterSandbox,
        },
        argument_key: None,
        tools: &[],
        decisions: &[],
    },
    Feature {
        name: "compact",
        summary: "summarize old history with the model instead of dropping it",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "context-compact",
            place: Place::BeforeLoop,
        },
        argument_key: None,
        tools: &[],
        decisions: &[],
    },
    Feature {
        name: "instructions",
        summary: "give the model the workspace's AGENTS.md (text only; it grants nothing)",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "context-instructions",
            place: Place::BeforeLoop,
        },
        argument_key: None,
        tools: &[],
        decisions: &[],
    },
    Feature {
        name: "telemetry",
        summary: "write one JSON line per turn, model request and tool call; the Web UI's Usage view",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "telemetry-log",
            place: Place::BeforeLoop,
        },
        argument_key: None,
        tools: &[],
        decisions: &[],
    },
    Feature {
        name: "todo",
        summary: "a per-session goal, decisions and task list (`todo.*`), shown in the Web UI",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "todo",
            place: Place::BeforeLoop,
        },
        argument_key: None,
        tools: &[("todo.*", "none")],
        decisions: &[],
    },
    Feature {
        name: "plugin-builder",
        summary: "describe a plugin and the model writes it (`plugins.*`); saving asks first, you enable it in My plugins",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "plugin-builder",
            place: Place::BeforeLoop,
        },
        argument_key: None,
        tools: &[
            ("plugins.guide", "none"),
            ("plugins.list", "read"),
            ("plugins.read", "read"),
            ("plugins.save", "write"),
        ],
        decisions: &[],
    },
    Feature {
        name: "titles",
        summary: "name each session from its first turn (one extra model request per session)",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "session-titles",
            place: Place::BeforeLoop,
        },
        argument_key: None,
        tools: &[],
        decisions: &[],
    },
    Feature {
        name: "skills",
        summary: "skills from the data directory, listed to the model and loaded on demand (`skills.*`)",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "skills-fs",
            place: Place::BeforeLoop,
        },
        argument_key: None,
        tools: &[("skills.*", "read")],
        decisions: &[],
    },
    Feature {
        name: "scheduler",
        summary: "background and repeated jobs, and `agent.delegate` to hand a task to a subagent",
        argument: None,
        needs_any: &[],
        mount: Mount::Plugin {
            kind: "scheduler-basic",
            place: Place::BeforeFrontend,
        },
        argument_key: None,
        tools: &[("agent.*", "read")],
        decisions: &[],
    },
    Feature {
        name: "plan",
        summary: "plan first, then execute step by step (`loop-plan` for `loop-react`)",
        argument: None,
        needs_any: &[],
        mount: Mount::Replace {
            from: "loop-react",
            to: "loop-plan",
        },
        argument_key: None,
        tools: &[],
        decisions: &[],
    },
];

fn dcc_python() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("runtime/bin/python.exe")))
        .filter(|python| python.is_file())
        .unwrap_or_else(|| "python.exe".into())
}

fn dcc_bootstrap(module: &str) -> String {
    // Read the bundled source from initialize so the Windows command line stays small.
    format!(
        "import json, sys\n\
                     first = sys.stdin.buffer.readline()\n\
                     source = json.loads(first)['params']['config']['source']\n\
                     namespace = {{'__name__': '{module}'}}\n\
                     exec(compile(source, '{module}.py', 'exec'), namespace)\n\
                     namespace['run'](first)"
    )
}

fn maya_launch() -> Value {
    serde_json::json!({
        "program": dcc_python(),
        "call_timeout_ms": 150000,
        "inherit_env": ["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "USERPROFILE",
                        "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "USERNAME", "USERDOMAIN",
                        "RAH_MAYA_EXE", "RAH_MAYA_PORT_NAME", "MAYA_LOCATION", "MAYA_APP_DIR",
                        "MAYA_MODULE_PATH", "ADSKFLEX_LICENSE_FILE"],
        "args": ["-I", "-B", "-c", dcc_bootstrap("rah_maya")],
        "plugin": {
            "source": include_str!("../../../plugins/tools-maya/rah_maya.py"),
            "scene_tools": include_str!("../../../plugins/tools-maya/scene_tools.py"),
        },
    })
}

fn blender_launch() -> Value {
    serde_json::json!({
        "program": dcc_python(),
        "call_timeout_ms": 150000,
        "inherit_env": ["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "USERPROFILE",
                        "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "ProgramFiles", "RAH_BLENDER_EXE"],
        "args": ["-I", "-B", "-c", dcc_bootstrap("rah_blender")],
        "plugin": {
            "source": include_str!("../../../plugins/tools-blender/rah_blender.py"),
            "bridge": include_str!("../../../plugins/tools-blender/scene_bridge.py"),
        },
    })
}

/// The feature called `name`.
pub fn feature(name: &str) -> Option<&'static Feature> {
    FEATURES.iter().find(|feature| feature.name == name)
}

impl Feature {
    /// The plugin kind it mounts, which is also that plugin's instance id;
    /// `None` for a feature that swaps a plugin.
    pub(crate) fn mounts(&self) -> Option<&'static str> {
        match self.mount {
            Mount::Plugin { kind, .. } => Some(kind),
            Mount::Process { id, .. } => Some(id),
            Mount::Replace { .. } => None,
        }
    }
}

/// The feature names, for messages.
fn names() -> String {
    FEATURES
        .iter()
        .map(|feature| feature.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A feature that was applied to a distribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    /// The request as given, such as `shell=git`.
    pub request: String,
    /// The plugin kind it newly mounted, when it did.
    pub mounted: Option<String>,
}

/// A feature request: `name`, or `name=a,b` with an argument.
pub fn parse_request(request: &str) -> (&str, Vec<String>) {
    let (name, argument) = request.split_once('=').unwrap_or((request, ""));
    let arguments = argument
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    (name.trim(), arguments)
}

impl Distribution {
    /// Applies the feature request `request` (`name` or `name=a,b`).
    pub fn enable(&mut self, request: &str) -> Result<(), String> {
        let (name, arguments) = parse_request(request);
        let feature = feature(name)
            .ok_or_else(|| format!("unknown feature `{name}`; available: {}", names()))?;
        let mounted = feature.apply(self, &arguments)?;
        let applied = Applied {
            request: request.trim().to_owned(),
            mounted: mounted.map(str::to_owned),
        };
        if !self
            .applied
            .iter()
            .any(|done| done.request == applied.request)
        {
            self.applied.push(applied);
        }
        Ok(())
    }

    /// Applies the features listed in the distribution file and the defaults
    /// for user configurations.
    pub fn apply_features(&mut self) -> Result<(), String> {
        let compact = self.user.as_ref().map(|user| user.compact != Some(false));
        for request in std::mem::take(&mut self.features) {
            if compact == Some(false) && parse_request(&request).0 == "compact" {
                continue;
            }
            self.enable(&request)
                .map_err(|error| format!("features: {error}"))?;
        }
        match compact {
            Some(true)
                if !self
                    .plugin
                    .iter()
                    .any(|spec| spec.plugin_id().as_str() == "context-compact") =>
            {
                self.enable("compact")?;
            }
            Some(false) => self.plugin.retain(|spec| spec.kind != "context-compact"),
            _ => {}
        }
        Ok(())
    }
}

impl Feature {
    /// Applies the feature; returns the plugin kind it newly mounted, if any.
    fn apply(
        &self,
        distribution: &mut Distribution,
        arguments: &[String],
    ) -> Result<Option<&'static str>, String> {
        if !arguments.is_empty() && self.argument_key.is_none() {
            return Err(format!("feature `{}` takes no argument", self.name));
        }
        if !self.needs_any.is_empty()
            && !distribution
                .plugin
                .iter()
                .any(|spec| self.needs_any.contains(&spec.kind.as_str()))
        {
            return Err(format!(
                "feature `{}` needs a {} plugin in the distribution",
                self.name,
                self.needs_any
                    .iter()
                    .map(|kind| format!("`{kind}`"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            ));
        }
        // The policy entries go in first, so the tools are never mounted
        // without them.
        self.assign_policy(distribution);
        match self.mount {
            Mount::Plugin { kind, place } => {
                Ok(self.mount_plugin(distribution, kind, place, arguments))
            }
            Mount::Process { id, .. } => {
                Ok(self.mount_plugin(distribution, id, Place::BeforeLoop, arguments))
            }
            Mount::Replace { from, to } => {
                if distribution.replace(from, to) {
                    Ok(Some(to))
                } else if distribution.plugin.iter().any(|spec| spec.kind == to) {
                    Ok(None)
                } else {
                    Err(format!(
                        "feature `{}` needs a `{from}` plugin to replace",
                        self.name
                    ))
                }
            }
        }
    }

    /// Mounts `kind` unless it is mounted; returns it when newly mounted.
    fn mount_plugin(
        &self,
        distribution: &mut Distribution,
        kind: &'static str,
        place: Place,
        arguments: &[String],
    ) -> Option<&'static str> {
        let argument = self
            .argument_key
            .filter(|_| !arguments.is_empty())
            .map(|key| {
                let list = arguments.iter().cloned().map(Value::String).collect();
                (key, Value::Array(list))
            });
        if let Some(spec) = distribution
            .plugin
            .iter_mut()
            .find(|spec| match self.mount {
                Mount::Process { id, .. } => {
                    spec.kind == crate::PROCESS_PLUGIN && spec.id.as_deref() == Some(id)
                }
                _ => spec.kind == kind,
            })
        {
            if let Some((key, value)) = argument {
                set_key(&mut spec.config, key, value);
            }
            return None;
        }
        let mut spec = PluginSpec {
            kind: kind.to_owned(),
            id: None,
            config: Value::Null,
            bind: BTreeMap::new(),
        };
        if let Mount::Process { id, config } = self.mount {
            spec.kind = crate::PROCESS_PLUGIN.to_owned();
            spec.id = Some(id.to_owned());
            spec.config = config();
        }
        if let Some((key, value)) = argument {
            set_key(&mut spec.config, key, value);
        }
        let at = match place {
            Place::AfterSandbox => distribution
                .plugin
                .iter()
                .rposition(|spec| spec.kind.starts_with("sandbox-"))
                .map(|index| index + 1),
            Place::BeforeLoop => distribution.plugin.iter().position(|spec| {
                spec.kind.starts_with("loop-") || spec.kind.starts_with("frontend-")
            }),
            Place::BeforeFrontend => distribution
                .plugin
                .iter()
                .position(|spec| spec.kind.starts_with("frontend-")),
        };
        let at = at.unwrap_or(distribution.plugin.len());
        distribution.plugin.insert(at, spec);
        Some(kind)
    }

    /// Adds this feature's entries to every policy plugin; an entry the
    /// policy already has is kept.
    fn assign_policy(&self, distribution: &mut Distribution) {
        for spec in distribution
            .plugin
            .iter_mut()
            .filter(|spec| spec.kind == "policy-authority")
        {
            for (key, entries) in [("tools", self.tools), ("decisions", self.decisions)] {
                if entries.is_empty() {
                    continue;
                }
                if !spec.config.is_object() {
                    spec.config = Value::Object(Map::new());
                }
                let Value::Object(config) = &mut spec.config else {
                    continue;
                };
                let table = config
                    .entry(key)
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Value::Object(table) = table {
                    for (pattern, value) in entries {
                        table
                            .entry(*pattern)
                            .or_insert_with(|| Value::String((*value).to_owned()));
                    }
                }
            }
        }
    }
}

/// Sets `key` in `config`, turning a non-object into an empty object first.
fn set_key(config: &mut Value, key: &str, value: Value) {
    if !config.is_object() {
        *config = Value::Object(Map::new());
    }
    if let Value::Object(map) = config {
        map.insert(key.to_owned(), value);
    }
}

/// The text of `rah features`.
pub fn list() -> String {
    let mut text = String::from(
        "Features (--with <name> on rah or rah-desktop, or features = [...] in rah.toml):\n",
    );
    for feature in &FEATURES {
        text.push_str(&format!("  {:<13} {}\n", feature.name, feature.summary));
        if let Some(argument) = feature.argument {
            text.push_str(&format!("  {:<13} =<{argument}>\n", ""));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(distribution: &Distribution) -> Vec<&str> {
        distribution
            .plugin
            .iter()
            .map(|spec| spec.kind.as_str())
            .collect()
    }

    fn policy(distribution: &Distribution) -> &Value {
        &distribution
            .plugin
            .iter()
            .find(|spec| spec.kind == "policy-authority")
            .unwrap()
            .config
    }

    #[test]
    fn shell_mounts_after_the_sandbox_and_assigns_the_policy() {
        let mut distribution = Distribution::preset("dev").unwrap();
        distribution.enable("shell=git, cargo").unwrap();
        let kinds = kinds(&distribution);
        let sandbox = kinds.iter().position(|k| *k == "sandbox-process").unwrap();
        assert_eq!(kinds[sandbox + 1], "tools-shell");
        assert_eq!(policy(&distribution)["tools"]["shell.exec"], "execute");
        let shell = &distribution.plugin[sandbox + 1];
        assert_eq!(
            shell.config["allow_programs"],
            serde_json::json!(["git", "cargo"])
        );
    }

    #[test]
    fn maya_mounts_one_named_process_alongside_other_process_plugins() {
        let mut distribution = Distribution::preset("dev").unwrap();
        let other = PluginSpec {
            kind: crate::PROCESS_PLUGIN.into(),
            id: Some("other".into()),
            config: serde_json::json!({}),
            bind: Default::default(),
        };
        distribution.plugin.push(other.clone());
        distribution.enable("maya").unwrap();
        let once = distribution.clone();
        distribution.enable("maya").unwrap();
        assert_eq!(distribution, once);
        assert!(distribution.plugin.contains(&other));
        let maya = distribution
            .plugin
            .iter()
            .find(|p| p.id.as_deref() == Some("tools-maya"))
            .unwrap();
        assert_eq!(maya.kind, crate::PROCESS_PLUGIN);
        assert!(maya.config["plugin"]["source"].is_string());
        assert!(maya.config["plugin"]["scene_tools"].is_string());
        assert_eq!(policy(&distribution)["tools"]["maya.plugin_guide"], "read");
        assert_eq!(
            policy(&distribution)["tools"]["maya.validate_python"],
            "read"
        );
        assert_eq!(policy(&distribution)["tools"]["maya.session"], "read");
        assert_eq!(policy(&distribution)["tools"]["maya.inspect"], "read");
        assert_eq!(policy(&distribution)["tools"]["maya.select"], "write");
        assert_eq!(policy(&distribution)["tools"]["maya.rotate"], "write");
        assert_eq!(policy(&distribution)["tools"]["maya.scale"], "write");
        assert_eq!(policy(&distribution)["tools"]["maya.plugin_status"], "read");
        assert_eq!(policy(&distribution)["tools"]["maya.api_help"], "read");
        assert_eq!(policy(&distribution)["tools"]["maya.doctor"], "read");
        assert_eq!(
            policy(&distribution)["tools"]["maya.capture_viewport"],
            "read"
        );
        assert_eq!(policy(&distribution)["tools"]["maya.eval_mel"], "execute");
        assert_eq!(
            policy(&distribution)["tools"]["maya.eval_python"],
            "execute"
        );
        assert_eq!(policy(&distribution)["tools"]["maya.python_paths"], "read");
        let tools = &policy(&distribution)["tools"];
        for name in [
            "scene_info",
            "scene_nodes",
            "mesh_info",
            "uv_info",
            "uv_check",
            "skin_info",
            "skin_check",
            "asset_preflight",
            "asset_preflight_batch",
            "skin_weights",
            "skin_normalize_preview",
            "skin_prune_preview",
            "get_attribute",
            "materials",
            "keyframes",
        ] {
            assert_eq!(tools[&format!("maya.{name}")], "read");
        }
        for name in [
            "group_nodes",
            "export_fbx",
            "export_fbx_batch",
            "skin_normalize_apply",
            "skin_prune_apply",
            "reparent_node",
            "extrude_faces",
            "bevel_edges",
            "create_material",
            "assign_material",
            "set_playback_range",
            "set_current_frame",
            "set_keyframe",
        ] {
            assert_eq!(tools[&format!("maya.{name}")], "write");
        }
    }

    #[test]
    fn blender_mounts_once_alongside_maya_and_assigns_scene_permissions() {
        let mut distribution = Distribution::preset("dev").unwrap();
        distribution.enable("maya").unwrap();
        distribution.enable("blender").unwrap();
        let once = distribution.clone();
        distribution.enable("blender").unwrap();
        assert_eq!(distribution, once);
        for id in ["tools-maya", "tools-blender"] {
            assert!(
                distribution
                    .plugin
                    .iter()
                    .any(|p| { p.kind == crate::PROCESS_PLUGIN && p.id.as_deref() == Some(id) })
            );
        }
        let tools = &policy(&distribution)["tools"];
        assert_eq!(tools["blender.inspect"], "read");
        assert_eq!(tools["blender.list"], "read");
        assert_eq!(tools["blender.create"], "write");
        assert_eq!(tools["blender.move"], "write");
        assert_eq!(tools["blender.doctor"], "read");
        assert_eq!(tools["blender.capture_viewport"], "read");
        assert_eq!(tools["blender.workflow"], "read");
        assert_eq!(tools["blender.asset_preflight"], "read");
        assert_eq!(tools["blender.modifiers"], "read");
        assert_eq!(tools["blender.add_modifier"], "write");
        assert_eq!(tools["blender.export_glb"], "write");
        assert_eq!(tools["blender.uv_info"], "read");
        assert_eq!(tools["blender.uv_check"], "read");
        assert_eq!(tools["blender.project_uv"], "write");
        assert_eq!(tools["blender.stage_info"], "read");
        assert_eq!(tools["blender.create_camera"], "write");
        assert_eq!(tools["blender.activate_camera"], "write");
        assert_eq!(tools["blender.create_light"], "write");
        assert_eq!(tools["blender.render_preview"], "write");
        assert_eq!(tools["blender.render_contact_sheet"], "write");
        assert_eq!(tools["blender.set_view"], "write");
        assert_eq!(tools["blender.transform_batch"], "write");
        assert_eq!(tools["blender.mesh_info"], "read");
        assert_eq!(tools["blender.keyframes"], "read");
        assert_eq!(tools["blender.animation_info"], "read");
        assert_eq!(tools["blender.keyframe_batch"], "write");
        for name in [
            "bridge_source",
            "mesh_components",
            "rig_info",
            "material_textures",
        ] {
            assert_eq!(tools[&format!("blender.{name}")], "read");
        }
        for name in [
            "edit_mesh",
            "create_armature",
            "set_skin_weights",
            "export_animation",
            "render_sequence",
            "set_pbr_texture",
            "bake_texture",
        ] {
            assert_eq!(tools[&format!("blender.{name}")], "write");
        }
        assert_eq!(tools["blender.prepare_bridge"], "write");
        assert_eq!(tools["blender.assign_material"], "write");
        assert_eq!(tools["blender.set_keyframe"], "write");
        let mut bare = Distribution::parse("[[plugin]]\nuse = \"loop-react\"\n").unwrap();
        assert!(
            bare.enable("blender")
                .unwrap_err()
                .contains("policy-authority")
        );
    }

    #[test]
    fn applying_a_feature_twice_changes_nothing_more() {
        let mut distribution = Distribution::preset("dev").unwrap();
        distribution.enable("web-search").unwrap();
        let once = distribution.clone();
        distribution.enable("web-search").unwrap();
        assert_eq!(distribution, once);
        assert_eq!(policy(&distribution)["decisions"]["web.*"], "ask");
        assert_eq!(policy(&distribution)["tools"]["web.*"], "read");
    }

    #[test]
    fn a_policy_entry_the_user_wrote_is_kept() {
        let mut distribution = Distribution::parse(
            r#"
[[plugin]]
use = "policy-authority"
config = { tools = { "shell.exec" = "write" } }

[[plugin]]
use = "sandbox-process"
"#,
        )
        .unwrap();
        distribution.enable("shell").unwrap();
        assert_eq!(policy(&distribution)["tools"]["shell.exec"], "write");
    }

    #[test]
    fn plugins_land_before_the_loop() {
        let mut distribution = Distribution::preset("dev").unwrap();
        distribution.enable("telemetry").unwrap();
        distribution.enable("compact").unwrap();
        let kinds = kinds(&distribution);
        let loop_at = kinds.iter().position(|k| *k == "loop-react").unwrap();
        assert!(kinds[..loop_at].contains(&"telemetry-log"));
        assert!(kinds[..loop_at].contains(&"context-compact"));
    }

    #[test]
    fn lsp_mounts_after_the_sandbox_and_needs_one() {
        let mut distribution = Distribution::preset("dev").unwrap();
        distribution.enable("lsp").unwrap();
        let kinds = kinds(&distribution);
        let sandbox = kinds.iter().position(|k| *k == "sandbox-process").unwrap();
        assert_eq!(kinds[sandbox + 1], "lsp-diagnostics");
        let mut bare = Distribution::parse("[[plugin]]\nuse = \"loop-react\"\n").unwrap();
        assert!(bare.enable("lsp").unwrap_err().contains("sandbox-process"));
    }

    #[test]
    fn format_mounts_after_the_sandbox_before_the_loop() {
        let mut distribution = Distribution::preset("dev").unwrap();
        distribution.enable("format").unwrap();
        distribution.enable("lsp").unwrap();
        let kinds = kinds(&distribution);
        let sandbox = kinds.iter().position(|k| *k == "sandbox-process").unwrap();
        assert!(kinds[sandbox + 1..sandbox + 3].contains(&"format-on-write"));
        assert!(kinds[sandbox + 1..sandbox + 3].contains(&"lsp-diagnostics"));
    }

    #[test]
    fn plan_swaps_the_loop() {
        let mut distribution = Distribution::preset("dev").unwrap();
        distribution.enable("plan").unwrap();
        let kinds = kinds(&distribution);
        assert!(kinds.contains(&"loop-plan") && !kinds.contains(&"loop-react"));
        distribution.enable("plan").unwrap();
    }

    #[test]
    fn bad_requests_are_refused_with_a_reason() {
        let mut distribution = Distribution::preset("dev").unwrap();
        let unknown = distribution.enable("teleport").unwrap_err();
        assert!(
            unknown.contains("unknown feature") && unknown.contains("shell"),
            "{unknown}"
        );
        let argument = distribution.enable("telemetry=x").unwrap_err();
        assert!(argument.contains("takes no argument"), "{argument}");
        let mut bare = Distribution::parse("[[plugin]]\nuse = \"loop-react\"\n").unwrap();
        let missing = bare.enable("shell").unwrap_err();
        assert!(missing.contains("sandbox-process"), "{missing}");
    }

    #[test]
    fn the_base_leaves_the_extras_to_features() {
        let mut distribution = Distribution::preset("dev").unwrap();
        let extras = [
            ("titles", "session-titles"),
            ("skills", "skills-fs"),
            ("scheduler", "scheduler-basic"),
            ("telemetry", "telemetry-log"),
            ("plugin-builder", "plugin-builder"),
        ];
        for (_, kind) in extras {
            assert!(!kinds(&distribution).contains(&kind), "{kind}");
        }
        assert!(policy(&distribution)["tools"].get("skills.*").is_none());
        for (feature, _) in extras {
            distribution.enable(feature).unwrap();
        }
        let kinds = kinds(&distribution);
        for (_, kind) in extras {
            assert!(kinds.contains(&kind), "{kind}: {kinds:?}");
        }
        // The scheduler uses the loop, so it comes after it.
        let at = |kind: &str| kinds.iter().position(|k| *k == kind).unwrap();
        assert!(at("loop-react") < at("scheduler-basic"));
        assert!(at("scheduler-basic") < at("frontend-cli"));
        assert_eq!(policy(&distribution)["tools"]["skills.*"], "read");
        assert_eq!(policy(&distribution)["tools"]["agent.*"], "read");
        assert_eq!(policy(&distribution)["tools"]["plugins.save"], "write");
    }

    #[test]
    fn features_in_the_file_apply_once() {
        let mut distribution = Distribution::parse(
            "features = [\"web-search\", \"shell=git\"]\n\n[[plugin]]\nuse = \"sandbox-process\"\n",
        )
        .unwrap();
        distribution.apply_features().unwrap();
        assert!(distribution.features.is_empty());
        let kinds = kinds(&distribution);
        assert!(kinds.contains(&"tools-web-search") && kinds.contains(&"tools-shell"));
    }
}
