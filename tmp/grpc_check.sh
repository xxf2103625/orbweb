#!/usr/bin/env bash
# End-to-end gRPC through orbweb: real gRPC frames (length-prefixed messages, `grpc-status` in a
# TRAILER), a real h2 origin, and the same client suite run against the origin directly and through
# the proxy. `upstreams.*.h2` has been covered by tmp/h2_check.sh for the protocol hop; what that
# fixture cannot say is whether gRPC's own conventions survive -- trailers, spread-out streaming,
# lockstep bidirectional bodies, cancellation, a 4 MiB message, and whether the retry budget
# silently double-executes a call.
#
#   cargo build && ./tmp/grpc_check.sh          # ~40s
#
# Needs node (the origin and the client are both plain node:http2, no dependencies).
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/grpc.yaml
DIR=tmp/grpc
BACKEND_LOG=$DIR/backend.log
RUN_LOG=$DIR/run.log
FRONT_TLS=https://127.0.0.1:18750
FRONT_PLAIN=http://127.0.0.1:18752
ORIGIN=https://127.0.0.1:18751
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }

# Run the client suite and turn its JSON lines into assertions: every case must pass, and a failing
# case must print what the client actually saw.
run_suite() { # run_suite LABEL [client args...]
  local label=$1
  shift
  local out=$DIR/client-$label.json
  node tmp/grpc/client.mjs --label "$label" "$@" >"$out" 2>"$out.err"
  local rc=$?
  python3 - "$out" <<'PY'
import json, sys
bad = []
for line in open(sys.argv[1], encoding='utf-8'):
    line = line.strip()
    if not line.startswith('{'):
        continue
    rec = json.loads(line)
    if not rec['ok']:
        bad.append(f"{rec['case']} :: {rec['detail']}")
print(f"FAILED_CASES={len(bad)}")
for b in bad:
    print("  " + b)
PY
  return $rc
}

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${BACK:-}" ] && kill "$BACK" 2>/dev/null
  [ -n "${BACK2:-}" ] && kill "$BACK2" 2>/dev/null
  [ -n "${BACK3:-}" ] && kill "$BACK3" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

command -v node >/dev/null || { echo "node is required (node:http2 is the origin and the client)"; exit 1; }
[ -x "$BIN" ] || cargo build >/dev/null 2>&1

mkdir -p "$DIR"
# --- the certificate both hops use ---------------------------------------------
if ! openssl x509 -checkend 864000 -noout -in $DIR/grpc.test.crt >/dev/null 2>&1; then
  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout $DIR/grpc.test.key -out $DIR/grpc.test.crt -days 30 \
    -subj '/CN=grpc.test' \
    -addext 'subjectAltName=DNS:grpc.test,IP:127.0.0.1' >/dev/null 2>&1
fi

[ "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" = 0 ] && ok "check accepts $CFG" || bad "check accepts $CFG" "non-zero exit"

rm -f "$BACKEND_LOG" "$RUN_LOG" $DIR/access.log $DIR/backend-plain.log $DIR/backend-dual.log
# A previous run's process can still be draining, and pingora retries the bind in the background:
# starting on top of it means the old configuration answers everything below.
for _ in $(seq 60); do
  curl -sk -m 1 -o /dev/null "$FRONT_TLS/probe" 2>/dev/null || break
  sleep 0.25
done

node tmp/grpc/backend.mjs --port 18751 --key $DIR/grpc.test.key --cert $DIR/grpc.test.crt \
  >"$BACKEND_LOG" 2>&1 & BACK=$!
# The cleartext twin, for the `h2: true` on a plaintext backend case: same refusal to speak h1, so
# an arrival here is an arrival over h2 with no ALPN to blame.
node tmp/grpc/backend.mjs --port 18753 --plain true >"$DIR/backend-plain.log" 2>&1 & BACK2=$!
# A dual-protocol twin for the `h2: false` control: the h1 hop has to complete for the missing
# trailer to be the finding.
node tmp/grpc/backend.mjs --port 18754 --dual true --key $DIR/grpc.test.key --cert $DIR/grpc.test.crt \
  >"$DIR/backend-dual.log" 2>&1 & BACK3=$!
