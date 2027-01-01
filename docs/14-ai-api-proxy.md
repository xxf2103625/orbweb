# OpenAI 兼容 AI API 代理

**状态:已实现。** 七步全落(2026-12-31):域名后端与刷新、`ai_proxy` 字段与校验与由 `base_url` 编译出的回源池、客户端 `Bearer` 闸门、前缀映射(`base_url` 不写路径前缀就原样转发)与凭据替换、失败路径实测、管理口与页面(第四个选项「AI 网关」)、端到端夹具 `tmp/ai_check.sh`(36 项断言,macOS 与 aarch64 / x86_64 容器各跑过一遍)、回源协议夹具 `tmp/aih2_check.sh`(10 项)、域名刷新夹具 `tmp/dnsrefresh_check.sh`(12 项,只在容器里跑)。各步的实测数字在文末「落地进度」几节。**没跑过的**:部署机真机(部署机上跑的还是旧 schema 的构建,不认 `ai_proxy`;那台机器没有 cargo/x86 编译环境,要验得先送一个新二进制过去,而那是部署动作)。回源**默认提议 HTTP/2**(`ALPN h2,h1`),网关不选 h2 就回退 h1,两边都由源站的访问日志作证(`tmp/aih2_check.sh`);通用反代路径的 h2 四格见 WORKLOG 6.117(orbweb 静态 h2 比 h1 慢 10.3%、反代慢 6.7%),那是吞吐口径,不是 ai 网关回源的数字。 本文是功能设计与实测记录;字段的权威口径见 [03-config-reference.md](03-config-reference.md) 的 `ai_proxy` 一节。

## 最简配置草案

假设已有 TLS listener `https` 和覆盖 `ai.example.com` 的证书。下面就是可运行的写法(字段语义见 `docs/03`,行为边界见 `docs/04`):

```yaml
sites:
  - name: ai
    server_names: [ai.example.com]
    listen: [https]
    locations:
      - path: /v1/
        read_timeout: 5m
        ai_proxy:
          base_url: https://api.openai.com/v1
          upstream_api_key_env: OPENAI_API_KEY
          client_api_key_env: ORBWEB_AI_CLIENT_KEY
```

客户端使用 `https://ai.example.com/v1` 作为 Base URL,将网关密钥放在 `Authorization: Bearer …` 中。这里的 `OPENAI_API_KEY` 和 `ORBWEB_AI_CLIENT_KEY` 是**环境变量名**,不是密钥本身;服务进程从自己的运行环境读取变量值。更换服务商时修改 `base_url` 与上游密钥即可,无需为每个 API 单独写路由。也可用其他提供 OpenAI 兼容 HTTP API 的服务,但实际模型、端点和字段取决于该服务。

两个密钥字段同时存在时,网关先用 `client_api_key_env` 指向的值验证客户端,再用 `upstream_api_key_env` 指向的值替换发往上游的 Bearer 凭据;不把客户端网关密钥发给上游,也不把上游密钥返回给客户端。只写其中一个字段是配置错误,缺少或为空的环境变量也必须拒绝配置,不能退化为匿名转发。客户端认证失败时,网关在联系上游之前返回 401。

两个密钥字段都不写时,采用**客户端自带上游密钥**的透传模式:`Authorization` 按客户端所发内容转交给固定上游,网关不替它验证该密钥。此模式不能依靠 Orbweb 的 AI 代理功能限制谁能发请求;对外部署仍须根据需要另配访问控制和限流。

## 路径和协议

- `base_url` 为固定的绝对 HTTP(S) URL,可以包含上游路径前缀,不可包含用户名、密码、query 或 fragment。HTTPS 校验上游证书和主机名,并使用该主机名作为 SNI 和上游 Host;明文 HTTP 仅用于明确允许的不安全部署,配置时应告警。绝不由客户端请求决定回源主机。
- location 的 `path` 是本地前缀。去掉这个前缀,将剩余路径接到 `base_url` 的路径之后,连接处恰好一个 `/`,保留客户端 query。例如 `/v1/chat/completions?x=1` 转到 `https://api.openai.com/v1/chat/completions?x=1`,不会变成 `/v1/v1/…`。匹配前仍遵循 Orbweb 既有的路径归一化规则。
- 方法、请求体和上游响应按 HTTP 代理语义透传,不改写 `model`、消息、工具调用或供应商自定义字段。首批验收覆盖 `GET /v1/models`、`POST /v1/chat/completions`、`POST /v1/responses` 和 `POST /v1/embeddings`;同一路径前缀下的其他 HTTP 端点也按相同规则转发,但不能据此承诺所有供应商或端点都已验证。
- 支持普通 JSON 与 SSE 流式响应。SSE 字节到达后持续向客户端转发,不等待整份响应、不要求特定结束标记,默认不额外压缩或缓存;HTTP 分块边界不保证与 SSE 事件边界一致。客户端断开时停止回源并释放资源。`read_timeout` 是上游读取空闲超时,不是整次生成的总时长;长时间无数据的模型应按需调大。
- 上游 HTTP 状态码、错误体和响应头按代理语义透传,不把 429 或 5xx 改成成功。网关自身在响应头尚未发送时返回非成功状态和 OpenAI 风格的 `error` 对象;响应已经开始后若上游断流,只能结束连接,不能再伪造新的 JSON 错误或成功结尾。
- AI 请求可能产生费用或副作用,默认不自动重试或切换供应商,包括超时和流式中断。后续若支持重试,必须明确请求是否已发出、是否可重放以及重复计费风险;不能在已有流式输出后偷偷重放。

