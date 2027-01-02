# 配置全量参考

本文是字段全表:每个字段的类型、默认值、校验与取值范围、生效方式。功能语义(匹配规则、状态码、响应头、日志字段)见 [04-features.md](04-features.md),调优建议与热加载/升级的操作步骤见 [05-operations.md](05-operations.md)。`orbweb check -c <file>` 会做本文「校验」列写到的全部检查,一次列出所有错误再退出 1。

管理页的「配置说明」渲染的是本文的**表格**:`src/configdocs.rs` 把字段表按小节归并后交给页面,
散文与边界讨论不进那一页。那一页上半的短指南是 [17-config-guide.md](17-config-guide.md),
中间的完整实例是 `conf/full-example.yaml`(每个字段一行注释)。

所有字段名、默认值、报错原文都取自 `src/config.rs`(以及 `src/router.rs`、`src/main.rs` 里 `check` 会跑到的那两段),不是从别处推的。

**生效方式只有三种**,判定依据是 `src/reload.rs::structural_parts` 与 `src/pool.rs::Pools::apply` 实际覆盖的字段:

| 标记 | 含义 |
| --- | --- |
| 热加载 | `SIGHUP` / `orbweb reload` / Admin API 换表即生效,存量连接下一个请求就看到新值 |
| 正常重启 | 在结构指纹里,reload 会拒绝并点名是哪几项;需换新进程。可正常重启,也可在 Linux 使用 `--upgrade` 交接(有对端身份风险及迁移兼容边界,见 [05-operations.md](05-operations.md)) |
| 启动 | **不在**结构指纹里,但承载它的服务对象只在启动时建立 —— reload 既不拒绝也不生效,只有新进程会读到它 |

## 文件与 include

一个入口文件(`orbweb.yaml`)+ 若干 fragment(`conf.d/*.yaml`)。每个 YAML 文件的顶层只有五个键(`config.rs::FileConfig`,带 `deny_unknown_fields`),全部可省略,所以 fragment 可以只写 `sites:`:

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `server` | 映射 | `{}`(= 各项默认值) | 只有**入口文件**里的 `server:` 生效;fragment 里写了会 warn `…: \`server\` is only honoured in the entry file, ignored here` 并整块丢弃 | 见 `server:` |
| `include` | 路径列表 | `[]` | 每项必须存在(文件或目录);见下 | 热加载 |
| `listen` | 列表 | `[]` | 全空 → error `no \`listen\` endpoint defined` | 正常重启 |
| `upstreams` | 映射(名字 → 配置) | `{}` | 名字被 `locations[].upstream` 引用 | 见 `upstreams:` |
| `sites` | 列表 | `[]` | 全空 → error `no \`sites\` defined` | 热加载 |

`include` 的规则(`Config::load` + `expand_include`):

- **形态只有「路径列表」一种**。写成标量是解析错误:`orbweb: <file>: include: invalid type: string "conf.d", expected a sequence at line 3 column 10`。
- **没有 glob**。`conf.d/*.yaml` 会被当成一个字面文件名:`orbweb: <file>: include conf.d/*.yaml: No such file or directory (os error 2)`。要通配就写目录。
- 相对路径按**所在文件**的目录解析(不是 CWD),所以 systemd/Docker 从任何工作目录启动都找到同一批文件。绝对路径原样使用。
- 目标是**目录** → 取该目录下的 `*.yaml` 与 `*.yml`,按文件名排序,**不递归**子目录;非 YAML 后缀的文件被忽略。目标是**文件** → 就是它自己。
- fragment 里可以再写 `include:`,递归展开,同样相对它自己解析。
- 合并顺序是 BFS:入口文件先,它 include 的文件按声明顺序追加到队尾,每个文件处理时再把自己的 include 追加到队尾。因此**入口文件自己的 `sites` 排在任何 fragment 之前**,`conf.d/10-a.yaml` 排在 `conf.d/20-b.yaml` 之前(排序决定重复报错点名哪个文件)。
- 每个文件只处理一次,判据是路径本身(`a/./b` 与 `a/b` 视为同一个)。不做 canonicalize:同一个文件经两条不同拼写的路径被 include,会被读两遍,于是它声明的站点/upstream 报重复。
- 读不到、解析失败、include 展开失败 → **立刻返回,不再跑语义校验**(否则每条错误后面还要跟一串 `no \`listen\` endpoint defined` 噪音)。
- `Config::files` 记录贡献过配置的所有文件(入口在前),配置 watcher 轮询的正是这一份清单,没被任何 `include` 引用的文件改了不会触发重载。

重复与冲突(合并阶段,错误都带文件名前缀):

| 情况 | 结果 |
| --- | --- |
| 两个文件声明同一个 `listen.id` | error `<file>: duplicate listen id \`web\``,保留先读到的那个 |
| 两个文件声明同一个 upstream 名 | error `<file>: duplicate upstream \`app\``。与下面两条不同,`BTreeMap::insert` 让**后**读到的那份留在表里 —— 但这是错误,启动照样失败 |
| 两个文件声明同一个站点名 | error `<file>: duplicate site \`app\``,保留先读到的那个 |
| fragment 里写 `server:` | warning,整块忽略 |

`deny_unknown_fields` 的后果:每个配置结构体都拒绝未知键,生产里的拼写错误是启动错误而不是悄悄用默认值。报错形态:

```text
orbweb: conf/orbweb.yaml: unknown field `servr`, expected one of `server`, `include`, `listen`, `upstreams`, `sites`
orbweb: conf/orbweb.yaml: server: unknown field `threds`, expected one of `threads`, `daemon`, `pid_file`, `upgrade_sock`, `mime_types`, `error_log`, `user`, `group`, `grace_period`, `shutdown_drain`, `max_retries`, `upstream_keepalive_pool_size`, `upstream_connect_offload`, `downstream_tls_offload`, `downstream_header_timeout`, `downstream_body_timeout`, `downstream_write_timeout`, `downstream_idle_timeout`, `keepalive_requests`, `keepalive_time`, `watch_config`, `log_flush`, `access_log`, `cache`, `file_cache`, `admin`, `auto_tls`, `trace` at line 2 column 3
orbweb: conf/orbweb.yaml: sites[0].limits: unknown field `rat`, expected one of `rate`, `burst`, `key`, `concurrent`, `status`, `retry_after` at line 4 column 7
```

两个坑:

- 六处 `untagged` enum 里的键错**不点名**拼错的键,只报「不匹配任何变体」:`servers` 的元素(`ServerEntry`)、`return` 的映射(`ReturnRule`)、`rewrite` 的映射(`RewriteRule`)、location 的 `cache` 映射(`LocationCache`)、location 的 `gzip` 映射(`LocationGzip`)、站点 `access_log` 的映射(`AccessLogSetting`)。例:`orbweb: …: sites[0].locations[0]: data did not match any variant of untagged enum LocationCache at line 9 column 9`。这是 `serde` 的限制:untagged 变体上 `deny_unknown_fields` 不生效,所以 `wieght: 5`、`{statuz: 418}`、`{max_tll: 1h}` 都落到这条。
- 路径前缀曾经会指错节点(旧实测:同一文件里 `listen:` 块在前时,`sites[0].limits` 的错被报成 `listen[0]`)。**这一条
  现在不复现了**(2026-12-30 实测:同样的文件报的是 `sites[0].limits: unknown field \`rat\`, expected one of …`)。
  留着它是因为这里曾经真的错过:按 `unknown field \`…\`` 里的键名找,比按路径前缀找可靠。

## `server:`

进程级设置,喂给 pingora 的 `ServerConf`。除 `access_log`/`mime_types` 外全在结构指纹里 —— `cache`、`file_cache`、`auto_tls`、`admin` 都在(`src/reload.rs` 的 `structural_parts`),改它们 reload 会 `409` 并点名是哪一块,生效方式那一列写的「正常重启」就是这个意思。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `threads` | 整数 | `4`(`DEFAULT_THREADS`) | 无上下限校验;超过**这个进程能用到的 CPU 数**会 warn(`available_parallelism` 取亲和性掩码与 cgroup 配额里较小的那个,不是宿主机核数)。含义是**所有 listener 加起来**的预算:写了 `listen[].threads` 的口先从这里扣掉自己的份额,剩下的才按口数摊(`Config::worker_shares`,余数从前几个起每人 +1,每人最少 1),后台服务另各占 1 个。`0` 不报错,运行期按 1 用。为什么别超配额见 [05-operations.md](05-operations.md) 的默认值表 | 正常重启 |
| `daemon` | bool | `false` | 无 | 正常重启 |
| `pid_file` | 路径 | 未配 = `/tmp/orbweb.pid`(`DEFAULT_PID_FILE`) | 无校验;`orbweb reload` 靠它找进程 | 正常重启 |
| `upgrade_sock` | 路径 | 未配 = `/tmp/orbweb.sock`(`DEFAULT_UPGRADE_SOCK`) | Linux 监听 fd 交接使用;新旧进程须看到同一路径。两端都要求对端与自己同账号(或 root,`SO_PEERCRED`),接收口 `0600`;父目录任何账号可写时 `check` 与启动各警告一次 | 正常重启 |
| `mime_types` | 路径 | 未配 = `/etc/orbweb/mime.types`(`DEFAULT_MIME_TYPES`) | 那个文件**不存在**时安静地用编进二进制的同一份(`conf/mime.types`,127 个扩展名),所以容器与开发机上什么都不用配;**自己指的路径**不存在 → error(写了路径却读了另一张表,就是「写了没生效」);读得到但解析不过 → error 并点名行号;空串 = 只用编进来的那份。相对路径按入口文件的目录算。格式与三条口径见下面「扩展名 → `Content-Type`」 | 热加载 |
| `error_log` | 路径 | 未配 = stderr | 无校验;只在 `daemon: true` 时被 pingora 读,前景模式会 warn | 正常重启 |
| `user` | 字符串 | 未配 = 不换账号 | 无校验;只在 `daemon: true` 时生效 | 正常重启 |
| `group` | 字符串 | 未配 = 不换组 | 同上 | 正常重启 |
| `grace_period` | 时长 | `15s` | 无上下限校验。**等有界在途请求的上限**:在途计数归零就提前结束,不等满;`101` 隧道与 `text/event-stream` 不计入计数(它们不会自己结束)。`0` 合法 = 不等在途。systemd 的 `TimeoutStopSec` 必须明显大于它 | 正常重启 |
| `shutdown_drain` | 时长 | `2s` | 停机时**系统侧收尾**的预算:退出排空(访问日志队列把字节交给内核、审计落盘)的最长时间,pingora 拆每个 runtime 的等待也是它(pingora 原默认 5s,现在跟着这个键走)。与在途请求无关 —— 实测空闲停机整段只要 0.06s。`0` 合法,但缓冲里没落盘的访问行可能丢 | 正常重启 |
| `max_retries` | 整数 | `3` | **含第一次尝试**,`>= 1`;`0` → error。upstream 的 `retries + 1` 超过它会 warn | 正常重启 |
| `upstream_keepalive_pool_size` | 整数 | `128` | 无校验。pingora 0.9 起所有线程共用**一个全局 LRU**,容量是 `这个值 × server.threads`(`pingora-core/src/connectors/mod.rs` 里 `saturating_mul(threads)`),所以 128 配 4 线程是**总共 512 条**,不是每线程 512 条 | 正常重启 |
| `upstream_connect_offload` | 映射 `{pools, threads}` | 未配 = 关 | 两个都得 `>= 1`,否则 error —— pingora 任一半为 0 就整段不启用。把**回源建连**(TCP,以及 `upstreams.*.tls` 那半的 TLS 握手)从 worker 线程摘到专用线程池,总线程数 `pools × threads` | 正常重启 |
| `downstream_tls_offload` | 映射 `{pools, threads}` | 未配 = 关 | 同上。摘的是**下行 TLS 握手**:pingora 只在调用 `set_offload_threadpool_from_server_conf` 时才认这对值,orbweb 建 TLS listener 时逐口调用它 | 正常重启 |
| `downstream_header_timeout` | 时长 | `30s` | 非零;下游 TLS 握手、HTTP/1 请求头、HTTP/2 连接前言及 HEADERS/CONTINUATION 的绝对期限 | 正常重启 |
| `downstream_body_timeout` | 时长 | `60s` | 非零;请求体读取无进展期限,应用背压暂停读取期间不计时 | 正常重启 |
| `downstream_write_timeout` | 时长 | `60s` | 非零;下游写无进展期限,包括 HTTP/2 共享连接的 socket 写入 | 正常重启 |
| `downstream_idle_timeout` | 时长 | `60s` | 非零;下游空闲连接期限,与请求头期限分开 | 正常重启 |
| `max_request_header_size` | 字节数 | `1m` | 写法同 `parse_byte_size`(`16k`、`1m`);`< 1024` 或 `> 8m` → error。请求头块(请求行 + 每个 `Name: value` + 收尾空行)超过它就在边缘回 **`431`** 并留访问行,**不转发**给源站。解析器自己还留 64 KiB 护栏:超过护栏的那一发由 pingora 挡下(h1 → `400`,h2 → 流复位),那时还没有请求可记,所以**没有访问行**。h2 侧数的是解码后的头列表,不含 HPACK 压缩 | 正常重启 |
| `max_request_headers` | 整数 | `256` | `1..=4096`,越界 → error。一个请求最多带多少个**头字段**(`Host:` 算一个,同名重复各算一个),超过就在边缘回 **`431`** 并留访问行,**不转发**。默认 256 就是 vendored 解析器的槽位数(实测 256 个字段解析得出、257 个解析不出),所以不写等于不改边界,改的只是**由谁答**。解析器另留 64 格护栏(`HEADER_COUNT_HEADROOM`),超出护栏的那一发由 pingora 挡下(`400`)且**没有访问行**。h2 也走这一条:协议层限的是解码后的字节数,不限字段个数。拒绝那一发的访问行落在**全局** `access.log`(`site=- location=- upstream=- attempts=0`),站点自己的 `access_log.file` 里没有它 —— 拒发生在选站之前 | 正常重启 |
| `h2_max_concurrent_streams` | 整数 | `100` | `1..=4096`,越界 → error。一条 h2 连接同时能开多少条流(就是广播出去的 `SETTINGS_MAX_CONCURRENT_STREAMS`)。默认 100 是 pingora 现在广播的数(`vendor/pingora-core/src/protocols/http/v2/server.rs:58`),**不写等于线上行为一字不改**。这一格是**头内存**的口径而不是吞吐: h2 的头上限是**按流**算的,所以一条连接能占的头内存 = `max_request_header_size`(+ 解析护栏)× 这个数,而解码后的 map 约是线上字节的 **3.4 倍**(实测:100 条流各带 8 KiB 头 → RSS +4 160 KiB,同样 100 条流只带一个小头 → +1 464 KiB;见 WORKLOG 6.159)。调低是按比例降这条上限,代价是所有 h2 客户端的并发度;调高是内存决定。h1 不需要这一格:一条连接一次只读一份头。`0` 是告诉 h2 客户端「一条流也别开」,直接 error。 | 正常重启 |
| `unknown_host_action` | 枚举 | `default_site` | `default_site` \| `reject` \| `redirect_https`,其它值 → error。**走到这一档的条件只有一个:按 host 在本监听口选不中站点**(与路径无关 —— 站点一旦选定就不会再落回兜底,见 [04-features.md](04-features.md)「域名分配」)。`default_site`:交给本口的 `default_site` 兜底站点,本口没配兜底就边缘回 404(即本键出现之前的行为)。`reject`:不让已配置的名字落进兜底 —— 直接在边缘回 404,正文点名客户端自己送的那个串(`no site serves host=…`),访问行 `site=-`。`redirect_https`:这个名字在本服务的**其它**监听口上被认领过、**且那些口全是 TLS** 时回 `301 https://$host$request_uri`;别的情况(在明文口上也服务、根本没被认领、请求本来就在 TLS 上)一律退回 `default_site`,因为往一个不会答的地方重定向会绕圈。正则 `server_names` 也算认领 | 热加载 |
| `keepalive_requests` | 整数 | `1000` | 无校验;`0` = 不限(pingora 自己的默认)。数的是**下游**一条连接总共服务多少个请求,与 nginx 的 `keepalive_requests` 同义:第 N 个响应带 `Connection: close`。为什么要封顶见 [11-roadmap.md](11-roadmap.md) 的「下游空闲连接不超时」 | 正常重启 |
| `keepalive_time` | 时长 | `1h` | 无校验;`0` = 不限。一条**下游**连接的总寿命,从 `accept()` 算起:跨过这条线的请求正常答完,响应带 `Connection: close`,连接随后收尾 —— 与 nginx 的 `keepalive_time` 同义,也是它的默认值。判的是年龄而不是空闲:一条连接安静坐了一小时再来一个请求,那个请求就是最后一个。只有 HTTP/1 生效(HTTP/2 那边 pingora 没有 GOAWAY 的入口,`set_keepalive` 是空操作)。为什么要封顶见 [11-roadmap.md](11-roadmap.md) 的「下游空闲连接不超时」 | 正常重启 |
| `watch_config` | 时长 | 未配 = 关 | `>= 250ms`,否则 error | 正常重启 |
| `log_flush` | 时长 | 未配 = `1s` | 无上下限校验。写线程空闲时的唤醒节拍(`recv_timeout` 的时长)—— **不是**缓冲的最大滞留时间,也**不是** nginx `buffer=… flush=…` 那个语义:队列每排空一次就无条件落盘一次,`tail -f` 不等它。写线程随服务构建启动,改动要 正常重启 | 正常重启 |
| `access_log` | 映射 | 见下 | 见下 | **热加载** |
| `cache` | 映射 | `max_bytes: 256m` / `max_object_size: 4m` / `dir: ""` | 见 `server.cache` | 正常重启 |
| `file_cache` | 字节数 | 未写 = 关 | 写法同 `parse_byte_size`(`8m`、`64k`);`0` 与不写一样。写了它,静态路径多一张表:一次就读得完的小文件,整份字节连 metadata 一起记住 1 秒,窗口之内那个请求**一个文件系统调用都不做**。代价是被就地改写的文件最多旧 1 秒,`ETag`/`Last-Modified` 与字节一起旧(不会一半新一半旧);装不进预算先扔过期的,还是装不下就整表重开。nginx 的同类 `open_file_cache` 存描述符与 stat、默认 60s,同样不写指令就没有。它随服务一次性分配,所以 reload 日志里也打一条 `file cache: N of M bytes held`。静态那一格每请求 CPU 从这里少 3.5–5.5 µs(见 [WORKLOG.md](../WORKLOG.md) 的 6.18) | 正常重启 |
| `admin` | 映射 | 未配 = 完全不开 | 见 `server.admin` | 正常重启 |
| `auto_tls` | 映射 | 未配 = 不自动签发 | 见 `server.auto_tls` | 正常重启 |
| `trace` | 映射 | 未配 = 完全不追 | 见 `server.trace`;开了就起一条导出线程 | 正常重启 |

