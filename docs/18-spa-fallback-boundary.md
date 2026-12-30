# SPA 回退的边界与 catchall 的介入入口(**方案,未实现**)

两件要一起定的事,分开落:

1. **catchall 只兜「域名/host 没配上」这件事,今天已经是真的** —— 代码里它只有一个介入入口。要做的是把这个不变量从文档里的一句话变成**类型里的形状 + 访问行里看得见的字段**,并加断言,免得以后长出第二个入口。
2. **SPA 缺文件回 404 与 catchall 无关** —— 把缺文件变成 200 的是**同一个站点内**的 `fallback`(`try_files` 那一格),要改的是它的边界判定。

本轮只出方案,不改代码。

## 1. catchall 的介入入口只有一个,而且就是 host 缺失

| 环节 | 位置 | 事实 |
| --- | --- | --- |
| 选站点 | `src/router.rs:358-378` `SiteTable::find_match` | 顺序 exact → wildcard → regex → 名字写成 `*` → `default_site`。前三类命中返回 `NameMatch::Named`;**只有后两条**返回 `NameMatch::Default` |
| 兜底判定 | `src/proxy.rs:700-741` | `catchall` 布尔**只**由 `NameMatch` 算出;`server.unknown_host_action` 三档(`default_site` / `reject` / `redirect_https`)全部作用在这一步 |
| 归属落定 | `src/proxy.rs:745` `ctx.site = Some(site)` | 全仓仅此一处赋值(见 [04-features.md](04-features.md) 「域名分配」一节) |
| 命中之后 | `src/router.rs:771-784` `RouteTree::default` | 每个站点自带根 location,`match_location` 不会空手而回;全仓没有 `error_page` / `intercept_errors` → **没有任何一步会回头重选站点** |
| 静态缺文件 | `src/proxy.rs:2729` `Decision::NotFound => respond_error(session, 404, …)` | 404 由**这个站点**发,访问行是 `site=<该站点> location=<该 location>` |

**实测证据(部署机,只读)**:`/var/log/orbweb/rust_ws.log` 里唯一一行是探针请求 ——

```
"GET /assets/nope.js HTTP/2.0" 200 358 … listener=web-tls site=rust-ws location=/ upstream=- backend=-
```

外壳是 `rust-ws` 自己按 `fallback` 发的(`site=rust-ws`,不是 `site=-`,也不是 catchall)。所以「缺文件被丢进兜底站点」这条路径**今天不存在**,不需要"关掉";要改的是 `fallback` 本身。

顺带核实的一件事:静态 location 上配 `cache: true` 时,外壳**不进响应缓存** —— 本机实跑(`target/debug/orbweb`,静态站点 + `cache: true` + `fallback`),连打两次缺的 `/assets/app.js` 都是 `200 text/html` 且**一个 `X-Cache` 头都没有**,store 那条路没走。所以不存在「外壳被缓存住、真文件上线后还吐外壳」的额外风险,改完也不需要清缓存。

## 2. 源头治理:把「只兜 host 缺失」做实

| 编号 | 做什么 | 为什么 |
| --- | --- | --- |
| **S1** | `NameMatch` 现在算完就丢(`src/proxy.rs:741` 是 `let Some((site, _)) = matched`)。把它存进请求上下文,访问行加一个字段(写法见 §6 第 4 项),值 `name` / `catchall` | 「这一发是不是兜底接的」今天只能靠 `site=` 反推(得先知道兜底站点叫什么)。字段落地之后,「兜底有没有介入」在日志里直接可数,§5 的部署观察也靠它 |
| **S2** | `check` 阶段 warn:兜底站点(`default_site: true` 或 `server_names: ["*"]`)配了 `fallback` | 兜底站点的职责是「没人认领的名字」,它再配一层 SPA 外壳,等于让任意未知 host 的任意深链都回 200 —— 那是把 host 层的兜底又往下延伸成路径层的兜底,正是这次要收的方向 |
| **S3** | `unknown_host_action` 默认值不动 | 默认 `default_site`,没配兜底站点时边缘直接 `404 no site serves host=…`(`src/proxy.rs:742-745`),已经是最保守的形状 |
| **S4** | 夹具钉住:已配置域名 + 缺文件 → `404` 且访问行 `site=<该站点>`、`hostmatch=name`;未知 host 三档仍由 `clientsim/cases/27-unknown-host-action.sh` 覆盖 | 防的是以后有人加「404 再给一次机会」这类二次兜底 —— 那才是真正会「把请求丢进兜底站点」的写法 |

