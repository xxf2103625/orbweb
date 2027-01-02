#!/usr/bin/env bash
# `orbweb from-nginx` 的端到端检查:草稿要能过 orbweb 自己的 check,而翻不动的东西必须逐条点名。
# Run from the project root: bash tmp/nginx_check.sh
#
# 单测覆盖的是形状(解析、映射、报告的措辞),这里验的是只有真跑一遍才知道的事:
# include 真的被跟进了、草稿真的过 `orbweb check`、--strict 的退出码、坏文件的退出码。
set -u
cd "$(dirname "$0")/.." || exit 1
BIN=$PWD/target/debug/orbweb
RUN=$(mktemp -d "${TMPDIR:-/tmp}/orbweb-nginx.XXXXXXXX") || exit 1
CRT=$PWD/conf/certs/example.crt
KEY=$PWD/conf/certs/example.key
PASS=0
FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  BAD  %s: %s\n' "$1" "$2"; }
want() { [ "$2" = "$3" ] && ok "$1 ($2)" || bad "$1" "期望 $3,实得 $2"; }
has()  { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "没找到 '$3':$(printf '%s' "$2" | tr '\n' '|' | head -c 300)";; esac; }
hasnt(){ case "$2" in *"$3"*) bad "$1" "不该出现 '$3'";; *) ok "$1";; esac; }

mkdir -p "$RUN/conf.d"

