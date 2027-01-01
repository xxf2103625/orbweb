#!/usr/bin/env bash
# `ai_proxy.transport: mcp` 的端到端检查:两种传输的答话形状、进门查的方法与 Accept、
# POST→SSE 与 GET→SSE 两种流式透传、会话头透传,以及「客户端密钥不该出现在上游收到的头里」。
# Run from the project root: bash tmp/mcp_check.sh
#
# 单测验的是形状(rpc_error 的字段、accepts 的口径),这里验的是只有真跑一遍才知道的事:
# 被拒的请求一个字节都不该打到上游;SSE 要提前转发而不是整包缓冲;openai 那一条的答话形状
# 不能被 mcp 这一条带跑。
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=${BIN:-target/debug/orbweb}
RUN=$(mktemp -d "${TMPDIR:-/tmp}/orbweb-mcp.XXXXXXXX") || exit 1
CFG=$RUN/mcp.yaml
read -r WEB_PORT UP_PORT ADMIN_PORT < <(python3 - <<'PY'
import socket
socks = [socket.socket() for _ in range(3)]
for s in socks:
    s.bind(("127.0.0.1", 0))
print(*(s.getsockname()[1] for s in socks))
PY
)
BASE=http://127.0.0.1:$WEB_PORT
CLIENT_KEY=sk-mcp-client-9999
UPSTREAM_KEY=sk-mcp-upstream-1111
SEEN=$RUN/seen.jsonl
PASS=0
FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  BAD  %s: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1 ($2)" || bad "$1" "期望 $3,实得 $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "没找到 '$3':$(printf '%s' "$2" | tr '\n' '|' | head -c 200)";; esac; }
hasnt(){ case "$2" in *"$3"*) bad "$1" "不该出现 '$3'";; *) ok "$1";; esac; }
seen() { [ -f "$SEEN" ] && wc -l < "$SEEN" | tr -d ' ' || echo 0; }

# 上游:一个最小的 MCP 服务端形状。POST 的答话按请求里的标记决定是 JSON 还是一条 SSE 流,
# GET 永远是一条流;收到的每一条记进 seen.jsonl。
cat > "$RUN/up.py" <<'PY'
import http.server, json, os, socket, time

PORT = int(os.environ["UP_PORT"])
SEEN = os.environ["SEEN"]


class S(http.server.ThreadingHTTPServer):
    # localhost 在这个机器上解析出 ::1 与 127.0.0.1 两个地址,域名后端就是两个后端。桩件必须
    # 双栈监听,否则一半的请求会打到没人听的那个地址上,得到 502 —— 那是夹具的错,不是网关的。
    address_family = socket.AF_INET6

    def server_bind(self):
        self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        http.server.HTTPServer.server_bind(self)


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def note(self, body=""):
        with open(SEEN, "a") as f:
            f.write(json.dumps({
                "method": self.command,
                "path": self.path,
                "auth": self.headers.get("Authorization"),
                "accept": self.headers.get("Accept"),
                "session": self.headers.get("Mcp-Session-Id"),
                "body": body,
            }) + "\n")

    def stream(self, n=2):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        for i in range(n):
            self.wfile.write(b"event: message\ndata: {\"seq\": %d}\n\n" % i)
            self.wfile.flush()
            time.sleep(0.2)
        self.close_connection = True

    def do_GET(self):
        self.note()
        self.stream()

    def do_DELETE(self):
        self.note()
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n).decode()
        self.note(raw)
        if '"stream"' in raw:
            self.stream()
            return
        body = ('{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18",'
                '"serverInfo":{"name":"stub","version":"0"}}}').encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Mcp-Session-Id", "sess-77")
        self.end_headers()
        self.wfile.write(body)


S(("::", PORT), H).serve_forever()
PY

cat > "$CFG" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: $RUN/orbweb.pid
  upgrade_sock: $RUN/orbweb.sock
  error_log: $RUN/error.log
  admin:
    listen: 127.0.0.1:$ADMIN_PORT
    password: mcp-check-pass

