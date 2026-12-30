#!/usr/bin/env bash
# End-to-end check for `server.watch_config`: an edit to the entry file or an included fragment
# is applied without a signal, a broken edit is refused once and then left alone, and the process
# never reloads on top of a change it made itself. Run from the project root.
set -u
cd "$(dirname "$0")/.." || exit 1
BIN="${BIN:-target/debug/orbweb}"
CFG=tmp/watch.yaml
FRAG=tmp/watch.d/10-site.yaml
# 片段所在的目录得自己造:开发机上它早就存在(上一次跑留下的),所以这条缺失从没暴露过 ——
# 换一台机器、或者把夹具拷到别处跑,第一次就在第 22 行的 heredoc 上失败,而后面的断言全都
# 对着「配置根本没写出去」报错。
mkdir -p tmp/watch.d
BASE=http://127.0.0.1:18090
AUTH='Authorization: Bearer watch-check-pass'
LOG=tmp/watch-run.log
pass=0
fails=()

ok()   { pass=$((pass+1)); printf 'ok   %s\n' "$1"; }
bad()  { fails+=("$1"); printf 'FAIL %s\n       got: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1" || bad "$1" "want $3, got $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "no '$3' in: $2";; esac; }

site() { # site BODY -> rewrite the fragment so `body:` says BODY
  cat > "$FRAG" <<YAML
sites:
  - name: one
    server_names: [watch.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "$1"
YAML
}

logs() { cat tmp/watch-error.log "$LOG" 2>/dev/null; }
served() { curl -sS -m 10 -H 'Host: watch.test' "$BASE/" 2>/dev/null; }
# The watcher polls once a second; two and a half seconds is two cycles plus slack.
settled() { sleep 2.5; }

cleanup() {
  [ -n "${ORB:-}" ] && kill "$ORB" 2>/dev/null
  [ -n "${ORB_SLOW:-}" ] && kill "$ORB_SLOW" 2>/dev/null
  rm -f tmp/watch.d/20-second.yaml tmp/watch.d/notes.txt
  site "first"
  wait 2>/dev/null
}
trap cleanup EXIT

# --- what `check` refuses ---------------------------------------------------
cat > tmp/watch_bad.yaml <<'YAML'
server: {watch_config: "0s"}
listen: [{id: web, addr: "127.0.0.1:18098"}]
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations: [{path: /, return: {status: 200, body: "x\n"}}]
YAML
has "check refuses an interval with nothing to wait on" \
  "$($BIN check -c tmp/watch_bad.yaml 2>&1)" 'server.watch_config must be >= 250ms'
rm -f tmp/watch_bad.yaml

site "first"
rm -f "$LOG" tmp/watch-error.log
$BIN run -c $CFG > "$LOG" 2>&1 & ORB=$!
# 502 也算 curl 成功,那时后端还没起来;要的是「这个站在答什么」。
for _ in $(seq 40); do
  case "$(curl -sS -m 2 -o /dev/null -w '%{http_code}' -H 'Host: watch.test' "$BASE/")" in
    000|502) ;;
    *) break ;;
  esac
  sleep 0.25
done

has "the watcher says what it is doing" "$(logs)" 'watching the configuration every 1s'
want "the site serves what the fragment says" "$(served)" "first"

# --- an edit nobody announced ------------------------------------------------
site "second"
settled
want "an edited fragment is applied without a signal" "$(served)" "second"
has "and the log says it came from the watcher" "$(logs)" 'configuration changed on disk, applied version 2'

# --- a broken edit -----------------------------------------------------------
printf 'sites: [ {this is: not, a valid: site,\n' > "$FRAG"
settled
want "a broken fragment leaves the last good configuration serving" "$(served)" "second"
has "the refusal names what is wrong" "$(logs)" 'watched configuration change refused'
refusals=$(logs | grep -c 'watched configuration change refused')
sleep 3
want "and is not repeated every poll" "$(logs | grep -c 'watched configuration change refused')" "$refusals"

