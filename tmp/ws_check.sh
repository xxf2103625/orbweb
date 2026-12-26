#!/usr/bin/env bash
# End-to-end checks for the WebSocket tunnel.
#
# What this exists to prove: the handshake and the headers it carries, bytes in both directions
# after the switch, what the access log and `/metrics` say about a session that has no response
# body, and what `access:`, `limits:`, `cache:` and a hot reload do to a connection that outlives
# all of them.
#
#   cargo build && ./tmp/ws_check.sh          # ~25s
#
# The backend is tmp/ws_echo.py and the client is tmp/ws_client.py, both raw sockets: no
# WebSocket library is involved, so a passing check is a frame that crossed orbweb intact.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/ws.yaml
LOG=本机仓库目录/tmp/ws-access.log
BASE=http://127.0.0.1:18600
TLS=https://127.0.0.1:18643
METRICS=http://127.0.0.1:18688/metrics
AUTH='Authorization: Bearer ws-check-pass'
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }

ws() { # ws MODE HOST [extra client args] -> one JSON object
  local mode=$1 host=$2
  shift 2
  python3 tmp/ws_client.py "$mode" --port 18600 --path /live --header "Host: $host" "$@" 2>/dev/null
}
jget() { # jget JSON KEY[.KEY] -> scalar (null when absent, including a broken document)
  python3 -c '
import json, sys
try:
    node = json.loads(sys.argv[1])
except ValueError:
    node = None
for key in sys.argv[2].split("."):
    node = node.get(key) if isinstance(node, dict) else None
print("null" if node is None else (json.dumps(node) if isinstance(node, (bool, int, float)) else node))' "$1" "$2" 2>/dev/null || echo null
}
last_log() { # last_log SITE -> JSON of that site's newest log line ("{}" before the first one)
  python3 -c '
import json, os, sys
latest = {}
if os.path.exists(sys.argv[1]):
    for line in open(sys.argv[1]):
        try:
            row = json.loads(line)
        except ValueError:
            continue
        latest[row.get("site")] = row
row = latest.get(sys.argv[2])
print(json.dumps(row) if row else "{}")' "$LOG" "$1"
}
ws_status() { # ws_status HOST -> the status line a WebSocket handshake got, as a client sees it
  ws handshake "$1" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("status"))' 2>/dev/null
}

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${WS:-}" ] && kill "$WS" 2>/dev/null
  wait 2>/dev/null
  # The marker the reload check flips, back to where the fixture keeps it.
  sed 's/x-ws-marker: two/x-ws-marker: one/' $CFG > $CFG.tmp && mv $CFG.tmp $CFG
}
trap cleanup EXIT

[ -x "$BIN" ] || cargo build >/dev/null 2>&1

# --- the fixture is a configuration, so `check` has to like it ------------------
[ "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" = 0 ] && ok "check accepts $CFG" || bad "check accepts $CFG" "non-zero exit"

rm -f $LOG
python3 tmp/ws_echo.py 18601 ws-a > tmp/ws-echo.log 2>&1 & WS=$!
$BIN run -c $CFG > tmp/ws-run.log 2>&1 & ORB=$!
for _ in $(seq 60); do
  # A GET without `Upgrade` is answered by the backend's plain branch: proof the whole path is up.
  [ "$(curl -sS -m 3 -o /dev/null -w '%{http_code}' -H 'Host: ws.test' "$BASE/live" 2>/dev/null)" = 200 ] && break
  sleep 0.25
done

# --- the handshake -------------------------------------------------------------
FIRST=$(ws handshake ws.test)
want "the handshake is a 101" "$(jget "$FIRST" status)" "101"
want "the 101 switches the protocol" "$(jget "$FIRST" upgrade)" "websocket"
want "the accept hash is the one RFC 6455 asks for" "$(jget "$FIRST" accept_ok)" "true"
# 隧道上客户端只看得到这一份头:后端在上面写了 `ws-backend/1.0`,代理必须换成自己的
want "the 101 says who proxied it, not who the backend is" "$(jget "$FIRST" server)" "orbweb"
# The backend reports the handshake as it arrived: a proxy that drops `Upgrade`, rewrites
# `Connection` or forgets to append its own forwarding header shows up here.
want "the backend was told it is an upgrade" "$(jget "$FIRST" backend.upgrade)" "websocket"
want "the backend kept the Connection token" "$(jget "$FIRST" backend.connection)" "Upgrade"
want "the version the client asked for survived" "$(jget "$FIRST" backend.sec_websocket_version)" "13"
want "the upgrade request went through the forwarding filters" "$(jget "$FIRST" backend.x_forwarded_for)" "127.0.0.1"
# The first frame arrives with the client having sent nothing: the downstream half of the tunnel
# works on its own, which is what a server-push application needs.
has "the backend pushed a frame the client did not ask for" "$FIRST" '"handshake": true'

