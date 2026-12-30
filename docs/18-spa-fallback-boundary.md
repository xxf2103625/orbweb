# SPA 缺文件的边界,与 catchall 的介入入口

**2026-12-31 已实现**(`fallback_scope` + 访问行 `hostmatch=`)。这一篇留下的是「为什么这样划」与「当时的核实过程」,用法在 [03-config-reference.md](03-config-reference.md) 与 [04-features.md](04-features.md)。

两件一起定的事:

1. **catchall 只兜「域名/host 没配上」** —— 代码里它本来就只有一个介入入口;这一轮把它从文档里的一句话变成**上下文里的类型 + 访问行里看得见的字段**,并加断言,免得以后长出第二个入口。
2. **SPA 缺文件回 404** —— 把缺文件变成 200 的是**同一个站点内**的 `fallback`(`try_files` 那一格),改的是它的边界判定,新增 `fallback_scope`。

## 1. catchall 的介入入口只有一个,而且就是 host 缺失

| 环节 | 位置 | 事实 |
| --- | --- | --- |
| 选站点 | `src/router.rs:358` `SiteTable::find_match` | 顺序 exact → wildcard → regex → 名字写成 `*` → `default_site`。前三类返回 `NameMatch::Named`;**只有后两条**返回 `NameMatch::Default` |
| 兜底判定 | `src/proxy.rs:705-747` | `catchall` 布尔**只**由 `NameMatch` 算出;`server.unknown_host_action` 三档全部作用在这一步 |
| 归属落定 | `src/proxy.rs:753` `ctx.site = Some(site)` | 全仓仅此一处赋值;`ctx.name_match` 就在它下面一行 |
| 命中之后 | `src/router.rs:771` `RouteTree::default` | 每个站点自带根 location,`match_location` 不会空手而回;全仓没有 `error_page` / `intercept_errors` → **没有任何一步会回头重选站点** |
| 静态缺文件 | `src/proxy.rs:2735` `Decision::NotFound => respond_error(session, 404, …)` | 404 由**这个站点**发,访问行是 `site=<该站点> hostmatch=name location=<该 location>` |

**实测证据(部署机,只读)**:`rust_ws` 的访问日志里那一行探针请求 ——

```
"GET /assets/nope.js HTTP/2.0" 200 358 … listener=web-tls site=rust-ws location=/ upstream=- backend=-
```

外壳是 `rust-ws` 自己按 `fallback` 发的(`site=rust-ws`,不是 `site=-`,也不是兜底)。所以「缺文件被丢进兜底站点」这条路径**改之前就不存在**;要改的是 `fallback` 本身,而不是去关一个不存在的入口。

顺带核实:静态 location 上配 `cache: true` 时,外壳**不进响应缓存** —— 本机实跑(静态站点 + `cache: true` + `fallback`),连打两次缺的 `/assets/app.js` 都是 `200 text/html` 且**一个 `X-Cache` 头都没有**,store 那条路没走。所以不存在「外壳被缓存住、真文件上线还吐外壳」的额外风险,改完也不需要清缓存。

## 2. 这一轮把不变量做实了什么

| 编号 | 做什么 | 结果 |
| --- | --- | --- |
| **S1** | `NameMatch` 以前算完就丢,现在存进 `Ctx`,访问行加 `hostmatch=name|catchall|-`(text 与 JSON 各一份,JSON 从 23 键变 24 键) | **已做**。「这一发是不是兜底接的」从此在日志里直接可数 |
| **S2** | 兜底站点(`default_site: true` 或 `server_names: ["*"]`)自己配了 `fallback` 时 `check` 出 warn | **不做**(2026-12-31 用户定:那是运维自己的选择) |
| **S3** | `unknown_host_action` 默认值 | 不动。默认 `default_site`,没配兜底站点时边缘 `404 no site serves host=…`,已经是最保守的形状 |
| **S4** | 夹具钉住:已配置域名 + 缺文件 → `404` 且访问行 `site=<该站点> hostmatch=name`;未知 host 三档 → `clientsim/cases/27` 加 `hostmatch` 断言 | **已做**(`tmp/m2_check.sh` 两条 + case 27 三条) |

