# Independent implementation review: Forge 0.2–0.4

Date: 2026-12-10

## Resolution addendum (Forge 0.4.1)

The hardening pass addressed the findings as follows:

1. **Disk/buffer staleness:** batch snapshots validate disk and open buffers independently and recheck before each write. External mutation and creation/deletion rollback regressions pass.
2. **Generation reuse:** workspace switching uses `AgentTask::reset_session`, preserving a monotonic process-lifetime generation counter.
3. **Command lifecycle:** one wait/drain state machine owns the deadline and cancellation; tracked PIDs are signaled on stop/drop, `kill_on_drop(true)` is a backstop, and a descendant holding stdout is covered by a regression test.
4. **Busy-state mutation:** accept/reject and checkpoint-restore staging are blocked while an agent or verification task is busy.
5. **Diagnostics freshness:** server epochs, reopen invalidation, out-of-order publication rejection, and consistent Rust-file guards are implemented.
6. **Semantic freshness:** client request IDs and a completion token bind definition/hover/completion to the latest request, revision, cursor, and encoding; edits clear semantic state.
7. **Multiple blocking tools:** only the first edit/batch/command in an assistant response executes; later calls receive a protocol-valid “not executed” tool result.
8. **Checkpoint confidentiality:** Unix checkpoint directories are 0700, manifests are 0600, and symlinked workspace checkpoint directories/manifests are rejected.
9. **Rollback:** wording now says best-effort; create/delete rollback, rollback failure manual-recovery reporting, and mid-transaction external mutation tests pass. A narrow final-check-to-rename TOCTOU remains inherent without filesystem compare-and-swap.
10. **Protocol/schema:** LSP header lines/count/total bytes are bounded, and tool parameter schemas are validated in tests. The cited `pathstring` token was not present in the current source; all parameter types are now valid schema types.

Validation after hardening: **50 default tests passed**, all **6 live integration tests passed**, and the optimized release build succeeded.

## Verdict

**Use a focused hardening milestone before starting the next UX milestone.** The service-level slices are promising and the existing tests pass, but there is one direct data-loss path in batch acceptance, reusable async generations across workspace switches, and command lifecycle cases that can outlast timeout/cancellation. These affect the safety invariants on which later UX should build; they are not requests for broad new features.

## Scope and evidence

Reviewed the implementations and documentation for:

- Forge 0.2: `src/lsp/`, `src/diagnostics.rs`, `src/text_position.rs`, LSP/agent wiring in `src/app.rs`, `src/agent.rs`, and `src/workspace.rs`.
- Forge 0.3: `src/task.rs`, `src/command.rs`, agent events and command approval/resumption in `src/agent.rs` and `src/app.rs`.
- Forge 0.4: `src/proposal.rs`, `src/batch.rs`, `src/checkpoint.rs`, related workspace path handling, and review/restore UI in `src/app.rs`.
- All five files under `tests/`, plus `README.md` and `docs/ARCHITECTURE.md`.

Independent validation performed:

- `cargo test`: **37 passed, 0 failed**; the six opt-in external integration tests remained ignored, as expected.
- The supplied evidence of six passing live integration tests, an optimized release build, and native startup smoke was reviewed but not rerun. In particular, this review did not repeat Ollama-dependent tests.
- Findings below are based on source inspection and control-flow analysis. Race/lifecycle findings whose timing was not reproduced are explicitly identified as risks rather than runtime reproductions.
- No production code or tests were modified.

An important evidence limitation is that the live tests do not exercise the riskiest UI composition: `tests/agent_batch.rs:45-52` calls `apply_batch`, `capture`, and `restore_batch` directly, while `tests/agent_verification.rs:61-90` starts the command and resumes the agent directly. Neither drives `ForgeApp`, `EditorBatchIo`, `AgentTask`, workspace switching, or the review buttons.

## Strengths

