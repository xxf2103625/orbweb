#!/usr/bin/env bash
# Throughput and memory: orbweb against nginx, one Linux box, one load generator.
#
# Run it inside a Linux container that has nginx and ab installed (the same image the upgrade check
# uses):
#
#   docker run -d --name orbweb-linux --platform linux/arm64 -v "$PWD":/src:ro \
#     -e CARGO_TARGET_DIR=/target-linux rust:1-bookworm sleep infinity
#   docker exec orbweb-linux bash -c 'apt-get update -qq && apt-get install -y -qq nginx apache2-utils python3'
#   docker exec orbweb-linux bash -c 'cd /src && cargo build --locked --release'
#   docker exec orbweb-linux bash -c 'mkdir -p /work/tmp && cp /src/tmp/bench_linux.sh /work/tmp/ && \
#     cd /work && BIN=/target-linux/release/orbweb RUN=/work/bench ./tmp/bench_linux.sh'
#
# Both servers get the same four jobs -- serve a 4 KiB file, the same file with the access log on,
# and proxy to the same upstream, plain and through a response cache -- from the same nginx upstream
# process, so the difference being measured is the layer and nothing else. Both get 2
# threads/workers, which is what a small entry box would run.
#
# Two of the four exist because the first two hide something. The plain cells run with
# `access_log: false` on both servers, so a regression in the access-log path cannot be seen there;
# `logged` turns it on for both. And nothing in the plain cells touches the response cache at all, so
# `cache` proxies the same upstream through one -- an in-memory store against nginx's `proxy_cache`
# files, which is a comparison of layers rather than a like-for-like one, and is read as "what does
# the cache layer cost on a hit".
#
# `access_log` is a server-wide key, not a listener one, so `logged` runs as a second orbweb process;
# the RSS and thread columns count each instance on its own `-c` argument, so the two never add up
# together.
#
# The numbers are only as good as the box: a container on a laptop, with the load generator inside
# it too. What they are good for is a regression you can see, and a baseline to put next to the
# claim in docs/11 that this thing is not slower than nginx.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=${BIN:-target/release/orbweb}
RUN=${RUN:-tmp/bench}
ROUNDS=${ROUNDS:-3}
N=${N:-20000}
C=${C:-50}

NGINX_STATIC=127.0.0.1:18380
ORB_STATIC=127.0.0.1:18381
NGINX_PROXY=127.0.0.1:18382
ORB_PROXY=127.0.0.1:18383
NGINX_LOGGED=127.0.0.1:18384
ORB_LOGGED=127.0.0.1:18385
NGINX_CACHE=127.0.0.1:18386
ORB_CACHE=127.0.0.1:18387
UPSTREAM=127.0.0.1:18390

if [ "$(uname -s)" != Linux ]; then
  printf 'bench_linux: run this in a Linux container, this is %s\n' "$(uname -s)"
  exit 2
fi
[ -x "$BIN" ] || { printf 'bench_linux: %s is not an executable (cargo build --release?)\n' "$BIN"; exit 2; }
command -v ab >/dev/null || { echo 'bench_linux: apache2-utils (ab) is missing'; exit 2; }
command -v nginx >/dev/null || { echo 'bench_linux: nginx is missing'; exit 2; }

rm -rf "$RUN"
mkdir -p "$RUN/www"
# Absolute, because nginx resolves a relative `-c` and a relative `root` against its own prefix,
# not against our working directory.
RUN=$(cd "$RUN" && pwd)
# A little over 4 KiB of text: one packet's worth of body, so the numbers are about request handling
# and not about copying a large file.
python3 -c "open('$RUN/www/bench.html','w').write('orbweb-vs-nginx\n' * 293)"

cat > "$RUN/nginx.conf" <<CONF
pid $RUN/nginx.pid;
worker_processes 2;
error_log $RUN/nginx-error.log crit;
events { worker_connections 8192; }
http {
  access_log off;
  sendfile on;
  tcp_nopush on;
  keepalive_timeout 65s;
  proxy_cache_path $RUN/nginx-cache levels=1:2 keys_zone=bench:8m max_size=64m inactive=60s;
  # The upstream both proxies front: the same file, the same process, for both of them.
  server {
    listen $UPSTREAM;
    server_name bench-upstream;
    root $RUN/www;
  }
  # Upstream connection reuse, so the proxy cells compare reuse against reuse. Without this block
  # nginx opens a new upstream connection for every request -- caching them is this module's
  # keepalive directive, and there is no default -- while pingora's proxy reuses by default, so the
  # two proxy cells were measuring orbweb reusing against nginx reconnecting. proxy_http_version 1.1
  # and an empty Connection are what the reuse needs on the request side. (No backticks in here for
  # the reason two blocks down spells out: this heredoc is unquoted, and the first draft of this
  # comment had them, so bash ran "keepalive" and "Connection" as commands.)
  upstream bench {
    server $UPSTREAM;
    keepalive 64;
    keepalive_requests 1000;
  }
  server {
    listen $NGINX_STATIC;
    server_name bench-static;
    root $RUN/www;
  }
  server {
    listen $NGINX_PROXY;
    server_name bench-proxy;
    location / {
      proxy_http_version 1.1;
      proxy_set_header Connection "";
      proxy_pass http://bench;
    }
  }
  # The same static file, with the access log this time: the http-level "access_log off" above is
  # what the plain cells run under, and this block is what the logged cell runs under. (No backticks
  # in here: this heredoc is unquoted so the run directory expands, and a backtick is a command
  # substitution.)
  server {
    listen $NGINX_LOGGED;
    server_name bench-logged;
    access_log $RUN/nginx-access.log combined;
    root $RUN/www;
  }
  server {
    listen $NGINX_CACHE;
    server_name bench-cache;
    location / {
      proxy_cache bench;
      proxy_cache_valid 200 60s;
      proxy_cache_lock on;
      # Escaped: this heredoc is unquoted so the run directory expands, which means an unquoted nginx
      # variable aborts the script under set -u -- and a backtick would run a command instead of
      # commenting. Both traps are why this note is here.
      add_header X-Cache \$upstream_cache_status;
      proxy_http_version 1.1;
      proxy_set_header Connection "";
      proxy_pass http://bench;
    }
  }
}
CONF

