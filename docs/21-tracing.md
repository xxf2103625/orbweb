# 分布式追踪(`server.trace`)

一句话:**进门定 trace id、决定采不采,答话写完之后把 span 交给后台线程导出 —— 请求路径上不等任何东西**。
协议是 **OTLP/HTTP(JSON)**,`POST /v1/traces`,collector(`otelcol-contrib`、Jaeger、Tempo、Alloy)都收。

```yaml
server:
  trace:
    enabled: true
    endpoint: http://127.0.0.1:4318/v1/traces   # 只收 http://
    sample_ratio: 0.1
    service_name: orbweb
```

缺省**整段不写**,那时连 trace id 都不生成:客户端带来的 `traceparent` 原样转给后端,网关一个字节
都不加、一个 span 都不导。开着的开销是每发一次头读取、一次采样判断、答话写完后一次 `try_send`。

## 硬约束:导出坏了不能影响请求

这是这一整个模块存在的理由,也是 [15-http-gateway-roadmap.md](15-http-gateway-roadmap.md)
那条 P0 的验收重点。三条落地:

| 位置 | 做法 | 坏了会怎样 |
| --- | --- | --- |
| 请求路径 → 导出线程 | **有界**队列(`queue_size`,默认 8192 条)`try_send`:满了就丢并计数 | 丢 span,请求照走(`orbweb_trace_dropped_total`) |
| 导出线程 → collector | 自己的线程 + 每次 POST 一个 `timeout`(默认 2s),失败只计数不重试 | 丢一批,请求照走(`orbweb_trace_export_failures_total` / `orbweb_trace_lost_total`) |
| 停机 | 走 `onexit` 的排空口子:先把队列交出去再收线程,交不出去就丢 | 最多多等 `shutdown_drain`,不会卡住退出 |

不重试是有意的:重试要有队列,而这里的队列是给请求用的。collector 停机维护期间丢的追踪,
不值得用内存去换。

指标都在 [10-metrics.md](10-metrics.md) 里;`orbweb_trace_dropped_total` 与
`orbweb_trace_lost_total` 分开是因为它们是两种事故 —— 前者是**请求侧交不进去**(导出太慢),
后者是**导出侧交出去了也没了**(collector 连不上或答非 2xx)。

**开着追踪的代价量过了:量不出来。** Linux 容器(10 核里给 orbweb 4 个 worker)、单监听口、静态 200 字节、
`ab -k -c 50` 每档 10 万发、失败 0,三种配置各两轮:

| 配置 | req/s |
| --- | --- |
| 不写 `trace:` | 26657.57 / 26615.34 |
| `enabled: true`、`sample_ratio: 1.0`(每发都导,collector 在收) | 26643.92 / 26657.69 |
| `enabled: true`、`sample_ratio: 0.1` | 26566.53 / 26542.13 |

六轮全距 0.44%,比夹具自己的噪声还小 —— 请求路径上多出来的只是几次原子加与一次 `try_send`,导出与
序列化都在另一条线程上。**这一条量的是「网关自己的吞吐上限上看不出来」,不是「导出线程在极端流量下
不吃 CPU」**:后者由队列上限与 `dropped` 计数兜着,见上面那张表与 `tmp/trace_check.sh`。

**一次 POST 还要按字节封顶(`batch_max_bytes`,默认 768 KiB)。** 只按条数封顶是不够的:接收端几乎都有
请求体上限,nginx 反代 OTLP 时 `client_max_body_size` 默认就是 1 MiB,而实测把 `batch_size` 调到 4096
之后**单批 JSON 是 4,168,176 字节**(一条 span 约 1 KB)。撞上去的样子很难看:请求侧 6000 发全过,
而 `exported_total` 是 0、`lost_total` 是 6000、`export_failures_total` 每批 +1,**不会自愈**
(把接收端上限抬到 64 MiB,同一个进程立刻恢复导出 —— 所以问题就是体积)。现在攒够条数但编码后超过
`batch_max_bytes` 就对半拆,直到每段都不超(单条 span 自己就超的除外 —— 再切就没东西可发了,那种
span 是别处的 bug,不该由这里静默丢掉)。拆分只在导出线程上做,代价是多编几遍,请求路径不受影响。

## 采样

- **上游带来了 `traceparent` 就听它的**。flags 里那位「要采」说了就算,本机比例不算数;
  它说「不采」也不重掷。理由:一条跨三个服务的追踪如果被每一跳按自己的比例各裁一遍,
  留下的是三截互不相干的碎片。
- **没有 parent 时按 `sample_ratio` 裁,判据是 trace id 本身**(前 8 字节对 10000 取模)。
  所以同一条追踪的每一跳都会得出同一个答案,不需要额外的协商。
- **回 5xx 的请求一律导出**(`sample_errors: false` 可关)。判断只能在答话写完之后做 ——
  那时才知道码。代价写清楚:图上只有出错那一跳,不是半条追踪。
- `sample_ratio: 0` 不是「关掉追踪」:开了就仍然会给后端写 `traceparent`,仍然会导 5xx。
  要彻底关掉是 `enabled: false` 或整段不写。

## 一条请求变成什么

两条 span(真回了源时),没回源就一条:

