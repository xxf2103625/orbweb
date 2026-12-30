#!/usr/bin/env bash
# 源站发完响应头写一半就 close:客户端拿到的是被截断的响应,访问行要说清是回源方向断的。
CASE_URL="/close-after-headers"
code="$(curl_h1 "$CASE_URL")"
if [[ "$code" =~ ^(200|502)$ ]]; then ok "客户端拿到 $code"; else bad "客户端拿到 [$code]"; fi
wait_access "$CASE_URL" 8 || bad "访问行没出现"
assert_match "err 指回源方向" "$(afield "$CASE_URL" err)" '^Upstream '
err_logged() { [[ "$(errors_since "$ERR_BEFORE")" -ge 1 ]]; }
if poll_until 3 err_logged; then ok "源站半途断留了 ERROR"
elif err_class_seen 502; then ok "502 这一类在窗口里已上过 ERROR(按状态码合并是设计),这一发只有访问行"
else bad "502 这一类整场一行 ERROR 都没有"; fi
