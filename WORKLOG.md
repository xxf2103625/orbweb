# orbweb — 工作记录

从 [TODO.md](TODO.md) 的第 6 节原样搬出来:每一轮改了什么行为、为什么、怎么复验、断言多少条、基准数字是多少。这里全是**已经做完并验过**的记录,`TODO.md` 只留进度勾选、待决策表与里程碑表。

节号沿用 TODO.md 的 6.x —— 设计文档里「见 6.x」的引用指的就是这里。新一轮记录追加到本文件末尾,节号接着往下编;写法照 `TODO.md` 修复表那三列:发现 / 修法 / 复验。

**2026-12-31 折叠**:6.1–6.119 的详细说明已折成短条目 —— 每节留标题原文加一两句「改了什么 / 复验到多少」,表格、逐步操作与逐条日志删掉;6.120 起(12-29 之后那批)保留完整记录。节号与标题一律没动,所以「见 6.x」仍然指得到;要翻被删的细节去 git 历史(`git log -p -- WORKLOG.md`)。

- [x] `/metrics`(Prometheus 文本,与 Admin API 同端口同鉴权):在飞请求数、每站点请求数与延迟直方图、上游尝试数与耗时、后端健康、缓存命中/字节/预算、限速拒绝、证书到期天数、配置版本与最近一次应用是否成功。没有 `connections_active`:pingora 0.9.1 没有 per-listener 的 accept/close 钩子,在飞请求数由 `Ctx` 的 guard 提供,覆盖每条退出路径。见 [docs/10-metrics.md](docs/10-metrics.md)
- [x] `GET /healthz`(进程存活,不鉴权)、`GET /readyz`(有站点在服务,且被引用的每个 upstream 至少还有一个可用后端,否则 503 并点名)
- [x] 结构化日志(text/JSON,已在第 2 节)+ 运行时调级别:`GET|PUT /log/level`,级别存在原子里、每条日志读它;自建 logger(`src/logger.rs`)保留 `RUST_LOG` 的「级别 + `target=级别`」指令,启动时定过级别则端点回答 409 而不是静默失效
- [x] 优雅停机:停止接受新连接 → 等待存量请求(超 `grace_period` 强制),停机窗口内继续 flush 缓冲日志

### 6.1 M5 可观测性与本轮复审验证(已执行)

单元:`cargo test` 150 项全绿(新增 `logger::tests` 的 `RUST_LOG` 指令解析、`metrics::tests` 的直方图累积与文本渲染、`access::tests` 的 `real_ip_from` 链判定)

### 6.2 Linux 侧验证(已执行)

容器口径:`rust:1-bookworm` 镜像,`linux/arm64`,10 核,Docker Desktop on macOS。仓库只读挂在 `/src`,`CARGO_TARGET_DIR=/target-linux`,跑的时候脚本与 fixture 复制到容器自己的 `/work`(免得以 root 在仓库里留文件)。两条都要 `nginx`、`apache2-utils`、`python3`。

### 6.3 真机部署验证:部署机(顶替 nginx,已执行)

环境:Ubuntu 24.04.4,4 核 / 7.8G,域名在 Cloudflare 后面;原来跑 nginx 1.24.0 + certbot,四个站点(两个纯静态、两个「SPA + 反代」,其中一个带 WebSocket 路径)。

### 6.4 全套回归(2026-12-25 13:56,HEAD eba92b7,已执行)

一次假失败值得记下来:m2 头一轮红了 10 条,根因是本地一条 ssh 隧道占着 `127.0.0.1:18088` —— m2 的 `listen: behind-proxy` 正是这个口,绑不上那台实例就没起来,于是那一段 9 条断言全收到主实例的 404,而先红的是 `run --test preflights and exits`(它要绑同一批口)。

### 6.5 每请求的分配与全局锁(P0,已执行)

架构复审性能那一栏的 P0 一批。口径只有一条:请求路径上「每次都要、而每次算出来都一样」的活儿挪走 —— 挪到配置编译期,或者换成一次原子加。基准与热升级的 Linux 侧读数在 6.7:吞吐读不出变化,分配计数上每请求少 36 次(访问日志开着时)。

### 6.6 结构归一与两处阻塞点挪走(P1,已执行)

**换二进制对拍**(证明这批改的是结构不是行为):在 `ecebba5` 的 worktree 里编出改动前的二进制,拿它跑**新**套件 —— logs 35/0、metrics 55/0、m2 263/0、cache 145/0 全绿;m3 255/5,其中 4 条是 worktree 里 `web/dist` 是空的(`build.rs` 会建一个空目录,`include_dir!` 于是什么都没编进去,`/ui/` 自然 404),剩下 1 条就是上面那条加字段的 `unchanged`(旧版没这个字段,断言读到 `null`)。

### 6.7 这批欠的两项 Linux 侧验证(已执行)

**零停机升级**:`tmp/upgrade_check.sh` **23 项全绿**(HEAD 的 debug 二进制)。

### 6.8 部署到部署机:6.5/6.6 那批上真机 + 真机热升级(已执行)

交接之后的核对:六个域名 http 301 / https 200,**字节数与改前逐格相同**(90 / 90 / 9318 / 29178 / 478 / 358);`mj` 的 `/v1/health/live` 200 且指标里 `orbweb_upstream_attempts_total{upstream="manju-api"}` 跟着加;入口文件仍 `HTTP/2 200` + `content-encoding: gzip` + `etag: W/"…"` + `vary: accept-encoding`;`/ui/` 与它的资源都 200,发的是新 bundle(`web/src` 自 `d68d03c` 之后没动,所以就是 6.3 在真浏览器里走过的那份);公网侧经 Cloudflare 四个域名 200(`server: cloudflare` + `cf-ray` 在);`orbweb reload` → `listener web: configuration 2 applied, 6 site(s)` 两个 listener 都到,退出码 0;新进程的日志里只剩两条已知 warn —— `no certificate for rust-doc.com`(apex 没 A 记录的那句真话)与上面那句 `bind_waiting`。

### 6.9 两处阻塞点(P2,已执行)

**`SIGHUP` 与 watcher 的 apply 上池**:`ReloadService::reload_once` 与 `ConfigWatcher` 轮询命中之后,都改走 `admin::blocking`(那个 helper 从私有改成 `pub(crate)`,一条规则一处实现)。

### 6.10 入口文件的写路径也接上 NoChange(P2,已执行)

答案是**会,而这条代价两处已有的规则早就付过了**:`PUT /sites/{name}/enabled` 的提前返回比的是 `edited == text`(拼完的整份文件对文件本身),`apply_file_edit` 的 `NoChange` 比的也是 `previous == text` —— 两处都只看文件,不看跑着什么。

### 6.11 基准补上「开着日志」与「命中缓存」两格(已执行)

heredoc 咬人两次,记下来:`tmp/bench_linux.sh` 的两个 heredoc 是**不带引号**的(要展开 `$RUN`),而我往里写的注释用了反引号 —— 反引号在 heredoc 里是命令替换,`` `access_log: false` `` 被当命令跑了一遍,注释里那几个词从生成的配置里消失;`$upstream_cache_status` 更狠,`set -u` 撞上 nginx 自己那个未绑定的变量直接把脚本打断,生成的 nginx.conf 缺了 `events` 段,nginx 起不来,`want_same` 报「一边 0 字节」。

### 6.12 ACME 的 429 与 Retry-After:查完不用动

P2 清单里那条「ACME 不处理 `429`/`Retry-After`」查了 `instant-acme` 0.8.6 的源码,结论是**一半本来就处理,另一半轮不到我们**:

### 6.13 路由用的主机名不再复制(已执行)

波及 10 个调用点(`router.rs` 两处、`tls.rs` 三处、`main.rs` 两处、`acme.rs`/`tlsalpn.rs`/`proxy.rs` 各一处):要 `String` 的 `.into_owned()`;喂给 `BTreeMap<String, _>::get/remove` 的必须 `.as_ref()` —— 直接传 `&cow` 会把 `Q` 推成 `Cow<str>`,报 `String: Borrow<Cow<str>>` 不满足(`tlsalpn.rs` 那两处编译器抓的,`grep` 一遍调用点时漏了)。

### 6.14 站点证书一次装完(P2 的 `CertStore` 那条,已执行)

`CertStore` 是握手随时读的表,`insert` 每来一张证就 clone 整张 `BTreeMap` 再 store 一次 —— 对「ACME 完成一单、装一张证」是对的形状。但 `install_site_certs` 拿它逐个名字装 `sites[].tls`:N 个名字就是 N 次全表 clone(O(N²) 次 Arc 增引用)与 N 次换表。

### 6.15 静态 keepalive 那一格差在哪里(查完,代码不动)

`tmp/x_cost.sh`(入库):同一份基准 fixture、同样的 keepalive 负载(`ab -c 50`),但按**整次请求数**取数(4 × 50 000,不是 20 000 的一小段),报每请求 CPU(脚本自己起的那个进程树里所有线程的 utime+stime 差 ÷ 请求数)、占用核数、上下文切换次数。

### 6.16 下游 keepalive:先给连接封顶,顺手记下 nginx 与 pingora 的源码对照

`tmp/bench_linux.sh` 生成的配置之前是 `proxy_pass http://127.0.0.1:PORT`,没有 `upstream {}` 块。

### 6.17 一条空闲连接的读缓冲:64 KiB → 16 KiB(已执行)

6.16 记下「一条下游连接活着就带着 64 KiB 读缓冲」,这一条是能动的:pingora 的 `ListenerConfig::l4_buffer(L4BufferSettings)` 与 `Service::add_listener` 都是公开的(`listeners/mod.rs:274`、`services/listening.rs:140`),orbweb 之前走 `add_tcp`/`add_tls_with_settings`,没经过它。

### 6.18 小热文件的字节缓存:`server.file_cache`(已执行)

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 208(+7:命中交出字节与元信息、窗口过去就是 miss、预算先淘汰过期的、全新鲜时整表重开、比预算大的不收、重写同一条不重复记账、非 UTF-8 文件名也是键)、`tmp/m2_check.sh` 286(+12:另起一个开了缓存的进程,断言第一份字节来自磁盘、窗口之内改写的字节还没进来、`ETag` 说的是发出去那份(答 304)、单区间与多区间都从缓存的字节里切、旁边有 `.gz` 时进表的是 gzip 那一份(两次都发 `Content-Encoding: gzip`,解开都是那个文件,`Vary` 也还在)、1.2 秒之后就是磁盘上那份、比整张表还大的文件照样流式发完)、`tmp/m3_check.sh` 274(+1:`server.file_cache` 是结构变化,`PUT /config` 回 409)。

### 6.19 拆 `cmd_run`:386 行的组合根收成五段(已执行)

`cmd_run` 剩 **72 行**,读下来就是「加载 → 拒绝不能工作的 → 起 pingora → 建共享件 → 每 listener 一个服务 → 后台服务 → `run_forever`」。

### 6.20 静态替身认 `.br` 与 `.zst`(已执行)

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 209(新增替身命名:三种编码各自的名字,`dcb`/`identity` 不给名字)。端到端 `m2 296`(新增 7 项)、`m3 274`、`cache 145` 全绿。

### 6.21 一条连接能活多久:`server.keepalive_time`(已执行)

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 209。

### 6.22 配置 watcher 被文件系统叫醒(已执行)

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 212(macOS)/ 213(容器 Linux 容器,含 `a_write_in_a_watched_directory_wakes_the_waiter`:注册之后写一下,`changed()` 在 10 秒内返回)。

### 6.23 三格补完:location 级 `redirect_https`、`fallback` 一条链、purge 整个缓存(已执行)

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 212(新增 `fallback_chain_hands_over_to_the_next_candidate`:两环都在时第一环赢、第一环不在时第二环接住、全不在与「那一环是目录」都还是 404)。

### 6.24 响应缓存的磁盘后端(已执行)

验证:`cargo fmt --check` 干净、`clippy --all-targets -- -D warnings` 0 lint、`cargo test` 224(新增 12 项磁盘单测:往返、重启读回、变体互不覆盖、超限不留文件、淘汰删文件、回源校验改写帧且新 freshness 读得到、`seek` 落在 body 上、截断文件被丢、文件被手删变 miss、pingora 那条 `purge` 也删文件、帧自述、键到路径的映射)。

### 6.25 部署到部署机:攒着的 25 个提交上真机 + 开 `server.file_cache`(已执行)

12:52-13:00,`8088d10`(线上是 `adb1f6f`,中间 25 个提交:`file_cache`、`cache.dir` 磁盘后端、`keepalive_time`、inotify watcher、`.br`/`.zst` 替身、`fallback` 链、location 级 `redirect_https`、purge 整缓存、B1-B4 那批每请求开销、flake 那三条)。

### 6.26 后台权限收成「只有一个账号 orbweb + 一个密码」(已执行)

`src/account.rs` 的取舍:24 字符、32 字母表(去掉 `0`/`o`/`1`/`l`/`i` 这些抄错的形状,念出来能敲对),120 bit,`openssl::rand::rand_bytes` 取低 5 位(32 整除 256,无偏,不需要拒绝循环);文件是 `<入口配置所在目录>/admin-account.txt`,两行纯文本(第一行账号名、第二行密码,`cat` 就能看;第一行是格式合法的别的名字就等于改账号名),先写 `.admin-account.txt.<pid>.tmp`(`create_new` + mode 直接开在 `open` 上)再 `sync_all` + rename + 目录补一次(照 `src/reload.rs` 的 `write_atomic` 与 `src/acme.rs:1062`)。

### 6.27 配置历史换成一份「上一次能用的配置」,页面上不再有版本号(已执行)

**删掉的**:`Applier::history`(`Mutex<VecDeque<(u64, String)>>`,内存里最近 8 版,重启就只剩启动那一版)、`historic_text`、`GET /config/history`、`POST /config/rollback`、页面上的「配置历史」卡与回滚按钮、顶栏的 `v{version}` 标签、编辑页/配置页标题上的 `vN`、所有成功提示里的「配置版本 vN」。

### 6.28 「新建站点」能选静态目录、路径前缀、勾 HTTPS(已执行)

**后端只补了一个事实**:`/status.listeners[]` 多一个 `tls`。HTTPS 不能靠监听口的名字猜(`-tls`、`443` 都是写配置的人的口味),而页面上「同时挂 HTTPS」必须知道哪个口真的是 TLS 口。`ReloadableTable` 多带一个 `tls: bool`,`Applier::sites()` 换成 `listeners()`(返回 `(id, 站点数, tls)`;旧名字只有一个调用点,留着两个名字会撒谎)。

### 6.29 后端页能新建 upstream(写入要跨过结构性那一关)(已执行)

**后端**:`Applier::apply_or_stage(text, actor)` —— `apply_locked` 多一个 `stage` 参数,结构指纹不一致时不再 `Err(Structural)`,而是走 `staged_write`:原子写文件、把 watcher 的基准挪到新内容、版本 +1、审计一行,回 `Applied::staged`(就是 `changed_parts` 那些名字)。

### 6.30 站点要能删除和复制(已执行)

**后端**只有一个端点:`DELETE /sites/{name}`,挂在既有的 `/sites/{name}` 路由上。它做的事是 `edit::site_span` 定位 + `edit::splice(text, span, "")` + 既有的 `write_file` —— 归属判定(入口文件还是 fragment)、`If-Match`、先验后写、被拒时把原文放回、审计,全是现成的,没有新路径。

### 6.31 校验错误要在编辑器里定位(已执行)

**前端**三处:`locateError.ts`(`locateError(正文, 句子) → {line, column?, via} | null`,优先级 `at line` → 值/键 → 序号 → 条目开头 → 不指)、`YamlEditor` 多一个 `reveal(line)`(选中那一行、滚到中间、行号标红;标红连着「标它时那一行的内容」,正文一改就失效)、`ErrorList` 多 `text` + `onLocate`(解析得出来的那条前面挂「第 N 行」,悬停说依据)。

### 6.32 窄屏的壳、写之前的一句确认、写完的下一步、以及「为什么改」(已执行)

**④ #7 备注。** 头 `X-Orbweb-Note`,值是 `encodeURIComponent(文本)` —— 与既有 `X-Orbweb-Stage` 同形。**不走 body**:`PUT /config` 的 body 是 YAML 原文,塞不进一个字段。清洗(`note_text`):percent-decode → `\r`/`\n` 换成空格 → trim → 空即 `None` → 按**字符**截 200。

### 6.33 监听口页:名字里带端口,以及「写了没生效」这件事得看得见(已执行)

**先量:监听口为什么不能热创建。** `listen[]` 是结构性项 —— `structural_parts()` 逐条给 `listen \`id\`` 打指纹 `(addr, tls, connection_read_buffer)`,加、删、改地址、开关 TLS 全算结构性,`Reject::Structural` 在 `admin.rs` 映射成 409。

### 6.34 站点行两个入口:「编辑」开弹窗,「配置」进整屏(已执行)

**改了什么。** `web/src/components/SiteEditorCore.tsx`(新)把 `pages/SiteEditor.tsx` 的编辑内核整段搬出来:取原文、草稿、`POST /check/site`、diff 预览、`PUT /sites/{name}` + `If-Match`、412 的两条出路、`X-Orbweb-Note` 备注、错误定位。

### 6.35 手机上站点页不许横向撑开(已执行)

手指划表格:`touchStart(300,560)` → 往左 6 次 `touchMove` → `touchEnd`,`scrollLeft` 从 0 到 225(划多少走多少,不是翻页);划到底 `启用` 开关与 编辑/配置/复制/删除 都进可视区(`left/right` 都在 0..390 内),点「编辑」弹窗照开,`left 12 / right 12` 居中。

### 6.36 表格的窄屏口径推到全部页面(已执行)

**改了什么。** 剩下那六个 `<Table>` 各加 `scroll={{ x: "max-content" }}`:`pages/Certs.tsx` 三张(已签发 / `planned` / `pending`)、`pages/Listeners.tsx`、`pages/Overview.tsx`(后端健康那张)、`pages/Upstreams.tsx` 两张(upstream 汇总 / 展开的后端)。

### 6.37 「编辑」改成表单弹窗,整屏那一屏删掉(已执行)

验证:`cd web && pnpm exec tsc -b` 0、`pnpm lint` 干净、`pnpm test` **205/0**(基线 187 + 新增 18)、`pnpm build` + `cargo build` 通过;上表全部浏览器实走,`tmp/ui-preview.yaml` 测完 `git checkout` 还原。Rust 侧本轮没动。见 docs/09 的页面范围表(站点表单 / 站点配置两行)与验收。

### 6.38 日志页那一档不叫「错误日志」(已执行)

