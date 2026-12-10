# Chat Completions reasoning effort

| Deliverable | Acceptance |
| --- | --- |
| Chat Completions effort | Send an explicitly selected `reasoning_effort` and omit it for the server default. Validate the choice before mounting the provider. |
| Runtime and settings controls | Keep `/effort <level>` and offer a picker from `/effort` and the Web and Desktop status bar. Show Chat Completions choices in Model settings. |
| Persistence | Use the existing effort API to apply the level to subsequent requests and save or reset the override in the model configuration. |
