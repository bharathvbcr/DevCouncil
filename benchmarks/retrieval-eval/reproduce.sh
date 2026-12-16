#!/usr/bin/env bash
# End-to-end reproduction script for benchmarks/retrieval-eval/.
#
# Fetches pinned third-party repositories (from repos.json), builds corpora,
# generates commit-subject and doc-comment queries, runs dcgrep rank (A) and
# devmap ask --evidence (ask), and scores every view via score.sh.
#
# Usage:
#   RE=path/to/rank-eval DCGREP=path/to/dcgrep DEVMAP=path/to/devmap \
#     WORK=/tmp/retrieval-eval-work benchmarks/retrieval-eval/reproduce.sh
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
: "${RE:?path to rank-eval}"
: "${DCGREP:?path to dcgrep}"
: "${DEVMAP:?path to devmap}"
WORK="${WORK:-/tmp/retrieval-eval-work}"
JOBS="${JOBS:-4}"
TOP_K="${TOP_K:-100}"

mkdir -p "$WORK" "$HERE/runs"

# 1. DevCouncil at dbd0193a
DC_DIR="$WORK/devcouncil"
DC_STRIP="$WORK/devcouncil-stripped"
rm -rf "$DC_DIR" "$DC_STRIP"
mkdir -p "$DC_DIR"
git -C "$ROOT" archive dbd0193a02f6443fc9733e0133169f06b978e4c6 | tar -x -C "$DC_DIR"
echo "{\"root\":\"$DC_DIR\"}" | "$DCGREP" index > "$WORK/devcouncil-dcgrep.json"
"$DEVMAP" --root "$DC_DIR" --no-daemon --progress never build --json > "$WORK/devcouncil-devmap.json"

"$RE" dcgrep --bin "$DCGREP" --root "$DC_DIR" --queries "$HERE/commit-subjects.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/commit.A.W.jsonl"
"$RE" dcgrep --bin "$DCGREP" --root "$DC_DIR" --queries "$HERE/stranger-labeled.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/stranger.A.W.jsonl"
"$RE" devmap-ask --bin "$DEVMAP" --root "$DC_DIR" --queries "$HERE/commit-subjects.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/commit.ask.W.jsonl"
"$RE" devmap-ask --bin "$DEVMAP" --root "$DC_DIR" --queries "$HERE/stranger-labeled.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/stranger.ask.W.jsonl"

# 2. Reproducible 250-query doc-comment harness over comment-stripped DevCouncil
"$RE" doc-comments \
  --root "$DC_DIR" \
  --corpus "$HERE/corpus-W.txt" \
  --max-queries 250 \
  --seed 20261029 \
  --out-queries "$HERE/doc-comments.jsonl" \
  --out-stripped "$DC_STRIP"
echo "{\"root\":\"$DC_STRIP\"}" | "$DCGREP" index > "$WORK/devcouncil-stripped-dcgrep.json"
"$DEVMAP" --root "$DC_STRIP" --no-daemon --progress never build --json > "$WORK/devcouncil-stripped-devmap.json"
"$RE" dcgrep --bin "$DCGREP" --root "$DC_STRIP" --queries "$HERE/doc-comments.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/doc-comments.A.W.jsonl"
"$RE" devmap-ask --bin "$DEVMAP" --root "$DC_STRIP" --queries "$HERE/doc-comments.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/doc-comments.ask.W.jsonl"

# 3. Pinned third-party multi-language repositories
run_third_party() {
  local name=$1 url=$2 sha=$3
  local clone="$WORK/clones/$name"
  local tree="$WORK/trees/$name"
  local out="$HERE/repos/$name"
  if [[ ! -d "$clone" ]]; then
    mkdir -p "$(dirname "$clone")"
    git clone --quiet "$url" "$clone"
  fi
  rm -rf "$tree"
  mkdir -p "$tree" "$out/runs"
  git -C "$clone" archive "$sha" | tar -x -C "$tree"
  echo "{\"root\":\"$tree\"}" | "$DCGREP" index > "$WORK/${name}-dcgrep.json"
  "$DEVMAP" --root "$tree" --no-daemon --progress never build --json > "$WORK/${name}-devmap.json"
  "$RE" corpus --root "$tree" --out "$out/corpus.txt"
  "$RE" commits --repo "$clone" --rev "$sha" --corpus "$out/corpus.txt" --corpus-root "$tree" --out "$out/commit-subjects.jsonl"
  "$RE" dcgrep --bin "$DCGREP" --root "$tree" --queries "$out/commit-subjects.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$out/runs/commit.A.jsonl"
  "$RE" devmap-ask --bin "$DEVMAP" --root "$tree" --queries "$out/commit-subjects.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$out/runs/commit.ask.jsonl"
  "$RE" dcgrep --bin "$DCGREP" --root "$tree" --queries "$out/stranger-labeled.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$out/runs/stranger.A.jsonl"
  "$RE" devmap-ask --bin "$DEVMAP" --root "$tree" --queries "$out/stranger-labeled.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$out/runs/stranger.ask.jsonl"
}

run_third_party goreleaser https://github.com/goreleaser/goreleaser.git 6c40150d9d0b9c01294a51a69abe35f0a865f5f4
run_third_party starship   https://github.com/starship/starship.git     ebcaaecd7431a014c6075414dc3c5c585a8b79ea
run_third_party hono       https://github.com/honojs/hono.git           f6e5ce1473781ffa1fa245c78c4767a78988515c
run_third_party pdm        https://github.com/pdm-project/pdm.git       944a6f8fd09d10e149486675584bdafcf86343c3

# 4. Score all views
RE="$RE" "$HERE/score.sh"
