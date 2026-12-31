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
read -r WEB_PORT ADMIN_PORT SLOW_PORT TLS_PORT DRIP_PORT < <(python3 - <<'PY'
import socket
sockets = [socket.socket() for _ in range(5)]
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
  [ -n "${DRIP:-}" ] && kill "$DRIP" 2>/dev/null || :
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
  - id: web-tls
    addr: "127.0.0.1:$TLS_PORT"
    tls:
      cert: "$RUN/www.crt"
      key: "$RUN/www.key"
      h2: true
upstreams:
  slow:
    servers: ["127.0.0.1:$SLOW_PORT"]
  drip:
    servers: ["127.0.0.1:$DRIP_PORT"]
    read_timeout: 60s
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
      - path: /sse
        upstream: slow
      - path: /
        return: {status: 200, body: "to a file"}
  # Big enough that a rate-limited curl is still mid-body when it gives up: that is the client
  # hanging up on a response whose bytes were on their way, which pingora reports as a proxy error.
  - name: big
    server_names: [big.test]
    listen: [web, web-tls]
    locations:
      - path: /drip.txt
        upstream: drip
      - path: /
        root: "$RUN/www"
YAML
mkdir -p "$RUN/www" || exit 1
head -c 1048576 /dev/zero | tr '\0' 'x' > "$RUN/www/big.txt" || exit 1
# 撤流那一路需要一个**服务端真的会堵住**的响应:一个 1 MB 的静态文件在容器里 1 ms 就全塞进了 h2
# 的发送缓冲(实测访问行 rt=0.001、无 err=),请求在客户端掐断之前就结束了,于是根本没有代理错误
# 可判 —— 撤流的检查就永远测不到它要测的那条路。这个 origin 每 150ms 滴 4 KB,读端一停,服务端的
# 出站写就压在流控窗口上,客户端 RST 时正好卡在写响应体上。
python3 - "$DRIP_PORT" <<'PY' &
import socket, sys, time
srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", int(sys.argv[1])))
srv.listen(16)
while True:
    conn, _ = srv.accept()
    try:
        conn.recv(65536)
        conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n")
        while True:
            chunk = b"x" * 4096
            conn.sendall(b"%x\r\n" % len(chunk) + chunk + b"\r\n")
            time.sleep(0.15)
    except Exception:
        try:
            conn.close()
        except Exception:
            pass
PY
DRIP=$!
# A throwaway certificate for the h2 listener below. The client-abort check needs h2: resetting a
# stream mid-body is the case that fills real logs, and it is what the demotion was written for.
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$RUN/www.key" -out "$RUN/www.crt" -days 2 \
  -subj '/CN=big.test' -addext 'subjectAltName=IP:127.0.0.1' >/dev/null 2>&1 || exit 1
python3 - "$SLOW_PORT" <<'PY' &
import sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        time.sleep(0.2)
        self.send_response(200)
        if self.path.startswith('/sse'):
            # 一个 200 的流:同样慢,但 rt 量的是这条流的寿命
            self.send_header('Content-Type', 'text/event-stream; charset=utf-8')
            self.send_header('Content-Length', '9')
            self.end_headers()
            self.wfile.write(b'data: x\n\n')
            return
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

# ---- a peer that never finished TLS is not our failure ----------------------------------------
# The other journald-filler on a public port: scanners that open the TLS port and hang up, and
# clients that negotiate h2 then close before the preface. pingora logged both at ERROR; both are
# now `warn!` at the call site in `vendor/pingora-core`, the way nginx logs them at `info`
# (`client closed connection while SSL handshaking`) where the default threshold drops the line.
# A server fault on the same path -- `Accept() failed` -- keeps ERROR, so the demotion is not a mute
# button for the target.
#
# This runs first, before anything else touches the TLS port: the rate limit is per source per
# minute, so the windows have to be untouched for the counts below to mean anything. The clock is
# kept so the second half of the phase split can be probed once this window has rolled (see the
# `before / after` section near the end).
HS_T0=$(date +%s)
python3 - "$TLS_PORT" <<'PY'
import socket, ssl, sys
port = int(sys.argv[1])
# 连上就走:一个字节都不发,TLS 讲不到一半。同一个地址连三次。
for _ in range(3):
    socket.create_connection(("127.0.0.1", port)).close()
# 选好 h2 又不写 preface:TLS 这一层是成功的(不带 SNI,拿默认站点),失败在 h2 握手
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
ctx.check_hostname = False
ctx.verify_mode = ssl.CERT_NONE
ctx.set_alpn_protocols(["h2"])
for _ in range(2):
    try:
        with ctx.wrap_socket(socket.create_connection(("127.0.0.1", port))) as s:
            s.do_handshake()
    except OSError as e:
        print(f"probe: {e}")
PY
sleep 0.6
handshake=$(api GET '/logs?kind=error&tail=400' | body_of)
has "a peer that never finished the TLS handshake is a WARN" "$handshake" \
  'WARN  pingora_core::services::listening] Downstream handshake error'
# 行里那句 openssl 的话就是部署机上刷屏的那一句:`error:0A000126 … unexpected eof while reading`,
# 意思是「握手没做完,对端先 FIN 了」。它本身不区分对端发了多少,区分的是我们走到哪一步才断 ——
# 一个字节都没发的连接停在证书回调**之前**(Rust 侧
# `tls::tests::early_closes_split_at_the_certificate_callback` 钉住两半的边界)。
has "and it is openssl's eof, the line that floods a public port" "$handshake" \
  'error:0A000126:SSL routines::unexpected eof while reading'
has "said before the certificate callback, because no ClientHello arrived" "$handshake" \
  'TLS accept() failed before the certificate callback'
hasnt "and no longer an ERROR" "$handshake" \
  'ERROR pingora_core::services::listening] Downstream handshake error'
has "an h2 connection closed before the preface is a WARN" "$handshake" \
  'WARN  pingora_core::apps] H2 handshake error'
hasnt "and no longer an ERROR" "$handshake" 'ERROR pingora_core::apps] H2 handshake error'
want "an error threshold hides both, a warn one still shows them" \
  "$(api GET '/logs?kind=error&level=error&tail=400' | body_of | grep -cE 'Downstream handshake|H2 handshake')" "0"
# 每源每分钟一条,不是每连接一条:三次裸关同一个地址只留第一条;两次 preface 前断开共用 `h2` 那个
# 聚合窗口(`process_new` 手上没有监听口,键里带不了端口),也只留一条。限流要保的不是磁盘,是 ring
# 的 500 条容量 ——
# 实测一次扫描能把真日志全挤出去。
m=$(grep -o 'WARN  pingora_core::services::listening] Downstream handshake error' <<<"$handshake" | wc -l | tr -d ' ')
want "three hang-ups from one address leave one line" "$m" "1"
n=$(grep -o 'WARN  pingora_core::apps] H2 handshake error' <<<"$handshake" | wc -l | tr -d ' ')
want "two preface-less h2 probes leave one line" "$n" "1"
# 流被握手吃掉之后地址还是拿得到:那句 `from <对端>` 来自连接的 `SocketDigest`(按 fd 现算,这一刻
# fd 还没关)。没有它,现网那几条 `H2 handshake error` 只能告诉你「有人在 443 上选了 h2 又不发 preface」。
has "and the h2 line names the peer that skipped the preface" "$handshake" \
  'H2 handshake error from 127.0.0.1:'
# 那一句的两个定位:哪个口、谁。握手这一刻请求还不存在(Host 在 TLS 之内),连接身份就是唯一
# 写得出的定位;端口同时是开窗键的一部分(`tls:<相位>:<监听地址>`),否则多监听口的机器每分钟那
# 一条只写先开窗的那个口,另外两个口在被扫这件事只剩一个 `(+N more)`。
# `Downstream handshake timeout` 走同一套措辞,但夹具不造它:要等满握手超时。
has "and it names the port the handshake died on" "$handshake" \
  "Downstream handshake error on 127.0.0.1:$TLS_PORT from 127.0.0.1:"

# ---- the two write paths, one stream ----------------------------------------------------------
curl -s -o /dev/null -H 'Host: nofile.test' "$BASE/one"       # access log has no file: stderr only
curl -s -o /dev/null -H 'Host: tofile.test' "$BASE/two"       # access log goes to a file
curl -s -o /dev/null -H 'Host: tofile.test' "$BASE/slow"      # slow line: the error log's
curl -s -o /dev/null -H 'Host: tofile.test' "$BASE/sse"       # slow *stream*: same rt, wrong meaning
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
# 一行只答一次「什么时候」:`slow` 的复读数 logger 前缀里那个 ISO 时钟,被复读的访问行自己打头那个
# `[本地时间]` 在复读时去掉 —— 同一秒用两种形状写两遍,读日志的人只是多剥一层。
slowline=$(grep -o '"text":"\[[^"]*WARN  slow\][^"]*' <<<"$errs" | head -1)
has "the slow copy carries the same prefix as every other line" "$slowline" 'WARN  slow]'
has "and its payload starts where the access line's own clock left off" "$slowline" 'WARN  slow] 127'
hasnt "so the prefix is not the level-and-target shape any more" "$slowline" 'WARN  slow] [20'
want "and the line carries exactly one timestamp" \
  "$(grep -o '\[20' <<<"$slowline" | wc -l | tr -d ' ')" "1"
# 流式 200 与 101 同理:`rt` 是这条流的寿命,不是哪一步慢,所以它不进慢请求的再打一份。
has "the slow event-stream was served and logged" "$(cat "$ACCESS_LOG")" 'GET /sse'
hasnt "but it is not re-logged at WARN" "$errs" 'GET /sse'
has "while the slow non-stream request still is" "$errs" 'GET /slow'

has "orbweb's own start-up line is there too" "$errs" 'admin api on'

# ---- the level threshold ----------------------------------------------------------------------
# `level` is a threshold, not a filter for one level: choosing warn keeps error with it. It ranks
# the system-log lines by the level in their prefix, so a line with no level in it -- every access
# line, a wrapped continuation, anything a dependency wrote straight to stderr -- survives any
# threshold, because eating a real error the filter cannot name costs more than leaving noise.
warns=$(api GET '/logs?kind=error&level=warn&tail=50' | body_of)
has "a warn threshold keeps the warn line" "$warns" 'WARN  slow]'
hasnt "and drops the info line written at start-up" "$warns" 'admin api on'
want "the response says which threshold it applied" "$(json "$warns" '["level"]')" "warn"
want "no threshold means all" "$(json "$errs" '["level"]')" "all"
errors=$(api GET '/logs?kind=error&level=error&tail=50' | body_of)
hasnt "an error threshold drops the warn copy of the slow line" "$errors" 'WARN  slow]'
hasnt "and the info line too" "$errors" 'admin api on'
want "the threshold applies before the tail, not after" \
  "$(seqs "$(api GET '/logs?kind=error&level=warn&tail=1' | body_of)" | wc -w | tr -d ' ')" "1"
has "so tail=1 of a threshold is a line that passed it" "$(api GET '/logs?kind=error&level=warn&tail=1' | body_of)" 'WARN  slow]'
acc=$(api GET '/logs?kind=access&level=error&tail=50' | body_of)
has "an unranked line survives the strictest threshold" "$acc" '/one'
want "a level that names none is a 400" "$(api GET '/logs?level=worn' | code_of)" "400"
has "and it names the value it rejected" "$(api GET '/logs?level=worn' | body_of)" '`worn` is not a level'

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

# ---- the management page compresses ------------------------------------------------------------
# Content sites get compressed by pingora's outbound stream; `/ui/` is axum's own response, so it
# has to do this for itself. Measured on the entry bundle, not on index.html: the bundle is 487 KB
# plain against 161 KB coded, which is what a phone pays for twice on a first visit, while the HTML
# is a kilobyte of inline CSS whose ratio would prove nothing.
head_of() { curl -sS -m 5 -o /dev/null -D - "$@" | tr -d '\r'; }
size_of() { grep -i '^content-length:' <<<"$1" | tr -d '\r' | awk '{print $2}'; }
asset=$(curl -sS -m 5 "$ADMIN/ui/" | grep -o '/ui/assets/[A-Za-z0-9._-]*\.js' | head -1)
[ -n "$asset" ] && ok "the page names an asset to fetch ($asset)" \
  || bad "the page names an asset to fetch" "no /ui/assets/*.js href in the served index.html"
br=$(head_of -H 'Accept-Encoding: gzip, br' "$ADMIN$asset")
has "the asset compresses for a client that can read it" "$br" 'content-encoding: br'
has "and says a cache has to key on the request header" "$br" 'vary: accept-encoding'
has "a hashed asset still says it never changes" "$br" 'immutable'
gz=$(head_of -H 'Accept-Encoding: gzip' "$ADMIN$asset")
has "gzip when only gzip is offered" "$gz" 'content-encoding: gzip'
plain=$(head_of "$ADMIN$asset")
hasnt "a client that asked for nothing gets the bytes as they are" "$plain" 'content-encoding:'
plain_len=$(size_of "$plain")
gz_len=$(size_of "$gz")
br_len=$(size_of "$br")
[ "${gz_len:-0}" -gt 0 ] && [ "${plain_len:-0}" -gt "$((gz_len * 2))" ] \
  && ok "the coded body is smaller than the plain one ($gz_len of $plain_len)" \
  || bad "the coded body is smaller than the plain one" "gzip=${gz_len:-none} plain=${plain_len:-none}"
[ "${br_len:-0}" -gt 0 ] && [ "${br_len:-0}" -le "${gz_len:-1}" ] \
  && ok "the smaller of the two codings is the one offered first ($br_len against gzip $gz_len)" \
  || bad "the smaller of the two codings is the one offered first" "br=${br_len:-none} gzip=${gz_len:-none}"
# Repeating the request must not re-encode: the second answer is the same length because it is the
# same bytes -- one encode per asset per process, then a shared buffer.
again=$(head_of -H 'Accept-Encoding: gzip' "$ADMIN$asset")
want "the same asset encodes once and is reused" "$(size_of "$again")" "$gz_len"

# ---- a client that hangs up is not our failure --------------------------------------------------
# pingora logs every final proxy error at ERROR. A browser that abandons a download -- or the log
# page resetting its own endless stream -- is a *downstream* error: the request already got its
# bytes and the access log holds the 200. Those drop to `debug`, which is to say they are not
# written at all by default: the access line for the same request already carries `err=` with this
# error and the status it ended on. Upstream and internal faults keep their ERROR. The line itself
# is probed at the end of this script, with the threshold raised.
#
# Over plain HTTP/1.1 an abandoned body is not a proxy error at all: the request below left no
# `Fail to proxy` line of either level, which is the behaviour pinned first. The case that does
# raise one, and the one that was filling journald, is an HTTP/2 stream the client reset mid-body.
curl -s -o /dev/null -H 'Host: big.test' --limit-rate 64k -m 1 "$BASE/big.txt"
sleep 0.4
want "an h1 client that gives up mid-body raises no proxy error" \
  "$(api GET '/logs?kind=error&tail=200' | body_of | grep -c 'Fail to proxy')" "0"
want "the TLS port negotiates h2 with a client that asks" \
  "$(echo | openssl s_client -connect "127.0.0.1:$TLS_PORT" -alpn h2 2>/dev/null | sed -n 's/^ALPN protocol: //p')" "h2"
curl -k -s -o /dev/null --http2 --limit-rate 64k -m 1 -H 'Host: big.test' "https://127.0.0.1:$TLS_PORT/big.txt"
sleep 0.5
proxy_errs=$(api GET '/logs?kind=error&tail=200' | body_of)
hasnt "a reset h2 stream leaves no proxy error line at the default level" "$proxy_errs" \
  'Fail to proxy'
hasnt "and it never was an ERROR again" "$proxy_errs" 'ERROR pingora_proxy] Fail to proxy'

# ---- 配置警告每进程只说一次 -------------------------------------------------------------------
# 同一份配置每次 apply/reload 都要重判一遍,但重复的那一遍不写日志:部署机上 `audit logging is
# fail-open` 48 小时报了 210 次,那期间审计日志什么都没变。夹具没配 audit_log,所以它的这句是
# `audit logging is disabled`。
warn_line='audit logging is disabled'
ring=$(api GET '/logs?kind=error&tail=500' | body_of)
has "the start-up warning is in the ring" "$ring" "$warn_line"
said=$(grep -o "$warn_line" <<<"$ring" | wc -l | tr -d ' ')
api POST /reload >/dev/null 2>&1
sleep 0.8
after=$(grep -o "$warn_line" <<<"$(api GET '/logs?kind=error&tail=500' | body_of)" | wc -l | tr -d ' ')
want "a reload re-checks the configuration without saying it again" "$after" "$said"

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
has "the hello says which threshold this stream used" "$body" '"level":"all"'
lv=$(stream '/logs/stream?kind=both&level=warn&tail=50&follow=0' | body_of)
has "a stream honours its threshold" "$lv" 'WARN  slow]'
has "and reports it in the hello" "$lv" '"level":"warn"'
hasnt "which drops the info lines out of the stream" "$lv" 'admin api on'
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
# 量字节不量字符:`live::LINE_LIMIT` 是**字节**上限(8192),`…` 是 3 个字节,截断后的行是
# 8195 字节 / 8193 字符。bash 的 `${#}` 在 LANG 未设的容器里数的是字节(8195),在 UTF-8 的
# shell 里数的是字符(8193) —— 同一个断言在两台机器上差 2,实测 8195 就是这么来的。
streamed_bytes=$(printf '%s' "$streamed" | wc -c | tr -d ' ')
want "the stream truncates a long line" "$streamed_bytes" "8195"
has "and marks that it did" "$streamed" '…'
# The file writer batches, so the file is allowed to lag the ring; give it a moment, then compare.
for _ in $(seq 1 20); do [ "$(tail -1 "$ACCESS_LOG" | wc -c | tr -d ' ')" -gt 9000 ] && break; sleep 0.2; done
file=$(tail -1 "$ACCESS_LOG")
[ "${#file}" -gt 9000 ] && ok "the file keeps the whole line (${#file} chars)" \
  || bad "the file keeps the whole line" "only ${#file} chars"

# ---- 握手失败的两段:before / after the certificate callback ------------------------------------
# openssl 那句 `unexpected eof while reading` 不区分对端走到哪一步,区分的是我们走到哪一步才断:
# `handshake_with_callback` 把 `start_accept` 与 `resume_accept` 两处失败分开措辞(docs/05「CDN 在讲话」
# 那一节)。上面第一段已经打过(裸关 = before);这里等限流窗口翻过去再打第二段 —— 发一个真的
# ClientHello 然后 FIN:证书回调跑过了,名字查过了,对端是看着我们的答复走开的 = after。
# 开窗的键是「哪一相」而不是「哪个来源」,所以 after 那一相是它自己窗口的第一条(后面没有 +N);
# before 那一相被吞掉的两条,要由下一窗口的第一条带出来。
#
# 窗口不能只按 HS_T0 算:上面那一长段(洪泛、环形缓冲、长行)自己就要跑上一分钟,一旦跑过 60 秒,
# 那两条被吞的早就过期,+2 永远挂不上去(实测两种结果都出现过,与二进制无关,纯粹是这段跑多久)。
# 所以在这里重新攒三条裸关 —— 第一条写出去、两条被吞 —— 再从这一刻起等窗口翻,中间跑多久都不影响。
PRIME_T0=$(date +%s)
python3 - "$TLS_PORT" <<'PY'
import socket, sys
port = int(sys.argv[1])
for _ in range(3):
    socket.create_connection(("127.0.0.1", port)).close()
PY
sleep 0.6
wait=$((61 - $(date +%s) + PRIME_T0))
[ "$wait" -gt 0 ] && sleep "$wait"
python3 - "$TLS_PORT" <<'PY'
import socket, ssl, sys
port = int(sys.argv[1])
# 让 python 自己吐出一个真正的 ClientHello(MemoryBIO,不联网)再原样发过去。不带 SNI:
# 那样选择器走「无 SNI 拿监听口那张证」这一支,一定会答复,失败只可能来自对端。
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
ctx.check_hostname = False
ctx.verify_mode = ssl.CERT_NONE
front, back = ssl.MemoryBIO(), ssl.MemoryBIO()
obj = ctx.wrap_bio(front, back)
try:
    obj.do_handshake()
except ssl.SSLWantReadError:
    pass
hello = back.read()
assert hello[:1] == b"\x16" and hello[5:6] == b"\x01", "expected a ClientHello record"
sock = socket.create_connection(("127.0.0.1", port))
sock.sendall(hello)
sock.shutdown(socket.SHUT_WR)  # 我们的答复它不看
sock.close()
PY
sleep 0.6
phases=$(api GET '/logs?kind=error&tail=400' | body_of)
# 只钉相位,不钉那句 io 错:对端发完 ClientHello 就 FIN/RST,我们这边先读到哪一头是运气 ——
# 实测两种都出现过(`error:0A000126 … unexpected eof while reading` 与 `Connection reset by peer
# (os error 54)`)。分开 before / after 靠的是「回调跑没跑过」,与对端怎么收尾无关。
has "a peer that did send a ClientHello is reported after the callback" "$phases" \
  'TLS accept() failed after the certificate callback'
# 补一发裸关:它属于 before 那一相,那条要替上一窗口吞掉的两发说话。
# 不用 /dev/tcp:这台机器上的 bash 没编进这个重定向(`No such file or directory`),那样这一发
# 根本不会发出去,断言就永远只能失败 —— 换回 python,和上面重新攒窗口那三条同一个写法。
python3 - "$TLS_PORT" <<'PY'
import socket, sys
socket.create_connection(("127.0.0.1", int(sys.argv[1]))).close()
PY
sleep 0.6
phases=$(api GET '/logs?kind=error&tail=400' | body_of)
# 5 = 第一段那三条裸关吞掉的 2 条 + 这里重新攒窗口那三条吞掉的 3 条(那三条落在同一个窗口里,
# 一条都没写出去)。数字是夹具自己造的,对不上就是窗口算术变了 —— 失败时会把实得的条数打出来。
has "and the line carries what this source lost in the window before" "$phases" \
  '(+5 more in the last 60s, not written)'

# ---- 客户端随便刷的那一类:每事件 debug,一分钟一条 warn --------------------------------------------
# 部署机实测旧二进制:请求头发一半断开,60 发 = 60 条 warn(其它客户端可刷的类别 60 发只涨 0 或 1 条)。
# 现在每事件降 debug,窗口放行一条 —— 这一条要钉住,否则日志洪流会回来。
before_fp=$(api GET '/logs?kind=error&tail=500' | body_of | grep -c 'Fail to proxy' || true)
python3 - "$WEB_PORT" <<'PY'
import socket, sys
port = int(sys.argv[1])
for _ in range(30):
    sock = socket.create_connection(("127.0.0.1", port))
    sock.sendall(b"GET / HTTP/1.1\r\nHost: tofile.test\r\n")   # 头没写完就 FIN
    sock.close()
PY
sleep 0.8
after_fp=$(api GET '/logs?kind=error&tail=500' | body_of | grep -c 'Fail to proxy' || true)
want "30 half-sent requests write one warning, not 30" "$((after_fp - before_fp))" "1"
# 放行那一条要带 `client:`:这一路在 `Session` 建起来之前就返回(`handle_new_request` → `None`),
# `logging` 不跑,访问日志里一行都没有 —— 没有地址时默认级别只知道「有客户端读不出请求头」,
# 不知道是谁,要查得先把级别降到 debug 再等下一次。地址是裸的 `1.2.3.4:5`(`-` = 这条会话没有
# 地址可写),`src/proxy.rs` 那句 `client side` 同形。
has "and the window's line names the client that never finished a header" \
  "$(api GET '/logs?kind=error&level=warn&tail=500' | body_of)" 'client: 127.0.0.1:'
# 提到 debug 才看得见每一条,但它们不进日志页(第三方 debug 不入环形缓冲,src/logger.rs::ring_worthy)。
curl -sS -m 5 -o /dev/null -X PUT -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"level":"debug","target":"pingora_proxy"}' "$ADMIN/log/level"
python3 - "$WEB_PORT" <<'PY'
import socket, sys
port = int(sys.argv[1])
for _ in range(10):
    sock = socket.create_connection(("127.0.0.1", port))
    sock.sendall(b"GET / HTTP/1.1\r\nHost: tofile.test\r\n")
    sock.close()
