# 里程碑与未完成项

本文范围:各里程碑的状态与退出标准、还没做的事、明确不做的事、已知限制。状态与 [TODO.md](../TODO.md) 的里程碑表逐项一致,不要在本文里另立一套状态。

## 里程碑

| 里程碑 | 内容 | 退出标准 | 状态 |
| --- | --- | --- | --- |
| M1 | 静态配置多站点反向代理 | 多站点 + TLS + LB + 健康检查,配置错误可 `check` 出来 | **已完成**,见 TODO.md 1.1 验证记录 |
| M2 | nginx 基础功能补齐 | nginx 常用指令集覆盖,热加载与零停机升级通过打流验证 | **已完成**(压缩按计划不做),见 TODO.md 2.1;热加载已打流验证,零停机升级只在 Linux 可验 |
| M3 | 动态配置 + Admin API | 不 reload 改站点/后端并生效,坏配置不至于让进程起不来 | **已完成**:站点级改动、乐观锁(含「磁盘上有一次没应用的编辑」那道闸)、审计、上一次能用的配置与坏文件回退、后端摘除/恢复、按 URL/前缀 purge 已过 `tmp/m3_check.sh`(238 项)与 `tmp/cache_check.sh`(77 项);新增 upstream 仍是结构性变更,要 `--upgrade`,见 [07-admin-api.md](07-admin-api.md) |
| M4 | ACME 证书自动签发与续期 | pebble 全链路通过,真实域名签发 + 自动续期 | **pebble 全链路已过**(`tmp/acme_check.sh` 40 项:首次签发要人点一下、续期自动、CA 挂掉后从磁盘恢复、整单作废时点名那个名字);**真实域名签发也已过**两次(生产 Let's Encrypt:一次 HTTP-01 穿过 Cloudflare,下单到装好 8 秒;一次 `backrun.cn` 直连,15 秒);自动续期只能等窗口打开(预置进来的那张到期前 30 天;orbweb 自己签的那张 2027-02-22 进窗口),见 WORKLOG.md 6.3 与 [08-tls-acme.md](08-tls-acme.md) |
| M5 | Web UI + 可观测性 | 浏览器完成建站 → 签发 → 看指标全流程 | **已完成**:页面挂在 admin 口的 `/ui/`(内嵌),浏览器走通「输密码登录换会话 cookie → 新建站点 → 校验 → 写回 → 立刻生效 → 登出」;`/metrics`、`/healthz`、`/readyz`、运行期日志级别已过 `tmp/metrics_check.sh`(55 项);日志实时流(SSE)与指标图也已在页面上(数据只有 `/metrics` 那份文本,曲线是页面差分的,不存时间序列),见 [09-web-ui.md](09-web-ui.md)、[10-metrics.md](10-metrics.md) |

M3 是 M4/M5 的前置:M4 的 `/certs`、M5 的整个页面都挂在 Admin API 上。M4 与 M5 之间没有硬依赖,但 SNI 逐连接选证是证书页能看到东西的前提,所以顺序上 M4 先。

## 还没做的事

按 TODO.md 的节号,细节在对应设计文档里:

| 节 | 内容 | 状态 | 设计文档 |
| --- | --- | --- | --- |
| 3 | 配置分层与内存快照、后端池运行时增删、路由表原子替换、配置 watcher、Admin API、审计与坏配置回退、乐观锁 | 已完成:后端集合运行时换(`PUT /upstreams/{name}/servers`)、watcher 被文件系统叫醒(Linux 上 inotify 盯住配置目录,周期只兜底;非 Linux 仍是周期扫) | [07-admin-api.md](07-admin-api.md) |
| 4 | ACME 选型定案、账户管理、`auto_tls`、challenge 共存、证书仓库、热替换、续期与退避、SAN/通配符、异常兜底、OCSP | 大部分完成:HTTP-01 签发、账户持久化、challenge 先于站点规则、仓库与热替换、续期与退避、多 SAN 单证、失败兜底、`/certs` 诊断已落地;TLS-ALPN-01 已实现(`challenge: alpn01`)、OCSP stapling 决定不做(LE 已关停 OCSP,签出的证没有 OCSP URL);DNS-01 与通配符已实现(`server.auto_tls.challenge: dns01` + `dns_command` 钩子) | [08-tls-acme.md](08-tls-acme.md) |
| 5 | 单页 UI、站点列表/编辑器、upstream 实时视图、证书页、日志页、指标页、认证、UI 自身证书 | 页面全部落地:概览、站点列表与编辑器、后端实时、证书、配置全文、日志实时流(按 id 续传)、四张指标图;浏览器口令登录也已落地(会话 cookie + CSRF + 登录限速);UI 走 HTTPS 走「自己代理自己」那条路,过口的每一样都有断言,见 [09-web-ui.md](09-web-ui.md) | [09-web-ui.md](09-web-ui.md) |
| 6 | `/metrics`、`/healthz`、`/readyz`、运行时调日志级别、优雅停机核对 | 已完成 | [10-metrics.md](10-metrics.md) |

第 2 节全部落地 —— 响应压缩(`locations[].gzip` / `brotli` / `zstd`,静态那侧按客户端会拿到的编码挑 `.gz` / `.br` / `.zst` 替身)后来推翻了「交给上游」那条选型,见下面「已拍板的选型」里改过的那一行。

## 验证方案(TODO.md 第 7 节)

| 层 | 要验什么 | 现状 |
| --- | --- | --- |
| 单元 | location 优先级、`server_name` 匹配、CIDR 判定、`real_ip_from` 的 XFF 链判定、配置解析与默认值、限速令牌桶、`acmeIdentifier` 扩展的 DER、并发下的读-改-写(「这张证是我们签的」名单与两张验证答题表) | **已过**:`cargo test` 270 项(Linux 上多一项 `inotify` 唤醒测试,271) |
| 前端 | diff 计算、新建站点的 YAML 骨架、主题与查询状态、日志流的帧解析与续传 | **已过**:`cd web && pnpm test` 214 项(见 [09-web-ui.md](09-web-ui.md)) |
| 集成 | orbweb + 两个 HTTP 后端:LB 分布、健康摘除与恢复、热加载期间请求不失败、`real_ip_from` 决定 `X-Forwarded-For` 算不算数、大文件静态响应、两张站点证书按 SNI 各归各 | **已过**:`tmp/m2_check.sh` 325 项断言 |
| 集成 | WebSocket:101 之后字节还能来回、日志在隧道结束时写一条、`limits.concurrent` 什么时候放手 | **已过**:`tmp/ws_check.sh` 44 项断言(裸 socket 自己写帧的编解码)。原先这条记在上一行下面,实际 0 断言 |
| 集成 | 控制 API 与页面(登录、乐观锁、启停、文件视图)、日志实时流、四张指标图、响应缓存、配置 watcher | **已过**:`tmp/m3_check.sh` 353 项(含页面挂在自己的 TLS 站点后面的一段)、`tmp/logs_check.sh` 39 项、`tmp/metrics_check.sh` 57 项、`tmp/cache_check.sh` 173 项、`tmp/watch_check.sh` 31 项(Linux 与 macOS 各 31 项,断言的是各自平台该发生的事) |
| ACME | 本地 pebble CA 跑通「申请 → 验证 → 安装 → 续期 → 热替换」,三种验证方式各一条:HTTP-01、TLS-ALPN-01(站点只挂 TLS 口)、DNS-01(通配名 + hook) | **已过**:`tmp/acme_check.sh` 66 项(含两个实例共用一个状态目录:锁挡住第二单、邻居签好的直接拿来用) + `tmp/dns01_check.sh` 32 项全绿(pebble 配 8080 验证端口、443 验证端口、120 秒证书);作废的 order 点名那个名字、以及 TLS-ALPN-01 的真签发另在生产 LE 上验过,见 [08-tls-acme.md](08-tls-acme.md) |
| 基准 | `wrk`/`hey` 与 nginx 同机对比:吞吐不低于 nginx、P99 更低、内存显著更小 | **测了八轮(七轮容器 + 一轮部署机),三条没有一条完整达成**(Linux 容器,arm64,10 核,`ab -n 20000 -c 50` 取三轮中位;百分位第四轮及以前用 `wrk -t4 -c 50 -d 5s`,第五轮起改用 `hey -z 3s -c 50`(它的表是亚毫秒的,`ab` 那一张整毫秒),数字见 [WORKLOG.md](../WORKLOG.md) 的 6.2)。静态:新建连接 44.2k 对 nginx 41.1k(反超),keepalive 97.8k 对 170–185k —— 第四轮把这一格从 66.9k 提到 97.8k(路径解析与响应头排版各缓存 1 秒),差距从 2.5 倍收窄到 1.8 倍。反代:第二轮的「低 12–25%」查到根因是分配器(on-cpu 早就齐平),换 mimalloc 后 2 worker keepalive 54.7k 对 56.7k、新建连接 40.9k 对 48.5k;同机加到 4 worker 则新建连接 46.1k 对 37.6k(反超)、keepalive 79.3k 对 106.3k。**P99 更低在容器里没达成**(1.66ms 对 1.26ms);**内存显著更小没达成**(启动 31.6 MiB 对 13.4 MiB,其中 9.6 MiB 是二进制 text、10 MiB 线程栈、10 MiB mimalloc 缓存),但 nginx 每加一个 worker 是一个进程,8 worker 时两边都是 ~51 MiB。**反代两格的口径在 6.16 更正过**:nginx 侧当时没写 `upstream {}` + `keepalive`,而 nginx 不写就每请求重连上游(pingora 默认复用),所以「54.7k 对 56.7k」「79.3k 对 106.3k」量的是 orbweb 复用对 nginx 重连;补上复用之后同一格是 nginx 140.8k 对 orbweb 48.8k(−65%),上游复用是 nginx 的 `keepalive` 指令给的,不算我们省下来的钱。第五轮(6.2)在夹具里加了 `server.file_cache` 那一格:同一份 4 KiB 热文件,静态 keepalive 95 092 → 122 088(+28%),P50 0.6 → 0.5 ms、P95 1.0 → 0.8 ms —— 这一格是 orbweb 对自己,对 nginx(0.2 / 0.5 / 0.8 ms)仍没追上;第六轮(6.2)是回归核对加 `server.cache.dir` 那一格:HEAD 的 18 格与第五轮同量级、方向全为正(B1-B4 没有引入回退,被 B4 动过的 `cache` keepalive 48 144 → 51 616),文件后端与内存后端同轮 52 110 对 49 877 RPS,差值落在这一格 ±8% 的轮间散布里 —— 开不开 `cache.dir` 在吞吐上看不出来。第七轮(6.2)第一次上**部署机真机**(部署机:4 核 Xeon E5-2697 v4、`Linux 6.8.0-138`、nginx 1.24.0 (Ubuntu)、`BIN` 就是线上那个 `/usr/local/bin/orbweb`、线上真流量在场):容器里反超的那几格翻成落后 —— 静态 keepalive 15 386 对 nginx 37 764(**−59%**)、静态新建 −17%、带日志 keepalive −33%、反代 keepalive −45%;缓存两格仍赢(5 938 对 1 247 = 4.76×,nginx 那两行 P50 0.6 ms 而 P99 5 016 ms,`proxy_cache_lock` 的双峰);`cache.dir` 与内存后端同一格 −31%(容器里 −4.3%,量不出来是因为容器那台机器页缓存全热);hey 的 P99 静态 keepalive 16.8 对 21.7、反代 keepalive 32.6 对 37.1 是 orbweb 低,带日志两格与反代新建是 nginx 低;内存 nginx 17.8-19.4 MiB 对 orbweb 29.0-54.3 MiB。**结论按机器分开说:容器那七轮只证明「没有回退」,「不低于 nginx」这条在 4 核真机上没达成**。第七轮容器(6.55)修的不是代码是夹具:`server.threads` 改成「所有 listener 的总数」之后,主夹具那三个口掉到 1/1/1,静态 keepalive 会读成 50 097(**−47%**),看着像大回归;修成每口 2 个(一格只打一个口,nginx 那 2 个 worker 也是服务被打的那个口,按口对齐才是同一件事)之后重跑,除 `file_cache` 两格 −5.4% / −7.0%(在 6.7 量过的自身散布 ±5.6% 之内,待复测)外与第五轮齐平 —— **读这张表的数字之前,先确认两边的线程是按口给的** |
| 升级 | fd 继承期间持续打流,断言 0 连接错误 | **已过**(`tmp/upgrade_check.sh` 23 项,连跑三遍,并在部署机上用真配置跑过):在途请求拿到完整响应、升级期间 0 连接错误、旧进程退出、reload 拒掉的 listener 在新进程上起来、管理口在交接之后仍应答。顺带修过两个真 bug:`--upgrade` 原先没人给旧进程发 `SIGQUIT`(两个进程互相等到天黑),以及管理口不在 fd 交接名单里导致新进程从此没有 API,见 [05-operations.md](05-operations.md) 的零停机升级 |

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
| 零停机升级只在 Linux | pingora 的 fd 继承只在 Linux 实现;非 Linux 上 `orbweb run --upgrade` 在启动前就报错退出,不会拖到 bootstrap 里冒 `ECONNREFUSED` |
| 站点自己的证书不自动续 | `sites[].tls` 指的文件由别人签、也由别人续:orbweb 只在启动与 reload 时读它,到期了不会替你换。要自动续就走 `auto_tls: true`(通配符用 DNS-01),或者把证拷进 `server.auto_tls.dir/certs/<名字>/`,见 [08-tls-acme.md](08-tls-acme.md) |
| 配置目录必须对服务用户可写 | 热加载校验要在入口文件旁边写 probe,Admin API 要写回文件;systemd 下 `ReadWritePaths` 少了这个目录就是每一次 reload 都被拒(退出码仍是 0),见 [05-operations.md](05-operations.md) |
| `try_files` 只有 SPA 那一格 | `fallback: /index.html`,或一条链 `fallback: [/en/index.html, /index.html]`:文件没落上就按顺序试候选,顺序 `index` → `autoindex` → `fallback`。缺掉的文件也会拿到外壳(与 nginx 同一条代价,资源想 404 就单独给一条没有 `fallback` 的 location);nginx 的 `$uri/` 与 `=404` 收尾仍没有,见 [04-features.md](04-features.md) |
| scheme 条件只有整站那一格 | 站点级 `redirect_https: true`:明文连接先答 `301 https://$host$request_uri`,TLS 连接照常走 `locations`,一个站点挂两个 listener 就够(以前必须拆成明文/TLS 两套、`server_names` 写两遍、`auto_tls` 只能挂明文那半)。按路径挑跳转现在也有:location 上同名的键只管落进那条 location 的明文请求,见 [04-features.md](04-features.md) |
| 一个名字验证不了,整张 order 作废 | `auto_tls` 站点里放一个没有 A 记录(或还指着旧机器)的名字,同单里其他名字也签不下来,见 [08-tls-acme.md](08-tls-acme.md) |
| 站点挂在 TLS 监听口上,却没有证的 SAN 覆盖它的名字 | 那个名字在 TLS 上根本到不了:握手直接失败(alert 40),**不**拿监听口那张默认证凑数 —— 凑数会把一次干净的失败变成「服务器证明不了它是这个名字」的浏览器报错,害人去查「证书是不是发错了」。启动日志 warn 点名这些名字,`GET /certs` 的 `sni_unmatched` 数着它们;三条出路任选:站点自己 `tls:` 一张、`auto_tls` 让它自己签、或把这个名字印在监听口那张证的 SAN 上。规则与理由见 [08-tls-acme.md](08-tls-acme.md) |
| 结构性变更必须换进程 | 线程数、listener 地址/增删、TLS 材料、upstream 拓扑、`server.cache` 由 `reload.rs::structural_parts` 判定,`reload` 会整次拒绝并点名是哪几项,要 `orbweb run --upgrade` |
| 静态替身的新旧由运维负责 | `root`/`alias` 的响应旁边有替身(`.gz`/`.br`/`.zst`,按客户端会拿到的编码挑)就直发那份字节,没有就当场压;替身新旧由运维负责(orbweb 不比对明文与它的时间),当场压的那份每次重新压 —— 静态响应不进缓存;替身必须是普通文件,软链接不用(它指向哪儿没被证明过在根里),多段区间碰上替身整个发 200;找哪个名字由「这个客户端会拿到哪一种编码」定,所以只有配了编码的 location 才会为请求去 `lstat` 替身,没配替身的文件因此多一次失败的 `lstat` |
| 缓存整存整取 | 响应要等最后一个字节才写入存储,第一个读者承担一次完整回源;淘汰是插入前扫一遍找最冷条目,预算打满时才成热点。body 可以落盘(`server.cache.dir`,重启读回),但索引(键与 meta)必须在内存 —— 命中判定不多花一次系统调用,代价是每条几 KB 的常驻内存 |
| `Vary` 要人先声明 | location 用 `cache.vary` 点名的头才进缓存键;源站点名了没声明的头或 `Vary: *` 就不存。`Accept-Encoding` 是唯一的例外:开了 `gzip` 的 location 自动带这一维(见 [04-features.md](04-features.md) 的响应压缩),其余头仍要人声明 |
| purge 只会问 URL 与前缀 | `POST /cache/purge` 认三种目标:一个 URL、一个前缀、一个站点名(按路由表把 host 归给站点)。没有「按内容标签清」或 dry-run,也没有通配路径 —— `/img/*.png` 这种要写成前缀加客户端过滤 |
| 三张响应不带 `Server: orbweb` | 请求头解析不出来(如 `curl https://host:80`)→ pingora 自己写 400;`CONNECT` → pingora 自己写 405(没开 `allow_connect_method_proxying`);两张都在任何钩子之前,带 `Server: Pingora`,而它的 `SERVER_NAME` 是编译期常量。管理口上同样的解析失败由 hyper 兜底,那张一个头都不带 |
| `error_log` 只在 daemon 模式生效 | 前台运行时日志在 stderr,启动时会告警提示 |
| `--test` 是自建预检 | pingora 的 `Opt.test` 在建 socket 之前就 `exit(0)`;orbweb 的 `preflight()` 才测端口占用与证书解析 |
| 静态文件的软链接窗口 | 包含性检查与 `open` 之间若有人把子目录换成指向根外的软链接,链接会被跟随;nginx 同样如此,没有 `openat2` 级保护前不假装更严格 |
| 上游 gRPC 未验证 | `upstreams.*.h2` 的回源那一跳有 `tmp/h2_check.sh` 覆盖(ALPN 协商、请求头与 `Host`、多帧请求体、后端错误透传);gRPC 要一个真 gRPC 后端才好验,目前没有 |
| 部分行为只能在 macOS 开发机上单测 | APFS 拒绝非法 UTF-8 文件名(`EILSEQ`),这类用例(如 autoindex 的非 UTF-8 文件名)只能单元验 |
| 页面的会话只活在一个进程里 | 登录屏输密码换会话 cookie(登录限速与 CSRF 都已就位),但会话不写盘:进程重启(含 `--upgrade`)之后页面会再要一次密码,这是「会话不落盘」的直接后果(密码要么写在配置里,要么是本次进程生成的,`admin-account.txt` 那个凭据文件已经删了),见 [09-web-ui.md](09-web-ui.md) 的认证 |
| 指标图的历史在浏览器里 | `/ui/metrics` 的曲线是页面自己每 5 秒抓一次 `/metrics` 差分出来的(见 [09-web-ui.md](09-web-ui.md)):刷新就重新开始,标签页切走会停采样。orbweb 不存时间序列,长期历史、告警、跨进程的窗口交给 Prometheus 抓同一份文本 |
| 反代新建连接每 worker 不如 nginx | 2 worker 时 40.9k 对 nginx 48.5k(−15%;6.16 给 nginx 补上上游连接复用之后这一格是 38.2k 对 41.6k,−8%),pingora 的 accept→task 交接比 nginx 的每 worker 独立 epoll 贵;但 nginx 加 worker 是倒贴(49.4k → 37.6k → 27.2k,共享 listen socket 惊群),4 worker 起 orbweb 反超。要再快得少 per-connection 的注册与唤醒,见 6.2 第三轮 |
| 静态文件的 keepalive 仍是 nginx 的六成 | 第四轮数出来的每请求 7 次 `readlinkat`(全部 `ENOENT`)+ 3 次 `statx` 已经拿掉(`staticfile::TtlTable`:路径解析与响应头排版各缓存 1 秒,校验符仍来自这一次请求的 `fstat`),这一格从 66.9k 到 97.8k(nginx 这轮 170.0k)。每请求的系统调用现在两边一样多(`recvfrom`/`openat`/`fstat`/`read`/`sendto`×2,`epoll_ctl` 0.005 次、`futex` 0.002 次),多出来的那一次 `sendto` 是 pingora 把 header 与 body 分两次写(h1 没有 nginx `tcp_nopush` 那种合并),要合得改 pingora 的写路径;再往下的差距是 pingora 每请求建 session 与解析的用户态时间,不在 orbweb 这一层 —— 这句现在有数了(`tmp/x_cost.sh`,[WORKLOG.md](../WORKLOG.md) 的 6.15):同一格每请求 CPU 是 23.25 µs 对 nginx 5.90 µs,其中**固定部分 16.15 µs**(一个 3 字节的 `return:` 站点,不碰磁盘、不分配 body、每请求只有 3 次系统调用),4688 字节的响应体 +2.05 µs,文件那一套(open/fstat/read/close)+5.05 µs,每个请求头 243 ns 对 nginx 58 ns。上下文切换 0.01 次/请求(没有跨线程交接),threads 从 2 加到 4 这一格从 81.4k 到 120.4k(+48%,占用 1.89 → 3.55 核)—— 是被每请求 CPU 顶住的,不是一把锁。**其中「文件那一套 `open`/`fstat`/`read`/`close`」的 5.05 µs 现在能整个拿掉**:`server.file_cache` 写了预算,小热文件的整份字节就进 `filecache::FileCache`(同样的 1 秒窗口,默认不开,因为窗口内的就地改写会连校验符一起旧)。同一份 fixture 单站单进程两轮对跑:每请求 CPU 20.50 / 18.00 µs → 15.00 / 14.50 µs,吞吐 100 299 / 106 175 → 136 683 / 136 231(这一格是单站单进程的另一个口径,与上表不同,别对撞;见 [TODO.md](../TODO.md) 的 6.18) |
| 下游空闲连接不超时 | pingora 的 h1 服务端把 HTTP/1.1 的 keepalive 定成 `Infinite`:`get_keepalive_values()` 还是那句 `// TODO: implement this parsing`(不解析 `Keep-Alive: timeout=, max=`),`respect_keepalive()` 于是走 `set_keepalive(Some(0))`,而 `Infinite` 分支读下一个请求头时不加任何定时器(旁边就是 pingora 自己的 `FIXME: this should only apply to reads between requests`)。`set_keepalive` 是私有函数,`HttpServerOptions` 里只有 h2 的 `h2_idle_timeout`,所以这一层我们从外面改不了。代价是内存不是 CPU:一条连接活着就带着 64 KiB 读缓冲 + 1460 B 写缓冲(`DEFAULT_L4_READ_BUFFER_SIZE` / `DEFAULT_L4_WRITE_BUFFER_SIZE`),而 nginx 把它交给 keepalive handler 时把读缓冲 `ngx_pfree` 掉了,那段代码的注释写的就是"To keep a memory footprint as small as possible for an idle keepalive connection"。现在能封顶的是请求数(`server.keepalive_requests`,默认 1000,与 nginx 同语义),缓冲本身也能改小:每条连接的读缓冲已从 pingora 的 64 KiB 降到 16 KiB(`listen[].connection_read_buffer` 可改),一条空闲连接从 91.3 KiB 落到 43.2 KiB,静态 keepalive 的吞吐在噪声里没动(6.17);nginx 另外两个上限里的 `keepalive_time`(连接总寿命)也做了:`server.keepalive_time`,默认同样是 1h,在 `early_request_filter` 里按连接年龄判定 —— 年龄取自 L4 digest 的 `established_ts`(`accept()` 那一刻写下,复用连接时带进每一个请求),所以不需要自己记账;超龄就 `session.set_keepalive(None)`,`Connection: close` 由 pingora 写头时自己插。判的是年龄不是空闲,粒度是请求,与 nginx 一致;只有 HTTP/1 生效(h2 侧 `set_keepalive` 是空操作,也没有 GOAWAY 入口)。真正做不到的只剩「空闲 75 秒自己断开并把缓冲交出去」,那要往 pingora 提一个 h1 的空闲超时 |
| 客户端侧一个超时都没有 | 超时只存在于后端侧(`connect/read/write_timeout`):请求头读、请求体读、下游写、空闲 keepalive 四类都没有。实测每 2 秒挤一个合法字节、60 秒不写完请求头,服务端零反应;一个完整请求之后空闲 100 秒也不关(就是上一条)。慢客户端因此能无限期占着连接与它那条读缓冲(实测每条空闲连接 43.2 KiB)。绕过:请求数封顶(`server.keepalive_requests` 1000)与年龄封顶(`server.keepalive_time` 1h)都已落地,`limits.concurrent` 限并发**请求**数(半发着的头不计数,挡不住 slowloris 那种)。方案与代价见 [04-features.md](04-features.md) 的「抗流量攻击」 |
| 默认没有任何 per-IP 防御(**已定:保持**) | `limits` 未配 = 不限速也不限并发,与 nginx 的 `limit_req`/`limit_conn` 默认关一致。这不是漏:默认值会误伤合法重客户端,而误伤的表现是 503。上线对外的站点按站点显式配 |
| 头与 h2 的限额是别人的常量 | h1 的 1 MiB 头 / 256 个槽(`MAX_HEADER_SIZE`、`MAX_HEADERS`)、h2 的 64 KiB 解码后头上限 / 100 并发流 / 20 条待接流 RST 上限,全部来自 pingora 与 h2 crate,orbweb 没有键去改(`h2_options` 是公开字段,现在传 `None`)。默认值本身合理(头数量比 nginx 的 `max_headers 1000` 紧,头大小比 `large_client_header_buffers 4 8k` 松),但真出事故时没有旋钮 |
| `--upgrade` 之后 unix 管理口失联 | `server.admin.listen: unix:/path` 时,新进程启动探一次那个名字:有人在听就不抢(这条规则是为冷启动写的 —— 抢过来会让旧进程在已 `unlink` 的 inode 上继续服务)。但交接期间旧进程**一定**还在听它(它要排空到 `grace_period + 5s` 才松手,而且退出时不 `unlink`),于是新进程记一行 error 就走开,整个进程寿命没有管理 API。TCP 管理口没有这个问题(`admin::bind_waiting` 会等 `grace_period + 5s`)。绕过:管理口用 TCP。修法见 [WORKLOG.md](../WORKLOG.md) 6.59 |
| `--upgrade` 那一枪的时机是固定延时 | 新进程在 `bootstrap()` 之前起一个线程,睡 50ms 就给旧进程发 `SIGQUIT`(`src/main.rs:786-801`),不等「自己的接收端已经绑上 upgrade socket」。晚一点没事(旧进程 `connect` 失败会重试 5 次 × 1s),但接收端**起不来**就没人兜:pingora 的 `unlink` → `bind().unwrap()` → `fchmodat().unwrap()` 都在 `bootstrap()` 里(`transfer_fd/mod.rs:143-176`),父目录不可写、路径超 107 字节都会 panic —— 那时旧进程已经在排空,两边都没了。orbweb 现在也不预检这些(`preflight` 只在 `--test` 时试绑端口) |
| fd 交接不校验对端,socket 还是 0666 | 接收端 `accept` 之后直接收 fd,不读 `SO_PEERCRED`;而且它把 socket 文件 `fchmodat` 成 `0666`(pingora 注释说是因为创建发生在改用户之前)。后果不只是本机用户能收走监听 fd:谁抢在真正的新进程之前 `connect` 上去,旧进程就把 fd 发给他,真新进程等 5 次放弃 → 端口空掉。把 `upgrade_sock` 放进 0700 的目录只挡住「预先 bind 那个名字」,挡不住 `connect` |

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
