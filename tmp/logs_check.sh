#!/usr/bin/env bash
# End-to-end check for the live log tail: `GET /logs` and `GET /logs/stream`.
#
# What it pins down is the part a unit test cannot reach: that a line which only ever went to
# stderr, and a line that went to a file, both show up in the same stream; that a reconnect
# resumes from the line the client stopped at; that a viewer that fell behind out of the ring is
# told so instead of being handed a shorter list; and that a line too long for the ring is
# truncated for the stream while the file keeps it whole.
#
# Run from the project root: ./tmp/logs_check.sh
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
RUN=$(mktemp -d "${TMPDIR:-/tmp}/orbweb-logs.XXXXXXXX") || exit 1
CFG=$RUN/logs.yaml
# Reserve distinct ephemeral ports together, then release them for the child processes.
read -r WEB_PORT ADMIN_PORT SLOW_PORT < <(python3 - <<'PY'
import socket
sockets = [socket.socket() for _ in range(3)]
for sock in sockets:
    sock.bind(('127.0.0.1', 0))
print(*(sock.getsockname()[1] for sock in sockets))
PY
)
BASE=http://127.0.0.1:$WEB_PORT
ADMIN=http://127.0.0.1:$ADMIN_PORT
AUTH='Authorization: Bearer logs-check-pass'
ACCESS_LOG=$RUN/access.log
RUN_LOG=$RUN/run.log
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }
hasnt(){ case "$2" in *"$3"*) bad "$1" "unexpected '$3' in: $2";; *) ok "$1";; esac; }

api() { # api METHOD PATH [HEADER ...] -> "<status>\n<body>"
  local m=$1 p=$2 extra=() authed=no
  [ $# -ge 3 ] && extra=("${@:3}")
  local args=(-sS -m 10 -X "$m" -o "$RUN/api" -w '%{http_code}')
  for h in "${extra[@]+"${extra[@]}"}"; do
    case "$h" in [Aa]uthorization:*) authed=yes ;; esac
    args+=(-H "$h")
  done
  [ "$authed" = no ] && args+=(-H "$AUTH")
  local code
  code=$(curl "${args[@]}" "$ADMIN$p" 2>/dev/null)
  printf '%s\n%s' "$code" "$(cat "$RUN/api")"
}
stream() { # stream PATH [HEADER ...] -> the whole event stream (bounded by --max-time)
  local p=$1 extra=() authed=no
  [ $# -ge 2 ] && extra=("${@:2}")
  local args=(-sS -N --max-time 4 -o "$RUN/stream" -w '%{http_code}')
  for h in "${extra[@]+"${extra[@]}"}"; do
    case "$h" in [Aa]uthorization:*) authed=yes ;; esac
    args+=(-H "$h")
  done
  [ "$authed" = no ] && args+=(-H "$AUTH")
  local code
  code=$(curl "${args[@]}" "$ADMIN$p" 2>/dev/null)
  printf '%s\n%s' "$code" "$(cat "$RUN/stream")"
}
code_of() { head -1; }
body_of() { tail -n +2; }
# Fields out of a JSON body, one per line.
json() { python3 -c "import json,sys; d=json.load(sys.stdin); print(eval('d'+sys.argv[1]))" "$2" <<<"$1"; }
seqs() { # the `seq` of every line in a /logs body, in the order given
  python3 -c 'import json,sys; print(" ".join(str(l["seq"]) for l in json.load(sys.stdin)["lines"]))' <<<"$1"
}
texts() { # the `text` of every `data:` line in an event stream, one per line
  grep '^data: ' <<<"$1" | sed 's/^data: //'
}

cleanup() {
  [ -n "${LIVE:-}" ] && kill "$LIVE" 2>/dev/null || :
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null || :
  [ -n "${SLOW:-}" ] && kill "$SLOW" 2>/dev/null || :
  wait 2>/dev/null || :
  rm -rf "$RUN"
}
trap cleanup EXIT