# --- the next edit still lands ----------------------------------------------
site "third"
settled
want "the next edit is picked up after a refusal" "$(served)" "third"
want "the watcher applied exactly the changes on disk" \
  "$(logs | grep -c 'configuration changed on disk, applied version')" "2"

# --- a refused API write must not come back as a phantom version --------------
# `PUT /sites/{name}` writes the fragment, gets refused, and writes the old text back. The watcher
# has to be left baselined on the text that is actually there, or it applies that rollback a second
# later as a change nobody made: a new version, a fresh ETag for every client, an audit line and a
# rollback slot spent on nothing.
ver=$(curl -sS -m 5 -H "$AUTH" "http://127.0.0.1:18099/status" | python3 -c 'import json,sys; print(json.load(sys.stdin)["version"])')
code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X PUT \
  -H "$AUTH" -H "If-Match: \"$ver\"" -H 'Content-Type: application/json' \
  -d '{"name":"one","server_names":["watch.test"],"listen":["nosuch"],"locations":[{"path":"/","return":{"status":200,"body":"no\n"}}]}' \
  "http://127.0.0.1:18099/sites/one")
want "an API write the configuration refuses is refused" "$code" "422"
want "and the refused text is not left in the file" "$(grep -c 'nosuch' "$FRAG")" "0"
want "the site still serves what it did" "$(served)" "third"
settled
want "the rollback is not applied as a change nobody made" \
  "$(logs | grep -c 'configuration changed on disk, applied version')" "2"
# The window is the poll that starts while an API write is in flight: it sees the refused text,
# waits for the apply lock behind that write, and then finds the rollback already back in place.
# Applying what it holds would be a phantom version, so the check is repeated under the lock. A
# few rounds raise the chance of landing in that window; the text differs each round so the write
# is never a no-op against the file.
for round in 2 3 4 5; do
  ver=$(curl -sS -m 5 -H "$AUTH" "http://127.0.0.1:18099/status" | python3 -c 'import json,sys; print(json.load(sys.stdin)["version"])')
  body=$(python3 -c "import json,sys; print(json.dumps({'name':'one','server_names':['watch.test'],'listen':['nosuch'],'locations':[{'path':'/','return':{'status':200,'body':'no $round\\\\n'}}]}))")
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X PUT \
    -H "$AUTH" -H "If-Match: \"$ver\"" -H 'Content-Type: application/json' \
    -d "$body" "http://127.0.0.1:18099/sites/one")
  want "round $round: the refused write is refused" "$code" "422"
  want "round $round: nothing of it is left in the file" "$(grep -c 'nosuch' "$FRAG")" "0"
  settled
done
want "and no round left a phantom version behind" \
  "$(logs | grep -c 'configuration changed on disk, applied version')" "2"

# --- an entry-file edit works the same way ----------------------------------
python3 - <<'PY'
s = open('tmp/watch.yaml').read()
open('tmp/watch.yaml', 'w').write(s.replace('addr: 127.0.0.1:18090', 'addr: 127.0.0.1:18090\n# touched'))
PY
settled
want "an entry-file edit is applied too" "$(served)" "third"
has "as a new version" "$(logs)" 'applied version 4'

# --- a fragment nobody has read yet ------------------------------------------
# A new file changes no size and no mtime of anything the watcher already stats, and its own file
# list cannot name a file it has never read. Re-expanding the `include:` entries is what sees it.
served_two() { curl -sS -m 10 -H 'Host: two.test' "$BASE/" 2>/dev/null; }
# 边缘自己答的 404 自带正文(点名客户端送的那个 host,见 server.unknown_host_action 的口径),
# 所以这一条量状态码,正文另测 —— 早先它期望空正文,那是 404 没有正文时代的写法。
want "a host no fragment has declared is a 404" \
  "$(curl -sS -o /dev/null -w '%{http_code}' -m 10 -H 'Host: two.test' "$BASE/" 2>/dev/null)" "404"
