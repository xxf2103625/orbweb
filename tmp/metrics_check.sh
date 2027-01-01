#!/usr/bin/env bash
# End-to-end check for `/metrics`, `/readyz` and the counters behind them. Run from the project
# root: bash tmp/metrics_check.sh
#
# The point is that a scrape agrees with what actually happened: the request counter equals the
# number of requests sent, the histogram's `_count` equals the same number, a cache HIT shows up as
# a HIT, a rate-limit refusal shows up as a refusal, and `/readyz` goes down when the backends do
# while `/healthz` stays up.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
DIR=tmp/metrics-run
CFG=$DIR/orbweb.yaml
BASE=http://127.0.0.1:18091
ADMIN=http://127.0.0.1:18092
AUTH='Authorization: Bearer metrics-check-pass'
LOG=$DIR/run.log
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $(printf '%s' "$2" | head -3)";; esac; }
# The numeric value of one series, `0` when it is not there.
value_of() { # value_of <series>
  scrape | grep -E "^$1( |\{)" | head -1 | awk '{print $NF}'
}
scrape() { curl -sS -m 5 -H "$AUTH" "$ADMIN/metrics" 2>/dev/null; }
# 主动健康检查是间隔驱动的:第一格 orbweb_backend_healthy 要等第一次探测跑完才有值,恢复也要等
# 那一拍。机器忙的时候探测会落在断言之后,断言就读到 0 —— 那是断言抢跑,不是网关不健康。等它,
# 而不是把期望改成 0(那样这条断言就永远测不到健康了)。
until_is() { # until_is <label> <expected> <shell 片段>
  local got=""
  for _ in $(seq 40); do
    got=$(eval "$3" 2>/dev/null)
    [ "$got" = "$2" ] && { ok "$1"; return 0; }
    sleep 0.25
  done
  bad "$1" "want $2, got $got (等了 10s)"
}
req()    { # req <host> <path> -> status code
  curl -sS -m 10 -o /dev/null -w '%{http_code}' -H "Host: $1" "$BASE$2" 2>/dev/null
}

cleanup() {
  for pid in "${ORB:-}" "${E1:-}" "${E2:-}"; do
    [ -n "$pid" ] && kill "$pid" 2>/dev/null
  done
  wait 2>/dev/null
}
trap cleanup EXIT

rm -rf "$DIR" && mkdir -p "$DIR"
# A throwaway certificate, so the TLS listener has a default certificate to report the expiry of.
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "$DIR/key.pem" -out "$DIR/cert.pem" -days 30 \
  -subj "/CN=metrics.test" -addext "subjectAltName=DNS:metrics.test" \
  >/dev/null 2>&1 || { echo "openssl could not make a certificate"; exit 1; }

cat > "$CFG" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: /tmp/orbweb_metrics.pid
  upgrade_sock: /tmp/orbweb_metrics.sock
  error_log: $PWD/$DIR/error.log
  cache:
    max_bytes: 1m
    max_object_size: 64k
  admin:
    listen: 127.0.0.1:18092
    password: metrics-check-pass
    ready_upstreams: [app-a]

listen:
  - id: web
    addr: 127.0.0.1:18091
  - id: web-tls
    addr: 127.0.0.1:18443
    tls:
      cert: $PWD/$DIR/cert.pem
      key: $PWD/$DIR/key.pem

upstreams:
  app-a:
    servers: ["127.0.0.1:19121", "127.0.0.1:19122"]
    # One connect failure marks a backend down, and it comes back two seconds later: the health
    # gauge and /readyz have to follow that without a restart.
    passive:
      enabled: true
      fall: 1
      fail_timeout: 2s

sites:
  - name: one
    server_names: [one.test]
    listen: [web, web-tls]
    locations:
      - path: /
        upstream: app-a

  - name: cached
    server_names: [cached.test]
    listen: [web]
    locations:
      # /hit is the backend's counted route, and default_ttl is what lets a response the origin
      # says nothing about be stored at all.
      - path: /hit
        upstream: app-a
        cache:
          default_ttl: 60s

  - name: limited
    server_names: [limited.test]
    listen: [web]
    limits:
      rate: 1
      burst: 1
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
YAML

