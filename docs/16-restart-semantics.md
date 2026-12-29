# 重启语义:`check` / `run --test` / `reload` / `restart` / `--upgrade`

> 状态:**方案**(未实现)。代码引用是当前实现的事实与实测数字;§4 之后是待批的改法。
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
- ◐ 「0 次 5xx」没做到:每次 restart 每口仍有 1 次拿到 `503` 或连上无响应 —— 老进程在停接受的最后一瞬把连接接走了又随排空关掉,与端口关不关无关(`src/proxy.rs` 里静态文件那次 `spawn_blocking` 被取消就是那个 503)。要消它得让老进程**先停接受再排空**,是另一件事;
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

同一次改动顺带核对:`systemctl reload`(SIGHUP)不受影响,重启后仍是单进程、`MainPID` 与 pid 文件一致;`journalctl -u orbweb -p warning` 里 orbweb 自己没有新增条目(唯一的两条是 systemd 记那次故意 `kill -9` 的,见 §7 崩溃路径)。

## 9. 残留:停接受那一瞬接走的连接(方案,未实现)

§7 那条 ◐ 的完整说法:**每次 restart,每个监听口仍有 1 次探测拿到 `503` 或连上无响应。** 端口不关了之后,这是唯一还能被访客看见的失败,所以单独出方案。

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
   - 已经跑到静态文件的:`src/proxy.rs:92-103` 的 `static_io()` 用 `spawn_blocking`,而 tokio 的 blocking 池在 runtime 开始收尾后**拒收新任务**,`.await` 返回 `Err(Cancelled)` → `static_io` 返回 `None` → 三个调用点(`:2094`、`:2142`、`:2478`)一律 `respond_error(session, 503)`。上面那条 `503 0 … rt=0.000` 就是它。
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

### 9.2 方案

**主方案 S = 门认「刚 accept 还没登记」这段时间 + accept 侧先让路 + `static_io` 分因**

| 项 | 改哪 | 做什么 | 代价 |
| --- | --- | --- | --- |
| S1 accept 时间戳 | vendored `listening.rs` accept 分支记 `LAST_ACCEPT`(一个原子毫秒数)+ 一个 getter;orbweb 的门变成 `busy() \|\| LAST_ACCEPT.elapsed() < settle` | 广播后 accept loop 立刻停,`LAST_ACCEPT` 就冻结在广播那一刻,于是「多等」被天然限制在 `settle` 以内,不会随流量漂走 | 每次 accept 一次原子写;`settle` 取 250 ms 时,空闲停机**不受影响**(没有 accept 就不等),仍是 0.06 s |
| S2 `biased;` | `listening.rs:212` 的 select 加一行 `biased;` | 广播可达之后 shutdown 分支优先,消掉「随机又接一条」 | 无 |
| S3 `static_io` 分因 | `src/proxy.rs:92-103` 把 `Option<T>` 换成三态:`Done` / `Rejected`(64 格抢不到,仍 503,这是**正确**的过载答复)/ `Cancelled`(blocking 池拒收) | `Cancelled` 时**在当前任务线程上把闭包跑完**(就是 blocking 池本来要做的那点活,数量有限、上限是 grace),不再回 503;顺带加一条计数 `static_io_cancelled`,让两种 `None` 在日志里分得开 | 停机窗口内在 worker 线程上同步读文件 —— 有界,且只发生在停机窗口 |

S1 是根因修法,S3 是兜底(即使某条连接在 `settle` 之后才登记,也不再吐 503),S2 是 1 行的顺带手。三者互不依赖,可以分开提。

**为什么不用这几条:**

- **只把 grace 的提前退出改成「连续两次确认」(固定 +100 ms)**:也能盖住实测这一条,但空闲停机从 0.06 s 变成 ~0.14 s,而且对「客户端连上后隔一会儿才发请求」仍然漏。S1 的「按最后一次 accept 计时」是它的精确版,不额外罚空闲。
- **给每条连接做「setup 计数 + 请求登记时交棒」**:最准,但要跨 crate 传 RAII(pingora-core 里 inc、orbweb 的 `new_ctx` 里 dec),h2 一条连接多个流还得防重复减。S1 用一个时间戳达到同样的效果,没有状态机。收益/风险不划算,除非 S1 实测仍漏再上。
- **老进程收到 SIGTERM 就关掉自己那份监听 fd**:systemd 持有同一 socket,关自己这份确实不再有新连接进来,但 pingora 的 accept loop 会立刻拿到 `EBADF` 刷 `Accept() failed` 错误。S2 达到同一目的且不改 fd。
- **`systemctl stop orbweb.socket` 再停服务**:socket unit 一停端口就真关了,正是本轮要消掉的东西。

### 9.3 验证(先量基线,再改)

1. 新夹具 `tmp/shutdown_race_check.py`(不入库,约定同 `tmp/`):**先测基线** —— 每 2 ms 探测,连上就发;再加一路「连上后停 150 ms 再发」的探测,专门打「登记延迟」那条路。停机用 SIGTERM,统计每轮 `5xx` / 空响应 / 排队超时。基线预期:每轮每口约 1 次。
2. 本地(macOS)就能跑这一半:不涉及 fd 继承,起服务 → 探测 → SIGTERM 即可,便于反复改反复量。
3. 部署机 20 轮 `systemctl restart`,同一夹具:改前把基线数字记进 `WORKLOG.md`,改后断言 **5xx = 0、空响应 = 0**(排队超时允许,单独报告)。
4. 回归:`tmp/shutdown_check.sh` 四例必须照旧(尤其**空闲停机 0.06 s** 那条 —— S1 若把空闲也拖慢就是设计失败);`tmp/socket_activation_check.py` 10 条;`cargo test --locked --all-features` 加两条单测:门在「刚 accept 未登记」时不许提前结束、`static_io` 的 `Cancelled` 走内联而 `Rejected` 仍 503。
5. 口径要一起改的文档:`docs/05` 那张「装之后」的表(残留那行改成 0)、`docs/16` §7 的 ◐ 改成 ✓。

### 9.4 风险与要定的两件事

- **风险 1(小)**:S1 让「等待对象」多了一类 —— 广播前后正在建立的连接。上限是 `settle`,不会拖到 grace;但 `settle` 之内如果有客户端连上不发数据,它会被算成「有事」而让停机多等 ≤`settle`。这是**故意的**:宁可多等 250 ms,也不切一条已经接手的连接。
- **风险 2(小)**:S3 在停机窗口内同步读文件。若静态根在网络盘上,这一步可能远超 `settle` —— 上限是 `grace_period`,与 C2 的在途请求同性质,文档要写。
- **要定 1**:`settle` 取多少、要不要做成配置键。倾向**先做成常量 250 ms**,不进配置(配置键要进 `reload.rs` 的结构指纹,为一个停机细节不值当)。
- **要定 2**:S3 的「停机时在工作线程上把文件读出来」是否接受。不接受的话,`Cancelled` 仍回 503,只是把 503 的次数从「每次 restart 每口 1 次」压到「`settle` 之后才登记的极少数」—— 也就是只靠 S1+S2。
