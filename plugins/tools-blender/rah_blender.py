"""RAH protocol 2 adapter for the Blender desktop scene bridge (Windows)."""
import errno
import hashlib
from itertools import chain
import json
import math
import msvcrt
import os
from pathlib import Path
from queue import Queue
import struct
import subprocess
import sys
import tempfile
from threading import Event, Lock, Thread
import time
import uuid


def tool(tool_name, description, permission, *, optional=(), **fields):
    return {"name": "blender." + tool_name, "description": description, "permission": permission,
            "input_schema": {"type": "object", "properties": fields,
                             "required": [key for key in fields if key not in optional],
                             "additionalProperties": False}}


NAME = {"type": "string", "minLength": 1, "maxLength": 128}
NUMBER = {"type": "number"}
VIEWPORT_CAPTURE = "blender.capture_viewport"
MAX_VIEWPORT_REPLY = 3 * 1024 * 1024
WORKFLOW_TOOLS = {"blender.asset_preflight", "blender.set_view"}
TRANSFORM_BATCH = "blender.transform_batch"
MODIFIER_TOOLS = {"blender.modifiers", "blender.add_modifier"}
MODIFIER_FIELDS = {"bevel": ("width", "segments"), "solidify": ("thickness",),
                   "subdivision": ("levels",)}
EXPORT_GLB = "blender.export_glb"
EXPORT_ANIMATION = "blender.export_animation"
RENDER_PREVIEW = "blender.render_preview"
RENDER_CONTACT_SHEET = "blender.render_contact_sheet"
RENDER_SEQUENCE = "blender.render_sequence"
BAKE_TEXTURE = "blender.bake_texture"
RENDER_TOOLS = {RENDER_PREVIEW, RENDER_CONTACT_SHEET, RENDER_SEQUENCE, BAKE_TEXTURE}
MATERIAL_TOOLS = {"blender.material_textures", "blender.set_pbr_texture"}
UV_TOOLS = {"blender.uv_info", "blender.uv_check", "blender.project_uv"}
STAGING_TOOLS = {"blender.stage_info", "blender.create_camera", "blender.create_light", "blender.activate_camera"}
ANIMATION_TOOLS = {"blender.animation_info", "blender.keyframe_batch"}
KEYFRAME_BATCH = "blender.keyframe_batch"
MESH_EDIT_TOOLS = {"blender.mesh_components", "blender.edit_mesh"}
RIG_TOOLS = {"blender.create_armature", "blender.rig_info", "blender.set_skin_weights"}
WORKFLOWS = {
    "reference_match": [
        ("Set a reproducible view", ["stage_info", "create_camera", "activate_camera", "set_view"],
         "Use the specified camera if available. Match perspective, position and framing before comparing details."),
        ("Compare framing", ["capture_viewport"],
         "Compare visible perspective, framing, silhouette and major proportions with the user's reference."),
        ("Refine the blockout", ["create", "move", "rotate", "scale"],
         "Correct the largest silhouette and proportion differences before working on surface detail."),
        ("Review", ["capture_viewport", "asset_preflight"],
         "Capture the same framing after changes. Report visible differences and mesh findings separately."),
    ],
    "prop": [
        ("Inspect the scene and confirm the brief", ["session", "scene_info", "scene_objects"],
         "Identify the target asset and use the requested dimensions, triangle budget and target format when provided."),
        ("Block out the form", ["create", "transform_batch", "reparent"],
         "Establish the silhouette and dimensions before applying materials."),
        ("Develop the form", ["modifiers", "add_modifier", "asset_preflight"],
         "Check the current modifier order. Use a bevel for edge highlights, solidify for thin surfaces, "
         "or subdivision for smooth forms. Check evaluated geometry against the triangle budget."),
        ("Edit topology", ["mesh_components", "edit_mesh"],
         "Inspect component indices before extruding faces, beveling edges or merging vertices."),
        ("Prepare UVs", ["uv_info", "uv_check", "project_uv"],
         "Review the intended UV map and tile. Planar projection can create a fresh map for flat surfaces."),
        ("Check the handoff", ["assign_material", "asset_preflight", "set_view", "capture_viewport"],
         "Review material coverage, topology and requested budget. Capture an overview and a profile."),
        ("Deliver the file", ["export_glb"],
         "For a requested static GLB delivery, export the approved mesh names to the requested path. "
         "Use the reported file path and exported triangle count in the handoff."),
    ],
    "animation": [
        ("Establish timing", ["scene_info", "set_playback_range"],
         "Check the frame rate and range, then identify the key poses and their frames."),
        ("Animate", ["animation_info", "keyframe_batch", "keyframes"],
         "Inspect the active Action, key local transform channels in a batch, and verify the stored interpolation."),
        ("Review poses", ["set_current_frame", "capture_viewport"],
         "Check the first, middle and last poses, plus any frame with a suspected contact or silhouette issue."),
        ("Compare rendered frames", ["render_contact_sheet"],
         "Render the key poses together from one camera so framing, silhouette and contact are easy to compare."),
        ("Deliver animation", ["export_animation", "render_sequence"],
         "Export animated or skinned assets, or deliver the requested frames as a PNG sequence."),
    ],
    "asset_review": [
        ("Identify the asset", ["scene_objects", "inspect"],
         "Resolve the intended mesh by its actual Blender name and check its transform."),
        ("Check the mesh and UVs", ["asset_preflight", "uv_info", "uv_check"],
         "Supply the requested triangle budget, UV map and tile, and any closed-surface requirement."),
        ("Collect visual evidence", ["set_view", "capture_viewport"],
         "Capture an overview, a front or side profile, and wireframe when topology is under review."),
        ("Report findings", [],
         "Report blockers, warnings and visual findings. Recheck affected items after fixes."),
    ],
    "lookdev": [
        ("Inspect the stage", ["stage_info", "scene_info"],
         "Identify the active camera, lights and output aspect ratio."),
        ("Build the shot", ["create_camera", "activate_camera", "create_light", "assign_material"],
         "Choose a target and lens for the camera, then place a key light and any needed fill."),
        ("Compare the shot", ["set_view", "capture_viewport"],
         "Capture the camera view before and after changes, with the same framing and shading."),
        ("Render the preview", ["render_preview"],
         "Render a PNG of the requested camera so the lighting and materials can be reviewed together."),
    ],
    "textures": [
        ("Check UVs and source textures", ["uv_check", "material_textures"],
         "Inspect the target UV map and find missing source images before connecting or baking textures."),
        ("Build and bake the material", ["set_pbr_texture", "bake_texture", "material_textures", "capture_viewport"],
         "Connect the requested PBR maps and bake a PNG when the delivery needs a standalone texture."),
    ],
    "rigging": [
        ("Build the skeleton", ["create_armature", "rig_info"],
         "Describe bone endpoints in scene units and provide names for the parent relationships."),
        ("Bind the mesh", ["mesh_components", "set_skin_weights", "rig_info", "capture_viewport"],
         "Assign deform-bone weights to known vertex indices, then review coverage before animation."),
    ],
}
FRAME = {"type": "integer", "minimum": 0, "maximum": 1048574}
TIMELINE_FRAME = {"type": "number", "minimum": -1048574, "maximum": 1048574}
RENDER_FILE = {"type": "string", "minLength": 1, "maxLength": 900}
RENDER_SIZE = {"type": "integer", "minimum": 128, "maximum": 1024}
RENDER_SAMPLES = {"type": "integer", "minimum": 1, "maximum": 64}
PAGE = {"offset": {"type": "integer", "minimum": 0},
        "limit": {"type": "integer", "minimum": 1, "maximum": 100}}
