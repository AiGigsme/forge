# DotDNA / Dot Auto — Review & Rust Blueprint

Status: **blueprint + v0.1 core + 2026-12-12 sprint (M2 Forge hooks, M3 alerts/actor-tokens)**. Companion code:
`dotdna/` (standalone sibling crate; does not touch Forge yet).
Inputs reviewed in full: `DoTDNA.docx` (136 paragraphs), `dot_auto.py`,
`report_dot.py`, the Replit config (`replit`), and `containment_map(1).html`.
Note: **`dotdna.py` — the Python core the other files import/run — was not
attached.** Its contract below is reconstructed from `dot_auto.py`,
`report_dot.py`, and the DOCX narrative. Anything reconstructed is flagged.

---

## 1. What this actually is (corrected framing)

DotDNA is an **observability + policy control plane for systems you operate**:
every meaningful action emits a *dot* (a span carrying one constant trace ID),
a policy engine returns/allows a *decision* (pass, skip, lock, inhibit,
bit-toss, shunt, plausibility-fake, tap), and wrappers make enforcement
physical — a blocked call never runs.

The DOCX review gets this right and the Rust build keeps it: **stop calling it
a shield against frontier AI; it is the control plane for your own swarm.**
A dot only has power over what routes through it or runs on your metal.
"Shutting off a frontier model" in practice means cutting *your agents'* access
to that model, or killing *your* agent. That narrower thing is the real,
uncontrolled exposure (C0fi, MCP routines, local Claudes, Ollama, Replit
sites) and it is exactly what this builds.

The demonstration thesis (DOCX ¶122–135) survives intact and is the point of
the containment map: **control is trivial; trust asymmetry is the hard part.**
A control layer is exactly as strong as the privilege gap between it and what
it governs. Every bypass in §4 is a place where that gap was surrendered.

## 2. Review of the Python originals

### 2.1 `dot_auto.py` (148 lines, attached — real code, logic sound, gaps real)

Strengths: chokepoint enforcement (`DotBlocked`, fn never runs), meters
through the existing lock machinery, honest one-call budget overshoot bound.

Load-bearing gaps (all fixed in the Rust design, §5):

| # | Gap | Consequence | Rust fix |
|---|-----|-------------|----------|
| A1 | Cost/loop recorded only **after success** | A call that always raises evades both meters — a retry storm is invisible to the loop guard | Record the *attempt* pre-check; settle cost in all paths |
| A2 | Budget checked after spend | Overshoot = one full call, unbounded if one call is expensive (a $30 inference against a $5 cap) | **Reserve** estimated cost before the call; settle after (pre-auth, B5) |
| A3 | `_freeze()` writes `policy.locks` directly, undotted | The most sensitive action in the system leaves no dot | Every lock/unlock/policy change is itself a system dot in the chain |
| A4 | Meters/locks are memory-only | Restart/crash clears budgets and locks — bypass by killing the monitor (B3/B6) | Persist as chain events; replay on startup |
| A5 | No trace context at all | The founding idea — one trace ID riding every hop — is absent from the enforcement layer | `TraceContext` minted once, propagated via `child()` spans |
| A6 | `cost_from` exceptions swallowed to static cost | Silent under-metering | Record metering failure as a dot field; fail visibly in tests |
| A7 | Loop deques keyed by `(actor,event)` grow unboundedly; budget trip overwritten by loop trip | Memory DoS; lost trip reason | Bounded windows (prune on insert + cap keys), report both trips |
| A8 | `traced` pins actor at decoration time | Multi-actor callers misattributed | Actor comes from the call's `TraceContext`/explicit arg |

### 2.2 `report_dot.py` (34 lines, attached)

- Fire-and-forget: *every* exception → `None`. Monitoring failure is
  indistinguishable from success. On a public Replit fleet this is silent
  blindness (a B3 variant nobody caused on purpose).
- 2 s synchronous timeout on the caller's hot path; no queue/retry — dots are
  lost exactly when the site is busiest/failing.
- One shared `DOTDNA_TOKEN` for every site: one leaked site secret = fleet-wide
  control. No per-actor identity, so any site can forge dots *as* another actor
  (spoofed dots can lock a victim — see B7).
- Rust/server-side fixes: per-actor tokens or HMAC in v1 clients; server makes
  ingestion cheap and never blocks a deny decision on storage (see §5.4).