# --- bytes after the switch ----------------------------------------------------
ROUND=$(ws roundtrip ws.test)
want "every message came back byte for byte" "$(jget "$ROUND" ok)" "true"
for case in text binary oversized fragmented pong close; do
  want "the $case message round-tripped" "$(jget "$ROUND" checks.$case)" "true"
done
# `oversized` is 66000 bytes: more than a frame's 16-bit length can say, and more than one read
# chunk, so it crosses the tunnel in pieces and has to be reassembled by the reader.
want "the tunnel is still the same backend at the end" "$(jget "$ROUND" backend.backend)" "ws-a"

# --- what a session with no response body looks like ---------------------------
# The 101 is the whole HTTP exchange, so it is also what the log and the counter have to say: a
# session that logs `status 0` reads as a failed request, and `StatusClass::of(0)` is `err`.
sleep 1.4
LINE=$(last_log ws)
want "the access log records the 101" "$(jget "$LINE" status)" "101"
want "the log names the backend the tunnel is to" "$(jget "$LINE" backend)" "127.0.0.1:18601"
# Frame bytes, not HTTP body bytes: a tunnel has no body, so these only move if the tunnel moved.
[ "$(jget "$LINE" sent)" -gt 66000 ] && ok "the log counts bytes sent down the tunnel" || bad "the log counts bytes sent down the tunnel" "$(jget "$LINE" sent)"
[ "$(jget "$LINE" recv)" -gt 66000 ] && ok "the log counts bytes read off the tunnel" || bad "the log counts bytes read off the tunnel" "$(jget "$LINE" recv)"
want "the session is not an error" "$(jget "$LINE" err)" "null"
METRICS_BODY=$(curl -sS -m 5 -H "$AUTH" "$METRICS" 2>/dev/null)
has "the counter has a class for a protocol switch" "$METRICS_BODY" 'listener="web",site="ws",status_class="upgrade"'
upgrade=$(printf '%s' "$METRICS_BODY" | sed -n 's/^orbweb_requests_total{listener="web",site="ws",status_class="upgrade"} \([0-9.]*\).*/\1/p')
err=$(printf '%s' "$METRICS_BODY" | sed -n 's/^orbweb_requests_total{listener="web",site="ws",status_class="err"} \([0-9.]*\).*/\1/p')
want "the WebSocket sessions are counted as upgrades" "$(python3 -c "print(int(float('${upgrade:-0}') >= 2))")" "1"
want "and not as failures" "${err:-0}" "0"

# --- the rules that run before the switch --------------------------------------
want "an ACL that refuses refuses a handshake too" "$(ws_status wsacl.test)" "403"

# A caching location must not treat a 101 as a storable response: the second handshake has to
# reach the backend again, or the second visitor would get a 101 with nothing behind it.
CACHED=$(ws handshake wscache.test)
want "a caching location still switches the protocol" "$(jget "$CACHED" status)" "101"
AGAIN=$(ws roundtrip wscache.test)
want "and the next handshake reaches the backend again" "$(jget "$AGAIN" backend.handshake)" "true"
want "with the tunnel working as usual" "$(jget "$AGAIN" ok)" "true"

