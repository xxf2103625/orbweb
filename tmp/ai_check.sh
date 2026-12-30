#!/usr/bin/env bash
# `ai_proxy` 的端到端检查:闸门、凭据替换、去前缀映射、流式提前转发、失败路径与「不重试」。
#
# 单测能管住形状(401 的响应体、去前缀的接缝、缺值不退化),管不住的是这几件只有真跑一遍才知道的事:
# 被拒的请求**一个字节都不该**打到上游(否则按 token 计费的网关等于对外开放);客户端的密钥不该出现在
# 上游收到的头里,也不该出现在访问日志与错误日志里;流式响应必须提前转发而不是整包缓冲;上游静默、
# 途中掐断、客户端提前走这三种失败都不许重试(合成池 `retries: 0`),而且响应已经开始之后不许伪造
# 错误体或成功结尾。
#
# 约定同 tmp/ 里其余夹具:只在本地与测试机跑,不入库。跑法:`./tmp/ai_check.sh`(容器里
# `BIN=/target-linux/release/orbweb ./tmp/ai_check.sh`)。
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=${BIN:-target/debug/orbweb}
RUN=$(mktemp -d "${TMPDIR:-/tmp}/orbweb-ai.XXXXXXXX") || exit 1
CFG=$RUN/ai.yaml
read -r WEB_PORT UP_PORT ADMIN_PORT < <(python3 - <<'PY'
import socket
socks = [socket.socket() for _ in range(3)]
for s in socks:
    s.bind(("127.0.0.1", 0))
print(*(s.getsockname()[1] for s in socks))
PY
)
BASE=http://127.0.0.1:$WEB_PORT
ADMIN=http://127.0.0.1:$ADMIN_PORT
ADMIN_AUTH='Authorization: Bearer ai-check-pass'
CLIENT_KEY=sk-client-gateway-5678
UPSTREAM_KEY=sk-upstream-secret-1234
RUN_LOG=$RUN/run.log
SEEN=$RUN/seen.jsonl
PASS=0
FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  BAD  %s: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1 ($2)" || bad "$1" "期望 $3,实得 $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "没找到 '$3':$2";; esac; }
hasnt(){ case "$2" in *"$3"*) bad "$1" "不该出现 '$3':$2";; *) ok "$1";; esac; }
att()  { curl -sS -m 5 -H "$ADMIN_AUTH" "$ADMIN/metrics" 2>/dev/null | awk -v u="$AI_UPSTREAM" '$0 ~ "upstream_attempts_total" && $0 ~ u {print $NF}'; }
# 两个站点的合成池都要算进来:透传那个站点的请求走 `ai#relay#0`,只数 `ai#ai#0` 会对不上账。
att_all() { curl -sS -m 5 -H "$ADMIN_AUTH" "$ADMIN/metrics" 2>/dev/null | awk '/^orbweb_upstream_attempts_total\{upstream="ai#/ {s += $NF} END {print s+0}'; }

# 上游:按路径分四种形态(正常 / 静默 / 流到一半掐断 / 慢慢流),并把收到的每一条记进 seen.jsonl。
cat > "$RUN/up.py" <<PY
import http.server, json, socket, sys, time
PORT, SEEN = $UP_PORT, "$SEEN"

