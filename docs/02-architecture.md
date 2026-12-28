# 架构

## 进程与服务模型

一个 orbweb 进程 = 一个 pingora `Server`。`bootstrap()` 之后进程内有三到四类服务:

| 服务 | 数量 | 来源 | 职责 |
| --- | --- | --- | --- |
| `http_proxy_service` | 每个 `listen` 一个 | `main.rs` 按 `cfg.listen` 循环建 | 持有该 listener 的路由表,处理请求 |
| 后端池后台服务 | 每个 `upstream` 至少一个 | `pool.rs::build_pools` | pingora `LoadBalancer` 的后端集合首次 `update()`、之后按 `update_frequency` 重跑 discovery(热加载换后端就是靠它)+ 主动健康检查循环 |
| `Maintenance` | 一个 | `main.rs` | 每分钟回收十分钟没动过的限速桶(访问日志落盘归写线程自己的定时器,退出排空归 `ExitService`) |
| `ExitService` | 一个 | `onexit.rs` | 等 shutdown 广播(SIGTERM/SIGINT/`--upgrade` 旧进程同一条),轮询退出任务注册表到全部完成或 grace 耗尽,再按注册序 `finish`;第一个任务是日志写线程的收尾 |
| 日志写线程 | 一个(非 pingora 服务) | `logging.rs::spawn` | 访问/错误日志落盘的唯一接触者:有界队列 + 每文件 64 KiB 缓冲 + `server.log_flush` 兜底,设计见 [12-async-log-writer.md](12-async-log-writer.md) |
| `ReloadService` | 一个 | `reload.rs` | 等 `SIGHUP`,把入口文件交给 `Applier`:换路由表 + 原地更新后端池 |
| `ConfigWatcher` | 零或一个 | `reload.rs` | 配了 `server.watch_config` 才有:按周期比对该配置来源文件的 size+mtime,变了交给同一个 `Applier`;Linux 上目录的 `inotify` 事件(`fswatch.rs`)会提前触发同一次比对 |
| `AdminService` | 零或一个 | `admin.rs` | 配了 `server.admin` 才有的控制 API:读写配置、状态视图、日志级别、清缓存 |

`listen` 与 `http_proxy_service` 一一对应,站点靠 `listen: [id]` 绑到某个 listener;**每个 listener 有自己独立的路由表**(`SiteTable::build(&cfg, &listen.id)` 只收该 listener 的站点),所以 listener A 的站点不可能从 listener B 命中。

`server.threads` 是**所有 listener 加起来**的工作线程预算,不是每 listener 一份 —— 但这句话需要一次主动干预才成立:pingora 给每个服务建的 runtime 取 `service.threads().unwrap_or(conf.threads)`(`pingora-core/src/server/mod.rs`),而 `http_proxy_service` 把 `threads` 留成 `None`,放着不管就是**每 listener 各 `conf.threads` 个**。所以 `main.rs::build_listeners` 建完服务就把份额写进 `service.threads`(`worker_share`:按 listener 数均分,余数从前几个起每人 +1,每人最少 1)。`background_service` 自带 1 个线程,不占这份预算。某个口想干更重的活就在 `listen[].threads` 上点名:显式值先从预算里扣掉,剩下的才摊给没写的口(`Config::worker_shares`)—— 典型的就是 `:80` 只做 `redirect_https` 拿 1 个、`:443` 拿剩下全部。启动日志逐 listener 打自己拿到几个。

## 请求流水线

`proxy.rs::request_filter` 按 nginx 的阶段顺序做决定,任何一步失败就本地应答并直接写访问日志:

```mermaid
flowchart TD
  A[连接进入 listener] --> A0[URI 归一化<br/>合并重复斜杠、解 . 与 ..]
  A0 --> B{Host 归一化后<br/>命中站点?}
  B -- 否 --> B1[兜底站点 / 404]
  B -- 是 --> R0{站点开了<br/>redirect_https?}
  R0 -- 是且当前是明文 --> R1[301 → https]
  R0 -- 否 --> F[location 匹配<br/>解码后的路径]
  F -- 命中 --> G{rewrite?}
  G -- 内部重写 --> G1[改 URI 后重匹配<br/>同 location 即停;10 跳未收敛 → 500]
  G1 --> F
  G -- 无或收敛 --> R{落点 location 开了<br/>redirect_https?}
  R -- 是且当前是明文 --> R2[301 → https]
  R -- 否 --> C{限速:rate 令牌桶<br/>concurrent 槽位}
  C -- 超限 --> C1[429 / 自定义状态<br/>带 Retry-After]
  C -- 通过 --> D{basic_auth?}
  D -- 缺/错 --> D1[401 + WWW-Authenticate]
  D -- 通过 --> E{access: allow/deny}
  E -- 拒绝 --> E1[403]
  E -- 通过 --> F2{匹配到 location?}
  F2 -- 无 --> F1[404]
  F2 -- 有 --> G2{rewrite 是 30x?}
  G2 -- 是 --> G3[301/302 + Location]
  G2 -- 否 --> H{location 动作}
  H -- root/alias --> H1[静态文件:前置条件 412 / 条件请求 304 / Range 206 含 multipart / 416 / 403 / 405]
  H -- return --> H2[本地响应]
  H -- upstream --> C0{location 开了 cache<br/>且请求可用缓存?}
  C0 -- 命中且新鲜 --> C2[发存量响应<br/>X-Cache: HIT/STALE/REVALIDATED]
  C0 -- 否 --> H3[选后端 → 转发 → 响应改写<br/>回程按 Cache-Control 决定是否存储]
  C2 --> J
  H3 --> I{失败?}
  I -- 连接前失败/命中 next_upstream --> H3
  I -- 否 --> J[写响应 + 记 Ctx]
  H1 --> J
  H2 --> J
  J --> K[logging_filter:访问日志行入缓冲]
```

