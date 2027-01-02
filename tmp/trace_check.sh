#!/usr/bin/env bash
# End-to-end check for `server.trace`:OTLP 导出、采样口径、脱敏,以及最要紧的一条 ——
# collector 坏了、慢了、队列满了,请求一律照走。
# Run from the project root: bash tmp/trace_check.sh
#
# 单测能验解析与编码,但验不出「后端真收到了 traceparent」、「query 里的凭据真没进导出」
# 和「导出线程被按住两秒时 300 发请求一发不掉」。最后那条是 docs/15 验收的实体。
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
DIR=tmp/trace-run
CFG=$DIR/orbweb.yaml
CFG0=$DIR/trace0.yaml
CFG_OFF=$DIR/off.yaml
WEB=http://127.0.0.1:18105
WEB0=http://127.0.0.1:18109
ADMIN=http://127.0.0.1:18108
AUTH='Authorization: Bearer trace-check-pass'
BKPORT=19145
COLPORT=19146
COL0PORT=19149
COLLPORT=19148
DEADPORT=19147
SPANS=$DIR/spans.jsonl
SPANS0=$DIR/spans0.jsonl
MODE=$DIR/mode
PICK=$DIR/pick.py
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $(printf '%s' "$2" | tr '\n' '|' | head -c 240)";; esac; }
hasnt(){ case "$2" in *"$3"*) bad "$1" "'$3' 不该在里面";; *) ok "$1";; esac; }
lines() { wc -l < "$1" | tr -d ' '; }

cleanup() {
  for pid in "${ORB:-}" "${ORB0:-}" "${ORBB:-}" "${BK:-}" "${COL:-}" "${COL0:-}" "${COLL:-}"; do
    [ -n "$pid" ] && kill "$pid" 2>/dev/null
  done
  wait 2>/dev/null
}
trap cleanup EXIT

rm -rf "$DIR" && mkdir -p "$DIR"
: > "$SPANS"; : > "$SPANS0"; echo 200 > "$MODE"

# 从 collector 收到的一批里挑 span:`pick.py traceId <id>` 打匹配的那条(压缩 JSON)。
cat > "$PICK" <<'PY'
import json
import sys

key, want = sys.argv[1], sys.argv[2]
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        doc = json.loads(line)
    except json.JSONDecodeError:
        continue
    for rs in doc.get("resourceSpans", []):
        for ss in rs.get("scopeSpans", []):
            for s in ss.get("spans", []):
                if s.get(key) == want:
                    print(json.dumps(s, separators=(",", ":")))
PY

cat > "$DIR/base.yaml" <<YAML
server:
  threads: 4
  daemon: false
  grace_period: 1s
  shutdown_drain: 1s
  error_log: $PWD/$DIR/error.log
  access_log:
    file: $PWD/$DIR/access.log
  admin:
    listen: 127.0.0.1:18108
    password: trace-check-pass
  trace:
    enabled: true
    endpoint: http://127.0.0.1:@COL@/v1/traces
    sample_ratio: @RATIO@
    service_name: orbweb-check
    flush_interval: 200ms
    batch_size: 8
    queue_size: 64

listen:
  - id: web
    addr: 127.0.0.1:@WEBPORT@

upstreams:
  live:
    servers: ["127.0.0.1:@BKPORT@"]
  dead:
    servers: ["127.0.0.1:@DEADPORT@"]
    retries: 0

sites:
  - name: tr
    server_names: [tr.test]
    listen: [web]
    locations:
      - path: /
        upstream: live
      # 回源全失败:502 是网关自己落笔的码,也是「5xx 一律导出」的判据。
      - path: /dead/
        upstream: dead
      # 配置明说这个头不要出去,网关就不该补。
      - path: /nocopy/
        upstream: live
        clear_request_headers: [traceparent]
