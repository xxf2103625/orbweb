#!/usr/bin/env bash
# End-to-end check for the Admin API: authentication, optimistic locking, validate-before-write,
# the shared reload path with SIGHUP, rollback, audit log, status view.
# Run from the project root: ./tmp/m3_check.sh
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/m3-live.yaml
BASE=http://127.0.0.1:18081
ADMIN=http://127.0.0.1:18088
PW=m3-super-secret-pass
AUTH="Authorization: Bearer $PW"
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }
hasnt() { case "$2" in *"$3"*) bad "$1" "found '$3' in: $2";; *) ok "$1";; esac; }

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
  # The default password is only added when the call did not bring its own `Authorization`,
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
  [ -n "${FRONT_PID:-}" ] && kill "$FRONT_PID" 2>/dev/null
  [ -n "${NOUI:-}" ] && kill "$NOUI" 2>/dev/null
  [ -n "${UD:-}" ] && kill "$UD" 2>/dev/null
  [ -n "${DUP:-}" ] && kill "$DUP" 2>/dev/null
  [ -n "${ALP:-}" ] && kill "$ALP" 2>/dev/null
  [ -n "${AC:-}" ] && kill "$AC" 2>/dev/null
  [ -n "${E1:-}" ] && kill "$E1" 2>/dev/null
  [ -n "${E2:-}" ] && kill "$E2" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

# Start from the committed baseline every run: the API writes the live copy. `rm -f` first because
# the symlink test below leaves the live copy as a link, and `cp` would write through it.
rm -f $CFG tmp/m3-live-target.yaml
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
printf 'server:\n  admin:\n    password: ""\n    listen: 127.0.0.1:18088\n' > tmp/m3-pw-empty.yaml
has "check refuses an empty \`password\` and names what dropping the key does" \
  "$($BIN check -c tmp/m3-pw-empty.yaml 2>&1)" \
  "is empty; drop the key to have a random one generated at start-up"
printf 'server:\n  admin:\n    listens: 127.0.0.1:18088\n' > tmp/m3-bad3.yaml
[ "$($BIN check -c tmp/m3-bad3.yaml >/dev/null 2>&1; echo $?)" != 0 ] \
  && ok "check rejects an unknown admin key" || bad "check rejects an unknown admin key" "exit 0"
# A configuration that is otherwise valid, so the only thing a `check` answer can be about is the
# admin block handed to the helper.
admin_cfg() { # admin_cfg <admin lines with their indentation> <file>
  printf 'server:\n  admin:\n%b\nlisten:\n  - id: web\n    addr: 127.0.0.1:18099\nsites:\n  - name: s\n    server_names: [s.test]\n    listen: [web]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: "x\\n"\n' "$1" > "$2"
}
admin_cfg '    listen: unix:tmp/orbweb_check.sock\n    password: socket-pass-1' tmp/m3-uds-ok.yaml
want "check accepts a unix admin socket" \
  "$($BIN check -c tmp/m3-uds-ok.yaml >/dev/null 2>&1; echo $?)" "0"
admin_cfg '    listen: "unix:"' tmp/m3-uds-empty.yaml
has "check rejects \`unix:\` with no path behind it" \
  "$($BIN check -c tmp/m3-uds-empty.yaml 2>&1)" "no path behind it"
admin_cfg '    listen: 127.0.0.1:18099\n    allow: [10.0.0.0/8, nope]' tmp/m3-allow-bad.yaml
has "check rejects an \`allow\` entry that is not an address or a block" \
  "$($BIN check -c tmp/m3-allow-bad.yaml 2>&1)" "is not an IP address"
printf 'listen:\n  - id: web\n    addr: 127.0.0.1:18090\nsites:\n  - name: app\n    server_names: [app.test]\n    listen: [web]\n    access:\n      - allow: 10.0.0/8\n' > tmp/m3-access-bad.yaml
# 这一句此前零可执行覆盖(只有 `docs/03` 举了整例),而它是 `access:` 写错时唯一的那句话。
has "check names the whole sentence for an \`access\` value that is neither an address, a block nor \`all\`" \
  "$($BIN check -c tmp/m3-access-bad.yaml 2>&1)" \
  'site `app`: `access` value `10.0.0/8` is not an IP, a CIDR like 10.0.0.0/8, or `all`'
admin_cfg '    listen: 127.0.0.1:18099\n    password: ten-chars' tmp/m3-pw-short.yaml
has "check warns about a hand-written password shorter than a generated one" \
  "$($BIN check -c tmp/m3-pw-short.yaml 2>&1)" \
  "\`password\` is only 9 characters; a generated one is 24"
admin_cfg '    listen: unix:tmp/orbweb_check.sock\n    password: socket-pass-1\n    allow: [127.0.0.0/8]' tmp/m3-uds-allow.yaml
has "check says an allowlist is not what guards a socket" \
  "$($BIN check -c tmp/m3-uds-allow.yaml 2>&1)" "the socket's own permissions"
# A public bind with a password nobody wrote: refused. The alternative is a generated 24-character
# password facing the internet while `allow` admits every address, so `POST /login` gets guessed at
# by whoever shows up.
admin_cfg '    listen: 0.0.0.0:18080' tmp/m3-pw-public.yaml
has "check refuses a public admin bind with no \`password\` written" \
  "$($BIN check -c tmp/m3-pw-public.yaml 2>&1)" \
  "is not a loopback address and no \`password\` is written here"
admin_cfg '    listen: 0.0.0.0:18080\n    password: public-bind-pass-1' tmp/m3-pw-public-ok.yaml
want "the same public bind passes once the password is written" \
  "$($BIN check -c tmp/m3-pw-public-ok.yaml >/dev/null 2>&1; echo $?)" "0"
admin_cfg '    listen: 127.0.0.1:18080' tmp/m3-pw-loopback.yaml
want "while a loopback bind still generates one" \
  "$($BIN check -c tmp/m3-pw-loopback.yaml >/dev/null 2>&1; echo $?)" "0"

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

# --- the password nobody wrote ------------------------------------------------
# No `password:` in the configuration: the process makes one up, prints it in the console, and keeps
# it next to the configuration file at 0600 so the next start reads the same one back. Everything an
# operator can do with that file -- read it, restart, delete it, corrupt it -- is asserted here,
# because the alternative is finding out during a deploy.
ACCT=tmp/m3-acct
SITE='sites:\n  - name: s\n    server_names: [s.test]\n    listen: [web]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: "x\\n"\n'
rm -rf "$ACCT"; mkdir -p "$ACCT"
printf "server:\n  pid_file: /tmp/orbweb_m3_acct.pid\n  upgrade_sock: /tmp/orbweb_m3_acct.sock\n  admin:\n    listen: 127.0.0.1:18096\nlisten:\n  - id: web\n    addr: 127.0.0.1:18095\n$SITE" > "$ACCT/orbweb.yaml"
$BIN check -c "$ACCT/orbweb.yaml" >/dev/null 2>&1
want "\`check\` does not write the account file" \
  "$([ -e "$ACCT/admin-account.txt" ] && echo yes || echo no)" "no"
$BIN run -c "$ACCT/orbweb.yaml" > "$ACCT/run1.log" 2>&1 & AC=$!
for _ in $(seq 1 40); do [ -e "$ACCT/admin-account.txt" ] && break; sleep 0.25; done
want "the first start writes the account file" \
  "$([ -e "$ACCT/admin-account.txt" ] && echo yes || echo no)" "yes"
want "at mode 600" "$(stat -f %Lp "$ACCT/admin-account.txt")" "600"
want "line 1 names the account" "$(sed -n 1p "$ACCT/admin-account.txt")" "orbweb"
gen=$(sed -n 2p "$ACCT/admin-account.txt")
want "line 2 is the password, 24 characters" "${#gen}" "24"
want "and out of the alphabet without the shapes people confuse" \
  "$(printf '%s' "$gen" | tr -d '23456789abcdefghjkmnpqrstuvwxyAB' | wc -c | tr -d ' ')" "0"
has "the console names the account and shows the password" "$(cat "$ACCT/run1.log")" \
  "管理员账号 orbweb,密码 $gen(随机的,24 位)"
has "and says where it was written and how to rotate it" "$(cat "$ACCT/run1.log")" \
  "已写入 $ACCT/admin-account.txt(权限 600);删掉这个文件再重启就是换一个新密码"
has "the start-up line names the file the password came from" "$(cat "$ACCT/run1.log")" \
  "account orbweb, bearer password required, password generated, written to $ACCT/admin-account.txt"
want "the generated password authenticates a bearer request" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $gen" http://127.0.0.1:18096/status 2>/dev/null)" "200"
want "and logs a browser in" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d "{\"password\":\"$gen\"}" http://127.0.0.1:18096/login 2>/dev/null)" "200"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
$BIN run -c "$ACCT/orbweb.yaml" > "$ACCT/run2.log" 2>&1 & AC=$!
for _ in $(seq 1 40); do curl -sS -m 2 -o /dev/null http://127.0.0.1:18096/healthz 2>/dev/null && break; sleep 0.25; done
has "a second start keeps the same password and says so" "$(cat "$ACCT/run2.log")" \
  "管理员账号 orbweb,密码沿用 $ACCT/admin-account.txt"
