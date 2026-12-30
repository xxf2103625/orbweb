#!/usr/bin/env bash
# 慢头部(Slowloris 的一滴):每 400ms 一行,永远不写完。命中的是 downstream_header_timeout(3s),
# 连接由代理关掉;这是客户端方向,不该刷 ERROR。
CASE_URL="/slowhdr"
req="GET /slowhdr HTTP/1.1\r\nHost: demo.local\r\nX-A: 1\r\nX-B: 2\r\nX-C: 3\r\nX-D: 4\r\nX-E: 5\r\nX-F: 6\r\n"
out="$(printf '%b' "$req" | h1raw send --stdin --addr "127.0.0.1:$P_H1" --chunk 12 --ms 400 --timeout 8)"
el="$(raw_field elapsed "$out")"
closed="$(raw_field closed_by "$out")"
if awk -v t="$el" 'BEGIN{exit !(t>=2.5)}'; then ok "拖到 ${el}s 才被收口(header_timeout=3s)"; else bad "没等到超时:elapsed=$el closed_by=$closed"; fi
assert_eq "连接是被对端(代理)关的" "$closed" "peer"
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
