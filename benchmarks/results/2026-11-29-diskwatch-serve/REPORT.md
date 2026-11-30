# `devmap serve` disk writes over 30 minutes (card ft-f6abefd9, ex ft-02f43146)

Measured 2026-11-29, 20:14:18Z to 20:44:27Z. Binary: the installed `devmap 0.2.5`, build `155f2e824092` (store schema 29), the same commit as the worktree. Sampler: `rust/tools/soak/src/bin/diskwatch.rs`, release build from the same commit (`proc_pid_rusage` flavor 2 on macOS, one sample every 0.5 s). Files: `run.sh` (the exact script), `diskwatch.csv` (its output), `serve-drains.log` (the daemon's drain lines).

**Question.** On 2026-10-07 a `devmap` process wrote at least 549.76 GB of file-backed memory in 4,281 s (128 MB/s). Does a long-running `devmap serve` reproduce that rate?

**Answer: not reproduced.** Over 1,802 s, `devmap serve` wrote 825,630,720 bytes of storage (542,504,464 logical), an average of 0.46 MB/s. The worst 30 s window was **1.54 MiB/s**, against the soak budget of 40 MiB/s (`DISKWATCH OK`, exit 0). That is about 80 times below the incident's average rate (128 MB/s is 122 MiB/s).

## Setup

- **Store.** The store of a fresh DevCouncil worktree at `155f2e82` (`.worktrees/ft-f6abefd9-b3/.devcouncil/codeintel/devmap.sqlite`, 290,824,192 bytes), not the main checkout's store, which other sessions' MCP servers hold open.
- **Daemon.** `DEVMAP_MAX_IDLE_SECS=0 devmap serve --root <worktree>`, so it could not retire mid-run.
- **Edits.** Every 20 s the script appended one function to an untracked Rust file (`rust/tools/soak/src/zz_diskwatch_probe.rs`): 90 appends in all. The file was removed and the daemon stopped (`kill <its pid>`) at the end.
- **Host.** 1-minute load 48.6 at start and 64.8 at end. `fseventsd` was wedged: 112% CPU, 9.5 GB RSS, 4 days 21 hours of uptime (see below).

## Per-drain writes

The daemon drained 21 times. Every drain was one pending path, the probe file, and each wrote between 15,171,568 and 34,715,976 bytes (median 23,739,152; sum 514,947,568). That sum accounts for nearly all the logical bytes. The store file's size did not change; the writes went through WAL and checkpoints. The `.csr` and `artifacts.json` were not rewritten (mtimes unchanged).

**Finding: about 24 MB written per one-line, one-file edit, on a 290 MB store** (about 8% of the store each time). At one edit every 20 s that is about 1.2 MB/s, which is still far from 128 MB/s. It is nevertheless large next to row counts: B3 in `docs/devmap/DIVERGENCES.md` pins the rows of a one-file edit under 100. Rows are not bytes, and which tables or pages make up the 24 MB was **not attributed** in this run. That attribution is the next step if per-edit write volume matters.

## What this run does not cover

- **Edit cadence.** Only 21 of the 90 appends produced a drain. The cause is the host's file-event service. A positive control outside DevMap, run right after (`node tmp/fswatch-probe.mjs 8 20000` in the GitPulse checkout, timing `fs.watch` against one `writeFileSync` each), saw 6 of 8 writes not reported within 20 s and the other 2 after 2.4 s and 4.8 s; a healthy host reports one in tens of milliseconds. The fix is a reboot. A healthy host would drain about 90 times. The per-drain size and the worst-window rate are measurements of what ran, but the total for a healthy cadence is an extrapolation (about 90 × 24 MB in 30 min, roughly 1.2 MB/s), not a measurement.
- **Other long-running paths.** The `devmap build` loop, and WAL checkpoint/VACUUM on their own, were not sampled. `diskwatch` follows one pid and does not include children, so a build loop needs a per-build sample.
- **The incident's own conditions.** The 2026-10-07 binary, store and workload are not known, so "not reproducible" covers this binary and this workload only.

## Daemon soak (the regression guard)

Command: `DEVMAP_BIN=~/.local/bin/devmap target/release/soak <copy of rust/testdata> 5 --daemon`. The write guard passed:

- idle writes: 569,344 bytes over 35 s, against a bound of 1,048,576;
- worst 30 s window: 0.02 MiB/s, against a budget of 40 MiB/s.

**The soak as a whole failed (exit 1)** with `_soak_1 was not verified present and fresh within 45 seconds`. That fits the same stall: the daemon would not see the inserted symbol while the event service drops writes. This is inferred from the control above; the soak was not re-run on a healthy host, so its freshness check is **unverified** at `155f2e82`, not passed. A first attempt never bound its socket because `TMPDIR` was set to a path long enough to exceed macOS's 104-byte socket path limit; that was a mistake in the harness invocation, not a DevMap fault. `rust/verify.sh` runs the soak without `--daemon`, so no gate exercises the daemon write guard today.
