<div align="center">
  <img src="docs/src/assets/metast.png" alt="meta-ast logo" width="400">
  <p align="center">standalone static analysis and dependency graph generator for polyglot source trees</p>
</div>

[![GSoC 2026 - MetaCall](https://img.shields.io/badge/GSoC_2026-MetaCall-blue)](https://summerofcode.withgoogle.com/)
[![crates.io](https://img.shields.io/crates/v/meta-ast)](https://crates.io/crates/meta-ast)
[![docs](https://img.shields.io/badge/docs-metacall.github.io%2Fmeta--ast-4d76ae)](https://metacall.github.io/meta-ast/)
[![CI](https://github.com/metacall/meta-ast/actions/workflows/ci.yml/badge.svg)](https://github.com/metacall/meta-ast/actions/workflows/ci.yml)

`meta-ast` parses polyglot trees with tree-sitter across 9 languages (Python, JavaScript, TypeScript, TSX, C, C++, Rust, Go, Ruby), normalizes declarations into one symbol model, resolves cross-file imports and references, and runs Tarjan SCC to isolate cyclic clusters from deployable units. built under Google Summer of Code 2026 for MetaCall by Khaled Alam ([final report](docs/src/FINAL_REPORT.md)).

## features

- extracts symbols, imports, references, visibility, signatures, and docstrings across 9 languages in parallel with rayon (`18.5 ms` across all language fixtures on `devvm`) and recovers partial ASTs on syntax errors
- builds one cross-file dependency graph with confidence-weighted edges, Tarjan SCC cycle clusters, and content-addressed `.meta-ast/` cache persistence (`postcard` + `blake3`)
- renders JSON, YAML, and a self-contained offline Cytoscape HTML dashboard (`--html`) with CI exit gates (`--fail-on error|warning|never`)
- runs incremental BLAKE3 re-analysis via `Workspace` (`763 µs` warm single-file update vs `1.88 ms` cold) plus optional debounced watch mode (`--features watch`)
- generates MetaCall pod manifests (`metacall.pods.json`), Function Mesh annotations (`metacall.mesh.json`), lockfile-resolved dependencies, and `--check` validation (`--features metacall-deploy`)
- ships as a CLI binary (`cargo install meta-ast`) or lean Rust library (`--no-default-features` drops CLI crates)

## install

`default = ["cli"]` keeps bare installs working as a binary, and `--no-default-features` strips `anyhow`, `clap`, `webbrowser`, `tracing-subscriber`, and `yaml_serde` for lean library builds.

```bash
# CLI binary
cargo install meta-ast

# CLI with deploy manifests and watch mode
cargo install meta-ast --all-features

# Library consumer without CLI dependencies
cargo add meta-ast --no-default-features

# Build from source
git clone https://github.com/metacall/meta-ast.git
cd meta-ast && cargo build --release --all-features
```

## commands

### inspect

extracts functions, classes, objects, methods, structs, traits, enums, and constants with visibility, signatures, and docstrings into JSON or YAML. exits `0` when clean, `1` when diagnostics trip `--fail-on error|warning|never`, and `2` on invalid flags or configuration.

```bash
meta-ast inspect <path> [-l python] [-f json|yaml] [-o out.json]
```

![inspect demo](docs/src/assets/gifs/meta-ast-intro.gif)

### graph

resolves cross-file imports (`go.mod`, node directory indexes, relative imports) and identifier references, deduplicates parallel edges by max confidence, and computes Tarjan SCCs. `--html` emits an offline Cytoscape dashboard with the bundle vendored directly inside the HTML file.

```bash
meta-ast graph <path> [-l rust] [-f json|yaml] [-o graph.json]
meta-ast graph <path> --html [--open]
```

![graph demo](docs/src/assets/gifs/meta-ast-graph.gif)

### watch

watches the checkout with a debouncer and runs incremental re-analysis per tick, hashing files with BLAKE3 so unchanged files reuse cached `Arc` extractions (`763 µs` warm single-file update vs `1.88 ms` cold on `devvm`).

```bash
meta-ast graph <path> --watch [--watch-debounce 100] --html -o graph.html
```

![watch demo](docs/src/assets/gifs/meta-ast-watch.gif)

### deploy

runs `scan_extractions` and `apply_client_calls` as post-passes on the analyzed graph, resolves lockfile dependencies, partitions files into pods with Union-Find, detects cross-language SCC cuts, and writes `metacall.pods.json` and `metacall.mesh.json`. `--check` fails CI if a cut misses its RPC stub. full schema and scanner rules live in [docs/src/DEPLOY.md](docs/src/DEPLOY.md).

```bash
meta-ast deploy <path> [-f json|yaml] [-o ./out]
meta-ast deploy <path> --check
```

![deploy demo](docs/src/assets/gifs/meta-ast-deploy.gif)

## feature flags

| feature | default | scope |
| --- | --- | --- |
| `cli` | yes | `meta-ast` binary, `interface` commands, `OutputFormat::Yaml`, browser open, CLI deps |
| `watch` | no | OS file-system watcher (`watch::run_watch`) for `meta-ast graph --watch` |
| `metacall-deploy` | no | MetaCall call-site scan, client-call edge pass, pod/mesh manifests |

## documentation

published site: [metacall.github.io/meta-ast](https://metacall.github.io/meta-ast/).

| document | contents |
| --- | --- |
| [docs/src/ARCHITECTURE.md](docs/src/ARCHITECTURE.md) | pipeline stages, component boundaries, error model, incremental design |
| [docs/src/STRUCTURE.md](docs/src/STRUCTURE.md) | module tree, layer dependencies, ID/cache schemas, dependencies |
| [docs/src/DEPLOY.md](docs/src/DEPLOY.md) | deploy scanner, client-call post-pass, pod cuts, `--check` policy |
| [docs/src/BENCHMARKS.md](docs/src/BENCHMARKS.md) | criterion medians (`pipeline`, `graph`, `incremental`, `deploy`) |
| [docs/src/DEMO.md](docs/src/DEMO.md) | recorded CLI walkthroughs |
| [docs/src/ROADMAP.md](docs/src/ROADMAP.md) | completed phases and post-v1 work |
| [docs/src/DEV_CRATE_DECISIONS.md](docs/src/DEV_CRATE_DECISIONS.md) | crate choices, feature flags, trade-offs |
| [docs/src/specs/](docs/src/specs/) | requirements, graph model, symbol extraction, traceability |
| [docs/src/adr/](docs/src/adr/) & [docs/src/rfcs/](docs/src/rfcs/) | architecture decision records and design RFCs |
| [CONTRIBUTING.md](CONTRIBUTING.md) | build, test, and PR workflow |
| [AGENTS.md](AGENTS.md) | commands, invariants, and guidelines for coding agents |

## license

Apache License, Version 2.0. see [LICENSE](LICENSE).
