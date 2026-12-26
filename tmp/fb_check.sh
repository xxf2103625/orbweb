#!/usr/bin/env bash
# 上一次能用的配置缓存 + 起不来时回退:一次性验证脚本。
set -u
BIN=${BIN:-target/debug/orbweb}
D=tmp/fb
PW=fbtestpassword1234
ok=0 bad=0
good() { ok=$((ok + 1)); echo "ok   $1"; }
fail() { bad=$((bad + 1)); echo "FAIL $1"; }
say() { if [ "$2" = ok ]; then good "$1"; else fail "$1"; fi; }
admin() { curl -sS -H "Authorization: Bearer $PW" "http://127.0.0.1:18078$1" "${@:2}"; }
wait_port() { for _ in $(seq 100); do curl -sS -o /dev/null "http://127.0.0.1:18077/" -H 'Host: fb.demo.local' 2>/dev/null && return 0; sleep 0.1; done; return 0; }

rm -rf "$D"; mkdir -p "$D/htdocs"
echo '<h1>one</h1>' > "$D/htdocs/index.html"
cat > "$D/orbweb.yaml" <<'YAML'
server:
  threads: 1
  admin:
    listen: 127.0.0.1:18078
    password: "fbtestpassword1234"
listen:
  - id: web
    addr: 127.0.0.1:18077
sites:
  - name: fb-one
    server_names: [fb.demo.local]
    listen: [web]
    locations:
      - path: /
        root: htdocs
        index: [index.html]
YAML

# 1) 正常启动:缓存写出来,内容跟入口文件一致
"$BIN" run -c "$D/orbweb.yaml" > "$D/run1.log" 2>&1 &
P1=$!
wait_port
sleep 0.5
[ -d "$D/orbweb.yaml.last-good" ] && say "启动之后有缓存目录" ok || say "启动之后有缓存目录" bad
cmp -s "$D/orbweb.yaml" "$D/orbweb.yaml.last-good/orbweb.yaml" && say "缓存里的入口文件跟盘上一样" ok || say "缓存里的入口文件跟盘上一样" bad
want=$(stat -f %Lp "$D/orbweb.yaml" 2>/dev/null || stat -c %a "$D/orbweb.yaml")
perm=$(stat -f %Lp "$D/orbweb.yaml.last-good/orbweb.yaml" 2>/dev/null || stat -c %a "$D/orbweb.yaml.last-good/orbweb.yaml")
[ "$perm" = "$want" ] && say "缓存文件权限 $perm(跟入口文件一致)" ok || say "缓存文件权限 $perm(入口文件是 $want)" bad
admin /status | grep -q '"fallback":null' && say "正常启动时 /status 的 fallback 是 null" ok || say "正常启动时 /status 的 fallback 是 null" bad
curl -sS -H 'Host: fb.demo.local' http://127.0.0.1:18077/ | grep -q '<h1>one</h1>' && say "静态站点回的是盘上的那份" ok || say "静态站点回的是盘上的那份" bad
kill $P1; wait $P1 2>/dev/null