### `server.trace`

分布式追踪(OTLP/HTTP)。整段不写就是**完全不追**:连 trace id 都不生成,客户端带来的 `traceparent`
原样转给后端。采样口径、脱敏的界线、为什么只支持 `http://` 都在 [21-tracing.md](21-tracing.md)。

| 键 | 类型 | 默认 | 取值与校验 | 生效方式 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `false` | 关掉时下面全部不校验(空 endpoint 配 `enabled: false` 是正常状态) | 正常重启 |
| `endpoint` | 字符串 | 空 | `enabled: true` 时必须是 `http://host[:port][/path]`;**`https://` 直接 error**(导出线程不养第二套证书与信任链,要 TLS 由本地 collector 终结);缺主机名、端口不是数、IPv6 少 `]` 都 error;不写路径按 `/v1/traces` | 正常重启 |
| `sample_ratio` | 数 | `0.1` | 0..=1,超出 error。判据是 trace id 本身,所以同一条追踪每一跳答案一致;**上游带来的采样决定优先**,本机比例只裁那些没 parent 的 | 正常重启 |
| `sample_errors` | bool | `true` | 回 5xx 一律导出,哪怕没采中。代价:图上只有出错那一跳,不是半条追踪 | 正常重启 |
| `service_name` | 字符串 | `orbweb` | 进 OTLP `resource` 的 `service.name`;空白 error(所有 span 会共用一个空白服务名) | 正常重启 |
| `queue_size` | 数 | `8192` | 请求路径与导出线程之间的**有界**队列(条数);`< 16` error。满了就丢并计数 `orbweb_trace_dropped_total`,永不阻塞请求 | 正常重启 |
| `batch_size` | 数 | `128` | 一次 POST 的 span 条数上限;`0` 或 `> 4096` error | 正常重启 |
| `batch_max_bytes` | 字节数 | `768k`(`786432`) | 一次 POST 的**字节**上限,`< 4096` error。攒够条数但编码后超过它就拆成几段发 —— 接收端几乎都有请求体上限(nginx 反代 OTLP 时 `client_max_body_size` 默认 1 MiB),只按条数封顶会让每一批都吃 413 | 正常重启 |
| `flush_interval` | 时长 | `1s` | 攒不满也在这个点发一次;`0` error(导出线程空转) | 正常重启 |
| `timeout` | 时长 | `2s` | 一次导出的连接 + 读写超时;`0` error(一条也发不出去)。超时就丢这一批并计数,不重试 | 正常重启 |
| `headers` | 映射 | 空 | 额外请求头(collector 要 token 时用)。头名不合法 error;值为空或含 CR/LF error —— 一个换行就是往 collector 的请求里塞一行 | 正常重启 |

:::note 开了追踪,改了 `server.trace` 里的任何一项都要正常重启
它 owning 一条导出线程,与 `server.auto_tls`、`server.admin` 同侧:`src/reload.rs` 的
`structural_parts` 里点名拒绝 reload。改采样比例也是重启,不是热加载。
:::

### 扩展名 → `Content-Type`

静态响应的类型不看文件内容,只看**扩展名**,而那张表是一个可以拿在手里改的文件:默认 `/etc/orbweb/mime.types`,格式与 nginx 的 `/etc/nginx/mime.types` 一致(一行一个类型,后面跟它的所有扩展名,分号结束;`types { }` 外壳、`#` 注释、`.css` 与 `css` 等价、大小写不敏感都认),所以那份文件可以直接抄过来。仓库里 [`conf/mime.types`](../conf/mime.types) 就是编进二进制的那一份,部署时抄到默认路径即可;改完 `orbweb reload`(或 SIGHUP)就换表。三条口径(第一条与 nginx 相同,后两条是这里独有的):

- 表里没有的扩展名(以及没有扩展名的文件)发 `text/plain`,与 nginx `default_type` 的默认值一致 —— 同一份静态目录在两边发出来的头一样。代价也一样:浏览器会把不认识的字节**当纯文本显示**而不是下载,要那个 location 老实点就给它加一条 `response_headers: {X-Content-Type-Options: nosniff}`,要某类文件直接下载就在表里写 `application/octet-stream xxx;`。
- 类型串**原样**进响应头,所以 `text/plain; charset=utf-8 txt;` 直接可用。nginx 把字符集放在另一个指令 `charset` 里(还配 `charset_types` 决定给哪些类型加),这里没有那两个指令。
- 同一个扩展名写两遍,后面那行赢(与 nginx 一致)。

表是配置的一部分:随配置加载解析进内存,跟站点表同一次原子替换,所以一次 reload 里「新的路由」与「新的类型表」是同一瞬间生效的。解析不过(少一个分号也算)是**配置错误**:整次启动或 reload 被拒、报错点名行号,正在用的那张表原样继续服务 —— 一张半截的表意味着全站资源都变成下载,那比启动失败难查。`orbweb check` 打一行 `mime types <路径> (N extension(s))`,说清现在用的是哪一张。完整说明见 [04-features.md](04-features.md) 的「扩展名 → `Content-Type`」。

### `server.access_log`

整块刻意**不在**结构指纹里:它由 `SiteTable::build` 逐站点合并进站点表,所以 reload 就能换 —— 包括换 `file`(日志轮转正是靠这个)。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `true` | 无 | 热加载 |
| `format` | `text` \| `json` | `text` | 只有这两个值;两种格式的字段表见 [04-features.md](04-features.md) | 热加载 |
| `file` | 路径 | 未配 = 走 log target `access`(stderr 或 `error_log`) | 相对路径按所在文件解析;**不校验存在性**,目录不可写要到第一次写入才暴露 | 热加载 |
| `slow` | 时长 | 未配 = 不单独记慢请求 | 无下限校验 | 热加载 |

### `server.auto_tls`

配了它才有 ACME:站点再用自己的 `auto_tls: true` 领证。CA、账户、状态目录都在 `acme` 服务建立时读一次,改它们要 正常重启(指纹项 `server.auto_tls` 会点名拒绝 reload)。字段与语义见 [08-tls-acme.md](08-tls-acme.md)。

| 字段 | 类型 | 默认 | 校验 | 生效 |
| --- | --- | --- | --- | --- |
| `ca` | 字符串 | `letsencrypt` | `letsencrypt` / `letsencrypt-prod` / `letsencrypt-staging` 三个别名,或 `http(s)://` 开头的 ACME 目录 URL;其它 → error | 启动 |
| `contact` | 字符串列表 | `[]` | 每项必须含 `@`,否则 error `contact \`x\` is not an address`;注册时自动补 `mailto:` 前缀 | 启动 |
| `dir` | 路径 | `/var/lib/orbweb/acme` | 非空;启动时 `create_dir_all`,建不出来就直接启动失败(消息里有路径)。里面长 `account.json`、`certs/<domain>/{fullchain,privkey}.pem`(0600)与 `acme.lock` —— 多个进程共用一个目录时,下单前先 `flock` 它,见 [08-tls-acme.md](08-tls-acme.md)「多个实例共用一个状态目录」。锁文件也在启动时打开一次,所以目录只读、或文件系统不认 advisory lock,当场失败并带上路径 | 启动 |
| `renew_before` | 时长 | `30d` | `> 0`;`> 45d` → error(比 CA 签发的 90 天整条生命周期还长,等于每次扫都判定该续,先撞上 CA 的速率限制) | 启动 |
| `ca_root` | 路径 | 未配 = 只信系统根 | `check` 会真读一次,读不到 → error;pebble 或私有 ACME 服务器要配 | 启动 |
| `challenge` | `http01` \| `alpn01` \| `dns01` | `http01` | 只有这三个值。`alpn01` 让 CA 在 443 的 TLS 握手裡读答案(RFC 8737):站点不需要明文口,但签不了 `*.example.com`。`dns01` 用 TXT 记录证明域名是你的:唯一能签 `*.example.com` 的办法,也是主机在 80 端口上打不通时唯一的办法 | 启动 |
| `dns_command` | 路径 | 未配 | `challenge: dns01` 时必填;必须是**绝对路径**(它是被执行的程序,不是被读的文件,不跟着配置文件解析);不存在或不是文件 → error;没有可执行位 → warn。契约见 [08-tls-acme.md](08-tls-acme.md) 的 DNS-01 | 启动 |
| `dns_propagate` | 时长 | `30s` | hook 返回之后再等这么久才让 CA 去查 TXT。`0s` = 信 hook 已经等到记录生效。整个 order 只等一次,不是每个名字等一次 | 启动 |
| `dns_cleanup` | bool | `true` | order 结束(成功或失败)后拿 `ORBWEB_ACME_ACTION=cleanup` 再调一次 hook,把 TXT 记录撤掉 | 启动 |

全局校验另有两条:`server.auto_tls` 配了却没有任何站点 `auto_tls: true` → warn `nothing will be issued`;`contact` 为空不报错,但 Let's Encrypt 到期提醒就没地方发。

`challenge: dns01` 还改掉两条 HTTP-01 的规则:站点**不再需要有明文 listener**(证明在 DNS 里完成,orbweb 不用被 CA 连上),`check` 那条「验证 listener 不在 80」的 warn 也不再说;`*.example.com` 从「直接 error」变成一个普通名字 —— 前提是这个站点确实开了 `auto_tls: true`,通配名本身照旧要过 `server_names` 的通配校验。

`challenge: alpn01` 只改掉一条:站点要的是 **TLS listener**(CA 拨的是 443),只有明文口 → error,那条「验证 listener 不在 80」的 warn 同样不再说。通配名照旧签不出来 —— 握手里的答案是按主机名给的。

`check` 也看 location **之间**的关系,而不只是单条写得对不对 —— 两类「永远走不到」的 location 会 warn:

