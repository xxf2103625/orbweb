# orbweb — TODO

基于 [pingora](https://crates.io/crates/pingora) 的 nginx 类高性能反向代理:多站点动态配置 + nginx 基础功能,进阶支持 ACME 证书自动签发/续期与 Web 配置管理。

## 0. 基线与事实(已核实)

| 项 | 结论 |
| --- | --- |
| pingora 最新版本 | crates.io `0.9.1` |
| 本地参考源码 | `本机一份 pingora 源码 checkout`(workspace,`pingora` crate 为 `0.7.0`,阅读 API 用,依赖版本以 0.9.1 为准) |
| pingora 可用模块 | `pingora_core`、`pingora_http`、`pingora_proxy`(`ProxyHttp` trait)、`pingora_load_balancing`、`pingora_cache`、`pingora_timeout` |
| feature 开关 | TLS:`openssl` / `boringssl` / `s2n` / `rustls`(互斥,只能选一个);扩展:`proxy`、`lb`、`cache`、`time`、`connection_filter` |
| ACME | pingora **无内建 ACME**(`pingora-acme` 未发布)。候选:`acme-lib 0.9.1`、`instant-acme 0.8.6`、`rustls-acme 0.15.4`(rustls 专属) |
| 可选 LB 算法 | `selection::RoundRobin`、`selection::Random`(两者都是 `Weighted<…>`,**尊重 weight**)、`selection::Consistent`(ketama,做 ip_hash);**pingora 0.9 没有 least-conn**,需要时自实现 `BackendSelection` |
| 后端池必须跑后台服务 | `LoadBalancer` 的后端集合由 `BackgroundService` 首次 `update()` 填充;即使没有健康检查也必须 `background_service(...)` 注册,否则池为空 → 全部 502 |
| 头名大小写 | `insert_header(&HeaderName, …)` 上线是小写;要保留配置文件里的写法需传 `Bytes`/`String`(见 `router::HeaderEdit.wire`) |
| `ServerConf.max_retries` 是**总尝试次数** | 循环是 `while retries < max_retries { retries += 1; proxy_to_upstream() }`;填 0 表示「一次都不碰上游」,响应头都不会写 → 客户端拿到空回复 |
| `Opt.test` 不做真正预检 | `bootstrap()` 里 `if self.test { exit(0) }` 发生在建 socket 之前(`bootstrap_services.rs:207`),端口占用/证书解析错误都测不出来 → orbweb 自己实现 `preflight()` |
| 端口重复 = 延迟 30 s 的 panic | `bind_tcp` 对 `AddrInUse` 重试 30×1 s(`listeners/l4.rs:62`),然后 `listeners.build(..).expect("Failed to build listeners")`(`services/listening.rs:293`)在服务内 panic,此时其它监听口已在收流量 |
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
- [x] `location` 匹配:`exact` > `prefix_stop`(`^~`) > `regex`(声明顺序) > 最长 `prefix`,与 nginx 一致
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
- [x] **brotli 的响应是断的(部署机上才发现)**:部署机 上开了 `brotli: true` 之后,`curl --compressed` 一切正常,而 node 与 brotli 参考工具对同一份字节说 `unexpected end of file` / `corrupt input` —— 浏览器会给 `ERR_CONTENT_DECODING_FAILED`。原因在 pingora:`compression::brotli::Compressor::encode(.., end=true)` 收尾调的是 `CompressorWriter::flush()`,那是 `BrotliEncoderOperation::Flush` —— 缓冲里的字节全出来、也对齐到字节边界,但**最后一块没被标成最后一块**,只有 `finish()` 会写那个标记,而它从不被调用。libbrotli 到 EOF 就把已解出的数据交出去,所以 curl 看不出毛病;要求流必须闭合的解码器看得出问题。修法在 orbweb 这一层(`proxy::Encoder::encode`):编码是 brotli 且这一段是最后一段时,在压缩器输出后面补上「空的最后一块」—— `ISLAST` + `ISLASTEMPTY` 两个比特按 LSB 在前写进一个字节,就是 `0x03`;补一个字节让参考工具接受整份流并还原出原文件(实测 162 字节 → 358 字节,md5 一致)。gzip 与 zstd 的压缩器自己写页脚,所以只有这一档要补,补错了反而把好的体弄坏 —— 三个编码各有一条用严格解码器的单测(`brotli::Decompressor` / `flate2::GzDecoder` / `zstd::stream::decode_all`),外加一条「把那个字节去掉就必须解不开」的反向断言,免得以后有人把它删了还算通过。回源与静态两条路径共用这个编码器,harness 里两条各验一次(`m2_check.sh` 用参考工具解)

- [x] **`Server: orbweb`**(自查补齐):`101 Switching Protocols` 也盖 —— 隧道上客户端只看得到这一份头,`is_informational()` 把 101 一起挡在 `response_filter` 的改写之前,于是后端写在握手上的名字(`ws-backend/1.0`,固定测试里加了它)会带满一整条连接;握手仍不吃 `clear_*`/`response_headers`(那是响应的改写)。剩下三张改不到,都发生在钩子跑起来之前,已写进文档:请求头解析不出来(如 `curl https://host:80`)→ pingora 自己写 400 带 `Server: Pingora`;`CONNECT` → pingora 自己写 405(没开 `allow_connect_method_proxying`);管理口上同样的解析失败由 hyper 兜底,那张一个头都不带
- [x] **`Server: orbweb`**:每一个响应都带,回源的响应由此盖掉后端写的(`gunicorn/21.2`),pingora 的错误页由此不再写 `Server: Pingora`(orbweb 侧的 `respond_error` 自己拼那份头),管理口的每个响应(含 `/ui/` 与未匹配的 404)由一层 axum 中间件带上。写在 `clear_response_headers`/`response_headers` **之前**,所以两者仍然说了算:`clear: [server]` 一个都不发,`response_headers: {server: x}` 换成 x
- [x] 响应缓存(内存部分):location 级 `cache`,`pingora-cache` + 自带内存存储(`server.cache.max_bytes` 预算,满了按 LRU 淘汰);准入跟随上游 `Cache-Control`(`s-maxage` 优先、`no-store`/`private`/带 `Authorization` 的请求不存,带 `Vary` 的要 location 用 `cache.vary` 声明了同一批头才存,`no-cache`/`must-revalidate` 存下来但每次回源校验)与 `Expires`(只它一个也按它存,已过期或无法解析则不存),`max_ttl` 封顶,`default_ttl` 兜底,`stale-while-revalidate` 可配(上游 `must-revalidate` 时关闭);请求带 `Cache-Control: no-cache`/`max-age=0` 一律 BYPASS 回源;同键回源由 cache-key 锁合并,等锁上限 1s,过期条目在 stale 窗口内由一个请求后台刷新、其余吃旧 body;`X-Cache: HIT/MISS/STALE/REVALIDATED/BYPASS` 便于排查。未做:磁盘后端(当时 `purge` 接口与 `Vary` 变体键也还没做,现在都有了,见下面两条)
- [x] `stale-if-error`:上游报错(连不上、超时、5xx)时,还在窗口里的过期条目自己顶上去,客户端拿到旧 body 加 `X-Cache: STALE`(带 `Age`)而不是 502。窗口从**过期那一刻**起算;数值是上游 `Cache-Control` 优先、location 的 `cache.stale_if_error` 兜底、再被 `max_ttl` 夹住。顺带补齐 RFC 9111 §4.2.4 与 §5.2.2.9 的覆盖判定:`must-revalidate`/`proxy-revalidate`/`s-maxage` 一起关掉两个窗口(以前 `stale-while-revalidate` 只看 `must-revalidate`,`s-maxage` 与 `proxy-revalidate` 漏了)。`X-Cache` 在这条路上不能看 pingora 的 phase —— 它说 `Expired`,而发出去的是存量 body,所以 `should_serve_stale` 在 `Ctx` 上记一笔,`response_filter` 按它报 `STALE`
- [x] `least_conn`:在途请求数 ÷ 权重 最小的后端优先(pingora 0.9 的 selection 模块里它还是个 `// TODO`,所以自己实现 `BackendSelection`)。计数在选中后端的那一刻开始(连接未建就计 —— 一个要 500ms 才答应的后端正是该绕开的那个),请求结束或重试换后端时由 guard 的 `Drop` 归还;计数表挂在 pool 上而不是 balancer 上,reload 重建 balancer 时负载图不清零。并列按选择键轮转。`GET /status` 与配置页面的后端表加 `inflight` 一列
- [x] location 级门禁 `access:`/`basic_auth:`/`limits:`:写了就是替换站点的那一份(`access:` 是整份名单替换,合并会让站点的 `deny all` 站在一条明摆着要开门的 location 上),没写就用站点的;合并发生在编译期,请求路径只读「这条 location 的门禁」一处。门禁因此挪到 location 落点(含 `rewrite` 落点)之后运行 —— 从开放 location 重写进要证词的 location,落到哪儿就按哪儿问;什么都没落上的路径先过站点门禁再 404,藏在 auth 后面的站点不会说出去哪些路径存在。顺带修掉一个真 bug:`key: client_ip` 的桶以前只以地址为键,全进程所有站点所有 location 共用一份预算,现在键里带上门禁名(站点名,location 自己写了 `limits` 时再加上路径)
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
- [x] Admin API(`server.admin.listen`,默认 `127.0.0.1:8088`,`Authorization: Bearer`):
  - [x] `GET /config` 原文 + `ETag`;`PUT /config` 全量写(先验后写,`If-Match` 必填)
  - [x] `POST /check` 只验不写、`POST /reload` 应用磁盘上的入口文件
  - [x] `GET /status`:版本、pid、uptime、每个 listener 的站点数、每个 upstream 的后端与 `marked_down`
  - [x] `GET/PUT /sites/{name}` 站点级读改写:在运行配置真正读过的文件里定位那一个条目,只替换它占的那几行(注释与其余条目不动);diff 预览由调用方做(`GET` 旧文 + 本地拼接 + `POST /check`,与应用同源校验)
  - [x] `PUT /upstreams/{name}/servers` 后端摘除/恢复:写定义该 upstream 的那个文件再走同一条 `apply`,被拒不留在盘上;空数组 `422`
  - [x] `POST /cache/purge`:按完整 URL 精确清,按前缀清一整棵子树,或按站点名清 —— 第三种把键里的 host 拿去问路由表「这个名字归谁」,所以 `server_names: [*.example.com]` 的站点与 listener 的 `default_site` 也能一次清干净(`prefix` 写不出这两种名单);存储里记下键的原文(`scheme://host/path?query`)才认得出「`/img/` 下面都清掉」,响应回 `purged`/`bytes_freed`;没开缓存 `409`,目标不像 URL、三个键给多于一、站点名没人应答都 `422` 并点名是哪一个
  - [x] `GET /certs`:SNI 表里每个名字用哪张证(issuer、序列号、`not_after`、剩余秒数),外加 `sni_unmatched`(握手要了这个名字但表里没有,于是回落到 listener 自带的证书);ACME 落地后又补了 `planned`(哪些站点在队列里、有没有证)、`pending`(上次失败原因与下次重试倒计时)与 `renew_before_secs`
  - [x] 监听形态与访问控制:`listen` 除 `IP:port` 外还认 `unix:/path`(建好 `chmod 0600`;名字上有人在听就不抢、记 error,崩溃留下的文件下次启动清掉);`server.admin.allow` 是来源白名单(IP/CIDR/`all`,复用 `access.rs` 的解析),**省略即只允许本机回环**,`/healthz` 不受它管;`server.admin.tokens` 每项带 `role`(`admin` 默认 / `viewer` 只读,写请求得 403)与 `name`,审计在调用方不带 `X-Orbweb-Actor` 时记这个名字
- [x] 变更审计:每次应用记版本、时间、操作者(`X-Orbweb-Actor`,信号来的记 `sighup`);`POST /config/rollback` 把历史版本当作一次新的应用(内存留最近 8 版,重启后只剩启动那一版)
- [x] 并发写保护:`ETag`/`If-Match` 乐观锁,避免 Web UI 与文件编辑互相覆盖

语义、错误码与验收见 [docs/07-admin-api.md](docs/07-admin-api.md);350 项端到端断言在 `tmp/m3_check.sh`。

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
- [x] 异常兜底:失败不动仓库里的旧证;新站第一张证之前 TLS 握手对它失败(见 6.3 的 02:40 那段),HTTP 侧照常;重启时 `restore()` 从磁盘装回并打日志,CA 不可达也照服务 —— `restore()` 现在在 `Acme::open` 里做,早于建 listener,因为启动那句「哪些名字还没有证」的 warn 读的就是这个仓库
- [x] **预置已有证书**(从 certbot / 自购证书迁移):把 `fullchain.pem`+`privkey.pem` 拷进 `dir/certs/<名字>/`,`restore()` 不问来路照样装进仓库并按 SAN 回答 SNI。配了 `server.auto_tls` 但不给任何站点 `auto_tls: true` 时仓库仍然装满,续期留在 certbot,代价是 `check` 一条 `nothing will be issued` 的 warn。要拷副本不要软链接到 certbot 的 `live/`(续期的 tmp+rename 会把那层链接换成普通文件)。见 [docs/08-tls-acme.md](docs/08-tls-acme.md) 的预置已有证书
- [x] **真实域名签发**(生产 Let's Encrypt,域名在 Cloudflare 后面):`POST /certs/issue` 下单到装好 8 秒,`GET /certs` 与 `openssl s_client -servername` 都对得上;同一轮带一个没有 A 记录的名字下单得到 `order never became ready (status Invalid)`,摘掉之后立刻签成 —— 「一个名字验证不了整单作废」由此写进文档。自动续期要等窗口打开,见 6.3
- [x] **作废的 order 点名那个名字**(2026-12-25 在生产 LE 上复验,见 6.3):LE 只把原因写在各 authorization 上,`poll_ready` 回来 `Ok(Invalid)`,原来整句话里没有任何名字;现在判负之后逐个 authorization 再问一次,回答与 `GET /certs` 的 `pending.error` 都是 `order never became ready (status Invalid): <名字>: <CA 的 problem>`
- [x] **站点自己的证书** `sites[].tls: {cert, key}`:别人签的证(自购、企业内 CA、certbot 续的)按这个站点的 `server_names` 进同一个 SNI 仓库,不再只能当监听口的默认证书。四条设计:①进的是 `CertStore` 那张握手随时读的表,所以**热加载** —— 与 `listen[].tls`(结构指纹,要 `--upgrade`)正相反;②每条证书记录主人(`tls::Origin::{Listener,Acme,Config}`),reload 只替换 `Config` 那一批(站点删掉 `tls:` 或去掉名字 → `replace_owned` 连装带收把那张证收回,6.14 之前装是逐名 `insert`、收是 `retain_owned`,现在是同一次换表,ACME 与监听口的一份不动),续期扫描只碰 `Acme` 那一批;③一个名字一个主人 —— `tls` 与 `auto_tls` 互斥、这个名字被别的 `auto_tls: true` 站点认领都是 error(否则两边轮流覆盖同一个键,而续期会一直替已经改成手工的域名下单);④orbweb 不续它,到期换文件再 reload。`check` 走同一套 `CertPair::from_files`(读不到、不配对、已过期都是 error),站点写的名字不在 SAN 上是 warn 不是 error(配置合法,只是那个名字拿不到这张证)。`GET /certs` 每张证多一个 `source`,页面证书表多一列「来源」,非 `acme` 的行不再给「强制续签」按钮(点下去只会 404)。见 [docs/08-tls-acme.md](docs/08-tls-acme.md) 的「站点自己的证书」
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
- [x] 认证:token + 只读/管理员两角色(UI 按 `/whoami` 收起写控件);浏览器另有 `POST /login` 换会话 cookie(`orbweb_session` HttpOnly + 两条都 `SameSite=Lax`,空闲 8h 滑动 / 绝对 24h,表上限 1024)、写请求双提交 `X-CSRF-Token`(值在可读的 `orbweb_csrf` 里)、按来源地址 10 次/分钟失败限速(`429` + `Retry-After`,成功清零)、`POST /logout` 撤销;`/whoami` 多一个 `via`(`token`/`session`/`anonymous`)让页面知道有没有「退出登录」可点。会话只在进程内存里,重启即全员登出。见 docs/07「会话与 CSRF」
- [x] **UI 走 orbweb 自己的证书体系**:不做内置站点,做「把自己代理一遍」—— 一个 TLS 站点(证书走 `sites[].tls` 或 `auto_tls: true`)+ 一个指向 `127.0.0.1:8088` 的 upstream,页面与 API 就都在证书后面,orbweb 代理自己与代理别人是同一条代码路径。这条以前只是文档里一句话,现在 `tmp/m3_check.sh` 最后一段真跑起来逐项断言:页面本体、带 `immutable` 的资源、h2、`POST /login` 发的两个 cookie、会话 + CSRF 的写请求(少了 CSRF 头照样 403)、Bearer token 的调用、日志实时流首帧三秒内到(代理缓冲响应会让这条变红)。过口之后才暴露的那件事补上了:**`server.admin.real_ip_from`** —— 不配它,每个浏览器在 API 眼里都是那个站点,一分钟输错十次口令就全员锁一分钟。取法与站点级 `real_ip_from` 一致(从右往左第一个不属于本表的地址),但只动两件事:失败计数按哪个地址记、`/whoami` 与登录日志写哪个地址;`allow` 与凭据校验照旧只看对端地址(客户端唯一伪造不了的东西)。`check` 拒绝不像地址的项,写 `all` warn 一句(任何人都能自称任意地址)
- [x] 首版范围收敛:监控只读 + 站点/upstream 编辑 + 证书管理;日志与指标可后置

### 5.1 M5 Web 页面验证(已执行)

- 后端:`GET /sites`、`PUT /sites/{name}/enabled`、`POST /check/site`、`GET /whoami`、`sites[].enabled`、`server.admin.ui` 与 `ui` feature 已过 `tmp/m3_check.sh`(163 → 213 项),逐条见 [docs/07-admin-api.md](docs/07-admin-api.md) 的验收标准
- 前端:`cd web && pnpm test` 76 项(diff 的切分与上下文折叠、新建站点的 YAML 骨架、主题的持久化与跟随系统、`QueryState` 的四种查询状态)、`pnpm lint`(oxlint)干净、`pnpm build` 产出 `web/dist` 并由 `build.rs` + `include_dir` 编进二进制
- 浏览器走查(真二进制 + 一份临时配置,逐条对过 [docs/09-web-ui.md](docs/09-web-ui.md) 的验收标准):新建站点 → 看到要写进文件的几行 → 校验并创建 → 立刻出现在列表里,不发信号不重启;站点编辑器里加一行注释再保存,`git diff` 只有那一行,同一条目里别人写的注释与 `server_names: [docs.test]` 原样保留;两个标签页改同一站点,后保存者看到 412 与「重新拉取 / 明确覆盖」两条出路;启停开关只改 `enabled:` 那一行,重复关同一个站点回答「没有产生新版本」;`role: viewer` 的 token 收起全部写按钮、顶栏标出只读;后端摘掉一台在 `health_check.interval` 内变红并给出冷却剩余
- 复验时补的两处:
  - `PUT /sites/{name}` 的正文原先被解析后重新序列化,一次保存会抹掉操作员写在条目里的注释并把 flow 写法展开成块 → 改成原样写回,只按文件的缩进整体平移(`edit::site_text`);连带发现文件里那个 `&anchor` 只是被读出来、没人写回,裸 mapping 正文一存就把 `- &shared` 洗掉,文件里任何 `*shared` 从此解析不了 → 现在把锚点放回 dash 那一行(正文自带锚点时以正文为准),单测两条,其中一条断 `*shared` 真的解析回整个条目
  - `tmp/m3_check.sh` 连跑两遍会自己咬自己:符号链接那一节把入口文件留在链接状态,下一轮的 `cp` 写穿它、`mv` 又把链接挪到它自己的目标名上成了环,于是第二轮从第一条断言起全红 → 断言完把入口文件还原成普通文件,连跑两遍各 213 项全绿

## 6. 可观测性与运维

- [x] `/metrics`(Prometheus 文本,与 Admin API 同端口同鉴权):在飞请求数、每站点请求数与延迟直方图、上游尝试数与耗时、后端健康、缓存命中/字节/预算、限速拒绝、证书到期天数、配置版本与最近一次应用是否成功。没有 `connections_active`:pingora 0.9.1 没有 per-listener 的 accept/close 钩子,在飞请求数由 `Ctx` 的 guard 提供,覆盖每条退出路径。见 [docs/10-metrics.md](docs/10-metrics.md)
- [x] `GET /healthz`(进程存活,不鉴权)、`GET /readyz`(有站点在服务,且被引用的每个 upstream 至少还有一个可用后端,否则 503 并点名)
- [x] 结构化日志(text/JSON,已在第 2 节)+ 运行时调级别:`GET|PUT /log/level`,级别存在原子里、每条日志读它;自建 logger(`src/logger.rs`)保留 `RUST_LOG` 的「级别 + `target=级别`」指令,启动时定过级别则端点回答 409 而不是静默失效
- [x] 优雅停机:停止接受新连接 → 等待存量请求(超 `grace_period` 强制),停机窗口内继续 flush 缓冲日志

### 6.1 M5 可观测性与本轮复审验证(已执行)

- 单元:`cargo test` 150 项全绿(新增 `logger::tests` 的 `RUST_LOG` 指令解析、`metrics::tests` 的直方图累积与文本渲染、`access::tests` 的 `real_ip_from` 链判定)
- 端到端:`tmp/metrics_check.sh` 55 项、`tmp/m3_check.sh` 238 项、`tmp/acme_check.sh` 40 项、`tmp/m2_check.sh` 134 项、`tmp/cache_check.sh` 77 项、`tmp/watch_check.sh` 25 项全绿
- 端到端:`tmp/ws_check.sh` 43 项全绿。补这条的时候撞到两处「WebSocket 会话在可观测性上是个洞」:
  - 隧道没有响应体,`logging` 里那句「取已写出的非 1xx 响应头」拿不到东西,退回 `ctx.status` = 0 —— 日志写 `status: 0`,而 `StatusClass::of(0)` 是 `err`,于是一条跑了一小时干净关闭的连接在 `/metrics` 上是一次失败请求。改成:没有最终响应但这次会话完成了协议切换(`was_upgraded()`),状态就是 101,并新增 `status_class="upgrade"`(101 既不是 2xx 也不是错误)
  - 加第六个类的时候 `SiteMetrics::requests` 还是 `[AtomicU64; 5]`,`StatusClass::index()` 又用 `unwrap_or(4)` 兜底,于是 `upgrade` 那次 `fetch_add` 越界 —— 单元测试没碰它(没有测试往新类上记数),`metrics_check` 也没碰(它不产生 101),是 `ws_check` 抓到的:`/metrics` 抓取直接 panic,admin 服务整个下线。数组改成按 `CLASSES.len()` 定长,并补了「每个类都有槽位且标签如声明」的断言
- 只能在 Linux 跑的两条(fd 继承与基准)见 6.2
- `cargo clippy --all-targets -- -D warnings` 与 `rustfmt --edition 2024 --check src/*.rs` 干净
- 本轮复审修掉并复验的四件事,每件都带上了能挡住回归的断言:
  - `PUT /sites/{name}` 与 `PUT /upstreams/{name}/servers` 改 fragment 时没拿写锁,与 `SIGHUP` 并发会读半个文件、也会把 reload 刚写的东西盖掉 → 与入口路径共用 `apply_inner` 那把锁。新增 12 项:站点定义在 fragment 里(fixture `tmp/m3.d/10-site.yaml`)时读/写点名那个文件、入口文件不动、被拒的 fragment 编辑原文放回、六轮「写入与 `SIGHUP` 同时打」之后文件仍解析且只有一份定义
  - `If-Match` 只比版本号,磁盘上有一次没应用的手工改动时写入会静默删掉它 → 版本号之后比文件指纹,变了就 412 并说明怎么办(新增 2 项)
  - 原子写用 `rename` 覆盖,把 `0600` 洗成 `0644`、把符号链接甩断 → 穿过链接写目标并保留 mode/owner(新增 5 项)
  - `PUT /upstreams/{name}/servers` 只替换换行写的 flow 序列的首行,剩下的 `]` 与地址留在原地把文件弄成解析不了 → 替换整个值(新增 4 项,fixture 里加了 `flowed` 这个 upstream)
- 之后在 M5 复验里撞到的一个竞态(`tmp/watch_check.sh` 16 → 25):watcher 的「文件变了没」这一步不在应用锁里,所以它可能先看一次、再去排队,而排在它前面的正是一笔**被拒掉的** API 写入 —— 那笔写入已经把原文写回去了,只是还没来得及把「文件已看过」重新对齐。watcher 拿到锁后照旧应用,于是版本 +1、审计多一行、回滚槽多一格,而配置一个字没变,每个客户端的 `ETag` 也白换一个。两处一起改:watcher 改走 `apply_watched`(拿到锁之后再判一次,没变就什么都不做),`apply_file_edit` 把「写 → 应用 → 被拒就还原并重新对齐」收成一个临界区。`watch_check` 里那五轮被拒写入就是照着这个窗口打的
- 之后补的第 3 节遗留三项(`tmp/m3_check.sh` 134 → 163):
  - `server.admin.tokens` 每项一个 `role`:`viewer` 读 `/status`、`/metrics` 都是 200,`PUT /config` 是 403 且回答点名角色、版本不动;`role` 省略就是 `admin`(fixture 里那个 `ci-deploy` 就是这么写的);没配/没带 token 都是 401
  - 审计的 `actor` 在调用方不带 `X-Orbweb-Actor` 时取凭据的 `name`,共用一个 CI token 也分得清哪次是谁
  - `server.admin.allow`:省略就是只允许回环,`allow: []` 单独起一个实例验(所有 API 403、`/healthz` 仍 200、启动日志说明「没有来源地址被允许」);`listen: unix:/path` 也单独起实例验 `0600`、只读凭据同样不能写、第二个进程不抢有人在听的名字、`kill -9` 留下的文件下次启动清掉
  - `check` 侧:`unix:/path` 通过,`unix:` 无路径、`allow` 项不像地址、同一 token 配两遍、`role: editor` 都拒绝

### 6.2 Linux 侧验证(已执行)

容器口径:`rust:1-bookworm` 镜像,`linux/arm64`,10 核,Docker Desktop on macOS。仓库只读挂在 `/src`,`CARGO_TARGET_DIR=/target-linux`,跑的时候脚本与 fixture 复制到容器自己的 `/work`(免得以 root 在仓库里留文件)。两条都要 `nginx`、`apache2-utils`、`python3`。

- **零停机升级**(`tmp/upgrade_check.sh`,23 项,连跑三遍全绿,另在部署机上用真配置跑过一遍):升级期间一条请求都不掉 —— 在途那条(后端睡 2.5s)拿到完整响应,期间每几毫秒一次的短请求全部 200,旧进程退出,`listen:` 里 reload 拒掉的那个新 listener 在新进程上开始监听,冷启动的 `--upgrade` warn 之后自己 bind。
- 跑它的时候撞到一个真 bug,而且是「文档写着一条命令、实际什么都不会发生」那种:pingora 的交接是**旧进程推**fd,而推的条件是收到 `SIGQUIT`(`SIGTERM` 是普通优雅停机,不发 fd)。orbweb 没人发这一枪,于是新进程在 `bootstrap()` 里等几秒拿不到 fd 就退出 1,旧进程压根不知道有人在等 —— 两边各等各的,配置改了、新二进制起了、流量一步没挪。修法:`Server::new` 之后、`bootstrap()` 之前起一个线程,对 `pid_file` 里那个 pid 发 `SIGQUIT`(`src/main.rs:spawn_upgrade_signal`)。四个边界一起处理:
  - pid 是从**我们自己覆盖 pid 文件之前**读的,否则新进程会给自己发 `SIGQUIT`
  - 那个 pid 必须还活着且 `/proc/<pid>/exe` 的名字对得上:pid 会被回收,对着一个复用了同一数字的数据库发 `SIGQUIT` 是拿别人的服务换自己一次重启(单测两条)
  - `--test --upgrade` 不发信号(它是文档里合法的组合,只校验配置),否则一次语法检查就把在跑的代理停了
  - 没有旧进程时 warn 一句然后自己 bind,不再卡在等 fd 上(原先是等 5 秒退出 1,看起来像启动失败)
- **基准**(`tmp/bench_linux.sh`,同一容器里 nginx 1.22.1 与 orbweb release 各起两个口:静态文件 / 反代到同一个 nginx 后端;`ab -n 20000 -c 50`,3 轮取中位;两边都是 2 worker/线程)。第一轮:

| server | job | 连接方式 | RPS | 每请求均值 ms | RSS MiB | 线程 |
| --- | --- | --- | --- | --- | --- | --- |
| nginx | 静态 | 每请求新建 | 40566 | 1.233 | 13.7 | 3 |
| orbweb | 静态 | 每请求新建 | 14405 | 3.482 | 26.1 | 42 |
| nginx | 静态 | keepalive | 179758 | 0.278 | 13.7 | 3 |
| orbweb | 静态 | keepalive | 15176 | 3.309 | 26.6 | 54 |
| nginx | 反代 | 每请求新建 | 47247 | 1.013 | 14.1 | 3 |
| orbweb | 反代 | 每请求新建 | 36337 | 1.376 | 32.6 | 10 |
| nginx | 反代 | keepalive | 53352 | 0.944 | 14.2 | 3 |
| orbweb | 反代 | keepalive | 47052 | 1.067 | 32.7 | 10 |

修完静态路径之后第二轮(同一容器、同一 fixture、同一口径;nginx 那几格是重新测的,没实质变化):

| server | job | 连接方式 | RPS | 每请求均值 ms | RSS MiB | 线程 |
| --- | --- | --- | --- | --- | --- | --- |
| nginx | 静态 | 每请求新建 | 40211 | 1.251 | 13.7 | 3 |
| orbweb | 静态 | 每请求新建 | **45325** | 1.135 | 22.2 | 10 |
| nginx | 静态 | keepalive | 184093 | 0.285 | 13.7 | 3 |
| orbweb | 静态 | keepalive | **73501** | 0.680 | 22.8 | 10 |
| nginx | 反代 | 每请求新建 | 48085 | 1.040 | 14.0 | 3 |
| orbweb | 反代 | 每请求新建 | 36205 | 1.403 | 28.7 | 10 |
| nginx | 反代 | keepalive | 53072 | 1.011 | 14.1 | 3 |
| orbweb | 反代 | keepalive | 46484 | 1.076 | 28.9 | 10 |

- 第一轮读数:**反代路径可用**,比 nginx 低 12–20%,RSS 高(32 MiB vs 14 MiB,线程数一样)。静态那一格是问题:14.4k / 15.2k RPS(新建连接 / keepalive)对 nginx 的 40.6k / 179.8k,而且比 orbweb 自己的反代还慢 —— 反代多绕一整跳网络,静态只多一次 `open`。两条线索都指向 tokio 的阻塞线程池:keepalive 几乎没收益(瓶颈不在建连),而静态那一格进程线程数从 10 涨到 54(反代那一格是 10)。
- 查到底了,而且是三处叠在一起(`strace -c` 对着 2000 个请求数系统调用):`serve_file` 用 `tokio::fs` 的 `open`/`metadata`/`read`,**每个调用各自排一次阻塞池**并各要一次唤醒(futex 占系统调用时间的 93%,18 次/请求);`StaticSite::decide` 每请求把基目录 `canonicalize` 一遍(逐段 `readlinkat`,一棵没有软链接的树全是 ENOENT,连同候选路径的 canonicalize 共 10 次/请求);包含性检查还多花一次 `statx`。
- 改法:`src/proxy.rs::open_static` 把 open + 取 metadata + 读**合成一次**,而且不超过一块(64 KiB)的文件干脆**就在 worker 上读**,不进阻塞池(nginx 默认也是在 worker 上同步 `pread`;更大的文件仍从阻塞池分块流出去,慢设备不会为一个下载按住 worker)。基目录的 canonical 形式解析一次留下,被它拒掉的查找换新解析的结果再试一次才判 404(部署软链接换向不用 reload)。
- 第二轮读数:静态 **45.3k / 73.5k**(nginx 40.2k / 184.1k),静态 RSS 从 26.1 降到 22.2 MiB,线程数从 42/54 降到 10。新建连接那格已经反超 nginx,keepalive 那格还差 2.5 倍,剩下的在每请求 2 次 `epoll_ctl` 与 3–4 次 futex 唤醒上,以及用户态拷贝而不是 `sendfile`。反代那一格没动(36.2k / 46.5k,nginx 48.1k / 53.1k),RSS 仍是它的 2 倍。
- 第三轮(`tmp/proxy_profile.sh`,反代专用:同一个 nginx 后端、两个 orbweb 口(`proxy_headers` 开/关)、`/proc` 在跑前跑后各读一次)。先立住一件事:**on-cpu 时间已经和 nginx 齐平**(每 2000 请求 72–74 ms 对 78 ms),而 keepalive 吞吐还低 4.7% —— 所以差的不是算了多少,是每次分配付了多少钱。把 `proxy_headers: false` 一开,差距从 12% 掉到 0.7%,线索落在三个 `X-Forwarded-*` 头上。
- 落到代码上不是格式化贵,是 pingora 的保形 header map:`insert_header` 每给一个名字就要 `Bytes` + `HeaderName` 各分配一次,再往 case map 里插一遍,一个反代请求十几块小分配;而系统分配器把这些活压在 worker 线程共享的锁上。换 mimalloc(每线程自由列表,这个尺寸不加锁),同一份二进制同一 fixture:keepalive **51.2k → 55.4k**(nginx 56.7k),新建连接 37.9k → 40.6k。代价是常驻内存:启动 17.6 → 31.6 MiB,压完 29.1 → 41.1 MiB,而且不还(2 秒静置后一模一样)。
- 试过把这笔内存买回来:`mi_option_purge_delay = 0`(页一空就还给内核)拿回 3.5 MiB,看着是白赚,但 4 worker 下 P99 从 1.08 ms 变成 **29.78 ms**(P50 没动)—— 还不回去的页要被重新 fault。所以两个选项都没留,分配器保持默认,内存按实数记;`mi_option_allow_large_os_pages = 0` 收益在噪声里,一并删掉,不留没人能复现的魔数。
- 「同 worker 数」不等于「同容量」,这一轮把它测穿了。两边一起加 worker(机器 10 核),`ab` 中位:

| worker/线程 | nginx 新建 | orbweb 新建 | nginx keepalive | orbweb keepalive | RSS nginx | RSS orbweb |
| --- | --- | --- | --- | --- | --- | --- |
| 2 | 49.4k | 35.7k | 55.5k | 54.4k | 14.1 | 37.6 |
| 4 | 37.6k | 46.1k | 106.3k | 79.3k | 26.2 | 41.1 |
| 8 | 27.2k | 42.0k | 104.8k | 96.8k | 50.8 | 51.3 |

- 读法:orbweb 的 accept 路径每个 worker 比 nginx 弱(2 worker 新建连接低 28%),但 nginx 多加 worker 是**倒贴**的(49.4k → 37.6k → 27.2k,共享 listen socket 的惊群;每个 worker 还是一个进程,RSS 14 → 51 MiB),4 个 worker 起新建连接就反超,8 个 worker 时两边内存已经一样。keepalive 那格 orbweb 随 worker 数一直涨(54 → 79 → 97k),nginx 涨得更快(55 → 106k),这一格始终低 8–25%。
- 延迟终于有百分位了:容器里本来就有 `wrk`(前两轮记的「本机没有」是错的)。`wrk -t4 -c 50 -d 5s` keepalive,2 worker:nginx 48.2k,P50 0.97ms / P99 1.26ms;orbweb 45.6k,1.04ms / 1.66ms(关掉 X-F 47.6k,1.00ms / 1.59ms)。4 worker:nginx 85.1k,555us / 720us;orbweb 71.4k,663us / 1.08ms。P99 更低这条**没达成**。
- 内存这一格说清楚:2 worker 时 orbweb 31.6 MiB(启动)对 nginx 13.4 MiB,不是「显著更小」。拆开看(`/proc/PID/smaps`):二进制自身映射 9.6 MiB(Rust 二进制的 text 段,pingora + axum + 内嵌页面)、线程栈与运行期 10 MiB(10 个线程)、mimalloc 缓存 10 MiB。nginx 那 13.4 MiB 是三个进程共享同一份 text 的合计。
- 口径的诚实边界:容器在笔记本上,负载生成器也在同一个容器里;`ab` 是每请求一次 HTTP 往返的老工具,百分位表只有 1ms 分辨率(所以吞吐表里只有均值毫秒,百分位另用 `wrk` 量),`hey` 仍未用。第三轮起脚本会拒绝在「上一轮没死干净」的容器里读数(pingora 的 worker 活得比 shell 起的那个 pid 久,不清理就是把前几轮的 RSS 加进来),吞吐取三轮中位(单轮能摆 15%)。这组数字能用来发现回归,不能用来宣称「比 nginx 快多少」。
- 第四轮(同一容器、同一 fixture,`tmp/bench_linux.sh`;静态 keepalive 那一格又单独用 `ROUNDS=5` 复测两次):静态 keepalive **66.9k → 97.8k**(96.1k / 99.3k 两次复测中位;nginx 这几轮 170.0k–185.0k),静态新建连接 44.2k(nginx 41.1k),反代两格没动(38.6k / 51.5k,RSS 36.9 MiB 不变)。
  - `strace -f -c` 数 20000 个 keepalive 请求:每请求 **7 次 `readlinkat`(140000 次全部 `ENOENT`)+ 3 次 `statx`** —— `staticfile::inside` 把候选路径一段一段 `readlinkat` 到底,目录请求还要为每个 `index` 候选再来一遍,而同一个 `index.html` 一秒可以被问六万次。
  - 改法一:`StaticSite::decide` 的解析结果进一张 1 秒过期的表(`staticfile::TtlTable`,键是解码后的请求路径)。不落上的解析不进表 → 新建的文件立刻看得见;每个请求仍然自己 `open` + `fstat` → 内容改了、文件被删都立刻跟着变;留窗口的只有软链接换向与改名,最多 1 秒(nginx 的 `open_file_cache` 是同一笔交易,默认 60s)。`readlinkat` 从 140000 次降到 77 次,`statx` 从每请求 3 次降到 1 次(那一次是 `open_static` 要的 `fstat`)。66.9k → 92.4k。
  - 改法二:`ETag`、`Last-Modified`、`Content-Length` 是 `(大小, mtime)` 的纯函数,`Content-Type` 是扩展名的纯函数,每次请求重新格式化一遍(`chrono` 排一次日期 + 三次 `format!` + 一次 mime 查表)是白做的钱 → 按解析出来的路径缓存排好版的四个值(`HeaderTemplate`),用之前先跟这一次 `fstat` 的 meta 比,对不上就重排,所以校验符永远跟着文件走(单测把这条钉住)。92.4k → 96–99k。
  - 顺手:整份文件都在一块里的那些请求不再造 `tokio::fs::File`(用不上的注册),body 从 `Bytes::from(head)` 切片而来,不再拷一份。
  - 现在两边的每请求系统调用一样多(`recvfrom`/`openat`/`fstat`/`read`/`sendto`×2 + 每连接一次 `accept`),`epoll_ctl` 0.005 次/请求、`futex` 0.002 次/请求 —— **第三轮记的「每请求 2 次 `epoll_ctl` 与 3–4 次 `futex` 唤醒」到第四轮已经不成立**,按实数改掉。多出来的那一次 `sendto` 是 pingora 把 header 与 body 分两次写(h1 没有 nginx `tcp_nopush` 的合并),要合得改 pingora 的写路径;再往下的差距是 pingora 每请求建 session 与解析的用户态时间。

- 第五轮(同一容器、同一 fixture;`tmp/bench_linux.sh` 两处扩:多一格 `staticfc`(orbweb 自己开 `server.file_cache`,单起一个进程,nginx 没有对应行 —— 这一格比的是 orbweb 对自己),百分位列改由 `hey -z 3s -c 50` 量(`ab` 的百分位表是整毫秒,这个速度下全是 1 ms)。`ROUNDS=3` 取中位:

| server | 格子 | 连接 | RPS | 均值 ms/req | hey P50/P95/P99 ms | RSS MiB | 线程 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| nginx | 静态 | 新建 | 40 620 | 1.231 | 0.5 / 1 / 1.6 | 14.0 | 3 |
| orbweb | 静态 | 新建 | 44 981 | 1.132 | 1 / 1.5 / 2.1 | 43.5 | 12 |
| nginx | 静态 | keepalive | 175 425 | 0.285 | 0.2 / 0.5 / 0.8 | 14.0 | 3 |
| orbweb | 静态 | keepalive | 95 092 | 0.533 | 0.6 / 1 / 1.2 | 43.7 | 12 |
| orbweb | 静态 + `file_cache` | 新建 | 47 659 | 1.049 | 0.9 / 1.3 / 1.8 | 28.9 | 7 |
| orbweb | 静态 + `file_cache` | keepalive | 122 088 | 0.410 | 0.5 / 0.8 / 1 | 28.8 | 7 |
| nginx | 带日志 | 新建 | 40 802 | 1.225 | 0.4 / 1 / 1.7 | 14.0 | 3 |
| orbweb | 带日志 | 新建 | 44 587 | 1.121 | 1.1 / 1.6 / 2.1 | 28.4 | 7 |
| nginx | 带日志 | keepalive | 202 782 | 0.247 | 0.2 / 0.4 / 0.6 | 14.4 | 3 |
| orbweb | 带日志 | keepalive | 84 403 | 0.592 | 0.7 / 1.1 / 1.3 | 29.7 | 7 |
| nginx | 缓存 | 新建 | 2 834 | 17.645 | 0.2 / 0.2 / 0.3 | 14.9 | 3 |
| orbweb | 缓存 | 新建 | 38 551 | 1.334 | 1.5 / 2.2 / 2.6 | 48.2 | 12 |
| nginx | 缓存 | keepalive | 3 292 | 15.190 | 0.1 / 0.1 / 0.2 | 15.1 | 3 |
| orbweb | 缓存 | keepalive | 48 144 | 1.017 | 1.2 / 1.7 / 2 | 47.1 | 12 |
| nginx | 反代 | 新建 | 42 282 | 1.182 | 0.6 / 0.9 / 1.6 | 15.0 | 3 |
| orbweb | 反代 | 新建 | 38 842 | 1.287 | 1.5 / 2.2 / 2.6 | 53.8 | 12 |
| nginx | 反代 | keepalive | 138 323 | 0.361 | 0.4 / 0.6 / 0.8 | 15.1 | 3 |
| orbweb | 反代 | keepalive | 50 119 | 1.030 | 1.1 / 1.6 / 1.8 | 49.5 | 12 |

  - `file_cache` 那一格就是 6.18 那笔钱在正式夹具上的读数:静态 keepalive **95 092 → 122 088(+28%)**,新建连接 44 981 → 47 659(+6%),P50 0.6 → 0.5 ms、P95 1.0 → 0.8 ms。6.18 的一次性脚本量的是每请求 CPU(18.0 → 14.5 µs,+29%),这一格量的是吞吐,同一个改动两条口径,数对得上。
  - RSS 那两行**不可比**:`orbweb.yaml` 那个进程同时服务静态/缓存/反代三格(带着响应缓存与 upstream pools),`static-fc` 进程只服务静态一格。这一格要说的是「同一份文件开不开字节缓存」,不是「省了 15 MiB」。
  - `hey` 与 `ab` 是两个口径,别对撞:`hey` 量的是请求写出去到收到响应头,不含建连;`ab` 的 `Time per request` 是「总时间 ÷ 请求数」,新建连接那几行里含建连。所以静态新建行的 `ab` 均值 1.13 ms 与 `hey` 的 P50 1 ms 只是碰巧接近。最刺眼的是 nginx 缓存那一格:`ab` 说 15–17 ms/req,`hey` 说 P50 0.1–0.2 ms,差两个数量级,这一格两边本来就不是同一层东西(nginx 的 `proxy_cache` 对 orbweb 的响应缓存),没去查为什么 —— 表里同时留两列就是为了让这种不一致看得见。`hey -q` 在 0.1.4 里是 QPS 限流而不是安静,照抄旧笔记会把整次跑量变成一次参数错误。
  - `hey` 的吞吐不进表(窗口制,与 `ab` 的请求数制不同口径)。
- 真机那一轮还没跑(要点头:打流会把生产机的 4 核打满几分钟)。2026-12-26 只读探过 部署机,没动它:
  - 部署机 = Linux 6.8.0-138 x86_64、**4 核**、内存 7.9 GiB(可用 7.2)、磁盘剩 35 G、uptime 121 天、探时 load 0.00;`nginx` 装着(`/usr/sbin/nginx`),`python3` 装着;`ab` 与 `hey` 没装,但仓库里都有(`apache2-utils 2.4.58-1ubuntu8.21`、`hey 0.1.4-2ubuntu0.24.04.3` —— 与容器里那个 0.1.4 同版本,口径不会变);出站 HTTPS 通;`18380-18399` 全空;源码在 `/root/orbweb-src`(里面有个 `adb1f6f` 的 release 产物),线上跑 `/usr/local/bin/orbweb`。
  - 所以缺的只有 `apt-get install -y apache2-utils hey`。`bench_linux.sh` 自己起 nginx(`nginx -c <生成的 conf>`,自己的 pid/error_log/cache 目录,全在 1838x),不碰线上那个 unit,也不碰 :80/:443。
  - 顺序:先部署(流程见 6.3/6.8),再用**部署产物**当 `BIN` 跑量 —— 一次构建两用;否则量的是旧代码,还得在部署机 上多编一遍(热缓存 3m36s)。
  - 这一轮要回答的不是「复现容器里的数」:部署机 只有 4 核、负载生成器同机、脚本给每台服务器 2 线程,与 10 核容器的第五轮不可比。它要回答的是「与 nginx 的差距在小机器上是什么样」,以及静态 keepalive 那一格在真机上还剩多少。
  - 代价:8 格 × 3 轮 × `ab -n 20000 -c 50` 约 3-4 分钟把 4 核打满。
  - **2026-12-26 定了:这一轮先不跑,部署机 也先不部署**(本地 `main` 领先线上二进制 `adb1f6f` 二十多个提交,先攒着)。同时定了 **下次部署时在部署机 上开 `server.file_cache`** —— 它要新二进制(键是 `e8759d8` 才有的,线上 `adb1f6f` 不认),所以这一条与部署绑在一起,不是现在能改的线上配置。`server.cache.dir` 不开。
- 第六轮(2026-12-26,同一容器、同一夹具、HEAD 的新二进制;`tmp/bench_linux.sh` 两处扩:多一格 `cachedisk`(orbweb 自己开 `server.cache.dir`,与 `cache` 格同预算同上游同对象,nginx 没有对应行),并加 `JOBS=` 只跑其中几格):
  - **B1-B4 没有引入吞吐回退**:18 格与第五轮同量级,方向全为正(+0.1% 到 +7.2%)。最该看的是 `cache` 格 —— B4 把存储换成 `Store` trait object,动的就是这条命中路径:keepalive 48 144 → 51 616(**+7.2%**),那层间接没有可测代价。
  - `cachedisk` 与 `cache` 同轮对比:keepalive 52 110 → 49 877(**−4.3%**),新建 39 015 → 38 860(−0.4%),hey 百分位两行一样(1.1 / 1.7 / 1.9 对 1.1 / 1.7 / 2),`failed` 0。**这一格不能说「慢 4%」**:同一格三次独立跑是 48 144 / 51 616 / 52 110,轮间散布本身 ±8%,−4.3% 落在散布里。能说的是「命中改由文件回答,在这个夹具上量不出代价」—— 夹具是 4 KiB 的同一个对象、页缓存全热,真带上冷文件与更大对象才会拉开。
  - 落盘核对:`$RUN/cache-disk/a0/a0c535f9d902b7a03c2965e190f5b5c6-cbf29ce484222325` —— 分片目录取键的前两字节,文件名带 tag 的哈希,与设计一致。
  - RSS 那两行仍不可比:`cachedisk` 进程只挂一个站点,`cache` 那行的进程同时服务静态/缓存/反代三格(脚本里这条注释也写了)。

- 第七轮(2026-12-26 13:08-13:16,**第一次在真机**:部署机,`Linux 6.8.0-138-generic`,4 核 Intel Xeon E5-2697 v4 @ 2.30GHz,nginx 1.24.0 (Ubuntu),`ab -n 20000 -c 50` 取三轮中位,百分位取 `hey -z 3s -c 50`(apt 装的 `hey`;`ab` 那张表把百分位整到毫秒,脚本自己就写了这句)。**`BIN=/usr/local/bin/orbweb` —— 量的就是线上在跑的那个二进制**,而且**线上真流量在场**。整轮 7m30s,load 峰值 2.23(4 核),22 行 `failed` 全 0;打流期间线上没有新增 ERROR/WARN、没有 5xx,`status_class="err"` 还是部署前那 1 条。

  | server | job | connections | RPS (median of 3) | mean ms/req | P99 ms | hey P50/P95/P99 ms | RSS MiB | threads |
  | --- | --- | --- | --- | --- | --- | --- | --- | --- |
  | nginx | static | one per request | 5922 | 8.901 | 31 | 6.6 22.5 37.1 | 17.8 | 3 |
  | orbweb | static | one per request | 4903 | 10.198 | 43 | 6.7 18.3 30.1 | 41.8 | 12 |
  | nginx | static | keepalive | 37 764 | 1.621 | 13 | 1.8 9.6 21.7 | 17.8 | 3 |
  | orbweb | static | keepalive | 15 386 | 3.250 | 16 | 3.1 10.4 16.8 | 41.2 | 12 |
  | orbweb | staticfc | one per request | 6472 | 6.659 | 17 | 6.6 17.6 25.8 | 29.0 | 7 |
  | orbweb | staticfc | keepalive | 29 563 | 1.691 | 5 | 2.8 9.1 15 | 29.1 | 7 |
  | orbweb | cachedisk | one per request | 2361 | 22.086 | 72 | 18.9 43 54.9 | 37.2 | 8 |
  | orbweb | cachedisk | keepalive | 4113 | 12.116 | 41 | 8.7 24.9 39.4 | 36.1 | 8 |
  | nginx | logged | one per request | 5078 | 9.507 | 40 | 8.5 26.6 39.4 | 18.4 | 3 |
  | orbweb | logged | one per request | 4386 | 11.400 | 41 | 9.4 27.1 39.7 | 30.3 | 7 |
  | nginx | logged | keepalive | 19 559 | 2.284 | 17 | 2.4 11.1 19.4 | 18.4 | 3 |
  | orbweb | logged | keepalive | 13 164 | 3.798 | 16 | 3.4 12.7 22.4 | 30.2 | 7 |
  | nginx | cache | one per request | 927 | 53.931 | 2003 | 1 7.9 5019.2 | 19.2 | 3 |
  | orbweb | cache | one per request | 3420 | 13.700 | 41 | 17.1 48.6 81.6 | 47.9 | 12 |
  | nginx | cache | keepalive | 1247 | 40.101 | 12 | 0.6 4.8 5016.5 | 19.3 | 3 |
  | orbweb | cache | keepalive | 5938 | 6.680 | 23 | 8.2 19.9 30.2 | 45.7 | 12 |
  | nginx | proxy | one per request | 4807 | 11.108 | 46 | 7 22.5 34 | 19.4 | 3 |
  | orbweb | proxy | one per request | 3286 | 15.216 | 44 | 12.8 30.4 46.6 | 54.3 | 12 |
  | nginx | proxy | keepalive | 11 546 | 5.818 | 34 | 5.7 24.6 37.1 | 19.4 | 3 |
  | orbweb | proxy | keepalive | 6406 | 9.002 | 35 | 6.9 19.7 32.6 | 53.3 | 12 |

  - **这一轮把「不低于 nginx」这条问倒了**:容器里反超的那几格换到 4 核真机全翻成落后 —— 静态 keepalive 37 764 对 15 386(**−59.3%**)、静态新建 5 922 对 4 903(−17.2%)、带日志 keepalive 19 559 对 13 164(−32.7%)、反代 keepalive 11 546 对 6 406(−44.5%)、带日志新建 −13.6%、反代新建 −31.6%。同一份二进制、同一套夹具,换台机子结论翻面:**容器那六轮只证明「没有回退」,不能当「不低于 nginx」的凭据**。
  - **缓存两格还是赢,而且赢得更多**:keepalive 1247 对 5938(**4.76×**)、新建 927 对 3420(3.69×)。nginx 那两行是双峰 —— hey P50 只有 0.6 / 1 ms,P99 却是 5016 / 5019 ms,`proxy_cache_lock` 的味道:等锁的那批把尾巴拉到五秒。
  - **「P99 更低」在真机上是半条**:hey 的 P99 静态 keepalive 16.8 对 21.7、静态新建 30.1 对 37.1、反代 keepalive 32.6 对 37.1 是 orbweb 低;带日志两格(22.4 对 19.4、39.7 对 39.4)与反代新建(46.6 对 34)是 nginx 低。ab 那一列会与 hey 翻向(静态 keepalive 13 对 16 是 nginx 低),因为它含建连排队又整毫秒 —— 脚本自己就以 hey 为准。
  - **`cachedisk` 对 `cache`(同一台机、同一格、只换存储)**:新建 3420 → 2361(**−31.0%**)、keepalive 5938 → 4113(**−30.7%**)。容器里同一对比只有 −4.3%(那台机器页缓存全热,读那个文件基本不要钱)。**磁盘后端在真机的盘上贵一个数量级不止**,docs/04 那句「开不开看不出来」已按机器分开写。
  - **`staticfc` 对 `static`**:新建 4903 → 6472(+32.0%)、keepalive 15 386 → 29 563(+92.1%)。**这是上界,不是净收益**:`staticfc` 那个进程只挂一个站点(7 线程 / 29.0 MiB),`static` 那行的进程同时服务静态/缓存/反代三格(12 线程 / 41.8 MiB),形状不同,容器轮里也是同一不对称。
  - 内存这条仍不达成:nginx 17.8-19.4 MiB / 3 线程,orbweb 29.0-54.3 MiB / 7-12 线程。
  - 两个坑,都是「在真机跑」带出来的:① 放在 `/root/bench` 下时 nginx 的 worker(`www-data`)进不去 0700 的 `/root`,静态夹具拿到 162 字节的 404,脚本开头那句字节数自检直接红(`bench_linux: 127.0.0.1:18380 served 162 bytes and 127.0.0.1:18381 served 4688`),换到 `/var/tmp/bench` 并 `chmod -R a+rX` 才对;② `rsync tmp/` 会卡在 `tmp/web/unreadable.txt`(那是个 000 模式的权限夹具),要么 `--exclude` 它。检查产物留在部署机 `/var/tmp/bench/`(脚本、夹具、`run/*.ab` 原始输出、`bench.out`)。

### 6.3 真机部署验证:部署机(顶替 nginx,已执行)

环境:Ubuntu 24.04.4,4 核 / 7.8G,域名在 Cloudflare 后面;原来跑 nginx 1.24.0 + certbot,四个站点(两个纯静态、两个「SPA + 反代」,其中一个带 WebSocket 路径)。node 从发行版的 18.19.1 换到 NodeSource 22.24.0(`web/engines.node >=22.22.0` 在 18 上装都装不上),`pnpm install --frozen-lockfile && pnpm build` 出 `web/dist`,`cargo build --release` 7m26s。切换就是 `systemctl stop nginx` → `orbweb run --test` → `systemctl start orbweb`,配置逐条翻译自 `sites-enabled/{book,manju,rust_ws}`,certbot 的四张证拷成副本预置进 ACME 目录。

验过的(全部对着 127.0.0.1 用 `--resolve` 打真域名,公网侧再经 Cloudflare 复核一遍):

- 80→443:四个域名 301 且保住 path+query;未知 Host 在两个 listener 上都是 404
- SNI 逐名选证:四个名字各自拿到自己的证(预置的四张被 `restore()` 装回仓库,`4 issued certificate(s) restored`)
- 静态:200 / 目录无斜杠 301 / 404 / `If-None-Match`→304 / `Range`→206 带正确 `Content-Range` / HEAD 200 / POST 405
- 反代:`/v1/health/live` 200、`/api/user/create` 405、`/v1/licenses/status` 400,与直连后端逐字一致;访问日志的 `upstream=`/`backend=`/`location=` 都对
- SPA 深链 200(`fallback: /index.html`,原先是「无点号路径 rewrite 到入口文件」的近似,已切过去:两个 dist 的深链与 `/` 同一张 `ETag`,真实 hash 资源仍是自己的类型,`/v1/`、`/api/` 前缀不被回落吞掉),缺掉的资源现在拿外壳(与 nginx `try_files` 同一条代价)
- 整站跳转并成一个站点:`book`/`manju`/`rust-ws` 同时挂 `web`+`web-tls` 加 `redirect_https: true`,`auto_tls` 跟着搬进内容站点,三个 `*-http` 站点删掉;`rust-doc` 仍拆两套(apex `rust-doc.com` 在 `server_names` 里却没有 A 记录,并进同一张 order 会整单作废)。四个域名 http 一律 301 且保住 path+query、https 200,明文口的 `/.well-known/acme-challenge/probe` 还是 404 而不是被 301 挡掉,`auto_tls` 计划仍是 5 个站点、5 张证从仓库装回来,没有触发新订单
- ACME 生产签发 + 热替换;`/.well-known/acme-challenge/*` 在 80 上被内部 handler 接住(404 而不是被整站 301 挡掉)
- 热加载 `configuration 2 applied, 5 site(s)`;Admin API 与 `/ui/` 正常

发现的:

| 发现 | 修法 | 复验 |
| --- | --- | --- |
| `tmp/acme_check.sh` 里那条「点名那个验证不了的名字」其实是随机的:这个版本的 pebble-challtestsrv 没有 `/set-hosts`(curl 只拿到 404,不报错),把默认地址清空之后**两个**名字都解析不到,pebble 报哪个看谁先跑完。按名字给地址要用 `/add-a`+`/add-aaaa`(字段是 `addresses` 数组),撤掉用 `/clear-a`+`/clear-aaaa` | 钉住 `acme.test` 的地址、只让 `www.acme.test` 没有记录,断言从此只可能因为「没点名」而红 | 连跑四轮都 PASS;上一轮红的时候消息里确实是 `acme.test` 的 URL |
| pebble 的 tls-alpn-01 验证器优先用它拿到的 AAAA,只绑 `127.0.0.1:8443` 的站点会得到 `Failed to connect to [::1]:8443`(urn `unauthorized`),和「服务端没答对」长得一模一样 | 夹具再加一个 `[::1]:8443` 的 TLS listener(与 HTTP-01 那边加 `web6` 同一个理由) | 加上之后同一个 order 几秒内签成 |
| 照 `deploy/orbweb.service` 原样装,每一次 reload 都被拒:`cannot write /etc/orbweb/orbweb.probe: Read-only file system`,而 `orbweb reload` 照样退 0 | 配置目录进 `ReadWritePaths`(仓库 unit 已改),目录 `0775 root:orbweb`、入口文件 `0640 root:orbweb`;文档写清 probe 与退出码的坑。**代码侧收口**:`check` 与启动 warn `<入口文件>: cannot be written (…)`(`config.rs::write_probe_error`,建一个文件再删 —— `Permissions::readonly()` 看不出只读挂载与属主不对),`orbweb reload` 发信号之前自己先试写一次,写不进去直接退 1,不再"退 0 但没应用" | `orbweb reload` 之后 error log 出现 `listener web: configuration 2 applied, 5 site(s)` |
| `ProtectHome=true` 下三个静态站点全 404(`root` 在 `/home` 下),`check` 与启动日志一声不响 | unit 改 `ProtectHome=read-only`(仓库 unit 已改)。**代码侧收口**:`check` 与启动对每个静态 `root`/`alias` 做一次 `metadata`,打不开就 warn `site … location #N: <路径> cannot be read (…) / is not a directory, every request here will 404`,路径在 `/home` 下时补一句 `ProtectHome=true` 的提示;是 warn 不是 error —— 部署还没落文件是合法状态 | 四个域名 `GET /` 全 200 |
| 把没有 A 记录的 apex 放进 `auto_tls` 站点,整张 order 判 `Invalid`,同单里能验证的 www 也签不下来 | 从领证站点的 `server_names` 摘掉它(443 的内容站点保留),文档写明 order 是原子的。**代码侧收口**:order 判负之后逐个 authorization 再问一次(`acme.rs::refused_names`),把 CA 认为验证不了的名字连它给的原因一起写进失败回答与 `GET /certs` 的 `pending.error`,不再只有 `status Invalid` | 摘掉之后同一站点立刻签成 |
| 站点同时挂明文与 TLS listener 时,`rewrite` 到 `https://$host$request_uri` 在 443 上自己跳自己 | 80 一套跳转站点、443 一套内容站点,`auto_tls` 挂在明文那套(它要求领证站点必须有明文 listener) | 80 上 301、443 上 200,同一 URL 不循环 |
| `systemctl stop nginx` 不等于 disable:nginx 单元还是 `enabled`,一重启就回来抢 80/443 | `systemctl disable nginx` | `systemctl is-enabled nginx` → `disabled` |
| WebSocket 隧道在真机上拿不到 101:后端 `/api/room/join/<token>` 恒 401,直连后端 9080 也一样,nginx 历史 access.log 里这条路径从来没有一条 101 | 不是代理的问题,记为「未能在真机验」;隧道行为仍由 `tmp/ws_check.sh`(43 项)覆盖 | orbweb 侧与直连后端的响应逐字一致,日志 `location=/api/room/ upstream=rust-ws-room backend=127.0.0.1:9080` |
| 第二次交接(01:26 与 01:40)新进程一声 `--upgrade: /run/orbweb/orbweb.pid holds no running orbweb` 就去冷 bind,撞上还没排空的旧进程,重试到上限之后 proxy 线程 panic,只剩一个管理口 —— 部署机上的 unit 比仓库多一行 `RuntimeDirectory=orbweb`,systemd 在 stop 时把整个 `/run/orbweb` 删掉,而 pid 文件与 `upgrade_sock` 就在那儿 | 机器上的 unit 删掉那一行(仓库 unit 本来就没有,`deploy/orbweb.service` 现在写明别加;`write_pid_file` 自己建目录) | 去掉之后 01:43 的交接一次成功:`upgrading from pid 2995420` → 旧进程退出 → 同一个 pid 同时持有 80/443/8088,`systemctl is-active orbweb` = active |
| 第一次在生产上做 fd 交接(01:25,`orbweb run --upgrade`):80/443 平滑接走、公网四个域名不断,但新进程 `admin: cannot bind 127.0.0.1:8088: Address already in use` 之后一声不响 —— 管理口是 axum 绑的,不在 pingora 的 fd 交接名单里,而旧进程要排空到 `grace_period` 结束才松手,新进程一次 bind 失败就放弃了整个进程寿命 | `admin::bind_waiting`:等 `server.grace_period` + 5s(先打一行 warn 说明在等谁),等不到才 error 放弃。`tmp/upgrade_check.sh` 加两条断言(交接前管理口应答、交接之后仍应答),fixture 里补 `server.admin`。另外记下收尾的坑:手工 `--upgrade` 起来的进程不归 unit 管,要再走一次带 `--upgrade` 的临时 drop-in 交接才能把主进程收回 systemd,见 [05-operations.md](docs/05-operations.md) | 部署机 上 `upgrade_check` 23/23 全绿,同一脚本拿交接前那个二进制跑正好红在「管理口 came over」(`want 200, got 000`) |
| 照 docs/05 的三步交接走完,`MainPID` = pid 文件、80/443 都在新进程上,十几秒之后服务却自己退了(04:13) | 最后那步 `kill -QUIT "$(cat /run/orbweb/orbweb.pid)"` 打中的是新进程:`--upgrade` 起来的那个进程自己已经发过 QUIT(`SIGQUIT sent to pid 3030913`),而且一启动就把 pid 文件写成了自己的。文档去掉这一步 | 04:14:57 手工 restart 之后端口回来;按改过的顺序(不再补枪)交接,`pgrep -a orbweb` 只剩 unit 那一个。见 [docs/05-operations.md](docs/05-operations.md) 的五个坑 |

与 nginx 的口径差(能力差,不是 bug,已逐条写进文档):
与 nginx 的口径差(能力差,不是 bug,已逐条写进文档):`try_files` 只有 SPA 那一格(`fallback: /index.html`,缺掉的文件也拿外壳;资源想 404 就单独给一条不带 `fallback` 的 location)、scheme 条件只有整站那一格(`redirect_https: true`)、超时只有 upstream 级、不压缩、请求体上限默认不限(nginx 默认 1m)、`.`/`..` 段直接 404、Cloudflare 这类前置代理后面要配 `real_ip_from` 才有真实客户端地址。

待观察:`auto_tls` 的自动续期要等窗口打开(预置进来的那张到期前 30 天)。部署机上的完整记录:`/root/orbweb-xg-issues.md`。

00:15 用新二进制(658e618)在部署机 上复验过一遍,三条都对上了:

- 静态根:`/home/backrun` 不存在时 `check` 与启动都打 `site backrun location #0: /home/backrun cannot be read … ProtectHome=true …`,目录建好之后 warn 消失;同一份配置在旧二进制(971e445)上只有 "configuration is valid"。配置目录 warn 没误报(unit 里 `ReadWritePaths=/etc/orbweb` 在位)。
- 点名:临时把 NXDOMAIN 的 `orbweb-check-7q9k.com` 加进 `backrun-http`,`POST /certs/issue` → 502 `order never became ready (status Invalid): orbweb-check-7q9k.com: API error: DNS problem: NXDOMAIN looking up A …`,pending 里留着同一句话与 `failures: 2`。这条 pebble 演不出(它把原因挂在 order 上,走的是 `poll_ready` 报错那条),只有生产 LE 走 `Ok(Invalid)`。顺带:`.invalid` 结尾的名字 LE 在下单时就拒(`rejectedIdentifier`),要走完验证再判 Invalid 得用真实 TLD 下不存在的域名。
- 摘掉坏名重签:15 秒内 200,`issuer = Let's Encrypt YE2`,SAN `backrun.cn, www.backrun.cn`,notAfter 2027-03-24,`curl https://backrun.cn/`(真校验)拿到静态页,80 上 301 保留路径。这是第一张由 orbweb 自己签、能等到续期窗口的证:2027-02-22 前后自动续。

02:40 修「浏览器拿到别的站点的证书」(现象:Chrome 打开 `https://www.backrun.cn` 报 `net::ERR_CERT_COMMON_NAME_INVALID`,说证书来自 `www.rust-doc.com`;`curl` 与 `openssl s_client` 却都拿对证):

- 根因不是证书发错,是**同一个 acceptor 上两张证在竞争**:`TlsSettings::with_callbacks` 建出的 acceptor 之前还被 `tls.cert/key` 填了一张 RSA 证,`certificate_callback` 又为 SNI 装上 LE 那张 EC 证。openssl 按密钥类型各存一张,握手时按客户端的 `signature_algorithms` 从这些里面挑 —— `openssl s_client` 的默认列表 ECDSA 在前所以看着对,Chrome 的列表偏 RSA 所以拿到错的那张。同一 URL 两种答案,「curl 对浏览器错」「清缓存重开无痕都没用」都是必然的;唯一能一眼看穿的做法是把证书按名字取出来比 SAN,而不是比 `s_client` 的默认输出。
- 修法:acceptor 从此不装任何证书,回调是唯一来源。`SniSelector` 自己持有 listener 的 `tls.cert/key`:无 SNI → 发它;有 SNI 且仓库覆盖 → 发那张;有 SNI 但没覆盖 → **什么都不装**,握手失败 + `sni_unmatched`。判据抽成可测的 `Pick`/`pick()`。启动时每个 TLS listener warn 出「哪些站点名字还没有证书」,`auto_tls` 的名字不 warn(它们在等的就是签发)。
- 复验(本地):`tmp/acme_check.sh` 40 → 47 项(空仓库时 `acme.test` 握手失败、无 SNI 与 `fallback.test` 都拿 `tls.cert`、`-tls1_2` 在空 acceptor 上也能握手、签发后偏向 RSA 的 sigalgs 两个名字都拿到自己的证、未知名签发后仍失败、`sni_unmatched` 计数)、`cargo test` 161 → 162、`tmp/m3_check.sh` 238 项、clippy 与 rustfmt 干净。
- 两条口径记下来:探针的 `-sigalgs` 只给两项(`RSA-PSS+SHA256:ECDSA+SHA256`)会被**客户端自己**拒(alert 40 —— 链里中间证书的签名算法不在允许列表里),所以要比的就给一整套;换证之后浏览器可能仍显示旧证,同一 socket 被复用,得 `chrome://net-internals/#sockets` Flush 或重启浏览器才会重新握手。
- 交接的坑:`systemctl kill -s QUIT orbweb` **不能单独用**。发 QUIT 之前必须已经有一个等 fd 的新进程,否则旧进程重试五次(`Max retry: 5 reached … ENOENT`)就当没事发生,继续排空到退出 —— 而它是干净退出,`Restart=on-failure` 不救,服务直接躺平(02:56 就这么停了一次,80/443 空了 40 秒)。零停机且最后仍归 systemd 管的完整顺序写进了 [docs/05-operations.md](docs/05-operations.md) 的「换二进制的同时不丢 systemd 监管」,03:04-03:05 在部署机 上照着走了一遍并核对过:接棒的手工进程要用 `runuser -u orbweb` 起(否则它签的证落进 root 手里)、`--upgrade` 的 drop-in 要等最后一次交接之后再删;走完 `MainPID` = pid 文件 = 3024332,80/443/8088 同一个 pid,`pgrep -a orbweb` 只剩这一个,全程没有请求掉(新进程那行 `admin: 127.0.0.1:8088 is still held … waiting up to 20s` 就是 `bind_waiting` 在真机上第一次真的等到)。
- 启动 warn 的假阳性:`listen web-tls: no certificate for backrun.cn, www.backrun.cn, rust-doc.com` 是在**同一秒**里 `5 issued certificate(s) restored` 之前打的 —— warn 在建 listener 时读仓库,而仓库是 `acme` 服务 `start()` 才填的。修:`restore()` 移进 `Acme::open`(早于建 listener),顺带把判据从「这个站点自己是不是 `auto_tls`」换成「这个名字有没有被某个 `auto_tls` 站点认领」(拆成明文/内容两套站点时,`auto_tls` 挂在明文那半)。修完 部署机 上只剩 `rust-doc.com` 那条真话。
- 03:05 在部署机 上把「每个配置里的名字都拿自己的证」逐个名字过了一遍(公网打源站,`-sigalgs` 用偏向 RSA 的那一整套):`backrun.cn`/`www.backrun.cn` → `DNS:backrun.cn DNS:www.backrun.cn`,`www.rust-doc.com`/`book.rust-doc.com`/`mj.rust-doc.com`/`ws.rust-doc.com` → 各自那张,六个全 200;`rust-doc.com`(apex,没有 A 记录所以从没签成过)与随手编的 `nope.example` 握手失败 —— 与启动 warn 点名的那份名单一字不差。没有 SNI 的握手仍拿 listener 自己的 `CN=www.rust-doc.com`。新开的 Chromium 里 `https://www.backrun.cn/` 直接渲染出页面,不再报 `ERR_CERT_COMMON_NAME_INVALID`(用户那个 Chrome 之前看到的是复用 socket 上的旧证)。
- pebble 那两条(`the failure names the identifier the CA refused`、`GET /certs keeps the named failure for the next retry`)在本地红过一次,原因是 pebble 的 VA 在 challtestsrv 的 DNS 记录生效之前就去解析 `acme.test`,报的是 `could not resolve URL http://acme.test:8080/…`;整脚本重跑全绿。记为环境竞态,不是代码问题 —— 但脚本可以改成先等 challtestsrv 的名字可解析再进签发段。

05:10 用新二进制(79250eb)在部署机 上把管理页在真浏览器里走了一遍,并把 `real_ip_from` 放到了它做出来要解决的那个场景里(CF 挡在前面)。

- 走查(headless Chromium 打 `http://127.0.0.1:8088/ui/`,经 ssh 端口转发):口令登录换到会话 cookie,页头变成 `token·可写` + 退出;概览报 12 站点 / 8 启用 / 2 监听口 / 6 张证与各自剩余天数、3 个 upstream 全绿、缓存 0 B / 64.0 MiB;站点表把「定义在哪个文件」列出来,`backrun.yaml` 与 `xg.yaml` 混排正确,`catchall` 带兜底标;后端页 3/3 可用并列出地址;证书页的 issuer 与 SAN 与 `openssl s_client` 看到的一致;配置页拿到 `/etc/orbweb/orbweb.yaml` 全文可编辑;日志页实时收到真访问行(带 `listener=`/`site=`/`rt=` 那些字段);指标页四张图,三张有曲线(请求速率、P50 1.00ms / P99 1.98ms、5xx 0% + 4xx 6%),缓存那张在无可缓存请求时写「这段时间没有可缓存的请求」而不是画一条 0 —— 空态是对的。
- `real_ip_from` 上真链路:`book`/`mj`/`ws`/`rust-doc.com` 走 Cloudflare,对端永远是 CF 边缘,`book.log` 里改之前全是 `162.158.179.174`、`104.23.168.54` 这类地址;把 CF 的 22 段(取自 `https://api.cloudflare.com/client/v4/ips`)写进 `web` 与 `web-tls` 两个 listener,`PUT /config` 热加载 —— `version` 1 → 2、12 站点不变、进程没换(`listen` 的结构指纹只含 `addr`/`tls` 与条目增删,所以这个字段不需要 `--upgrade`)。之后同一份日志里就是真客户端 `203.0.113.145`;直连的 `backrun.cn` 不在这张表里,照旧按对端记 —— 只裁得动可信对端,说的就是这个。
- 换上新二进制(`eba92b7`)再验一遍静态压缩:`rsync` 源码(排除 `target`/`node_modules`/`tmp`)→ 部署机 上 `cargo build --release` 3m36s → `install` 成 `/usr/local/bin/orbweb.new` 再 `mv -f` 覆盖(运行中的可执行文件不能就地覆盖)→ `systemctl restart`。五个域名的入口文件全部 `HTTP/2 200` + `content-encoding: gzip` + `vary: accept-encoding` + `w/"..."` + `server: orbweb`;三个 dist 目录里一个 `.gz` 替身都没有,走的是当场压那一条
- 编码选择与流收尾在真机上验(`d68d03c`):`ws.rust-doc.com` 的静态 location 开成 `gzip` + `brotli` + `zstd`,其余保持只有 `gzip`。`Accept-Encoding` 矩阵逐条对上:浏览器那串 `gzip, deflate, br, zstd` 拿 `br`(客户端写的顺序不算偏好),`zstd, gzip` 拿 `zstd`,`gzip` 拿 `gzip`,`br` 单给也拿 `br`,`deflate`/`identity`/`*` 三份都不压(358 字节原样发 + `vary: accept-encoding`);只开 gzip 的那条上 `br, gzip` 现在也拿 gzip(改之前它一份都不压)。520 KB 的 `umi.js` 分块流出去,三种编码各自解回 `2028facb...`,与 `Accept-Encoding: identity` 那份完全一致 —— 用的是严格解码器(brotli 参考工具、node、zstd、gzip),不是 curl。headless Chromium 打开 `/` 落到 `/register`,SPA 起来了(注册表单渲染出来),它拿的是 zstd 那份。就是这一轮在部署机上发现 brotli 的流是断的,见上面「brotli 的响应是断的」。
- 变体一致性在真机上复验:同一份入口文件的 GET 与 HEAD 描述同一份(都是 gzip、同一个弱校验符、都不带 `Content-Length`),拿这个弱校验符做 `If-None-Match` 得 304;不提 `Accept-Encoding` 的那一份是明文(强校验符、`content-length: 9318`、`accept-ranges: bytes`);`Range: bytes=0-99` 落在压过的响应上是 `content-range: bytes 0-99/9318`(区间基准仍是明文的)
- 反代那一跳没改形状:`mj` 的 `/v1/health/live` 200、`POST /api/user/create` 405 与直连后端一致;`ws.rust-doc.com/api/room/` 带升级头的请求由后端自己答 404(那条路由要带房间号),orbweb 没有把它变成 502 或挂住。零停机升级用**部署产物**重跑 23 项全绿
- 启动日志照旧一句 warn:`listen web-tls: no certificate for rust-doc.com`。这不是漏签:内容站点的 `server_names` 里留着 apex,而 apex 没有 A 记录,HTTP-01 证不了它,带上它整张 order 作废 —— 所以领证由明文口的 `rust-doc-http`(只带 www)完成,这句 warn 是对一个到不了的名字的准确描述。加上 A 记录之后把 apex 并回内容站点、删掉 `rust-doc-http`,这句自然消失
- 找日志时绕了一下,不是 bug:`book`/`backrun` 这些站点自己写了 `access_log.file`,访问行只进各自的文件,全局 `access.log` 里当然找不到(口径见 docs/05「access log 有两种落点」)。

### 6.4 全套回归(2026-12-25 13:56,HEAD eba92b7,已执行)

| 套件 | 结果 |
| --- | --- |
| `cargo test` | 195 项全绿 |
| `cd web && pnpm test` | 117 项全绿 |
| `tmp/m2_check.sh` | 263 项全绿 |
| `tmp/ws_check.sh` | 44 项全绿 |
| `tmp/cache_check.sh` | 145 项全绿 |
| `tmp/h2_check.sh` | 20 项全绿 |
| `tmp/watch_check.sh` | 25 项全绿 |
| `tmp/metrics_check.sh` | 55 项全绿 |
| `tmp/logs_check.sh` | 35 项全绿 |
| `tmp/m3_check.sh` | 259 项全绿 |
| `tmp/acme_check.sh` | 66 项全绿 |
| `tmp/dns01_check.sh` | 32 项全绿 |
| `tmp/upgrade_check.sh` | 23 项全绿 —— 在部署机上拿**部署产物** `/usr/local/bin/orbweb` 跑的(Linux only:fd 交接是 pingora 的 Linux 实现) |

一次假失败值得记下来:m2 头一轮红了 10 条,根因是本地一条 ssh 隧道占着 `127.0.0.1:18088` —— m2 的 `listen: behind-proxy` 正是这个口,绑不上那台实例就没起来,于是那一段 9 条断言全收到主实例的 404,而先红的是 `run --test preflights and exits`(它要绑同一批口)。也就是说端口冲突的样子是「一条 preflight 红 + 某一段整片 404」,而不是脚本自己报 bind 失败;跑端到端之前 `lsof -nP -iTCP -sTCP:LISTEN | grep 18` 看一眼,或者先把隧道停掉。

### 6.5 每请求的分配与全局锁(P0,已执行)

架构复审性能那一栏的 P0 一批。口径只有一条:请求路径上「每次都要、而每次算出来都一样」的活儿挪走 —— 挪到配置编译期,或者换成一次原子加。基准与热升级的 Linux 侧读数在 6.7:吞吐读不出变化,分配计数上每请求少 36 次(访问日志开着时)。

- **日志阈值** `logger.rs`:`Levels::overrides` 由 `Mutex<Vec<..>>` 换成 `ArcSwap<Vec<..>>`,`enabled()` 从「每条日志一次锁」变成一次 `load`(`PUT /log/level` 重建整张表发布,它够稀);`matches_target` 不再 `format!("{rule}::")`,`::` 边界逐字节比;规则按名字降序存,`allows` 取第一条命中的 —— 前缀嵌套时更窄的那条先答,`*` 一定排在具名规则之后。补两条单测(嵌套规则的两种写入顺序、`*` 不遮蔽具名规则)。带 `target` 的 `PUT /log/level` 另外单独起实例验了一遍:ceiling 不动,只有 `orbweb::tls` 的 debug 行出现,调回 error 就停。
- **指标** `metrics.rs`:直方图改存「落进这一格」的增量,`write` 时前缀和成 Prometheus 要的累计值 —— 一次观测从最多 13 次 `fetch_add` 降到 1 次,代价是每次 scrape 多一个 13 步循环。`X-Cache` verdict 计数从 `Registry`(拿锁 + 格式化 key)换成 `static [AtomicU64; 5]`,顺带删掉只为它存在的 `Registry::get_if`。
- **访问日志** `logging.rs`:`retry_now` 加 `any_failure: AtomicBool` 快路径,没坏过的磁盘不再让每个请求去碰 `failures` 锁;`format_json` 不再先搭一棵 `serde_json::Map`(20 个 key 串 + 20 个 value 串 + 树 + 再序列化一遍),改成 `Serialize` 直接写进输出缓冲;`format_text` 的时间戳与 `"METHOD path proto"` 就地写,少 3 次分配;`line()` 收单个 `format`、返回 `String`(站点只有一个 format),多格式的 `format_lines`/`name_of` 没有生产调用方,删。JSON 键序由 `Map` 的字母序变成文档表格的顺序,补一条按序断言。
- **日志流** `live.rs`:加 `publish_owned`,访问日志那份写完文件就没人再读的 `String` 直接交进环形缓冲,每条日志少一次整行拷贝。
- **转发头** `access.rs`/`proxy.rs`:`X-Forwarded-Proto`/`X-Forwarded-Host` 收成 `HeaderName` 常量,与 `X_FORWARDED_FOR` 放一处;`X-Forwarded-*` 的 append/insert、`clear_request_headers`/`clear_response_headers` 的 `remove_header`、`host_header` 读 `Host` 全改传 `&HeaderName` —— pingora 的大小写保留表对文本名每次都要 parse 回 `HeaderName`,超过 12 字节还要额外分配,而这些名字在配置编译期就定了。`respond_with` 的头名由 `String` 改 `&'static str`(调用方本来就写字面量)。
- **静态响应** `staticfile.rs`:`ETag`/`Last-Modified`/`Content-Type`/`Content-Length`/`Accept-Ranges` 全用 `http::header` 常量,理由同上。

两条复审结论核对之后不算数:

- `cache.rs::strip_listed_headers`「没有 `private=`/`no-cache=` 也白 clone 一份 `ResponseHeader`」:pingora 的 `response_cache_filter` 给的是 `&ResponseHeader`,而 `CacheMeta` 要自己留一份,这份 clone 是接口要求的,先判空再 clone 只是写法。
- 流式下载每 64 KiB 一次 `vec![0u8; want]`(一次分配 + 一次 memset):分配换不掉(块的所有权要交给 writer,又没有缓冲池),memset 可以用 `read_buf` 省掉,但 `BytesMut::with_capacity` 的 capacity 可能大于还欠客户端的字节数,读过头就得把余下那截留在缓冲里,尾部截断那条路径要重写 —— 留到有读数可对的时候再做。

三处脚本毛病(会让人误判成产品问题):

- `tmp/cache_check.sh` 唤醒后端的探测写的是 `curl -sS`,而后端还没 bind 上时代理回 502、`curl` 照样退出 0,于是 gzip 三条固定红;探测改 `-fsS` 之后 145/145。
- `tmp/h2_check.sh` 收尾的 `for f in "${fails[@]}"` 在 bash 3.2 + `set -u` 下,零失败反而报 unbound variable;改成 `${fails[@]+"${fails[@]}"}`。
- `tmp/acme_check.sh` 那两条 flock 检查要 `flock(1)`,macOS 自带没有:直接 `./tmp/acme_check.sh` 会红 2 条(锁没持有,订单直接成功返回 200),换成带 `flock` builtin 的 bash 跑(`bash tmp/acme_check.sh`)就 66/66。

回归(2026-12-25 18:2x,工作区 = ecebba5 + 这批未提交改动):

| 套件 | 结果 |
| --- | --- |
| `cargo test` | 196 项全绿(比上一轮 +2 条日志阈值单测,−1 条删掉的多格式测试) |
| `cd web && pnpm test` | 117 项全绿 |
| `tmp/m2_check.sh` | 263 项全绿 |
| `tmp/ws_check.sh` | 44 项全绿 |
| `tmp/cache_check.sh` | 145 项全绿 |
| `tmp/h2_check.sh` | 20 项全绿 |
| `tmp/watch_check.sh` | 25 项全绿 |
| `tmp/metrics_check.sh` | 55 项全绿(含「桶是累计值且不超过总数」那条 awk) |
| `tmp/logs_check.sh` | 35 项全绿 |
| `tmp/m3_check.sh` | 259 项全绿 |
| `tmp/acme_check.sh` | 66 项全绿(见上,要用带 `flock` 的 bash) |
| `tmp/dns01_check.sh` | 32 项全绿 |
| `tmp/upgrade_check.sh` | 本轮没跑(Linux only,上一轮在部署机上跑过) |

### 6.6 结构归一与两处阻塞点挪走(P1,已执行)

6.5 那一批之后的第二批,收的是复审清单里**逐条核对之后仍然成立**的部分。两条口径:同一件事在两个地方各写一遍的,合成一处;请求路径与管理口上「按设计要烧 CPU 或要等磁盘」的调用,从异步 runtime 上挪走。错误句子、状态码、JSON 字段逐字没动 —— `tmp/*.sh` 与 `web/src` 就是这套 API 的契约测试,归一只能改代码路径。

- **管理口的错误表示** `admin.rs`:原来六套并存(`Reject`、`EditError`、`IssueError`、`err(status, msg)`、`unauthorized()`、handler 直接回 `Vec<String>`),同一个 `Reject` 在 `:1172` 与 `:2100` 各映射一次状态码(Structural→409 / Invalid→422),两份自由漂移。现在一个 `ApiError` + 一个 `IntoResponse`:`status()` 是 crate 里唯一一处 `Reject`→状态码的 `match`,`message()` 既是响应正文也是一条拒绝日志 —— 同一次拒绝不会在两边各讲一个故事。`err()` 退化成 `ApiError::Status` 的包装,`unauthorized()` 删。改成 `Result<Response, ApiError>` 的:`logs`/`logs_stream`/`get_config`/`check`/`put_config`/`reload`/`rollback`/`list_sites`/`get_site`/`put_site`/`put_site_enabled`/`check_site`/`put_servers`/`issue_cert`/`purge_cache`,以及 `locate`/`not_found`/`one_site_yaml`/`body_name_matches_path`/`not_a_key`/`who_calls`;`status`/`readyz`/`scrape`/`login`/`logout`/`whoami`/`list_certs`/日志级别/`gate`/`precondition`/ui 那几个要么没有错误分支要么正文是定制的,仍是 `-> Response`。
- **写操作前言** `admin.rs`:`write_file()`(入口文件 vs fragment 的分叉 ×3、`{"ok":true,"version":N}` 尾巴 ×5、applied/refused 日志)与 `apply_config()`(整份配置那条,带 `sites_before`/`sites_after`)。顺带归一:`body_name_matches_path`(两份 20 行的正文名 vs 路径名检查)、`lines_of_span`(取 span 前后各几行 ×2)、`defined_names(text, section)`(原来 `defines_site`/`defines_key`/`site_names_in` 各自把文件扫一遍)、purge 的键名判定。role 字符串改口 `config::AdminRole::name()`,`admin.rs` 里不再自己 `match` 一遍。
- **配置校验规则** `config.rs`/`router.rs`/`acme.rs`:四条重复规则各留一份实现。① 「IP / CIDR / `all`」:validate 侧不再自己 `parse::<IpNet>() || parse::<IpAddr>() || matches!("all"|"any")`,改调 ACL 编译用的 `access::parse_networks` —— 能过校验与能进 ACL 从此是同一个判定;listen 与 admin 两处「信任 `all`」警告合成 `trusts_all_warning(at, entries, consequence)`,两边只交自己那句后果。② 可签发名:`config::issuable_name(name, dns01)`,`validate_auto_tls` 拒没有名字的站点与 `acme::build_plan` 挑进订单的名字问的是同一处。③ header 名:`valid_header_name` 改问 `http::HeaderName::from_bytes`,手写字符类删掉(它比 `HeaderName` 严,会把 header 层收得下的名字判成配置错误);`HeaderName` 收得下而这里仍拒的只有 `:` 开头 —— 那是 HTTP/2 伪头,`headers:`/`cache.vary` 写的是普通字段。代价:`cache.vary` 那句报错(`letters, digits, -、_、. 和 !`)现在是低估;`cache_check` 断言的 `bad name` 与 `m3` 断言的 admin `allow` 那句都照旧拒。④ 字节数:`config::byte_size(at, field, raw)` 统一「`<位置>`: `<字段>` <为什么>」这句话,站点 `max_body_size`、location `max_body_size`、`server.cache.max_bytes`/`max_object_size`、`router::build_site`、`router::build_location`、`main.rs` 六处用它,`parse_byte_size` 只留语法。
- **bcrypt 出 worker** `access.rs`/`proxy.rs`:`bcrypt::verify` 按设计要烧 50–100 ms CPU,跑在 listener 的 worker 上就是这一条 worker 谁也服务不了,而洪水请求每一条都会走到它前面(限速只挡超出配额的那部分)。`Credential::Bcrypt` 改存 `Arc<str>`,查用户与解 base64 留在当场,比较交给 `spawn_blocking`;`{SHA}` 与明文是微秒级,仍当场比完,不付这一跳。`authenticate()` 只剩 `#[cfg(test)]` 那份(单测谈的是哪种哈希收哪种口令,不该各自搭一个 runtime),请求路径只有 `authenticate_async`。blocking 任务 panic 或被取消 → 当作验证失败,不是 500。
- **日志句柄归属** `logging.rs`/`main.rs`/`reload.rs`/`proxy.rs`:`static FILES: LazyLock<LogFiles>` 与 `logging::files()` 删掉,`main.rs` 建一个 `Arc<LogFiles>` 交给每个 listener 的 `Orbweb`、`Applier`、`Maintenance` —— `docs/02-architecture.md` 画的本来就是这条注入边。`static` 的 `Drop` 永不跑(6.5 记过),`Maintenance` 的收尾 drain 只是补偿;现在句柄有明确的持有者,logrotate 那条 `reopen()` 在 `Applier` 手里。
- **后端计数** `pool.rs`:`InflightTable` 的 key 由 `String` 改 `SocketAddr` —— `least_conn` 排名原来每个候选一次读锁 + 一次地址格式化,现在整轮一次读锁、零分配,每次尝试也少一次 `to_string`;`Passive` 加 `marked: AtomicBool`,没有后端被标记时 `available`/`note_success` 不再抢池 mutex(健康集群里这是每请求「候选数 + 1」次锁)。补一条单测把 flag 的三条路径钉住:标记到 `fall`、成功解除、reload 把后端摘掉。端到端脚本从不把后端打下来,这条快路径只有单测兜着。

核对之后不算数、以及归一时踩到的:

- **一条加字段的漂移(有意保留)**:`PUT /sites/{name}`、`PUT /upstreams/{name}/servers`、`PUT /sites/{name}/enabled` 在「文件里本来就是这段文字」时,原来答 `{ok,version,site,file}`,现在多带 `unchanged:true` 与 `note`。原因不是归一写错了,而是旧 handler 拿到 `apply_edit` 的 `Response` 之后,只要状态是成功就**整份覆写**成正文自己的 `{ok,version,site,file}`,把 `EditError::NoChange` 那句 `note` 和 `unchanged` 一起丢掉(`ecebba5` 的 `admin.rs:1463-1472`,`apply_edit` 的 NoChange 分支在 `:2091`),于是 `web/src/pages/SiteEditor.tsx:81` 那句「文件里已经是这个内容」在这三个端点上永远不出现。归一之后 `write_file` 读这个分支,字段就出来了 —— 加字段,不减字段,老客户端忽略即可。`m3` 补两条断言钉住(再写一遍同样的文字 → `unchanged:true` 且版本不动),259 项变 261 项。写进磁盘的字节两版逐字节相同(同一份 fragment 各写一次,`diff` 干净)。
- `PUT /sites/{name}` 的正文原来还带 `sites_before`/`sites_after`:只有 `PUT /config` 那条有文档,也只有 `Config.tsx` 读。归一后按文档的 `{ok,version,site,file}` 答,整份配置那条仍带这两个字段。
- 中途踩到过 `err()` → `IntoResponse` → `err()` 的无限递归(第一个 412 就把 admin runtime 的栈打爆),现在 `{"error": …}` 由 `IntoResponse` 自己拼。
- 入口文件那条写路径没有 NoChange:条目写在入口文件里时,逐字节相同的再写仍会重写文件、重应用配置、发一个版本、留一条审计与一个回滚槽,而 fragment 里同样的再写什么都不花。补上之前要想清楚「磁盘已是这段文字、跑着的不是它」时跳过 apply 的代价(见「复审」那节记的 `m3:520-530`)。6.10 收掉了:那个代价两处已有的规则早就付过了。
- `apply_lock` 是 `std::sync::Mutex`,持有期间读文件、解析、建表、fsync。管理口这侧已经挪到 blocking pool,不再占 axum 的 worker;但 `ReloadService`/`ConfigWatcher` 仍在自己的 runtime 上内联调 `apply_watched`,同一份停顿换了个 service —— 留 P2。`write_atomic` 在锁里 fsync,所以 `POST /check`(要写探测文件)会挡住一次真 apply:这是有意的,只是两边现在共用默认 512 线程的 blocking pool。两条都在 6.9 收掉了(两个 service 上池;而 `POST /check/site` 改成内存里替换候选,根本不碰盘,也就不再需要那把锁 —— 顺带修掉它顺手 `forgive_change` 吞掉外部编辑的那条)。

回归(2026-12-25 19:2x–19:3x,工作区 = ecebba5 + 6.5 与 6.6 两批未提交改动;`cargo fmt` 后 `cargo build --all-targets` 与 `cargo clippy --all-targets` 都是 0 warning,`cd web && pnpm lint && pnpm build` 干净):

| 套件 | 结果 |
| --- | --- |
| `cargo test` | 198 项全绿(6.6 新增:bcrypt 走线程池与走当场两条路答案一致、passive 标记的三条路径) |
| `cd web && pnpm test` | 117 项全绿 |
| `tmp/m2_check.sh` | 263 项全绿(含 `bcrypt entry -> 200` 那条,以及归一后的四条校验文案) |
| `tmp/ws_check.sh` | 44 项全绿 |
| `tmp/cache_check.sh` | 145 项全绿 |
| `tmp/h2_check.sh` | 20 项全绿 |
| `tmp/watch_check.sh` | 25 项全绿 |
| `tmp/metrics_check.sh` | 55 项全绿 |
| `tmp/logs_check.sh` | 35 项全绿(`LogFiles` 注入之后:写文件、`reopen`、每秒 flush 都照旧) |
| `tmp/m3_check.sh` | 261 项全绿(259 + 上面那两条 `unchanged`) |
| `tmp/acme_check.sh` | 66 项全绿(要用带 `flock` 的 bash 跑,见 6.5) |
| `tmp/dns01_check.sh` | 32 项全绿 |
| `tmp/upgrade_check.sh` | 本轮没跑(Linux only,上一轮在部署机上跑过) |

**换二进制对拍**(证明这批改的是结构不是行为):在 `ecebba5` 的 worktree 里编出改动前的二进制,拿它跑**新**套件 —— logs 35/0、metrics 55/0、m2 263/0、cache 145/0 全绿;m3 255/5,其中 4 条是 worktree 里 `web/dist` 是空的(`build.rs` 会建一个空目录,`include_dir!` 于是什么都没编进去,`/ui/` 自然 404),剩下 1 条就是上面那条加字段的 `unchanged`(旧版没这个字段,断言读到 `null`)。反向(旧套件 + 新二进制)在 worktree 里跑不干净:`tmp/m2.yaml` 与 `tmp/m3-front/front.yaml` 里烘的是 `本机仓库目录/...` 绝对路径,日志与 fixture 落进本仓,断言读的却是 worktree 的相对路径,于是 m2 红 17 条、m3 红 24 条,全在访问日志与 `/ui/` 那两段;同一批断言在新仓里跑新二进制是 263/0 与 261/0。顺带记一笔:`tmp/logs_check.sh` 不在版本库里(`git ls-files tmp/` 没有它),换机器就丢。

**复审(`ecebba5..988e4a8`)**:三份并行只读审查(admin 面 / 校验面 / 数据面)+ 上面那组换二进制对拍。审出 5 条真漂移,全部当场改掉并补了断言;另外两处文档过期、一处死条件。

| 漂移 | 用户可见面 | 成因 | 修法 | 钉住它的断言 |
| --- | --- | --- | --- | --- |
| `ETag`、`Last-Modified` 换成 `http::header` 常量 | 静态 200/206/304/412 的头名成了 `etag:`、`last-modified:` | pingora 只对 `case_header_name.rs` 那张表里的十几个名字保留 titled 拼写,表外的 `HeaderName` 一律按 `as_str()` 小写写出;文字拼写(`&'static str`)才是原样上线 | 这两个名字回到文字拼写(文字拼写不额外付解析代价,`&'static str` 免解析) | `m2`:大小写敏感地数 `^(ETag\|Last-Modified): ` 必须是 2;`gz_lm` 取空即红 —— 之前那条 If-Range 断言取到空串,发的是空校验符,Range 照切,断言空转通过 |
| `X-Forwarded-For/-Proto/-Host` 换成常量 | origin 看到的三个头名全小写;客户端自己发来的那行在出口也被改成小写 | 同上,这三个都不在 pingora 的表里 | 四处写回文字拼写;读(访问规则、`append_xff` 数行数)仍走 `HeaderName` 常量 | `echo.py` 多回一个 `names`(收到的头名,原样),`realxff.test` 断言三个拼法都在 |
| `slow` 副本提到访问行之前 | 错误日志与 `GET /logs?kind=both` 里同一请求的两行先后反了;`docs/04-features.md` 说的是同一行「再打一次」 | 为了 `live::publish_owned(line)` 移动所有权顺手前移 | 访问行先发,慢副本 `line.clone()` 之后发 —— 只有慢到值得再看一眼的请求付这次拷贝 | `logs`:`kind=both` 里同一请求 access 行的 `seq` 必须小于 slow 行的 `seq` |
| `write_file` 的 `Err` 分支共用一句 `refused` | 磁盘 I/O 的 500 在错误日志里长得像一次配置被拒(`grep refused` 会一并捞出 500) | 三处 `match` 合成一处时没分错误种类 | `ApiError::Io` 走 `log::error!("admin {what}: …")`,真正的拒绝仍记 `refused` | —(日志措辞,脚本不断言) |
| `PUT /log/level` 带 `target` 的读改写没有锁 | 两条并发的 target 级写会丢一条,`GET /log/level` 只报一个 | levels 换 `ArcSwap` 时把旧的 `Mutex` 一起换掉了 | 写侧一把 `write_lock`,读侧仍然无锁 | —(并发,单测不便) |

顺带修掉的:

- `docs/03-config-reference.md` 的头名规则还写着旧集(非空、长度 < 200、只含 `alnum - _ . !`)。改成 `HeaderName::from_bytes` 的 token 集与类型自己的长度上限,并说明 `:` 被拒不是额外规则。实测(`orbweb check` 的 `response_headers`):`X#A` 与 250 字符的名字都收,`:method`、`:status`、`bad name`、空串仍拒,报错句子逐字未变。
- `valid_header_name` 里 `!name.starts_with(':')` 是死条件 —— `HEADER_CHARS` 把 `:` 映射成 0,类型自己就拒伪头。删掉,上面那组实测就是删掉之后的行为。
- `docs/07-admin-api.md` 的 `PUT /sites/{name}`、`PUT /upstreams/{name}/servers` 两行补上 no-op 时的 `unchanged`/`note`(见「核对之后不算数」第一条)。

两条文档/实现不符也一起收掉了(都是本提交之前就有的):`docs/07` 的 `POST /certs/issue` 那行原来写「站点不存在或没开 `auto_tls` → `404`」,而没配 `server.auto_tls` 时实现答的是 `422`(`admin.rs:2070-2077`,站点不存在才是 `404`)—— 改文档,状态码是契约,422 的语义也更对(请求没毛病,是服务器没 CA 可下单)。`PUT /sites/{name}/enabled` 的 no-op 分支补上了 `file`:三个写端点现在形状一致,`web/src/pages/Sites.tsx:82-87` 只读 `unchanged`/`version`,所以是纯加字段。

补上的可执行覆盖(此前只有文档钉全句、脚本匹子串,下次归一不会有测试响):`m2:961` 与 `m3:944` 的两条 `trusts \`all\`` 换成整句(含 `listen \`web\`:` / `server.admin:` 前缀与后半句措辞,实测逐字取自 `$BIN check` 的输出);`cache_check.sh:65` 从只匹前缀 `server.cache` 换成整句 ``server.cache: `max_bytes` unknown size unit `x` in `8x` ``;`m3:103-106` 新增一条 `access` 值非法的整句断言(这句此前**零**可执行覆盖)。

顺带钉住一个此前没人写的不对称:`unchanged` 只在条目**写在 fragment 里**时出现。条目在入口文件里时 `write_file` 走的是整份 `apply(Source::Text)` —— 文件重写、配置重应用,所以逐字节相同的再写**照旧发一个版本**(`m3` 实测 13 → 14),也没有 `unchanged`。这个分叉 `ecebba5` 就有(旧 `put_site` 同样按 `path == entry` 分岔),不是这批引入的。要把入口这条路也接上 NoChange,得先想清楚「磁盘已经是这段文字、跑着的却不是它」时跳过 apply 会不会让一次外部编辑继续不生效 —— 留 P2,`m3:520-530` 两条断言会先响。(6.10 接上了,两条断言反过来钉住了新形状。)

`tmp/logs_check.sh` 之前没进版本库(那 36 项日志断言只活在本机),已补进仓库。

复审确认逐字节或逐值一致的大面(不用再自己读 diff):访问日志两种格式(时间戳、`"METHOD path proto"` 的逐字段转义、`rt=`/`ut=` 的三位小数、json 的 20 个键与类型,只有键序按上面有意改动)、写日志的时机与 `reopen` 的调用点(SIGHUP / watcher / 管理口三条路都汇进 `apply` 与 `apply_watched`)、htpasswd 的三种答案与 bcrypt 的 72 字节截断、LB 的选择顺序与 `/status` 的 `inflight`/`marked_down`、`/metrics` 的 exposition 逐行、`real_ip_from`/`access`/`byte_size`/`issuable_name` 的接受集与整句、`docs/07` 表格逐行。

复审之后的回归(2026-12-25 20:1x,`cargo fmt` 之后 `cargo build --all-targets` 与 `cargo clippy --all-targets` 都是 0 warning,`cargo test` 198 全绿):`logs 36`(+1 慢副本顺序)、`m2 268`(+5 头名大小写)、`m3 265`(+1 `access` 值整句、+2 入口/fragment 的 no-op 不对称、+1 no-op 也报 `file`)、`cache 145`(错误句换成整句)、`ws 44`、`h2 20`、`metrics 55`、`watch 25`、`acme 66`、`dns01 32`,全 0 失败。`web/` 这轮没动,`pnpm test` 117 沿用上一轮;`upgrade_check` 是 Linux only,补跑在 6.7(23 项全绿)。

### 6.7 这批欠的两项 Linux 侧验证(已执行)

6.5 与 6.6 各欠一项,一起补了。容器还是 6.2 那个 `orbweb-linux`(`rust:1-bookworm`,linux/arm64,10 核),`/src` 只读挂仓库、`CARGO_TARGET_DIR=/target-linux`;对照的改前二进制是把 `ecebba5` 的树 `docker cp` 进容器单独编的 release(`CARGO_TARGET_DIR=/target-linux-old`),所以 A/B 是同一台机器、同一晚、同一 fixture。

**零停机升级**:`tmp/upgrade_check.sh` **23 项全绿**(HEAD 的 debug 二进制)。这批动了 `cmd_run` 组合根(`LogFiles` 在这里建好,注入给每个 listener 的 proxy、`Applier`、maintenance;`logging::files()` 删掉)与启动顺序,而 `--upgrade` 走的正是「新进程建自己的组合根 + 从旧进程手里接 listener fd」那条路:交接、在途请求不掉、新 listener 起来、冷启动 `--upgrade` 自己 bind,四条都在。

**吞吐**:每格三轮 × 三遍(第二遍起把两个二进制的顺序倒过来,抵消机器漂移),取中位。

| 格子(RPS) | `ecebba5`(改前) | HEAD(改后) | 差 | 同一二进制三遍的散布 |
| --- | --- | --- | --- | --- |
| 静态 新建连接 | 43 286 / 43 621 / 44 552 → **43 621** | 44 594 / 44 987 / 43 602 → **44 594** | +2.2% | ±1.6% |
| 静态 keepalive | 96 976 / 97 271 / 96 200 → **96 976** | 95 222 / 96 850 / 96 094 → **96 094** | −0.9% | ±0.9% |
| 反代 新建连接 | 36 566 / 36 648 / 36 270 → **36 566** | 38 888 / 36 305 / 36 912 → **36 912** | +0.9% | ±3.5% |
| 反代 keepalive | 47 379 / 47 183 / 46 671 → **47 183** | 47 346 / 46 792 / 46 602 → **46 792** | −0.8% | ±0.8% |

同容器的 nginx 1.22.1 对照这几轮自己在 179.8k–190.5k(静态 keepalive)之间摆,单这一项就 5.6%。**结论:吞吐读不出变化。** 第一遍的「反代新建连接 +6.4%」在第二、三遍里没复现(36 305 / 36 912 对 36 648 / 36 270),是噪声;那一格本身也是四格里最不稳的(±3.5%)。RSS 两版重叠(静态 34.5–38.5 MiB、反代 39.0–44.1 MiB),P99 两边都是 1–2 ms。

**为什么 `ab` 看不见这批**:基准 fixture 的 `server.access_log.enabled: false`(`tmp/bench_linux.sh` 里写死的),而 P0 的主战场就是访问日志那条路 —— 格式化、`publish_owned`、`LogFiles` 的失败快路径,一行都没走到;静态侧剩下的头名常量收益又被大小写修复抵掉一截(`ETag`/`Last-Modified` 回到文本拼写,每次调用回到一次 parse)。

**换成数分配**(mimalloc 的 `debug` feature 把统计编进去,`MIMALLOC_SHOW_STATS=1` 退出时打印;两版同待,这个 build 的吞吐不作数,只数次数):

| 静态 keepalive,200 000 请求 | `ecebba5` | HEAD | 差 |
| --- | --- | --- | --- |
| 访问日志关 —— 分配次数 | 9 530 665(47.7 次/请求) | 9 530 664(47.7 次/请求) | 0(同一档) |
| 访问日志关 —— 分配字节 | 6.7 GiB(35 KiB/请求) | 6.7 GiB | 0 |
| **访问日志开(JSON)—— 分配次数** | **20 454 322(102.3 次/请求)** | **13 124 940(65.6 次/请求)** | **−36%,每请求少 36.7 次** |
| 访问日志开(JSON)—— 分配字节 | 7.7 GiB(41.2 KiB/请求) | 7.1 GiB(37.9 KiB/请求) | −7.8%,每请求少 3.3 KiB |

所以这批的账这样记:**每请求少掉 36 次分配是真的,吞吐上看不见也是真的** —— 36 次小对象分配相对 pingora 自己那几十次与一次系统调用的开销,本来就够不着 `ab` 的噪声底。日志关掉时两版逐 size-class 相同(400.2 K / 3.0 M / 1.4 M / 200.3 K),也说明静态那条路确实没被这批动到。

复现的坑,记下来免得下次再踩:

- `docker exec ... bash -lc` 是登录 shell,会把 `/usr/local/cargo/bin` 洗出 PATH,三条构建全没跑而脚本不响 —— 用 `bash -c`。
- 往容器里拷 `tmp/` 时 `cp -r` 与 `cp -a` 都会栽在 m2 那个故意做坏的 `tmp/web/unreadable.txt`(悬空 + 0 权限)上,用 `tar -C /src -cf - tmp | tar -C /work -xf -`。
- mimalloc 的统计要 feature 编进去才打印:`mimalloc = { version = "0.1", features = ["debug"] }`(默认 build 下 `MIMALLOC_SHOW_STATS=1` 一声不响)。
- 它打印的数只有 2–4 位有效数字(`7.7 GiB`、`3.0 M`),所以**别拿字节当尺子**,拿各 size-class 的次数相加;字节那栏的粒度是 0.1 GiB ≈ 每请求 0.55 KiB,比要看的小改动粗。
- shell 里 `local a=$1 b=/x-$a` 的 `$a` 在赋值生效前就展开了,四个 run 全写进同一个目录 —— 分成两行 `local`。

留下的口子:`tmp/bench_linux.sh` 四格全是 `access_log.enabled: false`,日志路径的改动在这份基准里永远是隐形的 —— 要么加一格开着日志的,要么默认开着(它测的是「代理层相对 nginx 的差」,开着日志才像真机)。分配计数那套依赖给 `mimalloc` 加 feature 重编,不适合原样收成仓库脚本。口子在 6.11 补上了。

### 6.8 部署到部署机:6.5/6.6 那批上真机 + 真机热升级(已执行)

21:25-21:36,`adb1f6f`。流程照 docs/05:`rsync` 源码(排除 `target`/`node_modules`/`tmp`/`.git`,带上 `web/dist`)→ 部署机 上 `/root/orbweb-src` 里 `cargo build --release --locked` **3m36s**(缓存热的,与 6.3 记的那次同量级)→ `install -m 0755` + `mv -f` 覆盖 `/usr/local/bin/orbweb`(运行中的可执行文件不能就地覆盖)→ **新二进制先对线上配置跑 `check`**:`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid` → docs/05:230-242 的两段交接。

**真机热升级是这批最该在真机上跑的一条** —— 6.7 的 23 项是在容器里,组合根(`LogFiles` 注入、`logging::files()` 删掉)与启动顺序的改动走的就是「新进程建自己的组合根 + 接 fd」这条路,而真机这一侧还有 systemd、pid 文件、`ReadWritePaths`、管理口 `bind_waiting` 这几层容器里没有的东西。

交接实测(四个真域名轮流打,整段交接期间不停):

| 读数 | 结果 |
| --- | --- |
| 交接期间打到四个域名的请求 | **737 次,全部 200,0 次连不上**(没有一次 `000`) |
| 交接次数 | 两次:在跑的 → 手工接棒进程(`runuser -u orbweb` 起)→ systemd 带 `--upgrade` 起的进程 |
| 归位核对 | `MainPID` = pid 文件 = 3108296;80/443/8088 同一个 pid;`pgrep -a orbweb` 只剩这一个;drop-in 已删,unit 的 `ExecStart` 回原样 |
| `bind_waiting` | `admin: 127.0.0.1:8088 is still held … waiting up to 20s` 第二次在真机出现 —— 等的是还没排空的旧进程,不是失败 |
| RSS | 新进程 3.5 分钟时 59.7 MiB / 19 线程;改前那个跑了 6 小时的进程是 102.1 MiB。uptime 不同,这条只能当读数,不能当结论 |

交接之后的核对:六个域名 http 301 / https 200,**字节数与改前逐格相同**(90 / 90 / 9318 / 29178 / 478 / 358);`mj` 的 `/v1/health/live` 200 且指标里 `orbweb_upstream_attempts_total{upstream="manju-api"}` 跟着加;入口文件仍 `HTTP/2 200` + `content-encoding: gzip` + `etag: W/"…"` + `vary: accept-encoding`;`/ui/` 与它的资源都 200,发的是新 bundle(`web/src` 自 `d68d03c` 之后没动,所以就是 6.3 在真浏览器里走过的那份);公网侧经 Cloudflare 四个域名 200(`server: cloudflare` + `cf-ray` 在);`orbweb reload` → `listener web: configuration 2 applied, 6 site(s)` 两个 listener 都到,退出码 0;新进程的日志里只剩两条已知 warn —— `no certificate for rust-doc.com`(apex 没 A 记录的那句真话)与上面那句 `bind_waiting`。

`tmp/upgrade_check.sh` 拿**部署产物** `/usr/local/bin/orbweb` 在部署机 上重跑:**23 项全绿**。

两个坑:

- `ssh 部署机 'cargo build'` 的非交互 shell 里 `/root/.cargo/bin` 不在 PATH,只响一句 `cargo: command not found`(命令本身退 0 之外不报错),构建其实没跑 —— 先 `export PATH=/root/.cargo/bin:$PATH`。与 6.7 容器里 `bash -lc` 那一条是同一类。
- `upgrade_check.sh` 按 `dirname $0/..` 找 `tmp/echo.py` 起上游。只把脚本单独拷到 `/root/` 跑,十个走反代的断言全红在 `502`(`the first process serves` 也红),看着像回归,其实是上游进程压根没起来。要么放进 `/root/tmp/upgrade_check.sh` + `/root/tmp/echo.py`,要么连着 `tmp/` 一起拷。

部署机上的完整记录:`/root/orbweb-xg-issues.md`。待观察的还是那条:`auto_tls` 的自动续期等窗口打开(orbweb 自己签的那张 2027-02-22 进窗口)。

### 6.9 两处阻塞点(P2,已执行)

P1 收尾时记下的两条:管理口的重活挪上 blocking pool 之后,同样的活儿还剩两处留在 runtime 线程上。这轮收掉,顺带发现第二条不只是慢。

**`SIGHUP` 与 watcher 的 apply 上池**:`ReloadService::reload_once` 与 `ConfigWatcher` 轮询命中之后,都改走 `admin::blocking`(那个 helper 从私有改成 `pub(crate)`,一条规则一处实现)。为什么值得动:`apply_lock` 是 `std::sync::Mutex`,一次 apply 从头到尾持有它 —— 读文件、解析、逐 listener 重建表(bcrypt 用户每次 reload 重验,`router.rs`)、`write_atomic` 的 fsync;而 pingora 给每个 background service 一个自己的 runtime,`BG reload` 那根线程在 apply 期间被 park,`shutdown.changed()` 轮不到 —— SIGTERM 落在一次大配置的 apply 中间时,这个 service 要等 apply 走完才应停。现在等的还是同样的活儿,但等的是池里的任务,这个 runtime 的定时器与 watch 在那期间照跑。说清一点:这条**不是**「停了 proxy 的 worker」—— 每个 service 一个 runtime,worker 不在上面 —— 是别把一根 runtime 线程拿去 park。口径:`apply` / `apply_file_edit` / `check_*` 的每个生产调用点现在都在 `admin::blocking` 里(grep 过一遍)。

**`POST /check/site` 不再碰磁盘**:`check_file_edit` 原来把候选写进那个 fragment、整份读回来解析建表、再把原文写回去,为的是「候选在盘上的那段时间里,别让 watcher 或 `SIGHUP` 读到它」。代价有两条:锁被一次 parse + 全表 build + 两次 fsync 占住,一次 check 能挡一次真 apply;更要紧的是还原那一下顺手 `forgive_change()`,把 watcher 的基线重取了一遍 —— **落在这个窗口里的操作员手改被当成已看过,在文件下次再动之前永远不会被应用**。现在候选在内存里替换:`Config::load_with(path, read)` 收一个读文件的闭包(`load` 成了它的 `fs::read_to_string` 特例),`check_file_edit` 只在进去之前读一次那个文件(为的是「文件不存在」那句答复仍归调用方答,替换本身会替一个还没人写过的 fragment 凭空供上文字),然后拿替换过的读法走整份配置。盘上什么都没发生,锁也不用拿了。

新增断言:

- `checking_a_fragment_edit_writes_nothing_and_forgives_nothing`(单测):候选里 dangling 的 `listen:` 被点名、合得来的候选过检、不存在的 fragment 仍回 `{path}: No such file or directory`;fragment 的字节一字未动、目录里没有 `.tmp.` 留下;最后一段是那条真 bug 的钉子 —— 先手改 fragment(成为 pending),跑一次 check,断言它**仍然 pending** 且随后能被应用。
- `a_blocking_apply_still_has_a_runtime_to_spawn_on`(单测):`admin::blocking` 里 `Handle::try_current()` 仍是 `Ok`。`apply_locked` 里那句 `tokio::spawn(pools.refresh())` 靠 `is_ok()` 兜着(单元测试在 runtime 之外跑,不能 panic),而现在**每一个** apply 都在池里 —— 要是池里的任务没有 runtime 上下文,改了 `servers:` 之后负载均衡不会立刻重取后端,要等下一次健康检查刷新,而且一声不响。
- `m3` +4(265 → 269):fragment 里那个站点自己的块过检、dangling listener 仍被点名、check 之后 `cksum` 与 `stat -f %m` 都没动 —— 后半句是配置管理器与任何盯 `mtime` 的人真正看得见的那一半。

文档:`docs/07` 的 `/check/site` 那行与 `docs/06` 的 m3 覆盖行补上「校验不落盘」;答复形状与状态码没动。

回归:`cargo fmt --check` 干净、`cargo clippy --all-targets` 0 warning、`cargo test` 200(198 + 2),`m3 269`、`watch 25`、`m2 268`、`logs 36`、`cache 145`、`metrics 55`、`ws 44`、`h2 20`、`acme 66`、`dns01 32`,全 0 失败。

### 6.10 入口文件的写路径也接上 NoChange(P2,已执行)

6.6 记下过这个不对称:`unchanged` 只在条目写在 fragment 里时出现 —— 条目在入口文件里时 `write_file` 走的是整份 `apply(Source::Text)`,逐字节相同的再写照旧重写文件、重应用配置、发一个版本、留一条审计与一个回滚槽。当时留着的问号是「磁盘已经是这段文字、跑着的却不是它」时跳过 apply 会不会让一次外部编辑继续不生效。

答案是**会,而这条代价两处已有的规则早就付过了**:`PUT /sites/{name}/enabled` 的提前返回比的是 `edited == text`(拼完的整份文件对文件本身),`apply_file_edit` 的 `NoChange` 比的也是 `previous == text` —— 两处都只看文件,不看跑着什么。入口这条路接上同一条判据之后,三个写端点对「文件里已经是这段文字」的回答与条目写在哪个文件无关;一次没应用的外部编辑照旧 pending,那是 `GET /sites` 的 `live:false` 与 `POST /reload`(或 watcher)的活儿,不是这条分支的活儿。

实现:`Applier::already_holds(text) -> Option<String>`,归一掉 `apply_locked` 写文件时会补的那个尾换行,命中就回那句 note。note 的拼法从 `apply_file_edit` 里抽出来成一个 `held_note(path, entry)`,两处共用 —— 它要点名文件,同一个事实不该因为条目在哪个文件而有两种写法。`write_file` 的入口分支在 `apply` 之前问一次;读不到文件就照常走 apply,让原来的读错误自己报。

`web/src/pages/SiteEditor.tsx` 那句「文件里已经是这个内容」在入口文件定义的站点上从此也会出现 —— 6.6 记的那条漂移说的就是它,此前它只在 fragment 站点上活着。

断言:`m3` +4(269 → 273)—— 入口文件里的站点块原样再 PUT 一遍:版本不动、`unchanged:true`、`note` 是 `tmp/m3-live.yaml already holds this configuration`;`PUT /upstreams/app-a/servers` 同样三份,原来钉不对称的那两条反过来钉新形状。`docs/07` 的两行去掉「定义在入口文件里的照旧发版本」那半句。

踩到一次假红:`cargo test` 不产出 `target/debug/orbweb`,而 `tmp/m3_check.sh` 自己也不 build —— 改了 Rust 不 `cargo build` 就跑 m3,跑的是上一版的二进制,新断言全红而其余 267 条照绿。

回归:`cargo fmt --check` 干净、`cargo clippy --all-targets` 0 lint、`cargo test` 200、`m3 273`、`m2 268`、`watch 25`、`cache 145`,全 0 失败。改动只在管理口的写路径与 `reload.rs` 的一个 helper,`logs`/`metrics`/`ws`/`h2`/`acme`/`dns01` 不经过 `write_file`,这轮没重跑(6.9 那批刚全绿过)。

### 6.11 基准补上「开着日志」与「命中缓存」两格(已执行)

6.7 末留的口子:基准四格全是 `access_log.enabled: false`,日志路径的改动在这份基准里永远隐形。补两格,顺便把「热路径仅剩的那把缓存锁值不值得动」问清楚。

- `logged` —— 同一个 4 KiB 静态文件,两边都开着访问日志(nginx 侧 `access_log … combined`,orbweb 侧 `access_log: {enabled: true, format: text, file: …}`)。`access_log` 是 server 级键而不是监听口级,所以这一格的 orbweb 是**第二个进程**;RSS 与线程两栏原来用 `pgrep -f "$BIN run"` 会把两个进程加在一起,现在按各自的 `-c` 参数分别匹配。
- `cache` —— 反代同一个后端,前面加一层缓存(orbweb 侧 `cache: default_ttl: 60s`,nginx 侧 `proxy_cache` 文件缓存)。上游不给 `Cache-Control`,是 `default_ttl` 让它可存。实测第一发 `X-Cache: MISS`、第二发 `HIT`,所以三 × 20 000 请求量的是命中。nginx 那一格是磁盘上的缓存文件,与内存档不同类,读法是「这一层要多少钱」而不是逐格对撞。

容器(linuxkit,10 核)、`ab -n 20000 -c 50`、3 轮取中位、两边 2 worker/进程。修完下面那两个 heredoc 坑之后又跑了一遍,这张是**干净脚本那一遍**:

| 格 | 连接 | nginx RPS | orbweb RPS | orbweb mean ms | orbweb 相对 |
| --- | --- | --- | --- | --- | --- |
| static | 新建 | 43 229 | 46 468 | 1.124 | +7% |
| static | keepalive | 174 474 | 92 791 | 0.539 | −47% |
| logged | 新建 | 44 056 | 45 896 | 1.089 | +4% |
| logged | keepalive | 184 476 | 80 026 | 0.625 | −57% |
| cache | 新建 | 2 832 | 37 880 | 1.320 | ×13 |
| cache | keepalive | 3 600 | 49 157 | 0.997 | ×14 |
| proxy | 新建 | 48 479 | 38 894 | 1.271 | −20% |
| proxy | keepalive | 52 122 | 49 896 | 1.002 | −4% |

6.16 更正:proxy 两格的 nginx 侧当时没开上游连接复用(不写 `upstream {}` + `keepalive` 就是每请求重连),orbweb 侧默认复用,所以那两格量的是「orbweb 复用」对「nginx 重连」。补上复用之后 nginx proxy keepalive 52 122 → 140 821、proxy 新建 48 479 → 41 628,另六格不动,见 6.16。

改脚本之前那一遍(注释被反引号吃掉几个词,生成的配置里指令本身没缺)读出的东西与这一遍一致,所以下面两条按两跑的范围记。

读出来的两件事:

1. **日志要的钱终于看得见**:orbweb 静态 keepalive 92.8k → 80.0k(**−14%**;上一遍 94.1k → 84.5k,−10%)。新建连接两遍都在噪声里(+4% / +15%)—— 那格开销被连接建立盖住。nginx 侧这两格自相矛盾(开着日志的 184.5k 比不开日志的 174.5k 还高,上一遍同向),说明这台盒子上 nginx 静态 keepalive 不是被日志决定的,那两格别当尺子;orbweb 侧两格两遍都自洽。
2. **缓存层在命中时几乎不要钱**:orbweb proxy keepalive 49.9k → cache keepalive 49.2k(**−1.5%**;上一遍 45.7k → 44.4k,−2.9%),新建连接 −2.6% / +1.9%。这一两个百分点是**整条命中路径**的钱:算键、拿 `MemoryCache` 那把 `Mutex`、命中写 LRU、`Arc` 引用、新鲜度判断、`X-Cache` 头。所以 P2 里「`MemoryCache` 单锁 + 命中写 LRU 是热路径仅剩的一把锁」这条**不动了**:换成分片锁能收回的是这一两个点里的一小截,代价是字节预算与淘汰要跟着分片走,而 `cache_check` 那 145 条覆盖的是现在这套整体一致的表 + `BTreeMap` LRU 索引。49k RPS、50 连接、10 核都撞不出它的 contention。哪天缓存命中成了主流量,再拿这一格当尺子重测。nginx 那两格顺带说明另一件事:同一份工作交给磁盘上的缓存文件,这台盒子上要 12.6–17.7ms/请求。

heredoc 咬人两次,记下来:`tmp/bench_linux.sh` 的两个 heredoc 是**不带引号**的(要展开 `$RUN`),而我往里写的注释用了反引号 —— 反引号在 heredoc 里是命令替换,`` `access_log: false` `` 被当命令跑了一遍,注释里那几个词从生成的配置里消失;`$upstream_cache_status` 更狠,`set -u` 撞上 nginx 自己那个未绑定的变量直接把脚本打断,生成的 nginx.conf 缺了 `events` 段,nginx 起不来,`want_same` 报「一边 0 字节」。heredoc 里的注释别写反引号,nginx 自己的变量写 `\$`。

### 6.12 ACME 的 429 与 Retry-After:查完不用动

P2 清单里那条「ACME 不处理 `429`/`Retry-After`」查了 `instant-acme` 0.8.6 的源码,结论是**一半本来就处理,另一半轮不到我们**:

- 订单轮询那条长路(`order.rs:218` 把响应的 `Retry-After` 存进 `Order.retry_after`,`:171`/`:194` 把它交给 `RetryPolicy::wait` 当下限)—— CA 要等多久就等多久,已经是按 CA 说的来。
- 一次性请求(`lib.rs:149` 的 newNonce:非 200 一律 `Err("error response from newNonce resource")`)—— 状态码与 `Retry-After` 都被丢掉,我们只看得到一句字符串。要在这里认出 429,只能在别人的错误文案上做字符串匹配,升级依赖就会咬人。
- 我们这层已有的是按名字递增的重试:`failed()`(`src/acme.rs:1060`)60s、2m、4m…… 封顶 6h,所以一次限流多花的是几次请求,不是一串。

不加代码。真要处理得让 crate 把状态码带出来,那是上游的事。

### 6.13 路由用的主机名不再复制(已执行)

`normalize_host` 原来回 `String`:每个请求要它一次(`SiteTable::find` 拿它算路由键),每次握手要它一次(`CertStore::lookup`),而绝大多数输入本来就是小写、没端口、没根点 —— 那次 `to_ascii_lowercase()` 是把调用方已有的字节白抄一遍。改成 `Cow<'_, str>`:全小写且没尾点就 `Cow::Borrowed`,真要改写的才 `Cow::Owned`。尾点先摘再折大小写(点不是字母,先后同结果),借用路径就一遍扫描。

波及 10 个调用点(`router.rs` 两处、`tls.rs` 三处、`main.rs` 两处、`acme.rs`/`tlsalpn.rs`/`proxy.rs` 各一处):要 `String` 的 `.into_owned()`;喂给 `BTreeMap<String, _>::get/remove` 的必须 `.as_ref()` —— 直接传 `&cow` 会把 `Q` 推成 `Cow<str>`,报 `String: Borrow<Cow<str>>` 不满足(`tlsalpn.rs` 那两处编译器抓的,`grep` 一遍调用点时漏了)。

数出来的收益,不是推断:`tmp/x_alloc.sh` 把两版编进同一个容器,各压 200 000 个静态 keepalive 请求(日志关),`MIMALLOC_SHOW_STATS=1` 退出时打统计。对照那版是把借用分支临时换成 `to_string()`(签名不变,调用点不动,唯一区别就是那一次复制)。

| 版 | 总分配次数 | 每请求 | 32 B 档 | ab RPS |
| --- | --- | --- | --- | --- |
| 借用 | 9 001 842 | 45.01 | 2.2 M / 67.1 MiB | 86 789 |
| 强制复制 | 9 201 942 | 46.01 | 2.4 M / 73.2 MiB | 87 380 |

差的正好 200 100 次 = 每请求一次,落点就是 32 B 那一档(`127.0.0.1` 的 `String`),200 000 请求少分配 6.1 MiB。吞吐两版在噪声里 —— 这一条买的是少一次 malloc,不是吞吐,别拿它当性能优化记账。

新增断言 `normalizing_a_host_borrows_when_there_is_nothing_to_do`:普通主机名回 `Cow::Borrowed`;大写、端口、根点、`[::1]:8443` 仍旧都归一对;`foo:bar` 那种冒号后面不是数字的不许砍(`foo:bar` 是个怪主机名,不是 host:port,砍成 `foo` 就把它路由给了没人取过的站点)。

`tmp/x_alloc.sh` 留在仓库里(`docs/06` 的覆盖表加了一行:要先手动给 `mimalloc` 开 `debug` feature,量完关回去)。

回归:`cargo fmt --check` 干净、`cargo clippy --all-targets` 0 lint、`cargo test` 201(200 + 1)、`m2 268`、`m3 273`,全 0 失败。

### 6.14 站点证书一次装完(P2 的 `CertStore` 那条,已执行)

`CertStore` 是握手随时读的表,`insert` 每来一张证就 clone 整张 `BTreeMap` 再 store 一次 —— 对「ACME 完成一单、装一张证」是对的形状。但 `install_site_certs` 拿它逐个名字装 `sites[].tls`:N 个名字就是 N 次全表 clone(O(N²) 次 Arc 增引用)与 N 次换表。更要紧的是**换 N 次表意味着握手可以落在两次插入中间**,看见一份装到一半的配置:某个站点的证还没轮到,它拿到的是「刚才表里有的东西」,而紧跟其后的收回可能已经把那样东西删了。

`retain_owned(keep)` 与那 N 次插入本来是一个动作(装上这一批、收回上一批),现在合成一个 `replace_owned(owner, entries)`:一次 clone、一次 store,被收回的名字照样返回给日志;`install_site_certs` 先把候选收进 `Vec` 再一次换表。`retain_owned` 没有别的调用方,删掉。

断言:`a_reload_replaces_only_what_the_configuration_owns` 改走 `replace_owned`,并加一条「这一批装上的名字(`fresh.test`)与收回的(`dropped.test`)在同一次换表里都成立」;`Origin::Acme` 与 `Origin::Listener` 那两条断言不动(收回只碰 `Config` 那一批是这条设计的关键)。

回归:`cargo fmt --check` 干净、`cargo clippy --all-targets` 0 lint、`cargo test` 201、`m2 268`、`acme 66`、`h2 20`、`ws 44`,全 0 失败。

### 6.15 静态 keepalive 那一格差在哪里(查完,代码不动)

6.11 表里 static keepalive 是 174 474 对 92 791(−47%),logged 那格 −57%,比别的格差得远。这一格从 6.2 起一路在追(66.9k → 97.8k),`docs/11` 的说法是「再往下的差距是 pingora 每请求建 session 与解析的用户态时间,不在 orbweb 这一层」—— 一直没数。这轮把它数出来。

`tmp/x_cost.sh`(入库):同一份基准 fixture、同样的 keepalive 负载(`ab -c 50`),但按**整次请求数**取数(4 × 50 000,不是 20 000 的一小段),报每请求 CPU(脚本自己起的那个进程树里所有线程的 utime+stime 差 ÷ 请求数)、占用核数、上下文切换次数。`CASE=ret|tiny` 从 fixture 里长出一个 `return:` 站点(4688 / 3 字节)把固定成本与响应体、文件切开;`XAA` 塞 20 个 32 字节的请求头就量出每个请求头的价钱;`STRACE=1` 数系统调用(要容器带 `--cap-add SYS_PTRACE`,挂不上时脚本自己会明说)。

| 配置(都是 `ab -c 50 -k`) | rps | CPU µs/请求 | 占用核 | 切换/请求 |
| --- | --- | --- | --- | --- |
| nginx 静态(2 worker) | 190 224 | 5.90 | 1.12 | 0.10 |
| orbweb 静态(threads 2) | 81 358 | 23.25 | 1.89 | 0.01 |
| orbweb 静态(threads 4) | 120 359 | 29.50 | 3.55 | 0.05 |
| orbweb `return:` 4688 B | 102 909 | 18.20 | 1.87 | 0.01 |
| orbweb `return:` 3 B | 115 523 | 16.15 | 1.87 | 0.01 |
| orbweb 静态 + 20 个请求头 | 68 205 | 28.10 | 1.92 | 0.01 |
| nginx 静态 + 20 个请求头 | 185 127 | 7.05 | 1.31 | 0.08 |

拆出来的钱(orbweb,threads 2):

- **固定 16.15 µs** —— 3 字节的 `return:` 站点:不碰磁盘、不分配 body、每请求只有 3 次系统调用。而 nginx 连文件带 `sendfile` 一共 5.90 µs。这 10 µs 就是 `docs/11` 那句话指的东西,现在它有数了:hyper 解析请求 + 建 `Request`/`HeaderMap`、路由、建 `ResponseHeader`、pingora 的 session 与两趟写、keepalive 循环。
- **响应体 +2.05 µs**(4688 B)—— 一次 4.7 KiB 分配 + 拷进用户态 + 第二次 `sendto`。nginx 的头走 `writev`、体走 `sendfile`,体不进用户态。
- **文件 +5.05 µs** —— `open` + `fstat` + `read` + `close`,都在 worker 上(6.2 那轮已经定过这个不该交给阻塞池)。nginx 也是每请求 open+stat,但没有「读进用户态」这一步。
- **每个请求头 243 ns**(nginx 58 ns)—— 20 个头 orbweb 多花 4.85 µs,nginx 多花 1.15 µs。`HeaderMap` 每个头一次哈希一次挂链,nginx 是在缓冲区里线性扫。

排除掉的解释,每条都是量出来的:

- **不是系统调用数量**:orbweb 静态 7.03 次/请求(`recvfrom`/`openat`/`statx`/`read`/`close`/`sendto`×2),nginx 6.1 次(`recvfrom`/`openat`/`newfstatat`×1.1,其中一次 `ENOENT`/`read`/`writev` 头/`sendfile` 体);而 `return:` 站点只有 3 次仍然是 16.15 µs。
- **不是异步唤醒抖动**:0.01–0.05 次上下文切换/请求,请求在处理它的那个线程里跑完,没有跨线程交接。
- **不是一把全局锁**:threads 2 → 4 时占用从 1.89 核升到 3.55 核、rps 从 81.4k 升到 120.4k(+48%),每个 worker 线程从 0.96 核降到 0.85 核 —— 活真的分开了,这一格是被每请求 CPU 顶住的。
- **不是分配**:45 次/请求 ≈ 1 µs(6.13 数过)。
- **不是客户端先撑不住**:nginx 那侧再加一个 ab 进程能抬到合计约 400k(两个 ab 各约 200k),orbweb 两个 ab 各 25 连接合计仍是 72k —— 加客户端不加量,顶住的是服务端 CPU。

口径的两条纠正:

1. `-n 20000 -c 50` 那一小段看不出线程扩展性(短窗口里 threads=4 与 2 几乎一样),按 4 × 50 000 连续跑才显出 +48%。
2. 同一台 VM 上持续压(2.5 秒)比一段一段压(0.2 秒)低约 15%(81.4k 对 6.11 表里的 92.8k)—— 6.11 那张表的绝对值是「一段一段」的口径,格与格之间可比,别拿它跟别的口径对撞。

明码标价的两笔(记 P2 候选,这轮不动):

- **响应合成一趟写**:省掉第二次 `sendto` 与一个包,约 2 µs/请求(静态那一格的 8%)。要改 pingora 的 h1 写路径(它把 header 与 body 分两次写),不在 orbweb 这一层。
- **小热文件的字节缓存**:省掉 `read` 与那次分配,约 3–4 µs/请求(静态那一格的 15%),nginx 的 `open_file_cache` 是同类。这条在 orbweb 手里,但要处理失效(mtime 与大小变化)和内存上限,而 `cache:` 那层已经证明「命中几乎不要钱」—— 等静态命中成了主流量再做。(做了,见 6.18:省下的比 3–4 µs 更多,因为连 `open` 与 `fstat` 也一起免了。)

验证:没有代码改动。`tmp/x_cost.sh` 的五个 CASE 各跑一遍全出数(上表就是那批输出),`STRACE=1` 在这台缺 `CAP_SYS_PTRACE` 的容器上走的是「挂不上就明说」那条分支;脚本与 `docs/06`、`docs/11` 的更正随这批入库。

### 6.16 下游 keepalive:先给连接封顶,顺手记下 nginx 与 pingora 的源码对照

问题是「nginx 与本项目在 keepalive 处理方式上的区别,从源码说」。读完 nginx 1.31.6 与 pingora 0.9.1 之后落了两件小事,其余记在这里。

**落地一:`server.keepalive_requests`,默认 1000**

pingora 那边的字段是 `HttpServerOptions.keepalive_request_limit`,它自己的文档写着 "Unlike nginx, the default behavior here is no limit"(`apps/mod.rs:77-85`),而 orbweb 从没设过 `HttpServerOptions` —— 一条下游连接只能等客户端关。而空闲连接不是免费的:它带着 `DEFAULT_L4_READ_BUFFER_SIZE` 64 KiB 读缓冲 + 1460 B 写缓冲(`protocols/l4/stream.rs:363,370`),复用循环把整个 `Stream` 连缓冲一起交给下一个请求(`services/listening.rs:190-199`),而 nginx 在 `ngx_http_set_keepalive` 里把读缓冲 `ngx_pfree` 掉了(`src/http/ngx_http_request.c:3468-3480`,注释写的就是空闲连接的内存足迹)。

接法:`src/main.rs` 里 `service.app_logic_mut()` 拿到 `HttpProxy`,写它那个公开字段 `server_options`(`http_proxy_service` 走 `HttpProxy::new`,里面是 `server_options: None`;新版的 `ProxyOptions` 在 0.9.1 还没有)。`HttpServerOptions` 是 `#[non_exhaustive]`,只能从 `default()` 填字段。

计数差一:pingora 数的是「还能复用几次」,减一发生在把连接交给下一个请求时(`HttpPersistentSettings::apply_to_session`,`apps/mod.rs:152-`),所以那边给 N 会服务 N+1 个请求。配置数的是「服务几个请求」,与 nginx 的 `keepalive_requests` 同义,代码里差一成 `N-1`。一条连接上连发数到 `Connection: close` 实测:配 2 → 恰好 2 个请求;配 1 → 恰好 1;不配 → 恰好 1000。`tmp/m2_check.sh` 加了一条钉住它(m2 的 fixture 里配 4,断言 `keep-alive,keep-alive,keep-alive,close 4 200` —— 第 4 个响应关连接,第 5 个换连接后照样 200)。这个键是 `--upgrade` 级(建服务时读一次),已进 `reload.rs` 的 server 指纹;那个元组撞到 `Debug` 的 12 元上限,把两个 keepalive 键并成了一个元素。

**落地二:基准里给 nginx 补上游复用**

`tmp/bench_linux.sh` 生成的配置之前是 `proxy_pass http://127.0.0.1:PORT`,没有 `upstream {}` 块。nginx 的上游连接缓存是 `ngx_http_upstream_keepalive_module` 的 `keepalive` 指令(`src/http/modules/…:93`),不写就每请求新建回源连接;pingora 默认按 `peer.reuse_hash()` 复用(`connectors/http/v1.rs:45-64`,池子大小就是 `upstream_keepalive_pool_size`)。所以 6.11 的 proxy 两格量的是「orbweb 复用回源」对「nginx 每请求重连」。补上 `upstream bench { server …; keepalive 64; keepalive_requests 1000; }` + `proxy_http_version 1.1` + 空 `Connection` 之后重跑(同一容器、同一 fixture、`ab -n 20000 -c 50`、三取中位):

| 格 | 连接 | nginx 之前 | nginx 补复用 | orbweb | orbweb 相对 |
| --- | --- | --- | --- | --- | --- |
| proxy | 新建 | 48 479 | 41 628 | 38 192 | −8%(之前 −20%) |
| proxy | keepalive | 52 122 | 140 821 | 48 808 | −65%(之前 −4%) |
| cache | 新建 | 2 832 | 3 060 | 38 710 | ×12.6 |
| cache | keepalive | 3 600 | 3 612 | 48 164 | ×13.3 |

静态与 logged 四格与 6.11 同向(nginx 169.1k / 197.7k,orbweb 95.7k / 85.4k;nginx 的 logged 格本来就自相矛盾,6.11 记过),改动只落在反代两格。cache 两格 nginx 还是 3k 那个量级(16 ms/请求),与上游复用无关 —— 它是磁盘上的缓存文件那一类,6.11 已经这么记。

要改口的话就一句:**反代 keepalive 那一格之前说「−4%,基本打平」不成立**。补上 nginx 本来就有的上游复用之后是 −65%,上游复用是 nginx 的 `keepalive` 指令给的,不能算我们少花的钱。新建连接那格反而从 −20% 收窄到 −8%(nginx 补复用之后自己慢了 14%:回源不再每请求新建,但下游仍是每请求一条)。`docs/11` 基准那行已按这个更正。

**keepalive 的 timeout 这一层我们动不了**

- pingora 在 `apps/mod.rs:346` 给每个 session 写 `set_keepalive(Some(60))`(注释 "default 60s"),但每个请求解析时 `respect_keepalive()`(`protocols/http/v1/server.rs:798`)对 HTTP/1.1 走 `set_keepalive(Some(0))` = `KeepaliveStatus::Infinite`,因为 `Keep-Alive: timeout=` 的解析还是 TODO:`get_keepalive_values()` 直接返回 `(None, None)`(`:762`)。`Infinite` 分支读下一个请求头时**不加任何定时器**(`:225`,旁边就是 pingora 自己的 `FIXME: this should only apply to reads between requests`)。
- `set_keepalive` 是私有函数(`:704`),公开的只有 `set_keepalive_reuses_remaining`;`HttpServerOptions` 里只有 h2 的 `h2_idle_timeout`。所以「空闲 75 秒自己断开并把缓冲交出去」在 orbweb 这层没有入口 —— 要往 pingora 提(加一个 h1 空闲超时,或者把 `Keep-Alive: timeout=` 解析补上)。
- 能做的替代按代价排:①请求数封顶(已做);②`ProxyHttp::persist_connection_context` / `on_connection_reuse` 里带一个连接年龄,超过窗口就在下一个请求上发 `Connection: close` —— 这是 nginx `keepalive_time` 的语义,nginx 判它本来就是请求粒度(`ngx_http_core_module.c:1391-1400`),但掐不掉一直闲着的连接;③`TcpSocketOptions` 的 OS keepalive 探针只能掐死半开的对端,掐不死活着但闲着的。
- nginx 那三个上限与收尾的默认值(`ngx_http_core_module.c:3980-3994`):`keepalive_timeout 75s`、`keepalive_requests 1000`、`keepalive_time 3600s`、`lingering_close on` / `lingering_time 30s` / `lingering_timeout 5s`;pingora 侧没有 lingering,`grep linger` 在 pingora-core 里是空的。

**其余四条对照(只记,不动代码)**

- **交接**:nginx `ngx_http_set_keepalive` 把请求对象当场 `ngx_http_free_request(r, 0)`,`c->data = hc` 只留一个连接结构,读 handler 换成 `ngx_http_keepalive_handler`(`ngx_http_request.c:3352`、`:3580`)—— 空闲期没有请求对象、没有任务、没有栈帧。pingora 是一条连接一个 tokio task(`services/listening.rs:232`),复用就是 `while let Some(event) = reuse_event`(`:190-199`)里每请求重建 `ServerSession`(`apps/mod.rs:341-366`),连接级状态走 `HttpPersistentSettings`。再往上一层:nginx 有 `c->idle = 1; ngx_reusable_connection(c, 1)`(`:3547`)把空闲连接让给别的 worker,pingora 在同一处留的是 `// TODO: … consider spawn() the next event on another thread`。
- **每请求的容器**:nginx 一个 `ngx_create_pool(request_pool_size = 4096)` + `ngx_pcalloc(ngx_http_request_t)` + 两个 `ngx_list_init`(headers 20 槽、trailers 4)+ `ctx`/`variables` 数组,全在同一池里,请求缓冲来自连接本身(`r->header_in = hc->busy ? … : c->buffer`,`:571-640`)。pingora 每请求建 `Request`/`HeaderMap`,而且每个头额外存一份原始大小写 `CaseHeaderName(Bytes::copy_from_slice(buf))`(`pingora-http/src/case_header_name.rs:34`,写进两张 map 在 `lib.rs:880-895`)—— 6.15 那「每个请求头 243 ns 对 nginx 58 ns」就是这里。
- **写侧**:nginx 头 + 体一条链交 `c->send_chain(c, r->out, limit)`(`ngx_http_write_filter_module.c:299`),Linux 上 `ngx_output_chain_to_iovec` 把内存部分拼成 iovec 一次 `writev`,头在文件前面就设 TCP_CORK 再 `sendfile` 送体(`ngx_linux_sendfile_chain.c:87-155`,注释明写 TCP_CORK 与 TCP_NODELAY 互斥);空闲交接时反过来 uncork 并 `ngx_tcp_nodelay`(`ngx_http_request.c:3532-3544`)。pingora 头一趟 `write_all`(`v1/server.rs:655`)、体一趟。两边都 `TCP_NODELAY`(`listeners/l4.rs:431-433` 对 nginx 的 `tcp_nodelay`),所以差别不是 Nagle,是少一次合并写。
- **回源侧**:见上面落地二。

口径提醒:读的是 nginx 1.31.6 的源码(host brew 那份),容器里实测跑的是 Debian 的 1.22.1。上面 `ngx_reusable_connection` 与 `keepalive_min_timeout` 是 1.25.5+ 才有;其余(空闲读缓冲释放、75s/1000/3600s 的默认、lingering、cork + sendfile、池分配)1.22 都有。

验证:`cargo test` 201 全绿、`cargo clippy --all-targets` 0 warning、`tmp/m2_check.sh` 269 全绿(含新增那条封顶断言);封顶值 2 / 1 / 不配三档各起一个进程实测一条连接服务 2 / 1 / 1000 个请求;`tmp/bench_linux.sh` 重跑一遍(上表),静态与 logged 四格与 6.11 同向。`docs/03` 补了键与那条 unknown-field 报错(它顺带把之前漏写的 `auto_tls` 也补齐了),`docs/11` 加了「下游空闲连接不超时」一行并更正了基准那行。

### 6.17 一条空闲连接的读缓冲:64 KiB → 16 KiB(已执行)

6.16 记下「一条下游连接活着就带着 64 KiB 读缓冲」,这一条是能动的:pingora 的 `ListenerConfig::l4_buffer(L4BufferSettings)` 与 `Service::add_listener` 都是公开的(`listeners/mod.rs:274`、`services/listening.rs:140`),orbweb 之前走 `add_tcp`/`add_tls_with_settings`,没经过它。新键 `listen[].connection_read_buffer`(字节数,`--upgrade` 级,已进 listener 的结构指纹),默认值 `DEFAULT_CONNECTION_READ_BUFFER = 16 KiB`。

量法(一次性脚本 `/work/measure_buf.sh`,不入库):两个进程各一张口 —— 释放下来的内存留在 mimalloc 的缓存里,同一个进程里量第二次读到的是高水位而不是分配。`threads: 2`、静态站、`/proc/<pid>/status` 的 VmRSS 差 ÷ 2000 条**只 connect 一个字节都不发**的连接(pingora 在 accept 之后的 `UninitializedStream::handshake` 里就调 `set_buffer`,所以一条字节都没到的连接也已经把缓冲拿走了 —— 这正是它和 nginx 的区别所在)。吞吐是同一份 fixture 上 `ab -n 20000 -c 50 -k` 两轮。

| 读缓冲 | KiB/条空闲连接 | 2000 条的增量 | `ab` 两轮 RPS |
| --- | --- | --- | --- |
| 64 KiB(pingora 默认,改前) | 91.3 | 182 MiB | 75 243 / 81 998 |
| **16 KiB(现在的默认)** | 43.2 | 86 MiB | 74 829 / 81 213 |
| 4 KiB | 29.9 | 58 MiB | 71 793 / 81 826 |

- **91.3 比 64 大**:一条连接不止读缓冲,还有 1460 B 写缓冲、`Stream` 本身、tokio 任务与 pingora 的连接簿记。所以这一格读的是「一条空闲连接总共值多少」,不是缓冲区本身的大小。
- **16 KiB 正好是一个 TLS 记录**(pingora 对自己默认的注释:SSL 层按 16 KiB 记录读,所以 L4 缓冲越大越省系统调用)—— 选它当默认,TLS 口不受这个选择影响,明文口每条空闲连接少要 48 KiB。nginx 那边的对照是 `client_header_buffer_size 1k` + `large_client_header_buffers 4×8k`,16 KiB 仍然宽。
- **4 KiB 再省 13 KiB/条,但没到白送的程度**:两轮里一轮 −4.6%、一轮持平。这台盒子单轮噪声有多大,看同一份 16k 配置另一次跑出的 58 228 / 63 354 就知道 —— 所以默认停在 16 KiB 这一档,更小的留给显式配置。
- **上传那一头也量了**:10 MiB 请求体、20 请求、4 并发、回源到 `tmp/echo.py`,三档在 160–323 rps 之间乱跳 —— Python 后端是瓶颈,这个样本量分不出差别。要说的是它**没有**证明「无代价」,只证明差别不在能看见的量级上。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 201、`tmp/m2_check.sh` 274(+5:小于 1 KiB 被拒并点名实际值、TLS 口写 8k 只 warn 且照样接受、1 KiB 读缓冲那张口上 6 KiB 的请求头答 200 且正文字节与文件一致)。改默认之后重跑内存量法:默认那一格 91.3 → **43.2 KiB/条**,与显式写 `16k` 的那一格一致 —— 默认值真的走到了那条代码路径。

### 6.18 小热文件的字节缓存:`server.file_cache`(已执行)

6.15 把静态那一格每请求 23.25 µs 拆开了:固定部分 16.15 µs、响应体 2.05 µs、**文件那一套 `open`/`fstat`/`read`/`close` 5.05 µs**。前两项在 pingora 手里,最后一项在 orbweb 手里 —— 这一条就是把它拿掉。

新键 `server.file_cache`(字节预算,`--upgrade` 级,和 `server.cache` 一起嵌在结构指纹的同一格里)。**不写就没有这张表**,静态路径每个请求照旧自己 `open` + `fstat` + `read`,于是文档里那句「校验符永远来自这一次请求」在默认配置下仍然成立。nginx 的同类 `open_file_cache` 也是不写指令就完全没有。

新模块 `src/filecache.rs`:进程一张表(`global`/`handle` 与 `cache.rs` 同形),键是文件路径的字节,值是 `{整份字节, 读出来时的 FileMeta, 什么时候读的}`,窗口 `staticfile::CACHE_TTL` 那 1 秒,条目上限 4096,装不进预算先扔过期的、还是装不下就整表重开 —— 三条淘汰规则与 `staticfile::TtlTable` 一字不差,免得同一个进程里两套缓存讲两种脾气。命中只克隆一个 `Bytes`(引用计数),不拷字节。

静态路径的接法(`proxy::serve_file`):先问表,再问磁盘。

- 问的是**这次真正要发的那个文件** —— 旁边有 `.gz` 就问 `.gz`,所以压缩过的那一份也进表,`Content-Encoding` 与字节仍然说的是同一件事。`.gz` 的 `lstat` 保留(它证明那是普通文件而不是软链接),省的是后面的 `open`+`fstat`+`read`。
- 只把**一次就读完的整份文件**放进表(`Opened.head` 覆盖整个文件才算),所以比一个读块大的文件永不进表,读到一半短了的也不进 —— 没有「半个文件」这种状态。
- `Opened.file` 因此变成 `Option`:缓存里那份没有描述符,整份都在手里的请求本来也就不去碰它(单区间、多区间都是从同一份字节里切)。两个用到描述符的地方改成需要时才拿,拿不到就是缓存自己报错了大小,`expect` 说清这条不变式。

代价说清楚:窗口之内被**就地改写**的文件,发出去的字节是旧的,`ETag`/`Last-Modified` 也是旧的 —— 两者一起旧,不会出现「新校验符配旧字节」这种更糟的组合。软链接换向(`current -> release-2`)本来就由路径解析那张 1 秒表管,这一条没有让它更旧。

量法(一次性脚本 `/work/measure_fcache.sh`,不入库):同一份 fixture(`bench_linux.sh` 那 4688 字节的 `bench.html`)、单站单进程、`threads: 2`,两个进程各一张口,`ab -n 20000 -c 50 -k`。**主指标是每请求 CPU**(`/proc/<pid>/stat` 的 utime+stime 差 ÷ 请求数,字段编号先用一个 1 秒忙循环对过:100 Hz 下读到 101 ticks)—— 这台盒子单轮吞吐能有 ±20% 的噪声(6.17 记过),CPU 不受别人抢 CPU 的影响。两轮换先后顺序。

| | 关闭 | 开启 |
| --- | --- | --- |
| 每请求 CPU(第一轮 / 第二轮) | 20.50 / 18.00 µs | **15.00 / 14.50 µs** |
| `ab` 吞吐(同两轮) | 100 299 / 106 175 rps | **136 683 / 136 231 rps** |

- 省下的 3.5–5.5 µs 与 6.15 标价的那 5.05 µs 同量级;CPU 少 25% 吞吐就多 25–30%,两条互相咬得上(1/18.0 → 1/14.0 = +29%),所以这不是「两次碰巧都好看」。
- 这一格的口径与 docs/11 那张 nginx 对跑表**不同**(那里四格共用一个进程、还有 nginx 与 ab 抢 CPU),100k 与 97.8k 只是接近,不是同一个数,别对撞。
- 与 `cache:` 那层不冲突也不重复:`cache:` 存的是**响应**(要站点开 `locations[].cache`,过一遍缓存键、校验、`X-Cache`),这张存的是**文件字节**,静态站点不开任何缓存也能用。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 208(+7:命中交出字节与元信息、窗口过去就是 miss、预算先淘汰过期的、全新鲜时整表重开、比预算大的不收、重写同一条不重复记账、非 UTF-8 文件名也是键)、`tmp/m2_check.sh` 286(+12:另起一个开了缓存的进程,断言第一份字节来自磁盘、窗口之内改写的字节还没进来、`ETag` 说的是发出去那份(答 304)、单区间与多区间都从缓存的字节里切、旁边有 `.gz` 时进表的是 gzip 那一份(两次都发 `Content-Encoding: gzip`,解开都是那个文件,`Vary` 也还在)、1.2 秒之后就是磁盘上那份、比整张表还大的文件照样流式发完)、`tmp/m3_check.sh` 274(+1:`server.file_cache` 是结构变化,`PUT /config` 回 409)。

### 6.19 拆 `cmd_run`:386 行的组合根收成五段(已执行)

`cmd_run` 是那种「读一遍装不下」的函数:pid 文件、fd 交接、响应缓存与字节缓存的预算、证书仓库、ACME、每个 listener 的服务、五个后台服务,全在一条直线上的 386 行里,而它的注释里散落着五条各自解释「为什么这一步必须在这里」。行为一个字没动,只是把它切成能单独读的块:

- `warn_daemon_only` —— 那两条「这个键只在 `daemon: true` 下生效」的警告。
- `plan_launch` → `Launch { opt, conf, previous, upgrade_sock }` —— pid 文件与 upgrade socket 的默认值、`ServerConf`、`upgrade_source` 与那条「没有可接管对象,直接新绑」的警告、`Opt`、`preflight`、写 pid 文件。整段仍在 `Server::new` 之前,因为 pingora 可能紧接着就 daemonize,`orbweb reload` 得先找得到人。
- `Shared` + `Shared::build` —— 进程级的东西(pools、limits、日志句柄、响应缓存、字节缓存、证书仓库、HTTP-01 与 ALPN 的应答表、ACME)一次性分配的那一段。原来散在四五条注释里的同一句话 ——「它随进程分配,所以这个键是 `--upgrade` 而不是热加载」—— 收成结构体上的一段。
- `build_listeners` —— 每个 listener 一段:站点表、`Orbweb`、`HttpServerOptions` 的请求数上限、`ListenerConfig` 的读缓冲与 TLS、缺证警告、`listen N: … site(s) on …` 日志;交出 reload 时要换的那些表。「哪些名字正在签发」的集合本来也只服务这里,跟着搬了进来。
- `log_sni` + `add_background_services` —— reload / config watch / acme / admin / maintenance 五个后台服务。

`cmd_run` 剩 **72 行**,读下来就是「加载 → 拒绝不能工作的 → 起 pingora → 建共享件 → 每 listener 一个服务 → 后台服务 → `run_forever`」。唯一的写法变化是 `match { Ok(_) => …, Err(e) => return fail(e) }` 换成 `?`(错误集合原样上交,`fail` 仍在 `cmd_run` 里);日志句子、错误句子、启动顺序、`--test`/`--upgrade` 的分支全在原处。

验证:这是纯可读性改动,所以查的是「启动路径的每一条端到端都还是原样」—— `cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 208,加全套:`m2 286`、`m3 274`、`cache 145`、`metrics 55`、`logs 36`、`h2 20`、`watch 25`、`ws 44`、`acme 66`、`dns01 32`,全绿。

### 6.20 静态替身认 `.br` 与 `.zst`(已执行)

`staticfile::gz_sidecar` 只会往路径后面拼 `.gz`,`serve_file` 也只在算出来这一档是 gzip 时才去要它,`Content-Encoding` 那句更是硬写的 `"gzip"` —— 于是三种编码都开的 location 上,brotli 客户端永远拿当场压的那份,运维在构建产物里放好的 `.br` 白放。

改法:替身名跟着编码走 —— `staticfile::sidecar(path, coding)`,gzip→`.gz`、br→`.br`、zstd→`.zst`,`dcb`/`dcz` 没有替身约定(orbweb 对它们也没有编码器)就不给名字,答案就是配置文件点名的那个文件。要哪一个由 `coding_for` 算出的那一档决定;`precompressed` 从 `bool` 换成 `Option<&'static str>`,`Content-Encoding` 写它而不是写死的 `gzip`。普通文件/非软链接那道判定、多段区间整个发出去、`Vary`、校验符与 `Range` 按替身自己算,全部照旧。`server.file_cache` 的键是真正发出去的那个路径,三种替身各自占一行,不用动。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 209(新增替身命名:三种编码各自的名字,`dcb`/`identity` 不给名字)。端到端 `m2 296`(新增 7 项)、`m3 274`、`cache 145` 全绿。新增那 7 项的判据是**字节相同**而不是「压过了」—— 当场压也是压过了:替身里装的是**另一个文件**的编码流(`.br` 装 `sidecar-br-src.txt` 的 brotli 流),所以发出来的 body 与替身文件 md5 相同才说明真用了它;编码流由 orbweb 自己压出来,机器上不用装 brotli/zstd 命令行。另外断言 `Content-Length` 是替身的大小、不带 `Accept-Encoding` 的客户端仍拿明文、旁边没有 `.gz` 时 gzip 客户端压的还是明文(gunzip 解回原文对得上)。

### 6.21 一条连接能活多久:`server.keepalive_time`(已执行)

6.16 记下 nginx 的三个客户端连接上限(`keepalive_timeout 75s`、`keepalive_requests 1000`、`keepalive_time 3600s`),当时做了第二个。这一条做第三个:连接总寿命,默认同样是 1h。

先把三件事查清楚(`pingora-core-0.9.1`、`pingora-proxy-0.9.1`):

- **连接年龄是免费的。** L4 digest 的 `established_ts` 在 `Stream::from(TcpStream)`(accept 那一刻)写下(`l4/stream.rs:644-655`),h1 复用是把同一个 `Stream` 交给下一个 session、digest 从同一对象重建(`protocols/http/v1/server.rs:1450-1470` → `apps/mod.rs:347-351`),所以年龄不会在复用时被重置;h2 更直接,一条连接一个 `Arc<Digest>`(`apps/mod.rs:296-302`)。代价:它是 `SystemTime`(NTP 会挪),而 `TimingDigest::default()` 是 `UNIX_EPOCH` —— 缺了它 `elapsed()` 给出 56 年,必须挡(一年以外当作未知)。取法:`session.as_downstream().digest()?.timing_digest.iter().find_map(...)?.established_ts.elapsed()`,`[0]` 恒为 L4(`digest.rs:235-236` 规定层序从下往上)。
- **不用自己记账。** 0.9.1 有每连接的用户数据槽(`persist_connection_context` / `on_connection_reuse`,`proxy_trait.rs:522-544`,仅 h1,h2 是空操作),但按年龄判定不需要状态,两个回调都没实现。原先设想的「按 `SocketAddr` 记账 + 找连接关闭回调清理」整条不做:ProxyHttp 层没有连接关闭回调(`on_connection_close` 之类在 0.9.1 里不存在,`HttpServerOptions` 里也没有任何寿命字段),真要做得手包一层 `ServerApp` 包住 `HttpProxy`。顺带记两个坑:`SocketDigest::socket_cookie()` 在非 Linux 返回 `Ok(0)`(开发机是 darwin,不能当表键),`peer_addr()` 会被 NAT 与端口回收撞。
- **回 `Connection: close` 只有一个手段:** `session.set_keepalive(None)`(`protocols/http/server.rs:313-322`,枚举层是 pub,经 proxy `Session` 的 `DerefMut` 可达 —— 6.16 记的「`set_keepalive` 是私有函数」只对 `HttpSession::set_keepalive` 成立)。那句头是 pingora 写响应头时按 `will_keepalive()` 自己 `insert_header` 的(`v1/server.rs:846-859`),而 `insert_header` 替换同名全部值(`pingora-http-0.9.1/src/lib.rs:215-231`)→ **必须在响应头写出之前设**,`logging` 里设只能阻止复用、头里仍写 `keep-alive`。`respect_keepalive()` 在所有 ProxyHttp 回调之前就跑完(`v1/server.rs:423` ← `read_request`),所以回调里设的 `None` 不会被翻回去。据此清掉一处无效写法:`respond_text` 里手工 `append_header(CONNECTION, "close")` 会被改成 `keep-alive`,而它本来也不打算关连接(那是 ACME 验证的答复,CA 会复用连接),删掉并写明理由。h2 侧 `set_keepalive` 是空操作、没有 GOAWAY 入口 → 这个键只管 h1,与 `keepalive_requests` 同一条边界。

落地:`server.keepalive_time`(humantime,默认 `1h`,`0` = 不限)→ `Orbweb` 一个 `Duration` 字段(与服务一起建立,所以进 `structural_parts`,嵌在 `upstream_keepalive_pool_size`/`keepalive_requests` 那一格里 —— 元组已到 12 元素上限)→ `early_request_filter` 里 `!is_zero() && connection_age(session) >= 限值` 就 `set_keepalive(None)`。语义与 nginx 一致:跨过那条线的请求正常答完,然后连接收尾;判的是年龄不是空闲。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 209。端到端 `m2 296`(新增 3 项:同一条连接两个请求都在 1 秒之内 → `keep-alive keep-alive open`;跨过配成 `1s` 的那条线 → `keep-alive close closed`;配成 `0s` 的连接跨过多长时间都还复用)—— 两个进程各配一个值,`tmp/kat.yaml` / `tmp/kat0.yaml`,18102/18103,跑完即杀。`m3 274`、`cache 145`、`acme 66`(`respond_text` 那处删改影响的就是 ACME 那条答复)全绿。`server: unknown field` 那句实测文案多了 `keepalive_time`,docs/03 的引文跟着改了(顺带补上 6.18 漏掉的 `file_cache`)。

### 6.22 配置 watcher 被文件系统叫醒(已执行)

`server.watch_config` 一直是纯轮询:周期是正确性来源(`config_changed` 对「当前配置来自哪些文件」取 size+mtime 指纹,一次 `stat` 不会漏编辑),但周期同时就是延迟 —— 配 `30s` 就是手工存一次文件平均等十五秒。这一条把延迟拿掉,周期原样留着兜底:Linux 上用 `inotify` 盯住那些文件所在的**目录**,事件一到立刻做同一次比对。

- **不加 `notify` 依赖。** 两个 mask、一次注册、一次 drain 就是全部的活,fd 反正要自己管;`src/fswatch.rs` 一个模块 250 行含测试,里面没有一层是转调别人。
- **盯目录不盯文件。** 编辑器「写临时文件 + rename 覆盖」会把 inode 从文件级 watch 底下换走,目录级 watch 看得见那次 rename。父目录去重(入口文件与它 include 的 fragment 常在同一目录),`orbweb.yaml` 这种相对路径的父目录是空串,归一成 `.`(单测 `a_directory_is_watched_once_however_many_files_live_in_it` 钉的就是这两点)。
- **kqueue 试过,删了。** 开发机是 darwin,本来想两边都给。`EVFILT_VNODE` 那套注册本身没问题(`kqueue()`/`open(O_DIRECTORY)`/`kevent()` 三步在探针程序里都返回成功),栽在下一步:tokio 在 BSD/macOS 上的驱动**本身就是 kqueue**,把 kqueue 描述符再注册进去 `AsyncFd::register` 返回 `EINVAL`(实测,不是推断)。接过去要再加一根管道与一个 parked 的阻塞线程,换来的只是开发机的延迟 —— 不值,代码里删干净并把原因写在模块头,`watch_check.sh` 的 macOS 分支反过来断言「两秒之内还没应用,而且日志不声称自己在盯目录」。
- **`AsyncFd::new` 在 tokio 1.55 已弃用**(缺 I/O safety),用 `AsyncFd::register`,SAFETY 注释说清描述符由谁持有。它要求 runtime 有 IO 驱动:pingora 每个 service runtime 都是 `enable_all()`(`pingora-runtime-0.9.1/src/lib.rs:468-470`),单测里也都在 `block_on` 内部构造。
- **踩到的真 bug:watch 永远装不上。** 第一版在 `start()` 里建一次事件源,而 `Applier::files()` 在第一次应用之前是**空的**(列表由 `apply()` 记账),于是 `directories()` 为空、`Backend::new` 返回 `None`、这个进程一辈子只轮询 —— 单元测试全绿(它自己传文件路径),容器里的 `watch_check.sh` 当场红了。改成每次醒来比一次目录集合、和已装的不一样就重装:第一次轮询记账完就装上,fragment 带来新目录也装上,内核把 watch 掉了(`changed()` 直接返回而不是睡着)也重装。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 212(macOS)/ 213(容器 `orbweb-linux`,含 `a_write_in_a_watched_directory_wakes_the_waiter`:注册之后写一下,`changed()` 在 10 秒内返回)。`tmp/watch_check.sh` 27 项,**两个平台各 27 项**:新起一个 `watch_config: 20s` 的进程(18097,与主实例共用同一份 fragment),从写下 fragment 到那个进程开始服务新内容,Linux 断言小于 5 秒并断言日志出现 `watching 2 configuration directories for changes`,macOS 断言等满了周期(`slow`)且日志里没有那句话。顺带把 `watch_check.sh` 的 `BIN` 改成可外部指定、`tmp/watch.yaml` 的 `error_log` 改成相对路径,这样同一份脚本能在容器里跑。


### 6.23 三格补完:location 级 `redirect_https`、`fallback` 一条链、purge 整个缓存(已执行)

三件都是「功能在,只差一格」的那种,各自一句话说清缺的那格:

- **`redirect_https` 只有整站那一格。** 站点级那格跑在 location 匹配之前,所以「只跳一部分路径」必须拆站点。现在 location 上有同名的一格:只管**落进这条 location** 的明文请求,跑在**这条 location 的网关**之前(与站点级同一条理由:明文连接没有先认证一次的道理)。两条判定顺序:站点级先跑(两边都写就是站点说了算);同一条 location 上写了带 `status` 的 `rewrite`,那条更具体,以它为准 —— 这条优先级不是自然规律,是选的决定,`m2` 里 `/both` 那条钉着它(明文拿到 `302 /plain`,不是 `301 https://`)。`check` 的 warn 跟着搬:站点没挂明文 listener 时点名到 location(`site `app` location #0: ... every listener the site names terminates TLS ...`)。
- **`fallback` 只有 SPA 那一格。** nginx 的 `try_files` 是候选列表,orbweb 只有一个文件。现在 `fallback` 收字符串**或**列表(untagged enum,老写法逐字不变),按写下的顺序试,第一个存在的文件答复,一个都不在才是原来的 404;`StaticSite::fallback` 从 `Option<PathBuf>` 变成 `Vec<PathBuf>`,`fallback_decision` 从「试一次」变成「走一遍这条链」,仍然不递归。校验逐环查形状(老句子原样,`got` 里是那一环);空列表是新 error;「入口文件不在」那条 warn 改成**只有每一环都不在**才说(链里缺几环是常态,缺的那环就是让下一环接的理由),单文件的老句子逐字留着,全缺时换成 `no `fallback` file exists, every miss here will still 404: <逗号分隔的路径>`。
- **purge 只能按 URL/前缀/站点。** 发完新版本想全清,得先 `GET /status` 数这台进程服务哪些名字。`POST /cache/purge` 现在认第四个目标 `{"all":true}`(匹配器就是 `|_| true`),`all: false` 不算目标、与什么都不给一样被拒;那句「四个目标互斥」的文案跟着长了(实测原文已进 docs/07)。页面那侧的清理卡片加了第三段「整个缓存」,选中时输入框禁用。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 212(新增 `fallback_chain_hands_over_to_the_next_candidate`:两环都在时第一环赢、第一环不在时第二环接住、全不在与「那一环是目录」都还是 404)。端到端 `m2 309`(新增 13 项:链的运行时两格 + `check` 的三种新句子与「有一环在就不吵」+ location 级跳转 6 项)、`cache 150`(新增 5 项:`all` 清掉多站点的存量、`entries_left` 归零、`all: false` 被拒、新文案在列)全绿。`m2` 的 TLS 断言要 `part.test` 在测试证的 SAN 里 —— 不在就握手直接失败(orbweb 按名字给证,没这个名字就没答案),SAN 生成条件与 `-addext` 都加了它。UI 侧 `pnpm test` 117、`tsc -b` 与 `oxlint` 干净。


### 6.24 响应缓存的磁盘后端(已执行)

body 一直跟着进程走:重启即空,`stale-while-revalidate` 与 `stale-if-error` 两个窗口在刚重启完的那段时间都帮不上忙(docs/02 里那条就是这个意思)。这一格把 body 挪到文件里,新键 `server.cache.dir`。

- **索引留在内存,只有 body 落盘。** 命中判定是每个请求都要问一次的事,索引放盘就是每个可能命中的请求先付一次 `open`;索引常驻的量是每条几 KB(序列化后的 meta 加未哈希的 URL 文本,`purge` 要按它找),一万条几 MB,比它省下的系统调用便宜。于是 `max_bytes` 在配了 `dir` 之后是**磁盘**预算(算的是文件大小),那份索引另计 —— 这句写进 docs/03,不然运维会以为它管的是内存。
- **一个 `Store` trait,两个后端。** `Store: Storage + Send + Sync` 只加 orbweb 自己问的四个问题(`bytes_held`/`budget`/`entry_count`/`purge_matching`),`handle()` 改交 `&'static dyn Store`,`admin.rs`、`metrics.rs`、`reload.rs` 一行没动(只有 `purge` 的匹配闭包要标 `+ Sync`、改传引用)。`proxy.rs` 把 `store as &(dyn Storage + Sync)` 交给 `HttpCache::enable`(trait upcasting;`Box<dyn Store>` 要 `Store: Send`,否则 `static OnceLock` 不 `Sync`)。`MemoryCache` 为磁盘后端让出三个内部件:`put_with`(多算一笔 `extra`,淘汰时把被踢的键回调出去)、`purge_matching_with`(同一份回调)、`peek`。预算、LRU 索引、插入前淘汰、`replace_meta` 全是原来那一份 —— 磁盘后端只是把「body 在 `Bytes` 里」换成「body 在键算得出的那个文件里」。
- **文件里放什么。** `magic | u32×4(四个长度)| url | user_tag | meta 两半 | body`;文件名 `{dir}/{hex[0..2]}/{hex(primary_bin)}-{fnv(user_tag)}`,分 256 片,路径由键算出来,索引里不存路径。写入是「临时文件写完再 `rename`」,读者要么看到完整 body 要么什么都看不到;不 fsync(这是缓存不是数据库,掉电可能丢最后写入的几条)。
- **两个坑,都是键的组成没算全那一类。** ① `CacheKey::combined()` 不含 `user_tag`,文件名要是只按它算,同一 URL 的 gzip/br 变体会互相覆盖 —— 文件名带上 tag 的哈希,单测 `user_tag_variants_keep_their_own_bodies` 钉住。② `replace_meta` 原来按零件重算条目价格(`meta + body + primary`),内存后端与旧值相等,磁盘后端会把 `extra`(帧 + 落在盘上的 body)整个忘掉,于是每次回源校验之后索引都比实际小一截、淘汰推迟到多存了一条才开始 —— 改成「旧价格换掉旧 meta、加上新 meta」,两个后端一起对。
- **重建只读帧。** 第一版 `read_frame` 用 `fs::read` 读整个文件再解析,于是重启代价是「所有 body 的字节数」:2000 个对象、381 MiB 的目录要把 381 MiB 读一遍才建起索引。改成读 20 字节的帧头 + 按四个长度读那四段,body 长度 = 文件大小 - 帧 - 四段(release、页缓存热的实测:逐个读整个文件 58.9 ms → 只读帧 35.9 ms,完整 `open` 37.4 ms;冷缓存才是值钱的地方,读 3 MiB 而不是 381 MiB)。
- **重启读回时信谁。** 帧里四个长度是自述,文件长度是事实,存储的 `Content-Length` 是承诺:三者对不上就当场删掉并计入启动日志的 `N unreadable files dropped`(截断的文件解析得了、发出去却是半截 body,必须靠承诺那一栏才看得出来)。gzip 变体是 chunked、没有 `Content-Length`,那就信文件长度 —— 端到端专门有一格钉它:重启之后 gzip 变体还是 `HIT`、还是 `gzip`。文件被运维手工删掉(索引还留着)算 miss 并忘掉条目,不是把请求弄失败。
- **`dir` 是 `--upgrade` 设置**:已经打开的存储不能在活进程里从内存搬到目录,`structural_parts` 里 `&s.cache` 整块比的是 `Debug`,`dir` 自动进指纹(cache_check 有一格改 `dir` 看它被点名)。`check` 只看两件事:路径存在但不是目录 → error;目录只读、或 `max_bytes: 0` 配了 `dir` → warning(三句都是实测原文,进 docs/03)。

验证:`cargo fmt --check` 干净、`clippy --all-targets -- -D warnings` 0 lint、`cargo test` 224(新增 12 项磁盘单测:往返、重启读回、变体互不覆盖、超限不留文件、淘汰删文件、回源校验改写帧且新 freshness 读得到、`seek` 落在 body 上、截断文件被丢、文件被手删变 miss、pingora 那条 `purge` 也删文件、帧自述、键到路径的映射)。端到端 `tmp/cache_check.sh` 170 项(新增 20 项:另起一个用 `dir` 的进程,断言 body 落成文件、临时文件不留、重启后 `HIT` 且没回源、启动日志说读回 2 条、没有一条被判为读不懂、gzip 变体重启后还是 gzip、purge 删文件、`dir` 指向文件被拒、`dir` 只读与 `max_bytes: 0` 各出一条 warning、改 `dir` 被 reload 点名)。Linux 侧:容器里 `cargo test --release` 225 项、`BIN=/target-linux/release/orbweb bash tmp/cache_check.sh` 170 项全绿(overlayfs 上的 rename 与 `Content-Length` 校验都和 APFS 一样)—— 顺带把 `tmp/{cache,h2,logs,m2,m3,metrics,ws}_check.sh` 的 `BIN=` 改成可覆盖(原先只有 `watch`/`upgrade` 认,容器里跑就是拿旧二进制在跑),并把 `sed -i ''`(BSD 写法,GNU sed 会把脚本当成空字符串)换成过临时文件的写法,不然这两格的断言在 Linux 上是假的。docs/02、docs/03、docs/04、docs/05、docs/06、docs/11 同步。

同一轮回归(macOS):`m2 309`、`m3 274`、`cache 170`、`metrics 55`、`logs 36`、`ws 44`、`h2 20`、`watch 27`、`acme 66`(flock)、`dns01 32`,全绿。

### 6.25 部署到部署机:攒着的 25 个提交上真机 + 开 `server.file_cache`(已执行)

12:52-13:00,`8088d10`(线上是 `adb1f6f`,中间 25 个提交:`file_cache`、`cache.dir` 磁盘后端、`keepalive_time`、inotify watcher、`.br`/`.zst` 替身、`fallback` 链、location 级 `redirect_https`、purge 整缓存、B1-B4 那批每请求开销、flake 那三条)。流程照 docs/05:`rsync` 源码(排除 `target`/`node_modules`/`tmp`/`.git`,带上 `web/dist`,先 `cd web && pnpm build` —— `web/dist` 比 `web/src` 旧,直接拷会发旧 bundle)→ 部署机 上 `cargo build --release --locked` **3m51s** → **新二进制先对线上配置跑 `check`**:`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid` → `install -m 0755` + `mv -f` → docs/05:230-242 的两段交接。产物 sha256 前缀 `705f964807709050`,26 263 736 字节。

**这次同时改了配置**:`server.file_cache: 8m`(静态路径的小热文件字节缓存,6.18)。它是结构性键(`reload.rs:97` 把它和 `server.cache` 放同一格),所以必须跟 `--upgrade` 同一次动 —— 正好在交接之前把它写进 `/etc/orbweb/orbweb.yaml`,新进程一起来就带着它。**回滚是二进制与配置一起回**:线上那个旧二进制不认这个键,拿改过的配置跑它是

```text
orbweb: /etc/orbweb/orbweb.yaml: server: unknown field `file_cache`, expected one of `threads`, …, `auto_tls` at line 23 column 3
```

两份备份:`/usr/local/bin/orbweb.prev-20261226`、`/root/orbweb.yaml.bak-20261226`。

交接实测(整段期间每 200ms 打一对请求:`http://127.0.0.1/` 带 `Host: www.backrun.cn`,加 `https://www.backrun.cn/` 用 `--resolve` 钉本机):

| 读数 | 结果 |
| --- | --- |
| 交接期间的请求 | **468 次,0 次不寻常**(2xx/3xx/4xx 都算寻常,`000` 连不上算不寻常);日志在部署机 `/tmp/deploy-probe.log` |
| 交接时间线 | 12:56:16 接棒进程起来、`SIGQUIT sent to pid 3108296` → 12:56:17 新配置生效、两个 listener 起来 → 12:56:36 旧进程 `SIGQUIT received, sending socks` / `listener sockets sent` → 12:56:41 旧进程 `Shutting down 0.0.0.0:443`/`:80`,同一秒新进程 `admin api on http://127.0.0.1:8088`。两个进程同时持有监听口 25 秒 |
| `bind_waiting` | 第三次在真机出现,等的是还没排空的旧进程,4 秒后拿到端口 —— 与 6.8 同一条,不是失败 |
| 归位核对 | `MainPID` = pid 文件 = **3143789**;80/443/8088 同一个 pid;`pgrep -a orbweb` 只剩这一个;drop-in 已删,unit 的 `ExecStart` 回原样 |

交接之后:`/status` `version 1`、`cache {budget: 67108864, entries: 0}`;`/certs` 六张(`sni_unmatched 0`),`days_left` 32~88;`/sites` 8 个全启用;`/logs` 的行还是那套字段(`listener=… site=…` 在);公网六个域名全 200 / `http/2` / `content-encoding: gzip`,backrun 两张 `server: orbweb`,rust-doc.com 那四个 `server: cloudflare`(Cloudflare 在前面,与 6.3/6.8 一致);新进程日志里只剩两条已知 warn:`no certificate for rust-doc.com`(apex 没 A 记录的真话)与上面那句 `bind_waiting`。

`tmp/upgrade_check.sh` 拿部署产物在部署机 上重跑:**23 项全绿**。中间我又踩了一遍 6.8 记过的那个坑:只拷脚本没拷 `tmp/echo.py`,十个走反代的断言全红在 `502`(`13 checks passed, 10 failed`),拷上就绿 —— 检查产物留在 `/root/orbweb-check/`。

读数(口径写明,不与 6.8 的 59.7 MiB 对撞,那个是另一个 uptime):新进程 uptime 6 分钟时 `ps` 的 RSS **46.2 MiB / 18 线程**,同一刻 `systemctl show -p MemoryCurrent` = **33.8 MiB**。前者算共享的 text 页,后者是 cgroup 记的账,两个口径各是各的数。

四个记下的事:

- **`file_cache` 的观测面只有一行,而且只在 reload 时打**:启动没有它的日志行,`/metrics` 里也没有它的那一对(只有响应缓存的 `orbweb_cache_budget_bytes` / `orbweb_cache_bytes_held` / `orbweb_cache_responses_total`)。但 `orbweb reload` 会把两张表都报出来 —— `cache: 0 of 67108864 bytes held` 与 `file cache: 196607 of 8388608 bytes held`,后者就是这张表实际记了多少字节,所以**命中是看得见的,只是要敲一次 reload**。13:23 在部署机 上先打六个静态请求再敲 reload,拿到 `file cache: 196607 of 8388608 bytes held`(192 KiB / 8 MiB)—— 这张表在线上确实装着东西;同一行的 `cache: 0 of 67108864` 也印证了下面那条「响应缓存空转」。要随时看得见,还是得照 `server.cache` 那一对加 gauge。
- **响应缓存在部署机 上是空转**:`server.cache.max_bytes: 64m` 配着,但 `conf.d/*.yaml` 里没有一个 location 写 `cache:` —— `entries: 0` 不是刚重启才空,是本来就没有东西进得去。开哪个 location 是行为变化(内容新旧由缓存说话),没点头不动。
- **约 12-28 有一次真续期**:`book.rust-doc.com` 剩 32 天,窗口是到期前 30 天(`auto_tls: renewing 30d before expiry`)。这是新二进制上第一次真的自动续期,过两天看一眼 `/certs` 的 `days_left` 有没有回到 90 附近。待观察那条(自签证 2027-02-22 进窗口)不变。
- **一条与本次部署无关的既有错误**:13:00:54 `ERROR pingora_proxy] Fail to filter request: WriteError context: while writing h2 response to downstream cause: user error: unexpected frame type, status: 500, GET /images/favicon.ico, Host: book.rust-doc.com`。14 天内共 4 条(12-24、12-25 各一条,都在旧二进制上;12-26 两条一前一后),不是这 25 个提交带来的。分类是对的:指标里进的是 `status_class="err"`(1),不是 5xx —— 下游写失败就是没送出去;而它连访问日志那一行都没有(`Fail to filter request` 说的就是记那行日志的 filter 自己失败了)。像 Cloudflare 到源站那条 h2 流在响应写到一半时被 RST。

部署机上的完整记录:`/root/orbweb-xg-issues.md`。

### 6.26 后台权限收成「只有一个账号 orbweb + 一个密码」(已执行)

三个口径先拍板:`when=replace`(彻底取代 `token`/`tokens`/`role`,不留兼容路径)、`form=password-only`(登录只有一个密码框,账号写死)、`persist=reuse`(配置目录里已有文件就复用,`--upgrade` 不掉登录;删文件再重启才是换密码)。追加需求一句:**「没有权限时无法浏览其它页面」**。

动机是那一套三样东西回答的是「谁在调 API」,可实际部署里只有一个操作者:页面要人手填 token、要区分只读/可写,审计里 `tokens#2` 没人看得懂,而 `no \`token\`` 那个匿名模式在真机上等于把改配置的口子敞开。

**删掉的**:`server.admin.token`、`server.admin.tokens[]`、`AdminToken`/`AdminRole`、`anonymous` 模式(那句 warn 一起走)、前端 sessionStorage 手填凭据那条路、`canWrite`/`writable` 的只读分支、`/whoami` 的 `role` 字段、`viewer` 写请求那档 `403`。**新增的**:`src/account.rs`(386 行,含 6 个单测)。连带后果,已接受:任何配了 `server.admin` 的进程都有密码;`/login` 无密码可对时从 `409` 变 `503`(只有随机数取不到才走到)。

`src/account.rs` 的取舍:24 字符、32 字母表(去掉 `0`/`o`/`1`/`l`/`i` 这些抄错的形状,念出来能敲对),120 bit,`openssl::rand::rand_bytes` 取低 5 位(32 整除 256,无偏,不需要拒绝循环);文件是 `<入口配置所在目录>/admin-account.txt`,两行纯文本(第一行账号名、第二行密码,`cat` 就能看;第一行是格式合法的别的名字就等于改账号名),先写 `.admin-account.txt.<pid>.tmp`(`create_new` + mode 直接开在 `open` 上)再 `sync_all` + rename + 目录补一次(照 `src/reload.rs` 的 `write_atomic` 与 `src/acme.rs:1062`)。**目录写不进去不让启动失败**:密码本次进程有效并说明 —— 一个写不下凭据文件的管理口是麻烦,不是代理该停机的理由。`server.admin` 是结构性键(`src/reload.rs:108`),所以这文件一个进程只写一次。

门只有一处:`web/src/router/BasicLayout.tsx` —— `!probed` → `<Spin/>`,`!who` → `<LoginScreen/>`,菜单、面包屑、`<Outlet/>` 都不渲染,所以深链接天然进不去,登录成功后当前 URL 就是原本要去的那一页。不是每个页面各判一次。

实测(console 与 API 的原文,docs 里就是照这些抄的):

| 情形 | 实测 |
| --- | --- |
| 首启(没写 `password`) | `orbweb: 管理员账号 orbweb,密码 <24 位>(随机的,24 位)` + `orbweb: 已写入 tmp/admin-account.txt(权限 600);删掉这个文件再重启就是换一个新密码`;文件 `-rw-------`,内容两行:第一行 `orbweb`,第二行密码 |
| 第二次启动 | `orbweb: 管理员账号 orbweb,密码沿用 tmp/admin-account.txt` + `orbweb: 删掉这个文件再重启就是换一个新密码`(不再打印密码本身) |
| 写死 `password` | `orbweb: 管理员账号 orbweb,密码来自配置 server.admin.password(不写文件)`,盘上不产生文件 |
| 目录 0500 | `orbweb: 密码写不进 <路径>(写临时文件失败:Permission denied (os error 13));它只在这次进程里有效`,启动行 `password generated, not written down (写临时文件失败:…)`,盘上不留文件 |
| 文件不是能读的 JSON | 换一个新的覆盖写回,启动照常,并说明读不出来 |
| `check` | 空串 → error ``server.admin: `password` is empty; drop the key to have a random one generated at start-up``;8 字符 → warn ``server.admin: `password` is only 8 characters; a generated one is 24``;旧的 `token:` → ``unknown field `token`, expected one of `listen`, `password`, `allow`, `real_ip_from`, `audit_log`, `ui` ``;`check` 不写账号文件 |
| API 形状 | 无凭据 `/status` 401;错密码 `/login` 401 `that is not the admin password`;`{"token":"x"}` 与空正文 422 ``expected `{"password":"<the admin password>"}` ``;对密码 200 `{"ok":true,"name":"orbweb","via":"session","csrf":…,"expires_in":86400}`;cookie `/whoami` → `via:"session"`,Bearer → `via:"password"`;带 cookie 无 CSRF 的 `POST /reload` → 403 原句 |

浏览器实走(managed Chromium,截图 `/tmp/ui-loggedout.png`、`/tmp/ui-deeplink.png`、`/tmp/ui-wrongpw.png`、`/tmp/ui-logged-in.png`、`/tmp/ui-after-reload.png`、`/tmp/ui-logged-out.png`):登出时 `/ui/` 与直敲 `/ui/sites`、`/ui/config` 都只有登录卡、**菜单项为 0**;错密码 → 红条是服务端那句英文原话;对密码 → 完整外壳(侧栏七项 + 顶栏 `orbweb` 绿标),且落在被拦下的 `/ui/sites`;`/ui/metrics` 刷新仍登录;点「退出」回到登录卡、菜单再次为 0。

验证(全在 macOS 开发机,口径与 6.25 的线上数不对撞):

| 检查 | 结果 |
| --- | --- |
| `cargo test` | **233 passed / 0 failed**(改造前 227,+6 来自 `account::tests`) |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `pnpm test` / `tsc -b` / `lint`(oxlint,仓库没有 eslint)/ `build` | **117 passed** / 0 / 0 / 通过 |
| `tmp/m3_check.sh` | **289 passed / 0 failed**(改造前 274;新增「the password nobody wrote」整段:隔离目录 18096/18095,`check` 不写文件、首启 0600/24 位/字母表、console 逐字、重启沿用、删文件换新且旧的 401、坏 JSON 自愈、写死不产生文件) |
| `tmp/m2_check.sh` / `acme_check.sh` / `watch_check.sh` | **309** / **66** / **27**,全 0 失败 |
| `cache` / `logs` / `metrics` / `ws` | **170** / **36** / **55** / **44**,全 0 失败 |

两件记下的事:

- **subagent 改端到端脚本会漏 helper 里的裸端口 curl**:`acme_check.sh` 第一跑 62/4 红,四处全在 `issue_b()` 与 `serial_of()` 这两个用字面量端口(8089/8088)的函数里 —— 按行找 `curl.*8088` 找不到它们。补上 `-H "$AUTH"` 之后 66 全绿。以后批量加认证头,要连 helper 函数一起看。
- **部署机 上线前必须改配置**(实测:线上 `/etc/orbweb/orbweb.yaml:36` 是 `token: "<前缀隐去>"`,48 位 hex;`/etc/orbweb` 是 `drwxrwxr-x root orbweb`,入口文件 `-rw-r----- orbweb orbweb`;unit 有 `User=orbweb`、`ProtectSystem=strict`、`ReadWritePaths=/etc/orbweb /var/lib/orbweb /var/log/orbweb /run`)。`token:` 在这个二进制里是 `unknown field`,`ExecStartPre` 的 `check` 会直接挡住启动 —— 最省的改法是把键名换成 `password:`(值不动,48 位 ≥12 所以不 warn,现有脚本与页面都继续用同一个密码),或者删掉那一行让它生成,那样首次部署后要从 `journalctl -u orbweb -b | grep 管理员` 读密码。目录权限这边已经够了:组是 `orbweb` 且 `ReadWritePaths` 覆盖它,`admin-account.txt` 写得下去,不会每次重启换密码。

### 6.27 配置历史换成一份「上一次能用的配置」,页面上不再有版本号(已执行)

两个口径:`keep=one-snapshot`(盘上只留一份上一次能正常启动的配置,不做版本列表)、`ui=labels-off`(`v1`/`v2` 这些不再给用户看,`version` 只当 `ETag` 用)。用户原话是「删除管理后台的版本管理不需要v1、v2这些」+「删除所有历史,单需要上一次正确配置时的缓存,配置失败时启用上一次能正确启动的回退」。

**删掉的**:`Applier::history`(`Mutex<VecDeque<(u64, String)>>`,内存里最近 8 版,重启就只剩启动那一版)、`historic_text`、`GET /config/history`、`POST /config/rollback`、页面上的「配置历史」卡与回滚按钮、顶栏的 `v{version}` 标签、编辑页/配置页标题上的 `vN`、所有成功提示里的「配置版本 vN」。**新增的**:`<入口文件>.last-good/` 目录 + `last_good_dir`/`write_last_good`/`load_last_good`(`reload.rs`)、启动回退(`main.rs::cmd_run`)、`/status` 的 `fallback`、页面上的回退横幅(`web/src/components/FallbackNotice.tsx`)。

三个不那么显然的决定:

- **缓存是一个目录而不是一份文件。**线上配置是 `/etc/orbweb/orbweb.yaml` + `conf.d/`,只存入口文件那份会下一次启动栽在同一个坏 fragment 上,等于没救。目录里按相对路径摆好入口文件与它 include 的每个文件,那份入口文件副本在自己的目录里也能被完整读出来。副本的 mode 抄入口文件(配置里可能写着管理密码,新建的副本不能是 0644),先 `create_new` 把 mode 开在 `open` 上再走 `write_atomic`。
- **回退不「从缓存目录 load」,而是拿缓存的字节喂 `Config::load_with` 的读取替换。**配置里的相对路径按「写它的那个文件」所在目录解析(`config.rs:1323`、`1338`),直接去缓存目录里 load 会把相对证书与静态根指进缓存目录。替换读取之后 `Config.path` 仍是真正的入口文件,于是 `Applier` 的写目标、`GET /config`、watcher 盯的文件全都不用改,`tmp/fb_check.sh` 里那条「回退之后静态站点照样命中」就是在钉这一点。
- **刷新的时机卡在「成功」上。**每一次成功的启动刷一次(正在靠缓存顶着的进程**不刷** —— 否则那份坏文件会把救命的缓存覆盖掉),每一次应用成功之后刷一次(换表之后才写,没应用成功的配置不该变成下次回退的目标)。`check` 不写它。写不出去只 warn(`上一次能用的配置没写全(…)`),不撤销已经生效的配置。

界面顺带清掉的:`GET /status` 的 `listeners[].sites` 是按监听口算的,顶栏把它们相加,一个站点挂在明文 + TLS 两个口上就是两次 —— 3 个站点显示成「6 站点」;改成 `/status` 直接给去重的 `sites`。

实测(console 与 API 原文,docs 里照这些抄):

| 情形 | 实测 |
| --- | --- |
| 正常启动 | 缓存目录 `<入口>.last-good/` 出现,里面那份与盘上逐字节一致、mode 跟入口文件一致;`/status` 的 `fallback` 是 `null` |
| 入口文件改坏之后重启 | `orbweb: 入口配置 <路径> 起不来:<第一条校验错误>` + `orbweb: 改用上一次能正常启动的配置(缓存 <目录>),先把 <路径> 修好再 orbweb reload`,日志里一条 `error`;站点照样命中;`/status` 的 `fallback` 指向缓存目录;`GET /config` 返回的是盘上那份坏文件 |
| 修好之后 `POST /reload` | `200 {"ok":true,…}`,`fallback` 回到 `null`,缓存刷成新那份 |
| 没有缓存时改坏 | 退出码 1,原因里多一行 `<目录>: 没有可用的上一次配置` |
| 删掉的两个接口 | `GET /config/history` → `404` 空正文;`POST /config/rollback` → `404` |

验证:

| 检查 | 结果 |
| --- | --- |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `cargo test` | **236 passed / 0 failed** |
| `tmp/m3_check.sh` | **299 passed / 0 failed**(删掉回滚那一段 9 条,换成快照 4 条;`GET /sites` 的名单多一个 `two` —— 再没有东西会撤掉一次已接受的写入) |
| `tmp/fb_check.sh`(新增) | **19 passed / 0 failed** |
| `pnpm test` / `tsc -b` / `lint` / `build` | **119 passed**(+2 是回退横幅)/ 0 / 0 / 通过 |

一处记下的连带影响:`tmp/m3_check.sh` 里 `GET /sites` 的名单从 `frag,gone,one` 变成 `frag,gone,one,two` —— 从前那个 `two` 是被「回滚到版本 1」抹掉的,现在没有任何东西会撤掉一次已接受的写入,这正是这次改动的定义。

### 6.28 「新建站点」能选静态目录、路径前缀、勾 HTTPS(已执行)

一个口径:`form=three-shape`(弹窗管「先建起来」这一件事 —— 挂哪些监听口、这条 location 的前缀、这一条拿什么回;`try_files`/`cache:`/`access:`/限速还是编辑页的活)。用户原话是「先按1改,新建弹窗能选静态目录、path前缀、勾https」。

**后端只补了一个事实**:`/status.listeners[]` 多一个 `tls`。HTTPS 不能靠监听口的名字猜(`-tls`、`443` 都是写配置的人的口味),而页面上「同时挂 HTTPS」必须知道哪个口真的是 TLS 口。`ReloadableTable` 多带一个 `tls: bool`,`Applier::sites()` 换成 `listeners()`(返回 `(id, 站点数, tls)`;旧名字只有一个调用点,留着两个名字会撒谎)。这个字段不需要刷新:`listen[].tls` 在 `structural_parts` 里(按 listener 一条,含 `(&l.addr, &l.tls, &l.connection_read_buffer)`),开/关 TLS 是 `--upgrade`,新进程必然建新表。

**前端**:`newSite.ts` 的 `NewSite` 多 `path?`/`root?`,多出 `normalizePath` 与 `hasTlsListener`;`siteBlock` 的分支变成 `upstream` → `upstream:` / `root` → `root:` / 都没有 → 原样的 `return: 404`。弹窗多三样:「这个站点回什么」三选一(转发给后端 / 静态目录 / 先回 404)、「路径前缀」(`Input` 的 `addonBefore` 把 `/` 摆在框外)、「同时挂 HTTPS」勾选框。预览与提交走同一个 `toSite()`,所以「看到的这几行」就是「写下去的这几行」。

三个不那么显然的决定:

- **「同时挂 HTTPS」是从 `listen` 算出来的,不是第三个独立状态。**勾 = 所有 TLS 口都在 `listen` 里;点它就把 TLS 口整批加进去或整批拿掉。这样勾选框与监听口多选框永远不会互相打脸(手动在下拉里选上 `web-tls`,勾自己就亮了)。这个实例没有 TLS 口时勾不上,旁边写清楚为什么:要先在入口文件里加一个 TLS 口。
- **静态目录不写 `index:`。**`config.rs:836` 的默认就是 `["index.html","index.htm"]`,写出来只是噪音。但 `root` 与路径前缀的关系必须在框下说清:`root` 把整条路径接在目录后面(nginx 同义),前缀填了 `site` 就是找 `<目录>/site/…`,要前缀被去掉得把 `root:` 换成 `alias:`(`staticfile.rs:346`)—— 这一句不写,用户会以为静态目录 + `/site` 就是「把那个目录挂到 `/site`」。
- **`path` 的规范化放在 `newSite.ts`。**`/api/` 与 `/api` 在 orbweb 里是一回事,预览与文件必须同一个形状;前导也收一下,因为框外已经摆着一个 `/`,手快的人会再敲一个。

实测(预览实例 `tmp/ui-preview.yaml`,明文 18080 / TLS 18443,两笔都是页面上点出来的):

| 情形 | 实测 |
| --- | --- |
| 静态目录 + 勾 HTTPS | 预览就是 `- name: "demo-static"` / `listen: [web-tls, web]` / `- path: /` / `root: "../conf/conf.d/htdocs"`,没有 `upstream`、没有 `index`;toast `已新建站点「demo-static」,挂在 HTTPS 监听口上;这个 Host 的证书还要在证书页点一次「签发」`;`curl -H 'Host: static.demo.local' :18080/index.html` → `200 text/html 139`,同 Host 走 `:18443` 也是 `200 … 139`,目录里没有的 `nope.txt` → `404` |
| 后端 + 前缀 `api` | 预览 `- path: /api` + `upstream: "echo"`;`curl -H 'Host: api.demo.local' :18080/api/things` → `200`,`/` → `404`(这个站点确实没有 `/` 那条 location);toast 是原样的 `已新建站点「demo-api」`,没提证书 |
| 下拉里的监听口 | `web`、`web-tls · HTTPS`(标出来的依据是 `/status` 的 `tls`,不是名字) |
| 没有 TLS 口的实例 | 勾选框禁用,旁边是「这个实例没有配 TLS 监听口(入口文件里 `listen[].tls`),所以勾不了 https —— 要先加一个 TLS 口。」 |

验证:

| 检查 | 结果 |
| --- | --- |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `cargo test` | **236 passed / 0 failed** |
| `tmp/m3_check.sh` | **300 passed / 0 failed**(+1:两个明文监听口都自报 `tls=false`) |
| `pnpm test` / `tsc -b` / `lint` / `build` | **124 passed**(+5:静态目录块、后端与目录同时给、前缀写进 `path`、`normalizePath`、`hasTlsListener`)/ 0 / 0 / 通过 |
| 浏览器 | 两笔创建都在页面上完成,列表立刻出现(`demo-static` 的后端列显示「只回静态/return」),站点数 5(去重)、监听口 `web(5)、web-tls(4)` |

### 6.29 后端页能新建 upstream(写入要跨过结构性那一关)(已执行)

一个口径:`write-then-restart`(新建后端 = 写进文件 + 明说等重启;不假装热应用得到)。用户原话是「接着做3,后端页要能新建upstream」。

先量了一件事,它决定了整件事的形状:往文件里加一个 `upstreams:` 条目,`POST /check` 是 `200 {"ok":true}`,而 `PUT /config` 是

```
409 {"error":"upstream `probe` (added) changed; apply with `orbweb run --upgrade` (a reload applies sites, backend membership and per-upstream options)"}
```

**并且文件一个字没动**(实测 `grep -c probe tmp/ui-preview.yaml` = 0)。一个后端是一个独立服务(池 + 它自己的健康检查,`BG backends:<name>`),热加载建不出它;而 409 的语义是「先验后写,任何一步失败都不碰文件」。两条都对,合起来却把页面钉死:页面永远建不出后端。所以缺的不是一个新接口,是**「结构性改动也允许写进去」这个选项**。

**后端**:`Applier::apply_or_stage(text, actor)` —— `apply_locked` 多一个 `stage` 参数,结构指纹不一致时不再 `Err(Structural)`,而是走 `staged_write`:原子写文件、把 watcher 的基准挪到新内容、版本 +1、审计一行,回 `Applied::staged`(就是 `changed_parts` 那些名字)。`PUT /config` 认 `X-Orbweb-Stage: 1` 走这条路,响应多 `applied:false`、`restart_required:true`、`structural:[…]`;不带这个头的调用方看到的还是原来的 409。`GET /sites` 多一个 `pending_upstreams`(文件里的 `upstreams` 键减去有池的名字)。

**前端**:`appendEntry.ts`(从 `newSite.ts` 里抽出来的「按缩进找块尾」+「段里有哪些名字」,站点与后端共用)、`newUpstream.ts`(`upstreamBlock` / `appendUpstream` / `toServers`)、后端页的「新建后端」弹窗(名字 + 服务器表 + 实时预览 + 带 stage 的写入)与表底下那条黄条。

四个不那么显然的决定:

- **不新增 `POST /upstreams`。**`PUT /config` 的「读整份文件 → 插一块 → `check` → 带 `If-Match` 写回」已经是新建站点走的那条路,再加一个接口就是两套鉴权、两套 ETag、两套审计;缺的只是允许结构性改动落盘,那是一个选项不是一个资源。
- **`ETag` 从此是「那份文件」的代数,不是「已应用」的代数。**暂存写入让版本 +1:文件的字节确实动了,标签不动就等于让客户端拿旧标签匹配到新内容。`precondition` 里那句「版本只在有东西被应用时才动」的注释跟着改了。
- **watcher 的基准必须跟着文件挪。**不挪,这次写入在 `If-Match` 眼里就是「盘上有一处没应用的改动」,之后**每一个**写请求都吃 412,直到有人重启 —— 实测过:第一版没挪,`m3` 那条「暂存之后照常写得进去」直接红了。挪了之后仍然有的是 409(指纹记的是已应用那份,等待期内谁都应用不上),但那是点名 `upstream \`probe\` (added)` 的 409,不是「你的 ETag 过期了」。这也是页面的两个「新建」都带 stage 头、配置页的保存不带的理由。
- **`last-good` 不刷新,`pending_upstreams` 挂在 `/sites` 而不是 `/status`。**前者:没被应用过的配置不能成为下次启动回退的目标。后者:`list_sites` 本来就把入口文件整份解析一遍(站点的 `live:false` 就是它报的),而 `/status` 是顶栏每 5 秒轮询的那个,不该为它多解析一次文件。

实测(预览实例 `tmp/ui-preview.yaml`,页面上点出来的):

| 情形 | 实测 |
| --- | --- |
| 新建后端 | 预览 `"probe-api":` + `servers: ["127.0.0.1:18090"]`;toast `已把后端「probe-api」写进 tmp/ui-preview.yaml;它要 \`orbweb run --upgrade\` 才接流量`;黄条 `文件里还写了 1 个没生效的后端:probe-api`;`/status.upstreams` 仍是 `["down","echo"]`,`/sites.pending_upstreams` = `["probe-api"]`,文件里多了那两行 |
| 等待期内的写入 | 不带头的 `PUT /config` → `409` 且点名 `upstream \`probe\` (added)`(不是 412);带 `X-Orbweb-Stage: 1` → `200` + `applied:false`,注释照常落进文件 |
| 重启之后 | 新进程日志 `upstream \`probe-api\`: 1 backend(s)… health check passive only` + `Starting service: BG backends:probe-api`;表里 `3 个 upstream`、`probe-api 1/1 可用`、黄条消失、`pending_upstreams` = `[]` |
| 建完之后接着建站点 | 后端下拉出现 `down \| echo \| probe-api`;选 `probe-api` 建 `demo-probe` → toast 是原样的 `已新建站点「demo-probe」`(没有「等重启」那句,因为这次真的应用了);`curl -H 'Host: probe.demo.local' :18080/` → `{"backend": "app", …}`,`/sites` 里 `live: true` |
| macOS 上的 `--upgrade` | 直接失败并说明:`--upgrade hands listening sockets to the new process, which pingora supports on Linux only`(`main.rs:257`),所以本机用普通重启等效验证 |

验证:

| 检查 | 结果 |
| --- | --- |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `cargo test` | **238 passed / 0 failed**(+2:暂存写入留下文件、点名等重启的那项、版本走、`config_changed()` 不报幻影、`last-good` 不刷新;以及「能应用就照应用」) |
| `tmp/m3_check.sh` | **314 passed / 0 failed**(+14:上面那张表里的 API 侧事实,含「不带这个头还是 409」与「暂存之后照常写得进去」) |
| `pnpm test` / `tsc -b` / `lint` / `build` | **131 passed**(+7:`upstreamBlock` 两种写法、`toServers`、插入位置、`definedEntries`)/ 0 / 0 / 通过 |
| 浏览器 | 新建后端 → 黄条 → 重启 → 进表 → 新建站点选它 → 路由命中,全程在页面上完成 |

### 6.30 站点要能删除和复制(已执行)

一个口径:页面要能建也要能拆 —— 复制 = 照抄一份改个名字,删除 = 剪掉那几行并且说清没有撤销。用户原话是「接着做4,站点要能删除和复制」。

先量了两件事,它们把设计钉住:

1. `sites:` 空了不是合法状态。`sites:` 后面什么都没有(或 `sites: []`)的配置文件,`orbweb check` 回 `orbweb: no \`sites\` defined`、exit 1。所以「最后一个站点删不掉」不是产品决定,是校验早就写好的事实。
2. 分片里最后一个条目被剪掉之后,那个分片只剩一个空 `sites:`,合并配置照样解析(实测 `check` 通过)。所以删除不必往分片里补一个 `sites: []`。

**后端**只有一个端点:`DELETE /sites/{name}`,挂在既有的 `/sites/{name}` 路由上。它做的事是 `edit::site_span` 定位 + `edit::splice(text, span, "")` + 既有的 `write_file` —— 归属判定(入口文件还是 fragment)、`If-Match`、先验后写、被拒时把原文放回、审计,全是现成的,没有新路径。

**前端**是 `copySite.ts`(把 `GET /sites/{name}` 给的那几行改成副本:换 `name`、Host 填了才换、摘掉 `&anchor`、按目标文件里 `sites:` 的条目缩进平移,再走 `appendEntry`)+ `CopySiteModal` + 列表每行的「复制」「删除」。

四个不那么显然的决定:

- **删除走后端,复制走前端。**「哪几行属于这个条目」是 `edit.rs` 的既有能力(注释、单行 flow、跨行 flow、锚点、`- ` 单独一行都认),前端重做一遍一定漏;而复制的产物是一个**新条目**,插在段尾就行 —— 那条路(读整份文件 → 插一块 → `check` → `PUT /config`)新建站点与新建后端已经各走一轮,`appendEntry` 就是为它抽出来的。
- **副本是原文的复印件,不是重新生成。**`GET /sites/{name}` 给的就是文件里那几行,照抄只换名字才守得住「别人写的注释不洗掉」那条;重新生成会把 `cache:` 里夹着的那条注释丢掉,而那正是复制存在的理由(十几行的条目没人愿意手抄)。
- **Host 留空 = 沿用,不是删掉。**删掉 `server_names` 是「变成兜底站点」(校验会要它写 `default_site: true`),那是编辑页里 deliberate 的事,不该是清空一个输入框的副作用。
- **最后一个站点删不掉写在确认框里,而不是把按钮禁掉。**禁用的按钮只说明「点不动」,确认框里那句「这是文件里最后一个站点:orbweb 至少要有一个站点,所以这一条删不掉」说明的是为什么。

两个自己踩到的坑,都只有端到端才看得见:

- `copyInto` 第一版只返回块、没调 `appendEntry`,于是提交上去的「整份文件」就是一个站点块,`check` 回 `tmp/ui-preview.yaml: invalid type: sequence, expected struct FileConfig at line 1 column 3`。它的单测当时钉的是**错的实现**(跟着实现一起错),是页面上点出来的 —— 现在那条断言钉的是「原来的站点还在 + 副本在段尾 + 与 `appendEntry` 同一条位置算法」。
- 弹窗的 effect 依赖里放了 `existing`(列表页每次渲染现算的数组),而站点列表每 5 秒轮询一次,于是每 5 秒把用户正在填的表单洗一遍(实测:Host 填好,等一轮轮询就没了)。改成 `useRef` 读它、依赖只剩 `[open, 源站点名]`。

实测(预览实例 `tmp/ui-preview.yaml`,页面上点出来的):

| 情形 | 实测 |
| --- | --- |
| 复制 | 默认名 `preview-app-copy`;预览是那一条的原文(`cache:` 里那条中文注释、`response_headers:` 都在),改了 Host 之后 `server_names: ["app2.demo.local"]`;toast `已复制出站点「preview-app-copy」`;文件 diff 是**纯新增 13 行**;`curl -H 'Host: app2.demo.local' :18080/` → `{"backend": "app", …}`,原条目一个字不动 |
| Host 没改 | 弹窗里黄字 `Host 和原站点一样` + `副本接不到流量:同一个监听口上,先定义的那条站点说话。要么现在改,要么建好之后去编辑页改。`;改了 Host 黄字自己消失 |
| 删除 | 确认框 `删掉站点「preview-app-copy」?` + `定义它的那个文件里,这一条的几行会被删掉:tmp/ui-preview.yaml` + `没有撤销 —— 上一次能用的配置只在启动失败时才用。`;toast `已删掉站点「preview-app-copy」,改动在 tmp/ui-preview.yaml`;那个 Host 变 `404`;**文件与动手前逐字节相同**(`git diff` 空) |
| 只剩一个站点 | 确认框多一句 `这是文件里最后一个站点:orbweb 至少要有一个站点,所以这一条删不掉`,「删掉」按钮 `disabled=true`(DOM 上验的;`observe()` 不报这个属性,别信它) |

验证:

| 检查 | 结果 |
| --- | --- |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `cargo test` | **238 passed / 0 failed**(没加单元:这个端点的全部行为都在「读文件—改—写回—应用」那条集成路径上,`edit::site_span`/`splice` 早就有单元覆盖) |
| `tmp/m3_check.sh` | **336 passed / 0 failed**(+22:412/404/剪掉那几行/注释与隔壁流式条目都留着/fragment 里的那条从 fragment 里剪/剪空的分片照样解析/最后一个删不掉且文件、版本、运行中的路由都不动) |
| `pnpm test` / `tsc -b` / `lint` / `build` | **149 passed**(+18:块式与单行流式、跨行写的 `server_names:`、`&anchor` 要摘、引号风格跟着原文、缩进平移两个方向、`copyInto` 给的是整份文件)/ 0 / 0 / 通过 |
| 浏览器 | 复制 → 命中 → 删除 → 404 → 文件回到原样,全程在页面上完成;顺带抓出上面那两个坑 |

### 6.31 校验错误要在编辑器里定位(已执行)

一个口径:422 的错误列表只说「哪里不对」,不说「在哪一行」,十几行正文里得用户自己找。用户原话是「接着做2,校验错误要在编辑器里定位」。

先量了四类真实错误,它们决定能做到什么程度:

| 实测的 422 | 里面有什么 |
| --- | --- |
| `the body is not a YAML document: could not find expected ':' at line 9 column 9, while scanning a simple key at line 8 column 9` | 行号,而且是**相对提交的那份正文**的(不是拼回去那份) |
| `site \`preview-app\` location #1: unknown upstream \`nosuch\`` | 序号 + 出错的值,没有行号 |
| `site \`demo-shop\`: needs \`server_names\`, or \`default_site: true\` to catch unmatched hosts` | 键名 |
| `tmp/ui-preview.yaml: sites[2]: duplicate field \`server_names\` at line 91 column 5` | 文件名 + 序号 + 行号(相对被检的那份文本) |

**后端零改动**,这不是偷懒:语义错误的行号后端给不出来 —— `Config` 是 serde 解析出来的结构,不保留 span,它知道「第 1 条 location 的 upstream 不存在」,不知道那行写在第几行。所以定位必然要在正文里找行;既然要写一个找行的东西,行号也一起在这里解析,`errors: string[]` 与每一句文案一个字不动(页面、`tmp/*_check.sh`、docs 都靠它们)。

**前端**三处:`locateError.ts`(`locateError(正文, 句子) → {line, column?, via} | null`,优先级 `at line` → 值/键 → 序号 → 条目开头 → 不指)、`YamlEditor` 多一个 `reveal(line)`(选中那一行、滚到中间、行号标红;标红连着「标它时那一行的内容」,正文一改就失效)、`ErrorList` 多 `text` + `onLocate`(解析得出来的那条前面挂「第 N 行」,悬停说依据)。站点编辑器与配置页各接一行,表单弹窗(新建站点、新建后端、复制)没有正文可指,不挂。

四个不那么显然的决定:

- **不上 CodeMirror。** textarea 画不出行背景,但「整行选中」既是高亮也是「直接能改」的起点,零新依赖 —— `YamlEditor.tsx` 的注释里早就写过不上它的理由,一行背景不值得多一坨依赖。
- **`while scanning …` 那个数字优先。** libyaml 一句话给两个数:`could not find expected ':' at line 9` 的 9 是它放弃的地方(下一行),`while scanning a simple key at line 8` 的 8 才是没写冒号的那个键。取第一个数会稳定地指到错误位置的下一行 —— 差一行比差十行更难发现。
- **值命中优先于 `location #K`。** 序号是 validator 数出来的条目边界:`location #1` 说的是第 2 条 location 的开头,而写坏的是它里面那行 `upstream:`。序号只在值与键都不在正文里时兜底。
- **认不出来就不挂按钮。** 指错行比不指更糟:用户会照着错的行去改。同理悬停写清依据 —— 按值找到的那一类可能命中第一处而不是唯一一处(报「重复的 `server_names`」时,第一处是原来那条)。

两个只有端到端才看得见:

- 值匹配一开始按「像不像字段名」分成两批找,于是 `echo` 这种回源池的名字被当成键去找 `echo:` 行,漏掉了 `upstream: echo` 那一行 —— 单测里我用的是 `nosuch`(它恰好不在正文里,走了兜底),没暴露。页面上一点指到条目开头才发现,改成每个 token 先当值找、再当键找。
- 「放弃修改」只清草稿,错误列表与红框留着,给一份**干净的**正文挂红框。现在两个一起撤。

实测(预览实例 `tmp/ui-preview.yaml`,浏览器里点出来的):

| 情形 | 实测 |
| --- | --- |
| 语义错 | 第 8 行 `upstream: echo` → `nosuch` → 保存 → 确认写回 → 列表里那条前面是「第 8 行」(不是 `location #1` 的条目开头);点它 → 整行选中 `        upstream: nosuch`、焦点回编辑器、行号 8 变红加粗 `rgb(190,48,62)` 而隔壁 7 还是灰的;悬停 `按错误里点名的值找到,可能是第一次出现的那一处`;改一个字标红自己失效 |
| 语法错 | 把那一行的冒号删掉 → 按钮「第 8 行」,对应 `while scanning a simple key at line 8 column 9`,不是扫描器放弃的第 9 行 |
| 整份文件 | 配置页插一个重复的 `server_names` → `sites[2]: duplicate field \`server_names\` at line 91 column 5` → 按钮「第 91 行」→ 选中 `  - name: "demo-shop"` 并滚过去(scrollTop 60) |
| 放弃修改 | 之前:错误列表 1 个、边框 `rgb(190,48,62)`;之后:列表 0 个、边框回到 `rgba(255,255,255,0.15)` |

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **166 passed / 0 failed**(+17:后端行号直接用、越界就不认、`while scanning` 优先、值成词才命中(`echo` 不命中 `echo-api`)、引号与方括号里的值也算、键名指键行而注释行不算、序号兜底、认不出来返回 `null`) |
| `tmp/m3_check.sh` | **338 passed / 0 failed**(+2:钉住地基 —— 正文解析不了的行号是**正文自己**的行号、语义错误带 `location #K` 这样的序号) |
| `cargo build` | 通过(后端代码没动;`cargo test` 与 `clippy` 因此没重跑) |
| 浏览器 | 语义错、语法错、整份文件、放弃修改四种都在页面上走了一遍;顺带抓出上面那两个坑 |

### 6.32 窄屏的壳、写之前的一句确认、写完的下一步、以及「为什么改」(已执行)

一个口径:页面上的东西要少而有用。用户这一轮两件事 —— ①「管理页面的导航栏手机端隐藏,展示样式照 `本机一份参考样式目录` 改」;②「然后完成所有后续任务」,即我此前列的 #6 启停开关加确认、#5 建完/复制完给下一步、#7 写请求带备注进审计。

**① 壳照 rtemp。** rtemp 是兄弟项目(Rust + antd 后台模版),它的窄屏做法是断点取 `lg`=992:宽屏常驻可折叠 `Sider`,以下整体离屏成抽屉 + 顶栏汉堡。orbweb 的 `styles/theme.ts` 注释里早就写着「窄屏那个离屏导航抽屉复用同一份」「BasicLayout 的 sticky 顶栏直接用它」—— 注释先于实现存在,这次是让注释成真。新增 `hooks/useAtLeast.ts`(照 rtemp 同名文件):`Grid.useBreakpoint` 首帧返回空对象,直接用它第一帧会按宽屏渲染再跳一下,所以回落到 `window.matchMedia`。`Sider` 自带的按宽度自动收起关掉了(`breakpoint={undefined}`):拖窗口调 DevTools 时侧栏不该自己玩消失。抽屉 `destroyOnHidden`(没开就不在 DOM 里),标题靠 `aria-labelledby` 指回侧栏那个品牌块。面包屑与「运行 N/3 站点」在 <768 不再显示,「没连上」永远留着 —— 那是唯一会说「你现在看到的不是实时值」的地方。

**② #6 开关要确认。** 开关写的是**文件**不是运行状态(改 `enabled:` 那一行,立刻生效),而「凌晨三点把站点摘下来」这只手也会点错。两处开关(列表与编辑器)包进 `Popconfirm`,Switch 的 `onChange` 去掉、`checked` 仍由数据控制 —— 不确认就不动,`onConfirm` 才发请求。文案点名改的是哪个文件、说「立刻生效,不用重启」,停用那一支补一句后果:「原来由它接的 Host 会落到别的站点上,没人认领就吃 404」。

**③ #5 建完给下一步。** 建完不是终点:挂了 TLS 口却没证书是「建完了但 https 打不开」的头号来源,复制出来的副本几乎总要再改 Host。原来只有一句三秒就消失的 `message.success`,改成 `App.useApp()` 的 `notification`(`duration: false`,带着按钮不许自己消失)+「去编辑这一条」(HTTPS 那一支再加「去签发证书」)。项目里第一次用 notification,理由与 `ErrorList.tsx` 开头那条老规矩同一个:决定不放 toast。

**④ #7 备注。** 头 `X-Orbweb-Note`,值是 `encodeURIComponent(文本)` —— 与既有 `X-Orbweb-Stage` 同形。**不走 body**:`PUT /config` 的 body 是 YAML 原文,塞不进一个字段。清洗(`note_text`):percent-decode → `\r`/`\n` 换成空格 → trim → 空即 `None` → 按**字符**截 200。落点两处:`Applier::record` 的审计 JSONL 多一个 `note` 键,以及 stderr 那一行**原句末尾**追加 ` note="…"`。为此 `Option<&str>` 沿 `apply` / `apply_or_stage` / `apply_file_edit` / `apply_watched` / `apply_inner` / `apply_locked` / `staged_write` / `record` 带下去,SIGHUP 与 watcher 传 `None`(信号没有可问的人)。前端每一处写入口都留了一行输入:diff 预览(站点编辑器与配置页共用一个组件)、新建站点、复制站点、新建后端、编辑后端、启停确认、删除确认。

五个不那么显然的决定:

- **备注必须进 JSONL,不只是日志行。** 我一开始把「审计」当成了 stderr 日志,派子代理去改日志尾巴,回来核对才发现本体是 `server.admin.audit_log` 那个 JSONL —— 而 docs/05 写着它是「磁盘上唯一的变更线索」,日志会轮转。原文一路带到 `record()` 才落盘;日志那一路保留,同一份文本两处都有。
- **没有备注就整个键不出现**,不写空串:每行都挂 `"note":""` 的审计文件答不出「哪些变更带了理由」这句话。
- **换行换成空格而不是删掉。** `a\nb` 与 `ab` 是两句不同的话;而换行必须消失 —— 一次变更伪造出第二行审计,是自由文本进日志唯一不可原谅的事。`%0A` 因此落盘成空格,断言直接数审计文件的行数。
- **原句一个字不许动。** 已有的 grep 靠的就是那句 `admin PUT /sites/one: configuration 3 applied by \`orbweb\``,备注只能挂在末尾;m3 里那条断言把「加头之前那一行」与「加头之后那一行」规范化后逐字比对。
- **不进审计的四个写端点也认这个头**(`POST /cache/purge`、`PUT /log/level`、`POST /certs/issue`、`PUT /account`):它们没有审计行可记,备注就只进错误日志。`POST /certs/issue` 原本一行日志都没有,给它补了成功/被拒两行 —— 不然「谁下的这一单、为什么下」无处可记。

顺手修掉一处文档失真:审计的样例行原来写的是 `json!` 的**书写顺序**(`ts,actor,version,from_file`),而 serde_json 的 Map 是 `BTreeMap`,盘上是**字母序**;换成实测原文两条(不带 `note` 与带 `note` 各一行)。

实测(预览实例 `tmp/ui-preview.yaml`,浏览器里点出来的;窄屏用 `page.setViewport` 390×844 + `isMobile`/`hasTouch`):

| 情形 | 实测 |
| --- | --- |
| 窄屏 390×844 | 没有 `.ant-layout-sider`,抽屉没开时它不在 DOM 里;汉堡 `aria-expanded=false`;顶栏只剩账号标签,无面包屑无站点计数;无横向溢出(内容宽 366)。开抽屉:面板 250px、`role=dialog` 的 `aria-labelledby` 指着品牌、7 个菜单项、遮罩 `rgba(0,0,0,0.2)` 点一下就关、点「后端」换页同时抽屉自关、触屏没有留在原地的 tooltip |
| 宽屏 1440 / 860 | 1440:侧栏 250px,折叠后 74px 且品牌只剩「o」;860:没有侧栏,但面包屑与计数还在;顶栏 computed `position: sticky` |
| 开关确认 | 点开关 → 弹确认且 `aria-checked` 仍是原值;文案 `改的是定义它的那个文件里的 \`enabled:\` 那一行:tmp/ui-preview.yaml;立刻生效,不用重启。`,停用多那句 404、启用没有;点「先不动」→ 文件一个字不动;点「停用」→ 文件写入 `enabled: false`、toast `「demo-shop」已停用`;再启用 → 回到 `enabled: true`,一圈走完 `git diff` 空 |
| 复制的下一步 | 换 Host → 校验并创建副本 → 屏幕上留着 `已复制出站点「preview-copy-test」` + 正文 `Host 换过了,现在就能用它打到这个副本。` + 按钮「去编辑这一条」→ 落在 `/ui/site/preview-copy-test`;Host 不改时校验先挡下 `server name \`shop.demo.local\` is claimed by both \`demo-shop\` and \`preview-copy-test\`` |
| 备注(浏览器) | 编辑器加一行注释 → 保存 → diff 里填 `实测:浏览器里写一句为什么` → 确认写回 → `git diff` 只有那一行注释(配置里没有 `note:` 这回事),服务端日志 `admin PUT /sites/demo-shop: configuration 2 applied by \`orbweb\` note="实测:浏览器里写一句为什么"` |
| 备注(不进审计那四个) | `curl -X PUT /account -H 'X-Orbweb-Note: 把后台名字还回 orbweb'` → `admin: account renamed from \`note-bot\` to \`orbweb\` over the Admin API note="把后台名字还回 orbweb"`,没有审计行(它本来也不推进版本) |
| 备注(审计 JSONL) | `{"actor":"orbweb","from_file":false,"note":"替甲站点换发版","ts":"2026-12-26T10:20:59Z","version":7}`;不带这个头的写:`{"actor":"orbweb","from_file":false,"ts":"2026-12-26T10:21:02Z","version":42}` —— 没有 `note` 键 |

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **170 passed / 0 failed**(+4:`noteHeader` 没填就整个头不发、中文必须 percent-encode、trim 掉两端空白、粘进来的换行被编码成 `%0A` 而不是留在头里) |
| `cargo fmt --check` / `cargo clippy --all-targets -- -D warnings` | 干净 / 0 |
| `cargo test` | **239 passed / 0 failed**(+1:`note_text` 的解码、`%0A`/`\r\n` 压平、纯空白等于没带、按字符截 200、日志尾巴格式) |
| `tmp/m3_check.sh` | **354 passed / 0 failed**(+16:中文备注进 `note` 键、`%0A` 变空格且审计只多一行、不带这个头就没有 `note` 键、250 字截到 200、被拒的写带备注回 422 且日志行尾有备注但不多审计行、原句逐字不动) |
| 浏览器 | 窄屏抽屉、开关确认(含取消不写文件)、复制的下一步跳转、带备注写入 → 服务端 ` note="…"` 四件事都实走;顺带发现 `PUT /account` 的备注也挂得上 |

### 6.33 监听口页:名字里带端口,以及「写了没生效」这件事得看得见(已执行)

一个口径:监听口改不动是事实,页面不该假装能。用户这一轮:「按c,加上监听端口页面,默认2条:80和433,创建或修改后orbweb run --upgrade」(433 是 443 的笔误),中途追了两句:「web和web-tls名称改成更直观的80端口和443端口」、「可以用中文名称吗」。

**先量:监听口为什么不能热创建。** `listen[]` 是结构性项 —— `structural_parts()` 逐条给 `listen \`id\`` 打指纹 `(addr, tls, connection_read_buffer)`,加、删、改地址、开关 TLS 全算结构性,`Reject::Structural` 在 `admin.rs` 映射成 409。但根因不在指纹,在 pingora:一个 `listen[]` 一个 `http_proxy_service`,`main.rs` 那个循环 `add_listener` + `server.add_service()` 全在 `run()` 之前,而 `Server::run(mut self)` / `run_forever(self)`(`pingora-core-0.9.1/src/server/mod.rs:626,642`)把 `Server` 整个搬走,`ServiceHandle` 只有 `name`/`add_dependency` —— **进程跑起来之后再没有登记服务的入口**,也就没有第二个 bind。每个 listener 还各带一张 `SiteTable`,热加载只换已存在的那些表。预览实例上实测:不带 stage 的 `PUT /config`(多一条 `web-extra` @ `127.0.0.1:18081`)→ `HTTP 409` + `listen \`web-extra\` (added) changed; apply with \`orbweb run --upgrade\` (…)`,文件一个字不动;带 `X-Orbweb-Stage: 1` → `HTTP 200 {"applied":false,"restart_required":true,"structural":["listen \`web-extra\` (added)"],"version":2}`,文件写进去了、版本花了、18081 上没人听。「按 C」= 接受重启,把 `orbweb run --upgrade` 当成明确的下一步,而不是在页面上放一个做不到的按钮。

**页面。** `web/src/pages/Listeners.tsx` + `web/src/listeners.ts`(纯函数 + 单测):表里一行是 `listen:` 段里的一条,列是「名字 / **在听** / **文件里写的** / TLS / 挂着的站点 / 状态」。状态四态各自说准:`在听`(文件与 socket 一致)、`只在文件里`(还没人听它)、`地址没生效`(在听的是旧地址)、`文件里删了`(socket 还开着,要重启才真停)。新建与改地址都走 `checkConfig` → `putConfig(candidate, etag, {stage: true, note})`,成功用 `notification`(`duration: false`)把命令原文 `orbweb run --upgrade -c <GET /status 给的 config>` 留在屏幕上可复制,并说明非 Linux 上它会在启动前退出、普通重启等效。黄条把对不上的那几条列在一起,同一命令再给一次。

**`/status.listeners` 多了 `addr`。** 没有它这一页就是假的:`/status` 原来只给 `{listen, sites, tls}`,把 `web` 的地址从 `:80` 改成 `:8080` 之后,那一行看着完全正常,而实际在听的是 `:80`。所以 `ReloadableTable` 多带一个 `addr`(结构性,不会在表活着的时候变,存着安全)+ `addr()` 访问器,`Applier::listeners()` 变成 `(id, addr, sites, tls)`,`admin.rs` 的 json 多一个键。

**名字。** 默认两条与两个快捷项叫 `80端口` / `443端口`(新建表单的初值就是它们),预览文件里的 `web`/`web-tls` 也改成 `18080端口`/`18443端口`(改完 `orbweb check` 打印 `listen 18080端口  127.0.0.1:18080 plain`,启动日志 `listen 18443端口: 3 site(s) on 127.0.0.1:18443 (tls)`)。中文名能用:后端对 `listen[].id` 只查非空与不重名,没有字符集限制,pingora 那边的服务名也不含它(两个口的服务名都是 `Pingora HTTP Proxy Service`)。前端那条 pattern 从「字母数字开头」放开到允许中文,`setListenAddr` 里把名字拼进 RegExp 之前先转义(`.` 是元字符)。

六个不那么显然的决定:

- **「默认2条」是新建的初值,不是表里的两行假数据。** 页面上谎报一个在听的东西,比少一行更糟;文件里没有就是没有。
- **修改只做 `addr:`。** 开关 TLS 要写整块 `tls:` 并涉及证书路径(`listen[].tls = {cert, key, h2}`),第一版不在页面上做,给一句「去配置页改那几行」的链接。改地址只替换那一条的 `addr:` 一行,保留原来的引号写法与行尾注释 —— 与后端 `edit.rs` 同一套规矩,注释不许被洗掉。
- **不开后端端点。** 项目里「新建」一直是客户端拼块(`appendUpstream`/`appendSite` + `PUT /config` 带 stage),「改」一直是行级替换;监听口两头都套用既有形状,`listeners.ts` 的 `parseListeners`/`appendListen`/`setListenAddr` 就是这一页的全部"接口"。
- **不给「点这里升级」按钮。** `orbweb run --upgrade` 是新进程连旧进程的 upgrade socket 要 fd,运行中的进程没法对自己做这件事(Linux 之外它直接拒绝)。给命令原文比给一个做不到的按钮诚实。
- **删掉了刚写的空态。** 原本给「文件里一条 `listen:` 都没有」准备了「建默认两条」按钮,写完才想清楚它到不了:一条监听口都没有的进程根本起不来(`orbweb check` 实测 `no \`listen\` endpoint defined` + exit 1),而 `/status.listeners` 永远至少一条,表格就不会空。删掉组件与 `appendDefaultListeners`,「文件里删了」那一态已经是它的替身。
- **`EditAddrModal` 换行时必须显式写值。** `form` 实例跨两次打开是同一个,`initialValues` 与 `resetFields` 都只认第一次挂载那一份 —— 给 A 敲过地址、「取消」、再打开 B,B 的框里躺着的是 A 的地址,而「校验并写入文件」会把 A 的地址写进 B 那一行。改成换行时 `setFieldsValue({ addr: 这一行的地址 })`,顺手清掉备注与错误。

实测(预览实例 `tmp/ui-preview.yaml`,浏览器里点出来的;`/status.listeners` 现在是 `{"addr":"127.0.0.1:18080","listen":"18080端口","sites":3,"tls":false}` 这种形状):

| 情形 | 实测 |
| --- | --- |
| 打开页面 | 「2 个监听口」两行都是 `在听`,TLS 那行悬停给出 `握的是 ../conf/certs/example.crt(一个口一张证书,按 SNI 挑站点证书是另一回事)` |
| 新建(中文名) | 快捷项 `443端口(TLS)` 一勾上,证书两个框就填好且 extra 写「抄自监听口「18443端口」,改成别的路径也行」;填 `18081端口` @ `127.0.0.1:18081` → 预览 `  - id: 18081端口 / addr: 127.0.0.1:18081` → 写入 → 通知 `已把监听口「18081端口」写进 tmp/ui-preview.yaml` + 可复制命令;表里那行 `没人听` / `只在文件里`;黄条 `有 1 个监听口与文件对不上,要重启才生效`;`git diff` 只有新增两行 |
| 改地址 | 弹窗 `此刻在听的是 127.0.0.1:18443` + `只替换文件第 37 行的 \`addr:\``(那一行确实是 37)→ 预览 `addr: 127.0.0.1:18443 → addr: 127.0.0.1:18444` → 写入后那行「在听 18443 / 文件里 18444」状态 `地址没生效`、黄条两条;`git diff` 只动那一行,`tls:` 块里的中文注释没动 |
| 换一行打开 | 给第 1 行敲 `127.0.0.1:9999` → 取消 → 打开第 2 行:框里是 `127.0.0.1:18443`(不是 9999),写按钮 disabled |
| 备注 | 日志 `admin PUT /config: 版本 5 写进文件但没应用(listen \`18080端口\`) by \`orbweb\` note="监听口页实测:改地址带备注"`;没填备注的那两次写入日志里没有 `note=`(整个头都不发) |
| 中文名跑起来 | `orbweb check`:`listen 18080端口  127.0.0.1:18080  plain`、`configuration is valid`;启动日志 `listen 18443端口: 3 site(s) on 127.0.0.1:18443 (tls)` |

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **187 passed / 0 failed**(+17:`listen:` 段的读(块式、`tls:` 块、注释与空行、单行流式、没有这一段)、写(接在段尾不动下一个顶层键、没有段就整段建、`h2: false` 才写)、改地址(只换那一行、保留引号与行尾注释、流式改段里的值、没那条就抛、中文名)、`pendingListeners` 的四态、默认两条) |
| `cargo fmt --check` / `cargo clippy --all-targets -- -D warnings` / `cargo test` | 干净 / 0 / **239 passed / 0 failed**(表带 `addr` 没有新增单测,行为由 m3 那四条端到端钉住) |
| `tmp/m3_check.sh` | **358 passed / 0 failed**(+4:staged 的地址搬家 `applied:false`、点名 `listen \`web\``、`/status` 仍报真正开着的那两个 socket、而文件里已经是新地址) |
| 浏览器 | 上表六行都是实走;新建与改地址各写一次,`git diff` 逐行核过,测完还原 |

### 6.34 站点行两个入口:「编辑」开弹窗,「配置」进整屏(已执行)

一个口径:同一件事(改这条站点在文件里的那几行)给两个入口,但只许有一份实现。用户这一轮:「站点的编辑改成新建站点那种弹窗样式,另外再加一个配置操作用于直接编辑配置文件」,追问后钉死三句:「目前编辑页面改为"配置"这个选项点击后进入的页面」、「这个路由移动到"配置"选项,弹窗编辑放到新建的"编辑"按钮事件」、「这个"配置"是站点的操作列中的按钮,和导航栏中的配置没有关系」,最后收口:「意思就是不要动其它页面,只改动站点这个页面」。

**改了什么。** `web/src/components/SiteEditorCore.tsx`(新)把 `pages/SiteEditor.tsx` 的编辑内核整段搬出来:取原文、草稿、`POST /check/site`、diff 预览、`PUT /sites/{name}` + `If-Match`、412 的两条出路、`X-Orbweb-Note` 备注、错误定位。两个口子留给外壳:`extra(state)` 往卡片右上角塞东西(整屏页塞启停开关,拿得到 `etag` 与忙闲),`onDirtyChange` 告诉外壳有没有没写的改动。`SiteEditModal.tsx`(新)= Modal + 顶部 `Alert`(点名文件与条目、说清只替换这一条)+ 内核 + 底部一个按钮。`pages/SiteEditor.tsx` 缩成薄壳:启停开关 + 「改名或删站点得动整份文件」那句路标。`pages/Sites.tsx` 的操作列变成 编辑(开弹窗)/ 配置(`Link` 到 `/site/<名字>`)/ 复制 / 删除,列宽 150 → 190。

五个不那么显然的决定:

- **抽核,不复制。** 弹窗与整屏改的是同一块,校验时机、412 的两条出路、备注头、错误行号口径这些规则各写一遍必然分叉 —— 分叉的代价是同一个错在两个地方给出两种说法。所以只留一份实现,外壳只管壳。
- **`/site/:name` 这条路由一个字不动。** 它就是「配置」按钮的目标页,通知里「去编辑这一条」也还跳它;`meta.ts` 的标题、面包屑、`NewSiteModal`/`CopySiteModal` 的通知因此全不需要跟改(用户明确要求只动站点这一页,而它们本来就落在新形状上)。
- **弹窗底部只放一个按钮。** 内核自带「校验」「保存…」,Modal 再摆一个「校验并写入文件」就是同一件事两个入口,还会让人以为底部那个才是正式的那一次;新建站点弹窗能那么做是因为它没有内嵌按钮。
- **有草稿时底部按钮改字为「丢弃并关闭」。** 关掉一个装着没写东西的弹窗,不该让敲进去的 YAML 无声消失 —— 整屏那一屏有「放弃修改」这条明确的路,弹窗里那条路就是关闭按钮本身,那就把它写清楚。
- **开关的 ETag 现取。** 启停开关写的是文件,而编辑器那一侧可能刚被 412 换过版本,所以从 react-query 缓存里 `getQueryData(["site", name])` 现拿,而不是外壳自己存一份;备注也跟编辑器那一笔分开,两次写入两个理由。

实测(预览实例 `tmp/ui-preview.yaml`,浏览器里点出来的):

| 情形 | 实测 |
| --- | --- |
| 打开弹窗 | 标题 `编辑站点「preview-static」`,顶部 `改的是 tmp/ui-preview.yaml 里 preview-static 的那几行:注释与键顺序原样留着,校验通过才写,写完立刻生效、不用重启` + `改名、删条目、动别的东西请用「配置」那一屏或直接改整份文件;这个弹窗只替换这一条。`;卡片标题就是那个文件,按钮 `放弃修改 / 校验 / 保存… / 关闭`,编辑器 10 行原文 |
| 写一次 | 加一行注释 → 「未保存」出现、底部按钮变 `丢弃并关闭` → 校验通过 → 保存… → `再校验一次 / 返回编辑 / 确认写回` → 备注 `弹窗编辑实测` → 确认写回 → `git diff` 只有 `+    # 弹窗实测`;日志 `admin PUT /sites/preview-static: configuration 2 applied by \`orbweb\` note="弹窗编辑实测"`;写完「未保存」消失、按钮回到 `关闭` |
| 「配置」 | 进 `/ui/site/preview-app`,卡片标题当时是 `tmp/ui-preview.yaml`(6.35 里改成站点名,路径挪到编辑器那一行),右上角启停开关在;点它 → 确认框 `改的是定义它的那个文件里的 \`enabled:\` 那一行:立刻生效,不用重启。` + `停用之后,原来由它接的 Host 会落到别的站点上,没人认领就吃 404。` → `已停用「preview-app」`,回列表那一行开关灭掉(ETag 现取没吃 412) |
| 窄屏 390×844 | 弹窗 367 宽、编辑器 233 宽 14 行、`关闭` 点得到;它被居中到屏幕外一点是因为这个页面本身横向 563 宽(表格撑的),既有的「新建站点」弹窗在同一屏是 `width 374 / left 95`,一模一样 —— 既有行为,不是这次带来的(这一条下一节 6.35 里修掉了) |

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **187 passed / 0 failed**(没有新增单测:抽核没有新逻辑,`runCheck`/`save`/412 那套是原样搬家,行为由浏览器实走钉住) |
| `cargo build`(UI 内嵌进二进制) | 通过;Rust 侧一个字没动 |
| 浏览器 | 上表四行都是实走;两次写入(加注释、停用)各一次,`git diff` 逐行核过,测完 `git checkout tmp/ui-preview.yaml` + 重启预览实例还原 |

### 6.35 手机上站点页不许横向撑开(已执行)

一个口径:「窄屏那个表格别让它横向撑开,你自己检查手机端」。

**先量。** 390 视口下 `documentElement.scrollWidth` 是 **563**;`<table>` 实测 **538**,正好等于五个固定列宽之和(监听口 110 + 路由 70 + 证书 96 + 启用 72 + 操作 190),auto 列被挤到没有宽度;563 = 538 + 卡片左右内边距。页面被撑开之后,弹窗是相对**文档**而不是可视区居中的,于是 367 宽的弹窗被摆到 `left: 98` —— 手机上看着像被切掉一半,这不是弹窗自己的毛病,是页面宽度骗了它。

**改了什么。**

- 表格加 `scroll={{ x: "max-content" }}`:九列**全在**,要划的是表格(1028 宽)而不是页面 —— antd 把 `overflow-x: auto` 放在 `.ant-table-content` 那个框上,页面宽度因此不动(390 视口下 `documentElement.scrollWidth` 就是 390)。
- 编辑内核的卡片头:antd 卡片头是 `title` 让位、`extra` 不让的一行 flex,四个控件能把标题挤成 `preview-st`。于是标题放**站点名**,文件路径改到编辑器那一行去说(`只改 ui-preview.yaml 里这一条;其余行原样写回`,宽屏给全路径),窄屏再把控件整排挪到卡片正文顶部 —— 标题、控件、路径各占一整行,谁也不挤谁。

两个不那么显然的决定:

- **列一列都不藏。** 我先做的是窄屏只留 站点 / 启用 / 操作、其余折进站点那一格,理由是「手机上要横着划才够到启用与删除」;用户看了手机截图直接推翻:「手机端下的表格改成:展示所有列,可以左右横向滑动」。折回来更诚实 —— 列是配置文件里真有的东西,页面上少一列就少一个能核对的事实,而滑动是手机上最自然的手势。
- **卡片头那两处照改,而且断点用 `useAtLeast("md")`。** 表格之外还有两处被同一行 flex 挤掉字:站点页的「3 个站点」被 200 宽的过滤框挤成「3 个站」,编辑内核的标题被四个控件挤成 `preview-st`。断点判定用项目里既有的 `useAtLeast("md")` 而不是 antd 的 `responsive` 列属性 —— 后者首帧 `Grid.useBreakpoint` 返回空对象,桌面上会闪一帧缺列的表(它当初就是为了侧栏那一下写的)。

实测(预览实例,浏览器里点的;`isMobile: true, hasTouch: true`;「需要滑」= `.ant-table-content` 的 `scrollWidth - clientWidth`):

| 视口 | 页面 `scrollWidth` | 表里的列 | 表格宽 | 需要滑 |
| --- | --- | --- | --- | --- |
| 390×844 | **390**(改前 563) | 九列全在 | 1028 | 688 |
| 360×800 | **360** | 九列全在 | 1028 | 718 |
| 320×568 | **320** | 九列全在 | 1028 | 758 |
| 768×900 | 768 | 九列全在 | 1028 | 310 |
| 1440×900 | 1440 | 九列全在 | 1116 | **0**(没有滚动条,列自己铺满) |

手指划表格:`touchStart(300,560)` → 往左 6 次 `touchMove` → `touchEnd`,`scrollLeft` 从 0 到 225(划多少走多少,不是翻页);划到底 `启用` 开关与 编辑/配置/复制/删除 都进可视区(`left/right` 都在 0..390 内),点「编辑」弹窗照开,`left 12 / right 12` 居中。卡片头:站点页标题 `3 个站点` 不再被裁(`scrollWidth == 容器宽`),过滤框与「新建站点」在窄屏落到正文顶部;编辑内核标题 `preview-static` 不裁,控件那一排在正文顶部。

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **187 passed / 0 failed**(断点判定与表格滚动是渲染层的事,由浏览器实走钉住) |
| 浏览器 | 上表五行 + 手指划表 + 划到底点「编辑」都是实走;`cargo build` 只为把新前端嵌进二进制,Rust 侧一个字没动 |


### 6.36 表格的窄屏口径推到全部页面(已执行)

一个口径:「其它页面的表格手机端样式也改成和站点的表格一样」—— 不藏列、不折行,在自己的框里左右滑。

**改了什么。** 剩下那六个 `<Table>` 各加 `scroll={{ x: "max-content" }}`:`pages/Certs.tsx` 三张(已签发 / `planned` / `pending`)、`pages/Listeners.tsx`、`pages/Overview.tsx`(后端健康那张)、`pages/Upstreams.tsx` 两张(upstream 汇总 / 展开的后端)。加上站点页,七个表一口口径。
顺手修掉检查时撞见的另一处窄屏缺陷:`pages/Metrics.tsx` 两处卡片头(「响应延迟分位」「缓存命中率」)的 `<Space size={6}>` 加 `wrap` —— 卡片头是 `overflow: hidden` 的一行 flex,不 wrap 那句说明被裁掉半截,而且它在 hidden 容器里,连划都划不动。

实测(390×844,`isMobile`/`hasTouch`,八个页面逐个走):

| 页面 | 页面 `scrollWidth` | 表格需要滑 |
| --- | --- | --- |
| 概览 | 390 | 0(本来就放得下) |
| 站点 | 390 | 688 |
| 后端 | 390 | 199 |
| 监听口 | 390 | 497 |
| 证书 | 390 | 625 |
| 配置 / 日志 / 指标 | 390 | 无表格 |

「被裁掉」的元素一个都没有:遍历 `main *`,凡是比视口宽的就沿祖先找 `overflow-x`,落在 `auto` 的算能滑,落在 `hidden`/`clip` 之前没有落单的。两个附带结论:后端页那个 `127.0.0.1:18090` **不再折行**了(元素高 20 = 一行行高 19)—— 之前它被挤扁才折成两行,这条一直记在"已报告未修"里,这次顺带没了;回到 1440,四个表格页「需要滑」全是 0,桌面没有多出滚动条。

验证:`pnpm exec tsc -b` 0、`pnpm lint` 干净、`pnpm test` **187/0**、`pnpm build` + `cargo build` 通过(浏览器实走上表)。


### 6.37 「编辑」改成表单弹窗,整屏那一屏删掉(已执行)

用户口径三句话:删掉 `/ui/site/*` 这条路由;把现在「编辑」的事件挪到「配置」按钮上;「编辑」改成弹窗,内容是表单,把这条站点绑到和新建站点类似的 form 上,而不是直接编辑配置文件。

于是分工变成:**「编辑」= 表单弹窗(新),「配置」= 那几行 YAML 的弹窗(上一轮的「编辑」改名挪位),整屏那一屏和它的路由一起删**。

**改了什么。**

- `siteForm.ts`(新,315 行)+ `siteForm.test.ts`(新,18 项):表单值 ⇄ 条目文本的纯函数。`readSiteForm(block)` 读出 `server_names` / `listen` / 每条 location 的 `path` 与「回什么」;`applySiteForm(block, values)` 只重写**真的变了的行**。这与后端 `edit.rs` 是同一口径:按行区间替换,绝不"解析再序列化",否则注释与键顺序就没了。
- `SiteFormModal.tsx`(新):字段照 `NewSiteModal`(Host `Select mode=tags`、监听口多选 + 「同时挂 HTTPS」、前缀 `addonBefore="/"`、回什么三选一),多出一格「改哪一条 location」;写回走条目级 `POST /check/site` → `PUT /sites/{name}` + `If-Match` + `X-Orbweb-Note`,确认那一步直接复用 `DiffPreview`,所以 diff、412 两条出路、备注与「配置」逐字相同。
- `Sites.tsx`:「编辑」开表单弹窗,「配置」开 YAML 弹窗(标题改成「配置站点…」),站点名那一格也开表单(手机上划到行尾才够得着操作列);`NewSiteModal` / `CopySiteModal` 通知里的「去编辑这一条」从 `navigate("/site/…")` 改成 `onEdit(name)` 回调,由列表页开表单弹窗,点完把那条通知 `destroy` 掉。
- 删:`pages/SiteEditor.tsx`(94 行)、路由 `site/:name`、`meta.ts` 的 `SITE_EDIT` 与 `metaFor` 的前缀分支、`BasicLayout.tsx` 里给面包屑解站点名那 12 行、`SiteEditorCore` 的 `extra`/`EditorState`/`rows`(唯一调用者是那个页面)。
- 顺带:`NotFound.tsx` 那份手抄的地址清单改成从 `ROUTE_META` 现取(它还写着已删掉的 `/site/<名字>`,而 `/listeners`、`/logs`、`/metrics` 压根没列),按钮文案从「回站点列表」改成它真正去的「回概览」。

**不那么显然的几个决定。**

- **表单写回仍走 `PUT /sites/{name}`,不走 `PUT /config`**:前者按行区间替换,注释与键顺序留得住;后者是整份替换,表单不该碰整份。
- **站点名只读**:`PUT /sites/{name}` 要求正文里的 `name` 与路径一致(不一致 422),所以改名只能去「配置」,表单里那格灰着并写明原因。
- **多 location 一次只改一条**,并且明说:下拉把每条 `path:` 列出来,没选中的一个字不动。悄悄只改第一条是最坏的行为。
- **两种条目表单用不了**,弹窗里点名而不是给个空表:单行 flow 写法(`- {name: …}`)没有行可替换(启停接口在同一处也是这么拒绝的);没有 `locations:` 的条目没有前缀可改。
- `useWatch([])` 给的是**半份**对象(刚打开时字段还没落地),每个字段都得自己兜默认值 —— 少兜一个就在 `undefined.length` 上炸,这是本轮实测里唯一一个真崩溃。

实测(浏览器实走,1440 与 390×844):

| 动作 | 结果 |
| --- | --- |
| 改 Host(加 `www.demo.local`) | diff `+1 / −1`;`git diff` 只有 `server_names:` 那一行,条目上方的中文注释与 `listen:`/`index:`/`gzip:` 原样 |
| `preview-app` 选第 2 条 location,回什么换成静态目录 | `upstream: echo` → `root: "../conf/conf.d/htdocs"`,紧跟的 `cache:`(含其中注释)与 `response_headers:` 原样,第 1 条 `/down` 没动 |
| 写回前另一头 curl 写过一次(版本 1→2) | `有人在你读之后改过这份配置` + 后端原句 + `重新拉取(放弃我这份)` / `用我这份覆盖`;点前者后表单按文件重填 |
| 新建站点 → 通知「去编辑这一条」 | 通知消失(可见数 1→0),开的是表单弹窗并按那一块填好;随后删掉该站点,行数回到 3 |
| 直链 `/ui/site/demo-shop` | 404 那一屏,清单是从 `ROUTE_META` 现取的八条,按钮 `回概览` |
| 390×844 | 弹窗 374 宽左右各留 8,页面宽度 390,`.ant-modal-wrap` 可视 844 / 内容 1377 / 要划 533,划到底 `关闭` 与 `没有改动` 完整可点 |

验证:`cd web && pnpm exec tsc -b` 0、`pnpm lint` 干净、`pnpm test` **205/0**(基线 187 + 新增 18)、`pnpm build` + `cargo build` 通过;上表全部浏览器实走,`tmp/ui-preview.yaml` 测完 `git checkout` 还原。Rust 侧本轮没动。见 docs/09 的页面范围表(站点表单 / 站点配置两行)与验收。


### 6.38 日志页那一档不叫「错误日志」(已执行)

用户口径:「日志里的错误日志标签错误,改成系统日志」。

**改了什么。** `pages/Logs.tsx` 三处面向用户的文案:分段器那一档 `错误日志` → `系统日志`;站点筛选那句提示(「系统日志不分站点,所以选站点时只筛访问行」);断线丢行那句(「系统日志看 stderr(或 daemon 模式下的 `server.error_log`)」)。还有一处是检查时发现的同一句话:卡片底下那句计数 `(此刻:访问 0 行、错误 22 行)` → `系统 22 行`。

**为什么这个名字对。** 这一档背后是 `logger.rs` 收下并 `publish` 进环形缓冲的**全部**日志 —— `INFO`、`WARN`、`ERROR` 与慢请求的 `slow` 行都在里面(前台就是 stderr),`docs/07` 的日志接口一节写着 `slow` 行归 `error`。叫「错误日志」会让人以为只有出事才有内容,于是出事时才去看。**接口里的键名不动**:`GET /logs?kind=error` 与流的事件名 `error` 是契约(`tmp/logs_check.sh` 36 项按它验),改文案不改编法;`docs/07` 的端点表与 `docs/09` 的页面范围表各补一句「页面上这一档叫系统日志」。

实测(浏览器实走):分段器三段文案是 `访问日志 / 系统日志 / 两者`;点「系统日志」之后流里照旧出行(样本是 `[… INFO orbweb::pool] upstream \`echo\`: 1 backend(s)…`、`[… WARN pingora_load_balancing] Backend … becomes unhealthy`),站点筛选那一格按口径禁用;底下一句是 `orbweb 在内存里为每种日志留最近 500 行(此刻:访问 0 行、系统 22 行)。这条流从那里开始,更早的在日志文件里。` 前端 `tsc -b` 0、`pnpm lint` 干净、`pnpm test` 205/0、`pnpm build` + `cargo build` 通过。


### 6.39 访问日志那一行的时间挪到最前面(已执行)

用户口径一句:「日志里把访问日志的时间字段放到最前面」。

**改了什么。**`logging.rs::format_text` 先写 `[time]`,再写 `client - user`,后面照旧。落盘的一行:

```text
[26/Dec/2026:22:09:41 +0800] 127.0.0.1:64145 - - "GET /two HTTP/1.1" 200 10 "-" "curl/8.7.1" listener=web site=to-file location=/ upstream=- backend=- rt=0.000 ut=0.000 recv=0 attempts=0
```

**为什么这么改、代价在哪。**这是这一行唯一偏离 nginx `combined` 的地方,所以代价写清楚:拿 combined 解析器读它的脚本要跟着改(字段位置全变)。换来的是两件事:JSON 格式的第一个键本来就是 `time`,两种格式从此同一个口径;而日志文件是按时间读、`tail`、`sort` 的,时间打头之后 `cut -d' ' -f1-2` 与裸 `sort` 不用先算字段位置。查过没有外部消费者踩这条:部署机 上没有 logrotate 条目、没有 fail2ban、`/root` 下没有读 `access.log` 的脚本。**JSON 格式没动**(`time` 已经是第一个键)。管理页不解析这一行、原样渲染,所以前端只有 `useLogStream.test.ts` 的两处样例文本跟着换形状。

验证:`cargo test` **239/0**、`cargo clippy --all-targets -- -D warnings` 0、`bash tmp/logs_check.sh` **37/0`(重编之后落盘那一行才是上面这个形状;第一次跑的是旧二进制,那 37 项全是与顺序无关的子串断言,两种形状都绿)`、`cargo fmt` 干净;`docs/04` 的样例行与字段表按实测改过(`[time]` 提到表首)。


### 6.40 管理口默认改成公网 `0.0.0.0:18080`,并给公网口加一条「必须写 password」(已执行)

用户口径三句:「管理后台默认绑定公网」、「管理后台默认端口用18080」、以及在我把 `allow` 讲清楚之后的一句「按建议」(= 不删 `allow`,换成一条硬规则)。

**改了什么。**

- `AdminConfig::default().listen`:`127.0.0.1:8088` → **`0.0.0.0:18080`**;`DEFAULT_ALLOW`:`127.0.0.0/8` + `::1/128` → **`0.0.0.0/0` + `::/0`**。两个必须一起改:只把端口绑到公网而 `allow` 还是回环,那扇门看着开了其实推不动。
- `check` 新增一条 error:`listen` 不是回环地址(也不是 `unix:`)而 `password` 没写 → 拒。这是「减面」那条路 —— 公网口不许拿一个没人写过的生成密码去挡。回环口与 unix socket 不受限,照旧自动生成 24 位。
- `allow` **留着**。它是 `gate` 中间件(`admin.rs:994`,注册在 `:494`):看 TCP 对端地址(不看 XFF)、跑在鉴权**之前**、不在名单 → `403` 且**与有没有配密码回的一模一样**,所以扫端口的人连「后面有 API」都学不到;`/healthz`、`/readyz` 在门外,unix socket 整个跳过(那时文件权限 `0600` 就是它)。它不是防火墙(连接先完成,再给 403)、不是角色(6.26 之后只有一个账号)、也管不了 XFF 后面的真浏览器(那是 `real_ip_from`,而且它明确不动这道门)。删它的代价在 `docs/03`、`docs/05`、`docs/07`、`docs/09`、`conf/orbweb.yaml`、`tmp/m3_check.sh` 三处,而它换回来的是「公网绑定 + 只给某几个地址」这一件别处做不到的事。

**行为变化,对着已有部署说清。**显式写了 `listen: 0.0.0.0:…` 而没写 `allow` 的配置,以前等于「开着但谁都不理」,现在等于「开着并且真的答话」。兜住它的是新那条 error:公网口必须有写下来的密码。

实测(本机 `192.0.2.77` 打 `0.0.0.0:18080`):

| 配置 | `check` | 非回环地址打 `/status`(不带密码) | 启动行 `sources:` |
| --- | --- | --- | --- |
| `listen: 0.0.0.0:18080`,不写 `password` | **error**,退出码 1 | — | — |
| 同上 + `password: public-bind-pass-1` | valid,退出码 0 | `401 missing or wrong bearer token` | `0.0.0.0/0, ::/0` |
| `listen: 127.0.0.1:18080`,不写 `password` | valid(自动生成) | — | — |
| `listen: unix:…`,不写 `password` | valid | — | — |
| `allow: ["127.0.0.1/32"]` 时从 `192.0.2.77` 打 | — | `403 192.0.2.77 is not in \`server.admin.allow\`` | `127.0.0.1/32` |

验证:`cargo test` **239/0**、`cargo clippy --all-targets -- -D warnings` 0、`tmp/m3_check.sh` **362 passed / 0 failed**(含新增三项:公网口不写密码 → error、写了 → 0、回环口不写 → 0)。**上一笔里那句「全绿」是错的**:第一次跑是 **359 passed / 3 failed**,三项红在 `admin_cfg: command not found` —— 那一段被插在这个 helper 的定义之前(第 91 行),挪到 `m3-uds-allow` 那一项之后才真的绿;`tmp/*.yaml` 那批 fixture 的 admin 块全是 `127.0.0.1:*` 或 `unix:`,一条都不受新规则影响(逐个查过)。见 docs/03 的 `password`/`allow` 两行、docs/05 那条 bullet、docs/07 样例、docs/09 开头、`conf/orbweb.yaml` 的样例注释(那份样例还留着 6.26 删掉的 `token:`/`tokens:`,一并换成 `password:`)。

### 6.41 访问日志的时间改成 `2026-12-26 22:24:07 +0800`(已执行)

用户口径一句:「访问日志里面的时间日期格式改成中文习惯」。

**改了什么。**`logging.rs` 的 `TIME_LOCAL`(`%d/%b/%Y:%H:%M:%S %z`,nginx `$time_local`)换成 `TIME_STAMP` = `%Y-%m-%d %H:%M:%S %z`,常量名也跟着改,因为它已经不是 `$time_local` 了。落盘的一行:

```text
[2026-12-26 22:28:39 +0800] 127.0.0.1:50527 - - "GET /two HTTP/1.1" 200 10 "-" "curl/8.7.1" listener=web site=to-file location=/ upstream=- backend=- rt=0.000 ut=0.000 recv=0 attempts=0
```

**为什么这个形状。**`%b` 的月份名只有英文的(`Dec`),读的人要在脑子里换一次;年月日在前之后裸 `sort` 就能按时间排,`cut -d' ' -f1-3` 直接切出时间;JSON 格式的第一个键 `time` 是 RFC 3339,本来就是年月日在前,两种格式从此同一个口径。**时区偏移留着**(`+0800`),日志会跨机器读。6.39 里那行样例的时间形状已被本节取代。

验证:`cargo test` **239/0**(含那条按 `TIME_STAMP` 反解时间戳的断言)、`cargo clippy --all-targets -- -D warnings` 0、`bash tmp/logs_check.sh` **37/0**(上面那行就是它落盘的第一行,`head -1 tmp/logs-access.log` 取的)、`cd web && pnpm test` **205/0**(`useLogStream.test.ts` 的两处样例文本换成新形状);管理页不解析这一行,原样渲染。docs/04 的样例行与字段表按实测改过。


### 6.42 部署到部署机:日志的新形状 + 管理口默认上真机(已执行)

22:34-22:36,`b7beffd`(线上前一个是我 22:05 部署的 `0674010`,中间三个提交:访问日志那一行时间打头并改成年月日、补上漏掉的测试行、管理口默认公网 `0.0.0.0:18080` + 公网口必须写 `password`)。流程照 docs/05:`rsync` 源码(排除 `target`/`node_modules`/`tmp`/`.git`,带上先 `pnpm build` 过的 `web/dist`)→ 部署机 上 `cargo build --release --locked` **4m06s** → 产物 sha256 前缀 `bb40f12d6e6776fc` → `install -m 0755` + `mv -f` → 改配置 → 新二进制对线上配置 `check`:`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid` → docs/05:230-260 的两段交接。

**这次同时改的配置**(`/etc/orbweb/orbweb.yaml` 的 `server.admin`):`listen: 127.0.0.1:8088` → `listen: 0.0.0.0:18080`;新增 `allow: ["all"]`(缺省已经是任何来源,写出来是为了让配置自己说明白);顶上那句注释里的地址跟着改。`password:` 不动 —— 它是 48 位十六进制,新那条「公网口必须写 password」正是为它这种组合准备的。备份四份:`/usr/local/bin/orbweb.prev-20261226-1256`、`.prev-20261226-2205`、`/root/orbweb.yaml.bak-20261226-2205`、`.bak-20261226-2236`。

交接实测(整段期间每 200ms 打一对请求:`http://127.0.0.1/` 带 `Host: www.backrun.cn`,加 `https://www.backrun.cn/` 用 `--resolve` 钉本机):

| 读数 | 结果 |
| --- | --- |
| 交接期间的请求 | **142 次,0 次不寻常**(`plain=301` 142 次 = backrun 的 http→https 跳转,寻常;`tls=200` 142 次;`000` 才算不寻常)。日志在部署机 `/tmp/deploy-probe2.log` |
| 时间线 | 22:34:59 接棒进程起来 → 22:35:03 `systemctl kill -s QUIT` → 22:35:27 交回 systemd → 22:35:32 `admin api on http://0.0.0.0:18080 (account orbweb, bearer password required, password from server.admin.password; sources: 0.0.0.0/0, ::/0; page at /ui/)` |
| `bind_waiting` | 第四次在真机出现:`admin: 0.0.0.0:18080 is still held (Address already in use); waiting up to 20s`,4 秒后拿到 —— 管理口不在 fd 交接名单里,只能等旧进程松手 |
| 归位核对 | `MainPID` = pid 文件 = **3173689**;80 / 443 / 18080 同一个 pid;`pgrep -a orbweb` 只剩这一个;drop-in 已删,unit 的 `ExecStart` 回原样 |

线上落盘的访问行(`tail -1 /var/log/orbweb/access.log`):

```text
[2026-12-26 22:35:37 +0800] 127.0.0.1:33454 - - "GET / HTTP/1.1" 301 12 "-" "curl/8.5.0" listener=web site=backrun-http location=/ upstream=- backend=- rt=0.000 ut=0.000 recv=0 attempts=0
```

复查:`/status` `version 1`、`uptime 71`、`sites 8`、`fallback: None`;`/certs` 六张、`sni_unmatched 0`、`pending {}`;`/healthz` 200;`/ui/` 200 / 1310 B。
**管理页从公网还进不来,原因不在这台机器。**`0.0.0.0:18080` 确实在听(部署机 本机 `/healthz`、`/status`、`/certs`、`/sites` 全 200),但 `nc -z 203.0.113.145 18080` 从外面不通,而**同一个 IP 的 80 与 443 通** —— `backrun.cn` 就解析到这个地址,所以它是真的公网入口,挡的是云安全组(机器上 `iptables -S INPUT` 是 `-P INPUT ACCEPT` 无规则)。放开 18080 之前用隧道:`ssh -L 18080:127.0.0.1:18080 部署机` 然后开 `http://127.0.0.1:18080/ui/`(实测隧道里页面 200 / 1310 B,带密码打 `/sites` 出数据)。待观察那条不变:`book.rust-doc.com` 约 12-28 进续期窗口。

**22:47 补:安全组放开 18080,从公网验过。**`nc -z 203.0.113.145 18080` 通;`/healthz` 200、`/ui/` 200 / 1310 B、`/status` 不带密码 `401 missing or wrong bearer token`、错密码 `401`、带密码 `200`(`version 1`、`sites 8`、`fallback: None`);`POST /login` 从公网换到会话 cookie,`/whoami` 的 `address` 是 `171.40.212.14`(这台验证机的公网出口)—— 这就是 `allow: ["all"]` 放行公网对端的凭据,系统日志里对应两行 `admin: \`orbweb\` logged in from 171.40.212.14 (session for 86400s)`。浏览器(Chromium)从公网打开 `http://203.0.113.145:18080/ui/` 登录进概览:8 站点 / 2 监听口 / 三个后端 `1/1 可用` / 六张证最短 `剩 32d 7h`(`book.rust-doc.com`,续期窗口 30 天,约 12-28 真续)。80 与 443 没回归:`www.backrun.cn`、`backrun.cn` 都 200 / `http/2`。**代价写明白**:这个口现在对全网开着,而且是明文 HTTP —— 密码与页面上每一行配置都在网上裸走;要收窄就改 `allow`(它缺省已经是 `all`),或者照 docs/09 把它挂到一个 TLS 站点后面。


### 6.43 管理口的根路径 307 到 `/ui/`(已执行)

用户从公网打开 `http://203.0.113.145:18080/` 拿到 404,问「是不是前端资源没有配置」。不是:资源在 `/ui/` 下好好的(`/ui/` 200 / 1310 B,`/ui/assets/index-CWJdRxb1.js` 引得到),只是**根路径从来没注册过路由**。

为什么不干脆把页面挂在 `/` —— 三处硬编码在 `/ui` 上:`web/vite.config.ts:30` 的 `base: "/ui/"`(所以产物 `web/dist/index.html` 里引的就是 `/ui/assets/…`)、`web/src/router/index.tsx:59` 的 `basename: "/ui"`、以及同一个 admin 路由器的根上挂着 **25 条** API 路由(`/status`、`/sites`、`/logs`、`/login`、`/healthz`…)。挂在根上要同时换 base(等于第二种构建口径)、换 basename、再在根上加一个 catch-all;那个 catch-all 必须排在 25 条 API 之后,以后每加一条 API 都得记得这个顺序,漏一条的后果是 `GET /statu` 这种拼错的路径返回 **200 + 一坨 HTML** 而不是 JSON 404。一条路由换掉这三件事。

- `src/admin.rs:489`:`.route("/", get(|| async { Redirect::temporary("/ui/") }))`,写在 `page` 那个 `if state.ui` 分支里 —— `ui: false` 时它也不注册,根路径仍是 404,因为没有页面可送。
- **307 而不是 301**:`ui: false` 只是配置里的一行,缓存死的永久跳转会把浏览器一直送到一个已经不存在的页面。
- `/ui`(不带斜杠)本来就 200,`/ui/{*path}` 接得住,不需要跳。

验证:`cargo test` 239/0、clippy 0、`tmp/m3_check.sh` **362 passed / 0 failed**(新增 `the bare root points at the page`:有页面时断言 307 + `location: /ui/`,`ui: false` 那一段仍断言 404)。本机 `curl -D -` 原文:

```text
HTTP/1.1 307 Temporary Redirect
location: /ui/
server: orbweb
```

部署:22:56-22:57 上部署机(产物 sha256 前缀 `e63ad34197f5c770`,构建 3m46s),交接期间探针 **147 次、0 次不寻常**,`MainPID` = pid 文件 = **3176459**,80/443/18080 同一个 pid,`pgrep` 只剩一个。公网实测:`/` → `307` + `location: /ui/`,`curl -L` 最终 `200 / 1310 B` 落在 `/ui/`;`/ui/` 200、`/healthz` 200、`/status` 无密码 401 / 带密码 200;`www.backrun.cn`、`backrun.cn` 都 200。浏览器直接敲 `http://203.0.113.145:18080/` 落在登录屏(进程刚重启,内存里的会话没了,正是该有的样子)。


### 6.44 删掉 `admin-account.txt`,账号名进配置(已执行)

先量:用户问「部署机 中的密码存放到了哪里」。查清是**一处**——`/etc/orbweb/orbweb.yaml` 第 36 行 `password: "<前缀隐去>"`,`-rw-r----- orbweb:orbweb`;快照 `orbweb.yaml.last-good/orbweb.yaml` 同样 0640(目录 755 但文件挡住了读),`conf.d/` 里没有口令;`journalctl -u orbweb -b | grep -c <口令前缀>` = **0**,明文从不进日志。而 `admin-account.txt` 在部署机 上**根本不存在**——口令是写死的,那个文件只在「没写 `password` 且真跑起来」时才生成。于是用户拍板:「那就移除admin-account.txt这个功能」「直接放入配置文件就行,管理员用户名也加入配置文件」。

- **新键 `server.admin.account`**(默认 `orbweb`):`check` 查形状(1-64 个 `A-Za-z0-9._+-@`、不许空格),不对 → error `server.admin: \`account\` \`two words\` is not an account name; use 1-64 characters of \`A-Za-z0-9._+-@\`, no spaces`,空串同样(否则登录屏就在对一个空名字要密码)。它是标签不是凭据:进启动行、`/whoami` 的 `name`、`POST /login` 的 `name`、登录日志与审计。
- **`src/account.rs` 从 512 行删到 216 行**:`read`/`store`/`write`(临时名 + `create_new` + `0600` + rename + 目录 `sync_all`)、`Origin::Reused`/`Created`、`Resolved.account` 全去;`resolve(account, pinned)` 只剩 `Config` / `Generated` / `Ephemeral{系统随机数不可用}`。生成的口令那句换成 `管理员账号 <account>,密码 <口令>(随机的 24 位,只活到这个进程重启;要固定就写 server.admin.password)`,启动行那半句换成 `password generated for this process, not written down`。
- **`PUT /account` 一起删**(路由、`put_account`、`AccountBody`):名字与密码同为配置,不留「运行时改了、重启又回去」的第三种状态;认 `X-Orbweb-Note` 的写端点从十个变九个。前端 `putAccount`/`AccountResult` 删掉,顶栏那个绿标签变只读 + tooltip(改名 = 改那一行再重启)。
- **代价**:没写 `password` 的机器每次重启(含 `--upgrade`)换一个口令,浏览器每次重新登录;改名要重启。6.40 那条 error 已经逼着非回环绑定写 `password`,所以受影响的只有回环口与 unix socket。

验证:`tmp/m3_check.sh` **347 passed / 0 failed** —— 那段整个重写成 18 项:`check` 之后目录里只有 `orbweb.yaml`、控制台整词打印生成的口令、启动行说「not written down」、目录里不出现凭据文件、打印的那个能进而猜的 401、**重启后新口令进得来而旧口令 401**(持久化没了的直接后果)、`PUT /account` → 404、`account: deploy-bot` 时启动行/`/whoami`/`POST /login`/登录日志全跟着叫那个名、带空格与空串 → error、`ops.admin` 接受。`cargo test` **237/0**(账号那 8 项换成 6 项:生成的口令整词进控制台、两次 `resolve` 不同、配置里的口令赢、`password: ""` 按生成处理、控制台叫配置里的名字、字母表形状)、clippy 0、`pnpm exec tsc -b` + `pnpm lint` + `pnpm test` **205/0** 全绿。文档:docs/03 新增 `account` 行并重写 `password` 行与样例注释、docs/05 那一节整段重写(标题改成「密码与账号名从哪来,怎么换」)、docs/07 鉴权段重写(来源表从 6 行收到 3 行、`/account` 行删掉、`unknown field` 那串加上 `account`)、docs/09 顶栏只读、docs/11、`conf/orbweb.yaml`。


### 6.45 `101` 不再进 `slow`,那一行也只剩一个时间戳(已执行)

用户贴了两行线上日志要分析。

**握手失败那行不是故障**:有人对 443 说明文 HTTP,pingora 用 `tlsany_meth` 探第一个记录头,读到的是 HTTP 方法名 → OpenSSL `0A00009C … tls_validate_record_header:http request`,连接死在还没有任何 HTTP 请求之前(所以访问日志没有行、没有 4xx、`/metrics` 也没有对应计数)。今天 0 点起 443 上共 **716 条**,按原因:`unexpected eof` 228(连上就关)、`no shared cipher` 69、`no suitable signature algorithm` 46、**`http request` 43**(贴出来的那种)、`unsupported protocol` 36、`wrong version number` 28。来源集中在几台扫描机(`212.19.29.105` 一家反复来,而它在访问日志里还有 135 行正常 HTTP;当天访问日志共 5869 行)。结论:公网 443 的背景辐射,别当告警(它是 pingora 的 `pingora_core::services::listening` target);要数它得加握手失败计数器,现在没有。

**`slow` 那行是真问题**:`"GET /api/room/join/…" 101 … rt=1.025 ut=0.000 attempts=1` —— 101 是 WebSocket 握手成功,`rt` 量的是**升级后连接的寿命**不是延迟。判定在 `src/proxy.rs:1137` 只比 `total_ms >= server.access_log.slow`(线上 `slow: 500ms`),分不清「这笔慢」与「这条活得久」。当天**全部 3 条 `slow` 都是 101**(rt=1.025 / 116.288 / 148.872),真慢请求 0 条,信噪比为零;而指标那边早就把它单独归类了(`StatusClass::Upgrade` → `status_class="upgrade"`,`src/metrics.rs:95`)。

- `src/proxy.rs:1142` 的判定加上 `&& status != 101`。
- 顺带修掉今天换时间格式留下的重复:那一行原来长这样 `[2026-12-26T23:09:27+08:00 WARN  slow] [2026-12-26 23:09:27 +0800] …`,同一秒两种形状写两遍。前缀在 `src/logger.rs`(不是 pingora 写的),现在抽成 `prefix(target, level)`,`slow` 这个 target 不带前缀时钟,只剩 `[WARN  slow]`,时间由被复读的那一行自己带;别的目标照旧 `[时间 等级 target]`,`tmp/*.sh` 里那些 grep 不受影响。
- 没动的:流式 200(`text/event-stream` 的 `rt` 同样是寿命)—— 要先有「这次是流式」的信号,不像 101 一眼可判。

验证:`tmp/logs_check.sh` **39 passed / 0 failed**(新增两条:`slow` 行的前缀是 `[WARN  slow] [20…`、整行只有一个时间戳);`tmp/ws_check.sh` **45 passed / 0 failed**(`tmp/ws.yaml` 的 `access_log` 加 `slow: 300ms`,让夹具里每条隧道都超过它,断言没有任何 101 进 `slow`;正向那一半「普通慢请求照样告警」本来就在那条 `GET /slow` 上);`cargo test` **237/0**(新增 `the_slow_prefix_leaves_the_time_to_the_line_it_repeats`)、clippy 0、`tmp/m3_check.sh` 同轮 **347/0**。docs/04 的「落地与 `slow`」那节写了为什么除外、以及前缀只剩等级与 target。
部署:23:27-23:33 上部署机,这一版把 6.44 与 6.45 一起带上去(产物 sha256 前缀 `a8cad07de69aaf5d`,构建 3m48s)。配置顺手加了 `account: "orbweb"`(值就是默认值,写出来是为了让「账号名从哪来」在文件里看得见),`sed -i` 之后补 `chown orbweb:orbweb` + `chmod 640`,`orbweb check` 通过。交接期间探针 **273 次、全部 `301 200`、0 次不寻常**;`MainPID` = pid 文件 = **3179303**,80/443/18080 同一个 pid,`pgrep` 只剩一个。公网实测:`/` → 307 + `location: /ui/`,`-L` 落 `200 / 1304 B`;`PUT /account` → **404**;`/whoami` 的 `name` = `orbweb`;公网 `POST /login` → 200,cookie 之后 `/whoami` 是 `via: session`;启动行 `管理员账号 orbweb,密码来自配置 server.admin.password`。**真 101 的验证**:23:33:52 与 23:34:59 两条 Chrome 的房间 WS(`rt=60.450` / `60.386`,阈值 500ms 的 120 倍)之后,`journalctl -u orbweb | grep -c "WARN  slow"` 仍是交接前的 50 —— 旧二进制上这两条都会是告警。备份 `/usr/local/bin/orbweb.prev-20261226-2330`、`/root/orbweb.yaml.bak-20261226-2330`。

### 6.46 配置页的保存带上 `X-Orbweb-Stage`,那个 409 没了(已执行)

先在预览实例上复现,拿到两边的原文。同一份候选(在 `upstreams:` 里加一个后端):

```text
不带这个头  409 {"error":"upstream `probe-structural` (added) changed; apply with `orbweb run --upgrade` (a reload applies sites, backend membership and per-upstream options)"}   文件一个字不动
带 X-Orbweb-Stage: 1  200 {"applied":false,"ok":true,"restart_required":true,"sites_after":6,"sites_before":6,"structural":["upstream `probe-structural` (added)"],"version":2}
```

配置页编辑的就是**入口文件的原文**,在 `upstreams:` 里加后端是最寻常的编辑之一,而 409 在那里没有出路 —— 页面不能对着用户自己改出来的原文回一句「去编辑文件」。`docs/07` 原来写的是「配置页的保存不带,那里要的是严格契约」,现在改成也带,严格性改由响应保住。

- `web/src/pages/Config.tsx` 的 `save()` 带上 `stage: true`,并补 `applied === false` 那一支:把 `structural` 里后端的原话点名出来 + 说清要 `orbweb run --upgrade`,不含糊成「已生效」。编辑器下面那句「保存 = 整份替换 + 应用」也换成两条腿都说清的写法。附带好处:已经有一个没应用的结构改动时(等待窗口里),这一页还能继续写,不再条条吃 409。
- **顺带查出一个一直在打的问号**:那条成功消息显示「站点 ? → ?」。不是这次引入的 —— `ApplyResult.sites_before/after` 在 `web/src/api/types.ts` 里声明成 `string[]`,后端发的是**条数**(`src/admin.rs:1315`、`src/reload.rs:259` 都是 `usize`),`.length` 落在数字上是 `undefined`。类型改成 `number`、消息直接用数,docs/07 那两处的 `…` 换成实测原文并写明是条数。

验证(浏览器里三条路各走一遍):加一行注释 → 「已写回并应用:站点 6 → 6」;加一个后端 → 「已写回 tmp/ui-preview.yaml,但这些热加载接不动,要 `orbweb run --upgrade`:upstream `probe-ui` (added)」,并且文件里真多了一项(不带这个头就是 409,一个字都不会写进去)、`GET /sites` 的 `pending_upstreams` 报出 `probe-ui`;再把它删掉 → 「已写回并应用:站点 6 → 6」(删掉之后与已应用那份已无结构差,所以是应用)。`pnpm exec tsc -b`、`pnpm lint` 干净,`pnpm test` 205/0。


### 6.47 `/status` 报出协议,监听口页与后端页各加一列并且都能改(已执行)

两件小事:①`/status` 说得出每个口与每个后端组讲的协议,两页各显示一列;②`listen.<id>.tls.h2` 与 `upstreams.<name>.h2` 在页面上能设。做之前先把协议这件事的边界量清楚,写进 [04-features.md](docs/04-features.md) 的「协议:一个口对外讲什么,对内讲什么」。

**协议不是站点能决定的。** ALPN 写在 ClientHello 里,早于按 SNI 找站点(`src/main.rs` 的 `AlpnPicker::select(ssl, offered, h2)` 手里只有 SSL 连接),所以同一个 TLS 口上所有站点共用一次协商结果 —— 「这个站点只走 h1」只能靠给它一个自己的 `tls.h2: false` 的口来表达。实测:TLS 口 `--http2` → `HTTP/2`、`--http1.1` → `HTTP/1.1`;明文口 `--http2-prior-knowledge` → `HTTP/2`、普通 → `HTTP/1.1`,**两种都收且没有开关**。所以 `/status.listeners[].h2` 用 bool 而不是 null:明文口固定 `false`,那个「h1 与 h2c 都收」的第三态由页面从 `tls:false` 推出来显示成 `h1 + h2c`。

**后端侧顺带补 `tls`。** ALPN 是 TLS 的一部分,`upstreams.<name>.h2: true` 配在明文后端上不改任何行为;只报 `h2` 页面就没法诚实提示这一点,所以 `UpstreamStatus` 一次加两个字段。后端侧也没有 h2c 客户端 —— 内网想省 TLS 握手又要多路复用现在做不到,这是真缺口。`grep -c quinn Cargo.lock` = 0,没有 HTTP/3。

- Rust:`UpstreamStatus` 加 `tls`/`h2`;`ReloadableTable` 加 `h2`,`Applier::listeners()` 变 5 元组 `(id, addr, sites, tls, h2)`;`/status` 两处 JSON 各多两个键。`tls.h2` 在结构指纹里(`{:?}` 整个 `Option<TlsConfig>`),所以它跟着 `listen[]` 一起算结构性 —— 页面写完要 `--upgrade`,这话没说错。
- 前端:`setListenH2`(块式换/插 `h2:`,单行流式 `tls: {…}` 换那一段里的字段,明文口抛错)、`setUpstreamH2`(改一个后端组的 `h2`,插在条目末行之后)、`protocolOf`;两页各加一列与一个「改协议」弹窗,新建监听口的表单多一个只在勾了 TLS 时出的 h2 开关。顺带让 `parseFlow` 能读里层的 `tls: {…}` —— 不然自己写完就读不出那是个 TLS 口。

验证:`cargo fmt`/`build`/`test` **237 passed / 0 failed**、clippy 0;`tsc -b`/`lint` 干净、web 测试 **214 passed / 0 failed**(新增 9 条);`tmp/m3_check.sh` **350 passed / 0 failed**(新增 3 条:明文口的 `h2`、TLS 口的 `tls && h2`、明文后端的 `tls/h2` 是 `false/false`);`pnpm build` 之后 `cargo build`,浏览器实测:明文口的「改协议」按钮 disabled,TLS 口写入只动 `h2:` 那一行(`git diff` 就一行)且通知说「在听的还是 h2 + h1 —— ALPN 写在 TLS 握手里」,后端写入后表格变成 warning 标签。

部署:00:27-00:28 上部署机,产物 sha256 前缀 `6a9cd4f623e01076`(构建 4m06s),备份 `orbweb.prev-20261227-0027`。这一版把 6.46 的配置页修复一起带上去(线上页面 bundle 与本机 `dist` 同为 `orbweb-B63xrWKi.js`)。探针这次**把管理口也放进去**:`80` 131 次全 `301`、`443` 119 次全 `200`、`18080` 130 次 `200` + **1 次 `000`** —— 日志里 `admin: 0.0.0.0:18080 is still held (Address already in use)`,新进程在旧进程松手前 bind 不上管理口,等到了为止;也就是说交接期间管理口有一个约 200ms 的空窗,业务口没有。归位三核对通过:`MainPID` = pid 文件 = **3184305**,80/443/18080 同一个 pid,只剩这一个进程。公网复验:`/status` 报出 `web tls:false h2:false` / `web-tls tls:true h2:true`,三个后端组 `tls:false h2:false`,`/` → 301 → `https://www.backrun.cn/`。

### 6.48 流量攻击面核查:实测四类攻击 + 对照 nginx 历史漏洞(已执行)

用户要的是「慢请求 / 超大头 / 超大体 / 放大这四类能不能防、有没有默认参数、对照 nginx 还缺什么」。结论写进 [04-features.md](docs/04-features.md) 的「抗流量攻击:默认值、实测边界与方案」,[11-roadmap.md](docs/11-roadmap.md) 的已知限制补了四行。

**实测(本地预览实例,`tmp/ui-preview.yaml`)**:

| 项 | 数字 |
| --- | --- |
| h1 头数量 | 253 个客户端头通过,254 个 → `400` + `Connection: close`(pingora `MAX_HEADERS = 256`) |
| h1 头大小 | 700 KiB 通过,2 MiB 连接被断(`MAX_HEADER_SIZE = 1048575`,只拦第二次读) |
| h2 头 | 40 KiB 单头 200;3000 个小头(78 KiB)→ `431`;100 KiB 单头 → 整条连接 GOAWAY(解码后 64 KiB) |
| 请求体 | `max_body_size: 1m` 时 2 MiB 带 `Content-Length` → `413`(空 body);同一份 chunked → 200;默认 `None` = 不限,8 MiB 直过且内存不涨 |
| 慢请求头 | 每 2 秒挤一个合法字节,60 秒不写完:连接还开着,服务端零反应 |
| 空闲连接 | 一个完整请求之后空闲 100 秒不关(6.15/6.17 那轮已经记过,这次是复验) |
| Rapid Reset | 4 条连接打出 775,000 条流 / 6 秒(12.9 万流每秒),RSS 40,048 → 40,928 KiB,四条连接全被 `h2::proto::streams::recv: remotely-reset pending-accept streams reached limit (20)` 切断 |
| 放大 | 404 = 151 B 响应头 + 0 B body(请求 36 B) |
| 解析边界 | 五种畸形 `Range`(`-1-`、`0-99999999999999999999`、`5-3`、`-99999999999999`、多区间)全安全;`Content-Length` + `Transfer-Encoding` 同时出现时转发丢掉 `Content-Length`(后端只看到 TE),但 `chunked, chunked` 与重复 `chunked` 照收 |

**三条前提被原文纠正**(子代理逐条读了 nginx.org 的 CHANGES 与 CVE 原文):nginx 的 HTTP/2 是**自研实现**,不是 nghttp2;**CVE-2019-2063 是 Android libxaac 的洞**,与 nginx 无关;**CVE-2020-12440 已被 MITRE REJECT**。2019 那批的别名也与我原来记的不同:9511 Data Dribble、9512 Ping Flood、9513 Resource Loop、9514 Reset Flood、9515 Settings Flood、9516 0-Length Headers Leak、9517 Internal Data Buffering、9518 Empty Frame Flooding,nginx 只认领 9511/9513/9516。另一条有用的对照:**头数量上限 nginx 到 1.29.8(2026-04)才有**(`max_headers 1000`),我们卡在 253,是比它紧的一侧。

**方案分三档**(性能代价写在文档里):①已在层的:按年龄收连接**已经做了**(`server.keepalive_time`,年龄取自 L4 digest 的 `established_ts`,不记账不起定时器),还缺的是 chunked 的流式累计上限(`request_body_filter` 里每块一次 `u64` 加法,1 GiB/s 约 0.3 ms/s CPU)与把 h2 限额接出来(`h2_options` 是公开字段,握手期写一次 SETTINGS);②要往 pingora 提的:请求头读超时、下游写超时、h1 空闲超时、h1 的头大小与数量(四处都没留钩子);③拍板项见下。核心判断写进文档了:**慢客户端吃的是内存和 fd 不是 CPU,所以「上限」比「超时」更值** —— 一条慢慢发头的连接最坏能把解析缓冲撑到 1 MiB,1 万条就是 GB 级,而四个定时器换来的只是把时间拉长。

**已定:`limits` 保持默认不限制**,不给它塞默认值(理由三条写进 04 与待决策表:行为变化会误伤合法重客户端且表现是 503、nginx 的 `limit_req`/`limit_conn` 默认也关、要限按站点显式配一句就够)。

没测的:后端畸形响应(nginx 历史上 CVE-2012-1180 / CVE-2013-2070 都在这一格),要补就是拿一个会乱写的后端对 `tmp/m3_check.sh` 加一段。

### 6.49 `max_body_size` 也管 chunked,顺带把自找的 413 请出错误日志(已执行)

6.48 留下的那条缺口,拍板按 nginx 语义做:让 `max_body_size` 也管没声明长度的请求体,而不是新加一个键。

**做法**:`request_filter` 里原来那段「只比 `Content-Length`」变成三分支 —— 声明了且超限就照旧立刻 413;声明了且没超限不计数(剩下的由分帧保证:h1 的分帧、h2 的 `content-length` 校验);**没声明长度**就把上限挂到 `Ctx.body_cap`,`request_body_filter` 每块累加一个 `u64`,越过就 `Error::new(HTTPStatus(413))` 并 `set_retry(false)`(换一台后端只会再收一遍同样的身体)。没配上限的位置 `body_cap` 是 0,函数第一行就返回,连加法都不做。不缓冲、不起定时器,`1 GiB/s` 的 body 按 16 KiB 一块是 6.5 万块/秒,约 0.3 ms/s CPU。

**实测**(`tmp/m2_check.sh` 新增 13 条断言,322 通过 / 0 失败):

| 形状 | 结果 |
| --- | --- |
| h1 chunked 2000 B,上限 1k | 413,`Server: orbweb`,访问日志 `"status":413` |
| h1 chunked 500 B / 900 B | 200,后端报 `body_bytes: 900`(原样到,不少不重) |
| h1 `max_body_size: 0` 解除上限的位置,chunked 2000 B | 200 |
| h2 无 `content-length` 2000 B | 413 |
| h2 无长度 900 B | 200,`body_bytes: 900` |
| h2 声明 `content-length: 2000`(用文件,curl 才会写长度) | 413 |
| h2 单条流上灌 8 MiB 无长度身体 | 该流 413;**同一条连接紧接着的 GET 照常 200,没有 GOAWAY,客户端无流错误** |

h2 那一格是用户追问的:chunked 是 h1 的框架,h2 上「没声明长度」就是不带 `content-length`,量的换成 DATA 帧,同一个计数器。断法也不同:h1 断在中间要关连接(半截身体还挂在读缓冲里),h2 是流级别的断,别的流不受牵连 —— 这是实测出来的,不是推的。

**顺带**:这个 413 原来会在错误日志里留一行 `ERROR Fail to proxy: HTTPStatus ...`(pingora 的 `suppress_error_log` 默认 false)。被拒的客户端每被拒一次白拿一行 ERROR,日志就成了攻击者填的第二样东西。实现了 `suppress_error_log`:只放过**来源不是后端**的 4xx/5xx。另一处抛 `HTTPStatus` 的是 `next_upstream.statuses`(后端回了 502,丢掉换一台),来源是后端,照旧进日志。m2 里加了前后行数对比的断言。

**测试脚手架的两处修正**(都是脚手架的问题,不是产品的):①`tmp/echo.py` 原来只按 `Content-Length` 读体,chunked 的身体留在 socket 上,**把这条复用的后端连接的下一个请求打成 501**(请求行读成了身体字节)—— 现在每条路由都把身体抽干(h1 chunked 自己解帧,含 trailer),并把读到的字节数报成 `body_bytes`,于是「上限没有吃字节」这种话有得断;②访问日志一秒 flush 一次,断言前得等那一下。

部署:01:41-01:46 上部署机,产物 sha256 前缀 `497ee66ea42a6400`(部署机 上 `cargo build --release --locked` 3m59s),备份 `/usr/local/bin/orbweb.prev-20261227-0145`。新二进制先对线上配置跑 `check`(8 站点 / 3 后端组 / 2 监听口,valid)再换。归位三核对通过:`MainPID` = pid 文件 = **3189261**,80/443/18080 同一个 pid,最后只剩这一个进程(接棒的手工进程 01:46:10 排空退出,交接后约 20 秒),drop-in 已删。交接期间公网探针:80 **114 次全 301**、443 **113 次全 200**、18080 111 次 401 + **2 次 `000`** —— 管理口的交接空窗第二次复现(6.47 那次是 1 次),业务口两次都是零掉。公网复验:80 → `301 https://backrun.cn/`、443 → 200、`/status` 登录后 200 并报出 `web tls:false h2:false` / `web-tls tls:true h2:true` 与三个后端组的 `tls/h2`,页面 bundle 与本机 dist 同为 `orbweb-B63xrWKi.js`。**线上没有任何站点配 `max_body_size`**,所以这次的行为变化面是零(今天的 413 基线也是 0)。

**记一笔待查**:`tmp/m2.yaml` 的 `tls` 监听口自己带了证,但 SNI 写 `body.test`(一个没有自己证书、却和带证站点共用这个口的名字)握手直接失败(`sslv3 alert handshake failure`),写 `tls.test` 正常;本机预览实例(整个配置里没有一张站点证)同样的口服务 `demo.local` 正常。看起来是「证库里一旦有按名字的证,没证的名字就不落到监听口那张默认证上」。与本次改动无关,没动代码,回头单独看。

## 7. 验证方案

- [x] 前端:`cd web && pnpm test` 214 项(diff 计算、新建站点的 YAML 骨架、主题、查询状态、日志流的帧解析与续传、`/metrics` 文本的解析与差分/分位、折线图的坐标几何与渲染、CSRF cookie 的读取与写请求的注入、写请求的 `X-Orbweb-Note` 备注头、`listen:` 段的读/加/改地址与「文件里写的 vs 在听的」差值),`pnpm lint` 与 `pnpm build` 干净
- [x] 单元:`cargo test` 255 项(Linux 上 256;备注的 percent-decode 与压平换行与按字符截断;管理口在旧进程松手前 bind 不上时要等到 deadline、没人松手就放弃、等待期间被 stop 就结束;会话表:签发与解析、空闲滑动与绝对上限、撤销、上限淘汰;登录失败计数:分钟窗口、成功清零、超限后连对的 token 也等;静态回退只试一次、真实文件不被顶替、落盘的文件不被回落答案盖住、location 优先级、`server_name` 匹配、CIDR 判定、`real_ip_from` 的 XFF 链判定、配置解析与默认值、限速令牌桶、日志行与 `RUST_LOG` 指令解析、缓存准入与淘汰、Prometheus 渲染与直方图累积、条目级 YAML 编辑、日志环形缓冲的溢出与按 id 续传、静态路径解析与响应头排版的 1 秒缓存(软链接换向的窗口、文件改写后校验符立刻跟着变、新建文件立刻可见)、请求路径归一化(重复斜杠、`%2f`、点段都落在被守卫的那条前缀上;已经归一化的请求原样不动;解码与重新转义互逆)、TLS 握手回调的先后(TLS 1.3 先 ALPN 后证书回调,TLS 1.2 相反 —— 证书选择按这个先后分两种做法)、新落一个 fragment 算一次待应用变更而 `include:` 不认的文件不算、校验探针以 0600 落盘、`If-Match` 在拿到 apply 锁之后再核一次(版本被别的变更推走、盘上有一次没应用的编辑、条目级写入根本没碰那个文件)、被后端池或站点证书拒掉的入口文件退回写入之前的原文、CA 连上却不回话时每一次请求都有期限(单发 60s、轮询 240s,超时点名卡在哪一步,CA 自己的回答原样带出)、没写完就被放弃的磁盘缓存写入当场删掉自己的临时文件、缓存键的编码维度是能解的集合(`gzip, br` 与 `br, gzip` 同档,只写 `br` 的与写 `br, gzip` 的不同档,空头与 `*` 都算 `any`,读不出来的字节谁也不与谁共用;限速桶表的条数上限(灌进超过上限的键不再涨,挤掉的是最久没被碰的那个);磁盘缓存的并发写(两次回源校验不共用临时文件,大小不符时不删别人刚发布的条目);静态文件的解码前缀剥离、目录列表链接按字节转义(第一个 `/` 之前的 `:`)、区间个数封顶)
- [x] 集成:orbweb + 多个 HTTP 后端,断言 LB 分布与权重、健康摘除与恢复、热加载期间请求不失败、日志重开、`real_ip_from` 让同一个 socket 在可信/不可信两个 listener 上得到不同结果、比一个读块更大的静态文件整包与分段都对得上字节(`tmp/m2_check.sh` 325 项 + `tmp/m3_check.sh` 353 项 + `tmp/cache_check.sh` 173 项 + `tmp/watch_check.sh` 31 项)
- [x] WebSocket 往返:`tmp/ws_check.sh` 44 项(裸 socket 自己写帧的编解码,`tmp/ws_echo.py` + `tmp/ws_client.py`)。101 与它转发的头、切换之后双向字节(小帧 / 66000 字节 / 分片 / ping-pong / close)、`concurrent` 的许可在隧道结束时归还、`access:` 在握手前就拒、`cache:` 不缓存 101、热加载不断已有隧道、`read_timeout` 会掐空闲隧道、TLS 上 h1 隧道而 h2 不隧道
- [x] 后端 HTTP/2:`tmp/h2_check.sh` 20 项。一个 orbweb 回源到自己(一个站点当前端、另一个当后端),前端只听明文,所以后端日志里的 `HTTP/2.0` 只可能来自回源那一跳;`h2: true` 与 `h2: false` 各断言一次,证明这个字段接在 ALPN 上,另外断言请求头、`Host`、80 KB 请求体(五个 h2 帧)原样到达与后端 500 原样回来
- [x] 管理页面:浏览器里走通「新建站点 → 校验 → 写回 → 立刻生效」与 `viewer` 只读,见 5.1
- [x] 浏览器登录:页面里填 token → `POST /login` → 顶栏出现身份与「退出登录」→ 写一次配置(带 `X-CSRF-Token`)→ 登出后同一 cookie 立刻 `401`;`document.cookie` 里只有 `orbweb_csrf`,凭据那条读不到
- [x] ACME:本地 pebble CA 跑通「下单 → HTTP-01 验证 → 安装 → 续期 → 热替换」全链路,含首次签发不自动发生(`tmp/acme_check.sh`,66 项)
- [x] 指标:一次抓取与真实流量自洽、`/readyz` 随后端全挂下去、日志级别热调(`tmp/metrics_check.sh`,57 项)
- [x] 镜像:`docker build -f deploy/Dockerfile -t orbweb .` 实建通过 —— 镜像里的二进制 25.8 MB(`orbweb 0.1.0`),容器里 `GET /ui/` 回 200,`/ui/assets/index-<hash>.js` 与宿主机 `web/dist` 那份 md5 相同。页面是内嵌进二进制的,所以 `web` 那一阶段(node:24-alpine 里 `pnpm install --frozen-lockfile && pnpm build`)缺一不可;口径见 docs/05 的 Docker 一节
- [x] 升级验证:二进制升级(fd 继承)期间持续打流,断言 0 连接错误(`tmp/upgrade_check.sh` 23 项,Linux 容器 + 部署机各一遍),见 6.2、6.3、6.7 与 6.8
- [~] 基准:与 nginx 同容器对比跑过四轮(`tmp/bench_linux.sh` 静态+反代、`tmp/proxy_profile.sh` 反代专用,数字见 6.2)。静态第一轮慢 3–12 倍,查清是每请求三次阻塞池往返,修完新建连接那格已反超 nginx,keepalive 当时仍差 2.5 倍。反代第二轮的「低 12–25%」在第三轮查到底是分配器(on-cpu 早已齐平),换 mimalloc 之后 2 worker keepalive 54.7k 对 nginx 56.7k(−3.6%),新建连接仍低 15%,但 4 worker 起新建连接反超。延迟用 `wrk` 量了百分位:P99 1.66ms 对 nginx 1.26ms,**「P99 更低」与「内存显著更小」两条都没达成**(31.6 MiB 对 13.4 MiB),按实数记在 6.2。第四轮把静态 keepalive 从 66.9k 提到 97.8k(路径解析与响应头排版各缓存 1 秒,`strace` 数出来的系统调用与 nginx 齐平),真机 Linux 上的数字待补。6.7 另有一轮**同容器 A/B**(改前 `ecebba5` 与改后各三遍、顺序交错):四格全在同一二进制自身的重复散布之内,nginx 对照自己摆 5.6% —— 吞吐读不出变化,能读出来的是每请求分配次数(访问日志开着时 102 → 66)。第五轮(6.2)在夹具里加了 `server.file_cache` 那一格(静态 keepalive 95 092 → 122 088,+28%)并把百分位改由 `hey` 量,`ab` 只留吞吐与均值

## 待决策(需拍板)

| 项 | 选项 | 建议 |
| --- | --- | --- |
| TLS 后端 | openssl / boringssl / s2n / rustls | `openssl`(生态最稳;rustls 仍标注 highly experimental) |
| HTTP/3 (QUIC) | 首版做 / 预留 | **已定:预留**,首版只做 HTTP/1.1 + HTTP/2 + WebSocket |
| 响应压缩 | 自研 filter / 交给上游应用 | 首版交给上游(不压缩,保住流式转发);**后来推翻**:`locations[].gzip` 打开就压,压的是要写进缓存的那份字节,静态那侧旁边有 `.gz` 就直发替身 —— 流式转发没被破坏(压的是 chunk 流,不是先攒满),见 docs/04 响应压缩 |
| ACME 库 | `acme-lib 0.9.1` / `instant-acme 0.8.6` / 自研 | 先 `instant-acme`(更活跃、纯 Rust),不满足再退 `acme-lib` |
| Admin API 框架 | axum / poem / 手写 | `axum`(与 tokio 生态一致) |
| 前端形态 | 独立 SPA 部署 / 静态资源内嵌二进制 | 内嵌(`include_dir`),单文件部署 |
| 配置格式 | YAML / TOML | YAML(延续既有 `conf.yaml` 习惯,注释友好) |
| 缓存后端 | 仅内存 / 内存+磁盘 | 首版内存(带字节预算 + LRU),磁盘列为后续 |
| 默认限速 | 关(现状)/ 默认 `rate: 50/s, burst: 100, key: client_ip` | **已定:关**。`limits` 未配就是没有 per-IP 防御,这是选择不是漏:默认值会误伤合法重客户端(打包机、健康检查打点),而误伤的表现是 503,比被攻击更难查;nginx 的 `limit_req`/`limit_conn` 默认也关。对外站点按站点显式配,见 6.48 |
| OCSP stapling | 做 / 不做 | **已定:不做**。Let's Encrypt 2025-08-06 关掉了 OCSP 服务,2025-05-07 起签发的证书里连 OCSP URL 都不写了 —— 本机那张 `backrun.cn` 的 AIA 只剩 `CA Issuers - URI:http://ye2.i.lencr.org/`,没有 OCSP URL,叶子也没有 CRL DP。没有可取的答案,也就没有可 stapling 的东西;Web PKI 的撤销信息现在由客户端取 CRL,不是服务端握手层的事 |

## 里程碑

| 里程碑 | 内容 | 退出标准 | 状态 |
| --- | --- | --- | --- |
| M1 | 第 1 节 MVP | 多站点 + TLS + LB + 健康检查,配置错误可 `check` 出来 | **已完成**,见 1.1 验证记录 |
| M2 | 第 2 节 nginx 基础功能 | nginx 常用指令集覆盖,热加载与零停机升级通过打流验证 | **已完成**(压缩按计划先不做,后来补上了,见 2.1 末尾与 `tmp/m2_check.sh`);热加载已打流验证,零停机升级已在 Linux 容器与部署机上打流验证(`tmp/upgrade_check.sh` 23 项,见 6.2、6.3、6.7 与 6.8) |
| M3 | 第 3 节动态配置 + Admin API | 不 reload 改站点/后端并生效,变更可回滚 | **已完成**:站点级改动、乐观锁(含「磁盘上有一次没应用的编辑」那道闸)、审计、回滚、后端摘除/恢复已过 `tmp/m3_check.sh`(238 项),purge 已过 `tmp/cache_check.sh`(77 项);新增 upstream 仍是结构性变更,要 `--upgrade` |
| M4 | 第 4 节 ACME | pebble 全链路通过,真实域名签发+自动续期 | **pebble 全链路已过**(`tmp/acme_check.sh` 47 项,首次签发手动触发);**真实域名签发已过**两次(生产 LE,一次穿过 Cloudflare、一次 `backrun.cn` 直连,见 6.3);自动续期待窗口打开(预置进来的证到期前 30 天;orbweb 自己签的那张 2027-02-22 进窗口) |
| M5 | 第 5 节 Web UI + 第 6 节可观测性 | 浏览器完成建站→签发→看指标全流程 | **已完成**:页面内嵌在 admin 口的 `/ui/`,浏览器走通「新建站点 → 校验 → 写回 → 立刻生效」与 `viewer` 只读(见 5.1);可观测性 55 项(`tmp/metrics_check.sh`)。日志实时流已做(`tmp/logs_check.sh` 35 项),指标图已做(浏览器里对着 127/s 的流量验过四张图与窗口/筛选/暂停),签发本身仍要人点第一次 |

## 代码结构(M5)

:::tree
orbweb/
├── Cargo.toml            # pingora 0.9 [lb, openssl, time, cache];feature `ui`(默认开)= 内嵌页面
├── build.rs              # 没有 web/dist 时先建一个空目录,让没跑过 pnpm 的检出也能编译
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
./tmp/m2_check.sh # 323 项断言,约 90s
./tmp/cache_check.sh                              # 响应缓存与压缩 145 项断言,约 30s
./tmp/h2_check.sh                                 # 后端 HTTP/2:回源这一跳 20 项断言,约 20s
./tmp/watch_check.sh                              # 配置 watcher 31 项断言,约 70s
./tmp/m3_check.sh                                 # Admin API、浏览器登录、站点启停与「页面挂在自己的站点后面」350 项断言,约 3 分钟
./tmp/metrics_check.sh                            # /metrics、/readyz、日志级别 55 项断言,约 10s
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