has "and the body names the host nobody serves" "$(served_two)" 'no site serves host=two.test'
cat > tmp/watch.d/20-second.yaml <<'YAML'
sites:
  - name: two
    server_names: [two.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "two\n"
YAML
settled
want "a fragment that just appeared is applied without a signal" "$(served_two)" "two"
has "and the log says it came from the watcher" "$(logs)" 'configuration changed on disk, applied version 5'
# A file no `include:` reads must not look like a change: `PUT /config` answers 412 on this signal,
# so a false positive would block every write until somebody thought to reload.
touch tmp/watch.d/notes.txt
settled
want "a file no include reads is not a pending change" \
  "$(logs | grep -c 'configuration changed on disk, applied version')" "4"
rm -f tmp/watch.d/20-second.yaml tmp/watch.d/notes.txt

kill "$ORB" 2>/dev/null; wait "$ORB" 2>/dev/null
python3 - <<'PY'
s = open('tmp/watch.yaml').read()
open('tmp/watch.yaml', 'w').write(s.replace('\n# touched', ''))
PY

# --- 事件先到,轮询兜底 --------------------------------------------------------
# 同一份配置、周期改成 20 秒,再起一个进程(同一份 fragment,所以它应用的是同一批文字)。
# Linux 上文件系统先把它叫醒,一秒之内就该看见新内容;开发机(macOS)没有这个事件源 ——
# `src/fswatch.rs` 记着为什么:tokio 在那种平台上的驱动本身就是 kqueue,把 kqueue 描述符再注册进
# 去是 EINVAL,实测。所以那边要断言的恰好相反:两秒之内还没应用,这一台确实只能等周期。
CFG_SLOW=tmp/watch-slow.yaml
SLOW=http://127.0.0.1:18097
cat > "$CFG_SLOW" <<'YAML'
server:
  threads: 1
  daemon: false
  pid_file: /tmp/orbweb_watch_slow.pid
  upgrade_sock: /tmp/orbweb_watch_slow.sock
  error_log: tmp/watch-slow-error.log
  watch_config: 20s
include: [watch.d]
listen:
  - id: web
    addr: 127.0.0.1:18097
YAML
rm -f tmp/watch-slow-error.log
$BIN run -c $CFG_SLOW > tmp/watch-slow-run.log 2>&1 & ORB_SLOW=$!
for _ in $(seq 40); do
  case "$(curl -sS -m 2 -o /dev/null -w '%{http_code}' -H 'Host: watch.test' "$SLOW/")" in
    000|502) ;;
    *) break ;;
  esac
  sleep 0.25
done
slow_logs() { cat tmp/watch-slow-error.log tmp/watch-slow-run.log 2>/dev/null; }
# 从写下 fragment 到那个进程开始服务新内容,过了多少秒(等满 6 秒就报 6)
site slow
slow_wait=$(python3 - <<PY
import time, urllib.request
start = time.monotonic()
while time.monotonic() - start < 6.0:
    try:
        req = urllib.request.Request("$SLOW/", headers={"Host": "watch.test"})
        if urllib.request.urlopen(req, timeout=1).read().decode().strip() == "slow":
            break
    except Exception:
        pass
    time.sleep(0.05)
print("fast" if time.monotonic() - start < 5 else "slow")
PY
)
if [ "$(uname -s)" = Linux ]; then
  want "20 秒的周期之内就应用了,是文件系统先叫醒的" "$slow_wait" "fast"
  has "并且日志说清楚了盯住几个目录" "$(slow_logs)" 'watching 2 configuration directories for changes'
else
  want "没有事件源的机器不假装自己收到了事件" "$slow_wait" "slow"
  want "并且日志不声称自己在盯目录" "$(slow_logs | grep -c 'configuration director.* for changes')" "0"
fi
kill "$ORB_SLOW" 2>/dev/null; wait "$ORB_SLOW" 2>/dev/null
rm -f "$CFG_SLOW" tmp/watch-slow-run.log tmp/watch-slow-error.log /tmp/orbweb_watch_slow.pid /tmp/orbweb_watch_slow.sock

echo
if [ "${#fails[@]}" -eq 0 ]; then
  printf '%d checks passed, 0 failed\n' "$pass"
else
  printf '%d passed, %d failed:\n' "$pass" "${#fails[@]}"
  for f in "${fails[@]}"; do printf ' - %s\n' "$f"; done
  exit 1
fi