S1/S2 是行为可见的改动(日志多一个字段、`check` 多一条 warn),要一起进 §6 的决定。

## 3. SPA 缺文件回 404:边界划在哪

### 3.1 判定规则(推荐)

**看请求路径最后一段有没有扩展名。** 定义:去掉查询串后,最后一个 `/` 之后的字节段里存在一个**不在段首**的 `.` → 资源路径;资源路径缺文件 = 该站点直接 `404`,不吃外壳。

| 请求 | 判定 | 缺文件时的答复 |
| --- | --- | --- |
| `/assets/app-9f3c.js`、`/theme.css`、`/favicon.ico` | 资源 | **404**(今天:200 + HTML) |
| `/deep/route`、`/user/42`、`/blog/`、`/` | 路由 | 200 + 外壳(不变) |
| `/v1.2/users` | 路由(点不在最后一段) | 200 + 外壳 |
| `/.well-known/x`、`/.hidden` | 路由(点在段首) | 200 + 外壳 |
| `/sub/`(目录无 index、未开 autoindex) | 路由(最后一段为空) | 200 + 外壳,与 nginx `try_files $uri $uri/ /index.html` 同 |
| `/index.html` 自己缺失 | 资源 | 404(外壳不在就是没部署,不该再拿外壳盖) |

三条刻意的取舍:

- **不看 mime 表**。判定只看「有没有扩展名」,不看这个扩展名在不在 `server.mime_types` 里。否则改一张为了 `Content-Type` 的表会顺带改变路由语义(reload 之后某类深链从 200 变 404),一个键两个作用。
- **不看文件内容**,也不用去猜:判定发生在 `open` 之前,常数时间、零分配。
- **用解码后的字节**判:`/.%65` 之类编码点与 `decide` 现有的解码口径一致(`src/staticfile.rs:357` 起)。

### 3.2 配置形状

`fallback` 的形状不动(字符串或链),新增一个 location 键:

```yaml
- path: /
  root: /srv/app/dist
  index: [index.html]
  fallback: /index.html
  fallback_scope: routes      # 默认 routes = 新行为;写 all = 旧行为(任何 miss 都吃外壳)
```

- **默认 `routes`**,即行为变更:现网两条 `fallback: /index.html` 不改配置就得到「资源缺 = 404、深链 = 外壳」。
- 逃生口是热加载的:出问题给那一条 location 写 `fallback_scope: all`,`POST /reload` 生效,**不需要回滚二进制**。
- 校验:`fallback_scope` 配在没有 `fallback` 的 location → warn(这一格不起作用);取值不是 `routes`/`all` → error 点名(与 `unknown_host_action` 同一族 enum 的报错形状)。

### 3.3 为什么不顺手把 nginx 的 `try_files` 做全

- `=404`:orbweb 的 `fallback` 链**天然以 404 收尾**(一个都不在就是 404),写它是 no-op。
- `$uri/`(把请求路径当目录再试一次)是另一件事,和「资源该不该吃外壳」无关,不该混进这一格。
- 结论:`docs/04-features.md` 的 nginx 对照表里那一行改成说明「链以 404 收尾,`=404` 无需写;缺的是 `$uri/`」,别让读者以为少了一个开关。

## 4. 改动面(逐项,给实现那一轮)