cat > "$RUN/orbweb.yaml" <<YAML
server:
  threads: 2
  pid_file: $RUN/orbweb.pid
  upgrade_sock: $RUN/orbweb.sock
  access_log:
    enabled: false
  # Room for the one 4 KiB object many times over, so nothing in the cache cell is eviction.
  cache:
    max_bytes: 8m
    max_object_size: 1m
listen:
  - id: static
    addr: $ORB_STATIC
  - id: proxy
    addr: $ORB_PROXY
  - id: cached
    addr: $ORB_CACHE
sites:
  - name: static
    default_site: true
    listen: [static]
    locations:
      - path: /
        root: $RUN/www
        index: [bench.html]
  - name: proxy
    default_site: true
    listen: [proxy]
    locations:
      - path: /
        upstream: up
  # The same proxied job with a cache in front of it. The upstream says nothing about freshness, so
  # default_ttl is what makes the object storable at all.
  - name: cached
    default_site: true
    listen: [cached]
    locations:
      - path: /
        upstream: up
        cache:
          default_ttl: 60s
upstreams:
  up:
    servers: ["$UPSTREAM"]
YAML

# The logged cell cannot share the process: `access_log` is a server-wide key, and running the plain
# cells with logging off is the point of them.
cat > "$RUN/orbweb-logged.yaml" <<YAML
server:
  threads: 2
  pid_file: $RUN/orbweb-logged.pid
  upgrade_sock: $RUN/orbweb-logged.sock
  access_log:
    enabled: true
    format: text
    file: $RUN/orbweb-access.log
listen:
  - id: logged
    addr: $ORB_LOGGED
sites:
  - name: logged
    default_site: true
    listen: [logged]
    locations:
      - path: /
        root: $RUN/www
        index: [bench.html]
YAML

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${ORB_LOG:-}" ] && kill "$ORB_LOG" 2>/dev/null
  [ -n "${NGX:-}" ] && nginx -c "$RUN/nginx.conf" -s quit 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

ulimit -n 65536 2>/dev/null || true
nginx -c "$RUN/nginx.conf" & NGX=$!
for _ in $(seq 40); do curl -sS -m 2 -o /dev/null "http://$UPSTREAM/bench.html" 2>/dev/null && break; sleep 0.25; done
"$BIN" run -c "$RUN/orbweb.yaml" > "$RUN/orbweb.log" 2>&1 & ORB=$!
for _ in $(seq 40); do curl -sS -m 2 -o /dev/null "http://$ORB_STATIC/bench.html" 2>/dev/null && break; sleep 0.25; done
"$BIN" run -c "$RUN/orbweb-logged.yaml" > "$RUN/orbweb-logged.log" 2>&1 & ORB_LOG=$!
for _ in $(seq 40); do curl -sS -m 2 -o /dev/null "http://$ORB_LOGGED/bench.html" 2>/dev/null && break; sleep 0.25; done

# Both must actually serve the same bytes, or the comparison is between a response and an error.
want_same() {
  a=$(curl -sS -m 5 "http://$1/bench.html" | wc -c | tr -d ' ')
  b=$(curl -sS -m 5 "http://$2/bench.html" | wc -c | tr -d ' ')
  [ "$a" = "$b" ] || { printf 'bench_linux: %s served %s bytes and %s served %s\n' "$1" "$a" "$2" "$b"; exit 2; }
}
want_same "$NGINX_STATIC" "$ORB_STATIC"
want_same "$NGINX_PROXY" "$ORB_PROXY"
want_same "$NGINX_LOGGED" "$ORB_LOGGED"
want_same "$NGINX_CACHE" "$ORB_CACHE"