PY
sleep 0.8
dbg=$(grep -c 'Fail to proxy' "$RUN_LOG" || true)
[ "$dbg" -gt "$after_fp" ] && ok "at debug the abandoned header reads are written one by one" \
  || bad "at debug the abandoned header reads are written one by one" "only $dbg in the error log"
# 日志页里同类只该有窗口放行那一条(warn),不该有 30+10 条。
ring_fp=$(api GET '/logs?kind=error&level=warn&tail=500' | body_of | grep -c 'Fail to proxy' || true)
[ "$ring_fp" -le 1 ] && ok "and the log page carries only the window's line" \
  || bad "and the log page carries only the window's line" "$ring_fp lines"
curl -sS -m 5 -o /dev/null -X PUT -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"level":"info"}' "$ADMIN/log/level"

# ---- 客户端撤流那一路:默认不打,提到 debug 才出来 ----------------------------------------------
# `Fail to proxy (client side)` 是 `debug`(访问行的 `err=` 那一格里同一件事本来就有)。上面那次
# h2 流被客户端重置因此什么都没留下;把阈值提到 debug 再重来一遍,它才出来。
curl -sS -m 5 -o /dev/null -X PUT -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"level":"debug"}' "$ADMIN/log/level"
curl -k -s -o /dev/null --http2 -m 1 -H 'Host: big.test' \
  "https://127.0.0.1:$TLS_PORT/drip.txt"