want "  and it still authenticates" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $gen" http://127.0.0.1:18096/status 2>/dev/null)" "200"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
rm -f "$ACCT/admin-account.txt"
$BIN run -c "$ACCT/orbweb.yaml" > "$ACCT/run3.log" 2>&1 & AC=$!
for _ in $(seq 1 40); do [ -e "$ACCT/admin-account.txt" ] && break; sleep 0.25; done
rot=$(sed -n 2p "$ACCT/admin-account.txt")
want "deleting the file and restarting mints a different password" \
  "$([ "$rot" != "$gen" ] && echo yes || echo no)" "yes"
want "and the old one is refused" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $gen" http://127.0.0.1:18096/status 2>/dev/null)" "401"
# A file that cannot be read must not stop the process: it mints a new password, says what the read
# said, and overwrites the file. A first line that cannot be an account name is the interesting shape
# -- that is what a hand-edited file does.
printf '# orbweb account\nhunter2\n' > "$ACCT/admin-account.txt"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
$BIN run -c "$ACCT/orbweb.yaml" > "$ACCT/run4.log" 2>&1 & AC=$!
for _ in $(seq 1 40); do curl -sS -m 2 -o /dev/null http://127.0.0.1:18096/healthz 2>/dev/null && break; sleep 0.25; done
has "a first line that is not an account name is replaced, not fatal" "$(cat "$ACCT/run4.log")" \
  "读不出来(第一行不是账号"
want "  and the password it wrote works" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $(sed -n 2p "$ACCT/admin-account.txt")" http://127.0.0.1:18096/status 2>/dev/null)" "200"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
# Line 1 is the account's name, not a label: editing it renames the account, and the name has to come
# back out of the start-up line, `/whoami`, and the login response -- otherwise the file would be
# decoration and the operator's rename would be silently ignored.
pw=$(sed -n 2p "$ACCT/admin-account.txt")
printf 'deploy-bot\n%s\n' "$pw" > "$ACCT/admin-account.txt"
$BIN run -c "$ACCT/orbweb.yaml" > "$ACCT/run6.log" 2>&1 & AC=$!
for _ in $(seq 1 40); do curl -sS -m 2 -o /dev/null http://127.0.0.1:18096/healthz 2>/dev/null && break; sleep 0.25; done
has "the console calls the account by the name the file gives it" "$(cat "$ACCT/run6.log")" \
  "管理员账号 deploy-bot,密码沿用 $ACCT/admin-account.txt"
has "  and so does the start-up line" "$(cat "$ACCT/run6.log")" \
  "account deploy-bot, bearer password required, password read from $ACCT/admin-account.txt"
want "  and so does \`/whoami\` over a bearer password" \
  "$(curl -sS -m 5 -H "Authorization: Bearer $pw" http://127.0.0.1:18096/whoami 2>/dev/null | jq -r .name)" "deploy-bot"
