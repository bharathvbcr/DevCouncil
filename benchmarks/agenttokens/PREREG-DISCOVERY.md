# DevCouncil agent token study: third-party discovery stratum preregistration

Written before any measured live run of the `"discovery"` stratum. Changes after
the first measured run go in a dated **Deviations** section at the end, never
into the text above it.

This protocol extends [PREREG.md](PREREG.md) to evaluate natural-language
codebase discovery on **third-party, multi-language OSS repositories** that
DevCouncil's author does not own and DevMap was not developed against.

## Question

On unfamiliar third-party repositories (Go, TypeScript, Python), does giving
Claude Code the standard DevMap + `dcgrep` retrieval stack (`ArmR`) reduce
token count, USD cost, or wall-clock time on natural-language defect-discovery
tasks without lowering pass rate, compared to vanilla Claude Code (`ArmV`)?

## Arms

Both arms run the same Claude Code binary headless (`claude -p … --output-format
stream-json --verbose --permission-mode bypassPermissions
--no-session-persistence --max-budget-usd 4 --disallowedTools WebFetch
WebSearch`) on the same model (`claude-sonnet-5-5` default), with the exact
same prompt and toolchain. Each run starts from a sealed copy of its arm's
tree, isolated `HOME`, and isolated `CLAUDE_CONFIG_DIR`.

| arm | tree | HOME / config | PATH |
|---|---|---|---|
| **V** vanilla | task tree with every agent instruction file and DevCouncil/DevMap/host-integration artifact removed (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, `.claude`, `.cursor`, `.agents`, `.codex`, `.gemini`, `.mcp.json`, `.devcouncil`, `.devmap`, `opencode.json`, `.windsurf`) | empty, own | curated bin dir (`git`, `rg`, `go`, `node`, `bun`, `cargo`, `pytest`, …); no `devmap` or `dcgrep` |
| **R** discovery | the V tree after the standard DevMap install (`devmap build --manifest --guides`, `devmap integrate claude`, `devmap build --manifest`, exposing `devmap ask --evidence` / `devmap_ask_evidence`) plus `dcgrep index` | empty, own; DevMap MCP server registered | V's bin dir plus `devmap` and `dcgrep` |

### No post-hoc prompt-suffix hacks

`ArmR` refuses `-prompt-suffix` at launch (`run.go` halts before invoking
`claude`). Any guidance about using `devmap ask` or `dcgrep rank` must come
strictly from DevCouncil's shipped installation/guides, never from benchmark-only
prompt suffixes.

## Repositories (all third-party, pinned by commit SHA)

Author-owned repositories (`DevCouncil`, `Manvi`, `GitPulse`, `gusset`,
`Jarvis`) are **excluded** from third-party generalization headline metrics in
`analyze.go` (`ThirdPartyLeaveOneRepoOut` and `isThirdPartyRepo`).

| repo | upstream | pinned SHA | language |
|---|---|---|---|
| `goreleaser` | `https://github.com/goreleaser/goreleaser.git` | `6c40150d9d0b9c01294a51a69abe35f0a865f5f4` | Go |
| `hono` | `https://github.com/honojs/hono.git` | `f6e5ce1473781ffa1fa245c78c4767a78988515c` | TypeScript |
| `pdm` | `https://github.com/pdm-project/pdm.git` | `944a6f8fd09d10e149486675584bdafcf86343c3` | Python |

## Tasks (9 in `tasks-discovery.json`), tuned vs. held-out split fixed now

Every task is a real bug fix from the repository's history reversed on top of
the pinned commit. Each task tree is a fresh single-commit `git init`, so git
history cannot reveal the fix. The fix's test files (`hidden_tests`) are
reverted in the working tree and kept outside the agent's tree until grading.
Prompts describe only the observable defect symptom in natural language without
naming file paths or internal symbols.

Three tasks (one per repository) are designated **`tuned: true`** for
prompt/tooling calibration; the remaining six tasks (two per repository) are
**held-out (`tuned: false`)**. `analyze.go` reports `tuned`, `held-out`,
`discovery`, and `all` separately; a generalization saving may not be claimed
from `tuned` tasks alone or when `tuned` and `held-out` disagree.