TILE_COORDINATE = {"type": "integer", "minimum": -1000000, "maximum": 1000000}
XYZ = dict(x=NUMBER, y=NUMBER, z=NUMBER)
LOCAL_VECTOR = {"type": "array", "minItems": 3, "maxItems": 3, "items": NUMBER}
TRANSFORM_FIELDS = {"name": NAME, "location": LOCAL_VECTOR, "rotation_degrees": LOCAL_VECTOR,
                    "scale": LOCAL_VECTOR}
UNIT = {"type": "number", "minimum": 0, "maximum": 1}
OBJECT_TYPES = ["MESH", "CURVE", "SURFACE", "META", "FONT", "ARMATURE", "LATTICE", "EMPTY",
                "CAMERA", "LIGHT", "SPEAKER", "LIGHT_PROBE", "CURVES", "POINTCLOUD", "VOLUME",
                "GREASEPENCIL"]
CHANNEL = {"type": "string", "enum": [f"{kind}_{axis}"
           for kind in ("location", "rotation", "scale") for axis in "xyz"]}
KEYFRAME_FIELDS = {"name": NAME, "bone": NAME, "channel": CHANNEL, "frame": TIMELINE_FRAME, "value": NUMBER,
                   "interpolation": {"type": "string", "enum": ["constant", "linear", "bezier"]}}
BONE_FIELDS = {"name": NAME, "head": LOCAL_VECTOR, "tail": LOCAL_VECTOR, "parent": NAME}
WEIGHT_ENTRY = {"type": "object", "required": ["bone", "weight"], "additionalProperties": False,
                "properties": {"bone": NAME, "weight": UNIT}}
VERTEX_WEIGHTS = {"type": "object", "required": ["vertex", "weights"], "additionalProperties": False,
                  "properties": {"vertex": {"type": "integer", "minimum": 0},
                                 "weights": {"type": "array", "minItems": 1, "maxItems": 8,
                                             "items": WEIGHT_ENTRY}}}
CONNECT_HINT = ("In Blender's 3D Viewport press N, open RAH, and click Connect. "
                "If the RAH tab is missing, run blender.prepare_bridge to get the add-on file.")
