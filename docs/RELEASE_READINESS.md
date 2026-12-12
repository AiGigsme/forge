# Release readiness — what would make others toss Forge?

Date: 2026-12-10 (Forge 0.25.0; P0 items 1–2 addressed by 0.14/0.15, Git basics by 0.16, file ops/external-change safety by 0.17, find/replace by 0.18, workspace trust by 0.19, run configurations by 0.20, polyglot LSP by 0.21/0.25; launch fix in 0.18.1)

## Verdict

Forge is **dogfoodable today** for a solo Rust developer who already has Ollama and rust-analyzer installed. It is **not yet recommendable to others as a Cursor replacement** — not because the core loop is weak, but because several daily-driver basics outside the agent loop are missing. People rarely quit an editor over one missing AI feature; they quit over friction and trust gaps in minute one and every day after.

The 90-second test: on a fresh machine, install the app → open a Rust repo → Analyze → edit → agent fix → run tests. Every step that needs a terminal, a wiki page, or blind trust is a P0 below.

## P0 — toss-out risks (fix before recommending to others)

### 1. First-run and install friction

Today: manual binary + separately install Ollama and rust-analyzer; default chat model is an 18 GB download; model dropdown lists only what's already installed.

Needed:

- Signed `.app`/DMG (and later Windows/Linux builds) with automatic updates path
- Setup wizard: detect Ollama and rust-analyzer, show plain-language fixes
- **Pull models from the UI** (progress + cancel), recommend a small default (e.g. `qwen3:8b`) instead of silently requiring a huge model
- “Copy diagnostics” support bundle (versions + Analyzer report, secrets excluded)

### 2. No integrated terminal — ✅ implemented in 0.15.0