want "  and so does \`POST /login\`, which takes no name of its own" \
  "$(curl -sS -m 5 -X POST -H 'Content-Type: application/json' -d "{\"password\":\"$pw\"}" http://127.0.0.1:18096/login 2>/dev/null | jq -r .name)" "deploy-bot"
has "  and the login is logged under that name" "$(cat "$ACCT/run6.log")" \
  "admin: \`deploy-bot\` logged in from 127.0.0.1"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
# Renaming from the page (`PUT /account`) is the same edit, done while the process runs: the name is a
# label, so it takes effect on the next request, and it has to land in the file or the next start
# silently disagrees with every bookmark and audit row the operator just made.
printf 'deploy-bot\n%s\n' "$pw" > "$ACCT/admin-account.txt"
$BIN run -c "$ACCT/orbweb.yaml" > "$ACCT/run7.log" 2>&1 & AC=$!
for _ in $(seq 1 40); do curl -sS -m 2 -o /dev/null http://127.0.0.1:18096/healthz 2>/dev/null && break; sleep 0.25; done
want "\`PUT /account\` answers 200 and says it persisted" \
  "$(curl -sS -m 5 -X PUT -H "Authorization: Bearer $pw" -H 'Content-Type: application/json' -d '{"name":"ops.admin"}' http://127.0.0.1:18096/account 2>/dev/null | jq -r '[.ok,.persisted]|@csv')" "true,true"
want "  and the very next \`/whoami\` answers to the new name" \
  "$(curl -sS -m 5 -H "Authorization: Bearer $pw" http://127.0.0.1:18096/whoami 2>/dev/null | jq -r .name)" "ops.admin"
want "  and the file's first line follows, so the restart agrees" \
  "$(sed -n 1p "$ACCT/admin-account.txt")" "ops.admin"
want "  a name that is not shaped like one is refused" \
  "$(curl -sS -m 5 -X PUT -H "Authorization: Bearer $pw" -H 'Content-Type: application/json' -d '{"name":"two words"}' -o /dev/null -w '%{http_code}' http://127.0.0.1:18096/account 2>/dev/null)" "422"
has "  with the shape it wanted named" \
  "$(curl -sS -m 5 -X PUT -H "Authorization: Bearer $pw" -H 'Content-Type: application/json' -d '{"account":"x"}' http://127.0.0.1:18096/account 2>/dev/null | jq -r .error)" 'expected `{"name":"<the account name>"}`'
has "  and the rename is in the log" "$(cat "$ACCT/run7.log")" \
  "admin: account renamed from \`deploy-bot\` to \`ops.admin\` over the Admin API"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
$BIN run -c "$ACCT/orbweb.yaml" > "$ACCT/run8.log" 2>&1 & AC=$!
for _ in $(seq 1 40); do curl -sS -m 2 -o /dev/null http://127.0.0.1:18096/healthz 2>/dev/null && break; sleep 0.25; done
has "a restart keeps the name chosen over the API" "$(cat "$ACCT/run8.log")" \
  "account ops.admin, bearer password required, password read from $ACCT/admin-account.txt"
want "  and the password the file holds still authenticates" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $pw" http://127.0.0.1:18096/status 2>/dev/null)" "200"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
# A written password is the answer by itself: nothing is read, and nothing is written.
rm -rf "$ACCT"; mkdir -p "$ACCT"
printf "server:\n  pid_file: /tmp/orbweb_m3_acct.pid\n  upgrade_sock: /tmp/orbweb_m3_acct.sock\n  admin:\n    listen: 127.0.0.1:18096\n    password: pinned-by-hand-12\nlisten:\n  - id: web\n    addr: 127.0.0.1:18095\n$SITE" > "$ACCT/orbweb.yaml"
$BIN run -c "$ACCT/orbweb.yaml" > "$ACCT/run5.log" 2>&1 & AC=$!
for _ in $(seq 1 40); do curl -sS -m 2 -o /dev/null http://127.0.0.1:18096/healthz 2>/dev/null && break; sleep 0.25; done
has "a written password says where it came from" "$(cat "$ACCT/run5.log")" \
  "管理员账号 orbweb,密码来自配置 server.admin.password(不写文件)"
want "  and no account file appears" \
  "$([ -e "$ACCT/admin-account.txt" ] && echo yes || echo no)" "no"
want "  and it is the password that answers" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Authorization: Bearer pinned-by-hand-12' http://127.0.0.1:18096/status 2>/dev/null)" "200"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
rm -rf "$ACCT"

# One site on two listeners is one site. `listeners[].sites` is per listener by design, and the page's
# header adds those up -- which is how "3 站点" turned into "6 站点" once every site had plain and TLS
# on. `/status` answers both numbers so the page cannot get it wrong by arithmetic.
rm -rf tmp/m3-twolist; mkdir -p tmp/m3-twolist
printf "server:\n  pid_file: /tmp/orbweb_m3_two.pid\n  upgrade_sock: /tmp/orbweb_m3_two.sock\n  admin:\n    listen: 127.0.0.1:18096\n    password: two-listener-pass-1\nlisten:\n  - id: web\n    addr: 127.0.0.1:18095\n  - id: web2\n    addr: 127.0.0.1:18093\nsites:\n  - name: s\n    server_names: [s.test]\n    listen: [web, web2]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: \"x\\n\"\n" > tmp/m3-twolist/orbweb.yaml
$BIN run -c tmp/m3-twolist/orbweb.yaml > tmp/m3-twolist/run.log 2>&1 & AC=$!
for _ in $(seq 1 40); do curl -sS -m 2 -o /dev/null http://127.0.0.1:18096/healthz 2>/dev/null && break; sleep 0.25; done
two=$(curl -sS -m 5 -H "Authorization: Bearer two-listener-pass-1" http://127.0.0.1:18096/status 2>/dev/null)
want "one site on two listeners is counted twice per listener" \
  "$(echo "$two" | jq '[.listeners[].sites]|add')" "2"
want "and every plain listener says it is not TLS" \
  "$(echo "$two" | jq -r '[.listeners[].tls]|@csv')" "false,false"
want "  and once in \`sites\`, which is what the page shows" \
  "$(echo "$two" | jq -r .sites)" "1"

# The address a listener reports is the socket its own service holds, not what the file says right
# now. The listener page shows both and calls the difference "waiting for --upgrade", so the two have
# to be able to disagree -- staging an address move is the only way to make them do that here.
sed 's/127\.0\.0\.1:18095/127.0.0.1:18094/' tmp/m3-twolist/orbweb.yaml > tmp/m3-twolist/moved.yaml
tw=$(curl -sS -m 5 -D - -o /dev/null -H "Authorization: Bearer two-listener-pass-1" \
  http://127.0.0.1:18096/config 2>/dev/null | grep -i '^etag' | tr -d '\r' | awk '{print $2}')
moved=$(curl -sS -m 5 -X PUT -H "Authorization: Bearer two-listener-pass-1" -H "If-Match: $tw" \
  -H 'X-Orbweb-Stage: 1' -H 'Content-Type: application/yaml' \
  --data-binary @tmp/m3-twolist/moved.yaml http://127.0.0.1:18096/config 2>/dev/null)
want "a staged address move is written but not applied" "$(echo "$moved" | jq -r .applied)" "false"
has "  and names the listener it refuses to move" "$(echo "$moved" | jq -r '.structural|@tsv')" 'listen `web`'
two=$(curl -sS -m 5 -H "Authorization: Bearer two-listener-pass-1" http://127.0.0.1:18096/status 2>/dev/null)
want "so /status still reports the socket that is actually open" \
  "$(echo "$two" | jq -r '[.listeners[]|"\(.listen)=\(.addr)"]|join(",")')" \
  "web=127.0.0.1:18095,web2=127.0.0.1:18093"
has "  while the file already says the new address" \
  "$(curl -sS -m 5 -H "Authorization: Bearer two-listener-pass-1" http://127.0.0.1:18096/config 2>/dev/null)" \
  "127.0.0.1:18094"
kill "$AC" 2>/dev/null; wait "$AC" 2>/dev/null
rm -rf tmp/m3-twolist

# --- start with the admin api ------------------------------------------------
$BIN run -c $CFG > tmp/m3-run.log 2>&1 & ORB=$!
for _ in $(seq 30); do
  curl -sS -m 2 -o /dev/null "$BASE/" 2>/dev/null && curl -sS -m 2 -o /dev/null "$ADMIN/healthz" 2>/dev/null && break
  sleep 0.5
done
has "proxy serves the baseline site" "$(req one.test /)" '"backend": "a1"'

# --- authentication ----------------------------------------------------------
want "GET /healthz needs no password" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/healthz" 2>/dev/null)" "200"
hdr_have() { # hdr_have URL HEADER-VALUE -> the response headers, folded to lower case
  curl -sS -m 5 -D - -o /dev/null "$1" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]'
}
has "the management port says who answers" "$(hdr_have "$ADMIN/healthz")" 'server: orbweb'
has "an unmatched path there says it too" "$(hdr_have "$ADMIN/no-such-endpoint")" 'server: orbweb'
want "GET /status without a password is 401" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$ADMIN/status" 2>/dev/null)" "401"
want "a wrong password is 401" "$(api GET /status '' 'Authorization: Bearer nope' | code_of)" "401"
want "the bare password without the scheme is 401" "$(api GET /status '' "Authorization: $PW" | code_of)" "401"
want "GET /status with the password is 200" "$(api GET /status '' | code_of)" "200"
want "GET /certs with the password is 200" "$(api GET /certs '' | code_of)" "200"
want "GET /certs without a password is 401" \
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

# --- the last-good snapshot --------------------------------------------------
# There is no version list and no rollback any more: what survives an accepted change is one
# snapshot of every file that configuration was built from, which is what a start that cannot read
# the entry file falls back to.
want "GET /config/history is gone" "$(api GET /config/history '' | code_of)" "404"
want "POST /config/rollback is gone" "$(api POST /config/rollback '{"version": 1}' 'Content-Type: application/json' | code_of)" "404"
want "the snapshot holds what is serving" \
  "$(cmp -s $CFG "$CFG.last-good/$(basename "$CFG")" && echo same)" "same"
want "a process serving the entry file reports no fallback" "$(api GET /status '' | field .fallback)" "null"

# --- the status view sees a dead backend -------------------------------------
req dead.test / >/dev/null
want "a dead upstream answers 502" "$(req dead.test / | code_of)" "502"
want "the dead backend is marked down" "$(api GET /status '' | field '[.upstreams[]|select(.name=="dead").backends[].marked_down]|@csv')" "true"
want "the live backends are not marked" "$(api GET /status '' | field '[.upstreams[]|select(.name=="app-a").backends[].marked_down]|@csv')" "false"

# --- the api cannot leave a broken configuration behind ----------------------
want "PUT /config rejects an unusable site" "$(api PUT /config "$(printf '%s\n  - name: broken\n    server_names: [broken.test]\n    listen: [web]\n    locations:\n      - path: /\n        upstream: nosuch\n' "$(cat $CFG)")" 'If-Match: "4"' | code_of)" "422"
has "the proxy kept serving through the refusal" "$(req one.test /)" '"backend": "a1"'
want "the refused text is not on disk" "$(grep -c 'broken.test' $CFG)" "0"

# --- a reload moves a pool to different backends -----------------------------
# The pool set, a pool's algorithm and its active health check belong to services built at
# start-up; membership and the per-request options do not. Changing `servers:` has to move
# traffic without a restart, and without the listener noticing.
has "the pool starts on the first backend" "$(req one.test /)" '"backend": "a1"'
moved=$(sed 's|    servers: \["127.0.0.1:19101"\]|    servers: ["127.0.0.1:19102"]|' "$CFG")
r=$(api PUT /config "$moved" 'If-Match: "4"')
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
r=$(api PUT /config "$algo" 'If-Match: "5"')
want "changing the algorithm is still structural" "$(printf '%s' "$r" | code_of)" "409"
has "and it names the pool" "$(printf '%s' "$r" | body_of)" 'upstream `app-a`'
probe=$(python3 -c "
s = open('tmp/m3-live.yaml').read()
print(s.replace('  app-a:', '  app-a:\n    health_check:\n      path: /', 1), end='')
")
want "adding a health check is structural too" \
  "$(api PUT /config "$probe" 'If-Match: "5"' | code_of)" "409"
# The byte cache is allocated with the services, so its budget is a restart key too.
fcache=$(python3 -c "
s = open('tmp/m3-live.yaml').read()
print(s.replace('  threads: 2', '  threads: 2\n  file_cache: 1m', 1), end='')
")
want "adding server.file_cache is structural" \
  "$(api PUT /config "$fcache" 'If-Match: "5"' | code_of)" "409"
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
# 站点写在入口文件里,no-op 也不该再走整份 apply:同样的正文再 PUT 一遍,版本不动、说清没改。
# 判据是**文件本身**已经是这段文字,不是「跑着的是不是它」—— 与 fragment 那条、与
# `PUT /sites/{name}/enabled` 的提前返回同一条规则;一次没应用的外部编辑照旧留在 pending 里,
# 那是 `GET /sites` 的 `live:false` 与 `POST /reload`(或 watcher)的活儿。
r=$(api PUT /sites/one "$edited" "If-Match: $ver")
want "rewriting the same block into the entry file spends no version" \
  "$(printf '%s' "$r" | field .version)" "$ver"
want "and says it changed nothing, the way a fragment write does" \
  "$(printf '%s' "$r" | field .unchanged)" "true"
has "  naming the file whose contents already said this" "$(printf '%s' "$r" | field .note)" \
  "tmp/m3-live.yaml already holds this configuration"
has "the other site is still there" "$(grep -c 'name: gone' $CFG)" "1"
has "and the file's own comments survived" "$(grep -c '# Nothing listens here' $CFG)" "1"

# --- X-Orbweb-Note: why the change happened -----------------------------------
# The configuration records *what* changed; the note is the operator's reason, and it belongs in the
# audit row and the error log -- never in the entry file, which is why these assertions read the
# audit file and never `GET /config`.
note_zh='X-Orbweb-Note: %E6%9B%BF%E7%94%B2%E7%AB%99%E7%82%B9%E6%8D%A2%E5%8F%91%E7%89%88' # 替甲站点换发版
# The sentence this endpoint logged before the header existed, timestamp and version aside: the note
# has to hang on the end of exactly that sentence, because the greps people already run are the
# reason the sentence may not move.
plain=$(grep 'admin PUT /sites/one: configuration' tmp/m3-run.log | tail -1 \
  | sed -E 's/^\[[^]]*\] //; s/configuration [0-9]+/configuration N/')
ver=$(api GET /status '' | field .version)
r=$(api PUT /sites/one "${edited/upstream: app-a/upstream: app-b}" "If-Match: $ver" "$note_zh")
want "a write with a note is an ordinary write" "$(printf '%s' "$r" | code_of)" "200"
# Raw UTF-8, not `\u`-escaped: the row is read by `grep` and by a person at 3am.
has "the audit row carries the note as its own key" "$(tail -1 tmp/m3-audit.log)" \
  '"note":"替甲站点换发版"'
want "  with the text exactly as it was typed" "$(tail -1 tmp/m3-audit.log | field .note)" "替甲站点换发版"
noted=$(grep 'admin PUT /sites/one: configuration' tmp/m3-run.log | tail -1 \
  | sed -E 's/^\[[^]]*\] //; s/configuration [0-9]+/configuration N/')
want "  and the error log keeps the old sentence with the note after it" \
  "$noted" "$plain note=\"替甲站点换发版\""

# `%0A` is what `encodeURIComponent` makes of a newline typed in the box, and both places the note
# goes are one-line formats: a surviving newline would forge a second audit row out of one change,
# which is the one thing a free-text field in a log line must not be able to do. So the row count is
# the assertion -- a newline that came through would have made it two.
rows=$(wc -l < tmp/m3-audit.log | tr -d ' ')
r=$(api PUT /sites/one "$edited" "If-Match: *" 'X-Orbweb-Note: a%0Ab')
want "a note with a newline in it is accepted" "$(printf '%s' "$r" | code_of)" "200"
want "  and it is one audit row, not two" "$(wc -l < tmp/m3-audit.log | tr -d ' ')" "$((rows + 1))"
has "  with the newline turned into a space" "$(tail -1 tmp/m3-audit.log)" '"note":"a b"'
want "  and one error-log line carrying it, not two" "$(grep -c 'note="a b"' tmp/m3-run.log)" "1"
want "  and nothing after the newline became a line of its own" \
  "$(grep -c '^b"' tmp/m3-run.log)" "0"

# No header, no key: an audit file whose every row ends `"note":""` cannot answer "which changes came
# with a reason", and the writes that predate this header have to keep producing the rows they always
# did. `POST /reload` is the cheapest write that always spends a version.
want "a write without the header still applies" "$(api POST /reload '' | code_of)" "200"
hasnt '  and its row has no `note` key at all' "$(tail -1 tmp/m3-audit.log)" '"note"'

# 250 characters in, 200 out, counted as characters: a cut by bytes would land inside a multi-byte
# character and leave a row that is not valid UTF-8, and a note nobody can finish reading is the
# reason for a limit in the first place.
long=$(printf '证%.0s' $(seq 250))
r=$(api POST /reload '' "X-Orbweb-Note: $(jq -rn --arg s "$long" '$s|@uri')")
want "a long note is accepted" "$(printf '%s' "$r" | code_of)" "200"
want "  and the row holds its first 200 characters" "$(tail -1 tmp/m3-audit.log | field .note)" \
  "$(printf '证%.0s' $(seq 200))"

# A refusal is when the reason matters most -- the change did not happen, and somebody is going to
# ask why -- so the refusal line carries the note too.
rows=$(wc -l < tmp/m3-audit.log | tr -d ' ')
r=$(api PUT /sites/one 'name: one
listen: [nosuch]
' 'If-Match: *' 'X-Orbweb-Note: %E5%9D%8F%E9%85%8D%E7%BD%AE')
want "a refused write answers as it always did" "$(printf '%s' "$r" | code_of)" "422"
want "  and its log line ends with the note" \
  "$(grep -c 'admin PUT /sites/one refused:.* note="坏配置"$' tmp/m3-run.log)" "1"
want "  and the refused change wrote no audit row to carry it" \
  "$(wc -l < tmp/m3-audit.log | tr -d ' ')" "$rows"

# --- the row-level view the page is built on ----------------------------------
# `GET /status` counts sites per listener and knows nothing about files. The page needs the row
# level: which entries the files define, whether each is actually routed, and which file a write to
# it would edit.
# `two` is in the list because nothing undoes an accepted write any more: the version it was
# written at is still the version now, and the only thing kept from it is the snapshot.
want "GET /sites lists every entry the files define" \
  "$(api GET /sites '' | field '[.sites[].name]|sort|join(",")')" "frag,gone,one,two"
want "and names the fragment as the file for the site that lives there" \
  "$(api GET /sites '' | field '.sites[]|select(.name=="frag").file')" "tmp/m3-live.d/10-site.yaml"
want "with the pools each site routes to" \
  "$(api GET /sites '' | field '.sites[]|select(.name=="one").upstreams|join(",")')" "app-a"
want "and every entry live, since nothing is waiting to be applied" \
  "$(api GET /sites '' | field '[.sites[].live]|all')" "true"

# `live: false` is for the state an operator cannot see from a request: a fragment edited by hand,
# no signal sent, so the routing tables still hold the previous block.
printf '\n# waiting for a reload\n' >> tmp/m3-live.d/10-site.yaml
want "a fragment nobody has applied makes its site not live" \
  "$(api GET /sites '' | field '.sites[]|select(.name=="frag").live')" "false"
want "while a site in a file nobody touched still reads live" \
  "$(api GET /sites '' | field '.sites[]|select(.name=="one").live')" "true"
want "POST /reload takes the edit" "$(api POST /reload '' | code_of)" "200"
want "and the list says every entry is live again" \
  "$(api GET /sites '' | field '[.sites[].live]|all')" "true"

# The switch itself: one key in one file, and the routing table without it.
ver=$(api GET /status '' | field .version)
want "flipping it needs the version like every other write" \
  "$(api PUT /sites/gone/enabled '{"enabled":false}' 'Content-Type: application/json' | code_of)" "412"
want "an unknown site is 404" \
  "$(api PUT /sites/nosuch/enabled '{"enabled":false}' 'Content-Type: application/json' 'If-Match: *' | code_of)" "404"
want 'a body without `enabled` is refused' \
  "$(api PUT /sites/gone/enabled '{}' 'Content-Type: application/json' 'If-Match: *' | code_of)" "422"
r=$(api PUT /sites/gone/enabled '{"enabled":false}' 'Content-Type: application/json' "If-Match: $ver")
want "PUT /sites/{name}/enabled switches the site off" "$(printf '%s' "$r" | code_of)" "200"
want "and answers with the version it wrote" "$(printf '%s' "$r" | field .version)" "$((ver + 1))"
want "the list now says it is off" \
  "$(api GET /sites '' | field '.sites[]|select(.name=="gone").enabled')" "false"
want "its name stopped answering, and the answer is orbweb's own 404" "$(req dead.test / | code_of)" "404"
want "the file gained exactly the one key" "$(grep -c '^    enabled: false' $CFG)" "1"
has "and kept the comment on the pool it did not touch" "$(grep -c '# Nothing listens here' $CFG)" "1"
ver=$(api GET /status '' | field .version)
r=$(api PUT /sites/gone/enabled '{"enabled":false}' 'Content-Type: application/json' "If-Match: $ver")
want "switching something already off produces no version" "$(printf '%s' "$r" | field .unchanged)" "true"
# 没改也要说清是哪一个文件:这条分支补上了 `file`,三个写端点的 no-op 形状才真的一致。
want "and still names the file whose contents already said this" "$(printf '%s' "$r" | field .file)" "tmp/m3-live.yaml"
want "and the version did not move" "$(printf '%s' "$r" | field .version)" "$ver"
want "switching it back on is a write like any other" \
  "$(api PUT /sites/gone/enabled '{"enabled":true}' 'Content-Type: application/json' 'If-Match: *' | code_of)" "200"
want "and the site answers again" "$(req dead.test / | code_of)" "502"

# A one-line flow entry (`- {name: …}`) has no `enabled:` line to point at, and inventing one inside
# the braces would rewrite the shape the file was written in. The endpoint says so and writes nothing.
printf '  - {name: flowy, server_names: [flowy.test], listen: [web], locations: [{path: /, return: {status: 200, body: "flow\\n"}}]}\n' \
  >> tmp/m3-live.d/10-site.yaml
want "a flow-style entry parses and reloads" "$(api POST /reload '' | code_of)" "200"
want "and serves" "$(req flowy.test / | body_of)" "flow"
want "switching that shape off is refused with a reason" \
  "$(api PUT /sites/flowy/enabled '{"enabled":false}' 'Content-Type: application/json' 'If-Match: *' | code_of)" "422"
has "  which names the shape, not the site" \
  "$(api PUT /sites/flowy/enabled '{"enabled":false}' 'Content-Type: application/json' 'If-Match: *' | body_of)" \
  "one-line flow mapping"
want "and the refused write left the file alone" "$(grep -c 'enabled' tmp/m3-live.d/10-site.yaml)" "0"

# `POST /check/site` validates the block against the configuration that is running. Checked on its
# own every one of these blocks is legal: what fails is the reference to something else.
good='name: one
server_names: [one.test]
listen: [web]
locations:
  - path: /
    upstream: app-a
'
check_site() { # check_site NAME TEXT -> "<status>\n<body>"
  api POST /check/site "$(jq -Rs --arg n "$1" '{name:$n,text:.}' <<<"$2")" 'Content-Type: application/json'
}
want "a block that fits the running configuration passes" "$(check_site one "$good" | code_of)" "200"
want "a pool that does not exist is caught before the save, not after" \
  "$(check_site one "$(sed 's/upstream: app-a/upstream: nosuch/' <<<"$good")" | code_of)" "422"
has "  and the error names the pool" \
  "$(check_site one "$(sed 's/upstream: app-a/upstream: nosuch/' <<<"$good")" | body_of)" "nosuch"
want "a listener id nobody defined is caught the same way" \
  "$(check_site one "$(sed 's/listen: \[web\]/listen: [nosuch]/' <<<"$good")" | code_of)" "422"
want "a body naming another site is not a check of that other site" \
  "$(check_site one "$(sed 's/name: one/name: other/' <<<"$good")" | code_of)" "422"
want "and a site nobody defined is 404" \
  "$(check_site nosuch "$(sed 's/name: one/name: nosuch/' <<<"$good")" | code_of)" "404"
want "checking does not apply: the site still serves what it served" \
  "$(req one.test / | grep -o '"backend": "a[12]"')" '"backend": "a2"'
# The page's "第 N 行" button rests on these two facts. A body that does not parse is reported
# against the body's own lines -- and of libyaml's two numbers, the one worth jumping to is the
# key it was scanning (line 6 below), not the place it gave up (line 7). And a semantic error
# carries the index the validator counted, which is how the page finds a line for an error that
# has no line number: serde keeps no spans, so the backend cannot say "line 6 of your block".
broken=$(sed '6s/upstream: app-a/upstream app-a/' <<<"$good")
has "a body that does not parse is reported against the body's own line" \
  "$(check_site one "$broken" | body_of)" "while scanning a simple key at line 6"
has "  and a semantic error says which location it counted" \
  "$(check_site one "${good}  - path: /api
    upstream: nosuch
" | body_of)" "location #1"

# A check of a fragment must not touch the disk at all. The candidate used to be written into the
# fragment, read back as part of the whole configuration, and written back: two fsyncs inside the
# apply lock (so a `POST /check/site` could delay a reload that nobody asked it to delay), and a
# watcher re-baselined off a file the check itself had just touched. Bytes and mtime are the visible
# half of that -- the half a configuration manager and anyone watching `mtime` actually sees.
frag_file=tmp/m3-live.d/10-site.yaml
frag_good='name: frag
server_names: [frag.test]
listen: [web]
locations:
  - path: /
    return:
      status: 200
      body: "the candidate\n"'
frag_sum=$(cksum < "$frag_file")
frag_mtime=$(stat -f %m "$frag_file")
want "a fragment's own block checks out" "$(check_site frag "$frag_good" | code_of)" "200"
want "and the dangling-listener variant is still caught" \
  "$(check_site frag "$(sed 's/listen: \[web\]/listen: [nosuch]/' <<<"$frag_good")" | code_of)" "422"
want "checking a fragment leaves the file's bytes alone" "$(cksum < "$frag_file")" "$frag_sum"
want "  and its mtime does not move either" "$(stat -f %m "$frag_file")" "$frag_mtime"

# `GET /whoami` answers, from the decision the middleware already made, what the page has to show:
# one account, so there is nothing but its name and how this request proved itself.
want "the bearer password is the one account" \
  "$(api GET /whoami '' | field '.name + "/" + .via')" "orbweb/password"
want "and it sees the address the request came from" "$(api GET /whoami '' | field .address)" "127.0.0.1"
want "and says nothing about a role, because there is only one account" \
  "$(api GET /whoami '' | field 'has("role")')" "false"
want "no password at all is 401" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' "$ADMIN/whoami")" "401"
# The sections below write with the version they read from the one before, so hand it on current.
ver=$(api GET /status '' | field .version)

# --- POST /login: a password in, a session cookie out ------------------------
# A browser cannot be asked to keep a bearer password out of its own storage, so the page trades the
# password for this process's cookie. The cookie is the credential, which is exactly why a write also
# has to send the CSRF value back in a header a third-party page cannot set.
login_h=/tmp/m3_login_h
login_b=/tmp/m3_login
login_jar=/tmp/m3_jar
rm -f "$login_h" "$login_b" "$login_jar"
code=$(curl -sS -m 5 -o "$login_b" -D "$login_h" -c "$login_jar" -w '%{http_code}' \
  -X POST -H 'Content-Type: application/json' -d "{\"password\":\"$PW\"}" "$ADMIN/login" 2>/dev/null)
want "POST /login with the right password is 200" "$code" "200"
want "the login body says who, how, and for how long" \
  "$(jq -r '(.ok|tostring) + "/" + .name + "/" + .via' "$login_b")" "true/orbweb/session"
want "and carries no role, because there is only one account" \
  "$(jq -r 'has("role")' "$login_b")" "false"
has "the session cookie is HttpOnly" "$(tr -d '\r' <"$login_h" | tr '[:upper:]' '[:lower:]')" \
  'orbweb_session='
want "and it is the only HttpOnly one, so the page can still read its CSRF value" \
  "$(tr -d '\r' <"$login_h" | tr '[:upper:]' '[:lower:]' | awk '/^set-cookie: orbweb_session/{s=$0} /^set-cookie: orbweb_csrf/{c=$0} END{printf "%s/%s", (s ~ /httponly/ ? "httponly" : "readable"), (c ~ /httponly/ ? "httponly" : "readable")}')" \
  "httponly/readable"
want "both cookies are SameSite=Lax, so a cross-site subrequest brings no session" \
  "$(tr -d '\r' <"$login_h" | tr '[:upper:]' '[:lower:]' | grep -c '^set-cookie: orbweb_.*samesite=lax')" "2"
csrf=$(jq -r .csrf "$login_b")

want "the cookie authenticates a read" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -b "$login_jar" "$ADMIN/status" 2>/dev/null)" "200"
want "/whoami says this caller came in through a session, as the one account" \
  "$(curl -sS -m 5 -b "$login_jar" "$ADMIN/whoami" 2>/dev/null | jq -r '.via + "/" + .name')" "session/orbweb"
want "a write without the CSRF header is refused" \
  "$(curl -sS -m 5 -o /tmp/m3_csrf -w '%{http_code}' -b "$login_jar" -X POST "$ADMIN/reload" 2>/dev/null)" "403"
has "and the refusal names the header it wanted" "$(jq -r .error /tmp/m3_csrf)" "X-CSRF-Token"
want "the same write with the CSRF header goes through" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -b "$login_jar" -H "X-CSRF-Token: $csrf" -X POST "$ADMIN/reload" 2>/dev/null)" "200"
want "a wrong CSRF value is as bad as none" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -b "$login_jar" -H 'X-CSRF-Token: 00000000000000000000000000000000' -X POST "$ADMIN/reload" 2>/dev/null)" "403"
want "a cookie this process never issued is 401, not a free pass" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Cookie: orbweb_session=0000000000000000000000000000000000000000000000000000000000000000' "$ADMIN/status" 2>/dev/null)" "401"
want "a bearer password still outranks a live cookie" \
  "$(curl -sS -m 5 -H "$AUTH" -b "$login_jar" "$ADMIN/whoami" 2>/dev/null | jq -r .via)" "password"

want "POST /logout ends the session" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -b "$login_jar" -H "X-CSRF-Token: $csrf" -X POST "$ADMIN/logout" 2>/dev/null)" "200"
want "and the cookie it expired no longer authenticates" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -b "$login_jar" "$ADMIN/status" 2>/dev/null)" "401"
want "a body that is not the expected shape is 422, not a crash" \
  "$(curl -sS -m 5 -o /tmp/m3_shape -w '%{http_code}' -X POST -d "$PW" "$ADMIN/login" 2>/dev/null)" "422"
has "and the sentence says the shape it wanted" "$(jq -r .error /tmp/m3_shape)" '"password":"<the admin password>"'
# Last, because it locks 127.0.0.1 for the rest of the window and nothing below logs in again:
# eleven wrong passwords get the eleventh refused before it is compared at all.
for _ in 1 2 3 4 5 6 7 8 9 10; do
  curl -sS -m 5 -o /dev/null -X POST -H 'Content-Type: application/json' -d '{"password":"wrong"}' "$ADMIN/login" 2>/dev/null
done
want "the eleventh wrong password in a minute is 429" \
  "$(curl -sS -m 5 -o /tmp/m3_rl -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d '{"password":"wrong"}' "$ADMIN/login" 2>/dev/null)" "429"
want "the wait is between one second and the window" \
  "$(jq -r '(.retry_after | tonumber) as $s | if $s > 0 and $s <= 60 then "in-range" else "out:" + (.retry_after | tostring) end' /tmp/m3_rl)" "in-range"
want "and it is announced in Retry-After too" \
  "$(curl -sS -m 5 -D - -o /dev/null -X POST -H 'Content-Type: application/json' -d '{"password":"wrong"}' "$ADMIN/login" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]' | awk -F': *' '/^retry-after/{print ($2 > 0 && $2 <= 60) ? "in-range" : "out:" $2}')" "in-range"
want "while the window lasts even the right password waits" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d "{\"password\":\"$PW\"}" "$ADMIN/login" 2>/dev/null)" "429"
rm -f "$login_h" "$login_b" "$login_jar" /tmp/m3_csrf /tmp/m3_shape /tmp/m3_rl
# The `POST /reload` calls above applied the configuration again, and an application is a version
# like any other: the sections below write with the version they read, so hand it on current again.
ver=$(api GET /status '' | field .version)

# The page and its bundle sit outside the API's authentication: an HTML shell carries no
# configuration. Whether this binary carries one at all is a build-time thing
# (`--no-default-features`, or a checkout that never ran `pnpm build`), so the build-independent
# assertion is that the answer is one of the two, and that the missing one names the switch.
ui_code=$(curl -sS -m 10 -o /tmp/m3_ui -D /tmp/m3_ui_h -w '%{http_code}' "$ADMIN/ui/")
case "$ui_code" in
  200|404) ok "the page answers at /ui/ with a page or with the reason there is none" ;;
  *) bad "the page answers at /ui/ with a page or with the reason there is none" "$ui_code" ;;
