#!/usr/bin/env bash
# Throughput and memory: orbweb against nginx, one Linux box, one load generator.
#
# Run it inside a Linux container that has nginx and ab installed (the same image the upgrade check
# uses):
#
#   docker run -d --name orbweb-linux --platform linux/arm64 -v "$PWD":/src:ro \
#     -e CARGO_TARGET_DIR=/target-linux rust:1-bookworm sleep infinity
#   # `cmake` is for the build, not the run: `libz-ng-sys` (behind the gzip path) builds zlib-ng with it.
#   docker exec orbweb-linux bash -c 'apt-get update -qq && apt-get install -y -qq nginx apache2-utils python3 cmake'
#   docker exec orbweb-linux bash -c 'cd /src && cargo build --locked --release'
#   docker exec orbweb-linux bash -c 'mkdir -p /work/tmp && cp /src/tmp/bench_linux.sh /work/tmp/ && \
#     cd /work && BIN=/target-linux/release/orbweb RUN=/work/bench ./tmp/bench_linux.sh'
#
# Both servers get the same jobs -- serve a 4 KiB file, the same file with the access log on, proxy
# to the same upstream plain and through a response cache, and (orbweb only) serve that same file
# again with `server.file_cache` on -- from the same nginx upstream process, so the difference being
# measured is the layer and nothing else. Both get `THREADS` threads/workers per port (8 by default,
# the budget this comparison runs at; export another number for another box) -- and "per port" is the
# part that has to be said out loud, because a cell loads one port at a time: nginx's workers are
# shared by its five server blocks, so the port under load is served by all `THREADS` of them, while
# orbweb's `server.threads` is the budget for *all* its listeners (`Config::worker_shares` splits it
# across them, floor one each). The main fixture therefore asks for `THREADS * 3` across its three
# listeners: `THREADS` each, so in the cell being measured the port answering has as many threads as
# nginx's answering port has workers. Setting the knob as a process total instead would leave a third
# of a port's worth of capacity against nginx, and a regression that is only the fixture.
#
# One cell this box cannot show is a CPU *quota* below the core count: the container above is
# uncapped, so `nproc` and the quota agree and the scheduler never throttles. To measure that shape,
# cap the container and give both servers the quota's worth of threads:
#
#   docker run -d --name owlinux2 --cpus 2 --platform linux/arm64 -v "$PWD":/src:ro \
#     -e CARGO_TARGET_DIR=/target-linux rust:1-bookworm sleep infinity
#
# and run it with `THREADS` at the quota (`THREADS=2 bash ./tmp/bench-8.sh`) rather than editing the
# fixture by hand (a `sed`ed copy of this script loses its +x, so run it with `bash`). The number in orbweb's
# fixture is the total across its three listeners, so a 2-CPU quota cannot be met by the main fixture
# at all -- 1/1/1 is already 3 threads on the floor of one each, which is over quota and a `check`
# warning. Measure the shape on the `logged` cell instead: it is one listener with one site, so
# `threads: 2` there is genuinely the quota, and `threads: 8` is the same box asking for four times
# what it is given. Measured that way (WORKLOG 6.56): 68 124 -> 53 306 RPS (-21.8%), fresh
# connections -32%, hey P99 58.7 -> 76.9 ms, container `nr_throttled` 0 -> +164, while nginx's two
# workers held 180k both times -- the drop is the thread count, not the box. Threads beyond the quota
# buy nothing and show up as a fat p99 (CFS throttling), which is the thing the header line below
# labels: it prints the budget the process is actually given, not `nproc`.
#
# Two of the rows exist because the first two hide something. The plain cells run with
# `access_log: false` on both servers, so a regression in the access-log path cannot be seen there;
# `logged` turns it on for both. And nothing in the plain cells touches the response cache at all, so
# `cache` proxies the same upstream through one -- an in-memory store against nginx's `proxy_cache`
# files, which is a comparison of layers rather than a like-for-like one, and is read as "what does
# the cache layer cost on a hit". `cachedisk` runs that same job with `server.cache.dir` set, so the
# hit is answered out of a file instead of out of memory: that row is orbweb against itself, and it
# says what the store that survives a restart costs per hit.
#
# `JOBS="cache cachedisk" ./tmp/bench_linux.sh` runs a subset, which is how one row gets measured
# without paying for the whole table.
#
# `access_log` is a server-wide key, not a listener one, so `logged` runs as a second orbweb process;
# the RSS and thread columns count each instance on its own `-c` argument, so the two never add up
# together.
#
# The numbers are only as good as the box: a container on a laptop, with the load generator inside
# it too. What they are good for is a regression you can see, and a baseline to put next to the
# claim in docs/11 that this thing is not slower than nginx.
#
# It also runs on a real box, which is the only way to answer "is it slower than nginx on a small
# machine"; the container answers "did this change regress anything". Two things bite there:
#
#   - nginx workers run as `www-data`, so the fixture tree has to be traversable. Under `/root`
#     (mode 700) nginx cannot serve the fixture, and the response check below aborts the run. Run it
#     under `/var/tmp` and `chmod -R a+rX` the tree. (`rsync tmp/` also stops on
#     `tmp/web/unreadable.txt`, a 000-mode permission fixture: `--exclude` it.)
#   - `apache2-utils` and `nginx` are required; `hey` is optional, and without it the percentile
#     columns say `n/a` (`apt-get install -y apache2-utils hey`).
#   - Run without root and nginx cannot reach its temp dirs: Debian builds nginx with the absolute
#     `--http-proxy-temp-path=/var/lib/nginx/proxy`, which is mode 700 `www-data`, so the cache cell
#     dies with `open() ... failed (13: Permission denied) while reading upstream` -- and `-p` does
#     not move a path that was baked in as absolute. The two that matter are therefore set in the
#     config below, and their directories are created up front because nginx only makes them lazily.
#
# On the deployment box, measuring the binary that is actually running, with real traffic still on
# the box (4 cores, ~7 minutes, load average peaks around the core count):
#
#   BIN=/usr/local/bin/orbweb RUN=/var/tmp/bench/run ./tmp/bench_linux.sh
#
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=${BIN:-target/release/orbweb}
RUN=${RUN:-tmp/bench}
ROUNDS=${ROUNDS:-3}
N=${N:-20000}
C=${C:-50}
# Threads for the port under load, on both servers: nginx gets it as `worker_processes`, orbweb gets
# it per listener (see the header).
THREADS=${THREADS:-8}
# Which cells to run, so one row can be measured without paying for the table.
JOBS=${JOBS:-static staticfc cachedisk logged cache proxy}
# The h2 cells are driven by `h2load` (ab and hey are both HTTP/1.1 generators) and need a
# certificate; the repo's throwaway one covers 127.0.0.1. `H2_THREADS` is h2load's own thread count.
CERT=${CERT:-conf/certs/example.crt}
KEY=${KEY:-conf/certs/example.key}
H2_THREADS=${H2_THREADS:-8}
RUN_H2=${RUN_H2:-1}
# The one-per-request cells cannot carry the big `-n`: at ~25k connections/s a 60 s TIME_WAIT means
# 200k requests want 1.5M ephemeral ports against a ~28k range, and `tcp_tw_reuse` is a root-only
# sysctl. So the fresh-connection cells stay at `FRESH_N` while keepalive and h2 take `N`.
FRESH_N=${FRESH_N:-20000}

