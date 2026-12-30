# Warm-Daemon Thin State & Delta Resolution Benchmark

Measured with `benchmarks/warm_daemon_line_move_ab.py` using interleaved ABBA rounds (`--rounds 4 --noise-rounds 2`) on frozen `git archive HEAD` snapshots of `DevCouncil` and `GitPulse`, with the default `DEVMAP_WARM_STATE_MAX_MB` (6 GiB) cap unchanged.

Each round applies a one-file line-moving edit (prepending 5 comment lines at the top of the target file) to both the warm-daemon arm and the uncached (`--no-daemon`) CLI arm, asserting exact `files_indexed`, `symbols`, and `edges` parity on every round, plus `warm_daemon=true`, `warm_cache_hit=true`, and `delta_resolution=true` on the warm arm.

## Summary Results

| Corpus | Edit Target | Files Indexed | Resting Warm Memory (min of 7, `VmRSS`) | Resting Spread | Peak Warm RSS (`VmHWM`) | Warm Line-Moving Edit (min / median / spread) | Uncached Line-Moving Edit (min / median / spread) | Speedup (min / median) | A/A Noise Floor |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **DevCouncil** | `rust/devmap-serve/src/warm_state.rs` | 3,794 | **1.508 GiB** (1,544.03 MiB) | 166.68 MiB | **3.136 GiB** (3,210.77 MiB) | **2.814s** / 2.901s / 0.225s (7.75%) | 4.710s / 4.752s / 3.985s (83.85%) | **1.67x** / **1.64x** | 10.94 ms (0.38%) |
| **GitPulse** | `apps/mobile/app/_layout.tsx` | 6,317 | **3.153 GiB** (3,228.99 MiB) | 321.52 MiB | **6.536 GiB** (6,692.96 MiB) | **6.694s** / 7.276s / 3.505s (48.17%) | 20.310s / 21.146s / 8.895s (42.07%) | **3.03x** / **2.91x** | 95.55 ms (1.43%) |

### Comparison Against Pre-Change Baseline (`DevCouncil@14a8fe710`)

- **DevCouncil**: resting warm memory dropped from **2.4 GiB -> 1.508 GiB (-37.2%)**; peak warm daemon RSS dropped from **6.6 GiB -> 3.136 GiB (-52.5%)**; one-file line-moving edits flipped from slower-than-uncached to **1.67x faster** than uncached CLI builds.
- **GitPulse**: resting warm memory dropped from **5.0 GiB -> 3.153 GiB (-36.9%)**; peak warm daemon RSS dropped from **13.9 GiB -> 6.536 GiB (-53.0%)**; one-file line-moving edits flipped from slower-than-uncached to **3.03x faster** than uncached CLI builds.

## Reproducing

```bash
cd rust && cargo build --release --bin devmap && cd ..
python3 benchmarks/warm_daemon_line_move_ab.py \
  --devmap rust/target/release/devmap \
  --corpus /path/to/DevCouncil \
  --edit-file rust/devmap-serve/src/warm_state.rs \
  --rounds 4 --noise-rounds 2 \
  --out benchmarks/results/warm-daemon-delta/devcouncil.json

python3 benchmarks/warm_daemon_line_move_ab.py \
  --devmap rust/target/release/devmap \
  --corpus /path/to/GitPulse \
  --edit-file apps/mobile/app/_layout.tsx \
  --rounds 4 --noise-rounds 2 \
  --out benchmarks/results/warm-daemon-delta/gitpulse.json
```

Raw JSON outputs:
- `benchmarks/results/warm-daemon-delta/devcouncil.json`
- `benchmarks/results/warm-daemon-delta/gitpulse.json`