esac
# The bare root of a management port: whoever types the host and nothing else gets the page, not a
# 404 -- unless this binary has no page at all, which is the same condition as the check above.
root_h=$(curl -sS -m 10 -o /dev/null -D - "$ADMIN/" | tr -d '\r')
if [ "$ui_code" = "200" ]; then
  case "$root_h" in
    *"HTTP/1.1 307"*"location: /ui/"*) ok "the bare root points at the page" ;;
    *) bad "the bare root points at the page" "$(printf '%s' "$root_h" | head -2 | tr '\n' ' ')" ;;
  esac
else
  want "and with no page in the binary the root stays 404" \
    "$(printf '%s' "$root_h" | head -1)" "HTTP/1.1 404 Not Found"
fi
if [ "$ui_code" = 200 ]; then
  has "the shell is HTML, so the browser renders it instead of downloading it" \
    "$(tr -d '\r' < /tmp/m3_ui_h | tr '[:upper:]' '[:lower:]')" 'content-type: text/html'
  has "and its scripts may only come from this origin" \
    "$(tr -d '\r' < /tmp/m3_ui_h | tr '[:upper:]' '[:lower:]')" "script-src 'self'"
else
  has "a build without the page says which switch left it out" "$(cat /tmp/m3_ui)" '--no-default-features'