- 同一条路径被两条前缀类 location 抢(`path` 相同,一条 `prefix` 一条 `prefix_stop`;长度相等时声明靠前的赢)→ 后一条一条请求也接不到,它写的 `prefix_stop` 于是也什么都停不住。`match` 与 `path` 都相同的两条是 error,不会走到这条 warn。
- 某条 `prefix_stop` 是某条 `regex` **唯一可能命中的那些路径**的最长前缀 → 那条正则永远不会被问一句。判据是它的字面前缀(`^/v[0-9]+/` 要求路径以 `/v` 开头)落在那条生效的 `prefix_stop` 之下,且列表里没有更长的前缀能在这段里压过它。

判不出来的一律不报:字面前缀提不出来的正则(`(?i)^/LEGACY`、没有 `^`)、有更长的前缀能压过那条 `prefix_stop` 的,都保持安静 —— 假的「永远不会匹配」比不报更糟。

`check` 也会看一眼磁盘:静态 `root`/`alias` 指向的目录打不开(不存在、是文件、没权限)→ warn `site … location #N: <路径> cannot be read (…) / is not a directory, every request here will 404`;入口文件所在目录写不下去 → warn `cannot be written (…)`,因为热加载要在它旁边写校验用的 probe(内容是整份入口文件,含 admin 密码,所以它以 0600 落盘、校验完立刻删)、`PUT /config` 要写回这里(`server.admin` 没写 `password` 时那一个密码是本次进程生成的,只打在启动日志里、不落盘,与这个目录写不写得上无关,见 [07-admin-api.md](07-admin-api.md));`fallback` 指的那个入口文件不在 → warn `is not a file, every miss here will still 404`(写成一条链时,只有每一环都不在才 warn,句子改成 `no \`fallback\` file exists, …` 并列出缺的是哪几个)。这些都是 warn:部署还没把文件放上来是合法状态,而 error 会挡住 `ExecStartPre`。

两件 `check` 看不出来的事:

- **`dir` 不要求里面的证是 orbweb 自己签的**。`restore()` 只认 `dir/certs/<名字>/{fullchain,privkey}.pem` 这个形态,所以自购证书、从 certbot 迁来的旧证都能拷进去按 SAN 生效(续期责任随之过来;拷副本,别软链接到 certbot 的 `live/`)。上面那条 `nothing will be issued` 的 warn 正是「配了 ACME 但只把 orbweb 当 SNI 选证用」这种用法。
- **`check` 不查 DNS**。`auto_tls: true` 的站点里放一个解析不了的名字(没有 A 记录、或还指着旧机器),`check` 一声不响,要等下单之后被 CA 判 `order never became ready (status Invalid)` —— 而且 order 是原子的,同单里其他名字也一起签不下来。见 [08-tls-acme.md](08-tls-acme.md)。

## `listen:`

一个监听端点;站点用 `listen: [<id>]` 挂上去。结构指纹只含 `(addr, tls, connection_read_buffer, threads)` 加上条目本身的增删 —— 换地址、换证书、换每连接读缓冲、改线程数、增删 listener 要 正常重启,其余字段(如 `real_ip_from`)热加载就生效。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `id` | 字符串 | 必填(缺省空串 → error) | 非空;全局唯一;改 id = 删一个再加一个 | 正常重启 |
| `addr` | `IP:port` | 必填 | 必须能解析成 `SocketAddr`:**数字 IP + 端口**,不接受域名、不接受省略端口、不接受 `unix:`;同一 `addr` 只能有一个 listener | 正常重启 |
| `tls` | 映射 | 未配 = 明文 | 见下 | 正常重启 |
| `tls.cert` | 路径 | 未配 = error | 相对所在文件解析;必须存在;`check` 还会用 `TlsSettings::intermediate` 真解析一次。它只回答**不带 SNI** 的连接和它自己 SAN 里的名字,不再替这个 listener 上任何「名字没有证书」的连接兜底 | 正常重启 |
| `tls.key` | 路径 | 未配 = error | 同上 | 正常重启 |
| `tls.h2` | bool | `true` | 这个 TLS 口在 ALPN 里给不给 `h2`。给了而客户端不接,自己退回 `http/1.1`;关掉就是只报 `http/1.1`。ALPN 在 ClientHello 里就定了,早于按 SNI 找站点,所以它只能是口上的属性:同一个口上所有站点共用一次协商结果,想让某个站点只走 h1 就给它一个自己的 `tls.h2: false` 的口。明文口没有这个键,而且**明文口只讲 h1**:pingora 的 `HttpServerOptions.h2c`(明文上的 h2 prior knowledge)orbweb 没开,实测把 h2 连接前缀发到明文口得到的是 `HTTP/1.1 400 Bad Request`(`tmp/grpc_check.sh` 把这条钉住了)。要在下行讲 h2 就得给这个口配证书。监听口页的「协议」列与「改协议」按钮写的就是它 | 正常重启 |
| `tls.client_ca` | 路径 | 未配 = 没有 | 相对**所在文件**解析(与 `tls.cert` 同一条规则);必须存在,否则 error;不是 PEM 或里面一张证都没有 → error。它是**两个东西**:验客户端证书链用的 trust store(`SSL_CTX_load_verify_locations`),以及 `CertificateRequest` 里发出去的那串 CA 名字(`SSL_CTX_set_client_CA_list`)—— 客户端凭后者决定「我手里哪张证他认」。写在 `client_auth: off` 的口上是惰性的(先把文件铺好、下次 reload 再开模式),不吭声 | 正常重启 |
| `tls.client_auth` | `off\|optional\|required` | `off` | `off` = 不发 `CertificateRequest`,与这条键存在之前一字不差。`optional` = 问一句但不强求(`SSL_VERIFY_PEER`):给了证书就必须验得过,验不过 openssl 当场结束握手 —— 那一发**不会**出现在访问行里,现场只在 error log。`required` = 再加 `SSL_VERIFY_FAIL_IF_NO_PEER_CERT`,连证书都不给也握手失败。非 `off` 而没写 `client_ca` → error。**没有** nginx 的 `optional_no_ca` 那一档:未验链的 subject 会变成 `X-SSL-Client-DN` 交给后端当身份,把「客户端自己填的身份」递给后端比不给更糟。结果落在访问行 `mtls=` / `mdn=`,转给后端的是 `X-SSL-Client-DN` / `X-SSL-Client-Verify`,见 [04-features.md](04-features.md)「客户端证书」 | 正常重启 |
| `threads` | 整数 | 未配 = 摊 `server.threads` | `>= 1`,`0` → error。这个口自己的 worker 线程数:显式值**先从 `server.threads` 的预算里扣掉**,剩下的才摊给没写这个键的口(每人最少 1,所以显式值能把总数顶到预算之上,`check` 会按真实总数比 CPU 配额)。每个口的线程只服务自己那个口的 accept、握手与请求处理,不跨口漂移,所以按活分就对了:`:80` 只做 `redirect_https` 给 1,`:443` 拿剩下全部。监听口页的「线程」列显示的就是它(取 `GET /status`,报在跑的数),「改线程」按钮写的也是它,见 [09-web-ui.md](09-web-ui.md) | 正常重启 |
| `real_ip_from` | 字符串列表 | 未配 = 谁都不信 | IP、CIDR 或 `all`;无效 → error。列出的对端可以提供 `X-Forwarded-For`。**宽窄不评判,`all` 也不提醒**:谁算代理、信任面铺到多大是运维的决定,`check` 只管能不能解析。后果(按 IP 的 `access:` 与 `key: client_ip` 限速只和这个头一样诚实)写在下面,不每次 reload 复述。见 [04-features.md](04-features.md) 的「客户端地址」 | 热加载 |
| `connection_read_buffer` | 字节数 | `16k` | 写法同 `parse_byte_size`(`16k`/`64k`/`1m`);`< 1024` 字节 → error;TLS 口上 `< 16k` → warn(一个 TLS 记录就是 16 KiB,比它小就把每条记录拆成几次读)。这是**每条连接**的读缓冲,连接一被 accept 就分配、空闲也占着:pingora 自己的默认 64 KiB 在这里量出来是每条空闲连接 91.3 KiB,16 KiB 是 43.2 KiB,而静态 keepalive 的吞吐在噪声里没动(见 [WORKLOG.md](../WORKLOG.md) 的 6.17)。请求头特别大(几 KiB 的 cookie)或者嫌大缓冲碍事的,都可以在这儿改 | 正常重启 |

`tls.cert/key` 用于不带 SNI 的连接和证书 SAN 覆盖的名称;未被证书仓库覆盖的名称不会用无关证书冒充。站点可通过 `sites[].tls` 配置证书,也可使用 `sites[].auto_tls` 自动签发;同端口按 SNI 选择证书,机制与限制见 [08-tls-acme.md](08-tls-acme.md)。

## `upstreams:`

映射:键是 upstream 名,值是该组的配置。`locations[].upstream` 按名字引用;引用了不存在的名字是 error。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `servers` | 条目列表 | `[]` | 空 → error `no servers`;地址可写数字 `IP:port`,也可写 `域名:端口`(见下) | **热加载** |
| `algorithm` | `round_robin` \| `random` \| `ip_hash` \| `least_conn` | `round_robin` | 只有这四个值,没有 `weighted`;单后端配 `ip_hash` 只 warn | 正常重启 |
| `tls` | bool | `false` | 与后端讲 TLS | 热加载 |
| `sni` | 字符串 | 未配 | TLS 校验启用时须显式配置有效 DNS 名称;明文连接配置它会告警 | 热加载 |
| `verify_cert` | bool | `true` | TLS 默认验证证书链与名称;校验启用时须显式配置 `sni`。显式关闭校验不安全,会产生警告 | 热加载 |
| `ca_file` | 路径 | 未配 = 系统信任根 | 可选的上游 TLS 私有 CA PEM;路径相对声明它的配置文件解析,不可用或无效时拒绝配置 | 热加载 |
| `h2` | bool | `false` | 对后端讲 HTTP/2。`tls: true` 时是 ALPN `h2,h1`:后端接就走 h2(一条连接上多路复用),不接自己退回 h1。`tls: false` 时是 **h2c 预置知识**:明文没有 ALPN 可谈,orbweb 直接把 h2 前导发出去,**不协商也不回退** —— 后端不讲 h2 就是连接层失败(502),不会悄悄退回 h1(实测 `tmp/h2_check.sh`:同一个 h1-only 后端,`h2: true` 失败、`h2: false` 正常;`tmp/grpc_check.sh` 里整套 gRPC 用例走的就是明文 h2c 这一跳)。**信任模型要认**:明文回源等于内网谁都能冒充这个后端,h2 的多路复用又把多个请求混在同一条连接上,`proxy_set_header` 那类注入面跟着一起混 —— 所以这一格**只在受控网段用**,`check` 会为 `tls: false` + `h2: true` 出一条告警,方向是让你知道,不是拦你。另一半的坑在 `h2: false`:h1 的 trailer pingora 不读(`proxy_cache.rs:757` 自己写着 "h1 trailer is not supported yet"),而后端的响应**照样 200、body 照样到**,只有 `grpc-status` 静悄悄没了 —— 客户端分不清成功失败。后端页的「协议」列会写清这一格是 ALPN 协商还是 h2c 预置,「改协议」按钮写的是同一件事 | 热加载 |
| `connect_timeout` | 时长 | `3s` | `0s` → error | 热加载 |
| `read_timeout` | 时长 | `30s` | `0s` → error;`Upgrade` 隧道也受它管(空闲超过就断),WebSocket 站点必须设得大于客户端 ping 间隔,见 [04-features.md](04-features.md) 的隧道一节 | 热加载 |
| `write_timeout` | 时长 | `30s` | `0s` → error | 热加载 |
| `retries` | 整数 | `2` | `0..=10`,超出 error;`retries + 1 > server.max_retries` → warn(全局上限赢);配了 `next_upstream.statuses` 而 `retries: 0` → warn「has no effect」 | 热加载 |
| `max_conns` | 整数 | `0`(不限) | **每个后端**同时在途的请求数上限。选路先绕开满了的后端;全组都满了这一发直接 **503 + `Retry-After: 1`**,一个字节都不往后端发。上限在「数在途」那一刻收口,同时在途不会越过它 | 热加载 |
| `retry_budget` | 整数 | `0`(不设预算) | 最近 **100 个尝试**里允许有多大占比是重试,`0..=100`,`> 100` error。头 10 个尝试免检,窗口滚满重新数。被按住的重试记 `orbweb_upstream_retry_refusals_total` | 热加载 |
| `health_check` | 映射 | 未配 = **没有主动检查**(warn) | 见下 | 正常重启 |
| `passive` | 映射 | 未配 = `{enabled: true, fall: 3, fail_timeout: 10s}` | 见下 | 热加载 |
| `next_upstream` | 映射 | 未配 = 不因状态换后端 | 见下 | 热加载 |
| `circuit` | 映射 | 未配 = **不熔断**(`enabled: false`) | 见下 | 热加载 |

upstream 名本身的增删是结构性变更,池是启动时创建的服务对象;reload 会拒绝并点名,需正常重启。

### `servers` 的两种写法

```yaml
servers:
  - "10.0.0.11:8080"            # 等价于 weight: 1
  - addr: "10.0.0.12:8080"
    weight: 3
  - "backend.internal:8080"     # 域名后端:建池时解析成它当前的全部地址
```

| 写法 | 字段 | 默认 | 校验 |
| --- | --- | --- | --- |
| 字符串 | 整个条目 = `addr` | — | 数字 `IP:port`,或 `域名:端口` / `[ipv6]:端口`;同池内地址重复 → error |
| 映射 | `addr` | 必填 | 同上 |
| 映射 | `weight` | `1` | `1..=1000`,越界(含 `0`)→ error |

**域名后端**:形状只收 `host:port` —— 不写 scheme、不写路径、**端口必须写**(HTTP 80 还是 HTTPS 443 取决于
`tls:`,猜错就是连到一台不相干的机器)。裸 IPv6 必须加方括号(`[::1]:8080`),因为 `2001:db8::1:8080`
本身就是一个合法 IPv6 地址,把最后一段当端口是猜。

