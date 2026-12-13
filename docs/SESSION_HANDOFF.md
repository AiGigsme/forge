# Forge session handoff

Purpose: start a fresh OpenCode session near zero context and resume exactly here.

## How to resume (paste this into the new session)

```text
Continue Forge in /Users/mackbook/Documents/Default Project.
Read docs/SESSION_HANDOFF.md, AGENTS.md, tools/MEMORY.md, docs/RELEASE_READINESS.md,
and docs/CURSOR_ROI_BLUEPRINT.md first. Verify with `cargo test`, then continue
with the next P0 item from RELEASE_READINESS / SESSION_HANDOFF.
```

Machine note: the shared helpers named in `AGENTS.md` (`tools/level.py`,
`tools/webkit.py`, `tools/authorize.py`) do not exist in this workspace; don't
wait on them. `tools/MEMORY.md`, `tools/NOTES.md`, and `tools/results.tsv` are the
living state files — update them after changes.

## Current state (2026-12-13, Forge 0.30.0)

- Native Rust AI editor: egui/eframe 0.38 + wgpu, rope buffer, tree-sitter
  (Rust/Python/JS/TS/TSX/JSON), line gutter, inline diagnostics.
- rust-analyzer LSP: incremental sync, definition/hover/completion, bounded
  auto-restart, Problems panel. Other languages are syntax-only.
- Agent: Ollama streaming tool loop (list/read/search/retrieval/diagnostics/
  request_command/propose_edit/propose_batch), mandatory diff review,
  validate-first batches with best-effort rollback, owner-only checkpoints.
- Verification: approval-gated `cargo check`/`cargo test` only (no shell, no
  sandbox claim). User-run integrated PTY terminal now exists separately;
  the agent still has no shell tool.
- Git panel (0.16): user-run only (agent has **no** Git tool) — branch/
  upstream/ahead-behind, changed files, staged/unstaged/untracked diffs,
  stage/unstage, commit. Fixed argv, literal pathspecs, sanitized env,
  timeouts/caps, generation-tagged events; read-only ops disable
  fsmonitor/ext-diff/pager, commit keeps user hooks/signing. No
  push/pull/branch-switching yet (terminal covers those).
- Retrieval: local hash-incremental embedding index (`search_codebase`),
  default embed model `nomic-embed-text`.
- Ghost text: opt-in FIM spike with metrics; off by default.
- Analyzer Wizard: deterministic scan + persisted reports + citation-validated
  model summary + Rust-conversion planner.
- Setup: Ollama model dropdowns from `/api/tags` with serving-status note;
  first-run Setup wizard with model pulls and rust-analyzer install;
  `scripts/make_app.sh` builds a signed `.app` + zip.
- Session persistence: workspace/tabs/active/model/host/panels/terminal height.
- GitHub: connected 2026-12-10 — private repo `github.com/AiGigsme/forge`
  (branch `main`). Sibling `filemap/` (own repo `AiGigsme/filemap`) and
  `polybot/` in this folder are gitignored, as are `target/` and `dist/`.
- File operations + external-change safety (0.17): explorer New File/Folder,
  Rename, Delete (confirm, permanent, empty-folders-only, dirty-buffer
  refusal, open tabs/LSP follow renames); hash-checked saves (`save_checked`
  vs `disk_hash`) with Reload/Save As/Overwrite/Keep Editing conflict dialog
  showing a diff; debounced owner-only autosave drafts with explicit
  Restore/Discard recovery on next launch (never auto-applied; explicit
  Discard & Quit deletes drafts).
- Find/replace + go-to-line (0.18): Cmd-F/H/G bars in the editor (`src/find.rs`
  core, UI in `app.rs::show_find_bar`), Unicode-safe literal matching with
  all-match highlighting + selected-match jumps (`pending_selection`),
  Replace/Replace All as recorded buffer edits, Esc refocuses the editor.
  No regex.
- Launch/restore fix (0.18.1): bare launches never open the filesystem root
  (Finder/.app cwd is `/`; walking `/` panicked in the `ignore` crate and
  showed a wrong/empty explorer). Fallback is now $HOME, explicit `/` is
  refused with a clear error, a saved `/` session is ignored, and the
  resolved workspace persists on the first frame so bare relaunches restore
  it via `session.json`. Launch explicitly for certainty:
  `./target/release/forge . src/main.rs`.
