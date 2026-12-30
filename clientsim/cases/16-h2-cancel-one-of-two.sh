#!/usr/bin/env bash
# 同一条 h2 连接上两条流,撤一条:另一条必须照常跑完(流级隔离)。
CASE_URL="/big"
out="$(h2raw two-streams-cancel-one --tls --sni h2.demo.local --addr "127.0.0.1:$P_TLS" --host h2.demo.local --path '/big?n=131072' --timeout 12)"
assert_eq "没被撤的那条流拿到了响应" "$(raw_field sibling_done "$out")" "yes"
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
