#!/usr/bin/env bash
# 停机语义的端到端检查:grace_period 是「等有界在途的上限」,空闲与流式都不该把它睡满。
# 慢的这一次由**上游**控制(python 每 0.5 秒挤一块),不用 curl --limit-rate,所以量的是服务端行为。
# 约定同 tmp/ 里其余夹具:只在本地与测试机跑,不入库。
set -u
cd "$(dirname "$0")/.."
BIN=${BIN:-target/debug/orbweb}
PASS=0
FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  BAD  %s\n' "$1"; }
want() { # want <label> <actual> <expected>
  [ "$2" = "$3" ] && ok "$1 ($2)" || bad "$1: 期望 $3,实得 $2"
}
secs() { python3 -c "print('%.2f'%$1)"; }

# 慢上游:/slow?secs=N 每 0.5 秒一块,最后一块带 DONE;/sse 每 0.5 秒一个事件,永不停。
UPSTREAM=$(cat <<'PY'
import http.server, socketserver, time, urllib.parse, sys
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def chunk(self, data):
        # 自己写 chunked 帧:响应必须有明确的结束,否则「请求跑完」这件事由连接关闭决定,
        # 测出来的就是 python 的超时而不是排空的行为。
        self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n"); self.wfile.flush()
    def do_GET(self):
        q = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
        if self.path.startswith("/slow"):
            secs = float(q.get("secs", ["4"])[0])
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            end = time.time() + secs
            try:
                while time.time() < end:
                    self.chunk(b"chunk\n"); time.sleep(0.5)
                self.chunk(b"DONE\n")
                self.wfile.write(b"0\r\n\r\n"); self.wfile.flush()
            except Exception:
                return
            return
        if self.path.startswith("/sse"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            while True:
                try:
                    self.wfile.write(b"event: tick\ndata: now\n\n"); self.wfile.flush()
                except Exception:
                    return
                time.sleep(0.5)
        self.send_response(404); self.send_header("Content-Length", "0"); self.end_headers()
socketserver.ThreadingTCPServer.allow_reuse_address = True
with socketserver.ThreadingTCPServer(("127.0.0.1", int(sys.argv[1])), H) as s:
    s.serve_forever()
PY
)

# start_case <name> <port> <grace> <drain>   -> 设 DIR/PORT/PID/UPPID/ACCESS
start_case() {
  local name="$1" port="$2" grace="$3" drain="$4"
  DIR=$(mktemp -d)
  UPPORT=$((port + 1))
  cat > "$DIR/orbweb.yaml" <<EOF
server:
  threads: 2
  daemon: false
  pid_file: "$DIR/orbweb.pid"
  grace_period: $grace
  shutdown_drain: $drain
  access_log:
    file: "$DIR/access.log"
listen:
  - id: web
    addr: "127.0.0.1:$port"
upstreams:
  slow:
    servers: ["127.0.0.1:$UPPORT"]
    read_timeout: 60s
sites:
  - name: s
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /
        upstream: slow
EOF
  python3 -c "$UPSTREAM" "$UPPORT" >"$DIR/up.log" 2>&1 &
  UPPID=$!
  "$BIN" run -c "$DIR/orbweb.yaml" >"$DIR/run.log" 2>&1 &
  ORBPID=$!
  for _ in $(seq 1 60); do
    curl -s -o /dev/null -m 1 -H 'Host: a.test' "http://127.0.0.1:$port/slow?secs=0" && break
    sleep 0.2
  done
  PORT=$port; ACCESS="$DIR/access.log"
  printf '\n== %s(grace=%s,shutdown_drain=%s)\n' "$name" "$grace" "$drain"
}

stop_and_time() { # SIGTERM 并量到进程退出的时间;设 STOP
  local S E
  kill -0 "$ORBPID" 2>/dev/null || { bad "进程在 SIGTERM 之前就已经不在了"; STOP=nan; return; }
  S=$(python3 -c 'import time;print(time.time())')
  kill -TERM "$ORBPID" 2>/dev/null
  while kill -0 "$ORBPID" 2>/dev/null; do sleep 0.02; done
  E=$(python3 -c 'import time;print(time.time())')
  STOP=$(python3 -c "print('%.2f'%($E-$S))")
  # 进程消失和最后几行日志落盘之间有一瞬,读日志的断言要等它一下,否则夹具会偶发误报。
  sleep 0.3
}

end_case() {
  kill "$ORBPID" 2>/dev/null; kill "$UPPID" 2>/dev/null
  wait "$ORBPID" 2>/dev/null; wait "$UPPID" 2>/dev/null
  rm -rf "$DIR"
}

# 1) 空闲停机:grace 6 秒,但不该睡满 —— 门一开就走,只剩收尾预算。
start_case "空闲停机" 18060 6s 1s
curl -s -m 5 -o /dev/null -H 'Host: a.test' "http://127.0.0.1:$PORT/slow?secs=0.1"
sleep 0.5
stop_and_time
echo "  停机 ${STOP}s(grace 配的是 6s)"
python3 -c "import sys; sys.exit(0 if float('$STOP') < 3.0 else 1)" \
  && ok "空闲停机不用满 grace(${STOP}s < 3s)" \
  || bad "空闲停机 ${STOP}s,没有提前离开 grace"
if grep -q "Grace period ends early" "$DIR/run.log"; then
  ok "日志里有「提前离开 grace期」"
else
  bad "日志里没有提前离开的痕迹"
  echo "  --- run.log 里的 shutdown 痕迹:"; grep -inE "grace|SIGTERM|Broadcast" "$DIR/run.log" | tail -6
fi
lines=$(wc -l < "$ACCESS" 2>/dev/null | tr -d ' ')
want "停机后访问行不丢" "$([ "$lines" -ge 1 ] && echo yes || echo no)" "yes"
# 空闲的那次停机没有东西可等,门一开始就是开的 —— 开着的门不该有「等在这里」那行。
want "空闲停机连理由都不必说(门一开始就开着)" \
  "$(grep -c '排空门:等在这里' "$DIR/run.log")" "0"
grep -qE 'Grace period ends early.*after [0-9]' "$DIR/run.log" \
  && ok "grace 那行带上等了多久" \
  || bad "grace 那行没带时长" "$(grep 'Grace period' "$DIR/run.log" | head -2)"
end_case

# 2) 有界在途要保住:4 秒的慢上游请求,1 秒后 SIGTERM,客户端应收全,且停机早于 grace。
start_case "有界在途被保护" 18056 6s 1s
curl -s -m 30 -o "$DIR/body" -H 'Host: a.test' "http://127.0.0.1:$PORT/slow?secs=4" >"$DIR/curl.out" 2>&1 &
CPID=$!
sleep 1.0
stop_and_time
wait $CPID; RC=$?
echo "  停机 ${STOP}s;curl 退出码 $RC,收到 $(grep -c chunk "$DIR/body" 2>/dev/null) 块,结尾 $(tail -c 5 "$DIR/body" 2>/dev/null | tr -d '\n')"
want "在途请求收全(有 DONE)" "$(tail -c 5 "$DIR/body" 2>/dev/null | tr -d '\n')" "DONE"
python3 -c "import sys; sys.exit(0 if $RC == 0 else 1)" && ok "curl 退出码 0" || bad "curl 退出码 $RC"
python3 -c "import sys; sys.exit(0 if float('$STOP') < 5.5 else 1)" \
  && ok "请求跑完就走,没睡满 grace(${STOP}s < 5.5s)" \
  || bad "停机 ${STOP}s,请求跑完后还多等了"
# 「这次停机为什么花了 2 秒」要能从日志里读出来,不能靠猜:门说得出等谁、开了以后等了多久。
grep -q "排空门:等在这里 —— 1 个请求在途" "$DIR/run.log" \
  && ok "门说得出等的是谁(1 个请求在途)" \
  || bad "门没说清等谁" "$(grep '排空门' "$DIR/run.log" | head -3)"
grep -qE "排空门放行:等了 [0-9]+ ms" "$DIR/run.log" \
  && ok "门开了也把等了多久说出来" \
  || bad "门没报等待时长" "$(grep '排空门' "$DIR/run.log" | head -3)"
end_case

# 3) 流式不拖停机:SSE 挂着,停机应当在收尾预算内结束,而不是等它。
start_case "流式不拖停机" 18052 6s 1s
curl -s -m 30 -o "$DIR/stream" -H 'Host: a.test' "http://127.0.0.1:$PORT/sse" >"$DIR/curl2.out" 2>&1 &
CPID=$!
sleep 1.5
stop_and_time
echo "  停机 ${STOP}s(SSE 还在跑)"
python3 -c "import sys; sys.exit(0 if float('$STOP') < 3.0 else 1)" \
  && ok "挂着 SSE 也提前离开 grace(${STOP}s < 3s)" \
  || bad "SSE 把停机拖到 ${STOP}s"
grep -q "Grace period ends early" "$DIR/run.log" && ok "流式在场时门仍然开了" || bad "流式在场时门没开"
kill $CPID 2>/dev/null; wait $CPID 2>/dev/null
end_case

# 4) 上限仍然有效:grace 2 秒 + 6 秒的慢上游 = 到期就切(这是 grace_period 唯一的本义)。
start_case "grace 到期就切在途" 18048 2s 1s
curl -s -m 30 -o "$DIR/body2" -H 'Host: a.test' "http://127.0.0.1:$PORT/slow?secs=6" >"$DIR/curl3.out" 2>&1 &
CPID=$!
sleep 0.5
stop_and_time
wait $CPID; RC=$?
echo "  停机 ${STOP}s;curl 退出码 $RC,收到 $(grep -c chunk "$DIR/body2" 2>/dev/null) 块,结尾 $(tail -c 5 "$DIR/body2" 2>/dev/null | tr -d '\n')"
python3 -c "import sys; sys.exit(0 if '$(tail -c 5 "$DIR/body2" 2>/dev/null | tr -d '\n')' != 'DONE' else 1)" \
  && ok "超过 grace 的在途请求被切(没收到 DONE)" \
  || bad "6 秒的请求在 grace=2s 下居然跑完了"
python3 -c "import sys; sys.exit(0 if 1.8 <= float('$STOP') <= 3.2 else 1)" \
  && ok "停机贴着 grace 上限(${STOP}s ≈ 2s + 收尾)" \
  || bad "停机 ${STOP}s,与 grace=2s 对不上"
# 睡满预算这件事必须自己喊出来:它是「有人在途被切」的唯一信号,和提前离开是两种停机。
grep -q "Grace period spent its 2s budget with the drain gate still busy" "$DIR/run.log" \
  && ok "睡满预算时日志会点名「门还忙着」" \
  || bad "睡满预算却没有那行 warn" "$(grep -i 'grace period' "$DIR/run.log" | head -3)"
end_case

# 5) 广播那一刻「已经接下手、但还没发出请求」的连接。
#    这是 restart 窗口里被切的主要一类:连接是我们在还服务时接的,客户端正要发第一个请求,
#    老代码在 SIGTERM 的同一瞬就把连接丢了(客户端只看到一个被关掉的连接,连 503 都没有)。
#    现在它有一个沉降窗口(FIRST_REQUEST_SETTLE = 250ms)把请求发出来。
start_case "广播时刚接下的连接" 18064 6s 1s
FRESH=$(python3 - "$PORT" "$ORBPID" <<'PY'
import os, signal, socket, sys, time
port, pid = int(sys.argv[1]), int(sys.argv[2])
s = socket.create_connection(("127.0.0.1", port), 3.0)   # 连上,一个字节都不发
time.sleep(0.05)
t_sig = time.time()
os.kill(pid, signal.SIGTERM)                             # 广播落在「还没发请求」这一刻
time.sleep(0.03)
s.sendall(b"GET /slow?secs=0 HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n")
try:
    d = s.recv(64)
except OSError:
    d = b""
status = "无响应(连上被关)" if not d else d.split(b" ")[1].decode()
while True:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        break
    time.sleep(0.02)
print(status, "%.2f" % (time.time() - t_sig))
PY
)
want "广播之后才发出的第一个请求仍然被服务" "${FRESH%% *}" "200"
FSTOP=${FRESH##* }
echo "  停机 ${FSTOP}s(grace 配的是 6s)"
python3 -c "import sys; sys.exit(0 if float('$FSTOP') < 3.0 else 1)" \
  && ok "沉降窗口只多等一小段,没把 grace 睡满(${FSTOP}s < 3s)" \
  || bad "停机 ${FSTOP}s,沉降窗口把 grace 睡满了"
end_case

# 6) 另一条腿:**已经服务过一次**、正闲着的 keepalive 连接,广播时要当场就丢 —— 它是被退役的那一类,
#    客户端会另开连接;留着它等就等于让空闲连接池把 grace 睡满。这条是防止「为了第一条请求把等待
#    放宽到所有连接」这种偷懒实现。
start_case "闲着的 keepalive 当场退役" 18065 6s 1s
RETIRED=$(python3 - "$PORT" "$ORBPID" <<'PY'
import os, signal, socket, sys, time
port, pid = int(sys.argv[1]), int(sys.argv[2])
s = socket.create_connection(("127.0.0.1", port), 3.0)
s.sendall(b"GET /slow?secs=0 HTTP/1.1\r\nHost: a.test\r\nConnection: keep-alive\r\n\r\n")
body = b""
while b"DONE" not in body:
    chunk = s.recv(4096)
    if not chunk:
        break
    body += chunk
time.sleep(0.4)                       # 让 accept 的沉降窗口先过去,量到的才是这条连接的影响
t_sig = time.time()
os.kill(pid, signal.SIGTERM)
while True:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        break
    time.sleep(0.02)
print("%.2f" % (time.time() - t_sig))
PY
)
echo "  停机 ${RETIRED}s(连接还开着,grace 配的是 6s)"
python3 -c "import sys; sys.exit(0 if float('$RETIRED') < 1.0 else 1)" \
  && ok "闲着的 keepalive 不占 grace(${RETIRED}s < 1s)" \
  || bad "闲着的 keepalive 把停机拖到 ${RETIRED}s"
end_case
printf '\n== 合计:%d 条通过,%d 条失败\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
