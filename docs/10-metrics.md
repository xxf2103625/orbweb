# 指标与健康端点(M5)

本文范围:`/metrics` 暴露什么、Prometheus 文本格式约定、`/healthz` 与 `/readyz`、运行时改日志级别。全部已实现;端到端断言在 `tmp/metrics_check.sh`(57 项,含计数自洽、缓存命中、限速拒绝、后端全挂时的 readiness、日志级别热调)。抓取器用的就是账号 `orbweb` 的那一个密码:没有只读凭据那一档,`/metrics` 与写接口认的是同一个密码。

## 暴露位置

与 Admin API 同端口同进程,即 `server.admin.listen`(默认 `127.0.0.1:8088`,也可以是 `unix:/path`),同样吃 `server.admin` 的凭据 -- 抓取器要带 `Authorization: Bearer <token>`(见 [07-admin-api.md](07-admin-api.md))。`/metrics` 不挂到业务 listener 上:抓取流量混进访问日志会污染每站 QPS,而且指标本来就不该对公网开放。渲染是拉取时现算 —— gauge 读原子量,histogram 读预置桶,不缓存整篇文本。管理页面 `/ui/metrics` 的曲线读的也是这一份文本(`web/src/api/metrics.ts` 做差分与分位插值,与 Prometheus 的 `rate()` / `histogram_quantile()` 同算法),orbweb 自己不存时间序列 —— 长期历史与告警的抓取器该是 Prometheus,不是这个页面。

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
| `orbweb_cache_bytes_held` | gauge | — | `MemoryCache::bytes_held()` |
| `orbweb_cache_budget_bytes` | gauge | — | `MemoryCache::budget()` |
| `orbweb_cache_responses_total` | counter | `listener`、`site`、`verdict` | `cache::verdict()` 的返回值(`HIT`/`MISS`/`STALE`/`REVALIDATED`/`BYPASS`),与 `X-Cache` 头同一个函数;记在**服务出这份响应的那个站点**上 |
| `orbweb_limit_rejected_total` | counter | `listener,site,kind` | 选限速状态码处,`kind=rate\|concurrent` |
| `orbweb_rate_limit_keys` | gauge | — | `RateTable::len()` |
| `orbweb_cert_expiry_days` | gauge | `domain` | 证书仓库里每张证书的 `seconds_left/86400`,可为负 |
| `orbweb_config_version` | gauge | — | 正在服务的配置版本号(= Admin API 的 `ETag`) |
| `orbweb_config_last_apply_success` | gauge 0/1 | — | 上一次应用配置是否成功 |
| `orbweb_log_dropped_total` | counter | `reason` | 写线程受理后又丢掉的日志行:`queue_full`(盘跟不上流量)、`disk`(路径冷却)、`stderr`(错误日志缓冲溢出)。日志盘满时这是仅剩的信号之一,见 [12-async-log-writer.md](12-async-log-writer.md) |
| `orbweb_log_queue_depth` | gauge | — | 正在写线程队列里排队的日志行数 |
| `orbweb_log_open_files` | gauge | — | 写线程当前持有的访问日志文件数 |

命中率不单独设指标:Prometheus 侧用 `rate(orbweb_cache_responses_total{verdict="HIT"}[5m]) / rate(orbweb_cache_responses_total[5m])` 算,存两个 counter 就够,存「命中率」会在抓取间隔上出错。两边都加上 `{site="…"}` 就是那一个站点的命中率。一次缓存响应都没发出去的站点**根本不发这一族序列**(发了零会被读成「只会 MISS 的缓存」),所以那种站点上 `rate()` 是空,不是 0。

:::note 三处与最初设计不同,都是实现时定下来的
- **`orbweb_requests_active` 而不是 `connections_active`。** pingora 没有按 listener 暴露 accept/close 钩子,而「正在处理几个请求」才是限速与容量要看的那个数。它在 `Ctx` 上挂一个 guard,`Drop` 里减一,所以任何退出路径(包括没走到日志钩子的那条)都会归零。
- **`orbweb_rate_limit_keys` 只报限速令牌桶表。** 并发表是 count-min sketch 压在定长数组上,没有诚实的「当前不同键数」可报,宁可不报。
- **`orbweb_cert_expiry_days` 只有 `domain`。** 证书仓库是全进程共享的(SNI 查这里),一张证书可能同时服务多个 listener,挂 `listener` 标签会自相欺骗。仓库里既有 ACME 签发的,也有启动时从 `listen.tls.cert` 装进去的那张,两者都在指标里。
:::

## 格式与基数约定

- 文本格式 v0.0.4:每个指标一组 `# HELP` + `# TYPE`,随后是样本;`# EOF` 不写。直方图的样本落在 `<name>_bucket{le="…"}` / `_sum` / `_count` 上,`# TYPE` 只打在 `<name>` 上 —— 解析器按 `_bucket` 后缀找桶,少了这个后缀样本会被当成一个带陌生标签的普通指标。
- 标签集合固定,启动时定下,不在运行期新增取值。基数按最坏情况核:每站点一组 histogram(13 桶 + `_sum` + `_count`),站点数 × 15 条时间序列;每后端一条 `orbweb_backend_healthy`。状态用 `status_class`(`2xx`/`3xx`/`4xx`/`5xx`/`upgrade`/`err`)而不是 `status`,否则一个爱回 4xx 的站点能凭空造出几十条序列。`upgrade` 只收 `101`:协议切换的会话没有响应体,把它记成 `err` 会让一个健康的 WebSocket 站点在图上看像坏了(见 [04-features.md](04-features.md) 的隧道一节)。
- 不放的标签:客户端 IP(基数无上限)、完整 path、user agent。这些留在访问日志里,指标只回答量级问题。
- 计数器只增不减,进程重启归零,`rate()` 自己处理 counter reset。
- histogram 桶:`2ms, 5ms, 10ms, 25ms, 50ms, 100ms, 250ms, 500ms, 1s, 2.5s, 5s, 10s, +Inf`。P99 是验收项(与 nginx 的对比目标),桶要能区分「亚毫秒」和「几毫秒」,否则本地回环上的数据全挤在第一个桶里。
- 采集开销:请求路径上只做原子自增加一次桶定位,不排序、不加锁、不分配。渲染侧遍历指标注册表 × 桶,抓取时才走。