NGINX_STATIC=127.0.0.1:18380
ORB_STATIC=127.0.0.1:18381
NGINX_PROXY=127.0.0.1:18382
ORB_PROXY=127.0.0.1:18383
NGINX_LOGGED=127.0.0.1:18384
ORB_LOGGED=127.0.0.1:18385
NGINX_CACHE=127.0.0.1:18386
ORB_CACHE=127.0.0.1:18387
ORB_STATIC_FC=127.0.0.1:18388
ORB_CACHE_DISK=127.0.0.1:18389
UPSTREAM=127.0.0.1:18390
NGINX_H2_STATIC=127.0.0.1:18392
ORB_H2_STATIC=127.0.0.1:18393
NGINX_H2_PROXY=127.0.0.1:18394
ORB_H2_PROXY=127.0.0.1:18395
BENCH_PATH=/bench.html
# What `check_response` and `wait_ready` ask for; the h2 block swaps them to https for its own ports.
SCHEME=http

if [ "$(uname -s)" != Linux ]; then
  printf 'bench_linux: run this in a Linux container, this is %s\n' "$(uname -s)"
  exit 2
fi
[ -x "$BIN" ] || { printf 'bench_linux: %s is not an executable (cargo build --release?)\n' "$BIN"; exit 2; }
command -v ab >/dev/null || { echo 'bench_linux: apache2-utils (ab) is missing'; exit 2; }
command -v nginx >/dev/null || { echo 'bench_linux: nginx is missing'; exit 2; }
# `hey` supplies the latency percentiles; `ab`'s table rounds them to whole milliseconds, which at
# these speeds is 1 ms for everything. Optional: the columns say `n/a` without it.
command -v hey >/dev/null || printf 'bench_linux: hey is missing (apt-get install -y hey); percentile columns will say n/a\n'
# The h2 cells need `h2load` (Debian/Ubuntu: `nghttp2-client`) and a key nginx and orbweb can both
# read. Without either, the h1 table still runs and the h2 section is skipped.
[ "$RUN_H2" = 1 ] && { command -v h2load >/dev/null && [ -r "$CERT" ] && [ -r "$KEY" ] || RUN_H2=0; }
[ "$RUN_H2" = 1 ] || printf 'bench_linux: h2 cells skipped (need h2load plus a readable CERT and KEY)\n'


