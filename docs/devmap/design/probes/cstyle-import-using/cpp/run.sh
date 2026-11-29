#!/bin/sh
# C++ lookup probes. Usage: sh run.sh > OBSERVED.txt   (Apple clang 21)
# ext/ is outside the scanned root and reachable only through -I ext; repo/ is the repository.
# The AST dump is filtered to the declarations whose qualified name contains "app".
set -u
here=$(cd "$(dirname "$0")" && pwd)
clang++ --version | head -1
for f in "$here"/cases/*.cpp; do
  n=$(basename "$f" .cpp)
  echo
  echo "=== $n"
  sed 's/^/    | /' "$f"
  echo "  \$ clang++ -std=c++17 -fsyntax-only -I ext -I repo -Xclang -ast-dump -Xclang -ast-dump-filter=app cases/$n.cpp | grep -E 'DeclRefExpr|error:'"
  clang++ -std=c++17 -fsyntax-only -I "$here/ext" -I "$here/repo" -Xclang -ast-dump -Xclang -ast-dump-filter=app "$f" 2>&1 \
    | grep -E 'DeclRefExpr|error:' \
    | sed -e "s|$here/cases/||" -e 's/0x[0-9a-f]* //g' -e 's/<[^>]*> *//' -e 's/^[|` -]*/    /'
done