实测(浏览器实走):分段器三段文案是 `访问日志 / 系统日志 / 两者`;点「系统日志」之后流里照旧出行(样本是 `[… INFO orbweb::pool] upstream \`echo\`: 1 backend(s)…`、`[… WARN pingora_load_balancing] Backend … becomes unhealthy`),站点筛选那一格按口径禁用;底下一句是 `orbweb 在内存里为每种日志留最近 500 行(此刻:访问 0 行、系统 22 行)。

### 6.39 访问日志那一行的时间挪到最前面(已执行)

**为什么这么改、代价在哪。**这是这一行唯一偏离 nginx `combined` 的地方,所以代价写清楚:拿 combined 解析器读它的脚本要跟着改(字段位置全变)。换来的是两件事:JSON 格式的第一个键本来就是 `time`,两种格式从此同一个口径;而日志文件是按时间读、`tail`、`sort` 的,时间打头之后 `cut -d' ' -f1-2` 与裸 `sort` 不用先算字段位置。

### 6.40 管理口默认改成公网 `0.0.0.0:18080`,并给公网口加一条「必须写 password」(已执行)

验证:`cargo test` **239/0**、`cargo clippy --all-targets -- -D warnings` 0、`tmp/m3_check.sh` **362 passed / 0 failed**(含新增三项:公网口不写密码 → error、写了 → 0、回环口不写 → 0)。

### 6.41 访问日志的时间改成 `2026-12-26 22:24:07 +0800`(已执行)

验证:`cargo test` **239/0**(含那条按 `TIME_STAMP` 反解时间戳的断言)、`cargo clippy --all-targets -- -D warnings` 0、`bash tmp/logs_check.sh` **37/0**(上面那行就是它落盘的第一行,`head -1 tmp/logs-access.log` 取的)、`cd web && pnpm test` **205/0**(`useLogStream.test.ts` 的两处样例文本换成新形状);管理页不解析这一行,原样渲染。

### 6.42 部署到部署机:日志的新形状 + 管理口默认上真机(已执行)

**22:47 补:安全组放开 18080,从公网验过。

### 6.43 管理口的根路径 307 到 `/ui/`(已执行)

为什么不干脆把页面挂在 `/` —— 三处硬编码在 `/ui` 上:`web/vite.config.ts:30` 的 `base: "/ui/"`(所以产物 `web/dist/index.html` 里引的就是 `/ui/assets/…`)、`web/src/router/index.tsx:59` 的 `basename: "/ui"`、以及同一个 admin 路由器的根上挂着 **25 条** API 路由(`/status`、`/sites`、`/logs`、`/login`、`/healthz`…)。

### 6.44 删掉 `admin-account.txt`,账号名进配置(已执行)

验证:`tmp/m3_check.sh` **347 passed / 0 failed** —— 那段整个重写成 18 项:`check` 之后目录里只有 `orbweb.yaml`、控制台整词打印生成的口令、启动行说「not written down」、目录里不出现凭据文件、打印的那个能进而猜的 401、**重启后新口令进得来而旧口令 401**(持久化没了的直接后果)、`PUT /account` → 404、`account: deploy-bot` 时启动行/`/whoami`/`POST /login`/登录日志全跟着叫那个名、带空格与空串 → error、`ops.admin` 接受。

### 6.45 `101` 不再进 `slow`,那一行也只剩一个时间戳(已执行)

验证:`tmp/logs_check.sh` **39 passed / 0 failed**(新增两条:`slow` 行的前缀是 `[WARN slow] [20…`、整行只有一个时间戳);`tmp/ws_check.sh` **45 passed / 0 failed**(`tmp/ws.yaml` 的 `access_log` 加 `slow: 300ms`,让夹具里每条隧道都超过它,断言没有任何 101 进 `slow`;正向那一半「普通慢请求照样告警」本来就在那条 `GET /slow` 上);`cargo test` **237/0**(新增 `the_slow_prefix_leaves_the_time_to_the_line_it_repeats`)、clippy 0、`tmp/m3_check.sh` 同轮 **347/0**。

### 6.46 配置页的保存带上 `X-Orbweb-Stage`,那个 409 没了(已执行)

验证(浏览器里三条路各走一遍):加一行注释 → 「已写回并应用:站点 6 → 6」;加一个后端 → 「已写回 tmp/ui-preview.yaml,但这些热加载接不动,要 `orbweb run --upgrade`:upstream `probe-ui` (added)」,并且文件里真多了一项(不带这个头就是 409,一个字都不会写进去)、`GET /sites` 的 `pending_upstreams` 报出 `probe-ui`;再把它删掉 → 「已写回并应用:站点 6 → 6」(删掉之后与已应用那份已无结构差,所以是应用)。

### 6.47 `/status` 报出协议,监听口页与后端页各加一列并且都能改(已执行)

部署:00:27-00:28 上部署机,产物 sha256 前缀 `6a9cd4f623e01076`(构建 4m06s),备份 `orbweb.prev-20261227-0027`。这一版把 6.46 的配置页修复一起带上去(线上页面 bundle 与本机 `dist` 同为 `orbweb-B63xrWKi.js`)。

### 6.48 流量攻击面核查:实测四类攻击 + 对照 nginx 历史漏洞(已执行)

**三条前提被原文纠正**(子代理逐条读了 nginx.org 的 CHANGES 与 CVE 原文):nginx 的 HTTP/2 是**自研实现**,不是 nghttp2;**CVE-2019-2063 是 Android libxaac 的洞**,与 nginx 无关;**CVE-2020-12440 已被 MITRE REJECT**。

### 6.49 `max_body_size` 也管 chunked,顺带把自找的 413 请出错误日志(已执行)

部署:01:41-01:46 上部署机,产物 sha256 前缀 `497ee66ea42a6400`(部署机上 `cargo build --release --locked` 3m59s),备份 `/usr/local/bin/orbweb.prev-20261227-0145`。新二进制先对线上配置跑 `check`(8 站点 / 3 后端组 / 2 监听口,valid)再换。

### 6.50 查清 6.49 那条「SNI 不落监听口默认证」(已查清:不是 bug,是设计如此)

**结论:规则一直是「有 SNI 就必须由覆盖这个名字的证应答」,与仓库里有没有别的证无关;文档、启动告警、两处断言早就都在。**

### 6.51 攒了 34 个提交的部署上部署机,顺带逮到 h2 上归一化丢 `:authority`(已部署;修复在本地待验)

**部署(2026-12-28 03:35-03:37)**:线上从 `8da3547`(sha `497ee66ea42a6400`,12-27 01:45 上机)换到 `d93ffa9`(sha `01bf182e8590c0c9`),中间 34 个提交、19 条动 `src/`(16 文件 `+2006 −422`)。

### 6.52 对着公开基准核查性能口径:线程预算、CPU 配额、日志默认、握手摘出(已执行)

**结论:三处真坑 + 两处 pingora 0.9 语义没跟上,全改了。其中 `server.threads` 的语义从「每 listener 各一份」改成「所有 listener 的总预算」,是本轮唯一会改变现有部署行为的改动。**

### 6.53 一个口一个线程数:`listen[].threads`(已执行)

**结论:`server.threads` 仍是整个进程的预算,但哪一口拿几个可以点名 —— 显式值先从预算里扣掉,剩下的才摊。**

### 6.54 location 匹配编译成前缀树:每请求两趟扫描换成走一遍路径(已执行)

**结论:「从配置生成高效内存对象」这一步早就做了 —— `SiteTable` 是编译产物,请求路径不解析字符串;缺的是**索引**。现在 `Site::routes` 是一棵字节前缀树,每请求走一遍路径就把四档判完,代价与 location 条数无关;顺带把「永远走不到的 location」做成 `check` 告警。**

### 6.54 每口的线程数要看得见也改得动:监听口页的「线程」列与「改线程」(已执行)

**结论:数字的来源先定死再画界面 —— 页面一律读 `GET /status` 的 `threads`,不自己解析 YAML 重算;摊法只有 `Config::worker_shares` 一份,页面重算就等于在后端改动那天开始说谎。**

### 6.55 基准夹具的线程口径跟着 6.52 改了,不修就会读出一场假的回归(已修已复跑)

**结论:6.52 把 `server.threads` 从「每 listener 各一份」改成「所有 listener 的总数」之后,`tmp/bench_linux.sh` 的主夹具从 6 个 worker 掉到 3 个(三口 1/1/1),而 nginx 仍是 2 worker —— 静态 keepalive 那一格会读成 50 097(−47%),那是夹具不是代码。修法是主夹具要 6 个(每口 2 个),与 nginx 分给每个口的 2 个 worker 对齐。**

### 6.56 超配额被 CFS 限流这一形状,终于在自己机器上量过了(已量)

**结论:同一容器(`--cpus 2`)、同一二进制、同一份夹具,只把 `threads` 从 2 改成 8:静态带日志 keepalive 68 124 → 53 306 RPS(**−21.8%**),新建连接 33 077 → 22 365(**−32.4%**),hey P99 58.7 → 76.9 ms;容器侧 `nr_throttled` 从 0 涨到 +164 次、`throttled_usec` +64.6 s。

### 6.57 带 `:authority` 修复的二进制部署上部署机,顺带把探针的期望码改对(已部署,零掉流)

**结论:线上从 `d93ffa9`(sha `01bf182e8590c0c9`,pid 3245947)换到 `9255a52`(sha `069c3644548d805e`,pid 3269640),6.51 挂着的「线上跑的是会丢 authority 的那一版」清了;交接全程公网探针 0 个 `000`/5xx。**

### 6.58 「交接为什么要等这么久」:40 秒里有 20 秒是两次无条件睡眠(已查清)

**结论:6.57 里我写「接棒的进程在排空 WebSocket/keepalive 长连接,所以要等一分多钟」是错的。逐行对旧进程(3245947)的 journald 与接棒进程(3269500)的自有日志:从收到 `SIGQUIT` 到进程消失是 40 秒,其中 20 秒是 pingora 的两次无条件 `sleep`,与有没有存量请求无关 —— 那 15 秒里根本没有东西在排空。**

### 6.59 不停机更新的审查与优化方案(已审查,未改代码)

**结论:大方向是对的(6.57 实测交接全程零掉流),但账要算清 —— 40 秒尾巴里 20 秒是 pingora 的两次硬睡,而我们把重活放在了「拿到监听 fd 之后」,于是整个交接的安全余量就是 `CLOSE_TIMEOUT` 那 5 秒。三处缺陷已挂号(`docs/11` 三行、`TODO.md` 待决策一行),下面六条优化按性价比排序。**

### 6.60 不停机更新:坏法先拒、好法能量(已实施)

**结论:交接的三种坏法现在都在发信号之前被挡住,好法那条路把耗时做成了 `/status` 的一条 curl。`tmp/upgrade_check.sh` 从 23 项加到 55 项,容器里全绿;`cargo test --bin orbweb` 275 过(clippy `-D warnings`、`fmt --check` 干净)。**

### 6.61 静态响应的类型改成一张拿在手里能改的表(已实施)

**结论:扩展名 → `Content-Type` 从编译期的 `mime_guess` 换成随配置加载的一张 nginx `mime.types` 文件表(`server.mime_types`,默认 `/etc/orbweb/mime.types`;那个文件不在就用编进二进制的同一份)。

### 6.62 默认类型与 nginx 对齐:未知扩展名发 `text/plain`(已改)

**结论:表里没有的扩展名(以及没有扩展名的文件)从此发 `text/plain`,`src/mime.rs:29` 的 `DEFAULT_TYPE` 就是 nginx `default_type` 的默认值 —— 同一份静态目录在两边发出来的响应头一样,迁过来的人不必再逐条对。原来那个 `application/octet-stream` 是我自己选的口径,按「与 nginx 一致」改掉。**

### 6.63 带扩展名表的二进制部署上部署机,表在部署机上读到了(已部署,零掉流)

**结论:线上从 `9255a52`(sha `069c3644548d805e`,pid 3269640)换到 `918e543`(sha `ae3c3c1c634051c9`,pid 3278774),`/etc/orbweb/mime.types` 装上去并被读到 —— 启动日志 `mime types /etc/orbweb/mime.types (127 extension(s))`,6.61 挂着的「部署机上没量过」清了。

### 6.64 线上按口分线程:`web` 1 个、`web-tls` 3 个(已部署,零掉流)

**结论:6.57 起就点名而没点的那条终于做了 —— `/etc/orbweb/orbweb.yaml` 里给 `web`(80,只答 301 与 ACME challenge)写 `threads: 1`、给 `web-tls`(443,真正干业务的口)写 `threads: 3`,`server.threads: 4` 不动。

### 6.65 访问日志补回客户端原样的请求目标,`$request_uri` 的口径写清(已执行)

**结论:归一化把 `//`、`%2e`、`..` 折掉之后,原始拼写在服务端一处都不剩 —— 排障时问「客户端到底发了什么」没处问。补一格 `raw_target=`,只在归一化真改过路径时出现;顺带把 `$request_uri` 与 nginx 同名变量的差别写进文档。**

### 6.66 `raw_target` 的二进制部署上部署机,线上日志里读到了(已部署,零掉流)

**结论:线上从 `ae3c3c1c634051c9`(pid 3280919)换到 `ed5a1755a1cf6e7e`(pid 3284527),两次交接四条公网探针 240/240 全中、0 个 `000`、0 个 5xx。线上访问日志里现在能读到 `raw_target=`,80 与 443 两个口都验到,普通请求仍然没有这一格。**

### 6.67 访问/错误日志改成异步写线程,`server.log_flush` 可配,退出排空进 `onexit` 注册表(已执行)

**结论:日志的磁盘接触从请求线程全部挪到一条专用写线程;`Maintenance` 里焊死的每秒 flush 与 15 s drain 循环删掉,退出收尾改由 `onexit::DrainTask` 注册表驱动(SIGTERM/SIGINT/`--upgrade` 旧进程同一条 shutdown 广播,一个挂点覆盖三条路)。设计文档落在 `docs/12-async-log-writer.md`。**

### 6.68 异步写线程的第九轮 nginx 基准:`logged` 格先回退 23% 再修回,根因是睡醒 futex(已执行)

**结论:6.67 的异步写线程在 `logged` keepalive 格上比旧同步写器慢 23%(同日同容器对照:旧 78.8k 对新 60.4k),两处修复后 82.4k——反超旧基线 5.5%,六格全部与上一轮齐平。教训:把「挪出 syscall」当成全部工作不够,跨线程交接本身有唤醒成本,它会摊到每一行上。**

### 6.69 真机 x86 部署测试,第十轮 nginx 基准按口 8 线程(已执行)

**结论:x86 真机(x86_64 真机)上从零跑通:clone → `pnpm build` → `cargo build --locked --release` 1m32s → `check` / `run --test` → 管理口 + 页面 + metrics + reload → `tmp/upgrade_check.sh` 55/55 → `cargo fmt` / `clippy -D warnings` / `cargo test --all-features` 全绿(285 项,Linux 比 macOS 多一项)。

### 6.70 加压到 20 万请求 / 200 并发,并把 h2 拉进基准(已执行)

**结论:同一台 x86 真机、同一个 GitHub `aa13c66` 二进制,`ab -n 200000 -c 200` 与 `h2load -n 200000 -c 200 -t 8` 各三轮中位。加压挪出来一个弱点:反代新建连接从 −7.4% 掉到 −36.8%。h2 是另一处:静态 h2 成了对 nginx 最差的一格(−40.7%),而它相对自己的 h1 掉 22.6%,nginx 只掉 5.3% —— 差在 h2 那一层,不在静态路径。**

### 6.71 部署机源码改成 git 跟踪、二进制换到净化后的 `main`,配置同步后交接上线(已部署)

**结论:部署机的 `/root/orbweb-src` 从「rsync 出来的裸树」变成 git 跟踪的 `main`@`0ff9d62`,线上二进制从 `ed5a1755a1cf6e7e`(6.66 那次)换到 `08b12d724de12999`,配置只加了一条 `server.admin.audit_log`;三轮换进程 + 一次 reload,业务口 80 全程 480/480,443 掉 3 次采样,管理口掉 1 次(已知空窗)。**

### 6.72 管理口收拢到回环,公网改走 `orbweb.backrun.cn`,`/readyz` 挂上关键上游(已部署)

**结论:`server.admin.listen` 从 `0.0.0.0:18080` 收到 `127.0.0.1:18080`,公网摸管理页的路换成 `https://orbweb.backrun.cn`(新站点 `orbweb-ui` 从 443 反代回环的 18080);`ready_upstreams` 挂上三组真后端。两轮交接,443 掉 5 个采样,新域名在证书下来之后全程可用。**

### 6.73 代理错误按来源降级、管理页资源压缩、系统日志加等级筛选(已实现)

**结论:三件事一起做完并端到端验过 —— 代理最终错误里来源是下游的那一路从 `ERROR` 降成 `WARN`(行首改成 `Fail to proxy (client side)`),`/ui/` 的内嵌资源按 `Accept-Encoding` 回 br/gzip 并带 `Vary`,管理页日志页与 `GET /logs`、`/logs/stream` 加上系统日志的等级阈值筛选。

### 6.74 6.73 那三项上线:两轮 fd 交接,业务口零丢失(已部署)

**结论:`8501750` 推到 GitHub 后同步到部署机并重编换进程,两轮交接(3323910 → 手工 3329833 → systemd 3330027),公网探针 300 次采样里 80/443 一次没掉,只有管理页那条 502×1 —— 管理口不在 fd 交接名单里,是已知空窗。三项功能都在真流量上取到了证据。**

### 6.75 监听阶段的握手失败按 nginx 的口径降成 WARN(已实现)

**结论:公开端口上量最大的两类噪音 —— 对端没把 TLS 讲完、选好 h2 又不写 preface —— 在 `vendor/pingora-core` 的调用点从 `error!` 改成 `warn!`;同一段里的 `Accept() failed`、`shutdown_signal error` 仍是 `ERROR`,所以这不是把 target 静音,真故障照打。

### 6.76 日志格式统一:`slow` 的复读行不再用 `[WARN  slow]` 开头(已实现)

**结论:去掉 `logger.rs` 里 `slow` 那个前缀特例,所有 target 都是同一种行首 `[ISO 时间 等级 target]`;「一行只答一次什么时候」改由**复读侧**保证 —— 被复读的访问行自己打头的那个 `[本地时间]` 在复读时去掉(`logging::line_repeat`)。

### 6.77 6.75 与 6.76 一起上线:两处改动都在真流量上取到证据(已部署)

**结论:一轮 drop-in、两轮交接(`3330027` → 手工 `3336104` → systemd `3336292`),探针 5 路各 100 次采样**全中**(连管理页那一路这次也没掉),新镜像 `20f53d9f86f8443d` 跑在 `MainPID` = pid 文件 = 3336292 上,80/443/18080 同一个 pid。**

### 6.78 流式 200 与 101 一样,不进 `access_log.slow` 的再打一份(已实现)

**结论:`text/event-stream` 从慢请求的 WARN 复读里除外 —— 它的 `rt` 是这条流的寿命,不是哪一步慢,与 `101` 是同一个失真。数字:部署机 48 小时里 50 条 `slow` 有 **44 条是管理页自己的日志流**,剩下 6 条才是真慢的传输。

### 6.79 `real_ip_from` 不再写任何提醒:信任面是运维的决定(已实现)

**结论:`real_ip_from` 的两条警告(「broad network」与「trusts `all`」)一起删掉 —— `check` 只判能不能解析,不判谁值得信。运维的要求原话:「加了白名单后不要再写日志,允许任何代理 ip 也不要提醒,都是用户自己设置的由运维自己决定」。

### 6.80 6.78 与 6.79 一起上线:两处都在真流量上取到证据(已部署)

**换法照 6.74:`check` 先过(9 站点 / 4 上游 / 2 监听口 valid)→ 旧镜像备份成 `orbweb.prev-20261229-0637`(旧的是 `20f53d9f86f8443d`)→ `install` 成 `.new` 再 `mv -f` → drop-in 加 `--upgrade` + `daemon-reload` → 手工接棒 → `systemctl start` 二次接管 → 删 drop-in + `daemon-reload`。

### 6.81 日志噪音收口:配置警告每进程一次、客户端侧 `Fail to proxy` 降级、握手失败按源限流(已实现)

**结论:按 48 小时的清点结果清掉三类。

### 6.82 6.81 上线:三类噪音在真流量上各自的证据(已部署)

**换法照 6.74:`check` 先过(9 站点 / 4 上游 / 2 监听口 valid,而且整份配置只报 **1 条**警告)→ 旧镜像备份成 `orbweb.prev-20261229-0700`(旧的是 `2a56b80bae72`)→ `install`/`mv` → drop-in 加 `--upgrade` → 手工接棒 → `systemctl start` → 删 drop-in。

### 6.83 `unexpected eof while reading` 查清:九成来自 CDN 的回源网段,本地按握手阶段复现(已实现)

**结论:这一句不是证书问题,也不是 6.75 猜的「分布式扫描」:来源九成是 CDN 的回源网段(实测),形状是 CDN 把 TCP 建好、握手做一半就丢。为什么丢是推断 —— 部署机上没有抓包工具,今天的日志也读不出对端发没发过 ClientHello,最合理的一条是回源连接池的预热/回收(后面没有请求要用这条连接),要坐实见 TODO 第 6 节。

### 6.84 客户端撤流降到 debug、握手失败分相位,顺带查出日志页在全局 debug 下自己播自己(已部署)

**结论:两条口径一起落地 —— 客户端撤流那一路从 `warn` 降到 `debug`(默认不打),监听阶段的握手失败按「证书回调前/后」分开措辞。换进程之后在部署机上验:默认级别下公网 h2 撤流留不下任何一条 `Fail to proxy`,两个相位在真流量上各落到一侧。验的过程中撞出一个真问题:全局 `debug` 之下管理页的日志流会播它自己的日志,两秒 10.4 MB、journald 抑制 167 631 行,收口在 ring 的入口。**

### 6.85 「要登录好几次」的另一半根因:会话票换进程就失效,openssl 直接掐断重连(已查明,修在 6.86)

**结论:不是认证不稳,也不是 axum 起得晚 —— 是 TLS 1.3 会话票用每个进程自己随机的票密钥加密,换进程之后老票全部解不开,而这个 openssl 不退回全握手,直接判「PSK 扩展不合法」把连接掐了。浏览器要重试到不带票的那一次才连上,于是「第三次才登录上」;请求根本没生成,所以访问日志里干干净净。**

### 6.86 监听口关掉 TLS 1.3 会话票,401 的正文点名两种凭据(已实现,已部署)

**结论:6.85 查到的根因按「不发票」修掉 —— `tls_listener` 里 `set_num_tickets(0)`;顺带把 401 的正文改成同时点名 bearer 头与 session cookie。**

### 6.87 客户端能随便刷的流量不再进系统日志 warn:按事件开窗的日志闸(已实现,已部署)

**结论:全局收口一遍日志过滤 —— 客户端造成的每事件降 `debug`,每类每分钟只放行一条 `warn`;开窗的键是「发生了什么」而不是「谁干的」。顺带把 `PUT /log/level` 的留痕从 error 降 info(用户口径:那是运维动作的记录,不是故障)。**

### 6.88 交接轮:apex 从 `server_names` 去掉、`slow` 阈值那条查清是已修(配置与验证,不改代码)

**结论:两条待办收口。① apex `rust-doc.com` 从站点 `rust-doc` 的 `server_names` 里删掉,那条随启动/reload 走的警告归零;② 「`slow` 阈值把 `/logs/stream` 记成慢请求」查清是已经修掉的(`4e644c7`,12-29 05:32),本轮在真机坐实,并订正一处我先前写错的验收预期。**

### 6.89 C2 落地:grace 从固定睡改成条件等,系统侧收尾另开一个预算

**设计依据的两条事实(查代码查出来的,省掉两件活)**:① 空闲 keepalive 不用 orbweb 主动关 —— `vendor/pingora-proxy/src/lib.rs:1642` 在停机广播时 `set_keepalive(None)`("stop downstream from reusing if this service is shutting down soon"),当前请求答完连接就关,接受循环 `listening.rs:208-227` 收到广播直接 `break`;② h1.1 下行长连接由 `server.downstream_idle_timeout`(60s,同时喂 `h2_idle_timeout`)、`server.keepalive_requests`(1000)、`server.keepalive_time`(3600s,只作用 h1,h2 忽略 `set_keepalive`)三根绳管,上行是 `server.upstream_keepalive_pool_size`。

**验证**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 干净;`cargo test --locked --all-features` **356 通过 0 失败**(基线 354 + 两条 `DrainSlot`:release-once 不把计数减成负、一条流归还不得别人的格);`tmp/shutdown_check.sh` 10 条全过;`tmp/logs_check.sh` **105/105**;`tmp/metrics_check.sh` **59/59**。

### 6.90 部署轮:C2 上部署机,最大等待调到 5s,`systemctl restart` 15.24s → 0.23s

**装的东西**:源码树推到 `d192750` → 部署机 `cargo build --release --locked` 5m16s → 新二进制 `e58ab50dceb9f622`;旧二进制备份成 `orbweb.prev-20261229-2159`(那是 `b61bd493…`)。`check`(新二进制读新配置)→ 9 站点 / 4 上游 / 2 监听口 valid。

### 6.91 A 落地:监听 fd 交给 systemd,restart 全程端口不关,`ConnectionRefused` 7 次 → 0 次

**形状换了**:docs/16 §4-A 原来写的是「`run` 自己判定有活着的老进程就走交接」—— 这条对 `systemctl restart` **不成立**,systemd 的 restart 是串行 stop→start,老进程没退干净新进程根本不会被启动,自动判定只对手工接棒进程有用,而那件事手工两步 drop-in 本来就能做。

### 6.92 停机窗口里被切的连接清零:门认「刚接过连接」,pingora 认「第一条请求还没发」

**先把基线量准。** docs/16 §8 记的「每次 restart 每口仍有 1 次 `503`/无响应」是采样太粗:每 20 ms 一条串行探测,一轮在 443 上只采到 4 次。

### 6.93 日志该报的没报上、不该重复的重复了:journald 定级、慢客户端的窗口分键、`check` 不再重写一遍警告

**先做判定,不动代码。** 在部署机对当前二进制打 13 类客户端极端/简单攻击探针(裸连就走、真 ClientHello 后走、443 上发明文、

### 6.94 `--upgrade` 等 fd 的那几秒不再写 ERROR

**是什么**:`transfer_fd::accept_with_retry_timeout` 在 `EAGAIN` 分支上 `error!("No incoming socket transfer,

### 6.95 拿不到 fd 的那次失败要说清是谁在不等了

**改**(`vendor/pingora-core/src/server/transfer_fd/mod.rs` 的 `get_fds_from`):等之前一条

### 6.96 `--upgrade` 谈不成交接又抢不到端口:立刻报错,不再 30 秒后 panic

**是什么**(TODO「未修小问题」那条的落地):接棒进程的二进制名与运行中那个不同(拿备份名

### 6.97 不带 `--upgrade` 的普通启动撞端口:也立刻报错,绑定彻底失败退非零

**是什么**:6.96 只把探针加在「`--upgrade` 且没有可交接对象」那一支。不带 `--upgrade` 的普通

### 6.98 管理页「配置说明」:指南 + 完整实例 + 归一化字段表

**是什么**:管理页多一页配置文档。口径是**不写第二份说明** —— 页面只渲染仓库里已有的三份文件:

### 6.99 部署机配置体检:没有未知键,清掉的是注释、空行与实验残留

**起因**:概览页那条「有 7 次握手要的名字没有对应证书」把人的视线带回配置文件,顺手做了一次

### 6.100 fd 交接终于看清对面是谁:两端 `SO_PEERCRED`、接收口 0600、哑对端占不住交接

**起因**:`docs/11` 的已知限制里挂着「fd 交接缺少可信对端认证」已经好几轮。动手前先核了一遍历史:

### 6.101 last-good 快照只留两代:更早的自动回收,写失败的半成品自己删

**起因**:`docs/13` 的 C04 挂着「last-good 旧代尚无自动回收」,`docs/07` 更直白 ——「旧代保留……应由运维

### 6.102 三件小修:站点证书改按所在文件解析、校验探针的报错不再点名一个不存在的文件、`--test` 不碰快照目录

**没跑**:部署机真机;`tmp/*_check.sh` 那几套端到端夹具本轮没跑(三处改动都不在它们覆盖的路径上, `ci_e2e.py` 用的是绝对路径证书,不受基准统一影响)。

**验证**: - macOS:`cargo fmt --check` 过;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 过;`cargo test --offline --locked` **382 passed / 0 failed**(改前 380,新增两条)。

### 6.103 gRPC 真端到端:九项与直连逐格相同,顺带量清三条 h2 边界

**夹具的形状**(`tmp/grpc_check.sh` + `tmp/grpc/backend.mjs` + `tmp/grpc/client.mjs`,零依赖 node): gRPC 在线上的全部要求是 HTTP/2 + `content-type: application/grpc` + 5 字节长度前缀的消息 + **trailer 里的 `grpc-status`**,`node:http2` 三样都做,所以不用引 grpc 库,断言说的就是这一跳本身。

**验证**:`./tmp/grpc_check.sh` 连跑三轮 `9 passed, 0 failed`(夹具本身第一轮红了两次:配置文件里的 相对路径要按配置文件目录写、`res.writeHead` 不能再塞 `:status`,都是夹具的错,不是 orbweb)。

### 6.104 两天 110 笔提交的 review:抓到静态热路径 4.2× 吞吐回退,文档口径清了一批

**是谁在长线程**:空闲时进程总共 7 个线程;`ab -c 50` 压起来之后 111 个,直方图里 **103 个叫 `Pingora HTTP Pr`** —— 那是该 runtime 的 tokio 阻塞池线程(tokio 的阻塞线程沿用同一个 thread_name)。

### 6.105 评审整改:1 条隐私 P1 清干净,静态/日志/停机一族修了 7 处,一条评审推断被实测推翻

评审静态查出 `first_request` 恒为 `true`(orbweb 没实现 `persist_connection_context`),推断「已经服务过一次、 正闲着的 keepalive 不再当场退役,每次停机多付 250 ms」,并说 `docs/05`/`docs/16` 那条退役语义不成立。

### 6.106 静态 I/O 改成按实测延迟选路:快盘 3.3 倍,慢盘不塌

`route_static_io(prev_us, inline, sample_us) -> (ewma_us, inline)` 是纯函数:EWMA 取 α = 1/8 (`(prev*7 + sample)/8`),**EWMA ≤ 25 µs 就地做,≥ 250 µs 走 64 槽门禁,落在带里保持原值**。

**验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -D warnings` 0 lint;`cargo test --offline --locked` **384 passed / 0 failed**(macOS 开发机);容器 `cargo test --offline --locked --bin orbweb` **387 passed / 0 failed**;容器 `cargo build --release --bin orbweb` 过(表里所有数字都出自这个 release 二进制)。

### 6.107 AI API 代理:实现方案定稿(只出文档,未动代码)

回源 HTTPS + SNI + 证书校验 + 自定义 CA + 回源 h2(`src/config.rs:729-735` → `src/pool.rs:245-297` → `src/pool.rs:490-501`)、location 级 `read_timeout`(`src/proxy.rs:862-872`)、`host_rewrite` (`src/proxy.rs:943-945`,且不会被 pingora 的 authority 回写冲掉)、`clear_request_headers` 与 `request_headers`(`src/proxy.rs:932-938`)、请求体流式计数与超限 413(`src/proxy.rs:705-721`、`797-818`)、 SSE 提前离开排空计数(`src/proxy.rs:1036-1043`)、带 `Authorization` 不进缓存(`src/proxy.rs:1790-1792`)、 常量时间比较 `secret_matches`(`src/admin.rs:1571`)、按上游维度的指标(`src/metrics.rs:562-598`)。

### 6.108 后端可以写域名了:解析在建池时做,绝不把名字交给 `HttpPeer::new`

`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 lint;`cargo test --offline --locked` **394 passed / 0 failed**(macOS,基线 383 + 本轮 11 条); 容器 `cargo test --offline --locked --bin orbweb` **397 passed / 0 failed**(基线 386 + 11); 容器 `cargo build --release` 过,端到端用的是这个 release 二进制。

## 6.109 域名后端每 60 秒重新解析:换 IP 不再要重启(6.108 那一步的后半)

**代码**(`src/pool.rs`、`src/config.rs`、`docs/03`、`docs/14`): - `Pools::refresh_dns()` 每 60 s 把**含域名的池**重新解析一次:解析放在 `spawn_blocking` 里(getaddrinfo 是阻塞调用,不许占 worker),后端集合真的变了才动 `BackendSet` 并重新发布;纯数字的池整个跳过,连解析都不做。

**验证**: - macOS:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 lint;`cargo test --offline --locked` **397 passed / 0 failed**(基线 394 + 3 条新测试:同一个名字刷新不换集合、纯数字池不被刷新覆盖、reload 会把 `sources` 一起换掉)。

## 6.110 `ai_proxy` 字段、校验与由 `base_url` 编译出的回源池(AI 代理第 2 步)

**代码**(`src/aiproxy.rs` 新增、`src/config.rs`、`src/main.rs`、`src/dns.rs`、`docs/03`、`conf/full-example.yaml`): - `LocationConfig` 多一个动作键 `ai_proxy:`(`base_url` / `upstream_api_key_env` / `client_api_key_env`)。

**验证**: - macOS:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 lint;`cargo test --offline --locked` **411 passed / 0 failed**(基线 397 + `aiproxy` 8 + `config` 6)。

## 6.111 `ai_proxy` 的客户端闸门、凭据替换与去前缀映射(AI 代理第 3、4 步)

**代码**(`src/aiproxy.rs`、`src/proxy.rs`、`src/router.rs`、`src/config.rs`、`src/admin.rs`、`src/main.rs`): - 闸门落在 `run_gates` 的 limits 之后、basic_auth 旁边(先限流再做密钥比较,不给人拿慢比较当放大面);比较复用 `admin::secret_matches`(常量时间,同一把尺子)。

**验证**: - macOS:`fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 0 lint、`cargo test --offline --locked` **416 passed / 0 failed**;Linux 容器 `cargo test --offline --locked --bin orbweb` **419 passed / 0 failed**。

## 6.112 AI 代理第 5 步:失败路径实测(静默超时 / 途中断流 / 客户端取消)

**实测**(上游是夹具自己写的流式服务,`location` 上写 `read_timeout: 2s`): - 上游接了连接却静默 → 客户端 2.02 s 后拿到 `504` 空体;日志 `err="Upstream ReadTimedout … while reading response headers"`,`rt=2.009 ut=2.008 attempts=1`。

## 6.113 AI 代理第 6 步:站点表单与「新建站点」加第四个「回什么」——AI 网关

**代码**(`web/src/siteForm.ts`、`web/src/newSite.ts`、`web/src/components/{AiProxyFields.tsx,SiteFormModal.tsx,NewSiteModal.tsx}`、两份测试): - `Serves` 扩成 `"upstream" | "root" | "ai" | "none"`;`AiShape{baseUrl,upstreamKeyEnv,clientKeyEnv}` 是 `ai_proxy:` 那块在表单里的样子,读(`readSiteForm`)、写(`renderServes`/`renderAi`)、删(`servesLines` 现在连 `ai_proxy:` 的子行一起认)三处一起改,所以从「AI 网关」切走时整块会掉,不会留下「后端 + 网关」这种配置错误。

**验证**(开发机 macOS,起真 orbweb + vite,浏览器实测): - `pnpm test` **253 passed / 19 文件**(基线 245,+8)、`pnpm lint`(oxlint)0 问题、`pnpm build` ✓。

## 6.114 修回归:`validate_candidate` 把域名后端判成非法地址(6.109 留下的)

**根因**(`src/pool.rs:963`):`validate_candidate` 直接 `Backend::new_with_weight(server.addr(), …)`,而 `server.addr()` 是**配置里写的那个地址**;域名不是合法 `SocketAddr` 字面量,pingora 报的是「invalid socket addr」,和真实原因(这是个域名)毫不相干。

**验证**:新增 `pool::tests::validate_candidate_takes_name_based_backends`(域名 + 数字都 `Ok`,带 scheme 的形状错误仍报);macOS `fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 0 lint、`cargo test --offline --locked` **417 passed / 0 failed**(416 + 1)。

## 6.115 AI 代理第 7 步:端到端夹具 `tmp/ai_check.sh` 与文档收尾

**夹具跑出来的数字**:macOS(debug 二进制)**31 ok / 0 bad**,Linux 容器(release)**31 ok / 0 bad**(约 20 秒)。

## 6.116 域名后端的三条指标(补 AI 代理第 1 步留下的缺口)

**代码**(`src/pool.rs`、`src/metrics.rs`):第 1 步只给了日志 —— 解析失败先 warn、超过 180 s 按窗口升 error,但「这一小时失败了几次」「现在用的地址多久了」日志答不了。

**验证**:macOS `fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 0 warning、`cargo test --offline --locked` **418 passed / 0 failed**;Linux 容器 `cargo test --bin orbweb -- --test-threads=1` **421 passed / 0 failed**。

## 6.117 基准的 h2 四格补跑成;顺带拿到 P1 修复后的 ab 对照

**怎么读**:①这一轮机器不忙 —— 同机 nginx 静态 h1 是 179 527,回到历史的 170–185k 区间(6.104 那一轮因为与评审并行,nginx 只有 118k),所以这八格可以和历史比。②**orbweb 的 h2 比 h1 慢**:静态 −10.3%(90 188 vs 100 538)、反代 −6.7%(62 387 vs 66 864);nginx 反过来在静态上 h2≈h1(+0.4%),但反代那格 h2 掉了 10.1%。

## 6.118 域名后端三条指标跑通之后的两处口径核对

**① 上游失败给客户端的是空体,这是全项目一致的口径,不是 `ai_proxy` 的漏洞**:`src/proxy.rs:2044 respond_error` 写的是 `write_error_response(header, Bytes::new())` —— orbweb 自己生成的每个错误响应都是 pingora 的信封加空体(6.112 量到的静默超时那个空体 504 就是它)。

## 6.119 夹具的 readiness 探针把 502 当成就绪,四条一起改

**没改产品代码**,改的是 `tmp/` 里的夹具(不入库,教训记这里)。触发点是容器里 `tmp/metrics_check.sh` 报了 11 条断言失败,报的内容互相矛盾:后端不健康、`orbweb_requests_total` 计数为 0、缓存族一条都没发布、「后端回来了」也失败。逐条查下去只有一个原因 —— **echo 后端还没起来,orbweb 已经答 502**,而夹具的探针是

## 6.120 配置 watcher 的监视要等到第一次轮询才挂上:启动后的第一次编辑白等一整个周期

**代码**(`src/reload.rs`、`src/fswatch.rs`)。起点是 `tmp/watch_check.sh` 在容器里长期报两条失败:Linux 断言「20 秒的周期之内就应用了,是文件系统先叫醒的」与「日志说清楚了盯住几个目录」。查下来两条是同一个真缺口:

- `ConfigWatcher::start` 的循环把**挂监视**放在 `select!` **之后** —— 第一次唤醒之前什么都没挂。第一次唤醒最早来自 `sleep(interval)`,于是 `watch_config: 20s` 的进程在头 20 秒里**根本没有事件源**,那期间的第一次编辑只能等轮询;`watch_config` 写多大就白等多久。
- 支撑这个写法的注释说「启动的进程还没应用过任何东西,所以清单是空的,监视只能在第一次轮询取到状态之后挂」—— 这句话与代码对不上:`Applier::new` 就是用启动那份配置建 `WatchState` 的(`src/reload.rs:1194`、`1221`),清单从来不是空的。缺口能活下来就是因为这条注释读起来像理由。
- 修法:把挂监视挪到循环**开头**,先挂再等。`check_and_apply` 仍在唤醒之后跑(不在启动时自己应用一遍)。

顺带挖出第二条口径:日志那句 `watching N configuration directories for changes` 报的是**请求**的目录数。配置里带一个不存在的 `include:` 目录(默认那个 `/etc/orbweb` 也常在),`inotify_add_watch` 会拒掉它,于是日志声称在盯 3 个目录而内核只挂了 2 个 —— 正是这个模块自己的注释警告过的「报它想做的事而不是它做的事」。改成 `Backend` 记下内核接下的数目,`FileEvents::count()` 暴露,日志与 `watching` 都按它说话;数不上的目录仍然只 `debug!` 一行。

**验证**:
- macOS:`cargo fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 0 warning、`cargo test --offline --locked` **419 passed / 0 failed**;`tmp/watch_check.sh` **31 checks passed / 0 failed**(macOS 那两条反向断言照旧:不假装收到事件、不声称在盯目录)。
- Linux 容器:`cargo test --bin orbweb -- --test-threads=1` **423 passed / 0 failed**,其中新增的 `fswatch::tests::a_directory_the_kernel_refuses_is_not_counted_as_watched`(只在 Linux 编)与既有的唤醒、"watching nothing 让等待者睡着" 三条都过;`tmp/watch_check.sh` **31 checks passed / 0 failed** —— 改之前同一夹具是 **30 passed / 1 failed**,再之前(本轮开始)是 29/2。
- 直接观察:容器里起 `watch_config: 20s` 的实例,3 秒内就出现 `watching 2 configuration directories for changes`(改之前 24 秒都没有这行),编辑 fragment 在 5 秒窗口内被应用。

**新增单测**:`reload::tests::a_fresh_applier_already_knows_which_directories_to_watch`(守住「清单不是空的」这条不变量,并断言刚建好的 applier 不报告改动 —— 否则挂上监视后 watcher 会自己再来一次)、上面那条 fswatch 计数测试。

**夹具侧**:`tmp/watch_check.sh` 原来还有一处 `tmp/watch.d/` 目录不存在就在第 22 行的 heredoc 上失败(开发机上目录是上一次跑留下的,换机器就露馅),补了 `mkdir -p`。

**没跑**:部署机真机(inotify 那条路只有 Linux 有,容器已覆盖;真机上 `watch_config` 的实际周期由部署配置决定)。

## 6.121 ai_proxy 回源的两处默认值:提议 h2(谈不成回退 h1)、路径只在 `base_url` 写了前缀时才改写

**代码**(`src/aiproxy.rs`、`src/proxy.rs`)。两处都是默认值,不是新机制 —— 回源本来就走通用反代路径,`ai_proxy` 只是把 `base_url` 写成一条普通 `UpstreamConfig`。

- **h2。** `synthesize_upstream` 原来固定 `h2: false`,理由写的是「SSE 在 h1 上确定,h2 等真机验过再说」。现在写 `h2: endpoint.tls`:池里 `h2: true` 映射成 `ALPN::H2H1`(`src/pool.rs:510`),选不选 h2 由 TLS 握手决定 —— 回退是谈出来的,不是赌上游支持什么。明文 `base_url` 连 ALPN 都没有,永远 h1。
- **路径。** `ai_mapped_path` 原来无条件剥掉命中的 location 前缀再换上 `base_url` 的前缀。挂在 `/v1/` 上、上游就是 OpenAI 的 `/v1` 是最常见的形状(OpenAI SDK 的 `basePath` 就是 `/v1`),剥掉命中的前缀等于把上游要的那段前缀弄丢,上游只会 404。现在 `base_url` 不带路径前缀就一个字节都不改;要换前缀必须在 `base_url` 里把目标前缀写出来,改写永远是显式的。

**新夹具 `tmp/aih2_check.sh`(10 项)**:客户端 → orbweb(`ai_proxy`)→ 源站 orbweb(TLS)→ 流式上游;两个源站监听口只差 `h2`(有证书的监听口默认开,第二个显式关掉)。「这一跳谈成了什么」由**源站的访问日志**作证:`POST /v1/chat/completions HTTP/2.0` 与 `HTTP/1.1` 各一条。两跳都断言 SSE 完整且第一个事件 <2 s 到达(上游第二个事件前睡 3 s)。证书自签,而合成池固定验证书、`ai_proxy` 没有 `ca_file` 可写,所以夹具用 OpenSSL 的默认信任路径(`SSL_CERT_FILE`)把证书喂进去 —— **这暴露了一个真缺口:私有 CA 或自签的 AI 网关,`ai_proxy` 连不上**(必须验证书又没有指定 CA 的字段),要补就是 `ai_proxy.ca_file` 一个字段。

**验证**:macOS `fmt --check` 干净、`clippy -D warnings` 0、`cargo test` **419 passed**;Linux 容器 `cargo test --bin orbweb -- --test-threads=1` **423 passed**;`tmp/aih2_check.sh` macOS **10/0**、Linux 容器 **10/0**;`tmp/ai_check.sh` 加了两条断言(挂在 `/v1`、`base_url` 不带前缀 → 上游收到 `/v1/embeddings?y=2`)后 macOS **36 ok / 0 bad**、Linux 容器 **36 ok / 0 bad**。

**改测试而非改口径**:`the_ai_prefix_swaps_once_and_never_twice` 里「空前缀就剥掉本地前缀」那条断言是旧口径的钉子,按新口径改成原样转发,并补了 SDK 默认形状那条。

**没跑**:部署机真机;真供应商网关的 h2(夹具里的「网关」是另一个 orbweb 实例,不是 openai.com)。

## 6.122 域名后端的一拍换址在真 getaddrinfo 下验到了;夹具侧三个坑记下来

**夹具 `tmp/dnsrefresh_check.sh`(9 项,只在容器里跑,约 2 分钟)**。补的是第 1 步(域名后端与每 60 s 重新解析)一直没跑过的那一维:单测里解析是注入的,这里走真 `getaddrinfo`。改 `/etc/hosts` 让一个名字从 `127.0.0.1` 改指 `127.0.0.2`,不需要一个会变的 DNS 服务器。

跑出来的口径(Linux 容器,release):

- 一拍之内池跟着换了地址 —— 判定是**把旧后端下线**之后请求只能落到 B;换址过程中 `orbweb_dns_failures_total` 始终 0。
- 再把名字从 hosts 里删掉:下一拍解析失败,计进 `orbweb_dns_failures_total`,**旧地址继续在用**(请求照常打到 B),日志里 `dns refresh failed` 说清了原因与旧地址多久了。这条就是「把还能用的旧地址摘掉会把一次 DNS 抖动变成整站不可用」那条口径的实测。
- `orbweb_dns_backend_addresses{upstream="app"} 1`、`orbweb_dns_address_age_seconds` 在刚解析完时很小 —— 本轮新加的三条指标确实在动。

**三个夹具坑**(都是「失败看起来像产品坏了」那一类):

1. **`sed -i` 改不动容器里的 `/etc/hosts`**:它是 bind mount,`sed -i` 要重命名临时文件,跨挂载点直接 `Device or resource busy`。改完没生效而脚本继续往下跑,报出来的是「产品没换地址」。就地覆写(`cat new > /etc/hosts`)才行。
2. **别拿 Admin `/status` 里的 `"addr"` 当后端地址**:监听口也叫 `addr`,按逗号切再 grep 挑出来的第一条是监听口。这一版改成用行为判定(下线旧后端),不再解析那份 JSON。
3. **h1 的 keepalive 会把请求钉在旧后端那条连接上**:换完地址只看请求落点,测不出换没换 —— 必须先把旧后端下线,那时还落到 A 才是真没换。

顺带:同一轮里 `tmp/ai_check.sh` 的「到达上游几条就尝试几次」被自己加的请求打破了 —— 那条断言是拿上游记到的条数对 `upstream_attempts_total`,所以夹具里**不能截断** `seen.jsonl`(前一版为了读新记录做了 `: > $SEEN`,于是总账少一条,报成「多了一次尝试」)。改成记下行数再取那一行。

**验证**:Linux 容器 `tmp/dnsrefresh_check.sh` **9 checks passed / 0 failed**(改夹具前是 8/2,再之前脚本根本没跑起来)。`docs/06` 的夹具清单与表格里那条的断言数按实数改成 9。

**没跑**:macOS 上这一项(它要改 `/etc/hosts`,开发机上要 root;域名解析路径两平台同码,`refresh_dns` 的单测在 macOS 也跑)。

## 6.123 回源形状的边界:明文 h1 的自建服务,或带域名的第三方 h2 接口;证书不归 `ai_proxy` 管

**口径,无代码改动。** 6.121 把「`ai_proxy` 验证书却没有 `ca_file` 可写」记成一个待补缺口;这一轮定下来它是**边界**而不是缺口:转发的上游只有两种形状 —— 明文 `http://` 的自建服务(h1),或带域名的第三方平台(`https` + h2,证书在系统信任链里)。所以 `ai_proxy` 不暴露 `ca_file`/`verify_cert`,证书一律按系统信任链验。

这条边界和 6.121 那个 h2 开关正好咬合:`h2: endpoint.tls` 的含义就是「明文 → 永远 h1;`https` 域名 → 提议 h2,握手谈不成回退 h1」,两种形状各落在一种协议上,没有第三种要照顾。

写进文档的位置:`docs/03` 的 `ai_proxy` 注意里加一条(含逃生口:自签/私有 CA 的服务改用普通 `upstreams:` + `upstream:` 自己带 `ca_file`,代价是没有闸门与凭据替换);`docs/14` 那张能力对照表标出 `ai_proxy` 只带 `tls`/`sni`/`h2` 与强制的 `verify_cert`。

**没跑**:这一条只是口径,没有可跑的东西。真供应商网关的 h2 仍未实测(夹具里的「网关」是另一个 orbweb 实例,证书靠 `SSL_CERT_FILE` 喂 —— 那是测试脚手架,不是产品能力,别当成 `ca_file` 的替代)。

## 6.124 静态未命中被记成 500:出站方向的错误 pingora 不贴 esource,只能顺着 context 认

**现象**(部署机 journald,2026-12-30,同类 7 条):

```
ERROR pingora_proxy] Fail to filter request:  WriteError context: while writing h2 response to
downstream cause: user error: unexpected frame type, status: 500, GET /favicon.svg, Host: …
```

一个静态文件未命中,本该在访问行与站点计数里留一个 404,结果记成 500 并打一行 ERROR。

**根因链**(逐层核实;行号是 `pingora-0.9.1` 与本仓当前代码):

1. 静态未命中是「先记下状态再写响应」:`src/proxy.rs:611`(另两处 `:730`、`:809`)
   `ctx.status = 404; respond_error(session, 404).await?;`,`respond_error`(`:2044`)就是
   `write_error_response(...).await`,`?` 把写失败直接抛给 pingora。
2. h2 的出站写**只贴 etype 不贴 esource**:`pingora-core/src/protocols/http/v2/server.rs:655` 是
   `.or_err(ErrorType::WriteError, "while writing h2 response to downstream")`,而 `or_err` 走
   `Error::because`,`esource` 停在 `ErrorSource::Unset`。
3. `pingora-proxy/src/lib.rs:1211` 把我们 `request_filter` 抛出的错误交给 `handle_error`,前缀就是
   那句 `Fail to filter request:` —— 所以这条 ERROR 是**我们自己的写失败**,不是 pingora 写坏。
4. `handle_error`(`lib.rs:1378`-`1386`)先调 `fail_to_proxy`,再按 `suppress_error_log` 决定要不要
   `error!`,打印的 `status:` 就是我们返回的 `error_code`。
5. `fail_to_proxy` 里 `ErrorSource::Internal | Unset => 500` 吃掉这一类:`ctx.status` 被从 404 改写成
   500,还 `respond_error(session, 500)` 对着已经断掉的流再写一份。
6. `is_client_side` 当时只认 `esource == Downstream`,降 debug 没兜住 → ERROR 落进 journald。

**修法**:新增 `downstream_context()` 顺着错误的 context 链认方向;`fail_to_proxy` 在
`esource == Unset && downstream_context` 时保留已经决定要回的状态(什么都没写出去就记 0),
`ReadTimedout` 仍真回 408,其余不再回第二条错误响应;`is_client_side` 改用它,这一路降 `debug`。

**同类扩散面**(h2 出站有,h1 出站也有,回源没有):

| 位置 | etype | context | 贴 esource | 现在认不认 |
| --- | --- | --- | --- | --- |
| `v2/server.rs:265` | H2Error | `downstream error while idling` | 否 | 认(按 etype 筛会漏这条) |
| `v2/server.rs:434` | H2Error | `while accepting new downstream requests` | 否 | 认 |
| `v2/server.rs:526` | ReadError | `while reading downstream request body` | 否 | 认 |
| `v2/server.rs:655/715/743` | WriteError | `… h2 response[/body/trailers] to downstream` | 否 | 认 |
| `v1/server.rs:671/1585` | WriteError | `flushing response header` / `flushing response` | 否 | 认 |
| `v1/server.rs:1090` | WriteError | `flushing body` | 否 | **故意不认**:回源同词 |
| 回源 `v1/v2` client | 各类 | `while read h2 response body` 等 | `pingora-proxy/src/lib.rs:480` 统一 `as_up()` | 本来就对 |

`"flushing body"` 出站(`v1/server.rs:1090`)与回源(`v1/client.rs:198`、`v1/body.rs` 好几处)同词,
认了会把真上游写失败降成 debug —— 那比多记一个 500 糟,所以让它继续记 500,`docs/05` 里写明。
判方向也**不看 etype**:连接级的两条是 `H2Error`,按 etype 筛正好漏掉它们。

回源方向是实测出来的,不是读代码读出来的:`tmp/h2uprobe.sh` 里上游不回话 → 访问行
`504 … err="Upstream ReadTimedout …"`;上游回完头就断 → `200 … err="Upstream ConnectionClosed …"`
(头已写出,记的是客户端真收到的状态)。`tmp/h2chain.sh` 顺带验了 h2/TLS 回源链路通:后端访问行
`GET /x HTTP/2.0`。

**跑了什么**:macOS `cargo test --offline --locked` 420 passed(基线 419,新增
`an_h2_write_failure_to_the_client_is_still_the_clients_side`)、`clippy --all-targets
--all-features -- -D warnings` 0 warning、`fmt --check` 干净;Linux 容器
`cargo test --bin orbweb -- --test-threads=1` 424 passed(基线 423);夹具 `h2_check` 27/0、
`metrics_check` 61/0、`ai_check` 36/0、`logs_check` 105/0;`tmp/statusrepro.sh`(h2 打一个不存在的
文件)客户端 404、进程日志 ERROR 0 行。

**顺手修掉两个夹具坑**(都在 `tmp/`,按口径不入库):

- `logs_check` 的撤流检查打的是 1 MB 静态文件,容器里 1 ms 就全塞进了 h2 发送缓冲(实测访问行
  `rt=0.001`、无 `err=`),客户端掐断时请求早就结束了 —— 这条检查测不到它要测的那条路。换成每
  150 ms 滴 4 KB 的 origin,撤流时服务端正卡在写响应体上。
- 同一脚本的「长行截断」用 bash `${#}` 量长度:`LANG` 没设的容器数的是字节(8195),UTF-8 的 shell
  数的是字符(8193),同一个断言在两台机器上差 2。改成用 python 量字节(`live::LINE_LIMIT` 本来就是
  字节上限,`…` 是 3 个字节)。

**没跑**:部署机那条 `user error: unexpected frame type` 没在本地复现 —— 手搓 h2 在同一 stream 上重发
HEADERS,服务端 recv 侧在写响应之前就把连接判死了,走不到 `fail_to_proxy`(`tmp/statusrepro.sh` 的
B 段)。所以没贴 esource 这一路靠单测按原样形状钉住(`Error::because(WriteError, "while writing h2
response to downstream", …)`),加上部署机日志里那 7 条同类 ERROR 的原文。实测到的撤流路径报的是
`Downstream H2Error … downstream error while idling`(贴了方向的),`logs_check` 现在钉的是它。

## 6.125 方向贴到源头:vendor 的出站/回源写错误带上 `ErrorSource`,`src/proxy.rs` 不再猜用词

6.124 那一版是按 context 的**用词**认方向的。词是两侧共用的:`"flushing body"` 出站(`v1/server.rs`)和
回源(`v1/client.rs`)一模一样,认了就会把真上游写失败降成 debug,所以那一版故意留了洞(那个词继续记
500)。这一版把方向贴到错误产生的地方 —— 仓库 `[patch.crates-io]`(`Cargo.toml:83-85`)把 `pingora-core`
指到 `vendor/`,那些裸 `or_err` 就是我们自己的代码,没有比源头更准的位置,而且贴好之后
`vendor/pingora-proxy` 里本来就依赖 `esource` 的几处判断(`proxy_h2.rs:344/626`、`proxy_trait.rs:643`)
也一起受益。

**vendor 改了什么**(`vendor/pingora-core/src/protocols/http/`):

- `v1/server.rs` 出站 12 处:写响应头 + 它的超时、`serializing response header`、写响应体的两类超时
  (`writing body, timeout: …`、`writing response body timed out`)、`flushing body`、
  `finishing response body timed out`、`flushing response` + 它的超时、`writing response task timed out`;
  再加 `body_writer` 透传的三个出口(`write_body`、`write_body_buf`、`finish_body`)—— 部署机上那两条
  `err=" WriteError context: while writing body …"`(方向那格是空的)就是从 `write_body` 原样漏出去的。
- `v2/server.rs` 三处:`while writing h2 response to downstream`、`…response trailers…`、`…response body…`。
- `v1/client.rs` 四处 + `v2/client.rs` 一处(请求头写与超时、`flushing request header`、请求体写超时、
  `flushing body`、h2 空体写)贴 `into_up()` / `as_up()`。
- 两侧共用的写机器 `v1/body.rs`、`v1/header.rs` **不动**:它们不知道自己在给谁写,方向由调用方的出口贴。

**`src/proxy.rs` 因此删掉启发式**:`downstream_context()`、`gone_mid_body()` 删除,`is_client_side()` 回到
只认 `esource == Downstream`;`fail_to_proxy` 里「保住已决定的状态」那一段抽成纯函数
`downstream_error_code(error, ctx.status)` —— 客户端方向且已决定状态 → 保住那个状态(静态未命中的 404
既不记 500 也不记 0),`ReadTimedout` → 408 且真发出去,没决定状态 → `None` 交给状态表(活连接上的坏
请求行仍真回 400)。

**实测**(macOS debug 二进制,`tmp/goneprobe.sh`):

| 场景 | 访问行 | ERROR |
|---|---|---|
| h1 读到一半断 | `200 131072 … err="Downstream WriteError context: while writing body …"` | 0 |
| 黑洞读端 + `downstream_write_timeout: 2s` | `200 524288 rt=2.005 err="Downstream WriteTimedout context: writing response body timed out"`,12 s 后连接仍开着 | 0 |
| 上传中途断 | 状态 0(什么都没回),源站收到 65431 / 4194304 字节 | — |

6.124 那版里第一行场景还会先刷一条 `Fail to filter request: … status: 500` 的 ERROR,现在 0 条。链路
取消(`tmp/cancelprobe.sh`,三种链路)不变:源站 `chunks=6 elapsed=1.24~1.25 BrokenPipeError`,甲的访问
行 h1 `200 327680 rt=1.005` / h2 `200 327680 rt=1.004`,甲乙两边 ERROR 各 0 条。

**部署机那 7 条**(`Fail to filter request:  WriteError context: while writing h2 response to downstream
cause: user error: unexpected frame type, status: 500, GET /favicon.svg`)方向那格是空的,正是
`v2/server.rs:694` 这一处;贴上 `as_down()` 后同一件事走客户端方向:访问行保住 404、ERROR 降 debug。
这条仍未在本地复现(要的是「recv 侧判死连接之前先把响应写出去」那个时序,6.124 记过),依据是错误原文
与这一处代码的对应关系;同形状的「h2 要一个不存在的文件」在容器里实测客户端 `404 (proto 2)`、访问行
`404`、ERROR 0 条(`tmp/statusrepro.sh`)。

**跑了什么**:macOS `cargo fmt --check` 干净、`cargo build --offline --locked --bin orbweb` 通过、
`cargo test --offline --locked` **421 passed**(基线 420:删一条钉措辞的测试,加两条钉方向的)、
`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` **0 warning**。vendor 的测试
在工作区里跑不了(`package pingora-core cannot be tested because it requires dev-dependencies and is not
a member of the workspace`),单独在 `vendor/pingora-core` 里 `cargo test --offline --lib protocols::http`
**476 passed / 0 failed**;其中两条断言是新加的 —— `test_write_body_buf_write_timeout` 与
`test_proxy_task_cancel_safety` 除了 etype 还钉 `esource() == Downstream`。Linux 容器 release 构建通过、
`cargo test --bin orbweb -- --test-threads=1` **425 passed**(基线 424);夹具 `h2_check` 27/0、
`logs_check` 105/0、`metrics_check` 61/0、`ai_check` 36/0。

**没跑**:vendor 全量测试(只跑了 `protocols::http` 那 476 条);部署机(生产机,只读)。

## 6.126 客户端模拟器落到 `clientsim/`:裸 h1/h2 客户端、可控源站、自签证书与 hosts 映射

**为什么**:6.124/6.125 那两轮要靠 `tmp/` 里现写的探针(`statusrepro.sh`、`goneprobe.sh`、
`cancelprobe.sh`、`flushprobe.sh`、`h2uprobe.sh`、`h2chain.sh`)才能看到「客户端中途跑路 / 黑洞读端 /
源站半途断」这些形状的真实结果。`tmp/` 整套不入库(口径见 AGENTS.md 第 9 条),这些形状就一直没有
能回归的地方;h2 的帧层(未知帧、HPACK 错误、双流撤一条、明文口的 h2 预置)更是 `curl` 根本发不出来的。

**目录**(按用户口径 `clientsim/*` 也进 `.gitignore` 第 14 行,不推 GitHub):

```
clientsim/
├── README.md            方案、用法、用例表、与外部工具的分工
├── harness.sh           起源站 + 起 orbweb + 跑用例 + 收尾;`harness.sh 05 17` 只跑子集
├── lib.sh               断言与取值:ok/bad、access/afield/wait_access、errors/warns、curl_*/h1raw/h2raw
├── certs.sh             自签 CA + 按域名签(演示 CA 是能验的,不是随手自签)
├── hosts.txt            demo.local / h2.demo.local / h2c.demo.local / bad-sni.demo.local
├── hosts_install.sh     写 /etc/hosts 的那条路(要 root);免 root 走 curl --resolve
├── sim/origin.py        可控源站:/echo /big /drip /stall /stall-read /close-after-headers
│                        /upload /early-413 /slow-body /ws(裸写 101 再回显),并自己报告何时察觉对端没了
├── sim/h1raw.py         裸 h1:abort-after / blackhole / slow-read / send / pipeline / upload-abort / upgrade
└── sim/h2raw.py         自己拼帧的 h2:22 个 scenario,发规矩客户端发不出的东西
```

**21 条用例、66 条断言,两边全绿**(macOS `66 passed / 0 failed` 39.5 s;Linux 容器 release 二进制
同数,41 s)。每条用例都同时钉三件事:客户端真收到的东西、访问行的状态与 `err=`、日志级别(客户端
方向不许刷 ERROR,真故障这一类必须留得上过 ERROR)。最后两条是补的:**`Upgrade` 隧道**(源站裸写 101
之后字节原样回显、访问行记 101、ERROR 0 —— 这是 `docs/04:544` 那条「没有开关」的口径第一次有夹具钉住)
与 **TLS 上 ALPN 与报文不一致**(谈成 h2 却发 h1 报文 -> 回一帧协议通知并收口,不当 h1 服务;不给
ALPN -> 按 h1 回 200)。

**用例改写了三处原先写错或没核实的口径**:

1. **h2 未知帧类型必须被忽略**(RFC 7540 §4.2)。用例原先断言「GOAWAY 或断连」,拿 node 的严格
   h2 服务端一比就是错的:合规服务端照常把 GET 回完。orbweb 实测是 `conn_closed=yes`(自己收口),
   两种都算过,唯一不许的是把它记成服务端故障刷 ERROR(实测 0 行)。
2. **明文口不收 h2c**:`PRI * HTTP/2.0` 打到明文口回的是干净的 `HTTP/1.1 400 Bad Request`
   (pingora 的 `h2c` 默认关,orbweb 从未打开),`docs/04` 的协商表原先写「明文收 h2c」,已订正。
3. **h1 pipeline 只回第一条**:一条连接连发三个请求,实测 `sent=3 responses=1 codes=200` 然后对端
   关连接,访问行只有一条 —— 代理一轮只读一条请求,既不乱序也不合并,ERROR 0。

**顺手量出来的一个缺口**(已进 TODO):请求头没有**可配的**上限。上限本身存在,但写死在 vendored pingora
里,两侧还不一样:h1 `MAX_HEADER_SIZE = 1048575`(1 MiB−1)与 `MAX_HEADERS = 256`
(`vendor/pingora-core/src/protocols/http/v1/common.rs:27,30`),h2 `DEFAULT_MAX_HEADER_LIST_SIZE = 64 * 1024`
(`v2/server.rs:57`,`HttpServerOptions` 没暴露)。实测三档:9 KB / 60 KB 正常回;**128 KB ~ 1 MiB 这一档最坏**
—— 边缘收下并原样转发,源站(python `http.server` 自己 128 KB 上限)断连报 `reason=head_too_large`,客户端
拿到 **502**(不是 500);超过 h1 解析器上限的反而是干净的 —— 回 `HTTP/1.1 400` 但**不留访问行**
(头没解析成请求,走 `InvalidHTTPHeader` 那条 debug),等于悄悄拒。
夹具第 10 条现在把这三档一起钉住(5 条断言)。
（当时这一条还写着「h2c 带 100 KB 头连状态行都没有」,是**误读**:明文口本来就不收 h2,收到连接预置直接
`HTTP/1.1 400`(第 17 条用例钉着),curl 报的 `000` 是它自己没等到 SETTINGS,与请求头上限无关。6.130 重测时
才发现,`docs/04` 那两格也按 6.130 的数订正过。）

**一条被实测推翻的推断**(记下来免得再犯):我先前写「回源写超时只有 WARN,默认阈值下不可见」。
单独跑那一发(`clientsim/harness.sh 09`)看到的是 **WARN 与 ERROR 都有**
(`WARN pingora_proxy::proxy_h1] send error, draining read buf: Upstream WriteTimedout …` 之后 3 秒,
`ERROR pingora_proxy] Fail to proxy: Upstream WriteTimedout … status: 504`)。整套跑起来看不到 ERROR
是因为**同一状态码的 ERROR 一个窗口只打一行**(`vendor/pingora-proxy/src/lib.rs` 的 `log_window`,
`proxy-final:<status>`,计数搭在下一行)—— 前面用例 07 那个 504 已经把窗口占掉了。原推断把「窗口合并」
误读成了「这一路不打 ERROR」。

**开源调研**(结论:外部工具做一致性与滥用压力,`clientsim/` 做本项目语义的回归,不重造):

| 项目 | 口径 |
|---|---|
| [`h2spec`](https://github.com/summerwind/h2spec) | RFC 7540/7541 一致性,~146 用例,当外部门禁跑 |
| [`h2check`](https://github.com/fitzee/h2check) | 裸 TCP 打开 h2 服务,发对抗流量并记录服务端反应 |
| [`slowhttptest`](https://github.com/shekyan/slowhttptest) | Slowloris / slow POST / slow read 低带宽滥用 |
| [`http2fuzz`](https://github.com/c0nrad/http2fuzz)、[`icing/h2fuzz`](https://github.com/icing/h2fuzz) | h2 帧级模糊(前者 Go,后者针对 mod_http2) |
| [`h3i`](https://docs.rs/h3i/latest/h3i/) | aioquic 的「可违反 RFC」HTTP/3 客户端,将来 h3 再考虑 |
| H2Fuzz(RAID 2025) | h2→h1 转换差异的黑盒差分模糊,对反向代理最贴题:<https://www.computer.org/csdl/proceedings-article/raid/2025/660300a920/2dHmi7IGM92> |

**夹具本身踩的四个坑**(记下来,不然下次还踩):

1. **访问行是会话结束才写的**:客户端先走的那一类要等下一次写失败才结束会话,固定 `sleep 0.8`
   会时好时坏 → `lib.sh` 加了 `wait_access <path> [秒]` 轮询。
2. **响应小于 socket buffer 就测不到写失败**:`/big?n=262144` 一次就写完,客户端怎么断都碰不到写
   失败那一路(`rt=0.001`、无 `err=`)→ 撤流用例改打滴流端点(`/drip?n=200&ms=150&size=8192`)。
   这与 6.124 里 `tmp/logs_check.sh` 的坑同源。
3. **curl 在响应被半途掐断时照样先打 `-w` 再退非零**:`curl … || echo "000"` 会拼成 `200000`
   → 取到就算数,空了才补 `000`。
4. **BSD sed 的 BRE 不认 `+`**:`sed -E 's/^.*"[A-Z]+ /\1 /'` 在 macOS 上报 `\1 not defined in the RE`,
   失败时打印访问行这件事本身就会崩 → 改成只剥时间戳与前缀。
5. **ERROR 按状态码合并**(上面那条推断就是被它骗的):逐发断言「这一发必须有 ERROR」是错的,
   `lib.sh` 因此有 `err_class_seen <状态码>` —— 问的是这一类整场上没上过 ERROR。
6. **端口被占会让整套假绿**:手工排查留下的实例占着 188xx,夹具自己那份 bind 失败退出,而
   `wait_up` 探到端口有人应答就当起来了 —— 于是每一发打在旧实例上,它写的日志在别的文件里。
   `harness.sh` 现在起手预检四个端口,并在端口通了但自家进程已退出时直接报错。

**跑了什么**:`clientsim/harness.sh` 全量两边都绿 —— macOS(debug 二进制)**66 passed / 0 failed**
(39.5 s),Linux 容器 release 二进制同数(41 s)。

**没跑**:`tmp/` 那套既有夹具本轮未重跑(没有改 Rust 代码,只改了夹具与文档);部署机(生产机,只读)。

## 6.127 监听口页不再对明文口声称 h2c:页面不许说一个监听口不收的能力

`docs/04` 的协商表原先写「明文口收 h1 + h2c」,6.126 那一轮用夹具实测推翻:明文口收到
`PRI * HTTP/2.0` 回的是 `HTTP/1.1 400 Bad Request`(pingora 的 `HttpServerOptions.h2c` 默认关,
`src/main.rs` 从未打开)。表订正了,页面还留着同一句错话 —— `web/src/listeners.ts` 的 `protocolOf`
对 `tls:false` 直接返回 `"h1 + h2c"`,监听口页那一列与它的提示语都在替一个不收的能力做承诺。

改成 `"h1"`;`/status.listeners[].h2` 在明文口上固定 `false` 这一点不动(没有 ALPN 这回事,字段本来
就是对的,错的是页面的解读)。同步改口的还有 `api/types.ts` 里那段字段注释与 `docs/09` 的监听口行。

**跑了什么**:`cd web && pnpm test` **255 passed**(新增两条 `protocolOf` 的断言:明文口给 `h2:true`
也不能变成承诺;TLS 口 `tls.h2` 没写按默认开算)、`pnpm lint`(oxlint)无输出、`pnpm build`
(`tsc -b && vite build`)通过。

**没跑**:浏览器里的实际页面(管理口要凭据,夹具没起管理口);Rust 侧没改,所以 `cargo` 那套没重跑。

## 6.128 监听口不再钉着启动那一代站点表:`swap` 只在绑好 runtime 之后放手

`b8d50fb` 留下的 `ReloadableTable::swap` 是 `ArcSwap<SiteTable>`,只在 `new` 里 `from_pointee` 填一次。
`Reload::new` 用它建第 0 代 `RuntimeGeneration` 并把每个监听口绑上去,从此 `load()` 永远走 runtime 分支,
全仓再无一次 `swap.store` —— 于是第 0 代 `SiteTable`(编译好的 `RouteTree`、全部 `Regex`、每个 location
的 `StaticSite` 连同它的 `resolve_cache`/`header_cache`)被 `swap` 的 `Arc` 永久持有,**每个监听口一份,
进程寿命内不释放**。功能没坏(没有读者会读到旧表),坏的是它留了个坑:同一份状态两个来源,以后谁加一个
`swap` 读者,读到的就是过期那份。

改成 `ArcSwapOption<SiteTable>`,并在 `Reload::new` 里把**每一个**监听口 `runtime.set` 成功之后才逐个
`store(None)` —— 顺序是有意的:在那之前 `load()` 的 `None` 分支还要靠它兜底,先放手就会留下「已清空但
还没绑定」的窗口。放手之后,启动那一代只剩发布出去的 runtime 代一个持有者。

**钉住它的单测** `the_listener_does_not_pin_the_start_up_table`:拿 `applier` 夹具起一份 runtime,
`Arc::strong_count(table.load())` 应当是 2(那一代 + 手上这一个引用)。**修前这里是 3**(多出来的就是
`swap` 自己那份),修后 2。

**跑了什么**:`cargo fmt --check` 干净;`cargo test --offline --locked` **422 passed**(基线 421,加的就是
上面那条);`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` **0 warning**;
Linux 容器 release 构建通过、`cargo test --offline --locked --bin orbweb -- --test-threads=1`
**426 passed**(基线 425)。真机行为冒烟:本地起实例后改静态文件再 `orbweb reload`,日志
`listener h2c: configuration 2 applied, 1 site(s)`,再请求读到的是改后的内容;停机全 runtime 正常退出。
客户端夹具 `clientsim/harness.sh` 用新二进制重跑 **66 passed / 0 failed**。

**没跑**:部署机(生产机,只读)。

## 6.129 `first_request` 的判据恢复:orbweb 给 h1 keepalive 留一个「这条连接服务过」的标记

`65686ff` 在 `process_new_http` 里加了 `first_request`,判据是 `session.take_connection_user_context().is_none()`
—— 而那个槽**只有** `ProxyHandler::persist_connection_context` 返回 `Some` 时才会被填。orbweb 没实现这个钩子
(默认 `None`),于是每条连接看起来都是「第一条请求」,`await_drop` 那一对分支只剩一条:被广播退役的连接一律
多付 `FIRST_REQUEST_SETTLE = 250 ms`。

补上钩子:返回一个不读值的标记 `ConnectionServed`,让 pingora 看见「这条 h1 连接服务过请求」。h2 不调这个
钩子(流不是连接),所以 h2 那一半仍然漏 —— 那是 pingora 的限制,不是省掉 h1 这一半的理由,keepalive 池本来就
在 h1 这一侧。

**影响比评审当初想的小,这一点先前已经实测过**(记在 TODO 第 6 条):停在 keepalive 上没在出请求的连接根本
不经过 `await_drop`(在 `read_request` 里被广播直接丢),所以这次改动的实际收益是「广播那一刻正好在复用连接上
发第 N 条请求」这一类不再多拿 250 ms 宽容,方向上对停机有利、对客户端略严。

**跑了什么**:`cargo fmt --check` 干净;`cargo test --offline --locked` **422 passed**;
`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` **0 warning**;Linux 容器
release 构建 + `cargo test --offline --locked --release --bin orbweb -- --test-threads=1` **426 passed**;
停机夹具 `tmp/shutdown_check.sh` **13 条全过** —— 闲着的 keepalive 停机 **0.05 s**,广播之后才到的第一个请求
照旧 200 且沉降窗口仍在(**0.22 s**,说明该宽容的那一半没被改坏),超 grace 的在途请求照旧被切;
客户端夹具 `clientsim/harness.sh` **66 passed / 0 failed**。

**没跑**:部署机(生产机,只读)。vendor 里那条 `only_a_first_request_outlives_the_shutdown_broadcast` 仍
是直接调 `await_drop(false)`,绕开判据本身 —— 走真实 duplex 流的测试还没补(见 TODO 第 6 条)。

## 6.130 请求头上限成了配置项:`server.max_request_header_size`,超限回 431 并留访问行

先前记下的缺口(6.126)是:边缘不收也不拒,**转发出去** —— 128 KB ~ 1 MiB 这一档由源站自己的上限拒,
客户端拿到 `502`(读起来是「后端坏了」,不是「你的头太大」),`fail_to_proxy` 还每请求刷一行 ERROR,
而每个后端都要重收同样的几百 KB。上限本身存在,但是 pingora 写死的常量(h1 `MAX_HEADER_SIZE = 1048575`、
h2 `DEFAULT_MAX_HEADER_LIST_SIZE = 64 KiB`),运营方调不动。

**形状**:`server.max_request_header_size`(字节数,默认 `1m` —— 正是 pingora 原先那个数,不写就不改行为),
在 `request_filter` 最前面判,ACME 挑战、站点查找、限速、回源都在它后面:能发这种头的请求,站点没什么可
决定的。数的是**线上形状**(`header_block_size`:请求行 + 每个 `Name: value\r\n` + 收尾空行),也就是 nginx
`client_header_buffer_size` 数的那个东西;h2 不数 HPACK 压缩后的字节,注释里写明「同一个数在 h2 上略宽」,
好过同一个数在两个协议上指两件事。超限回 **431**、访问行有记录、`upstream=-`。

**为什么要留 64 KiB 护栏**(`HEADER_PARSE_HEADROOM`):解析期被拒的请求**还没有请求**,pingora 只能回一个
裸 `400` 并且一行日志都不写 —— 一个看不见触发的上限等于没有上限。让解析器多读 64 KiB,请求就存在了,
状态码与访问行都由代理来给。护栏的代价是「正在读头的每条连接」多 64 KiB,与流量无关。
`check` 把可写范围卡在 `1k..=8m`,超过就报错而不是悄悄开一个没上限的监听口。

**vendor 改了什么**:只有 h1 那一侧需要 —— `HttpServerOptions.max_header_size: Option<usize>`
(`apps/mod.rs`)+ `HttpServerV1::set_max_header_size`(`v1/server.rs`,`None` 仍是 `MAX_HEADER_SIZE`)+
`new_stream` 里两条接线(首请求与复用请求各一处)。h2 **不用改**:`HttpProxy` 本来就有
`pub h2_options`,`main.rs` 拿 `default_h2_options()` 改掉 `max_header_list_size` 即可。

**实测**(默认 1m 那份实例,`tmp/hdrlimit_probe.sh`):h1 700 KiB 单头 → `502`(限内,转发出去了);
1 MiB 与 1 MiB+64 KiB 单头 → `431` 并留访问行;2 MiB → `400` 无访问行(超护栏)。头数量 254 个客户端头
(加 `Host` 共 255)通过、255 个 → `400`,仍是 pingora 的常量,没做成配置。h2 侧公告
`SETTINGS_MAX_HEADER_LIST_SIZE` = 限额 + 64 KiB:夹具 `16k` 时公告 **81920**,默认时公告 **1114112**
(改之前恒为 65536)。夹具里 `16k` 限额下:20 KB 与 40 KB 单头 → `431` + 访问行(h1 与 h2 各一发)、
`upstream=-`、不刷 ERROR。

**两处踩坑记下来**:① **curl/nghttp2 自己在 64 KiB 上就停止发送**(报 `(55) Failed sending data to the peer`),
所以「h2 上更大的头」用 curl 量不到 —— 量到的「没状态」是客户端不发了。给 `h2raw.py` 加了 `big-header`
scenario 与 `--header-bytes`,并让它把对端 SETTINGS 的公告值打出来(`settings=0x03=100,0x06=81920`),
公告值才是服务端那侧的证据;裸客户端要发超过 16 KiB 的 HEADERS 还得自己切 CONTINUATION,没做。
② 夹具里 `curl` 必须带 `"${RESOLVE[@]}"`,少了它 `h2.demo.local` 会走真 DNS,TLS 报错看起来像服务端坏了。

**跑了什么**:`cargo fmt --check` 干净;`cargo test --offline --locked` **424 passed**(新增
`the_header_limit_is_parsed_and_bounded`、`the_header_size_counts_the_block_as_it_arrives`);
`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 warning;
Linux 容器 release 构建 + `cargo test --offline --locked --release --bin orbweb -- --test-threads=1`
**428 passed**(基线 426);客户端夹具 `clientsim/harness.sh` 全量 **72 passed / 0 failed**(第 10 条从
5 条断言长到 9 条,新增的都在里面)。
**没跑**:部署机(生产机,只读)。

