#!/usr/bin/env bash
# End-to-end checks for `auth_request` (external auth, nginx's name / Traefik's forwardAuth).
#
# Topology: one origin (`tmp/echo.py`), one auth service (`tmp/auth-gate.py`, whose path *is* the
# verdict), and one site whose locations each point the gate at a different endpoint. Two listeners:
# plaintext h1 on :18450 and TLS+h2 on :18451, because the subrequest is built from the client's
# request header and an h2 request carries `HTTP/2.0` in it -- a version that must not reach the
# h1 line the auth service is asked on.
#
# What is asserted, and why that witness:
#   - the origin's description of the request it received: the only witness to what the front
#     forwarded onward (`pass_headers`, and the client's own copy of a forwarded name being gone)
#   - the auth service's own log: the only witness to what it was *asked* -- the method, the real
#     URI behind `X-Forwarded-Uri`, and whether the client's `Content-Length`/`Expect` came along
#   - the access line's `auth=`: the only witness to what the gate decided on a request that never
#     became a backend call
#   - absence: a refused request must not reach the origin, so the body the client reads is the
#     auth service's, which no origin in this file can produce
#
#   cargo build && ./tmp/auth_check.sh        # ~25s
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/auth.yaml
LOG=tmp/auth-access.log
ERRLOG=tmp/auth-error.log
GATELOG=tmp/auth-gate.log
PKI=tmp/auth-pki
PKIR=auth-pki
GATE_PORT=18901
ORIGIN_PORT=18902
WEB_PORT=18450
TLS_PORT=18451
ADMIN_PORT=18458
BODY=/tmp/orb_auth_body
HDRS=/tmp/orb_auth_hdrs
BASE="http://127.0.0.1:$WEB_PORT"
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }

jget() { # jget JSON KEY -> "null" when absent or unparseable
  python3 -c '
import json, sys
try:
    node = json.loads(sys.argv[1])
except ValueError:
    node = None
print("null" if not isinstance(node, dict) or node.get(sys.argv[2]) is None else node[sys.argv[2]])' "$1" "$2" 2>/dev/null || :
}

req() { # req PATH [CURL-ARG...] -> status; body in $BODY, response headers in $HDRS
  local path="$1"; shift
  curl -sS -m 12 -D "$HDRS" -o "$BODY" -w '%{http_code}' -H "Host: auth.test" "$@" "$BASE$path" 2>/dev/null
}

hdr() { tr -d '\r' < "$HDRS" | grep -i "^$1:" | tail -1 | sed 's/^[^:]*: *//'; }

metrics() { curl -sS -m 5 -H 'Authorization: Bearer auth-check-metrics-pass' \
              "http://127.0.0.1:$ADMIN_PORT/metrics" 2>/dev/null; }
mcount() { # mcount VERDICT -> orbweb_auth_request_total 里那一格的计数,取不到算 0
  metrics | awk -v v="$1" \
    'index($0, "orbweb_auth_request_total{") && index($0, "verdict=\"" v "\"}") { n = $NF } END { print n + 0 }'
}
mhas() { # mhas SUBSTR -> 这一串在输出里出现几次
  metrics | grep -c "$1"
}

# The last access line for one path, and the field every check below is really about.
lastline() { grep -F "\"path\":\"$1\"" "$LOG" | tail -1; }
auth_of()  { jget "$(lastline "$1")" auth; }
status_of() { jget "$(lastline "$1")" status; }

gate_last() { # gate_last PATH -> the auth service's own note about the last such request
  python3 -c '
import json, sys
last = "{}"
for line in open(sys.argv[1]):
    try:
        row = json.loads(line)
    except ValueError:
        continue
    if row.get("path", "").split("?")[0] == sys.argv[2]:
        last = json.dumps(row)
print(last)' "$GATELOG" "$1" 2>/dev/null || echo '{}'
}

gate_count() { # gate_count PATH -> how many requests the service handled for that endpoint
  python3 -c '
import json, sys
n = 0
for line in open(sys.argv[1]):
    try:
        row = json.loads(line)
    except ValueError:
        continue
    if row.get("path", "").split("?")[0] == sys.argv[2]:
        n += 1
print(n)' "$GATELOG" "$1" 2>/dev/null || echo 0
}

# ---------------------------------------------------------------- bad configuration
# A URL that is not absolute, a header name that is not a header name, and a CA file on a plaintext
# URL are all things a configuration must refuse rather than run with: each one is a gate that would
# silently ask the wrong question.
rm -f "$LOG" "$ERRLOG" "$GATELOG"
mkdir -p tmp || exit 1

