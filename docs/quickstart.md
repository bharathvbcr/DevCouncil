# Quickstart

Install DevMap, index a repository, and explore its code without a model key.
The Go host, task store, verifier, redactor and text search are optional additions.
[Documentation index](README.md)

## Setup paths at a glance

| Goal | What gets installed | Prerequisites |
|---|---|---|
| **Code map only (fastest)** | `devmap` in `~/.local/bin` | None (prebuilt installer) or Rust/Cargo |
| **Analysis suite (for Manvi & Waylode)** | `devmap`, `dcstore`, `dcverify`, `dcgrep`, `dcredact` | Git, Rust/Cargo, C compiler (`cc`), Go (for `scripts/install.sh`) |
| **Full DevCouncil suite** | Go host (`devcouncil`/`dev`) + analysis suite | Above + sibling `../gusset` checkout |

## 1. Install a prebuilt DevMap

No toolchain is needed. Each release publishes a self-contained `devmap`
binary for macOS (arm64, x86_64), Linux (x86_64) and Windows (x64), each with a
`.sha256` beside it, plus installers that fetch the right one:

<!-- BEGIN GENERATED: devcouncil-quickstart-install -->
> **Release status:** Published release `v0.2.3` does not include `devmap-cli-installer.sh` or `devmap-cli-installer.ps1` (they ship with `v0.2.5`). Install with Cargo or `scripts/install.sh` until `v0.2.5` is published:

```bash
# macOS / Linux
cargo install --git https://github.com/bharathvbcr/DevCouncil.git --locked devmap-cli
```

```powershell
# Windows
cargo install --git https://github.com/bharathvbcr/DevCouncil.git --locked devmap-cli
```
<!-- END GENERATED: devcouncil-quickstart-install -->

