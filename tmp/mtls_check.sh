#!/usr/bin/env bash
# End-to-end checks for client certificates (`listen[].tls.client_auth`).
#
# Three TLS listeners on one config, one per mode, because the modes differ by two openssl bits and
# the interesting cases are all about what a *client* can and cannot do:
#
#   :18443  client_auth off        -- never asks
#   :18444  client_auth optional   -- asks, forgives silence, verifies what arrives
#   :18445  client_auth required   -- asks, refuses silence, verifies what arrives
#
# Every check reads either the origin's description of the request it received (the only witness to
# what the front forwarded) or the access line (the only witness to what the handshake decided). A
# rejected certificate never becomes a request, so that case is asserted by absence: curl fails and
# no line appears.
#
# The client here is the `curl` that comes with macOS, and that is load-bearing rather than
# incidental: its TLS stack is LibreSSL, which refuses a signature-algorithm table longer than 32
# entries -- openssl 4.x puts 33 in a `CertificateRequest` by default. Asking with the default table
# looked fine to every OpenSSL client and died in the handshake with the one on this machine, so the
# checks below run on it on purpose (`tls::set_client_sigalgs` is what makes them pass).
#
#   cargo build && ./tmp/mtls_check.sh        # ~15s
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
PKI=tmp/mtls-pki
# Certificates and the access log are written in a file that lives in `tmp/`, and a relative path
# resolves against the file that names it -- so inside the YAML they carry no `tmp/` prefix.
PKIR=mtls-pki
CFG=tmp/mtls.yaml
BADCFG=tmp/mtls-bad.yaml
LOG=tmp/mtls-access.log
ERRLOG=tmp/mtls-error.log
ORIGIN_PORT=18901
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }

jget() { # jget JSON KEY -> "null" when absent or unparseable
  python3 -c '
import json, sys
try:
    node = json.loads(sys.argv[1])
except ValueError:
    node = None
print("null" if not isinstance(node, dict) or node.get(sys.argv[2]) is None else node[sys.argv[2]])' "$1" "$2" 2>/dev/null || :
}

# ---------------------------------------------------------------- PKI
# A throwaway CA signs the server certificate and one client certificate; a second client
# certificate is self-signed by nobody, which is the "arrives but does not chain" case.
rm -rf "$PKI" "$LOG" "$ERRLOG"
mkdir -p "$PKI" || exit 1
{
  openssl req -x509 -newkey rsa:2048 -nodes -keyout "$PKI/ca.key" -out "$PKI/ca.crt" \
    -days 30 -subj "/CN=mtls test CA" 2>/dev/null
  openssl req -newkey rsa:2048 -nodes -keyout "$PKI/server.key" -out "$PKI/server.csr" \
    -subj "/CN=mtls.test" 2>/dev/null
  # The name has to be a subjectAltName: the site->certificate map is built from SANs, and a CN-only
  # certificate leaves the site with "no certificate for mtls.test" at handshake time.
  printf 'subjectAltName=DNS:mtls.test\n' > "$PKI/server.ext"
  openssl x509 -req -in "$PKI/server.csr" -CA "$PKI/ca.crt" -CAkey "$PKI/ca.key" -CAcreateserial \
    -days 30 -extfile "$PKI/server.ext" -out "$PKI/server.crt" 2>/dev/null
  openssl req -newkey rsa:2048 -nodes -keyout "$PKI/client.key" -out "$PKI/client.csr" \
    -subj "/O=lab/CN=bot" 2>/dev/null
  openssl x509 -req -in "$PKI/client.csr" -CA "$PKI/ca.crt" -CAkey "$PKI/ca.key" \
    -days 30 -out "$PKI/client.crt" 2>/dev/null
  openssl req -x509 -newkey rsa:2048 -nodes -keyout "$PKI/foreign.key" -out "$PKI/foreign.crt" \
    -days 30 -subj "/CN=not-vouched" 2>/dev/null
} || { echo "openssl is needed to build the throwaway PKI"; exit 1; }
[ -s "$PKI/client.crt" ] || { echo "the throwaway PKI did not come out"; exit 1; }