fi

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
# 后端列表写在入口文件里也一样:no-op 不再重写文件、不再重应用、不再发版本 —— 三个写端点对
# 「文件里已经是这段文字」的答案从此与条目写在哪个文件无关(条目在 fragment 里的对照见下面
# `PUT /sites/frag` 那两条)。
ver=$(api GET /status '' | field .version)
r=$(api PUT /upstreams/app-a/servers '{"servers":["127.0.0.1:19101",{"addr":"127.0.0.1:19102","weight":2}]}' 'Content-Type: application/json' "If-Match: $ver")
want "a pool that lives in the entry file spends no version when rewritten byte for byte" \
  "$(printf '%s' "$r" | field .version)" "$ver"
want "and says it changed nothing, like every other file" \
  "$(printf '%s' "$r" | field .unchanged)" "true"
has "  with the entry file named in the note" "$(printf '%s' "$r" | field .note)" \
  "tmp/m3-live.yaml already holds this configuration"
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

# --- who may reach the port --------------------------------------------------
# One account, so the question is only whether the password was said: read and write are the same
# credential, and there is no credential that reads but cannot write.
ver=$(api GET /status '' | field .version)
current=$(api GET /config '' | body_of)
want "the password reads" "$(api GET /status '' | code_of)" "200"
want "and scrapes /metrics" "$(api GET /metrics '' | code_of)" "200"
want "and writes" "$(api PUT /config "$current" "If-Match: $ver" | code_of)" "200"
want "a password that is not the configured one gets 401, not 403" \
  "$(api GET /status '' 'Authorization: Bearer nothing-here' | code_of)" "401"
