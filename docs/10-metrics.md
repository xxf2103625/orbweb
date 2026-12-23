# 指标与健康端点(M5,未实现)

本文范围:`/metrics` 该暴露什么、Prometheus 文本格式约定、`/healthz` 与 `/readyz`、运行时改日志级别。[TODO.md](../TODO.md) 第 6 节全部条目未勾选;`src/` 里现在没有任何 metrics 代码(`rg -i metrics src/` 无命中),计数器一个都还没有。

## 暴露位置

与 Admin API 同端口同进程,即 `server.admin.listen`(默认 `127.0.0.1:8088`)(见 [07-admin-api.md](07-admin-api.md))。`/metrics` 不挂到业务 listener 上:抓取流量混进访问日志会污染每站 QPS,而且指标本来就不该对公网开放。渲染是拉取时现算 —— gauge 读原子量,histogram 读预置桶,不缓存整篇文本。

## 指标集

命名照 Prometheus 约定:单位进名字不进 label,计数器 `_total` 结尾,gauge 用现在时。

| 指标 | 类型 | 标签 | 来源 | 状态 |
| --- | --- | --- | --- | --- |
| `orbweb_build_info` | gauge=1 | `version` | `CARGO_PKG_VERSION` | 未实现 |
| `orbweb_connections_active` | gauge | `listener` | listener  accept/close 钩子自增自减 | 未实现 |
| `orbweb_requests_total` | counter | `listener,site,status_class` | `logging_filter` 里加,与访问日志同源(`logging::AccessFields`) | 未实现 |
| `orbweb_request_duration_seconds` | histogram | `site` | `Ctx` 的总耗时(`start` 起算) | 未实现 |
| `orbweb_upstream_duration_seconds` | histogram | `upstream` | `Ctx` 的上游耗时 | 未实现 |
| `orbweb_upstream_attempts_total` | counter | `upstream` | `Ctx.attempts > 1` 时加,即「重试数」 | 未实现 |
| `orbweb_backend_healthy` | gauge 0/1 | `upstream,backend` | 主动健康检查结论 + `UpstreamGroup::passive_available` | 未实现(读接口要新增) |
| `orbweb_cache_bytes_held` | gauge | — | `cache::handle()` → `MemoryCache::bytes_held()` | 读数已实现,缺导出 |
| `orbweb_cache_budget_bytes` | gauge | — | `MemoryCache::budget()` | 同上 |
| `orbweb_cache_responses_total` | counter | `verdict` | `cache::verdict(&CachePhase)` 的返回值(`HIT`/`MISS`/`STALE`/`REVALIDATED`/`BYPASS`),与 `X-Cache` 头同一个函数 | 未实现 |
| `orbweb_limit_rejected_total` | counter | `site,kind` | `proxy.rs` 里选限速状态码处,`kind=rate\|concurrent` | 未实现 |
| `orbweb_limit_keys` | gauge | `table` | `RateTable::len()`、`ConcurrencyTable::count()` | 读数已实现,缺导出 |
| `orbweb_cert_expiry_days` | gauge | `listener,domain` | M4 前对 `listen.tls.cert` 解析 `not_after` 即可算;ACME 后从证书仓库读 | 未实现 |
| `orbweb_config_version` | gauge | `version` | M3 的版本号 | 未实现 |
| `orbweb_config_last_apply_success` | gauge 0/1 | — | M3 的应用结果 | 未实现 |

命中率不单独设指标:Prometheus 侧用 `rate(orbweb_cache_responses_total{verdict="HIT"}[5m]) / rate(orbweb_cache_responses_total[5m])` 算,存两个 counter 就够,存「命中率」会在抓取间隔上出错。

## 格式与基数约定

