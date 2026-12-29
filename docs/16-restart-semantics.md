# 重启语义:`check` / `run --test` / `reload` / `restart` / `--upgrade`

> 状态:§1–§3 是现状与实测;**§4 里的 C1/C2/A 已落地并部署**(C2 = grace 条件等 + `server.shutdown_drain`,A = socket activation),D 只写文档不改 unit,E 跨进程会话另议 —— §6/§8/§9 就是这些改动的实现与实测记录。
> 起因:实测 `systemctl restart` 要 **15.24 秒**,443 从 19:19:59.5 断到 19:20:15.3(15.7 秒),管理会话全清 —— 既没有不停机,又慢。

## 1. 五个动词现在各做什么

| 动词 | 怎么触发 | 进程 | 监听口 | 在途请求 | 管理会话 | 实测 |
| --- | --- | --- | --- | --- | --- | --- |
| `orbweb check -c F` | 手工 / `ExecStartPre` | 不起 | 不 bind | — | — | 列全所有错误,退出码 1;不加载私钥 |
| `orbweb run -c F --test` | 手工 | 起了但不服务 | **真 bind 每个监听口**、解析 TLS 材料后退出 | — | — | 端口被占 → `listen web: bind 127.0.0.1:18098: Address already in use`,退出码 1 |
| `orbweb reload` / `SIGHUP` / `POST /reload` | 手工 / `ExecReload` | 不换 | 不动 | 不断 | **保留** | 进程内换站点/路由/上游列表;改不了 listener、TLS、线程数、池结构 |
| `systemctl restart`(SIGTERM → `GracefulTerminate`) | systemd | 换 | 旧口关 → 新口开 | **停接受,再等满 `grace_period`** | 全清 | **15.24 s**(见 §2) |
| `orbweb run -c F --upgrade`(SIGQUIT → `GracefulUpgrade`) | 手工两步 / drop-in | 新旧并存再退旧 | **fd 交接,不关** | 旧进程继续跑完自己手上的 | 全清(会话在进程内存) | 访客侧 0 停机;实测整轮约 48 s,其中空等 26 s + 22 s |

`check` 与 `run --test` 合起来就是 `nginx -t`:前者是语法与引用完整性(一次列全错误),后者是 `-t` 里「打开监听套接字 + 加载证书私钥」那一半。systemd 单元里已经挂 `ExecStartPre=orbweb check -c …`,坏配置起不来。

## 2. 那 15 秒是什么

不是「等在途请求跑完」,是**固定睡满 `server.grace_period`**(默认 15 s,`src/config.rs:136` → `src/main.rs:425` 传给 pingora 的 `grace_period_seconds`)。pingora 的 `GracefulTerminate` 分支就是 `thread::sleep(exit_timeout)`(`vendor/pingora-core/src/server/mod.rs:810-822`),**没有「请求跑完就提前走」的机制**。部署机 journald 里那次 restart 的相位一字排开:

```
Broadcasting graceful shutdown
Graceful shutdown started!
Graceful shutdown: grace period 15s starts
Graceful shutdown: grace period ends
```

顺序说明:信号先到 → 广播 shutdown(停止 accept,服务开始收尾)→ `main_loop` 返回 → **睡 15 秒** → 拆 runtime。所以这 15 秒里端口已经关了,新进程要等旧进程退出才起(systemd 的 restart 就是 stop 再 start)—— **等待全部变成停机**。

**这 15 秒不是等连接等出来的。** 部署机 journald 的精确时间戳:`grace period 15s starts` 在 `19:19:59.844761`,`grace period ends` 在 `19:20:14.846111`,差 **15.001350 秒** —— 与配置的 `grace_period: 15s` 对齐到毫秒。代码里那段是 `thread::sleep`,**不数任何连接**。两条推论:

- 一条连接都没有,restart 也是 15 秒;
- 挂着一万条长连接,restart 还是 15 秒 —— 长连接是被硬切的,不是把停机拖长的。

所以「不等长连接」在当前代码里**没有对应的优化对象**:要优化的不是「等什么」,是「固定睡」这个形状本身。

睡本来要护的是两件事:① 有界的在途请求跑完;② `src/onexit.rs` 的退出排空把日志字节交给内核(`kill -9` 什么都不跑,靠字节阈值 flush 兜底)。毛病在于它把这两件**有界**的事和**无界**的长连接混在一起、又不看情况:该等的(空闲时的日志排空,实测约 57 ms)等满了 15 秒,不该等的(SSE 日志页、WebSocket 房间)也没等到好结果 —— 它们在睡结束时照样被硬切。

