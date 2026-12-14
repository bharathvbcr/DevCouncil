# Public Compiler-Verified Dead-Symbol Calibration Report

- **Generated (UTC):** `2026-12-14T18:48:51.036710+00:00`
- **DevMap binary:** `devmap 0.2.5 (store schema 39, code graph schema 2, extract schema 123, stack lease format 2, resolution reuse epoch 17, build 4292ef7fbb25)`
- **Compilers / Baselines:**
  - `rustc`: `rustc 1.100.1 (20ddd0171 2026-11-25)`
  - `cargo`: `cargo 1.100.1 (3acc79c0c 2026-11-05)`
  - `go`: `go version go1.24.3 linux/amd64`
  - `node`: `v22.23.5`
  - `python`: `Python 3.12.16`
  - `go_deadcode`: `/home/jules/go/bin/deadcode`
- **Hardware:** `Linux-6.18.65-x86_64-with-glibc2.39` · `4` vCPU · `7.77 GiB RAM`
- **Gate threshold:** `<= 5.0%` broken builds per language and `> 0` compiler-verified public rows (failing languages are demoted out of `CONFIDENT_TIER_ELIGIBLE` to `0.4`).

## Per-Language Gate Summary

| Language | Public Rows Verified | Confirmed Dead (`dead_true`) | Broken Builds (`dead_false`) | Breakage Rate | Precision | Gate (`<= 5%` & `rows > 0`) |
|---|---:|---:|---:|---:|---:|---|
| `go` | 5 | 5 | 0 | 0.00% | 100.00% | **PASS** |
| `rust` | 32 | 12 | 20 | 62.50% | 37.50% | **FAIL (demote to 0.4)** |
| `tsx` | 0 | 0 | 0 | N/A | N/A | **FAIL (demote to 0.4)** |
| `typescript` | 6 | 5 | 1 | 16.67% | 83.33% | **FAIL (demote to 0.4)** |

## Pinned Public Repositories & Side-by-Side Baselines

