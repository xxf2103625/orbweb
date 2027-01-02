# 横向功能对照:别的网关有什么,orbweb 缺哪几格(2027-01-01)

这一页只回答一个问题:**同类网关的功能面上,orbweb 有哪些格子是空的,空的那几格值不值得补。**

优先级与排期不在这里,在 [15-http-gateway-roadmap.md](15-http-gateway-roadmap.md);这一页给它提供证据。已实现功能的准确语义仍以 [04-features.md](04-features.md) 与 [03-config-reference.md](03-config-reference.md) 为准。

## 口径

两侧的证据标准不同,分开说:

- **orbweb 一侧**:全部来自本仓库。键名取自 `docs/03-config-reference.md` 的字段全表;写「✗」的每条都 grep 过源码并在此页注明反证位置。
- **外部一侧**:只写有一手来源(官方文档 / 官方功能对比页 / 官方仓库目录)支撑的,每条带 URL。查不到写「未查到」,不写「大概支持」。

标记:**✓** 内置 · **⚙** 插件或第三方模块 · **💰** 付费版才有 · **✗** 没有 · **—** 不适用。

对比对象:Caddy v2、Traefik Proxy v3(+ Hub)、nginx 开源版(+ NGINX Plus)、Envoy / Envoy Gateway、HAProxy(OSS 3.5 / Enterprise)、YARP、Kong(OSS / Enterprise)、Apache APISIX、KrakenD(CE / EE)、Tyk(CE / 商业),AI 网关那一类看 LiteLLM Proxy、APISIX `ai-*`、Cloudflare AI Gateway、Kong AI 插件。

## 一、功能矩阵

