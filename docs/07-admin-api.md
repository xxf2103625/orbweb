# Admin API(M3,未实现)

本文范围:Admin API 的接口形态、与现有热加载代码的接合点、变更审计与回滚的存储形态。[TODO.md](../TODO.md) 第 3 节全部条目未勾选:本文描述的是设计,`src/` 里还没有对应代码。

## 现状与差距

改配置目前只有一条路:编辑 YAML → `SIGHUP` 或 `orbweb reload` → `ReloadService::reload_once()` 换表。没有 HTTP 入口,没有版本概念,没有「只摘一个后端」的动作。

| 能力 | 状态 | 落点 |
| --- | --- | --- |
| 配置 HTTP 读写 | 未实现(M3) | 新增 `src/admin.rs` |
| 不 reload 改站点并生效 | 未实现(M3) | 走 `reload.rs` 现成的换表路径 |
| 运行期增删后端 | 未实现(M3) | `pool.rs::spawn` 的 `Static` 换成动态 `Discovery` |
| 变更审计与回滚 | 未实现(M3) | 新增 `state/audit/` |
| 缓存 purge 对外入口 | 未实现(M3) | `cache.rs` 的 `Storage::purge` 已实现,缺的是调用方 |
| 配置 watcher(文件变更自动生效) | 未实现(M3) | `reload.rs` 加一路事件源 |

## 目标

- 不重启、不 `reload` 就能改站点与后端,新请求立即生效;存量连接不受影响。
- 每次应用留下版本、操作者、diff,能一条命令回到任意历史版本。
- 文件仍是唯一真源:API 写的是文件,不是「只改内存」。这样 `orbweb check -c` 与进程内状态永远一致,`--upgrade` 之后不会退回旧配置。

## 为什么需要版本号

入口从「一个人 + 一个编辑器」变成「编辑器 + Web UI + CI」之后,`PUT` 全量配置就是 last-writer-wins:甲读出配置、乙在此期间加了站点、甲保存,乙的站点静默消失,而且配置仍然合法,`check` 不会报。所以写接口必须带版本:客户端 `GET` 时拿到 `ETag`,`PUT` 时原样送回 `If-Match`,不匹配就 412 让客户端重新合并。这是乐观锁,和 nginx 的「改完 `-s reload`」相比多一次往返,换来的是「没人会被静默覆盖」。

## 接口草案

框架按 [TODO.md](../TODO.md) 的待决策结论用 `axum`,与请求路径同进程、独立 listener,默认 `127.0.0.1:8080`,可改 unix socket。计划字段(`src/config.rs` 里还没有):`admin.listen`、`admin.unix_socket`、`admin.token`、`admin.allow`。

| 方法 | 路径 | 请求体 | 响应 |
| --- | --- | --- | --- |
| GET | `/api/config` | — | 全量合并后 YAML + `ETag: "<version>"` |
| POST | `/api/check` | 候选 YAML | `200 {errors:[],warnings:[]}`,校验失败也回 200,由数组表达 |
| PUT | `/api/config` | 候选 YAML,`If-Match` 必填 | `200` 已生效 + 新 `ETag`;diff 见下 |
| GET | `/api/sites` | — | 站点列表:绑定的 listener、location 数、后端健康摘要 |
| GET/PUT/DELETE | `/api/sites/{name}` | 站点 YAML | 单站点读改写,同样要 `If-Match` |
| PUT | `/api/upstreams/{name}/servers` | `{servers:[{addr,weight}]}` | 后端集合替换,不重建 listener |
| POST | `/api/upstreams/{name}/backends/{addr}/down` | `{reason?}` | 手动摘除;`DELETE` 同径恢复 |
| POST | `/api/cache/purge` | `{url}` 或 `{site,path}` | `200 {purged:true}` / `404` 无此条目 |
| GET | `/api/status` | — | 版本、listener/站点/upstream 计数、缓存 `bytes_held`/预算 |
| GET | `/api/audit` | — | 最近 N 次应用:版本、时间、操作者、diff 摘要 |
| POST | `/api/rollback/{version}` | `If-Match` 必填 | 用历史内容重放一次应用 |
| GET | `/api/certs` | — | 证书列表与到期倒计时(M4 后才有 ACME 项) |

写请求的语义固定为两段:先校验后应用。`PUT /api/config` 内部先跑 `Config::load` + `Config::validate`,再算 diff 与结构指纹,全部通过才落盘并换表;任何一步失败都不写文件,直接返回错误,进程状态不变。Web UI 的「预览 diff」用的就是这一段(见 [09-web-ui.md](09-web-ui.md))。

错误码:

| 码 | 条件 |
| --- | --- |
| 400 | YAML 解析失败或语义校验有 error;body 里给出 `errors` 数组,文案与 `orbweb check` 同源 |
| 401 / 403 | 缺 token / 角色只读却写 / 来源不在 `admin.allow` |
| 404 | 站点、upstream、后端、缓存条目不存在 |
| 409 | 变更是结构性的,热加载拒绝(见下),需要 `orbweb run --upgrade` |
| 412 | `If-Match` 与当前版本不符,附当前 `ETag` 与远端 diff |
| 422 | 只有 warning:允许 `?force=true` 应用,否则拒绝 |
| 500 | 落盘或换表失败(磁盘只读、权限);此时文件未改,响应里说明回滚状态 |

