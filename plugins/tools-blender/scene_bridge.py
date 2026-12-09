"""Install as an add-on or run in Blender's Text Editor on Windows."""
bl_info = {
    "name": "RAH Bridge",
    "version": (0, 12, 0),
    "blender": (5, 3, 0),
    "location": "3D Viewport > Sidebar > RAH",
    "description": "Connect this Blender session to RAH",
    "category": "3D View",
}

import atexit
from array import array
from base64 import b64encode
from contextlib import contextmanager
import json
import math
import os
from pathlib import Path
import struct
import sys
import tempfile
import time

import bpy
import bmesh
import imbuf
from bpy_extras.anim_utils import action_ensure_channelbag_for_slot, action_get_channelbag_for_slot
from mathutils import Euler, Matrix, Vector

PRIMITIVES = {
    "cube": "primitive_cube_add", "sphere": "primitive_uv_sphere_add",
    "cylinder": "primitive_cylinder_add", "plane": "primitive_plane_add",
    "cone": "primitive_cone_add",
}
BRIDGE_VERSION = bl_info["version"]
VIEWPORT_CAPTURE = "blender.capture_viewport"
TRANSFORM_BATCH = "blender.transform_batch"
EXPORT_GLB = "blender.export_glb"
EXPORT_ANIMATION = "blender.export_animation"
RENDER_PREVIEW = "blender.render_preview"
MAX_VIEWPORT_REPLY = 3 * 1024 * 1024
MODIFIER_TYPES = {"bevel": ("BEVEL", "Bevel"), "solidify": ("SOLIDIFY", "Solidify"),
                  "subdivision": ("SUBSURF", "Subdivision")}
MODIFIER_PROPERTIES = {
    "BEVEL": ("width", "segments", "limit_method"),
    "SOLIDIFY": ("thickness", "offset"),
    "SUBSURF": ("levels", "render_levels", "subdivision_type"),
}
UV_EPSILON = 1e-9
MAX_UV_TRIANGLES = 50000
MAX_UV_PAIR_CHECKS = 150000


def inspect_object(obj):
    return {"name": obj.name, "type": obj.type, "position": list(obj.matrix_world.translation),
            "rotation_degrees": [math.degrees(angle) for angle in obj.matrix_world.to_euler("XYZ")],
            "scale": list(obj.scale), "parent": obj.parent.name if obj.parent else None}


def page(items, args):
    offset = args.get("offset", 0)
    end = offset + args.get("limit", 50)
    return {"items": items[offset:end], "total": len(items), "offset": offset,
            "next_offset": end if end < len(items) else None}


def current_frame(scene):
    return scene.frame_current + scene.frame_subframe


def frames(scene):
    return {"frame": current_frame(scene), "start": scene.frame_start, "end": scene.frame_end,
            "fps": scene.render.fps / scene.render.fps_base}


def require_object_mode():
    if bpy.context.mode != "OBJECT":
        raise ValueError("Switch Blender to Object Mode before using this tool")


def require_mesh(obj):
    if obj.type != "MESH":
        raise ValueError("Object is not a mesh: " + obj.name)
    if obj.data.is_editmode:
        raise ValueError("Leave Mesh Edit Mode to query or modify the saved mesh data")
    return obj.data


def scene_object(scene, name):
    obj = scene.objects.get(name)
    if obj is None:
        raise ValueError("Object not found in the current scene: " + name)
    return obj


def reparent(scene, obj, args):
    require_object_mode()
    if obj.parent and obj.parent_type != "OBJECT":
        raise ValueError("Reparent supports objects with ordinary object parenting")
    parent = scene_object(scene, args["parent"]) if "parent" in args else None
    if parent == obj.parent:
        return
    ancestor = parent
    while ancestor is not None:
        if ancestor == obj:
            raise ValueError("An object cannot be parented to itself or a descendant")
        ancestor = ancestor.parent
    if obj.constraints:
        raise ValueError("Reparent requires an object without transform constraints")
    world = obj.matrix_world.copy()
    if parent is None:
        # Clearing the parent requires a world matrix representable as local TRS.
        location, rotation, scale = world.decompose()
        rebuilt = Matrix.LocRotScale(location, rotation, scale)
        if any(not math.isclose(world[i][j], rebuilt[i][j], abs_tol=1e-5, rel_tol=1e-5)
               for i in range(3) for j in range(3)):
            raise ValueError("Cannot clear this parent while preserving the sheared world transform")
        obj.parent = None
        obj.matrix_parent_inverse = Matrix.Identity(4)
        obj.matrix_world = world
    else:
        inherited = obj.parent.matrix_world @ obj.matrix_parent_inverse if obj.parent else Matrix.Identity(4)
        inverse = parent.matrix_world.inverted() @ inherited
        obj.parent = parent
        obj.parent_type = "OBJECT"
        obj.matrix_parent_inverse = inverse


def keyframe_channel(channel):
    kind, axis = channel.split("_")
    path = "rotation_euler" if kind == "rotation" else kind
    return path, "xyz".index(axis)


def channel_owner(obj, args):
    if "bone" not in args:
        return obj
    bone = obj.pose.bones.get(args["bone"]) if obj.type == "ARMATURE" else None
    if bone is None:
        raise ValueError("Bone not found on the specified armature: " + args["bone"])
    return bone


def active_channelbag(animation):
    if animation and animation.action and animation.action_slot:
        return action_get_channelbag_for_slot(animation.action, animation.action_slot)
    return None


def keyframe(obj, args, write):
    path, index = keyframe_channel(args["channel"])
    rotation = path == "rotation_euler"
    if write:
        require_object_mode()
        if rotation and obj.rotation_mode in {"QUATERNION", "AXIS_ANGLE"}:
            raise ValueError("Set the object's rotation mode to Euler before keying an Euler channel")
        value = math.radians(args["value"]) if rotation else args["value"]
        channel = getattr(obj, path)
        old_value = channel[index]
        inserted = False
        try:
            channel[index] = value
            inserted = obj.keyframe_insert(data_path=path, index=index, frame=args["frame"])
        finally:
            if not inserted or args["frame"] != current_frame(bpy.context.scene):
                channel[index] = old_value
        if not inserted:
            raise ValueError("Blender could not insert the requested keyframe")
        return {key: args[key] for key in ("name", "channel", "frame", "value")}
    bag = active_channelbag(obj.animation_data)
    owner = channel_owner(obj, args)
    full_path = owner.path_from_id(path) if owner != obj else path
    curve = bag.fcurves.find(full_path, index=index) if bag else None
    items = [{"frame": float(point.co.x),
              "value": math.degrees(point.co.y) if rotation else float(point.co.y),
              "interpolation": point.interpolation} for point in curve.keyframe_points] if curve else []
    return page(items, args)


def animation_info(obj, args):
    animation = obj.animation_data
    bag = active_channelbag(animation)
    curves = []
    if bag is not None:
        for curve in bag.fcurves:
            count = len(curve.keyframe_points)
            samples = len(curve.sampled_points)
            curves.append({"data_path": curve.data_path, "array_index": curve.array_index,
                           "keyframes": count, "samples": samples,
                           "frame_range": list(curve.range()) if count or samples else None,
                           "muted": curve.mute, "locked": curve.lock})
    curves.sort(key=lambda entry: (entry["data_path"], entry["array_index"]))
    return {"name": obj.name, "action": animation.action.name if animation and animation.action else None,
            "slot": animation.action_slot.identifier if animation and animation.action_slot else None,
            "nla_tracks": len(animation.nla_tracks) if animation else 0,
            "drivers": len(animation.drivers) if animation else 0, **page(curves, args)}


def plan_keyframes(context, keys):
    require_object_mode()
    originals = {}
    edits = []
    for key in keys:
        obj = scene_object(context.scene, key["name"])
        owner = channel_owner(obj, key)
        path, index = keyframe_channel(key["channel"])
        if not obj.is_editable or obj.name not in context.view_layer.objects or owner.is_property_readonly(path):
            raise ValueError(f"{obj.name}.{path} must be editable in the active view layer")
        if path == "rotation_euler" and owner.rotation_mode in {"QUATERNION", "AXIS_ANGLE"}:
            raise ValueError("Batch rotation keys require Euler mode: " + obj.name)
        full_path = owner.path_from_id(path) if owner != obj else path
        animation = obj.animation_data
        if animation and (animation.use_tweak_mode or animation.drivers.find(full_path, index=index)):
            raise ValueError(f"Leave NLA Tweak Mode and choose an undriven channel: {obj.name}.{path}")
        if obj not in originals:
            originals[obj] = ((animation.action, animation.action_slot, animation.last_slot_identifier)
                              if animation else None)
        edits.append((obj, full_path, index, key))
    return originals, edits


