use serde_json::{json, Value};

/// Returns the complete MCP 2026-07-28 tool catalog with both `inputSchema` and `outputSchema`.
#[must_use]
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "facet_query",
            "description": "Search routes, symbols and SQL tables by name, and trace inbound/outbound call chains with blast-radius risk labels, without mounting code bodies. In default `auto` mode, code text is searched when fewer than `limit` symbol names match; pass `mode: \"text\"` to search code text directly even when many symbols match, or `mode: \"symbols\"` to skip text search.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "default": "" },
                    "mode": {
                        "enum": ["auto", "symbols", "text"],
                        "default": "auto",
                        "description": "Default `auto` searches symbol names first and fills remaining `limit` slots with code-text hits. Use `text` to search code text directly even when many symbols match, or `symbols` to skip text search."
                    },
                    "trace_target": { "type": "string" },
                    "direction": { "enum": ["inbound", "outbound", "both"], "default": "both" },
                    "depth": { "type": "integer", "default": 2 },
                    "limit": { "type": "integer", "default": 20 }
                }
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "hits": { "type": "array" },
                    "text_hits": { "type": "array" },
                    "trace": { "type": ["object", "null"] }
                }
            }
        },
        {
            "name": "facet_mount",
            "description": "Compile a writable, cross-layer Virtual Slice (natural-language `intent`, routes, symbols, UI hooks, `event:<name>`, `job:<name>`, `model:<Name>`, `graphql:<Op>`, `rpc:<Svc.Method>`, `openapi:<METHOD /path>`, `file:<path>`, `sql:<table>`, multi-seed `targets`, or git `diff_ref`) inside an isolated MVCC/SSI transaction. The response states how complete the slice is: `files` outlines what else each file contains, `omitted_frontier` lists the closest of what did not fit the budget (`omitted_more` counts the rest), `unresolved_refs` lists references the linker could not follow, and `unresolved_unchecked` lists files it could not check. The budget bounds what is sent: the code and the lines that frame each anchor, and `tokens_used` is the size of the slice document. Omitted `depth` and `token_budget` come from `[slicing]` in facet.toml.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Single target, comma-separated multi-seed targets, or natural-language task phrase (auto-resolved via BM25 + graph proximity when not an exact route/symbol)." },
                    "targets": { "type": "array", "items": { "type": "string" }, "description": "Explicit multi-seed target list merged into one unified slice." },
                    "intent": { "type": "string", "description": "Natural-language task phrase (e.g. 'validate currency on tax IDs'); selects top connected seeds via BM25 + 2-hop graph proximity in 1 round-trip." },
                    "max_seeds": { "type": "integer", "default": 3, "description": "Maximum auto-selected seeds when using `intent` slicing (default 3)." },
                    "outline": { "type": "boolean", "default": false, "description": "Show every anchor by its signature alone, read-only: several times more of the code for the same budget. Use it to find your way, then patch the anchors you change (facet_patch mounts them itself) or mount them without `outline`." },
                    "diff_ref": { "type": "string", "description": "Mount exact CST anchors modified in git diff (e.g. 'working-tree', 'HEAD~1', 'main')." },
                    "depth": { "type": "integer", "description": "Defaults to `slicing.default_depth` (2 unless configured)." },
                    "token_budget": { "type": "integer", "description": "Defaults to `slicing.default_token_budget` (4000 unless configured); capped at `slicing.max_token_budget`." },
                    "include_callers": { "type": "boolean", "default": false },
                    "include_tests": { "type": "boolean", "default": true },
                    "agent_id": { "type": "string", "description": "Defaults to a unique per-session agent identity" },
                    "agent_role": { "type": "string" }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["tx_id", "slice_id", "slice_uri", "snapshot_lsn", "tokens_used", "anchors", "slice_document"],
                "properties": {
                    "tx_id": { "type": "string" },
                    "slice_id": { "type": "string" },
                    "slice_uri": { "type": "string" },
                    "snapshot_lsn": { "type": "integer" },
                    "tokens_used": { "type": "integer", "description": "The size of `slice_document`, the lines that frame each anchor included." },
                    "physical_tokens_total": { "type": "integer", "description": "The size of every file the slice draws from, whole." },
                    "predicates_locked": { "type": "array", "items": { "type": "string" } },
                    "omitted_frontier": { "type": "array", "description": "The closest of the connected anchors left out because the token budget ran out: twelve at most." },
                    "omitted_more": { "type": "object", "description": "Present when more were left out than `omitted_frontier` lists: how many more, and their size.", "properties": { "count": { "type": "integer" }, "tokens": { "type": "integer" } } },
                    "unresolved_refs": { "type": "array", "description": "References inside the slice that the linker could not resolve." },
                    "unresolved_unchecked": { "type": "array", "items": { "type": "string" }, "description": "Files whose references could not be checked; empty means `unresolved_refs` is complete." },
                    "files": {
                        "type": "array",
                        "description": "One entry per physical file the slice draws from.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" },
                                "lines": { "type": "integer" },
                                "tokens": { "type": "integer" },
                                "in_slice": { "type": "array", "items": { "type": "string" } },
                                "not_in_slice": { "type": "array", "items": { "type": "string" }, "description": "Selectors of other anchors in the file (capped); mount `<path>#<selector>` or call facet_expand to see one." },
                                "not_in_slice_total": { "type": "integer" }
                            }
                        }
                    },
                    "intent_seeds": { "type": ["array", "null"] },
                    "anchors": { "type": "array", "description": "The anchors of the slice in the order the document shows them. Its lines and hash are on the line that opens each anchor there.", "items": { "type": "object", "properties": { "id": { "type": "string" }, "anchor": { "type": "string" }, "access_mode": { "type": "string" } } } },
                    "slice_document": { "type": "string" }
                }
            }
        },
        {
            "name": "facet_expand",
            "description": "Pull additional anchors (e.g., broken callers or omitted frontier) into an active slice transaction. The response holds only the blocks it adds (`added` lists their ids) and says why any other requested anchor was not added (`not_added`).",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id", "anchors"],
                "properties": {
                    "tx_id": { "type": "string" },
                    "anchors": { "type": "array", "items": { "type": "string" } },
                    "agent_id": { "type": "string", "description": "Only needed to take over another session's transaction" }
                }
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "tx_id": { "type": "string" },
                    "slice_document": { "type": "string" }
                }
            }
        },
        {
            "name": "facet_stage",
            "description": "Stage surgical (`replace`) or full (`new_body`) anchor edits in tx_id. Staging is cumulative: each call adds to what is already staged, and a later patch on the same anchor edits the result of the earlier one; pass `reset: true` to discard what was staged before. A call that fails stages nothing and leaves earlier edits in place. Checks policy, syntax and contract expansion; if your edit breaks callers outside the slice the status is EXPANSION_REQUIRED and those callers are added to the transaction under the ids in `auto_expanded_anchors`. Every response carries `next_step` (what to call now) and `diff` (what a commit would change; a file it creates or deletes is named with its size).",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id"],
                "properties": {
                    "tx_id": { "type": "string" },
                    "patches": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["id"],
                            "properties": {
                                "id": { "type": "string", "description": "Slice id (`a3`), full anchor URI (`ts:src/a.ts#charge`), or a selector that is unique in the slice (`charge`)." },
                                "replace": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "required": ["old", "new"],
                                        "properties": { "old": { "type": "string" }, "new": { "type": "string" }, "all": { "type": "boolean", "default": false, "description": "Replace every occurrence of `old`. Without it `old` must occur exactly once." } }
                                    }
                                },
                                "new_body": { "type": "string" },
                                "delete": { "type": "boolean" },
                                "expected_hash": { "type": "string" }
                            }
                        }
                    },
                    "new_blocks": {
                        "type": "array",
                        "description": "New symbols to add, such as a function next to one in the slice.",
                        "items": {
                            "type": "object",
                            "required": ["anchor", "body"],
                            "properties": {
                                "anchor": { "type": "string", "description": "Anchor URI the new symbol will have, e.g. `ts:src/cart.ts#discount` or `rs:src/lib.rs#Counter.bump`." },
                                "body": { "type": "string", "description": "The whole symbol, written without the indentation of its surroundings." },
                                "insert_after": { "type": "string", "description": "Slice id, selector or anchor URI of an anchor of the same file in this slice: the new symbol is written right after it, at its indentation. Without it the symbol goes to the end of the file (or starts a new file)." }
                            }
                        }
                    },
                    "file_ops": {
                        "type": "array",
                        "description": "Whole-file transactional ops (`create`, `write`, `replace`, `delete`, `rename`) executed under MVCC/SSI.",
                        "items": {
                            "type": "object",
                            "required": ["op"],
                            "properties": {
                                "op": { "enum": ["create", "write", "replace", "delete", "rename"] },
                                "path": { "type": "string" },
                                "content": { "type": "string" },
                                "replace": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "required": ["old", "new"],
                                        "properties": { "old": { "type": "string" }, "new": { "type": "string" }, "all": { "type": "boolean", "default": false, "description": "Replace every occurrence of `old`. Without it `old` must occur exactly once." } }
                                    }
                                },
                                "from": { "type": "string" },
                                "to": { "type": "string" }
                            }
                        }
                    },
                    "reset": { "type": "boolean", "default": false, "description": "Discard everything staged earlier in this transaction before applying this call." },
                    "verify": { "type": "boolean", "default": true },
                    "compiler_check": { "type": "boolean", "default": false, "description": "Compile the staged result with `cargo check` or `tsc`; anchors it breaks are added to the transaction, and with `auto_commit` nothing is written unless it passes. The response reports what ran in `compiler_check`, including newly introduced compiler warnings." },
                    "deny_warnings": { "type": "boolean", "default": false, "description": "When `compiler_check` is true, treat newly introduced compiler warnings (e.g. unused imports, dead code) as blocking errors." },
                    "run_tests": { "type": "boolean", "default": false },
                    "auto_commit": { "type": "boolean", "default": false, "description": "Commit in the same call when every check passes." },
                    "agent_id": { "type": "string", "description": "Only needed to take over another session's transaction" }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["status", "tx_id", "physical_files_impacted", "diagnostics"],
                "properties": {
                    "status": { "type": "string" },
                    "tx_id": { "type": "string" },
                    "next_step": { "type": "string", "description": "What to call next, in plain words." },
                    "diff": { "type": "string", "description": "Unified diff of everything staged so far." }
                }
            }
        },
        {
            "name": "facet_patch",
            "description": "1-call edit: mounts `target`, applies `replace` or `new_body`, checks contracts and conflicts, and commits. To change several anchors at once (a signature and its callers), pass `edits` instead: they are mounted, checked and committed together, or not at all. If a target matches several anchors, the one containing the `old` text is used; if that is still ambiguous the candidates are listed and nothing changes. When the edit cannot be applied the transaction is closed again; when follow-up is needed (EXPANSION_REQUIRED, SSI_CONFLICT) tx_id stays open and `next_step` says how to continue.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Symbol, route, `<path>#<selector>`, or full anchor URI. Required unless `edits` is given." },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Several edits committed as one, in place of `target`, `replace` and `new_body`.",
                        "items": {
                            "type": "object",
                            "required": ["target"],
                            "properties": {
                                "target": { "type": "string", "description": "Symbol, route, `<path>#<selector>`, or full anchor URI." },
                                "replace": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "required": ["old", "new"],
                                        "properties": { "old": { "type": "string" }, "new": { "type": "string" }, "all": { "type": "boolean", "default": false } }
                                    }
                                },
                                "new_body": { "type": "string" }
                            }
                        }
                    },
                    "replace": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["old", "new"],
                            "properties": { "old": { "type": "string" }, "new": { "type": "string" }, "all": { "type": "boolean", "default": false, "description": "Replace every occurrence of `old`. Without it `old` must occur exactly once." } }
                        }
                    },
                    "new_body": { "type": "string" },
                    "compiler_check": { "type": "boolean", "default": false, "description": "Compile the staged result with `cargo check` or `tsc` before committing; nothing is written unless it passes. Slower than the default checks. The response reports what ran in `compiler_check`, including newly introduced compiler warnings." },
                    "deny_warnings": { "type": "boolean", "default": false, "description": "When `compiler_check` is true, treat newly introduced compiler warnings (e.g. unused imports, dead code) as blocking errors." },
                    "auto_commit": { "type": "boolean", "default": true },
                    "agent_id": { "type": "string", "description": "Defaults to a unique per-session agent identity" }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["status", "tx_id"],
                "properties": {
                    "status": { "type": "string" },
                    "tx_id": { "type": "string" },
                    "compiler_check": {
                        "type": "object",
                        "description": "Present when `compiler_check` was requested.",
                        "properties": {
                            "outcome": { "enum": ["passed", "failed", "not_applicable", "unavailable"] },
                            "compiler": { "type": "string" },
                            "duration_ms": { "type": "integer" },
                            "errors": { "type": "integer" },
                            "warnings": { "type": "array", "description": "Newly introduced compiler warnings (pre-existing warnings excluded)." },
                            "detail": { "type": "string" }
                        }
                    }
                }
            }
        },
        {
            "name": "facet_test",
            "description": "Run the transaction's tests against its staged result in a temporary copy, without touching the working tree: the tests of the mounted target and of the code it changes, the test files it creates or edits, and the project's QA scripts (`verify.qa_scripts`) that reach the slice. Tests of code the slice only shows as context are not run. Each language runs under its own runner (`bun test`, `pytest`, `cargo test`) and the results are added up. `NO_LINKED_TESTS` means none were found; `NO_RUNNER` means the ones found are in a language no runner here covers, and `not_run` lists such files.",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id"],
                "properties": {
                    "tx_id": { "type": "string" },
                    "filter": { "type": "string" },
                    "agent_id": { "type": "string", "description": "Only needed to take over another session's transaction" }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["status", "tx_id", "passed", "failed", "duration_ms", "failures"]
            }
        },
        {
            "name": "facet_edit",
            "description": "Apply whole-file operations (`create`, `write`, `replace`, `delete`, `rename`) under the same policy, conflict, audit and undo rules as anchor edits. Without `tx_id` this is one self-contained call; with `tx_id` the operations are added to what that transaction already has staged and everything is verified together.",
            "inputSchema": {
                "type": "object",
                "required": ["file_ops"],
                "properties": {
                    "file_ops": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "required": ["op"],
                            "properties": {
                                "op": { "enum": ["create", "write", "replace", "delete", "rename"] },
                                "path": { "type": "string" },
                                "content": { "type": "string" },
                                "replace": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "required": ["old", "new"],
                                        "properties": { "old": { "type": "string" }, "new": { "type": "string" }, "all": { "type": "boolean", "default": false, "description": "Replace every occurrence of `old`. Without it `old` must occur exactly once." } }
                                    }
                                },
                                "from": { "type": "string" },
                                "to": { "type": "string" }
                            }
                        }
                    },
                    "tx_id": { "type": "string", "description": "Optional existing transaction ID to append these file operations to." },
                    "compiler_check": { "type": "boolean", "default": false, "description": "Compile the staged result with `cargo check` or `tsc` before committing; nothing is written unless it passes." },
                    "deny_warnings": { "type": "boolean", "default": false, "description": "When `compiler_check` is true, treat newly introduced compiler warnings (e.g. unused imports, dead code) as blocking errors." },
                    "auto_commit": { "type": "boolean", "default": true },
                    "agent_id": { "type": "string", "description": "Defaults to a unique per-session agent identity (or specify owner's agent_id to take over an existing tx_id)" },
                    "agent_role": { "type": "string" }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["status", "tx_id"]
            }
        },
        {
            "name": "facet_commit",
            "description": "Write the staged edits to disk after checking for conflicts with concurrent commits. Refused while the last stage failed verification; `next_step` says what to do on any outcome.",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id"],
                "properties": {
                    "tx_id": { "type": "string" },
                    "agent_id": { "type": "string", "description": "Only needed to take over another session's transaction" }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["status", "tx_id"]
            }
        },
        {
            "name": "facet_rebase",
            "description": "Advance tx_id to HEAD after a peer commit, refreshing the slice and replaying your staged edits on it. If they no longer apply they are discarded and `dropped_staged_edits` says why; stage them again against `updated_slice_document`.",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id"],
                "properties": {
                    "tx_id": { "type": "string" },
                    "agent_id": { "type": "string", "description": "Only needed to take over another session's transaction" }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["tx_id", "old_lsn", "new_lsn", "updated_slice_document"]
            }
        },
        {
            "name": "facet_abort",
            "description": "Abort an open transaction, discarding staged edits and releasing all SIREAD locks.",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id"],
                "properties": {
                    "tx_id": { "type": "string" },
                    "agent_id": { "type": "string", "description": "Only needed to take over another session's transaction" }
                }
            },
            "outputSchema": { "type": "object" }
        },
        {
            "name": "facet_undo",
            "description": "Selectively revert a committed transaction's anchor edits, file operations, and synthesized migrations while preserving later disjoint peer commits.",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id"],
                "properties": {
                    "tx_id": { "type": "string" },
                    "force": { "type": "boolean", "default": false }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["status"]
            }
        },
        {
            "name": "facet_audit",
            "description": "Inspect the hash-chained immutable transaction audit ledger and verify chain integrity.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "default": 20 }
                }
            },
            "outputSchema": {
                "type": "object",
                "required": ["chain_valid", "total", "entries"],
                "properties": {
                    "chain_valid": { "type": "boolean" },
                    "total": { "type": "integer" },
                    "entries": { "type": "array" }
                }
            }
        },
        {
            "name": "facet_status",
            "description": "Inspect active transactions, SIREAD lock graph, rw-antidependency edges, and repository index stats.",
            "inputSchema": { "type": "object", "properties": {} },
            "outputSchema": { "type": "object" }
        }
    ])
}
