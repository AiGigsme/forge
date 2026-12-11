# Converting a project to Rust — advice

Short answer: **Forge can analyze any project today, but “convert it all to Rust” is usually the wrong unit of work.** Convert by slice behind a stable boundary (strangler fig), not in one big-bang rewrite.

## What the Analyzer tells you first

Run **Analyze** and read the Rust conversion snapshot:

- Source lines/files by language — where the mass actually is
- Manifests present (Cargo, npm, pip, Go, Maven…)
- Test-looking files and test signals — is there a safety net?
- Native/binary assets (images, libraries, archives) — these need an FFI/bundling plan, not a rewrite
- Parse errors and long declarations — complexity hotspots that will dominate porting effort

Languages with no Forge language server yet (Python/JS/TS today) still get syntax highlighting and structural metrics; only Rust gets full diagnostics/navigation.

## When Rust is a good target

Strong fit:

- CLI tools, parsers, compilers, data pipelines, servers/APIs
- Performance-sensitive cores (search, indexing, codecs, simulation)
- Systems/embedded and WebAssembly backends
- Anything needing a single fast native binary

Weak fit / keep the incumbent:

- Pixel-level UI frontends and design-heavy web apps
- Quick glue scripts and dynamic plugin ecosystems
- Thin wrappers over a framework that already does the hard part

## Recommended conversion path

1. **Freeze behavior first.** Add characterization/golden tests around the slice you will port. A rewrite without tests is a behavior lottery.
2. **Pick a leaf slice.** Pure logic with clear inputs/outputs: a parser, pricing rule, protocol codec, search indexer. No UI, no I/O.
3. **Port tests first, then code.** Translate the characterization tests to Rust (`cargo test` is your verification loop in Forge: propose batch → review diff → checkpoint → approved `cargo check`/`cargo test`).
4. **Keep a boundary.** Old code calls Rust via CLI/subprocess, IPC, HTTP, or FFI. Define the contract in the old language's tests.
5. **Port adapters next.** Filesystem, network, and database edges after the pure core is green.
6. **Move the shell last.** CLI entrypoint or service host; keep the old UI until the Rust core is boring and proven.
7. **Delete slice by slice.** Each deletion is a reviewed batch with a checkpoint, so rollback stays cheap.

## Effort drivers to estimate from the report

- Total lines in the target slice (not the whole repo)
- Test coverage/signals in that slice
- Native dependencies and OS-specific code
- Concurrency/async model differences (your biggest semantic risk)
- Error-handling and cancellation semantics
- Binary assets and generated code

## Anti-patterns

- Big-bang rewrite of the whole repository
- Translating line-by-line syntax instead of behavior
- Rewriting the UI at the same time as the core
- Letting the agent port files without characterization tests
- Ignoring `unsafe` FFI surface area until the end

## What Forge computes for you

The Analyzer's **Core Rust conversion plan** ranks candidate first slices deterministically (leaf/low-coupling, right-sized, test-backed files score highest; entry points, generated code, and parse-error files are deprioritized). It also lists blockers (no tests, parse errors, native assets, no `Cargo.toml` yet) and a sequenced strangler-fig plan. Treat the ranking as a starting hypothesis — confirm the slice boundary by reading the code before committing.

## Forge workflow for a port

1. Run Analyzer; pick the smallest valuable slice.
2. Ask the agent to propose the Rust port as a `propose_batch` (new crate/module + translated tests).
3. Review diffs, accept (checkpoint captured), then **Run Checks / Run Tests** through the approval flow.
4. Fix compiler/test failures with `get_diagnostics` + verification output in the loop.
5. Repeat slice by slice; delete the old implementation only after the Rust path is green.
