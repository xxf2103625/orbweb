# orbweb 是什么

一个用 [pingora](https://crates.io/crates/pingora)(Cloudflare 为流量入口写的 Rust 代理框架)做的 nginx 类反向代理:配置形态接近 nginx(站点 + location + upstream),但没有 nginx 的模块 API,可部署为单个程序,支持配置热加载、证书自动签发与浏览器改配置。

选 pingora 而不是自己搭 tokio 的理由:连接复用、HTTP/1.1 与 H2 的解析、上游连接池、负载均衡与健康检查、优雅升级这些是入口代理里最难写对的部分,pingora 已经在 Cloudflare 生产里跑过。orbweb 只做「nginx 的配置语义 + 动态化」这一层。

## 能力矩阵

| 能力 | 状态 | 说明 |
| --- | --- | --- |
| 多站点(Host 匹配) | 已实现 | 精确 / `*.example.com` / `~正则` / 兜底站点,Host 归一化后匹配 |
| location 匹配 | 已实现 | `exact` > `^~` > `regex`(声明序) > 最长前缀,与 nginx 一致 |
| 反向代理 + 负载均衡 | 已实现 | `round_robin` / `random` / `ip_hash`,权重生效 |
| 主动 + 被动健康检查 | 已实现 | `fall`/`rise`/`interval`,连接失败摘除 `fail_timeout` |
| 失败重试语义 | 已实现 | `next_upstream.statuses` + `non_idempotent`,受 `max_retries` 约束 |
| TLS 监听 + HTTP/2 | 已实现 | listener 默认初始证书,ALPN 协商 h2 |
| 客户端证书(mTLS) | 已实现 | `listen[].tls.client_auth: off\|optional\|required` + `client_ca`;结果进访问行 `mtls=`/`mdn=`,身份转成 `X-SSL-Client-DN`/`X-SSL-Client-Verify`,见 [04-features.md](04-features.md)「客户端证书(mTLS)」 |
| 同端口多证书(SNI 选证) | 已实现 | 按 SNI 选择站点或 ACME 证书,见 [08-tls-acme.md](08-tls-acme.md) |
| `return` / `rewrite` / 静态文件 | 已实现 | 条件请求(含 `If-Match`/`If-Unmodified-Since` 的 412)、Range(含多区间 `multipart/byteranges`)、`If-Range`、autoindex、目录补斜杠 |
| 限速与并发上限 | 已实现 | 令牌桶 `rate`+`burst`、并发槽位,`Retry-After` 可配 |
| `allow`/`deny`、Basic Auth | 已实现 | htpasswd 明文 + bcrypt |
| 外部鉴权(forward-auth) | 已实现 | location 级 `auth_request`:一次外部 `GET` 子请求,2xx 放行、非 2xx 原样透传、连不上必拒;`pass_headers` 把鉴权服务的答话转给后端,见 [04-features.md](04-features.md)「外部鉴权」 |
| 访问日志 | 已实现 | text / JSON、按站点分文件、慢请求阈值、1s flush |
| 请求体上限 | 已实现 | `max_body_size`,站点级 + location 级,`0` 解除 |
| 响应缓存 | 已实现 | location 级 `cache`,`pingora-cache` + 自带内存存储(字节预算 + LRU);遵循上游 `Cache-Control`/`Expires` 与请求侧 `no-cache`,支持 `stale-while-revalidate`,`X-Cache` 头;`POST /cache/purge` 按 URL、前缀、站点或整个缓存清理 |
| 配置热加载 | 已实现 | `SIGHUP` / `orbweb reload`,校验后原子换路由表;后端池原地更新(换后端、改权重/超时/重试不重启);可选 `server.watch_config` 轮询文件变更,带外编辑不用发信号 |
| 平滑二进制升级 | Linux 可用 | `--upgrade` 与 `SIGQUIT` 交接监听 fd,两端都要求对端与自己同账号或 root(`SO_PEERCRED`),但区分不了同账号下的两个进程;从现行禁用版首次迁移须正常重启一次,其他版本兼容边界待确认,见 [05-operations.md](05-operations.md) |
| Admin API | 已实现 | 本机 HTTP 改配置:乐观锁 `ETag`/`If-Match`、`check`/`reload`/`status`、审计、坏配置回退,见 [07-admin-api.md](07-admin-api.md) |
| ACME 自动签发与续期 | 已实现 | HTTP-01、TLS-ALPN-01 与 DNS-01(支持通配符);首次签发要人点一下(`POST /certs/issue`),续期自动。实际验证范围见 [08-tls-acme.md](08-tls-acme.md) |
| Web 配置页面 | 已实现 | 内嵌单页挂在 admin 口的 `/ui/`:账号 `orbweb` 的密码登录换会话 cookie(带 CSRF 与登录限速)、站点列表与编辑器、后端实时、证书、配置全文、日志实时流(SSE)、指标图(QPS/延迟分位/错误率/命中率),见 [09-web-ui.md](09-web-ui.md) |
| `/metrics` | 已实现 | Prometheus 文本 + `/healthz`、`/readyz`、运行期调日志级别,见 [10-metrics.md](10-metrics.md) |
| 响应压缩 | 已实现 | location 级 `gzip` / `brotli` / `zstd` 流式压缩;按客户端 `Accept-Encoding` 协商,静态文件支持 `.gz`、`.br`、`.zst` 预压缩替身。缓存按实际编码隔离,见 [04-features.md](04-features.md) 的响应压缩 |
| HTTP/3 (QUIC) | 预留 | 首版 HTTP/1.1 + H2 + WebSocket |
| gRPC(h2 上游) | **已验收,TLS 与明文 h2c 两条回源路都过** | `tmp/grpc_check.sh`(真 gRPC 帧:长度前缀消息 + trailer 里的 `grpc-status`)全绿,并且与「直连后端」的同一套结果逐格相同:unary、服务端流(消息按 120 ms 间隔散开到达,代理不缓冲)、客户端流、双向流锁步、`grpc-status: 5` 与 `grpc-message` 原样透传、`grpc-timeout` 透传、4 MiB 消息、客户端挂断以后端记成被 reset、`retries: 2` 不会把一次调用重放成两次。回源写 `h2: true` 就讲 h2:TLS 后端走 ALPN `h2,h1`(后端可以退回 h1),**明文后端走 h2c 预置知识**(不协商也不回退,后端不讲 h2 就是连不上;`check` 会为这个组合告警,口径是只在受控网段用)。**剩下的坑**是 `h2: false`:那是静默损坏而不是报错(body 到、`grpc-status` 丢)。下行侧是另一件事 —— 明文口不讲 h2c,客户端要讲 h2 必须走 TLS 口 |
| OpenAI 兼容 AI API 代理 | 已实现 | `locations[].ai_proxy` 三个字段:客户端 Bearer 闸门、凭据替换(密钥只写环境变量名)、前缀映射(`base_url` 不写前缀就原样转发)、SSE 提前转发、非幂等不重试;见 [14-ai-api-proxy.md](14-ai-api-proxy.md) |

## 明确不做的

- **`.zstd` 静态替身扩展名**:预压缩静态文件使用 `.gz`、`.br` 或 `.zst`;编码及替身选择见 [04-features.md](04-features.md) 的响应压缩。
- **nginx 模块 API / Lua**:不打算提供脚本扩展点。需要动态决策时走 Admin API 或配置字段,而不是在请求路径上跑解释器。
- **邮件代理、TCP/UDP 流代理**:pingora 的强项是 HTTP,流代理属于另一类工具。

## 性能取向

- 请求路径上不做整包缓冲:请求体与响应体都是分块转发,静态文件按 64 KiB 分片读。
- 每请求分配尽量少:路由表在启动/热加载时编译好(`SiteTable` 持有已编译的 location 匹配、头改写表、htpasswd、限速参数),请求路径只查表 —— location 匹配走编译好的前缀树(`RouteTree`),代价与 location 条数无关;匹配用的请求路径不带百分号转义时直接借用请求里的字节。
- 日志不阻塞请求:访问与错误日志入队,由一条专用写线程落盘;队列排空即刷,高压下最多滞留 `server.log_flush`(默认 1 s),`kill -9` 丢的是队列积压加每文件 ≤ 64 KiB(见 [12-async-log-writer.md](12-async-log-writer.md))。
- 与 nginx 的同机基准是验收项之一(见 [11-roadmap.md](11-roadmap.md) 的验证方案),没有实测数据前不做「比 nginx 快多少」的宣称。