# --- a tunnel that outlives its limits -----------------------------------------
# `concurrent: 1`: the permit is taken before the handshake. It has to come back when the tunnel
# *ends* -- if it were returned when the 101 was written, one connection would never be enough.
ws hold wsconc.test --hold 4 > tmp/ws-held.json 2>&1 & HOLD=$!
sleep 1.2
want "a second tunnel is refused while one is open" "$(ws_status wsconc.test)" "429"
wait $HOLD 2>/dev/null
want "and accepted once the first one closes" "$(ws_status wsconc.test)" "101"
# A tunnel that outlived `access_log.slow` (300ms here, so every tunnel does) is not a slow request:
# for an upgraded connection the access line's `rt` is how long the connection stayed up. The other
# half -- a slow plain request still warns -- is `tmp/logs_check.sh`'s `GET /slow`.
want "no upgraded connection is logged as slow" \
  "$(grep 'WARN  slow' tmp/ws-run.log | grep -c '\"status\":101' | tr -d ' ')" "0"

# --- a tunnel across a hot reload ----------------------------------------------
ws hold ws.test --hold 4 > tmp/ws-across.json 2>&1 & ACROSS=$!
sleep 1.2
sed 's/x-ws-marker: one/x-ws-marker: two/' $CFG > $CFG.tmp && mv $CFG.tmp $CFG
[ "$($BIN reload -c $CFG >/dev/null 2>&1; echo $?)" = 0 ] && ok "a site change reloads while a tunnel is open" || bad "a site change reloads while a tunnel is open" "non-zero exit"
sleep 1.5
has "new requests carry the new configuration" "$(curl -sS -m 5 -D - -o /dev/null -H 'Host: ws.test' "$BASE/live" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]')" 'x-ws-marker: two'
wait $ACROSS 2>/dev/null
ACROSS_RESULT=$(cat tmp/ws-across.json)
want "the tunnel opened before the reload still carries bytes" "$(jget "$ACROSS_RESULT" echo_after_hold)" "true"
want "and was not cut by it" "$(jget "$ACROSS_RESULT" closed_by)" "self"

# --- idle ----------------------------------------------------------------------
# The upstream's `read_timeout` (30s by default) bounds the next read from the backend, and an
# idle tunnel *is* a read that does not come: the timeout applies to the tunnel, not just to the
# next HTTP response. A WebSocket site therefore inherits it -- keep it longer than the clients'
# ping interval, which is what the default is for.
IDLE=$(ws hold wsidle.test --hold 3) # this site's upstream reads time out at 1s
want "a tunnel idle past the upstream read_timeout is cut" "$(jget "$IDLE" closed_by)" "peer"
want "and carries nothing afterwards" "$(jget "$IDLE" echo_after_hold)" "false"
SHORT=$(ws hold wsidle.test --hold 0.5)
want "idle within the read_timeout, the tunnel is untouched" "$(jget "$SHORT" echo_after_hold)" "true"
LONG=$(ws hold ws.test --hold 3)
want "a tunnel stays open for as long as both ends leave it" "$(jget "$LONG" echo_after_hold)" "true"

# --- TLS, and what HTTP/2 does to `Upgrade` ------------------------------------
# ALPN has to offer http/1.1 as well as h2: a browser's WebSocket connection is HTTP/1.1 unless
# the server advertises RFC 8441 extended CONNECT, which orbweb does not.
alpn() { # alpn OFFERED -> what the server picked
  openssl s_client -connect 127.0.0.1:18643 -alpn "$1" </dev/null 2>/dev/null | sed -n 's/^ALPN protocol: //p' | head -1
}
want "a client offering only http/1.1 gets it" "$(alpn http/1.1)" "http/1.1"
want "a client offering both gets h2" "$(alpn h2,http/1.1)" "h2"
ws_tls() { # ws_tls CURL_HTTP_VERSION -> status
  curl -sS -k --$1 -o /dev/null -w '%{http_code}' --max-time 4 \
    -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' \
    -H "Sec-WebSocket-Key: $(python3 -c 'import base64,os;print(base64.b64encode(os.urandom(16)).decode())')" \
    -H 'Host: ws.test' "$TLS/live" 2>/dev/null
}
want "a WebSocket handshake over TLS on an HTTP/1.1 connection works" "$(ws_tls http1.1)" "101"
# Over HTTP/2 `Connection` and `Upgrade` are connection-specific fields and must not be sent, so
# the backend sees a plain GET: not a broken tunnel, and not a 101 either.
want "over HTTP/2 the same request is not an upgrade" "$(ws_tls http2)" "200"

printf '\n%d checks passed, %d failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" = 0 ] || printf ' - %s\n' "${fails[@]}"
[ "${#fails[@]}" = 0 ]