TOOLS = [
    tool("locate", "Find the installed Blender executable on this Windows machine before launch.", "read"),
    tool("addon_guide", "Start here to write a Blender Python add-on. Returns a working operator and "
         "Text Editor testing instructions without opening Blender or running shell commands.", "read"),
    tool("session", "Check whether a Blender scene is connected to RAH. Returns its executable, "
         "versions and scene when connected, or connection instructions. Never launches Blender.", "read"),
    tool("doctor", "Check the local Blender installation and RAH bridge without launching Blender.", "read"),
    tool("bridge_source", "Get the bundled RAH Blender Bridge installer source for direct download.", "read"),
    tool("capture_viewport", "Capture a PNG of the connected Blender 3D Viewport for visual verification. "
         "Requires a visible desktop viewport. max_size is the longest edge in pixels (default 768).", "read",
         optional=("max_size",), max_size={"type": "integer", "minimum": 128, "maximum": 1024}),
    tool("workflow", "Plan a Blender reference match, prop, animation, lookdev, or asset review using RAH tools.",
         "read", goal={"type": "string", "enum": list(WORKFLOWS)}),
    tool("set_view", "Set a preset view angle and optional shading in the connected Blender 3D Viewport. "
         "Use capture_viewport afterwards.", "write", optional=("shading",),
         angle={"type": "string", "enum": ["current", "front", "back", "left", "right", "top", "bottom",
                                           "isometric", "camera"]},
         shading={"type": "string", "enum": ["solid", "wireframe", "material", "rendered"]}),
    tool("prepare_bridge", "Write the bundled RAH Bridge add-on file locally and return its install steps.", "write"),
    tool("list", "List object names in the current scene or selection.", "read",
         scope={"type": "string", "enum": ["scene", "selection"]}),
    tool("inspect", "Read an object's type, world transform, local scale and parent.", "read", name=NAME),
    tool("scene_info", "Read the active Blender scene, file, units, selection and playback settings.", "read"),
    tool("stage_info", "Read the render engine, active camera and output dimensions. List cameras and lights.", "read",
         optional=PAGE, **PAGE),
    tool("create_camera", "Create an undoable perspective or orthographic camera aimed at a world-space target.",
         "write", optional=("projection", "lens_mm", "ortho_scale", "make_active"),
         name=NAME, position=LOCAL_VECTOR, target=LOCAL_VECTOR,
         projection={"type": "string", "enum": ["perspective", "orthographic"]},
         lens_mm={"type": "number", "minimum": 1}, ortho_scale={"type": "number", "minimum": 0.0001},
         make_active={"type": "boolean"}),
    tool("activate_camera", "Set an existing camera as the scene's active camera in one undo step.", "write",
         name=NAME),
    tool("create_light", "Create an undoable point, area, or sun light. Area and sun lights aim at a target. "
         "Use linear RGB color and Blender energy units.", "write",
         optional=("target", "color", "size"), name=NAME, position=LOCAL_VECTOR,
         kind={"type": "string", "enum": ["point", "area", "sun"]},
         energy={"type": "number", "minimum": 0}, target=LOCAL_VECTOR,
         color={"type": "array", "minItems": 3, "maxItems": 3, "items": UNIT},
         size={"type": "number", "minimum": 0.0001}),
    tool("scene_objects", "Page through objects in the active scene, optionally filtered by Blender type.", "read",
         optional=("object_type", *PAGE), object_type={"type": "string", "enum": OBJECT_TYPES}, **PAGE),
    tool("mesh_info", "Read mesh topology counts, UV layers and material slots before modifiers.", "read",
         name=NAME),
    tool("mesh_components", "Page through zero-based components of a mesh before modifiers.", "read",
         optional=PAGE, name=NAME, scope={"type": "string", "enum": ["vertices", "edges", "faces"]}, **PAGE),
    tool("edit_mesh", "Undoable indexed topology edits: extrude faces with a local offset, bevel edges, or merge vertices at their center.",
         "write", optional=("offset_vector", "width", "segments"), name=NAME,
         operation={"type": "string", "enum": ["extrude", "bevel", "merge"]},
         indices={"type": "array", "minItems": 1, "maxItems": 64, "uniqueItems": True,
                  "items": {"type": "integer", "minimum": 0}},
         offset_vector=LOCAL_VECTOR, width={"type": "number", "minimum": 0.000001},
         segments={"type": "integer", "minimum": 1, "maximum": 16}),
    tool("create_armature", "Create an undoable armature with named bones, local head and tail positions, and optional parents.",
         "write", name=NAME, bones={"type": "array", "minItems": 1, "maxItems": 64,
                                   "items": {"type": "object", "required": ["name", "head", "tail"],
                                             "additionalProperties": False, "properties": BONE_FIELDS}}),
    tool("rig_info", "Inspect an armature hierarchy or the skin coverage of a mesh bound to an armature.",
         "read", optional=("armature", *PAGE), name=NAME, armature=NAME, **PAGE),
    tool("set_skin_weights", "Bind to one armature and replace deform weights for specified vertices. "
         "Normalizes each supplied weight list and keeps unrelated vertex groups.",
         "write", name=NAME, armature=NAME,
         vertices={"type": "array", "minItems": 1, "maxItems": 128, "items": VERTEX_WEIGHTS}),
    tool("asset_preflight", "Check evaluated mesh topology, UVs, material coverage and an optional triangle budget "
         "before delivery. Reports fixable findings and does not edit the scene.", "read", name=NAME,
         optional=("triangle_budget", "closed_surface", "require_uv", "evaluated"),
         triangle_budget={"type": "integer", "minimum": 1},
         closed_surface={"type": "boolean"}, require_uv={"type": "boolean"}, evaluated={"type": "boolean"}),
    tool("modifiers", "Page through a Blender object's modifier stack in evaluation order. Shows whether each "
         "modifier is enabled in the viewport and for rendering.", "read", optional=PAGE, name=NAME, **PAGE),
    tool("add_modifier", "Add an undoable bevel, solidify, or subdivision modifier to the end of a mesh stack. "
         "Use asset_preflight to inspect the evaluated topology.", "write",
         optional=("modifier_name", "width", "segments", "thickness", "levels"),
         name=NAME, kind={"type": "string", "enum": list(MODIFIER_FIELDS)}, modifier_name=NAME,
         width={"type": "number", "minimum": 0}, segments={"type": "integer", "minimum": 1, "maximum": 16},
         thickness=NUMBER, levels={"type": "integer", "minimum": 0, "maximum": 4}),
    tool("export_glb", "Export named meshes at the current frame as a static GLB with modifiers. "
         "Checks the exported triangle count and preserves the user's object selection. "
         "The absolute output path must be new.", "write", optional=("triangle_budget",),
         objects={"type": "array", "minItems": 1, "maxItems": 32, "uniqueItems": True, "items": NAME},
         file={"type": "string", "minLength": 1, "maxLength": 900},
         triangle_budget={"type": "integer", "minimum": 1}),
    tool("export_animation", "Export named meshes and armatures to a new animated GLB or FBX file. "
         "Includes the armatures used by the requested meshes.", "write",
         objects={"type": "array", "minItems": 1, "maxItems": 32, "uniqueItems": True, "items": NAME},
         file=RENDER_FILE),
    tool("render_preview", "Render a PNG from the connected Blender scene in a separate CPU Cycles worker. "
         "Defaults to the active camera, current frame, eight samples and a maximum side of 768 pixels. "
         "The absolute output path must be new.", "write", optional=("camera", "frame", "max_size", "samples"),
         file=RENDER_FILE, camera=NAME, frame=TIMELINE_FRAME, max_size=RENDER_SIZE, samples=RENDER_SAMPLES),
    tool("render_contact_sheet", "Render two to nine specified frames from one camera and place them in a PNG grid "
         "in the given order. Defaults to four samples and a maximum side of 768 pixels for the entire sheet.",
         "write", optional=("camera", "columns", "max_size", "samples"), file=RENDER_FILE, camera=NAME,
         frames={"type": "array", "minItems": 2, "maxItems": 9, "uniqueItems": True, "items": TIMELINE_FRAME},
         columns={"type": "integer", "minimum": 1, "maximum": 4}, max_size=RENDER_SIZE, samples=RENDER_SAMPLES),
    tool("render_sequence", "Render named frames to PNG files and a manifest in a new output directory. "
         "This CPU Cycles job can be cancelled without publishing a partial sequence.",
         "write", optional=("camera", "max_size", "samples"), directory=RENDER_FILE, camera=NAME,
         frames={"type": "array", "minItems": 1, "maxItems": 32, "uniqueItems": True, "items": TIMELINE_FRAME},
         max_size=RENDER_SIZE, samples=RENDER_SAMPLES),
    tool("bake_texture", "Bake a mesh's diffuse color, tangent normal, or ambient occlusion to a new PNG from a scene copy.",
         "write", optional=("uv_map", "size"), name=NAME, file=RENDER_FILE, uv_map=NAME, size=RENDER_SIZE,
         bake_pass={"type": "string", "enum": ["diffuse_color", "normal", "ambient_occlusion"]}),
    tool("uv_info", "List UV maps on the base mesh and identify the active and render UV maps.", "read",
         optional=PAGE, name=NAME, **PAGE),
    tool("uv_check", "Check UVs on a named map or the active map for invalid coordinates, degenerate faces, "
         "faces outside a tile, and positive-area overlaps. Returns paged face findings.", "read",
         optional=("uv_map", "tile_u", "tile_v", "check_overlap", *PAGE), name=NAME, uv_map=NAME,
         tile_u=TILE_COORDINATE, tile_v=TILE_COORDINATE, check_overlap={"type": "boolean"}, **PAGE),
    tool("project_uv", "Create a new undoable planar UV map on the base mesh using a local plane. "
         "Fits the projection into the first UV tile, preserving aspect ratio. Existing maps are preserved.", "write",
         optional=("margin", "activate"), name=NAME, uv_map=NAME,
         plane={"type": "string", "enum": ["xy", "xz", "yz"]},
         margin={"type": "number", "minimum": 0, "maximum": 0.49}, activate={"type": "boolean"}),
    tool("transform_batch", "Set local location, Euler rotation in degrees, or scale on up to 32 objects "
         "as one Blender undo step. Each object may appear once. Requires Object Mode.",
         "write", changes={"type": "array", "minItems": 1, "maxItems": 32,
                           "items": {"type": "object", "properties": TRANSFORM_FIELDS, "required": ["name"],
                                     "minProperties": 2, "additionalProperties": False}}),
    tool("materials", "Page through materials in the open Blender file.", "read", optional=PAGE, **PAGE),
    tool("material_textures", "Inspect a material's image nodes and report missing image files and tiles.", "read",
         optional=PAGE, name=NAME, **PAGE),
    tool("set_pbr_texture", "Connect an existing image file to a Principled material channel, with appropriate color space.",
         "write", name=NAME, file=RENDER_FILE,
         channel={"type": "string", "enum": ["base_color", "roughness", "metallic", "normal", "emission"]}),
    tool("create_material", "Create a Principled BSDF material from linear RGB values between 0 and 1.", "write",
         name=NAME, r=UNIT, g=UNIT, b=UNIT),
    tool("assign_material", "Assign one material to the entire mesh in Object Mode.", "write",
         name=NAME, material=NAME),
    tool("select", "Replace the current selection with one selectable object in the active view layer.", "write",
         name=NAME),
    tool("create", "Create a mesh in Object Mode. Use the returned object name.", "write",
         shape={"type": "string", "enum": ["cube", "sphere", "cylinder", "plane", "cone"]}, name=NAME),
    tool("move", "Set an object's absolute world position in scene units.", "write",
         name=NAME, **XYZ),
    tool("rotate", "Set absolute world XYZ Euler rotation in degrees.", "write", name=NAME, **XYZ),
    tool("scale", "Set XYZ local scale factors.", "write", name=NAME, **XYZ),
    tool("reparent", "Set an object parent while preserving the world transform. Omit parent to clear it.", "write",
         optional=("parent",), name=NAME, parent=NAME),
    tool("set_playback_range", "Set the scene start and end frames, inclusive.", "write", start=FRAME, end=FRAME),
    tool("set_current_frame", "Set the current frame, with optional fractional subframe.", "write",
         frame={"type": "number", "minimum": -1048574, "maximum": 1048574}),
    tool("set_keyframe", "Insert or replace one local location, Euler rotation (degrees), or scale key.", "write",
         name=NAME, channel=CHANNEL, frame={"type": "number", "minimum": -1048574, "maximum": 1048574},
         value=NUMBER),
    tool("keyframes", "Page through object or bone keys in the active action and slot. Rotation values use degrees.",
         "read", optional=("bone", *PAGE), name=NAME, bone=NAME, channel=CHANNEL, **PAGE),
    tool("animation_info", "Inspect an object's active Action and slot, channel frame ranges, and counts of NLA "
         "tracks and drivers.", "read", optional=PAGE, name=NAME, **PAGE),
    tool("keyframe_batch", "Add or replace up to 64 local transform keys across objects or named bones in one undo step. "
         "Writes independent active Action copies so shared source animations are preserved.", "write",
         keys={"type": "array", "minItems": 1, "maxItems": 64,
               "items": {"type": "object", "properties": KEYFRAME_FIELDS,
                         "required": ["name", "channel", "frame", "value"], "additionalProperties": False}}),
]


