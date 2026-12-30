# orbweb — 工作记录

从 [TODO.md](TODO.md) 的第 6 节原样搬出来:每一轮改了什么行为、为什么、怎么复验、断言多少条、基准数字是多少。这里全是**已经做完并验过**的记录,`TODO.md` 只留进度勾选、待决策表与里程碑表。

节号沿用 TODO.md 的 6.x —— 设计文档里「见 6.x」的引用指的就是这里。新一轮记录追加到本文件末尾,节号接着往下编;写法照 `TODO.md` 修复表那三列:发现 / 修法 / 复验。


- [x] `/metrics`(Prometheus 文本,与 Admin API 同端口同鉴权):在飞请求数、每站点请求数与延迟直方图、上游尝试数与耗时、后端健康、缓存命中/字节/预算、限速拒绝、证书到期天数、配置版本与最近一次应用是否成功。没有 `connections_active`:pingora 0.9.1 没有 per-listener 的 accept/close 钩子,在飞请求数由 `Ctx` 的 guard 提供,覆盖每条退出路径。见 [docs/10-metrics.md](docs/10-metrics.md)
- [x] `GET /healthz`(进程存活,不鉴权)、`GET /readyz`(有站点在服务,且被引用的每个 upstream 至少还有一个可用后端,否则 503 并点名)
- [x] 结构化日志(text/JSON,已在第 2 节)+ 运行时调级别:`GET|PUT /log/level`,级别存在原子里、每条日志读它;自建 logger(`src/logger.rs`)保留 `RUST_LOG` 的「级别 + `target=级别`」指令,启动时定过级别则端点回答 409 而不是静默失效
- [x] 优雅停机:停止接受新连接 → 等待存量请求(超 `grace_period` 强制),停机窗口内继续 flush 缓冲日志

### 6.1 M5 可观测性与本轮复审验证(已执行)

- 单元:`cargo test` 150 项全绿(新增 `logger::tests` 的 `RUST_LOG` 指令解析、`metrics::tests` 的直方图累积与文本渲染、`access::tests` 的 `real_ip_from` 链判定)
- 端到端:`tmp/metrics_check.sh` 55 项、`tmp/m3_check.sh` 238 项、`tmp/acme_check.sh` 40 项、`tmp/m2_check.sh` 134 项、`tmp/cache_check.sh` 77 项、`tmp/watch_check.sh` 25 项全绿
- 端到端:`tmp/ws_check.sh` 43 项全绿。补这条的时候撞到两处「WebSocket 会话在可观测性上是个洞」:
  - 隧道没有响应体,`logging` 里那句「取已写出的非 1xx 响应头」拿不到东西,退回 `ctx.status` = 0 —— 日志写 `status: 0`,而 `StatusClass::of(0)` 是 `err`,于是一条跑了一小时干净关闭的连接在 `/metrics` 上是一次失败请求。改成:没有最终响应但这次会话完成了协议切换(`was_upgraded()`),状态就是 101,并新增 `status_class="upgrade"`(101 既不是 2xx 也不是错误)
  - 加第六个类的时候 `SiteMetrics::requests` 还是 `[AtomicU64; 5]`,`StatusClass::index()` 又用 `unwrap_or(4)` 兜底,于是 `upgrade` 那次 `fetch_add` 越界 —— 单元测试没碰它(没有测试往新类上记数),`metrics_check` 也没碰(它不产生 101),是 `ws_check` 抓到的:`/metrics` 抓取直接 panic,admin 服务整个下线。数组改成按 `CLASSES.len()` 定长,并补了「每个类都有槽位且标签如声明」的断言
- 只能在 Linux 跑的两条(fd 继承与基准)见 6.2
- `cargo clippy --all-targets -- -D warnings` 与 `rustfmt --edition 2024 --check src/*.rs` 干净
- 本轮复审修掉并复验的四件事,每件都带上了能挡住回归的断言:
  - `PUT /sites/{name}` 与 `PUT /upstreams/{name}/servers` 改 fragment 时没拿写锁,与 `SIGHUP` 并发会读半个文件、也会把 reload 刚写的东西盖掉 → 与入口路径共用 `apply_inner` 那把锁。新增 12 项:站点定义在 fragment 里(fixture `tmp/m3.d/10-site.yaml`)时读/写点名那个文件、入口文件不动、被拒的 fragment 编辑原文放回、六轮「写入与 `SIGHUP` 同时打」之后文件仍解析且只有一份定义
  - `If-Match` 只比版本号,磁盘上有一次没应用的手工改动时写入会静默删掉它 → 版本号之后比文件指纹,变了就 412 并说明怎么办(新增 2 项)
  - 原子写用 `rename` 覆盖,把 `0600` 洗成 `0644`、把符号链接甩断 → 穿过链接写目标并保留 mode/owner(新增 5 项)
  - `PUT /upstreams/{name}/servers` 只替换换行写的 flow 序列的首行,剩下的 `]` 与地址留在原地把文件弄成解析不了 → 替换整个值(新增 4 项,fixture 里加了 `flowed` 这个 upstream)
- 之后在 M5 复验里撞到的一个竞态(`tmp/watch_check.sh` 16 → 25):watcher 的「文件变了没」这一步不在应用锁里,所以它可能先看一次、再去排队,而排在它前面的正是一笔**被拒掉的** API 写入 —— 那笔写入已经把原文写回去了,只是还没来得及把「文件已看过」重新对齐。watcher 拿到锁后照旧应用,于是版本 +1、审计多一行、回滚槽多一格,而配置一个字没变,每个客户端的 `ETag` 也白换一个。两处一起改:watcher 改走 `apply_watched`(拿到锁之后再判一次,没变就什么都不做),`apply_file_edit` 把「写 → 应用 → 被拒就还原并重新对齐」收成一个临界区。`watch_check` 里那五轮被拒写入就是照着这个窗口打的
- 之后补的第 3 节遗留三项(`tmp/m3_check.sh` 134 → 163):
  - `server.admin.tokens` 每项一个 `role`:`viewer` 读 `/status`、`/metrics` 都是 200,`PUT /config` 是 403 且回答点名角色、版本不动;`role` 省略就是 `admin`(fixture 里那个 `ci-deploy` 就是这么写的);没配/没带 token 都是 401
  - 审计的 `actor` 在调用方不带 `X-Orbweb-Actor` 时取凭据的 `name`,共用一个 CI token 也分得清哪次是谁
  - `server.admin.allow`:省略就是只允许回环,`allow: []` 单独起一个实例验(所有 API 403、`/healthz` 仍 200、启动日志说明「没有来源地址被允许」);`listen: unix:/path` 也单独起实例验 `0600`、只读凭据同样不能写、第二个进程不抢有人在听的名字、`kill -9` 留下的文件下次启动清掉
  - `check` 侧:`unix:/path` 通过,`unix:` 无路径、`allow` 项不像地址、同一 token 配两遍、`role: editor` 都拒绝

### 6.2 Linux 侧验证(已执行)

容器口径:`rust:1-bookworm` 镜像,`linux/arm64`,10 核,Docker Desktop on macOS。仓库只读挂在 `/src`,`CARGO_TARGET_DIR=/target-linux`,跑的时候脚本与 fixture 复制到容器自己的 `/work`(免得以 root 在仓库里留文件)。两条都要 `nginx`、`apache2-utils`、`python3`。

- **零停机升级**(`tmp/upgrade_check.sh`,23 项,连跑三遍全绿,另在部署机上用真配置跑过一遍):升级期间一条请求都不掉 —— 在途那条(后端睡 2.5s)拿到完整响应,期间每几毫秒一次的短请求全部 200,旧进程退出,`listen:` 里 reload 拒掉的那个新 listener 在新进程上开始监听,冷启动的 `--upgrade` warn 之后自己 bind。
- 跑它的时候撞到一个真 bug,而且是「文档写着一条命令、实际什么都不会发生」那种:pingora 的交接是**旧进程推**fd,而推的条件是收到 `SIGQUIT`(`SIGTERM` 是普通优雅停机,不发 fd)。orbweb 没人发这一枪,于是新进程在 `bootstrap()` 里等几秒拿不到 fd 就退出 1,旧进程压根不知道有人在等 —— 两边各等各的,配置改了、新二进制起了、流量一步没挪。修法:`Server::new` 之后、`bootstrap()` 之前起一个线程,对 `pid_file` 里那个 pid 发 `SIGQUIT`(`src/main.rs:spawn_upgrade_signal`)。四个边界一起处理:
  - pid 是从**我们自己覆盖 pid 文件之前**读的,否则新进程会给自己发 `SIGQUIT`
  - 那个 pid 必须还活着且 `/proc/<pid>/exe` 的名字对得上:pid 会被回收,对着一个复用了同一数字的数据库发 `SIGQUIT` 是拿别人的服务换自己一次重启(单测两条)
  - `--test --upgrade` 不发信号(它是文档里合法的组合,只校验配置),否则一次语法检查就把在跑的代理停了
  - 没有旧进程时 warn 一句然后自己 bind,不再卡在等 fd 上(原先是等 5 秒退出 1,看起来像启动失败)
- **基准**(`tmp/bench_linux.sh`,同一容器里 nginx 1.22.1 与 orbweb release 各起两个口:静态文件 / 反代到同一个 nginx 后端;`ab -n 20000 -c 50`,3 轮取中位;两边都是 2 worker/线程)。第一轮:

| server | job | 连接方式 | RPS | 每请求均值 ms | RSS MiB | 线程 |
| --- | --- | --- | --- | --- | --- | --- |
| nginx | 静态 | 每请求新建 | 40566 | 1.233 | 13.7 | 3 |
| orbweb | 静态 | 每请求新建 | 14405 | 3.482 | 26.1 | 42 |
| nginx | 静态 | keepalive | 179758 | 0.278 | 13.7 | 3 |
| orbweb | 静态 | keepalive | 15176 | 3.309 | 26.6 | 54 |
| nginx | 反代 | 每请求新建 | 47247 | 1.013 | 14.1 | 3 |
| orbweb | 反代 | 每请求新建 | 36337 | 1.376 | 32.6 | 10 |
| nginx | 反代 | keepalive | 53352 | 0.944 | 14.2 | 3 |
| orbweb | 反代 | keepalive | 47052 | 1.067 | 32.7 | 10 |

修完静态路径之后第二轮(同一容器、同一 fixture、同一口径;nginx 那几格是重新测的,没实质变化):

| server | job | 连接方式 | RPS | 每请求均值 ms | RSS MiB | 线程 |
| --- | --- | --- | --- | --- | --- | --- |
| nginx | 静态 | 每请求新建 | 40211 | 1.251 | 13.7 | 3 |
| orbweb | 静态 | 每请求新建 | **45325** | 1.135 | 22.2 | 10 |
| nginx | 静态 | keepalive | 184093 | 0.285 | 13.7 | 3 |
| orbweb | 静态 | keepalive | **73501** | 0.680 | 22.8 | 10 |
| nginx | 反代 | 每请求新建 | 48085 | 1.040 | 14.0 | 3 |
| orbweb | 反代 | 每请求新建 | 36205 | 1.403 | 28.7 | 10 |
| nginx | 反代 | keepalive | 53072 | 1.011 | 14.1 | 3 |
| orbweb | 反代 | keepalive | 46484 | 1.076 | 28.9 | 10 |

- 第一轮读数:**反代路径可用**,比 nginx 低 12–20%,RSS 高(32 MiB vs 14 MiB,线程数一样)。静态那一格是问题:14.4k / 15.2k RPS(新建连接 / keepalive)对 nginx 的 40.6k / 179.8k,而且比 orbweb 自己的反代还慢 —— 反代多绕一整跳网络,静态只多一次 `open`。两条线索都指向 tokio 的阻塞线程池:keepalive 几乎没收益(瓶颈不在建连),而静态那一格进程线程数从 10 涨到 54(反代那一格是 10)。
- 查到底了,而且是三处叠在一起(`strace -c` 对着 2000 个请求数系统调用):`serve_file` 用 `tokio::fs` 的 `open`/`metadata`/`read`,**每个调用各自排一次阻塞池**并各要一次唤醒(futex 占系统调用时间的 93%,18 次/请求);`StaticSite::decide` 每请求把基目录 `canonicalize` 一遍(逐段 `readlinkat`,一棵没有软链接的树全是 ENOENT,连同候选路径的 canonicalize 共 10 次/请求);包含性检查还多花一次 `statx`。
- 改法:`src/proxy.rs::open_static` 把 open + 取 metadata + 读**合成一次**,而且不超过一块(64 KiB)的文件干脆**就在 worker 上读**,不进阻塞池(nginx 默认也是在 worker 上同步 `pread`;更大的文件仍从阻塞池分块流出去,慢设备不会为一个下载按住 worker)。基目录的 canonical 形式解析一次留下,被它拒掉的查找换新解析的结果再试一次才判 404(部署软链接换向不用 reload)。
- 第二轮读数:静态 **45.3k / 73.5k**(nginx 40.2k / 184.1k),静态 RSS 从 26.1 降到 22.2 MiB,线程数从 42/54 降到 10。新建连接那格已经反超 nginx,keepalive 那格还差 2.5 倍,剩下的在每请求 2 次 `epoll_ctl` 与 3–4 次 futex 唤醒上,以及用户态拷贝而不是 `sendfile`。反代那一格没动(36.2k / 46.5k,nginx 48.1k / 53.1k),RSS 仍是它的 2 倍。
- 第三轮(`tmp/proxy_profile.sh`,反代专用:同一个 nginx 后端、两个 orbweb 口(`proxy_headers` 开/关)、`/proc` 在跑前跑后各读一次)。先立住一件事:**on-cpu 时间已经和 nginx 齐平**(每 2000 请求 72–74 ms 对 78 ms),而 keepalive 吞吐还低 4.7% —— 所以差的不是算了多少,是每次分配付了多少钱。把 `proxy_headers: false` 一开,差距从 12% 掉到 0.7%,线索落在三个 `X-Forwarded-*` 头上。
- 落到代码上不是格式化贵,是 pingora 的保形 header map:`insert_header` 每给一个名字就要 `Bytes` + `HeaderName` 各分配一次,再往 case map 里插一遍,一个反代请求十几块小分配;而系统分配器把这些活压在 worker 线程共享的锁上。换 mimalloc(每线程自由列表,这个尺寸不加锁),同一份二进制同一 fixture:keepalive **51.2k → 55.4k**(nginx 56.7k),新建连接 37.9k → 40.6k。代价是常驻内存:启动 17.6 → 31.6 MiB,压完 29.1 → 41.1 MiB,而且不还(2 秒静置后一模一样)。
- 试过把这笔内存买回来:`mi_option_purge_delay = 0`(页一空就还给内核)拿回 3.5 MiB,看着是白赚,但 4 worker 下 P99 从 1.08 ms 变成 **29.78 ms**(P50 没动)—— 还不回去的页要被重新 fault。所以两个选项都没留,分配器保持默认,内存按实数记;`mi_option_allow_large_os_pages = 0` 收益在噪声里,一并删掉,不留没人能复现的魔数。
- 「同 worker 数」不等于「同容量」,这一轮把它测穿了。两边一起加 worker(机器 10 核),`ab` 中位:

| worker/线程 | nginx 新建 | orbweb 新建 | nginx keepalive | orbweb keepalive | RSS nginx | RSS orbweb |
| --- | --- | --- | --- | --- | --- | --- |
| 2 | 49.4k | 35.7k | 55.5k | 54.4k | 14.1 | 37.6 |
| 4 | 37.6k | 46.1k | 106.3k | 79.3k | 26.2 | 41.1 |
| 8 | 27.2k | 42.0k | 104.8k | 96.8k | 50.8 | 51.3 |

- 读法:orbweb 的 accept 路径每个 worker 比 nginx 弱(2 worker 新建连接低 28%),但 nginx 多加 worker 是**倒贴**的(49.4k → 37.6k → 27.2k,共享 listen socket 的惊群;每个 worker 还是一个进程,RSS 14 → 51 MiB),4 个 worker 起新建连接就反超,8 个 worker 时两边内存已经一样。keepalive 那格 orbweb 随 worker 数一直涨(54 → 79 → 97k),nginx 涨得更快(55 → 106k),这一格始终低 8–25%。
- 延迟终于有百分位了:容器里本来就有 `wrk`(前两轮记的「本机没有」是错的)。`wrk -t4 -c 50 -d 5s` keepalive,2 worker:nginx 48.2k,P50 0.97ms / P99 1.26ms;orbweb 45.6k,1.04ms / 1.66ms(关掉 X-F 47.6k,1.00ms / 1.59ms)。4 worker:nginx 85.1k,555us / 720us;orbweb 71.4k,663us / 1.08ms。P99 更低这条**没达成**。
- 内存这一格说清楚:2 worker 时 orbweb 31.6 MiB(启动)对 nginx 13.4 MiB,不是「显著更小」。拆开看(`/proc/PID/smaps`):二进制自身映射 9.6 MiB(Rust 二进制的 text 段,pingora + axum + 内嵌页面)、线程栈与运行期 10 MiB(10 个线程)、mimalloc 缓存 10 MiB。nginx 那 13.4 MiB 是三个进程共享同一份 text 的合计。
- 口径的诚实边界:容器在笔记本上,负载生成器也在同一个容器里;`ab` 是每请求一次 HTTP 往返的老工具,百分位表只有 1ms 分辨率(所以吞吐表里只有均值毫秒,百分位另用 `wrk` 量),`hey` 仍未用。第三轮起脚本会拒绝在「上一轮没死干净」的容器里读数(pingora 的 worker 活得比 shell 起的那个 pid 久,不清理就是把前几轮的 RSS 加进来),吞吐取三轮中位(单轮能摆 15%)。这组数字能用来发现回归,不能用来宣称「比 nginx 快多少」。
- 第四轮(同一容器、同一 fixture,`tmp/bench_linux.sh`;静态 keepalive 那一格又单独用 `ROUNDS=5` 复测两次):静态 keepalive **66.9k → 97.8k**(96.1k / 99.3k 两次复测中位;nginx 这几轮 170.0k–185.0k),静态新建连接 44.2k(nginx 41.1k),反代两格没动(38.6k / 51.5k,RSS 36.9 MiB 不变)。
  - `strace -f -c` 数 20000 个 keepalive 请求:每请求 **7 次 `readlinkat`(140000 次全部 `ENOENT`)+ 3 次 `statx`** —— `staticfile::inside` 把候选路径一段一段 `readlinkat` 到底,目录请求还要为每个 `index` 候选再来一遍,而同一个 `index.html` 一秒可以被问六万次。
  - 改法一:`StaticSite::decide` 的解析结果进一张 1 秒过期的表(`staticfile::TtlTable`,键是解码后的请求路径)。不落上的解析不进表 → 新建的文件立刻看得见;每个请求仍然自己 `open` + `fstat` → 内容改了、文件被删都立刻跟着变;留窗口的只有软链接换向与改名,最多 1 秒(nginx 的 `open_file_cache` 是同一笔交易,默认 60s)。`readlinkat` 从 140000 次降到 77 次,`statx` 从每请求 3 次降到 1 次(那一次是 `open_static` 要的 `fstat`)。66.9k → 92.4k。
  - 改法二:`ETag`、`Last-Modified`、`Content-Length` 是 `(大小, mtime)` 的纯函数,`Content-Type` 是扩展名的纯函数,每次请求重新格式化一遍(`chrono` 排一次日期 + 三次 `format!` + 一次 mime 查表)是白做的钱 → 按解析出来的路径缓存排好版的四个值(`HeaderTemplate`),用之前先跟这一次 `fstat` 的 meta 比,对不上就重排,所以校验符永远跟着文件走(单测把这条钉住)。92.4k → 96–99k。
  - 顺手:整份文件都在一块里的那些请求不再造 `tokio::fs::File`(用不上的注册),body 从 `Bytes::from(head)` 切片而来,不再拷一份。
  - 现在两边的每请求系统调用一样多(`recvfrom`/`openat`/`fstat`/`read`/`sendto`×2 + 每连接一次 `accept`),`epoll_ctl` 0.005 次/请求、`futex` 0.002 次/请求 —— **第三轮记的「每请求 2 次 `epoll_ctl` 与 3–4 次 `futex` 唤醒」到第四轮已经不成立**,按实数改掉。多出来的那一次 `sendto` 是 pingora 把 header 与 body 分两次写(h1 没有 nginx `tcp_nopush` 的合并),要合得改 pingora 的写路径;再往下的差距是 pingora 每请求建 session 与解析的用户态时间。

- 第五轮(同一容器、同一 fixture;`tmp/bench_linux.sh` 两处扩:多一格 `staticfc`(orbweb 自己开 `server.file_cache`,单起一个进程,nginx 没有对应行 —— 这一格比的是 orbweb 对自己),百分位列改由 `hey -z 3s -c 50` 量(`ab` 的百分位表是整毫秒,这个速度下全是 1 ms)。`ROUNDS=3` 取中位:

| server | 格子 | 连接 | RPS | 均值 ms/req | hey P50/P95/P99 ms | RSS MiB | 线程 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| nginx | 静态 | 新建 | 40 620 | 1.231 | 0.5 / 1 / 1.6 | 14.0 | 3 |
| orbweb | 静态 | 新建 | 44 981 | 1.132 | 1 / 1.5 / 2.1 | 43.5 | 12 |
| nginx | 静态 | keepalive | 175 425 | 0.285 | 0.2 / 0.5 / 0.8 | 14.0 | 3 |
| orbweb | 静态 | keepalive | 95 092 | 0.533 | 0.6 / 1 / 1.2 | 43.7 | 12 |
| orbweb | 静态 + `file_cache` | 新建 | 47 659 | 1.049 | 0.9 / 1.3 / 1.8 | 28.9 | 7 |
| orbweb | 静态 + `file_cache` | keepalive | 122 088 | 0.410 | 0.5 / 0.8 / 1 | 28.8 | 7 |
| nginx | 带日志 | 新建 | 40 802 | 1.225 | 0.4 / 1 / 1.7 | 14.0 | 3 |
| orbweb | 带日志 | 新建 | 44 587 | 1.121 | 1.1 / 1.6 / 2.1 | 28.4 | 7 |
| nginx | 带日志 | keepalive | 202 782 | 0.247 | 0.2 / 0.4 / 0.6 | 14.4 | 3 |
| orbweb | 带日志 | keepalive | 84 403 | 0.592 | 0.7 / 1.1 / 1.3 | 29.7 | 7 |
| nginx | 缓存 | 新建 | 2 834 | 17.645 | 0.2 / 0.2 / 0.3 | 14.9 | 3 |
| orbweb | 缓存 | 新建 | 38 551 | 1.334 | 1.5 / 2.2 / 2.6 | 48.2 | 12 |
| nginx | 缓存 | keepalive | 3 292 | 15.190 | 0.1 / 0.1 / 0.2 | 15.1 | 3 |
| orbweb | 缓存 | keepalive | 48 144 | 1.017 | 1.2 / 1.7 / 2 | 47.1 | 12 |
| nginx | 反代 | 新建 | 42 282 | 1.182 | 0.6 / 0.9 / 1.6 | 15.0 | 3 |
| orbweb | 反代 | 新建 | 38 842 | 1.287 | 1.5 / 2.2 / 2.6 | 53.8 | 12 |
| nginx | 反代 | keepalive | 138 323 | 0.361 | 0.4 / 0.6 / 0.8 | 15.1 | 3 |
| orbweb | 反代 | keepalive | 50 119 | 1.030 | 1.1 / 1.6 / 1.8 | 49.5 | 12 |

  - `file_cache` 那一格就是 6.18 那笔钱在正式夹具上的读数:静态 keepalive **95 092 → 122 088(+28%)**,新建连接 44 981 → 47 659(+6%),P50 0.6 → 0.5 ms、P95 1.0 → 0.8 ms。6.18 的一次性脚本量的是每请求 CPU(18.0 → 14.5 µs,+29%),这一格量的是吞吐,同一个改动两条口径,数对得上。
  - RSS 那两行**不可比**:`orbweb.yaml` 那个进程同时服务静态/缓存/反代三格(带着响应缓存与 upstream pools),`static-fc` 进程只服务静态一格。这一格要说的是「同一份文件开不开字节缓存」,不是「省了 15 MiB」。
  - `hey` 与 `ab` 是两个口径,别对撞:`hey` 量的是请求写出去到收到响应头,不含建连;`ab` 的 `Time per request` 是「总时间 ÷ 请求数」,新建连接那几行里含建连。所以静态新建行的 `ab` 均值 1.13 ms 与 `hey` 的 P50 1 ms 只是碰巧接近。最刺眼的是 nginx 缓存那一格:`ab` 说 15–17 ms/req,`hey` 说 P50 0.1–0.2 ms,差两个数量级,这一格两边本来就不是同一层东西(nginx 的 `proxy_cache` 对 orbweb 的响应缓存),没去查为什么 —— 表里同时留两列就是为了让这种不一致看得见。`hey -q` 在 0.1.4 里是 QPS 限流而不是安静,照抄旧笔记会把整次跑量变成一次参数错误。
  - `hey` 的吞吐不进表(窗口制,与 `ab` 的请求数制不同口径)。
- 真机那一轮还没跑(要点头:打流会把生产机的 4 核打满几分钟)。2026-12-26 只读探过 部署机,没动它:
  - 部署机 = Linux 6.8.0-138 x86_64、**4 核**、内存 7.9 GiB(可用 7.2)、磁盘剩 35 G、uptime 121 天、探时 load 0.00;`nginx` 装着(`/usr/sbin/nginx`),`python3` 装着;`ab` 与 `hey` 没装,但仓库里都有(`apache2-utils 2.4.58-1ubuntu8.21`、`hey 0.1.4-2ubuntu0.24.04.3` —— 与容器里那个 0.1.4 同版本,口径不会变);出站 HTTPS 通;`18380-18399` 全空;源码在 `/root/orbweb-src`(里面有个 `adb1f6f` 的 release 产物),线上跑 `/usr/local/bin/orbweb`。
  - 所以缺的只有 `apt-get install -y apache2-utils hey`。`bench_linux.sh` 自己起 nginx(`nginx -c <生成的 conf>`,自己的 pid/error_log/cache 目录,全在 1838x),不碰线上那个 unit,也不碰 :80/:443。
  - 顺序:先部署(流程见 6.3/6.8),再用**部署产物**当 `BIN` 跑量 —— 一次构建两用;否则量的是旧代码,还得在部署机上多编一遍(热缓存 3m36s)。
  - 这一轮要回答的不是「复现容器里的数」:部署机只有 4 核、负载生成器同机、脚本给每台服务器 2 线程,与 10 核容器的第五轮不可比。它要回答的是「与 nginx 的差距在小机器上是什么样」,以及静态 keepalive 那一格在真机上还剩多少。
  - 代价:8 格 × 3 轮 × `ab -n 20000 -c 50` 约 3-4 分钟把 4 核打满。
  - **2026-12-26 定了:这一轮先不跑,部署机也先不部署**(本地 `main` 领先线上二进制 `adb1f6f` 二十多个提交,先攒着)。同时定了 **下次部署时在部署机上开 `server.file_cache`** —— 它要新二进制(键是 `e8759d8` 才有的,线上 `adb1f6f` 不认),所以这一条与部署绑在一起,不是现在能改的线上配置。`server.cache.dir` 不开。
- 第六轮(2026-12-26,同一容器、同一夹具、HEAD 的新二进制;`tmp/bench_linux.sh` 两处扩:多一格 `cachedisk`(orbweb 自己开 `server.cache.dir`,与 `cache` 格同预算同上游同对象,nginx 没有对应行),并加 `JOBS=` 只跑其中几格):
  - **B1-B4 没有引入吞吐回退**:18 格与第五轮同量级,方向全为正(+0.1% 到 +7.2%)。最该看的是 `cache` 格 —— B4 把存储换成 `Store` trait object,动的就是这条命中路径:keepalive 48 144 → 51 616(**+7.2%**),那层间接没有可测代价。
  - `cachedisk` 与 `cache` 同轮对比:keepalive 52 110 → 49 877(**−4.3%**),新建 39 015 → 38 860(−0.4%),hey 百分位两行一样(1.1 / 1.7 / 1.9 对 1.1 / 1.7 / 2),`failed` 0。**这一格不能说「慢 4%」**:同一格三次独立跑是 48 144 / 51 616 / 52 110,轮间散布本身 ±8%,−4.3% 落在散布里。能说的是「命中改由文件回答,在这个夹具上量不出代价」—— 夹具是 4 KiB 的同一个对象、页缓存全热,真带上冷文件与更大对象才会拉开。
  - 落盘核对:`$RUN/cache-disk/a0/a0c535f9d902b7a03c2965e190f5b5c6-cbf29ce484222325` —— 分片目录取键的前两字节,文件名带 tag 的哈希,与设计一致。
  - RSS 那两行仍不可比:`cachedisk` 进程只挂一个站点,`cache` 那行的进程同时服务静态/缓存/反代三格(脚本里这条注释也写了)。

- 第七轮(2026-12-26 13:08-13:16,**第一次在真机**:部署机,`Linux 6.8.0-138-generic`,4 核 Intel Xeon E5-2697 v4 @ 2.30GHz,nginx 1.24.0 (Ubuntu),`ab -n 20000 -c 50` 取三轮中位,百分位取 `hey -z 3s -c 50`(apt 装的 `hey`;`ab` 那张表把百分位整到毫秒,脚本自己就写了这句)。**`BIN=/usr/local/bin/orbweb` —— 量的就是线上在跑的那个二进制**,而且**线上真流量在场**。整轮 7m30s,load 峰值 2.23(4 核),22 行 `failed` 全 0;打流期间线上没有新增 ERROR/WARN、没有 5xx,`status_class="err"` 还是部署前那 1 条。

  | server | job | connections | RPS (median of 3) | mean ms/req | P99 ms | hey P50/P95/P99 ms | RSS MiB | threads |
  | --- | --- | --- | --- | --- | --- | --- | --- | --- |
  | nginx | static | one per request | 5922 | 8.901 | 31 | 6.6 22.5 37.1 | 17.8 | 3 |
  | orbweb | static | one per request | 4903 | 10.198 | 43 | 6.7 18.3 30.1 | 41.8 | 12 |
  | nginx | static | keepalive | 37 764 | 1.621 | 13 | 1.8 9.6 21.7 | 17.8 | 3 |
  | orbweb | static | keepalive | 15 386 | 3.250 | 16 | 3.1 10.4 16.8 | 41.2 | 12 |
  | orbweb | staticfc | one per request | 6472 | 6.659 | 17 | 6.6 17.6 25.8 | 29.0 | 7 |
  | orbweb | staticfc | keepalive | 29 563 | 1.691 | 5 | 2.8 9.1 15 | 29.1 | 7 |
  | orbweb | cachedisk | one per request | 2361 | 22.086 | 72 | 18.9 43 54.9 | 37.2 | 8 |
  | orbweb | cachedisk | keepalive | 4113 | 12.116 | 41 | 8.7 24.9 39.4 | 36.1 | 8 |
  | nginx | logged | one per request | 5078 | 9.507 | 40 | 8.5 26.6 39.4 | 18.4 | 3 |
  | orbweb | logged | one per request | 4386 | 11.400 | 41 | 9.4 27.1 39.7 | 30.3 | 7 |
  | nginx | logged | keepalive | 19 559 | 2.284 | 17 | 2.4 11.1 19.4 | 18.4 | 3 |
  | orbweb | logged | keepalive | 13 164 | 3.798 | 16 | 3.4 12.7 22.4 | 30.2 | 7 |
  | nginx | cache | one per request | 927 | 53.931 | 2003 | 1 7.9 5019.2 | 19.2 | 3 |
  | orbweb | cache | one per request | 3420 | 13.700 | 41 | 17.1 48.6 81.6 | 47.9 | 12 |
  | nginx | cache | keepalive | 1247 | 40.101 | 12 | 0.6 4.8 5016.5 | 19.3 | 3 |
  | orbweb | cache | keepalive | 5938 | 6.680 | 23 | 8.2 19.9 30.2 | 45.7 | 12 |
  | nginx | proxy | one per request | 4807 | 11.108 | 46 | 7 22.5 34 | 19.4 | 3 |
  | orbweb | proxy | one per request | 3286 | 15.216 | 44 | 12.8 30.4 46.6 | 54.3 | 12 |
  | nginx | proxy | keepalive | 11 546 | 5.818 | 34 | 5.7 24.6 37.1 | 19.4 | 3 |
  | orbweb | proxy | keepalive | 6406 | 9.002 | 35 | 6.9 19.7 32.6 | 53.3 | 12 |

  - **这一轮把「不低于 nginx」这条问倒了**:容器里反超的那几格换到 4 核真机全翻成落后 —— 静态 keepalive 37 764 对 15 386(**−59.3%**)、静态新建 5 922 对 4 903(−17.2%)、带日志 keepalive 19 559 对 13 164(−32.7%)、反代 keepalive 11 546 对 6 406(−44.5%)、带日志新建 −13.6%、反代新建 −31.6%。同一份二进制、同一套夹具,换台机子结论翻面:**容器那六轮只证明「没有回退」,不能当「不低于 nginx」的凭据**。
  - **缓存两格还是赢,而且赢得更多**:keepalive 1247 对 5938(**4.76×**)、新建 927 对 3420(3.69×)。nginx 那两行是双峰 —— hey P50 只有 0.6 / 1 ms,P99 却是 5016 / 5019 ms,`proxy_cache_lock` 的味道:等锁的那批把尾巴拉到五秒。
  - **「P99 更低」在真机上是半条**:hey 的 P99 静态 keepalive 16.8 对 21.7、静态新建 30.1 对 37.1、反代 keepalive 32.6 对 37.1 是 orbweb 低;带日志两格(22.4 对 19.4、39.7 对 39.4)与反代新建(46.6 对 34)是 nginx 低。ab 那一列会与 hey 翻向(静态 keepalive 13 对 16 是 nginx 低),因为它含建连排队又整毫秒 —— 脚本自己就以 hey 为准。
  - **`cachedisk` 对 `cache`(同一台机、同一格、只换存储)**:新建 3420 → 2361(**−31.0%**)、keepalive 5938 → 4113(**−30.7%**)。容器里同一对比只有 −4.3%(那台机器页缓存全热,读那个文件基本不要钱)。**磁盘后端在真机的盘上贵一个数量级不止**,docs/04 那句「开不开看不出来」已按机器分开写。
  - **`staticfc` 对 `static`**:新建 4903 → 6472(+32.0%)、keepalive 15 386 → 29 563(+92.1%)。**这是上界,不是净收益**:`staticfc` 那个进程只挂一个站点(7 线程 / 29.0 MiB),`static` 那行的进程同时服务静态/缓存/反代三格(12 线程 / 41.8 MiB),形状不同,容器轮里也是同一不对称。
  - 内存这条仍不达成:nginx 17.8-19.4 MiB / 3 线程,orbweb 29.0-54.3 MiB / 7-12 线程。
  - 两个坑,都是「在真机跑」带出来的:① 放在 `/root/bench` 下时 nginx 的 worker(`www-data`)进不去 0700 的 `/root`,静态夹具拿到 162 字节的 404,脚本开头那句字节数自检直接红(`bench_linux: 127.0.0.1:18380 served 162 bytes and 127.0.0.1:18381 served 4688`),换到 `/var/tmp/bench` 并 `chmod -R a+rX` 才对;② `rsync tmp/` 会卡在 `tmp/web/unreadable.txt`(那是个 000 模式的权限夹具),要么 `--exclude` 它。检查产物留在部署机 `/var/tmp/bench/`(脚本、夹具、`run/*.ab` 原始输出、`bench.out`)。

### 6.3 真机部署验证:部署机(顶替 nginx,已执行)

环境:Ubuntu 24.04.4,4 核 / 7.8G,域名在 Cloudflare 后面;原来跑 nginx 1.24.0 + certbot,四个站点(两个纯静态、两个「SPA + 反代」,其中一个带 WebSocket 路径)。node 从发行版的 18.19.1 换到 NodeSource 22.24.0(`web/engines.node >=22.22.0` 在 18 上装都装不上),`pnpm install --frozen-lockfile && pnpm build` 出 `web/dist`,`cargo build --release` 7m26s。切换就是 `systemctl stop nginx` → `orbweb run --test` → `systemctl start orbweb`,配置逐条翻译自 `sites-enabled/{book,manju,rust_ws}`,certbot 的四张证拷成副本预置进 ACME 目录。

验过的(全部对着 127.0.0.1 用 `--resolve` 打真域名,公网侧再经 Cloudflare 复核一遍):

- 80→443:四个域名 301 且保住 path+query;未知 Host 在两个 listener 上都是 404
- SNI 逐名选证:四个名字各自拿到自己的证(预置的四张被 `restore()` 装回仓库,`4 issued certificate(s) restored`)
- 静态:200 / 目录无斜杠 301 / 404 / `If-None-Match`→304 / `Range`→206 带正确 `Content-Range` / HEAD 200 / POST 405
- 反代:`/v1/health/live` 200、`/api/user/create` 405、`/v1/licenses/status` 400,与直连后端逐字一致;访问日志的 `upstream=`/`backend=`/`location=` 都对
- SPA 深链 200(`fallback: /index.html`,原先是「无点号路径 rewrite 到入口文件」的近似,已切过去:两个 dist 的深链与 `/` 同一张 `ETag`,真实 hash 资源仍是自己的类型,`/v1/`、`/api/` 前缀不被回落吞掉),缺掉的资源现在拿外壳(与 nginx `try_files` 同一条代价)
- 整站跳转并成一个站点:`book`/`manju`/`rust-ws` 同时挂 `web`+`web-tls` 加 `redirect_https: true`,`auto_tls` 跟着搬进内容站点,三个 `*-http` 站点删掉;`rust-doc` 仍拆两套(apex `rust-doc.com` 在 `server_names` 里却没有 A 记录,并进同一张 order 会整单作废)。四个域名 http 一律 301 且保住 path+query、https 200,明文口的 `/.well-known/acme-challenge/probe` 还是 404 而不是被 301 挡掉,`auto_tls` 计划仍是 5 个站点、5 张证从仓库装回来,没有触发新订单
- ACME 生产签发 + 热替换;`/.well-known/acme-challenge/*` 在 80 上被内部 handler 接住(404 而不是被整站 301 挡掉)
- 热加载 `configuration 2 applied, 5 site(s)`;Admin API 与 `/ui/` 正常

发现的:

| 发现 | 修法 | 复验 |
| --- | --- | --- |
| `tmp/acme_check.sh` 里那条「点名那个验证不了的名字」其实是随机的:这个版本的 pebble-challtestsrv 没有 `/set-hosts`(curl 只拿到 404,不报错),把默认地址清空之后**两个**名字都解析不到,pebble 报哪个看谁先跑完。按名字给地址要用 `/add-a`+`/add-aaaa`(字段是 `addresses` 数组),撤掉用 `/clear-a`+`/clear-aaaa` | 钉住 `acme.test` 的地址、只让 `www.acme.test` 没有记录,断言从此只可能因为「没点名」而红 | 连跑四轮都 PASS;上一轮红的时候消息里确实是 `acme.test` 的 URL |
| pebble 的 tls-alpn-01 验证器优先用它拿到的 AAAA,只绑 `127.0.0.1:8443` 的站点会得到 `Failed to connect to [::1]:8443`(urn `unauthorized`),和「服务端没答对」长得一模一样 | 夹具再加一个 `[::1]:8443` 的 TLS listener(与 HTTP-01 那边加 `web6` 同一个理由) | 加上之后同一个 order 几秒内签成 |
| 照 `deploy/orbweb.service` 原样装,每一次 reload 都被拒:`cannot write /etc/orbweb/orbweb.probe: Read-only file system`,而 `orbweb reload` 照样退 0 | 配置目录进 `ReadWritePaths`(仓库 unit 已改),目录 `0775 root:orbweb`、入口文件 `0640 root:orbweb`;文档写清 probe 与退出码的坑。**代码侧收口**:`check` 与启动 warn `<入口文件>: cannot be written (…)`(`config.rs::write_probe_error`,建一个文件再删 —— `Permissions::readonly()` 看不出只读挂载与属主不对),`orbweb reload` 发信号之前自己先试写一次,写不进去直接退 1,不再"退 0 但没应用" | `orbweb reload` 之后 error log 出现 `listener web: configuration 2 applied, 5 site(s)` |
| `ProtectHome=true` 下三个静态站点全 404(`root` 在 `/home` 下),`check` 与启动日志一声不响 | unit 改 `ProtectHome=read-only`(仓库 unit 已改)。**代码侧收口**:`check` 与启动对每个静态 `root`/`alias` 做一次 `metadata`,打不开就 warn `site … location #N: <路径> cannot be read (…) / is not a directory, every request here will 404`,路径在 `/home` 下时补一句 `ProtectHome=true` 的提示;是 warn 不是 error —— 部署还没落文件是合法状态 | 四个域名 `GET /` 全 200 |
| 把没有 A 记录的 apex 放进 `auto_tls` 站点,整张 order 判 `Invalid`,同单里能验证的 www 也签不下来 | 从领证站点的 `server_names` 摘掉它(443 的内容站点保留),文档写明 order 是原子的。**代码侧收口**:order 判负之后逐个 authorization 再问一次(`acme.rs::refused_names`),把 CA 认为验证不了的名字连它给的原因一起写进失败回答与 `GET /certs` 的 `pending.error`,不再只有 `status Invalid` | 摘掉之后同一站点立刻签成 |
| 站点同时挂明文与 TLS listener 时,`rewrite` 到 `https://$host$request_uri` 在 443 上自己跳自己 | 80 一套跳转站点、443 一套内容站点,`auto_tls` 挂在明文那套(它要求领证站点必须有明文 listener) | 80 上 301、443 上 200,同一 URL 不循环 |
| `systemctl stop nginx` 不等于 disable:nginx 单元还是 `enabled`,一重启就回来抢 80/443 | `systemctl disable nginx` | `systemctl is-enabled nginx` → `disabled` |
| WebSocket 隧道在真机上拿不到 101:后端 `/api/room/join/<token>` 恒 401,直连后端 9080 也一样,nginx 历史 access.log 里这条路径从来没有一条 101 | 不是代理的问题,记为「未能在真机验」;隧道行为仍由 `tmp/ws_check.sh`(43 项)覆盖 | orbweb 侧与直连后端的响应逐字一致,日志 `location=/api/room/ upstream=rust-ws-room backend=127.0.0.1:9080` |
| 第二次交接(01:26 与 01:40)新进程一声 `--upgrade: /run/orbweb/orbweb.pid holds no running orbweb` 就去冷 bind,撞上还没排空的旧进程,重试到上限之后 proxy 线程 panic,只剩一个管理口 —— 部署机上的 unit 比仓库多一行 `RuntimeDirectory=orbweb`,systemd 在 stop 时把整个 `/run/orbweb` 删掉,而 pid 文件与 `upgrade_sock` 就在那儿 | 机器上的 unit 删掉那一行(仓库 unit 本来就没有,`deploy/orbweb.service` 现在写明别加;`write_pid_file` 自己建目录) | 去掉之后 01:43 的交接一次成功:`upgrading from pid 2995420` → 旧进程退出 → 同一个 pid 同时持有 80/443/8088,`systemctl is-active orbweb` = active |
| 第一次在生产上做 fd 交接(01:25,`orbweb run --upgrade`):80/443 平滑接走、公网四个域名不断,但新进程 `admin: cannot bind 127.0.0.1:8088: Address already in use` 之后一声不响 —— 管理口是 axum 绑的,不在 pingora 的 fd 交接名单里,而旧进程要排空到 `grace_period` 结束才松手,新进程一次 bind 失败就放弃了整个进程寿命 | `admin::bind_waiting`:等 `server.grace_period` + 5s(先打一行 warn 说明在等谁),等不到才 error 放弃。`tmp/upgrade_check.sh` 加两条断言(交接前管理口应答、交接之后仍应答),fixture 里补 `server.admin`。另外记下收尾的坑:手工 `--upgrade` 起来的进程不归 unit 管,要再走一次带 `--upgrade` 的临时 drop-in 交接才能把主进程收回 systemd,见 [05-operations.md](docs/05-operations.md) | 部署机上 `upgrade_check` 23/23 全绿,同一脚本拿交接前那个二进制跑正好红在「管理口 came over」(`want 200, got 000`) |
| 照 docs/05 的三步交接走完,`MainPID` = pid 文件、80/443 都在新进程上,十几秒之后服务却自己退了(04:13) | 最后那步 `kill -QUIT "$(cat /run/orbweb/orbweb.pid)"` 打中的是新进程:`--upgrade` 起来的那个进程自己已经发过 QUIT(`SIGQUIT sent to pid 3030913`),而且一启动就把 pid 文件写成了自己的。文档去掉这一步 | 04:14:57 手工 restart 之后端口回来;按改过的顺序(不再补枪)交接,`pgrep -a orbweb` 只剩 unit 那一个。见 [docs/05-operations.md](docs/05-operations.md) 的五个坑 |

与 nginx 的口径差(能力差,不是 bug,已逐条写进文档):
与 nginx 的口径差(能力差,不是 bug,已逐条写进文档):`try_files` 只有 SPA 那一格(`fallback: /index.html`,缺掉的文件也拿外壳;资源想 404 就单独给一条不带 `fallback` 的 location)、scheme 条件只有整站那一格(`redirect_https: true`)、超时只有 upstream 级、不压缩、请求体上限默认不限(nginx 默认 1m)、`.`/`..` 段直接 404、Cloudflare 这类前置代理后面要配 `real_ip_from` 才有真实客户端地址。

待观察:`auto_tls` 的自动续期要等窗口打开(预置进来的那张到期前 30 天)。部署机上的完整记录:`/root/orbweb-deploy-issues.md`。

00:15 用新二进制(658e618)在部署机上复验过一遍,三条都对上了:

- 静态根目录不存在时 `check` 与启动都打 `site backrun location #0: &lt;该目录&gt; cannot be read … ProtectHome=true …`,目录建好之后 warn 消失;同一份配置在旧二进制(971e445)上只有 "configuration is valid"。配置目录 warn 没误报(unit 里 `ReadWritePaths=/etc/orbweb` 在位)。
- 点名:临时把 NXDOMAIN 的 `orbweb-check-7q9k.com` 加进 `backrun-http`,`POST /certs/issue` → 502 `order never became ready (status Invalid): orbweb-check-7q9k.com: API error: DNS problem: NXDOMAIN looking up A …`,pending 里留着同一句话与 `failures: 2`。这条 pebble 演不出(它把原因挂在 order 上,走的是 `poll_ready` 报错那条),只有生产 LE 走 `Ok(Invalid)`。顺带:`.invalid` 结尾的名字 LE 在下单时就拒(`rejectedIdentifier`),要走完验证再判 Invalid 得用真实 TLD 下不存在的域名。
- 摘掉坏名重签:15 秒内 200,`issuer = Let's Encrypt YE2`,SAN `backrun.cn, www.backrun.cn`,notAfter 2027-03-24,`curl https://backrun.cn/`(真校验)拿到静态页,80 上 301 保留路径。这是第一张由 orbweb 自己签、能等到续期窗口的证:2027-02-22 前后自动续。

02:40 修「浏览器拿到别的站点的证书」(现象:Chrome 打开 `https://www.backrun.cn` 报 `net::ERR_CERT_COMMON_NAME_INVALID`,说证书来自 `www.rust-doc.com`;`curl` 与 `openssl s_client` 却都拿对证):

- 根因不是证书发错,是**同一个 acceptor 上两张证在竞争**:`TlsSettings::with_callbacks` 建出的 acceptor 之前还被 `tls.cert/key` 填了一张 RSA 证,`certificate_callback` 又为 SNI 装上 LE 那张 EC 证。openssl 按密钥类型各存一张,握手时按客户端的 `signature_algorithms` 从这些里面挑 —— `openssl s_client` 的默认列表 ECDSA 在前所以看着对,Chrome 的列表偏 RSA 所以拿到错的那张。同一 URL 两种答案,「curl 对浏览器错」「清缓存重开无痕都没用」都是必然的;唯一能一眼看穿的做法是把证书按名字取出来比 SAN,而不是比 `s_client` 的默认输出。
- 修法:acceptor 从此不装任何证书,回调是唯一来源。`SniSelector` 自己持有 listener 的 `tls.cert/key`:无 SNI → 发它;有 SNI 且仓库覆盖 → 发那张;有 SNI 但没覆盖 → **什么都不装**,握手失败 + `sni_unmatched`。判据抽成可测的 `Pick`/`pick()`。启动时每个 TLS listener warn 出「哪些站点名字还没有证书」,`auto_tls` 的名字不 warn(它们在等的就是签发)。
- 复验(本地):`tmp/acme_check.sh` 40 → 47 项(空仓库时 `acme.test` 握手失败、无 SNI 与 `fallback.test` 都拿 `tls.cert`、`-tls1_2` 在空 acceptor 上也能握手、签发后偏向 RSA 的 sigalgs 两个名字都拿到自己的证、未知名签发后仍失败、`sni_unmatched` 计数)、`cargo test` 161 → 162、`tmp/m3_check.sh` 238 项、clippy 与 rustfmt 干净。
- 两条口径记下来:探针的 `-sigalgs` 只给两项(`RSA-PSS+SHA256:ECDSA+SHA256`)会被**客户端自己**拒(alert 40 —— 链里中间证书的签名算法不在允许列表里),所以要比的就给一整套;换证之后浏览器可能仍显示旧证,同一 socket 被复用,得 `chrome://net-internals/#sockets` Flush 或重启浏览器才会重新握手。
- 交接的坑:`systemctl kill -s QUIT orbweb` **不能单独用**。发 QUIT 之前必须已经有一个等 fd 的新进程,否则旧进程重试五次(`Max retry: 5 reached … ENOENT`)就当没事发生,继续排空到退出 —— 而它是干净退出,`Restart=on-failure` 不救,服务直接躺平(02:56 就这么停了一次,80/443 空了 40 秒)。零停机且最后仍归 systemd 管的完整顺序写进了 [docs/05-operations.md](docs/05-operations.md) 的「换二进制的同时不丢 systemd 监管」,03:04-03:05 在部署机上照着走了一遍并核对过:接棒的手工进程要用 `runuser -u orbweb` 起(否则它签的证落进 root 手里)、`--upgrade` 的 drop-in 要等最后一次交接之后再删;走完 `MainPID` = pid 文件 = 3024332,80/443/8088 同一个 pid,`pgrep -a orbweb` 只剩这一个,全程没有请求掉(新进程那行 `admin: 127.0.0.1:8088 is still held … waiting up to 20s` 就是 `bind_waiting` 在真机上第一次真的等到)。
- 启动 warn 的假阳性:`listen web-tls: no certificate for backrun.cn, www.backrun.cn, rust-doc.com` 是在**同一秒**里 `5 issued certificate(s) restored` 之前打的 —— warn 在建 listener 时读仓库,而仓库是 `acme` 服务 `start()` 才填的。修:`restore()` 移进 `Acme::open`(早于建 listener),顺带把判据从「这个站点自己是不是 `auto_tls`」换成「这个名字有没有被某个 `auto_tls` 站点认领」(拆成明文/内容两套站点时,`auto_tls` 挂在明文那半)。修完 部署机上只剩 `rust-doc.com` 那条真话。
- 03:05 在部署机上把「每个配置里的名字都拿自己的证」逐个名字过了一遍(公网打源站,`-sigalgs` 用偏向 RSA 的那一整套):`backrun.cn`/`www.backrun.cn` → `DNS:backrun.cn DNS:www.backrun.cn`,`www.rust-doc.com`/`book.rust-doc.com`/`mj.rust-doc.com`/`ws.rust-doc.com` → 各自那张,六个全 200;`rust-doc.com`(apex,没有 A 记录所以从没签成过)与随手编的 `nope.example` 握手失败 —— 与启动 warn 点名的那份名单一字不差。没有 SNI 的握手仍拿 listener 自己的 `CN=www.rust-doc.com`。新开的 Chromium 里 `https://www.backrun.cn/` 直接渲染出页面,不再报 `ERR_CERT_COMMON_NAME_INVALID`(用户那个 Chrome 之前看到的是复用 socket 上的旧证)。
- pebble 那两条(`the failure names the identifier the CA refused`、`GET /certs keeps the named failure for the next retry`)在本地红过一次,原因是 pebble 的 VA 在 challtestsrv 的 DNS 记录生效之前就去解析 `acme.test`,报的是 `could not resolve URL http://acme.test:8080/…`;整脚本重跑全绿。记为环境竞态,不是代码问题 —— 但脚本可以改成先等 challtestsrv 的名字可解析再进签发段。

05:10 用新二进制(79250eb)在部署机上把管理页在真浏览器里走了一遍,并把 `real_ip_from` 放到了它做出来要解决的那个场景里(CF 挡在前面)。

- 走查(headless Chromium 打 `http://127.0.0.1:8088/ui/`,经 ssh 端口转发):口令登录换到会话 cookie,页头变成 `token·可写` + 退出;概览报 12 站点 / 8 启用 / 2 监听口 / 6 张证与各自剩余天数、3 个 upstream 全绿、缓存 0 B / 64.0 MiB;站点表把「定义在哪个文件」列出来,`backrun.yaml` 与 `xg.yaml` 混排正确,`catchall` 带兜底标;后端页 3/3 可用并列出地址;证书页的 issuer 与 SAN 与 `openssl s_client` 看到的一致;配置页拿到 `/etc/orbweb/orbweb.yaml` 全文可编辑;日志页实时收到真访问行(带 `listener=`/`site=`/`rt=` 那些字段);指标页四张图,三张有曲线(请求速率、P50 1.00ms / P99 1.98ms、5xx 0% + 4xx 6%),缓存那张在无可缓存请求时写「这段时间没有可缓存的请求」而不是画一条 0 —— 空态是对的。
- `real_ip_from` 上真链路:`book`/`mj`/`ws`/`rust-doc.com` 走 Cloudflare,对端永远是 CF 边缘,`book.log` 里改之前全是 `162.158.179.174`、`104.23.168.54` 这类地址;把 CF 的 22 段(取自 `https://api.cloudflare.com/client/v4/ips`)写进 `web` 与 `web-tls` 两个 listener,`PUT /config` 热加载 —— `version` 1 → 2、12 站点不变、进程没换(`listen` 的结构指纹只含 `addr`/`tls` 与条目增删,所以这个字段不需要 `--upgrade`)。之后同一份日志里就是真客户端 `203.0.113.145`;直连的 `backrun.cn` 不在这张表里,照旧按对端记 —— 只裁得动可信对端,说的就是这个。
- 换上新二进制(`eba92b7`)再验一遍静态压缩:`rsync` 源码(排除 `target`/`node_modules`/`tmp`)→ 部署机上 `cargo build --release` 3m36s → `install` 成 `/usr/local/bin/orbweb.new` 再 `mv -f` 覆盖(运行中的可执行文件不能就地覆盖)→ `systemctl restart`。五个域名的入口文件全部 `HTTP/2 200` + `content-encoding: gzip` + `vary: accept-encoding` + `w/"..."` + `server: orbweb`;三个 dist 目录里一个 `.gz` 替身都没有,走的是当场压那一条
- 编码选择与流收尾在真机上验(`d68d03c`):`ws.rust-doc.com` 的静态 location 开成 `gzip` + `brotli` + `zstd`,其余保持只有 `gzip`。`Accept-Encoding` 矩阵逐条对上:浏览器那串 `gzip, deflate, br, zstd` 拿 `br`(客户端写的顺序不算偏好),`zstd, gzip` 拿 `zstd`,`gzip` 拿 `gzip`,`br` 单给也拿 `br`,`deflate`/`identity`/`*` 三份都不压(358 字节原样发 + `vary: accept-encoding`);只开 gzip 的那条上 `br, gzip` 现在也拿 gzip(改之前它一份都不压)。520 KB 的 `umi.js` 分块流出去,三种编码各自解回 `2028facb...`,与 `Accept-Encoding: identity` 那份完全一致 —— 用的是严格解码器(brotli 参考工具、node、zstd、gzip),不是 curl。headless Chromium 打开 `/` 落到 `/register`,SPA 起来了(注册表单渲染出来),它拿的是 zstd 那份。就是这一轮在部署机上发现 brotli 的流是断的,见上面「brotli 的响应是断的」。
- 变体一致性在真机上复验:同一份入口文件的 GET 与 HEAD 描述同一份(都是 gzip、同一个弱校验符、都不带 `Content-Length`),拿这个弱校验符做 `If-None-Match` 得 304;不提 `Accept-Encoding` 的那一份是明文(强校验符、`content-length: 9318`、`accept-ranges: bytes`);`Range: bytes=0-99` 落在压过的响应上是 `content-range: bytes 0-99/9318`(区间基准仍是明文的)
- 反代那一跳没改形状:`mj` 的 `/v1/health/live` 200、`POST /api/user/create` 405 与直连后端一致;`ws.rust-doc.com/api/room/` 带升级头的请求由后端自己答 404(那条路由要带房间号),orbweb 没有把它变成 502 或挂住。零停机升级用**部署产物**重跑 23 项全绿
- 启动日志照旧一句 warn:`listen web-tls: no certificate for rust-doc.com`。这不是漏签:内容站点的 `server_names` 里留着 apex,而 apex 没有 A 记录,HTTP-01 证不了它,带上它整张 order 作废 —— 所以领证由明文口的 `rust-doc-http`(只带 www)完成,这句 warn 是对一个到不了的名字的准确描述。加上 A 记录之后把 apex 并回内容站点、删掉 `rust-doc-http`,这句自然消失
- 找日志时绕了一下,不是 bug:`book`/`backrun` 这些站点自己写了 `access_log.file`,访问行只进各自的文件,全局 `access.log` 里当然找不到(口径见 docs/05「access log 有两种落点」)。

### 6.4 全套回归(2026-12-25 13:56,HEAD eba92b7,已执行)

| 套件 | 结果 |
| --- | --- |
| `cargo test` | 195 项全绿 |
| `cd web && pnpm test` | 117 项全绿 |
| `tmp/m2_check.sh` | 263 项全绿 |
| `tmp/ws_check.sh` | 44 项全绿 |
| `tmp/cache_check.sh` | 145 项全绿 |
| `tmp/h2_check.sh` | 20 项全绿 |
| `tmp/watch_check.sh` | 25 项全绿 |
| `tmp/metrics_check.sh` | 55 项全绿 |
| `tmp/logs_check.sh` | 35 项全绿 |
| `tmp/m3_check.sh` | 259 项全绿 |
| `tmp/acme_check.sh` | 66 项全绿 |
| `tmp/dns01_check.sh` | 32 项全绿 |
| `tmp/upgrade_check.sh` | 23 项全绿 —— 在部署机上拿**部署产物** `/usr/local/bin/orbweb` 跑的(Linux only:fd 交接是 pingora 的 Linux 实现) |

一次假失败值得记下来:m2 头一轮红了 10 条,根因是本地一条 ssh 隧道占着 `127.0.0.1:18088` —— m2 的 `listen: behind-proxy` 正是这个口,绑不上那台实例就没起来,于是那一段 9 条断言全收到主实例的 404,而先红的是 `run --test preflights and exits`(它要绑同一批口)。也就是说端口冲突的样子是「一条 preflight 红 + 某一段整片 404」,而不是脚本自己报 bind 失败;跑端到端之前 `lsof -nP -iTCP -sTCP:LISTEN | grep 18` 看一眼,或者先把隧道停掉。

### 6.5 每请求的分配与全局锁(P0,已执行)

架构复审性能那一栏的 P0 一批。口径只有一条:请求路径上「每次都要、而每次算出来都一样」的活儿挪走 —— 挪到配置编译期,或者换成一次原子加。基准与热升级的 Linux 侧读数在 6.7:吞吐读不出变化,分配计数上每请求少 36 次(访问日志开着时)。

- **日志阈值** `logger.rs`:`Levels::overrides` 由 `Mutex<Vec<..>>` 换成 `ArcSwap<Vec<..>>`,`enabled()` 从「每条日志一次锁」变成一次 `load`(`PUT /log/level` 重建整张表发布,它够稀);`matches_target` 不再 `format!("{rule}::")`,`::` 边界逐字节比;规则按名字降序存,`allows` 取第一条命中的 —— 前缀嵌套时更窄的那条先答,`*` 一定排在具名规则之后。补两条单测(嵌套规则的两种写入顺序、`*` 不遮蔽具名规则)。带 `target` 的 `PUT /log/level` 另外单独起实例验了一遍:ceiling 不动,只有 `orbweb::tls` 的 debug 行出现,调回 error 就停。
- **指标** `metrics.rs`:直方图改存「落进这一格」的增量,`write` 时前缀和成 Prometheus 要的累计值 —— 一次观测从最多 13 次 `fetch_add` 降到 1 次,代价是每次 scrape 多一个 13 步循环。`X-Cache` verdict 计数从 `Registry`(拿锁 + 格式化 key)换成 `static [AtomicU64; 5]`,顺带删掉只为它存在的 `Registry::get_if`。
- **访问日志** `logging.rs`:`retry_now` 加 `any_failure: AtomicBool` 快路径,没坏过的磁盘不再让每个请求去碰 `failures` 锁;`format_json` 不再先搭一棵 `serde_json::Map`(20 个 key 串 + 20 个 value 串 + 树 + 再序列化一遍),改成 `Serialize` 直接写进输出缓冲;`format_text` 的时间戳与 `"METHOD path proto"` 就地写,少 3 次分配;`line()` 收单个 `format`、返回 `String`(站点只有一个 format),多格式的 `format_lines`/`name_of` 没有生产调用方,删。JSON 键序由 `Map` 的字母序变成文档表格的顺序,补一条按序断言。
- **日志流** `live.rs`:加 `publish_owned`,访问日志那份写完文件就没人再读的 `String` 直接交进环形缓冲,每条日志少一次整行拷贝。
- **转发头** `access.rs`/`proxy.rs`:`X-Forwarded-Proto`/`X-Forwarded-Host` 收成 `HeaderName` 常量,与 `X_FORWARDED_FOR` 放一处;`X-Forwarded-*` 的 append/insert、`clear_request_headers`/`clear_response_headers` 的 `remove_header`、`host_header` 读 `Host` 全改传 `&HeaderName` —— pingora 的大小写保留表对文本名每次都要 parse 回 `HeaderName`,超过 12 字节还要额外分配,而这些名字在配置编译期就定了。`respond_with` 的头名由 `String` 改 `&'static str`(调用方本来就写字面量)。
- **静态响应** `staticfile.rs`:`ETag`/`Last-Modified`/`Content-Type`/`Content-Length`/`Accept-Ranges` 全用 `http::header` 常量,理由同上。

两条复审结论核对之后不算数:

- `cache.rs::strip_listed_headers`「没有 `private=`/`no-cache=` 也白 clone 一份 `ResponseHeader`」:pingora 的 `response_cache_filter` 给的是 `&ResponseHeader`,而 `CacheMeta` 要自己留一份,这份 clone 是接口要求的,先判空再 clone 只是写法。
- 流式下载每 64 KiB 一次 `vec![0u8; want]`(一次分配 + 一次 memset):分配换不掉(块的所有权要交给 writer,又没有缓冲池),memset 可以用 `read_buf` 省掉,但 `BytesMut::with_capacity` 的 capacity 可能大于还欠客户端的字节数,读过头就得把余下那截留在缓冲里,尾部截断那条路径要重写 —— 留到有读数可对的时候再做。

三处脚本毛病(会让人误判成产品问题):

- `tmp/cache_check.sh` 唤醒后端的探测写的是 `curl -sS`,而后端还没 bind 上时代理回 502、`curl` 照样退出 0,于是 gzip 三条固定红;探测改 `-fsS` 之后 145/145。
- `tmp/h2_check.sh` 收尾的 `for f in "${fails[@]}"` 在 bash 3.2 + `set -u` 下,零失败反而报 unbound variable;改成 `${fails[@]+"${fails[@]}"}`。
- `tmp/acme_check.sh` 那两条 flock 检查要 `flock(1)`,macOS 自带没有:直接 `./tmp/acme_check.sh` 会红 2 条(锁没持有,订单直接成功返回 200),换成带 `flock` builtin 的 bash 跑(`bash tmp/acme_check.sh`)就 66/66。

回归(2026-12-25 18:2x,工作区 = ecebba5 + 这批未提交改动):

| 套件 | 结果 |
| --- | --- |
| `cargo test` | 196 项全绿(比上一轮 +2 条日志阈值单测,−1 条删掉的多格式测试) |
| `cd web && pnpm test` | 117 项全绿 |
| `tmp/m2_check.sh` | 263 项全绿 |
| `tmp/ws_check.sh` | 44 项全绿 |
| `tmp/cache_check.sh` | 145 项全绿 |
| `tmp/h2_check.sh` | 20 项全绿 |
| `tmp/watch_check.sh` | 25 项全绿 |
| `tmp/metrics_check.sh` | 55 项全绿(含「桶是累计值且不超过总数」那条 awk) |
| `tmp/logs_check.sh` | 35 项全绿 |
| `tmp/m3_check.sh` | 259 项全绿 |
| `tmp/acme_check.sh` | 66 项全绿(见上,要用带 `flock` 的 bash) |
| `tmp/dns01_check.sh` | 32 项全绿 |
| `tmp/upgrade_check.sh` | 本轮没跑(Linux only,上一轮在部署机上跑过) |

### 6.6 结构归一与两处阻塞点挪走(P1,已执行)

6.5 那一批之后的第二批,收的是复审清单里**逐条核对之后仍然成立**的部分。两条口径:同一件事在两个地方各写一遍的,合成一处;请求路径与管理口上「按设计要烧 CPU 或要等磁盘」的调用,从异步 runtime 上挪走。错误句子、状态码、JSON 字段逐字没动 —— `tmp/*.sh` 与 `web/src` 就是这套 API 的契约测试,归一只能改代码路径。

- **管理口的错误表示** `admin.rs`:原来六套并存(`Reject`、`EditError`、`IssueError`、`err(status, msg)`、`unauthorized()`、handler 直接回 `Vec<String>`),同一个 `Reject` 在 `:1172` 与 `:2100` 各映射一次状态码(Structural→409 / Invalid→422),两份自由漂移。现在一个 `ApiError` + 一个 `IntoResponse`:`status()` 是 crate 里唯一一处 `Reject`→状态码的 `match`,`message()` 既是响应正文也是一条拒绝日志 —— 同一次拒绝不会在两边各讲一个故事。`err()` 退化成 `ApiError::Status` 的包装,`unauthorized()` 删。改成 `Result<Response, ApiError>` 的:`logs`/`logs_stream`/`get_config`/`check`/`put_config`/`reload`/`rollback`/`list_sites`/`get_site`/`put_site`/`put_site_enabled`/`check_site`/`put_servers`/`issue_cert`/`purge_cache`,以及 `locate`/`not_found`/`one_site_yaml`/`body_name_matches_path`/`not_a_key`/`who_calls`;`status`/`readyz`/`scrape`/`login`/`logout`/`whoami`/`list_certs`/日志级别/`gate`/`precondition`/ui 那几个要么没有错误分支要么正文是定制的,仍是 `-> Response`。
- **写操作前言** `admin.rs`:`write_file()`(入口文件 vs fragment 的分叉 ×3、`{"ok":true,"version":N}` 尾巴 ×5、applied/refused 日志)与 `apply_config()`(整份配置那条,带 `sites_before`/`sites_after`)。顺带归一:`body_name_matches_path`(两份 20 行的正文名 vs 路径名检查)、`lines_of_span`(取 span 前后各几行 ×2)、`defined_names(text, section)`(原来 `defines_site`/`defines_key`/`site_names_in` 各自把文件扫一遍)、purge 的键名判定。role 字符串改口 `config::AdminRole::name()`,`admin.rs` 里不再自己 `match` 一遍。
- **配置校验规则** `config.rs`/`router.rs`/`acme.rs`:四条重复规则各留一份实现。① 「IP / CIDR / `all`」:validate 侧不再自己 `parse::<IpNet>() || parse::<IpAddr>() || matches!("all"|"any")`,改调 ACL 编译用的 `access::parse_networks` —— 能过校验与能进 ACL 从此是同一个判定;listen 与 admin 两处「信任 `all`」警告合成 `trusts_all_warning(at, entries, consequence)`,两边只交自己那句后果。② 可签发名:`config::issuable_name(name, dns01)`,`validate_auto_tls` 拒没有名字的站点与 `acme::build_plan` 挑进订单的名字问的是同一处。③ header 名:`valid_header_name` 改问 `http::HeaderName::from_bytes`,手写字符类删掉(它比 `HeaderName` 严,会把 header 层收得下的名字判成配置错误);`HeaderName` 收得下而这里仍拒的只有 `:` 开头 —— 那是 HTTP/2 伪头,`headers:`/`cache.vary` 写的是普通字段。代价:`cache.vary` 那句报错(`letters, digits, -、_、. 和 !`)现在是低估;`cache_check` 断言的 `bad name` 与 `m3` 断言的 admin `allow` 那句都照旧拒。④ 字节数:`config::byte_size(at, field, raw)` 统一「`<位置>`: `<字段>` <为什么>」这句话,站点 `max_body_size`、location `max_body_size`、`server.cache.max_bytes`/`max_object_size`、`router::build_site`、`router::build_location`、`main.rs` 六处用它,`parse_byte_size` 只留语法。
- **bcrypt 出 worker** `access.rs`/`proxy.rs`:`bcrypt::verify` 按设计要烧 50–100 ms CPU,跑在 listener 的 worker 上就是这一条 worker 谁也服务不了,而洪水请求每一条都会走到它前面(限速只挡超出配额的那部分)。`Credential::Bcrypt` 改存 `Arc<str>`,查用户与解 base64 留在当场,比较交给 `spawn_blocking`;`{SHA}` 与明文是微秒级,仍当场比完,不付这一跳。`authenticate()` 只剩 `#[cfg(test)]` 那份(单测谈的是哪种哈希收哪种口令,不该各自搭一个 runtime),请求路径只有 `authenticate_async`。blocking 任务 panic 或被取消 → 当作验证失败,不是 500。
- **日志句柄归属** `logging.rs`/`main.rs`/`reload.rs`/`proxy.rs`:`static FILES: LazyLock<LogFiles>` 与 `logging::files()` 删掉,`main.rs` 建一个 `Arc<LogFiles>` 交给每个 listener 的 `Orbweb`、`Applier`、`Maintenance` —— `docs/02-architecture.md` 画的本来就是这条注入边。`static` 的 `Drop` 永不跑(6.5 记过),`Maintenance` 的收尾 drain 只是补偿;现在句柄有明确的持有者,logrotate 那条 `reopen()` 在 `Applier` 手里。
- **后端计数** `pool.rs`:`InflightTable` 的 key 由 `String` 改 `SocketAddr` —— `least_conn` 排名原来每个候选一次读锁 + 一次地址格式化,现在整轮一次读锁、零分配,每次尝试也少一次 `to_string`;`Passive` 加 `marked: AtomicBool`,没有后端被标记时 `available`/`note_success` 不再抢池 mutex(健康集群里这是每请求「候选数 + 1」次锁)。补一条单测把 flag 的三条路径钉住:标记到 `fall`、成功解除、reload 把后端摘掉。端到端脚本从不把后端打下来,这条快路径只有单测兜着。

核对之后不算数、以及归一时踩到的:

- **一条加字段的漂移(有意保留)**:`PUT /sites/{name}`、`PUT /upstreams/{name}/servers`、`PUT /sites/{name}/enabled` 在「文件里本来就是这段文字」时,原来答 `{ok,version,site,file}`,现在多带 `unchanged:true` 与 `note`。原因不是归一写错了,而是旧 handler 拿到 `apply_edit` 的 `Response` 之后,只要状态是成功就**整份覆写**成正文自己的 `{ok,version,site,file}`,把 `EditError::NoChange` 那句 `note` 和 `unchanged` 一起丢掉(`ecebba5` 的 `admin.rs:1463-1472`,`apply_edit` 的 NoChange 分支在 `:2091`),于是 `web/src/pages/SiteEditor.tsx:81` 那句「文件里已经是这个内容」在这三个端点上永远不出现。归一之后 `write_file` 读这个分支,字段就出来了 —— 加字段,不减字段,老客户端忽略即可。`m3` 补两条断言钉住(再写一遍同样的文字 → `unchanged:true` 且版本不动),259 项变 261 项。写进磁盘的字节两版逐字节相同(同一份 fragment 各写一次,`diff` 干净)。
- `PUT /sites/{name}` 的正文原来还带 `sites_before`/`sites_after`:只有 `PUT /config` 那条有文档,也只有 `Config.tsx` 读。归一后按文档的 `{ok,version,site,file}` 答,整份配置那条仍带这两个字段。
- 中途踩到过 `err()` → `IntoResponse` → `err()` 的无限递归(第一个 412 就把 admin runtime 的栈打爆),现在 `{"error": …}` 由 `IntoResponse` 自己拼。
- 入口文件那条写路径没有 NoChange:条目写在入口文件里时,逐字节相同的再写仍会重写文件、重应用配置、发一个版本、留一条审计与一个回滚槽,而 fragment 里同样的再写什么都不花。补上之前要想清楚「磁盘已是这段文字、跑着的不是它」时跳过 apply 的代价(见「复审」那节记的 `m3:520-530`)。6.10 收掉了:那个代价两处已有的规则早就付过了。
- `apply_lock` 是 `std::sync::Mutex`,持有期间读文件、解析、建表、fsync。管理口这侧已经挪到 blocking pool,不再占 axum 的 worker;但 `ReloadService`/`ConfigWatcher` 仍在自己的 runtime 上内联调 `apply_watched`,同一份停顿换了个 service —— 留 P2。`write_atomic` 在锁里 fsync,所以 `POST /check`(要写探测文件)会挡住一次真 apply:这是有意的,只是两边现在共用默认 512 线程的 blocking pool。两条都在 6.9 收掉了(两个 service 上池;而 `POST /check/site` 改成内存里替换候选,根本不碰盘,也就不再需要那把锁 —— 顺带修掉它顺手 `forgive_change` 吞掉外部编辑的那条)。

回归(2026-12-25 19:2x–19:3x,工作区 = ecebba5 + 6.5 与 6.6 两批未提交改动;`cargo fmt` 后 `cargo build --all-targets` 与 `cargo clippy --all-targets` 都是 0 warning,`cd web && pnpm lint && pnpm build` 干净):

| 套件 | 结果 |
| --- | --- |
| `cargo test` | 198 项全绿(6.6 新增:bcrypt 走线程池与走当场两条路答案一致、passive 标记的三条路径) |
| `cd web && pnpm test` | 117 项全绿 |
| `tmp/m2_check.sh` | 263 项全绿(含 `bcrypt entry -> 200` 那条,以及归一后的四条校验文案) |
| `tmp/ws_check.sh` | 44 项全绿 |
| `tmp/cache_check.sh` | 145 项全绿 |
| `tmp/h2_check.sh` | 20 项全绿 |
| `tmp/watch_check.sh` | 25 项全绿 |
| `tmp/metrics_check.sh` | 55 项全绿 |
| `tmp/logs_check.sh` | 35 项全绿(`LogFiles` 注入之后:写文件、`reopen`、每秒 flush 都照旧) |
| `tmp/m3_check.sh` | 261 项全绿(259 + 上面那两条 `unchanged`) |
| `tmp/acme_check.sh` | 66 项全绿(要用带 `flock` 的 bash 跑,见 6.5) |
| `tmp/dns01_check.sh` | 32 项全绿 |
| `tmp/upgrade_check.sh` | 本轮没跑(Linux only,上一轮在部署机上跑过) |

**换二进制对拍**(证明这批改的是结构不是行为):在 `ecebba5` 的 worktree 里编出改动前的二进制,拿它跑**新**套件 —— logs 35/0、metrics 55/0、m2 263/0、cache 145/0 全绿;m3 255/5,其中 4 条是 worktree 里 `web/dist` 是空的(`build.rs` 会建一个空目录,`include_dir!` 于是什么都没编进去,`/ui/` 自然 404),剩下 1 条就是上面那条加字段的 `unchanged`(旧版没这个字段,断言读到 `null`)。反向(旧套件 + 新二进制)在 worktree 里跑不干净:`tmp/m2.yaml` 与 `tmp/m3-front/front.yaml` 里烘的是 `本机仓库目录/...` 绝对路径,日志与 fixture 落进本仓,断言读的却是 worktree 的相对路径,于是 m2 红 17 条、m3 红 24 条,全在访问日志与 `/ui/` 那两段;同一批断言在新仓里跑新二进制是 263/0 与 261/0。顺带记一笔:`tmp/logs_check.sh` 不在版本库里(`git ls-files tmp/` 没有它),换机器就丢。

**复审(`ecebba5..988e4a8`)**:三份并行只读审查(admin 面 / 校验面 / 数据面)+ 上面那组换二进制对拍。审出 5 条真漂移,全部当场改掉并补了断言;另外两处文档过期、一处死条件。

| 漂移 | 用户可见面 | 成因 | 修法 | 钉住它的断言 |
| --- | --- | --- | --- | --- |
| `ETag`、`Last-Modified` 换成 `http::header` 常量 | 静态 200/206/304/412 的头名成了 `etag:`、`last-modified:` | pingora 只对 `case_header_name.rs` 那张表里的十几个名字保留 titled 拼写,表外的 `HeaderName` 一律按 `as_str()` 小写写出;文字拼写(`&'static str`)才是原样上线 | 这两个名字回到文字拼写(文字拼写不额外付解析代价,`&'static str` 免解析) | `m2`:大小写敏感地数 `^(ETag\|Last-Modified): ` 必须是 2;`gz_lm` 取空即红 —— 之前那条 If-Range 断言取到空串,发的是空校验符,Range 照切,断言空转通过 |
| `X-Forwarded-For/-Proto/-Host` 换成常量 | origin 看到的三个头名全小写;客户端自己发来的那行在出口也被改成小写 | 同上,这三个都不在 pingora 的表里 | 四处写回文字拼写;读(访问规则、`append_xff` 数行数)仍走 `HeaderName` 常量 | `echo.py` 多回一个 `names`(收到的头名,原样),`realxff.test` 断言三个拼法都在 |
| `slow` 副本提到访问行之前 | 错误日志与 `GET /logs?kind=both` 里同一请求的两行先后反了;`docs/04-features.md` 说的是同一行「再打一次」 | 为了 `live::publish_owned(line)` 移动所有权顺手前移 | 访问行先发,慢副本 `line.clone()` 之后发 —— 只有慢到值得再看一眼的请求付这次拷贝 | `logs`:`kind=both` 里同一请求 access 行的 `seq` 必须小于 slow 行的 `seq` |
| `write_file` 的 `Err` 分支共用一句 `refused` | 磁盘 I/O 的 500 在错误日志里长得像一次配置被拒(`grep refused` 会一并捞出 500) | 三处 `match` 合成一处时没分错误种类 | `ApiError::Io` 走 `log::error!("admin {what}: …")`,真正的拒绝仍记 `refused` | —(日志措辞,脚本不断言) |
| `PUT /log/level` 带 `target` 的读改写没有锁 | 两条并发的 target 级写会丢一条,`GET /log/level` 只报一个 | levels 换 `ArcSwap` 时把旧的 `Mutex` 一起换掉了 | 写侧一把 `write_lock`,读侧仍然无锁 | —(并发,单测不便) |

顺带修掉的:

- `docs/03-config-reference.md` 的头名规则还写着旧集(非空、长度 < 200、只含 `alnum - _ . !`)。改成 `HeaderName::from_bytes` 的 token 集与类型自己的长度上限,并说明 `:` 被拒不是额外规则。实测(`orbweb check` 的 `response_headers`):`X#A` 与 250 字符的名字都收,`:method`、`:status`、`bad name`、空串仍拒,报错句子逐字未变。
- `valid_header_name` 里 `!name.starts_with(':')` 是死条件 —— `HEADER_CHARS` 把 `:` 映射成 0,类型自己就拒伪头。删掉,上面那组实测就是删掉之后的行为。
- `docs/07-admin-api.md` 的 `PUT /sites/{name}`、`PUT /upstreams/{name}/servers` 两行补上 no-op 时的 `unchanged`/`note`(见「核对之后不算数」第一条)。

两条文档/实现不符也一起收掉了(都是本提交之前就有的):`docs/07` 的 `POST /certs/issue` 那行原来写「站点不存在或没开 `auto_tls` → `404`」,而没配 `server.auto_tls` 时实现答的是 `422`(`admin.rs:2070-2077`,站点不存在才是 `404`)—— 改文档,状态码是契约,422 的语义也更对(请求没毛病,是服务器没 CA 可下单)。`PUT /sites/{name}/enabled` 的 no-op 分支补上了 `file`:三个写端点现在形状一致,`web/src/pages/Sites.tsx:82-87` 只读 `unchanged`/`version`,所以是纯加字段。

补上的可执行覆盖(此前只有文档钉全句、脚本匹子串,下次归一不会有测试响):`m2:961` 与 `m3:944` 的两条 `trusts \`all\`` 换成整句(含 `listen \`web\`:` / `server.admin:` 前缀与后半句措辞,实测逐字取自 `$BIN check` 的输出);`cache_check.sh:65` 从只匹前缀 `server.cache` 换成整句 ``server.cache: `max_bytes` unknown size unit `x` in `8x` ``;`m3:103-106` 新增一条 `access` 值非法的整句断言(这句此前**零**可执行覆盖)。

顺带钉住一个此前没人写的不对称:`unchanged` 只在条目**写在 fragment 里**时出现。条目在入口文件里时 `write_file` 走的是整份 `apply(Source::Text)` —— 文件重写、配置重应用,所以逐字节相同的再写**照旧发一个版本**(`m3` 实测 13 → 14),也没有 `unchanged`。这个分叉 `ecebba5` 就有(旧 `put_site` 同样按 `path == entry` 分岔),不是这批引入的。要把入口这条路也接上 NoChange,得先想清楚「磁盘已经是这段文字、跑着的却不是它」时跳过 apply 会不会让一次外部编辑继续不生效 —— 留 P2,`m3:520-530` 两条断言会先响。(6.10 接上了,两条断言反过来钉住了新形状。)

`tmp/logs_check.sh` 之前没进版本库(那 36 项日志断言只活在本机),已补进仓库。

复审确认逐字节或逐值一致的大面(不用再自己读 diff):访问日志两种格式(时间戳、`"METHOD path proto"` 的逐字段转义、`rt=`/`ut=` 的三位小数、json 的 20 个键与类型,只有键序按上面有意改动)、写日志的时机与 `reopen` 的调用点(SIGHUP / watcher / 管理口三条路都汇进 `apply` 与 `apply_watched`)、htpasswd 的三种答案与 bcrypt 的 72 字节截断、LB 的选择顺序与 `/status` 的 `inflight`/`marked_down`、`/metrics` 的 exposition 逐行、`real_ip_from`/`access`/`byte_size`/`issuable_name` 的接受集与整句、`docs/07` 表格逐行。

复审之后的回归(2026-12-25 20:1x,`cargo fmt` 之后 `cargo build --all-targets` 与 `cargo clippy --all-targets` 都是 0 warning,`cargo test` 198 全绿):`logs 36`(+1 慢副本顺序)、`m2 268`(+5 头名大小写)、`m3 265`(+1 `access` 值整句、+2 入口/fragment 的 no-op 不对称、+1 no-op 也报 `file`)、`cache 145`(错误句换成整句)、`ws 44`、`h2 20`、`metrics 55`、`watch 25`、`acme 66`、`dns01 32`,全 0 失败。`web/` 这轮没动,`pnpm test` 117 沿用上一轮;`upgrade_check` 是 Linux only,补跑在 6.7(23 项全绿)。

### 6.7 这批欠的两项 Linux 侧验证(已执行)

6.5 与 6.6 各欠一项,一起补了。容器还是 6.2 那个 Linux 容器(`rust:1-bookworm`,linux/arm64,10 核),`/src` 只读挂仓库、`CARGO_TARGET_DIR=/target-linux`;对照的改前二进制是把 `ecebba5` 的树 `docker cp` 进容器单独编的 release(`CARGO_TARGET_DIR=/target-linux-old`),所以 A/B 是同一台机器、同一晚、同一 fixture。

**零停机升级**:`tmp/upgrade_check.sh` **23 项全绿**(HEAD 的 debug 二进制)。这批动了 `cmd_run` 组合根(`LogFiles` 在这里建好,注入给每个 listener 的 proxy、`Applier`、maintenance;`logging::files()` 删掉)与启动顺序,而 `--upgrade` 走的正是「新进程建自己的组合根 + 从旧进程手里接 listener fd」那条路:交接、在途请求不掉、新 listener 起来、冷启动 `--upgrade` 自己 bind,四条都在。

**吞吐**:每格三轮 × 三遍(第二遍起把两个二进制的顺序倒过来,抵消机器漂移),取中位。

| 格子(RPS) | `ecebba5`(改前) | HEAD(改后) | 差 | 同一二进制三遍的散布 |
| --- | --- | --- | --- | --- |
| 静态 新建连接 | 43 286 / 43 621 / 44 552 → **43 621** | 44 594 / 44 987 / 43 602 → **44 594** | +2.2% | ±1.6% |
| 静态 keepalive | 96 976 / 97 271 / 96 200 → **96 976** | 95 222 / 96 850 / 96 094 → **96 094** | −0.9% | ±0.9% |
| 反代 新建连接 | 36 566 / 36 648 / 36 270 → **36 566** | 38 888 / 36 305 / 36 912 → **36 912** | +0.9% | ±3.5% |
| 反代 keepalive | 47 379 / 47 183 / 46 671 → **47 183** | 47 346 / 46 792 / 46 602 → **46 792** | −0.8% | ±0.8% |

同容器的 nginx 1.22.1 对照这几轮自己在 179.8k–190.5k(静态 keepalive)之间摆,单这一项就 5.6%。**结论:吞吐读不出变化。** 第一遍的「反代新建连接 +6.4%」在第二、三遍里没复现(36 305 / 36 912 对 36 648 / 36 270),是噪声;那一格本身也是四格里最不稳的(±3.5%)。RSS 两版重叠(静态 34.5–38.5 MiB、反代 39.0–44.1 MiB),P99 两边都是 1–2 ms。

**为什么 `ab` 看不见这批**:基准 fixture 的 `server.access_log.enabled: false`(`tmp/bench_linux.sh` 里写死的),而 P0 的主战场就是访问日志那条路 —— 格式化、`publish_owned`、`LogFiles` 的失败快路径,一行都没走到;静态侧剩下的头名常量收益又被大小写修复抵掉一截(`ETag`/`Last-Modified` 回到文本拼写,每次调用回到一次 parse)。

**换成数分配**(mimalloc 的 `debug` feature 把统计编进去,`MIMALLOC_SHOW_STATS=1` 退出时打印;两版同待,这个 build 的吞吐不作数,只数次数):

| 静态 keepalive,200 000 请求 | `ecebba5` | HEAD | 差 |
| --- | --- | --- | --- |
| 访问日志关 —— 分配次数 | 9 530 665(47.7 次/请求) | 9 530 664(47.7 次/请求) | 0(同一档) |
| 访问日志关 —— 分配字节 | 6.7 GiB(35 KiB/请求) | 6.7 GiB | 0 |
| **访问日志开(JSON)—— 分配次数** | **20 454 322(102.3 次/请求)** | **13 124 940(65.6 次/请求)** | **−36%,每请求少 36.7 次** |
| 访问日志开(JSON)—— 分配字节 | 7.7 GiB(41.2 KiB/请求) | 7.1 GiB(37.9 KiB/请求) | −7.8%,每请求少 3.3 KiB |

所以这批的账这样记:**每请求少掉 36 次分配是真的,吞吐上看不见也是真的** —— 36 次小对象分配相对 pingora 自己那几十次与一次系统调用的开销,本来就够不着 `ab` 的噪声底。日志关掉时两版逐 size-class 相同(400.2 K / 3.0 M / 1.4 M / 200.3 K),也说明静态那条路确实没被这批动到。

复现的坑,记下来免得下次再踩:

- `docker exec ... bash -lc` 是登录 shell,会把 `/usr/local/cargo/bin` 洗出 PATH,三条构建全没跑而脚本不响 —— 用 `bash -c`。
- 往容器里拷 `tmp/` 时 `cp -r` 与 `cp -a` 都会栽在 m2 那个故意做坏的 `tmp/web/unreadable.txt`(悬空 + 0 权限)上,用 `tar -C /src -cf - tmp | tar -C /work -xf -`。
- mimalloc 的统计要 feature 编进去才打印:`mimalloc = { version = "0.1", features = ["debug"] }`(默认 build 下 `MIMALLOC_SHOW_STATS=1` 一声不响)。
- 它打印的数只有 2–4 位有效数字(`7.7 GiB`、`3.0 M`),所以**别拿字节当尺子**,拿各 size-class 的次数相加;字节那栏的粒度是 0.1 GiB ≈ 每请求 0.55 KiB,比要看的小改动粗。
- shell 里 `local a=$1 b=/x-$a` 的 `$a` 在赋值生效前就展开了,四个 run 全写进同一个目录 —— 分成两行 `local`。

留下的口子:`tmp/bench_linux.sh` 四格全是 `access_log.enabled: false`,日志路径的改动在这份基准里永远是隐形的 —— 要么加一格开着日志的,要么默认开着(它测的是「代理层相对 nginx 的差」,开着日志才像真机)。分配计数那套依赖给 `mimalloc` 加 feature 重编,不适合原样收成仓库脚本。口子在 6.11 补上了。

### 6.8 部署到部署机:6.5/6.6 那批上真机 + 真机热升级(已执行)

21:25-21:36,`adb1f6f`。流程照 docs/05:`rsync` 源码(排除 `target`/`node_modules`/`tmp`/`.git`,带上 `web/dist`)→ 部署机上 `/root/orbweb-src` 里 `cargo build --release --locked` **3m36s**(缓存热的,与 6.3 记的那次同量级)→ `install -m 0755` + `mv -f` 覆盖 `/usr/local/bin/orbweb`(运行中的可执行文件不能就地覆盖)→ **新二进制先对线上配置跑 `check`**:`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid` → docs/05:230-242 的两段交接。

**真机热升级是这批最该在真机上跑的一条** —— 6.7 的 23 项是在容器里,组合根(`LogFiles` 注入、`logging::files()` 删掉)与启动顺序的改动走的就是「新进程建自己的组合根 + 接 fd」这条路,而真机这一侧还有 systemd、pid 文件、`ReadWritePaths`、管理口 `bind_waiting` 这几层容器里没有的东西。

交接实测(四个真域名轮流打,整段交接期间不停):

| 读数 | 结果 |
| --- | --- |
| 交接期间打到四个域名的请求 | **737 次,全部 200,0 次连不上**(没有一次 `000`) |
| 交接次数 | 两次:在跑的 → 手工接棒进程(`runuser -u orbweb` 起)→ systemd 带 `--upgrade` 起的进程 |
| 归位核对 | `MainPID` = pid 文件 = 3108296;80/443/8088 同一个 pid;`pgrep -a orbweb` 只剩这一个;drop-in 已删,unit 的 `ExecStart` 回原样 |
| `bind_waiting` | `admin: 127.0.0.1:8088 is still held … waiting up to 20s` 第二次在真机出现 —— 等的是还没排空的旧进程,不是失败 |
| RSS | 新进程 3.5 分钟时 59.7 MiB / 19 线程;改前那个跑了 6 小时的进程是 102.1 MiB。uptime 不同,这条只能当读数,不能当结论 |

交接之后的核对:六个域名 http 301 / https 200,**字节数与改前逐格相同**(90 / 90 / 9318 / 29178 / 478 / 358);`mj` 的 `/v1/health/live` 200 且指标里 `orbweb_upstream_attempts_total{upstream="manju-api"}` 跟着加;入口文件仍 `HTTP/2 200` + `content-encoding: gzip` + `etag: W/"…"` + `vary: accept-encoding`;`/ui/` 与它的资源都 200,发的是新 bundle(`web/src` 自 `d68d03c` 之后没动,所以就是 6.3 在真浏览器里走过的那份);公网侧经 Cloudflare 四个域名 200(`server: cloudflare` + `cf-ray` 在);`orbweb reload` → `listener web: configuration 2 applied, 6 site(s)` 两个 listener 都到,退出码 0;新进程的日志里只剩两条已知 warn —— `no certificate for rust-doc.com`(apex 没 A 记录的那句真话)与上面那句 `bind_waiting`。

`tmp/upgrade_check.sh` 拿**部署产物** `/usr/local/bin/orbweb` 在部署机上重跑:**23 项全绿**。

两个坑:

- `ssh 部署机 'cargo build'` 的非交互 shell 里 `/root/.cargo/bin` 不在 PATH,只响一句 `cargo: command not found`(命令本身退 0 之外不报错),构建其实没跑 —— 先 `export PATH=/root/.cargo/bin:$PATH`。与 6.7 容器里 `bash -lc` 那一条是同一类。
- `upgrade_check.sh` 按 `dirname $0/..` 找 `tmp/echo.py` 起上游。只把脚本单独拷到 `/root/` 跑,十个走反代的断言全红在 `502`(`the first process serves` 也红),看着像回归,其实是上游进程压根没起来。要么放进 `/root/tmp/upgrade_check.sh` + `/root/tmp/echo.py`,要么连着 `tmp/` 一起拷。

部署机上的完整记录:`/root/orbweb-deploy-issues.md`。待观察的还是那条:`auto_tls` 的自动续期等窗口打开(orbweb 自己签的那张 2027-02-22 进窗口)。

### 6.9 两处阻塞点(P2,已执行)

P1 收尾时记下的两条:管理口的重活挪上 blocking pool 之后,同样的活儿还剩两处留在 runtime 线程上。这轮收掉,顺带发现第二条不只是慢。

**`SIGHUP` 与 watcher 的 apply 上池**:`ReloadService::reload_once` 与 `ConfigWatcher` 轮询命中之后,都改走 `admin::blocking`(那个 helper 从私有改成 `pub(crate)`,一条规则一处实现)。为什么值得动:`apply_lock` 是 `std::sync::Mutex`,一次 apply 从头到尾持有它 —— 读文件、解析、逐 listener 重建表(bcrypt 用户每次 reload 重验,`router.rs`)、`write_atomic` 的 fsync;而 pingora 给每个 background service 一个自己的 runtime,`BG reload` 那根线程在 apply 期间被 park,`shutdown.changed()` 轮不到 —— SIGTERM 落在一次大配置的 apply 中间时,这个 service 要等 apply 走完才应停。现在等的还是同样的活儿,但等的是池里的任务,这个 runtime 的定时器与 watch 在那期间照跑。说清一点:这条**不是**「停了 proxy 的 worker」—— 每个 service 一个 runtime,worker 不在上面 —— 是别把一根 runtime 线程拿去 park。口径:`apply` / `apply_file_edit` / `check_*` 的每个生产调用点现在都在 `admin::blocking` 里(grep 过一遍)。

**`POST /check/site` 不再碰磁盘**:`check_file_edit` 原来把候选写进那个 fragment、整份读回来解析建表、再把原文写回去,为的是「候选在盘上的那段时间里,别让 watcher 或 `SIGHUP` 读到它」。代价有两条:锁被一次 parse + 全表 build + 两次 fsync 占住,一次 check 能挡一次真 apply;更要紧的是还原那一下顺手 `forgive_change()`,把 watcher 的基线重取了一遍 —— **落在这个窗口里的操作员手改被当成已看过,在文件下次再动之前永远不会被应用**。现在候选在内存里替换:`Config::load_with(path, read)` 收一个读文件的闭包(`load` 成了它的 `fs::read_to_string` 特例),`check_file_edit` 只在进去之前读一次那个文件(为的是「文件不存在」那句答复仍归调用方答,替换本身会替一个还没人写过的 fragment 凭空供上文字),然后拿替换过的读法走整份配置。盘上什么都没发生,锁也不用拿了。

新增断言:

- `checking_a_fragment_edit_writes_nothing_and_forgives_nothing`(单测):候选里 dangling 的 `listen:` 被点名、合得来的候选过检、不存在的 fragment 仍回 `{path}: No such file or directory`;fragment 的字节一字未动、目录里没有 `.tmp.` 留下;最后一段是那条真 bug 的钉子 —— 先手改 fragment(成为 pending),跑一次 check,断言它**仍然 pending** 且随后能被应用。
- `a_blocking_apply_still_has_a_runtime_to_spawn_on`(单测):`admin::blocking` 里 `Handle::try_current()` 仍是 `Ok`。`apply_locked` 里那句 `tokio::spawn(pools.refresh())` 靠 `is_ok()` 兜着(单元测试在 runtime 之外跑,不能 panic),而现在**每一个** apply 都在池里 —— 要是池里的任务没有 runtime 上下文,改了 `servers:` 之后负载均衡不会立刻重取后端,要等下一次健康检查刷新,而且一声不响。
- `m3` +4(265 → 269):fragment 里那个站点自己的块过检、dangling listener 仍被点名、check 之后 `cksum` 与 `stat -f %m` 都没动 —— 后半句是配置管理器与任何盯 `mtime` 的人真正看得见的那一半。

文档:`docs/07` 的 `/check/site` 那行与 `docs/06` 的 m3 覆盖行补上「校验不落盘」;答复形状与状态码没动。

回归:`cargo fmt --check` 干净、`cargo clippy --all-targets` 0 warning、`cargo test` 200(198 + 2),`m3 269`、`watch 25`、`m2 268`、`logs 36`、`cache 145`、`metrics 55`、`ws 44`、`h2 20`、`acme 66`、`dns01 32`,全 0 失败。

### 6.10 入口文件的写路径也接上 NoChange(P2,已执行)

6.6 记下过这个不对称:`unchanged` 只在条目写在 fragment 里时出现 —— 条目在入口文件里时 `write_file` 走的是整份 `apply(Source::Text)`,逐字节相同的再写照旧重写文件、重应用配置、发一个版本、留一条审计与一个回滚槽。当时留着的问号是「磁盘已经是这段文字、跑着的却不是它」时跳过 apply 会不会让一次外部编辑继续不生效。

答案是**会,而这条代价两处已有的规则早就付过了**:`PUT /sites/{name}/enabled` 的提前返回比的是 `edited == text`(拼完的整份文件对文件本身),`apply_file_edit` 的 `NoChange` 比的也是 `previous == text` —— 两处都只看文件,不看跑着什么。入口这条路接上同一条判据之后,三个写端点对「文件里已经是这段文字」的回答与条目写在哪个文件无关;一次没应用的外部编辑照旧 pending,那是 `GET /sites` 的 `live:false` 与 `POST /reload`(或 watcher)的活儿,不是这条分支的活儿。

实现:`Applier::already_holds(text) -> Option<String>`,归一掉 `apply_locked` 写文件时会补的那个尾换行,命中就回那句 note。note 的拼法从 `apply_file_edit` 里抽出来成一个 `held_note(path, entry)`,两处共用 —— 它要点名文件,同一个事实不该因为条目在哪个文件而有两种写法。`write_file` 的入口分支在 `apply` 之前问一次;读不到文件就照常走 apply,让原来的读错误自己报。

`web/src/pages/SiteEditor.tsx` 那句「文件里已经是这个内容」在入口文件定义的站点上从此也会出现 —— 6.6 记的那条漂移说的就是它,此前它只在 fragment 站点上活着。

断言:`m3` +4(269 → 273)—— 入口文件里的站点块原样再 PUT 一遍:版本不动、`unchanged:true`、`note` 是 `tmp/m3-live.yaml already holds this configuration`;`PUT /upstreams/app-a/servers` 同样三份,原来钉不对称的那两条反过来钉新形状。`docs/07` 的两行去掉「定义在入口文件里的照旧发版本」那半句。

踩到一次假红:`cargo test` 不产出 `target/debug/orbweb`,而 `tmp/m3_check.sh` 自己也不 build —— 改了 Rust 不 `cargo build` 就跑 m3,跑的是上一版的二进制,新断言全红而其余 267 条照绿。

回归:`cargo fmt --check` 干净、`cargo clippy --all-targets` 0 lint、`cargo test` 200、`m3 273`、`m2 268`、`watch 25`、`cache 145`,全 0 失败。改动只在管理口的写路径与 `reload.rs` 的一个 helper,`logs`/`metrics`/`ws`/`h2`/`acme`/`dns01` 不经过 `write_file`,这轮没重跑(6.9 那批刚全绿过)。

### 6.11 基准补上「开着日志」与「命中缓存」两格(已执行)

6.7 末留的口子:基准四格全是 `access_log.enabled: false`,日志路径的改动在这份基准里永远隐形。补两格,顺便把「热路径仅剩的那把缓存锁值不值得动」问清楚。

- `logged` —— 同一个 4 KiB 静态文件,两边都开着访问日志(nginx 侧 `access_log … combined`,orbweb 侧 `access_log: {enabled: true, format: text, file: …}`)。`access_log` 是 server 级键而不是监听口级,所以这一格的 orbweb 是**第二个进程**;RSS 与线程两栏原来用 `pgrep -f "$BIN run"` 会把两个进程加在一起,现在按各自的 `-c` 参数分别匹配。
- `cache` —— 反代同一个后端,前面加一层缓存(orbweb 侧 `cache: default_ttl: 60s`,nginx 侧 `proxy_cache` 文件缓存)。上游不给 `Cache-Control`,是 `default_ttl` 让它可存。实测第一发 `X-Cache: MISS`、第二发 `HIT`,所以三 × 20 000 请求量的是命中。nginx 那一格是磁盘上的缓存文件,与内存档不同类,读法是「这一层要多少钱」而不是逐格对撞。

容器(linuxkit,10 核)、`ab -n 20000 -c 50`、3 轮取中位、两边 2 worker/进程。修完下面那两个 heredoc 坑之后又跑了一遍,这张是**干净脚本那一遍**:

| 格 | 连接 | nginx RPS | orbweb RPS | orbweb mean ms | orbweb 相对 |
| --- | --- | --- | --- | --- | --- |
| static | 新建 | 43 229 | 46 468 | 1.124 | +7% |
| static | keepalive | 174 474 | 92 791 | 0.539 | −47% |
| logged | 新建 | 44 056 | 45 896 | 1.089 | +4% |
| logged | keepalive | 184 476 | 80 026 | 0.625 | −57% |
| cache | 新建 | 2 832 | 37 880 | 1.320 | ×13 |
| cache | keepalive | 3 600 | 49 157 | 0.997 | ×14 |
| proxy | 新建 | 48 479 | 38 894 | 1.271 | −20% |
| proxy | keepalive | 52 122 | 49 896 | 1.002 | −4% |

6.16 更正:proxy 两格的 nginx 侧当时没开上游连接复用(不写 `upstream {}` + `keepalive` 就是每请求重连),orbweb 侧默认复用,所以那两格量的是「orbweb 复用」对「nginx 重连」。补上复用之后 nginx proxy keepalive 52 122 → 140 821、proxy 新建 48 479 → 41 628,另六格不动,见 6.16。

改脚本之前那一遍(注释被反引号吃掉几个词,生成的配置里指令本身没缺)读出的东西与这一遍一致,所以下面两条按两跑的范围记。

读出来的两件事:

1. **日志要的钱终于看得见**:orbweb 静态 keepalive 92.8k → 80.0k(**−14%**;上一遍 94.1k → 84.5k,−10%)。新建连接两遍都在噪声里(+4% / +15%)—— 那格开销被连接建立盖住。nginx 侧这两格自相矛盾(开着日志的 184.5k 比不开日志的 174.5k 还高,上一遍同向),说明这台盒子上 nginx 静态 keepalive 不是被日志决定的,那两格别当尺子;orbweb 侧两格两遍都自洽。
2. **缓存层在命中时几乎不要钱**:orbweb proxy keepalive 49.9k → cache keepalive 49.2k(**−1.5%**;上一遍 45.7k → 44.4k,−2.9%),新建连接 −2.6% / +1.9%。这一两个百分点是**整条命中路径**的钱:算键、拿 `MemoryCache` 那把 `Mutex`、命中写 LRU、`Arc` 引用、新鲜度判断、`X-Cache` 头。所以 P2 里「`MemoryCache` 单锁 + 命中写 LRU 是热路径仅剩的一把锁」这条**不动了**:换成分片锁能收回的是这一两个点里的一小截,代价是字节预算与淘汰要跟着分片走,而 `cache_check` 那 145 条覆盖的是现在这套整体一致的表 + `BTreeMap` LRU 索引。49k RPS、50 连接、10 核都撞不出它的 contention。哪天缓存命中成了主流量,再拿这一格当尺子重测。nginx 那两格顺带说明另一件事:同一份工作交给磁盘上的缓存文件,这台盒子上要 12.6–17.7ms/请求。

heredoc 咬人两次,记下来:`tmp/bench_linux.sh` 的两个 heredoc 是**不带引号**的(要展开 `$RUN`),而我往里写的注释用了反引号 —— 反引号在 heredoc 里是命令替换,`` `access_log: false` `` 被当命令跑了一遍,注释里那几个词从生成的配置里消失;`$upstream_cache_status` 更狠,`set -u` 撞上 nginx 自己那个未绑定的变量直接把脚本打断,生成的 nginx.conf 缺了 `events` 段,nginx 起不来,`want_same` 报「一边 0 字节」。heredoc 里的注释别写反引号,nginx 自己的变量写 `\$`。

### 6.12 ACME 的 429 与 Retry-After:查完不用动

P2 清单里那条「ACME 不处理 `429`/`Retry-After`」查了 `instant-acme` 0.8.6 的源码,结论是**一半本来就处理,另一半轮不到我们**:

- 订单轮询那条长路(`order.rs:218` 把响应的 `Retry-After` 存进 `Order.retry_after`,`:171`/`:194` 把它交给 `RetryPolicy::wait` 当下限)—— CA 要等多久就等多久,已经是按 CA 说的来。
- 一次性请求(`lib.rs:149` 的 newNonce:非 200 一律 `Err("error response from newNonce resource")`)—— 状态码与 `Retry-After` 都被丢掉,我们只看得到一句字符串。要在这里认出 429,只能在别人的错误文案上做字符串匹配,升级依赖就会咬人。
- 我们这层已有的是按名字递增的重试:`failed()`(`src/acme.rs:1060`)60s、2m、4m…… 封顶 6h,所以一次限流多花的是几次请求,不是一串。

不加代码。真要处理得让 crate 把状态码带出来,那是上游的事。

### 6.13 路由用的主机名不再复制(已执行)

`normalize_host` 原来回 `String`:每个请求要它一次(`SiteTable::find` 拿它算路由键),每次握手要它一次(`CertStore::lookup`),而绝大多数输入本来就是小写、没端口、没根点 —— 那次 `to_ascii_lowercase()` 是把调用方已有的字节白抄一遍。改成 `Cow<'_, str>`:全小写且没尾点就 `Cow::Borrowed`,真要改写的才 `Cow::Owned`。尾点先摘再折大小写(点不是字母,先后同结果),借用路径就一遍扫描。

波及 10 个调用点(`router.rs` 两处、`tls.rs` 三处、`main.rs` 两处、`acme.rs`/`tlsalpn.rs`/`proxy.rs` 各一处):要 `String` 的 `.into_owned()`;喂给 `BTreeMap<String, _>::get/remove` 的必须 `.as_ref()` —— 直接传 `&cow` 会把 `Q` 推成 `Cow<str>`,报 `String: Borrow<Cow<str>>` 不满足(`tlsalpn.rs` 那两处编译器抓的,`grep` 一遍调用点时漏了)。

数出来的收益,不是推断:`tmp/x_alloc.sh` 把两版编进同一个容器,各压 200 000 个静态 keepalive 请求(日志关),`MIMALLOC_SHOW_STATS=1` 退出时打统计。对照那版是把借用分支临时换成 `to_string()`(签名不变,调用点不动,唯一区别就是那一次复制)。

| 版 | 总分配次数 | 每请求 | 32 B 档 | ab RPS |
| --- | --- | --- | --- | --- |
| 借用 | 9 001 842 | 45.01 | 2.2 M / 67.1 MiB | 86 789 |
| 强制复制 | 9 201 942 | 46.01 | 2.4 M / 73.2 MiB | 87 380 |

差的正好 200 100 次 = 每请求一次,落点就是 32 B 那一档(`127.0.0.1` 的 `String`),200 000 请求少分配 6.1 MiB。吞吐两版在噪声里 —— 这一条买的是少一次 malloc,不是吞吐,别拿它当性能优化记账。

新增断言 `normalizing_a_host_borrows_when_there_is_nothing_to_do`:普通主机名回 `Cow::Borrowed`;大写、端口、根点、`[::1]:8443` 仍旧都归一对;`foo:bar` 那种冒号后面不是数字的不许砍(`foo:bar` 是个怪主机名,不是 host:port,砍成 `foo` 就把它路由给了没人取过的站点)。

`tmp/x_alloc.sh` 留在仓库里(`docs/06` 的覆盖表加了一行:要先手动给 `mimalloc` 开 `debug` feature,量完关回去)。

回归:`cargo fmt --check` 干净、`cargo clippy --all-targets` 0 lint、`cargo test` 201(200 + 1)、`m2 268`、`m3 273`,全 0 失败。

### 6.14 站点证书一次装完(P2 的 `CertStore` 那条,已执行)

`CertStore` 是握手随时读的表,`insert` 每来一张证就 clone 整张 `BTreeMap` 再 store 一次 —— 对「ACME 完成一单、装一张证」是对的形状。但 `install_site_certs` 拿它逐个名字装 `sites[].tls`:N 个名字就是 N 次全表 clone(O(N²) 次 Arc 增引用)与 N 次换表。更要紧的是**换 N 次表意味着握手可以落在两次插入中间**,看见一份装到一半的配置:某个站点的证还没轮到,它拿到的是「刚才表里有的东西」,而紧跟其后的收回可能已经把那样东西删了。

`retain_owned(keep)` 与那 N 次插入本来是一个动作(装上这一批、收回上一批),现在合成一个 `replace_owned(owner, entries)`:一次 clone、一次 store,被收回的名字照样返回给日志;`install_site_certs` 先把候选收进 `Vec` 再一次换表。`retain_owned` 没有别的调用方,删掉。

断言:`a_reload_replaces_only_what_the_configuration_owns` 改走 `replace_owned`,并加一条「这一批装上的名字(`fresh.test`)与收回的(`dropped.test`)在同一次换表里都成立」;`Origin::Acme` 与 `Origin::Listener` 那两条断言不动(收回只碰 `Config` 那一批是这条设计的关键)。

回归:`cargo fmt --check` 干净、`cargo clippy --all-targets` 0 lint、`cargo test` 201、`m2 268`、`acme 66`、`h2 20`、`ws 44`,全 0 失败。

### 6.15 静态 keepalive 那一格差在哪里(查完,代码不动)

6.11 表里 static keepalive 是 174 474 对 92 791(−47%),logged 那格 −57%,比别的格差得远。这一格从 6.2 起一路在追(66.9k → 97.8k),`docs/11` 的说法是「再往下的差距是 pingora 每请求建 session 与解析的用户态时间,不在 orbweb 这一层」—— 一直没数。这轮把它数出来。

`tmp/x_cost.sh`(入库):同一份基准 fixture、同样的 keepalive 负载(`ab -c 50`),但按**整次请求数**取数(4 × 50 000,不是 20 000 的一小段),报每请求 CPU(脚本自己起的那个进程树里所有线程的 utime+stime 差 ÷ 请求数)、占用核数、上下文切换次数。`CASE=ret|tiny` 从 fixture 里长出一个 `return:` 站点(4688 / 3 字节)把固定成本与响应体、文件切开;`XAA` 塞 20 个 32 字节的请求头就量出每个请求头的价钱;`STRACE=1` 数系统调用(要容器带 `--cap-add SYS_PTRACE`,挂不上时脚本自己会明说)。

| 配置(都是 `ab -c 50 -k`) | rps | CPU µs/请求 | 占用核 | 切换/请求 |
| --- | --- | --- | --- | --- |
| nginx 静态(2 worker) | 190 224 | 5.90 | 1.12 | 0.10 |
| orbweb 静态(threads 2) | 81 358 | 23.25 | 1.89 | 0.01 |
| orbweb 静态(threads 4) | 120 359 | 29.50 | 3.55 | 0.05 |
| orbweb `return:` 4688 B | 102 909 | 18.20 | 1.87 | 0.01 |
| orbweb `return:` 3 B | 115 523 | 16.15 | 1.87 | 0.01 |
| orbweb 静态 + 20 个请求头 | 68 205 | 28.10 | 1.92 | 0.01 |
| nginx 静态 + 20 个请求头 | 185 127 | 7.05 | 1.31 | 0.08 |

拆出来的钱(orbweb,threads 2):

- **固定 16.15 µs** —— 3 字节的 `return:` 站点:不碰磁盘、不分配 body、每请求只有 3 次系统调用。而 nginx 连文件带 `sendfile` 一共 5.90 µs。这 10 µs 就是 `docs/11` 那句话指的东西,现在它有数了:hyper 解析请求 + 建 `Request`/`HeaderMap`、路由、建 `ResponseHeader`、pingora 的 session 与两趟写、keepalive 循环。
- **响应体 +2.05 µs**(4688 B)—— 一次 4.7 KiB 分配 + 拷进用户态 + 第二次 `sendto`。nginx 的头走 `writev`、体走 `sendfile`,体不进用户态。
- **文件 +5.05 µs** —— `open` + `fstat` + `read` + `close`,都在 worker 上(6.2 那轮已经定过这个不该交给阻塞池)。nginx 也是每请求 open+stat,但没有「读进用户态」这一步。
- **每个请求头 243 ns**(nginx 58 ns)—— 20 个头 orbweb 多花 4.85 µs,nginx 多花 1.15 µs。`HeaderMap` 每个头一次哈希一次挂链,nginx 是在缓冲区里线性扫。

排除掉的解释,每条都是量出来的:

- **不是系统调用数量**:orbweb 静态 7.03 次/请求(`recvfrom`/`openat`/`statx`/`read`/`close`/`sendto`×2),nginx 6.1 次(`recvfrom`/`openat`/`newfstatat`×1.1,其中一次 `ENOENT`/`read`/`writev` 头/`sendfile` 体);而 `return:` 站点只有 3 次仍然是 16.15 µs。
- **不是异步唤醒抖动**:0.01–0.05 次上下文切换/请求,请求在处理它的那个线程里跑完,没有跨线程交接。
- **不是一把全局锁**:threads 2 → 4 时占用从 1.89 核升到 3.55 核、rps 从 81.4k 升到 120.4k(+48%),每个 worker 线程从 0.96 核降到 0.85 核 —— 活真的分开了,这一格是被每请求 CPU 顶住的。
- **不是分配**:45 次/请求 ≈ 1 µs(6.13 数过)。
- **不是客户端先撑不住**:nginx 那侧再加一个 ab 进程能抬到合计约 400k(两个 ab 各约 200k),orbweb 两个 ab 各 25 连接合计仍是 72k —— 加客户端不加量,顶住的是服务端 CPU。

口径的两条纠正:

1. `-n 20000 -c 50` 那一小段看不出线程扩展性(短窗口里 threads=4 与 2 几乎一样),按 4 × 50 000 连续跑才显出 +48%。
2. 同一台 VM 上持续压(2.5 秒)比一段一段压(0.2 秒)低约 15%(81.4k 对 6.11 表里的 92.8k)—— 6.11 那张表的绝对值是「一段一段」的口径,格与格之间可比,别拿它跟别的口径对撞。

明码标价的两笔(记 P2 候选,这轮不动):

- **响应合成一趟写**:省掉第二次 `sendto` 与一个包,约 2 µs/请求(静态那一格的 8%)。要改 pingora 的 h1 写路径(它把 header 与 body 分两次写),不在 orbweb 这一层。
- **小热文件的字节缓存**:省掉 `read` 与那次分配,约 3–4 µs/请求(静态那一格的 15%),nginx 的 `open_file_cache` 是同类。这条在 orbweb 手里,但要处理失效(mtime 与大小变化)和内存上限,而 `cache:` 那层已经证明「命中几乎不要钱」—— 等静态命中成了主流量再做。(做了,见 6.18:省下的比 3–4 µs 更多,因为连 `open` 与 `fstat` 也一起免了。)

验证:没有代码改动。`tmp/x_cost.sh` 的五个 CASE 各跑一遍全出数(上表就是那批输出),`STRACE=1` 在这台缺 `CAP_SYS_PTRACE` 的容器上走的是「挂不上就明说」那条分支;脚本与 `docs/06`、`docs/11` 的更正随这批入库。

### 6.16 下游 keepalive:先给连接封顶,顺手记下 nginx 与 pingora 的源码对照

问题是「nginx 与本项目在 keepalive 处理方式上的区别,从源码说」。读完 nginx 1.31.6 与 pingora 0.9.1 之后落了两件小事,其余记在这里。

**落地一:`server.keepalive_requests`,默认 1000**

pingora 那边的字段是 `HttpServerOptions.keepalive_request_limit`,它自己的文档写着 "Unlike nginx, the default behavior here is no limit"(`apps/mod.rs:77-85`),而 orbweb 从没设过 `HttpServerOptions` —— 一条下游连接只能等客户端关。而空闲连接不是免费的:它带着 `DEFAULT_L4_READ_BUFFER_SIZE` 64 KiB 读缓冲 + 1460 B 写缓冲(`protocols/l4/stream.rs:363,370`),复用循环把整个 `Stream` 连缓冲一起交给下一个请求(`services/listening.rs:190-199`),而 nginx 在 `ngx_http_set_keepalive` 里把读缓冲 `ngx_pfree` 掉了(`src/http/ngx_http_request.c:3468-3480`,注释写的就是空闲连接的内存足迹)。

接法:`src/main.rs` 里 `service.app_logic_mut()` 拿到 `HttpProxy`,写它那个公开字段 `server_options`(`http_proxy_service` 走 `HttpProxy::new`,里面是 `server_options: None`;新版的 `ProxyOptions` 在 0.9.1 还没有)。`HttpServerOptions` 是 `#[non_exhaustive]`,只能从 `default()` 填字段。

计数差一:pingora 数的是「还能复用几次」,减一发生在把连接交给下一个请求时(`HttpPersistentSettings::apply_to_session`,`apps/mod.rs:152-`),所以那边给 N 会服务 N+1 个请求。配置数的是「服务几个请求」,与 nginx 的 `keepalive_requests` 同义,代码里差一成 `N-1`。一条连接上连发数到 `Connection: close` 实测:配 2 → 恰好 2 个请求;配 1 → 恰好 1;不配 → 恰好 1000。`tmp/m2_check.sh` 加了一条钉住它(m2 的 fixture 里配 4,断言 `keep-alive,keep-alive,keep-alive,close 4 200` —— 第 4 个响应关连接,第 5 个换连接后照样 200)。这个键是 `--upgrade` 级(建服务时读一次),已进 `reload.rs` 的 server 指纹;那个元组撞到 `Debug` 的 12 元上限,把两个 keepalive 键并成了一个元素。

**落地二:基准里给 nginx 补上游复用**

`tmp/bench_linux.sh` 生成的配置之前是 `proxy_pass http://127.0.0.1:PORT`,没有 `upstream {}` 块。nginx 的上游连接缓存是 `ngx_http_upstream_keepalive_module` 的 `keepalive` 指令(`src/http/modules/…:93`),不写就每请求新建回源连接;pingora 默认按 `peer.reuse_hash()` 复用(`connectors/http/v1.rs:45-64`,池子大小就是 `upstream_keepalive_pool_size`)。所以 6.11 的 proxy 两格量的是「orbweb 复用回源」对「nginx 每请求重连」。补上 `upstream bench { server …; keepalive 64; keepalive_requests 1000; }` + `proxy_http_version 1.1` + 空 `Connection` 之后重跑(同一容器、同一 fixture、`ab -n 20000 -c 50`、三取中位):

| 格 | 连接 | nginx 之前 | nginx 补复用 | orbweb | orbweb 相对 |
| --- | --- | --- | --- | --- | --- |
| proxy | 新建 | 48 479 | 41 628 | 38 192 | −8%(之前 −20%) |
| proxy | keepalive | 52 122 | 140 821 | 48 808 | −65%(之前 −4%) |
| cache | 新建 | 2 832 | 3 060 | 38 710 | ×12.6 |
| cache | keepalive | 3 600 | 3 612 | 48 164 | ×13.3 |

静态与 logged 四格与 6.11 同向(nginx 169.1k / 197.7k,orbweb 95.7k / 85.4k;nginx 的 logged 格本来就自相矛盾,6.11 记过),改动只落在反代两格。cache 两格 nginx 还是 3k 那个量级(16 ms/请求),与上游复用无关 —— 它是磁盘上的缓存文件那一类,6.11 已经这么记。

要改口的话就一句:**反代 keepalive 那一格之前说「−4%,基本打平」不成立**。补上 nginx 本来就有的上游复用之后是 −65%,上游复用是 nginx 的 `keepalive` 指令给的,不能算我们少花的钱。新建连接那格反而从 −20% 收窄到 −8%(nginx 补复用之后自己慢了 14%:回源不再每请求新建,但下游仍是每请求一条)。`docs/11` 基准那行已按这个更正。

**keepalive 的 timeout 这一层我们动不了**

- pingora 在 `apps/mod.rs:346` 给每个 session 写 `set_keepalive(Some(60))`(注释 "default 60s"),但每个请求解析时 `respect_keepalive()`(`protocols/http/v1/server.rs:798`)对 HTTP/1.1 走 `set_keepalive(Some(0))` = `KeepaliveStatus::Infinite`,因为 `Keep-Alive: timeout=` 的解析还是 TODO:`get_keepalive_values()` 直接返回 `(None, None)`(`:762`)。`Infinite` 分支读下一个请求头时**不加任何定时器**(`:225`,旁边就是 pingora 自己的 `FIXME: this should only apply to reads between requests`)。
- `set_keepalive` 是私有函数(`:704`),公开的只有 `set_keepalive_reuses_remaining`;`HttpServerOptions` 里只有 h2 的 `h2_idle_timeout`。所以「空闲 75 秒自己断开并把缓冲交出去」在 orbweb 这层没有入口 —— 要往 pingora 提(加一个 h1 空闲超时,或者把 `Keep-Alive: timeout=` 解析补上)。
- 能做的替代按代价排:①请求数封顶(已做);②`ProxyHttp::persist_connection_context` / `on_connection_reuse` 里带一个连接年龄,超过窗口就在下一个请求上发 `Connection: close` —— 这是 nginx `keepalive_time` 的语义,nginx 判它本来就是请求粒度(`ngx_http_core_module.c:1391-1400`),但掐不掉一直闲着的连接;③`TcpSocketOptions` 的 OS keepalive 探针只能掐死半开的对端,掐不死活着但闲着的。
- nginx 那三个上限与收尾的默认值(`ngx_http_core_module.c:3980-3994`):`keepalive_timeout 75s`、`keepalive_requests 1000`、`keepalive_time 3600s`、`lingering_close on` / `lingering_time 30s` / `lingering_timeout 5s`;pingora 侧没有 lingering,`grep linger` 在 pingora-core 里是空的。

**其余四条对照(只记,不动代码)**

- **交接**:nginx `ngx_http_set_keepalive` 把请求对象当场 `ngx_http_free_request(r, 0)`,`c->data = hc` 只留一个连接结构,读 handler 换成 `ngx_http_keepalive_handler`(`ngx_http_request.c:3352`、`:3580`)—— 空闲期没有请求对象、没有任务、没有栈帧。pingora 是一条连接一个 tokio task(`services/listening.rs:232`),复用就是 `while let Some(event) = reuse_event`(`:190-199`)里每请求重建 `ServerSession`(`apps/mod.rs:341-366`),连接级状态走 `HttpPersistentSettings`。再往上一层:nginx 有 `c->idle = 1; ngx_reusable_connection(c, 1)`(`:3547`)把空闲连接让给别的 worker,pingora 在同一处留的是 `// TODO: … consider spawn() the next event on another thread`。
- **每请求的容器**:nginx 一个 `ngx_create_pool(request_pool_size = 4096)` + `ngx_pcalloc(ngx_http_request_t)` + 两个 `ngx_list_init`(headers 20 槽、trailers 4)+ `ctx`/`variables` 数组,全在同一池里,请求缓冲来自连接本身(`r->header_in = hc->busy ? … : c->buffer`,`:571-640`)。pingora 每请求建 `Request`/`HeaderMap`,而且每个头额外存一份原始大小写 `CaseHeaderName(Bytes::copy_from_slice(buf))`(`pingora-http/src/case_header_name.rs:34`,写进两张 map 在 `lib.rs:880-895`)—— 6.15 那「每个请求头 243 ns 对 nginx 58 ns」就是这里。
- **写侧**:nginx 头 + 体一条链交 `c->send_chain(c, r->out, limit)`(`ngx_http_write_filter_module.c:299`),Linux 上 `ngx_output_chain_to_iovec` 把内存部分拼成 iovec 一次 `writev`,头在文件前面就设 TCP_CORK 再 `sendfile` 送体(`ngx_linux_sendfile_chain.c:87-155`,注释明写 TCP_CORK 与 TCP_NODELAY 互斥);空闲交接时反过来 uncork 并 `ngx_tcp_nodelay`(`ngx_http_request.c:3532-3544`)。pingora 头一趟 `write_all`(`v1/server.rs:655`)、体一趟。两边都 `TCP_NODELAY`(`listeners/l4.rs:431-433` 对 nginx 的 `tcp_nodelay`),所以差别不是 Nagle,是少一次合并写。
- **回源侧**:见上面落地二。

口径提醒:读的是 nginx 1.31.6 的源码(host brew 那份),容器里实测跑的是 Debian 的 1.22.1。上面 `ngx_reusable_connection` 与 `keepalive_min_timeout` 是 1.25.5+ 才有;其余(空闲读缓冲释放、75s/1000/3600s 的默认、lingering、cork + sendfile、池分配)1.22 都有。

验证:`cargo test` 201 全绿、`cargo clippy --all-targets` 0 warning、`tmp/m2_check.sh` 269 全绿(含新增那条封顶断言);封顶值 2 / 1 / 不配三档各起一个进程实测一条连接服务 2 / 1 / 1000 个请求;`tmp/bench_linux.sh` 重跑一遍(上表),静态与 logged 四格与 6.11 同向。`docs/03` 补了键与那条 unknown-field 报错(它顺带把之前漏写的 `auto_tls` 也补齐了),`docs/11` 加了「下游空闲连接不超时」一行并更正了基准那行。

### 6.17 一条空闲连接的读缓冲:64 KiB → 16 KiB(已执行)

6.16 记下「一条下游连接活着就带着 64 KiB 读缓冲」,这一条是能动的:pingora 的 `ListenerConfig::l4_buffer(L4BufferSettings)` 与 `Service::add_listener` 都是公开的(`listeners/mod.rs:274`、`services/listening.rs:140`),orbweb 之前走 `add_tcp`/`add_tls_with_settings`,没经过它。新键 `listen[].connection_read_buffer`(字节数,`--upgrade` 级,已进 listener 的结构指纹),默认值 `DEFAULT_CONNECTION_READ_BUFFER = 16 KiB`。

量法(一次性脚本 `/work/measure_buf.sh`,不入库):两个进程各一张口 —— 释放下来的内存留在 mimalloc 的缓存里,同一个进程里量第二次读到的是高水位而不是分配。`threads: 2`、静态站、`/proc/<pid>/status` 的 VmRSS 差 ÷ 2000 条**只 connect 一个字节都不发**的连接(pingora 在 accept 之后的 `UninitializedStream::handshake` 里就调 `set_buffer`,所以一条字节都没到的连接也已经把缓冲拿走了 —— 这正是它和 nginx 的区别所在)。吞吐是同一份 fixture 上 `ab -n 20000 -c 50 -k` 两轮。

| 读缓冲 | KiB/条空闲连接 | 2000 条的增量 | `ab` 两轮 RPS |
| --- | --- | --- | --- |
| 64 KiB(pingora 默认,改前) | 91.3 | 182 MiB | 75 243 / 81 998 |
| **16 KiB(现在的默认)** | 43.2 | 86 MiB | 74 829 / 81 213 |
| 4 KiB | 29.9 | 58 MiB | 71 793 / 81 826 |

- **91.3 比 64 大**:一条连接不止读缓冲,还有 1460 B 写缓冲、`Stream` 本身、tokio 任务与 pingora 的连接簿记。所以这一格读的是「一条空闲连接总共值多少」,不是缓冲区本身的大小。
- **16 KiB 正好是一个 TLS 记录**(pingora 对自己默认的注释:SSL 层按 16 KiB 记录读,所以 L4 缓冲越大越省系统调用)—— 选它当默认,TLS 口不受这个选择影响,明文口每条空闲连接少要 48 KiB。nginx 那边的对照是 `client_header_buffer_size 1k` + `large_client_header_buffers 4×8k`,16 KiB 仍然宽。
- **4 KiB 再省 13 KiB/条,但没到白送的程度**:两轮里一轮 −4.6%、一轮持平。这台盒子单轮噪声有多大,看同一份 16k 配置另一次跑出的 58 228 / 63 354 就知道 —— 所以默认停在 16 KiB 这一档,更小的留给显式配置。
- **上传那一头也量了**:10 MiB 请求体、20 请求、4 并发、回源到 `tmp/echo.py`,三档在 160–323 rps 之间乱跳 —— Python 后端是瓶颈,这个样本量分不出差别。要说的是它**没有**证明「无代价」,只证明差别不在能看见的量级上。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 201、`tmp/m2_check.sh` 274(+5:小于 1 KiB 被拒并点名实际值、TLS 口写 8k 只 warn 且照样接受、1 KiB 读缓冲那张口上 6 KiB 的请求头答 200 且正文字节与文件一致)。改默认之后重跑内存量法:默认那一格 91.3 → **43.2 KiB/条**,与显式写 `16k` 的那一格一致 —— 默认值真的走到了那条代码路径。

### 6.18 小热文件的字节缓存:`server.file_cache`(已执行)

6.15 把静态那一格每请求 23.25 µs 拆开了:固定部分 16.15 µs、响应体 2.05 µs、**文件那一套 `open`/`fstat`/`read`/`close` 5.05 µs**。前两项在 pingora 手里,最后一项在 orbweb 手里 —— 这一条就是把它拿掉。

新键 `server.file_cache`(字节预算,`--upgrade` 级,和 `server.cache` 一起嵌在结构指纹的同一格里)。**不写就没有这张表**,静态路径每个请求照旧自己 `open` + `fstat` + `read`,于是文档里那句「校验符永远来自这一次请求」在默认配置下仍然成立。nginx 的同类 `open_file_cache` 也是不写指令就完全没有。

新模块 `src/filecache.rs`:进程一张表(`global`/`handle` 与 `cache.rs` 同形),键是文件路径的字节,值是 `{整份字节, 读出来时的 FileMeta, 什么时候读的}`,窗口 `staticfile::CACHE_TTL` 那 1 秒,条目上限 4096,装不进预算先扔过期的、还是装不下就整表重开 —— 三条淘汰规则与 `staticfile::TtlTable` 一字不差,免得同一个进程里两套缓存讲两种脾气。命中只克隆一个 `Bytes`(引用计数),不拷字节。

静态路径的接法(`proxy::serve_file`):先问表,再问磁盘。

- 问的是**这次真正要发的那个文件** —— 旁边有 `.gz` 就问 `.gz`,所以压缩过的那一份也进表,`Content-Encoding` 与字节仍然说的是同一件事。`.gz` 的 `lstat` 保留(它证明那是普通文件而不是软链接),省的是后面的 `open`+`fstat`+`read`。
- 只把**一次就读完的整份文件**放进表(`Opened.head` 覆盖整个文件才算),所以比一个读块大的文件永不进表,读到一半短了的也不进 —— 没有「半个文件」这种状态。
- `Opened.file` 因此变成 `Option`:缓存里那份没有描述符,整份都在手里的请求本来也就不去碰它(单区间、多区间都是从同一份字节里切)。两个用到描述符的地方改成需要时才拿,拿不到就是缓存自己报错了大小,`expect` 说清这条不变式。

代价说清楚:窗口之内被**就地改写**的文件,发出去的字节是旧的,`ETag`/`Last-Modified` 也是旧的 —— 两者一起旧,不会出现「新校验符配旧字节」这种更糟的组合。软链接换向(`current -> release-2`)本来就由路径解析那张 1 秒表管,这一条没有让它更旧。

量法(一次性脚本 `/work/measure_fcache.sh`,不入库):同一份 fixture(`bench_linux.sh` 那 4688 字节的 `bench.html`)、单站单进程、`threads: 2`,两个进程各一张口,`ab -n 20000 -c 50 -k`。**主指标是每请求 CPU**(`/proc/<pid>/stat` 的 utime+stime 差 ÷ 请求数,字段编号先用一个 1 秒忙循环对过:100 Hz 下读到 101 ticks)—— 这台盒子单轮吞吐能有 ±20% 的噪声(6.17 记过),CPU 不受别人抢 CPU 的影响。两轮换先后顺序。

| | 关闭 | 开启 |
| --- | --- | --- |
| 每请求 CPU(第一轮 / 第二轮) | 20.50 / 18.00 µs | **15.00 / 14.50 µs** |
| `ab` 吞吐(同两轮) | 100 299 / 106 175 rps | **136 683 / 136 231 rps** |

- 省下的 3.5–5.5 µs 与 6.15 标价的那 5.05 µs 同量级;CPU 少 25% 吞吐就多 25–30%,两条互相咬得上(1/18.0 → 1/14.0 = +29%),所以这不是「两次碰巧都好看」。
- 这一格的口径与 docs/11 那张 nginx 对跑表**不同**(那里四格共用一个进程、还有 nginx 与 ab 抢 CPU),100k 与 97.8k 只是接近,不是同一个数,别对撞。
- 与 `cache:` 那层不冲突也不重复:`cache:` 存的是**响应**(要站点开 `locations[].cache`,过一遍缓存键、校验、`X-Cache`),这张存的是**文件字节**,静态站点不开任何缓存也能用。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 208(+7:命中交出字节与元信息、窗口过去就是 miss、预算先淘汰过期的、全新鲜时整表重开、比预算大的不收、重写同一条不重复记账、非 UTF-8 文件名也是键)、`tmp/m2_check.sh` 286(+12:另起一个开了缓存的进程,断言第一份字节来自磁盘、窗口之内改写的字节还没进来、`ETag` 说的是发出去那份(答 304)、单区间与多区间都从缓存的字节里切、旁边有 `.gz` 时进表的是 gzip 那一份(两次都发 `Content-Encoding: gzip`,解开都是那个文件,`Vary` 也还在)、1.2 秒之后就是磁盘上那份、比整张表还大的文件照样流式发完)、`tmp/m3_check.sh` 274(+1:`server.file_cache` 是结构变化,`PUT /config` 回 409)。

### 6.19 拆 `cmd_run`:386 行的组合根收成五段(已执行)

`cmd_run` 是那种「读一遍装不下」的函数:pid 文件、fd 交接、响应缓存与字节缓存的预算、证书仓库、ACME、每个 listener 的服务、五个后台服务,全在一条直线上的 386 行里,而它的注释里散落着五条各自解释「为什么这一步必须在这里」。行为一个字没动,只是把它切成能单独读的块:

- `warn_daemon_only` —— 那两条「这个键只在 `daemon: true` 下生效」的警告。
- `plan_launch` → `Launch { opt, conf, previous, upgrade_sock }` —— pid 文件与 upgrade socket 的默认值、`ServerConf`、`upgrade_source` 与那条「没有可接管对象,直接新绑」的警告、`Opt`、`preflight`、写 pid 文件。整段仍在 `Server::new` 之前,因为 pingora 可能紧接着就 daemonize,`orbweb reload` 得先找得到人。
- `Shared` + `Shared::build` —— 进程级的东西(pools、limits、日志句柄、响应缓存、字节缓存、证书仓库、HTTP-01 与 ALPN 的应答表、ACME)一次性分配的那一段。原来散在四五条注释里的同一句话 ——「它随进程分配,所以这个键是 `--upgrade` 而不是热加载」—— 收成结构体上的一段。
- `build_listeners` —— 每个 listener 一段:站点表、`Orbweb`、`HttpServerOptions` 的请求数上限、`ListenerConfig` 的读缓冲与 TLS、缺证警告、`listen N: … site(s) on …` 日志;交出 reload 时要换的那些表。「哪些名字正在签发」的集合本来也只服务这里,跟着搬了进来。
- `log_sni` + `add_background_services` —— reload / config watch / acme / admin / maintenance 五个后台服务。

`cmd_run` 剩 **72 行**,读下来就是「加载 → 拒绝不能工作的 → 起 pingora → 建共享件 → 每 listener 一个服务 → 后台服务 → `run_forever`」。唯一的写法变化是 `match { Ok(_) => …, Err(e) => return fail(e) }` 换成 `?`(错误集合原样上交,`fail` 仍在 `cmd_run` 里);日志句子、错误句子、启动顺序、`--test`/`--upgrade` 的分支全在原处。

验证:这是纯可读性改动,所以查的是「启动路径的每一条端到端都还是原样」—— `cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 208,加全套:`m2 286`、`m3 274`、`cache 145`、`metrics 55`、`logs 36`、`h2 20`、`watch 25`、`ws 44`、`acme 66`、`dns01 32`,全绿。

### 6.20 静态替身认 `.br` 与 `.zst`(已执行)

`staticfile::gz_sidecar` 只会往路径后面拼 `.gz`,`serve_file` 也只在算出来这一档是 gzip 时才去要它,`Content-Encoding` 那句更是硬写的 `"gzip"` —— 于是三种编码都开的 location 上,brotli 客户端永远拿当场压的那份,运维在构建产物里放好的 `.br` 白放。

改法:替身名跟着编码走 —— `staticfile::sidecar(path, coding)`,gzip→`.gz`、br→`.br`、zstd→`.zst`,`dcb`/`dcz` 没有替身约定(orbweb 对它们也没有编码器)就不给名字,答案就是配置文件点名的那个文件。要哪一个由 `coding_for` 算出的那一档决定;`precompressed` 从 `bool` 换成 `Option<&'static str>`,`Content-Encoding` 写它而不是写死的 `gzip`。普通文件/非软链接那道判定、多段区间整个发出去、`Vary`、校验符与 `Range` 按替身自己算,全部照旧。`server.file_cache` 的键是真正发出去的那个路径,三种替身各自占一行,不用动。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 209(新增替身命名:三种编码各自的名字,`dcb`/`identity` 不给名字)。端到端 `m2 296`(新增 7 项)、`m3 274`、`cache 145` 全绿。新增那 7 项的判据是**字节相同**而不是「压过了」—— 当场压也是压过了:替身里装的是**另一个文件**的编码流(`.br` 装 `sidecar-br-src.txt` 的 brotli 流),所以发出来的 body 与替身文件 md5 相同才说明真用了它;编码流由 orbweb 自己压出来,机器上不用装 brotli/zstd 命令行。另外断言 `Content-Length` 是替身的大小、不带 `Accept-Encoding` 的客户端仍拿明文、旁边没有 `.gz` 时 gzip 客户端压的还是明文(gunzip 解回原文对得上)。

### 6.21 一条连接能活多久:`server.keepalive_time`(已执行)

6.16 记下 nginx 的三个客户端连接上限(`keepalive_timeout 75s`、`keepalive_requests 1000`、`keepalive_time 3600s`),当时做了第二个。这一条做第三个:连接总寿命,默认同样是 1h。

先把三件事查清楚(`pingora-core-0.9.1`、`pingora-proxy-0.9.1`):

- **连接年龄是免费的。** L4 digest 的 `established_ts` 在 `Stream::from(TcpStream)`(accept 那一刻)写下(`l4/stream.rs:644-655`),h1 复用是把同一个 `Stream` 交给下一个 session、digest 从同一对象重建(`protocols/http/v1/server.rs:1450-1470` → `apps/mod.rs:347-351`),所以年龄不会在复用时被重置;h2 更直接,一条连接一个 `Arc<Digest>`(`apps/mod.rs:296-302`)。代价:它是 `SystemTime`(NTP 会挪),而 `TimingDigest::default()` 是 `UNIX_EPOCH` —— 缺了它 `elapsed()` 给出 56 年,必须挡(一年以外当作未知)。取法:`session.as_downstream().digest()?.timing_digest.iter().find_map(...)?.established_ts.elapsed()`,`[0]` 恒为 L4(`digest.rs:235-236` 规定层序从下往上)。
- **不用自己记账。** 0.9.1 有每连接的用户数据槽(`persist_connection_context` / `on_connection_reuse`,`proxy_trait.rs:522-544`,仅 h1,h2 是空操作),但按年龄判定不需要状态,两个回调都没实现。原先设想的「按 `SocketAddr` 记账 + 找连接关闭回调清理」整条不做:ProxyHttp 层没有连接关闭回调(`on_connection_close` 之类在 0.9.1 里不存在,`HttpServerOptions` 里也没有任何寿命字段),真要做得手包一层 `ServerApp` 包住 `HttpProxy`。顺带记两个坑:`SocketDigest::socket_cookie()` 在非 Linux 返回 `Ok(0)`(开发机是 darwin,不能当表键),`peer_addr()` 会被 NAT 与端口回收撞。
- **回 `Connection: close` 只有一个手段:** `session.set_keepalive(None)`(`protocols/http/server.rs:313-322`,枚举层是 pub,经 proxy `Session` 的 `DerefMut` 可达 —— 6.16 记的「`set_keepalive` 是私有函数」只对 `HttpSession::set_keepalive` 成立)。那句头是 pingora 写响应头时按 `will_keepalive()` 自己 `insert_header` 的(`v1/server.rs:846-859`),而 `insert_header` 替换同名全部值(`pingora-http-0.9.1/src/lib.rs:215-231`)→ **必须在响应头写出之前设**,`logging` 里设只能阻止复用、头里仍写 `keep-alive`。`respect_keepalive()` 在所有 ProxyHttp 回调之前就跑完(`v1/server.rs:423` ← `read_request`),所以回调里设的 `None` 不会被翻回去。据此清掉一处无效写法:`respond_text` 里手工 `append_header(CONNECTION, "close")` 会被改成 `keep-alive`,而它本来也不打算关连接(那是 ACME 验证的答复,CA 会复用连接),删掉并写明理由。h2 侧 `set_keepalive` 是空操作、没有 GOAWAY 入口 → 这个键只管 h1,与 `keepalive_requests` 同一条边界。

落地:`server.keepalive_time`(humantime,默认 `1h`,`0` = 不限)→ `Orbweb` 一个 `Duration` 字段(与服务一起建立,所以进 `structural_parts`,嵌在 `upstream_keepalive_pool_size`/`keepalive_requests` 那一格里 —— 元组已到 12 元素上限)→ `early_request_filter` 里 `!is_zero() && connection_age(session) >= 限值` 就 `set_keepalive(None)`。语义与 nginx 一致:跨过那条线的请求正常答完,然后连接收尾;判的是年龄不是空闲。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 209。端到端 `m2 296`(新增 3 项:同一条连接两个请求都在 1 秒之内 → `keep-alive keep-alive open`;跨过配成 `1s` 的那条线 → `keep-alive close closed`;配成 `0s` 的连接跨过多长时间都还复用)—— 两个进程各配一个值,`tmp/kat.yaml` / `tmp/kat0.yaml`,18102/18103,跑完即杀。`m3 274`、`cache 145`、`acme 66`(`respond_text` 那处删改影响的就是 ACME 那条答复)全绿。`server: unknown field` 那句实测文案多了 `keepalive_time`,docs/03 的引文跟着改了(顺带补上 6.18 漏掉的 `file_cache`)。

### 6.22 配置 watcher 被文件系统叫醒(已执行)

`server.watch_config` 一直是纯轮询:周期是正确性来源(`config_changed` 对「当前配置来自哪些文件」取 size+mtime 指纹,一次 `stat` 不会漏编辑),但周期同时就是延迟 —— 配 `30s` 就是手工存一次文件平均等十五秒。这一条把延迟拿掉,周期原样留着兜底:Linux 上用 `inotify` 盯住那些文件所在的**目录**,事件一到立刻做同一次比对。

- **不加 `notify` 依赖。** 两个 mask、一次注册、一次 drain 就是全部的活,fd 反正要自己管;`src/fswatch.rs` 一个模块 250 行含测试,里面没有一层是转调别人。
- **盯目录不盯文件。** 编辑器「写临时文件 + rename 覆盖」会把 inode 从文件级 watch 底下换走,目录级 watch 看得见那次 rename。父目录去重(入口文件与它 include 的 fragment 常在同一目录),`orbweb.yaml` 这种相对路径的父目录是空串,归一成 `.`(单测 `a_directory_is_watched_once_however_many_files_live_in_it` 钉的就是这两点)。
- **kqueue 试过,删了。** 开发机是 darwin,本来想两边都给。`EVFILT_VNODE` 那套注册本身没问题(`kqueue()`/`open(O_DIRECTORY)`/`kevent()` 三步在探针程序里都返回成功),栽在下一步:tokio 在 BSD/macOS 上的驱动**本身就是 kqueue**,把 kqueue 描述符再注册进去 `AsyncFd::register` 返回 `EINVAL`(实测,不是推断)。接过去要再加一根管道与一个 parked 的阻塞线程,换来的只是开发机的延迟 —— 不值,代码里删干净并把原因写在模块头,`watch_check.sh` 的 macOS 分支反过来断言「两秒之内还没应用,而且日志不声称自己在盯目录」。
- **`AsyncFd::new` 在 tokio 1.55 已弃用**(缺 I/O safety),用 `AsyncFd::register`,SAFETY 注释说清描述符由谁持有。它要求 runtime 有 IO 驱动:pingora 每个 service runtime 都是 `enable_all()`(`pingora-runtime-0.9.1/src/lib.rs:468-470`),单测里也都在 `block_on` 内部构造。
- **踩到的真 bug:watch 永远装不上。** 第一版在 `start()` 里建一次事件源,而 `Applier::files()` 在第一次应用之前是**空的**(列表由 `apply()` 记账),于是 `directories()` 为空、`Backend::new` 返回 `None`、这个进程一辈子只轮询 —— 单元测试全绿(它自己传文件路径),容器里的 `watch_check.sh` 当场红了。改成每次醒来比一次目录集合、和已装的不一样就重装:第一次轮询记账完就装上,fragment 带来新目录也装上,内核把 watch 掉了(`changed()` 直接返回而不是睡着)也重装。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 212(macOS)/ 213(容器 Linux 容器,含 `a_write_in_a_watched_directory_wakes_the_waiter`:注册之后写一下,`changed()` 在 10 秒内返回)。`tmp/watch_check.sh` 27 项,**两个平台各 27 项**:新起一个 `watch_config: 20s` 的进程(18097,与主实例共用同一份 fragment),从写下 fragment 到那个进程开始服务新内容,Linux 断言小于 5 秒并断言日志出现 `watching 2 configuration directories for changes`,macOS 断言等满了周期(`slow`)且日志里没有那句话。顺带把 `watch_check.sh` 的 `BIN` 改成可外部指定、`tmp/watch.yaml` 的 `error_log` 改成相对路径,这样同一份脚本能在容器里跑。


### 6.23 三格补完:location 级 `redirect_https`、`fallback` 一条链、purge 整个缓存(已执行)

三件都是「功能在,只差一格」的那种,各自一句话说清缺的那格:

- **`redirect_https` 只有整站那一格。** 站点级那格跑在 location 匹配之前,所以「只跳一部分路径」必须拆站点。现在 location 上有同名的一格:只管**落进这条 location** 的明文请求,跑在**这条 location 的网关**之前(与站点级同一条理由:明文连接没有先认证一次的道理)。两条判定顺序:站点级先跑(两边都写就是站点说了算);同一条 location 上写了带 `status` 的 `rewrite`,那条更具体,以它为准 —— 这条优先级不是自然规律,是选的决定,`m2` 里 `/both` 那条钉着它(明文拿到 `302 /plain`,不是 `301 https://`)。`check` 的 warn 跟着搬:站点没挂明文 listener 时点名到 location(`site `app` location #0: ... every listener the site names terminates TLS ...`)。
- **`fallback` 只有 SPA 那一格。** nginx 的 `try_files` 是候选列表,orbweb 只有一个文件。现在 `fallback` 收字符串**或**列表(untagged enum,老写法逐字不变),按写下的顺序试,第一个存在的文件答复,一个都不在才是原来的 404;`StaticSite::fallback` 从 `Option<PathBuf>` 变成 `Vec<PathBuf>`,`fallback_decision` 从「试一次」变成「走一遍这条链」,仍然不递归。校验逐环查形状(老句子原样,`got` 里是那一环);空列表是新 error;「入口文件不在」那条 warn 改成**只有每一环都不在**才说(链里缺几环是常态,缺的那环就是让下一环接的理由),单文件的老句子逐字留着,全缺时换成 `no `fallback` file exists, every miss here will still 404: <逗号分隔的路径>`。
- **purge 只能按 URL/前缀/站点。** 发完新版本想全清,得先 `GET /status` 数这台进程服务哪些名字。`POST /cache/purge` 现在认第四个目标 `{"all":true}`(匹配器就是 `|_| true`),`all: false` 不算目标、与什么都不给一样被拒;那句「四个目标互斥」的文案跟着长了(实测原文已进 docs/07)。页面那侧的清理卡片加了第三段「整个缓存」,选中时输入框禁用。

验证:`cargo fmt --check` 干净、`clippy --all-targets` 0 lint、`cargo test` 212(新增 `fallback_chain_hands_over_to_the_next_candidate`:两环都在时第一环赢、第一环不在时第二环接住、全不在与「那一环是目录」都还是 404)。端到端 `m2 309`(新增 13 项:链的运行时两格 + `check` 的三种新句子与「有一环在就不吵」+ location 级跳转 6 项)、`cache 150`(新增 5 项:`all` 清掉多站点的存量、`entries_left` 归零、`all: false` 被拒、新文案在列)全绿。`m2` 的 TLS 断言要 `part.test` 在测试证的 SAN 里 —— 不在就握手直接失败(orbweb 按名字给证,没这个名字就没答案),SAN 生成条件与 `-addext` 都加了它。UI 侧 `pnpm test` 117、`tsc -b` 与 `oxlint` 干净。


### 6.24 响应缓存的磁盘后端(已执行)

body 一直跟着进程走:重启即空,`stale-while-revalidate` 与 `stale-if-error` 两个窗口在刚重启完的那段时间都帮不上忙(docs/02 里那条就是这个意思)。这一格把 body 挪到文件里,新键 `server.cache.dir`。

- **索引留在内存,只有 body 落盘。** 命中判定是每个请求都要问一次的事,索引放盘就是每个可能命中的请求先付一次 `open`;索引常驻的量是每条几 KB(序列化后的 meta 加未哈希的 URL 文本,`purge` 要按它找),一万条几 MB,比它省下的系统调用便宜。于是 `max_bytes` 在配了 `dir` 之后是**磁盘**预算(算的是文件大小),那份索引另计 —— 这句写进 docs/03,不然运维会以为它管的是内存。
- **一个 `Store` trait,两个后端。** `Store: Storage + Send + Sync` 只加 orbweb 自己问的四个问题(`bytes_held`/`budget`/`entry_count`/`purge_matching`),`handle()` 改交 `&'static dyn Store`,`admin.rs`、`metrics.rs`、`reload.rs` 一行没动(只有 `purge` 的匹配闭包要标 `+ Sync`、改传引用)。`proxy.rs` 把 `store as &(dyn Storage + Sync)` 交给 `HttpCache::enable`(trait upcasting;`Box<dyn Store>` 要 `Store: Send`,否则 `static OnceLock` 不 `Sync`)。`MemoryCache` 为磁盘后端让出三个内部件:`put_with`(多算一笔 `extra`,淘汰时把被踢的键回调出去)、`purge_matching_with`(同一份回调)、`peek`。预算、LRU 索引、插入前淘汰、`replace_meta` 全是原来那一份 —— 磁盘后端只是把「body 在 `Bytes` 里」换成「body 在键算得出的那个文件里」。
- **文件里放什么。** `magic | u32×4(四个长度)| url | user_tag | meta 两半 | body`;文件名 `{dir}/{hex[0..2]}/{hex(primary_bin)}-{fnv(user_tag)}`,分 256 片,路径由键算出来,索引里不存路径。写入是「临时文件写完再 `rename`」,读者要么看到完整 body 要么什么都看不到;不 fsync(这是缓存不是数据库,掉电可能丢最后写入的几条)。
- **两个坑,都是键的组成没算全那一类。** ① `CacheKey::combined()` 不含 `user_tag`,文件名要是只按它算,同一 URL 的 gzip/br 变体会互相覆盖 —— 文件名带上 tag 的哈希,单测 `user_tag_variants_keep_their_own_bodies` 钉住。② `replace_meta` 原来按零件重算条目价格(`meta + body + primary`),内存后端与旧值相等,磁盘后端会把 `extra`(帧 + 落在盘上的 body)整个忘掉,于是每次回源校验之后索引都比实际小一截、淘汰推迟到多存了一条才开始 —— 改成「旧价格换掉旧 meta、加上新 meta」,两个后端一起对。
- **重建只读帧。** 第一版 `read_frame` 用 `fs::read` 读整个文件再解析,于是重启代价是「所有 body 的字节数」:2000 个对象、381 MiB 的目录要把 381 MiB 读一遍才建起索引。改成读 20 字节的帧头 + 按四个长度读那四段,body 长度 = 文件大小 - 帧 - 四段(release、页缓存热的实测:逐个读整个文件 58.9 ms → 只读帧 35.9 ms,完整 `open` 37.4 ms;冷缓存才是值钱的地方,读 3 MiB 而不是 381 MiB)。
- **重启读回时信谁。** 帧里四个长度是自述,文件长度是事实,存储的 `Content-Length` 是承诺:三者对不上就当场删掉并计入启动日志的 `N unreadable files dropped`(截断的文件解析得了、发出去却是半截 body,必须靠承诺那一栏才看得出来)。gzip 变体是 chunked、没有 `Content-Length`,那就信文件长度 —— 端到端专门有一格钉它:重启之后 gzip 变体还是 `HIT`、还是 `gzip`。文件被运维手工删掉(索引还留着)算 miss 并忘掉条目,不是把请求弄失败。
- **`dir` 是 `--upgrade` 设置**:已经打开的存储不能在活进程里从内存搬到目录,`structural_parts` 里 `&s.cache` 整块比的是 `Debug`,`dir` 自动进指纹(cache_check 有一格改 `dir` 看它被点名)。`check` 只看两件事:路径存在但不是目录 → error;目录只读、或 `max_bytes: 0` 配了 `dir` → warning(三句都是实测原文,进 docs/03)。

验证:`cargo fmt --check` 干净、`clippy --all-targets -- -D warnings` 0 lint、`cargo test` 224(新增 12 项磁盘单测:往返、重启读回、变体互不覆盖、超限不留文件、淘汰删文件、回源校验改写帧且新 freshness 读得到、`seek` 落在 body 上、截断文件被丢、文件被手删变 miss、pingora 那条 `purge` 也删文件、帧自述、键到路径的映射)。端到端 `tmp/cache_check.sh` 170 项(新增 20 项:另起一个用 `dir` 的进程,断言 body 落成文件、临时文件不留、重启后 `HIT` 且没回源、启动日志说读回 2 条、没有一条被判为读不懂、gzip 变体重启后还是 gzip、purge 删文件、`dir` 指向文件被拒、`dir` 只读与 `max_bytes: 0` 各出一条 warning、改 `dir` 被 reload 点名)。Linux 侧:容器里 `cargo test --release` 225 项、`BIN=/target-linux/release/orbweb bash tmp/cache_check.sh` 170 项全绿(overlayfs 上的 rename 与 `Content-Length` 校验都和 APFS 一样)—— 顺带把 `tmp/{cache,h2,logs,m2,m3,metrics,ws}_check.sh` 的 `BIN=` 改成可覆盖(原先只有 `watch`/`upgrade` 认,容器里跑就是拿旧二进制在跑),并把 `sed -i ''`(BSD 写法,GNU sed 会把脚本当成空字符串)换成过临时文件的写法,不然这两格的断言在 Linux 上是假的。docs/02、docs/03、docs/04、docs/05、docs/06、docs/11 同步。

同一轮回归(macOS):`m2 309`、`m3 274`、`cache 170`、`metrics 55`、`logs 36`、`ws 44`、`h2 20`、`watch 27`、`acme 66`(flock)、`dns01 32`,全绿。

### 6.25 部署到部署机:攒着的 25 个提交上真机 + 开 `server.file_cache`(已执行)

12:52-13:00,`8088d10`(线上是 `adb1f6f`,中间 25 个提交:`file_cache`、`cache.dir` 磁盘后端、`keepalive_time`、inotify watcher、`.br`/`.zst` 替身、`fallback` 链、location 级 `redirect_https`、purge 整缓存、B1-B4 那批每请求开销、flake 那三条)。流程照 docs/05:`rsync` 源码(排除 `target`/`node_modules`/`tmp`/`.git`,带上 `web/dist`,先 `cd web && pnpm build` —— `web/dist` 比 `web/src` 旧,直接拷会发旧 bundle)→ 部署机上 `cargo build --release --locked` **3m51s** → **新二进制先对线上配置跑 `check`**:`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid` → `install -m 0755` + `mv -f` → docs/05:230-242 的两段交接。产物 sha256 前缀 `705f964807709050`,26 263 736 字节。

**这次同时改了配置**:`server.file_cache: 8m`(静态路径的小热文件字节缓存,6.18)。它是结构性键(`reload.rs:97` 把它和 `server.cache` 放同一格),所以必须跟 `--upgrade` 同一次动 —— 正好在交接之前把它写进 `/etc/orbweb/orbweb.yaml`,新进程一起来就带着它。**回滚是二进制与配置一起回**:线上那个旧二进制不认这个键,拿改过的配置跑它是

```text
orbweb: /etc/orbweb/orbweb.yaml: server: unknown field `file_cache`, expected one of `threads`, …, `auto_tls` at line 23 column 3
```

两份备份:`/usr/local/bin/orbweb.prev-20261226`、`/root/orbweb.yaml.bak-20261226`。

交接实测(整段期间每 200ms 打一对请求:`http://127.0.0.1/` 带 `Host: www.backrun.cn`,加 `https://www.backrun.cn/` 用 `--resolve` 钉本机):

| 读数 | 结果 |
| --- | --- |
| 交接期间的请求 | **468 次,0 次不寻常**(2xx/3xx/4xx 都算寻常,`000` 连不上算不寻常);日志在部署机 `/tmp/deploy-probe.log` |
| 交接时间线 | 12:56:16 接棒进程起来、`SIGQUIT sent to pid 3108296` → 12:56:17 新配置生效、两个 listener 起来 → 12:56:36 旧进程 `SIGQUIT received, sending socks` / `listener sockets sent` → 12:56:41 旧进程 `Shutting down 0.0.0.0:443`/`:80`,同一秒新进程 `admin api on http://127.0.0.1:8088`。两个进程同时持有监听口 25 秒 |
| `bind_waiting` | 第三次在真机出现,等的是还没排空的旧进程,4 秒后拿到端口 —— 与 6.8 同一条,不是失败 |
| 归位核对 | `MainPID` = pid 文件 = **3143789**;80/443/8088 同一个 pid;`pgrep -a orbweb` 只剩这一个;drop-in 已删,unit 的 `ExecStart` 回原样 |

交接之后:`/status` `version 1`、`cache {budget: 67108864, entries: 0}`;`/certs` 六张(`sni_unmatched 0`),`days_left` 32~88;`/sites` 8 个全启用;`/logs` 的行还是那套字段(`listener=… site=…` 在);公网六个域名全 200 / `http/2` / `content-encoding: gzip`,backrun 两张 `server: orbweb`,rust-doc.com 那四个 `server: cloudflare`(Cloudflare 在前面,与 6.3/6.8 一致);新进程日志里只剩两条已知 warn:`no certificate for rust-doc.com`(apex 没 A 记录的真话)与上面那句 `bind_waiting`。

`tmp/upgrade_check.sh` 拿部署产物在部署机上重跑:**23 项全绿**。中间我又踩了一遍 6.8 记过的那个坑:只拷脚本没拷 `tmp/echo.py`,十个走反代的断言全红在 `502`(`13 checks passed, 10 failed`),拷上就绿 —— 检查产物留在 `/root/orbweb-check/`。

读数(口径写明,不与 6.8 的 59.7 MiB 对撞,那个是另一个 uptime):新进程 uptime 6 分钟时 `ps` 的 RSS **46.2 MiB / 18 线程**,同一刻 `systemctl show -p MemoryCurrent` = **33.8 MiB**。前者算共享的 text 页,后者是 cgroup 记的账,两个口径各是各的数。

四个记下的事:

- **`file_cache` 的观测面只有一行,而且只在 reload 时打**:启动没有它的日志行,`/metrics` 里也没有它的那一对(只有响应缓存的 `orbweb_cache_budget_bytes` / `orbweb_cache_bytes_held` / `orbweb_cache_responses_total`)。但 `orbweb reload` 会把两张表都报出来 —— `cache: 0 of 67108864 bytes held` 与 `file cache: 196607 of 8388608 bytes held`,后者就是这张表实际记了多少字节,所以**命中是看得见的,只是要敲一次 reload**。13:23 在部署机上先打六个静态请求再敲 reload,拿到 `file cache: 196607 of 8388608 bytes held`(192 KiB / 8 MiB)—— 这张表在线上确实装着东西;同一行的 `cache: 0 of 67108864` 也印证了下面那条「响应缓存空转」。要随时看得见,还是得照 `server.cache` 那一对加 gauge。
- **响应缓存在部署机上是空转**:`server.cache.max_bytes: 64m` 配着,但 `conf.d/*.yaml` 里没有一个 location 写 `cache:` —— `entries: 0` 不是刚重启才空,是本来就没有东西进得去。开哪个 location 是行为变化(内容新旧由缓存说话),没点头不动。
- **约 12-28 有一次真续期**:`book.rust-doc.com` 剩 32 天,窗口是到期前 30 天(`auto_tls: renewing 30d before expiry`)。这是新二进制上第一次真的自动续期,过两天看一眼 `/certs` 的 `days_left` 有没有回到 90 附近。待观察那条(自签证 2027-02-22 进窗口)不变。
- **一条与本次部署无关的既有错误**:13:00:54 `ERROR pingora_proxy] Fail to filter request: WriteError context: while writing h2 response to downstream cause: user error: unexpected frame type, status: 500, GET /images/favicon.ico, Host: book.rust-doc.com`。14 天内共 4 条(12-24、12-25 各一条,都在旧二进制上;12-26 两条一前一后),不是这 25 个提交带来的。分类是对的:指标里进的是 `status_class="err"`(1),不是 5xx —— 下游写失败就是没送出去;而它连访问日志那一行都没有(`Fail to filter request` 说的就是记那行日志的 filter 自己失败了)。像 Cloudflare 到源站那条 h2 流在响应写到一半时被 RST。

部署机上的完整记录:`/root/orbweb-deploy-issues.md`。

### 6.26 后台权限收成「只有一个账号 orbweb + 一个密码」(已执行)

三个口径先拍板:`when=replace`(彻底取代 `token`/`tokens`/`role`,不留兼容路径)、`form=password-only`(登录只有一个密码框,账号写死)、`persist=reuse`(配置目录里已有文件就复用,`--upgrade` 不掉登录;删文件再重启才是换密码)。追加需求一句:**「没有权限时无法浏览其它页面」**。

动机是那一套三样东西回答的是「谁在调 API」,可实际部署里只有一个操作者:页面要人手填 token、要区分只读/可写,审计里 `tokens#2` 没人看得懂,而 `no \`token\`` 那个匿名模式在真机上等于把改配置的口子敞开。

**删掉的**:`server.admin.token`、`server.admin.tokens[]`、`AdminToken`/`AdminRole`、`anonymous` 模式(那句 warn 一起走)、前端 sessionStorage 手填凭据那条路、`canWrite`/`writable` 的只读分支、`/whoami` 的 `role` 字段、`viewer` 写请求那档 `403`。**新增的**:`src/account.rs`(386 行,含 6 个单测)。连带后果,已接受:任何配了 `server.admin` 的进程都有密码;`/login` 无密码可对时从 `409` 变 `503`(只有随机数取不到才走到)。

`src/account.rs` 的取舍:24 字符、32 字母表(去掉 `0`/`o`/`1`/`l`/`i` 这些抄错的形状,念出来能敲对),120 bit,`openssl::rand::rand_bytes` 取低 5 位(32 整除 256,无偏,不需要拒绝循环);文件是 `<入口配置所在目录>/admin-account.txt`,两行纯文本(第一行账号名、第二行密码,`cat` 就能看;第一行是格式合法的别的名字就等于改账号名),先写 `.admin-account.txt.<pid>.tmp`(`create_new` + mode 直接开在 `open` 上)再 `sync_all` + rename + 目录补一次(照 `src/reload.rs` 的 `write_atomic` 与 `src/acme.rs:1062`)。**目录写不进去不让启动失败**:密码本次进程有效并说明 —— 一个写不下凭据文件的管理口是麻烦,不是代理该停机的理由。`server.admin` 是结构性键(`src/reload.rs:108`),所以这文件一个进程只写一次。

门只有一处:`web/src/router/BasicLayout.tsx` —— `!probed` → `<Spin/>`,`!who` → `<LoginScreen/>`,菜单、面包屑、`<Outlet/>` 都不渲染,所以深链接天然进不去,登录成功后当前 URL 就是原本要去的那一页。不是每个页面各判一次。

实测(console 与 API 的原文,docs 里就是照这些抄的):

| 情形 | 实测 |
| --- | --- |
| 首启(没写 `password`) | `orbweb: 管理员账号 orbweb,密码 <24 位>(随机的,24 位)` + `orbweb: 已写入 tmp/admin-account.txt(权限 600);删掉这个文件再重启就是换一个新密码`;文件 `-rw-------`,内容两行:第一行 `orbweb`,第二行密码 |
| 第二次启动 | `orbweb: 管理员账号 orbweb,密码沿用 tmp/admin-account.txt` + `orbweb: 删掉这个文件再重启就是换一个新密码`(不再打印密码本身) |
| 写死 `password` | `orbweb: 管理员账号 orbweb,密码来自配置 server.admin.password(不写文件)`,盘上不产生文件 |
| 目录 0500 | `orbweb: 密码写不进 <路径>(写临时文件失败:Permission denied (os error 13));它只在这次进程里有效`,启动行 `password generated, not written down (写临时文件失败:…)`,盘上不留文件 |
| 文件不是能读的 JSON | 换一个新的覆盖写回,启动照常,并说明读不出来 |
| `check` | 空串 → error ``server.admin: `password` is empty; drop the key to have a random one generated at start-up``;8 字符 → warn ``server.admin: `password` is only 8 characters; a generated one is 24``;旧的 `token:` → ``unknown field `token`, expected one of `listen`, `password`, `allow`, `real_ip_from`, `audit_log`, `ui` ``;`check` 不写账号文件 |
| API 形状 | 无凭据 `/status` 401;错密码 `/login` 401 `that is not the admin password`;`{"token":"x"}` 与空正文 422 ``expected `{"password":"<the admin password>"}` ``;对密码 200 `{"ok":true,"name":"orbweb","via":"session","csrf":…,"expires_in":86400}`;cookie `/whoami` → `via:"session"`,Bearer → `via:"password"`;带 cookie 无 CSRF 的 `POST /reload` → 403 原句 |

浏览器实走(managed Chromium,截图 `/tmp/ui-loggedout.png`、`/tmp/ui-deeplink.png`、`/tmp/ui-wrongpw.png`、`/tmp/ui-logged-in.png`、`/tmp/ui-after-reload.png`、`/tmp/ui-logged-out.png`):登出时 `/ui/` 与直敲 `/ui/sites`、`/ui/config` 都只有登录卡、**菜单项为 0**;错密码 → 红条是服务端那句英文原话;对密码 → 完整外壳(侧栏七项 + 顶栏 `orbweb` 绿标),且落在被拦下的 `/ui/sites`;`/ui/metrics` 刷新仍登录;点「退出」回到登录卡、菜单再次为 0。

验证(全在 macOS 开发机,口径与 6.25 的线上数不对撞):

| 检查 | 结果 |
| --- | --- |
| `cargo test` | **233 passed / 0 failed**(改造前 227,+6 来自 `account::tests`) |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `pnpm test` / `tsc -b` / `lint`(oxlint,仓库没有 eslint)/ `build` | **117 passed** / 0 / 0 / 通过 |
| `tmp/m3_check.sh` | **289 passed / 0 failed**(改造前 274;新增「the password nobody wrote」整段:隔离目录 18096/18095,`check` 不写文件、首启 0600/24 位/字母表、console 逐字、重启沿用、删文件换新且旧的 401、坏 JSON 自愈、写死不产生文件) |
| `tmp/m2_check.sh` / `acme_check.sh` / `watch_check.sh` | **309** / **66** / **27**,全 0 失败 |
| `cache` / `logs` / `metrics` / `ws` | **170** / **36** / **55** / **44**,全 0 失败 |

两件记下的事:

- **subagent 改端到端脚本会漏 helper 里的裸端口 curl**:`acme_check.sh` 第一跑 62/4 红,四处全在 `issue_b()` 与 `serial_of()` 这两个用字面量端口(8089/8088)的函数里 —— 按行找 `curl.*8088` 找不到它们。补上 `-H "$AUTH"` 之后 66 全绿。以后批量加认证头,要连 helper 函数一起看。
- **部署机上线前必须改配置**(实测:线上 `/etc/orbweb/orbweb.yaml:36` 是 `token: "<前缀隐去>"`,48 位 hex;`/etc/orbweb` 是 `drwxrwxr-x root orbweb`,入口文件 `-rw-r----- orbweb orbweb`;unit 有 `User=orbweb`、`ProtectSystem=strict`、`ReadWritePaths=/etc/orbweb /var/lib/orbweb /var/log/orbweb /run`)。`token:` 在这个二进制里是 `unknown field`,`ExecStartPre` 的 `check` 会直接挡住启动 —— 最省的改法是把键名换成 `password:`(值不动,48 位 ≥12 所以不 warn,现有脚本与页面都继续用同一个密码),或者删掉那一行让它生成,那样首次部署后要从 `journalctl -u orbweb -b | grep 管理员` 读密码。目录权限这边已经够了:组是 `orbweb` 且 `ReadWritePaths` 覆盖它,`admin-account.txt` 写得下去,不会每次重启换密码。

### 6.27 配置历史换成一份「上一次能用的配置」,页面上不再有版本号(已执行)

两个口径:`keep=one-snapshot`(盘上只留一份上一次能正常启动的配置,不做版本列表)、`ui=labels-off`(`v1`/`v2` 这些不再给用户看,`version` 只当 `ETag` 用)。用户原话是「删除管理后台的版本管理不需要v1、v2这些」+「删除所有历史,单需要上一次正确配置时的缓存,配置失败时启用上一次能正确启动的回退」。

**删掉的**:`Applier::history`(`Mutex<VecDeque<(u64, String)>>`,内存里最近 8 版,重启就只剩启动那一版)、`historic_text`、`GET /config/history`、`POST /config/rollback`、页面上的「配置历史」卡与回滚按钮、顶栏的 `v{version}` 标签、编辑页/配置页标题上的 `vN`、所有成功提示里的「配置版本 vN」。**新增的**:`<入口文件>.last-good/` 目录 + `last_good_dir`/`write_last_good`/`load_last_good`(`reload.rs`)、启动回退(`main.rs::cmd_run`)、`/status` 的 `fallback`、页面上的回退横幅(`web/src/components/FallbackNotice.tsx`)。

三个不那么显然的决定:

- **缓存是一个目录而不是一份文件。**线上配置是 `/etc/orbweb/orbweb.yaml` + `conf.d/`,只存入口文件那份会下一次启动栽在同一个坏 fragment 上,等于没救。目录里按相对路径摆好入口文件与它 include 的每个文件,那份入口文件副本在自己的目录里也能被完整读出来。副本的 mode 抄入口文件(配置里可能写着管理密码,新建的副本不能是 0644),先 `create_new` 把 mode 开在 `open` 上再走 `write_atomic`。
- **回退不「从缓存目录 load」,而是拿缓存的字节喂 `Config::load_with` 的读取替换。**配置里的相对路径按「写它的那个文件」所在目录解析(`config.rs:1323`、`1338`),直接去缓存目录里 load 会把相对证书与静态根指进缓存目录。替换读取之后 `Config.path` 仍是真正的入口文件,于是 `Applier` 的写目标、`GET /config`、watcher 盯的文件全都不用改,`tmp/fb_check.sh` 里那条「回退之后静态站点照样命中」就是在钉这一点。
- **刷新的时机卡在「成功」上。**每一次成功的启动刷一次(正在靠缓存顶着的进程**不刷** —— 否则那份坏文件会把救命的缓存覆盖掉),每一次应用成功之后刷一次(换表之后才写,没应用成功的配置不该变成下次回退的目标)。`check` 不写它。写不出去只 warn(`上一次能用的配置没写全(…)`),不撤销已经生效的配置。

界面顺带清掉的:`GET /status` 的 `listeners[].sites` 是按监听口算的,顶栏把它们相加,一个站点挂在明文 + TLS 两个口上就是两次 —— 3 个站点显示成「6 站点」;改成 `/status` 直接给去重的 `sites`。

实测(console 与 API 原文,docs 里照这些抄):

| 情形 | 实测 |
| --- | --- |
| 正常启动 | 缓存目录 `<入口>.last-good/` 出现,里面那份与盘上逐字节一致、mode 跟入口文件一致;`/status` 的 `fallback` 是 `null` |
| 入口文件改坏之后重启 | `orbweb: 入口配置 <路径> 起不来:<第一条校验错误>` + `orbweb: 改用上一次能正常启动的配置(缓存 <目录>),先把 <路径> 修好再 orbweb reload`,日志里一条 `error`;站点照样命中;`/status` 的 `fallback` 指向缓存目录;`GET /config` 返回的是盘上那份坏文件 |
| 修好之后 `POST /reload` | `200 {"ok":true,…}`,`fallback` 回到 `null`,缓存刷成新那份 |
| 没有缓存时改坏 | 退出码 1,原因里多一行 `<目录>: 没有可用的上一次配置` |
| 删掉的两个接口 | `GET /config/history` → `404` 空正文;`POST /config/rollback` → `404` |

验证:

| 检查 | 结果 |
| --- | --- |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `cargo test` | **236 passed / 0 failed** |
| `tmp/m3_check.sh` | **299 passed / 0 failed**(删掉回滚那一段 9 条,换成快照 4 条;`GET /sites` 的名单多一个 `two` —— 再没有东西会撤掉一次已接受的写入) |
| `tmp/fb_check.sh`(新增) | **19 passed / 0 failed** |
| `pnpm test` / `tsc -b` / `lint` / `build` | **119 passed**(+2 是回退横幅)/ 0 / 0 / 通过 |

一处记下的连带影响:`tmp/m3_check.sh` 里 `GET /sites` 的名单从 `frag,gone,one` 变成 `frag,gone,one,two` —— 从前那个 `two` 是被「回滚到版本 1」抹掉的,现在没有任何东西会撤掉一次已接受的写入,这正是这次改动的定义。

### 6.28 「新建站点」能选静态目录、路径前缀、勾 HTTPS(已执行)

一个口径:`form=three-shape`(弹窗管「先建起来」这一件事 —— 挂哪些监听口、这条 location 的前缀、这一条拿什么回;`try_files`/`cache:`/`access:`/限速还是编辑页的活)。用户原话是「先按1改,新建弹窗能选静态目录、path前缀、勾https」。

**后端只补了一个事实**:`/status.listeners[]` 多一个 `tls`。HTTPS 不能靠监听口的名字猜(`-tls`、`443` 都是写配置的人的口味),而页面上「同时挂 HTTPS」必须知道哪个口真的是 TLS 口。`ReloadableTable` 多带一个 `tls: bool`,`Applier::sites()` 换成 `listeners()`(返回 `(id, 站点数, tls)`;旧名字只有一个调用点,留着两个名字会撒谎)。这个字段不需要刷新:`listen[].tls` 在 `structural_parts` 里(按 listener 一条,含 `(&l.addr, &l.tls, &l.connection_read_buffer)`),开/关 TLS 是 `--upgrade`,新进程必然建新表。

**前端**:`newSite.ts` 的 `NewSite` 多 `path?`/`root?`,多出 `normalizePath` 与 `hasTlsListener`;`siteBlock` 的分支变成 `upstream` → `upstream:` / `root` → `root:` / 都没有 → 原样的 `return: 404`。弹窗多三样:「这个站点回什么」三选一(转发给后端 / 静态目录 / 先回 404)、「路径前缀」(`Input` 的 `addonBefore` 把 `/` 摆在框外)、「同时挂 HTTPS」勾选框。预览与提交走同一个 `toSite()`,所以「看到的这几行」就是「写下去的这几行」。

三个不那么显然的决定:

- **「同时挂 HTTPS」是从 `listen` 算出来的,不是第三个独立状态。**勾 = 所有 TLS 口都在 `listen` 里;点它就把 TLS 口整批加进去或整批拿掉。这样勾选框与监听口多选框永远不会互相打脸(手动在下拉里选上 `web-tls`,勾自己就亮了)。这个实例没有 TLS 口时勾不上,旁边写清楚为什么:要先在入口文件里加一个 TLS 口。
- **静态目录不写 `index:`。**`config.rs:836` 的默认就是 `["index.html","index.htm"]`,写出来只是噪音。但 `root` 与路径前缀的关系必须在框下说清:`root` 把整条路径接在目录后面(nginx 同义),前缀填了 `site` 就是找 `<目录>/site/…`,要前缀被去掉得把 `root:` 换成 `alias:`(`staticfile.rs:346`)—— 这一句不写,用户会以为静态目录 + `/site` 就是「把那个目录挂到 `/site`」。
- **`path` 的规范化放在 `newSite.ts`。**`/api/` 与 `/api` 在 orbweb 里是一回事,预览与文件必须同一个形状;前导也收一下,因为框外已经摆着一个 `/`,手快的人会再敲一个。

实测(预览实例 `tmp/ui-preview.yaml`,明文 18080 / TLS 18443,两笔都是页面上点出来的):

| 情形 | 实测 |
| --- | --- |
| 静态目录 + 勾 HTTPS | 预览就是 `- name: "demo-static"` / `listen: [web-tls, web]` / `- path: /` / `root: "../conf/conf.d/htdocs"`,没有 `upstream`、没有 `index`;toast `已新建站点「demo-static」,挂在 HTTPS 监听口上;这个 Host 的证书还要在证书页点一次「签发」`;`curl -H 'Host: static.demo.local' :18080/index.html` → `200 text/html 139`,同 Host 走 `:18443` 也是 `200 … 139`,目录里没有的 `nope.txt` → `404` |
| 后端 + 前缀 `api` | 预览 `- path: /api` + `upstream: "echo"`;`curl -H 'Host: api.demo.local' :18080/api/things` → `200`,`/` → `404`(这个站点确实没有 `/` 那条 location);toast 是原样的 `已新建站点「demo-api」`,没提证书 |
| 下拉里的监听口 | `web`、`web-tls · HTTPS`(标出来的依据是 `/status` 的 `tls`,不是名字) |
| 没有 TLS 口的实例 | 勾选框禁用,旁边是「这个实例没有配 TLS 监听口(入口文件里 `listen[].tls`),所以勾不了 https —— 要先加一个 TLS 口。」 |

验证:

| 检查 | 结果 |
| --- | --- |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `cargo test` | **236 passed / 0 failed** |
| `tmp/m3_check.sh` | **300 passed / 0 failed**(+1:两个明文监听口都自报 `tls=false`) |
| `pnpm test` / `tsc -b` / `lint` / `build` | **124 passed**(+5:静态目录块、后端与目录同时给、前缀写进 `path`、`normalizePath`、`hasTlsListener`)/ 0 / 0 / 通过 |
| 浏览器 | 两笔创建都在页面上完成,列表立刻出现(`demo-static` 的后端列显示「只回静态/return」),站点数 5(去重)、监听口 `web(5)、web-tls(4)` |

### 6.29 后端页能新建 upstream(写入要跨过结构性那一关)(已执行)

一个口径:`write-then-restart`(新建后端 = 写进文件 + 明说等重启;不假装热应用得到)。用户原话是「接着做3,后端页要能新建upstream」。

先量了一件事,它决定了整件事的形状:往文件里加一个 `upstreams:` 条目,`POST /check` 是 `200 {"ok":true}`,而 `PUT /config` 是

```
409 {"error":"upstream `probe` (added) changed; apply with `orbweb run --upgrade` (a reload applies sites, backend membership and per-upstream options)"}
```

**并且文件一个字没动**(实测 `grep -c probe tmp/ui-preview.yaml` = 0)。一个后端是一个独立服务(池 + 它自己的健康检查,`BG backends:<name>`),热加载建不出它;而 409 的语义是「先验后写,任何一步失败都不碰文件」。两条都对,合起来却把页面钉死:页面永远建不出后端。所以缺的不是一个新接口,是**「结构性改动也允许写进去」这个选项**。

**后端**:`Applier::apply_or_stage(text, actor)` —— `apply_locked` 多一个 `stage` 参数,结构指纹不一致时不再 `Err(Structural)`,而是走 `staged_write`:原子写文件、把 watcher 的基准挪到新内容、版本 +1、审计一行,回 `Applied::staged`(就是 `changed_parts` 那些名字)。`PUT /config` 认 `X-Orbweb-Stage: 1` 走这条路,响应多 `applied:false`、`restart_required:true`、`structural:[…]`;不带这个头的调用方看到的还是原来的 409。`GET /sites` 多一个 `pending_upstreams`(文件里的 `upstreams` 键减去有池的名字)。

**前端**:`appendEntry.ts`(从 `newSite.ts` 里抽出来的「按缩进找块尾」+「段里有哪些名字」,站点与后端共用)、`newUpstream.ts`(`upstreamBlock` / `appendUpstream` / `toServers`)、后端页的「新建后端」弹窗(名字 + 服务器表 + 实时预览 + 带 stage 的写入)与表底下那条黄条。

四个不那么显然的决定:

- **不新增 `POST /upstreams`。**`PUT /config` 的「读整份文件 → 插一块 → `check` → 带 `If-Match` 写回」已经是新建站点走的那条路,再加一个接口就是两套鉴权、两套 ETag、两套审计;缺的只是允许结构性改动落盘,那是一个选项不是一个资源。
- **`ETag` 从此是「那份文件」的代数,不是「已应用」的代数。**暂存写入让版本 +1:文件的字节确实动了,标签不动就等于让客户端拿旧标签匹配到新内容。`precondition` 里那句「版本只在有东西被应用时才动」的注释跟着改了。
- **watcher 的基准必须跟着文件挪。**不挪,这次写入在 `If-Match` 眼里就是「盘上有一处没应用的改动」,之后**每一个**写请求都吃 412,直到有人重启 —— 实测过:第一版没挪,`m3` 那条「暂存之后照常写得进去」直接红了。挪了之后仍然有的是 409(指纹记的是已应用那份,等待期内谁都应用不上),但那是点名 `upstream \`probe\` (added)` 的 409,不是「你的 ETag 过期了」。这也是页面的两个「新建」都带 stage 头、配置页的保存不带的理由。
- **`last-good` 不刷新,`pending_upstreams` 挂在 `/sites` 而不是 `/status`。**前者:没被应用过的配置不能成为下次启动回退的目标。后者:`list_sites` 本来就把入口文件整份解析一遍(站点的 `live:false` 就是它报的),而 `/status` 是顶栏每 5 秒轮询的那个,不该为它多解析一次文件。

实测(预览实例 `tmp/ui-preview.yaml`,页面上点出来的):

| 情形 | 实测 |
| --- | --- |
| 新建后端 | 预览 `"probe-api":` + `servers: ["127.0.0.1:18090"]`;toast `已把后端「probe-api」写进 tmp/ui-preview.yaml;它要 \`orbweb run --upgrade\` 才接流量`;黄条 `文件里还写了 1 个没生效的后端:probe-api`;`/status.upstreams` 仍是 `["down","echo"]`,`/sites.pending_upstreams` = `["probe-api"]`,文件里多了那两行 |
| 等待期内的写入 | 不带头的 `PUT /config` → `409` 且点名 `upstream \`probe\` (added)`(不是 412);带 `X-Orbweb-Stage: 1` → `200` + `applied:false`,注释照常落进文件 |
| 重启之后 | 新进程日志 `upstream \`probe-api\`: 1 backend(s)… health check passive only` + `Starting service: BG backends:probe-api`;表里 `3 个 upstream`、`probe-api 1/1 可用`、黄条消失、`pending_upstreams` = `[]` |
| 建完之后接着建站点 | 后端下拉出现 `down \| echo \| probe-api`;选 `probe-api` 建 `demo-probe` → toast 是原样的 `已新建站点「demo-probe」`(没有「等重启」那句,因为这次真的应用了);`curl -H 'Host: probe.demo.local' :18080/` → `{"backend": "app", …}`,`/sites` 里 `live: true` |
| macOS 上的 `--upgrade` | 直接失败并说明:`--upgrade hands listening sockets to the new process, which pingora supports on Linux only`(`main.rs:257`),所以本机用普通重启等效验证 |

验证:

| 检查 | 结果 |
| --- | --- |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `cargo test` | **238 passed / 0 failed**(+2:暂存写入留下文件、点名等重启的那项、版本走、`config_changed()` 不报幻影、`last-good` 不刷新;以及「能应用就照应用」) |
| `tmp/m3_check.sh` | **314 passed / 0 failed**(+14:上面那张表里的 API 侧事实,含「不带这个头还是 409」与「暂存之后照常写得进去」) |
| `pnpm test` / `tsc -b` / `lint` / `build` | **131 passed**(+7:`upstreamBlock` 两种写法、`toServers`、插入位置、`definedEntries`)/ 0 / 0 / 通过 |
| 浏览器 | 新建后端 → 黄条 → 重启 → 进表 → 新建站点选它 → 路由命中,全程在页面上完成 |

### 6.30 站点要能删除和复制(已执行)

一个口径:页面要能建也要能拆 —— 复制 = 照抄一份改个名字,删除 = 剪掉那几行并且说清没有撤销。用户原话是「接着做4,站点要能删除和复制」。

先量了两件事,它们把设计钉住:

1. `sites:` 空了不是合法状态。`sites:` 后面什么都没有(或 `sites: []`)的配置文件,`orbweb check` 回 `orbweb: no \`sites\` defined`、exit 1。所以「最后一个站点删不掉」不是产品决定,是校验早就写好的事实。
2. 分片里最后一个条目被剪掉之后,那个分片只剩一个空 `sites:`,合并配置照样解析(实测 `check` 通过)。所以删除不必往分片里补一个 `sites: []`。

**后端**只有一个端点:`DELETE /sites/{name}`,挂在既有的 `/sites/{name}` 路由上。它做的事是 `edit::site_span` 定位 + `edit::splice(text, span, "")` + 既有的 `write_file` —— 归属判定(入口文件还是 fragment)、`If-Match`、先验后写、被拒时把原文放回、审计,全是现成的,没有新路径。

**前端**是 `copySite.ts`(把 `GET /sites/{name}` 给的那几行改成副本:换 `name`、Host 填了才换、摘掉 `&anchor`、按目标文件里 `sites:` 的条目缩进平移,再走 `appendEntry`)+ `CopySiteModal` + 列表每行的「复制」「删除」。

四个不那么显然的决定:

- **删除走后端,复制走前端。**「哪几行属于这个条目」是 `edit.rs` 的既有能力(注释、单行 flow、跨行 flow、锚点、`- ` 单独一行都认),前端重做一遍一定漏;而复制的产物是一个**新条目**,插在段尾就行 —— 那条路(读整份文件 → 插一块 → `check` → `PUT /config`)新建站点与新建后端已经各走一轮,`appendEntry` 就是为它抽出来的。
- **副本是原文的复印件,不是重新生成。**`GET /sites/{name}` 给的就是文件里那几行,照抄只换名字才守得住「别人写的注释不洗掉」那条;重新生成会把 `cache:` 里夹着的那条注释丢掉,而那正是复制存在的理由(十几行的条目没人愿意手抄)。
- **Host 留空 = 沿用,不是删掉。**删掉 `server_names` 是「变成兜底站点」(校验会要它写 `default_site: true`),那是编辑页里 deliberate 的事,不该是清空一个输入框的副作用。
- **最后一个站点删不掉写在确认框里,而不是把按钮禁掉。**禁用的按钮只说明「点不动」,确认框里那句「这是文件里最后一个站点:orbweb 至少要有一个站点,所以这一条删不掉」说明的是为什么。

两个自己踩到的坑,都只有端到端才看得见:

- `copyInto` 第一版只返回块、没调 `appendEntry`,于是提交上去的「整份文件」就是一个站点块,`check` 回 `tmp/ui-preview.yaml: invalid type: sequence, expected struct FileConfig at line 1 column 3`。它的单测当时钉的是**错的实现**(跟着实现一起错),是页面上点出来的 —— 现在那条断言钉的是「原来的站点还在 + 副本在段尾 + 与 `appendEntry` 同一条位置算法」。
- 弹窗的 effect 依赖里放了 `existing`(列表页每次渲染现算的数组),而站点列表每 5 秒轮询一次,于是每 5 秒把用户正在填的表单洗一遍(实测:Host 填好,等一轮轮询就没了)。改成 `useRef` 读它、依赖只剩 `[open, 源站点名]`。

实测(预览实例 `tmp/ui-preview.yaml`,页面上点出来的):

| 情形 | 实测 |
| --- | --- |
| 复制 | 默认名 `preview-app-copy`;预览是那一条的原文(`cache:` 里那条中文注释、`response_headers:` 都在),改了 Host 之后 `server_names: ["app2.demo.local"]`;toast `已复制出站点「preview-app-copy」`;文件 diff 是**纯新增 13 行**;`curl -H 'Host: app2.demo.local' :18080/` → `{"backend": "app", …}`,原条目一个字不动 |
| Host 没改 | 弹窗里黄字 `Host 和原站点一样` + `副本接不到流量:同一个监听口上,先定义的那条站点说话。要么现在改,要么建好之后去编辑页改。`;改了 Host 黄字自己消失 |
| 删除 | 确认框 `删掉站点「preview-app-copy」?` + `定义它的那个文件里,这一条的几行会被删掉:tmp/ui-preview.yaml` + `没有撤销 —— 上一次能用的配置只在启动失败时才用。`;toast `已删掉站点「preview-app-copy」,改动在 tmp/ui-preview.yaml`;那个 Host 变 `404`;**文件与动手前逐字节相同**(`git diff` 空) |
| 只剩一个站点 | 确认框多一句 `这是文件里最后一个站点:orbweb 至少要有一个站点,所以这一条删不掉`,「删掉」按钮 `disabled=true`(DOM 上验的;`observe()` 不报这个属性,别信它) |

验证:

| 检查 | 结果 |
| --- | --- |
| `cargo fmt` + `cargo clippy --all-targets -- -D warnings` | exit 0 |
| `cargo test` | **238 passed / 0 failed**(没加单元:这个端点的全部行为都在「读文件—改—写回—应用」那条集成路径上,`edit::site_span`/`splice` 早就有单元覆盖) |
| `tmp/m3_check.sh` | **336 passed / 0 failed**(+22:412/404/剪掉那几行/注释与隔壁流式条目都留着/fragment 里的那条从 fragment 里剪/剪空的分片照样解析/最后一个删不掉且文件、版本、运行中的路由都不动) |
| `pnpm test` / `tsc -b` / `lint` / `build` | **149 passed**(+18:块式与单行流式、跨行写的 `server_names:`、`&anchor` 要摘、引号风格跟着原文、缩进平移两个方向、`copyInto` 给的是整份文件)/ 0 / 0 / 通过 |
| 浏览器 | 复制 → 命中 → 删除 → 404 → 文件回到原样,全程在页面上完成;顺带抓出上面那两个坑 |

### 6.31 校验错误要在编辑器里定位(已执行)

一个口径:422 的错误列表只说「哪里不对」,不说「在哪一行」,十几行正文里得用户自己找。用户原话是「接着做2,校验错误要在编辑器里定位」。

先量了四类真实错误,它们决定能做到什么程度:

| 实测的 422 | 里面有什么 |
| --- | --- |
| `the body is not a YAML document: could not find expected ':' at line 9 column 9, while scanning a simple key at line 8 column 9` | 行号,而且是**相对提交的那份正文**的(不是拼回去那份) |
| `site \`preview-app\` location #1: unknown upstream \`nosuch\`` | 序号 + 出错的值,没有行号 |
| `site \`demo-shop\`: needs \`server_names\`, or \`default_site: true\` to catch unmatched hosts` | 键名 |
| `tmp/ui-preview.yaml: sites[2]: duplicate field \`server_names\` at line 91 column 5` | 文件名 + 序号 + 行号(相对被检的那份文本) |

**后端零改动**,这不是偷懒:语义错误的行号后端给不出来 —— `Config` 是 serde 解析出来的结构,不保留 span,它知道「第 1 条 location 的 upstream 不存在」,不知道那行写在第几行。所以定位必然要在正文里找行;既然要写一个找行的东西,行号也一起在这里解析,`errors: string[]` 与每一句文案一个字不动(页面、`tmp/*_check.sh`、docs 都靠它们)。

**前端**三处:`locateError.ts`(`locateError(正文, 句子) → {line, column?, via} | null`,优先级 `at line` → 值/键 → 序号 → 条目开头 → 不指)、`YamlEditor` 多一个 `reveal(line)`(选中那一行、滚到中间、行号标红;标红连着「标它时那一行的内容」,正文一改就失效)、`ErrorList` 多 `text` + `onLocate`(解析得出来的那条前面挂「第 N 行」,悬停说依据)。站点编辑器与配置页各接一行,表单弹窗(新建站点、新建后端、复制)没有正文可指,不挂。

四个不那么显然的决定:

- **不上 CodeMirror。** textarea 画不出行背景,但「整行选中」既是高亮也是「直接能改」的起点,零新依赖 —— `YamlEditor.tsx` 的注释里早就写过不上它的理由,一行背景不值得多一坨依赖。
- **`while scanning …` 那个数字优先。** libyaml 一句话给两个数:`could not find expected ':' at line 9` 的 9 是它放弃的地方(下一行),`while scanning a simple key at line 8` 的 8 才是没写冒号的那个键。取第一个数会稳定地指到错误位置的下一行 —— 差一行比差十行更难发现。
- **值命中优先于 `location #K`。** 序号是 validator 数出来的条目边界:`location #1` 说的是第 2 条 location 的开头,而写坏的是它里面那行 `upstream:`。序号只在值与键都不在正文里时兜底。
- **认不出来就不挂按钮。** 指错行比不指更糟:用户会照着错的行去改。同理悬停写清依据 —— 按值找到的那一类可能命中第一处而不是唯一一处(报「重复的 `server_names`」时,第一处是原来那条)。

两个只有端到端才看得见:

- 值匹配一开始按「像不像字段名」分成两批找,于是 `echo` 这种回源池的名字被当成键去找 `echo:` 行,漏掉了 `upstream: echo` 那一行 —— 单测里我用的是 `nosuch`(它恰好不在正文里,走了兜底),没暴露。页面上一点指到条目开头才发现,改成每个 token 先当值找、再当键找。
- 「放弃修改」只清草稿,错误列表与红框留着,给一份**干净的**正文挂红框。现在两个一起撤。

实测(预览实例 `tmp/ui-preview.yaml`,浏览器里点出来的):

| 情形 | 实测 |
| --- | --- |
| 语义错 | 第 8 行 `upstream: echo` → `nosuch` → 保存 → 确认写回 → 列表里那条前面是「第 8 行」(不是 `location #1` 的条目开头);点它 → 整行选中 `        upstream: nosuch`、焦点回编辑器、行号 8 变红加粗 `rgb(190,48,62)` 而隔壁 7 还是灰的;悬停 `按错误里点名的值找到,可能是第一次出现的那一处`;改一个字标红自己失效 |
| 语法错 | 把那一行的冒号删掉 → 按钮「第 8 行」,对应 `while scanning a simple key at line 8 column 9`,不是扫描器放弃的第 9 行 |
| 整份文件 | 配置页插一个重复的 `server_names` → `sites[2]: duplicate field \`server_names\` at line 91 column 5` → 按钮「第 91 行」→ 选中 `  - name: "demo-shop"` 并滚过去(scrollTop 60) |
| 放弃修改 | 之前:错误列表 1 个、边框 `rgb(190,48,62)`;之后:列表 0 个、边框回到 `rgba(255,255,255,0.15)` |

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **166 passed / 0 failed**(+17:后端行号直接用、越界就不认、`while scanning` 优先、值成词才命中(`echo` 不命中 `echo-api`)、引号与方括号里的值也算、键名指键行而注释行不算、序号兜底、认不出来返回 `null`) |
| `tmp/m3_check.sh` | **338 passed / 0 failed**(+2:钉住地基 —— 正文解析不了的行号是**正文自己**的行号、语义错误带 `location #K` 这样的序号) |
| `cargo build` | 通过(后端代码没动;`cargo test` 与 `clippy` 因此没重跑) |
| 浏览器 | 语义错、语法错、整份文件、放弃修改四种都在页面上走了一遍;顺带抓出上面那两个坑 |

### 6.32 窄屏的壳、写之前的一句确认、写完的下一步、以及「为什么改」(已执行)

一个口径:页面上的东西要少而有用。用户这一轮两件事 —— ①「管理页面的导航栏手机端隐藏,展示样式照 本机一份参考样式目录 改」;②「然后完成所有后续任务」,即我此前列的 #6 启停开关加确认、#5 建完/复制完给下一步、#7 写请求带备注进审计。

**① 壳照 rtemp。** rtemp 是兄弟项目(Rust + antd 后台模版),它的窄屏做法是断点取 `lg`=992:宽屏常驻可折叠 `Sider`,以下整体离屏成抽屉 + 顶栏汉堡。orbweb 的 `styles/theme.ts` 注释里早就写着「窄屏那个离屏导航抽屉复用同一份」「BasicLayout 的 sticky 顶栏直接用它」—— 注释先于实现存在,这次是让注释成真。新增 `hooks/useAtLeast.ts`(照 rtemp 同名文件):`Grid.useBreakpoint` 首帧返回空对象,直接用它第一帧会按宽屏渲染再跳一下,所以回落到 `window.matchMedia`。`Sider` 自带的按宽度自动收起关掉了(`breakpoint={undefined}`):拖窗口调 DevTools 时侧栏不该自己玩消失。抽屉 `destroyOnHidden`(没开就不在 DOM 里),标题靠 `aria-labelledby` 指回侧栏那个品牌块。面包屑与「运行 N/3 站点」在 <768 不再显示,「没连上」永远留着 —— 那是唯一会说「你现在看到的不是实时值」的地方。

**② #6 开关要确认。** 开关写的是**文件**不是运行状态(改 `enabled:` 那一行,立刻生效),而「凌晨三点把站点摘下来」这只手也会点错。两处开关(列表与编辑器)包进 `Popconfirm`,Switch 的 `onChange` 去掉、`checked` 仍由数据控制 —— 不确认就不动,`onConfirm` 才发请求。文案点名改的是哪个文件、说「立刻生效,不用重启」,停用那一支补一句后果:「原来由它接的 Host 会落到别的站点上,没人认领就吃 404」。

**③ #5 建完给下一步。** 建完不是终点:挂了 TLS 口却没证书是「建完了但 https 打不开」的头号来源,复制出来的副本几乎总要再改 Host。原来只有一句三秒就消失的 `message.success`,改成 `App.useApp()` 的 `notification`(`duration: false`,带着按钮不许自己消失)+「去编辑这一条」(HTTPS 那一支再加「去签发证书」)。项目里第一次用 notification,理由与 `ErrorList.tsx` 开头那条老规矩同一个:决定不放 toast。

**④ #7 备注。** 头 `X-Orbweb-Note`,值是 `encodeURIComponent(文本)` —— 与既有 `X-Orbweb-Stage` 同形。**不走 body**:`PUT /config` 的 body 是 YAML 原文,塞不进一个字段。清洗(`note_text`):percent-decode → `\r`/`\n` 换成空格 → trim → 空即 `None` → 按**字符**截 200。落点两处:`Applier::record` 的审计 JSONL 多一个 `note` 键,以及 stderr 那一行**原句末尾**追加 ` note="…"`。为此 `Option<&str>` 沿 `apply` / `apply_or_stage` / `apply_file_edit` / `apply_watched` / `apply_inner` / `apply_locked` / `staged_write` / `record` 带下去,SIGHUP 与 watcher 传 `None`(信号没有可问的人)。前端每一处写入口都留了一行输入:diff 预览(站点编辑器与配置页共用一个组件)、新建站点、复制站点、新建后端、编辑后端、启停确认、删除确认。

五个不那么显然的决定:

- **备注必须进 JSONL,不只是日志行。** 我一开始把「审计」当成了 stderr 日志,派子代理去改日志尾巴,回来核对才发现本体是 `server.admin.audit_log` 那个 JSONL —— 而 docs/05 写着它是「磁盘上唯一的变更线索」,日志会轮转。原文一路带到 `record()` 才落盘;日志那一路保留,同一份文本两处都有。
- **没有备注就整个键不出现**,不写空串:每行都挂 `"note":""` 的审计文件答不出「哪些变更带了理由」这句话。
- **换行换成空格而不是删掉。** `a\nb` 与 `ab` 是两句不同的话;而换行必须消失 —— 一次变更伪造出第二行审计,是自由文本进日志唯一不可原谅的事。`%0A` 因此落盘成空格,断言直接数审计文件的行数。
- **原句一个字不许动。** 已有的 grep 靠的就是那句 `admin PUT /sites/one: configuration 3 applied by \`orbweb\``,备注只能挂在末尾;m3 里那条断言把「加头之前那一行」与「加头之后那一行」规范化后逐字比对。
- **不进审计的四个写端点也认这个头**(`POST /cache/purge`、`PUT /log/level`、`POST /certs/issue`、`PUT /account`):它们没有审计行可记,备注就只进错误日志。`POST /certs/issue` 原本一行日志都没有,给它补了成功/被拒两行 —— 不然「谁下的这一单、为什么下」无处可记。

顺手修掉一处文档失真:审计的样例行原来写的是 `json!` 的**书写顺序**(`ts,actor,version,from_file`),而 serde_json 的 Map 是 `BTreeMap`,盘上是**字母序**;换成实测原文两条(不带 `note` 与带 `note` 各一行)。

实测(预览实例 `tmp/ui-preview.yaml`,浏览器里点出来的;窄屏用 `page.setViewport` 390×844 + `isMobile`/`hasTouch`):

| 情形 | 实测 |
| --- | --- |
| 窄屏 390×844 | 没有 `.ant-layout-sider`,抽屉没开时它不在 DOM 里;汉堡 `aria-expanded=false`;顶栏只剩账号标签,无面包屑无站点计数;无横向溢出(内容宽 366)。开抽屉:面板 250px、`role=dialog` 的 `aria-labelledby` 指着品牌、7 个菜单项、遮罩 `rgba(0,0,0,0.2)` 点一下就关、点「后端」换页同时抽屉自关、触屏没有留在原地的 tooltip |
| 宽屏 1440 / 860 | 1440:侧栏 250px,折叠后 74px 且品牌只剩「o」;860:没有侧栏,但面包屑与计数还在;顶栏 computed `position: sticky` |
| 开关确认 | 点开关 → 弹确认且 `aria-checked` 仍是原值;文案 `改的是定义它的那个文件里的 \`enabled:\` 那一行:tmp/ui-preview.yaml;立刻生效,不用重启。`,停用多那句 404、启用没有;点「先不动」→ 文件一个字不动;点「停用」→ 文件写入 `enabled: false`、toast `「demo-shop」已停用`;再启用 → 回到 `enabled: true`,一圈走完 `git diff` 空 |
| 复制的下一步 | 换 Host → 校验并创建副本 → 屏幕上留着 `已复制出站点「preview-copy-test」` + 正文 `Host 换过了,现在就能用它打到这个副本。` + 按钮「去编辑这一条」→ 落在 `/ui/site/preview-copy-test`;Host 不改时校验先挡下 `server name \`shop.demo.local\` is claimed by both \`demo-shop\` and \`preview-copy-test\`` |
| 备注(浏览器) | 编辑器加一行注释 → 保存 → diff 里填 `实测:浏览器里写一句为什么` → 确认写回 → `git diff` 只有那一行注释(配置里没有 `note:` 这回事),服务端日志 `admin PUT /sites/demo-shop: configuration 2 applied by \`orbweb\` note="实测:浏览器里写一句为什么"` |
| 备注(不进审计那四个) | `curl -X PUT /account -H 'X-Orbweb-Note: 把后台名字还回 orbweb'` → `admin: account renamed from \`note-bot\` to \`orbweb\` over the Admin API note="把后台名字还回 orbweb"`,没有审计行(它本来也不推进版本) |
| 备注(审计 JSONL) | `{"actor":"orbweb","from_file":false,"note":"替甲站点换发版","ts":"2026-12-26T10:20:59Z","version":7}`;不带这个头的写:`{"actor":"orbweb","from_file":false,"ts":"2026-12-26T10:21:02Z","version":42}` —— 没有 `note` 键 |

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **170 passed / 0 failed**(+4:`noteHeader` 没填就整个头不发、中文必须 percent-encode、trim 掉两端空白、粘进来的换行被编码成 `%0A` 而不是留在头里) |
| `cargo fmt --check` / `cargo clippy --all-targets -- -D warnings` | 干净 / 0 |
| `cargo test` | **239 passed / 0 failed**(+1:`note_text` 的解码、`%0A`/`\r\n` 压平、纯空白等于没带、按字符截 200、日志尾巴格式) |
| `tmp/m3_check.sh` | **354 passed / 0 failed**(+16:中文备注进 `note` 键、`%0A` 变空格且审计只多一行、不带这个头就没有 `note` 键、250 字截到 200、被拒的写带备注回 422 且日志行尾有备注但不多审计行、原句逐字不动) |
| 浏览器 | 窄屏抽屉、开关确认(含取消不写文件)、复制的下一步跳转、带备注写入 → 服务端 ` note="…"` 四件事都实走;顺带发现 `PUT /account` 的备注也挂得上 |

### 6.33 监听口页:名字里带端口,以及「写了没生效」这件事得看得见(已执行)

一个口径:监听口改不动是事实,页面不该假装能。用户这一轮:「按c,加上监听端口页面,默认2条:80和433,创建或修改后orbweb run --upgrade」(433 是 443 的笔误),中途追了两句:「web和web-tls名称改成更直观的80端口和443端口」、「可以用中文名称吗」。

**先量:监听口为什么不能热创建。** `listen[]` 是结构性项 —— `structural_parts()` 逐条给 `listen \`id\`` 打指纹 `(addr, tls, connection_read_buffer)`,加、删、改地址、开关 TLS 全算结构性,`Reject::Structural` 在 `admin.rs` 映射成 409。但根因不在指纹,在 pingora:一个 `listen[]` 一个 `http_proxy_service`,`main.rs` 那个循环 `add_listener` + `server.add_service()` 全在 `run()` 之前,而 `Server::run(mut self)` / `run_forever(self)`(`pingora-core-0.9.1/src/server/mod.rs:626,642`)把 `Server` 整个搬走,`ServiceHandle` 只有 `name`/`add_dependency` —— **进程跑起来之后再没有登记服务的入口**,也就没有第二个 bind。每个 listener 还各带一张 `SiteTable`,热加载只换已存在的那些表。预览实例上实测:不带 stage 的 `PUT /config`(多一条 `web-extra` @ `127.0.0.1:18081`)→ `HTTP 409` + `listen \`web-extra\` (added) changed; apply with \`orbweb run --upgrade\` (…)`,文件一个字不动;带 `X-Orbweb-Stage: 1` → `HTTP 200 {"applied":false,"restart_required":true,"structural":["listen \`web-extra\` (added)"],"version":2}`,文件写进去了、版本花了、18081 上没人听。「按 C」= 接受重启,把 `orbweb run --upgrade` 当成明确的下一步,而不是在页面上放一个做不到的按钮。

**页面。** `web/src/pages/Listeners.tsx` + `web/src/listeners.ts`(纯函数 + 单测):表里一行是 `listen:` 段里的一条,列是「名字 / **在听** / **文件里写的** / TLS / 挂着的站点 / 状态」。状态四态各自说准:`在听`(文件与 socket 一致)、`只在文件里`(还没人听它)、`地址没生效`(在听的是旧地址)、`文件里删了`(socket 还开着,要重启才真停)。新建与改地址都走 `checkConfig` → `putConfig(candidate, etag, {stage: true, note})`,成功用 `notification`(`duration: false`)把命令原文 `orbweb run --upgrade -c <GET /status 给的 config>` 留在屏幕上可复制,并说明非 Linux 上它会在启动前退出、普通重启等效。黄条把对不上的那几条列在一起,同一命令再给一次。

**`/status.listeners` 多了 `addr`。** 没有它这一页就是假的:`/status` 原来只给 `{listen, sites, tls}`,把 `web` 的地址从 `:80` 改成 `:8080` 之后,那一行看着完全正常,而实际在听的是 `:80`。所以 `ReloadableTable` 多带一个 `addr`(结构性,不会在表活着的时候变,存着安全)+ `addr()` 访问器,`Applier::listeners()` 变成 `(id, addr, sites, tls)`,`admin.rs` 的 json 多一个键。

**名字。** 默认两条与两个快捷项叫 `80端口` / `443端口`(新建表单的初值就是它们),预览文件里的 `web`/`web-tls` 也改成 `18080端口`/`18443端口`(改完 `orbweb check` 打印 `listen 18080端口  127.0.0.1:18080 plain`,启动日志 `listen 18443端口: 3 site(s) on 127.0.0.1:18443 (tls)`)。中文名能用:后端对 `listen[].id` 只查非空与不重名,没有字符集限制,pingora 那边的服务名也不含它(两个口的服务名都是 `Pingora HTTP Proxy Service`)。前端那条 pattern 从「字母数字开头」放开到允许中文,`setListenAddr` 里把名字拼进 RegExp 之前先转义(`.` 是元字符)。

六个不那么显然的决定:

- **「默认2条」是新建的初值,不是表里的两行假数据。** 页面上谎报一个在听的东西,比少一行更糟;文件里没有就是没有。
- **修改只做 `addr:`。** 开关 TLS 要写整块 `tls:` 并涉及证书路径(`listen[].tls = {cert, key, h2}`),第一版不在页面上做,给一句「去配置页改那几行」的链接。改地址只替换那一条的 `addr:` 一行,保留原来的引号写法与行尾注释 —— 与后端 `edit.rs` 同一套规矩,注释不许被洗掉。
- **不开后端端点。** 项目里「新建」一直是客户端拼块(`appendUpstream`/`appendSite` + `PUT /config` 带 stage),「改」一直是行级替换;监听口两头都套用既有形状,`listeners.ts` 的 `parseListeners`/`appendListen`/`setListenAddr` 就是这一页的全部"接口"。
- **不给「点这里升级」按钮。** `orbweb run --upgrade` 是新进程连旧进程的 upgrade socket 要 fd,运行中的进程没法对自己做这件事(Linux 之外它直接拒绝)。给命令原文比给一个做不到的按钮诚实。
- **删掉了刚写的空态。** 原本给「文件里一条 `listen:` 都没有」准备了「建默认两条」按钮,写完才想清楚它到不了:一条监听口都没有的进程根本起不来(`orbweb check` 实测 `no \`listen\` endpoint defined` + exit 1),而 `/status.listeners` 永远至少一条,表格就不会空。删掉组件与 `appendDefaultListeners`,「文件里删了」那一态已经是它的替身。
- **`EditAddrModal` 换行时必须显式写值。** `form` 实例跨两次打开是同一个,`initialValues` 与 `resetFields` 都只认第一次挂载那一份 —— 给 A 敲过地址、「取消」、再打开 B,B 的框里躺着的是 A 的地址,而「校验并写入文件」会把 A 的地址写进 B 那一行。改成换行时 `setFieldsValue({ addr: 这一行的地址 })`,顺手清掉备注与错误。

实测(预览实例 `tmp/ui-preview.yaml`,浏览器里点出来的;`/status.listeners` 现在是 `{"addr":"127.0.0.1:18080","listen":"18080端口","sites":3,"tls":false}` 这种形状):

| 情形 | 实测 |
| --- | --- |
| 打开页面 | 「2 个监听口」两行都是 `在听`,TLS 那行悬停给出 `握的是 ../conf/certs/example.crt(一个口一张证书,按 SNI 挑站点证书是另一回事)` |
| 新建(中文名) | 快捷项 `443端口(TLS)` 一勾上,证书两个框就填好且 extra 写「抄自监听口「18443端口」,改成别的路径也行」;填 `18081端口` @ `127.0.0.1:18081` → 预览 `  - id: 18081端口 / addr: 127.0.0.1:18081` → 写入 → 通知 `已把监听口「18081端口」写进 tmp/ui-preview.yaml` + 可复制命令;表里那行 `没人听` / `只在文件里`;黄条 `有 1 个监听口与文件对不上,要重启才生效`;`git diff` 只有新增两行 |
| 改地址 | 弹窗 `此刻在听的是 127.0.0.1:18443` + `只替换文件第 37 行的 \`addr:\``(那一行确实是 37)→ 预览 `addr: 127.0.0.1:18443 → addr: 127.0.0.1:18444` → 写入后那行「在听 18443 / 文件里 18444」状态 `地址没生效`、黄条两条;`git diff` 只动那一行,`tls:` 块里的中文注释没动 |
| 换一行打开 | 给第 1 行敲 `127.0.0.1:9999` → 取消 → 打开第 2 行:框里是 `127.0.0.1:18443`(不是 9999),写按钮 disabled |
| 备注 | 日志 `admin PUT /config: 版本 5 写进文件但没应用(listen \`18080端口\`) by \`orbweb\` note="监听口页实测:改地址带备注"`;没填备注的那两次写入日志里没有 `note=`(整个头都不发) |
| 中文名跑起来 | `orbweb check`:`listen 18080端口  127.0.0.1:18080  plain`、`configuration is valid`;启动日志 `listen 18443端口: 3 site(s) on 127.0.0.1:18443 (tls)` |

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **187 passed / 0 failed**(+17:`listen:` 段的读(块式、`tls:` 块、注释与空行、单行流式、没有这一段)、写(接在段尾不动下一个顶层键、没有段就整段建、`h2: false` 才写)、改地址(只换那一行、保留引号与行尾注释、流式改段里的值、没那条就抛、中文名)、`pendingListeners` 的四态、默认两条) |
| `cargo fmt --check` / `cargo clippy --all-targets -- -D warnings` / `cargo test` | 干净 / 0 / **239 passed / 0 failed**(表带 `addr` 没有新增单测,行为由 m3 那四条端到端钉住) |
| `tmp/m3_check.sh` | **358 passed / 0 failed**(+4:staged 的地址搬家 `applied:false`、点名 `listen \`web\``、`/status` 仍报真正开着的那两个 socket、而文件里已经是新地址) |
| 浏览器 | 上表六行都是实走;新建与改地址各写一次,`git diff` 逐行核过,测完还原 |

### 6.34 站点行两个入口:「编辑」开弹窗,「配置」进整屏(已执行)

一个口径:同一件事(改这条站点在文件里的那几行)给两个入口,但只许有一份实现。用户这一轮:「站点的编辑改成新建站点那种弹窗样式,另外再加一个配置操作用于直接编辑配置文件」,追问后钉死三句:「目前编辑页面改为"配置"这个选项点击后进入的页面」、「这个路由移动到"配置"选项,弹窗编辑放到新建的"编辑"按钮事件」、「这个"配置"是站点的操作列中的按钮,和导航栏中的配置没有关系」,最后收口:「意思就是不要动其它页面,只改动站点这个页面」。

**改了什么。** `web/src/components/SiteEditorCore.tsx`(新)把 `pages/SiteEditor.tsx` 的编辑内核整段搬出来:取原文、草稿、`POST /check/site`、diff 预览、`PUT /sites/{name}` + `If-Match`、412 的两条出路、`X-Orbweb-Note` 备注、错误定位。两个口子留给外壳:`extra(state)` 往卡片右上角塞东西(整屏页塞启停开关,拿得到 `etag` 与忙闲),`onDirtyChange` 告诉外壳有没有没写的改动。`SiteEditModal.tsx`(新)= Modal + 顶部 `Alert`(点名文件与条目、说清只替换这一条)+ 内核 + 底部一个按钮。`pages/SiteEditor.tsx` 缩成薄壳:启停开关 + 「改名或删站点得动整份文件」那句路标。`pages/Sites.tsx` 的操作列变成 编辑(开弹窗)/ 配置(`Link` 到 `/site/<名字>`)/ 复制 / 删除,列宽 150 → 190。

五个不那么显然的决定:

- **抽核,不复制。** 弹窗与整屏改的是同一块,校验时机、412 的两条出路、备注头、错误行号口径这些规则各写一遍必然分叉 —— 分叉的代价是同一个错在两个地方给出两种说法。所以只留一份实现,外壳只管壳。
- **`/site/:name` 这条路由一个字不动。** 它就是「配置」按钮的目标页,通知里「去编辑这一条」也还跳它;`meta.ts` 的标题、面包屑、`NewSiteModal`/`CopySiteModal` 的通知因此全不需要跟改(用户明确要求只动站点这一页,而它们本来就落在新形状上)。
- **弹窗底部只放一个按钮。** 内核自带「校验」「保存…」,Modal 再摆一个「校验并写入文件」就是同一件事两个入口,还会让人以为底部那个才是正式的那一次;新建站点弹窗能那么做是因为它没有内嵌按钮。
- **有草稿时底部按钮改字为「丢弃并关闭」。** 关掉一个装着没写东西的弹窗,不该让敲进去的 YAML 无声消失 —— 整屏那一屏有「放弃修改」这条明确的路,弹窗里那条路就是关闭按钮本身,那就把它写清楚。
- **开关的 ETag 现取。** 启停开关写的是文件,而编辑器那一侧可能刚被 412 换过版本,所以从 react-query 缓存里 `getQueryData(["site", name])` 现拿,而不是外壳自己存一份;备注也跟编辑器那一笔分开,两次写入两个理由。

实测(预览实例 `tmp/ui-preview.yaml`,浏览器里点出来的):

| 情形 | 实测 |
| --- | --- |
| 打开弹窗 | 标题 `编辑站点「preview-static」`,顶部 `改的是 tmp/ui-preview.yaml 里 preview-static 的那几行:注释与键顺序原样留着,校验通过才写,写完立刻生效、不用重启` + `改名、删条目、动别的东西请用「配置」那一屏或直接改整份文件;这个弹窗只替换这一条。`;卡片标题就是那个文件,按钮 `放弃修改 / 校验 / 保存… / 关闭`,编辑器 10 行原文 |
| 写一次 | 加一行注释 → 「未保存」出现、底部按钮变 `丢弃并关闭` → 校验通过 → 保存… → `再校验一次 / 返回编辑 / 确认写回` → 备注 `弹窗编辑实测` → 确认写回 → `git diff` 只有 `+    # 弹窗实测`;日志 `admin PUT /sites/preview-static: configuration 2 applied by \`orbweb\` note="弹窗编辑实测"`;写完「未保存」消失、按钮回到 `关闭` |
| 「配置」 | 进 `/ui/site/preview-app`,卡片标题当时是 `tmp/ui-preview.yaml`(6.35 里改成站点名,路径挪到编辑器那一行),右上角启停开关在;点它 → 确认框 `改的是定义它的那个文件里的 \`enabled:\` 那一行:立刻生效,不用重启。` + `停用之后,原来由它接的 Host 会落到别的站点上,没人认领就吃 404。` → `已停用「preview-app」`,回列表那一行开关灭掉(ETag 现取没吃 412) |
| 窄屏 390×844 | 弹窗 367 宽、编辑器 233 宽 14 行、`关闭` 点得到;它被居中到屏幕外一点是因为这个页面本身横向 563 宽(表格撑的),既有的「新建站点」弹窗在同一屏是 `width 374 / left 95`,一模一样 —— 既有行为,不是这次带来的(这一条下一节 6.35 里修掉了) |

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **187 passed / 0 failed**(没有新增单测:抽核没有新逻辑,`runCheck`/`save`/412 那套是原样搬家,行为由浏览器实走钉住) |
| `cargo build`(UI 内嵌进二进制) | 通过;Rust 侧一个字没动 |
| 浏览器 | 上表四行都是实走;两次写入(加注释、停用)各一次,`git diff` 逐行核过,测完 `git checkout tmp/ui-preview.yaml` + 重启预览实例还原 |

### 6.35 手机上站点页不许横向撑开(已执行)

一个口径:「窄屏那个表格别让它横向撑开,你自己检查手机端」。

**先量。** 390 视口下 `documentElement.scrollWidth` 是 **563**;`<table>` 实测 **538**,正好等于五个固定列宽之和(监听口 110 + 路由 70 + 证书 96 + 启用 72 + 操作 190),auto 列被挤到没有宽度;563 = 538 + 卡片左右内边距。页面被撑开之后,弹窗是相对**文档**而不是可视区居中的,于是 367 宽的弹窗被摆到 `left: 98` —— 手机上看着像被切掉一半,这不是弹窗自己的毛病,是页面宽度骗了它。

**改了什么。**

- 表格加 `scroll={{ x: "max-content" }}`:九列**全在**,要划的是表格(1028 宽)而不是页面 —— antd 把 `overflow-x: auto` 放在 `.ant-table-content` 那个框上,页面宽度因此不动(390 视口下 `documentElement.scrollWidth` 就是 390)。
- 编辑内核的卡片头:antd 卡片头是 `title` 让位、`extra` 不让的一行 flex,四个控件能把标题挤成 `preview-st`。于是标题放**站点名**,文件路径改到编辑器那一行去说(`只改 ui-preview.yaml 里这一条;其余行原样写回`,宽屏给全路径),窄屏再把控件整排挪到卡片正文顶部 —— 标题、控件、路径各占一整行,谁也不挤谁。

两个不那么显然的决定:

- **列一列都不藏。** 我先做的是窄屏只留 站点 / 启用 / 操作、其余折进站点那一格,理由是「手机上要横着划才够到启用与删除」;用户看了手机截图直接推翻:「手机端下的表格改成:展示所有列,可以左右横向滑动」。折回来更诚实 —— 列是配置文件里真有的东西,页面上少一列就少一个能核对的事实,而滑动是手机上最自然的手势。
- **卡片头那两处照改,而且断点用 `useAtLeast("md")`。** 表格之外还有两处被同一行 flex 挤掉字:站点页的「3 个站点」被 200 宽的过滤框挤成「3 个站」,编辑内核的标题被四个控件挤成 `preview-st`。断点判定用项目里既有的 `useAtLeast("md")` 而不是 antd 的 `responsive` 列属性 —— 后者首帧 `Grid.useBreakpoint` 返回空对象,桌面上会闪一帧缺列的表(它当初就是为了侧栏那一下写的)。

实测(预览实例,浏览器里点的;`isMobile: true, hasTouch: true`;「需要滑」= `.ant-table-content` 的 `scrollWidth - clientWidth`):

| 视口 | 页面 `scrollWidth` | 表里的列 | 表格宽 | 需要滑 |
| --- | --- | --- | --- | --- |
| 390×844 | **390**(改前 563) | 九列全在 | 1028 | 688 |
| 360×800 | **360** | 九列全在 | 1028 | 718 |
| 320×568 | **320** | 九列全在 | 1028 | 758 |
| 768×900 | 768 | 九列全在 | 1028 | 310 |
| 1440×900 | 1440 | 九列全在 | 1116 | **0**(没有滚动条,列自己铺满) |

手指划表格:`touchStart(300,560)` → 往左 6 次 `touchMove` → `touchEnd`,`scrollLeft` 从 0 到 225(划多少走多少,不是翻页);划到底 `启用` 开关与 编辑/配置/复制/删除 都进可视区(`left/right` 都在 0..390 内),点「编辑」弹窗照开,`left 12 / right 12` 居中。卡片头:站点页标题 `3 个站点` 不再被裁(`scrollWidth == 容器宽`),过滤框与「新建站点」在窄屏落到正文顶部;编辑内核标题 `preview-static` 不裁,控件那一排在正文顶部。

验证:

| 检查 | 结果 |
| --- | --- |
| `pnpm exec tsc -b` / `pnpm lint` / `pnpm build` | 0 / 干净 / 通过 |
| `pnpm test` | **187 passed / 0 failed**(断点判定与表格滚动是渲染层的事,由浏览器实走钉住) |
| 浏览器 | 上表五行 + 手指划表 + 划到底点「编辑」都是实走;`cargo build` 只为把新前端嵌进二进制,Rust 侧一个字没动 |


### 6.36 表格的窄屏口径推到全部页面(已执行)

一个口径:「其它页面的表格手机端样式也改成和站点的表格一样」—— 不藏列、不折行,在自己的框里左右滑。

**改了什么。** 剩下那六个 `<Table>` 各加 `scroll={{ x: "max-content" }}`:`pages/Certs.tsx` 三张(已签发 / `planned` / `pending`)、`pages/Listeners.tsx`、`pages/Overview.tsx`(后端健康那张)、`pages/Upstreams.tsx` 两张(upstream 汇总 / 展开的后端)。加上站点页,七个表一口口径。
顺手修掉检查时撞见的另一处窄屏缺陷:`pages/Metrics.tsx` 两处卡片头(「响应延迟分位」「缓存命中率」)的 `<Space size={6}>` 加 `wrap` —— 卡片头是 `overflow: hidden` 的一行 flex,不 wrap 那句说明被裁掉半截,而且它在 hidden 容器里,连划都划不动。

实测(390×844,`isMobile`/`hasTouch`,八个页面逐个走):

| 页面 | 页面 `scrollWidth` | 表格需要滑 |
| --- | --- | --- |
| 概览 | 390 | 0(本来就放得下) |
| 站点 | 390 | 688 |
| 后端 | 390 | 199 |
| 监听口 | 390 | 497 |
| 证书 | 390 | 625 |
| 配置 / 日志 / 指标 | 390 | 无表格 |

「被裁掉」的元素一个都没有:遍历 `main *`,凡是比视口宽的就沿祖先找 `overflow-x`,落在 `auto` 的算能滑,落在 `hidden`/`clip` 之前没有落单的。两个附带结论:后端页那个 `127.0.0.1:18090` **不再折行**了(元素高 20 = 一行行高 19)—— 之前它被挤扁才折成两行,这条一直记在"已报告未修"里,这次顺带没了;回到 1440,四个表格页「需要滑」全是 0,桌面没有多出滚动条。

验证:`pnpm exec tsc -b` 0、`pnpm lint` 干净、`pnpm test` **187/0**、`pnpm build` + `cargo build` 通过(浏览器实走上表)。


### 6.37 「编辑」改成表单弹窗,整屏那一屏删掉(已执行)

用户口径三句话:删掉 `/ui/site/*` 这条路由;把现在「编辑」的事件挪到「配置」按钮上;「编辑」改成弹窗,内容是表单,把这条站点绑到和新建站点类似的 form 上,而不是直接编辑配置文件。

于是分工变成:**「编辑」= 表单弹窗(新),「配置」= 那几行 YAML 的弹窗(上一轮的「编辑」改名挪位),整屏那一屏和它的路由一起删**。

**改了什么。**

- `siteForm.ts`(新,315 行)+ `siteForm.test.ts`(新,18 项):表单值 ⇄ 条目文本的纯函数。`readSiteForm(block)` 读出 `server_names` / `listen` / 每条 location 的 `path` 与「回什么」;`applySiteForm(block, values)` 只重写**真的变了的行**。这与后端 `edit.rs` 是同一口径:按行区间替换,绝不"解析再序列化",否则注释与键顺序就没了。
- `SiteFormModal.tsx`(新):字段照 `NewSiteModal`(Host `Select mode=tags`、监听口多选 + 「同时挂 HTTPS」、前缀 `addonBefore="/"`、回什么三选一),多出一格「改哪一条 location」;写回走条目级 `POST /check/site` → `PUT /sites/{name}` + `If-Match` + `X-Orbweb-Note`,确认那一步直接复用 `DiffPreview`,所以 diff、412 两条出路、备注与「配置」逐字相同。
- `Sites.tsx`:「编辑」开表单弹窗,「配置」开 YAML 弹窗(标题改成「配置站点…」),站点名那一格也开表单(手机上划到行尾才够得着操作列);`NewSiteModal` / `CopySiteModal` 通知里的「去编辑这一条」从 `navigate("/site/…")` 改成 `onEdit(name)` 回调,由列表页开表单弹窗,点完把那条通知 `destroy` 掉。
- 删:`pages/SiteEditor.tsx`(94 行)、路由 `site/:name`、`meta.ts` 的 `SITE_EDIT` 与 `metaFor` 的前缀分支、`BasicLayout.tsx` 里给面包屑解站点名那 12 行、`SiteEditorCore` 的 `extra`/`EditorState`/`rows`(唯一调用者是那个页面)。
- 顺带:`NotFound.tsx` 那份手抄的地址清单改成从 `ROUTE_META` 现取(它还写着已删掉的 `/site/<名字>`,而 `/listeners`、`/logs`、`/metrics` 压根没列),按钮文案从「回站点列表」改成它真正去的「回概览」。

**不那么显然的几个决定。**

- **表单写回仍走 `PUT /sites/{name}`,不走 `PUT /config`**:前者按行区间替换,注释与键顺序留得住;后者是整份替换,表单不该碰整份。
- **站点名只读**:`PUT /sites/{name}` 要求正文里的 `name` 与路径一致(不一致 422),所以改名只能去「配置」,表单里那格灰着并写明原因。
- **多 location 一次只改一条**,并且明说:下拉把每条 `path:` 列出来,没选中的一个字不动。悄悄只改第一条是最坏的行为。
- **两种条目表单用不了**,弹窗里点名而不是给个空表:单行 flow 写法(`- {name: …}`)没有行可替换(启停接口在同一处也是这么拒绝的);没有 `locations:` 的条目没有前缀可改。
- `useWatch([])` 给的是**半份**对象(刚打开时字段还没落地),每个字段都得自己兜默认值 —— 少兜一个就在 `undefined.length` 上炸,这是本轮实测里唯一一个真崩溃。

实测(浏览器实走,1440 与 390×844):

| 动作 | 结果 |
| --- | --- |
| 改 Host(加 `www.demo.local`) | diff `+1 / −1`;`git diff` 只有 `server_names:` 那一行,条目上方的中文注释与 `listen:`/`index:`/`gzip:` 原样 |
| `preview-app` 选第 2 条 location,回什么换成静态目录 | `upstream: echo` → `root: "../conf/conf.d/htdocs"`,紧跟的 `cache:`(含其中注释)与 `response_headers:` 原样,第 1 条 `/down` 没动 |
| 写回前另一头 curl 写过一次(版本 1→2) | `有人在你读之后改过这份配置` + 后端原句 + `重新拉取(放弃我这份)` / `用我这份覆盖`;点前者后表单按文件重填 |
| 新建站点 → 通知「去编辑这一条」 | 通知消失(可见数 1→0),开的是表单弹窗并按那一块填好;随后删掉该站点,行数回到 3 |
| 直链 `/ui/site/demo-shop` | 404 那一屏,清单是从 `ROUTE_META` 现取的八条,按钮 `回概览` |
| 390×844 | 弹窗 374 宽左右各留 8,页面宽度 390,`.ant-modal-wrap` 可视 844 / 内容 1377 / 要划 533,划到底 `关闭` 与 `没有改动` 完整可点 |

验证:`cd web && pnpm exec tsc -b` 0、`pnpm lint` 干净、`pnpm test` **205/0**(基线 187 + 新增 18)、`pnpm build` + `cargo build` 通过;上表全部浏览器实走,`tmp/ui-preview.yaml` 测完 `git checkout` 还原。Rust 侧本轮没动。见 docs/09 的页面范围表(站点表单 / 站点配置两行)与验收。


### 6.38 日志页那一档不叫「错误日志」(已执行)

用户口径:「日志里的错误日志标签错误,改成系统日志」。

**改了什么。** `pages/Logs.tsx` 三处面向用户的文案:分段器那一档 `错误日志` → `系统日志`;站点筛选那句提示(「系统日志不分站点,所以选站点时只筛访问行」);断线丢行那句(「系统日志看 stderr(或 daemon 模式下的 `server.error_log`)」)。还有一处是检查时发现的同一句话:卡片底下那句计数 `(此刻:访问 0 行、错误 22 行)` → `系统 22 行`。

**为什么这个名字对。** 这一档背后是 `logger.rs` 收下并 `publish` 进环形缓冲的**全部**日志 —— `INFO`、`WARN`、`ERROR` 与慢请求的 `slow` 行都在里面(前台就是 stderr),`docs/07` 的日志接口一节写着 `slow` 行归 `error`。叫「错误日志」会让人以为只有出事才有内容,于是出事时才去看。**接口里的键名不动**:`GET /logs?kind=error` 与流的事件名 `error` 是契约(`tmp/logs_check.sh` 36 项按它验),改文案不改编法;`docs/07` 的端点表与 `docs/09` 的页面范围表各补一句「页面上这一档叫系统日志」。

实测(浏览器实走):分段器三段文案是 `访问日志 / 系统日志 / 两者`;点「系统日志」之后流里照旧出行(样本是 `[… INFO orbweb::pool] upstream \`echo\`: 1 backend(s)…`、`[… WARN pingora_load_balancing] Backend … becomes unhealthy`),站点筛选那一格按口径禁用;底下一句是 `orbweb 在内存里为每种日志留最近 500 行(此刻:访问 0 行、系统 22 行)。这条流从那里开始,更早的在日志文件里。` 前端 `tsc -b` 0、`pnpm lint` 干净、`pnpm test` 205/0、`pnpm build` + `cargo build` 通过。


### 6.39 访问日志那一行的时间挪到最前面(已执行)

用户口径一句:「日志里把访问日志的时间字段放到最前面」。

**改了什么。**`logging.rs::format_text` 先写 `[time]`,再写 `client - user`,后面照旧。落盘的一行:

```text
[26/Dec/2026:22:09:41 +0800] 127.0.0.1:64145 - - "GET /two HTTP/1.1" 200 10 "-" "curl/8.7.1" listener=web site=to-file location=/ upstream=- backend=- rt=0.000 ut=0.000 recv=0 attempts=0
```

**为什么这么改、代价在哪。**这是这一行唯一偏离 nginx `combined` 的地方,所以代价写清楚:拿 combined 解析器读它的脚本要跟着改(字段位置全变)。换来的是两件事:JSON 格式的第一个键本来就是 `time`,两种格式从此同一个口径;而日志文件是按时间读、`tail`、`sort` 的,时间打头之后 `cut -d' ' -f1-2` 与裸 `sort` 不用先算字段位置。查过没有外部消费者踩这条:部署机上没有 logrotate 条目、没有 fail2ban、`/root` 下没有读 `access.log` 的脚本。**JSON 格式没动**(`time` 已经是第一个键)。管理页不解析这一行、原样渲染,所以前端只有 `useLogStream.test.ts` 的两处样例文本跟着换形状。

验证:`cargo test` **239/0**、`cargo clippy --all-targets -- -D warnings` 0、`bash tmp/logs_check.sh` **37/0`(重编之后落盘那一行才是上面这个形状;第一次跑的是旧二进制,那 37 项全是与顺序无关的子串断言,两种形状都绿)`、`cargo fmt` 干净;`docs/04` 的样例行与字段表按实测改过(`[time]` 提到表首)。


### 6.40 管理口默认改成公网 `0.0.0.0:18080`,并给公网口加一条「必须写 password」(已执行)

用户口径三句:「管理后台默认绑定公网」、「管理后台默认端口用18080」、以及在我把 `allow` 讲清楚之后的一句「按建议」(= 不删 `allow`,换成一条硬规则)。

**改了什么。**

- `AdminConfig::default().listen`:`127.0.0.1:8088` → **`0.0.0.0:18080`**;`DEFAULT_ALLOW`:`127.0.0.0/8` + `::1/128` → **`0.0.0.0/0` + `::/0`**。两个必须一起改:只把端口绑到公网而 `allow` 还是回环,那扇门看着开了其实推不动。
- `check` 新增一条 error:`listen` 不是回环地址(也不是 `unix:`)而 `password` 没写 → 拒。这是「减面」那条路 —— 公网口不许拿一个没人写过的生成密码去挡。回环口与 unix socket 不受限,照旧自动生成 24 位。
- `allow` **留着**。它是 `gate` 中间件(`admin.rs:994`,注册在 `:494`):看 TCP 对端地址(不看 XFF)、跑在鉴权**之前**、不在名单 → `403` 且**与有没有配密码回的一模一样**,所以扫端口的人连「后面有 API」都学不到;`/healthz`、`/readyz` 在门外,unix socket 整个跳过(那时文件权限 `0600` 就是它)。它不是防火墙(连接先完成,再给 403)、不是角色(6.26 之后只有一个账号)、也管不了 XFF 后面的真浏览器(那是 `real_ip_from`,而且它明确不动这道门)。删它的代价在 `docs/03`、`docs/05`、`docs/07`、`docs/09`、`conf/orbweb.yaml`、`tmp/m3_check.sh` 三处,而它换回来的是「公网绑定 + 只给某几个地址」这一件别处做不到的事。

**行为变化,对着已有部署说清。**显式写了 `listen: 0.0.0.0:…` 而没写 `allow` 的配置,以前等于「开着但谁都不理」,现在等于「开着并且真的答话」。兜住它的是新那条 error:公网口必须有写下来的密码。

实测(本机 `192.0.2.77` 打 `0.0.0.0:18080`):

| 配置 | `check` | 非回环地址打 `/status`(不带密码) | 启动行 `sources:` |
| --- | --- | --- | --- |
| `listen: 0.0.0.0:18080`,不写 `password` | **error**,退出码 1 | — | — |
| 同上 + `password: public-bind-pass-1` | valid,退出码 0 | `401 missing or wrong bearer token` | `0.0.0.0/0, ::/0` |
| `listen: 127.0.0.1:18080`,不写 `password` | valid(自动生成) | — | — |
| `listen: unix:…`,不写 `password` | valid | — | — |
| `allow: ["127.0.0.1/32"]` 时从 `192.0.2.77` 打 | — | `403 192.0.2.77 is not in \`server.admin.allow\`` | `127.0.0.1/32` |

验证:`cargo test` **239/0**、`cargo clippy --all-targets -- -D warnings` 0、`tmp/m3_check.sh` **362 passed / 0 failed**(含新增三项:公网口不写密码 → error、写了 → 0、回环口不写 → 0)。**上一笔里那句「全绿」是错的**:第一次跑是 **359 passed / 3 failed**,三项红在 `admin_cfg: command not found` —— 那一段被插在这个 helper 的定义之前(第 91 行),挪到 `m3-uds-allow` 那一项之后才真的绿;`tmp/*.yaml` 那批 fixture 的 admin 块全是 `127.0.0.1:*` 或 `unix:`,一条都不受新规则影响(逐个查过)。见 docs/03 的 `password`/`allow` 两行、docs/05 那条 bullet、docs/07 样例、docs/09 开头、`conf/orbweb.yaml` 的样例注释(那份样例还留着 6.26 删掉的 `token:`/`tokens:`,一并换成 `password:`)。

### 6.41 访问日志的时间改成 `2026-12-26 22:24:07 +0800`(已执行)

用户口径一句:「访问日志里面的时间日期格式改成中文习惯」。

**改了什么。**`logging.rs` 的 `TIME_LOCAL`(`%d/%b/%Y:%H:%M:%S %z`,nginx `$time_local`)换成 `TIME_STAMP` = `%Y-%m-%d %H:%M:%S %z`,常量名也跟着改,因为它已经不是 `$time_local` 了。落盘的一行:

```text
[2026-12-26 22:28:39 +0800] 127.0.0.1:50527 - - "GET /two HTTP/1.1" 200 10 "-" "curl/8.7.1" listener=web site=to-file location=/ upstream=- backend=- rt=0.000 ut=0.000 recv=0 attempts=0
```

**为什么这个形状。**`%b` 的月份名只有英文的(`Dec`),读的人要在脑子里换一次;年月日在前之后裸 `sort` 就能按时间排,`cut -d' ' -f1-3` 直接切出时间;JSON 格式的第一个键 `time` 是 RFC 3339,本来就是年月日在前,两种格式从此同一个口径。**时区偏移留着**(`+0800`),日志会跨机器读。6.39 里那行样例的时间形状已被本节取代。

验证:`cargo test` **239/0**(含那条按 `TIME_STAMP` 反解时间戳的断言)、`cargo clippy --all-targets -- -D warnings` 0、`bash tmp/logs_check.sh` **37/0**(上面那行就是它落盘的第一行,`head -1 tmp/logs-access.log` 取的)、`cd web && pnpm test` **205/0**(`useLogStream.test.ts` 的两处样例文本换成新形状);管理页不解析这一行,原样渲染。docs/04 的样例行与字段表按实测改过。


### 6.42 部署到部署机:日志的新形状 + 管理口默认上真机(已执行)

22:34-22:36,`b7beffd`(线上前一个是我 22:05 部署的 `0674010`,中间三个提交:访问日志那一行时间打头并改成年月日、补上漏掉的测试行、管理口默认公网 `0.0.0.0:18080` + 公网口必须写 `password`)。流程照 docs/05:`rsync` 源码(排除 `target`/`node_modules`/`tmp`/`.git`,带上先 `pnpm build` 过的 `web/dist`)→ 部署机上 `cargo build --release --locked` **4m06s** → 产物 sha256 前缀 `bb40f12d6e6776fc` → `install -m 0755` + `mv -f` → 改配置 → 新二进制对线上配置 `check`:`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid` → docs/05:230-260 的两段交接。

**这次同时改的配置**(`/etc/orbweb/orbweb.yaml` 的 `server.admin`):`listen: 127.0.0.1:8088` → `listen: 0.0.0.0:18080`;新增 `allow: ["all"]`(缺省已经是任何来源,写出来是为了让配置自己说明白);顶上那句注释里的地址跟着改。`password:` 不动 —— 它是 48 位十六进制,新那条「公网口必须写 password」正是为它这种组合准备的。备份四份:`/usr/local/bin/orbweb.prev-20261226-1256`、`.prev-20261226-2205`、`/root/orbweb.yaml.bak-20261226-2205`、`.bak-20261226-2236`。

交接实测(整段期间每 200ms 打一对请求:`http://127.0.0.1/` 带 `Host: www.backrun.cn`,加 `https://www.backrun.cn/` 用 `--resolve` 钉本机):

| 读数 | 结果 |
| --- | --- |
| 交接期间的请求 | **142 次,0 次不寻常**(`plain=301` 142 次 = backrun 的 http→https 跳转,寻常;`tls=200` 142 次;`000` 才算不寻常)。日志在部署机 `/tmp/deploy-probe2.log` |
| 时间线 | 22:34:59 接棒进程起来 → 22:35:03 `systemctl kill -s QUIT` → 22:35:27 交回 systemd → 22:35:32 `admin api on http://0.0.0.0:18080 (account orbweb, bearer password required, password from server.admin.password; sources: 0.0.0.0/0, ::/0; page at /ui/)` |
| `bind_waiting` | 第四次在真机出现:`admin: 0.0.0.0:18080 is still held (Address already in use); waiting up to 20s`,4 秒后拿到 —— 管理口不在 fd 交接名单里,只能等旧进程松手 |
| 归位核对 | `MainPID` = pid 文件 = **3173689**;80 / 443 / 18080 同一个 pid;`pgrep -a orbweb` 只剩这一个;drop-in 已删,unit 的 `ExecStart` 回原样 |

线上落盘的访问行(`tail -1 /var/log/orbweb/access.log`):

```text
[2026-12-26 22:35:37 +0800] 127.0.0.1:33454 - - "GET / HTTP/1.1" 301 12 "-" "curl/8.5.0" listener=web site=backrun-http location=/ upstream=- backend=- rt=0.000 ut=0.000 recv=0 attempts=0
```

复查:`/status` `version 1`、`uptime 71`、`sites 8`、`fallback: None`;`/certs` 六张、`sni_unmatched 0`、`pending {}`;`/healthz` 200;`/ui/` 200 / 1310 B。
**管理页从公网还进不来,原因不在这台机器。**`0.0.0.0:18080` 确实在听(部署机本机 `/healthz`、`/status`、`/certs`、`/sites` 全 200),但 `nc -z 203.0.113.145 18080` 从外面不通,而**同一个 IP 的 80 与 443 通** —— `backrun.cn` 就解析到这个地址,所以它是真的公网入口,挡的是云安全组(机器上 `iptables -S INPUT` 是 `-P INPUT ACCEPT` 无规则)。放开 18080 之前用隧道:`ssh -L 18080:127.0.0.1:18080 部署机` 然后开 `http://127.0.0.1:18080/ui/`(实测隧道里页面 200 / 1310 B,带密码打 `/sites` 出数据)。待观察那条不变:`book.rust-doc.com` 约 12-28 进续期窗口。

**22:47 补:安全组放开 18080,从公网验过。**`nc -z 203.0.113.145 18080` 通;`/healthz` 200、`/ui/` 200 / 1310 B、`/status` 不带密码 `401 missing or wrong bearer token`、错密码 `401`、带密码 `200`(`version 1`、`sites 8`、`fallback: None`);`POST /login` 从公网换到会话 cookie,`/whoami` 的 `address` 是 `192.0.2.14`(这台验证机的公网出口)—— 这就是 `allow: ["all"]` 放行公网对端的凭据,系统日志里对应两行 `admin: \`orbweb\` logged in from 192.0.2.14 (session for 86400s)`。浏览器(Chromium)从公网打开 `http://203.0.113.145:18080/ui/` 登录进概览:8 站点 / 2 监听口 / 三个后端 `1/1 可用` / 六张证最短 `剩 32d 7h`(`book.rust-doc.com`,续期窗口 30 天,约 12-28 真续)。80 与 443 没回归:`www.backrun.cn`、`backrun.cn` 都 200 / `http/2`。**代价写明白**:这个口现在对全网开着,而且是明文 HTTP —— 密码与页面上每一行配置都在网上裸走;要收窄就改 `allow`(它缺省已经是 `all`),或者照 docs/09 把它挂到一个 TLS 站点后面。


### 6.43 管理口的根路径 307 到 `/ui/`(已执行)

用户从公网打开 `http://203.0.113.145:18080/` 拿到 404,问「是不是前端资源没有配置」。不是:资源在 `/ui/` 下好好的(`/ui/` 200 / 1310 B,`/ui/assets/index-CWJdRxb1.js` 引得到),只是**根路径从来没注册过路由**。

为什么不干脆把页面挂在 `/` —— 三处硬编码在 `/ui` 上:`web/vite.config.ts:30` 的 `base: "/ui/"`(所以产物 `web/dist/index.html` 里引的就是 `/ui/assets/…`)、`web/src/router/index.tsx:59` 的 `basename: "/ui"`、以及同一个 admin 路由器的根上挂着 **25 条** API 路由(`/status`、`/sites`、`/logs`、`/login`、`/healthz`…)。挂在根上要同时换 base(等于第二种构建口径)、换 basename、再在根上加一个 catch-all;那个 catch-all 必须排在 25 条 API 之后,以后每加一条 API 都得记得这个顺序,漏一条的后果是 `GET /statu` 这种拼错的路径返回 **200 + 一坨 HTML** 而不是 JSON 404。一条路由换掉这三件事。

- `src/admin.rs:489`:`.route("/", get(|| async { Redirect::temporary("/ui/") }))`,写在 `page` 那个 `if state.ui` 分支里 —— `ui: false` 时它也不注册,根路径仍是 404,因为没有页面可送。
- **307 而不是 301**:`ui: false` 只是配置里的一行,缓存死的永久跳转会把浏览器一直送到一个已经不存在的页面。
- `/ui`(不带斜杠)本来就 200,`/ui/{*path}` 接得住,不需要跳。

验证:`cargo test` 239/0、clippy 0、`tmp/m3_check.sh` **362 passed / 0 failed**(新增 `the bare root points at the page`:有页面时断言 307 + `location: /ui/`,`ui: false` 那一段仍断言 404)。本机 `curl -D -` 原文:

```text
HTTP/1.1 307 Temporary Redirect
location: /ui/
server: orbweb
```

部署:22:56-22:57 上部署机(产物 sha256 前缀 `e63ad34197f5c770`,构建 3m46s),交接期间探针 **147 次、0 次不寻常**,`MainPID` = pid 文件 = **3176459**,80/443/18080 同一个 pid,`pgrep` 只剩一个。公网实测:`/` → `307` + `location: /ui/`,`curl -L` 最终 `200 / 1310 B` 落在 `/ui/`;`/ui/` 200、`/healthz` 200、`/status` 无密码 401 / 带密码 200;`www.backrun.cn`、`backrun.cn` 都 200。浏览器直接敲 `http://203.0.113.145:18080/` 落在登录屏(进程刚重启,内存里的会话没了,正是该有的样子)。


### 6.44 删掉 `admin-account.txt`,账号名进配置(已执行)

先量:用户问「部署机中的密码存放到了哪里」。查清是**一处**——`/etc/orbweb/orbweb.yaml` 第 36 行 `password: "<前缀隐去>"`,`-rw-r----- orbweb:orbweb`;快照 `orbweb.yaml.last-good/orbweb.yaml` 同样 0640(目录 755 但文件挡住了读),`conf.d/` 里没有口令;`journalctl -u orbweb -b | grep -c <口令前缀>` = **0**,明文从不进日志。而 `admin-account.txt` 在部署机上**根本不存在**——口令是写死的,那个文件只在「没写 `password` 且真跑起来」时才生成。于是用户拍板:「那就移除admin-account.txt这个功能」「直接放入配置文件就行,管理员用户名也加入配置文件」。

- **新键 `server.admin.account`**(默认 `orbweb`):`check` 查形状(1-64 个 `A-Za-z0-9._+-@`、不许空格),不对 → error `server.admin: \`account\` \`two words\` is not an account name; use 1-64 characters of \`A-Za-z0-9._+-@\`, no spaces`,空串同样(否则登录屏就在对一个空名字要密码)。它是标签不是凭据:进启动行、`/whoami` 的 `name`、`POST /login` 的 `name`、登录日志与审计。
- **`src/account.rs` 从 512 行删到 216 行**:`read`/`store`/`write`(临时名 + `create_new` + `0600` + rename + 目录 `sync_all`)、`Origin::Reused`/`Created`、`Resolved.account` 全去;`resolve(account, pinned)` 只剩 `Config` / `Generated` / `Ephemeral{系统随机数不可用}`。生成的口令那句换成 `管理员账号 <account>,密码 <口令>(随机的 24 位,只活到这个进程重启;要固定就写 server.admin.password)`,启动行那半句换成 `password generated for this process, not written down`。
- **`PUT /account` 一起删**(路由、`put_account`、`AccountBody`):名字与密码同为配置,不留「运行时改了、重启又回去」的第三种状态;认 `X-Orbweb-Note` 的写端点从十个变九个。前端 `putAccount`/`AccountResult` 删掉,顶栏那个绿标签变只读 + tooltip(改名 = 改那一行再重启)。
- **代价**:没写 `password` 的机器每次重启(含 `--upgrade`)换一个口令,浏览器每次重新登录;改名要重启。6.40 那条 error 已经逼着非回环绑定写 `password`,所以受影响的只有回环口与 unix socket。

验证:`tmp/m3_check.sh` **347 passed / 0 failed** —— 那段整个重写成 18 项:`check` 之后目录里只有 `orbweb.yaml`、控制台整词打印生成的口令、启动行说「not written down」、目录里不出现凭据文件、打印的那个能进而猜的 401、**重启后新口令进得来而旧口令 401**(持久化没了的直接后果)、`PUT /account` → 404、`account: deploy-bot` 时启动行/`/whoami`/`POST /login`/登录日志全跟着叫那个名、带空格与空串 → error、`ops.admin` 接受。`cargo test` **237/0**(账号那 8 项换成 6 项:生成的口令整词进控制台、两次 `resolve` 不同、配置里的口令赢、`password: ""` 按生成处理、控制台叫配置里的名字、字母表形状)、clippy 0、`pnpm exec tsc -b` + `pnpm lint` + `pnpm test` **205/0** 全绿。文档:docs/03 新增 `account` 行并重写 `password` 行与样例注释、docs/05 那一节整段重写(标题改成「密码与账号名从哪来,怎么换」)、docs/07 鉴权段重写(来源表从 6 行收到 3 行、`/account` 行删掉、`unknown field` 那串加上 `account`)、docs/09 顶栏只读、docs/11、`conf/orbweb.yaml`。


### 6.45 `101` 不再进 `slow`,那一行也只剩一个时间戳(已执行)

用户贴了两行线上日志要分析。

**握手失败那行不是故障**:有人对 443 说明文 HTTP,pingora 用 `tlsany_meth` 探第一个记录头,读到的是 HTTP 方法名 → OpenSSL `0A00009C … tls_validate_record_header:http request`,连接死在还没有任何 HTTP 请求之前(所以访问日志没有行、没有 4xx、`/metrics` 也没有对应计数)。今天 0 点起 443 上共 **716 条**,按原因:`unexpected eof` 228(连上就关)、`no shared cipher` 69、`no suitable signature algorithm` 46、**`http request` 43**(贴出来的那种)、`unsupported protocol` 36、`wrong version number` 28。来源集中在几台扫描机(`212.19.29.105` 一家反复来,而它在访问日志里还有 135 行正常 HTTP;当天访问日志共 5869 行)。结论:公网 443 的背景辐射,别当告警(它是 pingora 的 `pingora_core::services::listening` target);要数它得加握手失败计数器,现在没有。

**`slow` 那行是真问题**:`"GET /api/room/join/…" 101 … rt=1.025 ut=0.000 attempts=1` —— 101 是 WebSocket 握手成功,`rt` 量的是**升级后连接的寿命**不是延迟。判定在 `src/proxy.rs:1137` 只比 `total_ms >= server.access_log.slow`(线上 `slow: 500ms`),分不清「这笔慢」与「这条活得久」。当天**全部 3 条 `slow` 都是 101**(rt=1.025 / 116.288 / 148.872),真慢请求 0 条,信噪比为零;而指标那边早就把它单独归类了(`StatusClass::Upgrade` → `status_class="upgrade"`,`src/metrics.rs:95`)。

- `src/proxy.rs:1142` 的判定加上 `&& status != 101`。
- 顺带修掉今天换时间格式留下的重复:那一行原来长这样 `[2026-12-26T23:09:27+08:00 WARN  slow] [2026-12-26 23:09:27 +0800] …`,同一秒两种形状写两遍。前缀在 `src/logger.rs`(不是 pingora 写的),现在抽成 `prefix(target, level)`,`slow` 这个 target 不带前缀时钟,只剩 `[WARN  slow]`,时间由被复读的那一行自己带;别的目标照旧 `[时间 等级 target]`,`tmp/*.sh` 里那些 grep 不受影响。
- 没动的:流式 200(`text/event-stream` 的 `rt` 同样是寿命)—— 要先有「这次是流式」的信号,不像 101 一眼可判。

验证:`tmp/logs_check.sh` **39 passed / 0 failed**(新增两条:`slow` 行的前缀是 `[WARN  slow] [20…`、整行只有一个时间戳);`tmp/ws_check.sh` **45 passed / 0 failed**(`tmp/ws.yaml` 的 `access_log` 加 `slow: 300ms`,让夹具里每条隧道都超过它,断言没有任何 101 进 `slow`;正向那一半「普通慢请求照样告警」本来就在那条 `GET /slow` 上);`cargo test` **237/0**(新增 `the_slow_prefix_leaves_the_time_to_the_line_it_repeats`)、clippy 0、`tmp/m3_check.sh` 同轮 **347/0**。docs/04 的「落地与 `slow`」那节写了为什么除外、以及前缀只剩等级与 target。
部署:23:27-23:33 上部署机,这一版把 6.44 与 6.45 一起带上去(产物 sha256 前缀 `a8cad07de69aaf5d`,构建 3m48s)。配置顺手加了 `account: "orbweb"`(值就是默认值,写出来是为了让「账号名从哪来」在文件里看得见),`sed -i` 之后补 `chown orbweb:orbweb` + `chmod 640`,`orbweb check` 通过。交接期间探针 **273 次、全部 `301 200`、0 次不寻常**;`MainPID` = pid 文件 = **3179303**,80/443/18080 同一个 pid,`pgrep` 只剩一个。公网实测:`/` → 307 + `location: /ui/`,`-L` 落 `200 / 1304 B`;`PUT /account` → **404**;`/whoami` 的 `name` = `orbweb`;公网 `POST /login` → 200,cookie 之后 `/whoami` 是 `via: session`;启动行 `管理员账号 orbweb,密码来自配置 server.admin.password`。**真 101 的验证**:23:33:52 与 23:34:59 两条 Chrome 的房间 WS(`rt=60.450` / `60.386`,阈值 500ms 的 120 倍)之后,`journalctl -u orbweb | grep -c "WARN  slow"` 仍是交接前的 50 —— 旧二进制上这两条都会是告警。备份 `/usr/local/bin/orbweb.prev-20261226-2330`、`/root/orbweb.yaml.bak-20261226-2330`。

### 6.46 配置页的保存带上 `X-Orbweb-Stage`,那个 409 没了(已执行)

先在预览实例上复现,拿到两边的原文。同一份候选(在 `upstreams:` 里加一个后端):

```text
不带这个头  409 {"error":"upstream `probe-structural` (added) changed; apply with `orbweb run --upgrade` (a reload applies sites, backend membership and per-upstream options)"}   文件一个字不动
带 X-Orbweb-Stage: 1  200 {"applied":false,"ok":true,"restart_required":true,"sites_after":6,"sites_before":6,"structural":["upstream `probe-structural` (added)"],"version":2}
```

配置页编辑的就是**入口文件的原文**,在 `upstreams:` 里加后端是最寻常的编辑之一,而 409 在那里没有出路 —— 页面不能对着用户自己改出来的原文回一句「去编辑文件」。`docs/07` 原来写的是「配置页的保存不带,那里要的是严格契约」,现在改成也带,严格性改由响应保住。

- `web/src/pages/Config.tsx` 的 `save()` 带上 `stage: true`,并补 `applied === false` 那一支:把 `structural` 里后端的原话点名出来 + 说清要 `orbweb run --upgrade`,不含糊成「已生效」。编辑器下面那句「保存 = 整份替换 + 应用」也换成两条腿都说清的写法。附带好处:已经有一个没应用的结构改动时(等待窗口里),这一页还能继续写,不再条条吃 409。
- **顺带查出一个一直在打的问号**:那条成功消息显示「站点 ? → ?」。不是这次引入的 —— `ApplyResult.sites_before/after` 在 `web/src/api/types.ts` 里声明成 `string[]`,后端发的是**条数**(`src/admin.rs:1315`、`src/reload.rs:259` 都是 `usize`),`.length` 落在数字上是 `undefined`。类型改成 `number`、消息直接用数,docs/07 那两处的 `…` 换成实测原文并写明是条数。

验证(浏览器里三条路各走一遍):加一行注释 → 「已写回并应用:站点 6 → 6」;加一个后端 → 「已写回 tmp/ui-preview.yaml,但这些热加载接不动,要 `orbweb run --upgrade`:upstream `probe-ui` (added)」,并且文件里真多了一项(不带这个头就是 409,一个字都不会写进去)、`GET /sites` 的 `pending_upstreams` 报出 `probe-ui`;再把它删掉 → 「已写回并应用:站点 6 → 6」(删掉之后与已应用那份已无结构差,所以是应用)。`pnpm exec tsc -b`、`pnpm lint` 干净,`pnpm test` 205/0。


### 6.47 `/status` 报出协议,监听口页与后端页各加一列并且都能改(已执行)

两件小事:①`/status` 说得出每个口与每个后端组讲的协议,两页各显示一列;②`listen.<id>.tls.h2` 与 `upstreams.<name>.h2` 在页面上能设。做之前先把协议这件事的边界量清楚,写进 [04-features.md](docs/04-features.md) 的「协议:一个口对外讲什么,对内讲什么」。

**协议不是站点能决定的。** ALPN 写在 ClientHello 里,早于按 SNI 找站点(`src/main.rs` 的 `AlpnPicker::select(ssl, offered, h2)` 手里只有 SSL 连接),所以同一个 TLS 口上所有站点共用一次协商结果 —— 「这个站点只走 h1」只能靠给它一个自己的 `tls.h2: false` 的口来表达。实测:TLS 口 `--http2` → `HTTP/2`、`--http1.1` → `HTTP/1.1`;明文口 `--http2-prior-knowledge` → `HTTP/2`、普通 → `HTTP/1.1`,**两种都收且没有开关**。所以 `/status.listeners[].h2` 用 bool 而不是 null:明文口固定 `false`,那个「h1 与 h2c 都收」的第三态由页面从 `tls:false` 推出来显示成 `h1 + h2c`。

**后端侧顺带补 `tls`。** ALPN 是 TLS 的一部分,`upstreams.<name>.h2: true` 配在明文后端上不改任何行为;只报 `h2` 页面就没法诚实提示这一点,所以 `UpstreamStatus` 一次加两个字段。后端侧也没有 h2c 客户端 —— 内网想省 TLS 握手又要多路复用现在做不到,这是真缺口。`grep -c quinn Cargo.lock` = 0,没有 HTTP/3。

- Rust:`UpstreamStatus` 加 `tls`/`h2`;`ReloadableTable` 加 `h2`,`Applier::listeners()` 变 5 元组 `(id, addr, sites, tls, h2)`;`/status` 两处 JSON 各多两个键。`tls.h2` 在结构指纹里(`{:?}` 整个 `Option<TlsConfig>`),所以它跟着 `listen[]` 一起算结构性 —— 页面写完要 `--upgrade`,这话没说错。
- 前端:`setListenH2`(块式换/插 `h2:`,单行流式 `tls: {…}` 换那一段里的字段,明文口抛错)、`setUpstreamH2`(改一个后端组的 `h2`,插在条目末行之后)、`protocolOf`;两页各加一列与一个「改协议」弹窗,新建监听口的表单多一个只在勾了 TLS 时出的 h2 开关。顺带让 `parseFlow` 能读里层的 `tls: {…}` —— 不然自己写完就读不出那是个 TLS 口。

验证:`cargo fmt`/`build`/`test` **237 passed / 0 failed**、clippy 0;`tsc -b`/`lint` 干净、web 测试 **214 passed / 0 failed**(新增 9 条);`tmp/m3_check.sh` **350 passed / 0 failed**(新增 3 条:明文口的 `h2`、TLS 口的 `tls && h2`、明文后端的 `tls/h2` 是 `false/false`);`pnpm build` 之后 `cargo build`,浏览器实测:明文口的「改协议」按钮 disabled,TLS 口写入只动 `h2:` 那一行(`git diff` 就一行)且通知说「在听的还是 h2 + h1 —— ALPN 写在 TLS 握手里」,后端写入后表格变成 warning 标签。

部署:00:27-00:28 上部署机,产物 sha256 前缀 `6a9cd4f623e01076`(构建 4m06s),备份 `orbweb.prev-20261227-0027`。这一版把 6.46 的配置页修复一起带上去(线上页面 bundle 与本机 `dist` 同为 `orbweb-B63xrWKi.js`)。探针这次**把管理口也放进去**:`80` 131 次全 `301`、`443` 119 次全 `200`、`18080` 130 次 `200` + **1 次 `000`** —— 日志里 `admin: 0.0.0.0:18080 is still held (Address already in use)`,新进程在旧进程松手前 bind 不上管理口,等到了为止;也就是说交接期间管理口有一个约 200ms 的空窗,业务口没有。归位三核对通过:`MainPID` = pid 文件 = **3184305**,80/443/18080 同一个 pid,只剩这一个进程。公网复验:`/status` 报出 `web tls:false h2:false` / `web-tls tls:true h2:true`,三个后端组 `tls:false h2:false`,`/` → 301 → `https://www.backrun.cn/`。

### 6.48 流量攻击面核查:实测四类攻击 + 对照 nginx 历史漏洞(已执行)

用户要的是「慢请求 / 超大头 / 超大体 / 放大这四类能不能防、有没有默认参数、对照 nginx 还缺什么」。结论写进 [04-features.md](docs/04-features.md) 的「抗流量攻击:默认值、实测边界与方案」,[11-roadmap.md](docs/11-roadmap.md) 的已知限制补了四行。

**实测(本地预览实例,`tmp/ui-preview.yaml`)**:

| 项 | 数字 |
| --- | --- |
| h1 头数量 | 253 个客户端头通过,254 个 → `400` + `Connection: close`(pingora `MAX_HEADERS = 256`) |
| h1 头大小 | 700 KiB 通过,2 MiB 连接被断(`MAX_HEADER_SIZE = 1048575`,只拦第二次读) |
| h2 头 | 40 KiB 单头 200;3000 个小头(78 KiB)→ `431`;100 KiB 单头 → 整条连接 GOAWAY(解码后 64 KiB) |
| 请求体 | `max_body_size: 1m` 时 2 MiB 带 `Content-Length` → `413`(空 body);同一份 chunked → 200;默认 `None` = 不限,8 MiB 直过且内存不涨 |
| 慢请求头 | 每 2 秒挤一个合法字节,60 秒不写完:连接还开着,服务端零反应 |
| 空闲连接 | 一个完整请求之后空闲 100 秒不关(6.15/6.17 那轮已经记过,这次是复验) |
| Rapid Reset | 4 条连接打出 775,000 条流 / 6 秒(12.9 万流每秒),RSS 40,048 → 40,928 KiB,四条连接全被 `h2::proto::streams::recv: remotely-reset pending-accept streams reached limit (20)` 切断 |
| 放大 | 404 = 151 B 响应头 + 0 B body(请求 36 B) |
| 解析边界 | 五种畸形 `Range`(`-1-`、`0-99999999999999999999`、`5-3`、`-99999999999999`、多区间)全安全;`Content-Length` + `Transfer-Encoding` 同时出现时转发丢掉 `Content-Length`(后端只看到 TE),但 `chunked, chunked` 与重复 `chunked` 照收 |

**三条前提被原文纠正**(子代理逐条读了 nginx.org 的 CHANGES 与 CVE 原文):nginx 的 HTTP/2 是**自研实现**,不是 nghttp2;**CVE-2019-2063 是 Android libxaac 的洞**,与 nginx 无关;**CVE-2020-12440 已被 MITRE REJECT**。2019 那批的别名也与我原来记的不同:9511 Data Dribble、9512 Ping Flood、9513 Resource Loop、9514 Reset Flood、9515 Settings Flood、9516 0-Length Headers Leak、9517 Internal Data Buffering、9518 Empty Frame Flooding,nginx 只认领 9511/9513/9516。另一条有用的对照:**头数量上限 nginx 到 1.29.8(2026-04)才有**(`max_headers 1000`),我们卡在 253,是比它紧的一侧。

**方案分三档**(性能代价写在文档里):①已在层的:按年龄收连接**已经做了**(`server.keepalive_time`,年龄取自 L4 digest 的 `established_ts`,不记账不起定时器),还缺的是 chunked 的流式累计上限(`request_body_filter` 里每块一次 `u64` 加法,1 GiB/s 约 0.3 ms/s CPU)与把 h2 限额接出来(`h2_options` 是公开字段,握手期写一次 SETTINGS);②要往 pingora 提的:请求头读超时、下游写超时、h1 空闲超时、h1 的头大小与数量(四处都没留钩子);③拍板项见下。核心判断写进文档了:**慢客户端吃的是内存和 fd 不是 CPU,所以「上限」比「超时」更值** —— 一条慢慢发头的连接最坏能把解析缓冲撑到 1 MiB,1 万条就是 GB 级,而四个定时器换来的只是把时间拉长。

**已定:`limits` 保持默认不限制**,不给它塞默认值(理由三条写进 04 与 TODO.md 的待决策表:行为变化会误伤合法重客户端且表现是 503、nginx 的 `limit_req`/`limit_conn` 默认也关、要限按站点显式配一句就够)。

没测的:后端畸形响应(nginx 历史上 CVE-2012-1180 / CVE-2013-2070 都在这一格),要补就是拿一个会乱写的后端对 `tmp/m3_check.sh` 加一段。

### 6.49 `max_body_size` 也管 chunked,顺带把自找的 413 请出错误日志(已执行)

6.48 留下的那条缺口,拍板按 nginx 语义做:让 `max_body_size` 也管没声明长度的请求体,而不是新加一个键。

**做法**:`request_filter` 里原来那段「只比 `Content-Length`」变成三分支 —— 声明了且超限就照旧立刻 413;声明了且没超限不计数(剩下的由分帧保证:h1 的分帧、h2 的 `content-length` 校验);**没声明长度**就把上限挂到 `Ctx.body_cap`,`request_body_filter` 每块累加一个 `u64`,越过就 `Error::new(HTTPStatus(413))` 并 `set_retry(false)`(换一台后端只会再收一遍同样的身体)。没配上限的位置 `body_cap` 是 0,函数第一行就返回,连加法都不做。不缓冲、不起定时器,`1 GiB/s` 的 body 按 16 KiB 一块是 6.5 万块/秒,约 0.3 ms/s CPU。

**实测**(`tmp/m2_check.sh` 新增 13 条断言,322 通过 / 0 失败):

| 形状 | 结果 |
| --- | --- |
| h1 chunked 2000 B,上限 1k | 413,`Server: orbweb`,访问日志 `"status":413` |
| h1 chunked 500 B / 900 B | 200,后端报 `body_bytes: 900`(原样到,不少不重) |
| h1 `max_body_size: 0` 解除上限的位置,chunked 2000 B | 200 |
| h2 无 `content-length` 2000 B | 413 |
| h2 无长度 900 B | 200,`body_bytes: 900` |
| h2 声明 `content-length: 2000`(用文件,curl 才会写长度) | 413 |
| h2 单条流上灌 8 MiB 无长度身体 | 该流 413;**同一条连接紧接着的 GET 照常 200,没有 GOAWAY,客户端无流错误** |

h2 那一格是用户追问的:chunked 是 h1 的框架,h2 上「没声明长度」就是不带 `content-length`,量的换成 DATA 帧,同一个计数器。断法也不同:h1 断在中间要关连接(半截身体还挂在读缓冲里),h2 是流级别的断,别的流不受牵连 —— 这是实测出来的,不是推的。

**顺带**:这个 413 原来会在错误日志里留一行 `ERROR Fail to proxy: HTTPStatus ...`(pingora 的 `suppress_error_log` 默认 false)。被拒的客户端每被拒一次白拿一行 ERROR,日志就成了攻击者填的第二样东西。实现了 `suppress_error_log`:只放过**来源不是后端**的 4xx/5xx。另一处抛 `HTTPStatus` 的是 `next_upstream.statuses`(后端回了 502,丢掉换一台),来源是后端,照旧进日志。m2 里加了前后行数对比的断言。

**测试脚手架的两处修正**(都是脚手架的问题,不是产品的):①`tmp/echo.py` 原来只按 `Content-Length` 读体,chunked 的身体留在 socket 上,**把这条复用的后端连接的下一个请求打成 501**(请求行读成了身体字节)—— 现在每条路由都把身体抽干(h1 chunked 自己解帧,含 trailer),并把读到的字节数报成 `body_bytes`,于是「上限没有吃字节」这种话有得断;②访问日志一秒 flush 一次,断言前得等那一下。

部署:01:41-01:46 上部署机,产物 sha256 前缀 `497ee66ea42a6400`(部署机上 `cargo build --release --locked` 3m59s),备份 `/usr/local/bin/orbweb.prev-20261227-0145`。新二进制先对线上配置跑 `check`(8 站点 / 3 后端组 / 2 监听口,valid)再换。归位三核对通过:`MainPID` = pid 文件 = **3189261**,80/443/18080 同一个 pid,最后只剩这一个进程(接棒的手工进程 01:46:10 排空退出,交接后约 20 秒),drop-in 已删。交接期间公网探针:80 **114 次全 301**、443 **113 次全 200**、18080 111 次 401 + **2 次 `000`** —— 管理口的交接空窗第二次复现(6.47 那次是 1 次),业务口两次都是零掉。公网复验:80 → `301 https://backrun.cn/`、443 → 200、`/status` 登录后 200 并报出 `web tls:false h2:false` / `web-tls tls:true h2:true` 与三个后端组的 `tls/h2`,页面 bundle 与本机 dist 同为 `orbweb-B63xrWKi.js`。**线上没有任何站点配 `max_body_size`**,所以这次的行为变化面是零(今天的 413 基线也是 0)。

**记一笔待查**:`tmp/m2.yaml` 的 `tls` 监听口自己带了证,但 SNI 写 `body.test`(一个没有自己证书、却和带证站点共用这个口的名字)握手直接失败(`sslv3 alert handshake failure`),写 `tls.test` 正常;本机预览实例(整个配置里没有一张站点证)同样的口服务 `demo.local` 正常。看起来是「证库里一旦有按名字的证,没证的名字就不落到监听口那张默认证上」。与本次改动无关,没动代码,回头单独看。(**2026-12-28 查清:不是 bug,这句猜测把触发条件说错了,见 6.50**。)

### 6.50 查清 6.49 那条「SNI 不落监听口默认证」(已查清:不是 bug,是设计如此)

**结论:规则一直是「有 SNI 就必须由覆盖这个名字的证应答」,与仓库里有没有别的证无关;文档、启动告警、两处断言早就都在。**

- 复现(2026-12-28,`target/debug/orbweb`,临时夹具 `tmp/sni_repro.yaml`,跑完已删):一个 TLS 监听口 `127.0.0.1:18999` 带 `tmp/tls/tls.test.crt`,两个站点共用这个口 —— `tls.test`(名字印在那张证的 SAN 上)与 `body.test`(没有自己的证)。
  - SNI `tls.test` → `CN=tls.test`,HTTP 200;
  - SNI `body.test` → 握手失败,客户端 `tlsv1 alert handshake failure`(alert 40);服务端那句是 `TLS accept() failed: error:0A000076:SSL routines:tls_choose_sigalg:no suitable signature algorithm` —— openssl 3 在「走到选签名算法时手上还没有任何证」时报的就是这一句,不是「no certificate set」,别被措辞带去查签名算法;
  - SNI `nosuch.test`(根本没配的名字)→ 同样失败;
  - 不带 SNI → `CN=tls.test`,握手成 ✓;SNI 带尾点 `tls.test.` → 照样拿对证(入库键与查询都过 `router::normalize_host`)。
- **6.49 的猜测错在哪**:它以为触发条件是「证库里出现了按名字的证」。实际没有这个条件,规则只有一条(`tls::pick` 的 `Pick::Unmatched`,`src/tls.rs:497`,理由写在它上面的注释;口径在 `docs/08-tls-acme.md:32` 与 `:38`)。监听口那张证也在仓库里,键是**它 SAN 上印着的 DNS 名**(`src/tls.rs:226` 取 SAN,`src/main.rs:911-917` 逐名 `store.insert`,已有键不覆盖),所以它从来不是「兜底证」,只是一张恰好覆盖某些名字的证;没有 SNI 时才走 `Pick::NoSni` 直接发它。
- 复现里看得最清楚的那一幕:`tmp/tls/tls.test.crt` 的 SAN 是 `DNS:tls.test, DNS:redirect.test, DNS:part.test`(m2 的夹具一张证印三个名),于是复现配置里**根本没有** `redirect.test` 这个站点,SNI 它却握手成功并拿到 `CN=tls.test`,HTTP 404。反过来 `body.test` 站点配得好好的、也挂在这个口上,但没有证的 SAN 覆盖它,就在握手那一步到不了 —— **TLS 层只问「有没有一张证的 SAN 覆盖你」,不问「有没有这个站点」**。
- 三道覆盖本来就在:①启动时每个 TLS 监听口 warn 出哪些站点名字还没有证(本次日志:`listen tls: no certificate for body.test -- a handshake for those names fails until one is issued (POST /certs/issue)`,`src/main.rs:649`);②`GET /certs` 的 `sni_unmatched` 计数;③断言 `src/tls.rs:1116`(单测 `Pick::Unmatched`)与 `tmp/m2_check.sh:1320`「没配证的名字握手失败」—— 后一条的注释就指着 docs/08。
- 顺手把运维口径补进 `docs/11` 的已知限制表(原先只在 `docs/08` 的设计叙述里):站点挂在 TLS 监听口上,就要有一张证的 SAN 覆盖它的名字,三条出路任选(站点自己 `tls:`、`auto_tls` 自己签、或把名字印在监听口那张证的 SAN 上)。拿默认证「凑数」是刻意不做的:那会把一次干净的失败变成一句「服务器证明不了它是这个名字」的浏览器报错,把人指向错的地方。
- 没动代码。

### 6.51 攒了 34 个提交的部署上部署机,顺带逮到 h2 上归一化丢 `:authority`(已部署;修复在本地待验)

**部署(2026-12-28 03:35-03:37)**:线上从 `8da3547`(sha `497ee66ea42a6400`,12-27 01:45 上机)换到 `d93ffa9`(sha `01bf182e8590c0c9`),中间 34 个提交、19 条动 `src/`(16 文件 `+2006 −422`)。流程照 `docs/05`:本地 `pnpm build` → rsync 源码(排除 `target`/`node_modules`/`tmp`/`.git`,带上 `web/dist`)→ 部署机上 `cargo build --release --locked` 3m47s → 新二进制对线上配置 `check`(`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid`)→ 备份 `orbweb.prev-20261228-0337` → `install` + `mv -f` → 带 `--upgrade` 的 drop-in 两段交接。归位三核对:`MainPID` = pid 文件 = **3245947**,80/443/18080 同一个 pid,只剩这一个进程,drop-in 已删。公网探针(`tmp/deploy_probe.sh`,本地脚本,`tmp/` 不入库;80/443/18080 三条独立循环,每 0.3 秒一轮共 150 轮):80 **150/150 全 404**(裸 IP 的 Host 落兜底站点,与交接前一致)、443 **150/150 全 200**(不带 `-k`,证书链一起验过)、18080 `/healthz` 148 次 200 + **2 次 `000`**(03:36:51、03:37:12,两段交接各一次 —— 管理口交接空窗第三次复现,业务口照旧零掉)。`/ui/` 发的 bundle 与本机 `web/dist` 同为 `orbweb-B63xrWKi.js`。日志 client 字段的新写法在线上直接看得见:直连的行是 `ip:port`,穿 Cloudflare 的行是真实客户 IP 且**不再带前置的源端口**(`2b9ba14` 要修的就是这个)。

**线上顺手验出来的 bug:h2 上归一化改写 URI 会把 `:authority` 一起丢掉,请求落到监听口的默认站点。**

- 症状:部署后 `https://www.backrun.cn//` 回 404、日志写 `site=catchall`,而 `/` 回 200、`site=backrun`;`//index.html` 一样。本地最小夹具(TLS 监听口 + 一个 `default_site: true` 的兜底站点)对照:h2 下 `//` 与 `//index.html` 404,h1 下都 200 —— **只有 h2 中招**。
- 根因:`replace_path` 用 `target.parse::<Uri>()` 重建 URI,纯路径形式不带 authority;h2 请求不发 `Host` 头,主机名只在 `uri.authority()` 里(`host_header` 的第二个分支),重写之后 `host_of` 得到空串,`table.find("")` 只能命中监听口的默认站点。h1 有 `Host` 头兜着,所以 `//admin` 那批断言全绿也看不见它。
- 后果:凡是路径需要归一化的 h2 请求(`//`、`%2f`、`%2e` 这类)都会走错站点 —— 守卫、内容、日志与指标里的 `site=` 全换了人家那一格。兜底站点若有 `fallback: /index.html` 这种 SPA 回落,`//admin/x` 会拿 200 的回落页顶掉真站点的 401,等于 6.4x 那道归一化在 h2 上白做了一半。
- 修复(本地已改,`src/proxy.rs`):`replace_path` 改走新的 `rebuilt_uri(current, target)`,只换 `path?query`,scheme 与 authority 原样带上。单测 `normalising_the_path_keeps_the_authority_that_carries_the_h2_host` 先证红(旧实现下 `left: None, right: Some("www.example.com")`)再证绿;`cargo test --all-features` 256/0、`cargo fmt --check` 干净、`cargo clippy --all-targets --all-features` 无告警。
- 端到端那条断言**没立起来**:先在 `tmp/m2.yaml` 加了个 `server_names: [part.test]`、`listen: [tls]` 的站点想区分「自己的站点」与「默认站点」,但 `part.test` 在这个监听口上已被 `redirect-part` 认领,配置直接不合法(`server name \`part.test\` is claimed by both \`redirect-part\` and \`tls-host\``),整套 m2 起不来(90 过 238 败)。夹具与断言都已还原(m2 回到 325 项那一版)。下次要补这条:给夹具证书加一个新 SAN(脚本生成 `tls.test` 那张时 `-addext subjectAltName` 多写一个名),或换一个在这个监听口上没被认领的名字。
- 线上现状(当时):部署机跑的是**会丢 authority 的那一版** —— 已清,带修复的二进制在 6.57 部署上去了。今天线上带 `//` 的请求只有 1 条,还是扫描器的 `/boaform/adminformLogout//boaform/admin/login.asp`,落兜底站点回 404,没有内容错发,风险低;带修复的二进制跟上(rsync + build + 交接约 6 分钟)—— 6.57 做了。
- 文档不用改:`docs/04:34` 说的是「location 匹配读归一化之后的路径」,这条一直成立,坏的是站点查找;实现约束写在 `rebuilt_uri` 的注释里。


### 6.52 对着公开基准核查性能口径:线程预算、CPU 配额、日志默认、握手摘出(已执行)

**结论:三处真坑 + 两处 pingora 0.9 语义没跟上,全改了。其中 `server.threads` 的语义从「每 listener 各一份」改成「所有 listener 的总预算」,是本轮唯一会改变现有部署行为的改动。**

- 起因:外部公开基准(nginx vs pingora)里反复出现的三个坑 —— 线程数超过 CPU 配额被 CFS 限流、访问日志每请求无缓冲写 stderr、每请求新建对象。逐条对着仓库核。
- **坑 1(真,已改)`server.threads` 一直是按 listener 乘的**。pingora 给每个服务建 runtime 取 `service.threads().unwrap_or(conf.threads)`(`pingora-core/src/server/mod.rs:727`),而 `http_proxy_service` 把 `threads` 留成 `None`(`pingora-proxy/src/lib.rs:1693` → `pingora-core/src/services/listening.rs:65`),放着不管就是**每 listener 各 `conf.threads` 个**。`docs/02` 早就写着「所有 listener 共享,不是每 listener 一份」,代码没兑现:`conf/orbweb.yaml` 的 `threads: 4` 配两个口 = 8 个 worker。改法:`main.rs:588` 建完服务就把份额写进 `service.threads`(`Config::worker_shares`);`background_service` 自带 1 线程,不占预算(`pingora-core/src/services/background.rs:76`)。实测两个口 + `threads: 4` → 两行日志各报 `2 worker thread(s)`,`ps -M` 数到 8 个 OS 线程(4 worker + 主线程 + 2×blocking + timer)。
- **坑 2(真,已加告警)线程数没有配额闸**。`validate` 新增一条:拿 `std::thread::available_parallelism()`(亲和性掩码与 cgroup 配额里较小的那个,不是宿主机核数)与线程总数比,超了 warn。口径写进 `docs/05`:2 vCPU 的 pod 上 2 线程 p99 1.7ms / 120 周期 0 次限流,4 线程 p99 34.7ms / 119 次,8 线程吞吐还低 21%、p99 68ms。**这组是外部实测:我们自己的基准容器没有 CPU 上限,限流形状从没量过** —— `tmp/bench_linux.sh` 加了 `cpu_budget()`(cgroup v2 `cpu.max` → v1 `cpu.cfs_quota_us` → `nproc`)并在头部写了 `docker run --cpus 2` 那一档,本轮没在 Linux 上跑。
- **坑 3(真,已改默认)访问日志没配 `file:` 时是每请求一次无缓冲 `write` + 一条共享流锁**。`conf/orbweb.yaml` 里 `access_log.file` 原本注释着,默认走 `src/proxy.rs:1241` 的 stderr 分支(`src/logger.rs` 的 `eprintln!`,`fn flush(&self) {}` 从不缓冲)。示例配置改成 `file: /tmp/orbweb_access.log`,轮转照 `docs/05` 的 `copytruncate` 口径。
- **坑 4(半,已加闸)日志环形缓冲无条件填**。`src/live.rs` 的 ring 只有 admin 的 `/logs` 读得到,没配 `server.admin` 时纯属写开销:加 `ENABLED: AtomicBool`(`src/live.rs:68`),`main.rs:257` 按 `cfg.server.admin.is_some()` 打开,关着时 `push` 直接返回(只挡 `ACCESS`/`ERROR`,`/logs` 不存在时那两类就是纯垃圾;测试用的 kind 恒热)。单测 `lines_are_dropped_when_nothing_can_read_them`。
- **语义没跟上之一(已改文档)`upstream_keepalive_pool_size` 在 0.9 是全局 LRU**。`pingora-core/src/connectors/mod.rs:144-145` 把容量算成 `这个值 × threads`,不再是每线程一个池;`docs/03`/`docs/05` 那两行原先写的「每线程」是 0.8 的口径,改成「全局一个、容量按线程数乘」,并点明它和线程数是一根绳上的两个刻度。
- **语义没跟上之二(已开键)TLS 握手可以摘出 worker 线程**。pingora 0.9 有两对 offload 键(`server/configuration/mod.rs` 的 `upstream_connect_offload_threadpool*` / `downstream_tls_offload_threadpool*`,每对两半都要 >= 1 才启用)。暴露成 `server.upstream_connect_offload: {pools, threads}` 与 `server.downstream_tls_offload: {pools, threads}`(默认不开):回源侧 `pingora-proxy/src/lib.rs:222` 建 connector 时自己读 ServerConf,配了就生效;下行侧必须**每个 TLS 监听口**调一次 `settings.set_offload_threadpool_from_server_conf(&server.configuration)`(`listeners/tls/boringssl_openssl/mod.rs:136`),`main.rs:645` 补上 —— 少这一步就是配了不生效且不报错。
- 核过但判定不动:`src/pool.rs:433` 用 `opts.load_full()`(一次 Arc 引用计数,`load()` 就够)、`LeastConn::iter` 每请求 clone 整个后端 Vec 再排序、`src/proxy.rs:1273` 每个压缩响应临时建一个 `RequestHeader`、`src/pool.rs:3` 那个全局 `PICK_COUNTER`。都是每请求常数次原子/克隆,量级在噪声里,没有测量支持就先不动。
- 复验:`cargo fmt --check` 干净、`cargo clippy --all-targets --all-features -- -D warnings` 干净(新踩到的 `derivable_impls`、`manual_checked_ops` 就地改掉)、`cargo test --bin orbweb` 270 过 0 败;`check` 在 10 CPU 机器上对 `threads: 4` 不响、对 `threads: 64` 报配额 warn、`upstream_connect_offload: {pools: 0, threads: 2}` 报 error 退 1;起真进程确认 `/tmp/orbweb_access.log` 里落下 combined 格式的 200 与 404 两行。

### 6.53 一个口一个线程数:`listen[].threads`(已执行)

**结论:`server.threads` 仍是整个进程的预算,但哪一口拿几个可以点名 —— 显式值先从预算里扣掉,剩下的才摊。**

- 起因是 6.52 之后自然的一句:线程数对应端口吗?对应。每个 `listen` 条目一个 pingora 服务一个 runtime,accept、TLS 握手、请求处理都在自己那份线程上,不跨口漂移;而均分对「`:80` 只做 `redirect_https`、`:443` 干活」这种形状是错的 —— 各拿一半,干活的少一半。
- `Config::worker_shares()`(`src/config.rs:1286`):写了 `threads:` 的口拿点名值并从 `server.threads` 里扣掉;剩下的摊给没写的口,余数给前几个;每人保底 1(0 线程的口根本不 accept)。所以显式值只会把总数顶到预算之上,不会饿死谁 —— 6.52 那条配额告警因此改成按 `worker_shares()` 的**真实总数**判,并在话里说清超出是预算本身还是显式值造成的。
- `threads: 0` 是 error(`src/config.rs:1569`)而不是悄悄当 1:那等于这个口不 accept,静默改数值会把人送去查别处。
- 结构指纹加了 `threads`(`src/reload.rs:147`):改它是 `--upgrade`,`reload` 与 Admin API 都点名拒(结构改动答 409)。
- `main.rs` 里那个只按口数均分的 `worker_share` 与它的 3 个测试删掉,算法与测试合并进 `src/config.rs` 的 tests(4 个:均分 4/2→2,2、4/3→2,1,1;显式先扣 `threads:6 + plain:1` → 1,5;超额 `2 + a:8` → 8,1;空 listen → 空)。
- 复验:fmt/clippy 干净、270 过 0 败;`threads: 6` + `hop: threads 1` 起真进程,日志 `listen hop: … 1 worker thread(s)` / `listen work: … 5 worker thread(s)`,`ps -M` 10 个 OS 线程;`threads: 0` 报 error 退 1;`threads: 2` 而某口点名 12,在 10 CPU 机器上 warn 出「12 worker thread(s) … (server.threads 2 plus the explicit `listen[].threads` values)」。
- 文档:`docs/02` 线程模型那段、`docs/03` 的 `listen:` 新增一行并把 `server.threads` 那行改写、`docs/05` 默认值表补「按活点名」、`conf/orbweb.yaml` 的 `listen:` 加注释示例。


### 6.54 location 匹配编译成前缀树:每请求两趟扫描换成走一遍路径(已执行)

**结论:「从配置生成高效内存对象」这一步早就做了 —— `SiteTable` 是编译产物,请求路径不解析字符串;缺的是**索引**。现在 `Site::routes` 是一棵字节前缀树,每请求走一遍路径就把四档判完,代价与 location 条数无关;顺带把「永远走不到的 location」做成 `check` 告警。**

- 发现之一(匹配本身线性):`match_location` 每请求两趟遍历 `Vec<Location>` —— 第一趟找最长前缀并逐条比 `exact` 全等,第二趟按声明序跑 regex。`Location` 实测 816 字节(`StaticSite` 280、`CachePolicy` 96、4 个 `Vec<HeaderEdit>` 各 72),扫描只读其中 40 字节的 `matching`/`path`/`regex`。
- 发现之二(每请求一次分配,与 `docs/01`「每请求分配尽量少」不符):`routing_path` 每请求 `String::from_utf8(decode_path(..))` 一次,`rewrite` 每一跳再来一次(上限 10 跳)。
- 先测再改(临时夹具 `tmp/matchbench`,跑完已删)。旧实现每查询:10 条 location 46.7 ns、60 条 146.0、200 条 403.7。单独隔离 regex 那一档:第一条就命中时 13.5 ns 且与条数无关,最后一条命中时 3 条 25.2 / 60 条 667.6。**据此否掉「regex 整档换成 `RegexSet`」**:它必须整趟跑完,第一条就命中那一格反而慢 2.5 倍(13.5 → 34.6),而 `conf/conf.d/example.yaml` 的写法(`^/v[0-9]+/` 声明在第 3 条)正是那一格;真正赢的是字面量门控(60 条 667.6 → 110.5)。
- 修法:`RouteTree`(`src/router.rs`)—— 字节 trie,节点上挂三样:前缀 / `prefix_stop` 终点、`exact` 终点、regex 候选。`exact` 不进 HashMap,它就是「走完全程且没有剩余字节」落到的那个节点(`/api` 路过 `/api/ping` 的节点不算命中,靠 `consumed` 一个 bool 区分)—— 先写过 HashMap 版,SipHash 让 `/api/user/create`、`/v1/licenses/status` 比旧实现慢 6%,挪进树之后消失。regex 仍按声明序逐条试(nginx 也这样),只是每条先被 `regex_literal_prefix` 提出的字面前缀挡一道,字面前缀挂在同一棵树上 —— 于是「最长前缀」与「哪些 pattern 还可能被问」是同一趟行走。
- 字面量提取器保守得有明确理由:无 `^`、含 `|`、含 `(?flags)`、首个元字符就开头 → 放弃;零次量词(`?`/`*`/`{0,`)会把前一个字也退回,退让不许切开多字节字符。第一版按「截到第一个元字符」实现,`^~?/x` 得出 `~` —— 字面量取长了会把本该匹配的 pattern 跳过,是静默错路;取短了只多跑一次 `is_match`。
- 顺带收口:`Location` 去掉 `matching`/`regex` 两个字段(档位与模式只活在树里),`match_location` 从返回 `usize` 改成返回 `Route { index, location }`,`src/proxy.rs` 五处 `site.locations[i]` 收成一个 `route.location`,`ctx.location` 仍是索引(访问日志要它)。匹配器内部再换结构不动调用方。
- 复验(等价性优先):`the_route_tree_agrees_with_the_precedence_it_replaced` 把被替换掉的逐条扫描原样抄成参考实现,对一张「每个坑都在里面」的表(重复 `exact`、重复前缀、比 `^~` 更长的普通前缀、有/无字面前缀的 pattern、嵌套字面量、零长前缀)跑 29×29=841 条路径逐条比对;另有 `a_regex_outranks_a_longer_plain_prefix`、`a_stop_prefix_that_is_not_the_longest_does_not_stop_the_patterns`、`a_pattern_commits_only_to_what_it_cannot_match_without`、`routing_path_borrows_unless_the_path_carries_an_escape`。真机(临时站点:四档 + rewrite + 转义 + `.`/`..`)14 条路径逐条对上:`/api/v2/x.json` 落 `/api/v2/` 而不是 `^~ /api`、`/assets/app.css` 落 regex 而不是更长的 `/assets/`、`/legacy/anything` 重写后重匹配落 `exact`、`/%61pi/ping` 与 `/%2E/api/ping` 都落 `exact`。
- 实测(release、同机同类型;旧代码 stash 回 HEAD 现测的基线):每查询 10 条 46.7 → 24.0、60 条 146.0 → 29.2、200 条 403.7 → 29.1;单条 `/` 25.2 → 5.1、`/assets/app.css` 48.3 → 29.8、`/api/user/create` 24.1 → 21.5、`/v1/licenses/status` 37.8 → 34.9,无一条变慢。
- 顺带(告警):`unreachable_locations` 挂进 `validate_features`,走 `Config::load` 已有的 warn 通道,`check` / 启动 / `reload` 一起生效。报两类:同一条 `path` 被两条前缀类 location 抢(后一条一条请求也接不到,它的 `prefix_stop` 于是也停不住)、某条 `prefix_stop` 是某条 regex 唯一可能命中的那些路径的最长前缀。原计划的「重复 `exact`」砍掉 —— `validate` 早把 `match`+`path` 相同的两条判成 error(`src/config.rs:1777`),再 warn 是重复报告。判不出来的一律不报:提不出字面前缀的、有更长的前缀能在这段里压过那条 stop 的、stop 自己刚输给同路径更早一条的。演示夹具三站点:该报的三条报、该静的两处静,`conf/orbweb.yaml`(3 站点)零新增噪声。
- 复验(全套):`cargo fmt --check` 干净、`cargo clippy --all-targets --all-features -- -D warnings` 无告警、`cargo test` 全绿(本改动 +9 项;工作副本里另有在途的 5 项,合起来 270 项)、`orbweb check -c conf/orbweb.yaml` 3 站点 valid。
- 换树之后把 6.51 那条 `//` 重验了一遍(临时夹具:`exact`/`prefix_stop`/两条 `regex`/两条普通前缀 + 一个 `default_site: true` 的兜底站点,一个明文口一个 TLS+h2 口):`/`、`//`、`///`、`//api/ping`、`/api//ping`、`//api/../api/ping`、`/%2f%2fapi/ping`、`/%2E//api/ping`、`//api/x`、`//v1/licenses`、`//legacy/anything`、`//assets/app.css`、`//?a=1`、`//API/PING` 十四条 × h1/h2 全与单斜杠同答案,无一条落兜底站点;TLS 那侧 `openssl` 确认 ALPN 是 h2,日志 `GET /api/ping HTTP/2.0 … site=slash location=/api/ping` —— 归一化仍在查站点之前跑,`rebuilt_uri` 带着 authority 这件事没被树影响。
- 文档:`docs/01` 性能取向、`docs/02` 编译产物清单、`docs/03`(新增「`check` 也看 location **之间**的关系」)、`docs/04`(优先级那节补树与字面量门控)、`docs/05` 排障表加「某条 location 一条请求都接不到」、`docs/06` 加字段的第 3 步、`TODO.md` 的 location 那一格。**单测条数当时留在 `docs/06`/`docs/11`/`docs/README` 的 255 没动(改前实测已 256,而工作副本里还有在途的 5 项,写 265 还是 270 都会与别人的口径撞),两轮的数随后在 `69b3967` 一并跟到 270(Linux 上 271)。**
### 6.54 每口的线程数要看得见也改得动:监听口页的「线程」列与「改线程」(已执行)

**结论:数字的来源先定死再画界面 —— 页面一律读 `GET /status` 的 `threads`,不自己解析 YAML 重算;摊法只有 `Config::worker_shares` 一份,页面重算就等于在后端改动那天开始说谎。**

- 后端先把契约补上:`ReloadableTable` 带上自己那份份额(`src/reload.rs:47`,与 `addr`/`tls`/`h2` 同一批「建服务时定下、之后不会再变」的字段),`main.rs:598` 写入,`Applier::listeners()` 多一位(`src/reload.rs:742`),`/status.listeners[].threads` 报出来(`src/admin.rs:1543`)。`docs/07` 的 `/status` 那格补字段口径:**报在跑的数,不报文件里写的数**,于是「改了 `threads:` 还没 `--upgrade`」与 `addr` 一样是看得见的差值。
- 前端三处(`web/`):监听口页加「线程」列(文件点了名而数对不上 → Tag 转 warning,状态那一列多一个「线程数没生效」态,页底那条 pending 黄条自动带上它)、加「改线程」弹窗(开关 = 写不写这一行,`InputNumber` 只收 >=1 的整数,走既有 `GET /config → setListenThreads → POST /check → PUT /config` 带 `X-Orbweb-Stage` 的流程,写完把 `orbweb run --upgrade -c <入口文件>` 留在通知里);新建监听口表单加可选「线程数」,留空就是**不写这一行**。`web/src/listeners.ts` 新增 `setListenThreads`(与 `setListenAddr`/`setListenH2` 同一套行手术:已有就换值并留行尾注释,没有就插在 `addr:` 之后,`null` 删掉那一行,流式写法改那一段的字段,嵌套 `tls:{…}` 的逗号不当分隔符)与 `threadsLabel`(`undefined` → 「摊 server.threads」,绝不编一个数)。
- 站点侧只加显示不加输入:新建/编辑站点的监听口选项文案变成 `443端口 · HTTPS · 5 线程`(`listenerOption`),extra 写明「只读,站点不能给自己要线程,要点名去监听口页」。
- 浏览器实测(内嵌 dist 的 debug 二进制,`server.threads: 6` + `80端口 threads: 1` + `443端口` 未写):列里是 `1` 与 `5`;「改线程」弹窗显示「此刻这个口的 runtime 有 5 个 worker 线程」与「文件里没写 `threads:`,这一个字不用动」,开关关掉时确定按钮禁用;打开开关填 3 → 校验并写入 → 文件里只在 `443端口` 那一条的 `addr:` 之后多出 `threads: 3`,`80端口` 的 `threads: 1` 与其余各行一字未动;同一刻列里仍是 `5` 但转黄、状态变「线程数没生效」、页底黄条点名「这个口现在有 5 个线程,文件里写的是 3,要 `orbweb run --upgrade`」并给可复制的命令;新建站点弹窗的监听口下拉是 `80端口 · 1 线程` / `443端口 · 5 线程`。
- 复验:`cd web && pnpm test` 226 过 0 败(原 214,新增的是 `threads` 那一节:块式/流式/没写三种读法、`threads:` 写在 `tls:` 块之后也认、`listenBlock` 只在显式时写、插入/替换/删除、行尾注释与邻居不动、流式换/补/摘、名字打错抛错、`threadsLabel(undefined)` 不编数,外加 `pendingListeners` 的两条新用例)、`pnpm lint` 干净、`pnpm build` 干净;`cargo fmt --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` 干净、`cargo test --bin orbweb` 270 过 0 败;`curl -H "Authorization: Bearer …" /status` 里两个口分别是 `"threads": 1` 与 `"threads": 5`。
- 文档:`docs/09` 的监听口那一行(线程列、第五种状态、「改线程」)与站点表单那一行(选项末尾的「N 线程」只读)、`docs/03` 的 `threads` 行(指回监听口页)、`docs/07` 的 `/status` 字段口径。
### 6.55 基准夹具的线程口径跟着 6.52 改了,不修就会读出一场假的回归(已修已复跑)

**结论:6.52 把 `server.threads` 从「每 listener 各一份」改成「所有 listener 的总数」之后,`tmp/bench_linux.sh` 的主夹具从 6 个 worker 掉到 3 个(三口 1/1/1),而 nginx 仍是 2 worker —— 静态 keepalive 那一格会读成 50 097(−47%),那是夹具不是代码。修法是主夹具要 6 个(每口 2 个),与 nginx 分给每个口的 2 个 worker 对齐。**

- 「对齐」要说清是**按口**对齐:一格只打一个口,nginx 那 2 个 worker 是它五个 server 块共用的,被打的那个口由 2 个 worker 服务;orbweb 的线程钉在自己那个口上,所以每口 2 个才是同一件事。留在 `threads: 2` 就是每口 1 个,一半的忙时。
- 反证(同一个二进制、同一份夹具,只把 `threads: 6` 改回 2):启动日志 `listen static/proxy/cached: … 1 worker thread(s)`,`/proc/<pid>/task` 9 个 OS 线程,静态 keepalive 三轮 50 533 / 50 053 / 50 105 —— 对 95 290 是 **−47%**。
- 复跑(Linux 容器 容器,rust:1-bookworm,arm64 10 核无 CPU 上限,nginx 1.22.1,`ab -n 20000 -c 50` 三轮中位 + `hey -z 3s`;括号里是 6.2 第五轮的数):

| 格子 | 连接 | 本轮 RPS | 第五轮 | 差 | 本轮 RSS / 线程 |
| --- | --- | --- | --- | --- | --- |
| 静态 | 新建 | 44 858(nginx 40 148) | 44 981(40 620) | −0.3% | 44.1 MiB / 12 |
| 静态 | keepalive | 95 290(nginx 173 405) | 95 092(175 425) | +0.2% | 46.1 MiB / 12 |
| 静态 + `file_cache` | keepalive | 115 526 | 122 088 | **−5.4%** | 32.9 MiB / 7 |
| 静态 + `file_cache` | 新建 | 44 333 | 47 659 | **−7.0%** | 31.2 MiB / 7 |
| 缓存(内存) | keepalive | 49 071(nginx 3 310) | 48 144(3 292) | +1.9% | 47.6 MiB / 12 |
| 带日志 | keepalive | 85 891(nginx 183 256) | 84 403(202 782) | +1.8% | 30.9 MiB / 7 |
| 反代 | keepalive | 49 944(nginx 138 257) | 50 119(138 323) | −0.3% | 51.5 MiB / 12 |
| 反代 | 新建 | 39 690(nginx 42 061) | 38 842(42 282) | +2.2% | 51.6 MiB / 12 |
| 缓存(磁盘) | keepalive | 48 545 | 见 6.24 | — | 34.6 MiB / 8 |

- 读法:除 `file_cache` 那两格,其余全在第五轮附近 ±2% 之内,线程列也对上了(主进程 12、单口进程 7,与第五轮同)—— 说明这一轮的改动没有动吞吐,而夹具的口径确实修回来了。`file_cache` 那两格 −5.4% / −7.0% 是**唯一**超出 ±2% 的,而 6.7 那轮 A/B 量过同一二进制自身的重复散布是 ±5.6%(nginx 对照自己摆 5.6%),所以这条**读成待复测,不读成回归**;真要定它,`JOBS="staticfc" ROUNDS=7` 单跑那一格,别拿整表的费用去追。
- RSS 普遍比第五轮高 1–4 MiB(主进程 43.7→46.1、`file_cache` 那格 28.8→32.9),本轮代码里没有加常驻的东西(日志环形缓冲反而在没配 admin 时不再填),量级与这中间进去的 location 前缀树(4912ee4)对得上,不是这一轮的钱。
- 脚本另修一处:`servers:` 那行原本 `check` 的 stderr 也混进来,线程数超配额时 warn 会顶掉「configuration is valid」那半句,现在 `2>/dev/null`。头部注释里「2 threads/workers」那句改成按口对齐的说法,`--cpus 2` 那一档的改法也跟着改(总数与配额怎么对、什么时候该用 `listen[].threads` 点名)。
- 环境是重建的:原来的 Linux 容器 容器没了(docker 守护进程重启后 `docker ps -a` 是空的),按脚本头部的命令新建。冷构建会撞一次 `libz-ng-sys`(它的 build script 用 cmake 编 zlib-ng),镜像里没有、脚本头部也没写 —— 已把 `cmake` 补进头部那条 `apt-get install`。`hey` 在 bookworm 里有,装上百分位列就不是 `n/a`。
### 6.56 超配额被 CFS 限流这一形状,终于在自己机器上量过了(已量)

**结论:同一容器(`--cpus 2`)、同一二进制、同一份夹具,只把 `threads` 从 2 改成 8:静态带日志 keepalive 68 124 → 53 306 RPS(**−21.8%**),新建连接 33 077 → 22 365(**−32.4%**),hey P99 58.7 → 76.9 ms;容器侧 `nr_throttled` 从 0 涨到 +164 次、`throttled_usec` +64.6 s。6.52 那条告警引用的外部数字,方向与幅度都对上了,现在不必再引外人。**

- 环境:`docker run -d --name owlinux2 --cpus 2 --platform linux/arm64 … rust:1-bookworm`(镜像与无上限那轮同一个,`/target-linux` 同一个卷,二进制没重编)。`nproc` 在这个容器里报 **10**,而 `/sys/fs/cgroup/cpu.max` 是 `200000 100000` —— 脚本头部那行现在打的是 `10 cores, CPU budget 2`,`cpu_budget()` 读的是配额不是核数(这正是 6.52 加它的理由)。
- 量的是 `logged` 那一格(单监听口、静态文件 + 访问日志开),因为它是夹具里唯一能「一个口 = 配额那么多个线程」的:`server.threads` 是**所有 listener 的总数**,三口那份夹具在配额 2 下只能 1/1/1 = 3 个线程,保底 1 会把第三个塞进来,拿它讲「在配额内」是假的。
- 两遍只差一行(`sed 's/^  threads: 2$/  threads: 8/'` 打在脚本副本上,`bash` 跑,`ROUNDS=3 N=20000 C=50 JOBS=logged`):

| threads | 连接 | RPS | 均值 ms/req | hey P50/P95/P99 ms | RSS / 线程 | 容器 throttled |
| --- | --- | --- | --- | --- | --- | --- |
| 2(= 配额) | keepalive | 68 124 | 0.734 | 0.7 / 1.2 / 58.7 | 29.8 MiB / 7 | +148 次 / +54.3 s |
| 8(4× 配额) | keepalive | 53 306 | 0.938 | 0.5 / 1.3 / 76.9 | 39.1 MiB / 13 | +164 次 / +64.6 s |
| 2(= 配额) | 新建 | 33 077 | 1.512 | 1.2 / 2.3 / 72.4 | 27.7 MiB / 7 | — |
| 8(4× 配额) | 新建 | 22 365 | 2.236 | 0.9 / 5.1 / 78.9 | 41.4 MiB / 13 | — |
| nginx 2 worker(对照) | keepalive | 180 507 / 185 276 | 0.285 / 0.270 | 0.3 / 0.5 / 73 | 14.0 MiB / 3 | 同一容器 |

- **对照那两行是这一组数的关键**:nginx 两遍都是 18 万上下(180 507 / 185 276),说明orbweb 掉的 22% 不是机器在漂,是它自己的线程数。
- 口径要说清三条:①`throttled_usec` 是**容器级**计数器,`ab`/`hey`/nginx 都在同一个 cgroup 里,所以那 54 s / 65 s 不是 orbweb 独享的等待时间,只能读成「这一轮里限流发生了多少次、总共等了多久量级」;②这一档的 P99 绝对值不能与无上限那轮比 —— 打流器与被测服务抢同样的 2 个 CPU,连 nginx 的 P99 都在 73–80 ms,能比的只有**同一档内**两个 threads 之间的差;③P50 反而从 0.7 降到 0.5、P95 从 1.2 涨到 1.3、P99 从 58.7 涨到 76.9 —— 多出来的线程让多数请求更快了一点,代价全在尾巴上,这正是「别照抄 `nproc`」的形态。
- 告警自己也在这一轮里被验了一次:8 线程那遍 `check` 打出 `8 worker thread(s) across 1 listener(s) but this process can run on 2 CPU(s) only … (server.threads 8)`,而 2 线程那遍不响 —— 它比的确实是真实线程总数与 `available_parallelism()`(Rust 这个函数读 cgroup v2 配额,所以在这容器里给 2,而 `nproc` 给 10)。
- 与 6.52 引的外部那组(2 vCPU pod:2 线程 p99 1.7 ms / 120 周期 0 次限流,4 线程 34.7 ms / 119 次,8 线程吞吐低 21%、p99 68 ms)对:**吞吐 −21% 这一条几乎一模一样(我们 −21.8%)**;P99 绝对值不可比(他们那台打流器不在容器里)。`docs/05` 的 `server.threads` 那行改成引这一轮自己的数。
- 待办清了:TODO 第 7 节基准那条末尾的「超配额被 CFS 限流这一形状我们始终没在自己机器上量过,待补」已兑现。
### 6.57 带 `:authority` 修复的二进制部署上部署机,顺带把探针的期望码改对(已部署,零掉流)

**结论:线上从 `d93ffa9`(sha `01bf182e8590c0c9`,pid 3245947)换到 `9255a52`(sha `069c3644548d805e`,pid 3269640),6.51 挂着的「线上跑的是会丢 authority 的那一版」清了;交接全程公网探针 0 个 `000`/5xx。**

- 流程照 `docs/05`:本地 `pnpm build` → rsync 源码到 `/root/orbweb-src`(排除 `target`/`node_modules`/`tmp`/`.git`,带上 `web/dist`)→ 部署机上 `cargo build --release --locked` 3m50s → **新二进制先对线上配置 `check`**(`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid`,无线程告警)→ 备份 `orbweb.prev-20261228-1441` → `install` + `mv -f` → drop-in 两段交接 → 归位三核对。
- 交接时刻(`14:41`):20s 备份换二进制 → 21s `runuser -u orbweb -- setsid … --upgrade` 站好 → 24s `systemctl kill -s QUIT orbweb` → 36s `systemctl restart orbweb`(unit 是 dead,所以这是 start,带着 `--upgrade` 自己发那一枪)→ 51s 归位:`MainPID` = pid 文件 = **3269640**,`ss` 上 80/443/18080 同一个 pid,drop-in 已删。新进程日志里 `admin: 0.0.0.0:18080 is still held … waiting up to 20s` → `14:41:47 admin api on …`,就是 `docs/05` 写的 `bind_waiting`,不是故障。
- 公网探针(`tmp/deploy_probe.sh`,三条并行循环):p443 90×200、p18080 104×200、p80 107 次全 404(见下条)——**没有一个 `000`,端口一次没空过**。
- **修的那个 bug 在真机上的读数**:h2 `//` 404 → **200**、`//index.html` 404 → **200**、`//admin` h2 与 h1 都是 404(以前 h2 落兜底站点、h1 落真站点,现在两边一致);`http://backrun.cn/` → 301、`https://backrun.cn/` → 200(真证书链)。
- **线程语义在真机上生效了**:线上 `server.threads: 4` + 两个监听口 —— 旧二进制是每口 4 个共 8 个 worker,新的是 2+2 共 4 个,启动日志 `listen web: 6 site(s) on 0.0.0.0:80 (plain), 2 worker thread(s)` / `listen web-tls: … (tls), 2 worker thread(s)`。部署机是 4 核,所以旧的那份是核数的两倍,正是 6.56 量出来的那种超配形状;新的刚好压在核数上。
- 可点名而**没点**的(等拍板,要再来一次 `--upgrade`):`web` 口上 6 个站点里 `book`/`manju`/`rust-ws` 都是 `redirect_https: true`(只答 301),按 6.53 的用法给它 `threads: 1`、`web-tls` 拿 3 是标准形状。
- 探针脚本改了(「全绿但期望写错」的那种红下次会被当噪声):p80 原来不带 `Host` 头而期望写 301 —— 裸 IP 对不上任何 `server_names`,落默认站点就是 404。现在四条:`p80host`(带 `Host: backrun.cn`,期望 301)、`p80ip`(裸 IP,期望 404,证明 80 上有人回答)、`p443`(200)、`p18080`(200),结束按「期望 vs 实到」各打一行结论,`IP`/`DOMAIN`/`SAMPLES` 可用环境变量改。复验:`SAMPLES=12` 跑过,四条 12/12。
- 顺手补了两个漏跟踪的脚本:`tmp/deploy_probe.sh` 与 `tmp/proxy_profile.sh` 都不在 `.gitignore` 的 `!tmp/…` 白名单里(`/tmp/*` 是整目录忽略),所以从没进过仓库 —— 而 `docs/06` 两处指着 `proxy_profile.sh`,新克隆的人跑不了。现在两条都加进白名单并跟踪。`docs/05` 的交接一节补两条:交接期间从公网打那几个口(就是这次用的探针,含「裸 IP 期望 404 而不是 301」的理由),以及**接棒的老进程松手之后不会立刻消失**不是没交接干净(判断只看 `ss -tlnp`,别去 `kill`)。
- 交接后接棒进程还要几十秒才退出(它 14:41:47 松手),**这一条我当场给的因果是错的**(写成「在排空长连接」),逐行对日志之后的正确解释见 6.58。期间 `ss` 上三个口都已在新 pid 手里,老进程不再接任何新连接,流量无影响。

### 6.58 「交接为什么要等这么久」:40 秒里有 20 秒是两次无条件睡眠(已查清)

**结论:6.57 里我写「接棒的进程在排空 WebSocket/keepalive 长连接,所以要等一分多钟」是错的。逐行对旧进程(3245947)的 journald 与接棒进程(3269500)的自有日志:从收到 `SIGQUIT` 到进程消失是 40 秒,其中 20 秒是 pingora 的两次无条件 `sleep`,与有没有存量请求无关 —— 那 15 秒里根本没有东西在排空。**

- 时间线(2026-12-28 14:41,部署机):

| 时刻 | 事件 | 段长 |
| --- | --- | --- |
| 14:41:22 | 新进程 `SIGQUIT sent to pid 3245947`;旧进程同一秒 `SIGQUIT received, sending socks` → `Trying to send socks` → `listener sockets sent` | fd 交接 0 秒 |
| 14:41:24 | 我那条 `systemctl kill -s QUIT` 才到(systemd 记 `Sent signal SIGQUIT to main process`),旧进程没有第二行 `SIGQUIT received` —— 这一枪是多余的 | — |
| 14:41:27 | `Broadcasting graceful shutdown` → 9 个 service 全立刻 `exited`(`Shutting down 0.0.0.0:80` / `:443` 同秒)→ `grace period 15s starts` | **+5s** |
| 14:42:02 | `Graceful shutdown: grace period ends` → 逐个 runtime `exited after 0.25–2.5 ms` → `All runtimes exited, exiting now` | **+15s** |

- 两段时间在代码里都是硬睡眠:`CLOSE_TIMEOUT: u64 = 5` 与 fd 交完之后的 `sleep(Duration::from_secs(CLOSE_TIMEOUT))`(`pingora-core-0.9.1/src/server/mod.rs:66,307`,相位名 `GracefulUpgradeCloseTimeout`);`grace_period_seconds` 走的是 `thread::sleep(Duration::from_secs(exit_timeout))`(`:805-813`)。之后 `rt.shutdown_timeout(graceful_shutdown_timeout_seconds 默认 5)`(`:816-836`)才是「等不到就 abort」,实测每个 runtime 用掉 0.25–2.5 ms。`run_forever() -> !` 直接 `process::exit(0)`(`:626-629`),所以日志最后一行就是进程最后一刻。
- **`server.grace_period` 是下限不是上限**:orbweb 把它原样传给 pingora(`src/main.rs:389`),而 pingora 的实现是睡满,不因请求多而延长、也不因没请求而缩短。长连接真正能活到的是 `grace_period + 5s`,超过被 abort,不是优雅关闭。
- 我那句「一分多钟」是读宽了一次 `pgrep`:它同时列出了 `runuser` 包装进程(3269497)与接棒进程(3269500),而后者自己的日志在 14:42:02 就结束了 —— 那次 `pgrep` 就在 14:42:0x,赶在回收之前。真实数字是 40 秒(从收到信号算),不是 70+。
- 顺带纠正 `systemctl kill -s QUIT` 在 `docs/05` 那套顺序里的定位:带 `--upgrade` 的新进程自己就会发那一枪(`orbweb::reload`),所以手工再起一枪是**重复**,这次被旧进程吸收了(没有第二行 `SIGQUIT received`)。它并非无用 —— 接棒的人若是被别的信号或旧版流程带起来的,那一枪仍是「让在跑的推 fd」的唯一入口;但按文档现写的顺序执行时,它是冗余的。
- 改了五处口径(都写着「上限」,与实现相反):`docs/05` 零停机升级开头那句、systemd 一节 `KillSignal=SIGTERM` 那条、调优表 `server.grace_period` 那行、`docs/04` WebSocket「隧道跟着旧进程走完 `grace_period`」、`deploy/orbweb.service` 的 `TimeoutStopSec` 注释(改成要大于 `grace_period + 5s`;unit 现值 45s,`grace_period` 默认 15s → 余量充足)。新增 `docs/05` 的「交接为什么要等这么久」一节放这张表与出处。
- 没做的:把 `graceful_shutdown_timeout_seconds` 暴露成配置键。它现在是 pingora 的默认 5s,能改(`ServerConf` 有字段),但除非有人抱怨「隧道在交接时被切」,多一个键只是多一个要解释的数。
### 6.59 不停机更新的审查与优化方案(已审查,未改代码)

**结论:大方向是对的(6.57 实测交接全程零掉流),但账要算清 —— 40 秒尾巴里 20 秒是 pingora 的两次硬睡,而我们把重活放在了「拿到监听 fd 之后」,于是整个交接的安全余量就是 `CLOSE_TIMEOUT` 那 5 秒。三处缺陷已挂号(`docs/11` 三行、`TODO.md` 待决策一行),下面六条优化按性价比排序。**

- 现状的账(部署机,2026-12-28 14:41,journald + 自有日志逐行对过):

| 阶段 | 用时 | 出处 |
| --- | --- | --- |
| `SIGQUIT` → fd 到手 | 同一秒 | `SIGQUIT received` → `listener sockets sent` |
| fd 到手 → 新进程 `Server starting` | 1s(6 张证、3 个 upstream、8 站点) | 14:41:22 `Bootstrap done` → 14:41:23 |
| 旧进程仍在 accept 的窗口 | 5s | `CLOSE_TIMEOUT`(`server/mod.rs:66,307`),官方文档说这就是「给新实例时间初始化」 |
| grace period | 15s **硬睡** | `server/mod.rs:805-813` |
| 逐个 runtime 收尾 | µs–ms(默认上限 5s) | `:816-836` |
| 管理口 | 新进程 14:41:47 才 bind 上(等了 20s = `grace_period + 5s` 上限) | `admin::bind_waiting` |
| 合计 | **40s** | |

1. **把重活挪到发信号之前**(结构性,收益最大)。`src/main.rs:277-300` 的顺序是 `spawn_upgrade_signal` → `server.bootstrap()`(在这里收 fd)→ `Shared::build`(缓存 store、后端池、证书与 SNI 表)→ `build_listeners`。也就是**fd 已经到手、旧进程的 accept 余量只剩 5 秒,我们才开始建证书和后端池**。部署机上这段是 1s,余量 5×;站点与后端多起来(几百张证、几十个 upstream 的初始健康检查)就会把它吃掉 —— 溢出表现是新连接堆在 backlog 后被丢(部署机上 `ss` 显示服务口 backlog 实际 4096,pingora 请求的是 65535(`listeners/l4.rs:65`),40k RPS 下 4096 只够排 100ms)。改法:把 `Shared::build(&cfg, &mut server)`(`src/main.rs:477`)拆成「纯数据构建(证书/池/路由/缓存 store)」与「向 server 注册服务」两半,前者提到 `bootstrap()` 之前。
2. **发 `SIGQUIT` 之前先确认接收端已 bind**(小改,消掉赌一把)。`spawn_upgrade_signal` 现在是固定睡 50ms 就发(`src/main.rs:786-801`)。改成对 `upgrade_sock` 试连直到成功(上限 5s;超时就不发信号并记 error —— 让旧进程继续跑,比硬交接好),并把三条预检放在发信号之前:父目录存在且可写、路径 ≤107 字节、同名文件必须是 socket(pingora 的 `bind()`/`fchmodat()` 都是 `unwrap()`,`transfer_fd/mod.rs:143-176`,panic 时旧进程已在排空)。
3. **给交接装上仪表**(小改,收益高)。pingora 有 `Server::watch_execution_phase()`(`server/mod.rs:235`,相位枚举 `:83`),**orbweb 一处都没用**。订阅它,把 `GracefulUpgradeTransferringFds` → `GracefulUpgradeCloseTimeout` → `Running` 的相位耗时打进日志,并在 `/status` 里给出 `upgrade: {from_pid, fd_taken_ms, services_up_ms, admin_up_ms}`。部署脚本就能断言「fd 到手 <1s、服务起来 <3s」,而不是像 6.57 那样手抄 journald 对时间。
4. **`grace_period` 15s → 5s**(改配置就省 10s)。6.58 已证那 15 秒里没有任何东西在排空;静态与 API 都是毫秒级请求,WebSocket 也不受它保护(超过 `grace_period + 5s` 一律 abort)。顺带 `TimeoutStopSec=45s` 的余量更宽。
5. **一把 `flock` 挡住并发交接**(小改)。接收端无条件 `unlink` 再 `bind`,两个 `--upgrade` 会互抢:第二个拿到 fd,第一个等不到而退出 —— 而它可能已经发过那一枪。仓库里已有现成写法(ACME 的 `flock(LOCK_EX|LOCK_NB)`,`src/acme.rs:403-417`),锁在 `<upgrade_sock>.lock` 上,第二个直接拒绝并说明「有人在交接」。
6. **管理口的两件事**:①`unix:` 监听按 6.59 缺陷① 修(等新名字空出来,而不是探一次就走);②TCP 那条要先量清一件事再动 —— 旧进程的 `BG admin` 在 14:41:27 就报 `exited`,可新进程到 14:41:47 才拿到口,中间 20 秒谁在答 `18080` 需要实测(探针那 104 次全 200,说明有人在答,但答的是谁没记)。若确有代答空窗,把 `bind_wait` 从 `grace_period + 5s` 提到 `+15s`,并在拿到口之后打一行「等了 X 秒」。
- 一个让我改口的细节:**冷 bind 撞口时 pingora 自己会重试 30 次 × 1s**(`listeners/l4.rs:63,273-286`,`{addr} is in use, will try again`)。所以「fd 交接失败」的后果不是永久下线,而是**空窗几秒**(旧进程约 20s 退出,新进程的下一次重试接上),`tmp/deploy_probe.sh` 会红,不会静默 —— 6.59 之前我在 docs/11 里写的「两边都没了」只适用于接收端 panic 那条路径。
- **不做**:把管理口也塞进 fd 交接(要自己 `sendmsg`,收益只有几秒);给 pingora 提 `SO_PEERCRED` 校验(上游的事,已记 `docs/11`)。

### 6.60 不停机更新:坏法先拒、好法能量(已实施)

**结论:交接的三种坏法现在都在发信号之前被挡住,好法那条路把耗时做成了 `/status` 的一条 curl。`tmp/upgrade_check.sh` 从 23 项加到 55 项,容器里全绿;`cargo test --bin orbweb` 275 过(clippy `-D warnings`、`fmt --check` 干净)。**

- **预检 upgrade socket**(`check_upgrade_sock`,`src/reload.rs:1779`):pingora 的接收端 `UnixAddr::new(path).unwrap()` → `unlink` → `bind().unwrap()` → `fchmodat().unwrap()` 全在 `bootstrap()` 里(`transfer_fd/mod.rs:143-176`),那时旧进程已经在排空。现在按「路径 ≤107 字节 → 父目录存在 → 父目录 `W_OK` → 同名不能是普通文件」四条查,顺序是有讲究的:长度先查,否则一个 130 字节的路径会先在「目录不存在」上给出误导的说明。调用点在 `plan_launch`(`src/main.rs:445`),**在写 pid 文件之前** —— 拒绝之后 pid 文件仍指向那个还在服务的进程,那个挡路的普通文件也还在原地(两条都写成了断言)。
- **那一枪改等「接收端真的绑上」**(`upgrade_receiver_ready`,`src/reload.rs:1880`;调用点 `src/main.rs:818`):判据是那个名字的 **inode 换了** —— pingora 先 `unlink` 再 `bind`,所以「有个新 inode 的 socket 在这里」就是绑上了的证明。**不能用 `connect()` 探**:接收端只 `accept()` 一次,然后从那条连接上 `recvmsg` 取 fd,探针会被它当成交接连接吃掉(自己把自己测死)。旧进程 `connect` 失败会重试 5 次 × 1s,所以「晚一点」从来不是问题,「起不来」才是 —— 那种情况不发信号:旧进程继续服务,新进程自己冷 bind 撞 `EADDRINUSE`、30 次之后退出,结果是一次**失败的升级**而不是一次空窗。
- **交接互斥锁**(`upgrade_lock`,`src/reload.rs:1837`):`<upgrade_sock>.lock`(0600,内容永远为空,`flock LOCK_EX|LOCK_NB`),从 `plan_launch` 一直持到 `bootstrap()` 返回(`src/main.rs:281`、`:292`)—— 正是「另一个 `--upgrade` 能把那个名字抢走」的窗口。第二个进程在开枪之前就看到 `is held by another --upgrade: only one handover can run at a time` 并退出。
- **`unix:` 管理口不再一次失败就放弃**(`bind_waiting_unix`,`src/admin.rs:950`):EADDRINUSE 的两种成因分开处理 —— 连不上说明那只是个留下的空文件(删掉立刻重绑),连得上才是旧进程还握着(等)。TCP 侧同一个循环的轮询从 500ms 压到 100ms(`src/admin.rs:932`、`:1013`):名字与端口在旧进程退出的那一刻就空出来,每慢一毫秒都是探针上的一次 `000`。
- **耗时可读**:`Server::watch_execution_phase()` 的 `Bootstrap` / `BootstrapComplete` / `Running` 由一个线程原样打点(`watch_handover_phases`,`src/main.rs:844`),`admin_api` 由两个 bind 点自己打(`src/admin.rs:362`、`:909`),`/status` 多一个 `handover`(`src/admin.rs:1636`),冷启动是 `null`。容器实测(`grace_period: 5s`,同机打流):`Bootstrap 0` → `BootstrapComplete 1005`(监听 fd 到手)→ `Running 1071`(开始服务)→ `admin_api 5085`。前三个就是流量真正换完手的时刻;最后那 5s 是 `grace_period` 的下限(旧进程排空完才松手),不是新代码的开销。
- **新增断言**(`tmp/upgrade_check.sh`,23 → 55 项):①`handover` 报出四个阶段与 `from_pid`;②同时起两个 `--upgrade` —— 恰好一个被拒、被拒的那个立刻退出、打流 0 掉流、pid 文件指向活下来的那个;③`upgrade_sock` 分别指到普通文件 / 不存在的目录 / 130 字节路径,三次非零退出且旧进程毫发无损;④`admin.listen: unix:/path` 的实例做一次交接,50ms 一轮的 `/healthz` 探针与打流并行,交接后新进程仍在回答那个 socket、日志里没有放弃那行。
- **没验的**:全部在容器里跑,部署机没跑;这一版二进制还没上部署机。名字换手那零点几秒的空窗在 50ms 探针下**一次没测到**,这不等于它是零 —— 要真消掉得把管理口的监听 fd 也交接过去,而 pingora 只搬它自己的监听 socket。6.59 方案里的第 ③ 条(`DRAIN_WINDOW` 15s 对 pingora 每 runtime 的 `graceful_shutdown_timeout_seconds` 默认 5s)这一轮**没做**。
### 6.61 静态响应的类型改成一张拿在手里能改的表(已实施)

**结论:扩展名 → `Content-Type` 从编译期的 `mime_guess` 换成随配置加载的一张 nginx `mime.types` 文件表(`server.mime_types`,默认 `/etc/orbweb/mime.types`;那个文件不在就用编进二进制的同一份)。它不在结构指纹里,改完 `orbweb reload` 就换表 —— 现网实测:把表里 `text/css css;` 改成 `text/plain css;`,一次 reload 之后同一个已经缓存过响应头的文件立刻发 `text/plain`,不需要 `--upgrade`。**

- 新模块 `src/mime.rs`。认 nginx 那份文件原样(`types { }` 外壳、`#` 到行尾、`.css` 与 `css` 等价、大小写不敏感、同一扩展名后写的赢),另外允许类型带参数(`text/plain; charset=utf-8 txt;` 直接可用,nginx 要 `charset` + `charset_types` 两个指令才做到)。五种写坏的行都报 `文件:行号` + 为什么(少分号、没有类型、类型后面没有扩展名、扩展名带斜杠、类型里有控制字符 —— 最后一条复用 `HeaderValue::from_str`,与 `return.content_type` 同一个谓词)。查表 `src/mime.rs:82` 先按原样命中、miss 才 `to_ascii_lowercase`,常见的 `index.html` 一次分配都不做。
- 表的流向:`Config::load_with`(`src/config.rs:1485`)→ `Config.mime: Arc<MimeTable>` → `build_site`/`build_location`/`build_static`(`src/router.rs:181,345,487`)→ `StaticSite.mime`(`src/staticfile.rs:63`)。跟着站点表同一次原子替换,所以一次 reload 里新路由与新表是同一瞬间生效的;`orbweb check` 与 `POST /check/site` 解析一份候选配置时也不会把正在服务的那张换掉(这是每个 location 持 `Arc` 而不是进程一张全局表的原因)。
- 每文件的响应头排版缓存 `HeaderTemplate.content_type` 由 `&'static str` 改 `Arc<str>`(`src/staticfile.rs:86`),值从表里克隆 `Arc`,不复制字符串;`response_header` 多收一个 `&MimeTable`,唯一的生产调用点 `src/proxy.rs:2229` 从 `StaticSite` 拿。`staticfile::content_type`(mime_guess 那个)删干净,`src/proxy.rs:2218` 的「这堆字节值不值得压」判定也改问表。
- 三条口径与 nginx 不同,都是刻意的:表里没有的扩展名(以及没有扩展名的文件)一律 `application/octet-stream`(nginx 的 `default_type` 默认 `text/plain`,那是个**会渲染**的猜测 —— 改名成 `.html` 的上传文件会被当页面跑);类型串原样进响应头;`/ui/` 的资源不走这张表,那批文件编在二进制里,类型也编在二进制里,一张被改坏的表不该让整个管理页面白屏。
- 「文件不在」分三种口径:默认那个路径不在 → 安静用内置的(容器与开发机天天走这一条,每次启动 warn 一次只会让人把警告关掉);**自己指的路径**不在 → error(`src/config.rs:1509`,写了路径却读了另一张表就是「写了没生效」);读得到但解析不过 → error 带行号。空串 = 明确只用内置。`conf/orbweb.yaml` 里写的就是默认路径,所以开发机上过 `check` 也不会报错。
- 现网实测(debug 二进制 + `/tmp` 一份表,`check` 报 `mime types /tmp/mimesrv/mime.types (127 extension(s))`):`a.html` → `text/html`,`a.css` → `text/css`,`a.qqq` → `application/octet-stream`,`a.wasm` → `application/wasm`,`a.CSS` 与 `a.css` 同一条(大小写不敏感)。改表 + `reload` → `a.css` 变 `text/plain`;把 `text/html` 那行的分号删掉 → reload 被拒并打 `mime.types:21: missing ';' -- a line is 'type ext1 ext2;'`,进程存活、旧表继续服务;补回分号再 reload 恢复 `text/html`。
- 顺手补了 nginx 那份文件缺的压缩/归档类型(`gz`/`zst`/`br`/`bz2`/`xz`/`tar` 一个都没有,而预压缩边车除了当替身也会被直接下载,那时类型说的是文件自己),并修好这份文件里 9 行被生成器挤坏的行(长类型与扩展名粘在一起、`octet-stream` 的扩展名被折成没有类型的下一行)—— 现在整份文件过自己的解析器,内置表在 `MimeTable::builtin()` 里解析一次,解析不过直接 panic。
- 没验的(当时):`/etc/orbweb/mime.types` 在部署机上的实际读取 —— 已在 6.63 的部署里量过(装上去、启动日志读到、改一行 reload 就换类型);Linux 容器里的 `cargo test` 没为这一轮重跑。
### 6.62 默认类型与 nginx 对齐:未知扩展名发 `text/plain`(已改)

**结论:表里没有的扩展名(以及没有扩展名的文件)从此发 `text/plain`,`src/mime.rs:29` 的 `DEFAULT_TYPE` 就是 nginx `default_type` 的默认值 —— 同一份静态目录在两边发出来的响应头一样,迁过来的人不必再逐条对。原来那个 `application/octet-stream` 是我自己选的口径,按「与 nginx 一致」改掉。**

- 不用加新键:表里写什么就发什么,所以「某类文件要下载而不是显示」仍然是改文件 —— `application/octet-stream exe dmg;` 加一行就够,等价于 nginx 的 `default_type application/octet-stream` 但按扩展名分得更细。
- 代价与 nginx 相同:浏览器会把不认识的字节**当纯文本显示**而不是下载。要一个 location 老实点就给它 `response_headers: {X-Content-Type-Options: nosniff}`。这一条写进了 `conf/mime.types` 的表头、`docs/03` 与 `docs/04` 的「扩展名 → `Content-Type`」。
- 跟着改的断言:`src/mime.rs` 的两条(测试改名成 `an_unlisted_extension_gets_the_default_type`)、`src/staticfile.rs:1860` 的 `mystery.qqqzzz` / `noextension` 两格、`src/config.rs:3010` 用常量而非字面量,以后再改口径只有一处。
- 压缩判定不受影响:`COMPRESSIBLE_MIME`(`src/staticfile.rs:129`)本来就吃 `text/` 与 `application/` 两个前缀,两种默认值都在「可压」那一侧。
- 实测(debug 二进制 + `/tmp` 一份表):`a.qqq` → `Content-Type: text/plain`,`a.html` 仍是 `text/html`,`check` 与 283 项单测全过。
### 6.63 带扩展名表的二进制部署上部署机,表在部署机上读到了(已部署,零掉流)

**结论:线上从 `9255a52`(sha `069c3644548d805e`,pid 3269640)换到 `918e543`(sha `ae3c3c1c634051c9`,pid 3278774),`/etc/orbweb/mime.types` 装上去并被读到 —— 启动日志 `mime types /etc/orbweb/mime.types (127 extension(s))`,6.61 挂着的「部署机上没量过」清了。两次交接期间公网探针 0 个 `000`、0 个 5xx。**

- 流程照 `docs/05`:本地 `pnpm build` → rsync 源码到 `/root/orbweb-src`(排除 `target`/`node_modules`/`tmp`/`.git`,带上 `web/dist`)→ 部署机上 `cargo build --release --locked` 3m58s → **新二进制先对线上配置 `check`**(`8 site(s), 3 upstream(s), 2 listener(s): configuration is valid` + 那一行表)→ 备份 `orbweb.prev-20261228-1725` → `install` + `mv -f` → drop-in 两段交接 → 归位三核对。
- 交接时刻:`17:27:07` 备份并换二进制 → `17:27:08` drop-in 到位 → `17:27:12` 接棒进程站好、`systemctl kill -s QUIT` → `17:27:21` `ss` 上 80/443/18080 已经在手工接棒进程(3278716)手里 → `17:27:28` `systemctl restart`(unit 当时是 dead,所以这是 start,带着 `--upgrade` 自己发那一枪)→ `17:27:41` 删 drop-in。归位:`MainPID` = pid 文件 = **3278774**,三口同一个 pid,`pgrep` 只剩这一个。
- 表是 `install -m 0644` 装的(0644 root:root),`runuser -u orbweb -- head` 读得到 —— **hardened unit 下 `/etc` 仍可读**这条在真机上确认了。线上 YAML 一个字没动:`server.mime_types` 的默认值就指那儿,所以这次交接只搬二进制。
- **表在真机上的三读**(站点 `mj.rust-doc.com`,`root:` 指向部署机上该站点的 `dist` 目录,放一个表里没有的 `orb-probe.orbtest`):`text/plain`(默认值)→ 往 `/etc/orbweb/mime.types` 加一行 `text/x-orbtest orbtest;` + `orbweb reload` → `text/x-orbtest` → 删掉那行再 reload → `text/plain`。改表换类型不需要 `--upgrade`,这一条从「容器里推的」变成「部署机上量过的」。
- 真资源没受影响:`/` 与 `/index.html` → `text/html`,`/assets/index-*.js` → `text/javascript`,都是 200。
- 探针(`tmp/deploy_probe.sh`,四条并行循环):`17:26:48–17:27:18` 覆盖了第一次交接(QUIT 17:27:12、fd 换手 17:27:21 前后)—— p443 61×200、p18080 62×200、p80host 59×301、p80ip 64×404,**没有一个 `000`**。第二次交接(17:27:28)探针已经停了没覆盖住,事后补跑一轮 25 样本四口 25/25;那一次 `ss` 上换手同样在秒级完成,但**探针没在它上面跑过**,严格说是个空档。
- 日志口径不变:`Downstream handshake error`(Cloudflare 回源 IP 的 TLS 握手失败)部署后 35 条 / 部署前 80 分钟 34 条。另外三条是交接本身的正常形状:`admin: 0.0.0.0:18080 is still held … waiting up to 20s`(`bind_waiting`)、`No incoming socket transfer, sleep 1s and try again`(接棒端在等 fd)、`no certificate for rust-doc.com`(apex 名没证的旧账)。
- 可点名而**没点**的(等拍板,要再来一次 `--upgrade`):`web` 口上 `book`/`manju`/`rust-ws` 都是 `redirect_https: true`(只答 301),按 6.53 的用法给它 `threads: 1`、`web-tls` 拿 3 才是标准形状;现在仍是 2+2。
### 6.64 线上按口分线程:`web` 1 个、`web-tls` 3 个(已部署,零掉流)

**结论:6.57 起就点名而没点的那条终于做了 —— `/etc/orbweb/orbweb.yaml` 里给 `web`(80,只答 301 与 ACME challenge)写 `threads: 1`、给 `web-tls`(443,真正干业务的口)写 `threads: 3`,`server.threads: 4` 不动。`--upgrade` 之后 `/status.listeners` 报的是 `web 1` / `web-tls 3`,启动日志同一句 `listen web: … 1 worker thread(s)` / `listen web-tls: … 3 worker thread(s)`。线上 pid 3278774 → 3280919,二进制没换(还是 `ae3c3c1c634051c9`)。**

- 结构性键,所以先演示了一次普通 `reload` 会被点名拒:进程日志 `reload failed, keeping the running configuration: listen \`web\`, listen \`web-tls\` changed; apply with \`orbweb run --upgrade\`` —— 改了文件而运行时不动,是这套语义要能被看见的样子。
- 改法就是插两行(各在它那口的 `addr:` 之后,带一句为什么),原文件备份 `orbweb.yaml.prev-20261228-1740`;`check` 过(`8 site(s), 3 upstream(s), 2 listener(s)`,表仍是 `/etc/orbweb/mime.types (127 extension(s))`)。
- 交接(`17:54:28` drop-in → `17:54:32` 接棒进程站好 + QUIT → `17:54:41` 三口已在手工接棒进程 3280827 → `17:54:48` systemd 接手 → `17:55:01` 删 drop-in):`MainPID` = pid 文件 = **3280919**,80/443/18080 同一个 pid。`/status` 的 `handover` 自己把耗时讲完:`Bootstrap 6ms` → `BootstrapComplete 1010ms`(监听 fd 到手)→ `Running 1423ms` → `admin_api 5056ms`(等旧进程排空才拿到管理口,`grace_period` 是下限)。
- **这一轮探针把两次交接都盖住了**:`SAMPLES=240`(约 120 秒)的四条并行循环 `p80host 240/240`、`p80ip 240/240`、`p443 240/240`、`p18080 240/240`,0 个 `000`、0 个 5xx —— 6.63 那个「第二次交接没读数」的空档补上了。
- 443 从 2 个 worker 变 3 个,部署机是 4 核:80 口那一份算力几乎全给了 443,而 80 上六个站点里三个是 `redirect_https: true`,一条 301 用不满一个线程。要再核一次口径的话:`/status.listeners[].threads` 是在听的数,`orbweb check` 不打这个数。

### 6.65 访问日志补回客户端原样的请求目标,`$request_uri` 的口径写清(已执行)

**结论:归一化把 `//`、`%2e`、`..` 折掉之后,原始拼写在服务端一处都不剩 —— 排障时问「客户端到底发了什么」没处问。补一格 `raw_target=`,只在归一化真改过路径时出现;顺带把 `$request_uri` 与 nginx 同名变量的差别写进文档。**

- 起因是核 `//` 的口径时把 nginx 读到了源码:它的 `$request`(访问日志)与 `$request_uri` 都是客户端原样,orbweb 这两处都是归一化之后。而「内部用归一化那份」这件事 nginx 今天也一样:请求行解析器在斜杠后再遇斜杠就置 `complex_uri`,合并动作在 `ngx_http_parse_complex_uri` 里(`merge_slashes` 开着就不写这一个斜杠),并且 `r->valid_unparsed_uri = r->empty_path_in_uri ? 0 : 1` 把原始串判成不可复用 —— 于是 `proxy_pass` 不带 URI 时回源用 `$uri`,默认缓存键也是 `$scheme$proxy_host$uri$is_args$args`。两边真正的差只剩「原始拼写留不留」这一件,orbweb 是丢了。
- 修法:`Ctx::raw_target` 只在 `normalize_path` 返回 `Some` 的那一支里取一次 `request_target`(普通请求根本不进这一支,零分配),日志侧 `AccessFields::raw_target` 再过滤一次:与被记录的 `path` 相同就不带。text 格式把它放在 `key=value` 尾巴的第一格(紧跟引号里那条请求行,找「客户端发了什么」的人就在旁边);JSON 是 `path` 之后的 `raw_target`,没改过是 `null` —— 键数 20 → 21,每行形状照旧,采集端不用改映射。
- 另一处与 nginx 的差**留在文档里而不是改代码**:`$request_uri` 这里是归一化后的那份,所以 `redirect_https` 的 301 会把 `//x//y` 写成 `/x/y`,nginx 会原样带过去。改成 nginx 那份反而要让 `$request_uri` 与缓存键、回源重新分家,正是 ctrl.blog 记的 BunnyCDN 无限重定向环的形状(缓存按归一化的存、回源按原始的发,后端对两者答案不同就永久错发)。口径定死:**内部一律归一化,原始拼写只留在日志这一格。**
- 复验:单测 `the_clients_own_spelling_is_reported_only_when_it_was_changed`(没改过的请求 text 里不出现这一格、改过的出现在请求行旁边;JSON 两种情况分别是值与 `null`);真机两站点(text 与 json 两种格式)逐条对上 `/a/b`、`/a//b`、`//a/b`、`/%2e/a`、`/a/./b`、`/a/../b`、`/a/../../b`、`/a//./b`、`/a%2F%2Fb`、`//admin/./secret.txt`:原样的 `null`/无此格,改过的原样进 `raw_target`。**踩到一个探针自己的坑:curl 默认就吃掉 `.`/`..` 段,要 `--path-as-is` 才发得出来**(`//` 它不吃,所以斜杠那一类一直看得见)。`cargo fmt --check` 干净、`cargo clippy --all-targets --all-features -- -D warnings` 无告警、`cargo test` 284 过 0 败。
- 文档:`docs/04` 变量表(`$request_uri` 那格改成「归一化之后」并点名与 nginx 的差别)、归一化那一段、text 与 JSON 两张字段表、JSON 键数 20 → 21。

### 6.66 `raw_target` 的二进制部署上部署机,线上日志里读到了(已部署,零掉流)

**结论:线上从 `ae3c3c1c634051c9`(pid 3280919)换到 `ed5a1755a1cf6e7e`(pid 3284527),两次交接四条公网探针 240/240 全中、0 个 `000`、0 个 5xx。线上访问日志里现在能读到 `raw_target=`,80 与 443 两个口都验到,普通请求仍然没有这一格。**

- 先推 GitHub:`762e1e7..6874a32`。流程照 `docs/05` 与 6.63:本地 `pnpm build` → rsync 源码到 `/root/orbweb-src`(排 `target`/`node_modules`/`tmp`/`.git`,带 `web/dist`)→ 部署机上 `cargo build --release --locked` 3m41s(cargo 在 `/root/.cargo/bin`,非登录 shell 的 PATH 里没有它)→ **新二进制先对线上配置 `check`**(`8 site(s), 3 upstream(s), 2 listener(s)` + `mime types … 127 extension(s)`)→ 备份 `orbweb.prev-20261228-1845` → `install` + `mv -f` → drop-in 两段交接 → 归位三核对。
- 交接时刻:`18:42:27` drop-in 到位 → `18:42:33` 接棒进程 3284423 站好、`systemctl kill -s QUIT` → `18:42:34` `ss` 上 80/443/18080 已在 3284423 手里 → `18:42:45` `systemctl restart`(unit 是 dead,所以这是 start,带 `--upgrade` 自己发那一枪)→ `18:43:08` `MainPID` = pid 文件 = **3284527**,`pgrep` 只剩这一个,三口同一个 pid → `18:43:09` 删 drop-in。`/status` 的 `handover`:`Bootstrap 7ms` → `BootstrapComplete 1011ms` → `Running 1319ms` → `admin_api 5067ms`(等旧进程松手才拿到管理口,`grace_period` 是下限)。
- 探针(`tmp/deploy_probe.sh`,`SAMPLES=240` ≈ 120 秒,两次交接都盖住):`p80host 240/240` 301、`p80ip 240/240` 404、`p443 240/240` 200、`p18080 240/240` 200。6.63 那个「第二次交接没读数」的空档这次没有。结构性键没动:6.64 分的 `web 1` / `web-tls 3` 换二进制之后原样在(`/status.listeners`),`fallback` 仍是 `null`,`journalctl -p warning --since 18:41` 一条没有。
- **线上读数**:80 口(`access.log`,`listener=web`)与 443 口经 Cloudflare 的 h2(`backrun.log`,`listener=web-tls`)各三条 —— `raw_target=/a//b`、`raw_target=/a/./b`、`raw_target=/%2e/a`,同批的 `/healthz` 无此格。**Cloudflare 不吞 `//`、`/.`、`%2e`**:从公网打进去,原样到了 origin,所以这一格在 CF 后面照样有用(它要是自己合并了斜杠,这格就只能从回环口看见)。
- 自然流量的量:部署后 7 分钟窗口里只有我这 6 条探针 —— 扫描器那一阵没来。于是拿今天的日志自己量了一遍:今天 3576 条 GET 里 423 个去重目标带 `//`、`%2e` 或 `.`/`..` 段,把它们全部重放到 `127.0.0.1:80` → **423/423 都出了 `raw_target`**(说明这 423 个是真被改过的,不是快路径的误判),种类是 422 条同一个 ASP `%E2%80%9D` 家族(路径里带 `..` 段)+ 1 条 `/boaform/adminformLogout//boaform/admin/login.asp`。也就是说这一格上线后大约每天 423 条(≈12%),几乎全是扫描器 —— 正好是它最该被看见的地方:那些 `..` 探测按原样留在日志里了。**这 423 条重放是我从 `127.0.0.1` 打的,落在 `access.log` 18:47 前后,别当自然流量读。**

### 6.67 访问/错误日志改成异步写线程,`server.log_flush` 可配,退出排空进 `onexit` 注册表(已执行)

**结论:日志的磁盘接触从请求线程全部挪到一条专用写线程;`Maintenance` 里焊死的每秒 flush 与 15 s drain 循环删掉,退出收尾改由 `onexit::DrainTask` 注册表驱动(SIGTERM/SIGINT/`--upgrade` 旧进程同一条 shutdown 广播,一个挂点覆盖三条路)。设计文档落在 `docs/12-async-log-writer.md`。**

- 动因:改造前每请求两把锁(全局 path→handle 表 + 每文件 `Mutex<BufWriter>`)且 64 KiB 满时的 `write(2)` 就地发生在 tokio worker 上,慢盘会按住整条 worker;错误日志更是每行一次无缓冲 `eprintln!`。pingora 以 `process::exit(0)` 收尾,`LogFiles::Drop` 在正常退出时根本不跑(旧注释自己承认),唯一的落盘保证是 `Maintenance` 尾部那段循环。
- 实现:`logging.rs` 重写为 `sync_channel(32 K)` + `log-writer` 线程(在 `Shared::build` 里 spawn,晚于 `bootstrap` 的 daemonize fork,线程不会丢);落盘三触发点 = 64 KiB 字节阈值(保留,`kill -9` 兜底)| 队列瞬时排空(空闲延迟≈0)| `server.log_flush`(默认 1 s,结构性键,已进 `structural_parts`)。`Flush`/`Reopen` 带 ack 同步等待(≤5 s),logrotate 的 `Reopen` 靠队列序排在旧行之后。`logger.rs` 加 `attach()`,bootstrap 后错误日志改投通道,之前直写终端。`RETRY_GAP`/`WARN_GAP` 随迁为写线程本地状态,告警直写 fd 2 + live ring(不走 `log::warn!`,防 error_log 同盘满时自放大)。`onexit.rs` 新模块:`DrainTask{name/drain/finish}` 注册表 + `ExitService` 后台服务,日志任务是第一个注册者。
- 语义变化(已写进 `docs/03`/`04`/`05`/`10`/`README`):`LogFiles::write` 从「已写入」变「已受理」,`src/proxy.rs` 的失败分支删除;live ring 在受理时发布,盘故障丢弃的行仍在 `GET /logs`;新增 `orbweb_log_dropped_total{reason}`/`orbweb_log_queue_depth`/`orbweb_log_open_files` 三个序列作盘满时的带外信号;写线程 panic 时生产者拿 `Disconnected` 退化为同步直写,日志不会静默停摆。
- 复验:`cargo check` 零告警;`cargo test` 284/284(新增 `shutdown_hands_the_queued_tail_over`(Bye 后排空且保序)、`a_broken_path_drops_lines_and_counts_them_instead_of_failing_the_writer`(坏路径丢行计数),改写 5 个旧 `LogFiles` 测试为 ack 同步语义);`./tmp/m2_check.sh` 325/325,其中「buffered lines are flushed on shutdown」走的就是新路径;手工 SIGTERM 用例(`log_flush: 300s` 下 3 请求 → TERM):3/3 行落盘,`BG onexit` 在 grace 内报 exited,进程 exit 0。`--upgrade` 旧进程路径本机(macOS)不可测,靠同一广播 + 单测覆盖。

### 6.68 异步写线程的第九轮 nginx 基准:`logged` 格先回退 23% 再修回,根因是睡醒 futex(已执行)

**结论:6.67 的异步写线程在 `logged` keepalive 格上比旧同步写器慢 23%(同日同容器对照:旧 78.8k 对新 60.4k),两处修复后 82.4k——反超旧基线 5.5%,六格全部与上一轮齐平。教训:把「挪出 syscall」当成全部工作不够,跨线程交接本身有唤醒成本,它会摊到每一行上。**

- 复测口径:同容器(Linux 容器,10 核)、同夹具、`ab -n 20000 -c 50` 三轮中位,`JOBS=logged` 快跑 + 最终全表(`RUN=/work/bench-final`);**基线用当天重跑的 `d4ad3c8`(改造前)而不是历史轮数字**——nginx 当天在 153.7k–193.6k 之间漂,历史轮只能看方向。
- 回退定位分两段。第一段:live ring 的访问行「受理即发布」让请求线程每行多付一次 `to_string` 拷贝 + `Arc` 分配 + 全局环锁(旧路径是写线程移动 `String`,零拷贝无竞争),而 `live::publish` 先拷贝再查门控——没配 admin 的进程也在白拷贝。修复:`publish` 门控前置(无 admin 时每行只剩一次原子读)。60.4k 只回到 60.4k→…实测 53.4k→60.4k。第二段才是大头:写线程排空即睡在 `recv_timeout`,高压下行间隔十几 µs,几乎每行都让生产者替全员付一次 `futex_wake` + 唤醒。修复:排空后先在 `queued` 原子计数上自旋 200 µs(`SPIN_WINDOW`,不碰队列锁、不挡发送方),真空闲才睡。60.4k→83.2k。
- 中途把 ring 发布整体挪去写线程试过:吞吐上去了,但 `slow` 复读行(请求线程发布)会抢在访问原件前面进页,`tmp/logs_check.sh` 的「the slow copy comes after the access line it repeats」当场抓住——这条序是文档契约,发布必须留在请求线程,靠门控前置降成本。
- 最终数字(第九轮,`bench-final`):logged keepalive 82.4k(旧写器同日 78.8k,nginx 193.6k)、logged 新建 44.1k(nginx 41.8k,反超)、static keepalive 95.4k、cache keepalive 50.5k 对 nginx 3.6k、RSS 32–55 MiB;hey P99 全格 ≤2.6 ms。`docs/11` 基准行改成九轮并记本回合。
- 复验:`cargo test` 284/284;`tmp/logs_check.sh` 39/39(顺序断言恢复);`tmp/m2_check.sh` 325/325(最终二进制);`docs/12` 补 `SPIN_WINDOW` 的 why 与「发布留在请求线程」的契约。

### 6.69 真机 x86 部署测试,第十轮 nginx 基准按口 8 线程(已执行)

**结论:x86 真机(x86_64 真机)上从零跑通:clone → `pnpm build` → `cargo build --locked --release` 1m32s → `check` / `run --test` → 管理口 + 页面 + metrics + reload → `tmp/upgrade_check.sh` 55/55 → `cargo fmt` / `clippy -D warnings` / `cargo test --all-features` 全绿(285 项,Linux 比 macOS 多一项)。基准两边按口 8 线程:新建连接六格贴平 nginx(−4.2% ~ −7.4%),keepalive 四格是 nginx 的 57%~73%,「内存显著更小」与「P99 更低」这两条在真机上达成。**

- 机器与工具链:Ubuntu 24.04.5、`Linux 7.0.0-56-generic`、AMD Ryzen 7 5800X(8C/16T)、62 GiB,`~/work/orbweb` 从 GitHub clone。rustc 1.101.0 走 rustup(在非登录 shell 的 PATH 里,**和部署机一样**要自己 `export PATH=$HOME/.cargo/bin`),node 22.15.0 走 nvm,pnpm 10.34.10 由 corepack 按 `packageManager` 拉。`web/package.json` 的 `engines.node >=22.22.0` 比机器上的 22.15.0 高,`pnpm install --frozen-lockfile` 与 `pnpm build` 都不拦,产物 1 304 字节的 `dist/index.html` 编进二进制,起来之后 `/ui/` 与它引用的一个 asset 都是 200。
- 环境两处坑,都不是代码:① `~/.cargo/registry/cache` 里 1735 个 `.crate` 有一批尾巴断了(`failed to unpack ... invalid gzip header`,6.66 在部署机上撞过同类),`gzip -t` 全表清一遍再删 `registry/src`,之后 `cargo build --locked --release` 一次过;② 这台机器 `sudo` 要密码,装不了 `apache2-utils` 与 `hey`,`apt-get download` + `dpkg-deb -x` 解到 `~/tools/prefix`,`ab` 外面套一层带 `LD_LIBRARY_PATH` 的 wrapper(`hey` 是静态 Go 二进制,直接软链)。
- 部署冒烟(`tmp/ub-deploy.yaml`:`threads: 8`、`admin` 挂 127.0.0.1:18090 开 `ui`、站点在 18091):`check` 与 `run --test` 都过,`/status` 报 `listeners[].threads: 8`;`/healthz` 不鉴权 200、`/status` 无 bearer 401、带 bearer 200;`POST /login` 换 cookie → `/whoami` 是 `via: session`;`PUT /log/level` 的 debug↔info 立刻生效;`/metrics` 92 行;`/logs?tail=2` 能看见刚打的访问行;`kill -HUP` 与 `orbweb reload` 之后进程仍在(配置版本 1 → 3)。`server.error_log` 在前景模式下那行 warn 也照打(见 `docs/05`),`/etc/orbweb/mime.types` 不在,读的是内嵌那张(127 extension(s))。
- **零停机升级在真 x86 上第一次跑:`tmp/upgrade_check.sh` 55 项全绿**(此前是容器与部署机)。
- **Linux 上 `cargo test --all-features` 原先根本编不过**:`src/fswatch.rs` 里那条 `#[cfg(target_os = "linux")]` 的 watcher 测试还在调早已删掉的 `FileEvents::for_paths`(现存的只有 `for_dirs`),macOS 上这一条被 cfg 掉,所以本地跑 284 项全绿看不见它,而 CI 是 ubuntu-latest —— `cargo clippy --all-targets` 与 `cargo test` 从 `044c8f4` 起就该红。改成 `for_dirs(&dir)`(盯目录,`IN_CLOSE_WRITE` 就是唤醒源)之后:fmt 干净、clippy `-D warnings` 无告警、`cargo test --locked --all-features` **285/285**,比 macOS 多的那一项正是这条 Linux-only 的测试。**教训:一条只在某个平台编译的测试,本地是零覆盖 —— 平台专属测试要在该平台上编一次。**
- 夹具改法(`tmp/bench_linux.sh`):两边线程按口对齐这件事原先写死 2,现在换成 `THREADS`(默认 8)—— nginx `worker_processes 8`,orbweb 主夹具 `threads: $((THREADS * 3))`(三个口各 8),单口夹具(`logged` / `staticfc` / `cachedisk`)`threads: 8`。另一处真机才有的坑:Debian 的 nginx 把 `--http-proxy-temp-path=/var/lib/nginx/proxy` 焊成绝对路径且 mode 700 `www-data`,非 root 跑 `cache` 格就是 `open() ... failed (13: Permission denied) while reading upstream`,而 `-p` 挪不动一个编译期绝对路径 —— 夹具里显式写 `proxy_temp_path` / `client_body_temp_path` 才成。
- 表(`ab -n 20000 -c 50` 三轮中位,`hey -z 3s -c 50`,原始输出在x86 真机的 `tmp/bench-8t/`):

| server | job | connections | RPS (median of 3) | mean ms/req | P99 ms | failed | hey P50/P95/P99 ms | RSS MiB | threads |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nginx | static | one per request | 25 886 | 1.932 | 2 | 0 | 0.4 1.3 3.1 | 120.7 | 26 |
| orbweb | static | one per request | 24 790 | 2.017 | 2 | 0 | 0.6 1.2 1.7 | 60.6 | 32 |
| nginx | static | keepalive | 167 977 | 0.293 | 1 | 0 | 0.2 0.5 1.2 | 120.7 | 26 |
| orbweb | static | keepalive | 120 036 | 0.412 | 1 | 0 | 0.3 0.5 0.8 | 64.6 | 32 |
| orbweb | staticfc | one per request | 24 987 | 2.001 | 2 | 0 | 0.6 1.1 1.6 | 45.3 | 15 |
| orbweb | staticfc | keepalive | 122 970 | 0.406 | 1 | 0 | 0.2 0.5 0.7 | 43.3 | 15 |
| orbweb | cachedisk | one per request | 23 664 | 2.094 | 2 | 0 | 0.9 1.4 1.8 | 68.2 | 47 |
| orbweb | cachedisk | keepalive | 106 547 | 0.469 | 1 | 0 | 0.5 0.8 1 | 66.9 | 47 |
| nginx | logged | one per request | 26 083 | 1.895 | 2 | 0 | 0.5 1.3 3.1 | 121.4 | 26 |
| orbweb | logged | one per request | 24 568 | 2.035 | 2 | 0 | 0.7 1.3 1.9 | 45.6 | 15 |
| nginx | logged | keepalive | 164 018 | 0.298 | 1 | 0 | 0.2 0.4 1.2 | 121.4 | 26 |
| orbweb | logged | keepalive | 119 900 | 0.411 | 1 | 0 | 0.3 0.6 0.9 | 43.6 | 15 |
| nginx | cache | one per request | 26 244 | 1.905 | 2 | 0 | 0.5 1.3 3.1 | 122.5 | 26 |
| orbweb | cache | one per request | 24 418 | 2.048 | 3 | 0 | 0.6 1.2 1.8 | 86.3 | 32 |
| nginx | cache | keepalive | 163 534 | 0.303 | 1 | 0 | 0.2 0.4 1.2 | 122.5 | 26 |
| orbweb | cache | keepalive | 119 175 | 0.409 | 1 | 0 | 0.3 0.5 0.8 | 84.5 | 32 |
| nginx | proxy | one per request | 24 778 | 2.018 | 2 | 0 | 0.6 1.6 2.3 | 123.4 | 26 |
| orbweb | proxy | one per request | 22 940 | 2.127 | 3 | 0 | 0.9 1.7 2.2 | 103.6 | 32 |
| nginx | proxy | keepalive | 161 782 | 0.300 | 0 | 0 | 0.4 0.6 0.8 | 123.5 | 26 |
| orbweb | proxy | keepalive | 92 961 | 0.470 | 1 | 0 | 0.5 1 1.4 | 99.9 | 32 |

- 新建连接六格 −4.2%(静态)/ −5.8%(带日志)/ −7.0%(缓存)/ −7.4%(反代),两边都贴着同一把 ~26k RPS 的天花板:50 并发每请求新建连接,ab 自己与内核的 connect + TIME_WAIT 就是瓶颈,这一档量的不是两家的差。keepalive 四格 57%~73%,比第七轮 4 核 部署机的 −45% ~ −59% 明显收窄,方向与 6.15 那句「这一格被每请求 CPU 顶住,不是一把锁」一致(同一格 threads 2 → 4 是 +48%)。
- 唯一比容器那几轮更难看的是反代 keepalive:−42.5%(92 961 对 161 782),hey P99 1.4 ms 对 0.8 ms —— nginx 那侧 `upstream { keepalive 64 }` 与 orbweb 的上游复用都在场,差距就是 pingora 每请求建 session 那一段。
- 「内存显著更小」在真机上是达成的:每一格 orbweb 43.3 ~ 103.6 MiB 对 nginx 8 worker + master 的 120.7 ~ 123.5 MiB(静态 60.6 对 120.7、带日志 43.6 对 121.4、缓存 84.5 对 122.5、反代 99.9 对 123.5),而且 orbweb 是一个进程、nginx 是 9 个。容器那轮「两边都是 ~51 MiB」是 2 worker 的口径,别拿它顶掉这一条。
- 「P99 更低」6 格里赢 5 格(静态 1.7 对 3.1 新建、0.8 对 1.2 keepalive;带日志 1.9 对 3.1、0.9 对 1.2;缓存 1.8 对 3.1、0.8 对 1.2),只有反代 keepalive 输(1.4 对 0.8)。P50 仍是 nginx 低(0.2~0.6 对 0.3~0.9),与吞吐同源。
- orbweb 对自己两格:`file_cache` 在静态上 +0.8%(新建)/ +2.4%(keepalive),比第五轮容器那轮的 +28% 小得多 —— 这台机器 16 线程、页缓存全热,`open`/`fstat`/`read` 那一档本来就摊薄了。`cache.dir` 那一格 −3.1% / −10.6%,与容器轮的 ±8% 散布同量级。
- 没验的:systemd 托管(`deploy/orbweb.service` 那条路要 root,这台机器 `sudo` 要密码);TLS / ACME 两格(基准夹具全是明文口);`/etc/orbweb/mime.types` 的实际读取(6.63 在部署机上量过,这轮没装)。

### 6.70 加压到 20 万请求 / 200 并发,并把 h2 拉进基准(已执行)

**结论:同一台 x86 真机、同一个 GitHub `aa13c66` 二进制,`ab -n 200000 -c 200` 与 `h2load -n 200000 -c 200 -t 8` 各三轮中位。加压挪出来一个弱点:反代新建连接从 −7.4% 掉到 −36.8%。h2 是另一处:静态 h2 成了对 nginx 最差的一格(−40.7%),而它相对自己的 h1 掉 22.6%,nginx 只掉 5.3% —— 差在 h2 那一层,不在静态路径。**

- 夹具(`tmp/bench_linux.sh`):`THREADS` 之外新增 `CERT` / `KEY` / `H2_THREADS` / `RUN_H2` / `FRESH_N`。nginx 侧加两个 `listen … ssl http2` 口(1.24 的写法,1.25.1 起改成 `http2 on;`),orbweb 侧单独一个进程两个 `listen[].tls.h2` 口(`threads: $((THREADS * 2))`,保持「按口 8 线程」的口径)。四个 h2 口在打流之前先 `curl --http2` 断言 ALPN 真协商到 h2,协商不到就退出 —— 否则「配了 h2 其实答的是 h1」会读成一组能看的数字。x86 真机上那份 checkout 保持 GitHub 干净态,改过的夹具放 `~/bench/tmp/bench_h2.sh`,`BIN` 指向 GitHub 版二进制。
- 新建连接那一档不能跟着加 `-n`:~25k conn/s × 60 s TIME_WAIT 要 150 万个临时端口,默认 `ip_local_port_range` 只有 ~28k,而 `tcp_tw_reuse` 是 root 的 sysctl。所以那一档固定在 `FRESH_N=20000`,keepalive 与 h2 吃 `N=200000`,表头把这件事打出来。
- h2 只能由 `h2load` 打(`ab` 与 `hey` 都是 HTTP/1.1 生成器)。三处坑:h2load **没有 `-k`**(那是 `nghttp` 的短选项,h2load 直接报 invalid option),它本来就不校验对端证书,所以自签的 `conf/certs/example.*` 不用任何开关;1.59 的汇总**没有百分位表**,只有 min/max/mean/sd,所以 h2 表没有 P99 列,别拿 hey 的列去补(hey 也是 h1);`--http1` 在 1.59 里叫 **`--h1`**,写错是「无法识别的选项」,而调用失败被这一版脚本读成 0 RPS 而不是报错 —— 第一次跑就整列是 0。
- h1-over-TLS 参照行用同一个 `h2load --h1` 打同样四个口,所以 h2 与 h1 的差里不夹压测器;它与上面 ab 那张表**不是同一口径**(h2load 比 ab 便宜得多:nginx 静态 keepalive 213.2k 对 ab 的 166.0k),别对撞。
- 加压表(`ab -n 200000 -c 200`,新建连接档 20 000,三轮中位):

| server | job | 连接 | RPS | 每请求均值 ms | hey P50/P95/P99 ms | RSS MiB |
| --- | --- | --- | --- | --- | --- | --- |
| nginx | static | 新建 | 26 067 | 7.673 | 1.9 5 7.7 | 129.9 |
| orbweb | static | 新建 | 24 704 | 8.096 | 2.5 4.4 6.4 | 65.3 |
| nginx | static | keepalive | 166 024 | 1.205 | 0.6 2.1 3.9 | 129.9 |
| orbweb | static | keepalive | 119 659 | 1.664 | 1 2.1 3.6 | 66.0 |
| orbweb | staticfc | 新建 | 24 836 | 8.087 | 2.4 4.2 6.3 | 50.6 |
| orbweb | staticfc | keepalive | 120 858 | 1.649 | 0.8 1.8 3 | 49.1 |
| orbweb | cachedisk | 新建 | 22 453 | 8.906 | 3.5 4.7 6.3 | 72.5 |
| orbweb | cachedisk | keepalive | 104 847 | 1.908 | 1.7 3.5 4.5 | 78.4 |
| nginx | logged | 新建 | 25 911 | 7.249 | 2 5 7.6 | 130.5 |
| orbweb | logged | 新建 | 24 370 | 8.269 | 2.7 5 7 | 47.7 |
| nginx | logged | keepalive | 163 947 | 1.198 | 0.7 2 3.7 | 130.5 |
| orbweb | logged | keepalive | 117 424 | 1.714 | 1.2 2.4 3.9 | 50.2 |
| nginx | cache | 新建 | 26 155 | 7.601 | 2.1 5 7.6 | 131.6 |
| orbweb | cache | 新建 | 24 390 | 8.208 | 2.6 4.4 6.1 | 93.3 |
| nginx | cache | keepalive | 165 283 | 1.201 | 0.7 2.1 3.7 | 131.6 |
| orbweb | cache | keepalive | 120 185 | 1.675 | 1 2.1 3.5 | 93.2 |
| nginx | proxy | 新建 | 24 828 | 8.055 | 2.4 5.6 8.1 | 133.8 |
| orbweb | proxy | 新建 | **15 693** | 12.912 | 3.4 6.3 8.2 | 119.1 |
| nginx | proxy | keepalive | 163 228 | 1.207 | 1.4 2.3 3.1 | 133.9 |
| orbweb | proxy | keepalive | 95 452 | 2.099 | 1.8 3.5 4.7 | 111.6 |

- h2 表(`h2load -n 200000 -c 200 -t 8`,同一批 TLS 口,`--h1` 是同一生成器的 HTTP/1.1 参照):

| server | job | 协议 | RPS | min ms | mean ms | max ms | failed | RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nginx | static | h2 | 201 765 | 0.038 | 0.760 | 20.110 | 0 | 158.9 |
| orbweb | static | h2 | 119 713 | 0.060 | 1.590 | 17.130 | 0 | 76.1 |
| nginx | static | h1 | 213 215 | 0.043 | 0.738 | 23.840 | 0 | 159.4 |
| orbweb | static | h1 | 154 550 | 0.051 | 1.250 | 21.380 | 0 | 73.2 |
| nginx | proxy | h2 | 99 440 | 0.080 | 1.650 | 27.580 | 0 | 160.3 |
| orbweb | proxy | h2 | 75 438 | 0.114 | 2.420 | 22.340 | 0 | 109.3 |
| nginx | proxy | h1 | 122 505 | 0.068 | 1.440 | 34.700 | 0 | 160.2 |
| orbweb | proxy | h1 | 90 770 | 0.114 | 2.120 | 23.520 | 0 | 104.2 |

- keepalive 四格的比例**不随并发变**:静态 −27.9%(C=50 时 −28.5%)、带日志 −28.4%(−26.9%)、缓存 −27.3%(−27.1%)、反代 keepalive −41.5%(−42.5%)。这一档从头到尾是同一件事:每请求 CPU。
- **反代新建连接从 −7.4% 掉到 −36.8%**(15 693 对 24 828):C=50 时两边都被 ~26k 的建连天花板压着看不出差别,并发抬到 200 把天花板抬开之后,`accept→task` 交接的成本才露出来。这就是 `docs/11` 已知取舍里「pingora 的 accept→task 交接比 nginx 的每 worker 独立 epoll 贵」那条在高并发下的数字(那条原先只有 2 worker 与 4 worker 的容器口径)。
- **h2 里最差的是静态**:119 713 对 201 765(−40.7%)。同一格里 nginx 从自己的 h1 213 215 只掉到 201 765(−5.3%),orbweb 从 154 550 掉到 119 713(**−22.6%**)—— 所以这一格的差距在 h2 那一层,不在静态路径。反代两格的 h2/h1 落差两边接近(nginx −18.8%,orbweb −16.9%),反代 h2 的 −24.1% 基本就是反代本身的比例,不是 h2 额外欠的。
- h2 的每请求均值也是 orbweb 高(静态 1.590 对 0.760 ms,反代 2.420 对 1.650 ms),min 同样(0.060 / 0.114 对 0.038 / 0.080 ms)。RSS 仍是 orbweb 省:h2 静态 76.1 MiB 对 nginx 158.9 MiB。
- 并发抬到 200 之后 hey 的 P99 关系没翻面:8 个对照格里 orbweb 低 5 格(新建 6.1~7.0 对 7.6~7.7;keepalive 3.5~3.6 对 3.7~3.9),反代两格 nginx 低。
- 没验的:h2 的并发流上限差(nginx 128 对 pingora/h2 的 100)没单独量 —— 200 条连接每条只用得到个位数流,撞不到上限;TLS 握手与新建 TLS 连接的成本没测(这一版夹具只测稳态打流);`http2_read_timeout` / `write_timeout` 这些 pingora 默认值在场,但这一轮没造慢客户端。

### 6.71 部署机源码改成 git 跟踪、二进制换到净化后的 `main`,配置同步后交接上线(已部署)

**结论:部署机的 `/root/orbweb-src` 从「rsync 出来的裸树」变成 git 跟踪的 `main`@`0ff9d62`,线上二进制从 `ed5a1755a1cf6e7e`(6.66 那次)换到 `08b12d724de12999`,配置只加了一条 `server.admin.audit_log`;三轮换进程 + 一次 reload,业务口 80 全程 480/480,443 掉 3 次采样,管理口掉 1 次(已知空窗)。**

- **源码同步的方式**:部署机直连 GitHub 是 `Permission denied (publickey)`,它自己 fetch 不动。所以在那边 `git init -b main` + `receive.denyCurrentBranch ignore`,由本机 `git push 部署机上的 bare 仓库 main`,再在部署机 `git reset --hard main` —— 从部署机的角度看仍然是「只拉不提交」,它不产生任何提交。推完 `git status` 只剩一个 `?? .github/`(净化历史删掉的目录留在盘上),删掉后工作区干净。
- **`web/dist` 是 gitignore 的,得单独带**:`pnpm build`(bundle 仍是 `orbweb-B63xrWKi.js`,说明前端自 6.46 起没变)→ `rsync -a --delete` 到部署机,否则 `include_dir!` 会把上一版的资源编进去。
- **构建**:部署机 `cargo build --release --locked` 5m00s,无告警。换法照旧:备份 `/usr/local/bin/orbweb.prev-20261229-0148` → `install` 成 `.new` → `mv -f`。
- **配置同步的实际结论是「几乎不用改」**:自 6.66 的构建之后新增的键全部可选 —— `server.log_flush`(未配 = 1s)、四个下游期限(30/60/60/60s)、`server.admin.metrics_token`、`server.admin.ready_upstreams`(空 = `/readyz` 恒 200);管理口默认从 `0.0.0.0:18080` 挪到 `127.0.0.1:18080`,线上是显式写着的 `0.0.0.0:18080`,不受默认影响;`conf/mime.types` 与线上那份**有效行 md5 相同**(`0204409e1cd7794a7175c9af6df9b9d6`),差的只是注释;`deploy/orbweb.service` 与线上 unit 去掉注释后只差一行 `Documentation=`。
- **唯一真加的一条**:`server.admin.audit_log: /var/log/orbweb/audit.jsonl`(缺它新版 `check` 会告警)。它是 `server.admin` 里的启动时键,改了要换新进程。端到端验过:一次 `orbweb reload` 之后落了一行 `{"actor":"sighup","from_file":true,"ts":"2026-12-28T17:53:20Z","version":2}`,文件 `644 orbweb:orbweb`。`PUT /log/level` 两次 200 但**不产生审计行**(它不是配置应用),这与 `docs/07` 的「只在应用成功后追加」一致。
- **交接**:线上那版是支持 `SIGQUIT` 发 fd 的(6.66 就是它交接过两次),新版 `f3e08c2` 把接收侧也修回来了,所以走 `docs/05` 的 systemd 二次交接:drop-in 加 `--upgrade` → `runuser -u orbweb -- setsid …` 手工接棒 → 等旧进程排空、unit 转 inactive → `systemctl start`(systemd 起的进程再从手工进程接一次)→ 删 drop-in + `daemon-reload`。最终 `MainPID` = pid 文件 = **3311938**,80/443/18080 同一个 pid,`pgrep` 只剩一个。为了 `audit_log` 又重复了一轮同样的两步。
- **探针**(`tmp/deploy_probe.sh`,公网四条):第一轮盖住前两次交接,**四条各 300/300 全中,管理口一次空窗都没有**(6.47/6.48 两次部署各复现过 1~2 次 `000`)。第二轮盖住后两次交接 + 那次 reload:80 **480 次全中**;443 **3 次 `000`**(01:52:12 在 fd 转移窗口内、01:52:40 在下一次交接、01:53:20 正好是 reload 那一刻而服务端日志只有正常的 apply 行);18080 **1 次 `000`**(01:52:31,管理口不在 fd 交接名单里、只能等旧进程松手 —— 这个空窗第三次复现)。比 6.66 的 240/240 差一点,差在 443 的 3 个采样(≈1.5 s),没到能骗过 Cloudflare 重试的量,但**它不是零**。
- **复验**:`/healthz` 200;80 不带 Host 404、带 `Host: backrun.cn` → `301 https://backrun.cn/`;443 `backrun.cn` 200/90 B、`www.backrun.cn` 与 `www/book/ws/mj.rust-doc.com` 都 200;`18080/` → `307 /ui/`,`/ui/` 200,`/status` 无密码 401。`last-good` 换成了新的代际格式并确实写进去了(`generation-3311938-2` 被 `current` 指着,旧格式的 `orbweb.yaml` 还躺在同一个目录里被新代码忽略)。
- **没动的**:管理口仍是 `0.0.0.0:18080` + `allow: ["all"]`,新版 `check` 会为它告警(公网明文 HTTP 上摆着口令),收不收窄是策略,不替用户改;`ready_upstreams` 留空,`/readyz` 恒 200;`rust-doc.com` 裸域**没有 DNS 记录也没有证书**(`getent` 空、ACME 目录里只有 `www/book/mj/ws` 四个 + `backrun.cn`),所以 `https://rust-doc.com/` 是 `000` —— 本轮之前就如此,不是升级弄坏的。

### 6.72 管理口收拢到回环,公网改走 `orbweb.backrun.cn`,`/readyz` 挂上关键上游(已部署)

**结论:`server.admin.listen` 从 `0.0.0.0:18080` 收到 `127.0.0.1:18080`,公网摸管理页的路换成 `https://orbweb.backrun.cn`(新站点 `orbweb-ui` 从 443 反代回环的 18080);`ready_upstreams` 挂上三组真后端。两轮交接,443 掉 5 个采样,新域名在证书下来之后全程可用。**

- **改了什么**:`server.admin` 现在是 `listen: 127.0.0.1:18080` + `allow: ["127.0.0.1", "::1"]` + `real_ip_from: ["127.0.0.1", "::1"]` + `ready_upstreams: ["manju-api", "rust-ws-api", "rust-ws-room"]`;`conf.d/xg.yaml` 多一个 upstream `orbweb-admin`(`servers: ["127.0.0.1:18080"]`,`read_timeout: 86400s`)与一个站点 `orbweb-ui`(`server_names: ["orbweb.backrun.cn"]`,`listen: [web, web-tls]`,`redirect_https`、`auto_tls`)。备份 `orbweb.yaml.prev-20261229-0205`、`conf.d/xg.yaml.prev-20261229-0205`。`check`:9 站点 / 4 上游 / 2 监听口 valid,**「非回环 HTTP」那条告警消失了**,只剩 CF 清单那两条与审计 fail-open 那条。
- **为什么 `allow` 与 `real_ip_from` 都只放回环**:`allow` 查的是 **socket 对端**,而这条路上对端永远是自己的反代(从 `127.0.0.1` 连过来);`real_ip_from` 决定谁写的 `X-Forwarded-For` / `X-Forwarded-Proto` 算数,orbweb 自己反代会写这两个头(`src/proxy.rs:794` 写 `X-Forwarded-Proto`)。实测从公网机器登录,`/whoami` 的 `address` 是 `198.51.100.12`(那台机器的公网出口),不是 `127.0.0.1` —— 链路是对的。写成裸 IP(`/32`)而不是 `127.0.0.0/8`,免得又吃一条「过宽 CIDR」告警。
- **`read_timeout` 为什么拉到一天**:管理页的 `/logs/stream` 是一条不结束的响应(`web/src/hooks/useLogStream.ts` 用 `fetch` 读,不是 `EventSource`),30s 会把它掐掉,与 `rust-ws-room` 那条同一个理由。实测走反代拿得到 `event: hello` + `event: access`。
- **第一张证书要人下单**:`auto_tls` 只把**续期**变自动,首张得 `POST /certs/issue {"site":"orbweb-ui"}`(`docs/07` 的 `/certs` 计划里那格叫 `awaiting_first_order`;启动日志也会点名:`1 site(s) have no certificate of their own yet (orbweb-ui)`)。下单回来 `names: ["orbweb.backrun.cn"]`,`notAfter 2027-03-28`。这一条在证书下来之前,`https://orbweb.backrun.cn/` 是 `000` —— 不是坏了,是还没签。
- **`/readyz` 的证据**:`/readyz` → `200 ready`;`/readyz/details` → `critical_upstreams: ["manju-api","rust-ws-api","rust-ws-room"]` 加每个站点的 upstream 健康位。**503 那一支没实测** —— 要验得停掉一个真后端,不值当为它动 8188/9080。
- **探针改了**(`tmp/deploy_probe.sh`):公网 `18080` 的期望从 `200` 改成 `000`,新增 `pui` 打 `https://orbweb.$DOMAIN/healthz` 期望 `200`(这条跟着 fd 交接走,比原来的管理口那条更有意义)。结果:p80host 220/220、p80ip 220/220、**p443 215/220(5 次 `000`,全在两次交接的窗口里)**、pui 75/220(前 144 次 `000` 是证书还没签下来,另有 1 次 `502` 在交接瞬间管理口没人接)、p18080 197/220 是 `000` + 23 次 `200`(旧进程松手前的尾巴)。
- **复验**(全部从公网机器打 `203.0.113.145`,绕开本机代理):`POST /login` → `{"ok":true,"via":"session","csrf":…}`;带 cookie `GET /whoami` → `via: session` + 真客户端地址;`/ui/` 200 / 1304 B;`/status` 无凭据 401、带 Bearer 200;`http://orbweb.backrun.cn/` → `301 https://orbweb.backrun.cn/`;`127.0.0.1:18080/healthz` 200 而 `203.0.113.145:18080/healthz` 连不上。
- **保持全开(已定)**:`orbweb-ui` 站点不写 `access:`,`[]` = 任何来源都放行,`/ui/` 与 API 对公网开放,拦事的只有口令与那 10 次/60 秒的每来源失败预算。拦得住扫描器的白名单要写成 `allow: <IP/32>` + `deny: all` 两条(一条都没命中是**放行**,只写 `allow` 不成白名单),热加载就能加,哪天想收随时收。
- **没做的**:`/readyz` 的 503 支路没实测;`metrics_token` 仍空(要抓 `/metrics` 的进程得用管理口令或给它单独一个)。

### 6.73 代理错误按来源降级、管理页资源压缩、系统日志加等级筛选(已实现)

**结论:三件事一起做完并端到端验过 —— 代理最终错误里来源是下游的那一路从 `ERROR` 降成 `WARN`(行首改成 `Fail to proxy (client side)`),`/ui/` 的内嵌资源按 `Accept-Encoding` 回 br/gzip 并带 `Vary`,管理页日志页与 `GET /logs`、`/logs/stream` 加上系统日志的等级阈值筛选。验证:Rust 345/345、`clippy --all-targets --all-features -D warnings` 与 `fmt --check` 干净、`--no-default-features` 编得过;前端 234/234 + `tsc -b` 干净;`tmp/logs_check.sh` 从 45 项扩到 **75 项全过**;浏览器里实测选 WARN 之后流重开为 `kind=error&tail=200&level=warn`、屏幕只剩 WARN 行。**

- **降级只认 `esource() == Downstream`**:`src/proxy.rs` 的 `suppress_error_log` 现在两段 —— 原来那段(我们自己答出去的 4xx,非上游来源)照旧静默丢掉;新增的一段把下游来源的最终错误用 `log::warn!` 原样重打一遍(同样的错误文本、方法、URI、Host、客户端地址)再返回 `true`,pingora 自己那条 `ERROR` 就不再出现,上游与内部错误一字不动。管理页每切一次日志标签页就留下一条 `Client closed H2`,就是这个形状。
- **实测把 h1 与 h2 分开了**:同一个 1 MiB 静态体、同一个限速中途放弃的 curl,**HTTP/1.1 那一发根本不产生代理错误**(两个级别都没有 `Fail to proxy`),h2 那一发产生 `Downstream H2Error context: cannot reserve capacity` 并落到 WARN。所以线上 journald 里成串的那一类只有走 h2 才会撞上,`docs/05` 的排障行按这个改过:客户端侧那一路不用再把 `pingora_proxy` 整个关掉,而「请求头都没读完」那一类出自 pingora 读请求那段,不经过这个钩子,仍然 `ERROR`。
- **压缩只做管理页,是因为它绕不过去**:内容站点的压缩在 pingora 的出向流里,`/ui/` 是 axum 自己发的响应,没人替它压。入口 bundle 原样 486.87 KB / gzip 161.74 KB,手机首屏要付两次。`chosen_coding` 按 br → gzip 选(`q=` 不解析,浏览器与 curl 发的那一串都没有 `q`),`identity`、没头、认不出的都原样发;`Vary: accept-encoding` 无条件带上。每个资源每个进程只编一次:哈希文件名不可能在一次运行里变,所以按内嵌字节的指针缓存编码结果,之后是同一块 `Bytes` 的零拷贝复用(`static LazyLock<Mutex<HashMap<…>>>`,与 `src/cache.rs:2212` 同一写法)。`brotli`/`flate2` 因此从 `[dev-dependencies]` 提到 `[dependencies]` —— 两个版本(`3.5.0`/`1.1.11`)本来就在 `Cargo.lock` 里、经 pingora 进树,这一步只是声明,不多编一个编译单元。
- **等级筛选是阈值,而且只管系统日志**:选 `warn` 同时给 ERROR 与 WARN。两处实现细节是实测逼出来的 —— ① `tail` 必须筛完再截,否则「200 行 WARN 以上」会变成「最新 200 行里剩几行算几行」;② **访问日志的行不参与筛选**,因为站点没配 `access_log.file` 时那些行是经 logger 进环的、前缀带 `INFO access`,配了 `file` 的同一行又从前缀都没有(是从盘上读回来的),按文本排级会让同一个请求因一处配置细节被筛掉。等级从行首读,自己写的行是 `[时间 级别 target]`,再打一份的行(慢请求)只有 `[级别 target]`,两种都认 —— 第一版按固定位置取第二个 token,于是把 `slow` 当成等级读,`level=error` 筛不掉它,这条现在有单测钉住。读不出级别的行(折行、依赖自己写 stderr 的行)任何阈值都留着。
- **接口形状**:`GET /logs` 与 `/logs/stream` 收 `?level=error|warn|info|debug|all`(默认 `all`),响应与 `hello` 事件回一行生效的 `level`,写错值 `400` 并点名是哪个值;`/logs/stream` 的等级跟着每次请求走(不是服务端记住的状态),重连必须把它重新带上 —— 续传只认 `Last-Event-ID`,少带一次屏幕就从阈值悄悄变回全量,所以 URL 与请求头的拼装抽成了 `connectRequest` 并给它单独加了 4 条单测。页面只在看得见系统日志时给这个控件(`kind=access` 时参数根本不发出去),换等级与换种类一样重开流、清零游标。
- **本机也能验了**:本机 `rustc 1.100.1` 编不过这棵树(别人的代码里 5 处 E0308/E0599,`rustfmt` 口径也不一致),之前 fmt/clippy/test 只能上真机跑;装了 `1.101.0`(`rustup toolchain install 1.101.0 --profile minimal -c rustfmt -c clippy`,11 秒)之后本机就是可信环境,这一轮的 fmt/clippy/test/e2e 全在本机完成。
- **没做的**:周期性重发的配置告警没收敛(`audit logging is disabled` 这类每 60 秒又一条,25 行的环里占了 11 行;`real_ip_from` 过宽那条同理,要不要每个进程只说一次是策略,等用户定);`level` 不写回配置也不影响 `PUT /log/level` 那个进程级开关(两件事:一个是读侧筛选,一个是写侧音量)。

### 6.74 6.73 那三项上线:两轮 fd 交接,业务口零丢失(已部署)

**结论:`8501750` 推到 GitHub 后同步到部署机并重编换进程,两轮交接(3323910 → 手工 3329833 → systemd 3330027),公网探针 300 次采样里 80/443 一次没掉,只有管理页那条 502×1 —— 管理口不在 fd 交接名单里,是已知空窗。三项功能都在真流量上取到了证据。**

- **同步方式照 6.71**:`git push origin main` → `git push 部署机上的 bare 仓库 main` → 部署机 `git reset --hard main`(它仍然只拉不提交,不产生提交);`web/dist` 是 gitignore 的,单独 `rsync -a --delete`,否则 `include_dir!` 会把上一版资源编进去。
- **构建与换法**:部署机 `cargo build --release --locked` 5m30s 无告警;新二进制 `33472e1018bc431a`,旧的那份备份成 `orbweb.prev-20261229-0406`(`08b12d724de12999`);`install` 成 `.new` 再 `mv -f`。换之前用新二进制 `check`:9 站点 / 4 上游 / 2 监听口 valid,**没有新增告警**。
- **交接**:drop-in 让下一次 `start` 带 `--upgrade` → `runuser -u orbweb -- setsid …--upgrade` 手工接棒(40 个 0.5s 之后旧 unit 转 inactive)→ `systemctl start` 二次接管(手工进程 41 个 0.5s 后排空退出)→ 删 drop-in + `daemon-reload`。`MainPID` = pid 文件 = **3330027**,80/443/18080 同一个 pid,`pgrep` 只剩一个;`sha256sum /proc/<pid>/exe` 是 `33472e1018bc431a`,证明跑的就是新镜像。运行中进程的 `argv` 里还留着 `--upgrade`(它继承自那次 `start` 的 drop-in),drop-in 已删,下次正常重启是干净的 `ExecStart`。
- **探针**(`tmp/deploy_probe.sh`,`SAMPLES=300`,盖住两次交接):p80host **300/300**、p80ip **300/300**、p443 **300/300**、pui **299/300**(那 1 次 `502` 是管理口空窗,6.47/6.48/6.71/6.72 各复现过)、p18080 **300/300**(期望就是 `000`)。业务口零丢失,比 6.72 那轮 p443 掉 5 个采样好。
- **压缩的线上证据**(打 `https://orbweb.backrun.cn/ui/assets/index-DvLZPQav.js`,走它自己的反代):不发 `Accept-Encoding` → 217 629 B 原样;`gzip` → `content-encoding: gzip` 72 734 B;`gzip, br` → `content-encoding: br` **66 966 B**(-69%),`vary: accept-encoding` 与 `immutable` 都还在,前置那一跳没有二次压缩。
- **等级筛选的线上证据**:`?kind=error&level=warn` 回 16 行(14 WARN + 2 ERROR,INFO 全没了),不带 `level` 回 53 行(37 INFO + 14 WARN + 2 ERROR);`?level=worn` → `400 {"error":"`worn` is not a level; …"}`。
- **降级的线上证据**:公网那条 SSE 流读两秒掐掉,留下 `WARN  orbweb::proxy] Fail to proxy (client side): Downstream H2Error context: Peer: addr: 127.0.0.1:18080 …` —— 就是原来那条 `ERROR pingora_proxy`。换二进制之前最近 2000 行 journald 里有 **19 条** `ERROR pingora_proxy] Fail to proxy`(12 条 `Downstream H2Error`、6 条 `Downstream ReadTimedout`、1 条 `Downstream ConnectionClosed`,全是下游来源);换完之后同一时间窗里剩的 2 条 `ERROR` 都是 `Upstream`(交接瞬间的 `ConnectionClosed` 与一次 `ConnectRefused`),该降的一条都没漏,该留的一条没少。
- **没做的**:6.73 那条待定项还在(周期性重发的配置告警没收敛)。

### 6.75 监听阶段的握手失败按 nginx 的口径降成 WARN(已实现)

**结论:公开端口上量最大的两类噪音 —— 对端没把 TLS 讲完、选好 h2 又不写 preface —— 在 `vendor/pingora-core` 的调用点从 `error!` 改成 `warn!`;同一段里的 `Accept() failed`、`shutdown_signal error` 仍是 `ERROR`,所以这不是把 target 静音,真故障照打。验证:`fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 干净(vendor 两个文件零告警)、Rust **345/345**、`tmp/logs_check.sh` 从 75 项扩到 **82 项全过**(新增 7 项:三次裸关 + 两次 preface 前断开,断言两类都是 WARN、都不再是 ERROR、`level=error` 阈值下 0 条)。**

- **动机的数字**(部署机 48 小时 journald,7181 行):ERROR 5860 / WARN 351,其中 **4726 条是同一句** `pingora_core::services::listening] Downstream handshake error … error:0A000126 unexpected eof while reading`;12-28 17:34–17:39 六分钟里 2400+ 条(峰值 453 条/分钟),来源分散到单 IP 最多 34 条(`220.79.6.71` 92、`211.236.7.141` 86、`169.239.10.234` 73、`103.42.195.55` 69)—— 一次分布式扫描。同类还有 `Downstream handshake timeout` 66 条、`pingora_core::apps] H2 handshake error … connection closed before reading preface` 20 条。业务侧 ERROR 在换二进制之后是 0。
- **nginx 的口径是实测出来的**(本机 1.31.6,`error_log … info`,否则那几类根本看不见):TLS 口连上就关 `client closed connection while SSL handshaking`、明文打到 TLS 口、h1 中途放弃 `client prematurely closed connection while sending response to client`、反代里客户端放弃 `… so upstream connection is closed too`、h2 撤流 `client terminated stream 1 with status 5`、半个请求头就关、请求头超时 —— **整类都是 `[info]`,一轮下来一条 `[error]` 都没有**;留在 `[error]` 的是 `connect() failed … while connecting to upstream` 与 `open() … failed`(后者另给一个 `log_not_found off` 开关)。也就是说 nginx 是在调用点定级、由阈值把噪音挡在写侧,而不是事后筛。
- **为什么改 vendor 而不是 `src/logger.rs`**:① 精确 —— logger 里只能按文本认 `Downstream handshake`,pingora 换个措辞就悄悄失效;② 阈值语义诚实 —— `RUST_LOG='pingora_core::services::listening=error'` 与 `PUT /log/level` 现在真能把它挡在写侧(在 logger 里降级会打出一条「ERROR 记录、WARN 前缀」的行,`RUST_LOG` 判的还是原级别);③ 这棵树已经为握手行为改过这两个文件(`app.handshake_timeout()` 替掉了写死的 60s),补丁面没有变大。`Cargo.toml` 里 `[patch.crates-io]` 上面那段说明已改成同时记这件事。
- **改的四处**:`services/listening.rs` 的 `Downstream handshake error from {addr}` / `Downstream handshake error` / `Downstream handshake timeout`(带 addr 与不带 addr 是两个分支,少改一个就会有一半漏网),`apps/mod.rs` 的 `H2 handshake error`(`error` 因此从它的 `use log::{…}` 里去掉,不然 `unused_imports` 会炸 `-D warnings`)。
- **顺带把 6.73 那条「撤流降级」并到同一个口径下写进 `docs/05`**:代理最终错误按 `ErrorSource` 分流(6.73)与监听阶段的握手失败(这一条)是同一判断的两半,文档里合成一段;`RUST_LOG='info,pingora_proxy=off'` 那条示例的注释改成「连撤流那一路 WARN 也不打」—— 现在这两路默认都在 `warn`,不必再动 `RUST_LOG`。
- **`rust-doc.com` 不是待办**:它的证书在 Cloudflare,源站不托管。`WARN  orbweb] listen web-tls: no certificate for rust-doc.com` 说的是「直连源站 443 打这个裸域会握手失败」,经 Cloudflare 进来的不受影响,每次启动一条,留着。
- **没做的**:周期性重发的配置告警仍未收敛(`real_ip_from` 过宽两条 + `audit logging is fail-open`,每次 apply 各一条,48 小时里 86/86/83 条,与 reload 次数成正比)—— 还是等用户定。

### 6.76 日志格式统一:`slow` 的复读行不再用 `[WARN  slow]` 开头(已实现)

**结论:去掉 `logger.rs` 里 `slow` 那个前缀特例,所有 target 都是同一种行首 `[ISO 时间 等级 target]`;「一行只答一次什么时候」改由**复读侧**保证 —— 被复读的访问行自己打头的那个 `[本地时间]` 在复读时去掉(`logging::line_repeat`)。验证:`fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 干净、Rust **346/346**(新增 1 条:复读行必须不带开头时钟、且与整行只差那段时钟)、`tmp/logs_check.sh` **84/84**。**

- **实现方式**:`format_text` 拆成 `text_line(f, clock)` —— 一个 bool 分支,不是把 40 行字段代码抄一遍,热路径也不多一次分配(原来的注释就在强调这点:`DelayedFormat` 直接 `write!` 进 `String`)。`proxy.rs` 的复读从 `line.clone()` 改成 `logging::line_repeat(settings.format, &fields)`,只有慢到值得再看一眼的请求才多格式化一次。JSON 格式没有可剥的开头时钟(`time` 只是众多键里的一个),复读时原样带过去。
- **影响面查过**:`admin.rs` 的 `line_level` 两种形状都要能排级 —— 新形状是主用例,旧形状(没有 ISO 时钟的那种)还留在盘上的旧文件里,各留一条单测钉住;`tmp/ws_check.sh` 里 `grep 'WARN  slow'` 不受影响(子串还在);`docs/04-features.md` 那段「不带前缀时间戳」重写成新口径;`tmp/logs_check.sh` 里 5 处 `'[WARN  slow]'` 探针改成 `'WARN  slow]'`,并加了两条断言:复读行的载荷从客户端地址开始(`WARN  slow] 127`)、且不再出现第二个 `[20…` 时钟。
- **为什么不是反过来**(保留 `[WARN  slow]`、去掉访问行自己的时间):那个 `[本地时间]` 是访问日志**文件**的格式,nginx `combined` 的变体,盘上的行、`logrotate` 之后的历史、别人写的解析器都认它;为错误日志的形状去改文件格式是把影响面放大了一倍。

### 6.77 6.75 与 6.76 一起上线:两处改动都在真流量上取到证据(已部署)

**结论:一轮 drop-in、两轮交接(`3330027` → 手工 `3336104` → systemd `3336292`),探针 5 路各 100 次采样**全中**(连管理页那一路这次也没掉),新镜像 `20f53d9f86f8443d` 跑在 `MainPID` = pid 文件 = 3336292 上,80/443/18080 同一个 pid。**

- **换法照 6.74**:`check` 先过(9 站点 / 4 上游 / 2 监听口 valid)→ 旧镜像备份成 `orbweb.prev-20261229-0520`(旧的是 `33472e1018bc431a`)→ `install` 成 `.new` 再 `mv -f` → drop-in 加 `--upgrade` + `daemon-reload` → 手工接棒(旧 unit 40 个 0.5s 内转 inactive)→ `systemctl start` 二次接管(手工进程 41 个 0.5s 后排空)→ 删 drop-in + `daemon-reload`。
- **踩了一下 drop-in 的坑**:`systemctl show -p ExecStart --value` 回的是**属性串**(`/usr/local/bin/orbweb run -c … ; ignore_errors=no ; start_time=[n/a] ; …`),拿它 sed 出「命令行」再拼 `--upgrade`,会把 systemd 自己的元数据当参数写进单元。正确来源是 `systemctl cat` 里那行 `ExecStart=`;写完必须 `systemctl cat` 回读一遍。
- **降级的线上证据**:`WARN  pingora_core::services::listening] Downstream handshake error from 198.51.100.12:43938`(还有 `:43950`、真实扫描器 `146.70.134.140:31378`)—— 同一时间窗里 `ERROR … handshake` **0 条**;手工接棒那 20 多秒里打出的也已经是 WARN(它跑的就是新镜像)。ALPN 选好 h2 又不写 preface 那两发探针在这台机器上没留行(pingora 那条路径先走 `try_peek`,读不到就当连接没了),这一类由 `tmp/logs_check.sh` 的确定性探针钉住。
- **行首统一的线上证据**:新 `[2026-12-29T05:18:50+08:00 WARN  slow] 192.0.2.14:16850 - - "GET /logs/stream?kind=access&tail=1 HTTP/2.0" 200 1250 …` —— 前缀带 ISO 时钟、载荷从客户端地址开始、一行只剩一个时钟;对照它前面那条旧形状 `[WARN  slow] [2026-12-29 05:17:21 +0800] 192.0.2.14:16649 …`(旧进程临退出前打的)。
- **顺带查清两件事**:① `book.rust-doc.com` 一直没问题 —— CF 侧 `cf-cache-status: DYNAMIC` 的 200(不是边缘缓存)、五个路径全 200、证书到 2027-03-28,用户 05:14:37 的强制申请成功(`auto_tls: ordering book.rust-doc.com for site \`book\` (forced)` → `issued … stored in /var/lib/orbweb/acme/certs/…`);② `doc.rust-doc.com` 这台机器上**不存在**(certbot 与 orbweb 两个证书仓库、配置、含轮转的日志里都没有这个名),CF 有记录并回源,未知 SNI 被拒握手 → CF 报 525,不需要就删记录或改成跳转。
- **没做的**:周期性重发的配置告警仍未收敛(每次启动/reload 还会各打一条 `no certificate for rust-doc.com` 与两条 `real_ip_from`、一条 `audit fail-open`)。

### 6.78 流式 200 与 101 一样,不进 `access_log.slow` 的再打一份(已实现)

**结论:`text/event-stream` 从慢请求的 WARN 复读里除外 —— 它的 `rt` 是这条流的寿命,不是哪一步慢,与 `101` 是同一个失真。数字:部署机 48 小时里 50 条 `slow` 有 **44 条是管理页自己的日志流**,剩下 6 条才是真慢的传输。验证:`fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 干净、Rust **347/347**(新增 1 条 content-type 判定)、`tmp/logs_check.sh` **87/87**(新增 3 条)。**

- **判定与来源**:`proxy.rs::is_event_stream` 取媒体类型 `;` 之前那段、大小写不敏感地比 `text/event-stream`。信号取的是**已经写给客户端的那个响应头** —— `session.as_downstream().response_written()`,与同一函数里 `status` 同一个来源;第一版写的 `session.response_header()` 在 pingora 0.9 上不存在,编译直接挡下(`as_downstream()` 才是这里的入口)。
- **除外的标准是「这个 content type 自己声明了说不完」**,所以只有 SSE:没有 `Content-Length` 的 chunked 响应**不除外**,一个 20 MB 的 chunked 下载花 25 秒就是慢请求,那里的 `rt` 说的是真话。gRPC 双向流将来真要接再议。
- **端到端怎么钉住的**:夹具里那个慢上游(先睡 0.2 s 再答)多挂一条 `/sse` 路由,返回 `text/event-stream; charset=utf-8`;断言三件事 —— 这笔请求**在访问日志文件里**(说明它真的发生过、也真的慢)、**不在 WARN 复读里**、而同样慢的 `/slow`(普通 content type)**照旧在**。少了第一条,后两条会因为请求根本没跑而成真。
- **文档**:`docs/04-features.md` 的 `access_log.slow` 行与「`101` 为什么除外」那段改成新口径(原文写的是「还漏流式 200,要先有『这次是流式』的信号」—— 现在有了)。

### 6.79 `real_ip_from` 不再写任何提醒:信任面是运维的决定(已实现)

**结论:`real_ip_from` 的两条警告(「broad network」与「trusts `all`」)一起删掉 —— `check` 只判能不能解析,不判谁值得信。运维的要求原话:「加了白名单后不要再写日志,允许任何代理 ip 也不要提醒,都是用户自己设置的由运维自己决定」。验证:`fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 干净、Rust **347/347**、`tmp/logs_check.sh` **87/87**、`tmp/m2_check.sh` **327/327**(其中两条断言从「期望出现这句警告」翻成「期望对 `real_ip_from` 一字不提」)。**

- **删的是判据,不是消音**:原先 IPv4 前缀小于 /24、IPv6 小于 /64 就算「宽」,而部署机上这张表是 Cloudflare 公布的 15 张 v4 + 7 张 v6(/13、/20 是它的常态),每次 apply/reload 各报两条 —— 48 小时 86 条。宽窄本来就不是机器能判的:服务商的 /13 和随手写的 /8 是同一个数字,差别只在谁拥有那段。`all` 同理,它是「我选择信这个头」的另一种写法。
- **后果没丢,只是不再复述**:按 IP 的 `access:` 与 `key: client_ip` 限速「只和这个头一样诚实」写在 `docs/03-config-reference.md` 的字段行与 `docs/04-features.md` 的「客户端地址」里,那里是配置时读的地方;`docs/03` 的警告对照表里两行已删。
- **代码面**:`config.rs::trusts_all_warning` 整个函数删掉(它是唯一用 `ipnet::` 的地方,但 `ipnet` 依赖被 `access.rs` 用着,不动),两个调用点(监听口、`server.admin`)换成一段说明为什么这里不评判的注释;`or_unknown` 还有别的调用点,留着。
- **`tmp/m3_check.sh` 的既有失败(与本次无关)**:`deleting a site applies` 拿到 429 `too many credential attempts`(`retry_after: 55`)—— 管理口的凭据预算(`src/session.rs::attempt`,只对 Bearer 计数、成功会归还、失败累计到窗口翻)被前面几节故意的 401 打满,而 972 行那节没等窗口翻就继续发认证请求。这是脚本自己的节奏问题,与日志/警告无关,单独记在这儿,没顺手改。

### 6.80 6.78 与 6.79 一起上线:两处都在真流量上取到证据(已部署)

**换法照 6.74:`check` 先过(9 站点 / 4 上游 / 2 监听口 valid)→ 旧镜像备份成 `orbweb.prev-20261229-0637`(旧的是 `20f53d9f86f8443d`)→ `install` 成 `.new` 再 `mv -f` → drop-in 加 `--upgrade` + `daemon-reload` → 手工接棒 → `systemctl start` 二次接管 → 删 drop-in + `daemon-reload`。新 `MainPID` = pid 文件 = **3339378**,`/proc/3339378/exe` = `2a56b80bae72`,80/443/18080 同一个 pid。argv 里还留着 `--upgrade`(drop-in 已删,下次正常重启就干净)。**

- **`real_ip_from` 的提醒确实没了**:上线后 `systemctl reload` 一次,`real_ip_from` 相关 **0 条**;同一台机器 48 小时里旧二进制报了 **398 条**。这次 reload 剩下的配置警告只有 `audit fail-open`(而且一次 reload 打了 3 条 —— 每进程一次的收敛还没做)。
- **流式不再算慢请求**:新进程(05:49:11 起)之后,`/logs/stream` 的 `slow` 复读 **0 条**;自己打的一笔 SSE 在访问日志里是 `rt=1.421 ut=0.000`(远超 500 ms 阈值)而 WARN 侧没有它。窗口里唯一那条 stream 的 `slow`(05:49:05,`rt=212.741`)是**旧进程**写的,比新进程起来早 6 秒。
- **上线后 ERROR 只有 1 条** = `No incoming socket transfer`(两轮接棒时带 `--upgrade` 启动、没有可继承套接字的正常产物)。探针 5 个端点各 60/60。
- **造不出本机的慢请求**:回环上 `curl --limit-rate` 只拖应用层读,内核缓冲把 486 KB 整个吞掉,源站的 `rt` 还是毫秒级(试过 30k 走 CF、1 B/s 直连,都不触发)。所以「非流式的慢请求照旧报」这条只能靠夹具里那个真慢上游(`tmp/logs_check.sh` 的 `/slow`)来钉,不能靠本机 curl 限速。

### 6.81 日志噪音收口:配置警告每进程一次、客户端侧 `Fail to proxy` 降级、握手失败按源限流(已实现)

**结论:按 48 小时的清点结果清掉三类。① 配置警告每进程只说一次(`config.rs::first_saying`)—— `audit fail-open` 210 次/48h、`no certificate` 11 次/48h 都只留第一条;② 请求头就没读完的 `Fail to proxy:`(67 条/48h,`ReadTimedout` 53 + `ConnectionClosed` 9 + 写响应失败 5)在 `vendor/pingora-proxy` 的调用点降成 `warn!`;③ 握手失败按来源限流(`vendor/pingora-core::services::listening::handshake_log_note`),每源每分钟第一条,其余计数附在下一条上。验证:`fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 干净、Rust **348/348**、vendor 单测 **1/1**、`tmp/logs_check.sh` **90/90**。**

- **① 的取舍写进了代码注释**:去重是**每进程**的,不是永久静音 —— 修好又坏的那条不会重报,所以第一条就是要处理的那条;`check` 每次都是新进程,照旧全说。夹具断了两头:`POST /reload` 之后条数不变,重启后的新进程里它又出现一次。
- **② 为什么要动 vendor**:`suppress_error_log` 钩子拿的是「会话 + 错误」,而这一路发生在**读请求头**阶段,那时还没有可判断的会话,钩子根本收不到。但那个 `else` 分支按构造只可能是客户端侧(头超时、连接断、流被撤),所以降级写在调用点是诚实的,不需要猜。为此把 `pingora-proxy` 也搬进 `vendor/`(`[patch.crates-io]` 第二条),裁剪成和 `vendor/pingora-core` 一样的形状(`Cargo.toml`、`LICENSE`、`src`)。
- **③ 的动机不是磁盘**:管理页 `GET /logs` 的 ring 只有 **500 条**,一次扫描(实测峰值 453 条/分、六分钟 2400+ 条)能把真日志全挤出去。窗口 60 秒,`None` 表示这条不写,`Some(后缀)` 表示写并把吞掉的条数带在行尾 `(+N more in the last 60s, not written)`;没有地址可记的两类(h2 preface 之前断开、握手超时)共用一个聚合窗口。表超过 4096 项就按窗口过期清扫,防伪造源把表撑爆。
- **窗口逻辑要能测**:把时钟做成参数(`handshake_log_note_at(addr, now)`),vendor 里那条单测一次跑完「第一条写、同窗口其余吞掉、另一个源不受影响、下一个窗口报出条数、没吞过就直说」。**踩的坑**:第一版用 `entry().or_insert(opened = now)` 判过期,新地址也算「窗口内」,结果第一条被自己吞了 —— 端到端里三类握手行全变 0 才暴露;改成 `Entry::Vacant` 直接放行才对。
- **端到端怎么改的**:握手探针挪到实例起来之后**第一件事**(限流按分钟,窗口必须先没被用过),三次裸关同一个地址断言 1 条、两次 preface 前断开断言 1 条。中途试过用第二个回环地址(127.0.0.2)当「新源」,macOS 上 `bind` 直接失败(lo0 只有 127.0.0.1),换成了顺序方案。
- **`tmp/m3_check.sh` 那条 429 仍在**(6.79 记过):凭据预算被前面故意的 401 打满,与本次无关。

### 6.82 6.81 上线:三类噪音在真流量上各自的证据(已部署)

**换法照 6.74:`check` 先过(9 站点 / 4 上游 / 2 监听口 valid,而且整份配置只报 **1 条**警告)→ 旧镜像备份成 `orbweb.prev-20261229-0700`(旧的是 `2a56b80bae72`)→ `install`/`mv` → drop-in 加 `--upgrade` → 手工接棒 → `systemctl start` → 删 drop-in。新 `MainPID` = pid 文件 = **3342997**,`/proc/3342997/exe` = `b54684b1019b`,80/443/18080 同一个 pid,`pgrep -xc orbweb` = 1。xg 编译 5m05s(多了 vendored `pingora-proxy` 一个 crate)。**

- **① 配置警告**:上线后 `systemctl reload` **两次**,`audit logging is fail-open` 一条没加 —— 该进程里只有启动时的 **2 条**(06:16:13.156 与 .269)。查过原因:pingora 会 fork 工作进程,**去重的粒度是进程**,主进程与工作进程各说一次;这条已写进 `docs/05`。对照:旧二进制每次 reload 都重报,48 小时 210 条。
- **③ 握手限流**:四次裸关 443(同一来源)只留下 **1 条**(06:16:47);等窗口翻过再做一次,那条带着 **`(+3 more in the last 60s, not written)`**(06:18:23)—— 计数路径在生产上跑通了。
- **② 客户端侧 `Fail to proxy`**:部署前 48 小时 `downstream session type` 那一路 **60+ 条全是 ERROR**;上线后连上 80/443 不发请求头、挂满 `downstream_header_timeout`(默认 **30 秒**)再断,拿到的就是
  `[WARN pingora_proxy] Fail to proxy: Downstream ReadTimedout context: reading request header timed out, downstream session type: …` —— 同一路以前是 ERROR。注意「连上就断」造不出这一条:干净 EOF 走的是 `Ok(false)` 正常关闭,不进错误分支;必须让头读**超时**才进。
- 探针 5 个端点各 60/60。

### 6.83 `unexpected eof while reading` 查清:九成来自 CDN 的回源网段,本地按握手阶段复现(已实现)

**结论:这一句不是证书问题,也不是 6.75 猜的「分布式扫描」:来源九成是 CDN 的回源网段(实测),形状是 CDN 把 TCP 建好、握手做一半就丢。为什么丢是推断 —— 部署机上没有抓包工具,今天的日志也读不出对端发没发过 ClientHello,最合理的一条是回源连接池的预热/回收(后面没有请求要用这条连接),要坐实见 TODO 第 6 节。① 定性:部署机 24 小时 5 503 条握手失败里 **5 173 条**是这一句,按 Cloudflare 公布的 15 个 IPv4 段(`https://www.cloudflare.com/ips-v4`)对源地址,**4 797 条(93%)在 CDN 段**;其余每一类几乎都不是 CDN。② 突发:12-29 13:55:44–13:55:49 **六秒 841 个不同源地址各来一次**(808 个 CDN 段),那分钟访问日志 **0 行**,journald 那六秒除了握手行什么都没有,监听队列 4096 而 `TcpExtListenOverflows` = **0**。③ 语义:本地复现证明这句话**不区分握手走到哪一步**。验证:`cargo fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 干净、Rust **350/350**(新增 2 项)、`tmp/logs_check.sh` **91/91**(新增 1 项)。**

- **复现照着生产那条路径搭**(`src/tls.rs` 测试模块的 `four_peers_at_four_stages_one_line` / `what_an_early_close_is_not`):acceptor 用 `SslAcceptor::mozilla_intermediate_v5` 且**一张证都不装**,回调就是真的 `SniSelector`,握手调 pingora 的 `protocols::tls::server::handshake_with_callback` —— 与 `main.rs` 交给监听口的两样东西一字不差,所以错误文本就是日志里那句(只有尾部的 `ssl/record/rec_layer_s3.c:<行号>` 随 openssl 构建变:本机 702,部署机 697)。
- **ClientHello 不是手搓的**:先开一个「只收不回」的 sink 监听口,把本机 openssl 发出的 ClientHello 录下来(按记录头取满一整条记录),再回放到被测口 —— 免得被指「测的是一个编造的报文」。四个阶段:一个字节都不发就 FIN、发半个 ClientHello 再 FIN、发完整的再 FIN、发完整的**并把服务端那一趟读回来**再 FIN(最后这个断言 `peer_read > 0`,证明证书已选好、已写出,我们这头什么都没缺)。
- **四条文本一字不差**,这是断言出来的事实,不是推断。区分它们的只有证书回调有没有跑:`TlsAccept::certificate_callback` 只在 ClientHello 解析完之后才跑,也是握手第一处看得见名字的地方 —— 前两种没跑,后两种跑并且看见 `eof.test`。所以线上那句日志读不出「对端发没发过 ClientHello」,这一条记进 TODO 第 6 节(落点 `handshake_with_callback` 里 `start_accept` 与 `resume_accept` 两处失败分开措辞)。
- **相邻三句的边界也钉住了**,它们说明这一句的准确含义:对端 RST(`SO_LINGER` 0)是 `TLS accept() failed: Connection reset by peer (os error 54)`,**不带 openssl 错误码**;对端先发 `close_notify` 是 `error:0A0000F4 … ssl3_read_bytes:unexpected message`;对端讲明文是 `error:0A00009C … tls_validate_record_header:http request`(部署机上这一类每天 25 条)。所以 `0A000126` 只说两件事:**对端自己干净地关了连接(FIN,不是 RST),且关在握手完成之前**。对照组是完整握手 → `ok`:空 acceptor + 回调装证这套本身没问题。
- **CDN 之外的那几类各归各的**(24 小时,括号内是落在 CDN 段的条数):`no suitable signature algorithm` 75(31,那是 SNI 名没有证,6.50 的老账)、`no shared cipher` 43(0)、`unsupported protocol` 30(0)、`wrong version number` 26(0)、`http request` 25(0)、`bad key share` 9(0)、`version too low` 9(0)、`https proxy request` 8(0)、`tls alert bad certificate` 8(0)、`bad extension` 8(0)。扫描器在这些类里,不在 `0A000126` 里 —— 6.75 把 12-28 17:3x 那次说成「分布式扫描」,对这一句是错的:那 12 分钟 818 个不同源地址里 **787 个**在 CDN 段,和这次同一批。
- **不是我们接不过来**:突发那六秒 `TcpExtListenOverflows` = 0(`TcpExtListenDrops` 120 是开机累计),监听口 backlog 与 `net.core.somaxconn` 都是 4096;那分钟没有任何请求,也没有 reload/fork;而且慢客户端会走 `Downstream handshake timeout`(那六秒只有 1 条),不会报成 EOF。
- **七天分布**(每天条数,限流之后):12 / 239 / 229 / 292 / 4 434 / 899 —— 平时每天两三百条散在几十分钟里,突发日整段抬起来。突发时刻:12-26 13:21(104)、12-28 14:11(88)、12-28 17:32–17:44(约 3 900)、12-29 13:55(841)。
- **端到端补了一条**:`tmp/logs_check.sh` 原来只钉 `Downstream handshake error` 这个前缀,现在钉住行里的 `error:0A000126:SSL routines::unexpected eof while reading`,把「裸关探针 = 线上刷屏那一句」钉死。
- **口径落进 `docs/05`**:新增「`unexpected eof while reading` 是 CDN 在讲话」一节(怎么对源地址、这句话不区分什么、看到它先问源地址而不是查证书),排障表那一行的成因从「公网扫描器与半开连接」改成「公网扫描器、CDN 回源连接与半开连接」,并指到新节。

### 6.84 客户端撤流降到 debug、握手失败分相位,顺带查出日志页在全局 debug 下自己播自己(已部署)

**结论:两条口径一起落地 —— 客户端撤流那一路从 `warn` 降到 `debug`(默认不打),监听阶段的握手失败按「证书回调前/后」分开措辞。换进程之后在部署机上验:默认级别下公网 h2 撤流留不下任何一条 `Fail to proxy`,两个相位在真流量上各落到一侧。验的过程中撞出一个真问题:全局 `debug` 之下管理页的日志流会播它自己的日志,两秒 10.4 MB、journald 抑制 167 631 行,收口在 ring 的入口。**

- **降到 `debug` 的依据不是「少打点」**:同一件事在访问行的 `err=` 那一格里本来就有,状态码也在;`stream no longer needed` 是 h2 的 CANCEL 读回来(`h2-0.4.14/src/frame/reason.rs:73`),是「请求已经完了,对端松手」的事实,不是失败。捞回来的办法写在 `docs/05`:`RUST_LOG='info,orbweb::proxy=debug'` 或 `PUT /log/level`。
- **分相位的依据是一个等价式**:空 acceptor 下 `start_accept()` 返回 `Ok(false)` 恰好等价于「ClientHello 已解析」(证书回调只在解析之后跑),所以 `start_accept` 与 `resume_accept` 两处失败的措辞就是「证书发没发出去」。只改带回调那条路(orbweb 走的那条),无回调的 `handshake()` 不动。换进程后真流量两条各落一侧:`before … tls_parse_ctos_psk:bad extension`(hello 内容被拒)、`after … tls_choose_sigalg:no suitable signature algorithm`(回调跑过、那个 SNI 名没证)。
- **`send frame=Data { stream_id: StreamId(35) }` 刷屏的机制**(用户报的,查法:把洪峰那 15 秒的 journald 按 target 分组,再按原始顺序取 18 行看套娃):
  - **不是同一块 body 打两遍**:transport 层 `Response body: N bytes` 5 554 行,代理层 `proxy_h1` 两种措辞合计 5 538 行(`upstream event:` 1 401 + `upstream event now:` 4 137)—— 这两个是同一个 channel 的两个 `rx.recv()` 站点(`proxy_h1.rs:645` 的 select 与 `:389` 的批量抽干),每块只走其中一个,数目与 transport 的读次数对得上。
  - **是一块在三层各记一行**:transport 记字节数、代理层把整块内容再打一遍、h2 每写一帧记一行(`h2::codec::framed_write`)。`StreamId(35)` 占 4 373 条里的 3 736 条,就是那条永不结束的日志流。
  - **放大来自 ring**:ring 收所有级别的行,`/logs/stream` 播 ring,而播出去的每一块又产生上面那几行,新行里套着上一行的文本(样例里事件 502737→502738→502739→502740 逐层套)。两秒 10.4 MB,`Suppressed 167631 messages from orbweb.service`。同一句 `?kind=both&tail=1` 在只提 `orbweb::proxy` 一个 target 时只送出 804 字节 —— 差别就是哪些行进了 ring。
  - **不是本轮加的日志**:那次提交新增的 `log::` 调用只有一个(`suppress_error_log` 里的 `log::debug!`,每个失败请求一次),洪峰里的 target 全是 pingora 与 h2 自己的。
- **收口在 ring 的入口**(`src/logger.rs::ring_worthy`):`debug`/`trace` 只有 `orbweb*`、`access`、`slow` 进 ring,第三方 target 的 debug 只写 stderr/journal —— 分块追踪本来就该跟字节一起看(`journalctl`),ring 是运维要读的那几屏。这样日志页不再自喂,ring 的 500 条容量也不会被每块一行的噪音清空。
- **复验**:本地 `fmt --check` 与 `clippy --all-targets --all-features -D warnings` 干净,单测 350 → 351(新增 ring 入口那条,正反两向都钉),`tmp/logs_check.sh` 95 → 97(新增:ring 里没有 `h2::codec::framed_write`、没有 `upstream event`)。部署机换进程两轮交接(手工 3370648 → systemd 3370811),探针 `SAMPLES=300`:p80host 299/300(1 个 `000`)、p80ip 300/300、p443 300/300、pui 300/300、p18080 300/300;新二进制 `aacec6eb…`,旧那份备份成 `orbweb.prev-20261229-0830`(`b54684b1…`)。
- **ring 那两笔也上线了(同日)**:`a3effde4…` 编译 4m57s,旧镜像备份 `orbweb.prev-20261229-1746`,两轮交接后 `MainPID` = 3379465、80/443/18080 同一个进程,探针 `SAMPLES=300` 五个入口全 **300/300**。真流量上验 ring 收口:同一句 `?kind=both&tail=1` 开两秒 **10 443 121 B → 4 237 B**,窗口 journald 516 行、`Suppressed` **0**(之前 ≥10 001 行、抑制 167 631 行),ring 里 `framed_write`/`upstream event` 0 条,而 `orbweb::proxy` 的 debug 照旧在。
- **相位计数还太小,不敢下结论**:17:15:50–18:21 这 63 分钟里 `before` **3** 条(全是 `0A00006E tls_parse_ctos_psk`,CDN 段 0/3)、`after` **3** 条(2× `0A000076 tls_choose_sigalg`、1× `0A000126` 来自 CDN 段地址 `104.22.24.138`)。同期 `Downstream handshake` 总共只有 3 行,而昨天 24 小时是 5 465 行 —— 正好是低谷。方向与 6.83 一致(刷屏那句 eof 落在 after,before 一侧一条 CDN 都没有),但 n=3。采集器每小时把累计数写进部署机的 `/tmp/phase-stats.log`(按 tmp 的口径不入库)。
- **顺带查清「管理页要登录好几次」的一半**:一次两步交接要重登**两次**,因为会话在进程内存里、而管理口不参与 fd 交接(实测空窗 3–6 秒,期间登录请求本身失败)。复现是一个每 0.3 秒读 `/status`、遇 401 自动重登的 curl:18:14:32 登录 → 18:14:45 SIGQUIT → 18:14:51 401 → 重登(登进正在退休的那一代)→ 18:15:12 二次接管 → 18:15:18 又 401 → 再登 → 之后 173 次全 200。口径写进 `docs/05` 新增的「换进程之后为什么要重新登录」与排障表。另外 401 的正文 `missing or wrong bearer token` 对 cookie 调用方是误导,已在 6.86 改掉。

### 6.85 「要登录好几次」的另一半根因:会话票换进程就失效,openssl 直接掐断重连(已查明,修在 6.86)

**结论:不是认证不稳,也不是 axum 起得晚 —— 是 TLS 1.3 会话票用每个进程自己随机的票密钥加密,换进程之后老票全部解不开,而这个 openssl 不退回全握手,直接判「PSK 扩展不合法」把连接掐了。浏览器要重试到不带票的那一次才连上,于是「第三次才登录上」;请求根本没生成,所以访问日志里干干净净。**

- **先排除 axum 侧**:`AdminService` 是 pingora 的 `BackgroundService`,`start()` 里 `bind_waiting` → `axum::serve`,只在进程启动时跑一次(`src/admin.rs:334-361`),没有惰性/按需启动。时间戳:18:15:12 进程起 → 18:15:13 `Bootstrap done` → 18:15:14 `still held` → 18:15:18 `admin api on http://127.0.0.1:18080`,这 6 秒里旧进程还在答,管理口几乎不断;唯一的「睡」是升级 bootstrap 里 pingora 的 `No incoming socket transfer, sleep 1s and try again`(1 秒一轮,只在换进程时)。`ss -ltnp` 也确认 18080 只有一个监听者,没有 SO_REUSEPORT 把请求分到两个进程。
- **服务端从没拒过**:今天 `POST /login` 17 条全 200,没有一条 401/403/5xx;当事人 18:40–18:44 的 37 条请求全 200。
- **失败在握手层**:访问日志里 18:13→18:42 有 29 分钟空档,而 18:42:20 那次成功登录之前 8 秒与 2 秒各有一条握手失败 —— 18:42:12 `192.0.2.14:13377`、18:42:18 `198.51.100.12:33780`,相位都是 **before the certificate callback**,错误码都是 `error:0A00006E:SSL routines:tls_parse_ctos_psk:bad extension:ssl/statem/extensions_srvr.c:1610`。同样的形状还有 18:04:13/18:04:15 → 18:04:17、17:18:58 → 17:19:01。6.84 的分相位措辞在这里第一次派上用场:一眼就知道请求没到应用层。
- **复现(部署机真 443,`openssl s_client -sess_out/-sess_in`)**:交接前拿本进程的票续 → `Reused, TLSv1.3`;做一次 fd 交接,同一张票再续 → 客户端收到 `alert 51 decrypt error`,服务端写下与生产一字不差的 `tls_parse_ctos_psk:bad extension`。拿另一张 SSL 上下文(自签 `s_server`)发的票去续,结果相同 —— 变量只有票密钥。
- **口径**:票密钥是 openssl 建 `SSL_CTX` 时随机生成的,全仓库没人调 `SSL_CTX_set_tlsext_ticket_key_*`,pingora 的 `TlsSettings` 也没暴露(`vendor/pingora-core/src/listeners/tls/boringssl_openssl/mod.rs:42` 只 deref 到 `SslAcceptorBuilder`)。所以每次换进程 = 所有客户端的票作废,**影响所有站点的所有访客**,只是管理页要输密码最容易被注意到;浏览器一般 2–6 秒自愈(重试到不带票的那一次)。
- **当时摆出的四条修法与代价**(A 被选中,落地见 6.86):A `src/main.rs:1004` 造完 `TlsSettings` 加一行 `set_num_tickets(0)`,零密钥零状态,代价是没有续用、每条新连接多 1 个 RTT;B 交接时把票密钥传给后继(要动 vendor 的交接通道,openssl 0.10.83 不暴露那个回调,得走 `openssl-sys` 的 unsafe),续用与不落盘密钥都保住;C 落盘一把票密钥(nginx `ssl_session_ticket_key` 的做法),引入要管理的长期密钥、削弱跨重启 PFS,与 `src/session.rs` 拒绝会话落盘的口径冲突;D 不改,只把「部署后首连要重试」写进 `docs/05`。
- **验证情况**:这一条只有排查与文档,没改代码,所以没跑检查。复现脚本在部署机 `/tmp/ticket_across_upgrade.sh`、`/tmp/psk_replay.sh`(按 tmp 的口径不入库)。

### 6.86 监听口关掉 TLS 1.3 会话票,401 的正文点名两种凭据(已实现,已部署)

**结论:6.85 查到的根因按「不发票」修掉 —— `tls_listener` 里 `set_num_tickets(0)`;顺带把 401 的正文改成同时点名 bearer 头与 session cookie。**

- **代码与测试**:`src/main.rs::tls_listener` 的开关带注释与错误处理;新增 `tls_listener_tests::a_tls_listener_issues_no_session_tickets`,从 `SSL_CTX` 上读回票数(`TlsSettings` 不 deref 到 `SslContextRef`,getter 拿不到,所以走 `openssl_sys::SSL_CTX_get_num_tickets`)。`src/tls.rs::no_tickets_leaves_nothing_stale_for_the_next_process_to_refuse` 在同一个 acceptor 形状下连两次并交出上一次的会话:发 2 张票时第二次 `Reused`(对照组,证明是这个数在起作用),发 0 张时无可复用。`src/admin.rs` 的 401 正文抽成常量 `UNAUTHORIZED`,`message()` 与响应体共用一份,新增 `a_refused_caller_hears_both_credentials_it_might_have_sent`。
- **本地检查**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 干净;`cargo test --locked --all-features` 351 → **354** 全过。
- **线上**(部署机新二进制 `dd665ee7…`,旧镜像备份 `orbweb.prev-20261229-1913` = `a3effde4…`;两次交接后 `MainPID` = pid 文件 = 3385725、单进程、80/443/18080 都在、drop-in 目录已空):
  - 老进程(还发)一次握手发 **2** 张票;拿它跨交接再续 → 客户端 `alert 51 decrypt error`、服务端 `tls_parse_ctos_psk:bad extension`,与 6.85 的复现一字不差。
  - 新进程握手是 `New`,而且 `openssl s_client -sess_out` **连会话文件都不生成** —— 没票可存,客户端手上不会再有旧票。
  - 部署到检查为止 `bad extension` 只有 **1** 条,就是上面那次故意重放;真实客户端 **0** 条。
  - 代价按预期落地:每次连接都是全握手,h2 不受影响(`https://…/healthz` 仍 `200 (h2)`,`http://127.0.0.1/` 404、`127.0.0.1:18080/healthz` 200 都照旧)。
  - 401 正文实报:`missing or wrong credentials: send "Authorization: Bearer <password>", or POST /login for a session cookie`;`POST /login` 错密码仍是自己那句 `that is not the admin password`;登录 → `/whoami`(`via:session`)→ `/status` 全 200。
- **还没治的**:会话在进程内存里,换进程仍要重登一次(6.84 记的那一半);管理口在旧进程放手前的 3–6 秒空窗也还在。手上还留着老票的客户端会各撞一次,用完就没有了(`docs/05` 已写明)。

### 6.87 客户端能随便刷的流量不再进系统日志 warn:按事件开窗的日志闸(已实现,已部署)

**结论:全局收口一遍日志过滤 —— 客户端造成的每事件降 `debug`,每类每分钟只放行一条 `warn`;开窗的键是「发生了什么」而不是「谁干的」。顺带把 `PUT /log/level` 的留痕从 error 降 info(用户口径:那是运维动作的记录,不是故障)。**

- **为什么按事件而不是按来源**:6.81 的按源限流挡不住分布式扫描 —— 部署机 24 小时里握手 warn 仍有 **958** 条(每个来源各一条),一次突发实测峰值 453 条/分;而 `GET /logs` 的环形缓冲只有 500 条,洪流挤掉的是真日志。按事件开窗后,一万个来源仍然是一分钟一条。
- **机制**:新增 `vendor/pingora-core/src/utils/log_window.rs`,`note(key) -> Option<后缀>`:每键 60 秒放行一条,被吞的条数挂在下一条行尾 `(+N more in the last 60s, not written)`;键数超 4096 剪掉过期窗口。原来的 `services::listening::handshake_log_note`(按源)删除,单测搬到新模块(3 条:窗口与计数、键互不共享、洪水剪枝)。
- **客户端造成的 → 每事件 debug + 窗口 warn**:TLS 握手失败按相位分键(`tls:before`/`tls:after`/`tls:timeout`)、`H2 handshake error`(`h2`)、请求头读一半(`header-read`,旧口径 60 发就是 60 条 warn 的那一句)、`Content-Length` 畸形三种(`cl:negative`/`cl:invalid`/`cl:encoding`)、TLS 收尾(`tls:shutdown`、`tls:dirty-stack`)、h2 畸形流拆连接(`h2:malformed-streams`)、错误应答写不回(`error-response`)、缓存路径下游撤流(`cache-downstream-gone`)、管理口凭据失败(`admin:throttled`/`admin:bearer-refused`/`admin:login-refused`)、规范化路径不可用(纯降 debug)。
- **服务端/上游造成的:级别不动,同样开窗**(故障成立时是每请求一条,而请求量由客户端定):上游重试(`upstream-retry`)、最终代理错误(`proxy-final:<状态码>`)、无上游可选(`proxy-noupstream:<状态码>`)、后端 marked down(`pool:down:<后端>`)、rewrite 链不收散(`rewrite:<站点>`)、缓存盘与 meta 读写(`cache:*`)、上游体写失败(`upstream-body-send`)。
- **`PUT /log/level` 的留痕**:从 `error` 降 `info`,并改在**阈值移动之前**写 —— 原来钉 error 的理由是「调到 off/error 之后这一行会被自己滤掉」,先写再改就把「谁把日志关掉的」留在了当时生效的阈值之下。另记一个坑进 docs/07:带 `target` 的覆盖不会被 `{"level":…}` 清掉(`src/logger.rs::set` 的无 target 分支只动全局);本轮线上取证时就踩到了 —— 用 `{"level":"info"}` 复位后 `pingora_proxy=debug` 还在生效,3 分钟刷了 205 条 DEBUG。
- **本地检查**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 干净;`cargo test --locked --all-features` **354** 全过;vendor 侧 `pingora-core` 的 lib 测试编译通过并跑过 `log_window` 3 条;`tmp/logs_check.sh` **100 → 105** 条全过(新增 5 条洪水断言:30 发半截请求头只涨 1 条 warn、提到 debug 才逐条写进 error log、日志页只留窗口那条、20 次错口令 `login refused` 与 `throttled` 各 ≤1 条)。握手相位那一轮的断言同时改了两处:不钉那句 io 错(对端 FIN/RST 先到哪头是运气,实测 `error:0A000126` 与 `Connection reset by peer` 都出现过),`(+N more…)` 改由下一窗口的 before 那一相带出。
- **线上**(新二进制 `b61bd493…`,旧镜像备份 `orbweb.prev-20261229-2030` = `dd665ee7…`;两步交接后 `pgrep -xc orbweb` = 1、`MainPID` = pid 文件 = 3397591、80/443/18080 三口都在、drop-in 已删):
  - `tmp/flood.sh` 同一张表复测(每类 60 发):请求头发一半断开 **+60 → +2**、带体 POST(上游 401 抢答)**+60 → 0**、裸连 1、TLS1.0 1、假 SNI 0 → 1(口径从按源换成按相位,同一来源不再互相顶掉)、其余 0;最吵的两类各自只有 2 条。
  - `PUT /log/level` 的留痕实报 `INFO orbweb::admin] log level for pingora_proxy set to info over the Admin API`。
  - 打开 `pingora_proxy=debug` 后刷 10 发半截请求头:journald **10** 条 DEBUG(逐条可见),日志页 **0** 条(`ring_worthy` 不收第三方 debug),日志页里同类 warn 只有窗口放行那几条。
  - 复位要连 target 一起按:`{"level":"info"}` + `{"level":"info","target":"pingora_proxy"}` 之后 6 秒 DEBUG **0** 条。
- **没做的**:`protocols/tls/rustls/server.rs` 里同一句 `TLS shutdown failed` 没开窗(当前只编 `openssl` feature,该路径不编译);`slow` 阈值仍会把 `/logs/stream` 这类长连接记成慢请求(用户批的下一项);管理口那几条需要凭据才会到的 `refused`(写配置被拒)没开窗 —— 它们要凭据,刷不出来。

### 6.88 交接轮:apex 从 `server_names` 去掉、`slow` 阈值那条查清是已修(配置与验证,不改代码)

**结论:两条待办收口。① apex `rust-doc.com` 从站点 `rust-doc` 的 `server_names` 里删掉,那条随启动/reload 走的警告归零;② 「`slow` 阈值把 `/logs/stream` 记成慢请求」查清是已经修掉的(`4e644c7`,12-29 05:32),本轮在真机坐实,并订正一处我先前写错的验收预期。**

- **apex 怎么改**:配置只在部署机 `/etc/orbweb/conf.d/` 下那份站点配置(仓库不持有这个站点)。备份到 `conf.d` 之外的备份目录(**不能留在 `conf.d/` 里** —— 那是 include 目录),删掉 `"rust-doc.com"`,改掉上面那段还写着「名字仍留在 443 站点上」的注释,`orbweb check`(9 站点 / 4 上游 / 2 监听口 valid)→ `orbweb reload`(应用为 `listener web-tls: configuration 2 applied, 7 site(s)`,不需要 `--upgrade`)。
- **实测**:reload 之后 `no certificate for rust-doc.com` **0 条**(改前 24 小时 **19** 条);`www.rust-doc.com` 仍是 `CN = www.rust-doc.com`、`200 9318B`;明文口 `Host: rust-doc.com` → **404**,与任意未知 Host 走同一条兜底路。
- **订正一处错判**:TODO 里原先写「去掉之后 `SNI=rust-doc.com` 会变成『无匹配站点』而不是 `alert 40`」—— 实测改前改后**都是** `alert 40 handshake failure`、`no peer certificate available`。没有可发的证书就发不出证书,去掉名字消掉的是「站点表声称一个它终结不了的名字」和那条启动警告,不是握手失败本身。要真让 apex 能用,只有 DNS 加 A 记录 + 双 SAN 证书这一条路。
- **`slow` 那条查清**:`/logs/stream` 是走代理的(站点 `orbweb-ui` 的 `location /` → 上游 `orbweb-admin`),所以慢行确实由 `src/proxy.rs:1420` 写出;而 `src/proxy.rs:1377-1400` 已经把 `101` 与 `text/event-stream` 排除在再打一份之外(`total_ms` 是这条流的寿命,不是哪一步慢;无长度的 chunked 下载仍然算慢),`tmp/logs_check.sh` 里钉着 `has "the slow event-stream was served and logged"` 与 `hasnt "but it is not re-logged at WARN"` 两条。journal 里那 55 条(含 `rt=1139.379` 的那条)全部来自 05:18–17:54 的旧进程。
- **真机坐实**(阈值 `access_log.slow: 500ms`,二进制 `b61bd493…`):打开 `/logs/stream` 3.5 秒再关 → 访问行 `200 … rt=3.457`,`slow` 行 **0 条**;本进程 20:31:21 起来之后 `slow` 累计 **0 条**。中间踩了一次空:第一次探测把 URL 写成 `https://127.0.0.1/…` 而 `--resolve` 指向另一个名字,Host/SNI 成了 `127.0.0.1` → 兜底站点 `404 rt=0.000`,「0 条慢行」是假的,补测才成立 —— 断言之前先证明请求真的到了上游。
- **顺带核实**:`conf.d/` 里那份 `.prev-<时分>` 命名的旧副本 一直躺着,而 `check` 一直是 9 站点 valid —— include 只吃 `*.yaml`,带后缀的备份不会被合并(所以刚才那份 `.bak-*` 是多余的谨慎,还是搬出去了)。
- **没跑的**:本轮不改 Rust 代码,`cargo fmt/clippy/test` 与 `tmp/*_check.sh` 都没重跑(上一条 6.87 全绿过)。docs/16 的重启语义方案等拍板。

### 6.89 C2 落地:grace 从固定睡改成条件等,系统侧收尾另开一个预算

按 [docs/16](docs/16-restart-semantics.md) §4 的 C2 实现,并把「慢上游补测」一起做进去当验收。四件改动:

- **在途计数**:`src/onexit.rs` 新增 `DrainSlot`(原子 I64 + release-once)与 `busy()`/`outstanding()`;`Ctx::drain` 在 `new_ctx()` 里占一格,请求状态 drop 时归还。**不复用 `metrics::ActiveGuard`**:那个是 /metrics 的 gauge,要显示「活着的东西」,一条跑了一小时的 WebSocket 理应计在里面;停机门要的是「会不会自己结束」,两者口径不同,所以另开一格并可提前释放。
- **长连接摘出计数**:`src/proxy.rs` 的 `response_filter` 在响应头写出那一刻判 `101` 与 `is_event_stream(content-type)` → `release()`。落点必须在响应头而不是 `logging`:SSE 的访问行要等流关闭才写,在 `logging` 里归还等于等整条流。判据复用慢请求那份(`src/proxy.rs:1377-1400`),同一个 header 同一个判断。
- **条件等**:vendored `pingora-core/src/server/mod.rs` 加 `set_drain_gate(Arc<dyn Fn() -> bool>)`,grace 的 `thread::sleep` 换成 100 ms 轮询(归零就走,上限仍是 `grace_period_seconds`);`src/main.rs` 在 `bootstrap()` 前装上门,闭包就是 `onexit::busy`。没装门的调用方保持原行为(纯睡)。
- **`server.shutdown_drain`(默认 `2s`)**:同时喂 `onexit::ExitService` 与 `ServerConf.graceful_shutdown_timeout_seconds`(pingora 原默认 5s,orbweb 从没设过 → TODO 的「交接审查三处 ③」一并解);管理口等待上限改成 `grace_period + shutdown_drain + 5s`;两个停机预算都进了 `src/reload.rs` 的结构指纹(改它们要交接,`reload` 改不动)。

**实测(`tmp/shutdown_check.sh`,新夹具,不入库)** —— 慢的时长由**上游**控制(python 每 0.5s 挤一块 chunked,`/slow?secs=N` 结尾 `DONE`、`/sse` 每 0.5s 一个事件不停),所以量的是服务端而不是 `curl --limit-rate` 的发送端。配置 `grace_period: 6s`、`shutdown_drain: 1s`:

| 场景 | 停机 | 客户端 |
| --- | --- | --- |
| 空闲(先跑过一个普通请求) | **0.06 s** | 访问行不丢 |
| 还剩约 3s 的慢上游请求,1s 时 SIGTERM | **3.10 s** | 收全:`curl` 退出码 0、8 块 + `DONE` |
| 挂着 SSE 不停 | **0.06 s** | 流被断 |
| `grace_period: 2s` + 6s 传输 | **2.11 s** | **被切**:6 块、无 `DONE`、`curl` 退出码 18 |

最后一行是上一轮缺的那条断言:**grace 是上限不是固定时长**(改前同夹具空闲也要睡满 6s;部署机改前的对照是 journald 的 15.001350 s)。日志里门是看得见的:`grace period 6s starts` → `Grace period ends early: the drain gate reports nothing outstanding` → `grace period ends`。

**设计依据的两条事实(查代码查出来的,省掉两件活)**:① 空闲 keepalive 不用 orbweb 主动关 —— `vendor/pingora-proxy/src/lib.rs:1642` 在停机广播时 `set_keepalive(None)`("stop downstream from reusing if this service is shutting down soon"),当前请求答完连接就关,接受循环 `listening.rs:208-227` 收到广播直接 `break`;② h1.1 下行长连接由 `server.downstream_idle_timeout`(60s,同时喂 `h2_idle_timeout`)、`server.keepalive_requests`(1000)、`server.keepalive_time`(3600s,只作用 h1,h2 忽略 `set_keepalive`)三根绳管,上行是 `server.upstream_keepalive_pool_size`。gauge 因此**按请求计不按连接计**:空闲连接一格不占,h2 一条连接上的多个流各占一格。

**踩的坑**:第一版夹具的上游不写 chunked 帧也不写 `Content-Length`,响应没有结束 → 请求一直「在途」到 orbweb 的 `read_timeout: 60s` 才结束(访问行 `rt=60.524 err="Upstream ReadTimedout … reading body"`),于是「空闲停机 0.06s」旁边挂着一条假的「日志里没有提前离开的痕迹」。补上 chunked 帧与 `0\r\n\r\n` 之后四例全绿;另外进程消失与最后几行日志落盘之间有一瞬,读日志的断言前加了 0.3s,否则夹具偶发误报。

**验证**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 干净;`cargo test --locked --all-features` **356 通过 0 失败**(基线 354 + 两条 `DrainSlot`:release-once 不把计数减成负、一条流归还不得别人的格);`tmp/shutdown_check.sh` 10 条全过;`tmp/logs_check.sh` **105/105**;`tmp/metrics_check.sh` **59/59**。

**没跑的**:部署机(本轮改动要一次交接才生效,`systemctl restart` 的新耗时在那一趟量);docs/16 §7 里 A 的三条验收;`systemctl kill --signal=SIGINT` 之后 `Restart=on-failure` 会不会很快拉起(仍未实测,文档里标了未实测)。

### 6.90 部署轮:C2 上部署机,最大等待调到 5s,`systemctl restart` 15.24s → 0.23s

- **装的东西**:源码树推到 `d192750` → 部署机 `cargo build --release --locked` 5m16s → 新二进制 `e58ab50dceb9f622`;旧二进制备份成 `orbweb.prev-20261229-2159`(那是 `b61bd493…`)。`check`(新二进制读新配置)→ 9 站点 / 4 上游 / 2 监听口 valid。
- **最大等待改成 5s**(用户口径「能不能缩到 5s」):全局配置第 12 行 `grace_period: 15s` → `5s`,并在它下面显式写出 `shutdown_drain: 2s`(让两个预算都看得见),配置备份 `orbweb-conf-backup/orbweb.yaml.prev-20261229-2159`。C2 之后这个值是**上限**而不是固定睡,所以 5s 的代价只落在「SIGTERM 时还剩 >5s 的在途请求」上 —— 静态资源、WS 房间、管理页 SSE 都不在其中(后两类不计入计数)。`TimeoutStopSec=45s` 不用动(5 + 2 ≪ 45)。
- **两步交接**(日志 `/var/log/orbweb/handover8.log`):总 **20.6 s**(第一跳等旧进程交完 fd 并退出,第二跳 `systemctl start` 0.3 s),对照上一轮同一台的 50 s。交完核对:进程数 1、`MainPID` = pid 文件、3 个监听口、`www.rust-doc.com` → `200 9318B`、`ws.rust-doc.com` :80 → 301。
- **门在真机上的形迹**(journald `short-precise`):`SIGTERM received` `22:01:43.576989` → `grace period 5s starts` / `Grace period ends early: the drain gate reports nothing outstanding` / `grace period ends` 三条同一毫秒 → `All runtimes exited, exiting now` `22:01:43.617069`,**SIGTERM→退出 40 ms**(改前同一台是 15.001350 s)。
- **`systemctl restart` 实测 0.23 s**(改前 15.24 s)。同时每 100 ms 探一次 443:成功 4 次、失败 7 次 `ConnectionRefused`,集中在 0.16–0.66 s —— 这 0.7 s 是**起进程**那一半(`ExecStartPre` 的 `check` + 启动 + 绑口),不是等待;docs/16 §7 那条「restart 全程 0 次连接失败」因此仍未达标,要等 A(交接式 restart)。
- **交接脚本改成了轮询**(`tmp/handover8.sh`,不入库):旧进程一退出就走下一步,不再照 26s/22s 的固定 sleep 猜 —— C2 之后这一步本身变短了,固定 sleep 只会把总时长撑回去。
- **ssh 的一个坑**:这轮多次看到连接刚建好就被对端关闭(`Connection closed by …`),但有一次报错的拷贝其实**已经落地**(远端 `md5sum` 与本机一致)。所以断连之后先核对状态再重跑,别贸然重发交接 —— 交接有 `<upgrade_sock>.lock` 挡并发,但 drop-in 与 `daemon-reload` 没有。
- **没跑的**:`systemctl kill --signal=SIGINT` 之后 `Restart=on-failure` 会不会很快拉起(仍未实测);docs/16 §7 里 A 的另两条(崩溃路径降级、交接后重登耗时)。

### 6.91 A 落地:监听 fd 交给 systemd,restart 全程端口不关,`ConnectionRefused` 7 次 → 0 次

- **形状换了**:docs/16 §4-A 原来写的是「`run` 自己判定有活着的老进程就走交接」—— 这条对 `systemctl restart` **不成立**,systemd 的 restart 是串行 stop→start,老进程没退干净新进程根本不会被启动,自动判定只对手工接棒进程有用,而那件事手工两步 drop-in 本来就能做。C2 之后剩下的成本是**端口空着那 0.7 s**,动等待动不了它。改成 **socket activation**:监听 socket 由 `orbweb.socket` 持有,orbweb 拿继承的 fd 直接 accept,端口全程不关。§4-A 已订正,新的 §8 记实现与数字。
- **代码**:`src/socket_activation.rs`(新)按 `LISTEN_FDS`/`LISTEN_FDNAMES` 收 fd,`getsockname` 读回本地地址后**按地址**与 `listen[].addr` 对号(不比 fd 名:一个 unit 里多条 `ListenStream=` 共享同一个名,而 `listen[].id` 是另一套),登记时用的键必须是**配置里的原样写法**(pingora 那张表按 `listen[].addr` 字符串查);没人认领的 fd 自己 `close()` 并点名(不关就一直占着端口,下次自己 bind 不上);配置里有而没递来的口自己去 bind 并 warn 该补哪条。vendored `pingora-core/src/server/{mod,bootstrap_services}.rs` 开两个口子(`Server::add_inherited_listen_fd` / `Bootstrap::add_listen_fd`)把 fd 塞进服务已经拿到的那张 `Arc<Mutex<Fds>>`;`src/main.rs::seed_inherited_listeners` 在 `bootstrap()` **之前**跑(pingora 到 `run()` 里才剪没人认领的地址),与 `--upgrade` 同时出现直接退出(一个从前任进程收 fd、一个是 supervisor 递 fd,真撞上一边 bind 就是 EADDRINUSE),非 Linux 收到继承 fd 也直接退出。
- **踩到的真坑:继承来的 fd 是阻塞的。** 第一版在 Linux 上「进程活着、日志说用了 supervisor 的 socket、也没重复 bind,但连接连得上永远不答话」。`ss -tnp` 看到连接 `ESTAB`、**`Recv-Q` 里堆着 51 字节请求**,`/proc/<pid>/task/*/wchan` 里那个 HTTP 线程卡在 `inet_csk_accept` —— pingora 的 `from_raw_fd` 走 `TcpSocket::from_std_stream` + 再 `listen()`(`vendor/pingora-core/src/listeners/l4.rs:227-239`),默认 fd 已带 `O_NONBLOCK`(它自己交接的 fd 来自 tokio 建的监听口,确实带),systemd 递来的不带。收 fd 时补上 `fcntl(F_SETFL, …|O_NONBLOCK)` 之后一次就通。这条也解释了为什么本机 macOS 那四轮失败里「连上不答话」不是夹具的错:同一个前提在 macOS 上连 `--upgrade` 都不满足,所以复用了 fd 的路径统一只在 Linux 支持,非 Linux 直接拒启动。
- **本地验证**:`cargo fmt --check` 干净;`cargo clippy --all-targets --all-features -- -D warnings` 干净;`cargo test --locked --all-features` **363 通过**(基线 356 + 7 条 socket_activation,含「真监听 socket 读回地址」与「阻塞 fd 被补上 O_NONBLOCK」两条会碰 libc 的)。
- **Linux 端到端**(`tmp/socket_activation_check.py`,不入库:父进程 bind+listen 后 `dup2` 到 fd 3、写 `LISTEN_FDS`,演的就是 systemd;macOS 上跑不通,原因见上)在 x86 测试机上用 release 二进制 **10 条全过**。换进程那条:stop 0.13 s、换完共 0.77 s、探测 42 次全成功、**被拒 0 次、被硬切 0 次、排队超时 0 次**;另三条:用继承 fd 起来且日志点名 fd、`--upgrade` + 继承 fd 退出码 1 并说清原因、递一个没人认领的口会被关掉并 warn。
- **部署**(二进制 `e58ab50dceb9f622` → `973b539a650ef16e`,旧的备份成 `orbweb.prev-20261229-2237`):新增 `/etc/systemd/system/orbweb.socket`(两条 `ListenStream=0.0.0.0:80` / `0.0.0.0:443`、`Backlog=1024`、`Service=orbweb.service`,`enable` 进 `sockets.target`)+ 服务侧 drop-in `socket-activation.conf`(`Requires=`/`After=`)。**切过去要一次性真空窗**:orbweb 还占着端口时 systemd 绑不上(EADDRINUSE),所以是 `stop orbweb` → `start orbweb.socket` → `start orbweb`。装完 `ss -ltnp` 上 80/443 各两个持有者(`orbweb` fd 3/4 + `systemd` fd 68/69),journal 里 `socket activation: listening on 2 socket(s) held by the supervisor: 0.0.0.0:80 (fd 3), 0.0.0.0:443 (fd 4)`,站点 200/200/301、`systemctl reload` 照旧、单进程、`MainPID` 与 pid 文件一致;`journalctl -u orbweb -p warning` 里 orbweb 自己一条没有,唯一的两条(22:43:30 `Main process exited, code=killed, status=9/KILL` / `Failed with result 'signal'`)是 systemd 记的下面那次**故意的 `kill -9`**。
- **验收复测**(每 20 ms 探测,两轮):`systemctl restart` 全程 0.21 s / 0.27 s;443 探测 20 次 → 19×200 + 1×`503`,80 探测 75 次 → 74×301 + 1 次连上无响应,**两口都是 0 次 `ConnectionRefused`、0 次被硬切**(改前同一台同一量法:成功 4 次、失败 7 次,0.16–0.66 s);空窗里那条连接改成排队,最慢 0.54 s 后正常答。残留的每口 1 次是**老进程停接受那一瞬接走的连接**(那个 503 出自 `src/proxy.rs` 静态文件 `spawn_blocking` 被取消),与端口关不关无关,记在 docs/16 §7。
- **文档与 unit**:`deploy/orbweb.socket` + `deploy/socket-activation.conf`(unit 在仓库里,口径写全:逐字对齐 `listen[].addr`、点名地址族否则多递一个 `[::]` fd 会被关掉刷 warn、与 `--upgrade` 互斥、手工交接要先停 socket unit);`docs/05` systemd 一节加「socket activation」小节(含「服务停着时端口仍开着 → 连接挂住而不是被拒」这个排障口径、能力位可以缩但仓库 unit 仍留着的原因);`docs/16` 订正 §4-A、填 §7 的 A、新增 §8;`TODO.md` 第 3 条收尾。
- **崩溃路径也顺手量了**(测试机上 `kill -9` 主进程):0.08 s 消失、**2.16 s** 后 systemd 拉起新进程,新进程照旧从继承 fd 起来(journal 里那句 `socket activation` 在)、不试交接、不报 EADDRINUSE、`journalctl -p warning` 0 条。崩掉那 2.1 s 里每 20 ms 探测 443 共 12 次:**0 次 `ConnectionRefused`**、2 次排队超时、1 次连上无响应(被杀前已接走的那条)、9 次 200,最慢成功 0.559 s。口径变化写进 `docs/05`:装了 socket unit 之后监控里不再有「端口没人听」,只剩延迟。
- **`systemctl kill --signal=SIGINT` 停不住服务**(docs/16 §5 第 6 条一直挂着「未实测」,这轮补上):journald `short-precise` `48.061260` 发信号 → `48.063785` `SIGINT received, exiting` → `48.093011` `Deactivated successfully.`(退出码 0)→ `48.761511` systemd 又 `Starting orbweb.service` —— **32 ms 退完、0.70 s 后被拉回来**,`RestartSec=2s` 根本没等到(`kill` 不产生 stop job,重启策略照跑)。要真停就得接着 `systemctl stop`,已写进 docs/05 与 docs/16 §4-D。
- **没跑的**:重启后管理页重登耗时(管理口没接 socket unit,现状不变)。

### 6.92 停机窗口里被切的连接清零:门认「刚接过连接」,pingora 认「第一条请求还没发」

- **先把基线量准。** docs/16 §8 记的「每次 restart 每口仍有 1 次 `503`/无响应」是采样太粗:每 20 ms 一条串行探测,一轮在 443 上只采到 4 次。新夹具 `tmp/shutdown_race_check.py`(每 3 ms 一条 + 8 条「连上 → 做完 TLS → 停 150 ms 才发第一个请求」的并行连接,只统计进程退出之前发起的探测)量出来:部署机(socket unit 在)**9 次/restart**,10 轮全落在 8–9;本地 macOS **8.2 次/轮**。
- **第一轮改动(S1+S2,`ad1dd24`)没把数字打下来。** vendored `services/listening.rs` 在 accept 处记一个原子毫秒戳、暴露 `millis_since_last_accept()`,门从 `busy()` 变成 `busy() || 距最后一次 accept < 250ms`,accept loop 的 select 加 `biased;` 且 shutdown 分支写在前面。S1 单独量是生效的(部署机 `systemctl stop`:空闲 0.096 s;连接建好后 20 / 100 / 200 ms 才 stop → 0.278 / 0.270 / 0.168 s),可密探测仍是 **9 次/restart**(10 轮:9、9、9、9、9、9、9、9、9、7),与基线一字不差。
- **为什么不够。** 把被切的连接逐条与 journald 对齐(相对 `systemctl restart` 起点):连接建立 −39…+13 ms、TLS 握手完成 +14…+53 ms、发出第一个请求 +150…+165 ms、拿到 EOF **+165…+205 ms**,而老进程 `All runtimes exited, exiting now` 在 **+329 ms** —— 关闭发生在 grace 期之内、runtime 开始收尾之前,所以不是「blocking 池拒收 → 503」那条(那会留下访问行),是 `handle_new_request` 里 `read_request()` 输给 `await_shutdown()` 那条。**门管的是进程活多久,丢连接的是每连接自己那个 select。**
- **第二轮改动(`65686ff`)才是对症的。** vendored `pingora-proxy`:已经服务过一次、正闲着的连接照旧在广播那一瞬当场丢(不这样空闲 keepalive 池会把 `grace_period` 占满);**一条请求都还没发出来**的连接再撑 `FIRST_REQUEST_SETTLE = 250ms`,请求到了就照原样服务。`first_request` 取自 `prev_user_ctx.is_none()`。
- **改后**:部署机密探测 10 轮 **0 次被切**;本地 8.2 → **0.40 次/轮**(剩的是没装 socket unit 时老进程一停接受就关自己那份监听口、accept 队列被内核 RST,部署机上不存在这一档);`systemctl stop` 配「SIGTERM 后 30 ms 才发第一个请求」×8 —— 改前 8/8 无响应,**改后 8/8 200**;新二进制上线后那几十次 restart 访问日志 **0 条 5xx**。
- **503 的计数分开**:`static_io` 两种 `None` 不再混在 `orbweb_static_io_rejected_total` 里,新增 `orbweb_static_io_cancelled_total`(答复仍是 503)。原来方案里的「`Cancelled` 时在当前任务线程内联读文件」不做:静态根在网络盘上时,那一步的上限就是 `grace_period`。
- **顺带查出一个 unit 缺陷(`689f433`)。** 连串 `systemctl restart` 撞穿服务侧默认的 5 次/10 s 启动上限 → socket unit 的激活作业失败、自己进 `failed`(`service-start-limit-hit`)→ systemd 关掉监听 socket:20 轮密探测 **2170 次「窗口内端口没人接」+ 48 次被硬切**。`Service=` 置空关不掉激活(实测 systemd 回落成同名服务),只能从服务侧放宽:`StartLimitIntervalSec=60` + `StartLimitBurst=30`;改后同一量法 **0 次被拒、0 次被硬切**,journal 里 0 条 start-limit。
- **部署**:二进制 `973b539a650ef16e` → `bdfb8ef4422299bc` → `df4e3a458939f392`(备份 `orbweb.prev-20261229-2309`、`orbweb.prev-20261229-2332`);`/etc/systemd/system/orbweb.service` 加那两行启动上限、`orbweb.socket` 恢复 `Service=orbweb.service`。装完单进程、journal 里继承 fd 那句在、www 200 / ws80 301。
- **验证**:`cargo fmt --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` 干净;`cargo test --locked --all-features` **365** 条(新增沉降窗口边界一条、门的两条腿一条);`tmp/shutdown_check.sh` **13** 条(新增两例:广播后 30 ms 才发出的请求拿到 200、该轮停机 0.23 s;闲着的 keepalive 仍当场退役,连接还开着停机只有 0.03 s);`tmp/metrics_check.sh` **61** 条(两个计数都必须在 exposition 里);`tmp/socket_activation_check.py` **10** 条(部署机、新二进制);`tmp/logs_check.sh` **105** 条。
- **夹具本身修了两处坑**:`logs_check.sh` 那发「裸关」原来写成 `exec 9<>/dev/tcp/...`,这台机器的 bash 没编进 `/dev/tcp`,探针根本没发包,断言必挂(实测 `No such file or directory`),换回 python;窗口算术原来只按第一段的 `HS_T0` 硬算,中间那一大段跑过 60 秒就永远挂不上 `+N`,改成在断言前就地重新攒窗口,被吞的条数也跟着从 2 变成 5(夹具自己造的数,写死在断言里)。
- **没跑的**:重启后管理页重登耗时(仍未实测);崩溃循环下「30 次/60s 之后停手」的实际行为;`static_io` 的 `Cancelled` 计数在真实过载下的形状。

### 6.93 日志该报的没报上、不该重复的重复了:journald 定级、慢客户端的窗口分键、`check` 不再重写一遍警告

- **先做判定,不动代码。** 在部署机对当前二进制打 13 类客户端极端/简单攻击探针(裸连就走、真 ClientHello 后走、443 上发明文、
  选 h2 不写 preface、请求头发一半、慢速请求头、POST 体发一半、非法方法与非法字符、16 KB 超长头、无 SNI/未知 Host、
  20 个扫描器路径、50 条 TLS 后挂空、8 MB 请求体),逐类用 journald 游标归因:**合计只写 4 行 WARN,每类不超过 1 行**;
  扫描路径与非法请求行在访问日志里逐条可见(404/400),错误日志 0 行。24 小时归并 2 549 行 / 85 类,最大的一类
  (握手 `unexpected eof`)**861 行** —— 60 s 窗口的上限是 1 440 行/天,所以它是窗口级不是事件级,`log_window` 在真机上成立。
- **慢客户端是被掐的,不是漏网的。** 单条「半个请求行 + 每 3 s 挤 1 字节」的连接,三种节奏(静默 / 每 3 s / 每 20 s)
  全部在 **30.0 s** 整被服务端关掉(`server.downstream_header_timeout=30s` 是累计值,客户端继续喂字节不重置它,
  vendored `protocols/http/v1/server.rs` 的 `header_started` 只在进入时置一次);50 条这种连接挂着时正常请求
  **200 / 0.026 s**,跑完 `ss` 上 443 只剩 1 条。
- **真正的问题是三条。** ① **journald 定级**:近 3 小时我们自己写的 **263 行 warn/error 全是 `PRIORITY=6`**,
  `journalctl -u orbweb -p warning` 里 orbweb 自己的行 **0 条**(只有 systemd 自己的 17 条 start-limit)—— 按优先级
  告警的监控全瞎。② **`header-read` 一键混装**:慢请求头超时与扫描器半路 FIN 走同一个出口、同一个键,一分钟只有一条
  出得去,那条写的是「谁先开窗」的原文,其余只留 `(+N more)`;实测放行的那条是 `Fail to proxy: Downstream ReadTimedout
  … (+1 more in the last 60s, not written)`,而同一分钟里 `unexpected eof` 与它互顶。③ **配置警告每次 restart 两条**:
  `ExecStartPre=orbweb check` 与 `orbweb run` 各写一遍(`first_saying` 只在单进程内去重),实测一次 restart
  **2 条** `audit logging is fail-open`,24 小时该句 **475** 条。
- **改动**:① `src/logger.rs` 新增 `journal_priority`/`under_journal`/`stderr_line`,写 stderr 时按级别加
  `<3>`/`<4>`/`<6>`/`<7>`(systemd `SyslogLevelPrefix=` 默认会剥掉并据此定级),只在 `JOURNAL_STREAM` 存在时加,
  ring 与日志文件仍是原句;② vendored `pingora-proxy/src/lib.rs` 把窗口键改成 `header-read:<错误类型>`;
  ③ `src/config.rs` 新增 `say_warnings_on_stdout`,`cmd_check`/`cmd_reload` 调用它,警告改说 stdout、不写日志。
- **验证**:`cargo fmt --check`、`cargo clippy --locked --all-targets --all-features -- -D warnings` 干净;
  `cargo test --locked --all-features` **366/366**(新增 `journal_lines_carry_the_syslog_priority`);
  `tmp/logs_check.sh` **105/105**(窗口算术与 `30 发只写 1 条` 都没被分键改动破坏)、`tmp/metrics_check.sh` **61/61**、
  `tmp/shutdown_check.sh` **13/13**。
- **部署与机上复验**:二进制 `df4e3a458939f392` → **`261a0057b3a838cf`**(旧镜像备份 `orbweb.prev-20261230-0025`),
  `service=active`、`socket=active`、单进程,`www 200` / `ws80 301`。① 新进程写的 warn 在 journald 里是
  **`PRIORITY=4`**(`journalctl -u orbweb -p warning` 从此能捞到 orbweb 自己的行;同一时间窗里旧进程 00:22 那两条
  仍是 `6`,是换二进制之前写的);② 一次 `systemctl restart` 的配置警告从 **2 条降到 1 条**;③ `orbweb check` 的警告
  **stdout 1 条 / stderr 0 条 / journal 0 条**;④ 分键后同一分钟内两种原因各出一条 ——
  `Fail to proxy: Downstream ReadError … unexpected eof` 与 `Fail to proxy: Downstream ReadTimedout … reading
  request header timed out` 不再互顶。
- **顺带订正**:上一轮说「慢客户端被掐一行都不留」是错的(见本节的 30.0 s 与窗口行);`first_saying` 那条旧口径
  里「主进程与工作进程各说一条」在 systemd 之路上不成立(不 fork),docs/05 已按实测改成「`daemon: true` 才各说一条」。

### 6.94 `--upgrade` 等 fd 的那几秒不再写 ERROR

- **是什么**:`transfer_fd::accept_with_retry_timeout` 在 `EAGAIN` 分支上 `error!("No incoming socket transfer,
  sleep 1s and try again")`,每重试一次一条、最多 5 次 —— 也就是**一次成功的升级也要写 5 条 error**。部署机 24 小时
  16 条(`01:50`/`01:52` 两个不同 pid),而那些升级全都成功。
- **改**:该分支降 `debug`(`vendor/pingora-core/src/server/transfer_fd/mod.rs:324`)。终态失败不丢:放弃时返回
  `Err`,`load_fds` 的调用方写 `Bootstrap failed on error: …, exiting.` 并 `exit(1)`(`bootstrap_services.rs:224-235`);
  非 `EAGAIN` 的 socket 错仍 `error!`。
- **验证(本地)**:`cargo fmt --check` 与 `cargo clippy --locked --all-targets --all-features -- -D warnings` 干净;
  `cargo test --locked --all-features` **366/366**。
- **上线**:二进制 `261a0057b3a838cf` → **`a6a3fb5ba425855d`**(备份 `orbweb.prev-20261230-0045`),
  `service=active`、`socket=active`、单进程,`www 200` / `ws80 301`。
- **机上「等 fd 那几秒不再写 ERROR」没验成,顺带撞出另一件事。** 先试「没有前手的 `--upgrade`」—— 走不到那个
  分支,orbweb 自己的预检先退了(`… holds no running orbweb, so there is nothing to take over`)。改成「真 orbweb
  当夹具前手,起来之后 `SIGSTOP` 冻住它」:新进程**根本没走到 accept**,它卡在等前手应答 notify,25 s 的
  `timeout` 到点被杀(退出码 **124**),`No incoming socket transfer` 与 `Bootstrap failed` 都是 **0 行** ——
  旧二进制(`orbweb.prev-20261230-0045`)同样 0 行,所以与这次降级无关。结论:`MAX_RETRY=5` 那道闸在这个场景里
  轮不到;真会走 `EAGAIN` 的是「前手活着、应答了 notify、但递 fd 慢过 1 s」的升级,那要一次真交接才攒得出来,
  本轮没有制造它。
- **订正(同日,探针重跑一遍就翻了案)。** 上面那句「挂住」与「`MAX_RETRY` 轮不到」都不成立:探针写成后台跑 +
  读 `/proc` 重跑一遍,同一场景(前手被 `SIGSTOP` 冻住)**6 秒就自己退了**,退出码 1,日志到
  `ERROR … Bootstrap failed on error: EAGAIN, exiting.` 为止。收 fd 的监听 fd 是用
  `SOCK_NONBLOCK` 建的(`get_fds_from`),`accept4` 立刻返回 `EAGAIN`,5 次重试的闸一直是好的;先前那次
  「25 s 不退」是探针自己的 `timeout`/管道算错了时间,不是进程的行为。**真正的问题只是那句报错没信息量**
  —— 一个光秃秃的 `EAGAIN`,不说是谁在等什么。见 6.95。
  顺带这一次把 6.94 本体也验成了:默认阈值下 `No incoming socket transfer` **0 行**(等满 6 秒一行不写),
  终态仍是 ERROR。

### 6.95 拿不到 fd 的那次失败要说清是谁在不等了

- **改**(`vendor/pingora-core/src/server/transfer_fd/mod.rs` 的 `get_fds_from`):等之前一条
  `info!("Waiting up to 6s for the listening fds from the previous process on <路径>")` —— 一次交接一条,
  不是每重试一条,让「`Bootstrap starting` 之后那几秒的沉默」有个归属;拿不到 fd 时补一条 `error!`,写明
  前手**活着但没递**:被 `SIGSTOP`/`SIGTSTP` 冻住(它把收到的 SIGQUIT 排在队列里而不是跑处理函数)、还在排空、
  或者被 SIGQUIT 以外的信号打发走;并且说明**前手继续服务、这个进程不会启动**。原来只有
  `Bootstrap failed on error: EAGAIN` 一个裸 errno。每重试那条仍是 `debug`(见 6.94)。
- **验证(本地)**:`cargo fmt --check` 与 `cargo clippy --locked --all-targets --all-features -- -D warnings` 干净;
  `cargo test --locked --all-features` **366/366**。
- **上线与机上复验**:二进制 `a6a3fb5ba425855d` → **`b25757d19634dfc5`**(备份 `orbweb.prev-20261230-0112`),
  `service=active`、单进程、`www 200` / `ws80 301`。同一场景(前手被 `SIGSTOP` 冻住)新旧各跑一遍:
  **旧二进制 6 行** `No incoming socket transfer`(ERROR)+ 裸 `Bootstrap failed on error: EAGAIN`;
  **新二进制 2 行** —— `Waiting up to 6s for the listening fds from the previous process on <路径>`(info)与
  `No listening fd arrived …: EAGAIN: Try again -- the previous process is alive but is not sending: …`(error)。
  两次都是 **6 s 退 1**;`RUST_LOG=debug` 下那 6 行每重试的照写(降的是级别,不是删了)。真交接夹具
  `deploy/ci_e2e.py`(即 `tmp/upgrade_check.sh`)在部署机上跑过,**退出码 0**,其中两条正是
  `Linux upgrade drains the old process while both listeners and in-flight requests continue` 与
  `cold --upgrade binds fresh; --test --upgrade leaves the running process alone`。
- **A/B 的坑,记下来别再踩**:对照用的旧二进制**必须也叫 `orbweb`**。`reload.rs::same_program` 比的是
  `/proc/<pid>/exe` 的**文件名**,`orbweb.prev-…` 这种备份名会被判「not an orbweb」,于是 `--upgrade` 告警一句
  就**冷启动去绑端口**;前手还占着端口时,就撞上 TODO 基线里那条「端口重复 = 延迟 30 s 的 panic」
  (`services/listening.rs:361` `Failed to build listeners`)。**先前两次「升级进程 25 s 不退」的错判就是这么来的**:
  副本名不对 → 冷启动 → 30 s 绑定重试(还把 pid 文件改成了自己,于是后面几次也一起冷启动)。把副本
  `cp` 成 `/tmp/oldbin/orbweb` 之后 A/B 立刻干净。

### 6.96 `--upgrade` 谈不成交接又抢不到端口:立刻报错,不再 30 秒后 panic

- **是什么**(TODO「未修小问题」那条的落地):接棒进程的二进制名与运行中那个不同(拿备份名
  `orbweb.prev-*` 启动是最容易踩的来路),`reload::same_program` 判「not an orbweb」→ 交接作废 → 它去自己
  绑口 → 端口正被运行中那个占着。改前:pingora 的 `bind_tcp` 每秒重试一次、30 次后在
  `services/listening.rs:361` 抛 `Failed to build listeners`,**而且 panic 落在服务工作线程里、主线程还在跑,
  进程不退出**,留下一个占着 pid 文件的僵尸。
- **改**(`src/main.rs` 的 `build_launch`):preflight 的端口探针从「只有 `--test`」扩到「`--test`,或
  `--upgrade` 且已判定没有可交接的对象」—— 后者就是要自己绑口,绑不上必须在动手前知道;这条路上等待
  没有意义(占着端口的那个活着,没人会去停它)。报错补一句可操作的:先停掉占端口的进程,或者用与运行中
  那个**同名**的二进制启动让 fd 能交接。边界:认出前手时绝不探针(端口本来就该被前手占着,fd 由它递);
  `--test --upgrade` 仍不绑口;socket activation 递来监听 fd 时不探针;不带 `--upgrade` 的普通冷启动不动
  (那里等 30 秒常常能等到前手排空退出,是有用的)。
- **现场 A/B**(部署机,夹具监听 `127.0.0.1:18099`,前手活着):
  | 接棒进程 | 结果 |
  | --- | --- |
  | 改前 `b25757d1…` | 29 行 `is in use, will try again` + 1 行 `panicked … Failed to build listeners`,**进程不退**(最后被我 kill,累计 400 s) |
  | 改后 `2b0a1ff8…` | **0 秒退 1**,0 行重试、0 行 panic;两句可操作的话:`listen a: bind 127.0.0.1:18099: Address already in use (os error 98)` 与 `--upgrade: nothing was taken over from …, and binding fresh is not possible …`;前手继续应答,无残留进程 |
  同一轮里另外三条边界(改后):`--test --upgrade`(有前手)退出码 0、0 行绑定重试;普通 `--test` 撞占用端口
  退出码 1 并报 `bind …`;杀掉前手后 `--upgrade` 无前手 → 冷启动绑上并开始应答(fixture 无后端所以 502)。
  **改前那一轮的第 2/3/4 步作废**:我为了脱困中途 `pkill -f "run -c /tmp/tf"`,把前手一起杀了,那三步是在
  端口已空的情况下跑的(所以它们当时报退出码 0)。
- **回归**:`cargo fmt --check` 干净、`clippy --locked --all-targets --all-features -- -D warnings` 无告警、
  `cargo test --locked --all-features` **366/366**;部署机 `deploy/ci_e2e.py` **退出码 0**,其中两条正是
  `Linux upgrade drains the old process while both listeners and in-flight requests continue` 与
  `cold --upgrade binds fresh; --test --upgrade leaves the running process alone`。
- **上线**:二进制 `b25757d19634dfc5` → **`2b0a1ff81ef82d73`**(备份 `orbweb.prev-20261230-0210`),
  `service=active`、单进程、`www 200` / `ws80 301`。
- **顺手记下、未修**:pingora 的 `Failed to build listeners` panic 之后进程不退出(见上)。所以不带
  `--upgrade` 的普通冷启动撞上端口占用时,仍是「30 秒 + panic + 僵尸」。已进 TODO。

### 6.97 不带 `--upgrade` 的普通启动撞端口:也立刻报错,绑定彻底失败退非零

- **是什么**:6.96 只把探针加在「`--upgrade` 且没有可交接对象」那一支。不带 `--upgrade` 的普通
  冷启动撞上端口占用,仍是 pingora 每秒重试一次、30 次后在 `services/listening.rs` 抛
  `Failed to build listeners`,panic 落在服务工作线程、主线程继续跑,**进程不退出**,占着 pid 文件;
  对 systemd 来说是「进程还活着」,`Restart=` 不介入。
- **改**(提交 `86e676f`):
  - `src/main.rs` 探针条件扩成 `let probe_ports = !activating && previous.is_none() && !(test && upgrade);`
    —— 除 socket activation 递来 fd、以及「有前手的 `--test --upgrade`」之外都探针。提示语分两支:
    `--upgrade` 那支保留「同名二进制才能交接」,普通启动那支说 `another process is already serving
    these ports: stop it (or move this one's listen[].addr)`;两支都只在错误里真有 `: bind ` 时才附加。
  - `vendor/pingora-core/src/services/listening.rs:354-374`:探针覆盖不到的竞态(两个实例同时启动)
    兜底 —— `.expect("Failed to build listeners")` 换成 `error!("Failed to build listeners, exiting: {e}")`
    + `std::process::exit(1)`。30×1 s 的重试循环本身没动。
- **装机 `94efd21e57594332…` 现场**(部署机,夹具监听 `127.0.0.1:18099`,前手活着;夹具后端无服务,
  所以「在应答」表现为 502):

  | 场景 | 实得 |
  | --- | --- |
  | A 普通启动撞占用 | **退出码 1、耗时 0 s、绑定重试行 0、panic 行 0**;两句提示都在;残留进程 1(就是前手),前手仍应答 |
  | B 同名副本 `--upgrade` | 0 行绑定重试、无 `nothing was taken over` —— 交接成功接管,跑到脚本 90 s 上限被杀(退出码 124) |
  | C 端口被占时 `--test` | 退出码 0、bind 行 0、交接提示 0(`--test` 不绑口) |
  | D `--test --upgrade`(有前手) | 退出码 0、bind 行 0 |
  | E 两个实例同时普通启动 | 一方存活,另一方**退出码 1**、终态 1 行 `ERROR … Failed to build listeners, exiting:`、**panic 行 0**、残留 1 |
  | F 无前手 `--upgrade` | 冷启动绑上并开始应答 |
  | 收尾 | 夹具残留 0,线上主服务 1 |
- **回归**:`deploy/ci_e2e.py`(`BIN=/usr/local/bin/orbweb`)**退出码 0**,9 行全过(含
  `Linux upgrade drains the old process …` 与 `cold --upgrade binds fresh …`);装机后
  `service=active`、单进程、`www 200` / `ws80 301`。
- **上线**:二进制 `2b0a1ff81ef82d73` → **`94efd21e57594332…`**。装机备份当时起名
  `orbweb.prev-20261230-b`;按「备份只留最近两个不同版本」清理后,那份字节留在
  `orbweb.prev-20261230-0330`(同一个构建当晚装过两次,留下两份相同内容),另一份留下的是
  `orbweb.prev-20261230-0112`(`a6a3fb5ba425`)。备份从 22 个 572 MiB 降到 2 个 53 MiB。
- **清理时的一次误删**:第一遍脚本把保留判断写成 `[ "$f" = "$K1" ] || [ "$f" = "$K2" ] || continue`,
  `||` 短路命中保留项时反而往下走到 `rm`,结果先删掉的正是名单里那两个 —— `orbweb.prev-20261230-b`
  与 `orbweb.prev-20261230-0210`(`b25757d1…`)。`b25757d1` 是当晚的中间构建,产物不在版本库里,
  已丢;回滚链没断(上一版 `2b0a1ff8` 的内容还在)。第二遍改成「先按 sha 去重、按 mtime 留两个、
  名单不对就不动手」跑通。规则与去重这一课写进 docs/05 的升级一节。

### 6.98 管理页「配置说明」:指南 + 完整实例 + 归一化字段表

- **是什么**:管理页多一页配置文档。口径是**不写第二份说明** —— 页面只渲染仓库里已有的三份文件:
  `docs/17-config-guide.md`(新,用法)、`docs/03-config-reference.md` 的**表格**(按小节归并)、
  `conf/full-example.yaml`(新,每个字段一次 + 一行注释)。散文、踩坑、论证不进那一页。
- **改**(提交 `b64838d` + `2f208d4`):
  - `src/configdocs.rs`:`include_str!` 三份文件,行状态机解析(围栏、`##/###` 分节、表格、折行段落与
    列表,认 `\|` 转义),字段表归并成「键 / 类型 / 默认 / 取值 / 生效方式」;路径补全不重复父级最后
    一段(`locations[].gzip` 表里的 `gzip.level` 不再变成 `…gzip.gzip.level`),只收首列是「字段」的表;
    行锚点后端算好(`s<节>-r<行>`)随 JSON 下发。整页 `OnceLock` 缓一次。
  - `src/admin.rs` 四个只读路由(都在口令后):`GET /docs/config`、`/docs/config.md`、`/docs/guide.md`、
    `/docs/config.example.yaml`。
  - 前端 `web/src/pages/ConfigDocs.tsx` + `web/src/configDocs.ts`:左侧目录可搜(空格分词全命中、整条
    路径优先),点一条滚到那一行并高亮;取值列默认只给第一句(或 120 字)其余「展开」;生效方式按
    要不要换进程三档配色;五列固定列宽。
  - `docs/03` 删掉手写的「带注释的完整示例」(~165 行,与实例文件必然漂移),换成指向
    `conf/full-example.yaml` 并贴真实 `check` 输出:**850 → 692 行**。
  - 两条测试盯着实例:`Config::load` + `validate` + 每个监听口建表 + 站点证书读取全过;字段全表每个键
    都在实例里出现过。
- **数字**:字段 169、分组 20;指南 71 行;实例 250 行(页面代码块 251 行含末行空行)。
- **本机浏览器实测**(实例在 `127.0.0.1:18099`):提示框 0 个;小节 = 配置指南 / 配置文件在哪 /
  怎么改 / 改了要不要重启 / 值的写法 / 最小可用配置 / 完整实例 / 字段表;字段行 169;搜 `grace_period`
  点一条 → 高亮行 `s2-r8`;取值列超 140 字的格子 0 个、展开按钮 41 个;五列都在视口内
  (最后一列右边界 1324 / 视口 1365)。
- **机上**:`/docs/config`、`/docs/config.md`、`/docs/guide.md`、`/docs/config.example.yaml` 无凭据
  **全部 401**(`/healthz` 仍 200);`orbweb check -c conf/full-example.yaml` 在机上仓库根跑通 ——
  `5 site(s), 5 upstream(s), 2 listener(s): configuration is valid`。**没做**:机上管理页那一眼
  (要口令)。
- **顺手发现、未修**(已进 TODO):相对路径基准不一致 —— `listen[].tls.cert`/`key`、`server.mime_types`、
  `root`/`alias`、`basic_auth.file`、`upstreams.*.ca_file` 按所在文件解析,`sites[].tls.cert`/`key` 按进程
  当前目录解析(同一份实例里同一个 `certs/example.crt`,前者读得到、后者报 No such file)。docs/17
  与实例注释按实测口径写。
- **提交注**:第一个提交 `b64838d` 漏了 `src/configdocs.rs` 与 admin 的四个 handler(选择性提交时
  那两个文件的行没被记成本轮所写),那棵树单独检出编译不过;`2f208d4` 补齐。

### 6.99 部署机配置体检:没有未知键,清掉的是注释、空行与实验残留

- **起因**:概览页那条「有 7 次握手要的名字没有对应证书」把人的视线带回配置文件,顺手做了一次
  遗留项体检。
- **结构上不可能有「旧版本删掉的键」**:配置里每个结构体都带 `#[serde(deny_unknown_fields)]`
  (`src/config.rs:27,38,170,184,304…`),认不出的键直接让 `check` 与启动失败。机上 `check` 通过,
  所以不存在「旧键被静默忽略」这一类;能清的只有注释、空行、备份与实验残留。
- **清掉**:
  1. 入口文件顶部一句过期注释 —— 写着管理页在公网地址 `:18080`、`allow` 是 `all`,而实际是只听回环、
     `allow` 只放回环(下面那段才是现行口径)。顺带把公网 IP 从注释里去掉。
  2. `conf.d/backrun.yaml` 头部 5 行下单实验的叙述(提到临时塞进 `server_names` 的那个 NXDOMAIN
     域名,名字早已不在配置里)→ 压成两行现行事实。
  3. `conf.d/xg.yaml` 里删站点留下的 3 连空行。
  4. 配置备份按 6.97 定的口径留两个:删 `orbweb.yaml.prev-20261228-1740`,留 `-20261229-0155`、
     `-20261229-0205`;`orbweb.yaml.last-good/`(进程自己维护的目录,`src/main.rs:243`)不动。
  5. 日志目录里早先做 fd 交接实验留下的 15 个文件(`handover*.log`、`handoff.log` 及其 4 个 `.gz`、
     `manual-successor.log`)—— 配置里没有任何 `access_log.file` 指向它们。目录从 52 个文件降到 37 个、
     共 3.9 MB,剩下的都对得上配置点名的那 8 个路径。
- **报告但没动**:
  - 与默认值相同的键:`daemon: false`、`max_retries: 3`、`shutdown_drain: 2s`、
    `upstream_keepalive_pool_size: 128`、`cache.max_object_size: 4m`。删了行为不变,留着是显式。
  - **`server.cache` 现在空转**:响应缓存只在 location 写了 `cache:` 时才启用
    (`src/proxy.rs:996 if location.cache.is_some()`),机上没有任何一处写 → `max_bytes: 64m` 那份
    预算从没存过一个字节。留着当上限比删掉稳(默认是 256m),但要知道它当下不干活。
  - `/etc/nginx/sites-enabled/{book,manju,rust_ws}` 仍在(`nginx` 是 `disabled`),orbweb 的注释还拿它们
     做对照 → 没删。
  - `metrics_token` 仍未配,但公网侧 `GET /metrics` 实测 **401**(要管理凭据),不构成暴露。
- **顺带查了那条提示**:`sni_unmatched` 是进程启动以来的累计(`src/tls.rs:691`),未命中的名字只在
  debug 级出现。提了 150 s 的 debug 窗口,抓到 **0 行** —— 那 7 次发生在窗口之前,当时级别是 info,
  名字没落盘,追不回来。级别已改回 `info`(`GET /log/level` 复核 `{"level":"info"}`)。
- **验证**:改完 `orbweb check -c /etc/orbweb/orbweb.yaml` 仍是
  `9 site(s), 4 upstream(s), 2 listener(s): configuration is valid`(与改前同一组数);只动注释与空行,
  语义没变,所以不 reload。`service=active`,`443(book) 200`、`80(book) 301`、`443(admin /ui/) 200`。
  编辑前把三份文件抄进一个 700 权限的目录,`check` 过了才删那份抄本。

---

### 6.100 fd 交接终于看清对面是谁:两端 `SO_PEERCRED`、接收口 0600、哑对端占不住交接

- **起因**:`docs/11` 的已知限制里挂着「fd 交接缺少可信对端认证」已经好几轮。动手前先核了一遍历史:
  `git log -S 'SO_PEERCRED' --all` 只命中 `docs/11`、`WORKLOG.md` 与整改文档 —— **代码里从来没有过对端
  认证**,`transfer_fd/mod.rs` 的变更史(`1e904ee` 引入补丁、`b8d50fb`、`4048eef`、`6dbeb16`)也没有。
  顺带查到 `3e7e9bb`(12-28 23:54)把整改清单里那一条连方案带验收一起删了,提交说明只有
  "remove excluded handover remediation item",没写理由;删掉的条目在仓库里已无踪影,所以本轮只把
  事做掉,不去复原那张表。
- **原来的洞有多大**(读代码得到,不是猜):
  1. 接收口 bind 之后 `fchmodat(..., 0o666)` —— 本机**任何账号**都能 `connect()` 上来;
  2. accept 出来的是**阻塞** fd,直接 `receive_rights()` 读 fd —— 一个连上来不发一个比特的进程就把这次
     交接**永久占住**,前手的监听 fd 排在 accept 队列里永远进不来;
  3. 于是「谁先连上谁拿到全部监听 fd」,而接收端只 accept 一次。
  三条合起来不需要任何凭据:抢在接棒者之前 connect 的那个进程拿到 80/443 的监听 fd,或者干脆让这次
  升级永远完不成。
- **改了什么**(四处,前四处都在 `vendor/pingora-core/src/server/transfer_fd/mod.rs`,这个文件本来就是
  本项目打过补丁的 vendor 文件):
  1. `peer_id(fd)` = `getsockopt(SOL_SOCKET, SO_PEERCRED)`(内核在 `connect()` 时填的,冒充不了)+
     两条策略:`peer_may_send`(对端 uid == 自己或为 0)、`peer_may_receive`(再加一条「我自己是 root」)。
  2. 接收端 `0666` → `0600`;accept 改 `accept4(SOCK_CLOEXEC|SOCK_NONBLOCK)`,每个对端一次
     `TRANSFER_ATTEMPT = 2s` 的有期限读(`wait_readable`,`poll` 遇 `EINTR` 续跑),**拒绝与超时都回到
     accept** 等下一个;总预算仍是 `RETRY_INTERVAL * (max_retry + 1)` = 6 s,终态那句
     `No listening fd arrived on …` 原文不动(WORKLOG 6.95 与运维口径引用它),只在它前面补一条点名
     最后一次尝试的 `error!`。空体挂断记成 `ECONNRESET` 继续等,不再当成致命错误。
  3. 发送端新增 `trust_connected_peer`,在 `sendmsg` **之前**看对面是谁:账号不对就一个 fd 都不发、
     返回 `EACCES`。pingora 的调用方(`server/mod.rs:314`)拿到错误打
     `Unable to send listener sockets to new process …; continuing to serve` 回到 Running —— 旧进程继续
     服务,新进程等满预算退非零,失败方向是安全的。
  4. `reload::upgrade_sock_exposure(path)`:父目录 `mode & 0o002 != 0` 时给一句话(含八进制 mode),
     `cmd_check` 打印、`cmd_run` 记 `warn`。**不放 `Config::validate`**:那条路每个单测和每次 reload 都走,
     默认 `/tmp` 是 `01777` 必然触发,会打破 `src/router.rs:1354,1368,1382,1427` 四条
     `assert_eq!(warnings.len(), 1)`,而且每次 reload 重复一遍。
- **为什么不加口令、不比 exe、不加开关**:交接天生发生在**两个不同的二进制**之间(`--upgrade` 的意义就是
  换二进制),所以「和我是同一个文件」不能当判据;共享口令对同账号攻击者毫无作用(同账号本来就读得到入口
  配置里的管理口令与全部私钥),对不同账号又不如内核 uid 可靠。`peer_may_send` 只证明「同账号或 root」,
  同账号里的两个进程区分不了 —— 这一条写进 `docs/11` 的已知限制,不当已解决卖。
- **一个值得单独记的坑**:策略最初写成 `peer.uid == euid || peer.uid == 0 || euid == 0`。第三条在
  **接收侧**正好把检查关掉 —— 容器里接收端就是 root,uid 65534 的邻居照样被放行,夹具那条断言就是这么
  挂出来的。现在收发拆开:接收侧**没有** `euid == 0` 臂(名字不再私有时,它是唯一还剩的闸,加上这条臂
  等于把检查用在它唯一管用的场合关掉);发送侧保留(服务账号在跑、操作者 `sudo orbweb run --upgrade`
  这一种合法形状,文件权限本来就表达不了 —— 后继的 0600 口会把服务账号的 `connect()` 挡在外面)。
- **混合版本仍能交接**:新接收端只要求同 uid(老发送端满足),新发送端只要求同 uid(老接收端满足)。
  这可以回答 `docs/05` 那句「其他版本的交接协议与兼容边界仍须由集成方确认」里「认证」这一半。
- **验证**(数字都来自实跑输出):
  - macOS:`cargo fmt --check` 过;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings`
    过;`cargo test --offline --locked` **379 passed / 0 failed**(改前基线 378,新增
    `reload::tests::a_handover_socket_anyone_can_create_is_said_out_loud`)。
  - Linux 容器(arm64,10 核,`CARGO_TARGET_DIR` 指数据卷)里先 `rustup component add clippy` —— 镜像没装,
    而 `cfg(target_os = "linux")` 的代码**只有在这台机器上才编得到**,macOS 那遍 clippy 根本看不见这些行。
    `cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 过(它抓到新单测里一个多余的
    `mut`);`cargo test --offline --locked --bin orbweb` **382 passed / 0 failed**,含新增
    `reload::tests::a_silent_peer_does_not_own_the_handover` —— 起接收端、断言那个名字是 `0600`、连上去一个
    字节不发、真发送方 `send_to_sock`、断言 fd 真的到达。
  - vendor 那 19 条测试跑不了是工具限制不是代码问题:`cargo test -p pingora-core` 被 cargo 拒
    ("requires dev-dependencies and is not a package of this workspace"),dev-deps 里 criterion/hyper/h2/
    env_logger 也不在离线缓存。所以把这个模块(它不引 `crate::` 任何东西,自包含)在容器里抽成临时 crate
    跑:**19 passed / 0 failed**,其中本轮新写的 5 条是
    `the_identity_policy_names_the_same_account_and_root`、`a_connected_pair_reports_the_peers_identity`、
    `a_silent_peer_costs_one_attempt_and_the_real_sender_still_arrives`、
    `a_peer_that_hangs_up_does_not_end_the_wait`、`silent_peers_alone_still_give_up_within_the_budget`。
    跑的是同一份源码的副本,唯一改动是把 `init_log()` 里那行 `env_logger::builder()…try_init()` 注释掉
    (离线缓存里没有 env_logger),断言不读日志。跑完删掉临时 crate。同一份副本上再跑 clippy:本轮自己写的
    5 处 `Errno::X.into()` 是空转换(`nix::Error` 就是 `Errno` 的别名),而这个文件原本 19 处错误全直接写
    `Err(Errno::EINVAL)`,所以那 5 处已改成同一种写法;改完剩两条警告都在没动过的上游代码上
    (`Fds::new` 缺 `Default`、一处 `%` 可以写成 `.is_multiple_of()`)。工作区的 clippy 不吹 vendor
    (path 依赖不是 workspace 成员),所以这几条平时看不见。
  - `deploy/ci_e2e.py` 十行全绿,新增那行 `a peer of another account is refused by SO_PEERCRED and the
    handover continues`:先断言交接 socket 是 `0600`,再**故意** `chmod` 成 `0666`、目录 `0711`(让被测的
    是凭据而不是文件权限),fork 一个 `setgid/setuid(65534)` 的子进程连上去(连不上算夹具自己失败),
    断言后继日志里出现 `Refusing a handover connection`、前手日志里出现 `listener sockets sent`、两代交接
    照常完成、两个业务口仍 `200 origin-a/origin-b`。非 root 环境走另一支:同账号哑对端占不住交接,且
    **不该**出现拒绝行(别把合法前手挡掉)。这一段在 6.101 里被拆成两段 —— 「日志里必须有拒绝行」那条断言
    其实有竞态,原因与修法见 6.101。
  - 夹具返工两轮,教训记一下:第一轮断言方向写反(子进程 0 = 邻居被拒 = 好事,却断成要求非 0);第二轮
    跑的是**没重编**的旧二进制(还带着 `euid == 0` 那一臂),于是「没拒绝」被测成了「拒绝」。`cargo test
    --bin orbweb` 产出的是测试二进制,`ci_e2e.py` 用的 `target/debug/orbweb` 要单独 `cargo build`。
- **没跑**:部署机真机交接(本轮只在 Linux 容器);`tmp/upgrade_check.sh` 那套交接期间打流没跑 —— 本轮动的
  是身份与阻塞,不是打流路径,那 55 项的历史数字仍按历史算。
- **口径同步**:`docs/01`(能力表那行)、`docs/02` §升级与重启、`docs/03` `upgrade_sock` 行、
  `docs/05` 安全须知 + 升级一节 + `upgrade_sock` 说明、`docs/06` 端到端表、`docs/11`(M2 行、验证方案
  「升级」行、已知限制两条)、`conf/orbweb.yaml` 与 `deploy/orbweb.yaml` 的注释。`conf/orbweb.yaml` 仍指
  `/tmp/orbweb.sock`(开发机上非 root 建不了 `/run`),所以开发机每次 `check`/启动会看到那条警告 —— 这是
  故意的:`/tmp` 里名字确实可能被别人先建走;`deploy/orbweb.yaml` 当时改指 `/run/orbweb.sock`,理由是「容器里是
  root、`/run` 只有 root 可写,所以不警告」—— **这个理由是错的**(2026-12-30 review 查出):`deploy/Dockerfile`
  是 `USER orbweb`(uid 65500),`deploy/orbweb.service` 也是 `User=orbweb`,`/run` 是 root:root 0755,那个账号
  连名字都建不出来,`--upgrade` 会在 `check_upgrade_sock` 退非零。已改到 `/var/lib/orbweb/orbweb.sock`(镜像里
  `chown -R orbweb:orbweb`,unit 的 `ReadWritePaths` 里也有它,目录非他人可写所以 `check` 不警告)。

---

### 6.101 last-good 快照只留两代:更早的自动回收,写失败的半成品自己删

- **起因**:`docs/13` 的 C04 挂着「last-good 旧代尚无自动回收」,`docs/07` 更直白 ——「旧代保留……应由运维
  在确认没有进程读取后安全清理」。把回收推给运维的意思是:每次成功应用配置都在 `<入口文件>.last-good/` 里
  多留一整份配置副本(入口 + include 片段 + 外置 MIME 表 + 上游 CA),而 `write_last_good_impl` 每次写之前
  还要 `secure_snapshot_tree` 走一遍**整棵树**逐文件 chmod —— 攒得越多,每次 reload 越慢,而且没人会去读
  那些旧代(`load_last_good` 只跟着 `current` 那个指针)。M3 之后配置是从管理页上改的,一天十几次 reload
  很平常。
- **口径**:
  - 留**当前代 + 前一代**(`SNAPSHOT_GENERATIONS = 2`)。两代不是随手取的数:一个读者读完 `current` 之后还
    来得及打开它指的那一代;运维也还剩一份能和当前代并排 diff 的旧文件。更早的没有任何读者。
  - 删除发生在**指针切换并 fsync 之后** —— 切换之前,上一代仍然是「跟着 `current` 会打开的那一个」,那时删
    它就是在给并发读者挖坑。
  - **别人正在填的代不删**:目录名是 `generation-<pid>-<n>`,pid 不是自己、`kill(pid, 0)` 又说它还在
    (EPERM 也算在)就留着;名字读不出 pid 的一律当活的。判据错向便宜的那一侧:多留一程只是磁盘,
    删掉一个活人的半成品是把别人那次 apply 变成失败。
  - **写失败那一支自己删**:原来一次失败的写会留下一个永远不会被 publish 的目录,下一次写要遍历它、chmod 它,
    看目录的人也分不出它和真代际。为此把「填文件 + 回读校验」抽成 `fill_snapshot_generation`,它返 `Err`
    就 `remove_dir_all`;publish 之后不再许删。
  - 回收失败只 `warn`,不让 apply 失败:快照已经发布可用,一个删不掉的目录不该被报成「配置没应用上」。
- **验证**(数字都来自实跑输出):
  - macOS:`cargo fmt --check` 过;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings`
    过(它抓到 `sort_by(|a,b| b.0.cmp(&a.0))` 该写成 `sort_by_key(Reverse)`);
    `cargo test --offline --locked` **380 passed / 0 failed**(改前基线 379)。
  - Linux 容器:clippy `-D warnings` 过;`cargo test --offline --locked --bin orbweb`
    **383 passed / 0 failed**,含新增 `reload::tests::the_snapshot_keeps_two_generations_and_no_orphans`
    (五次写之后目录里只剩三代:publish 的那一代、它前一代,加一个手工造的 `generation-1-1` —— pid 1 还活着,
    所以它越过预算也得留下;然后一次失败的写不留第四代)。原有两条依赖「上一代还在」的测试
    (`failed_snapshot_generation_preserves_the_previous_complete_generation`、
    `prior_generation_is_tightened_when_source_mode_is_tightened`)仍绿。
  - `deploy/ci_e2e.py` **连跑三轮全绿**,每轮 11 行断言,新增两行
    `hostile peers on the transfer socket do not break the handover` 与
    `a peer of another account is refused by SO_PEERCRED`。
  - 冻结前手那一支先手工复现过(容器里单站点最小配置):后继 6 秒后打
    `No listening fd arrived on …: EAGAIN: Try again -- the previous process is alive but is not sending:
    stopped (SIGSTOP/SIGTSTP queues the SIGQUIT it was sent)…` 然后 `Bootstrap failed on error: EAGAIN,
    exiting.` 退非零;交接口 `srw-------`,`nobody` 直接连是 `PermissionError: [Errno 13] Permission denied`。
- **没跑**:部署机真机(本轮全部在开发机与 Linux 容器);`tmp/upgrade_check.sh` 那套打流夹具没跑。
- **顺带把 6.100 那条夹具断言的竞态修掉了**:`connect()` 在一个 listen 口上**只要 backlog 有空位就成功**,
  不需要对方 `accept()`。所以「邻居连上了」根本不代表「接收端看见了它」—— 真前手常常先排进队列并被 accept,
  交接成功结束,接收端一辈子没 accept 过邻居那条,于是「日志里必须有拒绝行」就成了偶发失败(容器里三轮里
  挂一轮)。拆成两段:
  - 真交接那一段只断言**搅不黄**:0600、邻居每 5 ms 敲一次门、交接照常完成、两个业务口仍 200、前手日志有
    `listener sockets sent`。
  - 拒绝那一段把竞争者拿掉:**先 `SIGSTOP` 前手再启动后继**,前手的 SIGQUIT 排在队列里送不进去,接收端
    在 6 秒预算里能 accept 到的只有夹具自己造的连接 —— 于是「拒绝行必须出现」是确定的。收尾断言这个后继
    **自己退非零**并留下 6.95 那句 `No listening fd arrived …`,不是挂住。非 root 走同一形状的哑对端分支
    (同账号不该被拒)。
    两个坑记一下:`stop()` 之后不能再拿那个 Popen 发信号(Python 对已退进程是静默 no-op,于是「前手」根本
    没被冻住,后继直接冷启动、压根不绑交接口);`SIGSTOP` 住的进程收不到信号,`stop()` 的 SIGTERM 会一直排队,
    所以收尾要先 `SIGCONT`。

### 6.102 三件小修:站点证书改按所在文件解析、校验探针的报错不再点名一个不存在的文件、`--test` 不碰快照目录

三件都是之前几轮核查时记下的小口子(在 `TODO.md`「已知未修的小问题」里躺着),形状都是「口径不一致」或
「报错把人往错的地方指」,单独都不值得一次提交,凑一次一起收掉。

- **站点证书的相对路径按所在文件解析**(`src/config.rs` 的站点循环)。原来 `absolutize` 覆盖了 `include`、
  `root`/`alias`、`basic_auth.file`、`upstreams.*.ca_file`、`server.mime_types`、`listen[].tls.cert/key`,
  唯独漏了 `sites[].tls.cert/key` —— 站点那两条按**进程当前目录**解析。于是同一份配置里两种基准:
  `conf/full-example.yaml` 里监听口那条写 `certs/example.crt` 读得到,站点那条得写 `conf/certs/example.crt`
  (这条不一致就是写那份实例时实测出来的)。改成站点也 `absolutize`,两边同一条规则。
  - 这是**行为变化**,不是纯整理:靠 CWD 解析站点相对证书的配置(开发机上从仓库根跑会碰巧对),升级后要
    按配置文件所在目录重算路径。生产里站点证书都写绝对路径,所以线上无感。
  - 连带:`conf/full-example.yaml` 站点那两条从 `conf/certs/…` 改回 `certs/…`,那份实例现在整套路径要么
    绝对要么按所在文件,从哪个目录跑 `check` 都一样(文件头的基准注释照这个改);`docs/03` 站点 `tls` 那格
    补上基准;`docs/17`「相对路径有两种基准」那张表把两张证书并到一起。
  - 单测 `config::tests::a_site_certificate_resolves_against_the_file_that_names_it`:临时目录里写一份站点
    带相对 `tls.cert/key` 的配置,断言 `Config::load` 之后两个路径等于 `临时目录/certs/…`。
- **校验探针的报错点名运维手上有的文件**(`src/reload.rs::parse_text`)。校验把待解析的文本写到
  `<入口>.probe.<pid>.<序号>`,报错却说 `cannot write <入口>.probe` —— 那个名字从来不存在,而且报错读到时
  真探针也早删了,照着 `ls` 只是白费时间。改成 `cannot write a validation probe next to <入口>: <原因>`:
  真正失败的是「在那个目录里建文件」,所以点名入口文件本身。`docs/05` 两处引用这句报错的地方一起改了。
  - 单测 `reload::tests::a_probe_that_cannot_be_written_names_the_entry_file`:把配置目录 chmod 0500,
    `check_text` 的报错里必须有入口文件名、不能有 `.probe`。root 下目录权限挡不住写,这一条自己跳过
    (容器里就是这一支)。
- **`--test` 不再读 last-good**(`src/main.rs::cmd_run`)。`--test` 的口径是「解析 TLS 材料、bind 每个监听口,
  然后退出」,可入口文件解析失败时它还会去翻快照目录,于是运维真正要看的那行解析错误下面跟着一行
  `<config>.last-good: no complete snapshot: No such file or directory`。加一个 `Err(errors) if test` 的分支
  直接拿入口文件的报错退非零。写侧本来就不发生(`write_last_good_checked` 在 `bootstrap()` 之后,pingora 对
  `--test` 直接 `exit(0)`),这次收的是读侧。

**验证**:
- macOS:`cargo fmt --check` 过;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings`
  过;`cargo test --offline --locked` **382 passed / 0 failed**(改前 380,新增两条)。
- `--test` 那一支按 CLI 实跑:`printf 'server: {threads: not a number}' > bad.yaml` 之后
  `./target/debug/orbweb run -c bad.yaml --test` 只打一行
  `orbweb: bad.yaml: server.threads: invalid type: string "not a number", expected usize at line 1 column 19`,
  `exit=1`,配置目录里除了 `bad.yaml` 什么都没留(没有 `bad.last-good/`)。
- 完整实例那条测试(`configdocs::tests::完整实例通过校验`)第一轮**红了**:`site full-tls: tls:
  conf/conf/certs/example.crt: No such file` —— 正是这次基准统一的直接证据(实例里站点那两条按旧基准写的),
  按新基准改回 `certs/…` 之后转绿。
- Linux 容器:clippy `--all-targets --all-features -- -D warnings` 过;`cargo test --offline --locked --bin orbweb`
  **385 passed / 0 failed**(改前 383;新增两条里,`a_probe_that_cannot_be_written_names_the_entry_file` 在容器里
  以 root 跑,自己跳过 —— 目录权限挡不住 root 写)。

**没跑**:部署机真机;`tmp/*_check.sh` 那几套端到端夹具本轮没跑(三处改动都不在它们覆盖的路径上,
`ci_e2e.py` 用的是绝对路径证书,不受基准统一影响)。

### 6.103 gRPC 真端到端:九项与直连逐格相同,顺带量清三条 h2 边界

`docs/13` 的 D06 挂着「上游 gRPC 未充分验证」,`docs/01` 的能力矩阵因此不敢承诺。这轮补一个真 gRPC
夹具把它验穿,顺手把 `upstreams.*.h2` 的两条边界量到能写进文档。

**夹具的形状**(`tmp/grpc_check.sh` + `tmp/grpc/backend.mjs` + `tmp/grpc/client.mjs`,零依赖 node):
gRPC 在线上的全部要求是 HTTP/2 + `content-type: application/grpc` + 5 字节长度前缀的消息 + **trailer
里的 `grpc-status`**,`node:http2` 三样都做,所以不用引 grpc 库,断言说的就是这一跳本身。后端
`createSecureServer({allowHTTP1: false})` —— **请求能到达就等于这一跳是 h2**,没有别的解释(照搬
`tmp/h2_check.sh` 那个「只有回源那一跳会说 h2」的招法)。同一套九项分别打「直连后端」和「经 orbweb」,
两边结果必须逐格相同,直连那一遍不绿就是夹具自己坏了。

**结果:三轮全绿,每轮 9 条断言,经代理与直连逐格相同。**

- unary:`status=200 echo=hello-grpc trailers={"grpc-status":"0"}` —— trailer 活着穿过了代理。
- 服务端流:五条消息 120 ms 一条,经代理的到达跨度 `spread_ms=485`,与直连**同一个数** —— 代理不缓冲
  响应体,不是「最后一起吐出来」。
- 客户端流:发 5 条,后端数到 5。
- 双向流**锁步**:客户端发一条、等到回显才发下一条。请求体只要被缓冲就死锁,能过就说明请求体是流式
  转发的。
- 后端 `grpc-status: 5` + `grpc-message: not found here` 原样到达,HTTP 侧仍是 200(代理没把应用错误
  改写成 HTTP 错误)。
- `grpc-timeout: 5S` 原样到后端(后端把它回读出来)。
- 4 MiB 消息(gRPC 默认上限那一格)字节数一致。
- 取消:客户端收到第一条就 `RST_STREAM`,后端日志落下 `"method":"Slow"…"reset":true` —— 挂断传到了
  上游那一跳,不是只断了下行。
- **重试不会重放调用**:配置里 `retries: 2` 原样留着,套件共 3 次 unary,后端计数增量正好 3。gRPC 的
  应用失败也是 HTTP 200,HTTP 层重试会静默把方法执行两遍,所以这一条要单独钉。

**三条边界(都是实测,不是推断)**

1. **明文后端写 `h2: true` 还是 h1**。回源协议是按协商到的 ALPN 选的
   (`vendor/pingora-proxy/src/lib.rs:512` 的 `is_none_or(|alpn| alpn.get_min_http_version() == 1)`),
   没有 TLS 就没有 ALPN。h2-only 的明文后端收到 h1 请求行,回一个 SETTINGS 帧,orbweb 侧
   `Upstream InvalidHTTPHeader … invalid HTTP version`,九项全 502。**gRPC 到明文后端目前不通**,
   要做得动 vendor 的回源协议选择(对明文对端做 h2 prior knowledge),不是加配置键。
2. **`h2: false` 是静默损坏,不是报错**。h1 的 trailer pingora 不读(`proxy_cache.rs:757` 自己写着
   "h1 trailer is not supported yet")。为了把这一条和「TLS 握手被拒」区分开,负向对照指向第三个后端
   (`--dual`,TLS 上 h1/h2 都接):经它的一元调用 `status=200 echo=null trailers=null` —— 响应和 body
   都到,只有 `grpc-status` 没了,客户端分不清成功失败。
3. **明文监听口不收 h2c**。pingora 有 `HttpServerOptions.h2c`,`src/main.rs:760` 那份 options 从默认值
   填起没动它;把 h2 连接前缀原样发到明文口,回来的是 `HTTP/1.1 400 Bad Request`。`docs/03` 原来那句
   「明文口…h1 与 h2c 都收」是错的,已订正成只讲 h1。开不开是产品决定,先记 TODO。

**验证**:`./tmp/grpc_check.sh` 连跑三轮 `9 passed, 0 failed`(夹具本身第一轮红了两次:配置文件里的
相对路径要按配置文件目录写、`res.writeHead` 不能再塞 `:status`,都是夹具的错,不是 orbweb)。
本轮**没有改 orbweb 的代码**,只改文档口径:`docs/01` 能力矩阵 gRPC 行、`docs/03` 的 `tls.h2` 与
`upstreams.*.h2` 两格、`docs/06` 端到端表新增一行、`docs/11` 已知限制、`docs/13` D06 结果段、TODO 三条。
**没跑**:部署机真机(夹具要 node,开发机上跑的);Linux 容器里没 node,这条夹具在容器里跑不了 ——
要在 CI 化的机器上跑得先装 node 或把后端换成 Go 交叉编译的静态件。

### 6.104 两天 110 笔提交的 review:抓到静态热路径 4.2× 吞吐回退,文档口径清了一批

**范围与做法**:`1143320`(12-28 20:15)到 `e7b201d`(12-30 04:47)共 **110 笔提交、227 文件、+80 331/−11 216**。
分四路并行审(日志与停机一族 / 性能与静态一族 / 12-30 那四笔含 vendor / 文档配置一致性与私有信息),
其中两路子代理跑到一半被模型配额 429 打断,那两片改成本机自查。同时跑全量基线(macOS `cargo test`
**382 passed / 0 failed**、Linux 容器 **385 passed / 0 failed**、`cd web && pnpm test` **245 passed / 19 文件**)
与第十二轮基准重测。

#### P1 · 静态热路径每请求一次 `spawn_blocking`,容器里吞吐掉到 1/4

`src/proxy.rs::static_io`(64 槽信号量 + `tokio::task::spawn_blocking`)由 `ef5631e`(12-28 22:54
「加固路由缓存、配置快照与管理面」)引入,目的是别在 async worker 上做文件 I/O。代价在 4 KiB 热文件
那一格量出来了 —— **同一个二进制、同一台 10 核容器、同一份夹具,只差这一跳**(把闭包放回 worker 跑,
用一个临时 env 开关做的实验,量完已撤销,`git diff src/proxy.rs` 为空):

| 臂 | 静态 keepalive RPS | 线程 | RSS MiB |
| --- | --- | --- | --- |
| 现装(走阻塞池) | 25 759 / 26 016 | 133 / 134 | 99.8 |
| 那一跳放回 worker | **107 687** | **32** | 60.5 |
| 同轮 nginx(参照) | 117 640 | 9 | 50.8 |

历史对照:容器第四轮这一格是 **97 800 RPS**(那一轮还没有这一跳),x86 真机第十轮是 120 036 RPS / 32 线程。

**是谁在长线程**:空闲时进程总共 7 个线程;`ab -c 50` 压起来之后 111 个,直方图里 **103 个叫
`Pingora HTTP Pr`** —— 那是该 runtime 的 tokio 阻塞池线程(tokio 的阻塞线程沿用同一个 thread_name)。
`static_io` 的 64 槽只限制并发任务数,tokio 的 `max_blocking_threads` 默认 512 才是线程数的上限,
于是**线程数随 I/O 延迟长,而不是随 CPU 长**:文件系统慢一点(网络盘、NFS)就会更长,而不是更慢地排队。
`cachedisk` 那两格线程数也抬到 70(磁盘响应缓存的读写也走阻塞池),`cache`/`proxy` 两格不碰静态路径,
线程数就是正常的 32 —— 这个对照把责任锁在 `static_io` 上。

**没有当场改**:两条出路各有代价,选哪条要先补一个测量。①小文件(如 ≤1 MiB)整条路径留在 worker,
大文件才进池 —— 与 nginx 同口径(nginx 就是在 worker 上同步读盘),代价是慢盘上会占住 worker;
②保留这一跳,把 `max_blocking_threads` 收到与 CPU 相称,并让「排队中」在指标里可见(现在只有
`static_io_rejected` / `static_io_cancelled` 两个终局计数)。①在 NFS 上会不会把 worker 全占住是**推测**,
要用同一份夹具在慢盘上跑一遍才能定。已写进 `TODO.md`「已定方向、待做」第 5 行。

#### P2 · 跟踪文件里的测试条数全线过期(已修 5 处)

`cargo test` 全线写着 366/380,真实值 382(Linux 385);web 全线写着 214/226,真实值 245(19 个文件);
`docs/11` 与 `docs/README` 还说「Linux 上多一条」,实际多三条(`inotify` 唤醒、非 UTF-8 文件名的
autoindex 链接、交接口的哑对端)。改的地方:`docs/README.md`、`docs/06-development.md` 两格、
`docs/11-roadmap.md`、`TODO.md` 两处。数字都取本轮实跑输出。

#### 私有信息扫描(全跟踪文件,不只是新行)

```sh
git grep -InE '192\.168\.|10\.0\.[0-9]+\.[0-9]+|/Users/|/home/[a-z]|ssh [a-z0-9-]+@|[a-z0-9-]+@([0-9]{1,3}\.){3}[0-9]{1,3}' \
  -- '*.md' '*.rs' '*.yml' '*.yaml' '*.toml' '*.py' '*.sh' 'web/src'
```

命中逐条判过,全部是允许项或历史行:`AGENTS.md` 是规则本身的示例;`conf/orbweb.yaml`、`docs/03`、
`docs/04`、`docs/05`、`docs/README`、`src/access.rs` 里的 `10.0.0.x`、`192.168.1.1`、`203.0.113.7` 是文档段/
单测夹具地址;`WORKLOG.md` 里两行部署机上的账号目录路径是 12-29 之前定的「历史行
不再追」那批(AGENTS 规则 10 的口径:往后只守新行)。**新增行 0 命中。**

#### 第十二轮基准重测(容器,`THREADS=8` 按口对齐,`ab -n 20000 -c 50` 三轮中位)

| 格 | nginx | orbweb | 差 | orbweb 线程 |
| --- | --- | --- | --- | --- |
| 静态 新建连接 | 34 870 | 29 122 | −16.5% | 112 |
| 静态 keepalive | 117 948 | 25 760 | **−78.2%** | 133 |
| 带日志 新建连接 | 35 093 | 35 562 | +1.3% | 98 |
| 带日志 keepalive | 117 783 | 31 705 | −73.1% | 107 |
| 内存缓存 新建连接 | 34 969 | 34 313 | −1.9% | 32 |
| 内存缓存 keepalive | 111 353 | 44 428 | −60.1% | 32 |
| 反代 新建连接 | 30 663 | 38 067 | **+24.1%** | 32 |
| 反代 keepalive | 107 705 | 85 170 | −20.9% | 32 |
| `file_cache` / 磁盘缓存(只有 orbweb) | — | 25 168 / 45 955 | — | 127 / 70 |

**读这张表之前要知道的两件事**:①这一轮与本机其他工作并行(评审子代理在扫仓库),绝对值整体偏低 ——
同机 nginx 也从历史的 170–185k 掉到 118k;静态那格单独隔离复测过两次,仍是 26 016 / 134 线程,
所以静态那格的塌陷与并行无关(见上面 P1)。②**h2 那四格这一轮没跑成**:夹具报
`h2 cells skipped (need h2load plus a readable CERT and KEY)` —— `h2load` 已补装,剩下是夹具找不到可读的
证书键,属夹具缺口,下轮补。

**没跑**:部署机真机;`tmp/upgrade_check.sh` 打流;慢盘上的静态 A/B(P1 定方案的前置测量)。

### 6.105 评审整改:1 条隐私 P1 清干净,静态/日志/停机一族修了 7 处,一条评审推断被实测推翻

**四路评审全部交回**(12-30 那两片 429 中断的重跑成功)。合计 **P1×1、P2×14、P3×12**,分类如下:
修掉的代码问题 7 处、订正的文档口径 14 处、记进 `TODO.md` 待决 4 条(第 5–7 行加两条小问题)、
**评审推断被实测推翻 1 条**(见最后一节)。

#### P1 · 跟踪文件里带着自有机器的可路由地址(已清)

`docs`/`WORKLOG` 是随仓库分发的,`git grep` 全扫之后确认 tip 上有:

| 内容 | 位置 | 处置 |
| --- | --- | --- |
| 部署机公网地址 | `WORKLOG.md` 1 行 | 换成 `203.0.113.145`(仓库里本来就用这个文档段) |
| 两台操作机的公网出口地址 | `WORKLOG.md` 4 行 | 换成 `192.0.2.14` / `198.51.100.12` |
| 部署机上的账号目录 | `WORKLOG.md` 2 行 | 改成「静态根目录」「该站点的 `dist` 目录」 |
| 容器名、给部署机起的 remote 别名 | `WORKLOG.md` 5 处、`docs/06` 4 处 | 换成「Linux 容器」/「部署机上的 bare 仓库」/示例名 |

**`TODO.md` 里那句「GitHub 侧已于 2026-12-29 清理,不再追」是错话**(`git show origin/main:WORKLOG.md` 里
6 行照在),已改成实情:历史与别人的 clone 清不掉,只能靠新行守住,tip 上现存的已就地替换。
我自己在 6.104 里也复述过那两个目录路径,一并抹掉。**这一条是我上一轮扫描漏的** —— 当时的正则只查
`192.168.`/`10.0.`/`/Users/`/`/home/[a-z]`,没查任意公网点分地址,还把窗口内的新行当成「历史行」放过了。

#### 修掉的代码问题

1. **快照回收:半成品会把真正的前一代挤掉**(`src/reload.rs::prune_snapshot_generations`,`8aeaa1f` 我写的)。
   `manifest.json` 是 `fill_snapshot_generation` 最后写的,所以「没有它 = 没填完」。原来 `generation_writer_alive`
   只作用在 `skip(1)` 之后的候选上,排在最前那一代无条件被留 —— 一次 SIGKILL 留在 `create_dir` 与 publish 之间的
   目录(mtime 一定最新)会占住保留位,把上一次成功 publish 的那一代删掉,正好废掉这条改动想给读者的那个保证,
   而那个半成品目录永远留在树里被每次写入遍历 chmod。现在**先清掉「填写者已死且没有 manifest」的目录再排预算**;
   顺带把排序定死:mtime 读不出的排到最前(宁可多留),mtime 相同按名字排(整秒文件系统上同一秒两次 apply
   不再取决于 `read_dir` 顺序)。新增单测 `a_half_written_generation_never_evicts_the_complete_one`。
2. **`orbweb_log_queue_depth` 会瞬间回绕成 `u64::MAX`**:`queued` 原来是 `try_send` 成功之后才 `fetch_add`,
   而写线程 `apply()` 第一句就 `fetch_sub` —— 减可以落在加的左边,`AtomicUsize` 下溢是回绕。改成**先加后发**,
   两个失败分支各补一次减(`send` 与 `send_with_deadline` 同改)。
3. **写线程自己的两条告警绕开了 journald 前缀**(`log write failed`、`log queue full` 是裸 `eprintln!`)——
   恰好是「日志盘坏了」时唯一的 warn,按 `journalctl -p warning` 建的监控看不见。`logger::stderr_line`/
   `under_journal` 提 `pub(crate)`,这两处复用。`main.rs` 的 CLI 报错出口同形但**没改**:`tmp/*_check.sh` 按
   行首 grep 它的输出,改了会打红夹具,而它只在交互 CLI 上有意义。
4. **`reopen()` 两种失败都被吞**:队列满(慢盘,正是轮转最需要生效的时刻)或 ack 回不来时函数照样返回「成功」,
   orbweb 继续往被 logrotate 搬走的 inode 上追加,新文件一直空着,指标上也没有计数。`control()` 现在返回 `bool`,
   `reopen()` 失败按 `WARN_GAP` 限频打 warn 并进内存 ring。
5. **CPU 配额告警会冤枉人并给出做不到的建议**:`worker_shares` 每人保底 1,所以总线程数有 `listen.len()` 这个
   下限。原来只有两分(「就是 `server.threads`」/「是显式 `listen[].threads` 加的」),三口夹具在配额 2 下会读成
   「`server.threads 2` plus the explicit `listen[].threads` values」而配置里一个显式值都没有,还建议「把总数压到
   2」—— 三个口摊不下去。现在分三种成因,并且当 `监听口数 > 配额` 时直说「只有减少监听口才降得下来」。
6. **`deploy/orbweb.yaml` 的交接口落在镜像自己用户建不了的地方**:`USER orbweb`(uid 65500)对 root:root 0755 的
   `/run` 建不出名字,`--upgrade` 会在 `check_upgrade_sock` 退非零;`deploy/orbweb.service` 也是 `User=orbweb`。
   改到 `/var/lib/orbweb/orbweb.sock`(镜像里 chown 给它、unit 的 `ReadWritePaths` 里有、非他人可写所以 `check`
   不警告)。当时记下的理由(「容器里是 root」)在 6.71 那条上订正了。
7. **`peer_may_receive` 的注释方向写反**:它跑在**发送侧**,`euid == 0` 放行的是「root 前手 → 非 root 后继」;
   注释却认领「`sudo` 起后继」那一支,而那一支在 `connect()` 就被后继自己的 `0600` 口挡住(EACCES 被重试循环归成
   「server is not ready」,点名 pid/uid 的拒绝行根本不会出现)。注释按实际方向重写,`docs/05` 补上「两个方向不对称,
   别指望 `sudo orbweb run --upgrade` 去接服务账号起的前手」。

#### 订正的文档口径(14 处,都是「说了没做」或「与代码相反」)

- `docs/04` 静态一节仍说未知扩展名发 `application/octet-stream` —— `eb5c98c` 之后默认是 `text/plain`,同一份文档
  自己反着说,而且这句是安全相关的(nosniff 那条提醒就在同一篇)。
- `server.log_flush` **没有** nginx `buffer=… flush=…` 那个「缓冲上限」语义:写线程每轮排空后无条件
  `flush_all()`,`every` 从不 gate 任何一次落盘。`docs/03`/`docs/04`/`docs/05`/`docs/12` 四处改成实情
  (它是空闲唤醒节拍),真要那个语义记进 TODO。
- `docs/05`「stdout 归 `check`,`journal` 只留守护进程那一份」错:systemd 下 stdout 也进 journal,一次 restart
  照旧两条,改的是**优先级**(6 对 4),`-p warning` 只剩一条。
- `docs/05` 退出排空「grace 耗尽为止」停在 `d192750` 之前 → 改成 `server.shutdown_drain`;`docs/12` 把 `Flush`
  的调用方写成「`Maintenance`、reload、测试」→ 现在只有 reload 与测试。
- `docs/03` 总述说 `cache`/`admin` 不在结构指纹里,与同文三处细节和 `structural_parts` 打反;`admin`/`auto_tls`
  的生效方式标成「启动」,而它们在指纹里(reload 会 409),这一列还渲染进管理页 → 改成「正常重启」。
- `docs/16` 顶栏还写「状态:**方案**(未实现)」,而 §6/§8/§9 是已落地并部署的实测记录;`docs/README` 索引同样
  写「(方案)」,且缺 `17-config-guide.md` 一行 → 都改。
- `docs/13` 的整改进展清单漏 D03(默认 UI 构建直接 assert,不再静默出无页面二进制)→ 补上并注明选的是哪一支。
- `docs/10` 缺 `orbweb_static_io_cancelled_total` 这一行(代码在导出,`docs/16` 还教人用它区分过载与停机)→ 补。
- 端到端条数又一轮过期:`docs/11`(m2 325→327、ws 44→45、logs 39→105、metrics 57→61)、`docs/04`(ws 44→45)、
  `docs/07` 与 `TODO`(m3 350→353)、`TODO` 的命令清单(cache 145→173、m3 350→353、metrics 55→61)。
- `src/config.rs` 与 `docs/02` 指向一个不存在的符号 `worker_share`(实际是 `worker_shares`)。

#### 一条评审推断被实测推翻(记下来是因为它差点被我抄进文档)

评审静态查出 `first_request` 恒为 `true`(orbweb 没实现 `persist_connection_context`),推断「已经服务过一次、
正闲着的 keepalive 不再当场退役,每次停机多付 250 ms」,并说 `docs/05`/`docs/16` 那条退役语义不成立。
我先把这话写进了三处文档,然后决定先量一遍:`tmp/shutdown_check.sh` 在容器里跑,挂着一条已服务过一次的
空闲 keepalive、`grace_period: 6s` → **停机 0.02 s**,夹具 **13 条全过**;广播那一刻正在出请求的连接照旧 200
(0.24 s)。原因是停在 keepalive 上的连接根本不经过 `await_drop`(在 `read_request` 里被广播直接丢)。
三处文档已按实测重写,这条降级成 P3 记在 `TODO.md` 第 6 行(判据确实坏了,但方向是宽容的)。**教训:
静态推断写进跟踪文件之前先跑一次,跑一次的成本远低于清一次错话。**

顺带:夹具第一次跑是 **12 过 1 失败** —— 「空闲停机」那条 grep `Grace period ends early` 没命中,而同二进制
手工复现两次都打了这行,重跑夹具 13/0。行为没问题,是那条断言偶发(日志行落在写线程退出之后的窗口),
记进 `TODO.md`。

#### 验证

`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings`
0 lint;`cargo test --offline --locked` **383 passed / 0 failed**(macOS,比上一轮多的那一条就是新增的
`a_half_written_generation_never_evicts_the_complete_one`);Linux 容器 `cargo test --offline --locked --bin orbweb`
**386 passed / 0 failed**。容器里 `cargo build --release` 也过(交接口那条改动只在 Linux 生效,先在编译期过一遍)。
`tmp/shutdown_check.sh` 容器重跑 **13 条断言全过**(第一次 12/1,失败那条见上一节)。

**没跑**:部署机真机;`tmp/upgrade_check.sh` 打流 —— 交接口落点改了,下次在 Linux 上跑升级验证要顺带确认
`/var/lib/orbweb/orbweb.sock` 这一路;慢盘上的静态 A/B(6.104 那条 P1 定方案的前置测量);基准的 h2 四格
(夹具还缺可读的证书键)。

### 6.106 静态 I/O 改成按实测延迟选路:快盘 3.3 倍,慢盘不塌

6.104 那条 P1(静态热路径每请求一次 `spawn_blocking`,静态格 25 759 RPS 对 nginx 117 640)卡在
「定方案之前先补一个慢盘 A/B」。这次把那个 A/B 补上了,结论是**两头都不能静态选**,于是改成按实测
读耗时选路。

#### 前置 A/B:同一台 10 核容器、同一份 `ab -n 20000 -c 50 -k -H "Host: a.test"` 口径,两种文件系统

先用 python 量一次 `open+close` 定性质:容器层 `/work/bench2/www/bench.html` **1.6 µs/op**,
宿主机 bind 挂载 `/src/conf/mime.types` **112.4 µs/op**(70 倍,相当于网络盘的量级)。

| 静态根 | 走阻塞池(64 槽) | 内联在 worker | 16 槽 | 8 槽 |
|---|---|---|---|---|
| 容器层(快) | 33 615 / 108 线程 / 0 failed | **108 973** / 15 / 0 | 31 715 / 76 / **130 failed** | 54 113 / 58 / **9 292 failed** |
| bind 挂载(慢) | **11 306** / 104 / 0 | 7 743 / 15 / 0 | 41 813 / 48 / **16 019 failed** | 38 484 / 33 / **16 963 failed** |

三点读法:

- 快盘上「进池」这一跳本身要付一次任务交接,并且线程随 I/O 长(108 个 `Pingora HTTP Pr`),
  内联赢 **3.2 倍**;慢盘上正好反过来,池把慢 open 重叠掉,内联把 worker 按每次 open 的时长 parked,
  池赢 **46%**。所以「小文件留在 worker」这种按大小切的静态规则会输掉另一头。
- **收窄闸门不是免费旋钮**:16/8 槽那四格的 RPS 是拿 `503` 换的(`try_acquire` 失败即 503,`ab` 记为
  failed),最多一臂 16 963 条失败请求。RPS 好看但可用性塌了,不能这么调。
- 两臂都 0 failed 的只有 64 槽与内联两列,所以真正的选择只有「进池 / 不进池」。

#### 做法:`src/proxy.rs` 按 EWMA 选路,带滞回带

`route_static_io(prev_us, inline, sample_us) -> (ewma_us, inline)` 是纯函数:EWMA 取 α = 1/8
(`(prev*7 + sample)/8`),**EWMA ≤ 25 µs 就地做,≥ 250 µs 走 64 槽门禁,落在带里保持原值**。
冷启动 `STATIC_IO_EWMA_US = u64::MAX`,第一个样本前走阻塞池 —— 没量过的文件系统取安全侧。
两条路径都在任务内部计时(`spawn_blocking` 那一支把耗时随值一起返回),所以选路不会因为换道而失去观测。
状态经 `orbweb_static_io_mode`(0/1)与 `orbweb_static_io_read_microseconds`(EWMA,首次读之前不导出)
暴露,`docs/10` 两行。同时删掉实验期用过的 `ORBWEB_INLINE_STATIC_IO` / `ORBWEB_STATIC_IO_SLOTS`
两个环境变量开关 —— 定完标就不留后门。

单测 `proxy::tests::static_io_routing_walks_to_the_worker_and_back_without_chattering` 钉住:冷样本
各自定调、带内保持原值(这是不 chattering 的全部内容)、连续 4 µs 样本走到内联、一次 40 ms 立刻翻回
池、之后连续快样本能翻回来(池不是一扇门)。

#### 定标:阈值 60 → 25 µs

| 阈值(就地做 ≤) | 快盘两轮 | 慢盘两轮 |
|---|---|---|
| 60 µs | 113 294 / 105 589 | 10 074 / 10 335 |
| **25 µs(采用)** | 108 690 / 108 992 | **10 549 / 10 686** |

快盘两侧持平,慢盘 +4%,离纯池基线 11 306 还差约 6%(偶发快读把 EWMA 拉回就地做那一侧),这一条
记在 `TODO.md`「已知未修的小问题」。

#### 选路状态实测(`/metrics` 直接读)

| 静态根 | RPS | 线程 | `orbweb_static_io_mode` | `orbweb_static_io_read_microseconds` |
|---|---|---|---|---|
| 容器层(快) | 104 229 | 39 | **1**(就地做) | **10 µs** |
| bind 挂载(慢) | 10 233 | 108 | **0**(阻塞池) | **1 077 µs** |

两种根在路由器眼里差两个数量级,25/250 这条带落在正中间 —— 阈值不是贴着数据画的。
尾延迟(同一批 `ab`):快盘 50/95/99 = **0/1/1 ms**,慢盘 5/8/14 ms。

#### 官方夹具(`tmp/bench_linux.sh`,`THREADS=8`,`JOBS=static`,3 轮取中位)

| 轮 | orbweb static h1 | nginx static h1 | 线程 |
|---|---|---|---|
| 修复前(6.104) | 25 759 / 26 016 | 117 640 | 133 |
| 本轮第一跑 | 66 037 | 178 164 | 63 |
| 本轮第二跑 | 96 120 | 154 222 | 69 |

**2.6–3.7 倍**于修复前,但夹具两轮之间 66k–96k 的方差比单站夹具(104k–113k)大:夹具同时起三个监听口、
nginx 同机常驻,还夹一轮 TLS/h2。这一格没再往下追,单站夹具与指标读数已经说明选路本身是对的。

顺带记两件夹具外的事:站点级关访问日志的写法是 `access_log: false`,写成 `off` 会被
`AccessLogSetting` 拒绝;配置被拒时入口会退回 `<配置>.last-good` 那个**快照目录**(不是文件),
上一份能启动的配置照常服务 —— 这次它把一个配置写错伪装成了「性能变差」,读日志才看出来。

**验证**:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -D warnings`
0 lint;`cargo test --offline --locked` **384 passed / 0 failed**(macOS 开发机);容器
`cargo test --offline --locked --bin orbweb` **387 passed / 0 failed**;容器 `cargo build --release --bin orbweb`
过(表里所有数字都出自这个 release 二进制)。新单测在 macOS 与容器都跑。容器里 `tmp/metrics_check.sh`
**61 项全过**(加了两条 gauge 之后跑的;它自带 61 条断言,不数 `/metrics` 的行数,所以新指标不会打红它)。
**没跑**:部署机真机;NFS / 慢 SSD / 冷页缓存上的定标(只有一对文件系统,阈值带是这一对上定的);
基准的 h2 四格(夹具还缺可读的证书键)。
### 6.107 AI API 代理:实现方案定稿(只出文档,未动代码)

按「先方案后代码」推进 ⑥:`docs/14-ai-api-proxy.md` 原来只有功能设计(52 行),现在补上「实现方案」一节,
`docs/README` 与 `docs/11` 的索引行同步。**本轮一行代码没写。**

做法:自己核一遍回源与闸门这条链的挂点,同时派一路只读子代理(`ProxyHookMap`,9m38s,142 行)按十个问题
给行号证据,两边的结论合起来才是下面这份清单 —— 目的就是不把「大概有」写进方案。

#### 关键发现:大部分零件已经有了

回源 HTTPS + SNI + 证书校验 + 自定义 CA + 回源 h2(`src/config.rs:729-735` → `src/pool.rs:245-297` →
`src/pool.rs:490-501`)、location 级 `read_timeout`(`src/proxy.rs:862-872`)、`host_rewrite`
(`src/proxy.rs:943-945`,且不会被 pingora 的 authority 回写冲掉)、`clear_request_headers` 与
`request_headers`(`src/proxy.rs:932-938`)、请求体流式计数与超限 413(`src/proxy.rs:705-721`、`797-818`)、
SSE 提前离开排空计数(`src/proxy.rs:1036-1043`)、带 `Authorization` 不进缓存(`src/proxy.rs:1790-1792`)、
常量时间比较 `secret_matches`(`src/admin.rs:1571`)、按上游维度的指标(`src/metrics.rs:562-598`)。
访问日志是固定字段白名单(`src/logging.rs:78-108`),`Authorization` 结构体里就没有,所以「密钥不进日志」
是白名单的副产品,不是脱敏 —— 全仓没有脱敏层,这句要按实情写。

#### 真正要新写的只有三件

1. **域名后端**。`upstreams.*.servers` 只收数字 `IP:port`(`src/config.rs:1855-1867`)。地雷在
   `vendor/pingora-core/src/upstreams/peer.rs:718-722`:`HttpPeer::new` 里是
   `address.to_socket_addrs().unwrap()` —— 在 async worker 上做阻塞 getaddrinfo,解析失败**直接 panic**。
   所以自己解析(放 `spawn_blocking`)、存带 TTL 的地址表、交给 pingora 的永远是数字地址
   (`HttpPeer._address` 是公开字段,可改写)。这一件不只服务 AI 代理,任何「后端是域名」的部署都要。
2. **走环境变量的密钥**(替换上游 `Bearer` + 校验客户端 `Bearer`)。`Config` 里只存变量名,值不进 YAML,
   于是管理口 `GET /config`/`GET /sites/{name}` 回原文也看不到它 —— 这是「密钥只走环境变量」的真实机制。
   闸门放 `run_gates` 的 limits 之后、basic_auth 旁边,401 用 OpenAI 的 `error` 形状,且在联系上游之前返回。
3. **前缀映射**。`rewrite` 的模板只有 `$host`/`$scheme`/`$uri`/`$path`/`$query`/`$request_uri`
   (`src/proxy.rs:2124-2164`),没有「去掉命中的 location 前缀」这一档,`/openai/` → `/v1/` 表达不出来。
   决定给 `ai_proxy` 自己做,**不扩那张表**(它是 nginx 口径,塞非 nginx 变量会让文档更难解释)。

#### 由构造保证而不是由配置保证

`retries` 默认是 2(`src/config.rs:766`)而 `fail_to_connect` 的重试不看方法(`src/proxy.rs:1281`)——
连接失败重试可能上游已经生成过一次计费;压缩侧 orbweb 只看 `Accept-Encoding`(`src/cache.rs:270-300`),
`^text/` 白名单在 pingora 里,所以开了 `gzip:` 会连 `text/event-stream` 一起压。这两类在 `check` 阶段
直接拒/改成安全值(`retries: 0`、拒 `cache`/`gzip`/`brotli`/`zstd`、拒 `next_upstream`、`base_url` 严格解析),
不给「忘了配」留空间。

#### 与设计草案的两处冲突(订正文档,不改行为)

- 设计说「不记录完整 query」,但访问日志的 `path` 就是 `request_target`(路径 + `?query`,
  `src/proxy.rs:2100-2106`)。**保留现状**:凭据在 `Authorization` 头里而头进不了日志,为 AI 单独关 query
  会造出「同一站点两种日志形状」的难解释差异;真要收口单开 `log_query: false`,不在首批。
- 设计说「需要新增可控的 DNS 解析」但没写为什么不能直接用 pingora 的名字构造 peer —— 就是上面那条
  `unwrap()`,已写进实现约束。

#### 落地顺序

七步:域名后端 → `ai_proxy` 字段与校验(要过 `src/configdocs.rs:646` 那条「完整实例覆盖字段全表」的单测,
即 `docs/03` 与 `conf/full-example.yaml` 同步)→ 客户端 Bearer 闸门 → 前缀映射与凭据替换 → 流式与失败路径
(不重试按 `orbweb_upstream_attempts_total` 等于请求数来断言)→ 管理口与 UI(`readiness_details`
`src/admin.rs:685-720`;`web/src/siteForm.ts` 的 `Serves` 扩第四个值要同改五处)→ 文档与 `tmp/ai_check.sh`
(骨架抄 `tmp/logs_check.sh`,流式上游抄 `tmp/shutdown_check.sh:18-58` 自己写 chunk 帧的写法)。

**实现第一步要先确认**:`runtime.pools` 现在由 `upstreams:` 编译而来,reload 后会不会跟着 `sites:` 重建 ——
若只在正常重启时重建,`ai_proxy` 的生效方式就是「正常重启」,要按实情写进 `docs/03` 的生效方式列。

**没跑**:本轮无代码改动,只有 `docs/14`、`docs/README`、`docs/11` 三处文档;未跑构建与测试。
### 6.108 后端可以写域名了:解析在建池时做,绝不把名字交给 `HttpPeer::new`

AI 代理实现方案(6.107)的第 1 步前半。设计文档里那条「域名 Base URL 需要新增可控的 DNS 解析」在代码里
有个具体的理由,不是偏好:`vendor/pingora-core/src/upstreams/peer.rs:718-722` 的 `HttpPeer::new` 是
`address.to_socket_addrs().unwrap()` —— 域名走到那里就是**在 async worker 上做阻塞 getaddrinfo**,
并且解析失败**直接 panic**。所以本轮自己解析,交给连接层的永远是数字地址。

#### 改了什么

- 新增 `src/dns.rs`:`parse_server_addr` 只收 `host:port` / `[ipv6]:port`(不写 scheme、不写路径、
  **端口必须写**;裸 IPv6 必须加方括号,因为 `2001:db8::1:8080` 本身就是一个合法 IPv6 地址,把最后一段
  当端口是猜),`resolve` 数字地址走快路径、域名解析后排序去重(同一份配置每次得到同一个后端顺序,
  否则一次重启换了 A 记录顺序就会让一致性哈希把所有键重新分布一遍)。
- `src/pool.rs::expand_servers`:建池与 reload 发布后端集合时把列表展开成数字 `Backend`,一个域名解析出
  N 个地址就是 N 个后端、各带配置里的权重;主机名绝不进 `Backend::new_with_weight`。
- `src/config.rs` 校验改成按新语法判,**不查 DNS**(预检不能依赖外网);去重键从 `SocketAddr` 换成规范化
  字符串(域名小写);配置里出现域名时给一条明确告警:解析只在建池时发生、**之后不刷新**。
- `orbweb check` 与启动的分工写进 `docs/03`:`check` 过仍可能启动时解析失败,那时是
  `upstream \`app\`: resolving \`host\`: failed to lookup address information: …` + 非零退出,不是 panic。

**本轮没做**:按 TTL 的后台刷新、旧地址时限、解析失败/地址年龄的指标 —— 它需要一条「只换后端集合」的
发布路径(`PreparedPools::commit_inner` + `Pools::refresh` + `Pools::generation()`,`Pools` 已经握着
runtime 句柄,可以原地换 `PoolGeneration` 而不走整轮 reload),记在 `docs/14` 的「第 1 步的落地进度」。
先删掉了一个还没人调用的 `resolve_async`(clippy 的 dead-code 把它抓出来了),等刷新服务落地时连着调用方一起加。

#### 顺带核实/量到的两件事

- **`ai_proxy` 的生效方式是正常重启,不是 reload**:`Pools::prepare` 对没见过的上游名直接拒绝
  (`upstream \`X\` is new; restart the process to apply`,`src/pool.rs:779-785`),上游组只在启动时由
  `build_pools` 建,之后 reload 只换已有组的后端集合。6.107 留的那个「要先确认」的问题就此答掉,已按实情
  写进 `docs/14`(不是 bug,但 `docs/03` 的生效方式列将来不能写「热加载」)。
- **双栈机器上 `localhost` 是两个后端**:容器实测池日志 `upstream \`named\`: 2 backend(s)`(`127.0.0.1` 与
  `::1`)。后端只监听单栈时另一半每次连上都失败,默认 `retries: 2` 兜得住请求,但会在访问日志与
  `orbweb_upstream_attempts_total` 上留痕 —— 写进 `docs/03` 的一条 note。

#### 验证

`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings`
0 lint;`cargo test --offline --locked` **394 passed / 0 failed**(macOS,基线 383 + 本轮 11 条);
容器 `cargo test --offline --locked --bin orbweb` **397 passed / 0 failed**(基线 386 + 11);
容器 `cargo build --release` 过,端到端用的是这个 release 二进制。

容器端到端(`servers: ["localhost:<端口>"]` 指向一个 python 上游):

- `check` 打出「不刷新」告警 ✓
- `curl` 经域名后端拿到 `named-backend-ok` ✓,池日志 `2 backend(s)` ✓
- 坏名字 `no-such-host.invalid:80` 启动 → `orbweb: upstream \`named\`: resolving \`no-such-host.invalid\`:
  failed to lookup address information: Name or service not known`,**退出码 1,无 panic** ✓

新单测 11 条:`dns` 7 条(数字地址不解析、大小写归一、十种含糊写法各自点名、裸 IPv6 要方括号、
localhost 回环、`.invalid` 失败有消息),`pool` 4 条(域名展开成数字后端、回退 SNI 是名字、
解析失败拒绝建池而不是 panic、权重落到该域名的每个地址)。

**没跑**:部署机真机;`tmp/` 那套端到端夹具(本轮只跑了新写的域名后端专项脚本)。

## 6.109 域名后端每 60 秒重新解析:换 IP 不再要重启(6.108 那一步的后半)

**代码**(`src/pool.rs`、`src/config.rs`、`docs/03`、`docs/14`):
- `Pools::refresh_dns()` 每 60 s 把**含域名的池**重新解析一次:解析放在 `spawn_blocking` 里(getaddrinfo 是阻塞调用,不许占 worker),后端集合真的变了才动 `BackendSet` 并重新发布;纯数字的池整个跳过,连解析都不做。
- 发布走 `Pools::republish_pools()`:**原地换 `PoolGeneration`** —— `RuntimeGeneration` 的 `tables` 与 `certs` 原样 clone 带着走,只换 `pools`。不能走整轮 reload:`reload_applies_structural_change_without_restart` 那套要求结构指纹相同,而刷新本来就不换结构;请求各自钉在旧快照上跑完,新请求看到新后端,所以这一步不等任何连接。
- 后台服务 `DnsRefresh` 只在 `build_pools` 发现真有域名后端时才注册,数字后端的进程不多这个任务;第一拍(建池刚解析过)跳过。
- `UpstreamGroup` 新增 `sources`(配置里写的地址 + 权重)与 `dns_ok_at`(上次解析成功的时间)。前者是刷新能自洽的关键:池里存的是**数字**后端,没有这串名字就不知道该重新解析什么;reload 换列表时 `PoolUpdate.sources` 一起换,否则刷新会照旧解析上一批名字。
- 解析失败**照旧用上一批地址**,日志从 warn 升到按窗 error(超过 180 s)。这是对设计草案「旧地址保留必须有时限」的有意偏离,理由与代价都写在 `docs/14` 与 `docs/03`:摘掉还能用的地址会把一次 DNS 抖动变成整站不可用,而时限真正要防的(名字被改成不可路由的地址)摘旧地址也救不回来;代价是老地址没有硬上限。
- `src/config.rs` 撤掉 6.108 加的「不会自动刷新」告警(现在会刷新,留着就是假告警);`docs/03` 那个 warning 块换成说明刷新语义与代价的 note。
- `expand_servers` 拆成「列表 → (数字后端, 配置地址)」加 `expand_from_sources`(建池、reload、刷新三条路共用同一条展开)。

**验证**:
- macOS:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 lint;`cargo test --offline --locked` **397 passed / 0 failed**(基线 394 + 3 条新测试:同一个名字刷新不换集合、纯数字池不被刷新覆盖、reload 会把 `sources` 一起换掉)。
- Linux 容器:`cargo build --release` 过,`cargo test --offline --locked --bin orbweb` **400 passed / 0 failed**(386 基线 + 7 条 `dns` + 7 条 `pool`)。
- 容器端到端(刷新是真跑出来的,不是推断):上游写 `rotating.test:端口`,两个上游分别绑 `127.0.0.1` 与 `127.0.0.2` 同一端口;`/etc/hosts` 先把名字指到 `.1`,请求返回 backend-A;改成 `.2` 后等一个节拍,日志出现 `upstream 'rotating': dns refresh, backends now 127.0.0.2:41199`,同一个请求返回 backend-B —— 全程没有 reload 也没有重启。
- **没跑**:部署机真机(本轮全部只在开发机 + 容器);解析失败次数 / 地址年龄 / 后端地址数这几项**指标没加**,失败目前只有日志。

## 6.110 `ai_proxy` 字段、校验与由 `base_url` 编译出的回源池(AI 代理第 2 步)

**代码**(`src/aiproxy.rs` 新增、`src/config.rs`、`src/main.rs`、`src/dns.rs`、`docs/03`、`conf/full-example.yaml`):
- `LocationConfig` 多一个动作键 `ai_proxy:`(`base_url` / `upstream_api_key_env` / `client_api_key_env`)。它和 `upstream`/`return`/`root`|`alias` 是同一个位置上的四种动作,`validate` 与 `validate_features` 两处都按四者互斥处理。
- `base_url` 严格解析(`aiproxy::parse_base_url`):只收绝对 `http(s)://host[:port][/path]`;拒 userinfo(那是凭据)、query/fragment(属于客户端请求)、端口 0、**IP 字面量**(证书要按名字校验,按地址写的上游没有名字可校验)、前缀里带空格/控制字符/`%`(这一段拼在客户端路径之前,双重编码会静默换端点)。尾斜杠只算一次,主机转小写复用 `dns::normalize_host`。
- **由构造保证**的几条落在 `synthesize_upstream`:`retries: 0`(一次已计费的请求不能被自动重放)、`verify_cert: true` + SNI 取 `base_url` 主机、无主动健康检查(供应商没有 `/healthz`,探测是在花别人的配额)、`read_timeout` 5 分钟(推理模型能在第一个字节前静默一分钟以上,上游默认 30 s 会误判;location 上写了仍覆盖)。
- `Config::synthesize_ai_upstreams`(排在 `validate()` 之前,因为校验要看「location 指的上游存不存在」)把每个 `ai_proxy` 编译成一个**真的上游组**,名字 `ai#<站点>#<下标>`,并把 `loc.upstream` 指过去。这样回源 TLS、证书、超时、健康状态、`/status`、`orbweb_upstream_*` 全部沿用既有那套,新代码只剩第 3、4 步的两件事。名字由站点名+下标决定 → 同一份配置每次同一个名字,改 `base_url` 主机或挪 location 顺序就换名字,与「新增/改动 `ai_proxy` 要正常重启」(`Pools::prepare` 拒绝新上游名)一致。
- 禁配组合是错误而不是「不建议」:`cache` 与三种压缩会毁掉流式;`rewrite` 会改掉 `ai_proxy` 要映射的那段路径;两个密钥字段只给一个是错误(既不是替换也不是透传);变量名写成 `${FOO}` 是错误(不可能存在的名字等于把替换模式锁死,而运行时报错只说「变量没设置」)。透传模式(两个都不给)是告警:它不限制谁能用。
- **与方案原文的四处偏差**:①缺环境变量在 `check` 是**告警**、在启动(`cmd_run` 走 `Config::ai_key_env_missing`)是**错误** —— 预检不该依赖进程环境,和它不查 DNS 同一条理由;②`base_url` 主机必须写域名;③回源先走 HTTP/1.1(h2 等真机验过再默认开);④回源池 `read_timeout` 取 5 分钟而非继承 30 s。
- 文档:`docs/03` 的 location 表加一行(生效方式写**正常重启**,不沿用「热加载」)、新增 `### locations[].ai_proxy` 小节、warning 全表补三条原文;`conf/full-example.yaml` 加 `full-ai` 站点(`configdocs` 那条「完整实例覆盖字段全表」的单测逼着两边同步)。`docs/14` 顶部状态改成第 1、2 步已落、第 3 步起未落,并写明现在放公网等于把上游密钥敞开。

**验证**:
- macOS:`cargo fmt --check` 干净;`cargo clippy --offline --locked --all-targets --all-features -- -D warnings` 0 lint;`cargo test --offline --locked` **411 passed / 0 failed**(基线 397 + `aiproxy` 8 + `config` 6)。
- Linux 容器:`cargo test --offline --locked --bin orbweb` **414 passed / 0 failed**(基线 400 + 14)。
- 新增测试覆盖:合成出的池指向 `api.example.test:443` 且 `retries == 0`、`verify_cert`、SNI 正确、无主动检查;半套密钥、`${FOO}`、`base_url` 带 query、`ai_proxy` 与 `upstream` 同时写、`cache`+`gzip` 同处 —— 逐个点名;`base_url` 写坏时不多报一条「这个 location 缺动作」;缺环境变量在 `validate()` 是告警且出现在启动拒绝名单里。
- **没跑**:端到端夹具(第 5 步一起写;此刻请求已经会打到 `base_url`,但凭据替换与去前缀映射还没做);部署机真机。

## 6.111 `ai_proxy` 的客户端闸门、凭据替换与去前缀映射(AI 代理第 3、4 步)

**代码**(`src/aiproxy.rs`、`src/proxy.rs`、`src/router.rs`、`src/config.rs`、`src/admin.rs`、`src/main.rs`):
- 闸门落在 `run_gates` 的 limits 之后、basic_auth 旁边(先限流再做密钥比较,不给人拿慢比较当放大面);比较复用 `admin::secret_matches`(常量时间,同一把尺子)。401 用 OpenAI 的 `error` 形状 + `application/json` —— 纯文本会让 SDK 抛「期望 JSON」,把「密钥不对」埋在解析失败底下。为此把 `respond_with` 拆成 `respond_typed`(内容类型说出口),`respond_json` 只是它的一个用法。
- **凭据替换在 `upstream_request_filter`,去前缀映射不在那里**:回源的请求行是从交给上游的那份 `RequestHeader` 建的,在 filter 里改 `session` 的 URI 不影响发出去的请求行 —— 第一版就栽在这上面,上游收到的是 `/openai/chat/completions`。映射落在闸门之后、进入上游之前(和 `rewrite` 同一个位置),并把客户端原路径存进 `ctx.orig_target`,访问日志留客户端那一条而不是上游那一条。
- `AiLocation`(编译进 `SiteTable`)带两把密钥的**值**;`Config` 里始终只有变量名,所以管理口回配置文件原文吐不出密钥。这个类型故意不实现 `Debug`,免得哪天 `Location` 加个 `#[derive(Debug)]` 就把密钥写进日志。
- 替换模式但环境变量在编译时没有值 → 503 + error 日志点名变量名,绝不退化成透传(那等于把「谁都能用」当成配置意图)。`match: regex` 配 `ai_proxy` 是错误:没有可去掉的前缀。
- `base_url` 的解析结果存进配置项(`#[serde(skip)] endpoint`),编译 location 时复用,不在两处各写一遍同一段语法。

**验证**:
- macOS:`fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 0 lint、`cargo test --offline --locked` **416 passed / 0 failed**;Linux 容器 `cargo test --offline --locked --bin orbweb` **419 passed / 0 failed**。
- 容器端到端(数字都来自实际输出):无 `Authorization` 与错密钥都是 `401` + `application/json` + `code":"invalid_api_key"`;**上游侧记录文件不存在**,被拒的请求一个字节都没打出去;对密钥时上游收到 `Bearer sk-upstream-secret-1234`(网关的上游密钥,不是客户端的)与 `/v1/chat/completions?x=1`(去前缀 + query 保留);SSE `starttransfer=0.001 s` 而 `total=2.004 s`(第一个事件 1 ms 内到、第二个 2 s 后到 → 没有整包缓冲);透传模式上游收到 `Bearer sk-from-client`;`orbweb_upstream_attempts_total{upstream="ai#ai#0"} 2` 正好等于到达上游的两个请求,502 那条日志里 `retry: false, tries: 1`;对两个密钥值 `grep -c` 日志 = `0`。
- 夹具踩到的真实行为:`localhost` 解析出两个地址、`::1` 排序在前,上游只绑 v4 就 `ConnectRefused` —— 域名后端的双栈就是这个语义(两个地址两个后端),夹具改成双栈监听。
- **没跑**:静默到 `read_timeout`、途中断流、客户端取消三种失败路径(第 5 步);管理口/UI 对这个内部上游名的展示(第 6 步);部署机真机。

## 6.112 AI 代理第 5 步:失败路径实测(静默超时 / 途中断流 / 客户端取消)

**没有改代码** —— 这一笔是把第 3、4 步的失败路径跑实,并把测出来的行为写进文档(`docs/03` 的 `ai_proxy` 行为清单加两条、`docs/14` 加「第 5 步的落地进度」)。夹具在容器 `/work/aifail.sh`、`/work/abprobe2.sh`(本机副本 `tmp/aifail.sh`、`tmp/abprobe2.sh`,`tmp/` 不入库)。

**实测**(上游是夹具自己写的流式服务,`location` 上写 `read_timeout: 2s`):
- 上游接了连接却静默 → 客户端 2.02 s 后拿到 `504` 空体;日志 `err="Upstream ReadTimedout … while reading response headers"`,`rt=2.009 ut=2.008 attempts=1`。顺带证明合成池的 5 分钟只是默认值,location 写了就覆盖。
- 流式途中上游掐断(不写结束块)→ 客户端 0.33 s 后看到连接结束,只拿到上游真发过的那 13 字节(`curl` 报 18);网关侧 `Upstream ConnectionClosed … prematurely closed without the termination chunk, read 13 bytes, status: 502, tries: 1, retry: false`,访问日志状态仍是已经写出去的 `200 13`,`err=` 里是真实原因 —— 没有伪造成功结尾,也没有在半个流后面接 JSON 错误体。
- 客户端提前取消(`curl --max-time 1`)→ 取消前收到 30 字节,访问日志一条,`attempts` 只 +1,进程存活,下一个请求 200。
- 总账:到达上游 5 条请求,`orbweb_upstream_attempts_total{upstream="ai#ai#0"} = 5`,整轮 `retry: true` 出现 0 次;静默超时之后同一站点立刻 200,一次超时没把后端判死。

**夹具的坑(要记,因为脚本本身不入库)**:第一版用 `self.connection.close()` 掐断上游,python 的 `makefile` 还拽着 fd,FIN 没发出去 —— 直连 curl 也挂满超时,于是「网关 20 秒才发现」被当成网关的毛病。加一次直连对照(0.32 s)之后才定位到夹具,改成让 `finish()` 关连接,经过网关 0.33 s,两边一致。教训:测「对端掐断」必须拿直连对照。

**已知粗糙处**(写进文档而不是偷偷修):上游静默到 `read_timeout` 给的是空体 504。响应还没开始,补 OpenAI 形状的错误体是允许的,但要做就得新写 `fail_to_upstream`,而重试判定已经住在 `error_while_proxy` 里 —— 同一件事不该两处口径,等有真需求再一起收。

**没跑**:部署机真机(本轮全部在容器里);第 6 步的管理口与 UI、第 7 步的仓库内夹具。

## 6.113 AI 代理第 6 步:站点表单与「新建站点」加第四个「回什么」——AI 网关

**代码**(`web/src/siteForm.ts`、`web/src/newSite.ts`、`web/src/components/{AiProxyFields.tsx,SiteFormModal.tsx,NewSiteModal.tsx}`、两份测试):
- `Serves` 扩成 `"upstream" | "root" | "ai" | "none"`;`AiShape{baseUrl,upstreamKeyEnv,clientKeyEnv}` 是 `ai_proxy:` 那块在表单里的样子,读(`readSiteForm`)、写(`renderServes`/`renderAi`)、删(`servesLines` 现在连 `ai_proxy:` 的子行一起认)三处一起改,所以从「AI 网关」切走时整块会掉,不会留下「后端 + 网关」这种配置错误。
- 三个输入框抽成 `AiProxyFields`,新建与编辑两处共用 —— 写进文件的块因此只有一种形状、一种键序。表单里只有**环境变量名**,没有密钥。
- `NewSiteModal` 原来自己抄了一份 `type Serves`(少一个值就编译不过的那种抄法),删掉,改从 `siteForm` 导入。
- 管理口不用改:`/readyz/details`、`/sites`、`/status` 本来就把合成池 `ai#<站点>#<下标>` 当普通上游报(实测 `{"name":"ai#ai-gw#0","healthy":true}`)。

**踩到两处**:
1. 「什么都没改」被判成要重写。第一版用 `JSON.stringify` 比 `ai_proxy` 整块,而 antd 表单字段的键序是**渲染顺序**,与文件里的键序不必一致 —— 于是打开编辑弹窗就出现「将写回这几行」。改成三个键逐个比(`sameAi`),并把输入框顺序对齐文件里的键序。单测里补一条「键序不同也算没改过」,这是浏览器里看出来的,单测原先的形状恰好躲过了它。
2. 校验把 `base_url` 的域名报成 `invalid socket addr`(见 6.114),写不进去。

**验证**(开发机 macOS,起真 orbweb + vite,浏览器实测):
- `pnpm test` **253 passed / 19 文件**(基线 245,+8)、`pnpm lint`(oxlint)0 问题、`pnpm build` ✓。
- 编辑弹窗:第四个选项「AI 网关」选中,三个框从文件里回填,按钮是「没有改动」(改之前它一直亮着「将写回」);改客户端环境变量名 → 预览只有 `ai_proxy:` 那三行(`read_timeout: 5m` 原样)→ 确认写回 → 盘上文件确实是 `client_api_key_env: "AI_CLIENT_KEY_V2"` 且 `read_timeout` 没掉,`/readyz/details` 里站点仍 healthy。
- 向导:选「AI 网关」后预览就是 `ai_proxy:` 整块(base_url + 两个环境变量名),没给的环境变量名不写那一行。
- **没跑**:部署机真机;向导的「校验并创建」真提交(预览已核对,提交会往临时配置里塞站点,没必要)。

## 6.114 修回归:`validate_candidate` 把域名后端判成非法地址(6.109 留下的)

**症状**:管理口一切写入(`POST /check`、`/check/site`、`PUT /config`、`PUT /sites/{name}`)对含域名后端的配置报
`upstream \`ai#ai-gw#0\`: gw.example.com:443: InternalError context: invalid socket addr`。`orbweb check` 命令行却是通过的 —— 两条路径不同:`check` 不建池,管理口走 `check_candidate` → `pool::validate_candidate`。

**根因**(`src/pool.rs:963`):`validate_candidate` 直接 `Backend::new_with_weight(server.addr(), …)`,而 `server.addr()` 是**配置里写的那个地址**;域名不是合法 `SocketAddr` 字面量,pingora 报的是「invalid socket addr」,和真实原因(这是个域名)毫不相干。`expand_servers` 的注释早就写着「绝不允许把主机名交给 `Backend::new_with_weight`(它下面就是 `to_socket_addrs().unwrap())」—— 6.109 之前后端一律是数字地址,这条不变式没人踩;6.109 允许写域名之后就漏了,`ai_proxy` 合成的池主机永远是域名,于是每一次写入都被判成配置无效。结构性改动的 reload 走同一处(`reload.rs:1901`),所以含域名后端的配置在那条路上也过不去。

**修法**:`validate_candidate` 先 `dns::parse_server_addr`(不查 DNS,只判形状),数字地址才建 `Backend`,域名直接放过 —— 解析在建池与发布时做,那里解不开会拒绝这次 reload 并点名后端,和 `orbweb check` 是同一口径。权重不在这里查(`Config::validate` 已管 1..=1000)。

**验证**:新增 `pool::tests::validate_candidate_takes_name_based_backends`(域名 + 数字都 `Ok`,带 scheme 的形状错误仍报);macOS `fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 0 lint、`cargo test --offline --locked` **417 passed / 0 failed**(416 + 1)。端到端:重编后 `POST /check/site`(ai 站点,`gw.example.com` 解析不了)→ `{"ok":true}`;`POST /check`(整份配置 + 一个域名后端 `gw.example.com:443`)→ `{"ok":true}`;浏览器里保存那次改动随之成功。**没跑**:容器与部署机(改动只在 `validate_candidate` 一处,无平台相关代码)。

## 6.115 AI 代理第 7 步:端到端夹具 `tmp/ai_check.sh` 与文档收尾

**没有改代码**。新增 `tmp/ai_check.sh`(31 项断言;`tmp/` 整目录 gitignore,夹具不入库,数字记在这里),文档收尾:`docs/04` 加「AI API 代理(`ai_proxy`)」一节、`docs/06` 的夹具清单与表格各加一行、`docs/10` 说明合成池在指标里的名字与「不带主动健康检查」这件事、`docs/14` 状态改成「已实现」。

**夹具跑出来的数字**:macOS(debug 二进制)**31 ok / 0 bad**,Linux 容器(release)**31 ok / 0 bad**(约 20 秒)。断言的是:无/错 `Authorization` 都是 401 + `application/json` + `code":"invalid_api_key"`;被拒的请求上游零请求;上游收到的是网关的凭据、客户端那一份没被转上去;路径 `/v1/chat/completions?x=1`(去前缀、query 原样、不叠成 `/v1/v1`);SSE 第一个字节 < 0.5 s 而整条流跑满上游节奏、两个事件都到;透传站点上游收到客户端那一份;静默到 `read_timeout` 回 504 且只尝试一次、之后同一站点立刻 200;断流回的是已经写出去的 200、客户端只拿到上游真发过的那 13 字节、不伪造 `[DONE]` 也不接 JSON 错误体、日志里有 `prematurely closed without the termination chunk`;客户端取消后进程存活、下一个请求 200;`orbweb_upstream_attempts_total` 两个合成池相加 == 到达上游的 8 条请求、整轮 `retry: true` 出现 0 次;日志里 grep 两把密钥 = 0;`/readyz/details` 里出现 `ai#ai#0`。

**夹具踩到的三个坑**(脚本不入库,教训只能记在 WORKLOG 与 `docs/14`):`localhost` 双地址且 `::1` 排序在前(上游要双栈);python 的 `makefile` 拽着 fd,`connection.close()` 发不出 FIN(要拿直连对照才知道是夹具);SSE 事件间隔必须明显小于 location 的 `read_timeout`,否则量到的是超时而不是缓冲。

**没跑**:部署机真机;回源走 HTTP/2(合成池固定 h1,等真机验过再默认打开)。

## 6.116 域名后端的三条指标(补 AI 代理第 1 步留下的缺口)

**代码**(`src/pool.rs`、`src/metrics.rs`):第 1 步只给了日志 —— 解析失败先 warn、超过 180 s 按窗口升 error,但「这一小时失败了几次」「现在用的地址多久了」日志答不了。补三条按 `upstream` 分的指标:`orbweb_dns_backend_addresses`(在用的地址数)、`orbweb_dns_address_age_seconds`(距上一次成功解析的秒数)、`orbweb_dns_failures_total`(每 60 s 一拍重新解析时失败的次数)。

- 失败计数加在 `report_dns_failure` 里,也就是写告警日志那一处 —— 日志与曲线必须说同一件事,否则「日志刷了一屏而曲线不动」这种分歧只能靠人去对日志。
- 只报**有域名后端**的池:纯数字的池没有可解析的东西,报一条 0 只是给告警添噪。视图 `Pools::dns_status()` 与 `status()` 同形(有 runtime 快照就读快照,否则读本地 group)。
- 配置里写了几个域名一度也做成了字段,但没人读它 —— 由配置决定、几乎不变,不值得占一条曲线,删掉;「有没有域名」只当筛子用。
- `ai_proxy` 合成的池主机永远是域名,所以它天生就在这三条里(`upstream="ai#<站点>#<下标>"`),不需要为它单开东西。

**验证**:macOS `fmt --check` 干净、`clippy --all-targets --all-features -D warnings` 0 warning、`cargo test --offline --locked` **418 passed / 0 failed**;Linux 容器 `cargo test --bin orbweb -- --test-threads=1` **421 passed / 0 failed**。新增单测 `pool::tests::dns_status_reports_only_name_based_pools`:纯数字的池不进这三条;调用一次 `report_dns_failure` 之后 `failures` 变成 1,地址年龄仍从上一次成功解析算起。端到端:`tmp/ai_check.sh` 加三条断言(三条指标都带 `upstream="ai#ai#0"` 出现、失败计数为 0),macOS(debug)与容器(release)各 **34 ok / 0 bad**。

**没跑**:解析失败计数在真机上的增长曲线(刷新节拍 60 s,夹具不等到那一拍;计数本身由单测钉住);部署机真机。

## 6.117 基准的 h2 四格补跑成;顺带拿到 P1 修复后的 ab 对照

容器(`linux/arm64`,10 核,`THREADS=8` 按监听口对齐,`h2load -n 20000 -c 50 -t 8`,三轮中位)。h2 与 h1 用**同一个生成器**打同一批 TLS 口(`h2load` 与 `h2load --h1`),所以 h2 与 h1 的差里不夹着压测器;这一张表的 h1 行不是上面 ab 那张表的 h1 行(口径见 `AGENTS.md` 第 6 条)。

| 服务 | 格 | 协议 | RPS | min ms | mean ms | max ms | 失败 | RSS MiB | 线程 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| nginx | 静态 | h2 | 180 172 | 0.022 | 0.170 | 9.680 | 0 | 80.6 | 9 |
| orbweb | 静态 | h2 | 90 188 | 0.057 | 0.435 | 9.740 | 0 | 66.2 | 40 |
| nginx | 静态 | h1 | 179 527 | 0.023 | 0.185 | 9.120 | 0 | 80.6 | 9 |
| orbweb | 静态 | h1 | 100 538 | 0.048 | 0.429 | 13.450 | 0 | 68.5 | 48 |
| nginx | 反代 | h2 | 111 201 | 0.049 | 0.339 | 7.920 | 0 | 80.6 | 9 |
| orbweb | 反代 | h2 | 62 387 | 0.113 | 0.672 | 17.980 | 0 | 87.9 | 24 |
| nginx | 反代 | h1 | 123 703 | 0.043 | 0.323 | 9.780 | 0 | 80.6 | 9 |
| orbweb | 反代 | h1 | 66 864 | 0.088 | 0.650 | 13.800 | 0 | 77.5 | 24 |

**怎么读**:①这一轮机器不忙 —— 同机 nginx 静态 h1 是 179 527,回到历史的 170–185k 区间(6.104 那一轮因为与评审并行,nginx 只有 118k),所以这八格可以和历史比。②**orbweb 的 h2 比 h1 慢**:静态 −10.3%(90 188 vs 100 538)、反代 −6.7%(62 387 vs 66 864);nginx 反过来在静态上 h2≈h1(+0.4%),但反代那格 h2 掉了 10.1%。也就是说 h2 的帧开销两家都付,只是付在不同格上。③对 nginx 的比值:静态 h2 0.50、静态 h1 0.56、反代 h2 0.56、反代 h1 0.54 —— 换协议不改变差距的量级。④h2 的 max ms 都很难看(7.9–18.0 ms)而 mean 只有 0.17–0.67 ms:50 条连接跑 2 万请求,尾部是队头阻塞的形状,不是稳态延迟。

**顺带**:这一轮把整张 ab 表也跑完了(夹具的 `JOBS=` 空值等于没设,回落到默认全套)。每个格只留末轮原始输出(夹具每轮覆写同一个 `.ab`),所以下面是**末轮**数字,不是三轮中位 —— 但它是 P1 修完之后第一次干净重测:

| 格 | nginx | orbweb | 差 | 上一轮(6.104,并行污染) |
| --- | --- | --- | --- | --- |
| 静态 新建连接 | 33 923 | 39 352 | **+16.0%** | 34 870 / 29 122(−16.5%) |
| 静态 keepalive | 117 531 | 108 490 | −7.7% | 117 948 / 25 760(**−78.2%**) |
| 带日志 新建连接 | 33 991 | 39 224 | +15.4% | 35 093 / 35 562(+1.3%) |
| 带日志 keepalive | 113 095 | 109 523 | −3.2% | 117 783 / 31 705(−73.1%) |
| 内存缓存 新建连接 | 34 086 | 33 520 | −1.7% | 34 969 / 34 313(−1.9%) |
| 内存缓存 keepalive | 119 880 | 43 421 | **−63.8%** | 111 353 / 44 428(−60.1%) |
| 反代 新建连接 | 29 990 | 38 670 | **+28.9%** | 30 663 / 38 067(+24.1%) |
| 反代 keepalive | 110 299 | 85 338 | −22.6% | 107 705 / 85 170(−20.9%) |
| `file_cache` 静态(只有 orbweb) | — | 39 592 / 107 898 | — | — / 25 168 |
| 磁盘缓存(只有 orbweb) | — | 38 169 / 47 726 | — | — / 45 955 |

静态与带日志两格的塌陷没了(−78.2% → −7.7%、−73.1% → −3.2%),剩下最差的格是**内存缓存 keepalive −63.8%**,与历史 −60.1% 同量级 —— 那是缓存读路径自己的形状,不是 6.104 那个静态塌陷的余波。

**h2 四格为什么以前跑不起来**:`h2load` 在容器里补装(`apt-get install -y nghttp2-client`,Debian 的包名是 `nghttp2-client`,没有 `nghttp2-utils`);剩下那条门槛是**证书键的路径** —— 夹具按仓库相对路径 `conf/certs/example.{crt,key}` 找,而它要在 `/work` 下跑(nginx 的 `-c` 与 `root` 都要绝对路径),于是 `[ -r "$CERT" ]` 永远不成立。跑法是把两个路径给成绝对:

```sh
docker exec <容器名> bash -c 'cd /work && BIN=/target-linux/release/orbweb RUN=/work/bench \
  CERT=/src/conf/certs/example.crt KEY=/src/conf/certs/example.key bash /src/tmp/bench_linux.sh'
```

`JOBS` 想只跑一格要写成 `JOBS=logged` 之类,**留空等于没设**(回落到默认全套)。

**与 `ai_proxy` 的关系**:这四格量的是通用反代路径。`ai_proxy` 由 `base_url` 编译出的合成池现在**固定 h1**(`docs/14` 的口径:真机验过再默认打开),所以 h2 的数字不能当成 ai 网关回源的数字读。

**真机这一项仍然阻塞,两条**:①部署机上跑的是旧 schema 的构建 —— 拿一份只含 `ai_proxy` 的临时配置在它上面 `orbweb check`,报的是 `listen[0]: invalid type: string, expected struct ListenConfig`,连 `listen` 的字符串形状都不认,更不含 `ai_proxy`;那台机器上没有 cargo/rustc,要真机验这个特性得先送一个 x86_64 的新二进制过去,那是**部署**动作,等点头。②x86 测试机现在进不去:`ssh` 在 `kex_exchange_identification` 阶段被对端关掉连接(banner 都没交换完),不是认证失败,像被 sshd 的连接限制或封禁策略挡了。

顺带记一条有用的事实:`tmp/ai_check.sh` 的端口是**临时随机挑的空闲口**(python 先 bind 再释放),所以它可以在跑着生产的机器上跑而不撞生产监听的口 —— 一旦有新二进制,真机验证不需要改生产配置。

## 6.118 域名后端三条指标跑通之后的两处口径核对

**没有改代码**,这一节记三件核实过的事实。

**① 上游失败给客户端的是空体,这是全项目一致的口径,不是 `ai_proxy` 的漏洞**:`src/proxy.rs:2044 respond_error` 写的是 `write_error_response(header, Bytes::new())` —— orbweb 自己生成的每个错误响应都是 pingora 的信封加空体(6.112 量到的静默超时那个空体 504 就是它)。所以「给 ai 站点的 504 补一个 OpenAI 形状的 `error` 体」是一项**新增功能**,不是补漏:它要在 `fail_to_upstream` 里另写一份答复,而重试判定住在 `error_while_proxy`(`src/proxy.rs:1461`),同一件事两处口径。按现况留着,`docs/14` 已写明。

**② 容器里的并行抖动这一轮复现不出来**:`cache::disk::tests::a_revalidation_rewrites_the_frame_and_keeps_the_body` 与 `onexit::tests` 那两条,连跑 **15 遍并行 `cargo test --bin orbweb` 全绿**(421 passed × 15,每遍 2.5 s)。结合 6.104 那轮「与评审子代理并行、绝对值整体偏低」的记录,推断这些抖动与机器负载相关而不是测试自身的时序 —— 只是推断,没有做对照实验(要证它得把负载源固定下来再跑同样 15 遍)。

**③ x86_64 上的真机验证在准备**:部署机没有编译环境、上面的构建又不认新 schema(6.117),所以先用 `--platform linux/amd64` 的容器出一个真正的 x86_64 Linux release 二进制,在它里面跑 `tmp/ai_check.sh` —— 这不是部署机,但它是 x86_64 Linux 上的端到端结果,能替部署机挡掉「平台相关」那一类问题(fd 继承、`SO_REUSEPORT`、定时器粒度)。夹具挑的是临时随机空闲端口,依赖只有 python3 + curl + awk,这个容器里都齐。QEMU 模拟下 C 依赖(zlib-ng 走 cmake/make)很慢,构建仍在跑;跑完的结果补在这一节下面。

**结果**:x86_64 Linux(`--platform linux/amd64` 的容器,release 二进制)`tmp/ai_check.sh` **34 ok / 0 bad**。这是这个特性第一次跑到 x86_64 上 —— 之前只有开发机 macOS(debug)与 aarch64 容器(release)。部署机本身仍然没跑,那需要先送一个新二进制过去(部署动作)。

## 6.119 夹具的 readiness 探针把 502 当成就绪,四条一起改

**没改产品代码**,改的是 `tmp/` 里的夹具(不入库,教训记这里)。触发点是容器里 `tmp/metrics_check.sh` 报了 11 条断言失败,报的内容互相矛盾:后端不健康、`orbweb_requests_total` 计数为 0、缓存族一条都没发布、「后端回来了」也失败。逐条查下去只有一个原因 —— **echo 后端还没起来,orbweb 已经答 502**,而夹具的探针是

```bash
curl -sS -m 2 -H 'Host: one.test' "$BASE/" >/dev/null 2>&1 && break
```

`curl` 对 502 也是退出 0,于是探针在后端缺席的那一刻就放行,后面每一条断言都在对着 502 报错。这不是负载问题也不是产品问题,是夹具的探针问错了问题:它测的是「进程在听」,而断言要的是「这个站在答什么」。

**改法**(四处,`bash -n` 全过):

- `metrics_check.sh`:等到 `/` 真回 **200** 为止(80 × 0.25 s)。`/` 是反代到 `app-a` 的,200 才证明后端起来了。改后容器里 **61 checks passed / 0 failed**(改前同一二进制同一目录 11 条失败)。
- `m2_check.sh`:同样等 `/healthz` 回 200。
- `cache_check.sh` 两处:探针打的是本地答复的 `/local`,只当「进程在听」用,但仍把 `000`(没起来)与 `502`(后端没起来)从「就绪」里排除。
- `watch_check.sh` 两处:同上按状态码分档。
- `ai_check.sh` 原来是启动后 `sleep 3` 就开测 —— 忙机器上不够,而第一条断言报的是 `000`,读起来像网关没起来。改成**等闸门真回 401**(那正是第一条断言要的答复,拿到它说明站点表与网关都装好了)。改后 macOS **34 ok / 0 bad**,还比原来快(12 s)。

**为什么值得改夹具而不是加 sleep**:弱探针会让任何一次负载抖动变成一串互相矛盾的失败,读的人得先把「502 也算 curl 成功」这件事想起来才知道在看什么;按状态码等一次,失败就只剩「真的没起来」这一种解释。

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
