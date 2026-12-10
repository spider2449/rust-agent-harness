# Reduce agent request payloads

| Deliverable | Acceptance |
| --- | --- |
| Shorter default instructions | Keep the agent's working rules. Use the compact prompt only when no custom prompt is configured. |
| Tool-dependent guidance | Include skill discovery and personal plugin guidance when the respective tools are offered. Keep the skill names, descriptions, and startup instructions in tool-capable requests. |
| Repeated tool output | Keep one copy of matching JSON text and structured data in model context. Preserve distinct text, images, errors, and call IDs. |
| Large paginated outputs | Budget JSON item data per page and per request, newest pages first. Preserve result IDs, pagination metadata, and the complete logged results. |
| Responses request body | Omit the empty tool array while sending tool definitions when available and keeping storage disabled. |
| Exact HTTP body size | Serialize the complete JSON body once before sending. Check its UTF-8 length against the body limit and use the provider's encoding to verify progress on overflow recovery. |
| Select tools on demand | Above the preset's tool schema budget, offer a compact index and `tools.select`. Send full definitions only for selected or explicitly named tools, plus `skills.load` for skill discovery. Run all calls through existing policy and keep tool-free requests empty. |
| Recover rejected tool calls | Chat Completions uses consistent aliases in the catalog, selection arguments, and callable schemas. Catalog entries only become callable when offered. An explicit rejection permits one corrected retry after discarding provisional output. |
