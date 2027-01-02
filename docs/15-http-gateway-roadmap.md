# HTTP 网关后续方向(规划)

本文记录产品方向和建议顺序,**不是已实现功能或交付承诺**。已实现功能及确切语义分别以 [01-overview.md](01-overview.md) 和 [04-features.md](04-features.md) 为准。横向的功能对照(别人有什么、哪一格是开源哪一格是付费、缺口的落点与成本)在 [19-gateway-feature-map.md](19-gateway-feature-map.md),这一页只留顺序与验收重点;那张表改了口径,这里跟着改。

## 定位与边界

Orbweb 面向常见 HTTP 站点和反向代理场景,把路由、自动证书、流量治理、可观测性和管理界面组合成一个开箱即用的入口网关,而不承诺全面兼容 Nginx 的配置与模块生态。

Pingora 的多线程架构和进程内共享连接池适合探索上游连接复用;`ProxyHttp` 的请求、选后端、响应及错误钩子适合实现流量策略。Rust 提供类型与内存安全保障,但 `unsafe`、OpenSSL 和其他依赖仍有安全边界。这些是工程基础,不是 Orbweb 在所有负载下都比 Nginx 快或更省内存的证明。性能结论只能来自口径一致的实际测量。

Nginx 开源版、NGINX Plus、OpenResty 或外部控制面也能实现许多流量治理能力;Orbweb 的差异化应是**配置简单、操作可观测、默认安全、功能集成**,不是声称其他方案做不到。

## 建议优先级

