# 部署与运维

本文覆盖:命令行与退出码、前台/daemon、日志与轮转、热加载、零停机升级、systemd 与 Docker、排障、调优。字段全表见 [03-config-reference.md](03-config-reference.md),请求语义见 [04-features.md](04-features.md),进度见 [TODO.md](../TODO.md),逐轮验证记录见 [WORKLOG.md](../WORKLOG.md)。

## 升级迁移

- 管理口默认从公网绑定改为 `127.0.0.1:18080`。需要远程管理时显式配置监听地址和密码,限制来源,并通过不可绕过的可信 TLS 前置访问;Unix socket 是本机另一选择。
- TLS 上游默认校验证书链和主机名:为每个 TLS 上游显式填写证书上的 DNS `sni`;私有 CA 用 `ca_file`。`verify_cert: false` 仅用于明确接受中间人风险的环境。
- `/readyz` 默认只要求存在站点,不再因任一业务上游故障摘掉整实例;需要全局依赖时在 `server.admin.ready_upstreams` 列出关键池。抓取器可使用只读 `metrics_token`。
- 登录和直接 Bearer 鉴权失败共享每来源 10 次/60 秒预算。代理后应精确设置 `server.admin.real_ip_from`,否则同一代理后的用户共享预算;管理 `allow` 始终检查 socket 对端。
- 审计未配置时告警;已配置但写入失败时也只告警、不会阻止管理操作。监控该告警并把审计文件送往外部归档。
- 新增下游 header/body/write/idle 超时,默认分别为 30s、60s、60s、60s,修改后须换新进程,可正常重启或在 Linux 使用 `--upgrade`。TLS 握手、HTTP/2 头帧及共享 socket 写入也受相应期限限制;公网部署仍应配置不可绕过的可信前置代理和连接限额。
- Linux fd 交接双向校验对端:接收口 `0600`,两端都读 `SO_PEERCRED`,账号不同且都不是 root 的连接被拒,接收端拒绝后继续等合法对端。它证明的是「同一个账号或 root」,**但两个方向不对称**:root 前手 → 非 root 后继放行(前手替后继作保,而 root 本来就能碰那个账号的每个描述符,也进得去后继那个 `0600` 口);**非 root 前手 → root 后继走不通** —— 后继的 `0600` 口在服务账号 `connect()` 时就 EACCES,被重试循环归成「server is not ready, will try again」,那句点名 pid/uid 的拒绝行根本不会出现,后继等满 6 s 退非零。所以别指望 `sudo orbweb run --upgrade` 去接一个服务账号起的前手,要用同一个账号。它不区分同账号下的两个进程,所以仍要把 `server.upgrade_sock` 和锁放在仅服务账号可访问的专用目录 —— 名字被别人抢先 bind 时,交接会失败而不是被人接走。现行禁用版首次迁移须正常重启一次。
- 热 reload 拒绝新配置时保留旧运行状态;成功时各 listener 路由、上游选择器与证书作为一个运行代发布,每个请求固定自己的代。TLS 握手单独固定证书快照,已有 keepalive/HTTP/2 连接上的新请求可以使用较新的运行代,不保证握手与请求严格同代。
- UI feature 构建前必须生成 `web/dist`;仅 API 可使用 `--no-default-features`。容器默认只开放业务监听,不启用管理 API。
- last-good 改用私有的代际快照与当前代指针,旧格式不会被当成新快照读取。升级后先用有效配置正常启动并确认新快照写入成功,再依赖回退。


## 命令与退出码

四个子命令,开关只有这些(`src/main.rs::Command`):前三个围着服务,第四个是离线的迁移检查。

| 命令 | 开关 | 行为 |
| --- | --- | --- |
| `orbweb check -c <file>` | `-c/--config`(默认 `conf/orbweb.yaml`) | 解析配置 + include 合并 + 全部语义校验,再解析每个 listener 的证书,打印 listener/upstream/站点摘要。**不绑端口**(运行中的实例已经占着)。 |
| `orbweb run -c <file>` | `-c/--config`、`--daemon`、`--upgrade`、`--test` | 起服务。`--daemon` 与配置里的 `server.daemon` 取或;Linux 的 `--upgrade` 可从运行中的进程接管监听 fd,受下述身份与兼容性限制。 |
| `orbweb reload -c <file>` | `-c/--config` | 先按该文件校验一遍,再从 `server.pid_file` 读出 pid 发 `SIGHUP`。真正的重载由运行中的进程做。 |
| `orbweb from-nginx <file>` | `-o/--out`(默认 stdout)、`--strict` | 读一份 nginx 配置,产出 orbweb 草稿并**逐条点名翻不动的东西**。草稿走 stdout / `--out`,报告走 stderr;不联网、不重放请求,可以对着生产的 `nginx.conf` 直接跑。见 [20-nginx-migration.md](20-nginx-migration.md) |

`-h/--help`、`-V/--version` 由 clap 提供。没有 `--workers`、`--reload`、`--stop` 这类参数。

退出码只有两种:`ExitCode::SUCCESS`(0)与 `ExitCode::FAILURE`(1)。要点:

- **`check` 一次列出所有错误再退出 1**。错误行统一是 `orbweb: <位置>: <字段> <原因>`;校验是收集式的,不是 fail-fast(见 [06-development.md](06-development.md) 的约定)。
- `check` 会解析证书但不绑端口;`run --test` 才绑端口。
- **`--test` 是 orbweb 自己实现的预检**(`main.rs::preflight`):解析每个 listener 的 cert/key,`--test` 时再逐个 `TcpListener::bind` 试一遍,然后退出。原因是 pingora 的 `Opt.test` 在 `bootstrap()` 里建 socket 之前就 `exit(0)`,端口占用与证书解析错误都测不出来,详见 [02-architecture.md](02-architecture.md) 的「已知取舍」。
- Linux 上 `--test --upgrade` 跳过绑端口,只做配置与证书预检,不发信号;非 Linux 不支持 `--upgrade`。
- **`--upgrade` 与 socket activation 互斥**:supervisor 已经把监听 fd 递进来(`LISTEN_FDS`)时再叠 `--upgrade`,orbweb 直接 fatal 退出并让你改用正常重启(`seed_inherited_listeners`,`src/main.rs:1200-1213`)—— 两条路都要那份 fd,并存就是换个地方 `EADDRINUSE`。所以**接了 `orbweb.socket` 的部署上没有两跳交接**,无空窗的口径就是 `systemctl restart`(监听口由 socket unit 持有,重启期间不关)。`--upgrade` 的适用面是没接 socket unit 的部署。别在接了 socket unit 的机器上手工跑 `--upgrade`:第二跳那个进程会当场退出 1,服务失败连带把 socket unit 打成 `failed`、systemd 交还 fd,而手工起来的那个进程还攥着从旧进程接来的 socket,端口于是只剩一个不归 supervisor 管的持有者,管理口没人听 —— 现网踩过,恢复要 0.49 s 真空窗(WORKLOG 6.154)。
- `reload` 的退出码只表示「信号发出去了」:配置读不出 pid_file、pid 文件缺失/内容不是数字、进程不存在 → 退出 1;信号已送达但运行中的进程**拒绝**应用新配置 → 仍然退出 0,原因写在 error log 里(见「热加载」)。唯一提前拦下的一种:发信号之前 `reload` 会先在入口文件旁边试写一个探针再删掉,写不进去就退 1 并说明原因 —— 那种 reload 是注定被拒的,不该让人去 error log 里找。

上线前的推荐顺序:

```sh
orbweb check  -c /etc/orbweb/orbweb.yaml            # 语法与语义
orbweb run    -c /etc/orbweb/orbweb.yaml --test     # 再加证书解析 + 端口可绑
```

## 前台与 daemon

`server.daemon: true` 或 `--daemon` 才走 pingora 的 `daemonize()`。三项设置只在 daemon 模式生效,前景模式下启动时会 `log::warn!` 提醒:

| 设置 | 告警原文 | 由来 |
| --- | --- | --- |
| `server.error_log` | `server.error_log only takes effect with daemon: true; logs go to stderr in the foreground` | pingora 只在 `daemon.rs` 的 daemonize 路径里读 `conf.error_log`;前景运行的日志在 stderr。 |
| `server.user` / `server.group` | `server.user/server.group only take effect with daemon: true; run under systemd with User=/Group=, or start orbweb as that account` | pingora 只在 `daemonize()` 内换账号。systemd 下进程保持前景(见「systemd」),所以降权应该交给 unit 的 `User=`/`Group=`,或者干脆以该账号启动 orbweb。 |

推荐 systemd 托管(前景 + `User=`),`server.daemon` 保持 `false`:supervisor 只能是 systemd,进程再 fork 一次会让它管不到真正的进程。

## 日志

两条独立的通道。

**error log**(运行日志,`log::info!/warn!/error!`)由 `src/logger.rs` 里那个自建 logger 决定,默认 `info`。`RUST_LOG` 仍然认,但只认「级别」与「`target=级别`」这一种指令(`env-filter` 的语法子集):target 要么逐字相等、要么按 `前缀::` 匹配(`logger.rs::matches_target`),而它判的是 `record.target()` —— 所以 pingora 那几个 target 是能单独关掉的,日志行首方括号里那个名字就是可以填进去的 target:

```sh
RUST_LOG=warn  orbweb run -c ...   # 只剩运行日志,访问日志(信息级)一起被关掉
RUST_LOG=warn,access=info orbweb run -c ...   # 只放开访问日志
RUST_LOG=debug orbweb run -c ...   # 加上限速桶回收、日志文件数等 debug 细节
RUST_LOG='info,orbweb::proxy=debug' orbweb run -c ...   # 把客户端撤流那一路再捞回来(默认 debug 不打)
```

实测(2026-12-25,`tmp/m2.yaml`,一次启停):默认级别下 `pingora_core::server` 51 行、其它 21 行;
换成 `RUST_LOG='info,pingora_core::server=off'` 之后那一路 0 行,其它 21 行一字不少。`PUT /log/level`
吃同样的 target(`{"level":"off","target":"pingora_core::server"}`),`GET /log/level` 能看回当前阈值。

**stderr 的每一行都带 journald 的优先级前缀。** logger 写 stderr 时按级别打上 `<3>`/`<4>`/`<6>`/`<7>`,systemd
的 `SyslogLevelPrefix=`(默认开着)把它剥掉并据此定 `PRIORITY`;而且只在 stderr 确实是 journal 时才打 —— 认的是
systemd 给服务设的 `JOURNAL_STREAM`。终端、重定向进文件、`daemon: true`、以及所有测试里,行仍然从 `[` 开始,
日志文件与 `tmp/*.sh` 的 grep 一字不变;管理页那个 ring 收到的也是不带前缀的原句(`src/logger.rs::stderr_line`)。
不打不行:不打时我们自己写的每一行在 journald 里都是 `info`,按优先级告警的监控等于全瞎 —— 部署机实测近 3 小时
**263 行 warn/error 全是 `PRIORITY=6`**,`journalctl -u orbweb -p warning` 里 orbweb 自己的行 **0 条**(捞到的
只有 systemd 自己的 start-limit)。现在按优先级筛是准的:

```sh
journalctl -u orbweb -p warning     # warn 与 error
journalctl -u orbweb -p err         # 只有 error
```

**别把全局级别提到 `debug` 还开着日志页:它会播它自己的日志。** `/logs/stream` 播的就是运行日志那个
ring,而全局 `debug` 之下 pingora 与 h2 是**每块 body 一行**的:transport 层 `Response body: N bytes`
(`pingora_core::protocols::http::v1::client`)、代理层把整块内容再打一遍(`pingora_proxy::proxy_h1`
的两个 `rx.recv()` 站点 `upstream event:` / `upstream event now:`,每块只走其中一个)、h2 每写一帧一行
(`h2::codec::framed_write` 的 `send frame=Data`)。播出去的一块又产生新的一行,新的一行接着被播 ——
套娃式放大。部署机实测(开着 `?kind=both&tail=1` 两秒):送出 **10.4 MB**、`Response body` **5 554** 行、
同一条流 `send frame=Data` **4 373** 行,`proxy_h1` 两种措辞合计 5 538 行(与 transport 的读次数对得上,
所以不是同一块打两遍),journald 抑制了 **167 631** 行。收口的地方是 ring 的入口
(`src/logger.rs::ring_worthy`):**`debug`/`trace` 只有 `orbweb*`、`access`、`slow` 这几个自己人写的进
ring**,第三方 target 的 debug 只写 stderr/journal —— 分块追踪本来就该跟字节一起看。要看传输层就
`journalctl -u orbweb | grep 'Response body'`,或者只提那一个 target:
`PUT /log/level {"level":"debug","target":"h2::codec::framed_write"}`(同理,查客户端撤流用
`{"level":"debug","target":"orbweb::proxy"}`,别动全局)。

