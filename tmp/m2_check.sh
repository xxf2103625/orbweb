#!/usr/bin/env bash
# End-to-end check for orbweb: routing, LB, health, ACL, basic auth, limits,
# static files, access log. Run from the project root: ./tmp/m2_check.py
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/m2.yaml
BASE=http://127.0.0.1:18080
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }
hasnt() { case "$2" in *"$3"*) bad "$1" "unexpected '$3' in: $2";; *) ok "$1";; esac; }

req() { # req HOST PATH -> "<status>\n<body>"
  local code
  code=$(curl -sS -m 10 -H "Host: $1" -o /tmp/orb_body -w '%{http_code}' "$BASE$2" 2>/dev/null)
  printf '%s\n%s' "$code" "$(cat /tmp/orb_body)"
}
status() { # status HOST PATH [HEADER]
  if [ -n "${3:-}" ]; then
    curl -sS -m 10 -o /tmp/orb_body -w '%{http_code}' -H "Host: $1" -H "$3" "$BASE$2" 2>/dev/null
  else
    curl -sS -m 10 -o /tmp/orb_body -w '%{http_code}' -H "Host: $1" "$BASE$2" 2>/dev/null
  fi
}
hdrs() { # hdrs HOST PATH [HEADER] -> response headers, folded to lower case
  if [ -n "${3:-}" ]; then
    curl -sS -m 10 -D - -o /dev/null -H "Host: $1" -H "$3" "$BASE$2" 2>/dev/null
  else
    curl -sS -m 10 -D - -o /dev/null -H "Host: $1" "$BASE$2" 2>/dev/null
  fi | tr -d '\r' | tr '[:upper:]' '[:lower:]'
}

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${E1:-}" ] && kill "$E1" 2>/dev/null
  [ -n "${E2:-}" ] && kill "$E2" 2>/dev/null
  [ -n "${E3:-}" ] && kill "$E3" 2>/dev/null
  [ -n "${E4:-}" ] && kill "$E4" 2>/dev/null
  [ -n "${FC:-}" ] && kill "$FC" 2>/dev/null
  [ -n "${KAT:-}" ] && kill "$KAT" 2>/dev/null
  [ -n "${KAT0:-}" ] && kill "$KAT0" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

# the reload section below appends a site; start from the file without it
python3 - <<'PY'
import re
p = 'tmp/m2.yaml'
s = open(p).read()
open(p, 'w').write(re.sub(r'\n  - name: late\n(?:.*\n)*?\n(?=  - name: )', '\n', s))
PY
cp tmp/m2.yaml tmp/m2.yaml.start

# The htpasswd `auth.test` points at is part of the fixture, not something to remember to keep:
# written before the first `check`, which validates that the file exists and parses. `alice` is
# the plain entry, `bob` the bcrypt one (cost 04, so hashing costs the suite nothing).
printf 'alice:secret\nbob:$2b$04$6y2SKI/OzxfM2q054vzPTOGiQAhX8OB.4O6PkZvB.1DPKZouBcGEi\n' > tmp/htpasswd
# `gate.test` 的一条 location 用自己的这一份:里面的用户站点的文件里没有,反之亦然。
# 它是 fixture 的一部分(整轮运行都要用到),不像 bad/ok 那两份只是 check 的临时材料。
printf 'carol:loc\n' > tmp/htpasswd-loc
# The self-signed pair the TLS listener points at, same reason: `check` loads and validates it.
mkdir -p tmp/tls
# Regenerated when it is missing, will not outlive the run, or does not carry every name the
# fixture's TLS sites answer for: a name the certificate does not carry gets no certificate at all
# (see docs/08 -- a handshake fails rather than getting a pair with the wrong name on it), so a
# fixture older than its own 30 days, or older than the SAN list, fails the suite for a reason that
# has nothing to do with the change under test.
if ! openssl x509 -checkend 864000 -noout -in tmp/tls/tls.test.crt >/dev/null 2>&1 \
  || ! openssl x509 -noout -ext subjectAltName -in tmp/tls/tls.test.crt 2>/dev/null | grep -q redirect.test \
  || ! openssl x509 -noout -ext subjectAltName -in tmp/tls/tls.test.crt 2>/dev/null | grep -q part.test; then
  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout tmp/tls/tls.test.key -out tmp/tls/tls.test.crt -days 30 \
    -subj '/CN=tls.test' -addext 'subjectAltName=DNS:tls.test,DNS:redirect.test,DNS:part.test' >/dev/null 2>&1
fi