- The model-facing tools stage edits and commands rather than directly writing or executing. `Workspace::tool_request_command` validates a structured request, and `CommandPolicy` permits only `cargo check`/`cargo test` with a small flag allowlist (`src/workspace.rs:415-440`, `src/command.rs:105-134`). No shell interpolation or general shell tool was found.
- Command validation is repeated at execution, the working directory is canonicalized beneath the workspace, the environment is reduced, output readers drain beyond their capture cap to avoid a full-pipe deadlock, and Unix timeout/cancellation signals the process group (`src/command.rs:283-385`).
- Workspace paths are canonicalized, existing symlinks and new-file parents are checked, and resolved paths must remain under the canonical root (`src/workspace.rs:101-154`). Model-produced display paths are derived from those resolved paths (`src/workspace.rs:470-517`).
- `base_exists` correctly distinguishes an empty existing file from a new file. Batch validation rejects empty/oversized batches and duplicate resolved paths (`src/proposal.rs:82-130`, `src/workspace.rs:480-517`).
- Batch acceptance validates every proposal before the write loop and attempts reverse-order recovery on a later operation failure. Rollback failures are included in the returned error rather than silently ignored (`src/batch.rs:35-82`).
- Checkpoints are bound to a canonical workspace hash, validate IDs and manifest format/version, cap ordinary manifest reads, compare post-checkpoint content before staging restoration, and restore only through a reviewable `EditBatch` (`src/checkpoint.rs:113-185`, `src/checkpoint.rs:201-229`). Creation and deletion restoration are represented explicitly.
- Agent and command events normally carry generations, and semantic responses carry path/revision information. Diagnostics access avoids holding the diagnostics lock while executing unrelated workspace tools (`src/app.rs:458-461`, `src/app.rs:650-654`, `src/agent.rs:327-332`).
- The documentation appropriately says Cargo is not a security sandbox and that multi-file application is transactional-with-rollback rather than truly atomic (`README.md:90-100`).

## Findings, ordered by severity

### 1. High — confirmed data-loss path: an open buffer bypasses disk staleness validation

**References:** `src/app.rs:53-73` (`EditorBatchIo::read`), `src/batch.rs:39-59` (`apply_batch`), `src/app.rs:857-950` (`accept_proposal`), `src/checkpoint.rs:85-95`; misleading guarantees at `README.md:79` and `README.md:96-100`.

For any open document, `EditorBatchIo::read` returns only the editor buffer and never reads disk. `apply_batch` therefore validates the buffer, after which `Workspace::write_file`/`delete_file` modifies disk.

A concrete sequence is:

1. A saved open file and its buffer both contain `old`.
2. Forge stages a proposal with base `old`.
3. Another editor, process, or already-running command changes disk to `external`; the Forge buffer remains `old`.
4. Acceptance sees the matching buffer and overwrites `external` with the proposal. A restore can similarly delete newer on-disk content.

The resulting checkpoint records the proposal's original `base`, not the overwritten `external` content, so it cannot recover that external work. This contradicts the statement that a change to “the open buffer or disk content” before acceptance is rejected and weakens the analogous checkpoint-restore guarantee.

**Focused fix:** validate both sources independently for every path: disk must match the staged base, and if a document is open its buffer must also match. If unsaved-buffer proposals are desired later, represent that explicitly rather than substituting the buffer for disk. Capture recovery information from the validated pre-write state.

**Required regressions:** stage against a saved open document, then externally modify and separately delete/recreate the file before acceptance; acceptance must perform no writes and preserve the external state. Cover both an ordinary edit and a deletion restore, with the changed file first and later in a multi-file batch. Add a mutation-between-validation-and-write test as well; validate-first alone still has an external-writer TOCTOU window.

### 2. High — confirmed generation reuse permits late events from an old workspace to match a new task

**References:** `src/app.rs:812-850` (`open_folder`), especially `src/app.rs:833-845`; `src/task.rs:51-56` and `src/task.rs:79-84`; acceptance checks at `src/app.rs:458-461` and `src/app.rs:650-654`; event effects at `src/app.rs:511-530` and `src/app.rs:655-683`.

`open_folder` replaces `AgentTask` with `Default`, resetting the generation to zero. The next agent turn or manually approved command can therefore reuse generation 1. A prior task commonly also used generation 1.

Although stopping first increments the old generation, a stopped agent can remain blocked in network/stream work and emit its eventual `Stopped` event later. Once the workspace has been reset and a new generation-1 task starts, that old envelope passes the equality check. Its messages can replace the new workspace's conversation and cancel the new UI task. A delayed old command result with a reused generation can likewise complete the new command state and inject output from the old workspace. The race requires delayed delivery, but the ABA identifier reuse is explicit in the code.

