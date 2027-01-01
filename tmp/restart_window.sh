#!/usr/bin/env bash
# 量一次「换进程」的服务空窗:密探一直打,同时跑那条换进程的命令。
#
# 为什么要有这个脚本:`systemctl restart` 在 socket activation 下端口不关,所以监控里**看不到**
# `Connection refused` —— 空窗变成「连接排在 accept 队列里等人收」,表现为延迟与客户端超时。
# 只看 is-active 与状态码是不是 5xx 会把它读成「一切正常」,得有人在窗口里连打才量得到。
#
# 用法(在跑着服务的那台机上):
#   ENDPOINTS='200|https://www.example.com/|--resolve www.example.com:443:127.0.0.1' ./tmp/restart_window.sh
#
# 环境变量:
#   ENDPOINTS   分号分隔的 `期望码|URL|额外 curl 参数`,至少一条。URL 请指向本机监听口
#               (`--resolve 名字:端口:127.0.0.1` 或直接 127.0.0.1)—— 公网地址与域名不写进仓库。
#   CMD         窗口里跑的那条命令,默认 `systemctl restart orbweb`。想先验一遍量法本身(不换进程)
#               就写 `CMD=:`:那样每一路的非期望应当是 0。
#   WINDOW      每路探针的秒数,默认 45。要大于 CMD 的耗时,否则量不到尾巴。
#   UNIT        journal 里读哪个 unit 的时间线,默认 orbweb;写 `UNIT=-` 跳过。
#   CONCURRENCY 每路之间是否并行(探针各占一个后台循环),固定并行,这里没有开关。
#
# 期望码要按这个端点**本来**答什么写:301 的站点写 301,健康检查写 200。写错会得到一排假红。
set -u
WINDOW=${WINDOW:-45}
CMD=${CMD:-systemctl restart orbweb}
UNIT=${UNIT:-orbweb}
ENDPOINTS=${ENDPOINTS:?用法:ENDPOINTS=\"200|https://…|--resolve 名:443:127.0.0.1\" ./tmp/restart_window.sh}
OUT=$(mktemp -d)
trap 'rm -rf "$OUT"' EXIT

probe() { # probe NAME EXPECT URL [CURL-ARG…]
  local name=$1 expect=$2 url=$3; shift 3
  local end=$(( SECONDS + WINDOW )) n=0 bad=0 slow=0 code t ms
  : > "$OUT/$name.codes"
  while [ $SECONDS -lt $end ]; do
    read -r code t <<<"$(curl -s -o /dev/null -m 2 -w '%{http_code} %{time_total}' "$@" "$url" 2>/dev/null || echo '000 2')"
    n=$((n + 1))
    printf '%s\n' "$code" >> "$OUT/$name.codes"
    [ "$code" = "$expect" ] || bad=$((bad + 1))
    ms=$(awk -v s="$t" 'BEGIN{printf "%d", s*1000}')
    [ "$ms" -gt "$slow" ] && slow=$ms
    sleep 0.02
  done
  printf '%-10s 期望=%-4s 次数=%-5s 非期望=%-3s 最慢=%sms  分布=%s\n' "$name" "$expect" "$n" "$bad" "$slow" \
    "$(sort "$OUT/$name.codes" | uniq -c | tr '\n' ' ')"
}

i=0
while IFS='|' read -r expect url extra; do
  [ -n "${expect:-}" ] || continue
  i=$((i + 1))
  # `extra` 是空格分隔的 curl 参数;不给就是空数组(macOS 的 bash 3.2 在 set -u 下不许裸展开)。
  # shellcheck disable=SC2086
  probe "p$i" "$expect" "$url" $extra &
done <<< "$(printf '%s' "$ENDPOINTS" | tr ';' '\n')"

sleep 1.5   # 先让每一路攒几条基线,免得第一发就算进窗口
echo "=== 窗口里跑:$CMD"
$CMD
echo "=== 探针结果(每一路 ${WINDOW}s 内无间隔连打):"
wait

if [ "$UNIT" != "-" ]; then
  echo "=== $UNIT 的时间线(换进程的两端与认领继承 fd 的那行):"
  journalctl -u "$UNIT" --since "-$((WINDOW + 5))s" -o short-precise --no-pager 2>/dev/null |
    grep -E "Stopping $UNIT|Stopped $UNIT|Starting $UNIT|Started $UNIT|socket activation" |
    cut -c1-96
  echo "  err 级新日志:$(journalctl -u "$UNIT" --since "-$((WINDOW + 5))s" -p err --no-pager 2>/dev/null | grep -cv '^--')"
fi
