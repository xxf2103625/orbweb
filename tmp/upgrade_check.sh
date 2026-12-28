#!/usr/bin/env bash
# Linux acceptance for rejecting unauthenticated upgrades and ignoring SIGQUIT.
set -eu
cd "$(dirname "$0")/.."
BIN=${BIN:-target/debug/orbweb}
[ "$(uname -s)" = Linux ] || { echo 'upgrade_check: Linux only'; exit 2; }
[ -x "$BIN" ] || { echo "upgrade_check: $BIN is not executable"; exit 2; }
RUN=$(mktemp -d "${TMPDIR:-/tmp}/orbweb-upgrade-check.XXXXXXXX")
cleanup() {
  [ -z "${A:-}" ] || kill "$A" 2>/dev/null || :
  [ -z "${ORIGIN:-}" ] || kill "$ORIGIN" 2>/dev/null || :
  wait 2>/dev/null || :
  rm -rf "$RUN"
}
trap cleanup EXIT
python3 tmp/echo.py 19161 app >"$RUN/origin.log" 2>&1 & ORIGIN=$!
cat >"$RUN/orbweb.yaml" <<YAML
server:
  threads: 2
  pid_file: $RUN/orbweb.pid
  upgrade_sock: $RUN/orbweb.sock
  admin:
    listen: 127.0.0.1:18189
    password: upgrade-check-pass
listen:
  - id: web
    addr: 127.0.0.1:18180
sites:
  - name: one
    server_names: [one.test]
    listen: [web]
    locations:
      - path: /
        upstream: app
upstreams:
  app:
    servers: ["127.0.0.1:19161"]
YAML
"$BIN" run -c "$RUN/orbweb.yaml" >"$RUN/old.log" 2>&1 & A=$!
code() { curl -s -m 2 -o /dev/null -w '%{http_code}' -H 'Host: one.test' "$1" || :; }
for _ in $(seq 1 60); do
  [ "$(code http://127.0.0.1:18180/)" = 200 ] && break
  kill -0 "$A" 2>/dev/null || { cat "$RUN/old.log"; exit 1; }
  sleep 0.1
done
[ "$(code http://127.0.0.1:18180/)" = 200 ] || { cat "$RUN/old.log"; exit 1; }
python3 - "$BIN" "$RUN/orbweb.yaml" "$RUN/new.log" <<'PY'
import subprocess
import sys
with open(sys.argv[3], 'w') as log:
    result = subprocess.run([sys.argv[1], 'run', '-c', sys.argv[2], '--upgrade'],
                            stdout=log, stderr=subprocess.STDOUT, timeout=10)
assert result.returncode != 0, 'unauthenticated upgrade was accepted'
assert '--upgrade is unavailable' in open(sys.argv[3]).read(), 'missing rejection diagnostic'
PY
kill -0 "$A"
[ "$(code http://127.0.0.1:18180/)" = 200 ]
kill -QUIT "$A"
# Give the process time to consume the signal before checking both listeners.
sleep 1
kill -0 "$A"
[ "$(code http://127.0.0.1:18180/)" = 200 ]
[ "$(code http://127.0.0.1:18189/healthz)" = 200 ]
echo 'upgrade rejected; old process still serves after SIGQUIT'