badcheck() { # badcheck LABEL SNIPPET
  local label="$1" snippet="$2"
  cat > tmp/auth-bad.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18459"}]
upstreams: {app: {servers: ["127.0.0.1:19009"]}}
sites:
  - name: bad.test
    listen: [web]
    locations:
      - path: /
        upstream: app
$snippet
YAML
  has "$label" "$($BIN check -c tmp/auth-bad.yaml 2>&1)" "$3"
}

badcheck "check 拒了不是绝对 URL 的 auth_request" \
  '        auth_request: auth.test:9000/verify' 'not an absolute URL'
badcheck "check 拒了不像头名的 pass_headers" \
  '        auth_request: {url: "http://127.0.0.1:9000/verify", pass_headers: ["Bad Header"]}' \
  'pass_headers'
badcheck "check 拒了零超时" \
  '        auth_request: {url: "http://127.0.0.1:9000/verify", timeout: 0s}' \
  'must be greater than zero'

# ---------------------------------------------------------------- PKI for the h2 listener
rm -rf "$PKI"
mkdir -p "$PKI" || exit 1
{
  openssl req -x509 -newkey rsa:2048 -nodes -keyout "$PKI/server.key" -out "$PKI/server.crt" \
    -days 30 -subj "/CN=auth.test" -addext "subjectAltName=DNS:auth.test" 2>/dev/null
} || { echo "cannot make a certificate"; exit 1; }

# 明文 URL 上的 `ca_file` 没有证书可验:这个键写在那里等于什么都没配,所以要报错而不是安静接受。
# 文件是真的(PKI 刚生成),否则读文件这一步会先报错,看不到这一条。
badcheck "check 拒了明文 URL 上的 ca_file" \
  "        auth_request: {url: \"http://127.0.0.1:9000/verify\", ca_file: $PKIR/server.crt}" \
  'plaintext URL'

# ---------------------------------------------------------------- configuration
cat > "$CFG" <<YAML
server:
  cache: {max_bytes: 8m}
  # 抓 /metrics 用这一格(见下面「指标」那一段);口令只在这个夹具里。
  admin:
    listen: "127.0.0.1:$ADMIN_PORT"
    password: auth-check-metrics-pass
listen:
  - id: web
    addr: "127.0.0.1:$WEB_PORT"
  - id: secure
    addr: "127.0.0.1:$TLS_PORT"
    tls:
      cert: $PKIR/server.crt
      key: $PKIR/server.key
      h2: true
upstreams:
  app:
    servers: ["127.0.0.1:$ORIGIN_PORT"]
sites:
  - name: auth.test
    server_names: [auth.test]
    listen: [web, secure]
    access_log: {file: auth-access.log, format: json}
    locations:
      # 放行,并且把鉴权服务说的「这是谁」转给后端。「X-Not-Sent」在白名单里而鉴权服务不回它 ——
      # 客户端自己送的那一份必须被删掉,不是留着。
      - path: /allow/
        upstream: app
        auth_request:
          url: http://127.0.0.1:$GATE_PORT/allow
          pass_headers: [X-Auth-User, X-Auth-Roles, X-Not-Sent]
      - path: /deny/
        upstream: app
        auth_request: http://127.0.0.1:$GATE_PORT/deny
      - path: /redirect/
        upstream: app
        auth_request: http://127.0.0.1:$GATE_PORT/redirect
      - path: /huge/
        upstream: app
        auth_request: http://127.0.0.1:$GATE_PORT/huge
      - path: /slow/
        upstream: app
        auth_request: {url: "http://127.0.0.1:$GATE_PORT/slow", timeout: 1s}
      # 缓存过的答话不能替这道门背书:同一个 location,鉴权服务按「X-Api-Key」决定放行还是拒。
      - path: /cached/
        upstream: app
        auth_request: http://127.0.0.1:$GATE_PORT/key
        cache: {default_ttl: 1h, max_ttl: 2h}
      - path: /plain/
        upstream: app
YAML

# ---------------------------------------------------------------- run
python3 tmp/echo.py "$ORIGIN_PORT" app > tmp/auth-origin.log 2>&1 &
ORIGIN=$!
python3 tmp/auth-gate.py "$GATE_PORT" "$GATELOG" > tmp/auth-gate-run.log 2>&1 &
GATE=$!
"$BIN" run -c "$CFG" > "$ERRLOG" 2>&1 &
PROXY=$!
cleanup() { kill "$PROXY" "$GATE" "$ORIGIN" 2>/dev/null; wait "$PROXY" "$GATE" "$ORIGIN" 2>/dev/null; }
trap cleanup EXIT
for _ in $(seq 50); do
  curl -sS -m 2 -o /dev/null -H 'Host: auth.test' "$BASE/plain/up" 2>/dev/null && break
  sleep 0.2
done