sleep 0.5
dbg=$(api GET '/logs?kind=error&tail=400' | body_of)
has "at debug the abandoned h2 stream is written" "$dbg" \
  'DEBUG orbweb::proxy] Fail to proxy (client side)'
# 实测这条撤流报的是 `Downstream H2Error … downstream error while idling`(`v2/server.rs:265`,
# 那条是贴了 esource 的);没贴 esource 的那一路(`… writing h2 response … to downstream`)由
# `src/proxy.rs` 的单测按原样形状钉住。
has "with the transport error the client caused" "$dbg" 'Downstream H2Error'
has "and it still names the request it was" "$dbg" '/drip.txt'
# The ring is what the log page serves, and h2 writes its frames while serving it: if its per-frame
# debug came back into the ring, every served line would log a line that is then served. That loop
# moved 10.4 MB in two seconds on the deploy machine (src/logger.rs::ring_worthy, docs/05).
hasnt "the ring does not carry h2's per-frame debug" "$dbg" 'h2::codec::framed_write'
hasnt "nor the proxy's per-chunk upstream events" "$dbg" 'upstream event'
curl -sS -m 5 -o /dev/null -X PUT -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"level":"info"}' "$ADMIN/log/level"
want "and the threshold goes back where it was" \
  "$(curl -sS -m 5 -H "$AUTH" "$ADMIN/log/level" |
      python3 -c 'import json,sys; print(json.load(sys.stdin)["level"])')" "info"