站点指标从**指标注册表**渲染,不从路由表:注册表按 `listener+site` 存计数器,reload 重建路由表时条目留在注册表里,所以 `rate()` 不会在两次抓取之间看到断崖;被删掉的站点停止增长但历史可读。未匹配任何站点的请求记在 `site="-"` 下(与访问日志同一个名字),它属于 listener 而不属于任何站点,因此也不在任何路由表里 —— 按表渲染会把它整个漏掉。

## `/healthz` 与 `/readyz`

| 端点 | 语义 | 判据 |
| --- | --- | --- |
| `GET /healthz` | 进程活着,事件循环没死 | 恒定 200 `ok`,不查任何依赖,不要 token |
| `GET /readyz` | 能正确服务流量 | 有站点在服务,且这些站点的 location 引用的每个 upstream 都还有可用后端(主动检查通过且未被 `passive:` 标记);否则 503,正文列出空掉的 upstream 名 |

两者必须分开:滚动发布时 LB 该摘掉的是「全 502」的实例,不是「进程还在」的实例。`/readyz` 因此要看后端健康,而 `/healthz` 恰恰不能看 —— 后端全挂时重启进程不会让情况变好,让编排系统此时杀掉进程只会雪上加霜。`/readyz` 只查「正在被引用的」upstream:一个没人用的池子空了不该让这个实例摘出去。

## 运行时改日志级别

错误日志的阈值由 `src/logger.rs` 自己管(不再用 `env_logger` 的过滤器):启动时照 `RUST_LOG` 解析出「一个全局阈值 + 若干 `target=level` 覆盖」,之后全局阈值存在一个原子量里,是唯一的判定处。`log::set_max_level` 始终跟到最宽的那条规则,否则 `log` 会在问到 logger 之前就把行丢掉 —— 这正是「级别放开了却没日志」的成因。

- `GET /log/level` → `{"level":"info","targets":{"access":"info"}}`。
- `PUT /log/level` `{"level":"debug"}` 改全局;`{"level":"debug","target":"orbweb::pool"}` 只改那一个 target(覆盖 `RUST_LOG` 里的同名规则)。级别写错 → 422 并列出可选值。
- 改动**不落盘**,重启回到 `RUST_LOG` / 默认 `info`。运行期调级别是排障动作,不是配置;访问日志开哪个文件、什么格式仍是配置,走 [07-admin-api.md](07-admin-api.md) 的应用流程并进审计。
- 每次调用记一条 error 级日志(谁把什么调到了什么级别),否则事后看不出「那段时间为什么没日志」。
- `RUST_LOG` 的 `target=level` 仍是更窄的那条规则:它只能收紧,不能把某个 target 放到运行期阈值之上 —— 要放开就调全局。

## 验收标准

`tmp/metrics_check.sh` 逐条覆盖(55 项,全部通过):

:::steps
- ✓ `/metrics` 是 `text/plain; version=0.0.4`,没有 token 时 401
- ✓ 每个出现的样本名都有 `# TYPE`(直方图的 `_bucket`/`_sum`/`_count` 除外,它们归在 `<name>` 的 TYPE 下)
- ✓ 打 20 个请求后 `orbweb_requests_total{…,status_class="2xx"}` 正好 +20,`_count` 与 `+Inf` 桶同为 20,桶累计不减且不超过 `_count`,`_sum` 是合理的秒数
- ✓ 上游尝试数与耗时 `_count` 同为 20(没有重试就没有多余尝试)
- ✓ 未匹配站点的请求记在 `site="-"` 下
- ✓ 空闲时 `orbweb_requests_active` 回到 0
- ✓ 缓存站点第二次请求后 `verdict="HIT"` 与 `verdict="MISS"` 各 1,`orbweb_cache_bytes_held` 与 `/status` 报的数一致
- ✓ `limits.rate` 打满后 `orbweb_limit_rejected_total{kind="rate"}` 增加,`orbweb_rate_limit_keys` ≥ 1,`kind="concurrent"` 保持 0
- ✓ 两个后端 `orbweb_backend_healthy` 为 1;杀掉后端 → 指标转 0、`/readyz` 503 并点名该 upstream、`/healthz` 仍 200;恢复后回到 200
- ✓ `orbweb_cert_expiry_days{domain=…}` 报出监听证书剩下的天数
- ✓ `orbweb_config_version` 与 `/status` 一致;一次被拒的写让它不动并把 `last_apply_success` 打到 0,一次成功的写把它抬回 1 且版本 +1
- ✓ `POST /reload` 不重置计数器;reload 新增的站点立刻有自己的序列
- ✓ `PUT /log/level` 调到 debug 后 debug 行立刻出现、调回 info 后停止,改动本身记进日志;非法级别 422
:::

没做的:`promtool check metrics` 的机器校验(本机未装 promtool),格式约定靠上面的断言与 `src/metrics.rs` 的单元测试守着。与 nginx 的同机基准在 [WORKLOG.md](../WORKLOG.md) 的 6.2。
