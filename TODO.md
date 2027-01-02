# orbweb — TODO

这份文件只留四样:**待办**、**待决策**、**里程碑**、**环境备注**。

- 已完成的能力清单与验证记录 → [docs/11-roadmap.md](docs/11-roadmap.md)(按里程碑归类)。
- 逐轮记录(改了什么、为什么、怎么复验、断言多少条、基准数字)→ [WORKLOG.md](WORKLOG.md),节号 6.x,设计文档里的「见 6.x」指的就是它。
- 行为口径与字段 → [docs/04-features.md](docs/04-features.md)、[docs/03-config-reference.md](docs/03-config-reference.md)。
- 旧版本里那些逐条的「发现 / 修法 / 复验」表与被折叠的详细记录都在 git 历史:`git log -p -- TODO.md WORKLOG.md`。

## 0. 基线与事实(已核实)

| 项 | 结论 |
| --- | --- |
| pingora 最新版本 | crates.io `0.9.1` |
| 本地参考源码 | 本机一份 pingora 源码 checkout(workspace,`pingora` crate 为 `0.7.0`,阅读 API 用,依赖版本以 0.9.1 为准) |
| pingora 可用模块 | `pingora_core`、`pingora_http`、`pingora_proxy`(`ProxyHttp` trait)、`pingora_load_balancing`、`pingora_cache`、`pingora_timeout` |
| feature 开关 | TLS:`openssl` / `boringssl` / `s2n` / `rustls`(互斥,只能选一个);扩展:`proxy`、`lb`、`cache`、`time`、`connection_filter` |
| ACME | pingora **无内建 ACME**(`pingora-acme` 未发布)。候选:`acme-lib 0.9.1`、`instant-acme 0.8.6`、`rustls-acme 0.15.4`(rustls 专属) |
| 可选 LB 算法 | `selection::RoundRobin`、`selection::Random`(两者都是 `Weighted<…>`,**尊重 weight**)、`selection::Consistent`(ketama,做 ip_hash);**pingora 0.9 没有 least-conn**,需要时自实现 `BackendSelection` |
| 后端池必须跑后台服务 | `LoadBalancer` 的后端集合由 `BackgroundService` 首次 `update()` 填充;即使没有健康检查也必须 `background_service(...)` 注册,否则池为空 → 全部 502 |
| 头名大小写 | `insert_header(&HeaderName, …)` 上线是小写;要保留配置文件里的写法需传 `Bytes`/`String`(见 `router::HeaderEdit.wire`) |
| `ServerConf.max_retries` 是**总尝试次数** | 循环是 `while retries < max_retries { retries += 1; proxy_to_upstream() }`;填 0 表示「一次都不碰上游」,响应头都不会写 → 客户端拿到空回复 |
| `Opt.test` 不做真正预检 | `bootstrap()` 里 `if self.test { exit(0) }` 发生在建 socket 之前(`bootstrap_services.rs:207`),端口占用/证书解析错误都测不出来 → orbweb 自己实现 `preflight()` |
| 端口重复 = 启动前探针就报错 | `bind_tcp` 仍对 `AddrInUse` 重试 30×1 s(`listeners/l4.rs:62`),但 orbweb 在动手前自己逐个试绑并报错退非零,`--test`、`--upgrade` 谈不成交接、普通启动三条路都探针(WORKLOG 6.96 / 6.97);探针覆盖不到的竞态(两个实例同时启动)由 `vendor/pingora-core/src/services/listening.rs` 的终态兜底 —— 一行 `Failed to build listeners, exiting:` 然后 `exit(1)`,不再 panic 也不留僵尸 |
| `select_with` 自带去重 | 迭代器被 `UniqueIterator` 包住,每个后端只看一次;`Consistent::iter(key)` 每次都从 `ring.node_idx(key)` 重新开始 → **重试必须换 key**,否则会反复选中刚失败的那个后端 |
| 重试不会重放非幂等请求 | 默认 `error_while_proxy`(`proxy_trait.rs:596`)在方法非幂等或重试缓冲区被截断时强制 `retry=false`;`fail_to_connect` 里 `set_retry(true)` 只影响连接建立前的失败 |
| `PeerOptions::new()` 默认 `verify_cert: true` | 健康检查的 peer 模板也用它,不显式继承上游的 `verify_cert: false` 时,自签后端的探测永远失败并被钉成不健康 |
| `error_log` 只在 daemon 模式生效 | `daemon.rs:398` 才读 `conf.error_log`;前台运行时日志在 stderr |
| untagged enum 的 `deny_unknown_fields` | serde 不接受变体上的该属性,但**包一层 struct 就生效**;`#[serde(untagged)]` + 内层 struct 是既严格又能编译的写法(代价:报错信息是笼统的 "did not match any variant") |
| 名称可用性 | crates.io / npm `orbweb` 均空闲;GitHub 仅 1 个 0★ 同名仓库 |


## 待办

### 代码侧

- [x] **SPA 的 `fallback` 把缺文件报成 200 —— 已实现(2026-12-31):缺文件要回 404,而且这个 404 要由该域名对应站点的静态路径直接发出,不许把请求丢进兜底站点。已实现,过程与五项决定记录在 [docs/18-spa-fallback-boundary.md](docs/18-spa-fallback-boundary.md):新增 location 键 `fallback_scope: routes|all`(默认 `routes`),访问行新增 `hostmatch=name|catchall|-`(JSON 从 23 键变 24 键)。** 两条核实过的事实写进那份方案:①**catchall 的介入入口只有一个** —— `SiteTable::find_match`(`src/router.rs:358-378`)里名字没命中才走 `*` / `default_site`,`NameMatch::Named` 之后全仓没有任何回头重选(`Decision::NotFound` → `src/proxy.rs:2729` 的 404 由该站点自己发),所以「缺文件被丢进兜底」这条路径今天不存在,要改的是同站点内的 `fallback`;②静态 location 配 `cache: true` 时**外壳不进响应缓存**(本机实跑连打两次缺的 `.js`,两次都是 `200 text/html` 且没有 `X-Cache` 头),不存在「外壳被缓存住」的额外风险。manju / rust-ws 的 `path: /` 都写了 `fallback: /index.html`(文档也写了「缺掉的文件也拿外壳」),于是 `/assets/app-abc.js` 缺了也是 **200 + HTML**,状态码里没有 404 这回事。落地的口径:`fallback_scope` 默认 `routes` = 「最后一个段带不在段首的点」就是资源路径 → 缺就 404;`all` 是旧行为,给带点深链的站点当逃生口(热加载)。
- [x] **现网那两条 `fallback: /index.html` 已切到新默认(2026-12-31,WORKLOG 6.144)**:按 [docs/18](docs/18-spa-fallback-boundary.md) §5 —— 先与新二进制同时写 `fallback_scope: all`(旧件不认新键,做不到「先写再升级」),换件后两站缺资源仍 `200 text/html`;再逐站去掉 `all` 热加载,rust-ws 与 manju 的真资源(`/umi.css`、`/umi.js`、`/assets/index-*.css|js`)仍 `200` 且 MIME 正确,`/` 与深链仍 `200`,缺资源变 **`404`** 空正文,`MainPID` 全程未变。回滚只要写回 `all`。
- [ ] **带点深链的观察窗还短(约 10 分钟)**:04:48 之后两站一共 25 发,404 只有探针那两条 —— **真实流量的 404 是 0 条**;全量 404 是扫描器路径,浏览器 UA 的 404 只有另一站点切换前就有的 `/favicon.ico`,没有像被打断的深链。但流量薄,`/user/ye.min` 这类路径要再几天才有结论(现网核对方法:`grep '" 404 ' /var/log/orbweb/{manju,rust_ws}.log` 里挑带点且不是资源后缀的)。

