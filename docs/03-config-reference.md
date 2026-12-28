# 配置全量参考

本文是字段全表:每个字段的类型、默认值、校验与取值范围、生效方式。功能语义(匹配规则、状态码、响应头、日志字段)见 [04-features.md](04-features.md),调优建议与热加载/升级的操作步骤见 [05-operations.md](05-operations.md)。`orbweb check -c <file>` 会做本文「校验」列写到的全部检查,一次列出所有错误再退出 1。

所有字段名、默认值、报错原文都取自 `src/config.rs`(以及 `src/router.rs`、`src/main.rs` 里 `check` 会跑到的那两段),不是从别处推的。

**生效方式只有三种**,判定依据是 `src/reload.rs::structural_parts` 与 `src/pool.rs::Pools::apply` 实际覆盖的字段:

| 标记 | 含义 |
| --- | --- |
| 热加载 | `SIGHUP` / `orbweb reload` / Admin API 换表即生效,存量连接下一个请求就看到新值 |
| `--upgrade` | 在结构指纹里,reload 会拒绝并点名是哪几项;必须 `orbweb run --upgrade`(见 [05-operations.md](05-operations.md) 的热加载一节) |
| 启动 | **不在**结构指纹里,但承载它的服务对象只在启动时建立 —— reload 既不拒绝也不生效,只有新进程会读到它 |

## 文件与 include

一个入口文件(`orbweb.yaml`)+ 若干 fragment(`conf.d/*.yaml`)。每个 YAML 文件的顶层只有五个键(`config.rs::FileConfig`,带 `deny_unknown_fields`),全部可省略,所以 fragment 可以只写 `sites:`:

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `server` | 映射 | `{}`(= 各项默认值) | 只有**入口文件**里的 `server:` 生效;fragment 里写了会 warn `…: \`server\` is only honoured in the entry file, ignored here` 并整块丢弃 | 见 `server:` |
| `include` | 路径列表 | `[]` | 每项必须存在(文件或目录);见下 | 热加载 |
| `listen` | 列表 | `[]` | 全空 → error `no \`listen\` endpoint defined` | `--upgrade` |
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
orbweb: conf/orbweb.yaml: server: unknown field `threds`, expected one of `threads`, `daemon`, `pid_file`, `upgrade_sock`, `mime_types`, `error_log`, `user`, `group`, `grace_period`, `max_retries`, `upstream_keepalive_pool_size`, `keepalive_requests`, `keepalive_time`, `watch_config`, `log_flush`, `access_log`, `cache`, `file_cache`, `admin`, `auto_tls` at line 2 column 3
orbweb: conf/orbweb.yaml: sites[0].limits: unknown field `rat`, expected one of `rate`, `burst`, `key`, `concurrent`, `status`, `retry_after` at line 4 column 7
```

两个坑:

- 六处 `untagged` enum 里的键错**不点名**拼错的键,只报「不匹配任何变体」:`servers` 的元素(`ServerEntry`)、`return` 的映射(`ReturnRule`)、`rewrite` 的映射(`RewriteRule`)、location 的 `cache` 映射(`LocationCache`)、location 的 `gzip` 映射(`LocationGzip`)、站点 `access_log` 的映射(`AccessLogSetting`)。例:`orbweb: …: sites[0].locations[0]: data did not match any variant of untagged enum LocationCache at line 9 column 9`。这是 `serde` 的限制:untagged 变体上 `deny_unknown_fields` 不生效,所以 `wieght: 5`、`{statuz: 418}`、`{max_tll: 1h}` 都落到这条。
- 路径前缀偶尔指错节点(实测:同一文件里 `listen:` 块在前时,`sites[0].limits` 的错被报成 `listen[0]`)。按 `unknown field \`…\`` 里的键名找更可靠。

## `server:`

