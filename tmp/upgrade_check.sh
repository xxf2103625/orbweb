#!/usr/bin/env bash
# End-to-end check for `orbweb run --upgrade`: the fd handover while traffic is running.
#
# Linux only, and not by our choice: pingora passes listening fds over the upgrade socket with
# SCM_RIGHTS and implements the receiving side on Linux only, so `orbweb run --upgrade` refuses
# anywhere else (src/main.rs). Run it in a Linux container:
#
#   BIN=/target-linux/debug/orbweb RUN=/work/upgrade ./tmp/upgrade_check.sh
#
# What is asserted is the one thing a hot restart is for: a request already in flight completes,
# and a request that starts during the handover does not meet a closed listener. A structural
# change (a second listener) rides along, because that is the only reason an operator reaches for
# `--upgrade` instead of `SIGHUP`.
#
# The handover is push-based on the old side: it sends its descriptors only when it is told to
# upgrade, and the telling is `SIGQUIT` (`SIGTERM` shuts a process down without sending anything).
# That signal is what this script is mostly watching for, because a `--upgrade` that nobody signals
# is a restart that silently never happens.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=${BIN:-target/debug/orbweb}
RUN=${RUN:-tmp/upgrade}
BASE=http://127.0.0.1:18180
EXTRA=http://127.0.0.1:18181
ADMIN=http://127.0.0.1:18189
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }
# curl reports a refused connection as status `000` and exit 7. The status is the assertion, so the
# exit code is swallowed here rather than turning into a second, confusing value.
code_of() { curl -sS -m 5 -o /dev/null -w '%{http_code}' "$@" 2>/dev/null; }

if [ "$(uname -s)" != Linux ]; then
  printf 'upgrade_check: --upgrade is Linux only, this is %s\n' "$(uname -s)"
  exit 2
fi
[ -x "$BIN" ] || { printf 'upgrade_check: %s is not an executable (cargo build?)\n' "$BIN"; exit 2; }

rm -rf "$RUN"
mkdir -p "$RUN"
CFG=$RUN/orbweb.yaml
OUT=$RUN/traffic.txt
LOGA=$RUN/a.log
LOGB=$RUN/b.log

