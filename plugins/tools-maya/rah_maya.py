"""RAH process plugin for the Windows Maya 2023+ command port."""

import base64
import ctypes
from itertools import chain
import json
import math
import mmap
import os
from pathlib import Path
import re
import socket
import struct
import sys
from tempfile import TemporaryDirectory
import time
import zlib

LIMIT = 128 * 1024
MAX_IMAGE_DATA = 4 * 1024 * 1024  # ADR 0037 base64 limit.
PRIMITIVES = {"cube": "polyCube", "sphere": "polySphere", "cylinder": "polyCylinder",
              "plane": "polyPlane", "cone": "polyCone"}
IDENT = r"[A-Za-z_][A-Za-z_0-9]*"
NODE = rf"\|?(?::?{IDENT}(?::{IDENT})*)(?:\|:?{IDENT}(?::{IDENT})*)*"
MIN_MAYA_VERSION = 2023
DEFAULT_PORT_NAME = "commandportDefault"
STRUCTURED_TOOLS = {"maya.inspect", "maya.select", "maya.plugin_status", "maya.api_help", "maya.doctor",
                    "maya.capture_viewport"}
TRANSFORM_FLAGS = {
    "maya.move": "-worldSpace -translation",
    "maya.rotate": "-worldSpace -rotation",
    "maya.scale": "-objectSpace -scale",
}
TRANSFORM_FIELDS = {
    "node": {"type": "string"},
    **{axis: {"type": "number"} for axis in ("x", "y", "z")},
}


def tool(tool_name, description, permission, *, required=None, **fields):
    return {"name": "maya." + tool_name, "description": description, "permission": permission,
            "input_schema": {"type": "object", "properties": fields,
                             "required": list(fields) if required is None else required,
                             "additionalProperties": False}}


TOOLS = [
    tool("locate", "Find Maya and its adjacent mayapy without launching Maya. Prefer a running Maya "
         "in the current Windows session, then search installed Maya. If none is found, ask the user "
         "for the Maya installation directory and show the returned setup instructions.", "read"),
    tool("doctor", "Diagnose Maya installations, the existing command port, and optional plug-in and "
         "Python dependency resolution. Never starts Maya or loads the plug-in. Pass an absolute plug-in "
         "path and/or a top-level Python module name.", "read", required=[],
         plugin={"type": "string"}, module={"type": "string", "pattern": "^" + IDENT + "$"}),
    tool("plugin_guide", "Start here to write or test a Maya plug-in. Omit topic for a Python API 2.0 "
         "command example and GUI test. Use topic=standalone for an isolated mayapy test script.", "read",
         required=[], topic={"type": "string", "enum": ["command", "standalone"]}),
    tool("validate_python", "Check Maya plug-in Python source for syntax and compile-time errors without "
         "running it or opening Maya. Returns diagnostic positions and the Python version used for the check.",
         "read", python={"type": "string", "minLength": 1, "maxLength": 32768}),
    tool("session", "Get the connected Maya executable, Maya/API/Python/Qt versions and scene in one call. "
         "Use when the task needs the running environment.", "read"),
    tool("capture_viewport", "Capture the current Maya 3D viewport as a PNG image for visual verification. "
         "Omit panel to use the active 3D view. The maximum image side defaults to 768 pixels; the aspect "
         "ratio is preserved. Requires a Maya desktop viewport.", "read", required=[],
         panel={"type": "string", "pattern": "^" + IDENT + "$"},
         max_size={"type": "integer", "minimum": 64, "maximum": 768}),
    tool("list", "List full transform paths. Use selection for selected transforms or scene to find a node.", "read",
         scope={"type": "string", "enum": ["scene", "selection"]}),
    tool("inspect", "Verify a transform by name or full path from maya.list. Returns world position, "
         "world rotation, local scale, and shapes.", "read", node={"type": "string"}),
    tool("select", "Replace the selection with one transform. Pass the full path when names repeat.", "write",
         node={"type": "string"}),
    tool("plugin_status", "List loaded Maya plug-ins. Pass a Maya plug-in name or absolute file path "
         "to see its loaded status, commands, and node types.", "read", required=[], plugin={"type": "string"}),
    tool("create", "Create one polygon primitive. Use the first returned name for later calls.", "write",
         shape={"type": "string", "enum": list(PRIMITIVES)}, name={"type": "string", "pattern": "^" + IDENT + "$"}),
    tool("move", "Set one transform's absolute world position in scene units.", "write", **TRANSFORM_FIELDS),
    tool("rotate", "Set one transform's absolute world rotation in the scene's angle units.",
         "write", **TRANSFORM_FIELDS),
    tool("scale", "Set one transform's absolute local scale factors. Use 1 to keep an axis at default size.",
         "write", **TRANSFORM_FIELDS),
    tool("help", "Look up Maya's MEL flags before writing a command, e.g. polyCube.", "read",
         command={"type": "string", "pattern": "^" + IDENT + "$"}),
    tool("api_help", "Look up a public Python API 2.0 class or member in the connected Maya. "
         "Example: MFnPlugin.registerCommand. Class lookups list public members. Defaults to OpenMaya.",
         "read", required=["symbol"],
         module={"type": "string", "enum": ["OpenMaya", "OpenMayaAnim", "OpenMayaRender", "OpenMayaUI"]},
         symbol={"type": "string", "maxLength": 128,
                 "pattern": r"^[A-Za-z][A-Za-z_0-9]*(?:\.[A-Za-z][A-Za-z_0-9]*)?$"}),
    tool("python_paths", "Return Maya's sys.path and __file__ for an already imported module. "
         "Omit module to list only sys.path.", "read", required=[], module={"type": "string"}),
    tool("eval_python", "Use for Python imports and scripts in Maya. Prefer maya.list/create/move for "
         "basic scene tasks and maya.inspect to verify changes. Pass plain Python with normal newlines and indentation. "
         "Example: import maya.cmds as cmds\nprint(cmds.ls(selection=True))\n"
         "Read stdout for print output, result for a single expression. Skip Markdown fences.", "execute",
         python={"type": "string", "minLength": 1, "maxLength": 8192}),
    tool("eval_mel", "Use for MEL commands. Prefer named Maya tools for basic scene tasks. "
         "Check flags with maya.help. Pass plain MEL in the mel field. Example: ls -selection; "
         "Read result for the command value, stdout for print output. Send Python imports to "
         "maya.eval_python. Inspect the scene after execution errors before trying again.", "execute",
         mel={"type": "string", "minLength": 1, "maxLength": 8192}),
]


