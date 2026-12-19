#!/usr/bin/env bash
# A/B store-size, dbstat, build-time, query-time, and peak-RSS benchmark for DevMap.
#
# Usage:
#   benchmarks/store_size_ab.sh <out_dir> <corpus_dir> <baseline_bin> <candidate_bin>
#
# For each arm (baseline, candidate), runs:
#   - cold: `devmap build --full` (1 generation)
#   - inc1: 1 tracked source file edited (1 -> 2 generations)
#   - inc2: 2nd tracked source file edited (2 -> 3, pruned to 2: steady state)
#   - cold-process queries on the inc2 store: status, dead, explore, impact, ask
#
# Records:
#   - <out_dir>/builds.tsv   (arm, kind, wall_s, build_s, peak_rss_kib, file_bytes, buckets_bytes, snapshots_bytes, generations_bytes, analysis_json_bytes)
#   - <out_dir>/dbstat-<arm>-<kind>.tsv (top tables by dbstat pgsize)
#   - <out_dir>/queries.tsv  (arm, query, wall_ms, peak_rss_kib, exit_code)
#   - <out_dir>/summary.txt  (human-readable comparison table)
#
# Edited files in <corpus_dir> are restored via `git checkout` after each arm.
set -euo pipefail

if [[ $# -lt 4 ]]; then
  echo "Usage: $0 <out_dir> <corpus_dir> <baseline_bin> <candidate_bin>" >&2
  exit 2
fi

OUT="$1"
CORPUS="$2"
BASELINE_BIN="$3"
CANDIDATE_BIN="$4"
MODE="${5:-both}"

mkdir -p "$OUT"

EDIT1=$(cd "$CORPUS" && git ls-files '*.ts' | head -1 || true)
if [[ -z "$EDIT1" ]]; then EDIT1=$(cd "$CORPUS" && git ls-files '*.go' | head -1 || true); fi
if [[ -z "$EDIT1" ]]; then EDIT1=$(cd "$CORPUS" && git ls-files '*.rs' | head -1 || true); fi
if [[ -z "$EDIT1" ]]; then EDIT1=$(cd "$CORPUS" && git ls-files '*.py' | head -1 || true); fi
if [[ -z "$EDIT1" ]]; then echo "no editable source file found in $CORPUS" >&2; exit 2; fi

EDIT2=$(cd "$CORPUS" && git ls-files '*.rs' | grep -v "^${EDIT1}$" | head -1 || true)
if [[ -z "$EDIT2" ]]; then EDIT2=$(cd "$CORPUS" && git ls-files '*.ts' | grep -v "^${EDIT1}$" | head -1 || true); fi
if [[ -z "$EDIT2" ]]; then EDIT2=$(cd "$CORPUS" && git ls-files '*.go' | grep -v "^${EDIT1}$" | head -1 || true); fi
if [[ -z "$EDIT2" ]]; then EDIT2=$(cd "$CORPUS" && git ls-files '*.py' | grep -v "^${EDIT1}$" | head -1 || true); fi
if [[ -z "$EDIT2" ]]; then EDIT2="$EDIT1"; fi

BUILDS_TSV="$OUT/builds.tsv"
QUERIES_TSV="$OUT/queries.tsv"
if [[ "$MODE" == "both" || ! -f "$BUILDS_TSV" ]]; then
  printf 'arm\tkind\twall_s\tbuild_s\tpeak_rss_kib\tfile_bytes\tlive_dbstat_bytes\tbuckets_bytes\tsnapshots_bytes\tgenerations_bytes\tanalysis_json_bytes\n' > "$BUILDS_TSV"
fi
if [[ "$MODE" == "both" || ! -f "$QUERIES_TSV" ]]; then
  printf 'arm\tquery\twall_ms\tpeak_rss_kib\texit_code\n' > "$QUERIES_TSV"
fi

run_timed_build() {
  local arm="$1" kind="$2" bin="$3" db="$4"
  shift 4
  local json_out="$OUT/${arm}-${kind}.json"
  local err_out="$OUT/${arm}-${kind}.err"
  local dbstat_out="$OUT/dbstat-${arm}-${kind}.tsv"

  python3 - "$arm" "$kind" "$bin" "$CORPUS" "$db" "$json_out" "$err_out" "$dbstat_out" "$BUILDS_TSV" "$@" <<'PY'
import json, os, sqlite3, subprocess, sys, time

arm, kind, bin_path, corpus, db, json_out, err_out, dbstat_out, builds_tsv = sys.argv[1:10]
extra_flags = sys.argv[10:]

cmd = [bin_path, "build", corpus, "--db", db, "--json", "--progress", "never", *extra_flags]
t0 = time.perf_counter()
with open(json_out, "wb") as fout, open(err_out, "wb") as ferr:
    p = subprocess.Popen(cmd, stdout=fout, stderr=ferr)
    _, status, rusage = os.wait4(p.pid, 0)
wall_s = time.perf_counter() - t0
rc = os.waitstatus_to_exitcode(status)
if rc != 0:
    sys.stderr.write(f"FAILED: {arm} {kind} exited {rc}, see {err_out}\n")
    sys.exit(rc)

peak_rss_kib = rusage.ru_maxrss
if sys.platform == "darwin":
    peak_rss_kib = peak_rss_kib // 1024

with open(json_out) as f:
    data = json.load(f)
build_s = data.get("timings", {}).get("total_seconds", wall_s)

file_bytes = sum(
    os.path.getsize(db + suf) for suf in ("", "-wal") if os.path.exists(db + suf)
)

conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
rows = conn.execute(
    "SELECT name, SUM(pgsize) AS bytes FROM dbstat GROUP BY name ORDER BY bytes DESC"
).fetchall()
with open(dbstat_out, "w") as f:
    f.write("table\tbytes\tmib\n")
    for name, b in rows:
        f.write(f"{name}\t{b}\t{b / (1024 * 1024):.3f}\n")

by_name = dict(rows)
live_dbstat_bytes = sum(b for _, b in rows)
buckets_bytes = by_name.get("generation_scoped_attribution_buckets", 0)
snapshots_bytes = by_name.get("generation_scoped_attribution_snapshots", 0)
generations_bytes = by_name.get("generations", 0)
analysis_json_bytes = conn.execute(
    "SELECT COALESCE(SUM(length(CAST(analysis_json AS BLOB))), 0) FROM generations"
).fetchone()[0]
conn.close()

with open(builds_tsv, "a") as f:
    f.write(
        f"{arm}\t{kind}\t{wall_s:.4f}\t{build_s:.4f}\t{peak_rss_kib}\t"
        f"{file_bytes}\t{live_dbstat_bytes}\t{buckets_bytes}\t{snapshots_bytes}\t{generations_bytes}\t{analysis_json_bytes}\n"
    )
PY
}

run_timed_queries() {
  local arm="$1" bin="$2" db="$3"
  python3 - "$arm" "$bin" "$db" "$QUERIES_TSV" "$OUT" <<'PY'
import os, sqlite3, subprocess, sys, time

arm, bin_path, db, queries_tsv, out_dir = sys.argv[1:6]

# Pick a real symbol in the store for impact/explore so both arms exercise identical paths.
conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
row = conn.execute(
    "SELECT qualified_name, name FROM generation_nodes "
    "WHERE generation_id = (SELECT MAX(id) FROM generations) "
    "AND kind IN ('function', 'method') LIMIT 1"
).fetchone()
conn.close()
sample_qname = row[0] if row else "main"
sample_name = row[1] if row else "main"

queries = [
    ("status", [bin_path, "status", "--db", db, "--json"]),
    ("dead", [bin_path, "dead", "--db", db, "--json"]),
    ("explore", [bin_path, "explore", sample_name, "--db", db, "--json"]),
    ("impact", [bin_path, "impact", sample_qname, "--db", db, "--json"]),
    ("ask", [bin_path, "ask", sample_name, "--db", db, "--json"]),
]

for qname, cmd in queries:
    t0 = time.perf_counter()
    with open(os.devnull, "wb") as devnull:
        p = subprocess.Popen(cmd, stdout=devnull, stderr=devnull)
        _, status, rusage = os.wait4(p.pid, 0)
    wall_ms = (time.perf_counter() - t0) * 1000.0
    rc = os.waitstatus_to_exitcode(status)
    peak_rss_kib = rusage.ru_maxrss
    if sys.platform == "darwin":
        peak_rss_kib = peak_rss_kib // 1024
    with open(queries_tsv, "a") as f:
        f.write(f"{arm}\t{qname}\t{wall_ms:.2f}\t{peak_rss_kib}\t{rc}\n")
PY
}

run_arm() {
  local arm="$1" bin="$2"
  local db="$OUT/${arm}.sqlite"
  rm -f "$db" "${db}-wal" "${db}-shm" "${db}.writer.lock"

  trap '(cd "$CORPUS" && git checkout -q -- "$EDIT1" "$EDIT2")' RETURN
  run_timed_build "$arm" cold "$bin" "$db" --full
  printf '\n// store_size_ab edit 1\n' >> "$CORPUS/$EDIT1"
  run_timed_build "$arm" inc1 "$bin" "$db"
  printf '\n// store_size_ab edit 2\n' >> "$CORPUS/$EDIT2"
  run_timed_build "$arm" inc2 "$bin" "$db"
  run_timed_queries "$arm" "$bin" "$db"

  (cd "$CORPUS" && git checkout -q -- "$EDIT1" "$EDIT2")
  trap - RETURN
  rm -f "$db" "${db}-wal" "${db}-shm" "${db}.writer.lock"
}

if [[ "$MODE" == "both" || "$MODE" == "baseline" ]]; then
  run_arm baseline "$BASELINE_BIN"
fi
if [[ "$MODE" == "both" || "$MODE" == "candidate" ]]; then
  run_arm candidate "$CANDIDATE_BIN"
fi

python3 - "$BUILDS_TSV" "$QUERIES_TSV" > "$OUT/summary.txt" <<'PY'
import csv, sys

builds = list(csv.DictReader(open(sys.argv[1]), delimiter="\t"))
queries = list(csv.DictReader(open(sys.argv[2]), delimiter="\t"))

by_key = {(r["arm"], r["kind"]): r for r in builds}
MIB = 1024 * 1024

print("=== Store Size & Build Summary ===")
for kind in ("cold", "inc1", "inc2"):
    b = by_key.get(("baseline", kind))
    c = by_key.get(("candidate", kind))
    if not b or not c:
        continue
    b_mib = int(b["file_bytes"]) / MIB
    c_mib = int(c["file_bytes"]) / MIB
    saved_mib = b_mib - c_mib
    pct = (saved_mib / b_mib * 100.0) if b_mib else 0.0
    b_live = int(b["live_dbstat_bytes"]) / MIB
    c_live = int(c["live_dbstat_bytes"]) / MIB
    saved_live = b_live - c_live
    b_bkt = (int(b["buckets_bytes"]) + int(b["snapshots_bytes"])) / MIB
    c_bkt = (int(c["buckets_bytes"]) + int(c["snapshots_bytes"])) / MIB
    b_ana = int(b["analysis_json_bytes"]) / MIB
    c_ana = int(c["analysis_json_bytes"]) / MIB
    print(
        f"{kind:4s} | file: {b_mib:7.2f} -> {c_mib:7.2f} MiB (saved {saved_mib:+7.2f} MiB, {pct:+5.1f}%) | "
        f"live_dbstat: {b_live:7.2f} -> {c_live:7.2f} MiB (saved {saved_live:+7.2f} MiB) | "
        f"buckets+snap: {b_bkt:6.2f} -> {c_bkt:5.2f} MiB | "
        f"analysis_json: {b_ana:5.2f} -> {c_ana:4.2f} MiB | "
        f"build_s: {float(b['build_s']):.3f} -> {float(c['build_s']):.3f}s | "
        f"rss: {int(b['peak_rss_kib'])/1024:.1f} -> {int(c['peak_rss_kib'])/1024:.1f} MiB"
    )

print("\n=== Query Latency & Peak RSS (inc2 store) ===")
q_by_key = {(r["arm"], r["query"]): r for r in queries}
for q in ("status", "dead", "explore", "impact", "ask"):
    b = q_by_key.get(("baseline", q))
    c = q_by_key.get(("candidate", q))
    if not b or not c:
        continue
    print(
        f"{q:8s} | wall: {float(b['wall_ms']):7.1f} -> {float(c['wall_ms']):7.1f} ms | "
        f"rss: {int(b['peak_rss_kib'])/1024:5.1f} -> {int(c['peak_rss_kib'])/1024:5.1f} MiB | "
        f"rc: {b['exit_code']}->{c['exit_code']}"
    )
PY

cat "$OUT/summary.txt"
