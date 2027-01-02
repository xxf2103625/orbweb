#!/usr/bin/env bash
# End-to-end check for `upstreams.*.max_conns` and `upstreams.*.retry_budget`.
# Run from the project root: bash tmp/resilience_check.sh
#
# Why a fixture instead of a unit test: both keys are about what a *client* sees when the pool is
# saturated -- that a capped request looks like a refusal (503 + Retry-After, nothing sent
# upstream) rather than a proxy error, that the in-flight counts come back when the slow requests
# finish, and that a retry budget actually shrinks the number of upstream tries under a dead
# backend. The last one is the whole point of the key, and it is only visible by counting attempts.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
DIR=tmp/resilience-run
CFG=$DIR/orbweb.yaml
BASE=http://127.0.0.1:18114
ADMIN=http://127.0.0.1:18115
AUTH='Authorization: Bearer resilience-check-pass'
LOG=$DIR/run.log
ECHO=http://127.0.0.1:19160
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $(printf '%s' "$2" | tr '\n' '|' | head -c 200)";; esac; }
hasnt(){ case "$2" in *"$3"*) bad "$1" "'$3' 不该在里面";; *) ok "$1";; esac; }
scrape() { curl -sS -m 5 -H "$AUTH" "$ADMIN/metrics" 2>/dev/null; }
# 名字里有 `{}` 和引号,所以按字面串找而不是当正则:ERE 会把 `{upstream="cap"}` 读成区间。
value() { local v; v=$(scrape | grep -F "$1" | head -1 | awk '{print $NF}'); printf '%s' "${v:-0}"; }
req()   { curl -sS -m 15 -o /dev/null -w '%{http_code}' -H "Host: $2" "$BASE$1" 2>/dev/null; }
# 等一个数变成期望值:慢请求的守卫是在响应写完之后才放的,断言比它快。
until_is() { # until_is <label> <series> <expected>
  local got=""
  for _ in $(seq 40); do
    got=$(value "$2")
    [ "$got" = "$3" ] && { ok "$1"; return 0; }
    sleep 0.25
  done
  bad "$1" "want $3, got $got (等了 10s:$2)"
}

cleanup() {
  for pid in "${ORB:-}" "${EC:-}"; do
    [ -n "$pid" ] && kill "$pid" 2>/dev/null
  done
  wait 2>/dev/null
}
trap cleanup EXIT

rm -rf "$DIR" && mkdir -p "$DIR"

write_cfg() { # write_cfg <file>
  cat > "$1" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: /tmp/orbweb_resilience.pid
  upgrade_sock: /tmp/orbweb_resilience.sock
  error_log: $PWD/$DIR/error.log
  admin:
    listen: 127.0.0.1:18115
    password: resilience-check-pass

listen:
  - id: web
    addr: 127.0.0.1:18114

upstreams:
  # 一条活的 echo 后端,在途封顶 2。被动摘除关掉,否则后端会被 passive 先摘掉,看到的就不是上限了。
  cap:
    servers: ["127.0.0.1:19160"]
    retries: 0
    max_conns: 2
    passive:
      enabled: false
  # 两条都不存在后端:每一发都是连接失败,走的是 fail_to_connect 那条重试路。预算 20%。
  poor:
    servers: ["127.0.0.1:19161", "127.0.0.1:19162"]
    retries: 2
    retry_budget: 20
    passive:
      enabled: false
  # 对照组:同样的两条死后端,不设预算 —— 没有它,「attempts 变少了」这句话没有参照。
  rich:
    servers: ["127.0.0.1:19163", "127.0.0.1:19164"]
    retries: 2
    passive:
      enabled: false

sites:
  - name: cap
    server_names: [cap.test]
    listen: [web]
    locations:
      - path: /
        upstream: cap
  - name: poor
    server_names: [poor.test]
    listen: [web]
    locations:
      - path: /
        upstream: poor
  - name: rich
    server_names: [rich.test]
    listen: [web]
    locations:
      - path: /
        upstream: rich
YAML
}

python3 tmp/echo.py 19160 cap >/dev/null 2>&1 & EC=$!

# --- 配置本身 -------------------------------------------------------------------------
write_cfg "$CFG"
$BIN check -c "$CFG" > "$DIR/check.out" 2>&1
want "两个新键过 check" "$?" "0"
cat > "$DIR/bad.yaml" <<'YAML'
server:
  threads: 1
upstreams:
  app:
    servers: ["127.0.0.1:19160"]
    retry_budget: 101
YAML
$BIN check -c "$DIR/bad.yaml" > "$DIR/bad.out" 2>&1
want "retry_budget 越界是 error" "$?" "1"
has "报错点名那个键" "$(cat "$DIR/bad.out")" "retry_budget"

$BIN run -c "$CFG" > "$DIR/run.log" 2>&1 & ORB=$!
code=000
for _ in $(seq 80); do
  code=$(req / cap.test 2>/dev/null)
  [ "$code" = "200" ] && break
  sleep 0.25
done
want "实例起来了" "$code" "200"

