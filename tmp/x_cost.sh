#!/usr/bin/env bash
# What one keepalive request costs the server: CPU, context switches, and -- with STRACE=1 --
# syscalls. The numbers behind docs/11's static keepalive cell and TODO.md 6.15.
#   CASE=orbweb2 bash tmp/x_cost.sh          # also: orbweb4, nginx2, ret, tiny
#   CASE=nginx2 STRACE=1 bash tmp/x_cost.sh  # add the per-request syscall table
# `XAA` carries extra `ab` arguments (one per line) for the header-count variant.
# Requests are counted exactly (a whole number of `ab` runs), so every column is per request.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=${BIN:-/target-linux/release/orbweb}
RUN=${RUN:-/work/bench}
CASE=${CASE:-orbweb2}
C=50
RUNS=4
N=50000
XAA=${XAA:-} # extra `ab` arguments, one per line (`-H` and its value on separate lines)

case "$CASE" in
  orbweb2) CFG=$RUN/orbweb.yaml; PORT=18381 ;;
  orbweb4) CFG=/tmp/x-cost-orbweb4.yaml; PORT=18381 ;;
  nginx2) CFG=/tmp/x-cost-nginx2.conf; PORT=18380 ;;
  ret|tiny) CFG=/tmp/x-cost-$CASE.yaml; PORT=18388 ;;
  *) echo 'CASE=orbweb2|orbweb4|nginx2|ret|tiny'; exit 2 ;;
esac

# Everything but the plain two cases is cut from the bench fixture, so a clean checkout measures the
# same thing this did.
case "$CASE" in
  orbweb4)
    sed 's/^  threads: 2$/  threads: 4/' "$RUN/orbweb.yaml" > "$CFG"
    ;;
  nginx2)
    # `user root` so `STRACE=1` can seize the workers: nginx runs them as nobody, and a container
    # without CAP_SYS_PTRACE cannot attach to another uid's process.
    sed 's/^error_log /user root;\nerror_log /' "$RUN/nginx.conf" > "$CFG"
    ;;
  ret|tiny)
    # Same listeners plus one that answers from the configuration: no disk, no body allocation.
    # 4688 bytes is the bench file's size; 3 bytes is a response of headers plus one packet.
    python3 - "$RUN/orbweb.yaml" "$CFG" "$CASE" <<'PY'
import sys
src, dst, case = sys.argv[1:4]
body = "orbweb-vs-nginx\n" * 293 if case == "ret" else "ok"
text = open(src).read()
text = text.replace("  - id: cached\n    addr: 127.0.0.1:18387\n",
                    "  - id: cached\n    addr: 127.0.0.1:18387\n  - id: ret\n    addr: 127.0.0.1:18388\n", 1)
site = ("  - name: ret\n    default_site: true\n    listen: [ret]\n    locations:\n"
        "      - path: /\n        return:\n          status: 200\n          body: " + repr(body) + "\n")
i = text.index("upstreams:")
open(dst, "w").write(text[:i] + site + text[i:])
PY
    ;;
esac