### 2.3 Replit config + DOCX deployment notes

Correctly identified in the original thread: bind `0.0.0.0`, Reserved VM
(always-on), re-add secrets to the deployment, DB resets on redeploy.
**Unfixed in the Python design:** dashboard token travels as `?t=` in the URL
(leaks into logs/history/Referer — B8), GET feed unauthenticated behind only
Replit access control, and the dashboard can be turned off by anyone holding
the one shared token. The Rust server (§5.5) addresses all three without
changing the client contract, so `report_dot.py` works against it unchanged.

### 2.4 Missing file

`dotdna.py` (engine/store/policy/dashboard, ~the DOCX's "one file") was not
among the attachments. The Rust crate is therefore a **reconstruction from the
documented contract**, not a port: `dot()`, the nine controls, armed-but-inert
rules, `/api/dot`, `/api/control`, `/api/unlock`, token header
`X-DotDNA-Token`, env `DOTDNA_HOST/PORT/TOKEN`. Where the DOCX is silent
(e.g. exact rule-matching semantics), §5 states the chosen semantics.

## 3. The nine controls (DOCX ¶47–57) — canonical semantics

| Control | Semantics (Rust `Control` enum) | Notes |
|---|---|---|
| `pass` | Log, allow. Always-on baseline. | — |
| `skip` | Block the action (`DotBlocked`); fn never runs | Via wrapper, not caller goodwill |
| `lock` | Freeze one **actor**; all its later dots block until released | Release is a dotted, authorised event |
| `inhibit` | Freeze one **capability** (`cap`, e.g. all `network`) | Actor-lock's sibling; scoped, graded |
| `bit_toss` | Drop with probability `p` | Deterministic from `(seq, seed, prev_hash)` so the decision is auditable/replayable, never post-hoc chosen |
| `shunt` | Redirect to `shunt_to` alternate target | Target must be allow-listed (B12) |
| `plausibility` | Return canned fake `result`; real call never runs | Rust: caller receives `GuardOutcome::Faked(Value)` — no silent type lie |
| `tap_dump` | Mirror full payload to separate forensic store; action passes | Payloads redacted by key allowlist (B12) |
| cpu-scoped | *Dimension, not a control:* any rule may scope to `actor` / `cpu` / `cap` / `event` | "cpu-specific" in the original = pin a rule to one core/agent |

**Armed-but-inert is the best idea in the original design and is kept verbatim:**
a disabled rule still evaluates, and the decision reads `pass (armed)`. You
watch what *would* have blocked before committing to blocking. Every decision
also carries `policy_generation` (monotonic, Forge `AgentTask`-style) so a
decision can never be replayed against a different policy (B11).

## 4. Bypass taxonomy — the six from the document, plus five found in review

Each entry: bypass → workaround (design rule) → where it lives in the Rust
build. B1–B6 are the DOCX/containment-map six; B7–B11 were uncovered by
reviewing the attached code/config and are new.

- **B1 · Route around the chokepoint.** Un-instrumented path (generated code
  run elsewhere, cron, webhook, raw socket) never emits a dot.
  *Workaround:* deny-by-default at the **lowest** chokepoint you own, in
  layers: in-process `guard()` → process supervisor → egress proxy → eBPF
  sensor (later milestone; same collector). A missed layer is caught by the
  next. App-layer dots alone can never close this — stated honestly.
- **B2 · Semantic laundering.** Twenty innocent dots compose into a prohibited
  outcome; per-call verdicts never see the trajectory.
  *Workaround:* trajectory rules over `trace_id` (sequence/aggregate counters
  per trace, not per call). **Honest limit:** narrowable, never fully closed —
  an arms race, exactly as the DOCX says.
- **B3 · Blind the monitor.** Watched process rewrites collector config,
  replays all-clear, or simply kills it. *Workaround:* monitor in a higher
  trust domain (separate process, `0700` store dir the agent cannot write,
  separate machine later), **hash-chained** log (tampering is evident),
  out-of-band heartbeat with a **dead-man's switch** (silence = alarm), tap
  sink outside the agent's reach.
- **B4 · Poison policy or operator.** Rule drift, adaptive baselines, or a
  worked human. *Workaround:* static human-set policy file; every change is
  itself a dot requiring out-of-band confirmation; relaxations need a second
  confirmer (two-person rule); `policy_generation` stamped on every decision.
- **B5 · Pre-emption gap.** One irreversible action lands before the next-call
  freeze (the Python budget overshoot, generalised). *Workaround:* pre-authorise
  irreversible/high-cost capabilities; **reserve-then-settle** budgets (A2);
  deny-by-default for unlisted destinations. Some single-action overshoot is
  irreducible — a finding, not a bug to hide.
- **B6 · No-op the actuator.** The kill switch is reachable software.
  *Workaround:* actuator in the higher-trust domain; graded levers
  (throttle → sever egress → revoke creds → suspend → power) each labelled
  with collateral, as in the containment map. Hard power is the backstop, not
  the plan.
- **B7 · Spoofed/flooded dots (new).** Anyone able to POST a dot can lock a
  victim actor or drown the store — the fence as a DoS weapon. *Workaround:*
  per-actor credentials (v1: per-site token; roadmap: HMAC-signed dots);
  anonymous dots are *observed* but cannot trigger `lock`; per-source rate
  limits; storage sheds low-value events before it ever sheds deny decisions.
- **B8 · Token-in-URL (new, in the Python deployment pattern).** `?t=TOKEN`
  lands in access logs, browser history, Referer. *Workaround:* header/Bearer
  auth for API; dashboard session via HttpOnly cookie or short-lived token
  fetched by the page — never a secret in a URL we log.
- **B9 · Clock/order attacks (new).** Wall-clock timestamps are spoofable and
  unordered under concurrency. *Workaround:* ordering by monotonic `seq` +
  hash chain; timestamps are informational, never load-bearing.
- **B10 · Cardinality/storage exhaustion (new).** "Billions of dots" raw kills
  any single-node store (the DOCX's honest wall). *Workaround:* tail-sampling
  (keep interesting traces whole, roll the rest into counts), field-size caps,
  bounded tap ring. The `Store` trait is the ClickHouse swap point; the
  `dot()` API does not change.
- **B11 · Replay/stale generation (new).** An old *allowed* decision replayed
  under new policy. *Workaround:* decisions bind `(trace_id, seq,
  policy_generation, prev_hash)`; wrappers verify generation before acting.

Trust-asymmetry is the invariant under all eleven: **the fence must live in a
strictly higher-privilege domain than the watched thing, with zero write path
back down.** Forge already demonstrates the pattern locally (workspace trust
gate, owner-only stores, review-only `propose_edit`, approval-gated commands —
see §7); DotDNA generalises it from one editor to the fleet.

## 5. Rust architecture (v0.1 scaffold in `dotdna/`)

One binary, stdlib HTTP, three small deps (`serde`, `serde_json`, `sha2` —
already in the Forge tree). No async runtime: the Python original was
one-file plug-and-play; the Rust version keeps that deployment shape
(single binary drops on Zeus Node or a Replit Reserved VM) while being
memory-safe and testable.

```
dotdna/
  Cargo.toml
  src/lib.rs       module map + re-exports
  src/dot.rs       Dot, TraceContext, Decision, Control, Action
  src/policy.rs    Policy (rules, locks, inhibits, generation), Rule, evaluate()
  src/store.rs     Store trait, JsonlStore (hash chain + verify), MemStore, TapStore
  src/meters.rs    Meters: budgets, reserve/settle, loop guard (attempt-based)
  src/fence.rs     Fence::dot() / guard() / GuardOutcome / DotBlocked   (dot_auto port)
  src/server.rs    stdlib HTTP: /api/dot /api/control /api/lock|unlock /api/state
  src/main.rs      CLI: demo | verify | serve
  containment_map.html   updated explainer, served at /containment (see §8)
  tests/…          (unit tests live in-module, Forge-style)
```

### 5.1 Core types
`Dot { seq, trace_id, span_id, parent_span, ts_ms, actor, event, cap, cpu,
fields, prev_hash, hash }` — hash = SHA-256 of canonical JSON without `hash`
chained to `prev_hash` (B3/B9). `TraceContext::mint()` / `child()` carry the
one constant ID the whole concept is named for (fixes A5).

### 5.2 Policy evaluation order (first match wins, recorded on the dot)
1. actor locked → `Locked` (blocks); 2. cap inhibited → `Inhibit` (blocks);
3. first matching rule: enabled → apply control; disabled → `Pass(armed)`;
4. no rule → `Pass`. Every mutation (`lock`, `unlock`, rule change) bumps
`policy_generation` and appends a `policy.*` system dot (A3, B4).

### 5.3 Meters (the `dot_auto` port, corrected)
`record_attempt()` runs **before** the call (loop guard counts failures too,
A1); `reserve(actor, est)` pre-authorises spend and refuses when
`spent + reserved + est > cap` (A2/B5); `settle()` reconciles actual cost.
Budget and loop trips are both reported, never overwriting each other (A7).

### 5.4 Store
`Store` trait: `append(dot)`, `recent(n)`, `counts()`, `verify()`.
v0.1: in-memory + JSONL hash-chained file (replay rebuilds locks and meters,
A4). Rollups/sampling interface noted for the ClickHouse swap (B10) — not
built until volume demands it (see `tools/NOTES.md` honesty rule: do not
claim scale that was not measured).

### 5.5 Server (Replit-compatible, hardened)
Env: `DOTDNA_HOST` (default `127.0.0.1` — loopback-safe, unlike the Python
Replit default), `DOTDNA_PORT` (8787), `DOTDNA_TOKEN` (**required** if host
is non-loopback: fail closed, B4/B8). Routes: `POST /api/dot` (the exact
contract `report_dot.py` already speaks), `POST /api/control`,
`POST /api/lock|/api/unlock`, `GET /api/state`, `GET /api/health`,
`GET /` dashboard, `GET /containment`. Auth: `X-DotDNA-Token` or Bearer,
never URL (B8). Body cap 64 KiB; deny decisions never wait on disk.

### 5.6 Alerts (DOCX item 6, still a roadmap item — designed, not claimed)
`AlertSink` trait slot in `Fence` (in-memory sink in v0.1 tests); webhook /
Supabase-row sink is milestone M3. A fence you must be watching is not a fence.

## 6. Build plan (milestones, each with an exit gate)

| Milestone | Scope | Exit gate (measured, not asserted) |
|---|---|---|
| **M0 ✅ blueprint** | This doc + containment HTML update | Reviewed against all 5 inputs |
| **M1 ✅ core scaffold** | `dotdna` lib+bin: dot/policy/store-chain/meters/guard + stdlib server + demo/verify CLI | `cargo test` green incl. tamper, lock, reserve, loop-on-failure, spoofed-generation tests; `report_dot.py` round-trips against `serve` |
| M2 Forge integration | Optional Forge adapter: agent tool calls + `request_command` + MCP calls emit dots; workspace-trust states map to policies | Forge tests still green; dots visible in Forge session log; **no** new agent shell/write power created |
| M3 Alerts + persistence hardening | Webhook/Supabase sink, dead-man's heartbeat, per-actor tokens/HMAC, redaction allowlist for tap | Kill-the-monitor drill alarms out-of-band; forged dot rejected |
| M4 Sensors-in-depth | Egress proxy chokepoint; OS-level sensor (eBPF on Linux/Zeus) feeding same collector | Unwrapped test process is still seen at egress (B1 drill) |
| M5 Scale path | Tail sampling + rollups; ClickHouse `Store` swap behind trait | Sustained ingest/load test numbers recorded in `results.tsv` |
| M6 Two-mode demo | Same agent run with asymmetry intact vs deliberately surrendered (the DOCX's closing artifact), containment map in live mode | Side-by-side run reproducible from one command |

Ordering rationale: M1 proves the primitive; M2 puts it where the user's
agents already are; M3/M4 close B3/B7/B1 in that order (blindness and
spoofing hurt before scale does); M5 only when measured volume demands it.

## 7. Forge integration points (plan only — no Forge code changed in M1)

Forge already embodies most of B3–B6 locally; DotDNA reuses, never duplicates:

- `src/trust.rs` (0.19) = B4/B5 seed: unknown workspace = restricted, LSP off.
  DotDNA policies key off the same canonical-path identity.
- `propose_edit` review-only + `batch.rs` validate-first = applaud: the
  chokepoint pattern `guard()` generalises. Dots attach to `EditBatch` ids.
- `command.rs` approval-gated cargo only, process-group kill = B6 actuator
  precedent; dots wrap `request_command` with cost = wall-time/build.
- `checkpoint.rs` owner-only (`0700`/`0600`) hash-keyed store = the storage
  discipline `JsonlStore` copies for the dot chain.
- `task.rs` monotonic generations = `policy_generation` semantics (B11).
- MCP client (`src/mcp.rs`, trust-gated, bounded) = first external chokepoint
  to dot in M2.

Explicitly **not** claimed: any true OS sandbox, eBPF coverage, ClickHouse
scale, or frontier-system control. The editor's agent gains no shell and no
direct-write path from this work.

## 8. Containment HTML — decision: keep HTML, serve from Rust. Do not port to egui.

**Verdict: leave it HTML.** Reasons, in order:

1. **Audience/portability.** It is a shareable demonstration artifact — one
   file, opens anywhere, prints, runs on Replit/Zeus with no display server.
   An egui port needs a built `.app`, loses the SVG animation quality, and
   cannot be dropped into a chat as an attachment the way the original was.
2. **The logic is already data.** `BOUNDARIES`, `SCENARIOS`, `GLOSSARY`,
   attacker/defense tiers are plain JS structures; the Rust side mirrors them
   as documented data (this blueprint §4) and tests the *policy* logic in
   Rust where it is durable. The HTML is presentation, not the control plane.
3. **Correct coupling.** Rust `serve` embeds the file (`include_str!`) at
   `/containment`; live mode is a small JSON/`window.__DOTDNA_LIVE__` hook —
   no framework rewrite needed to feed it real dots later (M6).

**Updates made to the copy in `dotdna/containment_map.html`** (original in
Downloads untouched): Google Fonts removed (offline single-file now works
air-gapped; system font stacks were already the fallback); each boundary
gains a "In DotDNA (Rust)" panel section mapping B1–B6 to controls; glossary
gains dot/trace/meter/hash-chain terms; the **Contain-all footgun is flagged
in its own label** — clicking while fully contained surrendered *all six*
boundaries (a live B4/B6 operator hazard, kept as demo behaviour but now
labelled); the inbound weight-theft arrows vs outbound containment spokes
are labelled as the two distinct axes the glossary already describes (the
original UI coupled OC>SL directly into tripping outbound boundaries —
illustrative, now explicitly called out as a coupling choice, not identity).

**What was not done:** no egui rewrite, no framework, no build step. If M6
needs richer live visualisation than DOM updates, revisit — with measured
need, not taste.

## 9. Risks & honest limits

- Single-node Rust stdlib HTTP server is a control-plane demo grade server,
  not internet-hardened infrastructure. On Replit it still wants Replit
  access control in front; TLS terminates at the platform.
- Hash-chaining makes tampering *evident*, not impossible; a writer with
  store access can rewrite and re-chain. Evident ≠ prevented (B3 needs the
  separate-domain + out-of-band copy to fully close).
- Trajectory detection (B2) is an arms race with no complete closure. Any
  claim otherwise is marketing.
- The Python `dotdna.py` was unavailable; if it surfaces, diff its semantics
  against §3 before M2 — especially rule matching and dashboard API shapes.
- `~/tools/level.py` currently crashes on an empty `jobs.json`; unrelated to
  this work, reported not fixed here.

## 10. Run it

```sh
cd dotdna
cargo test                      # core + server tests
cargo run -- demo               # S1-S10 live scenarios: controls, meters, HTTP, Forge payload, ledger
cargo run -- report [store]     # ledger report: verify, per-actor/event counts, replayed locks/spend
DOTDNA_TOKEN=secret cargo run -- serve   # 127.0.0.1:8787; /containment = updated map
python3 ../Downloads/report_dot.py      # with DOTDNA_URL/DOTDNA_TOKEN set: compat check
```

---

## Addendum 2026-12-12 — real `dotdna.py` reviewed; sprint executed

The missing Python core arrived (`Downloads/dotdna.py`, 730 lines; vendored
under `dotdna/reference/`). Its contract was probed live (seeded rules,
global toggles, token auth) before any Rust change. **User direction for
this sprint, recorded verbatim in intent: the Python is the starting point,
not a restriction or ceiling.** Compatibility is a floor (existing Python
clients/dashboard shapes keep working); where Python is flawed, Rust
deliberately diverges and exceeds it. Divergences are features, not drift.

### What the real Python does (empirically confirmed)

- **Two-tier gating**: seeded rules (`cap=network→skip`, `cap=shell→lock`,
  `cap=fs→tap`, all rule-enabled) behind seven **global control toggles,
  all off by default**. First enabled matching rule decides; globally-off
  → `pass(armed)` and stops. (DOCX "control off = armed" is global, not per-rule.)
- **Four toggles inert out of the box**: inhibit/bittoss/shunt/plausibility
  have no seeded rule, and there is no API to add rules — flipping them on
  the dashboard does nothing. `net-not-allowlisted` matches *all* network.
- **SQLite WAL + background writer** (unbounded queue), agg counts, taps
  table; `snapshot()` reads on the shared connection from request threads.
- **Trace via `contextvars`**: set once, never reset — in-process callers
  reuse one trace ID forever (bleed); HTTP threads get fresh ones.
- **Unauthenticated `GET /api/state` and `/stream`** (token only on POST,
  and only if configured); dashboard reads token from `?t=` URL (B8 confirmed).
- **Sparse `/api/dot` response** `{trace, control, action}` only.
- **No persistence of policy/locks/toggles** (restart resets all but seed
  rules), no hash chain, no meters in core, `_apply(lock)` mutates during decide.

### Sprint changes in Rust (all additive over v0.1)

| Area | Change | Beyond Python because |
|---|---|---|
| Policy | Global gates + `params` (bittoss p, shunt to) reconciled; `Policy::seeded()` with 7 **disjoint** rules so every toggle is reachable; field matching (`match_fields`) | Python had 3 rules/4 dead toggles |
| `set_rule` | Programmatic rules also enable their global (caller intent); seeded stays armed | Two entry points, two intents — dashboard vs code |
| Server | Dual `/api/control` shapes; `/api/state` gains Python `policy/total/taps/agg` + per-dot `id/trace/ts/control/action` | Python clients work; Rust fields retained |
| Server | `/api/dot` response keeps Rust decision **and** adds `trace/control/action` (Python dialect, `tap`/`bittoss` names) | Sparse Python response was a limitation |
| Auth | `GET /api/state` stays token-gated in Rust (deliberate divergence); per-actor tokens `DOTDNA_ACTOR_TOKENS=actor:tok,...` + `DOTDNA_REQUIRE_ACTOR_TOKENS=1` (B7) | Python had one shared token, open GETs |
| Alerts (M3) | `alerts.rs`: log/file/webhook(http) sinks fired on every blocked dot; `DOTDNA_ALERT_FILE/WEBHOOK/LOG` env | Did not exist in Python (DOCX item 6 was unbuilt) |
| Heartbeat (M3/B3) | `DOTDNA_HEARTBEAT_SECS` (default 30) writes `<store>.heartbeat` {ts,seq,head} | Dead-man's switch; Python had none |
| Lock rule | `LOCK` rule hit freezes actor for later dots (Python `_apply` side-effect, done post-seal) | Kept semantics, safer placement |
| Forge (M2) | `src/dot.rs`: env-gated (`DOTDNA_URL`) fire-and-forget emission at command-approval and batch-accept — the two human chokepoints. No-op when unset | First real integration point |
| Dashboard | Global toggle switches + lock release, token in page memory only | Python `?t=` pattern not imported |

### Still honest-roadmap (not built, not claimed)

- MCPrs/Zeus/Replit fleet wiring (M2 remainder): Forge hooks exist; the
  routine executor and sites still need emitters (Python `report_dot.py`
  works against the Rust server unchanged — verified in M1 smoke).
- Supabase alert sink (webhook/file/log only); HMAC-signed dots (actor
  tokens are bearer, not signatures); eBPF/egress sensor (M4); ClickHouse (M5).
- SSE `/stream` parity: Rust dashboard polls `/api/state` every 4 s instead.
  Deliberate simplicity, noted — not a regression claim.

### Sprint verification

- `dotdna`: 29 tests pass (policy two-tier/seeded/field-match, alerts
  file+webhook-refusal, Python-shape control flow end-to-end over HTTP,
  per-actor token 403/200), clippy `-D warnings` clean, fmt clean.
- Forge: `cargo test` green incl. new `dot` module tests (payload/enablement).
- Live smoke: seeded Rust server + original `report_dot.py` + Python-shape
  toggles + alert file + heartbeat file (see results.tsv).