| 功能 | orbweb | Caddy | Traefik | nginx OSS | Envoy / EG | HAProxy |
| --- | --- | --- | --- | --- | --- | --- |
| HTTP/3(QUIC) | **✗** | ✓ 自动 | ✓ | ⚙ 实验,默认不编译 | 【配】需 BoringSSL | 【配】2.6 起 |
| WebSocket | ✓ 仅 h1 | ✓ | ✓ | ✓ | 【配】h2 走 Extended CONNECT | ✓ |
| gRPC 回源 | ✓ ALPN + 明文 h2c | ✓ | ✓ | ✓ `grpc_pass` | ✓ + transcoder | ✓ |
| gRPC-Web | **✗** | ⚙ caddy-grpc | ✓ `grpcWeb` | 未查到 | ✓ `grpc_web` | 未查到 |
| TCP/UDP 四层 | **✗** | ✓ raw app | ✓ | ✓ stream | ✓ | ✓ |
| PROXY protocol | **✗** | ✓ v1/v2 | ✓ | ✓ | ✓ | ✓ |
| ACME 客户端 | ✓ 三种验证 + 热替换 | ✓ 默认全自动 | ✓ | ⚙ certbot | ⚙ cert-manager | ⚙ `crt-store` |
| 内置 ACME **服务端** | **✗** | ✓ | ✗ | ✗ | ✗ | ✗ |
| OCSP 装订 | **✗ 已定不做** | ✓ 自动 + 吊销自动换证 | ✓ | ✓ `ssl_stapling` | ✓ | ✓ `ocsp-update` |
| **下游 mTLS** | ✓ 三档(2027-01-01) | ✓ 四档 | ✓ + `passTLSClientCert` | ✓ `ssl_verify_client` | ✓ | ✓ |
| Basic / Digest | ✓ basic | ✓ 强制哈希密码 | ✓ + Digest | ✓ | ✓ | ✓ |
| JWT / OIDC / OAuth2 | **✗** | ⚙ caddy-security | 💰 Hub | 💰 Plus | ✓ `jwt_authn`/`oauth2` | 💰 |
| **forward-auth** | ✓ `auth_request` | ✓ `forward_auth` | ✓ `forwardAuth` | ✓ `auth_request` | ✓ `ext_authz` | ✓ |
| RBAC / OPA | **✗** | ⚙ | 💰 Hub | ✗ | ✓ RBAC filter | 💰 |
| 限流(单实例) | ✓ `limits.rate/burst/concurrent` | ⚙ 插件(核心没有) | ✓ `rateLimit`+`inFlightReq`+`buffering` | ✓ `limit_req`/`limit_conn` | ✓ `local_ratelimit`+`bandwidth_limit` | ✓ stick-table |
| 分布式限流 | **✗** | ⚙ 插件 + 共享存储 | 💰 Hub | 💰 Plus | ✓ ratelimit 服务(配额制) | ✓ `peers` 复制 |
| 熔断 | ✓ `upstreams.*.circuit` | 未核实 | ✓ `circuitBreaker` | ✗ | ✓ outlier detection + `circuit_breakers` | ✓ |
| 主动健康检查 | ✓ | ✓ | ✓ | 💰 `health_check` 是 Plus | ✓ | ✓ |
| 慢启动 | ✓ `slow` | 未核实 | 未核实 | 💰 `slow_start` | ✓ `slow_start` | 未核实 |
| 会话粘滞 | **✗** | ✓ lb 亲和 | 未核实 | ✓ 1.29.6 起开源 | ✓ `stateful_session` | ✓ stick-table |
| 对外流量切分 | ✓ `locations[].split` | ✓ 加权 RR | ✓ canary | ✓ `split_clients` | ✓ 加权 + shadow | ✓ |
| 请求镜像 | **✗** | 未核实 | ✓ | ✓ `mirror` | ✓ | ✓ |
| 响应缓存 | ✓ 内存 + 磁盘 + stale 策略 | ⚙ 插件 | 💰 Hub | ✓(清除是 Plus) | 未核实 | ✓ |
| 压缩 | ✓ gzip/brotli/zstd | ✓ 三种 | ✓ gzip | ✓ gzip(brotli 第三方) | ✓ compressor | ✓ |
| **CORS** | ✓ `location.cors`(2027-01-02) | ⚙ | ⚙ 插件 | ✗ 手工 header | ✓ `cors` filter | ✓ |
| 自定义错误页 | ✓ `error_page` | ✓ | ✓ `errors` | ✓ `error_page` | ✓ `custom_response` | ✓ |
| WAF | **✗** | ⚙ Coraza | 💰 Hub 内置 Coraza | ⚙ ModSecurity/Coraza | ⚙ | 💰 |
| GeoIP | **✗** | ✓ matcher | ⚙ | ⚙ geoip2 | ✓ `geoip` filter | ✓ |
| Prometheus | ✓ | ✓ | ✓ | ⚙ exporter | ✓ | ✓ |
| OpenTelemetry 追踪 | ✓ OTLP/HTTP 导出(自写,无 SDK) | ✓ | ✓ | 💰 Plus 模块 | ✓ | 未核实 |
| 动态配置 API | ✓ Admin API + 热加载 + fd 交接 | ✓ 2019 端口 | ✓ REST | 💰 Plus API | ✓ xDS | ✓ runtime socket |
| 服务发现 | **✗**(静态 `servers`) | ✓ SRV | ✓ docker/k8s 标签 | ⚙ `resolver` | ✓ `dynamic_forward_proxy` | ✓ resolver |
| 插件体系 | **✗**(编译进二进制) | ✓ 编译期模块 | ✓ Yaegi Go + WASM | ⚙ 模块 / njs | ✓ Lua + WASM + `ext_proc` | ⚙ |
| k8s CRD / Gateway API | **✗(定位如此)** | ⚙ | ✓ | ⚙ | ✓ 原生 | ⚙ |

orbweb 一列里「✗」的反证位置:`Cargo.lock` 里 `quinn`/`h3`/`quiche` 计数 0 与 [04-features.md](04-features.md)「没有 HTTP/3」;`error_page` 机制不存在(`src/config.rs` 顶部注释明写);CORS 只在 `web/vite.config.ts` 的开发代理里;OpenTelemetry 无依赖;PROXY protocol 在 [04-features.md](04-features.md)「哪些 nginx 的洞与我们无关」里列为没有;OCSP 装订是**拍板过的不做** —— Let's Encrypt 2025-08-06 关掉 OCSP 服务、之后签发的证书里连 OCSP URL 都不写,没有可装订的答案(口径在 TODO「待决策」的 OCSP 那一行)。