进程级设置,喂给 pingora 的 `ServerConf`。除 `access_log`/`cache`/`admin`/`mime_types` 外全在结构指纹里。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `threads` | 整数 | `4`(`DEFAULT_THREADS`) | 无上下限校验;超过**这个进程能用到的 CPU 数**会 warn(`available_parallelism` 取亲和性掩码与 cgroup 配额里较小的那个,不是宿主机核数)。含义是**所有 listener 加起来**的预算:写了 `listen[].threads` 的口先从这里扣掉自己的份额,剩下的才按口数摊(`Config::worker_shares`,余数从前几个起每人 +1,每人最少 1),后台服务另各占 1 个。`0` 不报错,运行期按 1 用。为什么别超配额见 [05-operations.md](05-operations.md) 的默认值表 | `--upgrade` |
| `daemon` | bool | `false` | 无 | `--upgrade` |
| `pid_file` | 路径 | 未配 = `/tmp/orbweb.pid`(`DEFAULT_PID_FILE`) | 无校验;`orbweb reload` 靠它找进程 | `--upgrade` |
| `upgrade_sock` | 路径 | 未配 = `/tmp/orbweb.sock`(`DEFAULT_UPGRADE_SOCK`) | orbweb 在**给旧进程发信号之前**预检 pingora 接收端的三条硬约束:父目录要存在且可写、路径 ≤107 字节、那个名字上不能是普通文件(pingora 会**无条件 `unlink`** 它)—— 不满足就退出并说明是哪一条,旧进程原样继续服务,而不是 panic 在它排空的路上。旁边另建一个 `<path>.lock`(0600,内容为空)把两次交接隔开,同一时刻只有一个 `--upgrade` 在交接。建出来的 socket 本身是 pingora 给的 `0666`(本机任何用户都能连上去收走监听 fd),所以路径要放在服务用户自己的目录下。只被 `--upgrade` 用 | `--upgrade` |
| `mime_types` | 路径 | 未配 = `/etc/orbweb/mime.types`(`DEFAULT_MIME_TYPES`) | 那个文件**不存在**时安静地用编进二进制的同一份(`conf/mime.types`,127 个扩展名),所以容器与开发机上什么都不用配;**自己指的路径**不存在 → error(写了路径却读了另一张表,就是「写了没生效」);读得到但解析不过 → error 并点名行号;空串 = 只用编进来的那份。相对路径按入口文件的目录算。格式与三条口径见下面「扩展名 → `Content-Type`」 | 热加载 |
| `error_log` | 路径 | 未配 = stderr | 无校验;只在 `daemon: true` 时被 pingora 读,前景模式会 warn | `--upgrade` |
| `user` | 字符串 | 未配 = 不换账号 | 无校验;只在 `daemon: true` 时生效 | `--upgrade` |
| `group` | 字符串 | 未配 = 不换组 | 同上 | `--upgrade` |
| `grace_period` | 时长 | `15s` | 无上下限校验;systemd 的 `TimeoutStopSec` 必须明显大于它 | `--upgrade` |
| `max_retries` | 整数 | `3` | **含第一次尝试**,`>= 1`;`0` → error。upstream 的 `retries + 1` 超过它会 warn | `--upgrade` |
| `upstream_keepalive_pool_size` | 整数 | `128` | 无校验。pingora 0.9 起所有线程共用**一个全局 LRU**,容量是 `这个值 × server.threads`(`pingora-core/src/connectors/mod.rs` 里 `saturating_mul(threads)`),所以 128 配 4 线程是**总共 512 条**,不是每线程 512 条 | `--upgrade` |
| `upstream_connect_offload` | 映射 `{pools, threads}` | 未配 = 关 | 两个都得 `>= 1`,否则 error —— pingora 任一半为 0 就整段不启用。把**回源建连**(TCP,以及 `upstreams.*.tls` 那半的 TLS 握手)从 worker 线程摘到专用线程池,总线程数 `pools × threads` | `--upgrade` |
| `downstream_tls_offload` | 映射 `{pools, threads}` | 未配 = 关 | 同上。摘的是**下行 TLS 握手**:pingora 只在调用 `set_offload_threadpool_from_server_conf` 时才认这对值,orbweb 建 TLS listener 时逐口调用它 | `--upgrade` |
| `downstream_header_timeout` | 时长 | `30s` | 非零;HTTP/1 请求头的绝对期限,也用于 HTTP/2 连接前言。HTTP/2 活跃兄弟流期间未完成的 HEADERS/CONTINUATION 暂不受逐流期限保护 | `--upgrade` |
| `downstream_body_timeout` | 时长 | `60s` | 非零;请求体读取无进展期限,应用背压暂停读取期间不计时 | `--upgrade` |
| `downstream_write_timeout` | 时长 | `60s` | 非零;下游写无进展期限。HTTP/2 共享连接的底层 socket 写入尚不受独立期限保证 | `--upgrade` |
| `downstream_idle_timeout` | 时长 | `60s` | 非零;下游空闲连接期限,与请求头期限分开 | `--upgrade` |
| `keepalive_requests` | 整数 | `1000` | 无校验;`0` = 不限(pingora 自己的默认)。数的是**下游**一条连接总共服务多少个请求,与 nginx 的 `keepalive_requests` 同义:第 N 个响应带 `Connection: close`。为什么要封顶见 [11-roadmap.md](11-roadmap.md) 的「下游空闲连接不超时」 | `--upgrade` |
| `keepalive_time` | 时长 | `1h` | 无校验;`0` = 不限。一条**下游**连接的总寿命,从 `accept()` 算起:跨过这条线的请求正常答完,响应带 `Connection: close`,连接随后收尾 —— 与 nginx 的 `keepalive_time` 同义,也是它的默认值。判的是年龄而不是空闲:一条连接安静坐了一小时再来一个请求,那个请求就是最后一个。只有 HTTP/1 生效(HTTP/2 那边 pingora 没有 GOAWAY 的入口,`set_keepalive` 是空操作)。为什么要封顶见 [11-roadmap.md](11-roadmap.md) 的「下游空闲连接不超时」 | `--upgrade` |
| `watch_config` | 时长 | 未配 = 关 | `>= 250ms`,否则 error | `--upgrade` |
| `log_flush` | 时长 | 未配 = `1s` | 无上下限校验。高压下队列不排空时,缓冲日志行的最大滞留时间(nginx 的 `flush=…`);空闲时队列排空即落盘,`tail -f` 不等它。写线程随服务构建启动,改动要 `--upgrade` | `--upgrade` |
| `access_log` | 映射 | 见下 | 见下 | **热加载** |
| `cache` | 映射 | `max_bytes: 256m` / `max_object_size: 4m` / `dir: ""` | 见 `server.cache` | `--upgrade` |
| `file_cache` | 字节数 | 未写 = 关 | 写法同 `parse_byte_size`(`8m`、`64k`);`0` 与不写一样。写了它,静态路径多一张表:一次就读得完的小文件,整份字节连 metadata 一起记住 1 秒,窗口之内那个请求**一个文件系统调用都不做**。代价是被就地改写的文件最多旧 1 秒,`ETag`/`Last-Modified` 与字节一起旧(不会一半新一半旧);装不进预算先扔过期的,还是装不下就整表重开。nginx 的同类 `open_file_cache` 存描述符与 stat、默认 60s,同样不写指令就没有。它随服务一次性分配,所以 reload 日志里也打一条 `file cache: N of M bytes held`。静态那一格每请求 CPU 从这里少 3.5–5.5 µs(见 [WORKLOG.md](../WORKLOG.md) 的 6.18) | `--upgrade` |
| `admin` | 映射 | 未配 = 完全不开 | 见 `server.admin` | 启动 |
| `auto_tls` | 映射 | 未配 = 不自动签发 | 见 `server.auto_tls` | 启动 |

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