def keyframe_batch(context, keys):
    originals, edits = plan_keyframes(context, keys)
    label = "RAH Keyframe Batch"
    undo_step = begin_scene_edit(context, label)
    copies = []
    staged = {}
    published = []
    archived = []
    try:
        for obj, previous in originals.items():
            old, old_slot, _ = previous or (None, None, None)
            action = old.copy() if old is not None else bpy.data.actions.new(obj.name + " Action")
            copies.append(action)
            if old is not None:
                action.name = old.name + " RAH Edit"
                action.use_fake_user = False
            slot = next((slot for slot in action.slots if old_slot and slot.identifier == old_slot.identifier), None)
            if old_slot and slot is None:
                raise ValueError("Could not preserve the existing Action slot for " + obj.name)
            if slot is None:
                slot = action.slots.new(id_type="OBJECT", name=obj.name)
            staged[obj] = (action, slot, action_ensure_channelbag_for_slot(action, slot))

        results = []
        curves = set()
        written = set()
        for obj, path, index, key in edits:
            _, _, bag = staged[obj]
            curve = bag.fcurves.find(path, index=index)
            if curve is None:
                curve = bag.fcurves.new(path, index=index)
            if curve.lock or curve.sampled_points:
                raise ValueError(f"Cannot edit a locked or sampled curve: {obj.name}.{key['channel']}")
            rotation = key["channel"].startswith("rotation_")
            value = math.radians(key["value"]) if rotation else key["value"]
            point = curve.keyframe_points.insert(key["frame"], value, options={"FAST"})
            frame = float(point.co.x)
            coordinate = (obj, path, index, frame)
            if coordinate in written:
                raise ValueError("Two requested keys resolved to the same Blender frame")
            written.add(coordinate)
            if "interpolation" in key:
                point.interpolation = key["interpolation"].upper()
            stored_value = math.degrees(point.co.y) if rotation else float(point.co.y)
            result = {"name": obj.name, "channel": key["channel"], "frame": frame, "value": stored_value,
                      "interpolation": point.interpolation.lower()}
            if "bone" in key:
                result["bone"] = key["bone"]
            results.append(result)
            curves.add(curve)
        for curve in curves:
            curve.update()

        for obj, (action, slot, _) in staged.items():
            action.update_tag()
            animation = obj.animation_data_create()
            published.append(obj)
            animation.action = action
            animation.action_slot = slot
        for previous in originals.values():
            old = previous[0] if previous else None
            if old is not None and old.users == 0:
                old.use_fake_user = True
                archived.append(old)
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        for obj in reversed(published):
            previous = originals[obj]
            if previous is None:
                obj.animation_data_clear()
            else:
                animation = obj.animation_data
                animation.action, animation.action_slot, animation.last_slot_identifier = previous
        for old in archived:
            old.use_fake_user = False
        for action in reversed(copies):
            bpy.data.actions.remove(action)
        context.view_layer.update()
        raise

    return {"count": len(results), "undo_step": undo_step, "keys": results,
            "actions": [{"name": obj.name, "action": action.name, "slot": slot.identifier,
                         "previous_action": originals[obj][0].name if originals[obj] and originals[obj][0] else None}
                        for obj, (action, slot, _) in staged.items()]}


def viewport(context):
    if bpy.app.background:
        raise ValueError("Viewport tools require Blender desktop with a visible 3D Viewport")
    window = context.window
    if window is None:
        window = next((item for item in context.window_manager.windows if item.scene == context.scene), None)
    if window is None or window.screen is None:
        raise ValueError("Open a 3D Viewport in the connected Blender window and retry")
    candidates = ((area, region) for area in window.screen.areas if area.type == "VIEW_3D"
                  for region in area.regions if region.type == "WINDOW" and min(region.width, region.height) > 1)
    target = max(candidates, key=lambda item: item[1].width * item[1].height, default=None)
    if target is None:
        raise ValueError("Open a 3D Viewport in the connected Blender window and retry")
    return window, *target


def set_view(context, args):
    window, area, region = viewport(context)
    angle = args["angle"]
    if angle == "current" and "shading" not in args:
        raise ValueError("Choose an angle or specify a shading mode")
    with context.temp_override(window=window, area=area, region=region):
        camera = None
        if angle == "camera":
            camera = window.scene.camera
            if camera is None or camera.type != "CAMERA":
                raise ValueError("Set an active camera in the scene before switching to camera view")
            context.space_data.use_local_camera = False
            context.space_data.camera = camera
            context.region_data.view_perspective = "CAMERA"
        elif angle == "isometric":
            view = context.region_data
            view.view_rotation = Vector((1, -1, 1)).to_track_quat("Z", "Y")
            view.view_perspective = "ORTHO"
        elif angle != "current":
            if bpy.ops.view3d.view_axis(type=angle.upper()) != {"FINISHED"}:
                raise RuntimeError("Blender could not change the viewport angle")
        if "shading" in args:
            context.space_data.shading.type = args["shading"].upper()
        shading = context.space_data.shading.type.lower()
    area.tag_redraw()
    return {"angle": angle, "shading": shading, "workspace": window.workspace.name,
            "camera": camera.name if camera is not None else None}


def capture_viewport(context, max_size):
    window, area, region = viewport(context)
    with context.temp_override(window=window, area=area, region=region):
        perspective = context.region_data.view_perspective
        camera = None
        if perspective == "CAMERA":
            camera = context.space_data.camera if context.space_data.use_local_camera else window.scene.camera
    bounds = ((region.x, region.y), (region.x + region.width, region.y + region.height))
    pixels = window.screenshot(region=bounds)
    height, width, _ = pixels.shape
    if min(width, height) == 0:
        raise ValueError("Blender returned an empty viewport; make the 3D Viewport visible and retry")

    image = imbuf.new((width, height), planes=24)
    try:
        with image.with_buffer(write=True) as buffer:
            buffer.cast("B")[:] = pixels.cast("B")
        scale = min(1, max_size / max(width, height))
        if scale < 1:
            image.resize((max(1, round(width * scale)), max(1, round(height * scale))), method="BILINEAR")
        with tempfile.TemporaryDirectory(prefix="rah-blender-viewport-") as directory:
            path = Path(directory) / "viewport.png"
            imbuf.write(image, filepath=str(path))
            png = path.read_bytes()
        if not png.startswith(b"\x89PNG\r\n\x1a\n"):
            raise RuntimeError("Blender did not encode the viewport as PNG")
        width, height = image.size
    finally:
        image.free()
    return {"png": b64encode(png).decode("ascii"), "width": width, "height": height,
            "scene": window.scene.name, "workspace": window.workspace.name,
            "view": perspective.lower(), "camera": camera.name if camera is not None else None}


def inspect_asset_mesh(obj, mesh, args):
    findings = []

    def report_indices(code, severity, indices):
        examples = []
        count = 0
        for index in indices:
            count += 1
            if len(examples) < 12:
                examples.append(index)
        if count:
            findings.append({"code": code, "severity": severity, "count": count, "indices": examples})

    triangles = len(mesh.loop_triangles)
    budget = args.get("triangle_budget")
    if triangles == 0:
        findings.append({"code": "empty_surface", "severity": "blocker"})
    if budget is not None and triangles > budget:
        findings.append({"code": "triangle_budget_exceeded", "severity": "blocker",
                         "actual": triangles, "limit": budget})

    edge_faces = [0] * len(mesh.edges)
    for loop in mesh.loops:
        edge_faces[loop.edge_index] += 1
    report_indices("loose_edges", "warning", (i for i, count in enumerate(edge_faces) if count == 0))
    report_indices("boundary_edges", "blocker" if args.get("closed_surface") else "warning",
                   (i for i, count in enumerate(edge_faces) if count == 1))
    report_indices("edges_with_more_than_two_faces", "blocker",
                   (i for i, count in enumerate(edge_faces) if count > 2))
    report_indices("zero_area_faces", "blocker", (face.index for face in mesh.polygons if face.area <= 0))

    uv = mesh.uv_layers.active
    uv_severity = "blocker" if args.get("require_uv") else "warning"
    if uv is None:
        findings.append({"code": "missing_active_uv", "severity": uv_severity})
    else:
        coordinates = uv_coordinates(uv)
        report_indices("degenerate_uv_faces", uv_severity,
                       (face.index for face in mesh.polygons
                        if uv_face_problem([coordinates[index] for index in face.loop_indices])))

    materials = [slot.material for slot in obj.material_slots]
    materials.extend(mesh.materials[len(materials):])
    report_indices("faces_without_material", "warning",
                   (face.index for face in mesh.polygons
                    if face.material_index >= len(materials) or materials[face.material_index] is None))
    used_materials = {materials[face.material_index] for face in mesh.polygons
                      if face.material_index < len(materials) and materials[face.material_index] is not None}
    for material in sorted(used_materials, key=lambda item: item.name):
        missing = material_textures(material, {"limit": 1})["missing_nodes"]
        if missing:
            findings.append({"code": "missing_material_textures", "severity": "warning",
                             "material": material.name, "count": missing})
    if obj.matrix_world.to_3x3().determinant() < 0:
        findings.append({"code": "mirrored_transform", "severity": "warning"})

    severity = {finding["severity"] for finding in findings}
    status = "blocked" if "blocker" in severity else "review" if findings else "pass"
    return {"name": obj.name, "evaluated": args.get("evaluated", True),
            "frame": current_frame(bpy.context.scene), "triangles": triangles, "triangle_budget": budget,
            "faces": len(mesh.polygons), "active_uv": uv.name if uv else None,
            "status": status, "findings": findings}