`--upgrade` 走的是另一支:先把监听 fd 发给新进程,`CLOSE_TIMEOUT`(5 s,`server/mod.rs:68`)之后才广播 shutdown —— 等待发生在**新进程已经在服务之后**,所以它既不丢请求也不停端口。

## 3. 该等什么:把「停机要等的东西」拆成三类

判据只有一条:**等的那部分必须有界、而且丢了补不回来;不等的那部分必须无界、而且客户端能自愈。** 按这条拆,停机要等的是三类东西,而不是一个 `grace_period`:

| 类别 | 例子 | 该不该等 | 为什么 |
| --- | --- | --- | --- |
| **系统侧收尾** | 日志队列字节交给内核(`src/onexit.rs`)、审计落盘、ACME 状态、缓存盘元数据 | **等,而且排在最后** | 有界;丢了就没了(访问记录、审计链) |
| **有界在途请求** | 一次 POST、一次回源、一个静态文件传输 | **等,上限 `grace_period`** | 有界;半途而废对客户端是损坏的响应 |
| **长连接** | `101` WebSocket、`text/event-stream`、空闲 keepalive | **不等,主动收尾** | 无界,等就是等满;客户端重连即可恢复 |

nginx 就是这个形状:老 worker 停止接受新连接、把手上的请求做完,空闲 keepalive **默认直接关**(`shutdown_close_idle_connections` 默认 on),而 WebSocket/SSE 这类不会自己结束的由 `worker_shutdown_timeout` 兜一个上限。

**「等系统内容」的实际成本很小。** 本地实测(debug 构建、20 条访问行、`grace_period: 1s`):`SIGTERM → 进程退出 = 1.057 s`,**睡之外的全部开销约 57 ms**,20/20 条访问行落盘不丢。15.24 s 里约 14.9 s 是白睡 —— 系统侧收尾根本不值得 15 秒。

**「等有界在途」确实在保护东西。** 本地实测:限速到约 4 秒的 2 MB 下载,`grace_period: 5s` 时客户端**收全**(`curl` 退出码 0、2097152 B、用时 4.09 s),进程 5.05 s 退出 —— 保护它的正是这段等待。(把 grace 压到 1 s 的那次报「也收全」但时间线对不上,标**未定**;要断「到期就切」得换慢上游重测。)

## 4. 方案

**C1 配置就够(不改代码):调小 `server.grace_period`。** 睡就是全部成本。代价:有界在途的窗口一起缩(>3 s 的下载/回源就被切),系统侧收尾的预算(`src/main.rs:839` 用的是同一个值)也一起缩 —— 这正是「两类东西共用一个键」的毛病。
**生效方式**:`grace_period` 在 reload 的结构指纹里(`src/reload.rs:155`),`orbweb reload` 改不动它,要一次 `--upgrade` 交接。

**C2 正式方案:三类东西各自一个预算,固定睡改成条件等。**

1. **在途计数(gauge)**:orbweb 今天没有 —— `src/metrics.rs:552` 那个 `kind="concurrent"` 只是 `limits.concurrent` 的**拒绝计数**,不是活的并发。加一个原子 gauge:请求进 `request_filter` 加一,落访问行时减一。
2. **长连接摘出计数**:`101` 与 `text/event-stream` 的判据已经在访问行那条路上(`src/proxy.rs:1377-1400`),gauge 复用同一判据 —— 升级/流式响应一写出就从计数里摘掉;空闲 keepalive 本来就不在计数里,停机时主动关掉(与 nginx 默认一致)。
3. **vendored pingora 的 `thread::sleep` 换成轮询**:gauge 归零就走,否则最多睡到 `grace_period`,并能被 shutdown watch 提前唤醒。
4. **系统侧收尾单独一个预算**:新增 `server.shutdown_drain`(默认 2 s),`onexit::ExitService` 用它而不是 `grace_period`;顺手把 `graceful_shutdown_timeout_seconds` 显式设进 `ServerConf`(pingora 默认 5 s,orbweb 从没设过 → `vendor/pingora-core/src/server/mod.rs:826-833`)—— 这就是 `TODO.md`「交接审查查出的三处 ③」那条不匹配,**不一起改地板还是 5 秒**。

| | 今天 | C1(`grace_period: 3s`) | C2 | C2 + A |
| --- | --- | --- | --- | --- |
| `systemctl stop` 的等待 | 睡满 15.24 s | 睡满 3 s | 空闲 **40 ms**(部署机 journald 精确时间戳);有在途则等它跑完,上限 `grace_period` | 同左 |
| `systemctl restart` 全程 | 15.24 s | ≈3.7 s | **0.23 s**(部署机实测:stop 40 ms + 起进程 ≈0.7 s 的空窗,探测到 7 次 `ConnectionRefused`) | **0.21–0.27 s,0 次被拒**(端口不断,§8 实测) |
| 系统侧收尾 | 与 grace 共用 15 s | 共用 3 s | 独立 `shutdown_drain`,默认 2 s | 同左 |
| 长连接 | 被硬切,还把停机拖满 | 同左 | **不计入等待**,主动关 | 同左 |
| 手工两步 drop-in | 需要 | 需要 | 需要 | 不再需要 |

