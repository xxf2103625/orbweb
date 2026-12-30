#!/usr/bin/env bash
# 带 Upgrade 的请求:后端回 101 之后,这条连接要双向透传(docs/04 的口径是「没有开关」)。
# 后端不回 101 时按普通请求走 —— 那一半由第 21 条之外的形状钉住(见 README 的实测注记)。
CASE_URL="/ws"
out="$(h1raw upgrade --addr "127.0.0.1:$P_H1" --host demo.local --path /ws --send-after ping123 --read-back 7 --timeout 8)"
if [[ "$out" =~ upgraded=yes ]]; then ok "后端回 101,连接升级了"; else bad "没升级: $out"; fi
if [[ "$out" =~ echo_ok=yes ]]; then ok "升级后的字节原样回显(隧道通)"; else bad "回显不通: $out"; fi
wait_access "$CASE_URL" 8 || bad "访问行没出现"
st="$(afield "$CASE_URL" status)"
if [[ "$st" == 101 ]]; then ok "访问行记的是 101"; else bad "访问行期望 101,实际 [$st]"; fi
n="$(errors_since "$ERR_BEFORE")"
if [[ "$n" -eq 0 ]]; then ok "不刷 ERROR (0)"; else bad "升级隧道刷了 $n 行 ERROR"; fi

# 上游侧:客户端关了之后,源站那半条隧道也要结束(/ws 的回显循环退出才写这行),
# 并且 101 之后这条连接不许进池 —— 它已经不是 HTTP 了。
wait_origin upgrade /ws /ws 8 || bad "源站的隧道没结束:客户端关了,上游那半边还挂着"
codes=""
for _ in 1 2; do codes="$codes$(curl_h1 /static/hello.txt) "; done
assert_eq "隧道收场后连两发正常请求全 200(101 连接没回池)" "${codes% }" "200 200"