```
GET /api/            kind=SERVER   网关这一段:从进门到答话写完
└─ upstream api      kind=CLIENT   从交出请求到答话头回来(最后一次尝试的口径)
```

- **span 名是「方法 + 命中的 location」**(`GET /api/`),不是 URL。用 URL 的话
  `/u/1`…`/u/99999` 各占一个名字,collector 的服务地图会被客户端写满。没命中 location 的叫 `GET -`。
- 属性(键名尽量走 OTel 语义约定):

  | 键 | 值 |
  | --- | --- |
  | `http.request.method`、`http.route`、`url.path`、`url.scheme`、`http.protocol.version` | 请求本身 |
  | `http.response.status_code` | 客户端真拿到的码(中途断流以写出去的为准) |
  | `client.address`、`user_agent.original` | 谁问的 |
  | `orbweb.request.id` | **与访问行的 `rid=` 同一串十六进制** —— 图上那一发能查到日志里那一行 |
  | `orbweb.listener`、`orbweb.site`、`orbweb.hostmatch`、`orbweb.user`、`orbweb.auth`、`orbweb.error` | 网关自己的判断 |
  | `orbweb.bytes_sent`、`orbweb.bytes_received` | 字节数 |
  | 子 span:`orbweb.upstream`、`orbweb.backend`、`orbweb.attempts`、`orbweb.backend_fallback`、`orbweb.breaker_retry_after_ms` | 回源那一段 |

- **`attempts == 0` 不写子 span**:闸把这一发拒了、或者池是空的,那时写一段假的「回源」比不写更糟。

## 脱敏

属性里**没有 query**,也没有任何 `Authorization` / `Cookie` 的值:`url.path` 是剥掉 query 的那半。
凭据最常待的地方就是 query 和这两个头,而追踪的去处(collector)通常比访问日志的去处好客得多。
要按 query 查问题去看访问行 —— 那里有完整的 `path?query`,而它在你自己的磁盘上。

`orbweb.user` 是 basic auth 的用户名:它本来就在访问行里,而「谁把这发打成 500 的」正是看图的人会问的。

## 传给后端什么

开了追踪,回源的请求上会有一条 `traceparent`,里面的 span id 是**网关这一段**的
(不是客户端带来的那条 —— 原样转发会让后端变成网关这一段的兄弟,而不是孩子)。

配置里 `clear_request_headers: [traceparent]` 点名的,网关不补:那是配置明说的「这个头不要出去」。

## 为什么只有 `http://`,为什么是 JSON

- **只支持 `http://` 的 endpoint**,`check` 会拒 `https://` 并说清理由。每台机器跑一个本地
  collector、由它转发到后端,是 OTLP 的标准部署形状;要 TLS 就该由那个 collector 去终结。
  导出这条路要 TLS 就得在导出线程里再养一套证书与信任链,而它坏了是不能影响请求的 —— 那套代码
  不值得。真没有本地 collector 时,`endpoint` 指到同机的算法侧代理口即可。
- **JSON 而不是 protobuf**:仓库里没有 protobuf 编解码的依赖,而 OTLP 规范本身就有 JSON 编码。
  引一个 protobuf 栈只为了省一点带宽,不值。POST 是手写的 HTTP/1.1(一批一次、连一次关一次):
  为一个「坏了不能影响请求」的旁路引一套 HTTP 客户端依赖,是把复杂度花在最不要紧的地方。

## 校验(`orbweb check`)

开了追踪就要真能导出去 ——「开了但 collector 一个字节都没收到」这件事只从指标里看出来太晚了。
`server.trace` 的这些写法在 `check` 阶段就被拒:

- `endpoint` 不是 `http://` 形状(含 `https://`、缺主机名、端口不是数、IPv6 少 `]`)
- `sample_ratio` 不在 0..=1
- `service_name` 空白、`queue_size < 16`、`batch_size` 不在 1..=4096、`timeout`/`flush_interval` 为 0
- `headers` 的头名不合法,或值里有 CR/LF(那等于往 collector 的请求里塞一行)

`enabled: false` 时一条都不挑:空 endpoint 配 `enabled: false` 是正常状态。

## 接上 collector

最小的一份(`otelcol-contrib`):

```yaml
receivers:
  otlp:
    protocols:
      http:
        endpoint: 127.0.0.1:4318
exporters:
  debug: {}          # 先看能不能收到;之后换 otlphttp / kafka / 各家后端
service:
  pipelines:
    traces:
      receivers: [otlp]
      exporters: [debug]
```

`tmp/trace_check.sh` 用的就是一个 40 行的 python collector:断言导出的 JSON、后端收到的
`traceparent`、query 里的凭据没进去,以及最要紧的两条 —— collector 拒收时 20 发全过、
导出线程被按住两秒时 300 发全过而 `orbweb_trace_dropped_total` 在涨。

## 代码位置

`src/trace.rs`(`traceparent` 解析与生成、采样、有界队列 + 导出线程、OTLP/JSON 编码、指标计数)、
`src/proxy.rs::emit_spans`(一条请求 → span)、`src/config.rs::TraceConfig`(键与校验)、
`src/main.rs`(起线程与 `onexit` 排空)。
