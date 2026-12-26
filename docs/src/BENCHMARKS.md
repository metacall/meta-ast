# Benchmarks

Measured with [criterion](https://github.com/japaric/criterion.rs) on `devvm`
(`x86_64` Linux, `[profile.bench]` `opt-level = 3`, `lto = true`,
`--all-features`) on 2026-12-26 using `--warm-up-time 1 --measurement-time 2 --sample-size 20 --noplot`.
Note `[profile.release]` uses `opt-level = "z"` and `panic = "abort"` for binary size, while benchmarks run with `opt-level = 3`.

Raw criterion reports are uploaded as CI artifacts from
`.github/workflows/benchmark.yml`. To reproduce locally:

```bash
cargo bench --all-features
```

## Pipeline (extraction)

End-to-end extraction across the per-language fixture suites:

| Benchmark | Median |
|---|---|
| extract/python_fixtures | 258.53 µs |
| extract/javascript_fixtures | 11.284 ms |
| extract/rust_fixtures | 14.294 ms |
| extract/go_fixtures | 220.01 µs |
| extract/c_fixtures | 164.19 µs |
| extract/cpp_fixtures | 176.40 µs |
| extract/typescript_fixtures | 178.35 µs |
| extract/tsx_fixtures | 201.12 µs |
| extract/mixed_fixtures | 978.56 µs |
| extract/all_fixtures | 18.527 ms |

## Graph

Graph construction, scope cache building, Tarjan SCC, edge deduplication, and node lookup:

| Benchmark | Median |
|---|---|
| scope_cache_build/64 | 167.51 µs |
| scope_cache_build/256 | 818.62 µs |
| scope_cache_build/1024 | 3.2674 ms |
| graph_construction_linear/1000 | 445.50 µs |
| scc_acyclic_chain/1000 | 81.492 µs |
| scc_single_cycle/1000 | 52.582 µs |
| scc_multiple_cycles/100_cycles | 14.941 µs |
| scc_dense_graph/200 | 319.71 µs |
| edge_deduplication/10000_duplicates | 530.09 µs |
| node_lookup/10000 | 9.2699 µs |
| full_pipeline/python_extraction_to_scc | 255.09 µs |
| ownership_graph_only/5000 | 1.1704 ms |
| postbuild_edge_normalization/1000 | 9.6383 µs |

## Graph export

| Benchmark | Median |
|---|---|
| datagraph_export/1000 | 635.75 µs |
| datagraph_pipeline/python_to_datagraph | 278.07 µs |

## Incremental re-analysis

Cold `analyze_graph` vs warm `Workspace::update` after a single-file change:

| Benchmark | Median |
|---|---|
| incremental/cold_analyze_graph | 1.8750 ms |
| incremental/warm_workspace_update_single_change | 763.48 µs |

## Deploy call-site scanner

JavaScript call-site scanning (`metacall-deploy`):

| Benchmark | Median |
|---|---|
| scan_javascript/500 | 1.4297 ms |
| scan_javascript/2000 | 5.6994 ms |
| scan_javascript/8000 | 24.151 ms |