class InvalidInput(ValueError):
    pass


class NotStarted(Exception):
    pass


PLUGIN_SOURCE = '''import maya.api.OpenMaya as om


def maya_useNewAPI():
    pass


class RahHello(om.MPxCommand):
    def doIt(self, args):
        self.setResult("Hello from Maya")


def initializePlugin(plugin):
    om.MFnPlugin(plugin, "Example", "1.0", "Any").registerCommand("rahHello", RahHello)


def uninitializePlugin(plugin):
    om.MFnPlugin(plugin).deregisterCommand("rahHello")
'''

PLUGIN_TEST = '''def test_plugin(path):
    from pathlib import Path
    import maya.cmds as cmds

    before = cmds.pluginInfo(query=True, listPlugins=True) or []
    source = Path(path).resolve()
    loaded_paths = cmds.pluginInfo(query=True, listPluginsPath=True) or []
    if any(Path(loaded_path).resolve() == source for loaded_path in loaded_paths):
        raise RuntimeError(f"{path} was already loaded. Use a fresh Maya session for this test.")
    loaded = cmds.loadPlugin(path) or []
    if not loaded:
        raise RuntimeError(f"Maya did not load {path}. Check for an already loaded plug-in with the same name.")
    plugin = loaded[0]
    if plugin in before:
        raise RuntimeError(f"{plugin} was already loaded. Use a fresh Maya session for this test.")
    try:
        loaded_path = cmds.pluginInfo(plugin, query=True, path=True)
        if Path(loaded_path).resolve() != source:
            raise AssertionError(f"Expected to load {path}, got {loaded_path}")
        commands = cmds.pluginInfo(plugin, query=True, command=True) or []
        if "rahHello" not in commands:
            raise AssertionError(f"Expected rahHello in registered commands, got {commands!r}")
        actual = cmds.rahHello()
        if actual != ["Hello from Maya"]:
            raise AssertionError(f"Unexpected rahHello result: {actual!r}")
    finally:
        cmds.unloadPlugin(plugin)
    print(f"PASS Maya {cmds.about(version=True)}: {plugin}")
'''

STANDALONE_MAIN = '''

if __name__ == "__main__":
    import argparse
    from pathlib import Path
    import maya.standalone

    parser = argparse.ArgumentParser(description="Smoke test a Maya command plug-in")
    parser.add_argument("plugin", type=Path)
    args = parser.parse_args()
    if not args.plugin.is_absolute() or not args.plugin.is_file():
        parser.error("plugin must be an existing absolute file path")
    maya.standalone.initialize()
    try:
        test_plugin(str(args.plugin))
    finally:
        maya.standalone.uninitialize()
'''


