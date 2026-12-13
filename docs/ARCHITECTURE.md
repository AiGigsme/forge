# Forge architecture

## Data flow

```text
egui event
   │
   ▼
ForgeApp ───────────────► RopeBuffer ◄──── undo/redo editing state
   │                         │
   │                         └──── InputEdit ───► tree-sitter
   │
   ├── ActiveFileContext ───────────────┐
   ├── conversation history             │
   └── Workspace clone                  ▼
                              AgentHandle / Tokio
                                      │
                                      ▼
                              Ollama /api/chat
                                      │
                    streamed tokens and tool calls
                                      │
                    ┌─────────────────┴─────────────────┐
                    ▼                                   ▼
               read/search                        propose_edit
                    │                                   │
                    ▼                                   ▼
               tool message                 EditProposal + unified diff
                                                        │
                                            Accept & Save / Reject
                                                        │
                                              validated atomic write
```

## LSP data flow

```text
Document open/change/save/close
   │
   ▼
LspHandle ── full-text versioned notifications ──► rust-analyzer stdio
   │                                                   │
   │                              JSON-RPC Content-Length transport
   │                                                   │
   ├────────────── publishDiagnostics ◄───────────────┤
   │                                                   │
   ├────────────── definition/hover/completion ◄──────┘
   ▼
Shared DiagnosticStore ──► Problems panel
   │
   └──────────────────────► get_diagnostics agent tool
```

Every semantic UI response carries its origin path and rope revision. The app discards responses for a newer buffer. Diagnostic publication versions are tracked independently from current document versions, allowing the agent to distinguish fresh, pending, and unavailable results.

## Batch and checkpoint data flow

```text
propose_edit / propose_batch
   │
   ▼
EditBatch staged in the UI
   │
   ▼
Validate every current open-buffer/disk base before any write
   │
   ├── stale ──► reject entire batch; no writes
   │
   └── valid
         │
         ▼
Apply files ── later failure ──► restore earlier writes in reverse order
         │
         ▼
Update documents/LSP ──► capture plaintext local checkpoint
                              │
                              ▼
                    Review Restore ──► validate post-checkpoint state
                              │
                              ▼
                    New EditBatch for user approval
```

`EditProposal` tracks `base_exists` separately from base text so empty existing files and new files behave correctly. Batch snapshots validate disk and any open buffer independently, then recheck before each write. Restore uses deletion for files created by the original batch and recreation for files deleted by it. Recovery is best-effort transactional rollback, not true cross-file atomicity; failed rollback paths are reported for manual recovery.

## Verification data flow

```text
Agent request_command / Run Checks / Accept & Verify
   │
   ▼
AgentTask::AwaitingCommandApproval
   │
   ├── Reject ──► explicit editor outcome ──► optional agent resume
   │
   └── Approve
         │
         ▼
CommandRequest validation + exact approval display
         │
         ▼
Constrained Cargo process ── stdout/stderr/exit/timeout/cancel
         │
         ▼
Generation-matched CommandEvent ──► optional agent resume
```

Commands are structured `program + args`, never shell strings. The model can stage a command but cannot start it. The command worker uses a separate approval from file edits and a generation ID so late results cannot affect a newer task.

## Modules