**Focused fix:** make operation IDs monotonic for the lifetime of the process; do not reset the counter on workspace changes. Prefer an operation ID plus workspace/session epoch in every envelope. Stop and join old work before switching where practical, and invalidate old channels rather than relying only on timing.

**Required regressions:** deliver an old generation-1 `Stopped`, `Finished`, and `CommandEvent` after switching workspaces and starting a new generation-1 operation; none may change new state. Include an old result arriving after the new result, not only before it.

### 3. High — confirmed command completion can hang outside timeout/cancel; drop cleanup is also at risk

**References:** `src/command.rs:335-355` (`execute_with_policy`), `src/command.rs:274-279` (`CommandHandle::drop`), process setup at `src/command.rs:292-324`; timeout claims at `src/app.rs:1401` and `README.md:83-84`.

The timeout and cancellation `select!` ends as soon as `child.wait()` finishes. Forge then awaits both output reader tasks without a deadline or cancellation branch. If a build script/test leaves a descendant alive with inherited stdout or stderr, the direct Cargo child can exit while a pipe remains open. Forge then waits indefinitely for EOF, no result event is emitted, and pressing Stop cannot interrupt this post-`select!` await.

Drop is a related **risk, not a reproduced leak**: `Drop` sets an atomic flag and immediately calls `shutdown_background`, but the child is not configured with `kill_on_drop(true)`. If the runtime is torn down before the cancellation future performs process-group termination, Cargo or its descendants can survive application exit.

**Focused fix:** apply deadline/cancellation ownership to the entire spawn/wait/drain operation, not only `child.wait()`. Define bounded behavior for inherited pipes, guarantee group cleanup on timeout/cancel/drop, and use explicit child ownership/`kill_on_drop` as a backstop. Avoid claiming timeout/cancel always terminates the group until these paths are covered.

**Required regressions:** let Cargo exit while a grandchild retains stdout/stderr, and assert a bounded result and reapable descendants. Separately drop `CommandHandle` during a running build/test and verify no process survives. The existing sleeping-build-script test (`tests/command_integration.rs:56-91`) covers only cancellation while the direct child is still running.

### 4. Medium — review/restore actions can mutate files during active agent or verification work

**References:** unguarded acceptance at `src/app.rs:857-951`; unguarded checkpoint staging at `src/app.rs:1320-1378`; verification start/result handling at `src/app.rs:578-603` and `src/app.rs:650-683`; conversation replacement at `src/app.rs:511-514` versus editor-event append at `src/app.rs:947-950`.

The toolbar and checkpoint review remain usable while `busy`/`Verifying`. A user can stage and accept a checkpoint restore while Cargo is running, changing the source after approval. The eventual output is then resumed into the agent as the verification result even though it may not describe the current files. Multi-file writes can also overlap command reads.

The same gap allows checkpoint acceptance while an agent turn is running. Acceptance appends an editor event to `self.conversation`, but the running agent later returns its older cloned history and `AgentEvent::Finished` replaces `self.conversation`, losing that acceptance event.

**Focused fix:** serialize review/restore acceptance with agent/command execution, or attach a workspace mutation revision to command results and mark/resume them as stale after any intervening edit. Conversation events need generation-aware merging rather than unconditional replacement.

**Required regressions:** attempt restore/accept during each busy state; verify either that the action is blocked or that stale output cannot be presented as verification of the new revision. Verify an editor event emitted during an agent turn survives the eventual `Finished` history.

### 5. Medium — diagnostic freshness is wrong across document incarnations, and non-Rust edits can stay pending forever

**References:** `src/diagnostics.rs:76-83`, `src/diagnostics.rs:119-139`; document versions restart at 1 in `src/document.rs:250-265`; restart handling at `src/lsp/mod.rs:230-238` and `src/app.rs:236-249`; Rust filtering only in `open_document` at `src/lsp/mod.rs:179-191`; actor filtering at `src/lsp/mod.rs:562-576`.

Two confirmed cases:

