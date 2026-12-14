# DevCouncil Versioning and Release Policy

DevCouncil follows [Semantic Versioning 2.0.0](https://semver.org/) across all
shipped artifacts in lockstep:

- npm package (`package.json` and `package-lock.json`)
- Rust workspace (`rust/Cargo.toml` `[workspace.package].version` and every
  workspace member inheriting `version.workspace = true`)
- Go host (`backend/go_orchestrator/devcouncil/version/version.go` `const Version`)
- Git tags (`vX.Y.Z`) and root `CHANGELOG.md`

## SemVer 2.0.0 Rules

Given a version number `MAJOR.MINOR.PATCH`:

1. **MAJOR** (`X.0.0`): Incompatible API, CLI, wire-protocol, or storage schema
   changes that break existing consumers without an automatic migration path.
2. **MINOR** (`x.Y.0`): Backward-compatible new features, new MCP tools or CLI
   subcommands, or additive schema changes that preserve existing reader
   compatibility.
3. **PATCH** (`x.y.Z`): Backward-compatible bug fixes, performance improvements,
   and internal refactorings that do not alter public contracts or schemas.

### Pre-1.0 (`0.y.z`) Convention

While DevCouncil is in `0.y.z`, `release-please` is configured with
`bump-minor-pre-major: true` and `bump-patch-for-minor-pre-major: true`:

- Breaking changes (`!` or `BREAKING CHANGE:` footer) bump the **MINOR**
  version (`0.2.5` -> `0.3.0`).
- New backward-compatible features (`feat:`) and fixes (`fix:`) bump the
  **PATCH** version (`0.2.5` -> `0.2.6`).
- Reaching `1.0.0` is an explicit maintainer milestone; after `1.0.0`, breaking
  changes bump **MAJOR** and features bump **MINOR**.

## Deprecation Windows

Public CLI flags, `--json` response keys, MCP tool names/schemas, and storage
schema reader floors follow a predictable deprecation lifecycle:

1. **Announcement**: Deprecated fields, flags, or schema reader floors are
   documented in `CHANGELOG.md` and emit a deprecation notice when applicable.
2. **Minimum Window**:
   - Pre-1.0 (`0.y.z`): At least **one MINOR release** (and a minimum of **30
     days**) between deprecation announcement and removal.
   - Post-1.0 (`>=1.0.0`): Deprecated interfaces remain supported for the
     remainder of the current **MAJOR** release line (minimum **90 days**) and
     are removed no earlier than the next **MAJOR** release.
3. **Schema Reader Floors**: `rust/devmap-store/src/schema.rs` maintains
   `MIN_READER_SCHEMA_VERSION` and a tested migration ladder. Raising
   `MIN_READER_SCHEMA_VERSION` or dropping a migration step is always a
   breaking change.

## Conventional Commits and Schema Bump Enforcement

Pull requests targeting `main` use [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/)
so `release-please` can compute the next version and generate `CHANGELOG.md`
automatically.

### Tracked Schema Constants

CI (`scripts/check-schema-commit.mjs`) monitors diffs to the four tracked
schema version constants:

| File | Constant | Domain |
| --- | --- | --- |
| `rust/devmap-store/src/schema.rs` | `CURRENT_SCHEMA_VERSION` | DevMap SQLite store schema |
| `rust/dc-store/src/lib.rs` | `SCHEMA_VERSION` | `dc-store` SQLite store schema |
| `rust/dc-store/src/workbench/mod.rs` | `WORKBENCH_SCHEMA` | `dc-store` workbench profile schema |
| `rust/dc-verify/src/wire_gen.rs` | `SCHEMA_VERSION` | `dc-verify` JSON wire schema |

When a pull request modifies any of the constants above, CI fails unless the PR
title, PR body, or a commit in the PR carries one of:

- **Breaking change marker** (required for incompatible or reader-floor-raising
  schema bumps):
  - `!` before `:` in the Conventional Commit header (for example,
    `feat(store)!: drop legacy task lease table` or `fix(verify)!: ...`), **or**
  - A `BREAKING CHANGE:` or `BREAKING-CHANGE:` footer.
- **Minor/feature bump annotation** (permitted only for backward-compatible
  additive schema bumps with an automatic migration):
  - `feat:` or `feat(<scope>):` header (for example,
    `feat(store): add nullable index column in schema 35`).

Plain `fix:`, `chore:`, `refactor:`, or non-conventional headers are rejected
when a tracked schema constant changes.

## Build Identification (`--version`) Contract

All six DevCouncil binaries report both their SemVer product version and their
git build identifier (12-char commit SHA, `-dirty` when built from a modified
tree, `-dirty-unknown` when git status cannot be read within timeout, or
`unknown` outside a git checkout):

- **Rust binaries** (`devmap`, `dcstore`, `dcverify`, `dcgrep`, `dcredact`):
  share the bounded, fsmonitor-free `rust/dc-build-info` crate (`core.fsmonitor=false`,
  `--no-optional-locks`, 10s kill+reap timeout).
  - `devmap --version` / `devmap version --json` emits `build` in JSON and
    `(..., build <id>)` in plain text.
  - `dcstore`, `dcverify`, `dcgrep`, and `dcredact` share
    `dc_proc::cli::version_object`, emitting `"build_id": "<id>"` alongside
    existing JSON keys.
- **Go host binary** (`devcouncil`):
  - Uses `version.BuildID()` from `backend/go_orchestrator/devcouncil/version`.
  - `devcouncil --version` prints `devcouncil <version> (build <id>)`.
  - `devcouncil --version --json` emits `{"ok":true,"id":"host","component":"devcouncil","version":"<version>","build_id":"<id>"}`.

## Automated Release Flow

1. Merging Conventional Commits to `main` runs `.github/workflows/release-please.yml`,
   which opens or updates a release pull request bumping `package.json`,
   `package-lock.json`, `rust/Cargo.toml`,
   `backend/go_orchestrator/devcouncil/version/version.go`, and root
   `CHANGELOG.md` in lockstep.
2. Before merging the release PR, ensure `rust/Cargo.lock` (and
   `rust/gusset-engine/Cargo.lock` if workspace crates changed) matches the
   bumped workspace version (`npm run check:release` verifies lockfile parity).
3. Merging the release PR creates the `vX.Y.Z` tag.
4. Tag creation triggers `.github/workflows/release.yml` (which runs
   `dcrelease`, builds `cargo-dist` archives/installers, and publishes GitHub
   Release notes from `docs/releases/vX.Y.Z.md` if present or the matching
   section of root `CHANGELOG.md`) and `.github/workflows/npm-publish.yml`.
