"""Run with Maya 2023 or 2025 mayapy. Uses a fresh scene and a loopback port."""
import base64
from contextlib import nullcontext
from io import BytesIO
import json
import os
import random
from pathlib import Path
import subprocess
import struct
import sys
import tempfile
import time
import unittest
from unittest.mock import patch
import socketserver
import rah_maya
import maya.utils

import maya.standalone
from maya import cmds
try:
    from PySide2.QtCore import QBuffer, QCoreApplication, QIODevice
    from PySide2.QtGui import QImage
except ImportError:
    from PySide6.QtCore import QBuffer, QCoreApplication, QIODevice
    from PySide6.QtGui import QImage

PLUGIN = Path(__file__).with_name("rah_maya.py").resolve()
SCENE_SOURCE = PLUGIN.with_name("scene_tools.py").read_text(encoding="utf-8")
SCENE_TOOLS = rah_maya.load_scene_tools(SCENE_SOURCE)


class DesktopRouting(unittest.TestCase):
    def test_viewport_routes_large_png_as_image_content(self):
        pixels = random.Random(7).randbytes(256 * 256 * 3)
        image = QImage(pixels, 256, 256, 256 * 3, QImage.Format_RGB888)
        buffer = QBuffer()
        self.assertTrue(buffer.open(QIODevice.WriteOnly))
        self.assertTrue(image.save(buffer, "PNG"))
        png = bytes(buffer.data())
        buffer.close()
        encoded = base64.b64encode(png).decode("ascii")
        self.assertGreater(len(encoded), rah_maya.LIMIT)
        response = BytesIO(rah_maya.packet({"value": {
            "width": 256, "height": 256, "panel": None, "camera": "|persp|perspShape", "png": encoded,
        }}) + b"\0")
        with patch.object(rah_maya.socket, "create_connection") as connect:
            connect.return_value.recv.side_effect = response.read
            result = rah_maya.call_maya("maya.capture_viewport", {}, 50010)
        metadata, picture = result["content"]
        self.assertNotIn("png", metadata["json"]["result"])
        self.assertEqual(metadata["json"]["result"]["width"], 256)
        self.assertEqual(picture["type"], "image")
        self.assertEqual(picture["media_type"], "image/png")
        self.assertEqual(base64.b64decode(picture["data"], validate=True), png)

    def test_locate_prefers_running_maya_without_launching(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {}, clear=True), \
                patch.object(rah_maya, "maya_process_ids", return_value=[42]), \
                patch.object(os, "startfile", side_effect=AssertionError):
            root = Path(directory)
            running_bin = root / "running" / "bin"
            running_bin.mkdir(parents=True)
            running = running_bin / "maya.exe"
            running.touch()
            mayapy = running.with_name("mayapy.exe")
            mayapy.touch()
            installed = root / "maya.exe"
            installed.touch()
            with patch.object(rah_maya, "running_executables", return_value=[running]) as query, \
                    patch.object(rah_maya, "executable_candidates", return_value=[installed, running]):
                result = rah_maya.call_maya("maya.locate", {}, None)
            query.assert_called_once_with([42])
            info = result["content"][0]["json"]
            self.assertEqual(info["executable"], str(running))
            self.assertEqual(info["installations"], [
                {"executable": str(running), "mayapy": str(mayapy)},
                {"executable": str(installed), "mayapy": None},
            ])

    def test_locate_falls_back_to_path_without_a_readable_running_path(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, clear=True, PATH=directory), \
                patch.object(rah_maya, "running_executables", return_value=[]):
            executable = Path(directory, "maya.exe")
            executable.touch()
            os.environ["RAH_MAYA_EXE"] = str(Path(directory, "missing", "maya.exe"))
            for process_ids in ([], [42]):
                with self.subTest(process_ids=process_ids):
                    self.assertEqual(rah_maya.locate(process_ids)["executable"], str(executable))

    def test_locate_accepts_the_installation_directory(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {}, clear=True):
            root = Path(directory)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            executable = bin_dir / "maya.exe"
            executable.touch()
            os.environ["MAYA_LOCATION"] = str(root)
            self.assertEqual(rah_maya.locate(())["executable"], str(executable))

    def test_missing_maya_requests_the_installation_directory(self):
        with patch.dict(os.environ, {}, clear=True), patch.object(rah_maya, "registered_port", return_value=None), \
                patch.object(rah_maya, "maya_process_ids", return_value=[]), \
                patch.object(rah_maya, "executable_candidates", return_value=[]), \
                patch.object(os, "startfile") as launch:
            info = rah_maya.locate()
            self.assertIsNone(info["executable"])
            self.assertIn("provide the Maya installation directory", info["instructions"])
            with self.assertRaisesRegex(rah_maya.NotStarted, "MAYA_LOCATION"):
                rah_maya.desktop_port()
            launch.assert_not_called()

    def test_registry_lists_2023_and_newer_in_descending_order(self):
        import winreg

        versions = ["2022", "2023", "2025", "2030", "Capabilities"]
        with patch.dict(os.environ, {}, clear=True), patch.object(os, "get_exec_path", return_value=[]), \
                patch.object(winreg, "OpenKey") as open_key, \
                patch.object(winreg, "QueryInfoKey", return_value=(len(versions), 0, 0)), \
                patch.object(winreg, "EnumKey", side_effect=lambda _, index: versions[index]), \
                patch.object(winreg, "QueryValueEx", side_effect=lambda key, _: (key, 0)):
            open_key.side_effect = lambda _, path, **kwargs: nullcontext(path)
            candidates = list(rah_maya.executable_candidates())
        self.assertEqual([p.parts[0] for p in candidates], ["2030", "2025", "2023"])

    def test_reuses_registered_port(self):
        with patch.object(rah_maya, "registered_port", return_value=50010), patch.object(os, "startfile") as launch:
            self.assertEqual(rah_maya.desktop_port(), 50010)
            launch.assert_not_called()

    def test_reads_named_port_from_windows_registry(self):
        record = struct.Struct("!108sH")
        mapping = bytearray(4 + 34 * record.size)
        struct.pack_into("=I", mapping, 0, 1 << 5)
        record.pack_into(mapping, 4 + 5 * record.size, b"rahTestPort", 50123)
        with patch.object(rah_maya.mmap, "mmap", return_value=nullcontext(mapping)), \
                patch.dict(os.environ, RAH_MAYA_PORT_NAME="rahTestPort"):
            self.assertEqual(rah_maya.registered_port(), 50123)

    def test_waits_for_startup_and_only_launches_if_missing(self):
        for running in (False, True):
            with self.subTest(running=running), patch.dict(os.environ, RAH_MAYA_PORT_NAME=rah_maya.DEFAULT_PORT_NAME), \
                    patch.object(rah_maya, "registered_port", side_effect=[None, 50010]), \
                    patch.object(rah_maya, "maya_process_ids", return_value=[42] if running else []), \
                    patch.object(rah_maya, "locate", return_value={"executable": "maya.exe"}), \
                    patch.object(os, "startfile") as launch, patch.object(time, "sleep"):
                self.assertEqual(rah_maya.desktop_port(), 50010)
                self.assertEqual(launch.call_count, int(not running))

    def test_missing_custom_port_does_not_launch_default_maya(self):
        with patch.dict(os.environ, RAH_MAYA_PORT_NAME="rahMaya2023"), \
                patch.object(rah_maya, "registered_port", return_value=None), patch.object(os, "startfile") as launch:
            with self.assertRaisesRegex(rah_maya.NotStarted, "Open the named MEL command port rahMaya2023"):
                rah_maya.desktop_port()
            launch.assert_not_called()

    def test_doctor_reports_installation_even_when_port_is_unavailable(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {}, clear=True), \
                patch.object(rah_maya, "maya_process_ids", return_value=[42]), \
                patch.object(rah_maya, "running_executables", return_value=[]), \
                patch.object(rah_maya, "registered_port", return_value=None), \
                patch.object(rah_maya, "desktop_port", side_effect=AssertionError), \
                patch.object(rah_maya.socket, "create_connection", side_effect=OSError("Connection refused")) as connect:
            executable = Path(directory, "maya.exe")
            executable.touch()
            plugin = Path(directory, "missing.py")
            with patch.object(rah_maya, "executable_candidates", return_value=[executable]):
                args = {"plugin": str(plugin)}
                report = rah_maya.call_maya("maya.doctor", args, None)["content"][0]["json"]
                self.assertEqual(report["connection"], {"port": None, "status": "not_registered"})
                self.assertIsNone(report["session"])
                self.assertEqual(report["installations"], [{"executable": str(executable), "mayapy": None}])
                self.assertEqual(report["running_pids"], [42])
                self.assertEqual(report["plugin_file"], {"path": str(plugin), "exists": False})
                connect.assert_not_called()
                report = rah_maya.call_maya("maya.doctor", args, 50010)["content"][0]["json"]
                self.assertEqual(report["connection"]["status"], "unavailable")
                self.assertEqual(report["connection"]["port"], 50010)
                self.assertIn("unavailable", report["connection"]["error"])
                self.assertEqual(report["executable"], str(executable))
                connect.assert_called_once()