- Closing a document sets `current_version = None` but retains the published version and diagnostics. Reopening starts the document version at 1. If the prior publication was version 5, `Problem::pending` computes `5 < 1` as false, so old diagnostics are reported as fresh. Manual LSP restart also retains old publication state and reopens documents without first marking a new publication as required.
- `open_document` ignores non-`.rs` files, but `change_document` has no extension guard and records a current version. The actor has no open non-Rust document and drops the change, so no publication can clear that pending state. One edited text file can leave global Problems/agent `pending` true indefinitely.

**Focused fix:** distinguish document/server incarnations from monotonically increasing versions within one incarnation. Reset/epoch-tag publication freshness on reopen and restart, discard older/foreign-epoch publications, and apply the Rust-file guard consistently to open/change/save/close.

**Required regressions:** close/reopen after publication version 5, restart before new diagnostics arrive, receive an older publication after a newer one, and edit a non-Rust file while checking global `publication_pending`.

### 6. Medium — completion edits are not tied to their originating revision/request; same-revision responses can arrive out of order

**References:** `src/app.rs:300-327`, `src/app.rs:376-456`, especially `request_completion` at `src/app.rs:376-380` and checks at `src/app.rs:390-402`.

A completion response is checked against path/revision only when it arrives. Forge stores items and a cursor index, but not the response revision, request position, encoding, or a latest-request ID. If the user subsequently edits the buffer and the cursor index is again the stored value, `apply_completion` compares the **new** cursor revision with the **new** document revision and accepts stale LSP ranges. No comparison with the completion's original revision remains.

Also, two definition/hover/completion requests at different cursor positions in the same unchanged revision are both valid under `valid_semantic_origin`. An older response can overwrite a newer one. For completion, `completion_cursor` can describe request B while items came from request A.

**Focused fix:** retain a request token containing request ID, path, revision, cursor/position, and negotiated encoding with each response; accept only the latest request of that kind and reject application after any revision/cursor mismatch. Clear stale completion/hover state on edits and LSP restart.

**Required regressions:** apply a completion after an intervening edit, and deliver A/B responses in both orders at two cursor positions with the same revision. Test text edits, additional edits, and fallback insertion.

### 7. Medium — `stop_for_review` does not stop processing additional tool calls in the same model response

**References:** `src/agent.rs:299-390`; the one-proposal invariant is documented at `docs/ARCHITECTURE.md:126-128`.

The agent sets `stop_for_review` when it stages a proposal, batch, or command, but checks it only after iterating every tool call. A single assistant response can therefore stage multiple independent batches or commands. The UI queues every edit batch, while `AgentTask` retains only the last pending command. Multiple same-file proposals become stale after the first acceptance; multiple single-file edits bypass the intended coordinated-batch behavior.

**Focused fix:** enforce one blocking review/approval action per assistant response. Reject or explicitly mark later calls as not executed so tool history remains protocol-valid, rather than merely asking the model to stop.

**Required regression:** use a mocked stream containing multiple edit/command calls in one assistant message; assert one staged action, no execution of later tools, and a valid tool response for every model tool call.

### 8. Medium risk — checkpoint confidentiality depends on process umask and parent-directory permissions

**References:** `src/checkpoint.rs:49-58` and `src/checkpoint.rs:102-109`; file creation in `src/document.rs:324-351`.

Checkpoint manifests contain complete before/after source text. Directories use `create_dir_all` and new manifests ultimately use `fs::write`, with no explicit owner-only permissions. On Unix, new files/directories can therefore be group/world-readable under a permissive umask if parent directories are traversable. Plaintext storage is documented, but access control is not. This is platform/configuration-dependent, not a claim that every installation is exposed.

**Focused fix:** create checkpoint directories as 0700 and manifests as 0600 on Unix (and verify existing paths are suitable), or document and enforce an equivalent platform policy. Add a Unix permissions test and a test for checkpoint paths involving symlinks.

### 9. Low — rollback is best-effort, but tests and user-facing guarantees mostly cover only successful recovery

**References:** `src/batch.rs:54-80`; `src/app.rs:1443`; `README.md:79` and `README.md:98`; current tests at `src/batch.rs:151-168`.

