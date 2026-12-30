#!/usr/bin/env bash
# 起一套夹具(一个 orbweb + 一个可控源站),跑 clientsim/cases/*.sh,按**访问日志与日志级别**判定。
#
# 用法:
#   clientsim/harness.sh                    # 跑全部用例
#   clientsim/harness.sh 04 09              # 只跑编号含这些片段的用例
#   BIN=… RUN=… clientsim/harness.sh        # 换二进制 / 换工作目录
#   KEEP=1 clientsim/harness.sh             # 跑完不清理,留进程与日志手搓
#   clientsim/harness.sh --shell            # 起好夹具后开一个子 shell(里面能直接 h1raw/h2raw/curl)
#
# 端口固定(见 clientsim/README.md):18801 明文 h1/h2c、18802 TLS(ALPN h2)、18803 明文 h2c、18811 源站。
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
SIM="$HERE/sim"
BIN="${BIN:-$REPO/target/debug/orbweb}"
RUN="${RUN:-$HERE/.state/run}"
P_H1=18801
P_TLS=18802
P_H2C=18803
P_ORIGIN=18811
KEEP="${KEEP:-0}"
SHELL_MODE=0
FILTER=()

for a in "$@"; do
  if [[ "$a" == "--shell" ]]; then SHELL_MODE=1; else FILTER+=("$a"); fi
done

[[ -x "$BIN" ]] || { echo "找不到二进制 $BIN(先 cargo build --offline --locked --bin orbweb)" >&2; exit 1; }
command -v python3 >/dev/null || { echo "需要 python3" >&2; exit 1; }