def plugin_guide(topic):
    if topic == "standalone":
        return {
            "filename": "test_maya_plugin.py",
            "python_source": PLUGIN_TEST + STANDALONE_MAIN,
            "steps": [
                "Save python_source as test_maya_plugin.py. Adapt test_plugin to check your actual "
                "commands or node behavior and clean up test nodes before unloading.",
                "Use maya.locate to get the mayapy path for each target version. Set $mayapy to that "
                "path in PowerShell and pass the plug-in's absolute path to the script.",
                "Check the exit code and PASS line for each version. Failed checks raise a traceback. "
                "Use a disposable Maya GUI scene for UI and viewport tests.",
            ],
            "powershell_example": "& $mayapy -B 'C:/work/test_maya_plugin.py' 'C:/work/rah_hello.py'",
        }
    return {
        "filename": "rah_hello.py",
        "python_source": PLUGIN_SOURCE,
        "instructions": "Save the source as rah_hello.py. Open a disposable Maya scene and run test_python "
                        "in Script Editor's Python tab after replacing the absolute path. "
                        "Unload before editing and loading again. Use maya.plugin_status to check "
                        "plug-ins and maya.python_paths to diagnose imported modules. "
                        "For a headless test, request maya.plugin_guide with topic=standalone.",
        "test_python": PLUGIN_TEST + "\ntest_plugin(r'C:/work/rah_hello.py')\n",
        "expected": ["Hello from Maya"],
    }


def validate_python(source):
    diagnostic = None
    try:
        compile(source, "<maya-plugin>", "exec", dont_inherit=True)
    except SyntaxError as exc:
        diagnostic = {"message": exc.msg, "line": exc.lineno, "column": exc.offset,
                      "end_line": getattr(exc, "end_lineno", None),
                      "end_column": getattr(exc, "end_offset", None)}
    return {"valid": diagnostic is None, "python_version": sys.version.split()[0],
            "diagnostic": diagnostic}


def validate_arguments(name, args, tools):
    spec = next((t for t in tools if t["name"] == name), None)
    if not spec:
        raise InvalidInput("Unknown Maya tool")
    validate_object(args, spec["input_schema"])


def validate_object(args, schema, prefix=""):
    fields = schema["properties"]
    if (not isinstance(args, dict) or not args.keys() <= fields.keys()
            or not set(schema["required"]) <= args.keys()):
        context = f"{prefix[:-1]} must be an object with these fields: " if prefix else "Expected exactly these fields: "
        raise InvalidInput(context + ", ".join(fields))
    for key, value in args.items():
        validate_field(prefix + key, value, fields[key])


def validate_field(key, value, schema):
    kind = schema["type"]
    if kind == "object":
        validate_object(value, schema, key + ".")
        return
    if kind == "array":
        if not isinstance(value, list) or not schema["minItems"] <= len(value) <= schema["maxItems"]:
            raise InvalidInput(f'{key} must contain {schema["minItems"]} to {schema["maxItems"]} items')
        for index, item in enumerate(value):
            validate_field(f"{key}[{index}]", item, schema["items"])
        return
    if kind == "integer":
        if type(value) is not int:
            raise InvalidInput(key + " must be an integer")
    elif kind == "number":
        if type(value) not in (float, int) or abs(value) > sys.float_info.max or not math.isfinite(value):
            raise InvalidInput(key + " must be a finite number")
    elif not isinstance(value, str) or not value.strip() or len(value) > schema.get("maxLength", 1024):
        raise InvalidInput(key + " must be a nonempty string within the length limit")
    if "pattern" in schema and not re.fullmatch(schema["pattern"], value):
        raise InvalidInput(key + " has an invalid name or path")
    if "enum" in schema and value not in schema["enum"]:
        raise InvalidInput(key + " must be one of: " + ", ".join(schema["enum"]))
    if "minimum" in schema and value < schema["minimum"]:
        raise InvalidInput(f'{key} must be at least {schema["minimum"]}')
    if "maximum" in schema and value > schema["maximum"]:
        raise InvalidInput(f'{key} must be at most {schema["maximum"]}')


