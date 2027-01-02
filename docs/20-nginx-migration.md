# 从 nginx 迁到 orbweb(`orbweb from-nginx`)

一句话:**读一份 nginx 配置,产出 orbweb 的草稿,并把翻不动的东西逐条点名**。
它是离线的静态检查 —— 不联网、不重放请求、不碰正在跑的服务,所以可以对着生产环境的
`nginx.conf` 直接跑。

```sh
orbweb from-nginx /etc/nginx/nginx.conf -o orbweb.yaml   # 草稿进文件,报告进 stderr
orbweb check -c orbweb.yaml                              # 草稿要能过 orbweb 自己的校验
orbweb from-nginx /etc/nginx/nginx.conf -o orbweb.yaml --strict   # 有未支持项就退出非 0(给脚本用)
```

草稿走 stdout / `--out`,报告走 stderr,两句分得开;`--strict` 让「有东西没翻完」这件事
能在 CI 里挡住合并。

## 为什么重点是报告而不是草稿

一个悄悄丢掉 `auth_basic`、`if ($http_x)`、`proxy_ssl_verify off` 的转换器,产出的草稿**看起来
是完整的**,而它给世界开了一扇门 —— 操作者是从客户那里知道这件事的,不是从警告里。
所以每一条没翻译的指令都会变成一行报告,带上它出自哪个文件的哪一行:

```
/etc/nginx/conf.d/blog.conf:11: 未支持: auth_basic —— location 级的 basic_auth 要 realm 与口令文件成对写在同一条 location 上,草稿只认站点级那一对
/etc/nginx/nginx.conf:29: 语义差异: proxy_pass 带路径 —— `http://api/api-v2/` 末尾的 `/api-v2/` 在 nginx 里会替换掉 location 前缀,orbweb 的 `upstream:` 不改路径
```

两类,缺一不可:

| 类别 | 意思 | 上线前要做的事 |
| --- | --- | --- |
| **未支持** | 草稿里没有对应的东西 | 决定「用哪个 orbweb 档重写」还是「这条不要了」 |
| **语义差异** | 草稿写了,但行为不完全一样 | **逐条读**。这一类才是事故来源 |

报告按「类别 + 指令 + 文件」折叠,同一句出现 200 次只占一行,但**行号全列出来**。

## 映射表

翻得动的部分(左边 nginx,右边草稿里写下的):

| nginx | orbweb | 注意 |
| --- | --- | --- |
| `upstream {}` + `server addr [weight=][max_conns=]` | `upstreams.<名>.servers` | `max_fails`/`fail_timeout` → `passive`;`least_conn` → `algorithm: least_conn`(等价,orbweb 自己实现了最少连接);`max_conns` → `upstreams.<名>.max_conns` —— nginx 写在每台 server 上、orbweb 是整组一个数,**每台不一致时草稿取最小的那个并报语义差异**;`down`/`backup`/`unix:` 不收 |
| `proxy_pass http://名字;` | `locations[].upstream` | 名字找不到 `upstream {}` 时按地址**合成**一个 upstream |
| `proxy_pass https://…` | 合成的 upstream 带 `tls: true` | nginx 默认不校验后端证书,orbweb **默认校验** |
| `listen 80` / `listen 443 ssl http2` | `listen[]` 一个口一条,站点用 id 引用 | 同口两个 server 共用一个 listener;`default_server` → `default_site: true` |
| `server_name`(含 `_`) | `sites[].server_names`;`_`/`*` → `default_site: true` | |
| `location`、`= `、`^~`、`~`、`~*` | `match: prefix / exact / prefix_stop / regex` | `~*` 靠目标正则自带 `(?i)`,且引擎是 Rust regex 不是 PCRE |
| `root` / `alias` / `index` / `autoindex` | 同名 | `alias` 的替换口径不同,前缀不带 `/` 结尾时报**语义差异** |
| `try_files … /index.html` | `fallback` | 口径见 [18-spa-fallback-boundary.md](18-spa-fallback-boundary.md);多级候选只留最后一个 |
| `client_max_body_size` | `max_body_size` | `0`(不限)在 orbweb 里就是不写 |
| `proxy_read/connect/send_timeout` | `read/connect/write_timeout` | server 级那一份只落到会回源的 location |
| `allow` / `deny` | `access` | **顺序语义相反**:nginx 最后一条算,orbweb 第一条算 |
| `auth_basic` + `auth_basic_user_file` | `basic_auth`(站点级) | location 级那一对翻不动,会点名 |
| `limit_req_zone` + `limit_req` | `limits: {rate, burst}` | 计数键只认地址与站点名;认不出来的 zone **不生成限速**(悄悄放宽比不翻更糟) |
| `add_header` / `proxy_set_header` | `response_headers` / `request_headers` | server 级的头落到每条 location;值里的 `$变量` **不展开**,直接点名 |
| `return 404` / `return 301 URL` | `return` / `rewrite: {to, status}` | `444` 没有对应档 |
| `rewrite … permanent\|redirect\|last` | `rewrite: {to, status}` / 内部重写 | 带捕获组的翻不动,点名 |
| `error_page 404 /404.html` | `error_page: [{statuses, file}]` | 只换网关自己落笔的答话;`=200` 那种改码不做 |
| `ssl_certificate` / `ssl_certificate_key` | `listen[].tls` | 写在 http 级的证书翻不动,会点名 |
| `access_log off` | `sites[].access_log: false` | 文件与格式在 `server.access_log` 统一配 |
| `include`(纯路径或 `*.conf` 通配) | 跟进并就地拼接 | 写死的文件名读不到 → 报;通配没匹配上 → 不报(nginx 也当正常);**成环或超过 24 层 → 停手并点名**(nginx 自己不设这个上限,自引用的 `include` 会把它的解析器递归到崩;一个出报告的工具不该有那种死法) |