# --- config validation -------------------------------------------------------
[ "$($BIN check -c $CFG >/dev/null 2>&1; echo $?)" = 0 ] && ok "check accepts $CFG" || bad "check accepts $CFG" "non-zero exit"
printf 'server:\n  threads: 0\nlisten: []\nsites: []\n' > tmp/bad.yaml
[ "$($BIN check -c tmp/bad.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "check rejects threads: 0" || bad "check rejects threads: 0" "exit 0"
printf 'server:\n  threadsX: 4\n' > tmp/bad2.yaml
[ "$($BIN check -c tmp/bad2.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "check rejects unknown key" || bad "check rejects unknown key" "exit 0"
cat > tmp/bad3.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18099"}]
sites:
  - name: idle
    server_names: [idle.test]
    listen: [web]
    locations:
      - path: /
YAML
[ "$($BIN check -c tmp/bad3.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "check rejects a location with no action" || bad "check rejects a location with no action" "exit 0"
# a health check path the probe request cannot be built from must fail here, not at start-up
cat > tmp/bad4.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18099"}]
upstreams:
  api:
    servers: ["127.0.0.1:19001"]
    health_check: {enabled: true, type: http, path: "/status live", interval: 5s}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations: [{path: /, upstream: api}]
YAML
[ "$($BIN check -c tmp/bad4.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "check rejects an unusable health check path" || bad "check rejects an unusable health check path" "exit 0"
# a clipped bcrypt hash must be a start-up error, not a user who can never log in
printf 'x:$2b$04$clipped\n' > tmp/htpasswd-bad
sed 's#^      file: .*#      file: htpasswd-bad#' $CFG > tmp/bad5.yaml
[ "$($BIN check -c tmp/bad5.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "check rejects a malformed bcrypt hash" || bad "check rejects a malformed bcrypt hash" "exit 0"
# a realm with a control character cannot go into WWW-Authenticate
printf 'alice:secret\n' > tmp/htpasswd-ok
sed "s/^      realm: \"orbweb test\"/      realm: \"a\\\\rb\\\\nc\"/" $CFG > tmp/bad6.yaml
[ "$($BIN check -c tmp/bad6.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "check rejects a realm with control characters" || bad "check rejects a realm with control characters" "exit 0"
# `alias` on a regex location has no prefix to replace and silently degrades to `root`; an
# absolute `rewrite` without a status silently throws the host away.
cat > tmp/bad7.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18099"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: "\\.css$", match: regex, alias: htdocs}
YAML
[ "$($BIN check -c tmp/bad7.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "check rejects alias on a regex location" || bad "check rejects alias on a regex location" "exit 0"
cat > tmp/bad8.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18099"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /x, rewrite: "https://cdn.example.com/x"}
YAML
[ "$($BIN check -c tmp/bad8.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "check rejects an absolute rewrite without a status" || bad "check rejects an absolute rewrite without a status" "exit 0"
# a copy-pasted `listen` entry is a typo, not a second default site
sed 's/^    listen: \[web\]$/    listen: [web, web]/' $CFG > tmp/dup.yaml
[ "$($BIN check -c tmp/dup.yaml >/dev/null 2>&1; echo $?)" = 0 ] && ok "check accepts a repeated listen id" || bad "check accepts a repeated listen id" "non-zero exit"
# A static root that is not there is a whole location of 404s that the request log blames on
# missing files; `ProtectHome=true` under systemd does it to every site under /home at once.
# Paths are absolutized against the file that names them, so the fixture spells them out.
cat > tmp/bad9.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18099"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /gone, root: $PWD/tmp/definitely-not-here}
      - {path: /file, root: $PWD/tmp/m2_check.sh}
YAML
$BIN check -c tmp/bad9.yaml 2>&1 | grep -q 'location #0.*definitely-not-here` cannot be read' \
  && ok "check warns about a static root that is not there" || bad "check warns about a static root that is not there" "$($BIN check -c tmp/bad9.yaml 2>&1 | grep -iE 'root|directory' | head -3)"
$BIN check -c tmp/bad9.yaml 2>&1 | grep -q 'location #1.*m2_check.sh` is not a directory' \
  && ok "check warns when the static root is a file" || bad "check warns when the static root is a file" "$($BIN check -c tmp/bad9.yaml 2>&1 | grep -iE 'root|directory' | head -3)"
# 一条连接的读缓冲小于 1 KiB 就装不下请求行加几个头,那是要把尺寸写错了;报错要说清下限与实际值
cat > tmp/bad10.yaml <<'YAML'
listen:
  - id: web
    addr: "127.0.0.1:18099"
    connection_read_buffer: 512
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations: [{path: /, root: /tmp}]
YAML
$BIN check -c tmp/bad10.yaml 2>&1 | grep -q 'connection_read_buffer` must be at least 1024 bytes, `512` is 512' \
  && ok "check rejects a read buffer below 1 KiB" || bad "check rejects a read buffer below 1 KiB" "$($BIN check -c tmp/bad10.yaml 2>&1 | head -3)"
# 但一个 TLS 口上写 8k 只是慢(每条 TLS 记录被拆开),不是错 —— warn,不是 error
sed 's/connection_read_buffer: 512/connection_read_buffer: 8k/; s/addr: "127.0.0.1:18099"/addr: "127.0.0.1:18099"\n    tls: {cert: \/Users\/xxf\/work\/orbweb\/tmp\/tls\/tls.test.crt, key: \/Users\/xxf\/work\/orbweb\/tmp\/tls\/tls.test.key}/' tmp/bad10.yaml > tmp/warn10.yaml
$BIN check -c tmp/warn10.yaml 2>&1 | grep -q 'below the 16 KiB TLS record' \
  && ok "check warns about a TLS read buffer below one record" || bad "check warns about a TLS read buffer below one record" "$($BIN check -c tmp/warn10.yaml 2>&1 | head -3)"
[ "$($BIN check -c tmp/warn10.yaml >/dev/null 2>&1; echo $?)" = 0 ] && ok "and still accepts it" || bad "and still accepts it" "non-zero exit"

# ...and says nothing when it is there (`tmp` itself: it holds the fixtures)
cat > tmp/good9.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18099"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /, root: $PWD/tmp}
YAML
$BIN check -c tmp/good9.yaml 2>&1 | grep -qE 'is not a directory|cannot be read' \
  && bad "a present root is not warned about" "$($BIN check -c tmp/good9.yaml 2>&1 | grep -iE 'directory|read' | head -2)" \
  || ok "a present root is not warned about"
# A configuration directory the service cannot write rejects every reload (the candidate is
# validated by a probe file written next to the entry file) — while `orbweb reload` still exited 0,
# because that exit code only ever meant the signal arrived. Root ignores the mode bits, so the
# check only runs as an unprivileged user.
if [ "$(id -u)" != 0 ]; then
  rm -rf tmp/ro-conf && mkdir -p tmp/ro-conf
  cp $CFG tmp/ro-conf/orbweb.yaml
  chmod 555 tmp/ro-conf
  $BIN check -c tmp/ro-conf/orbweb.yaml 2>&1 | grep -q 'cannot be written' \
    && ok "check warns when the configuration directory is read-only" || bad "check warns when the configuration directory is read-only" "$($BIN check -c tmp/ro-conf/orbweb.yaml 2>&1 | head -3)"
  want "reload refuses up front when the configuration directory is read-only" \
    "$($BIN reload -c tmp/ro-conf/orbweb.yaml >/dev/null 2>&1; echo $?)" "1"
  chmod 755 tmp/ro-conf
  rm -rf tmp/ro-conf
fi
cat > tmp/bad10.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18099"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /up, root: $PWD/tmp, fallback: ../outside.html}
      - {path: /bare, fallback: /index.html}
YAML
$BIN check -c tmp/bad10.yaml 2>&1 | grep -q 'fallback` must be an absolute path' \
  && ok "check rejects a fallback that walks out of the base" || bad "check rejects a fallback that walks out of the base" "$($BIN check -c tmp/bad10.yaml 2>&1 | grep -i fallback | head -2)"
$BIN check -c tmp/bad10.yaml 2>&1 | grep -q 'fallback` needs `root` or `alias`' \
  && ok "check rejects a fallback on a location that serves no files" || bad "check rejects a fallback on a location that serves no files" "$($BIN check -c tmp/bad10.yaml 2>&1 | grep -i fallback | head -2)"
# 入口文件不在是 warn 不是 error:配置常常先于构建产物落地(和静态根同一条理由)。
cat > tmp/good10.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18099"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /gone, root: $PWD/tmp, fallback: /definitely-not-here.html}
      - {path: /here, root: $PWD/tmp, fallback: /m2_check.sh}
YAML
$BIN check -c tmp/good10.yaml 2>&1 | grep -q 'location #0.*definitely-not-here.html` is not a file' \
  && ok "check warns when the fallback file is not there" || bad "check warns when the fallback file is not there" "$($BIN check -c tmp/good10.yaml 2>&1 | grep -i fallback | head -2)"
$BIN check -c tmp/good10.yaml 2>&1 | grep -q 'location #1.*is not a file' \
  && bad "a present fallback file is not warned about" "$($BIN check -c tmp/good10.yaml 2>&1 | grep -i fallback | head -2)" \
  || ok "a present fallback file is not warned about"
# redirect_https on a site that only hangs on TLS listeners has no plaintext request to redirect.
cat > tmp/bad11.yaml <<YAML
listen:
  - {id: tls, addr: "127.0.0.1:18499", tls: {cert: $PWD/tmp/tls/tls.test.crt, key: $PWD/tmp/tls/tls.test.key}}
sites:
  - name: s
    server_names: [s.test]
    listen: [tls]
    redirect_https: true
    locations:
      - {path: /, return: 200}
YAML
cat > tmp/bad12.yaml <<YAML
listen:
  - {id: tls, addr: "127.0.0.1:18499", tls: {cert: $PWD/tmp/tls/tls.test.crt, key: $PWD/tmp/tls/tls.test.key}}
sites:
  - name: s
    server_names: [s.test]
    listen: [tls]
    locations:
      - {path: /, return: 200, redirect_https: true}
YAML
$BIN check -c tmp/bad12.yaml 2>&1 | grep -q 'location #0.*nothing to redirect' \
  && ok "check warns when a location's redirect_https names only TLS listeners" || bad "check warns when a location's redirect_https names only TLS listeners" "$($BIN check -c tmp/bad12.yaml 2>&1 | grep -i redirect | head -2)"
# 一条链:形状按每一环查,空链没有可回落的目标。
cat > tmp/bad13.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18498"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /, root: $PWD/tmp/web, fallback: [/index.html, ../outside.html]}
      - {path: /e, root: $PWD/tmp/web, fallback: []}
YAML
$BIN check -c tmp/bad13.yaml 2>&1 | grep -q 'fallback` must be an absolute path' \
  && ok "check rejects a bad link inside a fallback chain" || bad "check rejects a bad link inside a fallback chain" "$($BIN check -c tmp/bad13.yaml 2>&1 | grep -i fallback | head -2)"
$BIN check -c tmp/bad13.yaml 2>&1 | grep -q 'fallback` is an empty list' \
  && ok "check rejects an empty fallback chain" || bad "check rejects an empty fallback chain" "$($BIN check -c tmp/bad13.yaml 2>&1 | grep -i fallback | head -2)"
# 链里有一环在就不吵;一个都不在才说,而且说清缺的是哪几个。
# 校验发生在静态夹具重建前,干净工作区也要先有那一环。
mkdir -p tmp/web
[ -f tmp/web/index.html ] || printf 'index\n' > tmp/web/index.html
cat > tmp/good11.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18498"}]
sites:
  - name: some
    server_names: [some.test]
    listen: [web]
    locations:
      - {path: /, root: $PWD/tmp/web, fallback: [/nope-a.html, /index.html]}
  - name: none
    server_names: [none.test]
    listen: [web]
    locations:
      - {path: /, root: $PWD/tmp/web, fallback: [/nope-a.html, /nope-b.html]}
YAML
want "only the site whose chain is entirely missing is warned about" \
  "$($BIN check -c tmp/good11.yaml 2>&1 | grep -c 'no `fallback` file exists')" "1"
$BIN check -c tmp/good11.yaml 2>&1 | grep 'no `fallback` file exists' | grep -q 'site `none`' \
  && ok "and the warning names that site and the links it is missing" || bad "and the warning names that site and the links it is missing" "$($BIN check -c tmp/good11.yaml 2>&1 | grep -i fallback | head -2)"
$BIN check -c tmp/bad11.yaml 2>&1 | grep -q 'nothing to redirect' \
  && ok "check warns when redirect_https names only TLS listeners" || bad "check warns when redirect_https names only TLS listeners" "$($BIN check -c tmp/bad11.yaml 2>&1 | grep -i redirect | head -2)"
$BIN check -c $CFG 2>&1 | grep -q 'nothing to redirect' \
  && bad "a site with a plain listener is not warned about" "$($BIN check -c $CFG 2>&1 | grep -i redirect | head -2)" \
  || ok "a site with a plain listener is not warned about"

rm -f tmp/bad.yaml tmp/bad2.yaml tmp/bad3.yaml tmp/bad4.yaml tmp/bad5.yaml tmp/bad6.yaml \
      tmp/bad7.yaml tmp/bad8.yaml tmp/bad9.yaml tmp/good9.yaml tmp/bad10.yaml tmp/good10.yaml \
      tmp/bad11.yaml tmp/bad12.yaml tmp/bad13.yaml tmp/good11.yaml \
      tmp/bad11.yaml tmp/dup.yaml tmp/htpasswd-bad tmp/htpasswd-ok tmp/lc_slow_* tmp/lc_fast_*

# --- servers ----------------------------------------------------------------
want "run --test preflights and exits" "$($BIN run -c $CFG --test >/dev/null 2>&1; echo $?)" "0"
# The doc root is rebuilt every run, so the check runs the same way on a clean tree: a directory
# behind a guard, a non-ASCII directory name, and a file the worker may stat but not read.
chmod -R u+rwX tmp/web 2>/dev/null
rm -rf tmp/web
mkdir -p tmp/web/admin tmp/web/sub tmp/web/listing "tmp/web/café"
head -c 100 /dev/zero | tr '\0' 'x' > tmp/web/data.txt
# Bigger than one read chunk (64 KiB): `serve_file` streams that in pieces from the blocking pool
# instead of answering from the bytes it read when it opened the file, and a `Range` inside such a
# file has to seek rather than slice. Byte at offset i is `i % 10`, so any range's content is
# computable without keeping a second copy of the fixture around.
python3 -c "open('tmp/web/big.txt','w').write(''.join(str(i % 10) for i in range(200 * 1024)))"
printf '<h1>root index</h1>' > tmp/web/index.html
printf 'top secret\n' > tmp/web/admin/secret.txt
printf '<h1>sub index</h1><a href="rel.txt">rel</a>' > tmp/web/sub/index.html
printf 'relative target\n' > tmp/web/sub/rel.txt
printf 'listing only\n' > tmp/web/listing/nofile.txt
# 预压缩的替身:旁边有 `.gz` 时 orbweb 直接发那一份字节(校验符也按它算),没有才当场压。
printf 'the bytes a shipped .gz stands for, repeated aaaaaaaaaaaaaaaaaaaaaaaaaa\n' > tmp/web/side.txt
gzip -9 -c tmp/web/side.txt > tmp/web/side.txt.gz
# 短到不值得压:2 字节,gzip 的头与尾比省下来的还多
printf 'xy\n' > tmp/web/tiny.txt
# 替身的两种「不是普通文件」:目录(能 open,读时才失败)与软链接(根外的目标没人证明过)
mkdir -p tmp/web/dirdesc.txt.gz
printf 'the configured file, not a directory pretending to be a gzip\n' > tmp/web/dirdesc.txt
ln -sf /etc/hosts tmp/web/linkdesc.txt.gz
printf 'the configured file, because the .gz points outside the root\n' > tmp/web/linkdesc.txt
printf 'x\n' > tmp/web/unreadable.txt
chmod 000 tmp/web/unreadable.txt
rm -f tmp/access.log tmp/error.log tmp/site-access.log
python3 tmp/echo.py 19001 a1 & E1=$!
python3 tmp/echo.py 19002 a2 & E2=$!
python3 tmp/echo.py 19003 slow & E3=$!
python3 tmp/echo.py 19004 hang & E4=$!
$BIN run -c $CFG > tmp/run.log 2>&1 & ORB=$!
# 等 200,不等「curl 成功」:502 也算 curl 成功,那时后端还没起来。
for _ in $(seq 80); do
  [ "$(curl -sS -m 1 -o /dev/null -w '%{http_code}' -H 'Host: app.test' "$BASE/healthz")" = 200 ] && break
  sleep 0.25
done

# --- routing ----------------------------------------------------------------
out=$(req app.test /healthz); want "return 200 body" "$(printf '%s' "$out" | tail -n +2)" "orbweb ok"
has "return location applies its header map" "$(hdrs app.test /healthz)" 'x-returned: yes'
out=$(req nobody.test /); want "default site 404" "$(printf '%s' "$out" | head -1)" "404"

# --- proxying, headers, weighting -------------------------------------------
out=$(req app.test /); code=$(printf '%s' "$out" | head -1); body=$(printf '%s' "$out" | tail -n +2)
want "proxy 200" "$code" "200"
has "XFF carries the client" "$body" '"xff": "127.0.0.1"'
has "request_headers applied" "$body" '"xa": "one"'
has "response_headers applied" "$(hdrs app.test /)" 'x-site: app'
# 1 KiB 读缓冲的那张口(`tiny`,18089):一个 6 KiB 的请求头比缓冲大六倍,拼不回来就是 400/挂不上
TINY=http://127.0.0.1:18089
# (`md5_of` is defined further down, so the digests here are spelled out rather than borrowed.)
digest() { python3 -c 'import hashlib,sys;print(hashlib.md5(sys.stdin.buffer.read()).hexdigest())'; }
want "a request head six times the read buffer still gets served" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H "X-Big: $(python3 -c 'print("a"*6000)')" "$TINY/data.txt" 2>/dev/null)" "200"
want "and the body is the file, not a truncated read" \
  "$(curl -sS -m 10 -H 'Host: static.test' -H "X-Big: $(python3 -c 'print("a"*6000)')" "$TINY/data.txt" 2>/dev/null | digest)" \
  "$(digest < tmp/web/data.txt)"

has "validator on static 200" "$(hdrs static.test /data.txt)" 'accept-ranges: bytes'
a1=0; a2=0
for _ in $(seq 6); do
  case "$(req app.test /)" in *'"backend": "a1"'*) a1=$((a1+1));; *'"backend": "a2"'*) a2=$((a2+1));; esac
done
[ "$a1" -ge 1 ] && [ "$a2" -ge 3 ] && ok "weighted 1:2 spread (a1=$a1 a2=$a2)" || bad "weighted 1:2 spread" "a1=$a1 a2=$a2"
want "Host kept by default" "$(req app.test / | grep -o '"host": "app.test"')" '"host": "app.test"'

# --- Server -----------------------------------------------------------------
# 回源的响应本来带的是后端的名字(python 的 http.server 会写 `Server: Python/...`),
# orbweb 自己生成的那些本来一个字都不写,pingora 的错误页本来写 `Server: Pingora`。
has "a proxied response says who proxied it" "$(hdrs app.test /)" 'server: orbweb'
hasnt "and not who the backend was" "$(hdrs app.test /)" 'server: python'
has "a return location says it too" "$(hdrs app.test /healthz)" 'server: orbweb'
has "a static file says it too" "$(hdrs static.test /data.txt)" 'server: orbweb'
has "an unknown host's 404 says it too" "$(hdrs nobody.test /)" 'server: orbweb'
has "a refused request says it too" "$(hdrs deny.test /)" 'server: orbweb'
has "a 413 from the body cap says it too" \
  "$(curl -sS -m 5 -D - -o /dev/null -H 'Host: body.test' -X POST --data-binary @/dev/null "$BASE/" | tr -d '\r' | tr '[:upper:]' '[:lower:]')" 'server: orbweb'
hasnt "clear_response_headers takes it off" "$(hdrs srv.test /clear)" 'server:'
has "response_headers replaces it" "$(hdrs srv.test /custom)" 'server: not-orbweb'
has "and the default holds where neither is written" "$(hdrs srv.test /)" 'server: orbweb'

# --- access control ---------------------------------------------------------
want "deny 127.0.0.0/8 -> 403" "$(status deny.test /)" "403"

# --- basic auth -------------------------------------------------------------
want "no credentials -> 401" "$(status auth.test /)" "401"
has "challenge names the realm" "$(hdrs auth.test /)" 'www-authenticate: basic realm="orbweb test"'
want "wrong password -> 401" "$(status auth.test / 'Authorization: Basic YWxpY2U6YmFk')" "401"
want "plain entry -> 200" "$(status auth.test / 'Authorization: Basic YWxpY2U6c2VjcmV0')" "200"
want "bcrypt entry -> 200" "$(status auth.test / 'Authorization: Basic Ym9iOmh1bnRlcjI=')" "200"

# --- least_conn ---------------------------------------------------------------
# 三条 500ms 的请求先占住两条后端(一人至少一条),150ms 后再放三条「立刻返回」的:
# least_conn 看谁在忙,快的三条全该落到当时在途少的那条上。round_robin 只会把它们平分,
# 跟谁在忙没关系 —— 这条断言就是用来区分这两种挑法的。
rm -f tmp/lc_slow_* tmp/lc_fast_*
slow_pids=""
for i in 1 2 3; do
  curl -sS -m 5 -H 'Host: lc.test' "$BASE/slow?ms=500" > "tmp/lc_slow_$i" & slow_pids="$slow_pids $!"
done
sleep 0.15
# 快的三条一条接一条发:并发发的话它们会互相把对方算成「在途」,并列之后按 key 轮转就说不清
# 该落谁了;串行才问得出「此刻谁最闲」这一个事实。
for i in 1 2 3; do
  curl -sS -m 5 -H 'Host: lc.test' "$BASE/slow?ms=1" > "tmp/lc_fast_$i"
done
wait $slow_pids
# 后端名是 body 的第一格:`a1 slow`
fast_names=$(cat tmp/lc_fast_* | awk '{print $1}' | sort -u)
want "快的三条落在同一条后端上" "$(printf '%s\n' "$fast_names" | wc -l | tr -d ' ')" "1"
slow_majority=$(cat tmp/lc_slow_* | awk '{print $1}' | sort | uniq -c | sort -rn | awk 'NR==1 {print $2}')
if [ -n "$fast_names" ] && [ "$fast_names" != "$slow_majority" ]; then
  ok "落点正是当时在途少的那条(慢的那条占了 $slow_majority)"
else
  bad "落点正是当时在途少的那条" "fast=$fast_names slow-majority=$slow_majority"
fi
# 上一批的计数还得干净:再放三条慢的还能摊到两条后端上。没归还的话那条「一直在忙」的后端
# 再也不会被选中,三条会全挤到另一条上。
for i in 1 2 3; do
  curl -sS -m 5 -H 'Host: lc.test' "$BASE/slow?ms=200" > "tmp/lc_slow_$i" & slow_pids="$slow_pids $!"
done
wait $slow_pids
want "上一批的计数还得干净" "$(cat tmp/lc_slow_* | awk '{print $1}' | sort -u | wc -l | tr -d ' ')" "2"
rm -f tmp/lc_slow_* tmp/lc_fast_*

# --- 门禁写在 location 上 -----------------------------------------------------
CAROL=$(printf 'carol:loc' | base64 | tr -d '\n')
ALICE=$(printf 'alice:secret' | base64 | tr -d '\n')
# 站点把回环 deny 了,这条 location 自己的名单把门开回来 —— 整份替换,不是合并。
want "站点名单管到的路径 -> 403" "$(status gate.test /inherited "Authorization: Basic $ALICE")" "403"
has "realm 用的是 location 自己那一份" "$(hdrs gate.test /open)" 'www-authenticate: basic realm="location gate"'
want "站点的用户在 location 自己的文件里不算数" "$(status gate.test /open "Authorization: Basic $ALICE")" "401"
want "location 文件里的用户 -> 200" "$(status gate.test /open "Authorization: Basic $CAROL")" "200"
# 落点说了算:`/via` 自己写的证词不作数,它落在 `/strict`,问的是站点那份。
want "rewrite 落点的门禁才作数" "$(status gate.test /via "Authorization: Basic $CAROL")" "401"
want "落点认的是站点的用户" "$(status gate.test /via "Authorization: Basic $ALICE")" "200"
# 自己的 limits 用自己的桶:这里打爆,站点那份 1000/s 原封不动。
codes=""
for _ in 1 2 3 4 5 6; do
  codes="$codes$(status gate.test /strict "Authorization: Basic $ALICE") "
done
case "$codes" in *429*) ok "location 自己的 limits 会打爆";; *) bad "location 自己的 limits 会打爆" "$codes";; esac
want "同一时刻站点那份桶没被拖下水" "$(status gate.test /open "Authorization: Basic $CAROL")" "200"
# 什么 location 都没落上的路径先过站点的门禁再 404:藏在 auth 后面的站点不会把「哪些路径存在」说出去。
want "没落上 location 的路径先要证词" "$(status gate.test /nothing)" "401"
# the limiter is in front of the password check, so an unauthenticated flood is capped
codes=""
for _ in $(seq 6); do codes="$codes$(status both.test /)"; done
has "rate limit refuses before auth" "$codes" "429"
has "unauthenticated but within rate -> 401" "$codes" "401"
sleep 2

# --- rate limit -------------------------------------------------------------
codes=""
for _ in $(seq 8); do codes="$codes$(status rate.test /)"; done
has "burst then 429" "$codes" "429"
has "some requests pass" "$codes" "200"
has "Retry-After on 429" "$(hdrs rate.test /)" 'retry-after:'
sleep 2
want "bucket refills" "$(status rate.test /)" "200"

# --- concurrency limit ------------------------------------------------------
pids=""
for i in 1 2 3; do
  (curl -sS -m 10 -D - -o /dev/null -H 'Host: conn.test' "$BASE/?ms=1200" \
    | tr -d '\r' | tr '[:upper:]' '[:lower:]' > "/tmp/orb_conc.$i") &
  pids="$pids $!"
done
wait $pids
cat /tmp/orb_conc.1 /tmp/orb_conc.2 /tmp/orb_conc.3 > /tmp/orb_conc
conc=$(grep -io '^http/[0-9.]* [0-9]*' /tmp/orb_conc | awk '{print $2}' | sort | tr '\n' ' ')
has "third concurrent request refused" "$conc" "503"
has "concurrent survivors pass" "$conc" "200"
has "concurrency refusal honours retry_after" "$(cat /tmp/orb_conc)" 'retry-after: 7'
sleep 2

# --- static files -----------------------------------------------------------
body=$(req static.test /data.txt | tail -n +2)
want "static body" "${#body}" "100"
h=$(hdrs static.test /data.txt | tr -d '\r')
has "content type" "$h" 'content-type: text/plain'
etag=$(printf '%s' "$h" | tr -d '\r' | grep -i '^etag:' | sed 's/^[Ee][Tt]ag: //')
[ -n "$etag" ] && ok "etag present" || bad "etag present" "missing"
want "metadata tag does not assert byte identity" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H "If-None-Match: $etag" "$BASE/data.txt")" "200"
want "if-none-match existence condition -> 304" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H 'If-None-Match: *' "$BASE/data.txt")" "304"
want "range -> 206" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H 'Range: bytes=0-9' "$BASE/data.txt")" "206"
has "content-range" "$(curl -sS -m 5 -D - -o /dev/null -H 'Host: static.test' -H 'Range: bytes=0-9' "$BASE/data.txt" | tr -d '\r')" 'Content-Range: bytes 0-9/100'
want "unsatisfiable range -> 416" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H 'Range: bytes=200-300' "$BASE/data.txt")" "416"
# 前置条件:先问"还是那份吗",再谈新鲜度。
want "If-Match rejects the file's weak tag" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H "If-Match: $etag" "$BASE/data.txt")" "412"
want "If-Match: * -> 200" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H 'If-Match: *' "$BASE/data.txt")" "200"
want "If-Match with another file's tag -> 412" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H 'If-Match: "1-1"' "$BASE/data.txt")" "412"
want "a 412 sends no body" \
  "$(curl -sS -m 5 -o /dev/null -w '%{size_download}' -H 'Host: static.test' -H 'If-Match: "1-1"' "$BASE/data.txt")" "0"
