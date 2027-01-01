#!/usr/bin/env bash
# End-to-end check for `locations[].split`: 灰度 / 蓝绿的分组、稳定性、钉桶规则、无身份的回退,
# 以及 `check` 该出声的那几条。Run from the project root: bash tmp/split_check.sh
#
# 单元测试能算哈希,但算不出「这一发真的去了那台后端」:这里让两台后端各自报出自己的名字,
# 于是分桶是看得见的。缓存分桶那一条也只有在真网关上才测得到 —— 它测的是「同一个 URL,两个桶」
# 会不会互相污染。
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
DIR=tmp/split-run
CFG=$DIR/orbweb.yaml
BASE=http://127.0.0.1:18095
ADMIN=http://127.0.0.1:18096
AUTH='Authorization: Bearer split-check-pass'
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $(printf '%s' "$2" | head -3)";; esac; }

# 这一发被分到哪台后端(后端把自己的名字写在答话里)。
who() { # who <x-user> [extra curl 参数...]
  local user=$1
  shift
  curl -sS -m 10 -H "Host: split.test" -H "x-user: $user" "$@" "$BASE/" 2>/dev/null \
    | grep -oE '"backend": "[^"]+"' | sed 's/.*"\([a-z0-9]*\)"$/\1/'
}
# 同一个 URL 的缓存答话被谁写的。
who_cached() { # who_cached <x-user>
  curl -sS -m 10 -H "Host: split.test" -H "x-user: $1" "$BASE/cached/" 2>/dev/null \
    | grep -oE '"backend": "[^"]+"' | sed 's/.*"\([a-z0-9]*\)"$/\1/'
}

cleanup() {
  for pid in "${ORB:-}" "${S1:-}" "${C1:-}"; do
    [ -n "$pid" ] && kill "$pid" 2>/dev/null
  done
  wait 2>/dev/null
}
trap cleanup EXIT

rm -rf "$DIR" && mkdir -p "$DIR"

# 灰度桶的份数由参数写进 weights,reload 之后再用另一份。
write_cfg() { # write_cfg <canary 权重>
  cat > "$CFG" <<YAML
server:
  threads: 2
  daemon: false
  pid_file: /tmp/orbweb_split.pid
  upgrade_sock: /tmp/orbweb_split.sock
  error_log: $PWD/$DIR/error.log
  cache:
    max_bytes: 4m
    max_object_size: 64k
  admin:
    listen: 127.0.0.1:18096
    password: split-check-pass

listen:
  - id: web
    addr: 127.0.0.1:18095

upstreams:
  stable:
    servers: ["127.0.0.1:19141"]
  canary:
    servers: ["127.0.0.1:19142"]

sites:
  - name: one
    server_names: [split.test]
    listen: [web]
    locations:
      # 同一个 URL 两个桶:缓存必须分键,否则先进桶的那份答话会被另一个桶拿到。
      # 这一条与下面「/」那条用同一份 split(同一份 salt 与权重),否则两边切出来的桶不一样,
      # 那条断言测的就不是「同一个桶读别人的存体」了。反引号在这里会被未加引号的 heredoc 当成
      # 命令替换执行,所以注释里不用它。
      - path: /cached/
        upstream: stable
        cache:
          default_ttl: 60s
        split:
          key: header:x-user
          salt: v1
          weights:
            - {upstream: stable, weight: 9}
            - {upstream: canary, weight: $1}
      - path: /
        upstream: stable
        split:
          key: header:x-user
          salt: v1
          rules:
            - when:
                header: {X-Beta: "1"}
              upstream: canary
          weights:
            - {upstream: stable, weight: 9}
            - {upstream: canary, weight: $1}
YAML
}

write_cfg 1
python3 tmp/echo.py 19141 s1 >/dev/null 2>&1 & S1=$!
python3 tmp/echo.py 19142 c1 >/dev/null 2>&1 & C1=$!
sleep 0.5
$BIN run -c "$CFG" > "$DIR/run.log" 2>&1 & ORB=$!
for _ in $(seq 80); do
  [ "$(who probe)" = "s1" ] || [ "$(who probe)" = "c1" ] && break
  sleep 0.25
done

# --- 分得开、分得稳 ------------------------------------------------------------
want "a request gets split to one of the two backends" "$(who probe)" "s1"
first=$(who stable-user)
same=1
for _ in 1 2 3 4 5 6 7 8 9 10; do
  [ "$(who stable-user)" = "$first" ] || same=0
done
want "the same identity always lands in the same bucket" "$same" "1"

canary=0
for n in $(seq 1 200); do
  [ "$(who "user-$n")" = "c1" ] && canary=$((canary+1))
done
# 配的是 9:1。允许哈希的抽样偏差,但一个都没进来或进来一半都算坏。
if [ "$canary" -ge 6 ] && [ "$canary" -le 34 ]; then
  ok "the 9:1 split puts $canary/200 in the canary bucket"
else
  bad "the 9:1 split puts $canary/200 in the canary bucket" "want 6..34"
fi

# --- 钉桶规则 ------------------------------------------------------------------
want "a pinned identity skips the dice" "$(who anyone-at-all -H 'x-beta: 1')" "c1"
want "the pin needs the value to match exactly" "$(who another-user -H 'x-beta: 2')" "s1"

