# Web 配置页面(M5,未实现)

本文范围:管理页面的形态、表单与 YAML 的关系、实时视图的数据来源、认证与静态资源打包。[TODO.md](../TODO.md) 第 5 节全部条目未勾选。它依赖的 Admin API 已经有一半了 —— 配置读写、`ETag`/`If-Match`、审计、回滚、状态视图都在([07-admin-api.md](07-admin-api.md)),站点级与后端级接口还没有,所以本文基本是设计。

## 形态

单二进制内嵌:前端产物用 `include_dir` 编进可执行文件,与 Admin API 同进程、同 listener(`axum`)。

```text
GET  /ui/              → index.html(内嵌)
GET  /ui/assets/*      → 前端静态资源(内嵌,带内容哈希的长缓存)
GET  /config /status … → Admin API(已实现,路径没有 /api 前缀)
GET  /logs/stream      → SSE(计划)
```

UI 自身可以走 orbweb 的证书体系:内置一个站点(`ui.orbweb.local` 之类),于是管理页面也是 HTTPS,不需要为它单独准备证书。代价是要小心「UI 挂了自己改不了自己」,所以 Admin listener 允许 `server.admin.listen: 127.0.0.1:8088` 明文兜底(已实现,见 [07-admin-api.md](07-admin-api.md)),内置站点只是可选加成。

## 页面范围

首版收敛为「只读监控 + 站点/upstream 编辑 + 证书管理」,日志页与指标页后置。

| 页面 | 内容 | 依赖接口 | 首版 |
| --- | --- | --- | --- |
| 站点列表 | 启停、绑定的 listener、location 数、证书到期、后端健康摘要 | `GET /sites`(计划)、`GET /status`(已有) | 是 |
| 站点编辑器 | 表单 + YAML 双向,保存前校验,diff 预览后应用 | `POST /check`(已有)、`PUT /sites/{name}`(计划) | 是 |
| upstream 视图 | 每个后端健康状态、摘除原因、手动摘除/恢复 | `GET /upstreams`(计划)、`PUT /upstreams/{name}/servers`(计划) | 是 |
| 证书页 | 列表、到期时间、手动续签、ACME 事件日志 | `GET /certs`(M4) | 是 |
| 日志页 | access/error log 尾部实时流 | `GET /logs/stream` | 后置 |
| 指标页 | QPS、P99、错误率、缓存命中率 | 读 `/metrics` 快照([10-metrics.md](10-metrics.md)) | 后置 |

## 表单与 YAML 的关系

真源是 YAML,不是表单。理由:配置字段多且还在增加,表单永远落后于 `config.rs`;更要紧的是 `docs/06-development.md` 的加字段流程不应该因为要加表单项而从六步变成八步。规则:

- 表单的 schema 由配置模型的元数据生成,字段说明与默认值只写一处。
- 表单改动落到 YAML 文本时做**定点修改**:改哪个键就只重写那个键所在的行区间,注释、键顺序、`include` 结构都保留。整篇反序列化再序列化会把注释洗掉,而注释是配置可读性的一半。
- 直接编辑 YAML 后,表单按解析结果重新渲染;解析失败时表单只读并显示 `POST /check` 的 `errors`。
- 「同步」的定义是两边产生同一份文本,不是各自维护一份状态。

## 预览后应用

保存不直接生效:

1. `POST /check` 拿 `errors`(现在只有 error,warning 不拦);有 error 就地停住。
2. 本地算 unified diff 展示,连同目标 `ETag`。
3. 确认按钮发 `PUT` + `If-Match`。412 说明别人在这期间改过:重新拉取、重算 diff、让用户确认合并,不静默覆盖。

这条流程是乐观锁唯一能被用户看见的地方,细节见 [07-admin-api.md](07-admin-api.md)。

## 实时视图的数据来源

