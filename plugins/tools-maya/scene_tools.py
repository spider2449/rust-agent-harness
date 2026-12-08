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
    uv_options = dict(uv_set={"type": "string"},
                      tile_u={"type": "integer", "minimum": -2147483648, "maximum": 2147483647},
                      tile_v={"type": "integer", "minimum": -2147483648, "maximum": 2147483647})
    skin_options = dict(skin_cluster={"type": "string"},
                        max_influences={"type": "integer", "minimum": 1, "maximum": 2147483647})
    skin_mode = {"type": "string", "enum": ["auto", "required"]}
    preflight_fields = dict(node=node_field, skin_mode=skin_mode, **uv_options, **skin_options)
    export_fields = dict(node=node_field, file={"type": "string"}, skin_mode=skin_mode,
                         max_influences=skin_options["max_influences"], **uv_options)
    batch = {"type": "array", "minItems": 1, "maxItems": 16}
    batch_item = {"type": "object", "additionalProperties": False}
    return [
        tool("scene_info", "Read the scene file, modified state, units, up axis, current frame and playback range.",
             "read"),
        tool("scene_nodes", "Page through full DAG paths and their parents. Filter by node_type when needed. "
             "Pass next_offset as offset to continue (default limit 50).", "read", required=[],
             node_type={"type": "string", "enum": ["transform", "joint", "mesh", "camera"]}, **page),
        tool("mesh_info", "Read polygon counts for one mesh shape or a transform with one non-intermediate mesh shape. "
             "Use the full shape path if several shapes share a transform.", "read", node=node_field),
        tool("uv_info", "List the UV sets available on a mesh instance, with UV and shell counts. "
             "Returns the current UV set and paginated set summaries.", "read", required=["node"],
             node=node_field, **page),
        tool("uv_check", "Find mesh faces with missing, invalid, zero-area, or out-of-tile UVs. "
             "Uses the current UV set by default and checks overlap only for the current set. "
             "Tile coordinates default to (0, 0). Returns paginated face IDs and full issue counts.",
             "read", required=["node"], node=node_field, **uv_options, **page),
        tool("skin_info", "List skinClusters that deform a mesh and inspect the chosen cluster. "
             "If exactly one matches, returns its settings and paginated influence DAG paths by default.",
             "read", required=["node"], node=node_field, skin_cluster={"type": "string"}, **page),
        tool("skin_check", "Check stored weights on the vertices bound to a mesh skinCluster. Reports "
             "unweighted or unnormalized vertices, invalid weights, and vertices over the influence cap. "
             "Uses the cluster's maxInfluences unless max_influences is given. Specify skin_cluster if several match.",
             "read", required=["node"], node=node_field, **skin_options, **page),
        tool("asset_preflight", "Check a mesh's UVs and skin weights together before export. "
             "Use skin_mode=required for skinned assets; the default auto mode accepts static meshes. "
             "Specify skin_cluster when several match. Limit caps the sample size per check, not the issue counts.",
             "read", required=["node"], limit=page["limit"], **preflight_fields),
        tool("asset_preflight_batch", "Check UVs and skin weights on up to 16 assets in request order. "
             "Returns per-asset status, issue counts and up to five samples per check. Each asset has its own options.",
             "read", assets={**batch, "items": {**batch_item, "properties": preflight_fields, "required": ["node"]}}),
        tool("export_fbx", "Export one mesh after UV and skin preflight, including joints for a joint-skinned asset. "
             "Requires a new absolute .fbx path in an existing directory. Use skin_mode=required for character meshes.",
             "write", required=["node", "file"], **export_fields),
        tool("export_fbx_batch", "Run per-asset preflight and export up to 16 meshes to explicit new .fbx paths. "
             "Each asset result includes its status and the batch continues after per-asset failures. "
             "Entries sharing a destination are rejected before exporting.", "write",
             assets={**batch, "items": {**batch_item, "properties": export_fields, "required": ["node", "file"]}}),
        tool("skin_weights", "Read the nonzero stored weights of one bound vertex, with full influence "
             "DAG paths and the total weight. Takes the zero-based vertex ID from maya.skin_check. "
             "Specify skin_cluster if several match. Pages influences by descending weight.",
             "read", required=["node", "vertex"], node=node_field, skin_cluster={"type": "string"},
             vertex={"type": "integer", "minimum": 0, "maximum": 2147483647}, **page),
        tool("skin_normalize_preview", "Preview proportional weight normalization for specified bound vertex IDs. "
             "Keeps locked influences fixed and returns per-vertex status and paginated before/after weights. "
             "Specify skin_cluster if several match.", "read", required=["node", "vertices"], node=node_field,
             vertices=indices, skin_cluster={"type": "string"}, **page),
        tool("skin_normalize_apply", "Apply a current skin normalization preview in one Maya undo step. "
             "Pass the same mesh, skinCluster and vertex IDs as the preview, plus its preview_id. "
             "Every vertex must be ready or unchanged.", "write", node=node_field, vertices=indices,
             skin_cluster={"type": "string"}, preview_id={"type": "string", "pattern": "^[0-9a-f]{64}$"},
             required=["node", "vertices", "preview_id"]),
        tool("skin_prune_preview", "Preview reducing the influence count on specified skin vertices. "
             "Keeps locked weights, retains the strongest eligible influences, and renormalizes affected vertices. "
             "Uses the cluster's maxInfluences unless max_influences is specified.", "read",
             required=["node", "vertices"], node=node_field, vertices=indices, skin_cluster={"type": "string"},
             max_influences={"type": "integer", "minimum": 1, "maximum": 2147483647}, **page),
        tool("skin_prune_apply", "Apply a current skin pruning preview in one Maya undo step. "
             "Pass the same mesh, skinCluster, vertex IDs and max_influences as the preview, plus its preview_id. "
             "Every vertex must be ready or unchanged.", "write", required=["node", "vertices", "preview_id"],
             node=node_field, vertices=indices, skin_cluster={"type": "string"},
             max_influences={"type": "integer", "minimum": 1, "maximum": 2147483647},
             preview_id={"type": "string", "pattern": "^[0-9a-f]{64}$"}),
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

MESH_API = '''
def mesh_dag_path(node):
    from maya.api.OpenMaya import MSelectionList

    selection = MSelectionList()
    selection.add(mesh_shape(node))
    return selection.getDagPath(0)
'''


UV_API = '''
def uv_mesh(mesh_path):
    from maya.api.OpenMaya import MFnMesh

    mesh = MFnMesh(mesh_path)
    instance = mesh_path.instanceNumber()
    sets = []
    for name in mesh.getUVSetNames():
        associated = mesh.getAssociatedUVSetInstances(name)
        if not associated or instance in associated:
            sets.append(name)
    return mesh_path.fullPathName(), mesh, sets, mesh.currentUVSetName(instance)
'''


SKIN_COMMON = MESH_API + '''
def skin_binding(args, path=None):
    from maya.api.OpenMaya import MSelectionList
    from maya.api.OpenMayaAnim import MFnSkinCluster

    if path is None:
        path = mesh_dag_path(args["node"])
    history = cmds.listHistory(path.fullPathName(), pruneDagObjects=True) or []
    names = cmds.ls(history, type="skinCluster") if history else []
    matches = {}
    for name in names or []:
        selection = MSelectionList()
        selection.add(name)
        skin = MFnSkinCluster(selection.getDependNode(0))
        if path.node() in skin.getOutputGeometry():
            matches[name] = skin
    name = args.get("skin_cluster")
    if name is not None and name not in matches:
        raise ValueError(f"SkinCluster {name!r} does not deform {path.fullPathName()}; use maya.skin_info")
    if name is None and len(matches) == 1:
        name = next(iter(matches))
    return path, list(matches), name, matches.get(name)
'''


SKIN_WEIGHT_API = SKIN_COMMON + '''
from math import isfinite
from maya.api.OpenMaya import MFn, MFnMesh, MFnSingleIndexedComponent


def require_skin_binding(args):
    path, clusters, name, skin = skin_binding(args)
    if skin is None:
        if clusters:
            raise ValueError("Several skinClusters deform this mesh; use maya.skin_info and specify skin_cluster")
        raise ValueError(f"No skinCluster deforms {path.fullPathName()}")
    return path, name, skin


def bound_vertices(skin, path):
    index = skin.indexForOutputShape(path.node())
    component = skin.getComponentAtIndex(index)
    if component.isNull():
        input_plug = skin.findPlug("input", False).elementByLogicalIndex(index)
        mesh = input_plug.child(skin.attribute("inputGeometry")).asMObject()
        return range(MFnMesh(mesh).numVertices)
    indices = MFnSingleIndexedComponent(component)
    return range(indices.getCompleteData()) if indices.isComplete else sorted(indices.getElements())


def vertex_weights(skin, path, vertices, influence_count):
    if not influence_count:
        return ()
    component = MFnSingleIndexedComponent()
    obj = component.create(MFn.kMeshVertComponent)
    component.addElements(list(vertices))
    weights, width = skin.getWeights(path, obj)
    if width != influence_count or len(weights) != len(vertices) * width:
        raise RuntimeError("Maya returned an unexpected skin weight array")
    return weights
'''


SKIN_NORMALIZATION = SKIN_WEIGHT_API + '''
from hashlib import sha256
import json
from os import getpid
from maya.api.OpenMaya import MFnDependencyNode


def propose_normalization(weights, locked, weight_sum):
    if not isfinite(weight_sum) or any(weight < 0 for weight in weights):
        return "invalid_weight", None
    if weight_sum == 0:
        return "unweighted", None
    if abs(weight_sum - 1.0) <= 1e-12:
        return "unchanged", weights
    locked_sum = sum(weight for weight, hold in zip(weights, locked) if hold)
    if locked_sum > 1.0:
        return "locked_weights_exceed_one", None
    unlocked_sum = sum(weight for weight, hold in zip(weights, locked) if not hold)
    if unlocked_sum == 0:
        return "no_unlocked_weight", None
    remaining = 1.0 - locked_sum
    return "ready", [weight if hold else (weight / unlocked_sum) * remaining
                     for weight, hold in zip(weights, locked)]


def propose_pruning(weights, targets, locked, cap):
    weight_sum = sum(weights)
    if not isfinite(weight_sum) or any(weight < 0 for weight in weights):
        return "invalid_weight", None
    if weight_sum == 0:
        return "unweighted", None
    positive = [index for index, weight in enumerate(weights) if weight > 0]
    if len(positive) <= cap:
        return "unchanged", weights
    held = sum(locked[index] for index in positive)
    if held > cap:
        return "locked_influences_exceed_cap", None
    unlocked = sorted((index for index in positive if not locked[index]),
                      key=lambda index: (-weights[index], targets[index]["path"]))
    removed = set(unlocked[cap - held:])
    pruned = [0.0 if index in removed else weight for index, weight in enumerate(weights)]
    status, normalized = propose_normalization(pruned, locked, sum(pruned))
    return ("ready", normalized) if normalized is not None else (status, None)


def normalization_plan(args, prune=False):
    vertices = sorted(set(args["vertices"]))
    if len(vertices) != len(args["vertices"]):
        raise ValueError("vertices must contain distinct vertex IDs")
    path, name, skin = require_skin_binding(args)
    cap = args.get("max_influences") if prune else None
    if prune and cap is None:
        cap = cmds.getAttr(name + ".maxInfluences")
        if cap < 1:
            raise ValueError("Specify a positive max_influences when the skinCluster has no positive cap")
    bound = bound_vertices(skin, path)
    rows = [vertex for vertex in vertices if vertex in bound]
    influences = skin.influenceObjects()
    lock_plug = name + ".lockWeights"
    lock_indices = set(cmds.getAttr(lock_plug, multiIndices=True) or [])
    targets = []
    for influence in influences:
        index = skin.indexForInfluenceObject(influence)
        locked = index in lock_indices and cmds.getAttr(f"{lock_plug}[{index}]")
        targets.append(dict(path=influence.fullPathName(), index=index, locked=locked,
                            uuid=MFnDependencyNode(influence.node()).uuid().asString()))
    width = len(targets)
    weights = vertex_weights(skin, path, rows, width) if rows else ()
    weights_by_vertex = {vertex: list(weights[row * width:(row + 1) * width])
                         for row, vertex in enumerate(rows)}
    locked = [target["locked"] for target in targets]
    edits = []
    for vertex in vertices:
        before = weights_by_vertex.get(vertex)
        if before is None:
            status, after = "not_bound", None
        elif prune:
            status, after = propose_pruning(before, targets, locked, cap)
        else:
            status, after = propose_normalization(before, locked, sum(before))
        edits.append(dict(vertex=vertex, status=status, before=before, after=after))

    # Bind the preview to the exact targets, membership, weights and locks. Hex
    # strings preserve the weight values even when invalid weights are present.
    snapshot = (
        getpid(), cmds.file(query=True, sceneName=True), path.fullPathName(),
        MFnDependencyNode(path.node()).uuid().asString(), name, skin.uuid().asString(), targets,
        [(edit["vertex"], [weight.hex() for weight in edit["before"]]
          if edit["before"] is not None else None) for edit in edits],
    )
    if prune:
        snapshot += ("prune", cap)
    preview_id = sha256(json.dumps(snapshot, separators=(",", ":")).encode("utf-8")).hexdigest()
    return path, name, skin, targets, edits, preview_id, cap
'''


SKIN_PREVIEW = SKIN_NORMALIZATION + '''
def preview_report(args, prune=False):
    path, name, _, targets, edits, preview_id, cap = normalization_plan(args, prune)
    offset, limit = args.get("offset", 0), args.get("limit", 50)
    items, summaries = [], []
    total = 0
    for edit in edits:
        vertex, values, proposed = edit["vertex"], edit["before"], edit["after"]
        weight_sum = sum(values) if values is not None else None
        summary = dict(vertex=vertex, status=edit["status"],
                       weight_sum_before=weight_sum if weight_sum is not None and isfinite(weight_sum) else None,
                       weight_sum_after=sum(proposed) if proposed is not None else None)
        if prune:
            summary["influences_before"] = sum(weight > 0 for weight in values) if values is not None else None
            summary["influences_after"] = sum(weight > 0 for weight in proposed) if proposed is not None else None
        summaries.append(summary)
        for index, before in enumerate(values or []):
            if before == 0:
                continue
            if offset <= total < offset + limit:
                items.append(dict(vertex=vertex, influence=targets[index]["path"], locked=targets[index]["locked"],
                                  before=before if isfinite(before) else None,
                                  after=proposed[index] if proposed is not None else None))
            total += 1
    end = offset + limit
    result = dict(path=path.fullPathName(), skin_cluster=name, preview_id=preview_id, vertices=summaries, items=items,
                  total=total, offset=offset, next_offset=end if end < total else None)
    if prune:
        result["max_influences"] = cap
    return result
'''


SKIN_APPLY = SKIN_NORMALIZATION + '''
def apply_skin_edit(args, prune=False):
    path, name, skin, targets, edits, preview_id, cap = normalization_plan(args, prune)
    action = "Skin pruning" if prune else "Skin normalization"
    preview_tool = "maya.skin_prune_preview" if prune else "maya.skin_normalize_preview"
    if preview_id != args["preview_id"]:
        raise ValueError(f"{action} preview is stale; run {preview_tool} again")
    blocked = [f'{edit["vertex"]}: {edit["status"]}' for edit in edits if edit["after"] is None]
    if blocked:
        raise ValueError(f"{action} is blocked for vertices " + ", ".join(blocked))
    ready = [edit for edit in edits if edit["status"] == "ready"]
    result = dict(path=path.fullPathName(), skin_cluster=name,
                  applied_vertices=[edit["vertex"] for edit in ready],
                  unchanged_vertices=[edit["vertex"] for edit in edits if edit["status"] == "unchanged"])
    if prune:
        result["max_influences"] = cap
    if not ready:
        return result
    if not cmds.undoInfo(query=True, state=True):
        raise ValueError(f"Enable Maya Undo before applying {action.lower()}")

    changes = []
    for edit in ready:
        vertex = edit["vertex"]
        for target, before, after in zip(targets, edit["before"], edit["after"]):
            if before == after:
                continue
            plug = f'{name}.weightList[{vertex}].weights[{target["index"]}]'
            if not cmds.getAttr(plug, settable=True) or cmds.connectionInfo(plug, isDestination=True):
                raise ValueError(f"Skin weight is locked or driven: {plug}")
            changes.append((plug, before, after))
    checked_vertices = [edit["vertex"] for edit in edits]
    original = [weight for edit in edits for weight in edit["before"]]
    expected = [weight for edit in edits for weight in edit["after"]]
    attempted = []
    chunk = "RAH Prune Skin Weights" if prune else "RAH Normalize Skin Weights"
    cmds.undoInfo(openChunk=True, chunkName=chunk)
    try:
        for plug, before, after in changes:
            attempted.append((plug, before))
            cmds.setAttr(plug, after)
        if list(vertex_weights(skin, path, checked_vertices, len(targets))) != expected:
            raise RuntimeError("Written skin weights did not match the preview")
    except Exception as exc:
        # Restore inside the same chunk so undo and redo both preserve the
        # original weights if application fails partway through.
        try:
            for plug, before in reversed(attempted):
                if cmds.getAttr(plug) != before:
                    cmds.setAttr(plug, before)
            restored = list(vertex_weights(skin, path, checked_vertices, len(targets))) == original
        except Exception as rollback_error:
            raise RuntimeError(f"{action} failed ({exc}); rollback could not be verified: "
                               f"{rollback_error}") from rollback_error
        if not restored:
            raise RuntimeError(f"{action} failed ({exc}); rollback could not be verified") from exc
        raise RuntimeError(f"{action} failed; original weights verified: {exc}") from exc
    finally:
        cmds.undoInfo(closeChunk=True)
    return result
'''


UV_CHECK = '''
from math import fsum, isfinite


def uv_area_twice(points):
    u0, v0 = points[0]
    return abs(fsum((u1 - u0) * (v2 - v0) - (u2 - u0) * (v1 - v0)
                    for (u1, v1), (u2, v2) in zip(points[1:], points[2:])))


def check_uv(args, uv):
    path, mesh, sets, current = uv
    name = args.get("uv_set", current)
    if name not in sets:
        raise ValueError(f"UV set {name!r} is unavailable on {path}; use maya.uv_info to list UV sets")
    tile_u, tile_v = args.get("tile_u", 0), args.get("tile_v", 0)
    uvs_u, uvs_v = mesh.getUVs(name)
    face_counts, uv_ids = mesh.getAssignedUVs(name)
    valid = [isfinite(u) and isfinite(v) for u, v in zip(uvs_u, uvs_v)]
    overlap_status = "checked"
    overlapping = set()
    if name != current:
        overlap_status = "requires_current_uv_set"
    elif not all(valid):
        overlap_status = "invalid_uvs"
    elif uv_ids:
        components = cmds.polyUVOverlap(path + ".f[*]", overlappingComponents=True) or []
        if components:
            overlap_faces = cmds.ls(components, flatten=True) or []
            overlapping = {int(face.rsplit("[", 1)[1][:-1]) for face in overlap_faces}

    items = []
    counts = dict(missing_uv=0, invalid_uv=0, zero_area=0, outside_tile=0,
                  overlap=0 if overlap_status == "checked" else None)
    start = 0
    tolerance = 1e-6
    for face, count in enumerate(face_counts):
        issues = []
        ids = uv_ids[start:start + count]
        start += count
        if count == 0:
            issues.append("missing_uv")
        elif not all(valid[i] for i in ids):
            issues.append("invalid_uv")
        else:
            points = [(uvs_u[i], uvs_v[i]) for i in ids]
            if uv_area_twice(points) <= 1e-12:
                issues.append("zero_area")
            if any(not (tile_u - tolerance <= u <= tile_u + 1 + tolerance and
                        tile_v - tolerance <= v <= tile_v + 1 + tolerance) for u, v in points):
                issues.append("outside_tile")
        if face in overlapping:
            issues.append("overlap")
        if issues:
            items.append(dict(face=face, issues=issues))
            for issue in issues:
                counts[issue] += 1
    return dict(path=path, uv_set=name, faces=len(face_counts), tile=[tile_u, tile_v],
                counts=counts, overlap_status=overlap_status, **page(items, args))
'''


SKIN_CHECK = '''
def check_skin(args, path, name, skin):
    vertices = bound_vertices(skin, path)
    cap = args.get("max_influences")
    if cap is None:
        cap = cmds.getAttr(name + ".maxInfluences")
    tolerance = 1e-5
    influence_count = len(skin.influenceObjects())
    # Limit the dense vertex-by-influence array returned by Maya for each call.
    batch_size = max(1, min(1024, 65536 // max(1, influence_count)))
    counts = dict(unweighted=0, unnormalized=0, invalid_weight=0, over_max_influences=0)
    offset, limit = args.get("offset", 0), args.get("limit", 50)
    items = []
    total = 0
    for start in range(0, len(vertices), batch_size):
        batch = vertices[start:start + batch_size]
        weights = vertex_weights(skin, path, batch, influence_count)
        for row, vertex in enumerate(batch):
            values = weights[row * influence_count:(row + 1) * influence_count]
            influence_total = sum(weight > 0 for weight in values)
            weight_sum = sum(values)
            issues = []
            if not isfinite(weight_sum) or any(weight < 0 for weight in values):
                issues.append("invalid_weight")
            elif not influence_total:
                issues.append("unweighted")
            elif abs(weight_sum - 1.0) > tolerance:
                issues.append("unnormalized")
            if cap > 0 and influence_total > cap:
                issues.append("over_max_influences")
            if issues:
                for issue in issues:
                    counts[issue] += 1
                if offset <= total < offset + limit:
                    items.append(dict(vertex=vertex, influences=influence_total, issues=issues,
                                      weight_sum=weight_sum if isfinite(weight_sum) else None))
                total += 1
    end = offset + limit
    return dict(path=path.fullPathName(), skin_cluster=name, checked_vertices=len(vertices),
                max_influences=cap, normalization_tolerance=tolerance, counts=counts, items=items,
                total=total, offset=offset, next_offset=end if end < total else None)
'''


ASSET_CHECK = SKIN_WEIGHT_API + UV_API + UV_CHECK + SKIN_CHECK + '''
def asset_preflight(args, path):
    uv_target = uv_mesh(path)
    _, mesh, uv_sets, current_uv_set = uv_target
    if "uv_set" in args or current_uv_set:
        uv = dict(status="checked", **check_uv(args, uv_target))
    elif uv_sets:
        uv = dict(status="uv_set_required")
    else:
        uv = dict(status="missing_uv_set", faces=mesh.numPolygons)

    _, clusters, name, binding = skin_binding(args, path)
    if binding is not None:
        skin = dict(status="checked", **check_skin(args, path, name, binding))
    elif clusters:
        skin = dict(status="selection_required", skin_clusters=clusters)
    else:
        skin = dict(status="missing_skin_cluster" if args.get("skin_mode") == "required" else "not_skinned")

    complete = (uv["status"] != "uv_set_required" and uv.get("overlap_status", "checked") == "checked"
                and skin["status"] != "selection_required")
    if uv.get("total") or skin.get("total") or uv["status"] == "missing_uv_set" or skin["status"] == "missing_skin_cluster":
        status = "issues_found"
    else:
        status = "passed" if complete else "incomplete"
    return dict(path=path.fullPathName(), status=status, complete=complete, uv=uv, skin=skin), binding


def check_asset(args):
    report, _ = asset_preflight(args, mesh_dag_path(args["node"]))
    return report
'''


ASSET_BATCH = '''
from collections import Counter


def run_asset_batch(assets, run, blocked=None):
    blocked = blocked or {}
    results = []
    for index, asset in enumerate(assets):
        item = dict(index=index, node=asset["node"])
        if "file" in asset:
            item["file"] = asset["file"]
        if index in blocked:
            outcome = dict(status="error", error=blocked[index])
        else:
            try:
                outcome = run(dict(asset, limit=5))
            except (ValueError, RuntimeError, OSError) as exc:
                outcome = dict(status="error", error=str(exc)[:1024])
        results.append({**item, **outcome})
    return dict(total=len(results), summary=dict(Counter(item["status"] for item in results)), results=results)
'''


FBX_EXPORT = ASSET_CHECK + '''
from os import path as os_path, rename
from pathlib import Path
import json
import sys
from tempfile import NamedTemporaryFile
from maya import mel
from maya.api.OpenMaya import MGlobal, MSelectionList


def load_bundled_fbx():
    bundled = Path(sys.executable).parent.parent / "plug-ins" / "fbx" / "plug-ins" / "fbxmaya.mll"
    if not bundled.is_file():
        raise ValueError(f"Maya's bundled FBX plug-in was not found: {bundled}")
    if cmds.pluginInfo("fbxmaya", query=True, loaded=True):
        loaded = Path(cmds.pluginInfo("fbxmaya", query=True, path=True))
        if loaded.resolve() != bundled.resolve():
            raise ValueError(f"The loaded FBX plug-in is from a different installation: {loaded}")
    else:
        cmds.loadPlugin(str(bundled), quiet=True)


def export_fbx(selection, destination, skinned):
    mel.eval("FBXPushSettings;")
    try:
        mel.eval("FBXResetExport;")
        for flag in ("IncludeChildren", "InputConnections", "AnimationOnly", "Shapes", "Cameras",
                     "Lights", "Constraints", "EmbeddedTextures", "GenerateLog"):
            mel.eval(f"FBXExport{flag} -v false;")
        mel.eval("FBXProperty Export|IncludeGrp|Animation -v false;")
        mel.eval("FBXExportSkins -v true;" if skinned else "FBXExportSkins -v false;")
        with preserve_selection():
            MGlobal.setActiveSelectionList(selection)
            filename = json.dumps(destination.as_posix(), ensure_ascii=False)
            mel.eval(f"FBXExport -f {filename} -s;")
    finally:
        mel.eval("FBXPopSettings;")


def export_destination(file):
    destination = Path(file)
    if not destination.is_absolute() or destination.suffix.casefold() != ".fbx":
        raise ValueError("file must be an absolute .fbx path")
    if not destination.parent.is_dir():
        raise ValueError(f"FBX destination directory does not exist: {destination.parent}")
    if os_path.lexists(destination):
        raise ValueError(f"FBX destination already exists: {destination}")

    return destination


def export_asset(args):
    destination = export_destination(args["file"])
    path = mesh_dag_path(args["node"])
    report, skin = asset_preflight(args, path)
    if report["status"] != "passed":
        return dict(status="preflight_failed", file=str(destination), preflight=report)

    selection = MSelectionList()
    selection.add(path)
    if skin is not None:
        for influence in skin.influenceObjects():
            if not influence.node().hasFn(MFn.kJoint):
                raise ValueError(f"FBX mesh export requires joint influences: {influence.fullPathName()}")
            selection.add(influence)

    load_bundled_fbx()
    # Keep the temporary FBX in the final directory so relative media paths
    # have the same base before and after publication.
    with NamedTemporaryFile(prefix=".rah-fbx-", suffix=".fbx", dir=destination.parent, delete=False) as stream:
        staged = Path(stream.name)
    try:
        export_fbx(selection, staged, skin is not None)
        size = staged.stat().st_size if staged.is_file() else 0
        if not size:
            raise RuntimeError("Maya did not produce a nonempty FBX file")
        # Windows rename fails if another process created the destination during export.
        try:
            rename(staged, destination)
        except FileExistsError as exc:
            raise ValueError(f"FBX destination already exists: {destination}") from exc
    finally:
        staged.unlink(missing_ok=True)
    return dict(status="exported", file=str(destination), bytes=size, path=report["path"], preflight=report)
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
    "maya.uv_info": MESH_API + UV_API + '''
def operation(args):
    path, mesh, sets, current = uv_mesh(mesh_dag_path(args["node"]))
    result = page(sets, args)
    result["items"] = [dict(name=name, uvs=mesh.numUVs(name), shells=mesh.getUvShellsIds(name)[0])
                       for name in result["items"]]
    return dict(path=path, current_uv_set=current or None, **result)
''',
    "maya.uv_check": MESH_API + UV_API + UV_CHECK + '''
def operation(args):
    return check_uv(args, uv_mesh(mesh_dag_path(args["node"])))
''',
    "maya.skin_info": SKIN_COMMON + '''
def operation(args):
    path, clusters, name, skin = skin_binding(args)
    result = dict(path=path.fullPathName(), skin_clusters=clusters, skin_cluster=name)
    if skin is None:
        return dict(**result, **page([], args))
    influences = [influence.fullPathName() for influence in skin.influenceObjects()]
    return dict(**result, normalize_weights=cmds.getAttr(name + ".normalizeWeights"),
                max_influences=cmds.getAttr(name + ".maxInfluences"),
                maintain_max_influences=cmds.getAttr(name + ".maintainMaxInfluences"), **page(influences, args))
''',
    "maya.skin_check": SKIN_WEIGHT_API + SKIN_CHECK + '''
def operation(args):
    return check_skin(args, *require_skin_binding(args))
''',
    "maya.asset_preflight": ASSET_CHECK + '''
def operation(args):
    return check_asset(args)
''',
    "maya.asset_preflight_batch": ASSET_CHECK + ASSET_BATCH + '''
def operation(args):
    return run_asset_batch(args["assets"], check_asset)
''',
    "maya.export_fbx": FBX_EXPORT + '''
def operation(args):
    return export_asset(args)
''',
    "maya.export_fbx_batch": FBX_EXPORT + ASSET_BATCH + '''
def operation(args):
    assets = args["assets"]
    blocked = {}
    destinations = {}
    for index, asset in enumerate(assets):
        try:
            destination = export_destination(asset["file"])
            key = os_path.normcase(str(destination.resolve()))
            destinations.setdefault(key, []).append(index)
        except (ValueError, RuntimeError, OSError) as exc:
            blocked[index] = str(exc)[:1024]
    for indices in destinations.values():
        if len(indices) > 1:
            for index in indices:
                blocked[index] = "Several assets use the same FBX destination"
    return run_asset_batch(assets, export_asset, blocked)
''',
    "maya.skin_weights": SKIN_WEIGHT_API + '''
def operation(args):
    path, name, skin = require_skin_binding(args)
    vertex = args["vertex"]
    if vertex not in bound_vertices(skin, path):
        raise ValueError(f"Vertex {vertex} is not bound to {name} on {path.fullPathName()}")
    influences = skin.influenceObjects()
    weights = vertex_weights(skin, path, [vertex], len(influences))
    items = [dict(influence=influence.fullPathName(), weight=weight if isfinite(weight) else None)
             for influence, weight in zip(influences, weights) if weight != 0]
    items.sort(key=lambda item: (item["weight"] is None, -(item["weight"] or 0), item["influence"]))
    weight_sum = sum(weights)
    return dict(path=path.fullPathName(), skin_cluster=name, vertex=vertex,
                weight_sum=weight_sum if isfinite(weight_sum) else None, **page(items, args))
''',
    "maya.skin_normalize_preview": SKIN_PREVIEW + '''
def operation(args):
    return preview_report(args)
''',
    "maya.skin_prune_preview": SKIN_PREVIEW + '''
def operation(args):
    return preview_report(args, prune=True)
''',
    "maya.skin_normalize_apply": SKIN_APPLY + '''
def operation(args):
    return apply_skin_edit(args)
''',
    "maya.skin_prune_apply": SKIN_APPLY + '''
def operation(args):
    return apply_skin_edit(args, prune=True)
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