# ---------------------------------------------------------------- config
cat > "$CFG" <<YAML
server:
  threads: 2
listen:
  - id: off
    addr: "127.0.0.1:18443"
    tls:
      cert: $PKIR/server.crt
      key: $PKIR/server.key
  - id: ask
    addr: "127.0.0.1:18444"
    tls:
      cert: $PKIR/server.crt
      key: $PKIR/server.key
      client_ca: $PKIR/ca.crt
      client_auth: optional
  - id: must
    addr: "127.0.0.1:18445"
    tls:
      cert: $PKIR/server.crt
      key: $PKIR/server.key
      client_ca: $PKIR/ca.crt
      client_auth: required
upstreams:
  app:
    servers: ["127.0.0.1:$ORIGIN_PORT"]
sites:
  - name: mtls
    listen: [off, ask, must]
    server_names: [mtls.test]
    access_log:
      file: mtls-access.log
    locations:
      - path: /
        upstream: app
YAML

# The mode without a bundle: every certificate would fail to verify, so this has to be a start-up
# error that names both keys rather than a listener nobody can handshake with.
cat > "$BADCFG" <<YAML
listen:
  - id: web
    addr: "127.0.0.1:18446"
    tls:
      cert: $PKIR/server.crt
      key: $PKIR/server.key
      client_auth: required
sites:
  - name: s
    listen: [web]
    server_names: [s.test]
    locations:
      - path: /
        return: {status: 200, body: ok}
YAML
badcheck=$("$BIN" check -c "$BADCFG" 2>&1 || :)
has "check 拒了「要证书但没写信谁」" "$badcheck" "client_ca"

# ---------------------------------------------------------------- run
python3 tmp/echo.py "$ORIGIN_PORT" app > tmp/mtls-origin.log 2>&1 &
ORIGIN=$!
"$BIN" run -c "$CFG" > "$ERRLOG" 2>&1 &
PROXY=$!
cleanup() { kill "$PROXY" "$ORIGIN" 2>/dev/null; wait "$PROXY" "$ORIGIN" 2>/dev/null; }
trap cleanup EXIT
for _ in $(seq 50); do
  # SNI has to be the name the certificate carries, otherwise the probe never gets a certificate.
  curl -sk -o /dev/null --max-time 2 --resolve "mtls.test:18443:127.0.0.1" \
    "https://mtls.test:18443/ready" && break
  sleep 0.2
done

# The access writer flushes on a timer, so poll for the line a request just made. Each check asks
# for a path of its own, which is what makes the line identifiable.
log_line() { # log_line PATH -> newest access line mentioning PATH
  local line=""
  for _ in $(seq 40); do
    line=$(grep -a -F "$1 " "$LOG" 2>/dev/null | tail -1 | tr -d '\r')
    [ -n "$line" ] && break
    sleep 0.1
  done
  printf '%s' "$line"
}

# get PORT PATH [curl args...] -> "<status>\n<body>"
get() {
  local port=$1 path=$2; shift 2
  curl -sk --max-time 5 --resolve "mtls.test:$port:127.0.0.1" \
    -w '\n%{http_code}' "https://mtls.test:$port$path" "$@" 2>&1
}
status_of() { printf '%s' "$1" | tail -1; }
body_of()   { printf '%s' "$1" | sed '$d'; }

# ---------------------------------------------------------------- off
r=$(get 18443 /off-plain)
want "off:不要求证书,普通请求照过" "$(status_of "$r")" "200"
b=$(body_of "$r")
want "off:后端看不见任何证书头(dn)" "$(jget "$b" ssl_dn)" "null"
want "off:后端看不见任何证书头(verify)" "$(jget "$b" ssl_vfy)" "null"
has "off:访问行写 mtls=-" "$(log_line /off-plain)" "mtls=-"