# Generate every input inside the private run directory, including the slow origin.
cat > "$CFG" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: "$RUN/orbweb.pid"
  upgrade_sock: "$RUN/orbweb.sock"
  grace_period: 2s
  access_log:
    enabled: true
    format: text
  admin:
    listen: "127.0.0.1:$ADMIN_PORT"
    password: logs-check-pass
listen:
  - id: web
    addr: "127.0.0.1:$WEB_PORT"
upstreams:
  slow:
    servers: ["127.0.0.1:$SLOW_PORT"]
sites:
  - name: no-file
    server_names: [nofile.test]
    listen: [web]
    locations:
      - path: /
        return: {status: 200, body: "no file"}
  - name: to-file
    server_names: [tofile.test]
    listen: [web]
    access_log:
      file: "$ACCESS_LOG"
      slow: 100ms
    locations:
      - path: /slow
        upstream: slow
      - path: /
        return: {status: 200, body: "to a file"}
YAML
python3 - "$SLOW_PORT" <<'PY' &
import sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        time.sleep(0.2)
        self.send_response(200)
        self.send_header('Content-Length', '5')
        self.end_headers()
        self.wfile.write(b'slow\n')
    def log_message(self, *args):
        pass
HTTPServer(('127.0.0.1', int(sys.argv[1])), Handler).serve_forever()
PY
SLOW=$!
python3 - "$SLOW_PORT" <<'PY' || exit 1
import socket, sys, time
deadline = time.monotonic() + 10
while True:
    try:
        with socket.create_connection(('127.0.0.1', int(sys.argv[1])), timeout=1):
            break
    except OSError:
        if time.monotonic() >= deadline:
            raise SystemExit('slow origin did not start')
        time.sleep(0.05)
PY
"$BIN" run --config "$CFG" >"$RUN_LOG" 2>&1 & ORB=$!
for _ in $(seq 1 60); do
  curl -s -m 2 -o /dev/null "$ADMIN/healthz" && break
  sleep 0.2
done
curl -s -m 2 -o /dev/null "$ADMIN/healthz" || { echo "orbweb did not start"; tail -20 "$RUN_LOG"; exit 1; }
ok "instance up (admin on $ADMIN)"

# ---- the two write paths, one stream ----------------------------------------------------------
curl -s -o /dev/null -H 'Host: nofile.test' "$BASE/one"       # access log has no file: stderr only
curl -s -o /dev/null -H 'Host: tofile.test' "$BASE/two"       # access log goes to a file
curl -s -o /dev/null -H 'Host: tofile.test' "$BASE/slow"      # slow line: the error log's
sleep 0.5

out=$(api GET '/logs?kind=access&tail=50' | body_of)
has  "the stderr-only access line is in the stream" "$out" '/one'
has  "the file-backed access line is in the stream" "$out" '/two'
hasnt "an access line is not also offered as an error line" "$(api GET '/logs?kind=error&tail=50' | body_of)" 'GET /one'
want "kind defaults to access" "$(json "$(api GET '/logs' | body_of)" '["kinds"]')" "['access']"
want "capacity is reported" "$(json "$out" '["capacity"]')" "500"

errs=$(api GET '/logs?kind=error&tail=50' | body_of)
# `slow` lines are the access line re-logged with target `slow`, so they belong to the error log
# and show up under that target's name.
has "the slow line is in the error log, where it is written" "$errs" 'slow] '
has "and it is the slow request's own line" "$errs" 'GET /slow'
# 一个时间戳就够:访问行自己以时间打头,`slow` 那一行的前缀只剩等级与 target —— 同一秒用两种形状
# 写两遍,读日志的人只是多剥一层。
slowline=$(grep -o '"text":"\[WARN  slow\][^"]*' <<<"$errs" | head -1)
has "the slow copy's prefix is level and target only" "$slowline" '[WARN  slow] [20'
want "and the line carries exactly one timestamp" \
  "$(grep -o '\[20' <<<"$slowline" | wc -l | tr -d ' ')" "1"
has "orbweb's own start-up line is there too" "$errs" 'admin api on'