结构性变更的判定不重写一遍,直接复用 `reload.rs::structural_parts` 与 `changed_parts`:线程数、listener 列表、TLS 材料、upstream 拓扑、`server.cache`。409 的文案沿用 `reload_once` 现有那句 `… changed; apply with \`orbweb run --upgrade\` (only sites can be hot-reloaded)`,API 与 SIGHUP 两条通道说同一套话。

## 与现有代码的接合点

| 真实符号 | 位置 | Admin API 怎么用 |
| --- | --- | --- |
| `Config::load(&Path) -> Result<Config, Vec<String>>` | `config.rs:695` | 校验候选文本时先落临时文件再 load,复用 include 合并与路径 absolutize |
| `Config::validate() -> Report` | `config.rs:833` | `Report{errors, warnings}` 直接序列化成 400/422 的 body |
| `SiteTable::build(&cfg, listen_id)` | `router.rs:93` | 为每个 listener 编译新表,全部成功才继续(与 `reload_once` 同一顺序) |
| `ReloadableTable::replace(SiteTable)` | `reload.rs:42` | 当前是私有方法,只有 `ReloadService` 能调 |
| `ReloadService::reload_once() -> Result<bool, String>` | `reload.rs:131` | 应用动作的唯一入口 |
| `structural_parts` / `changed_parts` | `reload.rs:62` / `reload.rs:96` | 409 判定与文案 |
| `cache::handle() -> Option<&'static MemoryCache>` | `cache.rs:327` | purge 与 `/api/status` 的缓存读数 |
| `Storage::purge`(`MemoryCache`) | `cache.rs:393` | 已实现,按 `PurgeTarget` 算 key 后 `remove` |
| `logging::files()` → `LogFiles::reopen` | `logging.rs:505` / `logging.rs:421` | 改完 `access_log.file` 后重开文件,与 logrotate 同一路径 |

两个需要动代码的点:

- **换表入口**。不把 `ReloadableTable::replace` 改公开。Admin API 写完文件后调 `reload_once()`,好处是「文件是唯一真源」这条不变量只有一条实现路径,不存在「内存新、文件旧」的状态;代价是每次应用重读一遍 include,站点数量级下这点开销可以忽略。
- **后端集合**。`pool.rs::spawn` 用 `Backends::new(Static::new(backends))`,`Static` 的后端集合建好就不变。运行期增删要换成 orbweb 自己的 `Discovery` 实现(`pingora::lb::discovery`),`discover()` 从一个 `ArcSwap<BTreeSet<Backend>>` 读,写侧改完这个 `ArcSwap` 再调 `LoadBalancer::update()`:它跑一次 discovery 并在回调里重建 selector,健康检查与被动摘除的状态不受影响。TODO.md 第 3 节写的「`Backends` + `Notification`」在 pingora 0.9.1 里就是这个 `update` 回调,没有独立的 `Notification` 类型。新增 upstream 本身仍是结构性变更(`structural_parts` 里有 `upstream \`{name}\``),要 `--upgrade`。

`purge` 挂在 Admin API 而不是别处,理由有两条:它是「运行时改状态」而不是「改配置」,和手动摘后端是同一类动作,该在同一个端口、同一套鉴权后面;而 `cache.rs` 侧已经齐了——`Storage::purge` 能按 key 删条目并回收 `held` 字节,`cache::handle()` 是进程内取 store 的现成句柄,缺的只是把 URL 映射成缓存键(`map_key` 的形态)并暴露一个 HTTP 入口。为它单开端口只会多一套 TLS 与鉴权。

## 变更审计与回滚

存储用目录,不用数据库:

```text
state/
└── audit/
    ├── index.jsonl          # 每次应用一行:版本、时间、操作者、来源、diff 摘要、结果
    ├── 000012.yaml          # 应用后的完整配置(入口文件 + include 展开前的原文)
    └── 000012.meta.json     # 版本、actor、来源(API/socket + pid / SIGHUP)、diff(unified)
```

- 版本 = 单调递增序号 + 配置内容哈希。`ETag` 用它,所以「同一份内容重复保存」不会推进版本。
- 操作者来自 token 或 session;`SIGHUP`/watcher 触发的应用记 `actor: "file"`,让审计能区分「人改的」和「磁盘上冒出来的」。
- 保留最近 64 版,超出按序号删最旧的;`index.jsonl` 只追加,读时倒序取尾。
- 回滚不是原地撤销,而是「把历史内容当作一次新的应用」:同样过 `Config::load`、`validate`、`structural_parts`。历史版本引用了已经不存在的路径或证书时,回滚返回 400/409,而不是把进程带进坏配置。

## 验收标准

- 起进程后 `PUT /api/sites/{name}` 加一个站点,不发信号不打断连接,新域名立刻可访问;期间对老站点的打流请求 0 失败。
- 两个客户端拿同一 `ETag` 先后 `PUT`,后者 412,且第一个的改动仍在文件里。
- 改 `server.threads` 或加 listener → 409,正文点名是哪一项;`orbweb run --upgrade` 后生效。
- `PUT /api/upstreams/{name}/servers` 摘掉一个后端,新请求不再选中它;加回来恢复参与,健康检查状态连续(不因换池重新计 `fall`/`rise`)。
- `POST /api/cache/purge` 之后同一 URL 第一次 `X-Cache: MISS`,第二次 `HIT`;purge 不存在的条目回 404。
- `POST /api/rollback/{version}` 回到改动前,`GET /api/config` 与该版本内容一致,`/api/audit` 里留下这次回滚自身。
