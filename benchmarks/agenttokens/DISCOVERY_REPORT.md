# Third-party discovery stratum: validation & status report

This report accompanies [PREREG-DISCOVERY.md](PREREG-DISCOVERY.md) and
[tasks-discovery.json](tasks-discovery.json).

## 1. Status of live Claude Code A/B runs

**Live `ArmV` vs. `ArmR` Claude Code sessions have not yet been executed in this
environment** because the build/test sandbox does not contain the `claude` CLI
binary or Anthropic API credentials (`anthropic-account`). No synthetic or
estimated agent-run numbers are reported here.

Everything up to live API execution has been implemented, unit-tested, sealed,
leak-checked, and validated 3× end-to-end against pinned third-party checkouts:
- `benchmarks/agenttokens` Go harness (`ArmR`, `dcgrep` indexing & SHA pinning,
  `-prompt-suffix` guardrail on `ArmR`, `WallS` tracking, `discovery` stratum,
  `tuned`/`held-out` separation, and `ThirdPartyLeaveOneRepoOut` excluding
  author-owned repos): `go vet ./...` and `go test ./...` pass (25/25 tests).
- `agenttokens prepare -arms VR` sealed all 9 tasks for both `ArmV` and `ArmR`
  and passed every leak check and `dcgrep index` build.
- `agenttokens validate -times 3` passed 9/9 tasks (3/3 pass-after, 3/3
  fail-before by assertion, 0 build failures).
- `agenttokens analyze` was verified end-to-end against `tasks-discovery.json`
  for `summary.json` and `REPORT.md` generation.

## 2. Pre-study validity gate results (`prepare` + `validate -times 3`)

Executed against pinned upstream checkouts (`goreleaser@6c40150d`,
`hono@f6e5ce14`, `pdm@944a6f8f`):

| task | repo | split | `ArmR` leak check | `pass-after` | `fail-before (assertion)` | `build-fail` | gate |
|---|---|---|---|---|---|---|---|
| `goreleaser-mcp-meta-nil` | goreleaser | tuned | 0 fix-only known; 1/1 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |
| `goreleaser-git-no-remotes` | goreleaser | held-out | 0 fix-only known; 1/1 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |
| `goreleaser-winget-nonascii` | goreleaser | held-out | 0 fix-only known; 1/1 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |
| `hono-etag-quoted-commas` | hono | tuned | 1 fix-only unknown; 1/1 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |
| `hono-etag-retained-case` | hono | held-out | 1 fix-only unknown; 2/2 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |
| `hono-cors-vary-origin` | hono | held-out | 0 fix-only known; 1/1 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |
| `pdm-empty-marker-pyspec` | pdm | tuned | 0 fix-only known; 1/1 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |
| `pdm-ssl-context-cert` | pdm | held-out | 2 fix-only unknown; 1/1 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |
| `pdm-uvx-update-check` | pdm | held-out | 2 fix-only unknown; 3/3 hunk fns; fresh | 3/3 | 3/3 | 0 | **ok** |

## 3. Offline retrieval context on the same third-party repositories

Before running paid agent sessions, offline retrieval (`benchmarks/retrieval-eval/score.sh`,
5,000 bootstrap resamples, seed `20261029`) was measured on these exact pinned
commits (plus `starship@ebcaaecd`) comparing `dcgrep rank` (`A`),
`devmap ask --evidence` (`ask`), and their RRF fusion (`A+ask`):

