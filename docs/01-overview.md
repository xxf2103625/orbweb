# orbweb 是什么

一个用 [pingora](https://crates.io/crates/pingora)(Cloudflare 为流量入口写的 Rust 代理框架)做的 nginx 类反向代理:配置形态接近 nginx(站点 + location + upstream),但没有 nginx 的模块 API 与 C 依赖,单二进制部署,配置可热加载,后续支持证书自动签发与浏览器改配置。

选 pingora 而不是自己搭 tokio 的理由:连接复用、HTTP/1.1 与 H2 的解析、上游连接池、负载均衡与健康检查、优雅升级这些是入口代理里最难写对的部分,pingora 已经在 Cloudflare 生产里跑过。orbweb 只做「nginx 的配置语义 + 动态化」这一层。

## 能力矩阵

| 能力 | 状态 | 说明 |
| --- | --- | --- |
| 多站点(Host 匹配) | 已实现 | 精确 / `*.example.com` / `~正则` / 兜底站点,Host 归一化后匹配 |
| location 匹配 | 已实现 | `exact` > `^~` > `regex`(声明序) > 最长前缀,与 nginx 一致 |
| 反向代理 + 负载均衡 | 已实现 | `round_robin` / `random` / `ip_hash`,权重生效 |
| 主动 + 被动健康检查 | 已实现 | `fall`/`rise`/`interval`,连接失败摘除 `fail_timeout` |
| 失败重试语义 | 已实现 | `next_upstream.statuses` + `non_idempotent`,受 `max_retries` 约束 |
| TLS 监听 + HTTP/2 | 已实现 | 每个 listener 一张证书;ALPN 协商 h2 |
| 同端口多证书(SNI 选证) | 未实现 | 与 ACME 一起做,见 [08-tls-acme.md](08-tls-acme.md) |
| `return` / `rewrite` / 静态文件 | 已实现 | 条件请求(含 `If-Match`/`If-Unmodified-Since` 的 412)、Range(含多区间 `multipart/byteranges`)、`If-Range`、autoindex、目录补斜杠 |
| 限速与并发上限 | 已实现 | 令牌桶 `rate`+`burst`、并发槽位,`Retry-After` 可配 |
| `allow`/`deny`、Basic Auth | 已实现 | htpasswd 明文 + bcrypt |
| 访问日志 | 已实现 | text / JSON、按站点分文件、慢请求阈值、1s flush |
| 请求体上限 | 已实现 | `max_body_size`,站点级 + location 级,`0` 解除 |
| 响应缓存 | 已实现 | location 级 `cache`,`pingora-cache` + 自带内存存储(字节预算 + LRU);遵循上游 `Cache-Control`/`Expires` 与请求侧 `no-cache`,支持 `stale-while-revalidate`,`X-Cache` 头;`POST /cache/purge` 按 URL、前缀、站点或整个缓存清理 |
| 配置热加载 | 已实现 | `SIGHUP` / `orbweb reload`,校验后原子换路由表;后端池原地更新(换后端、改权重/超时/重试不重启);可选 `server.watch_config` 轮询文件变更,带外编辑不用发信号 |
| 零停机二进制升级 | 已实现(仅 Linux) | pingora 的 fd 继承,非 Linux 启动即说明原因 |
| Admin API | 已实现 | 本机 HTTP 改配置:乐观锁 `ETag`/`If-Match`、`check`/`reload`/`status`、审计、坏配置回退,见 [07-admin-api.md](07-admin-api.md) |
| ACME 自动签发与续期 | 已实现 | HTTP-01、TLS-ALPN-01(站点没有明文口时用 443 的握手)与 DNS-01(后者签 `*.example.com`,站点可以完全连不通);首次签发要人点一下(`POST /certs/issue`),续期自动;真实域名签发+续期待验,见 [08-tls-acme.md](08-tls-acme.md) |
| Web 配置页面 | 已实现 | 内嵌单页挂在 admin 口的 `/ui/`:账号 `orbweb` 的密码登录换会话 cookie(带 CSRF 与登录限速)、站点列表与编辑器、后端实时、证书、配置全文、日志实时流(SSE)、指标图(QPS/延迟分位/错误率/命中率),见 [09-web-ui.md](09-web-ui.md) |
| `/metrics` | 已实现 | Prometheus 文本 + `/healthz`、`/readyz`、运行期调日志级别,见 [10-metrics.md](10-metrics.md) |
| 响应压缩 | 已实现 | location 级 `gzip` / `brotli` / `zstd`,逐块流式压缩(不整包缓冲),用哪一档由 orbweb 定而不是客户端写的顺序;回源的响应与静态文件都压,静态另有「旁边有 `.gz` 就直发」的零拷贝形态;与缓存配合:存的是压缩后的字节,键里带 `accept-encoding`,见 [04-features.md](04-features.md) 的响应压缩 |
| HTTP/3 (QUIC) | 预留 | 首版 HTTP/1.1 + H2 + WebSocket |
| gRPC(h2 上游) | h2 已验证,gRPC 未验证 | `tmp/h2_check.sh` 断言了回源那一跳的 ALPN 协商、头与多帧请求体、错误透传;gRPC 要一个真 gRPC 后端才好验 |

## 明确不做的

- **`.br` / `.zstd` 静态替身**:静态那侧只认 `.gz` 一种替身(旁边有就直接发那份字节,零拷贝)。开了 `brotli:` 的 location 上,能收 brotli 的客户端拿的是当场压的 brotli 而不是 `.gz`;要省这份 CPU 就得自己生成 `.gz` 并让这类客户端走 gzip,见 [04-features.md](04-features.md) 的响应压缩。
- **nginx 模块 API / Lua**:不打算提供脚本扩展点。需要动态决策时走 Admin API 或配置字段,而不是在请求路径上跑解释器。
- **邮件代理、TCP/UDP 流代理**:pingora 的强项是 HTTP,流代理属于另一类工具。

## 性能取向

- 请求路径上不做整包缓冲:请求体与响应体都是分块转发,静态文件按 64 KiB 分片读。
- 每请求分配尽量少:路由表在启动/热加载时编译好(`SiteTable` 持有已编译的 location 匹配、头改写表、htpasswd、限速参数),请求路径只查表 —— location 匹配走编译好的前缀树(`RouteTree`),代价与 location 条数无关;匹配用的请求路径不带百分号转义时直接借用请求里的字节。
- 日志不阻塞请求:访问与错误日志入队,由一条专用写线程落盘;队列排空即刷,高压下最多滞留 `server.log_flush`(默认 1 s),`kill -9` 丢的是队列积压加每文件 ≤ 64 KiB(见 [12-async-log-writer.md](12-async-log-writer.md))。
- 与 nginx 的同机基准是验收项之一(见 [11-roadmap.md](11-roadmap.md) 的验证方案),没有实测数据前不做「比 nginx 快多少」的宣称。