has "a 412 says what is actually there" "$(hdrs static.test /data.txt 'If-Match: "1-1"')" "etag: $etag"
want "a strong spelling of the weak tag still does not satisfy If-Match" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H "If-Match: ${etag#w/}" "$BASE/data.txt")" "412"
want "If-Match outranks the 304 the same request would get" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H 'If-Match: "1-1"' -H 'If-None-Match: *' "$BASE/data.txt")" "412"
lm=$(printf '%s' "$h" | tr -d '\r' | grep -i '^last-modified:' | sed 's/^[Ll]ast-[Mm]odified: //')
want "If-Unmodified-Since before the file -> 412" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H 'If-Unmodified-Since: Thu, 01 Jan 1970 00:00:00 GMT' "$BASE/data.txt")" "412"
want "If-Unmodified-Since at the file's own date -> 200" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H "If-Unmodified-Since: $lm" "$BASE/data.txt")" "200"
# 多区间:一个 206,里面按客户端给的顺序一段一段。
curl -sS -m 5 -D /tmp/orb_mr.h -o /tmp/orb_mr.body -H 'Host: static.test' -H 'Range: bytes=0-1,4-5' "$BASE/data.txt"
want "multi-range -> 206" "$(head -1 /tmp/orb_mr.h | tr -d '\r' | awk '{print $2}')" "206"
has "multi-range names the multipart envelope" \
  "$(tr -d '\r' < /tmp/orb_mr.h | tr '[:upper:]' '[:lower:]')" 'content-type: multipart/byteranges; boundary='
want "the envelope's Content-Length is the body's real size" \
  "$(tr -d '\r' < /tmp/orb_mr.h | tr '[:upper:]' '[:lower:]' | sed -n 's/^content-length: //p' | tr -d '[:space:]')" \
  "$(wc -c < /tmp/orb_mr.body | tr -d ' ')"
# 区间个数封顶 512:超过就整个不理这个 Range,发整份文件。每段信封都有自己的开销与一次读,
# 不设上限就是拿几 KiB 的请求头换几 MiB 的响应(RFC 9110 14.2 允许这么做,nginx 的 max_ranges 同理)。
over_ranges=$(python3 -c "print('0-0,' * 512 + '0-1')")
want "513 range instances are ignored and the whole file goes out" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: static.test' -H "Range: bytes=$over_ranges" "$BASE/data.txt")" \
  "200 $(wc -c < tmp/web/data.txt | tr -d ' ')"
want "while 512 of them still get an envelope" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: static.test' -H "Range: bytes=$(python3 -c "print('0-0,' * 511 + '0-1')")" "$BASE/data.txt")" "206"
md5_of() { python3 -c "import hashlib,sys;print(hashlib.md5(sys.stdin.buffer.read()).hexdigest())"; }
multipart_md5() { # 按头里的 boundary 重算一份应有的 body,和实际收到的比
  python3 - "$1" "$2" "$3" "$4" <<'PY'
import re, hashlib, sys
head = open(sys.argv[1], 'rb').read().decode('latin1')
boundary = re.search(r'boundary=(\S+)', head).group(1)
path, parts = sys.argv[2], [tuple(map(int, p.split('-'))) for p in sys.argv[3].split(',')]
data = open(path, 'rb').read()
out = b''
for s, e in parts:
    out += ('--%s\r\nContent-Type: %s\r\nContent-Range: bytes %d-%d/%d\r\n\r\n'
            % (boundary, sys.argv[4], s, e, len(data))).encode() + data[s:e + 1] + b'\r\n'
out += ('--%s--\r\n' % boundary).encode()
print(hashlib.md5(out).hexdigest())
PY
}
want "the multipart body is the framing and bytes the parts asked for" \
  "$(md5_of < /tmp/orb_mr.body)" "$(multipart_md5 /tmp/orb_mr.h tmp/web/data.txt 0-1,4-5 text/plain)"
want "a part dropped for being past the end leaves a single-range 206" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: static.test' -H 'Range: bytes=0-1,200-300' "$BASE/data.txt")" "206 2"
curl -sS -m 10 -D /tmp/orb_mrb.h -o /tmp/orb_mrb.body -H 'Host: static.test' -H 'Range: bytes=100-101,150000-150049' "$BASE/big.txt"
want "parts of a file bigger than one read chunk are the right bytes" \
  "$(md5_of < /tmp/orb_mrb.body)" "$(multipart_md5 /tmp/orb_mrb.h tmp/web/big.txt 100-101,150000-150049 text/plain)"
want "HEAD of a multi-range says the size and sends nothing" \
  "$(curl -sS -m 10 -I -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: static.test' -H 'Range: bytes=0-1,4-5' "$BASE/data.txt")" "206 0"
slice_md5() { python3 -c "import hashlib,sys;print(hashlib.md5(open(sys.argv[1],'rb').read()[int(sys.argv[2]):int(sys.argv[3])+1]).hexdigest())" "$1" "$2" "$3"; }
want "a file larger than one read chunk arrives whole" \
  "$(curl -sS -m 10 -H 'Host: static.test' "$BASE/big.txt" | md5_of)" "$(md5_of < tmp/web/big.txt)"
want "a range across the chunk boundary gets its own bytes" \
  "$(curl -sS -m 10 -H 'Host: static.test' -H 'Range: bytes=65500-65600' "$BASE/big.txt" | md5_of)" \
  "$(slice_md5 tmp/web/big.txt 65500 65600)"
want "a range beyond the first chunk gets its own bytes" \
  "$(curl -sS -m 10 -H 'Host: static.test' -H 'Range: bytes=150000-150099' "$BASE/big.txt" | md5_of)" \
  "$(slice_md5 tmp/web/big.txt 150000 150099)"
has "a range inside a large file says which bytes of how many" \
  "$(hdrs static.test /big.txt 'Range: bytes=150000-150099')" 'content-range: bytes 150000-150099/204800'
want "a large file still answers HEAD with no body" \
  "$(curl -sS -m 10 -I -H 'Host: static.test' "$BASE/big.txt" | tr -d '\r' | tr '[:upper:]' '[:lower:]' | sed -n 's/^content-length: //p' | tr -d '[:space:]')" "204800"
want "index file served" "$(req static.test / | tail -n +2)" "<h1>root index</h1>"
want "directory redirects" "$(hdrs static.test /sub | grep '^location:')" 'location: /sub/'
want "redirect keeps the query" "$(hdrs static.test '/sub?a=1' | grep '^location:')" 'location: /sub/?a=1'
want "redirected directory serves index" "$(req static.test /sub/ | tail -n +2)" '<h1>sub index</h1><a href="rel.txt">rel</a>'
has "autoindex lists entries" "$(req static.test /listing/ | tail -n +2)" 'nofile.txt'
want "missing file -> 404" "$(status static.test /nope.txt)" "404"
want "traversal does not escape the root -> 404" "$(status static.test /%2e%2e%2f%2e%2e%2f%2e%2e%2fetc/passwd)" "404"
want "POST to static -> 405" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X POST -H 'Host: static.test' "$BASE/data.txt")" "405"
has "static location applies its header map" "$(hdrs static.test /data.txt)" 'x-static: yes'
want "unreadable file -> 403" "$(status static.test /unreadable.txt)" "403"
want "weak If-Range cannot authorize a partial response" "$(curl -sS -m 5 -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: static.test' -H "If-Range: $etag" -H 'Range: bytes=5-' "$BASE/data.txt")" "200 100"
want "If-Range from an older file -> full 200" "$(curl -sS -m 5 -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: static.test' -H 'If-Range: "1-1"' -H 'Range: bytes=5-9' "$BASE/data.txt")" "200 100"
want "non-ascii directory keeps its Location" "$(hdrs static.test /café | grep '^location:')" 'location: /caf%c3%a9/'

