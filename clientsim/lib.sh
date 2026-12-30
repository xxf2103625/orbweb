#!/usr/bin/env bash
# 用例的助手:访问日志取值、日志级别计数、curl/裸客户端的包装。
# 由 clientsim/harness.sh source,不要单独执行。
HERE="${HERE:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"

PASS=0
FAIL=0
FAILED_NAMES=()
# harness 会导出这两个;单独 source lib.sh 手搓时也指到同一份产物上。
RUN="${RUN:-$HERE/.state/run}"
CERTS="${CERTS:-$RUN/certs}"

ok() { printf '  ok   %s\n' "$1"; PASS=$((PASS + 1)); }

# 失败时把这一条的现场打出来:访问行 + 这一段时间的系统日志。
bad() {
  printf '  FAIL %s\n' "$1"
  FAIL=$((FAIL + 1))
  FAILED_NAMES+=("$1")
  if [[ -n "${CASE_URL:-}" ]]; then
    printf '       访问行: %s\n' "$(access "$CASE_URL" | sed -E 's/^\[[^]]*\] [^ ]+ - - //' | cut -c1-170)"
  fi
  if [[ -s "$RUN/orbweb.log" ]]; then
    printf '       日志尾部: %s\n' "$(tail -3 "$RUN/orbweb.log" | tr '\n' '|' | cut -c1-170)"
  fi
}

assert_eq() { # <说明> <实际> <期望>
  if [[ "$2" == "$3" ]]; then ok "$1 ($2)"; else bad "$1: 期望 [$3],实际 [$2]"; fi
}

assert_match() { # <说明> <字符串> <正则>
  if [[ "$2" =~ $3 ]]; then ok "$1"; else bad "$1: [$2] 不匹配 /$3/"; fi
}

assert_nomatch() { # <说明> <字符串> <正则>
  if [[ ! "$2" =~ $3 ]]; then ok "$1"; else bad "$1: [$2] 不该匹配 /$3/"; fi
}

# ---------------------------------------------------------------- 访问日志
# 访问行的形状(harness 里钉死 format: text):
#   [时间] ip:port - - "METHOD path PROTO" 状态 字节 "ref" "ua" rid=… listener=… host=… site=…
#   location=… upstream=… backend=… rt=… ut=… recv=… attempts=… err="…"
# rid= 每发都有(边缘自己作答的响应同值写在 X-Orbweb-Request-Id 里);host= 是客户端送的
# Host 原样(不折叠大小写、不去端口),超长截到 253,没有 Host 时是 -。
access() { # <path 片段>  → 最后一条匹配的整行
  grep -F -- "$1" "$RUN/access.log" 2>/dev/null | tail -1
}

afield() { # <path 片段> <字段>  → 字段值;行不存在时输出空
  local line field val
  line="$(access "$1")"
  field="$2"
  [[ -z "$line" ]] && { echo ""; return 0; }
  case "$field" in
    status) val="$(sed -E 's/.*"[A-Za-z]+ [^"]*" ([0-9]+) .*/\1/' <<<"$line")" ;;
    bytes)  val="$(sed -E 's/.*"[A-Za-z]+ [^"]*" [0-9]+ ([0-9]+) .*/\1/' <<<"$line")" ;;
    err)    val="$(sed -nE 's/.* err="(.*)"/\1/p' <<<"$line")" ;;
    *)      val="$(grep -oE " ${field}=[^ ]*" <<<"$line" | tail -1 | sed 's/^ //;s/^[^=]*=//')" ;;
  esac
  echo "$val"
}

# ---------------------------------------------------------------- 系统日志
errors() { grep -c ' ERROR ' "$RUN/orbweb.log" 2>/dev/null || true; }
warns()  { grep -c ' WARN '  "$RUN/orbweb.log" 2>/dev/null || true; }
errors_since() { # <之前的计数>
  local now before
  now="$(errors)"; before="${1:-0}"
  echo $((now - before))
}

# ---------------------------------------------------------------- 客户端
# 一律带 --resolve:装了 /etc/hosts 也一样能用,而且这样用例不依赖 root。
resolve_args() {
  local name
  for name in demo.local h1.demo.local h2.demo.local h2c.demo.local www.demo.local; do
    printf '%s\0' "--resolve" "$name:$P_H1:127.0.0.1" "--resolve" "$name:$P_TLS:127.0.0.1" \
      "--resolve" "$name:$P_H2C:127.0.0.1"
  done
}

# curl 的 --resolve 是数组,这里现取现用(NUL 分隔避免 eval 的引号坑)。
RESOLVE=()
while IFS= read -r -d '' a; do RESOLVE+=("$a"); done < <(resolve_args)

# curl 在「响应被半途掐断」时照样会先打出 -w 的内容再退非零,所以不能直接 `|| echo 000`
# (那会变成 "200000")。取到就算数,空了才补 000。
_curl_or_zero() { # <格式> <标准输入=curl 的输出>
  local out="$1"
  [[ -n "$out" ]] && printf '%s' "$out" || printf '000'
}

curl_h1() { # <path> [site 名] → "状态码"
  local path="$1" site="${2:-demo.local}" out
  out="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 15 "${RESOLVE[@]}" \
    "http://$site:$P_H1$path" 2>/dev/null)"
  _curl_or_zero "$out"
}

