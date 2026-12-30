#!/usr/bin/env bash
# 慢读者:每次读 8 KB 睡 2.4s(比 downstream_write_timeout 2s 还长)。写超时是「闲」而不是「总时长」,
# 所以这条必须完整跑完,访问行不带 err。
CASE_URL="/big?n=49152"
out="$(h1raw slow-read --addr "127.0.0.1:$P_H1" --host demo.local --path "$CASE_URL" --chunk 8192 --ms 2400 --total 49152 --timeout 30)"
assert_match "慢读拿满了 49152 字节" "$out" 'read=49152'
wait_access "$CASE_URL" 8 || bad "访问行没出现"
assert_eq "访问行状态 200" "$(afield "$CASE_URL" status)" "200"
assert_eq "访问行没有 err 字段" "$(afield "$CASE_URL" err)" ""
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
