#!/usr/bin/env bash
# What one keepalive request costs the server: CPU, context switches, and -- with STRACE=1 --
# syscalls. The numbers behind docs/11's static keepalive cell and TODO.md 6.15.
#   CASE=orbweb2 bash tmp/x_cost.sh          # also: orbweb4, nginx2, ret, tiny,
#                                           # orbweb-proxy, nginx-proxy
#   CASE=nginx2 STRACE=1 bash tmp/x_cost.sh  # add the per-request syscall table
# N, RUNS and C can be overridden; XAA carries extra -H arguments, one per line.
# Each measured ab run must complete successfully before its requests are counted.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=${BIN:-/target-linux/release/orbweb}
RUN=${RUN:-/work/bench}
CASE=${CASE:-orbweb2}
C=${C:-50}
RUNS=${RUNS:-4}
N=${N:-50000}
XAA=${XAA:-} # -H and its value on separate lines

case "$CASE" in
  orbweb2|orbweb4) PORT=18381 ;;
  nginx2) PORT=18380 ;;
  ret|tiny) PORT=18388 ;;
  orbweb-proxy) PORT=18383 ;;
  nginx-proxy) PORT=18382 ;;
  *) echo 'CASE=orbweb2|orbweb4|nginx2|ret|tiny|orbweb-proxy|nginx-proxy' >&2; exit 2 ;;
esac
for value in "$N" "$C" "$RUNS"; do
  case "$value" in ''|*[!0-9]*) echo 'N, C and RUNS must be positive integers' >&2; exit 2 ;; esac
  # Reject leading zeroes too, so shell arithmetic never interprets them as octal.
  case "$value" in 0* ) echo 'N, C and RUNS must be positive integers without leading zeroes' >&2; exit 2 ;; esac
done
if [ "$C" -gt "$N" ]; then echo 'C must not exceed N' >&2; exit 2; fi

# Restrict extra arguments to headers: options such as -l, -n or -c could invalidate the checks.
ARGS=()
if [ -n "$XAA" ]; then
  mapfile -t XA <<< "$XAA"
  for ((i=0; i<${#XA[@]}; i+=2)); do
    if [ "${XA[i]}" != -H ] || [ "$((i+1))" -ge "${#XA[@]}" ] || [ -z "${XA[i+1]}" ]; then
      echo 'XAA must contain pairs of -H and header value, one argument per line' >&2
      exit 2
    fi
    ARGS+=(-H "${XA[i+1]}")
  done
fi

[ "$(uname -s)" = Linux ] || { echo 'x_cost: Linux is required' >&2; exit 2; }
for command in python3 curl ab pgrep; do
  command -v "$command" >/dev/null || { echo "x_cost: missing $command" >&2; exit 2; }
done
case "$CASE" in
  nginx2|nginx-proxy|orbweb-proxy)
    command -v nginx >/dev/null || { echo 'x_cost: missing nginx' >&2; exit 2; } ;;
esac
case "$CASE" in
  nginx2|nginx-proxy) ;;
  *) [ -x "$BIN" ] || { echo "x_cost: $BIN is not executable" >&2; exit 2; } ;;