- `src/document.rs`: `RopeBuffer` adapts `ropey::Rope` to `egui::TextBuffer`. egui needs contiguous text for glyph layout, so a `String` is maintained only as a display cache. Each mutation also produces a tree-sitter `InputEdit` and sequential recorded LSP edits; `Document` applies tree edits before incremental reparsing through a grammar registry (Rust, Python, JavaScript/JSX, TypeScript/TSX, JSON). LSP document versions are monotonic. Each `Document` also keeps a SHA-256 `disk_hash` of the text as loaded/last saved; `save_checked` compares it against the current file so external edits/deletions become explicit conflicts instead of silent overwrites, while unconditional `save` remains for post-conflict overwrite and internal bookkeeping. Layout styling is parameterized (0.22): per-document font size and dark/light palettes drive highlight/plain layouts, changed via `set_font_size`/`set_dark_mode` sentinel-forced relayouts from the Settings UI.
- `src/lsp/protocol.rs`: bounded JSON-RPC `Content-Length` framing with fragmented/coalesced input and truncated-header/body tests.
- `src/lsp/mod.rs`: multi-server process lifecycle (`LspHandle` owns one slot per detected kind — `detect_all` marker priority Rust > Python > TypeScript — each with its own runtime/actor under a shared diagnostics epoch, shared event channel, and path-based command routing via `serves_path`; per-kind command/install-hint/preflight (TS7 `tsserver.js` absence reported before spawn) and correct `languageId`s), initialization with negotiated sync kind/encoding (recorded per file by the serving actor), incremental/full `didChange` content changes, request routing, shutdown, and semantic response parsing. The trust gate wraps every server.
- `src/diagnostics.rs`: shared versioned diagnostic snapshots, severity filtering, pending-publication detection, and lock-safe accessors.
- `src/text_position.rs`: rope/LSP position conversion for UTF-8 byte columns and UTF-16 code units.
- `src/batch.rs`: validate-first multi-file application through a testable `BatchIo` abstraction, independent disk/buffer snapshots, per-write rechecks, reverse-order best-effort rollback, and creation/deletion support.
- `src/checkpoint.rs`: workspace-hashed local plaintext checkpoint manifests in owner-only Unix storage, symlink rejection, explicit deletion, stale-restore checks, and reviewable `EditBatch` restoration.
- `src/command.rs`: constrained Cargo request validation, canonical working directories, sanitized process environments, capped UTF-8 output, unified wait/drain deadlines, tracked process-group cancellation on Unix, and generation-scoped command events.
- `src/task.rs`: explicit agent task states and transitions for running, edit review, command approval, verification, completion, failure, and cancellation.
- `src/workspace.rs`: canonical workspace boundary, file-tree scanning, ignored-file walking, reusable `list_all_files`/`search_workspace` APIs, diagnostic queries, and tool implementations. `propose_edit` and `request_command` return staged data only; neither writes files nor starts commands. User-facing explorer operations (`create_file`, `create_dir`, `rename_path`, `delete_path`) validate containment through the nearest existing ancestor, refuse existing targets and `..`/absolute paths, and address symlinks themselves rather than their targets on rename/delete.
- `src/proposal.rs`: single-file edits and coordinated `EditBatch` values with existence metadata, duplicate-path validation, and `similar`-generated unified diffs.
- `src/agent.rs`: chat providers — local Ollama (UTF-8-safe NDJSON stream framing, `/api/tags` model discovery into size-labeled `LocalModel` entries) and hosted OpenAI-compatible API (SSE accumulation with fragmented tool-call assembly, provider-specific tool-call/tool-message wire shapes, env-resolved bearer key via `resolve_api_key`, never persisted). Both feed the same generation-scoped agent loop with cancellation and the step limit. `get_diagnostics` reads the shared LSP snapshot without holding its lock during unrelated file tools. `request_command` pauses for separate human approval regardless of provider.
- `src/completion.rs`: dedicated FIM completion service with bounded local context, generation-scoped events, sanitized/capped suggestions, and Ollama chat transport. Suggestions are opt-in and bound to path/revision/cursor before rendering or acceptance.
- `src/retrieval.rs`: local incremental hybrid retrieval with declaration-aware chunks, SHA-256 change detection, Ollama embeddings, owner-only persisted vectors, exact-token boosting, and ranked citations.
- `src/setup.rs`: first-run prerequisite checks (Ollama tags + `rust-analyzer --version` with timeout), streaming model pulls with progress/cancellation, and fixed-argv rustup install with streamed output.
- `src/terminal.rs`: user-run PTY terminal (portable-pty) with ANSI stripping, resize, stop/drop cleanup, and capped output events. This is a human shell only; the agent has no shell tool.
- `src/run.rs`: user-run configurations — per-workspace persisted `RunConfig`s (program/args/env/cwd, owner-only app-data store keyed by canonical workspace, presets for cargo/python/node), shell-like argument tokenizing and `KEY=value` env parsing with validation, workspace-contained cwd resolution, and a PTY `RunHandle` (direct exec, no shell; sanitized inherited environment plus config overrides; ANSI-stripped streamed output; non-blocking exit-code polling). The Run panel is trust-gated and entirely separate from approval-gated agent verification.
- `src/debug.rs`: user-run DAP debugger client — adapter resolution (env override > codelldb > CLT lldb-dap), deferred-launch driver task (initialize → launch without awaiting → initialized event installs breakpoints → configurationDone → stopped fetches threads/stack/scopes/variables), Content-Length framing reused from `lsp::protocol`. Trust-gated at the app layer like Run; the agent has no debug tool.
- `src/mcp.rs`: generic MCP client — user-configured stdio servers (`mcp_servers.json`, owner-only, app-data only), newline-delimited JSON-RPC with per-request timeouts and server-stderr tail diagnostics, `tools/list`/`tools/call` flattened to bounded text, namespaced definitions (`mcp_<server>__<tool>`) merged into the agent loop per run (connected at run start, shut down at end). The app only passes servers for trusted workspaces; REA preset included.
- `src/trust.rs`: persisted trusted-workspace store (`trust.json`, owner-only, canonical-path matching, fail-closed on missing/corrupt data). The app gates three things on it: `LspHandle` never starts rust-analyzer for an untrusted workspace (`new_with_trust`/`set_trusted`, restart-proof), `Workspace.indexing_allowed` defaults false so the agent's `search_codebase` tool returns a structured restricted response instead of building an embedding index, and manual/auto LSP restart is refused with an explanatory status. Trust is granted/revoked from the prompt window, status-bar indicator, and the Setup → Workspace Trust section (including per-entry revocation with immediate LSP stop + diagnostics clear for the current workspace).
- `src/find.rs`: GUI-free in-file find/replace and go-to-line logic over char indices — normalized matching with lowercase-expansion owner mapping (Unicode-safe ranges), overlapping occurrences, wrap-aware step selection, one-pass replace-all (replacement never rescanned), and `line[:col]` parsing/clamping. The app caches matches per (path, revision, query, case), renders the ⌘F/⌘H bar with all-match highlighting (selected match via `pending_selection`), and applies replacements as recorded buffer edits through the normal dirty/LSP flow.
- `src/drafts.rs`: autosaved dirty-buffer drafts for crash recovery — owner-only (`0700`/`0600`) hash-named JSON records filtered per workspace, corruption-tolerant loads, temp-file-plus-rename overwrites. The app debounces writes 1.5 s after edits settle, deletes drafts on save/explicit discard/batch-accept, and offers explicit Restore/Discard on the next launch; drafts never auto-apply and never include staged agent proposals.
- `src/git.rs`: user-run Git panel backend — porcelain-v1 `-z` status parsing (branch/upstream/ahead-behind, renames with origins, conflicts, untracked), staged/unstaged diffs (`--no-ext-diff --no-textconv`, literal pathspecs), stage/unstage/commit as fixed argument vectors with a sanitized environment, per-operation timeouts and capped/drained output, and process-group kill on timeout. Read-only operations add `--no-optional-locks` and `-c core.fsmonitor=false`; commit keeps the user's hooks/signing configuration like terminal Git. Background `GitHandle` events are generation-tagged (one operation in flight). The agent has no Git tool.
- `src/session.rs`: local session settings for workspace, open/active tabs, model/host, Problems visibility, panel sizes, ghost-text preferences, terminal height, editor font size/word-wrap/theme, and cumulative ghost metrics; restored only when the saved workspace matches (settings metrics/theme themselves are user-global and apply regardless).
- `src/app.rs`: native panels, tabs, chat, review UI, Problems navigation, semantic actions, quick open, global search, command palette, editor history, bounded LSP auto-restart, inline diagnostic conversion, and acceptance logic. Acceptance compares current text with the proposal's base before any write.