- [x] **管理口 18080 已收进 `orbweb.socket`(2026-12-31,WORKLOG 6.145)**:orbweb 现在会认领 supervisor 递来的管理口(`socket_activation::claim` → `AdminService::take_listener`),不再自己 bind;部署机 unit 加了 `ListenStream=127.0.0.1:18080`。实测重启期间每 20 ms 一发 `/healthz` **400 发全 200**(最慢 0.560 s 是排队),公网 `pui` 从 169/170 变 **200/200**;`ss -ltnp` 上 18080 与 80/443 一样是「orbweb + systemd」两个持有者。切换要一次性真空窗(停 orbweb → 重启 socket unit → 起 orbweb)。
- [x] **h2 每连接的头内存:已定并实现(2027-01-01,WORKLOG 6.160)** —— 拍板是「**加配置键、默认仍 100**」:`server.h2_max_concurrent_streams`(`1..=4096`,`0` 直接 error —— 那是告诉 h2 客户端「一条流也别开」,不是「不限」),`src/main.rs` 在建 `default_h2_options()` 那一处多调一个 setter,**没动 vendor**。验的是广播出去的帧而不是配置回读(容器 release + `nghttp --no-verify-peer -v`):写 `2` → `SETTINGS_MAX_CONCURRENT_STREAMS(0x03):2`,不写 → `100`(与 pingora 现在广播的一致,所以「不写 = 线上 SETTINGS 一字不改」是量出来的)。口径也进了 docs/03 与 docs/04 的限额表:**一条连接的头内存 ≈ 头闸(+ 护栏)× 并发流数 × 约 3.4 倍**(倍数怎么来的、外推的边界在哪、以及当初那两根备选杠杆各自的代价,记在 WORKLOG 6.159;`max_header_list_size` = 字节闸 + 64 KiB headroom,h2 按 `name+value+32` 记账,所以它同时是 h2 的字段数闸 —— 默认策略下约 3.4 万格,对 h1 的 320 槽,这一格仍未单独收紧)。
- [x] **未收口第 5 条的慢盘 A/B 已跑(2027-01-01,WORKLOG 6.158)**:`tmp/static_slow_ab.sh` + `tmp/io_delay_shim.c`(注入每 op 延迟的 `LD_PRELOAD` 垫片,**不是真挂载**)跑三臂 × 三档延迟。自适应在两档慢速上都落在池那一臂(22 603 对 22 825、7 171 对 7 190,差 <1%),一律就地做掉到 **1/3.2 与 1/7.1**(7 085、1 012 RPS,p99 91 ms,线程数钉在 16)——「① 会不会把 worker 全占住」不再是推测,而是慢盘上只剩池的七分之一;带的两条边(25 / 250 µs)正好卡在交叉点两侧,**不用动**。数字进 `src/proxy.rs::route_static_io` 的表与 docs/11 的验证方案。**没跑**:真 NFS / 真网络盘(垫片只有固定延迟,没有抖动与属性缓存的差别)—— **已定不补**(2027-01-01):注入延迟的曲线已足够说明阈值不用动,补一条要一台挂了网络盘的机器,不值。
- [x] **未收口第 6 条「仍未补」那条已补(2027-01-01,WORKLOG 6.157)**:新增 `the_second_request_on_a_connection_is_not_a_first_request` —— 真实 duplex 流上答完一发,照复用循环把 `HttpPersistentSettings` 应用到下一条会话,广播停机后再走一遍真的 `process_new_http`;带标记 < 50 ms 就丢,`take_user_context()` 取走标记就撑满沉降窗口。判定从此是被测出来的,不是手传的 bool。顺带记下 vendor 测试的跑法(6.125 只记了「跑不了」)。
- [ ] **h2 会话仍拿不到 `first_request` 判据**(h2 不调 `persist_connection_context` 那个钩子,流不是连接 —— pingora 的限制):**已定不动 vendor**(2027-01-01),收益只是停机时少 hold 250 ms,记为已知边界。第 7 条(下行 h2c)**已定不开**,前置的第一条已做掉(6.156),剩下的写在那一行;第 9 条(上行 h2c)**已做**(2027-01-01,6.155)。

### 功能候选(2027-01-01 横向对比后新增,证据与成本见 [docs/19-gateway-feature-map.md](docs/19-gateway-feature-map.md))

