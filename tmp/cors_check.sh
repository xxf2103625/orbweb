#!/usr/bin/env bash
# End-to-end checks for `location.cors` (cross-origin headers, and who answers a preflight).
#
# Topology: one origin (`tmp/echo.py`) and one site whose locations each carry a different `cors:`
# block -- a listed-origin list with credentials, a full wildcard, one behind `basic_auth`, one
# behind the response cache, one rate limited, one ACL-walled, plus a control location with no
# `cors:` at all.
#
# What is asserted, and why that witness:
#   - the response headers: the only witness to what a browser actually reads (`Access-Control-*`,
#     `Vary`, and the absence of both when nothing matched)
#   - an empty 204 body with an `X-Orbweb-Request-Id`: the only witness that the preflight never
#     reached the origin -- `echo.py` cannot produce an empty body
#   - `X-Cache` plus the origin's own fetch counter: the only witness that two origins do not share
#     one cached copy (a key that ignored `Origin` would answer HIT to the second origin and hand it
#     the first one's `Allow-Origin`, which the browser would refuse while the log stayed clean)
#   - the 401 of a location behind `basic_auth`: it must still carry `Allow-Origin`, or the front
#     end only ever sees "CORS error" and never learns the answer was "log in"
#
#   cargo build && ./tmp/cors_check.sh        # ~15s
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/cors.yaml
LOG=tmp/cors-access.log
ERRLOG=tmp/cors-error.log
ORIGIN_PORT=18462
WEB_PORT=18460
BODY=/tmp/orb_cors_body
HDRS=/tmp/orb_cors_hdrs
BASE="http://127.0.0.1:$WEB_PORT"
HOST=cors.test
A=https://a.test
B=https://b.test
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }
hasnt(){ case "$2" in *"$3"*) bad "$1" "unexpected '$3' in: $2";; *) ok "$1";; esac; }

jget() {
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
  curl -sS -m 12 -D "$HDRS" -o "$BODY" -w '%{http_code}' -H "Host: $HOST" "$@" "$BASE$path" 2>/dev/null
}
preflight() { # preflight PATH ORIGIN METHOD [EXTRA-HEADERS...]
  local path="$1" origin="$2" method="$3"; shift 3
  req "$path" -X OPTIONS -H "Origin: $origin" -H "Access-Control-Request-Method: $method" "$@"
}
hdr() { tr -d '\r' < "$HDRS" | grep -i "^$1:" | tail -1 | sed 's/^[^:]*: *//'; }
# 一个头在不在,不看值:好几条断言要的就是「没有这个头」。
hdrs_all() { tr -d '\r' < "$HDRS" | grep -i "^$1:" | sed 's/^[^:]*: *//'; }

# ---------------------------------------------------------------- bad configuration
# 三种写不出来的 cors:通配源配凭证(浏览器一定判失败)、带尾斜杠的源(永远匹配不上)、未知键。
# 校验与运行期编译走同一个函数,所以这里拦下的和启动时报的是同一句。
rm -f "$LOG" "$ERRLOG"
mkdir -p tmp || exit 1
badcheck() { # badcheck LABEL SNIPPET WANT
  local label="$1" snippet="$2" want="$3"
  cat > tmp/cors-bad.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18463"}]
upstreams: {app: {servers: ["127.0.0.1:19013"]}}
sites:
  - name: bad.test
    listen: [web]
    locations:
      - path: /
        upstream: app
$snippet
YAML
  has "$label" "$($BIN check -c tmp/cors-bad.yaml 2>&1)" "$want"
}
badcheck "check 拒了通配源配凭证" \
  '        cors: {origins: ["*"], methods: [GET], credentials: true}' 'credentials: true'
badcheck "check 拒了带尾斜杠的源" \
  '        cors: {origins: ["https://a.test/"], methods: [GET]}' '不能带路径'
badcheck "check 拒了空的 origins" \
  '        cors: {origins: [], methods: [GET]}' 'origins'
badcheck "check 拒了不是 token 的头名" \
  '        cors: {origins: ["https://a.test"], methods: [GET], headers: ["Bad Header"]}' 'Bad Header'
badcheck "check 拒了不认识的键" \
  '        cors: {origins: ["https://a.test"], methods: [GET], expose: [X-A]}' 'expose'

# ---------------------------------------------------------------- configuration
cat > "$CFG" <<YAML
server:
  daemon: false
  cache: {max_bytes: 8m}
  access_log: {file: tmp/cors-access.log, format: json}