## 凭据与运行边界

- 不把真实密钥写入 YAML、访问日志、错误日志、指标、UI 或 Admin API 输出,也不记录 prompt、响应正文或完整 query。环境变量只由部署系统注入服务进程;环境文件应限制读取权限,避免提交到仓库。环境变量本身也不是秘密管理系统,仍需保护进程和部署环境。
- 启动和使用相同环境的配置检查必须验证字段组合与环境变量;诊断只显示变量名,不显示值。进程的环境不会因外部修改而自动更新,轮换环境变量密钥需要让服务进程以新环境重新启动。配置应用失败时保留原有有效配置,不得清空密钥或放开认证。
- 域名 Base URL 需要新增可控的 DNS 解析和刷新能力:配置检查不依赖外网查询;运行时解析失败须明确报错并可观测,旧地址保留必须有时限。现有 `upstreams.*.servers` 只接受数字 `IP:port`,不能把上面的域名直接写到该字段冒充支持。
- 不自动跟随上游重定向,避免将凭据转发到另一个地址;上游 3xx 按响应透传。默认不缓存 AI 响应,也不从正文推测 token 用量或费用。
- 本设计只定义固定上游、标准 Bearer 鉴权和 HTTP 透传。模型名称映射、多供应商自动切换、计费与配额、供应商专有认证或协议转换不属于首批承诺。配置生效所需的热加载或重启边界在实现时明确,不预先承诺在线新增上游。

## 验收标准

1. 固定密钥模式下,合法客户端请求到达预设上游并使用上游密钥;缺失或错误的客户端密钥得到 401,上游未收到请求。两个密钥都不写时,客户端自己的凭据原样到达上游。
2. 校验不同 `base_url` 尾斜杠、不同 API 路径及带 query 的请求,确认不会重复 `/v1`、丢参数或跨越到客户端指定的主机。非法 URL、单独配置一个密钥字段及缺失环境变量均被拒绝。
3. 用真实的 OpenAI 兼容客户端和可控测试上游,验证上列四种端点的正常响应与上游 4xx/5xx;检查请求体和供应商自定义字段未被改写。
4. SSE 上游分多次发送事件时,客户端在上游结束前就能收到数据;测试上游静默超时、途中断流和客户端取消,确认不整包缓冲、不重试、不伪造成功结尾。
5. 验证 TLS 名称及证书错误、DNS 失败、上游重定向和密钥轮换;检查日志、指标、配置接口及错误信息不包含凭据、prompt、响应正文或完整 query。

## 实现方案(2026-12-31)

结论摆前面:**这个功能九成是既有零件的组合,真正的新代码只有三处 —— 域名后端、走环境变量的密钥、客户端 Bearer 闸门。** 而这三处之所以要包成一个 `ai_proxy:` 块,不是因为省事,是因为「不把客户端密钥发给上游」「不自动重试」这两条**不能靠调用方记得写配置来保证**,只能由构造本身保证。

### 一、现成可用的部分(逐条核过,带行号)

| 需要的能力 | 现在就有 | 位置 |
| --- | --- | --- |
| 回源 HTTPS、SNI、证书校验、自定义 CA、回源 h2 | `upstreams.*` 的 `tls`/`sni`/`verify_cert`/`ca_file`/`h2`;`ai_proxy` 只带 `tls`/`sni`/`h2` 与强制的 `verify_cert` —— 证书走系统信任链,不带 `ca_file` | `src/config.rs:729-735`;编成 peer 选项 `src/pool.rs:245-297`,落到 peer `src/pool.rs:490-501` |
| 「等下一个字节」的长超时(`5m`) | location 级 `read_timeout`(humantime) | `src/config.rs:876-890`;覆写 peer `src/proxy.rs:862-872` |
| 换掉发往上游的 `Host` | `host_rewrite` | `src/proxy.rs:943-945`,且不会被 pingora 的 authority 回写冲掉(`proxy_h1.rs:87` → `proxy_common.rs:210-215`) |
| 剥掉客户端 `Authorization` | `clear_request_headers` | `src/proxy.rs:932-934` |
| 往上游塞固定头 | `request_headers`(set) | `src/proxy.rs:935-938` |
| 请求体不整体进内存、超限 413、超限不重试 | `max_body_size` + 流式计数 | `src/proxy.rs:705-721`、`797-818` |
| SSE 不参与退出排空、不算「慢请求复读」 | `is_event_stream` 两处判定 | `src/proxy.rs:1036-1043`(提前 `release`)、`1499-1516` |
| 带 `Authorization` 的请求不进响应缓存 | 缓存准入直接排除 | `src/proxy.rs:1790-1792` |
| 限流、IP/CIDR 准入、basic auth 三道闸 | `run_gates` | `src/proxy.rs:367-478`(相位:limits → basic_auth → acl) |
| 常量时间比较密钥 | `secret_matches` | `src/admin.rs:1571` |
| 按上游维度的耗时/尝试数/健康度指标 | `orbweb_upstream_*`、`orbweb_backend_healthy` | `src/metrics.rs:562-598` |
| 访问日志不含请求头 | 日志是固定字段白名单,`Authorization` 不在其中 | `src/logging.rs:78-108`、`src/proxy.rs:1466-1496` |