**客户端能随便刷的流量,不进系统日志的 warn。** 一条日志值不值得 warn,看的是**服务端有没有做错事**;而「客户端能不能按自己的意愿刷出来」决定的是另一件事:它会不会把真日志挤掉。`GET /logs` 那个 ring 只有 500 条,一次扫描能把真日志全挤出去 —— 所以这一类的口径是:**每事件 `debug`(默认阈值之下,连求值都不求值),每类每分钟一条 `warn` 带上被吞掉的条数**。开窗的键是「发生了什么」(`tls:before:<监听地址>`、`tls:after:<监听地址>`、`h2`、`header-read:<错误类型>`、`admin:login-refused`…),**不是谁干的**:按来源开窗时,分布式扫描仍然是每个来源一条(部署机 24 小时 958 条握手 warn 就是这么来的),按事件开窗时,一万个来源仍然是一分钟一条。握手那三个键后面挂的是**监听地址**而不是来源:那一刻请求还不存在,端口是那一行唯一写得出的定位,不带它时多监听口的机器每分钟只放行一条、而那条只写先开窗的那个口,另外两个口正在被扫这件事只剩一个 `(+N more)`;带上它上限变成「每相位每口每分钟一条」,仍是常数。机制在 `vendor/pingora-core/src/utils/log_window.rs`(`note(key) -> Option<后缀>`),行尾挂 `(+N more in the last 60s, not written)`。
服务端/上游造成的(`Accept() failed`、后端被标记 down、缓存盘读写失败、最终代理错误)级别不动,但同样开窗:故障成立时是**每个请求**一条,而请求量是客户端定的。

部署机实测「客户端刷 60 发,系统日志涨几行」(同一台机器、同一个一次性脚本,收口前后各跑一遍;那个脚本属于
`tmp/` 夹具里的一次性脚本,没留在本机 —— 白名单只收回归夹具),所以这张表是**当时的记录**,不是一条现在还能照着跑的复现步骤):

| 客户端动作(各 60 发) | 收口前 | 收口后(实测) |
|---|---|---|
| 请求头发一半断开 | **+60** | **+2**(这一发的握手相位放行 1 + `header-read` 放行 1) |
| 带体 POST(上游抢答 401) | **+60** | **0** |
| 裸连就走(TLS 不讲话) | 1 | 1 |
| 假 SNI(无证书) | 0 | 1 |
| TLS1.0 等最老协议 | 1 | 1 |
| 选 h2 不写 preface / 未知 Host / 414 / 431 / 坏请求行 | 0 | 0 |

假 SNI 从 0 变 1 是口径换了的结果,不是变吵:旧口径按**来源**开窗,同一来源在同一分钟里互相顶掉(那一发被前面那条握手行吞了);新口径按**相位**开窗,同一来源不再互相掩盖,上限仍是每相位每分钟一条。

判断口径与 nginx 一致:nginx 把「对端没把 TLS 讲完」「客户端中途放弃」整类打成
`info`(实测 1.31.6:`client closed connection while SSL handshaking`、`client prematurely closed connection
while sending response to client`、`client terminated stream 1 with status 5 …` 全是 `[info]`),默认阈值
`error` 之下那些行根本不落盘;留在 `[error]` 的是 `connect() failed … while connecting to upstream` 这类
服务端能动手的事。orbweb 对应两处:① 代理最终错误由 `src/proxy.rs` 的 `suppress_error_log` 分流,方向按
`ErrorSource` 判,而这个方向是在**源头**贴上去的:出站方向(朝客户端写)在 `vendor/pingora-core` 里
造错误的时候就 `as_down()` / `into_down()` —— `protocols/http/v1/server.rs` 的写响应头、写响应体、
flush、四类写超时,以及 `body_writer` 透传上来的那一路;`protocols/http/v2/server.rs` 的 h2 response、
trailers、body 三处。回源方向(朝后端写)贴 `into_up()`(`v1/client.rs` 的请求头写/flush/体写超时、
`v2/client.rs` 的空体写)。两侧共用的那台写机器(`v1/body.rs`、`v1/header.rs`)**不猜方向**,由调用它
的 server / client 出口贴标签,所以 `"while writing body"`、`"flushing body"` 这种两侧同词的错误分得开
「客户端读到一半走了」和「后端把请求体写死了」。客户端撤流那一路降 `debug` 并加 `(client side)` 前缀
—— 同一件事在访问行的 `err=` 那一格里本来就有,状态码也在,所以这一路默认不打;`Upstream`/`Internal`
留 `ERROR`。同一个方向在 `fail_to_proxy` 里还保住**已经决定要回的那个状态**(`downstream_error_code`):
静态文件未命中先 `ctx.status = 404` 再写响应,写失败时访问行仍然记 404(以前记 500,站点计数因此白多
一个 5xx),并且不再对着已经断掉的流回第二条错误响应;`ReadTimedout` 是还能回话的客户端,记 408 并且
真把这条发出去;还没决定状态的客户端错误(坏请求行那类)照旧走状态表,活连接上真回 400。
② 监听阶段的握手失败(`services::listening` 的 `Downstream handshake error` / `Downstream handshake timeout`、
`apps` 的 `H2 handshake error`)每事件 `debug`,每分钟每相位放行一条 `warn`(键 `tls:before:<监听地址>` /
`tls:after:<监听地址>` / `tls:timeout:<监听地址>` / `h2`,相位看句子里那句 `before|after the certificate callback`);
`listening` 那两句都带**监听地址与对端地址** —— `Downstream handshake error on <监听地址> from <对端>: …`、
`Downstream handshake timeout on <监听地址> from <对端>`:这一刻请求还不存在,host 与 path 无从取值,连接身份就是
唯一写得出的定位,而超时那句以前连对端都没有(地址在握手拿走 stream 之前就读好了,只是先前只有失败分支用它);
`apps` 的 `H2 handshake error` 同形带上对端(`H2 handshake error from <对端>: …`):流被握手吃掉之后地址仍然拿得到,
它来自连接的 `SocketDigest`(`accept()` 时就把对端填进那个 OnceCell,`peer_addr()` 只是读它;TLS 流的
`get_socket_digest` 委托给内层 L4 流,所以这个值与「fd 还在不在」无关)。它的键仍是 `h2` 而不带监听地址 ——
`process_new` 手上没有端口,这一类每分钟全局一条,不是每口一条。
同一段里的 `Accept() failed`、
`shutdown_signal error` 仍是每事件 `ERROR` —— 这不是把整个 target 静音,真故障照打;
③ 请求头就没读完的那一路(`Fail to proxy: … while reading request headers`,出自 `vendor/pingora-proxy`
读请求的那段,`suppress_error_log` 钩子根本收不到它 —— 那时还没有可判断的会话)同样每事件 `debug` + 键
`header-read:<错误类型>` 的窗口:那个分支按构造只可能是客户端侧,头没来、连接断了、流被撤了,服务端还没开始动手。
这一句带 `client: <对端>`,而且它比握手那一路更需要地址:这条路径在 `Session` 建起来之前就返回
(`handle_new_request` → `None`),`logging` 不跑,**访问日志里一行都没有** —— 部署机 2026-12-31 一个 15 小时窗口
15 条这类 warn,同窗口 1 496 行访问日志里 `err=` 0 行、408 0 行;没有地址时默认级别只知道「有客户端慢到读不出
请求头」,不知道是谁,要查就得先把级别降到 `debug` 再等下一次。
④ 同一把窗口还套在这些点上:`Content-Length` 畸形三种(键 `cl:negative`/`cl:invalid`/`cl:encoding`)、
TLS 收尾(`tls:shutdown`、`tls:dirty-stack`)、h2 畸形流拆连接(`h2:malformed-streams`)、错误应答写不回
(`error-response`)、上游重试与最终代理错误(`upstream-retry`、`proxy-final:<状态码>`、`proxy-noupstream:<状态码>`)、
缓存路径的下游撤流(`cache-downstream-gone`)、管理口凭据失败(`admin:throttled`、`admin:bearer-refused`、
`admin:login-refused`)、管理口写端点被拒(`admin:refused:<路由模板>` —— 模板写在调用点(`PUT /config`、
`POST /reload`、`PUT /sites/*`、`PUT /sites/*/enabled`、`DELETE /sites/*`、`PUT /upstreams/*/servers`、
`POST /certs/issue`),**不是**日志里那个 `what`:后者带资源名,名字是 URL 里的字符串,进键就等于让调用方
决定键数;每个模板一分钟一条:被拒的全文在 HTTP 响应体里,
每事件那一条也照旧进 `debug`;审计行**不记**被拒的尝试(`Applier::record` 要拿一个已花掉的版本号,只看得见
被接受的改动),所以这里不能拿它当依据)、后端被标记 down(`pool:down:<后端>`)、
rewrite 链不收散(`rewrite:<站点>`)、
缓存盘读写(`cache:*`)。

**同一句话不重复说,同一件事不重复写。** 两处:

- **配置警告每进程一次**(`config.rs::first_saying`):同一份配置每次 apply/reload 都要重判一遍,但重复的那
  一遍不写日志 —— 部署机 48 小时里 `audit logging is fail-open` 报了 210 次,期间审计日志什么都没变。去重的粒度
  是**进程**:systemd 下不 fork,一次启动就是守护进程那一条(`daemon: true` 时 pingora 会 fork 工作进程,每个
  进程各说一条),之后 reload 一条不加。代价是某条警告修好之后又变坏不会重报,所以**第一条就是要处理的那条**;
  `check` 每次都是新进程,照旧全说。
  **但 `check` 与 `reload` 把它说在 stdout,不写日志**(`config.rs::say_warnings_on_stdout`):unit 里
  `ExecStartPre=orbweb check`、`ExecReload=orbweb reload`,它们的 stderr 也进 journal,于是一次 restart 同一句
  话落两条 —— 部署机实测一次 `systemctl restart` 写 **2** 条 `audit logging is fail-open`,一天的重启攒出
  **475** 条。  这两个命令本来就是给人看的那一个。**订正一处口径**:改的是**优先级**不是条数 —— systemd 下 stdout 也进
  journal,journal 里一次 restart 照旧是两条,只是 `check` 那条现在是 `PRIORITY=6`(info)、守护进程那条是
  `PRIORITY=4`(warning),于是 `journalctl -p warning` 只剩一条。真要只剩一条,得去掉
  `ExecStartPre=orbweb check`(让 `run` 自己校验)或给 `check` 的 stdout 加 `StandardOutput=null` 的 drop-in。
- **`--upgrade` 等 fd 的那几秒不写 ERROR**(`transfer_fd::accept_with_retry_timeout`):`EAGAIN` 就是「老进程还没
  递过来」,是等待本身的形状,而它**每重试一次写一条** —— 一次**成功**的升级也要写满 5 条 error(部署机 24 小时
  16 条,而那些升级全都成功了)。现在每重试一条是 `debug`;要看的终态失败一条没少:放弃时返回 `Err`,`load_fds`
  的调用方写 `Bootstrap failed on error: …, exiting.` 再 `exit(1)`(`bootstrap_services.rs`)。等之前另有**一条**
  `info!` 说清在等什么、最多等多久(实测上限 6 s),让那几秒的沉默有个归属;真拿不到 fd 时再补一条 `error!`,
  说清是谁在没递、后果是什么(三种可能与现场复现见「交接」一节)。以前这里只有一个裸的
  `Bootstrap failed on error: EAGAIN`,不说是谁在等什么(实测:冻住前手,新进程等满 6 s 退 1)。
- **客户端能刷的日志按事件开窗**(`vendor/pingora-core/src/utils/log_window.rs`):每个键每分钟第一条照写,
  其余只计数,下一条放行时带上 `(+N more in the last 60s, not written)`;每事件那条改 `debug`,默认阈值之下
  不产生任何写入。键是事件类别而不是来源地址 —— 按来源开窗挡不住分布式扫描(实测一次突发峰值 453 条/分、
  24 小时 958 条),按事件开窗把它压成一分钟一条。要保的不是磁盘,是 `GET /logs` 那个 ring 的 500 条容量。
  (`tls:*` 那三个键带的是**监听地址**不是来源:那一行的对端还没交出请求,端口是它唯一的定位,见上面「客户端能随便刷的流量」。)
  表膨胀也有闸:键数超过 4096 就清掉窗口已过期的那些。`header-read` 这一路**按错误类型分键**(`header-read:ReadTimedout`
  之类):同一个出口既收慢请求头的超时也收扫描器的半路 FIN,共用一键时一分钟只有一条出得去,而那条写的是「谁先开窗」的
  原文、其余只留 `(+N more)` —— 慢请求头的风暴就可能被记成一次 `unexpected eof`。分键之后每类各有一分钟一条,
  总量仍是常数。慢请求头本身是被掐的:部署机实测三种节奏(半个请求行后静默、每 3 秒挤 1 字节、每 20 秒挤 1 字节)
  都在 **30.0 s** 整被服务端关掉(`server.downstream_header_timeout` 是累计值,不因客户端继续喂字节而重置),
  50 条这种连接挂着时正常请求仍是 200 / 0.026 s。

