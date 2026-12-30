#!/usr/bin/env bash
# `server.unknown_host_action`:按 host 在本监听口选不中站点时的三档答法。夹具按环境变量
# UNKNOWN_HOST_ACTION 起进程(缺省 default_site),所以这一条按档位分别断言:
#   default_site    本口兜底接走(TLS 口上打明文口的名字 → site=edge-tls)
#   reject          已配置的名字也不许被兜底接走 → 边缘 404,正文点名送来的名字,site=-
#   redirect_https  明文口上「只在 TLS 口被认领」的名字 → 301 上 https;已在 TLS 上的退回兜底
# 三档共用的两件事:边缘自己作答的响应带 X-Orbweb-Request-Id,值就是访问行的 rid=;
# 透传的上游响应不带它(后端自己的号不被顶掉)。
ACTION="${UNKNOWN_HOST_ACTION:-default_site}"
HDR="$RUN/case27.hdr"
HDR2="$RUN/case27b.hdr"
BODY="$RUN/case27.body"

# ---- 明文口打一个本口没配、只在 TLS 口被认领的名字 ----
U27="/unknown-host-27"
code="$(curl -sS -o "$BODY" -D "$HDR" -w '%{http_code}' --max-time 8 \
  -H "Host: h2.demo.local" "http://127.0.0.1:$P_H1$U27" 2>/dev/null)"
code="${code:-000}"
if [[ "$ACTION" == "redirect_https" ]]; then
  assert_eq "只在 TLS 上服务的名字被 301 上去" "$code" "301"
  loc="$(grep -i '^location:' "$HDR" | tr -d '\r' | awk '{print $2}')"
  assert_eq "跳的是同一个名字的 https" "$loc" "https://h2.demo.local$U27"
  # 带端口、带大写的 Host 也要跳对:Location 里是归一化之后的 `$host`(小写、去端口),
  # 否则会把客户端连的明文端口带进 https 那一头。
  curl -sS -o /dev/null -D "$HDR2" -w '%{http_code}' --max-time 8 \
    -H "Host: H2.Demo.Local:18801" "http://127.0.0.1:$P_H1/ported-host-27" >/dev/null 2>&1 || true
  loc2="$(grep -i '^location:' "$HDR2" | tr -d '\r' | awk '{print $2}')"
  assert_eq "带端口与大写的 Host 跳的是归一化后的名字" "$loc2" "https://h2.demo.local/ported-host-27"
else
  assert_eq "明文口对没配的名字回 404" "$code" "404"
  assert_match "正文点名客户端自己送的名字" "$(cat "$BODY")" 'no site serves host=h2\.demo\.local'
fi
if ! wait_access "$U27" 6; then bad "那一发没留访问行"; fi
rid_line="$(afield "$U27" rid)"
rid_hdr="$(grep -i '^x-orbweb-request-id:' "$HDR" | tr -d '\r' | awk '{print $2}')"
assert_match "边缘作答的响应带 16 位十六进制的号" "$rid_hdr" '^[0-9a-f]{16}$'
assert_eq "头里的号就是访问行里的号" "$rid_hdr" "$rid_line"
assert_match "访问行记着客户端送的名字" "$(access "$U27")" " host=h2\.demo\.local "
assert_eq "没有站点可记:site=-" "$(afield "$U27" site)" "-"
assert_eq "也没有兜底接手:hostmatch=-" "$(afield "$U27" hostmatch)" "-"

# ---- 已配置的名字落在本口兜底上:三档在这里分开 ----
# `demo.local` 只在明文口 h1 上服务;TLS 口的 edge-tls 是 default_site,所以在 TLS 口上打它
# 就是「本口没这个名字,兜底接住了」。
U27B="/catchall-absorb-27"
code="$(curl -sS -o "$BODY" -D "$HDR" -w '%{http_code}' --max-time 15 -k --http1.1 \
  --resolve "h2.demo.local:$P_TLS:127.0.0.1" -H "Host: demo.local" \
  "https://h2.demo.local:$P_TLS$U27B" 2>/dev/null)"
code="${code:-000}"
if [[ "$ACTION" == "reject" ]]; then
  assert_eq "reject 不让已配置的名字被兜底接走" "$code" "404"
  assert_match "正文点名 demo.local" "$(cat "$BODY")" 'no site serves host=demo\.local'
else
  # redirect_https 走到这里也不重定向:请求本来就在 TLS 上,没有可升级的地方。
  assert_eq "兜底站点照常把它交给源站(源站没这个路径,回 404)" "$code" "404"
fi
if ! wait_access "$U27B" 6; then bad "兜底那一发没留访问行"; fi
if [[ "$ACTION" == "reject" ]]; then
  assert_eq "reject 之下没有站点可记" "$(afield "$U27B" site)" "-"
  assert_eq "reject 之下也没有兜底接手" "$(afield "$U27B" hostmatch)" "-"
else
  assert_eq "其余档仍由兜底站点接走" "$(afield "$U27B" site)" "edge-tls"
  assert_eq "访问行说得出这是兜底接的,不是域名自己命中的" "$(afield "$U27B" hostmatch)" "catchall"
fi

# ---- 透传的上游响应不带这个号 ----
U27C="/whoami404"
curl -sS -o /dev/null -D "$HDR" -w '%{http_code}' --max-time 8 -H "Host: demo.local" \
  "http://127.0.0.1:$P_H1$U27C" >/dev/null 2>&1 || true
if grep -qi '^x-orbweb-request-id:' "$HDR"; then
  bad "回源的响应不该带号,实际带了: $(grep -i '^x-orbweb-request-id:' "$HDR" | tr -d '\r')"
else
  ok "回源的响应不带 X-Orbweb-Request-Id(后端自己的号不被顶掉)"
fi
if ! wait_access "$U27C" 6; then bad "回源那一发没留访问行"; fi
assert_match "但访问行给每一发都编号" "$(access "$U27C")" " rid=[0-9a-f]{16} "

# 三档都是正常应答,不该刷 ERROR。
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