def asset_preflight(obj, args):
    mesh = require_mesh(obj)
    if not args.get("evaluated", True):
        return inspect_asset_mesh(obj, mesh, args)
    depsgraph = bpy.context.evaluated_depsgraph_get()
    evaluated = obj.evaluated_get(depsgraph)
    if not evaluated.is_evaluated:
        raise ValueError("Object is outside the evaluated view layer; use evaluated=false for the base mesh")
    try:
        mesh = evaluated.to_mesh(preserve_all_data_layers=True, depsgraph=depsgraph)
        if mesh is None:
            raise ValueError("Blender could not evaluate this mesh")
        return inspect_asset_mesh(evaluated, mesh, args)
    finally:
        evaluated.to_mesh_clear()


def batch_objects(context, changes):
    require_object_mode()
    return [scene_object(context.scene, change["name"]) for change in changes]


def local_transform(obj):
    return {"name": obj.name, "location": list(obj.location), "scale": list(obj.scale),
            "rotation_degrees": None if obj.rotation_mode in {"QUATERNION", "AXIS_ANGLE"}
            else [math.degrees(angle) for angle in obj.rotation_euler]}


def plan_transform_batch(context, changes):
    objects = batch_objects(context, changes)
    edits = []
    for obj, change in zip(objects, changes):
        if obj.name not in context.view_layer.objects or not obj.is_editable:
            raise ValueError("Object must be editable in the active view layer: " + obj.name)
        updates = {key: change[key] for key in ("location", "scale") if key in change}
        if "rotation_degrees" in change:
            if obj.rotation_mode in {"QUATERNION", "AXIS_ANGLE"}:
                raise ValueError("Local rotation in this batch requires Euler mode: " + obj.name)
            updates["rotation_euler"] = [math.radians(value) for value in change["rotation_degrees"]]
        for key, value in updates.items():
            if obj.is_property_readonly(key):
                raise ValueError(f"{obj.name}.{key} is read-only")
            edits.append((obj, key, getattr(obj, key).copy(), value))
    return objects, edits


def begin_scene_edit(context, label):
    if bpy.app.background:
        return False
    prefs = context.preferences.edit
    if not prefs.use_global_undo or prefs.undo_steps < 2:
        raise ValueError("Enable Blender Global Undo with at least two steps before using this tool")
    if context.window is None:
        raise ValueError("Open the connected Blender window before editing the scene")
    # Preserve pending scene edits made outside Blender's undo-aware operators.
    context.view_layer.update()
    if bpy.ops.ed.undo_push(message="Before " + label) != {"FINISHED"}:
        raise RuntimeError("Blender could not save the pre-edit undo state")
    return True


def finish_scene_edit(label, undo_step):
    if undo_step and bpy.ops.ed.undo_push(message=label) != {"FINISHED"}:
        raise RuntimeError("Blender could not save the undo step")


def apply_transform_batch(context, objects, edits, undo_step):
    applied = []
    try:
        for obj, key, previous, value in edits:
            applied.append((obj, key, previous))
            setattr(obj, key, value)
        context.view_layer.update()
        for obj in objects:
            if not all(math.isfinite(value) for row in obj.matrix_world for value in row):
                raise ValueError("Transform produced a non-finite world matrix: " + obj.name)
        finish_scene_edit("RAH Transform Batch", undo_step)
    except Exception:
        for obj, key, previous in reversed(applied):
            setattr(obj, key, previous)
        context.view_layer.update()
        raise


def transform_batch(context, changes):
    objects, edits = plan_transform_batch(context, changes)
    before = [local_transform(obj) for obj in objects]
    json.dumps(before, allow_nan=False)
    undo_step = begin_scene_edit(context, "RAH Transform Batch")
    apply_transform_batch(context, objects, edits, undo_step)
    after = [local_transform(obj) for obj in objects]
    return {"count": len(objects), "undo_step": undo_step,
            "changes": [{"name": old["name"],
                         "before": {key: value for key, value in old.items() if key != "name"},
                         "after": {key: value for key, value in new.items() if key != "name"}}
                        for old, new in zip(before, after)]}


def modifier_info(modifier):
    settings = {key: getattr(modifier, key) for key in MODIFIER_PROPERTIES.get(modifier.type, ())}
    return {"name": modifier.name, "type": modifier.type, "viewport": modifier.show_viewport,
            "render": modifier.show_render, "settings": settings}


def add_modifier(context, obj, args):
    require_object_mode()
    require_mesh(obj)
    if obj.name not in context.view_layer.objects or not obj.is_editable:
        raise ValueError("Object must be editable in the active view layer: " + obj.name)
    kind, default_name = MODIFIER_TYPES[args["kind"]]
    label = "RAH Add " + default_name + " Modifier"
    undo_step = begin_scene_edit(context, label)
    modifier = obj.modifiers.new(name=args.get("modifier_name", default_name), type=kind)
    try:
        if kind == "BEVEL":
            modifier.limit_method = "ANGLE"
            modifier.width = args.get("width", 0.1)
            modifier.segments = args.get("segments", 2)
        elif kind == "SOLIDIFY":
            modifier.thickness = args.get("thickness", 0.05)
        else:
            modifier.levels = modifier.render_levels = args.get("levels", 1)
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        obj.modifiers.remove(modifier)
        context.view_layer.update()
        raise
    return {"object": obj.name, "modifier": modifier_info(modifier), "undo_step": undo_step}


def mesh_components(obj, args):
    mesh = require_mesh(obj)
    scope = args["scope"]
    collection = {"vertices": mesh.vertices, "edges": mesh.edges, "faces": mesh.polygons}[scope]
    offset = args.get("offset", 0)
    end = min(len(collection), offset + args.get("limit", 50))
    items = []
    for index in range(offset, end):
        item = collection[index]
        if scope == "vertices":
            items.append({"index": index, "position": list(item.co)})
        else:
            items.append({"index": index, "vertices": list(item.vertices[:128]),
                          "vertex_count": len(item.vertices)})
    return {"name": obj.name, "scope": scope, "items": items, "total": len(collection), "offset": offset,
            "next_offset": end if end < len(collection) else None}


def edit_mesh(context, obj, args):
    require_object_mode()
    original = require_mesh(obj)
    if not obj.is_editable or obj.name not in context.view_layer.objects:
        raise ValueError("Object must be editable in the active view layer")
    if original.shape_keys or any(modifier.type == "MULTIRES" for modifier in obj.modifiers):
        raise ValueError("Topology editing requires a mesh without shape keys or a Multires modifier")
    operation = args["operation"]
    mesh = None
    bm = bmesh.new()
    try:
        bm.from_mesh(original)
        components = {"extrude": bm.faces, "bevel": bm.edges, "merge": bm.verts}[operation]
        components.ensure_lookup_table()
        if any(index < 0 or index >= len(components) for index in args["indices"]):
            raise ValueError("A requested mesh component index is out of range")
        selected = [components[index] for index in args["indices"]]
        if operation == "extrude":
            edges = list({edge for face in selected for edge in face.edges})
            output = bmesh.ops.extrude_face_region(bm, geom=selected + edges)
            verts = [element for element in output["geom"] if isinstance(element, bmesh.types.BMVert)]
            bmesh.ops.translate(bm, verts=verts, vec=Vector(args["offset_vector"]))
        elif operation == "bevel":
            if any(not edge.is_manifold for edge in selected):
                raise ValueError("Bevel requires edges with exactly two adjacent faces")
            bmesh.ops.bevel(bm, geom=selected, offset=args["width"], segments=args.get("segments", 1),
                            profile=0.5, affect="EDGES", clamp_overlap=True)
        else:
            center = sum((vertex.co for vertex in selected), Vector()) / len(selected)
            bmesh.ops.pointmerge(bm, verts=selected, merge_co=center)
        if any(not all(math.isfinite(value) for value in vertex.co) for vertex in bm.verts):
            raise ValueError("Mesh edit produced a non-finite position")
        bm.normal_update()
        label = "RAH Mesh " + operation.title()
        undo_step = begin_scene_edit(context, label)
        mesh = original.copy()
        bm.to_mesh(mesh)
        mesh.update()
        obj.data = mesh
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        if mesh is not None:
            if obj.data == mesh:
                obj.data = original
            bpy.data.meshes.remove(mesh)
            context.view_layer.update()
        raise
    finally:
        bm.free()
    return {"name": obj.name, "operation": operation, "vertices": len(mesh.vertices), "edges": len(mesh.edges),
            "faces": len(mesh.polygons), "undo_step": undo_step}


