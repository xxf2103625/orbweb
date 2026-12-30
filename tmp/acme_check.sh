#!/usr/bin/env bash
# ACME end-to-end against pebble: order -> HTTP-01 validation -> install -> serve by SNI ->
# renew -> hot swap -> survive a restart with the CA unreachable.
#
# Needs pebble, its challenge test server, and the pebble source tree (for the TLS fixtures that
# sign pebble's own API). Roughly:
#
#   git clone --depth 1 https://github.com/letsencrypt/pebble ~/work/pebble-src
#   cd ~/work/pebble-src
#   go build -o /tmp/pb/pebble ./cmd/pebble
#   go build -o /tmp/pb/pebble-challtestsrv ./cmd/pebble-challtestsrv
#   PEBBLE_SRC=~/work/pebble-src PEBBLE_BIN=/tmp/pb tmp/acme_check.sh
#
# pebble is told to validate on port 8080 (it is a test CA; the port is its own configuration) and
# to issue 120-second certificates, so the renewal window opens about a minute after issuance and
# the renewal is observable inside the run.
#
# Everything it writes goes to tmp/acme-run/, which is not tracked.
set -uo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
PEBBLE_SRC=${PEBBLE_SRC:-$HOME/work/pebble-src}
PEBBLE_BIN=${PEBBLE_BIN:-/tmp/pb}
BIN=${ORBWEB:-$REPO/target/debug/orbweb}
D=$REPO/tmp/acme-run
ROOT=$PEBBLE_SRC/test/certs/pebble.minica.pem # signs pebble's own HTTPS API: what orbweb trusts
ISSUER_ROOT=$D/pebble-root.pem                # signs what it issues: generated at each start-up
CFG=$D/orbweb.yaml
STATE=$D/acme-state
AUTH='Authorization: Bearer acme-check-pass'
pass=0
fail=0