ADDON_SOURCE = '''bl_info = {
    "name": "RAH Hello",
    "blender": (5, 3, 0),
    "category": "Object",
}

import bpy


class RAH_OT_hello(bpy.types.Operator):
    bl_idname = "rah.hello"
    bl_label = "RAH Hello"

    def execute(self, context):
        self.report({"INFO"}, "Hello from Blender")
        return {"FINISHED"}


def register():
    bpy.utils.register_class(RAH_OT_hello)


def unregister():
    bpy.utils.unregister_class(RAH_OT_hello)


if __name__ == "__main__":
    register()
'''

RENDER_SOURCE = '''import json
import math
import sys
from pathlib import Path

import bpy
import imbuf


def place_panel(sheet, path, row, column, tile_width, tile_height, rows):
    panel = imbuf.load(str(path))
    try:
        if panel.size != (tile_width, tile_height):
            raise ValueError("Blender returned an unexpected contact sheet panel size")
        with sheet.with_buffer(write=True) as target, panel.with_buffer() as source:
            target_stride = target.shape[1] * 4
            panel_stride = tile_width * 4
            target_pixels = target.cast("B")
            source_pixels = source.cast("B")
            bottom = (rows - 1 - row) * tile_height
            for y in range(tile_height):
                start = (bottom + y) * target_stride + column * panel_stride
                target_pixels[start:start + panel_stride] = source_pixels[y * panel_stride:(y + 1) * panel_stride]
    finally:
        panel.free()

directory = Path(sys.argv[sys.argv.index("--") + 1])
job = json.loads((directory / "render.json").read_text(encoding="utf-8"))


def bake_texture(scene):
    bpy.context.window.scene = scene
    obj = scene.objects.get(job["bake_object"])
    if obj is None or obj.type != "MESH":
        raise ValueError("The specified bake mesh is missing from the scene copy")
    for selected in bpy.context.selected_objects:
        selected.select_set(False)
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    scene.render.engine = "CYCLES"
    scene.cycles.device = "CPU"
    scene.cycles.samples = job["samples"]
    size = job["max_size"]
    image = bpy.data.images.new("RAH Bake", width=size, height=size, alpha=True)
    material_indices = {face.material_index for face in obj.data.polygons}
    if not material_indices:
        raise ValueError("The bake mesh has no faces")
    for index in material_indices:
        material = obj.material_slots[index].material if index < len(obj.material_slots) else None
        if material is None or material.node_tree is None:
            raise ValueError("Every face must have a node material before baking")
        nodes = material.node_tree.nodes
        target = nodes.new("ShaderNodeTexImage")
        target.image = image
        nodes.active = target
    kind = {"diffuse_color": "DIFFUSE", "normal": "NORMAL", "ambient_occlusion": "AO"}[job["bake_pass"]]
    if kind != "DIFFUSE":
        image.colorspace_settings.name = "Non-Color"
    if bpy.ops.object.bake(type=kind, pass_filter={"COLOR"} if kind == "DIFFUSE" else set(),
                           use_selected_to_active=False, uv_layer=job["uv_map"], margin=8) != {"FINISHED"}:
        raise RuntimeError("Blender cancelled texture baking")
    image.filepath_raw = str(directory / "preview.png")
    image.file_format = "PNG"
    image.save()


def run_job():
    scene = bpy.data.scenes[job["scene"]]
    if "bake_object" in job:
        bake_texture(scene)
        return
    camera = scene.objects.get(job["camera"])
    if camera is None or camera.type != "CAMERA":
        raise ValueError("The specified camera is missing from the scene copy")
    for marker in scene.timeline_markers:
        if marker.camera is not None:
            marker.camera = None
    scene.camera = camera
    render = scene.render
    render.engine = "CYCLES"
    scene.cycles.device = "CPU"
    scene.cycles.samples = job["samples"]
    frames = job["frames"]
    columns = job["columns"]
    sequence = job["sequence"]
    rows = 1 if sequence else (len(frames) + columns - 1) // columns
    max_size = job["max_size"]
    scale = min(1, max_size / max(render.resolution_x * columns, render.resolution_y * rows))
    tile_width = render.resolution_x = min(max_size // columns, max(4, round(render.resolution_x * scale)))
    tile_height = render.resolution_y = min(max_size // rows, max(4, round(render.resolution_y * scale)))
    render.resolution_percentage = 100
    render.use_border = False
    render.use_multiview = False
    render.use_sequencer = False
    # File Output compositor nodes can write to paths saved in the original scene.
    render.use_compositing = False
    render.image_settings.file_format = "PNG"
    render.image_settings.color_depth = "8"
    render.use_file_extension = True
    output = directory / "preview.png"
    sheet = None
    if sequence:
        (directory / "sequence").mkdir()
        render.use_persistent_data = True
    elif len(frames) > 1:
        render.image_settings.color_mode = "RGBA"
        render.use_persistent_data = True
        sheet = imbuf.new((tile_width * columns, tile_height * rows), planes=32)
    try:
        if sheet is not None:
            with sheet.with_buffer(write=True) as pixels:
                pixels.cast("B")[:] = bytes((48, 48, 48, 255)) * (sheet.size[0] * sheet.size[1])
        for index, frame in enumerate(frames):
            whole = math.floor(frame)
            scene.frame_set(whole, subframe=frame - whole)
            if sequence:
                panel = directory / "sequence" / f"frame-{index + 1:04d}.png"
            else:
                panel = directory / "panel.png" if sheet is not None else output
            render.filepath = str(panel)
            if bpy.ops.render.render(scene=scene.name, write_still=True) != {"FINISHED"} or not panel.is_file():
                raise RuntimeError(f"Blender did not render frame {frame}")
            if sheet is not None:
                row, column = divmod(index, columns)
                place_panel(sheet, panel, row, column, tile_width, tile_height, rows)
                panel.unlink()
        if sheet is not None:
            imbuf.write(sheet, filepath=str(output))
    finally:
        if sheet is not None:
            sheet.free()


try:
    run_job()
except Exception as exc:
    (directory / "error.txt").write_text(str(exc)[:1500], encoding="utf-8")
    raise
'''


class InvalidInput(ValueError):
    pass


class NotStarted(Exception):
    pass