`orbweb_upstream_attempts_total` 还能当「默认不重试」的证据:AI location 上它应当恒等于请求数,夹具就按这个断言。

### 二、必须新写的三件事

**1. 域名后端。** `upstreams.*.servers` 现在只收数字 `IP:port`(`src/config.rs:1855-1867` 的 `parse::<SocketAddr>()`)。不能简单放开:pingora 的 `HttpPeer::new` 里是 `address.to_socket_addrs().unwrap()`(`vendor/pingora-core/src/upstreams/peer.rs:718-722`)—— 在 async worker 上做**阻塞 getaddrinfo**,并且**解析失败直接 panic**。所以:

- 自己解析,解析放进 `spawn_blocking`(和 6.106 静态 I/O 同一个理由:未知延迟的 I/O 不占 worker),结果存成带 TTL 的地址表;
- 交给 pingora 的永远是**数字地址**(`HttpPeer` 的 `_address` 是公开字段,必要时直接改写),绝不把主机名交给那条 `unwrap()`;
- 地址表要有后台刷新与「旧地址最多用多久」的上限(设计里承诺过),刷新不在请求路径上;
- 解析失败要让请求明确失败并计数,不能悄悄一直用无限旧的地址。

这一处**不只服务 AI 代理**:任何「后端是域名」的部署都要它,所以做成 `upstreams.*.servers` 能收 `host:port`(配一个解析策略子字段),AI 代理只是它的一个使用者。注意 `upstreams:` 在结构指纹里(`src/reload.rs:205-230`),动这块属于「要正常重启」那一侧;`sites:` 不在指纹里(`src/reload.rs:141-231`),`ai_proxy` 这个 location 字段本身属于 reload 那一侧 —— 前提见文末那条注意。

**2. 走环境变量的密钥。** 两个用途:替换发往上游的 `Bearer`,以及校验客户端带来的 `Bearer`。

- 值只从环境变量读,`Config` 结构体里只存**变量名**。管理口的 `GET /config`、`GET /sites/{name}` 回的是文件原文(`src/admin.rs:399`、`403` → `2264`、`2300-2307`),所以只要值不进 YAML,管理员会话里也就看不到它 —— 这是「密钥只走环境变量」在现有代码里的真实理由,文档别写成「有脱敏」(全仓没有脱敏层,只有常量时间比较)。
- 缺失、为空、两个字段只配一个,都在 `check` 阶段拒绝;诊断只打印变量名。轮换 = 用新环境重启进程(进程环境不会自己变)。
- 闸门放在 `run_gates` 里 limits 之后、basic_auth 旁边(同一相位族:先限流再做密钥比较,免得拿慢比较当放大面);401 的响应体用 OpenAI 风格的 `error` 对象,并且**在联系上游之前**返回。

**3. 前缀映射(默认不改写)。** `rewrite` 的模板只有 `$host`/`$scheme`/`$uri`/`$path`/`$query`/`$request_uri`(`src/proxy.rs:2124-2164`),没有「去掉命中的 location 前缀」这一档,所以 `/openai/` → 上游 `/v1/` 表达不出来。方案是给 `ai_proxy` 自己做这一步(复用 `routing_path` 的归一化结果,拼接处恰好一个 `/`,query 原样保留),**不扩 `rewrite` 的变量表** —— 那张表是 nginx 口径,塞一个非 nginx 变量会让文档更难解释。

### 三、由构造保证、而不是由配置保证的几条

`ai_proxy` 在 `check` 阶段直接拒掉/改掉这些组合,不给「忘了配」留空间:

- **`retries` 强制 0**:默认是 2(`src/config.rs:766`),而 `fail_to_connect` 的重试不看方法(`src/proxy.rs:1281`)—— 一次连接失败的重试可能上游已经生成过一次计费。`next_upstream` 在 AI location 上同样无意义,配了就拒。
- **压缩与缓存直接拒**:`gzip`/`brotli`/`zstd` 会连 `text/event-stream` 一起压(orbweb 侧只看 `Accept-Encoding`,`src/cache.rs:270-300`;`^text/` 的白名单在 pingora 里),SSE 被压就要等缓冲;`cache:` 也不该出现在 AI location 上。
- **`base_url` 严格解析**:绝对 HTTP(S)、可带路径前缀、不得有 userinfo/query/fragment;明文 http 给 warn;回源主机只来自 `base_url`,绝不由请求决定。
- **不跟随重定向**:上游 3xx 原样透传(现在也没有跟随逻辑,这条是「别加」)。
- 两个密钥字段要么都给要么都不给;都不给是「客户端自带上游密钥」的透传模式,此时网关不做客户端认证,文档要写明它不限制谁能用。

### 四、与设计草案的两处冲突(按实情订正,不改行为)

1. 设计说「不记录完整 query」,但访问日志的 `path` 字段就是 `request_target`(路径 + `?query`,`src/proxy.rs:2100-2106`;归一化改写过时还多存一份 `raw_target`)。**决定:保留现状。** 理由:OpenAI 兼容 API 的凭据在 `Authorization` 头里,而头从来进不了日志(白名单机制);为 AI 单独关掉 query 会造成「同一站点两种 location 两种日志形状」这种难解释的差异。真要收口就单开 `log_query: false`,不属于首批。
2. 设计说「域名 Base URL 需要新增可控的 DNS 解析」,但没写清**为什么不能直接用 pingora 的名字构造 peer** —— 见上面第 1 点的 `unwrap()`。这条写进实现约束,免得实现时顺手 `HttpPeer::new("api.openai.com:443", …)` 把 panic 引进请求路径。

### 五、落地顺序与每步的验收

| 步 | 内容 | 验收 |
| --- | --- | --- |
| 1 | 域名后端 + 解析表(TTL、刷新、旧地址上限、失败计数) | 单测:数字地址不查 DNS、解析失败不 panic;夹具里上游用 `localhost:port` 跑通端到端 |
| 2 | `ai_proxy` 字段、`check` 校验、编译成内部上游组(复用 `UpstreamView` 与 `runtime.pools`) | `configdocs` 那条「完整实例覆盖字段全表」的单测要过(`src/configdocs.rs:646`),即 `docs/03` 的 location 表与 `conf/full-example.yaml` 同步;`check` 对缺变量、半套密钥、带 query 的 `base_url` 逐个点名 |
| 3 | 客户端 Bearer 闸门 + 401 的 OpenAI 错误形状 | 夹具断言:错密钥 401 且**上游一条请求都没收到**;对密钥时上游收到的 `Authorization` 是上游密钥而不是客户端密钥 |
| 4 | 前缀映射与凭据替换 | 夹具断言 `/openai/chat/completions?x=1` → 上游 `/v1/chat/completions?x=1`,不出现 `/openai/v1`、不丢 `x=1` |
| 5 | 流式与失败路径 | 上游分多次 flush 的 SSE:客户端在上游结束前就收到数据;静默到 `read_timeout`、途中断流、客户端取消三种都验,断言不重试(`orbweb_upstream_attempts_total` 等于请求数)、不伪造成功结尾 |
| 6 | 管理口与 UI | `readiness_details`(`src/admin.rs:685-720`)按 `locations[].upstream` 汇总健康度,AI location 要算进「有上游」;`web/src/siteForm.ts` 的 `Serves` 是 `"upstream"｜"root"｜"none"`(第 15 行),扩第四个值要同改 `readSiteForm`/`renderServes`/`servesLines`/`applySiteForm`/`siteFormUnchanged` 五处,外加 `web/src/newSite.ts:41-57` 与 `SiteFormModal.tsx` 的单选 |
| 7 | 文档与夹具收尾 | `docs/03`、`docs/04`、`docs/10`(若加了 DNS/闸门计数)、本文状态改「已实现」;新夹具 `tmp/ai_check.sh` 以 `tmp/logs_check.sh` 为骨架(多端口预留 + `has`/`hasnt`),流式上游照抄 `tmp/shutdown_check.sh:18-58` 那种自己写 chunk 帧的写法,再加一条「访问日志与错误日志里 grep 不到 `Bearer`」 |

首批不做的仍然不做:模型名映射、多供应商切换、计费与配额、供应商专有认证、协议转换、跟随重定向、任何自动重试。

:::important 生效方式已核实:新增 `ai_proxy` 是**正常重启**,不是 reload
`Pools::prepare` 在 reload 时对没见过的上游名直接拒绝 —— `upstream \`X\` is new; restart the process to apply`(`src/pool.rs:779-785`),上游组只在启动时由 `build_pools` 建,之后 reload 只换已有组的后端集合。所以「给某个 location 加一条 `ai_proxy`」或「换它的 `base_url` 主机」都要正常重启才能生效。这不是 bug,但必须按实情写进 `docs/03` 的生效方式列,不能沿用「reload 即可」。
:::