want "and so does a request with no Authorization at all" \
  "$(api GET /status '' 'Authorization:' | code_of)" "401"

# The list is `127.0.0.1/32` and this harness connects from 127.0.0.1, which is why every request
# above got an answer at all; the refusal side is a run of its own, because macOS will not let a
# process bind an address the loopback interface does not have.
want "an address inside \`allow\` gets an answer" "$(api GET /status '' | code_of)" "200"

# A write that says nothing about who it is: the account is all the API knows, and that is what the
# audit line records unless the caller brings `X-Orbweb-Actor` (asserted above).
ver=$(api GET /status '' | field .version)
current=$(api GET /config '' | body_of)
want "a write with no actor header goes through" \
  "$(api PUT /config "$current" "If-Match: $ver" | code_of)" "200"
has "and the audit line records the account" \
  "$(tail -1 tmp/m3-audit.log)" '"actor":"orbweb"'

# --- rotating the admin password over the API ---------------------------------
# The address, the password and the audit path are read once when the admin service is built: the
# write has to be refused and name what needs a new process, not answered with a 200 that leaves the
# old password in place. (Rotating it for real is `docs/05`: delete `admin-account.txt` and restart;
# renaming the account is editing that file's first line.)
ver=$(api GET /status '' | field .version)
rotated=$(api GET /config '' | body_of | sed 's/password: m3-super-secret-pass/password: rotated-by-hand/')
want "PUT /config with a new admin password is refused" \
  "$(api PUT /config "$rotated" "If-Match: $ver" | code_of)" "409"
has "and the refusal names server.admin" \
  "$(api PUT /config "$rotated" "If-Match: $ver" | body_of)" 'server.admin'
want "the old password still authenticates" "$(api GET /status '' | code_of)" "200"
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
# 同一段文字再写一次:没动文件就不该发新版本,但正文要说出「没变」—— 页面的提示条按这个字段分支。
want "再写一遍同样的文字不产生新版本" \
  "$(api PUT /sites/frag "$frag" "If-Match: $ver" | field .unchanged)" "true"
want "而且版本还是原来那个" "$(api GET /status '' | field .version)" "$ver"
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
# Hand the live copy back as the regular file the next run expects: leaving the link here makes the
# next run's `cp` write through it, and the `mv` above then moves the link onto its own target name,
# which is a loop the linker notices before the assertions do.
rm -f "$CFG"
mv tmp/m3-live-target.yaml "$CFG"

# --- DELETE /sites/{name}: the entry's lines go and nothing else does ---------
# The page's 删除 button. The interesting part is not that the entry disappears -- it is that
# everything the operator wrote around it stays, and that a refused delete leaves both the file and
# the running routes exactly as they were.
#
# This runs before the `X-Orbweb-Stage` section below on purpose: a staged write leaves the file
# leading the process structurally, and from then on every apply is refused until `--upgrade` --
# which is what that section is about, and would make every delete here a 409.
ver=$(api GET /status '' | field .version)
want "  a stale If-Match is refused" "$(api DELETE /sites/two '' "If-Match: \"99\"" | code_of)" "412"
want "  an unknown site is 404" \
  "$(api DELETE /sites/nosuch '' 'If-Match: *' | code_of)" "404"
has "  and the message names the files it searched" \
  "$(api DELETE /sites/nosuch '' 'If-Match: *' | body_of)" 'no site named `nosuch`'
r=$(api DELETE /sites/two '' "If-Match: \"$ver\"")
want "  deleting a site applies" "$(printf '%s' "$r" | code_of)" "200"
want "  and spends one version" "$(printf '%s' "$r" | field .version)" "$((ver + 1))"
want "  the router stopped serving it" "$(req two.test / | code_of)" "404"
want "  the file no longer defines it" "$(grep -c 'two.test' $CFG)" "0"
want "  GET /sites agrees" "$(api GET /sites '' | field '[.sites[].name]|index("two")')" "null"
has "  the neighbour's own entry is untouched" "$(api GET /sites/one | body_of)" 'name: one'
has "  and the file's own comments survived" "$(grep -c '# Nothing listens here' $CFG)" "1"

# A site defined in a fragment is cut out of that fragment. The flow-style entry below it sits on
# the other side of a comment line, which is the shape a naive "delete until the indent drops"
# would eat.
ver=$(api GET /status '' | field .version)
want "  deleting a fragment site works" "$(api DELETE /sites/frag '' "If-Match: \"$ver\"" | code_of)" "200"
want "  the entry file was not touched" "$(grep -c 'name: frag' $CFG)" "0"
want "  the fragment lost it" "$(grep -c 'name: frag' tmp/m3-live.d/10-site.yaml)" "0"
want "  and the site stopped answering" "$(req frag.test / | code_of)" "404"
has "  the flow-style entry next to it survived" "$(api GET /sites/flowy | body_of)" 'name: flowy'
has "  and so did the comment between them" \
  "$(grep -c '# waiting for a reload' tmp/m3-live.d/10-site.yaml)" "1"
want "  the emptied fragment still parses" \
  "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" "0"

# orbweb serves no site at all is not a state worth writing: `sites:` empty fails validation with
# `no \`sites\` defined`, so the last entry cannot be deleted -- and the refusal has to leave the
# file, the version and the running routes untouched. `one` is the one kept, because the section
# below asks that site to still be serving.
left=$(api GET /sites '' | field '[.sites[].name]|join(" ")')
for n in $left; do
  [ "$n" = one ] && continue
  api DELETE /sites/$n '' 'If-Match: *' >/dev/null
done
ver=$(api GET /status '' | field .version)
routes=$(api GET /status '' | field '[.listeners[].sites]|add')
r=$(api DELETE /sites/one '' 'If-Match: *')
want "  the last site cannot be deleted" "$(printf '%s' "$r" | code_of)" "422"
has "  and the refusal says why" "$(printf '%s' "$r" | body_of)" 'no `sites` defined'
want "  GET /sites still lists it" \
  "$(api GET /sites '' | field '[.sites[].name]|index("one")')" "0"
want "  no version was spent" "$(api GET /status '' | field .version)" "$ver"
want "  and the running routes are untouched" \
  "$(api GET /status '' | field '[.listeners[].sites]|add')" "$routes"

# --- X-Orbweb-Stage: what needs --upgrade is written, not refused -------------
# A new `upstreams:` entry is a new service (a pool plus its health probe), so no reload can bring
# it up -- and if the write were refused too, a page could never create a backend at all, because
# 409 leaves the file exactly as it was. Staging writes it, applies nothing, and says what waits.
ver=$(api GET /status '' | field .version)
staged=$(awk '/^upstreams:$/{print; print "  probe:"; print "    servers: [\"127.0.0.1:19198\"]"; next} {print}' "$CFG")
r=$(api PUT /config "$staged" "If-Match: \"$ver\"" 'X-Orbweb-Stage: 1' 'X-Orbweb-Actor: carol')
want "a staged write of a new upstream is 200" "$(printf '%s' "$r" | code_of)" "200"
want "  it says the change is not applied" "$(printf '%s' "$r" | field .applied)" "false"
want "  and names what waits for --upgrade" \
  "$(printf '%s' "$r" | field '.structural[0]')" 'upstream `probe` (added)'
has "  the file defines the backend now" "$(cat $CFG)" '  probe:'
want "  the running pools still do not have it" \
  "$(api GET /status '' | field '[.upstreams[].name] | index("probe")')" "null"
want "  GET /sites lists it as pending" \
  "$(api GET /sites '' | field '.pending_upstreams | index("probe")')" "0"
has "  the sites still serve (nothing was pretended)" "$(req one.test /)" '"backend": "a1"'
want "  the same text without the header is still refused" \
  "$(api PUT /config "$staged" "If-Match: \"$((ver + 1))\"" | code_of)" "409"