# ---- 带体的请求打到 h1 上游:pingora 那句「体已写完」不是警告 --------------------------------------
# 上游抢在读完请求体之前先答复(401/415 那一类拒答),h1 上游会话已经按 Content-Length 把体结束了,
# 后到的收尾块没地方去,`send_body_to1` 的 `write_body()` 回 `None`,pingora 为此打一句
# `Upstream body is already finished`。部署机受控对照:空闲 20 秒 0 条、一发带体 POST +1、三发 +3、
# GET 与 WS 升级 0 条。撞不撞得上看上游答复与体读取的先后 —— 夹具这个 python 上游是把体读完才答,
# 所以这里钉得住的是运维看得见的那一半:默认级别一行不出,而请求照旧打到上游(不是静音键)。
curl -s -o /dev/null -X POST -H 'Host: tofile.test' -d 'a body' "$BASE/slow"
sleep 0.4
hasnt "a POST with a body leaves no upstream-body warning at info" \
  "$(cat "$RUN_LOG")" 'Upstream body is already finished'
want "the POST itself still reaches the backend" \
  "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Host: tofile.test' -d 'a body' "$BASE/slow")" "501"
hasnt "and the second one is quiet too" \
  "$(cat "$RUN_LOG")" 'Upstream body is already finished'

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
# 去重是每进程的,不是永久静音:新进程要把配置警告重新说一遍。
want "a new process says the configuration warning again" \
  "$(grep -o "$warn_line" <<<"$(api GET '/logs?kind=error&tail=500' | body_of)" | wc -l | tr -d ' ')" "1"