rm -rf "$RUN"
mkdir -p "$RUN/www" "$RUN/proxy_temp" "$RUN/client_body_temp"
# Absolute, because nginx resolves a relative `-c` and a relative `root` against its own prefix,
# not against our working directory.
RUN=$(cd "$RUN" && pwd)
if [ "$RUN_H2" = 1 ]; then
  CERT=$(cd "$(dirname "$CERT")" && pwd)/$(basename "$CERT")
  KEY=$(cd "$(dirname "$KEY")" && pwd)/$(basename "$KEY")
fi
# A little over 4 KiB of text: one packet's worth of body, so the numbers are about request handling
# and not about copying a large file.
python3 -c "open('$RUN/www/bench.html','w').write('orbweb-vs-nginx\n' * 293)"

cat > "$RUN/nginx.conf" <<CONF
pid $RUN/nginx.pid;
worker_processes $THREADS;
error_log $RUN/nginx-error.log crit;
events { worker_connections 8192; }
http {
  access_log off;
  # Absolute in Debian's build, unwritable outside root: point them at the run directory.
  proxy_temp_path $RUN/proxy_temp;
  client_body_temp_path $RUN/client_body_temp;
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
      proxy_set_header X-Forwarded-For \$proxy_add_x_forwarded_for;
      proxy_set_header X-Forwarded-Proto \$scheme;
      proxy_set_header X-Forwarded-Host \$http_host;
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
      proxy_set_header X-Forwarded-For \$proxy_add_x_forwarded_for;
      proxy_set_header X-Forwarded-Proto \$scheme;
      proxy_set_header X-Forwarded-Host \$http_host;
      proxy_pass http://bench;
    }
  }
CONF

