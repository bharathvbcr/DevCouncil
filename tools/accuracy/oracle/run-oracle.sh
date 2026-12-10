#!/usr/bin/env bash
set -euo pipefail

# Deterministic multi-language LSP oracle runner.
# Runs `devmap-lsplabel` over each pinned public repository (or local corpus dir)
# and scores the results with `real_corpus_accuracy`.

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
WORK_DIR="${DEVMAP_ORACLE_WORKDIR:-$(mktemp -d)}"
MANIFEST="${DEVMAP_ORACLE_REPOS:-$REPO_ROOT/tools/accuracy/oracle/repos.json}"

echo "Building devmap-lsplabel..."
cargo build --release --manifest-path "$REPO_ROOT/rust/Cargo.toml" -p devmap-lsplabel
LSPLABEL="$REPO_ROOT/rust/target/release/lsplabel"

echo "Pinned oracle language servers:"
"$LSPLABEL" -list-servers

if [[ "${1:-}" == "--verify-only" ]]; then
  echo "Running CI accuracy and dead-tier eligibility verification..."
  cargo test --manifest-path "$REPO_ROOT/rust/Cargo.toml" -p devmap-analyze --test real_corpus_accuracy
  cargo test --manifest-path "$REPO_ROOT/rust/Cargo.toml" -p devmap-cli --test dead_tier_eligibility
  exit 0
fi

count="$(jq '.repositories | length' "$MANIFEST")"
for i in $(seq 0 $((count - 1))); do
  name="$(jq -r ".repositories[$i].name" "$MANIFEST")"
  url="$(jq -r ".repositories[$i].url" "$MANIFEST")"
  commit="$(jq -r ".repositories[$i].commit" "$MANIFEST")"
  checkout="$WORK_DIR/$name"

  if [[ ! -d "$checkout/.git" ]]; then
    git clone --quiet --filter=blob:none "$url" "$checkout"
  fi
  git -C "$checkout" checkout --quiet "$commit"
  mkdir -p "$checkout/.devmap-accuracy"

  langs="$(jq -r ".repositories[$i].languages[]" "$MANIFEST")"
  for lang in $langs; do
    echo "Labeling $name ($lang) at $commit..."
    "$LSPLABEL" \
      -root "$checkout" \
      -lang "$lang" \
      -o "$checkout/.devmap-accuracy/labels-$lang.json" \
      -report "$checkout/.devmap-accuracy/report-$lang.json"
  done
done

echo "Oracle labeling complete in $WORK_DIR."