@contextmanager
def temporary_selection(context, objects, activate=None):
    layer = context.view_layer
    previous = set(context.selected_objects)
    active = layer.objects.active
    requested = set(objects)
    try:
        for obj in previous - requested:
            obj.select_set(False, view_layer=layer)
        for obj in objects:
            obj.select_set(True, view_layer=layer)
        if set(context.selected_objects) != requested:
            raise ValueError("Blender could not select the requested objects")
        if activate is not None:
            layer.objects.active = activate
        yield
    finally:
        for obj in requested - previous:
            if obj.name in layer.objects:
                obj.select_set(False, view_layer=layer)
        for obj in previous:
            obj.select_set(True, view_layer=layer)
        layer.objects.active = active


def validate_bones(specs):
    by_name = {bone["name"]: bone for bone in specs}
    if len(by_name) != len(specs):
        raise ValueError("Bone names must be unique")
    for spec in specs:
        if len(spec["name"].encode("utf-8")) > 63 or math.dist(spec["head"], spec["tail"]) < 1e-6:
            raise ValueError("Bone requires a name of at most 63 UTF-8 bytes and distinct endpoints")
        ancestor, visited = spec["name"], set()
        while ancestor is not None:
            if ancestor in visited or ancestor not in by_name:
                raise ValueError("Bone hierarchy contains an unknown parent or a cycle")
            visited.add(ancestor)
            ancestor = by_name[ancestor].get("parent")


def create_armature(context, args):
    require_object_mode()
    validate_bones(args["bones"])
    collection = context.collection
    if collection is None or not collection.is_editable:
        raise ValueError("Select an editable collection")
    label = "RAH Create Armature"
    undo_step = begin_scene_edit(context, label)
    data = bpy.data.armatures.new(args["name"])
    obj = None
    try:
        obj = bpy.data.objects.new(args["name"], data)
        collection.objects.link(obj)
        context.view_layer.update()
        with temporary_selection(context, [obj], activate=obj):
            if bpy.ops.object.mode_set(mode="EDIT") != {"FINISHED"}:
                raise RuntimeError("Blender could not enter armature Edit Mode")
            try:
                bones = {}
                for spec in args["bones"]:
                    bone = data.edit_bones.new(spec["name"])
                    bone.head, bone.tail = spec["head"], spec["tail"]
                    bones[spec["name"]] = bone
                for spec in args["bones"]:
                    if "parent" in spec:
                        bones[spec["name"]].parent = bones[spec["parent"]]
            finally:
                bpy.ops.object.mode_set(mode="OBJECT")
        if len(data.bones) != len(args["bones"]):
            raise ValueError("Blender could not create every requested bone")
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        if obj is not None:
            bpy.data.objects.remove(obj, do_unlink=True)
        bpy.data.armatures.remove(data)
        context.view_layer.update()
        raise
    return {"name": obj.name, "bones": [bone.name for bone in data.bones], "undo_step": undo_step}


def armature_modifiers(obj):
    return [modifier for modifier in obj.modifiers if modifier.type == "ARMATURE" and modifier.object]


def rig_info(scene, obj, args):
    if obj.type == "ARMATURE":
        bones = [{"name": bone.name, "parent": bone.parent.name if bone.parent else None,
                  "head": list(bone.head_local), "tail": list(bone.tail_local), "deform": bone.use_deform}
                 for bone in obj.data.bones]
        return {"name": obj.name, "type": "armature", **page(bones, args)}
    mesh = require_mesh(obj)
    bindings = [modifier.object.name for modifier in armature_modifiers(obj)]
    name = args.get("armature")
    if name is not None and name not in bindings:
        raise ValueError("Mesh is not bound to the named armature")
    if name is None and len(set(bindings)) == 1:
        name = bindings[0]
    if name is None:
        return {"name": obj.name, "type": "mesh", "bindings": bindings, "armature": None,
                **page([], args)}
    rig = scene_object(scene, name)
    deform = {bone.name for bone in rig.data.bones if bone.use_deform}
    group_names = {group.index: group.name for group in obj.vertex_groups if group.name in deform}
    issues = []
    for vertex in mesh.vertices:
        weights = [item.weight for item in vertex.groups if item.group in group_names]
        weight_sum = sum(weights)
        if not math.isclose(weight_sum, 1, abs_tol=1e-5):
            issues.append({"vertex": vertex.index, "issue": "unweighted" if weight_sum == 0 else "not_normalized",
                           "weight_sum": weight_sum})
    return {"name": obj.name, "type": "mesh", "bindings": bindings, "armature": rig.name,
            "vertices": len(mesh.vertices), "deform_groups": len(group_names),
            "unweighted": sum(item["issue"] == "unweighted" for item in issues), **page(issues, args)}


def set_skin_weights(context, obj, args):
    require_object_mode()
    original = require_mesh(obj)
    rig = scene_object(context.scene, args["armature"])
    if not obj.is_editable or rig.type != "ARMATURE":
        raise ValueError("Choose an editable mesh and a valid armature")
    modifiers = armature_modifiers(obj)
    if any(modifier.object != rig for modifier in modifiers):
        raise ValueError("Mesh already has a different armature binding")
    if any(not modifier.use_vertex_groups for modifier in modifiers):
        raise ValueError("Enable vertex groups on the mesh's armature modifier before assigning weights")
    deform = {bone.name for bone in rig.data.bones if bone.use_deform}
    groups = {group.name: group for group in obj.vertex_groups if group.name in deform}
    locked = {group.name for group in groups.values() if group.lock_weight}
    group_names = {group.index: name for name, group in groups.items()}
    edits = {}
    for item in args["vertices"]:
        index = item["vertex"]
        if not 0 <= index < len(original.vertices) or index in edits:
            raise ValueError("Each vertex index must be distinct and within the mesh")
        weights = {entry["bone"]: entry["weight"] for entry in item["weights"]}
        total = sum(weights.values())
        old = [group_names[entry.group] for entry in original.vertices[index].groups if entry.group in group_names]
        if len(weights) != len(item["weights"]) or weights.keys() - deform or total <= 0:
            raise ValueError("Weights require distinct deform bone names and a positive total")
        if locked.intersection(old) or locked.intersection(weights):
            raise ValueError("One of the requested vertices uses a locked vertex group")
        edits[index] = (old, {bone: value / total for bone, value in weights.items() if value > 0})

    label = "RAH Set Skin Weights"
    bind_parent = obj.parent is None
    old_parent_type = obj.parent_type
    old_parent_inverse = obj.matrix_parent_inverse.copy()
    if bind_parent:
        ancestor = rig
        while ancestor is not None:
            if ancestor == obj:
                raise ValueError("Binding would create an object parenting cycle")
            ancestor = ancestor.parent
        context.view_layer.update()
        parent_inverse = rig.matrix_world.inverted()
    undo_step = begin_scene_edit(context, label)
    mesh = original.copy()
    added = []
    modifier = None
    active_group = obj.vertex_groups.active_index
    try:
        obj.data = mesh
        for index, (old, weights) in edits.items():
            for bone in old:
                groups[bone].remove([index])
            for bone, weight in weights.items():
                if bone not in groups:
                    groups[bone] = obj.vertex_groups.new(name=bone)
                    added.append(groups[bone])
                groups[bone].add([index], weight, "REPLACE")
        if not modifiers:
            modifier = obj.modifiers.new(name="RAH Skin", type="ARMATURE")
            modifier.object = rig
        if bind_parent:
            obj.parent = rig
            obj.parent_type = "OBJECT"
            obj.matrix_parent_inverse = parent_inverse
        obj.vertex_groups.active_index = active_group
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        if bind_parent:
            obj.parent = None
            obj.parent_type = old_parent_type
            obj.matrix_parent_inverse = old_parent_inverse
        if modifier is not None:
            obj.modifiers.remove(modifier)
        for group in reversed(added):
            obj.vertex_groups.remove(group)
        obj.data = original
        bpy.data.meshes.remove(mesh)
        obj.vertex_groups.active_index = active_group
        context.view_layer.update()
        raise
    return {"name": obj.name, "armature": rig.name, "vertices_updated": len(edits), "undo_step": undo_step}