配了它才有 ACME:站点再用自己的 `auto_tls: true` 领证。CA、账户、状态目录都在 `acme` 服务建立时读一次,改它们要 `orbweb run --upgrade`(指纹项 `server.auto_tls` 会点名拒绝 reload)。字段与语义见 [08-tls-acme.md](08-tls-acme.md)。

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

一个监听端点;站点用 `listen: [<id>]` 挂上去。结构指纹只含 `(addr, tls, connection_read_buffer, threads)` 加上条目本身的增删 —— 换地址、换证书、换每连接读缓冲、改线程数、增删 listener 要 `--upgrade`,其余字段(如 `real_ip_from`)热加载就生效。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `id` | 字符串 | 必填(缺省空串 → error) | 非空;全局唯一;改 id = 删一个再加一个 | `--upgrade` |
| `addr` | `IP:port` | 必填 | 必须能解析成 `SocketAddr`:**数字 IP + 端口**,不接受域名、不接受省略端口、不接受 `unix:`;同一 `addr` 只能有一个 listener | `--upgrade` |
| `tls` | 映射 | 未配 = 明文 | 见下 | `--upgrade` |
| `tls.cert` | 路径 | 未配 = error | 相对所在文件解析;必须存在;`check` 还会用 `TlsSettings::intermediate` 真解析一次。它只回答**不带 SNI** 的连接和它自己 SAN 里的名字,不再替这个 listener 上任何「名字没有证书」的连接兜底 | `--upgrade` |
| `tls.key` | 路径 | 未配 = error | 同上 | `--upgrade` |
| `tls.h2` | bool | `true` | 这个 TLS 口在 ALPN 里给不给 `h2`。给了而客户端不接,自己退回 `http/1.1`;关掉就是只报 `http/1.1`。ALPN 在 ClientHello 里就定了,早于按 SNI 找站点,所以它只能是口上的属性:同一个口上所有站点共用一次协商结果,想让某个站点只走 h1 就给它一个自己的 `tls.h2: false` 的口。明文口没有这个键(没有 ALPN 可谈,h1 与 h2c 都收)。监听口页的「协议」列与「改协议」按钮写的就是它 | `--upgrade` |
| `threads` | 整数 | 未配 = 摊 `server.threads` | `>= 1`,`0` → error。这个口自己的 worker 线程数:显式值**先从 `server.threads` 的预算里扣掉**,剩下的才摊给没写这个键的口(每人最少 1,所以显式值能把总数顶到预算之上,`check` 会按真实总数比 CPU 配额)。每个口的线程只服务自己那个口的 accept、握手与请求处理,不跨口漂移,所以按活分就对了:`:80` 只做 `redirect_https` 给 1,`:443` 拿剩下全部。监听口页的「线程」列显示的就是它(取 `GET /status`,报在跑的数),「改线程」按钮写的也是它,见 [09-web-ui.md](09-web-ui.md) | `--upgrade` |
| `real_ip_from` | 字符串列表 | 未配 = 谁都不信 | IP、CIDR 或 `all`;无效 → error。列出的对端可以提供 `X-Forwarded-For`;IPv4 前缀小于 /24、IPv6 小于 /64(含 `all`)→ warn。仅信任实际的代理地址,见 [04-features.md](04-features.md) 的「客户端地址」 | 热加载 |
| `connection_read_buffer` | 字节数 | `16k` | 写法同 `parse_byte_size`(`16k`/`64k`/`1m`);`< 1024` 字节 → error;TLS 口上 `< 16k` → warn(一个 TLS 记录就是 16 KiB,比它小就把每条记录拆成几次读)。这是**每条连接**的读缓冲,连接一被 accept 就分配、空闲也占着:pingora 自己的默认 64 KiB 在这里量出来是每条空闲连接 91.3 KiB,16 KiB 是 43.2 KiB,而静态 keepalive 的吞吐在噪声里没动(见 [WORKLOG.md](../WORKLOG.md) 的 6.17)。请求头特别大(几 KiB 的 cookie)或者嫌大缓冲碍事的,都可以在这儿改 | `--upgrade` |

`tls.cert/key` 用于不带 SNI 的连接和证书 SAN 覆盖的名称;未被证书仓库覆盖的名称不会用无关证书冒充。站点可通过 `sites[].tls` 配置证书,也可使用 `sites[].auto_tls` 自动签发;同端口按 SNI 选择证书,机制与限制见 [08-tls-acme.md](08-tls-acme.md)。

## `upstreams:`