# 预检:端口被人占着就别往下跑。占着的进程会让夹具「看起来全绿」,其实每一发都打在它身上,
# 而它写的日志在另一个文件里 —— 排查过一整轮假失败才定位到这个。
occupied=()
for p in "$P_H1" "$P_TLS" "$P_H2C" "$P_ORIGIN"; do
  (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null && occupied+=("$p")
done
if ((${#occupied[@]})); then
  echo "端口已被占用:${occupied[*]} —— 先停掉占用的进程再跑" >&2
  exit 1
fi

rm -rf "$RUN"
mkdir -p "$RUN/htdocs"
CERTS="$RUN/certs"

# ---------------------------------------------------------------- 证书
# certs.sh 认 RUN,所以把它传下去,证书与夹具其它产物落在同一个目录里。
export RUN
"$HERE/certs.sh" | sed 's/^/  /'
CERTS="$RUN/certs"
[[ -f "$CERTS/orbweb-clientsim.crt" ]] || { echo "证书生成失败" >&2; exit 1; }

# ---------------------------------------------------------------- 静态根
# `root:` 是 nginx 语义:root + 完整 URI。所以 /static/hello.txt 落在 htdocs/static/ 下面。
mkdir -p "$RUN/htdocs/static"
printf 'hello clientsim\n' > "$RUN/htdocs/static/hello.txt"

# ---------------------------------------------------------------- 夹具配置
# 路径全用绝对路径(这份 yaml 是跑时生成的,不进仓库)。超时都调小,让「超时类」用例几秒内出结果。
cat > "$RUN/orbweb.yaml" <<EOF
# clientsim 夹具(由 clientsim/harness.sh 生成;不要手改,改了下次就跑没了)
server:
  threads: 4
  daemon: false
  pid_file: $RUN/orbweb.pid
  upgrade_sock: $RUN/orbweb.sock
  grace_period: 2s
  max_request_header_size: 16k      # 超大请求头用例(第 10 条)靠它;默认是 1m
  max_request_headers: 100          # 字段个数上限(第 25 条):故意压到 100,默认 255 那种数量级
                                    # 得堆两千个字段才量得动边界;字节上限是另一条(第 10 条)
  unknown_host_action: ${UNKNOWN_HOST_ACTION:-default_site}
                                    # 第 27 条按它分档断言:UNKNOWN_HOST_ACTION=reject clientsim/harness.sh 27
  downstream_header_timeout: 3s     # 慢头部用例等它
  downstream_body_timeout: 3s       # 慢请求体用例等它
  downstream_write_timeout: 2s      # 黑洞读端用例等它
  access_log:
    enabled: true
    format: text
    file: $RUN/access.log

listen:
  - id: h1
    addr: "127.0.0.1:$P_H1"
  - id: tls
    addr: "127.0.0.1:$P_TLS"
    tls:
      cert: $CERTS/orbweb-clientsim.crt
      key: $CERTS/orbweb-clientsim.key
      h2: true
  - id: h2c
    addr: "127.0.0.1:$P_H2C"

upstreams:
  origin:
    servers: ["127.0.0.1:$P_ORIGIN"]
    read_timeout: 3s
    write_timeout: 2s

sites:
  - name: edge-h1
    server_names: [demo.local, h1.demo.local, www.demo.local]
    listen: [h1]
    max_body_size: 8m
    locations:
      - path: /static/
        root: $RUN/htdocs
      # 与 /drip 同一个源站处理器,只是这个位置限平均投递速率(nginx limit_rate 口径);
      # 第 24 条走它,免得限速率去搅动 /drip 上的其它用例。
      - path: /driprate
        upstream: origin
        min_send_rate: 256k
      - path: /
        upstream: origin

  - name: edge-tls
    server_names: [h2.demo.local]
    listen: [tls]
    default_site: true
    max_body_size: 8m
    locations:
      - path: /static/
        root: $RUN/htdocs
      - path: /
        upstream: origin

  - name: edge-h2c
    server_names: [h2c.demo.local]
    listen: [h2c]
    locations:
      - path: /static/
        root: $RUN/htdocs
      - path: /
        upstream: origin
EOF

# ---------------------------------------------------------------- 起进程
cleanup() {
  [[ "$KEEP" == 1 || "$SHELL_MODE" == 1 ]] && return 0
  [[ -n "${ORIGIN_PID:-}" ]] && kill "$ORIGIN_PID" 2>/dev/null
  [[ -n "${ORB_PID:-}" ]] && kill "$ORB_PID" 2>/dev/null
  wait 2>/dev/null
  return 0
}
trap cleanup EXIT
trap 'cleanup; trap - INT; kill -INT $$' INT

# 源站的观察行是 append 写的:每场从空文件开始,断言才不会被上一场的行骗到。
: > "$RUN/origin.log"
python3 "$SIM/origin.py" --port "$P_ORIGIN" --log "$RUN/origin.log" >"$RUN/origin.out" 2>&1 &
ORIGIN_PID=$!

RUST_LOG="${RUST_LOG:-info}" "$BIN" run -c "$RUN/orbweb.yaml" >"$RUN/orbweb.log" 2>&1 &
ORB_PID=$!

wait_up() { # <端口> [秒]
  local p="$1" n="${2:-25}" i
  for ((i = 0; i < n; i++)); do
    if curl -sS -o /dev/null --max-time 1 "http://127.0.0.1:$p/echo" 2>/dev/null; then return 0; fi
    sleep 0.2
  done
  return 1
}

if ! wait_up "$P_H1"; then
  echo "orbweb 没起来,日志尾部:" >&2
  tail -15 "$RUN/orbweb.log" >&2
  exit 1
fi
# 端口通了但我们的进程已经死了 = 打在别人的实例上(预检之后又冒出来的占用者)
if ! kill -0 "$ORB_PID" 2>/dev/null; then
  echo "端口有人应答,但夹具自己起的 orbweb 已经退出 —— 多半是 bind 失败(端口被占)" >&2
  tail -5 "$RUN/orbweb.log" >&2
  exit 1
fi

# shellcheck source=clientsim/lib.sh
source "$HERE/lib.sh"

printf '夹具:bin=%s run=%s\n' "$BIN" "$RUN"
printf '监听:h1=%s tls=%s h2c=%s 源站=%s\n\n' "$P_H1" "$P_TLS" "$P_H2C" "$P_ORIGIN"

if [[ "$SHELL_MODE" == 1 ]]; then
  cat <<EOF
夹具已经起来了(KEEP 生效,退出这个 shell 会一起收掉):
  curl_h1 /echo                 明文 h1
  curl_h2 /echo                 TLS + ALPN h2(CA 正常校验)
  curl_h2c /echo                明文 h2c prior-knowledge
  h1raw abort-after --addr 127.0.0.1:$P_H1 --path /big --nbytes 4096
  h2raw baseline --addr 127.0.0.1:$P_H2C --h2c --host h2c.demo.local
  access /echo ; afield /echo err ; errors
EOF
  "${SHELL:-bash}" -i
  exit 0
fi

# ---------------------------------------------------------------- 跑用例
shopt -s nullglob
CASES=("$HERE"/cases/*.sh)
[[ ${#FILTER[@]} -gt 0 ]] && {
  kept=()
  for c in "${CASES[@]}"; do
    for f in "${FILTER[@]}"; do [[ "$c" == *"$f"* ]] && { kept+=("$c"); break; }; done
  done
  CASES=("${kept[@]}")
}
[[ ${#CASES[@]} -eq 0 ]] && { echo "没有用例可跑" >&2; exit 1; }

for case_file in "${CASES[@]}"; do
  name="$(basename "$case_file" .sh)"
  ERR_BEFORE="$(errors)"
  CASE_URL=""
  printf '== %s\n' "$name"
  # 用例里 ok/bad 计数要带回来,所以 source 而不是子进程执行。
  source "$case_file"
  printf '\n'
done

printf '%d passed, %d failed\n' "$PASS" "$FAIL"
if [[ $FAIL -gt 0 ]]; then
  printf '失败项:\n'
  for n in "${FAILED_NAMES[@]}"; do printf '  - %s\n' "$n"; done
  exit 1
fi
