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
#
# Opt-in experimental context-pack arm (requires a --release devmap binary;
# writes context-pack runs to $CP_OUT without touching committed baseline runs):
#   WITH_CONTEXT_PACK=1 RE=path/to/rank-eval DCGREP=path/to/dcgrep \
#     DEVMAP=path/to/release/devmap WORK=/tmp/retrieval-eval-work \
#     benchmarks/retrieval-eval/reproduce.sh
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
: "${RE:?path to rank-eval}"
: "${DCGREP:?path to dcgrep}"
: "${DEVMAP:?path to devmap}"
WORK="${WORK:-/tmp/retrieval-eval-work}"
JOBS="${JOBS:-4}"
TOP_K="${TOP_K:-100}"
WITH_CONTEXT_PACK="${WITH_CONTEXT_PACK:-0}"
CP_OUT="${CP_OUT:-$WORK/context-pack-runs}"
CP_BUDGET="${CP_BUDGET:-4000}"
CP_MAX_HOPS="${CP_MAX_HOPS:-2}"
CP_MAX_NODES="${CP_MAX_NODES:-64}"
CP_FOCAL_COUNT="${CP_FOCAL_COUNT:-5}"
CP_MIN_CONFIDENCE="${CP_MIN_CONFIDENCE:-1.0}"

mkdir -p "$WORK" "$HERE/runs"
if [[ "$WITH_CONTEXT_PACK" == "1" ]]; then
  mkdir -p "$CP_OUT"
fi

devmap_build() {
  local root_dir=$1 out_json=$2
  if [[ "$WITH_CONTEXT_PACK" == "1" ]]; then
    DEVMAP_EXP_CONTEXT_PACK=1 "$DEVMAP" --root "$root_dir" --no-daemon --progress never build --json > "$out_json"
  else
    "$DEVMAP" --root "$root_dir" --no-daemon --progress never build --json > "$out_json"
  fi
}

run_context_pack() {
  local root_dir=$1 queries=$2 out_jsonl=$3
  "$RE" context-pack \
    --bin "$DEVMAP" \
    --root "$root_dir" \
    --queries "$queries" \
    --budget "$CP_BUDGET" \
    --max-hops "$CP_MAX_HOPS" \
    --max-nodes "$CP_MAX_NODES" \
    --focal-count "$CP_FOCAL_COUNT" \
    --min-confidence "$CP_MIN_CONFIDENCE" \
    --top-k "$TOP_K" \
    --out "$out_jsonl"
}

# 1. DevCouncil at dbd0193a
DC_DIR="$WORK/devcouncil"
DC_STRIP="$WORK/devcouncil-stripped"
rm -rf "$DC_DIR" "$DC_STRIP"
mkdir -p "$DC_DIR"
git -C "$ROOT" archive dbd0193a02f6443fc9733e0133169f06b978e4c6 | tar -x -C "$DC_DIR"
echo "{\"root\":\"$DC_DIR\"}" | "$DCGREP" index > "$WORK/devcouncil-dcgrep.json"
devmap_build "$DC_DIR" "$WORK/devcouncil-devmap.json"

"$RE" dcgrep --bin "$DCGREP" --root "$DC_DIR" --queries "$HERE/commit-subjects.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/commit.A.W.jsonl"
"$RE" dcgrep --bin "$DCGREP" --root "$DC_DIR" --queries "$HERE/stranger-labeled.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/stranger.A.W.jsonl"
"$RE" devmap-ask --bin "$DEVMAP" --root "$DC_DIR" --queries "$HERE/commit-subjects.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/commit.ask.W.jsonl"
"$RE" devmap-ask --bin "$DEVMAP" --root "$DC_DIR" --queries "$HERE/stranger-labeled.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/stranger.ask.W.jsonl"
if [[ "$WITH_CONTEXT_PACK" == "1" ]]; then
  run_context_pack "$DC_DIR" "$HERE/commit-subjects.jsonl" "$CP_OUT/devcouncil.commit.context-pack.jsonl"
  run_context_pack "$DC_DIR" "$HERE/stranger-labeled.jsonl" "$CP_OUT/devcouncil.stranger.context-pack.jsonl"
fi

# 2. Reproducible 250-query doc-comment harness over comment-stripped DevCouncil
"$RE" doc-comments \
  --root "$DC_DIR" \
  --corpus "$HERE/corpus-W.txt" \
  --max-queries 250 \
  --seed 20261029 \
  --out-queries "$HERE/doc-comments.jsonl" \
  --out-stripped "$DC_STRIP"
echo "{\"root\":\"$DC_STRIP\"}" | "$DCGREP" index > "$WORK/devcouncil-stripped-dcgrep.json"
devmap_build "$DC_STRIP" "$WORK/devcouncil-stripped-devmap.json"
"$RE" dcgrep --bin "$DCGREP" --root "$DC_STRIP" --queries "$HERE/doc-comments.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/doc-comments.A.W.jsonl"
"$RE" devmap-ask --bin "$DEVMAP" --root "$DC_STRIP" --queries "$HERE/doc-comments.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$HERE/runs/doc-comments.ask.W.jsonl"
if [[ "$WITH_CONTEXT_PACK" == "1" ]]; then
  run_context_pack "$DC_STRIP" "$HERE/doc-comments.jsonl" "$CP_OUT/devcouncil.doc-comments.context-pack.jsonl"
fi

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
  devmap_build "$tree" "$WORK/${name}-devmap.json"
  "$RE" corpus --root "$tree" --out "$out/corpus.txt"
  "$RE" commits --repo "$clone" --rev "$sha" --corpus "$out/corpus.txt" --corpus-root "$tree" --out "$out/commit-subjects.jsonl"
  "$RE" dcgrep --bin "$DCGREP" --root "$tree" --queries "$out/commit-subjects.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$out/runs/commit.A.jsonl"
  "$RE" devmap-ask --bin "$DEVMAP" --root "$tree" --queries "$out/commit-subjects.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$out/runs/commit.ask.jsonl"
  "$RE" dcgrep --bin "$DCGREP" --root "$tree" --queries "$out/stranger-labeled.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$out/runs/stranger.A.jsonl"
  "$RE" devmap-ask --bin "$DEVMAP" --root "$tree" --queries "$out/stranger-labeled.jsonl" --jobs "$JOBS" --top-k "$TOP_K" --out "$out/runs/stranger.ask.jsonl"
  if [[ "$WITH_CONTEXT_PACK" == "1" ]]; then
    run_context_pack "$tree" "$out/commit-subjects.jsonl" "$CP_OUT/${name}.commit.context-pack.jsonl"
    run_context_pack "$tree" "$out/stranger-labeled.jsonl" "$CP_OUT/${name}.stranger.context-pack.jsonl"
  fi
}

run_third_party goreleaser https://github.com/goreleaser/goreleaser.git 6c40150d9d0b9c01294a51a69abe35f0a865f5f4
run_third_party starship   https://github.com/starship/starship.git     ebcaaecd7431a014c6075414dc3c5c585a8b79ea
run_third_party hono       https://github.com/honojs/hono.git           f6e5ce1473781ffa1fa245c78c4767a78988515c
run_third_party pdm        https://github.com/pdm-project/pdm.git       944a6f8fd09d10e149486675584bdafcf86343c3

# 4. Score all views
WITH_CONTEXT_PACK="$WITH_CONTEXT_PACK" CP_RUNS="$CP_OUT" RE="$RE" "$HERE/score.sh"