YAML
fill() { # fill <ratio> <webport> <collector-port> <outfile>
  sed -e "s/@RATIO@/$1/" -e "s/@WEBPORT@/$2/" -e "s/@COL@/$3/" \
      -e "s/@BKPORT@/$BKPORT/" -e "s/@DEADPORT@/$DEADPORT/" "$DIR/base.yaml" > "$4"
}
fill 1.0 18105 "$COLPORT" "$CFG"
fill 0.0 18109 "$COL0PORT" "$CFG0"
# 追踪整段不写:客户端带来的 traceparent 要原样转给后端,网关一个字节都不加。
sed '/^  trace:/,/queue_size: 64$/d' "$CFG" \
  | sed -e 's/18105/18109/' -e 's/18108/18110/' > "$CFG_OFF"

# --- 配置校验:开了追踪就要真能导出去 ------------------------------------------------
$BIN check -c "$CFG" >/dev/null 2>&1; want "配置过 check" "$?" "0"
sed 's#sample_ratio: 1.0#sample_ratio: 2.0#' "$CFG" > "$DIR/bad-ratio.yaml"
out=$($BIN check -c "$DIR/bad-ratio.yaml" 2>&1)
has "比例出格被拒" "$out" "sample_ratio"
sed 's#http://127.0.0.1#https://127.0.0.1#' "$CFG" > "$DIR/bad-scheme.yaml"
out=$($BIN check -c "$DIR/bad-scheme.yaml" 2>&1)
has "https 的 endpoint 被拒并说清只支持 http" "$out" "只支持 \`http://\`"
cat > "$DIR/bad-hdr.yaml" <<YAML
server:
  trace:
    enabled: true
    endpoint: http://127.0.0.1:19999/x
    headers:
      X-T: "a\nb: c"
listen:
  - id: web
    addr: 127.0.0.1:18105
sites:
  - name: tr
    server_names: [tr.test]
    listen: [web]
    locations:
      - path: /
        return: 200
YAML
out=$($BIN check -c "$DIR/bad-hdr.yaml" 2>&1)
has "头值里的换行被拒(那是往 collector 的请求里塞一行)" "$out" "换行"

# --- 起服务 ------------------------------------------------------------------------
python3 tmp/echo.py "$BKPORT" bk >/dev/null 2>&1 & BK=$!
python3 tmp/collector.py "$COLPORT" "$SPANS" "$MODE" >/dev/null 2>&1 & COL=$!
python3 tmp/collector.py "$COL0PORT" "$SPANS0" >/dev/null 2>&1 & COL0=$!
sleep 0.5
$BIN run -c "$CFG" > "$DIR/run.log" 2>&1 & ORB=$!
for _ in $(seq 80); do
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Host: tr.test" "$WEB/" 2>/dev/null)
  [ "$code" = "200" ] && break
  sleep 0.25
done
want "服务起来了" "$code" "200"

# --- 一条正常答话:后端与 collector 看到的必须对得上 -----------------------------------
seen=$(curl -sS -m 5 -H "Host: tr.test" "$WEB/" 2>/dev/null)
has "后端收到了 traceparent" "$seen" '"traceparent": "00-'
tp=$(printf '%s' "$seen" | python3 -c 'import json,sys; print(json.load(sys.stdin)["traceparent"])')
tpid=$(printf '%s' "$tp" | cut -d- -f2)
tpspan=$(printf '%s' "$tp" | cut -d- -f3)
want "传下去的是「要采」" "$(printf '%s' "$tp" | cut -d- -f4)" "01"