cleanup() {
  [ -n "${TRAFFIC:-}" ] && kill "$TRAFFIC" 2>/dev/null
  [ -n "${A:-}" ] && kill "$A" 2>/dev/null
  [ -n "${B:-}" ] && kill "$B" 2>/dev/null
  [ -n "${C:-}" ] && kill "$C" 2>/dev/null
  [ -n "${D:-}" ] && kill "$D" 2>/dev/null
  [ -n "${E1:-}" ] && kill "$E1" 2>/dev/null
  [ -n "${E2:-}" ] && kill "$E2" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

python3 tmp/echo.py 19161 app >/dev/null 2>&1 & E1=$!
python3 tmp/echo.py 19162 slow >/dev/null 2>&1 & E2=$!

# --- the configuration: one listener, and a second one to add -----------------
cat > "$CFG" <<YAML
server:
  threads: 2
  pid_file: $RUN/a.pid
  upgrade_sock: $RUN/up.sock
  grace_period: 5s
  # The management port is not one of pingora's listeners, so it is not handed over: the new
  # process has to wait for the old one to let go. This is that port.
  admin:
    listen: 127.0.0.1:18189
    password: upgrade-check-pass
listen:
  - id: web
    addr: 127.0.0.1:18180
sites:
  - name: one
    server_names: [one.test]
    listen: [web]
    locations:
      - path: /slow
        upstream: slow
      - path: /
        upstream: app
upstreams:
  app:
    servers: ["127.0.0.1:19161"]
  slow:
    servers: ["127.0.0.1:19162"]
YAML

# The same file with a second listener. `listen:` is what a reload cannot apply, so this is exactly
# the edit an operator has to hot-restart for.
python3 - "$CFG" "$RUN/next.yaml" <<'PY'
import sys
p, out = sys.argv[1], sys.argv[2]
s = open(p).read()
s = s.replace(
    "  - id: web\n    addr: 127.0.0.1:18180\n",
    "  - id: web\n    addr: 127.0.0.1:18180\n  - id: extra\n    addr: 127.0.0.1:18181\n",
)
s = s.replace(
    "upstreams:\n",
    "  - name: extra\n"
    "    server_names: [extra.test]\n"
    "    listen: [extra]\n"
    "    locations:\n"
    "      - path: /\n"
    "        upstream: app\n"
    "upstreams:\n",
)
open(out, "w").write(s)
PY

wait_up() { # wait_up URL -> 0 once something answers
  for _ in $(seq 60); do
    curl -sS -m 2 -o /dev/null "$1" 2>/dev/null && return 0
    sleep 0.25
  done
  return 1
}

traffic() { # traffic -> one line per request: "<status> <curl exit>", until killed
  while :; do
    code=$(curl -sS -m 2 -o /dev/null -w '%{http_code}' -H 'Host: one.test' "$BASE/" 2>/dev/null); rc=$?
    printf '%s %s\n' "$code" "$rc" >> "$OUT"
  done
}

"$BIN" run -c "$CFG" > "$LOGA" 2>&1 & A=$!
wait_up "$BASE/" || { printf 'upgrade_check: the first process never came up\n'; tail -20 "$LOGA"; exit 2; }
want "the first process serves" "$(code_of -H 'Host: one.test' "$BASE/")" "200"
want "and its management port answers" "$(code_of "$ADMIN/healthz")" "200"
want "and the listener the upgrade is supposed to add is not listening yet" \
  "$(code_of -H 'Host: extra.test' "$EXTRA/")" "000"

# --- the edit, and the reload that cannot take it -----------------------------
cp "$RUN/next.yaml" "$CFG"
kill -HUP "$A"
sleep 1
has "a reload refuses the added listener and says what to do instead" "$(cat "$LOGA")" "orbweb run --upgrade"
want "and the refused listener is still not listening" "$(code_of -H 'Host: extra.test' "$EXTRA/")" "000"

# --- traffic across the handover ---------------------------------------------
: > "$OUT"
traffic & TRAFFIC=$!
sleep 1

# A request that is already being served when the handover starts has to finish: the old process
# stops accepting new connections, it does not cut the ones it holds. `/slow?ms=2500` answers
# "slow slow" after 2.5s, so the handover happens underneath it.
curl -sS -m 10 -o "$RUN/slow.out" -w '%{http_code}' -H 'Host: one.test' "$BASE/slow?ms=2500" > "$RUN/slow.code" 2>/dev/null &
SLOW=$!
sleep 0.3

"$BIN" run -c "$CFG" --upgrade > "$LOGB" 2>&1 & B=$!
for _ in $(seq 120); do
  kill -0 "$A" 2>/dev/null || break
  sleep 0.25
done
kill -0 "$A" 2>/dev/null && bad "the old process exits after handing over" "pid $A is still alive" \
  || ok "the old process exits after handing over"
wait "$SLOW" 2>/dev/null
sleep 2
kill "$TRAFFIC" 2>/dev/null
wait "$TRAFFIC" 2>/dev/null
TRAFFIC=

want "the request that was in flight completes" "$(cat "$RUN/slow.code")" "200"
want "  and its body came from the backend, not from a half-closed socket" "$(cat "$RUN/slow.out")" "slow slow"
want "every request during the handover got a response" "$(grep -c '^200 0$' "$OUT")" "$(wc -l < "$OUT" | tr -d ' ')"
want "and none of them failed to connect" "$(grep -vc '^200 0$' "$OUT")" "0"
want "the new process is the one serving" "$(code_of -H 'Host: one.test' "$BASE/")" "200"
want "the pid file names the new process" "$(cat "$RUN/a.pid")" "$B"
# The management port is the listener the fd handover cannot bring across: the old process still
# holds it while it drains, so the new one has to wait for it instead of starting without an API.
want "the management port came over with it" "$(code_of "$ADMIN/healthz")" "200"
want "and the listener the reload could not add is listening now" "$(code_of -H 'Host: extra.test' "$EXTRA/")" "200"
has "the new process says who it took the listeners from" "$(cat "$LOGB")" "upgrading from pid"
has "and the old process was told to upgrade, not to terminate" "$(cat "$LOGA")" "SIGQUIT received"

# --- a hot restart with nothing changed ---------------------------------------
# The other reason to run --upgrade: a new binary, same configuration. Same assertion, because the
# handover is the same code path; a configuration nobody edited must not make it harder.
: > "$OUT"
traffic & TRAFFIC=$!
sleep 1
"$BIN" run -c "$CFG" --upgrade > "$RUN/c.log" 2>&1 & C=$!
for _ in $(seq 120); do
  kill -0 "$B" 2>/dev/null || break
  sleep 0.25
done
kill -0 "$B" 2>/dev/null && bad "an unchanged configuration still hands over" "pid $B is still alive" \
  || ok "an unchanged configuration still hands over"
sleep 2
kill "$TRAFFIC" 2>/dev/null
wait "$TRAFFIC" 2>/dev/null
TRAFFIC=
want "no request failed across the second handover either" "$(grep -vc '^200 0$' "$OUT")" "0"
want "and the third process serves" "$(cat "$RUN/a.pid")" "$C"

# A process that took over is an ordinary process: the day after a hot restart someone still has to
# be able to reload it.
has "the process that took over set up its reload path" "$(cat "$RUN/c.log")" "hot reload ready"
kill -HUP "$C"
sleep 1
want "and a reload of it is accepted" "$(code_of -H 'Host: one.test' "$BASE/")" "200"

# --- --upgrade with nobody to upgrade from ------------------------------------
# pingora waits a few seconds for descriptors and then exits 1, so a cold `--upgrade` used to look
# like a broken start-up. Nothing is wrong with the configuration in that case: the listeners just
# have to be bound, which is what a plain start-up does.
kill "$C" 2>/dev/null
wait "$C" 2>/dev/null
"$BIN" run -c "$CFG" --upgrade > "$RUN/d.log" 2>&1 & D=$!
if wait_up "$BASE/"; then
  has "a cold --upgrade says there is nothing to take over from" "$(cat "$RUN/d.log")" "holds no running orbweb"
  want "and it binds fresh and serves" "$(code_of -H 'Host: one.test' "$BASE/")" "200"
else
  bad "a cold --upgrade still starts" "it never came up"
  tail -20 "$RUN/d.log"
fi

printf '\n%s checks passed, %s failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" -eq 0 ] || printf ' - %s\n' "${fails[@]}"
[ "${#fails[@]}" -eq 0 ]
