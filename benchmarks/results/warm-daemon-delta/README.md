# One-file line-moving edits: warm daemon and uncached build

Measured with `benchmarks/warm_daemon_line_move_ab.py` (`--rounds 4 --noise-rounds 2`, interleaved ABBA) on frozen `git archive HEAD` snapshots of `DevCouncil` and `GitPulse`, on Linux, with the default `DEVMAP_WARM_STATE_MAX_MB` (6 GiB) limit. The binary was the one of pull request #1041 before it was merged; see "What this does not show".

Each round puts 5 comment lines at the top of one file in both arms and builds. The daemon arm answers from its warm state (`warm_cache_hit=true`, `delta_resolution=true`); the other arm is `devmap build --no-daemon`, which starts a process and reads the store. The file, symbol and edge counts of the two arms were equal in every round.

## Results

| Corpus | Files | Warm daemon, min / median / max (n=4) | Uncached, min / median / max (n=4) | Ratio of minima / medians | Daemon at rest, `VmRSS` min / max (n=7) | Daemon peak, `VmHWM` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| DevCouncil (`rust/devmap-serve/src/warm_state.rs`) | 3,794 | 2.814 / 2.901 / 3.039 s | 4.710 / 4.752 / 8.695 s | 1.67 / 1.64 | 1,544 / 1,711 MiB | 3,211 MiB |
| GitPulse (`apps/mobile/app/_layout.tsx`) | 6,317 | 6.694 / 7.276 / 10.199 s | 20.310 / 21.146 / 29.205 s | 3.03 / 2.91 | 3,229 / 3,551 MiB | 6,693 MiB |

In both corpora the slowest warm build was faster than the fastest uncached one. Two groups of two warm builds each differed by 11 ms (DevCouncil) and 96 ms (GitPulse) in their medians.

## What this does not show

- Four builds an arm, with a spread of up to 84% of the median in the uncached arm: the ratios are of this run, not a bound.
- A saving over an earlier version. No earlier version was measured here, neither in time nor in memory.
- The peak of the code that was merged. A daemon pass that resolves the tree now keeps each file's resolution until it has written them beside the store, so its peak may be higher than the one above. The pass measured in the timed rounds does not hold them.
- The cost to the next cold build. A pass over the warm state has no per-file resolutions to write and unbinds those on disk, so the next build that starts without the warm state resolves every file.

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
