"""Typed scene operations for the existing Maya command port."""


def describe(tool, ident, node):
    node_field = {"type": "string", "pattern": "^" + node + "$"}
    name_field = {"type": "string", "pattern": "^" + ident + "$"}
    number = {"type": "number"}
    color = {"type": "number", "minimum": 0, "maximum": 1}
    channel = {"type": "string", "enum": [
        prefix + axis for prefix in ("translate", "rotate", "scale") for axis in ("X", "Y", "Z")
    ]}
    page = {"offset": {"type": "integer", "minimum": 0},
            "limit": {"type": "integer", "minimum": 1, "maximum": 100}}
    return [
        tool("scene_info", "Read the scene file, modified state, units, up axis, current frame and playback range.",
             "read"),
        tool("scene_nodes", "Page through full DAG paths and their parents. Filter by node_type when needed. "
             "Pass next_offset as offset to continue (default limit 50).", "read", required=[],
             node_type={"type": "string", "enum": ["transform", "joint", "mesh", "camera"]}, **page),
        tool("mesh_info", "Read polygon counts for one mesh shape or a transform with one non-intermediate mesh shape. "
             "Use the full shape path if several shapes share a transform.", "read", node=node_field),
        tool("materials", "Page through scene materials and their shading groups (default limit 50).",
             "read", required=[], **page),
        tool("create_material", "Create a Lambert material and shading group. RGB channels range from 0 to 1. "
             "Use the returned shading_group with maya.assign_material.", "write",
             name=name_field, r=color, g=color, b=color),
        tool("assign_material", "Apply a shading group to an entire polygon mesh. Pass the shape path, "
             "or a transform with one non-intermediate mesh shape. Use maya.materials to find shading groups.", "write",
             node=node_field, shading_group=node_field),
        tool("set_playback_range", "Set the inclusive playback range in the scene's time units.", "write",
             start=number, end=number),
        tool("set_current_frame", "Set the current timeline frame in the scene's time units.", "write",
             frame=number),
        tool("set_keyframe", "Key one local translate, rotate or scale channel at a frame. "
             "Pass a full DAG path for ambiguous names.", "write",
             node=node_field, channel=channel, frame=number, value=number),
        tool("keyframes", "Page through the time and value of keys on a single local transform channel "
             "(default limit 50).", "read", required=["node", "channel"], node=node_field, channel=channel, **page),
    ]


COMMON = '''from maya import cmds


def unique_node(name, node_type):
    matches = cmds.ls(name, long=True, allPaths=True, type=node_type) or []
    if "|" in name:
        # With allPaths, Maya can return sibling instance paths even for a full name.
        path = name.replace("|:", "|").lstrip(":")
        if path.startswith("|"):
            matches = [match for match in matches if match == path]
        else:
            matches = [match for match in matches if match.endswith("|" + path)]
    if len(matches) != 1:
        detail = "No matching node" if not matches else "Ambiguous node; use a full DAG path"
        raise ValueError(f"{detail}: {name}")
    return matches[0]


def mesh_shape(name):
    path = unique_node(name, "dagNode")
    if cmds.nodeType(path) == "mesh" and not cmds.getAttr(path + ".intermediateObject"):
        return path
    shapes = cmds.listRelatives(path, shapes=True, noIntermediate=True, type="mesh", fullPath=True) or []
    if len(shapes) != 1:
        raise ValueError(f"Expected one non-intermediate mesh shape; pass its full DAG path: {name}")
    return shapes[0]


def page(items, args):
    offset = args.get("offset", 0)
    end = offset + args.get("limit", 50)
    return dict(total=len(items), offset=offset, next_offset=end if end < len(items) else None,
                items=items[offset:end])


def reply(action, args):
    import json
    try:
        return json.dumps(dict(value=operation(args)), allow_nan=False)
    except Exception as exc:
        return json.dumps(dict(error=str(exc), stdout="", stderr=""))
'''