# --- 没有身份就不切 ------------------------------------------------------------
noident=0
for _ in 1 2 3 4 5 6 7 8 9 10; do
  body=$(curl -sS -m 10 -H "Host: split.test" "$BASE/" 2>/dev/null)
  case "$body" in *'"backend": "s1"'*) noident=$((noident+1));; esac
done
want "a request without the identity goes to the location's own upstream" "$noident" "10"

# --- 缓存按桶分键 --------------------------------------------------------------
# 先各找一个确定在两个桶里的身份(用带查询串的 URL 探,不进缓存)。
stable_user=""
canary_user=""
for n in $(seq 1 400); do
  got=$(who "probe-$n")
  [ -z "$stable_user" ] && [ "$got" = "s1" ] && stable_user="probe-$n"
  [ -z "$canary_user" ] && [ "$got" = "c1" ] && canary_user="probe-$n"
  [ -n "$stable_user" ] && [ -n "$canary_user" ] && break
done
if [ -z "$stable_user" ] || [ -z "$canary_user" ]; then
  bad "found one identity in each bucket" "400 次里没凑齐两个桶"
else
  ok "found one identity in each bucket ($stable_user / $canary_user)"
  # 同一个 URL 先进 canary 桶,再由 stable 桶来读:拿到别人的存体就是分键没做。
  want "the canary bucket fills its own entry" "$(who_cached "$canary_user")" "c1"
  want "the other bucket does not read that entry" "$(who_cached "$stable_user")" "s1"
fi

# --- 加权重只动边界 ------------------------------------------------------------
before=""
for n in $(seq 1 60); do
  before="$before$(who "user-$n") "
done
canary_before=$(printf '%s\n' "$before" | tr ' ' '\n' | grep -c '^c1$')
write_cfg 9
curl -sS -m 10 -o /dev/null -X POST -H "$AUTH" "$ADMIN/reload" 2>/dev/null
# reload 是异步的:等到同一批发出不同的结果为止,而不是睡固定时长。
for _ in $(seq 60); do
  after=""
  for n in $(seq 1 60); do
    after="$after$(who "user-$n") "
  done
  [ "$after" != "$before" ] && break
  sleep 0.25
done
canary_after=$(printf '%s\n' "$after" | tr ' ' '\n' | grep -c '^c1$')
if [ "$canary_after" -gt "$canary_before" ]; then
  ok "the 1:1 split moves more traffic into the canary ($canary_before -> $canary_after)"
else
  bad "the 1:1 split moves more traffic into the canary" "want > $canary_before, got $canary_after"
fi
# 原来在灰度里的人一个都不许被挤出去。
moved_out=0
for n in $(seq 1 60); do
  b=$(printf '%s' "$before" | cut -d' ' -f"$n")
  a=$(printf '%s' "$after" | cut -d' ' -f"$n")
  [ "$b" = "c1" ] && [ "$a" = "s1" ] && moved_out=$((moved_out+1))
done
want "raising the weight moves nobody out of the canary bucket" "$moved_out" "0"

# --- check 该出声的几条 --------------------------------------------------------
check_says() { # check_says <标签> <配置文件> <要看见的话>
  local out
  out=$($BIN check -c "$2" 2>&1)
  has "$1" "$out" "$3"
}
cat > "$DIR/bad-weight.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
upstreams:
  app:
    servers: ["127.0.0.1:19141"]
  other:
    servers: ["127.0.0.1:19142"]
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /
        upstream: app
        split:
          weights:
            - {upstream: other, weight: 0}
YAML
check_says "a zero weight is refused" "$DIR/bad-weight.yaml" "must be >= 1"

cat > "$DIR/bad-name.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
upstreams:
  app:
    servers: ["127.0.0.1:19141"]
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /
        upstream: app
        split:
          weights:
            - {upstream: ghost, weight: 1}
YAML
check_says "an unknown bucket is refused" "$DIR/bad-name.yaml" "unknown upstream \`ghost\`"

cat > "$DIR/bad-action.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
upstreams:
  app:
    servers: ["127.0.0.1:19141"]
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /
        return: {status: 200, body: "ok\n"}
        split:
          weights:
            - {upstream: app, weight: 1}
YAML
check_says "split with no upstream to fall back to is refused" "$DIR/bad-action.yaml" "needs \`upstream\`"

cat > "$DIR/warn-key.yaml" <<YAML
listen:
  - id: web
    addr: 127.0.0.1:18099
upstreams:
  app:
    servers: ["127.0.0.1:19141"]
  other:
    servers: ["127.0.0.1:19142"]
sites:
  - name: one
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /
        upstream: app
        split:
          key: header:x-beta
          weights:
            - {upstream: app, weight: 1}
            - {upstream: other, weight: 1}
YAML
check_says "a client-writable split key earns a warning" "$DIR/warn-key.yaml" "客户端自己能写的头"

printf '\n%d checks, %d failed\n' "$pass" "${#fails[@]}"
[ "${#fails[@]}" -eq 0 ] || { printf 'failed:\n'; printf '  - %s\n' "${fails[@]}"; exit 1; }