def compile_mel(name, args):
    validate_arguments(name, args, TOOLS)
    if name in ("maya.eval_mel", "maya.eval_python", "maya.validate_python"):
        language = "mel" if name == "maya.eval_mel" else "python"
        if args[language].lstrip().startswith("```"):
            raise InvalidInput(f"Remove the Markdown fences and send the code in the {language} field.")
    if name == "maya.list":
        return "ls -long -transforms" + (" -selection" if args["scope"] == "selection" else "") + ";"
    if name == "maya.create":
        return f'{PRIMITIVES[args["shape"]]} -name "{args["name"]}";'
    if name in TRANSFORM_FLAGS or name in {"maya.inspect", "maya.select"}:
        if not re.fullmatch(NODE, args["node"]):
            raise InvalidInput("node must be a transform name or DAG path, e.g. |group1|box")
    if name in TRANSFORM_FLAGS:
        return 'xform -absolute {flags} {x} {y} {z} "{node}";'.format(flags=TRANSFORM_FLAGS[name], **args)
    if name == "maya.help":
        return f'help "{args["command"]}";'
    if name == "maya.session":
        expr = ("__import__('json').dumps(dict(executable=__import__('sys').executable, "
                "maya=cmds.about(version=True), api=cmds.about(apiVersion=True), "
                "python=__import__('sys').version.split()[0], "
                "qt=cmds.about(qtVersion=True), "
                "scene=cmds.file(query=True, sceneName=True)))")
        expr = "(lambda cmds: " + expr + ")(__import__('maya.cmds', fromlist=['about']))"
        return "python(" + json.dumps(expr) + ");"
    if name in STRUCTURED_TOOLS or name in ("maya.locate", "maya.plugin_guide", "maya.validate_python",
                                            "maya.eval_python", "maya.python_paths"):
        return None
    if re.match(r"\s*(?:import\s|from\s+\w+[.\w]*\s+import\s|cmds\.\w+\s*\()", args["mel"]):
        raise InvalidInput("maya.eval_mel accepts MEL. Use maya.eval_python for Python code "
                           "or maya.session for environment details.")
    if re.match(r"\s*puts\s", args["mel"]):
        raise InvalidInput('Use MEL print("hello"); to write to stdout.')
    if re.fullmatch(r"\s*about\s+-(?:qtversion|productVersion)\s*;?\s*", args["mel"]):
        raise InvalidInput("Use maya.session {} for the installed Maya and Qt versions.")
    return args["mel"]


def packet(value):
    return (json.dumps(value, allow_nan=False) + "\n").encode("ascii")


def command_port_name():
    name = os.environ.get("RAH_MAYA_PORT_NAME", DEFAULT_PORT_NAME)
    if not re.fullmatch(r"[A-Za-z_][A-Za-z_0-9-]{0,106}", name):
        raise InvalidInput("RAH_MAYA_PORT_NAME must be a Maya command port name, e.g. rahMaya2023")
    return name


def registered_port():
    # Maya 2023 and 2025 ServerRegistryMMap store the bitmap and 34 network-order
    # (108-byte name, u16 port) records in this Windows session mapping.
    target = command_port_name().encode("ascii")
    record = struct.Struct("!108sH")
    with mmap.mmap(-1, 4 + 34 * record.size, tagname="Maya_Unix_Socket_Share",
                   access=mmap.ACCESS_READ) as mapping:
        bitmap, = struct.unpack_from("=I", mapping)
        for index in range(32):
            if bitmap & (1 << index):
                name, port = record.unpack_from(mapping, 4 + index * record.size)
                if name.rstrip(b"\0") == target and port:
                    return port
    return None


def maya_process_ids():
    from ctypes import wintypes

    class ProcessInfo(ctypes.Structure):
        _fields_ = [("session", wintypes.DWORD), ("pid", wintypes.DWORD),
                    ("name", wintypes.LPWSTR), ("sid", ctypes.c_void_p)]

    session = wintypes.DWORD()
    if not ctypes.windll.kernel32.ProcessIdToSessionId(os.getpid(), ctypes.byref(session)):
        raise NotStarted("Cannot identify the Windows session")
    processes = ctypes.POINTER(ProcessInfo)()
    count = wintypes.DWORD()
    wts = ctypes.windll.wtsapi32
    if not wts.WTSEnumerateProcessesW(None, 0, 1, ctypes.byref(processes), ctypes.byref(count)):
        raise NotStarted("Cannot check whether Maya is running")
    try:
        return sorted(p.pid for p in processes[:count.value]
                      if p.session == session.value and (p.name or "").lower() == "maya.exe")
    finally:
        wts.WTSFreeMemory(processes)


def running_executables(process_ids):
    from ctypes import wintypes

    kernel32 = ctypes.windll.kernel32
    open_process = kernel32.OpenProcess
    open_process.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
    open_process.restype = wintypes.HANDLE
    query_path = kernel32.QueryFullProcessImageNameW
    query_path.argtypes = (wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR,
                           ctypes.POINTER(wintypes.DWORD))
    close_handle = kernel32.CloseHandle
    close_handle.argtypes = (wintypes.HANDLE,)

    path = ctypes.create_unicode_buffer(32768)
    for pid in process_ids:
        handle = open_process(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not handle:
            continue
        try:
            size = wintypes.DWORD(len(path))
            candidate = Path(path.value) if query_path(handle, 0, path, ctypes.byref(size)) else None
        finally:
            close_handle(handle)
        # A process can exit and its PID can be reused after enumeration.
        if candidate is not None and candidate.name.casefold() == "maya.exe":
            yield candidate


def executable_candidates():
    override = os.environ.get("RAH_MAYA_EXE")
    if override:
        yield Path(override)
    for directory in os.get_exec_path():
        if Path(directory).is_absolute():
            yield Path(directory) / "maya.exe"
    location = os.environ.get("MAYA_LOCATION")
    if location:
        yield Path(location) / "bin" / "maya.exe"
    import winreg
    try:
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"SOFTWARE\Autodesk\Maya",
                            access=winreg.KEY_READ | winreg.KEY_WOW64_64KEY) as key:
            versions = [winreg.EnumKey(key, i) for i in range(winreg.QueryInfoKey(key)[0])]
            for version in sorted((v for v in versions if re.fullmatch(r"[0-9]{4}", v)
                                   and int(v) >= MIN_MAYA_VERSION),
                                  key=int, reverse=True):
                try:
                    with winreg.OpenKey(key, version + r"\Setup\InstallPath") as install:
                        location, _ = winreg.QueryValueEx(install, "MAYA_INSTALL_LOCATION")
                        yield Path(location) / "bin" / "maya.exe"
                except OSError:
                    continue
    except OSError:
        pass


