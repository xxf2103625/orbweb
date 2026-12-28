#!/usr/bin/env bash
# Where the reverse-proxy path actually spends its time, orbweb against nginx.
#
# Compare the reverse-proxy paths with the same upstream, URL and worker count per listener.
# The measurements below cover the *same* 2000 requests, plus one strace pass for the syscall mix:
#
#   1. RPS for both, fresh connections and keepalive, so the gap is measured on this box today.
#   2. CPU seconds and context switches, read out of /proc around one run. The nginx process also
#      serves the upstream, so these numbers include backend work and are not proxy-only CPU costs.
#   3. strace -c for the syscall counts per 2000 requests (counts only -- ptrace perturbs the
#      timings it prints).
#
# Run inside the Linux container:
#   docker exec orbweb-linux bash -c 'mkdir -p /work/tmp && cp /src/tmp/proxy_profile.sh /work/tmp/ && \
#     cd /work && BIN=/target-linux/release/orbweb ./tmp/proxy_profile.sh'
set -u
BIN=${BIN:-target/release/orbweb}
RUN=${RUN:-tmp/prof}
N=${N:-2000}
C=${C:-50}
AB_N=${AB_N:-20000}
# nginx defaults to 2 workers; ORB_THREADS is the thread count per orbweb listener. With two
# orbweb listeners, server.threads is twice that count. Raising both per-port counts together
# shows which server gets more out of a worker as you add them.
ORB_THREADS=${ORB_THREADS:-2}
NGINX_WORKERS=${NGINX_WORKERS:-2}
UPSTREAM=127.0.0.1:18490
NGINX_PROXY=127.0.0.1:18492
ORB_PROXY=127.0.0.1:18493
# The same orbweb site with `proxy_headers: false` isolates the cost of its forwarding headers.
# nginx's proxy below sets the same three headers as the default orbweb site.
ORB_NOHDR=127.0.0.1:18494

[ "$(uname -s)" = Linux ] || { echo 'proxy_profile: Linux container only'; exit 2; }
[ -x "$BIN" ] || { echo "proxy_profile: $BIN missing (cargo build --release?)"; exit 2; }
command -v strace >/dev/null || { echo 'proxy_profile: strace missing'; exit 2; }

rm -rf "$RUN"; mkdir -p "$RUN/www"
RUN=$(cd "$RUN" && pwd)
python3 -c "open('$RUN/www/bench.html','w').write('orbweb-vs-nginx\n' * 293)"

cat > "$RUN/nginx.conf" <<CONF
pid $RUN/nginx.pid;
worker_processes $NGINX_WORKERS;
# Workers normally drop to www-data, and a container without CAP_SYS_PTRACE cannot attach to a
# process owned by another user -- strace would see the master and nothing else, which is exactly
# the half of nginx that does the work.
user root;
error_log $RUN/nginx-error.log crit;
events { worker_connections 8192; }
http {
  access_log off;
  sendfile on;
  tcp_nopush on;
  upstream backend {
    server $UPSTREAM;
    keepalive 64;
    keepalive_requests 1000;
  }
  server {
    listen $UPSTREAM;
    root $RUN/www;
  }
  server {
    listen $NGINX_PROXY;
    location / {
      proxy_http_version 1.1;
      proxy_set_header Connection "";
      proxy_set_header X-Forwarded-For \$proxy_add_x_forwarded_for;
      proxy_set_header X-Forwarded-Proto \$scheme;
      proxy_set_header X-Forwarded-Host \$http_host;
      proxy_pass http://backend;
    }
  }
}
CONF

cat > "$RUN/orbweb.yaml" <<YAML
server:
  threads: $((ORB_THREADS * 2))
  pid_file: $RUN/orbweb.pid
  upgrade_sock: $RUN/orbweb.sock
  access_log:
    enabled: false
listen:
  - id: proxy
    addr: $ORB_PROXY
  - id: nohdr
    addr: $ORB_NOHDR