**`unexpected eof while reading` 是 CDN 在讲话,不是扫描器。** 这一句占握手失败的大头(部署机 24 小时
5 503 条握手失败里 **5 173 条**是它),按 Cloudflare 公布的 IPv4 段(`https://www.cloudflare.com/ips-v4`,
15 段)对源地址,其中 **4 797 条(93%)落在 CDN 的回源网段**。其余几类各归各的:`no suitable signature
algorithm` 75 条里 CDN 占 31(那是 SNI 名没有证,见 [docs/08](08-tls-acme.md) 与 WORKLOG 6.50),而
`no shared cipher` 43、`unsupported protocol` 30、`wrong version number` 26、`http request` 25 这几类
**一条都不来自 CDN** —— 公网扫描器是那些,这一句不是。突发形状也对得上:13:55:44–13:55:49 **六秒里 841 个
不同源地址各来一次**(808 个在 CDN 段),那分钟的访问日志 **0 行**(没有任何请求到源站),journald 里这
六秒除了握手行什么都没有(没有 reload、没有 fork),监听队列 4096 而 `TcpExtListenOverflows` = **0** ——
不是接不过来。CDN 边缘把 TCP 建好、握手做一半就丢,正是回源连接池预热/回收的样子:后面没有请求要用它。

openssl 3 在「TLS 握手没做完而 TCP 先到尽头」时就是这一句,它本身**不区分走到哪一步**:一个字节都没发、半个
ClientHello、整个 ClientHello、把服务端那一趟(ServerHello/证书/Finished)读回去之后再关 —— 这四种在 openssl
的话里是同一句。分出它们的是**我们走到哪一步才断的**,`vendor/pingora-core` 的
`protocols::tls::boringssl_openssl::server::handshake_with_callback` 于是把两处失败分开措辞:

- `TLS accept() failed **before** the certificate callback: …` —— openssl 还没走到要证那一步,也就是**没拿到能用的
  ClientHello**。裸连就关的探针、半个 hello、`no shared cipher`/`unsupported protocol`/`version too low` 这类
  hello 内容被拒,都在这一侧。
- `TLS accept() failed **after** the certificate callback: …` —— ClientHello 已解析、`SniSelector` 已经跑过
  (按名字挑了证,或者判定该名字没证),**对端是看着我们的答复走开的**。

两句的句尾都带上客户端在 ClientHello 里自报的名字:`… callback (sni app.example.com): error:…`,没填是
`(no sni)`。一台机子上十几个域名共用一个 IP 时,「是哪个名字没证 / 是哪个名字在敲」以前只能看计数涨没涨,
现在这一行直接答。这个名字是对端写的,所以按不可信输入处理:非可打印字节换成 `?`、最长 253 字节、分相位的
那半句一个字都不动(错误窗口按 `after the certificate callback` 分组,所以名字只能挂在句尾)。

两半各自内部一字不差(`src/tls.rs` 的 `tls::tests::early_closes_split_at_the_certificate_callback` 拿四种对端
行为钉:前两种落在 before、后两种落在 after,并且断言行里说的相位与「证书回调到底跑没跑」对上 —— 相位不是
自报自话)。相邻三句也钉住了,它们是这一句**不是**的东西:对端 RST 是 `Connection reset by peer (os error …)`
(不带 openssl 错误码),对端发 `close_notify` 是 `unexpected message`,对端讲明文是
`tls_validate_record_header:http request`。所以这一句只说两件事:**对端自己干净地关了连接(FIN,不是 RST),
而且关在握手完成之前**。看到它先问「这个源地址是谁、哪一侧断的」,不要去查证书 —— 证书给不出是
`no suitable signature algorithm`(它在 after 一侧),客户端不认它是 `tls alert bad certificate`,都不是这一句。

级别存在一个原子里,每条日志读它,所以**运行中就能调**、不需要重启也不需要 `RUST_LOG` 重来一遍:

```sh
curl -s -H "$H" $A/log/level                                    # 现在是什么级别
curl -s -X PUT -H "$H" -H 'Content-Type: application/json' \
     -d '{"level":"debug"}' $A/log/level                         # 立刻生效,再抓一遍就有 debug 行
curl -s -X PUT -H "$H" -H 'Content-Type: application/json' \
     -d '{"level":"info"}' $A/log/level                          # 查完调回去
```

它不改配置文件,因此不需要 `If-Match`、不产生新版本,重启回到默认 `info`(或启动时 `RUST_LOG` 给的那个);级别变了会往 error log 记一行,而且那一行是 error 级 —— 无论刚把阈值调到哪儿它都留得下,否则日志里看不出这一段为什么突然变密。带 `"target":"access"` 就只调那一个 target(`RUST_LOG` 的 `target=级别` 与它写进同一张表,后写的算,`GET` 的 `targets` 字段列的就是这些)。

**access log** 有两种落点,由 `server.access_log.file`(站点可用 `access_log.file` 覆盖)决定:

- 没配 `file` → 走 log target `access`,即进 stderr(或 daemon 模式下的 `error_log`),受 `RUST_LOG` 管。
- 配了 `file` → 直接追加到该文件,**不经过 `RUST_LOG`**。每个站点可以写自己的文件;站点只写 `file` 时 `format`/`slow` 等字段继承 `server.access_log`。
- `slow` 阈值命中时,同一行还会以 target `slow` 再记一次 warn,所以慢请求总能从 error log 里看到,即使访问日志写进了文件。

写入是异步的:每行进一条有界队列,由专用写线程落盘;队列排空就 flush,而且是**无条件**的(`tail -f` 空闲与高压下都几乎不滞后)。`server.log_flush`(默认 1 s)不是缓冲滞留上限,它只是写线程空闲时的唤醒节拍,见 [12-async-log-writer.md](12-async-log-writer.md) 第 3 条。优雅停机前,`onexit` 注册表会把队列排空、最终 flush 再退出(**`server.shutdown_drain` 耗尽为止**,默认 2 s,不是 `grace_period`),所以优雅停机期间的最后几个请求不会掉。写日志失败**不会让请求失败**:该路径在一秒内不再重试并丢弃期间的行,同一文件的告警至少间隔 10 秒,磁盘满不会淹掉 error log;丢弃计数在 `GET /metrics` 的 `orbweb_log_dropped_total` 上。设计见 [12-async-log-writer.md](12-async-log-writer.md)。

### 轮转

`orbweb reload` 一进来就重开所有已打开的日志文件(等价 nginx 的 `kill -USR1`),所以 `postrotate` 只需要触发一次 reload:

```text
/var/log/orbweb/*.log {
    daily
    rotate 14
    compress
    missingok
    sharedscripts
    postrotate
        /usr/local/bin/orbweb reload -c /etc/orbweb/orbweb.yaml >/dev/null 2>&1 || true
    endscript
}
```

被改名(不是被删)的旧文件继续持有原来的 fd,已经握着它的请求写完即止;下一次写入才打开新文件,追加模式保证已写内容不丢。

重开日志排在配置校验之前,所以轮转不会被配置状态拖累:即使那次 reload 因为结构改动被拒绝(见下节)或者配置文件已经写坏,日志文件照样重开,新行立刻落到新文件。reload 顺带把磁盘上的配置换进来这件事仍然成立 —— 轮转之后如果配置确实变了且是站点级改动,它会一并生效。

## 热加载

`SIGHUP`(或 `orbweb reload`、`systemctl reload orbweb`)触发 `reload.rs::Applier::apply(Source::File)`:重读入口文件与全部 include → 全量校验 → 比对结构指纹 → `Pools::apply` 把后端池原地挪到新配置 → 为每个 listener 建新 `SiteTable` → `ArcSwap::store` 换表。存量连接继续用它开始时拿到的那张表,新请求立刻看到新表,所以换表期间不会看到半新半旧的状态。

后端池不换服务对象。`pool.rs::BackendSet` 是 orbweb 自己的服务发现(pingora 的 `Static` 建好即冻结,`set`/`add`/`remove` 是 crate 私有),`Pools::apply` 换掉它持有的后端集合与逐请求选项(超时、`tls`/`sni`、`retries`、`next_upstream`、`passive`),随后 `Pools::refresh` 让每个 `LoadBalancer` 立刻重跑一次 discovery。留下的后端保住健康状态与保活连接,被换掉的下一次 `select` 就不再出现。

同一个 `apply` 也是 Admin API 的写入口(见下节),所以「改文件再 reload」与「从 API 推一份配置」接受同一套配置、拒绝同一套改动。被拒的写入也不留半个文件:校验没过根本没写;写进去之后才被后端池或站点证书拒下的,写入之前的那份原文会被写回去,文件还是那次写入之前的样子 —— 磁盘上不留一份这个进程拒绝运行的配置,否则下一次启动要么直接起不来、要么从 last-good 快照起来,两个都不是拒绝时告诉你的那件事。只有退回原样自己也失败时(目录写不下去),正文才会点名「这个文件现在留着被拒的文本」。

### 改扩展名表(它不在 YAML 里)

静态响应的类型来自一张扩展名表,默认 `/etc/orbweb/mime.types`(nginx 的 `mime.types` 格式,`server.mime_types` 可以指到别处)。部署时把仓库里那份抄过去:

```bash
install -m 0644 conf/mime.types /etc/orbweb/mime.types
orbweb check -c /etc/orbweb/orbweb.yaml   # 末尾的 `mime types <路径> (N extension(s))` 就是当前用的那张
```

那个文件**不在**也一切正常:二进制里编着同一份,所以容器里什么都不装也不会全站变成下载(只有 `server.mime_types` 自己指了一个不存在的路径才算配置错误 —— 写了路径却读了另一张表)。改完 `orbweb reload` 就换表,它不在结构指纹里,不需要 正常重启;写坏了(少一个分号也算)整次 reload 被拒、报错点名行号,正在用的那张表原样继续服务:

```bash
sed -i 's|^    text/css  .*|    text/plain  css;|' /etc/orbweb/mime.types
orbweb reload -c /etc/orbweb/orbweb.yaml
curl -sI https://one.test/app.css | grep -i '^content-type'   # text/plain
```

`ProtectSystem=strict` 只把 `ReadWritePaths` 那几个目录改成可写,`/etc` 仍然可读,所以这张表在 hardened unit 下照常读得到。类型口径见 [04-features.md](04-features.md) 的「扩展名 → `Content-Type`」。

### 让文件自己触发(可选)

`server.watch_config: 5s` 会多起一个 watcher,按周期检查「当前配置来自哪些文件」有没有变(指纹之外,同一轮里还把 `include:` 的每一项重新展开一次 —— 新落进来的 fragment 不改任何已统计文件的 size 与 mtime,只有展开看得见它),变了就交给同一个 `apply`,不用发信号。Linux 上它还同时盯着这些文件所在的目录**与 `include:` 指的那些目录**(`inotify`),事件一到就立刻检查一次,所以周期是兜底而不是延迟 —— 配 `30s` 也是毫秒级生效;其它平台只有周期,延迟就是周期本身:

```yaml
server:
  watch_config: 5s   # 默认不设 = 关
```

- 看的是入口文件 **和它 include 到的每个 fragment**(改 `conf.d/` 里的文件同样生效),以及 `include:` 的目录里**新出现的 `*.yaml`/`*.yml`**(新落一个 fragment 同样不用发信号)。不看没被任何配置引用的文件,`10-site.yaml~` 这类编辑器残留也不算一次变更 —— 这个信号同时是 `PUT /config` 的 412 依据,误报会把之后的写入全挡住。
- Linux 上目录监视**从进程起来那一刻**就挂着,不是等到第一次轮询之后 —— 所以启动后的第一次编辑也是事件先到,`watch_config` 写多大都不会让第一次编辑白等一个周期。日志里那句 `watching N configuration directories for changes` 报的是**内核真接下的**目录数:配置里一个不存在的 `include:` 目录会被内核拒掉,不算进这个数。没有事件源的平台上这句根本不会出现(那时正确的说法就是上面那行轮询周期)。
- 判定用 size + mtime,不读内容:轮询一直在跑,文件很少动,而真要重载时文件本来就要重读。文件消失也算变化(缺文件的指纹是真实文件取不到的值)。
- 应用失败(文件写坏、结构改动)只报一次 `watched configuration change refused`,同一份文件不会每秒重报;它再变一次就重新判。失败期间旧配置继续服务。
- 与 Admin API 同时开不冲突:API 写完文件会刷新指纹,watcher 不会紧接着再应用一次。被拒的那笔同理 —— 它把原文写回去并重新对齐指纹,而「写 → 应用 → 被拒就还原 → 对齐」是一个临界区,轮询挤在中间也看不到自相矛盾的中间态;否则 watcher 会把那次还原当成一次新改动应用掉:版本 +1、审计多一行、每个客户端的 `ETag` 白换,而配置一个字没变。
- 默认关的原因:配置由 Ansible/consul-template 这类工具持有时,两个写入者会互相覆盖。要么用 watcher,要么让工具自己 `orbweb reload`。
- 生效需要新进程(它喂 `ServerConf`,启动读一次):正常重启或 Linux `--upgrade`。