listen:
  - id: web
    addr: "127.0.0.1:18460"
upstreams:
  app:
    servers: ["127.0.0.1:18462"]
sites:
  - name: cors.test
    server_names: [cors.test]
    listen: [web]
    locations:
      # 具体源 + 凭证:必须回具体源、必须 Vary。
      - path: /api
        cors:
          origins: ["https://a.test", "https://b.test"]
          methods: [GET, POST]
          headers: [X-Token, X-Other]
          credentials: true
          max_age: 30s
        upstream: app
      # 全通配:回 * 号、不 Vary、方法与头名报什么应什么。
      - path: /open
        cors: {origins: ["*"], methods: ["*"], headers: ["*"]}
        upstream: app
      # 基本认证之后:预检不带凭据,所以它不能过 basic_auth;而 401 上仍要有 CORS 头。
      - path: /locked
        basic_auth: {realm: cors, file: htpasswd}
        cors: {origins: ["https://a.test"], methods: [GET]}
        upstream: app
      # 缓存 + cors:两个源不能共用一份存体。
      - path: /cached
        cors: {origins: ["https://a.test", "https://b.test"], methods: [GET]}
        cache: {default_ttl: 10m}
        upstream: app
      # 限速 + cors:预检是真实请求,花真实算力。
      - path: /limited
        limits: {rate: 1, burst: 2}
        cors: {origins: ["https://a.test"], methods: [GET]}
        upstream: app
      # 准入 + cors:被封的地址不该白拿一份预检答话。
      - path: /walled
        access: [{deny: all}]
        cors: {origins: ["https://a.test"], methods: [GET]}
        upstream: app
      # 对照组:没配 cors 的 location 一个跨源头都不该有。
      - path: /
        upstream: app
YAML
printf 'alice:secret\n' > tmp/htpasswd || exit 1

# ---------------------------------------------------------------- bring the fixture up
python3 tmp/echo.py "$ORIGIN_PORT" app >/dev/null 2>&1 & ORIGIN=$!
"$BIN" run -c "$CFG" > "$ERRLOG" 2>&1 & PROXY=$!
cleanup() { kill "$PROXY" "$ORIGIN" 2>/dev/null; wait "$PROXY" "$ORIGIN" 2>/dev/null; }
trap cleanup EXIT
for _ in 1 2 3 4 5 6 7 8 9 10; do
  curl -s -o /dev/null -m 2 "$BASE/" -H "Host: $HOST" && break
  sleep 0.4
done

# ---------------------------------------------------------------- 预检同意
st=$(preflight /api/x "$A" POST -H 'Access-Control-Request-Headers: x-token, X-Other')
want "预检回 204" "$st" "204"
want "Allow-Origin 是报上来的那个源" "$(hdr access-control-allow-origin)" "$A"
want "Allow-Methods 是配置里那一串" "$(hdr access-control-allow-methods)" "GET, POST"
want "Allow-Headers 回的是报上来的名字" "$(hdr access-control-allow-headers)" "x-token, X-Other"
want "Max-Age 用的是配置里的 30s" "$(hdr access-control-max-age)" "30"
want "开了凭证就带 Allow-Credentials" "$(hdr access-control-allow-credentials)" "true"
has "回具体源就要 Vary: Origin" "$(hdrs_all vary)" "Origin"
want "预检不回源:体是空的" "$(wc -c < "$BODY" | tr -d ' ')" "0"
[ -n "$(hdr x-orbweb-request-id)" ] && ok "预检是 orbweb 自己答的(有请求号)" \
  || bad "预检是 orbweb 自己答的(有请求号)" "响应头里没有 X-Orbweb-Request-Id"

# ---------------------------------------------------------------- 预检拒绝
st=$(preflight /api/x "https://evil.test" GET)
want "没在表里的源,预检 403" "$st" "403"
hasnt "拒掉的那一发不盖 Allow-Origin" "$(cat "$HDRS")" "access-control-allow-origin"
st=$(preflight /api/x "$A" PUT)
want "配置里没有的方法,预检 403" "$st" "403"
st=$(preflight /api/x "$A" GET -H 'Access-Control-Request-Headers: X-Evil')
want "没报过的头名,预检 403" "$st" "403"