# 写端点被拒也开窗:一个脚本反复 PUT 坏配置,系统日志一分钟只需要一条。开窗的根据不是「刷不出来」,
# 是信息不丢 —— 被拒的全文在 HTTP 响应体里,每事件那条照旧进 debug(审计行只记被接受的改动,帮不上)。
# 放在凭据那一轮之前:那之后这个来源的凭据窗口就满了。
etag=$(curl -sS -m 10 -D - -o /dev/null -H "$AUTH" "$ADMIN/config" | tr -d '\r' \
  | awk -F': ' 'tolower($1)=="etag"{print $2}')
# 数出现次数,不是数行数:/logs 的 body 是紧凑 JSON,整个响应就一行,grep -c 恒等于 1。
before_refused=$(api GET '/logs?kind=error&tail=500' | body_of | grep -o 'PUT /config refused' | wc -l | tr -d ' ')
put_codes=""
for _ in 1 2 3 4; do
  put_codes="$put_codes$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -X PUT \
    -H "$AUTH" -H "If-Match: $etag" -H 'Content-Type: text/plain' \
    --data 'server: { threads: 0 }' "$ADMIN/config") "
done
sleep 0.6
ring=$(api GET '/logs?kind=error&tail=500' | body_of)
rf=$(grep -o 'PUT /config refused' <<<"$ring" | wc -l | tr -d ' ')
rf=$((rf - before_refused))
case "$put_codes" in
  *429*) bad "four refused writes reached the credential gate" "$put_codes" ;;
  *) [ "$rf" -le 1 ] && ok "four refused writes leave at most one warn line" \
       || bad "four refused writes leave at most one warn line" "$rf lines ($put_codes)" ;;
