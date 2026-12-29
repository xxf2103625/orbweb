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

等待本身有两处真用途:① 在途请求(POST、上传、SSE/WS)跑完;② `src/onexit.rs` 的退出排空把日志字节交给内核(`kill -9` 什么都不跑,靠字节阈值 flush 兜底)。这两处都还有第二个毛病:长连接(SSE 日志页、WebSocket 房间)会让等待**必然睡满**,因为 pingora 不会提前醒。

`--upgrade` 走的是另一支:先把监听 fd 发给新进程,`CLOSE_TIMEOUT`(5 s,`server/mod.rs:68`)之后才广播 shutdown —— 等待发生在**新进程已经在服务之后**,所以它既不丢请求也不停端口。

## 3. 两个问题的答案

**Q1 restart 该不该等旧进程结束?**
该等,但不该在 systemd 的 stop 阶段等。今天的问题是「等待放错了位置」:等 = 停机。等本身要保的东西(在途请求、日志排空)在 `--upgrade` 里一样能保,而且保的时候端口已经在由新进程服务。所以结论不是「删掉等待」,是**把 restart 默认改成交接式**。

**Q2 restart 该不该做成立即结束所有进程?**
这个语义要,但它是第三件事(排障、二进制起不来、配置卡死),不该是默认:默认立即杀会丢在途 POST/SSE 与日志排空。而且它今天已经能做,只是没写进文档:

- `server.grace_period: 0` 配置校验就收(实测 `check` 退出码 0),睡 0 秒,只留 runtime 收尾;
- `systemctl kill`(SIGKILL)或把 `TimeoutStopSec` 调小(现在 45 s,够 15 s 排空 + 收尾)。

## 4. 方案

**A. `systemctl restart` = 交接式重启(默认,0 停机)。**
`run` 增加「检测到 pid 文件里活着的老进程且 `upgrade_sock` 可用就走交接,否则正常启动」的判定(`--upgrade=auto` 或 `--if-running`)。判定材料都已有:`upgrade_source(pid_file)`、`check_upgrade_sock`、`upgrade_receiver_ready`、`handover_begins/phase`、`upgrade_lock`(防两次交接并跑)。systemd 侧 `Type=simple` 下 `MainPID` 就是新进程,老进程交完 fd 自己退;于是:

| | 今天 | 改后 |
| --- | --- | --- |
| `systemctl restart` | 15.24 s 停机 + 重登 | 0 停机 + 重登 |
| `systemctl stop` | 等满 15 s | 不变(等满,让在途跑完) |
| 手工 `--upgrade` 两步 drop-in | 需要 | 不再需要 |

**B. `systemctl stop` 保留优雅排空**,并把「为什么是固定 15 秒」写进 `docs/05`。

**C. 紧急语义写进文档并给一条命令**:`grace_period: 0` 的语义(不等,只给 runtime 收尾)在 `docs/03` 标出;`orbweb stop --now`(发 SIGTERM 后不等排空,或直接 SIGKILL)作为可选便利品,文档必须写清丢什么。

**D. 二期:长连接不拖满 grace。** 排空时把 SSE/WS 归到「可切断」,给一个更短的 `stream_drain` 上限;与「`slow` 阈值不该把 `/logs/stream` 记成慢请求」同源 —— 两处都是把长连接当成普通请求。

**E. 管理会话。** 任何新进程都要重登(会话在进程内存,`docs/05` 已记)。要让「不停机更新」对管理页也无感,得把会话搬到共享介质 —— 独立议题,进 `TODO.md`,不在本方案内。

## 5. 实现前要先定的

1. `grace_period: 0` 要不要成为「立即停」的正式写法(还是加显式 `server.stop_mode: graceful|immediate`,免得运维用 0 去表达意图)。
2. 自动交接与 `Restart=on-failure` 的交互:崩溃重启时 pid 文件里是**死进程**,必须走正常启动 —— 今天 `--upgrade` 遇到「没有可交接对象」是**拒绝启动**并提示(`src/main.rs:457`),auto 语义要反过来:降级为正常启动并 warn 一条。
3. 交接窗口里短暂双进程:systemd 只看它起的进程,但 `ss -ltnp` 会短暂出现两个进程持有同一组口(交接期 `admin ... still held` 那 14 条日志就是这件事),要在测试机上确认监控与告警不会误判。
4. 管理口不参与 fd 交接,旧进程排空到一半才放手(实测 3–6 s;`src/main.rs:814` 等的是 `grace_period + 5 s`)。restart 变成交接式之后,这个空窗还在不在、要不要一起改。

## 6. 验收(实现时跑)

- 测试机上对 443 每 100 ms 探测一次,`systemctl restart` 全程 **0 次**连接失败、0 次 5xx;`systemctl stop` 时一个 5 秒的在途请求要跑完。
- `grace_period: 0`(或 §5.1 选定的写法):`systemctl stop` 在 1 秒内退出,日志文件末尾不丢已 flush 的字节。
- 崩溃路径:杀掉进程后 `systemctl restart` 走正常启动(不试图交接),`journalctl` 里能看到降级原因。
- 交接后管理页重登一次(现状),数字记进 `WORKLOG.md`。