- [x] **P0 下游 mTLS**(2027-01-01 落地):`listen[].tls.client_ca` + `client_auth: off|optional|required`(默认 `off`),subject 进 `X-SSL-Client-DN`/`X-SSL-Client-Verify` 与访问行 `mtls=`/`mdn=`。**没动 vendor**(`TlsSettings` 是 `DerefMut<SslAcceptorBuilder>`)。比 Caddy 四档少两档、也不做 nginx 的 `optional_no_ca`:未验链的 subject 会变成后端读到的身份。附带撞出一条真互操作 bug —— 默认签名算法表 33 项超过 LibreSSL 的 32 项上限,macOS 自带 `curl` 在 TLS 1.3 直接 `decode_error`,所以问证书的口自己声明 10 项(`tls::set_client_sigalgs`)。`tmp/mtls_check.sh` 26 项断言全绿,过程见 [WORKLOG.md](WORKLOG.md) 6.162
- [x] **P0 forward-auth**(2027-01-01 落地):location 级 `auth_request: URL | {url, timeout, pass_headers, ca_file}`。2xx 放行;非 2xx 把鉴权服务的状态/头/体原样透传(逐跳头与 framing 归 orbweb,体最多 64 KiB);连不上、超时、读到一半断了 → 502,**fail closed**。排在四道本地闸之后是第五道,跑在 `request_filter` 里所以缓存绕不过它。与当初的设想有三处不同,都是落地时改的:**不转发请求体**(子请求永远是 GET)、**没有 `headers` 白名单**(默认转发客户端全部请求头,只减逐跳那十格;`X-Forwarded-Method/Uri/Proto/Host` 由网关无条件改写)、超时是自己的 `timeout`(默认 1s,逐段)而**不借** `read_timeout`。`pass_headers` 对应 nginx 的 `auth_request_set` + `proxy_set_header`(转给**后端**,不是 Traefik 那种转给客户端)
- [x] **「`shutdown_drain` 被当成固定睡眠用了」这条推断作废(2027-01-02 复查,WORKLOG 6.168)**:部署机那次 `Stopping → Stopped` 的 2.07 s **不是睡满预算**。journal 里 `grace period 5s starts` 之后约两秒是 `Grace period ends early: the drain gate reports nothing outstanding`,随后每一个 service runtime 都在 8.4 ms 以内退完(`BG admin` 0.9 ms、两个 HTTP 服务 8.4 ms / 1.6 ms),没有一个撞到 2 s 上限 —— 睡满预算会留下另一句日志,而它没出现。本地复现排掉了「流量把门按住」这一说:每 20 ms 连打探针时门只多等 **320 ms**(沉降窗口 250 ms),因为 accept 循环在广播那一瞬就停了。剩下的那两秒只能是一个真在途的请求,而旧日志说不出这一点 —— 所以这一条的产出是**让它自己说**:排空门在边界上记「等在这里 —— N 个请求在途[, X ms 前刚接过连接]」与「放行:等了 N ms」,pingora 那两句 grace 日志一个补上等了多久、一个补上「睡满预算而门还忙着」的 warn(那句才是「有人要被切」的信号)。`tmp/shutdown_check.sh` 13 → **18 项**,把三种停机(空闲 / 有界在途 / 睡满预算)各自的日志钉住;口径与那三行怎么写进告警见 [docs/05](docs/05-operations.md)「停机为什么等了这么久」
- [x] **P1 CORS**(2027-01-02 落地):`location.cors: {origins, methods, headers, credentials, max_age}`。预检(`OPTIONS` + `Origin` + `Access-Control-Request-Method`)由 orbweb 答 204 不回源,且**排在 `basic_auth` / `ai_proxy` 密钥 / `auth_request` 之前**(浏览器预检不带凭据,过了那道门只会让每次跨源调用先撞 401),限速与准入照算。实际请求只在源被允许时盖头,而且**状态码不参与判断** —— 401/403/502 上也盖,否则前端只看得见「CORS 错」。回具体源时 `Vary: Origin` 且**缓存键自动带上 `Origin`**(否则 A 源的存体会发给 B 源,浏览器拒掉而日志里一切正常)。`credentials: true` 与 `origins: ["*"]` 在 `check` 里就互斥。`tmp/cors_check.sh` 50 项断言,过程见 [WORKLOG.md](WORKLOG.md) 6.166
- [x] **P0 后端与连接可观测性**(2027-01-02 落地,docs/15 那行):每后端三族 —— `orbweb_backend_duration_seconds{upstream,backend}`(记**这一次尝试**的用时,转移过的请求在两台后端上各留一笔)、`orbweb_backend_failures_total{upstream,backend,reason}`(`connect` = `fail_to_connect`,连接或写失败;`status` = 状态码命中 `next_upstream.statuses` 而答话被丢;后端回了个客户端看得见的 500 **不算**)、`orbweb_backend_connections_total{upstream,backend,reused}`(来自 pingora 的 `connected_to_upstream` 钩子,以前没实现过)。`Arc<BackendMetrics>` 在建 `UpstreamView` 时按后端集合一次性做好,请求路径上只有一次 map 查找,不碰注册表那把锁;标签只有配置里的组名与地址,基数不随流量长。加上 6.165 的 `auth_request` 两族,那行 P0 只剩「追踪采样与导出」一条没做。`tmp/metrics_check.sh` 66 项断言(新增 5 项,含一条拿每后端与组两边对账),过程见 [WORKLOG.md](WORKLOG.md) 6.167
- [x] **P1 熔断(错误率开闸 + 半开)**(2027-01-02 落地):`upstreams.*.circuit: {enabled, error_rate, minimum_requests, window, open_for, probes}`,默认关。**没有复用 `src/limits.rs`**——那张表是惰性令牌桶,按 key 记账、老化靠「静默且补满」,而这里要的是「一个上游一组滚动窗口 + 开闸时整组清零」,一个 `Mutex<BreakerState>` 更直白。四条边界按 15 的要求定死:半开只放 `probes` 条(位子由 `ProbeGuard` 的 `Drop` 归还,开闸与合闸都不重置计数,否则归还会减成回绕的巨数把闸焊死)、低样本靠 `minimum_requests >= 2` 拦、响应已发出的回源失败照记(后端掐连接是它的失败)而下游方向(客户端撤走、我们写不出去)一律不记、不可重放请求的重试策略一字未改(闸不重试,它拒)。拒答是 **503 + `Retry-After`** 不是 502,排在选后端之前(不占 `least_conn` 在途、不留 `attempts`),不写 ERROR 日志。`tmp/circuit_check.sh` 27 项断言
- [x] **P1 对外流量切分**(2027-01-02 落地):`locations[].split: {key, salt, rules, weights}`。组与组之间摊请求(新旧版本是两个 upstream,各有各的健康检查、超时、熔断与指标)。身份 = `hash(salt + key) % 10000`,**点空间固定**是「改权重只动边界」的全部机关 —— 按权重合计取模会把每个人重新映射,实测 10%→20% 会赶走 8% 的老灰度用户,所以权重先摊到 10000 个点(最大余数法),桶按文件顺序首尾相接。`key` = `ip`(默认)/ `none` / `header:<名>` / `cookie:<名>`;`rules` 按精确值钉桶(`header` 与 `cookie` 是「与」,同名多头不算命中)。切不出来(身份缺失)走 location 自己的 `upstream`,不拿空串去哈希。`key` 用客户端自己能写的头 → `check` warn(那叫自助上灰度)。缓存键自动带 `bucket=<组>`,否则 canary 的存体会发给稳定版访客。热加载;长连接按建立时的桶不动。`tmp/split_check.sh` 15 项断言
- [x] **P1 MCP 代理**(2027-01-02 落地):`ai_proxy.transport: mcp`。**回源那一侧一个字没改** —— `base_url` 编译出的上游、`retries: 0`、证书按名校验、`AI_READ_TIMEOUT` 长读超时、SSE 不缓冲、两把密钥的隔离与白名单全部与 OpenAI 那条共用。改的只有两处:① 网关自己落笔的错误正文换成 JSON-RPC 2.0(`{"jsonrpc":"2.0","id":null,"error":{"code":…}}`,`id` 只能 null —— 闸门落笔时还没读正文;码 `-32001` 凭据不对 / `-32002` 网关没配好 / `-32600` 请求不合规范),给 MCP 客户端喂 OpenAI 那个形状,SDK 只会报解析失败而把「密钥不对」埋掉;② 进门多查 HTTP 方法(只收 GET 读流 / POST 发消息 / DELETE 结束会话,其余 405 带 `Allow`)与 `Accept`(POST 必须同时能吃 `application/json` 与 `text/event-stream`,`*/*` 算数)→ 406。`cache` 与压缩在任何 `ai_proxy` 上本来就是 error(前者会把一次 JSON-RPC 答话发给别的会话)。**没做两条写清楚**:按 JSON-RPC 方法做准入要读正文(与 token 计量没做是同一条理由);`Mcp-Session-Id` 在一台后端上天然粘住,但**一台不等于一个地址** —— 名字解析出多个地址时会就在它们之间跳,要接多后端得先解决粘性。`tmp/mcp_check.sh` 28 项断言
- [x] **P2 自定义错误响应**(2027-01-02 落地):`error_page: [{statuses, file, body, content_type}]`,站点级一份,location 级写了就**整块替换**它(不叠加,与 nginx 的 location 覆盖 server 同侧)。`statuses` 收 `404`、`"404"`、`"4xx"` 或它们的列表,展开后必须落在 400..=599;`file` 与 `body` 二选一、限 1 MiB,`check` 会真的去读那个文件(上线后才发现路径写错,回的是空正文)。覆盖的是**网关自己落笔**的答话:静态那条出口(404/403/405)与回源那条出口(502/503/504)都走同一批写答话的函数,所以一次改到位;闸的拒答(ACL 403、basic_auth 401、限速 429)也在里面。换掉的只有正文与 `Content-Type` —— `Retry-After`、`WWW-Authenticate`、`X-Orbweb-Request-Id`、`Server`、CORS 照原样发(一份缺了挑战头的 401 不再是 401)。两条划线写进文档而不是当遗漏:**后端自己回的码不动**(nginx 默认 `proxy_intercept_errors off` 同侧),**状态码不改写**(nginx 的 `=200` 会让访问行与客户端拿到的码分叉,而那种需求有 `fallback`)。热加载;正文加载时读进内存,改文案要 reload
- [x] **P0 Nginx 迁移检查**(2027-01-02 落地):`orbweb from-nginx <file> [-o out.yaml] [--strict]`,草稿走 stdout/`--out`、报告走 stderr。**重点在报告**:翻不动的指令、不展开的变量、口径不同的映射,逐条带「哪个文件第几行」点名 —— 悄悄丢掉 `auth_basic` 的草稿看起来是完整的,而它给世界开了一扇门。跟进 `include`(纯路径与 `*.conf` 通配;通配没匹配上不报,写死的路径读不到必须报,与 nginx 一致);翻得动的有 upstream/listen/server_name/location 四种匹配/proxy_pass(名字找不到就按地址合成 upstream)/root/alias/try_files→fallback/超时/allow-deny/限速/请求响应头/return/rewrite/error_page/证书/`default_server`→`default_site`。**永不翻**:`if` 块、`fastcgi_pass`/`uwsgi_pass`/`grpc_pass`、`proxy_cache*`/`sub_filter`、Lua、`stream{}`、`map`/`geo`、`limit_conn`、TLS 与进程调优,以及 `$request_id`/`$remote_addr` 这类**不展开的变量**(orbweb 只在 rewrite 目标里展开六个,抄过去会原样发上去)。三条口径:认不出计数键的 `limit_req_zone` **不生成限速**(悄悄放宽比不翻更糟)、`proxy_pass` 带路径是**语义差异**(nginx 替换 location 前缀,orbweb 的 `upstream:` 不改路径)、里面全是翻不动指令的 location 给一条 `return: 404` **占位并点名**(否则草稿过不了自己的 `check`)。nginx 那几个 `proxy_set_header Host`/`X-Forwarded-*`/`X-Real-IP` 报「不用抄」而不是把默认行为覆盖成静态值。见 [docs/20-nginx-migration.md](docs/20-nginx-migration.md);`tmp/nginx_check.sh` 49 项断言(含「草稿真的过 `orbweb check`」与「翻得动的不许混进未支持」两条)

- [x] **P2 OpenTelemetry 追踪**(2027-01-02 落地):`server.trace`,**一个依赖都没引** —— 离线缓存里没有 otel/prost 栈(`--offline` 是硬约束),而 OTLP 规范本身有 JSON 编码,于是 `src/trace.rs` 自写编码 + 手写一次 HTTP/1.1 POST(仓库里已有 `serde_json`)。导出只走 `http://` 的 endpoint,`check` 拒 `https://` 并说清理由(导出线程不养第二套证书与信任链;每台机器一个本地 collector 是 OTLP 的标准部署形状)。**验收那条「导出失败不得阻塞请求」的实体**:请求路径上只有 `try_send` 进**有界**队列(满了丢并计数 `orbweb_trace_dropped_total`),导出在自己的线程上带超时(失败计数 `orbweb_trace_export_failures_total`/`orbweb_trace_lost_total`,不重试 —— 重试要有队列,而这里的队列是给请求用的),停机走 `onexit` 排空。采样三条划线:上游 `traceparent` 的 flags **两个方向都优先**(本机比例只裁没 parent 的,否则跨服务的追踪被每跳各裁一遍)、头采样判据是 trace id 本身(每跳答案一致)、5xx 一律导出(代价:图上只有出错那一跳)。脱敏的界线:属性里**没有 query**,也没有 `Authorization`/`Cookie` 的值(`url.path` 是剥掉 query 的那半);span 名是「方法 + 命中的 location」不是 URL(基数)。一条请求一到两条 span(网关 SERVER + 回源 CLIENT,`attempts == 0` 不写假回源),`orbweb.request.id` 与访问行的 `rid=` 同一串十六进制。`structural_parts` 补了 `server.trace`:不然「reload 成功而采样比例还是旧的」。`tmp/trace_check.sh` 47 项断言(collector 拒收 20 发全过、导出线程被按住两秒 300 发全过而 dropped 在涨、query 里的凭据没进导出、后端收到的 parent 就是网关那一段、没配追踪的实例原样转发且不导任何东西)。见 [docs/21-tracing.md](docs/21-tracing.md)

