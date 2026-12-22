#!/bin/bash
# Interleaved A/B timing of `devmap build` on a frozen corpus.
#
#   devmap_build_ab.sh <out dir> <corpus dir> <reps> <label=binary> [<label=binary> ...]
#
# Prefixing an arm with `warm:` (e.g. `warm:daemon=/path/to/devmap`), or setting
# `AB_WARM_DAEMON=1`, runs that arm against a live `devmap serve` daemon bound
# to the rep's scratch DB and a per-rep IPC socket (`DEVMAP_IPC_PATH`), sampling
# daemon peak RSS (`VmHWM`) after `inc2` and stopping the daemon before cleanup.
#
# Each rep runs every arm in turn (ABAB..., the order rotated each rep so no arm
# always goes first) through three builds into its own scratch DB:
#   cold    `build --full`                         (1 generation)
#   inc1    one file changed                       (1 -> 2 generations; no prune)
#   inc2    another file changed                   (2 -> 3, prunes back to 2: steady state)
# Every build's `--json` result is kept as <out>/<arm>-<rep>-<kind>.json and one
# row per build lands in <out>/runs.tsv:
#   arm rep kind total extract resolver_index resolve analyze persist write prune_gen prune_ext vacuum artifacts art_status art_freshness art_load art_render art_write art_stamp symbols edges unresolved peak_rss_kib peak_rss_mib db_bytes db_main_bytes db_wal_bytes sidecar_bytes daemon_peak_rss_mib
# AB_MANIFEST=1 adds --manifest to every build, so the "writing consumer
# artifacts" stage and its artifacts:* phases are measured (a build without the
# flag writes none and those columns are empty). A binary that predates the
# phases leaves the art_* columns empty and still reports the stage total.
# summary.txt then gives min, median, max, spread, daemon peak RSS, and DB size
# per arm and kind, plus pairwise A/B deltas and A/A noise floor when applicable.
#
# A build that exits non-zero (or whose --json result cannot be read) writes no
# row. Each one is reported on stderr as it happens (arm, rep, kind, exit code,
# the .err file holding the build's stderr), summary.txt is still written for
# the builds that succeeded, and the script lists every failure again at the end
# and exits 1. Exit 0 therefore means every row of every arm is in runs.tsv.
# benchmarks/test_devmap_build_ab.sh pins this with stub binaries.
#
# The corpus is a git repository; the edited files are restored with `git
# checkout` after each rep, so every rep starts from the same tree.
set -u
OUT=$1
CORPUS=$2
REPS=$3
shift 3
mkdir -p "$OUT"
TSV="$OUT/runs.tsv"
printf 'arm\trep\tkind\ttotal\textract\tresolver_index\tresolve\tanalyze\tpersist\twrite\tprune_gen\tprune_ext\tvacuum\tartifacts\tart_status\tart_freshness\tart_load\tart_render\tart_write\tart_stamp\tsymbols\tedges\tunresolved\tpeak_rss_kib\tpeak_rss_mib\tdb_bytes\tdb_main_bytes\tdb_wal_bytes\tsidecar_bytes\tdaemon_peak_rss_mib\n' > "$TSV"
MANIFEST_FLAG=""
if [ "${AB_MANIFEST:-0}" = 1 ]; then MANIFEST_FLAG="--manifest"; fi

EDIT1=$(cd "$CORPUS" && git ls-files '*.ts' | head -1)
# A corpus with no TypeScript edits its first Go file instead, so the harness
# does not append to the corpus directory itself.
if [ -z "$EDIT1" ]; then EDIT1=$(cd "$CORPUS" && git ls-files '*.go' | head -1); fi
if [ -z "$EDIT1" ]; then echo "no .ts or .go file in $CORPUS to edit" >&2; exit 2; fi
EDIT2=$(cd "$CORPUS" && git ls-files '*.rs' | head -1)
if [ -z "$EDIT2" ]; then
  EDIT2=$(cd "$CORPUS" && git ls-files '*.ts' '*.go' | grep -Fxv "$EDIT1" | head -1)
fi
if [ -z "$EDIT2" ]; then EDIT2="$EDIT1"; fi

sample_peak_rss_mib() {
  local pid=$1
  if [ -z "$pid" ]; then
    echo ""
    return 0
  fi
  if [ -r "/proc/$pid/status" ]; then
    awk '/^VmHWM:/ { printf "%.1f", $2 / 1024.0; found=1 } END { if (!found) printf "" }' "/proc/$pid/status"
    return 0
  fi
  local kb
  kb=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ')
  if [ -n "$kb" ]; then
    awk -v k="$kb" 'BEGIN { printf "%.1f", k / 1024.0 }'
  else
    echo ""
  fi
}