sites:
  - name: proxy
    default_site: true
    listen: [proxy]
    locations:
      - path: /
        upstream: up
  - name: nohdr
    default_site: true
    listen: [nohdr]
    locations:
      - path: /
        upstream: up
        proxy_headers: false
upstreams:
  up:
    servers: ["$UPSTREAM"]
YAML

# pingora runs a master plus a worker per `threads:`, and the workers outlive the pid the shell
# launched: killing only that one leaves every earlier run's memory resident, and the next run's
# RSS is then the sum of all of them. Kill by pattern, and say so when something had to be killed.
stop_all() {
  local pat
  for pat in "$BIN run" 'nginx: (master|worker)'; do
    pgrep -f "$pat" >/dev/null || continue
    pkill -f "$pat" 2>/dev/null
    sleep 0.5
    pkill -9 -f "$pat" 2>/dev/null
  done
}
cleanup() {
  [ -n "${NGX:-}" ] && nginx -c "$RUN/nginx.conf" -s quit 2>/dev/null
  stop_all
  wait 2>/dev/null
}
trap cleanup EXIT

# A leftover server from an earlier run answers the readiness probe instantly, so the fixture can
# look healthy while the numbers describe a different process. Refuse to measure that.
if pgrep -f "$BIN run|nginx: master" >/dev/null; then
  echo 'proxy_profile: leftover servers, stopping them first:'
  pgrep -af "$BIN run|nginx: master"
  stop_all
fi

ulimit -n 65536 2>/dev/null || true
nginx -c "$RUN/nginx.conf" & NGX=$!
for _ in $(seq 40); do curl -sS -m 2 -o /dev/null "http://$UPSTREAM/bench.html" 2>/dev/null && break; sleep 0.25; done
"$BIN" run -c "$RUN/orbweb.yaml" > "$RUN/orbweb.log" 2>&1 & ORB=$!
for _ in $(seq 40); do curl -sS -m 2 -o /dev/null "http://$ORB_PROXY/bench.html" 2>/dev/null && break; sleep 0.25; done

verify_response() { # verify_response URL
  local url=$1 status
  if ! status=$(curl -sS -m 2 -o "$RUN/.response" -w '%{http_code}' "$url"); then
    printf 'proxy_profile: curl failed for %s\n' "$url" >&2
    return 1
  fi
  if [ "$status" != 200 ]; then
    printf 'proxy_profile: %s returned HTTP %s, expected 200\n' "$url" "$status" >&2
    return 1
  fi
  if ! cmp -s "$RUN/www/bench.html" "$RUN/.response"; then
    printf 'proxy_profile: response body differs from bench.html for %s\n' "$url" >&2
    return 1
  fi
}
for host in "$UPSTREAM" "$NGINX_PROXY" "$ORB_PROXY" "$ORB_NOHDR"; do
  ready=0
  for _ in $(seq 40); do
    if verify_response "http://$host/bench.html" 2>/dev/null; then
      ready=1
      break
    fi
    sleep 0.25
  done
  if [ "$ready" -eq 0 ]; then
    verify_response "http://$host/bench.html"
    exit 1
  fi
done

