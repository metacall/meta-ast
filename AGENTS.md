# AGENTS.md

Project instructions for coding agents working in `meta-ast`.

## Verification commands

Run these before opening or updating a PR (CI enforces all of them):

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo clippy --no-default-features -- -D warnings
cargo clippy --features watch -- -D warnings
cargo clippy --features metacall-deploy -- -D warnings
cargo nextest run --all-features
cargo test --no-default-features
cargo deny check
```

Snapshot updates (when extraction output changes intentionally):

```bash
cargo insta test --all-features
cargo insta review
```

Commit accepted `.snap` files; never commit `.snap.new`.

Benchmarks (4 suites in `benches/`: `pipeline`, `graph`, `incremental`, `deploy`):

```bash
cargo bench --all-features
```

## Before starting work

- Check existing open issues and PRs before writing code to avoid duplicating or colliding with in-flight work.
- Discuss scope with maintainers on an issue before opening a PR. Link the approved `ready` issue (`Fixes #N`) in the PR description.
- Use Conventional Commits (`type(scope): summary`, e.g. `fix(workspace): ...`, `refactor(graph): ...`).

## Core patterns and invariants

Keep these contracts intact across all changes:

- `src/model/` has zero internal crate imports. Public enums (`LangId`, `SymbolKind`, `Visibility`, `Severity`, `DefaultVisibility`) stay `#[non_exhaustive]`.
- `FileId`, `SymbolId`, and `SnapshotId` (`src/model/ids.rs`) are `NonZeroU32` newtypes generated via `define_id_type!` with 1-based `IdGenerator` (`u32::MAX - 1` capacity; `0` is the `NonZeroU32` niche).
- Language dispatch (`src/language/`) is static: `LangId` (`src/model/mod.rs`) is `#[repr(usize)]` dense `0..LangId::COUNT` so `lang as usize` indexes the thread-local parser pool (`src/parser/`). `spec_for` maps exhaustively to `const LanguageSpec`, and `ImportResolver` uses enum dispatch with no trait objects on the hot path.
- Recoverable per-file issues (parse errors, query failures, unreadable or oversized files) produce `Diagnostic` entries so partial AST extraction continues. Structural or fatal failures return typed `meta_ast::Error` (`thiserror`). `anyhow` is restricted to the `cli` boundary (`src/interface/`, `src/main.rs`).
- Propagate errors explicitly with `Result`/`Option`. Avoid `unwrap()` outside tests or proven invariants (comment why if used).
- Feature gates stay isolated: `--no-default-features` must build without `cli` deps (`anyhow`, `clap`, `webbrowser`, `tracing-subscriber`, `yaml_serde`), and `watch` and `metacall-deploy` stay strictly behind their features.
- Never call `std::fs::canonicalize` or `dunce::canonicalize` on workspace roots. Symlink resolution breaks macOS `/var` -> `/private/var` overlay URI matching and fails on missing roots. Reuse `crate::input::simplified_path` and lexical normalization, and keep Windows `/` vs `\` parity between `Workspace` and `pipeline::analyze_graph`.
- `.meta-ast/<xx>/<62-hex>` (`src/cache/`) stores versionless `postcard` + `blake3` entries gated by `BUILD_STAMP` (`layout=N`) and written with `write_atomic_unsynced`. Bump `layout` whenever any cached struct changes. Never persist raw source text or numeric `SymbolId`s.
- Graph invariants (`src/graph/`): `FlattenedScopeCache` resolves names nearest-first (own file > direct same-language import > transitive > cross-language). Edge deduplication keeps the maximum finite confidence per `(src, dst, edge_kind)`. Tarjan SCC runs on dependency/reference edges only, never ownership edges.
- Comments explain why, never what. Delete stale comments when touching code.

## Adding a new language

1. Add a `LangId` variant in `src/model/mod.rs` and update `LangId::COUNT`, `LangId::all()`, `Display`, and `FromStr`. Keep enum variants dense.
2. Add the `tree-sitter-*` grammar crate to `Cargo.toml`.
3. Create `src/language/<lang>.rs` with a `const LanguageSpec` (extensions must not collide with existing specs, enforced by unit test).
4. Wire the variant into `spec_for`, `ImportResolver`, and all exhaustive `match` arms.
5. Add fixtures under `tests/fixtures/<lang>/` (functions, classes/types, nesting, syntax-error recovery) and a `*_insta_snapshot` unit test.
6. Update `docs/src/STRUCTURE.md`, `docs/src/specs/symbol-extraction.md`, and `docs/src/specs/requirements.md` in the same PR.

## Documentation policy

When changing any public schema, CLI flag, graph invariant, or language pack, update the matching doc in the same PR:

- `docs/src/ARCHITECTURE.md`: pipeline stages, component boundaries, incremental model
- `docs/src/STRUCTURE.md`: module tree, data structures, cache layout
- `docs/src/DEPLOY.md`: `metacall-deploy` scanner, pods, mesh manifests
- `docs/src/specs/`: requirements, graph model, symbol extraction contracts
- `CONTRIBUTING.md`: human contributor guide, PR process, release flow