`hostmatch=-` 说的是「根本没有站点答这一发」:站点之前就被答掉(头块字节、头字段个数、ACME challenge),或 `unknown_host_action: reject` 在边缘拒了。

## 3. `fallback_scope` 的边界划在哪

**看请求路径最后一段有没有扩展名。** 定义:最后一个 `/` 之后的字节段里存在一个**不在段首**的 `.` → 资源路径;资源路径缺文件 = 该站点直接 `404`,不吃外壳。

| 请求 | 判定 | 缺文件时的答复 |
| --- | --- | --- |
| `/assets/app-9f3c.js`、`/theme.css`、`/favicon.ico` | 资源 | **404**(改之前:200 + HTML) |
| `/deep/route`、`/user/42`、`/blog/`、`/` | 路由 | 200 + 外壳(不变) |
| `/v1.2/users` | 路由(点不在最后一段) | 200 + 外壳 |
| `/.well-known/x`、`/.hidden` | 路由(点在段首) | 200 + 外壳 |
| `/sub/`(目录无 `index`、未开 `autoindex`) | 路由(最后一段为空) | 200 + 外壳,与 nginx `try_files $uri $uri/ /index.html` 同 |
| `/index.html` 自己缺失 | 资源 | 404(外壳不在就是没部署,不该再拿外壳盖) |

三条刻意的取舍:

- **不看 mime 表**。只看「有没有扩展名」,不看这个扩展名在不在 `server.mime_types` 里 —— 否则改一张为了 `Content-Type` 的表会顺带改变路由语义(reload 之后某类深链从 200 变 404),一个键两个作用。
- **不看文件内容**,判定发生在 `open` 之前:常数时间、零分配。
- **用解码后的字节**判,与 `decide` 现有的解码口径一致(`%2e` 解码之后才算数)。

配置形状与校验:

```yaml
- path: /
  root: /srv/app/dist
  index: [index.html]
  fallback: /index.html
  fallback_scope: routes      # 不写就是 routes;all = 旧行为
```

- 取值拼错当场 error:`sites[0].locations[0].fallback_scope: unknown variant \`asset\`, expected \`routes\` or \`all\``。
- 配了 `fallback_scope` 而这一格没有 `fallback` → warn `has nothing to scope`。
- 热加载键(跟着站点表换),不用重启。

**为什么不做成 nginx 的完整 `try_files`**:`=404` 在这边是 no-op(链天然以 404 收尾),`$uri/`(把请求路径当目录再试)是另一件事,不该混进这一格。`docs/04` 的 nginx 对照表已按这个口径改写。

## 4. 实现落点

| 文件 | 内容 |
| --- | --- |
| `src/config.rs` | `FallbackScope` enum(`routes`/`all`,默认 `routes`)+ `LocationConfig::fallback_scope`(`Option`,所以能分辨「没写」与「写了 routes」)+ `routes_only()` + warn 校验 + 单测 `the_fallback_scope_reads_two_ways_and_rejects_the_rest` |
| `src/router.rs:682` | `build_static` 把 `fallback_scope.unwrap_or_default().routes_only()` 交给 `StaticSite` |
| `src/staticfile.rs` | `StaticSite::fallback_routes_only`;`looks_like_asset()`(只看形状);`fallback_decision(.., asset)` 在 `asset && routes_only` 时直接 `NotFound`;单测 `only_a_dot_inside_the_last_segment_makes_a_path_look_like_a_file` |
| `src/proxy.rs` | `Ctx::name_match` + 访问行 `hostmatch` |
| `src/logging.rs` | `AccessFields::hostmatch`、text 与 JSON 两份、字段顺序表 |
| 夹具 | `tmp/m2.yaml`(spa 站点加一条 `/legacy/` 用 `all`)、`tmp/m2_check.sh`(资源 404、带点深链 404、段首点/非末段点吃外壳、`all` 吃外壳、`check` 那条 warn、`hostmatch` 两条)、`clientsim/cases/27`(三档的 `hostmatch`) |

