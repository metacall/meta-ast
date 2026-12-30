# Architecture

## 1. Design goals

- Standalone-first static analysis (no runtime execution).
- Deterministic and resilient extraction under partial syntax errors.
- Incremental-by-design workflow for watch/update scenarios.
- Language-agnostic core; MetaCall deployment support is an opt-in feature.

## 2. High-level pipeline

1. Source discovery and language detection.
2. Tree-sitter parse per file.
3. Query-based symbol extraction per language pack.
4. Intermediate symbol model normalization.
5. Dependency graph construction (initial node + file edges).
6. Import path resolution via stateful resolvers (`ImportResolver` enum in `language/import_resolver.rs`, mapping import strings to file paths/IDs without trait-object allocations).
7. Cross-file reference resolution via `FlattenedScopeCache` (DFS the import graph once per file, then O(1) scope lookups).
8. SCC analysis (Tarjan) and Deployment Unit annotation.
9. Output emission (JSON, YAML under `cli`, or interactive HTML dashboard).
10. _(Requires `metacall-deploy` feature)_ Post-pass MetaCall call-site scanning (`scan_extractions`), client-call edge projection (`apply_client_calls`), pod partitioning, dependency resolution from lockfiles, pod-and-mesh manifest generation, and CI fairness checking. See [DEPLOY.md](DEPLOY.md).

## 3. Component boundaries

- **Input layer:** path discovery, filtering, language routing.
- **Parser layer:** Tree-sitter parser lifecycle and tree ownership.
- **Extractor layer:** language-specific query packs and capture mapping.
- **Model layer:** normalized symbol/domain structs (`LangId`, `Diagnostic`, `Severity`, `Symbol`, `FileExtraction`) with zero internal crate imports.
- **Graph layer:** directed graph assembly + SCC algorithms. External dependencies (stdlib, third-party packages) that are referenced but not part of the project are represented as `ExternalNode` entries (`graph/node.rs:85`), carrying the raw import path and language. They appear in the graph but have no file-backed symbol data.
- **Pipeline layer:** full graph analysis orchestration (`pipeline.rs`).
- **Resolver layer:** cross-file reference resolution via `FlattenedScopeCache` (`graph/resolver.rs`).
- **Output layer:** serialization (`OutputFormat::Yaml` under `cli`) and optional adapters.
- **Workspace & cache layer:** `Workspace` (`workspace.rs`) orchestrating incremental extraction, graph assembly, and the versionless content-addressed `postcard` cache (`cache/store.rs`, `.meta-ast/<xx>/<62-hex>`).
- **Interface layer** _(default feature: `cli`)_: CLI entry, commands, and diagnostic reporting.
- **Deploy layer** _(feature-gated: `metacall-deploy`)_: Post-pass call-site scanner (`scanner.rs`), client-call resolution (`client_call.rs`), pod partitioning via Union-Find over same-language edges (`pod.rs`), cross-language SCC cut detection and oversized-pod rebalancing (`cut.rs`), per-language external dependency resolution from lockfiles and manifests (`dependency.rs`), pod manifest generation (`manifest.rs`), Function Mesh annotation (`mesh.rs`), and CI fairness checking for RPC-converted cut edges (`check.rs`). See [DEPLOY.md](DEPLOY.md).

Detailed module layout, data structures, and dependency direction are defined in `STRUCTURE.md`.

## 4. Data contracts (summary)

Primary symbol extraction output:

- `funcs`
- `classes`
- `objects`

Static extensions:

- `source_range`
- `docstring` (where available)

Deploy output _(feature-gated: `metacall-deploy`)_:

- `metacall.pods.json` - pod manifest with per-pod deployments, inter-pod edges, dependency lists, and AST node metrics
- `metacall.mesh.json` - Function Mesh topology annotation with SCC-derived deployment units and cross-language call-site attribution

See [DEPLOY.md](DEPLOY.md) for schema details and the call site scanner reference.

Detailed graph contract is defined in `specs/graph-model.md`.

## 5. Error handling model

- Parse errors are recoverable when Tree-sitter yields partial trees.
- Extraction errors are scoped to file/language unit where possible.
- Library APIs return typed `thiserror` `meta_ast::Error`; the `cli`-gated CLI boundary wraps errors in `anyhow::Result` and downcasts `Error::Config` / `Error::Diagnostics` for exit codes and JSON output.
- Unresolvable Cross-Language Call Sites (dynamic tag/path arguments) are annotated as low-confidence entries in the Mesh Annotation, not silently dropped.
- Fatal process-level errors are reserved for invalid configuration or unrecoverable IO/system failures.

## 6. Incremental analysis model

- Baseline mode: re-parse changed file and recompute the full graph.
- Optimized mode: apply `InputEdit` + changed range reduction (planned, benchmark-triggered).

**Current status:** Incremental re-analysis (`Workspace`, `WorkspaceOptions`, `Overlay`, `ChangeSet`, `CacheStore`, BLAKE3 `Fingerprint` caching) lives in the core library and is always enabled. The `watch` feature flag (`--features watch`) adds only the OS debounced watcher (`watch::run_watch`, via `notify` + `notify-debouncer-mini`):

- `Workspace::update()` - testable incremental pass. It reads the filesystem, reuses RAM and content-addressed `.meta-ast/` entries, and numbers files in path order.
- `run_watch()` - debounced OS-level watcher loop (feature: `watch`). Changes to watched `.ignore`, `.gitignore`, or `.git/info/exclude` files trigger rediscovery regardless of the selected source languages.
- BLAKE3 cryptographic content-hash fingerprinting (`Fingerprint([u8; 32])`) for change detection.
- Cached `Arc<FileExtraction>` per file: zero-allocation pointer sharing for unchanged files; graph rebuilt from scratch each tick (graph + SCC rebuild is sub-ms).
- CLI integration via `meta-ast graph <path> --watch [--watch-debounce <ms>]`.

The `InputEdit` / changed-range narrowing optimization is deferred per RFC 0003.

Parallel parse + extract uses rayon per-file; graph assembly is sequential. See `STRUCTURE.md` section 5 for pipeline phase details.

## 7. Output formats

The CLI emits JSON or YAML for programmatic consumers, plus a self-contained HTML dashboard for visual inspection.

- **JSON / YAML:** Controlled by the `-f, --format` flag. JSON is the default; `--format yaml` switches to YAML.
- **HTML dashboard:** Activated with `--html`, producing a single `.html` file with a vendored Cytoscape.js bundle so it renders offline. Passing `--open` also launches the browser.
- **Language Filter:** Restrict analysis to one language with `-l, --language <lang>`.

The dashboard turns SCC analysis into something you can actually see. Nodes in cyclic clusters (co-deployment required) are colored red. Independent Deployment Units are green. This is the difference between "your code has cycles" and "here is the exact knot you need to untangle before you can split this into independent mesh units."

## 8. Compatibility and integration

- `default = ["cli"]` enables the `meta-ast` binary, `interface`, `OutputFormat::Yaml`, `anyhow`, `clap`, `webbrowser`, and `tracing-subscriber`; `--no-default-features` keeps library builds lean.
- Optional integration layers (`metacall-deploy`, `watch`) are feature-scoped. `metacall-deploy` is implemented (see [DEPLOY.md](DEPLOY.md)). C ABI is planned.
- Discussion and contributions: [Discord](https://discord.gg/VvSZRsBK)
