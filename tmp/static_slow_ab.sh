#!/usr/bin/env bash
# 静态选路的慢盘 A/B:同一台容器、同一份夹具、同一个二进制,三臂 —— auto(现状,按实测读耗时
# 选路)/ pool(一律进 64 槽阻塞池)/ inline(一律在 worker 上就地做)—— 乘上每 op 注入的延迟
# 0 / 200 µs / 2 ms。
#
# 「慢盘」是注入出来的,不是真 NFS:tmp/io_delay_shim.c 给静态根下的 openat/fstat/read 每个 op
# 睡固定时长。NFS 的代价就是每个 op 一个往返,页缓存命中时也只剩这几个 op,所以形状对得上;
# 但它不是真挂载,数字要按「注入延迟的函数」读,不要当成某块具体盘的读数。
#
# 三臂里 inline / pool 两臂需要二进制认 ORBWEB_STATIC_IO_MODE —— 那是本轮为量这一格临时加的
# 开关(见 WORKLOG),仓库里的二进制没有它,跑出来的三臂会全是 auto。
#
# 跑法(与 tmp/bench_linux.sh 同一台容器):
#   docker exec owlinux bash -c 'mkdir -p /work/slowab && cp /src/tmp/static_slow_ab.sh \
#     /src/tmp/io_delay_shim.c /work/slowab/ && cd /work/slowab && \
#     BIN=/target-linux/release/orbweb bash ./static_slow_ab.sh'
#
# 单监听口,所以 `server.threads: 8`(AGENTS 第 6 条:按口对齐,每口 8 个)。
set -u
cd "$(dirname "$0")"
BIN=${BIN:-/target-linux/release/orbweb}
PORT=18097
ADMIN=18098
PASS=slow-ab-pass
# 静态根要放在标记词之外:垫片认的是「路径里含标记」,而 orbweb 的安全打开是先绝对路径开根目录、
# 再逐分量相对打开 —— 根目录那一次开的是 `/work/slowroot`,标记写成一个路径段才认得出它,
# 下面的分量靠 dirfd 继承。夹具自己的配置与日志因此留在快的一侧。
ROOT=${SLOWROOT:-$(dirname "$PWD")/slowroot}
CONF=$PWD/slow.yaml
DELAY_MARKER=slowroot

[ -x "$BIN" ] || { echo "找不到二进制:$BIN"; exit 1; }
cc -O2 -shared -fPIC -o io_delay_shim.so io_delay_shim.c || { echo "垫片编译失败"; exit 1; }

mkdir -p "$ROOT"
head -c 4096 /dev/urandom | base64 | head -c 4096 > "$ROOT/bench.html"

cat > "$CONF" <<EOF
server:
  threads: 8
  daemon: false
  pid_file: /tmp/orbweb_slowab.pid
  upgrade_sock: /tmp/orbweb_slowab.sock
  error_log: $PWD/error.log
  admin:
    listen: 127.0.0.1:$ADMIN
    password: $PASS
listen:
  - id: web
    addr: 127.0.0.1:$PORT
sites:
  - name: slow
    server_names: ["slow.test", "127.0.0.1"]
    listen: [web]
    access_log: false
    locations:
      - path: /
        root: $ROOT
        index: [bench.html]
EOF

# 垫片自己的对照:开 + 读一次应当是 2 个 op,所以约 2 × 延迟。
control() {
  ORBWEB_IO_DELAY_US=1000 ORBWEB_SLOW_MARKER=$DELAY_MARKER LD_PRELOAD=$PWD/io_delay_shim.so \
    python3 -c 'import time; t=time.time(); open("'"$ROOT"'/bench.html","rb").read(); print(f"注入 1000us:python 的开+读实测 {(time.time()-t)*1000:.1f} ms(python 自己比 orbweb 多几个 op,这一行只证垫片在生效)")'
  ORBWEB_IO_DELAY_US=1000 ORBWEB_SLOW_MARKER=$DELAY_MARKER LD_PRELOAD=$PWD/io_delay_shim.so \
    "$BIN" run -c "$CONF" > /dev/null 2>&1 &
  local pid=$!
  sleep 1.5
  ab -q -n 300 -c 4 -k "http://127.0.0.1:$PORT/" > /dev/null 2>&1
  echo "  orbweb 自己量的每发读耗时:$(metric)"
  kill -TERM "$pid" 2>/dev/null
  wait "$pid" 2>/dev/null
}