解析发生在**建池与 reload 发布后端集合时**,不在请求路径上,也不在 `orbweb check` 里(预检不查外网,
断网的机器也要能验配置 —— 代价是 `check` 过了仍然可能在启动时因为解析不出来而失败,那时会打
``upstream `app`: resolving `host`: failed to lookup address information: …`` 并以非零码退出,不是 panic)。
一个域名解析出几个地址就是几个后端,各自带这里写的 `weight`;地址顺序排过序,
所以同一份配置每次得到同一个后端顺序(不然一次重启换了 A 记录顺序就会让一致性哈希把所有键重新分布一遍)。
:::note 双栈机器上的 `localhost` 是两个后端
实测容器里 `localhost:端口` 解析出 `127.0.0.1` 与 `::1`,于是池里有 **2 个后端**;后端只监听其中一个时,
另一半每次连上都失败(默认 `retries: 2` 会兜住请求,但会在访问日志与 `orbweb_upstream_attempts_total`
上留下痕迹)。只监听单栈的服务请把地址写成那一个具体地址,或者用只解析单栈的名字。
:::

`tls: true` 而没写 `sni:` 时,回退 SNI 就是这个主机名(`src/pool.rs:247-249`)。但注意 `verify_cert`
默认是开的,而校验仍然要求**显式写一个 DNS `sni:`**(见下面错误表),所以域名后端要证书校验还是得把
`sni:` 写出来 —— 这条规则是在「后端只能是数字地址」的年代定的,放宽它属于另一个决定。

:::note 域名后端每 60 秒重新解析一次,解析失败时照旧用老地址
建池解析完之后,进程里有一个 `dns-refresh` 后台服务每 60 秒把这批名字重新解析一次;后端集合真的变了才
重新发布(换 IP 不需要 reload,也不需要重启)。解析失败时**不会**把还能用的老地址摘掉,而是继续用它们并
打 warn,连续失败超过 3 分钟升级成按窗的 error —— 把还能用的地址摘掉会把一次 DNS 抖动变成整站不可用。
代价:老地址没有「最多用多久」的上限,如果某个名字被改成完全不能路由的地址,要等到下一次解析成功才回得来。
:::

没有 unix 套接字、没有备份后端(`backup`)、没有 `max_conns`。`weight` 由 `round_robin` 与 `random` 直接生效,`ip_hash` 按 ketama 虚拟点分布。

### `health_check`

整块(含 `enabled` 与其中任意一个字段)在结构指纹里:探针由后端池那个后台服务持有。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `true` | `false` 时其余字段一概不校验,也不发探针 | 正常重启 |
| `type` | `tcp` \| `http` | `tcp` | 配置键是 `type`(对应 `HealthCheckConfig.kind`) | 正常重启 |
| `path` | 字符串 | `/` | `type: http` 时必须 `/` 开头,且能作为请求目标解析(含空格或 `#` 的会在这里被拦下,而不是等 `run` 建池时挂) | 正常重启 |
| `host` | 字符串 | 未配 = `sni`,再退到第一个后端的主机名 | 无 | 正常重启 |
| `interval` | 时长 | `10s` | `>= 100ms` | 正常重启 |
| `fall` | 整数 | `2` | `>= 1` | 正常重启 |
| `rise` | 整数 | `1` | `>= 1` | 正常重启 |
| `tls` | bool | `false` | `type: tcp` 且 `tls: true` 而无 `sni` → warn | 正常重启 |
| `sni` | 字符串 | 未配 | 无 | 正常重启 |
| `port` | 整数 | 未配 = 用后端自身端口 | `1..=65535`(`0` → error) | 正常重启 |

探测语义、与 `verify_cert` 的关系、摘除/恢复计数见 [04-features.md](04-features.md) 的主动健康检查。

### `passive`

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `true` | 关掉后 `fall` 不再被校验 | 热加载 |
| `fall` | 整数 | `3` | `enabled` 时 `>= 1` | 热加载 |
| `fail_timeout` | 时长 | `10s` | 无下限校验 | 热加载 |

### `next_upstream`

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `statuses` | 状态码列表 | `[]` | 每项 `400..=599`;空 = 不因状态换后端 | 热加载 |
| `non_idempotent` | bool | `false` | 开了才重试 `POST`/`PATCH` | 热加载 |

### `circuit`

按**尝试**数的错误率闸:窗口里攒够样本且失败占比到线,这一组就不再联系任何后端,直接回 `503` + `Retry-After`;到期放几条过去探路。语义与 `passive` 的分工见 [04-features.md](04-features.md) 的「熔断」。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `false` | 关掉时其余字段不再被校验 | 热加载 |
| `error_rate` | 浮点 | `0.5` | `(0, 1]`,超出 error;`1.0` = 全失败才开闸 | 热加载 |
| `minimum_requests` | 整数 | `20` | `>= 2`,低于 error:一发样本时「错误率 100%」没有内容 | 热加载 |
| `window` | 时长 | `10s` | `> 0`;窗口滚掉就重新数,开闸时旧账一起清 | 热加载 |
| `open_for` | 时长 | `10s` | `> 0`;也是 `Retry-After` 的上界,剩余不足 1 秒时写 `1` | 热加载 |
| `probes` | 整数 | `2` | `>= 1`,为 0 error(0 条探测 = 开闸后永远出不来);半开时同时在途的探测数,其余请求照旧拒 | 热加载 |

## `sites:`

站点是**列表**(不是以站点名为键的映射):写成映射报 `sites: invalid type: map, expected a sequence`。整个 `sites` 不在结构指纹里,增删站点、改任何站点内字段都是热加载。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `name` | 字符串 | 必填(空串 → error) | 全局唯一;报错里空名显示为 `<unnamed>` | 热加载 |
| `server_names` | 字符串列表 | `[]` | 空且非 `default_site` → error;精确名、`*.example.com`(后缀必须含 `.`)、`~^api\.`(必须能编译)、字面量 `*` 四类;同一 listener 上两个站点抢同一个名字 → error | 热加载 |
| `listen` | listener id 列表 | `[]` | 非空;每个都必须指向已定义的 listener | 热加载 |
| `default_site` | bool | `false` | 同一 listener 上最多一个 | 热加载 |
| `enabled` | bool | `true` | `false` 把站点从路由表里摘掉但不删定义:它的名字不再应答,该 listener 的兜底站点接手(所以它也不再抢兜底位)。被关掉的是某个 listener **唯一**的 `default_site` → warn:未匹配的 Host 从此得到 orbweb 自己的 404。单行 flow 写法(`- {name: …}`)没有这一行可改,启停接口会拒绝并要求改文件 | 热加载 |
| `locations` | 列表 | `[]` | 空 → error | 热加载 |
| `access_log` | `false`/`true` 或映射 | 未配 = 整体继承 `server.access_log` | 见下 | 热加载 |
| `access` | 规则列表 | `[]` = 全允许 | 每条恰好一个 `allow` 或 `deny`;值是 IP、CIDR 或 `all`/`any` | 热加载 |
| `basic_auth` | 映射 | 未配 = 不认证 | `realm` 非空且不含控制字符;`file` 必须存在 | 热加载 |
| `limits` | 映射 | 未配 = 不限 | 见 `limits:` | 热加载 |
| `error_page` | 列表 | `[]` = 用网关默认那几句 | 网关自己写出的错误答话由谁写。见下 | 热加载 |
| `max_body_size` | 字节大小 | 未配 = 不限 | `parse_byte_size`;`0` = 不限;声明的长度超了先拒,chunked 在流式转发时逐块量(见 [04-features.md](04-features.md) 的「请求体上限」) | 热加载 |
| `redirect_https` | bool | `false` | 明文连接进来先答 `301 https://$host$request_uri`,TLS 连接照常走 `locations`;跳转跑在 `basic_auth`/`access`/location 匹配之前,方法不挑。`listen` 里一个明文 listener 都没有 → warn。TLS 不在 443 时 `$host` 去端口会跳错目标,那种部署用带 `status` 的 `rewrite` 自己写 | 热加载 |
| `redirect_https`(location 级) | bool | `false` | 与上面站点级那格同名,**只管落进这条 location 的请求**;两边都写时站点级先跑(见上表)。明文请求在网关(`basic_auth`/`access`)之前先答 `301 https://$host$request_uri`,TLS 请求照常服务。同一条 location 上写了带 `status` 的 `rewrite` 时以那条为准(它更具体)。`listen` 里一个明文 listener 都没有 → warn | 热加载 |
| `auto_tls` | bool | `false` | 需要 `server.auto_tls`;`server_names` 里至少一个可签发名(`*.` 要 DNS-01、`~` 是集合不是名字,都不行),否则 error;`listen` 里至少一个明文 listener 供 CA 回访,全是 TLS listener → error;那个 listener 端口不是 80 → warn | 热加载(改完下一次扫描就进签发队列,不用重启) |
| `tls` | `{cert, key}` | 未写 = 没有 | 相对路径按**所在文件**解析(与 `listen[].tls` 同一条规则);别人签的证,按这个站点的 `server_names` 进 SNI 仓库(见 [08-tls-acme.md](08-tls-acme.md) 的「站点自己的证书」)。与 `auto_tls` 互斥;这个名字又被另一个 `auto_tls: true` 站点认领 → error;`server_names` 为空或含 regex 名 `~` → error(`*` 只 warn);文件读不到、key 与证不配对、证已过期 → error(`check` 就报,不等启动);站点写的名字不在 SAN 上 → warn | 热加载(换证与撤证都跟着 reload 走;要换的是 `listen[].tls` 才需要 正常重启) |

站点级只有一个 TLS 字段:`tls`(一张只属于这些名字的证)。握手用哪张证仍然与 listener 无关 —— SNI 查的是全进程共用的仓库,`listen[].tls` 只是那份仓库里唯一按 listener 写的条目。站点也**没有** location 级的 `limits`/`basic_auth`/`access`(未实现,见 [04-features.md](04-features.md) 的未实现表)。

### `sites[].access_log`

`false` = 该站点不记访问日志;`true` = 全部继承 `server.access_log`。写成映射时逐字段继承:没写的字段用 `server.access_log` 的值,所以只写 `file:` 不会把 `format` 悄悄打回 `text`。未知键会撞上 `data did not match any variant of untagged enum AccessLogSetting`。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | 继承 `server.access_log.enabled` | 无 | 热加载 |
| `format` | `text` \| `json` | 继承 | 同上 | 热加载 |
| `file` | 路径 | 继承 | 相对所在文件解析;不校验存在性 | 热加载 |
| `slow` | 时长 | 继承 | 无 | 热加载 |

### `sites[].access`

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `allow` | 字符串 | — | 与 `deny` 二选一;`IP`、`CIDR`(`ipnet::IpNet`)或 `all`/`any`;裸 IP 变成 `/32` 或 `/128` | 热加载 |
| `deny` | 字符串 | — | 同上 | 热加载 |

自上而下第一条网络匹配的规则决定结果,没有一条命中 = 允许;被拒 → 403。语义见 [04-features.md](04-features.md)。

### `sites[].basic_auth`

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `realm` | 字符串 | 必填 | `trim` 后非空;不得含 ASCII 控制字符(`\t` 除外)与 `0x7F` —— realm 原样进 `WWW-Authenticate`,含控制字符会让整个头非法 | 热加载 |
| `file` | 路径 | 必填 | 相对所在文件解析;**必须存在**,否则 error;启动与 reload 时读进内存 | 热加载 |

htpasswd 支持的哈希格式与加载期错误见 [04-features.md](04-features.md)。

## `sites[].locations[]`