验证:`tmp/watch_check.sh` 起真进程,改 fragment 断言无信号生效、写坏断言旧配置继续服务且错误不重复刷、修好断言下一次照样应用,**新落一个 fragment** 断言同样无信号生效(而一个 `include:` 不认的文件不算变更);另有五轮「被 API 拒掉的写入」,断言跑完之后应用过的版本数一个没多。

| 能热加载 | 不能热加载(需正常重启或 Linux `--upgrade`) |
| --- | --- |
| `sites` 全部内容与增删(站点、location、限速、认证、`allow/deny`、`rewrite`、`return`、静态目录、`cache`、`max_body_size`、响应头改写) | `server.*` 其余字段:喂给 `ServerConf`,pingora 只在启动读一次;`server.cache` 的预算随服务一次性分配 |
| `server.access_log`(含 `file`/`format`/`slow`):被 `SiteTable::build` 合并进每个站点,所以刻意**不在**结构指纹里 | `listen` 的增删、`addr`、`tls` 的 cert/key/h2 |
| 站点级 `access_log` 覆盖 | `upstreams` 的增删(池的集合)、`algorithm`(换一个 `BackendSelection` 就是换一个服务)、`health_check`(探针由那个服务持有) |
| `upstreams` 的 `servers` 与权重、`tls`/`sni`/`verify_cert`/`h2`、三个超时、`retries`、`next_upstream`、`passive`:池原地更新 | |

**校验新配置不是原地做的**:`Applier` 把待校验的文本写到入口文件旁边一个 `<入口>.probe.<pid>.<n>` 里(`with_extension` 会把原扩展名换掉,`orbweb.yaml` 变的是 `orbweb.probe.1234.5`),再 `Config::load` 那个文件,读完删掉(`reload.rs`)。所以**配置目录必须对服务用户可写** —— 只读的 `/etc/orbweb`(`ProtectSystem=strict` 的默认结果,或者目录属主是 root)会让每一次 reload 都失败:

```text
[ERROR orbweb::reload] reload failed, keeping the running configuration:
  cannot write a validation probe next to /etc/orbweb/orbweb.yaml: Read-only file system (os error 30)
```

这条依赖在三个地方都会说话,不必等第一次 reload 失败才知道:`check` 与启动都会 warn `<入口文件>: cannot be written (…)`,后面跟着「reload 与 `PUT /config` 都会被拒」;`orbweb reload` 在发信号**之前**自己试写一次,写不进去就退 1(它原来的退出码只表示信号送达,注定被拒的一次也不例外)。Admin API 的 `PUT /config` 要写的是配置文件本身,同一个目录,所以「控制口能改配置」也依赖这一条。`check` 为了这条会写一个 `.orbweb-writable.<pid>` 再删掉,其余只读。

被拒绝时报文点名是哪几项(逐项指纹,不是整体哈希),`added`/`removed` 也会标出来:

```text
[ERROR orbweb::reload] reload failed, keeping the running configuration:
  upstream `app` changed, listen `web-tls` (added) changed;
  apply with `orbweb run --upgrade` on Linux or restart the service (a reload applies sites, backend membership and per-upstream options)
```

旧配置原样继续服务,进程不受影响。改完站点想确认换没换成功,看这条 info:

```text
[INFO orbweb::pool] upstream `app`: backends now 10.0.4.11:8080, 10.0.4.12:8080
[INFO orbweb::reload] listener web: configuration 4 applied, 4 site(s)
[INFO orbweb::reload] cache: 1048576 of 268435456 bytes held
```

最后一行是刻意的:缓存不随热加载重建,所以热加载后仍要告诉你它现在占了多少预算。

## Admin API

`server.admin` 配了才有,默认不开(它能改配置、能写文件)。完整语义与错误码见 [07-admin-api.md](07-admin-api.md),这里是日常几条:

```sh
A=http://127.0.0.1:18080
H='Authorization: Bearer s3cret'                    # 账号只有一个:`orbweb`;这个头带的就是它的密码

curl -s $A/healthz                                  # 不要密码,给监控用
curl -s -H "$H" $A/status | jq                        # 版本、每个 listener 的站点数、后端 marked_down
curl -s -D - -H "$H" $A/config -o candidate.yaml      # 响应头的 ETag 就是版本号
curl -s -H "$H" -H 'Content-Type: text/yaml' \
     --data-binary @candidate.yaml $A/check | jq      # 只验不写
curl -s -H "$H" -H 'If-Match: "3"' \
     --data-binary @candidate.yaml $A/config          # 版本不对就 412,不会覆盖别人
curl -s -X POST -H "$H" $A/reload                     # 等价于 orbweb reload
ls -l /etc/orbweb/orbweb.yaml.last-good/              # 上一次能正常启动的配置(入口文件坏到来不及启动时,进程用它顶着);只留最近两代,更早的自动删
curl -s -X POST -H "$H" -H 'Content-Type: application/json' \
     -d '{"url":"https://one.test/img/logo.png"}' $A/cache/purge    # 发布后清掉一个 URL
curl -s -X POST -H "$H" -H 'Content-Type: application/json' \
     -d '{"prefix":"https://one.test/img/"}' $A/cache/purge         # 或清掉一整棵子树
curl -s -X POST -H "$H" -H 'Content-Type: application/json' \
     -d '{"site":"one"}' $A/cache/purge                             # 或清掉这个站点应答的全部主机
curl -s -X POST -H "$H" -H 'Content-Type: application/json' \
     -d '{"all":true}' $A/cache/purge                               # 或清掉这台进程存的全部
curl -s -H "$H" $A/certs | jq                                        # 每个 SNI 名用哪张证、还剩几天、
                                                                    # 哪些站点在等首次签发
curl -s -X POST -H "$H" -H 'Content-Type: application/json' \
     -d '{"site":"acme"}' $A/certs/issue                            # 首次签发要人下单,见 08-tls-acme.md
curl -s -H "$H" $A/metrics                                           # Prometheus 文本,见 10-metrics.md;
                                                                    # 可改用只读 metrics_token
curl -s --unix-socket /var/run/orbweb-admin.sock -H "$H" \
     http://admin/status                                             # listen: unix:/var/run/... 时没有端口
```

三条要记住的:

- `PUT /config` 不带 `If-Match` 直接 412。这是防「Web UI 里开着旧页面,一保存把别人刚改的站点抹掉」;确实要强行覆盖就发 `If-Match: *`。
- 版本号对上了也可能 412:磁盘上有一次**还没被应用**的编辑(`watch_config: 0`,默认)。这时写下去就会删掉那次手工改动,所以先 `POST /reload` 把它应用掉,或者 `GET /config` 读现在的内容。
- 版本号对上了、盘上也没动过,还是可能 412:写入要排 apply 那把锁,排队期间另一个变更被应用了(另一个人的保存、一轮 watcher、一个 `SIGHUP`)。这一种是**一个字都没写进去**,带上新的版本号重发一次就行 —— 版本号从 `GET /config` 的 `ETag` 拿。
- 写请求先验后写:校验或结构指纹过不去时**文件保持原样**,运行中的配置也不动,所以 409/422 之后不需要任何补救动作。
- 版本是进程内计数,重启回到 1,内存里的历史也只剩启动时那一版。`server.admin.audit_log` 记的 JSONL 是磁盘上唯一的变更线索,想留历史就把它交给日志轮转以外的归档。
- 日志级别可以运行中调(`PUT /log/level`),证书首次签发要人下单(`POST /certs/issue`),这两个都不改配置文件。
- `server.admin.allow` 不写就是任何来源,但默认监听只在回环地址。非回环绑定必须显式配置密码且会产生明文监听警告;限制来源并使用可信 TLS 前置。
- 除管理密码外,可配置独立 `metrics_token` 供抓取器只读 GET/HEAD `/metrics`;它不能访问管理配置。
- `/cache/purge` 清的是响应缓存,不是配置:不要求 `If-Match`、不产生新版本、不进审计日志,只回 `{"purged":N,"bytes_freed":B,…}`。正文里的 URL 必须和当初存它时那次请求的 `scheme://host/path?query` 完全一致,`?v=1` 清不掉 `?v=2` 的条目;`server.cache.max_bytes: 0` 时没有存储,返回 409。

### 换进程之后为什么要重新登录

管理页的会话只在进程内存里(`src/session.rs`),而管理口 `127.0.0.1:18080` **不参与 fd 交接**(pingora 只搬自己的监听口):旧进程排空到一半才放手,新进程每 100ms 重试一轮、最多等 `grace_period + shutdown_drain + 5` 秒(上限而已,端口一空出来就绑上)。实测一次交接的时间线(一个每 0.3 秒读 `/status`、遇到 401 就自动重登的客户端):

```
18:14:32 登录 200
18:14:45 SIGQUIT(交接第 1 步)
18:14:48 连接失败 → 18:14:51 401 → 立刻重登 200   ← 登进正在退休的那一代
18:15:12 systemd 二次接管 → 18:15:18 又 401 → 再登 200 → 之后 173 次全 200
```

- **每换一代进程必然重登一次**,这是会话不落盘的定价(`src/session.rs` 顶部写了理由:不想存一个自己还需要轮换计划的密钥)。
- 用「drop-in + 手工接棒 + `systemctl start` 二次接管」这套两步交接(见 systemd 一节)会造出三代进程,**于是一次部署要重登两次**;第一次常常登进正在退休的那一代,几秒后又变 401 —— 这就是「要输好几次密码」。
- 空窗实测 3–6 秒(`still held` 那行到 `admin api on http://…` 之间)。这几秒里管理页的 API 请求会失败(443 那一跳没人可转发),登录请求本身就上不去。开着 SSE 日志流不延长空窗:axum 收到停机信号就释放监听口。
- 页面没有多此一举:只有 401 才清会话弹表单(`web/src/api/http.ts`),5xx 与网络错误只报错。
- 要消掉空窗,要么让旧进程在收到停机/交接信号的第一时间释放管理口,要么把管理口也接进 fd 交接;要连那一次必要重登也省掉,得让会话跨进程存活,那就先要回答密钥放哪、怎么轮换。

### 密码与账号名从哪来,怎么换

两个都只写在配置里,盘上没有第二份凭据文件:

- `server.admin.password` 写了就以它为准;没写,进程启动时生成一个 24 位密码,打到 console(`journalctl -u orbweb -b | grep 管理员` 找得到),**只活到这个进程** —— 不写文件,下次重启就是另一个。启动行里也写了它是哪来的:`admin api on http://127.0.0.1:18080 (account orbweb, bearer password required, password from server.admin.password; …)`,没写时那半句是 `password generated for this process, not written down`。
- **换密码 = 改那一行再重启**。它不影响已经登录的浏览器:会话是进程内的,新进程一启就全部作废,所有人重新输一次。
- **改账号名 = 改 `server.admin.account` 再重启**(不写就是 `orbweb`)。名字要 1-64 个 `A-Za-z0-9._+-@`(`deploy-bot`、`ops.admin`、`bot@example.com` 都行),不像 `check` 直接拒(`server.admin: \`account\` \`two words\` is not an account name; …`)。改对之后启动行、`/whoami`、`POST /login` 的 `name`、登录日志与审计都叫那个名;登录本身只输密码,页面上没有账号框。没有改名的接口:从前那个 `PUT /account` 与它写的 `admin-account.txt` 一起删了,不留「运行时改了、重启又回去」的第三种状态。
- `orbweb check` 不生成密码也不留文件,所以 unit 里的 `ExecStartPre=… check` 不会在配置目录写东西。

- 共用密码的脚本不能在审计中证明各自身份;`X-Orbweb-Actor` 只是未经验证的自报备注,认证主体始终是管理账号。

## 升级与重启

Linux 上可通过 fd 交接平滑更换二进制或应用需要新进程的结构性配置。先校验配置,确认旧进程仍在服务、两代进程使用相同且互相可见的 `server.pid_file` 和 `server.upgrade_sock`,再以服务账号及所需权限启动新进程:

```sh
orbweb check -c /etc/orbweb/orbweb.yaml
orbweb run -c /etc/orbweb/orbweb.yaml --upgrade
```