## 6.131 客户端撤走之后,上游那条链路到底什么时候断(实测 + 夹具补上游侧断言)

问题:不规矩的客户端(读到一半走、不读、上传走漏、隧道先关、源站还在算)会不会让源站那条链路
一直挂着?要求是「orbweb 关客户端连接的同时,对应的上游请求也终止」。

**结论:每种形状都实测到了终止,而且很快。**观测手段是源站自己报的行(`/drip`、`/big`、`/upload`
写失败即 `gone endpoint=… elapsed=… err=…`),以及新加的 `/think`:它装成「还在算」(睡 `secs` 秒
才回响应),期间每 0.2s 非阻塞探一次对端 —— 源站没在写的时候本来察觉不到对端走了,所以「客户端
走了上游有没有断」只有这一探测量得到(夹具里 `/stall` 那种睡 60s 的端点就量不到,它要到下一次写
才发现)。

夹具口径(`downstream_write_timeout: 2s`、上游 `read_timeout: 3s`):

| 客户端形状 | 上游终止于 |
| --- | --- |
| h1 读到响应一半 close | 0.31 s |
| h2 收到响应头就 RST_STREAM / 读到一半 RST | 0.31 / 0.32 s |
| h2 通告窗口=1 之后不补窗 | 2.04 s(= `downstream_write_timeout`) |
| h1 上传中途 RST(chunked) | 1.00 s(源站 `gone endpoint=/upload got=196608`) |
| Upgrade 隧道客户端先关 | 0.00 s(源站 `/ws` 回显循环同时结束) |
| **源站还在算**时 h1 客户端 1.0s 撤 | 1.02 s(`err="Downstream ConnectionClosed"`) |
| 同上但 h2 整条连接撤(裸客户端 ~2s 才 close) | 2.07 s |
| h2 双流撤一条 | 撤的 0.32 s 断,另一条跑完 6.30 s —— 没有过取消 |
| 连打三次半截 body 撤流 | 之后 9 发正常请求全 200,源站无解析错(脏连接没回池) |
| 开了缓存的 location,回填中撤流(0.3s / 3.7s 各一次) | 0.31 s,回填被放弃(第二发仍 `X-Cache: MISS`) |

代码为什么站得住:h1 的双向拷贝是 `tokio::try_join!`(`vendor/pingora-proxy/src/proxy_h1.rs:152`),
下游半所有客户端异常出口都是 `Err(e.into_down())`(`:607`)→ 上游半在当时的 await 点被丢弃,
`client_reuse=false` ⇒ 不 release、会话 drop、fd 关闭(`:178-190`、`lib.rs:485-493`)。h2 除同一
`try_join!` 外还有显式的 `client_body.send_reset(CANCEL)`(`proxy_h2.rs:343-353`)。脏连接有四道闸
(`client_reuse` → `respect_keepalive()` → `reuse()` 的 `body_complete()` → 还池时 peek),半截 body
的连接进不了池。`src/` 里没有任何显式取消上游的代码,全靠这两条隐式路径。

**唯一不理想的一格是黑洞读端**(客户端不读也不关):只要响应塞得进内核发送缓冲,每一次单独写都算
「没超时」,`downstream_write_timeout` 就**根本不触发**。两条平台都量过(第 22 条打印的观测值,
不是断言;夹具口径 `downstream_write_timeout: 2s`、响应 1.6 MB 滴流):

| 平台 | 会话 rt | 推给客户端的字节 | 源站何时结束 | 为什么 |
| --- | --- | --- | --- | --- |
| macOS(本机) | 12.53 s | 548864 | 12.57 s(被 `WriteTimedout` 切) | 回环发送缓冲 ~536 KB,填满后写才卡住,再等满 2s |
| Linux 容器 | 25.00 s | 1310720 | 25.25 s(客户端自己 close 才切) | `net.ipv4.tcp_wmem` 上限 **4 MB**,1.6 MB 全塞得下 → 写超时永不触发,期限只剩「客户端自己的耐心」 |

也就是说:**对小于发送缓冲的响应,`downstream_write_timeout` 不构成期限**。第 22 条因此只钉两边都
成立的那一半(客户端一走源站立刻被掐、不刷 ERROR、源站没滴完),平台相关的那一半打成观测值;
处置见 6.133。

夹具改动(`clientsim/`,不入库):`origin.py` 的 `gone/done/upgrade` 行一律带上 `target=`,否则同一
端点连打多发时分不清是哪一发;新增 `/think`;`harness.sh` 起手截断 `origin.log`(它是 append 写的,
不清就会被上一场的行骗到);`lib.sh` 新增 `origin_note/origin_of/wait_origin/origin_req/…`,并且源站
日志一律 `grep -a` —— 手工截断过的文件带 NUL,默认 grep 会当二进制一行不吐,断言会假失败。第 01/02/20
条补了上游侧断言,新增第 22 条(慢源站黑洞)与第 23 条(源站还在算时撤流)。

## 6.132 h2 撤流不再记 400,下游方向的错误不再挂后端的 Peer 上下文

6.131 顺手量出来的两个日志口径问题:

- 客户端把 h2 连接撤走,访问行记的是 **400**(`err="Downstream H2Error …"`),而 h1 同样情形记 **0**。
  客户端一个字节都没收到,400 读起来像「我们判定请求不合法并回了响应」。根因在
  `src/proxy.rs` 的 `fail_to_proxy`:下游方向只把 `WriteError`/`ReadError`/`ConnectionClosed` 归到 0,
  h2 的撤流是 `H2Error`(pingora 的 catch-all,真正的原因在 cause 链上,比如 TLS 的
  `unexpected eof while reading`),于是落进 `_ => 400`。改成 `H2Error => 0`:「什么都没发出去」就是
  0,和第 06 条钉住的 h1 撤流一致;真的 h2 帧违规在 `err=` 里仍是 `H2Error` + 原因,没被抹掉。
- `err="Downstream … context: Peer: addr: <后端>"` —— 方向写着客户端,文案里却挂着后端,读日志的人
  会去查后端的毛病。是 `error_while_proxy` 无条件 `more_context(format!("Peer: {}", peer))` 贴上去的
  (`src/proxy.rs:1516`),现在只在非下游方向贴。`backend=` 字段本来就写着同一个地址。

`docs/04` 的访问行字段表把两条口径写进 `status` 与 `err=` 两行。第 23 条用例钉住:h1/h2 撤流的访问行
状态都是 0,`err` 里不出现 `Peer:`。

