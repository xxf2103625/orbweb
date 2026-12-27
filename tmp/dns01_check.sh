#!/usr/bin/env bash
# ACME DNS-01 end-to-end against pebble: a hook writes the TXT record, the order finalizes, the
# certificate is installed and served by SNI -- including a `*.wild.test` name, which HTTP-01 can
# never issue for, and for a site that has no plaintext listener at all.
#
# Needs pebble, its challenge test server, and the pebble source tree. Same setup as acme_check.sh:
#
#   git clone --depth 1 https://github.com/letsencrypt/pebble ~/work/pebble-src
#   cd ~/work/pebble-src
#   go build -o /tmp/pb/pebble ./cmd/pebble
#   go build -o /tmp/pb/pebble-challtestsrv ./cmd/pebble-challtestsrv
#   PEBBLE_SRC=~/work/pebble-src PEBBLE_BIN=/tmp/pb tmp/dns01_check.sh
#
# The "DNS provider" here is pebble-challtestsrv: the hook posts the TXT value to its management
# API, which is exactly the shape of a real provider hook (`aliyun cli`, `aws route53`, a
# Cloudflare token) with the API call swapped. Its DNS server is what pebble's validator asks.
#
# Everything it writes goes to tmp/dns01-run/, which is not tracked. Ports are chosen so this can
# run while acme_check.sh's fixture is not.
set -uo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
PEBBLE_SRC=${PEBBLE_SRC:-$HOME/work/pebble-src}
PEBBLE_BIN=${PEBBLE_BIN:-/tmp/pb}
BIN=${ORBWEB:-$REPO/target/debug/orbweb}
D=$REPO/tmp/dns01-run
ROOT=$PEBBLE_SRC/test/certs/pebble.minica.pem # signs pebble's own HTTPS API: what orbweb trusts
ISSUER_ROOT=$D/pebble-root.pem                # signs what it issues: generated at each start-up
CFG=$D/orbweb.yaml
STATE=$D/acme-state
HOOK=$D/hook.sh
HOOKLOG=$D/hook.log
ADMIN=8089
AUTH='Authorization: Bearer dns01-check-pass'
TLS=8444
pass=0
fail=0

ok() { printf 'PASS  %s\n' "$1"; pass=$((pass + 1)); }
no() { printf 'FAIL  %s\n' "$1"; fail=$((fail + 1)); }

# waitfor <description> <seconds> <command...>
waitfor() {
  local what=$1 limit=$2
  shift 2
  local i
  for ((i = 0; i < limit; i++)); do
    if "$@" >/dev/null 2>&1; then
      ok "$what (after ${i}s)"
      return 0
    fi
    sleep 1
  done
  no "$what (not within ${limit}s)"
  return 1
}

pids=()
start() { # start <logfile> <command...>
  local log=$1
  shift
  if command -v setsid >/dev/null 2>&1; then
    setsid "$@" >"$log" 2>&1 &
  else
    "$@" >"$log" 2>&1 &
  fi
  pids+=($!)
}

finish() {
  local pid
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null; done
  wait 2>/dev/null
}
trap finish EXIT

for binary in "$PEBBLE_BIN/pebble" "$PEBBLE_BIN/pebble-challtestsrv" "$BIN"; do
  if [ ! -x "$binary" ]; then
    printf 'no executable at %s — see the header of this script\n' "$binary" >&2
    exit 1
  fi
done
if [ ! -f "$ROOT" ]; then
  printf 'no pebble fixtures at %s — set PEBBLE_SRC\n' "$ROOT" >&2
  exit 1
fi
command -v jq >/dev/null || {
  echo "needs jq" >&2
  exit 1
}

rm -rf "$D"
mkdir -p "$STATE"
openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
  -keyout "$D/bootstrap.key" -out "$D/bootstrap.crt" \
  -subj "/CN=fallback.test" -addext "subjectAltName=DNS:fallback.test" >/dev/null 2>&1

# The hook: the whole contract is the environment block, so this is what an operator's provider
# script looks like in miniature. `present` adds the TXT value to the zone, `cleanup` removes it.
cat >"$HOOK" <<HOOK
#!/usr/bin/env bash
printf '%s %s %s %s\n' "\$ORBWEB_ACME_ACTION" "\$ORBWEB_ACME_NAME" "\$ORBWEB_ACME_DOMAIN" "\$ORBWEB_ACME_VALUE" >>"$HOOKLOG"
if [ -f "$D/hook-fails" ]; then
  echo 'authenticating to the provider' >&2
  echo 'provider refused: quota exceeded' >&2
  exit 4
