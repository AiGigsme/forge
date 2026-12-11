# Project Analyzer Wizard — design blueprint

Status: **v1 deterministic wizard (0.10.0), v2 model summary + persisted reports (0.11.0), and the core Rust-conversion planner (0.12.0) implemented**. Trend history (v3) remains future work described below.

## Idea

When a developer opens an unfamiliar or legacy workspace, Forge should answer in seconds, locally and with evidence:

- What is good here?
- What needs fixing?
- What is risky or unknown?

The wizard is **deterministic first, model second**. The model may summarize and prioritize evidence; it must not invent findings.

## Why this is high ROI for Forge

1. It reuses assets already built: rust-analyzer diagnostics, tree-sitter grammars, workspace search, retrieval chunking, checkpoints, and approved Cargo verification.
2. It differentiates Forge on first open: local, auditable “first look” trust instead of starting with a blank chat.
3. Every finding can hand off to the existing safe workflow: open location → agent proposes a batch → human diff review → checkpoint → approved `cargo check`/`cargo test`.
4. It is useful before the user trusts the agent with edits, especially on legacy or untrusted code.

## User experience

Entry points:

- Toolbar button: **Analyze**
- Command palette: “Run Project Analyzer”
- Optional prompt on first workspace open: “Run first-look analysis?” (no auto-run over large repos without consent)

Panel layout (`CenterMode::Analyzer`):

```text
Project Analyzer                         [Re-run] [Run checks]
Workspace snapshot: 2026-12-10 02:15 • 1,284 files • INCOMPLETE/STALE badge if hashes changed

What's good
  ✓ Builds clean in rust-analyzer (0 errors, 3 warnings)
  ✓ Tests present: 42 test functions in 9 files
  ✓ README + LICENSE present

Needs attention
  [Warning] src/legacy.rs:812  214-line function `parse_config`
  [Warning] src/main.rs:44    TODO: replace temporary auth bypass

Risky / unknown
  [Risk]    config/.env present (contents never read)
  [Unknown] Python files: syntax only, no language server configured

Findings                         [Open] [Ask agent to fix]
...
       Model summary (interpretation, citations required)
```

Rules:

- No single gamified “health score”. Use per-category bands: Build, Structure, Tests, Risk.
- Every claim links to a finding ID (`F-001`) or a deterministic metric.
- Model text is labeled **Model interpretation** and shown separately from deterministic evidence.
- Secret-looking files are reported by name only; contents are never read, indexed, or sent to a model.

## Deterministic engine (`src/analyzer.rs`)

Input: canonical workspace + diagnostics snapshot + file hashes. Output: `AnalysisReport` (serde).

### Scan bounds

- Respect `.gitignore` via the existing walker
- Max 2,000 files / 512 KiB per file for v1
- Findings capped (e.g. 200), sorted by severity, then path/line
- Runs on a background thread with progress events; UI stays responsive

### Metrics

- Files and lines by extension; largest files
- Entry-point/manifest presence (`Cargo.toml`, `README`, `LICENSE`, test dirs)
- Tree-sitter parse errors for Rust/Python/JavaScript/TypeScript/TSX/JSON
- rust-analyzer diagnostics by severity and file (when available; otherwise “unknown”, never “clean”)
- Test signals: `#[test]`, `#[cfg(test)]`, `def test_`, `test(`, `describe(`/`it(`
- Declaration chunk lengths from the retrieval chunker

### Findings v1 (deterministic only)

| Category | Checks |
|---|---|
| Build | LSP errors/warnings; tree-sitter parse errors |
| Structure | Files > ~2,000 lines; functions/declarations > ~150 lines; missing README/LICENSE/tests (info) |
| Hygiene | `TODO`, `FIXME`, `HACK`, `XXX` with citations; `dbg!` leftovers |
| Risk (Rust) | `unsafe` blocks, `unwrap`/`expect` outside tests, `panic!`, `todo!`, `unimplemented!` (counts + top citations) |
| Secrets presence | Basenames matching `.env`, `*.pem`, `id_rsa*`, `*secret*`, `*credential*` — presence only, never contents |
| Unknowns | Languages without an LSP (Python/JS/TS today), scan truncation, diagnostics pending/unavailable |

Each finding: stable ID (hash of category+path+line+kind), severity (`Info`/`Warning`/`Risk`), title, detail, path/line/column, capped evidence snippet, source (`deterministic`).

### Freshness

Report stores generation time and per-file content hashes. Reopening the panel recomputes a lightweight aggregate hash; if it differs, show **Stale — re-run** instead of silently presenting old findings as current.

## Model summary (v2, optional in v1 UI)

One background Ollama chat call (reuse agent model config):

- Input: structured report JSON only — metrics + finding IDs/titles/locations, no secret contents, snippets capped
- Prompt contract: sections **Good / Needs attention / Risky / Unknowns**; every claim must cite finding IDs; no new file/line claims; if evidence is missing, say unknown
- Failure/timeout: keep deterministic report; summary area shows “unavailable”

## Handoffs (no new trust permissions)

- **Open** — existing `open_location` navigation/history
- **Ask agent to fix** — prefilled/submitted prompt citing the finding ID; agent must still inspect, `get_diagnostics`, propose a batch, and wait for diff review
- **Run checks** — existing approval-gated `cargo check` path (Rust workspaces only in v1)

## Milestones

### V1 — deterministic wizard

1. `src/analyzer.rs`: scan, metrics, findings, caps, stable IDs
2. Background scan handle with progress + cancellation
3. `CenterMode::Analyzer` panel: bands, findings list, Open button
4. Palette/toolbar entry points
5. Tests: temp-workspace fixture (parse error, TODO, `unsafe`, long function, secret filename sentinel never read), caps/sorting, stale-hash detection

### V2 — model summary + handoffs

1. Background summary call with citation contract
2. Ask-agent-to-fix handoff
3. Persist last report per workspace (owner-only storage, like checkpoints)

### V3 — trends

1. Keep timestamped report history; show delta since last run (fixed/new findings)
2. Optional read-only Git status via a separately reviewed, fixed-argument internal command (never shell strings; consider hook/fsmonitor risk)

## Non-goals

- No auto-fixes, no background security scanner claims, no executing builds/tests during scan
- No reading secret file contents for “smart” summaries
- No network access
- No single numeric health score

## Exit criteria for V1

- Opening a medium Rust workspace produces a cited report without blocking the UI
- A deliberately broken fixture surfaces parse/diagnostic/TODO/risk findings with correct locations
- A `.env` sentinel’s contents appear nowhere in the report or model input
- Every “fix” path still goes through diff review, checkpoint, and separate command approval