- Workspace trust gate (0.19): unknown workspaces open restricted — no
  rust-analyzer start (restart-proof), no `search_codebase` indexing
  (fail-closed `Workspace.indexing_allowed`) — until the user trusts the
  canonical path via the prompt or Setup → Workspace Trust (persisted
  owner-only `trust.json`, revocable; revoke stops LSP + clears diagnostics).
  This workspace itself is untrusted on a fresh data dir: first launch shows
  the prompt and a status-bar Restricted indicator.
- Run configurations (0.20): Run panel with per-workspace saved
  program/args/env/cwd (`src/run.rs`, app-data only — never repo-defined),
  Cargo/Python/Node presets, direct PTY exec (no shell) with sanitized env +
  overrides, streamed output + exit codes, trust-gated. Agent verification
  (approval-gated cargo check/test) is unchanged and separate.
- Polyglot LSP v1 (0.21): single-server selection per workspace by marker
  priority (Cargo→rust-analyzer, pyproject/requirements→Pyright,
  package.json/tsconfig→TypeScript) in `LspServerKind`; per-language
  routing + `languageId`s; Setup checks all three with install hints.
  Limits: mixed workspaces get one server; TS needs workspace
  `typescript@5` (`tsserver.js`; TS 7 dropped it). All P0s now addressed.
- Settings UI (0.22): font size (10–22, live relayout), word-wrap toggle,
  Dark/Light/System theme with matching editor palettes, keybindings
  reference, and ghost-text metrics persisted across sessions (Settings
  shows them + Reset). Ghost text remains opt-in pending the metrics call.
- Bracket matching + large/binary files (0.23): cursor bracket pairs
  highlighted (naive `(){}[]` scan); editable read cap raised to 2 MiB;
  binary/over-limit files open as read-only previews (save-guarded,
  no LSP sync, no TextEdit); ghost recommendation in Settings stays
  opt-in until volume + ≥30% acceptance (real metrics were empty at 0.23).
- Hosted/BYOK provider (0.24): Agent panel provider switch — Local Ollama
  (default) vs Hosted API (OpenAI-compatible SSE agent chat; base URL +
  free-text model; key from `FORGE_API_KEY`/`OPENAI_API_KEY` env at submit
  time, never persisted). FIM ghost text, embeddings, and Analyzer summary
  remain Ollama-local. Live hosted test skips gracefully without a key
  (none present on this machine at 0.24 — accumulator/wire shapes are
  unit-tested; treat the live path as unverified until run with a key).
- Multi-server LSP + minimap (0.25): all detected servers run concurrently
  (path routing, per-file encodings recorded by serving actors, shared
  epoch, TS7 preflight message); editor minimap (cached per revision,
  viewport indicator, Settings toggle).
- Split editor (0.26): two panes on the active document (primary keeps
  gutter/minimap/ghost; secondary independent cursor/scroll; edits merge
  into one dirty/LSP flow), toggled from editor header or Settings and
  persisted. Multi-cursor: not possible on egui `TextEdit` (single
  cursor) — needs a custom editor widget; do not claim it.
- Panel toggles (0.27): Explorer/Agent panels hide via toolbar toggles,
  ⌘B / ⌘⇧B, or palette; visibility persisted. Ghost text remains OFF
  by default (user decision 2026-12-11; metrics stay empty until enabled).
- Analyzer trend history + MCP client (0.27): reports rotate
  latest→previous on save; Analyzer shows new/fixed/persistent vs the
  previous report (stable category+path+title keys). Generic stdio MCP
  client (`src/mcp.rs`): user-configured servers in app-data only,
  trust-gated (empty list when untrusted), tools namespaced/bounded;
  REA preset (npx rea-agents@7.0.0 mcp) live-verified listing 274 tools
  (needs Node 22/24/26 — this machine's default Node 25 is rejected by
  REA; node@24 keg-only was installed to verify).
- GitHub repo made public 2026-12-11 (was private since 0.20.0).
- CI + update check (0.28): GitHub Actions matrix (macOS/Linux/Windows
  test + release build + Linux/Windows GUI smokes), tagged-release
  publishing with checksums; Setup → Updates compares the newest
  release tag with the running version (manual download only).