# --- 小热文件的字节缓存(server.file_cache)------------------------------------
# 另起一个开启字节缓存的进程,验证缓存命中仍检查文件身份并及时发现就地改写。
mkdir -p tmp/fcache-web
printf 'abcdefgh' > tmp/fcache-web/a.txt
cat > tmp/fcache.yaml <<'YAML'
server:
  threads: 1
  pid_file: /tmp/orbweb_fcache.pid
  upgrade_sock: /tmp/orbweb_fcache.sock
  error_log: tmp/fcache-error.log
  access_log: {enabled: false}
  file_cache: 1m
listen:
  - {id: web, addr: "127.0.0.1:18101"}
sites:
  - name: f
    server_names: [f.test]
    listen: [web]
    locations:
      - path: /
        root: fcache-web
        index: [a.txt]
        gzip: true
YAML
$BIN run -c tmp/fcache.yaml > tmp/fcache-run.log 2>&1 & FC=$!
for _ in $(seq 50); do
  curl -fsS -m 1 -o /dev/null http://127.0.0.1:18101/a.txt 2>/dev/null && break
  sleep 0.2
done
FCB=http://127.0.0.1:18101
want "第一份字节是从磁盘上来的" "$(curl -sS -m 10 -H 'Host: f.test' "$FCB/a.txt" 2>/dev/null)" "abcdefgh"
# 就地改写后,新的文件元数据使旧缓存条目失效。
printf 'XYZ' > tmp/fcache-web/a.txt
want "窗口之内改写的字节立即可见" "$(curl -sS -m 10 -H 'Host: f.test' "$FCB/a.txt" 2>/dev/null)" "XYZ"
fcetag=$(curl -sS -m 10 -D - -o /dev/null -H 'Host: f.test' "$FCB/a.txt" 2>/dev/null | tr -d '\r' \
  | awk -F': ' '/^[Ee][Tt]ag:/{print $2}')
want "元数据标签不作为表示身份的保证" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: f.test' -H "If-None-Match: $fcetag" "$FCB/a.txt" 2>/dev/null)" "200"
# 区间也从同一份字节里切:缓存里那份没有描述符可以回去读第二个块
want "单区间是从缓存的字节里切的" \
  "$(curl -sS -m 10 -H 'Host: f.test' -r 0-2 "$FCB/a.txt" 2>/dev/null)" "XYZ"
# 这一条以前红的时候只留下「数出来 1」:curl 的报错进了 /dev/null,正文也没留。
# 现在把整发请求的原始字节、退出码与 size_download 留在 tmp/ 下,红了直接看是哪一截不对。
mp_w=$(curl -sS -m 10 -D tmp/m2-multipart.h -o tmp/m2-multipart.b -H 'Host: f.test' -r 0-0,2-2 \
  -w '%{http_code} size=%{size_download}' "$FCB/a.txt" 2>tmp/m2-multipart.err)
mp_rc=$?
mp_n=$(tr -d '\r' < tmp/m2-multipart.b | tr -d ' ' | grep -cE '^X$|^Z$')
if [ "$mp_n" != "2" ]; then
  printf '     诊断:curl rc=%s 状态/字节=%s\n' "$mp_rc" "$mp_w"
  printf '     stderr:%s\n' "$(tr '\n' '|' < tmp/m2-multipart.err)"
  printf '     头:%s\n' "$(tr -d '\r' < tmp/m2-multipart.h | tr '\n' '|')"
  printf '     正文 %s 字节:%s\n' "$(wc -c < tmp/m2-multipart.b | tr -d ' ')" \
    "$(od -c tmp/m2-multipart.b | tr -s ' ' | tr '\n' '|')"
fi
want "多区间也是,而且每一段都在" "$mp_n" "2"
# 只数「几段在」挡不住信封本身回退:Content-Range 写错、段间 CRLF 丢了、CL 与实发不一致都还能数出 2。
# 边界从响应头里取,不写死常量;期望正文按 RFC 2046 的写法逐字节拼(CRLF 属于分隔符)。
mp_b=$(tr -d '\r' < tmp/m2-multipart.h | sed -n 's/.*boundary=\([^;]*\).*/\1/p' | head -1)
printf -- '--%s\r\nContent-Type: text/plain\r\nContent-Range: bytes 0-0/3\r\n\r\nX\r\n' "$mp_b" > tmp/m2-multipart.want
printf -- '--%s\r\nContent-Type: text/plain\r\nContent-Range: bytes 2-2/3\r\n\r\nZ\r\n' "$mp_b" >> tmp/m2-multipart.want
printf -- '--%s--\r\n' "$mp_b" >> tmp/m2-multipart.want
if cmp -s tmp/m2-multipart.b tmp/m2-multipart.want; then
  ok "多区间的信封逐字节对得上"
else
  bad "多区间的信封逐字节对得上" "$(cmp tmp/m2-multipart.b tmp/m2-multipart.want 2>&1 | head -1)"
fi
want "信封的 Content-Length 与实发字节一致" \
  "$(tr -d '\r' < tmp/m2-multipart.h | awk -F': ' 'tolower($1)=="content-length"{print $2}')" \
  "$(wc -c < tmp/m2-multipart.b | tr -d ' ')"
# 压缩过的那一份也进表:进表的是这次真正发出去的字节,不是被它代表的那个文件
printf 'plain text for the sidecar\n' > tmp/fcache-web/g.txt
python3 -c "import gzip;open('tmp/fcache-web/g.txt.gz','wb').write(gzip.compress(b'plain text for the sidecar\n'))"
gzof() { curl -sS -m 10 -D - -o "/tmp/orb_$1" -H 'Host: f.test' -H 'Accept-Encoding: gzip' "$FCB/g.txt" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]'; }
has "旁边有 .gz 就发那一份字节" "$(gzof gz1)" 'content-encoding: gzip'
want "解开来就是那个文件" "$(gunzip -c /tmp/orb_gz1 2>/dev/null)" "plain text for the sidecar"
has "第二次从表里拿,还是那一份 gzip" "$(gzof gz2)" 'content-encoding: gzip'
want "从表里拿的那份也解得开" "$(gunzip -c /tmp/orb_gz2 2>/dev/null)" "plain text for the sidecar"
has "两种编码都提一句" "$(gzof gz2)" 'vary: accept-encoding'
rm -f /tmp/orb_gz1 /tmp/orb_gz2

# 窗口自己会走完:不用 reload,也不用重启
sleep 1.2
want "窗口过去之后就是磁盘上那份了" "$(curl -sS -m 10 -H 'Host: f.test' "$FCB/a.txt" 2>/dev/null)" "XYZ"
# 比预算还大的文件不进缓存,该流还是流
dd if=/dev/urandom of=tmp/fcache-web/big.bin bs=1024 count=2048 2>/dev/null
want "比整张表还大的文件照样发得出去" \
  "$(curl -sS -m 20 -o /tmp/orb_big -w '%{http_code} %{size_download}' -H 'Host: f.test' "$FCB/big.bin" 2>/dev/null)" \
  "200 2097152"
kill "$FC" 2>/dev/null
wait "$FC" 2>/dev/null
rm -rf tmp/fcache-web tmp/fcache.yaml tmp/fcache-run.log

# --- 静态压缩 ---------------------------------------------------------------
# 同一份目录,gzip 开着:旁边有 `.gz` 就直接发那一份字节,没有就当场压。
gzhdrs() { # gzhdrs PATH [AE] -> gz.test 的响应头(小写)
  if [ -n "${2:-}" ]; then
    curl -sS -m 10 -D - -o /dev/null -H 'Host: gz.test' -H "Accept-Encoding: $2" "$BASE$1" 2>/dev/null
  else
    curl -sS -m 10 -D - -o /dev/null -H 'Host: gz.test' "$BASE$1" 2>/dev/null
  fi | tr -d '\r' | tr '[:upper:]' '[:lower:]'
}
has "a static file is compressed for a client that can take gzip" "$(gzhdrs /data.txt gzip)" 'content-encoding: gzip'
has "and the answer says it depends on Accept-Encoding" "$(gzhdrs /data.txt gzip)" 'vary: accept-encoding'
hasnt "the plain length is not promised for a compressed body" "$(gzhdrs /data.txt gzip)" 'content-length: 100'
curl -sS -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -o /tmp/orb_gz.body "$BASE/data.txt"
want "and it decodes back to the file" "$(gzip -dc < /tmp/orb_gz.body | wc -c | tr -d ' ')" "100"
want "the same URL for a client that cannot take gzip is the plain file" \
  "$(curl -sS -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: br' "$BASE/data.txt" | md5_of)" "$(md5_of < tmp/web/data.txt)"
hasnt "which is never handed gzip bytes" "$(gzhdrs /data.txt br)" 'content-encoding:'
has "but is told the answer varies anyway" "$(gzhdrs /data.txt br)" 'vary: accept-encoding'
has "a client naming no encoding is told the same" "$(gzhdrs /data.txt)" 'vary: accept-encoding'
hasnt "a location without gzip says nothing about encodings" "$(hdrs static.test /data.txt)" 'vary:'
hasnt "a file too short to be worth compressing is left alone" "$(gzhdrs /tiny.txt gzip)" 'content-encoding:'
hasnt "and carries no claim that it varies" "$(gzhdrs /tiny.txt gzip)" 'vary:'
# 预压缩的那一份:旁边有 `.gz` 就不压了,直接发它
gzlen=$(wc -c < tmp/web/side.txt.gz | tr -d ' ')
has "a shipped .gz is served for the name it stands for" "$(gzhdrs /side.txt gzip)" 'content-encoding: gzip'
has "under the type of the file it decodes to" "$(gzhdrs /side.txt gzip)" 'content-type: text/plain'
has "measured by the sidecar's own bytes" "$(gzhdrs /side.txt gzip)" "content-length: $gzlen"
curl -sS -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -o /tmp/orb_side.body "$BASE/side.txt"
want "which decodes to the file it stands for" "$(gzip -dc < /tmp/orb_side.body)" "$(cat tmp/web/side.txt)"
plain_tag=$(gzhdrs /side.txt | sed -n 's/^etag: //p')
gz_tag=$(gzhdrs /side.txt gzip | sed -n 's/^etag: //p')
{ [ -n "$plain_tag" ] && [ -n "$gz_tag" ] && [ "$plain_tag" != "$gz_tag" ]; } \
  && ok "the two variants carry different validators ($plain_tag vs $gz_tag)" \
  || bad "the two variants carry different validators" "plain=$plain_tag gz=$gz_tag"
want "the plain variant's tag does not answer for the compressed one" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H "If-None-Match: $plain_tag" "$BASE/side.txt")" "200"
want "the compressed variant's metadata tag does not guarantee identity" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H "If-None-Match: $gz_tag" "$BASE/side.txt")" "200"
want "a range of a sidecar is a range over its own bytes" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=0-1' "$BASE/side.txt")" "206 2"
has "and says which bytes of the sidecar's total" \
  "$(curl -sS -m 10 -D - -o /dev/null -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=0-1' "$BASE/side.txt" | tr -d '\r' | tr '[:upper:]' '[:lower:]')" \
  "content-range: bytes 0-1/$gzlen"
want "those two bytes are the sidecar's own first two" \
  "$(curl -sS -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=0-1' "$BASE/side.txt" | od -An -tx1 | tr -d ' \n')" \
  "$(od -An -tx1 -N2 < tmp/web/side.txt.gz | tr -d ' \n')"
# 元数据标签与秒级日期都不能证明内容身份,If-Range 必须回完整替身。
want "an If-Range that describes the plain file does not slice the stand-in" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=0-1' -H "If-Range: $plain_tag" "$BASE/side.txt")" \
  "200 $gzlen"
