#!/bin/bash
# Failure accounting of devmap_build_ab.sh.
#
#   test_devmap_build_ab.sh
#
# Runs the harness over a throwaway git corpus with two stub "binaries":
#   ok    prints a minimal valid `build --json` result and exits 0;
#   bad   does the same except that its cold build (`--full`) exits 1.
# A build that exits non-zero used to vanish from runs.tsv and leave the exit
# status 0, so a benchmark with a broken arm summarised the rows that survived
# as if nothing had happened. This asserts that the harness now
#   - exits non-zero,
#   - names the failed build (arm, rep, kind, exit code, .err path),
#   - still writes runs.tsv rows and summary.txt for the builds that succeeded,
#   - and exits 0 when no build failed.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
HARNESS="$HERE/devmap_build_ab.sh"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/devmap-build-ab-test.XXXXXX") || exit 2
trap 'rm -rf "$WORK"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

CORPUS="$WORK/corpus"
mkdir -p "$CORPUS"
(
  cd "$CORPUS" || exit 1
  git init -q . &&
    printf 'export const a = 1;\n' > a.ts &&
    printf 'fn main() {}\n' > b.rs &&
    git add a.ts b.rs &&
    git -c user.name=t -c user.email=t@example.com commit -q -m corpus
) || fail "could not create the corpus"

cat > "$WORK/stub-ok" <<'STUB'
#!/bin/bash
db=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--db" ]; then db=$2; shift 2; continue; fi
  shift
done
if [ -n "$db" ]; then
  printf 'maindb' > "$db"
  printf 'waldata' > "${db}-wal"
fi
echo '{"timings":{"total_seconds":0.5,"stages":[{"stage":"resolving","seconds":0.2,"sub":[{"stage":"resolver:index","seconds":0.05,"sub":[]}]},{"stage":"persisting","seconds":0.2,"sub":[{"stage":"persist:write","seconds":0.18,"sub":[{"stage":"edges","seconds":0.04,"sub":[]},{"stage":"unresolved","seconds":0.05,"sub":[]},{"stage":"history","seconds":0.03,"sub":[]},{"stage":"other","seconds":0.06,"sub":[]}]}]}]},"symbols":3,"edges":2,"unresolved_calls":1}'
STUB
cat > "$WORK/stub-bad" <<'STUB'
#!/bin/bash
for a in "$@"; do
  if [ "$a" = "--full" ]; then
    echo "stub: refusing the cold build" >&2
    exit 1
  fi
done
echo '{"timings":{"total_seconds":0.5,"stages":[]},"symbols":3,"edges":2,"unresolved_calls":1}'
STUB
chmod +x "$WORK/stub-ok" "$WORK/stub-bad"

# One failing build among six: the harness must say so and exit non-zero.
bash "$HARNESS" "$WORK/out" "$CORPUS" 1 "ok=$WORK/stub-ok" "bad=$WORK/stub-bad" > "$WORK/stdout" 2> "$WORK/stderr"
rc=$?
[ "$rc" -ne 0 ] || fail "exit status was 0 with a failed build"
cat "$WORK/stdout" "$WORK/stderr" > "$WORK/all"
grep -Eq 'bad.*rep 1.*cold.*exit 1.*bad-1-cold\.err' "$WORK/all" ||
  fail "the failed build was not named (arm, rep, kind, exit code, .err path); output was: $(cat "$WORK/all")"
grep -Eq '1 build\(s\) failed' "$WORK/all" || fail "no failure count in the output"

[ -s "$WORK/out/summary.txt" ] || fail "summary.txt was not written"
rows=$(($(wc -l < "$WORK/out/runs.tsv") - 1))
[ "$rows" -eq 5 ] || fail "expected 5 runs.tsv rows (6 builds, 1 failed), got $rows"
if awk -F'\t' '$1 == "bad" && $3 == "cold"' "$WORK/out/runs.tsv" | grep -q .; then
  fail "the failed build left a row in runs.tsv"
fi

# Nothing failing: exit 0 and no failure report.
bash "$HARNESS" "$WORK/out-ok" "$CORPUS" 1 "ok=$WORK/stub-ok" "ok2=$WORK/stub-ok" > "$WORK/stdout2" 2> "$WORK/stderr2"
rc=$?
[ "$rc" -eq 0 ] || fail "exit status was $rc with no failed build"
if grep -q 'failed' "$WORK/stdout2" "$WORK/stderr2"; then
  fail "a failure was reported with no failed build"