映射:键是 upstream 名,值是该组的配置。`locations[].upstream` 按名字引用;引用了不存在的名字是 error。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `servers` | 条目列表 | `[]` | 空 → error `no servers`;见下 | **热加载** |
| `algorithm` | `round_robin` \| `random` \| `ip_hash` \| `least_conn` | `round_robin` | 只有这四个值,没有 `weighted`;单后端配 `ip_hash` 只 warn | `--upgrade` |
| `tls` | bool | `false` | 与后端讲 TLS | 热加载 |
| `sni` | 字符串 | 未配 | TLS 校验启用时须显式配置有效 DNS 名称;明文连接配置它会告警 | 热加载 |
| `verify_cert` | bool | `true` | TLS 默认验证证书链与名称;校验启用时须显式配置 `sni`。显式关闭校验不安全,会产生警告 | 热加载 |
| `ca_file` | 路径 | 未配 = 系统信任根 | 可选的上游 TLS 私有 CA PEM;路径相对声明它的配置文件解析,不可用或无效时拒绝配置 | 热加载 |
| `h2` | bool | `false` | 允许对后端讲 HTTP/2(ALPN `h2,h1`)。ALPN 只在 TLS 上存在,所以 `tls: false` 时这个开关只是不改行为(`tmp/h2_check.sh` 两种都断言了);后端页的「协议」列会把这种组合标黄,「改协议」按钮写的就是它 | 热加载 |
| `connect_timeout` | 时长 | `3s` | `0s` → error | 热加载 |
| `read_timeout` | 时长 | `30s` | `0s` → error;`Upgrade` 隧道也受它管(空闲超过就断),WebSocket 站点必须设得大于客户端 ping 间隔,见 [04-features.md](04-features.md) 的隧道一节 | 热加载 |
| `write_timeout` | 时长 | `30s` | `0s` → error | 热加载 |
| `retries` | 整数 | `2` | `0..=10`,超出 error;`retries + 1 > server.max_retries` → warn(全局上限赢);配了 `next_upstream.statuses` 而 `retries: 0` → warn「has no effect」 | 热加载 |
| `health_check` | 映射 | 未配 = **没有主动检查**(warn) | 见下 | `--upgrade` |
| `passive` | 映射 | 未配 = `{enabled: true, fall: 3, fail_timeout: 10s}` | 见下 | 热加载 |
| `next_upstream` | 映射 | 未配 = 不因状态换后端 | 见下 | 热加载 |

upstream 名本身(增、删)是 `--upgrade`:池是一个服务对象,`Pools::apply` 遇到新名字直接回 `upstream \`app\` is new; apply with \`orbweb run --upgrade\``,遇到消失的名字回 `upstream \`app\` was removed; apply with \`orbweb run --upgrade\``。

### `servers` 的两种写法

```yaml
servers:
  - "10.0.0.11:8080"            # 等价于 weight: 1
  - addr: "10.0.0.12:8080"
    weight: 3
```

| 写法 | 字段 | 默认 | 校验 |
| --- | --- | --- | --- |
| 字符串 | 整个条目 = `addr` | — | 必须是数字 `IP:port`;同池内地址重复 → error |
| 映射 | `addr` | 必填 | 同上 |
| 映射 | `weight` | `1` | `1..=1000`,越界(含 `0`)→ error |

没有域名(必须能 `parse::<SocketAddr>()`)、没有 unix 套接字、没有备份后端(`backup`)、没有 `max_conns`。`weight` 由 `round_robin` 与 `random` 直接生效,`ip_hash` 按 ketama 虚拟点分布。

### `health_check`

整块(含 `enabled` 与其中任意一个字段)在结构指纹里:探针由后端池那个后台服务持有。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `true` | `false` 时其余字段一概不校验,也不发探针 | `--upgrade` |
| `type` | `tcp` \| `http` | `tcp` | 配置键是 `type`(对应 `HealthCheckConfig.kind`) | `--upgrade` |
| `path` | 字符串 | `/` | `type: http` 时必须 `/` 开头,且能作为请求目标解析(含空格或 `#` 的会在这里被拦下,而不是等 `run` 建池时挂) | `--upgrade` |
| `host` | 字符串 | 未配 = `sni`,再退到第一个后端的主机名 | 无 | `--upgrade` |
| `interval` | 时长 | `10s` | `>= 100ms` | `--upgrade` |
| `fall` | 整数 | `2` | `>= 1` | `--upgrade` |
| `rise` | 整数 | `1` | `>= 1` | `--upgrade` |
| `tls` | bool | `false` | `type: tcp` 且 `tls: true` 而无 `sni` → warn | `--upgrade` |
| `sni` | 字符串 | 未配 | 无 | `--upgrade` |
| `port` | 整数 | 未配 = 用后端自身端口 | `1..=65535`(`0` → error) | `--upgrade` |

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
| `max_body_size` | 字节大小 | 未配 = 不限 | `parse_byte_size`;`0` = 不限;声明的长度超了先拒,chunked 在流式转发时逐块量(见 [04-features.md](04-features.md) 的「请求体上限」) | 热加载 |
| `redirect_https` | bool | `false` | 明文连接进来先答 `301 https://$host$request_uri`,TLS 连接照常走 `locations`;跳转跑在 `basic_auth`/`access`/location 匹配之前,方法不挑。`listen` 里一个明文 listener 都没有 → warn。TLS 不在 443 时 `$host` 去端口会跳错目标,那种部署用带 `status` 的 `rewrite` 自己写 | 热加载 |
| `redirect_https` | bool | `false` | 站点表里这一格是整站;location 上同名的一格只管**落进这条 location** 的请求:明文请求在网关(`basic_auth`/`access`)之前先答 `301 https://$host$request_uri`,TLS 请求照常服务。同一条 location 上写了带 `status` 的 `rewrite` 时以那条为准(它更具体)。站点级的那格先跑,两边都写就是站点说了算。`listen` 里一个明文 listener 都没有 → warn | 热加载 |
| `auto_tls` | bool | `false` | 需要 `server.auto_tls`;`server_names` 里至少一个可签发名(`*.` 要 DNS-01、`~` 是集合不是名字,都不行),否则 error;`listen` 里至少一个明文 listener 供 CA 回访,全是 TLS listener → error;那个 listener 端口不是 80 → warn | 热加载(改完下一次扫描就进签发队列,不用重启) |
| `tls` | `{cert, key}` | 未写 = 没有 | 别人签的证,按这个站点的 `server_names` 进 SNI 仓库(见 [08-tls-acme.md](08-tls-acme.md) 的「站点自己的证书」)。与 `auto_tls` 互斥;这个名字又被另一个 `auto_tls: true` 站点认领 → error;`server_names` 为空或含 regex 名 `~` → error(`*` 只 warn);文件读不到、key 与证不配对、证已过期 → error(`check` 就报,不等启动);站点写的名字不在 SAN 上 → warn | 热加载(换证与撤证都跟着 reload 走;要换的是 `listen[].tls` 才需要 `--upgrade`) |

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

