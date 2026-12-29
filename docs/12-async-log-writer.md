# 异步日志写线程(设计)

访问日志与错误日志的落盘从请求线程挪到一条专用写线程,配一个可配置的落盘间隔
`server.log_flush`。本文是设计依据与行为契约;字段语义见
[03-config-reference.md](03-config-reference.md),日志行格式见
[04-features.md](04-features.md),指标见 [10-metrics.md](10-metrics.md)。

## 改前的样子

- **错误日志**(`src/logger.rs`):每行在打日志的线程上同步执行——格式化、live ring 全局锁、
  `eprintln!`。Rust 的 stderr 无缓冲,**每行一次 `write(2)`**;daemon 时 stderr 被 pingora
  重定向到 `server.error_log`,同样同步。
- **访问日志**(`src/logging.rs`):`async fn logging()` 钩子里直接写
  `Mutex<BufWriter<std::fs::File>>`。每请求两把锁(全局 path→handle 表 + 每文件 writer);
  缓冲满 64 KiB 时,`write(2)` 就地发生在 tokio worker 上——慢盘/NFS hang 会把整条 worker
  线程按住,殃及该线程上的所有连接。
- 已有"按时间落盘"的一半:`Maintenance` 每 1 s 硬编码 flush 一次,shutdown 有最多 15 s 的
  drain;但间隔不可配,且"写在请求线程"没有解决。
- pingora 的退出路径以 `std::process::exit(0)` 结束,**析构不跑**:
  `impl Drop for LogFiles` 在正常退出时是死代码,唯一的结束前落盘是 `Maintenance` 里焊死的
  drain 循环。

## 设计

```
请求线程: format line ──try_send──▶ 有界通道(32 K 行)──▶ 专用写线程 recv_timeout(N)
              │                          │ Full: 丢弃+计数+10s 限频告警      │
              │ Disconnected: 同步兜底直写                                    │ per-path BufWriter / stderr 缓冲
错误日志(Logger::log)──同上──────────────────────────────────────────────────┘
                              flush 触发:缓冲 ≥64 KiB | 队列瞬时排空 | 定时器 N 秒
```

1. **一条专用 OS 线程**做全部磁盘接触。不用 tokio worker(等于把阻塞 I/O 留在原地),
   不用 `tokio::fs`(blocking pool 不保证跨线程写序)。`std::thread` +
   `std::sync::mpsc::sync_channel`,`recv_timeout(N)` 一个 API 同时收数据与计时。
2. **生产者**只做:格式化(留在原地,µs 级)→ `try_send` 把 `String` move 进通道。
   请求路径上两把锁与全部 syscall 归零。
3. **落盘两个触发点**:字节阈值 64 KiB 保留(`kill -9` 的兜底,不可去,在一个 batch 内部撞到
   就落);**队列排空即 flush**,而且这一句是**无条件**的 —— 写线程每轮把队列取干之后一定
   `flush_all()` 一次,所以空闲时延迟≈0,`tail -f` 不受 N 影响,持续高压下也不会攒着不落。
   由此 `server.log_flush`(默认 1 s)**不是**「缓冲最大滞留时间」,它是写线程空闲时的**唤醒
   节拍**(`recv_timeout` 的时长):没有行可写时它决定这个线程多久醒一次。想压盘写次数没有
   这个旋钮,nginx 的 `buffer=… flush=…` 语义这里没有实现。

   排空后写线程**先在 `SPIN_WINDOW`(200 µs)上自旋再睡**:睡下去的代价是下一行的生产者
   替全员付一次 `futex_wake` 加线程唤醒,而高压下行间隔只有十几 µs,唤醒成本摊到每一行
   上。自旋读的是 `queued` 原子计数而不是队列锁,不挡发送方;空闲进程每个突发只付一次
   这一窗。这一条是实测出来的:没有它,`logged` keepalive 从旧同步写器的 78.8k 掉到
   60.4k,加上后 82.4k(WORKLOG 6.68)。
4. **控制消息进同一通道**:`Flush(ack)`、`Reopen(ack)`、`Bye`。logrotate 的 `Reopen` 排在
   已缓冲行之后,天然保序:旧行落旧 inode,新行落新文件。Reopen 带 ack 同步等待(≤5 s),
   调用方只有 reload;`Flush` 自 d8fb793 起是 `#[cfg(test)]` 的测试接缝(`Maintenance` 不再
   调它)。进不去或 ack 没回来(队列被慢盘塞满时就会这样)不再静默:`reopen()` 会按 `WARN_GAP`
   限频打一条 warn 并进内存 ring,因为此时很可能正继续往被搬走的 inode 上追加。