fi

# Verify resolver_index, peak_rss_kib, db_main_bytes, and db_wal_bytes are recorded.
python3 -I - "$WORK/out-ok/runs.tsv" "$WORK/out-ok/summary.txt" <<'PY' || fail "new benchmark columns missing or malformed"
import csv, sys
rows = list(csv.DictReader(open(sys.argv[1]), delimiter="\t"))
assert len(rows) == 6, f"expected 6 rows, got {len(rows)}"
for r in rows:
    assert r["resolver_index"] == "0.0500", f"bad resolver_index: {r['resolver_index']}"
    assert r["write_edges"] == "0.0400", f"bad write_edges: {r['write_edges']}"
    assert r["write_unresolved"] == "0.0500", f"bad write_unresolved: {r['write_unresolved']}"
    assert r["write_history"] == "0.0300", f"bad write_history: {r['write_history']}"
    assert r["write_other"] == "0.0600", f"bad write_other: {r['write_other']}"
    assert int(r["peak_rss_kib"]) > 0, f"bad peak_rss_kib: {r['peak_rss_kib']}"
    assert int(r["db_main_bytes"]) == 6, f"bad db_main_bytes: {r['db_main_bytes']}"
    assert int(r["db_wal_bytes"]) == 7, f"bad db_wal_bytes: {r['db_wal_bytes']}"
    assert int(r["db_bytes"]) == 13, f"bad db_bytes: {r['db_bytes']}"
summary = open(sys.argv[2]).read()
for col in ("resolver_index(min/med/max)", "write_edges(min/med/max)", "write_unresolved(min/med/max)", "write_history(min/med/max)", "write_other(min/med/max)", "peak_rss_kib(min/med/max)", "db_main_bytes(min/med/max)", "db_wal_bytes(min/med/max)"):
    assert col in summary, f"missing {col} in summary.txt"
PY

# Warm-daemon arm: starts `serve --socket <path>`, passes DEVMAP_IPC_PATH to
# builds, records daemon_peak_rss_mib, and stops the daemon after inc2.
cat > "$WORK/stub-warm" <<'STUB'
#!/bin/bash
if [ "$1" = "serve" ]; then
  sock=""
  allow_ipc_build=0
  shift
  while [ $# -gt 0 ]; do
    if [ "$1" = "--socket" ]; then
      sock="$2"
      shift 2
    elif [ "$1" = "--allow-ipc-build" ]; then
      allow_ipc_build=1
      shift
    else
      shift
    fi
  done
  if [ "$allow_ipc_build" -ne 1 ]; then
    echo "stub-warm: missing --allow-ipc-build on serve" >&2
    exit 1
  fi
  touch "$sock"
  trap 'rm -f "$sock"; exit 0' TERM INT
  while true; do sleep 0.1; done
fi
if [ -z "${DEVMAP_IPC_PATH:-}" ] || [ ! -e "$DEVMAP_IPC_PATH" ]; then
  echo "stub-warm: missing DEVMAP_IPC_PATH" >&2
  exit 1
fi
echo '{"timings":{"total_seconds":0.2,"stages":[]},"symbols":3,"edges":2,"unresolved_calls":1}'
STUB
chmod +x "$WORK/stub-warm"

bash "$HARNESS" "$WORK/out-warm" "$CORPUS" 1 "cold=$WORK/stub-ok" "warm:warm=$WORK/stub-warm" > "$WORK/stdout3" 2> "$WORK/stderr3"
rc=$?
[ "$rc" -eq 0 ] || fail "warm-daemon harness exited $rc: $(cat "$WORK/stderr3")"
grep -q 'daemon_peak_rss_mib' "$WORK/out-warm/runs.tsv" || fail "daemon_peak_rss_mib column missing from runs.tsv"
grep -q 'total_spread' "$WORK/out-warm/summary.txt" || fail "total_spread column missing from summary.txt"
grep -q 'A/B delta' "$WORK/out-warm/summary.txt" || fail "A/B delta summary missing from summary.txt"

echo "PASS: devmap_build_ab.sh accounts for failed builds, resolver_index/RSS/WAL metrics, and warm-daemon arms"
