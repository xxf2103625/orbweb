#!/usr/bin/env bash
# 客户端读到一半走了:访问行必须是「客户端真收到的那个状态」+ 客户端方向的 err,不刷 ERROR。
# 打的是滴流端点(每 150ms 一片 8 KB):响应小于一屏时代理一次就写完了,客户端怎么断都测不到
# 写失败那一路 —— 这个坑在 tmp/logs_check.sh 上踩过一次。
# 后半段是上游侧断言:客户端走了,源站那条链路必须一起断,而且半截 body 的连接绝不能回 keepalive 池。
CASE_URL='/drip?n=200&ms=150&size=8192&k=01'
out="$(h1raw abort-after --addr "127.0.0.1:$P_H1" --host demo.local --path "$CASE_URL" --nbytes 4096 --timeout 10)"
read_n="$(raw_field read "$out")"
if [[ -n "$read_n" && "$read_n" =~ ^[0-9]+$ && "$read_n" -gt 0 ]]; then ok "客户端读到 $read_n 字节后 close"; else bad "h1raw 没跑通: $out"; fi
wait_access "$CASE_URL" 8 || bad "访问行没出现"
assert_eq "访问行状态 200(不是 500)" "$(afield "$CASE_URL" status)" "200"
assert_match "err 是客户端方向(方向对就行:客户端先走时链路上还会串进源站被复位那一截)" "$(afield "$CASE_URL" err)" '^Downstream'
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"

# 上游侧:源站必须报出「我这侧写失败了」,而且是在滴完之前。
wait_origin gone /drip "$CASE_URL" 8 || bad "源站没报 gone:客户端走了,上游这条链路却没终止"
assert_nomatch "源站没把 200 片滴完(是被终止的,不是读完的)" "$(origin_note done /drip "$CASE_URL")" 'done endpoint=/drip'
assert_match "源站是写失败收场的" "$(origin_of gone /drip "$CASE_URL" err)" '^(BrokenPipeError|ConnectionResetError)$'
el="$(origin_of gone /drip "$CASE_URL" elapsed)"
if secs_between "$el" 0 5; then ok "源站 ${el}s 就被掐断(客户端 close 之后立刻)"
else bad "源站 elapsed=[$el] 不在 0..5 之间:上游被拖住了"; fi

# 脏连接判定:被放弃的连接带着没读完的 body,复用它就是串话。连打三发正常请求验它没回池。
codes=""
for _ in 1 2 3; do codes="$codes$(curl_h1 /static/hello.txt) "; done
assert_eq "撤流后连三发正常请求全 200(脏连接没进 keepalive 池)" "${codes% }" "200 200 200"