新进程绑定交接 socket 后自动向旧进程发 `SIGQUIT`;旧进程推送监听 fd,随后排空并退出。**不要再手工补发 `SIGQUIT`**:pid 文件可能已指向新进程,重复发信号可能干扰接棒者。手工编排 `SIGQUIT` 时必须事先确保接收端已经就绪;没有接收端时,有监听 fd 的旧进程发送失败后会继续服务。`SIGTERM` 是正常优雅停机,不会发送 fd。没有旧进程时 `--upgrade` 会告警并按冷启动绑端口。非 Linux 不支持 `--upgrade`,应正常重启。

交接前会检查 socket 父目录、路径长度和同名普通文件,并用 `<upgrade_sock>.lock` 排斥并发交接。两端各自读一次 `SO_PEERCRED`(内核在 `connect()` 时填的,冒充不了):**接收端**只收同账号或 root 送来的 fd,其余当场拒绝并继续等合法对端;**发送端**在发出任何一个 fd 之前先看对面是谁,账号不对就一个都不发、自己继续服务。接收口从 `0666` 改成 `0600`,并且 accept 到的连接改成非阻塞、带期限读 —— 以前一个本机进程只要 `connect()` 上去不发数据,就能把这次交接永久占住。

这两条合起来证明的是「同一个账号,或 root」,**不区分同账号下的两个进程**:能连上这个 socket 的账号本来也能读配置文件(管理口令与全部私钥都在里面),所以再验一层没有意义。因此目录仍然要紧:名字被别人抢先 bind 时,新结果是被拒的交接(两侧各一条点名对端 pid/uid 的日志)而不是被人接走监听口 —— 少了一次升级,不是一次泄露。`check` 与启动都会对「任何账号都能建文件的目录」(如默认 `/tmp/orbweb.sock`)给一条警告。

就绪确认已有(`--upgrade` 等自己的接收端真的绑上才发信号);跨账号之外的「这两个 orbweb 是不是彼此的接棒者」没有更强的凭据可查,别把它当成已认证通道用在不受信的多用户主机上。

**首次从现行禁用版迁移须正常重启一次**:该旧进程不通过 `SIGQUIT` 发送监听 fd,新进程恢复功能并不能改变旧进程。预留停机窗口,先正常停止旧进程再启动新版;`systemctl restart orbweb` 本身不是零停机操作。此次迁移的部署路径以及后续版本之间的交接协议和兼容边界仍须由集成方确认,未确认前不要假定可以平滑切换。

管理 API 的 TCP/Unix 监听不在 pingora 的 fd 交接名单中,新进程需等待旧进程释放后重新绑定,可能有短暂空窗;检查新进程日志和 `/status`。交接过程中的服务与连接应由部署方监控。旧版 Linux 测试曾记录容器中 `grace_period: 5s` 时 Bootstrap 0ms、BootstrapComplete 1005ms、Running 1071ms、admin_api 5085ms;另一次从 `SIGQUIT` 到旧进程退出约 40 秒,均为历史数据,不代表本次验证。

**接棒进程的二进制必须与运行中那个同名。** `--upgrade` 先认「pid 文件里那个进程是不是同一个 orbweb」,判据是
`/proc/<pid>/exe` 的**文件名**(`reload.rs::same_program`)。用备份名(如 `orbweb.prev-20261230-0112`)启动接棒进程,
它会告警 `… is not an orbweb: nothing to upgrade from`,然后想按冷启动去绑端口 —— 而端口正被运行中那个占着,于是
**立刻**失败:先一句 `listen <id>: bind <addr>: Address already in use`,再一句 `--upgrade: nothing was taken over
from <pid 文件>, and binding fresh is not possible …`,退出码 1。实测(2026-12-30)**0 秒退 1、0 行绑定重试、0 行
panic**,运行中的那个不受影响。改之前这里是 29 行 `is in use, will try again` 然后 `Failed to build listeners`
panic,而且 **panic 之后进程不退出**(panic 落在服务工作线程里,主线程还在跑),等于留一个占着 pid 文件的僵尸。
要做新旧版本的对照实验,先把旧版本 `cp` 成一个叫 `orbweb` 的路径。

装机前把当时那个二进制备份成 `orbweb.prev-<时间>` 再覆盖安装(备份名不能用来接棒,见上)。
**备份只留最近两个不同版本**:一个二进制约 27 MiB,一天装四五次就是 100 MiB+/天(实测一台机上
攒到 22 个、572 MiB);回滚只需要回到上一版或上上版,更早的版本从源码仓构建即可。清的时候
**先按内容去重再按时间留两个** —— 同一个版本装两次会留下两个字节完全相同的备份,那只算一个,
按文件名数会把自己骗过去。

### systemd 监管下的二次交接

手工起的接棒进程不归原 unit 监管。要在 Linux 交接后重新由 systemd 管理,可进行两次交接;仅在旧版本确实支持交接且已接受上述身份风险时使用:

1. 保持 `server.daemon: false`,确保两代进程使用相同、互相可见的 pid 和 socket 路径。默认 `/tmp` 被 unit 的 `PrivateTmp` 隔离,应提前将两者配置到服务账号可访问的共享专用目录,并让旧进程以该配置启动。核对新二进制、配置、证书与状态目录的权限;如需绑定新的特权端口,手工进程也需相应能力。更换二进制时使用同目录临时文件再原子替换,不要原地覆盖正在执行的文件,例如:

   ```sh
   install -m 0755 target/release/orbweb /usr/local/bin/orbweb.new
   mv -f /usr/local/bin/orbweb.new /usr/local/bin/orbweb
   ```

2. 为 unit 创建临时 drop-in,让下一次 `start` 的 `ExecStart` 带 `--upgrade`,然后执行 `systemctl daemon-reload`。这一步不停止运行中的服务:

   ```sh
   mkdir -p /etc/systemd/system/orbweb.service.d
   printf '[Service]\nExecStart=\nExecStart=/usr/local/bin/orbweb run -c /etc/orbweb/orbweb.yaml --upgrade\n' \
     > /etc/systemd/system/orbweb.service.d/upgrade.conf
   systemctl daemon-reload
   ```

3. 在 unit 外以服务账号和所需权限启动新二进制:`runuser -u orbweb -- setsid /usr/local/bin/orbweb run -c /etc/orbweb/orbweb.yaml --upgrade &`。它会自动向旧主进程发 `SIGQUIT`,不要补发。确认新进程已接管业务监听并健康应答,等待旧 unit 主进程排空退出、unit 变为 inactive;失败时先排查日志和实际监听者,不要盲目继续。
4. 执行 `systemctl start orbweb`。临时 drop-in 使 systemd 启动的进程从手工进程再次接管;再次核对业务监听、管理口、日志以及 `systemctl show -p MainPID --value orbweb` 与 pid 文件,并等待手工进程排空退出。确认成功后删除临时 drop-in 并 `systemctl daemon-reload`,无需再重启。不要用 `systemctl restart` 代替任一次交接,也不要依据固定 sleep 猜测进程已就绪或退出。

### 换进程之后客户端要重试一次:监听口不发会话票

TLS 1.3 的会话票让客户端下次连接少一个来回,但票是用 openssl 建 `SSL_CTX` 时**随机生成的密钥**加密的,orbweb 没有把它交给后继进程的通道 —— 换进程之后,老进程发的票全部解不开。而这个 openssl 遇到解不开的 PSK **不退回全握手**,直接判 ClientHello 里的 PSK 扩展不合法并掐断连接:

```
WARN  pingora_core::services::listening] Downstream handshake error on <监听地址> from <对端>:
  TLSHandshakeFailure context: TLS accept() failed before the certificate callback:
  error:0A00006E:SSL routines:tls_parse_ctos_psk:bad extension:ssl/statem/extensions_srvr.c:1610:
```

(这行是加 SNI 之前抓的;现在同一句的句尾是 `(sni <名>)`,没填是 `(no sni)`,见「TLS 握手噪音」。)

客户端那一头只是「连接失败了」,浏览器重试到不带票的那一次才连上(实测 2–6 秒,管理页上就是「要点两三次登录」);请求根本没生成,所以访问日志里查不到,只有上面这行握手日志。为此监听口**不发会话票**(`src/main.rs` 的 `tls_listener` 里 `set_num_tickets(0)`):没有票就没有能带回来的旧票,代价是每条新连接多一个往返。

- 验:握手永远是新会话 —— `{ sleep 2; echo Q; } | openssl s_client -connect 127.0.0.1:443 -servername <名>` 那一格永远是 `New`,不会出现 `Reused`。
- 改配置之前手上已经有票的客户端,还会各撞一次,用完就没了。
- 要恢复续用只有两条路:交接时把票密钥传给后继(要动 pingora 的交接通道,openssl crate 也不暴露那个回调),或者落盘一把票密钥(nginx `ssl_session_ticket_key` 的做法,代价是一把要轮换的长期密钥)。

## systemd

仓库的 unit 在 `deploy/orbweb.service`,关键几行:

```text
Type=simple
User=orbweb
Group=orbweb
ExecStartPre=/usr/local/bin/orbweb check -c /etc/orbweb/orbweb.yaml
ExecStart=/usr/local/bin/orbweb run -c /etc/orbweb/orbweb.yaml
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure
RestartSec=2s
KillSignal=SIGTERM
TimeoutStopSec=45s
```

- `Type=simple` + 配置里 `daemon: false`:systemd 保持 supervisor 身份。
- `ExecReload=/bin/kill -HUP $MAINPID`:`systemctl reload orbweb` 直接给主进程发 `SIGHUP`,**不读 pid 文件**,因此不受 pid 文件路径影响。unit 的注释也说明:等价的 `orbweb reload -c ...` 会先校验文件再发信号,所以 `ExecStartPre` 不需要为 reload 兜底。
- `ExecStartPre` 跑 `check`:配置坏了根本起不来,`Restart=on-failure` 也就不会反复重启刷日志。
- `KillSignal=SIGTERM` 是优雅停机:停止接受新连接并等待存量请求排空。等待现在是**条件等** —— 在途计数归零就提前结束,所以空闲时 `systemctl stop` 是几十毫秒而不是睡满 grace;`TimeoutStopSec=45s` 仍要明显大于 `server.grace_period + server.shutdown_drain`,否则 systemd 会在排空中途 `SIGKILL`。
- **`systemctl reload-or-restart` 对本 unit 永远只 reload**:unit 有 `ExecReload=`,systemd 认为它可 reload,于是 `reload-or-restart` 走 reload 那一支 —— 配置与站点改了,**换上的新二进制不会生效**。要换二进制就明确 `systemctl restart` 或走交接。另外 **`systemctl kill` 停不住服务**:`kill` 不是 stop job,进程一退 systemd 就按重启策略拉回来 —— 实测 `systemctl kill --signal=SIGINT orbweb` 之后 32 ms 退完(`Deactivated successfully`,退出码 0),**0.70 s 后 systemd 就把它重新拉起**,连 `RestartSec=2s` 都没等到。要真停就接着 `systemctl stop`。
- 降权靠 `User=`/`Group=`(见「前台与 daemon」),不靠 `server.user`/`server.group`。
- `ProtectSystem=strict` 下只有 `ReadWritePaths=/etc/orbweb /var/lib/orbweb /var/log/orbweb /run` 可写:配置(热加载的 probe、Admin API 写回)、证书/ACME 状态、访问日志、pid 与 upgrade socket。
- **`PrivateTmp=true` 与默认 pid 文件的冲突**:默认 `pid_file: /tmp/orbweb.pid` 会落进服务的私有 `/tmp`,宿主机上的 `orbweb reload` 看不到它。要么用 `systemctl reload orbweb`(走 `$MAINPID`,推荐),要么把 `server.pid_file` 指到 `/run` 下对 `User=orbweb` 可写的路径。
- **`ProtectSystem=strict` 与配置目录**:热加载要往入口文件旁边写 probe(见热加载一节),所以 `ReadWritePaths` 必须包含 `/etc/orbweb`,漏了就是每一次 reload 都被拒。入口配置里通常有 admin 密码,建议目录 `0775 root:orbweb`、入口文件 `0640 root:orbweb` —— 组要写成服务账号,否则 `PUT /config` 与 probe 都写不进去。没写 `password` 时每次重启都换一个密码,那是缺省行为(见上面「密码与账号名从哪来,怎么换」),不是权限问题 —— orbweb 不在配置目录写凭据文件,`ReadWritePaths` 少给一格也改变不了它。`daemon: true` + `server.user` 那条路另有一坑:换账号发生在 pingora 的 `daemonize()` 里,发生在建服务之前,于是它建出来的东西(证书目录、日志、pid 文件)属主是 root、服务账号读不动 —— systemd 下保持 `daemon: false`,降权交给 unit 的 `User=`(见「前台与 daemon」)。
- **`ProtectHome=true` 会吃掉 `/home` 下的静态根**:静态 `root`/`alias` 指到 `/home/...` 时(把站点放在用户家目录是很常见的临时做法),`ProtectHome=true` 给服务看到的是空的 `/home`,那些站点**全部 404**。`check` 与启动现在会 warn `site … location #N: /home/… cannot be read (No such file or directory), every request here will 404; under systemd, ProtectHome=true shows the service an empty /home`(根是一个文件时换成 `is not a directory`),但仍然是 warn 不是 error —— 部署还没落文件是合法状态。用 `ProtectHome=read-only`(仓库 unit 已改)。
- 普通停机保留 `SIGTERM`;Linux 交接由 `--upgrade` 自动发 `SIGQUIT`。三种动词的分工、`systemctl restart` 那 15 秒的来历与「要不要把 restart 改成交接式」的方案见 [docs/16](16-restart-semantics.md)。手工启动的接棒进程不自动归原 unit 监管,旧主进程退出后 `Restart=on-failure` 不会接管它;恢复监管的二次交接见上节,不要把 `systemctl restart` 当成平滑交接。
- `PrivateTmp=true` 也会隔离默认的 `/tmp/orbweb.sock`:宿主机启动的接棒进程看不到服务的私有路径。交接时将 pid 文件和 socket 配到两代进程都能访问的专用目录,并确保服务账号可写;改变路径本身需先让旧进程以该路径启动。目录访问限制不能替代对端认证。

