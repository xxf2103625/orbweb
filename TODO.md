# orbweb — TODO

基于 [pingora](https://crates.io/crates/pingora) 的 nginx 类高性能反向代理:多站点动态配置 + nginx 基础功能,进阶支持 ACME 证书自动签发/续期与 Web 配置管理。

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

## 1. MVP:静态配置多站点反向代理(M1,已完成)

- [x] 工程骨架:`Server` + `http_proxy_service`,`daemon` / `pid_file` / `threads` / `upgrade_sock` / `error_log` / `grace_period` 由 `orbweb.yaml` 的 `server` 段映射到 `ServerConf`
- [x] 配置模型(YAML):`server` + `listen` + `upstreams` + `sites`;主配置 `conf/orbweb.yaml` + `include: conf.d`(目录按文件名排序合并,递归 include,重名即报错)
- [x] `listen` 定义:`id` + `addr` + 可选 `tls{cert,key,h2}`;站点用 `listen: [id]` 绑定监听口,`default_site: true` 兜底未匹配 Host
- [x] 站点匹配:`server_names` 精确 / 通配 `*.example.com` / 正则 `~^api\.`;Host 归一化(小写、去端口、去尾点);TLS 握手按 SNI 选证书(精确名 → 通配名 → listener 自带的默认证书),见 [docs/08-tls-acme.md](docs/08-tls-acme.md)
- [x] `location` 匹配:`exact` > `prefix_stop`(`^~`) > `regex`(声明顺序) > 最长 `prefix`,与 nginx 一致;热加载编译成前缀树(`RouteTree`),每请求走一遍路径就判完四档,代价与 location 条数无关,`regex` 那档先被它的字面前缀挡一道;`check` 报出永远走不到的 location(同一条 `path` 被两条前缀类抢、`prefix_stop` 盖住整条 pattern)
- [x] upstream:`servers`(字符串或 `{addr, weight}`)+ `round_robin` / `random` / `ip_hash`;前两者尊重 `weight`(1:2 权重实测 10:20 分配)
- [x] 健康检查:主动 `tcp`/`http`(path、host、interval、fall、rise、port、tls/sni)+ 被动(连续 `fall` 次连接失败摘除 `fail_timeout`,收到响应即恢复);实测摘除与恢复均生效
- [x] 超时:`connect/read/write timeout` 每 upstream 可配;默认流式转发不缓冲整包。`max_body_size` 未做 → 见第 2 节
- [x] 头处理:`X-Forwarded-For` 追加(保留既有链)、`X-Forwarded-Proto/Host`、`host_rewrite`、`request_headers`/`append_request_headers`/`clear_request_headers`、`response_headers`/`clear_response_headers`;hop-by-hop 清理由 pingora 负责
- [x] WebSocket / HTTP Upgrade 透传(实测 101 切换 + 双向消息往返)
- [x] 访问日志:按站点开关(`access_log`),结构化单行(listener/client/site/location/请求行/status/upstream/backend/耗时/字节/尝试次数/错误)。格式可配与慢请求阈值未做 → 见第 2 节
- [x] 错误处理:`return`(纯状态码或 `{status, body, content_type}`)、维护模式即 `return: 503`、上游错误映射 502/504/400、无匹配站点 404、未知 Host 走兜底站点

## 1.1 M1 验证记录(已执行)

- `orbweb check`:合法配置输出 listener/upstream/站点路由摘要并退出 0;坏配置一次性输出 9 条错误(缺 key、未知 listen id、path 未以 `/` 开头、未知 upstream、`upstream`+`return` 互斥、正则非法、状态码越界、重名站点)并退出 1
- 24 项 curl 断言全通过:精确匹配优先、`prefix_stop` 压过 regex、最长前缀、通配域名、兜底站点 503、`return` 本地响应、XFF/Proto/Host、`host_rewrite`、请求/响应头改写与清理、POST 体转发、同连接复用、加权分配(1:2)
- 主动健康检查:杀掉权重 2 的后端,2 次失败检查后不再被选中;全部后端挂掉 → 502;恢复后重新参与
- TLS:`https` + ALPN 协商到 HTTP/2,后端看到 `X-Forwarded-Proto: https`,SNI 证书正确
- `ip_hash`:同一客户端 10 次请求固定落同一后端
- 被动健康:无主动检查的 upstream 连续 2 次连接失败后 `marked down for 3s`,期间请求全部 200
- WebSocket:经代理 101 升级并双向收发
- 待补 → 已在 M2 补齐:`max_body_size`、访问日志格式/慢请求阈值见 2.1;零停机升级受平台限制见 2.1

## 1.1b 第 1 轮代码审查(已修,均已复验)

两个 reviewer 并行审 `proxy.rs`/`pool.rs`/`config.rs`/`router.rs`/`main.rs`,21 项发现,全部落地:

| 发现 | 修法 | 复验结果 |
| --- | --- | --- |
| `Config::load` 里 `warnings` 被解构遮蔽,合并阶段的告警被吞 | 改名 `semantic_warnings` 并 extend | `server:` 写在 conf.d 片段里时告警正常打印 |
| 健康检查忽略 `verify_cert`,自签 TLS 后端被钉成不健康 | 两种探测的 `peer_template.options.verify_cert/verify_hostname` 继承上游配置;http 探测另支持 `sni` | 同一配置修复前 `becomes unhealthy … InvalidCert`,修复后 0 条 |
| `weight`/`return` 里的键名拼写错误被静默接受 | 变体改包一层带 `deny_unknown_fields` 的 struct | `wieght: 5`、`boddy:` 现在直接报错退出 1 |
| 证书路径按 CWD 解析,`include` 按配置文件目录解析 | 合并时 `absolutize(cert/key, 文件目录)` | 绝对路径不变,相对路径跟随配置文件 |
| 两个 listener 同 `addr` 通过 `check`,启动 30 s 后 panic | `validate()` 增加 addr 去重 | 报 `addr 已被其它 listener 使用` |
| 同 listener 两个站点抢同一 `server_name`,后者静默胜出 | `SiteTable::build` 建 `claimed` 表,冲突报错(nginx conflicting server name) | 报 `server name a.local is claimed by both s1 and s3` |
| `--test` 不绑端口也不解析证书 | 新增 `preflight()`:`check` 解析证书,`run --test` 再逐个试绑 | 端口被占时报 `bind 127.0.0.1:8081: Address already in use` |
| IPv6 后端回退 SNI 变成 `"["` | 统一走 `strip_port`;`tls` 无 `sni` 时告警 | 告警可见 |
| 上游 `retries` 被 `server.max_retries` 静默压制 | `validate()` 告警说明两者关系 | `retries: 5` + `max_retries: 2` 触发告警 |
| `max_retries: 0` 导致请求空回复 | `validate()` 报错 + `ServerConf` 侧 `.max(1)` 兜底 | `check` 报「必须 >= 1」 |
| 多行 `X-Forwarded-For` 只保留第一行 | `get_all` 全部拼接后再 insert | 两行 XFF + 客户端 IP 完整到达后端 |
| 全后端被排除时,fallback 选中的后端仍被重试 N 次 | `Ctx.fallback` 标志,fallback 只跑一次 | 单后端挂掉:首请求 `attempts=2`、冷却期内请求 `attempts=1` |
| `ip_hash` 重试反复选中刚失败的后端 | `select_key(ip, attempt)` 用尝试次数扰动 key;删掉形同虚设的 `attempts` 参数 | hash 落在死后端时 4/4 请求 `attempts=2` 且 200 |
| 上游超时映射成 502,下游读超时映射成 400 | 连接/TLS/读/写超时 → 504,下游读超时 → 408 | 只 accept 不响应的后端:`504 in 1.01s`,日志 `err=Upstream ReadTimedout` |
| 上游中途断流时访问日志记 502(客户端实际收到 200) | 日志优先取 `response_written()` 的状态 | — |
| 1xx 响应被当成最终响应(耗时统计与头改写落点错) | `response_filter` 对 1xx 提前返回 | — |
| `host_rewrite`/`return.content_type` 含非 ASCII 时静默丢弃 | `validate()` 用 `HeaderValue::from_str` 预检 | 报 `不是合法的 header 值` |
| 每次选端都 clone 整个后端集合只为取长度 | `Balancer::pool_size()` 直接取 `Arc<BTreeSet>` 长度 | — |
| include 合并顺序与文档相反(LIFO) | `VecDeque::pop_front` | — |
| 某个文件解析失败时附带一堆「no `listen` endpoint」噪音 | 读/解析/include 失败直接返回该文件的错误 | 输出只剩真正的错误行 |
| `error_log` 前台模式无效却无提示 | 启动时告警 | 示例配置启动即提示 |

## 1.2 已知限制(M1)

- 一个 listener 一张默认证书 + 按 SNI 换证已实现,ACME 也已能往仓库里放证(M4);但**不走 ACME 的域名没有放证入口** —— 自购证书只能配成 listener 的默认证书,通配符要 DNS-01
- `least_conn` 不可用(pingora 0.9 未提供),用加权 `random` 近似;真要精确再做 `BackendSelection`
- 配置热加载已可用(`SIGHUP` / `orbweb reload`),但改 listener 地址、加 listener、加 upstream 仍需 `run --upgrade` 重启进程
- 零停机升级依赖 pingora 的 fd 继承,**仅 Linux**;开发机上 `--upgrade` 会直接报错退出
- HTTP/3、压缩未开始(第 2 节);限速、Basic Auth、访问控制、静态文件服务、响应缓存已完成

## 2. nginx 基础功能补齐

- [x] `max_body_size`(请求体上限,超限 413;站点级 + location 级,`0` = 不限,location 的 `0` 可解除站点上限)
- [x] 访问日志:格式可配(text / JSON)、慢请求阈值、按站点分文件、1s 定时 flush;站点只写 `file` 时其余字段沿用 `server.access_log`
- [x] `rewrite`(`rewrite: /to` 内部重写并重匹配,保留客户端 query,目标以 `?` 结尾则丢弃;`{to, status}` 外部跳转,默认 302;目标里的 `$host` 是规范化主机名(小写、去端口);链路上限 10 跳,超出按 nginx 回 500)
- [x] 静态文件服务:`root`/`alias`、`index`、`autoindex`、`ETag`/`Last-Modified`/`If-None-Match`/`If-Modified-Since`/`If-Range`、`Range`(206/416)、目录先补斜杠 301;location 匹配与文件查找都走解码后的路径;能看不能读的文件回 403
- [x] `redirect_https: true`(站点级):明文连接进来先答 `301 https://$host$request_uri`,TLS 连接照常走 `locations` —— 一个站点挂明文+TLS 两个 listener 就够,不用再拆 `-http`/内容两套、`server_names` 写两遍、`auto_tls` 只能挂明文那半。跳转跑在 `basic_auth`/`access`/location 匹配之前(nginx 的 `return` 也在 access 之前),方法不挑;`listen` 全是 TLS listener 时 `check` warn
- [x] `fallback: /index.html`(`try_files` 的 SPA 那一格):路径没落上任何文件(或目录里没有 `index`)就改发根目录下的入口文件,200 加外壳自己的 `ETag`。排在 `index`/`autoindex` 之后,只试一次不递归;`.`/`..` 那种被拒绝的路径不回落,`POST` 仍 405,目录仍先 301;回落答案不进解析缓存。`check` 校验形状(必须 `/` 开头、不含 `.`/`..`,没有 `root`/`alias` → error)并在入口文件不在时 warn
- [x] 限速:令牌桶 `rate`+`burst`、并发数 `concurrent`,超限状态码与 `Retry-After` 可配;闲置键由后台服务回收
- [x] 访问控制:IP/CIDR `allow`/`deny`(自上而下首次命中)、Basic Auth(htpasswd,明文 + bcrypt)
- [x] 客户端地址:`listen[].real_ip_from` 点名「哪些代理可以替客户端报名」,名单里的对端送来的 `X-Forwarded-For` 从右往左取**第一个不在名单里**的地址;默认空 = 只认套接字对端,客户端自己写的头一概不信。判定一次,`access:`、`key: client_ip` 的桶、`ip_hash` 的键、追加给后端的 XFF、访问日志的 `client` 五处共用
- [x] **响应压缩** `locations[].gzip`(`true`/`false` 或 `{level: 1..=9}`,默认 6):回源响应在发给客户端之前被 gzip,压缩发生在写缓存之前,所以存进去的就是第一个读者拿到的那份字节。缓存键因此多一个 `accept-encoding` 维度(`cache::encoding_class` 写的是**这个客户端能解哪些编码**:`Accept-Encoding` 点名的那串小写、去掉 `q=`、排序去重,没提编码 / 空头 / 带 `*` 都算 `any` —— 而不是「orbweb 会给它压成哪一档」:命中不过压缩器,条目里那份体的编码可能是后端挑的,只按会产的那一档分,就会把后端压的 gzip 发给只写 `br` 的客户端),而压缩器自己写上的 `Vary: Accept-Encoding` 正是被这一维覆盖的字段 —— 不认它,开了 gzip 的 location 一份响应都存不下。`HEAD`/`204`/`304` 不压,后端已压的原样透传,`return` location 上写了是 warn 并在建表时丢掉
- [x] **静态响应的压缩**:`root`/`alias` 的 location 也吃 `gzip:`。旁边有 `<文件>.gz` 就直接发那一份字节(校验符、`Content-Length`、`Range` 按 `.gz` 自己算,`Content-Type` 说明文的文件,零拷贝、不缓冲);没有就当场压 —— 同一个 `ResponseCompressionCtx`,所以头的变化与回源那条一致,`Range` 仍是明文的区间。`Vary: Accept-Encoding` 写在每一份上(包括没压的那一份),判据是 orbweb 自己那份 `staticfile::compressible`,与压缩器的私有门槛同一条线(同一份 MIME 名单、同样 20 字节、名字带 `zip` 不压);压缩器嫌短的片段原样发,不会被空转的编码器吞掉。`autoindex` 的列表也压
- [x] **brotli 与 zstd(`locations[].brotli` / `zstd`)**:形状与 `gzip:` 一样(`true` 取默认档,映射形式设级别,brotli 1..=11 默认 4、zstd 1..=22 默认 3,`level: 0` 是 error —— 关掉它是 `false` 的活),回源与静态都吃。关键不是把压缩器的另外两档从 0 抬起来(那只是一行 `adjust_algorithm_level`),而是**谁挑编码**:pingora 用 `Accept-Encoding` 里它认识的第一个编码压,而浏览器一律写 `gzip, deflate, br, zstd` —— 照客户端顺序,`brotli: true` 永远轮不到。所以 `cache::Codings` 定偏好(br > zstd > gzip,取客户端也认的第一档),`offer()` 只在真要改顺序时把那一档挪到最前、喂给压缩器自己那份请求头(发给后端的 `Accept-Encoding` 原样不动,后端自己协商编码不受影响);缓存键的编码维度不按这一档分,按客户端能解的集合分(上一条)。顺带修掉一条老行为:只开 gzip 的 location 上 `Accept-Encoding: br, gzip` 以前「第一个认识的编码压不出来 → 干脆不压」,现在拿 gzip。`.gz` 替身只顶替 gzip 那一档(它说的是 gzip 字节),会被压成 brotli 的客户端拿当场压的 brotli,校验符也是配置文件的不是 `.gz` 的;没有 `.br`/`.zstd` 替身。`describe_gzip_variant` 改名 `describe_variant(header, coding)`,304 说的是这一档的编码而不是写死 gzip。`return` location 上写了这几个键的 warn 现在点名是哪几个键
- [x] **自查修订(压缩变体的三种形状一致)**:同一个变体的 `200`/`HEAD`/`304` 以前说法不一 —— `HEAD` 因为 `gzip_encoder` 里的方法判断拿不到压缩器,于是描述明文那一份(`Content-Length: 100`、强校验符、`Accept-Ranges`),而它的 `GET` 描述压缩那一份(chunked、`W/"..."`);`304` 更糟,压缩器根本不接它(门槛看 `Content-Length` 与 `Content-Type`,304 两个都没有),于是回一个强校验符、不写 `Content-Encoding`,而缓存会拿这些字段去更新存量 —— 等于给 gzip 的 body 换上一身明文的说明。改成:静态那条让 `HEAD` 也过压缩器(它只改头,body 本来就不发),`304` 由 `staticfile::describe_gzip_variant` 补上同样的 `Content-Encoding` 与弱校验符(不补 `Transfer-Encoding`,304 不许带);回源那条保持原样,那里的 `HEAD` 头是后端自己写的。顺带确认:压过的响应 `Accept-Ranges` 被去掉而 `.gz` 直发的留着(区间基准不同),`clear_response_headers: [server]` 与 `response_headers` 在静态 location 上同样说了算,一条连接上 HEAD→GET 框架不乱
- [x] **自查修订第二轮(替身的边界与编码分档)**:四处。(1) `.gz` 替身以前只要 `open` 成功就用,而**目录能 open 成功**、读到一半才失败 —— 那时 `Content-Length` 已经发出去了,客户端拿到一个承诺了长度却没有 body 的响应、连接被掐;现在先 `lstat`,不是普通文件就不当替身存在。(2) 替身是**软链接**时也没人证明过它的目标在根目录里(`decide` 证明的是配置文件点名的那个文件),现在软链接一律不用。(3) 多段区间碰上替身会把信封写成 `Content-Encoding: gzip` 而信封本身是明文,现在这种请求整个发 200(RFC 允许忽略不肯服务的区间)。(4) 目录列表的 `HEAD` 以前把 `end=true` 喂给压缩器,而压缩器见 `end` 就跳过描述阶段,于是 HEAD 描述明文、GET 描述压缩体 —— 正是上一轮刚立的不变量,改成只把 `body.is_empty()` 当 `end`。另外把缓存键的编码维度从「gzip / 不是 gzip」两档改成按编码分档(`gzip`/`br`/`zstd`/`dcb`/`dcz`/不编码):后端自己协商编码时,`Accept-Encoding: zstd, br, gzip` 存下的 zstd 体会被发给一个连编码都没提的客户端(两者同档),实测 `Accept-Encoding: br` 与不给 AE 现在各一条(MISS/HIT 各验一次)
- [x] **brotli 的响应是断的(部署机上才发现)**:部署机上开了 `brotli: true` 之后,`curl --compressed` 一切正常,而 node 与 brotli 参考工具对同一份字节说 `unexpected end of file` / `corrupt input` —— 浏览器会给 `ERR_CONTENT_DECODING_FAILED`。原因在 pingora:`compression::brotli::Compressor::encode(.., end=true)` 收尾调的是 `CompressorWriter::flush()`,那是 `BrotliEncoderOperation::Flush` —— 缓冲里的字节全出来、也对齐到字节边界,但**最后一块没被标成最后一块**,只有 `finish()` 会写那个标记,而它从不被调用。libbrotli 到 EOF 就把已解出的数据交出去,所以 curl 看不出毛病;要求流必须闭合的解码器看得出问题。修法在 orbweb 这一层(`proxy::Encoder::encode`):编码是 brotli 且这一段是最后一段时,在压缩器输出后面补上「空的最后一块」—— `ISLAST` + `ISLASTEMPTY` 两个比特按 LSB 在前写进一个字节,就是 `0x03`;补一个字节让参考工具接受整份流并还原出原文件(实测 162 字节 → 358 字节,md5 一致)。gzip 与 zstd 的压缩器自己写页脚,所以只有这一档要补,补错了反而把好的体弄坏 —— 三个编码各有一条用严格解码器的单测(`brotli::Decompressor` / `flate2::GzDecoder` / `zstd::stream::decode_all`),外加一条「把那个字节去掉就必须解不开」的反向断言,免得以后有人把它删了还算通过。回源与静态两条路径共用这个编码器,harness 里两条各验一次(`m2_check.sh` 用参考工具解)

- [x] **`Server: orbweb`**(自查补齐):`101 Switching Protocols` 也盖 —— 隧道上客户端只看得到这一份头,`is_informational()` 把 101 一起挡在 `response_filter` 的改写之前,于是后端写在握手上的名字(`ws-backend/1.0`,固定测试里加了它)会带满一整条连接;握手仍不吃 `clear_*`/`response_headers`(那是响应的改写)。剩下三张改不到,都发生在钩子跑起来之前,已写进文档:请求头解析不出来(如 `curl https://host:80`)→ pingora 自己写 400 带 `Server: Pingora`;`CONNECT` → pingora 自己写 405(没开 `allow_connect_method_proxying`);管理口上同样的解析失败由 hyper 兜底,那张一个头都不带
- [x] **`Server: orbweb`**:每一个响应都带,回源的响应由此盖掉后端写的(`gunicorn/21.2`),pingora 的错误页由此不再写 `Server: Pingora`(orbweb 侧的 `respond_error` 自己拼那份头),管理口的每个响应(含 `/ui/` 与未匹配的 404)由一层 axum 中间件带上。写在 `clear_response_headers`/`response_headers` **之前**,所以两者仍然说了算:`clear: [server]` 一个都不发,`response_headers: {server: x}` 换成 x
- [x] 响应缓存(内存部分):location 级 `cache`,`pingora-cache` + 自带内存存储(`server.cache.max_bytes` 预算,满了按 LRU 淘汰);准入跟随上游 `Cache-Control`(`s-maxage` 优先、`no-store`/`private`/带 `Authorization` 的请求不存,带 `Vary` 的要 location 用 `cache.vary` 声明了同一批头才存,`no-cache`/`must-revalidate` 存下来但每次回源校验)与 `Expires`(只它一个也按它存,已过期或无法解析则不存),`max_ttl` 封顶,`default_ttl` 兜底,`stale-while-revalidate` 可配(上游 `must-revalidate` 时关闭);请求带 `Cache-Control: no-cache`/`max-age=0` 一律 BYPASS 回源;同键回源由 cache-key 锁合并,等锁上限 1s,过期条目在 stale 窗口内由一个请求后台刷新、其余吃旧 body;`X-Cache: HIT/MISS/STALE/REVALIDATED/BYPASS` 便于排查。未做:磁盘后端(当时 `purge` 接口与 `Vary` 变体键也还没做,现在都有了,见下面两条)
- [x] `stale-if-error`:上游报错(连不上、超时、5xx)时,还在窗口里的过期条目自己顶上去,客户端拿到旧 body 加 `X-Cache: STALE`(带 `Age`)而不是 502。窗口从**过期那一刻**起算;数值是上游 `Cache-Control` 优先、location 的 `cache.stale_if_error` 兜底、再被 `max_ttl` 夹住。顺带补齐 RFC 9111 §4.2.4 与 §5.2.2.9 的覆盖判定:`must-revalidate`/`proxy-revalidate`/`s-maxage` 一起关掉两个窗口(以前 `stale-while-revalidate` 只看 `must-revalidate`,`s-maxage` 与 `proxy-revalidate` 漏了)。`X-Cache` 在这条路上不能看 pingora 的 phase —— 它说 `Expired`,而发出去的是存量 body,所以 `should_serve_stale` 在 `Ctx` 上记一笔,`response_filter` 按它报 `STALE`
- [x] `least_conn`:在途请求数 ÷ 权重 最小的后端优先(pingora 0.9 的 selection 模块里它还是个 `// TODO`,所以自己实现 `BackendSelection`)。计数在选中后端的那一刻开始(连接未建就计 —— 一个要 500ms 才答应的后端正是该绕开的那个),请求结束或重试换后端时由 guard 的 `Drop` 归还;计数表挂在 pool 上而不是 balancer 上,reload 重建 balancer 时负载图不清零。并列按选择键轮转。`GET /status` 与配置页面的后端表加 `inflight` 一列
- [x] location 级门禁 `access:`/`basic_auth:`/`limits:`:写了就是替换站点的那一份(`access:` 是整份名单替换,合并会让站点的 `deny all` 站在一条明摆着要开门的 location 上),没写就用站点的;合并发生在编译期,请求路径只读「这条 location 的门禁」一处。门禁因此挪到 location 落点(含 `rewrite` 落点)之后运行 —— 从开放 location 重写进要证词的 location,落到哪儿就按哪儿问;什么都没落上的路径先过站点门禁再 404,藏在 auth 后面的站点不会说出去哪些路径存在。顺带修掉一个真 bug:`key: client_ip` 的桶以前只以地址为键,全进程所有站点所有 location 共用一份预算,现在键里带上门禁名(站点名,location 自己写了 `limits` 时再加上路径)
- [x] **`location.min_send_rate`(往客户端写的宽限)**,以及**已定不做「响应投递总期限」**:黑洞读端(客户端不读也不关)的期限实测就是「客户端自己的耐心」—— Linux 容器 `tcp_wmem` 上限 4 MB,1.6 MB 的响应全塞得下,25.005 s 里没有任何一次写卡住过,`downstream_write_timeout` 因此永不触发。`min_send_rate` 只在响应大于发送缓冲时把卡写那一段压到 ≥1s(macOS 6.4 MB/256k:2.612 s;Linux:8.884 s)。总期限(`downstream_response_deadline`)能把黑洞压成一个数,但会砍掉「慢但合法」的大下载,nginx 也没有这个口径 —— **决定不做**,口径写进 docs/04,夹具第 22/24 条钉住现状。
- [x] location 级超时 `connect_timeout`/`read_timeout`/`write_timeout`:写了就盖过 `upstreams.*` 的那一份(在 `upstream_peer` 里覆到 peer 的 `PeerOptions` 上),没写的照旧用 upstream 的。存在的理由是一批后端常同时挂着 WebSocket 隧道与 API —— 隧道的 `read_timeout` 必须大于应用的 ping 间隔,API 想一秒就失败,以前只能再挂一个指向同一批后端的 upstream 名字。`0s` → error;写在 `return`/静态这类不接后端的 location 上 → warn(那个值永远不会被花掉)
- [x] 压缩:gzip/brotli —— **决定不做**,见「待决策」(交给上游应用,首版不压缩以免破坏流式转发)
- [x] `proxy_next_upstream` 语义:`statuses` 列表 + `non_idempotent` 开关,配合 `retries`/`max_retries`
- [x] 热加载:配置校验通过后原子替换路由表(`ArcSwap`),存量连接不断;`SIGHUP` 或 `orbweb reload` 触发
- [x] 零停机二进制升级:`upgrade_sock` fd 继承已接好,**只在 Linux 可跑**(pingora 限制),已加启动前检查;打流验证待 Linux CI
- [x] 运维:systemd unit、Dockerfile、`check`、`run --test`(预检绑定与证书)

## 2.1 M2 验证记录(已执行)

- 单元:`cargo test` 65 项全绿(limits 10、logging 13、access 16、staticfile 13、router 1、cache 11、admin 1);`cargo clippy --all-targets -- -D warnings` 与 `rustfmt --edition 2024 --check src/*.rs` 干净
- 端到端:`tmp/m2_check.sh` 97 项 curl 断言全通过(脚本自带 echo 后端、静态目录、htpasswd、自签证书、独立配置,跑完自清理),分段覆盖:
  - `check`:接受本配置与重复的 `listen` 项;拒绝 `threads: 0`、未知键、没有任何 action 的 location、坏 bcrypt 哈希、含控制字符的 realm、正则 location 配 `alias`、省略 `status` 的绝对 URL 重写
  - 路由与改写:`return` 本地响应、兜底站点 404、`request_headers`/`response_headers`、XFF
  - LB 与健康:1:2 加权分配、主动健康检查 2 次失败后摘除死后端、全死 → 502
  - 访问控制:`deny 127.0.0.0/8` → 403
  - Basic Auth:无凭据 401 且 `WWW-Authenticate` 带 realm、错密码 401、明文与 bcrypt 口令各 200
  - 限速:8 连发出现 429 且带 `Retry-After`、2s 后恢复 200;`concurrent: 2` 时第 3 个并发请求 503
  - 静态:`Content-Type`、`ETag`、`If-None-Match` → 304、`Range` → 206 带 `Content-Range`、越界 → 416、`If-Range` 匹配续 206 / 不匹配回整包 200、目录 301 且 Location 保留 query(非 ASCII 目录名编码后仍带上)、`index`、`autoindex` 列表、缺失 404、`%2e%2e%2f` 穿越 404、不可读文件 403、POST → 405、`fallback` 深链拿入口文件且真实文件不被顶替、没配 `fallback` 的 location 照样 404、回落不吞 POST/穿越/目录 301、回落答复带入口文件的 ETag
  - 整站跳 HTTPS:同一个站点挂明文+TLS 两个 listener,明文口 301 且保住 path+query、跑在 `basic_auth` 之前(带错凭据也是 301)、`POST` 也跳,TLS 口照常服务且仍要凭据;`listen` 全是 TLS listener 时 `check` warn
  - 解码路径:`/%61dmin/secret.txt` 命中 `/admin/` 的 403 守卫,而不是绕过它拿到文件
  - 响应头映射:`response_headers` 对上游、`return`、静态三种响应都生效
  - 访问日志:JSON 行含 site/status/真实耗时(1.2s 上游请求 `total_ms >= 1000`)、403 与静态请求都落盘、站点单独指定的 `file` 仍按全局 `format: json` 落盘、前台模式下 `error_log` 给出「只在 daemon 模式生效」告警
  - rewrite:内部重写命中目标 location、保留客户端 query、目标以 `?` 结尾时丢弃、`status: 301` 跳转、省略 status 时默认 302、互指的两条 location 触发 500、`$host` 去掉端口与大小写
  - `max_body_size: 1k`:2KB 请求体 → 413,10B → 200;同站点内 `max_body_size: 0` 的 location 收 2KB
  - TLS listener:自签证书握手成功,ALPN 协商到 HTTP/2
  - 热加载:`orbweb reload` 追加的站点立即生效,期间老站点照常响应
- 响应缓存(补做,`tmp/cache_check.sh` 129 项断言全通过,配置 `tmp/cache.yaml`、预算 48k / 单对象 24k):
  - `check`:接受 `server.cache` 与 location `cache`;拒绝 `default_ttl > max_ttl`、坏字节数;`return` location 上的 `cache` 给告警
  - 准入:`max-age` 命中(第二次 `X-Cache: HIT` 且后端计数不变)、`no-store`/`private`/`max-age=0`/没被 `cache.vary` 覆盖的 `Vary`/500 每次都 MISS、`Age` 头出现
  - 回源校验:`no-cache` + `ETag` 第二次为 `REVALIDATED`,后端 `fetches` 不变(证明是 304 而非重新取体)
  - 请求侧 `Cache-Control`:已缓存的对象,带 `no-cache` 或 `max-age=0` 的请求 `BYPASS` 且真的回源(`fetches` 变化),随后的普通请求照常 `HIT`
  - `Expires`:上游只给 `Expires: +600s` 时先 MISS 后 HIT;`Expires` 已过期的响应不入库(单元覆盖,含无法解析的日期)
  - stale-while-revalidate:`max-age=1,stale-while-revalidate=30` 的对象过期后 1.4s 请求回 `STALE`(旧 body、`fetches` 不变),后台刷新完成后下一次请求 `HIT` 且 `fetches + 1`
  - stale-if-error:四个 `max-age=2` 的对象存好之后**停掉后端** —— location 写了 `stale_if_error: 600s` 的那条回 `STALE`(body 与存进去的一模一样、带 `Age`),上游自己说 `stale-if-error=600` 的那条在没配窗口的 location 上也回 `STALE`,再加一个 `proxy-revalidate` 就变 502,两个窗口都没配的 location 与没存过的 URL 也都是 502;`check` 对 `stale_if_error > max_ttl` 给告警
  - location 决定:上游不说话时 `cache: true` 不存、`default_ttl` 存;`Authorization` 请求 `BYPASS` 且每次都回源、也不会污染缓存;POST `BYPASS`;没开 `cache` 的 location 与 `return` location 不发 `X-Cache`
  - 键:query 不同是不同条目(各自先 MISS 后 HIT)、`Host` 不同是不同条目(同名路径的孪生站点仍 MISS)
  - 压缩:`Accept-Encoding: gzip` 得到 `Content-Encoding: gzip`、`Vary: Accept-Encoding`、`Transfer-Encoding: chunked` 且没有 `Content-Length`,`curl --compressed` 解回后端写的原文;同一 URL 第二次带 gzip 请求 `X-Cache: HIT` 而后端计数不动(存的就是压缩体);`Accept-Encoding: br` 既没有 `Content-Encoding` 也拿不到 gzip 的条目(它自己 `MISS`);`deflate, gzip;q=1.0` 压(不认识的名字被跳过);强 `ETag` 变 `W/"..."`;`gzip: {level: 0}` 被 `check` 拒,`return` location 上开 `gzip` 出 warn
  - 按站点清:`{"site":"twin"}` 带走 twin 站点两个条目、不碰同名路径下 `cache.test` 的那一条(再请求仍 `HIT`),被清掉的条目再请求 `MISS`;`{"site":"nosuch"}` `422` 并说没有这个站点,`site` 与 `url` 一起给 `422`
  - `Vary` 变体键:`cache.vary: [origin]` 的 location 上,`Origin` 的三档(两个值 + 根本不发)各自先 MISS 后 HIT,每档 HIT 拿到的是自己那份 body(后端总共只被取三次);换成 location 没声明的 `Accept-Encoding` 或 `Vary: *` 则每次都 MISS;按 URL purge 一次带走三档;`check` 拒绝不是头名的 `vary` 项
  - 上限与淘汰:40k 对象超过 `max_object_size` 两次都 MISS;三个 20k 对象撑爆 48k 预算后最冷的 slot 被逐出(再请求 MISS),最新的仍在(HIT)
  - `server.cache.max_bytes` 改动被 reload 按名拒绝(`server … changed; apply with`),与其余 `server:` 项一致
  - 配置防呆:拼错的 `cache` 键被拒(`max_tll`、`max_byte`)、`max_object_size > max_bytes` 直接报错、`stale_while_revalidate`/`stale_if_error` > `max_ttl` 给告警
- 集成期发现并修复:

| 发现 | 修法 | 复验 |
| --- | --- | --- |
| 静态目录先试 `index` 再补斜杠:无斜杠请求直接吐 index,页面里的相对链接会解析到上一层 | 目录请求一律先 301 到带斜杠形式,Location 保留原 query | `directory redirects`、`redirect keeps the query`、`redirected directory serves index` |
| 只写 `rewrite` 的 location 被 `check` 判成「无 action」;放开后运行期可能撞上 `expect` panic | 校验把 `rewrite` 也算 action;重写链回到原地时按 nginx 回 404 | `internal rewrite serves the target`、`check rejects a location with no action` |
| 非 Linux 上 `--upgrade` 要等 pingora bootstrap 失败,日志只有 `ECONNREFUSED` | `run --upgrade` 启动前直接说明 fd 继承只在 Linux 支持并退出 1 | 手动:旧实例仍在服务时执行 `--upgrade`,退出 1 且旧实例不受影响 |
| 无人调用的 API:`Acl::is_empty`、`BasicAuth::realm`、`BasicAuth::authorize`、`LogFiles::is_empty` | 删除;测试改走 `authenticate` / `len()` | clippy `-D warnings` 无 dead_code |
| Basic Auth 排在限速之前:未认证的洪水请求每个都要过一次 bcrypt,限速形同虚设 | 顺序改为 limits → auth → `access:`,与 nginx preaccess/access 两阶段一致 | `rate limit refuses before auth`、`unauthenticated but within rate -> 401` |
| location 按原始路径匹配,静态服务按解码后路径找文件:`/%61dmin/secret.txt` 绕过 `/admin/` 的 403 | 匹配前先 `staticfile::decode_path`,两边同一字符串 | `guard location matches the encoded path` |
| `response_headers`/`clear_response_headers` 只在 `response_filter` 生效,静态与 `return` location 的配置静默丢失 | 本地响应统一走 `apply_location_headers`,并套用 nginx 的状态码过滤 | `static location applies its header map`、`return location applies its header map` |
| 目录 301 的 `Location` 直接取客户端请求目标,含非 ASCII 时 `HeaderValue` 拒收,响应只剩光杆 301 | 写头前百分号编码非法字节 | `non-ascii directory keeps its Location` |
| 能 `stat` 不能 `open` 的文件回 500(部署属主/权限不对时满屏 error log) | 先 `open` 再 `fstat`,`EACCES` → 403;大小与校验码也由此来自同一个 fd | `unreadable file -> 403` |
| 从不读 `If-Range`:文件换掉后续传,客户端把新文件的一段接到旧文件后面,静默得到坏文件 | `range_for` 先比校验码(ETag 强比较、日期精确到秒),不匹配就整包 200 | `If-Range that matches keeps the 206`、`If-Range from an older file -> full 200`、单元 `if_range_has_to_describe_the_file` |
| 内部重写丢掉客户端 query,后端只看到 `/kept` | `set_path` 保留原 query;目标自带 `?` 时按 nginx 丢弃 | `internal rewrite keeps the query`、`rewrite target ending in ? drops the query` |
| `max_body_size: 0` 把该 location 的每个请求体都判 413(nginx 里 0 是不限) | 运行期只在 `cap > 0` 时比较,`0` 视为「解除上限」 | `max_body_size: 0 lifts the cap`、`the site cap still applies beside it` |
| 站点只写 `access_log.file` 会把 `format` 打回 text,JSON 采集器读不到那批行 | 站点级改成逐字段继承(`AccessLogOverride` 全 `Option`) | `a site log inherits the global json format` |
| 重写链走到上限时,拿上一个 location 的动作配新路径把请求发出去 | 计数到 `MAX_REWRITES` 直接 500 并写明站点 | `rewrite cycle ends in 500` |
| `rewrite: https://cdn/x` 省略 `status` 时静默退化为内部重写,host 被扔掉 | `check` 拒绝并给出正确写法 | `check rejects an absolute rewrite without a status` |
| `match: regex` 配 `alias` 静默退化成 `root`,整站 404 | `check` 拒绝,提示改用 `root` | `check rejects alias on a regex location` |
| `enable()` 没传 cache-key 锁:`stale-while-revalidate` 窗口算出来了但永远走不到(pingora 的 serve-stale 分支要求请求持有锁),过期条目每个请求各自回源 | 进程级 `CacheLock`(写锁 30s 过期)传进 `enable`,并用 `CacheOptionOverrides.wait_timeout: 1s` 限定等待,等价于 nginx 的 `proxy_cache_lock_timeout` | `expired but inside the stale window is served stale`、`the background refresh refilled it` |
| pingora 的 `should_serve_stale` 默认对「过期后刷新」返回 false(只在上游报错时才给旧 body),锁接上后依然每次都 MISS | orbweb 覆写该钩子:窗口本身就是上游/location 给过的许可(pingora 调用前已按 meta 校验过边界),stale-if-error 路径保留默认的上游错误判断 | 同上两项 |
| `Expires` 被当成 `default_ttl` 之外的加分项:两者取 `max`,于是 `Expires: 过去` 也能按 `default_ttl` 存一小时,而 RFC 9111 要求把过期/无法解析的 `Expires` 当作已过期 | 只在没有 `max-age`/`s-maxage` 时才看 `Expires`,它说了算;已过期且非 `no-cache` 就判定不可缓存 | 单元 `expires_alone_decides_freshness`、`a_past_or_unparseable_expires_is_not_stored` |
| 请求带 `Cache-Control: no-cache`(浏览器刷新)照样拿旧 body:pingora 的请求过滤器只看方法 | `cache_eligible` 增加请求侧判断,`no-cache`/`max-age=0` 直接 BYPASS | `a client saying no-cache bypasses the store`、`max-age=0 from the client also bypasses` |
| 上游写 `no-cache, stale-while-revalidate=30` 时仍会发 stale body:`must-revalidate` 只把新鲜期压成 0,stale 窗口照用 | `must-revalidate` 时 stale 窗口一并归零(RFC 9111 §4.2.4) | 单元 `must_revalidate_closes_the_stale_window` |
| `listen: [web, web]` 且 `default_site: true` 时报「多个默认站点」,把同一个站点当成冲突 | 每个 listener 的默认站点名单先去重再判定 | `check accepts a repeated listen id` |
| 大写正则 `server_name`(如 `~^API\\.Example\\.`)永不命中:待匹配主机已转小写 | 按大小写不敏感编译 | 单元 `server_name_regex_ignores_case` |
| `autoindex` 里非 UTF-8 文件名的链接指向 U+FFFD,点开 404 | href 用 OS 原始字节编码,只有显示名用 lossy;而点开照样 404 —— 请求路径解码成 `String` 后,不是合法 UTF-8 的一律 404,于是列表链得到的文件名查找拒绝。现在解码结果是字节,直接拿去拼路径 | 单元 `autoindex_links_a_name_by_its_bytes`、`a_name_that_is_not_valid_utf8_is_still_served`(APFS 建不出这种名字,后半段只在 Linux 真正跑到) |
| `$host` 保留端口与大小写,`https://$host/` 把人送到 `:18080` | 展开前过 `normalize_host` | `$host drops the port and the case` |
| 空文件算出 `length = 1`,白做一次 open + read | 长度以 `meta.len` 收敛 | 随静态分段验证 |
| 日志重开排在换表之后:logrotate 的 `postrotate` 只发一次 reload,那次若因结构改动被拒绝(或配置已写坏),改名后的访问日志永远不重开,新行继续写进旧文件 | 重开移到 `apply` 的第一行,先于配置解析与结构比对 | `a refused reload still reopens the moved log file`、`the moved file kept the lines written before it` |

- 第 2 轮缓存审查(`58caf4e`,reviewer 逐条对照 pingora 0.9.1 源码)发现并修复:

| 发现 | 修法 | 复验 |
| --- | --- | --- |
| 准入期的响应体缓冲完全不受 `max_object_size` 约束:一个 200 MB 的可缓存响应先整份复制进 `Vec`(成倍扩容可到 2×),`finish` 才判超限丢弃,而客户端早已从上游流式拿到字节 | `write_body` 逐块比较上限,越线就丢掉缓冲并置 `too_big`,后续块直接返回 | 单元 `an_oversized_body_stops_being_buffered` |
| 淘汰每选一个受害者就全表 `min_by_key` 扫一遍,且整段在全局互斥锁内:预算打满后插入一个大对象是「受害者数 × 条目数」次比较,期间所有命中排在锁后 | 条目表加 `BTreeMap<clock, key>` LRU 索引,读命中与写入同步移动,淘汰 `pop_first`,O(log n) | 单元 `one_admission_evicts_in_lru_order`、`store_round_trip_and_eviction` |
| `held` 只算 `Vec` 的 `len`,而入库的 `Bytes::from(Vec)` 保留 capacity,成倍扩容让真实占用最多翻倍,预算与 `cache: N of M bytes held` 日志一起偏低 | `finish` 里 `shrink_to_fit()` 后再交给 `Bytes` | 随 `store_round_trip_and_eviction` 的预算断言 |
| `CacheConfig` 与 `cache:` 的映射形式没有 `deny_unknown_fields`:`cache: {max_tll: 1h}` 解析成「全默认」,操作员写的 TTL 与实际行为无关 | `CacheConfig` 加 `deny_unknown_fields`;`cache:` 的映射形式提成命名 struct `CacheRules` 并加该属性 | `check rejects a misspelt cache key`、`check rejects a misspelt server.cache key` |
| `max_object_size > max_bytes` 不报错:该区间的响应先整份缓冲再被拒收,永远存不进 | `check` 直接报错并说明 | `check rejects an object cap above the budget` |
| `stale_while_revalidate > max_ttl` 被 `.min(max_ttl)` 静默夹紧 | `check` 告警说明实际窗口 | `a clamped stale window still checks out`、`check says the stale window is clamped` |

## 3. 动态配置(不 reload 生效)

- [x] 配置分层:文件为唯一真源,内存快照按 listener 一份 `ArcSwap<SiteTable>`,读侧无锁
- [x] 后端池运行时更新:自己的 `ServiceDiscovery` 实现 `pool.rs::BackendSet`(`ArcSwap<BTreeSet<Backend>>`,pingora 0.9.1 的 `Static::set/add/remove` 是 crate 私有),`Pools::apply` 换集合与逐请求选项(`UpstreamOptions` 快照),`Pools::refresh` 立刻重跑 discovery;监听、保活连接、留下后端的健康状态都不动。池的集合、`algorithm`、`health_check` 仍属启动期(服务持有),reload 点名拒绝
- [x] 路由表原子替换:站点增/删/改,新请求立即生效(证书换绑等 M4)
- [x] 配置 watcher:`server.watch_config`(默认关)起 `reload.rs::ConfigWatcher`,按周期对「当前配置来自哪些文件」取 size+mtime 指纹(入口文件 + 全部 include 到的 fragment),变了就交给同一个 `Applier::apply(Source::File)`。成功应用后立刻刷新指纹,所以 Admin API 自己写的那次不会被当成带外编辑再应用一遍;被拒绝的改动也只报一次,直到文件再动。手动 `reload`/`SIGHUP` 通道不变
- [x] 应用路径统一:`SIGHUP` 与 Admin API 都走 `reload.rs::Applier::apply`,两条通道接受同一套配置、拒绝同一套改动、留同一种日志
- [x] Admin API(`server.admin.listen`,默认 `127.0.0.1:18080`,`Authorization: Bearer`):
  - [x] `GET /config` 原文 + `ETag`;`PUT /config` 全量写(先验后写,`If-Match` 必填)
  - [x] `POST /check` 只验不写、`POST /reload` 应用磁盘上的入口文件
  - [x] `GET /status`:版本、pid、uptime、每个 listener 的站点数、每个 upstream 的后端与 `marked_down`
  - [x] `GET/PUT /sites/{name}` 站点级读改写:在运行配置真正读过的文件里定位那一个条目,只替换它占的那几行(注释与其余条目不动);diff 预览由调用方做(`GET` 旧文 + 本地拼接 + `POST /check`,与应用同源校验)
  - [x] `PUT /upstreams/{name}/servers` 后端摘除/恢复:写定义该 upstream 的那个文件再走同一条 `apply`,被拒不留在盘上;空数组 `422`
  - [x] `POST /cache/purge`:按完整 URL 精确清,按前缀清一整棵子树,或按站点名清 —— 第三种把键里的 host 拿去问路由表「这个名字归谁」,所以 `server_names: [*.example.com]` 的站点与 listener 的 `default_site` 也能一次清干净(`prefix` 写不出这两种名单);存储里记下键的原文(`scheme://host/path?query`)才认得出「`/img/` 下面都清掉」,响应回 `purged`/`bytes_freed`;没开缓存 `409`,目标不像 URL、三个键给多于一、站点名没人应答都 `422` 并点名是哪一个
  - [x] `GET /certs`:SNI 表里每个名字用哪张证(issuer、序列号、`not_after`、剩余秒数),外加 `sni_unmatched`(握手要了这个名字但表里没有,于是回落到 listener 自带的证书);ACME 落地后又补了 `planned`(哪些站点在队列里、有没有证)、`pending`(上次失败原因与下次重试倒计时)与 `renew_before_secs`
  - [x] 监听形态与访问控制:`listen` 除 `IP:port` 外还认 `unix:/path`(建好 `chmod 0600`;名字上有人在听就不抢、记 error,崩溃留下的文件下次启动清掉);`server.admin.allow` 是来源白名单(IP/CIDR/`all`,复用 `access.rs` 的解析),**省略 = 全放行**(`admin.rs:167` 的 `DEFAULT_ALLOW` 是 `0.0.0.0/0` + `::/0`,绑在非回环口上时改由「必须有口令」把关,`config.rs:2796` 起),`/healthz` 不受它管。
  —— 订正:这一条早期写的是「省略即只允许本机回环」与 `server.admin.tokens`(每项带 `role`/`name`),**都不是现状**:
  多 token 与只读角色后来被删成单 `account` + `password`(`AdminConfig` 里已无 `tokens`/`role` 字段,`deny_unknown_fields`
  会直接拒掉),角色与 UI 收起写控件那套一起没了。
- [x] 变更审计:每次应用记版本、时间、操作者(`X-Orbweb-Actor`,信号来的记 `sighup`)。(`POST /config/rollback` 与 `GET /config/history` 后来都删了,两个路径现在 404;「改坏了还能起来」改由 last-good 那份缓存承担)
- [x] 并发写保护:`ETag`/`If-Match` 乐观锁,避免 Web UI 与文件编辑互相覆盖

语义、错误码与验收见 [docs/07-admin-api.md](docs/07-admin-api.md);353 项端到端断言在 `tmp/m3_check.sh`。

### 3.1 后端池运行时更新验证(已执行)

- 单元 `cargo test` 新增 4 项(`pool::tests`):
  - `a_reload_moves_the_pool_to_the_new_backends`:`Pools::apply` 之后选择器仍是旧集合(证明两阶段),`refresh` 之后同一 `UpstreamGroup` 平衡到新后端,`select` 不再返回被删掉的后端
  - `a_reload_changes_what_a_request_sends_to_the_backend`:`tls`/`sni`/`read_timeout`/`retries` 改完后 `peer()` 立即反映(30s → 7s)
  - `passive_marking_follows_the_reloaded_thresholds`:reload 后 `fall: 2` 用已有计数立即摘除后端;`enabled: false` 立刻解除摘除
  - `a_refused_change_leaves_the_pools_exactly_as_they_were`:新增池被拒时点名该池,且没有任何池被半移动
- 端到端 `tmp/m3_check.sh` 新增 9 项:改 `servers:` 不是结构改动(`PUT /config` 200)、同一池子随后打到新后端(`"backend": "a2"`)、`GET /status` 跟着变、改 `algorithm` 与新增 `health_check` 仍是 409 且点名 `upstream \`app\``、被拒后池子原样服务
- `cargo test` 69 项、`tmp/m2_check.sh` 97 项、`tmp/cache_check.sh` 65 项、`tmp/m3_check.sh` 73 项全绿;`cargo clippy --all-targets -- -D warnings` 与 `rustfmt --edition 2024 --check src/*.rs` 干净

## 4. 进阶:HTTPS 证书自动申请与续期(ACME)

- [x] ACME 客户端选型定案:`instant-acme 0.8.6`(features `hyper-rustls`/`ring`/`rcgen`),只让它做 RFC 8555 协议与 JWS,challenge、仓库、节奏、退避都在 orbweb 侧。挑战类型实现了 **HTTP-01**、**TLS-ALPN-01** 与 **DNS-01**
- [x] 账户管理:`dir/account.json` 存 instant-acme 的凭据,启动时 `from_credentials` 复用,没有才注册一次并立刻落盘(LE 按 IP 计注册数);CA 端点 `letsencrypt` / `letsencrypt-staging` / 自定义目录 URL,`ca_root` 信任 pebble 或私有 ACME 的根
- [x] 站点开关 `auto_tls: true` 声明这个名字归 ACME 管(需要 `server.auto_tls`);`listen.tls.cert/key` 仍是该 listener 的默认证书,签发成功后按名字命中优先
- [x] **首次签发由人下单**:`POST /certs/issue {"site":"…"}`(可选 `force`)→ `Acme::issue_now`,同步跑完整单再回答;续期之前没有任何自动下单。理由:下单会打 CA,而配置里写下一个名字不等于它已经能被公网验证 —— 自动下单会把「DNS 还没切」变成 LE 注册域名数上限的消耗,`check` 也早于「现在能不能签」这个事实。同一个名字一次只允许一单(409),`GET /certs` 用 `awaiting_first_order` 指出在等下单的站点
- [x] challenge 与代理规则共存:`request_filter` 在**站点查找之前**查 token 表,`limits`/`basic_auth`/`access`/`rewrite`/location 都挡不住它;token 不认识就直接 404 而不落回站点。已用 pebble 的 VA 与「同站点限速确实生效」两侧同时证明(`tmp/acme_check.sh`)
- [x] 证书仓库:`dir/certs/<primary>/fullchain.pem` + `privkey.pem`,0600,先写 `<name>.pem.tmp` 再 `rename`;链是 CA 给的整条(leaf + 中间证书)
- [x] 热替换:新证写进 `CertStore` 的 `ArcSwap` 条目即生效,不重启不断连;`server.auto_tls` 单独进结构指纹,证书内容变化不在指纹里
- [x] 续期循环:60s 扫一次计划,**只处理已经签发过的名字**,`seconds_left < server.auto_tls.renew_before`(默认 30d)触发;失败按 primary 名退避 `60s·2^(n-1)` 封顶 6h,连续第 3 次 `log::error!` 一次不刷屏,`GET /certs` 的 `pending` 给出原因与下次重试时间
- [x] 多域名/SAN 单证书:一个站点的可签发名进同一个 order,仓库里每个名字指向同一个 `CertPair`
- [x] **DNS-01 与通配符**:`server.auto_tls.challenge: dns01` + `dns_command`(绝对路径的可执行程序),契约只有四个环境变量(`ORBWEB_ACME_ACTION`/`NAME`/`DOMAIN`/`VALUE`),orbweb 不认识任何 DNS provider。`present` 非 0 退出就作废 order,并把 hook stderr 的**最后一行**带进回答与 `GET /certs` 的 `pending.error`;`dns_propagate`(默认 30s)是整个 order 等**一次**而不是每个名字等一次;`dns_cleanup`(默认 true)在 order 结束后撤记录。`*.example.com` 从此是一个普通名字:进计划、进 order、进仓库(`dir/certs/*.example.com/`)、按 SAN 回答 SNI,`a.x` 命中而 `deep.a.x` 不命中。dns01 下站点**不再需要有明文 listener**,`check` 也不再 warn 80 端口
- [x] 异常兜底:失败不动仓库里的旧证;新站第一张证之前 TLS 握手对它失败(见 [WORKLOG.md](WORKLOG.md) 6.3 的 02:40 那段),HTTP 侧照常;重启时 `restore()` 从磁盘装回并打日志,CA 不可达也照服务 —— `restore()` 现在在 `Acme::open` 里做,早于建 listener,因为启动那句「哪些名字还没有证」的 warn 读的就是这个仓库
- [x] **预置已有证书**(从 certbot / 自购证书迁移):把 `fullchain.pem`+`privkey.pem` 拷进 `dir/certs/<名字>/`,`restore()` 不问来路照样装进仓库并按 SAN 回答 SNI。配了 `server.auto_tls` 但不给任何站点 `auto_tls: true` 时仓库仍然装满,续期留在 certbot,代价是 `check` 一条 `nothing will be issued` 的 warn。要拷副本不要软链接到 certbot 的 `live/`(续期的 tmp+rename 会把那层链接换成普通文件)。见 [docs/08-tls-acme.md](docs/08-tls-acme.md) 的预置已有证书
- [x] **真实域名签发**(生产 Let's Encrypt,域名在 Cloudflare 后面):`POST /certs/issue` 下单到装好 8 秒,`GET /certs` 与 `openssl s_client -servername` 都对得上;同一轮带一个没有 A 记录的名字下单得到 `order never became ready (status Invalid)`,摘掉之后立刻签成 —— 「一个名字验证不了整单作废」由此写进文档。自动续期要等窗口打开,见 [WORKLOG.md](WORKLOG.md) 6.3
- [x] **作废的 order 点名那个名字**(2026-12-25 在生产 LE 上复验,见 [WORKLOG.md](WORKLOG.md) 6.3):LE 只把原因写在各 authorization 上,`poll_ready` 回来 `Ok(Invalid)`,原来整句话里没有任何名字;现在判负之后逐个 authorization 再问一次,回答与 `GET /certs` 的 `pending.error` 都是 `order never became ready (status Invalid): <名字>: <CA 的 problem>`
- [x] **站点自己的证书** `sites[].tls: {cert, key}`:别人签的证(自购、企业内 CA、certbot 续的)按这个站点的 `server_names` 进同一个 SNI 仓库,不再只能当监听口的默认证书。四条设计:①进的是 `CertStore` 那张握手随时读的表,所以**热加载** —— 与 `listen[].tls`(结构指纹,要 `--upgrade`)正相反;②每条证书记录主人(`tls::Origin::{Listener,Acme,Config}`),reload 只替换 `Config` 那一批(站点删掉 `tls:` 或去掉名字 → `replace_owned` 连装带收把那张证收回,[WORKLOG.md](WORKLOG.md) 6.14 之前装是逐名 `insert`、收是 `retain_owned`,现在是同一次换表,ACME 与监听口的一份不动),续期扫描只碰 `Acme` 那一批;③一个名字一个主人 —— `tls` 与 `auto_tls` 互斥、这个名字被别的 `auto_tls: true` 站点认领都是 error(否则两边轮流覆盖同一个键,而续期会一直替已经改成手工的域名下单);④orbweb 不续它,到期换文件再 reload。`check` 走同一套 `CertPair::from_files`(读不到、不配对、已过期都是 error),站点写的名字不在 SAN 上是 warn 不是 error(配置合法,只是那个名字拿不到这张证)。`GET /certs` 每张证多一个 `source`,页面证书表多一列「来源」,非 `acme` 的行不再给「强制续签」按钮(点下去只会 404)。见 [docs/08-tls-acme.md](docs/08-tls-acme.md) 的「站点自己的证书」
- [x] OCSP stapling —— **决定不做**,见「待决策」:LE 的 OCSP 服务 2025-08-06 关停,签出来的证书里 AIA 只剩 `CA Issuers`,没有 OCSP URL 可取,也就没有可 stapling 的东西
- [x] **TLS-ALPN-01** `server.auto_tls.challenge: alpn01`:CA 在 443 的 TLS 握手裡读答案(RFC 8737),站点**不需要明文 listener** —— 代价是仍然签不了通配,握手里的答案是按主机名给的。四条设计:①一个 order 一对临时密钥,CSR 与握手用同一对,每个标识符的 `keyAuthorization` 摘要只活在内存表 `tlsalpn::Answers` 里,order 一结束(成功或失败)就撤,磁盘上不留东西;②那张自签证由 rcgen 写 `acmeIdentifier` 扩展(OID `1.3.6.1.5.5.7.1.31`,critical,值 = 32 字节 `sha256(keyAuthorization)`),单元测试直接查 DER 字节 —— openssl 没有这个扩展的 accessor,而草稿期那个 OID(1.3.6.1.5.2.3.4)只在老服务器上有;③握手侧两处让位:证书回调先问 `Answers`(验证进行中的名字此刻确实还没有证,不发这张自签证就会撞上「名字没有证 → 握手失败」那条规则),ALPN 回调整个换掉 pingora 的(`AlpnPicker`)—— 有待验证答案优先 `acme-tls/1`,否则回到原偏好顺序,换掉就要自己保住 `h2`/`http/1.1`,harness 里各有一项断言;④`check` 问的 listener 换掉:alpn01 要的是 **TLS listener**(只有明文口 → error),HTTP-01 那条「验证 listener 不在 80」的 warn 在 alpn01 下不再说。
- [x] **多实例共用一个 ACME 账户与状态目录**:下单之前先 `flock` `server.auto_tls.dir/acme.lock`(排他、`LOCK_NB` 轮询,最多等 15 秒)。进程内那道 `in_flight` 只知道自己这个进程,而共用一个目录是真实形状:`--upgrade` 重叠的那几十秒、共享文件系统上的一对机器、同一台机器上的两个实例 —— 都是同一个目录、同一个账户,没有锁就各自注册(LE 按 IP 数注册)、各自为同一个名字下单(LE 按注册名每周计数)。拿到锁之后**先读磁盘**:邻居续过期,就把它写的 `certs/<primary>/` 装进仓库直接返回,不下单(仓库在每个进程自己内存里,邻居续了期,这边只有文件知道)。拿不到锁:`POST /certs/issue` 回 `409` 并点名 `acme.lock`,后台那一轮跳过、下一轮再来。锁的持有者就是那个 fd,进程崩了自然释放,没有陈锁要清;命令行的 `flock` 与它是同一把锁,所以运维能自己把目录冻住。文件系统不认 advisory lock(`ENOLCK`/`EINVAL`)就在启动时失败并带上路径,不等两个月后续期时才发现两个进程都在裸奔。见 [docs/08-tls-acme.md](docs/08-tls-acme.md)「多个实例共用一个状态目录」
- [x] **`mark_issued` 的读-改-写丢了更新(并行单元测试撞出来的)**:「这张证是我们签的」那张名单是进程全局的 `ArcSwap<BTreeSet<_>>`(它必须活过热加载),而 `mark_issued` 是 load → clone → insert → store —— `ArcSwap` 只让读便宜,不让这一串原子。两张证几乎同时签好、或者 `restore()` 正在把盘上的旧证装回仓库时来了一个新签发,后写进去的那一份里没有前一笔刚加的名字:那个名字从此读成「不是我们签的,不归我们续」,**它的自动续期就悄悄关了,直到下次重启 `restore()` 重读 `dir/certs/` 才回来**(`need()` 对它返回 `AwaitingFirstOrder`)。修:名单的读-改-写进 `ISSUED_LOCK`,读侧不加锁(可能看到落后一笔的集合,答案不变);`mark_issued` 顺手从 `Acme` 的方法收成模块级函数,锁跟它保护的数据放在一起。

- 这一条的修法怎么验:新增单测 `marking_names_at_once_loses_none`(32 个线程各标一个名字,一个都不许丢)。**去掉锁它三次全红**(`rmw-0.test was lost by a concurrent mark`),加上锁 `cargo test` 225 项、连跑 120 次里 acme 一次没红(那 120 次里红的 4 次全是下面 `live` 那一条,与这里无关)。这条竞态原先在测试里的表现是 `the_first_certificate_is_the_operators_to_ask_for` 里 `60 days left, a 30-day window` 那一格拿到 `AwaitingFirstOrder`(macOS 上 4~6 次红 1 次,单独跑 6 次全绿 —— 并行才有它)。
- 同一轮里量到另一处同类 flake,后来也修了(它在测试这一侧,不在生产代码里):`live::tests::a_subscriber_sees_lines_published_after_it_listened` 60 次红 3 次。测试订阅的是进程全局那条广播队列,而 `one_kind_overflowing_does_not_empty_the_other` 正在往里灌 `CAPACITY + 10` 条 —— 别人的行会插进 `subscribe()` 与 `try_recv()` 中间,也可能把这条订阅挤成 lagged,那句 `.expect("the line is queued")` 就炸。**没有按 kind 分订阅**:那条队列故意不按 kind 分 —— 同时带两种行的流要能说出自己跳过了哪些行,分成两条队列就没有那个连续号了。修法是让读流的一方按 kind 挑(`recv_kind`),`Lagged` 接着读而不是当失败;测试模块顶上那句「每个测试用自己的 kind」的注释补上了它管不到的那一半:环形缓冲按 kind 分,广播队列不按。
- 这一条怎么验的:修之前 60 次红 3 次(≈5%);修之后**整套连跑 200 次 0 红**,只跑 `live::` 那两条连跑 150 次 0 红(按 5% 的旧率,200 次全绿的可能性是 3.5×10⁻⁵)。测试数没变(227 / Linux 228),`cargo fmt --check` 干净、`clippy --all-targets -D warnings` 0。
- [x] **同一类毛病修在两张答题表上**:`Challenges::publish` / `retract`(HTTP-01 的 token → keyAuthorization 表)与 `tlsalpn::Answers::publish` / `retract`(TLS-ALPN-01 的名字 → 自签证表)也是裸的 load → clone → insert → store。可以同时活着的验证不止一个(两个站点各自下单、一个 order 带多个标识符),丢的那个不再答题:HTTP-01 那边 CA 取到 404,整单作废;ALPN 那边握手递上去的是别的证,同样作废。两处都会自愈(下一轮重新下单),但作废那一单在日志里只看得见「验证失败」,看不见「答案根本没存进去」。修法是同一个形状:表上挂 `write_lock`,读侧照旧不加锁。
- 验证这两条:新增单测 `publishing_tokens_at_once_loses_none` 与 `publishing_names_at_once_loses_none`(各 32 个线程各发一个答案)—— **去掉锁它们三次全红**(`token-0 was lost by a concurrent publish`),加上锁 `cargo test` 227 项全绿;`tmp/acme_check.sh` 66 项(HTTP-01 与 TLS-ALPN-01 都走真验证)、`tmp/dns01_check.sh` 32 项全绿。
- 验证:`tmp/acme_check.sh` 47 → 58 项 + `tmp/dns01_check.sh` 32 项全绿(pebble + pebble-challtestsrv,验证端口 8080、证书 120 秒)——`check` 接受并 warn 端口、空仓库时 SNI 回落、站点起来后**没有任何自动下单**且 `awaiting_first_order` 为真、`POST /certs/issue` 之后几秒内完成 order→HTTP-01→安装、未知站点 404、已有证时不带 `force` 409、带 `force` 重新下单且序列号变化、`account.json` 与 0600 私钥落盘、一张证两个 SAN(覆盖站点全部可签发名)、链含中间证书、`openssl s_client -CAfile` 对两个名字都 `Verify return code: 0`、续期窗口打开后自动换证且序列号变化且不断连、30 连发 challenge 全 404(同站点普通路径确实 429)、杀掉 pebble 重启后证书从磁盘恢复、一个名字验证不了整单作废时 502 点得出那个名字且 `GET /certs` 的 pending 留着同一句话;最后一段换一份配置重启实例(`challenge: alpn01`,站点只挂 8443 与 [::1]:8443),order→握手内验证→装证全通,签出来的证对 pebble 根可验、颁发者是 pebble(不是那张同 SAN 的自签)、内容从这张证上取走、`h2`/`http/1.1` 照旧协商、order 结束后 `acme-tls/1` 不再被选中,`check` 拒绝没有 TLS listener 的 alpn01 站点且不再对它说 80 端口。真 LE 也走通了:部署机上临时切 alpn01 + 一个只挂 443 的站点(`alpn-check.backrun.cn`),12.9 秒拿到 `Let's Encrypt YE1` 签的证(SAN 只有一个名字、对系统根 `Verify return code: 0`),同口 `h2` 照旧、order 之后 `acme-tls/1` 不再被选中;两个坑记在 docs/08 —— `challenge` 改了要重启,以及那两个只为领证存在的明文跳转站点在 alpn01 下会被 `check` 判 error。`sites[].tls` 由 `tmp/m2_check.sh`(142 → 156 项)验:同一个 TLS 监听口上两个站点各拿自己的证(按 SNI 取出的 SAN 各自对得上)、那张证在 https 上照常服务、监听口那份不受影响、没配证的名字握手失败而不是拿默认证书凑数、撤掉 `tls:` 之后那个名字的握手失败(证被收回)、别的名字不受牵连;`check` 侧四条:合法、一个名字两个主人被拒(点出两个站点)、同站点 `tls`+`auto_tls` 被拒、文件读不到就点出那个文件,外加「名字不在 SAN 上」warn 但退出码仍是 0。单测三条在 `src/tls.rs`(两个站两张证、reload 只收回 `Config` 那批、三种拒绝)。这一段还顺手补了 m2 的两条老漏洞:夹具那张自签证书以前只有 `DNS:tls.test`,而 `redirect.test` 也挂在同一个监听口上 —— 「没有匹配证就握手失败」落地之后这两条断言其实一直在红,只是没人再跑 m2;现在生成守卫会连 SAN 一起查,缺名字就重签

- 05:30 补「两个进程共用一个 `dir`」这一段:`tmp/acme_check.sh` 58 → 66 项。命令行的 `flock` 与 orbweb 拿的是同一把锁,所以先让 shell 把 `$STATE/acme.lock` 占住 25 秒 —— 这期间 `POST /certs/issue` 等满 15 秒回 `409` 且消息点出 `acme.lock`;放开之后同一个请求立刻 `200`,「等得到就照常下单」这条路也顺带验了。再起第二个实例(同一个 `$STATE`,自己的 admin 与监听端口):第一个强制续期之后马上问第二个要同一张证 —— 它内存里那份是旧的、按算术该下单,磁盘上那份是邻居刚写的 —— 它回 `200`,`not_after` 就是第一个刚签的那张,日志写 `no order sent`,并且它 `/certs` 里的序列号从此与第一个相同(装进仓库的是邻居那张,不是自己 restore 回来的那份)。单测一条 `a_renewal_a_neighbour_already_sent_is_adopted_not_repeated`:空目录 → 该下单;磁盘上 60 天的证 → 拿来用;2 天的证 → 照样下单;少一个名字的证 → 不算它那张。实现用 `libc::flock` 而不是 `File::lock`(std 那套 1.89 才稳定,项目 `rust-version` 是 1.85),`LOCK_NB` 轮询而不是阻塞等待,免得为一个邻居占住一个 worker 线程。

## 5. 进阶:Web 配置页面

- [x] Admin API 之上做单页 UI(静态资源内嵌进二进制)—— `web/`(React + antd,vite)编出来由 `src/ui.rs` 用 `include_dir` 编进二进制,挂在 admin 监听口的 `/ui/`;`server.admin.ui: false` 或 `cargo build --no-default-features` 就退回纯 API。见 [docs/09-web-ui.md](docs/09-web-ui.md)
- [x] 站点列表:启停、状态、证书到期、后端健康一览 —— `GET /sites` 给"文件里定义的"每一行(含定义它的文件与是否已生效),启停走 `PUT /sites/{name}/enabled`,只改那一行的 `enabled:`
- [x] 站点编辑器:YAML 原文编辑,保存前 `POST /check/site` + diff 预览再应用;412 给「重新拉取 / 明确覆盖」两条出路 —— 表单与 YAML 双向(表单 schema 由配置模型生成)未做,真源是 YAML
- [x] upstream 实时视图:每个后端健康状态、被动摘除的剩余冷却、失败计数;摘除/恢复用 `PUT /upstreams/{name}/servers` 整组替换(写回定义它的文件)
- [x] 证书页:已签发列表(到期与剩余)、`planned` 的首次签发按钮、`pending` 的失败原因与下次重试;强制续签走 `force`
- [x] 日志页:access/error log 尾部实时流 —— `GET /logs`(一次性尾巴)与 `GET /logs/stream`(SSE,`Last-Event-ID` 续传、`gap` 事件说明丢了几行),读的是进程内的环形缓冲(`live.rs`),所以没配 `file` 的访问行与错误日志也在;页面用 `fetch` 读流而不是 `EventSource`(它带不了 `Authorization`)。见 [docs/07-admin-api.md](docs/07-admin-api.md)
- [x] 指标页:QPS、P50/P99 延迟、错误率、缓存命中率的图 —— 数据只有 `GET /metrics` 一份文本,曲线是页面自己每 5 秒抓一次、拿相邻两次快照差分出来的(`web/src/api/metrics.ts` 解析 exposition 文本,`web/src/chart.ts` 只做坐标几何,都带单测),所以 orbweb 不存时间序列:刷新页面就重新开始,长期历史与告警交给 Prometheus 抓同一份文本。P99 落进 `+Inf` 桶时那条线断开而不是报一个假数字
- [x] 认证:单 `account` + `password`(多 token 与只读/管理员两角色已删,UI 不再有按角色收起写控件那套);浏览器另有 `POST /login` 换会话 cookie(`orbweb_session` HttpOnly + 两条都 `SameSite=Lax`,空闲 8h 滑动 / 绝对 24h,表上限 1024)、写请求双提交 `X-CSRF-Token`(值在可读的 `orbweb_csrf` 里)、按来源地址 10 次/分钟失败限速(`429` + `Retry-After`,成功清零)、`POST /logout` 撤销;`/whoami` 多一个 `via`(`password`/`session`)让页面知道有没有「退出登录」可点。会话只在进程内存里,重启即全员登出。见 docs/07「会话与 CSRF」
- [x] **UI 走 orbweb 自己的证书体系**:不做内置站点,做「把自己代理一遍」—— 一个 TLS 站点(证书走 `sites[].tls` 或 `auto_tls: true`)+ 一个指向管理口(默认 `127.0.0.1:18080`)的 upstream,页面与 API 就都在证书后面,orbweb 代理自己与代理别人是同一条代码路径。这条以前只是文档里一句话,现在 `tmp/m3_check.sh` 最后一段真跑起来逐项断言:页面本体、带 `immutable` 的资源、h2、`POST /login` 发的两个 cookie、会话 + CSRF 的写请求(少了 CSRF 头照样 403)、Bearer token 的调用、日志实时流首帧三秒内到(代理缓冲响应会让这条变红)。过口之后才暴露的那件事补上了:**`server.admin.real_ip_from`** —— 不配它,每个浏览器在 API 眼里都是那个站点,一分钟输错十次口令就全员锁一分钟。取法与站点级 `real_ip_from` 一致(从右往左第一个不属于本表的地址),但只动两件事:失败计数按哪个地址记、`/whoami` 与登录日志写哪个地址;`allow` 与凭据校验照旧只看对端地址(客户端唯一伪造不了的东西)。`check` 拒绝不像地址的项,写 `all` warn 一句(任何人都能自称任意地址)
- [x] 首版范围收敛:监控只读 + 站点/upstream 编辑 + 证书管理;日志与指标可后置

### 5.1 M5 Web 页面验证(已执行)

- 后端:`GET /sites`、`PUT /sites/{name}/enabled`、`POST /check/site`、`GET /whoami`、`sites[].enabled`、`server.admin.ui` 与 `ui` feature 已过 `tmp/m3_check.sh`(163 → 213 项),逐条见 [docs/07-admin-api.md](docs/07-admin-api.md) 的验收标准
- 前端:`cd web && pnpm test` 245 项 / 19 个文件(2026-12-30 实测;原记 214 是 12-28 之前的数)(diff 的切分与上下文折叠、新建站点的 YAML 骨架、主题的持久化与跟随系统、`QueryState` 的四种查询状态)、`pnpm lint`(oxlint)干净、`pnpm build` 产出 `web/dist` 并由 `build.rs` + `include_dir` 编进二进制
- 浏览器走查(真二进制 + 一份临时配置,逐条对过 [docs/09-web-ui.md](docs/09-web-ui.md) 的验收标准):新建站点 → 看到要写进文件的几行 → 校验并创建 → 立刻出现在列表里,不发信号不重启;站点编辑器里加一行注释再保存,`git diff` 只有那一行,同一条目里别人写的注释与 `server_names: [docs.test]` 原样保留;两个标签页改同一站点,后保存者看到 412 与「重新拉取 / 明确覆盖」两条出路;启停开关只改 `enabled:` 那一行,重复关同一个站点回答「没有产生新版本」;(只读角色那一套后来删了,现在单账号 + 口令,页面不再有「收起写按钮」那一格);后端摘掉一台在 `health_check.interval` 内变红并给出冷却剩余
- 复验时补的两处:
  - `PUT /sites/{name}` 的正文原先被解析后重新序列化,一次保存会抹掉操作员写在条目里的注释并把 flow 写法展开成块 → 改成原样写回,只按文件的缩进整体平移(`edit::site_text`);连带发现文件里那个 `&anchor` 只是被读出来、没人写回,裸 mapping 正文一存就把 `- &shared` 洗掉,文件里任何 `*shared` 从此解析不了 → 现在把锚点放回 dash 那一行(正文自带锚点时以正文为准),单测两条,其中一条断 `*shared` 真的解析回整个条目
  - `tmp/m3_check.sh` 连跑两遍会自己咬自己:符号链接那一节把入口文件留在链接状态,下一轮的 `cp` 写穿它、`mv` 又把链接挪到它自己的目标名上成了环,于是第二轮从第一条断言起全红 → 断言完把入口文件还原成普通文件,连跑两遍各 213 项全绿

## 6. 可观测性与运维

这一节的逐轮记录(6.1–6.49:改了什么、怎么复验、基准数字)搬到根目录的 [WORKLOG.md](WORKLOG.md)。它占这份文件的四分之三体积且只增不减,把待决策表与里程碑表埋到十几屏之下;节号沿用,设计文档里的「见 6.x」都指 WORKLOG.md 的同名小节,新的验证记录也追加到那里。这份文件只留三样:进度勾选、待决策(需拍板)、里程碑。
- [x] **客户端断流那一类 `Fail to proxy (client side)` 降成 `debug`**(2026-12-29 做完,见 [WORKLOG.md](WORKLOG.md) 6.84)。落点 `src/proxy.rs` 的 `suppress_error_log`(`is_client_side` 那支 `warn!` → `debug!`),`docs/05` 三处口径与 `tmp/logs_check.sh` 的断言一起改:默认级别下这类请求在运行日志里**一行都不留**,提到 `debug`(`RUST_LOG='info,orbweb::proxy=debug'` 或 `PUT /log/level`)才打得出来。定这一条的依据是上线后的实数(见 [WORKLOG.md](WORKLOG.md) 6.82):安静窗口 5 分钟 5 条,每一条都对着**成功的**访问行 —— 管理页 `GET /logs/stream` 是 `200` 且已送 56907 字节(`ut=0.000`,那条流是 orbweb 自己吐的,切标签页/刷新就重开);`ws.rust-doc.com` 的 `GET /api/room/join/…` 是 `101`、rt 135s/125s、`attempts=1`、`ut==rt`,源站全程正常,访客只是走开了。浏览器侧不会报失败:EventSource 的关闭与自动重连是页面自己的事,WebSocket 正常结束也不是 console 错误。同一件事在访问行里已经有 `err="Downstream …"` 一格(`orbweb-ui.log` 2350 条成功行里 68 条、`rust_ws.log` 26 条里 2 条),降成 `debug` 之后访问行照旧,信息不丢。

- [x] **握手失败的日志分开出不出过 ClientHello**(2026-12-29 做完,见 [WORKLOG.md](WORKLOG.md) 6.84)。`Downstream handshake error … unexpected eof while reading` 一句盖住四种情形:一个字节都没发、半个 ClientHello、整个 ClientHello、把服务端那一趟读完再关 —— 本地 `tls::tests::four_peers_at_four_stages_one_line` 断言这四条文本一字不差,所以线上读不出「对端在哪个阶段放弃」(见 [WORKLOG.md](WORKLOG.md) 6.83)。落点 `vendor/pingora-core` 的 `protocols::tls::boringssl_openssl::server::handshake_with_callback`:空 acceptor 下 `start_accept()` 返回 `Ok(false)` 恰好等价于「ClientHello 已解析」(证书回调只在解析之后跑),于是把 `start_accept` 与 `resume_accept` 两处失败的措辞分开(`before`/`after` ClientHello)就能把这一类一分为二。改动只碰已经打过补丁的那个文件;日志文本变成 `TLS accept() failed before/after the certificate callback: …`,本地单测改名成 `early_closes_split_at_the_certificate_callback`(两半各自钉死),`tmp/logs_check.sh` 加了两个阶段各打一次的轮次(第二段要等限流窗口翻过去),`docs/05` 的措辞与那句 CDN 结论一起改了。

- [x] **监听口不发 TLS 1.3 会话票**(2026-12-29 做完,见 [WORKLOG.md](WORKLOG.md) 6.85、6.86)。票密钥是 openssl 建 `SSL_CTX` 时随机生成的,没有交给后继进程的通道,换进程之后老票全解不开;而这个 openssl 不退回全握手,直接判 PSK 扩展不合法并掐断连接(`tls_parse_ctos_psk:bad extension`,相位「证书回调之前」),于是每次换进程之后访客的头一两次重连必失败,而访问日志里什么都没有 —— 管理页上就是「点两三次登录才进得去」。落点 `src/main.rs::tls_listener` 的 `set_num_tickets(0)`,代价是每条新连接多一个往返;`tls::tests::no_tickets_leaves_nothing_stale_for_the_next_process_to_refuse` 用「发 2 张票时第二次 `Reused`、发 0 张时无可复用」钉住是这个数在起作用。顺带把 401 的正文改成同时点名 bearer 头与 session cookie(原来只说 bearer,拿 cookie 的浏览器被指错方向)。

- [x] **访问行缺 `host=`:兜底 404 看不出是哪个域名要的**(2026-12-31 做完,验证数字见 [WORKLOG.md](WORKLOG.md) 6.138)。现网实测(部署机,含轮转日志):`site=catchall` 的 404 共 **23,085** 条,能归组的只有「连接地址 + UA + 路径」—— 排前几位全是自家测试(`curl/8.14.1` 从公网打、`127.0.0.1` 与本机 `curl/8.5.0` 打的边界与长路径用例),真实访客混在里面分不出来。**路径这一半其实已经有了**:引号里的 `"METHOD path proto"` 带 query,归一化改过目标时另有 `raw_target=`;缺的只有客户端**要的那个名字**(`site=` 是我们配的名字,不是客户端送的串)。
  方案(推荐):`AccessFields` 加 `host`,`format_text` 的 `key=value` 尾巴里贴在 `listener=` 之后、`site=` 之前(h2 取 `:authority`);值取客户端原样送的 authority,**转小写**(DNS 本来不分大小写,`sort | uniq -c` 才能并成一条)、按现有 `push_kv` 转义引号与控制字符、封顶 253 字节;没有 Host(h1.0)或 h2 没带 `:authority` 就 `host=-`。**每条都贴**,不做「只在跟命中的名字不同时才贴」:`server_names` 一个站点可以挂多个名字,条件式会让 `awk` 按域名分组分不全。代价量过:现网平均行长 **373 字节**,加这一格约 +21 字节 = **+5.6%**。JSON 格式同位置加 `host` 键。
  不做:带 `host` 标签的指标(基数由客户端决定,是自己给自己做放大)。
  验证:`format_text` 单测(有值 / 缺失成 `-` / 引号与控制字符转义 / 超长封顶),夹具新增一条「未知 Host 的 404 要把 `host=<那个串>` 记下来」,`docs/04` 的字段表(776 行那张)与 `clientsim/README.md` 的断言口径同步。
  不改代码期间的临时办法:明文口 `tcpdump -A tcp port 80` 直接看 `Host:`;443 上 Host 在 TLS 里,能看的是 ClientHello 的 **SNI**(与 Host 绝大多数时候一致)。

  **2026-12-31 做完:代码已验、已提交,数字见 [WORKLOG.md](WORKLOG.md) 6.138。**
  - 钉住的两条:① 没匹配到域名进了兜底,也要把客户端送的**原始域名**记在行里;② 匹配到域名的行 `site` 就不该是 `catchall`。② 不是待修的缺陷,是既有事实,已用夹具第 26 条钉死(19 条断言,全量 130 passed / 0 failed,见 [WORKLOG.md](WORKLOG.md) 6.137):已配置的名字 + 服务回 404 / 回 500 都还是 `site=edge-h1 upstream=origin backend=…`;明文口没有兜底站点时未配置的名字是 `site=-`;TLS 口上名字连证书都不覆盖则死在握手、**日志零条**;握手成功但 Host 不认识才轮到 `default_site`。
  - 兜底量的拆解同时做完了(同一条 WORKLOG):23,098 条里 **75% 是公网扫描器**直连 IP 或随便一个名字打 80/443,**24% 是自家测试**,**前置段 0 条** —— 兜底不是真实访客走错路。但正因为掺了 75% 噪声,`host=` 是把这堆行分开的唯一办法:现在只能按「地址 + UA + 路径」猜,单个畸形路径就占 5,035 条(22%)。
  - 已写(随 6.138 一起验完提交):`src/logging.rs` —— `AccessFields.host` 字段、`format_text` 的 `key=value` 尾巴贴在 `listener=` 之后 `site=` 之前、JSON 同位置加 `host` 键(21 → 22 键:`serialize_map` 的提示数、`Line` 的注释、键序测试的清单、`entry.len()`、整行断言一起改了),新增单测 `the_requested_host_is_logged_and_escaped`(有值 / 缺失成 `-` / `a\r\nb"c` 必须转义成 `a\rb\nb\"c` 且一行不能被拆成两行);`src/proxy.rs` —— `host_for_log()`(取 `host_of()`:`Host` 头原值,h2 没有 `Host` 时退绝对 URI 的 authority;`trim` 后为空记 `-`;按 `MAX_LOG_HOST_BYTES = 253` 在字符边界截断),取值点放在 `logging` 钩子里与 `client` 同处,所以**站点选定之前被拒的那一发(431)也带 host**;`docs/04-features.md` —— text 示例行、text 字段表新增 `host=` 行、JSON 的「固定 22 个键」与键表。
  - **与原方案一处偏离,别当笔误改回去**:原方案写「转小写」,实现成**原样不折叠大小写、不去端口** —— 要的是「客户端原始域名」,折叠大小写每请求还多一次分配。代价:`sort | uniq -c` 前要先 `tr A-Z a-z` 才能并组;若之后决定折叠,只改 `host_for_log` 一处。
  - ①–④ 都做完了:fmt/test/clippy 全绿;夹具第 26 条加了「`host=` 记的就是客户端送的那个串」三条(已配置的名字 / 未配置的名字 / 兜底那一发)与「超长 Host 截到 253 且仍是一个物理行」,第 25 条加了「431 那一发也带 `host=`」,`clientsim/lib.sh` 的形状注释补了 `rid=…` 与 `host=…`,Linux 容器 release 复跑见 6.138。
  - ⑤ 没做:部署机升级之后要在现网确认兜底行里出现 `host=`(生产只读,本轮没动它)。
  - 顺序照计划走了:`host=` 先落地,`unknown_host_action` 与 `rid=` 在同一次提交里跟上。
- [x] **兜底只跟 host 有关:已配置的名字不许落兜底,边缘自己答的错误要自带链路信息**(2026-12-31 做完,验证数字见 [WORKLOG.md](WORKLOG.md) 6.138)。口径先钉住:**进兜底的条件只有一个 —— 按 host 选不中站点,与路径无关**。代码里名字的选择是**按监听口**建的表(`reload.rs::table_in` 按 `listen_id` 取 `generation.tables[i]`,`router.rs::SiteTable::find_match` 走完 exact→wildcard→regex→`*` 才退 `default`);站点一旦选定就不可能再落回兜底:每个站点都自带根 location(`router.rs:773`「The root is there even for a site with no locations at all」),`match_location` 不会空手而回,而全仓 `error_page` / `intercept_errors` 命中 **0 行** —— 上游回的 4xx/5xx 是原样透传,没有任何「按状态码改答」的机制。所以「域名对应服务却看见 `site=catchall`」只可能是 host 这一层出的,部署机实测(兜底今天共 **468** 条,全 404:`web` 462、`web-tls` 6)只有三条路:
  1. **名字只在别的监听口上被认领**。现网实例:apex `rust-doc.com` 不在任何 `server_names` 里(2026-12-29 从内容站点删掉的),打 80 → `404 site=catchall`,打 443 → **连接直接死(TLS alert,`curl` 得 `000`),连访问行都没有** —— 这一条比兜底更瞎。
  2. **Host 缺失或就是 IP**(探针、直连 IP 的健康检查、扫描器、h1.0)。
  3. **前置回源用了我们没配的名字**。
  方案(全部只动 host 这一层):
  - `server.unknown_host_action: default-site | reject | redirect-https`,默认 `default-site`(现状不变)。`redirect-https` 的判据是「这个名字在**本服务**的其它监听口上被认领过,而那些口都是 TLS」→ 回 `301 https://$host$request_uri`,与整站 `redirect_https` 同形;`reject` 直接 404 且不进兜底站点(兜底站点是「谁都不认」的落点,不该替已配置的域名背 404)。
  - 边缘自己生成的响应(400/401/404/429/431/502/503/504)一律带 **`X-Orbweb-Request-Id`**,访问行同位置加 `rid=`(全仓现在没有任何请求号:`request_id`/`x-request-id`/`rid=` 都搜不到,用户报一个 500 只能靠时间 + IP + UA 去猜是哪一行)。上游自己带 `X-Request-Id` 时不覆盖,我们的头另起名字。
  - 未知名字的 404 正文里点名**客户端自己送的那个串**(`no site serves host=…`)—— 不是我们的内部信息,是对方送回来的,写死通用 404 才是把线索扔掉。
  - TLS 侧补一条:`Downstream handshake error` 那行带上 **SNI**(现在只有 `TLSHandshakeFailure context: TLS accept() failed` + 地址),否则「443 上有人要一个我们没有的名字」在日志里是零条。

  **2026-12-31 做完(四条全落地,见 [WORKLOG.md](WORKLOG.md) 6.138)**:
  - 判据落在 `router.rs`:`SiteTable::find` 改成 `find_match`,多回一个 `NameMatch`(exact/wildcard/regex
    命中是 `Named`,`*` 与 `default_site` 接走的是 `Default`)—— 只有 `Default` 与本口没有兜底的 `None` 才走
    这一档,所以「站点选定之后回 404/500」绝不会被它碰到。动作挂在 `SiteTable` 上,因此 `orbweb reload` 就生效。
  - `server.unknown_host_action` 三个值 `default_site` | `reject` | `redirect_https`。**偏离原文**:TODO 写的是
    kebab(`default-site` / `redirect-https`),实现取 snake_case —— 仓库里所有枚举都是 snake_case(`least_conn`、
    `auto_tls`、站点的 `redirect_https`),kebab 会被 serde 当场拒掉;单测钉住「拼错要报错且报错里列得出三个取值」。
  - `redirect_https` 用新加的 `HostClaims`:每张表各建一份(问题本身依赖「谁在问」),这个名字在本服务的其它
    监听口上被认领过、**且那些口全是 TLS** 才回 `301 https://$host$request_uri`;在明文口也服务、根本没被认领、
    请求本来就在 TLS 上,三种都退回 `default_site`。正则 `server_names` 也算认领。
  - `reject` 与「本口没有兜底」都走 `respond_no_site`:边缘 404,正文 `no site serves host=<客户端送的串>`,
    清洗与 `host=` 同一套(trim、253 封顶、控制字符换 `?`、空成 `-`)。
  - `rid=` 与 `X-Orbweb-Request-Id`:每发请求一个号(进程内计数打散后混进 pid,升级期间新老进程写同一份日志
    不会撞),访问行每发都写 `rid=<16 位十六进制>`;**只有 orbweb 自己作答的响应**同值带这个头,透传的上游响应
    与静态文件字节不带。名字故意不叫通用的 `X-Request-Id`,后端自己写的那个不顶掉。
  - 握手行带 SNI:`vendor/pingora-core` 三处错误文本句尾追加 `(sni <名>)` / `(no sni)`;分相位那半句一个字没动
    (错误窗口按 `after the certificate callback` 分组)。
- [ ] **SPA 的 `fallback` 把缺文件报成 200,和兜底无关,别混在一起看**。manju / rust-ws 的 `path: /` 都写了 `fallback: /index.html`(文档也写了「缺掉的文件也拿外壳」),于是 `/assets/app-abc.js` 缺了也是 **200 + HTML**,状态码里没有 404 这回事。收法不用等代码:给 `/assets/` 这类前缀单独加一条 `match: prefix_stop` 的静态 location(不写 fallback),缺资源就是诚实的 404 —— 纯配置活。

## 7. 验证方案

- [x] 前端:`cd web && pnpm test` 245 项 / 19 个文件(2026-12-30 复测,原记 226)(diff 计算、新建站点的 YAML 骨架、主题、查询状态、日志流的帧解析与续传、`/metrics` 文本的解析与差分/分位、折线图的坐标几何与渲染、CSRF cookie 的读取与写请求的注入、写请求的 `X-Orbweb-Note` 备注头、`listen:` 段的读/加/改地址、改每口的 `threads:`(插入/替换/删掉那一行,注释与邻居不动)与「文件里写的 vs 在听的」差值(地址与线程数两种)),`pnpm lint` 与 `pnpm build` 干净
- [x] 单元:`cargo test` **384 项**(2026-12-30 实测,本机 macOS,Linux 上 387;备注的 percent-decode 与压平换行与按字符截断;管理口在旧进程松手前 bind 不上时要等到 deadline、没人松手就放弃、等待期间被 stop 就结束;会话表:签发与解析、空闲滑动与绝对上限、撤销、上限淘汰;登录失败计数:分钟窗口、成功清零、超限后连对的 token 也等;静态回退只试一次、真实文件不被顶替、落盘的文件不被回落答案盖住、location 优先级、`server_name` 匹配、CIDR 判定、`real_ip_from` 的 XFF 链判定、配置解析与默认值、限速令牌桶、日志行与 `RUST_LOG` 指令解析、缓存准入与淘汰、Prometheus 渲染与直方图累积、条目级 YAML 编辑、日志环形缓冲的溢出与按 id 续传、静态路径解析与响应头排版的 1 秒缓存(软链接换向的窗口、文件改写后校验符立刻跟着变、新建文件立刻可见)、请求路径归一化(重复斜杠、`%2f`、点段都落在被守卫的那条前缀上;已经归一化的请求原样不动;解码与重新转义互逆)、TLS 握手回调的先后(TLS 1.3 先 ALPN 后证书回调,TLS 1.2 相反 —— 证书选择按这个先后分两种做法)、新落一个 fragment 算一次待应用变更而 `include:` 不认的文件不算、校验探针以 0600 落盘、`If-Match` 在拿到 apply 锁之后再核一次(版本被别的变更推走、盘上有一次没应用的编辑、条目级写入根本没碰那个文件)、被后端池或站点证书拒掉的入口文件退回写入之前的原文、CA 连上却不回话时每一次请求都有期限(单发 60s、轮询 240s,超时点名卡在哪一步,CA 自己的回答原样带出)、没写完就被放弃的磁盘缓存写入当场删掉自己的临时文件、缓存键的编码维度是能解的集合(`gzip, br` 与 `br, gzip` 同档,只写 `br` 的与写 `br, gzip` 的不同档,空头与 `*` 都算 `any`,读不出来的字节谁也不与谁共用;限速桶表的条数上限(灌进超过上限的键不再涨,挤掉的是最久没被碰的那个);磁盘缓存的并发写(两次回源校验不共用临时文件,大小不符时不删别人刚发布的条目);静态文件的解码前缀剥离、目录列表链接按字节转义(第一个 `/` 之前的 `:`)、区间个数封顶、类型表的解析与查表(nginx 的 `types { }` 外壳与行尾注释、`.css` 与 `css` 等价、带参数的类型原样发、同一扩展名后写的赢、五种写坏的行各种都点名行号)、配置指了哪张表就用哪张(默认路径不在安静用编进来的那份、自己指的路径不在是配置错误、表里有行写坏是配置错误、空串表示只用编进来的那份)、换一张表连每个文件的响应头排版缓存也跟着换)
- [x] 集成:orbweb + 多个 HTTP 后端,断言 LB 分布与权重、健康摘除与恢复、热加载期间请求不失败、日志重开、`real_ip_from` 让同一个 socket 在可信/不可信两个 listener 上得到不同结果、比一个读块更大的静态文件整包与分段都对得上字节(`tmp/m2_check.sh` 327 项 + `tmp/m3_check.sh` 353 项 + `tmp/cache_check.sh` 173 项 + `tmp/watch_check.sh` 31 项)
- [x] WebSocket 往返:`tmp/ws_check.sh` 45 项(裸 socket 自己写帧的编解码,`tmp/ws_echo.py` + `tmp/ws_client.py`)。101 与它转发的头、切换之后双向字节(小帧 / 66000 字节 / 分片 / ping-pong / close)、`concurrent` 的许可在隧道结束时归还、`access:` 在握手前就拒、`cache:` 不缓存 101、热加载不断已有隧道、`read_timeout` 会掐空闲隧道、TLS 上 h1 隧道而 h2 不隧道
- [x] 后端 HTTP/2:`tmp/h2_check.sh` 20 项。一个 orbweb 回源到自己(一个站点当前端、另一个当后端),前端只听明文,所以后端日志里的 `HTTP/2.0` 只可能来自回源那一跳;`h2: true` 与 `h2: false` 各断言一次,证明这个字段接在 ALPN 上,另外断言请求头、`Host`、80 KB 请求体(五个 h2 帧)原样到达与后端 500 原样回来
- [x] 管理页面:浏览器里走通「新建站点 → 校验 → 写回 → 立刻生效」,见 5.1(只读角色那一套后来删了,现在单账号 + 口令)
- [x] 浏览器登录:页面里填 token → `POST /login` → 顶栏出现身份与「退出登录」→ 写一次配置(带 `X-CSRF-Token`)→ 登出后同一 cookie 立刻 `401`;`document.cookie` 里只有 `orbweb_csrf`,凭据那条读不到
- [x] ACME:本地 pebble CA 跑通「下单 → HTTP-01 验证 → 安装 → 续期 → 热替换」全链路,含首次签发不自动发生(`tmp/acme_check.sh`,66 项)
- [x] 指标:一次抓取与真实流量自洽、`/readyz` 随后端全挂下去、日志级别热调(`tmp/metrics_check.sh`,61 项)
- [x] 镜像:`docker build -f deploy/Dockerfile -t orbweb .` 实建通过 —— 镜像里的二进制 25.8 MB(`orbweb 0.1.0`),容器里 `GET /ui/` 回 200,`/ui/assets/index-<hash>.js` 与宿主机 `web/dist` 那份 md5 相同。页面是内嵌进二进制的,所以 `web` 那一阶段(node:24-alpine 里 `pnpm install --frozen-lockfile && pnpm build`)缺一不可;口径见 docs/05 的 Docker 一节
- [x] 升级验证:二进制升级(fd 继承)期间持续打流,断言 0 连接错误(`tmp/upgrade_check.sh` 55 项,Linux 容器 + 部署机各一遍),见 [WORKLOG.md](WORKLOG.md) 6.2、6.3、6.7 与 6.8
- [~] 基准:与 nginx 同机对比跑过七轮容器 + 一轮部署机(`tmp/bench_linux.sh` 静态+反代、`tmp/proxy_profile.sh` 反代专用,数字见 [WORKLOG.md](WORKLOG.md) 6.2)。静态第一轮慢 3–12 倍,查清是每请求三次阻塞池往返,修完新建连接那格已反超 nginx,keepalive 当时仍差 2.5 倍。反代第二轮的「低 12–25%」在第三轮查到底是分配器(on-cpu 早已齐平),换 mimalloc 之后 2 worker keepalive 54.7k 对 nginx 56.7k(−3.6%),新建连接仍低 15%,但 4 worker 起新建连接反超。延迟用 `wrk` 量了百分位:P99 1.66ms 对 nginx 1.26ms,**「P99 更低」与「内存显著更小」两条都没达成**(31.6 MiB 对 13.4 MiB),按实数记在 6.2。第四轮把静态 keepalive 从 66.9k 提到 97.8k(路径解析与响应头排版各缓存 1 秒,`strace` 数出来的系统调用与 nginx 齐平),真机 Linux 上的数字待补。6.7 另有一轮**同容器 A/B**(改前 `ecebba5` 与改后各三遍、顺序交错):四格全在同一二进制自身的重复散布之内,nginx 对照自己摆 5.6% —— 吞吐读不出变化,能读出来的是每请求分配次数(访问日志开着时 102 → 66)。第五轮(6.2)在夹具里加了 `server.file_cache` 那一格(静态 keepalive 95 092 → 122 088,+28%)并把百分位改由 `hey` 量,`ab` 只留吞吐与均值。**线程口径那一改(6.52、6.53)把夹具一起修完并重跑了一轮(6.55)**:原先 `threads` 是按 listener 乘的(夹具 `threads: 2` × 3 个口 = 6 个 worker),改成总预算后同一份夹具会掉到 1/1/1 = 3 个 worker,静态 keepalive 会读成 50 097(−47%)—— 那是夹具不是回归;主夹具改成要 6 个(每口 2 个,与 nginx 分给每个口的 2 个 worker 按口对齐)之后重跑,除 `file_cache` 那两格 −5.4% / −7.0%(在 6.7 量过的自身散布 ±5.6% 之内,读成待复测)外全部与第五轮齐平,线程列也对回 12 / 7。另外 `tmp/bench_linux.sh` 加了 `cpu_budget()`(读 cgroup 配额,`nproc` 在 `--cpus 2` 的容器里仍报 10,头部那行打的是 `10 cores, CPU budget 2`)与「`--cpus 2` 那一档」的说法,**超配额被 CFS 限流这一形状也量过了(6.56)**:同一容器同一二进制,`threads` 2 → 8 让静态带日志 keepalive 68 124 → 53 306(−21.8%)、新建 −32%、hey P99 58.7 → 76.9 ms,容器 `nr_throttled` 0 → +164 次,而同轮 nginx 2 worker 两遍都是 18 万上下 —— 6.52 引用的外部那组「8 线程吞吐低 21%」对上了自己的数。h2 那一族在 6.117 量齐(同一生成器 `h2load` 与 `h2load --h1` 打同一批 TLS 口):orbweb 静态 h2 比 h1 慢 10.3%(90 188 / 100 538)、反代慢 6.7%(62 387 / 66 864),nginx 静态 h2≈h1(+0.4%)而反代 h2 −10.1%;同一轮的 ab 表是静态 P1 修完后的干净重测(机器不忙,同机 nginx 回到 17–18 万区间):静态 keepalive −78.2% → **−7.7%**、带日志 keepalive −73.1% → −3.2%,最差格换成内存缓存 keepalive −63.8%(与历史 −60.1% 同量级,是缓存读路径的形状)

## 8. OpenAI 兼容 AI API 代理(已实现,2026-12-31)

- [x] `locations[].ai_proxy`:三个字段(`base_url` / `upstream_api_key_env` / `client_api_key_env`)把「转发到某个 OpenAI 兼容网关」收进一条 location,替代自己拼 `upstream:` + `rewrite:` + 头改写。两把密钥都只写**环境变量名**,配置文件里没有密钥;`client_api_key_env` 不给就是客户端自带密钥的透传站点,给了就是固定上游密钥(客户端 Bearer 不对直接 401,上游一个字节都收不到,因此不产生计费;替换模式缺环境变量 → 503,绝不退化成透传)。字段表见 `docs/03`,行为见 `docs/04`,方案与逐项实测见 [docs/14-ai-api-proxy.md](docs/14-ai-api-proxy.md)
- [x] 路径、请求与响应透传:SSE **提前转发**(第一个事件不等第二个,实测 `starttransfer` 毫秒级而整条流跑满上游节奏);非幂等请求**由构造保证只尝试一次**(合成池 `retries: 0`,POST 不会被重放到第二个网关);上游途中掐断时客户端看到的就是截断本身 —— 不补 `data: [DONE]` 那样的成功结尾,也不在半个流后面接一个 JSON 错误体,真实原因在访问日志的 `err=`
- [x] 域名上游:`src/dns.rs` 负责语法与解析,`servers` 收 `host:port`(含 `[ipv6]:port`),每 60 s 重新解析、失败就用上一批地址(旧地址不退场),超过 180 s 按窗口升 error;TLS 强制校验、SNI 取 `base_url` 的主机;三条指标 `orbweb_dns_backend_addresses` / `orbweb_dns_address_age_seconds` / `orbweb_dns_failures_total`(第 1 步当时只有日志,12-31 补齐,见 WORKLOG 6.116);日志与管理口都不出现密钥值(夹具 grep 两把密钥 = 0)
- [x] 验证:`tmp/ai_check.sh` **34 项断言**(一个按路径分四种形态的流式上游:正常 / 静默 / 半途中断 / 慢慢流),macOS(debug)与 Linux 容器(release)各 34 ok / 0 bad —— 被拒的请求上游零请求、上游收到的是网关的凭据而不是客户端的、去前缀且 query 原样、SSE 时序、静默到 `read_timeout` 回 504 且只尝试一次、断流后客户端只拿到上游真发过的那点、客户端取消后进程与站点都还在、`upstream_attempts_total` 与到达上游的请求数相等(整轮零重试)、`/readyz/details` 里出现 `ai#<站点>#<下标>`。页面有第四个「回什么」选项「AI 网关」(浏览器实测)。**没跑**:部署机真机(部署机上的构建是旧 schema、不认 `ai_proxy`,那台机器没有编译环境)、回源走 HTTP/2(合成池现在固定 h1)

## 待决策(需拍板)

| 项 | 选项 | 建议 |
| --- | --- | --- |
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
| 路径匹配与归一化的边界 | 维持「归一化 + 解码后匹配」/ 再往 nginx 的那套靠 | **待专门处理**(2026-12-28 记)。前置那条已清:h2 归一化丢 `:authority` 的修复已部署上部署机,真机读数 h2 `//` 404 → 200、`//admin` 两边一致(见 [WORKLOG.md](WORKLOG.md) 6.57);口径先定死:内部一律归一化(匹配、文件映射、回源、缓存键读同一份),原始拼写只留在访问日志的 `raw_target` 一格,`$request_uri` 与 nginx 同名变量的差别写进 `docs/04`(见 [WORKLOG.md](WORKLOG.md) 6.65)。剩下的「哪些写法算同一条路径、兜底站点该不该接住它们」等线上攒到真实样本再定,不预先加规则 |
| 部署机上要不要按口点名线程数 | 维持 `server.threads: 4` 两口平分(现状)/ `web: 1` + `web-tls: 3` | **待定**。6.57 之后线上是 2+2(4 核,刚好压满);`web` 口上 6 个站点里 `book`/`manju`/`rust-ws` 都是 `redirect_https: true`,只答 301,按 6.53 的用法它拿 1 就够,多的两个给 TLS 口。要动是一次配置写回 + 一次 `--upgrade`,先看 TLS 口的忙时曲线再拍 |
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
| 5 | **静态热路径每请求一次 `spawn_blocking`,容器里吞吐掉到 1/4**(P1,`src/proxy.rs::static_io`,`ef5631e` 12-28 引入)—— **已修**(2026-12-30,按实测读耗时选路,过程见 WORKLOG 6.106;残留见「已知未修的小问题」最后两条) | 4 KiB 热文件 keepalive 那一格,同一台 10 核容器、同一份夹具、同一个二进制:**走阻塞池 25 759 / 26 016 RPS、133 线程、RSS 99.8 MiB;把那一跳放回 worker 107 687 RPS、32 线程、RSS 60.5 MiB**(同轮 nginx 117 640)。线程直方图说清是谁:负载下 103 个线程名 `Pingora HTTP Pr`(那个 runtime 的 tokio 阻塞池),空闲时总共才 7 个。64 槽闸门 + tokio 默认 512 的阻塞池上限意味着**线程数随 I/O 延迟长,不随 CPU 长**,慢文件系统(NFS/网络盘)上更难看。两条出路要选一条并配测量:①小文件(如 ≤1 MiB)整条路径留在 worker,大文件才进池 —— 与 nginx 同口径,代价是慢盘上会占住 worker;②保留这一跳,但把 `max_blocking_threads` 收到与 CPU 相称,并让"排队中"可见(指标里现在只有 `static_io_rejected`/`static_io_cancelled`)。定这条之前先补一个 A/B:同一份夹具在**慢盘**上跑一遍,否则「①会不会在 NFS 上把 worker 全占住」只是推测。过程见 [WORKLOG.md](WORKLOG.md) 6.104 |

| 6 | **`first_request` 恒为 `true`:`65686ff` 那一对分支只剩一条**(P3,`vendor/pingora-proxy/src/lib.rs:1662`) | 判定用 `prev_user_ctx.is_none()`,而 `user_context` 只有 `HttpPersistentSettings::apply_to_session` 会填,前提是 `ProxyHandler::persist_connection_context` 返回 `Some` —— orbweb 没实现它(默认 `None`,h2 会话连该字段都没有),于是走到 `await_drop` 的连接一律走 `FIRST_REQUEST_SETTLE = 250ms`。**评审最初推断「闲着的 keepalive 不再当场退役、每次停机多付 250ms」,实测推翻了**:停在 keepalive 上没在出请求的连接根本不经过 `await_drop`(在 `read_request` 里被广播直接丢),容器实测 `grace_period: 6s` 下挂着一条空闲 keepalive 停机 **0.02 s**,夹具 `tmp/shutdown_check.sh` **13 条全过**;广播那一刻正在出请求的连接照旧 200(0.24 s)。剩下的只是「第 N 条也享受 250 ms 宽容」,方向对客户端有利。**判据已恢复**(2026-12-30):`src/proxy.rs` 实现了 `persist_connection_context`(挂一个不读值的标记),pingora 的 `first_request` 从此只在「这条连接真的还没服务过请求」时为真;h2 仍漏(h2 不调这个钩子,流不是连接),那是 pingora 的限制。`tmp/shutdown_check.sh` 13 条全过:闲着的 keepalive 停机 0.05 s,广播之后才到的第一个请求照旧被服务且沉降窗口仍在(0.22 s)。**仍未补**:vendor 那条 `only_a_first_request_outlives_the_shutdown_broadcast` 还是直接调 `await_drop(false)`,绕开判定本身 —— 要补一条走真实 duplex 流的测试才有意义 |
| 7 | **要不要真开 h2c**(P3,`src/main.rs:769-780` 没设 `HttpServerOptions.h2c`) | 页面那一半已修完:监听口页对明文口显示 `h1`(`web/src/listeners.ts` 的 `protocolOf`,测试钉在 `web/src/listeners.test.ts`,`docs/09` 同步)—— 别让页面声称一个监听口不收的能力。剩下的只是功能决定。2026-12-30 实测:明文口收到 h2 连接预置回 `HTTP/1.1 400 Bad Request`(pingora 的 `h2c` 默认关,orbweb 从未打开),`tmp/grpc_check.sh` 早就记过同一形状,是 `docs/04` 的协商表先前写错了 —— 表已订正。剩下的决定只有一个:要不要真支持 h2c(`options.h2c = true`,内网省 TLS 握手才用得上;开了就要管 h2c 的连接前探测,以及明文口上 h1 与 h2 混用怎么分) |
| 8 | **`ReloadableTable::swap` 在原子发布之后仍钉着第 0 代站点表**(P3,`src/reload.rs:43/79/93/1170`,`b8d50fb` 留下的旧字段) | `swap` 只在 `ReloadableTable::new` 里 `from_pointee` 填一次,绑过 runtime 之后 `load()` 永远走 runtime 分支,全仓再无 `swap.store` —— 于是第一次 reload 之后第 0 代 `SiteTable`(编译好的 `RouteTree`、全部 `Regex`、每个 location 的 `StaticSite` 及其 `resolve_cache`/`header_cache`)被 `swap` 的 `Arc` 永久持有,每个监听口一份,进程寿命内不释放。功能没坏(没有读者会读到旧表),但它是「同一份状态两个来源」的隐患:以后谁再加一个 `swap` 读者,读到的就是第 0 代。**已修**(2026-12-30):`swap` 改成 `ArcSwapOption`,`Reload::new` 在把每一个监听口绑到 runtime **之后**才 `store(None)`(在那之前 `load()` 还要靠它兜底),于是启动那一代表只剩发布出去的 runtime 代持有。单测 `the_listener_does_not_pin_the_start_up_table` 用 `Arc::strong_count` 钉住:修前 3(自己 + 那一代 + 手上引用),修后 2 |

### 已知未修的小问题
- **请求头字段个数上限**——**已做**(2026-12-30,`server.max_request_headers`,见 WORKLOG 6.134):默认 `256` 就是 vendored 解析器的槽位数(实测 256 个字段解析得出、257 个解析不出,所以不写不改边界),超限边缘回 `431` 并留访问行;解析器另留 64 格护栏(`HEADER_COUNT_HEADROOM`),超出护栏仍由 pingora 挡下(`400`、无访问行)。为此 vendor 加了 `HttpServerOptions.max_request_headers` 与 `HttpServerV1::set_max_header_count`,槽位数组超过 `MAX_INLINE_HEADERS`(320)改走堆上;h2 没有对应的个数限制(协议层只限解码后的字节数),但计数在 `request_filter` 上做,两个协议同一条线。

- **请求头上限**——**已做**(2026-12-30,`server.max_request_header_size`,见 WORKLOG 6.130):默认 `1m`(正是 pingora 原先写死的那个数,不写就不改行为),超限在 `request_filter` 边缘回 **431** 并留访问行、不转发;解析器的护栏放到「限额 + 64 KiB」(h1 走 vendor 新加的 `HttpServerOptions.max_header_size`,h2 走现成的 `h2_options`),所以限额之内的 oversized 请求都能被「看得见地」拒。原来那条记录里的形状仍然成立(128 KB ~ 1 MiB 这一档以前是收下转发、源站拒 → 客户端 502 + 每请求一行 ERROR),现在这一档回 431。残留的头数量已做成配置(见上一条)。改之前的形状与两处口径订正记在 WORKLOG 6.129 / 6.130(其中「h2c 带 100 KB 头连状态行都没有」一句是错的:那是明文口不收 h2c,与头上限无关)。
- **同一状态码的 ERROR 一个窗口只有一行**(设计如此,不是漏):`vendor/pingora-proxy/src/lib.rs` 的 `log_window` 按 `proxy-final:<status>` 合并,计数搭在下一行上。看板问「这一发为什么没有 ERROR」的答案在这里 —— 逐发的凭据是访问行的 `err=`。`clientsim/README.md` 的「加一个用例」已经把这条写成断言口径(`err_class_seen <状态码>`)。

- 静态选路的两个阈值(就地做 ≤ 25 µs、走门禁 ≥ 250 µs)是在**一对**文件系统上定的:容器层(热页缓存,open+close 1.6 µs)与宿主机 bind 挂载(112 µs)。换一种存储(NFS、慢 SSD、冷页缓存)最优点可能不在这里,而现在能看见跑在哪一头(`orbweb_static_io_mode`),所以要调有依据。**残留**:慢挂载上自适应比纯阻塞池低约 6%(10 549 / 10 686 对 11 306 RPS),因为偶发的快读会把 EWMA 拉回就地做那一侧。
- `orbweb_log_dropped_total{reason="disk"}` **按事件计数,实际一次最多丢一整块 ≤64 KiB 缓冲**(`src/logging.rs` 写失败时 `BufWriter` 连同缓冲一起 `remove`,`flush_all` 里 flush 失败同理,都只 `fetch_add(1)`;stderr 那一侧是按行数累加的)。`docs/10` 与 HELP 的措辞是「Log lines accepted and then dropped」,盘满恢复后拿它对账会看到个位数而实际丢了几百行。要么给每文件加行数计数,要么把口径改成「失败事件次数」(改口径最省事,已按后者写 `docs/10`?—— 未改,先记)。
- `server.log_flush` 现在只是写线程空闲时的唤醒节拍,**没有 nginx `buffer=… flush=…` 那个「缓冲上限」语义**(写线程每轮排空后无条件 `flush_all()`)。文档已按事实订正(`docs/03`/`docs/04`/`docs/05`/`docs/12`)。真要那个语义,得让 flush 只在「本轮确实排空且不在饱和」时发生,并复测 `logged` 那一格(第九轮量过这一格的睡眠/唤醒成本:没有 200 µs 自旋窗口时从 78.8k 掉到 60.4k)。

- ~~`orbweb run --test` 在入口配置解析失败时还去读 last-good 快照,多打一行 `<config>.last-good: no complete snapshot`~~ —— **已修**(2026-12-30,见 [WORKLOG.md](WORKLOG.md) 6.102):`cmd_run` 在 `test` 时直接用入口文件自己的报错退非零,不再碰快照目录。写侧本来就不发生:`write_last_good_checked` 在 `bootstrap()` 之后,而 pingora 对 `--test` 在 `bootstrap_services.rs:207-209` 直接 `exit(0)`(2026-12-30 核)。
- `vendor/pingora-core/src/protocols/tls/rustls/server.rs:104` 那句同名 `TLS shutdown failed` 没开日志窗:当前只编 `openssl` feature,该路径不编译,所以先不动。
- 管理口那几条**需要凭据才会到**的 `refused`(写配置被拒)没开窗:刷不出来,优先级低。
- 管理口不参与 fd 交接:旧进程排空到一半才放手,交接期间有 3–6 秒登录本身就失败(`src/main.rs:868-870` 等的是 `grace_period + shutdown_drain + 5s` —— 排空改成两段之后公式多了一项,`src/onexit.rs` 的注释同步订正)。socket activation 也**没有**把管理口接进去(`deploy/orbweb.socket` 只管 80/443),普通 restart 之后仍要重登,只是空窗从 3–6 s 缩到 restart 本身那 0.2 s 量级。
- 管理会话在进程内存里,任何新进程都要重登一次。跨进程会话(共享介质)是独立议题,未排期。
- ~~相对路径的基准不一致:`sites[].tls.cert`/`key` 按**进程当前目录**解析,而 `listen[].tls.*` 按所在文件~~ —— **已修**(2026-12-30,见 [WORKLOG.md](WORKLOG.md) 6.102):统一到**所在文件**,站点那一侧也走 `absolutize`,与 `include`/`root`/`basic_auth.file`/`listen[].tls` 同一条规则。生产里站点证书都写绝对路径,行为不变;`conf/full-example.yaml` 里站点那两条因此从 `conf/certs/…` 改回 `certs/…`,docs/03 与 docs/17 的基准表同步。**注意**这是行为变化:谁要是靠 CWD 解析站点相对证书(开发机上从仓库根跑),升级后要改成按配置文件算。

- ~~校验探针的报错与磁盘上的文件名不一致(报错说 `<入口文件>.probe`,实际写的是 `<入口文件>.probe.<pid>.<序号>`)~~ —— **已修**(2026-12-30,见 [WORKLOG.md](WORKLOG.md) 6.102):报错不再报一个具体探针文件名(那名字带 pid 与序号,而且报错读到时已删),改成 `cannot write a validation probe next to <入口文件>: <原因>` —— 失败的原因是那个**目录**不可写,所以点名运维手上有的那个文件。docs/05 引用的两处一起改了,并加一条单测(目录 0500 时断言报错里出现入口文件名、不出现 `.probe`;root 下目录权限挡不住写,那条测试自己跳过)。
- **gRPC 到明文后端不通**,而且不是配置能补的:`upstreams.*.h2` 只改 ALPN,回源协议按协商到的 ALPN 选(`vendor/pingora-proxy/src/lib.rs:512` 的 `is_none_or(min_http_version == 1)`),没有 TLS 就没有 h2。实测(`tmp/grpc_check.sh` 2026-12-30):h2-only 的明文后端收到的是 h1 请求行,回 `invalid HTTP version`,九项全 502。要支持得让 pingora 对明文对端做 h2 prior knowledge —— 动 vendor 的回源协议选择,不是加一个配置键。**当前口径**:gRPC 必须 `tls: true` + `h2: true`,已写进 `docs/01` 能力矩阵与 `docs/03` 的 `h2` 那格。
- **明文监听口不收 h2c**:pingora 有 `HttpServerOptions.h2c`,orbweb 没开(`src/main.rs:760` 那份 options 从默认值填起),实测把 h2 连接前缀发到明文口得到 `HTTP/1.1 400 Bad Request`。`docs/03` 原来写「h1 与 h2c 都收」是错的,已订正。要不要开是个产品决定(开了以后明文口要能区分 h1 与 h2c,`tmp/grpc_check.sh` 那条断言就得翻向),先记着。
- `h2: false` 配 gRPC 后端是**静默损坏**:h1 的 trailer pingora 不读(`proxy_cache.rs:757` 自己写着 "h1 trailer is not supported yet"),后端响应 200 与 body 都到,只有 `grpc-status` 没了,客户端分不清成功失败。`check` 层面判不出「这个后端是 gRPC」,所以只能在文档里写清(已写);真要拦得给后端加一个「期望 h2」的显式声明,再在 `check` 里对 `h2: false` + 该后端 warn。
- 已推历史里那几行 `WORKLOG.md` 的本地私有信息(主机别名、公网 IP、账号目录路径):12-29 那次「GitHub 侧已清理」是**错判** —— 复查 tip 时部署机与两台操作机的公网地址仍在 `WORKLOG.md` 的 5 行里(已按 `203.0.113.x`/`192.0.2.x`/`198.51.100.x` 换成文档段)。已推的历史与别人的 clone 清不掉,这一条只能靠新行守住;tip 上现存的那几行已就地替换。*(2026-12-30 定的口径)。往后只守新行 —— 落笔之后按 AGENTS.md 规则 10 扫一遍。`src/access.rs:543` 里那个 RFC1918 文档段的测试地址会命中扫描正则,属误报。
- ~~前手被冻住时 `--upgrade` 挂住~~ —— **订正**(2026-12-30 重跑探针):没挂。前手被 `SIGSTOP` 冻住时新进程等满 6 秒自己退非零(退出码 1,`Bootstrap failed on error: EAGAIN, exiting.`),`MAX_RETRY` 那道闸正常生效(收 fd 的监听 fd 带 `SOCK_NONBLOCK`)。真正的问题是那句报错没信息量,已修:等之前一条 `info!` 说在等什么、等多久,失败时一条 `error!` 说清前手活着但没递的三种可能(被冻住 → SIGQUIT 排在队列里 / 还在排空 / 用了 SIGQUIT 以外的信号)以及「前手继续服务、新进程不启动」,见 WORKLOG 6.95。
- ~~last-good 旧代不回收~~ —— **已修**(2026-12-30,见 [WORKLOG.md](WORKLOG.md) 6.101):快照目录只留**当前代与前一代**,更早的在指针切换之后自动删;目录名里的 pid 还活着的代(别人正在填)不删;写失败那一支自己删掉半成品,不再留一个永远不会被 publish 的目录。`docs/13` C04 的剩下半段(旧格式不自动迁移)照旧 —— 升级后先用有效配置正常启动一次,确认新快照写成功再依赖回退。
- fd 交接的对端认证 —— **已修**(2026-12-30,见 [WORKLOG.md](WORKLOG.md) 6.100):接收口 `0666` → `0600`;两端各读一次 `SO_PEERCRED`(接收端只收同账号或 root 送来的 fd,拒掉其余并继续等合法对端;发送端在 `sendmsg` 之前先看对面是谁,账号不对一个 fd 都不发);accept 到的连接改非阻塞带期限读 —— 连上来不发一个字节的进程从「永久占住这次交接」变成「消耗一次 2 秒尝试」。剩下的边界是同账号里的两个进程区分不了,已写进 `docs/11` 已知限制。`check` 与启动对任何账号可写的 socket 父目录各警告一次(`conf/orbweb.yaml` 用 `/tmp`,所以开发机上会看到这一条)。

## 里程碑

| 里程碑 | 内容 | 退出标准 | 状态 |
| --- | --- | --- | --- |
| M1 | 第 1 节 MVP | 多站点 + TLS + LB + 健康检查,配置错误可 `check` 出来 | **已完成**,见 1.1 验证记录 |
| M2 | 第 2 节 nginx 基础功能 | nginx 常用指令集覆盖,热加载与零停机升级通过打流验证 | **已完成**(压缩按计划先不做,后来补上了,见 2.1 末尾与 `tmp/m2_check.sh`);热加载已打流验证,零停机升级已在 Linux 容器与部署机上打流验证(`tmp/upgrade_check.sh` 55 项,见 [WORKLOG.md](WORKLOG.md) 6.2、6.3、6.7 与 6.8) |
| M3 | 第 3 节动态配置 + Admin API | 不 reload 改站点/后端并生效,变更可回滚 | **已完成**:站点级改动、乐观锁(含「磁盘上有一次没应用的编辑」那道闸)、审计、回滚、后端摘除/恢复已过 `tmp/m3_check.sh`(238 项),purge 已过 `tmp/cache_check.sh`(77 项);新增 upstream 仍是结构性变更,要 `--upgrade` |
| M4 | 第 4 节 ACME | pebble 全链路通过,真实域名签发+自动续期 | **pebble 全链路已过**(`tmp/acme_check.sh` 47 项,首次签发手动触发);**真实域名签发已过**两次(生产 LE,一次穿过 Cloudflare、一次 `backrun.cn` 直连,见 [WORKLOG.md](WORKLOG.md) 6.3);自动续期待窗口打开(预置进来的证到期前 30 天;orbweb 自己签的那张 2027-02-22 进窗口) |
| M5 | 第 5 节 Web UI + 第 6 节可观测性 | 浏览器完成建站→签发→看指标全流程 | **已完成**:页面内嵌在 admin 口的 `/ui/`,浏览器走通「新建站点 → 校验 → 写回 → 立刻生效」与 `viewer` 只读(见 5.1);可观测性 55 项(`tmp/metrics_check.sh`)。日志实时流已做(`tmp/logs_check.sh` 35 项),指标图已做(浏览器里对着 127/s 的流量验过四张图与窗口/筛选/暂停),签发本身仍要人点第一次 |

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
./tmp/watch_check.sh                              # 配置 watcher 31 项断言,约 70s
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
