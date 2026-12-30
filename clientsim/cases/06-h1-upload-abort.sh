#!/usr/bin/env bash
# 上传到一半客户端走了:响应还没生成,访问行记 0(什么都没回),源站要能察觉对端没了并报出收到的字节。
CASE_URL="/upload"
out="$(h1raw upload-abort --addr "127.0.0.1:$P_H1" --host demo.local --path /upload --bytes 4194304 --rate 262144 --stop-after 1 --timeout 12)"
assert_match "客户端按预期断了上传" "$out" 'action=upload_abort'
wait_access "$CASE_URL" 8 || bad "访问行没出现"
assert_eq "访问行状态 0(什么都没发出去)" "$(afield "$CASE_URL" status)" "0"
gone="$(grep -E 'endpoint=/upload' "$RUN/origin.log" 2>/dev/null | tail -1)"
if [[ -n "$gone" && "$gone" =~ got=[1-9] ]]; then ok "源站察觉断开并收到过字节: $gone"; else bad "源站没报告半截上传: [$gone]"; fi
