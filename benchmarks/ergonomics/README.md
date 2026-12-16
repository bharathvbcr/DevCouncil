# ergonomics: unified transcript ergonomics analyzer CLI

Offline, zero-dependency CLI that normalizes both DevCouncil (`Claude Code stream-json`) and Manvi (`manvi run --json` / `manvibench` NDJSON) transcripts into one canonical event model and computes the 4 tool ergonomics metrics with repeated-run bootstrap confidence intervals and paired baseline-vs-candidate delta checks:

1. `calls_to_first_useful_answer` — tool calls executed before the first non-empty useful final answer boundary (aggregated only over completed runs with `has_useful_answer=true`).
2. `wrong_tool_rate` — fraction of tool calls whose result had an explicit wrong-tool, schema validation, policy-denial, or harness-refusal error (routine runtime errors such as failing tests or missing files are excluded).
3. `grep_fallback_rate` — fraction of tool calls that are grep/text-search calls following a DevMap/code-graph/batch tool call or a confirmed wrong-tool failure.
4. `tool_output_tokens` — total estimated tokens spent on tool outputs (`ceil(bytes / 4)`), alongside `tool_output_bytes`.

## Build & Test

Run from this directory (`GOWORK=off` because this module is outside `go.work`):

```bash
GOWORK=off go test -v ./...
GOWORK=off go build -o /tmp/ergonomics .
```

## Usage

Analyze a single transcript directory (auto-detecting Claude Code vs Manvi NDJSON):

```bash
ergonomics analyze --input /path/to/raw \
  --json-out ergonomics.json \
  --markdown-out ergonomics.md
```

Compare baseline and candidate transcript directories (paired on `(task_id, rep)` when available):

```bash
ergonomics analyze \
  --baseline /path/to/baseline/raw \
  --candidate /path/to/candidate/raw \
  --json-out comparison.json \
  --markdown-out comparison.md
```

Compare two arms inside one directory:

```bash
ergonomics analyze \
  --input /path/to/results/tag/raw \
  --baseline-arm V \
  --candidate-arm F \
  --json-out comparison.json
```