row() {
  # $1 arm $2 rep $3 kind $4 json $5 db $6 rss_file $7 daemon_peak_rss_mib
  python3 -I - "$1" "$2" "$3" "$4" "$5" "$6" "${7:-}" "$CORPUS" >> "$TSV" <<'PY'
import glob, json, os, sys
arm, rep, kind, path, db, rss_path, daemon_rss_mib, corpus = sys.argv[1:]
d = json.load(open(path))
t = d["timings"]
def find(stages, prefix):
    for s in stages:
        if s["stage"].startswith(prefix):
            return s
        hit = find(s.get("sub", []), prefix)
        if hit:
            return hit
    return None
def sec(prefix):
    s = find(t["stages"], prefix)
    return "%.4f" % s["seconds"] if s else ""
db_main = os.path.getsize(db) if os.path.exists(db) else 0
db_wal = os.path.getsize(db + "-wal") if os.path.exists(db + "-wal") else 0
size = db_main + db_wal
peak_rss_kib = open(rss_path).read().strip() if os.path.exists(rss_path) else ""
peak_rss_mib = "%.2f" % (int(peak_rss_kib) / 1024.0) if peak_rss_kib else ""
sidecar_names = ("resolver-index.bin.zst", "resolution-meta.bin.zst", "resolution-state.bin.zst", "analysis-extractions.bin.zst")
sidecar_bytes = 0
db_dir = os.path.dirname(db) or "."
for sidecar_name in ("resolver-snapshot.bin.zst", "resolver-state.sqlite", "resolver-state.sqlite-wal", "resolver-state.sqlite-shm"):
    p = os.path.join(db_dir, sidecar_name)
    if os.path.isfile(p):
        sidecar_bytes += os.path.getsize(p)
state_dirs = [os.environ["DEVMAP_STATE_DIR"]] if os.environ.get("DEVMAP_STATE_DIR") else [
    os.path.join(corpus, ".devcouncil"),
    os.path.join(corpus, ".devmap"),
]
for state_dir in state_dirs:
    for sidecar_name in ("resolver-snapshot.bin.zst", "resolver-state.sqlite", "resolver-state.sqlite-wal", "resolver-state.sqlite-shm"):
        codeintel_sidecar = os.path.join(state_dir, "codeintel", sidecar_name)
        if os.path.isfile(codeintel_sidecar) and os.path.abspath(codeintel_sidecar) != os.path.abspath(os.path.join(db_dir, sidecar_name)):
            sidecar_bytes += os.path.getsize(codeintel_sidecar)
    for pattern in ("resolution-delta-*", "resolution-reuse-*"):
        for dpath in glob.glob(os.path.join(state_dir, pattern)):
            if not os.path.isdir(dpath):
                continue
            for fname in sidecar_names:
                fpath = os.path.join(dpath, fname)
                if os.path.isfile(fpath):
                    sidecar_bytes += os.path.getsize(fpath)
print("\t".join([arm, rep, kind, "%.4f" % t["total_seconds"], sec("extract:files"), sec("resolver:index"),
                 sec("resolving"), sec("analyzing"), sec("persisting"), sec("persist:write"),
                 sec("persist:prune_generations"), sec("persist:prune_extractions"), sec("persist:vacuum"),
                 sec("writing consumer artifacts"), sec("artifacts:status"), sec("artifacts:freshness"),
                 sec("artifacts:load"), sec("artifacts:render"), sec("artifacts:write"),
                 sec("artifacts:stamp_write"), str(d["symbols"]), str(d["edges"]),
                 str(d["unresolved_calls"]), peak_rss_kib, peak_rss_mib, str(size), str(db_main), str(db_wal), str(sidecar_bytes), daemon_rss_mib]))
PY
}

build() {
  # $1 binary $2 db $3 json $4 ipc_sock (empty for cold CLI) $5.. extra flags
  local bin=$1 db=$2 json=$3 sock=$4 rss="${3%.json}.rss"
  shift 4
  python3 -I - "$json" "${json%.json}.err" "$rss" "$sock" "$bin" build "$CORPUS" --db "$db" --json --progress never ${MANIFEST_FLAG:+"$MANIFEST_FLAG"} "$@" <<'PY'
import os, resource, subprocess, sys
out_path, err_path, rss_path, sock = sys.argv[1:5]
cmd = sys.argv[5:]
env = os.environ.copy()
if sock:
    env["DEVMAP_IPC_PATH"] = sock
with open(out_path, "wb") as fout, open(err_path, "wb") as ferr:
    proc = subprocess.run(cmd, stdout=fout, stderr=ferr, env=env)
maxrss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
if sys.platform == "darwin":
    maxrss //= 1024
with open(rss_path, "w") as rss_f:
    rss_f.write(str(maxrss))
sys.exit(proc.returncode)
PY
}

