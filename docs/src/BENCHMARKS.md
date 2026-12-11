# Benchmarks

Measured with [criterion](https://github.com/japaric/criterion.rs) on `devvm`
(`x86_64` Linux, `[profile.bench]` `opt-level = 3`, `lto = true`,
`--all-features`) on 2026-12-11 using `--warm-up-time 1 --measurement-time 2 --sample-size 20 --noplot`.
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
| extract/python_fixtures | 571.84 µs |
| extract/javascript_fixtures | 11.637 ms |
| extract/rust_fixtures | 14.587 ms |
| extract/go_fixtures | 425.61 µs |
| extract/c_fixtures | 318.94 µs |
| extract/cpp_fixtures | 346.87 µs |
| extract/typescript_fixtures | 355.83 µs |
| extract/tsx_fixtures | 341.04 µs |
| extract/mixed_fixtures | 2.4223 ms |
| extract/all_fixtures | 22.412 ms |

## Graph

Graph construction, scope cache building, Tarjan SCC, edge deduplication, and node lookup:

| Benchmark | Median |
|---|---|
| scope_cache_build/64 | 368.92 µs |
| scope_cache_build/256 | 3.9190 ms |
| scope_cache_build/1024 | 58.865 ms |
| graph_construction_linear/1000 | 434.46 µs |
| scc_acyclic_chain/1000 | 81.886 µs |
| scc_single_cycle/1000 | 52.584 µs |
| scc_multiple_cycles/100_cycles | 15.257 µs |
| scc_dense_graph/200 | 321.07 µs |
| edge_deduplication/10000_duplicates | 524.79 µs |
| node_lookup/10000 | 9.3128 µs |
| full_pipeline/python_extraction_to_scc | 556.15 µs |
| ownership_graph_only/5000 | 1.0903 ms |
| postbuild_edge_normalization/1000 | 9.8097 µs |

## Graph export

| Benchmark | Median |
|---|---|
| datagraph_export/1000 | 637.49 µs |
| datagraph_pipeline/python_to_datagraph | 558.37 µs |

## Incremental re-analysis

Cold `analyze_graph` vs warm `incremental_reanalyze` after a single-file change:

| Benchmark | Median |
|---|---|
| incremental/cold_analyze_graph | 1.9175 ms |
| incremental/warm_incremental_reanalyze_single_change | 897.53 µs |

## Deploy call-site scanner

JavaScript call-site scanning (`metacall-deploy`):

| Benchmark | Median |
|---|---|
| scan_javascript/500 | 1.4640 ms |
| scan_javascript/2000 | 5.7306 ms |
| scan_javascript/8000 | 24.982 ms |