ok() { printf 'PASS  %s\n' "$1"; pass=$((pass + 1)); }
no() { printf 'FAIL  %s\n' "$1"; fail=$((fail + 1)); }
note() { printf '      %s\n' "$1"; }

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
last_pid=
start() { # start <logfile> <command...>  (also leaves the pid in $last_pid)
  local log=$1
  shift
  # A new session per process: whatever cleans up the shell that launched this script (a CI
  # runner, an agent harness) tends to signal the whole process group, and a renewal that takes
  # two minutes should not be at the mercy of that. `kill` below still works because setsid execs
  # the program rather than forking it.
  if command -v setsid >/dev/null 2>&1; then
    setsid "$@" >"$log" 2>&1 &
  else
    "$@" >"$log" 2>&1 &
  fi
  pids+=($!)
  last_pid=$!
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

cat >"$D/pebble.json" <<JSON
{
  "pebble": {
    "listenAddress": "127.0.0.1:14000",
    "managementListenAddress": "127.0.0.1:15000",
    "certificate": "$PEBBLE_SRC/test/certs/localhost/cert.pem",
    "privateKey": "$PEBBLE_SRC/test/certs/localhost/key.pem",
    "httpPort": 8080,
    "tlsPort": 8443,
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

# One site on two listeners, with a rate limit and a redirect that must not get in the way of the
# CA's validation request. `web6` exists because pebble's validator prefers the AAAA it is given.
cat >"$CFG" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: $D/orbweb.pid
  upgrade_sock: $D/orbweb.sock
  grace_period: 2s
  admin:
    listen: 127.0.0.1:8088
    password: acme-check-pass
  auto_tls:
    ca: https://127.0.0.1:14000/dir
    contact: ["ops@orbweb.test"]
    dir: $STATE
    ca_root: $ROOT
    renew_before: 110s

listen:
  - id: web
    addr: "127.0.0.1:8080"
  - id: web6
    addr: "[::1]:8080"
  - id: web-tls
    addr: "127.0.0.1:8443"
    tls:
      cert: $D/bootstrap.crt
      key: $D/bootstrap.key

sites:
  - name: acme
    server_names: ["acme.test", "www.acme.test"]
    listen: [web, web6, web-tls]
    auto_tls: true
    limits:
      rate: 1
      burst: 2
      key: client_ip
      status: 429
    locations:
      - match: regex
        path: "^/old\$"
        rewrite:
          to: "https://\$host/new"
          status: 301
      - path: /
        return:
          status: 200
          body: "hello from orbweb\n"
YAML

# --- the CA -------------------------------------------------------------------
start "$D/challtestsrv.log" "$PEBBLE_BIN/pebble-challtestsrv" \
  -dnsserver 127.0.0.1:8053 -management 127.0.0.1:8055 -http01 "" -https01 "" -tlsalpn01 ""
waitfor "challtestsrv answering DNS" 15 curl -s -o /dev/null http://127.0.0.1:8055/ || true
curl -s -o /dev/null -d '{"ip":"127.0.0.1"}' http://127.0.0.1:8055/set-default-ipv4
curl -s -o /dev/null -d '{"ip":"::1"}' http://127.0.0.1:8055/set-default-ipv6
start "$D/pebble.log" "$PEBBLE_BIN/pebble" -config "$D/pebble.json" -dnsserver 127.0.0.1:8053
waitfor "pebble serving an ACME directory" 20 \
  bash -c "curl -sk https://127.0.0.1:14000/dir | grep -q newNonce" || {
  tail -20 "$D/pebble.log"
  exit 1
}
# pebble generates its issuance root at start-up and serves it on the management interface, which
# speaks HTTPS with a certificate signed by the fixtures in its own source tree.
curl -sf --cacert "$ROOT" https://127.0.0.1:15000/roots/0 >"$ISSUER_ROOT" &&
  ok "pebble's issuance root is readable from its management port" ||
  no "pebble's issuance root is readable from its management port"

# --- orbweb -------------------------------------------------------------------
if "$BIN" check -c "$CFG" >"$D/check.log" 2>&1; then
  ok "orbweb check accepts the auto_tls configuration"
else
  no "orbweb check accepts the auto_tls configuration"
  cat "$D/check.log"
fi
grep -q "port 80" "$D/check.log" &&
  ok "check warns that the validation listener is not on port 80" ||
  no "check warns that the validation listener is not on port 80"

start "$D/orbweb.log" "$BIN" run -c "$CFG"
waitfor "orbweb serving the site before any certificate exists" 20 \
  bash -c "curl -sf --resolve acme.test:8080:127.0.0.1 http://acme.test:8080/ |
    grep -q 'hello from orbweb'" || {
  tail -30 "$D/orbweb.log"
  exit 1
}

current_serial() {
  curl -s -H "$AUTH" http://127.0.0.1:8088/certs |
    jq -r '.certificates[] | select(.name == "acme.test") | .serial' 2>/dev/null
}

served_cn() {
  echo | openssl s_client -connect 127.0.0.1:8443 -servername "$1" 2>/dev/null |
    openssl x509 -noout -subject 2>/dev/null
}
# What tells the throwaway challenge certificate from the issued one is the issuer: both carry the
# same SAN, and a pebble leaf has an empty subject (`served_san` below reads the names).
served_issuer() {
  echo | openssl s_client -connect 127.0.0.1:8443 -servername "$1" 2>/dev/null |
    openssl x509 -noout -issuer 2>/dev/null
}

# macOS curl is SecureTransport/LibreSSL and will not take a private root from --cacert, so chain
# verification is done with openssl and the body is fetched with -k: two separate claims.
verifies() {
  echo | openssl s_client -connect 127.0.0.1:8443 -servername "$1" -CAfile "$ISSUER_ROOT" 2>/dev/null |
    grep -q "Verify return code: 0"
}

# A name with no certificate gets no certificate: the handshake fails and says so, instead of
# answering with the listener's own and letting the browser report another site's name.
[ -z "$(served_cn acme.test)" ] &&
  ok "a name with no certificate yet fails the handshake" ||
  no "a name with no certificate yet fails the handshake (got $(served_cn acme.test))"
echo | openssl s_client -connect 127.0.0.1:8443 2>/dev/null |
  openssl x509 -noout -subject 2>/dev/null | grep -q "fallback.test" &&
  ok "a client that names nothing gets the listener's own certificate" ||
  no "a client that names nothing gets the listener's own certificate"
served_cn fallback.test | grep -q "fallback.test" &&
  ok "the listener's own name is answered from the store" ||
  no "the listener's own name is answered from the store (got $(served_cn fallback.test))"
# The acceptor carries no certificate of its own, so a TLS 1.2 client -- whose cipher choice needs
# a certificate before the handshake ends -- still has to get one from the callback.
echo | openssl s_client -connect 127.0.0.1:8443 -servername fallback.test -tls1_2 2>/dev/null |
  grep -q "Cipher is" &&
  ok "TLS 1.2 still handshakes against a certificate-free acceptor" ||
  no "TLS 1.2 still handshakes against a certificate-free acceptor"
curl -s -H "$AUTH" http://127.0.0.1:8088/certs | jq -e '.sni_unmatched >= 1' >/dev/null &&
  ok "GET /certs counts the handshakes that asked for a name with no certificate" ||
  no "GET /certs counts the handshakes that asked for a name with no certificate: $(curl -s -H "$AUTH" http://127.0.0.1:8088/certs | jq -r .sni_unmatched)"

# --- issuance -----------------------------------------------------------------
# Nothing orders on its own. The site has been up long enough for the sweep to have been over the
# plan, and what it should have done is say so, not burn an order against a CA that counts them.
issue() { # issue <json> -> status code; the body lands in $D/issue
  curl -s -o "$D/issue" -w '%{http_code}' -X POST \
    -H "$AUTH" -H 'Content-Type: application/json' -d "$1" http://127.0.0.1:8088/certs/issue
}

curl -s -H "$AUTH" http://127.0.0.1:8088/certs |
  jq -e '.planned[0].issued == false and .planned[0].awaiting_first_order == true' >/dev/null &&
  ok "GET /certs says the site is waiting for its first order" ||
  no "GET /certs says the site is waiting for its first order: $(curl -s -H "$AUTH" http://127.0.0.1:8088/certs)"
grep -q "no certificate of their own yet" "$D/orbweb.log" &&
  ok "the sweep reports the site as waiting" ||
  no "the sweep reports the site as waiting"
grep -q "auto_tls: ordering" "$D/orbweb.log" &&
  no "the sweep ordered the first certificate by itself" ||
  ok "the sweep ordered nothing before it was asked"

[ "$(issue '{"site":"nosuch"}')" = "404" ] &&
  ok "a site that never asked for a certificate is a 404" ||
  no "a site that never asked for a certificate is a 404 (got $(cat "$D/issue"))"

# --- one name that cannot validate kills the whole order ----------------------
# An order is atomic, and `status Invalid` on its own says nothing about which name the CA gave up
# on; the common cause is a name with no A record at all. Done before the first successful order
# because a CA reuses an authorization it validated recently: with `www.acme.test` already valid,
# pebble would not look it up again and the order would simply succeed.
# 这个版本的 challtestsrv 没有 clear-default-ipv4(404),把默认地址设成空串就是清掉;它也没有
# /set-hosts —— 按名字给地址要用 /add-a 与 /add-aaaa(`addresses` 是数组)。用错端点不会报错,
# curl 只是拿到 404,于是两个名字都解析不到,pebble 报哪一个就看谁先跑完 —— 下面那条断言会红。
curl -s -o /dev/null -d '{"ip":""}' http://127.0.0.1:8055/set-default-ipv4
curl -s -o /dev/null -d '{"ip":""}' http://127.0.0.1:8055/set-default-ipv6
curl -s -o /dev/null -d '{"host":"acme.test","addresses":["127.0.0.1"]}' http://127.0.0.1:8055/add-a
curl -s -o /dev/null -d '{"host":"acme.test","addresses":["::1"]}' http://127.0.0.1:8055/add-aaaa
# `force` so the order is started even when a certificate survived from an earlier run
code=$(issue '{"site":"acme","force":true}')
[ "$code" = "502" ] &&
  ok "an order with a name the CA cannot resolve fails" ||
  no "an order with a name the CA cannot resolve fails (got $code: $(cat "$D/issue"))"
# 名字必须在。LE 那种(order 自己不带原因)还得由 orbweb 从 authorization 上把它挖出来,
# 所以断言只看名字有没有出现,不认 CA 的具体写法。
grep -q "www.acme.test" "$D/issue" &&
  ok "and the failure names the identifier the CA refused" ||
  no "and the failure names the identifier the CA refused (got $(cat "$D/issue"))"
curl -s -H "$AUTH" http://127.0.0.1:8088/certs |
  jq -e '.pending["acme.test"].error | test("www.acme.test")' >/dev/null &&
  ok "GET /certs keeps the named failure for the next retry" ||
  no "GET /certs keeps the named failure for the next retry: $(curl -s -H "$AUTH" http://127.0.0.1:8088/certs)"
curl -s -o /dev/null -d '{"ip":"127.0.0.1"}' http://127.0.0.1:8055/set-default-ipv4
curl -s -o /dev/null -d '{"ip":"::1"}' http://127.0.0.1:8055/set-default-ipv6
curl -s -o /dev/null -d '{"host":"acme.test"}' http://127.0.0.1:8055/clear-a
curl -s -o /dev/null -d '{"host":"acme.test"}' http://127.0.0.1:8055/clear-aaaa

code=$(issue '{"site":"acme"}')
[ "$code" = "200" ] &&
  ok "POST /certs/issue orders the first certificate" ||
  no "POST /certs/issue orders the first certificate (got $code: $(cat "$D/issue"))"
jq -e '(.names | sort) == ["acme.test", "www.acme.test"] and .seconds_left > 0' \
  "$D/issue" >/dev/null &&
  ok "the response names the certificate it installed" ||
  no "the response names the certificate it installed: $(cat "$D/issue")"
grep -q "first certificate, requested over the API" "$D/orbweb.log" &&
  ok "the log says who started that order" ||
  no "the log says who started that order"
curl -s -H "$AUTH" http://127.0.0.1:8088/certs |
  jq -e '.planned[0].issued == true and .planned[0].awaiting_first_order == false' >/dev/null &&
  ok "the site is no longer waiting for anything" ||
  no "the site is no longer waiting for anything: $(curl -s -H "$AUTH" http://127.0.0.1:8088/certs)"

[ "$(issue '{"site":"acme"}')" = "409" ] &&
  ok "ordering again before it is due is refused" ||
  no "ordering again before it is due is refused (got $(cat "$D/issue"))"
grep -qi "force" "$D/issue" &&
  ok "and the refusal says how to override it" || no "and the refusal says how to override it"

before=$(current_serial)
code=$(issue '{"site":"acme","force":true}')
[ "$code" = "200" ] && ok "force orders another one today" ||
  no "force orders another one today (got $code: $(cat "$D/issue"))"
after=$before
for ((i = 0; i < 20; i++)); do
  now=$(current_serial)
  if [ -n "$now" ] && [ "$now" != "$before" ]; then after=$now; break; fi
  sleep 1
done
[ "$after" != "$before" ] &&
  ok "the forced certificate replaced the one in service" ||
  no "the forced certificate replaced the one in service (serial still $before)"

grep -q "issued acme.test for" "$D/orbweb.log" &&
  ok "the issuance is logged with the names it covers" ||
  no "the issuance is logged with the names it covers"
[ -s "$STATE/account.json" ] &&
  ok "the ACME account is persisted for the next restart" ||
  no "the ACME account is persisted for the next restart"

CHAIN=$STATE/certs/acme.test/fullchain.pem
KEY=$STATE/certs/acme.test/privkey.pem
[ -s "$CHAIN" ] && [ -s "$KEY" ] &&
  ok "the pair is written under dir/certs/<primary>/" ||
  no "the pair is written under dir/certs/<primary>/"
if [ -f "$KEY" ]; then
  mode=$(stat -f %Lp "$KEY")
  [ "$mode" = 600 ] && ok "the private key is 0600" || no "the private key is 0600 (got $mode)"
fi

san=$(openssl x509 -in "$CHAIN" -noout -ext subjectAltName 2>/dev/null)
issuer=$(openssl x509 -in "$CHAIN" -noout -issuer 2>/dev/null)
echo "$san" | grep -q "DNS:acme.test" && echo "$san" | grep -q "DNS:www.acme.test" &&
  ok "one certificate covers both names of the site" ||
  no "one certificate covers both names of the site: $san"
echo "$issuer" | grep -q "Pebble Intermediate CA" &&
  ok "the certificate is issued by pebble's CA" ||
  no "the certificate is issued by pebble's CA: $issuer"
blocks=$(grep -c "BEGIN CERTIFICATE" "$CHAIN")
[ "$blocks" -eq 2 ] &&
  ok "the stored chain is leaf + intermediate, not a leaf alone" ||
  no "the stored chain is leaf + intermediate, not a leaf alone (got $blocks)"

# --- serving it ---------------------------------------------------------------
verifies acme.test &&
  ok "the chain served for acme.test verifies against pebble's root" ||
  no "the chain served for acme.test verifies against pebble's root"
body=$(curl -sk --resolve acme.test:8443:127.0.0.1 https://acme.test:8443/)
[ "$body" = "hello from orbweb" ] &&
  ok "the TLS site answers over the issued certificate" ||
  no "the TLS site answers over the issued certificate (got: $body)"
verifies www.acme.test &&
  ok "the second name is served by the same certificate" ||
  no "the second name is served by the same certificate"
# openssl keeps a certificate per key type and picks among all of them by the client's
# `signature_algorithms`. The listener's own pair is RSA and pebble issues EC, so an RSA-biased list
# is the probe that catches a certificate left sitting on the acceptor: it used to answer here with
# `fallback.test`, which is what a browser saw in production. The names come out of the SANs because
# a pebble leaf has an empty subject.
RSA_BIASED="RSA-PSS+SHA256:RSA-PSS+SHA384:RSA-PSS+SHA512:ECDSA+SHA256:ECDSA+SHA384:RSA+SHA256"
served_san() { # served_san <sni> [extra s_client args...] -> the SAN line, or empty
  local name=$1
  shift
  echo | openssl s_client -connect 127.0.0.1:8443 -servername "$name" "$@" 2>/dev/null |
    openssl x509 -noout -ext subjectAltName 2>/dev/null
}
served_san acme.test -sigalgs "$RSA_BIASED" | grep -q "DNS:acme.test" &&
  ok "an RSA-biased signature_algorithms list still gets the name's own certificate" ||
  no "an RSA-biased signature_algorithms list still gets the name's own certificate (got $(
       served_san acme.test -sigalgs "$RSA_BIASED" | tr -d '\n'))"
served_san fallback.test -sigalgs "$RSA_BIASED" | grep -q "DNS:fallback.test" &&
  ok "and the listener's own name still gets its own certificate" ||
  no "and the listener's own name still gets its own certificate (got $(
       served_san fallback.test -sigalgs "$RSA_BIASED" | tr -d '\n'))"