### socket activation:让 `systemctl restart` 不关端口

C2 之后 `systemctl restart` 全程只剩 0.23 s,但那一段里端口仍然是关的:老进程一退,到新进程绑上口之前,连接直接吃 `ConnectionRefused`(部署机实测 0.16–0.66 s 里 7 次)。这一段**不是等出来的,是空出来的**,再缩 grace 也缩不掉。

`deploy/orbweb.socket` 把它换成内核排队:**监听 socket 由 systemd 持有**,orbweb 只是拿 fd 去 accept。systemd 不退出,端口就一直开着,「老进程已退、新进程未 accept」那一段里连接排在 accept 队列里等新进程来收。装法(两个文件,unit + 服务侧 drop-in):

```sh
sudo cp deploy/orbweb.socket /etc/systemd/system/
sudo mkdir -p /etc/systemd/system/orbweb.service.d
sudo cp deploy/socket-activation.conf /etc/systemd/system/orbweb.service.d/
sudo systemctl daemon-reload
# 切过去要一次性真空窗:orbweb 先放开端口,systemd 才绑得上(同时绑会 EADDRINUSE)
sudo systemctl stop orbweb && sudo systemctl start orbweb.socket && sudo systemctl start orbweb
sudo systemctl enable orbweb.socket
```

管理口那一发同理:给 unit 加上 `ListenStream=127.0.0.1:18080` 之后,**必须先把 orbweb 停下来**再重启 socket unit —— 老进程正占着 18080,systemd 绑不上,unit 会直接失败。业务口不受影响(它们由 unit 持有,进程放手也不会关端口)。

装完之后 `ss -ltnp` 上每个口有两个持有者,这就是端口不再属于工作进程的证据:

```text
LISTEN 0 1024 0.0.0.0:80  users:(("orbweb",pid=…,fd=3),("systemd",pid=1,fd=68))
```

orbweb 自己会在启动日志里点名用了哪几个 fd:

```text
INFO orbweb] socket activation: listening on 2 socket(s) held by the supervisor: 0.0.0.0:80 (fd 3), 0.0.0.0:443 (fd 4)
INFO orbweb] socket activation: the admin api takes socket admin (127.0.0.1:18080), held by the supervisor
INFO orbweb] admin api reuses the listening socket held by the supervisor (fd 5)
```

对号规则(实现见 `src/socket_activation.rs`,三条都会在日志里说出来):

- **`ListenStream=` 要和 `listen[].addr` 逐字一样**。orbweb 按解析后的地址对号,但登记进 pingora 那张表的键必须是配置里的原样写法(那张表就是按 `listen[].addr` 字符串查的)。
- **点名地址族**。写 `ListenStream=80` 会连 `[::]:80` 一起绑,那个 fd 没有任何 `listen[]` 条目认领,orbweb 会关掉它(不关就一直占着端口,下次自己 bind 不上)并 warn `closing inherited socket …`。
- **配置里有、unit 里没有的口照旧能用**:orbweb 自己去 bind,并 warn 哪一条该补进 unit。
- **与 `--upgrade` 互斥**:`--upgrade` 是从「被它替换的那个进程」收 fd,supervisor 递 fd 是另一回事,同时来两边就会撞 EADDRINUSE,所以 orbweb 直接退出而不是猜。要手工交接就先 `systemctl stop orbweb.socket orbweb.service`。不过装了 socket unit 之后 `systemctl restart` 本身已经不空了 —— 手工两步交接(见上一节)本来就是为躲这个空窗才做的。
- **只有 Linux 能用**:复用别人递来的 fd 走的是 pingora 的 `from_raw_fd` + 再 `listen()` 那条路,和 `--upgrade` 同一个限制。非 Linux 上收到继承 fd 会拒绝启动并说明,不会起一个「连得上但永远不答话」的进程(本机 macOS 实测过那个样子)。
- **管理口也算一个监听口**:`server.admin.listen` 不在 `listen[]` 里,pingora 从不问它要 fd,所以它由 `socket_activation::claim` 单独认领,再交给 `AdminService` 直接服 —— 不是「orbweb 再 bind 一次」(端口被 unit 占着,那样永远 EADDRINUSE),也不是当没人认领的关掉。写这条 `ListenStream=` 要**逐字**与 `server.admin.listen` 一样(`unix:` 写法与 `localhost:18080` 都认领不到,那一发会按「没人认领」关掉并 warn)。不写也照常工作:orbweb 自己 bind,等前任把端口放开(`bind_waiting`),就是没有 socket activation 时的老样子。

两个要提前知道的口径变化:

- **服务停着的时候端口仍然是开的**(systemd 还持有 socket)。这时连接不会被拒,而是排进队列**一直挂着**直到客户端超时。要让端口真的关掉,`systemctl stop orbweb.socket orbweb.service` 一起停;排障时看到 `curl` 卡住而不是 `Connection refused`,先 `systemctl is-active orbweb`。
- **进程崩了也一样排队**:`kill -9` 主进程之后 systemd 2.16 s 才把它拉起,这 2.1 s 里每 20 ms 探测 443 是 **0 次 `ConnectionRefused`**(改前这 2 秒全是拒),代价是排队的连接最慢等了 0.56 s。所以装了 socket unit 之后「端口没人听」这件事在监控里不再出现,出现的是**延迟** —— 告警要按延迟与超时来设,别再盯 `Connection refused`。
- **连串 restart 会把 socket unit 自己打进 `failed`,那等于端口真关了。** 服务侧默认的启动频率上限是 5 次/10 s,20 次连串 `systemctl restart`(约 25 s)就会撞穿;socket unit 的激活作业随之失败(`Failed with result 'service-start-limit-hit'`),systemd 关掉它持有的监听 socket —— 同一时段密探测量到 **2170 次「端口没人接」**、48 次被硬切。仓库 unit 已把上限放宽成 `StartLimitIntervalSec=60` + `StartLimitBurst=30`(改后同一量法 0 次被拒、0 条 start-limit,journal 里干净)。注意两点:`Service=` 置空**关不掉**按流量激活(systemd 回落成同名服务),别指望用它绕开;排障时先 `systemctl is-failed orbweb.socket`,看到 failed 就是这条路。

- 端口不再由 orbweb 绑之后,unit 里的 `CapabilityBoundingSet=CAP_NET_BIND_SERVICE` / `AmbientCapabilities=` 理论上可以一并去掉(低端口由 systemd 绑)。仓库 unit 仍留着:一旦有人停掉 socket unit 让 orbweb 自己绑,少了这两个能力就是起不来,不是降级。

实测(x86 测试机,`tmp/socket_activation_check.py` 用父进程持有监听口演 systemd,**16 条全过**(2026-12-31,Linux 容器 release 复跑;新增的 6 条就是管理口那一发:认领到、服的是它、`/healthz` 回 200、没有重复 bind、也没被当多余的关掉);线上再量一次 `systemctl restart`,每 20 ms 探测):

| | 装 socket unit 前 | 装之后 |
| --- | --- | --- |
| `systemctl restart` 全程 | 0.23 s | 0.21–0.27 s |
| 443 探测(100 ms / 20 ms 一轮) | **7 次 `ConnectionRefused`** | 20 次里 19×200,0 次被拒、0 次被硬切 |
| 80 探测 | 同上一并失败 | 75 次里 74×301,0 次被拒 |
| 空窗里那条连接的代价 | 直接被拒 | 排队,最慢一次 0.54 s 后正常答 |

上表是 2026-12-31 那一天的量法。**2027-01-02 在部署机(`grace_period: 5s` + `shutdown_drain: 2s`)再量一次,窗口比这张表长得多,口径要按下面这条改**:四路探针无间隔连打(443 上两个站、80 上一发、管理页那一发),`systemctl restart` 前后各约 45 s —— **0 次 `ConnectionRefused`、0 次被硬切**,但时间线是 `Stopping 08.259 → Stopped 10.329`(**旧进程退场 2.07 s**)→ `Started 10.438` → 新进程 10.53 认领继承的 fd、10.92 起服务,**约 2.6 s 之内没人 accept**,连接全排在 accept 队列里等。探针里那 4 发 `000` 是量法自己的:curl 的 `-m` 设成 2 s,正好有一发卡在窗口里,是客户端超时,不是服务端错(每路各 1 发,其余全是期望码)。
两点结论:① **那 2.07 s 花在 grace 窗口里,而门是提前开的** —— journal 里 `grace period 5s starts` 之后约两秒是 `Grace period ends early: the drain gate reports nothing outstanding`,随后每个 runtime 都在几毫秒内退完(`BG admin` 0.9 ms、两个 HTTP 服务 8.4 ms / 1.6 ms),没有一个撞到 `shutdown_drain` 那 2 s 的上限。**「2.07 s 恰好等于 `shutdown_drain`,所以预算被当成固定睡眠用了」这个推断已作废**(2027-01-02 复查,见 [WORKLOG.md](../WORKLOG.md) 6.168):睡满预算的停机是另一副样子(下面那三行分得很清),而本地复现里能把 grace 拖到秒级的只有一样东西 —— 一个真在途的请求。② 这 2.07 s 是**旧进程**花掉的,与新装的那一版无关,所以它是既有配置的口径,不是某次升级带来的。所以监控侧真正要盯的是**延迟与超时**(排队最长可达 grace 的剩余 + 新进程 bootstrap),`Connection refused` 在装了 socket unit 之后不再出现。

### 停机为什么等了这么久:三行日志自证(2027-01-02)

上面那一次只能靠猜,是因为旧版本只留下「提前离开 grace」那一句:既不说等了多久,也不说等的是谁。现在这三行会自己说清:

| 日志 | 含义 |
| --- | --- |
| `排空门:等在这里 —— 2 个请求在途, 7 ms 前刚接过连接(还没成为请求)` | 第一次答「还欠着」时记一行,说出欠在哪。门每 100 ms 被问一次,但只在边界上说话 |
| `排空门放行:等了 320 ms` | 从第一次答「欠」到门开。从来没欠过(空闲停机)就没有这两行 |
| `Grace period ends early: … after 320.17ms` **对** `Grace period spent its 5s budget with the drain gate still busy: …` | 前者是门开了就走;后者是**睡满了 `grace_period` 而门还忙着**,在途的东西接着会被 runtime 预算切掉 —— 这一句才是「有人被切」的信号,值得告警 |

本地实测(`tmp/shutdown_check.sh`,18 项):空闲停机 0.03 s;挂一条 4 s 的有界请求 → 3.07 s,日志说「1 个请求在途」;挂着 SSE 不停 → 0.06 s(流式自己把格子还了,见 [16-restart-semantics.md](16-restart-semantics.md) §6);`grace_period: 2s` 配 6 s 的传输 → 2.07 s 并出现那句 budget warn;**每 20 ms 连打探针时门只多等 320 ms**(沉降窗口 250 ms)—— 流量不会把 grace 拖长,能拖长它的只有在途请求。

管理口那一发也装上了(2026-12-31,部署机)。装完之后 `systemctl show orbweb.socket -p Listen` 是三条;把 orbweb 停下来时 `127.0.0.1:18080` 由 systemd 单独持有(排队长度也跟着 unit 变成 1024,进程自己 bind 时是 128),起来之后同一 socket 有两个持有者,启动日志里是这两行:

