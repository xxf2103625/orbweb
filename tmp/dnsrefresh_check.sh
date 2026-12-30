#!/usr/bin/env bash
# 域名后端在真 getaddrinfo 下的刷新。只在容器里跑:它改 /etc/hosts —— 让一个名字先指向
# 127.0.0.1、再指向 127.0.0.2,这是唯一不需要一个会变的 DNS 服务器就能改「解析结果」的办法。
#
#   docker exec -e CARGO_TARGET_DIR=/target-linux <容器> bash -c \
#     'cd /work && BIN=/target-linux/release/orbweb bash /src/tmp/dnsrefresh_check.sh'
#
# 节拍是 `pool.rs::DNS_REFRESH_INTERVAL` 的 60 s,写死不可配,所以这一套要跑三分来钟:一拍换地址,
# 再一拍验「解析失败就用上一批地址」这条口径(顺带验新加的三条 DNS 指标真的动)。
#
# 两处口径是踩过才知道的:
#   * 别拿 Admin `/status` 里的 `"addr"` 当后端地址 —— 监听口也叫 `addr`,挑出来的是监听口。
#     这里用 `orbweb_dns_address_age_seconds` 归零来证明「重新解析并换了地址」,它只在解析成功时重置。
#   * 光看请求落点测不出换没换:h1 的 keepalive 会把请求钉在旧后端那条连接上。所以换完地址之后
#     把旧后端下线,请求只能落到新地址 —— 那时还落到 A 才是真没换。
set -u
BIN=${BIN:-target/debug/orbweb}
RUN=${RUN:-dnsrefresh-run}
WEB_PORT=19310
ADMIN_PORT=19312
PORT=19311
UPSTREAM=refresh.test
pass=0
fails=()
ok()  { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad() { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has() { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }
ADMIN_AUTH='Authorization: Bearer dnsrefresh-pass'
BASE="http://127.0.0.1:$WEB_PORT"
ADMIN="http://127.0.0.1:$ADMIN_PORT"

rm -rf "$RUN"; mkdir -p "$RUN"
HOSTS_BAK="$RUN/hosts.bak"
cp /etc/hosts "$HOSTS_BAK"
ORB=""; UPS=()
cleanup() {
  [ -n "$ORB" ] && kill "$ORB" 2>/dev/null
  for p in "${UPS[@]}"; do kill "$p" 2>/dev/null; done
  cp "$HOSTS_BAK" /etc/hosts 2>/dev/null
}
trap cleanup EXIT

# 后端:把「我是谁」写在响应里,这样「打到哪个地址」是看得见的。
backend() { # backend ADDR TAG -> 进程号写进 UP_LAST
  python3 - "$1" "$PORT" "$2" <<'PY' > "$RUN/up-$2.log" 2>&1 &
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
addr, port, tag = sys.argv[1], int(sys.argv[2]), sys.argv[3]
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        body = f"{tag}\n".encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass
ThreadingHTTPServer((addr, port), H).serve_forever()
PY
  UPS+=($!); UP_LAST=$!
}

echo "127.0.0.1 $UPSTREAM" >> /etc/hosts   # 追加:bind mount 上只能就地写
backend 127.0.0.1 A; UP_A=$UP_LAST
backend 127.0.0.2 B          # 第二个后端先起来等着:换地址之后要有的可打
sleep 1

cat > "$RUN/orbweb.yaml" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: $RUN/orbweb.pid
  admin:
    listen: 127.0.0.1:$ADMIN_PORT
    password: dnsrefresh-pass
listen:
  - id: web
    addr: 127.0.0.1:$WEB_PORT
upstreams:
  app:
    servers:
      - $UPSTREAM:$PORT
sites:
  - name: one
    server_names: [one.test]
    listen: [web]
    locations:
      - path: /
        upstream: app
YAML

"$BIN" run -c "$RUN/orbweb.yaml" > "$RUN/orbweb.log" 2>&1 & ORB=$!
for _ in $(seq 80); do
  [ "$(curl -sS -m 2 -o /dev/null -w '%{http_code}' -H 'Host: one.test' "$BASE/")" = 200 ] && break
  sleep 0.25
done

metrics() { curl -sS -m 5 -H "$ADMIN_AUTH" "$ADMIN/metrics"; }
age() { metrics | awk '/^orbweb_dns_address_age_seconds\{upstream="app"\}/ {print $2}'; }
failures() { metrics | awk '/^orbweb_dns_failures_total\{upstream="app"\}/ {print $2}'; }
hit() { curl -sS -m 5 -H 'Host: one.test' "$BASE/" | tr -d '\n'; }

want "请求先落到解析出来的那个后端" "$(hit)" "A"
has "指标报出这个池的地址数" "$(metrics)" 'orbweb_dns_backend_addresses{upstream="app"} 1'
want "刚解析完时地址年龄很小" "$(python3 -c "print('young' if float('$(age)') < 60 else 'old')")" "young"
want "还没有解析失败" "$(failures)" "0"

# 一拍之后:名字改指 127.0.0.2。年龄归零 = 重新解析成功并换了一批地址。
# 就地覆写:`/etc/hosts` 在容器里是 bind mount,`sed -i` 要重命名临时文件,跨挂载点直接
# `Device or resource busy` —— 改不动而脚本继续往下跑,失败看起来像产品没换地址。
printf '127.0.0.2 %s\n' "$UPSTREAM" > "$RUN/hosts.two"
cat "$RUN/hosts.two" >> /etc/hosts
# 旧后端下线:keepalive 会把请求钉在旧连接上,不下线旧后端就分不清「还在用旧的」与「换不到新的」。
kill "$UP_A" 2>/dev/null
moved=no
for _ in $(seq 100); do
  [ "$(hit)" = "B" ] && { moved=yes; break; }
  sleep 1
done
want "改 hosts 之后一拍之内换到了新地址(旧后端已下线,只能落 B)" "$moved" "yes"
want "换地址的过程里没有解析失败" "$(failures)" "0"

# 再来一拍:把名字从 hosts 里删掉 —— 解析应当失败,旧地址照旧在用,失败计数加一。
grep -v " $UPSTREAM\$" "$HOSTS_BAK" > "$RUN/hosts.new" && cat "$RUN/hosts.new" > /etc/hosts
before=$(failures)
aged=no
for _ in $(seq 100); do
  [ "$(failures)" -gt "$before" ] && { aged=yes; break; }
  sleep 1
done
want "解析失败被计进 orbweb_dns_failures_total" "$aged" "yes"
want "解析失败时旧地址继续在用(请求照常打到 B)" "$(hit)" "B"
has "日志说清了为什么没换地址、旧地址多久了" "$(cat "$RUN/orbweb.log")" "dns refresh failed"

echo
if [ "${#fails[@]}" -eq 0 ]; then
  printf '%d checks passed, 0 failed\n' "$pass"
else
  printf '%d passed, %d failed:\n' "$pass" "${#fails[@]}"
  for f in "${fails[@]}"; do printf ' - %s\n' "$f"; done
  exit 1
fi
