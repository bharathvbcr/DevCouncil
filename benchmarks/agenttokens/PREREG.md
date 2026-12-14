# DevCouncil agent token study: preregistration

Written before the first measured run. Changes after the first measured run go
in a dated **Deviations** section at the end, never into the text above it.

## Question

Does installing DevCouncil reduce what a coding agent spends, in tokens and in
dollars, to complete hard tasks on real repositories, without lowering how
often it completes them?

## Arms

All three arms run the same Claude Code binary (2.1.332 at registration) headless
(`claude -p … --output-format stream-json --verbose --permission-mode
bypassPermissions --no-session-persistence --max-budget-usd 4
--disallowedTools WebFetch WebSearch`) on **claude-sonnet-5-5**, with the same
prompt and the same toolchain. Each run starts from a sealed APFS clone of its
arm's tree, HOME and config dir, so nothing (memory, sessions, index updates,
edits) carries from one run to the next.

| arm | tree | HOME / config | PATH |
|---|---|---|---|
| **P** full install | the D install with the Dev Map Claude plugin installed first, as docs/devmap/README.md ("Claude Code") documents it: `devmap claude plugin`, then `claude plugin marketplace add <bundle>` and `claude plugin install devmap@devmap-local` (user scope), through Claude Code's own CLI. The plugin brings the MCP server, skills and hooks (SessionStart index brief, UserPromptSubmit, PostToolUse re-index, SessionEnd report); `integrate claude` then holds back its duplicate MCP entry. | empty, own; plugin enabled there | as D |
| **V** vanilla | task tree with every agent instruction file and DevCouncil/DevMap/host-integration artifact removed (CLAUDE.md, AGENTS.md, GEMINI.md anywhere; .claude, .cursor, .agents, .codex, .gemini, .mcp.json, .devcouncil, .devmap at the root) | empty, own | curated bin dir (git, rg, go, node, bun, cargo, …), no DevCouncil, Waylode or GitPulse binary, no build-lease shim |
| **D** DevCouncil | the V tree after DevCouncil's documented install, run in the arm's own HOME: `devmap build --manifest --guides`, `devmap integrate claude`, `devmap build --manifest` (docs/quickstart.md §2, §4) | empty, own; the install registers the devmap MCP server there | V's bin dir plus `devmap` |

All three arms get user settings `{"enableAllProjectMcpServers": true, "claudeMdExcludes":
["<operator home>/.claude/CLAUDE.md", "<operator home>/.claude/**"]}`. The
exclusion is needed because Claude Code 2.1.332 reads the operator's
`~/.claude/CLAUDE.md` from the real home directory even with HOME and
CLAUDE_CONFIG_DIR redirected. Measured 2026-11-28 with three Haiku probes, total
$0.003: with the exclusion, no instruction file is loaded in V; with
`--setting-sources project,local` alone, the global file still loads. That file
tells agents to navigate with DevMap, so without the exclusion the control arm
would carry the treatment's instructions.
The environment is built from nothing (no shell profile, no operator settings,
plugins or hooks); the API credential is injected by `anthropic-account exec`
and the launcher refuses to run without one.

## Tasks (16), strata fixed now

Every repository is one DevCouncil's author owns and DevMap was developed
against; that is disclosed with every number.

**edit (10 after validation; 11 registered):** a real bug fix from the repository's history, reversed on top of
the pinned commit. Each task tree is a fresh `git init` with one commit, so no
git command can reach the fix. Its tests are reverted too, and the fix's tests,
taken from the pinned commit, are kept outside the tree until grading. The prompt
describes the symptom, not the location. Where a hidden test calls a function
the fix introduced, the prompt names that function and signature
(jarvis-redact-overlap). For that task, validation checks fail-before against
the pre-fix one-at-a-time algorithm under that name (`validate_shim`), so the
buggy side fails by assertion rather than by a missing function. Grading discards test files the agent added or edited,
lays the hidden tests over the tree, and runs only the named tests; exit 0 is a
pass.

| id | repo | fix | language |
|---|---|---|---|
| dc-proc-replace-refs | DevCouncil | 6652f3458b | Go |
| ~~dc-verify-blob-mode~~ | DevCouncil | 83bc4d16bf | Go: **dropped at validation**. The reversed tree does not compile, because later commits use the fix's `blobKey`. |
| dc-lappi-hunk-bound | DevCouncil | f2d194e70c | Go |
| dc-dcrelease-artifacts | DevCouncil | b1021c7881 | Go |
| manvi-script-walltime | Manvi | 8a5c7ef859 | Go |
| manvi-lease-owner | Manvi | 9e3330ff03 | Go |
| manvi-serve-casevariant | Manvi | bb4a41d537 | Go |
| jarvis-redact-overlap | Jarvis | 14659a739f | Go |
| jarvis-child-creds | Jarvis | 1ff4705277 | Go |
| gitpulse-plane-unplaced | Waylode (GitPulse) | eb287599f7 | TypeScript |
| gitpulse-graph-banner | Waylode (GitPulse) | 3c56b82a32 | TypeScript |

Dependencies are checked out beside each task's repository at the commits the
repository itself pins, so the tree builds the way its own tooling builds it.
Manvi gets DevCouncil and gusset at their pinned HEADs (486b07b4, cce5c673). Its own
scripts/module-pins.txt names DevCouncil 63ca82ea, but Manvi 99f219be does not
build there (it calls dc.CategoryForGapType and others that are not in that commit),
so the pin is stale. Validation showed this on 2026-11-28.
Jarvis gets Manvi a86369b6, DevCouncil 2acef200 and gusset 19383ad
(upstream.lock.json), plus the go.work its `dev` tool generates. DevCouncil gets
gusset at its pinned HEAD. Siblings are stripped of agent files like the task
tree and are not indexed in D.

**callers (4):** list every direct non-test caller of a named function, one
`CALLER <name> <path>` line each. Keys were read site by site from source
(rg plus the enclosing declaration, every matched line read), not from DevMap.
A key entry matches on name and path together. Pass at recall ≥ 0.85; lines not
in the key are reported, not penalised, because the key cannot rule out a true
caller it missed. This stratum is DevMap's best case and is **never the
headline**.

| id | repo | callers |
|---|---|---|
| dc-callers-newgitsession | DevCouncil (Go) | 9 |
| dc-callers-runbounded | DevCouncil (Go) | 7 |
| manvi-callers-newresolver | Manvi (Go) | 12 |
| dc-rust-callers-worktreeroot | DevCouncil (Rust) | 9 |

**neutral (1):** manvi-neutral-maxsteps, an answer that lives in prose and
comments, where a code graph should not help. Three facts, all required.

## Validity gates (before any measured run)

1. `agenttokens validate -times 3`: every edit task's hidden tests fail on the
   buggy tree and pass with the fix's source changes, 3 of 3 times each. A task
   that is not 3/3 both ways (manvi-script-walltime is a timing race) is
   dropped, and the drop is recorded here before measuring.
2. Leak check, arms D and P, at prepare: through `devmap search`, the agent's
   own interface, no identifier only the fix declares is known to the index
   (the store holds names, spans and hashes, not source text); as a positive
   control, the functions enclosing the reverted hunks are found; and
   `devmap status` reports the index fresh against the buggy tree (no pending
   files, no rebuild required). A tree where that cannot be shown is refused.
