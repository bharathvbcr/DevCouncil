#!/usr/bin/env bash
# Fuse and score every arm for every view across DevCouncil and pinned
# third-party multi-language repositories.
#
# By default, uses the committed compact run files under
# benchmarks/retrieval-eval/runs/ and benchmarks/retrieval-eval/repos/*/runs/
# so scoring requires no private local files:
#
#   RE=path/to/rank-eval benchmarks/retrieval-eval/score.sh
#
# Override RUNS or OUT as needed:
#
#   RE=path/to/rank-eval RUNS=dir OUT=dir benchmarks/retrieval-eval/score.sh
#
# Arms:
#   A     = dcgrep rank, code-v1 (BM25, no model)
#   ask   = devmap ask --evidence --json (TF-IDF + personalized PageRank)
#   A+ask = RRF(A, ask), k = 60
#   (Optional historical DevCouncil arms when B and C runs are present in $RUNS:
#    B = learned sparse doc-v2-mini, C = dense MiniLM, D = RRF(A, C),
#    AB = RRF(A, B), ABC = RRF(A, B, C), all k = 60.)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
: "${RE:?path to rank-eval}"
RUNS="${RUNS:-$HERE/runs}"
OUT="${OUT:-$HERE/results}"
mkdir -p "$OUT"
EXCL=(--exclude-prefix docs/ --exclude-suffix .md)

view_ask() { # name a_run ask_run queries corpus [exclusions...]
  local name=$1 a=$2 ask=$3 queries=$4 corpus=$5
  shift 5
  local dir="$OUT/$name"
  mkdir -p "$dir"
  "$RE" fuse --corpus "$corpus" "$@" --out "$dir/A+ask.jsonl" "$a" "$ask"
  "$RE" score --queries "$queries" --corpus "$corpus" "$@" --label "$name" \
    --baseline A --arm "A=$a" --arm "ask=$ask" --arm "A+ask=$dir/A+ask.jsonl" \
    --resamples 5000 --json "$dir/scores.json" | tee "$dir/scores.md"
  rm -f "$dir/A+ask.jsonl"
}

view_historical() { # name set condition queries corpus [exclusions...]
  local name=$1 set=$2 cond=$3 queries=$4 corpus=$5
  shift 5
  local a="$RUNS/$set.A.$cond.jsonl" b="$RUNS/$set.B.W.jsonl" c="$RUNS/$set.C.W.jsonl"
  if [[ ! -f "$a" || ! -f "$b" || ! -f "$c" ]]; then
    return 0
  fi
  local dir="$OUT/$name"
  mkdir -p "$dir"
  "$RE" fuse --corpus "$corpus" "$@" --out "$dir/D.jsonl" "$a" "$c"
  "$RE" fuse --corpus "$corpus" "$@" --out "$dir/AB.jsonl" "$a" "$b"
  "$RE" fuse --corpus "$corpus" "$@" --out "$dir/ABC.jsonl" "$a" "$b" "$c"
  "$RE" score --queries "$queries" --corpus "$corpus" "$@" --label "$name" \
    --baseline A --arm "A=$a" --arm "B=$b" --arm "C=$c" \
    --arm "D=$dir/D.jsonl" --arm "AB=$dir/AB.jsonl" --arm "ABC=$dir/ABC.jsonl" \
    --resamples 5000 --json "$dir/scores.json" | tee "$dir/scores.md"
  "$RE" score --queries "$queries" --corpus "$corpus" "$@" --label "$name (baseline B)" \
    --baseline B --arm "A=$a" --arm "B=$b" --arm "C=$c" \
    --arm "D=$dir/D.jsonl" --arm "AB=$dir/AB.jsonl" --arm "ABC=$dir/ABC.jsonl" \
    --resamples 5000 --json "$dir/scores-vsB.json" > "$dir/scores-vsB.md"
  "$RE" score --queries "$queries" --corpus "$corpus" "$@" --label "$name (baseline AB)" \
    --baseline AB --arm "A=$a" --arm "B=$b" --arm "C=$c" \
    --arm "D=$dir/D.jsonl" --arm "AB=$dir/AB.jsonl" --arm "ABC=$dir/ABC.jsonl" \
    --resamples 5000 --json "$dir/scores-vsAB.json" > "$dir/scores-vsAB.md"
  rm -f "$dir/D.jsonl" "$dir/AB.jsonl" "$dir/ABC.jsonl"
}

# 1. DevCouncil (single-repo: dbd0193a)
C="$HERE/commit-subjects.jsonl"
S="$HERE/stranger-labeled.jsonl"
D="$HERE/doc-comments.jsonl"

view_ask devcouncil-commit "$RUNS/commit.A.W.jsonl" "$RUNS/commit.ask.W.jsonl" "$C" "$HERE/corpus-W.txt"
view_ask devcouncil-stranger-nodocs "$RUNS/stranger.A.W.jsonl" "$RUNS/stranger.ask.W.jsonl" "$S" "$HERE/corpus-W.txt" "${EXCL[@]}"
view_ask devcouncil-stranger-all "$RUNS/stranger.A.W.jsonl" "$RUNS/stranger.ask.W.jsonl" "$S" "$HERE/corpus-W.txt"
if [[ -f "$D" && -f "$RUNS/doc-comments.A.W.jsonl" && -f "$RUNS/doc-comments.ask.W.jsonl" ]]; then
  view_ask devcouncil-doc-comments "$RUNS/doc-comments.A.W.jsonl" "$RUNS/doc-comments.ask.W.jsonl" "$D" "$HERE/corpus-W.txt"
fi

# Historical DevCouncil views (only re-scored if B and C runs are provided in $RUNS)
view_historical W-commit commit W "$C" "$HERE/corpus-W.txt"
view_historical W-stranger-nodocs stranger W "$S" "$HERE/corpus-W.txt" "${EXCL[@]}"
view_historical W-stranger-all stranger W "$S" "$HERE/corpus-W.txt"
view_historical P-commit commit P "$C" "$HERE/corpus-P.txt"
view_historical P-stranger-nodocs stranger P "$S" "$HERE/corpus-P.txt" "${EXCL[@]}"
view_historical P-stranger-all stranger P "$S" "$HERE/corpus-P.txt"

# 2. Pinned third-party multi-language repositories
for repo in goreleaser starship hono pdm; do
  rdir="$HERE/repos/$repo"
  rruns="$rdir/runs"
  rcorp="$rdir/corpus.txt"
  view_ask "${repo}-commit" "$rruns/commit.A.jsonl" "$rruns/commit.ask.jsonl" "$rdir/commit-subjects.jsonl" "$rcorp"
  view_ask "${repo}-stranger-nodocs" "$rruns/stranger.A.jsonl" "$rruns/stranger.ask.jsonl" "$rdir/stranger-labeled.jsonl" "$rcorp" "${EXCL[@]}"
  view_ask "${repo}-stranger-all" "$rruns/stranger.A.jsonl" "$rruns/stranger.ask.jsonl" "$rdir/stranger-labeled.jsonl" "$rcorp"
done