[ -z "$(served_cn nosuch.test)" ] &&
  ok "a name nobody has a certificate for is refused after issuance too" ||
  no "a name nobody has a certificate for is refused after issuance too (got $(served_cn nosuch.test))"
curl -s -H "$AUTH" http://127.0.0.1:8088/certs |
  jq -e '.certificates[] | select(.name == "acme.test") | .seconds_left < 130' >/dev/null &&
  ok "GET /certs reports the pebble certificate and its countdown" ||
  no "GET /certs reports the pebble certificate and its countdown"

# --- renewal and hot swap -----------------------------------------------------
serial=$(current_serial)
note "serial at issuance: $serial"
renewed=0
for ((i = 0; i < 180; i++)); do
  now=$(current_serial)
  if [ -n "$now" ] && [ "$now" != "$serial" ]; then
    renewed=1
    break
  fi
  sleep 1
done
if [ "$renewed" -eq 1 ]; then
  ok "the renewal lands inside the window (after ${i}s)"
else
  no "the renewal lands inside the window (serial still $serial after 180s)"
fi
grep -q "ordering .* (inside the renewal window)" "$D/orbweb.log" &&
  ok "the sweep ordered that one itself, with the reason" ||
  no "the sweep ordered that one itself, with the reason"
note "serial after renewal: $(current_serial)"
verifies acme.test &&
  ok "the renewed chain verifies too, and is served without a restart" ||
  no "the renewed chain verifies too, and is served without a restart"