gz_lm=$(curl -sSI -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' "$BASE/side.txt" | tr -d '\r' | sed -n 's/^Last-Modified: //p')
# 上面那条 If-Range 断言读的是这里 `sed` 出来的值:头名一旦换了大小写,`sed` 取空,发出去的就是
# 一个空的 `If-Range:`,Range 照样切中,断言就空转通过了。所以先把校验符本身钉住。
[ -n "$gz_lm" ] && ok "the stand-in answers a Last-Modified worth sending back" \
  || bad "the stand-in answers a Last-Modified worth sending back" "empty, so the If-Range check below proves nothing"
# 头名的大小写是线上字节:pingora 只对 `case_header_name.rs` 那张表里的名字保留首字母大写,
# 表外的名字一旦写成 `HeaderName` 常量就全小写出去。`ETag` 与 `Last-Modified` 都不在表里,
# 而它们从第一天起就是这个拼法 —— 大小写敏感的读取方(有些 If-Range 的搬运)靠的就是这个。
want "a static response spells its validators exactly as it always did" \
  "$(curl -sSI -m 10 -H 'Host: gz.test' "$BASE/side.txt" | tr -d '\r' | grep -cE '^(ETag|Last-Modified): ')" "2"
want "a second-resolution date cannot authorize a partial stand-in" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=0-1' -H "If-Range: $gz_lm" "$BASE/side.txt")" \
  "200 $gzlen"
has "HEAD describes the bytes a GET would send" \
  "$(curl -sSI -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' "$BASE/side.txt" | tr -d '\r' | tr '[:upper:]' '[:lower:]')" 'content-encoding: gzip'
# 同一个变体的三种形状必须说同一份话:200、HEAD、304 里 `Content-Encoding` 与 `ETag` 的强弱
# 不能三种说法 —— 缓存拿 304 更新存量头部字段,说法一变就等于给 gzip 的 body 换了一身明文的说明。
gz_shape() { # gz_shape METHOD PATH [COND] -> 该形状里描述变体的那几个头
  # HEAD 用 -I:curl 自己发 HEAD 并且不等 body(`-X HEAD` 会等,等到超时)
  if [ "$1" = HEAD ]; then
    curl -sSI -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' ${3:+-H "$3"} "$BASE$2"
  elif [ -n "${3:-}" ]; then
    curl -sS -m 10 -D - -o /dev/null -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H "$3" "$BASE$2"
  else
    curl -sS -m 10 -D - -o /dev/null -H 'Host: gz.test' -H 'Accept-Encoding: gzip' "$BASE$2"
  fi | tr -d '\r' | tr '[:upper:]' '[:lower:]' | grep -E '^(content-encoding|etag|accept-ranges):' | sort
}
want "a streamed variant says the same thing on GET and HEAD" \
  "$(gz_shape GET /data.txt | grep -vE '^accept-ranges:')" "$(gz_shape HEAD /data.txt | grep -vE '^accept-ranges:')"
tag=$(gz_shape GET /data.txt | sed -n 's/^etag: //p')
want "and the same thing again on the 304 that revalidates it" \
  "$(gz_shape GET /data.txt 'If-None-Match: *' | grep -vE '^accept-ranges:')" "$(gz_shape GET /data.txt | grep -vE '^accept-ranges:')"
has "the streamed variant's tag is weak, on all three shapes" "$tag" 'w/"'
want "a sidecar variant says the same thing on GET and HEAD" \
  "$(gz_shape GET /side.txt | grep -vE '^accept-ranges:')" "$(gz_shape HEAD /side.txt | grep -vE '^accept-ranges:')"
want "and the same thing again on its 304" \
  "$(gz_shape GET /side.txt 'If-None-Match: *' | grep -vE '^accept-ranges:')" \
  "$(gz_shape GET /side.txt | grep -vE '^accept-ranges:')"
has "a sidecar's metadata tag is weak" "$(gz_shape GET /side.txt)" 'etag: w/"'
# 压缩过的响应不再承诺区间(区间压的是那一段,不是原文件的第 N 字节)
hasnt "a compressed streamed response stops advertising ranges" "$(gzhdrs /data.txt gzip)" 'accept-ranges:'
has "a sidecar still advertises them" "$(gzhdrs /side.txt gzip)" 'accept-ranges: bytes'
# 一条连接上的 HEAD 之后还能接着用这条连接(压缩过的 HEAD 只发头,不能把框架弄乱)
want "HEAD then GET on one connection both answer" \
  "$(python3 -c "
import http.client as c
cn = c.HTTPConnection('127.0.0.1', ${BASE#http://127.0.0.1:}, timeout=5)
cn.request('HEAD', '/data.txt', headers={'Host': 'gz.test', 'Accept-Encoding': 'gzip'})
a = cn.getresponse(); a.read()
cn.request('GET', '/data.txt', headers={'Host': 'gz.test', 'Accept-Encoding': 'gzip'})
b = cn.getresponse(); body = b.read()
print(a.status, b.status, len(body))
" 2>/dev/null)" "200 200 24"
# 一条连接服务多少个请求:`server.keepalive_requests` 在这里配成 4,所以第 4 个响应带
# `Connection: close`,第 5 个得换一条连接。pingora 那边的计数是「还能复用几次」(复用时才减一),
# src/main.rs 把它差一成「服务几个请求」才等于 nginx 的 `keepalive_requests` —— 这条钉住那个差一。
want "a connection serves exactly keepalive_requests and then closes" \
  "$(python3 -c "
import http.client as c
port = ${BASE#http://127.0.0.1:}
cn = c.HTTPConnection('127.0.0.1', port, timeout=5)
seen = []
for _ in range(6):
    try:
        cn.request('GET', '/', headers={'Host': 'static.test'})
        r = cn.getresponse(); r.read()
    except Exception:
        break
    seen.append(r.getheader('connection'))
    if cn.sock is None or cn.sock.fileno() == -1:
        break
cn2 = c.HTTPConnection('127.0.0.1', port, timeout=5)
cn2.request('GET', '/', headers={'Host': 'static.test'})
after = cn2.getresponse().status
print(','.join(seen), len(seen), after)
" 2>/dev/null)" "keep-alive,keep-alive,keep-alive,close 4 200"

# 替身得是普通文件:目录能 open 成功,读到一半才说不,那时长度已经发出去了。这两种替身都不该用,
# 但响应仍然是压过的 —— 要验的是「发出去的是配置里那个文件的字节与校验符」,不是「没有编码」。
want "a sidecar that is a directory is not used" \
  "$(curl -sS -m 10 --compressed -H 'Host: gz.test' -H 'Accept-Encoding: gzip' "$BASE/dirdesc.txt")" \
  "$(cat tmp/web/dirdesc.txt)"
want "a sidecar that is a symlink is not used either" \
  "$(curl -sS -m 10 --compressed -H 'Host: gz.test' -H 'Accept-Encoding: gzip' "$BASE/linkdesc.txt")" \
  "$(cat tmp/web/linkdesc.txt)"
# 校验符也是那个文件自己的:目录的 size-mtime 一旦进校验符,替身就用上了
plain_tag=$(curl -sS -m 10 -D - -o /dev/null -H 'Host: gz.test' "$BASE/dirdesc.txt" | tr -d '\r' | sed -n 's/^ETag: //Ip')
# gzhdrs 把整个响应折成小写,所以期望值也写小写
want "and its validator, weakened by the coding" \
  "$(gzhdrs /dirdesc.txt gzip | sed -n 's/^etag: //p')" "$(printf '%s' "$plain_tag" | tr '[:upper:]' '[:lower:]')"
# 多段区间:一份 gzip 流拆不成信封(信封是明文,拆开来的每段都解不开),那就整个发出去
want "a multi-range request for a precompressed file gets the whole file" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code} %{size_download}' -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=0-1,4-5' "$BASE/side.txt")" \
  "200 $(wc -c < tmp/web/side.txt.gz | tr -d ' ')"
mrange=$(curl -sS -m 10 -D - -o /dev/null -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=0-3,10-13' "$BASE/big.txt" | tr -d '\r' | tr '[:upper:]' '[:lower:]')
has "a streamed multi-range response is still an envelope" "$mrange" 'content-type: multipart/byteranges'
hasnt "and the envelope claims no coding" "$mrange" 'content-encoding:'
has "a compressed listing says so on HEAD as well as on GET" \
  "$(curl -sSI -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' "$BASE/listing/" | tr -d '\r' | tr '[:upper:]' '[:lower:]')" 'content-encoding: gzip'
rm -f tmp/web/dirdesc.txt tmp/web/linkdesc.txt tmp/web/linkdesc.txt.gz && rmdir tmp/web/dirdesc.txt.gz
has "a direct request for the .gz keeps its own type" "$(gzhdrs /side.txt.gz)" 'content-type: application/gzip'
hasnt "and is not compressed a second time" "$(gzhdrs /side.txt.gz gzip)" 'content-encoding:'

# --- 三种编码都开:哪一种由 orbweb 定,客户端写的顺序不算偏好 ----------------------
# 浏览器一律把 gzip 写在最前面(`gzip, deflate, br, zstd`),所以「照客户端顺序压」的代理
# 永远只会压 gzip —— 那正是 pingora 压缩器的默认行为,偏好得在它看到之前摆上去。
codedrs() { # codedrs PATH AE -> coded.test 的响应头(小写)
  curl -sS -m 10 -D - -o /dev/null -H 'Host: coded.test' -H "Accept-Encoding: $2" "$BASE$1" 2>/dev/null \
    | tr -d '\r' | tr '[:upper:]' '[:lower:]'
}
coded_shape() { # coded_shape METHOD PATH AE [COND] -> 该形状里描述变体的那几个头
  if [ "$1" = HEAD ]; then
    curl -sSI -m 10 -H 'Host: coded.test' -H "Accept-Encoding: $3" ${4:+-H "$4"} "$BASE$2"
  elif [ -n "${4:-}" ]; then
    curl -sS -m 10 -D - -o /dev/null -H 'Host: coded.test' -H "Accept-Encoding: $3" -H "$4" "$BASE$2"
  else
    curl -sS -m 10 -D - -o /dev/null -H 'Host: coded.test' -H "Accept-Encoding: $3" "$BASE$2"
  fi | tr -d '\r' | tr '[:upper:]' '[:lower:]' | grep -E '^(content-encoding|etag|accept-ranges):' | sort
}
has "brotli wins a client that wrote gzip first" \
  "$(codedrs /data.txt 'gzip, deflate, br, zstd')" 'content-encoding: br'
has "zstd when brotli was not offered" "$(codedrs /data.txt 'gzip, zstd')" 'content-encoding: zstd'
has "gzip when that is all the client named" "$(codedrs /data.txt gzip)" 'content-encoding: gzip'
has "and every one of them says it depends on Accept-Encoding" "$(codedrs /data.txt 'gzip, br')" 'vary: accept-encoding'
# 只开了 gzip 的那条上,偏好 brotli 的客户端也拿 gzip —— 而不是「第一个认识的编码压不出来,
# 于是干脆不压」:那是把客户端的能力清单当成了偏好。
has "a brotli preference still gets gzip where only gzip is on" "$(gzhdrs /data.txt 'br, gzip')" 'content-encoding: gzip'
# 字节本身也得是那个编码的:zstd 有固定的魔数,brotli 没有,那就验它既不是 gzip 的魔数,
# 也比明文小 —— 换头的同时确实换了一份体。
want "zstd bytes carry zstd's own magic number" \
  "$(curl -sS -m 10 -H 'Host: coded.test' -H 'Accept-Encoding: zstd' "$BASE/big.txt" | od -An -tx1 -N4 | tr -d ' \n')" \
  "28b52ffd"
br_hex=$(curl -sS -m 10 -H 'Host: coded.test' -H 'Accept-Encoding: br' "$BASE/big.txt" | od -An -tx1 -N2 | tr -d ' \n')
want "brotli bytes carry no gzip magic" \
  "$([ "${br_hex:0:4}" = "1f8b" ] && echo gzip || echo brotli)" "brotli"
br_len=$(curl -sS -m 10 -H 'Host: coded.test' -H 'Accept-Encoding: br' "$BASE/big.txt" | wc -c | tr -d ' ')
want "and smaller than the plain file it stands for" \
  "$([ "$br_len" -lt "$(wc -c < tmp/web/big.txt | tr -d ' ')" ] && echo smaller || echo same)" "smaller"
# 字节还得是一个关得起来的流。pingora 的 brotli 压缩器收尾只 flush 不 finish,最后一块因此没被
# 标成「最后一块」:libbrotli 到 EOF 就把已经解出来的数据交出去(curl --compressed 看不出毛病),
# 而要求流必须闭合的解码器(浏览器、node、参考工具)说同一份字节是坏的。
want "a brotli body is a stream a strict decoder closes" \
  "$(curl -sS -m 10 -H 'Host: coded.test' -H 'Accept-Encoding: br' "$BASE/big.txt" | brotli -dc 2>/dev/null | md5_of)" \
  "$(md5_of < tmp/web/big.txt)"
want "and the one from a backend too" \
  "$(curl -sS -m 10 -H 'Host: coded.test' -H 'Accept-Encoding: br' "$BASE/size?n=4096" | brotli -dc 2>/dev/null | wc -c | tr -d ' ')" \
  "4096"
has "which is brotli on the proxied path as well" "$(codedrs /size?n=4096 'gzip, deflate, br')" 'content-encoding: br'
# `.gz` 替身说的是 gzip 字节,所以在这个 location 上会被压成 brotli 的客户端拿不到它
want "a brotli client does not get the gzip stand-in" \
  "$(codedrs /side.txt 'br, gzip' | sed -n 's/^content-encoding: //p')" "br"
coded_plain_tag=$(curl -sSI -m 10 -H 'Host: coded.test' "$BASE/side.txt" | tr -d '\r' | sed -n 's/^ETag: //Ip')
want "and its validator is the configured file's own, weakened" \
  "$(codedrs /side.txt 'br, gzip' | sed -n 's/^etag: //p')" "$(printf '%s' "$coded_plain_tag" | tr '[:upper:]' '[:lower:]')"
# 变体一致性在 brotli 这条上同样是硬要求:200 / HEAD / 304 说的是同一份体
want "HEAD describes the brotli its GET describes" \
  "$(coded_shape HEAD /data.txt 'br')" "$(coded_shape GET /data.txt 'br')"
want "a 304 for the brotli variant describes it too" \
  "$(coded_shape GET /data.txt 'br' 'If-None-Match: *')" "$(coded_shape GET /data.txt 'br')"
want "and it is a 304, not a compressed body" \
  "$(curl -sS -m 10 -o /dev/null -w '%{http_code}' -H 'Host: coded.test' -H 'Accept-Encoding: br' -H 'If-None-Match: *' "$BASE/data.txt")" \
  "304"
# 当场压的那条:区间照旧是明文的区间,压的是那一段
curl -sS -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=100-199' -o /tmp/orb_gzrange.body "$BASE/big.txt"
want "a range of a streamed file is compressed as the slice it asked for" \
  "$(gzip -dc < /tmp/orb_gzrange.body | md5_of)" "$(slice_md5 tmp/web/big.txt 100 199)"
has "a generated listing is compressed too" "$(gzhdrs /listing/ gzip)" 'content-encoding: gzip'
# 短到压缩器自己不肯接的那一段:字节得原样出去,不能被一个空转的编码器吞掉
want "a slice too short for the compressor still arrives whole" \
  "$(curl -sS -m 10 -H 'Host: gz.test' -H 'Accept-Encoding: gzip' -H 'Range: bytes=0-3' "$BASE/data.txt")" "xxxx"
# 配置防呆:`return` 的正文是配置里那几十字节,压它没有意义;静态文件有正文,不再告警
cat > tmp/gz-warn.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18099"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /r, return: 200, gzip: true}
      - {path: /, root: web, gzip: true}
YAML
has "check warns about gzip on a return location" "$($BIN check -c tmp/gz-warn.yaml 2>&1)" \
  "a \`return\` location has neither"
want "and only there -- a static location has bytes to compress" \
  "$($BIN check -c tmp/gz-warn.yaml 2>&1 | grep -c 'gzip')" "1"
rm -f tmp/gz-warn.yaml

# --- 一条连接能活多久:`server.keepalive_time` ---------------------------------------
# 上一条数的是请求个数(`keepalive_requests`),这一条数的是时间:跨过那条线的请求正常答完,然后
# 连接收尾。年龄取自连接建立那一刻(`accept()`),不是上一条请求结束那一刻,所以「连接空闲了很久
# 再来一个请求」也算超龄。两个进程各配一个值:`1s` 用来跨过线,`0s` 是「不限」,同一条连接跨过多长
# 时间都还得活着。
mkdir -p tmp/kat-web && printf 'kat\n' > tmp/kat-web/a.txt
for spec in "kat 1s 18102" "kat0 0s 18103"; do
  name=${spec%% *}; rest=${spec#* }; val=${rest%% *}; port=${rest##* }
  cat > tmp/$name.yaml <<YAML
server:
  keepalive_time: $val
  access_log:
    enabled: false
listen:
  - id: web
    addr: "127.0.0.1:$port"
sites:
  - name: k
    server_names: [k.test]
    listen: [web]
    locations:
      - path: /
        root: kat-web
        index: [a.txt]
YAML
done
$BIN run -c tmp/kat.yaml > tmp/kat-run.log 2>&1 & KAT=$!
$BIN run -c tmp/kat0.yaml > tmp/kat0-run.log 2>&1 & KAT0=$!
for port in 18102 18103; do
  for _ in $(seq 50); do
    curl -fsS -m 1 -o /dev/null -H 'Host: k.test' "http://127.0.0.1:$port/a.txt" 2>/dev/null && break
    sleep 0.2
  done
done
# kat_probe PORT SLEEP -> 同一条连接上两个响应的 `Connection`,与第二条之后连接还在不在
kat_probe() {
  python3 -c "
import http.client as c, time
cn = c.HTTPConnection('127.0.0.1', $1, timeout=5)
def once():
    cn.request('HEAD', '/a.txt', headers={'Host': 'k.test'})
    r = cn.getresponse(); r.read()
    alive = cn.sock is not None and cn.sock.fileno() != -1
    return r.getheader('connection') or 'none', alive
first, _ = once()
time.sleep($2)
second, alive = once()
print(first, second, 'open' if alive else 'closed')
" 2>/dev/null
}
want "没跨线的连接照常复用(同一条连接,两个请求都在 1 秒之内)" "$(kat_probe 18102 0)" \
  "keep-alive keep-alive open"
want "跨过 1 秒的那个请求把连接收尾" "$(kat_probe 18102 1.2)" "keep-alive close closed"
want "0 就是不限寿命,跨过多长的时间都还复用" "$(kat_probe 18103 1.2)" "keep-alive keep-alive open"
kill "$KAT" "$KAT0" 2>/dev/null
wait "$KAT" 2>/dev/null; wait "$KAT0" 2>/dev/null
rm -rf tmp/kat-web tmp/kat.yaml tmp/kat0.yaml tmp/kat-run.log tmp/kat0-run.log

# --- 替身文件按编码来:`.br` 与 `.zst` 也是一等公民 --------------------------------
# 替身得是「这次真要发的那份字节」,所以判据不能是「压过了」—— 当场压也是压过了。这里的办法是让
# 替身装的是**另一个文件**的编码流:发出来的字节与替身文件逐字节相同才算真用了它。编码流由 orbweb
# 自己压出来(把另一份正文要成 br/zstd),这样不依赖机器上有没有 brotli/zstd 命令行。
printf 'PLAIN-BODY-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n' > tmp/web/sidecar.txt
printf 'SIDECAR-BR-BODY-bbbbbbbbbbbbbbbbbbbbbbbbbbbb\n' > tmp/web/sidecar-br-src.txt
printf 'SIDECAR-ZSTD-BODY-cccccccccccccccccccccccccc\n' > tmp/web/sidecar-zstd-src.txt
curl -sS -m 10 -H 'Host: coded.test' -H 'Accept-Encoding: br' "$BASE/sidecar-br-src.txt" > tmp/web/sidecar.txt.br
curl -sS -m 10 -H 'Host: coded.test' -H 'Accept-Encoding: zstd' "$BASE/sidecar-zstd-src.txt" > tmp/web/sidecar.txt.zst
sidecar_md5() { python3 -c 'import hashlib,sys;print(hashlib.md5(open(sys.argv[1],"rb").read()).hexdigest())' "$1"; }
body_md5() { python3 -c 'import hashlib,sys;print(hashlib.md5(sys.stdin.buffer.read()).hexdigest())'; }
br_h=$(curl -sS -m 10 -D - -o /tmp/orb_br -H 'Host: coded.test' -H 'Accept-Encoding: br' "$BASE/sidecar.txt" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]')
has "brotli 的替身就是 .br" "$br_h" 'content-encoding: br'
want "发出去的是替身文件的字节,不是当场压出来的" \
  "$(body_md5 < /tmp/orb_br)" "$(sidecar_md5 tmp/web/sidecar.txt.br)"
want "长度与校验符说的是替身文件" "$(printf '%s' "$br_h" | sed -n 's/^content-length: //p')" \
  "$(wc -c < tmp/web/sidecar.txt.br | tr -d ' ')"
zst_h=$(curl -sS -m 10 -D - -o /tmp/orb_zst -H 'Host: coded.test' -H 'Accept-Encoding: zstd' "$BASE/sidecar.txt" 2>/dev/null | tr -d '\r' | tr '[:upper:]' '[:lower:]')
has "zstd 的替身就是 .zst" "$zst_h" 'content-encoding: zstd'
want "那一份也是替身文件的字节" "$(body_md5 < /tmp/orb_zst)" "$(sidecar_md5 tmp/web/sidecar.txt.zst)"
# 替身只回答它自己那一种编码:不带 `Accept-Encoding` 的客户端要拿到配置点名的那个文件
want "不带编码的客户端还是拿到明文" "$(curl -sS -m 10 -H 'Host: coded.test' "$BASE/sidecar.txt" 2>/dev/null)" \
  "PLAIN-BODY-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
# 旁边没有 `.gz`,所以这一份是当场压出来的明文 —— 解开要能回到明文本身
want "gzip 的客户端没有 .gz 替身,压的还是明文" \
  "$(curl -sS -m 10 -H 'Host: coded.test' -H 'Accept-Encoding: gzip' "$BASE/sidecar.txt" 2>/dev/null | gunzip -c 2>/dev/null)" \
  "PLAIN-BODY-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
rm -f /tmp/orb_br /tmp/orb_zst tmp/web/sidecar.txt tmp/web/sidecar.txt.br tmp/web/sidecar.txt.zst \
  tmp/web/sidecar-br-src.txt tmp/web/sidecar-zstd-src.txt

# --- static fallback (SPA 要的 try_files) -------------------------------------
want "fallback answers a deep link with the entry file" \
  "$(req spa.test /deep/route | tail -n +2)" '<h1>root index</h1>'
want "a real file is never shadowed by the fallback" "$(status spa.test /data.txt)" "200"
want "a real file keeps its own body" "$(req spa.test /data.txt | tail -n +2)" "$(cat tmp/web/data.txt)"
# `fallback_scope` 的默认那一档:看着像要一个文件的 miss 就是这个站点的 404,不再拿外壳顶上去。
# 改这条之前,`/theme.css` 缺了回的是 200 + HTML,浏览器控制台只有 `Unexpected token '<'`。
want "a missing asset 404s instead of wearing the shell" "$(status spa.test /theme.css)" "404"
hasnt "the missing asset answer is not HTML" "$(req spa.test /theme.css | tail -n +2)" '<h1>root index</h1>'
want "a dotted deep link pays the same price (the cost of the rule)" "$(status spa.test /user/ye.min)" "404"
want "a dot at the segment start is still a route" "$(req spa.test /.well-known/x | tail -n +2)" '<h1>root index</h1>'
want "a dot outside the last segment is still a route" "$(req spa.test /v1.2/users | tail -n +2)" '<h1>root index</h1>'
want "fallback_scope: all keeps nginx's try_files (every miss gets the shell)" \
  "$(req spa.test /legacy/missing.js | tail -n +2)" '<h1>root index</h1>'
want "…and its deep links too" "$(req spa.test /legacy/deep | tail -n +2)" '<h1>root index</h1>'
want "a location without fallback still 404s" "$(status spa.test /assets/nope.css)" "404"
want "a fallback chain hands over to the link that exists" \
  "$(req spa.test /chain/deep | tail -n +2)" '<h1>root index</h1>'
want "a chain whose links are all missing is still a 404" "$(status spa.test /nochain/deep)" "404"
want "fallback does not swallow POST" \
  "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X POST -H 'Host: spa.test' "$BASE/deep/route")" "405"
# `..` is resolved before the location is matched, the way nginx does it before find-config, so this
# is now just `/etc/passwd`: no such file under the root, and the fallback answers the miss -- which
# is what nginx's `try_files` does with the same request. What the fallback still must not swallow is
# a path that is refused outright: a NUL never names a file, and a dot segment that reaches `decide`
# without having been resolved is refused before any fallback is tried.
want "a resolved dot segment is a miss the fallback answers" \
  "$(req spa.test /%2e%2e%2fetc/passwd | tail -n +2)" '<h1>root index</h1>'
want "fallback does not swallow a path with a NUL in it" "$(status spa.test /a%00.txt)" "404"
want "a directory without its slash still redirects" \
  "$(hdrs spa.test /sub | grep '^location:')" 'location: /sub/'
want "the fallback answer carries the entry file's own etag" \
  "$(hdrs spa.test /deep/route | grep '^etag:')" "$(hdrs spa.test / | grep '^etag:')"
want "the fallback answer is a 200, not a 404 with a body" "$(status spa.test /deep/route)" "200"
# `fallback_scope` 单写在一格不发外壳的 location 上,`check` 要说这一格没东西可管。
cat > tmp/bad19.yaml <<YAML
listen: [{id: web, addr: "127.0.0.1:18499"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /, root: $PWD/tmp/web, fallback_scope: all}
YAML
$BIN check -c tmp/bad19.yaml 2>&1 | grep -q 'has nothing to scope' \
  && ok "check warns when fallback_scope has no fallback to scope" \
  || bad "check warns when fallback_scope has no fallback to scope" "$($BIN check -c tmp/bad19.yaml 2>&1 | grep -i fallback | head -2)"

# --- decoded-path guard ------------------------------------------------------
want "guard location matches the encoded path" "$(status guard.test /%61dmin/secret.txt)" "403"
want "the same file outside the guard serves" "$(status guard.test /data.txt)" "200"

# --- access log -------------------------------------------------------------
sleep 1.2
lines=$(wc -l < tmp/access.log 2>/dev/null | tr -d ' ')
[ "${lines:-0}" -ge 20 ] && ok "access.log has $lines lines" || bad "access.log has $lines lines" "want >= 20"
has "json line names the site" "$(head -1 tmp/access.log)" '"site"'
has "json line has the status" "$(head -1 tmp/access.log)" '"status"'
grep -q '"status":403' tmp/access.log && ok "403 logged" || bad "403 logged" "$(grep -c 403 tmp/access.log)"
grep -q '"site":"static"' tmp/access.log && ok "static requests logged" || bad "static requests logged" "no static lines"
grep -q '"site":"both"' tmp/access.log && ok "rate-before-auth site logs" || bad "rate-before-auth site logs" "no both lines"
# `hostmatch=` 说的是「这一发是不是兜底站点接的」:域名自己命中的 = name,兜底接的 = catchall。
# 没有它,`site=<兜底站点>` 的 404 与「域名根本没人配」的 404 在日志里长得一样。
status spa.test /deep/route >/dev/null
status nosuch-host.test / >/dev/null
sleep 1.2
grep -q '"host":"spa.test","hostmatch":"name"' tmp/access.log \
  && ok "已配置域名的请求记 hostmatch=name" || bad "已配置域名的请求记 hostmatch=name" "$(grep -o '"host":"spa[^,]*,"hostmatch":"[^"]*"' tmp/access.log | tail -1)"
grep -q '"host":"nosuch-host.test","hostmatch":"catchall","client":"[^"]*","site":"fallback"' tmp/access.log \
  && ok "没配上的域名由兜底接手,记 hostmatch=catchall" || bad "没配上的域名由兜底接手,记 hostmatch=catchall" "$(grep -o '"host":"nosuch[^,]*,"hostmatch":"[^"]*"' tmp/access.log | tail -1)"
grep -q 'server.error_log only takes effect with daemon' tmp/run.log \
  && ok "error_log in the foreground is reported" || bad "error_log in the foreground is reported" "no warning"
grep -q 'server.user/server.group only take effect with daemon' tmp/run.log \
  && ok "user in the foreground is reported" || bad "user in the foreground is reported" "no warning"
awk -F'"total_ms":' '/"site":"conn"/ {split($2, a, ","); if (a[1] + 0 >= 1000) hit = 1} END {exit !hit}' \
  tmp/access.log \
  && ok "slow request logged with its real duration" || bad "slow request logged with its real duration" "no conn line over 1000ms"
status static.test '/data.txt?v=2' >/dev/null
sleep 1.2
grep -q '"path":"/data.txt?v=2"' tmp/access.log \
  && ok "log keeps the query string" || bad "log keeps the query string" "$(grep -o '"path":"[^"]*data.txt[^"]*"' tmp/access.log | tail -1)"
status rw.test /old >/dev/null
sleep 1.2
grep -q '"path":"/old"' tmp/access.log \
  && ok "log keeps the pre-rewrite path" || bad "log keeps the pre-rewrite path" "$(grep -o '"path":"/[ok][^"]*"' tmp/access.log | tail -1)"
status silog.test / >/dev/null
sleep 1.2
grep -q '"site":"silog"' tmp/site-access.log \
  && ok "a site log inherits the global json format" || bad "a site log inherits the global json format" "$(tail -1 tmp/site-access.log 2>/dev/null)"

# --- rewrite, body size, TLS -------------------------------------------------
want "internal rewrite serves the target" "$(req rw.test /old | tail -n +2)" "kept"
want "internal rewrite keeps the query" "$(req rw.test '/oldq?a=1' | grep -o '"path": "[^"]*"')" '"path": "/echoed?a=1"'
want "rewrite target ending in ? drops the query" "$(req rw.test '/olddrop?a=1' | grep -o '"path": "[^"]*"')" '"path": "/echoed"'
want "rewrite cycle ends in 500" "$(status rw.test /loop-a)" "500"
want '$host drops the port and the case' "$(hdrs 'RW.Test' /tohttps | grep '^location:')" 'location: https://rw.test/'
want "other paths unaffected" "$(req rw.test / | tail -n +2)" "plain"
want "rewrite redirect status" "$(status rw.test /moved)" "301"
want "rewrite redirect target" "$(hdrs rw.test /moved | grep '^location:')" 'location: https://example.com/moved'
want "redirect rewrite defaults to 302" "$(status rw.test /drifted)" "302"
want "oversized body -> 413" "$(head -c 2000 /dev/zero | curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: body.test' -X POST --data-binary @- "$BASE/")" "413"
want "small body passes" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: body.test' -X POST -d hi "$BASE/")" "200"
LOGMARK=$(( $(wc -l < tmp/run.log) + 1 ))
want "chunked over the cap -> 413" "$(head -c 2000 /dev/zero | curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: body.test' -X POST -H 'Transfer-Encoding: chunked' --data-binary @- "$BASE/app")" "413"
# 访问日志一秒 flush 一次,读它之前先等过那一下。
sleep 2
grep -q '"status":413' tmp/access.log && ok "the mid-body 413 is in the access log" || bad "the mid-body 413 is in the access log" "no status 413 line"
hasnt "and a refusal we chose stays out of the error log" "$(tail -n +$LOGMARK tmp/run.log)" "HTTPStatus"
want "chunked under the cap -> 200" "$(head -c 500 /dev/zero | curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: body.test' -X POST -H 'Transfer-Encoding: chunked' --data-binary @- "$BASE/app")" "200"
has "the 413 mid-body says it too" "$(head -c 2000 /dev/zero | curl -sS -m 5 -D - -o /dev/null -H 'Host: body.test' -X POST -H 'Transfer-Encoding: chunked' --data-binary @- "$BASE/app" | tr -d '\r' | tr '[:upper:]' '[:lower:]')" 'server: orbweb'
want "a chunked body the cap lets through arrives whole" "$(head -c 900 /dev/zero | curl -sS -m 5 -H 'Host: body.test' -X POST -H 'Transfer-Encoding: chunked' --data-binary @- "$BASE/app" | grep -o '"body_bytes": [0-9]*')" '"body_bytes": 900'
want "max_body_size: 0 lifts the cap" "$(head -c 2000 /dev/zero | curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: body0.test' -X POST --data-binary @- "$BASE/free")" "200"
want "and lifts it for chunked too" "$(head -c 2000 /dev/zero | curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: body0.test' -X POST -H 'Transfer-Encoding: chunked' --data-binary @- "$BASE/free")" "200"
# h2 has no `Transfer-Encoding: chunked`: a body from stdin simply carries no `content-length`,
# which is the same "no declared length" case, counted off the DATA frames instead.
H2S=https://tls.test:18443
H2R="--http2 -ksS -m 5 -o /dev/null --resolve tls.test:18443:127.0.0.1"
want "the capped site answers over h2" "$(curl $H2R -w '%{http_version}' $H2S/app)" "2"
want "h2 body with no length over the cap -> 413" "$(head -c 2000 /dev/zero | curl $H2R -w '%{http_code}' -X POST --data-binary @- $H2S/app)" "413"
want "h2 body with no length under the cap -> 200" "$(head -c 500 /dev/zero | curl $H2R -w '%{http_code}' -X POST --data-binary @- $H2S/app)" "200"
want "h2 body with no length arrives whole" "$(head -c 900 /dev/zero | curl --http2 -ksS -m 5 --resolve tls.test:18443:127.0.0.1 -X POST --data-binary @- $H2S/app | grep -o '\"body_bytes\": [0-9]*')" '"body_bytes": 900'
# A file, not a pipe: curl only declares a length when it knows one, and a request that declares
# 2000 and sends nothing is a framing error of the client's own, not a test of the cap.
head -c 2000 /dev/zero > tmp/body2k
want "h2 body declaring a length over the cap -> 413" "$(curl $H2R -w '%{http_code}' -X POST --data-binary @tmp/body2k $H2S/app)" "413"
want "h1 body declaring a length over the cap -> 413" "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: body.test' -X POST --data-binary @tmp/body2k "$BASE/app")" "413"
want "the site cap still applies beside it" "$(head -c 2000 /dev/zero | curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: body0.test' -X POST --data-binary @- "$BASE/")" "413"
want "https listener serves the site" "$(curl -ksS -m 5 --resolve tls.test:18443:127.0.0.1 https://tls.test:18443/)" "tls ok"
ver=$(curl -ksS -m 5 -o /dev/null -w '%{http_version}' --resolve tls.test:18443:127.0.0.1 https://tls.test:18443/)
case "$ver" in 1.1 | 2) ok "tls negotiates http/$ver";; *) bad "tls negotiates http" "got '$ver'";; esac

# --- redirect_https: one site, both schemes ----------------------------------
want 'plaintext gets a 301' "$(status redirect.test /)" "301"
want 'the 301 keeps the path and the query' "$(hdrs redirect.test '/deep/page?a=1&b=2' | grep '^location:')" 'location: https://redirect.test/deep/page?a=1&b=2'
want 'the 301 runs before basic_auth' "$(status redirect.test / 'Authorization: Basic YWxpY2U6YmFk')" "301"
want 'a POST is redirected too' "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H 'Host: redirect.test' -X POST -d hi "$BASE/")" "301"
want 'https serves the site' "$(curl -ksS -m 5 -u alice:secret --resolve redirect.test:18443:127.0.0.1 https://redirect.test:18443/)" "secure"
want 'https still asks for credentials' "$(curl -ksS -m 5 -o /dev/null -w '%{http_code}' --resolve redirect.test:18443:127.0.0.1 https://redirect.test:18443/)" "401"
# location 级 redirect_https:只影响它自己那条路径,同站其余路径照旧收明文。
want 'the location that wants TLS redirects plaintext' "$(status part.test /tls-only)" "301"
want 'and the 301 keeps the path' "$(hdrs part.test /tls-only | grep '^location:')" 'location: https://part.test/tls-only'
want 'the rest of the same site still serves plaintext' "$(req part.test / | tail -n +2)" "plain"
want 'the redirected location serves normally over TLS' \
  "$(curl -ksS -m 5 --resolve part.test:18443:127.0.0.1 https://part.test:18443/tls-only)" "tls-only"
want 'an explicit rewrite is the more specific instruction' "$(hdrs part.test /both | grep '^location:')" 'location: /plain'
want 'and it stays the status that was written' "$(status part.test /both)" "302"

# A preflight for an upgrade must not signal the process that owns the listeners.
if [ "$(uname -s)" = Linux ]; then
  want "run --test --upgrade preflights without binding occupied listeners" \
    "$($BIN run -c $CFG --test --upgrade >/dev/null 2>&1; echo $?)" "0"
  kill -0 "$ORB" 2>/dev/null && ok "upgrade preflight leaves the running process alone" \
    || bad "upgrade preflight leaves the running process alone" "old process exited"
  want "the old process still serves after upgrade preflight" "$(status rw.test /)" "200"
else
  upgrade_output=$($BIN run -c $CFG --upgrade 2>&1); upgrade_rc=$?
  [ "$upgrade_rc" -ne 0 ] && ok "--upgrade is rejected outside Linux" \
    || bad "--upgrade is rejected outside Linux" "exit 0"
  has "the platform restriction is explained" "$upgrade_output" "Linux only"
fi

# --- hot reload --------------------------------------------------------------
python3 - <<'PY'
p = 'tmp/m2.yaml'
s = open(p).read()
site = """  - name: late
    server_names: [late.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "late\\n"

"""
open(p, 'w').write(s.replace('  - name: fallback', site + '  - name: fallback'))
PY
$BIN reload -c $CFG > tmp/reload.out 2>&1
sleep 1
want "reloaded site serves" "$(req late.test / | tail -n +2)" "late"
want "old sites keep serving" "$(req rw.test / | tail -n +2)" "plain"


# --- health check removes a dead backend ------------------------------------
kill $E1; wait $E1 2>/dev/null
sleep 3
all_a2=1
for _ in $(seq 4); do
  case "$(req app.test /)" in *'"backend": "a1"'*) all_a2=0;; esac
done
[ "$all_a2" = 1 ] && ok "dead backend taken out of rotation" || bad "dead backend taken out of rotation" "a1 still used"
kill $E2; wait $E2 2>/dev/null
sleep 4
want "all backends down -> 502" "$(status app.test /)" "502"

# --- upstream that never answers ---------------------------------------------
want "hanging upstream -> 504" "$(status hang.test /hang)" "504"
# 同一个 upstream 上两套时钟:location 的 `read_timeout` 盖过 upstream 的那一份,没写的照旧。
quick=$(curl -sS -m 5 -o /dev/null -H 'Host: hang.test' -w '%{http_code} %{time_total}' "$BASE/hang/quick")
slow=$(curl -sS -m 5 -o /dev/null -H 'Host: hang.test' -w '%{http_code} %{time_total}' "$BASE/hang")
want "短钟那条也是 504" "${quick%% *}" "504"
want "长钟那条也是 504" "${slow%% *}" "504"
awk -v r="$quick" 'BEGIN { split(r, a, " "); exit (a[2] + 0 < 0.9) ? 0 : 1 }' \
  && ok "location 的 300ms 盖过 upstream 的 1s" || bad "location 的 300ms 盖过 upstream 的 1s" "took ${quick##* }s"
awk -v r="$slow" 'BEGIN { split(r, a, " "); exit (a[2] + 0 >= 0.9) ? 0 : 1 }' \
  && ok "没写超时的 location 仍用 upstream 的那一份" || bad "没写超时的 location 仍用 upstream 的那一份" "took ${slow##* }s"
cat > tmp/loc-timeout.yaml <<'YAML'
listen:
  - id: web
    addr: 127.0.0.1:18097
sites:
  - name: a
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /zero
        upstream: x
        read_timeout: 0s
      - path: /
        return: {status: 200, body: "ok\n"}
        connect_timeout: 5s
upstreams:
  x:
    servers: ["127.0.0.1:19999"]
YAML
has "0s 的 location 超时被拒" "$($BIN check -c tmp/loc-timeout.yaml 2>&1)" "must be longer than 0"
has "不接后端的 location 写超时会警告" "$($BIN check -c tmp/loc-timeout.yaml 2>&1)" "never spent"
rm -f tmp/loc-timeout.yaml
sleep 1.2
awk '/"site":"hang"/ {split($0, a, "\"upstream_ms\":"); split(a[2], b, ","); if (b[1] + 0 >= 900) hit = 1} END {exit !hit}' \
  tmp/access.log \
  && ok "timed-out attempt still reports its time" || bad "timed-out attempt still reports its time" "no hang line with upstream_ms >= 900"

# --- reload refuses a structural change and says which part ------------------
# The access log is moved away first: logrotate's `postrotate` only sends a reload, and the log
# files must be reopened even when that reload turns out to be refused.
before=$(wc -l < tmp/access.log 2>/dev/null | tr -d ' ')
mv tmp/access.log tmp/access.log.moved
sed 's/^  threads: 2$/  threads: 3/' $CFG > $CFG.tmp && mv $CFG.tmp $CFG
$BIN reload -c $CFG >/dev/null 2>&1
sleep 1
grep -Eq 'server.*changed; apply with' tmp/run.log \
  && ok "structural change is refused by name" || bad "structural change is refused by name" "$(grep -c changed tmp/run.log)"
want "site still serves after a refused reload" "$(req rw.test / | tail -n +2)" "plain"
sleep 1.3
after=$(wc -l < tmp/access.log 2>/dev/null | tr -d ' ')
[ "${after:-0}" -ge 1 ] \
  && ok "a refused reload still reopens the moved log file" || bad "a refused reload still reopens the moved log file" "new file has ${after:-0} lines"
want "the moved file kept the lines written before it" "$(wc -l < tmp/access.log.moved | tr -d ' ')" "$before"
sed 's/^  threads: 3$/  threads: 2/' $CFG > $CFG.tmp && mv $CFG.tmp $CFG

# --- real_ip_from ------------------------------------------------------------
# Every request in this suite arrives from 127.0.0.1, which is exactly what a listener behind a
# local proxy sees: one address for every visitor. `real_ip_from` decides whether the address the
# proxy forwarded is believed -- and only for that listener.
REAL=http://127.0.0.1:18088
real() { # real HOST PATH HEADER -> status
  curl -sS -m 10 -o /tmp/orb_body -w '%{http_code}' -H "Host: $1" -H "$3" "$REAL$2" 2>/dev/null
}
real_body() { # real_body HOST PATH HEADER -> body
  curl -sS -m 10 -H "Host: $1" -H "$3" "$REAL$2" 2>/dev/null
}
want "an untrusted peer cannot name itself in" \
  "$(status real-untrusted.test / 'X-Forwarded-For: 203.0.113.7')" "403"
want "the same socket is admitted once the listener trusts it" \
  "$(real real.test / 'X-Forwarded-For: 203.0.113.7')" "200"
want "a forwarded address the ACL refuses is refused" \
  "$(real real.test / 'X-Forwarded-For: 198.51.100.9')" "403"
# Right to left, not left to right: the leftmost entry is the one a client wrote for itself, so
# an extra hop in front of the proxy cannot promote anyone.
want "a hop the listener does not trust wins over the leftmost" \
  "$(real real.test / 'X-Forwarded-For: 203.0.113.7, 198.51.100.9')" "403"
want "a chain of only trusted hops ends at the leftmost" \
  "$(real real.test / 'X-Forwarded-For: 203.0.113.7, 127.0.0.1')" "200"
want "no header leaves the proxy itself as the client" \
  "$(real real.test / 'X-Forwarded-For:')" "403"
# The address the backend is told about is the one the rules were applied to.
has "the backend sees the resolved client appended to the chain" \
  "$(real_body realxff.test / 'X-Forwarded-For: 203.0.113.7')" '"xff": "203.0.113.7, 203.0.113.7"'
# 值对还不够:那三个头是转发给 origin 的,名字的大小写也是它看到的字节。`X-Forwarded-*` 不在
# pingora 的 titled 表里,写成常量就全小写上去,手写了头表匹配的 origin 会看不见这三个头。
xff_names=$(real_body realxff.test / 'X-Forwarded-For: 203.0.113.7' | jq -r '.names | join(",")')
for name in X-Forwarded-For X-Forwarded-Proto X-Forwarded-Host; do
  case ",$xff_names," in
    *",$name,"*) ok "the origin is handed \`$name\` under that spelling" ;;
    *) bad "the origin is handed \`$name\` under that spelling" "the origin saw: $xff_names" ;;
  esac
done
# The log is buffered; give the maintenance service a beat to hand the lines over.
sleep 1.3
# The port a proxy's socket happens to use is not part of the address it reported, so the resolved
# client is logged bare; a directly-connected client keeps `ip:port`.
grep -q '"client":"203.0.113.7"' tmp/access.log \
  && ok "the access log names the resolved client, with no borrowed port" || bad "the access log names the resolved client, with no borrowed port" "$(grep -o '"client":"[^"]*"' tmp/access.log | tail -1)"
# One bucket per visitor. `rate: 1, burst: 3`: six rapid requests drain a bucket and leave less
# than one token behind, so what follows is refused whatever the timing of the loop.
for _ in 1 2 3 4 5 6; do real realrl.test / 'X-Forwarded-For: 203.0.113.7' >/dev/null; done
want "a throttled visitor is refused" \
  "$(real realrl.test / 'X-Forwarded-For: 203.0.113.7')" "429"
want "a second visitor is not charged for the first" \
  "$(real realrl.test / 'X-Forwarded-For: 198.51.100.9')" "200"
# The same limits on a listener with no trust list: both requests really do come from the proxy,
# so a brand-new address walks into the bucket the first one drained.
for _ in 1 2 3 4 5 6; do status realrl-plain.test / 'X-Forwarded-For: 203.0.113.7' >/dev/null; done
want "without a trust list a fresh address shares the proxy's drained bucket" \
  "$(status realrl-plain.test / 'X-Forwarded-For: 198.51.100.9')" "429"
# `real_ip_from` is not judged at all: `all` is a legitimate answer for a mesh that rewrites the
# header on every hop, and a hand-written list is the operator's own call. `check` still rejects what
# it cannot parse, and says nothing about who is trusted -- so this asserts silence.
cat > tmp/real-ip-bad.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18099", real_ip_from: ["10/8"]}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /, return: {status: 200, body: "ok\n"}}
YAML
has "check rejects a malformed real_ip_from entry" \
  "$($BIN check -c tmp/real-ip-bad.yaml 2>&1)" "not an IP"
cat > tmp/real-ip-all.yaml <<'YAML'
listen: [{id: web, addr: "127.0.0.1:18099", real_ip_from: ["all"]}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - {path: /, return: {status: 200, body: "ok\n"}}
YAML
# 断的是整词 `real_ip_from`:将来无论换成什么措辞的宽窄/信任面提醒,都会在这儿被看见 —— 这条要守的
# 不是某句话的写法,是「这个键的取值不写日志」。
hasnt "and check stays quiet about who is trusted -- that is the operator's call" \
  "$($BIN check -c tmp/real-ip-all.yaml 2>&1)" "real_ip_from"
rm -f tmp/real-ip-bad.yaml tmp/real-ip-all.yaml

# --- sites[].tls:一张证只属于一个站点 ----------------------------------------
# `listen[].tls` can only ever give an address one pair, so without this field a certificate from
# anywhere else could only be that default -- and would then answer for every name on the port.
ROOT="$PWD"
for n in site-a site-b; do
  if ! openssl x509 -checkend 864000 -noout -in "tmp/tls/$n.test.crt" >/dev/null 2>&1; then
    openssl req -x509 -newkey rsa:2048 -nodes \
      -keyout "tmp/tls/$n.test.key" -out "tmp/tls/$n.test.crt" -days 30 \
      -subj "/CN=$n.test" -addext "subjectAltName=DNS:$n.test" >/dev/null 2>&1
  fi
done
san_of() { # san_of NAME -> the SANs the handshake for that name offered
  echo | openssl s_client -connect 127.0.0.1:18443 -servername "$1" 2>/dev/null \
    | openssl x509 -noout -ext subjectAltName 2>/dev/null | grep -o 'DNS:[^,]*' | tr '\n' ' '
}

python3 - "$ROOT" <<'PY'
import sys
p = 'tmp/m2.yaml'
s = open(p).read()
site = """  - name: own-cert
    server_names: [site-a.test]
    listen: [tls]
    tls:
      cert: %s/tmp/tls/site-a.test.crt
      key: %s/tmp/tls/site-a.test.key
    locations:
      - path: /
        return:
          status: 200
          body: "site a\\n"

""" % (sys.argv[1], sys.argv[1])
open(p, 'w').write(s.replace('  - name: fallback', site + '  - name: fallback'))
PY
$BIN reload -c $CFG >/dev/null 2>&1
sleep 1
has "站点自己的证应答自己的名字" "$(san_of site-a.test)" "DNS:site-a.test"
want "那张证在 https 上照常服务" \
  "$(curl -ksS -m 5 --resolve site-a.test:18443:127.0.0.1 https://site-a.test:18443/)" "site a"
has "监听口那份证不受影响" "$(san_of tls.test)" "DNS:tls.test"
# 没有证的名字握手失败,不是拿监听口那份凑数(见 docs/08:宁可握手失败,不给一张名字不对的证)。
want "没配证的名字握手失败" "$(san_of site-b.test)" ""

# 撤掉 `tls:` 之后这个名字不再有属于自己的证:证被收回,不是留在仓库里继续应答。
python3 - <<'PY'
import re
p = 'tmp/m2.yaml'
s = open(p).read()
# 只动 own-cert 那一段:监听口的 `tls:` 长得一模一样,整文件替换会把监听口的证也删掉。
block = re.search(r'  - name: own-cert\n(?:.*\n)*?\n(?=  - name: )', s).group(0)
open(p, 'w').write(s.replace(block, re.sub(r'    tls:\n      cert: .*\n      key: .*\n', '', block)))
PY
$BIN reload -c $CFG >/dev/null 2>&1
sleep 1
want "撤掉 tls: 之后这个名字的握手失败" "$(san_of site-a.test)" ""
has "别的名字不受牵连" "$(san_of tls.test)" "DNS:tls.test"

# 恢复现场:后面的段落不该看见一个它们没写的站点。
python3 - <<'PY'
import re
p = 'tmp/m2.yaml'
s = open(p).read()
open(p, 'w').write(re.sub(r'\n  - name: own-cert\n(?:.*\n)*?\n(?=  - name: )', '\n', s))
PY
$BIN reload -c $CFG >/dev/null 2>&1
sleep 1
want "站点撤走之后一切照旧" "$(curl -ksS -m 5 --resolve tls.test:18443:127.0.0.1 https://tls.test:18443/)" "tls ok"
# 谁都能要这个名字的证,但只能有一个主人。
cat > tmp/site-cert.yaml <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
sites:
  - name: mine
    server_names: [site-a.test]
    listen: [web]
    tls:
      cert: $ROOT/tmp/tls/site-a.test.crt
      key: $ROOT/tmp/tls/site-a.test.key
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
YAML
want "站点自己指一张证是合法配置" "$($BIN check -c tmp/site-cert.yaml >/dev/null 2>&1; echo $?)" "0"

cat >> tmp/site-cert.yaml <<YAML
  - name: theirs
    server_names: [site-a.test]
    listen: [web]
    auto_tls: true
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
server:
  auto_tls:
    dir: /tmp/orbweb-cert-owner
YAML
has "一个名字两个主人被拒" "$($BIN check -c tmp/site-cert.yaml 2>&1)" "also names with"

python3 - <<'PY'
p = 'tmp/site-cert.yaml'
s = open(p).read()
open(p, 'w').write(s.replace("    auto_tls: true", "    auto_tls: true\n    tls:\n      cert: x\n      key: y"))
PY
has "同一个站点不能两个主人都要" "$($BIN check -c tmp/site-cert.yaml 2>&1)" "mutually exclusive"

# 指不到文件就在 `check` 里说文件,而不是等启动时炸。
cat > tmp/site-cert-missing.yaml <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
sites:
  - name: mine
    server_names: [site-a.test]
    listen: [web]
    tls:
      cert: /tmp/orbweb-no-such.crt
      key: $ROOT/tmp/tls/site-a.test.key
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
YAML
has "指不到文件就说那个文件" "$($BIN check -c tmp/site-cert-missing.yaml 2>&1)" "orbweb-no-such.crt"

# 站点配置的全部明确名称都必须由证书覆盖。
cat > tmp/site-cert-partial.yaml <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
sites:
  - name: mine
    server_names: [site-a.test, other.test]
    listen: [web]
    tls:
      cert: $ROOT/tmp/tls/site-a.test.crt
      key: $ROOT/tmp/tls/site-a.test.key
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
YAML
has "证上没有的名字会拒绝" "$($BIN check -c tmp/site-cert-partial.yaml 2>&1)" "is not covered by the certificate"
[ "$($BIN check -c tmp/site-cert-partial.yaml >/dev/null 2>&1; echo $?)" != 0 ] && ok "证书名称不完整属于配置错误" || bad "证书名称不完整属于配置错误" "exit 0"
rm -f tmp/site-cert.yaml tmp/site-cert-missing.yaml tmp/site-cert-partial.yaml

# --- shutdown drain ----------------------------------------------------------
# The last requests before the signal are still in the 64 KiB buffer; the maintenance
# service has to hand them over instead of letting the process exit with them inside.
status app.test '/healthz?marker=drain' >/dev/null
sleep 0.2
kill "$ORB"
wait "$ORB" 2>/dev/null
grep -q '"path":"/healthz?marker=drain"' tmp/access.log \
  && ok "buffered lines are flushed on shutdown" || bad "buffered lines are flushed on shutdown" "marker line missing"

# 段落自己写的东西自己收干净:上一段留下的改动会让下一段(以及下一次运行)看见一个没人写的配置,
# 而失败信息里看不到它的名字。
# `late` 是热加载那一段故意加进去的(下一次运行开头又会摘掉),`own-cert` 同理,所以比之前先把它们摘掉。
python3 - <<'PY'
import re
s = open('tmp/m2.yaml').read()
for name in ('late', 'own-cert'):
    s = re.sub(rf'\n  - name: {name}\n(?:.*\n)*?\n(?=  - name: )', '\n', s)
open('tmp/m2.yaml.now', 'w').write(s)
PY
if cmp -s tmp/m2.yaml.now tmp/m2.yaml.start; then
  ok "配置文件回到运行前的样子"
else
  bad "配置文件回到运行前的样子" "$(diff tmp/m2.yaml.start tmp/m2.yaml.now | head -6 | tr '\n' ' ')"
fi
rm -f tmp/m2.yaml.now tmp/m2.yaml.start

printf '\n%d checks passed, %d failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" = 0 ] || printf ' - %s\n' "${fails[@]}"
[ "${#fails[@]}" = 0 ]