def uv_coordinates(layer):
    values = array("f", [0]) * (2 * len(layer.uv))
    layer.uv.foreach_get("vector", values)
    iterator = iter(values)
    return list(zip(iterator, iterator))


def uv_face_problem(points):
    if len(points) < 3:
        return "degenerate"
    if not all(math.isfinite(value) for point in points for value in point):
        return "invalid_coordinates"
    # Subtract an origin to limit cancellation for UVs far from tile (0, 0).
    origin_u, origin_v = points[0]
    shifted = [(u - origin_u, v - origin_v) for u, v in points]
    twice_area = sum(u * v2 - u2 * v for (u, v), (u2, v2) in
                     zip(shifted, shifted[1:] + shifted[:1]))
    return "degenerate" if abs(twice_area) <= 1e-12 else None


def triangles_overlap(a, b):
    # Positive-area intersection requires overlap along every edge normal.
    origin_u, origin_v = a[0]
    for triangle in (a, b):
        for (u, v), (next_u, next_v) in zip(triangle, triangle[1:] + triangle[:1]):
            normal_u, normal_v = v - next_v, next_u - u
            tolerance = UV_EPSILON * math.hypot(normal_u, normal_v)
            first = [normal_u * (x - origin_u) + normal_v * (y - origin_v) for x, y in a]
            second = [normal_u * (x - origin_u) + normal_v * (y - origin_v) for x, y in b]
            if min(max(first), max(second)) - max(min(first), min(second)) <= tolerance:
                return False
    return True


def uv_overlap_faces(mesh, coordinates, invalid_faces):
    if len(mesh.loop_triangles) > MAX_UV_TRIANGLES:
        return set(), "triangle_limit"
    triangles = []
    for triangle in mesh.loop_triangles:
        face = triangle.polygon_index
        if face in invalid_faces:
            continue
        points = tuple(coordinates[index] for index in triangle.loops)
        if uv_face_problem(points):
            continue
        u, v = zip(*points)
        triangles.append((min(u), max(u), min(v), max(v), face, points))
    triangles.sort(key=lambda item: item[0])
    active = []
    overlap = set()
    checks = 0
    for current in triangles:
        min_u, _, min_v, max_v, face, points = current
        active = [item for item in active if item[1] - min_u > UV_EPSILON]
        for _, _, other_min_v, other_max_v, other_face, other_points in active:
            if checks >= MAX_UV_PAIR_CHECKS:
                return overlap, "comparison_limit"
            checks += 1
            if (face != other_face and not (face in overlap and other_face in overlap)
                    and min(max_v, other_max_v) - max(min_v, other_min_v) > UV_EPSILON
                    and triangles_overlap(points, other_points)):
                overlap.update((face, other_face))
        active.append(current)
    return overlap, "complete"


def check_uv(mesh, args):
    name = args.get("uv_map")
    layer = mesh.uv_layers.get(name) if name is not None else mesh.uv_layers.active
    tile_u, tile_v = args.get("tile_u", 0), args.get("tile_v", 0)
    kinds = ("invalid_coordinates", "degenerate", "outside_tile", "overlap")
    counts = dict.fromkeys(kinds, 0)
    summary = {"name": args["name"], "uv_map": layer.name if layer else None,
               "tile": [tile_u, tile_v], "counts": counts}
    if name is not None and layer is None:
        raise ValueError("UV map not found: " + name)
    if layer is None:
        return {**summary, "overlap_status": "no_uv", **page([], args)}

    coordinates = uv_coordinates(layer)
    issues = {}
    invalid_faces = set()
    for face in mesh.polygons:
        points = [coordinates[index] for index in face.loop_indices]
        problem = uv_face_problem(points)
        if problem:
            invalid_faces.add(face.index)
            issues.setdefault(face.index, []).append(problem)
        if problem != "invalid_coordinates" and any(
            not (tile_u - UV_EPSILON <= u <= tile_u + 1 + UV_EPSILON
                 and tile_v - UV_EPSILON <= v <= tile_v + 1 + UV_EPSILON) for u, v in points
        ):
            issues.setdefault(face.index, []).append("outside_tile")
    if args.get("check_overlap", True):
        overlapping, status = uv_overlap_faces(mesh, coordinates, invalid_faces)
        for face in overlapping:
            issues.setdefault(face, []).append("overlap")
    else:
        status = "disabled"
    findings = [{"face": face, "problems": problems} for face, problems in sorted(issues.items())]
    for problems in issues.values():
        for problem in problems:
            counts[problem] += 1
    return {**summary, "overlap_status": status, **page(findings, args)}


def projected_uv_coordinates(mesh, plane, margin):
    axes = ["xyz".index(axis) for axis in plane]
    corners = [tuple(mesh.vertices[loop.vertex_index].co[axis] for axis in axes) for loop in mesh.loops]
    if not corners or not all(math.isfinite(value) for point in corners for value in point):
        raise ValueError("Planar projection requires a mesh with finite face corners")
    low = tuple(map(min, zip(*corners)))
    high = tuple(map(max, zip(*corners)))
    if any(end <= start for start, end in zip(low, high)):
        raise ValueError("The mesh has no area in the requested projection plane")
    scale = (1 - 2 * margin) / max(end - start for start, end in zip(low, high))
    center = [(start + end) / 2 for start, end in zip(low, high)]
    return array("f", ((value - center[axis]) * scale + 0.5 for corner in corners
                       for axis, value in enumerate(corner)))


def project_uv(context, obj, args):
    require_object_mode()
    source = require_mesh(obj)
    if not obj.is_editable or obj.name not in context.view_layer.objects:
        raise ValueError("Object must be editable in the active view layer: " + obj.name)
    name = args["uv_map"]
    if source.uv_layers.get(name) is not None:
        raise ValueError("UV map already exists: " + name)
    coordinates = projected_uv_coordinates(source, args["plane"], args.get("margin", 0.02))
    active = source.uv_layers.active
    previous_active = active.name if active else None
    single_user = source.users > 1 or source.library is not None
    label = "RAH Project Planar UV"
    undo_step = begin_scene_edit(context, label)
    mesh = source
    layer = None
    try:
        if single_user:
            mesh = source.copy()
            obj.data = mesh
        layer = mesh.uv_layers.new(name=name, do_init=False)
        if layer is None:
            raise ValueError("Blender could not create an additional UV map")
        layer.uv.foreach_set("vector", coordinates)
        if args.get("activate", True):
            mesh.uv_layers.active = layer
        elif previous_active:
            mesh.uv_layers.active = mesh.uv_layers[previous_active]
        mesh.update()
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        if mesh != source:
            if obj.data == mesh:
                obj.data = source
            bpy.data.meshes.remove(mesh)
        elif layer is not None:
            mesh.uv_layers.remove(layer)
            if previous_active:
                mesh.uv_layers.active = mesh.uv_layers[previous_active]
            mesh.update()
        context.view_layer.update()
        raise
    return {"name": obj.name, "uv_map": layer.name, "corners": len(layer.uv),
            "plane": args["plane"], "undo_step": undo_step}


def stage_object_info(obj):
    data = obj.data
    if obj.type == "CAMERA":
        projection = {"PERSP": "perspective", "ORTHO": "orthographic"}.get(data.type, data.type.lower())
        settings = {"projection": projection, "lens_mm": data.lens,
                    "ortho_scale": data.ortho_scale, "clip_start": data.clip_start, "clip_end": data.clip_end}
    else:
        settings = {"kind": data.type.lower(), "energy": data.energy, "color": list(data.color)}
        if data.type == "AREA":
            settings["size"] = data.size
    forward = obj.matrix_world.to_quaternion() @ Vector((0, 0, -1))
    return {**inspect_object(obj), "forward": list(forward), "hidden_in_render": obj.hide_render,
            "settings": settings}


def stage_info(scene, args):
    entries = [stage_object_info(obj) for obj in sorted(scene.objects, key=lambda item: item.name)
               if obj.type in {"CAMERA", "LIGHT"}]
    render = scene.render
    return {"scene": scene.name, "active_camera": scene.camera.name if scene.camera else None,
            "resolution": [render.resolution_x, render.resolution_y],
            "resolution_percentage": render.resolution_percentage,
            "pixel_aspect": [render.pixel_aspect_x, render.pixel_aspect_y],
            "engine": render.engine, **page(entries, args)}


