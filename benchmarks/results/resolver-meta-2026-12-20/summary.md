# Resolver Metadata & `ts_export_graph` Compaction Interleaved A/B Benchmark

- **Corpus**: `GitPulse@fbfaa116e` (5112 files, 153824 symbols, 581009 edges)
- **Schedule**: ABBA interleaved, n=4 rounds per arm
- **Edited file (`inc2`)**: `src/status.ts` (1-file local-helper edit, `delta_index_used: true` on all runs)
- **Parity**: Identical cold counts, `inc2` counts, and query outputs across all rounds and both arms.

| Metric | Arm A (baseline `06a94bd2c`) median | Arm B (candidate) median | Delta (B - A) |
| --- | ---: | ---: | ---: |
| `cold_peak_rss_mib` | 5473.655 | 5442.065 | -31.590 |
| `cold_wall_s` | 172.808 | 170.38 | -2.428 |
| `inc2_peak_rss_mib` | 2499.015 | 2497.53 | -1.485 |
| `inc2_wall_s` | 34.135 | 34.08 | -0.055 |
| `resolver_sidecar_bytes` | 62184724.0 | 59440450.0 | -2744274.000 |
| `cold_query_ms` | 3379.945 | 3640.415 | +260.470 |
| `inc2_query_ms` | 2061.755 | 2068.325 | +6.570 |