listen:
  - id: web
    addr: 127.0.0.1:$WEB_PORT

sites:
  - name: mcp
    server_names: [mcp.test]
    listen: [web]
    locations:
      - path: /mcp/
        read_timeout: 30s
        ai_proxy:
          transport: mcp
          base_url: http://localhost:$UP_PORT/rpc
          upstream_api_key_env: ORBWEB_MCP_UP_KEY
          client_api_key_env: ORBWEB_MCP_CLIENT_KEY
      # 同一段配置旁边留一条 openai 的:验「答话形状是按 location 选的,不是全局换了」
      - path: /v1/
        ai_proxy:
          base_url: http://localhost:$UP_PORT/v1
          upstream_api_key_env: ORBWEB_MCP_UP_KEY
          client_api_key_env: ORBWEB_MCP_CLIENT_KEY
YAML

UP_PORT=$UP_PORT SEEN=$SEEN python3 "$RUN/up.py" > "$RUN/up.log" 2>&1 & UP=$!
export ORBWEB_MCP_UP_KEY=$UPSTREAM_KEY ORBWEB_MCP_CLIENT_KEY=$CLIENT_KEY
$BIN run -c "$CFG" > "$RUN/run.log" 2>&1 & ORB=$!
cleanup() { kill "$ORB" "$UP" 2>/dev/null; wait 2>/dev/null; }
trap cleanup EXIT
for _ in $(seq 80); do
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Host: mcp.test" \
    -H "Authorization: Bearer $CLIENT_KEY" -H 'Accept: application/json, text/event-stream' \
    -X POST -d '{"jsonrpc":"2.0","id":1,"method":"ping"}' "$BASE/mcp/" 2>/dev/null)
  [ "$code" = "200" ] && break
  sleep 0.25
done

RPC_ACCEPT='Accept: application/json, text/event-stream'
KEY="Authorization: Bearer $CLIENT_KEY"

# --- 正常一发:去前缀映射 + 密钥替换 + 会话头透传 ------------------------------
before=$(seen)
out=$(curl -sS -m 10 -i -H "Host: mcp.test" -H "$KEY" -H "$RPC_ACCEPT" \
  -H 'Mcp-Session-Id: sess-77' -X POST -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  "$BASE/mcp/" 2>/dev/null | tr -d '\r' | tr 'A-Z' 'a-z')
has "a POST reaches the endpoint" "$out" '"result"'
has "and the upstream's session header comes back" "$out" "mcp-session-id: sess-77"
hasnt "the openai error shape is nowhere here" "$out" "invalid_request_error"
tail -1 "$SEEN" > "$RUN/last.json"
has "上游收到的是 base_url 的前缀" "$(cat "$RUN/last.json")" '/rpc'
has "上游收到的是上游密钥" "$(cat "$RUN/last.json")" "$UPSTREAM_KEY"
hasnt "客户端密钥没到上游" "$(cat "$RUN/last.json")" "$CLIENT_KEY"
has "客户端的 Accept 原样透传" "$(cat "$RUN/last.json")" "text/event-stream"

# --- 密钥不对:401,正文是 JSON-RPC --------------------------------------------
before=$(seen)
out=$(curl -sS -m 10 -i -H "Host: mcp.test" -H "Authorization: Bearer wrong" -H "$RPC_ACCEPT" \
  -X POST -d '{"jsonrpc":"2.0","id":2,"method":"initialize"}' "$BASE/mcp/" 2>/dev/null \
  | tr -d '\r' | tr 'A-Z' 'a-z')
want "一个错的密钥是 401" "$(printf '%s' "$out" | head -1 | cut -d' ' -f2)" "401"
has "正文是 JSON-RPC 那一族" "$out" '"jsonrpc":"2.0"'
has "带 -32001" "$out" '"code":-32001'
hasnt "不是 OpenAI 的 error 形状" "$out" "invalid_request_error"
want "被拒的请求一个字节都没到上游" "$(seen)" "$before"

