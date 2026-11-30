# Portable repository hygiene policy

The Rust `devmap-query::hygiene` module is the canonical policy owner. It is
available with `default-features = false`, so a host does not need a parser,
daemon, Python runtime or a separate cleanup dependency to use it.

| Public surface | Contract |
| --- | --- |
| `AGENT_RULES` | Guidance on measurement, producer evidence, preservation, native cache retention, one scratch Cargo target per lane (`CARGO_INCREMENTAL=0`, removed by its owner when the lane ends, never shared between concurrent lanes), no machine-wide compiler cache or `RUSTC_WRAPPER`, fresh checks, user-owned schedules and honest reporting. Guidance grants no permission to delete. |
| `protected_artifact` / `protected_entry` | Conservative refusal for known dependencies, environments, agent state, credentials and model/data formats. Recognized names are not an exhaustive data classifier. |
| `protected_entry_in` | `protected_entry` for an entry inside a known candidate directory. Below a recognised Cargo target (`is_cargo_target`: `CACHEDIR.TAG` with Cargo's signature plus `.rustc_info.json`; the candidate root or a nested directory such as `llvm-cov-target`) three things are waived. Cargo's own `tmp` directory directly inside the target (`CARGO_TARGET_TMPDIR`; protection resumes below it). The same `tmp` at `<target>/<triple>/tmp`, where `cargo test --target` puts it, when `<triple>` is not a protected name and a directory directly inside it holds Cargo's `.cargo-lock` (at most 64 entries inspected, fail closed past that). And `log`, `logs`, `tmp`, `temp` below `<profile>/{build,deps,.fingerprint,incremental}` or `<triple>/<profile>/<same>`, where they are crate names (`target/release/build/log/<hash>/`). Other names, every file-name and extension protection, directories outside a Cargo target, unreadable roots and paths with `.`, `..` or empty components keep their answer. Hosts that walk a candidate call this, passing the candidate root. |
| `audit_tracked_hygiene` | Audits a slice of tracked repository-relative paths against `protected_artifact` and `protected_entry`, returning violation strings whenever tracked files match protected artifact, cache, environment or secret patterns. |
| `local_provider` | Bounded literal relative path and producer evidence for supported generated output. Rejects traversal and unsupported output. Eligibility alone does not authorize deletion. |
| `validate_retention` | Manual retention 1–3,650 days; scheduled retention 7–3,650 days. Hosts may tighten these limits. |
| `CACHE_ADVICE` | Prefer tool-owned cache lifecycle management; preserve downloads and environments. |

`guides::agent_guide_text` appends the canonical rules to generated workspace
agent guides. The existing `write_agent_guides` ownership rules still apply:
custom or mixed guides are preserved. Refresh managed guides through the
existing Rust CLI artifact flow with `--guides`; do not overwrite a custom
`AGENTS.md` merely to distribute these rules.

Waylode (formerly GitPulse) embeds this module through its existing vendored `devmap-query` crate.
Its provider module delegates to this owner. The host retains settings, consent,
Git index/ignore checks, complete bounded snapshots, active task/process/open-file
checks, policy gates, cancellation, journaling and filesystem mutation. The host
also owns scheduling and platform integration. This split lets another app reuse
the policy without importing Tauri or launching a cleanup worker.

Updating a compiled-in consumer requires re-vendoring and rebuilding that
consumer. Updating the DevCouncil CLI alone does not change an installed
Waylode application. There is no independently running DevCouncil cleaner and
these changes do not install or enable schedules.

## Before removing a git worktree

`git worktree remove` deletes the worktree's ignored files without listing them;
that is how the r5 accuracy labels were lost (ft-8ed75897). Before removing one,
run `git status --porcelain --ignored` in it, separate build output (`target/`,
`node_modules/`, caches) from non-build files (labels, datasets, run outputs,
local state), and copy the latter out or confirm they are reproducible. An
unreadable or truncated listing is a refusal, not approval. `stash@{0}` (the
pre-land copies of session 36664's orphaned work) is the owner's to drop once it
is no longer wanted; agents do not drop stashes they did not create.

`core.fsmonitor` is set in the shared `.git/config`, so every worktree starts its
own `git fsmonitor--daemon`, and daemons of removed worktrees pile up and hang
`git status`. Whether to turn it off for this repository or keep it and stop
the daemons per worktree (`git fsmonitor--daemon stop` before or after removal)
is an owner decision that is still open; no agent changes the shared config.

Validation: from the repository root, run `cargo test --manifest-path rust/Cargo.toml -p devmap-query
--no-default-features` and the same package's Clippy check. The regression cases
cover path traversal, mixed path separators, case-insensitive preservation,
retention bounds and canonical guide inclusion; existing guide tests exercise
custom-file preservation. Host tests must independently prove execution safety.