## 二、阵营边界:同一件事,谁开源谁付费

| 能力 | Envoy / EG | HAProxy | Traefik | nginx | Kong | APISIX | KrakenD | Caddy |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| HTTP/3 | 【配】 | 【配】 | ✓ | ⚙ 实验 | **✗ 官方公告明写不支持** | ⚙ 只下行、标实验 | 未查到 | ✓ |
| 熔断 | ✓ | ✓ | ✓ | ✗ | 💰 | ✓ `api-breaker` | ✓ CE | 未核实 |
| 外部鉴权 | ✓ `ext_authz` | ✓ | ✓ | ✓ `auth_request` | 无同名插件,最接近的 `request-callout` 是 💰 | ✓ 一等插件 | 未查到 | ✓ |
| CORS | ✓ | ✓ | ⚙ | ✗ | ✓ OSS | ✓ | ✓ CE | ⚙ |
| 流量镜像 | ✓ | ✓ | ✓ | ✓ | 未查到 OSS | ✓ | ✓ CE | 未核实 |
| 分布式限流 | ✓ | ✓ | 💰 | 💰 | ✓ Redis / 也可拿 Postgres 计数 | ✓ etcd 系 | 💰 + Redis | ⚙ |
| AI token 级限流 | — | — | — | — | 💰 | **✓ 开源** | 💰 | — |
| AI 预算 / 花费核算 | — | — | — | — | 💰 | 💰 API7 | 💰 | — |
| MCP 代理 | — | — | — | — | 💰 `ai-mcp-proxy` | — | **✓ CE** | — |
| 多模型路由 | — | — | — | — | ✓ `ai-proxy` OSS(17 家) | ✓ `ai-proxy` | 💰 | — |

三处最容易看错的边界:

1. **Caddy 的「企业级限流」不在核心里。** 官方模块页把 `http.handlers.rate_limit` 列在 Non-standard,实现是 `mholt/caddy-ratelimit`;核心仓库 issue #7351 就是在求内置。OIDC/OAuth/SAML 全在 caddy-security,响应缓存是插件。核心真正内置的是 ACME(含**内置 ACME 服务端**)、mTLS 四档、`forward_auth`、三种压缩、主动+被动健康检查、OTel、Prometheus、以及「共享存储即弱集群」。
2. **nginx 的缺口一大半在 Plus。** 主动健康检查、`auth_jwt`/OIDC、OTel、缓存清除、`slow_start`、动态后端 API 都是 Plus;而 **sticky cookie 已在 1.29.6/1.29.7 开源**,上游也默认改用 HTTP/1.1 keepalive。HTTP/3 是开源的,但官方文档仍写 experimental 且默认不编译。
3. **Traefik 把认证全家桶放在 Hub。** `forwardAuth`/`basicAuth`/`digestAuth`/`circuitBreaker`/`buffering`/`grpcWeb` 在开源版;JWT/OIDC/LDAP/API key/OPA/Coraza WAF/分布式限流/HTTP 缓存在 Hub API Gateway。

## 三、AI 网关那一层

orbweb 的 `ai_proxy` 现在是:单个 `base_url` + 上游 key 从环境变量注入 + 客户端 key 白名单 + 端点前缀改写(`src/aiproxy.rs`),普通与 SSE 流式都转,不默认重试(见 [14-ai-api-proxy.md](14-ai-api-proxy.md))。