FAILURES=()
step() {
  # $1 arm $2 rep $3 kind $4 binary $5 db $6 ipc_sock $7 daemon_pid $8.. extra flags
  # One build, then its runs.tsv row. A build that exits non-zero, or whose
  # result `row` cannot read, contributes no row and is recorded for the report
  # at the end: a missing row must never look like a build that was not run.
  local arm=$1 rep=$2 kind=$3 bin=$4 db=$5 sock=$6 dpid=$7 json rss_file daemon_rss rc
  shift 7
  json="$OUT/$arm-$rep-$kind.json"
  rss_file="${json%.json}.rss"
  build "$bin" "$db" "$json" "$sock" "$@"
  rc=$?
  if ((rc != 0)); then
    FAILURES+=("arm $arm rep $rep kind $kind: build exit $rc, stderr in ${json%.json}.err")
    echo "FAILED: ${FAILURES[${#FAILURES[@]} - 1]}" >&2
    return 0
  fi
  daemon_rss=""
  if [ -n "$dpid" ]; then
    daemon_rss=$(sample_peak_rss_mib "$dpid")
  fi
  if ! row "$arm" "$rep" "$kind" "$json" "$db" "$rss_file" "$daemon_rss"; then
    FAILURES+=("arm $arm rep $rep kind $kind: build exit 0 but its result $json could not be read, stderr in ${json%.json}.err")
    echo "FAILED: ${FAILURES[${#FAILURES[@]} - 1]}" >&2
  fi
  return 0
}