### 验证欠账(跑过就划掉,数字进 WORKLOG)

- [x] **vendor 层的测试跑通了(2027-01-01,WORKLOG 6.157)**:`pingora-core` 的 `apps::` 一组 **7 passed / 0 failed**、`pingora-proxy` **60 passed / 0 failed**(macOS)。以前只记过「在工作区里跑不了」:进到 vendor 包里跑、给一份 `CARGO_TARGET_DIR`,proxy 那一格再带 `--config 'patch.crates-io.pingora-core.path="…"'`,否则它编译的是 crates.io 那份没有本地补丁的 core。
- [x] **h2 每连接的头内存量了(2027-01-01)**:一条 TLS 连接开满 100 条流打慢后端,RSS 峰值减基线 —— 100 × 8 KiB 头 +4 160 KiB,同样 100 流带小头 +1 464 KiB(每流机器本身的开销),头字节对 RSS 约 **3.4 倍**;默认闸外推到 100 流打满是几百 MiB 级(外推,不是打满实测)。数字进 `src/main.rs` 的注释与未收口那条,拍板等这个数。
- [x] `clientsim/harness.sh` 全量 —— **151 passed / 0 failed**(2026-12-31,`fallback_scope` 与访问行 `hostmatch=` 落地之后复跑;27 号用例新增的两条 `hostmatch` 断言在内。数字也记在 docs/11 的验证方案里)。
- [x] `tmp/metrics_check.sh` **61 passed / 0 failed**;`tmp/ai_check.sh` **36 ok / 0 bad**、`tmp/aih2_check.sh` **10 passed / 0 failed**(reload 新增的 `api_key_env` 门禁没有打破这两个夹具);`tmp/hdrlimit_probe.sh` 跑完(默认 1m 那一档,超限那一发留了访问行)。`tmp/aie2e.sh` 是容器夹具(macOS 上它去读 `/work/aie2e/run.log`,读不到就出不了结论),`tmp/upgrade_check.sh` 与 `tmp/handover8.sh` 要 fd 交接,也只能在 Linux 上跑。
- [x] **`tmp/m2_check.sh` 那条红的已修(2026-12-31,WORKLOG 6.146):是夹具的错,不是 orbweb 的错。** 根因:断言用 `grep -c '^X$\|^Z$'`,BSD grep 的 BRE 里这种交替**只有最后一支生效**(`printf 'X\nZ\n' | /usr/bin/grep -c '^X$\|^Z$'` 得 1,只匹配 `Z`),而「落盘再数一遍得 2」的那次复现用的是支持 `\|` 的 GNU 兼容 grep —— 两边一直差在这一发上。响应本身逐字节正确(`206` + `Content-Length: 183` = 实发字节,两段 `X`/`Z`、`Content-Range` 与边界都对)。改成 `grep -cE '^X$|^Z$'` 之后 **338 项全过**;顺带把这一发做成能自己说话的(留原始正文/响应头/curl 退出码与 `size_download`,不再 `2>/dev/null`),并补两条更硬的断言:信封逐字节比对、`Content-Length` 与实发字节一致。同一类 BRE 交替在 `tmp/ai_check.sh`、`tmp/aih2_check.sh`、`tmp/aie2e.sh`、`tmp/aifail.sh` 里也有,全改成 `-E`(其中 `ai_check.sh` 那条是「日志里 grep 不到密钥」,以前在 BSD 下**会漏数第一把钥匙**,是假绿方向);两个 ai 夹具复跑 **36 ok / 0 bad**、**10 passed / 0 failed**。
- [x] Linux 容器 release 复跑**已跑**(2026-12-31,WORKLOG 6.144):`cargo test --locked --release --bin orbweb -- --test-threads=1` → **444 passed / 0 failed**(10.71 s),`BIN=/target-linux/release/orbweb clientsim/harness.sh` → **151 passed / 0 failed**;444 对 440 多出的四条按名字核对过,全是只有 Linux 跑得动的(`fswatch` 两条、交接口哑对端、非 UTF-8 文件名 autoindex)。数字已进 docs/11 的验证方案表。
- [x] 现网核对第二件**已跑**(2026-12-31,WORKLOG 6.144):部署机上把 `server.max_request_header_size: 2mb` 写进入口配置后 `POST /reload` → **`409`**,`MainPID` 未变、站点继续答;改回后 `POST /reload` → `200`。**措辞要收一下**:409 点名的是**部件** `server`(`changed_parts` 的粒度 = `structural_parts` 的条目名,`src/reload.rs:398`),不是键名 —— 6.139 说的「点名拒绝」在 server 级键上只到部件级。
- [x] **`tmp/handover8.sh` 跑过了(2027-01-01,WORKLOG 6.154):结论是这台机器不适用,不是「跑通」。** 第一跳旧进程 **5.6 s** 排空、期间公网 https 每 120 ms 一发 **700 发全 200**;第二跳被 orbweb 自己拒(`LISTEN_FDS` 与 `--upgrade` 并存 = fatal,`src/main.rs:1200-1213`),连带把 `orbweb.socket` 打成 `failed`,恢复(退掉手工进程 + `reset-failed` + 起 socket/service)**0.49 s 真空窗、51 发丢 1 发**。脚本已加守卫(socket unit 在跑就 `exit 1`)与两条成立判据(`79b6fae` 加本轮),`docs/05` 补了互斥口径。**剩下的只是旁证级欠账**:`--upgrade` 的「排空 + 接 fd」目前只有容器里 `tmp/upgrade_check.sh` 11 项全过(6.151)撑着,要正面证据得在一台**没接 socket unit** 的机器上跑。

### 夹具入库口径

- [x] **白名单已补(2026-12-31,口径定为「常用夹具入库、产物与一次性脚本不入库」)**:`.gitignore` 现在放出 71 个文件(6.158 又加了慢盘 A/B 的脚本与注入延迟的垫片) —— 18 个 `*_check.sh`/`*_check.py`、它们调用的桩件与基准脚本(`echo.py`、`ws_client.py`、`ws_echo.py`、`logs_slow.py`、`proxy_profile.sh`、`x_alloc.sh`、`x_cost.sh`、`bench_linux.sh`)、四个留作回归的探针(`hdrlimit_probe.sh`、`handover8.sh`、`aie2e.sh`、`deploy_probe.sh`)、`m3_check.sh` 的开跑基线(`m3.yaml` + `m3.d/10-site.yaml`),以及整个 `clientsim/`(只有 `.state/` 不入库)。入库前脱敏:10 处本机绝对路径改成仓库相对路径(orbweb 按**配置文件所在目录**解析相对路径,所以 `tmp/*.yaml` 里写 `web`、`htpasswd-bad` 就落在 `tmp/` 下;`server.error_log` 与 `cache.dir` 不走这条规则,按 CWD 算),`deploy_probe.sh` 的公网地址改成必须送 `IP=` 才跑。一次性调试探针(`cancelprobe.sh`、`goneprobe.sh`、`h2chain.sh`、`h2uprobe.sh`、`abprobe2.sh`、`statusrepro.sh`、`aifail.sh`)与全部产物(生成的 yaml、`*.last-good/`、`*.d/`、日志、`.out`、`.png`、htpasswd、生成的 web 根与证书)留在本机。
- [ ] 新写一套要给别人跑的夹具脚本,**必须同时加 `!tmp/…` 白名单**,否则它永远不会被跟踪(AGENTS.md 第 7 条)。


## 待决策(需拍板)

结论一旦拍板就同步到 [docs/11-roadmap.md](docs/11-roadmap.md) 的「已拍板的选型」,那里是给读者看的那一份。