- Notarized macOS builds (0.29): `make_app.sh` auto-detects a Developer
  ID identity, signs with hardened runtime, and with `NOTARIZE=1
  NOTARY_PROFILE=filemap-notary` submits/staples/verifies via spctl.
  Local 0.29.0 build notarized (Accepted); CI release assets stay
  ad-hoc (local notarized zip replaces the macOS asset post-tag).
- Debugger v1 (0.30): DAP client (`src/debug.rs`) — codelldb/CLT
  lldb-dap resolution, deferred-launch sequencing (initialize →
  launch no-wait → initialized event installs breakpoints →
  configurationDone), gutter-click breakpoints, stopped-line frame
  navigation, variables. Trust-gated like Run. Fake-adapter test
  verifies the full flow; real adapters stall at process launch
  inside sandboxed/agent environments (verified to launch point).
  ad-hoc unless cert secrets are configured — overwrite the macOS
  asset with the locally notarized zip after tagging.

## Validation commands

```bash
cargo test
cargo test --test command_integration -- --ignored
cargo test --test agent_verification -- --ignored
cargo test --test lsp_integration -- --ignored
cargo test --test agent_diagnostics -- --ignored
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
FORGE_TEST_REA_MCP=1 cargo test --test mcp_integration rea_mcp -- --ignored
cargo test --test debug_integration -- --ignored
cargo build --release
./scripts/make_app.sh --zip
```

## Next P0 items (in order, from RELEASE_READINESS.md)

1. Ghost-text default-on decision once persisted metrics qualify
   (Settings → Ghost Text Metrics shows the live recommendation)
2. Remaining: multi-cursor (needs custom editor widget), TS 7 support
   when typescript-language-server grows it, cross-file Tab jumps
   (research); live-verify hosted provider with a real API key
   (guarded ignored test exists)

## Invariants not to break

- Model tools stage data only; humans approve writes and commands separately.
- Batch acceptance validates disk **and** open buffers; rollback is best-effort.
- Async results are generation/revision/request-bound; never apply stale ones.
- Analyzer never reads secret-looking file contents; model summaries cite
  finding IDs and unverified citations are stripped.
- Checkpoints/reports are owner-only (`0700`/`0600`) and symlink-checked.
- Cargo execution is approval + containment, **not** a sandbox.
- Untrusted workspaces never start LSP or semantic indexing (fail-closed);
  trust is explicit, per canonical path, persisted, and revocable — restart
  paths must not bypass `LspHandle::set_trusted` / `indexing_allowed`.
- egui 0.38 APIs differ from older examples: `App::logic` + `App::ui`,
  `egui::Panel` with root `Ui`, `TextEditState` under
  `egui::widgets::text_edit`. Prefer reading the vendored sources in
  `~/.cargo/registry/src/.../egui-0.38.0` over memory.

## Key files

| Area | Files |
|---|---|
| App/UI | `src/app.rs`, `src/main.rs` |
| Editor | `src/document.rs`, `src/text_position.rs` |
| LSP | `src/lsp/mod.rs`, `src/lsp/protocol.rs`, `src/diagnostics.rs` |
| Agent | `src/agent.rs`, `src/task.rs`, `src/workspace.rs` |
| Safety | `src/batch.rs`, `src/checkpoint.rs`, `src/command.rs` |
| AI extras | `src/completion.rs`, `src/retrieval.rs`, `src/analyzer.rs`, `src/setup.rs` |
| Terminal | `src/terminal.rs` |
| Git panel | `src/git.rs` (UI in `src/app.rs::show_git`) |
| File ops / drafts | `src/workspace.rs` ops, `src/document.rs` hash-checked save, `src/drafts.rs` (UI in `src/app.rs` explorer/conflict/recovery windows) |
| Find / goto | `src/find.rs` (UI in `src/app.rs::show_find_bar`) |
| Trust | `src/trust.rs`; gates in `src/lsp/mod.rs` (`set_trusted`) and `src/workspace.rs` (`indexing_allowed`); UI in `src/app.rs` prompt/Setup/status bar |
| Run configs | `src/run.rs` (UI in `src/app.rs::show_run`) |
| Docs | `docs/CURSOR_ROI_BLUEPRINT.md`, `docs/RELEASE_READINESS.md`, `docs/ARCHITECTURE.md`, `docs/ANALYZER_WIZARD.md`, `docs/RUST_CONVERSION.md` |
