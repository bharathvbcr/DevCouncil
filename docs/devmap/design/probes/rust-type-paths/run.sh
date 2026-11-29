#!/bin/sh
# Reproduces results.txt. Run from the repository root:
#   sh docs/devmap/design/probes/rust-type-paths/run.sh <scratch-dir> | tee results.txt
# Each probe is one `rustc --edition 2021` invocation (the command is echoed on
# the line before its verdict). Warnings are silenced; verdicts are:
#   exit=0 run=[<stdout of the compiled probe>]
#   exit=1 errors=<n> codes=[<error codes>] first=[<first error line>]
set -u
OUT=${1:?usage: run.sh <scratch-dir>}
mkdir -p "$OUT"
D=docs/devmap/design/probes/rust-type-paths

probe() { # probe <id> <family/source.rs> [extra rustc flags...]
    id=$1
    src=$2
    shift 2
    echo "\$ rustc --edition 2021 -A warnings $* -o <scratch>/$id $D/$src"
    if rustc --edition 2021 -A warnings "$@" -o "$OUT/$id" "$D/$src" 2>"$OUT/$id.err"; then
        echo "$id exit=0 run=[$("$OUT/$id")]"
    else
        n=$(grep '^error' "$OUT/$id.err" | grep -vc aborting)
        codes=$(grep -o '^error\[E[0-9]*\]' "$OUT/$id.err" | sort | uniq -c | tr -s ' ' | tr '\n' ';')
        first=$(grep -m1 '^error' "$OUT/$id.err")
        echo "$id exit=1 errors=$n codes=[$codes] first=[$first]"
    fi
}

rustc --version
echo "-- R-use-scope"
probe us1 use-scope/us1.rs
probe us1n use-scope/us1n.rs
probe us2 use-scope/us2.rs
probe us3 use-scope/us3.rs
probe us4 use-scope/us4.rs
probe us5 use-scope/us5.rs
probe us6 use-scope/us6.rs
probe us7 use-scope/us7.rs
probe us8 use-scope/us8.rs
probe us9 use-scope/us9.rs
probe us10 use-scope/us10.rs
echo "-- R-cfg"
probe cf1-a cfg/cf1.rs --cfg arm_a
probe cf1-b cfg/cf1.rs --cfg arm_b
probe cf1-none cfg/cf1.rs
probe cf1-both cfg/cf1.rs --cfg arm_a --cfg arm_b
probe cf2-off cfg/cf2.rs
probe cf2-on cfg/cf2.rs --cfg arm_b
probe cf3-off cfg/cf3.rs
probe cf3-on cfg/cf3.rs --cfg arm_b
probe cf4-a cfg/cf4.rs --cfg arm_a
probe cf4-b cfg/cf4.rs --cfg arm_b
probe cf4-both cfg/cf4.rs --cfg arm_a --cfg arm_b
probe cf5-host cfg/cf5.rs
echo "-- R-inherent"
probe ih1 inherent/ih1.rs
probe ih2 inherent/ih2.rs
probe ih3 inherent/ih3.rs
probe ih4 inherent/ih4.rs
probe ih5 inherent/ih5.rs
probe ih5n inherent/ih5n.rs
probe ih6 inherent/ih6.rs
probe ih6n inherent/ih6n.rs
probe ih7 inherent/ih7.rs
probe ih8 inherent/ih8.rs
probe ih9-a inherent/ih9.rs --cfg arm_a
probe ih9-b inherent/ih9.rs --cfg arm_b
probe ih9-both inherent/ih9.rs --cfg arm_a --cfg arm_b
echo "-- R-inline"
probe il1 inline/il1.rs
probe il2 inline/il2.rs
probe il3 inline/il3.rs
probe il4 inline/il4.rs