def locate(process_ids=None):
    if process_ids is None:
        process_ids = maya_process_ids()
    installations = []
    seen = set()
    running = running_executables(process_ids) if process_ids else ()
    for candidate in chain(running, executable_candidates()):
        if not candidate.is_absolute() or not candidate.is_file():
            continue
        key = os.path.normcase(str(candidate.resolve()))
        if key in seen:
            continue
        seen.add(key)
        mayapy = candidate.with_name("mayapy.exe")
        installations.append({"executable": str(candidate), "mayapy": str(mayapy) if mayapy.is_file() else None})
    executable = installations[0]["executable"] if installations else None
    result = {"executable": executable, "installations": installations, "port_name": command_port_name()}
    if executable is None:
        result["instructions"] = ("Maya was not found. Please provide the Maya installation directory. "
                                  "Set MAYA_LOCATION to the absolute directory containing bin\\maya.exe, "
                                  "then restart RAH. You can also open Maya manually.")
    return result


def desktop_port():
    port = registered_port()
    if port is not None:
        return port
    name = command_port_name()
    if name != DEFAULT_PORT_NAME:
        raise NotStarted(f"Open the named MEL command port {name} in the intended Maya session first.")
    if not maya_process_ids():
        # Open a user-owned GUI document application. Leaving RAH must not
        # terminate Maya or discard its unsaved scene.
        try:
            installation = locate(())
            if not installation["executable"]:
                raise NotStarted(installation["instructions"])
            os.startfile(installation["executable"])
        except OSError as exc:
            raise NotStarted(f"Could not open Maya: {exc}") from exc
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        time.sleep(0.5)
        port = registered_port()
        if port is not None:
            return port
    raise NotStarted(f"Maya has not registered {name}. Check Maya's Applications preferences "
                     "for its default command port.")


def doctor(args, port):
    plugin = Path(args["plugin"]) if "plugin" in args else None
    if plugin is not None and not plugin.is_absolute():
        raise InvalidInput("plugin must be an absolute Maya plug-in file path")
    process_ids = maya_process_ids()
    report = locate(process_ids)
    report["running_pids"] = process_ids
    report["session"] = None
    if plugin is not None:
        report["plugin_file"] = {"path": str(plugin), "exists": plugin.is_file()}
    try:
        if port is None:
            port = registered_port()
        report["connection"] = {"port": port, "status": "not_registered"}
        if port is not None:
            reply = invoke_maya("maya.doctor", args, port)
            report["session"] = reply["content"][0]["json"]["result"]
            report["connection"]["status"] = "connected"
    except (OSError, NotStarted, RuntimeError) as exc:
        report["connection"] = {"port": port, "status": "unavailable", "error": str(exc)}
    return report


# This function runs inside Maya. Its source travels with the request because
# the desktop interpreter need not share the plugin's filesystem or sys.path.
EVALUATE = '''def evaluate(language, source):
    import __main__, contextlib, io, json, traceback
    out, err = io.StringIO(), io.StringIO()
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            if language == "python":
                try:
                    code = compile(source, "<maya.eval_python>", "eval")
                except SyntaxError:
                    code = compile(source, "<maya.eval_python>", "exec")
                value = eval(code, vars(__main__))
            else:
                import maya.mel as mel
                import maya.api.OpenMaya as om
                messages = om.MCommandMessage
                def capture(text, kind, *_):
                    if kind in (messages.kError, messages.kWarning):
                        err.write(text)
                    elif kind in (messages.kDisplay, messages.kInfo):
                        out.write(text)
                callback = messages.addCommandOutputCallback(capture)
                try:
                    value = mel.eval(source)
                finally:
                    om.MMessage.removeCallback(callback)
        return json.dumps(dict(value=value, stdout=out.getvalue(), stderr=err.getvalue()),
                          default=repr, allow_nan=False)
    except BaseException:
        return json.dumps(dict(error=traceback.format_exc(), stdout=out.getvalue(), stderr=err.getvalue()))
'''