**A 让 restart 不再关端口。** 这一节原来的写法是:给 `run` 加一条判定 —— 「pid 文件里有活着的老进程且 `upgrade_sock` 可用就走交接,否则正常启动」。**这条对 `systemctl restart` 不成立**:systemd 的 restart 是串行的 stop→start,老进程没退干净之前新进程根本不会被启动,所以自动判定只对**手工起的接棒进程**有用,而那件事手工两步 drop-in 今天就能做。C2 之后 restart 全程只剩 0.23 s,剩下的成本是**端口空着的那 0.7 s**,再动等待也动不了它。真正消掉它的形状是 **socket activation**:监听 socket 交给 supervisor 持有,新进程拿继承来的 fd 直接 accept,端口全程不关。落地与实测见 §8。

**D 紧急旁路(不当默认)。** pingora 已把 `SIGINT` 映射成 `FastShutdown`:不睡 grace、runtime 收尾 0 秒、**也不发 shutdown 广播** → `src/onexit.rs` 的日志排空根本不跑。所以「立即停」在 supervisor 侧就是 `systemctl kill --signal=SIGINT orbweb`,服务侧可给 `orbweb stop --now`,文档要写清丢什么(缓冲的访问行、在途请求)。systemd 侧**没有 `StopSignal=`**,想改默认只能动 `KillSignal=` / `RestartKillSignal=`(v244+),那是语义倒挂,不推荐。

**实测(部署机,`Restart=on-failure` + `RestartSec=2s`):`systemctl kill` 停不住服务。** journald `short-precise`:`48.061260` 发 SIGINT → `48.063785` orbweb 记 `SIGINT received, exiting` → `48.093011` systemd `Deactivated successfully.`(退出码 0)→ `48.761511` systemd 又 `Starting orbweb.service`。两件事要记:① **32 ms 就退完了**(对照 SIGTERM 的 40 ms 排空,快是快,代价是没排空);② `kill` 不是 stop job,进程一退 systemd 就按重启策略把它拉回来,而且这一跳只隔 **0.70 s**(比 `RestartSec=2s` 还短)。所以「立即停」之后要么紧接 `systemctl stop`,要么它自己带着新进程回到端口上 —— 写进 `docs/05` 的排障口径,别把 `kill` 当停机用。

**E 管理会话。** 任何新进程都要重登(会话在进程内存,`docs/05` 已记)。跨进程会话是独立议题,进 `TODO.md`。

## 5. 实现前要先定的

1. **gauge 的口径**(C2 已定):**按请求计,不按连接计** —— 一格一个请求,所以 h2 一条连接上并发的多个流各占一格,空闲 keepalive 连接一格都不占。空闲连接要不要主动关:不用 orbweb 动手,pingora 在停机广播时已经 `set_keepalive(None)`(`vendor/pingora-proxy/src/lib.rs:1642`「stop downstream from reusing if this service is shutting down soon」),当前请求答完连接就关。
2. **地板多高**(C2 已定):`server.shutdown_drain`(默认 2s)**同时**喂 `onexit::ExitService` 与 `ServerConf.graceful_shutdown_timeout_seconds`,两个定时器从此是同一个数,§5 开头说的「条件等赢了定时器输了」不再成立。
3. 自动交接与 `Restart=on-failure` 的交互:崩溃重启时 pid 文件里是**死进程**,必须走正常启动 —— 今天 `--upgrade` 遇到「没有可交接对象」是**拒绝启动**并提示(`src/main.rs:457`),auto 语义要反过来:降级为正常启动并 warn 一条。
4. 交接窗口里短暂双进程:systemd 只看它起的进程,但 `ss -ltnp` 会短暂出现两个进程持有同一组口(交接期 `admin ... still held` 那 14 条日志就是这件事),要确认监控与告警不会误判。
5. 管理口不参与 fd 交接,旧进程排空到一半才放手(实测 3–6 s;等待上限已改成 `grace_period + shutdown_drain + 5 s`,它是上限不是固定等待,旧进程一松手就绑上)。空窗本身要等 A 或把管理口接进 fd 交接才能消掉。
6. `systemctl kill --signal=SIGINT` 之后 `Restart=` 会不会把服务拉起来 —— **已实测(§4-D):会**,退出码是 0(`Deactivated successfully`)也照样拉,而且隔 0.70 s 就拉,不等 `RestartSec=2s`。
7. ~~`reload-or-restart` 对本单元永远只 reload~~ —— 已写进 `docs/05` 的 systemd 一节。

