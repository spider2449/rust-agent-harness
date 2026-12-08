# Maya attribute, DAG and mesh tools

Use [PatrickPalmer/MayaMCP](https://github.com/PatrickPalmer/MayaMCP) as a reference for five typed tools on the RAH Maya command port. Use the existing process-plugin transport and policy.

| Deliverable | Acceptance |
| --- | --- |
| Attribute query | A transform attribute reports its value, Maya type and lock state. Explicit shape and dependency node lookups resolve correctly. |
| Group and reparent transforms | Results report Maya's actual DAG paths, including renames on conflicts. Grouping and reparenting preserve the current world transform. Descendant cycles are rejected. |
| Extrude faces and bevel edges | Explicit component indices drive construction history and topology changes. Invalid indices are rejected before editing. Selection is preserved, and undo and redo restore the expected topology. |
| RAH integration | The Maya feature registers one read tool and four write tools. Run the Windows command-port suite on Maya 2023 and 2025. |