if [ "$RUN_H2" = 1 ]; then
cat >> "$RUN/nginx.conf" <<CONF
  # The two h2 ports: one answers the static fixture, the other proxies it. The http2 listen
  # parameter is the nginx 1.24 spelling (1.25.1 moved it to http2 on), and ALPN then offers
  # h2 with http/1.1 behind it, which is what the h1-over-TLS reference rows on these same ports use.
  server {
    listen $NGINX_H2_STATIC ssl http2;
    server_name bench-h2-static;
    ssl_certificate $CERT;
    ssl_certificate_key $KEY;
    root $RUN/www;
  }
  server {
    listen $NGINX_H2_PROXY ssl http2;
    server_name bench-h2-proxy;
    ssl_certificate $CERT;
    ssl_certificate_key $KEY;
    location / {
      proxy_http_version 1.1;
      proxy_set_header Connection "";
      proxy_pass http://bench;
    }
  }
CONF
fi
printf '}\n' >> "$RUN/nginx.conf"

cat > "$RUN/orbweb.yaml" <<YAML
server:
  # Total across the three listeners below: $THREADS each, so the port a cell actually loads has the
  # same $THREADS threads nginx's $THREADS workers give its port. See the header: this is the whole
  # comparison.
  threads: $((THREADS * 3))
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

# `static-fc` is the same static job with `server.file_cache` on: the small hot file is served out of
# the byte cache instead of `open`+`fstat`+`read` (TODO 6.18). It cannot share the process with the
# plain `static` cell either -- the key is server-wide -- and it has no nginx counterpart, because
# the point of the row is orbweb against itself, not orbweb against nginx.
cat > "$RUN/orbweb-static-fc.yaml" <<YAML
server:
  threads: $THREADS
  pid_file: $RUN/orbweb-static-fc.pid
  upgrade_sock: $RUN/orbweb-static-fc.sock
  access_log:
    enabled: false
  file_cache: 8m
listen:
  - id: static
    addr: $ORB_STATIC_FC
sites:
  - name: static
    default_site: true
    listen: [static]
    locations:
      - path: /
        root: $RUN/www
        index: [bench.html]
YAML

# `cachedisk` is the cached job with `server.cache.dir` set: the same hit answered out of a file
# instead of out of memory (TODO 6.24). Same budget, same upstream, same object; it cannot share the
# process with the `cache` row because the store medium is chosen once at start-up, and it has no
# nginx counterpart. Its process carries one site where the `cache` row's carries three, so the RSS
# and thread columns of these two rows are not comparable -- the RPS column is.
cat > "$RUN/orbweb-cache-disk.yaml" <<YAML
server:
  threads: $THREADS
  pid_file: $RUN/orbweb-cache-disk.pid
  upgrade_sock: $RUN/orbweb-cache-disk.sock
  access_log:
    enabled: false
  cache:
    max_bytes: 8m
    max_object_size: 1m
    dir: $RUN/cache-disk
listen:
  - id: cachedisk
    addr: $ORB_CACHE_DISK
sites:
  - name: cachedisk
    default_site: true
    listen: [cachedisk]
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
  threads: $THREADS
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

# The h2 cells get their own process for the same reason `logged` does: `listen[].tls` is one
# certificate pair per address and the two h2 listeners are the only TLS in the fixture. Two
# listeners, so the budget is THREADS * 2 to keep THREADS on the port under load.
cat > "$RUN/orbweb-h2.yaml" <<YAML
server:
  threads: $((THREADS * 2))
  pid_file: $RUN/orbweb-h2.pid
  upgrade_sock: $RUN/orbweb-h2.sock
  access_log:
    enabled: false
listen:
  - id: h2-static
    addr: $ORB_H2_STATIC
    tls:
      cert: $CERT
      key: $KEY
      h2: true
  - id: h2-proxy
    addr: $ORB_H2_PROXY
    tls:
      cert: $CERT
      key: $KEY
      h2: true