## 6. C2 的实现与实测(2026-12-29)

§3 的三类现在各有来源,不再共用一个 `grace_period`:

| 类别 | 落在哪 |
| --- | --- |
| 有界在途 | `Ctx::drain` 每请求占一格(`new_ctx` 里 `DrainSlot::enter()`),请求状态 drop 时归还;总数由 `onexit::busy()` 回答 |
| 长连接 | `response_filter` 里 `101` 与 `text/event-stream` 在**响应头写出的那一刻** `release()` —— 不能等访问行,SSE 的访问行要等流关闭才写,那样等于等整条流 |
| 条件等 | vendored `pingora-core/src/server/mod.rs`:grace 从 `thread::sleep` 换成 100 ms 轮询 `set_drain_gate`,上限仍是 `grace_period` |
| 系统侧收尾 | 新键 `server.shutdown_drain`(默认 `2s`),同时是 `onexit` 的排空窗口与 runtime 收尾等待 |

实测(`tmp/shutdown_check.sh`,慢的时长由**上游**控制:python 每 0.5 s 挤一块 chunked;`grace_period: 6s`、`shutdown_drain: 1s`):

| 场景 | 停机耗时 | 客户端看到 |
| --- | --- | --- |
| 空闲(先跑过一个普通请求) | **0.06 s** | 访问行不丢 |
| 还剩约 3 s 的慢上游请求,1 s 时 SIGTERM | **3.10 s** | 收全:`curl` 退出码 0、8 块 + `DONE` |
| 挂着 SSE 不停 | **0.06 s** | 流被断(它本来就不会自己结束) |
| `grace_period: 2s` + 6 s 的传输 | **2.11 s** | **被切**:6 块、无 `DONE`、`curl` 退出码 18 |

最后一行是 §3 缺的那条断言:**上限咬得住**,grace 是「最多等多久」而不是「一定等多久」。同一夹具在改之前空闲停机要睡满 6 s;部署机上改前的对照是 journald 的 15.001350 s(§2)。

日志里能直接看见门开了:`Graceful shutdown: grace period 6s starts` → `Grace period ends early: the drain gate reports nothing outstanding` → `grace period ends`。

**部署机上的同一条形迹**(journald `short-precise`,grace 已调到 `5s`):

```text
22:01:43.576989 SIGTERM received, gracefully exiting
22:01:43.594343 Graceful shutdown: grace period 5s starts
22:01:43.594343 Grace period ends early: the drain gate reports nothing outstanding
22:01:43.594343 Graceful shutdown: grace period ends
22:01:43.617069 All runtimes exited, exiting now
```

SIGTERM → 进程退出 **40 ms**(改前同一台是 15.001350 s)。同一次 `systemctl restart` 全程 0.23 s,但每 100 ms 探测 443 仍看到 7 次 `ConnectionRefused`(0.16–0.66 s)—— 那是**起进程**那一半(`ExecStartPre` 的 `check` + 启动 + 绑口),不是等待;只有 A 能消掉。

没做的:消掉管理口空窗(管理口不接 socket unit,见 §8)。

## 7. 验收(实现时跑)

C2 的部分,本地 `tmp/shutdown_check.sh` 已跑(数字见 §6):

- ✓ 空闲停机不等满 grace(0.06s,grace 配 6s),已 flush 的访问行不丢 —— 这条把「`grace_period: 0` 要在 1 秒内退出」一并覆盖了,不用把 grace 调到 0;
- ✓ SIGTERM 时一个还剩约 3s 的在途请求跑完,客户端收全;
- ✓ 上限有效:`grace_period: 2s` 配 6s 的传输,到点被切;
- ✓ 长流(SSE)不把停机拖长。

A 的部分,部署机(数字见 §8):

- ✓ 对 443/80 密探测,`systemctl restart` 全程 **0 次连接失败**(改前 7 次 `ConnectionRefused`)、0 次被硬切;
- ✓ 「0 次 5xx」现在做到了 —— 但先要订正它原来的说法:密探测之下每次 restart 被切的不是「每口 1 次」而是 **9 条已接手的连接**,`ad1dd24` + `65686ff` 之后 10 轮 restart **0 次被切**、访问日志 0 条 5xx。机制、实测与剩下那条口径都在 §9;
- ✓ 崩溃路径(§5 第 3 条):`kill -9` 主进程 → 0.08 s 消失、**2.16 s** 后 systemd 拉起新进程,新进程照旧从继承 fd 起来(journal 里那句 `socket activation: listening on 2 socket(s)` 在),不试交接、不报 EADDRINUSE,`journalctl -p warning` 0 条。崩溃那 2.1 s 里每 20 ms 探测 12 次:**0 次 `ConnectionRefused`**(没装 socket unit 时这 2 秒全是拒),2 次排队超时、1 次连上无响应(被杀之前已经接走的那条)、9 次 200,最慢成功 0.559 s;
- ○ 管理口重登:管理口不接 socket unit,重启后仍要重登(现状不变),**未实测**。

