#!/usr/bin/env bash
# h2 上收到响应头就把这条流 RST 掉(TLS + ALPN h2):记客户端方向,不刷 ERROR。
CASE_URL="/big"
out="$(h2raw rst-after-headers --tls --sni h2.demo.local --addr "127.0.0.1:$P_TLS" --host h2.demo.local --path '/big?n=262144' --timeout 10)"
assert_match "客户端确实收到了响应 HEADERS" "$out" 'headers_frame=yes'
sleep 0.8
assert_match "err 是客户端方向" "$(afield "$CASE_URL" err)" '^Downstream'
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