def validate(name, arguments):
    spec = next((tool for tool in TOOLS if tool["name"] == name), None)
    if spec is None:
        raise InvalidInput("Unknown Blender tool")
    validate_object(arguments, spec["input_schema"])
    if name == TRANSFORM_BATCH:
        names = [change["name"] for change in arguments["changes"]]
        if len(names) != len(set(names)):
            raise InvalidInput("An object may appear only once in a transform batch")
    if name == KEYFRAME_BATCH:
        keys = [(key["name"], key.get("bone"), key["channel"], struct.pack("<f", key["frame"]))
                for key in arguments["keys"]]
        if len(keys) != len(set(keys)):
            raise InvalidInput("Each object, channel and frame combination may appear only once")
    if name == "blender.edit_mesh":
        operation = arguments["operation"]
        options = arguments.keys() - {"name", "operation", "indices"}
        if operation == "extrude" and (options != {"offset_vector"} or not any(arguments["offset_vector"])):
            raise InvalidInput("Extrude requires a nonzero offset_vector")
        if operation == "bevel" and ("width" not in options or options - {"width", "segments"}):
            raise InvalidInput("Bevel requires width and accepts optional segments")
        if operation == "merge" and (options or len(arguments["indices"]) < 2):
            raise InvalidInput("Merge requires at least two vertex indices")
    if name == "blender.add_modifier":
        kind = arguments["kind"]
        unexpected = arguments.keys() - {"name", "kind", "modifier_name", *MODIFIER_FIELDS[kind]}
        if unexpected:
            raise InvalidInput(f"{kind} does not accept: " + ", ".join(sorted(unexpected)))
    if name in {EXPORT_GLB, EXPORT_ANIMATION, RENDER_PREVIEW, RENDER_CONTACT_SHEET, BAKE_TEXTURE}:
        path = Path(arguments["file"])
        is_reserved = getattr(os.path, "isreserved", lambda entry: entry.is_reserved())
        suffixes = (".glb", ".fbx") if name == EXPORT_ANIMATION else ((".glb",) if name == EXPORT_GLB else (".png",))
        if (not path.is_absolute() or path.suffix.lower() not in suffixes
                or any(":" in part for part in path.parts[1:]) or is_reserved(path)):
            raise InvalidInput("file must be an absolute path ending in " + " or ".join(suffixes))
    if name == RENDER_CONTACT_SHEET and arguments.get("columns", 1) > len(arguments["frames"]):
        raise InvalidInput("columns must not exceed the number of frames")
    if name == RENDER_SEQUENCE:
        path = Path(arguments["directory"])
        is_reserved = getattr(os.path, "isreserved", lambda entry: entry.is_reserved())
        if not path.is_absolute() or not path.name or any(":" in part for part in path.parts[1:]) or is_reserved(path):
            raise InvalidInput("directory must be an absolute new output directory")
    if name == "blender.create_camera":
        projection = arguments.get("projection", "perspective")
        other = "lens_mm" if projection == "orthographic" else "ortho_scale"
        if other in arguments:
            raise InvalidInput(f"{projection} does not accept {other}")
    if name == "blender.create_light":
        kind = arguments["kind"]
        if ("target" in arguments) != (kind != "point"):
            raise InvalidInput("Specify target for area and sun lights. Point lights use position only.")
        if "size" in arguments and kind != "area":
            raise InvalidInput("size is the width of an area light")


def validate_object(arguments, schema):
    fields = schema["properties"]
    required = set(schema["required"])
    if not isinstance(arguments, dict) or not required <= arguments.keys() <= fields.keys():
        raise InvalidInput("Required fields: " + ", ".join(schema["required"]) +
                           ". Accepted fields: " + ", ".join(fields))
    if len(arguments) < schema.get("minProperties", 0):
        raise InvalidInput("Each transform needs at least one of location, rotation_degrees, or scale")
    for key, value in arguments.items():
        validate_field(key, value, fields[key])


def validate_field(key, value, field):
    kind = field["type"]
    if kind == "object":
        validate_object(value, field)
    elif kind == "array":
        if not isinstance(value, list) or not field["minItems"] <= len(value) <= field["maxItems"]:
            raise InvalidInput(key + " must be an array of the specified length")
        for index, item in enumerate(value):
            validate_field(f"{key}[{index}]", item, field["items"])
        if field.get("uniqueItems") and len(value) != len(set(value)):
            raise InvalidInput(key + " must not contain duplicate entries")
    elif kind == "integer":
        if type(value) is not int or not field["minimum"] <= value <= field.get("maximum", 2147483647):
            raise InvalidInput(key + " must be an integer in range")
    elif kind == "boolean":
        if type(value) is not bool:
            raise InvalidInput(key + " must be a boolean")
    elif kind == "number":
        lo = field.get("minimum", -3.4028234e38)
        hi = field.get("maximum", 3.4028234e38)
        if type(value) not in (int, float) or not lo <= value <= hi:
            raise InvalidInput(key + " must be a finite number in range")
    elif not isinstance(value, str) or not value.strip() or len(value) > field.get("maxLength", 128) or "\0" in value:
        raise InvalidInput(f"{key} must be a nonempty string of at most {field.get('maxLength', 128)} characters")
    elif "enum" in field and value not in field["enum"]:
        raise InvalidInput(key + " must be one of: " + ", ".join(field["enum"]))


def try_lock(file):
    try:
        msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
    except OSError as exc:
        if exc.errno != errno.EACCES:
            raise
        return False
    return True


def active_scene(root):
    scenes = []
    for marker in root.glob("scene-*/ready"):
        try:
            with marker.with_name("active").open("r+b") as lease:
                if not try_lock(lease):
                    scenes.append(marker.parent)
        except FileNotFoundError:
            continue
    if len(scenes) > 1:
        raise NotStarted("Multiple RAH-connected Blender scenes. Close the extra connected windows.")
    return next(iter(scenes), None)


def executable_candidates():
    override = os.environ.get("RAH_BLENDER_EXE")
    if override:
        yield Path(override)
        return
    for directory in os.get_exec_path():
        if Path(directory).is_absolute():
            yield Path(directory) / "blender.exe"
    import winreg
    for hive in (winreg.HKEY_CURRENT_USER, winreg.HKEY_LOCAL_MACHINE):
        try:
            with winreg.OpenKey(hive, r"Software\Microsoft\Windows\CurrentVersion\App Paths\blender.exe") as key:
                executable, _ = winreg.QueryValueEx(key, None)
                yield Path(os.path.expandvars(executable.strip('"')))
        except OSError:
            pass
    programs = os.environ.get("ProgramFiles")
    if programs:
        yield from sorted(Path(programs).glob("Blender Foundation/Blender */blender.exe"), reverse=True)
    # Portable installs may only appear in the current user's launch history.
    store = r"Software\Microsoft\Windows NT\CurrentVersion\AppCompatFlags\Compatibility Assistant\Store"
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, store) as key:
            for index in range(winreg.QueryInfoKey(key)[1]):
                path = Path(winreg.EnumValue(key, index)[0])
                if path.name.lower() == "blender.exe":
                    yield path
    except OSError:
        pass


def locate():
    for candidate in executable_candidates():
        if candidate.is_absolute() and candidate.is_file():
            return {"executable": str(candidate)}
    return {"executable": None, "instructions": "Open Blender manually or set RAH_BLENDER_EXE "
            "to its absolute executable path before starting RAH."}


def bridge_root():
    return Path(os.environ["LOCALAPPDATA"]) / "rah" / "blender"


def stage_bridge(bridge):
    digest = hashlib.sha256(bridge.encode("utf-8")).hexdigest()[:16]
    folder = bridge_root() / "addon" / digest
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / "rah_blender_bridge.py"
    pending = folder / (uuid.uuid4().hex + ".tmp")
    try:
        pending.write_bytes(bridge.encode("utf-8"))
        pending.replace(path)
    finally:
        pending.unlink(missing_ok=True)
    return path


