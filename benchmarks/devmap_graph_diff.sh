#!/bin/zsh
# devmap_graph_diff.sh [--fail-on-disappeared] <dump dir A> <dump dir B>
# Paths whose node / edge / unresolved / dead rows differ between two harness runs,
# with the added (+) and removed (-) row counts per path and dump, plus the
# disappeared-row ledger gate (§10.2 rule 3: any base unresolved site that has
# neither an edge nor a ledger row on branch).
set -u
FAIL_ON_DISAPPEARED=0
if [ "${1:-}" = "--fail-on-disappeared" ]; then
  FAIL_ON_DISAPPEARED=1
  shift
fi
A=$1
B=$2
for kind in nodes edges unresolved dead; do
  if [ ! -f "$A/$kind.tsv" ] || [ ! -f "$B/$kind.tsv" ]; then
    continue
  fi
  echo "== $kind: $(wc -l < "$A/$kind.tsv" | tr -d ' ') -> $(wc -l < "$B/$kind.tsv" | tr -d ' ') rows; sha A $(shasum -a 256 < "$A/$kind.tsv" | cut -c1-12) B $(shasum -a 256 < "$B/$kind.tsv" | cut -c1-12)"
  LC_ALL=C diff <(LC_ALL=C sort "$A/$kind.tsv") <(LC_ALL=C sort "$B/$kind.tsv") \
    | LC_ALL=C awk -F'\t' '/^< /{sub(/^< /,"",$1); r[$1]=r[$1]; m[$1]++} /^> /{sub(/^> /,"",$1); p[$1]++; r[$1]=r[$1]} END{for(k in r) printf "%s\t+%d\t-%d\n", k, p[k]+0, m[k]+0}' \
    | LC_ALL=C sort
done

# Disappeared-row ledger gate (§10.2 rule 3):
# Every (source_file, source_symbol, callee_name) present in base unresolved.tsv
# must either remain in branch unresolved.tsv OR have a matching non-Contains
# edge in branch edges.tsv. Reports both:
#   - exact (file, source_symbol, callee) missing count (informational when
#     accounted for by a same-file renamed symbol such as main@offset,
#     ObjC +/-, C++ ns., or C->C++ header re-parse), and
#   - true disappeared sites: neither exact (file, source_symbol, callee) nor
#     same-file (file, callee) with a matching symbol appears in branch
#     unresolved.tsv or non-Contains edges.tsv.
EXACT_DISAPPEARED_COUNT=0
RENAMED_ACCOUNTED_COUNT=0
TRUE_DISAPPEARED_COUNT=0
if [ -f "$A/unresolved.tsv" ] && [ -f "$B/unresolved.tsv" ] && [ -f "$B/edges.tsv" ]; then
  DISAPPEARED_OUT=$(LC_ALL=C awk -F'\t' -v f_unres="$B/unresolved.tsv" -v f_edges="$B/edges.tsv" '
    function bare_tail(sym,    s, n, a) {
      s = sym
      sub(/\([^)]*\)$/, "", s)
      sub(/@[0-9]+$/, "", s)
      n = split(s, a, "::")
      s = a[n]
      n = split(s, a, ".")
      s = a[n]
      sub(/^[+-]/, "", s)
      return s
    }
    FILENAME == f_unres {
      # B/unresolved.tsv: col1=source_file, col2=source_symbol, col3=callee_name
      seen_b_unres[$1 "\t" $2 "\t" $3] = 1
      if ($2 != "") {
        seen_b_unres_file[$1 "\t" $3] = 1
      }
      next
    }
    FILENAME == f_edges {
      # B/edges.tsv: col1=source_file, col2=source_symbol, col4=target_symbol, col5=edge_kind
      if ($5 == "Contains") {
        next
      }
      tail = bare_tail($4)
      seen_b_edge[$1 "\t" $2 "\t" tail] = 1
      seen_b_edge[$1 "\t" $2 "\t" $4] = 1
      if ($2 != "") {
        seen_b_edge_file[$1 "\t" tail] = 1
        seen_b_edge_file[$1 "\t" $4] = 1
      }
      next
    }
    {
      # A/unresolved.tsv: col1=source_file, col2=source_symbol, col3=callee_name
      key = $1 "\t" $2 "\t" $3
      fkey = $1 "\t" $3
      if (!(key in seen_b_unres) && !(key in seen_b_edge)) {
        exact_missing[key]++
        if ((fkey in seen_b_unres_file) || (fkey in seen_b_edge_file)) {
          renamed_accounted[key]++
        } else {
          true_missing[key]++
        }
      }
    }
    END {
      exact_n = 0
      for (k in exact_missing) exact_n++
      renamed_n = 0
      for (k in renamed_accounted) renamed_n++
      true_n = 0
      for (k in true_missing) true_n++
      printf "SUMMARY\t%d\t%d\t%d\n", exact_n, renamed_n, true_n
      for (k in true_missing) {
        printf "TRUE\t%s\t%d\n", k, true_missing[k]
      }
    }
  ' "$B/unresolved.tsv" "$B/edges.tsv" "$A/unresolved.tsv")

  SUMMARY_LINE=$(printf '%s\n' "$DISAPPEARED_OUT" | LC_ALL=C awk -F'\t' '$1 == "SUMMARY" { print $2, $3, $4; exit }')
  if [ -n "$SUMMARY_LINE" ]; then
    read -r EXACT_DISAPPEARED_COUNT RENAMED_ACCOUNTED_COUNT TRUE_DISAPPEARED_COUNT <<EOF
$SUMMARY_LINE
EOF
  fi
  TRUE_DISAPPEARED_ROWS=$(printf '%s\n' "$DISAPPEARED_OUT" | LC_ALL=C awk -F'\t' '$1 == "TRUE" { sub(/^TRUE\t/, ""); print }' | LC_ALL=C sort)

  echo "== disappeared_unresolved_exact: $EXACT_DISAPPEARED_COUNT sites (exact (file, source_symbol, callee) missing in B; $RENAMED_ACCOUNTED_COUNT accounted for by same-file renamed symbol)"
  echo "== disappeared_unresolved: $TRUE_DISAPPEARED_COUNT sites (true disappeared: had ledger row in A, neither exact nor same-file edge/ledger row in B)"
  if [ -n "$TRUE_DISAPPEARED_ROWS" ]; then
    printf '%s\n' "$TRUE_DISAPPEARED_ROWS"
  fi
  if [ "$FAIL_ON_DISAPPEARED" -eq 1 ] && [ "$TRUE_DISAPPEARED_COUNT" -gt 0 ]; then
    exit 2
  fi
fi