cpu_ticks() { awk '{print $14 + $15}' "/proc/$1/stat"; }
threads() { ls "/proc/$1/task" | wc -l; }
metric() {
  # `mode` 是自适应那一档的答案,强制臂(force)不写它 —— 哪一臂看线程数,不看这一行。
  curl -sS -m 3 -H "Authorization: Bearer $PASS" "http://127.0.0.1:$ADMIN/metrics" 2>/dev/null |
    grep -E '^orbweb_static_io_(mode|read_microseconds|rejected_total)' | tr -d '\n' |
    sed -e 's/orbweb_static_io_//g' -e 's/^[a-z_]* //;s/^[a-z_]*{[^}]*} //' | tr '\n' ' '
}

run_arm() { # $1=delay_us $2=mode
  local delay=$1 mode=$2 pid out rps failed t0 t1 c0 c1 peak=0
  : > error.log
  if [ "$mode" = auto ]; then unset ORBWEB_STATIC_IO_MODE; else export ORBWEB_STATIC_IO_MODE=$mode; fi
  ORBWEB_IO_DELAY_US=$delay ORBWEB_SLOW_MARKER=$DELAY_MARKER LD_PRELOAD=$PWD/io_delay_shim.so \
    "$BIN" run -c "$CONF" >> error.log 2>&1 &
  pid=$!
  for _ in $(seq 50); do
    curl -s -o /dev/null -H 'Host: slow.test' "http://127.0.0.1:$PORT/" && break
    sleep 0.2
  done
  # 预热:让 EWMA 先收到样本,也让 ab 自己的连接池与页缓存就位
  ab -q -n 2000 -c 50 -k "http://127.0.0.1:$PORT/" > /dev/null 2>&1
  c0=$(cpu_ticks "$pid"); t0=$(threads "$pid")
  out=$(ab -q -e 1 -n 20000 -c 50 -k "http://127.0.0.1:$PORT/" 2>&1)
  c1=$(cpu_ticks "$pid"); t1=$(threads "$pid")
  for _ in 1 2 3 4 5; do
    n=$(threads "$pid"); [ "$n" -gt "$peak" ] && peak=$n
    sleep 0.05
  done
  rps=$(printf '%s\n' "$out" | awk '/Requests per second/ {print $4}')
  failed=$(printf '%s\n' "$out" | awk '/Failed requests/ {print $3; exit}')
  [ -n "${rps:-}" ] || rps='-'
  p99=$(printf '%s\n' "$out" | awk '/^ *99%/ {print $2}')
  echo "delay=${delay}us mode=$mode  RPS=${rps:-} 失败=${failed:-0} p99=${p99:-?}ms 线程=${t1}(峰值 $peak) CPU=$(( (c1 - c0) / 100 ))s  $(metric)"
  kill -TERM "$pid" 2>/dev/null
  wait "$pid" 2>/dev/null
}

# 强制臂靠的是 ORBWEB_STATIC_IO_MODE。仓库里的二进制没有这个开关(本轮为量这一格临时加的),
# 没有它时三臂会全跑成 auto 而看不出来,所以先对个照:快盘上 pool 臂应当明显长出阻塞池线程。
override_present() { # 返回 0 = 强制开关在
  local n
  ORBWEB_STATIC_IO_MODE=pool ORBWEB_IO_DELAY_US= LD_PRELOAD=$PWD/io_delay_shim.so \
    "$BIN" run -c "$CONF" >> error.log 2>&1 &
  local forced=$!
  sleep 1.2
  ab -q -n 2000 -c 50 -k "http://127.0.0.1:$PORT/" > /dev/null 2>&1
  n=$(threads "$forced")
  kill -TERM "$forced" 2>/dev/null
  wait "$forced" 2>/dev/null
  # 开关在:快盘上被强制走池,64 槽 + 阻塞池会长到上百条;开关不在:这一臂跑成 auto,十几条。
  echo "  对照:快盘 + ORBWEB_STATIC_IO_MODE=pool → $n 条线程" >&2
  [ "$n" -ge 40 ]
}

echo "== 垫片对照 =="
control
if override_present; then echo "  强制开关在:三臂各跑各的"; else
  echo "  这个二进制不认 ORBWEB_STATIC_IO_MODE —— pool / inline 两臂会跑成 auto,数字只有一臂可信"
fi
echo "== 三臂 x 三档延迟(4 KiB 热文件,keepalive,ab -n 20000 -c 50 -k,8 线程)=="
for delay in 0 200 2000; do
  for mode in auto pool inline; do
    run_arm "$delay" "$mode"
  done
done