esac
[ -r "$RUN/www/bench.html" ] || { echo "x_cost: missing $RUN/www/bench.html" >&2; exit 2; }
RUN=$(cd "$RUN" && pwd) || exit 2
WORK=$(mktemp -d "${TMPDIR:-/tmp}/x-cost.XXXXXXXX") || exit 2
ROOTS=()
NGX=
ORB=
S=
cleanup() {
  if [ -n "$S" ]; then kill -INT "$S" 2>/dev/null || :; wait "$S" 2>/dev/null || :; fi
  # This is a disposable benchmark process; do not wait through the production drain timeout.
  if [ -n "$ORB" ]; then kill -KILL "$ORB" 2>/dev/null || :; wait "$ORB" 2>/dev/null || :; fi
  if [ -n "$NGX" ]; then kill -TERM "$NGX" 2>/dev/null || :; wait "$NGX" 2>/dev/null || :; fi
  rm -rf -- "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# nginx workers may run under a different uid; all generated state stays in this private directory.
chmod 755 "$WORK"
mkdir "$WORK/proxy_temp" "$WORK/client_body_temp" "$WORK/cache"
chmod 777 "$WORK/proxy_temp" "$WORK/client_body_temp" "$WORK/cache"

# Derive configurations from the existing fixture without rewriting it or its pid/log/cache files.
# The main fixture has one thread budget for all listeners; allocate 4 or 2 per listener for the
# corresponding synthetic cases instead of relying on the fixture's current threads value.
python3 - "$RUN" "$WORK" "$CASE" "$(id -u)" <<'PY' || exit 2
import json
import pathlib
import re
import sys

run, work = map(pathlib.Path, sys.argv[1:3])
case, uid = sys.argv[3:]

def replace_once(pattern, replacement, text, label, flags=0):
    text, count = re.subn(pattern, lambda m: replacement(m) if callable(replacement) else replacement,
                          text, flags=flags)
    if count != 1:
        raise ValueError(f'expected one {label} in fixture, found {count}')
    return text

try:
    body = (run / 'www/bench.html').read_bytes()
    if case == 'tiny':
        body = b'ok\n'  # 3 bytes, including the newline
    (work / 'expected').write_bytes(body)
    ports = []
    if case not in ('nginx2', 'nginx-proxy'):
        text = (run / 'orbweb.yaml').read_text()
        listen = re.search(r'(?ms)^listen:\s*\n(.*?)(?=^[^ \t#\n])', text)
        if not listen:
            raise ValueError('missing listen section in orbweb fixture')
        listeners = re.findall(r'^  - id:\s*[^\s#]+', listen.group(1), re.M)
        if not listeners:
            raise ValueError('no listeners in orbweb fixture')
        ports += [int(p) for p in re.findall(r'^    addr:\s*127\.0\.0\.1:(\d+)\s*$', listen.group(1), re.M)]
        if len(ports) != len(listeners):
            raise ValueError('expected one loopback address per orbweb listener')
        if case in ('ret', 'tiny'):
            text = replace_once(r'(?m)^sites:\s*$', '  - id: ret\n    addr: 127.0.0.1:18388\nsites:', text, 'sites section')
            site = ('  - name: ret\n    default_site: true\n    listen: [ret]\n    locations:\n'
                    '      - path: /\n        return:\n          status: 200\n          body: '
                    + json.dumps(body.decode('utf-8'), ensure_ascii=True) + '\n')
            text = replace_once(r'(?m)^upstreams:\s*$', site + 'upstreams:', text, 'upstreams section')
            ports.append(18388)
        budget = len(ports) * (4 if case == 'orbweb4' else 2)
        text = replace_once(r'(?m)^  threads:\s*\d+\s*$', f'  threads: {budget}', text, 'threads value')
        text = replace_once(r'(?m)^  pid_file:.*$', f'  pid_file: {work}/orbweb.pid', text, 'pid_file')
        text = replace_once(r'(?m)^  upgrade_sock:.*$', f'  upgrade_sock: {work}/orbweb.sock', text, 'upgrade_sock')
        (work / 'orbweb.yaml').write_text(text)
    if case in ('nginx2', 'nginx-proxy', 'orbweb-proxy'):
        text = (run / 'nginx.conf').read_text()
        ports += [int(p) for p in re.findall(r'(?m)^\s*listen\s+127\.0\.0\.1:(\d+)\b', text)]
        if not ports:
            raise ValueError('no loopback listeners in nginx fixture')
        text = replace_once(r'(?m)^worker_processes\s+\d+\s*;', 'worker_processes 2;', text, 'worker_processes')
        for directive, target in (('pid', 'nginx.pid'), ('error_log', 'nginx-error.log'),
                                  ('proxy_temp_path', 'proxy_temp'), ('client_body_temp_path', 'client_body_temp'),
                                  ('proxy_cache_path', 'cache')):
            text = replace_once(r'(?m)^([ \t]*' + directive + r'[ \t]+)[^\s;]+',
                                lambda m: m.group(1) + str(work / target), text, directive)
        # The logged virtual host is not loaded, but keep its output out of the fixture as well.
        text = re.sub(r'(?m)^(\s*access_log\s+)(?!off\s*;)\S+',
                      lambda m: m.group(1) + str(work / 'nginx-access.log'), text)
        if uid == '0':
            text = 'user root;\n' + text
        (work / 'nginx.conf').write_text(text)
    # Fail before launching anything if another service owns any fixture listener. Otherwise a
    # readiness request could accidentally validate that service rather than the one we started.
    import socket
    sockets = []
    try:
        for port in ports:
            sock = socket.socket()
            sockets.append(sock)
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            sock.bind(('127.0.0.1', port))
    finally:
        for sock in sockets:
            sock.close()
except (OSError, UnicodeError, ValueError) as error:
    print(f'x_cost: fixture setup failed: {error}', file=sys.stderr)
    sys.exit(2)
PY

# Sum over the process this script started and its descendants, never by executable name.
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
# utime+stime ticks and both context-switch counters, summed over every thread of the tree.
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

check_response() {
  local port=$1 status
  if ! status=$(curl --noproxy '*' -sS -m 2 "${ARGS[@]}" -o "$WORK/response" -w '%{http_code}' "http://127.0.0.1:$port/bench.html"); then
    echo "x_cost: request to port $port failed" >&2; return 1
  fi
  if [ "$status" != 200 ]; then
    echo "x_cost: port $port returned HTTP $status, expected 200" >&2; return 1
  fi
  if ! cmp -s "$WORK/expected" "$WORK/response"; then
    echo "x_cost: port $port returned an incorrect body" >&2; return 1
  fi
}
wait_ready() {
  local port=$1 pid=$2 attempt
  for ((attempt=0; attempt<40; attempt++)); do
    kill -0 "$pid" 2>/dev/null || break
    check_response "$port" 2>/dev/null && return 0
    sleep 0.25
  done
  echo "x_cost: server on port $port did not become ready" >&2
  check_response "$port" || :
  [ ! -f "$WORK/server.log" ] || cat "$WORK/server.log" >&2
  [ ! -f "$WORK/nginx-error.log" ] || cat "$WORK/nginx-error.log" >&2
  return 1
}

case "$CASE" in
  nginx2|nginx-proxy|orbweb-proxy)
    nginx -c "$WORK/nginx.conf" -g 'daemon off;' > "$WORK/server.log" 2>&1 & NGX=$!
    if [ "$CASE" = orbweb-proxy ]; then
      wait_ready 18390 "$NGX" || exit 2
    else
      ROOTS=("$NGX")
    fi ;;
