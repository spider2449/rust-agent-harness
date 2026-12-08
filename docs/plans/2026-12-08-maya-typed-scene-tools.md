# Maya typed scene tools

## Scope

Use the scene browsing, materials and animation workflows in the [dcc-mcp-maya tool guide](https://github.com/dcc-mcp/dcc-mcp-maya/blob/main/docs/guide/mcp-tools.md) as a reference for native RAH tools. Use the existing Windows Maya command port and RAH process-plugin permissions. Bundle the new tool definitions in the initialization payload so the adapter fits within the Windows process command-line limit.

## Deliverables and acceptance

| Workflow | Deliverable | Acceptance |
| --- | --- | --- |
| Scene inspection | Metadata, paged DAG paths and polygon counts | A cube reports its topology. The DAG query shows namespaced nodes, direct parents and each instance path. Ambiguous mesh references fail with a full-path hint. |
| Materials | List materials, create a Lambert shader and shading group, and assign the group to a polygon mesh | The new shader appears in the inventory and Maya confirms membership in the assigned group. |
| Animation | Set playback range and current frame, and write and query keys on local transform channels | Two keys, including a fractional frame, round-trip through the tool results and change the scene at the expected time. |
| Feature integration | Embed the tools in the existing Maya feature and declare their policy levels | Enabling the feature mounts one process. Queries use `read` and scene edits use `write`. Run the existing regression tests and the new workflows on the Maya 2023 and 2025 command ports. |