sites:
  - name: h2-static
    default_site: true
    listen: [h2-static]
    locations:
      - path: /
        root: $RUN/www
        index: [bench.html]
  - name: h2-proxy
    default_site: true
    listen: [h2-proxy]
    locations:
      - path: /
        upstream: up
upstreams:
  up:
    servers: ["$UPSTREAM"]
YAML

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${ORB_LOG:-}" ] && kill "$ORB_LOG" 2>/dev/null
  [ -n "${ORB_FC:-}" ] && kill "$ORB_FC" 2>/dev/null
  [ -n "${ORB_DISK:-}" ] && kill "$ORB_DISK" 2>/dev/null
  [ -n "${ORB_H2P:-}" ] && kill "$ORB_H2P" 2>/dev/null
  [ -n "${NGX:-}" ] && nginx -p "$RUN" -c "$RUN/nginx.conf" -s quit 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

# Every endpoint, including the upstream and caches, must return the actual fixture for the same
# path the load generators request. Capture the body in a file so cmp checks all bytes, including
# trailing newlines, and check curl's exit status separately from the HTTP status.
check_response() {
  local host=$1 status
  # `SCHEME` and `TLS` are what the h2 ports need: the same fixture check over TLS, no CA to trust.
  if ! status=$(curl -sS -m 2 ${TLS:+-k} -o "$RUN/response-body" -w '%{http_code}' "$SCHEME://$host$BENCH_PATH"); then
    printf 'bench_linux: request to %s%s failed\n' "$host" "$BENCH_PATH" >&2
    return 1
  fi
  if [ "$status" != 200 ]; then
    printf 'bench_linux: %s%s returned HTTP %s, expected 200\n' "$host" "$BENCH_PATH" "$status" >&2
    return 1
  fi
  if ! cmp -s "$RUN/www/bench.html" "$RUN/response-body"; then
    printf 'bench_linux: %s%s body differs from the fixture\n' "$host" "$BENCH_PATH" >&2
    return 1
  fi
}

wait_ready() {
  local host=$1 attempt
  for attempt in $(seq 40); do
    check_response "$host" 2>/dev/null && return 0
    sleep 0.25
  done
  check_response "$host" || exit 2
}

ulimit -n 65536 2>/dev/null || true
nginx -p "$RUN" -c "$RUN/nginx.conf" & NGX=$!
wait_ready "$UPSTREAM"
"$BIN" run -c "$RUN/orbweb.yaml" > "$RUN/orbweb.log" 2>&1 & ORB=$!
"$BIN" run -c "$RUN/orbweb-logged.yaml" > "$RUN/orbweb-logged.log" 2>&1 & ORB_LOG=$!
"$BIN" run -c "$RUN/orbweb-static-fc.yaml" > "$RUN/orbweb-static-fc.log" 2>&1 & ORB_FC=$!
"$BIN" run -c "$RUN/orbweb-cache-disk.yaml" > "$RUN/orbweb-cache-disk.log" 2>&1 & ORB_DISK=$!
if [ "$RUN_H2" = 1 ]; then
  # Its own `if`, because `A && B &` backgrounds a subshell and then `$!` is the subshell, which is
  # not the process `cleanup` has to stop.
  "$BIN" run -c "$RUN/orbweb-h2.yaml" > "$RUN/orbweb-h2.log" 2>&1 & ORB_H2P=$!
fi

# Validate each comparison endpoint against the fixture, also warming the caches for the measured path.
for host in "$NGINX_STATIC" "$ORB_STATIC" "$NGINX_PROXY" "$ORB_PROXY" \
            "$NGINX_LOGGED" "$ORB_LOGGED" "$NGINX_CACHE" "$ORB_CACHE" \
            "$ORB_STATIC_FC" "$ORB_CACHE_DISK"; do
  wait_ready "$host"
done
# Check the responses again after warming, including the disk-backed cache.
for host in "$NGINX_CACHE" "$ORB_CACHE" "$ORB_CACHE_DISK"; do
  check_response "$host" || exit 2