fi
case "\$ORBWEB_ACME_ACTION" in
  present)
    curl -sf -o /dev/null -X POST \\
      -d "{\"host\": \"\$ORBWEB_ACME_DOMAIN\", \"value\": \"\$ORBWEB_ACME_VALUE\"}" \\
      http://127.0.0.1:8056/set-txt ;;
  cleanup)
    curl -sf -o /dev/null -X POST \\
      -d "{\"host\": \"\$ORBWEB_ACME_DOMAIN\"}" \\
      http://127.0.0.1:8056/clear-txt ;;
esac
HOOK
chmod +x "$HOOK"
: >"$HOOKLOG"

cat >"$D/pebble.json" <<JSON
{
  "pebble": {
    "listenAddress": "127.0.0.1:14001",
    "managementListenAddress": "127.0.0.1:15001",
    "certificate": "$PEBBLE_SRC/test/certs/localhost/cert.pem",
    "privateKey": "$PEBBLE_SRC/test/certs/localhost/key.pem",
    "httpPort": 8081,
    "tlsPort": 5002,
    "ocspResponderURL": "",
    "externalAccountBindingRequired": false,
    "keyAlgorithm": "ecdsa",
    "profiles": {
      "default": {
        "description": "two minute certificates so renewal is observable",
        "validityPeriod": 120
      }
    }
  }
}
JSON

# Three sites, all on the TLS listener only: nothing here listens on port 80, so every order in this
# file can only be answered by a TXT record. `wild` asks for a wildcard and nothing else. `plain`
# asks for one exact name, which is the case HTTP-01 also covers -- it is here to show the exact
# certificate wins over the wildcard for that name. `fails` exists to be ordered with a broken hook.
cat >"$CFG" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: $D/orbweb.pid
  upgrade_sock: $D/orbweb.sock
  grace_period: 2s
  admin:
    listen: 127.0.0.1:$ADMIN
    password: dns01-check-pass
  auto_tls:
    ca: https://127.0.0.1:14001/dir
    contact: ["ops@orbweb.test"]
    dir: $STATE
    ca_root: $ROOT
    renew_before: 110s
    challenge: dns01
    dns_command: $HOOK
    dns_propagate: 2s

listen:
  - id: web-tls
    addr: "127.0.0.1:$TLS"
    tls:
      cert: $D/bootstrap.crt
      key: $D/bootstrap.key

sites:
  - name: wild
    server_names: ["*.dns01.test"]
    listen: [web-tls]
    auto_tls: true
    default_site: true
    locations:
      - path: /
        return:
          status: 200
          body: "wildcard\n"

  - name: plain
    server_names: ["dns01.test"]
    listen: [web-tls]
    auto_tls: true
    locations:
      - path: /
        return:
          status: 200
          body: "plain\n"

  - name: fails
    server_names: ["fails.dns01.test"]
    listen: [web-tls]
    auto_tls: true
    locations:
      - path: /
        return:
          status: 200
          body: "fails\n"
YAML

# --- the CA -------------------------------------------------------------------
start "$D/challtestsrv.log" "$PEBBLE_BIN/pebble-challtestsrv" \
  -dnsserver 127.0.0.1:8054 -management 127.0.0.1:8056 -http01 "" -https01 "" -tlsalpn01 ""
waitfor "challtestsrv answering DNS" 15 curl -s -o /dev/null http://127.0.0.1:8056/ || true
start "$D/pebble.log" "$PEBBLE_BIN/pebble" -config "$D/pebble.json" -dnsserver 127.0.0.1:8054
waitfor "pebble serving an ACME directory" 20 \
  bash -c "curl -sk https://127.0.0.1:14001/dir | grep -q newNonce" || {
  tail -20 "$D/pebble.log"
  exit 1
}
curl -sf --cacert "$ROOT" https://127.0.0.1:15001/roots/0 >"$ISSUER_ROOT" &&
  ok "pebble's issuance root is readable from its management port" ||
  no "pebble's issuance root is readable from its management port"

# --- what `check` says about a dns01 configuration ----------------------------
if "$BIN" check -c "$CFG" >"$D/check.log" 2>&1; then
  ok "check accepts a dns01 configuration whose sites have no plaintext listener"
else
  no "check accepts a dns01 configuration whose sites have no plaintext listener"
  cat "$D/check.log"
fi
grep -q "port 80" "$D/check.log" &&
  no "check stays quiet about port 80 under dns01 (said: $(grep 'port 80' "$D/check.log" | head -1))" ||
  ok "check stays quiet about port 80 under dns01"