| 优先级 | 方向 | 现有基础与新增目标 | 验收重点 |
| --- | --- | --- | --- |
| ~~P0~~ **已做**(2027-01-02) | Nginx 迁移检查 | 提供常见站点、location、反代与 TLS 配置的离线检查和配置草稿。**已落**:`orbweb from-nginx`(6.173,`src/nginx.rs` + docs/20)—— 跟进 `include`(含 `*.conf` 通配),把 upstream / listen / server_name / location 四种匹配 / proxy_pass(含按地址合成 upstream)/ root / alias / try_files / 超时 / 限速 / 请求响应头 / return / rewrite / error_page / 证书 翻成草稿 | 未支持指令、变量或语义差异必须点名,不能悄悄忽略;行为对照不默认重放可能有副作用的请求 |
| ~~P0~~ **已做**(2027-01-02) | 后端与连接可观测性 | 现有站点请求、上游耗时和尝试数、后端健康指标上,增加每后端耗时/错误、故障转移原因、连接新建与复用观测 | 指标标签由配置限定基数;敏感信息脱敏;追踪采样及导出失败不阻塞请求。**已落(2027-01-02)**:`auth_request:` 那道闸的裁决与耗时(`orbweb_auth_request_total` / `orbweb_auth_request_duration_seconds`,6.165),每后端耗时 `orbweb_backend_duration_seconds`、故障转移原因 `orbweb_backend_failures_total{reason=connect|status}`、连接新建与复用 `orbweb_backend_connections_total{reused}`(6.167),口径都在 [10-metrics.md](10-metrics.md)。**追踪采样与导出也已落(2027-01-02,6.174)**:OTLP/HTTP(JSON)导出、上游 `traceparent` 优先 + trace id 万分比头采样、5xx 一律导出;请求路径上只有 `try_send` 进有界队列,满了丢并计数,导出在自己的线程上带超时 —— `tmp/trace_check.sh` 里 collector 拒收 20 发全过、导出线程被按住两秒 300 发全过而 `orbweb_trace_dropped_total` 在涨。口径与脱敏界线见 [21-tracing.md](21-tracing.md) |
| P1 | 灰度/蓝绿发布 | 现有后端权重只能在同一 upstream 内分配;增加预配置 upstream 间的条件和比例分流、版本指标、人工回滚 | 同一可信身份稳定落版本;权重变更可审计、回滚;在途请求和长连接遵循明确规则。**已落(2027-01-02)**:`locations[].split`(`key`/`salt`/`rules`/`weights`,热加载,6.170)—— 身份稳定落桶、改权重只动边界、回滚是改一份数字再 reload、长连接按建立时的桶不动;版本指标就是 `upstream` 标签(组名即版本),自动回滚仍按 15 的口径留给版本级指标之后 |
| P1 | 上游韧性 | 在现有主动/被动健康检查、重试和 `least_conn` 上增加并发上限、重试预算、排空及可选慢启动/熔断 | 故障时重试不放大成风暴;不可重放或非幂等请求不被随意重试;默认行为兼容现有配置。**部分已落(2027-01-02)**:熔断 `upstreams.*.circuit`(错误率开闸 + 半开探测,默认关,6.169)、并发上限 `upstreams.*.max_conns`(每后端在途封顶,满了 503 不排队)、重试预算 `upstreams.*.retry_budget`(最近 100 个尝试里重试占比的上限,默认不设)—— 三个键默认都是关,现有配置行为不变;排空与慢启动另计 |
| P1 | OpenAI 兼容 AI API 代理 | 用简洁配置指定 Base URL 和凭据,转发普通与 SSE 流式请求;详见 [14-ai-api-proxy.md](14-ai-api-proxy.md) | 路径和错误透传、客户端鉴权、密钥隔离、流式断开及不默认重试 |
| 已实现 | 下游 mTLS | **已落**(2027-01-01)。`listen[].tls.client_ca` + `client_auth: off\|optional\|required`,subject 走 `handshake_complete_callback` 存进 `SslDigest::extension`,请求层写 `X-SSL-Client-DN`/`X-SSL-Client-Verify`,访问行加 `mtls=`/`mdn=`。比 Caddy 少两档(不做「要证书但不验链」)与不做 nginx 的 `optional_no_ca`,理由同一条;`tmp/mtls_check.sh` 26 项断言。语义见 [04-features.md](04-features.md)「客户端证书(mTLS)」 | 三档语义分开验;客户端 DN 进请求头与访问行;不配 `client_ca` 时行为与现在一字不差 |
| 已实现 | 边缘鉴权(forward-auth) | **已落**(2027-01-01)。location 级 `auth_request`:每个请求先发一次外部 `GET`,2xx 放行,非 2xx 把鉴权服务的状态/头/体原样透传,连不上与超时一律 502;`pass_headers` 把鉴权服务的答话变成后端请求头。比原计划少两样:**不转发请求体**(子请求永远是 GET,转体会撞上流式回源与 `max_body_size`)、**没有 `headers` 白名单**(默认转发客户端全部请求头,只减逐跳那十格);超时是 `auth_request.timeout`(默认 1s),**不借** location 的 `read_timeout` —— 一个数只管一件事 | 失败一律拒(fail closed);`X-Forwarded-Method/Uri/Proto/Host` 由网关无条件改写,客户端那份先丢;`pass_headers` 名单里的名字无条件先删,鉴权服务没回也删 |
| ~~P1~~ **已做**(2027-01-02) | CORS 预检 | 预检直接 204 不回源 | CORS 的 `credentials` 与通配 origin 不得同时成立。**已落**:`location.cors`,两条口径都按原样成立(`credentials` + `*` 在 `check` 里就拒);额外做的两条是预检排在凭据类闸之前、回具体源时缓存键带 `Origin` |
| ~~P1~~ **已做**(2027-01-02) | MCP 代理 | 开源侧(KrakenD CE、Tyk CE)只做到「代理 + 鉴权 + 可观测」,现有 `ai_proxy` 的骨架已经对得上 | HTTP 与 SSE 两种传输都要转;客户端 key 白名单与上游 key 隔离沿用 AI 代理那一套。**已落(2027-01-02)**:`ai_proxy.transport: mcp`(6.172)—— POST 的答话按后端选择是单个 JSON 还是一条 SSE 流,GET 的读流与 DELETE 结束会话都原样转;两把密钥的隔离与白名单、`retries: 0`、证书按名校验、不缓冲全部共用,换掉的只有答话形状(JSON-RPC)与进门查的方法/`Accept`。**没做**:按 JSON-RPC 方法做准入(要读正文,这个网关在请求路径上不解析正文)、多地址下的会话粘性 |
| P2 | 服务发现和多实例管理 | 在现有后端列表动态替换上增加可选发现和排空;多实例逐台分发配置并显示生效状态 | 明确 DNS 失效、空列表、保留旧地址时限、分批发布和回滚;不得声称跨实例原子生效 |
| P2 | gRPC 兼容性验收 | 上游 HTTP/2 已验证,真实 gRPC 仍需端到端验收 | 覆盖 unary、双向流、取消、deadline、trailers 与 `grpc-status`;以实际结果界定兼容范围 |
| P2 | 缓存运维 | 缓存未命中诊断和标签式清理(外部鉴权已提到上面的 P1) | 缓存隔离及多实例清理不丢失安全边界 |