done

median() { sort -n | awk '{a[NR]=$1} END{if (NR==0) print "n/a"; else print a[int((NR+1)/2)]}'; }
# `h2load` 1.59 reports throughput on the `finished in …, N req/s, …` line and request time as a
# min/max/mean/sd table with no percentile block (that was the pre-1.30 layout), so the h2 columns
# are min/mean/max and the percentiles of this section simply do not exist -- `hey` cannot fill
# them either, because hey is an HTTP/1.1 generator like ab.
run_h2() { # run_h2 LABEL EXTRA URL -> "<rps> <min_ms> <mean_ms> <max_ms> <failed>"
  local label=$1 extra=$2 out=$RUN/$1.h2load
  # No verification flag: `h2load` has none (`-k` is nghttp's, not h2load's, and h2load rejects it
  # as an invalid option) because it does not verify the peer at all -- which is what lets the
  # repo's self-signed fixture certificate stand in for a real one here.
  h2load -n "$N" -c "$C" -t "$H2_THREADS" $extra "$3" > "$out" 2>&1 || true
  awk 'function ms(v, u) { u = v; gsub(/[0-9.]/, "", u); v += 0
                          if (u == "ns") return v / 1000000
                          if (u == "us") return v / 1000
                          if (u == "s") return v * 1000
                          return v }   # already ms
       /^finished in/ { n = split($0, parts, ", ")
                        for (i = 1; i <= n; i++) if (parts[i] ~ /req\/s/) { sub(/ req\/s.*/, "", parts[i]); rps = parts[i] } }
       /^requests:/ { if (match($0, /[0-9]+ failed/)) failed = substr($0, RSTART, RLENGTH - 7) + 0 }
       /^time for request:/ { mn = ms($4); mx = ms($5); mean = ms($6) }
       END { printf "%.2f %.3f %.3f %.3f %s\n", (rps ? rps : 0), mn, mean, mx, (failed ? failed : 0) }' "$out"
}

# What a TLS port actually negotiated: `2` for h2, `1.1` for HTTP/1.1 over the same socket. Checked
# before the run so a server that silently answers h1 cannot be read as an h2 number.
alpn_of() { curl -sk -o /dev/null -w '%{http_version}' --http2 "https://$1$BENCH_PATH" 2>/dev/null; }
# The four h2 ports: the same fixture check over TLS, then the ALPN assertion, so a port that
# answers HTTP/1.1 despite the configuration cannot be read as an h2 number further down.
if [ "$RUN_H2" = 1 ]; then
  TLS=1 SCHEME=https
  for host in "$NGINX_H2_STATIC" "$ORB_H2_STATIC" "$NGINX_H2_PROXY" "$ORB_H2_PROXY"; do
    wait_ready "$host"
    version=$(alpn_of "$host")
    [ "$version" = 2 ] || { printf 'bench_linux: https://%s negotiated HTTP/%s, not h2\n' "$host" "$version" >&2; exit 2; }
    printf 'bench_linux: https://%s negotiated h2\n' "$host" >&2
  done
  TLS= SCHEME=http
fi

# ab's percentile table is whole milliseconds, which at these speeds is 1 ms for everything; the
# mean per-request time on the summary lines has three decimals, so that is the latency number worth
# comparing, with P99 kept as the coarse one.
run_ab() { # run_ab LABEL EXTRA HOST -> writes $RUN/<LABEL>.ab, prints "<rps> <mean_ms> <p99> <failed>"
  local label=$1 extra=$2 out=$RUN/$1.ab
  # `-r` keeps a socket error from aborting the run; the failure count is reported instead.
  ab -n "$AB_N" -c "$C" -r -q $extra "http://$3$BENCH_PATH" > "$out" 2>&1 || true
  local rps mean p99 failed
  rps=$(sed -n 's/^Requests per second:[[:space:]]*\([0-9.]*\).*/\1/p' "$out")
  mean=$(sed -n 's/^Time per request:[[:space:]]*\([0-9.]*\) \[ms\] (mean)$/\1/p' "$out")
  p99=$(awk '/^ *99%/{print $2; exit}' "$out")
  failed=$(sed -n 's/^Failed requests:[[:space:]]*\([0-9]*\).*/\1/p' "$out")
  printf '%s %s %s %s\n' "${rps:-0}" "${mean:-0}" "${p99:-0}" "${failed:-0}"
}