## 8. A 的实现与实测:socket activation(2026-12-29)

形状:监听 socket 由 systemd 的 `orbweb.socket` 持有,orbweb 启动时按 `LISTEN_FDS`/`LISTEN_FDNAMES` 收下 fd 3..N,**不再自己 bind**;老进程排空、新进程起来这一段里,内核把连接收进 accept 队列,新进程一 accept 就接上。unit 全文与安装步骤在 `deploy/orbweb.socket`、`deploy/socket-activation.conf`,口径写在 `docs/05` 的 systemd 一节。

| 落点 | 做什么 |
| --- | --- |
| `src/socket_activation.rs`(新) | 收 fd:`getsockname` 读回本地地址,**按地址**与 `listen[].addr` 对号;没人认领的 `close()` 并点名;配置里有而没递来的口自己去 bind 并 warn |
| 同上 | **补 `O_NONBLOCK`**:pingora 复用 fd 走 `TcpSocket::from_std_stream` + 再 `listen()`(`vendor/pingora-core/src/listeners/l4.rs:227-239`),默认 fd 已带 `O_NONBLOCK`(它自己交接的 fd 来自 tokio 建的监听口)。systemd 递来的是**阻塞** fd,那样 accept 阻塞在内核、连接被 accept 之后没人读 —— 实测连接 `ESTAB`、`Recv-Q` 里堆着请求字节,进程活着永远不答话 |
| vendored `pingora-core/src/server/{mod,bootstrap_services}.rs` | `Server::add_inherited_listen_fd` / `Bootstrap::add_listen_fd`:把 fd 塞进服务已经拿到的那张 `Arc<Mutex<Fds>>` |
| `src/main.rs::seed_inherited_listeners` | 在 `bootstrap()` **之前**跑(pingora 到 `run()` 里才剪没人认领的地址);与 `--upgrade` 同时出现直接退出;非 Linux 收到继承 fd 也直接退出 |

匹配按地址、不按 `LISTEN_FDNAMES`:一个 socket unit 里多条 `ListenStream=` 共享同一个 fd 名,名字对不上 `listen[].id`;而 `validate()` 已强制 `listen[].addr` 是 `ip:port`,两边能解析成同一个 `SocketAddr`。登记进 pingora 那张表的键必须是**配置里的原样写法**(那张表按 `listen[].addr` 字符串查)。

夹具 `tmp/socket_activation_check.py`(父进程 bind + listen 后 `dup2` 到 fd 3、写 `LISTEN_FDS`/`LISTEN_FDNAMES`,演的就是 systemd)**10 条全过**,其中换进程那条:stop 0.13 s、换完共 0.77 s、探测 42 次全成功、**被拒 0 次、被硬切 0 次、排队超时 0 次**。

部署机装完之后 `ss -ltnp` 上 80/443 各有两个持有者(`orbweb` 的 fd 3/4 与 `systemd` 的 fd 68/69),`systemctl restart` 每 20 ms 探测:

| | 改前(C2) | 改后 |
| --- | --- | --- |
| restart 全程 | 0.23 s | 0.21 s / 0.27 s(两轮) |
| 443 | 探测 4 次成功、**7 次 `ConnectionRefused`** | 20 次:19×200 + 1×`503`,**0 次被拒、0 次被硬切** |
| 80 | 同上一并失败 | 75 次:74×301 + 1 次连上无响应,**0 次被拒** |
| 空窗里那条连接 | 直接被拒 | 排队,最慢 0.54 s 后正常答 |

**这张表的采样太粗,读它的时候要打折。** 每 20 ms 一条串行探测,一轮在 443 上只采到 4 次:它证明的是「端口不关、连接不被拒」,不能拿来证明「停机窗口里没有连接被切」。换成每 3 ms 一条 + 8 条「连上后停 150 ms 才发请求」的并行探测,同一台机、同一个二进制,每次 restart 有 **9 条**已接手的连接被切。订正与消除见 §9。