**验证**(6.131 + 6.132 同一批):`cargo fmt --check` 干净;`cargo test --offline --locked` **424 passed**;
`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 warning;
`clientsim/harness.sh` 全量 macOS **95 passed / 0 failed**、Linux 容器(release 二进制)**95 passed / 0 failed**
(从 72 条断言长上来:第 01 条 4→8、第 02 条 5→7、第 20 条 5→7,新增第 22 条 6 条、第 23 条 10 条);
Linux 容器 `cargo test --offline --locked --release --bin orbweb -- --test-threads=1` **428 passed**。
容器里第一次跑夹具用的是**没重编的旧 release 二进制**,6 条失败全是它造成的 —— 跑夹具前先 `cargo build --release`。
**没跑**:部署机(生产机,只读)。

## 6.133 `location.min_send_rate`:往客户端写的宽限,以及「不做响应投递总期限」

6.131 留下的那一格(黑洞读端)要护栏。先按 nginx `limit_rate` 的口径找办法,读完实现之后**口径改了**:
键名留着,语义按 pingora 的实际行为写文档,并**决定不做总期限**。

实现三处:`LocationConfig.min_send_rate`(`src/config.rs:909`,字节大小,`0` = 不限)→
`router::Location.min_send_rate`(`src/router.rs:53` 解析,`usize::try_from(..).unwrap_or(usize::MAX)`)→
`request_filter` 每请求下发 `session.as_downstream_mut().set_min_send_rate(..)`(`src/proxy.rs:812`,
放在静态分支之前,静态响应也归它管)。h1 的会话对象每次 keepalive 复用都是新建的
(`vendor/pingora-core/src/apps/mod.rs` 的 `new_stream` 循环里 `ServerSession::new_http1(stream)`),
所以这个每请求下发不会把上一条请求的速率漏到下一条。**vendor 零改动。**

**它不是 nginx 的 `limit_rate`。** pingora 的 `write_timeout(buf_len)` 算的是
`max(buf_len, rate)/rate` 秒(下限 1s),而 `IdleWriter` 在每一次有进展的写之后 `progress()` →
`restart(limit)` 把预算整个重置(`protocols/http/idle_write.rs`)—— 于是它是「单次写最多卡这么久」,
不是 nginx 那种按整条响应累计 `已发字节/速率` 的期限。h2 那边 `set_min_send_rate` 是 noop,但 h2 有
流控,写立刻停住(6.131 实测 2.04 s),本来就不需要。

实测(夹具新增第 24 条:`/driprate` 位置配 `min_send_rate: 256k`,6.4 MB 滴流 + 黑洞读端 `--hold 40`):

| 平台 | 会话 rt | 源站 | 说明 |
| --- | --- | --- | --- |
| macOS 本机 | 2.612 s | 2.63 s 被掐 | 回环缓冲 ~536 KB 很快填满,之后卡写 1s 就断 |
| Linux 容器 | 8.884 s | 8.89 s 被掐 | 4 MB 发送缓冲先吃掉 ~4 MB(滴流 ~400 KB/s ≈ 8s),再卡写 1s |

对照第 22 条(同一黑洞形状、1.6 MB、**没**限速):macOS 12.53 s、Linux 25.005 s(客户端自己 close 才断)。
两边都是代理自己收场,源站同时终止 —— 但要看清它管不到的那一半:**响应塞得进发送缓冲时一次写都不卡住,
任何「卡写」期限都不会触发**,那一段的期限只剩客户端自己的耐心。

**已定:不做 `downstream_response_deadline`(响应投递总期限)。** 它能把黑洞压成一个确定的数,
代价是同样砍掉「慢但合法」的大下载,nginx 刻意只有 per-write `send_timeout` 与 `limit_rate`。真要收紧:
调小 `server.downstream_write_timeout`,或把大文件挂在设了 `min_send_rate` 的 location 上。口径写进
docs/04 的「往客户端写:慢客户端与黑洞读端」,docs/03 的键表写明它与 nginx 不同名同义的风险,TODO 记下
这个决定;夹具第 22 条(无护栏的现状)与第 24 条(护栏管得到的那一段)一起钉住,以后谁改了口径会红。

**验证**:`cargo fmt --check` 干净;`cargo test --offline --locked` **425 passed**(新增
`router::tests::a_locations_send_rate_is_parsed_as_bytes_per_second`:解析 `256k`、缺省与 `0` 都是不限、
坏值报出 location 与键名);`cargo clippy --offline --locked --all-targets --all-features -- -D warnings`
0 warning;夹具 macOS 与 Linux 容器全量各一遍(数字见下条提交说明)。**没跑**:部署机(生产机,只读)。

## 6.134 请求头字段个数成了配置项:`server.max_request_headers`,超限回 431 并留访问行

6.130 把字节上限做成了配置,个数上限还写死在 vendored pingora(`MAX_HEADERS = 256`),而且答的是
解析器的 `400` 且**没有访问行** —— 同一件事的两种口径。这一条补齐:

- **默认 256 = 解析器的槽位数,不改边界**。先量了边界到底在哪:vendored 解析器给 httparse 256 格,
  实测 256 个字段解析得出、257 个解析不出(不是「留一格看块尾」)。所以默认值取 256,写与不写
  客户端能发的字段数一样,变的只有**由谁答** —— 边缘的 431 + 访问行,而不是解析器的 400 + 沉默。
- **护栏 `HEADER_COUNT_HEADROOM = 64`**,与字节那条(`HEADER_PARSE_HEADROOM`)同一笔交易:解析器多读
  64 格,超限那一发才活得到 `request_filter`。夹具实测(限额 100 ⇒ 护栏 164):101 与 160 个字段
  都是 **431 + 访问行 + `upstream=-`**,165 个起才是解析器的 **400 且没有访问行**。
- **计数在 `HeaderMap` 上**(`src/proxy.rs` 的 `request_filter`,紧跟字节那条):`Host:` 算一格、同名
  重复各算一格 —— 客户端能拿来堆数量的正是格数而不是名字数。边界在 `>` 上,正好等于限额要能过
  (夹具钉了 90/100/101 三档)。h2 也走同一条:协议层限的是解码后的字节数,不限个数。
- **vendor 改动**:`HttpServerOptions.max_request_headers` → `HttpServerV1::set_max_header_count`
  (`apps/mod.rs` 两处 h1 接线,与 `set_max_header_size` 并排)。解析器那里槽位数组按
  `MAX_INLINE_HEADERS = MAX_HEADERS + 64 = 320` 开在帧上、**按请求的格数切片**;超过 320 才改走堆上
  数组(每格 ~40 B,配置上限因此封在 4096)。切片这一步是量出来的:第一版把整个 320 格数组交给
  httparse,于是限额以下 220 格内的请求全都解析得出,夹具第 25 条一开始 200 个字段也回 431 —— 那
  等于护栏有 220 格,不是 64。
- 配置校验:`0` → error(`0` 会连带 `Host` 的请求都拒),`> 4096` → error(槽位预算)。

**验证**:`cargo fmt --check` 干净;`cargo test --offline --locked` **426 passed**(新增
`the_header_count_limit_is_parsed_and_bounded`);`cargo clippy --offline --locked --all-targets
--all-features -- -D warnings` 0 warning;夹具新增第 25 条 10 条断言(90/100/101/160/165 + 无访问行 +
h2 120 个字段两格 + 不刷 ERROR),全量 macOS **111 passed / 0 failed**(从 101 长上来);Linux 容器
release 构建 + `cargo test --offline --locked --release --bin orbweb -- --test-threads=1`
**430 passed**(基线 429)、夹具全量 **111 passed / 0 failed**。**没跑**:部署机(生产机,只读)。

## 6.135 部署机升到 `e0d8cae`:走 `systemctl restart`,不是 fd 交接

生产机停在 `c21b435`,一次提上去 45 个提交。路径与两处口径:

- **源码怎么过去**:部署机上 root 没有 GitHub 凭据(`git fetch` 报 access rights),所以本机
  `git bundle create … c21b435..main`(530 KB)拷过去,`git fetch <bundle> main` + `git merge --ff-only`。
- **`web/dist` 必须一起过去**:`ui` 是默认特性,`build.rs` 要求 `web/dist` 非空。部署机有 node/pnpm
  但没有 `node_modules`,所以前端在**本机** `pnpm build` 之后 rsync 过去,再在部署机上
  `cargo build --release --locked --offline`(5m39s,产物 27,891,712 字节)。
- **为什么不是 `--upgrade`**:这台机上 `orbweb.socket` 是 active + enabled,监听口握在 systemd 手里,
  而 `--upgrade` 在 socket unit 活跃时不可用(`deploy/orbweb.socket` 的说明)。反过来,`systemctl restart`
  因为监听口不松手,不会开出「端口空了」那一档 —— 这正是装 socket unit 的理由。
- **换件顺序**:`orbweb check` 用新件跑现网配置(9 站点 / 4 upstream / 2 监听口,valid)→ 旧件备份成
  `orbweb.prev-<时间戳>` → `install -m 0755` 到 `/usr/local/bin/orbweb` → `systemctl restart`。回滚要把
  备份**装回同名路径**再重启:接棒进程认的是 `/proc/<pid>/exe` 的文件名,拿备份名启动会被判成不同程序。

**实测**:公网探针 5 条各 200 次采样,横跨重启前后,全部落在期望码上(301 / 404 / 200 / 200 / 000),
**没有一条 000,没有一条 5xx**;`p443` 与 `pui` 在交接那一秒各有一条采样超过 1 s(那一格没出数,不
是失败)。重启后 journald 里 warn 以上只有已知的 `audit logging is fail-open` 一条加 4 条公网 TLS
握手失败(扫描噪声);访问行照常落盘,字段是新的 `listener= site= location= upstream=`。

## 6.136 现网配上两个新限制:`max_request_headers: 128`、静态 location `min_send_rate: 32k`

两个键都做成配置之后,部署机上的现网配置也配上了。定值靠的是这台机自己的历史访问行,不是拍的:

- **`min_send_rate: 32k` 的依据**:全部日志(含轮转掉的 `.gz`)17,010 条响应里,≥256 KiB 的有 **309 条**
  (最大 10.85 MiB —— `book` 站 262 条、管理页 30 条、`manju` 14 条、`rust-ws` 3 条),这一档的有效速率
  p1 = 206 KiB/s、单条最慢 **137 KiB/s**(475 KiB / 3.463 s),**低于 32 KiB/s 的一条都没有**。所以 32k 在
  整段历史里误伤 0 条,而真卡住的写 1 s 就断,不用等 `downstream_write_timeout` 的 60 s。
- **贴在哪**:5 个静态 location(`rust-doc` / `book` / `manju` / `rust-ws` / `backrun` 的 `path: /`)。反代
  location(`manju /v1/`、`rust-ws /api/*`、`orbweb-ui /`)不贴:那几条走 WS 与小帧长响应,单次写下限
  有 1 s 的地板,给管理面加失败模式不值。
- **`max_request_headers: 128` 的依据弱一档,写清**:字段个数拿不到真实样本 —— 明文口 tcpdump 75 s 抓到
  **0 条**请求,访问行的 `recv=` 对 GET/HEAD 是 0,数不出头块大小。所以按口径留余量:两个业务域名在
  Cloudflare 后面(前置会追加约 10 格),浏览器带扩展最坏约 50 格,128 是它的 2.5 倍,同时正好是解析器
  槽位数 256 的一半。
- **生效与回滚**:`max_request_headers` 要正常重启,就和 `min_send_rate` 一起一次重启收口。改前
  `orbweb check` valid(9 站点 / 4 upstream / 2 监听口),配置备份成 `*.pre-limits-<时间戳>`。

**现网实测**:字段总数 128 → `200`,129 → **`431`**,133 与 188 → `431`(护栏 128+64=192),193 起 →
`400`;大文件照常 —— 2,501,887 字节的 `searchindex.js` 用 0.164 s 发完(15.3 MB/s,`200`),32k 没碰它;
重启期间公网探针 5 条各 260 次采样全在期望码(301/404/200/200/000),0 条 000、0 条 5xx。
顺带量到一条口径并补进 docs/03 与 docs/04:**两条上限的 431 访问行落全局 `access.log`**
(`site=- location=- upstream=- attempts=0`),站点自己的日志里 `431` 是 0 条 —— 拒发生在选站之前。

**没跑**:被 `min_send_rate` 真掐断那一发没在现网复现(现网没有慢读端的大响应可打);黑洞读端与慢读端
的行为在夹具第 02 / 03 条里钉着。

## 6.137 夹具第 26 条钉住「兜底只由 host 产生」,并把部署机 23,098 条兜底拆开

**夹具新增 `clientsim/cases/26-catchall-only-by-host.sh`(19 条断言,macOS 全绿)**,源站加了一个
`/boom` 端点(固定回 500)当靶子。钉的是:已配置的名字 + 服务回 404 / 回 500 → 访问行仍是
`site=edge-h1 upstream=origin backend=127.0.0.1:18811`(`500` 那一发也不改归属);明文口没有兜底站点时
未配置的名字直接 404 且 `site=-`;**TLS 口上未配置的名字死在握手,日志里零条**(比兜底更瞎,现网 apex
打 443 就是这个形状);握手成功但 Host 不认识才轮到 `default_site` 接;同一站点换一条 location(静态
缺文件)也不改归属;全程 0 条 ERROR。

**部署机兜底为什么这么多(23,098 条,含轮转)**:按来源(能解析到连接地址的 15,018 条)——

| 来源 | 条数 | 占比 |
| --- | --- | --- |
| 其它公网(扫描器 / 直连 IP) | 11,279 | 75% |
| 本机公网出口(探针与手工边界用例) | 3,216 | 21% |
| 本机回环(夹具) | 523 | 3% |
| Cloudflare 段 | **0** | 0% |

另有 **8,080** 条是 12-26 之前旧格式的行(时间戳不在行首,`logging.rs` 改成时间戳先行之前落的),
形状同样是直连 IP 的探测,没进上面这个百分比。609 个不同地址,最大一家独占 **4,366** 条(单一地址,
全打在 80 口),路径是 `/modules/contrib/sendgrid_mail/…`、
`/admin/config?cmd=cat%20/root/%2eaws/credentials`、`/__nextjs_action` 这一套。按路径:同一个畸形路径
`/(X(A))/:%E2%80%9D,1)%E2%80%A8%23If%20P=` 就有 **5,035** 条(22%),根路径 `/` 4,153 条,自家边界用例
240 条(`/aaaa…` 与 `/%20HTTP/9.9%20/` 各 120),其余是 `/favicon.ico` 92、`/robots.txt` 38、`/.env` 33、
`/admin/config.php` 27、`/.git/config` 18。按天:12-26 只有 148,12-27 起 4,324 / 2,730 / 5,326 / 2,009,
12-31 到统计时点 481。

结论:**兜底不是真实访客走错了路**。经前置进来的 Host 都是已配置的名字(CF 段 0 条),兜底里 75% 是
公网扫描器直接拿 IP 或随便一个域名打这台机的 80/443,24% 是我自己这两天的测试。而这堆行现在只能按
「地址 + UA + 路径」猜 —— 这正是 `TODO.md:295` 要加 `host=` 的理由;`unknown_host_action` 与按 IP 的
`limits.rate` 能把这 75% 的噪声从访问日志里挪走(见 `TODO.md:300`)。

**没跑**:夹具第 26 条没在 Linux 容器复跑(纯路由断言,无平台相关分支);部署机上没跑夹具。

## 6.138 兜底那一发现在说得出「谁要的、哪一发、该不该我们答」:`host=`、`rid=`、`unknown_host_action`、握手行带 SNI

接着 6.137 的拆解往下做 —— 那 23,098 条兜底行当时只能按「连接地址 + UA + 路径」猜。四件事一起落地,
都只碰 host 这一层与边缘自己作答的那批响应。

**访问行加 `host=`**(代码上一轮写的,本轮才验)。`AccessFields.host` 取 `host_of()` 的原样串(h2 没有
`Host` 时退绝对 URI 的 authority),`trim` 后为空记 `-`,按 `MAX_LOG_HOST_BYTES = 253` 在字符边界截断;
text 贴在 `listener=` 之后 `site=` 之前,JSON 同位置加 `host` 键。取值点在 `logging` 钩子里与 `client` 同处,
所以**选站之前被拒的那一发(431)也带 host** —— 夹具第 25 条钉的就是这一格。**偏离原方案:不折叠大小写、
不去端口**(要的是客户端原始域名),`sort | uniq -c` 之前得先 `tr A-Z a-z` 才能并组。

**值里的空格写成 `\x20`**(实测出来的:`Host: a b` 是合法报文,原样落到 `host=a b` 会把这一行后面每一格
都往后挪一位,`awk '{print $9}'` 与 `cut -d' ' -f…` 一起读错列)。`push_kv_oneshot` 只给两个可能带空格的格子
用 —— `host=`(对端写的)与 `location=`(配置里 `path: /sub dir/` 写得出来),其余格子走原来的 `push_kv`。
JSON 那边空格本来就在引号里,不受影响。

**`server.unknown_host_action` = `default_site` | `reject` | `redirect_https`**(默认 `default_site`,即现状)。
判据是 `SiteTable::find` 改成 `find_match` 之后多回来的 `NameMatch`:exact/wildcard/regex 命中是 `Named`,
`*` 与 `default_site` 接走的是 `Default` —— 只有 `Default`(以及本口根本没兜底的 `None`)才走这一档,所以
「站点选定之后服务回 404/500」绝不会被它碰到。动作挂在 `SiteTable` 上而不是服务对象上,因此 **reload 就生效**。
`redirect_https` 靠新加的 `HostClaims`(每张表各建一份,因为问题本身依赖「谁在问」):名字在本服务的其它监听口
上被认领过、**且那些口全是 TLS** 才回 `301 https://$host$request_uri`;在明文口也服务、根本没被认领、请求本来
就在 TLS 上,三种都退回 `default_site`;正则 `server_names` 也算认领。**偏离 TODO 原文的 kebab 写法**:取值取
snake_case,与仓库里所有枚举一致(`least_conn`、`auto_tls`、站点的 `redirect_https`),写 kebab 会被 serde 当场
拒掉(单测把「拼错要报错、报错里列得出三个取值」钉住)。

**未知名字的 404 正文点名送来的串**:`no site serves host=<客户端送的串>`(原来是 pingora 的通用错误页,
`Content-Length: 0`)。这个名字是对端自己写的,回给他不算泄露;`printable_host` 做与日志同一套清洗
(trim、253 封顶、控制字符换 `?`、空成 `-`),免得一发请求在正文里写出第二行。

**请求号 `rid=`**:进程内单调计数经 splitmix64 打散再混进 pid(升级期间新老进程写同一份访问日志,不会撞)。
访问行每发都写 `rid=<16 位十六进制>`(text 贴在 `key=value` 尾巴最前,JSON 是 `time` 之后的第二个键,
22 → 23 键);**orbweb 自己作答的响应**同值写进 `X-Orbweb-Request-Id`(四个出口 + `respond_no_site`),
透传的上游响应与静态文件字节不带 —— 那些不是我们写的响应,而名字故意不叫通用的 `X-Request-Id`,后端自己写的那个不顶掉。

**握手失败行带 SNI**:`vendor/pingora-core` 的 `handshake` / `handshake_with_callback` 三处错误文本在句尾追加
`(sni <名>)` / `(no sni)`。位置是刻意选的:分相位那半句(`before|after the certificate callback`)是错误窗口的
分组键(`services/listening.rs:297` 按 `contains` 判),一个字都不能动;名字对端自报,所以非可打印字节换 `?`、
253 封顶。`src/tls.rs` 的 `EOF_BEFORE` / `EOF_AFTER` 两条常量跟着改。

**验证**:`cargo fmt --check` 干净;`cargo test --offline --locked` **434 passed / 0 failed**(本轮新增 7 条:
rid 两种格式、`unknown_host_action` 三值与拼错、`find_match` 的 Named/Default 与 `claimed_elsewhere` 三态、
`*` 也算兜底、回显 Host 的清洗、号不重复、空格不改变列数);`cargo clippy --all-targets --all-features
-- -D warnings` 0 warning(顺带删掉因此变成 dead code 的 `SiteTable::find`,调用点全迁到 `find_match`)。
夹具 macOS 全量 **149 passed / 0 failed**(从 130 长上来:第 25 条 +1「431 也记着送来的名字」、第 26 条 +7
(三条 `host=` + 超长 Host 截到 253 且只占一个物理行 + 空格写成 `\x20` 且不改变列数)、新增第 27 条 11 条)。
第 27 条按 `UNKNOWN_HOST_ACTION` 分档各跑一遍:`default_site` 11、`reject` 12、`redirect_https` 12,全绿 ——
301 的 `location` 是 `https://h2.demo.local/…`(Host 写成 `H2.Demo.Local:18801` 也跳这个,`$host` 是归一化后的
串),`reject` 下 TLS 口上明文口的名字不再被 `edge-tls` 接走(`site=-`、正文点名 `demo.local`)。
Linux 容器(release 二进制)`cargo test --locked --release` **438 passed / 0 failed**、夹具全量
**149 passed / 0 failed**。

**没跑**:部署机(生产,只读)—— 升级之后要在现网确认兜底行里出现 `host=` 与 `rid=`。

## 6.139 评审整改:流式日志的阈值先筛后裁、停机预算向上取整、reload 认得头上限与 ai 密钥

两路评审(配置口径一路、传输与 vendored pingora 一路)对着提交区间逐条核下来,能落地的九条一起落地。

**`/logs/stream` 的 `level=` 先按 `tail` 裁再筛**(`src/admin.rs`):首屏只给「最新 `tail` 行里恰好剩下的那几条」,
而 `dropped` 是 0,连 `gap` 都不发 —— 页面看着就像「这台机器只出过 2 条 warn」。改成走 `GET /logs` 早已采用的
同一条路径:有阈值就读满环(`live::CAPACITY`)、先筛、再裁。裁是**按 kind 各 `tail` 条** —— 这一条是
`tmp/logs_check.sh` 逼出来的:合并后一刀切会让 `kind=both&tail=5` 被繁忙的错误日志挤成零条访问行。两处共用
`kept_lines`,顺序与 per-kind 都只有一份写法。

**亚秒的停机预算以前会把自己关掉**(`src/main.rs`):pingora 收的单位是整秒,`grace_period: 500ms` 与
`shutdown_drain: 500ms` 经 `.as_secs()` 截断成 `0`,而 `0` 在 pingora 是「跳过等待」—— 跟运维明确写 `0`
是同一个值,于是「等半秒」这个设置把自己关掉了。改 `whole_seconds` 向上取整(`0` 仍是「不等」的唯一写法,
整秒不拉长),两条 rustdoc 补上「按整秒向上取整生效」。

**两个头上限不在结构指纹里**(`src/reload.rs` 的 `structural_parts`):`server.max_request_header_size` 与
`max_request_headers` 是建服务时读进每个监听口的(`src/main.rs:761`、`:796`),改它却报「无结构变化」而走优雅
路径 —— 旧监听口带着旧上限继续服务新配置,4 MiB 改成 64 KiB 等于没改。补进那个「建服务时读一次」的嵌套元组。

**`ai_proxy` 缺 `api_key_env` 的配置能过预检**:启动时 `src/main.rs:286` 会拒,`POST /check` 的 `check_candidate`
与实际 reload 的 `apply_candidate_locked` 两条路都不查 —— 预检点头之后老 worker 被停掉,站点从此每发请求 502。
三处一起查同一条 `Config::ai_key_env_missing`。

**下游写超时记 400 并且再写一次**(`src/proxy.rs` 的 `fail_to_proxy`):`vendor/pingora-core` 的
`v1/server.rs:759` 把响应头的写超时 `into_down()`,它落到下游分支的 `_ => 400` —— 请求本身没有任何不对,400
还计进站点的 4xx 桶;而 `code > 0` 那次补发会对着刚证明不读的对端把写超时再耗满一遍。改成与读超时同档 408,
写超时不补发(状态照记,字不写)。

**h2 的头列表上限连带抬高了字段数上限**(`src/main.rs:825`,本轮只把口径写进注释,不改行为):h2 每字段记账
`name + value + 32`,所以 `max_header_list_size(parse_cap)` 同时就是 h2 的**字段数**上限 —— 默认策略下约 3.4 万,
对 h1 的 320 个解析槽位;`request_filter` 的 431 在 h2 是「先把 map 建好再拒」。要收紧就调
`server.max_request_header_size`(字节),它同时管住两件事。

**`configdocs` 收了非字段表**(`src/configdocs.rs` 的 `collect_entries`):docs/03 的「`0` 与「不写」」首列写得
像键名,列却是「不写 / `0`」,类型/默认/校验/生效四列一个都认不出来 → 每个键多一行四列全空的条目,左侧索引
多一个跳到空行的入口。四列全认不出来就跳过这张表;索引测试加断言「不许出现四列全空的条目」(实测把门去掉
它就失败)。

**注释与示例的三处假话**:vendor `peer_may_receive` 的安全论证说 `peer_may_send` 会拒 uid 0(实际那一格是**放行**,
拦它的是 0600 文件权限 —— 照注释去「补」这道拒绝就会弄坏 root → 服务账号的交接);`ai_upstream_name` 说改
`base_url` 就换名(只有**主机**换,scheme 与端口不换上游组);`conf/full-example.yaml` 的 `dns_command: /bin/sh`
说清它是「占位、什么都不做」—— 换成别的绝对路径会被「实例自身要过校验」那条测试拒掉,所以这里只能填本机
真实存在的程序。

**验证**:`cargo fmt --check` 干净;`cargo test --offline --locked` **437 passed / 0 failed**(新增 3 条:阈值
先筛后裁、per-kind tail、亚秒预算向上取整);`cargo clippy --all-targets --all-features -- -D warnings`
0 warning。夹具(macOS):`tmp/logs_check.sh` **105 passed / 0 failed**(改前 104/1 —— per-kind 那条就是它逼
出来的)、`tmp/shutdown_check.sh` **13 passed / 0 failed**、`tmp/watch_check.sh` **32 passed / 0 failed**。
`tmp/watch_check.sh` 里「未声明的 host 是 404」原本期望空正文,那是 6.138 之前的写法(现在 404 的正文点名
送来的 host),已改成量状态码 + 量正文两句 —— 夹具在 `tmp/`,不入库。

**没跑**:`tmp/` 其余夹具与真机(部署机、x86 测试机)。

## 6.140 部署机升到 `33f1fb2`:访问行的 `host=`/`rid=` 上现网,`systemctl restart` 0.47 s

现网从 `e0d8cae` 一次提上去 11 个提交(`c7dd1df` 的 `host=`/`rid=`/`unknown_host_action`/握手 SNI、`88e281b` 的空格转义、`29b66e2` 的评审整改,加上 WORKLOG/TODO 与 AGENTS.md 的文档改动)。

- **源码怎么过去**:还是 bundle —— `git bundle create … e0d8cae..main`(61 KB)拷过去,`git fetch <bundle> main` + `git merge --ff-only`,落地 `HEAD=33f1fb2`。`web/` 与 `deploy/` 自 `e0d8cae` 起一行没动,所以前端不重编、unit 不动。
- **编译**:部署机上 `cargo build --release --locked --offline` **6m06s**,产物 27,925,872 字节,`sha1 = ceffd129…`。
- **换件**:`orbweb check` 用新件跑现网配置 —— 9 站点 / 4 upstream / 2 监听口 valid,警告只剩已知的 `audit logging is fail-open` 一条 → 旧件备份成 `orbweb.prev-20261231-0253` → `install -m 0755` → `systemctl restart`(**0.47 s**,socket activation 在场所以两口全程没人松手)。换完 `MainPID` = 3497566,`/proc/<pid>/exe` 的 sha1 就是新件那个,`pgrep -xc orbweb` = 1,80/443/18080 同一个 pid。
- **公网探针**(`tmp/deploy_probe.sh`,五条并行、每条 140 次采样、横跨重启前后):`p80host` 301 **140/140**、`p80ip` 404 **140/140**、`p443` 200 **140/140**、`pui`(经 443 反代回环管理口的 `/healthz`)200 **140/140**、`p18080` 000 **140/140**(管理口收在回环,公网就该连不上)。**没有一条 000,没有一条 5xx,没有一条落在期望码之外。**
- **现网核对第一件(兜底行要认得出是谁要的)**:回环上打一发 `Host: probe-host-check.example` → `404` + `X-Orbweb-Request-Id: 12e8ab2bac1c21fd`,访问行是
  `… "GET / HTTP/1.1" 404 0 "-" "curl/8.5.0" rid=12e8ab2bac1c21fd listener=web host=probe-host-check.example site=catchall location=/ …`
  —— `rid=`、`host=`、`site=catchall` 同在一行,响应头也带了同一个号。同一时刻的扫描器行也读得出名字了(`host=<直连公网地址>` 与 `host=<真域名>` 从此分得开,这正是 6.137 那 23,098 条兜底行分不开的那一格)。**注**:这一发的正文是空的(`Content-Length: 0`),因为现网走的是默认的 `unknown_host_action: default_site` —— 兜底站点自己答 404;`no site serves host=…` 那句正文只在 `reject` 或本口没有兜底站点时出现(6.138 的夹具量的就是后者)。
- **journald**:重启之后 warn 以上只有已知的 `audit logging is fail-open` 一条,没有新面孔。
- **没跑**:本轮第二件现网核对 —— 改 `max_request_header_size` / `max_request_headers` 现在会被 reload **点名拒绝**(6.139 新加进结构指纹的那两键)。它要在现网写一次配置才验得到,已记进 TODO 的待办,没验之前这条只算「代码里成立、单测与夹具成立」。

## 6.141 文档折叠:旧历史只留短说明,已完成的内容归进 `docs/11-roadmap.md`

`TODO.md` 491 行、`WORKLOG.md` 3909 行,里面三分之二是当年逐条的「发现 / 修法 / 复验」表 —— 待决策表与里程碑被埋到十几屏之下。这轮只做整理,不改代码。

- **WORKLOG**:6.1–6.119 折成短条目(每节留标题原文 + 一两句「改了什么 / 复验到多少」,表格与逐步操作删掉),**6.120 起逐字保留**;节号与标题一律没动,所以设计文档里的「见 6.x」仍然指得到(改前改后都是 140 个小节标题,尾部 6.120+ 逐字比对相同)。3909 → 1251 行。折叠是脚本做的,只做删除与按句号截断,不重写数字。
- **TODO**:已完成的能力清单(原第 1、2、3、4、5、6、8 节的勾选与逐条说明)与 M1/M2 的验证记录、第 1 轮审查表、M2 集成期的两张表 → 归进 [docs/11-roadmap.md](docs/11-roadmap.md) 新增的「已交付清单(按里程碑)」;TODO 只留**待办 / 待决策 / 里程碑 / 环境备注**四样,491 → 181 行。M1 那三条「已知限制」不再重复(两条已过去,一条已在 docs/11 的表里)。
- **顺手清掉的假话**:`docs/14` 的标题还写着「(规划)」而正文第一行是「状态:已实现」,「最简配置草案」还写着「不是可运行的现有配置」;`docs/README` 的 14 那一行同样说「仍未实现」—— 都按 2026-12-31 的事实改对。docs/11 的验证方案里几个过期项数改到实测值(单元 382 → **437**、watch 31 → **32**、acme 40 → **66**),里程碑表里指向 TODO 旧节号的「见 1.1 / 见 2.1 / 见 5.1」改成指 docs/11,M5 那一行还写着已删掉的 `viewer` 只读角色也一并改掉。
- **口径冲突记下来**:AGENTS.md 第 9 条现在说「新写一套要给别人跑的夹具必须同时加 `!tmp/…` 白名单」,而 `.gitignore` 只有 `/tmp/*`、没有任何白名单,`clientsim/` 也整目录不入库 —— 这条已列进 TODO 的待办,要么补白名单要么把口径改回去,不能留着对不上。
- **验证**:纯文档改动,没跑代码检查(代码一行没动);改完扫过一遍指向旧 TODO 节号的引用(`grep -rn 'TODO\.md 第 [0-9] 节\|见 1\.1\|见 2\.1\|见 5\.1'`),剩下的三处里两处已改,第三处「出处是 TODO.md 的「待决策」表」指向的表还在,是对的。

## 6.142 夹具入库(补 `!tmp/…` 白名单)与脱敏;`GET /sites` 的 `live` 改成按文件判定

口径由用户拍板:常用的夹具脚本入库,中间产物与旧版本不入库。顺带把 `tmp/m3_check.sh` 从 230 passed / 46 failed 修回全绿 —— 那 46 条里有一条是真 bug。

- **入库清单**:`.gitignore` 从「`/tmp/*` 全挡 + 没有白名单」改成「`/tmp/*` + 逐条 `!tmp/…`」,放出 **69 个文件**:18 个 `*_check.sh` / `*_check.py`、它们调用的桩件与基准脚本(`echo.py`、`ws_client.py`、`ws_echo.py`、`logs_slow.py`、`proxy_profile.sh`、`x_alloc.sh`、`x_cost.sh`、`bench_linux.sh`)、四个留作回归的探针(`hdrlimit_probe.sh`、`handover8.sh`、`aie2e.sh`、`deploy_probe.sh`)、`m3_check.sh` 的开跑基线(`m3.yaml` + `m3.d/10-site.yaml`),`clientsim/` 整目录放出、只有 `.state/`(现签的 CA 与叶子、访问日志、进程日志、跑出来的配置)不入库。一次性调试探针(`cancelprobe.sh`、`goneprobe.sh`、`h2chain.sh`、`h2uprobe.sh`、`abprobe2.sh`、`statusrepro.sh`、`aifail.sh`)与全部产物(脚本自己写的 yaml、`*.last-good/`、`*.d/`、日志、`.out`、`.png`、htpasswd、生成的 web 根与证书)留在本机。
- **脱敏(AGENTS.md 第 8 条)**:10 处本机绝对路径改成仓库相对路径 —— 这里有一条口径要记住:`access_log.file`、`basic_auth.file`、`locations[].root/alias`、`tls.cert/key`、`ca_file`、`include`、`mime_types` 按**配置文件所在目录**解析(`config.rs::absolutize_against` / `absolutize`),所以 `tmp/fcache.yaml` 里写 `root: fcache-web` 就落在 `tmp/fcache-web`;而 `server.error_log` 与 `server.cache.dir` **不走**这条规则,按 CWD 算,所以那里写 `tmp/…`。`deploy_probe.sh` 的公网地址从默认值改成 `IP=${IP:?…}`,不给就不跑。
- **一次自伤与恢复**:清理调试残留时误删了 `tmp/m3.yaml` 与 `tmp/m3.d/` —— 它们是 `m3_check.sh` 每次开跑要 `cp` 的**手写基线**,不入库、也没有备份。从 `tmp/m3-live.yaml.last-good/generation-73782-19/{0,1}`(那是上一轮跑到第 18/19 代时留下的快照)复原,再剔掉快照里夹具自己写进去的三处:`app-a` 被改成的 `19102`(基线是 `19101`,断言 `proxy serves the baseline site` 要 `a1`)、追加的 `two` 站点(断言 `POST /check did not touch the file` 要求基线里没有 `two.test`)、片段末尾的 `# waiting for a reload` 与 `flowy` 站点;`one` 那一块补了一行注释,因为断言要求第一次 `PUT /sites/one` 是真改动(同文重写才算得出「不花版本」)。这两份基线现在进了白名单,不会再丢第二次。
- **真 bug:`live` 按整配置判定**。`GET /sites` 的 `"live": defined.is_some() && !pending` 用的是 `ConfigSnapshot::pending`(整配置一份布尔),于是就地改一个 fragment 会让**所有**站点报 `live: false`,与 docs/07 写的「有人改了 fragment 还没应用 → **那几行** `live: false`」相反。手工复现两行就够:起 `tmp/m3-live.yaml`,往 `tmp/m3-live.d/10-site.yaml` 追加一行注释 → `one`、`gone`、`frag` 三条一起 `false`。改法:`ConfigSnapshot` 加 `pending_files`(与 `pending` 同一次字节比较里挑出是哪几份;`fallback` 那种「进程手上有一次没应用」的编辑没有可归咎的文件,此时每份都算),`live` 只看定义该站点的那一份在不在里面。单测 `a_pending_edit_names_the_file_that_carries_it` 钉住:改片段之后 `pending_files == [conf.d/10-site.yaml]`,入口文件不在其中。
- **两条夹具自己的错**:①限流那一节把 127.0.0.1 的失败预算打满(它自己的断言就是「一分钟内第十一次错口令 429」「窗口没走完之前对的密码也等着」),而 `/login` 与直接 Bearer 共用同一份预算(docs/07「会话与 CSRF」),下面每一节都还要用 Bearer 调用 → 整节 429;跑得快的时候尤其明显(整套 20 秒内跑完,窗口根本来不及过期)。修法是在那一节末尾轮询等窗口过去(最多 70 秒,窗口已过就立刻走)。②两条过期断言:unix 管理口那句 grep 的是 `something is already listening`,6.60 把 EADDRINUSE 两种成因分开之后最后一句是 `something is still listening on <path>; stop it first`;另一条拿 429 的**响应正文**去找浏览器地址,而正文里从来没有地址(`{"error":"too many credential attempts","retry_after":N}`,`ef5631e` 起就没变过),改成能从接口证明「按浏览器分桶」的那件事:同一个浏览器换成对的密码也照样 429。
- **数字**:`cargo fmt -- --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 warning;`cargo test --offline --locked` **438 passed / 0 failed**(437 + 新增那条);`tmp/m3_check.sh` **357 passed / 0 failed**;被改过路径的另外四套:`tmp/h2_check.sh` **27 ok / 0 fail**、`tmp/ws_check.sh` **45 / 0**、`tmp/cache_check.sh` **178 / 0**、`tmp/m2_check.sh` **326 ok / 1 fail**(那条红的与本节无关,现象与「单独复现不出来」记在 TODO 待办)。
- **现网一条实测**:部署机 `listen[web].threads: 1` + `listen[web-tls].threads: 3`(用户已改,`server.threads: 4` 是总预算)。配置文件改于 00:19,在跑的进程 02:53 才起,所以这份分配是生效的;运行时 `ps -T` 数到 4 条 `Pingora HTTP Pr` 工作线程,与预算一致。TODO 的待决策表里那一行了结。
- **没跑**:m2 那条红的仍未定性;Linux 容器 release 复跑;现网验「改头上限被 reload 点名拒绝」(要等用户说部署)。

## 6.143 SPA 缺文件回 404(`fallback_scope`)与访问行的 `hostmatch=`

用户先要方案、答完五项决定再落地。方案与决定记录在 [docs/18-spa-fallback-boundary.md](docs/18-spa-fallback-boundary.md),这里是过程。

- **先纠正一个前提**:用户的要求是「从源头解决 catchall 的介入入口,它只兜底域名/host 的缺失」。查完代码,这件事**本来就是真的** —— `SiteTable::find_match`(`src/router.rs:358`)按 exact → wildcard → regex → 名字 `*` → `default_site` 走,前三类返回 `NameMatch::Named`,只有后两条返回 `NameMatch::Default`;`src/proxy.rs` 里 `catchall` 布尔只由它算出,`ctx.site` 全仓仅此一处赋值,命中之后没有任何回头重选(每个站点自带根 location,全仓没有 `error_page`/`intercept_errors`)。部署机 `rust_ws` 访问日志里那行探针 `"GET /assets/nope.js" 200 358 … site=rust-ws location=/` 就是证据:外壳是站点自己按 `fallback` 发的,不是兜底接的。所以「缺文件被丢进兜底站点」这条路径改之前就不存在,能改的是同站点内的 `fallback`。
- **把不变量做实(用户要的「从源头」)**:`NameMatch` 以前算完就丢(`let Some((site, _)) = matched`),现在存进 `Ctx::name_match`,访问行加 `hostmatch=name|catchall|-`(text 与 JSON 各一份,JSON 23 键 → 24 键,键顺序测试与字段表同步)。「这一发是不是兜底接的」从此在日志里直接可数,以后谁要加「404 再给一次机会」这类二次兜底,必须先越过 `find_match` 这一格,而日志会立刻把它暴露出来。用户否掉了「兜底站点配 `fallback` 时 `check` 出 warn」(那是运维自己的选择),`unknown_host_action` 默认值不动。
- **边界规则**:`fallback_scope: routes|all`,默认 `routes`。判定只看路径形状 —— 最后一个 `/` 之后那一段里有一个**不在段首**的点就是资源路径,缺了由该站点直接 404。`/deep/route`、`/user/42`、`/sub/`、`/v1.2/users`(点不在最后一段)、`/.well-known/x`(点在段首)照旧吃外壳。**不看 mime 表**是刻意的:改一张为了 `Content-Type` 的表不该顺带改变路由语义;判定发生在 `open` 之前,常数时间零分配。代价写在测试里:`/user/ye.min` 这类带点深链从 200 变 404,逃生口是整条 location 写 `all`(热加载)。
- **顺带核实**:静态 location 配 `cache: true` 时外壳**不进响应缓存** —— 本机实跑连打两次缺的 `/assets/app.js`,两次都是 `200 text/html` 且没有 `X-Cache` 头。所以不存在「外壳被缓存住、真文件上线还吐外壳」的额外风险,改完也不必清缓存。
- **仓库里早就有同一条规则的影子**:`docs/04` 记录的 `fallback` 出现之前的近似写法用的正是 `path: "^[^.]*$"`(没有点号的路径 = 前端路由);nginx 侧要资源不吃外壳的标准做法是给资源单独一条不带 `fallback` 的 location —— `conf/conf.d/example.yaml` 与 `docs/04` 都这么写着,现在默认就做到了,那两处注释已改成「可选」。
- **翻脸的断言**:`src/staticfile.rs` 的 `fallback_answers_a_miss_with_the_entry_file`(`/assets/missing.css` 从外壳改成 404,并补 `all` 那一档)、`fallback_chain_hands_over_to_the_next_candidate`(同上)、`fallback_never_shadows_a_file_that_shows_up_later`(它要验的是「回落不进 resolve_cache」,与外壳发给谁无关,所以那一格显式写 `fallback_routes_only: false`);`tmp/m2_check.sh` 的「a missing file falls back too(nginx try_files 的同一条代价)」整条换成断言 404。
- **数字**:`cargo fmt -- --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 warning;`cargo test --offline --locked` **440 passed / 0 failed**(改前 438,新增 `only_a_dot_inside_the_last_segment_makes_a_path_look_like_a_file` 与 `the_fallback_scope_reads_two_ways_and_rejects_the_rest`);`tmp/m2_check.sh` **335 passed / 1 failed**(唯一那条是既有的多区间截断红,与本轮无关);`clientsim/harness.sh` **151 passed / 0 failed**(改前 149,27 号用例新增 `hostmatch` 两条)。`orbweb check` 对拼错取值的报错实测为 `sites[0].locations[0].fallback_scope: unknown variant \`asset\`, expected \`routes\` or \`all\``。
- **没跑**:Linux 容器 release 复跑;部署机两条 `fallback: /index.html` 一行没动(等用户说部署,顺序写在 docs/18 §5);带点深链在现网会不会被打断**没有日志样本可判断**(那两个站点的访问日志只有 38 行与 1 行)。

## 6.144 部署机升到 `13c0d60`:现网两条 SPA 切到「缺文件回 404」,`systemctl restart` 0.47 s、逐站切换是热加载

`fallback_scope` 与访问行 `hostmatch=` 上现网,并把 docs/18 §5 的上线顺序走完。**§5 的字面顺序做不到,已改文档**:「先写 `fallback_scope: all` 再升级二进制」要求旧二进制认识这个键,而它对未知键是 `deny_unknown_fields` —— 带着 `all` 去 `check`/`reload`/`restart` 会被整份配置拒掉。实际是**新二进制与 `all` 同批落地**(窗口无害的前提:`server.watch_config` 默认 `None` 且现网没写,所以旧进程不会因盘上多了这个键去 reload;期间不手工 reload 或发 SIGHUP)。

- **源码过去**:还是 bundle —— `git bundle create … 33f1fb2..main`(316,149 字节)→ `git fetch <bundle> main` + `git merge --ff-only`,部署机落地 `HEAD=13c0d60`。`web/` 一行没动,但 `docs/03` 与 `conf/full-example.yaml` 是 `include_str!` 进二进制的(`src/configdocs.rs:14,19`),所以配置说明页与编辑器示例跟着这次换件走,不需要单独重编前端。
- **编译**:`cargo build --release --locked --offline` **5m32s**,产物 27,939,520 字节,`sha1 = 93f3d87f…`(旧件 `ceffd129…`,备份成 `orbweb.prev-20261231-0447`)。
- **配置**:先把 `conf.d` 里那份站点配置整份备份成同名 `.pre-spa-20261231-0440`,再给两条 SPA location 各插一行 `fallback_scope: all`(`diff -u` 只有这两行新增),用**新件** `check` 现网配置 → `9 site(s), 4 upstream(s), 2 listener(s): configuration is valid`。
- **换件**:`install -m 0755` → `systemctl restart` **0.47 s**(socket activation 在场,两口全程没人松手)。`MainPID` 3497566 → 3502860,`/proc/<pid>/exe` 的 sha1 就是新件,`pgrep -xc orbweb` = 1,80/443 由 systemd 与该 pid 同持、18080 收在回环。
- **换件后行为与今天完全一致**(`all` 生效):两站各测 `/`、`/deep/route-check`、`/assets/nope-check-9f3c.js`,六个全是 `200 text/html`(manju 478 字节、rust-ws 358 字节)。访问行新字段落地:`… host=mj.rust-doc.com hostmatch=name site=manju location=/ …`;未知 Host 那一发是 `… host=probe-host-check.example hostmatch=catchall site=catchall …`。journald warn 以上只有已知的 `audit logging is fail-open`。
- **公网探针**(`tmp/deploy_probe.sh`,五条并行 ×170 次,横跨重启前后):`p80host` 301 **170/170**、`p80ip` 404 **170/170**、`p443` 200 **170/170**、`p18080` 000 **170/170**、`pui` 200 **169/170** —— 那**一条 502** 在 journald 里对得上:`Fail to proxy … 127.0.0.1:18080 … Connection refused` + `backend 127.0.0.1:18080 marked down for 10s`。原因是**管理口不是 socket-activated**(它是进程内的普通监听),重启那几十毫秒 `orbweb-ui` 那一发反代没人接;与本轮改动无关(上一轮 `restart` 走的是同一条路,只是那次没采到),要消掉它得把 18080 也收进 `orbweb.socket`,已记进下面的待办。切换完成后再跑一轮 60 次 ×5 条:**五条全中,零红**。
- **逐站切到新默认(热加载,`MainPID` 全程 = 3502860)**:先 rust-ws(删 `fallback_scope: all` 那一行 → `check` valid → `systemctl reload`)后 manju,每站切换前后各量一遍:

| 站点 | 真资源(首页里的) | `/` | 深链 `/deep/route-check` | 缺的 `/assets/nope-check-9f3c.js` |
| --- | --- | --- | --- | --- |
| rust-ws 切前 | `/umi.css` `200 text/css`、`/umi.js` `200 text/javascript` | `200` | `200` | `200 text/html`(外壳) |
| rust-ws 切后 | 同左,不变 | `200` | `200` | **`404`** 空正文 |
| manju 切前 | `/assets/index-DZQ1UPjD.css` `200 text/css`、`/assets/index-LI5Nfbov.js` `200 text/javascript` | `200` | `200` | `200 text/html`(外壳) |
| manju 切后 | 同左,不变 | `200` | `200` | **`404`** 空正文 |

  reload 的日志是 `listener web: configuration 3 applied, 7 site(s)`(两口各一条)+ `file cache: 8610 of 8388608 bytes held`,没有新 warn。配置备份三份留在部署机(那份站点配置的 `.pre-spa-20261231-0440`、`.pre-flip-rust-ws-0447`、`.pre-flip-manju-0448`);回滚 = 写回 `fallback_scope: all` + reload,不动二进制。
- **带点深链的观察(§5 第 3 步)**:切换在 04:48,窗口约 10 分钟。04:48 之后两站一共 25 发,404 只有我自己打的那两条探针 —— **真实流量的 404 是 0 条**(按时间戳筛 `awk '$0 >= "[2026-12-31 04:48"'`,两站日志各一份)。全量 404 路径 top 是 `/.env`、`/phpinfo.php`、`/.git/config`、`/.env.production`、`/login.asp`、`/owa/auth/logon.aspx`、`/boaform/adminformLogout/…`、`/v1/admin/config.json` —— 全是扫描器;浏览器 UA 的 404 只有 `www.rust-doc.com` 的 `/favicon.ico`(切换前就有,且不是这两站)。**没有一条像被新默认打断的深链**,但流量薄,这条只算「暂时没踩到」,继续看的口径写进了 TODO。
- **现网核对第二件补上了**(TODO 欠的那条):无改动 `POST /reload` → `200 {"ok":true,"sites_after":14,"sites_before":14,"version":4}`;往入口配置写 `max_request_header_size: 2mb` 之后,新件 `check` 仍 valid,但 `POST /reload` → **`409`**,正文 `server changed; apply with \`orbweb run --upgrade\` on Linux or restart the service (…)`,同时 `MainPID` 未变、兜底站点继续答;改回(与备份逐字节相同)再 reload → `200 version 5`。**结论要收一下口径**:409 点名的是**部件** `server`(`changed_parts` 返回的是 `structural_parts` 的条目名,`src/reload.rs:398-419`),不是键名 —— 6.139 写的「点名拒绝」在 server 级键上只到部件级,TODO 已改。
- **顺手修的一处文档 bug**:docs/18 §6 的决定表里 `fallback_scope: routes\|all` 直接写在单元格里,竖线会把表打断(渲染出来那一行会多出一格),已转义。TODO 里同样的写法在正文条目里,不受影响。
- **Linux 容器 release 复跑补上了**(TODO 欠的那条,Linux 容器 / arm64 / `CARGO_TARGET_DIR=/target-linux`):`cargo build --locked --release --bin orbweb` 增量 **1m08s**;`cargo test --locked --release --bin orbweb -- --test-threads=1` → **444 passed / 0 failed**(10.71 s);`BIN=/target-linux/release/orbweb clientsim/harness.sh` → **151 passed / 0 failed**。444 对 440 的差额按名字对齐过(`--test-threads=1 --list` 两边各列一份再 `comm`),多出的四条全是只有 Linux 跑得动的:`fswatch::tests::a_directory_the_kernel_refuses_is_not_counted_as_watched`、`fswatch::tests::a_write_in_a_watched_directory_wakes_the_waiter`、`reload::tests::a_silent_peer_does_not_own_the_handover`、`staticfile::tests::autoindex_links_invalid_utf8_filename`。数字同步进 docs/11 的验证方案表。
- **没跑**:带点深链的现网结论(窗口太短);把管理口 18080 收进 `orbweb.socket` 以消掉重启那一发 502(未做,只是定位到了原因)。

## 6.145 管理口也走 socket activation:重启期间 18080 不再空窗,400 发全 200

6.144 量到的那一发 502 有了根因与修法:80/443 由 `orbweb.socket` 持有,管理口 18080 却由进程自己 bind,所以 `systemctl restart` 那几十毫秒里从 443 反代回环管理口的 `orbweb-ui` 没人接。

- **代码**(`0d91987` + `4763d07`):`socket_activation::claim(inherited, addr)` 按 `getsockname` 的地址从「没人认领」那一堆里取走管理口;`seed_inherited_listeners` 改成返回 `Seeded { fatal, admin_fd }`,除 pingora 那几个口之外把管理口交给 `AdminService`;`AdminService` 多一个 `inherited_fd`,新的 `take_listener` 二选一 —— 有递来的那一发就 `TcpListener::from_std` 直接服(端口被 unit 占着,再 bind 永远 EADDRINUSE),没有才走原来的 `bind_waiting`。非 Linux 与 `--upgrade` 的限制不变(继承 fd 在认领之前就被拒绝)。
- **提交踩到一次选择性提交的坑**:`0d91987` 把 `serve_tcp` 那一处调用漏掉了(格式化之后的行被算成「unrecorded」),结果提交里 `take_listener` 没人调用 —— 不是编不过,而是**行为没换**外加 `dead_code` 会让 `clippy -D warnings` 红。用 `show()` 列出 unit、`take("src/admin.rs", "1a"/"1b")` 逐条补进 `4763d07`。教训:跑过 `cargo fmt` 的那处改动要单独核对是否进了提交。
- **验证(本机 macOS)**:`cargo fmt -- --check` 干净;`clippy --all-targets --all-features -D warnings` 0 warning;`cargo test --offline --locked` **443 passed / 0 failed**(改前 440,新增 3 条)。
- **验证(Linux 容器 release)**:`cargo test --locked --release -- --test-threads=1` **447 passed / 0 failed**(改前 444);`tmp/socket_activation_check.py` **16 条全过**(原 10 条 + 管理口 6 条:业务口照常起、`/healthz` 200、日志点名认领、服的是递来的那一发、没被当多余的关掉、没有重复 bind)。
- **现网换件**:bundle `13c0d60..main`(11 KB 级)→ `git fetch` + `--ff-only` → 落地 `4763d07`;`cargo build --release --locked --offline` **5m04s**,产物 sha1 `6af6861e…`(旧件 `93f3d87f…`,备份 `orbweb.prev-admin-0515`)。新件 `check` 现网配置 valid。
- **unit**:`/etc/systemd/system/orbweb.socket` 加一条 `ListenStream=127.0.0.1:18080`(备份 `orbweb.socket.pre-admin-0515`)。`systemctl show orbweb.socket -p Listen` 三条;切换顺序必须是 **停 orbweb → 重启 socket unit → 起 orbweb**,因为老进程占着 18080 时 systemd 绑不上,unit 会直接失败(而 unit 一失败 systemd 就把三个口全关掉)。停着的时候 `ss -ltnp` 上 18080 只有 systemd,起来之后同一 socket 两个持有者(`orbweb` fd 5 + `systemd`),排队长度也从进程自己 bind 的 128 变成 unit 的 1024。
- **启动日志**:`socket activation: the admin api takes socket orbweb.socket (127.0.0.1:18080), held by the supervisor` + `admin api reuses the listening socket held by the supervisor (fd 5)`。fd 名字是 `orbweb.socket` 而不是每条 `ListenStream=` 各自的名字 —— 印证了 `src/socket_activation.rs` 开头那句「一个 unit 里多条 `ListenStream=` 共享同一个 fd 名字,所以只能按地址对号」。
- **实测**:重启期间每 20 ms 一发 `/healthz`,**400 发全 200**,最慢一发 0.560 s(排队不是被拒),`systemctl restart` 0.30 s;不重启连打 60 发也全 200;公网五条探针各 200 发全中,`pui` 从 169/170 变成 **200/200**。warn 以上只有已知的 fail-open 与一条无关的扫描器 TLS 失败(无 SNI)。
- **两处自己造的坑,记下来**:①第一次用 `sed -i '/pat/a\` 带续行插两行,经过 ssh 引号之后变成**一条拼接行**(`# 注释…ListenStream=127.0.0.1:18080`),systemd 把它读成注释 —— 于是那一轮换件其实没带上新监听口,`grep '^ListenStream='` 才露馅;改成按行号 `sed -i "${line}a 一条"` 才对,残留的拼接行已删。②bundle 的基线要选**对方有的**提交:第一次写 `082770c..main`,部署机没有 `082770c` 这个前置,fetch 报「requires this ref」,`merge` 却回「Already up to date」,看着像成功。
- **没跑**:带点深链的现网结论(6.144 起观察,窗口仍短)。

## 6.146 m2 那条长期红的「多区间」:不是 orbweb 错了,是夹具的正则错了

TODO 里挂了很久的「335 passed / 1 failed,每次都红在这一发」立项修掉。**结论:响应一直是逐字节正确的,红的是断言本身。**

- **先让那一发能自己说话**(原来它把 curl 的报错丢进 `/dev/null`,只留下一个数)。改成把整发请求落盘再断言:`-D` 存响应头、`-o` 存正文、`-w '%{http_code} size=%{size_download}'` 与退出码一起留,红的时候顺手把 `od -c` 打出来。一跑就见底:
  ```text
  诊断:curl rc=0 状态/字节=206 size=183
  头:HTTP/1.1 206 Partial Content|ETag: W/"3-1798666222"|Content-Type: multipart/byteranges; boundary=orbweb6b6a416f42c|Content-Length: 183|Accept-Ranges: bytes|…
  正文 183 字节:… Content-Range: bytes 0-0/3 \r \n X \r \n --orbweb… -- 段 2 是 Z —— 两段都在,183 = Content-Length
  ```
  `rc=0`、`size_download` 与 `Content-Length` 相等、`X` 与 `Z` 都在 —— 没有截断,也没有旧字节:`serve_multipart` 与 `filecache` 那一格是好的(前置的「就地改写成 `XYZ`」也没被缓存旧字节污染,`Content-Range` 的分母是新的 3)。
- **真正的根因**:`grep -c '^X$\|^Z$'`。BSD grep 的 BRE 里这种交替**只有最后一支生效**:`printf 'X\nZ\n' | /usr/bin/grep -c '^X$\|^Z$'` 得 **1**(只匹配 `Z`),而 `grep -cE '^X$|^Z$'` 与 `grep -c -e '^X$' -e '^Z$'` 都得 2。所以「每一段都在」这条在 macOS 上永远数出 1。
- **为什么以前怎么复现都是对的**:复现是在交互环境里跑的,那里的 `grep` 是 GNU 兼容的(支持 BRE 里的 `\|`);夹具是独立 bash 进程,走 PATH 上的 `/usr/bin/grep`(BSD grep 2.6.0-FreeBSD)。同一份字节,两边数得不一样 —— 这正是「只有跑完整套才红、单独跑全对」的全部原因。
- **改法**:`grep -cE '^X$|^Z$'`。顺带把这一发补硬(只数「几段在」挡不住信封回退:`Content-Range` 写错、段间 CRLF 丢了、`Content-Length` 与实发不一致都还能数出 2):边界从响应头里取(不写死 `MULTIPART_BOUNDARY`),按 RFC 2046 逐字节拼期望正文再 `cmp -s`,再加一条 `Content-Length` 与 `wc -c` 一致。
- **同类一起扫**(BSD 的 `grep`/`sed` 都不支持 BRE 的 `\|`):`tmp/ai_check.sh:279` 的「日志里 grep 不到两把密钥的值」以前**会漏数第一把钥匙**(假绿方向,最该改的一条)、`tmp/aih2_check.sh:199`、`tmp/aie2e.sh:129`、`tmp/aifail.sh:148`、`tmp/m2_check.sh` 另外三处(两处只影响失败文案,`good9.yaml` 那处影响一条判定)。全改 `-E`;`bash -n` 五个脚本都过,全仓库再无 BRE 交替。`sed` 里没用过 `\|`。
- **跑过**:`./tmp/m2_check.sh` **338 passed / 0 failed**(改前 336 项 335 过 1 红;新增两条断言)、`./tmp/ai_check.sh` **36 ok / 0 bad**、`./tmp/aih2_check.sh` **10 passed / 0 failed**。本轮没动一行 Rust,`cargo test` / clippy / fmt 无需重跑(上一轮 443 / 0 warning / 干净)。
- **顺带纠正入库文字**:docs/11 集成行原来写「断言那一发拿到被截断的正文」—— 那是错的,已换成真实根因;单元行的数字补成 443(本机)/ 447(Linux 容器 release);docs/06 的 m2 那行标上「断言里的正则一律用 `-E`」。
- **没跑**:`tmp/aie2e.sh`(容器夹具,macOS 上出不了结论)只做了 `bash -n`;它那条断言在 Linux 的 GNU grep 下语义不变。

## 6.147 握手与读头那两句补上**连接身份**:监听地址 + 对端地址(而不是 host/path)

起因是部署机 xg 的一问:`05:17:03` 之后 journald 里 `pingora_core` / `pingora_proxy` 的 warn 该不该带上访问的 host 与路径。**结论:该带的不是请求身份,是连接身份。**

- **先把 141 条 warn 分类数清**(窗口 05:17:03 → 21:02,ERROR 0 条):`services::listening` 握手 120、`apps` 的 H2 握手 4、`pingora_proxy`「reading request header timed out」15、`proxy_h1`「send error, draining read buf」2。**139 条在打日志那一刻请求还不存在** —— Host 在 TLS 之内、路径在请求头之内,硬加只能写出两个 `-`。
- **唯一「请求已存在」那 2 条本来就能定位**:同秒的 `orbweb-ui.log` 里有 `POST /` → 405、`backend=127.0.0.1:18080`、`recv=12770`(后端没读请求体就抢答 405,剩下的 body 写进已关的 socket);ERROR 级的最终代理错误也一直带 `request_summary()` 的 `METHOD path, Host: host`。
- **改三处**:① `Downstream handshake timeout` 以前连对端都没有(`io.peer_addr()` 在握手拿走 stream 之前就取好了,只有隔壁失败分支用它)—— 现在两句都是 `… on <监听地址> from <对端>`;② 读头那一句加 `client: <对端>`;③ `tls:before` / `tls:after` / `tls:timeout` 三个开窗键后面挂监听地址(`Arc<str>`,每连接一次引用计数,不是分配)。
- **读头那一句为什么最需要地址**:这条路在 `Session` 建起来之前就返回(`handle_new_request` → `None`),`logging` 不跑,**访问日志一行都没有** —— 同窗口 1 496 行访问日志里 `err=` 0 行、408 0 行。没有地址时默认级别只知道「有客户端慢到读不出请求头」,不知道是谁。
- **端口进键的理由**:不带它,多监听口机器每分钟只放行一条、而那条只写先开窗的那个口,另外两个口在被扫这件事只剩 `(+N more)`;带上它上限是「每相位每口每分钟一条」,仍是常数,键仍不是来源地址(开窗口径不变,见 docs/05「客户端能随便刷的流量」)。
- **地址形状统一**:`{:?}` 打 `Option<SocketAddr>` 会带出 `Some(Inet(..))` 那个枚举标签,读的人得先剥一层 —— 新句与 `src/proxy.rs` 的 `Fail to proxy (client side)` 一起改成裸地址,`-` 表示「这条会话没有地址可写」。
- **跑过**:`cargo fmt --check` 干净、`cargo clippy --all-targets --all-features -- -D warnings` 0、`cargo test --locked --all-features` **443 passed / 0 failed**、`./tmp/logs_check.sh` **107 passed / 0 failed**(新增两条断言:握手句里的 `on <监听地址> from`、放行那条 warn 里的 `client: 127.0.0.1:`)。
- **单独验超时那一句**:夹具不造它(要等满握手超时),所以用 `downstream_header_timeout: 1s` 的一次性配置连上不作声 → `WARN pingora_core::services::listening] Downstream handshake timeout on 127.0.0.1:56289 from 127.0.0.1:56291`。
- **没跑**:部署机没动(本轮只改本地二进制与夹具);`vendor/` 那两个文件 rustfmt 本来就不干净(4 处先前就有的 diff,都不在改动行上),没顺手格式化,`cargo fmt` 也不覆盖 path 依赖。

## 6.148 现网升到 `168ac32`:三条新句在 xg 上落地,`systemctl restart` 1.04 s、五条公网探针横跨重启全绿

- **源码过去**:bundle `4763d07..168ac32`(20,662 字节,`git bundle verify` 通过)→ `git fetch <bundle> main` + `merge --ff-only`,`/root/orbweb-src` 落地 `168ac32`,工作区干净。
- **编译**:`cargo build --release --locked --offline` **5m03s**,产物 27,944,624 字节,`sha1 = 59d021cb…`(旧件 `6af6861e…`,备份成 `orbweb.prev-20261231-2130`)。换件前先用**新二进制**跑 `orbweb check`:`9 site(s), 4 upstream(s), 2 listener(s): configuration is valid`。
- **换件**:`install -m 0755` → `systemctl restart` **1.04 s**(含 ssh 往返),`MainPID` 3507378 → 3563437,`/proc/<pid>/exe` 的 sha1 就是新件;80/443/18080 三个口的 fd 全程在 systemd 手上(socket activation,没人松手)。
- **公网探针**(`tmp/deploy_probe.sh`,`IP=`/`DOMAIN=` 走环境变量,110 发 ×5 条并行,横跨重启前后):`p80host` 301 **110/110**、`p80ip` 404 **110/110**、`p443` 200 **110/110**、`pui` 200 **110/110**、`p18080` 000 **110/110** —— 没有 000,没有 5xx。
- **三条新句的现网实样**(21:44–21:47):
  ```text
  WARN pingora_core::services::listening] Downstream handshake error on 0.0.0.0:443 from 167.71.133.68:46578:  TLSHandshakeFailure context: TLS accept() failed before the certificate callback (no sni): error:0A00009C:SSL routines:tls_validate_record_header:http request:ssl/record/methods/tlsany_meth.c:61:
  WARN pingora_core::services::listening] Downstream handshake timeout on 0.0.0.0:443 from 104.234.86.83:34366
  WARN pingora_proxy] Fail to proxy: Downstream ConnectionClosed context: while reading request headers, bytes already read: 34, downstream session type: h1, client: 104.234.86.83:14582
  ```
  超时那两条是本轮自己造的(连上不作声 33 s ×2,间隔 63 s 各占一个窗口);裸关那条来自自然扫描器 —— 新句对现网流量即刻生效,不用等人去踩。
- **换件后到 21:52**:`ERROR` **0 条**,warn 共 5 条(握手 3、读头 1、`audit logging is fail-open` 1,后者是既有那条去重告警,与本轮无关);访问行照常(access.log 224 行、orbweb-ui.log 146 行)。
- **没跑**:现网机(4 核)没跑 `cargo test --release`,本地 debug 443 项已绿;`(+N more)` 计数在新键下这一窗口没被触发(流量太低,0 次),它的算术由夹具 `tmp/logs_check.sh` 钉住。

## 6.149 h2c 算清两半:下行不开(前置是 peek 那一跳先有超时),上行立项

- **起因**:分析剩余任务时,「要不要开 h2c」是待决清单里唯一一句话问得完、但代价没人算过的一条。逐行读完 pingora 的判定路径之后才落口径。
- **pingora 的 h2c 只有 prior knowledge**:`vendor/pingora-core/src/apps/mod.rs:295-330` —— TLS 上强制关掉(不然 h2c 在 TLS 流上恒为真,把 h1 客户端硬按进 h2),明文口 `try_peek(24)` 与预置逐字节比,不等退回 h1;没有 `Upgrade: h2c` / `HTTP2-Settings`。另记一笔:**不支持 peek 的流走 trait 默认实现(`protocols/mod.rs:79` 返回 `Ok(false)`),`if peeked` 不成立 → h2c 保持 true**,将来真开要处理这一支。
- **下行的三笔账**:① `try_peek` 的真身是 `read_exact(buf).await` + `rewind`(`protocols/l4/stream.rs:746-752`),**这一层没有超时**,而 `downstream_header_timeout` 装在它之后的会话上(h1 `set_request_header_timeouts` / h2 `H2DeadlineStream`)→ 连上只挤不到 24 字节的客户端不再受 30 s 那套管(此条**未实测**,已写成重开前置的第一步);② `read_exact` 对「发 16 字节就 FIN」返回 `UnexpectedEof`,调用点 `.map_err(debug).ok()?` 直接丢连接 —— 今天那条 `header-read:ConnectionClosed` 的 warn 与那个 400 都会消失;③ h2 没有槽位数组,`max_header_list_size` 就是它的字段数上限(默认 1 MiB ≈ 3.4 万字段,对 h1 的 320 槽,算账在 `src/main.rs:815-826`),开 h2c 等于把这条不对称搬到明文口。
- **上行那一半便宜得多**:`connectors/http/v2.rs:360-374` 已支持(明文 + `PeerOptions.alpn` 最小版本 = 2 → 直接 h2c,回源是我们主动建连,不需要 peek),orbweb 缺的只是 `src/config.rs` 里那个键(grep `min_http_version` / `alpn` 只命中 ACME 的 `alpn01`)—— 这正是 gRPC 必须 `tls: true` + `h2: true` 回源的原因。代价是明文回源的信任模型,要配「只在受控网段用」的口径。
- **落笔**:`docs/04` 新增「下行 h2c 为什么不开」(三笔账 + 重开前置)与「上行 h2c 是另一件事,已定方向、待做」两段;TODO 未收口第 7 条改成**已定:不开**并写死前置条件,新增第 9 条**上行 h2c**。
- **跑过**:本轮纯文档,无代码改动;引用的每一处 `path:line` 都是本轮读过的。
- **没跑**:没实测「开了 h2c 之后连上不作声的连接挂多久」—— 文档与 TODO 里都标了未实测,量它就是前置条件的第一步。

## 6.150 `H2 handshake error` 补上对端,管理口四处「写端点被拒」开窗;顺带作废两条错话

- **`apps` 的 `H2 handshake error` 到底能不能带对端**:那一处注释断言「流已被握手吃掉,连地址都没有」,但 `process_new` 在握手之前(`vendor/pingora-core/src/apps/mod.rs:331-337`)就已经建好连接的 `Digest`,而 `SocketDigest::peer_addr()` 是拿 fd 现算的(`protocols/digest.rs:117-122`),走到错误分支时 fd 还没关 —— 地址拿得到,注释站不住。改成 `H2 handshake error from <对端>: <错误>`(无地址写 `-`,与本轮前几句同形,不用 `{:?}`);**键仍是 `h2`**,因为 `process_new` 手上没有监听口,这一类是每分钟全局一条而不是每口一条。
- **管理口四处「写端点被拒」开窗**:`apply_config`(`src/admin.rs:1910`)、单站点写(`:2006`)、`PUT /config`(`:2244`)、`POST /certs/issue`(`:2989`)改成「每事件 `debug` + 键 `admin:refused:<端点>` 一分钟一条」。开窗的根据不是「刷不出来」而是**信息不丢**:被拒的全文在 HTTP 响应体里,~~每一次尝试也都在审计行里~~ —— 这半句是错的,审计行只记**被接受**的改动,更正见 6.152。按端点分键,所以在一个端点上打循环不会把另一个端点的第一次被拒吃掉。
- **作废两条先前的说法**(都是我这边的错,已改进 TODO):① 「访问行分不出站点内 miss 与 catchall 兜住」是错的 —— `hostmatch=`(6.143 加的)区分 `name` / `catchall` / `-`,`raw_target=` 只在归一化改过目标时才写,捞法已写进待决策那一行,**因此不加新字段**;② 「明文回源要 h2 得动 vendor 的协议选择」也是错的 —— 连接器已支持明文 h2c(见 6.149),缺的只是配置键。
- **文档**:`docs/05` 的 ② 补 h2 那句的对端与「键不带端口」的理由,④ 补 `admin:refused:<端点>`;TODO 的已知未修三条(管理口 refused、gRPC 明文回源、明文口 h2c)按上述事实改掉。
- **跑过**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 0 warning;`cargo test --locked --all-features` **443 passed / 0 failed**;`./tmp/logs_check.sh` **108 passed / 0 failed**,新增那条断言是 `H2 handshake error from 127.0.0.1:`。
- **踩到一次记下来**:`tmp/logs_check.sh` 用的是 `BIN`(默认 `target/debug/orbweb`)而**不自己编译** —— 改完 vendor 不重编就跑,会得到 107 passed / 1 failed 的假失败(本轮第一次就是这样),`cargo build` 之后 108 全过。
- **没跑**:现网(要先编到部署机,见下一节);Linux 容器的 release 复跑与 `tmp/upgrade_check.sh` 正在跑,数字进 6.151。

## 6.151 验证轮:Linux 复跑补齐、现网升到 `6d4c1c8`、开窗算术在现网抓到实样

- **Linux 容器**(`rust:1-bookworm`、arm64、`CARGO_TARGET_DIR=/target-linux`):`cargo build --locked --release --bin orbweb` 增量 **1m14s**;`cargo test --locked --release --bin orbweb -- --test-threads=1` **447 passed / 0 failed**(比 debug 的 443 多 4 条,是 `#[cfg(target_os = "linux")]` 那几条);`BIN=/target-linux/release/orbweb ./tmp/upgrade_check.sh` **11 项全过**,含「Linux upgrade drains the old process while both listeners and in-flight requests continue」与「hostile peers on the transfer socket do not break the handover」。
- **容器三个坑记下来**:① `bash -lc` 会把 PATH 打回 `/etc/profile` 的默认值,cargo 不在里面 → 用 `bash -c` 加显式 PATH;② `libz-ng-sys` 的 build script 要 `cmake`,镜像里没有(`apt-get update` 之后 `apt-get install -y --no-install-recommends cmake`);③ 设了 `CARGO_TARGET_DIR` 之后 `BIN` 必须写 `/target-linux/release/orbweb`,写 `target/release/orbweb` 会得到「not executable」的**假失败**。
- **`tmp/handover8.sh` 仍然没跑,而且它不是容器夹具**:内容是登进部署机做真两跳交接(写 `orbweb.service.d/upgrade.conf`、`daemon-reload`、`--upgrade`)。要跑它等于做一次真交接,得单独点头 —— 6.145 之后这条欠账还在。
- **现网升到 `6d4c1c8`**:bundle `168ac32..6d4c1c8`(15,500 字节)→ `merge --ff-only` → `cargo build --release --locked --offline` **5m06s**,产物 sha1 `8b565dc381ec…`;`orbweb check` 通过(9 站点 / 4 上游 / 2 监听口);旧件备份 `/usr/local/bin/orbweb.prev-20261231-2235`(sha1 `59d021cb4eb0`)→ `install -m 0755` → `systemctl restart` **0.18 s**,MainPID 3563437 → 3568999,`/proc/3568999/exe` 的 sha1 与新件一致;五条公网探针各 **40/40**(`p80host` 301、`p80ip` 404、`p443` 200、`pui` 200、`p18080` 000),换件后到查表时刻 `ERROR` **0 条**、warn 2 条(都是探针)。
- **新句在现网的实样**(22:35:42):`WARN pingora_core::apps] H2 handshake error from 104.234.86.83:2454: HandshakeError context: while h2 handshaking with client cause: connection error detected: unspecific protocol error detected` —— 对端就是那两发不带 preface 的探针。
- **开窗算术在现网对得上**(键 `tls:before:0.0.0.0:443`):22:32:53 连打 4 发裸关,写出来的那条(22:32:55)带 `(+9 more in the last 60s, not written)` —— 它替同一分钟里的另外 9 发说话,我的 4 发在其中(计数只报条数,不点名来源);窗口滚过之后 22:33:58 再发一发,22:34:37 那条带 `(+4 more …)`。**精确算术是夹具钉的**:`tmp/logs_check.sh` 里那条 `(+5 more in the last 60s, not written)` 的 5 = 第一段裸关吞掉的 2 + 重新攒窗口那三条吞掉的 3,是夹具自己造的数,对不上就红。
- **补上管理口被拒的夹具断言**:bearer 认证 + 真 `If-Match` 连打 4 发 `PUT /config`(`server: { threads: 0 }`),断言窗口内 ≤1 条 `admin PUT /config refused` 且行里点名端点,撞上凭据闸(429)另有单独报法。`./tmp/logs_check.sh` **110 passed / 0 failed**。
- **没跑**:管理口那四处被拒在现网没验(要真凭据 + 真坏配置,不该拿现网做这个实验);`tmp/handover8.sh` 见上。

## 6.152 自查:6.150 那句「审计行记每一次尝试」是错的,四处措辞一起改

- **错在哪**:6.150 给管理口开窗找的理由里写了「每一次尝试也都在审计行里」。审计行**不记被拒的尝试**:`Applier::record` 的签名是 `record(&self, actor, version, source, note)`(`src/reload.rs:2162`),要拿一个**已经花掉的版本号**,所以它只在改动被接受之后被叫到;字段表上方的注释也写着「Append-only log of **accepted** changes」(`src/reload.rs:669-670`)。
- **结论不变,依据要换**:开窗仍然站得住,但依据只有两条 —— 被拒的全文回到 HTTP 响应体里(操作者一定看得见),以及每事件那一条照旧写 `debug`(要查细节把级别降下去)。审计行不能当依据。
- **改了四处**:`src/admin.rs:1911-1915` 与 `:2008-2009` 的注释、`docs/05` ④ 那一条、TODO 已知未修那一行、`tmp/logs_check.sh` 的注释;6.150 原文里划掉那半句并指到这里(不改写历史,只标注)。
- **顺带核实**:~~键的取值全部来自调用点字面量,没有用户可控字符串进键,基数上限 6~~ —— 这句是错的,`write_file` 的 `what` 是 `format!` 拼的、带 URL 里的资源名;更正见 6.153。
- **跑过**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 0 warning(纯注释/文档改动,行为未变,故未重跑夹具)。

## 6.153 评审轮:开窗的键不能借调用方的字符串;夹具那条「≤1 条」是恒真

评审(`reviewer` 子代理,审 `333d84c..HEAD`)提了三条,都改:

- **发现 1(中)—— 夹具恒真**:`/logs` 的 body 是 axum 的紧凑 JSON,**整个响应就一行**,而我新加的两处计数用 `grep -c`(数的是**行数**)→ 结果恒 ∈ {0,1},`rf - before ≤ 1` 永远成立,「4 发被拒只留一条」根本没钉住(开窗全删也照样绿)。改成 `grep -o … | wc -l | tr -d ' '`,同文件上面那段既有的凭据断言(`login refused`、`credential attempts throttled`)是同一个坏模式(早于本轮),一并改掉并在注释里写明为什么 —— 数出现次数才是这件事的意思。
- **发现 2(低)—— 我 6.152 的「顺带核实」是错的**:`apply_config` 两处确实是字面量,但 `write_file` 四处传的是 `&format!("PUT /sites/{name}")` 一类,`name` 是 URL 路径段(`src/admin.rs:2387`、`:2501`、`:2544`、`:2807`),**是调用方可控字符串**。所以键基数不是 6。
- **发现 3(低)—— 塌缩函数假设资源名恰为一段**:先写了一版 `refusal_window_key`(把第二段折成 `*`、尾巴保留),但 `SiteConfig.name` 是无字符集校验的 `String`(`src/config.rs:1365`),名字叫 `a/b` 时键会变成 `PUT /sites/*/b`,注释里「键的形状由路由定」就不成立。
- **最终做法**:不猜字符串 —— **窗口键改成调用点传进来的独立参数 `key`**,`what` 继续做给人看的行(带资源名)。七个模板:`PUT /config`、`POST /reload`、`PUT /sites/*`、`PUT /sites/*/enabled`、`DELETE /sites/*`、`PUT /upstreams/*/servers`、`POST /certs/issue`;`refusal_window_key` 与它的单测一起删掉(没有解析就没有可猜的形状)。`docs/05` ④ 与 TODO 已知未修那行按此改写,6.152 那句划掉指到这里。
- **评审核过、无问题的**:h2 那句的借用与生命周期(`digest` 是握手前建的 `Arc<Digest>`,`peer_addr` 在 accept 时就被 `protocols/l4/listener.rs:87-98` 填进 OnceCell,与 fd 在不在无关;服务端 TLS 流走的是 `boringssl_openssl/client.rs:115-125` 那个针对共享类型 `SslStream<S>` 的 impl,委托内层 L4 流);审计行只记被接受的改动(`Applier::record` 只在版本号花掉之后被叫到);新夹具块与凭据段互不吃窗口(成功请求会释放预留,4 发坏配置回 422 不是 429,`apply_on` 先 `parse_text` 后落盘,不污染夹具配置);docs/04 两节引用的 path:line 全部可核。
- **跑过**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 0 warning;`cargo test --locked --all-features` 443 passed(删掉那条单测后回到 443);`./tmp/logs_check.sh` **110 passed / 0 failed**,而且那两条「≤1 条」现在是按出现次数算的。
- **现网**:本轮改的不进日志行(只有开窗键的取值变),**不重编也不影响行为**;但还是把现网推到 `c6fe048` 免漂移 —— 构建 **5m08s**、产物 sha1 `3c77c2cbcf8b…`、旧件备份 `orbweb.prev-20261231-2308`(`8b565dc381ec`)、`systemctl restart` **0.14 s**(MainPID 3568999 → 3572198,`/proc/3572198/exe` 与新件一致),五条探针各 **30/30**,`ERROR` 0 条。留着 `6d4c1c8` 那件的话,现网的开窗键仍是「每资源名一键」,那是唯一的行为差。
- **恒真的实证**:同一份紧凑 JSON body 里写四次 `PUT /config refused`,`grep -c` 给 **1**、`grep -o … | wc -l` 给 **4**。

## 6.154 现网跑 `handover8.sh`:两跳交接在接了 socket unit 的部署上不适用(代价是把服务搞停过一次,已恢复)

用户点头后在部署机上跑的,两次实跑加一次恢复,数字都来自当场输出。

- **前置快照**:`MainPID=3572198`、进程数 1、`/usr/local/bin/orbweb` sha256 `2f81dc9af5be1667`、drop-in 目录只有 `socket-activation.conf`、`Restart=on-failure`、`Type=simple`、监听口持有者 3、`orbweb.socket` active、近 10 分钟 `ERROR` 0。
- **第一次(04:53,原脚本)**:第一跳旧进程 **5.6 s** 排空退场;第二跳 `systemctl start` 回 `rc=0`,但脚本等的那个条件(只剩一个进程 + MainPID 换人)始终没成立,80 s 循环走完就把 drop-in 删了 —— systemd 随后在 **04:53:51** 用**不带 `--upgrade`** 的干净命令行把服务拉起(`NRestarts=2`)。交接期间公网 https 每 120 ms 一发:**700 发全 200**,最慢一发 1.196 s。代价是手工那一跳的进程 **3596788 活得好好的**,与 systemd 实例同时出现在 `:80`/`:443` 的持有者名单里(那是从 systemd 那份 socket 继承的 dup,同一个 socket 三个持有者);`kill -TERM` 它 **0.5 s** 退,退它期间再打 **400 发全 200**。
- **修脚本(`79b6fae`)**:drop-in 里加 `Restart=no`(否则 `Restart=on-failure` 抢在第二跳之前自己重启,用的是当时那份 ExecStart);第二跳改成等「手工接棒那个进程退场」;结尾两条硬判据 —— 活下来的 MainPID 命令行必须带 `--upgrade`、场上不得有不归 systemd 管的 orbweb,不成立就 `exit 1`,不再让残留悄悄留下。
- **第二次(05:06,修好的脚本;ssh 断了,改成机器上 detach 跑)**:第一跳旧进程 3596936 **5.6 s** 排空,手工进程 3598236 接上;第二跳 systemd 起来的那个进程**当场退出 1**,journal 里就是 orbweb 自己的拒绝:

  ```
  orbweb: --upgrade receives listening sockets from the process being replaced, but the
  supervisor already passed this process its own: restart the service instead
  (with a socket unit the ports do not close during a restart).
  ```

  代码位置 `src/main.rs:1200-1213`:`LISTEN_FDS` 非空 **且** `--upgrade` 就是 fatal,这是设计(两者并存等于换个地方 `EADDRINUSE`,doc 注释写在 `main.rs:1197-1199`)。连带后果:`orbweb.socket` 一起进 `failed`(`Result=resources`),systemd 不再持有监听 fd,而手工进程还攥着从旧进程接来的那份 socket —— 于是 **:80/:443 只剩一个不归 systemd 管的进程在听,`:18080` 直接没人听**。脚本自己死在 `/proc/0/cmdline`(`MainPID=0`,`set -e`),drop-in 留在场上。
- **恢复(05:09)**:删 drop-in + `daemon-reload` + `reset-failed`;systemd 想重新 bind 报 `resources`(EADDRINUSE,因为手工进程还持有那个 socket),只能先 `kill -TERM 3598236`:排空 **0.36 s**,`reset-failed` + 起 socket + 起 service **0.14 s**,**合计 0.49 s 真空窗**,每 20 ms 一发的探针 **51 发丢 1 发**。恢复后 `MainPID=3599659`、`is-active=active`、`orbweb.socket=active`、三个口又是「orbweb + systemd」两个持有者,本机 `/healthz=200`,五条公网探针各 **20/20**,近 20 分钟 `ERROR` 0,drop-in 目录回到只有 `socket-activation.conf`。
- **口径**:**接了 `orbweb.socket` 之后,这台机器没有两跳交接这回事。** 无空窗的口径就是 `systemctl restart`(6.145:重启期 400 发全 200;本轮 restart 0.14 s),`--upgrade` 的适用面是**没接 socket unit** 的部署。`handover8.sh` 因此加了前置守卫:`orbweb.socket` 在跑就 `exit 1`,并把上面这段写进脚本注释,免得下一个人再踩出 0.49 s 的窗。
- **仍未正面验到的**:`--upgrade` 的「旧进程排空 + 新进程接 fd」在这台机器上依然没有直接证据,只有容器里 `tmp/upgrade_check.sh` 11 项全过(6.151)那条旁证。TODO 那条欠账按「本部署不适用」改写。

## 6.155 上行 h2c:`tls: false` + `h2: true` 直接生效并 warn

拍板是两句话:这一半做掉;「受控网段」的口径按 **`tls: false` + `h2: true` 直接生效并 warn**,不加新键。

- **开关只有一个表达式**(`src/pool.rs::upstream_alpn`,替掉原来那句 `if opts.h2 { H2H1 } else { H1 }`):`(true, true) → ALPN::H2H1`(min 1,后端可以在 ALPN 里退回 h1)、`(false, true) → ALPN::H2`(min 2)、`h2: false → ALPN::H1`。为什么非 `ALPN::H2` 不可:pingora 的分流看的是版本号而不是枚举 —— `connectors/http/mod.rs:106-133` 把 `get_min_http_version() == 2` 的 peer 交给 h2 池并**跳过 h1 复用池**,`connectors/http/v2.rs:350-373` 对「明文 + 没有 ALPN + min=2」照做 h2 握手(注释原话 "we trust the caller that the server speaks h2c")。`H2H1` 的 min 是 1,所以明文后端上写 `H2H1` 就是原来那个「静默 h1」。
- **告警是口径的载体**(`src/config.rs` 的 upstream 校验,紧跟在「`sni` 在没有 `tls` 时被忽略」那条后面):`tls: false` + `h2: true` 出 `upstream \`x\`: \`h2: true\` on a plaintext backend speaks HTTP/2 with prior knowledge (h2c): no negotiation and no fallback to HTTP/1.1, and the backend is unauthenticated in cleartext; use it only on a controlled network`。三件事一次说完:预置知识、**没有退路**、后端不可信。为什么不加新键:能写出 `tls: false` + `h2: true` 的人已经表了态,再垫一层只会让人以为默认那一层是安全的。
- **后端页从此分得出两种语义**(`web/src/pages/Upstreams.tsx`):协议列 `h2 + h1(ALPN)`(绿)/ `h2c(预置知识)`(黄)/ `只有 h1`,弹窗与写入成功的提示按 `tls` 分开写 —— 原来明文那一档写的是「这是个不改行为的键」,现在是「不协商也不回退,而且明文里后端不可信」。
- **夹具两头都动了**:`tmp/grpc_check.sh` 里那条「明文后端写 `h2: true` 仍走 h1」翻正为「整套 gRPC 用例走明文 h2c 全绿」,并加一条到达证据(后端是只讲 h2 的 Node origin,拒绝 h1,所以到达即 h2c);`tmp/h2.yaml` + `tmp/h2_check.sh` 的明文那一档改成控制组 —— 同一个 h1-only 后端(`tmp/echo.py`),`h2: true` 必须 **502**、`h2: false` 照常 200,钉住「没有回退」这件事实;`tmp/grpc.yaml` 的头注释原先写着「明文口讲 h2c」,顺手改错(下行从来不收,那条由第 17 号 clientsim 用例与 grpc_check 各自钉着)。
- **升级要注意的行为变更**:旧配置里白写的 `h2: true`(配在明文后端上)**从此有意义** —— 后端不讲 h2 就会从「正常代理」变成「502」。所以升级前先看 `check` 的告警。**现网核过不受影响**:`/etc/orbweb/orbweb.yaml` 的 `upstreams:` 段既不写 `tls` 也不写 `h2`,全机唯一的 `h2: true` 是监听口的 `tls.h2`(第 124 行)。
- **文档**:`docs/01` gRPC 行(两条回源路都过)、`docs/03` 的 `upstreams.*.h2` 一格(重写,含信任代价)、`docs/04` 两节(删掉「这是真实缺口」那段,新增「已做」+ 口径理由 + 并发流数沿用 `max_h2_streams` 默认 1)、`docs/06` 两行夹具说明、`docs/11` 收口、`docs/13` 追加 dated 更正(不改写当年的结论)、TODO 第 9 条与待办行。
- **跑过**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 0 warning;`cargo test --locked --all-features` **445 passed / 0 failed**(新增两条:`src/pool.rs` 断三个版本号、`src/config.rs` 断告警只落在 `tls: false` + `h2: true` 那一格);`./tmp/h2_check.sh` **29 passed / 0 failed**;`./tmp/grpc_check.sh` **10 passed / 0 failed**(含 `every gRPC case passes through a cleartext h2c backend`);`cd web && pnpm test` **255 passed / 19 files**、`pnpm lint` 无输出、`pnpm build` 成功。
- **没动**:并发流数沿用 pingora 的 `max_h2_streams` 默认 **1**(`vendor/pingora-core/src/upstreams/peer.rs:599`,TLS h2 回源一直是这个口径,要改是另一件事);没部署现网 —— 现网没有明文 h2 后端,这次部署是行为中性的,按「需要时再上」处理。