# 一份「像真的」的 nginx 配置:主文件 + conf.d 的两份 vhost,里面既有能翻的也有翻不动的。
cat > "$RUN/nginx.conf" <<NGINX
worker_processes auto;
events { worker_connections 1024; }
http {
    include $RUN/conf.d/*.conf;
    limit_req_zone \$binary_remote_addr zone=api:10m rate=5r/s;
    upstream api {
        least_conn;
        server 10.0.0.11:8080;
        server 10.0.0.12:8080 weight=3 max_fails=2 fail_timeout=15s max_conns=20;
        keepalive 32;
    }
    server {
        listen 80;
        listen 443 ssl http2;
        server_name api.example.com;
        ssl_certificate $CRT;
        ssl_certificate_key $KEY;
        client_max_body_size 20m;
        add_header X-Frame-Options SAMEORIGIN always;
        add_header X-Trace \$request_id;
        location / {
            proxy_pass http://api;
            proxy_read_timeout 60s;
            proxy_set_header Host \$host;
            proxy_set_header X-Real-IP \$remote_addr;
            proxy_set_header X-Tenant keep-me;
            limit_req zone=api burst=20 nodelay;
        }
        location /v2/ { proxy_pass http://api/api-v2/; }
        location /php { fastcgi_pass unix:/run/php-fpm.sock; }
        location /legacy {
            proxy_pass http://10.0.0.9:8080;
            proxy_cache one;
            sub_filter 'old' 'new';
        }
    }
}
NGINX

cat > "$RUN/conf.d/spa.conf" <<NGINX
server {
    listen 8080;
    server_name spa.example.com;
    root /var/www/dist;
    location / {
        try_files \$uri \$uri/ /index.html;
        expires 1h;
    }
    location /files { alias /srv/files/; autoindex on; }
    location /admin {
        auth_basic "staff";
        auth_basic_user_file /etc/nginx/.htpasswd;
        proxy_pass http://api;
    }
    location /gone { return 410; }
    location /jump { rewrite ^/jump https://spa.example.com/home permanent; }
    allow 10.0.0.0/8;
    deny all;
}
NGINX

cat > "$RUN/conf.d/catchall.conf" <<NGINX
server {
    listen 80 default_server;
    server_name _;
    if (\$http_x_debug) { set \$flag 1; }
    return 444;
}
NGINX

err=$($BIN from-nginx "$RUN/nginx.conf" -o "$RUN/orbweb.yaml" 2>&1 >/dev/null)
code=$?
draft=$(cat "$RUN/orbweb.yaml")

# --- 草稿本身 ------------------------------------------------------------------
want "从 nginx 出草稿是 0" "$code" "0"
[ -s "$RUN/orbweb.yaml" ] && ok "草稿写了文件" || bad "草稿写了文件" "文件是空的"
has "站点按 server_name 命名" "$draft" "name: api-example-com"
has "include 里的 vhost 也进来了" "$draft" "spa-example-com"
has "兜底站点用 default_site 表达" "$draft" "default_site: true"
has "两个监听口共用一个 TLS 口" "$draft" "l-443-tls"
has "证书按 nginx 原样抄" "$draft" "conf/certs/example.crt"
has "upstream 带权重" "$draft" "weight: 3"
has "max_fails/fail_timeout 落到 passive" "$draft" "fail_timeout: 15s"
has "限速落到 location" "$draft" "rate: 5"
has "burst 落下来了" "$draft" "burst: 20"
has "try_files 变 fallback" "$draft" "fallback: /index.html"
has "站点级响应头落到 location" "$draft" "X-Frame-Options: SAMEORIGIN"
has "能留的请求头留着" "$draft" "X-Tenant: keep-me"
has "410 留着" "$draft" "return: 410"
has "permanent 跳转变 301" "$draft" "status: 301"
has "proxy_pass 写地址时合成 upstream" "$draft" "up-10-0-0-9-8080"
# `least_conn` 从前被降级成 random 并报语义差异,现在 orbweb 自己有最少连接,是等价映射;
# `max_conns` 从 server 行上落到整组那一个键上(两台写得不一样时取最小的,单台声明就直接用)。
has "least_conn 落成等价算法" "$draft" "algorithm: least_conn"
has "server 的 max_conns 落成整组上限" "$draft" "max_conns: 20"
hasnt "least_conn 不再被报成语义差异" "$err" "语义差异: least_conn"

# --- 报告:翻不动的必须点名 ----------------------------------------------------
for want_tag in fastcgi_pass proxy_cache sub_filter if keepalive "空的 location"; do
  has "报告点名 $want_tag" "$err" "$want_tag"
done
hasnt "翻得动的 zone 没被报成未支持" "$err" "未支持: limit_req_zone"
has "报告指回被包含的那个文件" "$err" "conf.d/catchall.conf"
has "翻不动的 location 有 404 占位" "$draft" "path: /php"
has "报告说清 proxy_pass 带路径不改路径" "$err" "不改路径"
has "报告说清 try_files 的口径见 docs/18" "$err" "docs/18"
has "报告说清 allow/deny 的顺序反了" "$err" "最后一条匹配的算"
has "报告说清网关本来就不发 X-Real-IP" "$err" "不发 X-Real-IP"
has "报告说清 Host 不用抄" "$err" "host_rewrite"
has "报告说清变量不展开" "$err" "不会展开"
has "报告说清 444 没有对应档" "$err" "return 444"
has "报告说清 alias 的口径不同" "$err" "alias 与前缀"
has "报告带行号" "$err" "nginx.conf:2"
has "末尾有一句总数" "$err" "未支持"
# 能翻的指令不许混进「未支持」那一批:那会让报告失去意义。
n=$(printf '%s\n' "$err" | grep '未支持:' | grep -cE 'proxy_read_timeout|client_max_body_size|autoindex|max_fails')
want "能翻的没被报成未支持" "$n" "0"

# --- 草稿要能过 orbweb 自己的 check --------------------------------------------
out=$($BIN check -c "$RUN/orbweb.yaml" 2>&1)
want "草稿过 orbweb check" "$?" "0"
has "check 认出了那个 TLS 口" "$out" "l-443-tls"
has "check 认出了合成的 upstream" "$out" "up-10-0-0-9-8080"

# --- --strict 与坏文件 ---------------------------------------------------------
$BIN from-nginx "$RUN/nginx.conf" -o /dev/null --strict >/dev/null 2>&1
want "--strict 在有未支持项时是非 0" "$?" "1"

cat > "$RUN/broken.conf" <<'NGINX'
http {
    server {
        listen 80;
        server_name a.example.com;
NGINX
out=$($BIN from-nginx "$RUN/broken.conf" 2>&1 >/dev/null)
code=$?
want "坏文件是非 0" "$code" "1"
has "坏文件说清是哪一个块没闭合" "$out" "never closed"

out=$($BIN from-nginx "$RUN/nope.conf" 2>&1 >/dev/null)
want "读不到文件是非 0" "$?" "1"
has "读不到文件点名路径" "$out" "nope.conf"

# include 读不到:草稿照出,报告照报。
cat > "$RUN/missing-include.conf" <<NGINX
http {
    include $RUN/conf.d/gone-*.conf;
    include $RUN/conf.d/gone-one.conf;
    server { listen 80; server_name ok.example.com; location / { return 200; } }
}
NGINX
out=$($BIN from-nginx "$RUN/missing-include.conf" -o "$RUN/missing.yaml" 2>&1 >/dev/null)
has "include 读不到会报出来" "$out" "gone-one.conf"
hasnt "通配没匹配上不算问题" "$out" "gone-*"
has "另一半照样出草稿" "$(cat "$RUN/missing.yaml")" "ok.example.com"

# include 成环:必须停手点名,不能把栈吃光(段错误的退出码是 139,栈溢出 abort 是 134)。
cat > "$RUN/loop.conf" <<NGINX
http {
    include $RUN/loop.conf;
    server { listen 80; server_name looped-example; location / { return 200; } }
}
NGINX
out=$($BIN from-nginx "$RUN/loop.conf" -o "$RUN/loop.yaml" 2>&1 >/dev/null); rc=$?
want "include 成环不是崩溃(退出码是个数,不是信号)" "$rc" "0"
has "成环要点名" "$out" "include 环"
has "停手之后草稿照出" "$(cat "$RUN/loop.yaml")" "looped-example"

# 括号不配对到几千层:要报错,不能 abort。
python3 -c 'open("'"$RUN"'/deep.conf","w").write("server { "*4000 + " }"*4000)'
out=$($BIN from-nginx "$RUN/deep.conf" -o "$RUN/deep.yaml" 2>&1 >/dev/null); rc=$?
sig=$([ "$rc" -gt 0 ] && [ "$rc" -lt 128 ] && echo 1 || echo 0)
want "深到几千层是报错不是 abort(rc=$rc)" "$sig" "1"
has "报错说清为什么停" "$out" "嵌套超过"

printf '\n%d checks, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || exit 1
