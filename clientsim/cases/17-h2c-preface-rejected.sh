#!/usr/bin/env bash
# 明文口收到 h2 连接预置:pingora 的 h2c 默认关,orbweb 没打开,所以这必须是一次干净的坏请求 ——
# 回 HTTP/1.1 400,而不是握手挂死或刷 ERROR。(docs/04 原先写着明文收 h2c,是错的,这条钉住实测。)
CASE_URL="/"
out="$(python3 - "$P_H2C" <<'PY'
import socket, struct, sys, time
t0 = time.time()
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=6)
s.sendall(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
s.sendall(struct.pack("!I", 0)[1:] + bytes([0x4, 0x0]) + struct.pack("!I", 0))
s.settimeout(4)
try:
    data = s.recv(128)
except socket.timeout:
    data = b""
s.close()
first = data.split(b"\r\n", 1)[0].decode("latin1") if data else "-"
parts = first.split()
print(f"proto={parts[0] if parts else '-'}")
print(f"status={parts[1] if len(parts) > 1 else '-'}")
print(f"elapsed={time.time() - t0:.2f}")
PY
)"
assert_eq "明文口对 h2 预置回 400" "$(raw_field status "$out")" "400"
assert_eq "回的是 HTTP/1.1 而不是 h2 帧" "$(raw_field proto "$out")" "HTTP/1.1"
n="$(errors_since "$ERR_BEFORE")"
if [[ "$n" -le 1 ]]; then ok "ERROR 只 $n 行"; else bad "h2 预置刷了 $n 行 ERROR"; fi