- 文本格式 v0.0.4:每个指标一组 `# HELP` + `# TYPE`,随后是样本;`# EOF` 不写。
- 标签集合固定,启动时定下,不在运行期新增取值。基数按最坏情况核:每站点一组 histogram(12 桶 + `_sum` + `_count`),站点数 × 14 条时间序列;每后端一条 `orbweb_backend_healthy`。状态用 `status_class`(`2xx`/`3xx`/`4xx`/`5xx`/`err`)而不是 `status`,否则一个爱回 4xx 的站点能凭空造出几十条序列。
- 不放的标签:客户端 IP(基数无上限)、完整 path、user agent。这些留在访问日志里,指标只回答量级问题。
- 计数器只增不减,进程重启归零,`rate()` 自己处理 counter reset。
- histogram 桶:`2ms, 5ms, 10ms, 25ms, 50ms, 100ms, 250ms, 500ms, 1s, 2.5s, 5s, 10s, +Inf`。P99 是验收项(与 nginx 的对比目标),桶要能区分「亚毫秒」和「几毫秒」,否则本地回环上的数据全挤在第一个桶里。
- 采集开销:请求路径上只做原子自增加一次桶定位,不排序、不加锁、不分配。渲染侧遍历站点 × 桶,规模是站点数 × 14,抓取时才走。

## `/healthz` 与 `/readyz`

| 端点 | 语义 | 判据 |
| --- | --- | --- |
| `GET /healthz` | 进程活着,事件循环没死 | 返回 200,不查任何依赖 |
| `GET /readyz` | 能正确服务流量 | 至少一个 `ReloadableTable` 有站点(`site_count() > 0`),且该请求路径上的 upstream 有健康后端;否则 503 |

两者必须分开:滚动发布时 LB 该摘掉的是「全 502」的实例,不是「进程还在」的实例。`/readyz` 因此要看后端健康,而 `/healthz` 恰恰不能看 —— 后端全挂时重启进程不会让情况变好,让编排系统此时杀掉进程只会雪上加霜。

## 运行时改日志级别

现状:`main.rs:83` 一次性 `env_logger::Builder::from_env(Env::default().default_filter_or("info")).init()`。`log::set_max_level` 虽然能在运行期改全局阈值,但 env_logger 自己的 filter 仍按启动时的 `RUST_LOG` 判定,两者不一致时会出现「级别放开了却没日志」或反之。所以要做的是换掉 logger:自建一个薄 `log::Logger`,级别从 `AtomicU8` 读,`RUST_LOG` 只作初值,`env_logger` 的格式部分保留或照抄。

接口:`PUT /log/level`,body `{level, target?}`。`target` 沿用现有分类(`access`、`slow`、error 日志各自的 target,见 `logging.rs`),不传就是全局。语义边界要写清:

- 改动**不落盘**,重启回到 `RUST_LOG` / 默认 `info`。运行期调级别是排障动作,不是配置。
- 每次调用记一条 error 级日志(说明谁把级别调到了什么),否则事后看不出「那段时间为什么没日志」。
- 访问日志的开关不在这里:`access_log.enabled` 是配置,改了要走 [07-admin-api.md](07-admin-api.md) 的应用流程并进审计。

## 验收标准

- `curl -s 127.0.0.1:8080/metrics | promtool check metrics` 通过;每个指标都有 HELP/TYPE。
- 打 1000 个请求后 `orbweb_requests_total{site="…",status_class="2xx"}` 增加 1000;`orbweb_request_duration_seconds_bucket` 的 `_sum`/`_count` 与桶计数自洽。
- 缓存站点第二次请求出 `HIT` 后 `orbweb_cache_responses_total{verdict="HIT"}` 增加;`orbweb_cache_bytes_held` 与 `/status` 报的数一致。
- 触发一次限速 429,`orbweb_limit_rejected_total{kind="rate"}` 增加 1。
- 杀掉全部后端:`/healthz` 仍 200,`/readyz` 503;恢复后回到 200。
- `PUT /log/level {"level":"debug"}` 后立刻能看到 debug 行,`{"level":"info"}` 后消失,重启后回到 `RUST_LOG`。