```text
socket activation: the admin api takes socket orbweb.socket (127.0.0.1:18080), held by the supervisor
admin api reuses the listening socket held by the supervisor (fd 5)
```

重启期间每 20 ms 打一发 `/healthz`:**400 发全 200**,最慢一发 0.560 s(排队,不是被拒);同一时刻公网五条探针各 200 发也全中,其中 `pui`(从 443 反代回环管理口)在装之前是 169/170 —— 那一条 502 就是这一发要消的东西。**切换本身有一次真空窗**:老进程占着 18080 时 systemd 绑不上,所以必须 `systemctl stop orbweb` → `systemctl restart orbweb.socket` → `systemctl start orbweb`(80/443 不受影响,它们本来就由 unit 持有)。

**这张表的采样太粗,残留也被它写小了。** 每 20 ms 一条串行探测,一轮在 443 上只采到 4 次,所以「每口 1 次」其实只是「至少 1 次」。换成每 3 ms 一条、再加 8 条「连上 → 做完 TLS → 停 150 ms 才发第一个请求」的并行连接,同一个二进制每次 restart 有 **9 条**已接手的连接被切。

这一条现在**已经消掉**(2026-12-29,`ad1dd24` + `65686ff`,机制与实测见 [docs/16](16-restart-semantics.md) §9):部署机密探测 10 轮 restart **0 条被切**、访问日志 0 条 5xx;「SIGTERM 之后 30 ms 才发出的第一个请求」8 次全是 200。排障口径:**已经服务过一次、此刻正闲着的 keepalive 连接,在收到停机信号那一瞬就被关掉**(不这样空闲连接池会把 `grace_period` 占满)—— 客户端看到的是「连接关了而没收到任何答复」,幂等请求重试即可,`curl` 与浏览器都会自己重试。这条是量过的:Linux 容器里同二进制 `grace_period: 6s`、`shutdown_drain: 1s`,挂着一条已服务过一次的空闲 keepalive 停机 **0.02 s**(夹具 `tmp/shutdown_check.sh` 那一格)。有一处与文档措辞不符已查明并记在 `TODO.md`:`first_request` 这个判定在 orbweb 里恒为 `true`(没实现 `persist_connection_context`),所以广播那一刻**正在出请求**的连接一律走 250 ms 沉降,不再区分「第一条」还是「第 N 条」—— 方向是宽容的(实测 0.24 s、请求照旧 200),不影响上面那条退役语义。

## Docker

`deploy/Dockerfile` 用 Node 构建 UI、Rust 编译,最终以非 root 用户运行。默认的 `deploy/orbweb.yaml` 监听 `0.0.0.0:8080`,不启用管理 API:

```sh
docker build -f deploy/Dockerfile -t orbweb .
docker run --rm -p 8080:8080 orbweb
```

镜像健康检查请求业务 `/healthz`,同时检查 HTTP 状态与响应体;它只证明该业务路由存活,不代表后端 readiness。挂载自定义配置时,将 `ORBWEB_HEALTH_URL` 与 `ORBWEB_HEALTH_BODY` 设成实际的专用存活响应,或覆盖容器健康检查。生产配置及持久状态应分别挂载,不要直接暴露明文管理口。

UI feature 要求非空 `web/dist/index.html` 和 JS 资源;镜像构建负责生成它们,缺少资源时编译失败,API-only 构建则用 `--no-default-features`。容器部署通常以新容器替换旧容器;若在 Linux 容器间交接,还需确保 pid、信号和 socket 路径对两代进程可见,并遵守上述信任边界。

## pid 文件与 `orbweb reload` 怎么找进程

- 路径来自 `server.pid_file`,默认 `/tmp/orbweb.pid`(`config.rs::DEFAULT_PID_FILE`)。
- **daemon 模式由 pingora 在 daemonize 时写;前景模式由 orbweb 自己写**(`main.rs::write_pid_file`,会顺手建父目录)。原因:`orbweb reload` 两种模式都得找到进程,而 systemd 下进程一直在前景。写不进去只 `warn`(`cannot write …: …; \`orbweb reload\` will not find this process`),不影响启动。
- `orbweb reload` 的动作:读该文件 → `parse::<i32>()` → `kill(pid, SIGHUP)`。失败报文分别是 `<path>: <io 错误>`、`<path> does not hold a pid`、`cannot signal pid <n>: <io 错误>`。
- 它**不检查**这个 pid 是不是 orbweb;pid 被复用时会把 `SIGHUP` 发给别人。前景 + systemd 的环境用 `systemctl reload` 更稳。
- `server.upgrade_sock` 默认 `/tmp/orbweb.sock`,Linux 交接时供新旧进程传递监听 fd;两代必须看到同一路径。两端都要求对端与自己同账号(或 root),接收口 `0600`;父目录任何账号可写时 `check` 与启动都会警告 —— 那种目录里名字可能被别人抢走,交接会失败(不会泄露 fd)。

## 排障