# --- one state directory, two orbwebs -----------------------------------------
# `flock` is the lock a second instance takes, so holding it from a shell is the cheapest honest
# stand-in for a neighbour: an order has to sit behind it, and give up rather than queue forever.
(
  exec 9>"$STATE/acme.lock"
  flock -x 9
  sleep 25
) &
hold=$!
code=$(issue '{"site":"acme","force":true}')
[ "$code" = "409" ] &&
  ok "an order waits for whoever holds the state directory, then refuses" ||
  no "an order waits for whoever holds the state directory, then refuses (got $code: $(cat "$D/issue"))"
grep -qi "acme.lock" "$D/issue" &&
  ok "and the refusal names the lock it could not take" ||
  no "and the refusal names the lock it could not take: $(cat "$D/issue")"
kill "$hold" 2>/dev/null
sleep 1
code=$(issue '{"site":"acme","force":true}')
[ "$code" = "200" ] &&
  ok "let go of the lock and that same order goes through" ||
  no "let go of the lock and that same order goes through (got $code: $(cat "$D/issue"))"

# The same directory under a second process: it restored a pair of its own, the first process keeps
# renewing it, and only the file the first wrote can stop the second from paying for the same order
# twice -- Let's Encrypt counts orders per registered name per week.
sed -e 's/127\.0\.0\.1:8080/127.0.0.1:8090/' -e 's/\[::1\]:8080/[::1]:8090/' \
  -e 's/127\.0\.0\.1:8443/127.0.0.1:8453/' -e 's/127\.0\.0\.1:8088/127.0.0.1:8089/' \
  -e 's#orbweb\.pid#orbweb-b.pid#' -e 's#orbweb\.sock#orbweb-b.sock#' \
  "$CFG" >"$D/orbweb-b.yaml"
