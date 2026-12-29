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
| `systemctl restart` 停机 | 15.24 s | ≈3.7 s | 空闲约 0.1 s;有在途则等它跑完,上限 `grace_period` | **0**(端口不断) |
| 系统侧收尾 | 与 grace 共用 15 s | 共用 3 s | 独立 `shutdown_drain`,默认 2 s | 同左 |
| 长连接 | 被硬切,还把停机拖满 | 同左 | **不计入等待**,主动关 | 同左 |
| 手工两步 drop-in | 需要 | 需要 | 需要 | 不再需要 |

**A 交接式重启:让这段等待对访客不可见。** `run` 增加「pid 文件里活着的老进程 + `upgrade_sock` 可用就走交接,否则正常启动」的判定,材料都已有(`upgrade_source`、`check_upgrade_sock`、`upgrade_receiver_ready`、`handover_begins/phase`、`upgrade_lock`)。旧进程后台等多久都不影响可用性,管理口那 3–6 秒空窗(`src/main.rs:814` 等 `grace_period + 5 s`)随 C2 一起缩 —— **A 与 C2 一起做收益最大**。

**D 紧急旁路(不当默认)。** pingora 已把 `SIGINT` 映射成 `FastShutdown`:不睡 grace、runtime 收尾 0 秒、**也不发 shutdown 广播** → `src/onexit.rs` 的日志排空根本不跑。所以「立即停」在 supervisor 侧就是 `systemctl kill --signal=SIGINT orbweb`,服务侧可给 `orbweb stop --now`,文档要写清丢什么(缓冲的访问行、在途请求)。systemd 侧**没有 `StopSignal=`**,想改默认只能动 `KillSignal=` / `RestartKillSignal=`(v244+),那是语义倒挂,不推荐。

**E 管理会话。** 任何新进程都要重登(会话在进程内存,`docs/05` 已记)。跨进程会话是独立议题,进 `TODO.md`。

## 5. 实现前要先定的

1. **gauge 的口径**:哪些连接算「在途」?已识别的 `101`/`text/event-stream` 摘掉之外,空闲的 keepalive 连接要不要在停机时主动 `RST`/`FIN`(不关它们也不影响归零,但客户端会看到连接被留活);h2 上一条连接多路复用多个流,gauge 要按流计还是按连接计。
2. **地板多高**:`graceful_shutdown_timeout_seconds` 显式设成多少、`onexit` 的排空窗口跟着降到多少(TODO 的 ③)。两个都比 `grace_period` 小才有意义,否则条件等赢了定时器输了。
3. 自动交接与 `Restart=on-failure` 的交互:崩溃重启时 pid 文件里是**死进程**,必须走正常启动 —— 今天 `--upgrade` 遇到「没有可交接对象」是**拒绝启动**并提示(`src/main.rs:457`),auto 语义要反过来:降级为正常启动并 warn 一条。
4. 交接窗口里短暂双进程:systemd 只看它起的进程,但 `ss -ltnp` 会短暂出现两个进程持有同一组口(交接期 `admin ... still held` 那 14 条日志就是这件事),要确认监控与告警不会误判。
5. 管理口不参与 fd 交接,旧进程排空到一半才放手(实测 3–6 s;`src/main.rs:814` 等的是 `grace_period + 5 s`)。
6. `systemctl kill --signal=SIGINT` 之后 `Restart=on-failure` 会不会把服务在 2 秒后拉起来 —— 规范说 restart 的抑制只覆盖「systemd 自己的 stop/restart 操作」,`kill` 不在里面,所以要看退出码。**未实测**,写进文档前必须先量。
7. `reload-or-restart` 对本单元**永远只 reload**(有 `ExecReload` → `CanReload=yes`),换新二进制不生效 —— 这条坑要进 `docs/05`。

## 6. 验收(实现时跑)

- 测试机上对 443 每 100 ms 探测一次,`systemctl restart` 全程 **0 次**连接失败、0 次 5xx;`systemctl stop` 时一个 5 秒的在途请求要跑完。
- `grace_period: 0`(或 §5.1 选定的写法):`systemctl stop` 在 1 秒内退出,日志文件末尾不丢已 flush 的字节。
- 崩溃路径:杀掉进程后 `systemctl restart` 走正常启动(不试图交接),`journalctl` 里能看到降级原因。
- 交接后管理页重登一次(现状),数字记进 `WORKLOG.md`。