后端健康视图要的是「每个后端 + 当前状态 + 摘除原因」。现在 `pool.rs` 只有选端用的读接口:`Pools::get`、`UpstreamGroup::backend_count()`、`UpstreamGroup::passive_available(&backend)`、`select_any`。缺一个快照方法(未实现),要新增:返回 `BTreeMap<Backend, BackendStatus>`,`BackendStatus` 至少含主动健康检查结论、被动摘除的剩余冷却时间(来自 `Passive` 的 `fail_timeout`)、最近一次失败原因。

刷新用 5s 轮询,不用 WebSocket:健康状态变化本身以 `health_check.interval` 为尺度,推流不会更快,反而要多维护一路连接。日志才需要推(见下)。

## 日志流

SSE 尾随 `access_log.file` 与 `server.error_log`:按 1s 轮询 inode + offset,增量写出。1s 是对的,因为访问日志本来就是 1s 批量落盘(`logging.rs` 的缓冲 + `flush`),更快的轮询只是空转。必须处理 inode 变化 —— `LogFiles::reopen()` 服务 logrotate 的 `postrotate`,文件被换掉后要继续读新文件而不是停在旧 offset 上。`server.error_log` 只在 daemon 模式写文件,前台模式下日志在 stderr,日志页要能说明这一点而不是显示空面板。

## 认证与角色

- 两种凭据:长期 token(`Authorization: Bearer`,给脚本与 CI)与 session cookie(给浏览器,登录得到)。**长期 token 已实现**:`server.admin.tokens` 每项一个 `role` 与 `name`,来源白名单 `server.admin.allow`、`unix:` 监听都在,见 [07-admin-api.md](07-admin-api.md)。session cookie 这一路还没做,下面三条都是它的。
- 两个角色:`viewer` 只能 `GET`(准确说是 `GET`/`HEAD`),`admin` 可写;写接口一律要求 admin,读接口允许任一 —— 已实现,`viewer` 的写请求得到 403。
- 口令存 `state/ui/credentials.json`,bcrypt 哈希,校验直接复用 `access.rs` 里 htpasswd 的 bcrypt 路径,不引第二套实现。
- 登录接口套 `limits.rs` 的令牌桶(按来源 IP),否则爆破无成本。
- CSRF:cookie 用 `SameSite=Lax`,写接口额外校验 `Origin` 与自身监听地址一致;token 请求不受影响,因为它不带 cookie。

## 静态资源内嵌的取舍

| 项 | 内嵌(`include_dir`) | 独立 SPA 部署 |
| --- | --- | --- |
| 部署 | 单文件,和「不装 nginx 也能改配置」的目标一致 | 要再起一个静态站点或第二个 listener |
| 体积 | 二进制 +1~3 MB | 不变 |
| 构建 | `cargo build` 前要先有前端产物;缺 `dist/` 时用一个空目录占位,让没有前端的开发环境照样能编译 | 与 cargo 无关 |
| 运行时路径 | 无外部路径依赖,升级即换 UI | `root` 配错就白屏 |
| 故障域 | UI 与代理同进程,UI 的 bug 可能拖慢代理 | 隔离 |

选内嵌。独立部署唯一的收益是故障隔离,但代价是配置里出现自指:管理页面自己需要一个站点配置,而这个配置写坏时你得先找到另一个能改文件的地方。UI 侧的代码约束(不在请求线程上做大 JSON 序列化、静态资源直接返回 `include_dir` 的字节切片)比隔离更划算。

## 验收标准

- 浏览器完成「新建站点 → 填表单 → 看 diff → 应用 → 立刻可访问」,不发信号不重启。
- 两个人同时打开同一站点的编辑器,后保存者看到 412 提示与合并视图,谁的改动都不丢。
- 表单改一个键之后保存,`git diff` 只显示那一行(注释与顺序未被打乱)。
- 杀掉一个后端,upstream 视图在 `health_check.interval` 内变红并给出原因;手动摘除的后端不参与选择但仍在列表里,可一键恢复。
- 未登录访问写接口回 401,`viewer` 角色发 `PUT` 回 403。