# --- Accept 不合:406 ----------------------------------------------------------
before=$(seen)
out=$(curl -sS -m 10 -i -H "Host: mcp.test" -H "$KEY" -H 'Accept: application/json' \
  -X POST -d '{"jsonrpc":"2.0","id":3,"method":"tools/list"}' "$BASE/mcp/" 2>/dev/null \
  | tr -d '\r' | tr 'A-Z' 'a-z')
want "只吃 JSON 的 POST 是 406" "$(printf '%s' "$out" | head -1 | cut -d' ' -f2)" "406"
has "406 的正文也是 JSON-RPC" "$out" '"code":-32600'
want "406 也没到上游" "$(seen)" "$before"
# 通配算数:同一发换成 */* 就该过。
out=$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H "Host: mcp.test" -H "$KEY" -H 'Accept: */*' \
  -X POST -d '{"jsonrpc":"2.0","id":4,"method":"tools/list"}' "$BASE/mcp/" 2>/dev/null)
want "Accept 写成 */* 算数" "$out" "200"

# --- 方法不合:405 带 Allow ----------------------------------------------------
before=$(seen)
out=$(curl -sS -m 10 -i -H "Host: mcp.test" -H "$KEY" -X PUT -d '{}' "$BASE/mcp/" 2>/dev/null \
  | tr -d '\r' | tr 'A-Z' 'a-z')
want "PUT 是 405" "$(printf '%s' "$out" | head -1 | cut -d' ' -f2)" "405"
has "405 说清楚收哪些方法" "$out" "allow: get, post, delete"
want "405 也没到上游" "$(seen)" "$before"

# --- 两种流式:POST 的答话是流,GET 本身就是流 ---------------------------------
t0=$(python3 -c "import time;print(time.time())")
out=$(curl -sS -m 10 -N -H "Host: mcp.test" -H "$KEY" -H "$RPC_ACCEPT" -X POST \
  -d '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"stream":true}}' "$BASE/mcp/" 2>/dev/null)
t1=$(python3 -c "import time;print(time.time() - $t0)")
has "POST 的 SSE 答话两条都到了" "$out" '"seq": 1'
want "两条事件之间的间隔留着(不整包缓冲)" "$(python3 -c "print('yes' if $t1 >= 0.2 else 'no')")" "yes"

out=$(curl -sS -m 10 -N -i -H "Host: mcp.test" -H "$KEY" -H 'Accept: text/event-stream' \
  "$BASE/mcp/" 2>/dev/null | tr -d '\r' | tr 'A-Z' 'a-z')
has "GET 的读流照转" "$out" "content-type: text/event-stream"
has "GET 的流两条事件都在" "$out" '"seq": 1'

# --- DELETE:结束会话,原样透传 ------------------------------------------------
out=$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H "Host: mcp.test" -H "$KEY" \
  -H 'Mcp-Session-Id: sess-77' -X DELETE "$BASE/mcp/" 2>/dev/null)
want "DELETE 是 200" "$out" "200"
has "会话头到了上游" "$(tail -1 "$SEEN")" 'sess-77'

# --- 旁边那条 openai 的答话形状没被带跑 ----------------------------------------
out=$(curl -sS -m 10 -i -H "Host: mcp.test" -H "Authorization: Bearer wrong" \
  -H 'Content-Type: application/json' -X POST -d '{"model":"x"}' "$BASE/v1/chat/completions" \
  2>/dev/null | tr -d '\r' | tr 'A-Z' 'a-z')
has "openai 那一条还是 OpenAI 的形状" "$out" "invalid_request_error"
hasnt "openai 那一条不写 jsonrpc" "$out" '"jsonrpc"'

# --- check 该出声的那条 --------------------------------------------------------
cat > "$RUN/bad-transport.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:$ADMIN_PORT
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /mcp/
        ai_proxy:
          transport: streamable
          base_url: https://mcp.example.com/rpc
YAML
out=$($BIN check -c "$RUN/bad-transport.yaml" 2>&1)
has "写错的 transport 被拒" "$out" "unknown variant"

printf '\n%d checks, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || exit 1