| 现象 | 原因 | 怎么办 |
| --- | --- | --- |
| 502 | 上游连接失败/被拒,或全部后端都被摘除;后端池为空也是 502 | 看访问日志的 `backend=` 与 `err=`;error log 里找 `backend <addr> marked down for 10s after 3 connect failures`(被动健康,默认 `fall: 3`、`fail_timeout: 10s`)。确认后端存活、`health_check.path` 真能返回 2xx/3xx。 |
| 504 | 上游 connect/TLS 握手/读/写超时(默认 `connect_timeout: 3s`、`read_timeout: 30s`、`write_timeout: 30s`) | 日志里 `err=` 会写明 `Upstream ReadTimedout` 之类,`ut=` 给出上游耗时。慢接口调大该 upstream 的 `read_timeout`,不要动全局。 |
| 408 | 下游(客户端)读超时 | 客户端发得慢;与后端无关。 |
| 请求中途断流但状态是 200 | 头已经写出去了,日志取的是 `response_written()` 的状态,不是错误码 | 这是有意的:客户端确实收到了 200。要看断流去 error log。 |
| WebSocket 连上一会儿就断,状态码没异常 | 隧道也受 `upstreams.*.read_timeout`(默认 30s)管:后端方向的空闲就是一次不来的读,空闲超过它隧道就被拆。访问日志留一行 `status=101`,`total_ms` 停在那个值上下 | 把该 upstream 的 `read_timeout` 调到大于客户端的 ping 间隔(浏览器库常见 30–60s),或让应用按时发 ping。见 [04-features.md](04-features.md) 的隧道一节。 |
| 浏览器 `wss://` 连不上,后端像收到了普通请求 | 这条连接在 ALPN 上选了 h2,而 h2 里 `Connection`/`Upgrade` 不允许出现,于是没有握手(后端回什么就是什么,通常 200/426) | orbweb 的 ALPN 是 `h2, http/1.1`,浏览器为 WebSocket 连接本来就给 `http/1.1`,所以正常不会遇到;遇到了先确认客户端的 ALPN。h2 上跑 WebSocket 要 RFC 8441,未实现。 |
| 429(带 `Retry-After`) | 命中 `limits.rate` 令牌桶;`limits.concurrent` 超限回同一个 `limits.status`(默认 429) | 确认限速的 `key`(`ClientIp` 还是 `ServerName`)与前面的代理层是否让所有请求共用一个源 IP —— 是就给那个 listener 配 `real_ip_from`,否则所有人共用一个桶,见 [04-features.md](04-features.md) 的「客户端地址」。需要不同状态码就设 `limits.status`。 |
| 某条 location 一条请求都接不到 | 同一条 `path` 被更靠前的前缀类 location 占了(长度相等算靠前的赢);或某条 `prefix_stop` 正是这条 `regex` 唯一能命中的那些路径的最长前缀 | `check` 与启动日志会 warn `site … location #N: …`,按它点名的序号改:要么把两条的 `path` 分开,要么别让那条 `prefix_stop` 盖住整段 pattern |
| 413 | 请求体声明长度超过 `max_body_size`(站点级,location 级可覆盖,`0` 解除) | 只对有 `Content-Length` 的请求生效:chunked 请求是流式转发的,不量体截断。上传接口给对应 location 设 `max_body_size: 0` 或更大值。 |
| `X-Cache: BYPASS` | 该 location 开了 `cache`,但这个请求不进缓存:带 `Authorization`;或请求本身不可缓存(例如非 GET/HEAD),POST 同理;或请求自己带了 `Cache-Control: no-cache` / `max-age=0`(浏览器刷新就是这种) | 正常行为 —— 带 `Authorization` 的请求一律不查也不写,免得把 A 用户的响应给 B;带 `no-cache` 的请求按 RFC 9111 必须回源确认。要缓存就换掉鉴权方式或把它放到不开 `cache` 的 location。 |
| `X-Cache` 头根本没有 | 该 location 没开 `cache`,或是 `return`/静态响应 | 只有开了 `cache` 的 location 才发这个头。 |
| 进程起来了,但跑的不是我刚改的那份配置(页面顶部有黄条,启动 console 里有「改用上一次能正常启动的配置」) | 入口文件坏到来不及启动(读不出、解析错、或校验不过),进程改用 `<入口文件>.last-good/` 里那一份顶着 | 站点没停机,但**盘上那份才是该修的**:照 console / error log 点名的错误修 `<入口文件>`,再 `orbweb reload`(或页面上的「应用磁盘上的改动」);`GET /status` 的 `fallback` 回到 `null` 就回到正常。没有这份缓存(从没成功启动过,或目录被删了)就没有这个现象 —— 那时是直接启动失败,原因里会写「没有可用的上一次配置」。见 [07-admin-api.md](07-admin-api.md) 的「上一次能用的配置」 |
| `X-Cache: MISS` 一直不 HIT | 上游说了不可缓存(`no-store`/`private`/`max-age=0`,或带了 location 没用 `cache.vary` 声明过的 `Vary`),或 `Expires` 已过期/无法解析(RFC 9111 要求按「已过期」处理),或响应超过 `server.cache.max_object_size`,或预算 `server.cache.max_bytes` 已被 LRU 挤满 | 按 [TODO.md](../TODO.md) 的缓存断言逐项排:先看上游 `Cache-Control`/`Expires`,再看大小,再看 reload 日志里 `cache: N of M bytes held`。 |
| `X-Cache: STALE` | 条目已过期但还在窗口里,于是直接回旧 body:上游慢(`stale-while-revalidate`,同时有一个请求在后台重新拉),或上游报错(`stale-if-error`,这一次没有后台刷新,客户端拿到的就是旧的) | 不是错误,是故意的降级。两个窗口的数值都是上游的 `Cache-Control` 优先、location 的 `stale_while_revalidate`/`stale_if_error` 兜底;`must-revalidate`/`proxy-revalidate`/`s-maxage` 会把它们关掉。上游挂了却拿到 502,就是这条 URL 不在 `stale-if-error` 窗口里(或进程刚重启过,而 `server.cache.dir` 没配 —— 纯内存的存储重启即空)。要立刻见到新内容就 `POST /cache/purge`(见上面 [Admin API](#admin-api))。 |
| reload 后配置没变 | 结构指纹不匹配,整次被拒 | 看 error log 的 `reload failed, keeping the running configuration: …`,按点名的项正常重启或在 Linux 使用 `--upgrade`,见升级章节的风险与兼容边界。 |
| 证书快到期了却没续上,`GET /certs` 的 `pending.error` 是 `… the CA did not answer within 1m` | CA 连上了却不回话:DNS 切过去被黑洞的地址、吞掉 socket 的出口代理、被压垮的私有 CA。每一次 CA 请求都有期限(单发 60s,两个轮询调用 240s) | 超时算一次失败,进退避(60s 起、封顶 6h),旧证继续服务,`pending.retry_in_secs` 说下一轮什么时候试。要查的是出口网络与 `ca` / `ca_root`,不是配置写法,见 [08-tls-acme.md](08-tls-acme.md) |
| 启动就报 `listen <id>: bind <addr>: Address already in use` 然后退非零 | 端口被别的进程占着。orbweb 在绑口之前自己逐个试绑,所以不等 pingora 那 30×1s 的重试就报错;`--test`、`--upgrade` 谈不成交接、普通启动三条路都是这一句。`check` 不绑端口,查不出这个 | 停掉占端口的那个进程,或把这一份的 `listen[].addr` 挪开。`--upgrade` 那一支还要确认接棒的二进制与运行中那个**同名**,否则 fd 交接不成(见交接一节)。极窄的竞态(两个实例同一瞬间启动)探针挡不住:输的一方留一行 `Failed to build listeners, exiting:` 后退 1,不会留下占着 pid 文件的僵尸 |
| `check` 通过但起不来 | 端口占用、证书文件权限、`pid_file` 目录不可写 | 用 `--test`;`ProtectSystem=strict` 下确认路径在 `ReadWritePaths` 里。 |
| reload 被拒 `cannot write a validation probe next to <入口文件>: Read-only file system` 或 `Permission denied` | 配置目录对服务用户不可写:`ProtectSystem=strict` 把 `/etc` 挂成只读,或者目录属主是 root 而进程跑在 `User=orbweb` 下 | 把配置目录加进 `ReadWritePaths` 并让它对服务账号可写(见 systemd 一节)。`check`、启动日志与 `orbweb reload` 的退出码现在都会说出这件事,但测的是**跑这条命令的那个用户**:root 手跑通过,不代表 `User=orbweb` 的服务写得进去 |
| 静态站点全 404,`root` 指向 `/home/...` | unit 的 `ProtectHome=true` 给服务看到的是空的 `/home` | 改 `ProtectHome=read-only`;`check` 会先 warn(见 systemd 一节),确认方式是 `systemctl edit` 加一行 `ProtectHome=false` 再请求一次 |
| 带 `.`/`..` 段的路径 404,而 nginx 回 200 | orbweb 不规范化点段,逐段拼接时直接拒绝 | 让客户端或前面那层代理先规范化;复现方式 `curl --path-as-is`,见 [04-features.md](04-features.md) 的静态文件 |
| journald 里成串 `Fail to proxy: Downstream ConnectionClosed … while reading request headers`、`H2 handshake error`、`Downstream handshake error … TLSHandshake` | 公网扫描器、CDN 回源连接与半开连接:客户端在请求头读完之前就断开,或对着 443 讲非 TLS 的话,或握手做一半就丢连接。pingora 把这些报成 ERROR。`unexpected eof while reading` 那一类实测九成来自 CDN 的回源网段,不是扫描器(见上面「`unexpected eof while reading` 是 CDN 在讲话」)| 客户端侧行为,与业务无关。**默认就已经清静**(见上面「客户端造成的失败不打 ERROR」:客户端撤流默认 `debug` 不打,握手失败停在 `warn` 并按源限流),要再压一层才用 target 阈值:`RUST_LOG='info,pingora_core::services::listening=error'`;`H2 handshake error` 在 `pingora_core::apps`、`Downstream handshake error` 在 `pingora_core::services::listening`,写法同理。运行中也能关:`PUT /log/level {"level":"off","target":"pingora_proxy"}`(不写回配置,重启失效)。别调全局级别,那会连真错误一起丢。**客户端侧那一路已经不用关了**:代理最终错误里来源是下游的(浏览器提前撤流、响应写进已断的连接、请求头没来)由 orbweb 降成 `debug`,行首改成 `Fail to proxy (client side)`;上游与内部错误照旧 `ERROR`。管理页日志页每次切标签页留下的那条 `Client closed H2` 属于前者。请求头都没读完的那种(`while reading request headers`)出自 pingora 读请求那一段,不经过这个钩子,现在也在调用点降成 `WARN`(整类都是客户端侧)。握手失败那一整类还按来源限流:每个地址每分钟只写第一条,其余计数附在下一条上 |
| 管理页要输好几次密码才进得去 | 正好赶上换进程:会话在进程内存里,新进程一启就全作废;管理口又不参与 fd 交接,旧进程排空到一半才放手(实测 3–6 秒),这几秒里登录请求本身就失败 | 等几秒再登一次就稳。两步交接(手工接棒 + `systemctl start`)多造一代,于是要登两次 —— 见「换进程之后为什么要重新登录」 |
| 每次换进程之后,访客的第一次连接要重试一次(管理页表现为「点两三次登录」),访问日志里却什么都没有 | 客户端拿着上一个进程发的 TLS 会话票来续,新进程解不开,openssl 直接掐断连接(`tls_parse_ctos_psk:bad extension`,相位是「证书回调之前」) | 监听口已不发票(`set_num_tickets(0)`),老客户端手上残留的票各撞一次就没了 —— 见「换进程之后客户端要重试一次:监听口不发会话票」 |
| 上游抢在读完请求体之前先答复(常见是直接 401/415 拒掉),这类请求每来一条运行日志多一条 `WARN pingora_proxy::proxy_h1] Upstream body is already finished. Nothing to write` | 开 `pingora_proxy=debug` 看得见顺序:`Read 10 bytes body from downstream` → `Read 0 bytes`(流的收尾)→ `Write 10 bytes body to upstream` → 这句 warn。h1 上游会话按 `Content-Length` 写完那 10 字节就认为体结束了,后到的收尾块没地方去,`write_body()` 回 `None`,pingora 把它报成 warn。部署机受控对照:空闲 20 秒 0 条、一发带体 POST +1、三发 +3、GET 与 WS 升级 0 条,h2 与 h1 下来都一样,而这些请求全部由上游正常答复 | 已降成 `debug`(`vendor/pingora-proxy/src/proxy_h1.rs`,与「写进去 N 字节」那条 debug 同一档)。要再看回来:`RUST_LOG='info,pingora_proxy=debug'` 或 `PUT /log/level {"level":"debug","target":"pingora_proxy"}` —— 但它只进运行日志,管理页日志那一栏的环形缓冲不收 pingora 的 debug(`src/logger.rs::ring_worthy`)。真写失败的 `Err` 分支照旧上报,这一档不是静音键 |
| `cargo` 打印 `failed to auto-clean cache data … Permission denied` | 全局 registry 里有 root 属主的旧目录挡住 cargo 的缓存 GC | 与 orbweb 运行无关,只是构建期告警。彻底消掉:`sudo chown -R "$(whoami)" ~/.cargo/registry/src`。 |
| 启动就一条 `server.error_log only takes effect …` | 前景模式跑,配了 `error_log` | 预期告警。systemd 下让 journald/stderr 收日志,或改 `daemon: true`。 |
| 启动就一条 `server.user/server.group only take effect …` | 前景模式配了降权 | 预期告警。改用 unit 的 `User=`/`Group=`。 |
| 每次重启密码都不一样、`/ui/` 每次都重新要密码 | 没写 `server.admin.password` —— 生成的那一个本来就只活到这个进程 | 在配置里把 `password` 写死;不想写死就每次从 `journalctl -u orbweb -b | grep 管理员` 读当次那个 |
| `curl` 打管理口全 `401`,而页面能登录 | 密码换了(没写 `password`,重启就是另一个),脚本里还是旧密码 | `journalctl -u orbweb -b | grep 管理员` 看现在这个;要脚本稳定就把 `server.admin.password` 写进配置 |
| 改完配置 `orbweb reload` 退出 0 但没生效 | 退出 0 只代表信号送达 | 看 error log 是否 `reload failed`;或看有没有 `listener <id>: configuration <版本> applied, N site(s)`(`reload.rs:1859`,每个 listener 一条)。 |

## 调优

默认值都来自 `src/config.rs` 的 `Default` 实现(不是文档编的),`conf/orbweb.yaml` 里写的就是同一批数值。

| 字段 | 默认 | 影响什么 | 生效方式 |
| --- | --- | --- | --- |
| `server.threads` | `4`(`DEFAULT_THREADS`) | **所有 listener 加起来**的工作线程数:写了 `listen[].threads` 的口先扣掉自己的份额,剩下的按口数摊(`Config::worker_shares`,余数给前几个,每人最少 1),后台服务另各占 1 个。各口的活不一样时在这儿点名 —— `:80` 只做 `redirect_https` 给 1,`:443` 拿剩下全部,比让两个口平分预算多出一倍的忙时。写 `0` 不报错,运行期按 `max(1)` 当 1 用。要按**这个进程能跑到的 CPU 数**给:容器里那是 CPU 配额,不是宿主机核数 —— 超配额不会更快,只会让 worker 在调度周期内把配额烧光然后干等(CFS 限流),等的那段落在延迟尾巴上。这一形状在**自己的**容器里量过(`--cpus 2`、同一二进制、只改 `threads`:静态带日志 keepalive 2 线程 68 124 RPS / P99 58.7ms,8 线程 53 306(−21.8%)/ P99 76.9ms,新建连接 −32%,容器 `nr_throttled` 由 0 涨到 +164 次;同轮 nginx 2 worker 两遍都是 18 万上下,所以掉的那 22% 是自己的线程数不是机器在漂,见 [WORKLOG.md](../WORKLOG.md) 6.56),`check` 会 warn。反代新建连接的量也按它加:2 线程 40.9k RPS、4 线程 46.0k、8 线程 42.0k(同机 nginx 2 worker 48.5k,但加到 4 worker 反而掉到 37.6k),所以别照抄 nginx 的 `worker_processes`;每个线程约 1–2 MiB 常驻,见 [11-roadmap.md](11-roadmap.md) 的基准 | 正常重启 |
| `server.upstream_keepalive_pool_size` | `128` | 上游保活连接池容量,决定同一后端能复用多少条空闲连接。pingora 0.9 起是**所有线程共用的一个全局 LRU**,容量按 `这个值 × server.threads` 算,所以它和线程数是一根绳上的两个刻度。偏小 → 高并发下不断新建 TCP/TLS,`connect_timeout` 更容易触发 504;偏大 → 多吃 fd 与后端连接额度,要和 unit 的 `LimitNOFILE` 一起看。 | 正常重启 |
| `server.max_retries` | `3` | **总尝试次数(含第一次)**,pingora 的循环是 `while retries < max_retries`;`0` 被 `check` 拒(会导致空回复)。upstream 的 `retries` 超过它时会被全局上限压住并告警。 | 正常重启 |
| `server.watch_config` | 未设 = 关 | 配置文件轮询周期。开了就不用记得发 `SIGHUP`,代价是每秒/每几秒 `stat` 一遍配置文件、外加每个 `include:` 目录一次 `read_dir` 的开销(可忽略)与「两个写入者」的风险。Linux 上目录事件会提前触发同一次检查,周期只兜底;其它平台的延迟等于周期本身。 | 正常重启 |
| `server.grace_period` | `15s` | 优雅停机留给**有界在途请求**的窗口,现在是上限不是固定时长:进程边等边问在途计数,归零就走。实测(grace 配 `6s`)空闲停机 0.06s、一个还剩 3s 的慢上游请求收全后 3.10s 退出、超过 grace 的在途请求到点被切。`101` 隧道与 `text/event-stream` **不计入**计数(它们不会自己结束),停机时随 runtime 收尾一起断,不参与等待。`TimeoutStopSec` 要大于 `grace_period + shutdown_drain`。 | 正常重启 |
| `server.shutdown_drain` | `2s` | 停机时**系统侧收尾**的预算:退出排空(访问日志队列落盘、审计)的最长时间,pingora 拆每个 runtime 的等待也用它(pingora 原默认 5s,现在跟着这个键)。与在途请求无关,所以 grace 缩到 1s 也不会把日志排空一起缩掉。实测空闲停机整段 0.06s,即这段几乎不花钱。`0` 合法但可能丢缓冲里未落盘的访问行 | 正常重启 |
| `server.cache.max_bytes` | `256m` | 响应缓存的总字节预算,满了按 LRU 淘汰。`0` 全局关掉响应缓存。条目数 ≈ 预算 / 平均对象大小,预算打满时淘汰扫描才成为热点。 | 正常重启 |
| `server.cache.max_object_size` | `4m` | 超过它的响应照常流式转发,只是不存储。调大它前先确认对象分布,否则只是把预算喂给少数大对象。 | 正常重启 |
| `limits.rate` / `limits.burst` | `rate` 无(不限);`burst` 默认取 `rate` | 每 key 的令牌桶。`burst` 决定能容忍多大的突发,`rate` 是稳态上限。 | 热加载 |
| `limits.concurrent` | 无(不限) | 每 key 同时在途的请求数,槽位随请求 drop 归还(客户端提前断开也归还)。 | 热加载 |
| `limits.status` / `limits.retry_after` | `429` / 未设时按 refill 估计,最小 1s | 超限的状态码与 `Retry-After`。并发超限用配置值。 | 热加载 |
| `max_body_size` | 未设 = 不限 | 请求体上限,站点级 + location 级,`0` 解除站点上限;声明的长度超了先拒,chunked 在流式转发时逐块量。 | 热加载 |

判断该调哪个的粗略依据:

- 上游连接建立慢、504 集中在突发时刻 → 先 `upstream_keepalive_pool_size`,再看 `connect_timeout`。
- 内存随运行时间涨 → 看 reload 日志里的 `cache: N of M bytes held`;涨到 `max_bytes` 就该停,继续涨说明漏在别处。
- 429 误伤 → 是 `key` 选错(共享出口 IP)而不是 `rate` 太小:先给 listener 配 `real_ip_from` 让转发的地址参与判定,再谈 `rate`。
- fd 不够 → `LimitNOFILE` 与 `upstream_keepalive_pool_size` 成对调整。