esac
has "and the refused line says which endpoint said no" "$ring" 'admin PUT /config refused'

# 管理口的凭据失败同理:刷口令的脚本不该每请求留一条 warn(认证本身另有 10 次/分的闸)。
# 放在最后:刷完这一轮,这个来源的凭据窗口就满了,再要登录的断言都会被 429 挡掉。
# 同上的老毛病,一并改成数出现次数:紧凑 JSON 是一整行,grep -c 数行数会恒等于 1,「≤1 条」就成了恒真。
before_lr=$(api GET '/logs?kind=error&tail=500' | body_of | grep -o 'credential attempts throttled' | wc -l | tr -d ' ')
for _ in $(seq 1 20); do
  curl -s -o /dev/null -X POST -H 'Content-Type: application/json' \
    -d '{"password":"not-the-password"}' "$ADMIN/login"
done
sleep 0.6
ring=$(api GET '/logs?kind=error&tail=500' | body_of)
lr=$(grep -o 'login refused' <<<"$ring" | wc -l | tr -d ' ')
th=$(($(api GET '/logs?kind=error&tail=500' | body_of | grep -o 'credential attempts throttled' | wc -l | tr -d ' ') - before_lr))
[ "$lr" -le 1 ] && ok "20 wrong passwords leave at most one login-refused line" \
  || bad "20 wrong passwords leave at most one login-refused line" "$lr lines"
[ "$th" -le 1 ] && ok "and at most one throttled line" \
  || bad "and at most one throttled line" "$th lines"

printf '\n%s passed, %s failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" -eq 0 ] || printf ' - %s\n' "${fails[@]}"
[ "${#fails[@]}" -eq 0 ]