# `hey -z` runs on a wall-clock window instead of a request count, so the number of requests it
# makes varies; only the latency distribution is taken from it, and the RPS column stays ab's.
run_hey() { # run_hey LABEL MODE HOST -> writes $RUN/<LABEL>.hey, prints "<p50> <p95> <p99>" in ms
  local label=$1 mode=$2 extra=""
  # hey reuses connections unless told not to, which is the opposite way round from ab's `-k`.
  [ "$mode" = fresh ] && extra="-disable-keepalive"
  command -v hey >/dev/null || { printf 'n/a n/a n/a\n'; return; }
  hey -z "${HEY_SECONDS:-3}s" -c "$C" $extra "http://$3$BENCH_PATH" > "$RUN/$label.hey" 2>&1 || true
  # hey prints `  50% in 0.0004 secs`; the seconds become milliseconds here. The number is picked by
  # shape rather than by column, because that line's layout is the one thing about hey's output that
  # has moved between versions.
  awk '/Latency distribution/{want=1; next} want && /^ *[0-9]+%/ {
         pct = $1; gsub(/%/, "", pct); s = ""
         for (i = 2; i <= NF && s == ""; i++) if ($i ~ /^[0-9]+(\.[0-9]+)?$/) s = $i
         if (pct == 50) p50 = s; if (pct == 95) p95 = s; if (pct == 99) p99 = s
       } END { printf "%s %s %s\n", (p50 ? p50 * 1000 : "n/a"), (p95 ? p95 * 1000 : "n/a"), (p99 ? p99 * 1000 : "n/a") }' \
    "$RUN/$label.hey"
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

cpu_budget() { # effective CPUs: the smaller of the affinity mask and the cgroup CPU quota
  local cores quota period v1
  cores=$(nproc)
  if [ -r /sys/fs/cgroup/cpu.max ] && read -r quota period < /sys/fs/cgroup/cpu.max && [ "$quota" != max ]; then
    # ceil(quota / period), the number of CPUs the quota is worth
    printf '%s' "$(( (quota + period - 1) / period ))"
    return
  fi
  # cgroup v1: -1 means unlimited
  v1=$(cat /sys/fs/cgroup/cpu/cpu.cfs_quota_us 2>/dev/null || echo -1)
  if [ "$v1" -gt 0 ] 2>/dev/null; then
    period=$(cat /sys/fs/cgroup/cpu/cpu.cfs_period_us 2>/dev/null || echo 100000)
    printf '%s' "$(( (v1 + period - 1) / period ))"
    return
  fi
  printf '%s' "$cores"
}

printf 'box: %s, %s cores, CPU budget %s, %s\n' "$(uname -sr)" "$(nproc)" "$(cpu_budget)" "$(sed -n 's/^model name[[:space:]]*:[[:space:]]*\(.*\)/\1/p' /proc/cpuinfo | head -1)"
printf 'load: ab -n %s -c %s (one-per-request cells capped at %s), %s rounds per cell, %s threads per port\n' \
  "$N" "$C" "$FRESH_N" "$ROUNDS" "$THREADS"