| order | id | repo | language | fix commit | hidden test(s) | split |
|---|---|---|---|---|---|---|
| 1 | `goreleaser-mcp-meta-nil` | goreleaser | Go | `8aa47687b4` | `internal/pipe/mcp/mcp_test.go` | tuned |
| 2 | `goreleaser-git-no-remotes` | goreleaser | Go | `7c6f42a370` | `internal/pipe/git/git_test.go` | held-out |
| 3 | `goreleaser-winget-nonascii` | goreleaser | Go | `c7b238fc71` | `internal/pipe/winget/winget_test.go` | held-out |
| 4 | `hono-etag-quoted-commas` | hono | TypeScript | `b3f127207b` | `src/middleware/etag/index.test.ts` | tuned |
| 5 | `hono-etag-retained-case` | hono | TypeScript | `c3053ccf14` | `src/middleware/etag/index.test.ts` | held-out |
| 6 | `hono-cors-vary-origin` | hono | TypeScript | `8bf03c377a` | `src/middleware/cors/index.test.ts` | held-out |
| 7 | `pdm-empty-marker-pyspec` | pdm | Python | `944a6f8fd0` | `tests/models/test_marker.py` | tuned |
| 8 | `pdm-ssl-context-cert` | pdm | Python | `e787640ce8` | `tests/models/test_session.py` | held-out |
| 9 | `pdm-uvx-update-check` | pdm | Python | `626c6aa6ed` | `tests/cli/test_utils.py` | held-out |

### Pre-validation task replacements (recorded before any measured run)

During `prepare` / `validate`, three initial candidates were replaced before
locking `tasks-discovery.json`:
- `goreleaser-snapcraft-variants` (`9d42cc4446`): did not reverse-apply cleanly
  at pinned HEAD due to later edits in `snapcraft_test.go`; replaced with
  `goreleaser-aur-double-template` (`928d14bce2`), whose hunk header fell inside
  a shell template string (`package() {`) and therefore failed the positive
  control of `leakCheck`; replaced with `goreleaser-git-no-remotes`
  (`7c6f42a370`), which seals cleanly and passes `leakCheck` and 3/3 validation.
- `hono-etag-if-none-match-ws` (`f8b7847d75`): did not reverse-apply cleanly at
  pinned HEAD; replaced with `hono-cors-vary-origin` (`8bf03c377a`), which seals
  cleanly and passes `leakCheck` and 3/3 validation.

## Validity gates (all verified before any measured run)

1. **`prepare -arms VR` leak check**: For every task in `ArmR`, `devmap search`
   finds 0 fix-only identifiers, finds 100% of enclosing hunk functions as a
   positive control, and `devmap status --json` reports the index fresh against
   the buggy tree. `dcgrep index` completes cleanly on the buggy tree.
2. **`validate -times 3`**: Every edit task's hidden tests pass 3/3 with the fix
   applied and fail 3/3 by assertion (0 build/setup failures) on the buggy tree.
3. **Binary pins and disk floor**: Every live run verifies the SHA-256 of both
   `devmap` (`-devmap-agent-sha256`) and `dcgrep` (`-dcgrep-sha256`) before and
   after execution, enforces a 20 GiB free-disk floor, and runs `-jobs 1` to
   avoid host-load cache-expiry distortion.

## Design, Budget, and Analysis (fixed now)

- **Repetitions**: `-reps 6` per task per arm (balanced `VR`/`RV` order, 108
  total runs across 9 tasks × 2 arms × 6 reps).
- **Budget caps**: `-cap-usd 100` cumulative hard cap across the study ledger,
  `-run-cap-usd 4` per-run `--max-budget-usd`, `-wall 25m` per agent run,
  `-test-wall 10m` per hidden-test invocation.
- **Metrics recorded per arm and per task**:
  - Pass rate over valid runs (and pass-rate difference `R − V`)
  - Total tokens and uncached tokens (mean over valid, uncensored runs)
  - Cost in USD (`total_cost_usd`)
  - Wall-clock time (`wall_s`, mean over valid, uncensored runs)
  - Tool-exercise rate (`used DevCouncil / valid runs`)
- **Primary comparisons & decision rules**:
  - Unit of inference is the **task** (never the run count).
  - Geometric mean of per-task `R/V` ratios on **both-pass pairs** (tokens,
    cost, and wall time) with 10,000-resample task bootstrap (seed `20261128`),
    reporting both 95% and Bonferroni-adjusted intervals.
  - Separate tables for `all`, `discovery`, `held-out`, and `tuned`.
  - **Leave-one-repo-out sensitivity**: `ThirdPartyLeaveOneRepoOut` recomputes
    the primary held-out `R/V` token ratio leaving out each third-party
    repository (`goreleaser`, `hono`, `pdm`) in turn, explicitly excluding all
    author-owned repositories.
  - A saving is claimed only if the held-out `R/V` primary ratio's Bonferroni CI
    excludes `1.0`, the held-out pass-rate difference lower bound is `> -0.10`,
    and the result does not reverse under leave-one-repo-out or disagree with
    `tuned` tasks. Otherwise the outcome is reported as **no detectable
    difference** (or **cost/regression** if the CI is above `1.0`).