The shell and PowerShell installers write `devmap` to `~/.local/bin`, the same
directory `scripts/install.sh` uses, and add it to `PATH`.
`DEVMAP_CLI_NO_MODIFY_PATH=1` leaves `PATH` alone. To install by hand, download the
archive for your platform from
[Releases](https://github.com/bharathvbcr/DevCouncil/releases), check it with
`shasum -a 256 -c <archive>.sha256`, and put `devmap` on `PATH`. Then go to
[step 2](#2-index-your-project).

## 1b. Or build the component you need

Prerequisites: Git and a Rust/Cargo toolchain compatible with
[`rust/Cargo.toml`](../rust/Cargo.toml) and its lockfile, plus a C compiler (`xcode-select --install` on macOS) for tree-sitter grammars. Building via `scripts/install.sh` or building the Go host
also requires the toolchain declared in
[`backend/go_orchestrator/go.mod`](../backend/go_orchestrator/go.mod)
(currently Go 1.27.5); developers running with `GOTOOLCHAIN=local` must keep
their local Go installation aligned with the latest patch pin across all
sibling workspace repositories (`DevCouncil`, `Manvi`, `GitPulse`, `Jarvis`).
Building the Go host additionally needs a sibling checkout of
[Gusset](https://github.com/bharathvbcr/gusset) at `../gusset`, at the revision
pinned in [`.github/actions/setup-gusset/action.yml`](../.github/actions/setup-gusset/action.yml). Node 18+ is only for the optional npm launcher.

```bash
git clone https://github.com/bharathvbcr/DevCouncil.git
cd DevCouncil

# macOS / Linux: standalone DevMap
bash scripts/install.sh --only=devmap

# Analysis suite: DevMap + dcstore + dcverify + dcgrep + dcredact (no Go host)
bash scripts/install.sh analysis

# Full native suite (Go host + analysis suite)
bash scripts/install.sh
```

Windows, in PowerShell from the clone:

```powershell
.\scripts\install.ps1 -Components devmap
# Analysis suite:
.\scripts\install.ps1 -Components analysis
# Or the full suite:
.\scripts\install.ps1
```

The Unix installer defaults to `~/.local/bin`. Add it permanently so shells, IDE hooks, and Manvi find every binary cleanly:

```bash
# zsh (~/.zshrc) or bash (~/.bashrc)
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc
export PATH="$HOME/.local/bin:$PATH"

# Verify binary + schema handshake
devmap --version
devmap doctor --json
```

### Troubleshooting first-time setup

| Symptom | Cause | Fix |
|---|---|---|
| `command not found: devmap` | `~/.local/bin` (or `~/.cargo/bin`) missing from shell `PATH` | Add `export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"` to `~/.zshrc` / `~/.bashrc` and reload shell |
| Old binary still answers (`PATH` shadowing) | Stale copy earlier in `PATH` (e.g. `~/.cargo/bin` vs `~/.local/bin`) | Run `which -a devmap dcstore` and remove the stale copy or adjust `PATH` order |
| Tree-sitter C compilation failure on macOS | Missing Xcode Command Line Tools (`cc`) | Run `xcode-select --install` and retry |
| Go host install says `gusset` is missing | Go host links `../gusset` locally via cgo | Use `bash scripts/install.sh analysis` if you do not need `devcouncil`, or clone `gusset` next to `DevCouncil` |
| Schema mismatch warning in Manvi / Waylode | Outdated `devmap` or `dcstore` on `PATH` | Run `bash scripts/install.sh analysis` to align all binaries with the workspace schema |

The scripts are bootstraps: each builds the Go host into a temporary directory
and runs `devcouncil install` with the same arguments, so
`bash scripts/install.sh --help` prints that command's presets, prefix
selection and `--dry-run`. Once the host is on PATH, run `devcouncil install`
directly. Without Go, install DevMap alone with
`cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag vX.Y.Z --locked --root ~/.local devmap-cli` (replacing `vX.Y.Z` with the release tag).
The host installs only from a checkout. Outside one, `devcouncil install` (the
default preset includes the host) exits 2 and names
`git clone https://github.com/bharathvbcr/DevCouncil.git` and
`devcouncil install --src <dir>`; `--src` points the installer at a clone from
any working directory. There is no `go install` route (the host links the
Gusset engine through cgo), and the npm package is only a launcher for a host
you built.
After installing from a checkout, the installer checks the schema consumers.
DevCouncil owns the devmap store, dc-store and workbench schemas, and Waylode (formerly GitPulse),
Manvi and Jarvis each read them through binaries or pins that can fall behind.
The installer finds a Waylode checkout (`--waylode` / `--gitpulse DIR`, then
`$DEVCOUNCIL_WAYLODE_ROOT` / `$DEVCOUNCIL_GITPULSE_ROOT`, then `../Waylode` / `../GitPulse`) and runs its
`scripts/check-schema-parity.mjs --json` with node, pointed at this checkout.
The run is bounded at two minutes with output capped at 1 MiB. It prints
every reader's verdict (`match`, `stale`, `unverifiable` or `absent`) and lists
each stale or unverifiable reader under `FOLLOW-UP` with its remedy:

- Waylode's `gitpulse-mcp` (legacy server binary name): `bun run mcp:install`.
- Waylode.app (or GitPulse.app): rebuild and reinstall the app.
- Waylode's vendored crates: re-vendor.
- `devmap` or `dcstore` on PATH: reinstall, or fix PATH shadowing.
- Manvi's or Jarvis's pin: bump the pin. That is a commit in that repository,
  so report the delta and ask first.

The install's exit status does not change: an owner does not refuse to install
because a consumer lags. `--strict-consumers` makes a stale or unverifiable
reader fail the install, and so does a check that could not run. It refuses
`--dry-run`. If Waylode or node is missing, or the check fails, times out or
prints something unreadable, the installer prints
`schema consumers: NOT CHECKED — <why>`, never a pass. With `--json`, the
receipt carries the same report as `consumers`.

The scripts build source. `npm install -g devcouncil` installs a lightweight
launcher that resolves native executables; it does **not** replace this build or
bundle the Rust suite. There is no current Python/uv install path.

## 2. Index your project

```bash
cd /path/to/your/project
devmap build --manifest --guides
devmap paths --json
devmap status --json
```

`--manifest` exports the repository map and graph. `--guides` additionally writes
marker-managed workspace guides; it does not overwrite an unrelated guide.
To keep a hand-written `CLAUDE.md` and still get a current DevMap section, add
`--adopt-guides` once: it appends a `devmap:begin`/`devmap:end` block and later
runs rewrite only that block ([agent guides](devmap/README.md#agent-guides)).
The Go-host shorthand `dev map` forwards to `devmap build --manifest` and does
not implicitly add `--guides`.

Use the `repo_map`, `code_graph` and `db_path` returned by `paths`. New projects
use `.devmap/`; an existing `.devcouncil/` layout is supported, and an existing
`.devmap/` takes precedence. Explicit state configuration can override this.
The SQLite store is canonical; an exported graph can be capped.

Check `query_ready`, `is_fresh`, `rebuild_required` and `coverage_gaps` before
trusting a query. Freshness does not mean every language feature was resolved.
Creating guides can change the inventory after the first build. If status
reports stale source immediately afterwards, run `devmap build --manifest`
once more, then check status again.
Generated state belongs to each worktree: build there instead of copying a
sibling's database.

## 3. Ask a question

Substitute a symbol or path from your repository:

```bash
devmap search MyFunction --json
devmap explore MyFunction --json
devmap impact src/service.go --json
devmap trace EntryPoint TargetFunction --json
devmap dead --json
```

Read confidence and unresolved-call evidence. When a response reports `total`
and `truncated`, distinguish the returned sample from the full result.
Dead-code and affected-test results are candidates for investigation, not proof
that deletion is safe or that tests passed. See the [code graph guide](code-graph.md).

## 4. Connect an agent

Choose your host: `cursor`, `claude`, `codex`, `antigravity`, `opencode`, or `warp`.
For example:

```bash
devmap integrate cursor --dry-run
devmap integrate cursor
devmap integrate cursor --check
```

The first command previews the changes. The second applies them. Depending on
the host, this includes user-level MCP registration, project guides, skills and
navigation hooks. Inspect the receipt; reload the host and complete its trust
steps as needed. Every DevMap MCP call should carry the absolute `repo_path`.
See [integration details](coding-cli-integration.md) for the separate Go-host setup.
If the host's MCP connection is flaky, `dev doctor --mcp` times each server's
handshake, and `dev tool call <name> --args '<json>'` answers any `devcouncil_*`
tool from a shell with the same text.

## 5. Add task verification when needed

The full suite includes `devcouncil` (also `dev`), `dcstore`, `dcverify` and
`dcgrep`. Verify installed components without running a task:

```bash
devcouncil --help
dcverify health
dcgrep health
```

Task verification needs a task in this repository's task store. A board card
(a Waylode / GitPulse `ft-...` id) is not a task in this store: `devcouncil verify ft-...`
finds nothing and reports `not_run` (`task_not_found`) rather than a verdict. A
card's verification is the board's own gate: `waylode_complete_task` (still accepted
as `gitpulse_complete_task`) with status
done lands the card in `review`, and the Waylode app's verification driver then
runs Manvi `work.verify.task` and moves it to `done` on a pass. Report a `not_run` as not run, never as
verified or passed. A task is a
workbench item: create one with `devcouncil task create` (installing or mapping
does not create one), and check what the host will hand out with
`devcouncil doctor`.

```bash
# Create a task. --scope-json is the gate scope the store validates.
devcouncil task create --id TASK-001 --title "Add the parser" \
  --scope-json '{"planned_files":["src/parser.go",{"path":"src/parser_test.go","allowed_change":"create"}],"expected_tests":["go test ./..."]}'
devcouncil task show TASK-001
devcouncil doctor        # which store next_task reads, and how many ready items it holds
```

Checking a task out (`devcouncil_checkout_task`) sets it `in_progress`; a verify
that passes sets it `review`.

```bash
devcouncil verify TASK-001 --mode enforce --json
# Supply an actual coverage profile to measure changed-line coverage:
devcouncil verify TASK-001 --mode enforce --coverage /path/to/coverage-profile --json
```

Closing the task is a person's decision, made once the work is accepted:

```bash
devcouncil task status TASK-001 --to done
```

Verification is opt-in; the default mode is `off`. Check `status`,
`verification_skipped`, `rigor_applied`, `rigor_skipped_reason`,
`coverage_measured` and `coverage_skipped_reason`. The `--sandbox` flag accepts
`local` (the default: verification commands run on the host) and `readonly` (the same,
with the repository read-only, through `bwrap` or macOS `sandbox-exec`). A value this
host cannot provide exits 2 (`verify.ParseSandbox`). There is no Docker/Nix isolation.

The task store is `.devcouncil/state.sqlite`, or the path named by the
`workbench.db` key in `.devcouncil/config.yaml`. That path must be a file inside
`.devcouncil/`: the host reads only a repo-local store and never opens another
application's database. No host syncs a board's
items into this store yet, so a board card never appears here on its own.

Whether a task is *blocked* is derived from its blocking gaps, not stored:
under `enforce` `devcouncil_next_task` never offers a task with a blocking gap;
under `advisory` or `off` it offers unblocked tasks first, then blocked ones
marked `ready_to_checkout: false` with a `blocking_gap_count`.

Next: [task workflow](workflow.md), [MCP task loop](hero-loop.md),
[architecture](architecture.md), [CLI reference](cli-reference.md).
