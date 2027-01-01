#!/usr/bin/env bash
# End-to-end check for `error_page`:网关自己写出的错误答话换成配置的那份,而后端自己回的码不动。
# Run from the project root: bash tmp/error_page_check.sh
#
# 单元测试能验校验,但验不出「这一发的正文真是那份文件里的字」以及「`Retry-After` 还在」。
# 后者是这条特性的要害:换正文不该把协议要求的头一起换掉。
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
DIR=tmp/errpage-run
CFG=$DIR/orbweb.yaml
BASE=http://127.0.0.1:18097
ADMIN=http://127.0.0.1:18098
AUTH='Authorization: Bearer err-check-pass'
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $(printf '%s' "$2" | tr '\n' '|' | head -c 200)";; esac; }

# 状态行 + 头 + 正文,一次拿全。整个响应转成小写:断言要比的是头名与正文,而 curl 打的头名
# 大小写跟着实现走,不该让断言去迁就它。
peek() { # peek <path> [其它 curl 参数...]
  local path=$1
  shift
  curl -sS -m 10 -i -H "Host: err.test" "$@" "$BASE$path" 2>/dev/null \
    | tr -d '\r' | tr 'A-Z' 'a-z' | head -40
}
# 改配置里活上游的地址,然后 reload(热加载这条路顺便也验了)。
point_at() { # point_at <port>
  sed "s#\"127.0.0.1:191[0-9]*\"\]#\"127.0.0.1:$1\"]#" "$CFG" > "$CFG.tmp" && mv "$CFG.tmp" "$CFG"
  curl -sS -m 10 -o /dev/null -X POST -H "$AUTH" "$ADMIN/reload" 2>/dev/null
}

cleanup() {
  for pid in "${ORB:-}" "${BK:-}"; do
    [ -n "$pid" ] && kill "$pid" 2>/dev/null
  done
  wait 2>/dev/null
}
trap cleanup EXIT

rm -rf "$DIR" && mkdir -p "$DIR/htdocs" "$DIR/htdocs-api"
printf '<!doctype html><p>backends are asleep</p>\n' > "$DIR/50x.html"
printf 'here\n' > "$DIR/htdocs/present.txt"
printf 'alice:secret\n' > "$DIR/htpasswd"

cat > "$CFG" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: /tmp/orbweb_errpage.pid
  upgrade_sock: /tmp/orbweb_errpage.sock
  error_log: $PWD/$DIR/error.log
  admin:
    listen: 127.0.0.1:18098
    password: err-check-pass

listen:
  - id: web
    addr: 127.0.0.1:18097

upstreams:
  alive:
    servers: ["127.0.0.1:19143"]

sites:
  - name: one
    server_names: [err.test]
    listen: [web]
    error_page:
      # 5xx 整段:既覆盖网关自己的 502,也覆盖后端自己回的 500 —— 后半截正是用来验划线的。
      - statuses: 5xx
        file: $PWD/$DIR/50x.html
      - statuses: 429
        body: "slow down\n"
        content_type: text/plain; charset=utf-8
      - statuses: 4xx
        body: "site 4xx\n"
    locations:
      # 站点那份:静态文件找不到 → 404 → 站点的 4xx 那条。
      - path: /files/
        root: $PWD/$DIR/htdocs
      # 这一条自己那份:整块替换站点级,所以 4xx 那条在这里不作数。
      - path: /api/
        root: $PWD/$DIR/htdocs-api
        error_page:
          - statuses: 404
            body: "api 404\n"
      - path: /private/
        basic_auth:
          realm: err
          file: $PWD/$DIR/htpasswd
        upstream: alive
      - path: /limited/
        upstream: alive
        limits:
          rate: 1
          burst: 1
          status: 429
          retry_after: 3s
      - path: /
        upstream: alive
YAML

python3 tmp/echo.py 19143 bk >/dev/null 2>&1 & BK=$!
sleep 0.5
$BIN run -c "$CFG" > "$DIR/run.log" 2>&1 & ORB=$!
for _ in $(seq 80); do
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -H "Host: err.test" "$BASE/" 2>/dev/null)
  [ "$code" = "200" ] && break
  sleep 0.25
done