## Why edits pause the agent

The MVP permits one staged proposal per agent turn. After `propose_edit`, the tool response instructs the model to stop and the loop exits for human review. This prevents a later tool call from accidentally assuming an unaccepted change exists. Accept/reject inserts an explicit editor event into the conversation so the next turn knows the outcome.

## Recommended milestones

See [CURSOR_ROI_BLUEPRINT.md](CURSOR_ROI_BLUEPRINT.md) for the comparison, ROI ranking, detailed design, tests, and release gates.

Completed: the Rust LSP client, versioned diagnostics, Problems navigation, definition, hover, completion, and the agent diagnostics tool.

Completed: minimal agent task state, generation-scoped events, approved Cargo verification, Run Checks/Run Tests, Accept & Verify, `request_command`, and real-output agent resumption.

Completed: multi-file edit batches with validate-first acceptance and rollback, plus local checkpoints with reviewable restoration and explicit deletion.

Completed: frequent-editor UX (quick open/global search/palette/session/history), inline diagnostics, bounded automatic LSP restart, incremental LSP `didChange` with full-sync fallback, the opt-in FIM spike, and local hybrid retrieval evaluated by a live ranking fixture.

Completed: broader tree-sitter grammars and a row-synchronized line-number gutter.

Completed: first-run setup/packaging (0.14), integrated PTY terminal (0.15), and the user-run Git panel with status/diff/stage/unstage/commit/branch (0.16).