## 5. 兼容性与上线顺序

- **唯一的行为变更**:带扩展名的 miss 从 `200 + 外壳` 变成 `404`。浏览器控制台从 `Unexpected token '<'` 变成一条指名道姓的 404;搜索引擎不再把缺页当 200 收。
- **带点的客户端路由**(`/user/ye.min`)会从 200 变 404。风险**无法从现有日志量化**:部署机上这两个 SPA 站点的访问日志只有 38 行与 1 行(且那条是探针),没有样本量。
- 上线顺序(**2026-12-31 已在部署机走完,过程与数字见 WORKLOG 6.144**):
  1. 给两条 location 写 `fallback_scope: all`,与升级**同时**生效 → 行为与今天**完全一致**。
     原写的「先写 `all` 再升级二进制」做不到:旧二进制对未知键是 `deny_unknown_fields`,带着 `all` 去 `check`/`reload`/`restart` 会被整份配置拒掉,所以 `all` 只能与新二进制同批落地。窗口无害的条件是 `server.watch_config` 关着(默认 `None`,现网没写)—— 否则旧进程会因盘上多了这个键去 reload 并失败。
  2. 逐站去掉 `all` 并 reload,看访问行新增的 `404` 里有没有本该是深链的路径(有 → 那一条写回 `all`);
  3. 回滚不需要动二进制:`fallback_scope: all` 热加载即回旧行为。

## 6. 决定记录(2026-12-31 用户答复)

| 项 | 决定 |
| --- | --- |
| 判定规则 | 扩展名(不是前缀列表,也不是看 mime 表) |
| 默认值 | 新行为 `routes`(现网两条不改配置即修好) |
| 键名与形状 | `fallback_scope: routes\|all`,`fallback` 形状不动 |
| 访问行加字段 | 加(`hostmatch=`),接受这是日志格式变更 |
| 兜底站点配 `fallback` 要不要 warn | 不 warn |

## 7. 验证

| 检查 | 结果 |
| --- | --- |
| `cargo fmt -- --check` | 干净 |
| `cargo clippy --offline --locked --all-targets --all-features -- -D warnings` | 0 warning |
| `cargo test --offline --locked` | **440 passed / 0 failed**(改前 438,新增两条) |
| `tmp/m2_check.sh` | **335 passed / 1 failed** —— 唯一那条是既有的「多区间也是,而且每一段都在」(与本轮无关,已记 TODO) |
| `clientsim/harness.sh` | 见 WORKLOG 6.143 |
| Linux 容器 release 复跑 | `cargo test --locked --release --bin orbweb -- --test-threads=1` **444 passed / 0 failed**;`BIN=/target-linux/release/orbweb clientsim/harness.sh` **151 passed / 0 failed**(2026-12-31) |
| 部署机:带 `all` 换件 | 缺资源仍 `200 text/html`(两站各测 `/`、深链、缺的 `.js`)—— 与今天一致 |
| 部署机:逐站去掉 `all`(热加载) | 真资源 `200`(`text/css` / `text/javascript`)、`/` 与深链 `200`、缺资源 **`404`** 空正文;`MainPID` 全程未变 |
| 部署机:404 观察窗 | 两站切换后**真实流量的 404 = 0 条**(共 25 发,404 只有探针那两条);全量 404 top 仍是扫描器路径(`/.env*`、`/.git/config`、`/login.asp`、`/owa/auth/logon.aspx`),浏览器 UA 的 404 只有另一站点切换前就有的 `/favicon.ico` —— **没有像被新默认打断的深链**。窗口只有约 10 分钟、两站流量薄,这条要继续看 |
| 部署机:公网探针 | 换件前后共 230 次/条 ×5 条,只有 `pui` 采到 **1 次 502**(管理口不是 socket activation,重启那一下 `orbweb-ui` 的反代没人接),其余全中 |
