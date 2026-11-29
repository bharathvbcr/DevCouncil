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
# must either remain in branch unresolved.tsv OR have a matching edge from
# (source_file, source_symbol) in branch edges.tsv. A site that vanishes from
# both (e.g. an unbound class qualifier dropped silently) is reported here.
DISAPPEARED_COUNT=0
if [ -f "$A/unresolved.tsv" ] && [ -f "$B/unresolved.tsv" ] && [ -f "$B/edges.tsv" ]; then
  DISAPPEARED_ROWS=$(LC_ALL=C awk -F'\t' -v f_unres="$B/unresolved.tsv" -v f_edges="$B/edges.tsv" '
    function bare_tail(sym,    s, n, a) {
      s = sym
      sub(/\([^)]*\)$/, "", s)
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
      next
    }
    FILENAME == f_edges {
      # B/edges.tsv: col1=source_file, col2=source_symbol, col4=target_symbol, col5=edge_kind
      tail = bare_tail($4)
      seen_b_edge[$1 "\t" $2 "\t" tail] = 1
      seen_b_edge[$1 "\t" $2 "\t" $4] = 1
      next
    }
    {
      # A/unresolved.tsv: col1=source_file, col2=source_symbol, col3=callee_name
      key = $1 "\t" $2 "\t" $3
      if (!(key in seen_b_unres) && !(key in seen_b_edge)) {
        base_missing[key]++
      }
    }
    END {
      for (k in base_missing) {
        printf "%s\t%d\n", k, base_missing[k]
      }
    }
  ' "$B/unresolved.tsv" "$B/edges.tsv" "$A/unresolved.tsv" | LC_ALL=C sort)

  if [ -n "$DISAPPEARED_ROWS" ]; then
    DISAPPEARED_COUNT=$(printf '%s\n' "$DISAPPEARED_ROWS" | wc -l | tr -d ' ')
  fi
  echo "== disappeared_unresolved: $DISAPPEARED_COUNT sites (had ledger row in A, neither edge nor ledger row in B)"
  if [ -n "$DISAPPEARED_ROWS" ]; then
    printf '%s\n' "$DISAPPEARED_ROWS"
  fi
  if [ "$FAIL_ON_DISAPPEARED" -eq 1 ] && [ "$DISAPPEARED_COUNT" -gt 0 ]; then
    exit 2
  fi
fi