# `start` leaves the pid in `$last_pid`, and the sections below kill that one to hand the state
# directory to the next instance: keep the first instance's pid so they still kill the right thing.
main_pid=$last_pid
start "$D/orbweb-b.log" "$BIN" run -c "$D/orbweb-b.yaml"
b_pid=$last_pid
last_pid=$main_pid
waitfor "the second instance is up on its own admin port" 25 \
  bash -c "curl -sf http://127.0.0.1:8089/healthz >/dev/null" || tail -20 "$D/orbweb-b.log"

issue_b() { # issue_b <json> -> status code; the body lands in $D/issue-b
  curl -s -o "$D/issue-b" -w '%{http_code}' -X POST \
    -H "$AUTH" -H 'Content-Type: application/json' -d "$1" http://127.0.0.1:8089/certs/issue
}

serial_of() { # serial_of <port> <name>
  curl -s -H "$AUTH" "http://127.0.0.1:$1/certs" |
    jq -r --arg n "$2" '.certificates[] | select(.name == $n) | .serial' 2>/dev/null
}

# The first renews; the second is then asked for the same name. Its own arithmetic says "due" -- it
# is holding the older pair -- while the disk says the order has already been done.
issue '{"site":"acme","force":true}' >/dev/null
fresh=$(jq -r .not_after "$D/issue")
code=
for _ in $(seq 8); do
  code=$(issue_b '{"site":"acme"}')
  [ "$code" = "200" ] && break
  sleep 2