一个 location 的全部键(`config.rs::LocationConfig`)。动作键 `upstream` / `return` / `root`|`alias` 三者**互斥且至少有一个**,或者只写 `rewrite`(重写后再匹配)。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `match` | `prefix` \| `exact` \| `prefix_stop` \| `regex` | `prefix` | 四个取值;优先级 `exact` > `prefix_stop` > `regex` > `prefix`,见 [04-features.md](04-features.md) | 热加载 |
| `path` | 字符串 | `/` | 非 `regex` 时必须 `/` 开头;`regex` 时必须能编译;同一站点内 `(match, path)` 组合不能重复 | 热加载 |
| `upstream` | 字符串 | 未配 | 必须指向已定义的 upstream | 热加载 |
| `return` | 整数 或 映射 | 未配 | 整数 = 状态码;映射 = `{status, body, content_type}`;状态 `200..=599`;`content_type` 必须是合法 header value | 热加载 |
| `request_headers` | 映射 | `{}` | 头名合法(见下);按名字**替换** | 热加载 |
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
| `fallback` | 路径或列表 | 未配 | 静态 location 的 `try_files`:请求没有落上任何文件时改发这个入口文件(深链 `/deep/route` 拿到 SPA 外壳)。也可以给一个列表,按写下的顺序逐级试,第一个存在的文件答复(`[/en/index.html, /index.html]`)。每一项都必须以 `/` 开头、相对 `root`/`alias`、不含 `.`/`..` 或空段(否则 error,报错点名是哪一项);没有 `root`/`alias` → error;空列表 → error;根在而**一个都不在** → warn。顺序 `index` → `autoindex` → `fallback`,整条链只走一遍,不递归 | 热加载 |
| `rewrite` | 字符串 或 映射 | 未配 | 字符串 = 内部重写;映射 = `{to, status}` 跳转。目标非空且 `/` 开头或含 `://`;内部重写含 `://` → error;`status` 只能 301/302/303/307/308;相对目标 → warn | 热加载 |
| `max_body_size` | 字节大小 | 未配 = 用站点值 | `parse_byte_size`;`0` = 解除站点上限;查法同站点级 | 热加载 |
| `connect_timeout` | 时长 | 未配 = 用 upstream 值 | `humantime_serde`(`300ms`、`5s`);`0s` → error;本条 location 不接后端(是 `return`/静态)→ warn(写了也不会被花掉) | 热加载 |
| `read_timeout` | 时长 | 未配 = 用 upstream 值 | 同上。等后端下一个字节 —— WebSocket 隧道上「空闲」就是一次不来的读,所以这一项对隧道要大于 ping 间隔 | 热加载 |
| `write_timeout` | 时长 | 未配 = 用 upstream 值 | 同上。等把请求交给后端 | 热加载 |
| `access` | 规则列表 | 未配 = 用站点名单 | 校验与站点级同一条(错误信息里带 `location #N`);写了就是**整份替换**站点那份名单,不与它合并 | 热加载 |
| `basic_auth` | 映射 | 未配 = 用站点那份 | 校验同站点级;`file` 相对配置文件定位 | 热加载 |
| `limits` | 映射 | 未配 = 用站点那份 | 校验同站点级;自己的 `limits` 用自己的桶(桶名 = `站点名 路径`),不花站点那份预算 | 热加载 |
| `cache` | `true`/`false` 或映射 | 未配 = 不缓存 | 见下 | 热加载 |
| `gzip` | `true`/`false` 或映射 | 未配 = 不压缩 | 见下 | 热加载 |