同一次改动顺带核对:`systemctl reload`(SIGHUP)不受影响,重启后仍是单进程、`MainPID` 与 pid 文件一致;`journalctl -u orbweb -p warning` 里 orbweb 自己没有新增条目(唯一的两条是 systemd 记那次故意 `kill -9` 的,见 §7 崩溃路径)。

## 9. 残留:停接受那一瞬接走的连接(已实现,2026-12-29)

原来写的是「每次 restart,每个监听口仍有 1 次探测拿到 `503` 或连上无响应」—— **这个基线是错的,错在采样**:每 20 ms 一条串行探测,一轮只采到 4 次,恰好撞得上一条被切的连接而已。换成每 3 ms 一条、外加 8 条「连上 → 做完 TLS → 停 150 ms 才发第一个请求」的并行连接(`tmp/shutdown_race_check.py`),同一台部署机、同一个二进制:

| 量法 | 每次 restart 被切的已接手连接 |
| --- | --- |
| 部署机(socket unit 在),10 轮 | **9 次**(10 轮全在 8–9;其中 8 条就是那批「停 150 ms 才发」的,一条不剩) |
| 本地 macOS(无 socket unit),5 轮 | **8.2 次**(空响应 6–8 + `ConnectionResetError` 0–6) |

端口不关之后,这是访客唯一还能看见的失败,所以单独做了这一节。

### 9.1 机制(逐段有出处)

部署机 22:39 那次 restart 的形迹(journald `short-precise`,访问行同一秒):

```text
22:39:38.017299 SIGTERM received, gracefully exiting / Broadcasting graceful shutdown
22:39:38.026247 Broadcast graceful shutdown complete
22:39:38.026247 Graceful shutdown: grace period 5s starts
22:39:38.026247 Grace period ends early: the drain gate reports nothing outstanding
22:39:38.026247 Graceful shutdown: grace period ends
22:39:38.026247 Shutting down 0.0.0.0:80
访问行        22:39:38 127.0.0.1:47042 "GET / HTTP/1.1" 503 0 … listener=web-tls site=rust-doc location=/ rt=0.000
```

1. **广播本身要 9 ms**(`.017299` → `.026247`)。这 9 ms 里 accept loop 一切照常:`vendor/pingora-core/src/services/listening.rs:211-231` 的 `tokio::select!` 没有 `biased;`,两个分支同时 ready 时**随机挑**,所以 `shutdown` 已经可达也照样可能又接一条;接进来就在 `:234` `current_handle().spawn()` 里走 handshake → 解析 → 处理。
2. **门查得太早。** `vendor/pingora-core/src/server/mod.rs:852-867` 的 grace 轮询在**进入循环的第一次**就问门。而 C2 的在途格是 `new_ctx` 里占的(`src/proxy.rs` `Ctx::drain`),`new_ctx` 在 `vendor/pingora-proxy/src/lib.rs:1645` —— 也就是**请求解析完之后**。刚 accept 的那条连接此刻还没占格,门回答「无事」,grace 就在同一毫秒结束(上面那六行同一毫秒就是这件事)。
3. **runtime 一开始收尾,这条连接就两条死路:**
   - 已经跑到静态文件的:`src/proxy.rs` 的 `static_io()`(走阻塞池那一支)用 `spawn_blocking`,而 tokio 的 blocking 池在 runtime 开始收尾后**拒收新任务**,`.await` 返回 `Err(Cancelled)` → `static_io` 返回 `None` → 三个调用点(`:2094`、`:2142`、`:2478`)一律 `respond_error(session, 503)`。上面那条 `503 0 … rt=0.000` 就是它。
   - 还没把请求行读完的:`vendor/pingora-proxy/src/lib.rs:333-341` 在 `read_request()` 与 `await_shutdown()` 之间 select,后者赢就 `return None` —— **连接直接丢掉,一个字节都不写**,客户端看到的就是「连上、无响应」。`http_cleanup()`(`:1658-1662`)在 runtime 收尾时置 `shutdown_flag` 并 `notify_waiters()`,正是它的触发点。

```mermaid
sequenceDiagram
    participant P as 探测(每 20 ms)
    participant A as accept loop
    participant G as 主线程 grace 轮询
    participant R as 这条连接的请求任务
    P->>A: connect
    Note over A: t=0 SIGTERM,开始广播(耗时 9 ms)
    A->>R: select 随机挑中 accept,spawn 处理
    Note over G: 广播完成,第一次查门
    R-->>G: 还没跑到 new_ctx,门是空的
    G->>R: grace 提前结束 → runtime 开始收尾
    R->>R: blocking 池已拒收 → 503
    Note over R: 或 read_request 未回 → 连接被丢,客户端只见 EOF
```

**结论:C2 的门没有失职,是它问得太早。** 要修的是「已经接手的连接还没被算进等待对象」这一段,而不是把 grace 调大 —— 调大也没用,门在 0 ms 就答了「无事」。