def aim_rotation(position, target):
    direction = [endpoint - origin for origin, endpoint in zip(position, target)]
    magnitude = math.hypot(*direction)
    if magnitude == 0:
        raise ValueError("The position and target must be different")
    return Vector([component / magnitude for component in direction]).to_track_quat("-Z", "Y").to_euler("XYZ")


def create_stage_object(context, args, label, data_store, constructor, settings, activate=False):
    require_object_mode()
    collection = context.collection
    if collection is None or not collection.is_editable:
        raise ValueError("Select an editable collection in the connected Blender scene")
    if activate and not context.scene.is_editable:
        raise ValueError("The active scene's camera is read-only")
    rotation = aim_rotation(args["position"], args["target"]) if "target" in args else None
    previous_camera = context.scene.camera
    undo_step = begin_scene_edit(context, label)
    data = data_store.new(args["name"], **constructor)
    obj = None
    try:
        for prop, value in settings.items():
            setattr(data, prop, value)
        obj = bpy.data.objects.new(args["name"], data)
        obj.location = args["position"]
        if rotation is not None:
            obj.rotation_euler = rotation
        collection.objects.link(obj)
        if activate:
            context.scene.camera = obj
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        if activate and context.scene.camera == obj:
            context.scene.camera = previous_camera
        if obj is not None:
            bpy.data.objects.remove(obj, do_unlink=True)
        data_store.remove(data)
        context.view_layer.update()
        raise
    camera = context.scene.camera
    return {"object": stage_object_info(obj), "active_camera": camera.name if camera else None,
            "undo_step": undo_step}


def activate_camera(context, obj):
    require_object_mode()
    if obj.type != "CAMERA":
        raise ValueError("Object is not a camera: " + obj.name)
    previous = context.scene.camera
    if previous == obj:
        return {"active_camera": obj.name, "undo_step": False}
    if not context.scene.is_editable:
        raise ValueError("The active scene's camera is read-only")
    label = "RAH Activate Camera"
    undo_step = begin_scene_edit(context, label)
    try:
        context.scene.camera = obj
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        context.scene.camera = previous
        context.view_layer.update()
        raise
    return {"active_camera": obj.name, "undo_step": undo_step}


def snapshot_for_preview(scene, args):
    if "bake_object" in args:
        mesh = require_mesh(scene_object(scene, args["bake_object"]))
        layer = mesh.uv_layers.get(args["uv_map"]) if "uv_map" in args else mesh.uv_layers.active
        if layer is None:
            raise ValueError("Choose a valid UV map before baking a texture")
        subject = {"uv_map": layer.name}
    else:
        camera = scene.objects.get(args["camera"]) if "camera" in args else scene.camera
        if camera is None or camera.type != "CAMERA":
            raise ValueError("Choose a camera in the connected Blender scene before rendering")
        subject = {"camera": camera.name}
    snapshot = Path(args["snapshot"])
    if (not snapshot.is_absolute() or snapshot.name != "scene.blend"
            or not snapshot.parent.name.startswith(".rah-render-") or os.path.lexists(snapshot)):
        raise ValueError("Invalid temporary render snapshot path")
    if bpy.ops.wm.save_as_mainfile(filepath=str(snapshot), copy=True, relative_remap=True,
                                  check_existing=False) != {"FINISHED"} or not snapshot.is_file():
        raise RuntimeError("Blender could not save a temporary copy for the render")
    return {"scene": scene.name, **subject, "frame": current_frame(scene),
            "executable": bpy.app.binary_path}


def texture_image_status(image):
    if image is None:
        return {"status": "unassigned", "missing": []}
    record = {"image": image.name, "source": image.source.lower(), "color_space": image.colorspace_settings.name,
              "missing": []}
    if image.source not in {"FILE", "TILED", "MOVIE", "SEQUENCE"}:
        return {**record, "status": "internal"}
    path = bpy.path.abspath(image.filepath, library=image.library)
    packed = {bpy.path.abspath(item.filepath, library=image.library) for item in image.packed_files}
    if image.source == "TILED":
        paths = []
        for tile in image.tiles:
            u, v = (tile.number - 1001) % 10 + 1, (tile.number - 1001) // 10 + 1
            paths.append(path.replace("<UDIM>", str(tile.number)).replace("<UVTILE>", f"u{u}_v{v}"))
        if len(packed) >= len(paths) and paths:
            return {**record, "status": "packed"}
    elif packed:
        return {**record, "status": "packed"}
    else:
        paths = [path]
    missing = [item for item in paths if item not in packed and not Path(item).is_file()]
    return {**record, "file": path, "status": "missing" if missing else "available",
            "missing": missing[:12], "missing_count": len(missing)}


def material_textures(material, args):
    trees = [material.node_tree] if material.node_tree else []
    seen = set()
    rows = []
    while trees:
        tree = trees.pop()
        if tree in seen:
            continue
        seen.add(tree)
        for node in tree.nodes:
            if node.type == "TEX_IMAGE":
                rows.append({"tree": tree.name, "node": node.name, **texture_image_status(node.image)})
            elif node.type == "GROUP" and node.node_tree:
                trees.append(node.node_tree)
    rows.sort(key=lambda entry: (entry["tree"], entry["node"]))
    return {"name": material.name, "missing_nodes": sum(row["status"] == "missing" for row in rows),
            **page(rows, args)}


def set_pbr_texture(context, material, args):
    require_object_mode()
    file = Path(args["file"])
    if not file.is_absolute() or not file.is_file():
        raise ValueError("Texture file must be an existing absolute path")
    tree = material.node_tree
    if not material.is_editable or tree is None:
        raise ValueError("Choose an editable node material")
    output = next((node for node in tree.nodes if node.type == "OUTPUT_MATERIAL" and node.is_active_output), None)
    surface = output.inputs["Surface"] if output else None
    shader = surface.links[0].from_node if surface and surface.is_linked else None
    if shader is None or shader.type != "BSDF_PRINCIPLED":
        raise ValueError("The active Material Output must be connected directly to a Principled BSDF")
    channel = args["channel"]
    target = shader.inputs[{"base_color": "Base Color", "roughness": "Roughness", "metallic": "Metallic",
                            "normal": "Normal", "emission": "Emission Color"}[channel]]
    prior_links = [link.from_socket for link in target.links]
    label = "RAH Set PBR Texture"
    undo_step = begin_scene_edit(context, label)
    nodes = []
    image = None
    try:
        image = bpy.data.images.load(str(file), check_existing=False)
        if min(image.size) < 1:
            raise ValueError("Blender could not decode the texture image")
        image.colorspace_settings.name = "sRGB" if channel in {"base_color", "emission"} else "Non-Color"
        node = tree.nodes.new("ShaderNodeTexImage")
        nodes.append(node)
        node.label = channel.replace("_", " ").title()
        node.image = image
        node.location = (shader.location.x - 620, shader.location.y - 260 * len(prior_links))
        source = node.outputs["Color"]
        if channel == "normal":
            normal = tree.nodes.new("ShaderNodeNormalMap")
            nodes.append(normal)
            normal.location = (shader.location.x - 320, shader.location.y)
            tree.links.new(source, normal.inputs["Color"])
            source = normal.outputs["Normal"]
        tree.links.new(source, target)
        context.view_layer.update()
        finish_scene_edit(label, undo_step)
    except Exception:
        for node in reversed(nodes):
            tree.nodes.remove(node)
        for source in prior_links:
            if not any(link.from_socket == source for link in target.links):
                tree.links.new(source, target)
        if image is not None:
            bpy.data.images.remove(image)
        context.view_layer.update()
        raise
    return {"name": material.name, "channel": channel, "undo_step": undo_step, **texture_image_status(image)}