rps() { # rps URL EXTRA -> requests per second
  ab -n "$AB_N" -c "$C" -r -q $extra "$1" 2>/dev/null | sed -n 's/^Requests per second:[[:space:]]*\([0-9.]*\).*/\1/p'
}
# One run of ab on a laptop container moves 15% between runs, which is more than the difference
# being argued about: three runs, and the middle one is the number.
rps3() { # rps3 URL EXTRA -> median requests per second
  local host=$1 extra=${2:-}
  rps "$host" "$extra" > "$RUN/.rps3"
  rps "$host" "$extra" >> "$RUN/.rps3"
  rps "$host" "$extra" >> "$RUN/.rps3"
  sort -n "$RUN/.rps3" | sed -n 2p
}
# Every process of a server counts: nginx splits accept() from the workers.
pids() { pgrep -f "$1" | tr '\n' ' '; }
# utime+stime in clock ticks across every process of a server. The comm field is in parentheses and
# can contain spaces ("nginx: worker process"), so everything before the last `)` is dropped first:
# after it, utime is field 12 and stime 13.
cpu_ticks() {
  local total=0
  for pid in $(pids "$1"); do
    [ -r "/proc/$pid/stat" ] || continue
    local ticks
    ticks=$(sed 's/^.*) //' "/proc/$pid/stat" | awk '{print $12 + $13}')
    total=$((total + ${ticks:-0}))
  done
  printf '%s' "$total"
}
# Context switches and run/runqueue time have to be summed over every *thread*: a
# multithreaded process reports only its main thread in /proc/PID/status, which for pingora (one
# event loop per worker thread) would read as zero. nginx is single-threaded per worker, so its
# numbers were already complete -- comparing the two without this is how you conclude the wrong
# process is idle.
threads_of() { for pid in $(pids "$1"); do printf '%s\n' "/proc/$pid/task/"*; done; }
ctxt() { # ctxt PATTERN FIELD  (/proc/PID/task/*/status spells these lowercase)
  local total=0 f v
  for f in $(threads_of "$1"); do
    v=$(sed -n "s/^$(tr 'A-Z' 'a-z' <<<"$3")_ctxt_switches:[[:space:]]*\([0-9]*\)$/\1/p" "$f/status" 2>/dev/null)
    total=$((total + ${v:-0}))
  done
  printf '%s' "$total"
}
# /proc/PID/task/*/schedstat: nanoseconds run on a cpu, nanoseconds waiting for one, times sliced.
schedstat_ns() { # schedstat_ns PATTERN RUN|WAIT
  local total=0 f v
  for f in $(threads_of "$1"); do
    [ -r "$f/schedstat" ] || continue
    v=$(awk -v n="$([ "$2" = RUN ] && echo 1 || echo 2)" '{print $n}' "$f/schedstat" 2>/dev/null)
    total=$((total + ${v:-0}))
  done
  printf '%s' "$total"
}
rss_mib() {
  local total=0
  for pid in $(pids "$1"); do
    local kb
    kb=$(sed -n 's/^VmRSS:[[:space:]]*\([0-9]*\) kB$/\1/p' "/proc/$pid/status" 2>/dev/null)
    total=$((total + ${kb:-0}))
  done
  awk -v k="$total" 'BEGIN{printf "%.1f", k/1024}'
}
fds() {
  local n=0
  for pid in $(pids "$1"); do n=$((n + $(ls "/proc/$pid/fd" 2>/dev/null | wc -l))); done
  printf '%s' "$n"
}
# smaps_rollup splits the resident set into what the process mmapped itself and what the kernel
# holds for it, which is where a multithreaded runtime with a caching allocator differs from a
# process-per-worker one that frees back to its pool.
smaps() { # smaps LABEL PATTERN
  local label=$1 pat=$2 row
  row=$(for pid in $(pids "$pat"); do awk '/^Rss:/{r+=$2} /^Anonymous:/{a+=$2} END{print r" "a}' "/proc/$pid/smaps_rollup" 2>/dev/null; done)
  printf '| %s | %s |\n' "$label" "$(awk -v t="$(threads_of "$pat" | wc -l)" '{r+=$1;a+=$2} END{printf "%.1f | %.1f | %s", r/1024, a/1024, t}' <<<"$row")"
}
footprint() { # footprint WHEN  -- one table, both servers, at a named moment
  printf '\nResident memory at %s, /proc/PID/smaps_rollup (MiB):\n\n' "$1"
  printf '| server | Rss | Anonymous | threads |\n| --- | --- | --- | --- |\n'
  smaps nginx 'nginx: (master|worker)'
  smaps orbweb "$BIN run"
}
HZ=$(getconf CLK_TCK)