The reverse-order algorithm is sound when each operation either fully succeeds or leaves its target untouched and when rollback succeeds. The code correctly reports rollback errors, but earlier writes can remain applied in that case, and no checkpoint is captured because acceptance returns an error. The UI/README wording is more categorical than the implementation. Existing tests do not exercise rollback of earlier creations/deletions or rollback failure itself.

**Focused fix/test:** describe rollback as best-effort and surface a persistent recovery report when it fails. Add stateful fault-injection tests for create-then-fail, delete-then-fail, failure while restoring each kind, and an external mutation between validation and write. Preserve the validated pre-write contents for manual recovery.

### 10. Low — two smaller protocol/schema defects

- **Unbounded LSP headers:** `src/lsp/protocol.rs:31-65` uses unbounded `read_line` for each header and does not cap header count/total bytes. The 16 MiB limit applies only to the body, so a faulty/compromised server can grow memory before a body limit is checked. Add bounded header reading and oversize-header tests; this is lower risk because the peer is the locally launched rust-analyzer.
- **Malformed `propose_edit` schema:** `src/agent.rs:662` declares `"type": "pathstring"` instead of `"string"`. Depending on model-side validation, this can degrade or reject the primary single-file edit tool. Correct it and validate all tool schemas rather than only checking for tool-name strings.

## Additional lifecycle risk/question

`LspHandle::stop` sends shutdown and immediately backgrounds runtime teardown rather than awaiting process exit (`src/lsp/mod.rs:230-238`). If a graceful shutdown response is processed, `Actor::handle_message` returns false (`src/lsp/mod.rs:679-686`), and the outer loop classifies `false` as an unexpected closed connection (`src/lsp/mod.rs:345-385`). This can produce a misleading failed status, and old-server status/diagnostic writes have no server epoch to keep them from racing a restart. This was not timing-reproduced; cover graceful stop, rapid restart, and drop with a fake LSP server and assert final status plus child reaping.

## Test gaps to prioritize

1. **ForgeApp-level deterministic tests.** Extract or test a small reducer around agent/command/review state so generations, busy states, conversation merging, and workspace switches can be tested without Ollama. Current live tests bypass this wiring.
2. **Open-buffer plus disk races.** Exercise the actual `EditorBatchIo`, including external modification, deletion, symlink replacement, dirty buffers, and mutation during application.
3. **Command descendants and teardown.** Cover inherited pipes after direct-child exit, timeout during output drain, cancellation during output drain, drop, and non-Unix behavior or explicit platform documentation.
4. **LSP incarnation/order cases.** Close/reopen, restart, stale/out-of-order diagnostics, non-Rust edits, graceful shutdown, and semantic responses with the same revision but different cursor/request IDs.
5. **Rollback matrix.** Earlier create/delete rollback, rollback failure, failed second operation with real filesystem fault injection where feasible, and verification that no checkpoint falsely describes recovered external content.
6. **Checkpoint safety.** Open dirty buffers, malformed/duplicate/escaping manifest paths, symlinked store paths, owner-only permissions, oversized/growing manifests, and concurrent capture IDs.
7. **Agent protocol robustness.** Multiple blocking tool calls in one response and schema validation. These do not require a live model.
8. **Cancellation/network bounds.** Agent streaming has no overall request/body deadline and checks cancellation only between received chunks (`src/agent.rs:398-455`); add stalled-stream tests so old tasks cannot remain blocked and contribute to generation-reuse races.

## Recommended next steps

1. Fix and regression-test the open-buffer/disk staleness bypass before relying on Accept All or checkpoint restore.
2. Make operation/workspace epochs non-reusable and serialize review/restore actions with agent and command execution.
3. Give commands end-to-end timeout/cancel/drop ownership, including descendants and output-drain completion.
4. Correct diagnostic incarnation tracking and bind completion/semantic results to exact request revisions and IDs.
5. Add the rollback/checkpoint failure-matrix tests, owner-only checkpoint storage, and the two small protocol fixes.
6. Re-run the 37 default tests, all six live integration tests, release build/startup smoke, and the new deterministic race/lifecycle tests. Update safety wording to match the resulting guarantees.

The next frequent-editor UX work should proceed only after items 1–3 are closed; items 4–5 should be part of the same short hardening milestone or explicitly scheduled before further agent automation.