done
[ "$code" = "200" ] &&
  ok "the second instance takes the neighbour's certificate instead of ordering" ||
  no "the second instance takes the neighbour's certificate instead of ordering (got $code: $(cat "$D/issue-b"))"
[ "$(jq -r .not_after "$D/issue-b" 2>/dev/null)" = "$fresh" ] &&
  ok "and answers with the certificate the other process wrote" ||
  no "and answers with the certificate the other process wrote: $(cat "$D/issue-b")"
grep -q "no order sent" "$D/orbweb-b.log" &&
  ok "the log says the order was unnecessary" ||
  no "the log says the order was unnecessary: $(grep -i "acme.test" "$D/orbweb-b.log" | tail -3)"
[ -n "$(serial_of 8089 acme.test)" ] && [ "$(serial_of 8089 acme.test)" = "$(serial_of 8088 acme.test)" ] &&
  ok "and it is that pair the second instance now serves, not the one it restored" ||
  no "and it is that pair the second instance now serves ($(serial_of 8089 acme.test) vs $(serial_of 8088 acme.test))"
kill "$b_pid" 2>/dev/null
for _ in $(seq 20); do
  curl -s -o /dev/null -m 1 http://127.0.0.1:8089/healthz && sleep 0.5 || break
done

# --- the CA must not be blockable by a site rule ------------------------------
codes=$(
  for _ in $(seq 30); do
    curl -s -o /dev/null -w '%{http_code}\n' \
      --resolve acme.test:8080:127.0.0.1 \
      http://acme.test:8080/.well-known/acme-challenge/nosuchtoken
  done
)
distinct=$(printf '%s\n' "$codes" | sort -u | paste -sd, -)
[ "$distinct" = "404" ] &&
  ok "30 validation requests in a row get a 404, never a 429, 301 or the site's 200" ||
  no "30 validation requests in a row get a 404, never a 429, 301 or the site's 200 (got $distinct)"