### 第 1 步的落地进度(2026-12-31)

第 1 步拆成两半,先落的是**能用**的那一半:

- **已落**:`servers` 收 `host:port`(含 `[ipv6]:port`),`src/dns.rs` 负责语法与解析,`pool.rs::expand_servers`
  在建池与 reload 发布时把域名展开成排序去重的数字后端 —— 主机名绝不进 `Backend::new_with_weight`,
  因此绝不碰 `HttpPeer::new` 那条 `unwrap()`。`orbweb check` 只判语法不查外网 —— 一台断网的机器也要能把
  配置验过去,解析留给建池与刷新。
- **已落(第 1 步后半,同日稍后)**:后台刷新。`Pools::refresh_dns` 每 60 s 把含域名的池重新解析一次,
  解析在 `spawn_blocking` 里(getaddrinfo 是阻塞调用),集合真的变了才发布 —— 发布走的是原地换
  `PoolGeneration`(`Pools::republish_pools`:`tables` 与 `certs` 原样带着,只换 `pools`),不走整轮 reload。
  后台服务 `dns-refresh` 只在真有域名后端时才注册(`build_pools` 末尾判断)。
  容器端到端实测:把 `/etc/hosts` 里的名字从 `127.0.0.1` 改到 `127.0.0.2`,一个节拍内日志
  `upstream 'rotating': dns refresh, backends now 127.0.0.2:41199`,请求从 backend-A 变成 backend-B,
  全程没有 reload 也没有重启。

:::important 对设计里「旧地址保留必须有时限」这一条,实现有意不打折
解析失败时**继续用上一批地址**,只把日志从 warn 升到按窗的 error(超过 3 分钟)。理由:把还能用的地址
摘掉,会把一次 DNS 抖动变成整站不可用;而「时限」真正要防的是名字被改成不可路由的地址,那种情况下
新地址本身就错,摘掉旧地址同样救不回来。代价写进 `docs/03`:老地址没有硬上限。这一条与设计草案有意
不同,按实情记在这里。
:::

**第 1 步还差的**:解析失败次数、地址年龄、后端地址数这几项**指标**(现在只有日志),以及 `ai_proxy`
真正要用时按需解析的路径。都不阻塞第 2 步。

### 第 2 步的落地进度(2026-12-31)

已落(`src/aiproxy.rs`、`src/config.rs`、`src/main.rs`、`docs/03`、`conf/full-example.yaml`):

- `ai_proxy:` 三个字段(`base_url` / `upstream_api_key_env` / `client_api_key_env`),`LocationConfig` 带
  `deny_unknown_fields`,写错键名是解析错误。
- `base_url` 严格解析:只收绝对 `http(s)://host[:port][/path]`,拒 userinfo、query、fragment、端口 0、
  **IP 字面量**(证书要按名字校验,按地址写的上游没有名字可校验)、前缀里带空格/控制字符/`%` 的写法。
  尾斜杠只算一次,主机转小写。
- **由构造保证**那几条落在 `synthesize_upstream`:`retries: 0`、`verify_cert: true` + SNI 取 `base_url`
  主机、没有主动健康检查、`read_timeout` 取 5 分钟(location 上写了仍覆盖它)。
- 编译成**真的上游组**(名字 `ai#<站点>#<下标>`)并把 location 的 `upstream` 指过去 —— 于是回源 TLS、
  证书校验、超时、健康状态、`/status`、`orbweb_upstream_*` 指标全部沿用既有那套,新代码只剩第 3、4 步
  那两件事。名字由站点名 + 下标决定,同一份配置每次同一个名字;改了 `base_url` 主机或挪动 location
  顺序就换名字,正好和「要正常重启」一致。
- 互斥与禁配:`upstream`/`return`/`root`/`alias`/`rewrite`/`cache`/`gzip`/`brotli`/`zstd` 与它同处一地
  都是错误;两个密钥字段只给一个是错误;变量名写成 `${FOO}` 这种是错误(一个不可能存在的名字等于把
  替换模式永久锁死,而报错只会说「变量没设置」)。
- 透传模式(两个都不给)是**告警**:它不限制谁能用。

四处与方案原文不同,按实情订正:

1. **缺环境变量在 `check` 是告警,在启动是错误**(方案写「都在 check 阶段拒绝」)。理由和「`check` 不查
   DNS」是同一条:预检不该依赖进程环境 —— 一台没导出变量的机器也要能把语法验过去。拒绝落在
   `cmd_run`(`Config::ai_key_env_missing`),继续跑要么退化成匿名转发、要么把客户端密钥原样发给上游,
   两种都不许起。