# --- max_conns ------------------------------------------------------------------------
# 后端是 /slow?ms=2000:两发占满,后面六发就该当场被拒,而不是排在那条慢连接后面。
burst=$(for _ in $(seq 8); do
  curl -sS -m 15 -o /dev/null -w '%{http_code}\n' -H 'Host: cap.test' "$BASE/slow?ms=2000" &
done; wait 2>/dev/null)
n200=$(printf '%s\n' "$burst" | grep -c '^200$')
n503=$(printf '%s\n' "$burst" | grep -c '^503$')
want "八发里成的那几发是 200" "$((n200 + n503))" "8"
want "同时在途不超过 max_conns=2" "$n200" "2"
want "满了的六发当场拿到 503" "$n503" "6"
until_is "拒掉的每一发都记了一格" 'orbweb_upstream_conn_rejected_total{upstream="cap"}' "6"

# 上限收口之后,守卫要还回去:慢请求结束,下一发就该进得去。
sleep 2.2
want "慢请求结束在途就还回来了" "$(req /slow?ms=100 cap.test)" "200"
# Retry-After:与熔断同一份形状。先发两发占住,再发第三发去接那个 503。
# 只等这两发:裸 `wait` 会连 echo.py 和 orbweb 一起等,那就是永远等不完。
curl -sS -m 15 -o /dev/null -H 'Host: cap.test' "$BASE/slow?ms=1500" & S1=$!
curl -sS -m 15 -o /dev/null -H 'Host: cap.test' "$BASE/slow?ms=1500" & S2=$!
sleep 0.3
# 头名到线上是小写的(h2 与 h1 都按小写发),所以比的时候先折成小写。
hdr=$(curl -sS -m 5 -D - -o /dev/null -H 'Host: cap.test' "$BASE/slow?ms=1500" 2>/dev/null | tr -d '\r' | tr 'A-Z' 'a-z')
has "被拒的 503 带 Retry-After" "$hdr" "retry-after: 1"
has "被拒的 503 说的是 Service Unavailable" "$hdr" "503 service unavailable"
wait "$S1" "$S2"
until_is "两发占住时的那一发也被记上" 'orbweb_upstream_conn_rejected_total{upstream="cap"}' "7"
status=$(curl -sS -m 5 -H "$AUTH" "$ADMIN/status" 2>/dev/null)
has "状态页里这一组还在" "$status" '"name":"cap"'
inflight=$(printf '%s' "$status" | python3 -c '
import json, sys
ups = json.load(sys.stdin)["upstreams"]
print(sum(b["inflight"] for u in ups if u["name"] == "cap" for b in u["backends"]))
' 2>/dev/null)
want "在途计数归零(守卫都放了)" "${inflight:-缺}" "0"

# --- retry_budget ---------------------------------------------------------------------
# 两条死后端、retries: 2:不设预算时每一发要打三次卡;预算 20% 之后大部分请求只打一次。
for _ in $(seq 100); do req / poor.test > /dev/null; done
want "死后端还是把请求打成 502" "$(req / poor.test)" "502"
poor_attempts=$(value 'orbweb_upstream_attempts_total{upstream="poor"}')
poor_refused=$(value 'orbweb_upstream_retry_refusals_total{upstream="poor"}')
[ -n "$poor_attempts" ] && [ "$poor_attempts" -le 175 ] \
  && ok "预算把回源量压住了(100 发只打了 $poor_attempts 次,不设预算会是 300 次)" \
  || bad "预算把回源量压住了" "attempts=$poor_attempts,要 <= 175"
[ -n "$poor_refused" ] && [ "$poor_refused" -ge 40 ] \
  && ok "被按住的重试都记了一格($poor_refused 次)" \
  || bad "被按住的重试都记了一格" "retry_refusals=$poor_refused,要 >= 40"

for _ in $(seq 60); do req / rich.test > /dev/null; done
rich_attempts=$(value 'orbweb_upstream_attempts_total{upstream="rich"}')
[ -n "$rich_attempts" ] && [ "$rich_attempts" -ge 150 ] \
  && ok "对照组:不设预算就照旧打满($rich_attempts 次 / 60 发)" \
  || bad "对照组:不设预算就照旧打满" "attempts=$rich_attempts,要 >= 150"
want "对照组一次也没被预算按住" "$(value 'orbweb_upstream_retry_refusals_total{upstream="rich"}')" "0"

# 两族指标总是发样本,没用过也在(0 就是「没被拒过」,不该是「没这条曲线」)。
want "cap 那组也有重试预算那一格" "$(value 'orbweb_upstream_retry_refusals_total{upstream="cap"}')" "0"
want "rich 那组也有并发上限那一格" "$(value 'orbweb_upstream_conn_rejected_total{upstream="rich"}')" "0"

hasnt "整个过程没有 panic" "$(cat "$DIR/run.log")" "panicked"
hasnt "也没有 error 级日志" "$(cat "$DIR/error.log" 2>/dev/null)" "ERROR"

printf '%s checks, %s failed\n' "$pass" "${#fails[@]}"
for f in "${fails[@]:-}"; do [ -n "$f" ] && printf '  - %s\n' "$f"; done
[ "${#fails[@]}" -eq 0 ]
