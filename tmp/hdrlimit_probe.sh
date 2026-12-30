#!/usr/bin/env bash
# 请求头上限的边界测量(默认 1m 那一档)。夹具 clientsim 把限额设成 16k,量不到默认值的行为,
# 所以这里另起一份实例:同一份 yaml,删掉 max_request_header_size 那一行。
# 约定同 tmp/ 里其余夹具:只在本地与测试机跑,不入库。
set -u
cd "$(dirname "$0")/.."
BIN=${BIN:-target/debug/orbweb}
RUN=clientsim/.state/run
SRC="$RUN/orbweb.yaml"
CFG="$RUN/hdrlimit-default.yaml"
LOG="$RUN/hdrlimit.log"
ACC="$RUN/hdrlimit-access.log"

grep -v 'max_request_header_size' "$SRC" | sed "s#$RUN/access.log#$ACC#" > "$CFG"

pkill -f "sim/origi[n].py" 2>/dev/null
pkill -f "target/debug/orbweb ru[n]" 2>/dev/null
sleep 0.6
: > "$ACC"; : > "$LOG"
python3 clientsim/sim/origin.py --port 18811 --log "$RUN/origin.log" >/dev/null 2>&1 &
sleep 0.5
RUST_LOG=info "$BIN" run -c "$CFG" > "$LOG" 2>&1 &
sleep 3

R=(--resolve "demo.local:18801:127.0.0.1" --resolve "h2.demo.local:18802:127.0.0.1")
h1() { # <字节> → 状态行
  python3 -c "print('GET /hugehdr HTTP/1.1\r\nHost: demo.local\r\nX-Big: ' + 'a'*$1 + '\r\nConnection: close\r\n\r\n', end='')" \
    | python3 clientsim/sim/h1raw.py send --stdin --addr 127.0.0.1:18801 --timeout 10 --expect-bytes 30 \
    | grep -oE "resp_first_line=[^ ]+ [^ ]+ [^ ]*" || echo "无响应"
}
h1n() { # <头个数> → 状态行(每个头 10 字节值)
  python3 -c "
import sys
n = $1
print('GET /hugehdr HTTP/1.1\r\nHost: demo.local\r\n' + ''.join(f'X-N{i}: 0123456789\r\n' for i in range(n)) + 'Connection: close\r\n\r\n', end='')" \
    | python3 clientsim/sim/h1raw.py send --stdin --addr 127.0.0.1:18801 --timeout 10 --expect-bytes 30 \
    | grep -oE "resp_first_line=[^ ]+ [^ ]+ [^ ]*" || echo "无响应"
}
h2() { # <字节> → 状态码
  local hdr=()
  if [[ "${2:-}" == many ]]; then
    for ((i = 0; i < 3000; i++)); do hdr+=(-H "X-N$i: 0123456789"); done
  else
    hdr=(-H "X-Big: $(python3 -c "print('a'*$1, end='')")")
  fi
  curl -sS -o /dev/null -w '%{http_code}' --max-time 12 --http2 --cacert "$RUN/certs/ca.crt" \
    "${R[@]}" "${hdr[@]}" "https://h2.demo.local:18802/hugehdr" 2>/dev/null || echo "无状态"
}
lines() { grep -c 'hugehdr' "$ACC" 2>/dev/null || echo 0; }

echo "== 默认限额(没写 max_request_header_size = 1 MiB,护栏 1 MiB + 64 KiB)"
echo "h1 700 KiB 单头      : $(h1 716800)"
echo "h1 1 MiB 单头        : $(h1 1048576)"
echo "h1 1 MiB+64 KiB 单头 : $(h1 1114112)"
echo "h1 2 MiB 单头        : $(h1 2097152)"
echo "h1 253 个头          : $(h1n 253)"
echo "h1 254 个头          : $(h1n 254)"
echo "访问行数(hugehdr)   : $(lines)"
echo "h2 40 KiB 单头       : $(h2 40960)"
echo "h2 3000 个小头        : $(h2 0 many)"
echo "h2 100 KiB 单头      : $(h2 102400)"
echo "h2 1.2 MiB 单头      : $(h2 1258291)"
echo "访问行数(hugehdr)   : $(lines)"
tail -3 "$LOG" | cut -c1-150
pkill -f "target/debug/orbweb ru[n]" 2>/dev/null
pkill -f "sim/origi[n].py" 2>/dev/null
true