def inspect_glb(path, names):
    size = path.stat().st_size
    with path.open("rb") as stream:
        header = stream.read(20)
        if len(header) != 20:
            raise ValueError("Blender returned a truncated GLB header")
        magic, version, length, json_length, chunk_type = struct.unpack("<4sIII4s", header)
        if (magic != b"glTF" or version != 2 or length != size or chunk_type != b"JSON"
                or json_length % 4 or not 0 < json_length <= size - 28):
            raise ValueError("Blender returned an invalid GLB header or JSON chunk")
        document = json.loads(stream.read(json_length))
        bin_length, bin_type = struct.unpack("<I4s", stream.read(8))
        if bin_type != b"BIN\0" or bin_length % 4 or stream.tell() + bin_length != size:
            raise ValueError("Blender returned an invalid GLB binary chunk")
    if document.get("asset", {}).get("version") != "2.0":
        raise ValueError("Exported GLB is missing glTF 2.0 asset metadata")
    if any("uri" in resource for key in ("buffers", "images") for resource in document.get(key, [])):
        raise ValueError("Exported GLB contains external buffer or texture references")

    mesh_nodes = [node for node in document.get("nodes", []) if "mesh" in node]
    missing = set(names) - {node.get("name") for node in mesh_nodes}
    if missing:
        raise ValueError("Exported GLB is missing mesh geometry for: " + ", ".join(sorted(missing)))
    meshes, accessors = document.get("meshes", []), document.get("accessors", [])
    triangles = 0
    for node in mesh_nodes:
        for primitive in meshes[node["mesh"]]["primitives"]:
            if primitive.get("mode", 4) == 4:
                index = primitive.get("indices", primitive["attributes"]["POSITION"])
                triangles += accessors[index]["count"] // 3
    if names and triangles == 0:
        raise ValueError("Exported GLB contains no triangles")
    return {"bytes": size, "mesh_nodes": len(mesh_nodes), "triangles": triangles,
            "animations": len(document.get("animations", [])), "skins": len(document.get("skins", []))}


def export_asset(context, args, animated=False):
    require_object_mode()
    destination = Path(args["file"])
    extension = destination.suffix.lower()
    accepted = {".glb", ".fbx"} if animated else {".glb"}
    if (not destination.is_absolute() or extension not in accepted
            or os.path.isreserved(destination)):
        raise ValueError("Choose an absolute path with a supported export extension")
    if os.path.lexists(destination):
        raise FileExistsError("Export destination already exists: " + str(destination))
    if not destination.parent.is_dir():
        raise ValueError("Export destination folder does not exist: " + str(destination.parent))
    layer = context.view_layer
    names = args["objects"]
    objects = [scene_object(context.scene, name) for name in names]
    if animated:
        for obj in list(objects):
            for modifier in armature_modifiers(obj):
                if modifier.object not in objects:
                    objects.append(modifier.object)
    for obj in objects:
        if not animated or obj.type != "ARMATURE":
            require_mesh(obj)
        if obj.name not in layer.objects or not obj.visible_get(view_layer=layer) or obj.hide_select:
            raise ValueError("Export requires a visible, selectable object in the active view layer: " + obj.name)

    with tempfile.TemporaryDirectory(prefix=".rah-export-", dir=destination.parent) as directory:
        staged = Path(directory) / ("asset" + extension)
        original_frame, original_subframe = context.scene.frame_current, context.scene.frame_subframe
        with temporary_selection(context, objects):
            try:
                if extension == ".fbx":
                    result = bpy.ops.export_scene.fbx(
                        filepath=str(staged), check_existing=False, use_selection=True, add_leaf_bones=False,
                        object_types={"MESH", "ARMATURE"}, bake_anim=True,
                        bake_anim_use_nla_strips=False, bake_anim_use_all_actions=False,
                    )
                else:
                    result = bpy.ops.export_scene.gltf(
                        filepath=str(staged), export_format="GLB", check_existing=False,
                        use_selection=True, use_active_scene=True, export_apply=not animated,
                        export_current_frame=not animated, export_animations=animated,
                        export_skins=animated, export_morph=animated, export_animation_mode="ACTIVE_ACTIONS",
                        export_yup=True, will_save_settings=False,
                    )
            finally:
                if (context.scene.frame_current, context.scene.frame_subframe) != (original_frame, original_subframe):
                    context.scene.frame_set(original_frame, subframe=original_subframe)
            if result != {"FINISHED"}:
                raise RuntimeError("Blender cancelled export")

        if extension == ".fbx":
            with staged.open("rb") as stream:
                if stream.read(23) != b"Kaydara FBX Binary  \0\x1a\0":
                    raise ValueError("Blender returned an invalid binary FBX")
            report = {"bytes": staged.stat().st_size}
        else:
            report = inspect_glb(staged, [obj.name for obj in objects if obj.type == "MESH"])
        budget = args.get("triangle_budget")
        if budget is not None and report["triangles"] > budget:
            raise ValueError(f"Exported GLB contains {report['triangles']} triangles, over the budget of {budget}")
        # Windows rename fails if another operation creates the requested destination first.
        staged.rename(destination)

    return {"file": str(destination), "format": extension[1:].upper(),
            "objects": [obj.name for obj in objects], **report}


def execute(name, args):
    context = bpy.context
    if name == VIEWPORT_CAPTURE:
        return capture_viewport(context, args.get("max_size", 768))
    if name == "blender.set_view":
        return set_view(context, args)
    if name == TRANSFORM_BATCH:
        return transform_batch(context, args["changes"])
    if name == "blender.keyframe_batch":
        return keyframe_batch(context, args["keys"])
    if name == EXPORT_GLB:
        return export_asset(context, args)
    if name == EXPORT_ANIMATION:
        return export_asset(context, args, animated=True)
    scene = context.scene
    if name == RENDER_PREVIEW:
        return snapshot_for_preview(scene, args)
    if name == "blender.session":
        return {"connected": True, "pid": os.getpid(), "executable": bpy.app.binary_path,
                "blender": bpy.app.version_string, "python": sys.version.split()[0],
                "bridge_version": ".".join(map(str, BRIDGE_VERSION)),
                "file": bpy.data.filepath, "scene": scene.name}
    if name == "blender.scene_info":
        return {"name": scene.name, "file": bpy.data.filepath, "dirty": bpy.data.is_dirty,
                "unit_system": scene.unit_settings.system, "unit_scale": scene.unit_settings.scale_length,
                "angle_unit": scene.unit_settings.system_rotation, "mode": context.mode,
                "object_count": len(scene.objects), "selection_count": len(context.selected_objects),
                **frames(scene)}
    if name == "blender.stage_info":
        return stage_info(scene, args)
    if name == "blender.create_camera":
        if args.get("projection") == "orthographic":
            settings = {"type": "ORTHO", "ortho_scale": args.get("ortho_scale", 6.0)}
        else:
            settings = {"type": "PERSP", "lens": args.get("lens_mm", 50.0)}
        return create_stage_object(context, args, "RAH Create Camera", bpy.data.cameras, {}, settings,
                                   activate=args.get("make_active", False))
    if name == "blender.create_light":
        kind = args["kind"].upper()
        settings = {"energy": args["energy"], "color": args.get("color", (1, 1, 1))}
        if kind == "AREA":
            settings["size"] = args.get("size", 1.0)
        return create_stage_object(context, args, "RAH Create Light", bpy.data.lights, {"type": kind}, settings)
    if name == "blender.create_armature":
        return create_armature(context, args)
    if name == "blender.list":
        objects = scene.objects if args["scope"] == "scene" else context.selected_objects
        return sorted(obj.name for obj in objects)
    if name == "blender.scene_objects":
        kind = args.get("object_type")
        entries = [{"name": obj.name, "type": obj.type, "parent": obj.parent.name if obj.parent else None}
                   for obj in sorted(scene.objects, key=lambda obj: obj.name) if kind is None or obj.type == kind]
        return page(entries, args)
    if name == "blender.materials":
        return page([{"name": mat.name, "users": mat.users, "color": list(mat.diffuse_color)}
                     for mat in sorted(bpy.data.materials, key=lambda mat: mat.name)], args)
    if name in {"blender.material_textures", "blender.set_pbr_texture"}:
        material = bpy.data.materials.get(args["name"])
        if material is None:
            raise ValueError("Material not found: " + args["name"])
        if name == "blender.material_textures":
            return material_textures(material, args)
        return set_pbr_texture(context, material, args)
    if name == "blender.create_material":
        color = (args["r"], args["g"], args["b"], 1)
        material = bpy.data.materials.new(args["name"])
        material.diffuse_color = color
        shader = next(node for node in material.node_tree.nodes if node.type == "BSDF_PRINCIPLED")
        shader.inputs["Base Color"].default_value = color
        return {"name": material.name, "color": list(material.diffuse_color)}
    if name == "blender.set_playback_range":
        start, end = args["start"], args["end"]
        if start > end:
            raise ValueError("Playback start must be at or before the end")
        # Keep Blender from clamping an endpoint against the old range.
        scene.frame_end = max(scene.frame_end, end)
        scene.frame_start, scene.frame_end = start, end
        return frames(scene)
    if name == "blender.set_current_frame":
        frame = math.floor(args["frame"])
        scene.frame_set(frame, subframe=args["frame"] - frame)
        return frames(scene)
    if name == "blender.create":
        require_object_mode()
        operator = getattr(bpy.ops.mesh, PRIMITIVES[args["shape"]])
        if operator() != {"FINISHED"}:
            raise RuntimeError("Blender cancelled creation")
        obj = context.object
        obj.name = args["name"]
    else:
        obj = scene_object(scene, args["name"])
        if name == "blender.mesh_components":
            return mesh_components(obj, args)
        if name == "blender.edit_mesh":
            return edit_mesh(context, obj, args)
        if name == "blender.rig_info":
            return rig_info(scene, obj, args)
        if name == "blender.set_skin_weights":
            return set_skin_weights(context, obj, args)
        if name == "blender.activate_camera":
            return activate_camera(context, obj)
        if name == "blender.animation_info":
            return animation_info(obj, args)
        if name == "blender.modifiers":
            return page([modifier_info(modifier) for modifier in obj.modifiers], args)
        if name == "blender.add_modifier":
            return add_modifier(context, obj, args)
        if name == "blender.uv_info":
            mesh = require_mesh(obj)
            layers = [{"name": layer.name, "corners": len(layer.uv), "active": layer.active,
                       "render": layer.active_render} for layer in mesh.uv_layers]
            return {"name": obj.name, **page(layers, args)}
        if name == "blender.uv_check":
            return check_uv(require_mesh(obj), args)
        if name == "blender.project_uv":
            return project_uv(context, obj, args)
        if name == "blender.asset_preflight":
            return asset_preflight(obj, args)
        if name == "blender.mesh_info":
            mesh = require_mesh(obj)
            active_uv = mesh.uv_layers.active
            return {"name": obj.name, "mesh": mesh.name, "vertices": len(mesh.vertices),
                    "edges": len(mesh.edges), "faces": len(mesh.polygons),
                    "triangles": len(mesh.loop_triangles), "uv_layers": [uv.name for uv in mesh.uv_layers],
                    "active_uv": active_uv.name if active_uv else None,
                    "materials": [slot.material.name if slot.material else None for slot in obj.material_slots]}
        if name == "blender.assign_material":
            require_object_mode()
            mesh = require_mesh(obj)
            material = bpy.data.materials.get(args["material"])
            if material is None:
                raise ValueError("Material not found: " + args["material"])
            if mesh.users > 1 or mesh.library:
                obj.data = mesh = mesh.copy()
            mesh.materials.clear()
            mesh.materials.append(material)
            return {"name": obj.name, "material": material.name}
        if name == "blender.select":
            require_object_mode()
            if obj.name not in context.view_layer.objects or not obj.visible_get() or obj.hide_select:
                raise ValueError("Object is not selectable in the current view layer")
            obj.select_set(True)
            if not obj.select_get():
                raise ValueError("Blender could not select this object")
            for other in context.selected_objects:
                if other != obj:
                    other.select_set(False)
            context.view_layer.objects.active = obj
        elif name == "blender.move":
            matrix = obj.matrix_world.copy()
            matrix.translation = (args["x"], args["y"], args["z"])
            obj.matrix_world = matrix
        elif name == "blender.rotate":
            location, _, scale = obj.matrix_world.decompose()
            rotation = Euler(tuple(math.radians(args[axis]) for axis in "xyz"), "XYZ")
            obj.matrix_world = Matrix.LocRotScale(location, rotation, scale)
        elif name == "blender.scale":
            obj.scale = (args["x"], args["y"], args["z"])
        elif name == "blender.reparent":
            reparent(scene, obj, args)
        elif name in {"blender.set_keyframe", "blender.keyframes"}:
            return keyframe(obj, args, write=name == "blender.set_keyframe")
        elif name != "blender.inspect":
            raise ValueError("Unknown Blender tool")
    context.view_layer.update()
    return inspect_object(obj)