def desktop_scene(bridge):
    root = bridge_root()
    root.mkdir(parents=True, exist_ok=True)
    deadline = time.monotonic() + 90
    with (root / "startup.lock").open("a+b") as startup:
        while not try_lock(startup):
            if time.monotonic() >= deadline:
                raise NotStarted("Timed out waiting for Blender startup")
            time.sleep(0.1)
        scene = active_scene(root)
        if scene is None:
            installation = locate()
            if not installation["executable"]:
                raise NotStarted(installation["instructions"])
            arguments = subprocess.list2cmdline(["--python", str(stage_bridge(bridge))])
            os.startfile(installation["executable"], arguments=arguments)
        while scene is None:
            if time.monotonic() >= deadline:
                raise NotStarted("Blender did not connect. Check its window and startup dialogs.")
            time.sleep(0.2)
            scene = active_scene(root)
        return scene


def exchange(directory, name, arguments, timeout=45):
    base = directory / uuid.uuid4().hex
    pending, request, reply = (base.with_suffix(ext) for ext in (".in", ".request", ".reply"))
    deadline = time.monotonic() + timeout
    try:
        pending.write_text(json.dumps({"name": name, "arguments": arguments, "deadline": deadline}),
                           encoding="ascii")
        pending.replace(request)
        while not reply.is_file():
            if time.monotonic() >= deadline:
                raise RuntimeError("Blender timed out; inspect the scene before retrying")
            time.sleep(0.05)
        if name == VIEWPORT_CAPTURE:
            with reply.open("rb") as stream:
                data = stream.read(MAX_VIEWPORT_REPLY + 1)
            if len(data) > MAX_VIEWPORT_REPLY:
                raise RuntimeError("Viewport image is too large; retry with a smaller max_size")
        else:
            data = reply.read_bytes()
        response = json.loads(data)
        if "error" in response:
            raise RuntimeError(response["error"])
        return response["result"]
    finally:
        for path in (pending, request, reply):
            path.unlink(missing_ok=True)


def run_render_worker(program, arguments, working_directory, timeout, cancel=None):
    """Start Blender already attached to a kill-on-close Windows job."""
    import ctypes as c
    from ctypes import wintypes as w

    class BasicLimits(c.Structure):
        _fields_ = [("process_time", c.c_int64), ("job_time", c.c_int64), ("flags", w.DWORD),
                    ("min_working_set", c.c_size_t), ("max_working_set", c.c_size_t),
                    ("processes", w.DWORD), ("affinity", c.c_size_t), ("priority", w.DWORD),
                    ("scheduling", w.DWORD)]

    class JobLimits(c.Structure):
        _fields_ = [("basic", BasicLimits), ("io", c.c_uint64 * 6), ("memory", c.c_size_t * 4)]

    class StartupInfo(c.Structure):
        _fields_ = [("size", w.DWORD), ("reserved", w.LPWSTR), ("desktop", w.LPWSTR), ("title", w.LPWSTR),
                    ("position", w.DWORD * 2), ("dimensions", w.DWORD * 2), ("chars", w.DWORD * 2),
                    ("fill", w.DWORD), ("flags", w.DWORD), ("show_window", w.WORD),
                    ("reserved_size", w.WORD), ("reserved_buffer", c.c_void_p),
                    ("stdin", w.HANDLE), ("stdout", w.HANDLE), ("stderr", w.HANDLE)]

    class StartupInfoEx(c.Structure):
        _fields_ = [("startup", StartupInfo), ("attributes", c.c_void_p)]

    class ProcessInfo(c.Structure):
        _fields_ = [("process", w.HANDLE), ("thread", w.HANDLE), ("pid", w.DWORD), ("tid", w.DWORD)]

    kernel = c.WinDLL("kernel32", use_last_error=True)

    def win_api(name, returns, *args):
        function = getattr(kernel, name)
        function.argtypes = args
        function.restype = returns
        return function

    ptr = c.c_void_p
    create_job = win_api("CreateJobObjectW", w.HANDLE, ptr, w.LPCWSTR)
    set_job = win_api("SetInformationJobObject", w.BOOL, w.HANDLE, c.c_int, ptr, w.DWORD)
    init_attributes = win_api("InitializeProcThreadAttributeList", w.BOOL, ptr, w.DWORD, w.DWORD, ptr)
    set_attribute = win_api("UpdateProcThreadAttribute", w.BOOL, ptr, w.DWORD, c.c_size_t, ptr, c.c_size_t, ptr, ptr)
    delete_attributes = win_api("DeleteProcThreadAttributeList", None, ptr)
    start = win_api("CreateProcessW", w.BOOL, w.LPCWSTR, w.LPWSTR, ptr, ptr, w.BOOL, w.DWORD,
                    ptr, w.LPCWSTR, ptr, ptr)
    wait = win_api("WaitForSingleObject", w.DWORD, w.HANDLE, w.DWORD)
    exit_code = win_api("GetExitCodeProcess", w.BOOL, w.HANDLE, ptr)
    close = win_api("CloseHandle", w.BOOL, w.HANDLE)

    job = create_job(None, None)
    if not job:
        raise c.WinError(c.get_last_error())
    process = ProcessInfo()
    try:
        limits = JobLimits()
        limits.basic.flags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if not set_job(job, 9, c.byref(limits), c.sizeof(limits)):  # JobObjectExtendedLimitInformation
            raise c.WinError(c.get_last_error())
        size = c.c_size_t()
        init_attributes(None, 1, 0, c.byref(size))
        attributes = c.create_string_buffer(size.value)
        if not init_attributes(attributes, 1, 0, c.byref(size)):
            raise c.WinError(c.get_last_error())
        try:
            jobs = (w.HANDLE * 1)(job)
            if not set_attribute(attributes, 0, 0x2000D, jobs, c.sizeof(jobs), None, None):  # JOB_LIST
                raise c.WinError(c.get_last_error())
            startup = StartupInfoEx()
            startup.startup.size = c.sizeof(startup)
            startup.attributes = c.cast(attributes, ptr)
            command = c.create_unicode_buffer(subprocess.list2cmdline([str(program), *arguments]))
            flags = 0x80000 | subprocess.CREATE_NO_WINDOW  # EXTENDED_STARTUPINFO_PRESENT
            if not start(str(program), command, None, None, False, flags, None,
                         str(working_directory), c.byref(startup), c.byref(process)):
                raise c.WinError(c.get_last_error())
        finally:
            delete_attributes(attributes)
        deadline = time.monotonic() + timeout
        while True:
            if cancel is not None and cancel.is_set():
                raise RuntimeError("Blender rendering was cancelled")
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("Blender preview render timed out. Use fewer frames or samples, or a smaller image.")
            state = wait(process.process, max(1, min(100, int(remaining * 1000))))
            if state != 258:  # WAIT_TIMEOUT
                break
        result = w.DWORD()
        if state != 0 or not exit_code(process.process, c.byref(result)):
            raise c.WinError(c.get_last_error())
        return result.value
    finally:
        close(job)
        if process.process:
            wait(process.process, 3000)
            close(process.process)
        if process.thread:
            close(process.thread)