grep -q "plain (non-TLS) listener" "$D/check.log" &&
  no "check does not demand a plaintext listener under dns01" ||
  ok "check does not demand a plaintext listener under dns01"

check_says() { # check_says <description> <file> <substring>
  local what=$1 file=$2 want=$3 out=$D/check-says.log
  # Not a pipe into grep: `check` exits non-zero on an error, `grep -q` closes the pipe early, and
  # `pipefail` would report the writer's SIGPIPE instead of the match.
  "$BIN" check -c "$file" >"$out" 2>&1
  if grep -qF "$want" "$out"; then
    ok "$what"
  else
    no "$what (wanted \"$want\", got: $(tr '\n' ' ' <"$out" | cut -c1-240))"
  fi
}

sed "s|dns_command: $HOOK|# no hook at all|" "$CFG" >"$D/no-hook.yaml"
check_says "check refuses dns01 with no dns_command" "$D/no-hook.yaml" \
  "needs \`dns_command\`"
sed "s|dns_command: $HOOK|dns_command: hooks/dns01.sh|" "$CFG" >"$D/relative.yaml"
check_says "check refuses a relative dns_command" "$D/relative.yaml" \
  "must be an absolute path"
cp "$HOOK" "$D/not-executable.sh" && chmod -x "$D/not-executable.sh"
sed "s|dns_command: $HOOK|dns_command: $D/not-executable.sh|" "$CFG" >"$D/no-exec.yaml"
check_says "check warns about a hook with no execute bit" "$D/no-exec.yaml" "no execute bit"

# The same wildcard-only site under HTTP-01: the error has to name the switch to flip.
sed -e 's|challenge: dns01|challenge: http01|' -e '/dns_command:/d' -e '/dns_propagate:/d' \
  "$CFG" >"$D/http01.yaml"
check_says "check refuses a wildcard-only site under http01 and names dns01" "$D/http01.yaml" \
  "dns01"

# --- orbweb -------------------------------------------------------------------
start "$D/orbweb.log" "$BIN" run -c "$CFG"
waitfor "orbweb's admin port answering" 20 \
  curl -sf -H "$AUTH" "http://127.0.0.1:$ADMIN/certs" || {
  tail -30 "$D/orbweb.log"
  exit 1
}
# Nothing has been issued, so every name here gets a failed handshake rather than the bootstrap
# certificate -- the same rule acme_check.sh pins down for HTTP-01 configurations.
[ -z "$(echo | openssl s_client -connect 127.0.0.1:$TLS -servername dns01.test 2>/dev/null |
  openssl x509 -noout -subject 2>/dev/null)" ] &&
  ok "an unissued name is refused before any order runs" ||
  no "an unissued name is refused before any order runs"

served_san() { # served_san <sni> -> the SAN line of what the handshake got
  echo | openssl s_client -connect 127.0.0.1:$TLS -servername "$1" 2>/dev/null |
    openssl x509 -noout -ext subjectAltName 2>/dev/null
}
verifies() { # verifies <sni>
  echo | openssl s_client -CAfile "$ISSUER_ROOT" -connect 127.0.0.1:$TLS \
    -servername "$1" 2>/dev/null | grep -q "Verify return code: 0"
}
issue() { # issue <site> -> the response body
  curl -s -X POST -H "$AUTH" -H "content-type: application/json" -d "{\"site\":\"$1\"}" \
    "http://127.0.0.1:$ADMIN/certs/issue"
}

curl -s -H "$AUTH" "http://127.0.0.1:$ADMIN/certs" |
  jq -e '.planned[] | select(.site == "wild") | .names == ["*.dns01.test"]' >/dev/null &&
  ok "the plan for a dns01 site carries its wildcard name" ||
  no "the plan for a dns01 site carries its wildcard name: $(
    curl -s -H "$AUTH" "http://127.0.0.1:$ADMIN/certs" | jq -c '.planned'
  )"

# --- the wildcard order -------------------------------------------------------
issue wild | jq -e '.names | index("*.dns01.test")' >/dev/null &&
  ok "POST /certs/issue takes the wildcard site's order" ||
  no "POST /certs/issue takes the wildcard site's order: $(issue wild)"
waitfor "the wildcard certificate is issued" 60 \
  bash -c "curl -s -H \"$AUTH\" http://127.0.0.1:$ADMIN/certs |
    jq -e '.certificates[] | select(.name == \"*.dns01.test\")' >/dev/null" || {
  tail -20 "$D/orbweb.log"
  exit 1
}