一个 location 的全部键(`config.rs::LocationConfig`)。动作键 `upstream` / `return` / `root`|`alias` / `ai_proxy` 四者**互斥且至少有一个**,或者只写 `rewrite`(重写后再匹配)。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `match` | `prefix` \| `exact` \| `prefix_stop` \| `regex` | `prefix` | 四个取值;优先级 `exact` > `prefix_stop` > `regex` > `prefix`,见 [04-features.md](04-features.md) | 热加载 |
| `path` | 字符串 | `/` | 非 `regex` 时必须 `/` 开头;`regex` 时必须能编译;同一站点内 `(match, path)` 组合不能重复 | 热加载 |
| `upstream` | 字符串 | 未配 | 必须指向已定义的 upstream | 热加载 |
| `return` | 整数 或 映射 | 未配 | 整数 = 状态码;映射 = `{status, body, content_type}`;状态 `200..=599`;`content_type` 必须是合法 header value | 热加载 |
| `request_headers` | 映射 | `{}` | 头名合法(见下);按名字**替换**;**值是字面量** —— `$scheme`/`$host` 这类变量只在 `rewrite`/`redirect` 的目标里展开(见下「变量」),写在这里会原样发给后端(`orbweb from-nginx` 对 nginx 的 `proxy_set_header` 正是报这一条) | 热加载 |
| `append_request_headers` | 映射 | `{}` | 同上;按名字**追加** | 热加载 |
| `clear_request_headers` | 字符串列表 | `[]` | 头名合法 | 热加载 |
| `response_headers` | 映射 | `{}` | 头名合法;按名字替换,只在 2xx/3xx 上生效 | 热加载 |
| `clear_response_headers` | 字符串列表 | `[]` | 头名合法 | 热加载 |
| `proxy_headers` | bool | `true` | 追加 `X-Forwarded-For/-Proto/-Host` | 热加载 |
| `host_rewrite` | 字符串 | 未配 | 非空、长度 < 254、不含空白/`\r`/`\n`/`/`、能作 header value | 热加载 |
| `root` | 路径 | 未配 | 与 `alias` 互斥;相对所在文件解析;**不校验存在性**(不存在就是运行期 404) | 热加载 |
| `alias` | 路径 | 未配 | 与 `root` 互斥;不能配 `match: regex`(正则没有可替换的前缀) | 热加载 |
| `autoindex` | bool | `false` | 必须有 `root` 或 `alias` | 热加载 |
| `index` | 字符串列表 | `["index.html", "index.htm"]` | 清空且 `autoindex: false` → warn(目录请求必然 404) | 热加载 |
| `fallback` | 路径或列表 | 未配 | 静态 location 的 `try_files`:请求没有落上任何文件时改发这个入口文件(深链 `/deep/route` 拿到 SPA 外壳)。也可以给一个列表,按写下的顺序逐级试,第一个存在的文件答复(`[/en/index.html, /index.html]`)。每一项都必须以 `/` 开头、相对 `root`/`alias`、不含 `.`/`..` 或空段(否则 error,报错点名是哪一项);没有 `root`/`alias` → error;空列表 → error;根在而**一个都不在** → warn。顺序 `index` → `autoindex` → `fallback`,整条链只走一遍,不递归。**哪些 miss 才有资格吃这个外壳**见下一行 | 热加载 |
| `fallback_scope` | `routes` / `all` | `routes` | 外壳发给哪一类 miss。`routes`(默认):最后一个 `/` 之后那一段里带「不在段首的点」的路径算资源(`/assets/app.js`、`/favicon.ico`),缺了由这个站点直接 `404`;深链、目录、`/.well-known/x`、`/v1.2/users` 照旧吃外壳。`all` = nginx 的 `try_files` 原样,任何 miss 都吃外壳(客户端路由里带点的站点用它)。取值拼错 → error(报错列出两个取值);配了这一格但没有 `fallback` → warn(没东西可管)。见 [04-features.md](04-features.md) 的「SPA 回退」 | 热加载 |
| `rewrite` | 字符串 或 映射 | 未配 | 字符串 = 内部重写;映射 = `{to, status}` 跳转。目标非空且 `/` 开头或含 `://`;内部重写含 `://` → error;`status` 只能 301/302/303/307/308;相对目标 → warn | 热加载 |
| `max_body_size` | 字节大小 | 未配 = 用站点值 | `parse_byte_size`;`0` = 解除站点上限;查法同站点级 | 热加载 |
| `min_send_rate` | 字节大小 | 未配 = 不限 | `parse_byte_size`;`0` = 不限。**键名借自 nginx `limit_rate`,口径不是它**:它把「单次往客户端写」的期限算成 `max(本次字节, 速率)/速率` 秒(下限 1s),而每一次有进展的写之后预算重置 —— 压的是「卡住写」那一段,不是整条响应按 `已发字节/速率` 结算。**响应塞得进内核发送缓冲时一次都不卡写,它就不触发。**只作用于 HTTP/1:h2 那边 pingora 不实现,但 h2 有流控,写立刻停住,`server.downstream_write_timeout` 已构成期限。口径与实测见 [04-features.md](04-features.md) 的「往客户端写:慢客户端与黑洞读端」 | 热加载 |
| `connect_timeout` | 时长 | 未配 = 用 upstream 值 | `humantime_serde`(`300ms`、`5s`);`0s` → error;本条 location 不接后端(是 `return`/静态)→ warn(写了也不会被花掉) | 热加载 |
| `read_timeout` | 时长 | 未配 = 用 upstream 值 | 同上。等后端下一个字节 —— WebSocket 隧道上「空闲」就是一次不来的读,所以这一项对隧道要大于 ping 间隔 | 热加载 |
| `write_timeout` | 时长 | 未配 = 用 upstream 值 | 同上。等把请求交给后端 | 热加载 |
| `access` | 规则列表 | 未配 = 用站点名单 | 校验与站点级同一条(错误信息里带 `location #N`);写了就是**整份替换**站点那份名单,不与它合并 | 热加载 |
| `basic_auth` | 映射 | 未配 = 用站点那份 | 校验同站点级;`file` 相对配置文件定位 | 热加载 |
| `limits` | 映射 | 未配 = 用站点那份 | 校验同站点级;自己的 `limits` 用自己的桶(桶名 = `站点名 路径`),不花站点那份预算 | 热加载 |
| `auth_request` | 字符串 或 映射 | 未配 = 不问任何人 | 外部鉴权:每个请求先问这个 URL,2xx 才放行。字符串就是那个 URL;映射见下。它是一道闸不是一个动作(光有它的 location 仍要写 `upstream`/`return`/`root` 之一),没有站点级写法 | 热加载 |
| `cors` | 映射 | 未配 = 不管跨源 | 跨源响应头,以及预检(OPTIONS)由谁答。见下。整块缺省时一个 CORS 头都不盖,预检照旧回源 | 热加载 |
| `split` | 映射 | 未配 = 不切 | 灰度 / 蓝绿:这一条 location 的请求分到几个已配置的 upstream。见下 | 热加载 |
| `error_page` | 列表 | 空 = 用站点那份 | 这一条自己的错误答话;写了就**整块替换**站点那份,不叠加 | 热加载 |
| `ai_proxy` | 映射 | 未配 | OpenAI 兼容转发:回源主机只来自 `base_url`,两个密钥只从进程环境读。它自己就是这一 location 的动作,与 `upstream`/`return`/`root`/`alias`/`rewrite`/`cache`/`gzip`/`brotli`/`zstd` 互斥。见下 | **正常重启**(它要的上游组由 `base_url` 编译,`Pools::prepare` 不接受新上游名) |
| `cache` | `true`/`false` 或映射 | 未配 = 不缓存 | 见下 | 热加载 |
| `gzip` | `true`/`false` 或映射 | 未配 = 不压缩 | 见下 | 热加载 |

