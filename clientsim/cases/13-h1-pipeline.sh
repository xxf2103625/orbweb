#!/usr/bin/env bash
# 一条连接上连发三个请求(HTTP/1.1 pipeline)。实测口径:代理一轮只读一条请求,
# 第一条正常回 200,后面那两条根本不回,连接被关掉 —— 不是乱序,也不是把三条并成一条。
# 这条钉的是「不许把流水线的字节当成一条请求解析」以及「不许刷 ERROR」。
CASE_URL="/echo?p=pipe"
out="$(h1raw pipeline --addr "127.0.0.1:$P_H1" --host demo.local --path '/echo?p=pipe' --count 3 --timeout 10)"
resp="$(raw_field responses "$out")"; codes="$(raw_field codes "$out")"
if [[ "$codes" == 200 || "$codes" == "200,200,200" ]]; then ok "第一条(或全部)回 200: codes=$codes"; else bad "pipeline 响应码异常: codes=[$codes] out=$out"; fi
if [[ "$resp" == 1 ]]; then ok "只回第一条,后续流水线字节不服务(实测)"; elif [[ "$resp" == 3 ]]; then ok "三条都回(代理支持 pipeline)"; else bad "回了一半: responses=$resp"; fi
n="$(errors_since "$ERR_BEFORE")"
if [[ "$n" -eq 0 ]]; then ok "不刷 ERROR (0)"; else bad "pipeline 刷了 $n 行 ERROR"; fi