python3 tmp/echo.py 19121 a1 >/dev/null 2>&1 & E1=$!
python3 tmp/echo.py 19122 a2 >/dev/null 2>&1 & E2=$!
sleep 0.5
$BIN run -c "$CFG" > "$LOG" 2>&1 & ORB=$!
# 等到真的 200 为止:`/` 是反代到 app-a 的,502 只说明进程在听而 echo 后端还没起来,而 curl 对
# 502 也是退出 0 —— 弱探针会在这里放行,后面每一条断言就都在对着 502 报错。
for _ in $(seq 80); do
  [ "$(curl -sS -m 2 -o /dev/null -w '%{http_code}' -H 'Host: one.test' "$BASE/")" = 200 ] && break
  sleep 0.25
done

want "the site serves" "$(req one.test /)" "200"

# --- the endpoints themselves -------------------------------------------------
want "GET /healthz is open" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/healthz")" "200"
want "GET /readyz is open" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/readyz")" "200"
want "GET /readyz says so" "$(curl -sS -m 5 "$ADMIN/readyz")" "ready"
want "GET /metrics without the password is 401" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/metrics")" "401"
want "GET /metrics is text" \
  "$(curl -sS -m 5 -D - -o /dev/null -H "$AUTH" "$ADMIN/metrics" | tr -d '\r' | grep -i '^content-type:' | tr -d '\r\n')" \
  "content-type: text/plain; version=0.0.4; charset=utf-8"

body=$(scrape)
has "the exposition names what is running" "$body" "orbweb_build_info{version=\""
has "every metric has a HELP line" "$body" "# HELP orbweb_requests_total"
has "every metric has a TYPE line" "$body" "# TYPE orbweb_requests_total counter"
# 「过载拒收」与「正在停机时丢掉」是两个不同的事实,分开计数,两个都得在文本里。
has "static io rejection counters are exposed" "$body" "orbweb_static_io_rejected_total 0"
has "static io shutdown-drop counter is exposed" "$body" "orbweb_static_io_cancelled_total 0"
# A name that appears as a sample must have been declared first; that is the one rule a scraper
# actually enforces, and it is easy to break by emitting a sample in the wrong place.
missing=""
for name in $(printf '%s\n' "$body" | grep -oE '^[a-z_]+' | sort -u); do
  case "$name" in
    # A histogram is declared once, under its own name; `_bucket`, `_sum` and `_count` are the
    # samples that belong to it and carry no TYPE of their own.
    orbweb_*_bucket|orbweb_*_sum|orbweb_*_count) continue;;
  esac
  printf '%s\n' "$body" | grep -q "^# TYPE $name " || missing="$missing $name"
done
want "no sample is emitted without a TYPE" "$missing" ""

# --- requests and durations ---------------------------------------------------
# The readiness probe and the request above already put a request or two through this site, so
# every count here is a delta against a baseline taken at this point.
one='orbweb_requests_total\{listener="web",site="one",status_class="2xx"\}'
hist='orbweb_request_duration_seconds_count\{listener="web",site="one"\}'
inf='orbweb_request_duration_seconds_bucket\{listener="web",site="one",le="\+Inf"\}'
base=$(value_of "$one")
base_hist=$(value_of "$hist")
base_inf=$(value_of "$inf")
base_up=$(value_of 'orbweb_upstream_attempts_total\{upstream="app-a"\}')
base_up_dur=$(value_of 'orbweb_upstream_duration_seconds_count\{upstream="app-a"\}')
sent=20
for _ in $(seq $sent); do req one.test / > /dev/null; done
want "orbweb_requests_total counts what was sent" \
  "$(( $(value_of "$one") - base ))" "$sent"
want "the histogram counted the same requests" \
  "$(( $(value_of "$hist") - base_hist ))" "$sent"
want "the +Inf bucket is the total" \
  "$(( $(value_of "$inf") - base_inf ))" "$sent"
sum=$(value_of 'orbweb_request_duration_seconds_sum\{listener="web",site="one"\}')
awk -v s="$sum" 'BEGIN { exit (s > 0 && s < 60) ? 0 : 1 }' \
  && ok "the duration sum is a plausible number of seconds ($sum)" \
  || bad "the duration sum is a plausible number of seconds" "$sum"