esac
case "$CASE" in
  nginx2|nginx-proxy) ;;
  *) "$BIN" run -c "$WORK/orbweb.yaml" > "$WORK/server.log" 2>&1 & ORB=$!; ROOTS=("$ORB") ;;
esac
wait_ready "$PORT" "${ROOTS[0]}" || exit 2

# ab checks every response length against the first; compare that length to the fixture and require
# successful completion with no HTTP failures. curl checks exact bytes and status around the load;
# ab does not expose response bodies, so it cannot detect same-length corruption on every response.
validate_ab() {
  local stage=$1 rc=$2
  if [ "$rc" -ne 0 ]; then
    echo "x_cost: $stage ab exited $rc" >&2; cat "$WORK/ab.log" >&2; return 1
  fi
  if ! python3 - "$WORK/ab.log" "$WORK/expected" "$N" <<'PY'
import pathlib
import re
import sys
text = pathlib.Path(sys.argv[1]).read_text(errors='replace')
expected, n = pathlib.Path(sys.argv[2]).stat().st_size, int(sys.argv[3])
def field(name, required=True):
    matches = re.findall(r'^' + re.escape(name) + r':\s*(\d+)(?:\s+bytes)?\s*$', text, re.M)
    if len(matches) != 1:
        if not matches and not required:
            return 0
        raise ValueError(f'missing or duplicate {name}')
    return int(matches[0])
try:
    for name, value in (('Document Length', expected), ('Complete requests', n),
                        ('Failed requests', 0), ('Non-2xx responses', 0)):
        actual = field(name, name != 'Non-2xx responses')
        if actual != value:
            raise ValueError(f'{name}: expected {value}, got {actual}')
    if field('Keep-Alive requests') == 0:
        raise ValueError('no keepalive responses')
except ValueError as error:
    print(f'x_cost: invalid ab results: {error}', file=sys.stderr)
    sys.exit(1)
PY
  then
    echo "x_cost: $stage failed validation" >&2; cat "$WORK/ab.log" >&2; return 1
  fi
  kill -0 "${ROOTS[0]}" 2>/dev/null || { echo 'x_cost: measured server exited' >&2; return 1; }
  if [ "$CASE" = orbweb-proxy ]; then
    kill -0 "$NGX" 2>/dev/null || { echo 'x_cost: upstream exited' >&2; return 1; }
  fi
}
rc=0
ab -n "$N" -c "$C" -k -q "${ARGS[@]}" "http://127.0.0.1:$PORT/bench.html" > "$WORK/ab.log" 2>&1 || rc=$?
validate_ab warmup "$rc" || exit 2
check_response "$PORT" || exit 2

