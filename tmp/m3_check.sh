#!/usr/bin/env bash
# End-to-end check for the Admin API: authentication, optimistic locking, validate-before-write,
# the shared reload path with SIGHUP, rollback, audit log, status view.
# Run from the project root: ./tmp/m3_check.sh
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=target/debug/orbweb
CFG=tmp/m3-live.yaml
BASE=http://127.0.0.1:18081
ADMIN=http://127.0.0.1:18088
AUTH='Authorization: Bearer m3token'
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }

req() { # req HOST PATH -> "<status>\n<body>"
  local code
  code=$(curl -sS -m 10 -H "Host: $1" -o /tmp/m3_req -w '%{http_code}' "$BASE$2" 2>/dev/null)
  printf '%s\n%s' "$code" "$(cat /tmp/m3_req)"
}
api() { # api METHOD PATH [BODY] [HEADER ...] -> "<status>\n<body>"
  local m=$1 p=$2 body='' extra=()
  [ $# -ge 3 ] && body=$3
  [ $# -ge 4 ] && extra=("${@:4}")
  local args=(-sS -m 10 -X "$m" -o /tmp/m3_api -w '%{http_code}')
  [ -n "$body" ] && args+=(--data-binary "$body")
  # The default token is only added when the call did not bring its own `Authorization`,
  # otherwise curl sends two of them and the server sees the good one first.
  local authed=no
  for h in "${extra[@]+"${extra[@]}"}"; do
    case "$h" in [Aa]uthorization:*) authed=yes ;; esac
    args+=(-H "$h")
  done
  [ "$authed" = no ] && args+=(-H "$AUTH")
  local code
  code=$(curl "${args[@]}" "$ADMIN$p" 2>/dev/null)
  printf '%s\n%s' "$code" "$(cat /tmp/m3_api)"
}
# Both read the "<status>\n<body>" a request or api call printed.
code_of() { head -1; }
body_of() { tail -n +2; }
field() { jq -r "$1" 2>/dev/null; }

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${E1:-}" ] && kill "$E1" 2>/dev/null
  [ -n "${E2:-}" ] && kill "$E2" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

# Start from the committed baseline every run: the API writes the live copy.
cp tmp/m3.yaml $CFG
rm -rf tmp/m3-live.d
cp -R tmp/m3.d tmp/m3-live.d
rm -f tmp/m3-audit.log tmp/m3-error.log tmp/m3-run.log
python3 tmp/echo.py 19101 a1 >/dev/null 2>&1 & E1=$!
python3 tmp/echo.py 19102 a2 >/dev/null 2>&1 & E2=$!
sleep 1

# --- configuration validation ------------------------------------------------
[ "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" = 0 ] \
  && ok "check accepts $CFG" || bad "check accepts $CFG" "non-zero exit"
printf 'server:\n  admin:\n    listen: nope\n' > tmp/m3-bad1.yaml
$BIN check -c tmp/m3-bad1.yaml 2>&1 | grep -q 'numeric IP:port' \
  && ok "check rejects a non-numeric admin listen" || bad "check rejects a non-numeric admin listen" "$(cat /tmp/m3_api)"
printf 'server:\n  admin:\n    listen: 127.0.0.1:18081\nlisten:\n  - id: web\n    addr: 127.0.0.1:18081\nsites: []\n' > tmp/m3-bad2.yaml
$BIN check -c tmp/m3-bad2.yaml 2>&1 | grep -q 'already bound by listen' \
  && ok "check rejects an admin port a listener already has" || bad "check rejects an admin port a listener already has" "$($BIN check -c tmp/m3-bad2.yaml 2>&1 | head -3)"
printf 'server:\n  admin:\n    token:\n    listen: 127.0.0.1:18088\n' > tmp/m3-warn.yaml
$BIN check -c tmp/m3-warn.yaml 2>&1 | grep -q 'no .token.' \
  && ok "check warns when the admin api has no token" || bad "check warns when the admin api has no token" "$($BIN check -c tmp/m3-warn.yaml 2>&1 | head -3)"
printf 'server:\n  admin:\n    listens: 127.0.0.1:18088\n' > tmp/m3-bad3.yaml
[ "$($BIN check -c tmp/m3-bad3.yaml >/dev/null 2>&1; echo $?)" != 0 ] \
  && ok "check rejects an unknown admin key" || bad "check rejects an unknown admin key" "exit 0"

# --- off unless configured ---------------------------------------------------
python3 - <<'PY'
import re
s = open('tmp/m3.yaml').read()
open('tmp/m3-off.yaml', 'w').write(re.sub(r'  admin:\n(?:    .*\n)+', '', s))
PY
$BIN run -c tmp/m3-off.yaml > tmp/m3-off.log 2>&1 & OFF=$!
sleep 3
curl -sS -m 3 -o /dev/null http://127.0.0.1:18088/status 2>/dev/null \
  && bad "no admin port without server.admin" "18088 answered" || ok "no admin port without server.admin"
kill "$OFF" 2>/dev/null; wait "$OFF" 2>/dev/null

# --- start with the admin api ------------------------------------------------
$BIN run -c $CFG > tmp/m3-run.log 2>&1 & ORB=$!
for _ in $(seq 30); do
  curl -sS -m 2 -o /dev/null "$BASE/" 2>/dev/null && curl -sS -m 2 -o /dev/null "$ADMIN/healthz" 2>/dev/null && break
  sleep 0.5
done
has "proxy serves the baseline site" "$(req one.test /)" '"backend": "a1"'

# --- authentication ----------------------------------------------------------
want "GET /healthz needs no token" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/healthz" 2>/dev/null)" "200"
want "GET /status without a token is 401" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/status" 2>/dev/null)" "401"
want "a wrong token is 401" "$(api GET /status '' 'Authorization: Bearer nope' | code_of)" "401"
want "the bare token without the scheme is 401" "$(api GET /status '' 'Authorization: m3token' | code_of)" "401"
want "GET /status with the token is 200" "$(api GET /status '' | code_of)" "200"
want "GET /certs with the token is 200" "$(api GET /certs '' | code_of)" "200"
want "GET /certs without a token is 401" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/certs" 2>/dev/null)" "401"
# No TLS listener in this configuration, so SNI has nothing to offer and says so rather than
# pretending there is a certificate somewhere.
has "GET /certs is an empty store, not a guess" "$(api GET /certs '' | body_of)" '"certificates":[]'
has "status names the configuration file" "$(api GET /status '' | body_of)" "m3-live.yaml"
has "status lists the upstream" "$(api GET /status '' | body_of)" '"name":"app-a"'
want "status starts with nothing marked down" "$(api GET /status '' | field '[.upstreams[].backends[]|select(.marked_down)|.addr]|length')" "0"
want "status reports the live version" "$(api GET /status '' | field .version)" "1"

# --- read the configuration --------------------------------------------------
etag=$(curl -sS -m 5 -D - -o /tmp/m3_cfg -H "$AUTH" "$ADMIN/config" 2>/dev/null | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')
want "GET /config is tagged with the version" "$etag" '"1"'
has "GET /config returns the entry file" "$(cat /tmp/m3_cfg)" 'admin:'
want "GET /config returns the whole file" "$(wc -l < /tmp/m3_cfg | tr -d ' ')" "$(wc -l < $CFG | tr -d ' ')"

# --- POST /check validates without applying ----------------------------------
want "POST /check rejects a broken body" "$(api POST /check 'server: [1,2]' | code_of)" "422"
has "POST /check says what is wrong" "$(api POST /check 'server: [1,2]' | body_of)" 'server'
two=$(printf '%s\n  - name: two\n    server_names: [two.test]\n    listen: [web]\n    locations:\n      - path: /\n        upstream: app-b\n' "$(cat $CFG)")
want "POST /check accepts a new site" "$(api POST /check "$two" | code_of)" "200"
want "the checked site is not live yet" "$(req two.test / | code_of)" "404"
want "POST /check did not touch the file" "$(grep -c 'two.test' $CFG)" "0"
has "a bad site is refused by name" "$(api POST /check "$(printf '%s\n  - name: bad\n    server_names: [bad.test]\n    listen: [web]\n    locations:\n      - path: /\n        upstream: nosuch\n' "$(cat $CFG)")" | body_of)" "nosuch"

# --- PUT /config with optimistic locking -------------------------------------
want "PUT /config without If-Match is 412" "$(api PUT /config "$two" | code_of)" "412"
want "PUT /config with a stale version is 412" "$(api PUT /config "$two" 'If-Match: "99"' | code_of)" "412"
r=$(api PUT /config "$two" 'If-Match: "1"' 'X-Orbweb-Actor: alice')
want "PUT /config with the current version is 200" "$(printf '%s' "$r" | code_of)" "200"
want "the response carries the new version" "$(printf '%s' "$r" | field .version)" "2"
has "the new site serves" "$(req two.test /)" '"backend": "a2"'
has "the old site still serves" "$(req one.test /)" '"backend": "a1"'
has "the file on disk was rewritten" "$(cat $CFG)" 'two.test'
want "GET /config is re-tagged" "$(curl -sS -m 5 -D - -o /dev/null -H "$AUTH" "$ADMIN/config" 2>/dev/null | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')" '"2"'
want "a stale If-Match is now refused" "$(api PUT /config "$two" 'If-Match: "1"' | code_of)" "412"
has "the audit log names the actor" "$(cat tmp/m3-audit.log)" '"actor":"alice"'
want "the audit log has one line per change" "$(wc -l < tmp/m3-audit.log | tr -d ' ')" "1"

# --- a structural change is refused, and the file is left alone --------------
before=$(cat $CFG)
three=$(printf '%s' "$two" | sed 's/^  threads: 2$/  threads: 3/')
r=$(api PUT /config "$three" 'If-Match: "2"')
want "PUT /config with a structural change is 409" "$(printf '%s' "$r" | code_of)" "409"
has "the refusal names the part" "$(printf '%s' "$r" | body_of)" 'server'
want "the file was not rewritten by a refused change" "$(cat $CFG)" "$before"
want "the version did not move" "$(api GET /status '' | field .version)" "2"

# --- the API and SIGHUP share one reload path --------------------------------
python3 - <<'PY'
s = open('tmp/m3-live.yaml').read()
s += '  - name: three\n    server_names: [three.test]\n    listen: [web]\n    locations:\n      - path: /\n        upstream: app-b\n'
open('tmp/m3-live.yaml', 'w').write(s)
PY
want "POST /reload applies an out-of-band edit" "$(api POST /reload '' 'X-Orbweb-Actor: bob' | code_of)" "200"
has "the reloaded site serves" "$(req three.test /)" '"backend": "a2"'
want "reload bumped the version" "$(api GET /status '' | field .version)" "3"
has "the reload is audited as the file path" "$(tail -1 tmp/m3-audit.log)" '"from_file":true'
has "the reload audit names the actor" "$(tail -1 tmp/m3-audit.log)" '"actor":"bob"'
python3 - <<'PY'
import re
s = open('tmp/m3-live.yaml').read()
open('tmp/m3-live.yaml', 'w').write(re.sub(r'\n  - name: three\n(?:.*\n)*?(?=  - name: |\Z)', '\n', s))
PY
[ "$($BIN reload -c $CFG >/dev/null 2>&1; echo $?)" = 0 ] \
  && ok "orbweb reload still exits 0" || bad "orbweb reload still exits 0" "non-zero exit"
sleep 1
want "SIGHUP applied the removal" "$(req three.test / | code_of)" "404"
has "SIGHUP is audited too" "$(cat tmp/m3-audit.log)" '"actor":"sighup"'

# --- rollback ----------------------------------------------------------------
want "history lists what was accepted" "$(api GET /config/history '' | field '.available|join(",")')" "1,2,3,4"
want "history names the current version" "$(api GET /config/history '' | field .current)" "4"
want "rolling back to 1 is accepted" "$(api POST /config/rollback '{"version": 1}' 'Content-Type: application/json' | code_of)" "200"
want "the rolled-back site is gone" "$(req two.test / | code_of)" "404"
has "the baseline site survives a rollback" "$(req one.test /)" '"backend": "a1"'
want "rollback bumps the version instead of rewinding" "$(api GET /status '' | field .version)" "5"
has "the file now holds the old text" "$(cat $CFG)" 'threads: 2'
want "an unknown version is 404" "$(api POST /config/rollback '{"version": 99}' 'Content-Type: application/json' | code_of)" "404"
want "a malformed body is 400" "$(api POST /config/rollback 'nonsense' 'Content-Type: application/json' | code_of)" "400"

# --- the status view sees a dead backend -------------------------------------
req dead.test / >/dev/null
want "a dead upstream answers 502" "$(req dead.test / | code_of)" "502"
want "the dead backend is marked down" "$(api GET /status '' | field '[.upstreams[]|select(.name=="dead").backends[].marked_down]|@csv')" "true"
want "the live backends are not marked" "$(api GET /status '' | field '[.upstreams[]|select(.name=="app-a").backends[].marked_down]|@csv')" "false"

# --- the api cannot leave a broken configuration behind ----------------------
want "PUT /config rejects an unusable site" "$(api PUT /config "$(printf '%s\n  - name: broken\n    server_names: [broken.test]\n    listen: [web]\n    locations:\n      - path: /\n        upstream: nosuch\n' "$(cat $CFG)")" 'If-Match: "5"' | code_of)" "422"
has "the proxy kept serving through the refusal" "$(req one.test /)" '"backend": "a1"'
want "the refused text is not on disk" "$(grep -c 'broken.test' $CFG)" "0"

# --- a reload moves a pool to different backends -----------------------------
# The pool set, a pool's algorithm and its active health check belong to services built at
# start-up; membership and the per-request options do not. Changing `servers:` has to move
# traffic without a restart, and without the listener noticing.
has "the pool starts on the first backend" "$(req one.test /)" '"backend": "a1"'
moved=$(sed 's|    servers: \["127.0.0.1:19101"\]|    servers: ["127.0.0.1:19102"]|' "$CFG")
r=$(api PUT /config "$moved" 'If-Match: "5"')
want "changing servers: is not a structural change" "$(printf '%s' "$r" | code_of)" "200"
# The refresh runs on the runtime rather than inside the reload call, so give it a moment.
sleep 0.3
has "the same pool now serves the new backend" "$(req one.test /)" '"backend": "a2"'
want "the status view follows the pool" \
  "$(api GET /status '' | field '[.upstreams[]|select(.name=="app-a").backends[].addr]|join(",")')" \
  "127.0.0.1:19102"
has "the old backend is gone from the pool" "$(req one.test /)" '"backend": "a2"'
# The parts a live pool cannot take are still refused, by name.
algo=$(python3 -c "
s = open('tmp/m3-live.yaml').read()
print(s.replace('  app-a:', '  app-a:\n    algorithm: random', 1), end='')
")
r=$(api PUT /config "$algo" 'If-Match: "6"')
want "changing the algorithm is still structural" "$(printf '%s' "$r" | code_of)" "409"
has "and it names the pool" "$(printf '%s' "$r" | body_of)" 'upstream `app-a`'
probe=$(python3 -c "
s = open('tmp/m3-live.yaml').read()
print(s.replace('  app-a:', '  app-a:\n    health_check:\n      path: /', 1), end='')
")
want "adding a health check is structural too" \
  "$(api PUT /config "$probe" 'If-Match: "6"' | code_of)" "409"
has "the refused pool is untouched" "$(req one.test /)" '"backend": "a2"'

# --- one site, read and written on its own -----------------------------------
# The whole-file PUT works, but a UI editing one site should not have to hold the whole file:
# these two endpoints replace exactly one entry of `sites:` and leave the rest of the file,
# comments included, byte for byte as it was.
ver=$(api GET /status '' | field .version)
r=$(api GET /sites/one)
want "GET /sites/{name} returns the site" "$(printf '%s' "$r" | code_of)" "200"
has "as the file's own entry" "$(printf '%s' "$r" | body_of)" "- name: one"
has "and it says which file it came from" \
  "$(curl -sS -m 10 -D - -o /dev/null -H "$AUTH" "$ADMIN/sites/one" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]')" \
  'x-orbweb-file: tmp/m3-live.yaml'
want "a stale If-Match is refused on a site too" \
  "$(api PUT /sites/one 'name: one' "If-Match: \"99\"" | code_of)" "412"
want "an unknown site is 404, naming the files it searched" \
  "$(api PUT /sites/nosuch 'name: nosuch' 'If-Match: *' | code_of)" "404"
has "  with the file list in the message" "$(api PUT /sites/nosuch 'name: nosuch' 'If-Match: *' | body_of)" 'm3-live.yaml'
want "a body naming another site is refused, not a rename" \
  "$(api PUT /sites/one 'name: other' "If-Match: \"$ver\"" | code_of)" "422"

edited='name: one
server_names: [one.test, alias.test]
listen: [web]
locations:
  - path: /
    upstream: app-a
'
r=$(api PUT /sites/one "$edited" "If-Match: $ver")
want "PUT /sites/{name} applies" "$(printf '%s' "$r" | code_of)" "200"
want "and answers with the version it wrote" "$(printf '%s' "$r" | field .version)" "$((ver + 1))"
ver=$((ver + 1))
want "the site answers on its new name" "$(req alias.test / | code_of)" "200"
has "the rewritten entry is what the file says" "$(api GET /sites/one | body_of)" 'alias.test'
has "the other site is still there" "$(grep -c 'name: gone' $CFG)" "1"
has "and the file's own comments survived" "$(grep -c '# Nothing listens here' $CFG)" "1"

# --- backends, without a YAML editor -----------------------------------------
# `PUT /upstreams/{name}/servers` is the "take this backend out" button: same file-first rule,
# and the same refusal semantics as any other write.
want "an empty pool is refused before anything moves" \
  "$(api PUT /upstreams/app-a/servers '{"servers":[]}' 'Content-Type: application/json' "If-Match: $ver" | code_of)" "422"
want "an unknown pool is 404" \
  "$(api PUT /upstreams/nosuch/servers '{"servers":["127.0.0.1:19101"]}' 'Content-Type: application/json' 'If-Match: *' | code_of)" "404"
want "and a write needs the version like every other write" \
  "$(api PUT /upstreams/app-a/servers '{"servers":["127.0.0.1:19101"]}' 'Content-Type: application/json' 'If-Match: "1"' | code_of)" "412"
r=$(api PUT /upstreams/app-a/servers '{"servers":["127.0.0.1:19101",{"addr":"127.0.0.1:19102","weight":2}]}' 'Content-Type: application/json' "If-Match: $ver")
want "PUT /upstreams/{name}/servers applies" "$(printf '%s' "$r" | code_of)" "200"
want "and reports the pool it wrote" "$(printf '%s' "$r" | field '.servers|join(",")')" "127.0.0.1:19101,127.0.0.1:19102"
sleep 0.3
want "the status view shows both backends" \
  "$(api GET /status '' | field '[.upstreams[]|select(.name=="app-a").backends[].addr]|join(",")')" \
  "127.0.0.1:19101,127.0.0.1:19102"
has "the file holds the list in block form" "$(sed -n '/^  app-a:/,/^  app-b:/p' $CFG)" '- "127.0.0.1:19101"'
has "with the weight written out" "$(sed -n '/^  app-a:/,/^  app-b:/p' $CFG)" 'weight: 2'
has "and the neighbouring pool untouched" "$(grep -c 'servers: \["127.0.0.1:19102"\]' $CFG)" "1"
# Both echo backends answer, so a weighted pool has to reach both of them.
seen=$(for _ in 1 2 3 4 5 6; do req one.test / | grep -o '"backend": "a[12]"'; done | sed 's/.*"\(a[12]\)".*/\1/' | sort -u | tr '\n' ' ')
want "both backends serve" "$seen" "a1 a2 "

ver=$(api GET /status '' | field .version)
want "an address the configuration rejects is refused" \
  "$(api PUT /upstreams/app-a/servers '{"servers":["not-an-address:"]}' 'Content-Type: application/json' "If-Match: $ver" | code_of)" "422"
want "and the refused text is not left on disk" \
  "$(grep -c 'not-an-address' $CFG)" "0"
want "the pool is still the one that applied" \
  "$(api GET /status '' | field '[.upstreams[]|select(.name=="app-a").backends[].addr]|join(",")')" \
  "127.0.0.1:19101,127.0.0.1:19102"

# --- who the audit log blames -------------------------------------------------
# The last accepted change was `PUT /upstreams/app-a/servers`: it went through the file, but a
# person made it over the API. `from_file` is the field that separates that from an edit someone
# made in an editor, so it has to say false.
has "an API edit of a file is audited as an API edit" "$(tail -1 tmp/m3-audit.log)" '"from_file":false'

# --- rotating the admin token over the API ------------------------------------
# The address, the token and the audit path are read once when the admin service is built: the
# write has to be refused and name what needs a new process, not answered with a 200 that leaves
# the old token in place.
rotated=$(api GET /config '' | body_of | sed 's/token: m3token/token: rotatedtoken/')
want "PUT /config with a new admin token is refused" \
  "$(api PUT /config "$rotated" "If-Match: $ver" | code_of)" "409"
has "and the refusal names server.admin" \
  "$(api PUT /config "$rotated" "If-Match: $ver" | body_of)" 'server.admin'
want "the old token still authenticates" "$(api GET /status '' | code_of)" "200"
want "and the refused write left no version behind" \
  "$(api GET /status '' | field .version)" "$ver"

# --- an entry that lives in an included fragment ------------------------------
# `PUT /sites/{name}` writes the file that defines the site. When that is a fragment, the write
# lands in a file a `SIGHUP` may be reading at the same moment, and a rejected write has to put the
# previous text back -- neither is exercised by the entry-file path, which validates through a
# probe file first.
want "the site in the fragment serves" "$(req frag.test / | body_of)" "from the fragment"
has "GET /sites names the fragment as its file" \
  "$(curl -sS -m 10 -D - -o /dev/null -H "$AUTH" "$ADMIN/sites/frag" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]')" \
  'x-orbweb-file: tmp/m3-live.d/10-site.yaml'
ver=$(api GET /status '' | field .version)
frag='name: frag
server_names: [frag.test]
listen: [web]
locations:
  - path: /
    return:
      status: 200
      body: "fragment rewritten\n"
'
want "PUT /sites on a fragment site applies" \
  "$(api PUT /sites/frag "$frag" "If-Match: $ver" | code_of)" "200"
want "and the site answers with the new body" "$(req frag.test / | body_of)" "fragment rewritten"
want "the entry file was not touched" "$(grep -c 'name: frag' $CFG)" "0"
want "and the fragment holds exactly one definition" \
  "$(grep -c 'name: frag' tmp/m3-live.d/10-site.yaml)" "1"
ver=$(api GET /status '' | field .version)
want "a fragment edit the configuration rejects is refused" \
  "$(api PUT /sites/frag "$(printf '%s' "$frag" | sed 's/listen: \[web\]/listen: [nosuch]/')" "If-Match: $ver" | code_of)" \
  "422"
want "the fragment was put back, so the site still serves" \
  "$(req frag.test / | body_of)" "fragment rewritten"
want "with no leftover of the rejected text" \
  "$(grep -c 'nosuch' tmp/m3-live.d/10-site.yaml)" "0"

# The race itself: a `SIGHUP` landing in the middle of a fragment write used to read a half-written
# file, and the write used to be renamed over whatever the reload had left. Both paths take the same
# lock now, so what is on disk afterwards is always a whole configuration.
for i in 1 2 3 4 5 6; do
  body=$(printf '%s' "$frag" | sed "s/fragment rewritten/rewritten $i/")
  api PUT /sites/frag "$body" 'If-Match: *' >/dev/null & writer=$!
  kill -HUP "$ORB" 2>/dev/null
  wait "$writer"
done
want "a fragment write racing SIGHUP leaves a file that parses" \
  "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" "0"
want "and exactly one definition of the site" \
  "$(grep -c 'name: frag' tmp/m3-live.d/10-site.yaml)" "1"
want "and the site still serves" "$(req frag.test / | code_of)" "200"

# --- a `servers:` list an editor wrapped across lines -------------------------
# What `yq -i` writes once a pool gets long. The endpoint has to replace the whole value, not just
# its opening line, or the rest of the sequence is left under the new block and the file stops
# parsing on the next read.
ver=$(api GET /status '' | field .version)
want "PUT /upstreams on that shape is accepted" \
  "$(api PUT /upstreams/flowed/servers '{"servers":["127.0.0.1:19101"]}' 'Content-Type: application/json' "If-Match: $ver" | code_of)" \
  "200"
want "the file still parses" \
  "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" "0"
want "and no orphan line of the old sequence is left" \
  "$(grep -cE '^[[:space:]]*(\]|"127\.0\.0\.1)' $CFG)" "0"
want "the pool is the one the endpoint wrote" \
  "$(api GET /status '' | field '[.upstreams[]|select(.name=="flowed").backends[].addr]|join(",")')" \
  "127.0.0.1:19101"

# --- an edit made in an editor that nobody has applied ------------------------
# The version only moves when something is applied, so `If-Match` on the number alone cannot see a
# hand edit sitting on disk unapplied (`watch_config` is off here). Writing over it would delete it
# and answer 200, which is the accident the endpoint exists to prevent.
current=$(api GET /config '' | body_of)
printf '%s\n# a hand edit, not applied yet\n' "$current" > "$CFG"
ver=$(api GET /status '' | field .version)
over=$(printf '%s\n# written over the hand edit\n' "$current")
want "a write over an unapplied hand edit is refused" \
  "$(api PUT /config "$over" "If-Match: $ver" | code_of)" "412"
has "and the refusal says the files moved" \
  "$(api PUT /config "$over" "If-Match: $ver" | body_of)" "on disk changed since version"
want "the hand edit is still in the file" \
  "$(grep -c 'a hand edit, not applied yet' $CFG)" "1"
want "POST /reload takes it" "$(api POST /reload '' | code_of)" "200"
want "and the running config is the hand-edited one" \
  "$(api GET /config '' | body_of | grep -c 'a hand edit, not applied yet')" "1"
want "the same write goes through once the file has been applied" \
  "$(api PUT /config "$over" "If-Match: $(api GET /status '' | field .version)" | code_of)" "200"

# --- what a write does to the file it replaces --------------------------------
# A configuration carrying the admin token is often 0600, and an entry file is often a symlink into
# a Salt/nix tree. Renaming a fresh file over it would fix the mode at 0644 and detach the link:
# the manager keeps writing the target, orbweb keeps reading its own copy, and nothing says so.
mv "$CFG" tmp/m3-live-target.yaml
ln -s m3-live-target.yaml "$CFG"
chmod 600 tmp/m3-live-target.yaml
current=$(printf '%s\n# written through the link\n' "$(api GET /config '' | body_of)")
want "POST /reload reads the file behind the link" "$(api POST /reload '' | code_of)" "200"
want "a write through a symlinked entry file is accepted" \
  "$(api PUT /config "$current" "If-Match: $(api GET /status '' | field .version)" | code_of)" "200"
[ -L "$CFG" ] && ok "the entry file is still a symlink" || bad "the entry file is still a symlink" "$(ls -l "$CFG")"
want "and the text landed in the file the link points at" \
  "$(grep -c 'written through the link' tmp/m3-live-target.yaml)" "1"
want "the 0600 mode of a token-bearing config survives the write" \
  "$(stat -f %Lp tmp/m3-live-target.yaml)" "600"

kill "$ORB" 2>/dev/null; wait "$ORB" 2>/dev/null
grep -q 'admin api on http://127.0.0.1:18088' tmp/m3-run.log \
  && ok "start-up logs the admin address" || bad "start-up logs the admin address" "$(grep -c admin tmp/m3-run.log)"

echo
if [ "${#fails[@]}" -eq 0 ]; then
  printf '%d checks passed, 0 failed\n' "$pass"
else
  printf '%d passed, %d failed:\n' "$pass" "${#fails[@]}"
  for f in "${fails[@]}"; do printf '  - %s\n' "$f"; done
  exit 1
fi
