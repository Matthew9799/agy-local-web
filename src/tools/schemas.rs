//! OpenAI function-calling schemas for native and MCP agent tools.
//! Returned canonically sorted by `function.name` (`M02`/`[KV-BUG-1]`) so
//! golden slot baking (`bake.rs`) and runtime turns (`request.rs`) always
//! serialize byte-identical tool prefixes.

use serde_json::{json, Value};

fn fn_schema(name: &str, desc: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": desc,
            "parameters": parameters
        }
    })
}

pub fn builtin_tool_schemas(
    read_only: bool,
    enable_subagents: bool,
    enable_ask_user: bool,
    orchestrator_only: bool,
    mcp_tools: &[crate::mcp::McpToolSpec],
) -> Vec<Value> {
    let delegate_only = orchestrator_only && enable_subagents;
    let mut tools = Vec::new();
    if !delegate_only {
        tools.extend([
            fn_schema(
                "read_file",
                "Read a text file by line range (default: 400 lines from StartLine; max 800 per call). Page with StartLine/EndLine; locate lines with search_directory first.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Workspace-relative or absolute file path"},
                        "StartLine": {"type": "integer", "description": "1-based start line (default 1)"},
                        "EndLine": {"type": "integer", "description": "1-based inclusive end line (default StartLine+399; max StartLine+799)"}
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "list_directory",
                "List immediate entries of one directory (non-recursive; max 400). Use find_file for recursive lookup.",
                json!({
                    "type": "object",
                    "properties": {
                        "DirectoryPath": {"type": "string", "description": "Directory path (default: workspace root)"}
                    }
                }),
            ),
            fn_schema(
                "find_file",
                "Recursively find files/directories by name substring or glob (`*.rs`, `src/**/*.rs`), sorted newest-first, respecting .gitignore. Use search_directory for file contents.",
                json!({
                    "type": "object",
                    "properties": {
                        "SearchDirectory": {"type": "string", "description": "Root directory"},
                        "Pattern": {"type": "string", "description": "Name substring or relative path glob"},
                        "MaxResults": {"type": "integer", "description": "Max paths (default 200, max 500)"}
                    },
                    "required": ["Pattern"]
                }),
            ),
            fn_schema(
                "search_directory",
                "Search file contents line by line (regex with literal fallback; up to 150 matches by default; skips binary and >2 MB files). Use OutputMode=`files_with_matches` for broad discovery.",
                json!({
                    "type": "object",
                    "properties": {
                        "SearchPath": {"type": "string", "description": "Directory or file (default: workspace root)"},
                        "Query": {"type": "string", "description": "Regex or literal text to find"},
                        "Glob": {"type": "string", "description": "Optional glob filter (e.g. `*.rs`)"},
                        "CaseInsensitive": {"type": "boolean", "description": "Case-insensitive match (default false)"},
                        "OutputMode": {"type": "string", "enum": ["content", "files_with_matches", "count"], "description": "`content` (default), `files_with_matches`, or `count`"},
                        "ContextLines": {"type": "integer", "description": "Context lines before/after match (0-5, default 0)"},
                        "MaxResults": {"type": "integer", "description": "Max matches/files (default 150, max 500)"}
                    },
                    "required": ["Query"]
                }),
            ),
        ]);
    }
    tools.extend([
        fn_schema(
            "update_steps",
            "Create or update the persisted task card via `operations` keyed by 1-based `index` (`add`/`update`/`delete`; omit `index` on `update` to replace the whole card). Marking the active step `done` auto-starts the next `pending` step. Multi-stage work only.",
            json!({
                "type": "object",
                "properties": {
                    "operations": {
                        "type": "array",
                        "description": "Ordered row operations `{op, index, title, status}`.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {"type": "string", "enum": ["add", "update", "delete"], "description": "Default `update`"},
                                "index": {"type": "integer", "description": "1-based row index (omit on `update` to replace card; omit on `add` to append)"},
                                "title": {"type": "string", "description": "3-6 word Title-Case label (preserve acronyms; no trailing period)"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done", "skipped", "failed"]}
                            }
                        }
                    }
                },
                "required": ["operations"]
            }),
        ),
        fn_schema(
            "get_steps",
            "Read the persisted task-card plan (1-based indexes and statuses) from the database. Read-only.",
            json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        ),
    ]);

    if enable_ask_user {
        tools.push(fn_schema(
            "ask_user",
            "Render an interactive question card and pause for user input when blocked by genuine ambiguity or an unauthorized irreversible/outward-facing action. Put recommended options first with `(Recommended)`.",
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "Short 2-6 word card title"},
                    "questions": {
                        "type": "array",
                        "description": "1-6 focused questions.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string", "description": "Optional stable ID"},
                                "question": {"type": "string", "description": "Question text"},
                                "options": {
                                    "type": "array",
                                    "description": "Optional choices (strings or `{label, description}`)",
                                    "items": {}
                                },
                                "multi_select": {"type": "boolean", "description": "Allow multiple choices (default false)"},
                                "allow_custom": {"type": "boolean", "description": "Allow custom text alongside options (default true)"},
                                "placeholder": {"type": "string", "description": "Optional input placeholder"}
                            },
                            "required": ["question"]
                        }
                    }
                },
                "required": ["questions"]
            }),
        ));
        tools.push(fn_schema(
            "share_file",
            "Share a downloadable file card in chat. Supply `path` (existing file) OR `filename`+`content`.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Existing workspace file path"},
                    "filename": {"type": "string", "description": "Download filename (required with `content`; optional override for `path`)"},
                    "content": {"type": "string", "description": "File content to share directly"},
                    "encoding": {"type": "string", "enum": ["utf8", "base64"], "description": "Content encoding (default `utf8`)"},
                    "description": {"type": "string", "description": "Optional short card caption"}
                }
            }),
        ));
    }

    if !read_only && !delegate_only {
        tools.extend([
            fn_schema(
                "edit_file",
                "Edit an existing file via exact replacement: `Target`+`Replacement` for one change, or atomic `Edits` array. `Target` must match uniquely (including whitespace) unless `replace_all: true`. On mismatch/ambiguity, re-read or add surrounding context. Use create_file for new files and delete_file for deletions.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path to edit"},
                        "Target": {"type": "string", "description": "Exact existing text (must match uniquely unless replace_all is true)"},
                        "Replacement": {"type": "string", "description": "Replacement text"},
                        "replace_all": {"type": "boolean", "description": "Replace all occurrences (default false)"},
                        "Edits": {
                            "type": "array",
                            "description": "Atomic ordered `{Target, Replacement, replace_all?}` list",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "Target": {"type": "string"},
                                    "Replacement": {"type": "string"},
                                    "replace_all": {"type": "boolean"}
                                },
                                "required": ["Target", "Replacement"]
                            }
                        }
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "create_file",
                "Create or overwrite a file (creates parent dirs; existing files OVERWRITTEN by default; set `Append: true` to append). Prefer edit_file for partial edits.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path to write"},
                        "Content": {"type": "string", "description": "Text to write or append"},
                        "Overwrite": {"type": "boolean", "description": "Replace existing file (default true)"},
                        "Append": {"type": "boolean", "description": "Append to end instead of replacing (default false)"}
                    },
                    "required": ["path", "Content"]
                }),
            ),
            fn_schema(
                "delete_file",
                "Delete a file or directory (`Recursive: true` for directories). Tracked by UI diffs; preferred over shell `rm`.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File or directory to delete"},
                        "Recursive": {"type": "boolean", "description": "Delete directory recursively"}
                    },
                    "required": ["path"]
                }),
            ),
            fn_schema(
                "run_command",
                "Run a non-interactive bash command in a fresh shell (unless `RunPersistent: true`; chain steps with `&&` or pass `Cwd`). Pass `WaitMsBeforeAsync` 2000-5000 for slow builds/tests; if backgrounded, poll `command_status` until `Status: done`. Shell file CRUD is rejected.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandLine": {"type": "string", "description": "Bash command"},
                        "Cwd": {"type": "string", "description": "Working directory (default: workspace)"},
                        "toolSummary": {"type": "string", "description": "Optional 2-5 word summary"},
                        "WaitMsBeforeAsync": {"type": "integer", "description": "Sync wait ms (200-180000, default 45000)"},
                        "RunPersistent": {"type": "boolean", "description": "Reuse persistent shell cwd/env (default false)"},
                        "RequestedTerminalID": {"type": "string", "description": "Reuse specific persistent terminal ID"}
                    },
                    "required": ["CommandLine"]
                }),
            ),
            fn_schema(
                "command_status",
                "Poll a background `run_command` by `CommandId` until `Status: done`, returning exit code and output.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string", "description": "Background CommandId"},
                        "WaitDurationSeconds": {"type": "integer", "description": "Seconds to wait (default 15, max 120)"}
                    },
                    "required": ["CommandId"]
                }),
            ),
            fn_schema(
                "send_command_input",
                "Write stdin to a running background command (include trailing newline), or set `Terminate: true` to stop it.",
                json!({
                    "type": "object",
                    "properties": {
                        "CommandId": {"type": "string", "description": "Running CommandId"},
                        "Input": {"type": "string", "description": "Text to write to stdin"},
                        "Terminate": {"type": "boolean", "description": "Stop the command"}
                    },
                    "required": ["CommandId"]
                }),
            ),
        ]);
    }

    if enable_subagents {
        let subagent_desc = if delegate_only {
            "Delegate workspace, shell, or MCP work to an autonomous subagent (direct tools disabled). Emit independent calls in the same turn."
        } else {
            "Delegate a subtask for parallel multi-domain fan-out, noisy exploration/logs, or isolated read-only verification. Pass `ReadOnly: true` for parallel researchers/auditors."
        };
        tools.push(fn_schema(
            "invoke_subagent",
            subagent_desc,
            json!({
                "type": "object",
                "properties": {
                    "Prompt": {"type": "string", "description": "Self-contained task prompt with exact paths, scope, and deliverables"},
                    "Role": {"type": "string", "description": "2-5 word Title-Case role (e.g. 'Docker Config Auditor')"},
                    "Model": {"type": "string", "description": "Optional model override"},
                    "Workspace": {"type": "string", "description": "Optional workspace override"},
                    "ReadOnly": {"type": "boolean", "description": "Enforce read-only tools (read-only MCPs remain available)"},
                    "MaxSteps": {"type": "integer", "description": "Optional tool-step cap (default 40, max 200)"}
                },
                "required": ["Prompt", "Role"]
            }),
        ));
    }

    if !delegate_only {
        for mt in mcp_tools {
            if !read_only || mt.read_only {
                tools.push(mt.openai_schema.clone());
            }
        }
    }

    // Canonical deterministic sort (`M02`/`[KV-BUG-1]`): guarantees golden bake
    // (`bake.rs`) and runtime turns (`request.rs`) always render identical tool prefixes.
    tools.sort_by(|a, b| {
        let na = a["function"]["name"].as_str().unwrap_or("");
        let nb = b["function"]["name"].as_str().unwrap_or("");
        na.cmp(nb)
    });

    tools
}