TRACE_OK=1
if [ -n "${STRACE:-}" ]; then
  command -v strace >/dev/null || { echo 'x_cost: missing strace' >&2; exit 2; }
  TIDS=()
  for p in $(pids); do
    for t in /proc/$p/task/*; do [ -d "$t" ] && TIDS+=(-p "${t##*/}"); done
  done
  strace -f -c "${TIDS[@]}" -o "$WORK/strace" > "$WORK/strace.log" 2>&1 & S=$!
  sleep 1
  if ! kill -0 "$S" 2>/dev/null; then
    wait "$S" 2>/dev/null || :; S=; TRACE_OK=0
    echo "--- $CASE:strace 挂不上(容器可能缺 CAP_SYS_PTRACE)---" >&2
    cat "$WORK/strace.log" >&2
  fi
fi

# Record only time and server counters around each ab invocation, not validation of its output.
req=0
total_ticks=0
total_switches=0
total_wall=0
for ((run=1; run<=RUNS; run++)); do
  before=$(snap)
  t0=$(date +%s.%N)
  rc=0
  ab -n "$N" -c "$C" -k -q "${ARGS[@]}" "http://127.0.0.1:$PORT/bench.html" > "$WORK/ab.log" 2>&1 || rc=$?
  t1=$(date +%s.%N)
  after=$(snap)
  validate_ab "measurement $run" "$rc" || exit 2
  read -r bt bs <<< "$before"
  read -r at as <<< "$after"
  total_ticks=$((total_ticks + at - bt))
  total_switches=$((total_switches + as - bs))
  total_wall=$(awk -v total="$total_wall" -v start="$t0" -v end="$t1" 'BEGIN {printf "%.9f", total + end - start}')
  req=$((req + N))
done

if [ -n "$S" ]; then
  kill -INT "$S" 2>/dev/null || :
  wait "$S" 2>/dev/null || TRACE_OK=0
  S=
fi
check_response "$PORT" || exit 2
if [ "$TRACE_OK" = 1 ] && [ -n "${STRACE:-}" ]; then
  echo "--- $CASE:每请求的系统调用(共 $req 次请求;ptrace 期间吞吐不算数)---"
  awk -v n="$req" 'NR > 2 && $NF ~ /^[a-z_]+$/ && $NF != "total" {
      calls = $4 + 0
      if (calls > 0) printf "  %-16s %6.2f 次/请求\n", $NF, calls / n
    }' "$WORK/strace" | head -12
fi
python3 - "$CASE" "$req" "$total_ticks" "$total_switches" "$total_wall" "$(getconf CLK_TCK)" <<'PY'
import sys
case, req, ticks, switches, wall, hz = sys.argv[1:]
req, ticks, switches, hz = map(int, (req, ticks, switches, hz))
wall = float(wall)
us = ticks * 1e6 / hz / req
sw = switches / req
rps = req / wall
print("%-12s rps %7.0f  cpu %6.2f us/req  占用 %5.2f 核  上下文切换 %5.2f 次/req"
      % (case, rps, us, us * rps / 1e6, sw))
PY
