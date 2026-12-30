#!/usr/bin/env bash
# 未知帧类型:RFC 7540 §4.2 要求**忽略**它,所以合规代理有两条正当反应 —— 照常把这条请求回完,
# 或者按自己的策略收口。两条都算过;不许做的是把它记成服务端故障刷 ERROR。
CASE_URL="/echo"
out="$(h2raw unknown-frame --h2c --addr "127.0.0.1:$P_H2C" --host h2c.demo.local --path /echo --timeout 6)"
goaway="$(raw_field goaway "$out")"; closed="$(raw_field conn_closed "$out")"; done_f="$(raw_field stream_done "$out")"
if [[ "$done_f" == yes ]]; then ok "未知帧被忽略,请求照常回完(RFC §4.2 要求的行为)"
elif [[ "$goaway" == yes || "$closed" == yes ]]; then ok "未知帧被收口(goaway=$goaway conn_closed=$closed)"
else bad "未知帧既没被忽略也没被收口: $out"; fi
n="$(errors_since "$ERR_BEFORE")"
if [[ "$n" -le 1 ]]; then ok "ERROR 只 $n 行"; else bad "未知帧刷了 $n 行 ERROR"; fi