ARMS=("$@")
N=${#ARMS[@]}
for ((rep = 1; rep <= REPS; rep++)); do
  for ((k = 0; k < N; k++)); do
    spec=${ARMS[$(((k + rep) % N))]}
    raw_arm=${spec%%=*}
    bin=${spec#*=}
    warm_mode=0
    arm="$raw_arm"
    if [[ "$raw_arm" == warm:* ]]; then
      warm_mode=1
      arm="${raw_arm#warm:}"
    elif [ "${AB_WARM_DAEMON:-0}" = 1 ]; then
      warm_mode=1
    fi
    db="$OUT/$arm-$rep.sqlite"
    sock=""
    dpid=""
    rm -f "$db" "$db"-wal "$db"-shm "$db".writer.lock "$(dirname "$db")/resolver-snapshot.bin.zst" "$(dirname "$db")/resolver-state.sqlite" "$(dirname "$db")/resolver-state.sqlite-wal" "$(dirname "$db")/resolver-state.sqlite-shm" "$(dirname "$db")/resolver-state.sqlite-journal"
    rm -rf "$CORPUS/.devmap/resolution-delta-"* "$CORPUS/.devcouncil/resolution-delta-"*
    if ((warm_mode == 1)); then
      sock="$OUT/$arm-$rep.sock"
      dlog="$OUT/$arm-$rep-daemon.err"
      rm -f "$sock"
      "$bin" serve "$CORPUS" --db "$db" --socket "$sock" --allow-ipc-build > /dev/null 2> "$dlog" &
      dpid=$!
      waited=0
      while [ ! -S "$sock" ] && [ ! -e "$sock" ] && ((waited < 300)); do
        if ! kill -0 "$dpid" 2>/dev/null; then
          break
        fi
        sleep 0.05
        waited=$((waited + 1))
      done
      if [ ! -e "$sock" ]; then
        FAILURES+=("arm $arm rep $rep kind daemon: socket $sock did not appear, stderr in $dlog")
        echo "FAILED: ${FAILURES[${#FAILURES[@]} - 1]}" >&2
        kill -TERM "$dpid" 2>/dev/null || true
        wait "$dpid" 2>/dev/null || true
        rm -f "$sock" "$db" "$db"-wal "$db"-shm "$db".writer.lock
        continue
      fi
    fi
    step "$arm" "$rep" cold "$bin" "$db" "$sock" "$dpid" --full
    printf '\n// ab edit %s\n' "$rep" >> "$CORPUS/$EDIT1"
    step "$arm" "$rep" inc1 "$bin" "$db" "$sock" "$dpid"
    printf '\n// ab edit %s\n' "$rep" >> "$CORPUS/$EDIT2"
    step "$arm" "$rep" inc2 "$bin" "$db" "$sock" "$dpid"
    if [ -n "$dpid" ]; then
      kill -TERM "$dpid" 2>/dev/null || true
      wait "$dpid" 2>/dev/null || true
      rm -f "$sock"
    fi
    (cd "$CORPUS" && git checkout -q -- "$EDIT1" "$EDIT2")
    rm -f "$db" "$db"-wal "$db"-shm "$db".writer.lock "$(dirname "$db")/resolver-snapshot.bin.zst" "$(dirname "$db")/resolver-state.sqlite" "$(dirname "$db")/resolver-state.sqlite-wal" "$(dirname "$db")/resolver-state.sqlite-shm" "$(dirname "$db")/resolver-state.sqlite-journal"
    rm -rf "$CORPUS/.devmap/resolution-delta-"* "$CORPUS/.devcouncil/resolution-delta-"*
  done
done

python3 -I - "$TSV" "${ARMS[@]}" > "$OUT/summary.txt" <<'PY'
import csv, statistics, sys
tsv_path = sys.argv[1]
arm_specs = sys.argv[2:]
arm_meta = {}
for spec in arm_specs:
    raw_arm, _, bin_path = spec.partition("=")
    mode = "warm" if raw_arm.startswith("warm:") else "cold"
    label = raw_arm[5:] if raw_arm.startswith("warm:") else raw_arm
    arm_meta[label] = (mode, bin_path)

rows = list(csv.DictReader(open(tsv_path), delimiter="\t"))
cols = ["total", "extract", "resolver_index", "resolve", "analyze", "persist", "write", "prune_gen", "vacuum", "artifacts", "art_status", "art_freshness", "art_load", "art_render", "art_write", "art_stamp", "peak_rss_kib", "peak_rss_mib", "db_bytes", "db_main_bytes", "db_wal_bytes", "sidecar_bytes", "daemon_peak_rss_mib"]
groups = {}
for r in rows:
    groups.setdefault((r["kind"], r["arm"]), []).append(r)
print("kind\tarm\tn\t" + "\t".join(c + "(min/med/max)" for c in cols) + "\ttotal_spread\tsymbols/edges/unresolved")
medians = {}
for (kind, arm), rs in sorted(groups.items()):
    cells = []
    spread_cell = "-"
    for c in cols:
        v = [float(r[c]) for r in rs if r.get(c)]
        if not v:
            cells.append("-")
        elif c in ("db_bytes", "db_main_bytes", "db_wal_bytes", "sidecar_bytes"):
            cells.append("%.1f/%.1f/%.1f MB" % (min(v) / 1e6, statistics.median(v) / 1e6, max(v) / 1e6))
        elif c == "peak_rss_kib":
            cells.append("%.1f/%.1f/%.1f MiB" % (min(v) / 1024.0, statistics.median(v) / 1024.0, max(v) / 1024.0))
        elif c in ("peak_rss_mib", "daemon_peak_rss_mib"):
            cells.append("%.1f/%.1f/%.1f MiB" % (min(v), statistics.median(v), max(v)))
        else:
            med = statistics.median(v)
            cells.append("%.3f/%.3f/%.3f" % (min(v), med, max(v)))
            if c == "total":
                medians[(kind, arm)] = med
                sp = max(v) - min(v)
                pct = (sp / med * 100.0) if med > 0 else 0.0
                spread_cell = "%.3fs (%.1f%%)" % (sp, pct)
    counts = sorted({(r["symbols"], r["edges"], r["unresolved"]) for r in rs})
    print("%s\t%s\t%d\t%s\t%s\t%s" % (kind, arm, len(rs), "\t".join(cells), spread_cell, counts))

arms_in_order = []
for spec in arm_specs:
    raw_arm = spec.partition("=")[0]
    label = raw_arm[5:] if raw_arm.startswith("warm:") else raw_arm
    if label not in arms_in_order:
        arms_in_order.append(label)

if len(arms_in_order) >= 2:
    print()
    print("comparisons:")
    for kind in ("cold", "inc1", "inc2"):
        a0, a1 = arms_in_order[0], arms_in_order[1]
        if (kind, a0) in medians and (kind, a1) in medians:
            m0, m1 = medians[(kind, a0)], medians[(kind, a1)]
            delta = m1 - m0
            pct = (delta / m0 * 100.0) if m0 > 0 else 0.0
            speedup = (m0 / m1) if m1 > 0 else 0.0
            same_arm = arm_meta.get(a0) == arm_meta.get(a1)
            tag = "A/A noise floor" if same_arm else "A/B delta"
            print("  %s (%s): %s=%.3fs vs %s=%.3fs -> delta=%+.3fs (%+.1f%%, %.2fx)" % (
                kind, tag, a0, m0, a1, m1, delta, pct, speedup
            ))
PY
cat "$OUT/summary.txt"

if ((${#FAILURES[@]} > 0)); then
  echo >&2
  echo "${#FAILURES[@]} build(s) failed; their rows are missing from runs.tsv and summary.txt covers only the builds that succeeded:" >&2
  printf '  %s\n' "${FAILURES[@]}" >&2
  exit 1
fi