头名的合法定义(`valid_header_name`):`http::HeaderName::from_bytes` 装得下的都算 —— RFC 7230 的 token 字符(字母数字与 `!` `#` `$` `%` `&` `'` `*` `+` `-` `.` `^` `_` `` ` `` `|` `~`,不含空格),长度上限就是类型自己的 65535。`:` 开头被拒不是额外规则:`HeaderName` 把 `:method` 这类伪头放在另一张表里,本来就不当普通字段名收。头值在**建表时**解析成 `HeaderValue`,非法值是 `check`/启动错误而不是运行期丢头。

### `locations[].auth_request`

一道闸:每个请求先向一个外部服务发一次 `GET`,它回 2xx 才放行。功能口径(为什么连不上必拒、为什么不转发请求体、`X-Forwarded-*` 为什么要改写)见 [04-features.md](04-features.md) 的「外部鉴权」。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `url` | 字符串 | 必填 | 绝对 `http(s)://host[:port]/path[?query]`;不得带 userinfo、fragment;路径必须以 `/` 开头(只写 authority 是 error),不得含空格或控制字符;端口非 0,省略取 80/443。`https` 上主机必须是域名(IP 字面量没有可校验的证书名字 → error);`http` 上 `127.0.0.1`、`[::1]:9000` 都可以。这里的 query 只算这一格自己的:客户端的 query 走 `X-Forwarded-Uri`,不会被拼到这里 | 热加载 |
| `timeout` | 时长 | `1s` | `humantime_serde`(`500ms`、`2s`);`0s` → error。**每一段**(连接、写请求、读响应)各自的上限,不是整次往返的上限 | 热加载 |
| `pass_headers` | 头名列表 | 空 | 每个名字必须是合法头名(否则 error);这些名字**无条件先删**入站同名头,再写鉴权服务给的值。只有回源的 location 上有意义,静态与 `return` 上没有后端可转 | 热加载 |
| `ca_file` | 路径 | 未配 = 用系统信任库 | 仅 `https`:相对**所在文件**解析,必须读得到,内容必须是至少含一张证的 PEM(加载时建一次 store,好让重复项之类的错误出现在 `check` 而不是第一个请求);写在 `http` 的 `url` 上 → error(没有证书可验)。**没有**「不校验证书」的开关:自签的根直接写进这里 | 热加载 |

映射形态之外的键名一律拒(`deny_unknown_fields`)。鉴权服务的地址在**每次新建连接**时解析,`orbweb check` 不查 DNS。

### `locations[].cors`

配了它,这个 location 的答话才带 `Access-Control-Allow-*`;预检(OPTIONS + `Origin` + `Access-Control-Request-Method`)由 orbweb 直接答 204,**不回源**,也不过 `basic_auth` / `ai_proxy` 的客户端密钥 / `auth_request`(浏览器发预检时不带 `Authorization`,也不带它打算发的自定义头,只在 `Access-Control-Request-Headers` 里报名字)。限速与准入照算。功能口径与那个「回具体源时缓存键自动带上 `Origin`」的理由见 [04-features.md](04-features.md) 的 CORS 一节。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `origins` | 源列表 | 必填(空 → error) | 每项写全 `scheme://host[:port]`:scheme 只能是 `http`/`https`,不得带路径或尾斜杠(浏览器发来的 `Origin` 没有,写了就永远匹配不上)、不得含空格或 `@`。`*` = 任意源,不得与具体源并列,且与 `credentials: true` 互斥(浏览器见到 `*` 带凭证会直接判失败) | 热加载 |
| `methods` | 方法列表 | 必填(空 → error) | 每项必须是 HTTP token(字母数字与 `!` `#` `$` `%` `&` `'` `*` `+` `-` `.` `^` `_` `` ` `` `|` `~`,无空格);`*` = 预检报什么方法就应什么(答话里写报的那个名字,不写 `*`),同样不得与具体方法并列 | 热加载 |
| `headers` | 头名列表 | 空 = 预检不许任何自定义头 | 每项必须是合法头名(同上那套 token);`*` = 报什么名字就应什么,不得与具体头名并列。比对大小写不敏感,答话里回的是客户端报的写法 | 热加载 |
| `credentials` | 布尔 | `false` | `true` 时答话带 `Access-Control-Allow-Credentials: true`,并且 `origins` 必须是具体源 | 热加载 |
| `max_age` | 时长 | `600s` | `humantime_serde`(`30s`、`10m`);写 `500ms` 取 0 秒,等于「别缓存预检结果」,不假装它是半秒 | 热加载 |

映射形态之外的键名一律拒(`deny_unknown_fields`)。没有 `expose_headers`:要暴露后端自己的响应头,直接写 `response_headers`。

### `locations[].split`

把落进这条 location 的请求分到**几个已配置的 upstream** 上(灰度 / 蓝绿)。与 `upstreams.*.servers` 的 `weight` 是两件事:那一格在一个组内摊后端,这一格在组与组之间摊请求。语义见 [04-features.md](04-features.md) 的「对外流量切分」。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `key` | 字符串 | `ip` | `ip`(`ctx.client_ip`,已过 `real_ip_from`)/ `none`(不抽签,只走 `rules`)/ `header:<名>` / `cookie:<名>`;头名须合法、cookie 名不得含 `=` `;` 或引号。用客户端自己能写的头当身份 → warn | 热加载 |
| `salt` | 字符串 | 空 | 哈希的盐;**改它 = 把所有人重洗一遍** | 热加载 |
| `rules` | 列表 | `[]` | 每项 `when` + `upstream`;按顺序问,第一个命中的定下去。空条件 → error(那该写 `upstream`) | 热加载 |
| `rules[].when` | 映射 | `{}` | `header`(头名→精确值)与 `cookie`(名→精确值),两者是「与」;同名多头视为不命中 | 热加载 |
| `weights` | 列表 | `[]` | 每项 `upstream` + `weight`;`weight >= 1`(0 → error),同一组写两行 → error;相对份数,不必凑成 100 | 热加载 |

`split` 与 `return` / `root`/`alias` / `ai_proxy` 互斥(切完无处可去),且必须有 `upstream` —— 它是「切不出来」时的答案:身份缺失(`key` 指向的头/cookie 不在请求上)的请求走它,而不是被哈希成一个空串灌进第一桶。`rules` 与 `weights` 都为空 → warn(一个请求都不会改道)。

### `error_page`

网关自己写出的那些错误答话(ACL 的 403、没文件的 404、`max_body_size` 的 413、限速的 429、后端全死的 502……)默认是一句英文加一个 `X-Orbweb-Request-Id`。`error_page` 换掉的是**正文与 `Content-Type`**;站点级写一份,location 级写了就整块替换它。语义见 [04-features.md](04-features.md) 的「自定义错误响应」。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `statuses` | 数字 / 字符串 / 列表 | 必填 | 单个 `404`、`"404"`、整段 `"4xx"`~`"5xx"`,或它们的列表;展开后必须落在 400..=599,空列表 → error | 热加载 |
| `file` | 路径 | 未配 | 与 `body` 二选一;相对**所在文件**解析,加载时读进内存并限 1 MiB,读不到 → error | 热加载 |
| `body` | 字符串 | 未配 | 与 `file` 二选一,同样限 1 MiB | 热加载 |
| `content_type` | 字符串 | `text/html; charset=utf-8` | 必须是合法的报头值,否则 error | 热加载 |

两条划线,都不是遗漏:**后端自己回的码不动**(那是后端的答案,要换它的话后端自己会换;这一条与 nginx 默认 `proxy_intercept_errors off` 站在同侧),**状态码也不改写**(改写会让访问行与客户端拿到的码分叉,而「404 回首页」那种需求有 `fallback`)。多条规则按写的顺序第一条接走的算,重叠不报错。

### `locations[].ai_proxy`

把一个 location 变成 OpenAI 兼容端点的转发:方法、请求体、上游响应按 HTTP 代理语义透传,不改写 `model` 或消息。功能口径与设计理由见 [14-ai-api-proxy.md](14-ai-api-proxy.md)。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `base_url` | 字符串 | 必填 | 绝对 `http(s)://host[:port][/path]`;不得带 userinfo、query、fragment;主机必须写域名(IP 字面量没有可校验的证书名字,直接拒);端口非 0,省略取 443/80;路径前缀的尾斜杠只算一次,不得含空格、控制字符或 `%`。写成 `http` 明文 → warn(凭据在网络上裸跑) | **正常重启** |
| `upstream_api_key_env` | 字符串 | 未配 | 环境变量名:字母或 `_` 开头,只含 `[A-Za-z0-9_]`。发往上游的 `Authorization: Bearer <值>` 从这里来 | **正常重启** |
| `client_api_key_env` | 字符串 | 未配 | 同上。校验客户端带来的 `Bearer` | **正常重启** |
| `transport` | `openai` 或 `mcp` | `openai` | 按哪种协议说话。`mcp` 只改两件事:网关自己落笔的错误正文换成 JSON-RPC 那一族,进门除了密钥还查 HTTP 方法与 `Accept`。见 [14-ai-api-proxy.md](14-ai-api-proxy.md) 的 MCP 一节 | **正常重启** |

两个密钥字段**同给或同不给**:都给是替换模式(先验客户端,再换成上游密钥),都不给是透传模式(客户端自己的 `Authorization` 原样交给固定上游,网关不认证 —— `check` 会警告说这一条不限制谁能用)。只给一个是错误:它既不是替换也不是透传,而最坏的读法是「以为自己在替换」。

值只从**进程环境**读,`Config` 里只存变量名。这不是洁癖:管理口的 `GET /config` 与 `GET /sites/{name}` 回的是配置文件原文,值只要进了 YAML 就等于发给了每一个管理员会话。轮换密钥 = 换好环境再重启进程,进程环境不会自己变。

`check` 只看变量名合不合法、以及当前环境里有没有值(没有值报**警告**并点名)—— 预检不依赖进程环境,和它不查 DNS 是同一个理由;真正启动与热加载会**拒绝**继续,因为缺值继续跑要么退化成匿名转发,要么把客户端密钥原样发给上游。

有几条是这个字段自己保证的,不给操作者配错的机会:回源池 `retries: 0`(一次已经计费的请求不能被自动重放)、`verify_cert: true` 且 SNI 取 `base_url` 的主机、没有主动健康检查(供应商没有 `/healthz`,拿探测去打别人的 API 是在花别人的配额)、`read_timeout` 取 5 分钟(推理模型可以在第一个字节之前静默一分钟以上,location 上写 `read_timeout` 仍然覆盖它)。同处一地的 `cache` 与三种压缩是错误,不是「不建议」。

行为(已生效):

- 闸门在**联系上游之前**。客户端的 `Authorization: Bearer …` 与 `client_api_key_env` 的值常量时间比较;
  缺失或不符 → `401`,响应体是 OpenAI 的 `error` 形状(`application/json`,带 `code: invalid_api_key`),
  上游一个字节都收不到,因此不产生计费。`match: regex` 的 location 不能用它(没有可去掉的前缀)。
- 替换模式下发往上游的 `Authorization` 是 `upstream_api_key_env` 的值,客户端那一份不会替它带给上游。
- 路径映射**只在 `base_url` 写了路径前缀时才发生**:去掉命中的本地前缀,接在那个前缀之后,接缝处
  恰好一个 `/`,query 原样(`/openai/chat/completions?x=1` + `base_url: …/v1` → `/v1/chat/completions?x=1`,
  不会变成 `/v1/v1/…`)。**`base_url` 不带前缀就原样转发** —— 挂在 `/v1/` 上、上游就是 OpenAI 的 `/v1`
  是最常见的形状(OpenAI SDK 的 basePath 就是 `/v1`),剥掉命中的前缀只会让上游 404。访问日志里留的是
  **客户端打的那一条**路径,不是上游那一条。
- **上游只有两种形状,证书不归 `ai_proxy` 管**:`base_url` 写 `http://` 就是自建服务(内网或本机,
  永远 h1);写 `https://域名` 就是第三方平台,证书按**系统信任链**验,ALPN 提议 `h2,h1` —— 对方
  不选 h2 就回退 h1,不需要也不能在这里配。`ai_proxy` 没有 `ca_file`/`verify_cert` 可写:自签或
  私有 CA 的网关接不上,那种服务要么用明文 `http://`,要么改用普通 `upstreams:` + `upstream:`
  自己带 `ca_file`(代价是没有闸门与凭据替换)。
- 替换模式但环境变量在编译时没有值 → `503`(OpenAI `error` 形状)+ 一条 error 日志点名变量名。绝不
  退化成透传:那等于把「谁都能用」当成配置意图。
- 失败路径:上游接了连接却静默 → 到 `read_timeout` 才 `504`(空体,见下),只尝试一次;流式响应途中
  上游掐断 → 客户端在亚秒内看到截断(不会等满 `read_timeout`),网关既不补 `data: [DONE]` 那样的成功
  结尾,也不在半个流后面接一个 JSON 错误体,访问日志的状态仍是已经写出去的那个码,真实原因写在 `err=`。
  上游静默超时给的是**空体** `504`:那时响应还没开始,补一个 OpenAI 形状的错误体是允许的,现在没做 ——
  那要新写 `fail_to_upstream`,而重试判定已经住在 `error_while_proxy` 里,同一件事不该有两处口径。

:::note 在管理口与页面上长什么样
`/status`、`/sites` 与 `/readyz/details` 把这个 location 报成一个名为 `ai#<站点>#<下标>` 的上游(合成出来的
那个池就叫这个名);站点表单与「新建站点」向导里它是第四个选项「AI 网关」,三个键(网关地址、上游凭据的
环境变量名、客户端密钥的环境变量名)直接在表单里改,写回只动 `ai_proxy:` 那几行,块外的键与注释原样留着。
流式失败路径(上游静默到 `read_timeout`、途中断流、客户端取消)已实测,见 [14-ai-api-proxy.md](14-ai-api-proxy.md)。
:::

### `locations[].cache`

`cache: true` = 「完全按源站说的,上限一天」;`cache: false` 与不写等价;映射形式设定边界。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `default_ttl` | 时长 | 未配 = 源站没说新鲜度就**不存** | 大于 `max_ttl` → error | 热加载 |
| `max_ttl` | 时长 | `86400s`(一天) | 无 | 热加载 |
| `stale_while_revalidate` | 时长 | 未配 = 0(不开这个窗口) | 大于 `max_ttl` → warn(会被压到 `max_ttl`) | 热加载 |
| `stale_if_error` | 时长 | 未配 = 0(上游报错不发过期体) | 大于 `max_ttl` → warn(会被压到 `max_ttl`) | 热加载 |
| `vary` | 字符串列表 | 未配 = 空 | 每一项按上面的头名合法性校验,非法 → error;空列表与不写等价 | 热加载 |

两个 stale 窗口各自独立:`stale_while_revalidate` 是过期之后照发旧体、后台刷新;`stale_if_error` 是上游报错(连不上、5xx)时发旧体而不是把故障转给客户端。上游自己说了就听上游的,没说才用这里的值;响应里带 `must-revalidate`/`proxy-revalidate`/`s-maxage` 时两个窗口一起关(见 [04-features.md](04-features.md) 的响应缓存)。

`vary` 决定带 `Vary` 的响应能不能存:源站说 `Vary: origin`,这个 location 的键里就必须有 `origin`,不然这份响应干脆不存(见 [04-features.md](04-features.md) 的响应缓存)。

只有 `upstream` location 有缓存策略:在 `return` 或 `root`/`alias` 的 location 上开 `cache` 是 warning(`cache has no effect here, only upstream responses are stored`),并且建表时被丢弃。缓存预算在 `server.cache`,准入规则见 [04-features.md](04-features.md) 的响应缓存。

### `locations[].gzip` / `brotli` / `zstd`

三个键形状一样、各自独立:`<编码>: true` 打开这一种(取默认档),`false` 与不写等价,映射形式设定级别。开几种都行,给某个客户端用哪一种由 orbweb 定 —— **不是**客户端 `Accept-Encoding` 里写的顺序(见 [04-features.md](04-features.md) 的响应压缩)。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `gzip.level` | 整数 | `6` | 必须 `1..=9`,否则 error(`gzip.level` must be 1..=9) | 热加载 |
| `brotli.level` | 整数 | `4` | 必须 `1..=11`,否则 error(`brotli.level` must be 1..=11) | 热加载 |
| `zstd.level` | 整数 | `3` | 必须 `1..=22`,否则 error(`zstd.level` must be 1..=22) | 热加载 |

`level: 0` 是 error 不是「关掉」:压缩器把 0 读成「这一档没开」,而关掉它是 `<编码>: false` 的活。brotli 的档位到 11 为止、zstd 到 22 为止(再高它的编码器直接报错),两个刻度与 flate2 的 1..=9 互不相干。

回源的响应与静态文件都吃这三个键;只有 `return` 的正文不压(写在它上面是 warning 并在建表时丢掉,warning 会点名是哪几个键:`gzip`, `brotli` compress the bytes this proxy sends out -- a backend's response, or a file; a `return` location has neither…)。静态那一侧有两种形态:旁边有替身(必须是普通文件,软链接不算)就直接发那一份字节 —— 名字跟着编码走,`<文件>.gz` / `<文件>.br` / `<文件>.zst`,要找哪一种由这个客户端会拿到的编码定(校验符与 `Range` 按替身算,`Content-Type` 说明文的文件),没有就当场压。压不压还要看响应本身与客户端的 `Accept-Encoding`,那套规则见 [04-features.md](04-features.md) 的响应压缩 —— 其中与缓存的交互是:存进去的是压缩后的字节,缓存键里多出一个 `accept-encoding` 维度,按编码分档(`gzip`/`br`/`zstd`/`dcb`/`dcz`/不编码各一档,见 [04-features.md](04-features.md) 的响应压缩)。

## `limits:`

只有站点级(`sites[].limits`)。整块不写 = 不限速。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `rate` | 整数 | 未配 = 不限 | `>= 1`,`0` → error;每秒每 key 的请求数(令牌桶,允许突发) | 热加载 |
| `burst` | 整数 | 未配 = `rate` | 无校验;桶容量 | 热加载 |
| `key` | `client_ip` \| `server_name` | `client_ip` | 只有这两个值;桶是**进程内全局共享**的,跨 listener 跨站点 | 热加载 |
| `concurrent` | 整数 | 未配 = 不限 | `>= 1`,`0` → error;每 key 同时在途的请求数 | 热加载 |
| `status` | 整数 | `429` | `400..=599` | 热加载 |
| `retry_after` | 时长 | 未配 = 按「还差多少令牌 ÷ rate」向上取整秒,最少 1s | 无校验 | 热加载 |

`rate` 与 `concurrent` 必须至少给一个,否则 error。被拒响应的 body 与 `Retry-After` 规则见 [04-features.md](04-features.md)。桶表有条数上限(每分片 4096 条、全进程 262144 条),到顶后新键挤掉本分片最久没被碰的那个 —— 不是旋钮,没有对应的键,原因与后果见 [04-features.md](04-features.md) 的「限速与并发」。

## `server.cache`

响应缓存的预算与存放处。整块在结构指纹里:存储随服务一次性打开,热加载不会重建缓存(所以 reload 日志里会打一条 `cache: N of M bytes held` 告诉你现在占了多少),换 `dir` 也一样要 正常重启。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `max_bytes` | 字节大小 | `256m` | `parse_byte_size`;`0` = 全局关掉响应缓存;满了按 LRU 淘汰。配了 `dir` 时这是**磁盘**预算(算的是文件大小),内存里那份索引(键、meta、URL 文本,每条几 KB)另计 | 正常重启 |
| `max_object_size` | 字节大小 | `4m` | `parse_byte_size`;**必须 <= `max_bytes`**,否则 error;超过它的响应照常流式转发、只是不存 | 正常重启 |
| `dir` | 路径 | `""` | 空 = body 放内存(本键存在之前的行为);非空 = body 落成该目录下的文件,启动时不存在就创建(`create_dir_all`),存在但不是目录 → error。文件按 `{dir}/{键前两字节}/{键}-{标签哈希}` 分 256 片存放,重启后读回:解析不了的、以及 `Content-Length` 与文件里 body 长度不符的,当场删掉并计入启动日志的 `N unreadable files dropped`。**不做 fsync**:掉电可能丢最后写入的几条,不会发出半个 body | 正常重启 |

## `server.admin`

控制 API。整块不写 = 一个监听口都不开。`listen`/`password`/`allow`/`real_ip_from`/`audit_log`/`ui` 都是启动时读一次(`AdminService` 与 `Applier` 在服务构造时拿走它们),所以 `server.admin` 在结构指纹里:改它 reload 会 `409` 并点名 `server.admin`,而不是回一个 `200` 却继续用旧密码 —— 要换得 正常重启 或重启。只有一个账号 `orbweb`,鉴权顺序是**来源地址 → 密码**,语义与端点见 [07-admin-api.md](07-admin-api.md)。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `listen` | `IP:port` 或 `unix:/path` | `127.0.0.1:18080` | TCP 必须为数字 `IP:port`,且不能与业务 listener 冲突;Unix socket 建为 `0600`。非回环 HTTP 监听产生安全警告,须配置明确密码并由可信 TLS 前置保护。**装了 socket unit 也可以让 systemd 替你持有这个口**(`ListenStream=` 逐字写成这里的样子,orbweb 认领那一发而不是再 bind;`unix:` 与 `localhost:` 这类写法认领不到,见 [05-operations](05-operations.md)) | 启动 |
| `account` | 字符串 | `orbweb` | 那个唯一账号的名字。`check` 查形状:1-64 个 `A-Za-z0-9._+-@`、不能有空格,不对 → error(`server.admin: \`account\` \`two words\` is not an account name; use 1-64 characters of \`A-Za-z0-9._+-@\`, no spaces`),空串也一样(否则登录屏就在对一个空名字要密码)。它是**标签不是凭据**:登录只输密码,这个名字进启动行、`/whoami` 的 `name`、`POST /login` 的 `name`、审计行与页面顶栏。改名 = 改这一行再重启(结构性键),没有改名的接口 | 启动 |
| `password` | 字符串 | 未配 = 启动时随机生成 24 位 | **`listen` 不是回环地址而这一项没写 → error**(`allow` 收窄了也一样要写:它只管谁拿得到答话,不管密码是谁定的):`server.admin: \`listen\` 0.0.0.0:18080 is not a loopback address and no \`password\` is written here, so this process would generate one; write \`password\`, or bind \`127.0.0.1:18080\` or a \`unix:\` socket` —— 公网口 + 没人写过的密码 + 谁都能试的 `allow`,三样凑齐就是拿生成的密码去赌;回环口与 unix socket 不受这条限制,照旧自动生成。空串(`""`)→ error(`drop the key to have a random one generated at start-up`);短于 12 字符 → warn(生成的那个是 24)。**生成的那一个只活到这个进程重启**:打到 console 就结束了,orbweb 不写任何凭据文件(`check` 也不生成),下次启动是另一个密码,所以 正常重启 之前要么把它写在这一行,要么接受浏览器重新登录一次。换密码 = 改这一行再重启 | 启动 |
| `allow` | 字符串列表 | 未配 = 任何来源,默认监听仍仅限本机 | 按 socket 对端检查 IP、CIDR 或 `all`,无效 → error。空列表拒绝受保护接口;Unix socket 依靠文件权限 | 启动 |
| `metrics_token` | 字符串 | 未配 | 可选的指标只读 Bearer 凭据,仅 GET/HEAD `/metrics`;不能为空或等于显式管理密码,少于 12 字符告警 | 启动 |
| `ready_upstreams` | 字符串列表 | `[]` | 整实例关键上游,名称不存在 → error;列表中任一池无可用后端时 `/readyz` 为 503 | 启动 |
| `real_ip_from` | 字符串列表 | 空 = 使用对端地址 | 只信任列出的 TCP 代理提供的 `X-Forwarded-For` 和 `X-Forwarded-Proto`;影响登录及 Bearer 失败预算、日志与 Secure cookie。宽窄不评判(`all` 也不提醒);`allow` 始终检查 socket 对端。Unix socket 不采信代理头,共享 Unix 来源预算 | 启动 |
| `audit_log` | 路径 | 未配 = 不记并告警 | 追加写;写失败时记录警告但不阻止变更(fail-open)。监控写入错误并归档审计 | 启动 |
| `ui` | bool | `true` | 在同一个监听口的 `/ui/` 挂内嵌管理页面,见 [09-web-ui.md](09-web-ui.md)。`false` 时那几条路由根本不注册(`/ui/` 与 `/ui/` 下任何路径都是 404),这台机器只有 API。它不是访问控制:页面本身不含配置,摸得到这个端口的人都能读它,拦事的是每个 API 调用都要密码 —— 没有效会话时页面只有登录屏。`ui: true` 而这个二进制是 `cargo build --no-default-features` 编的(没把资源编进去)→ warn | 启动 |

YAML 里 IPv6 记得加引号:裸 `::1/128` 会被解析成隐式键(`mapping values are not allowed in this context`),`allow: ["127.0.0.1/32", "::1/128"]` 才是两个地址。

## 单位与格式

### 时长

`humantime_serde` 解析,即 humantime 的写法:单位有 `ns`/`us`/`ms`/`s`/`sec`/`min`/`h`/`hours`/`day` 这类拼法,可以带空格与多段拼接。实测可用的写法:`500ms`、`15s`、`1min`、`1.5s`、`1h30m`、`"1h 30m"`、`"15 seconds"`、`"1 day"`。**裸数字不行** —— 秒数不会自动补单位:

```text
orbweb: conf/orbweb.yaml: server.grace_period: invalid value: string "90", expected a duration at line 2 column 17
```

带时长字段(全部):`server.grace_period`、`server.shutdown_drain`、`server.keepalive_time`、`server.watch_config`、`server.log_flush`、`access_log.slow`(全局与站点覆盖两处)、`limits.retry_after`、`upstreams.*.connect_timeout`/`read_timeout`/`write_timeout`、`upstreams.*.health_check.interval`、`upstreams.*.passive.fail_timeout`、`upstreams.*.circuit.window`/`open_for`、`locations[].cache.default_ttl`/`max_ttl`/`stale_while_revalidate`/`stale_if_error`。

### 字节大小

`config.rs::parse_byte_size`,nginx 风格。规则:先去掉空格与下划线并转小写,所以 `10 mb`、`1_000`、`4MB` 都能读;数字部分必须是纯 ASCII 数字(小数点不行);后缀大小写不敏感,**按 1024 的幂**:

| 后缀 | 乘数 |
| --- | --- |
| 无后缀、`b` | 1 |
| `k`、`kb`、`kib` | 1024 |
| `m`、`mb`、`mib` | 1024² |
| `g`、`gb`、`gib` | 1024³ |
| `t`、`tb`、`tib` | 1024⁴ |

三条报错原文(`{字段}` 前缀见校验一节):

| 输入 | 原文 |
| --- | --- |
| `10x`、`1.5m` | `` `max_body_size` unknown size unit `x` in `10x` `` / `` unknown size unit `.5m` in `1.5m` `` |
| `mb`、``(空串)``、`99999999999999999999` | `` `max_body_size` `mb` is not a size ``(数字为空或超出 u64) |
| 乘完溢出 u64 | `` `max_body_size` `…` is too large `` |

带字节大小的字段只有四个:`server.cache.max_bytes`、`server.cache.max_object_size`、`sites[].max_body_size`、`sites[].locations[].max_body_size`。

### `0` 与「不写」

| 字段 | 不写 | `0` |
| --- | --- | --- |
| `sites[].max_body_size` | 不限 | 不限(两者同义;location 的 `0` 用来**解除**站点设的上限) |
| `server.cache.max_bytes` | `256m` | 全局关掉响应缓存 |
| `server.cache.max_object_size` | `4m` | 任何非空 body 都不再存储 |
| `limits.rate` | 不限速 | **配置错误**(`must be >= 1`) |
| `limits.concurrent` | 不限并发 | **配置错误** |
| `limits.burst` | 取 `rate` | 合法但无意义:运行期按 `max(1)` 当 1 用 |
| `upstreams.*.connect_timeout` 等三个 | 默认值 | **配置错误**(`must be > 0`) |
| `upstreams.*.retries` | `2` | 合法:不重试 |
| `server.max_retries` | `3` | **配置错误**(它含第一次尝试,`0` 会让请求拿到空回复) |
| `server.threads` | `4` | 不报错,运行期按 `1` 用 |
| `server.watch_config` | 关 | **配置错误**(`must be >= 250ms`) |
| `health_check.fall` / `rise` / `port` | `2` / `1` / 用后端端口 | 三个都是配置错误 |
| `passive.fall` | `3` | 配置错误(`enabled` 时) |
| `next_upstream.statuses` | `[]` | 空列表与不写同义 |
| `locations[].index` | `["index.html","index.htm"]` | 空列表 → warn(目录请求必然 404) |

## 校验规则

`orbweb check -c <file>` 依次跑四道:解析 + include 合并(`Config::load`)→ 语义校验(`Config::validate` + `validate_features` + `validate_limits`)→ 每个 listener 建一次路由表(`SiteTable::build`,与运行时同一份代码)→ 解析每个 listener 的证书(`main.rs::preflight(cfg, false)`,**不绑端口**,因为运行中的实例已经占着)。

输出形态:

- **stdout** 是摘要(顺序固定),每个 listener 一行 `listen <id>  <addr>  plain|tls`,每个 upstream 一行 `upstream <name>  <N> server(s)  <RoundRobin|Random|IpHash>  health check <Http|Tcp>|passive only`,再每个 listener 一行 `listener <id> routes <N> site(s)`,再一行 `mime types  <路径>` 或 `mime types  compiled into the binary  (<N> extension(s))`(类型表不在 YAML 里,`check` 直接说清现在用的是哪份),最后一行 `<S> site(s), <U> upstream(s), <L> listener(s): configuration is valid`。
- **stderr** 只有 error,每行统一前缀 `orbweb: `。**warning 走 stdout,不写日志**(2026-12-30 改,`config.rs::say_warnings_on_stdout`):
  unit 里 `ExecStartPre=orbweb check`、`ExecReload=orbweb reload`,它们的输出也进 journal,以前一次 `systemctl restart`
  同一句警告要落两条(部署机实测 2 条,一天重启攒出 475 条)。现在 `check`/`reload` 把警告原样打在 stdout,守护进程
  那份带时间戳与级别的照旧只由服务进程写一条。
- **退出码**:只有 `0`(有效)与 `1`(至少一条 error)。校验是收集式的,一次跑完列出**全部** error;warning 不影响退出码,`check` 通过但有 warning 照样退出 0。

### 解析与合并阶段

| 触发 | 原文(带 `orbweb: ` 前缀) |
| --- | --- |
| 文件读不到 | `<file>: <io 错误>` |
| YAML 解析失败 / 未知顶层键 / 类型不对 | `<file>: <serde 报文>`(见「`deny_unknown_fields` 的后果」) |
| include 目标不存在或不是目录/不可读 | `<file>: include <inc>: No such file or directory (os error 2)` |
| 两个文件同一个 listener id | `<file>: duplicate listen id \`web\`` |
| 两个文件同一个 upstream 名 | `<file>: duplicate upstream \`app\`` |
| 两个文件同一个站点名 | `<file>: duplicate site \`app\`` |

### `validate()`

| 触发 | 原文 |
| --- | --- |
| 没有任何 listener | ``no `listen` endpoint defined`` |
| 没有任何站点 | ``no `sites` defined`` |
| `server.max_retries` 为 0 | `server.max_retries counts attempts including the first, so it must be >= 1` |
| `server.watch_config` < 250ms | `server.watch_config must be >= 250ms` |
| listener 缺 `id` | `` `listen` entry needs a non-empty `id` `` |
| listener id 重复 | ``duplicate listen id `web` `` |
| `addr` 不是数字 `IP:port` | ``listen `web`: `addr` must be a numeric IP:port, got `example.com:80` `` |
| 两个 listener 同一个 `addr` | ``listen `web`: `addr` `0.0.0.0:80` is already used by another listener`` |
| `tls` 里 `cert`/`key` 为空 | ``listen `web`: tls `cert` is required`` |
| `tls` 的证书文件不存在 | ``listen `web`: tls cert file not found: /etc/orbweb/certs/example.crt`` |
| `real_ip_from` 的某一项解析失败 | ``listen `web`: `real_ip_from` entry `10/8` is not an IP, a CIDR like 10.0.0.0/8, or `all` `` |
| `connection_read_buffer` 小于 1024 字节 | ``listen `web`: `connection_read_buffer` must be at least 1024 bytes, `512` is 512`` |
| upstream 没有后端 | ``upstream `app`: no servers`` |
| 同池内后端地址重复 | ``upstream `app`: duplicate server `10.0.0.11:8080` `` |
| 后端地址少了端口 | ``upstream `app`: server `backend.internal` needs a `:port` (port 0 is not usable)`` |
| 后端地址写了 scheme | ``upstream `app`: server `https://backend.internal:8080` must be `host:port` without a scheme`` |
| 裸 IPv6 没加方括号 | ``upstream `app`: server `::1:8080` looks like an IPv6 literal; write it as `[::1]:8080` `` |
| 域名解析不出地址(建池时) | ``upstream `app`: resolving `backend.internal`: No such host is known`` |
| `weight` 越界 | ``upstream `app`: weight must be 1..=1000, got 0`` |
| `tls` + `verify_cert` 而没有可用的 `sni` | ``upstream `app`: TLS certificate verification is now enabled by default; configure a DNS `sni` matching the certificate before upgrading`` |
| `retries` 越界 | ``upstream `app`: `retries` must be 0..=10`` |
| 某个超时为 0 | ``upstream `app`: `connect_timeout` must be > 0``(`read_timeout`/`write_timeout` 同形) |
| 探针周期太短 | ``upstream `app`: health check `interval` must be >= 100ms`` |
| `fall`/`rise` 为 0 | ``upstream `app`: health check `fall`/`rise` must be >= 1`` |
| HTTP 探针 `path` 不以 `/` 开头 | ``upstream `app`: health check `path` must start with `/` `` |
| HTTP 探针 `path` 不能作请求目标 | ``upstream `app`: health check `path` `/a b` is not a usable request target`` |
| 探针端口为 0 | ``upstream `app`: health check `port` must be 1..=65535`` |
| 被动 `fall` 为 0 | ``upstream `app`: passive `fall` must be >= 1`` |
| 熔断错误率越界 | ``upstream `app`: `circuit.error_rate` 要在 (0, 1] 之间,实得 1.5`` |
| 熔断样本下限太小 | ``upstream `app`: `circuit.minimum_requests` 至少是 2 —— 只有一发样本时「错误率 100%」这句话没有内容`` |
| 熔断探测数为 0 | ``upstream `app`: `circuit.probes` 至少是 1 —— 0 条探测等于开闸以后再也出不来`` |
| 熔断窗口或开闸时长为 0 | ``upstream `app`: `circuit.window` 与 `circuit.open_for` 都不能是 0(0 秒的窗口每发都是新的,0 秒的开闸等于没熔断)`` |
| 站点没有 `name` | ``a `sites` entry needs a `name` `` |
| 站点名重复 | ``duplicate site `app` `` |
| `challenge: alpn01` 的站点没有 TLS listener | ``site `app`: `challenge: alpn01` needs one TLS listener for the CA to dial on port 443, and every listener it names speaks plaintext`` |
| `challenge: dns01` 没配 `dns_command` | ``server.auto_tls: `challenge: dns01` needs `dns_command`: the program that writes the `_acme-challenge` TXT record`` |
| `dns_command` 是相对路径 | ``server.auto_tls: `dns_command` hooks/dns01.sh must be an absolute path`` |
| `dns_command` 打不开 / 不是文件 | ``server.auto_tls: `dns_command` /usr/local/bin/dns01.sh: No such file or directory (os error 2)`` |
| 站点既无 `server_names` 也非兜底 | ``site `app`: needs `server_names`, or `default_site: true` to catch unmatched hosts`` |
| 站点没绑 listener | ``site `app`: `listen` must name at least one listener`` |
| 站点引用了不存在的 listener id | ``site `app`: unknown listen id `web443` `` |
| 通配名不合法(`*.`、`*x`) | ``site `app`: bad wildcard server name `*.example`` |
| 正则名编译失败 | ``site `app`: bad regex server name `~^api(`: <regex 错误>`` |
| 站点没有 location | ``site `app`: no `locations` `` |
| location 的正则编译失败 | ``site `app` location #2: bad regex `^/v[0-9+`: <regex 错误>`` |
| 非正则 location 的 `path` 不以 `/` 开头 | ``site `app` location #0: `path` must start with `/`, got `assets/` `` |
| 同站点内 `(match, path)` 重复 | ``site `app` location #1: duplicate `match`/`path` pair `PrefixStop /api` ``(`match` 用 `Prefix`/`Exact`/`PrefixStop`/`Regex` 拼写) |
| `upstream` 与 `return` 同时写 | ``site `app` location #0: `upstream` and `return` are mutually exclusive`` |
| 四个动作一个都没有 | ``site `app` location #0: one of `upstream`, `return`, `root`/`alias` or `rewrite` is required`` |
| `upstream` 名字不存在 | ``site `app` location #0: unknown upstream `app` `` |
| `return` 状态越界 | ``site `app` location #0: `return` status must be 200..=599, got 100`` |
| `return.content_type` 非法 | ``site `app` location #0: `return` `content_type` `a`` + 换行 + ``b` is not a valid header value``(值里的控制字符会原样打进报文) |
| 任一头名非法 | ``site `app` location #0: `X Header` is not a valid header name`` |
| `host_rewrite` 非法 | ``site `app` location #0: `host_rewrite` value `a b` is not a valid host`` |
| 同一 listener 上多个兜底站点 | ``listener `web` has more than one default site: a, b`` |

### `validate_features()`

| 触发 | 原文 |
| --- | --- |
| 站点 `max_body_size` 解析失败 | ``site `app`: `max_body_size` unknown size unit `x` in `10x` `` |
| location `max_body_size` 解析失败 | ``site `app` location #3: `max_body_size` `1.5m` is not a size`` |
| `error_page` 两个都写了 / 两个都没写 | ``site `app`: error_page #0: `file` and `body` are mutually exclusive`` / ``…: needs `file` or `body` `` |
| `error_page` 的码不在 400..=599 | ``site `app`: error_page #0: status `200` is out of range: an error page covers 400..=599`` |
| `error_page` 的整段写错 | ``site `app`: error_page #0: unknown status class `9xx` `` |
| `error_page` 的文件读不到 | ``site `app`: error_page #0: cannot read `errors/50x.html`: No such file or directory`` |
| `access` 条目不是恰好一个 `allow`/`deny` | ``site `app`: each `access` entry needs exactly one of `allow` or `deny` `` |
| 上面三条写在 location 上 | 同一条消息,前缀变成 ``site `app` location #0: `` |
| `access` 值不是 IP/CIDR/`all`/`any` | ``site `app`: `access` value `10.0.0/8` is not an IP, a CIDR like 10.0.0.0/8, or `all` `` |
| `basic_auth.realm` 为空 | ``site `app`: `basic_auth.realm` is required`` |
| `basic_auth.realm` 含控制字符 | ``site `app`: `basic_auth.realm` must not contain control characters`` |
| `basic_auth.file` 不存在 | ``site `app`: `basic_auth.file` not found: /etc/orbweb/htpasswd`` |
| `root` 与 `alias` 同时写 | ``site `app` location #3: `root` and `alias` are mutually exclusive`` |
| 动作键一个都没有(`validate_features` 侧的同一判定) | ``site `app` location #3: needs one of `upstream`, `return`, `root`/`alias` or `rewrite` `` |
| 动作键写了两个以上 | ``site `app` location #3: `upstream`, `return` and `root`/`alias` are mutually exclusive`` |
| `autoindex` 没有 `root`/`alias` | ``site `app` location #3: `autoindex` needs `root` or `alias` `` |
| `fallback` 形状不对 | ``site `app` location #3: `fallback` must be an absolute path inside the base without `.`, `..` or empty segments (got `../outside.html`)``(一条链里逐环查,`got` 里是那一环) |
| `fallback` 是空列表 | ``site `app` location #2: `fallback` is an empty list, there is nothing to fall back to`` |
| `fallback_scope` 取值拼错 | ``sites[0].locations[0].fallback_scope: unknown variant `asset`, expected `routes` or `all` at line 7 column 73``(它是普通 enum 不是 `untagged`,所以点名到键路径与实际取值,见本文「报错形状」的口径) |
| `fallback` 配在不发文件的 location | ``site `app` location #1: `fallback` needs `root` or `alias` `` |
| `cache.default_ttl` > `cache.max_ttl` | ``site `app` location #1: `cache.default_ttl` 7200s exceeds `cache.max_ttl` 3600s, entries will live at most the shorter of the two`` |
| `alias` 配 `match: regex` | ``site `app` location #3: `alias` cannot be used with `match: regex`, the matched pattern is not a prefix to replace; use `root` `` |
| `rewrite` 目标为空 | ``site `app` location #3: `rewrite` target is empty`` |
| `rewrite` 目标既不以 `/` 开头也无 scheme | ``site `app` location #3: `rewrite` target `example.com/x` must start with `/` or a scheme`` |
| 内部重写的目标带了主机名 | ``site `app` location #3: `rewrite: https://x/y` names a host, which only a redirect can honour; write `rewrite: {to: https://x/y, status: 302}` `` |
| `rewrite.status` 不是跳转码 | ``site `app` location #3: `rewrite.status` must be 301/302/303/307/308, got 300`` |
| `cache.max_bytes` 解析失败 | ``server.cache: `max_bytes` unknown size unit `x` in `256x` `` |
| `cache.max_object_size` 解析失败 | ``server.cache: `max_object_size` `8.5m` is not a size`` |
| `max_object_size` > `max_bytes` | ``server.cache: `max_object_size` 8m exceeds `max_bytes` 4m, so no response of that size can ever be stored`` |
| `cache.dir` 指向的不是目录 | ``server.cache: `dir` tmp/cache_check.sh is not a directory`` |
| `cache.dir` 配了但缓存是关的(warning) | ``server.cache: `dir` tmp/cache_disk_dir names a directory but `max_bytes` is 0, so the response cache is off and nothing will ever be written to it`` |
| `cache.dir` 只读(warning) | ``server.cache: `dir` tmp/ro_dir is read-only, so nothing will ever be written to it`` |
| `file_cache` 写法不对 | ``server: `file_cache` unknown size unit `lots` in `lots` `` |
| `admin.listen` 既不是数字 `IP:port` 也不是 `unix:/path` | ``server.admin: `listen` must be a numeric IP:port or `unix:/path`, got `localhost:8088` `` |
| `admin.listen` 写成 `unix:` 后面没有路径 | ``server.admin: `listen` is `unix:` with no path behind it`` |
| `admin.allow` 里一项解不出 | ``server.admin: `allow` entry `nope` is not an IP address, a CIDR block or `all` `` |
| `admin.real_ip_from` 里一项解不出 | ``server.admin: `real_ip_from` entry `loopback` is not an IP, a CIDR like 10.0.0.0/8, or `all` `` |
| `admin.password` 是空串 | ``server.admin: `password` is empty; drop the key to have a random one generated at start-up`` |
| `admin.listen` 撞上某个 listener | ``server.admin: `0.0.0.0:80` is already bound by listen `web` `` |
| `next_upstream.statuses` 里有越界状态 | ``upstream `app`: `next_upstream.statuses` entry 302 must be 400..=599`` |

### `validate_limits()`

`{站点}` 是 `site \`名字\``。

| 触发 | 原文 |
| --- | --- |
| `limits.rate: 0` | ``site `app`: `limits.rate` must be >= 1`` |
| `limits.concurrent: 0` | ``site `app`: `limits.concurrent` must be >= 1`` |
| `limits.status` 越界 | ``site `app`: `limits.status` must be 400..=599, got 200`` |
| `limits` 里 `rate`/`concurrent` 都没给 | ``site `app`: `limits` needs at least one of `rate` or `concurrent` `` |

### 建表与预检(`check` 专属)

| 触发 | 原文 |
| --- | --- |
| 同一 listener 上两个站点抢同一个名字 | ``listener `web`: server name `*.example.com` is claimed by both `a` and `b` ``(精确名直接是名字,正则带 `~` 前缀) |
| 站点名为空(在 listener 上) | ``site on listener `web` has an empty name`` |
| 头值在建表时被拒 | ``site `app`: response_headers: header `X-Bad` has an invalid value: failed to parse header value``(前缀是出问题的键名:`request_headers`/`append_request_headers`/`response_headers`/`clear_*` 之一) |
| 证书/key 解析失败 | `listen web: tls settings: <rustls/pingora 报文>` |

### warning 全表

warning 不拦启动,`check` 也照样退出 0,但每一条都意味着「配置和运维以为的效果不一样」:

| 触发 | 原文 |
| --- | --- |
| fragment 里写了 `server:` | `<file>: `server` is only honoured in the entry file, ignored here` |
| 单后端配 `ip_hash` | ``upstream `app`: algorithm `ip_hash` with a single server`` |
| `tls: true` 而无 `sni` | ``upstream `app`: tls without `sni`, falling back to the backend address (RFC 6066 forbids IP literals as SNI)`` |
| `retries` 超过全局上限 | ``upstream `app`: `retries: 4` only takes effect with `server.max_retries` >= 5 (it counts attempts, first included), the global cap wins`` |
| 非 tls 配了 `sni` | ``upstream `app`: `sni` is ignored unless `tls: true` `` |
| tcp + tls 探针没有 `sni` | ``upstream `app`: tls tcp health check without `sni` will not verify a name`` |
| 某个 upstream 没有主动检查 | ``upstream `app`: no active health check, only passive connect-failure marking`` |
| **所有** upstream 都没有主动检查 | `no upstream has an active health check: a dead backend keeps receiving traffic until a request fails` |
| `stale_while_revalidate` > `max_ttl` | ``site `app` location #0: `cache.stale_while_revalidate` 10800s exceeds `cache.max_ttl` 3600s: a stored entry is never older than `max_ttl`, so the window is effectively the shorter of the two`` |
| `stale_if_error` > `max_ttl` | ``site `app` location #0: `cache.stale_if_error` 7200s exceeds `cache.max_ttl` 3600s: a stored entry is never older than `max_ttl`, so the window is effectively the shorter of the two`` |
| 非 upstream location 上开了 `cache` | ``site `app` location #1: `cache` has no effect here, only `upstream` responses are stored`` |
| `index` 清空且 `autoindex` 关 | ``site `app` location #5: no `index` file and `autoindex` off, directory requests will 404`` |
| 跳转目标是相对路径 | ``site `app` location #4: redirect target `/new` is relative, some clients require an absolute URL`` |
| `next_upstream.statuses` 配了但 `retries: 0` | ``upstream `app`: `next_upstream.statuses` has no effect with `retries: 0` `` |
| `admin.password` 短于 12 字符 | ``server.admin: `password` is only 8 characters; a generated one is 24`` |
| `admin.allow` 写成空列表 | ``server.admin: `allow` is empty, so every request but `/healthz` is refused`` |
| `admin.allow` 配在 unix socket 上 | ``server.admin: `allow` checks source addresses and a unix socket has none; the socket's own permissions are the access control`` |
| 某个 listener 的兜底站点被 `enabled: false` 关掉,且它没有别的兜底 | ``listener `web`: its default site(s) app are `enabled: false`, so hosts that match no name get orbweb's own 404`` |
| `ui: true` 而这个二进制没有页面(只在 `--no-default-features` 的构建里出现) | ``server.admin: `ui` is on, but this binary was built without the embedded page (cargo build --no-default-features); /ui/ will answer 404`` |
| `dns_command` 存在但没有可执行位 | ``server.auto_tls: `dns_command` /usr/local/bin/dns01.sh has no execute bit, every order will fail to start`` |
| `auto_tls` 站点只有通配名,却是 HTTP-01 | ``site `app`: `auto_tls` needs at least one issuable name in `server_names`: `*.example.com` needs `server.auto_tls.challenge: dns01` and a `~` regex names a set, not a certificate`` |
| `auto_tls` 站点在 HTTP-01 下没有明文 listener | ``site `app`: `auto_tls` needs one plain (non-TLS) listener for the HTTP-01 validation, and every listener it names terminates TLS`` |
| `fallback` 指的入口文件不在(根在) | ``site `app` location #0: `fallback` `/var/www/dist/index.html` is not a file, every miss here will still 404`` |
| `fallback` 一条链一个都不在(根在) | ``site `app` location #1: no `fallback` file exists, every miss here will still 404: /var/www/dist/de/index.html, /var/www/dist/index.html``(链里缺几环是常态,只有全缺才说) |
| `fallback_scope` 配在没有 `fallback` 的 location | ``site `app` location #2: `fallback_scope` has nothing to scope -- this location has no `fallback` `` |
| `redirect_https` 的站点没挂明文 listener | ``site `app`: `redirect_https` has nothing to redirect: every listener it names terminates TLS, so no plaintext request ever reaches this site`` |
| `redirect_https` 的 location 所在站点没挂明文 listener | ``site `app` location #0: `redirect_https` has nothing to redirect: every listener the site names terminates TLS, so no plaintext request ever reaches this location`` |
| `ai_proxy` 两个密钥字段都不写(透传模式) | ``site `ai` location #0 `ai_proxy`: no `client_api_key_env`, so the client's own `Authorization` is handed to the upstream and this location does not restrict who may use it`` |
| `ai_proxy` 的密钥环境变量没有值 | ``site `ai` location #0 `ai_proxy`: environment variable `OPENAI_API_KEY` has no value in this process; starting or reloading this configuration refuses until it is set`` |
| `ai_proxy` 的 `base_url` 是明文 http | ``site `ai` location #0 `ai_proxy`: `base_url` is plaintext http://ai.internal.test/v1/, so the upstream credential crosses the network unencrypted`` |

另外两条与配置有关但只在**运行时**出现(`server.error_log`、`server.user`/`group` 在前景模式下不生效),原文与原因见 [05-operations.md](05-operations.md) 的前台与 daemon。

## 示例

### 最小可用

一个 listener、一个 upstream、一个静态目录加一个反代 location。`orbweb check -c conf/orbweb.yaml` 之外,这份也能直接过 `check`(会有两条「没有主动健康检查」的 warning,不影响退出码):

```yaml
server:
  threads: 4

listen:
  - id: web
    addr: "0.0.0.0:80"

upstreams:
  app:
    servers: ["10.0.0.11:8080", "10.0.0.12:8080"]

sites:
  - name: app
    server_names: [app.example.com]
    listen: [web]
    locations:
      - path: /assets/
        root: /srv/app/assets
      - path: /
        upstream: app
```

### 带注释的完整示例

每个可配字段出现一次、每行一句注释的那份在仓库里:`conf/full-example.yaml`。它由测试盯着两件事
—— `Config::load`、建表、站点证书读取全部通过,以及本文的每个键都在里面出现过一次。管理页
「配置说明」中间那节渲染的就是它,`GET /docs/config.example.yaml` 可以直接取原文。

它的 `check` 输出(在仓库根目录跑,0 error;warning 是那两份实例共有的三条):

```text
listen web  127.0.0.1:8080  plain
listen web-tls  127.0.0.1:8443  tls
upstream app-a  2 server(s)  RoundRobin  health check Http
upstream app-b  1 server(s)  RoundRobin  health check Tcp
upstream full-backend  2 server(s)  RoundRobin  health check Http
upstream full-legacy  2 server(s)  IpHash  passive only
upstream uploads  1 server(s)  RoundRobin  passive only
listener web routes 3 site(s)
listener web-tls routes 3 site(s)
mime types  conf/mime.types  (127 extension(s))
5 site(s), 5 upstream(s), 2 listener(s): configuration is valid
```

仓库自带的两份实例:`conf/orbweb.yaml` + `conf/conf.d/example.yaml` 是可跑的那套(后端指向
`127.0.0.1:9001/9002`);`conf/full-example.yaml` 是**每个可配字段都出现一次**、每行一句注释的
参考件,在仓库根目录 `orbweb check -c conf/full-example.yaml` 跑通(有一测试盯着它覆盖字段全表)。
