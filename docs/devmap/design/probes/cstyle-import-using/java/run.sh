#!/bin/sh
# Java lookup probes. Usage: sh run.sh > OBSERVED.txt   (javac/javap 21; scratch under $TMPDIR)
# "world" is the code the compiler sees and DevMap would split into in-repo (p/) and outside the
# scanned root (lib/, lib2/). Every case is one q/Use.java (or p/Use.java) compiled against it.
set -u
here=$(cd "$(dirname "$0")" && pwd)
out=${TMPDIR:-/tmp}/cstyle-java-probe.$$
mkdir -p "$out/world"
javac -d "$out/world" "$here"/world/lib/*.java "$here"/world/lib2/*.java "$here"/world/p/*.java || exit 1
javac -version 2>&1
for c in "$here"/cases/*; do
  n=$(basename "$c")
  f=$(find "$c" -name Use.java)
  pkg=$(basename "$(dirname "$f")")
  echo
  echo "=== $n"
  sed 's/^/    | /' "$f"
  echo "  \$ javac -cp world -d out/$n $pkg/Use.java"
  mkdir -p "$out/$n"
  if javac -cp "$out/world" -d "$out/$n" "$f" 2>"$out/$n.err"; then
    echo "  (compiles)"
    for cls in $(cd "$out/$n" && find . -name '*.class' | sed 's|^\./||; s|\.class$||; s|/|.|g' | sort); do
      echo "  \$ javap -c -p -cp out/$n '$cls' | grep -E 'invoke|new '"
      javap -c -p -cp "$out/$n:$out/world" "$cls" | grep -E 'invoke|new ' | grep -v '"<init>":()V' | grep -v makeConcat | sed 's/^ *[0-9]*: /    /'
    done
  else
    echo "  (compile error)"
    sed 's/^[^ ]*Use.java/    Use.java/; s/^/  /' "$out/$n.err" | grep -E 'error|symbol|location|ambiguous|method|constructor' | head -6
  fi
done
rm -rf "$out"