STRUCTURED = '''def api_help(cmds, args):
    from importlib import import_module
    from inspect import getattr_static, getdoc

    module_name = "maya.api." + args.get("module", "OpenMaya")
    symbol = args["symbol"]
    name, _, member = symbol.partition(".")
    module = import_module(module_name)
    try:
        target = getattr_static(module, name)
        if member:
            if not isinstance(target, type):
                raise ValueError("Member lookup requires an API class")
            target = getattr_static(target, member)
    except AttributeError:
        raise ValueError(f"No public Python API 2.0 symbol {module_name}.{symbol}") from None
    if isinstance(target, (staticmethod, classmethod)):
        target = target.__func__
    doc = getdoc(target) or ""
    maya_year = cmds.about(apiVersion=True) // 10000
    return dict(
        symbol=f"{module_name}.{symbol}",
        maya_version=cmds.about(version=True),
        doc=doc[:6000],
        doc_truncated=len(doc) > 6000,
        members=sorted(name for name in dir(target) if not name.startswith("_"))
        if isinstance(target, type) else [],
        reference_url=f"https://help.autodesk.com/cloudhelp/{maya_year}/ENU/MAYA-API-REF/py_ref/index.html",
    )


def doctor_session(cmds, args):
    from importlib.machinery import BuiltinImporter, FrozenImporter, PathFinder
    import sys

    result = dict(executable=sys.executable, maya=cmds.about(version=True),
                  api=cmds.about(apiVersion=True), python=sys.version.split()[0])
    if "plugin" in args:
        result["plugin"] = structured("maya.plugin_status", args)
    if "module" in args:
        name = args["module"]
        loaded = sys.modules.get(name)
        if loaded is not None:
            module = dict(status="loaded", origin=vars(loaded).get("__file__"))
        elif name in sys.modules:
            module = dict(status="blocked", origin=None)
        else:
            spec = BuiltinImporter.find_spec(name) or FrozenImporter.find_spec(name) or PathFinder.find_spec(name)
            module = dict(status="found" if spec else "not_found", origin=spec.origin if spec else None)
        result["module"] = dict(name=name, **module)
    return result


def capture_viewport(cmds, args):
    from base64 import b64encode
    from pathlib import Path
    from tempfile import TemporaryDirectory
    from maya.api.OpenMaya import MImage
    from maya.api.OpenMayaUI import M3dView

    if cmds.about(batch=True):
        raise ValueError("Viewport capture requires Maya desktop with a visible 3D viewport")
    panel = args.get("panel")
    if panel is not None and panel not in (cmds.getPanel(type="modelPanel") or []):
        raise ValueError(f"No Maya model panel named {panel}")
    view = M3dView.active3dView() if panel is None else M3dView.getM3dViewFromModelPanel(panel)
    image = MImage()
    view.readColorBuffer(image, True)
    width, height = image.getSize()
    if min(width, height) == 0:
        raise ValueError("Maya returned an empty viewport; make the 3D viewport visible and retry")
    max_size = args.get("max_size", 768)
    if max(width, height) > max_size:
        image.resize(max_size, max_size)
        width, height = image.getSize()
    with TemporaryDirectory(prefix="rah-maya-viewport-") as directory:
        path = Path(directory, "viewport.png")
        image.writeToFile(str(path), "png")
        png = path.read_bytes()
    if not png.startswith(bytes.fromhex("89504e470d0a1a0a")):
        raise ValueError("Maya did not encode the viewport as PNG")
    return dict(png=b64encode(png).decode("ascii"), width=width, height=height,
                panel=panel, camera=view.getCamera().fullPathName())


def structured(action, args):
    from maya import cmds

    if action == "maya.api_help":
        return api_help(cmds, args)
    if action == "maya.doctor":
        return doctor_session(cmds, args)
    if action == "maya.capture_viewport":
        return capture_viewport(cmds, args)

    if action == "maya.plugin_status":
        from os.path import normpath
        from pathlib import Path

        plugin = args.get("plugin")
        loaded = sorted(cmds.pluginInfo(query=True, listPlugins=True) or [])
        if plugin is None:
            return loaded
        path = Path(normpath(plugin))
        if path.is_absolute():
            plugin = next((name for name in loaded
                           if Path(normpath(cmds.pluginInfo(name, query=True, path=True))) == path), plugin)
        if plugin not in loaded:
            return dict(plugin=plugin, loaded=False)
        return dict(
            plugin=plugin,
            loaded=True,
            path=cmds.pluginInfo(plugin, query=True, path=True),
            commands=cmds.pluginInfo(plugin, query=True, command=True) or [],
            node_types=cmds.pluginInfo(plugin, query=True, dependNode=True) or [],
        )

    node = args["node"]
    matches = cmds.ls(node, long=True, type="transform") or []
    if len(matches) != 1:
        detail = "No transform found" if not matches else "Ambiguous transform; use a full DAG path"
        raise ValueError(f"{detail}: {node}")
    path = matches[0]
    if action == "maya.select":
        cmds.select(path, replace=True)
        return cmds.ls(selection=True, long=True) or []
    return dict(
        path=path,
        type=cmds.nodeType(path),
        world_position=cmds.xform(path, query=True, worldSpace=True, translation=True),
        world_rotation=cmds.xform(path, query=True, worldSpace=True, rotation=True),
        local_scale=cmds.getAttr(path + ".scale")[0],
        shapes=cmds.listRelatives(path, shapes=True, fullPath=True) or [],
    )


def reply(action, args):
    import json
    try:
        return json.dumps(dict(value=structured(action, args)), allow_nan=False)
    except Exception as exc:
        return json.dumps(dict(error=str(exc), stdout="", stderr=""))
'''


