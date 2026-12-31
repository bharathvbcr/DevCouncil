# Developer and agent workflow

Use DevMap for repository awareness. Add task state and verification when the
consumer needs them. Installing an integration does not make every shell
command or editor write require a lease. [Documentation index](README.md)

## Understand before editing

```bash
devmap paths --json
devmap status --json
# Build missing/stale state in this worktree:
devmap build --manifest --guides

devmap explore MyFunction --json
devmap impact src/service.go --json
devmap dead --json
```

Use the resolved map for navigation, then inspect actual source. Check query
freshness, coverage gaps, confidence and truncation. An affected-test list
suggests tests to run; it does not record a test result.

## Testing Go packages that link Gusset from a linked worktree

`cmd/devcouncil` and `gussetfn` link a sibling Gusset checkout and
`libgusset.a`; from a Waylode / GitPulse worktree lane (`.gitpulse/worktrees/<lane>`) the `go.mod` replace
(`../../../gusset`) and the archive path do not resolve ("[setup failed]").
Run those tests through the lane wrapper, which writes a `go.work` in the
worktree's private git dir (nothing in the tree changes) and points the linker
at the main checkout's archive. In the main checkout it is a no-op.

The archive is found only through `CGO_LDFLAGS`: `gussetfn` carries no
`#cgo -L`, because Go 1.26.11 and 1.27.4 (GO-2026-6853) refuse a `#cgo -L`
directory local to the build that holds a library with LLVM bitcode, and every
Rust staticlib does. In the main checkout a bare `go test` of those packages
therefore does not link; run it under
`eval "$(rust/gusset-engine/cgo-env.sh --export)"` or through `npm run ci:local`.

```bash
node scripts/lane-env.mjs -- go -C backend/go_orchestrator test ./cmd/devcouncil/... -count=1
node scripts/lane-env.mjs --help
```