| Repository | Pinned Commit | Language | DevMap `0.9` Verified | Broken Builds | Breakage | Baseline Tool | Baseline Dead Count | Overlap w/ DevMap Verified |
|---|---|---|---|---:|---:|---|---:|---:|
| [GitPulse](https://github.com/bharathvbcr/GitPulse) | `0cbecaf59962` | `rust` | 3 | 1 | 33.3% | `rustc -W dead_code` | 0 | 0 |
| [bytes](https://github.com/tokio-rs/bytes) | `67edc2b999d6` | `rust` | 4 | 3 | 75.0% | `rustc -W dead_code` | 0 | 0 |
| [hyperfine](https://github.com/sharkdp/hyperfine) | `c51615249805` | `rust` | 0 | 0 | — | `rustc -W dead_code` | 0 | 0 |
| [DevCouncil-rust](https://github.com/bharathvbcr/DevCouncil) | `4292ef7fbb25` | `rust` | 25 | 16 | 64.0% | `rustc -W dead_code` | 0 | 0 |
| [testify](https://github.com/stretchr/testify) | `87a7b9d57689` | `go` | 3 | 0 | 0.0% | `deadcode -test` | 12 | 0 |
| [cobra](https://github.com/spf13/cobra) | `27be41434d81` | `go` | 0 | 0 | — | `deadcode -test` | 5 | 0 |
| [viper](https://github.com/spf13/viper) | `e4b6dba70383` | `go` | 0 | 0 | — | `deadcode -test` | 71 | 0 |
| [DevCouncil-go](https://github.com/bharathvbcr/DevCouncil) | `4292ef7fbb25` | `go` | 2 | 0 | 0.0% | `deadcode -test` | 0 | 0 |
| [jotai](https://github.com/pmndrs/jotai) | `cee57633e01e` | `tsx` | 0 | 0 | — | `knip --reporter json` | 28 | 0 |
| [jotai](https://github.com/pmndrs/jotai) | `cee57633e01e` | `typescript` | 1 | 1 | 100.0% | `knip --reporter json` | 28 | 0 |
| [zustand](https://github.com/pmndrs/zustand) | `e76346b36c1e` | `tsx` | 0 | 0 | — | `knip --reporter json` | 11 | 0 |
| [zustand](https://github.com/pmndrs/zustand) | `e76346b36c1e` | `typescript` | 0 | 0 | — | `knip --reporter json` | 11 | 0 |
| [zod](https://github.com/colinhacks/zod) | `3202cedf255f` | `tsx` | 0 | 0 | — | `knip --reporter json` | 5 | 0 |
| [zod](https://github.com/colinhacks/zod) | `3202cedf255f` | `typescript` | 5 | 0 | 0.0% | `knip --reporter json` | 5 | 0 |

## Broken-Build False Positives Observed

| Repository | Language | Symbol | Kind | Compiler Diagnostic (excerpt) |
|---|---|---|---|---|
| `GitPulse` | `rust` | `crates/waylode-worktree/src/build_cache.rs::StagedBlob.dst` | `Field` | ` fields are: `tmp`, `is_cow`  error[E0609]: no field `dst` on type `&StagedBlob`     --> src/build_cache.rs:2991:20      \| 2991 \|         ` |
| `bytes` | `rust` | `src/bytes.rs::Owned.owner` | `Field` | ` already assigned  error[E0609]: no field `owner` on type `&bytes::Owned<_>`    --> src/bytes.rs:285:38     \| 285 \|         let buf = unsa` |
| `bytes` | `rust` | `src/bytes.rs::Owned.ref_cnt` | `Field` | `    Checking bytes v1.12.2 (/tmp/devmap-calib-bytes-n_a4tnd3/wt) error[E0560]: struct `bytes::Owned<_>` has no field named `ref_cnt`    --> ` |
| `bytes` | `rust` | `src/bytes_mut.rs::Shared.original_capacity_repr` | `Field` | `ared` has no field named `original_capacity_repr`     --> src/bytes_mut.rs:1137:17      \| 1137 \|                 original_capacity_repr,  ` |
| `DevCouncil-rust` | `rust` | `rust/devmap-analyze/src/dead_clusters.rs::PendingCluster.member_names` | `Field` | ``PendingCluster`    --> devmap-analyze/src/dead_clusters.rs:578:30     \| 578 \|             members: pending.member_names.into_iter().take(` |
| `DevCouncil-rust` | `rust` | `rust/devmap-analyze/src/liveness.rs::PeelCandidate.is_ambiguously_called` | `Field` | `                 let report = if cand.is_ambiguously_called && !cand.sym.is_exported {      \|                                      ^^^^^^^^` |
| `DevCouncil-rust` | `rust` | `rust/devmap-analyze/src/liveness.rs::PeelCandidate.module_private` | `Field` | `\| 4498 \|                 } else if let Some(proof) = cand.module_private {      \|                                                  ^^^^^^` |
| `DevCouncil-rust` | `rust` | `rust/devmap-analyze/src/liveness.rs::PeelCandidate.own_file_note` | `Field` | `OSS_REASON.to_string(), &cand.own_file_note)      \|                                                                                ^^^^^^^^` |
| `DevCouncil-rust` | `rust` | `rust/devmap-cli/src/commands/doctor.rs::DoctorStoreProbe.missing_indexes` | `Field` | `6]: variant `DoctorStoreProbe::Unreadable` does not have a field named `missing_indexes`    --> devmap-cli/src/commands/doctor.rs:399:13    ` |
| `DevCouncil-rust` | `rust` | `rust/devmap-cli/src/commands/doctor.rs::DoctorStoreProbe.store_index_warning` | `Field` | ``DoctorStoreProbe::Unreadable` does not have a field named `store_index_warning`    --> devmap-cli/src/commands/doctor.rs:400:13     \| 400 ` |
| `DevCouncil-rust` | `rust` | `rust/devmap-cli/src/hook.rs::INSIDE_REPO_REMEDY` | `Variable` | `SIDE_REPO_REMEDY}",      \|                                                                                               ^^^^^^^^^^^^^^^^^^` |
| `DevCouncil-rust` | `rust` | `rust/devmap-cli/src/installation.rs::DetectedProvider.pinned` | `Field` | `^^^^ `DetectedProvider` does not have this field      \|      = note: all struct fields are already assigned  error[E0609]: no field `pinned` |
| `DevCouncil-rust` | `rust` | `rust/devmap-cli/src/installation.rs::McpConfigSite.plugin` | `Field` | `le fields are: `label`, `path`, `format`, `host`, `claude_project_mcp` ... and 2 others  error[E0560]: struct `installation::McpConfigSite` ` |
| `DevCouncil-rust` | `rust` | `rust/devmap-cli/src/installation.rs::PluginHealth.issues` | `Field` | `                              ^^^^^^ unknown field      \|      = note: available field is: `cleanup`  error[E0560]: struct `PluginHealth` h` |
| `DevCouncil-rust` | `rust` | `rust/devmap-cli/src/integrate.rs::DRIVE` | `Variable` | `scope  error[E0425]: cannot find value `DRIVE` in this scope     --> devmap-cli/src/integrate.rs:3959:16      \| 3959 \|             "'{DRIV` |
| `DevCouncil-rust` | `rust` | `rust/devmap-extract/src/buildfiles.rs::ActiveJob.field_indent` | `Field` | `tiveJob`    --> devmap-extract/src/buildfiles.rs:951:33     \| 951 \| ...                   job.field_indent = Some(indent);     \|         ` |
| `DevCouncil-rust` | `rust` | `rust/devmap-extract/src/cmacro.rs::Stamp.entry_reason` | `Field` | `extract/src/cmacro.rs:180:37     \| 180 \|         if let Some(reason) = stamp.entry_reason {     \|                                     ^^^` |
| `DevCouncil-rust` | `rust` | `rust/devmap-extract/src/cmacro.rs::Stamp.is_tu_private_static` | `Field` | `on type `Stamp`    --> devmap-extract/src/cmacro.rs:177:18     \| 177 \|         if stamp.is_tu_private_static {     \|                  ^^^` |
| `DevCouncil-rust` | `rust` | `rust/devmap-extract/src/embedded.rs::EachHeader.collection` | `Field` | `has no field named `collection`     --> devmap-extract/src/embedded.rs:1847:9      \| 1847 \|         collection: trimmed_expression(header,` |
| `DevCouncil-rust` | `rust` | `rust/devmap-extract/src/embedded.rs::EachHeader.parameter` | `Field` | `0]: struct `EachHeader` has no field named `parameter`     --> devmap-extract/src/embedded.rs:1848:9      \| 1848 \|         parameter: None` |
| `jotai` | `typescript` | `src/vanilla/store.ts::defaultStore` | `Variable` | `src/vanilla/store.ts(*,*): error TS1214: Identifier expected. 'let' is a reserved word in strict mode. Modules are automatically in strict m` |
