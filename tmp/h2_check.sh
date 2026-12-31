#!/usr/bin/env bash
# End-to-end checks for HTTP/2 to the backends (`upstreams.*.h2`).
#
# The only honest evidence about the upstream hop is the origin's own access log: the front's log
# says what it decided to do, the client sees only the downstream half. So the fixture is one
# orbweb with a plaintext front and a TLS origin, and every check below reads the line the origin
# wrote -- `HTTP/2.0` there can only have come from the hop, because no client of ours speaks h2.
#
#   cargo build && ./tmp/h2_check.sh          # ~15s
#
# ALPN is a TLS thing, so the plaintext-backend case can only be checked for not breaking.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/h2.yaml
LOG=tmp/h2-access.log
FRONT=http://127.0.0.1:18700
ORIGIN=https://127.0.0.1:18743
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }

jget() { # jget JSON KEY -> scalar ("null" when absent, including a broken document)
  python3 -c '
import json, sys
try:
    node = json.loads(sys.argv[1])
except ValueError:
    node = None
print("null" if not isinstance(node, dict) or node.get(sys.argv[2]) is None else node[sys.argv[2]])' "$1" "$2" 2>/dev/null || :
}
# The log writer flushes on a timer, so the line a request just made is not necessarily on disk
# by the time the response is back. Poll for the newest line of SITE whose request line carries
# PATH -- every check here uses a path of its own, which is what makes the line identifiable --
# and fall back to SITE's newest line so a failed assertion still prints something to read. The
# timestamp comes off, because that is the one field that always differs.
log_line() { # log_line SITE PATH -> that site's newest access-log line mentioning PATH
  local site=$1 path=$2 line=""
  for _ in $(seq 40); do
    line=$(grep -a " site=$site " "$LOG" 2>/dev/null | grep -a -F "$path " | tail -1 | tr -d '\r')
    [ -n "$line" ] && break
    sleep 0.1
  done
  [ -n "$line" ] || line=$(grep -a " site=$site " "$LOG" 2>/dev/null | tail -1 | tr -d '\r')
  printf '%s' "$line" | sed 's/\[[^]]*\] //'
}
front_get() { # front_get HOST PATH [curl args...] -> response body
  local host=$1 path=$2
  shift 2
  curl -sS -m 10 -H "Host: $host" "$@" "$FRONT$path" 2>/dev/null
}

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${ECHO:-}" ] && kill "$ECHO" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

[ -x "$BIN" ] || cargo build >/dev/null 2>&1

# --- the certificate the origin listener serves --------------------------------
mkdir -p tmp/tls
if ! openssl x509 -checkend 864000 -noout -in tmp/tls/h2.test.crt >/dev/null 2>&1; then
  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout tmp/tls/h2.test.key -out tmp/tls/h2.test.crt -days 30 \
    -subj '/CN=h2.test' -addext 'subjectAltName=DNS:h2.test' >/dev/null 2>&1
fi

[ "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" = 0 ] && ok "check accepts $CFG" || bad "check accepts $CFG" "non-zero exit"

rm -f $LOG
# A previous run's process can still be draining (the grace period is 15 s) and pingora only
# retries the bind in the background: starting on top of it means the old configuration answers
# every request below and the failures look like bugs.
for _ in $(seq 60); do
  curl -sS -m 1 -o /dev/null "$FRONT/probe" 2>/dev/null || break
  sleep 0.25
done
python3 tmp/echo.py 19101 echo > tmp/h2-echo.log 2>&1 & ECHO=$!
$BIN run -c $CFG > tmp/h2-run.log 2>&1 & ORB=$!
for _ in $(seq 60); do
  [ "$(curl -sS -m 3 -o /dev/null -w '%{http_code}' -H 'Host: h2-front.test' "$FRONT/probe" 2>/dev/null)" = 200 ] && break
  sleep 0.25
done

# --- the origin listener does offer h2 -----------------------------------------
want "the origin negotiates h2 with a client that asks" \
  "$(echo | openssl s_client -connect 127.0.0.1:18743 -servername h2.test -alpn h2 2>/dev/null | sed -n 's/ALPN protocol: //p')" \
  "h2"
if python3 -c '
import socket, time
s = socket.create_connection(("127.0.0.1", 18743), timeout=3)
s.settimeout(3)
start = time.monotonic()
try:
    data = s.recv(1)
except ConnectionResetError:
    data = b""
elapsed = time.monotonic() - start
assert not data and 0.8 <= elapsed < 2.8, (data, elapsed)
' 2>/dev/null; then
  ok "an incomplete TLS handshake respects the configured header deadline"
else
  bad "an incomplete TLS handshake respects the configured header deadline" "connection stayed open or closed outside the configured deadline"