# 2) 改坏了再启动:回退到缓存,站点还在,相对 root 仍解析到配置目录
printf 'sites:\n  - name: broken\n    server_names: [fb.demo.local]\n    listen: [nope]\n    locations:\n      - path: /\n        root: htdocs\n' > "$D/orbweb.yaml"
"$BIN" run -c "$D/orbweb.yaml" > "$D/run2.log" 2>&1 &
P2=$!
wait_port
sleep 0.5
grep -q '改用上一次能正常启动的配置' "$D/run2.log" && say "console 说清了改用缓存那份" ok || say "console 说清了改用缓存那份" bad
grep -q '起不来' "$D/run2.log" && say "console 先说了入口文件为什么起不来" ok || say "console 先说了入口文件为什么起不来" bad
fb=$(admin /status | sed -n 's/.*"fallback":"\([^"]*\)".*/\1/p')
[ "$fb" = "$D/orbweb.yaml.last-good" ] && say "/status 的 fallback 指向缓存目录 $fb" ok || say "/status 的 fallback 指向缓存目录(实际:$fb)" bad
curl -sS -H 'Host: fb.demo.local' http://127.0.0.1:18077/ | grep -q '<h1>one</h1>' && say "回退之后站点还开着(缓存里的相对 root 仍指配置目录)" ok || say "回退之后站点还开着(缓存里的相对 root 仍指配置目录)" bad
admin /config | grep -q 'listen: \[nope\]' && say "GET /config 给的是盘上那份坏文件(该修的是它)" ok || say "GET /config 给的是盘上那份坏文件" bad
code=$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $PW" http://127.0.0.1:18078/config/history)
[ "$code" = 404 ] && say "GET /config/history 已经没有了(404)" ok || say "GET /config/history 已经没有了(实际 $code)" bad
code=$(curl -sS -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $PW" http://127.0.0.1:18078/config/rollback)
[ "$code" = 404 ] && say "POST /config/rollback 已经没有了(404)" ok || say "POST /config/rollback 已经没有了(实际 $code)" bad

# 3) 修好并 reload:回退标记清掉,缓存刷成新那份
cat > "$D/orbweb.yaml" <<'YAML'
server:
  threads: 1
  admin:
    listen: 127.0.0.1:18078
    password: "fbtestpassword1234"
listen:
  - id: web
    addr: 127.0.0.1:18077
sites:
  - name: fb-two
    server_names: [fb.demo.local]
    listen: [web]
    locations:
      - path: /
        root: htdocs
        index: [index.html]
YAML
curl -sS -X POST -H "Authorization: Bearer $PW" http://127.0.0.1:18078/reload | grep -q '"ok":true' && say "修好之后 reload 通过" ok || say "修好之后 reload 通过" bad
sleep 0.5
admin /status | grep -q '"fallback":null' && say "reload 之后 fallback 回到 null" ok || say "reload 之后 fallback 回到 null" bad
grep -q 'fb-two' "$D/orbweb.yaml.last-good/orbweb.yaml" && say "缓存刷成了新那份" ok || say "缓存刷成了新那份" bad
kill $P2; wait $P2 2>/dev/null

# 4) 没有缓存时坏了就是起不来;check 不写缓存
D2=tmp/fb2
rm -rf "$D2"; mkdir -p "$D2/htdocs"; echo '<h1>two</h1>' > "$D2/htdocs/index.html"
cp "$D/orbweb.yaml" "$D2/orbweb.yaml"
"$BIN" run -c "$D2/orbweb.yaml" > "$D2/run.log" 2>&1 &
P3=$!
wait_port; sleep 0.3; kill $P3; wait $P3 2>/dev/null
[ -d "$D2/orbweb.yaml.last-good" ] && say "换一份配置也有它自己的缓存" ok || say "换一份配置也有它自己的缓存" bad
rm -rf "$D2/orbweb.yaml.last-good"
printf 'sites:\n  - name: broken\n    listen: [nope]\n' > "$D2/orbweb.yaml"
"$BIN" run -c "$D2/orbweb.yaml" > "$D2/bad.log" 2>&1
rc=$?
[ "$rc" -ne 0 ] && say "没有缓存时坏了就是启动失败(退出码 $rc)" ok || say "没有缓存时坏了就是启动失败" bad
grep -q '没有可用的上一次配置' "$D2/bad.log" && say "失败原因里说了没有缓存可用" ok || say "失败原因里说了没有缓存可用" bad
"$BIN" check -c "$D2/orbweb.yaml" > /dev/null 2>&1
[ ! -e "$D2/orbweb.yaml.last-good" ] && say "check 不写缓存" ok || say "check 不写缓存" bad
rm -rf "$D" "$D2"

echo "$ok passed, $bad failed"
[ "$bad" -eq 0 ]
