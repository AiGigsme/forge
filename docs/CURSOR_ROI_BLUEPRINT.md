# Forge vs Cursor: ROI strategy and implementation blueprint

Date: 2026-12-09
Status: implementation plan with Rust LSP (including incremental sync), approved verification, recoverable multi-file batches, review hardening, frequent-editor UX, the FIM spike, evaluated hybrid retrieval, broader grammars, line-number gutter, Analyzer Wizard v1+v2, the Rust-conversion planner, first-run setup/packaging, the integrated terminal, the Git panel, explorer file operations, hash-checked saves, autosaved-draft crash recovery, in-file find/replace + go-to-line, the workspace trust gate, user-run configurations, polyglot language servers v1, the Settings UI with persisted ghost metrics, bracket matching/large-file previews, and the hosted BYOK provider completed on 2026-12-10.

## Implementation update

Implemented and tested: JSON-RPC framing, rust-analyzer lifecycle, full-document sync, versioned/pending diagnostics, Problems navigation, definition, hover, completion, and agent `get_diagnostics`.

Also implemented and tested: minimal `AgentTask` states, generation-scoped agent events, constrained Cargo execution, exact command approval, Run Checks/Run Tests, Accept & Verify, `request_command`, structured real output, and agent resumption. Live tests cover compiler failure, timeout/cancel, and model-requested verification with actual output returned to the model.

Forge 0.4 adds coordinated `propose_batch`, validate-first multi-file acceptance, reverse-order rollback, local plaintext checkpoints, reviewable restore, explicit checkpoint deletion, and correct creation/deletion restoration. Live Ollama testing stages two files without writes, applies them together, and restores them through a checkpoint.

The independent review in [REVIEW_0_4.md](REVIEW_0_4.md) led to a hardening patch: disk+buffer staleness validation, monotonic generations across workspaces, end-to-end command drain deadlines and drop cleanup, serialized review/restore actions, diagnostic server epochs, request-bound semantic responses, one blocking tool action per response, owner-only checkpoints, bounded LSP headers, and best-effort rollback wording/tests.

Forge 0.5 adds Cmd-P quick open, Cmd-Shift-F global search, Cmd-Shift-P command palette, session persistence, editor navigation history, inline diagnostic decorations, and bounded automatic rust-analyzer restart (three attempts with 1s/2s/4s delays).

Forge 0.6 adds incremental LSP synchronization: rope mutations record sequential UTF-8/UTF-16 ranges, the client negotiates the server sync kind, debounced notifications replay edits since the last synced version, and full text remains the fallback for full-sync servers or missing edit records.

Forge 0.7 adds an opt-in FIM ghost-text spike: dedicated completion model configuration, 250 ms debounce, bounded prefix/suffix context, inline dimmed rendering at the editor cursor, Tab and Cmd+→ acceptance, Esc dismissal, stale-response rejection, and shown/accepted/dismissed/stale/latency metrics. It remains off by default until usage metrics justify enabling it.

Forge 0.8 adds evaluated local hybrid retrieval: declaration-aware chunks, content-hash incremental index updates, Ollama embeddings (`FORGE_EMBED_MODEL`, default `nomic-embed-text`), exact-token/phrase boosting, ranked citations, and a live fixture proving a natural-language session-validation query ranks the auth chunk first and reuses the persisted index.

Forge 0.9 completes the subsequent polish milestone: Python, JavaScript/JSX, TypeScript/TSX, and JSON tree-sitter grammars through the same incremental syntax registry as Rust, plus a line-number gutter painted from laid-out galley rows.

