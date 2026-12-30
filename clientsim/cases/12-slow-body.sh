#!/usr/bin/env bash
# 慢请求体(R-U-Dead-Yet 的一滴):头写完就按 512B/400ms 滴体,命中的是 downstream_body_timeout(3s)。
CASE_URL="/slowbody"
python3 - "$P_H1" <<'PY' > "$RUN/slowbody.req"
import sys
port = sys.argv[1]
head = f"POST /slowbody HTTP/1.1\r\nHost: demo.local\r\nContent-Length: 200000\r\nConnection: close\r\n\r\n".encode()
sys.stdout.buffer.write(head)
sys.stdout.buffer.write(b"a" * 512)
PY
out="$(h1raw send --addr "127.0.0.1:$P_H1" --stdin --chunk 512 --ms 400 --timeout 10 <"$RUN/slowbody.req")"
el="$(raw_field elapsed "$out")"; closed="$(raw_field closed_by "$out")"
if awk -v t="$el" 'BEGIN{exit !(t>=2.5)}'; then ok "滴到 ${el}s 被收口(body_timeout=3s)"; else bad "没等到超时:elapsed=$el closed_by=$closed"; fi
assert_eq "连接被代理关掉" "$closed" "peer"
assert_eq "不刷 ERROR" "$(errors_since "$ERR_BEFORE")" "0"