class MayaIntegration(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # An explicit loopback address avoids the desktop-wide named-port registry.
        # The test server replaces the placeholder port with an OS-assigned port.
        cls.address = "127.0.0.1:1"
        maya.standalone.initialize()
        cls.app = QCoreApplication.instance() or QCoreApplication([])
        from maya.app.general import CommandPort
        # Maya standalone stops its handler thread but leaves its listening
        # socket to garbage collection. Close the fixture socket explicitly.
        class Server(socketserver.TCPServer):
            def server_bind(self):
                self.server_address = (self.server_address[0], 0)
                super().server_bind()
                cls.port = self.server_address[1]

            def server_activate(self):
                super().server_activate()
                cls.addClassCleanup(self.server_close)

        with patch.object(socketserver, "TCPServer", Server):
            error = CommandPort.openCommandPort(cls.address, "mel", "", True, False, False,
                                                4096, False, "rah_result")
        if error:
            raise RuntimeError(error)

    @classmethod
    def tearDownClass(cls):
        from maya.app.general import CommandPort
        CommandPort.closeCommandPort(cls.address)
        maya.standalone.uninitialize()

    def rpc(self, messages):
        output = tempfile.TemporaryFile()
        proc = subprocess.Popen([sys.executable, "-I", "-B", str(PLUGIN)],
                                stdin=subprocess.PIPE,
                                stdout=output, stderr=subprocess.PIPE)
        try:
            for i, (method, params) in enumerate(messages + [("shutdown", {})]):
                if method == "initialize":
                    params = {**params, "config": {**params.get("config", {}), "scene_tools": SCENE_SOURCE}}
                proc.stdin.write((json.dumps({"jsonrpc": "2.0", "id": i, "method": method,
                                              "params": params}) + "\n").encode())
            proc.stdin.close()
            deadline = time.monotonic() + 35
            while proc.poll() is None and time.monotonic() < deadline:
                self.app.processEvents()
                maya.utils.processIdleEvents()
                time.sleep(0.005)
            self.assertIsNotNone(proc.poll(), "Maya client timed out")
            self.assertEqual(proc.returncode, 0, proc.stderr.read())
            output.seek(0)
            return [json.loads(line) for line in output]
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait()
            output.close()
            proc.stderr.close()

    def test_validate_python_without_connecting_to_maya(self):
        def call(source):
            return ("tools/call", {"name": "maya.validate_python", "arguments": {"python": source}})

        _, valid, invalid, compile_error, fenced, oversized, _ = self.rpc([
            ("initialize", {"config": {"port": 1}}),
            call(rah_maya.PLUGIN_SOURCE + '\nraise RuntimeError("must not run")'),
            call("def broken():\n    value = )\n"),
            call("return 1"),
            call("```python\npass\n```"),
            call("a" * 32769),
        ])
        self.assertEqual(valid["result"]["content"][0]["json"], {
            "valid": True, "python_version": sys.version.split()[0], "diagnostic": None,
        })
        info = invalid["result"]["content"][0]["json"]
        self.assertFalse(info["valid"])
        self.assertEqual(info["diagnostic"]["line"], 2)
        self.assertEqual(info["diagnostic"]["column"], 13)
        self.assertTrue(info["diagnostic"]["message"])
        self.assertFalse(compile_error["result"]["content"][0]["json"]["valid"])
        self.assertEqual(fenced["error"]["data"]["kind"], "invalid_input")
        self.assertEqual(oversized["error"]["data"]["kind"], "invalid_input")

    def test_scene_workflow(self):
        def call(tool_name, **args):
            return ("tools/call", {"name": "maya." + tool_name, "arguments": args})

        replies = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("create", shape="cube", name="rahBox"),
            call("list", scope="selection"),
            call("move", node="|rahBox", x=1, y=-2, z=3.5),
            call("eval_mel", mel='xform -q -ws -t "rahBox";'),
            call("help", command="polyCube"),
            call("move", node='box"; delete "rahBox', x=0, y=0, z=0),
            call("eval_mel", mel='noSuchRahCommand;'),
        ])
        def result(i):
            return replies[i]["result"]["content"][0]["json"]["result"]

        self.assertEqual({t["name"] for t in replies[0]["result"]["tools"]},
                         {t["name"] for t in rah_maya.TOOLS + SCENE_TOOLS["TOOLS"]})
        self.assertEqual(result(1)[0], "rahBox")
        self.assertIn("|rahBox", result(2))
        self.assertEqual(result(4), [1, -2, 3.5])
        self.assertIn("-width", str(result(5)))
        self.assertEqual(replies[6]["error"]["data"]["kind"], "invalid_input")
        self.assertNotIn("data", replies[7]["error"])
        self.assertTrue(cmds.objExists("rahBox"))

    def test_session(self):
        reply = self.rpc([("initialize", {"config": {"port": self.port}}),
                          ("tools/call", {"name": "maya.session", "arguments": {}})])[1]
        info = reply["result"]["content"][0]["json"]["result"]
        self.assertEqual(info["port"], self.port)
        self.assertEqual(info["maya"], cmds.about(version=True))
        self.assertEqual(info["executable"], sys.executable)
        self.assertTrue(info["qt"])

    def test_viewport_requires_a_desktop_and_valid_arguments(self):
        def capture(**args):
            return ("tools/call", {"name": "maya.capture_viewport", "arguments": args})

        _, no_view, invalid_size, invalid_panel, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            capture(), capture(max_size=769), capture(panel="modelPanel4;"),
        ])
        self.assertIn("requires Maya desktop", no_view["error"]["message"])
        self.assertEqual(invalid_size["error"]["data"]["kind"], "invalid_input")
        self.assertEqual(invalid_panel["error"]["data"]["kind"], "invalid_input")

    def test_api_help_uses_connected_maya(self):
        def lookup(**args):
            return ("tools/call", {"name": "maya.api_help", "arguments": args})

        _, plugin, register, weights, display, missing, private, invalid_module, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            lookup(symbol="MFnPlugin"),
            lookup(symbol="MFnPlugin.registerCommand"),
            lookup(module="OpenMayaAnim", symbol="MFnSkinCluster.getWeights"),
            lookup(symbol="MGlobal.displayInfo"),
            lookup(symbol="MFnPlugin.noSuchRahMember"),
            lookup(symbol="MFnPlugin.__dict__"),
            lookup(module="maya.cmds", symbol="file"),
        ])

        def result(reply):
            return reply["result"]["content"][0]["json"]["result"]

        info = result(plugin)
        self.assertEqual(info["symbol"], "maya.api.OpenMaya.MFnPlugin")
        self.assertEqual(info["maya_version"], cmds.about(version=True))
        self.assertIn("registerCommand", info["members"])
        self.assertNotIn("__dict__", info["members"])
        self.assertIn(f"/cloudhelp/{cmds.about(apiVersion=True) // 10000}/", info["reference_url"])
        self.assertIn("register", result(register)["doc"].lower())
        self.assertEqual(result(register)["members"], [])
        self.assertIn("getWeights(", result(weights)["doc"])
        self.assertTrue(result(display)["doc"])
        self.assertNotIn("staticmethod(function)", result(display)["doc"])
        self.assertIn("MFnPlugin.noSuchRahMember", missing["error"]["message"])
        self.assertEqual(private["error"]["data"]["kind"], "invalid_input")
        self.assertEqual(invalid_module["error"]["data"]["kind"], "invalid_input")

    def test_inspect_and_select_in_connected_session(self):
        left = cmds.createNode("transform", name="rahLeft")
        right = cmds.createNode("transform", name="rahRight")
        cmds.createNode("transform", parent=left, name="rahChild")
        cmds.createNode("transform", parent=right, name="rahChild")
        self.addCleanup(cmds.delete, [left, right])

        def call(name, node):
            return ("tools/call", {"name": "maya." + name, "arguments": {"node": node}})

        replies = self.rpc([("initialize", {"config": {"port": self.port}}), call("inspect", "rahChild"),
                            call("inspect", "|rahLeft|rahChild"), call("select", "|rahRight|rahChild"),
                            call("select", "*"), call("inspect", "rahMissingNode")])
        self.assertIn("Ambiguous transform", replies[1]["error"]["message"])
        inspected = replies[2]["result"]["content"][0]["json"]["result"]
        self.assertEqual(inspected["path"], "|rahLeft|rahChild")
        self.assertEqual(inspected["world_position"], [0, 0, 0])
        self.assertEqual(inspected["local_scale"], [1, 1, 1])
        self.assertEqual(replies[3]["result"]["content"][0]["json"]["result"], ["|rahRight|rahChild"])
        self.assertEqual(replies[4]["error"]["data"]["kind"], "invalid_input")
        self.assertIn("No transform found", replies[5]["error"]["message"])

    def test_rotate_scale_and_verify(self):
        node = cmds.createNode("transform", name="rahTransform")
        self.addCleanup(cmds.delete, node)
        replies = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            ("tools/call", {"name": "maya.rotate", "arguments": {"node": node, "x": 0, "y": 30, "z": 0}}),
            ("tools/call", {"name": "maya.scale", "arguments": {"node": node, "x": 2, "y": 3, "z": 1}}),
            ("tools/call", {"name": "maya.inspect", "arguments": {"node": node}}),
        ])
        for response in replies[1:4]:
            self.assertNotIn("error", response)
        info = replies[3]["result"]["content"][0]["json"]["result"]
        self.assertAlmostEqual(info["world_rotation"][1], 30)
        self.assertEqual(info["local_scale"], [2, 3, 1])

    def test_typed_scene_workflow(self):
        def call(tool_name, **args):
            return ("tools/call", {"name": "maya." + tool_name, "arguments": args})

        replies = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("eval_python", python="from maya import cmds; cmds.file(new=True, force=True)"),
            call("create", shape="cube", name="rahMesh"),
            call("mesh_info", node="|rahMesh"),
            call("scene_nodes", node_type="mesh", limit=1),
            call("create_material", name="rahRed", r=1, g=0.25, b=0),
            call("assign_material", node="|rahMesh", shading_group="rahRedSG"),
            call("materials", limit=100),
            call("set_playback_range", start=301, end=325),
            call("set_keyframe", node="|rahMesh", channel="translateY", frame=301, value=0),
            call("set_keyframe", node="|rahMesh", channel="translateY", frame=312.5, value=5),
            call("set_current_frame", frame=312.5),
            call("keyframes", node="|rahMesh", channel="translateY", limit=1),
            call("keyframes", node="|rahMesh", channel="translateY", limit=1, offset=1),
            call("scene_info"),
        ])
        self.addCleanup(cmds.file, new=True, force=True)
        for reply in replies:
            self.assertNotIn("error", reply)

        def result(i):
            return replies[i]["result"]["content"][0]["json"]["result"]

        shape = "|rahMesh|rahMeshShape"
        self.assertEqual(result(3), dict(path=shape, vertices=8, edges=12, faces=6, triangles=12, uvs=14))
        self.assertEqual(result(4)["items"], [dict(path=shape, parent="|rahMesh", type="mesh")])
        self.assertIsNone(result(4)["next_offset"])
        self.assertEqual(result(5), dict(material="rahRed", shading_group="rahRedSG"))
        self.assertEqual(result(6), dict(path=shape, shading_group="rahRedSG"))
        self.assertTrue(cmds.sets(shape, isMember="rahRedSG"))
        self.assertIn(dict(material="rahRed", type="lambert", shading_groups=["rahRedSG"]), result(7)["items"])
        self.assertEqual(result(8), dict(start=301, end=325))
        self.assertEqual(cmds.getAttr("rahMesh.translateY"), 5)
        self.assertEqual(result(12)["items"], [dict(frame=301, value=0)])
        self.assertEqual(result(12)["total"], 2)
        self.assertEqual(result(12)["next_offset"], 1)
        self.assertEqual(result(13)["items"], [dict(frame=312.5, value=5)])
        self.assertIsNone(result(13)["next_offset"])
        self.assertEqual(result(14)["current_frame"], 312.5)
        self.assertEqual(result(14)["playback_start"], 301)
        self.assertEqual(result(14)["playback_end"], 325)
        self.assertTrue(result(14)["modified"])

    def test_uv_info_and_quality_checks(self):
        from maya.api.OpenMaya import MFnMesh, MSelectionList

        node = cmds.polyPlane(name="rahUvPlane", subdivisionsX=2, subdivisionsY=1,
                              constructionHistory=False)[0]
        self.addCleanup(cmds.delete, node)
        selection = MSelectionList()
        selection.add(node)
        dag = selection.getDagPath(0)
        dag.extendToShape()
        path = dag.fullPathName()
        for name in ("empty", "stacked", "collapsed"):
            cmds.polyUVSet(path, create=True, uvSet=name)
        for name in ("stacked", "collapsed"):
            cmds.polyUVSet(path, copy=True, uvSet="map1", newUVSet=name)
        mesh = MFnMesh(dag)
        mesh.setUVs([1, 2, 2, 1, 1, 2], [0, 0, 1, 1, 0, 0], "stacked")
        mesh.assignUVs([4, 4], [0, 1, 2, 3] * 2, "stacked")
        mesh.setUVs([0] * 6, [0] * 6, "collapsed")
        mesh.assignUVs([4, 0], [0, 1, 2, 3], "collapsed")
        cmds.polyUVSet(path, currentUVSet=True, uvSet="map1")

        def call(tool, **args):
            return ("tools/call", {"name": "maya." + tool, "arguments": {"node": path, **args}})

        def result(reply):
            return reply["result"]["content"][0]["json"]["result"]

        old_undo_state = cmds.undoInfo(query=True, state=True)
        cmds.undoInfo(stateWithoutFlush=True)
        self.addCleanup(cmds.undoInfo, stateWithoutFlush=old_undo_state)
        cmds.select(path + ".f[0]")
        before_selection = cmds.ls(selection=True, long=True)
        before_undo = cmds.undoInfo(query=True, undoName=True)
        _, first, rest, clean, empty, collapsed, inactive, unknown, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("uv_info", limit=1),
            call("uv_info", offset=1),
            call("uv_check"),
            call("uv_check", uv_set="empty"),
            call("uv_check", uv_set="collapsed"),
            call("uv_check", uv_set="stacked", limit=1, offset=1),
            call("uv_check", uv_set="doesNotExist"),
        ])
        self.assertEqual(result(first)["path"], path)
        self.assertEqual(result(first)["current_uv_set"], "map1")
        self.assertEqual(result(first)["items"], [{"name": "map1", "uvs": 6, "shells": 1}])
        self.assertEqual(result(first)["next_offset"], 1)
        self.assertEqual(result(first)["total"], 4)
        self.assertIn({"name": "empty", "uvs": 0, "shells": 0}, result(rest)["items"])
        self.assertEqual(result(clean)["items"], [])
        self.assertEqual(result(clean)["counts"]["overlap"], 0)
        self.assertEqual(result(empty)["counts"]["missing_uv"], 2)
        self.assertEqual(result(collapsed)["items"], [{"face": 0, "issues": ["zero_area"]},
                                                       {"face": 1, "issues": ["missing_uv"]}])
        self.assertEqual(result(inactive)["items"], [{"face": 1, "issues": ["outside_tile"]}])
        self.assertEqual(result(inactive)["total"], 2)
        self.assertIsNone(result(inactive)["counts"]["overlap"])
        self.assertEqual(result(inactive)["overlap_status"], "requires_current_uv_set")
        self.assertIn("doesNotExist", unknown["error"]["message"])
        self.assertEqual(mesh.currentUVSetName(), "map1")
        self.assertEqual(cmds.ls(selection=True, long=True), before_selection)
        self.assertEqual(cmds.undoInfo(query=True, undoName=True), before_undo)

        cmds.polyUVSet(path, currentUVSet=True, uvSet="stacked")
        _, check, _ = self.rpc([("initialize", {"config": {"port": self.port}}),
                                call("uv_check", tile_u=1, limit=1)])
        self.assertEqual(result(check)["tile"], [1, 0])
        self.assertEqual(result(check)["items"], [{"face": 0, "issues": ["overlap"]}])
        self.assertEqual(result(check)["counts"]["overlap"], 2)
        self.assertEqual(result(check)["counts"]["outside_tile"], 0)
        self.assertEqual(result(check)["next_offset"], 1)

    def test_uv_sets_follow_the_mesh_instance(self):
        source = cmds.polyPlane(name="rahUvSource", constructionHistory=False)[0]
        instance = cmds.instance(source, name="rahUvInstance")[0]
        self.addCleanup(cmds.delete, [instance, source])
        cmds.polyUVSet(instance, create=True, uvSet="privateUV", perInstance=True, unshared=True)

        def lookup(node):
            return ("tools/call", {"name": "maya.uv_info", "arguments": {"node": "|" + node}})

        _, source_info, instance_info, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}), lookup(source), lookup(instance),
        ])
        a, b = [r["result"]["content"][0]["json"]["result"] for r in (source_info, instance_info)]
        self.assertTrue(a["path"].startswith("|" + source + "|"))
        self.assertTrue(b["path"].startswith("|" + instance + "|"))
        self.assertEqual([item["name"] for item in a["items"]], ["map1"])
        self.assertEqual(b["total"], 2)
        self.assertTrue(b["items"][1]["name"].startswith("privateUV"))

    def test_skin_summary_and_weight_checks(self):
        from maya.api import OpenMaya, OpenMayaAnim

        node = cmds.polyPlane(name="rahSkinMesh", subdivisionsX=1, subdivisionsY=1,
                              constructionHistory=False)[0]
        unbound = cmds.polyPlane(name="rahUnboundMesh", constructionHistory=False)[0]
        partial = cmds.polyPlane(name="rahPartialSkin", subdivisionsX=1, subdivisionsY=1,
                                 constructionHistory=False)[0]
        joints = [cmds.createNode("joint", name=f"rahSkinJoint{i}", skipSelect=True) for i in range(4)]
        self.addCleanup(cmds.delete, [node, unbound, partial, *joints])
        for index, joint in enumerate(joints):
            cmds.setAttr(joint + ".translateX", index)
        cluster = cmds.skinCluster(joints, node, toSelectedBones=True, maximumInfluences=2,
                                   normalizeWeights=0, name="rahSkinCluster")[0]
        cmds.skinCluster(cluster, edit=True, removeInfluence=joints[1])
        cmds.skinCluster(joints[0], partial + ".vtx[0:2]", toSelectedBones=True)
        cmds.deltaMush(node)
        path = cmds.listRelatives(node, shapes=True, noIntermediate=True, fullPath=True)[0]
        selection = OpenMaya.MSelectionList()
        selection.add(cluster)
        skin = OpenMayaAnim.MFnSkinCluster(selection.getDependNode(0))
        influence_paths = skin.influenceObjects()
        influence_indices = [skin.indexForInfluenceObject(influence) for influence in influence_paths]
        self.assertEqual(influence_indices, [0, 2, 3])
        rows = [[1, 0, 0], [0.2, 0.2, 0.2], [0.3, 0.2, 0.5], [0, 0, 0]]
        for vertex, row in enumerate(rows):
            for influence, weight in zip(influence_indices, row):
                cmds.setAttr(f"{cluster}.weightList[{vertex}].weights[{influence}]", weight)

        def call(tool, **args):
            return ("tools/call", {"name": "maya." + tool, "arguments": {"node": path, **args}})

        def result(reply):
            return reply["result"]["content"][0]["json"]["result"]

        cmds.select(path + ".vtx[0]")
        selection = cmds.ls(selection=True, long=True)
        _, info, check, rest, partial_check, none, missing, wrong, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("skin_info", limit=1),
            call("skin_check", limit=1),
            call("skin_check", max_influences=3, offset=1, skin_cluster=cluster),
            call("skin_check", node=partial),
            call("skin_info", node=unbound),
            call("skin_check", node=unbound),
            call("skin_info", skin_cluster="someOtherSkinCluster"),
        ])
        self.assertEqual(result(info)["skin_clusters"], [cluster])
        self.assertEqual(result(info)["skin_cluster"], cluster)
        self.assertEqual(result(info)["items"], [influence_paths[0].fullPathName()])
        self.assertEqual(result(info)["max_influences"], 2)
        self.assertEqual(result(info)["normalize_weights"], 0)
        self.assertEqual(result(info)["total"], 3)
        self.assertEqual(result(info)["next_offset"], 1)
        summary = result(check)
        self.assertEqual(summary["checked_vertices"], 4)
        self.assertEqual(summary["counts"], {"unweighted": 1, "unnormalized": 1,
                                              "invalid_weight": 0, "over_max_influences": 2})
        self.assertEqual(summary["total"], 3)
        self.assertEqual(summary["next_offset"], 1)
        issue, = summary["items"]
        self.assertEqual(issue["vertex"], 1)
        self.assertEqual(issue["influences"], 3)
        self.assertAlmostEqual(issue["weight_sum"], 0.6)
        self.assertEqual(issue["issues"], ["unnormalized", "over_max_influences"])
        self.assertEqual(result(rest)["counts"]["over_max_influences"], 0)
        self.assertEqual(result(rest)["items"], [{"vertex": 3, "influences": 0,
                                                  "weight_sum": 0, "issues": ["unweighted"]}])
        self.assertEqual(result(partial_check)["checked_vertices"], 3)
        self.assertEqual(result(partial_check)["items"], [])
        self.assertEqual(result(none)["skin_clusters"], [])
        self.assertIn("No skinCluster", missing["error"]["message"])
        self.assertIn("someOtherSkinCluster", wrong["error"]["message"])
        self.assertEqual(cmds.ls(selection=True, long=True), selection)
        self.assertAlmostEqual(cmds.getAttr(f"{cluster}.weightList[1].weights[{influence_indices[0]}]"), 0.2)

        _, strongest, remaining, single, zero, excluded, invalid, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("skin_weights", vertex=2, skin_cluster=cluster, limit=1),
            call("skin_weights", vertex=2, offset=1),
            call("skin_weights", vertex=0),
            call("skin_weights", vertex=3),
            call("skin_weights", node=partial, vertex=3),
            call("skin_weights", vertex=-1),
        ])
        detail = result(strongest)
        self.assertEqual((detail["path"], detail["skin_cluster"], detail["vertex"]), (path, cluster, 2))
        self.assertAlmostEqual(detail["weight_sum"], 1.0)
        self.assertEqual(detail["items"], [{"influence": influence_paths[2].fullPathName(), "weight": 0.5}])
        self.assertEqual(detail["total"], 3)
        self.assertEqual(detail["next_offset"], 1)
        self.assertEqual(result(remaining)["items"], [
            {"influence": influence_paths[0].fullPathName(), "weight": 0.3},
            {"influence": influence_paths[1].fullPathName(), "weight": 0.2},
        ])
        self.assertEqual(result(remaining)["weight_sum"], detail["weight_sum"])
        self.assertEqual(result(single)["items"], [{"influence": influence_paths[0].fullPathName(), "weight": 1.0}])
        self.assertEqual(result(zero)["items"], [])
        self.assertEqual(result(zero)["weight_sum"], 0)
        self.assertIn("Vertex 3 is not bound", excluded["error"]["message"])
        self.assertEqual(invalid["error"]["data"]["kind"], "invalid_input")
        self.assertEqual(cmds.ls(selection=True, long=True), selection)

        def preview(**args):
            return call("skin_normalize_preview", **args)

        _, first, next_page, partial_preview, repeated, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            preview(vertices=[3, 1, 2], limit=1),
            preview(vertices=[3, 1, 2], offset=1),
            preview(node=partial, vertices=[3]),
            preview(vertices=[1, 1]),
        ])
        proposal = result(first)
        ready, unchanged, unweighted = proposal["vertices"]
        self.assertEqual((ready["vertex"], ready["status"]), (1, "ready"))
        self.assertAlmostEqual(ready["weight_sum_before"], 0.6)
        self.assertAlmostEqual(ready["weight_sum_after"], 1.0)
        self.assertEqual(unchanged["status"], "unchanged")
        self.assertEqual(unweighted, {"vertex": 3, "status": "unweighted",
                                      "weight_sum_before": 0, "weight_sum_after": None})
        self.assertEqual(proposal["total"], 6)
        self.assertEqual(proposal["next_offset"], 1)
        self.assertEqual(proposal["items"][0]["influence"], influence_paths[0].fullPathName())
        self.assertAlmostEqual(proposal["items"][0]["after"], 1 / 3)
        self.assertEqual(result(next_page)["items"][0]["influence"], influence_paths[1].fullPathName())
        self.assertEqual(result(next_page)["vertices"], proposal["vertices"])
        self.assertEqual(result(partial_preview)["vertices"][0]["status"], "not_bound")
        self.assertIn("distinct vertex IDs", repeated["error"]["message"])

        old_undo_state = cmds.undoInfo(query=True, state=True)
        cmds.undoInfo(stateWithoutFlush=True)
        self.addCleanup(cmds.undoInfo, stateWithoutFlush=old_undo_state)
        held = influence_paths[2].fullPathName()
        cmds.setAttr(held + ".lockInfluenceWeights", True)

        def weight_plug(vertex, index):
            return f"{cluster}.weightList[{vertex}].weights[{index}]"

        for vertex, value in [(0, 1.2), (2, 0.5), (3, -0.2)]:
            for index in influence_indices[:-1]:
                cmds.setAttr(weight_plug(vertex, index), 0)
            cmds.setAttr(weight_plug(vertex, influence_indices[-1]), value)
        plugs = [weight_plug(vertex, index) for vertex in range(4) for index in influence_indices]
        original = [cmds.getAttr(plug) for plug in plugs]
        undo_name = cmds.undoInfo(query=True, undoName=True)
        _, locked_preview, _ = self.rpc([("initialize", {"config": {"port": self.port}}),
                                         preview(vertices=[0, 1, 2, 3], skin_cluster=cluster)])
        report = result(locked_preview)
        self.assertEqual([v["status"] for v in report["vertices"]], [
            "locked_weights_exceed_one", "ready", "no_unlocked_weight", "invalid_weight",
        ])
        changed = [item for item in report["items"] if item["vertex"] == 1]
        self.assertEqual([item["locked"] for item in changed], [False, False, True])
        self.assertEqual(changed[2], {"vertex": 1, "influence": held, "locked": True,
                                       "before": 0.2, "after": 0.2})
        self.assertAlmostEqual(changed[0]["after"], 0.4)
        self.assertAlmostEqual(changed[1]["after"], 0.4)
        self.assertEqual([cmds.getAttr(plug) for plug in plugs], original)
        self.assertEqual(cmds.undoInfo(query=True, undoName=True), undo_name)
        self.assertEqual(cmds.ls(selection=True, long=True), selection)

    def test_skin_normalize_apply_checks_preview_and_undoes_as_one_edit(self):
        node = cmds.polyPlane(name="rahApplySkinMesh", subdivisionsX=1, subdivisionsY=1,
                              constructionHistory=False)[0]
        joints = [cmds.createNode("joint", name=f"rahApplyJoint{i}", skipSelect=True) for i in range(4)]
        self.addCleanup(cmds.delete, [node, *joints])
        for index, joint in enumerate(joints):
            cmds.setAttr(joint + ".translateX", index)
        cluster = cmds.skinCluster(joints, node, toSelectedBones=True, normalizeWeights=0)[0]
        cmds.skinCluster(cluster, edit=True, removeInfluence=joints[1])
        held = joints[3] + ".lockInfluenceWeights"
        cmds.setAttr(held, True)
        original = [0.2, 0.2, 0.2, 0.2, 0.3, 0.2, 0, 0, 0, 0.3, 0.5, 0.2]
        plugs = [f"{cluster}.weightList[{vertex}].weights[{index}]" for vertex in range(4) for index in (0, 2, 3)]
        for plug, value in zip(plugs, original):
            cmds.setAttr(plug, value)
        old_undo_state = cmds.undoInfo(query=True, state=True)
        cmds.undoInfo(stateWithoutFlush=True)
        self.addCleanup(cmds.undoInfo, stateWithoutFlush=old_undo_state)
        cmds.select(node + ".vtx[3]")
        selection = cmds.ls(selection=True, long=True)

        def query(tool, vertices, **kwargs):
            return self.rpc([
                ("initialize", {"config": {"port": self.port}}),
                ("tools/call", {"name": "maya.skin_normalize_" + tool,
                                "arguments": {"node": node, "vertices": vertices, **kwargs}}),
            ])[1]

        def result(reply):
            return reply["result"]["content"][0]["json"]["result"]

        vertices = [0, 1, 3]
        preview = result(query("preview", vertices, limit=1))
        token = preview["preview_id"]
        self.assertEqual(result(query("preview", [3, 0, 1], offset=1))["preview_id"], token)
        self.assertIn("stale", query("apply", [0, 1], preview_id=token)["error"]["message"])

        cmds.setAttr(plugs[0], 0.25)
        self.assertIn("stale", query("apply", vertices, preview_id=token)["error"]["message"])
        self.assertEqual(cmds.getAttr(plugs[0]), 0.25)
        cmds.setAttr(plugs[0], original[0])
        cmds.setAttr(held, False)
        self.assertIn("stale", query("apply", vertices, preview_id=token)["error"]["message"])
        cmds.setAttr(held, True)

        bad_batch = [0, 2]
        blocked = result(query("preview", bad_batch))["preview_id"]
        self.assertIn("2: unweighted", query("apply", bad_batch, preview_id=blocked)["error"]["message"])
        cmds.setAttr(plugs[0], lock=True)
        self.assertIn("locked or driven", query("apply", vertices, preview_id=token)["error"]["message"])
        cmds.setAttr(plugs[0], lock=False)
        cmds.undoInfo(stateWithoutFlush=False)
        try:
            self.assertIn("Enable Maya Undo", query("apply", vertices, preview_id=token)["error"]["message"])
        finally:
            cmds.undoInfo(stateWithoutFlush=True)
        self.assertEqual([cmds.getAttr(plug) for plug in plugs], original)

        real_set = cmds.setAttr

        def fail_second(plug, value):
            if plug == plugs[1]:
                raise RuntimeError("injected second write failure")
            return real_set(plug, value)

        with patch.object(cmds, "setAttr", side_effect=fail_second):
            failure = query("apply", vertices, preview_id=token)
        self.assertIn("original weights verified", failure["error"]["message"])
        self.assertEqual([cmds.getAttr(plug) for plug in plugs], original)
        cmds.undo()
        self.assertEqual([cmds.getAttr(plug) for plug in plugs], original)
        cmds.redo()
        self.assertEqual([cmds.getAttr(plug) for plug in plugs], original)

        applied = result(query("apply", vertices, preview_id=token))
        self.assertEqual(applied["applied_vertices"], [0, 1])
        self.assertEqual(applied["unchanged_vertices"], [3])
        updated = [cmds.getAttr(plug) for plug in plugs]
        for actual, expected in zip(updated, [0.4, 0.4, 0.2, 0.32, 0.48, 0.2, 0, 0, 0, 0.3, 0.5, 0.2]):
            self.assertAlmostEqual(actual, expected)
        self.assertIn("stale", query("apply", vertices, preview_id=token)["error"]["message"])
        cmds.undo()
        self.assertEqual([cmds.getAttr(plug) for plug in plugs], original)
        cmds.redo()
        self.assertEqual([cmds.getAttr(plug) for plug in plugs], updated)
        self.assertEqual(cmds.ls(selection=True, long=True), selection)

    def test_skin_prune_preview_preserves_locked_weights_and_reports_removed_influences(self):
        node = cmds.polyPlane(name="rahPruneMesh", subdivisionsX=3, subdivisionsY=1,
                              constructionHistory=False)[0]
        joints = [cmds.createNode("joint", name=f"rahPruneJoint{i}", skipSelect=True) for i in range(4)]
        self.addCleanup(cmds.delete, [node, *joints])
        for index, joint in enumerate(joints):
            cmds.setAttr(joint + ".translateX", index)
        cluster = cmds.skinCluster(joints, node, toSelectedBones=True, normalizeWeights=0,
                                   maximumInfluences=3)[0]
        weights = [
            [0.5, 0.02, 0.45, 0.03], [0.4, 0, 0.4, 0.2], [0.1, 0.6, 0, 0.3], [0, 0.4, 0.6, 0],
            [0, 0.3, 0, 0.5], [0, 0, 0, 0], [-0.1, 0.8, 0.2, 0.1], [0.2, 1, 0.1, 0],
        ]
        plugs = {f"{cluster}.weightList[{vertex}].weights[{index}]": weight
                 for vertex, row in enumerate(weights) for index, weight in enumerate(row)}
        for plug, weight in plugs.items():
            cmds.setAttr(plug, weight)
        for joint in (joints[1], joints[3]):
            cmds.setAttr(joint + ".lockInfluenceWeights", True)

        old_undo_state = cmds.undoInfo(query=True, state=True)
        cmds.undoInfo(stateWithoutFlush=True)
        self.addCleanup(cmds.undoInfo, stateWithoutFlush=old_undo_state)
        cmds.select(node + ".vtx[7]")
        selection = cmds.ls(selection=True, long=True)
        undo_name = cmds.undoInfo(query=True, undoName=True)

        def call(suffix="prune_preview", **args):
            return ("tools/call", {"name": "maya.skin_" + suffix, "arguments": {"node": node, **args}})

        def result(reply):
            return reply["result"]["content"][0]["json"]["result"]

        _, first, rest, tie, blocked, invalid, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call(vertices=[0], limit=1),
            call(vertices=[0], offset=1),
            call(vertices=[1, 4, 5, 6, 8], max_influences=2, skin_cluster=cluster),
            call(vertices=[2, 3, 7], max_influences=1),
            call(vertices=[0], max_influences=0),
        ])
        proposal = result(first)
        self.assertEqual(proposal["max_influences"], 3)
        self.assertEqual(proposal["next_offset"], 1)
        self.assertEqual(proposal["preview_id"], result(rest)["preview_id"])
        vertex, = proposal["vertices"]
        self.assertEqual((vertex["status"], vertex["influences_before"], vertex["influences_after"]), ("ready", 4, 3))
        self.assertAlmostEqual(vertex["weight_sum_after"], 1.0)
        rows = proposal["items"] + result(rest)["items"]
        self.assertEqual([row["locked"] for row in rows], [False, True, False, True])
        for row, expected in zip(rows, [0.95, 0.02, 0, 0.03]):
            self.assertAlmostEqual(row["after"], expected)
        self.assertEqual(rows[2]["influence"], "|" + joints[2])

        tied = result(tie)
        self.assertEqual(tied["max_influences"], 2)
        self.assertEqual([vertex["status"] for vertex in tied["vertices"]],
                         ["ready", "unchanged", "unweighted", "invalid_weight", "not_bound"])
        self.assertAlmostEqual(tied["vertices"][1]["weight_sum_after"], 0.8)
        for row, expected in zip([row for row in tied["items"] if row["vertex"] == 1], [0.8, 0, 0.2]):
            self.assertAlmostEqual(row["after"], expected)
        self.assertEqual([vertex["status"] for vertex in result(blocked)["vertices"]],
                         ["locked_influences_exceed_cap", "no_unlocked_weight", "ready"])
        self.assertTrue(all(row["after"] is None for row in result(blocked)["items"] if row["vertex"] in (2, 3)))
        self.assertEqual([row["after"] for row in result(blocked)["items"] if row["vertex"] == 7], [0, 1, 0])
        self.assertEqual(invalid["error"]["data"]["kind"], "invalid_input")

        _, wrong_operation, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("normalize_apply", vertices=[0], preview_id=proposal["preview_id"]),
        ])
        self.assertIn("stale", wrong_operation["error"]["message"])
        self.assertEqual({plug: cmds.getAttr(plug) for plug in plugs}, plugs)
        self.assertEqual(cmds.ls(selection=True, long=True), selection)
        self.assertEqual(cmds.undoInfo(query=True, undoName=True), undo_name)

        def query(suffix, **args):
            return self.rpc([("initialize", {"config": {"port": self.port}}), call(suffix, **args)])[1]

        default_token = proposal["preview_id"]
        cap_plug = cluster + ".maxInfluences"
        cmds.setAttr(cap_plug, 2)
        stale = query("prune_apply", vertices=[0], preview_id=default_token)
        self.assertIn("Skin pruning preview is stale", stale["error"]["message"])
        cmds.setAttr(cap_plug, 3)

        vertices = [1, 4, 7]
        plan = result(query("prune_preview", vertices=vertices, skin_cluster=cluster, max_influences=2))
        apply_args = {"vertices": vertices, "skin_cluster": cluster,
                      "max_influences": 2, "preview_id": plan["preview_id"]}
        wrong_cap = query("prune_apply", **{**apply_args, "max_influences": 3})
        self.assertIn("stale", wrong_cap["error"]["message"])

        held = joints[3] + ".lockInfluenceWeights"
        cmds.setAttr(held, False)
        self.assertIn("stale", query("prune_apply", **apply_args)["error"]["message"])
        cmds.setAttr(held, True)
        changed = f"{cluster}.weightList[1].weights[0]"
        cmds.setAttr(changed, 0.45)
        self.assertIn("stale", query("prune_apply", **apply_args)["error"]["message"])
        cmds.setAttr(changed, plugs[changed])

        blocked_args = {"vertices": [0, 5], "max_influences": 3}
        blocked_plan = result(query("prune_preview", **blocked_args))
        rejection = query("prune_apply", **blocked_args, preview_id=blocked_plan["preview_id"])
        self.assertIn("5: unweighted", rejection["error"]["message"])
        self.assertEqual({plug: cmds.getAttr(plug) for plug in plugs}, plugs)

        real_set = cmds.setAttr
        removed = f"{cluster}.weightList[7].weights[2]"

        def fail_after_first_vertex(plug, value):
            if plug == removed:
                raise RuntimeError("injected pruning failure at second vertex")
            return real_set(plug, value)

        with patch.object(cmds, "setAttr", side_effect=fail_after_first_vertex):
            failure = query("prune_apply", **apply_args)
        self.assertIn("original weights verified", failure["error"]["message"])
        self.assertEqual({plug: cmds.getAttr(plug) for plug in plugs}, plugs)

        applied = result(query("prune_apply", **apply_args))
        self.assertEqual(applied["max_influences"], 2)
        self.assertEqual(applied["applied_vertices"], [1, 7])
        self.assertEqual(applied["unchanged_vertices"], [4])
        updated = dict(plugs)
        updated[f"{cluster}.weightList[1].weights[0]"] = 0.8
        updated[f"{cluster}.weightList[1].weights[2]"] = 0
        updated[f"{cluster}.weightList[7].weights[0]"] = 0
        updated[removed] = 0
        self.assertEqual({plug: cmds.getAttr(plug) for plug in plugs}, updated)
        self.assertIn("stale", query("prune_apply", **apply_args)["error"]["message"])
        cmds.undo()
        self.assertEqual({plug: cmds.getAttr(plug) for plug in plugs}, plugs)
        cmds.redo()
        self.assertEqual({plug: cmds.getAttr(plug) for plug in plugs}, updated)
        self.assertEqual(cmds.ls(selection=True, long=True), selection)

    def test_asset_preflight_reports_uv_and_skin_issues_together(self):
        static = cmds.polyPlane(name="rahStaticAsset", constructionHistory=False)[0]
        skinned = cmds.polyPlane(name="rahSkinnedAsset", subdivisionsX=2, subdivisionsY=1,
                                 constructionHistory=False)[0]
        joints = [cmds.createNode("joint", name=f"rahPreflightJoint{i}", skipSelect=True) for i in range(2)]
        self.addCleanup(cmds.delete, [static, skinned, *joints])
        cmds.setAttr(joints[1] + ".translateX", 1)
        cluster = cmds.skinCluster(joints, skinned, toSelectedBones=True, normalizeWeights=0)[0]
        for vertex in range(6):
            weights = (0.3, 0.3) if vertex in (1, 2) else (1.0, 0.0)
            for influence, weight in enumerate(weights):
                cmds.setAttr(f"{cluster}.weightList[{vertex}].weights[{influence}]", weight)
        cmds.polyEditUV(skinned + ".map[*]", relative=True, uValue=1, uvSetName="map1")
        for node in (static, skinned):
            cmds.polyUVSet(node, create=True, uvSet="secondary")
            cmds.polyUVSet(node, copy=True, uvSet="map1", newUVSet="secondary")
            cmds.polyUVSet(node, currentUVSet=True, uvSet="map1")

        def check(node, **args):
            return ("tools/call", {"name": "maya.asset_preflight", "arguments": {"node": node, **args}})

        cmds.select(skinned + ".f[0]")
        selection = cmds.ls(selection=True, long=True)
        _, clean, missing, overlap_pending, findings, partial, bad_mode, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            check(static), check(static, skin_mode="required"), check(static, uv_set="secondary"),
            check(skinned, skin_mode="required", max_influences=1, limit=1),
            check(skinned, uv_set="secondary", tile_u=1, skin_cluster=cluster, max_influences=1),
            check(static, skin_mode="unknown"),
        ])
        clean, missing, overlap_pending, findings, partial = [
            reply["result"]["content"][0]["json"]["result"]
            for reply in (clean, missing, overlap_pending, findings, partial)
        ]
        self.assertEqual((clean["status"], clean["complete"]), ("passed", True))
        self.assertEqual(clean["skin"]["status"], "not_skinned")
        self.assertEqual((missing["status"], missing["complete"]), ("issues_found", True))
        self.assertEqual(missing["skin"]["status"], "missing_skin_cluster")
        self.assertEqual((overlap_pending["status"], overlap_pending["complete"]), ("incomplete", False))
        self.assertEqual(overlap_pending["uv"]["overlap_status"], "requires_current_uv_set")

        self.assertEqual((findings["status"], findings["complete"]), ("issues_found", True))
        self.assertEqual(findings["uv"]["counts"]["outside_tile"], 2)
        self.assertEqual(findings["uv"]["items"][0]["face"], 0)
        self.assertEqual(len(findings["uv"]["items"]), 1)
        self.assertEqual(findings["skin"]["counts"]["unnormalized"], 2)
        self.assertEqual(findings["skin"]["counts"]["over_max_influences"], 2)
        self.assertEqual(findings["skin"]["items"][0]["vertex"], 1)
        self.assertEqual(len(findings["skin"]["items"]), 1)
        self.assertEqual(findings["skin"]["skin_cluster"], cluster)
        self.assertEqual((partial["status"], partial["complete"]), ("issues_found", False))
        self.assertEqual(partial["uv"]["counts"]["outside_tile"], 0)
        self.assertEqual(bad_mode["error"]["data"]["kind"], "invalid_input")
        self.assertEqual(cmds.ls(selection=True, long=True), selection)
        self.assertEqual(cmds.polyUVSet(skinned, query=True, currentUVSet=True), ["map1"])
        self.assertAlmostEqual(cmds.getAttr(f"{cluster}.weightList[1].weights[0]"), 0.3)

    def test_export_fbx_round_trips_only_the_requested_mesh_and_skin(self):
        from maya import mel

        target = cmds.polyPlane(name="rahFbxStatic", subdivisionsX=1, subdivisionsY=1,
                                constructionHistory=False)[0]
        target_shape = cmds.listRelatives(target, shapes=True, fullPath=True)[0]
        sibling = cmds.polyCube(name="rahFbxSibling", constructionHistory=False)[0]
        sibling_shape = cmds.listRelatives(sibling, shapes=True, fullPath=True)[0]
        cmds.parent(sibling_shape, target, shape=True, relative=True)
        cmds.delete(sibling)
        child = cmds.polyCube(name="rahFbxChild", constructionHistory=False)[0]
        cmds.parent(child, target)
        skinned = cmds.polyPlane(name="rahFbxCharacter", subdivisionsX=1, subdivisionsY=1,
                                 constructionHistory=False)[0]
        root = cmds.createNode("joint", name="rahFbxRoot", skipSelect=True)
        joint = cmds.createNode("joint", name="rahFbxJoint", parent=root, skipSelect=True)
        self.addCleanup(cmds.delete, [target, skinned, root])
        cmds.setAttr(joint + ".translateX", 1)
        cluster = cmds.skinCluster([root, joint], skinned, toSelectedBones=True)[0]
        cmds.skinPercent(cluster, skinned + ".vtx[*]", transformValue=[(root, 0.65), (joint, 0.35)])
        cmds.select(skinned + ".f[0]")
        original_selection = cmds.ls(selection=True, long=True)
        original_scene = cmds.file(query=True, sceneName=True)

        def export(node, file, **args):
            return ("tools/call", {"name": "maya.export_fbx", "arguments": {
                "node": node, "file": str(file), **args,
            }})

        def result(reply):
            self.assertIn("result", reply, reply)
            return reply["result"]["content"][0]["json"]["result"]

        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            static_file = folder / "static asset.fbx"
            skin_file = folder / "skinned.fbx"
            blocked_file = folder / "blocked.fbx"
            existing = folder / "keep.fbx"
            existing.write_bytes(b"original asset")
            _, static, blocked, collision, invalid, _ = self.rpc([
                ("initialize", {"config": {"port": self.port}}),
                export(target_shape, static_file),
                export(skinned, blocked_file, skin_mode="required", max_influences=1),
                export(target_shape, existing),
                export(target_shape, "relative.fbx"),
            ])
            self.assertEqual(result(static)["status"], "exported")
            self.assertEqual(result(static)["bytes"], static_file.stat().st_size)
            self.assertEqual(result(blocked)["status"], "preflight_failed")
            self.assertEqual(result(blocked)["preflight"]["skin"]["counts"]["over_max_influences"], 4)
            self.assertFalse(blocked_file.exists())
            self.assertIn("already exists", collision["error"]["message"])
            self.assertIn("absolute .fbx path", invalid["error"]["message"])
            self.assertEqual(existing.read_bytes(), b"original asset")

            previous = mel.eval("FBXExportIncludeChildren -q;")
            self.addCleanup(mel.eval, f"FBXExportIncludeChildren -v {'true' if previous else 'false'};")
            mel.eval("FBXExportIncludeChildren -v true;")
            _, skin, _ = self.rpc([("initialize", {"config": {"port": self.port}}),
                                  export(skinned, skin_file, skin_mode="required")])
            self.assertEqual(result(skin)["status"], "exported")
            self.assertEqual(result(skin)["preflight"]["skin"]["skin_cluster"], cluster)
            self.assertEqual(cmds.ls(selection=True, long=True), original_selection)
            self.assertEqual(cmds.file(query=True, sceneName=True), original_scene)
            self.assertTrue(mel.eval("FBXExportIncludeChildren -q;"))
            raced = folder / "raced.fbx"
            real_rename = os.rename

            def create_destination_first(staged, destination):
                self.assertEqual(staged.parent, destination.parent)
                Path(destination).write_bytes(b"concurrent asset")
                return real_rename(staged, destination)

            with patch.object(os, "rename", side_effect=create_destination_first):
                _, race, _ = self.rpc([("initialize", {"config": {"port": self.port}}),
                                       export(target_shape, raced)])
            self.assertIn("already exists", race["error"]["message"])
            self.assertEqual(raced.read_bytes(), b"concurrent asset")
            self.assertEqual(set(folder.iterdir()), {static_file, skin_file, existing, raced})

            importer = '''import json
from pathlib import Path
import sys
from maya import cmds, standalone
standalone.initialize()
plugin = Path(sys.executable).parent.parent / "plug-ins" / "fbx" / "plug-ins" / "fbxmaya.mll"
cmds.loadPlugin(str(plugin), quiet=True)
reports = []
for file in sys.argv[1:]:
    cmds.file(new=True, force=True)
    cmds.file(file, i=True, type="FBX")
    mesh, = cmds.ls(type="mesh", noIntermediate=True, long=True)
    report = dict(mesh=mesh, faces=cmds.polyEvaluate(mesh, face=True), uvs=cmds.polyEvaluate(mesh, uvcoord=True))
    clusters = cmds.ls(type="skinCluster")
    if clusters:
        skin, = clusters
        report["influences"] = cmds.skinCluster(skin, query=True, influence=True)
        report["weights"] = cmds.skinPercent(skin, mesh + ".vtx[0]", query=True, value=True)
    reports.append(report)
print("RAH_FBX_REPORT " + json.dumps(reports))
standalone.uninitialize()
'''
            imported = subprocess.run([sys.executable, "-I", "-B", "-c", importer, str(static_file), str(skin_file)],
                                      capture_output=True, text=True, timeout=90,
                                      env={**os.environ, "MAYA_APP_DIR": str(folder / "import-prefs")})
            self.assertEqual(imported.returncode, 0, imported.stdout + imported.stderr)
            summary, = [line.removeprefix("RAH_FBX_REPORT ") for line in imported.stdout.splitlines()
                        if line.startswith("RAH_FBX_REPORT ")]
            static_report, skin_report = json.loads(summary)
            self.assertEqual(static_report, {"mesh": "|rahFbxStatic|rahFbxStaticShape", "faces": 1, "uvs": 4})
            self.assertEqual(skin_report["mesh"], "|rahFbxCharacter|rahFbxCharacterShape")
            self.assertCountEqual(skin_report["influences"], [root, joint])
            self.assertEqual(len(skin_report["weights"]), 2)
            for actual, expected in zip(sorted(skin_report["weights"]), (0.35, 0.65)):
                self.assertAlmostEqual(actual, expected)

    def test_batch_preflight_and_fbx_export_report_each_asset(self):
        first = cmds.polyPlane(name="rahBatchFirst", constructionHistory=False)[0]
        last = cmds.polyPlane(name="rahBatchLast", constructionHistory=False)[0]
        bad_uv = cmds.polyPlane(name="rahBatchBadUV", subdivisionsX=3, subdivisionsY=3,
                                constructionHistory=False)[0]
        joint = cmds.createNode("joint", name="rahBatchJoint", skipSelect=True)
        self.addCleanup(cmds.delete, [first, last, bad_uv, joint])
        cmds.skinCluster(joint, last, toSelectedBones=True)
        cmds.polyEditUV(bad_uv + ".map[*]", relative=True, uValue=2, uvSetName="map1")
        cmds.select(last + ".f[0]")
        original_selection = cmds.ls(selection=True, long=True)

        def call(tool, assets):
            return ("tools/call", {"name": "maya." + tool, "arguments": {"assets": assets}})

        def result(reply):
            self.assertIn("result", reply, reply)
            return reply["result"]["content"][0]["json"]["result"]

        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            first_file, last_file = folder / "first.fbx", folder / "last.fbx"
            existing, blocked, duplicate = folder / "existing.fbx", folder / "blocked.fbx", folder / "duplicate.fbx"
            existing.write_bytes(b"existing FBX")

            def destination(node, file, **options):
                return dict(node=node, file=str(file), **options)

            _, check, failed_validation, batch, _ = self.rpc([
                ("initialize", {"config": {"port": self.port}}),
                call("asset_preflight_batch", [
                    {"node": "rahMissingBatchAsset"}, {"node": first}, {"node": bad_uv},
                    {"node": first, "skin_mode": "required"},
                ]),
                call("export_fbx_batch", [destination(first, first_file),
                                          destination(last, last_file, skin_mode="unknown")]),
                call("export_fbx_batch", [
                    destination(first, existing), destination(first, first_file), destination(bad_uv, blocked),
                    destination(first, duplicate), destination(last, folder / "DUPLICATE.fbx"),
                    destination(last, "relative.fbx"), destination(last, last_file, skin_mode="required"),
                ]),
            ])
            report = result(check)
            self.assertEqual(report["total"], 4)
            self.assertEqual(report["summary"], {"error": 1, "passed": 1, "issues_found": 2})
            self.assertEqual([row["index"] for row in report["results"]], list(range(4)))
            self.assertIn("No matching node", report["results"][0]["error"])
            self.assertEqual(report["results"][2]["uv"]["counts"]["outside_tile"], 9)
            self.assertEqual(len(report["results"][2]["uv"]["items"]), 5)
            self.assertEqual(report["results"][3]["skin"]["status"], "missing_skin_cluster")
            self.assertEqual(failed_validation["error"]["data"]["kind"], "invalid_input")
            self.assertIn("assets[1].skin_mode", failed_validation["error"]["message"])

            exported = result(batch)
            self.assertEqual(exported["total"], 7)
            self.assertEqual(exported["summary"], {"error": 4, "exported": 2, "preflight_failed": 1})
            rows = exported["results"]
            self.assertEqual([row["index"] for row in rows], list(range(7)))
            self.assertIn("already exists", rows[0]["error"])
            self.assertEqual(Path(rows[1]["file"]), first_file)
            self.assertEqual(rows[1]["bytes"], first_file.stat().st_size)
            self.assertEqual(rows[2]["preflight"]["uv"]["counts"]["outside_tile"], 9)
            self.assertTrue(all("same FBX destination" in row["error"] for row in rows[3:5]))
            self.assertIn("absolute .fbx path", rows[5]["error"])
            self.assertEqual(Path(rows[6]["file"]), last_file)
            self.assertEqual(rows[6]["bytes"], last_file.stat().st_size)
            self.assertEqual(rows[6]["preflight"]["skin"]["status"], "checked")
            self.assertEqual(existing.read_bytes(), b"existing FBX")
            self.assertEqual(set(folder.iterdir()), {existing, first_file, last_file})
        self.assertEqual(cmds.ls(selection=True, long=True), original_selection)

    def test_skin_check_requires_cluster_for_stacked_bindings(self):
        if "-multi" not in cmds.help("skinCluster"):
            self.skipTest("This Maya version cannot create stacked skinClusters")

        node = cmds.polyPlane(name="rahStackedSkin", subdivisionsX=1, subdivisionsY=1,
                              constructionHistory=False)[0]
        joints = [cmds.createNode("joint", name=f"rahStackedJoint{i}", skipSelect=True) for i in range(2)]
        self.addCleanup(cmds.delete, [node, *joints])
        first = cmds.skinCluster(joints[0], node, toSelectedBones=True)[0]
        second = cmds.skinCluster(joints[1], node, toSelectedBones=True, multi=True)[0]

        def call(tool, **args):
            return ("tools/call", {"name": "maya." + tool, "arguments": {"node": node, **args}})

        _, info, ambiguous, checked, preflight, selected, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("skin_info"), call("skin_check"), call("skin_check", skin_cluster=first),
            call("asset_preflight"), call("asset_preflight", skin_cluster=first),
        ])
        report = info["result"]["content"][0]["json"]["result"]
        self.assertCountEqual(report["skin_clusters"], [first, second])
        self.assertIsNone(report["skin_cluster"])
        self.assertIn("specify skin_cluster", ambiguous["error"]["message"])
        check = checked["result"]["content"][0]["json"]["result"]
        self.assertEqual(check["skin_cluster"], first)
        self.assertEqual(check["checked_vertices"], 4)
        report = preflight["result"]["content"][0]["json"]["result"]
        self.assertEqual(report["status"], "incomplete")
        self.assertEqual(report["skin"]["status"], "selection_required")
        self.assertCountEqual(report["skin"]["skin_clusters"], [first, second])
        self.assertTrue(selected["result"]["content"][0]["json"]["result"]["complete"])

    def test_typed_scene_rejects_invalid_arguments_before_connection(self):
        with patch.object(rah_maya, "desktop_port", side_effect=AssertionError):
            for name, args in [
                ("scene_nodes", {"limit": True}),
                ("materials", {"offset": -1}),
                ("mesh_info", {"node": "*"}),
                ("get_attribute", {"node": "box", "attribute": "colors[*]"}),
                ("group_nodes", {"name": "group", "nodes": []}),
                ("group_nodes", {"name": "group", "nodes": ["*"]}),
                ("extrude_faces", {"node": "box", "faces": [True], "distance": 1}),
                ("bevel_edges", {"node": "box", "edges": [-1], "fraction": 0.2}),
                ("create_material", {"name": "red", "r": 2, "g": 0, "b": 0}),
                ("keyframes", {"node": "|box", "channel": "script"}),
            ]:
                with self.subTest(name=name), self.assertRaises(rah_maya.InvalidInput):
                    rah_maya.call_maya("maya." + name, args, None, SCENE_TOOLS)

    def test_hierarchy_and_attribute_workflow(self):
        cmds.file(new=True, force=True)
        self.addCleanup(cmds.file, new=True, force=True)
        cube = cmds.polyCube(name="part")[0]
        cmds.move(3, 2, 1, cube)
        cmds.setAttr(cube + ".visibility", lock=True)
        cmds.createNode("transform", name="holder")
        cmds.createNode("transform", name="part", parent="holder")
        shared = cmds.createNode("transform", name="shared", parent="holder")
        cmds.createNode("transform", name="otherHolder")
        instanced = cmds.parent(shared, "|otherHolder", addObject=True)[0].rpartition("|")[2]
        original_instance = "|holder|" + instanced
        added_instance = "|otherHolder|" + instanced

        def call(tool_name, **args):
            return ("tools/call", {"name": "maya." + tool_name, "arguments": args})

        replies = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("get_attribute", node="|part", attribute="visibility"),
            call("get_attribute", node="|part|partShape", attribute="intermediateObject"),
            call("get_attribute", node="time1", attribute="outTime"),
            call("group_nodes", name="assembly", nodes=["|part"]),
            call("group_nodes", name="badGroup", nodes=["|assembly", "|assembly|part"]),
            call("reparent_node", node="|assembly", parent="|assembly|part"),
            call("reparent_node", node="|assembly|part", parent="|holder"),
            call("reparent_node", node=original_instance),
        ])

        def result(i):
            self.assertNotIn("error", replies[i])
            return replies[i]["result"]["content"][0]["json"]["result"]

        self.assertEqual(result(1), dict(plug="|part.visibility", type="bool", value=True, locked=True))
        self.assertFalse(result(2)["value"])
        self.assertEqual(result(3)["plug"], "time1.outTime")
        self.assertEqual(result(4), dict(path="|assembly", children=["|assembly|part"]))
        self.assertIn("without their descendants", replies[5]["error"]["message"])
        self.assertFalse(cmds.objExists("badGroup"))
        self.assertIn("descendants", replies[6]["error"]["message"])
        moved = result(7)
        self.assertEqual(moved["parent"], "|holder")
        self.assertNotEqual(moved["path"], "|holder|part")
        self.assertEqual(cmds.xform(moved["path"], query=True, worldSpace=True, translation=True), [3, 2, 1])
        self.assertIn("non-instanced transform", replies[8]["error"]["message"])
        self.assertTrue(cmds.objExists(original_instance))
        self.assertTrue(cmds.objExists(added_instance))

        _, root, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("reparent_node", node=moved["path"]),
        ])
        self.assertNotIn("error", root)
        now = root["result"]["content"][0]["json"]["result"]
        self.assertIsNone(now["parent"])
        self.assertEqual(cmds.xform(now["path"], query=True, worldSpace=True, translation=True), [3, 2, 1])

    def test_mesh_edit_workflow_targets_explicit_components(self):
        cmds.file(new=True, force=True)
        self.addCleanup(cmds.file, new=True, force=True)
        undo_enabled = cmds.undoInfo(query=True, state=True)
        self.addCleanup(cmds.undoInfo, state=undo_enabled)
        cmds.undoInfo(state=True)
        cmds.polyCube(name="extruded")
        cmds.polyCube(name="beveled")
        cmds.select("|beveled")

        def call(tool_name, **args):
            return ("tools/call", {"name": "maya." + tool_name, "arguments": args})

        _, invalid, extrude, bevel, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("extrude_faces", node="extruded", faces=[999], distance=1),
            call("extrude_faces", node="extruded", faces=[0, 0], distance=1, divisions=2),
            call("bevel_edges", node="beveled", edges=[0], fraction=0.2, segments=2),
        ])
        self.assertIn("Face index out of range", invalid["error"]["message"])
        for response, shape, history_type in [
            (extrude, "|extruded|extrudedShape", "polyExtrudeFace"),
            (bevel, "|beveled|beveledShape", "polyBevel3"),
        ]:
            self.assertNotIn("error", response)
            result = response["result"]["content"][0]["json"]["result"]
            self.assertEqual(result["path"], shape)
            history = cmds.listHistory(shape) or []
            self.assertEqual(sum(cmds.nodeType(node) == history_type for node in history), 1)
            self.assertGreater(cmds.polyEvaluate(shape, face=True), 6)
        self.assertEqual(cmds.ls(selection=True, long=True), ["|beveled"])
        beveled_faces = cmds.polyEvaluate("|beveled|beveledShape", face=True)
        cmds.undo()
        self.assertEqual(cmds.polyEvaluate("|beveled|beveledShape", face=True), 6)
        self.assertGreater(cmds.polyEvaluate("|extruded|extrudedShape", face=True), 6)
        cmds.redo()
        self.assertEqual(cmds.polyEvaluate("|beveled|beveledShape", face=True), beveled_faces)

    def test_typed_scene_handles_namespaces_instances_and_ambiguous_names(self):
        cmds.file(new=True, force=True)
        self.addCleanup(cmds.file, new=True, force=True)
        cmds.namespace(add="asset")
        cmds.group(empty=True, name="one")
        cmds.group(empty=True, name="two")
        cmds.parent(cmds.polyCube(name="asset:part")[0], "one")
        cmds.parent(cmds.polyCube(name="asset:part")[0], "two")
        instance = cmds.instance("|one|asset:part", name="instance")[0]
        instance_path = cmds.ls(instance, long=True)[0]
        instanced_shape = cmds.listRelatives(instance_path, shapes=True, fullPath=True)[0]

        def call(tool_name, **args):
            return ("tools/call", {"name": "maya." + tool_name, "arguments": args})

        _, page, ambiguous, qualified, ambiguous_shape, qualified_shape, invalid, timeline, _ = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("scene_nodes", node_type="mesh"),
            call("mesh_info", node="asset:part"),
            call("mesh_info", node="|two|asset:part"),
            call("mesh_info", node=instanced_shape.rpartition("|")[2]),
            call("mesh_info", node=instanced_shape),
            call("set_playback_range", start=20, end=1),
            call("scene_info"),
        ])
        paths = {item["path"] for item in page["result"]["content"][0]["json"]["result"]["items"]}
        self.assertTrue(any(path.startswith(instance_path + "|") for path in paths), paths)
        self.assertTrue(any(path.startswith("|one|asset:part|") for path in paths), paths)
        self.assertIn("Ambiguous node", ambiguous["error"]["message"])
        self.assertTrue(qualified["result"]["content"][0]["json"]["result"]["path"].startswith("|two|asset:part|"))
        self.assertIn("Ambiguous node", ambiguous_shape["error"]["message"])
        self.assertEqual(qualified_shape["result"]["content"][0]["json"]["result"]["path"], instanced_shape)
        self.assertIn("start must be less than or equal to end", invalid["error"]["message"])
        self.assertEqual(timeline["result"]["content"][0]["json"]["result"]["playback_start"],
                         cmds.playbackOptions(query=True, minTime=True))

    def test_evaluators_and_module_paths(self):
        def call(name, **arguments):
            return ("tools/call", {"name": "maya." + name, "arguments": arguments})

        replies = self.rpc([
            ("initialize", {"config": {"port": self.port}}),
            call("eval_python", python="import sys, json\nprint('中文')\nprint('warning', file=sys.stderr)"),
            call("eval_python", python="json.loads('[1,2]')"),
            call("python_paths", module="json"),
            call("python_paths", module="rah_missing_module"),
            call("python_paths"),
            call("eval_mel", mel='string $rahVersion = `about -version`; print($rahVersion);'),
            call("eval_mel", mel='about -version;'),
            call("eval_python", python="print('before failure')\nraise ValueError('test error')"),
            call("eval_mel", mel='string $rahText = "' + 'a' * 3000 + '"; size($rahText);'),
        ])
        payloads = [reply["result"]["content"][0]["json"] for reply in replies[1:8]]
        streams, expression, paths, missing, all_paths, printed, version = payloads
        self.assertEqual(streams["stdout"], "中文\n")
        self.assertEqual(streams["stderr"], "warning\n")
        self.assertEqual(expression["result"], [1, 2])
        self.assertEqual(paths["result"]["file"], json.__file__)
        self.assertFalse(missing["result"]["loaded"])
        self.assertEqual(all_paths["result"]["sys_path"], sys.path)
        self.assertIn(cmds.about(version=True), printed["stdout"])
        self.assertEqual(version["result"], cmds.about(version=True))
        self.assertIn("before failure", replies[8]["error"]["message"])
        self.assertIn("ValueError: test error", replies[8]["error"]["message"])
        self.assertEqual(replies[9]["result"]["content"][0]["json"]["result"], 3000)

    def test_multiline_python(self):
        # Include poorly compressible data so this valid program crosses the
        # port's 4096-byte receive buffer even after compression.
        rng = random.Random(42)
        token = "".join(chr(rng.randrange(0x4e00, 0x9fff)) for _ in range(3500))
        source = "\r\n".join([
            "def rah_multiline():",
            "    path = r'C:\\assets\\rig'",
            "    return path, " + repr(token),
            "",
            "for item in rah_multiline():",
            "    print(item)",
        ])
        for program, expected in [('print("hello test")', "hello test\n"),
                                  (source.replace(repr(token), repr("中文")), "C:\\assets\\rig\n中文\n"),
                                  (source, "C:\\assets\\rig\n" + token + "\n")]:
            with self.subTest(length=len(program)):
                reply = self.rpc([
                    ("initialize", {"config": {"port": self.port}}),
                    ("tools/call", {"name": "maya.eval_python", "arguments": {"python": program}}),
                ])[1]
                self.assertNotIn("error", reply)
                self.assertEqual(reply["result"]["content"][0]["json"]["stdout"], expected)

    def test_language_hints(self):
        for name, field, source, hint in [
            ("eval_python", "python", "```python\nprint(1)\n```", "Remove the Markdown fences"),
            ("eval_mel", "mel", "```mel\nls;\n```", "Remove the Markdown fences"),
            ("eval_mel", "mel", "cmds.ls(selection=True)", "maya.eval_python"),
            ("eval_mel", "mel", "puts hello", "print"),
        ]:
            with self.subTest(source=source), self.assertRaisesRegex(rah_maya.InvalidInput, hint):
                rah_maya.call_maya("maya." + name, {field: source}, None)

        for source, hint in [("ls -selection;", "maya.eval_mel"),
                             (r"import sys\nprint(sys.version)", "actual newlines")]:
            reply = self.rpc([
                ("initialize", {"config": {"port": self.port}}),
                ("tools/call", {"name": "maya.eval_python", "arguments": {"python": source}}),
            ])[1]
            self.assertIn(hint, reply["error"]["message"])
            self.assertIn("Traceback", reply["error"]["message"])

    def test_plugin_guide(self):
        with patch.object(rah_maya, "desktop_port", side_effect=AssertionError):
            guide = rah_maya.call_maya("maya.plugin_guide", {}, None)["content"][0]["json"]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory, guide["filename"])
            path.write_text(guide["python_source"], encoding="utf-8")
            test_scope = {}
            exec(guide["test_python"].replace("r'C:/work/rah_hello.py'", repr(str(path))), test_scope)
            plugin = cmds.loadPlugin(str(path))[0]
            try:
                self.assertEqual(cmds.rahHello(), guide["expected"])
                with self.assertRaisesRegex(RuntimeError, "already loaded"):
                    test_scope["test_plugin"](str(path))
                replies = self.rpc([
                    ("initialize", {"config": {"port": self.port}}),
                    ("tools/call", {"name": "maya.plugin_status"}),
                    ("tools/call", {"name": "maya.plugin_status", "arguments": {"plugin": str(path)}}),
                    ("tools/call", {"name": "maya.plugin_status", "arguments": {"plugin": "rahMissingPlugin"}}),
                ])
                loaded, info, missing = [reply["result"]["content"][0]["json"]["result"] for reply in replies[1:4]]
                self.assertIn(plugin, loaded)
                self.assertTrue(info["loaded"])
                self.assertEqual(Path(info["path"]), path)
                self.assertEqual(info["commands"], ["rahHello"])
                self.assertFalse(missing["loaded"])
            finally:
                cmds.unloadPlugin(plugin)

    def test_doctor_checks_plugin_and_dependency_without_loading_them(self):
        def lookup(path, module):
            return ("tools/call", {"name": "maya.doctor", "arguments": {"plugin": str(path), "module": module}})

        with tempfile.TemporaryDirectory() as directory, patch.object(sys, "path", [directory, *sys.path]):
            plugin_path = Path(directory, "rah_hello.py")
            plugin_path.write_text(rah_maya.PLUGIN_SOURCE, encoding="utf-8")
            other_path = Path(directory, "rah_doctor_unloaded.py")
            other_path.write_text('raise RuntimeError("must not load")', encoding="utf-8")
            plugin = cmds.loadPlugin(str(plugin_path))[0]
            try:
                _, loaded, found, missing, relative, _ = self.rpc([
                    ("initialize", {"config": {"port": self.port}}),
                    lookup(plugin_path, "sys"),
                    lookup(other_path, other_path.stem),
                    lookup(other_path.with_name("rah_missing_dependency.py"), "rah_missing_dependency"),
                    lookup("relative.py", "sys"),
                ])
                info, available, absent = [r["result"]["content"][0]["json"] for r in (loaded, found, missing)]
                self.assertEqual(info["connection"], {"port": self.port, "status": "connected"})
                self.assertEqual(info["session"]["maya"], cmds.about(version=True))
                self.assertEqual(info["session"]["plugin"]["commands"], ["rahHello"])
                self.assertEqual(info["session"]["module"]["status"], "loaded")
                self.assertTrue(available["plugin_file"]["exists"])
                self.assertFalse(available["session"]["plugin"]["loaded"])
                self.assertEqual(available["session"]["module"]["status"], "found")
                self.assertEqual(Path(available["session"]["module"]["origin"]), other_path)
                self.assertNotIn(other_path.stem, sys.modules)
                self.assertFalse(absent["plugin_file"]["exists"])
                self.assertEqual(absent["session"]["module"]["status"], "not_found")
                self.assertEqual(relative["error"]["data"]["kind"], "invalid_input")
            finally:
                cmds.unloadPlugin(plugin)

    def test_standalone_guide(self):
        guide = rah_maya.plugin_guide("standalone")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory, "rah_hello.py")
            runner = Path(directory, guide["filename"])
            path.write_text(rah_maya.PLUGIN_SOURCE, encoding="utf-8")
            runner.write_text(guide["python_source"], encoding="utf-8")
            argv = [sys.executable, "-B", str(runner), str(path)]
            passed = subprocess.run(argv, capture_output=True, text=True, timeout=60)
            self.assertEqual(passed.returncode, 0, passed.stdout + passed.stderr)
            self.assertIn("PASS Maya " + cmds.about(version=True), passed.stdout)
            path.write_text(rah_maya.PLUGIN_SOURCE.replace("Hello from Maya", "wrong result"), encoding="utf-8")
            failed = subprocess.run(argv, capture_output=True, text=True, timeout=60)
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("Unexpected rahHello result", failed.stderr)

    def test_invalid_probes_rejected_before_connection(self):
        for script in ("puts hello", "import sys; print(sys.version);", "from maya import cmds",
                       "about -qtversion;", "about -productVersion;"):
            with self.subTest(script=script), self.assertRaises(rah_maya.InvalidInput):
                rah_maya.call_maya("maya.eval_mel", {"mel": script}, None)


if __name__ == "__main__":
    unittest.main()