# The limit really is armed on this site: the same burst against the site answers 429.
sleep 3
limited=$(
  for _ in $(seq 10); do
    curl -s -o /dev/null -w '%{http_code}\n' --resolve acme.test:8080:127.0.0.1 http://acme.test:8080/
  done
)
printf '%s\n' "$limited" | grep -q 429 &&
  ok "the site's own rate limit is armed, so the check above proves something" ||
  no "the site's own rate limit is armed, so the check above proves something ($limited)"

# --- TLS-ALPN-01: the same CA, answered in the handshake ----------------------
# A second instance on the same state directory, configured for the other challenge: pebble dials
# `tlsPort` (8443, orbweb's TLS listener), offers `acme-tls/1`, and reads the digest out of the
# certificate it gets. This site has no plain listener at all — nothing here could answer HTTP-01,
# so a certificate appearing is the challenge's own doing.
cat >"$D/orbweb-alpn.yaml" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: $D/orbweb.pid
  upgrade_sock: $D/orbweb.sock
  grace_period: 2s
  admin:
    listen: 127.0.0.1:8088
    password: acme-check-pass
  auto_tls:
    ca: https://127.0.0.1:14000/dir
    contact: ["ops@orbweb.test"]
    dir: $STATE
    ca_root: $ROOT
    renew_before: 110s
    challenge: alpn01

listen:
  - id: web-tls
    addr: "127.0.0.1:8443"
    tls:
      cert: $D/bootstrap.crt
      key: $D/bootstrap.key
      h2: true
  # 和 HTTP-01 那边同一个理由:pebble 的验证器优先用它拿到的 AAAA
  - id: web-tls6
    addr: "[::1]:8443"
    tls:
      cert: $D/bootstrap.crt
      key: $D/bootstrap.key
      h2: true

sites:
  - name: alpn
    server_names: ["alpn.test"]
    listen: [web-tls, web-tls6]
    auto_tls: true
    locations:
      - path: /
        return:
          status: 200
          body: "alpn01 site\n"
YAML
kill "$last_pid" 2>/dev/null
for _ in $(seq 20); do
  curl -s -o /dev/null -m 1 http://127.0.0.1:8088/healthz && sleep 0.5 || break
done
start "$D/orbweb-alpn.log" "$BIN" run -c "$D/orbweb-alpn.yaml"
waitfor "the alpn01 site is in the issuance plan" 20 \
  bash -c "curl -s -H 'Authorization: Bearer acme-check-pass' http://127.0.0.1:8088/certs |
    jq -e '.planned[] | select(.site == \"alpn\" and .awaiting_first_order == true)' >/dev/null" || {
  tail -30 "$D/orbweb-alpn.log"
  exit 1
}
# Over TLS there is nothing to see yet: the name has no certificate, and a named client gets a
# failed handshake instead of the listener's bootstrap certificate.
[ -z "$(served_cn alpn.test)" ] &&
  ok "the alpn01 site fails its handshake until the certificate arrives" ||
  no "the alpn01 site fails its handshake until the certificate arrives (got $(served_cn alpn.test))"
code=$(issue '{"site":"alpn"}')
[ "$code" = "200" ] &&
  ok "TLS-ALPN-01 issues for a site with no plain listener at all" ||
  no "TLS-ALPN-01 issues for a site with no plain listener at all (got $code: $(cat "$D/issue"))"