curl_h2() { # <path> → "状态码 协议"(CA 正常校验,顺带证明这套自签证书是能验的)
  local path="$1" out
  out="$(curl -sS -o /dev/null -w '%{http_code} %{http_version}' --max-time 15 "${RESOLVE[@]}" \
    --http2 --cacert "$CERTS/ca.crt" "https://h2.demo.local:$P_TLS$path" 2>/dev/null)"
  _curl_or_zero "$out"
}

curl_h2c() { # <path> → "状态码 协议"
  local path="$1" out
  out="$(curl -sS -o /dev/null -w '%{http_code} %{http_version}' --max-time 15 "${RESOLVE[@]}" \
    --http2-prior-knowledge "http://h2c.demo.local:$P_H2C$path" 2>/dev/null)"
  _curl_or_zero "$out"
}

h1raw() { python3 "$SIM/h1raw.py" "$@"; }
h2raw() { python3 "$SIM/h2raw.py" "$@"; }
# 裸客户端可能一行打好几个 key(h1raw),也可能一行一个(h2raw),两种都要取到。
raw_field() { # <key> <整段输出> → 值
  grep -oE "(^|[[:space:]])$1=[^[:space:]]*" <<<"$2" | tail -1 | sed -E "s/^[[:space:]]*$1=//"
}

# 访问行是会话结束才写的:客户端先走的那一类,代理要到下一次写失败才结束会话,
# 所以取字段之前要等它出现(固定 sleep 会时好时坏)。
wait_access() { # <path 片段> [秒,默认 8] → 等到返回 0
  local m="$1" t="${2:-8}" i
  for ((i = 0; i < t * 5; i++)); do
    [[ -n "$(access "$m")" ]] && return 0
    sleep 0.2
  done
  return 1
}

poll_until() { # <秒> <函数名> → 那个函数返回 0 就成功(日志是写线程刷的,取计数之前要等它落盘)
  local t="$1"; shift; local i
  for ((i = 0; i < t * 5; i++)); do "$@" && return 0; sleep 0.2; done
  return 1
}

# ERROR 是按「状态码 + 窗口」合并的(vendor/pingora-proxy/src/lib.rs 的 log_window:
# `proxy-final:<status>` 一个窗口只打一行 ERROR,计数搭在下一行上)。所以同一场里第二条同类
# 故障只有 debug —— 断言要问的是「这一类整场有没有上过 ERROR」,不是「这一发有没有」。
err_class_seen() { # <状态码>
  grep -qE " ERROR .*, status: $1," "$RUN/orbweb.log" 2>/dev/null
}

warns_since() { # <之前的计数>
  local now before
  now="$(warns)"; before="${1:-0}"
  echo $((now - before))
}

# ---------------------------------------------------------------- 源站日志
# 「上游这条链路有没有被终止」的唯一直接证据来自源站自己:它报出什么时候发现对端走了。
# 观察行形状(clientsim/sim/origin.py,格式固定,末尾一律带 target=):
#   [时间] gone endpoint=/drip chunk=3 elapsed=0.31 err=BrokenPipeError target=/drip?...&k=01
#   [时间] done endpoint=/think elapsed=2.00 target=/think?secs=2&k=23h1
# 断言一律按 target 认领,免得读到上一发或别的用例留下的行(所以本发的 query 都带 k=)。
origin_note() { # <gone|done|upgrade|hold> <endpoint> [target 片段] → 最后一条匹配行
  local kind="$1" ep="$2" tgt="${3:-}" line
  line="$(grep -aE "$kind endpoint=$ep( |\$)" "$RUN/origin.log" 2>/dev/null)"
  [[ -n "$tgt" ]] && line="$(grep -aF -- "target=$tgt" <<<"$line")"
  tail -1 <<<"$line"
}

origin_of() { # <kind> <endpoint> <target 片段> <字段> → 值(没有该行则空)
  origin_note "$1" "$2" "$3" | grep -oE "(^|[[:space:]])$4=[^[:space:]]*" | tail -1 \
    | sed -E "s/^[[:space:]]*$4=//"
}

origin_present() { # 同 origin_note,存在返回 0(给 poll_until 当判据)
  [[ -n "$(origin_note "$1" "$2" "$3")" ]]
}

wait_origin() { # <kind> <endpoint> <target 片段> [秒] → 等到那行出现
  poll_until "${4:-8}" origin_present "$1" "$2" "$3"
}

# 秒数比较(观察行里的 elapsed/rt 都是小数)。
secs_between() { # <值> <下界> <上界> → 落在开区间内返回 0
  awk -v v="$1" -v lo="$2" -v hi="$3" 'BEGIN { exit !(v > lo && v < hi) }'
}

# 源站的访问行:handler 返回时才写,所以「这行出现了」= 源站这一发结束了(没被挂着)。
#   [时间] method=GET path=/big?n=8388608&k=02 proto=HTTP/1.1 clen=- got=0 status=200 t_start=… dur=2.00
origin_req() { # <path 片段> → 最后一条匹配的源站访问行
  grep -aF -- "path=$1" "$RUN/origin.log" 2>/dev/null | grep -a 'method=' | tail -1
}

origin_req_of() { # <path 片段> <字段> → 值
  origin_req "$1" | grep -oE "(^|[[:space:]])$2=[^[:space:]]*" | tail -1 | sed -E "s/^[[:space:]]*$2=//"
}

wait_origin_req() { # <path 片段> [秒] → 等到源站记下这一发(= 它这一发结束了)
  poll_until "${2:-8}" origin_req_present "$1"
}
origin_req_present() { [[ -n "$(origin_req "$1")" ]]; }
