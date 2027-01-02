# 指标与健康端点(M5)

本文范围:`/metrics` 暴露什么、Prometheus 文本格式约定、`/healthz` 与 `/readyz`、运行时改日志级别。端到端检查见 `tmp/metrics_check.sh`。抓取器可使用管理密码,也可配置仅允许读取指标的 `server.admin.metrics_token`。

## 暴露位置

与 Admin API 同端口同进程,即 `server.admin.listen`(默认 `127.0.0.1:18080`,也可以是 `unix:/path`)。抓取器带 `Authorization: Bearer <token>`:管理密码可以访问,单独配置的 `metrics_token` 仅能 GET/HEAD `/metrics`,不能调用管理写接口(见 [07-admin-api.md](07-admin-api.md))。`/metrics` 不挂到业务 listener 上。渲染是拉取时现算,orbweb 不存时间序列;长期历史与告警交给 Prometheus。

## 指标集

命名照 Prometheus 约定:单位进名字不进 label,计数器 `_total` 结尾,gauge 用现在时。

| 指标 | 类型 | 标签 | 来源 |
| --- | --- | --- | --- |
| `orbweb_build_info` | gauge=1 | `version` | `CARGO_PKG_VERSION` |
| `orbweb_requests_active` | gauge | `listener` | `Ctx` 里的 `ActiveGuard`,进服务加一、`Drop` 减一 |
| `orbweb_requests_total` | counter | `listener,site,status_class` | 与访问日志同一处:`logging_filter` 里加 |
| `orbweb_request_duration_seconds` | histogram | `listener,site` | `Ctx` 的总耗时(从收到请求头起算) |
| `orbweb_upstream_duration_seconds` | histogram | `upstream` | `Ctx` 的上游耗时(选 peer 到读完) |
| `orbweb_upstream_attempts_total` | counter | `upstream` | 每次回源尝试加一,大于请求数即发生过重试 |
| `orbweb_backend_healthy` | gauge 0/1 | `upstream,backend` | 主动健康检查结论 且 未被 `passive:` 标记 |
| `orbweb_backend_duration_seconds` | histogram | `upstream,backend` | **这一次尝试**的用时(把请求交给该后端到读到它的响应头)。转移过的请求会在两台后端上各留一笔,所以各后端计数之和 = `orbweb_upstream_duration_seconds_count` |
| `orbweb_backend_failures_total` | counter | `upstream,backend,reason` | 网关决定不要这个后端的次数:`reason=connect`(连接或写失败,`fail_to_connect`)、`reason=status`(它的状态码命中 `next_upstream.statuses`,答话被丢掉换下一台)。后端回了个 500 而客户端看见了,**不记在这里** —— 那是它在答话,不是它失败 |
| `orbweb_backend_connections_total` | counter | `upstream,backend,reused` | `reused="true"` 是从上游连接池拿的,`false` 是新开的。`false` 一直在涨说明到后端的 keepalive 没发生(池子开小了,或后端在关空闲连接) |
| `orbweb_dns_backend_addresses` | gauge | `upstream` | 域名后端当前在用的地址数(一个名字解出几条 A/AAAA 就是几个后端);纯数字的池不报 |
| `orbweb_dns_address_age_seconds` | gauge | `upstream` | 距上一次成功解析的秒数 —— 解析一直失败时 orbweb 照旧用旧地址,这一格说的是「还在用多久以前解出来的机器」 |
| `orbweb_dns_failures_total` | counter | `upstream` | 每 60 s 一拍重新解析时失败的次数(失败就继续用上一批地址) |
| `orbweb_cache_bytes_held` | gauge | — | `MemoryCache::bytes_held()` |
| `orbweb_cache_budget_bytes` | gauge | — | `MemoryCache::budget()` |
| `orbweb_cache_fill_bytes` / `orbweb_cache_fills_active` | gauge | — | 当前缓存填充及受预算控制的磁盘 304 重验证副本占用的字节和槽位 |
| `orbweb_cache_fill_rejected_total` / `orbweb_cache_fill_discarded_total` | counter | — | 槽位或字节预算申请失败次数;已取槽后因对象上限、预算、分配失败或 purge 屏障而丢弃的填充次数 |
| `orbweb_cache_responses_total` | counter | `listener`、`site`、`verdict` | `cache::verdict()` 的返回值(`HIT`/`MISS`/`STALE`/`REVALIDATED`/`BYPASS`),与 `X-Cache` 头同一个函数;记在**服务出这份响应的那个站点**上 |
| `orbweb_limit_rejected_total` | counter | `listener,site,kind` | 选限速状态码处,`kind=rate\|concurrent` |
| `orbweb_auth_request_total` | counter | `listener,site,verdict` | `auth_request:` 那道闸的裁决:`allow`(它回了 2xx)/ `deny`(它回了非 2xx,客户端读到的是那个码)/ `unreachable`(连不上、超时、读到一半断了,客户端读到 502)。记在请求落上的那个站点 |
| `orbweb_auth_request_duration_seconds` | histogram | `listener,site` | 问一次鉴权服务花了多久(连接 + 写请求 + 读响应)。桶沿用请求耗时那一套边界,`timeout:` 默认 1s 正好落在可见的区间里 |
| `orbweb_upstream_breaker_open` | gauge 0/1 | `upstream` | 熔断现在开着吗。`1` = 这一组正在把请求 503 掉,一发都没联系后端。**只有开过闸的上游发这一行**(见下面的口径) |
| `orbweb_upstream_breaker_transitions_total` | counter | `upstream,to` | 开闸与合闸各一次:`to="open"`、`to="close"`。反复开合是后端在抖,不是配置太松 |
| `orbweb_upstream_breaker_shed_total` | counter | `upstream` | 因为闸开着被拒的请求数:这些一发都没到后端,所以后端自己的计数里看不到它们 |
| `orbweb_upstream_conn_rejected_total` | counter | `upstream` | 在途数撞上 `max_conns` 被拒的请求数:同样一发都没到后端 |
| `orbweb_upstream_retry_refusals_total` | counter | `upstream` | 被 `retry_budget` 按住的重试数:请求拿到的是第一发后端的答复 |
| `orbweb_rate_limit_keys` | gauge | — | `RateTable::len()` |
| `orbweb_static_io_rejected_total` | counter | — | 静态文件阻塞任务槽已满而被拒绝的次数(答复 503;这是「过载」) |
| `orbweb_static_io_cancelled_total` | counter | — | 进程已在退出、阻塞任务被丢弃的次数(答复同样是 503;这是「正在停机」。两条分开数才能把过载与停机区分开,见 [16-restart-semantics.md](16-restart-semantics.md) §9) |
| `orbweb_static_io_mode` | gauge | — | 静态读现在跑在哪一头:`1` = 就在 worker 上(近期读很快),`0` = 走 64 槽阻塞池。判据是下面那个 EWMA,选路规则见 [04-features.md](04-features.md) 的静态一节 |
| `orbweb_static_io_read_microseconds` | gauge | — | 近期静态读用时的 EWMA(µs,α = 1/8);第一次静态读之前**不导出这一行** |
| `orbweb_cert_expiry_days` | gauge | `domain` | 证书仓库里每张证书的 `seconds_left/86400`,可为负 |
| `orbweb_config_version` | gauge | — | 正在服务的配置版本号(= Admin API 的 `ETag`) |
| `orbweb_config_last_apply_success` | gauge 0/1 | — | 上一次应用配置是否成功 |
| `orbweb_log_dropped_total` | counter | `reason` | 写线程受理后又丢掉的日志行:`queue_full`(盘跟不上流量)、`disk`(路径冷却)、`stderr`(错误日志缓冲溢出)。日志盘满时这是仅剩的信号之一,见 [12-async-log-writer.md](12-async-log-writer.md) |
| `orbweb_log_queue_depth` | gauge | — | 正在写线程队列里排队的日志行数 |
| `orbweb_log_open_files` | gauge | — | 写线程当前持有的访问日志文件数 |