# Buckets are cumulative: each edge must be at least the one before it, and never exceed `_count`.
awk -v total="$sent" -v base="$base_hist" '
  /^orbweb_request_duration_seconds_bucket\{listener="web",site="one"/ {
    if ($2 < previous || $2 - base > total) { bad = 1 }
    previous = $2
  }
  END { exit bad ? 1 : 0 }
' <<< "$(scrape)" && ok "the buckets are cumulative and never exceed the total" \
  || bad "the buckets are cumulative and never exceed the total" "$(scrape | grep 'duration_seconds_bucket{listener="web",site="one"' | head -3)"
want "the upstream was tried once per request" \
  "$(( $(value_of 'orbweb_upstream_attempts_total\{upstream="app-a"\}') - base_up ))" "$sent"
want "and timed once per request" \
  "$(( $(value_of 'orbweb_upstream_duration_seconds_count\{upstream="app-a"\}') - base_up_dur ))" \
  "$sent"

# --- per backend --------------------------------------------------------------
# 一次尝试只落在一个后端上,所以「各后端之和」必须等于组上的数;对不上就是有一次的尝试没记账
# (或者记了两次)。这一族存在的理由就是回答「组里哪一台」,所以它必须能对回组的账。
bsum() { # bsum METRIC -> 这个 upstream 各后端这一格的和
  awk -v m="$1" 'index($0, m "{upstream=\"app-a\"") == 1 { n += $NF } END { print n + 0 }' <<< "$(scrape)"
}
want "每后端的耗时计数之和等于组上的" \
  "$(bsum orbweb_backend_duration_seconds_count)" \
  "$(value_of 'orbweb_upstream_duration_seconds_count\{upstream="app-a"\}')"
want "新建与复用的连接之和等于尝试数" \
  "$(bsum orbweb_backend_connections_total)" \
  "$(value_of 'orbweb_upstream_attempts_total\{upstream="app-a"\}')"
# 两个后端各两格(新建 / 复用),标签来自配置里的 servers,不是流量。
want "两个后端各有一族序列" \
  "$(scrape | grep -c '^orbweb_backend_connections_total{upstream=\"app-a\",backend=\"127.0.0.1:1912')" "4"
reused=$(awk '/^orbweb_backend_connections_total\{upstream="app-a".*reused="true"\}/ { n += $NF } END { print n + 0 }' <<< "$(scrape)")
[ "${reused:-0}" -ge 1 ] && ok "到后端的连接被复用了(reused=true 有 $reused 次)" \
  || bad "到后端的连接被复用了(reused=true 有数)" "$reused"

# A request that matched no site is counted too, under the name the access log gives it.
req unknown.test / > /dev/null
want 'a request that matched no site is counted under "-"' \
  "$(value_of 'orbweb_requests_total\{listener="web",site="-",status_class="4xx"\}')" "1"

# Nothing is in flight once the requests are done: the guard goes back down on every path.
want "the in-flight gauge is back to zero" \
  "$(value_of 'orbweb_requests_active\{listener="web"\}')" "0"

# --- cache verdicts -----------------------------------------------------------
curl -sS -m 10 -o /dev/null -H 'Host: cached.test' "$BASE/hit"
curl -sS -m 10 -o /dev/null -H 'Host: cached.test' "$BASE/hit"
# The verdict series carries the site's own labels: a graph filtered to one site asks for
# `{site="cached"}`, and a process-wide series would answer it with nothing to sum.
want "a stored response counts as a HIT, under the site that served it" \
  "$(value_of 'orbweb_cache_responses_total\{listener="web",site="cached",verdict="HIT"\}')" "1"
want "and the first one as a MISS" \
  "$(value_of 'orbweb_cache_responses_total\{listener="web",site="cached",verdict="MISS"\}')" "1"
want "a verdict the site never served is still a zero it can be divided by" \
  "$(value_of 'orbweb_cache_responses_total\{listener="web",site="cached",verdict="BYPASS"\}')" "0"
want "and only the site that served them publishes the family, five verdicts and nothing else" \
  "$(curl -sS -m 5 -H "$AUTH" "$ADMIN/metrics" | grep -c '^orbweb_cache_responses_total{')" "5"
want "the store reports the bytes it holds" \
  "$(value_of 'orbweb_cache_bytes_held')" \
  "$(curl -sS -m 5 -H "$AUTH" "$ADMIN/status" | python3 -c 'import json,sys; print(json.load(sys.stdin)["cache"]["bytes_held"])')"
want "and the budget it was built with" \
  "$(value_of 'orbweb_cache_budget_bytes')" "1048576"
want "completed fills release their byte reservation" \
  "$(value_of 'orbweb_cache_fill_bytes')" "0"
want "completed fills release their active slot" \
  "$(value_of 'orbweb_cache_fills_active')" "0"

# --- limit rejections ---------------------------------------------------------
codes=""
for _ in $(seq 5); do codes="$codes$(req limited.test /) "; done
case "$codes" in *"429 "*) ok "the rate limit refused something ($codes)";; *) bad "the rate limit refused something" "$codes";; esac
rejected=$(value_of 'orbweb_limit_rejected_total\{listener="web",site="limited",kind="rate"\}')
[ "${rejected:-0}" -ge 1 ] && ok "the refusal is counted ($rejected)" \
  || bad "the refusal is counted" "$rejected"