| 能力 | orbweb | 谁有 |
| --- | --- | --- |
| 多供应商路由 / 故障转移 | **✗** | Kong `ai-proxy`(OSS,17 家)、APISIX `ai-proxy`、LiteLLM、KrakenD 💰、Cloudflare Auto Router |
| 虚拟 key + 预算与花费核算 | **✗** | LiteLLM(预算要 DB)、Cloudflare(小时/日/周/月预算 + 超额告警)、KrakenD 💰 |
| **token 级**限流 | **✗** | APISIX `ai-rate-limiting`(**开源**)、LiteLLM、Kong 💰 |
| 响应缓存(相同提问直接命中) | **✗** | Cloudflare AI Gateway、LiteLLM;语义缓存只在付费侧(Kong `ai-semantic-cache`、KrakenD 💰) |
| 护栏 / 提示词模板与脱敏 | **✗** | Kong OSS 有 `ai-prompt-guard`/`-template`/`-decorator`,语义守卫与 PII 脱敏是 💰;LiteLLM guardrails |
| **MCP 代理** | ✓ `ai_proxy.transport: mcp` | KrakenD **CE**、Tyk **CE** 只做「代理 + 鉴权 + 可观测」;Kong 的 `ai-mcp-proxy` 是 💰 |

## 四、缺口的落点与成本

按「与单机自托管定位是否相配」排,不按工作量排。P0/P1/P2 的含义与 [15-http-gateway-roadmap.md](15-http-gateway-roadmap.md) 一致。