class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def note(self):
        n = int(self.headers.get("Content-Length") or 0)
        self.rfile.read(n)
        with open(SEEN, "a") as f:
            f.write(json.dumps({"path": self.path, "auth": self.headers.get("Authorization")}) + "\n")

    def chunk(self, payload):
        # 自己写 chunked 帧:不写结束块就是「半途掐断」,写了才是正常收尾 —— 这两种都要能造出来。
        self.wfile.write(b"%x\r\n" % len(payload) + payload + b"\r\n")
        self.wfile.flush()

    def stream_head(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()

    def do_POST(self):
        self.note()
        if self.path.startswith("/v1/silent"):
            time.sleep(8.0)                      # 直到网关的 read_timeout
            self.send_error(500, "too late")
            self.close_connection = True
            return
        if self.path.startswith("/v1/abort"):
            self.stream_head()
            self.chunk(b"data: first\n\n")
            time.sleep(0.3)
            # 不能 self.connection.close():python 的 makefile 还拽着 fd,FIN 发不出去,直连都会挂到
            # 超时(测出来的是夹具的洞)。让 finish() 去关,不写结束块 —— 这就是「途中断流」。
            self.close_connection = True
            return
        if self.path.startswith("/v1/slow"):
            self.stream_head()
            try:
                for i in range(8):
                    self.chunk(("data: e%d\n\n" % i).encode())
                    time.sleep(0.4)
            except Exception:
                return
            self.close_connection = True
            return
        # 其余的 POST 一律走 SSE:测的是「第一个事件不等第二个」,响应体形状本身在闸门那几条里看。
        self.stream_head()
        self.chunk(b"data: first\n\n")
        # 第二个事件晚到:第一个字节必须已经交出去。间隔要明显小于 location 上的 read_timeout(2s),
        # 否则测的是超时而不是缓冲。
        time.sleep(1.0)
        self.chunk(b"data: second\n\n")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()
        self.close_connection = True

    def do_GET(self):
        self.note()
        out = json.dumps({"path": self.path, "auth": self.headers.get("Authorization")}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *a):
        pass


class Dual(http.server.ThreadingHTTPServer):
    # localhost 有两个地址(::1 与 127.0.0.1),域名后端的双栈就是这个语义:两个地址两个后端。
    # 上游只绑一种,网关就会对着另一种 ConnectRefused —— 那测的是夹具的洞。(这里别写反引号:
    # 这个 heredoc 要展开端口号,反引号会被当成命令替换执行掉。)
    address_family = socket.AF_INET6
    daemon_threads = True

    def server_bind(self):
        self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        http.server.HTTPServer.server_bind(self)


Dual(("::", PORT), H).serve_forever()
PY
python3 "$RUN/up.py" > "$RUN/up.log" 2>&1 &
UPID=$!
trap 'kill $UPID 2>/dev/null; [ -n "${GW:-}" ] && kill "$GW" 2>/dev/null' EXIT
sleep 1

cat > "$CFG" <<YAML
server:
  threads: 4
  daemon: false
  pid_file: $RUN/orbweb.pid
  admin:
    listen: 127.0.0.1:$ADMIN_PORT
    password: ai-check-pass
listen:
  - id: web
    addr: 127.0.0.1:$WEB_PORT
sites:
  - name: ai
    server_names: [ai.test]
    listen: [web]
    locations:
      - path: /openai
        read_timeout: 2s
        ai_proxy:
          base_url: http://localhost:$UP_PORT/v1
          upstream_api_key_env: AI_UP_KEY
          client_api_key_env: AI_CLIENT_KEY
  - name: relay
    server_names: [relay.test]
    listen: [web]
    locations:
      - path: /openai
        ai_proxy:
          base_url: http://localhost:$UP_PORT/v1
  # 挂在 /v1 上而 base_url 不带前缀:路径要原样到上游(OpenAI 的 /v1 是客户端带来的)
  - name: mount
    server_names: [mount.test]
    listen: [web]
    locations:
      - path: /v1
        ai_proxy:
          base_url: http://localhost:$UP_PORT
YAML

AI_UP_KEY=$UPSTREAM_KEY AI_CLIENT_KEY=$CLIENT_KEY "$BIN" run -c "$CFG" > "$RUN_LOG" 2>&1 &
GW=$!
AI_UPSTREAM='ai#ai#0'
H='Host: ai.test'
K="Authorization: Bearer $CLIENT_KEY"
# 等到闸门真的回 401 再开测:那正是第一条断言要的答复,拿到它就说明站点表与网关都装好了。
# 固定 sleep 在忙机器上会不够,而那时第一条报的是 000,读起来像网关根本没起来。
for _ in $(seq 80); do
  [ "$(curl -sS -m 2 -o /dev/null -w '%{http_code}' -H "$H" "$BASE/openai/models" 2>/dev/null)" = 401 ] && break
  sleep 0.25
done

echo "== 1) 闸门:没有 Authorization / 密钥不对"
code=$(curl -sS -m 10 -o "$RUN/r1" -w '%{http_code}' -H "$H" "$BASE/openai/models")
want "无 Authorization 回 401" "$code" "401"
ctype=$(curl -sS -m 10 -o /dev/null -w '%{content_type}' -H "$H" "$BASE/openai/models")
has "错误体是 JSON" "$ctype" "application/json"
body=$(cat "$RUN/r1")
has "错误体是 OpenAI 的 error 形状" "$body" '"code":"invalid_api_key"'
code=$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H "$H" -H 'Authorization: Bearer wrong' "$BASE/openai/chat/completions")
want "密钥不对也回 401" "$code" "401"
[ -f "$SEEN" ] && bad "被拒的请求不该打到上游" "上游记到 $(wc -l < "$SEEN") 条" || ok "被拒的请求上游零请求"

