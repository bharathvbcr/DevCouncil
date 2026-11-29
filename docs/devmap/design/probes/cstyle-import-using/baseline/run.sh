#!/bin/sh
# What DevMap does TODAY with the shapes the compiler probes pin down. Usage: sh run.sh > OBSERVED.txt
# Needs `devmap` on PATH and sqlite3. Only baseline/java and baseline/cpp are indexed; lib/ and
# extlib.hpp are deliberately absent, so they play "a declaration outside the scanned root".
set -u
here=$(cd "$(dirname "$0")" && pwd)
scratch=${TMPDIR:-/tmp}/cstyle-baseline.$$
devmap --version
for lang in java cpp; do
  mkdir -p "$scratch/$lang" && cp -R "$here/$lang/." "$scratch/$lang/"
  ( cd "$scratch/$lang" && git init -q . ) >/dev/null 2>&1
  devmap --db "$scratch/$lang.sqlite" build "$scratch/$lang" --full >/dev/null 2>&1 || { echo "build failed: $lang"; continue; }
  echo
  echo "=== $lang: non-Contains edges (kind: caller -> target, confidence, resolution)"
  sqlite3 "$scratch/$lang.sqlite" "select edge_kind||': '||source_symbol||' -> '||target_symbol||'  '||confidence||'  '||resolution from edge_rows where edge_kind not in ('Contains') order by 1"
  echo "=== $lang: unresolved call sites (caller, callee, reason, classification)"
  sqlite3 "$scratch/$lang.sqlite" "select u.source_symbol||'  '||u.callee_name from unresolved_rows u where u.source_symbol like '%app%' or u.source_symbol like '%.g' order by 1"
done
rm -rf "$scratch"