# ---------------------------------------------------------------- 放行
st=$(req '/allow/x?y=1' -H 'Cookie: sid=7' -H 'X-Api-Key: secret' -H 'X-Not-Sent: evil')
want "放行到后端" "$st" "200"
has "后端答话原样回到客户端" "$(cat "$BODY")" '"backend": "app"'
want "后端收到 X-Auth-User" "$(jget "$(cat "$BODY")" auth_user)" "bob"
want "后端收到 X-Auth-Roles" "$(jget "$(cat "$BODY")" auth_roles)" "a,b"
case "$(cat "$BODY")" in
  *X-Not-Sent*) bad "白名单里而鉴权服务没回的头,客户端那份被删掉" "后端还是看见了 X-Not-Sent" ;;
  *) ok "白名单里而鉴权服务没回的头,客户端那份被删掉" ;;
esac
want "访问行 auth=ok" "$(auth_of '/allow/x?y=1')" "ok"
want "访问行 status=200" "$(status_of '/allow/x?y=1')" "200"

# 指标:这道闸出网,所以它的裁决与耗时必须能告警(见 docs/10-metrics.md)。
[ "$(mcount allow)" -ge 1 ] && ok "指标里 verdict=allow 有数" || bad "指标里 verdict=allow 有数" "是 $(mcount allow)"
[ "$(mhas 'orbweb_auth_request_duration_seconds_count')" -ge 1 ] && ok "问鉴权服务的花了多少时间也进了直方图" \
  || bad "问鉴权服务的花了多少时间也进了直方图" "$(metrics | grep -c auth_request)"
[ "$(mhas 'verdict="unreachable"')" -ge 1 ] && ok "没问到的那一格也铺开了(值是 0,不是缺格)" \
  || bad "没问到的那一格也铺开了(值是 0,不是缺格)" "输出里没有 unreachable"

# 鉴权服务自己被问了什么 —— 它看到的东西只有它自己的日志能证明。
g=$(gate_last /allow)
want "子请求是 GET" "$(jget "$g" method)" "GET"
want "问的是配置里的路径" "$(jget "$g" path)" "/allow"
want "Host 换成鉴权服务自己" "$(jget "$g" host)" "127.0.0.1:$GATE_PORT"
want "X-Forwarded-Uri 是真路径" "$(jget "$g" fwd_uri)" "/allow/x?y=1"
want "X-Forwarded-Method 是真方法" "$(jget "$g" fwd_method)" "GET"
want "X-Forwarded-Proto 说明是明文" "$(jget "$g" fwd_proto)" "http"
want "X-Forwarded-Host 是客户端要的那个站" "$(jget "$g" fwd_host)" "auth.test"
want "判定地址进了 X-Forwarded-For" "$(jget "$g" xff)" "127.0.0.1"
want "客户端的 Cookie 送过去了" "$(jget "$g" cookie)" "sid=7"
want "客户端的 X-Api-Key 送过去了" "$(jget "$g" apikey)" "secret"
want "没有 Content-Length" "$(jget "$g" content_length)" "null"
want "没有 Expect" "$(jget "$g" expect)" "null"

# ---------------------------------------------------------------- 非 2xx 原样透传
st=$(req '/deny/x')
want "非 2xx 的状态原样出去" "$st" "401"
want "鉴权服务的 WWW-Authenticate 到了客户端" "$(hdr www-authenticate)" 'Basic realm="gate"'
want "鉴权服务的体到了客户端" "$(cat "$BODY")" "go away"
want "鉴权服务自己的头也转了出去" "$(hdr x-auth-reason)" "nope"
want "Server 是 orbweb 而不是鉴权服务的" "$(hdr server)" "orbweb"
[ -n "$(hdr x-orbweb-request-id)" ] && ok "拒绝的答案也带请求 id" || bad "拒绝的答案也带请求 id" "没有 X-Orbweb-Request-Id"
want "被拒的请求没到后端" "$(jget "$(cat "$BODY")" backend)" "null"
want "访问行 auth=401" "$(auth_of '/deny/x')" "401"
[ "$(mcount deny)" -ge 1 ] && ok "指标里 verdict=deny 有数(门在干活,不是故障)" || bad "指标里 verdict=deny 有数" "是 $(mcount deny)"

st=$(req '/redirect/x')
want "302 也照透传办" "$st" "302"
want "Location 是鉴权服务给的那个" "$(hdr location)" "https://login.test/next"

# 一个跑飞的鉴权服务不该让每个请求替它缓冲整条流。
st=$(req '/huge/x')
want "巨大的拒绝还是被拒" "$st" "503"
want "转出去的体截到 64 KiB" "$(wc -c < "$BODY" | tr -d ' ')" "65536"