echo "== 2) 凭据替换与去前缀映射"
curl -sS -m 10 -o "$RUN/r2" -H "$H" -H "$K" -H 'Content-Type: application/json' \
  -d '{"model":"m"}' "$BASE/openai/chat/completions?x=1" > /dev/null
first=$(head -1 "$SEEN" 2>/dev/null)
has "上游收到的是网关的凭据" "$first" "$UPSTREAM_KEY"
hasnt "客户端那一份没被转给上游" "$first" "$CLIENT_KEY"
has "路径去前缀换成 base_url 的前缀,query 原样" "$first" '/v1/chat/completions?x=1'
hasnt "不会叠成 /v1/v1" "$first" "/v1/v1"

# `base_url` 不写前缀 = 不改写:客户端打什么,上游收什么。
before_seen=$(wc -l < "$SEEN" | tr -d ' ')
curl -sS -m 10 -o /dev/null -H 'Host: mount.test' -H 'Content-Type: application/json' \
  -d '{"model":"m"}' "$BASE/v1/embeddings?y=2" > /dev/null
seen=$(sed -n "$((before_seen + 1))p" "$SEEN" 2>/dev/null)
has "base_url 不带前缀时路径原样转发" "$seen" '/v1/embeddings?y=2'
hasnt "命中的本地前缀没有被剥掉" "$seen" "POST /embeddings"

echo "== 3) 流式提前转发(上游在第二个事件前睡 1 秒)"
times=$(curl -sS -m 20 -N -o "$RUN/r3" -w '%{time_starttransfer} %{time_total}' -H "$H" -H "$K" \
  -H 'Content-Type: application/json' -d '{"model":"m","stream":true}' "$BASE/openai/chat/completions")
read -r ttfb total <<< "$times"
fast=$(python3 -c "print('yes' if $ttfb < 0.5 else 'no')")
want "第一个事件不等第二个就交出去" "$fast" "yes"
slow=$(python3 -c "print('yes' if $total >= 1.0 else 'no')")
want "整条流仍然跑满上游的节奏" "$slow" "yes"
body=$(cat "$RUN/r3")
has "两个事件都收到" "$body" "data: second"

echo "== 4) 透传模式:客户端自己的密钥原样到上游"
curl -sS -m 10 -o /dev/null -H "Host: relay.test" -H 'Authorization: Bearer sk-from-client' "$BASE/openai/models"
last=$(tail -1 "$SEEN")
has "上游收到客户端那一份" "$last" "Bearer sk-from-client"

echo "== 5) 失败路径一:上游接了连接却静默到 read_timeout"
a0=$(att)
t0=$(python3 -c "import time;print(time.time())")
code=$(curl -sS -m 20 -o "$RUN/r5" -w '%{http_code}' -H "$H" -H "$K" -H 'Content-Type: application/json' \
  -d '{"model":"m"}' "$BASE/openai/silent")