median() { sort -n | awk '{a[NR]=$1} END{if (NR==0) print "n/a"; else print a[int((NR+1)/2)]}'; }

# ab's percentile table is whole milliseconds, which at these speeds is 1 ms for everything; the
# mean per-request time on the summary lines has three decimals, so that is the latency number worth
# comparing, with P99 kept as the coarse one.
run_ab() { # run_ab LABEL EXTRA HOST -> writes $RUN/<LABEL>.ab, prints "<rps> <mean_ms> <p99> <failed>"
  local label=$1 extra=$2 out=$RUN/$1.ab
  # `-r` keeps a socket error from aborting the run; the failure count is reported instead.
  ab -n "$N" -c "$C" -r -q $extra "http://$3/" > "$out" 2>&1 || true
  local rps mean p99 failed
  rps=$(sed -n 's/^Requests per second:[[:space:]]*\([0-9.]*\).*/\1/p' "$out")
  mean=$(sed -n 's/^Time per request:[[:space:]]*\([0-9.]*\) \[ms\] (mean)$/\1/p' "$out")
  p99=$(awk '/^ *99%/{print $2; exit}' "$out")
  failed=$(sed -n 's/^Failed requests:[[:space:]]*\([0-9]*\).*/\1/p' "$out")
  printf '%s %s %s %s\n' "${rps:-0}" "${mean:-0}" "${p99:-0}" "${failed:-0}"
}

# Every process of one server counts: nginx's workers hold the responses, its master holds nothing.
rss_mib() { # rss_mib PID_PATTERN -> total RSS of every matching process, in MiB
  local pattern=$1 total=0
  for pid in $(pgrep -f "$pattern"); do
    local kb
    kb=$(sed -n 's/^VmRSS:[[:space:]]*\([0-9]*\) kB$/\1/p' "/proc/$pid/status" 2>/dev/null)
    total=$((total + ${kb:-0}))
  done
  awk -v k="$total" 'BEGIN{printf "%.1f", k/1024}'
}

threads() { # threads PID_PATTERN -> worker/thread count across matching processes
  local n=0
  for pid in $(pgrep -f "$1"); do
    n=$((n + $(ls "/proc/$pid/task" 2>/dev/null | wc -l)))
  done
  printf '%s' "$n"
}

printf 'box: %s, %s cores, %s\n' "$(uname -sr)" "$(nproc)" "$(sed -n 's/^model name[[:space:]]*:[[:space:]]*\(.*\)/\1/p' /proc/cpuinfo | head -1)"
printf 'load: ab -n %s -c %s, %s rounds per cell\n' "$N" "$C" "$ROUNDS"
printf 'servers: nginx %s, orbweb %s\n' "$(nginx -v 2>&1 | sed 's|.*/||')" "$($BIN check -c "$RUN/orbweb.yaml" 2>&1 | tail -1 | cut -c1-40)"
printf '\n| server | job | connections | RPS (median of %s) | mean ms/req | P99 ms | failed | RSS MiB | threads |\n' "$ROUNDS"
printf '| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n'

for job in static logged cache proxy; do
  for mode in fresh keepalive; do
    extra=""
    label_conns="one per request"
    if [ "$mode" = keepalive ]; then extra="-k"; label_conns="keepalive"; fi
    for server in nginx orbweb; do
      case "$server/$job" in
        nginx/static) host=$NGINX_STATIC; pat='nginx: (master|worker)';;
        nginx/proxy) host=$NGINX_PROXY; pat='nginx: (master|worker)';;
        nginx/logged) host=$NGINX_LOGGED; pat='nginx: (master|worker)';;
        nginx/cache) host=$NGINX_CACHE; pat='nginx: (master|worker)';;
        # Each orbweb cell names the config its process was started with: the two instances share a
        # binary, and a pattern that matched both would report one process's RSS for the other.
        orbweb/static) host=$ORB_STATIC; pat="$BIN run -c $RUN/orbweb.yaml";;
        orbweb/proxy) host=$ORB_PROXY; pat="$BIN run -c $RUN/orbweb.yaml";;
        orbweb/logged) host=$ORB_LOGGED; pat="$BIN run -c $RUN/orbweb-logged.yaml";;
        orbweb/cache) host=$ORB_CACHE; pat="$BIN run -c $RUN/orbweb.yaml";;
      esac
      rps_list=""
      last=""
      for _ in $(seq "$ROUNDS"); do
        last=$(run_ab "$job-$mode-$server" "$extra" "$host")
        rps_list="$rps_list ${last%% *}"
        sleep 1
      done
      med=$(printf '%s\n' $rps_list | median)
      mean=${last#* }; mean=${mean%% *}
      p99=${last#* }; p99=${p99#* }; p99=${p99%% *}
      failed=${last##* }
      printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' \
        "$server" "$job" "$label_conns" "$med" "$mean" "$p99" "$failed" \
        "$(rss_mib "$pat")" "$(threads "$pat")"
    done
  done
done

printf '\nraw ab output: %s/*.ab\n' "$RUN"
