#!/usr/bin/env bash
# ai_proxy 的回源协议:开 h2 是**提议**,网关不接就回退 h1 —— 两边都要看见。
#
#   BIN=target/release/orbweb bash tmp/aih2_check.sh
#
# 形状:客户端 → orbweb(ai_proxy)→ 源站 orbweb(TLS)→ 流式上游。两个源站监听口只差 h2
# (`h2` 对有证书的监听口默认开,第二个显式关掉),所以「这一跳谈成了什么」由源站的访问日志
# 说话:它记的是 `POST /v1/chat/completions HTTP/2.0` 还是 `HTTP/1.1`。
#
# 证书是自签的,而合成池固定验证书、`ai_proxy` 没有 `ca_file` 可写 —— 所以这里用 OpenSSL 的
# 默认信任路径(SSL_CERT_FILE)把这张证书喂进去,不改产品行为。
set -u
BIN=${BIN:-target/debug/orbweb}
RUN=${RUN:-tmp/aih2}
WEB=19446
ADMIN=19447
H2_PORT=19443
H1_PORT=19444
UP_PORT=19445
pass=0
fails=()
ok()  { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad() { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has() { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }

# 上一轮的进程可能还在 grace period 里排空,而 pingora 只在后台重试 bind:端口没空就起进程,
# 等于让旧配置回答下面所有请求,失败看起来像 bug。
for port in $H2_PORT $H1_PORT $UP_PORT $WEB; do
  for _ in $(seq 80); do curl -sS -m 1 -o /dev/null "http://127.0.0.1:$port/" 2>/dev/null && sleep 0.25 || break; done
done
rm -rf "$RUN"; mkdir -p "$RUN"
ORB=""; ORIGIN=""; UP=""
cleanup() { for p in "$ORB" "$ORIGIN" "$UP"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done; }
trap cleanup EXIT

# --- 证书:CN/SAN 都要是 demo.local,因为 base_url 的主机名就是验证书的那把尺 --------------
if ! openssl x509 -checkend 864000 -noout -in "$RUN/demo.local.crt" >/dev/null 2>&1; then
  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$RUN/demo.local.key" -out "$RUN/demo.local.crt" -days 30 \
    -subj "/CN=demo.local" -addext "subjectAltName=DNS:demo.local" >/dev/null 2>&1
fi
ABS=$(cd "$RUN" && pwd)
want "有一张 demo.local 的证书" "$([ -s "$RUN/demo.local.crt" ] && echo yes)" "yes"

# --- 流式上游:第一个事件 0.4 s、第二个 3.4 s,早到的那一口就是「没有攒完再转发」 ----------
python3 - "$UP_PORT" <<'PY' > "$RUN/up.log" 2>&1 & UP=$!
import sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_POST(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        for tag, wait in ((b"p1", 0.4), (b"p2", 3.0)):
            body = b"data: " + tag + b"\n\n"
            self.wfile.write(b"%x\r\n" % len(body) + body + b"\r\n")
            self.wfile.flush()
            time.sleep(wait)
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()
    def do_GET(self):
        self.send_response(200); self.send_header("Content-Length", "2")
        self.end_headers(); self.wfile.write(b"up")
    def log_message(self, *a):
        pass
ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
sleep 1

# --- 源站:同一个上游,两个监听口,只差 h2 -------------------------------------------------
cat > "$RUN/origin.yaml" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: $ABS/origin.pid
  access_log:
    file: $ABS/origin-access.log
    format: text
listen:
  - id: h2
    addr: 127.0.0.1:$H2_PORT
    tls:
      cert: $ABS/demo.local.crt
      key: $ABS/demo.local.key
  - id: h1
    addr: 127.0.0.1:$H1_PORT
    tls:
      cert: $ABS/demo.local.crt
      key: $ABS/demo.local.key
      h2: false
upstreams:
  up:
    servers: ["127.0.0.1:$UP_PORT"]
    health_check:
      path: /
      interval: 1s
      rise: 1
      fall: 3
sites:
  - name: origin
    server_names: [demo.local, h2ai.test, h1ai.test]
    listen: [h2, h1]
    locations:
      - path: /v1/
        upstream: up
        proxy_headers: true
YAML
$BIN run -c "$RUN/origin.yaml" > "$RUN/origin.log" 2>&1 & ORIGIN=$!
for _ in $(seq 80); do
  [ "$(curl -k -sS -m 2 -o /dev/null -w '%{http_code}' -H 'Host: demo.local' "https://127.0.0.1:$H2_PORT/v1/")" = 200 ] && break
  sleep 0.25
done
want "源站的 h2 口确实谈成了 h2" \
  "$(curl -k -sS -m 5 --http2 -o /dev/null -w '%{http_version}' -H 'Host: demo.local' "https://127.0.0.1:$H2_PORT/v1/")" "2"
want "源站的 h1 口只给 h1" \
  "$(curl -k -sS -m 5 --http2 -o /dev/null -w '%{http_version}' -H 'Host: demo.local' "https://127.0.0.1:$H1_PORT/v1/")" "1.1"

# --- 前面:ai_proxy 的两个站点,分别指向两个口;证书走 OpenSSL 的默认信任路径 ---------------
cat > "$RUN/front.yaml" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: $ABS/front.pid
  admin:
    listen: 127.0.0.1:$ADMIN
    password: aih2-pass
listen:
  - id: web
    addr: 127.0.0.1:$WEB
sites:
  - name: viacurve
    server_names: [h2ai.test]
    listen: [web]
    locations:
      - path: /openai
        ai_proxy:
          base_url: https://demo.local:$H2_PORT/v1
  - name: viacurve-h1
    server_names: [h1ai.test]
    listen: [web]
    locations:
      - path: /openai
        ai_proxy:
          base_url: https://demo.local:$H1_PORT/v1
YAML
# 源站解析:base_url 的主机名要能解析,而证书只签给 demo.local。
grep -q " demo.local$" /etc/hosts 2>/dev/null || echo "127.0.0.1 demo.local" >> /etc/hosts
SSL_CERT_FILE="$ABS/demo.local.crt" $BIN run -c "$RUN/front.yaml" > "$RUN/front.log" 2>&1 & ORB=$!
for _ in $(seq 80); do
  [ "$(curl -sS -m 2 -o /dev/null -w '%{http_code}' -H 'Host: h2ai.test' "http://127.0.0.1:$WEB/openai/models")" != 000 ] && break
  sleep 0.25
done

stream() {
  python3 - "$1" <<'PY'
import sys, time, http.client
host = sys.argv[1]
c = http.client.HTTPConnection("127.0.0.1", 19446, timeout=15)
t0 = time.monotonic()
c.request("POST", "/openai/chat/completions", body=b'{"model":"m","stream":true}',
          headers={"Host": host, "Content-Type": "application/json"})
r = c.getresponse()
first, buf = None, b""
while True:
    b = r.read(1)
    if not b:
        break
    if first is None:
        first = time.monotonic() - t0
    buf += b
    if b"p2" in buf:
        break
print(f"{(first or 0):.1f}|{buf.decode(errors='replace').strip()}")
PY
}
log_line() { grep "$1" "$RUN/origin-access.log" 2>/dev/null | tail -1; }

H2_OUT=$(stream h2ai.test)
H2_T=${H2_OUT%%|*}
H2_BODY=${H2_OUT#*|}
want "h2 这一跳的流式正文完整" "$H2_BODY" "data: p1

data: p2"
want "第一个事件没有等满整段(早于 2 s 到达)" "$(python3 -c "print('early' if float('$H2_T') < 2.0 else 'late $H2_T')")" "early"
has "源站的访问日志说这一跳是 HTTP/2.0" "$(log_line 'chat/completions')" "POST /v1/chat/completions HTTP/2.0"

H1_OUT=$(stream h1ai.test)
H1_T=${H1_OUT%%|*}
H1_BODY=${H1_OUT#*|}
want "网关不接 h2 时正文照样完整" "$H1_BODY" "data: p1

data: p2"
want "回退那一跳也没有攒完再转发" "$(python3 -c "print('early' if float('$H1_T') < 2.0 else 'late $H1_T')")" "early"
has "源站的访问日志说回退那一跳是 HTTP/1.1" "$(log_line 'chat/completions')" "POST /v1/chat/completions HTTP/1.1"

want "前面没有报回源错误" "$(grep -c "upstream error\|502 Bad Gateway" "$RUN/front.log")" "0"

echo
if [ "${#fails[@]}" -eq 0 ]; then
  printf '%d checks passed, 0 failed\n' "$pass"
else
  printf '%d passed, %d failed:\n' "$pass" "${#fails[@]}"
  for f in "${fails[@]}"; do printf ' - %s\n' "$f"; done
  exit 1
fi