# The watcher's baseline moved with the file, so a later write is not met with a 412 about an
# un-applied edit: `If-Match` passes and the caller is told the truth about *this* change. Applying
# anything still refuses while `probe` waits -- that is what the stage header is for, and why the
# page sends it on its own writes.
later=$(printf '%s\n# 暂存之后照常写得进去\n' "$staged")
r=$(api PUT /config "$later" "If-Match: \"$((ver + 1))\"")
want "  a plain write after it is refused for the pending change, not for a stale ETag" \
  "$(printf '%s' "$r" | code_of)" "409"
has "  and the refusal still names the pending backend" "$(printf '%s' "$r" | body_of)" 'upstream `probe` (added)'
r=$(api PUT /config "$later" "If-Match: \"$((ver + 1))\"" 'X-Orbweb-Stage: 1')
want "  a staged write after it lands" "$(printf '%s' "$r" | code_of)" "200"
want "  and still says nothing was applied" "$(printf '%s' "$r" | field .applied)" "false"
has "  the comment is in the file" "$(cat $CFG)" '# 暂存之后照常写得进去'
want "  the staged backend is still only in the file" \
  "$(api GET /status '' | field '[.upstreams[].name] | index("probe")')" "null"

kill "$ORB" 2>/dev/null; wait "$ORB" 2>/dev/null
grep -q 'admin api on http://127.0.0.1:18088' tmp/m3-run.log \
  && ok "start-up logs the admin address" || bad "start-up logs the admin address" "$(grep -c admin tmp/m3-run.log)"
grep -q 'account orbweb, bearer password required, password from server.admin.password' tmp/m3-run.log \
  && ok "start-up says which account answers and where its password came from" \
  || bad "start-up says which account answers and where its password came from" "$(grep 'admin api' tmp/m3-run.log)"
grep -q '密码来自配置 server.admin.password(不写文件)' tmp/m3-run.log \
  && ok "a pinned password is announced without writing a file" \
  || bad "a pinned password is announced without writing a file" "$(grep 管理员 tmp/m3-run.log)"


# --- the same API on a unix socket --------------------------------------------
# No port, so no address to filter: the file mode is the access control, and the two things that can
# go wrong are a socket a crash left behind and a second process stealing the name.
UDS=tmp/m3-admin.sock
rm -f "$UDS"
sed -e "s|listen: 127.0.0.1:18088|listen: unix:$UDS|" \
    -e 's|addr: 127.0.0.1:18081|addr: 127.0.0.1:18091|' tmp/m3.yaml > tmp/m3-uds.yaml
uds() { curl -sS -m 10 --unix-socket "$UDS" -H "$1" "http://orbweb$2"; }
$BIN run -c tmp/m3-uds.yaml > tmp/m3-uds-run.log 2>&1 & UD=$!
for _ in $(seq 1 60); do [ -S "$UDS" ] && break; sleep 0.25; done
want "the socket answers" "$(uds "$AUTH" /status | jq -r 'has("version")')" "true"
want "and it is 0600, so another user's process cannot talk to it" "$(stat -f %Lp "$UDS")" "600"
has "the same password reads \`/metrics\` over the socket" "$(uds "$AUTH" /metrics)" "# HELP"
want "and a wrong one is refused there too" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' --unix-socket "$UDS" -H 'Authorization: Bearer not-the-password' http://orbweb/status)" "401"
want "and \`/whoami\` on a socket has no source address to report" \
  "$(uds "$AUTH" /whoami | jq -r '.address')" "null"

# A second process on the same socket: taking the name would leave the first serving on an unlinked
# inode while this one answers on the path.
sed -e 's|addr: 127.0.0.1:18091|addr: 127.0.0.1:18092|' \
    -e 's|/tmp/orbweb_m3\.pid|/tmp/orbweb_m3_dup.pid|' \
    -e 's|/tmp/orbweb_m3\.sock|/tmp/orbweb_m3_dup.sock|' \
    tmp/m3-uds.yaml > tmp/m3-uds-dup.yaml
$BIN run -c tmp/m3-uds-dup.yaml > tmp/m3-uds-dup.log 2>&1 & DUP=$!
for _ in $(seq 1 60); do
  grep -q 'something is already listening' tmp/m3-uds-dup.log && break
  sleep 0.25
done
grep -q "something is already listening on $UDS" tmp/m3-uds-dup.log \
  && ok "a second process refuses the socket instead of stealing it" \
  || bad "a second process refuses the socket instead of stealing it" "$(tail -3 tmp/m3-uds-dup.log)"
kill "$DUP" 2>/dev/null; wait "$DUP" 2>/dev/null

# `kill -9` leaves the socket file with nothing behind it; the next start-up has to clear it.
kill -9 "$UD" 2>/dev/null; wait "$UD" 2>/dev/null
[ -S "$UDS" ] && ok "a killed process leaves the socket file behind" \
  || bad "a killed process leaves the socket file behind" "gone"
$BIN run -c tmp/m3-uds.yaml > tmp/m3-uds2-run.log 2>&1 & UD=$!
for _ in $(seq 1 60); do
  grep -q 'removing the stale socket file' tmp/m3-uds2-run.log && break
  sleep 0.25
done
grep -q 'removing the stale socket file' tmp/m3-uds2-run.log \
  && ok "the next start-up clears the socket a crash left behind" \
  || bad "the next start-up clears the socket a crash left behind" "$(tail -3 tmp/m3-uds2-run.log)"
want "and the API answers again" "$(uds "$AUTH" /status | jq -r 'has("version")')" "true"
kill "$UD" 2>/dev/null; wait "$UD" 2>/dev/null
rm -f "$UDS" tmp/m3-uds.yaml tmp/m3-uds-dup.yaml tmp/m3-uds-dup.log tmp/m3-uds2-run.log

# --- an allowlist that names nobody -------------------------------------------
# `allow: []` is the "the port is open on the interface, but only the health check answers" shape.
# The one thing it must not do is answer the API anyway because the list happened to be empty.
sed -e 's|addr: 127.0.0.1:18081|addr: 127.0.0.1:18093|' \
    -e 's|listen: 127.0.0.1:18088|listen: 127.0.0.1:18098|' \
    -e 's|allow: \["127.0.0.1/32", "::1/128"\]|allow: []|' \
    -e 's|/tmp/orbweb_m3\.pid|/tmp/orbweb_m3_allow.pid|' \
    -e 's|/tmp/orbweb_m3\.sock|/tmp/orbweb_m3_allow.sock|' \
    tmp/m3.yaml > tmp/m3-allow.yaml
$BIN run -c tmp/m3-allow.yaml > tmp/m3-allow-run.log 2>&1 & ALP=$!
for _ in $(seq 1 60); do
  curl -sS -m 2 -o /dev/null http://127.0.0.1:18098/healthz 2>/dev/null && break
  sleep 0.25
done
want "an empty \`allow\` refuses the API even to a listed-looking loopback request" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H "$AUTH" http://127.0.0.1:18098/status)" "403"
has "and says which setting refused" \
  "$(curl -sS -m 10 -H "$AUTH" http://127.0.0.1:18098/status)" "is not in"
want "liveness still answers, which is the reason the setting is usable" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' http://127.0.0.1:18098/healthz)" "200"
want "and the same gate covers /login, so a locked API cannot be probed for tokens" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d "{\"password\":\"$PW\"}" http://127.0.0.1:18098/login)" "403"
grep -q 'no source address is allowed' tmp/m3-allow-run.log \
  && ok "start-up says the API is answering nobody" \
  || bad "start-up says the API is answering nobody" "$(grep 'admin api' tmp/m3-allow-run.log)"
kill "$ALP" 2>/dev/null; wait "$ALP" 2>/dev/null
rm -f tmp/m3-allow.yaml tmp/m3-allow-run.log

# --- a box that wants the API and nothing else --------------------------------
# `ui: false` is not "an empty page", it is "those routes were never registered".
printf 'server:\n  pid_file: /tmp/orbweb_m3_noui.pid\n  upgrade_sock: /tmp/orbweb_m3_noui.sock\n  admin:\n    listen: 127.0.0.1:18097\n    password: m3-super-secret-pass\n    ui: false\nlisten:\n  - id: web\n    addr: 127.0.0.1:18094\nsites:\n  - name: s\n    server_names: [s.test]\n    listen: [web]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: "x\\n"\n' \
  > tmp/m3-noui.yaml
[ "$($BIN check -c tmp/m3-noui.yaml >/dev/null 2>&1; echo $?)" = 0 ] \
  && ok "check accepts \`ui: false\`" || bad "check accepts \`ui: false\`" "$($BIN check -c tmp/m3-noui.yaml 2>&1 | head -3)"
$BIN run -c tmp/m3-noui.yaml > tmp/m3-noui-run.log 2>&1 & NOUI=$!
for _ in $(seq 1 60); do
  curl -sS -m 2 -o /dev/null http://127.0.0.1:18097/healthz 2>/dev/null && break
  sleep 0.25
done
want "with \`ui: false\` the page route does not exist" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' http://127.0.0.1:18097/ui/)" "404"
want "nor does any route under it" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' http://127.0.0.1:18097/ui/sites)" "404"
want "while the API next to it still answers" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H "$AUTH" http://127.0.0.1:18097/status)" "200"
grep -q 'page off (server.admin.ui: false)' tmp/m3-noui-run.log \
  && ok "start-up says the page is off by configuration, not by build" \
  || bad "start-up says the page is off by configuration, not by build" "$(grep 'admin api' tmp/m3-noui-run.log)"
kill "$NOUI" 2>/dev/null; wait "$NOUI" 2>/dev/null
rm -f tmp/m3-noui.yaml tmp/m3-noui-run.log