sleep 1
has "collector 收到了导出" "$(cat "$SPANS")" '"service.name"'
has "服务名是配的那个" "$(cat "$SPANS")" "orbweb-check"
one=$(grep -F "\"traceId\":\"$tpid\"" "$SPANS" | python3 "$PICK" traceId "$tpid" | head -1)
has "导出的那条就是这一发的 trace id" "$one" "\"traceId\":\"$tpid\""
has "span 名是方法 + 命中的 location" "$one" '"name":"GET /"'
has "属性里有剥掉 query 的路径" "$one" '"key":"url.path","value":{"stringValue":"/"}'
has "属性里有状态码" "$one" '"key":"http.response.status_code","value":{"intValue":"200"}'
has "属性里有站点名" "$one" '"key":"orbweb.site"'
has "属性里有协议版本" "$one" '"key":"http.protocol.version"'
rootspan=$(printf '%s' "$one" | python3 -c 'import json,sys; print(json.load(sys.stdin)["spanId"])')
want "后端那条的 parent 就是网关这一段" "$tpspan" "$rootspan"
rid=$(printf '%s' "$one" | python3 -c '
import json,sys
s=json.load(sys.stdin)
for a in s["attributes"]:
    if a["key"]=="orbweb.request.id": print(a["value"]["stringValue"])')
want "span 的 request id 能在访问行里查到" "$(grep -c "rid=$rid" "$DIR/access.log" 2>/dev/null)" "1"
child=$(grep -F "\"parentSpanId\":\"$rootspan\"" "$SPANS" | python3 "$PICK" parentSpanId "$rootspan" | head -1)
has "回源那一段单独一条 span" "$child" '"name":"upstream live"'
has "子 span 写了后端地址" "$child" "orbweb.backend"
has "子 span 写了几次尝试" "$child" '"key":"orbweb.attempts","value":{"intValue":"1"}'

# --- 脱敏:query 里的凭据不能进导出 --------------------------------------------------
curl -sS -m 5 -o /dev/null -H "Host: tr.test" "$WEB/search?access_token=SEKRIT321" 2>/dev/null
sleep 1
hasnt "query 里的凭据没进导出" "$(cat "$SPANS")" "SEKRIT321"
has "路径本身照原样导出(剥的是 query 不是 path)" "$(cat "$SPANS")" \
  '"key":"url.path","value":{"stringValue":"/search"}'

# --- 上游带来的追踪:接着走,不重掷 ---------------------------------------------------
INCOMING="00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01"
seen=$(curl -sS -m 5 -H "Host: tr.test" -H "traceparent: $INCOMING" "$WEB/" 2>/dev/null)
tp=$(printf '%s' "$seen" | python3 -c 'import json,sys; print(json.load(sys.stdin)["traceparent"])')
want "trace id 沿用上游那条" "$(printf '%s' "$tp" | cut -d- -f2)" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
hasnt "但 span id 换成了网关这一段(否则后端成了兄弟)" "$(printf '%s' "$tp" | cut -d- -f3)" "bbbbbbbbbbbbbbbb"
sleep 1
has "导出的那条挂在上游的 span 下面" "$(cat "$SPANS")" '"traceId":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"'
has "parentSpanId 就是上游给的 span" "$(cat "$SPANS")" '"parentSpanId":"bbbbbbbbbbbbbbbb"'

# --- 采样比例不是热加载项 --------------------------------------------------------------
# 悄悄收下改动的结果是「reload 成功而比例还是旧的」,追东西的人最不想听到这句。
sed 's#sample_ratio: 1.0#sample_ratio: 0.5#' "$CFG" > "$CFG.tmp" && mv "$CFG.tmp" "$CFG"
r=$(curl -sS -m 10 -o "$DIR/reload.out" -w '%{http_code}' -X POST -H "$AUTH" "$ADMIN/reload" 2>/dev/null)
want "改采样比例被拒而不是报成功" "$r" "409"
has "拒绝时点名是哪一块" "$(cat "$DIR/reload.out")" "server.trace"
sed 's#sample_ratio: 0.5#sample_ratio: 1.0#' "$CFG" > "$CFG.tmp" && mv "$CFG.tmp" "$CFG"

# --- 配置说这个头不要出去 -------------------------------------------------------------
hasnt "clear_request_headers 点名的头不会被补回去" \
  "$(curl -sS -m 5 -H "Host: tr.test" "$WEB/nocopy/" 2>/dev/null)" '"traceparent": "00-'

# --- 5xx 一律导出:第二个实例把比例压到 0 ---------------------------------------------
$BIN run -c "$CFG0" > "$DIR/run0.log" 2>&1 & ORB0=$!
for _ in $(seq 80); do
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Host: tr.test" "$WEB0/" 2>/dev/null)
  [ "$code" = "200" ] && break
  sleep 0.25
done
want "第二个实例起来了(比例 0)" "$code" "200"
# 启动探测那几发里可能有 502(后端还没热),它们是真的该导出的 —— 先让它们落进文件再数。
sleep 1
before=$(lines "$SPANS0")
curl -sS -m 5 -o /dev/null -H "Host: tr.test" "$WEB0/" 2>/dev/null
sleep 1
want "比例 0:自己起头的正常答话一条都不导" "$(lines "$SPANS0")" "$before"
# 上游说「这一发要采」就必须采,本机比例不算数:否则一条跨服务的追踪会被每一跳各裁一遍,
# 最后留下三截互不相干的碎片。
curl -sS -m 5 -o /dev/null -H "Host: tr.test" -H "traceparent: $INCOMING" "$WEB0/" 2>/dev/null
sleep 1
has "上游说采的那一条照样导(本机比例不算数)" "$(cat "$SPANS0")" \
  '"traceId":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"'
before=$(lines "$SPANS0")
want "回不了源是 502" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Host: tr.test" "$WEB0/dead/" 2>/dev/null)" "502"
sleep 1
has "但 5xx 那一发照样导出" "$(cat "$SPANS0")" '"name":"GET /dead/"'
has "并且标成 ERROR" "$(cat "$SPANS0")" '"status":{"code":2}'

# --- 最要紧的一条:导出坏了、慢了,请求不掉 --------------------------------------------
echo 500 > "$MODE"
codes=$(for _ in $(seq 20); do
  curl -sS -m 5 -o /dev/null -w '%{http_code} ' -H "Host: tr.test" "$WEB/" 2>/dev/null
done)
want "collector 拒收时 20 发全过" "$(printf '%s\n' $codes | grep -c '^200$')" "20"
m=$(curl -sS -m 5 -H "$AUTH" "$ADMIN/metrics" 2>/dev/null)
has "指标里有「导出成功」的族" "$m" "orbweb_trace_exported_total"
has "指标里有「队列深度」" "$m" "orbweb_trace_queue_depth"
fail=$(printf '%s' "$m" | sed -n 's/^orbweb_trace_export_failures_total \([0-9]*\).*/\1/p' | head -1)
lost=$(printf '%s' "$m" | sed -n 's/^orbweb_trace_lost_total \([0-9]*\).*/\1/p' | head -1)
[ "${fail:-0}" -gt 0 ] 2>/dev/null && ok "导出失败被计数($fail 次)" \
  || bad "导出失败被计数" "orbweb_trace_export_failures_total=$fail"
[ "${lost:-0}" -gt 0 ] 2>/dev/null && ok "因失败丢掉的 span 被计数($lost 条)" \
  || bad "因失败丢掉的 span 被计数" "orbweb_trace_lost_total=$lost"

# 把导出线程按住两秒,再灌 300 发:有界队列必然满,满了只能丢 —— 而丢的代价不能落在请求上。
echo slow > "$MODE"
codes=$(for _ in $(seq 300); do
  curl -sS -m 5 -o /dev/null -w '%{http_code} ' -H "Host: tr.test" "$WEB/" 2>/dev/null
done)
want "导出线程被按住时 300 发全过" "$(printf '%s\n' $codes | grep -c '^200$')" "300"
drop=$(curl -sS -m 5 -H "$AUTH" "$ADMIN/metrics" 2>/dev/null \
  | sed -n 's/^orbweb_trace_dropped_total \([0-9]*\).*/\1/p' | head -1)
[ "${drop:-0}" -gt 0 ] 2>/dev/null && ok "队列满了就丢而不是等($drop 条)" \
  || bad "队列满了就丢而不是等" "orbweb_trace_dropped_total=$drop"
echo 200 > "$MODE"

# --- 追踪整段不写:一个字都不加,一个字节都不导 -----------------------------------------
kill -TERM "$ORB0" 2>/dev/null
wait "$ORB0" 2>/dev/null
ORB0=""
hasnt "停机过程没有 panic" "$(cat "$DIR/run0.log")" "panicked"
$BIN run -c "$CFG_OFF" > "$DIR/runoff.log" 2>&1 & ORB0=$!
for _ in $(seq 80); do
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Host: tr.test" "$WEB0/" 2>/dev/null)
  [ "$code" = "200" ] && break
  sleep 0.25
done
want "没配追踪的实例起来了" "$code" "200"
before=$(lines "$SPANS0")
seen=$(curl -sS -m 5 -H "Host: tr.test" -H "traceparent: $INCOMING" "$WEB0/" 2>/dev/null)
want "客户端带来的 traceparent 原样转给后端" \
  "$(printf '%s' "$seen" | python3 -c 'import json,sys; print(json.load(sys.stdin)["traceparent"])')" \
  "$INCOMING"
sleep 1
want "也没往 collector 导任何东西" "$(lines "$SPANS0")" "$before"
hasnt "那个实例也没有 panic" "$(cat "$DIR/runoff.log")" "panicked"
# --- 批次按字节封顶 ------------------------------------------------------------------
# 实测过的坑:`batch_size` 调到 4096 时单批 JSON 是 4,168,176 字节,而 nginx 反代 OTLP 的
# `client_max_body_size` 默认 1 MiB —— 每一批都吃 413,`exported` 永远是 0、只有 `lost` 在涨,
# 而且不会自愈。所以条数之外还要按字节封顶,超了拆段发。
LIMSPANS=$DIR/limit-spans.jsonl
: > "$LIMSPANS"; echo 'limit:8000' > "$DIR/limit.mode"
python3 tmp/collector.py "$COLLPORT" "$LIMSPANS" "$DIR/limit.mode" >/dev/null 2>&1 & COLL=$!
CFG_BIG=$DIR/big.yaml
sed -e 's/18105/18112/g' -e 's/18108/18113/g' -e "s#127.0.0.1:$COLPORT#127.0.0.1:$COLLPORT#" \
    -e 's#    batch_size: 8#    batch_size: 4096\n    batch_max_bytes: 4096#' "$CFG" > "$CFG_BIG"
$BIN check -c "$CFG_BIG" >/dev/null 2>&1; want "大批次配置过 check" "$?" "0"
$BIN run -c "$CFG_BIG" > "$DIR/runbig.log" 2>&1 & ORBB=$!
code=000
for _ in $(seq 80); do
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Host: tr.test" http://127.0.0.1:18112/ 2>/dev/null)
  [ "$code" = "200" ] && break
  sleep 0.25
done
want "大批次实例起来了" "$code" "200"
for _ in $(seq 40); do curl -sS -m 5 -o /dev/null -H "Host: tr.test" http://127.0.0.1:18112/ 2>/dev/null; done
sleep 1.2
metb() { curl -sS -m 5 -H "$AUTH" http://127.0.0.1:18113/metrics 2>/dev/null \
  | awk -v k="$1" '$1==k{print $2}' | head -1; }
tot=$(metb orbweb_trace_spans_total); exp=$(metb orbweb_trace_exported_total)
lost=$(metb orbweb_trace_lost_total); fail=$(metb orbweb_trace_export_failures_total)
want "一条也没丢" "${lost:-缺}" "0"
want "一次导出也没失败" "${fail:-缺}" "0"
[ -n "$tot" ] && [ "$tot" = "$exp" ] && ok "交进来的全部导出($tot 条)" \
  || bad "交进来的全部导出" "spans_total=${tot:-缺} exported=${exp:-缺}"
posts=$(lines "$LIMSPANS")
[ "$posts" -gt 1 ] && ok "接收端收到的是多段而不是一整批($posts 次 POST)" \
  || bad "接收端收到的是多段而不是一整批" "只有 $posts 次 POST"
has "日志里说了一句拆成几段" "$(cat "$DIR/runbig.log")" "拆成"
hasnt "大批次实例没有 panic" "$(cat "$DIR/runbig.log")" "panicked"
kill "$ORBB" 2>/dev/null; kill "$COLL" 2>/dev/null; ORBB=; COLL=

printf '%s checks, %s failed\n' "$pass" "${#fails[@]}"
for f in "${fails[@]}"; do printf '  - %s\n' "$f"; done
[ "${#fails[@]}" -eq 0 ]