for _ in $(seq 60); do
  grep -q '"ready":18751' "$BACKEND_LOG" 2>/dev/null &&
    grep -q '"ready":18753' "$DIR/backend-plain.log" 2>/dev/null &&
    grep -q '"ready":18754' "$DIR/backend-dual.log" 2>/dev/null && break
  sleep 0.1
done
$BIN run -c $CFG >"$RUN_LOG" 2>&1 & ORB=$!
for _ in $(seq 80); do
  code=$(curl -sk -m 2 -o /dev/null -w '%{http_code}' -H 'Host: grpc.test' "$FRONT_TLS/probe" 2>/dev/null)
  [ "$code" != "000" ] && [ -n "$code" ] && break
  sleep 0.25
done

# --- the baseline: the same suite straight to the origin ------------------------
# If this is not green the fixture is broken, not orbweb: everything below compares against it.
direct=$(run_suite direct --url "$ORIGIN" --authority grpc.test)
want "the suite passes straight to the origin" "$(printf '%s' "$direct" | sed -n 's/^FAILED_CASES=//p')" "0"
printf '%s\n' "$direct" | grep -v '^FAILED_CASES=0$' | sed 's/^/       /'

# --- through orbweb, TLS front with ALPN h2 ------------------------------------
# `grep -c` prints its count and exits non-zero on zero matches, so `|| echo 0` would append a
# second line and break the arithmetic.
count_unary() { grep -c '"method":"Unary"' "$BACKEND_LOG" 2>/dev/null || true; }
unary_before=$(count_unary); unary_before=${unary_before:-0}
via=$(run_suite via-orbweb --url "$FRONT_TLS" --authority grpc.test)
want "every gRPC case passes through orbweb (TLS front, h2 upstream)" \
  "$(printf '%s' "$via" | sed -n 's/^FAILED_CASES=//p')" "0"
printf '%s\n' "$via" | grep -v '^FAILED_CASES=0$' | sed 's/^/       /'

# --- no hidden retry -----------------------------------------------------------
# The suite makes exactly three Unary calls (round-trip, grpc-timeout, the counted one). gRPC
# answers HTTP 200 even when the application failed, so a proxy that retries on the HTTP level
# would re-execute the method -- and nothing in the response would show it.
unary_after=$(count_unary); unary_after=${unary_after:-0}
want "one unary call reaches the backend once (retries: 2, no double-execute)" \
  "$((unary_after - unary_before))" "3"

# --- cancellation reaches the upstream half ------------------------------------
if grep -q '"method":"Slow".*"reset":true' "$BACKEND_LOG" 2>/dev/null; then
  ok "the client's RST_STREAM reaches the backend as a reset call"
else
  bad "the client's RST_STREAM reaches the backend as a reset call" "no reset:true for Slow in the origin log"
fi