def connect():
    if sys.platform != "win32":
        raise RuntimeError("The RAH Bridge currently requires Windows")
    import msvcrt

    existing = getattr(sys, "_rah_blender_timer", None)
    if existing and bpy.app.timers.is_registered(existing):
        installed = getattr(sys, "_rah_blender_bridge_version", ())
        if installed >= BRIDGE_VERSION:
            return existing
        close = getattr(sys, "_rah_blender_disconnect", None)
        if close is None:
            raise RuntimeError("Save your scene and restart Blender to replace this older RAH Bridge")
        close()
    root = Path(os.environ["LOCALAPPDATA"]) / "rah" / "blender"
    root.mkdir(parents=True, exist_ok=True)
    workspace = tempfile.TemporaryDirectory(prefix="scene-", dir=root, ignore_cleanup_errors=True)
    directory = Path(workspace.name)
    lease = (directory / "active").open("wb")
    msvcrt.locking(lease.fileno(), msvcrt.LK_NBLCK, 1)

    def release_lease():
        lease.close()
        workspace.cleanup()

    def close():
        if bpy.app.timers.is_registered(tick):
            bpy.app.timers.unregister(tick)
        atexit.unregister(release_lease)
        release_lease()
        del sys._rah_blender_timer
        del sys._rah_blender_disconnect
        del sys._rah_blender_bridge_version

    atexit.register(release_lease)

    def tick():
        for request in directory.glob("*.request"):
            try:
                request.rename(request.with_suffix(".running"))
            except FileNotFoundError:
                continue
            running = request.with_suffix(".running")
            try:
                deadline = None
                try:
                    data = json.loads(running.read_bytes())
                    deadline = data["deadline"]
                    if time.monotonic() >= deadline:
                        continue
                    result = execute(data["name"], data["arguments"])
                    reply = json.dumps({"result": result}, allow_nan=False).encode()
                    if data["name"] == VIEWPORT_CAPTURE:
                        if len(reply) > MAX_VIEWPORT_REPLY:
                            raise ValueError("Viewport image is too large; retry with a smaller max_size")
                    elif len(reply) > 128 * 1024:
                        raise ValueError("Result too large; query the selection or one object")
                except Exception as exc:
                    reply = json.dumps({"error": str(exc)[:2048]}).encode()
                if deadline is None or time.monotonic() < deadline:
                    pending = request.with_suffix(".out")
                    pending.write_bytes(reply)
                    pending.replace(request.with_suffix(".reply"))
            finally:
                running.unlink(missing_ok=True)
        return 0.1

    bpy.app.timers.register(tick, persistent=True)
    sys._rah_blender_timer = tick
    sys._rah_blender_disconnect = close
    sys._rah_blender_bridge_version = BRIDGE_VERSION
    (directory / "session-info").touch()
    (directory / "bridge-v2").touch()
    (directory / "viewport-capture").touch()
    (directory / "asset-review").touch()
    (directory / "transform-batch").touch()
    (directory / "modifier-tools").touch()
    (directory / "glb-export").touch()
    (directory / "uv-tools").touch()
    (directory / "staging-tools").touch()
    (directory / "preview-render").touch()
    (directory / "animation-tools").touch()
    (directory / "mesh-edit").touch()
    (directory / "rig-tools").touch()
    (directory / "animation-export").touch()
    (directory / "material-tools").touch()
    (directory / "ready").touch()
    return tick


def disconnect():
    close = getattr(sys, "_rah_blender_disconnect", None)
    if close is not None:
        close()


class RAH_OT_toggle_connection(bpy.types.Operator):
    bl_idname = "rah.toggle_connection"
    bl_label = "Toggle RAH Connection"

    def execute(self, context):
        try:
            if getattr(sys, "_rah_blender_disconnect", None):
                disconnect()
            else:
                connect()
        except (OSError, RuntimeError) as exc:
            self.report({"ERROR"}, str(exc))
            return {"CANCELLED"}
        if context.area:
            context.area.tag_redraw()
        return {"FINISHED"}


class RAH_PT_bridge(bpy.types.Panel):
    bl_idname = "RAH_PT_bridge"
    bl_label = "RAH Bridge"
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "RAH"

    def draw(self, context):
        connected = bool(getattr(sys, "_rah_blender_disconnect", None))
        self.layout.label(text="Connected" if connected else "Disconnected")
        self.layout.operator("rah.toggle_connection", text="Disconnect" if connected else "Connect")


def register():
    if not hasattr(bpy.types, RAH_PT_bridge.__name__):
        bpy.utils.register_class(RAH_OT_toggle_connection)
        bpy.utils.register_class(RAH_PT_bridge)


def unregister():
    disconnect()
    bpy.utils.unregister_class(RAH_PT_bridge)
    bpy.utils.unregister_class(RAH_OT_toggle_connection)


if __name__ == "__main__":
    register()
    connect()