printf 'box: %s, %s cores\n' "$(uname -sr)" "$(nproc)"
printf 'load: ab -n %s -c %s (throughput, median of 3 runs), %s requests per profiled run\n' "$AB_N" "$C" "$N"
printf 'workers: nginx %s, orbweb %s threads per listener (%s total across 2 listeners)\n\n' "$NGINX_WORKERS" "$ORB_THREADS" "$((ORB_THREADS * 2))"

# Before the load runs: what the two servers cost to exist. An allocator that caches freed pages
# looks enormous measured under load and ordinary measured here, so both numbers are needed.
footprint 'startup, before the load runs'

printf '| server | job | mode | RPS | RSS MiB | fds |\n'
printf '| --- | --- | --- | --- | --- | --- |\n'
for mode in "" "-k"; do
  label=$([ -z "$mode" ] && echo "one connection per request" || echo "keepalive")
  extra=$mode
  n=$(rps3 "http://$NGINX_PROXY/bench.html" "$extra")
  o=$(rps3 "http://$ORB_PROXY/bench.html" "$extra")
  h=$(rps3 "http://$ORB_NOHDR/bench.html" "$extra")
  printf '| nginx | proxy | %s | %s | %s | %s |\n' "$label" "$n" "$(rss_mib 'nginx: (master|worker)')" "$(fds 'nginx: (master|worker)')"
  printf '| orbweb | proxy (X-Forwarded-* on) | %s | %s | %s | %s |\n' "$label" "$o" "$(rss_mib "$BIN run")" "$(fds "$BIN run")"
  printf '| orbweb | proxy (proxy_headers: false) | %s | %s | %s | %s |\n' "$label" "$h" "$(rss_mib "$BIN run")" "$(fds "$BIN run")"
done

# ---- what one run of N requests costs, per server --------------------------------------------
printf '\nPer %s requests (keepalive), read out of /proc around the run:\n\n' "$N"
# `CPU ms` from /proc is 10 ms ticks; the schedstat pair is nanoseconds and separates "on a cpu"
# from "waiting for one", which is the difference between doing more work and being scheduled worse.
printf '| server | CPU ms (ticks) | on-cpu ms | runqueue ms | voluntary ctx | involuntary ctx |\n'
printf '| --- | --- | --- | --- | --- | --- |\n'
profile() { # profile LABEL PATTERN URL
  local label=$1 pat=$2 host=$3
  local c0 v0 i0 c1 v1 i1 r0 w0 r1 w1
  c0=$(cpu_ticks "$pat"); v0=$(ctxt "$pat" x VOLUNTARY); i0=$(ctxt "$pat" x NONVOLUNTARY)
  r0=$(schedstat_ns "$pat" RUN); w0=$(schedstat_ns "$pat" WAIT)
  ab -n "$N" -c "$C" -r -q -k "$host" >/dev/null 2>&1
  c1=$(cpu_ticks "$pat"); v1=$(ctxt "$pat" x VOLUNTARY); i1=$(ctxt "$pat" x NONVOLUNTARY)
  r1=$(schedstat_ns "$pat" RUN); w1=$(schedstat_ns "$pat" WAIT)
  printf '| %s | %s | %s | %s | %s | %s |\n' "$label" \
    "$(awk -v d=$((c1 - c0)) -v hz="$HZ" 'BEGIN{printf "%.0f", d*1000/hz}')" \
    "$(awk -v d=$((r1 - r0)) 'BEGIN{printf "%.0f", d/1e6}')" \
    "$(awk -v d=$((w1 - w0)) 'BEGIN{printf "%.0f", d/1e6}')" \
    "$((v1 - v0))" "$((i1 - i0))"
}
profile nginx 'nginx: (master|worker)' "http://$NGINX_PROXY/bench.html"
profile orbweb "$BIN run" "http://$ORB_PROXY/bench.html"
profile 'orbweb (no X-F)' "$BIN run" "http://$ORB_NOHDR/bench.html"

footprint 'the last profiled run'

# An allocator that returns memory has to hand it back at some point: two seconds of quiet is
# enough for mimalloc's purge delay (10 ms) and nginx's pool cleanup to show what they keep.
sleep 2
footprint 'idle again, 2 s after the last request'