2. **`base_url` 的主机必须是域名**,IP 字面量直接拒(方案只说「严格解析」)。
3. **回源提议 HTTP/2,谈不成回退 h1**:合成池写 `h2: endpoint.tls`,`src/pool.rs` 把它映射成 ALPN
   `h2,h1` —— 网关在握手里有决定权,它不选 h2 就照旧走 h1;明文 `base_url` 连 ALPN 都没有,永远是 h1。
   所以打开 h2 不是赌上游支持什么,回退是握手谈出来的。
4. **回源池的 `read_timeout` 取 5 分钟**而不是继承上游默认的 30 秒 —— 推理模型能在第一个字节之前静默
   一分钟以上,30 秒会把一次正常的长思考判成超时。

验证:macOS `cargo fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 0 lint、
`cargo test --offline --locked` 411 passed / 0 failed;Linux 容器 `cargo test --offline --locked --bin orbweb`
414 passed / 0 failed。新增 14 条测试(`src/aiproxy.rs` 8 条:base_url 的正反例、合成池的重试/证书/
超时、三种密钥模式、变量名语法、内部名稳定;`src/config.rs` 6 条:合成出池并指过去、半套密钥被点名、
`${FOO}` 被拒、base_url 写坏时不多报「缺动作」、`ai_proxy` 与 `upstream` 同时写被拒、缺变量在 check 是
告警而启动名单里有它)。**没跑**:第 3 步之前的端到端(现在请求已经会打到 `base_url`,但凭据与路径映射
还没做,夹具留到第 5 步一起写);部署机真机。

### 第 3、4 步的落地进度(2026-12-31)

闸门与凭据替换、前缀映射一起落 —— 只做闸门会留下「验完客户端密钥再把客户端密钥原样发给上游」这种半套状态。

- 闸门在 `run_gates` 里 limits 之后、basic_auth 旁边:先限流再做密钥比较,不给人拿慢比较当放大面的机会。
  比较用 `admin::secret_matches`(常量时间,和会话令牌同一把尺子)。401 的响应体是 OpenAI 的 `error` 形状
  + `application/json`:纯文本会让 SDK 抛「期望 JSON」,把真正的原因埋在解析失败底下。
- 凭据替换在 `upstream_request_filter`;前缀映射**不在**那里 —— 回源的请求行是从交给上游的那份
  `RequestHeader` 建的,在 filter 里改 `session` 的 URI 不影响发出去的请求行(第一版实测就是这样,上游
  收到的是 `/openai/…`)。映射落在闸门之后、进入上游之前,和 `rewrite` 同一个位置;同时把客户端原路径
  存进 `ctx.orig_target`,访问日志留的是客户端打的那一条。
- 替换模式但环境变量没有值 → 503 + 一条 error 日志点名变量名,绝不退化成透传。
- `match: regex` 的 location 配 `ai_proxy` 是错误:没有可去掉的前缀。

容器端到端实测(数字都来自实际输出):

| 断言 | 结果 |
| --- | --- |
| 无 `Authorization` / 错密钥 | `401` + `application/json`,`{"error":{"code":"invalid_api_key",…}}` |
| 被拒的请求有没有打到上游 | 上游侧记录文件不存在 —— 零请求 |
| 对密钥时上游收到的凭据 | `Bearer sk-upstream-secret-1234`(上游密钥,不是客户端的) |
| 上游收到的路径 | `/v1/chat/completions?x=1`(`base_url` 写了 `/v1`,换前缀 + query 保留,没有 `/v1/v1`);`base_url` 不写前缀时原样转发 `/openai/chat/completions?x=1` |
| SSE 是否整包缓冲 | `starttransfer=0.001 s` 而 `total=2.004 s`:第一个事件 1 ms 内到,第二个 2 s 后到 |
| 透传模式 | 上游收到 `Bearer sk-from-client`(客户端自己那一份) |
| 不重试 | `orbweb_upstream_attempts_total{upstream="ai#ai#0"} 2`,对应两个到达上游的请求;502 那条日志里 `retry: false, tries: 1` |
| 日志里有没有密钥值 | 对两个密钥值 `grep -c` = `0` |

夹具本身踩到一个真实行为:`base_url` 写 `localhost` 会解析出两个地址,`::1` 排序在前,上游只绑 v4 就是
`ConnectRefused` —— 域名后端的双栈就是这么用的(两个地址就是两个后端),夹具因此改成双栈监听。

单测:macOS **416 passed / 0 failed**,容器 **419 passed / 0 failed**(新增:`bearer_token` 的读法、缺值
不退化、透传不校验、错误体是合法 JSON、前缀映射的接缝八种写法)。**没跑**:静默超时 / 途中断流 /
客户端取消三种失败路径(第 5 步);部署机真机。

### 第 5 步的落地进度(2026-12-31)

三种失败形态在容器里各测一遍(上游是夹具自己写的流式服务,`read_timeout` 在 location 上写 `2s`):

| 形态 | 客户端看到 | 网关侧 |
| --- | --- | --- |
| 上游接了连接却静默 | 2.02 s 后 `504`,空体 | `err="Upstream ReadTimedout … while reading response headers"`,`rt=2.009 ut=2.008 attempts=1` |
| 流式途中上游掐断(不写结束块) | 0.33 s 后连接结束,只拿到上游真发过的那 13 字节(`curl` 报 18) | `Upstream ConnectionClosed … prematurely closed without the termination chunk, read 13 bytes, status: 502, tries: 1, retry: false`;访问日志状态仍是已写出的 `200 13`,`err=` 里是真实原因 |
| 客户端提前取消 | `curl` 报 28,取消前收到 30 字节 | 访问日志一条,`attempts` 只 +1;进程存活,下一个请求照样 200 |

- 总账:到达上游 5 条请求,`orbweb_upstream_attempts_total{upstream="ai#ai#0"} = 5`,整轮 `retry: true` 出现 0 次。
- 静默超时之后同一站点立刻恢复(200)—— 一次超时没把后端判死。
- `location` 上写 `read_timeout: 2s` 实测 2.02 s 触发:合成池那个 5 分钟只是默认值,写了就覆盖。
- 「响应已经开始之后不伪造」这条是 `error_while_proxy` 的构造结果(POST 非幂等且没开 `non_idempotent` →
  `set_retry(false)`),端到端看到了它应有的日志。

夹具踩到的坑值得单独记:**测「对端掐断」必须拿直连对照**。第一版上游用 `self.connection.close()` 掐断,
python 的 `makefile` 还拽着那个 fd,FIN 根本没发出去 —— 直连 curl 也挂满超时,于是「网关 20 秒才发现」被
当成网关的毛病。改成让 `finish()` 去关连接之后,直连 0.32 s、经过网关 0.33 s,两边一致。

已知粗糙处:上游静默到 `read_timeout` 时客户端拿到的是**空体** 504。那时响应还没开始,补一个 OpenAI
`error` 形状的错误体是允许的,现在没做 —— 要新写 `fail_to_upstream`,而重试判定已经住在
`error_while_proxy` 里,同一件事不该有两处口径。

**没跑**:部署机真机(本轮全部在容器里)。

### 第 6、7 步的落地进度(2026-12-31)

**管理口不用改**:`/status`、`/sites`、`/readyz/details` 本来就把合成池当普通上游报 —— 实测
`{"name":"ai#ai-gw#0","healthy":true}`。

**页面**:`Serves` 扩成第四个值 `ai`,读、写、删三处一起改(`readSiteForm` / `renderServes` / `servesLines`),
所以从「AI 网关」切走时整块 `ai_proxy:` 会掉,不会留下「后端 + 网关」这种配置错误;三个输入框抽成
`AiProxyFields` 给「新建站点」与「站点编辑」共用,表单里只有环境变量名、没有密钥。浏览器实测:编辑弹窗
回填三个键且不误报「将写回」;改一个环境变量名 → 预览只有那三行(`read_timeout` 原样)→ 写回后盘上确实
只改了那三行,站点仍 healthy;向导选「AI 网关」的预览就是 `ai_proxy:` 整块。

顺带挖出一个 6.109 的回归:管理口每次写入都过 `pool::validate_candidate`,它把配置里写的**域名**直接交给
`Backend::new_with_weight` → 报 `invalid socket addr`,含域名后端的配置在管理口与结构性 reload 那条路上都被
判成无效(`orbweb check` 却不报,因为它不建池)。修法是先 `dns::parse_server_addr` 判形状、只有数字地址才建
`Backend`,域名留给建池与发布时解析 —— 与「预检不查 DNS」的既有口径一致。详见 WORKLOG 6.114。

**夹具** `tmp/ai_check.sh`(36 项断言,随仓库分发):一个按路径分四种形态的流式上游(正常 / 静默 /
半途中断 / 慢慢流),macOS(debug)**36 ok / 0 bad**(2026-12-31);Linux 容器(release)那一格的历史数字是 31,按 36 项还没复跑。断言的是:被拒的请求上游零
请求、上游收到的是网关的凭据而不是客户端的、路径按 `base_url` 的前缀映射(不写就原样)且 query 不动、SSE 第一个字节不等第二个事件、
静默到 `read_timeout` 回 504 且只尝试一次、断流之后客户端只拿到上游真发过的那点、客户端取消后进程与站点
都还在、`orbweb_upstream_attempts_total` 与到达上游的请求数相等、日志里 grep 不到两把密钥的值。

夹具本身值得记的三个坑(都曾是「看起来像网关的毛病」):
1. `base_url` 写 `localhost` 会解析出两个地址,`::1` 排序在前 —— 上游只绑 v4 就 `ConnectRefused`。域名后端的
   双栈就是这个语义(两个地址就是两个后端),上游因此双栈监听。
2. python 里 `self.connection.close()` 掐不断连接:`makefile` 还拽着 fd,FIN 发不出去,直连都挂满超时。改成让
   `finish()` 去关。**测「对端掐断」必须拿直连对照**,否则量到的是夹具。
3. SSE 事件间隔要明显小于 location 上的 `read_timeout`(夹具里 `read_timeout: 2s`、间隔 1s),否则量到的是
   超时而不是缓冲。

### 域名后端的指标(补第 1 步的缺口)

第 1 步当时只有日志:解析失败会 warn、超过 180 s 按窗口升 error,但「这一小时失败了几次」「现在用的
地址多久了」这类问题日志答不了。补三条(`docs/10` 的指标表):

| 指标 | 类型 | 说的是什么 |
| --- | --- | --- |
| `orbweb_dns_backend_addresses{upstream}` | gauge | 这个池当前在用的地址数(一个名字解出几条 A/AAAA 就是几个后端) |
| `orbweb_dns_address_age_seconds{upstream}` | gauge | 距上一次成功解析的秒数 —— 解析一直失败时 orbweb 照旧用旧地址,这一格才是「还在用多久以前解出来的机器」 |
| `orbweb_dns_failures_total{upstream}` | counter | 每 60 s 一拍重新解析时失败的次数,与写告警日志是同一处(`report_dns_failure`),所以日志与曲线不会各说一套 |

只报**有域名后端**的池:纯数字的池没有可解析的东西,报一条 0 只是给告警添噪。`ai_proxy` 由 `base_url`
编译出的池主机永远是域名,所以它天生就在这三条里(`upstream="ai#<站点>#<下标>"`)。

实测:`tmp/ai_check.sh` 里断言这三条都带着 `upstream="ai#ai#0"` 出现、失败计数为 0(34 项断言);单测
`pool::tests::dns_status_reports_only_name_based_pools` 断言纯数字的池不进这三条,以及调用一次
`report_dns_failure` 之后 `failures` 变成 1、地址年龄仍从上一次成功解析算起。

## MCP 传输(2027-01-02)

`ai_proxy.transport: mcp` 把同一条转发按 MCP 的 Streamable HTTP 说话。**回源那一侧一个字都没改**:
`base_url` 编译出的单上游、`retries: 0`、证书按名校验、`AI_READ_TIMEOUT` 的长读超时、SSE 不缓冲、
两把密钥的隔离与白名单,全都与 OpenAI 那一条共用。改的只有两处:

- **网关自己落笔的错误正文换成 JSON-RPC 2.0**:`{"jsonrpc":"2.0","id":null,"error":{"code":…,"message":…}}`。
  `id` 只能置 null —— 闸门落笔时还没读请求体,而规范写的正是「无法确定 id 时置 null」。码:凭据不对
  `-32001`、网关自己没配好 `-32002`、请求不合规范 `-32600`。理由与 AI 那边不写纯文本同一条:形状不对,
  客户端 SDK 只会报「解析失败」,把真实原因(密钥不对)埋掉。
- **进门多查两样**(规范让服务器自己拒,所以在这里拒,而不是让每个后端各拒一遍):
  - HTTP 方法只收 `POST`(发消息)、`GET`(读服务端主动的 SSE 流)、`DELETE`(结束会话),其余 405 带 `Allow`。
  - `POST` 的 `Accept` 必须同时能吃 `application/json` 与 `text/event-stream`(答话可能是单个 JSON,也可能
    是一条流),`GET` 必须能吃 `text/event-stream`;不合 → 406。`*/*` 算数 —— 要拦的是「OpenAI 客户端
    打到了 MCP 端点」那种明显错配,不是质量参数的算术。

**没做的两条,写清楚**:

- **不按 JSON-RPC 方法做准入**。那要读请求体,而这个网关在请求路径上不解析正文(与「token 计量与预算」
  没做是同一条理由,见 [11-roadmap.md](11-roadmap.md))。要按方法限制谁能调什么,现在得靠后端自己做。
- **`Mcp-Session-Id` 不需要这里做什么**:一个 `ai_proxy` location 编译出的上游组只有一台**配置里的**
  后端,会话天然粘在同一条连接上;头部本来就直接透传。**但「一台」不等于「一个地址」**:`base_url` 的名字
  解析出多个地址时(双栈的 `localhost` 就是最常见的那种),这些地址各是一个后端,会话就会在它们之间跳,
  而服务端会回「没有这个会话」。要接多地址或多后端,粘性是必须先解决的问题 —— `tmp/mcp_check.sh` 的桩件
  因此双栈监听,两个地址都答话,否则一半请求只是夹具自己造的 502。

`cache` 与响应压缩在**任何** `ai_proxy` 上都是 error(不是 mcp 专属,以前就定了):前者会把一次 JSON-RPC
的答话发给别的会话,后者会压缩 `text/event-stream`,让客户端等缓冲而不是逐条读事件。
