#!/bin/zsh
# 30-minute disk-write sample of `devmap serve` (watcher drain loop) on an
# isolated DevCouncil worktree store, with a one-file edit every 20 s.
set -u
W=${W:?set W to the worktree whose store is sampled}
OUT=${OUT:?set OUT to an output directory}
DW=${DW:?set DW to a release build of the diskwatch binary}
PROBE=$W/rust/tools/soak/src/zz_diskwatch_probe.rs
SECS=${SECS:-1800}
mkdir -p $OUT
date -u +%FT%TZ > $OUT/start.txt
uptime >> $OUT/start.txt
ls -l $W/.devcouncil/codeintel/devmap.sqlite >> $OUT/start.txt
DEVMAP_MAX_IDLE_SECS=0 devmap serve --root $W > $OUT/serve.out 2> $OUT/serve.err &
SERVE=$!
echo "serve_pid=$SERVE" >> $OUT/start.txt
sleep 5
$DW $SERVE $SECS > $OUT/diskwatch.csv 2> $OUT/diskwatch.err &
WATCH=$!
i=0
end=$(( $(date +%s) + SECS ))
while [ $(date +%s) -lt $end ]; do
  i=$((i+1))
  print -r -- "pub fn diskwatch_probe_$i() -> u32 { $i }" >> $PROBE
  sleep 20
done
wait $WATCH
echo "diskwatch_exit=$?" >> $OUT/start.txt
echo "edits=$i" >> $OUT/start.txt
kill $SERVE
wait $SERVE 2>/dev/null
rm -f $PROBE
ls -l $W/.devcouncil/codeintel/ >> $OUT/start.txt
uptime >> $OUT/start.txt
date -u +%FT%TZ >> $OUT/start.txt
