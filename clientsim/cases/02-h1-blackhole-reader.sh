#!/usr/bin/env bash
# 只连不读的客户端(黑洞):写不出去要按 downstream_write_timeout 收口,记客户端方向,别误杀连接。
CASE_URL="/big?n=8388608&k=02"
out="$(h1raw blackhole --addr "127.0.0.1:$P_H1" --host demo.local --path "$CASE_URL" --hold 5 --timeout 12)"
assert_match "黑洞客户端按预期睡着" "$out" 'action=blackhole'
wait_access "$CASE_URL" 10 || bad "访问行没出现"
assert_eq "访问行状态 200" "$(afield "$CASE_URL" status)" "200"
assert_match "err 是写超时(客户端方向)" "$(afield "$CASE_URL" err)" '^Downstream WriteTimedout'
assert_match "rt 落在 write_timeout(2s)附近" "$(afield "$CASE_URL" rt)" '^2\.[0-9]+$'
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"

# 上游侧:客户端一个字节都不读,代理写不出去就得把整条链路掀掉,源站不能被挂在写上。
# 源站的结局有两种,都算对(取决于机器快慢,别钉死):
#   gone —— 它还在写就被掐断(8 MB 塞不进「内核缓冲 + 代理在途缓冲」,实测 2.01s BrokenPipe);
#   只有访问行 —— 8 MB 全塞进去了,它自认为写完了,这一发本来就该结束。
# 不允许的是第三种:源站一直卡在 sendall 上。所以问的是「它多久结束」。
wait_origin_req "$CASE_URL" 10 || bad "源站这一发没结束:被挂在写上了"
dur="$(origin_req_of "$CASE_URL" dur)"
# 下界取 -1 是故意的:macOS 的回环缓冲能吃下好几 MB,源站可能一瞬间就把 8 MB 全推进去(dur=0.00),
# 那也是「很快结束」。要拦的是上界 —— 源站卡在 sendall 上一直不走。
if secs_between "$dur" -1 5; then ok "源站 ${dur}s 就结束了(不超过 write_timeout=2s 太多,没被挂在写上)"
else bad "源站 dur=[$dur] 不在 5 秒以内:比 write_timeout 晚太多"; fi
if origin_present gone /big "$CASE_URL"; then
  el="$(origin_of gone /big "$CASE_URL" elapsed)"
  if secs_between "$el" 0 5; then ok "源站是写失败收场的(${el}s,BrokenPipe/复位)"
  else bad "源站 elapsed=[$el] 不在 0..5 之间"; fi
else
  ok "源站写完了整个 body 才结束(缓冲吃得下,这一发不算被掐)"
fi