头名的合法定义(`valid_header_name`):`http::HeaderName::from_bytes` 装得下的都算 —— RFC 7230 的 token 字符(字母数字与 `!` `#` `$` `%` `&` `'` `*` `+` `-` `.` `^` `_` `` ` `` `|` `~`,不含空格),长度上限就是类型自己的 65535。`:` 开头被拒不是额外规则:`HeaderName` 把 `:method` 这类伪头放在另一张表里,本来就不当普通字段名收。头值在**建表时**解析成 `HeaderValue`,非法值是 `check`/启动错误而不是运行期丢头。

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

响应缓存的预算与存放处。整块在结构指纹里:存储随服务一次性打开,热加载不会重建缓存(所以 reload 日志里会打一条 `cache: N of M bytes held` 告诉你现在占了多少),换 `dir` 也一样要 `--upgrade`。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `max_bytes` | 字节大小 | `256m` | `parse_byte_size`;`0` = 全局关掉响应缓存;满了按 LRU 淘汰。配了 `dir` 时这是**磁盘**预算(算的是文件大小),内存里那份索引(键、meta、URL 文本,每条几 KB)另计 | `--upgrade` |
| `max_object_size` | 字节大小 | `4m` | `parse_byte_size`;**必须 <= `max_bytes`**,否则 error;超过它的响应照常流式转发、只是不存 | `--upgrade` |
| `dir` | 路径 | `""` | 空 = body 放内存(本键存在之前的行为);非空 = body 落成该目录下的文件,启动时不存在就创建(`create_dir_all`),存在但不是目录 → error。文件按 `{dir}/{键前两字节}/{键}-{标签哈希}` 分 256 片存放,重启后读回:解析不了的、以及 `Content-Length` 与文件里 body 长度不符的,当场删掉并计入启动日志的 `N unreadable files dropped`。**不做 fsync**:掉电可能丢最后写入的几条,不会发出半个 body | `--upgrade` |

## `server.admin`

控制 API。整块不写 = 一个监听口都不开。`listen`/`password`/`allow`/`real_ip_from`/`audit_log`/`ui` 都是启动时读一次(`AdminService` 与 `Applier` 在服务构造时拿走它们),所以 `server.admin` 在结构指纹里:改它 reload 会 `409` 并点名 `server.admin`,而不是回一个 `200` 却继续用旧密码 —— 要换得 `orbweb run --upgrade` 或重启。只有一个账号 `orbweb`,鉴权顺序是**来源地址 → 密码**,语义与端点见 [07-admin-api.md](07-admin-api.md)。

| 字段 | 类型 | 默认 | 校验与取值范围 | 生效方式 |
| --- | --- | --- | --- | --- |
| `listen` | `IP:port` 或 `unix:/path` | `127.0.0.1:18080` | TCP 必须为数字 `IP:port`,且不能与业务 listener 冲突;Unix socket 建为 `0600`。非回环 HTTP 监听产生安全警告,须配置明确密码并由可信 TLS 前置保护 | 启动 |
| `account` | 字符串 | `orbweb` | 那个唯一账号的名字。`check` 查形状:1-64 个 `A-Za-z0-9._+-@`、不能有空格,不对 → error(`server.admin: \`account\` \`two words\` is not an account name; use 1-64 characters of \`A-Za-z0-9._+-@\`, no spaces`),空串也一样(否则登录屏就在对一个空名字要密码)。它是**标签不是凭据**:登录只输密码,这个名字进启动行、`/whoami` 的 `name`、`POST /login` 的 `name`、审计行与页面顶栏。改名 = 改这一行再重启(结构性键),没有改名的接口 | 启动 |
| `password` | 字符串 | 未配 = 启动时随机生成 24 位 | **`listen` 不是回环地址而这一项没写 → error**(`allow` 收窄了也一样要写:它只管谁拿得到答话,不管密码是谁定的):`server.admin: \`listen\` 0.0.0.0:18080 is not a loopback address and no \`password\` is written here, so this process would generate one; write \`password\`, or bind \`127.0.0.1:18080\` or a \`unix:\` socket` —— 公网口 + 没人写过的密码 + 谁都能试的 `allow`,三样凑齐就是拿生成的密码去赌;回环口与 unix socket 不受这条限制,照旧自动生成。空串(`""`)→ error(`drop the key to have a random one generated at start-up`);短于 12 字符 → warn(生成的那个是 24)。**生成的那一个只活到这个进程重启**:打到 console 就结束了,orbweb 不写任何凭据文件(`check` 也不生成),下次启动是另一个密码,所以 `--upgrade` 之前要么把它写在这一行,要么接受浏览器重新登录一次。换密码 = 改这一行再重启 | 启动 |
| `allow` | 字符串列表 | 未配 = 任何来源,默认监听仍仅限本机 | 按 socket 对端检查 IP、CIDR 或 `all`,无效 → error。空列表拒绝受保护接口;Unix socket 依靠文件权限 | 启动 |
| `metrics_token` | 字符串 | 未配 | 可选的指标只读 Bearer 凭据,仅 GET/HEAD `/metrics`;不能为空或等于显式管理密码,少于 12 字符告警 | 启动 |
| `ready_upstreams` | 字符串列表 | `[]` | 整实例关键上游,名称不存在 → error;列表中任一池无可用后端时 `/readyz` 为 503 | 启动 |
| `real_ip_from` | 字符串列表 | 空 = 使用对端地址 | 只信任列出的 TCP 代理提供的 `X-Forwarded-For` 和 `X-Forwarded-Proto`;影响登录及 Bearer 失败预算、日志与 Secure cookie。过宽 CIDR 告警;`allow` 始终检查 socket 对端。Unix socket 不采信代理头,共享 Unix 来源预算 | 启动 |
| `audit_log` | 路径 | 未配 = 不记并告警 | 追加写;写失败时记录警告但不阻止变更(fail-open)。监控写入错误并归档审计 | 启动 |
| `ui` | bool | `true` | 在同一个监听口的 `/ui/` 挂内嵌管理页面,见 [09-web-ui.md](09-web-ui.md)。`false` 时那几条路由根本不注册(`/ui/` 与 `/ui/` 下任何路径都是 404),这台机器只有 API。它不是访问控制:页面本身不含配置,摸得到这个端口的人都能读它,拦事的是每个 API 调用都要密码 —— 没有效会话时页面只有登录屏。`ui: true` 而这个二进制是 `cargo build --no-default-features` 编的(没把资源编进去)→ warn | 启动 |