## 6.156 下行 h2c 的前置做掉了:peek 那一跳吃 `downstream_header_timeout`,「连上不作声挂多久」量出来了

未收口第 7 条把这一跳定为重开下行 h2c 的前置条件,并且自己写着「未实测」。这轮把它做掉并量了。

- **改在 `vendor/pingora-core/src/apps/mod.rs`**:裸的 `stream.try_peek(&mut buf)` 换成 `h2_preface_arrived(&mut stream, budget)`,`budget` 取 `server_options().downstream_header_timeout`(`src/main.rs:786` 一直把配置里的这个数喂给它)。`budget` 为 `None` 时保持上游原样(无限等),这样没有会话期限的调用点行为不变。
- **期限到点是结束连接,不是退回 h1。** 中途那一版退回 h1,实测 **10.02 s** 才断(peek 5 s + 会话自己的头读 5 s),而且客户端**一个字节都没收到**:头读超时且背后没有请求时 pingora 不回 408,只关连接(日志里是 `Fail to proxy: Downstream ReadTimedout ... reading request header timed out`)。客户端可见结果与 5.00 s 那一版一样,等待却翻倍 —— 所以退回 h1 那一支删掉,注释里写明为什么。
- **实测**(本机 macOS 开发机,夹具把 `downstream_header_timeout` 设成 `5s`,明文口连上不作声,读端量到连接结束为止):

  | 情形 | 连接结束 |
  | --- | --- |
  | h2c 关着(现网口径) | **5.01 s** |
  | h2c 开着、peek 没有期限 | 不等(单测钉住 300 ms 内不返回) |
  | h2c 开着、peek 吃期限(本轮) | **5.00 s** |

  同一发上 h1 请求 `200 http/1.1`、`curl --http2-prior-knowledge` `200 http/2` —— 这一跳真的被走到,而且没有把 h1 客户端挡在外面。