3. **devmap pin and disk floor.** Every D and P snapshot was installed with devmap 0.2.5
   (build 5266e2c5e76f-dirty), sha256 `eebe0443…edbf9`, and the sealed
   `.mcp.json`, `.claude.json` and plugin hooks name that binary's absolute
   path. Every run hashes the binary before it starts and after it ends; any
   other hash makes the run invalid and halts the study, because a reinstall
   would change the treatment mid-study. Each row records the hash and the
   host load average. A run also refuses to start below 20 GiB free disk
   (a full disk fails hidden tests for reasons that are not the agent's). A
   refusal before launch halts the study and is neither recorded nor charged.
4. `agenttokens smoke`: one cheap run per arm. V reports no MCP server; D
   reports devmap connected and its guide loaded.

## Run validity, per run

- **Invalid** (excluded, and the pair is excluded from paired statistics): no
  result event without the wall bound; a provider error (overload, auth, rate
  limit, network); in V, any shell command naming a DevCouncil binary or any
  connected MCP server (a control leak).
- **Censored**: the 25-minute wall bound reached before a result event. It is
  the agent's failure, so it counts as a fail in the pass rate. Its usage is
  unknown, so it is left out of the token and cost means and counted there.
  The ledger charges it at the per-run ceiling.
- A run that hits `--max-budget-usd` is a valid run with known usage and is
  graded as it stands.
- Arm D runs with zero DevCouncil calls are kept and counted as
  "not exercised".

## Metrics

Per run, from the stream's result event, summed over **every** model in
`modelUsage` (main model, subagents, background model):
- **total tokens** = input + cache read + cache write + output;
- **cost** = `total_cost_usd`;
- each class separately, and **uncached tokens** = input + cache write + output.
  Total tokens are dominated by cache reads, which cost about a tenth of fresh
  input, so a token claim is always shown beside the cost claim and the class
  breakdown.

## Analysis (fixed now)

Unit of inference: the **task** (n = 16 or fewer, never the run count).

- Per task and arm: mean total tokens and mean cost over valid, uncensored runs,
  and the pass rate over valid runs.
- Pooled effect: the geometric mean over tasks of the per-task ratio (D/V,
  P/V; P/D secondary), with
  a 95% percentile bootstrap over tasks (10,000 resamples, seed 20261128).
  Saving = 1 − ratio.
- **Primary (the number that may be quoted):** total tokens over **all tasks**,
  on **both-pass pairs** (a (task, rep) where both arms passed), so a cheap
  failure can never count as a saving. Reported with the edit-stratum value
  beside it, and with the pass-rate difference treated − V (bootstrap over
  tasks).
- Secondary: cost on both-pass pairs; tokens and cost over all valid runs; each
  stratum separately; per-task within-arm CV (the noise floor).
- A saving is claimed only if the CI of the primary ratio excludes 1 **and** the
  pass-rate difference's CI lower bound is above −0.10. A CI that includes 1 is
  reported as no detectable difference, in those words.
- Every task's row is published, including tasks where a treated arm cost more.
- Sensitivity: the primary recomputed leaving out each repository's tasks in
  turn, and run totals per arm (graded, censored, invalid).
- Cost and uncached tokens depend on prompt-cache expiry, which depends on
  wall time: in the pilot, a 606 s wait for a background test let the cache
  lapse, and the next turn rewrote about 49k cache tokens with no cache reads.
  Host load therefore moves cost, so each row records the load average and
  the main study runs one unit at a time (`-jobs 1`).

## Design

Three arms, V, D and P. Reps per task: **6**, so every task runs each of the 6
arm orders exactly once and each arm holds each position twice per task (the
schedule takes the permutations in turn, offset by task). At most 2 units are in
flight at once because of host memory pressure; a unit runs its three arms in
sequence.

**Primary comparisons:** D/V and P/V, sharing alpha 0.05 by Bonferroni. Each
saving claim uses the 97.5% interval and the pass-rate guard on the adjusted
lower bound. P/D is secondary.

**Exercise:** for each treated arm, report the share of valid runs that called
DevCouncil at all (an MCP tool or the devmap CLI). A treated arm whose agent
never calls DevCouncil measures the install's overhead, not its navigation, and
the report says so.

## Budget

Hard cap **$200** across every tag (the owner asked for quality over spend; the projection at 6 reps × 3 arms is about $30–60), pilot and smoke included, enforced by a
ledger: a run is refused when spent + the per-run ceiling ($4) would cross the
cap. If the pilot projects that 3 reps of all 16 tasks do not fit, tasks are
dropped in descending `order` (tasks.json) until they do, and the drop is
recorded here before measuring.

## Pilot (disclosed, not in the data)

Run 2026-11-28 under tag `pilot`, before P existed, and not pooled. Tasks:
dc-lappi-hunk-bound, manvi-lease-owner and dc-callers-runbounded; arms V and D;
1 rep. All 6 runs were valid and all passed, for $0.46 in total. **Arm D called
DevCouncil in 0 of 3 runs**: the devmap server was connected and the guide was
loaded, but Sonnet used only Bash, Read and Edit. Token ratios D/V were 1.06,
0.90 and 0.93, all within noise. (The 0.35 first reported for
manvi-lease-owner was a parser fault: that V session emitted three result
events, because a background test finishing after the answer woke the agent
twice, and the parser summed their usage, which is cumulative per session.
The parser now takes usage and cost from the last result event and sums turns;
a test pins it.) This is why arm P (the plugin, with its hooks) was
added and why exercise is reported, and it was decided before any measured run.
Per-run cost was $0.03–0.19, so the cap is no constraint at 6 reps.

Arm P pilot, tag `pilot-p`, same 3 tasks, Sonnet, 1 rep, 2026-11-29: all 3
valid and passed ($0.23). **P called DevCouncil in 0 of 3 runs** (172,978 /
240,736 / 74,197 tokens against V's 159,914 / 223,973 / 75,279). The plugin
was live: devmap connected from the plugin, the SessionStart brief was
injected, the PostToolUse hook re-indexed during the run, and SessionEnd
wrote its report. UserPromptSubmit, run by hand on the callers prompt,
injects nothing. In the callers run the agent loaded `devmap_impact`
through ToolSearch and then answered from two greps. V finishes these tasks
in 3–8 tool calls, which leaves little navigation to save.

Directed probe, tag `probe-directed`, arm P with one sentence appended to
the prompt ("Navigate this repository with DevMap: use the devmap MCP tools
(or the devmap CLI) to find code, callers and tests before searching or
reading files."). A first dc-lappi-hunk-bound run passed (147,815 tokens,
0 DevCouncil calls), but its transcript was lost: while the host's disk was
critical (around 01:05–01:12 UTC on 2026-11-29), a cache sweep deleted the
whole bench directory under ~/Library/Caches, along with the go build cache.
That took every sealed tree, the hidden tests, all transcripts and the
ledger (about $0.75). The bench now lives in ~/.local/share/dc-agent-bench,
and every tree is prepared and validated again before any measured run.
Rerun there (2026-11-29, Sonnet, 1 rep each):
- dc-lappi-hunk-bound: 0 DevCouncil calls, 174,764 tokens.
- dc-callers-runbounded: `devmap_impact` once, then the same grep vanilla
  uses, 76,068 tokens and $0.053 (vanilla pilot: 75,279 and $0.033).
- manvi-callers-newresolver: `devmap_impact` once, then grep, 79,934 tokens
  and $0.066 (vanilla, tag `baseline-v`: 55,868 and $0.030, 3 turns).
- A two-hop callers question on NewResolver (diagnostic only, no key):
  vanilla 116,678 tokens, $0.083, 5 turns; directed P 93,634 tokens, $0.104,
  3 turns. Fewer tokens but more dollars, because the impact answer and the
  install overhead are cache writes.

Symptom-only prompts (tag `headroom-sym`, 2026-11-29). Three edit prompts
were rewritten to describe the behaviour without naming identifiers or
constants, and run once in V and P. Vanilla needed 7, 15 and 10 turns. P
called DevCouncil in 0 of 3. Across every unprompted treated run so far the
count is **0 of 9**.

Install overhead, measured from the first request of each headroom-sym pair:
P's first request writes 10.6–10.8k tokens to cache against V's 5.5–5.6k, so
the plugin and guide add about 5.2k tokens that every later request re-reads.

devmap's answer size, measured with `devmap impact NewResolver` in a P
tree: at depth 1, 12,776 bytes (32 callers, 18 of them tests) against
`tokens_used: 800`; at depth 3, 29,697 bytes against `tokens_used: 2000`
(the default budget), truncated with 147 of 227 hidden. The impact tool has
no test filter or compact mode.

Claude Code 2.1.332 ignores TMPDIR for its own task outputs and writes them
under the shared /private/tmp/claude-<uid>; two probe runs globbed that
root. Runs now set CLAUDE_CODE_TMPDIR to their own tmp (verified: outputs
land inside the run), and the answer-leak check refuses any tool input that
reaches the shared root.

## Deviations

(none yet)


Wording prototype, (c) of the owner's plan, 2026-11-29 (tags `diag-V`,
`diag-P`, `diag-L`, `diag-LX`; diagnostic, not the study). Six tasks
(two callers, one two-hop callers, three symptom-only edits), 2 reps per
variant, Sonnet, interleaved by rep. Variants, laid over sealed trees with
`-overlay`:
- **P**: the current install.
- **L**: P with CLAUDE.md and AGENTS.md replaced by a 1,073-byte guide that
  names the CLI commands for callers (`devmap impact <Name> --depth 1 | grep
  -v _test`), declarations, tests and unknown behaviours, and says what the
  depth warning means.
- **LX**: D with the same lean guide.

| variant | used DevCouncil | passed | tokens / V (geo. mean over tasks) | cost / V |
|---|---|---|---|---|
| P | 1/12 | 12/12 | 1.42 | 1.57 |
| L | 8/12 | 12/12 | 0.83 | 0.99 |
| LX | 7/12 | 11/12 | 0.93 | 1.09 |

L used DevMap on all callers runs and on the TypeScript edit task, and never
on the two Go edit tasks. Per-task token ratios for L: 0.92, 0.63, 0.78,
0.98, 0.94, 0.77. The LX fail listed the right callers with every path
prefixed `Manvi/`, which the key does not match. n = 2 per cell, so these
are directions, not estimates. The guide's first-request overhead is about
1.5k tokens over V, against P's 5.2k.

Gate 2, the agent build, 2026-11-29 (tags `g2-F`, `g2-A`; diagnostic). The
same six tasks, 2 reps, with the devmap built from `feat/devmap-agent-surface`
(lean always-loaded guide, full reference in a separate file, `impact
--no-tests`, reworded depth note, rewritten hook directive) installed through
the real plugin path (arm F), and F with an "ask DevMap first" guide overlay (A).

| variant | used DevCouncil | passed | tokens / V | cost / V |
|---|---|---|---|---|
| F | 5/12 | 12/12 | 1.20 | 1.30 |
| A (ask-first guide) | 6/12 | 12/12 | 1.09 | 1.24 |

Neither variant called DevCouncil on a Go edit task, the same as every
lean variant before them (0 of 16 runs). F also skipped the TypeScript edit,
where L had used it. On two-hop callers the agent passed `--budget 100` itself,
saw 4 of 74 entries and fell back to grep. The budget unit is undocumented in
`--help`.

Auto-evidence probe, 2026-11-29 (tags `ev-F`, `ev-VL`, `ev-V`; diagnostic, not a
product feature; every test below is post hoc). The question was whether putting
the `devmap ask --evidence` file list in the agent's context at the start, with
no adoption step, saves tokens on edits.

Method:
- For each of the three tuned symptom-only edit tasks, the list up to
  `End file list.` (545–837 bytes) was computed once with the agent build on a
  restored F tree.
- It was appended to the prompt with `-prompt-suffix`, after the line "DevMap
  evidence for this request, ranked (read these first; the code graph found
  them):". The treatment is therefore the list plus that directive. Each row
  records the suffix in `prompt_suffix`.
- It landed: on the same tasks a `g2-F` first request is 20.8–21.0k tokens and
  an `ev-F` first request is 21.2–21.4k, and the suffix is the only difference.
- Arms, 4 reps each, order alternating by rep: F with the list (`ev-F`), V with
  the list (`ev-VL`), and plain V (`ev-V`, 8 reps, 4 interleaved with each list
  arm).
- The V trees for these three tasks were re-sealed with `prepare -force`,
  because their stamp predated the sha-in-stamp change. `validate -times 1 -arms
  V` then passed on all three (fail-before by assertion, pass-after).
- One `ev-F` lease-owner run was killed mid-run by an aborted script. It left no
  row, and its spend is not in the ledger.

| task | fix site's rank in the list | passed (V+list / F+list / V) | tokens, V+list / V | tokens, F+list / V | cost, V+list / V | cost, F+list / V |
|---|---|---|---|---|---|---|
| gitpulse-plane-unplaced-sym (TS) | #4, the only implementation entry; three Rust tests rank above it | 4/4, 4/4, 8/8 | 0.25 | 0.29 | 0.41 | 0.54 |
| dc-lappi-hunk-bound-sym (Go) | #2 | 4/4, 4/4, 8/8 | 0.91 | 1.07 | 1.09 | 1.38 |
| manvi-lease-owner-sym (Go) | #1 | 2/4, 2/4, 8/8 | 1.05 | 1.07 | 1.03 | 1.05 |

Ratios are geometric means over reps. The list does the work, not the
install: V with the list matches or beats F with it on every task. On plane,
every list run edited after one tool call, against 5–14 Bash calls for V.

The list lowers correctness on lease-owner.
- Interleaved only: 4/8 with the list against 8/8 for `ev-V` (Fisher exact,
  one-sided, p ≈ 0.04).
- Pooled with every earlier run without the list (`diag-*`, `g2-*`,
  `headroom-sym`, `ev-V`; not concurrent): 4/8 against 22/22 (p ≈ 0.003).

All four failures apply the fix with one Python `str.replace` heredoc. Its
needle for the spawn site in `subagent_tools.go` is several lines with absolute
indentation one tab deeper than the real code (`subagent_tools.go:1341-1343`).
The replace matches nothing and raises nothing, so the spawn path keeps the raw
label. In all four, the agent viewed that file with the Read tool at an offset.

The plain-V lease-owner transcripts read (`ev-V` reps 0, 1 and 4) do two things
differently:
- They viewed the site with `sed -n`, which prints raw tabs.
- They replaced a single-line needle (`"Owner:  t.Label,"`), which matches at any
  indentation.

One passing list run made the same miss and caught it with `git diff --stat` and
`cat -A`. Inferred, not shown: the list plus "read these first" moves the agent
to Read-tool views, and from there to indentation-sensitive multi-line needles.

Fix-site rank on the 7 held-out edit tasks, using the original prompts, which
still name some identifiers. "Full" is the prompt as sent. "Stripped" drops the
grading tail ("Find the cause … graded by tests you cannot see."), because it
mentions tests.

| task | full | stripped | rank 1 (stripped) |
|---|---|---|---|
| manvi-serve-casevariant | #1 | #1 | the fix file |
| manvi-script-walltime | #2 | #3 | a test file |
| dc-dcrelease-artifacts | #4 | #5 | a test file |
| jarvis-child-creds | #5 | #4 | `cmd/qualify/main.go` |
| dc-proc-replace-refs | absent | #7 | a test file |
| jarvis-redact-overlap | absent | absent | a test file |
| gitpulse-graph-banner | absent | absent | `src/lib/pulse/pulseStore.ts` |

The fix site is in the top 3 on 2 of 7 tasks either way. Test files outrank the
fix site on 5 of 7 tasks even with the tail stripped. That is a ranking defect
worth fixing on its own.

No graded test function appears in any of the 7 sealed trees. Still open before
the full study: `proc/replace_refs_env_test.go` (added later, in 4f62fcc5) sits
in the `dc-proc-replace-refs` tree and ranks in its list. Whether it fails on
the buggy tree, which would hand the agent the cause, is unchecked.

Spend: $4.41 for the probe. The ledger stands at $10.97.

## Ranking fix, stated before the build (2026-11-29)

The owner chose to fix the `ask --evidence` ranking before re-testing.

**Defect.** `ask` orders hits by 0.7 × lexical (name, qualified name and
docstring TF-IDF) + 0.3 × personalized PageRank, then takes a budget prefix.
Test functions are named in sentences (`TestInputsLogNeverContainsValuesEvenWhenStoredValuesOverlap`),
so they match a plain-language question on more terms than the code they test.
They take the top of the list, and the budget cuts the implementation off.

**Rule.** In the ordering `ask` builds, before the budget cut, every
implementation hit comes before every test hit. Each group keeps its own score
order. A hit counts as a test when its path is a test path or a test runner
invokes it, which is the same per-unit rule the evidence pack already uses.
- Tests are moved down, not dropped. The pack's `related_tests` still names
  the test files that reach the implementation hits.
- It applies to plain `ask` and to `ask --evidence` alike, so the pack stays
  "ask, regrouped".
- No weight is fitted. `ASK_LEXICAL_WEIGHT` is unchanged.

**These tasks are now a dev set.** All 10 tasks below were looked at while
choosing the rule. Their ranks after the fix are dev-set numbers, not held-out
ones.

**Prompt changes.** Two prompts stated the cause, so they were rewritten to
describe the symptom only. Both are in `tasks-sym2.json` in the session
scratchpad:
- `manvi-serve-casevariant` no longer says the outer index is queried with
  the caller's spelling.
- `manvi-script-walltime` no longer says the call returns before the watcher
  records the breach.

Three prompts keep a name, because the hidden tests need it:
- `jarvis-redact-overlap`: `redactWatched`.
- `dc-dcrelease-artifacts`: `--tag-at-head` and `--artifacts`.
- `jarvis-child-creds`: the Manvi package.

**Baseline** (binary devmap-agent-c6cc7c78, query = prompt without the grading
tail, default budget, F snapshots):

| task | fix-site rank | among implementation files | test files above it |
|---|---|---|---|
| dc-proc-replace-refs | #7 | #4 | 3 |
| dc-dcrelease-artifacts | #5 | #2 | 3 |
| manvi-script-walltime | #2 | #1 | 1 |
| manvi-serve-casevariant | #1 | #1 | 0 |
| jarvis-redact-overlap | absent (#9 of 48 at --budget 60000) | absent | 4 |
| jarvis-child-creds | #4 | #3 | 1 |
| gitpulse-graph-banner | absent (#32 of 118 at --budget 60000) | absent | 3 |
| dc-lappi-hunk-bound-sym | #2 | #2 | 0 |
| manvi-lease-owner-sym | #1 | #1 | 0 |
| gitpulse-plane-unplaced-sym | #3 | #1 | 2 |

The fix site is in the top 3 on 5 of 10 tasks, and on 2 of the 7 untuned ones.

**Prediction.**
- Top 3 on 7 of 10 tasks, and on 4 of the 7 untuned ones.
- Unchanged: `jarvis-redact-overlap` and `gitpulse-graph-banner`. Their fix
  sites do not share the symptom's words in their names or docstrings, so no
  reordering reaches them. Closing that gap needs an index over function bodies,
  which is a design change for the owner.
- `dc-proc-replace-refs` reaches #4 at best.

**Refuted if** either of these happens:
- the untuned tasks stay at 2 of 7 in the top 3;
- any task's fix site ranks lower than its baseline.

Any existing devmap test that fails after the change is reported, not edited.

**Agent re-test.**
- Tasks: those whose fix-site rank changes.
- Arms: V against V with the new list, 4 reps each.
- The suffix wording is kept, so the list is the only change.
- V runs on the untuned tasks only after V validates on them.
- The lease-owner correctness drop happened at rank #1, so this fix is not
  expected to touch it.

### Ranking fix: result on the dev set (2026-11-29)

Built from the `feat/devmap-agent-surface` worktree as
`devmap-agent-rank1`, sha256 48670dcb…ddaf5. The change:
`devmap-query/src/ask.rs` (`implementation_first`) and two call sites in
`engine.rs` `ask_ranked_over`.

Tests (`-p devmap-query --lib --test it`, filter `ask evidence`):
- Before the change: 17 + 53 passed.
- After: 17 + 56 passed. That adds 3 new tests in
  `tests/ask_ranking.rs`, and all 3 fail with the change reverted.
- No existing test changed.

Fix-site rank with the old binary and the new one. Query is the prompt without
the grading tail, default budget:

| task | before | after | test files above, before → after |
|---|---|---|---|
| dc-proc-replace-refs | #7 | #4 | 3 → 0 |
| dc-dcrelease-artifacts | #5 | #2 | 3 → 0 |
| manvi-script-walltime | #2 | #1 | 1 → 0 |
| manvi-serve-casevariant | #1 | #1 | 0 → 0 |
| jarvis-redact-overlap | absent | #5 | 4 → 0 |
| jarvis-child-creds | #4 | #3 | 1 → 0 |
| gitpulse-graph-banner | absent | absent | 3 → 0 |
| dc-lappi-hunk-bound-sym | #2 | #2 | 0 → 0 |
| manvi-lease-owner-sym | #1 | #1 | 0 → 0 |
| gitpulse-plane-unplaced-sym | #3 | #1 | 2 → 0 |

- Top 3: 5/10 → 7/10. Untuned tasks: 2/7 → 4/7. This is the predicted result.
- No task got worse, so the rule is not refuted.
- `jarvis-redact-overlap` moved more than predicted (absent → #5).
- `gitpulse-graph-banner` stays absent, as predicted.

The new head of the list is not all good. Freed slots now hold non-code
implementation hits:
- `04-visual-architecture-guide.html`
- `check-stack-boundaries.mjs`
- `run_batching.py`
- `vite.config.ts`

With the full prompt as sent, which is the query the injected list uses:

| task | before | after |
|---|---|---|
| dc-proc-replace-refs | absent/7 | #4/4 |
| dc-dcrelease-artifacts | #4/5 | #1/5 |
| manvi-script-walltime | #2/3 | #1/3 |
| jarvis-redact-overlap | absent/7 | absent/5 |
| jarvis-child-creds | #5/11 | #3/10 |
| gitpulse-plane-unplaced-sym | #4/5 | #1/8 |

`jarvis-redact-overlap` is unchanged on the injected query, so the agent
re-test leaves it out.

**Re-test set.**
- Tasks: `dc-proc-replace-refs`, `dc-dcrelease-artifacts`,
  `manvi-script-walltime`, `jarvis-child-creds` and
  `gitpulse-plane-unplaced-sym`.
- Tags: `rk-V` (V) and `rk-VL` (V plus the new list).
- 4 reps each, arm order alternating per rep.
- Task file: `tasks-rank1.json`.

The V trees for the four untuned tasks passed `validate -times 1 -arms V`:
each failed before the fix (on an assertion), passed after, and none failed to
build.

### Ranking fix: agent re-test (2026-11-29)

- Tags `rk-V` (V) and `rk-VL` (V plus the new list).
- 4 reps each, interleaved, arm order alternating per rep.
- All 40 runs valid and passed.
- Spend $2.74; the ledger stands at $13.71.
- Ratios are geometric means of rk-VL over rk-V.

| task | fix site in injected list | tokens | cost | pairs where the list run used fewer tokens |
|---|---|---|---|---|
| manvi-script-walltime | #1/3 | **0.56** | 0.84 | 4/4 |
| gitpulse-plane-unplaced-sym | #1/8 | **0.43** | **0.55** | 4/4 |
| jarvis-child-creds | #3/10 | 1.01 | 1.05 | 2/4 |
| dc-dcrelease-artifacts | #1/5 | 1.21 | 1.08 | 0/4 |
| dc-proc-replace-refs | #4/4 (last) | 1.18 | 1.21 | 2/4 |

**Correctness.** 20/20 with the list, 20/20 without. The lease-owner drop does
not recur here, but lease-owner is not in this set.

**Rank #1 is not enough on its own** (verified from all 8 transcripts):
- On `dc-dcrelease-artifacts` all 4 list runs opened `main.go` with Read and
  edited with Edit, 3–4 Edit calls each.
- 2 of the 4 (reps 0 and 3) then grepped the site with `cat -A`, re-read it and
  edited again: 9 tool calls against 6.
- All 4 plain V runs used Bash only (`cat`, `grep`, a Python patch) and no
  Edit tool, in 4–5 tool calls.
- Plain V read the whole file with `cat` and patched it with one Python
  heredoc in 5 to 6 turns.
- This is the Read/Edit-on-tabs path seen in the lease-owner failures. Here it
  cost turns, not correctness.

**Plane, old list against new** (verified):
- The old list, with the fix site at #4, cost 60.6k tokens in 3 turns
  (`ev-VL`).
- The new list, with it at #1, costs 82–103k tokens in 4–5 turns.
- The new list also shows the near-copy
  `packages/waylode-core/src/agents/plane.ts::placeSessions` at #3.
- All 4 new-list runs diff the two copies before editing, but so do 3 of 4 plain
  V runs (all 16 transcripts read). The duplicate check is not caused by the
  list; the cause of the extra turn is not established.
- The two baselines were taken at different times: `ev-V` 238.5k against
  `rk-V` 205.9k.

**Reading.**
- The ranking fix did what it was built to do. Fix sites moved up and test
  files left the head of the list.
- Measured savings appear only where the fix site is #1 *and* the change stays
  in that file: walltime and plane.
- Where the agent's editing style dominates (dcrelease) or the site is low
  (proc-replace-refs, child-creds), the list costs as much as V or more.
- Over the 7 distinct tasks tried with a list (these 5, plus lappi and
  lease-owner earlier), the list cut both tokens and cost on 2: plane and
  walltime.
- Lappi used 0.91× tokens but 1.09× cost.
- The other 4 are neutral or worse.
- This does not support a general "DevCouncil saves tokens on bug fixes"
  claim.

### Ranking fix: old list against new list (2026-11-29, post hoc)

Added after the re-test to separate the fix from the effect of having a list at
all.
- Tag `rk-VLold`: the list from the old binary on the same query. For plane
  and lease-owner it is byte-identical to the list used in `ev-VL`.
- 4 reps on the same 5 tasks, plus `manvi-lease-owner-sym` with all three
  arms (`rk-V`, `rk-VL`, `rk-VLold`), 4 reps, arm order rotated.
- For the 5 tasks, `rk-VLold` ran 1–2 hours after `rk-V` and `rk-VL`, not
  interleaved. Lease-owner is interleaved.
- Lists and task files: `benchmarks/agenttokens/probe-tasks/`
  (`lists-old.json`, `lists-new.json`, `tasks-rank1.json`,
  `tasks-sym2.json`).

Geometric-mean tokens, with min–max in parentheses. Passes are V / old list /
new list.

| task | V | old list | new list | old/V | new/V | new/old | cost old/V | cost new/V | passed |
|---|---|---|---|---|---|---|---|---|---|
| dc-proc-replace-refs | 192k (133–267k) | 196k (148–260k) | 228k (154–457k) | 1.02 | 1.18 | 1.17 | 1.37 | 1.21 | 4/4/4 |
| dc-dcrelease-artifacts | 113k (112–116k) | 120k (95–139k) | 137k (118–173k) | 1.06 | 1.21 | 1.14 | 1.06 | 1.08 | 4/**2**/4 |
| manvi-script-walltime | 116k (101–137k) | 82k (65–115k) | 66k (65–66k) | 0.70 | **0.56** | 0.80 | 0.95 | 0.84 | 4/4/4 |
| jarvis-child-creds | 225k (181–277k) | 227k (208–250k) | 227k (188–258k) | 1.01 | 1.01 | 1.00 | 1.09 | 1.05 | 4/4/4 |
| gitpulse-plane-unplaced-sym | 206k (147–339k) | 61k (61–62k) | 88k (82–103k) | **0.30** | 0.43 | 1.44 | 0.49 | 0.55 | 4/4/4 |
| manvi-lease-owner-sym | 261k (248–288k) | 220k (150–288k) | 274k (240–322k) | 0.84 | 1.05 | 1.24 | 0.98 | 1.19 | 4/4/4 |

**The ranking fix did not make the list save more tokens.**
- The new list used fewer tokens than the old one on 1 of 6 tasks (walltime).
- It used about the same on child-creds.
- It used more on 4: proc-replace-refs, dcrelease, plane and lease-owner.
- The fix improves the rank metric and removes test files from the head of the
  list, but on this sample fix-site rank does not predict the agent's token use.
- With n = 4 per arm and these spreads, the new/old differences are not
  established in either direction, except plane: every old-list run is cheaper
  than every new-list run.

**Correctness.**
- **Old list on dcrelease:** 2 of 4 failed. Both are
  `TestDanglingLinkThroughAnOutsideLinkIsRefused`, so the second defect (the
  dangling-link resolution) was missed. The new list passed 4/4, so this is one
  possible benefit of the fix. It is post hoc, run at a different time, and
  only n = 4.
- **Lease-owner does not replicate the earlier drop:**
  - Old list: 4/4 now, 6/8 pooled with `ev-VL`.
  - New list: 4/4.
  - V: 12/12 (`ev-V` plus `rk-V`).
  - Fisher one-sided for the pooled old list against V: 6/8 vs 12/12, p ≈ 0.15.
  - The earlier p ≈ 0.04 and p ≈ 0.003 figures should be read as not
    replicated.

**Test coverage of the change** (verified):
- `-p devmap-query --lib --test it`, filter `ask evidence`: 17 + 56 pass on
  the final source.
- `-p devmap-cli -p devmap-serve`, same filter: 9 tests across 38 binaries,
  all pass.
- Unverified: the full devmap-cli, devmap-serve and devmap-query suites have not
  completed on this worktree. The plain `ask` ordering changed for every
  caller, including MCP `devmap_ask`, and tests not named `ask` or
  `evidence` were not run.

**Known gaps in the role rule** (recorded, not tuned on this dev set):
- `src-tauri/src/sysload/relief_tests.rs` is labelled implementation.
- HTML, `.mjs` and config files fill the slots that test files left.

Spend: the `rk-*` tags cost $5.94, and the ledger stands at $16.91. One
in-flight `rk-VL` lease run was killed by the REPL's 2-hour limit and left no
row.

## Owner decisions, 2026-11-29 (deviation from the registered design)

**1. The implementation-first ordering applies to `ask --evidence` only.**
- Plain `ask` (CLI `devmap ask`, MCP `devmap_ask`) keeps blended score order,
  because it has no `related_tests` channel to name the tests a budget cuts.
- In code: `ask::AskShape { Hits, Evidence }` replaces the `fold_aware` flag,
  so the evidence pack's two differences from `ask` travel together.
- Tests (`-p devmap-query --lib --test it`, filter `ask evidence`): 17 + 56
  pass, with no existing test changed.
- The two evidence-order tests fail with the ordering disabled.
- `plain_ask_keeps_a_better_named_test_in_its_score_place` pins down plain
  `ask`'s unchanged order.
- The binary `devmap-agent-rank1` (48670dcb…) was built before this
  narrowing, so it also reorders plain `ask`. Its `ask --evidence` output, the
  only output the probes used, is unaffected. Any further study run needs a
  rebuild from the final source and a new sha pin.

**2. The marketing claim is narrowed to caller questions.**
- This reverses the registered "this stratum is DevMap's best case and is
  never the headline". It was chosen after the edit-task results showed no
  general saving.
- Any number quoted from it must say it is about caller-lookup questions.
- **Tuned caller tasks**, used in `diag-*` and `g2-*`:
  `dc-callers-runbounded` and `manvi-callers-newresolver`. Report them
  separately and never pool them into the claim.
- **Held-out caller tasks:** `dc-callers-newgitsession` and
  `dc-rust-callers-worktreeroot`. Neither is prepared yet. Two tasks are too
  few for the task-level bootstrap in the Analysis section.
- **Proposed before any run** (owner to approve):
  - Add held-out caller tasks across Manvi, Jarvis and Waylode (TypeScript
    and Rust). Build their keys the way the registered ones were built: site
    by site from source, never from DevMap.
  - Arms: V against F (the agent build from the final source), 8 reps, one
    unit at a time.
  - Primary: tokens on both-pass pairs over the held-out caller tasks only, with
    the registered bootstrap and pass-rate guard.
  - The edit and neutral tasks are reported as exploratory, with no claim.

## Caller study, registered 2026-11-29 before its first run

The claim it may support is a token saving **on caller-lookup questions**:
"list every direct caller of function X". The owner narrowed the claim to this
stratum after the edit tasks showed no general saving. It is DevMap's best
case, and any quoted number must say so.

**Tasks:** `tasks-callers.json`, pins as in `tasks.json`.

| id | repo | language | callers in key |
|---|---|---|---|
| manvi-callers-pathisinside | Manvi | Go | 7 |
| manvi-callers-truncaterunes | Manvi | Go | 11 |
| manvi-callers-parseplacement | Manvi | Go | 6 (a pass needs all 6) |
| jarvis-callers-readbounded | Jarvis | Go | 13 |
| gitpulse-callers-withdeadline | Waylode | TypeScript | 7 |
| gitpulse-rust-callers-gitobserved | Waylode | Rust | 7 |
| dc-callers-newgitsession | DevCouncil | Go | 9 (registered earlier, never run) |
| dc-rust-callers-worktreeroot | DevCouncil | Rust | 9 (registered earlier, never run) |
| manvi-neutral-maxsteps | Manvi | prose | control, 3 facts |

**How the 6 new tasks were chosen and keyed:**
- Candidates were found with `git grep`, never with DevMap. Each target is a
  plain function, not a method, declared exactly once in its repository at the
  pin, with a distinctive name and 6–16 direct call sites in at least 4 files.
- **This is the grep-friendly case.** A unique name means a text search finds
  every call site. The study therefore measures whether the graph saves the
  agent work, not whether it finds callers grep cannot.
- `manvi-callers-truncaterunes` has an unexported namesake,
  `truncateRunes`, elsewhere in Manvi.
- Keys were built at the pinned commit with `git grep -w` and `git show`.
  Every site's line was checked against the file at the pin.
- A site counts for the nearest enclosing named function or method. A call
  inside a function literal, closure or arrow function counts for the named
  function around it, and every prompt says so.
- Excluded: imports, comments, declarations, test files, `#[cfg(test)]`
  modules and `#[test]` functions. Also excluded is a function passed as a
  value without being called, which none of the six targets has.
- An unscoped `git grep -w` over each whole repository at its pin found no
  other references beyond declarations, imports, comments and data files.
- `isSessionId` (TypeScript) was considered and dropped. Its callers include
  methods of object literals, so "the enclosing function" is ambiguous.

**Not run:** the two tuned caller tasks (`dc-callers-runbounded`,
`manvi-callers-newresolver`) and the two-hop task. Their earlier `diag-*`
and `g2-*` results stay as reported.

**Arms**, as defined above:
- **V:** vanilla.
- **P:** the base build from HEAD c6cc7c78 (devmap 0.2.5, sha256
  `271d47c7…`), installed as the documented plugin. It is not checked against
  any published release artifact.
- **F:** the agent build from `feat/devmap-agent-surface`. That is HEAD
  c6cc7c78 plus uncommitted changes: the lean guide, `impact --no-tests` and
  implementation-first `ask --evidence`.
  - Binary: `devmap-agent-evidence-only`, sha256
    `cc903447b00f39cd9ac696ab70dda16fe7482384dd6c019e07a887330b3f682f`.
  - Diff saved at `~/.local/share/dc-agent-bench/bin/devmap-agent-evidence-only.diff`.
- F's guide wording was tuned on two caller tasks (`diag-*`). Those tasks are
  not in this set, but the tuning is disclosed.
- F is unreleased. A saving in F alone is a claim about that build. A saving in
  P is a claim about the current release.

**Design.**
- 6 reps per task. The scheduler uses the three cyclic rotations of VPF, each
  twice per task, not all six permutations.
- One unit at a time (`-jobs 1`), at most one rep-round per REPL script.
- Disk is checked before each round.

**Grader change**, made before this study's first run:
- `pathMatches` now also accepts the key's path under extra leading
  directories, such as `Manvi/manvi/mcp/manager.go`.
- `diag-LX` failed once on exactly this: the right callers, with a
  repository-directory prefix.
- Test: `TestGradeCallersAcceptsAPathUnderAnExtraLeadingDirectory`.

**Analysis.** As registered in "Analysis", with these changes:
- **Primary:** tokens on both-pass pairs over the 8 caller tasks, F against V.
  95% bootstrap over tasks, seed 20261128.
- **Secondary:** P against V, F against P, cost, and the neutral task on its
  own.
- **Adoption:** report per task and arm the share of runs that called DevMap.
  A saving in runs that never used it is not attributed to it.
- **Pass gate:** a saving is claimed only if the CI excludes 1 and the
  pass-rate difference's lower bound is above −0.10.

**Key audit after rep 0.**
- Read the "not in key" lines of every arm.
- A key may only gain entries verified site by site at the pin. Every row is
  then regraded, and the change recorded here.

**Key audit after rep 0** (2026-11-29, done while rep 1 was already running):
- The 27 rep-0 rows were all valid, and 26 passed. "Not in key" lines appeared
  only on `gitpulse-callers-withdeadline`:
  - P: `drain src/lib/work/refresh.ts` and `bound src/lib/ipc/invoke.ts`.
  - F: `drain`.
- Source at the pin shows both are named functions nested inside a key entry:
  - `async function drain` (refresh.ts:22) inside `createWorkRefresh`, which
    holds the calls at :30 and :36.
  - `function bound` (invoke.ts:639) inside `withDeferralRetryProbed`, which
    holds the call at :650.
- For the same reason, `const call = async …` (load.ts:92) sits inside
  `loadWork`, which holds the call at :97.
- The prompt asked for "the named top-level function", but "the function that
  contains the call" fits both names. So these entries gained verified
  `aliases`:
  - `createWorkRefresh`: `drain`.
  - `withDeferralRetryProbed`: `bound`.
  - `loadWork`: `call`.
- An entry is hit once, whichever of its names is reported. No entry was added
  and none removed.
- `analyze` now regrades every valid non-edit row from its recorded answer
  against the current key, and prints each grade it changes, so the alias
  applies to every rep alike.
- Tests: `TestGradeCallersAcceptsAVerifiedAliasOnce` and
  `TestRegradeAnswersAppliesTheCurrentKeyToRecordedAnswers`.
- The running harness grades with the old key, so its live pass column for
  this task is not the final one.

### Caller study: results (tag `cl-main`, 2026-11-29)

- 162 runs: 9 tasks × 3 arms × 6 reps. All valid, none censored.
- After the alias regrade every run passed, so both-pass pairs are all pairs
  and the pass-rate difference is 0 everywhere.
- The regrade changed 9 rows on `gitpulse-callers-withdeadline`. 7 of them
  flip from fail to pass: V 2, P 4 and F 1. The other 2 already passed and
  only their recall detail changed.
- `runs.jsonl` keeps the grades given live, under the old key. The analyzer
  applies the current key.
- Spend for this tag: about $7.0. The ledger stands at $23.92.
- Analyzer output: `results/cl-main/REPORT.md` and `summary.json`.

**Primary (8 caller tasks, tokens on both-pass pairs, F/V):** 0.917, 95% CI
[0.797, 1.073], Bonferroni [0.784, 1.096].
- **No detectable difference.** F used fewer tokens on 5 of 8 tasks.
- Leaving one repository out moves the ratio between 0.85 and 0.95. Every
  interval includes 1.

**Secondary:**

| comparison (8 caller tasks) | tokens | 95% CI | cost | 95% CI |
|---|---|---|---|---|
| F/V (agent build vs vanilla) | 0.917 | [0.80, 1.07] | **1.156** | [1.08, 1.23] |
| P/V (current release vs vanilla) | **1.259** | [1.15, 1.37] | **1.487** | [1.37, 1.61] |
| F/P (agent build vs current release) | **0.728** | [0.63, 0.85] | **0.777** | [0.72, 0.84] |

**Fewer tokens can still cost more.**
- F's runs use fewer *total* tokens, mostly fewer cache reads, because they
  take fewer turns.
- They write more to the prompt cache. Per-task means are 9.7–13.7k tokens per
  run for F against 6.9–9.6k for V.
- Cache writes are priced above input and cache reads far below it, so F's
  dollar cost is higher on 7 of 8 tasks even where its token count is lower.
- **Cause, inferred and post hoc:** the overhead comes with the install, not
  with using DevMap.
  - F runs that called DevMap cost 1.15× V's per-task mean (n = 33). F runs
    that did not cost 1.19× (n = 15).
  - On `gitobserved`, F never called DevMap and still costs 1.15×.
  - So more adoption would not remove it. The always-loaded guide and plugin
    context are the likely source.
- Where DevMap was used it can help. On `dc-rust-callers-worktreeroot` the 2
  runs that used it took 45k tokens and $0.041 each. The 4 that didn't took
  67–96k tokens and $0.044–0.058.

**Verification of this result:**
- No answer in any arm named a caller outside the key. The grader scores recall
  only, so every answer was read for extra lines. Correctness is complete,
  not just recall.
- `truncaterunes`, F (reps 0 and 1): `devmap impact`, then a `grep` over
  the same name, then `awk` to find the enclosing functions. DevMap added a
  step instead of replacing one. V ran `grep` and one lookup loop.
- P's init event lists `plugin:devmap:devmap` connected, with 21 devmap
  tools, so P's 0/54 means the agent never chose it, not that it was
  unavailable. F's init on a Waylode task shows the same.
- Every row's `devmap_sha256` matches its arm.
- **Sensitivity without the aliases** (the key change made after rep 0):
  - F/V tokens 0.910 [0.795, 1.060]; cost 1.159 [1.082, 1.235].
  - P/V tokens 1.226 (7 tasks with both-pass pairs).
  - Pass-rate differences: F/V +0.02, P/V −0.04.
  - The conclusion does not change.

**Adoption (F):**
- DevMap was used in 6/6 runs on the five Go tasks
  (pathisinside, truncaterunes, parseplacement, readbounded, newgitsession).
- 2/6 on the Rust worktreeroot task, 1/6 on the TypeScript withdeadline task,
  0/6 on the Rust gitobserved task, and 0/6 on the neutral task.
- **P: 0/54 runs.** The release as installed today is never used, and costs
  1.49× vanilla.

**Per task, F/V:**

| task | tokens | cost | F used DevMap |
|---|---|---|---|
| manvi-callers-pathisinside | 0.77 | 0.97 | 6/6 |
| manvi-callers-parseplacement | 0.78 | 1.18 | 6/6 |
| dc-callers-newgitsession | 0.74 | 1.13 | 6/6 |
| dc-rust-callers-worktreeroot | 0.74 | 1.02 | 2/6 |
| jarvis-callers-readbounded | 0.91 | 1.23 | 6/6 |
| gitpulse-rust-callers-gitobserved | 1.03 | 1.15 | 0/6 |
| gitpulse-callers-withdeadline | 1.18 | 1.25 | 1/6 |
| manvi-callers-truncaterunes | 1.35 | 1.27 | 6/6 |
| manvi-neutral-maxsteps (control) | 0.77 | 0.93 | 0/6 |

**What this supports.**
- **Not supported:** "DevCouncil saves tokens on caller questions" against
  vanilla Claude Code. There is no detectable token difference, and dollar cost
  is 16% *higher*, with an interval that excludes 1.
- **Supported, about the product rather than for marketing against vanilla:**
  the agent build cuts the current release's overhead. On caller questions it
  uses 27% fewer tokens and costs 22% less than the release installed today,
  and both intervals exclude 1.
- **Supported, and a problem:** the base-build plugin install costs 49% more
  than vanilla on caller questions and is never used.

**Limits.**
- The targets are grep-friendly by construction: unique, plain functions.
  Questions a text search cannot answer cleanly were not tested: methods with
  common names, interface dispatch, re-exports, two-hop questions.
- One model (Sonnet 5.5), one Claude Code version (2.1.332).
- 6 reps per task, on a host under heavy memory pressure.


## Guide trim re-test (pre-stated 2026-11-29, before any run)

Owner: "trim the guide and re-run V vs F".

Change (worktree feat/devmap-agent-surface, uncommitted; `devmap-query/src/guides.rs`): the always-loaded
guide (CLAUDE.md / AGENTS.md) keeps the title, the six navigation commands, the MCP repo_path line,
READING_ANSWERS and a pointer to `agent_reference.md`. The Waylode brief, the delegation brief, the
important surfaces, the repository hygiene rules and the map-disagree line move to the reference
file only (the reference already carried every one of them). Tests that pinned those sections in the
guide now pin them in the reference; the hostile-name test now also attacks the reference.

Binary: `NB/bin/devmap-agent-trim`, sha256 `6815f367ed6d156b0230affc25f09dccfa13613b78a9b0770a30a19bc267631d`. Built on top of the evidence-only build
(`cc903447…`), so the only difference from cl-main's F is the guide split.

Measured before the run: the cl-main F guide is 3,999-4,200 bytes per task (about 1k tokens).
F's first-request overhead over V in cl-main was about 3.1k tokens (guide about 1k, SessionStart
hook about 0.1k, 21 MCP tool schemas, 10 extra skills).

Design: tag cl-trim, arms V and F, the same 9 tasks (tasks-callers.json), 6 reps, rotation-balanced
order, cap $200 cumulative. V is re-run alongside, not reused from cl-main, so both arms share the
host and day.

Prediction: tokens F/V unchanged (cl-main 0.917 [0.80, 1.07]). Cost F/V falls from 1.156 toward
about 1.10, because the guide is about a third of the per-request overhead (inferred from the
composition above, not measured in isolation). DevMap use in F stays at or near cl-main's rate,
because the commands it acts on are unchanged.

What would refute it: an F/V cost ratio whose CI contains 1.156 and whose point estimate is
above 1.13 says the trim had no measurable effect at this n. A lower DevMap use rate than cl-main
says the moved sections were doing work.


### Guide trim re-test: result (2026-11-29, tag cl-trim)

108 valid runs (V 54, F 54), 108/108 pass. One V row invalid and re-run: `gitpulse-callers-withdeadline/V`
was sealed before the alias edit to that task's spec, so restore refused it; the run was stopped
(PID I started), V re-sealed for that task only (the other 8 V trees were current), and the run
resumed. Ledger after the run: $26.29 across all tags.

Guide size: 1,680 bytes in every task (was 3,999-4,200).

Harness verdict (pooled, Bonferroni CI): F/V tokens 0.856 [0.743, 0.975]; F/V cost 0.845 [0.716, 0.976];
callers only: tokens 0.829 [0.726, 0.944], cost 0.822 [0.694, 0.959]. DevMap used in 44/54 F runs.

**This cost number is not comparable to cl-main, and the prediction cannot be scored from it.**
Verified from the rows: the gap between consecutive starts of the same task and arm was 397-557 s in
cl-main (3 arms, every gap past the 5-minute prompt-cache TTL) and 195-256 s in cl-trim (2 arms,
every gap inside it). Mean cache-write tokens per run by rep:

| tag | arm | rep 0 | reps 1-5 |
|---|---|---|---|
| cl-main | V | 9,399 | 7,995-8,433 |
| cl-main | F | 11,289 | 10,871-11,455 |
| cl-trim | V | 9,457 | 2,155-2,473 |
| cl-trim | F | 9,838 | 1,626-2,128 |

So in cl-trim reps 1-5 read the system prefix written by the previous rep of the same task and arm,
in both arms. Cost is dominated by that, not by the guide. Every cl-main run was cold.

Like-for-like cold runs (rep 0 only, n = 1 per task, 9 tasks, no CI): F/V cost 1.121 in cl-main,
0.933 in cl-trim; F's cold cache-write overhead over V fell from about 1.9k to about 0.4k tokens.
That is consistent with the trim removing most of F's cold-start overhead, but it is 9 single runs.

Tokens are not affected by cache state (reads and writes both count): F/V 0.899 (cl-main, same
estimator) vs 0.856 (cl-trim). Same direction as the prediction's "unchanged", within noise.
V itself moved between tags on two tasks (neutral-maxsteps 125.9k -> 86.9k, dc-rust-worktreeroot
100.9k -> 82.4k), so day-to-day variance is large relative to the effect.


### Cold-cache rerun (pre-stated 2026-11-29, before launch; tag cl-trim-cold)

Why: cl-trim's cost is confounded by cross-run prompt caching (above). cl-main was cold by accident.
A user's first request in a session is the cold case, so cold is the comparison that counts for cost.

Adoption check (cl-trim vs cl-main, F runs that called DevMap): 44/54 vs 33/54. Per task the trim
raised use on gitpulse-withdeadline (1 -> 6 of 6), gitpulse-rust-gitobserved (0 -> 6) and
dc-rust-worktreeroot (2 -> 6), and lowered it on manvi-parseplacement (6 -> 2). The second refutation
criterion (lower use) is not met; this is a second look at the same 9 tasks, so it is not a finding.

Design: same 9 tasks, arms V and F, same binaries (F = devmap-agent-trim `6815f367`), 6 reps,
same Latin-square order. Spacing is forced: the harness runs `-reps 1`, then sleeps 330 s, then
`-reps 2` (rep 0 skipped as done), and so on to 6, so every same-task/arm gap exceeds the 300 s TTL.
Before analysis the gaps are checked (all > 300 s) and the cache-write-by-rep table must be flat;
if it is not, the run is reported as confounded, not analysed.

Prediction: tokens F/V about 0.86-0.92 (no change from either earlier tag). Cost F/V below cl-main's
1.156, because cold F now carries about 2.4 KB less guide; my point guess is 1.0-1.05.
Refutes: a cost F/V Bonferroni CI that contains 1.156 means the trim did not measurably cut F's
cold-start cost at n = 6 x 9.
Also recorded: leave-one-repo-out, per-task use rate.

Status 2026-11-29 21:55Z: cl-trim-cold halted at the harness's 20 GiB disk floor after 14 of 108 rows
(rep 0 partial). Host free disk fell from about 41 GiB to 12 GiB in under 10 minutes from other
sessions' activity. Not analysed; resume with the same spaced loop once disk recovers.


### Cold-cache rerun: result (tag cl-trim-cold, completed 2026-11-29 23:08Z)

Resumed 22:06Z at 36 GiB free. 108/108 valid, 108/108 pass. Ledger $30.28 across all tags.
Gates (pre-stated): every same-task/arm gap > 300 s (p10 612 s, median 703 s; 0 of 90 under 300 s);
cache writes flat by rep (V 7,929-9,540; F 9,856-11,530). Both hold, so the run is analysed.

| estimate (Bonferroni CI) | cl-main (cold, old guide) | cl-trim-cold (cold, trimmed) |
|---|---|---|
| all F/V cost | 1.156 | 1.046 [0.948, 1.148] |
| all F/V tokens | 0.917 [0.80, 1.07] | 0.846 [0.686, 1.031] |
| callers F/V cost | — | 1.027 [0.927, 1.136] |
| callers F/V tokens | — | 0.808 [0.657, 0.990] |
| neutral (maxsteps) F/V cost | — | 1.211 (one task) |
| F/V uncached tokens | — | 1.188 [1.105, 1.261] |
| DevMap used in F | 33/54 | 43/54 |

Mean cache write per run: V 8,740, F 10,660 (F +1.9k; cl-main about +2.8k).

Scoring the pre-statement: cost point estimate 1.046 is inside the predicted 1.0-1.05. The refutation
criterion (CI contains 1.156) is not met, but only just (upper 1.148), and the two tags ran on
different hours with V itself moving, so this is "cost moved from clearly above parity to parity",
not a measured difference between the guides. Tokens: no detectable difference at the pre-registered
primary (CI crosses 1); every leave-one-repo-out CI crosses 1. The callers-stratum token CI excludes
1 (0.808 [0.657, 0.990]), but that is a secondary on a second look at the same 9 tasks.

Reading: on caller questions F now uses fewer tokens (fewer turns, 2 vs 3) and pays them back in a
larger cold cache write (21 MCP schemas, extra skills, hook, smaller guide), landing at cost parity.
On a task where DevMap is not used (neutral) F costs about 1.2x. A cost-saving claim vs vanilla is
still not supported; the remaining overhead is the install surface, not the guide.


## MCP and skills trim (pre-stated 2026-11-30, before any run; tag cl-trim2-cold)

Owner: "trim the MCP tool schemas and skills, then re-run cold".

Measured composition first (smoke, one single-turn prompt, manvi-callers-pathisinside, F = devmap-agent-trim;
prompt tokens = input + cache read + cache write; base F measured twice, 19,850 both times; V 17,584).
Ablations by `-overlay` (harness change: `smoke` now applies `-overlay`, as `run` did):

| removed from F | prompt tokens | saved |
|---|---|---|
| nothing | 19,850 | — |
| 5 project skills (duplicates of the plugin's) | 19,621 | 229 |
| 5 plugin skills | 19,601 | 249 |
| whole MCP server | 19,108 | 742 |
| plugin hooks (SessionStart output) | 19,683 | 167 |
| CLAUDE.md and AGENTS.md together (either alone saves 0-1: the built-in agents-md plugin falls back to the other) | 19,109 | 741 |
| MCP via jq wrapper, passthrough (control) | 19,850 | 0 |
| MCP listing only the 7 core tools | 19,511 | 339 |
| MCP with the short instructions | 19,647 | 203 |
| both | 19,308 | 542 |

The MCP tool schemas (81 KB, ~20k tokens) are deferred by Claude Code 2.1.332 and were never loaded:
every F run in cl-trim-cold used Bash only (97 calls, 0 MCP, 0 ToolSearch). Trimming schema text
cannot move cost; the tool count and the server instructions can.

Changes (worktree, uncommitted):
- `integrate claude` withholds the project skills when the enabled Dev Map plugin's loaded copy ships
  all five (same resolution as the MCP withholding); reports `skills_withheld` and a note; names
  earlier project copies for manual deletion (integrate never removes skills).
- `devmap mcp --tools core` / `DEVMAP_MCP_TOOLS=core`: lists and answers only status, search,
  ask_evidence, impact, explore, trace, affected_tests; a non-core call is the same -32602 as an
  unknown tool. Default stays `all`. The plugin bundle's server entry sets the env var (args stay
  `["mcp"]`).
- MCP server instructions shortened for every host (kept: repo_path/repository.root, truncated /
  walk_incomplete, devmap_status, gap rule).
- Skill and reference file name the plugin's core set.
Binary `NB/bin/devmap-agent-trim2`, sha256 `2f680bcc5194a9eadca1867894dd680abae589cab961c1bd9b4d89fe414ed400`.

Measured after sealing (smoke): P (= devmap-agent-trim, the cl-trim-cold F build) 19,853; F (trim2)
19,104: **749 tokens less per session** (predicted 771 from the ablations). F skills 5 (were 10),
tools 27 (were 41).

Design: tag cl-trim2-cold, arms V, P, F in one run; P is re-sealed with `-devmap-base` =
devmap-agent-trim (sha 6815f367), so **P in this tag is NOT the release build**, it is the previous
trim. F/P is the paired effect of this round. Same 9 tasks, 6 reps, Latin-square order, spaced loop
(`-reps k` then sleep 330 s), gates as before (all same-task/arm gaps > 300 s, flat cache writes).

Prediction (derived from the 749-token delta, Sonnet cache-write $3.75/M, read $0.30/M, ~2.5 turns,
F mean cost ~$0.036): F/P cost about 0.91-0.93; F/V cost about 0.95 (cl-trim-cold 1.046); F/P tokens
about 0.96-0.97. The cost shift (~0.08) is near the last run's CI half-width (~0.10), so F/V may still
read as parity; F/P is paired within one run and is the primary for this question.
Refutes: an F/P cost Bonferroni CI that contains 1.0 with a point estimate above 0.97.


### MCP and skills trim: result (tag cl-trim2-cold, completed 2026-11-30 01:06Z)

162/162 valid, 162/162 pass. Gates hold: same-task/arm gaps 639-701 s (0 of 135 under 300 s); cache writes
flat by rep (V 7,887-9,386; P 9,814-11,479; F 9,324-10,047). DevMap used: P 41/54, F 41/54.

| estimate (Bonferroni CI) | value |
|---|---|
| F/P cost (primary for this question) | 0.963 [0.828, 1.100] |
| F/P tokens | 1.010 [0.765, 1.274] |
| F/P uncached tokens | 0.942 [0.856, 1.032] |
| F/V cost | 1.035 [0.921, 1.140] |
| F/V tokens | 0.870 [0.727, 1.008] (harness verdict: no detectable difference) |
| P/V cost (P = previous trim build) | 1.075 [1.018, 1.131] |
| callers F/V cost / tokens | 1.044 [0.919, 1.157] / 0.870 [0.712, 1.022] |

Mean per run (all tasks): cache write V 8,308, P 10,334, F 9,668 (F - P = -666, against -749 measured
by smoke on one task); turns V 3.57, P 2.98, F 3.33; cost V $0.0351, P $0.0379, F $0.0362.

Scoring the pre-statement: F/P cost 0.963 is in the predicted direction but above the predicted
0.91-0.93, and its CI contains 1.0. The letter of the refutation criterion (CI contains 1.0 *and*
point above 0.97) is not met, by 0.007; read plainly, the run did not detect the effect. F/V cost
1.035 (predicted about 0.95): still parity.

Reading: the trim removed about 750 prompt tokens per session, verified deterministically by smoke
and consistent with the per-run cache-write means (F - P = -666). At Sonnet prices that is about
$0.002-0.003 per session. That is smaller than two other sources of variation this run shows:

- Replicate drift: P here is the same binary as F in cl-trim-cold (6815f367). Its cost vs V was
  1.046 [0.948, 1.148] there and 1.075 [1.018, 1.131] here; the F/P gap (0.037) is the size of that
  drift. Correction to the cl-trim-cold report: "cost at parity with vanilla" did not replicate;
  this run puts that build above V (CI excludes 1).
- Per-task adoption flips (verified from rows): DevMap use per task is near all-or-nothing and flips
  between installs whose prompts differ only in tool and skill lists: gitpulse-rust-gitobserved P 5/6
  vs F 0/6 (F +31k tokens), dc-rust-worktreeroot P 0/6 vs F 6/6 (F -52k), and the same P binary was
  6/6 on worktreeroot in cl-trim-cold. The SessionStart hook output is identical in all of these runs,
  so the flip is not the index (verified); that small prompt differences flip the first move per task
  is inferred. The earlier sentence here ("same behaviour otherwise") was wrong and is withdrawn.

Tokens: F/V 0.870 [0.727, 1.008], P/V 0.862 [0.756, 0.992], callers P/V 0.835 [0.740, 0.967]. Every
run so far lands at 0.85-0.92 for the agent build vs V on these 9 tasks: a direction that replicates,
not a headline. The CIs are task bootstraps, so more reps will not tighten them; more tasks would.

F's remaining fixed overhead over V is about 1,360 cache-write tokens per run (guide ~740, plugin
skills ~250, MCP ~200 after the trim, hook ~170). No cost saving vs vanilla on caller questions.

Verification coverage for this change: devmap-serve full suite; devmap-cli bin unit tests (claude::,
integrate::, skills::, 124); devmap-cli `--test it` modules repo_scope_hardening, mcp_over_real_stdio,
standalone_namespace, claude_integration, shipped_skills, agents_install, guide_blocks_through_the_binary,
cli_json_contract, doctor_gaps, phase1_status_doctor_mcp, doctor_reports_edge_confidence,
claude_config_dir, the_cli_envelope_names_its_repository, hook_conformance,
every_command_is_in_the_presentation_stress (all pass); devmap-query guides/hygiene. Follow-up 2026-11-30 01:45Z (owner: "run the full devmap-cli suite and the Go integrate tests"):
full `cargo test --locked -p devmap-cli --no-fail-fast` (2 threads): bin 507/507, `it` 904 passed /
0 failed / 6 ignored, every other target passes except two daemon file-watcher tests,
daemon_envelope_freshness_cycles ("the daemon never noticed the edit within 45 s", pending=[]) and
over_limit_daemon_agrees_with_build::a_watched_file_growing_past_the_limit_settles_without_retries
("did not settle within 45s"). Both fail identically on the main checkout, which has none of this
change (control build, same host, same hour), so they are not caused by it; host swap was above the
steward's limit throughout. Go: `go test -count=1 ./devcouncil/integrate/... ./dc/devmap/...` with
MANVI_MAP_BINARY = devmap-agent-trim2: 618 passed, 0 failed, 1 skipped (Windows-only path test). The
Go integrate tests do not exercise a withheld-skills install, so how the Go receipt treats one is
still unverified by a test. The new tests were not run against the pre-fix code; that they fail there is
inferred from construction, and the P snapshot (10 skills, 41 tools) is the end-to-end evidence of
the pre-fix behaviour.

## Deviations

- **2026-12-13 — Edit-task regression suites, wall-time CIs, and sanitized publish:**
  Edit-task grading (`gradeEdit` and `validate`) now runs a package/module-wide `regression_cmd`
  (configured per active edit task in `tasks.json`) after the targeted hidden-test `test_cmd`
  passes; an edit run passes only when both exit 0, and `Grade` records `regression_pass` and
  `regression_detail`. `analyze` now aggregates `Row.WallS` (geometric-mean `wall_s` and
  `wall_s both-pass` ratios with 95% and Bonferroni task-bootstrap CIs) and regression failure
  rates over regression-checked runs. `agenttokens publish -tag <tag>` exports sanitized
  `runs.jsonl`, `summary.json`, and `REPORT.md` (omitting `raw/` transcripts and rejecting
  credentials or unstripped home paths) to `benchmarks/agenttokens/results/<tag>/`, and
  `agenttokens analyze -tag <tag>` can run offline against those committed results.