# ---- latency, with a tool that can measure it --------------------------------------------------
# `ab`'s percentile table has 1 ms resolution, which is below the numbers being compared; wrk
# reports them properly. Keepalive only: wrk holds its connections open (there is no knob for
# one connection per request), so the fresh-connection column stays with `ab` above.
if command -v wrk >/dev/null; then
  wrk_run() { # wrk_run LABEL URL
    local out
    out=$(wrk -t4 -c "$C" -d "${WRK_SECONDS:-5s}" --latency "$2" 2>/dev/null)
    printf '| %s | %s | %s | %s | %s |\n' "$1" \
      "$(sed -n 's/^Requests\/sec:[[:space:]]*\([0-9.]*\).*/\1/p' <<<"$out")" \
      "$(sed -n 's/^ *50%[[:space:]]*\(.*\)$/\1/p' <<<"$out")" \
      "$(sed -n 's/^ *99%[[:space:]]*\(.*\)$/\1/p' <<<"$out")" \
      "$(sed -n 's/^Non-2xx or 3xx responses:[[:space:]]*\([0-9]*\).*/\1/p' <<<"$out")"
  }
  printf '\nLatency under keepalive (wrk -t4 -c %s -d %s):\n\n' "$C" "${WRK_SECONDS:-5s}"
  printf '| server | RPS | P50 | P99 | non-2xx |\n| --- | --- | --- | --- | --- |\n'
  wrk_run 'nginx | proxy' "http://$NGINX_PROXY/bench.html"
  wrk_run 'orbweb | proxy (X-Forwarded-* on)' "http://$ORB_PROXY/bench.html"
  wrk_run 'orbweb | proxy (proxy_headers: false)' "http://$ORB_NOHDR/bench.html"
fi

# ---- syscall mix ------------------------------------------------------------------------------
# strace makes the run slower, never shorter: read the counts, not the timings.
strace_run() { # strace_run LABEL PATTERN URL [AB_EXTRA]
  local label=$1 pat=$2 host=$3 out="$RUN/$1.strace" extra=${4:-}
  local pids
  pids=$(pgrep -f "$pat" | sed 's/^/-p /' | tr '\n' ' ')
  # shellcheck disable=SC2086
  strace -f -c $pids -o "$out" 2> "$RUN/$1.strace.err" &
  local sp=$!
  sleep 0.3
  # shellcheck disable=SC2086
  ab -n "$N" -c "$C" -r -q $extra "$host" >/dev/null 2>&1
  kill -INT "$sp" 2>/dev/null
  wait "$sp" 2>/dev/null
  printf '\n%s, syscalls per %s requests:\n\n' "$label" "$N"
  printf '| syscall | calls | errors |\n| --- | --- | --- |\n'
  # The table starts after the `% time` header; a row is 5 columns, or 6 when any call errored.
  awk '/^% time/{t=1; next} t && $1 !~ /^-/ && NF>=5 {
         if (NF==6) print "| " $6 " | " $4 " | " $5 " |";
         else print "| " $5 " | " $4 " | - |";
       }' "$out" | head -20
  if [ ! -s "$out" ]; then
    printf '(strace attached to nothing: %s)\n' "$(head -2 "$RUN/$1.strace.err" | tr '\n' ' ')"
  fi
}
strace_run nginx-keepalive 'nginx: (master|worker)' "http://$NGINX_PROXY/bench.html" -k
strace_run orbweb-keepalive "$BIN run" "http://$ORB_PROXY/bench.html" -k
# Where the fresh-connection gap comes from: everything a server pays once per connection, counted.
strace_run nginx-newconn 'nginx: (master|worker)' "http://$NGINX_PROXY/bench.html"
strace_run orbweb-newconn "$BIN run" "http://$ORB_PROXY/bench.html"
printf '\nraw: %s/*.ab %s/*.strace\n' "$RUN" "$RUN"
