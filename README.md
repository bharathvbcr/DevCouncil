<p align="center">
  <img src="docs/assets/logo.png" alt="DevCouncil Logo" width="128" height="128" />
</p>

# DevMap, by DevCouncil

**Surface partial caller graphs and regression suspects for your coding agent locally.**

DevMap is a local, symbol-level code graph for Claude Code, Cursor, Codex and
other agents. It answers "who calls this?", "what does this change reach?",
"which tests should I run?" and "what is dead?" locally from the command line
or over MCP. No model key, no account, no cloud: the index lives
in a `.devmap/` directory in your repository (add it to `.gitignore`).
In our [multi-repo accuracy benchmark](benchmarks/results/accuracy/20261225-peer-impact/REPORT.md)
(80 breaking PRs and 40 `git bisect` regressions across 8 external repos at 3
repeats), **blast-radius completeness is refuted** (`devmap impact` 51.3% micro
recall with 82.5% `walk_incomplete`; `devmap blast` 48.6% recall with 100.0%
`complete: false` vs `rg` 82.4% recall, on a truth selected by name, which
favours `rg`), so treat impact/blast output as a
partial lower bound rather than a complete breakage check. **Regression suspects
is also refuted** against `git blame` recency (`52.5%` vs `50.0%` Hit@1; `72.5%`
vs `90.0%` Hit@5; `0.606` vs `0.660` MRR; `0.0%` fatal refusal, `82.5%`
`complete: false`).

