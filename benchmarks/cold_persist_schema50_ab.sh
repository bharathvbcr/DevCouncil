#!/bin/bash
# Benchmark configuration for Schema 50 + parallel precomputed intel + cold-persist fast paths.
#
# Wraps `benchmarks/devmap_build_ab.sh` with paired baseline vs. candidate arms and
# prints a focused breakdown of:
#   - `persist:write` total and sub-phases (`unresolved`, `history`, `edges`, `other`)
#   - `analyze:intel` (Rayon precomputation ahead of the SQLite write lock)
#   - total cold build time, peak RSS (MiB), and steady DB + sidecar size (MiB)
#   - `inc1` and `inc2` total and `persist:write` (non-regression check)
#
# Usage:
#   benchmarks/cold_persist_schema50_ab.sh <out_dir> <corpus_dir> <reps> <base_bin> <cand_bin>
#
# Example (GitPulse corpus, 5 reps):
#   benchmarks/cold_persist_schema50_ab.sh /tmp/schema50-ab /path/to/GitPulse 5 \
#       /path/to/devmap-base /path/to/devmap-schema50
set -euo pipefail

if [ "$#" -lt 5 ]; then
    echo "Usage: $0 <out_dir> <corpus_dir> <reps> <base_bin> <cand_bin>" >&2
    exit 2
fi

OUT=$1
CORPUS=$2
REPS=$3
BASE_BIN=$4
CAND_BIN=$5

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

bash "$SCRIPT_DIR/devmap_build_ab.sh" "$OUT" "$CORPUS" "$REPS" \
    "base=$BASE_BIN" \
    "cand=$CAND_BIN"

python3 -I - "$OUT" "$REPS" <<'PY'
import glob, json, os, statistics, sys

out_dir = sys.argv[1]
reps = int(sys.argv[2])

def find_stage(stages, name):
    for s in stages:
        if s.get("stage") == name:
            return s
        hit = find_stage(s.get("sub", []), name)
        if hit is not None:
            return hit
    return None

def stage_sec(data, name):
    s = find_stage(data["timings"]["stages"], name)
    return float(s["seconds"]) if s is not None else 0.0

def persist_sub(data, label):
    pw = find_stage(data["timings"]["stages"], "persist:write")
    if pw is None:
        return 0.0
    for s in pw.get("sub", []):
        if s.get("stage") == label:
            return float(s["seconds"])
    return 0.0

def parse_runs_tsv(path):
    rows = {}
    with open(path) as f:
        header = f.readline().rstrip("\n").split("\t")
        for line in f:
            parts = line.rstrip("\n").split("\t")
            row = dict(zip(header, parts))
            rows[(row["arm"], int(row["rep"]), row["kind"])] = row
    return rows

tsv_rows = parse_runs_tsv(os.path.join(out_dir, "runs.tsv"))
arms = ("base", "cand")
kinds = ("cold", "inc1", "inc2")

report_lines = []
report_lines.append("=== Schema 50 + Parallel Intel + Cold Persist A/B Summary ===")
report_lines.append(f"reps={reps}  out={out_dir}")
report_lines.append("")

for kind in kinds:
    report_lines.append(f"--- {kind} ---")
    metrics_by_arm = {}
    for arm in arms:
        totals, writes, intel = [], [], []
        sub_unresolved, sub_history, sub_edges, sub_other = [], [], [], []
        rss_mibs, db_mibs, sidecar_mibs = [], [], []
        for rep in range(1, reps + 1):
            jpath = os.path.join(out_dir, f"{arm}-{rep}-{kind}.json")
            if not os.path.isfile(jpath):
                continue
            with open(jpath) as jf:
                data = json.load(jf)
            totals.append(float(data["timings"]["total_seconds"]))
            pw_s = stage_sec(data, "persist:write")
            writes.append(pw_s)
            intel.append(stage_sec(data, "analyze:intel"))
            u_s = persist_sub(data, "unresolved")
            h_s = persist_sub(data, "history")
            e_s = persist_sub(data, "edges")
            known_subs = sum(float(s["seconds"]) for s in (find_stage(data["timings"]["stages"], "persist:write") or {}).get("sub", []))
            other_s = max(0.0, pw_s - known_subs)
            sub_unresolved.append(u_s)
            sub_history.append(h_s)
            sub_edges.append(e_s)
            sub_other.append(other_s)
            row = tsv_rows.get((arm, rep, kind))
            if row:
                if row.get("peak_rss_mib"):
                    rss_mibs.append(float(row["peak_rss_mib"]))
                if row.get("db_bytes"):
                    db_mibs.append(int(row["db_bytes"]) / (1024.0 * 1024.0))
                if row.get("sidecar_bytes"):
                    sidecar_mibs.append(int(row["sidecar_bytes"]) / (1024.0 * 1024.0))
        med = lambda xs: statistics.median(xs) if xs else 0.0
        metrics_by_arm[arm] = {
            "total": med(totals),
            "persist_write": med(writes),
            "analyze_intel": med(intel),
            "unresolved": med(sub_unresolved),
            "history": med(sub_history),
            "edges": med(sub_edges),
            "other": med(sub_other),
            "peak_rss_mib": med(rss_mibs),
            "db_mib": med(db_mibs),
            "sidecar_mib": med(sidecar_mibs),
        }
        m = metrics_by_arm[arm]
        report_lines.append(
            f"  {arm:4s}  total={m['total']:.3f}s  persist:write={m['persist_write']:.3f}s "
            f"(unresolved={m['unresolved']:.3f}s history={m['history']:.3f}s edges={m['edges']:.3f}s other={m['other']:.3f}s) "
            f"analyze:intel={m['analyze_intel']:.3f}s  "
            f"rss={m['peak_rss_mib']:.1f}MiB  db={m['db_mib']:.2f}MiB  sidecar={m['sidecar_mib']:.2f}MiB"
        )
    b, c = metrics_by_arm["base"], metrics_by_arm["cand"]
    report_lines.append(
        f"  diff  total={c['total'] - b['total']:+.3f}s  "
        f"persist:write={c['persist_write'] - b['persist_write']:+.3f}s  "
        f"rss={c['peak_rss_mib'] - b['peak_rss_mib']:+.1f}MiB  "
        f"db={c['db_mib'] - b['db_mib']:+.2f}MiB  sidecar={c['sidecar_mib'] - b['sidecar_mib']:+.2f}MiB"
    )
    report_lines.append("")

text = "\n".join(report_lines) + "\n"
with open(os.path.join(out_dir, "schema50_summary.txt"), "w") as out_f:
    out_f.write(text)
sys.stdout.write(text)
PY
