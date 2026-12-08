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
    attribute_part = rf"{ident}(?:\[[0-9]{{1,10}}\])?"
    attribute = {"type": "string", "pattern": rf"^{attribute_part}(?:\.{attribute_part})*$"}
    indices = {"type": "array", "minItems": 1, "maxItems": 64,
               "items": {"type": "integer", "minimum": 0, "maximum": 2147483647}}
    steps = {"type": "integer", "minimum": 1, "maximum": 32}
    return [
        tool("scene_info", "Read the scene file, modified state, units, up axis, current frame and playback range.",
             "read"),
        tool("scene_nodes", "Page through full DAG paths and their parents. Filter by node_type when needed. "
             "Pass next_offset as offset to continue (default limit 50).", "read", required=[],
             node_type={"type": "string", "enum": ["transform", "joint", "mesh", "camera"]}, **page),
        tool("mesh_info", "Read polygon counts for one mesh shape or a transform with one non-intermediate mesh shape. "
             "Use the full shape path if several shapes share a transform.", "read", node=node_field),
        tool("get_attribute", "Read a single Maya node attribute's value, type and lock state. Pass the exact "
             "transform, shape or dependency node that owns the attribute.", "read",
             node=node_field, attribute=attribute),
        tool("group_nodes", "Group transforms at the scene root, preserving their current world transforms. "
             "Returns the group's path and its direct children's paths.", "write", name=name_field,
             nodes={"type": "array", "minItems": 1, "maxItems": 16, "items": node_field}),
        tool("reparent_node", "Move a non-instanced transform under a new parent, preserving its current world transform. "
             "Omit parent to move to the scene root. Returns the actual new path.", "write", required=["node"],
             node=node_field, parent=node_field),
        tool("extrude_faces", "Extrude mesh faces by zero-based indices along their local Z. "
             "Positive or negative distance is in scene units. Defaults to one division.", "write",
             required=["node", "faces", "distance"], node=node_field, faces=indices,
             distance=number, divisions=steps),
        tool("bevel_edges", "Bevel mesh edges by zero-based indices. Fraction is a fraction of neighboring edge "
             "length. Defaults to one segment.", "write", required=["node", "edges", "fraction"],
             node=node_field, edges=indices, fraction={"type": "number", "minimum": 0.001, "maximum": 1},
             segments=steps),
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


COMMON = '''from contextlib import contextmanager
from maya import cmds


def unique_node(name, node_type=None):
    filters = {"type": node_type} if node_type else {}
    matches = cmds.ls(name, long=True, allPaths=True, **filters) or []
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


def mesh_components(path, indices, flag, component):
    count = cmds.polyEvaluate(path, **{flag: True})
    if max(indices) >= count:
        raise ValueError(f"{flag.capitalize()} index out of range for {path}; count is {count}")
    return [f"{path}.{component}[{index}]" for index in sorted(set(indices))]


@contextmanager
def preserve_selection():
    from maya.api.OpenMaya import MGlobal

    selection = MGlobal.getActiveSelectionList()
    try:
        yield
    finally:
        MGlobal.setActiveSelectionList(selection)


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
    "maya.get_attribute": '''
def operation(args):
    node = unique_node(args["node"])
    plug = node + "." + args["attribute"]
    if not cmds.objExists(plug):
        raise ValueError(f"No matching attribute: {plug}")
    return dict(plug=plug, value=cmds.getAttr(plug), type=cmds.getAttr(plug, type=True),
                locked=cmds.getAttr(plug, lock=True))
''',
    "maya.group_nodes": '''
def operation(args):
    nodes = [unique_node(name, "transform") for name in args["nodes"]]
    if len(set(nodes)) != len(nodes) or any(
        child.startswith(parent + "|") for parent in nodes for child in nodes
    ):
        raise ValueError("Group distinct transforms without their descendants")
    group = cmds.group(nodes, name=args["name"], world=True, absolute=True)
    path = "|" + group.lstrip("|")
    return dict(path=path, children=sorted(cmds.listRelatives(path, children=True, fullPath=True) or []))
''',
    "maya.reparent_node": '''
def operation(args):
    from maya.api.OpenMaya import MSelectionList

    node = unique_node(args["node"], "transform")
    parent = unique_node(args["parent"], "transform") if "parent" in args else None
    if parent == node or (parent and parent.startswith(node + "|")):
        raise ValueError("Cannot parent a node to itself or one of its descendants")
    if parent == (node.rpartition("|")[0] or None):
        return dict(path=node, parent=parent)
    selection = MSelectionList()
    selection.add(node)
    if selection.getDagPath(0).isInstanced():
        raise ValueError("Reparenting requires a non-instanced transform")
    uuid, = cmds.ls(node, uuid=True)
    if parent is None:
        cmds.parent(node, world=True, absolute=True)
    else:
        cmds.parent(node, parent, absolute=True)
    path, = cmds.ls(uuid, long=True) or []
    return dict(path=path, parent=path.rpartition("|")[0] or None)
''',
    "maya.extrude_faces": '''
def operation(args):
    path = mesh_shape(args["node"])
    distance = args["distance"]
    if distance == 0:
        raise ValueError("Extrusion distance must be nonzero")
    faces = mesh_components(path, args["faces"], "face", "f")
    with preserve_selection():
        history = cmds.polyExtrudeFacet(faces, localTranslateZ=distance, divisions=args.get("divisions", 1),
                                       keepFacesTogether=True, constructionHistory=True)
    return dict(path=path, history=history)
''',
    "maya.bevel_edges": '''
def operation(args):
    path = mesh_shape(args["node"])
    edges = mesh_components(path, args["edges"], "edge", "e")
    with preserve_selection():
        history = cmds.polyBevel3(edges, offsetAsFraction=True, offset=args["fraction"],
                                 segments=args.get("segments", 1), constructionHistory=True)
    return dict(path=path, history=history)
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