def call_maya(name, args, port, scene=None):
    handler = scene["HANDLERS"].get(name) if scene else None
    if handler is None:
        script = compile_mel(name, args)
    else:
        validate_arguments(name, args, scene["TOOLS"])
        script = None
    if name == "maya.locate":
        return {"content": [{"type": "json", "json": locate()}]}
    if name == "maya.plugin_guide":
        return {"content": [{"type": "json", "json": plugin_guide(args.get("topic", "command"))}]}
    if name == "maya.validate_python":
        return {"content": [{"type": "json", "json": validate_python(args["python"])}]}
    if name == "maya.doctor":
        return {"content": [{"type": "json", "json": doctor(args, port)}]}
    source = scene["COMMON"] + handler if handler is not None else None
    return invoke_maya(name, args, port, script, source)


def invoke_maya(name, args, port, script=None, source=None):
    # Use the built-in MEL endpoint. JSON preserves arrays, scalars and null,
    # and an interpreter error stays distinguishable from a successful value.
    if name in ("maya.eval_python", "maya.eval_mel"):
        language = "python" if name == "maya.eval_python" else "mel"
        expr = ("(lambda g: (exec(" + ascii(EVALUATE) + ",g),g['evaluate']("
                + repr(language) + "," + ascii(args[language]) + "))[1])({})")
    elif name == "maya.python_paths":
        expr = ("(lambda s,m: __import__('json').dumps({'value':dict(sys_path=s.path, "
                "module=m, loaded=m in s.modules, file=vars(s.modules[m]).get('__file__') "
                "if s.modules.get(m) is not None else None)}))(__import__('sys'),"
                + ascii(args.get("module")) + ")")
    elif name in STRUCTURED_TOOLS or source is not None:
        expr = ("(lambda g: (exec(" + ascii(STRUCTURED if source is None else source) + ",g),g['reply']("
                + repr(name) + "," + ascii(args) + "))[1])({})")
    else:
        expr = ("__import__('json').dumps({'value': "
                "__import__('maya.mel', fromlist=['eval']).eval(" + ascii(script) + ")}, allow_nan=False)")
    request = "python(" + json.dumps(expr) + ");\n"
    # Preserve room for source that fit the port before output capture added
    # a wrapper. Decide the encoding before sending the command exactly once.
    if len(request) > 4095 and (source is not None or name in STRUCTURED_TOOLS
                                or name in ("maya.eval_python", "maya.eval_mel")):
        encoded = base64.b64encode(zlib.compress(expr.encode("ascii"))).decode("ascii")
        compressed = "eval(__import__('zlib').decompress(__import__('base64').b64decode('" + encoded + "')))"
        request = "python(" + json.dumps(compressed) + ");\n"
    if source is not None and len(request) > 4095:
        # This is bundled handler code and serialized arguments. Maya is local
        # and can read the private temporary file while the request is in flight.
        with TemporaryDirectory(prefix="rah-maya-command-") as directory:
            command_file = Path(directory, "request.py")
            command_file.write_text(expr, encoding="ascii")
            loader = ("eval(__import__('pathlib').Path(" + ascii(str(command_file))
                      + ").read_text(encoding='ascii'))")
            request = "python(" + json.dumps(loader) + ");\n"
            return exchange_maya(request, port, name, args, script)
    return exchange_maya(request, port, name, args, script)