`unreachable` 是这一族里唯一该直接告警的一格:`deny` 涨是门在干活(有人没登录),`unreachable` 涨是鉴权服务联系不上而**每个访客都拿到 502**。`rate(orbweb_auth_request_total{verdict="unreachable"}[1m]) > 0` 就够,不必等状态码那一族把 502 混在一堆后端 5xx 里再发现。直方图是给「还没坏但在变慢」准备的:`histogram_quantile(0.99, …)` 爬到 `timeout:` 附近,`unreachable` 一定跟着起来,早一步就能换鉴权服务或放宽超时。一次都没问过鉴权服务的站点**整族不发**(与缓存那一族同一条理由:发零会被读成「有一道从不拒人的门」)。

每后端那一族是给「组里哪一台」这个问题准备的:组的直方图只能说「服务在变慢」,`attempts` 之和只能说「重试过」,而半夜值班要的是名字。三格都在尝试结束时记,和组上的账一一对得上(`tmp/metrics_check.sh` 里有一条断言就是拿两边对账)。标签只有 `upstream`(配置里的组名)与 `backend`(配置里的地址,名字型后端则是解析出来的地址),基数由配置限定,不随流量长。

命中率不单独设指标:Prometheus 侧用 `rate(orbweb_cache_responses_total{verdict="HIT"}[5m]) / rate(orbweb_cache_responses_total[5m])` 算,存两个 counter 就够,存「命中率」会在抓取间隔上出错。两边都加上 `{site="…"}` 就是那一个站点的命中率。一次缓存响应都没发出去的站点**根本不发这一族序列**(发了零会被读成「只会 MISS 的缓存」),所以那种站点上 `rate()` 是空,不是 0。