5. **错误日志同通道同线程**:bootstrap 后 `Logger::log` 改投通道(stderr 是单一目标,单线程
   保序),每行一次 syscall 变批量;bootstrap 前(含 daemonize 之前的终端输出)仍 `eprintln!`
   直写——写线程在 `Shared::build` 里 spawn,晚于 `bootstrap()` 的 daemonize fork,线程不会丢。
6. **失败处理随迁**:`RETRY_GAP`(1 s 冷却)与 `WARN_GAP`(10 s 限频)原样保留,变成写线程
   的线程本地状态,无锁。写线程的告警**直写 fd 2 并进 live ring,不走 `log::warn!`**——
   error_log 同盘满时回灌队列会自放大。
7. **退出**:pingora 的 SIGTERM(优雅)、SIGINT(快速)两条路径都经过
   同一个 `shutdown_watch` 广播,一个挂点全覆盖。`src/onexit.rs` 提供 `DrainTask` 注册表:
   `drain()` 轮询到全部完成或 grace 耗尽,再按注册序 `finish()`。日志任务 = 等通道排空
   (宽限期内 proxy 还在答请求,迟到行照收)→ 发 `Bye` → join(3 s 超时,绝不挂死退出)。
   替代原 `Maintenance` 的 15 s drain 循环与 `DRAIN_WINDOW`。

## 行为契约

| 场景 | 行为 |
| --- | --- |
| 正常运行 | 每请求:一次 move 进通道。落盘延迟:空闲≈0,高压≤N 秒或 64 KiB |
| 目录无权限/不存在 | 该路径行全丢并计数,1 s 重试一次,10 s 一条告警;目录修好后自动恢复 |
| 磁盘满(ENOSPC) | 出错瞬间该文件丢 ≤64 KiB 缓冲 + 冷却期新行;腾出后自动恢复 |
| error_log 同盘满 | stderr 缓冲 1 MiB 封顶,溢出丢最旧并计数;告警进 live ring(`GET /logs` 仍可见) |
| 慢盘/hang | 队列以请求速率积压,32 K 行封顶;溢出丢新行不阻塞请求;恢复后排空 |
| 写线程 panic | rx 被 drop → 生产者 `Disconnected` → 退化为同步直写(= 改造前行为),日志不静默停摆 |
| `kill -9` | 丢 ≤队列积压 + ≤64 KiB/文件 + ≤N 秒——字节阈值因此保留 |
| 正常退出 | `Bye` → 排空 → 最终 flush → join;`process::exit` 跳过析构,`Drop` 只对测试与早退路径有意义 |

`LogFiles::write` 的语义从"已写入"变为"**已受理**":请求不再因磁盘故障拿到 Err,
`src/proxy.rs` 的失败分支随之删除。live ring 的访问行在**受理时**发布,盘故障丢弃的行仍会
出现在 `GET /logs`(罕见,且有告警与计数)。发布必须留在请求线程:`slow` 复读行在同一线程
发布,挪去写线程会让复读行抢在原件前面进页(`tmp/logs_check.sh` 钉着这条序)。没配
`server.admin` 时没人读得到环,`live::publish` 先查门控再拷贝,每行只剩一次原子读。

## 丢弃计数(带外信号)

盘满时"日志本身"这个信号通道死了,必须有内存侧的出口:

- `orbweb_log_dropped_total{reason="queue_full"|"disk"|"stderr"}` — counter
- `orbweb_log_queue_depth` / `orbweb_log_open_files` — gauge

`GET /metrics` 与 `GET /logs` 是盘满时仅剩的两条出路。

## 配置

`server.log_flush`(时长,默认 `1s`):批量落盘的最大滞留时间,nginx 的 `flush=…`。
写线程随服务构建启动,属结构性设置(在结构指纹里,改动需 正常重启)。

## 验证

单测(`cargo test logging`):追加与建父目录、flush ack 确定性、rotate 保序、超大行、
坏路径丢行计数、`Bye` 后排空。端到端 `./tmp/m2_check.sh` 覆盖真实退出路径:SIGTERM、
SIGINT 前最后一批请求的访问行必须出现在文件里。