# --- 站点级:文件与内联两种正文 ------------------------------------------------
out=$(peek /files/missing.txt)
has "a static 404 carries the site page" "$out" "site 4xx"
has "and the page's own content type" "$out" "content-type: text/html; charset=utf-8"
has "without losing the request id" "$out" "x-orbweb-request-id:"
want "the status stays 404" "$(printf '%s' "$out" | head -1)" "http/1.1 404 not found"
# 正文换了,Content-Length 得跟着换 —— `gen_error_response` 是按 0 写好的。
want "the content length describes the new body" \
  "$(printf '%s' "$out" | grep -m1 '^content-length:' | sed 's/.*: //')" "9"

for _ in 1 2 3 4; do out=$(peek /limited/); done
has "a rate-limit refusal carries the inline page" "$out" "slow down"
has "and keeps retry-after" "$out" "retry-after: 3"
want "the status stays 429" "$(printf '%s' "$out" | head -1)" "http/1.1 429 too many requests"

# --- location 级整块替换站点级 ------------------------------------------------
out=$(peek /api/whatever.txt)
has "the location's own page wins over the site's" "$out" "api 404"
case "$out" in *"site 4xx"*) bad "the site page does not leak in" "saw 'site 4xx'";; *) ok "the site page does not leak in";; esac

# --- 401:换了正文,挑战头还在 --------------------------------------------------
out=$(peek /private/x)
has "a basic-auth refusal carries the site page" "$out" "site 4xx"
has "and keeps the challenge header" "$out" "www-authenticate: basic realm=\"err\""
want "the status stays 401" "$(printf '%s' "$out" | head -1)" "http/1.1 401 unauthorized"

# --- 502:后端全死,答话来自那份文件 -------------------------------------------
point_at 19148
out=""
for _ in $(seq 40); do
  out=$(peek /gone)
  case "$out" in *"backends are asleep"*) break;; esac
  sleep 0.25
done
has "a dead backend answers with the configured page" "$out" "backends are asleep"
want "the status stays 502" "$(printf '%s' "$out" | head -1 | cut -d' ' -f2)" "502"

# --- 划线:后端自己回的码不动 --------------------------------------------------
point_at 19143
out=""
for _ in $(seq 40); do
  out=$(peek /dead)
  case "$out" in *"boom"*) break;; esac
  sleep 0.25
done
# 站点那条 5xx 规则覆盖 500 吗?不覆盖 —— 这一发的 500 是后端自己落的笔。
has "the backend's own 500 body passes through" "$out" "boom"
case "$out" in *"backends are asleep"*) bad "the gateway does not rewrite a backend's answer" "saw the error page";; *) ok "the gateway does not rewrite a backend's answer";; esac
want "and the status is the backend's" "$(printf '%s' "$out" | head -1 | cut -d' ' -f2)" "500"

# --- 没认出站点的那一发不受影响 ------------------------------------------------
# 这里不能走 peek:它已经带了一个 Host,再叠一个会变成两个 Host 头,而先到的那个才算数。
out=$(curl -sS -m 10 -i -H 'Host: nosuch.test' "$BASE/files/missing.txt" 2>/dev/null \
  | tr -d '\r' | tr 'A-Z' 'a-z' | head -20)
has "an unmatched host keeps the gateway's own line" "$out" "no site serves host="
case "$out" in *"site 4xx"*) bad "no page is applied before a site is known" "saw 'site 4xx'";; *) ok "no page is applied before a site is known";; esac

# --- check 该出声的几条 --------------------------------------------------------
check_says() { # check_says <标签> <配置文件> <要看见的话>
  local out
  out=$($BIN check -c "$2" 2>&1)
  has "$1" "$out" "$3"
}
cat > "$DIR/both.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    error_page:
      - statuses: 502
        file: $PWD/$DIR/50x.html
        body: "both\n"
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
YAML
check_says "file and body together is refused" "$DIR/both.yaml" "mutually exclusive"

cat > "$DIR/range.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    error_page:
      - statuses: 200
        body: "no\n"
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
YAML
check_says "a success code is refused" "$DIR/range.yaml" "out of range"

cat > "$DIR/class.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    error_page:
      - statuses: "9xx"
        body: "no\n"
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
YAML
check_says "an unknown status class is refused" "$DIR/class.yaml" "unknown status class"

cat > "$DIR/missing.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    error_page:
      - statuses: 502
        file: $PWD/$DIR/nope-does-not-exist.html
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
YAML
check_says "an unreadable page is refused" "$DIR/missing.yaml" "cannot read"

printf '\n%d checks, %d failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" -eq 0 ] || { printf 'failed:\n'; printf '  - %s\n' "${fails[@]}"; exit 1; }