YAML 里 IPv6 记得加引号:裸 `::1/128` 会被解析成隐式键(`mapping values are not allowed in this context`),`allow: ["127.0.0.1/32", "::1/128"]` 才是两个地址。

## 单位与格式

### 时长

`humantime_serde` 解析,即 humantime 的写法:单位有 `ns`/`us`/`ms`/`s`/`sec`/`min`/`h`/`hours`/`day` 这类拼法,可以带空格与多段拼接。实测可用的写法:`500ms`、`15s`、`1min`、`1.5s`、`1h30m`、`"1h 30m"`、`"15 seconds"`、`"1 day"`。**裸数字不行** —— 秒数不会自动补单位:

```text
orbweb: conf/orbweb.yaml: server.grace_period: invalid value: string "90", expected a duration at line 2 column 17
```

带时长字段(全部):`server.grace_period`、`server.keepalive_time`、`server.watch_config`、`server.log_flush`、`access_log.slow`(全局与站点覆盖两处)、`limits.retry_after`、`upstreams.*.connect_timeout`/`read_timeout`/`write_timeout`、`upstreams.*.health_check.interval`、`upstreams.*.passive.fail_timeout`、`locations[].cache.default_ttl`/`max_ttl`/`stale_while_revalidate`/`stale_if_error`。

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

- **stdout** 是摘要,每个 listener 一行 `listen <id>  <addr>  plain|tls`,每个 upstream 一行 `upstream <name>  <N> server(s)  <RoundRobin|Random|IpHash>  health check <Http|Tcp>|passive only`,再每个 listener 一行 `listener <id> routes <N> site(s)`,最后一行 `<S> site(s), <U> upstream(s), <L> listener(s): configuration is valid`。
- **stderr**:warning 走日志,形如 `[2026-12-23T21:52:49Z WARN  orbweb::config] upstream \`app\`: no active health check, …`;error 每行统一前缀 `orbweb: `。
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
| 后端地址不是数字 `IP:port` | ``upstream `app`: server `backend.internal:8080` must be a numeric IP:port`` |
| `weight` 越界 | ``upstream `app`: weight must be 1..=1000, got 0`` |
| `verify_cert` 而无显式 `sni` | ``upstream `app`: `verify_cert` needs an explicit `sni` to check against`` |
| `retries` 越界 | ``upstream `app`: `retries` must be 0..=10`` |
| 某个超时为 0 | ``upstream `app`: `connect_timeout` must be > 0``(`read_timeout`/`write_timeout` 同形) |
| 探针周期太短 | ``upstream `app`: health check `interval` must be >= 100ms`` |
| `fall`/`rise` 为 0 | ``upstream `app`: health check `fall`/`rise` must be >= 1`` |
| HTTP 探针 `path` 不以 `/` 开头 | ``upstream `app`: health check `path` must start with `/` `` |
| HTTP 探针 `path` 不能作请求目标 | ``upstream `app`: health check `path` `/a b` is not a usable request target`` |
| 探针端口为 0 | ``upstream `app`: health check `port` must be 1..=65535`` |
| 被动 `fall` 为 0 | ``upstream `app`: passive `fall` must be >= 1`` |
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
| `admin.real_ip_from` 写了 `all` | ``server.admin: `real_ip_from` trusts `all`, so any client can name itself in `X-Forwarded-For`; the login throttle and the log line are then only as honest as that header (`allow` still reads the peer address)`` |
| `admin.allow` 配在 unix socket 上 | ``server.admin: `allow` checks source addresses and a unix socket has none; the socket's own permissions are the access control`` |
| 某个 listener 的兜底站点被 `enabled: false` 关掉,且它没有别的兜底 | ``listener `web`: its default site(s) app are `enabled: false`, so hosts that match no name get orbweb's own 404`` |
| `ui: true` 而这个二进制没有页面(只在 `--no-default-features` 的构建里出现) | ``server.admin: `ui` is on, but this binary was built without the embedded page (cargo build --no-default-features); /ui/ will answer 404`` |
| `dns_command` 存在但没有可执行位 | ``server.auto_tls: `dns_command` /usr/local/bin/dns01.sh has no execute bit, every order will fail to start`` |
| `auto_tls` 站点只有通配名,却是 HTTP-01 | ``site `app`: `auto_tls` needs at least one issuable name in `server_names`: `*.example.com` needs `server.auto_tls.challenge: dns01` and a `~` regex names a set, not a certificate`` |
| `auto_tls` 站点在 HTTP-01 下没有明文 listener | ``site `app`: `auto_tls` needs one plain (non-TLS) listener for the HTTP-01 validation, and every listener it names terminates TLS`` |
| `fallback` 指的入口文件不在(根在) | ``site `app` location #0: `fallback` `/var/www/dist/index.html` is not a file, every miss here will still 404`` |
| `fallback` 一条链一个都不在(根在) | ``site `app` location #1: no `fallback` file exists, every miss here will still 404: /var/www/dist/de/index.html, /var/www/dist/index.html``(链里缺几环是常态,只有全缺才说) |
| `redirect_https` 的站点没挂明文 listener | ``site `app`: `redirect_https` has nothing to redirect: every listener it names terminates TLS, so no plaintext request ever reaches this site`` |
| `redirect_https` 的 location 所在站点没挂明文 listener | ``site `app` location #0: `redirect_https` has nothing to redirect: every listener the site names terminates TLS, so no plaintext request ever reaches this location`` |
| `real_ip_from` 里有 `all` | ``listen `web`: `real_ip_from` trusts `all`, so any peer can name the client in `X-Forwarded-For`; an `access:` rule and a `client_ip` limit are then only as honest as that header`` |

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