# --- a site that is defined but switched off ----------------------------------
# The one thing `enabled: false` can silently do is leave a listener with no fallback: hosts that
# match no name then get orbweb's own 404 instead of the catch-all the operator still believes in.
printf 'listen:\n  - id: web\n    addr: 127.0.0.1:18095\nsites:\n  - name: only\n    default_site: true\n    enabled: false\n    listen: [web]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: "x\\n"\n' \
  > tmp/m3-offsite.yaml
has "check warns when the only default site is switched off" \
  "$($BIN check -c tmp/m3-offsite.yaml 2>&1)" 'its default site(s) only are `enabled: false`'
want "and the configuration is still usable, so it exits 0" \
  "$($BIN check -c tmp/m3-offsite.yaml >/dev/null 2>&1; echo $?)" "0"
printf 'listen:\n  - id: web\n    addr: 127.0.0.1:18095\nsites:\n  - name: only\n    default_site: true\n    listen: [web]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: "x\\n"\n  - name: other\n    server_names: [other.test]\n    enabled: false\n    listen: [web]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: "y\\n"\n' \
  > tmp/m3-offsite2.yaml
want "a site that is not the fallback being off is nothing to warn about" \
  "$($BIN check -c tmp/m3-offsite2.yaml 2>&1 | grep -c 'enabled: false')" "0"
rm -f tmp/m3-offsite.yaml tmp/m3-offsite2.yaml

# --- the page behind a site of its own ----------------------------------------
# The documented way to give the management page HTTPS is a site that points back at the admin
# port. That is only a story worth telling if it survives the extra hop: the page, its assets, a
# login, a session+CSRF write, a token call and the log stream all have to come through, and the
# login throttle has to keep counting *browsers* rather than the one front they all arrive from
# (`server.admin.real_ip_from`).
FRONT=https://ui.test:18104
RES="--resolve ui.test:18104:127.0.0.1"
mkdir -p tmp/m3-front
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -keyout tmp/m3-front/ui.key \
  -out tmp/m3-front/ui.crt -subj "/CN=ui.test" -addext "subjectAltName=DNS:ui.test" >/dev/null 2>&1
cat > tmp/m3-front/front.yaml <<YAML
server:
  threads: 1
  daemon: false
  pid_file: /tmp/orbweb_m3_front.pid
  upgrade_sock: /tmp/orbweb_m3_front.sock
  grace_period: 2s
  admin:
    listen: 127.0.0.1:18106
    password: front-token-pass
    # The front is this box's own proxy, so the browser behind it is the client.
    real_ip_from: [127.0.0.1]

listen:
  - id: web-tls
    addr: "127.0.0.1:18104"
    tls:
      cert: 本机仓库目录/tmp/m3-front/ui.crt
      key: 本机仓库目录/tmp/m3-front/ui.key
      h2: true

upstreams:
  admin-api:
    servers: ["127.0.0.1:18106"]

sites:
  - name: ui
    server_names: [ui.test]
    listen: [web-tls]
    locations:
      - path: /
        upstream: admin-api
YAML
$BIN run -c tmp/m3-front/front.yaml > tmp/m3-front/run.log 2>&1 & FRONT_PID=$!
for _ in $(seq 1 60); do
  curl -sS -m 2 -o /dev/null http://127.0.0.1:18106/healthz 2>/dev/null && break
  sleep 0.25
done
front() { # front <path> [curl args...] -> "<status>\n<body>"
  local path=$1
  shift
  local code
  code=$(curl -sk -m 10 $RES -o /tmp/m3_front -w '%{http_code}' "$@" "$FRONT$path" 2>/dev/null)
  printf '%s\n%s' "$code" "$(cat /tmp/m3_front)"
}
want "the page answers through the site that fronts it" "$(front /ui/ | code_of)" "200"
has "and it is the page, not an empty 200" "$(front /ui/ | body_of)" "/ui/assets/"
asset=$(front /ui/ | body_of | grep -o '/ui/assets/[^"]*' | head -1)
front_headers() { # front_headers <path> -> the response headers
  local path=$1
  curl -sk -m 10 $RES -o /dev/null -D - "$FRONT$path" 2>/dev/null
}
want "an asset answers over the front's own certificate" \
  "$(front "$asset" | code_of)" "200"
has "and keeps the immutable cache line through the proxy" \
  "$(front_headers "$asset" | tr -d '\r')" "cache-control: public, max-age=31536000, immutable"
has "the front speaks h2 to the browser" "$(front_headers /ui/ | tr -d '\r')" "HTTP/2"
login_headers=$(curl -sk -m 10 $RES -o /dev/null -D - -X POST \
  -H 'Content-Type: application/json' -d '{"password":"front-token-pass"}' "$FRONT/login" 2>/dev/null | tr -d '\r')
has "a login through the front sets the session cookie" "$login_headers" "set-cookie: orbweb_session="
has "and the CSRF cookie next to it" "$login_headers" "set-cookie: orbweb_csrf="
curl -sk -m 10 $RES -c /tmp/m3_front_jar -o /dev/null -X POST \
  -H 'Content-Type: application/json' -d '{"password":"front-token-pass"}' "$FRONT/login" 2>/dev/null
csrf=$(awk '/orbweb_csrf/ {print $NF}' /tmp/m3_front_jar)
want "the session alone gets a write through, past the front" \
  "$(front /check -b /tmp/m3_front_jar -H "X-CSRF-Token: $csrf" \
      --data-binary @tmp/m3-front/front.yaml | code_of)" "200"
want "and the CSRF gate is still enforced one hop further out" \
  "$(front /check -b /tmp/m3_front_jar --data-binary @tmp/m3-front/front.yaml | code_of)" "403"
want "a bearer password call works through the front too" \
  "$(front /status -H 'Authorization: Bearer front-token-pass' | code_of)" "200"
# The log page holds one stream open for minutes. A proxy that buffers responses turns it into a
# page that looks alive and never updates, so the first frame has to arrive on its own.
sse_first=$(curl -sk -m 5 -N $RES -H 'Authorization: Bearer front-token-pass' \
  -o /tmp/m3_front_sse -w '%{time_starttransfer}' "$FRONT/logs/stream" 2>/dev/null)
[ "$(awk -v t="$sse_first" 'BEGIN { print (t + 0 > 0 && t + 0 < 3) ? "yes" : "no" }')" = yes ] &&
  ok "the log stream's first frame comes through in under 3s ($sse_first)" ||
  bad "the log stream's first frame comes through in under 3s" "took $sse_first"
has "and it is a frame, not an empty 200" "$(cat /tmp/m3_front_sse)" "data:"

# Every browser arrives from the same front, so an address-keyed throttle would count them as one
# person: ten mistyped passwords in a minute and the whole team is locked out. With the front
# trusted, the bucket is per browser and the log line names the browser too.
# One more failure than the limiter allows (`session::MAX_FAILURES`), so the last one is refused.
for _ in $(seq 11); do
  curl -sk -m 10 $RES -o /tmp/m3_front_429 -H 'X-Forwarded-For: 203.0.113.1' \
    -H 'Content-Type: application/json' -d '{"password":"wrong"}' "$FRONT/login" >/dev/null 2>&1
done
want "a burst of bad passwords from one browser is throttled" \
  "$(cat /tmp/m3_front_429 | jq -r 'has("retry_after")')" "true"
has "and the refusal names the browser, not the front" "$(cat /tmp/m3_front_429)" "203.0.113.1"
want "while another browser behind the same front still gets its answer" \
  "$(front /login -H 'X-Forwarded-For: 203.0.113.2' -H 'Content-Type: application/json' \
      -d '{"password":"front-token-pass"}' | code_of)" "200"
want "and \`/whoami\` reports the browser, which is how the setting gets checked" \
  "$(front /whoami -H 'Authorization: Bearer front-token-pass' -H 'X-Forwarded-For: 203.0.113.3' |
     body_of | jq -r .address)" "203.0.113.3"
grep -q "logged in from 203.0.113.2" tmp/m3-front/run.log &&
  ok "the login is logged under the browser's address" ||
  bad "the login is logged under the browser's address" "$(grep 'logged in' tmp/m3-front/run.log | tail -2)"
printf 'server:\n  admin:\n    listen: 127.0.0.1:18107\n    real_ip_from: [loopback]\n' > tmp/m3-front/bad.yaml
has "check rejects a \`real_ip_from\` entry that is not an address" \
  "$($BIN check -c tmp/m3-front/bad.yaml 2>&1)" 'is not an IP, a CIDR'
printf 'server:\n  admin:\n    listen: 127.0.0.1:18107\n    real_ip_from: [all]\n' > tmp/m3-front/all.yaml
has "and warns when the API would believe any client's own header" \
  "$($BIN check -c tmp/m3-front/all.yaml 2>&1)" \
  'server.admin: `real_ip_from` trusts `all`, so any client can name itself in `X-Forwarded-For`; the login throttle and the log line are then only as honest as that header (`allow` still reads the peer address)'
kill "$FRONT_PID" 2>/dev/null
wait "$FRONT_PID" 2>/dev/null
rm -rf tmp/m3-front /tmp/m3_front /tmp/m3_front_jar /tmp/m3_front_sse /tmp/m3_front_429

echo
if [ "${#fails[@]}" -eq 0 ]; then
  printf '%d checks passed, 0 failed\n' "$pass"
else
  printf '%d passed, %d failed:\n' "$pass" "${#fails[@]}"
  for f in "${fails[@]}"; do printf '  - %s\n' "$f"; done
  exit 1
fi