不过这一段的**权重**要按实测重排:上面第 3 条写了两条死路,真正吃掉访客的不是 503 那条,是 `read_request()` 输给 `await_shutdown()` 那条。把被切的连接一条条掐时间(相对 `systemctl restart` 起点,`journalctl -o short-precise` 对齐):

| 事件 | 时刻 |
| --- | --- |
| 被切的那批连接建立 | −39 ms … +13 ms |
| 它们的 TLS 握手完成(握手是老进程做的,连接确实在它手上) | +14 … +53 ms |
| 它们发出第一个请求 | +150 … +165 ms |
| 它们拿到 EOF | **+165 … +205 ms** |
| 老进程 `All runtimes exited, exiting now` | **+329 ms** |

关闭发生在 grace 期**之内**、runtime 开始收尾**之前**,所以不可能是「blocking 池拒收 → 503」(那会在访问日志里留下 `503 … rt=0.000`);是每连接自己的那个 select 在广播那一瞬就 `return None`。**门管的是进程活多久,丢连接的是连接自己那个 select** —— 这就是为什么只改门不够(§9.2)。

### 9.2 实现:三件里只有第三件真的把数字打到 0

| 提交 | 改哪 | 做什么 |
| --- | --- | --- |
| `ad1dd24` S1 | vendored `services/listening.rs` + `src/onexit.rs` | accept 处记一个原子毫秒戳,暴露 `millis_since_last_accept()`;门从 `busy()` 变成 `drain_busy() = busy() \|\| 距最后一次 accept < 250ms`。策略留在 orbweb 侧,vendored 侧只交时间戳,边界能单测 |
| `ad1dd24` S2 | 同上 accept loop 的 select | 加 `biased;` 且 **shutdown 分支写在前面**:公平轮询时两个分支同时 ready 是随机挑的,进程会在「已决定不再服务」那一刻还再接一条。`watch::changed()` 没有版本发布时是 Pending,放第一个不花钱,监听侧也饿不死广播 |
| `ad1dd24` S3′ | `src/proxy.rs`、`src/metrics.rs` | `static_io` 的两种 `None` 分开计数(新增 `orbweb_static_io_cancelled_total`),答复仍是 503。**不做**「`Cancelled` 时在当前任务线程内联读文件」—— §9.4 原来「要定 2」的那件事定下来是不做:静态根在网络盘上时,停机窗口里在 worker 线程同步读文件的上限是 `grace_period`,拿它救一条连接不划算 |
| `65686ff` | vendored `pingora-proxy/src/lib.rs` | `handle_new_request` 分清两种连接:**已经服务过一次**的连接广播时照旧当场丢;**一条请求都还没发出来**的连接再撑 `FIRST_REQUEST_SETTLE = 250ms`,请求到了就照原样服务。`first_request` 取自 `prev_user_ctx.is_none()`(这条连接上还没跑完过任何请求)。**订正(2026-12-30 review + 实测)**:orbweb 没实现 `persist_connection_context`(默认 `None`;h2 会话没有该字段),所以 `first_request` 恒为 `true` —— 这一对分支实际只剩沉降那一条,「已经服务过一次就当场丢」这一支是死的。差别只在广播那一刻**正在出请求**的连接:它不分第几条都撑 250 ms(实测 0.24 s、请求 200)。停在 keepalive 上没在出请求的连接走的是另一条路(在 `read_request` 里被广播直接丢),实测停机 **0.02 s**,所以 §9.4 那条退役语义仍然成立。见 §9.4 与 WORKLOG 6.105 |

**S1+S2 单独不够,这是本轮最贵的一个结论。** 提完 `ad1dd24` 之后部署机密探测仍是 **9 次/restart**(10 轮:9、9、9、9、9、9、9、9、9、7),与基线一字不差。原因见 §9.1 末尾那张时间表:门多留 250 ms 只是让进程活得久一点,连接在广播那一瞬就已经被自己的 select 丢了。

S1 本身按设计生效了,单独量过(部署机,`systemctl stop`;连接建好之后隔一会儿才 stop):

| 连接建立于 stop 之前 | 20 ms | 100 ms | 200 ms | 空闲(没有连接) |
| --- | --- | --- | --- | --- |
| `stop` 用时 | 0.278 s | 0.270 s | 0.168 s | **0.096 s** |

「有连接刚接手就多等 ≤250 ms、没连接一分不多等」—— 想要的形状是对的,只是它守的不是被切的那一类。

### 9.3 实测(基线 → 改后)