## 永远翻不动的东西

这些不是遗漏,是 orbweb 没有那一档,报告里每一条都带着「那用什么」:

- **`if (...)` 块**。nginx 的 `if` 是它自己最出名的一处坑;orbweb 没有条件块。按路径分流写多条
  `location`,按头/cookie 分流写 `locations[].split.rules`。
- **`fastcgi_pass` / `uwsgi_pass` / `scgi_pass` / `memcached_pass`**。orbweb 只转 HTTP,PHP-FPM 这类
  协议要前面有一层自己的 HTTP 适配。`grpc_pass` 也不进草稿(上游 HTTP/2 已支持,但 gRPC 的
  端到端兼容还没验收,见 [15-http-gateway-roadmap.md](15-http-gateway-roadmap.md))。
- **`proxy_cache*` / `sub_filter`**。响应缓存是 `locations[].cache`,键与 TTL 的写法完全不同,要重写;
  改写响应正文没有对应的档(那要在请求路径上缓冲并重写,orbweb 不缓冲)。
- **Lua 那一片**(`*_by_lua_block`、`lua_shared_dict`)。这段逻辑要搬到后端或 `auth_request` 服务里。
- **变量**。`$request_id`、`$remote_addr`、`$http_*` 这些在 orbweb 里不展开 —— 它只在 `rewrite` 目标里
  展开 `$host $scheme $uri $path $query $request_uri` 六个。所以 `add_header X-A $request_id` 与
  `proxy_set_header X-B $remote_addr` 会被点名而不是原样抄过去:抄过去的 `$…` 会当成字面量发出去。
- **nginx 本来就在做的那几个头**。`Host $host`、`X-Real-IP`、`X-Forwarded-For/Proto/Host` 报的是
  「不用抄」:orbweb 的 `proxy_headers`(默认开)发 `X-Forwarded-*`,`Host` 原样保留,要真实客户端
  地址是 `server.real_ip_from`。照抄反而会把这些默认行为覆盖成静态值。
- **`stream {}`**(四层)、`map`/`geo`/`split_clients`、`types {}`、`limit_conn*`、`secure_link`、
  WebDAV、`mp4`/`image_filter`、`geoip_*`、以及 `worker_*`/`sendfile`/`ssl_ciphers` 这类进程与 TLS 调优。

## 草稿仍然要人过一遍的地方

- **路径**。证书、`root`/`alias`、口令文件、`error_page` 的正文都按 nginx 原样抄;orbweb 的相对路径
  按**配置文件所在目录**解析,搬机器时这些文件要一起搬。
- **空的 location**。里面全是翻不动的指令时(`fastcgi_pass` 那种),草稿给它一条 `return: 404` 占位
  —— 否则草稿过不了 `orbweb check`。这条占位会点名,别把它当成原配置的意思。
- **健康检查与熔断**。nginx 靠 `max_fails` 被动标记;主动探针(`upstreams.*.health_check`)和
  熔断(`upstreams.*.circuit`)草稿不写,`check` 会警告「没有主动健康检查」。
- **TLS 参数**。协议版本、曲线、OCSP stapling 的档名与默认值都不同(见 [08-tls-acme.md](08-tls-acme.md))。

## 验收口径(2027-01-02 落地时定的两条)

1. **未支持的指令、变量、语义差异必须点名,不能悄悄忽略。** 落到测试上是两条:
   `nginx::tests::what_it_cannot_translate_is_named_with_its_line`(单测)与
   `tmp/nginx_check.sh` 里那一整段「报告点名 …」(端到端,含被 `include` 进来的文件)。
   另一条同等要紧:**翻得动的不许混进「未支持」**,否则报告失去意义 —— 夹具里有一条断言在守。
2. **不默认重放可能有副作用的请求。** 整个模块只读文件:没有网络、没有客户端、没有对后端的
   一个字节。`from-nginx` 与 `run`/`check` 一样不联网(预检不查 DNS 是同一条理由)。

另外夹具断言了「草稿真的过 `orbweb check`」:一份过不了自己校验的草稿,「出草稿」这件事就没有意义。

## 代码位置

`src/nginx.rs`(解析 + 映射 + 报告,单测在里面)、`src/main.rs::cmd_from_nginx`(读文件、写草稿、
打报告、定退出码)。