| 项 | 选项 | 建议 |
| --- | --- | --- |
| AI 代理要不要做预算与 token 计量 | 不做(现状)/ 进程内计数 + 落盘 / 引外部存储 | **已定(2027-01-02):做进程内「软预算」,不落盘、不引外部存储,并且明写它不是账单。** 别人不用内存做配额的理由是「重启就清零」—— 那是因为他们把它当**账单**(LiteLLM 的花费核算要 DB、KrakenD 的预算控制是 EE、Kong 的 `metering-and-billing` 是付费插件);账单要能对账追讨才必须权威存储,而权威账本来就在上游供应商那张发票上,计费侧本来就得算。orbweb 的构造是「配置即全部状态」,`--upgrade` 传 fd 不传计数,为一个重启清零的数引一个 DB 是把网关变成它不是的东西。所以语义定死:**软预算与 `limits.rate` 同族** —— 进程内、重启清零、多实例各自计,超了回 429 + `Retry-After` + 指标,文档与响应头都写明「本进程自启动以来」;要硬配额去计费侧做。**计量要读正文,这是这条唯一的真成本**:token 数只在响应的 `usage` 里(流式在最后一个 SSE 块),而网关在请求路径上不解析正文(MCP 那条边界同侧),所以计量按 location 显式打开(`ai_proxy.metering: true`),默认关,数不到就明写「未计量」而不是估一个数(估出来的 token 会被当账单看)。落盘等到真有人要「重启之后还要拦住」再说,到那一步也用已有的那一格(本地目录里的追加文件),不是新依赖。**口径已定,代码未写**。见 [docs/19](docs/19-gateway-feature-map.md) §三 与 [docs/11](docs/11-roadmap.md) 的 AI 一节 |
| TLS 握手与回源握手能不能摘出 worker 线程 | 不摘(现状)/ 开 pingora 的 offload 线程池 | **已定:开成配置项,默认不开**(2026-12-28)。`server.upstream_connect_offload` 与 `server.downstream_tls_offload` 各是 `{pools, threads}`,两半都要 >= 1 才启用;下行侧要逐个 TLS 监听口调 `set_offload_threadpool_from_server_conf`,少一步就是配了不生效且不报错,所以这个键的说明里写明了这点。没量过收益,默认关着等测量,见 [WORKLOG.md](WORKLOG.md) 6.52 |
| TLS 后端 | openssl / boringssl / s2n / rustls | `openssl`(生态最稳;rustls 仍标注 highly experimental) |
| HTTP/3 (QUIC) | 首版做 / 预留 | **已定:预留**,首版只做 HTTP/1.1 + HTTP/2 + WebSocket |
| 响应压缩 | 自研 filter / 交给上游应用 | 首版交给上游(不压缩,保住流式转发);**后来推翻**:`locations[].gzip` 打开就压,压的是要写进缓存的那份字节,静态那侧旁边有 `.gz` 就直发替身 —— 流式转发没被破坏(压的是 chunk 流,不是先攒满),见 docs/04 响应压缩 |
| ACME 库 | `acme-lib 0.9.1` / `instant-acme 0.8.6` / 自研 | 先 `instant-acme`(更活跃、纯 Rust),不满足再退 `acme-lib` |
| Admin API 框架 | axum / poem / 手写 | `axum`(与 tokio 生态一致) |
| 前端形态 | 独立 SPA 部署 / 静态资源内嵌二进制 | 内嵌(`include_dir`),单文件部署 |
| 配置格式 | YAML / TOML | YAML(延续既有 `conf.yaml` 习惯,注释友好) |
| 缓存后端 | 仅内存 / 内存+磁盘 | 首版内存(带字节预算 + LRU),磁盘列为后续 |
| worker 线程怎么分给多个监听口 | pingora 默认的每口各 `threads` / 总预算均分 / 总预算 + 按口点名 | **已定:总预算 + 按口点名**(2026-12-28)。`server.threads` 是所有 listener 加起来的预算,`listen[].threads` 点名某一口拿几个(显式值先从预算扣掉,余下的摊给没写的口,每人保底 1);线程不跨口漂移,所以「`:80` 只做 `redirect_https` 给 1、`:443` 拿剩下全部」是有效分配而均分不是。`check` 拿真实线程总数比 CPU 配额(容器里那是配额不是宿主核数)并 warn,见 [WORKLOG.md](WORKLOG.md) 6.52 与 6.53 |
| 默认限速 | 关(现状)/ 默认 `rate: 50/s, burst: 100, key: client_ip` | **已定:关**。`limits` 未配就是没有 per-IP 防御,这是选择不是漏:默认值会误伤合法重客户端(打包机、健康检查打点),而误伤的表现是 503,比被攻击更难查;nginx 的 `limit_req`/`limit_conn` 默认也关。对外站点按站点显式配,见 [WORKLOG.md](WORKLOG.md) 6.48 |
| 路径匹配与归一化的边界 | 维持「归一化 + 解码后匹配」/ 再往 nginx 的那套靠 | **待专门处理**(2026-12-28 记)。前置那条已清:h2 归一化丢 `:authority` 的修复已部署上部署机,真机读数 h2 `//` 404 → 200、`//admin` 两边一致(见 [WORKLOG.md](WORKLOG.md) 6.57);口径先定死:内部一律归一化(匹配、文件映射、回源、缓存键读同一份),原始拼写只留在访问日志的 `raw_target` 一格,`$request_uri` 与 nginx 同名变量的差别写进 `docs/04`(见 [WORKLOG.md](WORKLOG.md) 6.65)。剩下的「哪些写法算同一条路径、兜底站点该不该接住它们」等线上攒到真实样本再定,不预先加规则。**观察通道已经有了**(2026-12-31 核对,所以这一条不缺工时也不缺字段):`hostmatch=` 那一格区分 `name` / `catchall` / `-`(6.143 加的),`raw_target=` 只在归一化改过目标时才写 —— 要捞「被兜底站点接住的怪写法」,就是访问日志里先 `grep 'hostmatch=catchall'` 再筛带 `raw_target=` 的行。(先前一轮说过「访问行分不出站点内 miss 与 catchall 兜住」,那句是错的,`hostmatch` 正是这件事,已作废。) |
| 部署机上要不要按口点名线程数 | 维持 `server.threads: 4` 两口平分 / `web: 1` + `web-tls: 3` | **已定:`web: 1` + `web-tls: 3`**(2026-12-31 用户已改)。部署机 `/etc/orbweb/orbweb.yaml` 实测:`server.threads: 4`、`listen[web].threads: 1`(整站只答 301 与 ACME challenge)、`listen[web-tls].threads: 3`;配置文件改于 00:19,在跑的那个进程 02:53 才起来,所以这份分配是生效的 —— 运行时 `ps -T` 数到 4 条 `Pingora HTTP Pr` 工作线程,与预算 4 一致 |
| 交接审查查出的三处 | 都改 / 只修 unix 管理口 / 只写进文档 | **①②③ 都改了**(①② 2026-12-28,方案见 [WORKLOG.md](WORKLOG.md) 6.59、落地与实测见 6.60;③ 2026-12-29 随 C2 一起做,见 6.89)。① `unix:` 管理口与 TCP 走同一套「等名字空出来」的逻辑(`admin::bind_waiting_unix`,顺带把 EADDRINUSE 的两种成因分开:留下的空文件删掉重绑、有人在听才等),TCP 侧的轮询也从 500ms 压到 100ms;② 发 `SIGQUIT` 之前预检三条(父目录存在且可写、路径 ≤107 字节、同名不能是普通文件),那一枪还改成等「自己的接收端真的绑上」—— 判据是那个名字的 inode 换了,`connect()` 探不得(接收端只 accept 一次,探一下就把交接那条连接吃掉)。另加两件:交接互斥锁 `<upgrade_sock>.lock`(第二个 `--upgrade` 在开枪之前就被拒)、`/status` 的 `handover` 阶段耗时。**③ 已做**(2026-12-29,6.89):新增 `server.shutdown_drain`(默认 `2s`),`onexit` 的排空窗口与 `ServerConf.graceful_shutdown_timeout_seconds` 用它同一个值,不再一个 15s 一个 5s |
| OCSP stapling | 做 / 不做 | **已定:不做**。Let's Encrypt 2025-08-06 关掉了 OCSP 服务,2025-05-07 起签发的证书里连 OCSP URL 都不写了 —— 本机那张 `backrun.cn` 的 AIA 只剩 `CA Issuers - URI:http://ye2.i.lencr.org/`,没有 OCSP URL,叶子也没有 CRL DP。没有可取的答案,也就没有可 stapling 的东西;Web PKI 的撤销信息现在由客户端取 CRL,不是服务端握手层的事 |


## 当前未收口的问题(2026-12-29 记)

### 已定方向、待做