| 优先级 | 缺什么 | 证据与理由 | 落点 | 成本 |
| --- | --- | --- | --- | --- |
| ~~P0~~ **已做** | **下游 mTLS** | 六家全有(见矩阵);内网/设备侧最常用 | 落地成 `listen[].tls.client_ca` + `client_auth: off\|optional\|required`(`src/tls.rs::apply_client_auth`,**没动 vendor** —— `TlsSettings` 是 `DerefMut<SslAcceptorBuilder>`)。subject 走 `handshake_complete_callback` 存进 `SslDigest::extension`,请求层读出来写 `X-SSL-Client-DN`/`X-SSL-Client-Verify` 与访问行 `mtls=`/`mdn=`。语义与 [04-features.md](04-features.md)「客户端证书(mTLS)」一致;比 Caddy 少两档的理由写在那一节 | —— |
| ~~P0~~ **已做** | **forward-auth** | **已落**(2027-01-01)。六家全有;Kong 反而把它做成付费(`request-callout`)。一次外部子请求换掉整个认证生态(OIDC/OAuth2/OPA 都交给专门服务),与「不引 DB、不做控制面」一致 | 落地的是 location 级 `auth_request: URL \| {url, timeout, pass_headers, ca_file}`:2xx 放行、非 2xx 原样透传、连不上必拒。原计划里的 `headers?`/`body?` 都没做 —— 转发请求头是默认行为(只减逐跳那十格),转发请求体与流式回源、`max_body_size` 冲突;超时用自己的 `timeout`(默认 1s),不借 `read_timeout`。`tmp/auth_check.sh` 62 项断言 | —— |
| ~~P1~~ **已做** | **CORS** | Kong/APISIX/KrakenD/Envoy 都当基本盘,只有 nginx 要手拼 | **已落**(2027-01-02):`location.cors: {origins, methods, headers, credentials, max_age}`,预检 204 不回源、排在凭据类闸之前,回具体源时缓存键自动带 `Origin`。见 [04-features.md](04-features.md) 的 CORS 一节与 [WORKLOG.md](../WORKLOG.md) 6.166 | 小 |
| ~~P1~~ **已做** | **熔断(错误率开闸 + 半开)** | **已落**(2027-01-02)。Traefik/APISIX/KrakenD CE/Envoy 开源都给了,只有 Kong 收费;orbweb 以前只有「按次失败冷却」(`fail_timeout`/`fall`/`rise`),那是「一台后端」的粒度,全组都坏时每条请求仍要把整组试一遍才回 502 | **已落**:`upstreams.*.circuit: {enabled, error_rate, minimum_requests, window, open_for, probes}`,默认关。没复用 `src/limits.rs`(那张表是惰性令牌桶,按 key 记账,与「一个上游一组滚动窗口 + 开闸清零」不是一回事);半开只放 `probes` 条、低样本靠 `minimum_requests` 拦、下游方向的失败不算后端失败、不可重放请求的重试策略未动。见 [04-features.md](04-features.md) 的「熔断」与 [WORKLOG.md](../WORKLOG.md) 6.169 | 中 |
| ~~P1~~ **已做** | **对外流量切分(灰度)** | **已落**(2027-01-02)。15 已列为 P1;以前 `weight` 只在同一 upstream 内分配后端,新版本只能靠「再建一个 upstream 但没人引用它」 | **已落**:`locations[].split: {key, salt, rules, weights}` —— 组与组之间按固定点空间(`hash(salt+身份) % 10000`)摊请求,改权重只动边界、换盐才重洗;`rules` 按精确的头/cookie 值钉桶;切不出来(身份缺失)走 location 自己的 `upstream`;缓存按桶分键。见 [04-features.md](04-features.md) 的「对外流量切分」与 [WORKLOG.md](../WORKLOG.md) 6.170 | 中 |
| ~~P1~~ **已做** | **MCP 代理** | **已落**(2027-01-02)。别人刚起步,且开源侧只做「代理 + 鉴权 + 可观测」;orbweb 的 `ai_proxy` 骨架已经对得上 | **已落**:`ai_proxy.transport: mcp`。回源那一侧一个字没改(单上游、`retries: 0`、证书按名校验、长读超时、SSE 不缓冲、两把密钥的隔离与白名单);改的只有两处 —— 网关自己落笔的错误正文换成 JSON-RPC 2.0(`id` 置 null,码 `-32001`/`-32002`/`-32600`),进门多查 HTTP 方法(只收 GET/POST/DELETE)与 `Accept`(POST 要同时能吃 JSON 与流)。见 [14-ai-api-proxy.md](14-ai-api-proxy.md) 的 MCP 一节与 [WORKLOG.md](../WORKLOG.md) 6.172。**没做**:按 JSON-RPC 方法做准入(要读正文)、多地址下的会话粘性 | 小-中 |
| ~~P2~~ **已做** | **自定义错误响应** | **已落**(2027-01-02)。`error_page` 机制以前不存在,403/429/404/502 的文案不可控 | **已落**:`error_page: [{statuses, file, body, content_type}]`,站点级一份、location 级整块替换。覆盖网关自己落笔的两条出口(静态那条与回源失败那条),`Retry-After` / `WWW-Authenticate` / 请求号 / CORS 这些协议要求的头换不掉;两条划线写进文档:后端自己回的码不动(nginx 默认 `proxy_intercept_errors off` 同侧)、状态码不改写(改了访问行会与客户端拿到的码分叉)。见 [04-features.md](04-features.md) 的「自定义错误响应」与 [WORKLOG.md](../WORKLOG.md) 6.171 | 中 |
| ~~P2~~ **已做** | **OpenTelemetry 追踪** | 除 nginx(Plus 模块)外都有 | **已落**(2027-01-02,**一个依赖都没引** —— 离线缓存里没有 otel 栈,于是自写 OTLP/HTTP 的 JSON 编码 + 手写一次 POST):**没走 otel SDK 反而把口径逼清楚了** —— 采样在上游带来的 `traceparent` 与 trace id 本身之间定(每一跳答案一致),5xx 一律导出;请求路径上只有 `try_send` 进**有界**队列,满了丢并计数,导出在自己的线程上带超时,collector 拒收 20 发全过、导出线程被按住两秒 300 发全过(`tmp/trace_check.sh` 47 项断言)。脱敏的界线:属性里没有 query,也没有 `Authorization`/`Cookie` 的值。见 [21-tracing.md](21-tracing.md) 与 [WORKLOG.md](../WORKLOG.md) 6.174 | 中 |
| **P2** | **AI:token 计量与预算 / 响应缓存 / 多模型路由** | 开源先例只有 APISIX 的 token 限流;预算与计量在别处都是付费 → 轻量版就是差异化 | **预算的存储已拍板**(2027-01-02,见 [11-roadmap.md](11-roadmap.md) 的 AI 一节):进程内「软预算」,不落盘、不引外部存储、明写不是账单;计量要读响应的 `usage`,所以按 location 显式打开、默认关。响应缓存同样要先解决 SSE 边界 | 中-大(**代码未写**) |
| **P3** | **HTTP/3** | Pingora 官方特性页只列「Http 1.x and Http 2」,依赖树里没有 QUIC 栈 —— 不是本层能补的;Kong 也没有 h3 | 等 pingora 上游;真要上,`quic_retry` 那类地址验证必须默认开(nginx 默认 `off`) | 不在本层 |
| **P3** | **PROXY protocol v2** | 现在 `real_ip_from` 解 XFF 已覆盖常见拓扑 | 只有被放在四层 LB 后面才需要 | 小,但没需求 |