fi
want "dialling the origin directly with --http2 speaks h2" \
  "$(curl -k -sS -m 10 --http2 -o /dev/null -w '%{http_version}' -H 'Host: h2.test' "$ORIGIN/probe" 2>/dev/null)" \
  "2"
if python3 -c '
import socket, ssl, struct, time

def frame(kind, flags, stream, payload):
    return len(payload).to_bytes(3, "big") + bytes((kind, flags)) + struct.pack("!I", stream) + payload

ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
ctx.check_hostname = False
ctx.verify_mode = ssl.CERT_NONE
ctx.set_alpn_protocols(["h2"])
raw = socket.socket()
raw.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 32768)
raw.settimeout(3)
raw.connect(("127.0.0.1", 18743))
s = ctx.wrap_socket(raw, server_hostname="h2.test")
assert s.selected_alpn_protocol() == "h2"
body_size = 64 * 1024 * 1024
path = f"/size?n={body_size}".encode()
headers = b"\x82\x87\x04" + bytes((len(path),)) + path + b"\x01\x07h2.test"
s.sendall(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + frame(4, 0, 0, b"\x00\x04\x7f\xff\xff\xff") + frame(8, 0, 0, b"\x7f\xff\x00\x00") + frame(1, 5, 1, headers))
received = bytearray()
def has_data(buf):
    pos = 0
    while pos + 9 <= len(buf):
        size = int.from_bytes(buf[pos:pos + 3], "big")
        if pos + 9 + size > len(buf):
            break
        if buf[pos + 3] == 0 and int.from_bytes(buf[pos + 5:pos + 9], "big") & 0x7fffffff == 1:
            return True
        pos += 9 + size
    return False
while not has_data(received):
    chunk = s.recv(65536)
    assert chunk, "response closed before the first DATA frame"
    received.extend(chunk)
time.sleep(3)
s.settimeout(3)
timed_out = False
try:
    while chunk := s.recv(65536):
        received.extend(chunk)
except ssl.SSLEOFError:
    pass
except TimeoutError:
    timed_out = True
pos = 0
data_bytes = 0
while pos + 9 <= len(received):
    size = int.from_bytes(received[pos:pos + 3], "big")
    if pos + 9 + size > len(received):
        break
    kind = received[pos + 3]
    stream = int.from_bytes(received[pos + 5:pos + 9], "big") & 0x7fffffff
    if kind == 0 and stream == 1:
        data_bytes += size
    pos += 9 + size
assert not timed_out, ("connection remained open", len(received), data_bytes)
assert 65536 < data_bytes < body_size, ("write did not stall before the full response", data_bytes)
'; then
  ok "a stalled HTTP/2 socket write closes within the configured deadline"
else
  bad "a stalled HTTP/2 socket write closes within the configured deadline" "the connection stayed open or the HTTP/2 exchange failed"
fi
want "an active HTTP/2 stream may outlive the header deadline" \
  "$(curl -k -sS -m 5 --http2 -H 'Host: h2.test' "$ORIGIN/slow?ms=1500" 2>/dev/null)" "echo slow"
if python3 -c '
import socket, ssl, struct, time

def frame(kind, flags, stream, payload):
    return len(payload).to_bytes(3, "big") + bytes((kind, flags)) + struct.pack("!I", stream) + payload

def partial(kind, stream):
    return (20).to_bytes(3, "big") + bytes((kind, 4)) + struct.pack("!I", stream) + b"\x82"

ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
ctx.check_hostname = False
ctx.verify_mode = ssl.CERT_NONE
ctx.set_alpn_protocols(["h2"])
path = b"/slow?ms=3000"
headers = b"\x82\x87\x04" + bytes((len(path),)) + path + b"\x01\x07h2.test"
for continuation in (False, True):
    raw = socket.create_connection(("127.0.0.1", 18743), timeout=3)
    s = ctx.wrap_socket(raw, server_hostname="h2.test")
    assert s.selected_alpn_protocol() == "h2"
    initial = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + frame(4, 0, 0, b"") + frame(1, 5, 1, headers)
    second = frame(1, 1, 3, b"\x82") + partial(9, 3) if continuation else partial(1, 3)
    started = time.monotonic()
    s.sendall(initial + second)
    s.settimeout(2.5)
    try:
        while s.recv(65536):
            pass
    except (ssl.SSLEOFError, ConnectionResetError):
        pass
    elapsed = time.monotonic() - started
    assert 0.8 <= elapsed < 2.5, (continuation, elapsed)
    s.close()
' 2>/dev/null; then
  ok "incomplete HEADERS and CONTINUATION expire while another stream is active"
else
  bad "incomplete HEADERS and CONTINUATION expire while another stream is active" "the connection stayed open or the HTTP/2 exchange failed"