- **纠正一条口径**:TODO 与 docs/04 里那句「连上不作声会一直挂着」只在 **h2c 开着**的时候成立。现网 h2c 是关的,peek 根本不被调用,明文口的静默连接本来就归 `downstream_header_timeout` 管(默认 30 s)。那句是从代码读出来的推断,现在有了数。
- **5 条单测**(`apps::tests`):预置命中 → `Some(true)`;非预置 → `Some(false)`;静默 + 有预算 → 预算内 `None`;静默 + 无预算 → 300 ms 内不返回;对端挂断 → `None`。必须用真回环 socket:`Peek::try_peek` 对不支持 peek 的流返回 `false`,而 `false` 的语义是「保持 h2c」,拿 mock 会测到反的那一支。
- **没有加配置键**:下行 h2c 已定不开,键要等「开不开」一起定。没有键就没有端到端夹具,这一跳的钉子只能落在 vendor 单测里 —— 这一点在 docs/04 的前置一段里写明了。
- **跑过**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 warning;`cargo test --offline --locked` **445 passed / 0 failed**;`pingora-core` 的 `apps::` 一组 **7 passed / 0 failed**;`pingora-proxy` **60 passed / 0 failed**。
- **没部署现网**:这一改对现网是空操作(h2c 没开,peek 不被调用),不需要为它升一次二进制。

## 6.157 `first_request` 的判定终于走真实 duplex 流(附:vendor 的测试到底怎么跑)

未收口第 6 条留的那句「`only_a_first_request_outlives_the_shutdown_broadcast` 还是直接调 `await_drop(false)`,绕开判定本身」—— 补上了。

- 旧那条测试把 bool 手传给 `await_drop`,证的只是 `await_drop` 自己两个分支的时长,判定(`first_request = prev_user_ctx.is_none()`)没被碰过。
- 新增 `the_second_request_on_a_connection_is_not_a_first_request`(`vendor/pingora-proxy/src/lib.rs` 的 tests):`tokio::io::duplex` 上发一条真请求 → `AnswersItself` 答完(`proxy_upstream_filter` 回 `false`,pingora 的通用 502 就是答复,全程不碰上游)→ `ReusedHttpStream::consume()` 拿回 stream 与 `HttpPersistentSettings` → 照 `apps/mod.rs` 复用循环那样 `apply_to_session` → 广播停机 → 再走一遍真的 `process_new_http`,量这条连接被 hold 多久。两臂:
  - 带着 `persist_connection_context` 留下的标记 → **< 50 ms 就丢**;
  - `settings.take_user_context()` 把标记取走(等价于一个没实现那个钩子的 handler)→ **撑满 `FIRST_REQUEST_SETTLE`**。
  第二臂才是这条测试的意义:判定不是从手传的 bool 抄来的,它真的来自上一个请求留在这条连接上的上下文;把上下文拿走,结论就翻。
- **vendor 测试的跑法**(6.125 只记了「跑不了」,这轮找到办法):`cargo test -p pingora-core` 报 `package pingora-core cannot be tested because it requires dev-dependencies and is not a member of the workspace` —— `[patch.crates-io]` 的 path 包不是工作区成员。要跑就进到那个包里跑,并给它一份 `CARGO_TARGET_DIR`,否则会在 `vendor/*/target` 里长出第二份完整构建:

  ```sh
  cd vendor/pingora-core && CARGO_TARGET_DIR=$PWD/../../target/vendor cargo test --offline --lib apps::
  cd vendor/pingora-proxy && CARGO_TARGET_DIR=$PWD/../../target/vendor cargo test --offline --lib \
    --config 'patch.crates-io.pingora-core.path="/绝对路径/vendor/pingora-core"'
  ```

  proxy 那一格**必须**带 `--config`:不带时它按 `Cargo.toml` 去 crates.io 取 `pingora-core`,那份没有本地补丁(`utils::log_window` 等),编译直接 29 个错。`--config` 的 `[patch]` 写法覆盖掉 crates.io 那一份,才测的是仓库里这份。

## 6.158 静态选路的慢盘 A/B:就地做在 2 ms/op 上只剩 1/7,阈值不用动

未收口第 5 条留的账:「先补一个 A/B:同一份夹具在**慢盘**上跑一遍,否则『① 会不会在 NFS 上把 worker 全占住』只是推测」。跑完了,推测成立但比原话重得多。

- **慢盘是注入出来的**:`tmp/io_delay_shim.c`,一个 `LD_PRELOAD` 垫片,给静态根下的 `openat`/`fstat`/`read` 每个 op 睡 `ORBWEB_IO_DELAY_US` 微秒(命中规则:路径含标记词,或从一个已判慢的目录 fd 往下打开 —— orbweb 的安全打开是绝对路径开根目录再逐分量相对打开,只认前者会全部漏掉)。NFS 的代价就是每个 op 一个往返,页缓存命中时也只剩这几个 op,所以形状对得上;**但这是注入延迟,不是真挂载**,数字要按「每 op 延迟的函数」读,不要当成某块盘的读数。踩过的坑:`open(path, flags, mode)` 与 `openat(dirfd, path, flags, mode)` 不能共用一个函数指针,参数整体错一格,`cat` 立刻 `EFAULT`(aarch64 实测)。
- **夹具** `tmp/static_slow_ab.sh`(与垫片一起进了 `.gitignore` 白名单):单监听口、`server.threads: 8`(AGENTS 第 6 条:按口对齐,单口夹具就写 8)、4 KiB 热文件、`ab -n 20000 -c 50 -k`、Linux 容器 10 核、release 二进制。三臂 = 自适应 / 一律进池 / 一律就地做;后两臂靠一个**临时**加的 `ORBWEB_STATIC_IO_MODE` 开关,量完已退(仓库里的二进制没有它),所以脚本自己先照一次:快盘上强制走池,线程数应当长到上百,不涨就说明这个二进制不认开关、三臂会全跑成 auto,于是明说出来而不是给一组假数字。
- **数字**(每格 RPS,失败请求全 0;「每发读耗时」是 `orbweb_static_io_read_microseconds`,orbweb 自己量的):

  | 注入/op | 每发读耗时 | 自适应 | 一律进池 | 一律就地做 |
  | --- | --- | --- | --- | --- |
  | 0(容器层) | 12 µs | **119 412**(25 线程) | 25 819(96 线程) | **119 168**(16 线程) |
  | 200 µs | ~900 µs | 22 603(97) | 22 825(112) | 7 085(16),p99 13 ms |
  | 2 000 µs | ~6.4 ms | 7 171(100) | 7 190(109) | **1 012**(16),p99 91 ms |

- **三条结论**:
  1. **自适应在两档慢速上都落在池那一臂**,而且与池齐平(22 603 对 22 825、7 171 对 7 190,差 <1%)—— 慢盘上它等价于「一律进池」,这一档不用改。
  2. **出路①(小文件一律就地做)被这一格否掉**:2 ms/op 时不是「占住 worker」这么轻,是只剩池的 **1/7.1**(1 012 对 7 190),p99 从 8 ms 涨到 91 ms,线程数钉在 16(worker 全在 `read` 里睡,阻塞池一条都没长);200 µs/op 那一档也已经只剩 1/3.2。
  3. **带的位置不用动**:实测每发 12 µs 走就地做、900 µs 走门禁,而 900 µs 那一格就地做已经输 3.2 倍 —— 25 µs 与 250 µs 这两条边正好卡在交叉点两侧。
- 顺带一条:`orbweb_static_io_rejected_total` 全程 0(50 并发下 64 槽一次没挡),所以出路②里「让『排队中』可见」那一半还是没有东西可看 —— 要它有意义得先有把槽打满的负载形状。
- 表与结论已进 `src/proxy.rs::route_static_io` 的注释,docs/11 的验证方案加了一行。
- **没跑**:真 NFS / 真网络盘。垫片只有固定延迟,没有真盘的抖动、属性缓存与元数据往返的差别;要一条真挂载的读数,得在一台挂了网络盘的机器上跑同一份夹具。

## 6.159 h2 一条连接的头内存量出来了:头字节到 RSS 约 3.4 倍

TODO 里那条「要先定『每连接的头内存预算』那个数」卡在没数:注释只写了「这一格的上限 = 字节闸 × 并发流(100)」,那是**线上字节**的口径,不是进程真实付的钱。量了一下。

- **夹具**(一次性,没入库):Linux 容器 `owlinux`、release 二进制、单 TLS 监听口(自签证书)、后端是一个「读到请求头就睡 25 秒」的 python 桩件 —— 目的是让 100 条流同时**停在途**,头 map 一直活着。压测器 `h2load -c 1 -n 100 -m 100 -t 1`(一条连接、100 条流),打之前确认 `Application protocol: h2`。读数取 `/proc/<pid>/status` 的 `VmRSS` 峰值减基线。
- **两臂**:
  | 每发的头 | RSS 增量 |
  | --- | --- |
  | 100 条流 × 8 KiB 一个字段 | **+4 160 KiB** |
  | 100 条流 × 一个小字段(对照) | **+1 464 KiB** |
  对照臂量的是「一条流本身要多少钱」(h2 流状态 + 回源连接 + 会话),差值 **≈2 700 KiB 对应 800 KiB 头字节 ≈ 3.4 倍**。
- **为什么不是打满闸的实测**:Linux 单个 argv 上限 128 KiB,`h2load` 只有 `-H`(没有头文件选项),送不进 1 MiB 的头;8 KiB 是这一条路上能稳定送进去的尺寸。**从 8 KiB 到默认闸(1 MiB/流)是线性外推** —— 这句写在 `src/main.rs` 的注释里,不当成实测。按外推,默认策略下一条连接在 431 发出去之前最坏是**几百 MiB RSS** 级;nginx 的 h2 默认口径(32 KiB × 128 流)是 4 MiB 线上字节。
- **没改行为**:两根杠杆(`max_header_list_size` 单独压低 / `h2_options.max_concurrent_streams(N)`)各有代价(前者让合法大头的 h2 客户端在协议层被 RST,拿不到 431 也没有访问行;后者动的是所有 h2 客户端的并发度),等拍板。数已写进 `src/main.rs:825-831` 的注释与 TODO 那条。

## 6.160 拍板落地:`server.h2_max_concurrent_streams`,默认 100 所以线上 SETTINGS 一字不改

6.159 那个数摆出来后拍板:**加键、默认仍 100**(选项里还给了「写死 32」「压低 `max_header_list_size`」「不动」,选这条的理由与 per-IP 防御那条同口径 —— 默认值会误伤合法重客户端,所以默认不动,把旋钮和口径一起交出去)。另外两件一并定了:h2 会话的 `first_request` **不动 vendor**(收益只是停机时少 hold 250 ms),慢盘**不补真挂载读数**(注入延迟已足够说明阈值不用动)。

- **键**:`server.h2_max_concurrent_streams`(`src/config.rs`),`1..=4096`,`0` 直接 error —— 那不是「不限」而是告诉 h2 客户端「一条流也别开」,整条连接的 h2 请求会全废,写成 `0` 的人想表达的几乎一定不是这个。上限 4096 的理由写在常量注释里:这一格 × `max_request_header_size` 是一条连接的头内存预算,而 nginx 的 `http2_max_concurrent_streams` 默认才 128。
- **接线**:`src/main.rs` 里 orbweb 本来就在建 `default_h2_options()`,加一行 `h2.max_concurrent_streams(cfg.h2_max_concurrent_streams())`。**没动 vendor**。
- **验到的是广播出去的帧,不是配置回读**(Linux 容器、release、`nghttp --no-verify-peer -v` 读 `recv SETTINGS`):
  | 配置 | 服务器广播 |
  | --- | --- |
  | `h2_max_concurrent_streams: 2` | `SETTINGS_MAX_CONCURRENT_STREAMS(0x03):2` |
  | 不写这一格 | `SETTINGS_MAX_CONCURRENT_STREAMS(0x03):100` |
  同一帧里还能看到 `SETTINGS_MAX_HEADER_LIST_SIZE(0x06):1114112` = 1 MiB + 64 KiB,与 docs/04 限额表里那条实测口径对上。
- **单测**:`the_h2_stream_cap_defaults_to_what_the_wire_already_advertises`(写 32 读 32;不写必须正好是 `DEFAULT_H2_MAX_CONCURRENT_STREAMS`;`0` 与 5000 各报点名的一行)。
- **文档**:docs/03 加一行(含 3.4 倍那个算法与实测数字),docs/04 限额表那一格从「可配:否」翻成「是」,docs/11 两行同步(并发流那一半从「别人的常量」改成「有键但默认不动」)。
- **跑过**:`cargo fmt --check` 干净;clippy `--all-targets --all-features -- -D warnings` 0 warning;`cargo test --offline --locked --bin orbweb -- config::` 23 passed / 0 failed;容器 release 构建 + 上面两臂的 SETTINGS 实测。

## 6.161 横向功能对照落成 docs/19:别人的空格、开源/付费边界,以及两处自我更正

问题是「查询网络,分析其它网关还有哪些功能」。**orbweb 一侧的每条「✗」都是 grep 出来的**,不是印象:`Cargo.lock` 里 `quinn`/`h3`/`quiche` 计数 0(所以没有 HTTP/3)、`verify_client` 一类符号全仓没有(所以下行 mTLS 没有)、`error_page` 机制不存在(`src/config.rs` 顶部注释明写)、CORS 只出现在 `web/vite.config.ts` 的开发代理里、OpenTelemetry 无依赖。

- **三路 scout 并行的代价**:第一路(Caddy/Traefik/nginx/Envoy/HAProxy)在**生成答案那一刻**被本地模型拒了 —— 202 819 token 需要约 8244 MB,可用 7792 MB,19 分钟白跑,那一行我自己分批查回来;第三路 47m54s 出 629 行(在 Tyk §4.4 截断,TLS/AI 两节和 Portkey/Helicone 没有);第二路 51m19s 出 464 行。**教训:让 scout 做「N 家网关 × 11 功能域」的 web 调研会把本地模型的上下文撑爆,下次要么窄化到单网关,要么自己分批查。**
- **落成**:[docs/19-gateway-feature-map.md](docs/19-gateway-feature-map.md)(138 行、48 条一手 URL、八节:口径 / 功能矩阵 / 阵营边界 / AI 层 / 缺口落点与成本 / 明确不跟 / 撤回与更正 / 未核实清单)。docs/15 加三行 P1(下游 mTLS、边缘鉴权与 CORS、MCP 代理),原 P2「API 鉴权与缓存运维」瘦成只剩缓存运维;TODO 加「功能候选」七条 + 一条待决策(AI 预算的存储);docs/README 索引加一行。
- **两处自我更正**:①**h2 上的 WebSocket 不算缺口** —— Envoy 要走 Extended CONNECT 且 `allow_extended_connect` 仍是 alpha,Pingora 的 `PeerOptions…h1_upgrade = Preserve` 官方自己标「RFC 不合规,风险自负」,orbweb 现在(h2 里不许出现 `Upgrade`,浏览器退回 h1 建隧道)在合规那一侧;②**SSE 不比 HAProxy 3.5 的「自动降缓冲」差** —— `src/proxy.rs` 把 `text/event-stream` 当戴着 200 的无限响应(不计入停机在途、不进慢请求再打一份),`src/config.rs` 还会为「给它开压缩」直接报错。
- **三处最容易看错的边界**(钉进文档,别再口头说错):Caddy 的「企业级限流」不在核心,模块页列在 Non-standard、实现是 `mholt/caddy-ratelimit`,核心 issue #7351 就是在求内置;nginx 的缺口一大半在 Plus,但 **sticky cookie 已随 1.29.6/7 开源**;Traefik 的 JWT/OIDC/LDAP/API key/OPA/Coraza WAF/分布式限流/HTTP 缓存在 Hub,不在开源版。
- **影响 P3 的一条新事实**:Pingora 官方特性页只列「Http 1.x and Http 2」,HTTP/3 不是本层能补的;而 Kong 在官方安全公告里明写「不支持 HTTP/3 或 QUIC」,APISIX 的 HTTP/3 只有下行且标 experimental —— 这一格在 API 网关阵营里不孤立。
- **本轮无代码改动**,未跑 cargo 检查(纯文档)。

## 6.162 下游 mTLS 落地,顺带撞出 LibreSSL 的 32 项签名表上限

TODO 里 P0 第一条。落点照原来的判断:`TlsSettings` 是 `DerefMut<SslAcceptorBuilder>`,**没动 vendor**。

