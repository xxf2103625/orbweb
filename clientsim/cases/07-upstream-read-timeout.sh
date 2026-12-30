#!/usr/bin/env bash
# 源站收下请求但不回话:这是真故障 —— 504 + 回源方向 + 照旧刷 ERROR。
CASE_URL="/stall"
code="$(curl_h1 "$CASE_URL")"
assert_eq "客户端拿到 504" "$code" "504"
wait_access "$CASE_URL" 8 || bad "访问行没出现"
assert_match "err 是回源方向" "$(afield "$CASE_URL" err)" '^Upstream (ReadTimedout|ConnectTimedout)'
err_logged() { [[ "$(errors_since "$ERR_BEFORE")" -ge 1 ]]; }
if poll_until 3 err_logged; then ok "真故障留了 ERROR"
elif err_class_seen 504; then ok "504 这一类在窗口里已上过 ERROR(按状态码合并是设计),这一发只有访问行"
else bad "504 这一类整场一行 ERROR 都没有"; fi