:::note 三处与最初设计不同,都是实现时定下来的
- **`orbweb_requests_active` 而不是 `connections_active`。** pingora 没有按 listener 暴露 accept/close 钩子,而「正在处理几个请求」才是限速与容量要看的那个数。它在 `Ctx` 上挂一个 guard,`Drop` 里减一,所以任何退出路径(包括没走到日志钩子的那条)都会归零。
- **`orbweb_rate_limit_keys` 只报限速令牌桶表。** 并发表是 count-min sketch 压在定长数组上,没有诚实的「当前不同键数」可报,宁可不报。
- **`orbweb_cert_expiry_days` 只有 `domain`。** 证书仓库是全进程共享的(SNI 查这里),一张证书可能同时服务多个 listener,挂 `listener` 标签会自相欺骗。仓库里既有 ACME 签发的,也有启动时从 `listen.tls.cert` 装进去的那张,两者都在指标里。
:::

`ai_proxy` 由 `base_url` 编译出的回源池在指标里就是一个普通上游,`upstream` 标签是 `ai#<站点>#<下标>`;它不带主动健康检查,所以 `orbweb_backend_healthy` 只反映被动标记的结果。

熔断那一族**只有开过闸的上游才发样本**。没配 `circuit:` 的上游、以及配了但从没到线的上游,整族不发 —— 发零会被读成「有一道从不跳闸的闸」,而真实情况是「这里根本没有闸」(`0` 与「没有这格」在 `avg_over_time` 里是两件事)。第一次开闸之后这一族就一直在,合闸后 `orbweb_upstream_breaker_open` 回到 `0`,那才是它真正该为 0 的时刻。

告警按这一条来:`orbweb_upstream_breaker_open == 1` 就是要人看 —— 那一刻这一组的访客全在拿 503,不必再去状态码那一族里把 503 捞出来。`rate(orbweb_upstream_breaker_shed_total[1m])` 说的是拒答的量,而 `increase(orbweb_upstream_breaker_transitions_total{to="open"}[5m]) > 2` 说的是后端在抖:闸开了又合、合了又开,通常是 `error_rate` 或 `open_for` 没对上真实故障的形状。

另两格韧性的读法:`orbweb_upstream_conn_rejected_total` 在涨而 `orbweb_backend_healthy` 全绿,说的是后端没坏、是 `max_conns` 压得太低(或者该加机器);`orbweb_upstream_retry_refusals_total` 在涨而 5xx 不涨,说的是预算在省钱 —— 它省掉的正是「每个请求都替那条死了的后端多付一次连接超时」。