## 五、明确不跟

k8s CRD / Gateway API、DB-less 控制面与集群状态共享、开发者门户与 API 产品化、Lua/WASM 插件体系、内置 WAF、分布式限流。

最后一条与「默认不做 per-IP 防御」同一个理由:它们要的是集群,而 orbweb 的构造是**单机 + 文件配置 + 零空窗重启 + 无外部状态**;引 DB 会把「配置即全部状态」这个性质弄丢。WAF 交给前置或专门服务,内置只会把责任揽进一个没有规则维护能力的进程里。

## 六、撤回与更正

- **h2 上的 WebSocket 不算缺口。** Envoy 要走 Extended CONNECT 且 `allow_connect` 默认关、`allow_extended_connect` 仍是 alpha;Pingora 的 `PeerOptions…h1_upgrade = Preserve` 官方标注「RFC 不合规,风险自负」。orbweb 现在的行为(h2 里不许出现 `Upgrade`,浏览器自己退回 h1 建隧道)在合规那一侧。
- **SSE 不比 HAProxy 差。** HAProxy 3.5 的新特性是「对 SSE/NDJSON 自动降缓冲」;orbweb 在 `src/proxy.rs` 把 `text/event-stream` 当「戴着 200 的无限响应」处理(不计入停机在途、不套慢请求与缓冲处理),`src/config.rs` 还会为「给 `text/event-stream` 开压缩」专门报错。

## 七、未核实清单(2027-01-01)

Caddy 的 circuit breaker 与 mirror 是否核心内置;Traefik Proxy(非 Hub)主动健康检查从哪个版本起;HAProxy 的 OTel 与 brotli/zstd 在 OSS/Enterprise 的归属;nginx 的 gRPC-Web;KrakenD 的 HTTP/3;Tyk 的 TLS 与 AI 两节(调研在 §4.4 截断);Portkey/Helicone 完全未查。这些格子在上表写「未核实/未查到」,不要当结论引用。

## 八、来源