waitfor "the TLS-ALPN-01 certificate verifies" 20 verifies alpn.test
served_issuer alpn.test | grep -qi "pebble" &&
  served_san alpn.test | grep -q "DNS:alpn.test" &&
  ok "a browser gets the CA-issued certificate, not the self-signed one the CA read" ||
  no "a browser gets the CA-issued certificate, not the self-signed one the CA read
     (issuer $(served_issuer alpn.test), san $(served_san alpn.test | tr -d '\n'))"
curl -sf -k --resolve alpn.test:8443:127.0.0.1 https://alpn.test:8443/ |
  grep -q "alpn01 site" &&
  ok "the site serves its content over the certificate TLS-ALPN-01 issued" ||
  no "the site serves its content over the certificate TLS-ALPN-01 issued"

# Negotiating `acme-tls/1` is the whole challenge, so orbweb had to take ALPN selection away from
# pingora — which means it also has to keep doing what pingora did for everyone else, and to stop
# offering the token once the validation is over.
negotiated() { # negotiated <offered> <sni> -> the protocol the server chose, empty for none
  echo | openssl s_client -connect 127.0.0.1:8443 -servername "$2" -alpn "$1" 2>/dev/null |
    sed -n 's/^ALPN protocol: //p' | head -1
}
[ "$(negotiated h2 alpn.test)" = "h2" ] &&
  ok "h2 is still negotiated on a listener that answers TLS-ALPN-01" ||
  no "h2 is still negotiated (got '$(negotiated h2 alpn.test)')"
[ "$(negotiated http/1.1 alpn.test)" = "http/1.1" ] &&
  ok "http/1.1 is still negotiated" ||
  no "http/1.1 is still negotiated (got '$(negotiated http/1.1 alpn.test)')"
[ -z "$(negotiated acme-tls/1 alpn.test)" ] &&
  ok "acme-tls/1 is not negotiated once no validation is waiting on the name" ||
  no "acme-tls/1 is not negotiated once the order is over (got '$(negotiated acme-tls/1 alpn.test)')"

# And `check` knows which listener the CA dials: with alpn01 it is the TLS one, so a site that only
# has plaintext cannot answer, and the port-80 advice belongs to HTTP-01 alone.
cat >"$D/orbweb-alpn-bad.yaml" <<YAML
server:
  daemon: false
  auto_tls:
    ca: https://127.0.0.1:14000/dir
    dir: $D/alpn-bad-state
    challenge: alpn01
listen:
  - id: web
    addr: "127.0.0.1:18080"
sites:
  - name: alpn
    server_names: ["alpn.test"]
    listen: [web]
    auto_tls: true
    locations:
      - path: /
        return:
          status: 200
          body: "x\n"
YAML
"$BIN" check -c "$D/orbweb-alpn-bad.yaml" >"$D/alpn-bad.log" 2>&1
grep -q "needs one TLS listener" "$D/alpn-bad.log" &&
  ok "check refuses an alpn01 site with no TLS listener" ||
  no "check refuses an alpn01 site with no TLS listener: $(cat "$D/alpn-bad.log")"
grep -q "port 80" "$D/alpn-bad.log" &&
  no "check does not give HTTP-01's port-80 advice to an alpn01 site" ||
  ok "check does not give HTTP-01's port-80 advice to an alpn01 site"

# --- persistence with the CA gone ---------------------------------------------
for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null; done
pids=()
sleep 1
start "$D/orbweb2.log" "$BIN" run -c "$CFG"
waitfor "the certificate is restored from disk with pebble unreachable" 20 verifies acme.test
grep -q "certificate(s) restored" "$D/orbweb2.log" &&
  ok "the restore is reported at start-up" || no "the restore is reported at start-up"

printf '\n%d passed, %d failed\n' "$pass" "$fail"
if [ "$fail" -ne 0 ]; then
  echo "--- orbweb.log"
  grep -vE '"GET /' "$D/orbweb.log" | tail -40
  echo "--- orbweb2.log"
  tail -20 "$D/orbweb2.log"
fi
[ "$fail" -eq 0 ]