每个块都出现一次。相对路径(`include`、`tls` 的 `cert`/`key`、`basic_auth.file`、`root`/`alias`)一律按**所在文件**解析,所以下面假定本文件与 `conf.d/`、`certs/`、`htpasswd`、`htdocs` 同级。

```yaml
server:
  threads: 8
  daemon: false
  pid_file: /run/orbweb.pid
  upgrade_sock: /run/orbweb.sock
  error_log: /var/log/orbweb/error.log
  grace_period: 30s
  max_retries: 3
  upstream_keepalive_pool_size: 256
  watch_config: 5s

  access_log:
    enabled: true
    format: text
    file: /var/log/orbweb/access.log
    slow: 500ms

  cache:
    max_bytes: 512m
    max_object_size: 8m

  admin:
    listen: 127.0.0.1:8088
    # 账号名与密码都写在这里,别处没有第二份:
    #   account:  deploy-bot      # 不写就是 orbweb;登录只输密码,这个名字是启动行/审计/顶栏怎么称呼它
    #   password: "……"            # 不写就是启动时生成一个 24 位、打到 console,只活到这个进程重启
    # 要固定密码就写 password —— 否则每次重启(含 --upgrade)都是另一个,页面会重新要一次。
    audit_log: /var/log/orbweb/audit.jsonl

include:
  - conf.d

listen:
  - id: web
    addr: "0.0.0.0:80"

  - id: web-tls
    addr: "0.0.0.0:443"
    tls:
      cert: certs/example.crt
      key: certs/example.key
      h2: true

upstreams:
  app:
    servers:
      - "10.0.0.11:8080"
      - addr: "10.0.0.12:8080"
        weight: 3
    algorithm: round_robin
    connect_timeout: 3s
    read_timeout: 30s
    write_timeout: 30s
    retries: 2
    next_upstream:
      statuses: [500, 502, 503, 504]
      non_idempotent: false
    health_check:
      enabled: true
      type: http
      path: /healthz
      host: app.example.com
      interval: 5s
      fall: 2
      rise: 1
    passive:
      enabled: true
      fall: 3
      fail_timeout: 10s

  legacy:
    servers: ["10.0.0.21:8080", "10.0.0.22:8080"]
    algorithm: ip_hash
    tls: true
    sni: legacy.internal
    verify_cert: true
    h2: false
    retries: 0
    health_check:
      type: tcp
      interval: 10s

sites:
  - name: app
    server_names: ["app.example.com", "*.app.example.com", "~^api\\."]
    listen: [web, web-tls]
    access:
      - allow: 10.0.0.0/8
      - allow: ::1
      - deny: all
    basic_auth:
      realm: app
      file: htpasswd
    limits:
      rate: 50
      burst: 100
      key: client_ip
      concurrent: 64
      status: 429
      retry_after: 2s
    max_body_size: 10m
    access_log:
      format: json
      slow: 1s
    locations:
      - match: exact
        path: /healthz
        return:
          status: 200
          body: "ok\n"
          content_type: text/plain

      - match: prefix_stop
        path: /api
        upstream: app
        proxy_headers: true
        host_rewrite: app.internal
        request_headers:
          X-Orbweb: "1"
        append_request_headers:
          X-Trace: appended
        clear_request_headers: [Postman-Token]
        response_headers:
          X-Served-By: orbweb
        clear_response_headers: [Server]
        cache:
          default_ttl: 10m
          max_ttl: 1h
          stale_while_revalidate: 30s

      - match: regex
        path: "^/v[0-9]+/"
        upstream: legacy
        max_body_size: 1m

      - match: prefix
        path: /old/
        rewrite:
          to: https://$host/
          status: 301

      - path: /legacy/
        rewrite: /healthz

      - path: /assets/
        root: htdocs
        index: [index.html, index.htm]
        autoindex: false
        response_headers:
          Cache-Control: "public, max-age=86400"

      - path: /files/
        alias: htdocs
        autoindex: true

  - name: catchall
    server_names: []
    default_site: true
    listen: [web, web-tls]
    access_log: false
    locations:
      - path: /
        return:
          status: 503
          body: "no virtual host configured for this Host\n"
```

它的 `check` 输出(0 error、0 warning):

```text
listen web  0.0.0.0:80  plain
listen web-tls  0.0.0.0:443  tls
upstream app  2 server(s)  RoundRobin  health check Http
upstream legacy  2 server(s)  IpHash  health check Tcp
listener web routes 2 site(s)
listener web-tls routes 2 site(s)
2 site(s), 2 upstream(s), 2 listener(s): configuration is valid
```

仓库自带的 `conf/orbweb.yaml` + `conf/conf.d/example.yaml` 是同一套字段的可跑实例,后端指向 `127.0.0.1:9001/9002`。