| 量法 | 基线 | 改后 |
| --- | --- | --- |
| 部署机密探测,每轮一次 `systemctl restart`,10 轮 | 每轮 **9 次**被切 | 10 轮 **0 次**(「没有一条已接手的连接被切」) |
| 本地 macOS 同一夹具,5 轮 | 8.2 次/轮 | **0.40 次/轮**(5 轮共 2 次 `ConnectionResetError`,见 §9.4) |
| `systemctl stop` + 「SIGTERM 后 30 ms 才发第一个请求」×8 | 8/8 **无响应(连上被关)** | 8/8 **200** |
| 访问日志里的 5xx | 22:39 那次 restart 每口 1 条 `503 0 … rt=0.000` | 新二进制上线后 23:09–23:20 那几十次 restart:**0 条** |

停机时长没被拖走:本地空闲 **0.07 s**(基线 0.06 s)、需要沉降的那一轮 0.23 s、闲着 keepalive 那一轮 **0.03 s**。回归全绿:`tmp/shutdown_check.sh` 13 条(新增两例就是这两条腿)、`tmp/metrics_check.sh` 61 条、`tmp/socket_activation_check.py` 10 条、`cargo test --locked --all-features` 365 条、`cargo fmt --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` 干净。

### 9.4 剩下的口径(是设计,不是 bug)

- **已经服务过一次、正闲着的 keepalive 连接,广播时当场就丢。** 这是 pingora 的原有语义,也是 C2 的门能提前离开的前提:留着它们等,等于让空闲连接池把 `grace_period` 睡满。客户端在这一刻会看到连接被关 —— 幂等请求本就该重试(`docs/05`)。`tmp/shutdown_check.sh` 里「闲着的 keepalive 当场退役」那条钉住它:2026-12-30 在 Linux 容器重跑,`grace_period: 6s` 下停机 **0.02 s**(连接还开着),13 条断言全过。
  **但 `65686ff` 想分的那一对分支只剩一条**(review 查出,`vendor/pingora-proxy/src/lib.rs:1662`):`first_request` 取自 `prev_user_ctx.is_none()`,而 `user_context` 只有 `HttpPersistentSettings::apply_to_session` 会填,前提是 `ProxyHandler::persist_connection_context` 返回 `Some` —— orbweb 没实现它(默认 `None`,h2 会话连字段都没有),于是它恒为 `true`,沉降那一支对**所有走到 `await_drop` 的连接**生效。影响面比听起来小得多:停在 keepalive 上、此刻没在出请求的连接根本不经过 `await_drop`(在 `read_request` 里被广播直接丢),所以退役照旧是 0.02 s;差别只在广播那一刻**正在出请求**的连接不分第几条都撑 250 ms(实测 0.24 s、请求照旧 200),方向是宽容的。单测 `only_a_first_request_outlives_the_shutdown_broadcast` 直接调 `await_drop(false)`,绕开判定本身,所以这条差异测不出来。要恢复原判据:在 `src/proxy.rs` 实现 `persist_connection_context`(h1 有效、h2 仍漏),或把标志从 `HttpServerApp` 的新流/复用流两条入口传进来 —— 记在 `TODO.md`。
- **本地那一档还剩 0.40 次/轮**(`ConnectionResetError`):没装 socket unit 时,老进程一停接受就关掉自己那份监听口,accept 队列里还没被收走的连接被内核 RST。装了 socket unit 之后 socket 由 systemd 持有、队列活到新进程,这一档在部署机上归零 —— 所以本地数字不能当验收口径。
- **`static_io` 的 `Cancelled` 仍回 503**,只是单独计成 `orbweb_static_io_cancelled_total`。S1 与沉降都生效之后,部署机的重启测试里这条计数没有再涨过;它留着是为了把「过载拒收」与「正在停机」分开看。

### 9.5 同一批测量里查出来的 unit 缺陷

连串 `systemctl restart` 会把 `orbweb.socket` 自己打进 `failed`(`Failed with result 'service-start-limit-hit'`),systemd 随之**关掉监听 socket**:20 轮密探测里 **2170 次「窗口内端口没人接」**、48 次 `ConnectionResetError` —— socket unit 本来是为了消空窗,结果自己造了一次。根因是服务侧默认的启动频率上限(5 次/10 s)被 restart 撞穿,而 socket unit 的激活作业失败会连坐自己。`Service=` 置空**关不掉**激活(实测回落成同名服务,`systemctl show -p Triggers` 里照旧),所以只能改服务侧:`StartLimitIntervalSec=60` + `StartLimitBurst=30`(`689f433`)。改后同一夹具 20 轮:**0 次被拒、0 次被硬切**,journal 里 0 条 start-limit,socket 与 service 都 `active/success`。排障口径写进 `docs/05`。