# stderr stays out of this: a `check` warning (an over-quota thread count is one) would otherwise
# land in the header line where the "configuration is valid" tail was meant to be.
printf 'servers: nginx %s, orbweb %s\n' "$(nginx -v 2>&1 | sed 's|.*/||')" "$($BIN check -c "$RUN/orbweb.yaml" 2>/dev/null | tail -1 | cut -c1-40)"
printf '\n| server | job | connections | RPS (median of %s) | mean ms/req | P99 ms | failed | hey P50/P95/P99 ms | RSS MiB | threads |\n' "$ROUNDS"
printf '| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n'

for job in $JOBS; do
  for mode in fresh keepalive; do
    extra=""
    label_conns="one per request"
    AB_N=$FRESH_N
    if [ "$mode" = keepalive ]; then extra="-k"; label_conns="keepalive"; AB_N=$N; fi
    for server in nginx orbweb; do
      # These rows have no nginx side: each is the same server with one key on and off.
      case "$job" in staticfc | cachedisk) [ "$server" = nginx ] && continue ;; esac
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
        orbweb/staticfc) host=$ORB_STATIC_FC; pat="$BIN run -c $RUN/orbweb-static-fc.yaml";;
        orbweb/cachedisk) host=$ORB_CACHE_DISK; pat="$BIN run -c $RUN/orbweb-cache-disk.yaml";;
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
      hey_p=$(run_hey "$job-$mode-$server" "$mode" "$host")
      printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' \
        "$server" "$job" "$label_conns" "$med" "$mean" "$p99" "$failed" "$hey_p" \
        "$(rss_mib "$pat")" "$(threads "$pat")"
    done
  done
done

if [ "$RUN_H2" = 1 ]; then
  printf '\n## h2 (`h2load -n %s -c %s -t %s`, median of %s rounds)\n\n' "$N" "$C" "$H2_THREADS" "$ROUNDS"
  printf 'The h1 rows are the same generator (`h2load --h1`) against the same four TLS ports, so\n'
  printf 'the h2-vs-h1 delta has no load generator inside it; it is not the ab number from the table\n'
  printf 'above. nginx answers h2 with `http2_max_concurrent_streams` 128, orbweb with pingora and\n'
  printf 'the h2 crate default of 100 -- a layer difference, not a fixture one.\n\n'
  printf '| server | job | protocol | RPS (median of %s) | min ms | mean ms | max ms | failed | RSS MiB | threads |\n' "$ROUNDS"
  printf '| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n'
  for job in static proxy; do
    for proto in h2 h1; do
      # `--h1`, not `--http1`: that is what h2load 1.59 calls it (`--http1` is rejected as an
      # unrecognized option, and an unusable invocation reads as a zero-throughput row).
      extra=""; [ "$proto" = h1 ] && extra="--h1"
      for server in nginx orbweb; do
        case "$server/$job" in
          nginx/static) host=$NGINX_H2_STATIC; pat='nginx: (master|worker)';;
          nginx/proxy)  host=$NGINX_H2_PROXY;  pat='nginx: (master|worker)';;
          orbweb/static) host=$ORB_H2_STATIC; pat="$BIN run -c $RUN/orbweb-h2.yaml";;
          orbweb/proxy)  host=$ORB_H2_PROXY;  pat="$BIN run -c $RUN/orbweb-h2.yaml";;
        esac
        rps_list=""; last=""
        for _ in $(seq "$ROUNDS"); do
          last=$(run_h2 "$job-$proto-$server" "$extra" "https://$host$BENCH_PATH")
          rps_list="$rps_list ${last%% *}"
          sleep 1
        done
        med=$(printf '%s\n' $rps_list | median)
        # The first field of `$last` is the per-round RPS, which the median column already carries.
        read -r _ mn mean mx failed <<< "$last"
        printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' \
          "$server" "$job" "$proto" "$med" "$mn" "$mean" "$mx" "$failed" \
          "$(rss_mib "$pat")" "$(threads "$pat")"
      done
    done
  done
fi

printf '\nraw ab output: %s/*.ab, raw h2load output: %s/*.h2load\n' "$RUN" "$RUN"