A user-run PTY terminal panel (toolbar / Cmd-\` / palette) now runs the user's shell in the workspace with resize, stop/clear, capped output, and persisted height. The agent still gets **no** shell tool; this remains a human tool, separate from command approval.

### 3. File operations and external-change safety — ✅ implemented in 0.17.0

Implemented:

- **Explorer file operations**: New File / New Folder (header buttons or right-click any folder, including nested paths), Rename (open clean tabs and their LSP documents follow), and Delete with confirmation. Paths are validated inside the workspace (nearest-existing-ancestor canonicalization, no `..`/absolute targets, existing targets never overwritten, symlink parents that escape are refused). Rename/delete are refused while an affected buffer is dirty. Delete is permanent (no Trash) and folders can only be deleted when empty — recursive delete stays a terminal job.
- **Save-time external-change check**: every document tracks the SHA-256 of its on-disk text at load/last save. Interactive saves (⌘S, Save All) are hash-checked; an external edit, deletion, or unexpected creation opens a conflict dialog with a disk-vs-buffer diff and explicit Reload from Disk / Save Buffer As… / Overwrite Disk / Keep Editing choices. Nothing is silently overwritten. Batch acceptance keeps its own stricter base-text validation and rebases the hash on success.
- **Autosaved drafts + crash recovery**: dirty buffers debounce-save to owner-only (`0700`/`0600`) draft records. Saving, batch-accepting, reloading, explicit Discard & Quit, or closing a clean tab deletes the draft. On the next launch, drafts that differ from disk are listed for explicit per-file Restore (loads as unsaved changes) or Discard — never auto-applied, and a draft for a file deleted meanwhile recreates it only on an explicit Restore click.

This was a trust issue, not a feature nicety: one silent overwrite ends adoption. Remaining related gaps are tracked as P1 (e.g. proactive "file changed on disk" notices before save; save-time check covers the destructive case).

### 4. In-file find/replace and go-to-line — ✅ implemented in 0.18.0

Cmd-F opens the find bar (seeded from the current selection when there is one), Cmd-H adds Replace/Replace All, and Cmd-G opens go-to-line (`12` or `12:5`, clamped, recorded in navigation history). Matching is char-indexed and Unicode-safe (case-insensitive matching handles lowercase expansions correctly), reports overlapping occurrences, wraps around, highlights all matches with the current one selected, and caches results per document revision. Replacements are ordinary recorded buffer edits — dirty/LSP/draft/save-conflict flows all apply unchanged; nothing reaches disk until save. Regex find is deliberately not included (literal search, like the rest of Forge).

### 5. Git basics — ✅ implemented in 0.16.0 (status/diff/stage/commit/branch)

Checkpoints are Forge-local snapshots, not history. The native Git panel now provides: current branch with upstream and ahead/behind counts, a changed-files list with staged/unstaged porcelain codes, per-file diffs (unstaged/staged toggle; untracked files preview as all-added), per-file and bulk Stage/Unstage, and commit of staged changes with a message. It is a **user-run** tool like the terminal — the agent has no Git tool.

Safety shape: fixed argument vectors only (no shell), literal pathspecs (`:(literal)`), path/message validation, sanitized environment, per-operation timeouts with capped output, and generation-tagged background events. **Read-only** status/diff run with `--no-optional-locks`, `-c core.fsmonitor=false`, `--no-ext-diff --no-textconv`, and no pager, so looking at an untrusted repo cannot execute repo-configured fsmonitor/diff helpers. **Commit** deliberately keeps your normal Git configuration — it runs this repo's hooks and signing exactly like `git commit` in the terminal (the panel says so). Mutations apply to saved disk state (unsaved buffers must be saved first) and pause while an agent task runs.

Not yet in the panel: push/pull/fetch, branch switching/creation, stash, blame/log views. Use the integrated terminal for those today. The panel also does not solve workspace trust (P0 #6): it is lazy (only runs when the Git view opens) and its read-only mode avoids configured helpers, but opening the panel on an untrusted repo still runs `git status` itself.

### 6. Workspace trust gate — ✅ implemented in 0.19.0

Opening a workspace now starts in **restricted mode** unless that exact canonical path was previously trusted: no rust-analyzer process is started (so no build scripts/proc macros run on open; manual and automatic restart are refused too), and the agent's semantic-indexing tool (`search_codebase`) returns a structured “restricted” response instead of building an embedding index. A “Trust this workspace?” prompt explains the trade-off; **Setup → Workspace Trust** shows the current status, grants/revokes trust for the current workspace, and lists all trusted workspaces with per-entry revoke (revoking the current workspace stops the LSP and clears diagnostics immediately). The status bar carries a Restricted indicator that reopens the prompt. Trust persists in an owner-only `trust.json` and is fail-closed (missing/corrupt store = trust nothing).

Still available pre-trust, by design: editor, explorer/file operations, exact search, find/replace, drafts, the deterministic Analyzer (reads files only; secret contents stay unread), the user-run terminal, and the Git panel (user-clicked; its read-only mode already disables fsmonitor/external-diff helpers, and commit hooks are disclosed). Remaining trust-adjacent gap: there is no per-folder granularity inside a trusted workspace, and `.forge-trust` style repo-local hints are not honored — trust is a deliberate, per-machine decision.

### 7. Run configurations beyond check/test — ✅ implemented in 0.20.0

The Run panel manages named, per-workspace configurations (program + arguments + environment + working directory) with Cargo/Python/Node presets, and executes them directly under a PTY (no shell): streamed ANSI-stripped output, resize, Stop, and exit-code reporting. Argument entry supports shell-style quoting; env is `KEY=value` lines with validated names; the working directory must resolve inside the workspace. Configs live in app-data (owner-only), never in the repo, so cloning a project cannot define what Forge runs. Running is **user-run and trust-gated** (untrusted workspaces cannot launch configurations), and remains fully separate from agent verification — the agent still has no shell and `request_command` still only stages approval-gated `cargo check`/`cargo test`. A full debugger remains P1.

### 8. Polyglot language servers — ✅ implemented in 0.21.0 (v1: single server per workspace)

The existing LSP client is generalized beyond rust-analyzer: workspaces select **rust-analyzer** (`Cargo.toml`), **Pyright** (`pyproject.toml`/`requirements.txt`/`setup.py`/…), or **typescript-language-server** (`package.json`/`tsconfig.json`) by marker files, in that priority. Diagnostics, definition, hover, and completion flow through the same framed client with negotiated sync/encoding and correct per-language `languageId`s; the editor's semantic buttons appear for whichever files the running server serves; Setup checks all three servers and shows install hints (including the workspace `typescript` devDependency requirement). The trust gate wraps whichever server would start. JSON remains syntax-only.

Honest v1 limits: **one server per workspace** (a mixed Rust+Python repo gets rust-analyzer only — a multi-server manager is future work), and **TypeScript 7 workspaces currently fail initialize** because TS 7 dropped `tsserver.js` (use `typescript@5` in the workspace until typescript-language-server supports TS 7; the failure surfaces clearly in Problems). Both limits were found by live round-trip tests (Pyright + TypeScript diagnostics publish/clear verified, 0.21).

## P1 — needed for daily comfort

- Split panes ✅ 0.26 (two panes on the active file, independent cursor/scroll); multi-cursor — not feasible on egui `TextEdit` (single cursor), needs a custom editor widget
- Settings UI: font size, theme, keybindings reference, word-wrap toggle — ✅ 0.22 (persisted; theme-aware palettes; ghost metrics now persist too)
- Hosted/BYOK provider option for users without a capable GPU (keeps local as default) — ✅ 0.24 (OpenAI-compatible agent chat; key from `FORGE_API_KEY` env, never persisted; FIM/embeddings/summary stay local)
- Minimap ✅ 0.25 (cached line strip + viewport indicator); bracket matching ✅ 0.23, larger/binary handling ✅ 0.23 (2 MiB editable cap + read-only previews)
- Multi-server LSP ✅ 0.25 (all detected servers concurrently, path routing)
- Ghost-text default-on decision from recorded metrics — decision aid ✅ 0.23 (persisted metrics + recommendation in Settings; stays opt-in until usage qualifies)

## P2 — breadth, not blockers

- MCP client ✅ 0.27 (generic stdio MCP servers configured in app-data, trust-gated, bounded results; REA preset live-verified); extensions/plugins otherwise not built
- Cloud/parallel agents — wontfix by design (local-first positioning; see blueprint)
- Cross-file Tab jumps — deferred research (needs cross-file next-action prediction)
- Windows/Linux builds ✅ 0.28 (GitHub Actions matrix: test + release build + GUI smokes on Linux/Windows, macOS .app zip; tagged releases publish per-OS assets + SHA256SUMS); auto-update = check-only ✅ 0.28 (Setup → Updates compares latest release tag; downloads are manual — no silent self-modification)
- Analyzer trend history ✅ 0.27 (previous-report rotation, stable-key new/fixed/persistent diffs)

## Suggested release train

| Release | Contents |
|---|---|
| 0.14 | First-run setup wizard + model pull UI + packaged app |
| 0.15 | Integrated PTY terminal |
| 0.16 | Git panel (status/diff/stage/unstage/commit/branch) |
| 0.17 | File operations + external-change safety + autosaved drafts/crash recovery |
| 0.18 | In-file find/replace + go-to-line |
| 1.0 | P1 polish (settings UI, hosted/BYOK provider, minimap/bracket matching) + multi-server LSP |

The agent core (reviewed batches, checkpoints, approved verification, hybrid retrieval, Analyzer) is already the differentiator. P0 is mostly the unglamorous shell around it.