r=$(get 18443 /off-forged -H 'X-SSL-Client-DN: forged-by-client')
want "off:这个口没在问,客户端自己写的头原样过去" \
  "$(jget "$(body_of "$r")" ssl_dn)" "forged-by-client"

# ---------------------------------------------------------------- optional
r=$(get 18444 /ask-none)
want "optional:不给证书也服务" "$(status_of "$r")" "200"
b=$(body_of "$r")
want "optional:后端收到 verify=NONE" "$(jget "$b" ssl_vfy)" "NONE"
want "optional:后端没有 dn 可收" "$(jget "$b" ssl_dn)" "null"
has "optional:访问行写 mtls=none" "$(log_line /ask-none)" "mtls=none"

r=$(get 18444 /ask-good --cert "$PKI/client.crt" --key "$PKI/client.key")
want "optional:给了可信证书就服务" "$(status_of "$r")" "200"
b=$(body_of "$r")
want "optional:后端收到真 dn(RFC 2253,最具体在前)" "$(jget "$b" ssl_dn)" "CN=bot,O=lab"
want "optional:后端收到 verify=SUCCESS" "$(jget "$b" ssl_vfy)" "SUCCESS"
has "optional:访问行写 mtls=ok" "$(log_line /ask-good)" "mtls=ok"
has "optional:访问行带引号包住的 dn" "$(log_line /ask-good)" 'mdn="CN=bot,O=lab"'

r=$(get 18444 /ask-foreign --cert "$PKI/foreign.crt" --key "$PKI/foreign.key")
case "$r" in *"http_code"*|*200*) bad "optional:验不过的证书必须死在握手" "$r";;
                 *) ok "optional:验不过的证书必须死在握手";; esac
want "optional:那一发没有访问行" "$(log_line /ask-foreign)" ""

# ---------------------------------------------------------------- required
r=$(get 18445 /must-none)
case "$r" in *200*) bad "required:不给证书必须握手失败" "$r";; *) ok "required:不给证书必须握手失败";; esac
want "required:那一发也没有访问行" "$(log_line /must-none)" ""

r=$(get 18445 /must-good --cert "$PKI/client.crt" --key "$PKI/client.key")
want "required:给了可信证书就服务" "$(status_of "$r")" "200"
want "required:后端收到真 dn" "$(jget "$(body_of "$r")" ssl_dn)" "CN=bot,O=lab"

r=$(get 18445 /must-forged --cert "$PKI/client.crt" --key "$PKI/client.key" \
      -H 'X-SSL-Client-DN: forged-by-client')
want "required:客户端伪造的 dn 被换成网关那一份" \
  "$(jget "$(body_of "$r")" ssl_dn)" "CN=bot,O=lab"
count=$(jget "$(body_of "$r")" names | tr ',' '\n' | grep -ci 'x-ssl-client-dn')
want "required:后端只收到一份 dn 头" "$count" "1"

# h2 on the same listener: the certificate is a connection thing, so every stream reads the same one.
r=$(get 18445 /must-h2 --http2 --cert "$PKI/client.crt" --key "$PKI/client.key")
want "required:h2 上照样带着 dn" "$(jget "$(body_of "$r")" ssl_dn)" "CN=bot,O=lab"
has "required:那一发确实走了 h2" "$(log_line /must-h2)" 'HTTP/2.0"'

# Two connections in a row: a resumed handshake would not ask again, and this listener issues no
# tickets and keeps no server-side session cache, so there is nothing to resume -- both connections
# must carry the identity rather than the second one riding in anonymous.
r=$(get 18445 /must-reuse --cert "$PKI/client.crt" --key "$PKI/client.key")
want "required:第二条连接仍然是问出来的" \
  "$(jget "$(body_of "$r")" ssl_dn)" "CN=bot,O=lab"

printf '\n%d 项断言,%d 过 / %d 红\n' "$pass" "$pass" "${#fails[@]}"
for f in ${fails[@]+"${fails[@]}"}; do printf '  - %s\n' "$f"; done
[ "${#fails[@]}" -eq 0 ]