Forge 0.10 implements Analyzer Wizard v1 (see [ANALYZER_WIZARD.md](ANALYZER_WIZARD.md) and conversion advice in [RUST_CONVERSION.md](RUST_CONVERSION.md)): a deterministic local first-look report of what's good, what needs fixing, and what's risky — with cited findings, secret-filename detection without reading contents, a Rust-conversion snapshot, and fixes routed through existing review/checkpoint/verification approvals. Forge 0.11 adds v2: persisted owner-only reports loaded per workspace, deterministic conversion advice, and a citation-bound model summary whose unverified citations are stripped and disclosed. Forge 0.12 adds the core conversion planner: ranked first slices (leaf, tested, right-sized), blockers, and a sequenced strangler-fig plan in every report. Forge 0.13 adds local model discovery: Ollama `/api/tags` dropdowns for agent and ghost-text models with size/parameter/quantization labels, a serving-status note (provider/host/count or unreachable reason), manual refresh, and debounced refresh after host edits. Forge 0.14 adds the first-run Setup wizard (prerequisite detection, in-app model pulls, rust-analyzer install) and a signed macOS `.app` packaging script. Forge 0.15 adds the user-run integrated PTY terminal (P0 #2 from RELEASE_READINESS). Forge 0.16 adds the user-run Git panel (P0 #5): branch/upstream/ahead-behind, changed files, staged/unstaged diffs, stage/unstage, and commit via fixed argument vectors with literal pathspecs, sanitized environment, timeouts/output caps, and generation-tagged background events; read-only operations disable fsmonitor/external-diff/pager helpers, commit keeps the user's hooks/signing like terminal Git, and the agent still has no Git tool. Forge 0.17 adds explorer file operations (create/rename/delete with workspace containment, dirty-buffer refusal, empty-folder-only delete), hash-checked interactive saves with a Reload/Save As/Overwrite conflict dialog so external changes are never silently overwritten, and debounced owner-only autosave drafts with explicit next-launch recovery (never auto-applied). Forge 0.18 adds in-file find/replace (Cmd-F/H) and go-to-line (Cmd-G): Unicode-safe char-indexed literal matching with all-match highlighting, selected-match jumps through the pending-selection cursor state, and Replace/Replace All as recorded buffer edits (regex deliberately out of scope). Forge 0.19 adds the workspace trust gate (P0 #6): untrusted workspaces open in restricted mode — no rust-analyzer start (build scripts/proc macros cannot run on open) and no semantic indexing — until the user explicitly trusts the canonical path; trust persists owner-only, is revocable in Setup (immediate LSP stop on revoke), and manual/auto restart cannot bypass it. Forge 0.18.1 fixed the bare-launch path that could open `/` as a workspace (and panic in the file walker). Forge 0.20 adds user-run configurations (P0 #7): per-workspace program/args/env/cwd configs stored in app-data (never in the repo), executed directly under a PTY with streamed output and exit codes, trust-gated, and unreachable from the agent. Forge 0.21 adds polyglot language servers v1 (P0 #8): marker-based single-server selection (rust-analyzer > Pyright > TypeScript) over the generalized client, per-language routing/`languageId`s, Setup detection with install hints, and live diagnostics round-trips for Pyright and TypeScript; mixed-language multi-server support and TS 7 compatibility (no `tsserver.js`) remain future work. Forge 0.22 adds the Settings UI (font size, word-wrap toggle, Dark/Light/System theme with theme-aware editor palettes, keybindings reference) and persists ghost-text metrics across sessions so the default-on decision can use recorded usage. Forge 0.23 adds bracket-pair highlighting, a 2 MiB editable cap with read-only binary/large-file previews, and a metrics-driven ghost-text recommendation (stays opt-in until volume + acceptance qualify). Forge 0.24 adds a hosted/BYOK provider (OpenAI-compatible streaming agent chat, env-only API key, local Ollama default; FIM/embeddings/summary stay local). Forge 0.25 upgrades polyglot LSP to concurrent multi-server (all detected servers in mixed workspaces, path routing, per-file encodings, TS7 preflight) and adds a cached editor minimap with viewport indicator. Forge 0.26 adds split editor panes (two panes on the active file; multi-cursor remains out of reach on egui's single-cursor `TextEdit` without a custom editor widget). Forge 0.27 adds Analyzer trend history (previous-report rotation + stable-key finding diffs) and a generic MCP client for the agent (user-configured stdio servers in app-data, trust-gated, namespaced bounded tools; REA preset included and live-verified listing its 274 tools). Forge 0.28 adds cross-platform CI/release builds (macOS/Linux/Windows) and an in-app update check against the newest GitHub release (manual download; no silent self-update). Forge 0.29 adds notarized macOS builds (Developer ID + stapled tickets, spctl-verified), and 0.30 adds a DAP debugger v1 (deferred-launch sequencing, gutter breakpoints, frames/variables; fake-adapter verified end-to-end, real-adapter launch stalls in sandboxed environments).

## Executive recommendation

**Completed milestones: approved verification, multi-file edit batches, checkpoints, review hardening, frequent-editor UX, incremental LSP sync, the FIM spike, evaluated hybrid retrieval, broader grammars, line-number gutter, Analyzer Wizard v1+v2, and the Rust-conversion planner. The next decision is whether ghost-text metrics justify default-on.**

### What changed after LSP

The previous plan bundled command verification, multi-file edit batches, and checkpoints into one milestone. Unbundle them. Verification is smaller and immediately tells the user whether an accepted edit works. Multi-file transactions without verification would scale unverified changes too early.

Build this order:

1. **Completed: semantic Rust editing** with rust-analyzer and agent diagnostics.
2. **Completed: approved verification**: minimal `AgentTask`, a constrained command runner, an approval UI, `request_command`, and **Accept & Verify** for Rust edits.
3. **Completed: recoverable scale**: multi-file edit batches, checkpoints, and reviewable restoration.
4. **Completed: frequent-editor UX**: quick open, global search, command palette, session persistence, navigation history, inline diagnostics, and bounded LSP auto-restart.
5. **Completed: incremental LSP sync** with negotiated full-sync fallback.
6. **Completed: measured ghost-text spike** with a dedicated completion model path and acceptance/latency metrics; remains opt-in.
7. **Completed: evaluated hybrid retrieval** with exact-token boosting and local embeddings.
8. **Completed: broader grammars and line-number gutter.**
9. **Completed: Analyzer Wizard v1 (deterministic) and v2 (persisted reports + citation-validated model summary + conversion advice).**
10. **Next: usage-driven polish**, starting with the ghost-text default-on decision from metrics.
6. **Last: evaluated hybrid retrieval** when exact search and LSP symbols fail a baseline evaluation.

Do **not** start with autonomous shell access, cloud agents, a VS Code extension compatibility layer, multi-agent orchestration, cross-file next-action prediction, or a broad plugin marketplace.

## Product position

Forge should not try to beat Cursor by reproducing every Cursor feature. It should become the best **local-first, transparent, review-first AI code editor**, initially excellent for Rust and then expandable through standard LSP and tree-sitter protocols.

Forge's differentiation:

- Local Ollama inference and a future fully local index
- A small, auditable Rust codebase
- Mandatory review before model-originated writes
- Base-text validation and atomic single-file saves already implemented
- No ambient shell access or arbitrary network-capable agent tools
- Native UI without an Electron compatibility burden

Cursor remains ahead in model quality and infrastructure, language tooling, editor depth, extensions, remote development, and mature agent workflows. Forge should use open protocols and deterministic tooling to close the daily-driver gaps without copying Cursor's cloud control plane.

## Current comparison

| Capability | Cursor | Forge today | Practical consequence |
|---|---|---|---|
| Core editor | Mature VS Code-based editing, splits, multi-cursor, navigation, debugging, and extensions | Native egui tabs/rope editing, quick open, global search, palette, session restore, history, line-number gutter | Credible local Rust editor; splits/multi-cursor/debugger/extensions still missing |
| Syntax | Broad language support | Incremental tree-sitter highlighting for Rust, Python, JavaScript/JSX, TypeScript/TSX, JSON | Good breadth for highlighting; semantics only for Rust |
| Semantic intelligence | Established language tooling and navigation | rust-analyzer / Pyright / TypeScript diagnostics, definition, hover, completion (concurrent multi-server), incremental sync, Problems panel, inline diagnostics | Semantic tooling across Rust/Python/TS including mixed workspaces |
| AI completion | Custom low-latency Tab model, multi-line edits, recent-edit/linter context, jumps and cross-file predictions | Opt-in generic Ollama FIM spike with Tab/word acceptance and metrics | Useful spike, not next-action parity; quality depends on local model |
| Agent tools | Mature search, read/edit, terminal, web, MCP, rules, and related workflows | Bounded local loop with search, hybrid retrieval, diagnostics, propose/batch, checkpoints, approved Cargo verification | Strong review-first Rust loop; no general terminal/web/MCP/cloud |
| Codebase context | Exact and agentic/semantic search, indexing, broad context workflows | Local hash-incremental embedding index with exact boosting and citations | Evaluated on a small fixture; large-repo performance unproven |
| Edit review | Diffs, checkpoints, permissions, and mature agent editing workflows | Mandatory diffs, stale-base rejection, validate-first batches, best-effort rollback, owner-only checkpoints | Conservative and auditable; no Git-backed history |
| Test/fix loop | Terminal and agent verification workflows | Approval-gated `cargo check`/`cargo test` with real output returned to the agent | Closed loop for Rust; other ecosystems unsupported |
| Git recovery | Source-control and checkpoint workflows | Local checkpoints with reviewable restore, plus a Git panel with status/branch, changed files, diffs, stage/unstage, and commit (no push/pull/branch switching/PR) | Daily Git basics are covered natively; remote workflows still use the terminal |
| Models | Managed model catalog and custom inference | Local Ollama, one configured chat model | Local privacy is strong; model choice and completion latency are constrained |
| Privacy | Multiple privacy/security controls; many workflows involve hosted infrastructure | Local inference and workspace-confined tools | Preserve fully local operation as a first-class feature |
| Extensibility | VS Code extensions, MCP, rules, plugins, hooks | No extension API | Use LSP/MCP selectively; do not recreate the VS Code ecosystem |
| Remote/cloud | Remote development, cloud and parallel agents, worktrees, multi-workspace agent UI | Single local workspace | Defer; these do not improve the basic edit-verify loop |
| Distribution | Established application and update channels | Manual Apple Silicon release binary | Package and sign only after the core workflow stabilizes |

## ROI ranking

Scores are relative product judgment for Forge's current state, not claims of measured engineering cost.

| Rank | Investment | Value | Cost/risk | Updated ROI rationale |
|---|---|---|---|---|
| 1 | Completed: approved cargo check/test + agent feedback | Very high | Medium | Smallest change that closes edit → verify → fix; builds directly on new LSP diagnostics |
| 2 | Completed: multi-file edit batches + checkpoints | Very high | Medium/high | Removes multi-file friction and recovery risk, but is more valuable once every accepted batch can be verified |
| 3 | Quick open, global search, palette, persistence | High | Low/medium | Frequent, low-risk daily-editor improvements; suitable as a parallel fast track |
| 4 | LSP hardening and inline diagnostics | High | Medium | Improves reliability and visibility, but full sync and manual restart already provide a working baseline |
| 5 | Basic FIM ghost text | High | Medium plus model-latency risk | High-frequency value, but model quality and latency can erase the benefit; measure after the edit/verify loop is trustworthy |
| 6 | Hybrid retrieval with local embeddings | Medium/high on large repos | Medium/high | Defer until exact search + LSP symbols fail a measured baseline, especially below 1,000 files |
| 7 | Hosted provider abstraction | Medium | Low/medium | Useful for model comparisons, not a prerequisite for the core local workflow |
| 8 | MCP support | Medium | Medium/security review | Adds capability and prompt-injection surface before the existing tool lifecycle is mature |
| 9 | Cloud/parallel agents, worktrees, plugins, cross-file Tab jumps | Uncertain | Very high | Poor near-term ROI and substantial ongoing maintenance |

## Target workflow

The first strategically complete release should support this loop:

```text
Open Rust workspace
  → diagnostics and navigation work without AI
  → ask agent to make a change
  → agent reads symbols/files and current diagnostics
  → review a multi-file proposal
  → accept into a recoverable checkpointed transaction
  → approve cargo check / cargo test
  → agent receives diagnostics and test output
  → agent proposes a follow-up fix if needed
  → user reviews and accepts
```

That is a more valuable milestone than adding semantic vectors to an agent that still cannot compile its changes.

## Phase 0: make the agent state explicit

**Effort:** 2–4 days

The current `busy` flag, conversation vector, proposal list, and cancellation flag will become difficult to reason about when review, command approval, and verification can interleave.

Add a task state machine:

```rust
enum AgentTaskState {
    Idle,
    Running,
    AwaitingEditReview,
    AwaitingCommandApproval,
    Verifying,
    Completed,
    Failed,
    Cancelled,
}

struct AgentTask {
    id: u64,
    state: AgentTaskState,
    conversation: Vec<serde_json::Value>,
    pending_edits: Vec<EditProposal>,
    pending_command: Option<CommandRequest>,
    checkpoint_id: Option<String>,
    step: usize,
}
```

Requirements:

- UI sends commands to the task; worker sends events back. Do not let the worker mutate documents.
- Each event carries task and generation IDs so late events from cancelled tasks are ignored.
- Accept/reject and command approval are explicit state transitions.
- Keep the existing invariant that model code never writes directly.
- Add deterministic state-transition tests before command execution.
- Keep this as a minimal task-state refactor, not a rewrite of the working agent or LSP client.

Suggested modules: `src/task.rs`, with agent protocol code remaining in `src/agent.rs`.

**Exit gate:** every current chat/edit flow passes with the new state machine, including cancellation and stale proposals.

## Phase 1: Rust LSP vertical slice

**Effort:** 7–12 days for a robust first slice

### 1.1 Process and JSON-RPC client

Add:

- `src/lsp/mod.rs`: `LspManager`, server registry, lifecycle, restarts
- `src/lsp/client.rs`: one JSON-RPC stdio client per server
- `src/lsp/sync.rs`: URI, version, position, and change conversion
- `src/diagnostics.rs`: versioned diagnostic store and agent-facing summaries

Dependencies:

- `lsp-types` for protocol types
- Tokio `process`, `io-util`, `sync`, `macros`, and `time` features
- `url` if URI handling is not taken directly through `lsp-types`
- `thiserror` for typed protocol/lifecycle errors if useful

`tower-lsp` is primarily useful for implementing servers; it is not required for this client. Use `lsp-types` plus `tokio::process::Command` and explicit `Content-Length` framing.

`LspManager` responsibilities:

- Start `rust-analyzer` only for a Rust workspace and keep it stopped otherwise
- Send `initialize` with workspace root and editor capabilities, then `initialized`
- Route responses by request ID and notifications by method
- Support `$/cancelRequest`, `shutdown`, and `exit`
- Capture stderr into a bounded log buffer and expose failures in the UI
- Restart with bounded exponential backoff; never restart in a tight loop
- Kill lingering processes on workspace switch and application exit

### 1.2 Document synchronization

Extend `Document` with:

```rust
struct DocumentIdentity {
    uri: lsp_types::Url,
    language_id: String,
    lsp_version: i64,
}
```

Implement `textDocument/didOpen`, `didChange`, `didSave`, and `didClose`.

For the first slice, negotiate `TextDocumentSyncKind::FULL` and debounce `didChange` by 50–75 ms. This is simpler and acceptable under the current 512 KiB file cap. Add incremental sync after correctness tests are in place.

Do not reuse tree-sitter's byte columns as LSP columns. LSP commonly uses UTF-16 code units, while tree-sitter columns are bytes. Negotiate UTF-8 when supported; otherwise use Ropey's UTF-16 conversions. Centralize all mapping in `lsp/sync.rs`.

When incremental sync is added, create one edit batch and fan it out to tree-sitter and LSP rather than consuming the edit log in one subsystem.

### 1.3 Diagnostics and navigation

First UI features:

1. `textDocument/publishDiagnostics` stored by canonical path and document version
2. Problems panel with severity, path, line, column, and message
3. Click a problem to open the location
4. Inline diagnostic markers and hover details
5. `textDocument/definition` with a navigation history stack
6. `textDocument/hover`
7. `textDocument/completion` with insertion through LSP text edits

Completion must apply either the server's text edit or a correctly mapped insert range; do not assume every item is plain text.

Mark diagnostics as stale while the document has a newer version than the published result. Never silently present stale diagnostics as the result of the latest edit.

### 1.4 Agent diagnostics tool

Add one read-only tool:

```json
{
  "name": "get_diagnostics",
  "arguments": {
    "path": "optional/workspace/relative/path.rs",
    "severity": "error",
    "max_results": 50
  }
}
```

Return bounded, structured results with path, range, severity, source, and message. The agent should be able to request diagnostics after an accepted edit without receiving the entire LSP transcript.

If synchronization is still pending, either wait for a bounded quiet period or report `pending: true`; never fabricate fresh diagnostics.

### LSP tests

- Fragmented and coalesced `Content-Length` frames
- Out-of-order request responses and unknown IDs
- Server crash, failed startup, shutdown timeout, and bounded restart
- Unicode before the cursor: emoji, combining characters, and non-ASCII identifiers
- Full and incremental document-sync equivalence
- Stale diagnostic versions
- Temporary Rust crate: introduce an error, observe a diagnostic, fix it, observe removal
- Definition and completion edits at non-ASCII positions

**Release gate:** Rust editing remains useful with Ollama stopped; no agent dependency is required for diagnostics or navigation.

## Phase 2: verified, recoverable agent changes

**Effort:** 7–12 days

### 2.1 Approved verification first

Ship a thin vertical slice before edit batches:

1. Implement and test a constrained `CommandRunner`.
2. Add an approval view showing exact program, arguments, working directory, purpose, timeout, and side-effect warning.
3. Add **Run Checks** and **Accept & Verify** to validate the runner against the current workspace.
4. Add the agent's `request_command` tool and resume the same task with stdout/stderr, exit status, truncation, and timeout results.
5. On failure, let the agent use that output plus `get_diagnostics` to propose a focused follow-up edit.

**Accept & Verify** applies the reviewed edit, asks for approval of a concrete verification command, runs it, and returns the result to the agent. It does not bypass command approval or imply that tests are sandboxed.

Add `src/command.rs` with:

```rust
struct CommandRequest {
    program: String,
    args: Vec<String>,
    cwd: PathBuf,
    reason: String,
}

struct CommandPolicy {
    allowed_programs: BTreeSet<String>,
    timeout: Duration,
    max_output_bytes: usize,
}
```

Initial policy: `cargo check` and `cargo test` only, with fixed subcommand validation and workspace-contained working directories. Handle read-only `git status` and `git diff` internally rather than exposing general Git execution to the model.

Security requirements:

- No shell and no command-string interpolation
- Structured `program + args` only
- Canonical workspace-contained working directory
- Per-command user approval by default
- Sanitized environment and explicit executable paths or a trusted resolver
- Timeout, output cap, cancellation, and process-group termination
- Treat tests/builds as side-effecting: they can run build scripts and project code
- Do not label this a security sandbox; it is an approval and containment layer

The agent calls `request_command`, then the task enters `AwaitingCommandApproval`. Output returns to the same task after approval and execution. Rejection is also returned as an explicit outcome.

### 2.2 Multi-file edit batches

Introduce `EditBatch`:

```rust
struct EditBatch {
    task_id: u64,
    proposals: Vec<EditProposal>,
}
```

Accept-all behavior:

1. Validate every proposal against its open buffer or disk base before writing anything.
2. Reject the entire batch if any proposal is stale.
3. Create temporary output and recovery copies.
4. Apply writes and roll back earlier writes if a later write fails.
5. Refresh all affected open documents and diagnostics.

This is **transactional with rollback**, not a claim of true cross-file atomicity.

Retain per-file review as well as Accept All / Reject All.

### 2.3 Checkpoints

Create a checkpoint before the first accepted edit in a task:

- Store base content, canonical workspace identity, relative paths, timestamp, and task ID
- Keep checkpoints in Forge's application-data directory, not inside the indexed workspace
- Encrypt or clearly document local storage semantics before indexing sensitive projects
- Bound storage with a size cap and explicit cleanup controls
- Restoring a checkpoint creates a reviewable diff and requires approval; it is not an unconditional overwrite

Add read-only Git status/diff support before implementing complex Git operations. Use fixed argument vectors and never construct shell command strings.

### Verification tests

- Shell metacharacters in file names remain literal arguments
- Absolute/`..` cwd escape attempts fail
- Disallowed programs and subcommands fail before spawn
- Timeout kills the whole process group
- Output truncation is valid UTF-8
- One stale file blocks an entire edit batch
- A simulated mid-batch write failure restores earlier files
- Command rejection and cancellation resume the task in the correct state

**Release gate 0.3a:** a single-file accepted edit can be verified with approved `cargo check`/`cargo test`; the agent receives the result and can propose a correction.

**Release gate 0.3b:** the agent can make a multi-file Rust change, verify it through the same path, and leave a recoverable checkpoint.

## Phase 3: frequent-editor UX and basic ghost text

**Effort:** UX 3–5 days; completion 4–7 days plus model evaluation

### 3.1 Low-risk UX wins

Implement before or alongside completion:

- Command palette
- `Cmd-P` quick open using the existing ignored-file walker
- `Cmd-Shift-F` global search with result navigation
- Session persistence for workspace, open tabs, active file, panel sizes, and model settings
- Line numbers and current-line highlight
- Additional tree-sitter grammars through a language registry

These features have no model-quality risk and improve every editing session.

### 3.2 Dedicated completion service

Do not use the agent loop or default to the 30B chat model for keystroke completion.

Add `src/completion.rs` with:

```rust
struct CompletionRequest {
    uri: Url,
    revision: u64,
    prefix: String,
    suffix: String,
    nearby_diagnostics: Vec<Diagnostic>,
}

struct CompletionSuggestion {
    revision: u64,
    text: String,
}
```

Behavior:

- Separate `FORGE_COMPLETION_MODEL` and provider template
- Model-specific FIM format through Ollama's generation API
- 150–250 ms debounce, small output cap, low temperature, and bounded prefix/suffix context
- Cancel obsolete requests; discard responses whose document revision or cursor no longer matches
- Gray ghost text, Tab to accept, Escape/continued typing to dismiss
- Word-at-a-time acceptance only after whole-suggestion acceptance is correct
- LSP diagnostics and recent-edit context after the basic path is measured
- No cross-file jumps or multi-file predictions in this milestone

Measure locally without logging source contents:

- Time to first visible token and complete suggestion
- Suggestions shown, accepted, dismissed, and stale-discarded
- Accepted characters and post-accept edit rate

Initial performance targets should be set from measurements on the development machine. As a reference point, Cursor reported a 260 ms p50 server latency for its custom Fusion model in January 2025; a generic local chat model should not be expected to match that automatically.

**Release gate:** completion can be disabled instantly, stale text is never inserted, and measured latency/acceptance justify keeping it enabled by default.

## Phase 4: hybrid codebase retrieval, gated by evaluation

**Effort:** 7–12 days including evaluation

### 4.1 Establish a baseline first

Create 30–50 tasks on representative repositories with known relevant files:

- “Where is authentication validated?”
- “Which types are involved in saving an accepted proposal?”
- “Change this behavior and identify affected tests”

Measure the existing `list_files`/`read_file`/`search_files` agent and the new LSP symbol capabilities. Record retrieval recall, agent iterations, tokens, accepted-edit corrections, and test outcomes.

Add `workspace/symbol` and references where supported before assuming embeddings are necessary.

### 4.2 Local incremental index

If the baseline shows meaningful retrieval failures:

- Tree-sitter chunking by function, impl, struct, module, and equivalent nodes
- Content hashes for files and chunks so unchanged embeddings are reused
- A `notify`-based watcher with debounce and deletion handling
- Local embeddings through Ollama; `nomic-embed-text` is already available on the development machine
- Local SQLite + sqlite-vec storage in Forge's application-data directory
- Workspace identity based on canonical path plus a stable repository identifier where available
- Open-buffer freshness checks; re-read cited source before sending it to the model

Add `search_codebase` as a separate tool rather than silently replacing literal search. Combine exact and vector results with reciprocal rank fusion, return path/line citations, and cap the context budget.

### 4.3 Evaluation gate

Ship semantic search by default only if it beats the exact-search/LSP baseline on the evaluation set. Otherwise keep it optional and improve chunking/ranking rather than adding more infrastructure.

Cursor reported that semantic search improved answer accuracy by 12.5% on average and had stronger code-retention effects on codebases with more than 1,000 files. That supports evaluating RAG for large repos; it does not prove that every Forge project benefits.

## Cross-cutting engineering requirements

### Privacy

- Keep indexing, embeddings, and metrics local
- Do not log source text, prompts, or keystrokes by default
- Show which files/context are sent in each model request
- Add `.forgeignore` or equivalent for secrets and generated artifacts before RAG
- Treat MCP/web tools as new exfiltration surfaces requiring separate approval design

### Performance

- UI input handling should remain below a 16 ms frame budget
- Never parse, embed, or run LSP requests on the UI thread
- Use generation IDs for every asynchronous document-derived result
- Benchmark before removing the current file-size cap
- Avoid performance claims against Cursor until equivalent workloads are measured

### Reliability

- No stale diagnostic, completion, proposal, or command result may mutate current state
- Preserve UTF-8 and document-version correctness across every subsystem
- Crash recovery must not automatically apply pending agent edits
- Keep model tools independent from UI actions so they can be tested without egui

## Suggested release sequence

| Release | Contents | User-visible outcome |
|---|---|---|
| 0.1 released | Rope editor, tree-sitter, Ollama tools, single-file diff approval | Working local agent MVP |
| 0.2 current | LSP diagnostics/navigation/completion, Problems panel, diagnostics tool | Credible Rust editor with smarter agent context |
| 0.3 current | Minimal task states, approved cargo check/test, Accept & Verify, agent feedback | Agent can verify a single-file edit and propose a correction |
| 0.4 current | Multi-file edit batches, checkpoints, reviewable restoration, review hardening | Larger changes are reviewable, verifiable, and recoverable |
| 0.5 current | Quick open/search/palette, persistence, navigation history, inline diagnostics, bounded LSP auto-restart | Faster daily manual editing |
| 0.6 current | Incremental LSP sync with full-sync fallback | Faster, lower-traffic Rust synchronization |
| 0.7 current | Dedicated FIM ghost-text spike with metrics (opt-in) | Measured AI-assisted editing |
| 0.8 current | Evaluated hybrid exact/embedding search with local incremental index | Better large-codebase context |
| 0.9 current | Python/JavaScript/TypeScript/TSX/JSON grammars and line-number gutter | Broader daily-driver usability |
| 0.10 released | Project Analyzer Wizard v1 (deterministic first-look report + Rust-conversion snapshot) | Immediate local trust/onboarding for unfamiliar repos |
| 0.11 released | Analyzer v2: persisted reports, conversion advice, citation-validated model summary | Durable, explainable first-look reports |
| 0.12 released | Core Rust-conversion planner (ranked slices, blockers, sequence) | Actionable migration starting points |
| 0.13 released | Ollama model discovery dropdowns + serving-status note | Choose from actually-installed local models |
| 0.14 released | First-run Setup wizard + model pull + signed `.app` packaging | Installable first-run experience |
| 0.15 current | Integrated user-run PTY terminal | Daily shell workflows without leaving Forge |
| 0.16 current | User-run Git panel (status/diff/stage/unstage/commit/branch) | Native Git basics without opening a shell |
| 0.17 current | File operations + hash-checked saves + autosaved drafts/crash recovery | Explorer-complete editing that cannot silently overwrite external work or lose typing to a crash |
| 0.18 current | In-file find/replace (Cmd-F/H) + go-to-line (Cmd-G) | Table-stakes in-file navigation and editing, Unicode-safe |
| 0.19 current | Workspace trust gate (restricted mode until trusted) | Opening a repo no longer executes its build scripts/proc macros by default |
| 0.20 current | User-run configurations (program/args/env/cwd per workspace, PTY output) | Running the app without leaving Forge — still no agent shell |
| 0.21 current | Polyglot LSP v1 (Pyright + TypeScript single-server selection) | Python/TS diagnostics and navigation, not just highlighting |
| 0.22 current | Settings UI (font/wrap/theme/keybindings) + persisted ghost metrics | Editor comfort controls and data for the ghost-text decision |
| 0.23 current | Bracket matching + 2 MiB/binary-preview handling + ghost recommendation | Daily-editor polish without ever overwriting originals |
| 0.24 current | Hosted/BYOK provider (OpenAI-compatible agent chat, env key) | Forge usable without a capable local GPU; local stays default |
| 0.25 current | Multi-server LSP (concurrent) + minimap | Mixed-language workspaces get every detected server; whole-file orientation at a glance |
| 0.26 current | Split editor panes | Two views of one file side by side |
| 0.27–0.28 current | Analyzer trends + MCP client; CI builds + update check | Wrap-up: evidence over time, external tools, everywhere Forge runs |

## Immediate implementation tickets

The LSP, verification, recoverable batch, hardening, frequent-editor UX, incremental sync, FIM spike, hybrid retrieval, broader grammars, gutter, Analyzer v1+v2, conversion-planner, first-run/packaging, terminal, Git-panel, file-operations/external-change/draft-safety, find/replace/go-to-line, workspace-trust, run-configuration, polyglot-LSP-v1, and Settings tickets are complete — **all P0 items in RELEASE_READINESS are now addressed**. Continue with:

1. Ghost-text default-on decision from persisted metrics once volume qualifies (Settings shows the recommendation live).
2. Multi-cursor would need a custom editor widget (egui `TextEdit` is single-cursor); split panes shipped in 0.26.

The next recommended build is the **ghost-text default-on decision** once persisted metrics qualify. Session continuity: see [SESSION_HANDOFF.md](SESSION_HANDOFF.md).

_(P1 wrap-up through 0.30: settings, BYOK, minimap, brackets, large/binary previews, multi-server LSP, split panes, panel toggles, trend history, MCP client, CI/releases/update-check, notarization, debugger v1 — remaining are multi-cursor (custom widget), TS 7 (upstream), cross-file Tab (research), and data-gated ghost/BYOK live verification.)_

## Sources

Cursor feature comparisons were checked against official material on 2026-12-09:

- [Tab overview](https://cursor.com/docs/tab/overview)
- [Cursor's Tab model and latency discussion](https://cursor.com/blog/tab-update)
- [Agent search](https://cursor.com/docs/agent/tools/search)
- [Agent security and approval model](https://cursor.com/docs/agent/security)
- [Agents Window, parallel/cloud/worktree workflows](https://cursor.com/docs/agent/agents-window)
- [Semantic-search evaluation](https://cursor.com/blog/semsearch)
- [Secure and incremental indexing architecture](https://cursor.com/blog/secure-codebase-indexing)
- [Cursor IDE release notes](https://cursor.com/docs/release-notes/ide)

These sources describe Cursor's product, not independent benchmarks of Forge. Forge recommendations above are based on the current code and expected implementation leverage.
