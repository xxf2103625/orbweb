#!/usr/bin/env bash
# End-to-end check for `upstreams.*.circuit`: the error-rate breaker, the 503 it answers with, and
# the half-open probe that closes it. Run from the project root: bash tmp/circuit_check.sh
#
# What this fixture is for is the part a unit test cannot reach: that a refused request really
# never reaches a backend, that the refusal looks like a refusal to a client (503 + Retry-After,
# `attempts=0` in the access line) and not like a proxy failure, and that the three metric series
# agree with the transitions that actually happened.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
DIR=tmp/circuit-run
CFG=$DIR/orbweb.yaml
BASE=http://127.0.0.1:18093
ADMIN=http://127.0.0.1:18094
AUTH='Authorization: Bearer circuit-check-pass'
LOG=$DIR/run.log
ERRLOG=$DIR/error.log
ACCESS=$DIR/access.log
BACKEND=http://127.0.0.1:19131
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $(printf '%s' "$2" | head -3)";; esac; }
scrape() { curl -sS -m 5 -H "$AUTH" "$ADMIN/metrics" 2>/dev/null; }
value_of() { # value_of <series> -> 0 when absent
  local v
  v=$(scrape | grep -E "^$1(\{| )" | head -1 | awk '{print $NF}')
  printf '%s' "${v:-0}"
}
req()    { # req <path> -> status code
  curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: app.test' "$BASE$1" 2>/dev/null
}
# 等到某个样本变成期望值。开闸与合闸都是请求驱动的,但抓取与断言之间总有先后,等它而不是改期望值。
until_is() { # until_is <label> <expected> <series>
  local got=""
  for _ in $(seq 40); do
    got=$(value_of "$3")
    [ "$got" = "$2" ] && { ok "$1"; return 0; }
    sleep 0.25
  done
  bad "$1" "want $2, got $got (等了 10s:$3)"
}

cleanup() {
  for pid in "${ORB:-}" "${E1:-}"; do
    [ -n "$pid" ] && kill "$pid" 2>/dev/null
  done
  wait 2>/dev/null
}
trap cleanup EXIT

rm -rf "$DIR" && mkdir -p "$DIR"

cat > "$CFG" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: /tmp/orbweb_circuit.pid
  upgrade_sock: /tmp/orbweb_circuit.sock
  error_log: $PWD/$DIR/error.log
  admin:
    listen: 127.0.0.1:18094
    password: circuit-check-pass

listen:
  - id: web
    addr: 127.0.0.1:18093

upstreams:
  app:
    servers: ["127.0.0.1:19131"]
    # 一发尝试一个后端:失败率算的是「尝试」,把重试预算设成 0 才数得清。被动摘除关掉,否则
    # 后端会被 passive 先摘掉,那条路径就不是熔断的了(两个都想看,就得分开看)。
    retries: 0
    passive:
      enabled: false
    circuit:
      enabled: true
      error_rate: 0.5
      minimum_requests: 4
      window: 60s
      open_for: 6s
      probes: 1

sites:
  - name: one
    server_names: [app.test]
    listen: [web]
    # 路径相对声明它的配置文件,也就是 $DIR。
    access_log: {file: access.log}
    locations:
      - path: /
        upstream: app
YAML

$BIN run -c "$CFG" > "$LOG" 2>&1 & ORB=$!
for _ in $(seq 80); do
  curl -sS -m 2 -o /dev/null "$ADMIN/healthz" 2>/dev/null && break
  sleep 0.25
done
want "orbweb is up" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/healthz")" "200"

# --- 攒够样本:四发全失败,第五发该被闸拒 ---------------------------------------
# 后端不起:每一发都是连接失败,失败率 100%,到 minimum_requests 就该开闸。
for i in 1 2 3 4; do
  want "attempt $i with the backend down is 502" "$(req /)" "502"
done
until_is "the breaker opened after enough evidence" "1" 'orbweb_upstream_breaker_open\{upstream="app"\}'
want "one trip is recorded" "$(value_of 'orbweb_upstream_breaker_transitions_total\{upstream="app",to="open"\}')" "1"

# --- 开闸期间:拒答的形状 -------------------------------------------------------
# 后端此刻起来:开着的闸要把它挡在门外,所以接下来这几发一个都不该到后端。
python3 tmp/echo.py 19131 c1 >/dev/null 2>&1 & E1=$!
for _ in $(seq 40); do
  curl -sS -m 2 -o /dev/null "$BACKEND/hit" 2>/dev/null && break
  sleep 0.25