| # | 问题 | 口径与下一步 |
| --- | --- | --- |
| 1 | 站点 `rust-doc` 的 `server_names` 里还留着 apex `rust-doc.com`,而它没有证书也没有 A 记录:每次启动/reload 一条 `no certificate for rust-doc.com` | **已做**(2026-12-29 21:18)。部署机 `conf.d/` 下那份站点配置里删掉那一项(备份到 `conf.d` 之外的一个备份目录,后缀带时分)→ `check` 通过(9 站点/4 上游/2 监听口)→ `reload` 应用「configuration 2,7 site(s)」。实测:reload 之后那条警告 **0 条**(改前 24 小时 19 条);`www` 仍 `CN=www.rust-doc.com`、`200 9318B`;明文口 `Host: rust-doc.com` → **404**,与任意未知 Host 同路。**订正一个错判**:`SNI=rust-doc.com` 改前改后都是 `alert 40 handshake failure` —— 没有可发的证书就发不出证书,去掉名字消掉的是「站点表声称一个它终结不了的名字」和那条启动警告,不是握手失败本身 |
| 2 | `slow` 阈值把 `/logs/stream` 这类长连接记成慢请求(24 小时 38 条 `slow` 里含 SSE) | **已做**(提交 `4e644c7`,12-29 05:32;本轮在真机坐实)。`src/proxy.rs:1412-1433`(`status != 101 && !streaming`):`101` 与 `text/event-stream` 都不进慢请求的再打一份 —— `total_ms` 是这条流的寿命而不是哪一步慢;无长度的 chunked 下载仍然算慢。`tmp/logs_check.sh` 钉了两条(`has "the slow event-stream was served and logged"` / `hasnt "but it is not re-logged at WARN"`)。线上(阈值 `access_log.slow: 500ms`,二进制 `b61bd493…`):打开 `/logs/stream` 3.5 秒再关 → 访问行 `200 … rt=3.457`,**`slow` 行 0 条**;本进程 20:31 起来之后 `slow` 累计 **0 条** |
| 3 | `systemctl restart` 实测 15.24 秒停机:pingora 的 `GracefulTerminate` 是**无条件睡满 `server.grace_period`**(默认 15 s),而 systemd 的 restart 是 stop 再 start,等待全变成停机 | **C2 已做**(2026-12-29,见 [WORKLOG.md](WORKLOG.md) 6.89 与 [docs/16](docs/16-restart-semantics.md) §6):grace 改成条件等(在途计数归零就走,`101`/`text/event-stream` 不计入),本地实测空闲停机 6s→0.06s、还剩 3s 的在途请求收全、`grace_period: 2s` 配 6s 传输到点被切。**已部署**(2026-12-29 22:01,见 6.90):线上 `grace_period` 调到 `5s` 并显式写出 `shutdown_drain: 2s`,`systemctl restart` **15.24s → 0.23s**(stop 只 40 ms),两步交接 50s → 20.6s。**A 已做**(2026-12-29,换了形状,见 [WORKLOG.md](WORKLOG.md) 6.91 与 [docs/16](docs/16-restart-semantics.md) §8):原方案「`run` 自己判定有活着的旧进程就交接」对 `systemctl restart` 不成立(systemd 串行 stop→start,老进程没退净新进程不会被启动),改成 **socket activation** —— 监听 socket 由 `deploy/orbweb.socket` 持有,orbweb 拿继承的 fd 直接 accept,端口全程不关;部署机复测 `systemctl restart` 全程 0.21–0.27 s、443/80 各 **0 次 `ConnectionRefused`**(改前 7 次),空窗里那条连接改成排队最慢 0.54 s。**停机窗口里被切的连接也已清零**(2026-12-29,见 [WORKLOG.md](WORKLOG.md) 6.92 与 [docs/16](docs/16-restart-semantics.md) §9):原来记的「每口 1 次」是采样太粗,密探测之下每次 restart 有 9 条已接手的连接被切,现在 10 轮 restart 0 条、访问日志 0 条 5xx。剩下:紧急立即停 `SIGINT`(docs/16 §4-D)只写文档不改进 unit;E 跨进程会话另议;已经服务过一次、正闲着的 keepalive 连接在停机时仍当场关掉(设计如此,docs/16 §9.4)|
| 4 | 日志收尾窗口与 pingora 每 runtime 的 `graceful_shutdown_timeout_seconds`(默认 5 s)不匹配,超了 abort —— 就是上面 3 的 C/D 项要一起算的账 | **已做**(2026-12-29,见 [WORKLOG.md](WORKLOG.md) 6.89)。新增 `server.shutdown_drain`(默认 `2s`)**同时**喂 `onexit::ExitService` 与 `ServerConf.graceful_shutdown_timeout_seconds`,两个定时器是同一个数,不再一个 15s 一个 5s;它也不再与 `grace_period` 共用,缩 grace 不会把日志排空一起缩掉 |
| 5 | **静态热路径每请求一次 `spawn_blocking`,容器里吞吐掉到 1/4**(P1,`src/proxy.rs::static_io`,`ef5631e` 12-28 引入)—— **已修**(2026-12-30,按实测读耗时选路,过程见 WORKLOG 6.106;残留见「已知未修的小问题」最后两条) | 4 KiB 热文件 keepalive 那一格,同一台 10 核容器、同一份夹具、同一个二进制:**走阻塞池 25 759 / 26 016 RPS、133 线程、RSS 99.8 MiB;把那一跳放回 worker 107 687 RPS、32 线程、RSS 60.5 MiB**(同轮 nginx 117 640)。线程直方图说清是谁:负载下 103 个线程名 `Pingora HTTP Pr`(那个 runtime 的 tokio 阻塞池),空闲时总共才 7 个。64 槽闸门 + tokio 默认 512 的阻塞池上限意味着**线程数随 I/O 延迟长,不随 CPU 长**,慢文件系统(NFS/网络盘)上更难看。两条出路要选一条并配测量:①小文件(如 ≤1 MiB)整条路径留在 worker,大文件才进池 —— 与 nginx 同口径,代价是慢盘上会占住 worker;②保留这一跳,但把 `max_blocking_threads` 收到与 CPU 相称,并让"排队中"可见(指标里现在只有 `static_io_rejected`/`static_io_cancelled`)。定这条之前先补一个 A/B:同一份夹具在**慢盘**上跑一遍,否则「①会不会在 NFS 上把 worker 全占住」只是推测。过程见 [WORKLOG.md](WORKLOG.md) 6.104。**慢盘 A/B 已跑(2027-01-01,6.158)**:自适应在两档注入延迟上都落在池那一臂并与池齐平(<1%),一律就地做只剩 1/3.2 与 1/7.1 —— **出路①就此排除**,出路②里「收紧 `max_blocking_threads`」也没有证据(64 槽在 50 并发下从未挡过一发,`static_io_rejected` 全程 0),阈值不动。 |