# --- h2c on a plaintext listener: not offered ----------------------------------
# `HttpServerOptions.h2c` is a pingora switch and orbweb leaves it at its default, so a plaintext
# listener parses the connection preface as an HTTP/1.1 request line. Send the preface raw and read
# what comes back: an h2c-capable listener would answer with h2 frames, this one answers in h1.
if python3 - <<'PY'
import socket, sys
s = socket.create_connection(("127.0.0.1", 18752), timeout=5)
s.sendall(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
data = b""
try:
    while b"\r\n\r\n" not in data and len(data) < 512:
        chunk = s.recv(512)
        if not chunk:
            break
        data += chunk
except OSError:
    pass
s.close()
head = data.split(b"\r\n", 1)[0]
assert b"HTTP/1.1" in head, f"expected an HTTP/1.1 answer, got {head!r}"
print(f"       answered: {head.decode(errors='replace')}")
PY
then
  ok "a plaintext listener answers the h2 preface in HTTP/1.1 (h2c is not offered downstream)"
else
  bad "a plaintext listener answers the h2 preface in HTTP/1.1 (h2c is not offered downstream)" "no HTTP/1.1 answer"
fi

# --- gRPC to a cleartext backend with `h2: true`: h2c, prior knowledge ---------
# This is the case a cluster-side gRPC backend lands in -- cleartext, `h2: true`, no ALPN to
# negotiate with. `upstreams.*.h2` on a plaintext group means h2c with prior knowledge
# (`src/pool.rs::upstream_alpn` hands pingora ALPN::H2, min http version 2, which is exactly what
# `connectors/http/v2.rs:350-373` asks for on a plaintext connection). The origin is an h2 server
# that refuses h1 outright, so an arrival in its log is an arrival over h2 with no ALPN to explain
# it away -- trailers and streaming included, since the whole suite runs over this hop.
h2cup=$(run_suite via-h2c-upstream --url "$FRONT_TLS" --authority grpc2.test)
h2cup_cases=$(printf '%s' "$h2cup" | sed -n 's/^FAILED_CASES=//p')
want "every gRPC case passes through a cleartext h2c backend" "${h2cup_cases:-0}" "0"
printf '%s\n' "$h2cup" | grep -v '^FAILED_CASES=0$' | sed 's/^/       /'
# The origin logs one line per call with the gRPC method kind in `"method"` (e.g. `"Unary"`), so a
# non-empty count is the arrival proof -- this origin refuses h1 outright, nothing h1 got here.
if [ "$(grep -c '"method":"' $DIR/backend-plain.log 2>/dev/null || true)" -gt 0 ]; then
  ok "the cleartext h2-only origin logged the calls (no ALPN involved)"
else
  bad "the cleartext h2-only origin logged the calls" "arrivals=$(grep -c '"method":"' $DIR/backend-plain.log 2>/dev/null || echo 0); $(tail -3 $DIR/backend-plain.log 2>/dev/null)"
fi

# --- the negative control: same client, h1 upstream ----------------------------
# gRPC has to fail on an h1 hop: the status lives in a trailer, and pingora does not read h1
# trailers (`proxy_cache.rs:757`: "h1 trailer is not supported yet"). The backend here answers the
# h1 call normally, so the finding is the missing `grpc-status`, not a refused handshake: the client
# sees HTTP 200 with a body and no trailer at all, which is the silent-corruption case worth pinning.
h1=$(run_suite via-h1-upstream --url "$FRONT_TLS" --authority grpc1.test)
h1_cases=$(printf '%s' "$h1" | sed -n 's/^FAILED_CASES=//p')
h1_unary=$(sed -n 's/.*"case":"unary round-trips with a trailer status","ok":false,"detail":"\([^"]*\)".*/\1/p' "$DIR/client-via-h1-upstream.json" 2>/dev/null)
if [ "${h1_cases:-0}" != "0" ] && [ -n "$h1_unary" ]; then
  ok "with h2: false the call completes but loses its gRPC status ($h1_cases cases; unary: $h1_unary)"
else
  bad "with h2: false the call completes but loses its gRPC status" "failed cases ${h1_cases:-0}; unary line: ${h1_unary:-none}"
fi
printf '%s\n' "$h1" | sed 's/^/       /'

# --- what orbweb itself logged -------------------------------------------------
if grep -q 'POST /orbweb.test.Echo/Unary HTTP/2.0' $DIR/access.log 2>/dev/null; then
  ok "the access log records the gRPC path as an ordinary POST"
else
  bad "the access log records the gRPC path as an ordinary POST" "$(tail -3 $DIR/access.log 2>/dev/null)"
fi

printf '\n%s passed, %s failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" = 0 ] || { printf 'failed: %s\n' "${fails[@]}"; exit 1; }