P0/P1/P2 表示建议先后,不代表时间承诺。若目标业务依赖 gRPC,其验收应提前;AI 代理所需的域名解析与客户端鉴权是该功能的前置,不应等到通用服务发现或完整集群控制面建成。

## 关键语义

- **分流:**新旧 upstream 先预配置;按稳定身份分流时只信任经过认证的身份或可信前置提供的头。需规定无身份时的回退、权重合计、跨实例哈希一致性,以及权重调整对已有请求和长连接的影响。自动回滚应晚于版本级指标,并设置观察窗口和最小样本数。**已落**(2027-01-02,`locations[].split`,6.170),四条都定了:无身份 → 走 location 自己的 `upstream`(不拿空串去哈希);权重是相对份数,摊到固定的 10000 个点上(合计多少不重要,而空间固定才谈得上「只动边界」);跨实例哈希一致 = 同一份 `salt` 加同一份权重顺序即同一份桶(`std` 的 `DefaultHasher` 定种,实测两个进程分出的桶逐人一致);权重调整只影响新请求,已建立的连接与在途请求按原桶走完。可信身份那一条落在 `check` 的 warn 上:`key: header:<名>` 用的是客户端自己能写的头就出声,算数的是 mTLS 的 `X-SSL-Client-DN`、`auth_request` 的 `pass_headers`、`X-Forwarded-For` 或 `key: ip`。自动回滚没做(按 15 的口径它要晚于版本级指标)。
- **故障处理:**现有全后端被排除时会选一个真实尝试,该请求不再重试。新增熔断或全不可用策略不能悄悄改变现有默认值;半开探测、低样本误触发、响应已发送及请求体不可重放都须定义。**熔断已落**(2027-01-02,`upstreams.*.circuit`,默认关 → 现有配置一字不改):四条边界分别是「半开只放 `probes` 条、位子由请求结束归还」「`minimum_requests >= 2` 才允许开闸」「响应已发出的回源失败照算失败、下游方向不算」「不可重放请求的重试策略未动 —— 闸不重试任何请求,它只决定要不要联系后端」,口径见 [04-features.md](04-features.md) 的「熔断」一节。
- **多实例:**Admin API、配置版本、限流器和内存缓存目前属于单进程。多实例配置分发、状态确认和 purge 协调需要额外机制;节点离线或部分应用时须可见,不能把单实例成功当作集群成功。
- **缓存:**现有能力包括内存/磁盘缓存、受限并发填充、`stale-while-revalidate`、`stale-if-error` 和按 URL/前缀/站点清理。新方案必须保持授权请求、`Cache-Control`、`Vary` 与站点命名空间的隔离。

HTTP/3、Nginx 模块 API/Lua、邮件代理以及通用 TCP/UDP 代理仍按现有范围暂不作为近期方向。