done
# 后端的 `/hit` 每被读一次自己就加一,所以「没有任何请求到后端」的形状是「正好 +1」——那一次是
# 这次读数本身。
before=$(curl -sS -m 3 "$BACKEND/hit" 2>/dev/null | grep -oE '[0-9]+' | tail -1)
shed_before=$(value_of 'orbweb_upstream_breaker_shed_total\{upstream="app"\}')
codes=""
headers=$(curl -sS -m 10 -D - -o /dev/null -H 'Host: app.test' "$BASE/" 2>/dev/null | tr -d '\r')
codes="$(printf '%s\n' "$headers" | head -1)"
for i in 2 3 4 5; do codes="$codes
$(req /)"; done
want "every request while the breaker is open is 503" \
  "$(printf '%s\n' "$codes" | grep -c '503')" "5"
# 头名在 `http` 里存的就是小写,发出去也是小写:按大小写无关的方式认它。
want "the 503 carries Retry-After with seconds" \
  "$(printf '%s\n' "$headers" | tr 'A-Z' 'a-z' | grep -oE '^retry-after: [0-9]+$' | wc -l | tr -d ' ')" "1"
after=$(curl -sS -m 3 "$BACKEND/hit" 2>/dev/null | grep -oE '[0-9]+' | tail -1)
want "the refused requests never reached the backend" "$after" "$((before + 1))"
want "the refusals are counted as shed" \
  "$(value_of 'orbweb_upstream_breaker_shed_total\{upstream="app"\}')" "$((shed_before + 5))"
# 后端活着、闸开着:这一格必须是 true,否则管理页会显示「一切正常」而访客在拿 503。
has "/status says the breaker is open" \
  "$(curl -sS -m 5 -H "$AUTH" "$ADMIN/status" 2>/dev/null)" '"circuit_open":true'
# 开闸期间每一发都补一条 ERROR 就等于让日志替闸挨打 —— 那正是这一刻要防的事。
want "no error-log line for a refusal" \
  "$(grep -c 'circuit breaker open' "$ERRLOG" 2>/dev/null || echo 0)" "0"

# --- 半开:到期放一条探测,成功就合闸 ------------------------------------------
sleep 7
want "the probe goes through and answers 200" "$(req /)" "200"
until_is "the breaker closed on a successful probe" "1" \
  'orbweb_upstream_breaker_transitions_total\{upstream="app",to="close"\}'
want "the gauge is back to 0" "$(value_of 'orbweb_upstream_breaker_open\{upstream="app"\}')" "0"
shed_after=$(value_of 'orbweb_upstream_breaker_shed_total\{upstream="app"\}')
for i in 1 2 3; do
  want "traffic is back to the backend ($i)" "$(req /)" "200"
done
want "closing the breaker stops the refusals" \
  "$(value_of 'orbweb_upstream_breaker_shed_total\{upstream="app"\}')" "$shed_after"

# --- 访问行:503 那一发要能看出「一发都没试」 ----------------------------------
# attempts=0 是「拒答排在选后端之前」的凭据:它没占 least_conn 的在途计数,也没进重试预算。
line=$(grep ' 503 ' "$ACCESS" 2>/dev/null | tail -1)
has "the access line names the refusal" "$line" 'err="circuit breaker open"'
has "the refused request tried no backend" "$line" "attempts=0"

# --- 探测失败要再开闸 ----------------------------------------------------------
kill "$E1" 2>/dev/null
E1=""
# 闸现在关着,再攒够失败它得能第二次开起来(合闸不是终点)。几发才到线说不准:窗口是 60 s,
# 上面那些成功请求还在里面算分母,所以这里数到出线为止,而不是钉死第几发。
round=""
for i in 1 2 3 4 5 6 7 8; do
  round="$round$(req /)"
  case "$round" in *503) break;; esac
done
has "the second round fails with 502 before it opens" "$round" "502"
has "the second round ends in a refusal" "$round" "503"
want "the breaker opens a second time" \
  "$(value_of 'orbweb_upstream_breaker_transitions_total\{upstream="app",to="open"\}')" "2"
# 到期后的探测打到死后端上:客户端拿 502(探测是真请求,不特殊),闸再开。
sleep 7
want "a failed probe answers 502" "$(req /)" "502"
want "the failed probe reopened the breaker" \
  "$(value_of 'orbweb_upstream_breaker_open\{upstream="app"\}')" "1"

printf '\n%d checks, %d failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" -eq 0 ] || { printf 'failed:\n'; printf '  - %s\n' "${fails[@]}"; exit 1; }