def exchange_maya(request, port, name, args, script):
    if port is None:
        port = desktop_port()
    try:
        conn = socket.create_connection(("127.0.0.1", port), timeout=2)
    except OSError as exc:
        raise NotStarted(f"Maya is unavailable on 127.0.0.1:{port}: {exc}") from exc
    with conn:
        conn.sendall(request.encode("ascii"))
        # Maya accumulates full receive buffers until a short read. EOF also
        # completes a request that occupies an exact multiple of its buffer.
        conn.shutdown(socket.SHUT_WR)
        # Leave headroom for the process host's 150-second Maya call timeout.
        timeout = 120 if name in ("maya.asset_preflight_batch", "maya.export_fbx_batch") else 45
        deadline = time.monotonic() + timeout
        limit = LIMIT + MAX_IMAGE_DATA if name == "maya.capture_viewport" else LIMIT
        data = bytearray()
        while not data.endswith(b"\n\0"):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("Maya response timed out; inspect the scene before retrying")
            conn.settimeout(remaining)
            chunk = conn.recv(8192)
            if not chunk:
                raise RuntimeError("Maya disconnected; inspect the scene before retrying")
            data.extend(chunk)
            if len(data) > limit:
                raise RuntimeError("Maya result too large; narrow the query")
    body = data[:-2].decode("utf-8")
    try:
        reply = json.loads(body)
        if "error" in reply:
            details = [reply["error"]]
            if name == "maya.eval_python" and re.match(r"\s*\w+\s+-[a-zA-Z]", args["python"]):
                details.append("If this is MEL command syntax, use maya.eval_mel. "
                               "For Python, use maya.cmds functions with keyword arguments.")
            if (name == "maya.eval_python" and "\\n" in args["python"]
                    and "SyntaxError: unexpected character after line continuation character" in reply["error"]):
                details.append("Separate Python statements with actual newlines in the decoded python field. "
                               "Encode each newline once in JSON.")
            for stream in ("stdout", "stderr"):
                if reply[stream]:
                    details.append(stream + ":\n" + reply[stream])
            raise RuntimeError("\n".join(details))
        value = reply["value"]
    except (ValueError, TypeError, KeyError) as exc:
        raise RuntimeError("Maya command port: " + body[:4096]) from exc
    if name == "maya.session":
        value = {**json.loads(value), "host": "127.0.0.1", "port": port}
    payload = {"result": value}
    if name == "maya.eval_python":
        payload["python"] = args["python"]
    elif script is not None:
        payload["mel"] = script
    if name in ("maya.eval_python", "maya.eval_mel"):
        payload.update(stdout=reply["stdout"], stderr=reply["stderr"])
    content = [{"type": "json", "json": payload}]
    if name == "maya.capture_viewport":
        png = value.pop("png", None) if isinstance(value, dict) else None
        if not isinstance(png, str) or not 0 < len(png) <= MAX_IMAGE_DATA:
            raise RuntimeError("Maya viewport PNG is missing or too large; try a smaller max_size")
        content.append({"type": "image", "media_type": "image/png", "data": png})
    return {"content": content}


def load_scene_tools(source):
    # The host supplies this bundled source in initialization configuration.
    # Tool arguments only reach the fixed Maya handlers as data.
    namespace = {}
    exec(compile(source, "scene_tools.py", "exec"), namespace)
    namespace["TOOLS"] = namespace["describe"](tool, IDENT, NODE)
    return namespace


def run(first_line=None):
    port = None
    scene = None
    lines = sys.stdin.buffer if first_line is None else chain((first_line,), sys.stdin.buffer)
    for line in lines:
        msg = json.loads(line)
        if "id" not in msg:
            continue
        method = msg.get("method")
        response = {"jsonrpc": "2.0", "id": msg["id"]}
        try:
            if method == "initialize":
                config = msg.get("params", {}).get("config") or {}
                port = config.get("port")
                if port is not None and (type(port) is not int or not 1 <= port <= 65535):
                    raise InvalidInput("port must be an integer from 1 to 65535")
                source = config.get("scene_tools")
                if source is None and "__file__" in globals():
                    source = Path(__file__).with_name("scene_tools.py").read_text(encoding="utf-8")
                scene = load_scene_tools(source) if source else None
                response["result"] = {"protocol": 2, "version": "0.1.0", "provides": ["tools"],
                                      "requires": [], "tools": TOOLS + (scene["TOOLS"] if scene else [])}
            elif method == "shutdown":
                response["result"] = {}
            elif method == "tools/call":
                params = msg["params"]
                response["result"] = call_maya(params["name"], params.get("arguments", {}), port, scene)
            else:
                response["error"] = {"code": -32601, "message": "unknown method"}
        except (InvalidInput, NotStarted) as exc:
            kind = "invalid_input" if isinstance(exc, InvalidInput) else "not_started"
            response["error"] = {"code": -32602, "message": str(exc), "data": {"kind": kind}}
        except Exception as exc:
            response["error"] = {"code": -32000, "message": str(exc)}
        sys.stdout.buffer.write(packet(response))
        sys.stdout.buffer.flush()
        if method == "shutdown":
            break


if __name__ == "__main__":
    run()
