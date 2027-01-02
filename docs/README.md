# orbweb 文档

基于 [pingora](https://crates.io/crates/pingora) 的 nginx 类高性能反向代理:多站点动态配置,进阶支持 ACME 证书自动签发与 Web 配置管理。

| 文档 | 内容 |
| --- | --- |
| [01-overview.md](01-overview.md) | 定位、能力矩阵、与 nginx/pingora 的关系、不做什么 |
| [02-architecture.md](02-architecture.md) | 进程与服务模型、请求流水线、模块划分、热加载与零停机升级 |
| [03-config-reference.md](03-config-reference.md) | 配置全量参考:每个字段的类型、默认值、校验规则 |
| [04-features.md](04-features.md) | 功能语义:路由、负载均衡、健康检查、rewrite、静态文件、限速、认证、日志字段、错误码 |
| [05-operations.md](05-operations.md) | 部署与运维:命令、daemon、热加载、升级、systemd/Docker、故障排查、调优 |
| [06-development.md](06-development.md) | 开发:构建、测试、端到端检查、加一个配置字段/功能要走的路 |
| [07-admin-api.md](07-admin-api.md) | Admin API:不重启改配置、乐观锁、审计、坏配置回退、按 URL 清缓存 |
| [08-tls-acme.md](08-tls-acme.md) | 证书:SNI 选证、ACME 自动签发与续期(M4) |
| [09-web-ui.md](09-web-ui.md) | 内嵌管理页面(M5) |
| [10-metrics.md](10-metrics.md) | 指标与健康端点、运行时日志级别(M5) |
| [11-roadmap.md](11-roadmap.md) | 里程碑状态与未完成项 |
| [12-async-log-writer.md](12-async-log-writer.md) | 异步日志写线程(设计):队列 + 专用线程、`log_flush` 落盘间隔、退出排空、故障语义 |
| [13-architecture-remediation.md](13-architecture-remediation.md) | 架构评审问题、整改方案、兼容性与验收标准 |
| [14-ai-api-proxy.md](14-ai-api-proxy.md) | OpenAI 兼容 AI API 代理:配置、边界与验收标准(2026-12-31 已实现,七步全落) |
| [15-http-gateway-roadmap.md](15-http-gateway-roadmap.md) | HTTP 网关定位、差异化功能建议和优先级(规划中) |
| [16-restart-semantics.md](16-restart-semantics.md) | 重启语义:`check`/`run --test`/`reload`/`restart`/`--upgrade` 各做什么、`systemctl restart` 那 15 秒从哪来、改成交接式之后的实测(§4 的 C1/C2/A 已落地) |
| [17-config-guide.md](17-config-guide.md) | 配置指南:文件在哪、怎么改、改了要不要重启、值的写法(管理页「配置说明」的指南那一半) |
| [18-spa-fallback-boundary.md](18-spa-fallback-boundary.md) | SPA 缺文件的边界(`fallback_scope`)怎么划,以及 catchall 的介入入口为什么只有一个、怎么把它钉成不变量(访问行 `hostmatch=`) |
| [19-gateway-feature-map.md](19-gateway-feature-map.md) | 横向功能对照(2027-01-01):Caddy/Traefik/nginx/Envoy/HAProxy/YARP/Kong/APISIX/KrakenD/Tyk 与 AI 网关各有什么、谁开源谁付费、orbweb 缺哪几格与落点成本;优先级本身在 15 |
| [20-nginx-migration.md](20-nginx-migration.md) | `orbweb from-nginx`:读 nginx 配置出 orbweb 草稿,以及为什么重点在「翻不动的东西逐条点名」而不是在草稿本身 |
| [21-tracing.md](21-tracing.md) | 分布式追踪(`server.trace`):OTLP/HTTP 导出、采样口径、脱敏的界线,以及「导出坏了不能影响请求」是怎么落地的 |

进度与待决策在仓库根的 [TODO.md](../TODO.md),逐轮验证记录在 [WORKLOG.md](../WORKLOG.md);这里是「怎么用与为什么这样设计」,那两个文件是「做到哪一步、验过什么」与「当时是怎么验的」。

## 三十秒上手

```sh
cargo build --release
target/release/orbweb check -c conf/orbweb.yaml     # 校验配置,一次列出所有错误
RUST_LOG=info target/release/orbweb run -c conf/orbweb.yaml
```

仓库自带的 `conf/orbweb.yaml` + `conf/conf.d/example.yaml` 是可跑的:HTTP 与 HTTPS 各一个 listener,静态站点、反代站点、维护页兜底,后端指向 `127.0.0.1:9001/9002`(自己起两个 echo 服务即可看到加权分配)。

冒烟测试(自带 echo 后端、静态目录、htpasswd、自签证书,336 项断言,约 90 秒):

```sh
./tmp/m2_check.sh
```

另外几套端到端:响应缓存 `./tmp/cache_check.sh`(178 项)、Admin API 与浏览器登录 `./tmp/m3_check.sh`(357 项)、配置 watcher `./tmp/watch_check.sh`(32 项)、指标 `./tmp/metrics_check.sh`(61 项)、WebSocket 隧道 `./tmp/ws_check.sh`(45 项)、停机窗口 `./tmp/shutdown_check.sh`(13 项)、socket activation `./tmp/socket_activation_check.py`(10 项,只能 Linux)、后端 HTTP/2 `./tmp/h2_check.sh`(27 项)、ACME `./tmp/acme_check.sh`(66 项)与 `./tmp/dns01_check.sh`(32 项)。管理页面本身在浏览器里走查,`cargo test`(438 项,2026-12-31 实测,Linux 上的数字还没复跑)之外还有 `cd web && pnpm test`(245 项 / 19 个文件),见 [09-web-ui.md](09-web-ui.md)。这些脚本随仓库分发(`.gitignore` 的 `!tmp/…` 白名单),跑出来的配置、日志、证书与 `.last-good/` 不入库。

## 配置最短路径

```yaml
server:
  threads: 4

listen:
  - id: web
    addr: "0.0.0.0:80"

upstreams:
  app:
    servers: ["10.0.0.11:8080", "10.0.0.12:8080"]
    health_check: {enabled: true, type: http, path: /healthz, interval: 5s}

sites:
  app:
    server_names: [app.example.com]
    listen: [web]
    locations:
      - path: /assets/
        root: /srv/app/assets
      - path: /
        upstream: app
```

字段全表见 [03-config-reference.md](03-config-reference.md)。