It links an archive only when its input stamp (written beside it by
`ci:local`'s "gusset engine" step and `rust/gusset-engine/cgo-env.sh`) equals
the lane's engine inputs exactly: the lane's own archive first, then main's.
An unstamped, stale or dirty-built archive, or uncommitted engine inputs in the
lane, fail closed and name the build command; commit engine changes, then
rebuild. A `CGO_LDFLAGS` `-L` to another `libgusset.a` is refused. For a lane
editing the engine, `--engine-dir <dir>` links `<dir>/libgusset.a` unchecked,
with a warning. A lane cannot build its own archive unless a gusset checkout is
reachable at `../../../gusset` from the lane (the engine's Cargo path
dependency), so in practice a lane uses main's stamped archive or
`--engine-dir`. The sibling gusset must be at the setup-gusset pin. The
linker's "search path ... not found" warning for gusset's own `target/gusset`
is harmless. Do not hand-roll a
`-modfile`.

## Connect the chosen host

Preview and apply standalone code-navigation integration:

```bash
devmap integrate cursor --dry-run
devmap integrate cursor
devmap integrate cursor --check
```

Use [the integration guide](coding-cli-integration.md) for supported host names,
user-level settings, trust requirements and optional Go-host MCP setup.
Skills provide instructions; they do not enforce tool permissions.

## Specification-first planning and DAG workflows

Before coding a multi-file feature, scaffold and validate a 7-layer specification, then export DAG-ordered tasks into the workbench store:

```bash
devcouncil spec init my-feature
devcouncil spec validate my-feature --strict --json
devcouncil spec export-tasks my-feature --json
```

When a feature uses a declarative multi-step workflow definition, run and resume it with persistent step checkpoints:

```bash
devcouncil workflow run .devcouncil/workflows/feature-flow.yaml --feature-id 001-my-feature
devcouncil workflow status <run_id> --json
devcouncil workflow resume <run_id> --decision approve
```

## Implement and verify

Choose the project’s actual build/test commands from its manifests and CI.
Review the diff, execute the relevant checks and record what passed, failed or
could not run. Refresh the map after structural edits.

For a task already present in `.devcouncil/state.sqlite`, a participating agent
can check out a lease, implement the declared scope, ask for verification,
repair identified gaps, then release the lease. That workflow is driven by the
agent or consuming harness, not by an autonomous execution loop in DevCouncil.

```bash
# TASK-001 must exist; use explicit enforcement for a strict verification run.
devcouncil verify TASK-001 --mode enforce --json
```

The Go host runs scope/expected-command checks and invokes `dcverify` for rigor.
Inspect skipped reasons, gate mode and coverage metadata. Supplying a coverage
profile through CLI `--coverage PATH` enables changed-line coverage evaluation;
the MCP verify tool takes no such argument, and both read the one configured at
`verification.diff_coverage.profile_path`.

A lease coordinates cooperating clients; a release is not itself a successful
verification. The host’s `--sandbox readonly` keeps commands from writing
to the repository; no `--sandbox` value isolates them from the host. The
[task loop contract](hero-loop.md) explains those boundaries and repair signals.

## Hand off with evidence

Record the source revision or working-tree scope, changed files, commands run,
results and remaining limitations. Keep static graph evidence distinct from
executed tests and physical editor/platform qualification. Provider routing,
agent execution and multi-turn automation belong to the consuming harness;
see [architecture](architecture.md) and [project status](project-status.md).

## Before you push, and before you tag

All commits must carry a DCO 1.1 `Signed-off-by:` trailer (`git commit -s`; see [`CONTRIBUTING.md`](../CONTRIBUTING.md) and [`DCO.txt`](../DCO.txt)).
Nothing enforces a gate on `git push`, so the gate is a rule: run
`npm run ci:local` from the repository root before pushing to `main`. It runs the
script tests, the release-identity gates, the workflow lint, the npm package
checks, `gofmt` with the toolchain `go.mod` declares, the clippy and tests of the
`rust/gusset-engine` workspace, the Go host and
orchestrator tests against the Gusset engine, and `rust/verify.sh --quick`. A
step that cannot run is reported as NOT RUN or fails; it is never counted as a
pass, and the final line lists every NOT RUN step. For Rust changes also run
`cargo fmt --all -- --check` and the clippy command from
`.github/workflows/rust.yml` in `rust/`.

On every pull request the `compile` workflow also type-checks the Go host and
its tests for Linux, Windows and macOS (less `cmd/devcouncil` and `gussetfn` on
macOS, which need cgo), and every Rust crate with its default features off. It
runs no tests. A crate added to the workspace, or a feature its `default` does
not turn on, has to be named in `CRATE_CONFIGS` in
`.github/workflows/compile.yml`; `npm run check:workflows` fails until it is.

By default `ci:local` stops at the first failing step. To see every result,
for example to compare a branch with a `main` that is already red, run
`npm run ci:local -- --continue`. It runs every step whose prerequisites
passed, gives `rust/verify.sh` `--continue` (so `cargo test` runs with
`--no-fail-fast`), and ends with one row per step: PASS, FAIL, SKIP (could
not run, or a step it needs did not pass, which the row names) or N/A
(correctly nothing to do, such as the release-tag step before the tag
exists). It exits 1 if any step failed, else 2 if any was skipped, else 0.
`npm run ci:local -- --only "<step>"` runs one step and the steps it needs.
The prerequisites are the `needs` lists in `scripts/ci-local.mjs`; a step
receives another step's output only when it lists that step there.

`ci:local` and `rust/verify.sh` need the Gusset sibling at `../gusset` at the
revision pinned in `.github/actions/setup-gusset/action.yml`, and fail on any
other revision (`rust/gusset-engine/check-pin.sh`).

### Release checklist

1. Every workflow is green on the release commit: CI, analysis components,
   devmap (Rust), CodeQL.
2. `npm run ci:local` passes. The release-tag step is NOT RUN until the tag
   exists; create the tag at the release commit, then rerun it: it passes only
   when the local tag is at HEAD and fails for a tag at any other commit.
3. `docs/releases/<tag>.md` names the schema numbers at the release commit
   (store, extraction, workbench) and the work since the previous notes.
4. The repository has the `WAYLODE_RELEASE_MANIFEST_SIGNING_KEY` secret. A
   manual run of the Release workflow (a dry run, which publishes nothing) fails
   in its first step when it does not. So does a tag push, and no npm package is
   published for that tag. After setting the secret, re-run the failed Release
   and npm Publish runs; the tag does not change.
5. Only the owner creates and pushes the tag and the GitHub Release.

### Bumping the pinned toolchains

- **Rust:** edit `channel` in the root `rust-toolchain.toml` and nothing else
  names a version except `rust-version` (`rust/Cargo.toml`,
  `rust/dc-sparse-encode/Cargo.toml`, `rust/rank-eval/Cargo.toml` and
  `rust/gusset-engine/Cargo.toml`), which moves to the same minor. Run
  `cargo fmt --all -- --check` and clippy with `-D warnings` for both package
  sets in `.github/workflows/rust.yml` and `analysis-plane.yml`, fix what the new
  release flags, and commit the bump on its own so a red CI points at it.
- **Go:** the `go` line in `backend/go_orchestrator/go.mod` names the latest
  stable Go release (check `https://go.dev/dl/?mode=json`), and the module has no
  `toolchain` line. Move the `go` line to each new stable release, then run
  `govulncheck ./...` with it. Every place that pins Go moves with it: CI's
  `setup-go` steps use `go-version-file: backend/go_orchestrator/go.mod`, so CI
  follows `go.mod`, and `goModToolchain` in `scripts/ci-local-checks.mjs` falls
  back to the `go` line when there is no `toolchain` line. A bump also needs a
  golangci-lint built for the new release, and `gofmt` run under it. The same
  holds for the `govulncheck` pin in `analysis-plane.yml`: it builds SSA with
  the `golang.org/x/tools` it was released against, and an older one can panic
  on a newer release's syntax (v1.1.4 did under Go 1.27).
- **Gusset:** move the `ref` in `.github/actions/setup-gusset/action.yml` in the
  same change as the code that needs it, and rebuild `rust/gusset-engine` with
  `--locked`.