| 6 | **`first_request` 恒为 `true`:`65686ff` 那一对分支只剩一条**(P3,`vendor/pingora-proxy/src/lib.rs:1662`) | 判定用 `prev_user_ctx.is_none()`,而 `user_context` 只有 `HttpPersistentSettings::apply_to_session` 会填,前提是 `ProxyHandler::persist_connection_context` 返回 `Some` —— orbweb 没实现它(默认 `None`,h2 会话连该字段都没有),于是走到 `await_drop` 的连接一律走 `FIRST_REQUEST_SETTLE = 250ms`。**评审最初推断「闲着的 keepalive 不再当场退役、每次停机多付 250ms」,实测推翻了**:停在 keepalive 上没在出请求的连接根本不经过 `await_drop`(在 `read_request` 里被广播直接丢),容器实测 `grace_period: 6s` 下挂着一条空闲 keepalive 停机 **0.02 s**,夹具 `tmp/shutdown_check.sh` **13 条全过**;广播那一刻正在出请求的连接照旧 200(0.24 s)。剩下的只是「第 N 条也享受 250 ms 宽容」,方向对客户端有利。**判据已恢复**(2026-12-30):`src/proxy.rs` 实现了 `persist_connection_context`(挂一个不读值的标记),pingora 的 `first_request` 从此只在「这条连接真的还没服务过请求」时为真;**2026-12-31 问过:待定(要不要为这件 P3 动 vendor)。** h2 仍漏(h2 不调这个钩子,流不是连接),那是 pingora 的限制。`tmp/shutdown_check.sh` 13 条全过:闲着的 keepalive 停机 0.05 s,广播之后才到的第一个请求照旧被服务且沉降窗口仍在(0.22 s)。**已补**(2027-01-01,6.157):`the_second_request_on_a_connection_is_not_a_first_request` 走真实 duplex 流(答完一发 → `ReusedHttpStream::consume()` → `apply_to_session` → 广播 → 再走 `process_new_http`),带标记那一臂 < 50 ms 被丢,把 `user_context` 取走那一臂撑满 250 ms —— 判定确实来自上一条请求留下的连接上下文 |
| 7 | **下行 h2c:明文监听口收不收 h2**(P3,`src/main.rs:769-780` 没设 `HttpServerOptions.h2c`) | **已定:不开**(2026-12-31;三笔账与协商实测见 [docs/04](docs/04-features.md)「下行 h2c 为什么不开」)。页面那一半早已修完(明文口显示 `h1`),实测明文口收 h2 预置回 `HTTP/1.1 400`。**前置的第一条已做掉(2027-01-01,6.156)**:pingora 的判定是 `try_peek(24)` = `read_exact().await` + `rewind`(`vendor/pingora-core/src/protocols/l4/stream.rs:746-752`),本来这一层没有超时,而 `downstream_header_timeout` 装在它之后的会话上 —— 现在 peek 那一跳吃同一个期限(`vendor/pingora-core/src/apps/mod.rs` 的 `h2_preface_arrived`,5 条单测钉住),期限到点直接结束连接。**「连上不作声会一直挂着」那句是错的,已实测**:夹具把期限设成 5 s 时,h2c 关着 5.01 s 被切、开着且 peek 有期限 5.00 s 被切、peek 没有期限才真的不等。剩下的前置(访问行 `proto`、clientsim 第 17 条与 `grpc_check` 的 400 断言、`protocolOf`、协商表)在 [docs/04](docs/04-features.md)。上行那一半另立第 9 条。 |
| 8 | **`ReloadableTable::swap` 在原子发布之后仍钉着第 0 代站点表**(P3,`src/reload.rs:43/79/93/1170`,`b8d50fb` 留下的旧字段) | `swap` 只在 `ReloadableTable::new` 里 `from_pointee` 填一次,绑过 runtime 之后 `load()` 永远走 runtime 分支,全仓再无 `swap.store` —— 于是第一次 reload 之后第 0 代 `SiteTable`(编译好的 `RouteTree`、全部 `Regex`、每个 location 的 `StaticSite` 及其 `resolve_cache`/`header_cache`)被 `swap` 的 `Arc` 永久持有,每个监听口一份,进程寿命内不释放。功能没坏(没有读者会读到旧表),但它是「同一份状态两个来源」的隐患:以后谁再加一个 `swap` 读者,读到的就是第 0 代。**已修**(2026-12-30):`swap` 改成 `ArcSwapOption`,`Reload::new` 在把每一个监听口绑到 runtime **之后**才 `store(None)`(在那之前 `load()` 还要靠它兜底),于是启动那一代表只剩发布出去的 runtime 代持有。单测 `the_listener_does_not_pin_the_start_up_table` 用 `Arc::strong_count` 钉住:修前 3(自己 + 那一代 + 手上引用),修后 2 |
| 9 | **上行 h2c:明文后端走 h2**(已做,2027-01-01,WORKLOG 6.155) | 口径按拍板落地:**`tls: false` + `h2: true` 直接生效并 warn,不加新键**。`src/pool.rs::upstream_alpn` 按 `(tls, h2)` 给 `ALPN::H2H1`(min 1,后端可退回 h1)/ `ALPN::H2`(min 2,正是 pingora 对明文连接要的开关)/ `ALPN::H1`;明文那条是**预置知识,不协商也不回退**,后端不讲 h2 就是 502。`src/config.rs` 为这一格出一条告警(预置知识、无退路、明文里后端不可信 → 只在受控网段用)。后端页「协议」列分得出两种语义(`h2 + h1(ALPN)` / `h2c(预置知识)`),「改协议」的话也分开写。验:单测两条(版本号映射、告警只落在这一格)+ `tmp/grpc_check.sh` 整套 gRPC 用例走明文 h2c + `tmp/h2_check.sh` 钉住「h1-only 后端配 `h2: true` 必须失败、`h2: false` 照常 200」。文档 `docs/01`/`03`/`04`/`06`/`11`/`13` 同步 |

### 已知未修的小问题

已修完、不再占篇幅的(逐条见 WORKLOG 6.95、6.100–6.102):`run --test` 多打一行 last-good 报错、相对路径基准统一到「所在文件」、校验探针报错点名一个已删除的文件名、last-good 旧代不回收、fd 交接的对端认证(`0600` + 两端 `SO_PEERCRED` + 非阻塞带期限读)、前手被冻住时 `--upgrade` 那句没信息量的报错(没挂,是报错读不出原因)。两项限制也做完了:`server.max_request_header_size`(6.130)与 `server.max_request_headers`(6.134),超限边缘回 431 并留访问行。

- **同一状态码的 ERROR 一个窗口只有一行**(设计如此):`vendor/pingora-proxy` 的 `log_window` 按 `proxy-final:<status>` 合并,计数搭在下一行上;逐发的凭据是访问行的 `err=`(`clientsim/README.md` 已把它写成断言口径)。
- **静态选路的两个阈值**(就地做 ≤ 25 µs、走门禁 ≥ 250 µs)定在容器热页缓存(每发 12-16 µs)与宿主 bind 挂载(112 µs)那一对上;2027-01-01 又往慢的一头补了两档注入延迟(每发约 900 µs 与约 6.4 ms),自适应在两档上都与阻塞池齐平,而一律就地做分别只剩 1/3.2 与 1/7.1 —— 两条边卡在交叉点两侧,**不用动**(数字与夹具:`src/proxy.rs::route_static_io` 的表、`tmp/static_slow_ab.sh`、WORKLOG 6.158)。真 NFS / 真网络盘仍未量:注入的垫片只有固定延迟,没有抖动与属性缓存的差别。
- `orbweb_log_dropped_total{reason="disk"}` **按事件计数,一次最多丢一整块 ≤64 KiB 缓冲**;盘满恢复后拿它对账会看到个位数而实际丢了几百行。已按「失败事件次数」的口径写 docs/10。
- `server.log_flush` 只是写线程空闲时的唤醒节拍,**没有 nginx `buffer=… flush=…` 的缓冲上限语义**(每轮排空后无条件 `flush_all`);文档已按事实订正。真要那语义得让 flush 只在「本轮确实排空且不在饱和」时发生,并复测 `logged` 那一格。
- `vendor/pingora-core/src/protocols/tls/rustls/server.rs:104` 那句 `TLS shutdown failed` 没开日志窗:当前只编 `openssl` feature,该路径不编译,先不动。
- ~~管理口那几条**需要凭据才会到**的 `refused`(写配置被拒)没开窗~~ **已开窗**(2026-12-31,见 [WORKLOG.md](WORKLOG.md) 6.150):`apply_config`、单站点写、`PUT /config`、`POST /certs/issue` 四处改成「每事件 `debug` + 键 `admin:refused:<路由模板>` 一分钟一条」。模板是调用点写的字面量(七个:`PUT /config`、`POST /reload`、`PUT /sites/*`、`PUT /sites/*/enabled`、`DELETE /sites/*`、`PUT /upstreams/*/servers`、`POST /certs/issue`),**不是**日志里那个 `what` —— 后者由 `format!("PUT /sites/{name}")` 拼出,带 URL 里的资源名,进键就等于让调用方决定键数(见 [WORKLOG.md](WORKLOG.md) 6.153)。开窗的根据:被拒的全文在 HTTP 响应体里、每事件那条照旧进 `debug`。**注意审计行不记被拒的尝试**(`Applier::record` 要拿已花掉的版本号,只看得见被接受的改动)。
- **管理口不参与 fd 交接**,socket activation 也没把它接进去(`deploy/orbweb.socket` 只管 80/443):普通 restart 之后要重登,空窗是 restart 本身那 0.2 s 量级。管理会话只在进程内存里,跨进程会话是独立议题,未排期。
- **gRPC 两条回源路都过(2027-01-01,6.155)**:TLS 后端走 ALPN `h2,h1`,明文后端走 **h2c 预置知识**(`h2: true` + `tls: false`,不协商也不回退,`check` 为这一格告警)—— 没有动 vendor,pingora 的连接器本来就支持(`connectors/http/v2.rs:360-374`,按 `PeerOptions.alpn` 的最小版本 = 2 对明文连接直接上 h2c)。`h2: false` 配 gRPC 仍是**静默损坏**(h1 的 trailer pingora 不读,`grpc-status` 丢了,客户端分不清成败)。已写进 docs/01 与 docs/03。
- **明文监听口不收 h2c**(`HttpServerOptions.h2c` 没开,实测回 `HTTP/1.1 400`):**已定不开**;前置的第一条(peek 那一跳的期限)已在 6.156 做掉并量了数,剩下的前置与三笔账见未收口第 7 条与 [docs/04](docs/04-features.md)。
- 已推历史里 `WORKLOG.md` 的本地私有信息(主机别名、公网地址、账号目录)清不掉 —— tip 上的行已换成 RFC 5737 文档段,历史与别人的 clone 只能靠新行守住(AGENTS.md 第 8 条)。

## 里程碑

