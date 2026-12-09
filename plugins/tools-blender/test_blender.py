"""Run with Windows Python and a discoverable Blender installation."""
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import rah_blender

BRIDGE = Path(__file__).with_name("scene_bridge.py").read_text(encoding="utf-8")
BLENDER = rah_blender.locate()["executable"]


class BlenderIntegration(unittest.TestCase):
    def test_mesh_rig_animation_export_and_material_workflow(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = root / "production.py"
            bridge = str(Path(__file__).with_name("scene_bridge.py").resolve())
            script.write_text(f"""
import bpy, json, runpy, struct
from pathlib import Path
root = Path({str(root)!r})
execute = runpy.run_path({bridge!r})['execute']
def call(tool, **args):
    return execute('blender.' + tool, args)
cube = bpy.data.objects['Cube']
top = next(face.index for face in cube.data.polygons if face.normal.z > .9)
assert call('mesh_components', name='Cube', scope='faces')['total'] == 6
assert call('edit_mesh', name='Cube', operation='extrude', indices=[top], offset_vector=[0,0,1])['vertices'] == 12
assert call('edit_mesh', name='Cube', operation='bevel', indices=[0], width=.1, segments=2)['faces'] > 10
before = len(cube.data.vertices)
assert call('edit_mesh', name='Cube', operation='merge', indices=[0,1])['vertices'] == before - 1
rig = call('create_armature', name='Fixture Rig', bones=[
    dict(name='Root', head=[0,0,0], tail=[0,0,1]),
    dict(name='Tip', head=[0,0,1], tail=[0,0,2], parent='Root'),
])
assert rig['bones'] == ['Root','Tip'], rig
assert call('rig_info', name='Fixture Rig')['items'][1]['parent'] == 'Root'
assert [o.name for o in bpy.context.selected_objects] == ['Cube']
weights = [dict(vertex=i, weights=[dict(bone='Root', weight=.2), dict(bone='Tip', weight=.2)])
           for i in range(len(cube.data.vertices))]
assert call('set_skin_weights', name='Cube', armature='Fixture Rig', vertices=weights)['vertices_updated'] == len(weights)
assert call('rig_info', name='Cube')['total'] == 0
assert list(cube.data.vertices[0].groups)[0].weight == .5
call('keyframe_batch', keys=[
    dict(name='Fixture Rig', bone='Root', channel='location_x', frame=1, value=0),
    dict(name='Fixture Rig', bone='Root', channel='location_x', frame=5, value=1),
])
assert call('keyframes', name='Fixture Rig', bone='Root', channel='location_x')['total'] == 2
scene = bpy.context.scene
scene.frame_end = 5
scene.frame_set(1)
glb = root / 'rig.glb'
exported = call('export_animation', objects=['Cube'], file=str(glb))
assert exported['animations'] > 0 and exported['skins'] > 0, exported
raw = glb.read_bytes()
size, = struct.unpack_from('<I', raw, 12)
gltf = json.loads(raw[20:20+size])
assert any(channel['target']['path'] == 'translation'
           for animation in gltf['animations'] for channel in animation['channels'])
fbx = root / 'rig.fbx'
assert call('export_animation', objects=['Cube'], file=str(fbx))['bytes'] > 100
with fbx.open('rb') as stream:
    assert stream.read(18) == b'Kaydara FBX Binary'
assert bpy.context.scene.frame_current == 1
assert [o.name for o in bpy.context.selected_objects] == ['Cube']
existing = set(bpy.data.objects)
assert bpy.ops.import_scene.fbx(filepath=str(fbx)) == {{'FINISHED'}}
imported = [obj for obj in bpy.data.objects if obj not in existing and obj.type == 'ARMATURE']
assert any(obj.animation_data and obj.animation_data.action for obj in imported), imported
material = call('create_material', name='Texture Test', r=.6, g=.4, b=.2)['name']
image = bpy.data.images.new('Fixture Image', width=4, height=4)
image.filepath_raw = str(root / 'texture.png')
image.file_format = 'PNG'
image.save()
loaded = call('set_pbr_texture', name=material, file=image.filepath_raw, channel='normal')
assert loaded['color_space'] == 'Non-Color', loaded
assert call('material_textures', name=material)['items'][0]['status'] == 'available'
(root / 'texture.png').unlink()
assert call('material_textures', name=material)['missing_nodes'] == 1
call('assign_material', name='Cube', material=material)
assert any(issue['code'] == 'missing_material_textures'
           for issue in call('asset_preflight', name='Cube')['findings'])
""", encoding="utf-8")
            subprocess.run([BLENDER, "--background", "--factory-startup", "--python-exit-code", "1",
                            "--python", str(script)], timeout=40, check=True)

    def test_render_worker_can_cancel_without_waiting_for_exit(self):
        from threading import Event, Timer
        cancelled = Event()
        with tempfile.TemporaryDirectory() as directory:
            timer = Timer(.3, cancelled.set)
            timer.start()
            try:
                with self.assertRaisesRegex(RuntimeError, "cancelled"):
                    rah_blender.run_render_worker(Path(sys.executable), ["-c", "import time; time.sleep(30)"],
                                                  Path(directory), 10, cancelled)
            finally:
                timer.cancel()
                timer.join()

    def test_process_reader_routes_cancellation_to_the_requested_call(self):
        from queue import Queue
        from threading import Lock
        requests, active, lock = Queue(), {}, Lock()
        messages = [
            b'{"method":"tools/call","id":4}',
            b'{"method":"tools/call","id":5}',
            b'{"method":"$/cancel","params":{"id":4}}',
            b'{"method":"shutdown","id":6}',
        ]
        with patch.object(rah_blender.sys, "stdin") as stdin:
            stdin.buffer = iter(messages)
            rah_blender.receive_requests(None, requests, active, lock)
        self.assertTrue(active[4].is_set())
        self.assertFalse(active[5].is_set())
        self.assertEqual([requests.get()[0]["id"] for _ in range(3)], [4, 5, 6])
        self.assertEqual(requests.get(), (None, None))

    def test_locate_uses_machine_path_without_launching(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, clear=True, PATH=directory), \
                patch.object(os, "startfile", side_effect=AssertionError):
            executable = Path(directory, "blender.exe")
            executable.touch()
            result = rah_blender.call(BRIDGE, "blender.locate", {})
            self.assertEqual(result["content"][0]["json"]["executable"], str(executable))
            os.environ["RAH_BLENDER_EXE"] = str(Path(directory, "missing.exe"))
            self.assertIsNone(rah_blender.locate()["executable"])

    def test_authoring_without_desktop(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, LOCALAPPDATA=directory), \
                patch.object(os, "startfile", side_effect=AssertionError):
            session = rah_blender.call(BRIDGE, "blender.session", {})["content"][0]["json"]
            self.assertFalse(session["connected"])
            doctor = rah_blender.call(BRIDGE, "blender.doctor", {})["content"][0]["json"]
            self.assertEqual(doctor["session"], session)
            with self.assertRaisesRegex(rah_blender.NotStarted, "3D Viewport"):
                rah_blender.call(BRIDGE, "blender.capture_viewport", {})
            guide = rah_blender.call(BRIDGE, "blender.addon_guide", {})["content"][0]["json"]
            script = Path(directory, guide["filename"])
            script.write_text(guide["python_source"], encoding="utf-8")
            check = "import bpy; assert bpy.ops.rah.hello() == {'FINISHED'}; " + guide["cleanup"]
            subprocess.run([BLENDER, "--background", "--factory-startup", "--python-exit-code", "1",
                            "--python", str(script), "--python-expr", check], timeout=30, check=True)

    def test_viewport_reply_uses_image_content(self):
        png = ("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8"
               "/x8AAwMCAO+a3xsAAAAASUVORK5CYII=")
        payload = {"png": png, "width": 1, "height": 1, "scene": "Scene"}
        with tempfile.TemporaryDirectory() as directory:
            active = Path(directory)
            with patch.object(rah_blender, "active_scene", return_value=active):
                with self.assertRaisesRegex(rah_blender.NotStarted, "updated RAH Bridge"):
                    rah_blender.call(BRIDGE, "blender.capture_viewport", {})
                (active / "viewport-capture").touch()
                (active / "session-info").touch()
                (active / "bridge-v2").touch()
                with patch.object(rah_blender, "exchange", return_value=payload) as exchange:
                    result = rah_blender.call(BRIDGE, "blender.capture_viewport", {"max_size": 512})
                    exchange.assert_called_once_with(active, "blender.capture_viewport", {"max_size": 512})
        self.assertEqual(result["content"], [
            {"type": "json", "json": {"width": 1, "height": 1, "scene": "Scene"}},
            {"type": "image", "media_type": "image/png", "data": png},
        ])
        for invalid in [True, 127, 1025]:
            with self.assertRaises(rah_blender.InvalidInput):
                rah_blender.call(BRIDGE, "blender.capture_viewport", {"max_size": invalid})

    def test_workflow_uses_available_tools_without_launching(self):
        names = {tool["name"] for tool in rah_blender.TOOLS}
        with patch.object(os, "startfile", side_effect=AssertionError):
            for goal in rah_blender.WORKFLOWS:
                result = rah_blender.call(BRIDGE, "blender.workflow", {"goal": goal})["content"][0]["json"]
                self.assertEqual(result["goal"], goal)
                tools = {name for step in result["steps"] for name in step["tools"]}
                self.assertIn("blender.capture_viewport", tools)
                self.assertLessEqual(tools, names)

    def test_transform_batch_rejects_invalid_input(self):
        for changes in ([], [{"name": "Cube"}], [{"name": "Cube", "scale": [True, 1, 1]}],
                        [{"name": "Cube", "location": [0, 0]}],
                        [{"name": "Cube", "scale": [1, 1, 1]}] * 2):
            with self.subTest(changes=changes), self.assertRaises(rah_blender.InvalidInput):
                rah_blender.call(BRIDGE, "blender.transform_batch", {"changes": changes})

    def test_modifier_arguments_are_specific_to_kind(self):
        for args in [{"kind": "bevel", "thickness": 0.2}, {"kind": "solidify", "width": 0.2},
                     {"kind": "subdivision", "levels": 5}, {"kind": "bevel", "segments": 0}]:
            with self.subTest(args=args), self.assertRaises(rah_blender.InvalidInput):
                rah_blender.call(BRIDGE, "blender.add_modifier", {"name": "Cube", **args})

    def test_glb_export_rejects_invalid_paths_and_duplicate_objects(self):
        for file, objects in [("relative.glb", ["Cube"]), (r"C:\temp\asset.gltf", ["Cube"]),
                              (r"C:\temp\asset.glb:stream.glb", ["Cube"]),
                              (r"C:\temp\asset.glb", ["Cube", "Cube"])]:
            with self.subTest(file=file, objects=objects), self.assertRaises(rah_blender.InvalidInput):
                rah_blender.call(BRIDGE, "blender.export_glb", {"file": file, "objects": objects})

    def test_stage_tools_validate_kind_specific_parameters(self):
        for name, args in (
            ("create_camera", {"target": [0, 0, 0], "projection": "orthographic", "lens_mm": 50}),
            ("create_camera", {"target": [0, 0, 0], "ortho_scale": 4}),
            ("create_light", {"kind": "area", "energy": 250}),
            ("create_light", {"kind": "point", "energy": 250, "target": [0, 0, 0]}),
            ("create_light", {"kind": "sun", "energy": 2, "target": [0, 0, 0], "size": 2}),
        ):
            with self.subTest(name=name, args=args), self.assertRaises(rah_blender.InvalidInput):
                rah_blender.call(BRIDGE, "blender." + name, {"name": "Stage", "position": [0, -5, 0], **args})

    def test_render_worker_returns_exit_code_and_enforces_timeout(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            status = rah_blender.run_render_worker(Path(sys.executable), ["-c", "raise SystemExit(7)"], root, 5)
            self.assertEqual(status, 7)
            with self.assertRaisesRegex(TimeoutError, "render timed out"):
                rah_blender.run_render_worker(Path(sys.executable), ["-c", "import time; time.sleep(30)"], root, 1)

    def test_contact_sheet_validates_frame_order_inputs(self):
        for options in ({"frames": [1]}, {"frames": [1, 1.0]}, {"frames": [1, True]},
                        {"frames": [1, 12], "columns": 3}, {"frames": list(range(10))}):
            with self.subTest(options=options), self.assertRaises(rah_blender.InvalidInput):
                rah_blender.call(BRIDGE, "blender.render_contact_sheet",
                                 {"file": r"C:\temp\test.png", **options})

    def test_animation_batch_preserves_shared_actions_and_rolls_back(self):
        with tempfile.TemporaryDirectory() as directory:
            script = Path(directory) / "batch_fixture.py"
            script.write_text(
                "import bpy, runpy\n"
                f"bridge = runpy.run_path({str(Path(__file__).with_name('scene_bridge.py').resolve())!r})\n"
                "execute = bridge['execute']\n"
                "cube = bpy.data.objects['Cube']\n"
                "cube.location.x = 2\n"
                "cube.keyframe_insert(data_path='location', index=0, frame=1)\n"
                "original = cube.animation_data.action\n"
                "original_slot = cube.animation_data.action_slot\n"
                "other = bpy.data.objects.new('Shared', cube.data)\n"
                "bpy.context.scene.collection.objects.link(other)\n"
                "other.animation_data_create().action = original\n"
                "other.animation_data.action_slot = original_slot\n"
                "def key(name, frame, value):\n"
                "    return {'name': name, 'channel': 'location_x', 'frame': frame, 'value': value}\n"
                "def query(name):\n"
                "    return execute('blender.keyframes', {'name': name, 'channel': 'location_x'})['items']\n"
                "result = execute('blender.keyframe_batch', {'keys': [key('Cube',1,5),key('Cube',12,7)]})\n"
                "assert result['actions'][0]['previous_action'] == original.name, result\n"
                "assert [item['value'] for item in query('Cube')] == [5,7]\n"
                "assert [item['value'] for item in query('Shared')] == [2]\n"
                "assert other.animation_data.action == original\n"
                "bridge['active_channelbag'](other.animation_data).fcurves.find('location',index=0).lock = True\n"
                "prior_actions = set(a.name for a in bpy.data.actions)\n"
                "try:\n"
                "    execute('blender.keyframe_batch', {'keys': [key('Cube',20,9),key('Shared',1,6)]})\n"
                "except ValueError as error:\n"
                "    assert 'locked' in str(error), error\n"
                "else:\n"
                "    raise AssertionError('The locked Action was edited')\n"
                "assert [item['value'] for item in query('Cube')] == [5,7]\n"
                "assert [item['value'] for item in query('Shared')] == [2]\n"
                "assert set(a.name for a in bpy.data.actions) == prior_actions\n",
                encoding="utf-8",
            )
            subprocess.run([BLENDER, "--background", "--factory-startup", "--python-exit-code", "1",
                            "--python", str(script)], timeout=30, check=True)

    def test_render_job_ends_when_its_owner_exits(self):
        import ctypes
        from ctypes import wintypes

        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        kernel.OpenProcess.restype = wintypes.HANDLE
        kernel.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
        kernel.WaitForSingleObject.restype = wintypes.DWORD
        kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            marker = root / "worker.pid"
            worker = (
                f"import os, time; from pathlib import Path; "
                f"Path({str(marker)!r}).write_text(str(os.getpid())); time.sleep(30)"
            )
            owner = (
                "import sys; from pathlib import Path; "
                f"sys.path.insert(0, {str(Path(__file__).resolve().parent)!r}); "
                "import rah_blender; "
                f"rah_blender.run_render_worker(Path(sys.executable), ['-c', {worker!r}], Path.cwd(), 30)"
            )
            process = subprocess.Popen([sys.executable, "-B", "-c", owner], cwd=root)
            handle = None
            try:
                for _ in range(100):
                    if marker.is_file() and marker.stat().st_size > 0:
                        break
                    self.assertIsNone(process.poll())
                    time.sleep(0.05)
                handle = kernel.OpenProcess(0x00100000, False, int(marker.read_text()))
                self.assertTrue(handle)
                self.assertEqual(kernel.WaitForSingleObject(handle, 0), 258)
                process.terminate()
                process.wait(timeout=5)
                self.assertEqual(kernel.WaitForSingleObject(handle, 5000), 0)
            finally:
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=5)
                if handle:
                    kernel.CloseHandle(handle)

    def test_uv_check_distinguishes_overlap_from_shared_boundaries(self):
        with tempfile.TemporaryDirectory() as directory:
            script = Path(directory) / "uv_fixture.py"
            script.write_text(
                "import bpy, runpy\n"
                f"check = runpy.run_path({str(Path(__file__).with_name('scene_bridge.py').resolve())!r})['check_uv']\n"
                "triangles = [((0, 0), (.5, 0), (0, .5)), ((0, 0), (0, .5), (.5, 0)),\n"
                "             ((.5, 0), (.5, .5), (0, .5)), ((2, 2), (3, 2), (2, 3)),\n"
                "             ((0, 0), (.1, .1), (.2, .2))]\n"
                "mesh = bpy.data.meshes.new('UV fixture')\n"
                "mesh.from_pydata([(i*2+x, y, 0) for i in range(5) for x, y in ((0,0),(1,0),(0,1))], [],\n"
                "                 [(3*i, 3*i+1, 3*i+2) for i in range(5)])\n"
                "layer = mesh.uv_layers.new(name='First')\n"
                "layer.uv.foreach_set('vector', [value for triangle in triangles for uv in triangle for value in uv])\n"
                "mesh.uv_layers.new(name='Second', do_init=False)\n"
                "args = {'name': 'Fixture', 'uv_map': 'First', 'limit': 2}\n"
                "result = check(mesh, args)\n"
                "assert result['overlap_status'] == 'complete', result\n"
                "assert result['counts'] == {'overlap': 2, 'degenerate': 1, 'outside_tile': 1, 'invalid_coordinates': 0}, result\n"
                "assert result['items'] == [{'face': 0, 'problems': ['overlap']}, {'face': 1, 'problems': ['overlap']}], result\n"
                "assert result['next_offset'] == 2 and result['total'] == 4, result\n"
                "page_two = check(mesh, dict(args, offset=2, check_overlap=False))\n"
                "assert page_two['overlap_status'] == 'disabled' and page_two['counts']['overlap'] == 0, page_two\n"
                "check.__globals__['MAX_UV_PAIR_CHECKS'] = 0\n"
                "limited = check(mesh, args)\n"
                "assert limited['overlap_status'] == 'comparison_limit', limited\n",
                encoding="utf-8",
            )
            subprocess.run([BLENDER, "--background", "--factory-startup", "--python-exit-code", "1",
                            "--python", str(script)], timeout=30, check=True)

    def test_doctor_reports_stale_bridge(self):
        with tempfile.TemporaryDirectory() as directory:
            active = Path(directory)
            (active / "session-info").touch()
            (active / "bridge-v2").touch()
            with (
                patch.object(rah_blender, "active_scene", return_value=active),
                patch.object(rah_blender, "exchange", return_value={"connected": True}),
            ):
                session = rah_blender.call(BRIDGE, "blender.doctor", {})["content"][0]["json"]["session"]
            self.assertTrue(session["connected"])
            self.assertFalse(session["bridge_current"])
            self.assertIn("Text Editor", session["instructions"])

    def test_prepared_addon_connects_and_disconnects(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, LOCALAPPDATA=directory):
            setup = rah_blender.call(BRIDGE, "blender.prepare_bridge", {})["content"][0]["json"]
            script = Path(setup["file"])
            self.assertEqual(script.read_text(encoding="utf-8"), BRIDGE)
            env = dict(os.environ, BLENDER_USER_SCRIPTS=str(Path(directory) / "scripts"),
                       BLENDER_USER_CONFIG=str(Path(directory) / "config"))
            check = (
                "import bpy, os, runpy, sys; from pathlib import Path; "
                f"assert bpy.ops.preferences.addon_install(filepath={str(script)!r}) == {{'FINISHED'}}; "
                "assert bpy.ops.preferences.addon_enable(module='rah_blender_bridge') == {'FINISHED'}; "
                "root = Path(os.environ['LOCALAPPDATA']) / 'rah' / 'blender'; "
                "assert bpy.types.RAH_PT_bridge.bl_category == 'RAH'; "
                "assert not list(root.glob('scene-*/ready')); "
                "assert bpy.ops.rah.toggle_connection() == {'FINISHED'}; "
                "assert len(list(root.glob('scene-*/bridge-v2'))) == 1; "
                "assert bpy.ops.rah.toggle_connection() == {'FINISHED'}; "
                "assert not list(root.glob('scene-*/ready')); "
                "assert bpy.ops.rah.toggle_connection() == {'FINISHED'}; "
                "bpy.context.scene.name = 'Unsaved edits'; "
                "previous, = root.glob('scene-*/ready'); "
                "sys._rah_blender_bridge_version = (0, 2, 0); "
                f"runpy.run_path({str(script)!r}, run_name='__main__'); "
                "updated, = root.glob('scene-*/ready'); "
                "assert updated != previous and not previous.exists(); "
                "assert bpy.context.scene.name == 'Unsaved edits'; "
                "assert bpy.ops.preferences.addon_disable(module='rah_blender_bridge') == {'FINISHED'}; "
                "assert not list(root.glob('scene-*/ready')); "
                "assert not hasattr(bpy.types, 'RAH_PT_bridge')"
            )
            subprocess.run([BLENDER, "--background", "--factory-startup", "--python-exit-code", "1",
                            "--python-expr", check], env=env, timeout=30, check=True)

    def test_rpc_in_a_fresh_scene(self):
        with tempfile.TemporaryDirectory() as directory:
            env = dict(os.environ, LOCALAPPDATA=directory)
            root = Path(directory)
            bridge_script = root / "scene_bridge.py"
            bridge_script.write_text(BRIDGE, encoding="utf-8")
            # In background mode Blender does not run its UI timer loop.
            # Drive the same callback explicitly for this isolated scene.
            pump = (
                "import os, sys, time\nfrom pathlib import Path\n"
                "deadline = time.monotonic() + 45\n"
                "while time.monotonic() < deadline and not "
                "(Path(os.environ['LOCALAPPDATA']) / 'stop').exists():\n"
                "    time.sleep(sys._rah_blender_timer())\n"
            )
            with subprocess.Popen([BLENDER, "--background", "--factory-startup", "--python-exit-code",
                                   "1", "--python", str(bridge_script),
                                   "--python-expr", "import bpy; bpy.data.objects['Cube'].modifiers.new('Triangulate', 'TRIANGULATE')",
                                   "--python-expr", pump], env=env, stdout=subprocess.PIPE,
                                  stderr=subprocess.STDOUT) as blender:
                try:
                    for _ in range(400):
                        if list(root.glob("rah/blender/scene-*/ready")) or blender.poll() is not None:
                            break
                        time.sleep(0.05)
                    self.assertIsNone(blender.poll(), blender.stdout.read() if blender.poll() is not None else "")
                    self.assertTrue(list(root.glob("rah/blender/scene-*/ready")))
                    def call(tool_name, **args):
                        return "tools/call", {"name": "blender." + tool_name, "arguments": args}

                    messages = [("initialize", {"config": {"bridge": BRIDGE}}),
                                call("create", shape="cube", name="Cube"),
                                call("list", scope="selection"),
                                call("move", name="Cube.001", x=1, y=-2, z=3.5),
                                call("inspect", name="Cube.001"),
                                call("move", name="Cube.001", x=True, y=0, z=0),
                                call("create", shape="unexpected", name="bad"),
                                call("inspect", name="absent"), call("session")]
                    def add(tool_name, **args):
                        messages.append(call(tool_name, **args))
                        return len(messages) - 1

                    box = {"name": "Cube.001"}
                    checks = {
                        "doctor": add("doctor"),
                        "capture": add("capture_viewport"),
                        "view": add("set_view", angle="front"),
                        "scene": add("scene_info"),
                        "objects": add("scene_objects", object_type="MESH", limit=1),
                        "page": add("scene_objects", object_type="MESH", offset=1, limit=1),
                        "mesh": add("mesh_info", **box),
                        "rotate": add("rotate", **box, x=0, y=0, z=45),
                        "scale": add("scale", **box, x=2, y=1, z=1),
                        "parent": add("reparent", **box, parent="Cube"),
                        "cycle": add("reparent", name="Cube", parent="Cube.001"),
                        "unparent": add("reparent", **box),
                        "select": add("select", **box),
                        "selection": add("list", scope="selection"),
                        "material": add("create_material", name="Red", r=1, g=0.2, b=0),
                        "assign": add("assign_material", **box, material="Red"),
                        "assigned": add("mesh_info", **box),
                        "ready_asset": add("asset_preflight", **box, triangle_budget=12, require_uv=True,
                                           closed_surface=True),
                        "over_budget": add("asset_preflight", **box, triangle_budget=10),
                        "evaluated": add("asset_preflight", name="Cube"),
                        "base": add("asset_preflight", name="Cube", evaluated=False),
                        "materials": add("materials"),
                        "range": add("set_playback_range", start=0, end=24),
                        "bad_range": add("set_playback_range", start=10, end=2),
                        "key1": add("set_keyframe", **box, channel="rotation_z", frame=1, value=45),
                        "key2": add("set_keyframe", **box, channel="rotation_z", frame=12.5, value=90),
                        "keys": add("keyframes", **box, channel="rotation_z", offset=1),
                        "frame": add("set_current_frame", frame=12.5),
                        "animated": add("inspect", **box),
                        "bad_limit": add("scene_objects", limit=True),
                    }
                    add("create", shape="plane", name="OpenPlane")
                    checks["open"] = add("asset_preflight", name="OpenPlane", closed_surface=True)
                    checks["bad_boolean"] = add("asset_preflight", **box, require_uv="yes")
                    checks["batch"] = add("transform_batch", changes=[
                        {"name": "OpenPlane", "location": [3, 2, 1], "rotation_degrees": [0, 0, 30]},
                        {"name": "Cube", "scale": [2, 1, 1]},
                    ])
                    checks["bad_batch"] = add("transform_batch", changes=[
                        {"name": "OpenPlane", "location": [9, 8, 7]},
                        {"name": "Missing", "scale": [3, 3, 3]},
                    ])
                    checks["after_batch"] = add("inspect", name="OpenPlane")
                    add("reparent", name="OpenPlane", parent="Cube")
                    checks["overflow_batch"] = add("transform_batch", changes=[
                        {"name": "Cube", "scale": [1e25, 1e25, 1e25]},
                        {"name": "OpenPlane", "scale": [1e25, 1e25, 1e25]},
                    ])
                    checks["rollback_parent"] = add("inspect", name="Cube")
                    checks["rollback_child"] = add("inspect", name="OpenPlane")
                    checks["bevel"] = add("add_modifier", name="Cube.001", kind="bevel",
                                         modifier_name="Round corners", width=0.1, segments=3)
                    checks["mod_base"] = add("mesh_info", **box)
                    checks["mod_eval"] = add("asset_preflight", **box)
                    checks["subdivision"] = add("add_modifier", **box, kind="subdivision", levels=1)
                    checks["stack"] = add("modifiers", **box, limit=1)
                    checks["stack_page"] = add("modifiers", **box, offset=1)
                    checks["solidify"] = add("add_modifier", name="OpenPlane", kind="solidify", thickness=0.2)
                    checks["solid_mesh"] = add("asset_preflight", name="OpenPlane", closed_surface=True)
                    checks["wrong_modifier_object"] = add("add_modifier", name="Camera", kind="bevel")
                    destination = root / "test delivery 測試.glb"
                    budget_file = root / "over-budget.glb"
                    existing_file = root / "existing.glb"
                    existing_file.write_bytes(b"existing contents")
                    checks["export"] = add("export_glb", objects=[box["name"]], file=str(destination))
                    checks["export_selection"] = add("list", scope="selection")
                    checks["export_budget"] = add("export_glb", objects=[box["name"]], file=str(budget_file),
                                                  triangle_budget=1)
                    checks["export_budget_selection"] = add("list", scope="selection")
                    checks["export_existing"] = add("export_glb", objects=[box["name"]], file=str(existing_file))
                    checks["projection"] = add("project_uv", name="OpenPlane", uv_map="RAH Planar",
                                               plane="xy", margin=0.1, activate=False)
                    checks["plane_uv_info"] = add("uv_info", name="OpenPlane")
                    checks["plane_uv"] = add("uv_check", name="OpenPlane", uv_map="RAH Planar")
                    checks["plane_tile"] = add("uv_check", name="OpenPlane", uv_map="RAH Planar", tile_u=1)
                    checks["duplicate_uv"] = add("project_uv", name="OpenPlane", uv_map="RAH Planar", plane="xy")
                    checks["edge_on_uv"] = add("project_uv", name="OpenPlane", uv_map="Edge On", plane="xz")
                    checks["camera"] = add("create_camera", name="Review Camera", position=[0, -6, 0],
                                          target=[0, 0, 0], lens_mm=42)
                    checks["ortho_camera"] = add("create_camera", name="Ortho Camera", position=[0, 0, 6],
                                                target=[0, 0, 0], projection="orthographic", ortho_scale=5,
                                                make_active=True)
                    checks["bad_aim"] = add("create_camera", name="Invalid Camera", position=[0, 0, 0],
                                           target=[0, 0, 0])
                    checks["light"] = add("create_light", name="Key Light", kind="area", position=[0, -5, 0],
                                         target=[0, 0, 0], energy=350, color=[1, 0.8, 0.6], size=3)
                    checks["point"] = add("create_light", name="Fill Light", kind="point",
                                         position=[2, -4, 2], energy=150)
                    checks["active_camera"] = add("activate_camera", name="Review Camera")
                    checks["bad_camera"] = add("activate_camera", name="Cube")
                    checks["stage"] = add("stage_info", limit=2)
                    checks["stage_tail"] = add("stage_info", offset=2)
                    checks["stage_selection"] = add("list", scope="selection")
                    preview = root / "test preview.png"
                    checks["render"] = add("render_preview", file=str(preview), camera="Ortho Camera",
                                           max_size=128, samples=1, frame=4.25)
                    sheet = root / "test contact sheet.png"
                    checks["contact_sheet"] = add("render_contact_sheet", file=str(sheet), camera="Ortho Camera",
                                                  frames=[1, 12.5, 6], columns=2, max_size=256, samples=1)
                    checks["render_selection"] = add("list", scope="selection")
                    checks["render_stage"] = add("stage_info", limit=1)
                    checks["scene_after_render"] = add("scene_info")
                    checks["render_session"] = add("session")
                    checks["render_collision"] = add("render_preview", file=str(preview), max_size=128, samples=1)
                    checks["render_camera_error"] = add("render_preview", file=str(root / "absent.png"),
                                                       camera="Missing Camera", max_size=128, samples=1)
                    checks["before_animation"] = add("animation_info", **box)
                    checks["batch_keys"] = add("keyframe_batch", keys=[
                        {"name": box["name"], "channel": "rotation_z", "frame": 12.5,
                         "value": 80, "interpolation": "linear"},
                        {"name": "OpenPlane", "channel": "location_x", "frame": 8,
                         "value": 6, "interpolation": "constant"},
                    ])
                    checks["after_animation"] = add("animation_info", **box)
                    checks["batch_rotation_keys"] = add("keyframes", **box, channel="rotation_z", offset=1)
                    checks["batch_location_keys"] = add("keyframes", name="OpenPlane", channel="location_x")
                    sequence = root / "review-sequence"
                    checks["sequence"] = add("render_sequence", directory=str(sequence), frames=[1, 12.5],
                                             max_size=128, samples=1)
                    bake = root / "baked-color.png"
                    checks["bake"] = add("bake_texture", name=box["name"], file=str(bake), size=128,
                                         bake_pass="diffuse_color")
                    checks["bake_normal"] = add("bake_texture", name=box["name"],
                                                file=str(root / "baked-normal.png"), size=128,
                                                bake_pass="normal")
                    checks["bake_ao"] = add("bake_texture", name=box["name"],
                                            file=str(root / "baked-ao.png"), size=128,
                                            bake_pass="ambient_occlusion")
                    messages.append(("shutdown", {}))
                    payload = "".join(json.dumps({"jsonrpc": "2.0", "id": i, "method": method,
                                                  "params": params}) + "\n"
                                      for i, (method, params) in enumerate(messages))
                    adapter = Path(__file__).with_name("rah_blender.py")
                    proc = subprocess.run([sys.executable, "-I", "-B", str(adapter)], input=payload,
                                          capture_output=True, text=True, timeout=40, env=env, check=True)
                    replies = [json.loads(line) for line in proc.stdout.splitlines()]
                    def result(i):
                        return replies[i]["result"]["content"][0]["json"]

                    self.assertIn("blender.addon_guide", [t["name"] for t in replies[0]["result"]["tools"]])
                    self.assertEqual(result(1)["name"], "Cube.001")
                    self.assertEqual(result(2), ["Cube.001"])
                    self.assertEqual(result(3), result(4))
                    self.assertEqual(result(4)["position"], [1, -2, 3.5])
                    for i in (5, 6):
                        self.assertEqual(replies[i]["error"]["data"]["kind"], "invalid_input")
                    self.assertIn("absent", replies[7]["error"]["message"])
                    self.assertTrue(result(8)["connected"])
                    self.assertEqual(Path(result(8)["executable"]), Path(BLENDER))
                    self.assertEqual(result(8)["scene"], "Scene")
                    self.assertEqual(result(8)["file"], "")
                    def checked(key):
                        reply = replies[checks[key]]
                        self.assertNotIn("error", reply, reply.get("error"))
                        return result(checks[key])

                    self.assertTrue(checked("doctor")["session"]["bridge_current"])
                    self.assertTrue(checked("doctor")["session"]["viewport_capture_supported"])
                    self.assertTrue(checked("doctor")["session"]["asset_review_supported"])
                    self.assertTrue(checked("doctor")["session"]["transform_batch_supported"])
                    self.assertTrue(checked("doctor")["session"]["modifier_tools_supported"])
                    self.assertTrue(checked("doctor")["session"]["glb_export_supported"])
                    self.assertTrue(checked("doctor")["session"]["uv_tools_supported"])
                    self.assertTrue(checked("doctor")["session"]["staging_tools_supported"])
                    self.assertTrue(checked("doctor")["session"]["preview_render_supported"])
                    self.assertTrue(checked("doctor")["session"]["animation_tools_supported"])
                    for key in ("capture", "view"):
                        self.assertIn("require Blender desktop", replies[checks[key]]["error"]["message"])
                    self.assertEqual(checked("scene")["object_count"], 4)
                    self.assertEqual(checked("objects")["next_offset"], 1)
                    self.assertEqual(checked("page")["items"][0]["name"], "Cube.001")
                    mesh = checked("mesh")
                    self.assertEqual((mesh["vertices"], mesh["edges"], mesh["faces"], mesh["triangles"]),
                                     (8, 12, 6, 12))
                    self.assertAlmostEqual(checked("rotate")["rotation_degrees"][2], 45, places=4)
                    self.assertEqual(checked("scale")["scale"], [2, 1, 1])
                    self.assertEqual(checked("parent")["parent"], "Cube")
                    self.assertEqual(checked("parent")["position"], result(4)["position"])
                    self.assertEqual(checked("unparent")["position"], result(4)["position"])
                    self.assertIsNone(checked("unparent")["parent"])
                    self.assertIn("descendant", replies[checks["cycle"]]["error"]["message"])
                    self.assertEqual(checked("select")["name"], box["name"])
                    self.assertEqual(checked("selection"), [box["name"]])
                    self.assertEqual(checked("material")["name"], "Red")
                    self.assertEqual(checked("assign")["material"], "Red")
                    self.assertEqual(checked("assigned")["materials"], ["Red"])
                    self.assertEqual(checked("ready_asset")["status"], "pass")
                    self.assertEqual(checked("over_budget")["status"], "blocked")
                    self.assertIn({"code": "triangle_budget_exceeded", "severity": "blocker",
                                   "actual": 12, "limit": 10}, checked("over_budget")["findings"])
                    self.assertEqual(checked("evaluated")["faces"], 12)
                    self.assertEqual(checked("base")["faces"], 6)
                    self.assertIn({"code": "boundary_edges", "severity": "blocker", "count": 4,
                                   "indices": [0, 1, 2, 3]}, checked("open")["findings"])
                    self.assertEqual(replies[checks["bad_boolean"]]["error"]["data"]["kind"], "invalid_input")
                    batch = checked("batch")
                    self.assertEqual(batch["count"], 2)
                    self.assertFalse(batch["undo_step"])
                    self.assertEqual(batch["changes"][0]["before"]["location"], [0, 0, 0])
                    self.assertEqual(batch["changes"][0]["after"]["location"], [3, 2, 1])
                    self.assertAlmostEqual(batch["changes"][0]["after"]["rotation_degrees"][2], 30, places=4)
                    self.assertEqual(batch["changes"][1]["after"]["scale"], [2, 1, 1])
                    self.assertIn("Missing", replies[checks["bad_batch"]]["error"]["message"])
                    self.assertEqual(checked("after_batch")["position"], [3, 2, 1])
                    self.assertIn("non-finite world matrix", replies[checks["overflow_batch"]]["error"]["message"])
                    self.assertEqual(checked("rollback_parent")["scale"], [2, 1, 1])
                    self.assertEqual(checked("rollback_child")["scale"], [1, 1, 1])
                    self.assertEqual(checked("rollback_child")["position"], [3, 2, 1])
                    bevel = checked("bevel")["modifier"]
                    self.assertEqual(bevel["name"], "Round corners")
                    self.assertEqual(bevel["settings"]["segments"], 3)
                    self.assertAlmostEqual(bevel["settings"]["width"], 0.1, places=5)
                    self.assertEqual(checked("mod_base")["triangles"], 12)
                    self.assertGreater(checked("mod_eval")["triangles"], 12)
                    self.assertEqual(checked("subdivision")["modifier"]["settings"]["render_levels"], 1)
                    self.assertEqual(checked("stack")["next_offset"], 1)
                    self.assertEqual(checked("stack")["items"], [bevel])
                    self.assertEqual(checked("stack_page")["items"][0]["type"], "SUBSURF")
                    self.assertAlmostEqual(checked("solidify")["modifier"]["settings"]["thickness"], 0.2, places=5)
                    self.assertEqual(checked("solid_mesh")["triangles"], 12)
                    self.assertNotIn("boundary_edges", [finding["code"] for finding in checked("solid_mesh")["findings"]])
                    self.assertIn("not a mesh", replies[checks["wrong_modifier_object"]]["error"]["message"])
                    exported = checked("export")
                    self.assertEqual(exported["objects"], [box["name"]])
                    self.assertEqual(exported["mesh_nodes"], 1)
                    self.assertGreater(exported["triangles"], 12)
                    data = destination.read_bytes()
                    self.assertEqual(exported["bytes"], len(data))
                    size, = struct.unpack_from("<I", data, offset=12)
                    gltf = json.loads(data[20:20 + size])
                    self.assertEqual([node["name"] for node in gltf["nodes"] if "mesh" in node], [box["name"]])
                    self.assertFalse(gltf.get("animations"))
                    self.assertEqual(checked("export_selection"), ["OpenPlane"])
                    self.assertEqual(checked("export_budget_selection"), ["OpenPlane"])
                    self.assertIn("over the budget", replies[checks["export_budget"]]["error"]["message"])
                    self.assertFalse(budget_file.exists())
                    self.assertIn("already exists", replies[checks["export_existing"]]["error"]["message"])
                    self.assertEqual(existing_file.read_bytes(), b"existing contents")
                    self.assertFalse(list(root.glob(".rah-export-*")))
                    self.assertEqual(checked("projection")["uv_map"], "RAH Planar")
                    self.assertFalse(checked("projection")["undo_step"])
                    uv_layers = checked("plane_uv_info")["items"]
                    self.assertEqual([(layer["name"], layer["active"], layer["render"]) for layer in uv_layers],
                                     [("UVMap", True, True), ("RAH Planar", False, False)])
                    self.assertEqual(checked("plane_uv")["overlap_status"], "complete")
                    self.assertEqual(checked("plane_uv")["total"], 0)
                    self.assertEqual(checked("plane_tile")["counts"]["outside_tile"], 1)
                    self.assertIn("already exists", replies[checks["duplicate_uv"]]["error"]["message"])
                    self.assertIn("no area", replies[checks["edge_on_uv"]]["error"]["message"])
                    camera = checked("camera")
                    self.assertEqual(camera["active_camera"], "Camera")
                    self.assertEqual(camera["object"]["settings"]["lens_mm"], 42)
                    self.assertAlmostEqual(camera["object"]["forward"][1], 1, places=5)
                    self.assertEqual(checked("ortho_camera")["active_camera"], "Ortho Camera")
                    self.assertEqual(checked("ortho_camera")["object"]["settings"]["ortho_scale"], 5)
                    self.assertIn("must be different", replies[checks["bad_aim"]]["error"]["message"])
                    light = checked("light")["object"]
                    self.assertEqual(light["settings"]["size"], 3)
                    self.assertEqual(light["settings"]["energy"], 350)
                    self.assertAlmostEqual(light["forward"][1], 1, places=5)
                    self.assertEqual(checked("point")["object"]["settings"]["kind"], "point")
                    self.assertEqual(checked("active_camera")["active_camera"], "Review Camera")
                    self.assertIn("not a camera", replies[checks["bad_camera"]]["error"]["message"])
                    stage = checked("stage")
                    self.assertEqual(stage["total"], 6)
                    self.assertEqual(stage["next_offset"], 2)
                    self.assertEqual(stage["active_camera"], "Review Camera")
                    self.assertIn("Review Camera", [obj["name"] for obj in checked("stage_tail")["items"]])
                    self.assertEqual(checked("stage_selection"), ["OpenPlane"])
                    rendered = checked("render")
                    self.assertEqual(rendered["camera"], "Ortho Camera")
                    self.assertEqual(rendered["engine"], "cycles_cpu")
                    self.assertEqual(rendered["frame"], 4.25)
                    self.assertEqual((rendered["width"], rendered["height"]), (128, 72))
                    png = preview.read_bytes()
                    self.assertEqual(struct.unpack(">II", png[16:24]), (128, 72))
                    self.assertEqual(rendered["bytes"], len(png))
                    contact = checked("contact_sheet")
                    self.assertEqual(contact["frames"], [1, 12.5, 6])
                    self.assertEqual((contact["columns"], contact["rows"]), (2, 2))
                    self.assertEqual((contact["width"], contact["height"]), (256, 144))
                    self.assertEqual(struct.unpack(">II", sheet.read_bytes()[16:24]), (256, 144))
                    self.assertEqual(checked("render_selection"), ["OpenPlane"])
                    self.assertEqual(checked("render_stage")["active_camera"], "Review Camera")
                    self.assertEqual(checked("render_stage")["resolution"], stage["resolution"])
                    self.assertEqual(checked("scene_after_render")["frame"], 12.5)
                    self.assertEqual(checked("render_session")["file"], "")
                    self.assertIn("already exists", replies[checks["render_collision"]]["error"]["message"])
                    self.assertIn("Choose a camera", replies[checks["render_camera_error"]]["error"]["message"])
                    self.assertFalse((root / "absent.png").exists())
                    self.assertFalse(list(root.glob(".rah-render-*")))
                    before = checked("before_animation")
                    after = checked("after_animation")
                    batch_keys = checked("batch_keys")
                    self.assertEqual(batch_keys["count"], 2)
                    self.assertEqual(batch_keys["actions"][0]["previous_action"], before["action"])
                    self.assertNotEqual(before["action"], after["action"])
                    self.assertEqual(after["items"][0]["frame_range"], [1, 12.5])
                    rotation = checked("batch_rotation_keys")
                    self.assertEqual(rotation["total"], 2)
                    self.assertAlmostEqual(rotation["items"][0]["value"], 80, places=4)
                    self.assertEqual(rotation["items"][0]["interpolation"], "LINEAR")
                    self.assertEqual(checked("batch_location_keys")["items"],
                                     [{"frame": 8, "value": 6, "interpolation": "CONSTANT"}])
                    frames = checked("sequence")["frames"]
                    self.assertEqual([frame["frame"] for frame in frames], [1, 12.5])
                    self.assertEqual(json.loads((sequence / "manifest.json").read_text())["frames"], frames)
                    self.assertTrue(all((sequence / frame["file"]).is_file() for frame in frames))
                    self.assertEqual(checked("bake")["bake_pass"], "diffuse_color")
                    self.assertEqual(struct.unpack(">II", bake.read_bytes()[16:24]), (128, 128))
                    self.assertEqual(checked("bake_normal")["bake_pass"], "normal")
                    self.assertEqual(checked("bake_ao")["bake_pass"], "ambient_occlusion")
                    self.assertIn("Red", [item["name"] for item in checked("materials")["items"]])
                    self.assertEqual(checked("range")["start"], 0)
                    self.assertEqual(checked("range")["end"], 24)
                    self.assertIn("Playback start", replies[checks["bad_range"]]["error"]["message"])
                    self.assertEqual(checked("key1")["value"], 45)
                    self.assertEqual(checked("key2")["value"], 90)
                    keys = checked("keys")
                    self.assertEqual(keys["total"], 2)
                    self.assertEqual(keys["items"][0]["frame"], 12.5)
                    self.assertAlmostEqual(keys["items"][0]["value"], 90, places=4)
                    self.assertEqual(checked("frame")["frame"], 12.5)
                    self.assertAlmostEqual(checked("animated")["rotation_degrees"][2], 90, places=4)
                    self.assertEqual(replies[checks["bad_limit"]]["error"]["data"]["kind"], "invalid_input")
                    self.assertEqual(replies[-1]["result"], {})
                finally:
                    (root / "stop").touch()
                    try:
                        blender.wait(timeout=8)
                    except subprocess.TimeoutExpired:
                        blender.kill()
                        blender.wait()
                self.assertEqual(blender.returncode, 0, blender.stdout.read())

    def test_lazy_launch_and_reuse(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, LOCALAPPDATA=directory):
            scene = Path(directory) / "scene"
            with patch.object(rah_blender, "active_scene", side_effect=[None, scene, scene]), \
                    patch.object(os, "startfile") as start:
                self.assertEqual(rah_blender.desktop_scene(BRIDGE), scene)
                self.assertEqual(rah_blender.desktop_scene(BRIDGE), scene)
                start.assert_called_once()
                self.assertEqual(start.call_args.args, (str(BLENDER),))


if __name__ == "__main__":
    unittest.main()