HANDLERS = {
    "maya.scene_info": '''
def operation(args):
    return dict(
        scene=cmds.file(query=True, sceneName=True),
        modified=cmds.file(query=True, modified=True),
        linear_unit=cmds.currentUnit(query=True, linear=True),
        angle_unit=cmds.currentUnit(query=True, angle=True),
        time_unit=cmds.currentUnit(query=True, time=True),
        up_axis=cmds.upAxis(query=True, axis=True),
        current_frame=cmds.currentTime(query=True),
        playback_start=cmds.playbackOptions(query=True, minTime=True),
        playback_end=cmds.playbackOptions(query=True, maxTime=True),
    )
''',
    "maya.scene_nodes": '''
def operation(args):
    filters = {"type": args["node_type"]} if "node_type" in args else {}
    paths = sorted(set(cmds.ls(dag=True, allPaths=True, long=True, **filters) or []))
    result = page(paths, args)
    result["items"] = [
        dict(path=path, parent=path.rpartition("|")[0] or None, type=cmds.nodeType(path))
        for path in result["items"]
    ]
    return result
''',
    "maya.mesh_info": '''
def operation(args):
    path = mesh_shape(args["node"])
    counts = cmds.polyEvaluate(path, vertex=True, edge=True, face=True, triangle=True, uvcoord=True)
    return dict(path=path, vertices=counts["vertex"], edges=counts["edge"],
                faces=counts["face"], triangles=counts["triangle"], uvs=counts["uvcoord"])
''',
    "maya.materials": '''
def operation(args):
    result = page(sorted(cmds.ls(materials=True, long=True) or []), args)
    result["items"] = [
        dict(material=name, type=cmds.nodeType(name),
             shading_groups=sorted(set(cmds.listConnections(
                 name, source=False, destination=True, type="shadingEngine") or [])))
        for name in result["items"]
    ]
    return result
''',
    "maya.create_material": '''
def operation(args):
    material = group = None
    cmds.undoInfo(openChunk=True, chunkName="RAH Create Material")
    try:
        material = cmds.shadingNode("lambert", asShader=True, name=args["name"], skipSelect=True)
        cmds.setAttr(material + ".color", args["r"], args["g"], args["b"], type="float3")
        group = cmds.sets(name=material + "SG", renderable=True, noSurfaceShader=True, empty=True)
        cmds.connectAttr(material + ".outColor", group + ".surfaceShader")
    except Exception:
        created = [node for node in (group, material) if node is not None]
        if created:
            cmds.delete(created)
        raise
    finally:
        cmds.undoInfo(closeChunk=True)
    return dict(material=material, shading_group=group)
''',
    "maya.assign_material": '''
def operation(args):
    path = mesh_shape(args["node"])
    group = unique_node(args["shading_group"], "shadingEngine")
    cmds.sets(path, edit=True, forceElement=group)
    return dict(path=path, shading_group=group)
''',
    "maya.set_playback_range": '''
def operation(args):
    start, end = args["start"], args["end"]
    if start > end:
        raise ValueError("start must be less than or equal to end")
    cmds.playbackOptions(minTime=start, maxTime=end)
    return dict(start=cmds.playbackOptions(query=True, minTime=True),
                end=cmds.playbackOptions(query=True, maxTime=True))
''',
    "maya.set_current_frame": '''
def operation(args):
    cmds.currentTime(args["frame"])
    return dict(frame=cmds.currentTime(query=True))
''',
    "maya.set_keyframe": '''
def operation(args):
    node = unique_node(args["node"], "transform")
    channel, frame, value = args["channel"], args["frame"], args["value"]
    if not cmds.setKeyframe(node, attribute=channel, time=frame, value=value):
        raise ValueError(f"Maya did not key {node}.{channel}. Check that the channel is keyable.")
    return dict(path=node, channel=channel, frame=frame, value=value)
''',
    "maya.keyframes": '''
def operation(args):
    node = unique_node(args["node"], "transform")
    channel = args["channel"]
    plug = node + "." + channel
    times = cmds.keyframe(plug, query=True, timeChange=True) or []
    values = cmds.keyframe(plug, query=True, valueChange=True) or []
    result = page(list(zip(times, values)), args)
    result["items"] = [dict(frame=frame, value=value) for frame, value in result["items"]]
    return dict(path=node, channel=channel, **result)
''',
}