**追踪那一族(`orbweb_trace_*`)只有开了 `server.trace` 才发样本**,和熔断那一族同一口径:没起导出线程的
进程整族不发。六个名字:`spans_total`(交进来的,含被丢的)、`exported_total`(collector 收下的)、
`dropped_total`(队列满了,请求侧交不进去)、`lost_total` + `export_failures_total`(collector 连不上
或答非 2xx)、`queue_depth`。`dropped` 在涨说明导出跟不上流量(调 `batch_size`/`flush_interval` 或提高
collector 的容量),`lost` 在涨说明 collector 坏了 —— **两者都不影响请求**,请求路径上是 `try_send`,
满了就丢。语义与采样口径见 [21-tracing.md](21-tracing.md)。

## 格式与基数约定

- 文本格式 v0.0.4:每个指标一组 `# HELP` + `# TYPE`,随后是样本;`# EOF` 不写。直方图的样本落在 `<name>_bucket{le="…"}` / `_sum` / `_count` 上,`# TYPE` 只打在 `<name>` 上 —— 解析器按 `_bucket` 后缀找桶,少了这个后缀样本会被当成一个带陌生标签的普通指标。
- 标签名固定,标签值跟随配置中的站点和上游变化。基数按最坏情况核:每站点一组 histogram(13 桶 + `_sum` + `_count`),站点数 × 15 条时间序列;每后端一条 `orbweb_backend_healthy`。状态用 `status_class`(`2xx`/`3xx`/`4xx`/`5xx`/`upgrade`/`err`)而不是 `status`;`upgrade` 只收 `101`。
- 不放的标签:客户端 IP(基数无上限)、完整 path、user agent。这些留在访问日志里,指标只回答量级问题。
- 计数器只增不减,进程重启归零,`rate()` 自己处理 counter reset。
- histogram 桶:`2ms, 5ms, 10ms, 25ms, 50ms, 100ms, 250ms, 500ms, 1s, 2.5s, 5s, 10s, +Inf`。P99 是验收项(与 nginx 的对比目标),桶要能区分「亚毫秒」和「几毫秒」,否则本地回环上的数据全挤在第一个桶里。
- 采集开销:请求路径上只做原子自增加一次桶定位,不排序、不加锁、不分配。渲染侧遍历指标注册表 × 桶,抓取时才走。

站点和上游指标从**指标注册表**渲染。活跃路由或请求持有的计数器不会被淘汰,reload 复用相同名称时继续计数;失去全部活动引用后,注册表在抓取或周期性插入新标签时开始五分钟保留期。每次清理至多保留 1024 个这类历史标签,超限先淘汰较早项;清理之间可能暂时超限。淘汰后同名条目重新出现会从零开始。未匹配请求记在属于 listener 的 `site="-"` 下。

## `/healthz` 与 `/readyz`

| 端点 | 语义 | 判据 |
| --- | --- | --- |
| `GET /healthz` | 进程活着,事件循环没死 | 恒定 200 `ok`,不查任何依赖,不要 token |
| `GET /readyz` | 实例是否应接流量 | 必须有站点;仅当 `server.admin.ready_upstreams` 列出关键上游时,还要求这些上游有可用后端,否则 503 并点名故障上游 |
| `GET /readyz/details` | 按站点诊断 | 要求管理凭据;JSON 包含站点及其上游健康状态和关键上游列表 |

两者必须分开:`/healthz` 不查依赖,避免后端故障触发无意义的进程重启;默认 `/readyz` 也不让某个非关键上游摘掉整个实例。确实影响整个实例的依赖写入 `ready_upstreams`,按站点排障使用需要认证的 `/readyz/details`。

## 运行时改日志级别

错误日志的阈值由 `src/logger.rs` 自己管(不再用 `env_logger` 的过滤器):启动时照 `RUST_LOG` 解析出「一个全局阈值 + 若干 `target=level` 覆盖」,之后全局阈值存在一个原子量里,是唯一的判定处。`log::set_max_level` 始终跟到最宽的那条规则,否则 `log` 会在问到 logger 之前就把行丢掉 —— 这正是「级别放开了却没日志」的成因。