顺序里两处刻意的设计:

- **限速在认证之前**(nginx 的 preaccess 早于 access)。否则每个不带凭据的洪水请求都要过一次 bcrypt,`limits.rate` 形同虚设。
- **三道门都排在 location 匹配与 `rewrite` 之后**(`run_gates` 拿到的是「这条请求最终落在哪个 location」)。两个理由:一条 `rewrite: /private/x` 从一个没设门的 location 跳进设了门的 location,不能因为它从开放那一格进来就绕过门;而什么都没匹配上的请求也要先跑**站点**的那三份设置再吃 404,否则挂在 `basic_auth` 后面的站点会把「哪些路径存在」直接答给不带凭据的人。location 没写的门沿用站点的(`router` 建表时就把站点那份填进 location 空着的那几格),所以「跑的是哪一份」只有一个来源。
- **URI 在查站点之前先归一化,之后所有人都读同一份**。`staticfile::normalize_path` 做的是 nginx 在 find-config 之前那一步:percent-decode、合并重复斜杠(`merge_slashes` 默认开)、解 `.`/`..`,再按 URI 规则重新转义写回请求。location 匹配、静态文件映射、`rewrite` 目标、转发给后端的请求行、访问日志因此读的都是同一条路径。少了这一步,`//admin/x` 不以 `/admin/` 开头,那条前缀上的 `basic_auth:`、`access:`、`limits:` 一起被绕过,而文件查找把空段丢掉、照样把 `<root>/admin/x` 送出去;`%2f` 解码出来的就是同一个重复斜杠,是同一个洞的另一半。`/%61dmin/secret.txt` 这类编码变体靠的是两边共用 `staticfile::decode_path`。

## 状态与数据结构

```mermaid
flowchart LR
  CFG[Config<br/>src/config.rs] -->|SiteTable::build| ST[SiteTable<br/>每 listener 一份]
  ST --> RT[ReloadableTable<br/>ArcSwap&lt;Arc&lt;SiteTable&gt;&gt;]
  RT --> P1[proxy 请求路径:load]
  CFG -->|build_pools| PL[Pools<br/>每 upstream 一个 Balancer]
  PL --> P1
  CFG -->|LimitsConfig| LM[Limiters<br/>令牌桶 + 并发槽]
  LM --> P1
  CFG -->|AccessLog| LG[LogFiles<br/>按文件缓冲]
  LG --> P1
```

- `Config` 只在启动与热加载时解析;`SiteTable` 是它的编译产物:Host 模式表、已编译的 location 匹配(前缀树 + 已编译的 regex,`router.rs::RouteTree`)、头改写表(`HeaderName`/`HeaderValue` 已解析)、`Acl`、`BasicAuth`(htpasswd 已读进内存)、`LimitsConfig`、`StaticSite`。
- 请求路径通过 `Arc<SiteTable>` 快照工作,**热加载不会让进行中的请求看到半新半旧的状态**:它们继续用开始时 load 到的那个 `Arc`。
- `Ctx`(每请求)记录站点/location 索引、后端、尝试次数、上游耗时、`response_written` 的状态码。日志用后者而不是前者,避免「上游中途断流,客户端已收到 200,日志写 502」。
- 并发槽位是 `Permit`,挂在 `Ctx` 上随请求 drop 归还;客户端提前断开也会归还,因为 drop 发生在 session 结束时。

## 热加载

`reload.rs`:

1. `SIGHUP` 到达 → 重读入口文件与全部 include → `Config::load`(含全部语义校验)。
2. 与当前配置比 `structural_parts()`:线程数、listener 列表、TLS 材料、upstream 拓扑。有差异就**整次拒绝**,并在日志里点名是哪几项(逐项指纹,不是整体哈希),旧配置继续服务。
3. 无结构差异 → 为每个 listener 建新 `SiteTable` → `ArcSwap::store`。