| repo (language) | query set (n) | `A` (`dcgrep rank`) MRR | `ask` (`devmap ask --evidence`) MRR | `ask - A` [95% CI] | `A+ask` MRR | `A+ask - A` [95% CI] |
|---|---|---:|---:|---|---:|---|
| `goreleaser` (Go) | commit (148) | 0.356 | 0.328 | −0.028 [−0.104, +0.049] | 0.501 | +0.144 [+0.074, +0.215] |
| `goreleaser` (Go) | stranger no-docs (15) | 0.566 | 0.240 | −0.326 [−0.563, −0.080] | 0.520 | −0.046 [−0.253, +0.164] |
| `hono` (TS) | commit (232) | 0.691 | 0.432 | −0.259 [−0.317, −0.202] | 0.567 | −0.124 [−0.175, −0.074] |
| `hono` (TS) | stranger no-docs (15) | 0.377 | 0.294 | −0.083 [−0.314, +0.141] | 0.471 | +0.094 [−0.099, +0.297] |
| `pdm` (Python) | commit (203) | 0.498 | 0.444 | −0.054 [−0.114, +0.008] | 0.576 | +0.078 [+0.023, +0.135] |
| `pdm` (Python) | stranger no-docs (15) | 0.306 | 0.472 | +0.166 [−0.090, +0.401] | 0.401 | +0.095 [−0.088, +0.247] |

On third-party repositories, standalone `devmap ask --evidence` trails `dcgrep
rank` on 5 of 6 slices (significantly on `hono` commit and `goreleaser`
stranger-nodocs), while RRF fusion `A+ask` helps on `goreleaser` and `pdm`
commits but still trails `A` on `hono` commits. This makes live `ArmV` vs.
`ArmR` testing especially important: offline retrieval alone does not guarantee
an end-to-end agent saving.

## 4. Operator commands to execute the live A/B study

Once `claude`, `anthropic-account`, `devmap`, `dcgrep`, `go`, `bun`, and a
`pdm` Python environment (`pytest`, `pytest-mock`) are available:

```bash
cd benchmarks/agenttokens
go build -o /tmp/agenttokens .

DEVMAP_BIN=/path/to/devmap
DCGREP_BIN=/path/to/dcgrep
DEVMAP_SHA=$(sha256sum "$DEVMAP_BIN" | awk '{print $1}')
DCGREP_SHA=$(sha256sum "$DCGREP_BIN" | awk '{print $1}')

# 1. Seal Arms V and R with leak checks
/tmp/agenttokens prepare \
  -task-file tasks-discovery.json \
  -devtools /path/to/third-party-repos \
  -bench "$HOME/.local/share/dc-agent-bench-discovery" \
  -devmap-agent "$DEVMAP_BIN" -devmap-agent-sha256 "$DEVMAP_SHA" \
  -dcgrep "$DCGREP_BIN" -dcgrep-sha256 "$DCGREP_SHA" \
  -arms VR

# 2. Verify 3/3 pass-after and fail-before
/tmp/agenttokens validate \
  -task-file tasks-discovery.json \
  -devtools /path/to/third-party-repos \
  -bench "$HOME/.local/share/dc-agent-bench-discovery" \
  -times 3

# 3. Smoke check (1 cheap run per arm)
/tmp/agenttokens smoke \
  -task-file tasks-discovery.json \
  -bench "$HOME/.local/share/dc-agent-bench-discovery" \
  -devmap-agent "$DEVMAP_BIN" -devmap-agent-sha256 "$DEVMAP_SHA" \
  -dcgrep "$DCGREP_BIN" -dcgrep-sha256 "$DCGREP_SHA" \
  -arms VR

# 4. Run preregistered study (6 reps, single worker, $100 hard cap, $4/run cap)
/tmp/agenttokens run \
  -task-file tasks-discovery.json \
  -bench "$HOME/.local/share/dc-agent-bench-discovery" \
  -devmap-agent "$DEVMAP_BIN" -devmap-agent-sha256 "$DEVMAP_SHA" \
  -dcgrep "$DCGREP_BIN" -dcgrep-sha256 "$DCGREP_SHA" \
  -arms VR -reps 6 -jobs 1 -cap-usd 100 -run-cap-usd 4 \
  -tag discovery-v1

# 5. Analyze and write summary.json + REPORT.md
/tmp/agenttokens analyze \
  -task-file tasks-discovery.json \
  -bench "$HOME/.local/share/dc-agent-bench-discovery" \
  -tag discovery-v1
```
