#!/usr/bin/env bash
# TLS 上 ALPN 与报文不一致的两种客户端(2026-12-30 实测):
#   谈成 h2 却发 h1 报文 -> 服务端回一帧协议通知(21 字节,不是状态行)并关掉连接;
#   不给 ALPN -> 按 h1 服务(回 200)。
# 两种都不许刷 ERROR:这是客户端不会说话,不是我们的故障。
CASE_URL="/echo"
req='GET /echo HTTP/1.1\r\nHost: h2.demo.local\r\nConnection: close\r\n\r\n'
o1="$(h1raw send --raw "$req" --tls --alpn h2 --sni h2.demo.local --addr "127.0.0.1:$P_TLS" --timeout 6)"
if [[ "$o1" =~ closed_by=peer ]] && ! [[ "$o1" =~ resp_first_line=HTTP/1\.1\ 2 ]]; then
  ok "谈成 h2 却发 h1:被收口,没当成 h1 服务"
else
  bad "谈成 h2 却发 h1 的形状变了: $o1"
fi
o2="$(h1raw send --raw "$req" --tls --alpn none --sni h2.demo.local --addr "127.0.0.1:$P_TLS" --timeout 6)"
if [[ "$o2" =~ resp_first_line=HTTP/1\.1\ 200 ]]; then ok "不给 ALPN:按 h1 服务(200)"; else bad "不给 ALPN 期望 200: $o2"; fi
n="$(errors_since "$ERR_BEFORE")"
if [[ "$n" -eq 0 ]]; then ok "不刷 ERROR (0)"; else bad "ALPN 不一致刷了 $n 行 ERROR"; fi