| 文件 | 改什么 |
| --- | --- |
| `src/config.rs` | `LocationConfig` 加 `fallback_scope`(serde default + enum,同 `unknown_host_action` 的写法);校验两条(warn 无 `fallback` 的、error 非法值);`structural_parts` 不涉及(热加载键) |
| `src/router.rs:670` | `StaticSite` 构造带上新字段 |
| `src/staticfile.rs` | `StaticSite` 加一个布尔;`decide()` 在进 `fallback_decision`(`:412`、`:428`)之前先判资源路径;`resolve_cache` 不用动(miss 与 fallback 本来就不缓存) |
| `src/proxy.rs` | S1:`Ctx` 存 `NameMatch`;访问行组装(`:1745` 附近)加字段 |
| 单测(会翻脸) | `src/staticfile.rs:1716` 那条循环里含 `/assets/missing.css`,新默认下要拆成两条(资源 → `NotFound`,深链 → 外壳);`fallback_chain_*`、`fallback_never_shadows_*`、`switching_root_*` 用的都是无扩展名路径,不受影响 |
| 夹具(会翻脸) | `tmp/m2_check.sh:988` 「a missing file falls back too(nginx try_files 的同一条代价)」——`/theme.css` 要改成断言 404;`:983-1008` 其余各条(`/deep/route`、`/chain/deep`、`/nochain/deep`、`/%2e%2e%2fetc/passwd`、`/sub`、etag 相等、POST 405)都在无扩展名路径上,不变 |
| 夹具(新增) | `tmp/m2_check.sh`:缺 `.js` → 404、缺 `.js` 在 `fallback_scope: all` 的站点 → 200 外壳、`/user/ye.min` 这类带点深链 → 404(把代价写死在测试里);`clientsim`:S4 那条访问行断言 |
| 文档 | `docs/03`(`fallback` 行改口径 + 新键行 + 报错表两行)、`docs/04`(§SPA 回退整段、:298 那条「给资源单独一条 location」改成「默认就不会吃」、§域名分配加一句、访问行字段表加一行、:870 的 `try_files` 行)、`docs/17` 配置指南、`conf/full-example.yaml:229`、`conf/conf.d/example.yaml:150-156` 的注释(那条「资源单独一条 location」的建议降级为可选) |
| WORKLOG | 新节:判定规则、翻脸的断言、现网观察口径 |

## 5. 兼容性与上线顺序

- **唯一的行为变更**:带扩展名的 miss 从 `200 + 外壳` 变成 `404`。状态码、`ETag`、gzip、访问日志的 `status` 都跟着变正 —— 今天浏览器拿到 200 的 HTML 去当脚本解析,控制台只有 `Unexpected token '<'`,排障要一个个猜。
- **带点的客户端路由**会从 200 变 404(`/user/ye.min`、`/v1/files.txt` 这类)。风险**无法从现有日志量化**:部署机上 `manju.log` 38 行、`rust_ws.log` 1 行(还是探针),没有样本量。
- 建议顺序:
  1. 本机 + 测试机复跑(`tmp/m2_check.sh`、`clientsim/harness.sh`);
  2. 部署机先给两条 location 显式写 `fallback_scope: all` 再升级二进制 → 行为与今天**完全一致**;
  3. 逐站去掉 `all` 并 reload,观察访问行:新增的 `404` 里有没有本该是深链的路径(有 → 那一条写回 `all`,或把资源目录拆成单独 location)。

## 6. 要你定的五项

1. **判定规则**:扩展名(推荐)/ 显式前缀列表(`fallback_except: [/assets/]`)/ 看 mime 表。
2. **默认值**:新行为 `routes`(推荐,现网零配置即修好)/ 旧行为 `all`(等于现网不改动,只在文档里劝)。
3. **键名与形状**:`fallback_scope: routes|all`(推荐)/ 把 `fallback` 做成映射(`{to: /index.html, scope: routes}`)。
4. **访问行加不加字段**(S1):加了才可数,但这是**日志格式变更** —— 外部采集与现有 grep 习惯要跟着改。
5. **S2 要不要做**:兜底站点配 `fallback` 时 `check` 出 warn。