`server.access_log` 不在结构指纹里:它被 `SiteTable::build` 合并进每个站点,所以热加载就能生效。`server.*` 其余字段喂给 `ServerConf`,pingora 只在启动读一次,改了必须 `--upgrade`。

带外的文件编辑不必记得发信号:`server.watch_config: 5s` 多起一个 `ConfigWatcher`,对「当前配置来自哪些文件」取 size+mtime 指纹(入口文件 + 它 include 到的每个 fragment,列表在每次成功应用后按新配置重建),变了就走同一条 `apply(Source::File)`。比内容哈希便宜,而 reload 本来就要重读这些文件。默认关:Ansible 这类配置管理器持有文件时,不该有第二个写入者来抢。

周期是**正确性**的来源:一次 `stat` 看编辑与覆盖,同一轮里再把 `include:` 的每一项重新展开一次 —— 新落进 `conf.d/` 的 fragment 不改任何已统计文件的 size 与 mtime,而「当前配置来自哪些文件」这张表里本来就没有它的条目,只有重新展开看得见它。展开只认 `*.yaml`/`*.yml`,所以编辑器留下的 `10-site.yaml~` 不算一次变更:这个信号同时是 `PUT /config` 的 412 依据,误报会把之后的每次写入都挡成「磁盘上有一次还没被应用的编辑」。周期唯一做不到的是又快又省 —— `watch_config: 30s` 意味着手工存一次文件平均等十五秒。所以 Linux 上还盯住这些文件所在的目录**与 `include:` 指的那些目录**(`fswatch.rs`,`inotify`,盯目录而不是盯文件:编辑器改名覆盖会把 inode 从文件级 watch 底下换走),事件到了立刻做同一次比对:等待变成毫秒,而事件丢了只丢一个周期,不丢一次编辑。非 Linux 平台没有事件源(tokio 在那种平台上的驱动本身就是 kqueue,注册 kqueue 描述符返回 `EINVAL`,实测),就是纯轮询。

两个刷新点决定了它不会自己咬自己:成功应用后立刻按新配置重取指纹,所以 Admin API 写文件那一下不算带外编辑;被拒绝的改动(文件写坏、结构改动)也记一次「已见」,同一份坏文件不会每秒报一次错,直到它再变。

## 零停机升级

`orbweb run --upgrade` 的新进程先绑住 `server.upgrade_sock`,再对 `pid_file` 里那个还活着的 orbweb 发 `SIGQUIT`;旧进程停止接受新连接、顺着那个 socket 把监听 fd 推过来、排空存量请求后退出。发信号这一下必须来自别处:新进程的 `bootstrap()` 会一直阻塞到 fd 到达,所以它自己发不出去,orbweb 在 `Server::new` 之后、`bootstrap()` 之前用一个线程补上。fd 继承在 pingora 里只在 Linux 实现,所以非 Linux 上 orbweb 在启动前就报错退出,而不是等 bootstrap 里冒出一个 `ECONNREFUSED`。

## 模块划分

| 文件 | 职责 | 不该放什么 |
| --- | --- | --- |
| `main.rs` | CLI、`ServerConf` 映射、服务编排、`preflight`、`Maintenance` | 任何请求期逻辑 |
| `config.rs` | 配置模型、include 合并、静态校验 | 运行期派生结构(那是 `router.rs`) |
| `router.rs` | `SiteTable`:Host 匹配、location 优先级、头改写表、rewrite 编译 | IO、异步 |
| `pool.rs` | 后端池、LB 算法、主动/被动健康、后台服务、运行时换后端(`BackendSet` + `Pools::apply`) | 请求语义 |
| `access.rs` | `allow`/`deny` 网络匹配、htpasswd + Basic Auth | 站点解析 |
| `limits.rs` | 令牌桶、并发槽位、`Permit` | 状态码选择(在 `proxy.rs`) |
| `logging.rs` | 访问日志行(text/JSON)、文件表、缓冲与 flush | 请求上下文构造 |
| `mime.rs` | 扩展名 → `Content-Type` 那张表的解析与查表(nginx `mime.types` 格式,随配置加载) | 读磁盘、拼响应头 |
| `staticfile.rs` | `root`/`alias` 决策、条件请求、Range、autoindex | pingora session、写响应 |
| `cache.rs` | 响应缓存:`Storage` 实现、字节预算与 LRU 淘汰、`Cache-Control` 准入判定、`X-Cache` 取值 | 请求阶段判断、写响应(都在 `proxy.rs`) |
| `filecache.rs` | 静态路径的小文件字节缓存:整份字节连 metadata 存 1 秒、字节预算与整表重开 | 读写都在 `proxy.rs` 的静态路径上,它自己不认识 HTTP |
| `reload.rs` | `Applier`:校验→换表、结构指纹、版本、上一次能用的配置快照、`SIGHUP`、`ConfigWatcher` 轮询 | 新配置字段的语义 |
| `admin.rs` | 控制 API 的路由、密码比对、`ETag`/`If-Match`、审计行 | 自己实现一遍校验或换表 |
| `proxy.rs` | `ProxyHttp`:准入 → 路由 → rewrite → 静态/上游 → 日志、错误映射 | 配置解析 |

