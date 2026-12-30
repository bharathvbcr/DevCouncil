# Cold Build A/B: Pre-index `names_with_unexported`, Decouple `GlobalCandidateCache` Locking, LPT + Overlapped Chunk Loading

- **Corpus**: Frozen `GitPulse@ff8eefbd2` (`git archive`, 6,315 tracked files, 6,138 indexed files, 189,673 symbols, 758,429 edges, 1,495,560 unresolved calls)
- **Harness**: `python3 benchmarks/cold_build_ab.py --rounds 4` (interleaved ABBA schedule `[[a,b], [b,a], [b,a], [a,b]]`, `n=4` per arm)
- **Arms**:
  - `a` (baseline): `DevCouncil@464a545aa` (release build, sha256 `7dbc337f...`)
  - `b` (candidate): branch `stitch/preindex-unexported-decouple-candidate-lock-jm0-cfdeb29d-f3d3-4251-9f17-616c9b994062` (release build, sha256 `fea0f679...`)
- **Historical reference**: `DevCouncil@b568b74c6` (`phase1-metrics-b568b74c6.json`, `n=4` A/A noise floor `-1.11%`, spread `1.39%`, `163.52 s` min total wall, `54.14 s` med `resolve`, `2,352.72 MiB` med peak RSS)

## Results (`n = 4` per arm)

| Metric | Baseline (`a`) min / med / max | Candidate (`b`) min / med / max | Delta (min) | Delta (med) |
| --- | --- | --- | --- | --- |
| Total wall (`wall_s`) | `162.43 s` / `165.83 s` / `167.97 s` (spread `3.41%`) | **`157.48 s`** / **`162.09 s`** / `163.80 s` (spread `4.02%`) | **`-4.96 s` (`-3.05%`)** | **`-3.74 s` (`-2.25%`)** |
| Resolve (`resolve_s`) | `57.61 s` / `58.13 s` / `59.30 s` | **`51.62 s`** / **`52.82 s`** / `53.45 s` | **`-5.98 s` (`-10.39%`)** | **`-5.31 s` (`-9.13%`)** |
| Resolver index (`resolver_index_s`) | `11.03 s` / `11.33 s` / `12.63 s` | `11.34 s` / `11.58 s` / `13.32 s` | `+0.31 s` | `+0.25 s` |
| Peak RSS (`peak_rss_kib`) | `2,358.04` / `2,362.55` / `2,371.65 MiB` | `2,406.38` / `2,408.81` / `2,417.76 MiB` | `+48.34 MiB` (`+2.05%`) | `+46.26 MiB` (`+1.96%`) |
| Store size (`store_bytes`) | `769,507,328 B` (`733.86 MiB`) | `769,507,328 B` (`733.86 MiB`) | `0 B` | `0 B` |

Compared against `DevCouncil@b568b74c6` (`163.52 s` min total wall, `54.14 s` med `resolve`), candidate achieves **`-6.04 s` (`-3.70%`)** on min total wall time (more than `3.3x` the `1.11%` A/A noise floor) and **`-1.32 s` (`-2.44%`)** on median `resolve` (`-5.31 s` / `-9.13%` vs same-commit baseline `464a545aa`).

## Graph Parity (`benchmarks/devmap_graph_parity.sh`)

Zero diff across all five dumps between baseline and candidate on frozen `GitPulse@ff8eefbd2`:

- `nodes.tsv` (`189,673` rows): `aa7496335cc633d1345ba8d041594e3ddd1fad143aa5a3c145101455e94c71f4`
- `edges.tsv` (`758,429` rows): `13d20f333ec9694bee00ceadf7eb54b6fb3f51e4280de9bd282d7ee0f300b08f`
- `unresolved.tsv` (`1,495,560` rows): `a127cb1d93ac2da368575e68523a5130a3aa36a8051dbecbb8d80cd7591b145c`
- `dead.tsv` (`72,611` rows): `78022d7227959547861b597ac0a0f83682c444483aa472a5ef6dcf2dddd74099`
- `partial.tsv` (`25` rows): zero diff

## Schema & Reuse Compatibility

- `CURRENT_SCHEMA_VERSION = 48` (unchanged)
- `MIN_READER_SCHEMA_VERSION = 48` (unchanged)
- `RESOLUTION_REUSE_EPOCH = 51` (unchanged from `HEAD` `464a545aa`)
- `DEFAULT_RESOLUTION_CHUNK_SIZE = 128` (`<= 512`, unchanged)