fi
H2_REWRITE=$(curl -k -sS -m 10 --http2 -H 'Host: rewrite.test' "$ORIGIN/before?original=1" 2>/dev/null)
want "downstream h2 rewrite retains authority as upstream Host" "$(jget "$H2_REWRITE" host)" "rewrite.test"
want "downstream h2 rewrite preserves the rewritten path and query" "$(jget "$H2_REWRITE" path)" "/after?rewritten=1"
want "an upstream certificate for the wrong SNI is rejected" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: bad-name.test' "$FRONT/probe" 2>/dev/null)" "502"

# --- the front reaches the origin over TLS -------------------------------------
BODY=$(front_get h2-front.test /probe?keep=1 -H 'X-Alpha: hop')
want "the front's request arrives at the backend" "$(jget "$BODY" backend)" "echo"
want "the path and query cross the TLS hop" "$(jget "$BODY" path)" "/probe?keep=1"
want "a custom header crosses the TLS hop" "$(jget "$BODY" xa)" "hop"
# Two proxies in a row, so this front's own addition sits at the end of a list.
has "the backend is told where the request came from" "$(jget "$BODY" xff)" "127.0.0.1"
# `sni:` names the certificate to expect; it is not a reason to rewrite the request.
want "Host stays the client's, not the SNI's" "$(jget "$BODY" host)" "h2-front.test"
# The front's downstream half is plaintext h1, so anything h2 in the origin's log is the hop's
# doing and nobody else's.
has "the client side really was HTTP/1.1" "$(log_line front-h2 '/probe?keep=1')" '"GET /probe?keep=1 HTTP/1.1"'

# --- the hop itself ------------------------------------------------------------
HOP=$(log_line origin '/probe?keep=1')
[ -n "$HOP" ] && ok "the origin wrote a line to read" || bad "the origin wrote a line to read" "no site=origin line"
has "the origin logged the hop as HTTP/2.0" "$HOP" '"GET /probe?keep=1 HTTP/2.0"'

# --- a body, in more than one h2 frame -----------------------------------------
# 80 KB is five default h2 frames: a hop that drops the tail of a request body shows up as a
# shorter string coming back out of the backend than went in.
SENT=$(python3 -c 'print("ab" * 40000)')
body_len() { python3 -c 'import json,sys; print(len(json.load(sys.stdin).get("body") or ""))' 2>/dev/null; }
SMALL=$(front_get h2-front.test '/probe?echo_body=1' -X POST --data-binary 'ping')
want "a small POST body arrives intact" "$(jget "$SMALL" body)" "ping"
LARGE=$(front_get h2-front.test '/probe?echo_body=1' -X POST --data-binary "$SENT")
want "an 80 KB POST body arrives whole" "$(printf '%s' "$LARGE" | body_len)" "${#SENT}"

# --- the switch actually switches ----------------------------------------------
front_get h1-front.test /probe-h1 >/dev/null
has "with h2: false the origin logs HTTP/1.1" "$(log_line origin '/probe-h1')" '"GET /probe-h1 HTTP/1.1"'
# `h2: true` on a plaintext backend is h2c with prior knowledge, and prior knowledge has no
# fallback: this backend is tmp/echo.py (h1 only), so the hop has to fail rather than pretend.
# Pinning the failure is the point -- a silent degrade to h1 would look like success here.
want "h2: true against an h1-only plaintext backend fails instead of falling back" \
  "$(front_get plain-front.test /probe2 -o /dev/null -w '%{http_code}')" "502"
has "and it still names the backend it tried" "$(log_line front-plain-h2 '/probe2')" "backend=127.0.0.1:19101"
want "with h2: false the same h1-only backend proxies normally" \
  "$(front_get plain-h1.test /probe3 -o /dev/null -w '%{http_code}')" "200"
has "and the request reached that address" "$(log_line front-plain-h1 '/probe3')" "backend=127.0.0.1:19101"

# --- what the front says about its own hop -------------------------------------
want "an origin 500 crosses the h2 hop as a 500" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: h2-front.test' "$FRONT/dead" 2>/dev/null)" "500"
has "the front names the upstream it used" "$(log_line front-h2 '/dead')" "upstream=via-h2"
has "and the backend it used" "$(log_line front-h2 '/dead')" "backend=127.0.0.1:18743"
has "and the origin saw that request arrive over h2 as well" "$(log_line origin '/dead')" '"GET /dead HTTP/2.0"'

printf '\n%d passed, %d failed\n' "$pass" "${#fails[@]}"
for f in ${fails[@]+"${fails[@]}"}; do printf -- '- %s\n' "$f"; done
[ "${#fails[@]}" -eq 0 ]
