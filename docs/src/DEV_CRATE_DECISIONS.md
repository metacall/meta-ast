# Crate Decisions

## 1. Decision principles

- Correctness and stability over novelty.
- Keep runtime dependencies minimal for CLI/library users.
- Use ecosystem-standard crates with strong maintenance signals.

## 2. Selected crates by concern

### Parsing

- `tree-sitter` + language crates (`c`, `cpp`, `go`, `javascript`, `python`, `ruby`, `rust`, `typescript`)
- Rationale: robust incremental parsing and grammar-level extraction.
- Language crates provide battle-tested queries and node definitions.

### Graph and SCC

- `petgraph`
- Rationale: mature directed graph algorithms and built-in Tarjan SCC.

### Serialization and URIs

- `serde`, `serde_json`, `postcard`, `url`, `yaml_serde` (optional under `cli`)
- Rationale: standard JSON contracts, compact binary serialization (`postcard`) for the content-addressed `.meta-ast/` cache, `file://` URI handling, and optional YAML emission.

### CLI and watch

- `clap` (optional under `cli`), `notify`, `notify-debouncer-mini` (both optional under `watch`), `blake3`
- Rationale: CLI ergonomics, OS file events for watch mode, and deterministic BLAKE3 content hashing for incremental extraction reuse.

### Parallelism

- `rayon`
- Rationale: data-parallel file processing with work-stealing. A thread-local pool of `Parser` instances (`thread_local!`) enables safe parallel parse + extract per-file without non-`Sync` parser contention.

### Filesystem

- `ignore`, `dunce`
- Rationale: gitignore-aware file walking (respecting `.gitignore` and `.ignore` files) and stripping Windows `\\?\` verbatim path prefixes via `dunce::simplified` without symlink canonicalization.

### Browser

- `webbrowser` (optional under `cli`)
- Rationale: auto-open HTML dashboard in the user's default browser.

### Logging and tracing

- `tracing`, `tracing-subscriber` (optional under `cli`)
- Rationale: structured diagnostics in library code without forcing a subscriber on library consumers.

### Error handling

- `thiserror` (library errors), `anyhow` (optional under `cli`, CLI boundary)
- Rationale: explicit typed `meta_ast::Error` in library APIs plus contextual propagation in CLI commands while keeping `--no-default-features` free of `anyhow`.

## 3. Development dependencies

- `insta` - snapshot testing for JSON output contracts.
- `criterion` - benchmark gating (`pipeline`, `graph`, `incremental`, and `deploy`).
- `proptest` - property-based graph contract tests.
- `tempfile` - isolated filesystem fixtures for integration testing.

## 4. Feature flags

- `default` - enables `cli` so bare builds produce the `meta-ast` binary.
- `cli` - enables `anyhow`, `clap`, `webbrowser`, `tracing-subscriber`, `yaml_serde`, `interface`, and `OutputFormat::Yaml`.
- `watch` - debounced file-system watch mode with OS file notifications (`notify`, `notify-debouncer-mini`).
- `metacall-deploy` - deploy post-pass scanner, client-call edge resolver, and pod/mesh manifest generators.

## 5. Recommended additions

- `cbindgen` - C ABI header generation when ABI phase begins.

## 6. Alternatives and trade-offs

- Graph: custom adjacency maps can be faster but increase maintenance cost.
- CLI: smaller parsers reduce binary size but lose feature depth.
- JSON: high-performance serializers are unnecessary before proven bottleneck.
- Parallelism: crossbeam scopes are an alternative but rayon's work-stealing is better suited for file-level data parallelism.
- Language dispatch: trait objects allow runtime plugins but lose compile-time completeness checking; enum dispatch chosen (see `STRUCTURE.md`).

## 7. Risk register

- Grammar drift risk (low): mitigate with fixtures + snapshots.
- Watch-mode debounce edge cases (low): mitigate with integration tests.
- Over-scoping optional sinks (medium): keep feature-gated.

## 8. Policy

Crate upgrades that affect behavior must include:

1. CI pass on all platforms.
2. Snapshot/fixture update.
3. Documentation update in this file and `specs/symbol-extraction.md`.