- `GET /log/level` → `{"level":"info","targets":{"access":"info"}}`。
- `PUT /log/level` `{"level":"debug"}` 改全局;`{"level":"debug","target":"orbweb::pool"}` 只改那一个 target(覆盖 `RUST_LOG` 里的同名规则)。级别写错 → 422 并列出可选值。
- 改动**不落盘**,重启回到 `RUST_LOG` / 默认 `info`。运行期调级别是排障动作,不是配置;访问日志开哪个文件、什么格式仍是配置,走 [07-admin-api.md](07-admin-api.md) 的应用流程并进审计。
- 每次调用记一条 error 级日志(谁把什么调到了什么级别),否则事后看不出「那段时间为什么没日志」。
- `RUST_LOG` 的 `target=level` 仍是更窄的那条规则:它只能收紧,不能把某个 target 放到运行期阈值之上 —— 要放开就调全局。

## 验收标准

`tmp/metrics_check.sh` 覆盖以下行为;上游故障影响 readiness 的场景显式配置 `ready_upstreams`:

:::steps
- ✓ `/metrics` 是 `text/plain; version=0.0.4`,没有 token 时 401
- ✓ 每个出现的样本名都有 `# TYPE`(直方图的 `_bucket`/`_sum`/`_count` 除外,它们归在 `<name>` 的 TYPE 下)
- ✓ 打 20 个请求后 `orbweb_requests_total{…,status_class="2xx"}` 正好 +20,`_count` 与 `+Inf` 桶同为 20,桶累计不减且不超过 `_count`,`_sum` 是合理的秒数
- ✓ 上游尝试数与耗时 `_count` 同为 20(没有重试就没有多余尝试)
- ✓ 未匹配站点的请求记在 `site="-"` 下
- ✓ 空闲时 `orbweb_requests_active` 回到 0
- ✓ 缓存站点第二次请求后 `verdict="HIT"` 与 `verdict="MISS"` 各 1,`orbweb_cache_bytes_held` 与 `/status` 报的数一致
- ✓ `limits.rate` 打满后 `orbweb_limit_rejected_total{kind="rate"}` 增加,`orbweb_rate_limit_keys` ≥ 1,`kind="concurrent"` 保持 0
- ✓ `auth_request:` 的三种裁决各记一格、`orbweb_auth_request_duration_seconds_count` 跟着走,`tmp/auth_check.sh` 里三条断言(allow / deny / 把鉴权服务杀掉之后的 unreachable)钉住,见 [WORKLOG.md](../WORKLOG.md) 6.165
- ✓ 两个后端 `orbweb_backend_healthy` 为 1;杀掉后端 → 指标转 0、`/readyz` 503 并点名该 upstream、`/healthz` 仍 200;恢复后回到 200
- ✓ 每后端三族:各后端耗时计数之和等于组上的、新建 + 复用连接之和等于尝试数、两个后端各两格连接序列、`reused="true"` 有数(keepalive 真发生了)、杀掉后端后 `orbweb_backend_failures_total{reason="connect"}` 涨,见 [WORKLOG.md](../WORKLOG.md) 6.167
- ✓ 熔断那一族只在开过闸的上游上出现,`open` 随开闸抬到 1、随探测成功回到 0,`shed` 只数被拒的那几发 —— 由 `tmp/circuit_check.sh` 钉住(27 项,含「被拒的请求一发都没到后端」与「访问行里 `attempts=0`」),见 [WORKLOG.md](../WORKLOG.md) 6.169
- ✓ `orbweb_cert_expiry_days{domain=…}` 报出监听证书剩下的天数
- ✓ `orbweb_config_version` 与 `/status` 一致;一次被拒的写让它不动并把 `last_apply_success` 打到 0,一次成功的写把它抬回 1 且版本 +1
- ✓ `POST /reload` 不重置计数器;reload 新增的站点立刻有自己的序列
- ✓ `PUT /log/level` 调到 debug 后 debug 行立刻出现、调回 info 后停止,改动本身记进日志;非法级别 422
:::

没做的:`promtool check metrics` 的机器校验(本机未装 promtool),格式约定靠上面的断言与 `src/metrics.rs` 的单元测试守着。与 nginx 的同机基准在 [WORKLOG.md](../WORKLOG.md) 的 6.2。