grep -q "^present \*.dns01.test _acme-challenge.dns01.test " "$HOOKLOG" &&
  ok "the hook was asked to write one TXT record for the wildcard's base name" ||
  no "the hook was asked to write one TXT record for the wildcard's base name: $(cat "$HOOKLOG")"
[ "$(grep -c '^present ' "$HOOKLOG")" = 1 ] &&
  ok "one record per order, not one per label" ||
  no "one record per order, not one per label: $(cat "$HOOKLOG")"
grep -q "waiting 2s for 1 TXT record" "$D/orbweb.log" &&
  ok "the propagation window is waited once per order and says so in the log" ||
  no "the propagation window is waited once per order and says so in the log"

served_san a.dns01.test | grep -q "DNS:\*.dns01.test" &&
  ok "a label under the wildcard gets the wildcard certificate" ||
  no "a label under the wildcard gets the wildcard certificate (got $(served_san a.dns01.test | tr -d '\n'))"
verifies a.dns01.test &&
  ok "the wildcard chain verifies against pebble's root" ||
  no "the wildcard chain verifies against pebble's root"
body=$(curl -sk --resolve a.dns01.test:$TLS:127.0.0.1 "https://a.dns01.test:$TLS/")
[ "$body" = "wildcard" ] &&
  ok "the wildcard's site answers over it" ||
  no "the wildcard's site answers over it (got: $body)"
[ -z "$(served_san deep.a.dns01.test)" ] &&
  ok "two labels below the wildcard are not covered: the handshake fails" ||
  no "two labels below the wildcard are not covered: the handshake fails (got $(
    served_san deep.a.dns01.test | tr -d '\n'
  ))"

# --- the exact-name order -----------------------------------------------------
issue plain >/dev/null
waitfor "the exact-name certificate is issued" 60 \
  bash -c "curl -s -H \"$AUTH\" http://127.0.0.1:$ADMIN/certs |
    jq -e '.certificates[] | select(.name == \"dns01.test\")' >/dev/null" ||
  tail -20 "$D/orbweb.log"
served_san dns01.test | grep -q "DNS:dns01.test" &&
  ! served_san dns01.test | grep -q '\*' &&
  ok "an exact name gets its own certificate, not the wildcard's" ||
  no "an exact name gets its own certificate, not the wildcard's (got $(
    served_san dns01.test | tr -d '\n'
  ))"
verifies dns01.test &&
  ok "the exact-name chain verifies too" ||
  no "the exact-name chain verifies too"

# --- cleanup ------------------------------------------------------------------
[ "$(grep -c '^cleanup ' "$HOOKLOG")" = 2 ] &&
  ok "both orders retracted their record when they were done" ||
  no "both orders retracted their record when they were done: $(cat "$HOOKLOG")"
if grep -q '^cleanup .* _acme-challenge.dns01.test ' "$HOOKLOG"; then
  ok "cleanup is told the same record name the present was"
else
  no "cleanup is told the same record name the present was: $(cat "$HOOKLOG")"
fi

# --- a hook that refuses ------------------------------------------------------
touch "$D/hook-fails"
err=$(issue fails)
echo "$err" | grep -q "provider refused: quota exceeded" &&
  ok "a failing hook fails the order with its own last line" ||
  no "a failing hook fails the order with its own last line (got: $err)"
echo "$err" | grep -q "authenticating to the provider" &&
  no "only the hook's last line is quoted, not its whole log" ||
  ok "only the hook's last line is quoted, not its whole log"
curl -s -H "$AUTH" "http://127.0.0.1:$ADMIN/certs" |
  jq -e '.pending["fails.dns01.test"].error | contains("quota exceeded")' >/dev/null &&
  ok "GET /certs keeps the hook's reason for the next retry" ||
  no "GET /certs keeps the hook's reason for the next retry: $(
    curl -s -H "$AUTH" "http://127.0.0.1:$ADMIN/certs" | jq -c '.pending'
  )"
rm -f "$D/hook-fails"
# The refused `present` means nothing went into the zone and nothing is retracted for it: the order
# failed before there was a record to clean up, so the count stays where it was.
[ "$(grep -c '^cleanup ' "$HOOKLOG")" = 2 ] &&
  ok "an order that never presented a record retracts nothing" ||
  no "an order that never presented a record retracts nothing: $(cat "$HOOKLOG")"

issue fails >/dev/null
waitfor "the order succeeds once the hook works again" 60 \
  bash -c "curl -s -H \"$AUTH\" http://127.0.0.1:$ADMIN/certs |
    jq -e '.certificates[] | select(.name == \"fails.dns01.test\")' >/dev/null" ||
  tail -20 "$D/orbweb.log"

printf '\n%d checks passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
