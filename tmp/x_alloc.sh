#!/usr/bin/env bash
# Throwaway: allocation count for one build over the bench fixture's static keepalive job.
#   BIN=/target-linux/release/orbweb bash tmp/x_alloc.sh
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=${BIN:-target/release/orbweb}
RUN=${RUN:-/work/bench}
N=${N:-200000}
C=${C:-50}
LOG=${LOG:-/tmp/x-alloc.log}

MIMALLOC_SHOW_STATS=1 "$BIN" run -c "$RUN/orbweb.yaml" > "$LOG" 2>&1 &
P=$!
for _ in $(seq 40); do
  curl -sS -m 2 -o /dev/null "http://127.0.0.1:18381/bench.html" 2>/dev/null && break
  sleep 0.25
done
ab -n "$N" -c "$C" -k -q http://127.0.0.1:18381/bench.html > /tmp/x-alloc-ab.log 2>&1 || true
sed -n 's/^Requests per second:[[:space:]]*\([0-9.]*\).*/ab rps: \1/p' /tmp/x-alloc-ab.log
sed -n 's/^Failed requests:[[:space:]]*\([0-9]*\).*/ab failed: \1/p' /tmp/x-alloc-ab.log
sleep 1
kill -TERM "$P"
wait "$P" 2>/dev/null
# mimalloc aligns the stat names, so the row is `  total     :` -- a colon glued to `total` matches
# nothing and the script would print only the ab lines.
grep -iE "allocations|total[[:space:]]*:" "$LOG" | tail -4
