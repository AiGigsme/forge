# Forge

Forge is a local-first, standalone AI code editor written in Rust. It combines a native GPU-rendered egui interface, a rope-backed text buffer, incremental tree-sitter parsing, rust-analyzer language intelligence, and an Ollama tool-calling agent with mandatory diff review.

This repository contains a working **agent-first MVP**, not a claim of feature parity with Cursor.

## Run

Requirements:

- Rust 1.95 or newer
- [Ollama](https://ollama.com/) running locally
- A tool-capable model (the default is `qwen3-coder:30b`)
- `rust-analyzer` for Rust diagnostics, navigation, hover, and completion

```bash
rustup component add rust-analyzer
ollama serve
cargo run
```

Open the current directory in a terminal before running, or pass a workspace path:

```bash
cargo run -- /path/to/your/project
```

Use another installed model or Ollama endpoint through environment variables:

```bash
FORGE_MODEL=qwen3:8b OLLAMA_HOST=http://127.0.0.1:11434 cargo run
```

Build an optimized standalone binary:

```bash
cargo build --release
./target/release/forge /path/to/your/project
# Optionally open a workspace-relative file immediately:
./target/release/forge /path/to/your/project src/main.rs
```

Build a signed macOS app bundle (ad-hoc by default; set `CODESIGN_IDENTITY` for Developer ID signing):

```bash
scripts/make_app.sh --zip
open dist/Forge.app
```

On first launch the **Setup** wizard checks Ollama and rust-analyzer, explains missing prerequisites, can pull models in-app with progress/cancel, and can install rust-analyzer via rustup. It auto-opens when a prerequisite is missing.

## Controls

- **Open Folder**: switch workspaces after saving edited files and stopping the agent
- **Save / Cmd-S**: save the active editor tab
- **Cmd-Enter**: send the current prompt
- **Cmd-P**: quick-open a workspace file with fuzzy filtering
- **Cmd-Shift-F**: global literal workspace search
- **Cmd-Shift-P**: command palette
- **Alt-← / Alt-→**: navigate editor history
- **F12**: go to the definition at the cursor in a Rust file
- **Ctrl-Space**: request LSP completion at the cursor
- **Ghost text (opt-in spike)**: enable in the Agent panel; Tab accepts, Cmd+→ accepts a word, Esc dismisses
- **Hover**: request rust-analyzer hover documentation
- **Problems**: toggle the versioned diagnostics panel; click a problem to navigate
- **Restart LSP**: restart rust-analyzer and re-open current documents
- **Stop**: cancel the active agent turn
- **Accept All & Save**: validate every disk/buffer base in a single- or multi-file batch, apply with best-effort rollback, and capture a checkpoint
- **Accept & Verify**: save a single-file edit, approve a Cargo check, and send actual results to the agent
- **Checkpoints**: list local checkpoints, review a restore diff, or explicitly delete a checkpoint
- **Analyze**: run the deterministic Project Analyzer Wizard (structure, parse/diagnostic health, test signals, risk hotspots, secret-filename presence without reading contents, and a Rust-conversion snapshot)
- **Terminal (Cmd-\`)**: user-run shell in the opened workspace (agent still has no shell tool)
- **Git panel**: branch/upstream + ahead/behind, changed files with staged/unstaged codes, per-file diff (unstaged/staged toggle; untracked files preview as all-added), Stage/Unstage (per file or all), and commit of staged changes with a message. User-run only — the agent has no Git tool. Read-only operations disable fsmonitor/external-diff/pager helpers; commit uses your normal Git config and hooks like terminal Git. Push/pull/branch switching are not in the panel yet (use the terminal).
- **Explorer file operations**: New File / New Folder (header buttons or right-click a folder → "New File here…"), Rename and Delete from right-click menus (delete asks first, is permanent with no Trash, and folders can only be deleted when empty). Paths are validated inside the workspace; existing targets are never overwritten, and renaming/deleting is refused while an affected file has unsaved changes.
- **Save conflicts**: if a file changed on disk (or was deleted) since you opened it, saving shows a conflict dialog with a disk-vs-buffer diff and explicit choices — Reload from Disk, Save Buffer As…, Overwrite Disk, or Keep Editing. Nothing is silently overwritten.
- **Crash recovery**: dirty buffers autosave as drafts (debounced, owner-only storage). After a crash/restart, Forge lists recoverable drafts and only restores one when you click Restore (it loads as unsaved changes for your review); Discard deletes the draft. Saving or explicitly discarding at quit clears drafts.
- **Find / Replace (⌘F / ⌘H)**: in-file search bar with match count, previous/next (Enter / Shift+Enter, wraps), case-sensitive toggle, and visually highlighted matches with the current one selected. ⌘H adds Replace and Replace All; replacements go through the normal dirty/LSP edit flow (nothing written until you save, and save-time conflict checks still apply). Opening find seeds the query from the current selection when there is one. Esc closes the bar and returns focus to the editor.
- **Go to Line (⌘G)**: jump to a 1-based line (with optional `:column`, e.g. `12:5`), clamped to the document, recorded in navigation history.
- **Workspace trust**: opening a folder Forge has never seen starts in *restricted mode* — rust-analyzer is not started (it can run build scripts/proc macros from a repo) and semantic indexing stays off, behind a “Trust this workspace?” prompt. Trusted workspaces are remembered (per canonical path) and can be revoked anytime in **Setup → Workspace Trust**; the status bar shows a Restricted indicator while untrusted. Editor, exact search, file operations, terminal, and the Git panel remain available in restricted mode.
- **Run panel**: save named run configurations per workspace (program + arguments + environment + working directory; Cargo/Python/Node presets), then Run/Stop them with live PTY output and exit-code reporting. User-run only and trust-gated; the agent's verification remains the separate approval-gated cargo check/test flow.
- **Settings**: editor font size (10–22 pt, applied live to open documents), word-wrap toggle, theme (Dark/Light/System with matching editor syntax palettes), a keybindings reference, and persisted ghost-text metrics with reset. Settings persist per user (not per workspace) in the session file.
- **Hosted API provider (BYOK)**: Agent panel provider switch — **Local (Ollama)** stays the default; **Hosted API** speaks the OpenAI-compatible Chat Completions streaming API (base URL + free-text model, e.g. `https://api.openai.com/v1`). The API key is read from the `FORGE_API_KEY` (or `OPENAI_API_KEY`) environment variable at send time and is **never stored by Forge**; with no key set, hosted sends fail with a clear message. Note this mode sends prompts/tool results to the chosen API endpoint — ghost text, embeddings, and the Analyzer summary still use local Ollama.
- **Run Checks / Run Tests**: request approval for manual `cargo check` or `cargo test`
- **Approve & Run / Reject**: resolve a command approval; rejection also returns an explicit agent outcome
- **Reject**: discard a proposed diff without changing the file

The editor supports tabs, normal text selection/editing shortcuts, undo/redo through egui's editor state, and dirty-file indicators. Dirty tabs cannot be closed accidentally; save them first. Quitting with unsaved files opens a Save All / Discard / Cancel confirmation.

## Implemented

- Native three-panel UI rendered with eframe/egui and wgpu
- `.gitignore`-aware file explorer, including folders that are not Git repositories
- `ropey::Rope` text storage with a contiguous egui display cache
- Incremental tree-sitter parsing and syntax highlighting for Rust, Python, JavaScript/JSX, TypeScript/TSX, and JSON
- Editor line-number gutter synchronized to laid-out rows
- JSON-RPC LSP transport with `Content-Length` framing and bounded message sizes
- rust-analyzer lifecycle, negotiated incremental `didChange` with full-sync fallback, save/close notifications, manual restart, and bounded automatic restart after failures
- Versioned diagnostics with pending/stale tracking, a Problems panel, and inline severity underlines/backgrounds
- Quick open, global workspace search, command palette, editor navigation history, and session persistence for workspace/tabs/active file/model settings/panel sizes
- Definition, hover, and completion with UTF-8/UTF-16 position conversion
- Revision-checked semantic responses and completion edits, including additional text edits
- Opt-in FIM ghost-text spike with dedicated completion model settings, 250 ms debounce, inline dimmed rendering, Tab/word acceptance, stale-response rejection, and request/accept/dismiss/stale/latency metrics
- UTF-8 text files up to 2 MiB editable (binary/larger files: read-only preview)
- Minimap with viewport indicator (Settings toggle, persisted)
- Split editor: two panes on the active file (header Split button or Settings), independent cursors/scroll per pane, one shared buffer/dirty/LSP flow; the primary pane keeps gutter, minimap, and ghost text. (Multi-cursor is not supported — egui's `TextEdit` is single-cursor.)
- Collapsible panels: toolbar Explorer/Agent toggles (or ⌘B / ⌘⇧B, or the palette) hide the left/right panels for a full-width editor; visibility persists in the session. Ghost text is off by default and stays off unless enabled in the Agent panel.
- Analyzer trend history: each run rotates the previous report; the Analyzer shows new/fixed/persistent findings vs the last report (stable category+path+title keys).
- MCP client: user-configured MCP servers (Settings → MCP Servers, app-data only, trust-gated) connect to the agent per run; their tools appear namespaced (`mcp_<server>__<tool>`) with bounded, untrusted-marked results. A one-click **REA preset** (`npx rea-agents@7.0.0 mcp`) is included — REA's 274 reverse-engineering tools list and initialize correctly through Forge's client (live-verified).
- Cross-platform CI + update check: GitHub Actions builds/tests on macOS, Linux (GTK/Wayland deps, virtual-display GUI smoke), and Windows; tagged releases publish per-OS assets with checksums, and Setup → Updates compares the newest release tag against the running version (manual download — no silent self-update).
- Debugger (DAP v1): launch-stop-step-continue over lldb-dap/codelldb with gutter-click breakpoints, call-stack frames, variables, and stopped-line highlighting — user-run and trust-gated, like Run configurations. (Verified end-to-end against a fake DAP adapter; real adapters stall at process launch inside this agent sandbox, so live-debugging verification on a normal desktop is still pending.)
- Streaming Ollama chat over NDJSON on a two-thread Tokio runtime
- Local model discovery via Ollama `/api/tags`: agent and ghost-text model dropdowns populated from installed models with size/parameter/quantization labels, a serving-status note (provider, host, model count, or unreachable reason), manual refresh, and automatic refresh after host edits
- First-run Setup wizard: Ollama/rust-analyzer detection with plain-language fixes, in-app model pulls with progress/cancel (recommended models annotated), rust-analyzer install button, and auto-open when prerequisites are missing
- Integrated user-run PTY terminal (toolbar/Cmd-\`/palette) with ANSI stripping, resize, stop/clear, capped output, and persisted panel height; separate from approval-gated agent verification
- User-run Git panel (toolbar/tab/palette): porcelain-v1 status with branch/upstream/ahead-behind, changed-file list, staged/unstaged/untracked diffs, stage/unstage, and commit — fixed argument vectors, sanitized environment, timeouts/output caps, literal pathspecs, and generation-tagged background events; mutating actions pause while an agent task runs and always apply to saved disk state
- Explorer file operations: create file/folder (root or any folder via context menu, nested paths with containment checks), rename file/folder (open clean tabs and LSP identities follow), and confirmed permanent delete (files, symlinks themselves, empty folders only), all refused while affected buffers are dirty
- External-change safety: each document tracks a SHA-256 disk hash captured at load/last save; interactive saves are hash-checked so external edits/deletions surface a Reload / Save As / Overwrite / Keep Editing conflict dialog instead of a silent overwrite
- Autosaved drafts + crash recovery: debounced owner-only drafts for dirty buffers, deleted on save/explicit discard, and offered for explicit per-file Restore/Discard on the next launch (never auto-applied)
- In-file find/replace and go-to-line: char-indexed matching (Unicode-safe, overlapping matches, case-insensitive via lowercase expansion with an owner map), cached per document revision/query, all-match highlighting plus selected current match, Replace/Replace All through recorded buffer edits, and clamped line:column jumps via the existing pending-cursor/navigation flow
- Workspace trust gate: fail-closed restricted mode for untrusted workspaces (no rust-analyzer process, no semantic-index tool), explicit per-workspace trust persisted owner-only with revocation in Setup, and trust re-evaluated on every workspace switch
- User-run configurations: per-workspace saved program/args/env/cwd configs (app-data only, owner-only storage) executed directly under a PTY with a sanitized inherited environment plus config overrides, streamed ANSI-stripped output, resize, stop, and exit-code reporting; shell-style argument quoting in the form, validated env keys, and workspace-contained working directories
- Polyglot language servers (multi-server): every applicable server runs concurrently — rust-analyzer (Cargo.toml), Pyright (pyproject/requirements/setup.py…), typescript-language-server (package.json/tsconfig) — detected by marker files and routed by file extension, with per-server negotiated sync/encoding (recorded per file by the serving actor), per-language `languageId`s, and Setup checks for all three with install hints. The trust gate wraps all of them. TypeScript workspaces need a `typescript` install with `tsserver.js` (5.x — TypeScript 7 dropped it; Forge preflights this and reports it clearly instead of a doomed spawn)
- Minimap: whole-document line strip at the editor's right edge (syntax-sampled colors, cached per revision, viewport indicator), toggleable in Settings
- Settings UI with persisted editor font size/word-wrap/theme (live-applied to open documents, theme-aware syntax palettes) and cross-session ghost-text metrics (requests/shown/accepted/dismissed/stale/latency) feeding the future default-on decision; Settings shows a data-driven recommendation (needs volume + ≥30% acceptance before suggesting default-on — currently not met, so ghost text stays opt-in)
- Bracket matching: the bracket pair at the cursor (or just before it) is highlighted in the editor
- Hosted/BYOK agent provider: OpenAI-compatible SSE streaming with fragmented tool-call assembly, provider-specific tool-call/tool-message wire shapes, and env-resolved credentials (never persisted); all existing review/checkpoint/approval invariants apply unchanged in hosted mode
- Larger/binary files: text files up to 2 MiB open editable; binary or larger files open as read-only previews (lossy first-64 KiB) that can never overwrite the original
- macOS packaging script (`scripts/make_app.sh`) producing a signed `.app` bundle and optional zip; with a Developer ID identity in the keychain it signs with the hardened runtime, and `NOTARIZE=1 NOTARY_PROFILE=<profile> ./scripts/make_app.sh --zip` additionally submits for Apple notarization, staples the ticket, and verifies with `spctl` (local release builds are notarized; CI builds remain ad-hoc)
- Bounded eight-step agent loop with conversation and tool history
- Workspace tools: `list_files`, `read_file`, `search_files`, `search_codebase`, `get_diagnostics`, `request_command`, `propose_edit`, and `propose_batch`
- Local hybrid retrieval index with declaration-aware chunks, content-hash incremental updates, Ollama embeddings, exact-token boosting, and ranked path/line citations
- Deterministic Project Analyzer Wizard with background scan, cited findings, positives/unknowns, secret-filename detection without reading contents, Rust-conversion language/manifest/test/native-asset metrics and advice, a ranked core conversion plan (leaf/tested/right-sized slices first, with blockers and sequence), persisted owner-only reports, and an optional citation-validated model summary (unverified citations are stripped) (see [docs/RUST_CONVERSION.md](docs/RUST_CONVERSION.md))
- Coordinated multi-file batches with duplicate-path checks and up to 32 files
- Validate-first batch acceptance: one stale disk/buffer state blocks every write; later failures attempt reverse-order rollback and report manual-recovery conflicts explicitly
- Local plaintext checkpoints in owner-only storage (0700 directories and 0600 manifests on Unix), with stale-restore protection, reviewable restoration, and explicit deletion
- Correct restoration of newly created files through deletion, and of deleted files through recreation
- Explicit agent task states and generation-scoped events for review, approval, verification, cancellation, and completion
- Constrained Cargo verification with no shell, argument allowlists, canonical directories, sanitized environment, output caps, timeouts, and process-group cancellation
- Separate command approval with exact command/directory display and structured stdout/stderr feedback to the same agent conversation
- Active editor buffer supplied as context, including unsaved edits
- Unified diff viewer with green additions and red removals
- Stale-proposal detection to prevent overwriting changes made after the agent read a file
- Atomic save through a sibling temporary file and rename

## Safety model

The model has **no shell tool and no direct write tool**. It can only stage an edit. Accepting a proposal is the action that authorizes a file write.

The model may request `cargo check` or `cargo test`, but this only stages a command. A separate user approval is required before execution. Only specific Cargo subcommands and flags are allowed; there is no arbitrary command string or shell interpolation. Commands use a sanitized environment, canonical workspace directories, end-to-end wait/output-drain timeouts, UTF-8-safe output caps, and process-group termination on Unix (direct-child termination elsewhere). Cargo can execute build scripts, procedural macros, and project tests, so this is an approval/containment layer—not a security sandbox.

Workspace paths are canonicalized and checked against the opened root, including existing symlinks and the parents of new files. An edit proposal stores the exact base text. If the open buffer or disk content changes before acceptance, Forge rejects the proposal as stale instead of overwriting the newer work. The same protection now covers manual saves: a document remembers the SHA-256 of its on-disk text at load/last save, and ⌘S / Save All refuses to overwrite when the disk file changed or vanished meanwhile, opening a conflict dialog (Reload / Save As / Overwrite / Keep Editing, with a diff). Dirty buffers are also autosaved as owner-only drafts so a crash does not lose typing; drafts are restored only by an explicit click and load as unsaved changes. And merely *opening* a folder executes nothing from it: untrusted workspaces get no rust-analyzer (build scripts/proc macros stay dormant) and no semantic indexing until the user trusts the workspace; trust is explicit, persisted per workspace, and revocable. Run configurations are likewise user-run only (button-clicked, trust-gated, stored in app-data rather than the repo so a clone cannot define them) and never reachable from the agent, whose only execution path remains approval-gated cargo check/test.

An accepted edit is saved immediately. Rejected edits never touch disk. For multi-file batches, disk and any open buffer are independently validated against the staged base before any write and rechecked before each write. If a later write fails, Forge attempts reverse-order rollback; if rollback itself fails, it reports the affected paths for manual recovery. This is best-effort transactional recovery, not a claim of true cross-file atomicity, and a narrow external-writer race remains between the final check and rename/delete.

Successful batches create local plaintext checkpoints in Forge's application-data directory. Restoring a checkpoint first validates that every current file still matches its post-checkpoint content, then opens a new diff for approval. Restore never unconditionally overwrites newer work. Checkpoint deletion requires an explicit button.

## Test

```bash
cargo test
```

The 141 default tests cover rope edits with Unicode, recorded LSP edit replay, incremental parsing across Rust/Python/JavaScript/TypeScript/TSX/JSON grammars, diagnostic inline decorations, deterministic analysis (including secret-content non-reading, owner-only report persistence, unverified-citation stripping, and conversion-slice ranking), diff generation, Ollama stream/tool-call parsing, model-tag parsing, pull-progress formatting, ANSI stripping, Git porcelain parsing/branch headers/path validation and live temporary-repository status/stage/unstage/commit/diff fixtures, explorer create/rename/delete validation (escapes, symlinks, existing targets, symlink-safe delete), hash-checked saves (external edit/deletion conflicts, reload, Save As rebasing), draft round-trips (per-workspace filtering, corruption tolerance, owner-only permissions), in-file find (case-sensitive/insensitive unicode expansion, overlapping matches, wrap/step semantics, one-pass replace-all, go-to-line parsing/clamping), launch fallback (never the filesystem root as a workspace; Finder-style cwd `/` falls back to home, explicit `/` is refused), explorer tree scanning, workspace trust (fail-closed store round-trips, canonical matching, corrupt-store tolerance, owner-only file, LSP never starts untrusted, indexing tool refusal), run configurations (argument quoting/escaping round-trips, env parsing/validation, cwd containment, per-workspace owner-only store), polyglot server detection (all-applicable priority list), per-language routing, TS7 tsserver preflight detection, minimap line model, settings persistence (font size/word wrap/theme/ghost metrics round-trip, theme mapping, wrap width, font-size/dark-palette relayout), bracket matching, read-only save refusal, the 2 MiB read cap, ghost recommendation thresholds, hosted-provider SSE accumulation (fragmented tool calls, error payloads), OpenAI URL/tool-call/tool-message wire shapes, provider session persistence, analyzer trend diffing and previous-report rotation, MCP config store/namespacing/result flattening, update-version comparison, DAP launch/breakpoint argument shapes and adapter resolution/preference, LSP framing/sync negotiation/content changes, UTF-8/UTF-16 positions, diagnostic epochs/versioning, lock ordering, agent diagnostic JSON, task transitions, command policy/lifecycle/descendant reaping, batch validation/rollback, checkpoint permissions/restore, session round trips, fuzzy ranking, completion prompt/sanitization, retrieval chunking/cosine/hybrid ranking, path safety, and `.gitignore` behavior.

Opt-in integration tests validate real external services and constrained command execution:

```bash
cargo test --test lsp_integration -- --ignored
cargo test --test agent_diagnostics -- --ignored
cargo test --test command_integration -- --ignored
cargo test --test agent_verification -- --ignored
cargo test --test agent_batch -- --ignored
cargo test --test completion_integration -- --ignored
cargo test --test retrieval_integration -- --ignored
cargo test --test analyzer_integration -- --ignored
cargo test --test model_catalog -- --ignored
cargo test --test setup_integration -- --ignored
cargo test --test terminal_integration -- --ignored
cargo test --test git_integration -- --ignored
cargo test --test file_operations_integration -- --ignored
cargo test --test run_integration -- --ignored
cargo test --test polyglot_lsp_integration -- --ignored
cargo test --test hosted_provider_integration -- --ignored
cargo test --test mcp_integration -- --ignored
cargo test --test debug_integration -- --ignored
```

These twenty-three tests cover rust-analyzer round trips, Ollama diagnostics, actual Cargo success/failure, timeout/cancellation, model-requested verification feedback, model-proposed multi-file application/checkpoint restoration, a live Ollama ghost-text completion, live hybrid retrieval ranking/index reuse, a live citation-bound analyzer summary, live Ollama model discovery, live setup checks (Ollama models + rust-analyzer version), a live PTY echo, a temporary-repository Git status/stage/unstage/commit round trip, a temporary-workspace file-operations/external-change/draft round trip, a PTY run-configuration echo with exit-code reporting, live Pyright + TypeScript diagnostics round trips in temporary workspaces (skipped gracefully when a server binary is absent), a hosted-API agent tool round trip (skipped gracefully when no API key is in the environment), a mixed Rust+Python workspace running both servers concurrently with diagnostics from each, a fake stdio MCP server list/call round trip, a live REA MCP probe (guarded by `FORGE_TEST_REA_MCP=1`; REA needs Node 22/24/26), and DAP launch/stop/frames/continue against a fake adapter (plus a strict real-adapter test that stalls at process launch in sandboxed environments).

Remaining adoption blockers are tracked in [docs/RELEASE_READINESS.md](docs/RELEASE_READINESS.md).

## Deliberately deferred

These are extension points, not hidden stubs presented as finished features:

- Additional tree-sitter language grammars beyond Rust/Python/JavaScript/TypeScript/TSX/JSON
- Multi-cursor editing (needs a custom editor widget; egui `TextEdit` is single-cursor)
- General shell/terminal access and a true OS-level command sandbox
- Packaged `.app` bundle and automatic updates

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for module boundaries and recommended next milestones.

## License

MIT — see [LICENSE](LICENSE). Contributions are accepted under the same license.