want "nothing was refused for concurrency" \
  "$(value_of 'orbweb_limit_rejected_total\{listener="web",site="limited",kind="concurrent"\}')" "0"
keys=$(value_of 'orbweb_rate_limit_keys')
[ "${keys:-0}" -ge 1 ] && ok "the rate table reports the keys it tracks ($keys)" \
  || bad "the rate table reports the keys it tracks" "$keys"

# --- backend health and readiness --------------------------------------------
until_is "both backends are healthy" 2 \
  "scrape | grep -c '^orbweb_backend_healthy{upstream=\"app-a\".* 1\$'"

kill "$E1" 2>/dev/null; kill "$E2" 2>/dev/null
# One failed connect marks a backend down (`fall: 1`), so a single request is enough.
want "a dead backend answers 502" "$(req one.test /)" "502"
want "and stops being healthy" \
  "$(scrape | grep -c '^orbweb_backend_healthy{upstream="app-a".* 1$')" "0"
want "/readyz goes down with the backends" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/readyz")" "503"
has "and names the upstream that is empty" "$(curl -sS -m 5 "$ADMIN/readyz")" "app-a"
# 「为什么转移」必须看得见:组的指标只有 attempts 之和,说不出是哪一台、为什么不要它。
connect_fail=$(awk '/^orbweb_backend_failures_total\{upstream="app-a".*reason="connect"\}/ { n += $NF } END { print n + 0 }' <<< "$(scrape)")
[ "${connect_fail:-0}" -ge 1 ] && ok "连不上记在 reason=connect 那一格($connect_fail)" \
  || bad "连不上记在 reason=connect 那一格" "$connect_fail"
want "/healthz stays up: a restart fixes nothing here" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/healthz")" "200"

python3 tmp/echo.py 19121 a1 >/dev/null 2>&1 & E1=$!
python3 tmp/echo.py 19122 a2 >/dev/null 2>&1 & E2=$!
# `fail_timeout: 2s` is the wait; the passive mark expires on its own.
sleep 3
until_is "the backends come back" 200 "req one.test /"
until_is "and /readyz comes back with them" 200 \
  "curl -sS -m 5 -o /dev/null -w '%{http_code}' $ADMIN/readyz"

# --- certificates and configuration ------------------------------------------
expiry=$(value_of 'orbweb_cert_expiry_days\{domain="metrics.test"\}')
awk -v d="$expiry" 'BEGIN { exit (d > 28 && d <= 30) ? 0 : 1 }' \
  && ok "the listener's certificate reports its days left ($expiry)" \
  || bad "the listener's certificate reports its days left" "$expiry"

version=$(curl -sS -m 5 -H "$AUTH" "$ADMIN/status" | python3 -c 'import json,sys; print(json.load(sys.stdin)["version"])')
want "the scrape agrees with /status on the configuration version" \
  "$(value_of 'orbweb_config_version')" "$version"
want "and says the last apply worked" \
  "$(value_of 'orbweb_config_last_apply_success')" "1"

# A refused apply has to be visible: the version does not move, so without this a scrape cannot
# tell "nothing has changed" from "every attempt is failing".
current=$(curl -sS -m 5 -H "$AUTH" "$ADMIN/config")
broken=$(printf '%s' "$current" | python3 -c 'import sys; print(sys.stdin.read().replace("threads: 2", "threads: 2\n  nosuchkey: 1"))')
want "a broken write is refused" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X PUT -H "$AUTH" -H "If-Match: \"$version\"" -H 'Content-Type: application/yaml' --data-raw "$broken" "$ADMIN/config")" "422"
want "and shows up as a failed apply" \
  "$(value_of 'orbweb_config_last_apply_success')" "0"
