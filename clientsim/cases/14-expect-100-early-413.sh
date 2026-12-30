#!/usr/bin/env bash
# Expect: 100-continue 而源站提前应答:客户端不该把整个请求体发完,源站一个体字节都不读。
CASE_URL="/early-413"
out="$(h1raw upload-abort --addr "127.0.0.1:$P_H1" --host demo.local --path /early-413 --bytes 4194304 --rate 262144 --stop-after 4 --expect-continue --timeout 12)"
if [[ "$out" =~ resp_first_line=HTTP/1\.1\ 413 ]]; then ok "客户端收到提前应答 413"; else bad "客户端没收到 413: $out"; fi
if [[ "$out" =~ sent_bytes=([0-9]+) ]]; then sent="${BASH_REMATCH[1]}"
  if (( sent < 4194304 )); then ok "客户端没把 4 MiB 体发完(只发了 $sent 字节)"; else bad "提前应答没起作用,体发完了 $sent 字节"; fi
fi
line="$(grep -E 'early413' "$RUN/origin.log" 2>/dev/null | tail -1)"
assert_match "源站没读请求体" "$line" 'expect=yes got_body=0'
