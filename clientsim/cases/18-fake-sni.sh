#!/usr/bin/env bash
# 证书没覆盖的名字(假 SNI):握手就该失败,而且不能刷 ERROR —— 这是扫描器,不是我们的故障。
CASE_URL="/echo"
WARN_BEFORE="$(warns)"
out="$(h2raw baseline --tls --sni other.test --addr "127.0.0.1:$P_TLS" --host other.test --path /echo --timeout 6 2>&1 || true)"
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
# 只数这一条用例期间的 WARN(整套跑起来前面的用例也会留 WARN)
w="$(warns_since "$WARN_BEFORE")"
if [[ "$w" -le 4 ]]; then ok "本用例只留 $w 行 WARN(按窗口放行)"; else bad "假 SNI 刷了 $w 行 WARN"; fi
