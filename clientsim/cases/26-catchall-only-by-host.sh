#!/usr/bin/env bash
# 兜底(catchall)只在「域名分配」那一步产生(`src/proxy.rs:702` 选站点、`:752` 落 ctx.site,
# 全仓仅此一处赋值),与路径无关、与服务回什么状态码无关。这条把四件事钉住:
#   1 已配置的名字 + 服务回 404 → 归属不变,行里带着 upstream/backend
#   2 已配置的名字 + 服务回 500 → 同上(状态码不是重选归属的理由)
#   3 未配置的名字 + 本监听口没有兜底站点 → 直接 404,访问行 site=-(不是 catchall,是没配)
#   4a TLS 口上未配置的名字(证书也不覆盖)→ 死在握手,**连访问行都没有**:兜底根本到不了
#   4b 握手成功但 Host 不认识(edge-tls 是 tls 口的 default_site)→ 这才轮到兜底站点接
# 顺带两件:同一站点换一条 location(静态缺文件)也不改归属;`host=` 记的是客户端送的名字
# 本身(不是站点名),超长要截到 253 字节且只占一个物理行。
CASE_URL="/whoami404"

# ---- 1 服务回 404 ----
assert_eq "客户端拿到源站的 404" "$(curl_h1 "$CASE_URL" demo.local)" "404"
if ! wait_access "$CASE_URL" 6; then bad "源站 404 那一发没留访问行"; fi
assert_eq "归属仍是自己的站点" "$(afield "$CASE_URL" site)" "edge-h1"
assert_eq "这一发确实回了源站" "$(afield "$CASE_URL" upstream)" "origin"
assert_match "行里带着后端地址" "$(access "$CASE_URL")" "backend=127\.0\.0\.1:$P_ORIGIN"
assert_eq "命中的 location" "$(afield "$CASE_URL" location)" "/"
# 记的是客户端送的串本身:curl 把端口写进了 Host,那就带着端口(不折叠、不剥,见 TODO 的偏离说明)。
assert_match "行里记着客户端送的名字" "$(afield "$CASE_URL" host)" '^demo\.local(:[0-9]+)?$'

# ---- 2 服务回 500 ----
BOOM="/boom"
assert_eq "客户端拿到源站的 500" "$(curl_h1 "$BOOM" demo.local)" "500"
if ! wait_access "$BOOM" 6; then bad "源站 500 那一发没留访问行"; fi
assert_eq "500 也不改归属" "$(afield "$BOOM" site)" "edge-h1"
assert_eq "500 那一发也记着后端" "$(afield "$BOOM" upstream)" "origin"
assert_nomatch "500 没有把链路推去兜底" "$(access "$BOOM")" "site=edge-tls"

# ---- 3 明文口(18801)没有兜底站点:未配置的名字直接 404,site=- ----
nobody_h1() {
  printf 'GET /nobody-h1 HTTP/1.1\r\nHost: nope.example\r\nConnection: close\r\n\r\n'
}
out="$(nobody_h1 | h1raw send --stdin --addr "127.0.0.1:$P_H1" --timeout 8 --expect-bytes 20)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ (400|404) ]]; then
  ok "未配置的名字在明文口被直接拒,没被别的站点接走"
else
  bad "未配置的名字在明文口不该被接走,实际: $out"
fi
if ! wait_access "/nobody-h1" 6; then bad "未配置名字那一发没留访问行"; fi
assert_eq "没有站点可记:site=-" "$(afield "/nobody-h1" site)" "-"
assert_eq "没配的那一发记着送来的名字" "$(afield "/nobody-h1" host)" "nope.example"

# ---- 4a TLS 口:名字连证书都没覆盖 → 握手就死,连访问行都没有(兜底根本到不了)----
h2raw baseline --tls --sni nope-sni.example --host nope-sni.example --path /nobody-sni-26 \
  --addr "127.0.0.1:$P_TLS" >/dev/null 2>&1 || true
sleep 1
if [[ -z "$(access "/nobody-sni-26")" ]]; then
  ok "TLS 上未配置的名字死在握手,日志里零条(比兜底更瞎)"
else
  bad "假 SNI 竟然留下了访问行: $(access "/nobody-sni-26")"
fi

# ---- 4b 握手成功但 Host 不认识(edge-tls 是 tls 口的 default_site)→ 落兜底站点 ----
tls="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 15 -k --http1.1 \
  --resolve "h2.demo.local:$P_TLS:127.0.0.1" -H "Host: nope.example" \
  "https://h2.demo.local:$P_TLS/nobody-tls" 2>/dev/null)"
assert_eq "兜底站点照常把请求交给自己的服务(源站回 404)" "$tls" "404"
if ! wait_access "/nobody-tls" 6; then bad "兜底那一发没留访问行"; fi
assert_eq "落的是兜底站点" "$(afield "/nobody-tls" site)" "edge-tls"
assert_eq "兜底那一发记的是客户端送的名字,不是站点名" "$(afield "/nobody-tls" host)" "nope.example"

# ---- 5 换 location 也不改归属:同一站点静态缺文件 ----
MISS="/static/not-here-26.txt"
assert_eq "静态缺文件回 404" "$(curl_h1 "$MISS" demo.local)" "404"
if ! wait_access "$MISS" 6; then bad "静态缺文件那一发没留访问行"; fi
assert_eq "静态缺文件仍在自己的站点" "$(afield "$MISS" site)" "edge-h1"
assert_eq "命中的是静态 location" "$(afield "$MISS" location)" "/static/"
assert_eq "静态这一发不回源" "$(afield "$MISS" upstream)" "-"

# ---- 6 超长 Host:截到 253 字节,而且仍然只占一个物理行(一发请求不能把访问行撑成两行)----
LONG="$(printf 'a%.0s' $(seq 1 300))"
printf 'GET /long-host-26 HTTP/1.1\r\nHost: %s\r\nConnection: close\r\n\r\n' "$LONG" \
  | h1raw send --stdin --addr "127.0.0.1:$P_H1" --timeout 8 --expect-bytes 20 >/dev/null
if ! wait_access "/long-host-26" 6; then bad "超长 Host 那一发没留访问行"; fi
logged="$(afield "/long-host-26" host)"
assert_eq "送进去 300 字节的名字,日志里只剩 253" "${#logged}" "253"
assert_eq "超长那一发只占一个物理行" "$(grep -c -- "/long-host-26" "$RUN/access.log")" "1"

# ---- 7 Host 里的空格:它是这一行的分隔符,必须留在自己那一格里 ----
printf 'GET /spaced-host-26 HTTP/1.1\r\nHost: a b\r\nConnection: close\r\n\r\n' \
  | h1raw send --stdin --addr "127.0.0.1:$P_H1" --timeout 8 --expect-bytes 20 >/dev/null
if ! wait_access "/spaced-host-26" 6; then bad "带空格 Host 那一发没留访问行"; fi
assert_eq "空格写成 \\x20,不另起一格" "$(afield "/spaced-host-26" host)" 'a\x20b'
assert_eq "带空格那一发只占一个物理行" "$(grep -c -- "/spaced-host-26" "$RUN/access.log")" "1"

# 全程不该有 ERROR:404/500 都是正常响应,兜底也不是错误。
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
