#!/usr/bin/env bash
# 源站还在算(响应头都没回)客户端就撤了:上游这条链路必须一起终止,不能让源站白算。
# /think 睡 secs 秒才回响应,期间每 0.2s 探一次对端 —— 源站没在写的时候本来察觉不到对端走了,
# 所以这一探测是「客户端走了、上游有没有断」的直接证据(/drip 那种一直在写的端点量不到)。
# secs 要明显长过「裸客户端从握手到 close」的真实时长(h1raw 约 1s、h2raw 带 TLS 握手约 2s,
# 看它们自己报的 elapsed),否则「被掐」和「算完了」在 elapsed 上分不开。代理若不取消,源站会记
# done、访问行要到上游 read_timeout(夹具 3s)才记 504。
T1='/think?secs=8&k=23h1'
out="$(h1raw blackhole --addr "127.0.0.1:$P_H1" --host demo.local --path "$T1" --hold 1 --timeout 6)"
assert_match "h1 客户端发完请求头就睡着" "$out" 'action=blackhole'
wait_origin gone /think "$T1" 6 || bad "h1:源站没报 gone —— 客户端走了,上游请求却没终止"
assert_match "h1:源站探到的是对端关闭" "$(origin_of gone /think "$T1" err)" '^(eof|ConnectionResetError|BrokenPipeError)$'
el="$(origin_of gone /think "$T1" elapsed)"
if secs_between "$el" 0 6; then ok "h1:源站 ${el}s 就被掐断(它本来要算满 8s)"
else bad "h1:elapsed=[$el] 不在 0..6 之间(那是算完才写的 done,不是被掐)"; fi
wait_access "$T1" 8 || bad "h1:访问行没出现"
assert_match "h1:访问行记客户端方向" "$(afield "$T1" err)" '^Downstream'
assert_eq "h1:访问行状态 0(一个字节都没发出去)" "$(afield "$T1" status)" "0"
assert_nomatch "h1:err 里不挂后端的 Peer 上下文(方向明明是客户端)" "$(afield "$T1" err)" 'Peer:'

# h2:整条连接撤走(不是只撤一条流),上游同样要断。
T2='/think?secs=8&k=23h2'
h2raw blackhole --tls --sni h2.demo.local --addr "127.0.0.1:$P_TLS" --host h2.demo.local \
  --path "$T2" --hold 1 --timeout 6 >/dev/null 2>&1 || true
wait_origin gone /think "$T2" 6 || bad "h2:源站没报 gone —— 客户端走了,上游请求却没终止"
el="$(origin_of gone /think "$T2" elapsed)"
if secs_between "$el" 0 6; then ok "h2:源站 ${el}s 就被掐断(它本来要算满 8s)"
else bad "h2:elapsed=[$el] 不在 0..6 之间"; fi
wait_access "$T2" 8 || bad "h2:访问行没出现"
# h2 的撤流在 pingora 里是 H2Error(上游方向的错误才带 Peer 上下文);以前它落进 `_ => 400`,
# 于是「客户端挂了」被记成「我们回了 400」。
assert_eq "h2:访问行状态 0(不是 400)" "$(afield "$T2" status)" "0"
assert_nomatch "h2:err 里不挂后端的 Peer 上下文" "$(afield "$T2" err)" 'Peer:'
assert_eq "不刷 ERROR(客户端撤走不该记成服务端故障)" "$(errors_since "$ERR_BEFORE")" "0"