- Caddy:[功能总表](https://caddyserver.com/features) · [Caddyfile 指令与顺序](https://caddyserver.com/docs/caddyfile/directives) · [`tls` 的 `client_auth` 四档(request / require / verify_if_given / require_and_verify)](https://caddyserver.com/docs/caddyfile/directives/tls) · [模块页的 Non-standard 标记](https://caddyserver.com/docs/modules) · [核心缺限流的 issue #7351](https://github.com/caddyserver/caddy/issues/7351) · [caddy-ratelimit](https://github.com/mholt/caddy-ratelimit)
- Traefik:[v3 中间件总览](https://doc.traefik.io/traefik/v3.7/middlewares/http/overview/) · [Hub 功能矩阵](https://doc.traefik.io/traefik-hub) · [forwardAuth](https://doc.traefik.io/traefik/reference/routing-configuration/http/middlewares/forwardauth) · [circuitBreaker](https://doc.traefik.io/traefik/v3.7/reference/routing-configuration/http/middlewares/circuitbreaker)
- nginx:[ngx_http_v3_module](https://nginx.org/en/docs/http/ngx_http_v3_module.html) · [Plus 主动健康检查](https://docs.nginx.com/nginx/admin-guide/load-balancer/http-health-check) · [1.29.6/7 开源 sticky](https://blog.nginx.org/blog/nginx-oss-1-29-6-and-1-29-7-open-sourced-session-persistence-multipath-tcp-and-more) · [Plus JWT](https://docs.nginx.com/nginx/admin-guide/security-controls/configuring-jwt-authentication) · [Plus OTel 模块](https://docs.nginx.com/nginx/admin-guide/dynamic-modules/opentelemetry)
- Envoy / Envoy Gateway:[HTTP filter 清单](https://gateway.envoyproxy.io/latest/api/extension_types) · [全局限流](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/other_features/global_rate_limiting) · [RBAC](https://www.envoyproxy.io/docs/envoy/latest/configuration/http/http_filters/rbac_filter) · [自适应并发](https://www.envoyproxy.io/docs/envoy/latest/configuration/http/http_filters/adaptive_concurrency_filter) · [HTTP/3 与 BoringSSL 约束](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/http/http3) · [升级与 Extended CONNECT](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/http/upgrades)
- HAProxy:[stick tables](https://www.haproxy.com/documentation/haproxy-configuration-tutorials/proxying-essentials/custom-rules/stick-tables) · [runtime API `set table`](https://www.haproxy.com/documentation/haproxy-runtime-api/reference/set-table) · [OCSP 装订](https://www.haproxy.com/documentation/haproxy-configuration-tutorials/security/ssl-tls/ocsp-stapling) · [新特性(SSE 降缓冲、QUIC)](https://www.haproxy.com/documentation/haproxy-configuration-tutorials/latest/whats-new/)
- YARP / Pingora:[YARP HTTP/3](https://learn.microsoft.com/en-us/aspnet/core/fundamentals/servers/yarp/http3?view=aspnetcore-11.0) · [Pingora 特性页(只列 HTTP/1.x 与 HTTP/2)](https://docs.rs/pingora/latest/pingora/) · [Pingora peer 选项与 `h1_upgrade`](https://github.com/cloudflare/pingora/blob/main/docs/user_guide/peer.md)
- Kong:[OSS 插件目录(开源与否的判据)](https://github.com/Kong/kong/tree/master/kong/plugins) · [插件阶段与优先级](https://developer.konghq.com/gateway/entities/plugin) · [OIDC 的 Enterprise only 标记](https://docs.konghq.com/plugins/openid-connect) · [限流三策略](https://developer.konghq.com/gateway/rate-limiting/strategies) · [ai-proxy](https://developer.konghq.com/plugins/ai-proxy) · [不支持 HTTP/3 的安全公告](https://developer.konghq.com/support/security/security-advisory-cve-2026-40460)
- APISIX:[插件全集](https://apisix.apache.org/plugins) · [插件阶段与 `_meta.priority`](https://apisix.apache.org/docs/apisix/terminology/plugin) · [HTTP/3 只下行且标实验](https://apisix.apache.org/docs/apisix/http3) · [ai-rate-limiting](https://apisix.apache.org/docs/apisix/plugins/ai-rate-limiting) · [standalone 无 etcd 模式](https://apisix.apache.org/docs/apisix/deployment-modes)
- KrakenD:[CE 与 EE 的边界](https://www.krakend.io/docs/enterprise/ai-gateway/) · [MCP Gateway(CE 也有)](https://www.krakend.io/docs/enterprise/ai-gateway/mcp-gateway/) · [token 预算控制(EE)](https://www.krakend.io/docs/enterprise/ai-gateway/budget-control/) · [OTel](https://www.krakend.io/docs/telemetry/opentelemetry/)
- Tyk:[CE / Self-Managed / Cloud / Hybrid 逐格对比](https://tyk.io/docs/apim) · [插件三模型](https://tyk.io/docs/api-management/plugins/overview)
- AI 网关:[LiteLLM 网关能力](https://docs.litellm.ai/docs/simple_proxy) · [LiteLLM 预算](https://docs.litellm.ai/docs/proxy/budgets) · [Cloudflare AI Gateway 功能](https://developers.cloudflare.com/ai-gateway/features) · [其缓存](https://developers.cloudflare.com/ai-gateway/features/caching)
