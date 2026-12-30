#!/usr/bin/env bash
# 黑洞读端 + 慢源站:客户端一个字节都不读,但连接不关。
# 现状(两条平台都实测过):只要响应塞得进内核发送缓冲,每一次写都算「成功」,
# downstream_write_timeout 就永不触发 —— Linux 容器 tcp_wmem 上限 4 MB,1.6 MB 的响应全塞得下,
# 于是代理一直推到客户端自己走(rt=25.01s,源站滴到 25.18s);macOS 回环缓冲小些,12.5s 时被
# 写超时切掉。所以「代理自己什么时候收口」是平台相关的观测值,不钉死(处置见 WORKLOG 6.133)。
# 这一条钉的是两边都成立的那件事:客户端一走,源站必须立刻被掐,而且不刷 ERROR。
CASE_URL='/drip?n=200&ms=150&size=8192&k=22'
HOLD=25
out="$(h1raw blackhole --addr "127.0.0.1:$P_H1" --host demo.local --path "$CASE_URL" --hold "$HOLD" --timeout 30)"
assert_match "黑洞客户端按预期睡着" "$out" 'action=blackhole'
wait_access "$CASE_URL" 30 || bad "访问行没出现"
assert_match "err 是客户端方向(写超时还是客户端 RST,取决于哪一边先到)" "$(afield "$CASE_URL" err)" \
  '^Downstream (WriteTimedout|ReadError|WriteError)'
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
rt="$(afield "$CASE_URL" rt)"
if secs_between "$rt" -1 "$((HOLD + 2))"; then ok "会话 rt=${rt}s 收场(不晚于客户端 close)"
else bad "rt=[$rt] 比客户端的 ${HOLD}s 还晚:会话该随客户端一起结束"; fi
assert_nomatch "源站没滴完(链路是被掐的,不是读完的)" "$(origin_note done /drip "$CASE_URL")" 'done endpoint=/drip'
wait_origin gone /drip "$CASE_URL" 10 || bad "源站没报 gone:客户端走了,上游却没终止"
el="$(origin_of gone /drip "$CASE_URL" elapsed)"
if secs_between "$el" -1 "$((HOLD + 3))"; then ok "源站 ${el}s 结束(客户端 ${HOLD}s 走,之后立刻掐断)"
else bad "源站 elapsed=[$el] 比客户端离开还晚 3 秒以上"; fi