状态表与 [docs/11-roadmap.md](docs/11-roadmap.md) 逐项一致,改状态改这里。M1 那三条「已知限制」(不走 ACME 的名字没有放证入口、`least_conn` 只是近似、fd 继承只在 Linux)都已过去或并入 docs/11 的「已知限制」表,这里不再重复。

| 里程碑 | 内容 | 退出标准 | 状态 |
| --- | --- | --- | --- |
| M1 | MVP:静态配置多站点反向代理 | 多站点 + TLS + LB + 健康检查,配置错误可 `check` 出来 | **已完成**,清单与验证记录见 [docs/11-roadmap.md](docs/11-roadmap.md) 的 M1 一节 |
| M2 | nginx 基础功能 | nginx 常用指令集覆盖,热加载与零停机升级通过打流验证 | **已完成**(压缩按计划先不做,后来补上了,见 [docs/11-roadmap.md](docs/11-roadmap.md) 的 M2 一节与 `tmp/m2_check.sh`);热加载已打流验证,零停机升级已在 Linux 容器与部署机上打流验证(`tmp/upgrade_check.sh` 55 项,见 [WORKLOG.md](WORKLOG.md) 6.2、6.3、6.7 与 6.8) |
| M3 | 动态配置 + Admin API | 不 reload 改站点/后端并生效,变更可回滚 | **已完成**:站点级改动、乐观锁(含「磁盘上有一次没应用的编辑」那道闸)、审计、回滚、后端摘除/恢复已过 `tmp/m3_check.sh`(238 项),purge 已过 `tmp/cache_check.sh`(77 项);新增 upstream 仍是结构性变更,要 `--upgrade` |
| M4 | ACME | pebble 全链路通过,真实域名签发+自动续期 | **pebble 全链路已过**(`tmp/acme_check.sh` 66 项 + `tmp/dns01_check.sh` 32 项,首次签发手动触发);**真实域名签发已过**两次(生产 LE,一次穿过 Cloudflare、一次 `backrun.cn` 直连,见 [WORKLOG.md](WORKLOG.md) 6.3);自动续期待窗口打开(预置进来的证到期前 30 天;orbweb 自己签的那张 2027-02-22 进窗口) |
| M5 | Web UI + 可观测性 | 浏览器完成建站→签发→看指标全流程 | **已完成**:页面内嵌在 admin 口的 `/ui/`,浏览器走通「输口令登录换会话 cookie → 新建站点 → 校验 → 写回 → 立刻生效 → 登出」(只读角色那一套后来删了,现在是单账号 + 口令);可观测性 61 项(`tmp/metrics_check.sh`),日志实时流 105 项(`tmp/logs_check.sh`),指标图已做(浏览器里对着 127/s 的流量验过四张图与窗口/筛选/暂停),签发本身仍要人点第一次 |


## 代码结构(M5)

:::tree
orbweb/
├── Cargo.toml            # pingora 0.9 [lb, openssl, time, cache];feature `ui`(默认开)= 内嵌页面
├── build.rs              # 带 UI 的默认 feature 要求 web/dist 非空,缺了就编译失败(不是建空目录糊过去)
├── TODO.md
├── conf/
│   ├── orbweb.yaml       # 入口配置:server + listen + 本地站点
│   ├── conf.d/example.yaml  # 示例站点/后端池(include 进来)
│   └── certs/example.{crt,key}  # 自签示例证书(30 天,仅测试)
├── web/                  # 管理页面(React 19 + antd 6 + vite,pnpm);产物 web/dist 不入库
│   ├── src/api/          # 唯一的 HTTP 出口(orbweb 没有 `/api` 前缀,信封是状态码 + `{"error"}`)
│   ├── src/pages/        # 概览 / 站点列表 / 站点编辑器 / 后端 / 证书 / 配置
│   └── src/components/   # diff 预览、YAML 编辑器、查询状态、新建站点表单
└── src/
    ├── main.rs           # CLI: run / check / reload;ServerConf 映射;按 listener 建服务;维护服务
    ├── config.rs         # 配置模型 + include 合并 + 静态校验(含 rewrite/limits/auth 规则)
    ├── configdocs.rs     # 由配置模型与 docs/03 生成管理页的「配置说明」
    ├── aiproxy.rs        # `ai_proxy` 的闸门、凭据替换、前缀映射与由 `base_url` 编译的回源池
    ├── dns.rs            # 域名后端:解析、每 60 s 刷新、失败用上一批地址
    ├── live.rs           # 进程内日志环形缓冲与广播(按 kind 分,`/logs` 与 SSE 读它)
    ├── session.rs        # 管理页的会话表与 CSRF(cookie 不落盘)
    ├── socket_activation.rs  # 从 systemd 继承的监听 fd(socket activation)
    ├── fswatch.rs        # 配置目录的文件系统事件(Linux inotify;其余平台靠轮询兜底)
    ├── filecache.rs      # `server.file_cache` 的小文件字节缓存
    ├── onexit.rs         # 退出排空窗口(`server.shutdown_drain`)
    ├── router.rs         # SiteTable(Host 匹配)+ location 优先级 + 头改写表 + rewrite 编译
    ├── pool.rs           # 后端池:LB 算法、主动/被动健康、运行时换集合、后台服务
    ├── tls.rs            # CertStore + SniSelector:逐连接按 SNI 选证,热替换
    ├── acme.rs           # ACME 账户、下单、HTTP-01 challenge 表、续期循环与退避
    ├── access.rs         # allow/deny 网络匹配 + htpasswd(明文/bcrypt)Basic Auth
    ├── limits.rs         # 令牌桶限速 + 并发槽位(Permit 随请求上下线)
    ├── logging.rs        # 访问日志行(text/JSON)、日志文件表、1s flush、轮转 reopen
    ├── logger.rs         # error log 的级别开关:原子阈值 + `RUST_LOG` 指令解析
    ├── metrics.rs        # Prometheus 文本:计数器挂在服务对象上,抓取时渲染
    ├── staticfile.rs     # root/alias 决策、条件请求、Range、autoindex
    ├── cache.rs          # 响应缓存:pingora Storage 实现、字节预算 + LRU、Cache-Control 准入
    ├── reload.rs         # Applier:校验→换表、结构指纹、版本与历史、文件指纹;SIGHUP/watcher
    ├── edit.rs           # 条目级 YAML 编辑:只替换那一个条目占的那几行
    ├── admin.rs          # Admin API:token、ETag/If-Match、审计、状态视图、证书与日志级别(axum)
    ├── ui.rs             # `web/dist` 编进二进制后的资源查找(SPA 回退、哈希资源长缓存)
    └── proxy.rs          # ProxyHttp:challenge→准入(ACL/Auth/限速)→ 路由 → rewrite → 静态/上游 → 日志
:::

端到端检查(自带 fixture,跑完自清理):

```sh
./tmp/m2_check.sh # 327 项断言,约 90s
./tmp/cache_check.sh                              # 响应缓存与压缩 173 项断言,约 30s
./tmp/h2_check.sh                                 # 后端 HTTP/2:回源这一跳 20 项断言,约 20s
./tmp/watch_check.sh                              # 配置 watcher 32 项断言,约 70s
./tmp/logs_check.sh                               # 访问/错误日志、SSE 续传与阈值筛选 105 项断言,约 60s
./tmp/shutdown_check.sh                           # 停机语义与优雅退出 13 项断言,约 60s
clientsim/harness.sh                              # 裸 h1/h2 客户端 + 可控源站的协议侧夹具(可只跑指定编号)
./tmp/m3_check.sh                                 # Admin API、浏览器登录、站点启停与「页面挂在自己的站点后面」353 项断言,约 3 分钟
./tmp/metrics_check.sh                            # /metrics、/readyz、日志级别 61 项断言,约 10s
./tmp/acme_check.sh                               # ACME 签发、续期与共用状态目录 66 项断言,约 130s(要 pebble + challtestsrv)
```

常用命令:

```sh
cargo run -- check -c conf/orbweb.yaml          # 校验配置,一次性列出所有错误
cargo run -- run   -c conf/orbweb.yaml          # 启动(RUST_LOG=info 看访问日志)
cargo run -- run   -c conf/orbweb.yaml --test   # 绑定端口后退出,升级前预检
cargo run -- run   -c conf/orbweb.yaml --upgrade # 从旧进程接管监听 fd
```

## 环境备注

- 每次 `cargo` 都会打印 `failed to auto-clean cache data … Permission denied`:全局 registry 里有 3 个 root 属主的旧目录(`num-bigint-0.4.6`、`num-integer-0.1.46`、`yansi-1.0.1`)挡住了 cargo 的缓存 GC。只是警告,不影响构建;彻底消掉需要 `sudo chown -R "$(whoami)" ~/.cargo/registry/src`。