Completed: explorer file operations (create/rename/delete with workspace containment and dirty-buffer refusal), hash-checked saves with a Reload/Save As/Overwrite conflict dialog, and autosaved drafts with explicit crash recovery (0.17). `Document` tracks a SHA-256 disk hash rebased at load/last save/batch-accept; `save_checked` refuses external-change overwrites.

Completed: in-file find/replace (Cmd-F/H) and go-to-line (Cmd-G) with match highlighting and selection jumps (0.18).

Completed: workspace trust gate — restricted mode (no LSP, no semantic indexing) until the user explicitly trusts a workspace, persisted per canonical path with revocation in Setup (0.19); plus the 0.18.1 launch fix (never open `/` as a workspace).

Completed: user-run configurations (Run panel with per-workspace program/args/env/cwd, PTY streaming, exit codes; trust-gated, agent-unreachable) (0.20).

Completed: polyglot language servers v1 — marker-based single-server selection (rust-analyzer/Pyright/TypeScript), per-language routing and `languageId`s, Setup detection for all three servers with install hints, live Pyright + TypeScript diagnostics round-trip tests (0.21).

Completed: Settings UI (font size, word-wrap toggle, Dark/Light/System theme with editor palettes, keybindings reference) and cross-session persisted ghost-text metrics (0.22).

Completed: bracket-pair cursor highlighting (`document::matching_bracket`, naive `(){}[]` scan), 2 MiB editable read cap with read-only binary/large previews (`Document.read_only` save guards), and a data-driven ghost-text recommendation in Settings (volume + acceptance thresholds; opt-in until usage qualifies) (0.23).

Completed: hosted/BYOK provider for the agent loop (OpenAI-compatible streaming, env-only credentials; FIM/embeddings/summary remain local Ollama) (0.24).

Completed: multi-server LSP (all detected servers concurrently in mixed workspaces, path routing, per-file encodings, TS7 preflight reporting) and a cached editor minimap with viewport indicator (0.25).

Completed: split editor panes (0.26); Analyzer trend history (previous-report rotation + stable-key diffs) and a generic MCP client for the agent (user-configured stdio servers, trust-gated, REA preset live-verified) (0.27).

Completed: cross-platform CI (macOS/Linux/Windows build+test, GUI smokes) with tagged-release publishing, plus an in-app update check against the newest GitHub release tag (manual download, no silent self-update) (0.28).

Completed: notarized macOS builds (Developer ID auto-detection, hardened runtime, NOTARIZE=1 staple flow verified by spctl; CI assets stay ad-hoc, local notarized zip swaps into releases) (0.29), and a DAP debugger v1 (deferred-launch driver, gutter breakpoints, frames/variables, stopped-line highlight; fake-adapter verified, real adapters stall at launch in sandboxed environments) (0.30).

The remaining implementation order is:

1. Multi-cursor needs a custom editor widget (egui `TextEdit` is single-cursor).
2. TS 7 support when typescript-language-server grows it; cross-file Tab jumps (research).

Two invariants apply throughout: asynchronous results must belong to the current document/task generation, and command approval remains separate from edit approval.