def inspect_png(preview, max_size):
    with preview.open("rb") as stream:
        header = stream.read(24)
    if len(header) != 24 or header[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR":
        raise RuntimeError("Blender returned an invalid PNG header")
    width, height = struct.unpack(">II", header[16:])
    if min(width, height) < 1 or max(width, height) > max_size:
        raise RuntimeError("Blender returned unexpected image dimensions")
    return {"width": width, "height": height, "bytes": preview.stat().st_size}


def render_preview(directory, name, args, cancel=None):
    sequence = name == RENDER_SEQUENCE
    bake = name == BAKE_TEXTURE
    destination = Path(args["directory"] if sequence else args["file"])
    if os.path.lexists(destination):
        raise FileExistsError("PNG destination already exists: " + str(destination))
    if not destination.parent.is_dir():
        raise InvalidInput("PNG destination folder does not exist: " + str(destination.parent))
    with tempfile.TemporaryDirectory(prefix=".rah-render-", dir=destination.parent) as staging_name:
        staging = Path(staging_name)
        snapshot = staging / "scene.blend"
        snapshot_args = {"snapshot": str(snapshot)}
        if bake:
            snapshot_args["bake_object"] = args["name"]
            if "uv_map" in args:
                snapshot_args["uv_map"] = args["uv_map"]
        elif "camera" in args:
            snapshot_args["camera"] = args["camera"]
        info = exchange(directory, RENDER_PREVIEW, snapshot_args, timeout=30)
        executable = Path(info["executable"])
        if not executable.is_absolute() or executable.suffix.lower() != ".exe" or not executable.is_file():
            raise RuntimeError("The connected Blender did not report an executable for the render worker")
        sheet = name == RENDER_CONTACT_SHEET
        frames = args["frames"] if sheet or sequence else [args.get("frame", info["frame"])]
        columns = args.get("columns", math.isqrt(len(frames) - 1) + 1) if sheet else 1
        rows = (len(frames) + columns - 1) // columns
        samples = args.get("samples", 4 if sheet or sequence else 8)
        max_size = args.get("size", 512) if bake else args.get("max_size", 768)
        job = {"scene": info["scene"], "samples": samples, "max_size": max_size}
        if bake:
            job.update(bake_object=args["name"], uv_map=info["uv_map"], bake_pass=args["bake_pass"])
        else:
            job.update(camera=info["camera"], frames=frames, columns=columns, sequence=sequence)
        (staging / "render.json").write_text(json.dumps(job), encoding="utf-8")
        script = staging / "render_preview.py"
        script.write_text(RENDER_SOURCE, encoding="utf-8")
        status = run_render_worker(executable, [
            "--background", "--factory-startup", "--disable-autoexec", "--threads", "4", str(snapshot),
            "--python-exit-code", "1", "--python", str(script), "--", str(staging),
        ], executable.parent, timeout=100, cancel=cancel)
        preview = staging / ("sequence" if sequence else "preview.png")
        if status or not preview.exists():
            error = staging / "error.txt"
            if error.is_file():
                raise RuntimeError("Blender preview failed: " + error.read_text(encoding="utf-8"))
            raise RuntimeError(f"Blender preview did not produce a PNG (exit code {status})")
        base = {"scene": info["scene"], "samples": samples, "engine": "cycles_cpu"}
        if bake:
            base.update(name=args["name"], uv_map=info["uv_map"], bake_pass=args["bake_pass"])
        else:
            base["camera"] = info["camera"]
        if sequence:
            files = []
            for index, frame in enumerate(frames, 1):
                filename = f"frame-{index:04d}.png"
                files.append({"file": filename, "frame": frame, **inspect_png(preview / filename, max_size)})
            (preview / "manifest.json").write_text(json.dumps({**base, "frames": files}, indent=2), encoding="utf-8")
            result = {"directory": str(destination), "frames": files, **base}
        else:
            result = {"file": str(destination), **base, **inspect_png(preview, max_size)}
        if cancel is not None and cancel.is_set():
            raise RuntimeError("Blender rendering was cancelled")
        preview.rename(destination)  # Windows rename preserves an existing destination.
    if sequence or bake:
        return result
    if sheet:
        result.update(frames=frames, columns=columns, rows=rows)
    else:
        result["frame"] = frames[0]
    return result


LEGACY_TOOLS = {"blender.list", "blender.inspect", "blender.create", "blender.move", "blender.session"}
UPDATE_HINT = "Reconnect Blender using the current RAH Bridge add-on. " + CONNECT_HINT
BRIDGE_UPGRADE = ("Run blender.prepare_bridge, then open the returned Python file in the connected "
                  "Blender window's Text Editor and click Run Script to update the live connection. "
                  "Install the updated add-on to keep it for future Blender sessions.")
CAPTURE_UPDATE_HINT = "Viewport capture requires an updated RAH Bridge. " + BRIDGE_UPGRADE
WORKFLOW_UPDATE_HINT = "Asset review and viewport controls require an updated RAH Bridge. " + BRIDGE_UPGRADE
BATCH_UPDATE_HINT = "Transform batches require an updated RAH Bridge. " + BRIDGE_UPGRADE
MODIFIER_UPDATE_HINT = "Modifier tools require an updated RAH Bridge. " + BRIDGE_UPGRADE
EXPORT_UPDATE_HINT = "GLB export requires an updated RAH Bridge. " + BRIDGE_UPGRADE
UV_UPDATE_HINT = "UV tools require an updated RAH Bridge. " + BRIDGE_UPGRADE
STAGING_UPDATE_HINT = "Camera and lighting tools require an updated RAH Bridge. " + BRIDGE_UPGRADE
RENDER_UPDATE_HINT = "Preview rendering requires an updated RAH Bridge. " + BRIDGE_UPGRADE
ANIMATION_UPDATE_HINT = "Animation batch tools require an updated RAH Bridge. " + BRIDGE_UPGRADE


def local_call(bridge, name, arguments, cancel=None):
    if name == "blender.locate":
        return locate()
    if name == "blender.bridge_source":
        return {"filename": "rah_blender_bridge.py", "source": bridge}
    if name == "blender.workflow":
        goal = arguments["goal"]
        return {"goal": goal, "steps": [
            {"task": task, "tools": ["blender." + tool_name for tool_name in tools], "guidance": guidance}
            for task, tools, guidance in WORKFLOWS[goal]
        ]}
    if name == "blender.addon_guide":
        return {
            "filename": "rah_hello.py", "python_source": ADDON_SOURCE,
            "instructions": "In Blender's Text Editor open the saved file and click Run Script once. "
                            "In the Python Console run bpy.ops.rah.hello(). Before running the script "
                            "again, unregister the operator with the cleanup command.",
            "cleanup": "bpy.utils.unregister_class(bpy.types.RAH_OT_hello)",
            "connection": CONNECT_HINT,
        }
    if name == "blender.prepare_bridge":
        return {"file": str(stage_bridge(bridge)),
                "instructions": "In Blender, open Edit > Preferences > Add-ons, use the upper-right "
                "menu to choose Install from Disk, select the returned Python file, and enable "
                "RAH Bridge. " + CONNECT_HINT,
                "update_current_window": "If already connected, open this Python file in Blender's "
                "Text Editor and click Run Script to update the connection without reopening Blender."}
    if name == "blender.doctor":
        installation = locate()
        try:
            directory = active_scene(bridge_root())
            if directory is None:
                session = {"connected": False, "instructions": CONNECT_HINT}
            elif not (directory / "session-info").exists():
                session = {"connected": None, "instructions": UPDATE_HINT}
            else:
                session = exchange(directory, "blender.session", {}, timeout=3)
                session["viewport_capture_supported"] = (directory / "viewport-capture").exists()
                session["asset_review_supported"] = (directory / "asset-review").exists()
                session["transform_batch_supported"] = (directory / "transform-batch").exists()
                session["modifier_tools_supported"] = (directory / "modifier-tools").exists()
                session["glb_export_supported"] = (directory / "glb-export").exists()
                session["uv_tools_supported"] = (directory / "uv-tools").exists()
                session["staging_tools_supported"] = (directory / "staging-tools").exists()
                session["preview_render_supported"] = (directory / "preview-render").exists()
                session["animation_tools_supported"] = (directory / "animation-tools").exists()
                session["mesh_edit_supported"] = (directory / "mesh-edit").exists()
                session["rig_tools_supported"] = (directory / "rig-tools").exists()
                session["animation_export_supported"] = (directory / "animation-export").exists()
                session["material_tools_supported"] = (directory / "material-tools").exists()
                session["bridge_current"] = ((directory / "bridge-v2").exists()
                                             and session["viewport_capture_supported"]
                                             and session["asset_review_supported"]
                                             and session["transform_batch_supported"]
                                             and session["modifier_tools_supported"]
                                             and session["glb_export_supported"]
                                             and session["uv_tools_supported"]
                                             and session["staging_tools_supported"]
                                             and session["preview_render_supported"]
                                             and session["animation_tools_supported"]
                                             and session["mesh_edit_supported"]
                                             and session["rig_tools_supported"]
                                             and session["animation_export_supported"]
                                             and session["material_tools_supported"])
                if not session["bridge_current"]:
                    session["instructions"] = BRIDGE_UPGRADE
        except (NotStarted, RuntimeError, OSError) as exc:
            session = {"connected": None, "error": str(exc)}
        return {"installation": installation, "session": session}
    try:
        if name in {"blender.session", VIEWPORT_CAPTURE, TRANSFORM_BATCH, EXPORT_GLB, EXPORT_ANIMATION, *RENDER_TOOLS,
                    *WORKFLOW_TOOLS, *MODIFIER_TOOLS, *UV_TOOLS, *STAGING_TOOLS, *ANIMATION_TOOLS,
                    *MESH_EDIT_TOOLS, *RIG_TOOLS, *MATERIAL_TOOLS}:
            directory = active_scene(bridge_root())
            if directory is None:
                if name != "blender.session":
                    raise NotStarted(CONNECT_HINT)
                return {"connected": False, "instructions": CONNECT_HINT}
            if name == VIEWPORT_CAPTURE and not (directory / "viewport-capture").exists():
                raise NotStarted(CAPTURE_UPDATE_HINT)
            if name in WORKFLOW_TOOLS and not (directory / "asset-review").exists():
                raise NotStarted(WORKFLOW_UPDATE_HINT)
            if name == TRANSFORM_BATCH and not (directory / "transform-batch").exists():
                raise NotStarted(BATCH_UPDATE_HINT)
            if name in MODIFIER_TOOLS and not (directory / "modifier-tools").exists():
                raise NotStarted(MODIFIER_UPDATE_HINT)
            if name == EXPORT_GLB and not (directory / "glb-export").exists():
                raise NotStarted(EXPORT_UPDATE_HINT)
            if name == EXPORT_ANIMATION and not (directory / "animation-export").exists():
                raise NotStarted("Animation export requires an updated RAH Bridge. " + BRIDGE_UPGRADE)
            if name in UV_TOOLS and not (directory / "uv-tools").exists():
                raise NotStarted(UV_UPDATE_HINT)
            needs_staging = name in STAGING_TOOLS or (name == "blender.set_view" and arguments["angle"] == "camera")
            if needs_staging and not (directory / "staging-tools").exists():
                raise NotStarted(STAGING_UPDATE_HINT)
            if name in RENDER_TOOLS and not (directory / "preview-render").exists():
                raise NotStarted(RENDER_UPDATE_HINT)
            if name in ANIMATION_TOOLS and not (directory / "animation-tools").exists():
                raise NotStarted(ANIMATION_UPDATE_HINT)
            if name in MESH_EDIT_TOOLS and not (directory / "mesh-edit").exists():
                raise NotStarted("Mesh editing requires an updated RAH Bridge. " + BRIDGE_UPGRADE)
            if name in RIG_TOOLS and not (directory / "rig-tools").exists():
                raise NotStarted("Rigging requires an updated RAH Bridge. " + BRIDGE_UPGRADE)
            if name in {*MATERIAL_TOOLS, BAKE_TEXTURE} and not (directory / "material-tools").exists():
                raise NotStarted("Texture tools require an updated RAH Bridge. " + BRIDGE_UPGRADE)
            if not (directory / "session-info").exists():
                raise NotStarted(UPDATE_HINT)
        else:
            directory = desktop_scene(bridge)
    except OSError as exc:
        raise NotStarted(str(exc)) from exc
    if name not in LEGACY_TOOLS and not (directory / "bridge-v2").exists():
        raise NotStarted(UPDATE_HINT)
    if name in {EXPORT_GLB, EXPORT_ANIMATION}:
        return exchange(directory, name, arguments, timeout=120)
    if name in RENDER_TOOLS:
        return render_preview(directory, name, arguments, cancel)
    return exchange(directory, name, arguments)


def call(bridge, name, arguments, cancel=None):
    validate(name, arguments)
    result = local_call(bridge, name, arguments, cancel)
    content = [{"type": "json", "json": result}]
    if name == VIEWPORT_CAPTURE:
        png = result.pop("png", None)
        if not isinstance(png, str) or not png.startswith("iVBORw0KGgo") or len(png) > MAX_VIEWPORT_REPLY:
            raise RuntimeError("Blender returned an invalid viewport PNG")
        content.append({"type": "image", "media_type": "image/png", "data": png})
    return {"content": content}


def receive_requests(first_line, requests, active, lock):
    lines = sys.stdin.buffer if first_line is None else chain((first_line,), sys.stdin.buffer)
    try:
        for line in lines:
            msg = json.loads(line)
            if msg.get("method") == "$/cancel":
                with lock:
                    event = active.get(msg.get("params", {}).get("id"))
                    if event is not None:
                        event.set()
            elif "id" in msg:
                event = Event()
                with lock:
                    active[msg["id"]] = event
                requests.put((msg, event))
                if msg.get("method") == "shutdown":
                    break
    finally:
        requests.put((None, None))


def run(first_line=None):
    bridge = None
    requests, active, lock = Queue(), {}, Lock()
    # This reader is owned by the adapter process. It remains responsive while Blender renders.
    Thread(target=receive_requests, args=(first_line, requests, active, lock), daemon=True).start()
    while True:
        msg, cancel = requests.get()
        if msg is None:
            break
        method = msg.get("method")
        params = msg.get("params", {})
        response = {"id": msg["id"], "jsonrpc": "2.0"}
        try:
            if method == "initialize":
                bridge = (params.get("config") or {}).get("bridge")
                if not isinstance(bridge, str) or not bridge:
                    raise InvalidInput("Expected the bundled Blender bridge")
                response["result"] = {"protocol": 2, "version": "0.1.0", "provides": ["tools"],
                                      "requires": [], "tools": TOOLS}
            elif method == "tools/call":
                if cancel.is_set():
                    raise NotStarted("Blender tool call was cancelled before it started")
                response["result"] = call(bridge, params["name"], params.get("arguments", {}), cancel)
            elif method == "shutdown":
                response["result"] = {}
            else:
                response["error"] = {"code": -32601, "message": "Unknown method"}
        except (InvalidInput, NotStarted) as exc:
            kind = "not_started" if isinstance(exc, NotStarted) else "invalid_input"
            response["error"] = {"code": -32602, "message": str(exc), "data": {"kind": kind}}
        except Exception as exc:
            response["error"] = {"code": -32000, "message": str(exc)}
        with lock:
            active.pop(msg["id"], None)
        print(json.dumps(response, allow_nan=False), flush=True)
        if method == "shutdown":
            break


if __name__ == "__main__":
    run()