# ---------------------------------------------------------------- 请求体不转发
st=$(req '/allow/post' -X POST --data-binary 'hello world!')
want "POST 也放行" "$st" "200"
g=$(gate_last /allow)
want "POST 的子请求仍是 GET" "$(jget "$g" method)" "GET"
want "X-Forwarded-Method 说真话" "$(jget "$g" fwd_method)" "POST"
want "鉴权服务没有收到体" "$(jget "$g" content_length)" "null"
want "体原样到了后端" "$(jget "$(cat "$BODY")" body_bytes)" "12"

# ---------------------------------------------------------------- 超时必拒
t0=$(date +%s)
st=$(req '/slow/x')
t1=$(date +%s)
want "鉴权服务太慢是 502" "$st" "502"
[ $((t1 - t0)) -le 3 ] && ok "没有等满鉴权服务的 5 秒(等了 $((t1 - t0)) 秒)" \
  || bad "没有等满鉴权服务的 5 秒" "等了 $((t1 - t0)) 秒"
want "访问行 auth=502" "$(auth_of '/slow/x')" "502"
has "原因进了错误日志" "$(cat "$ERRLOG")" "auth_request:"

# ---------------------------------------------------------------- 缓存绕不过这道门
st=$(req '/cached/x?cc=max-age=600' -H 'X-Api-Key: secret')
want "带密钥的请求放行并存下来" "$st" "200"
req '/cached/x?cc=max-age=600' -H 'X-Api-Key: secret' > /dev/null
want "第二次是缓存命中" "$(hdr x-cache | tr '[:lower:]' '[:upper:]')" "HIT"
st=$(req '/cached/x?cc=max-age=600')
want "存着的答话绕不过这道门" "$st" "403"
want "客户端读到的是鉴权服务的拒" "$(cat "$BODY")" "no key"
want "访问行 auth=403" "$(auth_of '/cached/x?cc=max-age=600')" "403"

# ---------------------------------------------------------------- 没配闸门的 location 不受影响
st=$(req '/plain/x')
want "没配 auth_request 的 location 照常服务" "$st" "200"
want "这一行的 auth 是 null" "$(auth_of '/plain/x')" "null"
case "$(lastline '/plain/x')" in
  *'"auth":null'*) ok "JSON 里这一格在,值是 null" ;;
  *) bad "JSON 里这一格在,值是 null" "$(lastline '/plain/x')" ;;
esac

# ---------------------------------------------------------------- 连接复用
before=$(gate_count /allow)
for _ in 1 2 3 4 5; do req '/allow/reuse' > /dev/null; done
want "五次请求五次问" "$(( $(gate_count /allow) - before ))" "5"

# ---------------------------------------------------------------- TLS + h2
h2v=$(curl -k -sS -m 12 --http2 -o "$BODY" -w '%{http_version}' \
        --resolve "auth.test:$TLS_PORT:127.0.0.1" "https://auth.test:$TLS_PORT/allow/h2" 2>/dev/null)
want "这条走了 h2" "$h2v" "2"
want "h2 上也是 200" "$(status_of '/allow/h2')" "200"
want "h2 上访问行也是 auth=ok" "$(auth_of '/allow/h2')" "ok"
g=$(gate_last /allow)
want "子请求仍按 h1 问(h2 的版本号没漏出去)" "$(jget "$g" fwd_uri)" "/allow/h2"
want "TLS 上的 X-Forwarded-Proto 是 https" "$(jget "$g" fwd_proto)" "https"

# ---------------------------------------------------------------- 鉴权服务挂了必拒
kill "$GATE" 2>/dev/null; wait "$GATE" 2>/dev/null
sleep 0.3
st=$(req '/allow/down')
want "鉴权服务连不上是 502" "$st" "502"
want "访问行 auth=502" "$(auth_of '/allow/down')" "502"
want "挂了的鉴权服务没让后端接到请求" "$(jget "$(cat "$BODY")" backend)" "null"
has "错误日志写了连不上" "$(cat "$ERRLOG")" "connect to 127.0.0.1:$GATE_PORT failed"
# 这一格是要告警的那一格:它涨说明鉴权服务联系不上,而每个访客都拿到了 502。
[ "$(mcount unreachable)" -ge 1 ] && ok "指标里 verdict=unreachable 有数(这才是要告警的那一格)" \
  || bad "指标里 verdict=unreachable 有数" "是 $(mcount unreachable)"

# ---------------------------------------------------------------- summary
printf '\n%d passed, %d failed\n' "$pass" "${#fails[@]}"
for f in ${fails[@]+"${fails[@]}"}; do printf '  - %s\n' "$f"; done
[ "${#fails[@]}" -eq 0 ] || exit 1