- **键**:`listen[].tls.client_ca`(路径,按「写它的那个文件」解析,与 `tls.cert` 同一条规则)+ `client_auth: off|optional|required`(默认 `off`)。非 `off` 而没写 `client_ca` 是 error(等于每张证书都验不过);写在 `off` 的口上是惰性的 —— 先把文件铺好、下次 reload 再开模式,不吭声。**没有** nginx 的 `optional_no_ca`,也**没有** Caddy 的 `request`/`require` 两档:同一条理由,未验链的 subject 会变成后端当作身份的 `X-SSL-Client-DN`,把客户端自己填的身份递给后端比不给更糟。
- **身份怎么走到请求层**:`SniSelector::handshake_complete_callback` 里读 `peer_certificate()` + `verify_result()`,存进 `SslDigest::extension`(pingora 收任意 `Any`);请求层在 `proxy_upstream_request` 读出来写 `X-SSL-Client-DN` / `X-SSL-Client-Verify`,入站同名头**先删再写**,不受 `proxy_headers` 影响。访问行加 `mtls=` / `mdn=`,JSON 加 `mtls` / `client_dn`(24 → 26 键)。`mtls=` 没有 `fail` 这一格:验不过的证书由 openssl 结束握手,那一发不成为请求。
- **subject 的写法换了一次**。第一版手拼 `entry.object().to_string()`,出来是 `commonName=bot,organizationName=lab` —— wrapper 的 `ObjectId: Display` 用长名,而文档与 nginx `$ssl_client_s_dn` 的口径是 RFC 2253。现在交给 openssl 打:`X509_NAME_print_ex` + `XN_FLAG_RFC2253`。两个坑:① `openssl` wrapper 的 `bio` 模块是私有的、`openssl-sys` 既没绑这个打印函数也没带 `XN_FLAG_*` 宏,所以函数与 flag 值都在本地声明(`foreign-types` / `openssl-sys` 因此从 dev 依赖挪到正常依赖);② 我第一版按 pre-1.1 的老位值算 flag(`SEP_COMMA_PLUS=1`、`DN_REV=8`),链进来的 openssl 4.1.0 直接返回 `-1`。新增的单元测试把三条钉住:短名 + 最具体在前、值里的逗号转义、`中` 打成 `\E4\B8\AD`(所以 DN 恒为 ASCII,`X-SSL-Client-DN` 的 header 校验只是保险,不是常路)。
- **撞到的真 bug**:macOS 自带 `curl`(LibreSSL 3.3.6)对 `optional`/`required` 口一律 `tlsv1 alert decode error`,`off` 口一切正常,`--tls-max 1.2` 又正常。用 `openssl s_client -msg` 把两边的 CertificateRequest 逐字节对出来:

  | 服务端(同一台机、同一个客户端) | CertificateRequest 里的签名算法 |
  | --- | --- |
  | `openssl s_server -Verify 1` | 21 项 |
  | orbweb(用 openssl 默认表) | **33 项**,末尾 12 项是 SLH-DSA(`0x0911`–`0x091c`) |

  LibreSSL 对签名算法表有 **32 项硬上限**,超了就 `decode_error`,连接死在握手里、一个字节 HTTP 都不发([libressl/portable#1446](https://github.com/libressl/portable/issues/1446);同一件事在 ClientHello 侧是 [libressl/portable#1453](https://github.com/libressl/portable/issues/1453) 与 [openssl/openssl#33967](https://github.com/openssl/openssl/issues/33967),客户端侧复现 [egao1980/http-server-protocol#91](https://github.com/egao1980/http-server-protocol/issues/91))。TLS 1.2 不带这张表,所以只有 TLS 1.3 中招。修法:`tls::set_client_sigalgs` **只在会发 CertificateRequest 的口上**声明 10 项(RSA / RSA-PSS / ECDSA × SHA-256/384/512 + ED25519),`off` 口照旧用默认表;后量子客户端证书故意不收(现在没有 CA 签这种客户端证)。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **452 passed / 0 failed**(macOS);`tmp/mtls_check.sh` **26 项断言全绿**;`tmp/m2_check.sh` **338 passed / 0 failed**(这两个头没碰坏反代与访问行)。**没跑**:Linux 容器复跑、部署机 —— LibreSSL 那条只在 macOS 上量得到。

## 6.163 forward-auth 落地:第五道闸,以及「peer 上的超时对手写会话无效」

TODO 里 P0 第二条。口径照 docs/19 那一行,但落地时改了三处设计(见下)。新文件 `src/auth.rs`(~880 行,含 12 条单测),闸门接在 `run_gates` 末尾。

- **键**:`locations[].auth_request`,untagged 两种写法 —— 字符串就是那个 URL,映射是 `{url, timeout, pass_headers, ca_file}`(`deny_unknown_fields`)。**只有 location 级**,没有站点级:要整站就写在 `path: /` 上,前缀匹配下那一条就是全站。它是一道闸不是一个动作,光有它的 location 仍要写 `upstream`/`return`/`root` 之一(单测 `a_gate_is_not_an_action` 钉住)。URL 口径:`http(s)://host[:port]/path[?query]`,拒 userinfo、fragment、无路径、端口 0、空格与控制符;**`https` 上必须写域名**(证书按名字校验),`http` 上 `127.0.0.1`、`[::1]:9000` 是正经写法(sidecar)。URL 里的 query 只算它自己的,客户端的 query 走 `X-Forwarded-Uri`。
- **落点先撞了一堵墙**:`pingora_proxy::HttpProxy` 的 `client_upstream` 是私有字段(`vendor/pingora-proxy/src/lib.rs:190`),hook 里拿不到连接池;pingora 自己的 `subrequest` 设施(`lib.rs:1545-1573`)是把请求灌回**同一个 proxy app**,不能对任意外部主机用。所以自带一个 `connectors::http::Connector`(在 `Orbweb::new` 内部构造,不加参数、不搞全局,每监听一份池),用 `get_http_session` / `release_http_session` 自己做复用 —— `release_http_session` 内部会 `respect_keepalive()` + `reuse()`,不可复用它自己关。
- **真坑:`peer.options.read_timeout` / `write_timeout` 对手写的 client session 完全无效。** `HttpSession::new` 把这两个值置成 `None`,peer 上只有 `connection_timeout` 起作用;pingora 自己在 `vendor/pingora-proxy/src/proxy_h1.rs:43-44` 就是写完 peer 再 `session.set_read_timeout/set_write_timeout` 的。照 peer 写的后果是 `timeout: 1s` 静默变成「读没有上限」—— 一个不回的鉴权服务能把请求挂到天荒地老,而 `check` 与单测都看不出来。夹具里 `/slow`(鉴权服务睡 5 秒)那条断言等的就是这一条:实测 1 秒返回 502。
- **`HttpPeer::new` 内部是 `to_socket_addrs().unwrap()`** —— 主机名解析失败是 panic,不是错误。所以地址在**每次新建连接**时自己 `tokio::net::lookup_host`(IP 字面量走快路径),配置里不解析:一是 `orbweb check` 会跑 `SiteTable::build`,预检不能依赖外网;二是不做 DNS 缓存就不用自己决定 TTL。
- **h2 客户端会让请求行变成 `HTTP/2.0`。** 子请求的头是从客户端那份克隆来的,不 `set_version(Version::HTTP_11)` 就会把 `HTTP/2.0` 写进发给鉴权服务的 h1 请求行,对面解析不了。夹具里 TLS+h2 那一段(实测 `http_version=2`)钉住它,单测钉住 `build_request` 出来的版本。
- **头转发不给白名单**:默认转发客户端全部请求头,只减逐跳那十格(`Connection`/`Keep-Alive`/`Proxy-Connection`/`TE`/`Trailer`/`Transfer-Encoding`/`Upgrade`/`Expect`/`Content-Length`/`Host`)。`Content-Length` 与 `Expect` 不是洁癖 —— 子请求永远是 GET、不带体,留着它们等于让鉴权服务等一批永远不来的字节。`X-Forwarded-Method/Uri/Proto/Host` **无条件改写**(客户端那份先丢),否则鉴权决定做在谎话上。`append_header` 因为 `size_hint` 装不下而失败时,整个子请求作废走 `Unreachable`(→502):不能让鉴权服务看一份被悄悄削掉几行的请求就作出放行决定。
- **`pass_headers` 是「鉴权响应头 → 后端请求头」**,不是 Traefik 那种转给客户端 —— 它是 nginx `auth_request_set` + `proxy_set_header` 的等价物,不需要写变量。名单里的名字**无条件先删**再写鉴权服务给的值,它没回也删:留着客户端那份等于允许客户端自报身份。实现上在 `upstream_request_filter` 末尾做,不 drain `ctx.auth_pass`,所以重试幂等。
- **顺序与缓存**:第五道,排在 `limits` → `ai_proxy` 密钥 → `basic_auth` → `access:` 之后 —— 前四道全在本地,本地能答的请求不该花一次网络往返,被 ACL 拒掉的地址更不该替它敲鉴权服务的门。这道闸跑在 `request_filter` 里,而响应缓存的读取在回源路径上,所以**缓存绕不过它**:夹具先把一发 200 存成 `X-Cache: HIT`,再撤 `X-Api-Key` 让鉴权服务改口,客户端读到 403。
- **访问行加 `auth=`**(JSON 26 → 27 键,`user` 之后):`ok` / 那个非 2xx / `502`;没配闸门的 location 上文本省略这一格、JSON 是 `null`。`status` 已经带着那个数字,这一格说的是**哪一道闸**给的。透传走新加的 `respond_passthrough`(自己算 Content-Length、盖 rid 与 Server、套 location 的 `response_headers`),不复用 `respond_error` 的模板。
- **与当初设想不同的三处**:`headers?` 白名单没做(理由同上)、`body?` 没做(转体要先把整个体收下或拆流,而闸门前头就是流式回源与 `max_body_size`)、超时不借 location 的 `read_timeout`(`auth_request.timeout` 默认 1s,连接/写/读各一段)—— 一个数只管一件事。透传的体截到 **64 KiB**,超出不读不转并 warn。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **468 passed / 0 failed**(452 → 468,新增 `src/auth.rs` 12 条 + `src/config.rs` 4 条);新夹具 `tmp/auth_check.sh` **62 项断言全绿**(两个监听:明文 h1 + TLS/h2;`tmp/auth-gate.py` 桩件的路径就是裁决);`tmp/m2_check.sh` **338 passed / 0 failed**(没碰坏反代与既有四道闸)。
- **Linux 容器复跑**(2027-01-02,`owlinux` / rust:1-bookworm,aarch64,10 核):`cargo build --offline --locked --all-features` 之后 `BIN=/target-linux/debug/orbweb` 跑这两套夹具 —— `tmp/auth_check.sh` **62 项断言,62 过 / 0 红**;顺带把 6.162 欠的那条补上,`tmp/mtls_check.sh` **26 项断言,26 过 / 0 红**。容器里的 `curl` 是 7.88.1 + **OpenSSL 3.0.22** + nghttp2,所以这一遍**量不到** LibreSSL 那条(32 项签名表上限只在 macOS 的系统 `curl` 上撞得出来),它证明的是「不是 macOS 特有」而不是「签名表没问题」。夹具跑在容器内 `/tmp/orb`(`git archive HEAD` 导出的已提交树)—— `/src` 是只读挂载,而两套夹具都要写 `tmp/` 下的配置、PKI 与日志。`/target-linux` 是可写卷,产物落那里。
- **部署机复跑**(2027-01-02,`xg`:Ubuntu 24.04.4 / kernel 6.8.0,x86_64,4 核 7 GiB,`cargo 1.101.0`,`curl 8.5.0 + OpenSSL 3.0.13 + nghttp2`,`python3 3.12.3`):`tmp/auth_check.sh` **62 项断言,62 过 / 0 红**;`tmp/mtls_check.sh` **26 项断言,26 过 / 0 红**。这台机的 curl 同样是 OpenSSL 栈,LibreSSL 那条在这里仍然量不到 —— 三遍(macOS / Linux 容器 / 部署机)合起来才把「行为不依赖平台」与「签名表只在 macOS 上验过」两件事分别钉住。
- **部署机上跑夹具的三条前提**:① 树走 `git archive HEAD` 传到 `/root/orbweb-fa`,`CARGO_TARGET_DIR=/root/orbweb-fa-target`,**不碰** `/home/orbweb`(线上那份 5ac091f 的克隆)与 `/usr/local/bin/orbweb`;② `git archive` 不带构建产物,而 `build.rs` 要求 `web/dist/index.html` 与一个 JS 资源(UI feature 嵌进二进制),第一次编译就死在这一句 —— 把 mac 上同一份 `web/dist`(1.6 MB)传过去才过,依赖 232 个编译单元、`nice -n 15 -j 2` 约 8 分钟;③ 先对端口:活体在听 `80`/`443`/`127.0.0.1:18080`,两套夹具要的是 `18443`–`18446`、`18450/18451`、`18901/18902`,不重叠。跑完活体仍 `active`、`443` 答 404(裸 IP 应得)、`18080/healthz` 200、`journalctl -p err` 无新条目,夹具进程无残留。
- **夹具自身的坑**:`cat > cfg <<YAML` 是**会展开的** heredoc,YAML 注释里的反引号被当成命令替换跑了(第一次跑刷出两行 `X-Not-Sent: command not found`,而 YAML 里那两行注释被吃掉)。要写带反引号的中文注释就换成「」。

## 6.164 部署机装上 a6ee411,顺手量出 restart 的排队窗口是 2.6 s 而不是 0.25 s

线上还停在 `5ac091f`,mTLS 与 forward-auth 落地了却没上线。这一节是把它装上去的过程,以及装的时候撞出来的一个口径更正。

- **递代码**:`xg` 连不上 GitHub,仓库既有的做法是递 bundle —— `git bundle create … dab453b..main`(137 KB,`dab453b` 是 `/root/orbweb-src` 的 HEAD 且是 main 的祖先,`git merge-base --is-ancestor` 先确认过),在那边 `git fetch <bundle> main && git merge --ff-only FETCH_HEAD` 快进到 `a6ee411`。`web/dist` 得从 mac 递:那台机没有 `web/node_modules`,而 `build.rs` 要 `web/dist/index.html` 与一个 JS 资源(UI feature 嵌进二进制)。release 构建 5m44s(`nice -n 15 -j 2`,给活体留算力)。
- **装机前的对照**:`新二进制 check -c /etc/orbweb/orbweb.yaml` 与旧二进制的输出 **一字不差**(现网配置没用任何新键,行为不该变);现网是 `access_log: format: text`,所以新增的 `auth=` 那一格在没配闸门的 location 上连符号都没有。
- **换进程**:`cp -a` 备份成 `orbweb.prev-20270102-0454` → `install -m0755 … .new && mv -f`(原子替换,不原地覆盖正在执行的文件)→ `systemctl restart orbweb`。socket activation 下端口不关:MainPID 3599659 → 3703421,`sha256sum /proc/<MainPID>/exe` 等于新二进制,journal 里 err 级 0 条,继承 fd 的日志行在,访问行照旧。装完 www / book / mj / ws 四个站 200、`/readyz` 200、`18080/healthz` 200。
- **量出来的窗口**(见 [docs/05](docs/05-operations.md) 那张表后面的更正):四路无间隔探针,**0 次 `ConnectionRefused`、0 次被硬切**,但 `Stopping → Stopped` 是 **2.07 s**(旧进程退场),`Started` 之后新进程 10.53 认领 fd、10.92 起服务 —— **约 2.6 s 没人 accept**,连接全排在 accept 队列。探针那 4 发 `000` 是量法自己的 `-m 2` 卡在窗口里,不是服务端错。
- **两条待办**:① **`stop` 那 2.07 s 恰好等于 `shutdown_drain: 2s` 的预算**,像是把预算当固定睡眠用了 —— 要查「排空早就完成,为什么还等满预算」;② 这 2.07 s 是旧进程花的,与这一版无关。(**① 的推断已于 6.168 作废**:门是提前开的,那 2 s 花在 grace 里,而睡满预算会留下另一句日志,它没出现。)
- **备份按 docs 的口径收成两个**(按内容去重后留最近两个不同版本):删掉 8 个 ≈ 225 MB。**新键一个都没启用**:现网没有 `auth_request`/`client_ca`,这次只是把能力装上去,要用得先定鉴权服务与客户端 CA。

## 6.165 给 `auth_request:` 装上可观测性:三种裁决分开数,只有 `unreachable` 该告警

6.163 装了一道 fail closed 的闸,却没给它任何指标:鉴权服务挂掉在 `/metrics` 上和「后端 502 变多」长得一模一样,只能靠人翻错误日志。这一节补的就是这一格,顺带把 docs/15 那行 P0 里能独立落的部分先落掉。

- **两个族**:`orbweb_auth_request_total{listener,site,verdict}`(`allow` / `deny` / `unreachable`)与 `orbweb_auth_request_duration_seconds{listener,site}`。裁决直接来自 `src/auth.rs` 的 `Verdict`,一一对应,没有第四种状态。
- **记在 `run_gates` 里,不记在 `authorize()` 里**:后者不知道这是哪个站点,而标签 `site` 是这一族有用的全部理由(一台鉴权服务服务三个站,只有它能回答「是哪个站被挡住了」)。计时把「连 + 写 + 读」整段算进去,与 `timeout:` 的口径一致 —— 那个超时本来就是逐段的,指标要能对着它告警。
- **两条口径直接抄缓存那一族**:① 标签集合编译期定死(`AUTH_VERDICTS` 是常量数组),拒绝原因、鉴权服务地址、后端回的状态码**都不进标签** —— 基数由配置里的 location 数天然限定,不会随流量长;② 一次都没问过鉴权服务的站点**整族不发**,发了零会被读成「这里有一道从不拒人的门」。
- **直方图沿用请求耗时那套桶**(0.002 … +Inf,13 格),没另开一套:`timeout:` 默认 1s,正好落在 0.5 与 2.5 之间可见的区间里。
- **告警口径写进 docs/10**:`rate(orbweb_auth_request_total{verdict="unreachable"}[1m]) > 0` 是要告的那一格;p99 爬到 `timeout:` 附近是早期信号,比 502 先到。
- **验证**:单测 `an_auth_gate_counts_its_three_verdicts_apart`(三种裁决各一格、累计桶、family 开关);`tmp/auth_check.sh` 加了 5 条断言,它现在自己起一格管理口抓 `/metrics`,**67 项全绿**;`cargo fmt --check` 干净、`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净、`cargo test --offline --locked --all-features` **469 passed / 0 failed**。
- **没做**(docs/15 那行 P0 剩下的):每后端耗时/错误、故障转移原因、连接新建与复用。现在只有 `orbweb_upstream_duration_seconds`(按上游组)、`attempts` 之和与 `orbweb_backend_healthy` —— 「组里哪一台在慢、为什么转移到它、连接是新建还是复用」还是看不见。

## 6.166 CORS:预检谁答、401 上为什么也要盖跨源头

`location.cors: {origins, methods, headers, credentials, max_age}`,`src/cors.rs` 一个新模块 + `run_gates` 里一道预检闸 + 响应路径上盖头。形状照 `auth_request` 那套走:`CorsConfig`(untagged 之外的普通映射,`deny_unknown_fields`)→ `Cors::compile`(校验 + 预拼答话)→ `Location.cors: Option<Arc<Cors>>`,`check` 与运行期走同一个 `compile`。

- **预检(`OPTIONS` + `Origin` + `Access-Control-Request-Method`)由 orbweb 答 204,不回源**,而且**排在 `basic_auth` / `ai_proxy` 的客户端密钥 / `auth_request` 之前**。理由不是省事:浏览器发预检时不带 `Authorization`,也不带它打算发的自定义头(只在 `Access-Control-Request-Headers` 里报名字),让预检过那道门等于每次跨源调用先撞一次 401。它仍排在限速之后、并且自己查一遍准入 —— 预检是真实请求,花真实算力,被封的地址不该白拿一份答话。
- **实际请求盖头不看状态码,闸的拒答也盖。** 这是这一节里唯一动到既有代码的一处:`basic_auth` 的 401 与两处限速拒答原来把 `location` 传成 `None`(闸的拒答不套站点装饰头),现在传 `location`,并新增 `respond_error_cors` 给 ACL 的 403 与 `auth_request` 的 502 用。**这不是行为变更**:`apply_location_headers` 那套状态码筛选本来就会把 `response_headers`/`clear_response_headers` 挡在 401/403/429 之外,传进去只多盖了 CORS 头。少了它,一个跨源前端在 401 上只看得见「CORS 错」,永远读不到「要登录」这个答案。
- **回具体源时 `Vary: Origin`,并且缓存键自动带上 `Origin`。** 缓存键本来是 `scheme://host/path?query`,里面没有 Origin:存下 A 源的那份就会发给 B 源,浏览器把 B 拒掉,而日志里一切正常。所以 `cache_key_callback` 里加了 `origin=` 一段(只在该 location 配了具体源时;配 `*` 的所有源同一份答话,不分份也不 Vary)。这一条不需要用户再写 `cache.vary: [Origin]`。
- **预检被拒是 403,且不盖任何 CORS 头**(源、方法、报上来的头名有一样不在表里,或地址在准入名单之外)。回一份 204 再让浏览器自己猜为什么没有 `Access-Control-Allow-Origin`,是给自己找案子查。
- **`check` 里就拦的写法**:`credentials: true` 与 `origins: ["*"]` 互斥(浏览器一定判失败,那种配置是死的)、源必须写全 `scheme://host[:port]` 且不带路径或尾斜杠(浏览器发来的 `Origin` 永远没有,写了就永远匹配不上)、`*` 不得与具体项并列(`origins`/`methods`/`headers` 三处同一条理由)、空列表、不是 HTTP token 的方法名或头名。
- **一处口径是自己撞出来的**:`headers` 空表时原本会发一行空的 `Access-Control-Allow-Headers:`;现在两边都空就不发这一格。同一条断言钉住(`a_method_wildcard_mixed_with_a_list_and_an_empty_header_list_are_caught`)。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **476 passed / 0 failed**(新增 `src/cors.rs` 7 个单测,含字段全表覆盖那条 —— 新键同时进了 docs/03 的字段表和 `conf/full-example.yaml`,否则那条覆盖测试会红)。新夹具 `tmp/cors_check.sh`(已加 `!tmp/…` 白名单)**50 passed / 0 failed**:预检的六种答法、`basic_auth` 之后预检仍 204 而 401 上仍有 `Allow-Origin`、两个源各自 MISS 而同一源第二次才 HIT(缓存键的证据)、预检也吃限速、被封地址拿不到答话、五种坏配置在 `check` 里被拒。回归面跑了三套:`tmp/auth_check.sh` **67 passed / 0 failed**(闸的拒答那条路径)、`tmp/m2_check.sh` **338 checks passed / 0 failed**(基本认证与限速的既有断言,`None` → `location` 那处改动就在它们头上)、`tmp/metrics_check.sh` **61 checks passed / 0 failed**。
- **没做**:`expose_headers`(要暴露后端响应头直接写 `response_headers`,不为跨源开第二条平行通道)、站点级 `cors` 继承(要整站就写在 `path: /` 上,与 `auth_request` 同一条理由)、非预检的 `OPTIONS` 仍回源(那是后端自己的事)。

## 6.167 每后端那一族:组的平均数回答不了「组里哪一台」

docs/15 那行 P0 的后一半:`orbweb_backend_duration_seconds{upstream,backend}`、`orbweb_backend_failures_total{upstream,backend,reason}`、`orbweb_backend_connections_total{upstream,backend,reused}`。记账点全落在既有的分支上,没新增系统调用也没新增分配。

- **耗时记的是「这一次尝试」,不是整条请求。** `account_upstream_time` 本来就在成功与失败的各个出口上被调(五个调用点),它手里既有 `ctx.upstream_start` 也有 `ctx.backend`,所以每后端那一格就在它里面顺手记一笔。组上那一格仍是整条请求的总账,于是对账口径是硬的:**各后端 `_count` 之和 = 组上的 `_count`**,夹具里钉了这一条。
- **`reason` 只有 `connect` 与 `status` 两档**,因为网关决定「不要这个后端」的地方只有这两处:`fail_to_connect`(连接或写失败)与 `response_filter` 里状态码命中 `next_upstream.statuses` 那一段(答话被丢、换下一台)。后端回了个客户端看得见的 500 不记在这里 —— 那是它在答话,不是它失败;把它算进来,这一族就再也不能用来判断「该不该摘这台」。
- **`reused` 来自 pingora 的 `connected_to_upstream` 钩子**(`pingora-proxy-0.9.1/src/proxy_trait.rs:695`,`proxy_h1.rs:216` 与 `proxy_h2.rs:383` 各调一次),orbweb 以前没实现过它。`reused="false"` 一直涨说明到后端的 keepalive 没发生:要么上游连接池开小了,要么后端在关空闲连接 —— 两种都表现为回源变慢,而在组的指标上完全看不出来。
- **`Arc<BackendMetrics>` 在建 `UpstreamView` 时按当时的后端集合一次性做好**(`pool.rs` 里一个 `BTreeMap<String, Arc<…>>` 加一个 `backend_metrics(&Backend)` 查找),而不是每个回源请求去注册表里 `get`:这一格每个请求都要摸一次,而注册表是一把全局锁。地址不在表里(域名后端换过地址)才落到注册表兜底,那条路本来就不是热路径;注册表同时负责把不再使用的地址按 `RETIRED_RETENTION` 老化掉,所以 DNS 翻脸不会让序列无限长。标签只有配置里的组名与地址,基数由配置限定,不随流量长。
- **单测撞出一个真错**:`connection(reused)` 里写成 `usize::from(!reused)`,把新建与复用两档记反了。夹具那条「新建 + 复用 = 尝试数」的对账断言**看不见**这个错(两档加起来不变),是 `a_backend_keeps_its_own_time_failures_and_connections` 里按档位断言具体计数的那两条把它钉住的 —— 对账类断言守得住总量,守不住标签贴错。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **477 passed / 0 failed**(新增一个每后端的单测)。`tmp/metrics_check.sh` **66 passed / 0 failed**(新增 5 条:两边对账两条、两个后端各两格连接序列、`reused="true"` 有数、杀掉两台后端后 `reason="connect"` 涨到 3);回归 `tmp/auth_check.sh` **67/0**、`tmp/cors_check.sh` **50/0**、`tmp/m2_check.sh` **338 checks/0**。**没跑**:`clientsim/harness.sh` 全量与部署机实机(这一族不改任何对外行为,只多写计数)。
- **没做**:追踪采样与导出(docs/15 那行验收重点的第三条)—— 现在全是 Prometheus 抓取式,没有 span,一次跨过几跳的请求在指标上仍是各段独立的计数。

## 6.168 「停机为什么等了 2 秒」:推断是错的,于是让日志自己说

起因是 TODO 里我自己写下的那条 —— 部署机 `Stopping 08.259 → Stopped 10.329` = **2.07 s**,而 `shutdown_drain: 2s`,数字对得太整齐,于是写下「像是把预算当成固定睡眠用了」。

- **同一次重启的 journal 直接否掉了它**:`Graceful shutdown: grace period 5s starts`(04:54:08)→ `Grace period ends early: the drain gate reports nothing outstanding`(04:54:10)→ 随后每一个 service runtime 都在 **8.4 ms 以内**退完(`BG admin` 0.9 ms、两个 HTTP 服务 8.4 ms / 1.6 ms)。睡满预算会留下「runtime 没在预算内退出」那一类句子,而 journal 里一条都没有。所以那 2 s 是花在 grace 循环里、门一开就走,不是睡满 `shutdown_drain`。
- **本地把两种可能分开复现**:① 每 20 ms 连打探针再 SIGTERM → 门只多等 **320 ms** 就放行,理由是「刚接过连接」那 250 ms 沉降窗口。accept 循环在广播那一瞬就 `break`(`vendor/pingora-core/src/services/listening.rs` 的 `select!` 写着 `biased`,shutdown 分支在前),**流量按不住门**。② 挂一条 4 s 的有界请求再 SIGTERM → 停机 3.07 s,门一直等到它跑完。能把 grace 拖到秒级的只有在途请求。
- **真正缺的是证据而不是修复**:旧日志只说「提前离开 grace」,不说等了多久、也不说等的是谁,所以「2.07 s ≈ 预算」这种巧合根本无从反驳。于是补三行:
  - `src/onexit.rs` 的排空门只在**边界**上说话 —— 从「不欠」变「欠」时记 `排空门:等在这里 —— 2 个请求在途, 7 ms 前刚接过连接(还没成为请求)`,从「欠」变回「不欠」时记 `排空门放行:等了 320 ms`;从来没欠过(空闲停机)就一行都不记。判定拆成纯函数 `gate_reason(held, since_accept)`,为的是能在并发测试里钉住。
  - `vendor/pingora-core/src/server/mod.rs` 的 grace 循环:提前离开那句补上 `after <dur>`;睡满预算改成 `warn!("Grace period spent its {exit_timeout}s budget with the drain gate still busy: …")` —— **这一句才是「有人要被切」的信号**,和「提前离开」是两种停机,以前只有后者会说话。
  - 顺手删掉 `onexit::busy()`:门改读 `gate_reason` 之后它只剩测试在用。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **478 passed / 0 failed**(新增 `the_gate_names_who_it_is_waiting_for`)。`tmp/shutdown_check.sh` **18 passed / 0 failed**(13 → 18:空闲那次要求「连理由都不必有」并有带时长的 grace 行、有界在途那次要求门点名「1 个请求在途」且报出等待时长、`grace_period: 2s` 配 6 s 传输那次要求出现 budget warn)。**没跑**:实机再重启一次看新日志(等下一次上线窗口)。
- **口径落进文档**:docs/05 新增「停机为什么等了这么久:三行日志自证」,并把 6.164 那条错误推断就地标注作废;TODO 那条划掉。

## 6.169 熔断:整组在失败时先不回源,以及一个自己把闸焊死的清零

TODO 里那条 P1(开源阵营 Traefik/APISIX/KrakenD CE/Envoy 都给了,只有 Kong 收费)。orbweb 原来只有 `passive:` 的「按次失败冷却」——那是**一台后端**的粒度:后端全坏时每条请求仍要把整组试一遍才回 502,客户端等满超时,后端还在挨打。

- **落点**:`upstreams.*.circuit: {enabled, error_rate, minimum_requests, window, open_for, probes}`,默认 `enabled: false`(现有配置一字不改;`ai_proxy` 合成的上游也留 `circuit: None` —— 供应商回的 429 是它自己在限流而不是它病了)。实现是 `src/pool.rs` 末尾的 `Breaker`(`Mutex<BreakerState>` + 一个 `AtomicBool` 快路 + `AtomicUsize` 探测位),挂在 `UpstreamView` 上,所以一个上游组一个闸。
- **原计划「复用 `src/limits.rs` 的分片计数」被否掉了**:那张表是惰性令牌桶,按 key 记账、老化靠「静默且补满」,而这里要的是「一个上游一组滚动窗口 + 开闸时整组清零」——键空间本来就只有一个,分片与老化全是多余的复杂度。
- **记账点三处**:连接或写失败(`fail_to_connect`)、请求已发出而回源方向失败(`error_while_proxy` 里 `esource == Upstream` 那批,含状态码命中 `next_upstream.statuses` 被丢弃的那发 —— 它从 `response_filter` 返回后正是走这个钩子,`vendor/pingora-proxy/src/lib.rs:559`)、探测本身。**下游方向不算**:客户端撤走与我们写不出去也走 `error_while_proxy`,记进去等于让访客刷新页面在给后端记过。成功记在 `response_filter` 里 `note_success` 旁边。
- **拒答的形状**:`upstream_peer` 在选后端**之前**问闸(`src/proxy.rs:1218`),`Shed::Open` 就 `Err("circuit breaker open")`,`fail_to_proxy` 认出 `ctx.breaker_shed` 后回 **503 + `Retry-After`**(剩余秒数,至少 1)。为什么不是 502:502 是「我没打通」,503 是「暂时别再来」,后者配 `Retry-After` 才有意义。`suppress_error_log` 对这一类直接压掉 —— 开闸期间每个访客都落一条 ERROR 正是这一刻最不该发生的事。顺带两个真 bug:
  - `logging` 里 `group.metrics.record(..., ctx.attempts.max(1))` 会把一发都没试的请求记成「一次 0 秒的上游调用」,注释写的「never reached an upstream is not counted here at all」以前并不成立;改成 `attempts > 0` 才记。
  - `err=` 前面带一个空格(`pingora-error` 的 `chain_display` 先写方向再写 `" " + 类型名`,`ErrorType::Custom` 的方向是空串),于是访问行是 `err=" circuit breaker open"`;在写字段的地方 `trim()` 掉,行里别的字段都没有这种空白。
- **自己踩到的那个**:开闸与合闸里各有一句 `self.probes.store(0, …)`。看着像「重置状态」,实际是把**还活着的探测守卫**的位子抹掉了 —— 那条请求结束时 `Drop` 把计数减成 `usize::MAX`,探测位从此永远占满、闸再也出不来。单元测试第一版没抓到它(断言排在守卫 `drop` 之前)。改法是**任何地方都不重置探测位计数**,位子只由 `ProbeGuard::drop` 归还;测试改成「探测失败 → 守卫还回去 → 下一期照样放得进探测」才真能钉住这条。
- **观测**:三族 `orbweb_upstream_breaker_open` / `orbweb_upstream_breaker_transitions_total{to}` / `orbweb_upstream_breaker_shed_total`,**只有开过闸的上游发样本**(与缓存、auth 两族同一条理由:发零会被读成「有一道从不跳闸的闸」);`/status` 的 upstream 条目加 `circuit_open`(「后端健康但闸开着」是两种都要看的状态,而指标要等抓取)。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **479 passed / 0 failed**(新增 `a_breaker_opens_only_on_enough_evidence_and_closes_on_a_probe`)。新夹具 `tmp/circuit_check.sh` **27 checks / 0 failed**(开闸 → 503 带 `Retry-After` → 被拒的请求一发都没到后端 → `/status` 报 `circuit_open` → 半开探测合闸 → 二次开闸 → 探测失败再开)。回归:`tmp/metrics_check.sh` **66 / 0**、`tmp/auth_check.sh` **67 / 0**、`tmp/cors_check.sh` **50 / 0**、`tmp/m2_check.sh` **338 / 0**。**没跑**:部署机(这一版还没上线,`xg` 上的构建树仍停在 `a6ee411`)。
- **文档**:docs/03 加 `circuit` 行与 `### circuit` 小节(字段覆盖测试要求 `conf/full-example.yaml` 同时有这七个键)、四条 `check` 错误进错误表、时长字段清单加 `circuit.window`/`open_for`;docs/04 新增「熔断(`circuit`)」一节(三层分工表、什么算一次失败、半开、拒答三条口径);docs/10 三行 + 发样口径 + 告警口径 + 验收步骤;docs/15 那行 P1 标部分已落、故障处理那条写清四条边界怎么定的;docs/19 矩阵与缺口表;TODO 打勾。

## 6.170 对外流量切分:桶要点在固定的空间上,不然加权重会把老用户挤出去

TODO 里那条 P1(docs/15 的灰度 / 蓝绿那一行)。以前 `weight` 只在**一个 upstream 内**摊后端,新版本只能「再建一个 upstream 但没人引用它」。

- **落点**:`locations[].split: {key, salt, rules, weights}`,新模块 `src/split.rs` 编译成「钉桶规则 + 累计点线段」,`src/proxy.rs` 在选定 location 的那一趟里问它一次(`src/proxy.rs:1132`),拿到的组名直接喂给 `pools.get` —— 于是访问行的 `upstream=`、指标的 `upstream` 标签、熔断、`least_conn`、健康检查全都自动跟着走,不需要「版本」这个新概念。整块在 location 里,所以是热加载。
- **第一版是错的,而且错得看不出来**:桶按 `(累计权重, 组名)` 排,身份点取 `hash % 权重合计`。单元测试(十万个身份、两次切同一份配置)照样全绿,因为**同一份配置**下它确实稳定。真机夹具把灰度从 10% 加到 50%,60 个身份里有 5 个从 canary 掉回 stable:分母变了,每个人的点都被重新映射,老灰度用户被整片挤出去。改成**固定的 10000 个点**(`const POINTS`),权重先按最大余数法摊到这些点上,线段永远铺满同样的 10000;加权重只是把边界往左挪,已在中段的人不动。单元测试补了「加权重后 `moved_out == 0`」与「换盐才重洗」两条,夹具补了真 reload 的同一批身份对账。
- **排查过程值得记**:夹具报「5 个被挤出去」时我先怀疑的是 reload 期间新旧两代并存。把两次探测拆成**两个独立进程**跑,结果逐字节复现同样的错,于是排除了热加载;再直接对同一个身份连打十次,同一代内完全确定 —— 最后才发现是夹具跑的是**改代码之前构建的 `target/debug/orbweb`**:`cargo test` 只重建测试用的 bin,不带 `--test` 的那个二进制没重编。所以这一条既是设计教训也是操作教训:改完 `src/` 要用夹具验之前,先 `cargo build`。
- **其余四条口径**:
  - **切不出来就不切**。`key` 指向的头/cookie 不在请求上时返回 `None`,这一发走 location 自己的 `upstream`。把无身份的请求哈希成一个空串,会把它们整片灌进同一个桶,而这是上线当天才会看见的那种错。夹具里「十条无身份请求全在 stable」钉住它。
  - **点空间也定死跨进程**。`std` 的 `DefaultHasher::new()` 是定种的(两个独立进程实测逐人一致),所以多台机器配同一份 `salt` 与同一份权重顺序就是同一份桶,不需要共享状态。
  - **钉桶条件只认精确值**,`header` 与 `cookie` 是「与」,同名多头按不命中处理;而 `key: header:<客户端自己能写的头>` 在 `check` 里 warn —— 任何人都能发一个 `X-Beta: 1` 把自己钉进灰度桶,那叫自助上灰度。算数的来源是 mTLS 的 `X-SSL-Client-DN`、`auth_request` 的 `pass_headers`、`X-Forwarded-For`、或 `key: ip`(docs/15 的「只信任经过认证的身份或可信前置提供的头」)。
  - **缓存按桶分键**。配了 `split` 的 location,缓存键自动带 `bucket=<组>`(与 6.166 的 `origin=` 同一处、同一条理由)。夹具让 canary 桶先填 `/cached/`,再由 stable 桶来读,拿别人的存体就是分键没做。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **482 passed / 0 failed**(新增 `src/split.rs` 三条:稳定性 + 只动边界 + 换盐重洗、无身份不切、规则先于抽签)。新夹具 `tmp/split_check.sh` **15 checks / 0 failed**(两台后端各自报名字,分桶看得见;9:1 的份额、同身份十次同桶、钉桶、无身份回退、缓存分桶、reload 加权重后「一个都没被挤出去」、四条 `check` 断言)。回归 `tmp/metrics_check.sh` **66 / 0**、`tmp/m2_check.sh` **338 / 0**、`tmp/cors_check.sh` **50 / 0**、`tmp/auth_check.sh` **67 / 0**。**没跑**:部署机(未上线)。
- **文档**:docs/03 加 `split` 行与 `### locations[].split` 小节(七个键同时进 `conf/full-example.yaml`,否则字段覆盖测试会红);docs/04 新增「对外流量切分(`split`)」一节(想做什么 → 怎么配的对照表、四条口径);docs/15 那行 P1 标已落、关键语义的「分流」四条逐条回答;docs/19 矩阵与缺口表;TODO 打勾。

## 6.171 自定义错误响应:换正文,但不换掉协议要求的头

TODO 里那条 P2:403/429/404/502 的文案不可控。

- **落点**:`error_page: [{statuses, file, body, content_type}]`,站点级一份,location 级写了就**整块替换**它(不叠加,与 nginx 的 location 覆盖 server 同侧)。编译进路由表(`src/router.rs` 的 `ErrorPage` / `compile_error_pages`),正文加载时读进内存。
- **一次改到位的关键**:网关自己落笔的答话其实只从六个函数出去 —— `respond_error`、`respond_error_retry_after`、`respond_error_cors` 走 `gen_error_response`,`respond_with`、`respond_json`、`respond_typed` 自己拼头。静态那条出口(404/403/405)与回源失败那条出口(502/503/504)都在这六个里,闸的拒答(ACL 403、basic_auth 401、限速 429)也在。所以把这六个的最后一个参数从 `rid: u64` 换成 `ctx: &Ctx`(`error_page_for(ctx, status)` 从 `ctx.site` + `ctx.location` 取规则),40 处调用点用 `ast_edit` 一次改完 —— 不是逐处手改,也不是给每个函数加一个 `pages` 参数让调用方自己去算。
- **三条划线,都写进文档而不是当遗漏**:
  - **后端自己回的码不动**。后端答的 500 就是后端的答案;网关替后端编一句道歉,是排查现场的第一号破坏者。这一条与 nginx 默认 `proxy_intercept_errors off` 同侧。夹具里站点规则写成 `5xx`(故意覆盖 500),然后让后端自己答一个 500,断言正文还是后端那句 `boom`。
  - **状态码不改写**。nginx 的 `error_page 404 =200` 没做:改写之后访问行与指标记的码和客户端拿到的码会分叉,而「SPA 刷新 404 要回首页」那种真实需求已经有 `fallback` 了。
  - **网关必须发的头换不掉**:`Retry-After`、`WWW-Authenticate`、`X-Orbweb-Request-Id`、`Server`、这个 location 的 CORS 头。一份缺了挑战头的 401 不再是 401;而正文换成什么都无损。夹具断言 401 的 `www-authenticate` 与 429 的 `retry-after` 都还在。
- **`check` 会真的去读那个文件**:`file` 与 `body` 二选一、限 1 MiB、码必须落在 400..=599(`"4xx"` 展开后逐个查),文件读不到是 error。理由:打错的文件名或没随配置发过去的目录,上线后才发现的话回的是**空正文**,而那时用户只会看见「502 什么都没有」。
- **夹具两次全红的成因值得记**:第一次 17 条全空 —— 配置里的相对路径按**配置文件所在目录**解析,夹具写的 `$DIR/htdocs` 变成 `tmp/errpage-run/tmp/errpage-run/htdocs`,启动直接被新校验拦下(顺带证明那条 error 是真拦得住的);改成绝对路径后只剩两条,其中「没认出站点的那一发不该套页面」差点假绿:辅助函数 `peek` 已经带了一个 `Host:`,再 `-H 'Host: …'` 叠上去就是两个 `Host` 头,而先到的那个才算数。断言换头必须换掉原来那个,不能加。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **485 passed / 0 failed**(新增三条:码的展开、`file`/`body` 二选一、文件必须读得到)。新夹具 `tmp/error_page_check.sh` **24 checks / 0 failed**(站点级文件正文与内联正文、`Content-Length` 跟着正文换、location 级整块替换且不漏站点那份、401 保留挑战头、后端全死的 502 用配置那份、后端自己的 500 原样穿过、没认出站点不套页面、四条 `check` 断言)。回归 `tmp/m2_check.sh` **338 / 0**、`tmp/auth_check.sh` **67 / 0**、`tmp/cors_check.sh` **50 / 0**、`tmp/circuit_check.sh` **27 / 0**、`tmp/metrics_check.sh` **66 / 0**、`tmp/split_check.sh` **15 / 0**。**没跑**:部署机(未上线)。
- **文档**:docs/03 站点表与 location 表各一行、`### error_page` 小节(四个键同时进 `conf/full-example.yaml`,并新增 `conf/errors/50x.html` 让那份示例文件真的读得到)、四条 `check` 错误进错误表;docs/04 新增「自定义错误响应(`error_page`)」一节;docs/19 矩阵与缺口表;TODO 打勾。

## 6.172 MCP 传输:改的只有答话形状与进门查什么,回源那一侧一个字没动

TODO 里那条 P1(docs/15 的「HTTP 与 SSE 两种传输都要转;客户端 key 白名单与上游 key 隔离沿用 AI 代理那一套」)。

- **落点**:`ai_proxy.transport: openai | mcp`(缺省 `openai`,现有配置一字不改)。`src/aiproxy.rs` 加 `AiTransport`、`rpc_error`、`accepts`,`AiLocation` 带上传输并长出 `error_body()`;`src/proxy.rs` 的 ai 闸门里两处错误正文改走 `ai.error_body(...)`,并在密钥过关之后多查方法与 `Accept`。
- **为什么只有这么点**:回源那一侧的骨架本来就是对的 —— `base_url` 编译出的上游、`retries: 0`、证书按名校验、`AI_READ_TIMEOUT` 的 300 秒长读超时、SSE 不缓冲、两把密钥的隔离与白名单。MCP 的 Streamable HTTP 要的东西(一个端点、POST 的答话可能是单个 JSON 也可能是一条流、GET 读服务端主动的流、DELETE 结束会话)在这套骨架上全是透传。所以改的只有两处:
  - **答话形状**。网关自己落笔的错误按传输选:OpenAI 的 `{"error":{"message","type","code"}}` 或 JSON-RPC 2.0 的 `{"jsonrpc":"2.0","id":null,"error":{"code","message"}}`。`id` 只能 null —— 闸门落笔时还没读请求体,而规范写的正是「无法确定 id 时置 null」。码:`-32001` 凭据不对、`-32002` 网关自己没配好、`-32600` 请求不合规范。理由与 AI 那边不写纯文本是同一条:形状不对,SDK 报的是「解析失败」,真实原因(密钥不对)反而看不见。
  - **进门查什么**。方法只收 `POST`/`GET`/`DELETE`,其余 405 带 `Allow`;`POST` 的 `Accept` 必须同时能吃 `application/json` 与 `text/event-stream`,`GET` 必须能吃流,不合 → 406。`*/*` 算数 —— 要拦的是「OpenAI 客户端打到了 MCP 端点」那种明显错配,不是质量参数的算术。规范让服务器自己拒,所以在这里拒:让上游各拒一遍,访问行上只会留下一个来路不明的 4xx。
- **两条明确没做**(写进 docs/14 而不是含糊过去):**不按 JSON-RPC 方法做准入**,那要读请求体,而这个网关在请求路径上不解析正文 —— 与「token 计量与预算」没做是同一条理由;**多地址下的会话粘性**没做。后一条是夹具逼出来的认识:`ai_proxy` 编译出的上游组只有一台**配置里的**后端,会话看着天然粘住,但**一台不等于一个地址** —— 名字解析出两个地址(双栈的 `localhost` 就是)时这两个地址各是一个后端,会话会在它们之间跳。
- **夹具自己造的 502**:`tmp/mcp_check.sh` 第一版 21 条红,一半请求 502 且上游一条都没收到。不是网关的问题 —— 桩件只听 `127.0.0.1`,而 `base_url: http://localhost:…` 解析出 `::1` 与 `127.0.0.1` 两个后端,打到 `::1` 的那一半自然连不上。桩件改成双栈 + 多线程(`ThreadingHTTPServer` + `IPV6_V6ONLY=0`)之后 28 条全绿。顺带把「一台不等于一个地址」这条写进了文档。上一条目(6.170)那条操作教训又撞一次:夹具跑的是 `cargo test` 之前构建的 bin,`transport` 字段直接被旧二进制判为未知字段 —— 跑夹具前先 `cargo build`。
- **验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **487 passed / 0 failed**(新增两条:两种答话形状不可互换、`Accept` 的口径)。新夹具 `tmp/mcp_check.sh` **28 checks / 0 failed**(POST 正常一发:去前缀、密钥替换、客户端密钥不到上游、`Accept` 与 `Mcp-Session-Id` 透传;错密钥 401 是 JSON-RPC 且一个字节都没到上游;`Accept` 不合 406;`PUT` 405 带 `Allow`;POST→SSE 与 GET→SSE 两条流都逐条到、间隔留着;DELETE 透传;旁边那条 openai 的答话形状没被带跑;`transport` 写错被 `check` 拒)。回归 `tmp/ai_check.sh` **36 ok / 0 bad**、`tmp/aih2_check.sh` **10 / 0**、`tmp/m2_check.sh` **338 / 0**、`tmp/error_page_check.sh` **24 / 0**、`tmp/metrics_check.sh` **66 / 0**。**没跑**:部署机(未上线)。
- **文档**:docs/03 的 `ai_proxy` 字段表加 `transport` 行(键同时进 `conf/full-example.yaml`,并加了一条 `/mcp/` 示例 location);docs/14 末尾新增「MCP 传输(2027-01-02)」一节(改了什么、没做什么、为什么);docs/15 那行 P1 标已落;docs/19 矩阵与缺口表;TODO 打勾。

## 6.173 `orbweb from-nginx`:验收的重点是报告,不是草稿

docs/15 那条 P0(「未支持指令、变量或语义差异必须点名,不能悄悄忽略;行为对照不默认重放可能有副作用的请求」)。

- **落点**:新模块 `src/nginx.rs`(分词 → 建树 → `include` 就地拼接 → 两遍翻译 → 渲染 + 报告),`src/main.rs::cmd_from_nginx`(读文件、写草稿、打报告、定退出码),`orbweb from-nginx <file> [-o out.yaml] [--strict]`。草稿走 stdout/`--out`,报告走 stderr,所以 `from-nginx … -o orbweb.yaml && orbweb check -c orbweb.yaml` 是连得起来的;`--strict` 让「有东西没翻完」能在 CI 里挡下。
- **为什么重点在报告**:转换器最容易犯的错是**产出一份看起来完整的草稿**。悄悄丢掉 `auth_basic`、`if ($http_x)`、`proxy_ssl_verify off`,草稿照样能起,门是开的,而操作者是从客户那里知道的。所以两类条目缺一不可:`未支持`(草稿里没有对应物,并写明「那用什么」)与 `语义差异`(草稿写了但行为不同 —— 事故来源)。报告按「类别 + 指令 + 文件」折叠,同一句 200 次占一行,**行号全列**。反向也要守:**翻得动的不许混进未支持**,否则报告失去意义,夹具里有一条断言专门在守。
- **行号必须带文件名**:`include` 是逐块拼进来的,条目只带行号就会指到主文件上去 —— 夹具里 `conf.d/catchall.conf` 的那个 `if` 一开始被报成主文件第 4 行。于是 `Dir`/`Blk` 各带一个 `file`,`Ctx` 记「正在翻哪一段」,每进一个 `upstream`/`server`/`location`、每条指令都换一次(指令也可能来自被 include 进来的片段),报告按文件分组。
- **三条自己定的口径**:
  - **认不出计数键的 `limit_req_zone` 不生成限速**。zone 写 `$http_x_api_key` 这种键时,orbweb 的 `limits` 没有对应档 —— 宁可不翻,也不能把「按 key 限 5r/s」悄悄变成「不限」或「按 IP 限」。单测 `a_zone_keyed_on_something_else_refuses_to_become_a_limit` 钉住这条。
  - **`proxy_pass` 带路径是语义差异,不是翻译成功**。`location /v1/ { proxy_pass http://api/api-v2/; }` 在 nginx 里会替换掉 location 前缀,而 orbweb 的 `upstream:` 不改路径(orbweb 的 `rewrite` 是静态目标,不做正则捕获替换,所以没法等价表达)。这类「看着翻完了其实不一样」的条目是这个模块存在的理由。
  - **里面全是翻不动指令的 location 给一条 `return: 404` 占位并点名**。不占位,草稿就过不了 `orbweb check`(一条 location 必须有动作);占位不点名,那个 404 看起来就像原配置的意思。
- **变量一律点名不抄**。`add_header X $request_id`、`proxy_set_header X $remote_addr`:orbweb 只在 `rewrite` 目标里展开 `$host $scheme $uri $path $query $request_uri` 六个,别的一个都不展开 —— 抄进草稿等于把 `$remote_addr` 这一串字符原样发给后端。反过来,nginx 那几个「网关本来就在做」的头(`Host $host`、`X-Forwarded-For/Proto/Host`、`X-Real-IP`)报的是「不用抄 + 用哪一档」,照抄反而会把网关的默认行为覆盖成静态值。
- **`include` 的两条**与 nginx 对齐:写死的文件名读不到必须报(那等于少一批虚拟主机而草稿看不出来),`conf.d/*.conf` 通配没匹配上**不报**(空目录是正常状态)。
- **过程里两个坑**:① 解析器把块内 token 交给递归时,切片要把那个 `}` 一起给递归当终止符,否则每个块都会报「never closed」(16 条单测一起红的形态很好认);② `gen` 是 2024 edition 的保留字,不能当变量名。另外草稿的 YAML 标量只在会被 YAML 误读时加引号(`/var/www/dist` 不该带引号),`return: 410` 这种必须留数字 —— orbweb 的 `return` 收整数或映射,收不下 `"410"`。
- **验证**:`cargo fmt` + `cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **504 passed / 0 failed**(`nginx::` 17 条,其中 `the_draft_is_valid_orbweb_configuration` 用 `Config::load_with` 在内存里跑真校验)。新夹具 `tmp/nginx_check.sh` **49 checks / 0 failed**:主配置 + `conf.d` 两份 vhost,断言草稿过 `orbweb check`、include 真的被跟进、报告点名 `fastcgi_pass`/`proxy_cache`/`sub_filter`/`if`/`keepalive`/`least_conn`/空的 location、报告指回被包含的文件、`--strict` 与坏配置的退出码、include 读不到会报而通配不报。回归 `tmp/m2_check.sh` **338 / 0**、`tmp/ai_check.sh` **36 / 0**、`tmp/error_page_check.sh` **24 / 0**。**没跑**:部署机(未上线);这个模块不碰请求路径,回归只是保险。
- **文档**:新增 [docs/20-nginx-migration.md](docs/20-nginx-migration.md)(用法、映射表、永不翻的清单、上线前仍需人过一遍的地方、验收口径两条);docs/05 的表从三个子命令改成四个并加一行;docs/README 索引;docs/15 那行 P0 标已落;TODO 打勾。

## 6.174 `server.trace`:一个依赖都没引的 OTLP 导出,以及它把采样口径逼清楚这件事

docs/15 那条 P0 剩下的最后一格(「追踪采样及导出失败不阻塞请求」),也是 docs/19 的 P2「OpenTelemetry 追踪」。

- **落点**:`src/trace.rs`(`traceparent` 解析与生成、采样、有界队列 + 导出线程、OTLP/JSON 编码、六格指标计数)、`src/proxy.rs::emit_spans`(一条请求 → 一到两条 span)、`src/config.rs::TraceConfig`(键、默认、`problems()` 校验)、`src/main.rs`(起线程 + `onexit::TraceDrain`)、`src/metrics.rs`(那一族只在起了线程之后发)。
- **为什么自写而不是引 otel SDK**:离线缓存里根本没有 `opentelemetry*` / `otlp` / `prost`(`ls ~/.cargo/registry/cache/*/ | grep -i otel` 只有 `tracing` 那套应用内插桩),而 `--offline` 能构建是这个仓库的硬约束。OTLP 规范本身有 JSON 编码,仓库里已有 `serde_json`,于是编码走 JSON、传输走手写的一次 HTTP/1.1 POST(一批一次、连一次关一次)。**没走 SDK 反而把口径逼清楚了**:SDK 的 BatchSpanProcessor 自带线程池、重试与资源探测,而这一整个模块的验收项恰恰是「导出坏了不能影响请求」—— 自己写的有界队列 + `try_send` 让这条约束看得见,不必去读依赖里的默认值。代价也写清:没有 SDK 的资源检测(`host.name` 一类的活由 collector 那侧补)、没有重试(有意:重试要有队列,而这里的队列是给请求用的)。
- **只支持 `http://` 的 endpoint**,`check` 直接拒 `https://` 并说清理由:导出这条路要 TLS 就得在导出线程里再养一套证书与信任链,而它坏了是不能影响请求的;每台机器一个本地 collector、由它转发到后端才是 OTLP 的标准部署形状。
- **采样三条划线**:① 上游带来的 `traceparent` 的 flags **两个方向都优先** —— 它说采就采、说不采就不采,本机比例只裁那些没 parent 的;否则一条跨三个服务的追踪被每一跳各裁一遍,留下三截互不相干的碎片。② 头采样的判据是 trace id 本身(前 8 字节对 10000 取模),所以同一条追踪每一跳答案一致,不需要协商。③ 回 5xx 一律导出(`sample_errors: false` 可关):判断只能在答话写完之后做,那时才知道码;代价写进文档 —— 图上只有出错那一跳,不是半条追踪。
- **有界队列用 `mpsc::sync_channel`,不引 crossbeam**:`try_send` 天然「满了就返回」,正是这条路径要的形状。队列深度 `depth` 的**减**在导出线程接走的那一刻做 —— `onexit` 的排空判据就是它归零,忘了减就是每次退出都等满 `shutdown_drain`(上一轮 `shutdown_drain` 等满预算就是同一形状的坑,这次提前防住)。
- **脱敏的界线**:属性里没有 query,也没有任何 `Authorization`/`Cookie` 的值,`url.path` 是剥掉 query 的那半 —— 凭据最常待的地方就是 query 和这两个头,而 collector 通常比访问日志的去处好客。要按 query 查问题去看访问行,那里有完整的 `path?query`,而它在自己自己的磁盘上。**span 名是「方法 + 命中的 location」**(`GET /api/`)而不是 URL:用 URL 的话 `/u/1`…`/u/99999` 各占一个名字,collector 的服务地图会被客户端写满。
- **一条请求一到两条 span**:网关这一段(SERVER,进门到答话写完)+ 真回了源的那一段(CLIENT,瀑布图上「网关自己花了多久」和「后端花了多久」分得开才谈得上「这发慢在后端」)。`attempts == 0` 不写子 span:闸拒了或池是空的,写一段假的「回源」比不写更糟。`orbweb.request.id` 与访问行的 `rid=` 是同一串十六进制 —— 图上那一发要能查到日志里那一行。
- **`structural_parts` 补 `server.trace`**:导出线程与其队列、endpoint、采样比例都是起线程时读一次的;不点名拒绝的结果是「reload 成功而比例还是旧的」,追东西的人最不想听到这句。夹具里有一条断言在守(改 `sample_ratio` 后 reload → `409` 且正文点名 `server.trace`)。
- **过程里的坑(都留下痕迹)**:① `static STATS: Stats = Stats::default()` 编不过 —— `AtomicU64::default()` 不是 const fn,得手写成 `AtomicU64::new(0)`;② `is_multiple_of` 要 1.87,而 clippy 的 `incompatible_msrv`(crate 的 MSRV 1.85)把它拦下,退回 `% 2`;③ `try_send` 的 `Err(Full(..))` 里**带着那条消息**,匹配时要把它拆出来,否则要么丢错了东西要么分支穷不尽;④ 夹具里 `printf … | python3 - <<'PY'` 是坏的 —— heredoc 与管道抢同一个 stdin,`python3 -` 的程序就是 stdin,得把挑 span 的脚本写成文件再喂 JSON;⑤ 数「导出了几条」之前要先等一次 flush,否则启动探测里那发真该导出的 502 会在快照之后才落进 collector。
- **夹具抓到的一次口径误解**:我一开始断言「上游说采、但本机比例为 0 → 不导」,这是**错的** —— parent 说采就必须采。改的是夹具的期望,单测 `a_parent_that_declined_sampling_is_not_overridden` 守的是另一个方向,两条合起来才是「两个方向都不重掷」。
- **验证**:`cargo fmt --check` 与 `cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 干净;`cargo test --offline --locked --all-features` **515 passed / 0 failed**(`trace::` 新增 11 条:两个方向的 parent 优先、坏头一律不认、采样稳定且按比例(4000 发 p=0.5 落在 1700..2300)、OTLP JSON 的每个形状(含 fixed64 必须是字符串、没 parent 时那个键不该出现)、**队列满了不等待**(无 worker 的 Tracer 灌 50 发,断言 200ms 内返回且 ≥46 条被丢)、POST 真的长这样(读全 `Content-Length` 再断言)、collector 答 500 与连不上都是错误不是 panic、endpoint 形状、配置校验、子 span id 派生)。新夹具 `tmp/trace_check.sh` **47 checks / 0 failed**:后端收到的 `traceparent` 与导出的 span 对得上(后端的 parent 就是网关那一段)、query 里的凭据没进导出、`clear_request_headers` 点名的头不补、比例 0 时自己起头的不导而上游说采的照导、5xx 照导且标 ERROR、**collector 拒收时 20 发全过**、**导出线程被按住两秒时 300 发全过而 `orbweb_trace_dropped_total` 涨到 456**、改采样比例被 `409` 拒、没配追踪的实例原样转发且不导任何东西。回归 `tmp/metrics_check.sh` **66 / 0**、`tmp/m2_check.sh` **338 / 0**、`tmp/ai_check.sh` **36 / 0**、`tmp/split_check.sh` **15 / 0**、`tmp/error_page_check.sh` **24 / 0**、`tmp/nginx_check.sh` **49 / 0**。**没跑**:部署机(未上线)、`tmp/upgrade_check.sh` 与 `clientsim/harness.sh`(本来就在验证欠账里)。
- **文档**:新增 [docs/21-tracing.md](docs/21-tracing.md)(硬约束怎么落地、采样三条划线、一条请求变成什么、脱敏、传给别人什么、为什么只有 `http://` 与 JSON、校验清单、接 collector 的最小配置);docs/03 的 `server:` 表加一行 + 新增 `### server.trace` 字段表(管理页的配置说明会自动长出来)、拼错字段的提示列表补 `trace`;docs/10 加那一族的六个名字与「dropped / lost 是两种事故」;docs/15 那条 P0 标已做;docs/19 矩阵格与缺口行;conf/full-example.yaml 一段带注释的 `trace`;docs/README 索引。新增 `tmp/collector.py`(40 行的 OTLP sink,可切 200/500/slow)与 `tmp/echo.py` 多回一个 `traceparent` 键。

## 6.175 全量回归(宿主 + Linux 容器)、AI 预算口径拍板、以及示例里那条会骗人的 `$scheme`

本轮功能交付(6.169 熔断 → 6.174 追踪)收尾时把验证欠账一起结掉。

- **宿主全量端到端**(每个夹具一份日志,跑完即删):`m3` **357/0**、`m2` **338/0**、`cache` **178/0**、`logs` **110/0**、`auth` **67/0**、`metrics` **66/0**、`cors` **50/0**、`ws` **45/0**、`nginx` **49/0**、`trace` **47/0**、`mtls` **26/26**、`mcp` **28/0**、`circuit` **27/0**、`error_page` **24/0**、`watch` **32/0**、`h2` **29/0**、`ai` **36/0**、`shutdown` **18/0**、`fb` **19/0**、`split` **15/0**、`aih2` **10/0**、`grpc` **10/0**,加 `shutdown_race`(平均每轮 0.40 次竞态,与 6.168 那轮同量级)。**没跑**:`acme` 与 `dns01` —— 两个都要 `/tmp/pb/pebble`,这台机器上没有 pebble,脚本自己把话说明白了(`no executable at /tmp/pb/pebble`),不是回归失败。
- **Linux 容器**(`owlinux-rw`:/src 读写 + 暖的 `owlinux-target`,cargo 缓存在 `/usr/local/cargo`,离线构建 55 s):`tmp/upgrade_check.sh` **rc=0**(11 例,含「老进程排空而两个监听口与在途请求不断」、「交接套接字上的恶意对端弄不坏交接」、「别的账号的对端被 `SO_PEERCRED` 拒」、「`--test --upgrade` 不动在跑的进程」)、`tmp/socket_activation_check.py` **16/0**、`tmp/dnsrefresh_check.sh` **9/0**、`clientsim/harness.sh` **151 passed / 0 failed**。同一份 `socket_activation_check.py` 在 macOS 上是 6 过 / 10 红 —— 它本来就标了「只能 Linux」(fd 认领走 Linux 的 `LISTEN_FDS` 语义),这条红是口径,不是回归。`deploy/container_check.py` 没跑:它要在容器里再调 `docker` 构建镜像,容器里没有 docker CLI,而它验的是镜像构建,与本轮改动无关。
- **AI 预算与 token 计量拍板**(结掉 TODO 决策表里那条「待定,做之前必须先拍板存储」):做进程内「软预算」,不落盘、不引外部存储,并明写它不是账单。理由与连带结论都在 [docs/11](docs/11-roadmap.md) 的 AI 一节 —— 关键是分清「账单」与「限制」:别人不用内存做配额是因为他们把它当账单,而账单要能对账追讨才必须权威存储。**口径已定,代码未写。**
- **实测出一条示例在骗人**:`conf/full-example.yaml` 里 `request_headers: {X-Scheme: "$scheme"}` 让后端收到字面量 `X-Scheme: $scheme`。做法:把后端换成一个把请求头原样吐出来的 `nc -l`,一发请求,`grep -i x-scheme raw.txt` 就是那行字面量。原因:`request_headers` 插的是建表时定死的 `edit.value`(`src/proxy.rs:1428`),`expand_vars` 只在 rewrite/redirect 目标里被调用(`:961`、`:998`、`:1026`、`:1089`)。示例改成字面量 `X-Client-Scheme: "https"`,docs/03 的 `request_headers` 行补上「值是字面量,变量只在 rewrite/redirect 目标里展开」—— 与 `orbweb from-nginx` 对 nginx `proxy_set_header` 报的那条口径对齐。**没改行为**:让头值也展开变量是新特性(要定哪些变量建表时可得、哪些每请求算),不塞进这条。
- **这一轮代码检查**:`cargo fmt --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` 干净,`cargo test --offline --locked --all-features` **515 passed / 0 failed**(含「`conf/full-example.yaml` 能被 `Config::load` 吃下」那条,示例改完仍过)。**仍未跑**:部署机 `xg`(6.169–6.174 六项都还没上线)、`deploy/container_check.py`、`acme`/`dns01`(缺 pebble)。

## 6.176 review 时撞到的一条真 bug:`from-nginx` 遇到 include 成环或深括号会把栈吃光

最终 review 读 `src/nginx.rs` 的 `expand_includes`,发现它**没有环检测也没有深度上限**:自引用的 `include nginx.conf;`(或 `include conf.d/*.conf;` 里有个文件写回 `../conf.d/*.conf;`)会一直递归下去,`build` 的按层递归同理被几千层大括号吃光栈。**死法是段错误,不是报告** —— 一个「读别人的配置出报告」的命令行工具不该有这种死法,而且 nginx 自己也不设这个上限(它的解析器同样会递归到崩),所以这不是「与 nginx 对齐」能搪塞过去的。

- **修法**:include 侧认「正在展开的链」上的同一个文件(`same_path`:能 canonicalize 就用它比,否则原样比 —— 合成路径与读不到的文件走后者,自引用在第二层被认出),再加 24 层兜底(通配展开出来的路径写法不同、认不出是同一个文件时靠层数停手);块嵌套 64 层上限。两处都是**停手 + 点名**,同层其余内容照样进草稿。汇总行以前写「include 读不到 N 处」,现在 `problems` 里也装环与深度,措辞改成「include 侧另有 N 条(读不到、成环或层数到线)」。
- **这一条最值钱的不是修复,是夹具抓到修复本身是空的**:第一版把层数参数写成 `depth`,而 `Tok::Open` 分支里早就有一个数括号的 `let mut depth = 1usize` —— 参数被遮蔽,递归传的永远是 `depth + 1 == 2`,栈照旧吃光。夹具里 `深到几千层` 那一格直接把它量出来:`rc=134` 加 `has overflowed its stack`。改名 `nest` 之后同一格是 `rc=1` 加「嵌套超过 64 层」。**如果那一格只断言「退出码非零」,134 也算过,这个 bug 就带着一个全绿的夹具提上去了** —— 断言要区分「是个错误码」与「是被信号打死的」。
- **验证**:`cargo fmt --check` 干净,`cargo clippy --all-targets --all-features -- -D warnings` 干净(它先抓到测试里一个 `useless_format`),`cargo test --offline --locked --all-features` **517 passed / 0 failed**(新增 `an_include_cycle_stops_instead_of_recursing`、`absurd_nesting_is_an_error_not_a_crash`;后者第一版就是红的,因为写成光一串 `{` 会先撞上「`{` 前面没有块名」那条,量不到深度 —— 得写成 `server {` 一层层套)。`tmp/nginx_check.sh` **54 checks / 0 failed**(新增成环 3 格 + 深括号 2 格)。其余夹具没跑:改的只有 `from-nginx` 这条离线路径,不碰运行时。

## 6.177 追踪开着的代价:量过了,量不出来

6.174 收工时留了一句「没量过追踪的每请求成本」。补上。

- **夹具**:Linux 容器 `owlinux-rw`(宿主 10 核,`server.threads: 4`)、单监听口 `127.0.0.1:18131`、静态 200 字节文件、`ab -k -c 50`、每档 10 万发、`Failed requests: 0`;三档配置只差 `server.trace` 那一块,`enabled: true` 的两档都挂着在收的 collector(`tmp/collector.py`)。先打 2 万发预热再取数,每档两轮。
- **数**:不写 `trace:` **26657.57 / 26615.34**;`sample_ratio: 1.0`(每发都导)**26643.92 / 26657.69**;`sample_ratio: 0.1` **26566.53 / 26542.13** req/s。六轮全距 **0.44%**,全采那一档与关掉几乎逐位相同。
- **读法**:请求路径上多出来的只是几次原子加与一次 `try_send`,序列化与 POST 都在另一条线程上,所以在「网关自己的吞吐上限」这个口径上看不出来。**这条不是「导出线程在极端流量下不吃 CPU」** —— 那是队列上限与 `orbweb_trace_dropped_total` 的职责(`tmp/trace_check.sh` 里按住导出线程两秒、300 发全过而 dropped 涨到 456 那一格),不要把这句拿去当那件事的证据。
- **过程里的两个夹具坑(都记下来,免得下次重踩)**:这台容器里的 `h2load` 不认 `-1`/`-k`(要 `--h1`,keepalive 是默认),而且它**不接受用 `-H` 覆盖 `Host`** —— 用它打过去全是 4xx,站点根本没命中,量的是 404 路径;换回 `ab`(仓库里基准一直在用的那个)才对得上。
- 数字与口径同时写进 [docs/21-tracing.md](docs/21-tracing.md) 的「硬约束」一节。这轮只加文档,没跑代码检查(没碰代码)。

## 6.178 现网推到 `a737986`(六项功能落地但都不开)、ACME 欠账结掉、大批次撞上限实测

- **上线**:`git bundle` 的 `a6ee411..a737986`(238,684 字节)+ 今天构建的 `web/dist`(1,566,720 字节)scp 过去 → `merge --ff-only` → `cargo build --release --locked --offline` **5m46s** → 产物 sha1 `14c6ceaeb7131e2f`。装机前先拿新件跑现网配置:**9 站点 / 4 上游 / 2 监听口 valid**,警告还是已知的 `audit logging is fail-open` 一条;`--help` 里数到 `from-nginx` 一条,证明新代码真的在里面。备份 `orbweb.prev-20270102-1739` → `install -m0755 … .new && mv -f` → `systemctl restart`。
- **换进程零空窗**:这台机器 80/443/18080 由 `orbweb.socket` 持有,所以口径就是 `systemctl restart`(6.146 起定的口径,不是两跳 `--upgrade`)。两次 restart **0.366 s / 0.161 s**;探针 14 秒 **50×200 + 20×301,零 000 零 5xx**(301 是 `http://backrun.cn/` 的 `redirect_https`,基线里就有);反代站 `mj.rust-doc.com` 横跨重启 **800/800、Failed 0**;服务端访问日志同窗 **1764×200 + 1×404**(那条 404 是 ClaudeBot 要 `/robots.txt`,与本轮无关)。`MainPID` 换人后的 `/proc/<pid>/exe` sha1 就是新件。
- **一条别误读的现象**:`ab -k -c 25 https://www.rust-doc.com/` 在 1753 发后自己报 `apr_pollset_poll: The timeout specified has expired (70007)` 退出,而服务端同窗服务了 1764 发且全 200 —— 那是 ab 在重启关掉 keepalive 之后干等满 30 秒的客户端行为,不是网关把请求吞了。下次拿 ab 跨重启打 TLS 静态站,预期它可能不出统计表,判定要回到访问日志上。
- **管理页就是今天这份**:现网 `/ui/` 首页引用的入口是 `assets/index-CSMWxFhB.js`,与 mac 上刚 `pnpm build` 出来的同名 → 编译进二进制的正是带熔断字段的那份 bundle。`/metrics` 与 `/status` 在无凭据下 **401**(守卫在位);没拿现网口令去验带令牌的读取,那条路径由 `tmp/metrics_check.sh` **66/0** 覆盖同一份代码。
- **六项功能都没开**:`circuit:` / `error_page:` / `split:` / `transport:` / `trace:` 在 `/etc/orbweb/orbweb.yaml` 与 `conf.d/*.yaml` 里 grep 全空(排除 `pre-*`/`prev*` 备份),`/metrics` 里 `orbweb_trace_*` **0 条** —— 这次换件对现网是行为不变的。重启后日志只有那条已知 fail-open 警告与我自己的那次 401,无 ERROR 无 panic。
- **ACME 欠账结掉**:`go build` 出 `/tmp/pb/pebble` 与 `/tmp/pb/pebble-challtestsrv`(leaves `~/work/pebble-src` 提供签 pebble 自己 API 用的 `test/certs/pebble.minica.pem`),`PEBBLE_SRC=… PEBBLE_BIN=/tmp/pb` 跑:**`tmp/acme_check.sh` 66 passed / 0 failed**、**`tmp/dns01_check.sh` 32 checks / 0 failed**(macOS,二进制是 `target/debug/orbweb`)。至此宿主端到端只剩 `deploy/container_check.py` 没跑(它要在能调 docker 的地方验镜像构建)。
- **大批次撞接收端上限,实测坐实(6.176 review 里那条 [INFERENCE])**:容器里写一个「超过上限就 413」的 OTLP 接收端(1 MiB,正是 nginx `client_max_body_size` 的默认),`batch_size: 4096`、`sample_ratio: 1.0`、6000 发静态请求 —— **请求侧 6000 发全过、Failed 0**,而 `exported_total 0`、`lost_total 6000`、`export_failures_total 2`、`dropped 0`:每一批都被 413 拒,一批也没导出去,而且不会自愈。单批 JSON 实测 **4,168,176 字节**(这批约 1 KB/span,比 6.174 里估的 500 B/span 大一倍)。把接收端上限抬到 64 MiB 后**同一个进程**立刻 `exported_total 3000`,证明这不是粘住的坏状态,纯粹是体积。默认 `batch_size: 128` ≈ 130 KB,离 1 MiB 远,所以这是「把批次调大的人才会踩」的坑 —— 修法见 6.179。

## 6.179 一次 POST 按字节封顶:`batch_max_bytes`,拆段发,不再整批吃 413

6.176 review 里那条 [INFERENCE] 在 6.178 被实测坐实,这轮把它修掉。

- **落点**:`src/config.rs` 加 `server.trace.batch_max_bytes`(默认 `786432` = 768 KiB,`< 4096` error);`src/trace.rs::Exporter::split_by_size` 按**编码后的字节数**对半切到每段都不超,`flush` 变成「拆段 → 逐段 POST」,每段自己计数,第一段拆分时说一句 info(`split_logged` 闩住,不每批刷)。拆分只在导出线程做,请求路径一个字节都不多走。
- **为什么不选另外两条路**:①「把 `batch_size` 上限从 4096 收到 1024」只是把坑往后挪 —— 一条 span 实测约 1 KB,1024 条就是 1 MB 上下,正好压在 nginx 默认上限上,而且 span 大小随属性长;②「失败后减半重试」要引入重试语义,与这一整个模块「不重试」的口径冲突(6.174 写过:重试要有队列,而这里的队列是给请求用的)。按字节封顶是**一个键说一件事**:发出去的每一发都不超过自己声明的上限,接收端上限更低就把这个键调小,可预测、没有隐藏行为。
- **单条 span 自己就超上限也照样发**:再切就没有东西可发了。那种 span 是别处的 bug,不该由这里静默丢掉 —— 静默丢比发出去被拒更难查。
- **夹具**:`tmp/collector.py` 的 MODEFILE 多一种 `limit:N`(正文超 N 字节就 413,而且**不写进 OUTFILE**,因为它没被收下);`tmp/trace_check.sh` 加一段:实例三 `batch_size: 4096` + `batch_max_bytes: 4096`、接收端上限 8000 字节、40 发请求 → **`lost 0`、`export_failures 0`、交进来的 82 条全部导出、接收端收到 25 次 POST 而不是一整批、日志里有「拆成」那句**。整套 **55 checks / 0 failed**(原来 47)。
- **单测**:`an_oversized_batch_is_split_without_losing_spans` 验拆分的两条性质 —— 每段都不超上限(单条那段除外)、一条都不丢。
- **验证**:`cargo fmt --check` 干净、`cargo clippy --all-targets --all-features -- -D warnings` 干净、`cargo test --offline --locked --all-features` **518 passed / 0 failed**、`tmp/trace_check.sh` **55/0**、`tmp/metrics_check.sh` **66/0**。现网不受影响:`xg` 那份配置没写 `trace:`,这个键在不在都一样跑。

## 6.180 最后一格验证欠账(`container_check`)结掉,结果镜像构建本身是坏的,而且坏两处

`deploy/container_check.py` 是唯一没跑过的一套。跑它要先构建镜像 —— 镜像构建早就坏了。

- **第一条**:`Cargo.toml` 的 `[patch.crates-io]` 有 `vendor/pingora-core` **和** `vendor/pingora-proxy`,而 `deploy/Dockerfile` 只 `COPY vendor/pingora-core`。于是最前面那步「预热依赖」就死:`error: patch location /src/vendor/pingora-proxy does not contain packages matching pingora-proxy`,cargo 退出码 **101**。`pingora-proxy` 是后来才 vendor 的(下行排空那一阵),Dockerfile 没跟上 —— 这类漂移只有真跑一遍镜像构建才会露出来,而这条路很久没人跑过。
- **第二条**(修好第一条才撞见):`src/configdocs.rs` 用 `include_str!` 把 `docs/03-config-reference.md` 与 `docs/17-config-guide.md` 嵌进二进制(管理页「配置说明」的数据源),而 `.dockerignore` 把整个 `docs/` 排除在构建上下文之外 → `COPY docs/…` 报 `not found`。也就是说**镜像里那份二进制连编都编不出来**,不是运行时少一页。
- **修法**:Dockerfile 补 `COPY vendor/pingora-proxy vendor/pingora-proxy`(并写明 `[patch.crates-io]` 对空补丁位置是直接报错,不是忽略);`.dockerignore` 给那两篇开 `!` 例外(其余 docs 仍不进上下文),Dockerfile 里显式 COPY 那两篇并注明它们是被 `include_str!` 嵌进去的构建输入。
- **顺带把另外两个静态检查器也跑了,又抓到一条真的**:`deploy/check_admin_routes.py` 是红的 —— admin 路由表注册了 `/docs/config`、`/docs/config.md`、`/docs/guide.md`,而 `web/vite.config.ts` 的 `API_PATHS` 里没有 `docs`。后果是**开发期点「配置说明」拿到的是 vite 的 404**,而线上页面与接口同源、不经这个代理,所以永远看不出。补上 `"docs"` 并写明这条名单要和 `src/admin.rs` 对齐。
- **验证**:`docker build -f deploy/Dockerfile -t orbweb:ci .` **rc=0**(122 s);`ORBWEB_IMAGE=orbweb:ci python3 deploy/container_check.py` **rc=0**(两条:默认业务口发布而管理口保持关闭;自定义存活检查跟着配置的端口走、与上游就绪无关、正文不对就判不健康);`check_admin_routes.py` rc=0(那句 `Admin roots are covered by the Vite development proxy`)、`check_vite_proxy.mjs` rc=0;`cd web && pnpm test`(19 个文件)/ `pnpm lint` / `pnpm build` 全部 rc=0。
- **没做**:没在镜像里再跑一遍管理页的运行时验证 —— 编译期的保证更强(`build.rs` 见到空的 `web/dist` 直接拒绝构建,`include_str!` 缺文件也直接编译失败),这两条坏掉的方式本来就是「编不过」。xg 不受这两条影响:它是原生构建树,`docs/` 与 `vendor/` 都在树里。

## 6.181 上游韧性剩下两格:`max_conns` 与 `retry_budget`,顺带修掉 from-nginx 一条陈旧映射

docs/15 的 P1「上游韧性」里,熔断之外还挂着并发上限、重试预算、排空、慢启动。这轮做前两格,默认都是关。

- **`upstreams.*.max_conns`(默认 `0` = 不限)**:每台后端同时在途的上限。**上限在「数在途」那一刻收口** —— `InflightTable::try_track` 先自增再看有没有越界,越界就退回并回答「满了」,所以同时在途不会超过它;只在选路里过滤做不到这一点(两条请求可以同时通过一次读),选路里那次便宜的读只是让「撞上限」只剩竞态。满了直接 **503 + `Retry-After: 1`**,**不排队**:网关这一层没有「把请求排在后端门口」这件事,排到队尾的代价最后由客户端的超时付,而那条被压满的连接正是把整组拖垮的元凶。计数 `orbweb_upstream_conn_rejected_total`,与熔断那格**分开**:「后端在坏」和「后端好好的但不让压这么多」是两件事,告警要能分辨。
- **`upstreams.*.retry_budget`(默认 `0` = 不设预算,即现状)**:最近 **100 个尝试**里允许有多大占比是重试。一台机器坏了最坏的样子不是它慢,是每个请求都替它多付一次连接超时。三个会重试的钩子问同一本账(`next_upstream.statuses`、`fail_to_connect`、`error_while_proxy` 的回源方向),记账点在选路那一步(「这一发是不是重试」只有那里答得出来)。窗口按**尝试数**不按时间:低流量的池里「最近 10 秒」可能只有三发,按比例限制等于随机拒绝。头 10 个尝试免检(一上来就按比例算,第一发失败会连试都不试),窗口滚满两本账一起清零 —— 风暴过去了别把闸门永久焊死。被按住的请求拿到的是它自己那一发后端的答复,记 `orbweb_upstream_retry_refusals_total`。
- **`/status` 与管理页看得见上限**:`UpstreamStatus.max_conns` 新格,在途那一列配了上限就写成 `2/2` —— 光看「在途 2」说不出是闲还是满,而「满了」才是决定要不要加机器的那个信号(与 `circuit_open` 同一理由:指标要等到抓取)。
- **顺带修掉一条陈旧的 from-nginx 映射**:`least_conn` 一直被降级成 `algorithm: random` 并报「orbweb 没有最少连接」,而 `pool::LeastConn` 早就实现了(还按权重除,与 nginx 同式)。改成等价映射 `algorithm: least_conn`。同时把 nginx server 行上的 `max_conns=` 接上:nginx 写在每台 server 上、orbweb 是整组一个数,**每台写得不一致时草稿取最小的那个并报语义差异**(宁可少给,也不让最弱的那台拿到比 nginx 允许的还多)。
- **验证**:`cargo fmt --check` 干净、`cargo clippy --all-targets --all-features -- -D warnings` 干净、`cargo test --offline --locked --all-features` **521 passed / 0 failed**(新增 `the_connection_cap_is_a_cap_not_a_suggestion`、`the_retry_budget_stops_amplifying_after_its_share`、`the_server_cap_and_least_conn_come_across`)。新夹具 **`tmp/resilience_check.sh` 23 checks / 0 failed**:八发并发打 `max_conns: 2` 的慢后端 → **2×200 + 6×503**、`Retry-After` 在、慢请求结束后在途归零;两条死后端 + `retry_budget: 20` 打 100 发 → **128 次回源尝试**(不设预算是 300)并记下 **95 次**被按住;对照组不设预算 **180 次 / 60 发**(正好每发三次),证明省下来的确实是预算干的。回归:`tmp/nginx_check.sh` **56/0**(原 54,新增两条映射断言)、`tmp/circuit_check.sh` **27/0**、`tmp/metrics_check.sh` **66/0**、`tmp/m2_check.sh` **338/0**;`cd web && pnpm test`(19 个文件)/ `lint` / `build` 全 rc=0。
- **没做**:这一格剩下的**排空**与**慢启动**;`max_conns` 也没做「按后端不同值」(nginx 允许每台一个数,orbweb 现在是整组一个,迁移时按上面那条规则压平)。