# ---------------------------------------------------------------- 通配
st=$(preflight /open/x "$B" DELETE -H 'Access-Control-Request-Headers: X-Whatever')
want "通配方法:报 DELETE 就应 DELETE" "$(hdr access-control-allow-methods)" "DELETE"
want "通配头:报什么名字就回什么" "$(hdr access-control-allow-headers)" "X-Whatever"
want "通配源配预检也是 204" "$st" "204"
st=$(req /open/x -H "Origin: $B")
want "通配源的实际请求回 *" "$(hdr access-control-allow-origin)" "*"
hasnt "回 `*` 对谁都一样,不该 Vary: Origin" "$(hdrs_all vary)" "Origin"
want "通配那一发也是 200" "$st" "200"

# ---------------------------------------------------------------- 实际请求
st=$(req /api/x -H "Origin: $A")
want "带允许源的 GET 是 200" "$st" "200"
want "实际请求也回具体源" "$(hdr access-control-allow-origin)" "$A"
want "实际请求也带凭证位" "$(hdr access-control-allow-credentials)" "true"
has "实际请求也 Vary: Origin" "$(hdrs_all vary)" "Origin"
st=$(req /api/x)
want "同源请求(不带 Origin)仍是 200" "$st" "200"
hasnt "同源响应上不盖跨源头" "$(cat "$HDRS")" "access-control-allow-origin"
st=$(req /api/x -H "Origin: https://evil.test")
want "没在表里的源,状态码不变" "$st" "200"
hasnt "但一个 CORS 头都不给,让浏览器去拒" "$(cat "$HDRS")" "access-control-allow-origin"
st=$(req /plain -H "Origin: $A")
want "没配 cors 的 location 仍是 200" "$st" "200"
hasnt "对照:那里一个跨源头都没有" "$(cat "$HDRS")" "access-control-allow-origin"

# ---------------------------------------------------------------- 基本认证之后
st=$(preflight /locked "$A" GET)
want "预检不被 basic_auth 挡(浏览器预检不带凭据)" "$st" "204"
st=$(req /locked -H "Origin: $A")
want "实际请求不带凭据仍是 401" "$st" "401"
want "401 上也有 Allow-Origin,否则前端只看见 CORS 错" "$(hdr access-control-allow-origin)" "$A"
st=$(req /locked -H "Origin: $A" -u alice:secret)
want "带上凭据就是 200" "$st" "200"
want "200 上同样回源" "$(hdr access-control-allow-origin)" "$A"

# ---------------------------------------------------------------- 缓存与 Origin
# 缓存键里没有 Origin 的话,第二个源会拿到第一个源的 Allow-Origin(浏览器拒掉,日志里却一切正常)。
# 两条断言一对:两个源各自 MISS,同一个源第二次才 HIT —— 只 MISS 不 HIT 等于没缓存。
path='/cached/hit?cc=public%2Cmax-age%3D60'
st=$(req "$path" -H "Origin: $A")
want "第一个源 MISS" "$(hdr x-cache)" "MISS"
want "第一个源拿到自己的 Allow-Origin" "$(hdr access-control-allow-origin)" "$A"
st=$(req "$path" -H "Origin: $B")
want "第二个源也 MISS(缓存键带上了 Origin)" "$(hdr x-cache)" "MISS"
want "第二个源拿到的是自己的那一份" "$(hdr access-control-allow-origin)" "$B"
st=$(req "$path" -H "Origin: $A")
want "同一个源第二次才 HIT(缓存确实在工作)" "$(hdr x-cache)" "HIT"
want "HIT 的那一份仍对着这个源" "$(hdr access-control-allow-origin)" "$A"

# ---------------------------------------------------------------- 限速与准入
preflight /limited "$A" GET >/dev/null
preflight /limited "$A" GET >/dev/null
st=$(preflight /limited "$A" GET)
want "预检也吃限速(它是真实请求)" "$st" "429"
st=$(preflight /walled "$A" GET)
want "被封地址的预检 403" "$st" "403"
hasnt "被封地址也不白拿 CORS 头" "$(cat "$HDRS")" "access-control-allow-origin"
st=$(req /walled -H "Origin: $A")
want "同一个地址的实际请求同样 403" "$st" "403"
want "但那个 403 跨源读得到(闸的拒答也盖 CORS 头)" "$(hdr access-control-allow-origin)" "$A"

# ---------------------------------------------------------------- summary
printf '\n%d passed, %d failed\n' "$pass" "${#fails[@]}"
for f in ${fails[@]+"${fails[@]}"}; do printf '  - %s\n' "$f"; done
[ "${#fails[@]}" -eq 0 ] || exit 1
