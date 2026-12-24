#!/bin/bash
# Interleaved per-segment A/B of devmap by instructions retired (macOS).
#
#   devmap_segments_ab.sh <out dir> <corpus git dir> <reps> <label=binary> [<label=binary> ...]
#
# Wall time is useless on a shared host; instructions retired hold to about 1%
# at any load. Give the same binary twice (a=..., a2=...) for the A/A floor.
# Each rep rotates the arm order and, per arm, in a private store and state
# directory, runs:
#   cold     build --full
#   inc1     one Rust file edited (first build after a cold one)
#   inc2     another file edited (prunes: the steady state)
#   q:*      read queries against the arm's own inc2 store
# One row per step in <out>/runs.tsv: arm rep step ginstr wall_s peak_mb disk_mb
#   disk_mb  db + wal + csr + every sidecar in the state directory, after the step
# summary.txt gives min and median per step and each arm's ratio to the first.
# IMPACT_TARGET names the exact symbol for q:impact (default: DevCouncil's Store).
# SKIP_QUERIES=1 / SKIP_BUILDS_AFTER_COLD=1 narrow the run. A failing step is
# reported and the script exits 1; it never writes a row for a failed step.
set -u
OUT=$1; CORPUS=$(cd "$2" && pwd); REPS=$3; shift 3
mkdir -p "$OUT"; OUT=$(cd "$OUT" && pwd)
TSV=$OUT/runs.tsv
[ -s "$TSV" ] || printf 'arm\trep\tstep\tginstr\twall_s\tpeak_mb\tdisk_mb\n' > "$TSV"
E1=$(git -C "$CORPUS" ls-files '*.rs' | sed -n 5p); E2=$(git -C "$CORPUS" ls-files '*.rs' | sed -n 40p)
[ -n "$E1" ] && [ -n "$E2" ] || { echo "corpus needs at least 40 tracked .rs files" >&2; exit 2; }
FAIL=0
restore() { git -C "$CORPUS" checkout -q -- "$E1" "$E2"; }
trap restore EXIT
step() { # arm rep step binary args...
  local arm=$1 rep=$2 name=$3; shift 3
  local base="$OUT/$arm-$rep-${name//[^a-z0-9]/_}"
  if ! /usr/bin/time -l "$@" > "$base.json" 2> "$base.err"; then
    echo "FAILED $arm rep $rep $name: $(head -c 300 "$base.err")" >&2; FAIL=1; return
  fi
  local disk; disk=$(du -sk "$DEVMAP_STATE_DIR" | cut -f1)
  awk -v p="$arm	$rep	$name" -v d="$disk" '/ real /{r=$1} /instructions retired/{i=$1} /peak memory footprint/{m=$1}
    END{printf "%s\t%.3f\t%.2f\t%.0f\t%.1f\n",p,i/1e9,r,m/1048576,d/1024}' "$base.err" >> "$TSV"
}
ARMS=("$@"); N=${#ARMS[@]}
for ((rep=1; rep<=REPS; rep++)); do
  for ((k=0; k<N; k++)); do
    a=${ARMS[$(((k+rep-1)%N))]}; arm=${a%%=*}; bin=${a#*=}
    restore
    export DEVMAP_STATE_DIR="$OUT/state-$arm" DEVMAP_NO_DAEMON=1 DEVMAP_FILE_LOG=0
    rm -rf "$DEVMAP_STATE_DIR"; mkdir -p "$DEVMAP_STATE_DIR/codeintel"
    db=$DEVMAP_STATE_DIR/codeintel/devmap.sqlite
    run() { local n=$1; shift; step "$arm" "$rep" "$n" "$bin" --root "$CORPUS" --db "$db" "$@" --json; }
    run cold build --full
    if [ "${SKIP_BUILDS_AFTER_COLD:-0}" != 1 ]; then
      echo 'fn zz_probe_a() { let x = 1; let _ = x; }' >> "$CORPUS/$E1"; run inc1 build
      echo 'fn zz_probe_b() { let x = 1; let _ = x; }' >> "$CORPUS/$E2"; run inc2 build
    fi
    if [ "${SKIP_QUERIES:-0}" != 1 ]; then
      run q:status status
      run q:search search resolve
      run q:explore explore save_generation_tx
      run q:impact impact "${IMPACT_TARGET:-rust/devmap-store/src/db.rs::Store}"
      run q:dead dead
      run q:literals literals devmap
      run q:clones clones
      run q:ask ask --evidence "how does the store prune old generations"
    fi
  done
done
python3 -I - "$TSV" "${ARMS[0]%%=*}" > "$OUT/summary.txt" <<'PY'
import sys, collections, statistics as st
rows = [l.rstrip("\n").split("\t") for l in open(sys.argv[1])][1:]
base = sys.argv[2]
v = collections.defaultdict(list); steps = []; arms = []
for a, r, s, g, w, m, d in rows:
    v[a, s].append((float(g), float(w), float(m), float(d)))
    if s not in steps: steps.append(s)
    if a not in arms: arms.append(a)
print(f"{'step':12s}{'arm':10s}{'n':>3s}{'Ginstr min':>12s}{'median':>10s}{'spread%':>9s}{'wall min':>10s}{'peak MB':>9s}{'disk MB':>9s}{base+'/arm':>11s}")
for s in steps:
    b = v.get((base, s))
    for a in arms:
        x = v.get((a, s))
        if not x: continue
        g = [i[0] for i in x]
        print(f"{s:12s}{a:10s}{len(g):3d}{min(g):12.2f}{st.median(g):10.2f}{100*(max(g)/min(g)-1):9.1f}{min(i[1] for i in x):10.2f}{min(i[2] for i in x):9.0f}{min(i[3] for i in x):9.1f}{(min(i[0] for i in b)/min(g) if b else 0):10.2f}x")
PY
cat "$OUT/summary.txt"
exit $FAIL