[![Website](https://img.shields.io/badge/website-devcouncil.vbcr.dev-10B981?style=flat&logo=safari&logoColor=white)](https://devcouncil.vbcr.dev/)
[![CI](https://github.com/bharathvbcr/DevCouncil/actions/workflows/ci.yml/badge.svg)](https://github.com/bharathvbcr/DevCouncil/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/bharathvbcr/DevCouncil)](https://github.com/bharathvbcr/DevCouncil/releases)
[![npm version](https://img.shields.io/npm/v/devcouncil)](https://www.npmjs.com/package/devcouncil)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE)

![DevMap interactive dependency map and symbol graph](docs/assets/DevMap.png)

## Install

### Prebuilt DevMap (installer scripts pending v0.2.5; use Cargo or a release archive until then)

<!-- BEGIN GENERATED: devcouncil-prebuilt-install -->
> **Release status:** The latest published GitHub Release (`v0.2.3`) omits `devmap-cli-installer.sh` and `devmap-cli-installer.ps1`. Prebuilt installer URLs will be promoted here automatically once `v0.2.5` publishes verified installer assets. Until then, install from source or Cargo:

macOS and Linux (from a clone or Cargo):

```bash
cargo install --git https://github.com/bharathvbcr/DevCouncil.git --locked devmap-cli
```

Windows (PowerShell):

```powershell
cargo install --git https://github.com/bharathvbcr/DevCouncil.git --locked devmap-cli
```
<!-- END GENERATED: devcouncil-prebuilt-install -->

The installers put one self-contained `devmap` binary in `~/.local/bin` and add it to `PATH`. You can also download the archive for your platform (macOS arm64 and x86_64, Linux x86_64, Windows x64) from [Releases](https://github.com/bharathvbcr/DevCouncil/releases) and check it against its `.sha256`.

### Choose your install scope (from source or companion suite)

| Scope | What it installs | Command (from a clone) |
|---|---|---|
| **DevMap only** | `devmap` code graph CLI + MCP server | `bash scripts/install.sh --only=devmap` |
| **Analysis suite** (for Manvi & Waylode) | `devmap`, `dcstore`, `dcverify`, `dcgrep`, `dcredact` | `bash scripts/install.sh analysis` |
| **Full DevCouncil** | Go host (`devcouncil` / `dev`) + analysis suite (requires Go + sibling `../gusset`) | `bash scripts/install.sh` |

### Verify your installation

```bash
export PATH="$HOME/.local/bin:$PATH"   # ensure ~/.local/bin is in ~/.zshrc or ~/.bashrc
devmap --version
devmap doctor --json
```

See the [quickstart](docs/quickstart.md) for Windows presets, Cargo-only install (`cargo install --git ... devmap-cli`), schema-consumer checks, and troubleshooting.

## Sixty seconds with DevMap

```bash
cd your-project
devmap build --manifest          # index the repository
devmap search config             # find real symbol names to ask about
devmap explore parse_config      # definition, source, callers, callees
devmap impact parse_config       # everything that reaches it, transitively
devmap affected parse_config     # test files reached through its callers
devmap dead                      # dead-code candidates, each with a confidence
```

Replace `parse_config` with a name `search` printed. Then give your agent the
same answers:

```bash
devmap integrate claude --dry-run   # list the repo files and global MCP entries it would write
devmap integrate claude             # or cursor, codex, antigravity, opencode, warp
```

## What your agent can ask

| Question | Command | MCP tool |
|---|---|---|
| Where is this defined, and what surrounds it? | `devmap explore NAME` | `devmap_explore` |
| What breaks if I change it? | `devmap impact NAME` | `devmap_impact` |
| What would this unsaved edit break? | `devmap preview --file F --content -` | `devmap_preview` |
| Which tests should I run? | `devmap affected NAME` | `devmap_affected_tests` |
| What did my last commits reach? | `devmap blast --since REV` | `devmap_blast` |
| Which commit could have caused this bug? *(refuted vs `git blame` recency: 72.5% vs 90.0% Hit@5, 0.0% fatal refusal, 82.5% `complete: false`; [report](benchmarks/results/accuracy/20261225-peer-impact/REPORT.md))* | `devmap suspects SYMPTOM --since REV` | `devmap_suspects` |
| Where is the code for a behaviour I can't name? | `devmap ask "QUESTION"` | `devmap_ask_evidence` |
| What can I safely delete? | `devmap dead` | `devmap_dead_symbols` |

Every answer says what it left out. `truncated`, `walk_incomplete` and
per-row `confidence` separate "nothing calls this" from "the index could not
tell". Treat dead-code rows as candidates to check, not a delete list.

> **Discovery benchmark status:** In offline multi-repo retrieval evaluation
> across DevCouncil and four pinned third-party repositories (Go, Rust,
> TypeScript, Python), standalone `devmap ask --evidence` trails `dcgrep rank`
> (BM25) on DevCouncil stranger queries and on most third-party slices, while
> reciprocal-rank fusion (`dcgrep rank` + `devmap ask --evidence`) improves
> over BM25 on DevCouncil, GoReleaser, and PDM commit-subject queries. See
> [retrieval evaluation](docs/devmap/design/retrieval-eval.md) for all raw
> results and reproduction commands, and
> [PREREG-DISCOVERY.md](benchmarks/agenttokens/PREREG-DISCOVERY.md) /
> [DISCOVERY_REPORT.md](benchmarks/agenttokens/DISCOVERY_REPORT.md) for the
> preregistered third-party agent A/B study (`ArmV` vs. `ArmR`).

## Why DevMap

- **It answers before the edit.** `preview` diffs an unsaved buffer against the
  index and names the calls a removal would break. `affected` picks the tests
  to run.
<!-- BEGIN GENERATED: benchmark-summary -->
- **Measured performance (including losses).** Benchmarks live in separate dated sessions and are never mixed across corpora or builds:
  - **2026-12-30: 11 local tools on `click`, `zap`, `ripgrep`, `zod` (min of 2 interleaved repetitions).** Lowest time by number of repositories: cold index: DevMap on 4; unchanged refresh: DevMap on 4; one-file edit: DevMap on 3, Gortex on 1; CLI symbol search: DevMap on 4; CLI callers: DevMap on 4; warm MCP search: DevMap on 3, CodeGraph on 1. Smallest store: Aider on 4. Raw data: [REPORT.md](benchmarks/results/competition/20261230-peer-stages/REPORT.md) · [summary.json](benchmarks/results/competition/20261230-peer-stages/summary.json) · [provenance.json](benchmarks/results/competition/20261230-peer-stages/provenance.json).
  - **2026-12-30 (large-repo): 11 local tools on `DevCouncil` (5,192 files, min of 1 interleaved repetitions).** Lowest time by number of repositories: cold index: CodeQL on 1; unchanged refresh: DevMap on 1; one-file edit: DevMap on 1; CLI symbol search: DevMap on 1; CLI callers: CodeGraph on 1; warm MCP search: CodeGraph on 1. Smallest store: SCIP on 1. Raw data: [REPORT.md](benchmarks/results/competition/20261230-peer-stages-large/REPORT.md) · [summary.json](benchmarks/results/competition/20261230-peer-stages-large/summary.json) · [provenance.json](benchmarks/results/competition/20261230-peer-stages-large/provenance.json).
  - **2026-12-25: direct-caller F1 against compiler indexes of `click`, `zap`, `ripgrep`, `zod`, better of CLI and MCP:** CodeQL 1.000, CodeGraph 0.988, Serena 0.968 (1 of 120 symbols unverified), DevMap 0.949, Graphify 0.901, Gortex 0.901, codebase-memory-mcp 0.891, GitNexus 0.839. Raw data: [REPORT.md](benchmarks/results/competition/20261225-peer-accuracy/REPORT.md).
  - **2026-11-05 — DevMap 0.2.5 (schema 29) vs Orbit (`orbit 0.163.0-38-g3d379c2`), 5 repositories, min of 5 interleaved reps:** Orbit beat DevMap on **4/5 cold indexes** (1.7×–2.7× faster), **4/5 one-file edits** (1.3×–3.2× faster), **4/8 symbol queries** (median of 5), **5/5 store sizes** (3.4×–4.7× smaller), and **3/5 cold peak RSS** cells. DevMap led **4/5 unchanged refreshes** (Orbit led `scholarlm` at 0.17 s vs 0.34 s) and `scholarlm` cold index (7.39 s vs 10.70 s) and one-file edit (3.20 s vs 18.08 s). In the 2026-11-19 follow-up on 4 repos, DevMap `290e355b` retired **2.3×–9.9×** Orbit's instructions on one-file edits. Raw data: [REPORT.md](benchmarks/results/competition/20261105-orbit/REPORT.md) · [summary.json](benchmarks/results/competition/20261105-orbit/summary.json) · [provenance.json](benchmarks/results/competition/20261105-orbit/provenance.json).
  - Full per-tool tables, min/median/max spreads, historical pre-gate archive (`20260914-v0.2.2`), and methodology: [DevMap benchmark comparison](docs/devmap/comparison.md) · [Competition run index](benchmarks/results/competition/README.md).
<!-- END GENERATED: benchmark-summary -->
- **It stays local.** One native binary and a SQLite store per repository. No
  account, no API key, no model in the loop.

## The rest of DevCouncil

DevMap is the engine most people want. DevCouncil is the full set of modules it
belongs to. Each one is a separate binary you can install, run and update on
its own:

| Module | What it does | Install |
|---|---|---|
| `devmap` | Code graph: callers, impact, affected tests, dead code, MCP server | Prebuilt (above) |
| `devcouncil` (`dev`) | Go host: task MCP server, task leases, agent integration, specs and DAG workflows, `verify` orchestration, unified `search` | From source |
| `dcstore` | SQLite task and workbench store: tasks, leases, evidence records, gaps | From source |
| `dcverify` | Deterministic checks on an agent's diff: planned scope, stubs, test rigor, changed-line coverage ([120-PR A/B report](benchmarks/results/prgate/REPORT.md): 100% precision, 44% defect recall, 1.67% fail-closed degraded rate after bounded same-width parse repair, 4.34 ms median; subtle logic bugs remain outside static checks) | From source |
| `dcgrep` | Ignore-aware text search with optional trigram index and BM25 ranking | From source |
| `dcredact` | Credential redaction over a JSON-on-stdio contract, failing closed | From source |

`bash scripts/install.sh` from a clone builds and installs the whole set; the
[quickstart](docs/quickstart.md) covers presets and Windows. How the modules fit
together, and which apps (Manvi, Waylode) consume which, is in the
[architecture](docs/architecture.md). The task loop that ties the host, store and
verifier together is in the [task workflow](docs/workflow.md) and the
[MCP loop](docs/hero-loop.md). [Waylode](https://gitpulse.vbcr.dev/) (formerly GitPulse),
a desktop command centre for parallel coding agents, uses DevMap for its
collision radar.

## Philosophy

DevCouncil is built around deterministic truth and modular engines before the edit: query impact first, keep uncertainty explicit (`truncated`, `walk_incomplete`, per-row `confidence`), never launder a degraded or overridden check into a clean pass, and keep every component usable on its own without a cloud key, turn loop, or GUI. Every local DevCouncil engine (`devmap`, `dcstore`, `dcverify`, `dcgrep`, `dcredact`, `devcouncil pr-gate`, local `devmap federate`) and public OSS PR Gate is free and open source (`MIT OR Apache-2.0`) with zero sign-in (`Waylode Primary`); optional hosted infrastructure (`Waylode Labs` over `gitpulse-relay`) covers only private-repo hosted PR gates, remote R2 `devmap cache` storage, and cross-repo org federation. PR Gate quality is measured and regression-gated in CI across 120 labeled pull requests in 3 repositories ([PR Gate A/B report](benchmarks/results/prgate/REPORT.md): `stub_ast_fallback` reduced from 20 to 2, degraded rate `15.00% -> 1.67%`, 0% false blocks, 44.00% deterministic defect recall). Read [DevCouncil's engineering philosophy](docs/PHILOSOPHY.md) and the cross-repo [stack boundaries](specs/003-stack-boundaries-and-non-overlap/spec.md).

## Documentation

| Topic | Guide |
|---|---|
| Install, build from source, first query | [Quickstart](docs/quickstart.md) |
| Editor and agent setup | [Integration](docs/coding-cli-integration.md) |
| Symbols, impact and evidence limits | [Code graph](docs/code-graph.md) |
| Commands and flags | [CLI reference](docs/cli-reference.md) |
| Components and state ownership | [Architecture](docs/architecture.md) |
| Task workflow and verification | [Workflow](docs/workflow.md) and [MCP loop](docs/hero-loop.md) |
| Security boundaries | [Repository input and verification boundaries](docs/SECURITY_BOUNDARIES.md) |
| Privacy & telemetry notice | [PRIVACY.md](PRIVACY.md) · [Security policy](SECURITY.md) |
| Everything else | [Documentation index](docs/README.md) |

## License

Dual-licensed under either the [MIT License](LICENSE-MIT) or the [Apache License, Version 2.0](LICENSE-APACHE) (`MIT OR Apache-2.0`), at your option, with Developer Certificate of Origin 1.1 (`Signed-off-by:` required; see [DCO.txt](DCO.txt)). See [LICENSE](LICENSE), [NOTICE](NOTICE), [PRIVACY.md](PRIVACY.md), and [CONTRIBUTING.md](CONTRIBUTING.md). The Python CLI, its release lineage and its historical
workflow certifications are retired; current native source and installed
binary identities must be checked separately.

- **[tree-sitter (`tree-sitter/tree-sitter`)](https://github.com/tree-sitter/tree-sitter)** (`Max Brunsfeld & contributors`, MIT) — Multi-language AST parsing in `devmap`.
- **Code-Intelligence Benchmark Peers** — Comparative evaluation harnesses in [`benchmarks/`](benchmarks/README.md) benchmark against [GitNexus](https://github.com/abhigyanpatwari/GitNexus) (`Abhigyan Patwari`), **CodeGraph**, **Graphify**, **Gortex**, and **codebase-memory-mcp**.