ROOTS=()
# Sum over the process this script started and its descendants -- not over `pgrep -x` by name, which
# also counts a previous case's process while it is dying, and then the second snapshot is smaller
# than the first.
tree() {
  local p=$1 c
  [ -d "/proc/$p" ] || return 0
  printf '%s\n' "$p"
  for c in $(pgrep -P "$p" 2>/dev/null); do tree "$c"; done
}
pids() {
  local r
  for r in "${ROOTS[@]}"; do tree "$r"; done
}
# utime+stime ticks and both context-switch counters, summed over every thread of the tree. The
# switches live in `status`, not in `stat`; the ticks are fields 14 and 15 of `stat`, which become
# 12 and 13 once the parenthesised command name is cut off the front.
snap() {
  local p t
  for p in $(pids); do
    for t in /proc/$p/task/*; do
      [ -r "$t/stat" ] || continue
      { sed 's/.*) //' "$t/stat" | awk '{print "t", $12 + $13}'
        grep -E '^(voluntary|nonvoluntary)_ctxt_switches' "$t/status" 2>/dev/null |
          awk '{print "c", $2}'
      }
    done
  done | awk '{ if ($1 == "t") a += $2; else b += $2 } END {printf "%d %d\n", a, b}'
}

case "$CASE" in
  nginx2)
    nginx -c "$CFG" >/dev/null 2>&1
    sleep 1
    ROOTS=("$(cat "$RUN/nginx.pid")")
    ;;
  *)
    "$BIN" run -c "$CFG" > "/tmp/x-cost-$CASE.log" 2>&1 &
    ROOTS=("$!")
    sleep 2
    ;;
esac
for _ in $(seq 40); do
  curl -sS -m 2 -o /dev/null "http://127.0.0.1:$PORT/bench.html" 2>/dev/null && break
  sleep 0.25
done
# Warm the tables and the caches, then measure.
ab -n "$N" -c "$C" -k -q "http://127.0.0.1:$PORT/" > /dev/null 2>&1

req=$((N * RUNS))
TRACE_OK=1
# `strace -f -p PID` follows threads created after the attach; the threads serving the requests were
# created at start-up, so every existing thread has to be named. Seizing them needs CAP_SYS_PTRACE,
# which a plain `docker run` does not grant: then strace exits at once and the table is skipped.
if [ -n "${STRACE:-}" ]; then
  TIDS=""
  for p in $(pids); do
    for t in /proc/$p/task/*; do TIDS="$TIDS -p ${t##*/}"; done
  done
  strace -f -c $TIDS -o "/tmp/x-cost-$CASE.strace" > "/tmp/x-cost-$CASE-strace.log" 2>&1 &
  S=$!
  sleep 1
  if ! kill -0 "$S" 2>/dev/null; then
    TRACE_OK=0
    echo "--- $CASE:strace 挂不上(容器缺 CAP_SYS_PTRACE,重起容器时加 --cap-add SYS_PTRACE 才能数系统调用)---"
  fi
fi

before=$(snap)
t0=$(date +%s.%N)
for _ in $(seq "$RUNS"); do
  # One argument per line: an `-H` value contains a space, and word splitting would cut it in two.
  mapfile -t XA <<< "$XAA"
  ARGS=()
  for a in "${XA[@]}"; do [ -n "$a" ] && ARGS+=("$a"); done
  ab -n "$N" -c "$C" -k -q "${ARGS[@]}" "http://127.0.0.1:$PORT/" >> "/tmp/x-cost-$CASE-ab.log" 2>&1
done
t1=$(date +%s.%N)
after=$(snap)

if [ "$TRACE_OK" = 1 ] && [ -n "${STRACE:-}" ]; then
  kill -INT "$S" 2>/dev/null
  wait "$S" 2>/dev/null
  echo "--- $CASE:每请求的系统调用(共 $req 次请求;ptrace 期间吞吐不算数)---"
  awk -v n="$req" 'NR > 2 && $NF ~ /^[a-z_]+$/ && $(NF-1) !~ /total/ {
      calls = $(NF-1) + 0
      if (calls > 0) printf "  %-16s %6.2f 次/请求\n", $NF, calls / n
    }' "/tmp/x-cost-$CASE.strace" | head -12
fi
python3 - "$CASE" "$req" "$before" "$after" "$t0" "$t1" <<PY
import sys
case, req, before, after, t0, t1 = sys.argv[1:7]
req = int(req)
b, a = [int(x) for x in before.split()], [int(x) for x in after.split()]
wall = float(t1) - float(t0)
us = (a[0] - b[0]) * 10000 / req               # 100 Hz ticks -> us per request
sw = (a[1] - b[1]) / req
rps = req / wall
print("%-8s rps %7.0f  cpu %6.2f us/req  占用 %5.2f 核  上下文切换 %5.2f 次/req"
      % (case, rps, us, us * rps / 1e6, sw))
PY

case "$CASE" in
  nginx2) nginx -c "$CFG" -s quit >/dev/null 2>&1 ;;
  *) pkill -TERM -x orbweb ;;
esac
rm -f "/tmp/x-cost-$CASE-ab.log"
true
