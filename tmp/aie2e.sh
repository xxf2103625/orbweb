#!/bin/bash
# ai_proxy 端到端:闸门 / 凭据替换 / 去前缀 / SSE 提前转发 / 不重试。
set -u
BIN=${BIN:-/target-linux/release/orbweb}
D=/work/aie2e
rm -rf "$D"; mkdir -p "$D"
WEB=$(python3 -c 'import socket;s=socket.socket();s.bind(("",0));print(s.getsockname()[1]);s.close()')
UP=$(python3 -c 'import socket;s=socket.socket();s.bind(("",0));print(s.getsockname()[1]);s.close()')
ADM=$(python3 -c 'import socket;s=socket.socket();s.bind(("",0));print(s.getsockname()[1]);s.close()')

cat > "$D/up.py" <<PY
import http.server, json, socket, sys, time
PORT = $UP
seen = []
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n)
        seen.append({"path": self.path, "auth": self.headers.get("Authorization"), "body": body.decode()})
        with open("$D/seen.jsonl", "a") as f:
            f.write(json.dumps(seen[-1]) + "\n")
        if "stream" in body.decode():
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.close_connection = True
            self.end_headers()
            self.wfile.write(b"data: first\n\n"); self.wfile.flush()
            time.sleep(2.0)
            self.wfile.write(b"data: second\n\n"); self.wfile.flush()
            self.close_connection = True
            return
        out = json.dumps({"auth": self.headers.get("Authorization"), "path": self.path}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)
    def do_GET(self):
        out = json.dumps({"path": self.path, "auth": self.headers.get("Authorization")}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)
    def log_message(self, *a):
        pass
class Dual(http.server.ThreadingHTTPServer):
    # `localhost` 在这个容器里有两个地址,`::1` 排在前面 —— 上游必须两种都接,
    # 否则测出来的是夹具的洞而不是网关的行为。
    address_family = socket.AF_INET6
    daemon_threads = True

    def server_bind(self):
        self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        http.server.HTTPServer.server_bind(self)


Dual(("::", PORT), H).serve_forever()
PY
python3 "$D/up.py" > "$D/up.log" 2>&1 &
UPID=$!
sleep 1
trap 'kill $UPID 2>/dev/null' EXIT

cat > "$D/orbweb.yaml" <<YAML
server:
  threads: 4
  daemon: false
  pid_file: $D/orbweb.pid
  admin:
    listen: 127.0.0.1:$ADM
    password: metrics-read-please-1
listen:
  - id: web
    addr: 127.0.0.1:$WEB
sites:
  - name: ai
    server_names: [ai.test]
    listen: [web]
    locations:
      - path: /openai/
        read_timeout: 20s
        ai_proxy:
          base_url: http://localhost:$UP/v1
          upstream_api_key_env: AI_UP_KEY
          client_api_key_env: AI_CLIENT_KEY
  - name: relay
    server_names: [relay.test]
    listen: [web]
    locations:
      - path: /openai/
        ai_proxy:
          base_url: http://localhost:$UP/v1
YAML

cd "$D"
AI_UP_KEY='sk-upstream-secret-1234' AI_CLIENT_KEY='sk-client-gateway-5678' \
  "$BIN" run -c "$D/orbweb.yaml" > "$D/run.log" 2>&1 &
sleep 3
H="Host: ai.test"
echo "== 1) 没有 Authorization"
curl -sS -o "$D/r1" -w '%{http_code} %{content_type}\n' -H "$H" "http://127.0.0.1:$WEB/openai/models"
head -c 200 "$D/r1"; echo
echo "== 2) 客户端密钥不对"
curl -sS -o "$D/r2" -w '%{http_code}\n' -H "$H" -H 'Authorization: Bearer wrong' \
  "http://127.0.0.1:$WEB/openai/chat/completions"
head -c 200 "$D/r2"; echo
echo "== 3) 上游一条都没收到?"
test -f "$D/seen.jsonl" && echo "NO — 上游被打了" || echo "YES 上游零请求"
echo "== 4) 对密钥:路径与凭据"
curl -sS -H "$H" -H 'Authorization: Bearer sk-client-gateway-5678' -H 'Content-Type: application/json' \
  -d '{"model":"m"}' "http://127.0.0.1:$WEB/openai/chat/completions?x=1"; echo
echo "== 5) SSE 第一个字节的时刻(上游在第二个事件前睡 2 秒)"
curl -sS -N -o "$D/r5" -w 'starttransfer=%{time_starttransfer} total=%{time_total}\n' \
  -H "$H" -H 'Authorization: Bearer sk-client-gateway-5678' -H 'Content-Type: application/json' \
  -d '{"model":"m","stream":true}' "http://127.0.0.1:$WEB/openai/chat/completions"
cat "$D/r5"
echo "== 6) 透传模式:客户端自己的密钥原样到上游"
curl -sS -H "Host: relay.test" -H 'Authorization: Bearer sk-from-client' \
  "http://127.0.0.1:$WEB/openai/models"; echo
echo "== 7) 上游实际收到的(逐条)"
cat "$D/seen.jsonl"
echo "== 8) 不重试:请求数与上游尝试数"
curl -sS -H "Authorization: Bearer metrics-read-please-1" "http://127.0.0.1:$ADM/metrics" | grep -E 'upstream_(attempts|requests|duration)_total' | grep -v '^#' | head -8
echo "== 9) 日志与错误体里不许出现 Bearer 的值"
grep -c 'sk-upstream-secret-1234\|sk-client-gateway-5678' "$D/run.log" || echo "日志里没有密钥"