both=$(api GET '/logs?kind=both&tail=50' | body_of)
ordered=$(python3 -c 'import json,sys; s=[l["seq"] for l in json.load(sys.stdin)["lines"]]; print("yes" if s==sorted(s) else "no")' <<<"$both")
want "kind=both comes back in sequence order" "$ordered" "yes"
has "kind=both says so" "$(json "$both" '["kinds"]')" "error"
# 顺序也是契约:`slow` 那一份是同一行的「再打一次」(`docs/04-features.md`),读日志的人先看请求再看
# 它的慢副本。两行分属两个环,谁先进环谁先出现在 `kind=both` 里,所以这里比对的是同一请求的两条。
order=$(python3 -c 'import json,sys
ls=[l for l in json.load(sys.stdin)["lines"] if "GET /slow" in l["text"]]
acc=[l["seq"] for l in ls if l["kind"]=="access"]
slw=[l["seq"] for l in ls if l["kind"]=="error"]
print("yes" if acc and slw and max(acc) < max(slw) else f"no acc={acc[-1:]} slow={slw[-1:]}")' <<<"$both")
want "the slow copy comes after the access line it repeats" "$order" "yes"

want "a kind that names no log is a 400" "$(api GET '/logs?kind=syslog' | code_of)" "400"
has "and it names the values that do" "$(api GET '/logs?kind=syslog' | body_of)" 'access`, `error`, or `both`'
capped=$(seqs "$(api GET '/logs?kind=access&tail=1' | body_of)")
want "tail caps how many lines come back" "$(wc -w <<<"$capped" | tr -d ' ')" "1"

# ---- who may read ----------------------------------------------------------------------------
want "the password reads the tail" "$(api GET '/logs?kind=access' "$AUTH" | code_of)" "200"
want "a wrong password cannot" "$(api GET '/logs' 'Authorization: Bearer nope' | code_of)" "401"
want "and neither can no password at all" "$(api GET '/logs' 'Authorization:' | code_of)" "401"

# ---- the stream ------------------------------------------------------------------------------
s=$(stream '/logs/stream?kind=both&tail=5&follow=0')
want "follow=0 answers 200" "$(code_of <<<"$s")" "200"
body=$(body_of <<<"$s")
has "it opens with a hello" "$body" 'event: hello'
has "the hello says this is a one-shot read" "$body" '"follow":false'
has "and the line events are named by their kind" "$body" 'event: access'
hasnt "a one-shot read does not say resumed" "$body" '"resumed":true'
lines=$(grep -c '^event: ' <<<"$body")
[ "$lines" -ge 5 ] && ok "it sent the tail ($((lines-1)) lines)" || bad "it sent the tail" "only $lines events"

# A live stream: subscribe, then write, and the new line has to arrive without a reload. This one
# writes straight to the file (`stream` only prints once curl is done, which is never for a follow).
curl -sN -m 4 -H "$AUTH" "$ADMIN/logs/stream?kind=access&tail=1&follow=1" >"$RUN/live" 2>&1 & LIVE=$!
sleep 0.8
curl -s -o /dev/null -H 'Host: nofile.test' "$BASE/pushed"
sleep 1.2
live=$(cat "$RUN/live")
has "a line written after subscribing arrives on its own" "$live" '/pushed'
pushed=$(grep '^id: ' <<<"$live" | tail -1 | cut -d' ' -f2)
# IDs bind a sequence to the process generation, so old processes cannot hide new lines.
if [[ ${pushed:-} =~ ^[0-9a-f]{32}:[0-9]+$ ]]; then
  ok "the line arrives with a generation-qualified event id"
else
  bad "the line arrives with a generation-qualified event id" "got '${pushed:-none}' in: $live"
fi
generation=${pushed%%:*}

# Reconnect from the id the client stopped at: nothing older, nothing missing.
resume=$(stream "/logs/stream?kind=access&follow=0" "Last-Event-ID: $pushed")
hasnt "resuming from the last line does not replay it" "$(body_of <<<"$resume")" '/pushed'
has "resuming says so in the hello" "$(body_of <<<"$resume")" '"resumed":true'
older=$(stream "/logs/stream?kind=access&follow=0" "Last-Event-ID: $generation:0")
has "resuming from an earlier position replays forward" "$(body_of <<<"$older")" '/one'
legacy=$(stream "/logs/stream?kind=access&follow=0" "Last-Event-ID: 2")
has "a legacy id reports a generation reset" "$(body_of <<<"$legacy")" '"reason":"generation"'
has "a generation reset does not claim an exact loss count" "$(body_of <<<"$legacy")" '"dropped":0'
has "a legacy id still receives current lines" "$(body_of <<<"$legacy")" '/one'

# ---- falling out of the ring -----------------------------------------------------------------
for _ in $(seq 1 600); do curl -s -o /dev/null -H 'Host: nofile.test' "$BASE/flood"; done
sleep 0.5
held=$(json "$(api GET '/logs?kind=access&tail=1' | body_of)" '["held"]["access"]')
want "the ring stops at its capacity" "$held" "500"
gap=$(stream "/logs/stream?kind=access&follow=0" "Last-Event-ID: $generation:3")
has "a resume whose place was evicted gets a gap event" "$(body_of <<<"$gap")" 'event: gap'
has "an eviction gap reports overflow" "$(body_of <<<"$gap")" '"reason":"overflow"'
dropped=$(grep -A1 '^event: gap' <<<"$(body_of <<<"$gap")" | grep '^data: ' | sed 's/^data: //' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["dropped"])')
[ "${dropped:-0}" -gt 0 ] && ok "the replay gap reports at least one lost line ($dropped)" \
  || bad "the replay gap reports at least one lost line" "dropped=$dropped"
has "and the newest line is still offered" "$(body_of <<<"$gap")" '/flood'

# ---- a line longer than the ring keeps -------------------------------------------------------
long=$(python3 -c 'print("u"*9000)')
curl -s -o /dev/null -H 'Host: tofile.test' -A "$long" "$BASE/longline"
sleep 0.4
streamed=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["lines"][-1]["text"])' <<<"$(api GET '/logs?kind=access&tail=1' | body_of)")
want "the stream truncates a long line" "${#streamed}" "8193"
has "and marks that it did" "$streamed" '…'
# The file writer batches, so the file is allowed to lag the ring; give it a moment, then compare.
for _ in $(seq 1 20); do [ "$(tail -1 "$ACCESS_LOG" | wc -c | tr -d ' ')" -gt 9000 ] && break; sleep 0.2; done
file=$(tail -1 "$ACCESS_LOG")
[ "${#file}" -gt 9000 ] && ok "the file keeps the whole line (${#file} chars)" \
  || bad "the file keeps the whole line" "only ${#file} chars"

# A cursor from the old process must not suppress the new process's lower sequences.
kill "$ORB" 2>/dev/null || :
wait "$ORB" 2>/dev/null || :
"$BIN" run --config "$CFG" >>"$RUN_LOG" 2>&1 & ORB=$!
for _ in $(seq 1 60); do
  curl -s -m 1 -o /dev/null "$ADMIN/healthz" && break
  sleep 0.2
done
if ! curl -s -m 2 -o /dev/null "$ADMIN/healthz"; then
  echo "orbweb did not restart"
  tail -20 "$RUN_LOG"
  exit 1
fi
curl -s -o /dev/null -H 'Host: nofile.test' "$BASE/after-restart"
sleep 0.3
reset=$(stream '/logs/stream?kind=access&follow=0' "Last-Event-ID: $pushed")
has "an earlier process id reports a generation reset" "$(body_of <<<"$reset")" '"reason":"generation"'
has "an earlier process id receives new-process lines" "$(body_of <<<"$reset")" '/after-restart'

printf '\n%s passed, %s failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" -eq 0 ] || printf ' - %s\n' "${fails[@]}"
[ "${#fails[@]}" -eq 0 ]
