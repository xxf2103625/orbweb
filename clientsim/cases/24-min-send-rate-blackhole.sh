#!/usr/bin/env bash
# `min_send_rate`(nginx limit_rate 的键名,pingora 的实现):黑洞读端 + 响应大到塞不进发送缓冲。
# 实现口径要写清楚,它和 nginx 的 limit_rate 不是一回事:pingora 的 `set_min_send_rate` 把每次写的
# 期限算成 `max(本次字节, 速率)/速率` 秒(下限 1s),而 IdleWriter 在**每一次有进展的写之后把预算重置**
# (`idle_write.rs` 的 `progress()` → `restart(limit)`)。所以它是「单次写最多卡这么久」,不是 nginx 那种
# 「整条响应按 已发字节/速率 结算」的累计速率。效果就是把卡写的宽限从 downstream_write_timeout
# (夹具 2s)压到 1s;响应塞得进内核发送缓冲的那一段(黑洞的头一段)它管不到 —— 那一段根本没有卡写。
# 这一条钉的是能钉的:代理自己收口(不等客户端走)、上游被终止、不刷 ERROR;观测值打出来。
CASE_URL='/driprate?n=800&ms=20&size=8192&k=24'   # 6.4 MB,两条平台的发送缓冲都装不下
HOLD=40
out="$(h1raw blackhole --addr "127.0.0.1:$P_H1" --host demo.local --path "$CASE_URL" --hold "$HOLD" --timeout 45)"
assert_match "黑洞客户端按预期睡着" "$out" 'action=blackhole'
wait_access "$CASE_URL" 45 || bad "访问行没出现"
assert_match "err 是客户端方向" "$(afield "$CASE_URL" err)" '^Downstream (WriteTimedout|ReadError|WriteError)'
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
rt="$(afield "$CASE_URL" rt)"
# 上界 25s 远小于客户端的 40s:收到场的一定是代理自己(缓冲填满 + 1s 的卡写宽限),不是客户端放弃。
# 两条平台的实测落点:macOS 2.612s(回环缓冲小,很快就开始卡写)、Linux 8.884s(4 MB 缓冲先吃掉 ~4 MB)。
if secs_between "$rt" 2 25; then ok "限了 256k 之后代理 rt=${rt}s 自己收场(客户端本来要占着 ${HOLD}s)"
else bad "rt=[$rt] 不在 2..25 之间:代理没有自己收口,或收得太早"; fi
assert_nomatch "源站没滴完" "$(origin_note done /driprate "$CASE_URL")" 'done endpoint=/driprate'
wait_origin gone /driprate "$CASE_URL" 10 || bad "源站没报 gone:客户端方向断了,上游却没断"
el="$(origin_of gone /driprate "$CASE_URL" elapsed)"
if secs_between "$el" -1 "$((HOLD + 3))"; then ok "源站 ${el}s 结束(客户端 ${HOLD}s 才走,代理提前把它掐了)"
else bad "源站 elapsed=[$el] 比客户端离开还晚 3 秒以上"; fi