took=$(python3 -c "print('%.1f' % ($(python3 -c "import time;print(time.time())") - $t0))")
want "静默到点回 504" "$code" "504"
near=$(python3 -c "print('yes' if 1.8 <= $took <= 3.5 else 'no')")
want "到点的时间就是 location 上的 read_timeout" "$near" "yes"
a1=$(att)
want "只尝试一次(不重试)" "$((a1 - a0))" "1"
code=$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H "$H" -H "$K" -H 'Content-Type: application/json' \
  -d '{"model":"m"}' "$BASE/openai/chat/completions")
want "静默之后同一站点还能用" "$code" "200"

echo "== 6) 失败路径二:流式途中上游掐断"
a2=$(att)
code=$(curl -sS -m 20 -N -o "$RUN/r6" -w '%{http_code}' -H "$H" -H "$K" -H 'Content-Type: application/json' \
  -d '{"model":"m","stream":true}' "$BASE/openai/abort")
a3=$(att)
want "断流回的是已经写出去的 200" "$code" "200"
want "只尝试一次(不重试)" "$((a3 - a2))" "1"
body=$(cat "$RUN/r6")
has "客户端拿到上游真发过的那点" "$body" "data: first"
hasnt "不伪造成功结尾,也不接一个 JSON 错误体" "$body" "[DONE]"
hasnt "同上(error 形状)" "$body" '"error"'
logs=$(tail -40 "$RUN_LOG")
has "真实原因写进日志" "$logs" "prematurely closed without the termination chunk"

echo "== 7) 失败路径三:客户端提前取消"
a4=$(att)
curl -sS -m 20 -N --max-time 1 -o "$RUN/r7" -H "$H" -H "$K" -H 'Content-Type: application/json' \
  -d '{"model":"m","stream":true}' "$BASE/openai/slow" > /dev/null 2>&1
bytes=$(wc -c < "$RUN/r7" | tr -d ' ')
[ "$bytes" -gt 0 ] && ok "取消前客户端收到 $bytes 字节" || bad "取消前该收到东西" "0 字节"
sleep 2
a5=$(att)
want "只尝试一次(不重试)" "$((a5 - a4))" "1"
kill -0 "$GW" 2>/dev/null && ok "网关进程存活" || bad "网关进程存活" "进程没了"
code=$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H "$H" -H "$K" -H 'Content-Type: application/json' \
  -d '{"model":"m"}' "$BASE/openai/chat/completions")
want "取消之后仍然正常" "$code" "200"

echo "== 8) 总账与泄漏"
seen=$(wc -l < "$SEEN" | tr -d ' ')
want "到达上游几条就尝试几次" "$(att_all)" "$seen"
want "整轮没有一次重试" "$(grep -c 'retry: true' "$RUN_LOG")" "0"
leak=$(grep -cE "$UPSTREAM_KEY|$CLIENT_KEY" "$RUN_LOG")
want "日志里 grep 不到两把密钥的值" "$leak" "0"
details=$(curl -sS -m 5 -H "$ADMIN_AUTH" "$ADMIN/readyz/details")
has "管理口把合成的池报成这个站点的上游" "$details" "$AI_UPSTREAM"
# `base_url` 的主机是域名,所以这个合成池就是「域名后端」:三条 DNS 指标都要有,地址年龄要从零起算。
dns=$(curl -sS -m 5 -H "$ADMIN_AUTH" "$ADMIN/metrics" | grep "^orbweb_dns_")
has "域名后端报出在用的地址数" "$dns" "orbweb_dns_backend_addresses{upstream=\"$AI_UPSTREAM\"}"
has "域名后端报出地址年龄" "$dns" "orbweb_dns_address_age_seconds{upstream=\"$AI_UPSTREAM\"}"
has "域名后端报出解析失败次数" "$dns" "orbweb_dns_failures_total{upstream=\"$AI_UPSTREAM\"} 0"

printf '\n%d ok, %d bad\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || exit 1