want "the version did not move" \
  "$(value_of 'orbweb_config_version')" "$version"
good=$(printf '%s' "$current" | python3 -c 'import sys; print(sys.stdin.read().replace("threads: 2", "threads: 2\n  max_retries: 3"))')
want "a good write applies" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X PUT -H "$AUTH" -H "If-Match: \"$version\"" -H 'Content-Type: application/yaml' --data-raw "$good" "$ADMIN/config")" "200"
want "and the gauge says so again" \
  "$(value_of 'orbweb_config_last_apply_success')" "1"
want "the version moved by one" \
  "$(value_of 'orbweb_config_version')" "$((version + 1))"

# --- the log level knob -------------------------------------------------------
# A debug line the harness can summon on purpose: an SNI nobody holds a certificate for.
sni_miss() {
  echo | openssl s_client -connect 127.0.0.1:18443 -servername nosuch.test >/dev/null 2>&1
}
level_of() {
  curl -sS -m 5 -H "$AUTH" "$ADMIN/log/level" |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["level"])'
}
want "the threshold starts at info" "$(level_of)" "info"
sni_miss
want "at info the debug line is not written" "$(grep -c 'no certificate for SNI' "$LOG")" "0"
want "a level that is not a level is refused" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X PUT -H "$AUTH" \
     -H 'Content-Type: application/json' -d '{"level":"chatty"}' "$ADMIN/log/level")" "422"
want "PUT /log/level debug answers with what it set" \
  "$(curl -sS -m 5 -X PUT -H "$AUTH" -H 'Content-Type: application/json' -d '{"level":"debug"}' \
     "$ADMIN/log/level" | python3 -c 'import json,sys; print(json.load(sys.stdin)["level"])')" \
  "debug"
want "and GET agrees" "$(level_of)" "debug"
sni_miss
grep -q "no certificate for SNI" "$LOG" &&
  ok "debug lines appear the moment they are asked for" ||
  bad "debug lines appear the moment they are asked for" "$(tail -3 "$LOG")"
grep -q "log level set to debug over the Admin API" "$LOG" &&
  ok "the change is recorded before the threshold moves" ||
  bad "the change is recorded before the threshold moves" "$(tail -3 "$LOG")"
seen=$(grep -c 'no certificate for SNI' "$LOG")
curl -sS -m 5 -o /dev/null -X PUT -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"level":"info"}' "$ADMIN/log/level"
sni_miss
want "and stop again when it is turned back down" \
  "$(grep -c 'no certificate for SNI' "$LOG")" "$seen"

# --- what a reload does to the counters --------------------------------------
before=$(value_of 'orbweb_requests_total\{listener="web",site="one",status_class="2xx"\}')
for _ in $(seq 3); do req one.test / > /dev/null; done
curl -sS -m 5 -o /dev/null -X POST -H "$AUTH" "$ADMIN/reload"
want "a reload does not reset the counters" \
  "$(value_of 'orbweb_requests_total\{listener="web",site="one",status_class="2xx"\}')" \
  "$((before + 3))"

# --- a site added by reload gets its own series -------------------------------
added=$(printf '%s' "$current" | python3 -c '
import sys
text = sys.stdin.read()
text += """
  - name: later
    server_names: [later.test]
    listen: [web]
    locations:
      - path: /
        return: {status: 204}
"""
print(text)')
version=$(curl -sS -m 5 -H "$AUTH" "$ADMIN/status" | python3 -c 'import json,sys; print(json.load(sys.stdin)["version"])')
want "the new site applies" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X PUT -H "$AUTH" -H "If-Match: \"$version\"" -H 'Content-Type: application/yaml' --data-raw "$added" "$ADMIN/config")" "200"
req later.test / > /dev/null
want "and starts being counted under its own name" \
  "$(value_of 'orbweb_requests_total\{listener="web",site="later",status_class="2xx"\}')" "1"

echo
if [ "${#fails[@]}" -eq 0 ]; then
  printf '%d checks passed, 0 failed\n' "$pass"
else
  printf '%d passed, %d failed:\n' "$pass" "${#fails[@]}"
  for f in "${fails[@]}"; do printf '  - %s\n' "$f"; done
  exit 1
fi
