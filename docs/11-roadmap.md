# 里程碑与未完成项

本文范围:各里程碑的状态与退出标准、还没做的事、明确不做的事、已知限制。状态与 [TODO.md](../TODO.md) 的里程碑表逐项一致,不要在本文里另立一套状态。

## 里程碑

| 里程碑 | 内容 | 退出标准 | 状态 |
| --- | --- | --- | --- |
| M1 | 静态配置多站点反向代理 | 多站点 + TLS + LB + 健康检查,配置错误可 `check` 出来 | **已完成**,清单与验证记录就在本文 M1 那一节 |
| M2 | nginx 基础功能补齐 | nginx 常用指令集覆盖、热加载与零停机升级 | 热加载已打流验证;Linux 平滑交接已恢复,并在两端加上 `SO_PEERCRED` 对端账号校验(见 [WORKLOG.md](../WORKLOG.md) 6.100);交接期间的打流仍是历史数据 |
| M3 | 动态配置 + Admin API | 不 reload 改站点/后端并生效,坏配置不至于让进程起不来 | **已完成**:站点级改动、乐观锁(含「磁盘上有一次没应用的编辑」那道闸)、审计、上一次能用的配置与坏文件回退、后端摘除/恢复、按 URL/前缀 purge 已过 `tmp/m3_check.sh`(M3 收尾时 238 项,现在 357 项)与 `tmp/cache_check.sh`(那时 77 项,现在 178 项);新增 upstream 仍是结构性变更,需换新进程,见 [07-admin-api.md](07-admin-api.md) |
| M4 | ACME 证书自动签发与续期 | pebble 全链路通过,真实域名签发 + 自动续期 | **pebble 全链路已过**(`tmp/acme_check.sh` 66 项:首次签发要人点一下、两个实例共用一个状态目录、续期自动、CA 挂掉后从磁盘恢复、整单作废时点名那个名字);**真实域名签发也已过**两次(生产 Let's Encrypt:一次 HTTP-01 穿过 Cloudflare,下单到装好 8 秒;一次 `backrun.cn` 直连,15 秒);自动续期只能等窗口打开(预置进来的那张到期前 30 天;orbweb 自己签的那张 2027-02-22 进窗口),见 WORKLOG.md 6.3 与 [08-tls-acme.md](08-tls-acme.md) |
| M5 | Web UI + 可观测性 | 浏览器完成建站 → 签发 → 看指标全流程 | **已完成**:页面挂在 admin 口的 `/ui/`(内嵌),浏览器走通「输密码登录换会话 cookie → 新建站点 → 校验 → 写回 → 立刻生效 → 登出」;`/metrics`、`/healthz`、`/readyz`、运行期日志级别已过 `tmp/metrics_check.sh`(55 项);日志实时流(SSE)与指标图也已在页面上(数据只有 `/metrics` 那份文本,曲线是页面差分的,不存时间序列),见 [09-web-ui.md](09-web-ui.md)、[10-metrics.md](10-metrics.md) |

M3 是 M4/M5 的前置:M4 的 `/certs`、M5 的整个页面都挂在 Admin API 上。M4 与 M5 之间没有硬依赖,但 SNI 逐连接选证是证书页能看到东西的前提,所以顺序上 M4 先。

## 已交付清单(按里程碑)

从 [TODO.md](../TODO.md) 挪过来的:那份文件只留进度勾选、待决策与未收口,已完成的能力清单归这里。**行为口径一律以 [04-features.md](04-features.md)、[03-config-reference.md](03-config-reference.md) 为准**,下面每行只说「交付了什么、验到哪一步、细节在哪」。

### M1 静态配置多站点反向代理

- `check` 一次性列出全部配置错误并退 1;路由优先级(exact → wildcard → regex → 兜底)、`prefix_stop` 压过 regex、最长前缀、通配域名、`return` 本地响应、维护模式 `return: 503`。
- 负载均衡:加权轮询与 `ip_hash`;主动健康检查(`tcp`/`http`,带 `path`/`host`/`interval`/`fall`/`rise`/`port`/`tls`+`sni`)与被动摘除(连续 `fall` 次连接失败摘除 `fail_timeout`,收到响应即恢复)。
- 超时 `connect`/`read`/`write` 每 upstream 可配,默认流式转发不缓冲整包;头处理 `X-Forwarded-For` 追加(保留既有链)、`X-Forwarded-Proto/Host`、`host_rewrite`、请求与响应头的增删改,hop-by-hop 清理由 pingora 负责。
- WebSocket / HTTP Upgrade 透传(101 切换 + 双向往返);访问日志按站点开关,结构化单行。
- 第 1 轮代码审查(两个 reviewer 并行审 `proxy.rs`/`pool.rs`/`config.rs`/`router.rs`/`main.rs`)21 项发现全部落地,逐条「发现 / 修法 / 复验」在 `git log -p -- TODO.md`。

### M2 nginx 基础功能

`max_body_size`、访问日志(text/JSON + 慢请求阈值 + 按站点分文件 + 定时 flush)、`rewrite`(内部重写与外部跳转、10 跳上限)、静态文件服务(`root`/`alias`/`index`/`autoindex`/条件请求/`Range`/目录补斜杠)、站点级 `redirect_https`、SPA 的 `fallback`、限速(令牌桶 + 并发槽)、访问控制(CIDR + Basic Auth)、`real_ip_from`、响应压缩(`gzip`/`brotli`/`zstd`,含静态替身与 brotli 收尾补块那个 vendor 级修复)、`Server: orbweb`、响应缓存(准入/新鲜度/stale 两窗口/变体键/purge/LRU/磁盘后端)、`least_conn`、location 级门禁与超时、`min_send_rate`、`proxy_next_upstream`、热加载、零停机二进制升级、systemd unit 与 Dockerfile。语义与边界见 [04-features.md](04-features.md),字段见 [03-config-reference.md](03-config-reference.md)。

- 集成期修 27 项、第 2 轮缓存审查(`58caf4e`,逐条对照 pingora 0.9.1 源码)再修 6 项;典型的几条留在「已知限制」与 WORKLOG,逐条表在 `git log -p -- TODO.md`。
- 曾经的坑值得记一句:brotli 的流以前是断的 —— pingora 的压缩器收尾只 `flush` 不 `finish`,最后一块没标 `ISLAST`,curl 类宽容解码器看不出、严格解码器报 `unexpected end of file`;orbweb 这一层在最后一块补 `0x03`,gzip 与 zstd 自己写页脚所以只有这一档要补(三条各有一个用严格解码器的单测)。

### M3 动态配置与 Admin API

配置分层与内存快照、后端池运行时换集合(`BackendSet` + `Pools::apply`/`refresh`)、路由表原子替换、配置 watcher(Linux 上 inotify 盯住配置目录,周期只兜底)、Admin API(`GET/PUT /config` + `ETag`/`If-Match`、`POST /check`、`POST /reload`、`GET /status`、条目级 `GET/PUT /sites/{name}`、`PUT /upstreams/{name}/servers`、`POST /cache/purge`、`GET /certs`、日志与级别、`unix:` 管理口与 `allow` 白名单)、变更审计、上一次能用的配置与坏文件回退。见 [07-admin-api.md](07-admin-api.md)。

### M4 ACME

`instant-acme 0.8.6` 只做 RFC 8555 与 JWS;账户持久化与复用、`auto_tls`、首次签发由人下单(`POST /certs/issue`)、challenge 先于站点规则、证书仓库(0600,tmp+rename)、热替换、续期循环与退避、多 SAN 单证、**HTTP-01 / TLS-ALPN-01 / DNS-01(通配符)**、预置已有证书、多实例共用一个状态目录(`flock` + 先读磁盘)、失败不动旧证、整单作废时点名那个名字。OCSP stapling 决定不做(LE 已关停 OCSP)。见 [08-tls-acme.md](08-tls-acme.md)。

### M5 Web UI 与可观测性

内嵌单页 UI(`/ui/`,React + antd + vite,`include_dir`)、站点列表与编辑器(保存只动那一个条目占的那几行)、后端实时视图、证书页、日志实时流(`GET /logs` 与 SSE 的 `/logs/stream`,读进程内环形缓冲)、四张指标图(数据只有 `/metrics` 一份文本,曲线由页面差分,不存时间序列)、口令登录 + 会话 cookie + CSRF + 登录限速、「自己代理自己」把 UI 挂到自己的证书后面(并补上 `server.admin.real_ip_from`)。见 [09-web-ui.md](09-web-ui.md)、[10-metrics.md](10-metrics.md)。

### 可观测性与运维的几处口径

- `auth_request:` 的三种裁决分开数:`allow` / `deny` / `unreachable`。**只有 `unreachable` 该直接告警** —— `deny` 涨是门在干活,`unreachable` 涨是鉴权服务联系不上而每个访客都拿到 502;耗时直方图是给「还没坏但在变慢」准备的,见 [10-metrics.md](10-metrics.md) 与 [WORKLOG.md](../WORKLOG.md) 6.165。
- 客户端断流那一类 `Fail to proxy (client side)` 降成 `debug`(默认级别下一行都不留),依据是上线实数:每一条都对着**成功的**访问行 —— WORKLOG 6.82、6.84。
- 握手失败日志分成 `before`/`after` the certificate callback,再补 SNI(2026-12-31,WORKLOG 6.138)——「对端在哪个阶段放弃」「它要的是哪个名字」读得出来了。
- 监听口不发 TLS 1.3 会话票:票密钥不跨进程,而这个 openssl 解不开老票时直接判 PSK 扩展非法掐断连接,于是每次换进程访客头一两次重连必失败 —— WORKLOG 6.85、6.86。
- 访问行自带 `host=`、`rid=` 与响应头 `X-Orbweb-Request-Id`,新增 `server.unknown_host_action`(默认 `default_site`),兜底那一发现在说得出「谁要的、哪一发、该不该我们答」—— WORKLOG 6.138。

### AI API 代理(2026-12-31)

`locations[].ai_proxy` 三字段(闸门 / 凭据替换 / 前缀映射)、回源池由 `base_url` 编译、由构造保证非幂等只尝试一次、SSE 提前转发、域名后端每 60 s 重新解析 + 三条指标、页面第四个「回什么」选项。见 [14-ai-api-proxy.md](14-ai-api-proxy.md)。

#### 预算与 token 计量:口径已定,代码未写(2027-01-02)

拍板记在这里,免得下一次从头讨论(选项与证据见 [19-gateway-feature-map.md](19-gateway-feature-map.md) §三):

- **做进程内「软预算」,不落盘、不引外部存储,并且明写它不是账单。** 别人不用内存做配额的理由是
  「重启就清零」—— 那是因为他们把它当账单;账单要能对账追讨才必须权威存储,而权威账在上游供应商
  那张发票上,计费侧本来就得算。orbweb 的构造是「配置即全部状态」,`--upgrade` 传 fd 不传计数。
- **语义与 `limits.rate` 同族**:进程内、重启清零、多实例各自计,超了回 429 + `Retry-After` + 指标;
  文档与响应头都写「本进程自启动以来」。要硬配额去计费侧做。
- **计量要读正文,这是这一条唯一的真成本**:token 数只在响应的 `usage` 里(流式在最后一个 SSE 块),
  而网关在请求路径上不解析正文(与 MCP 那条边界同侧)。所以计量按 location 显式打开
  (`ai_proxy.metering: true`),默认关;数不到就明写「未计量」,不估一个数 —— 估出来的 token 会被当账单看。
- 落盘等到真有人要「重启之后还要拦住」再说;到那一步也用已有的那一格(本地目录里的追加文件),
  不是新依赖。

## 还没做的事

下面左列的编号是 2026-12-31 之前 TODO.md 的节号(现在只作历史对照,那些已完成的内容已归到上面的「已交付清单」),细节在对应设计文档里:

| 节 | 内容 | 状态 | 设计文档 |
| --- | --- | --- | --- |
| 3 | 配置分层与内存快照、后端池运行时增删、路由表原子替换、配置 watcher、Admin API、审计与坏配置回退、乐观锁 | 已完成:后端集合运行时换(`PUT /upstreams/{name}/servers`)、watcher 被文件系统叫醒(Linux 上 inotify 盯住配置目录,周期只兜底;非 Linux 仍是周期扫) | [07-admin-api.md](07-admin-api.md) |
| 4 | ACME 选型定案、账户管理、`auto_tls`、challenge 共存、证书仓库、热替换、续期与退避、SAN/通配符、异常兜底、OCSP | 大部分完成:HTTP-01 签发、账户持久化、challenge 先于站点规则、仓库与热替换、续期与退避、多 SAN 单证、失败兜底、`/certs` 诊断已落地;TLS-ALPN-01 已实现(`challenge: alpn01`)、OCSP stapling 决定不做(LE 已关停 OCSP,签出的证没有 OCSP URL);DNS-01 与通配符已实现(`server.auto_tls.challenge: dns01` + `dns_command` 钩子) | [08-tls-acme.md](08-tls-acme.md) |
| 5 | 单页 UI、站点列表/编辑器、upstream 实时视图、证书页、日志页、指标页、认证、UI 自身证书 | 页面全部落地:概览、站点列表与编辑器、后端实时、证书、配置全文、日志实时流(按 id 续传)、四张指标图;浏览器口令登录也已落地(会话 cookie + CSRF + 登录限速);UI 走 HTTPS 走「自己代理自己」那条路,过口的每一样都有断言,见 [09-web-ui.md](09-web-ui.md) | [09-web-ui.md](09-web-ui.md) |
| 6 | `/metrics`、`/healthz`、`/readyz`、运行时调日志级别、优雅停机核对 | 已完成 | [10-metrics.md](10-metrics.md) |

第 2 节全部落地 —— 响应压缩(`locations[].gzip` / `brotli` / `zstd`,静态那侧按客户端会拿到的编码挑 `.gz` / `.br` / `.zst` 替身)后来推翻了「交给上游」那条选型,见下面「已拍板的选型」里改过的那一行。

## 其他规划

| 节 | 内容 | 状态 | 设计文档 |
| --- | --- | --- | --- |
| 8 | OpenAI 兼容 AI API 代理:简洁配置上游 Base URL、凭据及流式转发 | **已实现**(2026-12-31,七步全落)。`locations[].ai_proxy` 做三件事(闸门 / 凭据替换 / 前缀映射),回源池由 `base_url` 编译、由构造保证只尝试一次与强制验证书,SSE 提前转发;域名后端与每 60 s 的重新解析是第 1 步的产物,现在也有三条指标。端到端 `tmp/ai_check.sh` 34 项断言(macOS 与 Linux 容器各一遍)。没跑:部署机真机。回源默认提议 HTTP/2(ALPN `h2,h1`,谈不成回退 h1)。方案与逐项实测见 [14-ai-api-proxy.md](14-ai-api-proxy.md) | [14-ai-api-proxy.md](14-ai-api-proxy.md) |
| — | 下游 mTLS(客户端证书) | **已实现**(2027-01-01)。`listen[].tls.client_ca` + `client_auth: off\|optional\|required`;身份转成 `X-SSL-Client-DN`/`X-SSL-Client-Verify`,握手结果进访问行 `mtls=`/`mdn=`。端到端 `tmp/mtls_check.sh` 26 项断言(macOS,客户端用系统 `curl`,即 LibreSSL 栈),Linux 容器复跑同样 26 过 / 0 红(2027-01-02;容器里的 curl 是 OpenSSL 栈,所以那一遍量不到 LibreSSL 的签名表上限),部署机(x86_64,curl 也是 OpenSSL 栈)复跑同样 26 过 / 0 红(2027-01-02) | [04-features.md](04-features.md)「客户端证书(mTLS)」 |
| — | 外部鉴权(forward-auth) | **已实现**(2027-01-01)。location 级 `auth_request`:每个请求先发一次外部 `GET`,2xx 放行、非 2xx 把鉴权服务的状态/头/体原样透传、连不上与超时一律 502(fail closed);`pass_headers` 把鉴权服务的答话变成后端请求头,结果进访问行 `auth=`。端到端 `tmp/auth_check.sh` 62 项断言(macOS),Linux 容器与部署机(x86_64)复跑同样 62 过 / 0 红(2027-01-02) | [04-features.md](04-features.md)「外部鉴权」 |
| — | HTTP 网关的迁移、可观测性、流量治理与多实例方向 | 建议方向,未列入现有里程碑 | [15-http-gateway-roadmap.md](15-http-gateway-roadmap.md) |

## 验证方案

历史基准数字保留作记录:旧夹具曾校验 `/bench.html` 却压测 `/` 或 `/bench.html/`,专用反代剖析也曾未对齐上游复用和每口线程数。修正之前的文件与反代性能结论不能视为相同成功响应的对比,需用修正后的夹具重测。

| 层 | 要验什么 | 现状 |
| --- | --- | --- |
| 单元 | location 优先级、`server_name` 匹配、CIDR 判定、`real_ip_from` 的 XFF 链判定、配置解析与默认值、限速令牌桶、`acmeIdentifier` 扩展的 DER、并发下的读-改-写(「这张证是我们签的」名单与两张验证答题表)、交接口对端身份与快照代际回收 | **已过**:`cargo test --offline --locked` **443 passed / 0 failed**(2026-12-31 本机 macOS);Linux 容器 release 复跑 **447 passed / 0 failed**(`cargo test --locked --release --bin orbweb -- --test-threads=1`,11.13 s,2026-12-31)。多出的四项按名字对齐过,全是只有 Linux 跑得动的:`fswatch` 的两条(内核拒绝的目录不算已监视、目录里写一下会叫醒等待者)、`reload` 的哑对端不占住交接口、`staticfile` 的非 UTF-8 文件名 autoindex 链接(见 [WORKLOG.md](../WORKLOG.md) 6.138 与 6.144)。客户端证书落地之后 macOS 复跑 **452 passed / 0 failed**(2027-01-01,新增的是 `tls` 的 subject 打印一组),Linux 未复跑 |
| 前端 | diff 计算、新建站点的 YAML 骨架、主题与查询状态、日志流的帧解析与续传 | **已过**:`cd web && pnpm test` **245 passed(19 个文件)**(2026-12-30,见 [09-web-ui.md](09-web-ui.md)) |
| 集成 | orbweb + 两个 HTTP 后端:LB 分布、健康摘除与恢复、热加载期间请求不失败、`real_ip_from` 决定 `X-Forwarded-For` 算不算数、大文件静态响应、两张站点证书按 SNI 各归各 | **已过**:`tmp/m2_check.sh` **338 项断言,338 过 / 0 红**(2026-12-31)。长期那一条红的「多区间也是,而且每一段都在」是**夹具自己的**:BSD grep 的 BRE 里 `^X$\|^Z$` 只有最后一支生效(`printf 'X\nZ\n' | /usr/bin/grep -c '^X$\|^Z$'` 得 1),响应一直是逐字节正确的 —— 改成 `grep -cE '^X$|^Z$'` 之后全绿,并且补了两条更硬的断言(信封逐字节比对、`Content-Length` 与实发字节一致)。过程见 [WORKLOG.md](../WORKLOG.md) 6.146 |
| 集成 | WebSocket:101 之后字节还能来回、日志在隧道结束时写一条、`limits.concurrent` 什么时候放手 | **已过**:`tmp/ws_check.sh` 45 项断言(裸 socket 自己写帧的编解码)。原先这条记在上一行下面,实际 0 断言 |
| 集成 | 客户端证书:三档语义各一条、验不过的证书必须死在握手且**不留访问行**、伪造的 `X-SSL-Client-DN` 被换成网关那一份(后端只收到一份)、h2 上每条流读到的都是连接那一份、连打两条连接都还在问 | **已过**:`tmp/mtls_check.sh` **26 项断言,26 过 / 0 红**(2027-01-01,macOS),Linux 容器复跑同样 **26 过 / 0 红**(2027-01-02)。夹具刻意用系统 `curl`(TLS 栈是 LibreSSL):默认签名算法表 33 项撞它的 32 项上限,这一组断言在修好之前是红的,过程见 [WORKLOG.md](../WORKLOG.md) 6.162;容器与部署机(x86_64,Ubuntu 24.04)的 curl 都是 OpenSSL 栈,所以那两遍量不到这一条;部署机上复跑同样 **26 过 / 0 红**(2027-01-02) |
| 集成 | 外部鉴权:放行到后端、`pass_headers` 到达后端而客户端伪造的那一份被删、非 2xx 的状态/头/体原样出去、302 照透传、巨大的拒绝截到 64 KiB、POST 的体不转给鉴权服务、超时必拒且不等满、**缓存过的答话绕不过这道门**、鉴权服务挂掉必 502、h2 上照做 | **已过**:`tmp/auth_check.sh` **62 项断言,62 过 / 0 红**(2027-01-01,macOS)。另有单测钉住 URL 口径与子请求的形状(h2 客户端的请求行版本必须是 1.1,否则鉴权服务收到一个它解析不了的请求行)。Linux 容器(rust:1-bookworm,aarch64)与部署机(Ubuntu 24.04,x86_64)复跑同样 **62 过 / 0 红**(2027-01-02) |
| 集成 | 控制 API 与页面(登录、乐观锁、启停、文件视图)、日志实时流、四张指标图、响应缓存、配置 watcher | **已过**:`tmp/m3_check.sh` 357 项(含页面挂在自己的 TLS 站点后面的一段)、`tmp/logs_check.sh` 105 项、`tmp/metrics_check.sh` 61 项、`tmp/cache_check.sh` 178 项、`tmp/watch_check.sh` 32 项(Linux 与 macOS 各 32 项,断言的是各自平台该发生的事) |
| 协议侧 | 裸 h1/h2 客户端对着可控源站打:请求行与头的形状(超长 Host 截到 253 且仍是一个物理行、空格写成 `\x20`)、431/404/408 的状态与访问行字段、`rid=`/`host=`、边缘作答才带 `X-Orbweb-Request-Id`、`unknown_host_action` 三档 | **已过**:`clientsim/harness.sh` **151 passed / 0 failed**(2026-12-31,`fallback_scope` 与访问行 `hostmatch=` 落地之后全量复跑;27 号用例是 `unknown_host_action` 三档,含 `hostmatch=name|catchall|-` 三条);同一份 release 产物在 Linux 容器里复跑(`BIN=/target-linux/release/orbweb`)**151 passed / 0 failed**(2026-12-31,见 [WORKLOG.md](../WORKLOG.md) 6.144) |
| ACME | 本地 pebble CA 跑通「申请 → 验证 → 安装 → 续期 → 热替换」,三种验证方式各一条:HTTP-01、TLS-ALPN-01(站点只挂 TLS 口)、DNS-01(通配名 + hook) | **已过**:`tmp/acme_check.sh` 66 项(含两个实例共用一个状态目录:锁挡住第二单、邻居签好的直接拿来用) + `tmp/dns01_check.sh` 32 项全绿(pebble 配 8080 验证端口、443 验证端口、120 秒证书);作废的 order 点名那个名字、以及 TLS-ALPN-01 的真签发另在生产 LE 上验过,见 [08-tls-acme.md](08-tls-acme.md) |
| 基准 | `wrk`/`hey` 与 nginx 同机对比:吞吐不低于 nginx、P99 更低、内存显著更小 | **测了十轮(八轮容器 + 两轮部署机,第十轮在真 x86 机上),三条没有一条完整达成,但后两条在真机上各达成一半**(Linux 容器,arm64,10 核,`ab -n 20000 -c 50` 取三轮中位;百分位第四轮及以前用 `wrk -t4 -c 50 -d 5s`,第五轮起改用 `hey -z 3s -c 50`(它的表是亚毫秒的,`ab` 那一张整毫秒),数字见 [WORKLOG.md](../WORKLOG.md) 的 6.2)。静态:新建连接 44.2k 对 nginx 41.1k(反超),keepalive 97.8k 对 170–185k —— 第四轮把这一格从 66.9k 提到 97.8k(路径解析与响应头排版各缓存 1 秒),差距从 2.5 倍收窄到 1.8 倍。反代:第二轮的「低 12–25%」查到根因是分配器(on-cpu 早就齐平),换 mimalloc 后 2 worker keepalive 54.7k 对 56.7k、新建连接 40.9k 对 48.5k;同机加到 4 worker 则新建连接 46.1k 对 37.6k(反超)、keepalive 79.3k 对 106.3k。**P99 更低在容器里没达成**(1.66ms 对 1.26ms);**内存显著更小没达成**(启动 31.6 MiB 对 13.4 MiB,其中 9.6 MiB 是二进制 text、10 MiB 线程栈、10 MiB mimalloc 缓存),但 nginx 每加一个 worker 是一个进程,8 worker 时两边都是 ~51 MiB。**反代两格的口径在 6.16 更正过**:nginx 侧当时没写 `upstream {}` + `keepalive`,而 nginx 不写就每请求重连上游(pingora 默认复用),所以「54.7k 对 56.7k」「79.3k 对 106.3k」量的是 orbweb 复用对 nginx 重连;补上复用之后同一格是 nginx 140.8k 对 orbweb 48.8k(−65%),上游复用是 nginx 的 `keepalive` 指令给的,不算我们省下来的钱。第五轮(6.2)在夹具里加了 `server.file_cache` 那一格:同一份 4 KiB 热文件,静态 keepalive 95 092 → 122 088(+28%),P50 0.6 → 0.5 ms、P95 1.0 → 0.8 ms —— 这一格是 orbweb 对自己,对 nginx(0.2 / 0.5 / 0.8 ms)仍没追上;第六轮(6.2)是回归核对加 `server.cache.dir` 那一格:HEAD 的 18 格与第五轮同量级、方向全为正(B1-B4 没有引入回退,被 B4 动过的 `cache` keepalive 48 144 → 51 616),文件后端与内存后端同轮 52 110 对 49 877 RPS,差值落在这一格 ±8% 的轮间散布里 —— 开不开 `cache.dir` 在吞吐上看不出来。第七轮(6.2)第一次上**部署机真机**(部署机:4 核 Xeon E5-2697 v4、`Linux 6.8.0-138`、nginx 1.24.0 (Ubuntu)、`BIN` 就是线上那个 `/usr/local/bin/orbweb`、线上真流量在场):容器里反超的那几格翻成落后 —— 静态 keepalive 15 386 对 nginx 37 764(**−59%**)、静态新建 −17%、带日志 keepalive −33%、反代 keepalive −45%;缓存两格仍赢(5 938 对 1 247 = 4.76×,nginx 那两行 P50 0.6 ms 而 P99 5 016 ms,`proxy_cache_lock` 的双峰);`cache.dir` 与内存后端同一格 −31%(容器里 −4.3%,量不出来是因为容器那台机器页缓存全热);hey 的 P99 静态 keepalive 16.8 对 21.7、反代 keepalive 32.6 对 37.1 是 orbweb 低,带日志两格与反代新建是 nginx 低;内存 nginx 17.8-19.4 MiB 对 orbweb 29.0-54.3 MiB。**结论按机器分开说:容器那七轮只证明「没有回退」,「不低于 nginx」这条在 4 核真机上没达成**。第七轮容器(6.55)修的不是代码是夹具:`server.threads` 改成「所有 listener 的总数」之后,主夹具那三个口掉到 1/1/1,静态 keepalive 会读成 50 097(**−47%**),看着像大回归;修成每口 2 个(一格只打一个口,nginx 那 2 个 worker 也是服务被打的那个口,按口对齐才是同一件事)之后重跑,除 `file_cache` 两格 −5.4% / −7.0%(在 6.7 量过的自身散布 ±5.6% 之内,待复测)外与第五轮齐平 —— **读这张表的数字之前,先确认两边的线程是按口给的**。第九轮(异步日志写线程改造后复测,同容器同夹具):六格与上一轮齐平,`logged` 格先回退 23% 再修回——根因是写线程的睡醒 futex 唤醒摊到每行,排空后加 200 µs 自旋窗口解决,最终 keepalive 82.4k(改造前同日基线 78.8k,nginx 193.6k)、新建连接 44.1k(nginx 41.8k),过程与教训在 WORKLOG 6.68。**第十轮换真机**(x86 真机:x86_64 AMD Ryzen 7 5800X 8C/16T、Ubuntu 24.04.5、nginx 1.24.0、`THREADS=8` 按口对齐、`ab -n 20000 -c 50` 三轮中位):新建连接六格贴平 nginx(−4.2% ~ −7.4%,两边都被同一把 ~26k RPS 的建连天花板压着),keepalive 四格仍是 nginx 的 57%~73%(静态 120.0k 对 168.0k、logged 119.9k 对 164.0k、cache 119.2k 对 163.5k、反代 93.0k 对 161.8k);**内存显著更小这一条在真机上达成**(每格 43~104 MiB 对 nginx 8 worker 的 121~124 MiB,单进程对 9 个进程);**P99 更低达成 5/6 格**(只有反代 keepalive 那格 1.4 ms 对 0.8 ms)。数字与口径在 WORKLOG 6.69。**第十一轮(同一台 x86 真机加压 + h2)**:`ab -n 200000 -c 200` 与 `h2load -n 200000 -c 200 -t 8` 各三轮中位 —— keepalive 四格的比例不随并发变(−27.3% ~ −41.5%),但**反代新建连接从 −7.4% 掉到 −36.8%**(15 693 对 24 828,C=50 时两边都被 ~26k 的建连天花板压着,并发抬开之后 `accept→task` 交接才露出来);h2 由 `h2load` 打(ab 与 hey 都是 h1 生成器),四个 TLS 口打流前断言 ALPN 真协商到 h2,**静态 h2 是对 nginx 最差的一格 −40.7%**,而同一格里 nginx 相对自己的 h1 只掉 5.3%、orbweb 掉 22.6%。数字与口径在 WORKLOG 6.70 |
| vendor 层 | 两处改动落在 pingora 里,只能在 vendor 包里跑:`pingora-core` 的 h2c 预置 peek(5 条,含「没有期限就一直等」那条),`pingora-proxy` 的停机沉降(60 条,含 `the_second_request_on_a_connection_is_not_a_first_request` —— 走真实 duplex 流,判定不再靠手传的 bool) | **已过**(2027-01-01,macOS):core **7 passed / 0 failed**(`apps::` 那一组),proxy **60 passed / 0 failed**。跑法与「为什么不能从工作区跑」见 WORKLOG 6.157 —— proxy 那一格要带 `--config 'patch.crates-io.pingora-core.path="…/vendor/pingora-core"'`,不然它编译的是 crates.io 那份没有本地补丁的 core |
| 基准 | 静态选路在慢盘上的 A/B:同一份夹具、注入延迟 0 / 200 µs / 2 ms 每 op,三臂(自适应 / 一律进池 / 一律就地做) | **已跑**(2027-01-01,`tmp/static_slow_ab.sh` + `tmp/io_delay_shim.c`,Linux 容器 10 核、8 线程、`ab -n 20000 -c 50 -k`):自适应在两档慢速上都落在池那一臂(22 603 对 22 825、7 171 对 7 190,差 <1%),就地做掉到 1/3.2 与 1/7.1(7 085、1 012,p99 91 ms)。数字与结论在 `src/proxy.rs::route_static_io` 的表与 WORKLOG 6.158 |
| 升级 | fd 继承期间持续打流,断言 0 连接错误 | 历史 Linux 测试曾通过 55 项、连跑三遍并在部署机验证,打流那一半仍是历史数据。对端身份这一半本轮有真进程断言,`deploy/ci_e2e.py` 里两段:①把交接口故意开成 0666、换个 uid 每 5 ms 敲一次门,交接照常完成、两个业务口不断流;②先 `SIGSTOP` 前手再启动后继(前手送不出 SIGQUIT),此时接收端能 accept 到的只有夹具自己造的邻居连接,于是「拒绝行必须出现」是确定的,而它最终等满预算退非零而不是挂住。非 root 环境两支都改测同账号哑对端(不该被拒、也不该占住交接)。见 [WORKLOG.md](../WORKLOG.md) 6.100 与 6.101 |

## 明确不做的
| 项 | 理由 |
| --- | --- |
| 整包缓冲式的响应压缩 | 当年据此把压缩排除,理由只在「整包缓冲」这一种做法:实际实现是逐 chunk 压,流式转发不受影响,于是 gzip/brotli/zstd 都进了配置(见 [04-features.md](04-features.md) 的响应压缩)。仍然不做的是「压完再决定能不能流」的那种整包形态 |
| nginx 模块 API / Lua | 不在请求路径上跑解释器。需要动态决策时走 Admin API 或配置字段 |
| 邮件代理、TCP/UDP 流代理 | pingora 的强项是 HTTP,流代理是另一类工具 |
| HTTP/3 (QUIC) | 已定预留,首版只做 HTTP/1.1 + HTTP/2 + WebSocket |
| TOML 配置 | 已定 YAML,延续既有习惯,注释友好 |
| WebSocket over HTTP/2(RFC 8441 extended CONNECT) | h2 连接上 `Connection`/`Upgrade` 是连接专用头,不能发,h2 上的 `Upgrade: websocket` 就是普通 GET。浏览器的 `wss://` 在 ALPN 里给 `http/1.1`,orbweb 的 ALPN 是 `h2, http/1.1`,所以 wss 落在 HTTP/1.1 上正常(`tmp/ws_check.sh` 两条都断言了);真要在 h2 上跑 WebSocket 得实现 extended CONNECT |

## 已知限制

不是待办,是当前的真实边界;绕过方式写明。

| 限制 | 说明与绕过 |
| --- | --- |
| 交接只证明「同账号或 root」 | 两端都读 `SO_PEERCRED`,跨账号(且都不是 root)的连接被拒;但它区分不了同账号下的两个进程,而能连上交接口的账号本来也读得到配置文件里的口令与私钥。绕过:socket 与锁放在仅服务账号可访问的目录,`check` 与启动会对任何账号可写的父目录警告。非 Linux 不支持 fd 继承,现行禁用版首次迁移须正常重启一次,其他版本兼容性待集成方确认 |
| 站点自己的证书不自动续 | `sites[].tls` 指的文件由别人签、也由别人续:orbweb 只在启动与 reload 时读它,到期了不会替你换。要自动续就走 `auto_tls: true`(通配符用 DNS-01),或者把证拷进 `server.auto_tls.dir/certs/<名字>/`,见 [08-tls-acme.md](08-tls-acme.md) |
| 配置目录必须对服务用户可写 | 热加载校验要在入口文件旁边写 probe,Admin API 要写回文件;systemd 下 `ReadWritePaths` 少了这个目录就是每一次 reload 都被拒(退出码仍是 0),见 [05-operations.md](05-operations.md) |
| `try_files` 只有 SPA 那一格 | `fallback: /index.html`,或一条链 `fallback: [/en/index.html, /index.html]`:文件没落上就按顺序试候选,顺序 `index` → `autoindex` → `fallback`。缺掉的文件也会拿到外壳(与 nginx 同一条代价,资源想 404 就单独给一条没有 `fallback` 的 location);nginx 的 `$uri/` 与 `=404` 收尾仍没有,见 [04-features.md](04-features.md) |
| scheme 条件只有整站那一格 | 站点级 `redirect_https: true`:明文连接先答 `301 https://$host$request_uri`,TLS 连接照常走 `locations`,一个站点挂两个 listener 就够(以前必须拆成明文/TLS 两套、`server_names` 写两遍、`auto_tls` 只能挂明文那半)。按路径挑跳转现在也有:location 上同名的键只管落进那条 location 的明文请求,见 [04-features.md](04-features.md) |
| 一个名字验证不了,整张 order 作废 | `auto_tls` 站点里放一个没有 A 记录(或还指着旧机器)的名字,同单里其他名字也签不下来,见 [08-tls-acme.md](08-tls-acme.md) |
| 站点挂在 TLS 监听口上,却没有证的 SAN 覆盖它的名字 | 那个名字在 TLS 上根本到不了:握手直接失败(alert 40),**不**拿监听口那张默认证凑数 —— 凑数会把一次干净的失败变成「服务器证明不了它是这个名字」的浏览器报错,害人去查「证书是不是发错了」。启动日志 warn 点名这些名字,`GET /certs` 的 `sni_unmatched` 数着它们;三条出路任选:站点自己 `tls:` 一张、`auto_tls` 让它自己签、或把这个名字印在监听口那张证的 SAN 上。规则与理由见 [08-tls-acme.md](08-tls-acme.md) |
| 结构性变更必须换进程 | 线程数、listener 地址/增删、TLS 材料、upstream 拓扑、`server.cache` 由 `reload.rs::structural_parts` 判定,`reload` 会整次拒绝并点名是哪几项;可正常重启或在 Linux 使用 `--upgrade`,见 [05-operations.md](05-operations.md) 的风险与兼容边界 |
| 静态替身的新旧由运维负责 | `root`/`alias` 的响应旁边有替身(`.gz`/`.br`/`.zst`,按客户端会拿到的编码挑)就直发那份字节,没有就当场压;替身新旧由运维负责(orbweb 不比对明文与它的时间),当场压的那份每次重新压 —— 静态响应不进缓存;替身必须是普通文件,软链接不用(它指向哪儿没被证明过在根里),多段区间碰上替身整个发 200;找哪个名字由「这个客户端会拿到哪一种编码」定,所以只有配了编码的 location 才会为请求去 `lstat` 替身,没配替身的文件因此多一次失败的 `lstat` |
| 缓存整存整取 | 响应收齐后才写入存储,第一个读者承担完整回源;LRU 索引按访问顺序淘汰。body 可落盘(`server.cache.dir`),索引与元数据仍驻内存;并发填充受独立槽位和字节预算限制 |
| `Vary` 要人先声明 | location 用 `cache.vary` 点名的头才进缓存键;源站点名了没声明的头或 `Vary: *` 就不存。`Accept-Encoding` 是唯一的例外:开了 `gzip` 的 location 自动带这一维(见 [04-features.md](04-features.md) 的响应压缩),其余头仍要人声明 |
| purge 范围 | `POST /cache/purge` 支持 URL、前缀、站点或全部;没有按业务内容标签清理或 dry-run,也没有通配路径 |
| 三张响应不带 `Server: orbweb` | 请求头解析不出来(如 `curl https://host:80`)→ pingora 自己写 400;`CONNECT` → pingora 自己写 405(没开 `allow_connect_method_proxying`);两张都在任何钩子之前,带 `Server: Pingora`,而它的 `SERVER_NAME` 是编译期常量。管理口上同样的解析失败由 hyper 兜底,那张一个头都不带 |
| `error_log` 只在 daemon 模式生效 | 前台运行时日志在 stderr,启动时会告警提示 |
| `--test` 是自建预检 | pingora 的 `Opt.test` 在建 socket 之前就 `exit(0)`;orbweb 的 `preflight()` 才测端口占用与证书解析 |
| 静态文件的阻塞与枚举边界 | 安全打开逐段拒绝软链接,目录枚举使用已打开的描述符。解析及首次读取按近期读耗时在「就地做」与 64 槽门禁之间选路(EWMA ≤ 25 µs 就地做,≥ 250 µs 走门禁);大文件后续读取由 Tokio 阻塞池处理,目录列表仍无独立内存上限 |
| gRPC 的明文回源这一路(**已收口 2027-01-01**,6.155) | `tmp/grpc_check.sh` 用真 gRPC 帧验过九项(见 WORKLOG 6.103),现在两条回源路都过:TLS 走 ALPN `h2,h1`,明文走 **h2c 预置知识**(`upstreams.<name>.h2` + `tls: false`,不协商也不回退,`check` 为这一格告警)。剩下的只有下行:明文监听口不收 h2c(pingora 的 `HttpServerOptions.h2c` 没开)。它的前置第一条已做掉(peek 那一跳吃 `downstream_header_timeout`,2027-01-01),剩下的前置在 [04](04-features.md) 的「下行 h2c 为什么不开」 |
| 部分行为只能在 macOS 开发机上单测 | APFS 拒绝非法 UTF-8 文件名(`EILSEQ`),这类用例(如 autoindex 的非 UTF-8 文件名)只能单元验 |
| 页面的会话只活在一个进程里 | 登录屏输密码换会话 cookie(登录限速与 CSRF 都已就位),但会话不写盘:进程重启之后页面会再要一次密码,这是「会话不落盘」的直接后果(密码要么写在配置里,要么是本次进程生成的,`admin-account.txt` 那个凭据文件已经删了),见 [09-web-ui.md](09-web-ui.md) 的认证 |
| 指标图的历史在浏览器里 | `/ui/metrics` 的曲线是页面自己每 5 秒抓一次 `/metrics` 差分出来的(见 [09-web-ui.md](09-web-ui.md)):刷新就重新开始,标签页切走会停采样。orbweb 不存时间序列,长期历史、告警、跨进程的窗口交给 Prometheus 抓同一份文本 |
| 反代新建连接每 worker 不如 nginx | 2 worker 时 40.9k 对 nginx 48.5k(−15%;6.16 给 nginx 补上上游连接复用之后这一格是 38.2k 对 41.6k,−8%),pingora 的 accept→task 交接比 nginx 的每 worker 独立 epoll 贵;但 nginx 加 worker 是倒贴(49.4k → 37.6k → 27.2k,共享 listen socket 惊群),4 worker 起 orbweb 反超。要再快得少 per-connection 的注册与唤醒,见 6.2 第三轮 |
| 静态文件 keepalive 历史基准 | 以下为旧实现测量,不代表当前安全打开路径的性能。 第四轮数出来的每请求 7 次 `readlinkat`(全部 `ENOENT`)+ 3 次 `statx` 已经拿掉(`staticfile::TtlTable`:路径解析与响应头排版各缓存 1 秒,校验符仍来自这一次请求的 `fstat`),这一格从 66.9k 到 97.8k(nginx 这轮 170.0k)。每请求的系统调用现在两边一样多(`recvfrom`/`openat`/`fstat`/`read`/`sendto`×2,`epoll_ctl` 0.005 次、`futex` 0.002 次),多出来的那一次 `sendto` 是 pingora 把 header 与 body 分两次写(h1 没有 nginx `tcp_nopush` 那种合并),要合得改 pingora 的写路径;再往下的差距是 pingora 每请求建 session 与解析的用户态时间,不在 orbweb 这一层 —— 这句现在有数了(`tmp/x_cost.sh`,[WORKLOG.md](../WORKLOG.md) 的 6.15):同一格每请求 CPU 是 23.25 µs 对 nginx 5.90 µs,其中**固定部分 16.15 µs**(一个 3 字节的 `return:` 站点,不碰磁盘、不分配 body、每请求只有 3 次系统调用),4688 字节的响应体 +2.05 µs,文件那一套(open/fstat/read/close)+5.05 µs,每个请求头 243 ns 对 nginx 58 ns。上下文切换 0.01 次/请求(没有跨线程交接),threads 从 2 加到 4 这一格从 81.4k 到 120.4k(+48%,占用 1.89 → 3.55 核)—— 是被每请求 CPU 顶住的,不是一把锁。**其中「文件那一套 `open`/`fstat`/`read`/`close`」的 5.05 µs 现在能整个拿掉**:`server.file_cache` 写了预算,小热文件的整份字节就进 `filecache::FileCache`(同样的 1 秒窗口,默认不开,因为窗口内的就地改写会连校验符一起旧)。同一份 fixture 单站单进程两轮对跑:每请求 CPU 20.50 / 18.00 µs → 15.00 / 14.50 µs,吞吐 100 299 / 106 175 → 136 683 / 136 231(这一格是单站单进程的另一个口径,与上表不同,别对撞;见 [TODO.md](../TODO.md) 的 6.18) |
| 下游传输期限 | 本地 Pingora 补丁约束 TLS 握手、请求头、请求体、写入和空闲连接,包括 HTTP/2 不完整头帧及共享 socket 写入。会话之前那一跳也套上了同一个请求头期限(h2c 预置的 peek,2027-01-01),否则那条闸绕不过去的空窗就在握手与会话之间。仍应配合可信前置代理和连接限额,见 [04-features.md](04-features.md) |
| h2 比 h1 慢,而且比 nginx 的 h2 慢更多 | 同一台 x86 真机、同一个压测器(`h2load` 打 h2,`h2load --h1` 打同一批 TLS 口):静态那一格 nginx 从自己的 h1 213 215 掉到 h2 201 765(−5.3%),orbweb 从 154 550 掉到 119 713(**−22.6%**),于是 h2 静态成了对 nginx 最差的一格(−40.7%)。反代两格的 h2/h1 落差两边接近(−18.8% 对 −16.9%),那两格的差是反代本身的。差距在 h2 帧层与 pingora 的 h2 会话上,orbweb 这一层能调的只有 `h2_options` 里那两格(`max_header_list_size`,以及 2027-01-01 起的 `max_concurrent_streams`,默认仍 100,见下面一行);200 条连接下每条只用得到个位数流,所以 100 与 nginx 128 的上限差在这一轮撞不到 |
| 默认没有任何 per-IP 防御(**已定:保持**) | `limits` 未配 = 不限速也不限并发,与 nginx 的 `limit_req`/`limit_conn` 默认关一致。这不是漏:默认值会误伤合法重客户端,而误伤的表现是 503。上线对外的站点按站点显式配 |
| 头与 h2 的限额:两半各有归属 | **有键的**:h1 的两个闸是 `server.max_request_header_size`(默认 1 MiB)与 `server.max_request_headers`(默认 256),orbweb 传给解析器的是「闸 + headroom」(64 KiB / 64 格),好让超限那一发活到 `request_filter` 的 431 而不是拿 pingora 的裸 400(见 WORKLOG 6.134);h2 那一头 `h2_options` 传的是 `Some(h2)`,里面设了 `max_header_list_size` = 同一个 parse_cap。**有键但默认不动的**:h2 并发流 = `server.h2_max_concurrent_streams`(默认 100,就是 `vendor/pingora-core/src/protocols/http/v2/server.rs:58` 的 `DEFAULT_MAX_CONCURRENT_STREAMS`,不写等于 SETTINGS 一字不改;2027-01-01 加,见 WORKLOG 6.160)。**仍然没键的**:每连接 32 条畸形流的上限(同文件 `:64`,到点结束连接),以及 h2 crate 自己那一头(见 [04](04-features.md) 的限额表)。这一格的意义是**头内存口径**:一条连接能占的头内存 ≈ `max_request_header_size`(+ 解析护栏)× 并发流数 × 约 3.4 倍(实测倍数,WORKLOG 6.159),默认口径下是几百 MiB 级 —— 现在两个乘数都有键了,数还是运维自己定 |
| 交接管理口空窗 | 管理口不继承 fd,新进程需等待旧进程释放后重新绑定;旧版 Unix 管理口的探测结果是历史数据,不代表本次验证 |
| 交接的名字被抢走时这次升级会失败 | 接收口已是 `0600` 且两端验 uid,所以「别人抢先 bind 那个名字」不再能接走监听 fd;后果变成一次被拒的交接(两侧日志点名对端 pid/uid),要人重试。彻底消掉要把名字也放到只有服务账号能建文件的目录里,`check` 已经会警告 |

## 已拍板的选型

出处是 TODO.md 的「待决策」表,改这些要回那里改结论:

| 项 | 结论 |
| --- | --- |
| TLS 后端 | `openssl`(rustls 在 pingora 里仍标 highly experimental) |
| ACME 库 | 先 `instant-acme`,不满足再退 `acme-lib` |
| Admin API 框架 | `axum` |
| 前端形态 | 静态资源内嵌二进制(`include_dir`) |
| 配置格式 | YAML |
| 缓存后端 | 内存(字节预算 + LRU),body 可落盘(`server.cache.dir`,同一份索引、同一套淘汰、同一套 purge),不做 fsync |
| HTTP/3 | 预留 |
| 响应压缩 | 自己做:`locations[].gzip` / `brotli` / `zstd`,压的是要写进缓存的那份字节(推翻首版「交给上游」) |