`staticfile.rs` 刻意不碰 pingora:它只返回 `Decision`/`ResponseHeader`/`RangeOutcome`,写响应留在 `proxy.rs`。这样文件语义(路径、条件请求、Range)能脱离 HTTP 会话单测。

## 已知取舍

- **静态文件包含性检查与 open 之间有窗口**:`decide` 先对规范化后的根目录证明包含性,`serve_file` 再 open 该路径并从 fd 取 `metadata`(大小、校验码、字节因此来自同一个文件)。但检查与 open 之间若有人把子目录换成指向根外的软链接,链接会被跟随 —— nginx 同样如此,没有 `openat2` 级别的保护前不假装更严格。
- **`--test` 是 orbweb 自己实现的预检**:pingora 的 `Opt.test` 在建 socket 之前就 `exit(0)`,测不出端口占用与证书解析错误。
- **仓库里的证书有三个来源**,每条记着自己的主人(`tls::Origin`):listener 自带的 `tls.cert/key`(只回答不带 SNI 的连接与它自己 SAN 里的名字)、ACME 签发的、以及 `sites[].tls` 由站点自己指的一张。记主人是为了撤得回去:reload 只替换 `Config` 那一批(站点删掉 `tls:` 或改了名字,那张证就从仓库里收回,ACME 与 listener 的一份不动),续期扫描只碰 `Acme` 那一批。不走 ACME 的域名两条路:站点直接指文件(`sites[].tls`,续期归你),或者把证拷进 `server.auto_tls.dir/certs/<名字>/` 让 `restore()` 按 SAN 装进来(续期责任随之过来),见 [08-tls-acme.md](08-tls-acme.md)。通配符走 DNS-01(`server.auto_tls.challenge: dns01` + `dns_command`)。
- **`least_conn` 是自己实现的**:pingora 0.9 的 selection 模块里它还是个 `// TODO`,所以本仓库自己实现 `BackendSelection` —— 每个后端一个在途计数(`pool.rs` 的 `InflightTable`),被选中时 +1、请求结束时由 guard 的 `Drop` -1,排的是「在途 ÷ 权重」。这张表跨热加载存活:刚换完代的那一瞬间若计数归零,一整批请求会砸到新轮转恰好落在的第一个后端上。
- **整存整取,body 可以落盘**:响应要等到最后一个字节到齐才写入存储,所以第一个读者承担一次完整回源,换来的是读取端无并发写竞争;同键的其余请求不各自回源,而是等写锁(最多 1 秒,等不到就自己去取),条目过期时则由一个请求后台刷新、其余直接吃旧 body(`stale-while-revalidate` 窗口内);上游整个报错时,还在 `stale-if-error` 窗口里的条目自己顶上去,客户端拿到旧体而不是 502。没配 `server.cache.dir` 时存储整个在内存里,重启即空 —— 刚重启完的那段时间,两个窗口都帮不上忙;配了它 body 就是该目录下的文件,重启读回(见 [04-features.md](04-features.md) 的响应缓存)。淘汰是「插入前扫一遍找最冷的条目」,条目数 = 预算 / 平均对象大小,预算打满时才成为热点,真要更大规模得换真正的 LRU 结构。
- **`Vary` 只认 location 声明过的那几个头**:location 写 `cache.vary: [origin]`,这些头的取值就接在缓存键后半截,同一 URL 的各变体各存各的;源站点名了没被声明的头(或是 `Vary: *`)就不存 —— 猜出来的键会把一份答案发给本来该拿到不同答案的客户端。`Accept-Encoding` 是唯一的例外,它不需要人声明:location 开了 `gzip`,压缩器会替响应写上 `Vary: Accept-Encoding`,而这一维由 `cache::encoding_class` 从请求里算出「这个客户端会拿到哪一种体」(orbweb 的偏好 `br` > `zstd` > `gzip` 里,客户端也认的那一档;都没开就退回它写下的第一个认识的编码,因为那可能是后端自己选的编码;不看 `q` 值),接在键的后半截。于是压缩体只可能发给要它的客户端,identity 的请求自己存一份。三种编码都开时,这一维说的是 orbweb 会替这个客户端产出的那一档,所以 `Accept-Encoding: gzip, br` 与 `br, gzip` 共用一条缓存 —— 它们是同一份体。
