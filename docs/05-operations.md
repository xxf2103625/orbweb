# 部署与运维

本文覆盖:命令行与退出码、前台/daemon、日志与轮转、热加载、零停机升级、systemd 与 Docker、排障、调优。字段全表见 [03-config-reference.md](03-config-reference.md),请求语义见 [04-features.md](04-features.md),进度见 [TODO.md](../TODO.md),逐轮验证记录见 [WORKLOG.md](../WORKLOG.md)。

## 命令与退出码

三个子命令,开关只有这些(`src/main.rs::Command`):

| 命令 | 开关 | 行为 |
| --- | --- | --- |
| `orbweb check -c <file>` | `-c/--config`(默认 `conf/orbweb.yaml`) | 解析配置 + include 合并 + 全部语义校验,再解析每个 listener 的证书,打印 listener/upstream/站点摘要。**不绑端口**(运行中的实例已经占着)。 |
| `orbweb run -c <file>` | `-c/--config`、`--daemon`、`--upgrade`、`--test` | 起服务。`--daemon` 与配置里的 `server.daemon` 取或。 |
| `orbweb reload -c <file>` | `-c/--config` | 先按该文件校验一遍,再从 `server.pid_file` 读出 pid 发 `SIGHUP`。真正的重载由运行中的进程做。 |

`-h/--help`、`-V/--version` 由 clap 提供。没有 `--workers`、`--reload`、`--stop` 这类参数。

退出码只有两种:`ExitCode::SUCCESS`(0)与 `ExitCode::FAILURE`(1)。要点:

- **`check` 一次列出所有错误再退出 1**。错误行统一是 `orbweb: <位置>: <字段> <原因>`;校验是收集式的,不是 fail-fast(见 [06-development.md](06-development.md) 的约定)。
- `check` 会解析证书但不绑端口;`run --test` 才绑端口。
- **`--test` 是 orbweb 自己实现的预检**(`main.rs::preflight`):解析每个 listener 的 cert/key,`--test` 时再逐个 `TcpListener::bind` 试一遍,然后退出。原因是 pingora 的 `Opt.test` 在 `bootstrap()` 里建 socket 之前就 `exit(0)`,端口占用与证书解析错误都测不出来,详见 [02-architecture.md](02-architecture.md) 的「已知取舍」。
- `--test` 与 `--upgrade` 同时给时**跳过绑端口**(接管 fd 的新进程本来就不该自己 bind),只做证书解析。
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
RUST_LOG='info,pingora_proxy=off' orbweb run -c ...   # 只关掉扫描器噪音那一路,其它照打
```

实测(2026-12-25,`tmp/m2.yaml`,一次启停):默认级别下 `pingora_core::server` 51 行、其它 21 行;
换成 `RUST_LOG='info,pingora_core::server=off'` 之后那一路 0 行,其它 21 行一字不少。`PUT /log/level`
吃同样的 target(`{"level":"off","target":"pingora_core::server"}`),`GET /log/level` 能看回当前阈值。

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

写入是异步的:每行进一条有界队列,由专用写线程落盘;队列瞬时排空就 flush(`tail -f` 空闲时几乎不滞后),持续高压下最多滞留 `server.log_flush`(默认 1 s)。停机与 `--upgrade` 前,`onexit` 注册表会把队列排空、最终 flush 再退出(grace 耗尽为止),所以优雅停机期间的最后几个请求不会掉。写日志失败**不会让请求失败**:该路径在一秒内不再重试并丢弃期间的行,同一文件的告警至少间隔 10 秒,磁盘满不会淹掉 error log;丢弃计数在 `GET /metrics` 的 `orbweb_log_dropped_total` 上。设计见 [12-async-log-writer.md](12-async-log-writer.md)。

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

那个文件**不在**也一切正常:二进制里编着同一份,所以容器里什么都不装也不会全站变成下载(只有 `server.mime_types` 自己指了一个不存在的路径才算配置错误 —— 写了路径却读了另一张表)。改完 `orbweb reload` 就换表,它不在结构指纹里,不需要 `--upgrade`;写坏了(少一个分号也算)整次 reload 被拒、报错点名行号,正在用的那张表原样继续服务:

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
- 判定用 size + mtime,不读内容:轮询一直在跑,文件很少动,而真要重载时文件本来就要重读。文件消失也算变化(缺文件的指纹是真实文件取不到的值)。
- 应用失败(文件写坏、结构改动)只报一次 `watched configuration change refused`,同一份文件不会每秒重报;它再变一次就重新判。失败期间旧配置继续服务。
- 与 Admin API 同时开不冲突:API 写完文件会刷新指纹,watcher 不会紧接着再应用一次。被拒的那笔同理 —— 它把原文写回去并重新对齐指纹,而「写 → 应用 → 被拒就还原 → 对齐」是一个临界区,轮询挤在中间也看不到自相矛盾的中间态;否则 watcher 会把那次还原当成一次新改动应用掉:版本 +1、审计多一行、每个客户端的 `ETag` 白换,而配置一个字没变。
- 默认关的原因:配置由 Ansible/consul-template 这类工具持有时,两个写入者会互相覆盖。要么用 watcher,要么让工具自己 `orbweb reload`。
- 生效方式本身是 `--upgrade`(它喂 `ServerConf`,启动读一次)。

验证:`tmp/watch_check.sh` 起真进程,改 fragment 断言无信号生效、写坏断言旧配置继续服务且错误不重复刷、修好断言下一次照样应用,**新落一个 fragment** 断言同样无信号生效(而一个 `include:` 不认的文件不算变更);另有五轮「被 API 拒掉的写入」,断言跑完之后应用过的版本数一个没多。

| 能热加载 | 不能热加载(需 `orbweb run --upgrade`) |
| --- | --- |
| `sites` 全部内容与增删(站点、location、限速、认证、`allow/deny`、`rewrite`、`return`、静态目录、`cache`、`max_body_size`、响应头改写) | `server.*` 其余字段:喂给 `ServerConf`,pingora 只在启动读一次;`server.cache` 的预算随服务一次性分配 |
| `server.access_log`(含 `file`/`format`/`slow`):被 `SiteTable::build` 合并进每个站点,所以刻意**不在**结构指纹里 | `listen` 的增删、`addr`、`tls` 的 cert/key/h2 |
| 站点级 `access_log` 覆盖 | `upstreams` 的增删(池的集合)、`algorithm`(换一个 `BackendSelection` 就是换一个服务)、`health_check`(探针由那个服务持有) |
| `upstreams` 的 `servers` 与权重、`tls`/`sni`/`verify_cert`/`h2`、三个超时、`retries`、`next_upstream`、`passive`:池原地更新 | |

**校验新配置不是原地做的**:`Applier` 把待校验的文本写到入口文件旁边一个 `<入口>.probe.<pid>.<n>` 里(`with_extension` 会把原扩展名换掉,`orbweb.yaml` 变的是 `orbweb.probe.1234.5`),再 `Config::load` 那个文件,读完删掉(`reload.rs`)。所以**配置目录必须对服务用户可写** —— 只读的 `/etc/orbweb`(`ProtectSystem=strict` 的默认结果,或者目录属主是 root)会让每一次 reload 都失败:

```text
[ERROR orbweb::reload] reload failed, keeping the running configuration:
  cannot write /etc/orbweb/orbweb.probe: Read-only file system (os error 30)
```

这条依赖在三个地方都会说话,不必等第一次 reload 失败才知道:`check` 与启动都会 warn `<入口文件>: cannot be written (…)`,后面跟着「reload 与 `PUT /config` 都会被拒」;`orbweb reload` 在发信号**之前**自己试写一次,写不进去就退 1(它原来的退出码只表示信号送达,注定被拒的一次也不例外)。Admin API 的 `PUT /config` 要写的是配置文件本身,同一个目录,所以「控制口能改配置」也依赖这一条。`check` 为了这条会写一个 `.orbweb-writable.<pid>` 再删掉,其余只读。

被拒绝时报文点名是哪几项(逐项指纹,不是整体哈希),`added`/`removed` 也会标出来:

```text
[ERROR orbweb::reload] reload failed, keeping the running configuration:
  upstream `app` changed, listen `web-tls` (added) changed;
  apply with `orbweb run --upgrade` (a reload applies sites, backend membership and per-upstream options)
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
ls -l /etc/orbweb/orbweb.yaml.last-good/              # 上一次能正常启动的配置(入口文件坏到来不及启动时,进程用它顶着)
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
                                                                    # 抓取器也用这一个密码,没有只读那档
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
- `server.admin.allow` 不写就是**任何来源**,与默认的 `0.0.0.0:18080` 是一对:端口在每个接口上开着,并且真的答话。它是应用层的门,不是防火墙 —— TCP 连接先完成,不在名单里的地址拿 `403`(那句是 `<ip> is not in \`server.admin.allow\``),而且有没有配密码回的一样,所以扫端口的人既不知道后面有 API、也不知道哪个密码对。于是公网那条路上真正拦事的是密码:生成的是 24 位,短于 12 位 `check` 会 warn。只想给本机就写 `listen: 127.0.0.1:18080`,或者把自己的网段列进 `allow`。还有一条硬的:`listen` 不是回环地址而 `password` 没写 → `check` 直接 error(`is not a loopback address and no \`password\` is written here`),因为那种组合用的是启动时生成的密码,而它没人看过一眼;回环口和 unix socket 不受这条限制。
- 只有一个账号,所以没有「读得到写不动」的凭据:抓取器用的也是这一个密码,`401` 就是密码不对(没有 `403` 那一档,`403` 只留给来源地址与 CSRF)。
- `/cache/purge` 清的是响应缓存,不是配置:不要求 `If-Match`、不产生新版本、不进审计日志,只回 `{"purged":N,"bytes_freed":B,…}`。正文里的 URL 必须和当初存它时那次请求的 `scheme://host/path?query` 完全一致,`?v=1` 清不掉 `?v=2` 的条目;`server.cache.max_bytes: 0` 时没有存储,返回 409。

### 密码与账号名从哪来,怎么换

两个都只写在配置里,盘上没有第二份凭据文件:

- `server.admin.password` 写了就以它为准;没写,进程启动时生成一个 24 位密码,打到 console(`journalctl -u orbweb -b | grep 管理员` 找得到),**只活到这个进程** —— 不写文件,下次重启就是另一个。启动行里也写了它是哪来的:`admin api on http://127.0.0.1:18080 (account orbweb, bearer password required, password from server.admin.password; …)`,没写时那半句是 `password generated for this process, not written down`。
- **换密码 = 改那一行再重启**(或 `--upgrade`)。它不影响已经登录的浏览器:会话是进程内的,新进程一启就全部作废,所有人重新输一次。
- **改账号名 = 改 `server.admin.account` 再重启**(不写就是 `orbweb`)。名字要 1-64 个 `A-Za-z0-9._+-@`(`deploy-bot`、`ops.admin`、`bot@example.com` 都行),不像 `check` 直接拒(`server.admin: \`account\` \`two words\` is not an account name; …`)。改对之后启动行、`/whoami`、`POST /login` 的 `name`、登录日志与审计都叫那个名;登录本身只输密码,页面上没有账号框。没有改名的接口:从前那个 `PUT /account` 与它写的 `admin-account.txt` 一起删了,不留「运行时改了、重启又回去」的第三种状态。
- `orbweb check` 不生成密码也不留文件,所以 unit 里的 `ExecStartPre=… check` 不会在配置目录写东西。

- 共用这一个密码的脚本要在审计里分清自己:带 `X-Orbweb-Actor: ci-deploy`,否则审计里全是 `orbweb`。

## 零停机升级

`orbweb run --upgrade` 起新进程:新进程先绑住 `server.upgrade_sock`,再给旧进程发 `SIGQUIT`;旧进程停止接受新连接、把监听 fd 顺着那个 socket 交过来、排空存量请求后退出。排空窗口是 `server.grace_period`,**它是下限不是上限** —— 到点之前一路睡满,哪怕早就没东西在排了,见下面「交接为什么要等这么久」。

```sh
orbweb run -c /etc/orbweb/orbweb.yaml --upgrade
```

- **交接是旧进程「推」过来的**:pingora 只在收到 `SIGQUIT` 时才发送 fd —— `SIGTERM` 是普通优雅停机,不发 fd。这一枪由新进程自己开:它在 `server.pid_file` 里找到旧进程,等**自己的接收端真的绑上了 `upgrade_sock`** 再打这一枪(判据是那个名字换成了新的 inode —— pingora 在 `bootstrap()` 里先 `unlink` 再 `bind`;不能用 `connect()` 去探,接收端只 accept 一次,探一下就把交接要用的那条连接吃掉)。晚一点没关系(旧进程 `connect` 失败会重试 5 次 × 1s),但**接收端根本起不来**时不能开枪:那一枪之后旧进程就开始排空,新进程却还没拿到端口。少了这一枪,新进程等几秒拿不到 fd 就退出 1,旧进程完全不知道有人在等 —— 配置改了、新二进制也起了,流量一步没挪。
- **`pid_file` 里那个 pid 必须还活着,而且还得是个 orbweb**:`/proc/<pid>/exe` 的名字对不上就当没有旧进程。pid 会被回收,对着一个复用了同一个数字的数据库发 `SIGQUIT`,是拿别人的服务换自己一次重启。
- 没有旧进程时 `--upgrade` 退化成普通启动(warn 一句 `holds no running orbweb`,然后自己 bind),不再卡在等 fd 上。`--test --upgrade` 只校验配置、不发信号,否则一次语法检查就把在跑的代理停了。
- **fd 继承只在 Linux**(pingora 的实现限制)。非 Linux 上 orbweb 在启动前就退出 1 并说明原因,而不是等 `bootstrap()` 里冒出一个没有上下文的 `ECONNREFUSED`:

  ```text
  orbweb: --upgrade hands listening sockets to the new process, which pingora supports on Linux only
  ```

- 两个进程可以短暂同时持有监听口;`server.upgrade_sock`(默认 `/tmp/orbweb.sock`)必须对两者可见。
- **`server.upgrade_sock` 的三条硬约束现在由 orbweb 在发信号之前预检**(pingora 自己一条都不查):父目录要存在且可写、路径 ≤107 字节(`sockaddr_un` 装不下就是 `UnixAddr::new().unwrap()` 的 panic)、那个名字上不能是普通文件(交接会**无条件 `unlink`** 它)。任何一条不满足 → 直接退出并点名是哪一条:旧进程原样继续服务,pid 文件不动,那个文件也没被删。建出来的 socket 仍是 pingora 给的 `0666`(本机任何用户都能连上去收走监听 fd),所以路径还是要放在服务用户自己的目录下、别指到任何有意义的文件上。
- **同一时刻只跑一次交接**,现在有锁兜着:接棒期间独占 `<upgrade_sock>.lock`(0600、内容为空、只用来 `flock`,交接窗口一关就放),第二个 `--upgrade` 在发信号之前就退出并说 `... is held by another --upgrade: only one handover can run at a time`。以前是两个进程抢那个被 `unlink` 再 `bind` 的名字:拿到 fd 的是后起来的那个,而先起来的那个可能已经开过枪 —— 旧进程正在排空,fd 却发给了别人。`tmp/deploy_probe.sh` 在这种竞争里会红,别把它当探针误报。
- **管理口是 `unix:/path` 也会等名字空出来**,与 TCP 同一套逻辑(`admin::bind_waiting_unix`,100ms 一轮,上限 `server.grace_period` + 5s):旧进程排空期间一直握着那个名字,而且它退出时不 `unlink`,所以新进程要等它松手、再把留下的空文件删掉重新 bind。以前是探一次「有人在听」就让开(那条规则是为冷启动写的),于是 `unix:` 管理口的实例在交接之后**整个进程寿命没有 API**,只有一行 error,现网因此只能用 TCP。名字从旧进程换手到新进程之间理论上会有零点几秒 `ECONNREFUSED`(旧进程退出到下一轮 bind 之间),50ms 一轮的探针实测一次没落空;要判断「是不是永远没了」,看新进程日志里有没有 `something is still listening`。
- **`server.admin` 的端口不在交接名单里**:fd 交接搬的是 pingora 自己的监听 socket,管理口是 axum 绑的,新进程只能重新 bind —— 而旧进程要到排空结束才松手。所以新进程等这个口(`admin::bind_waiting`,等 `server.grace_period` + 5s,先打一行 warn 说明在等谁),等到就用,等不到才记 error 放弃:一个代理了几周、直到有人去点 `/ui/` 才发现没有 API 的进程,不如多等十秒。两个 `bind_waiting*` 都是 100ms 一轮 —— 端口与 socket 名在旧进程退出的那一刻就空出来,每慢一毫秒就是探针上多一次 `000`。
- 交接要发 fd,所以手工停旧进程时发 `SIGQUIT`。排空本身两个信号都做 —— pingora 0.9.1 的语义是 `SIGQUIT` = graceful **upgrade**(停接受 → 发 fd → 排空),`SIGTERM` = graceful **terminate**(停接受 → 排空,不发 fd),见 `pingora-core/src/server/mod.rs` 的 `init_signals` 注释。
- 验证:`tmp/upgrade_check.sh`(**55 项**)只能在 Linux 跑,容器口径见 [06-development.md](06-development.md)。原来那批断言的是升级期间一条请求都不掉:在途那条(2.5s 的后端)拿到完整响应,期间每几毫秒一次的短请求全部 200,旧进程退出,`listen:` 里 reload 拒掉的那一项在新进程上开始监听,管理口在交接之后仍然应答,冷启动的 `--upgrade` 会 warn 并自己 bind。这一轮加上四组:①`/status` 的 `handover` 报出各阶段耗时与「从哪个 pid 接的」;②同时起两个 `--upgrade` —— 后到的那个在发信号之前就被拒、立刻退出,打流期间 0 掉流,pid 文件指向活下来的那个;③把 `upgrade_sock` 分别指到普通文件、不存在的目录、130 字节长的路径,三次 `--upgrade` 全部非零退出,旧进程毫发无损(还在服务、pid 文件不动、那个普通文件还在原地);④`admin.listen: unix:/path` 的实例做一次交接,50ms 一轮的 `/healthz` 探针与打流同时跑,交接之后新进程仍在回答那个 socket,日志里没有放弃那行。
- **交接花了多久,一条 curl 就能读回来**:`GET /status` 的 `handover` 是 `{from_pid, phases:[{phase, ms}]}`,毫秒数从「这个进程决定接棒」那一刻起算。容器实测(`grace_period: 5s`,同机打流):`Bootstrap 0` → `BootstrapComplete 1005`(监听 fd 到手)→ `Running 1071`(开始服务)→ `admin_api 5085`。前三个就是流量真正换完手的时刻;最后一个要等旧进程排空完才拿得到管理口(`grace_period` 是下限),不是失联,见上面两条。冷启动的进程 `handover` 是 `null`,字段口径见 [07-admin-api.md](07-admin-api.md)。

### 换二进制的同时不丢 systemd 监管

`orbweb run --upgrade` 自己会发那一枪 `SIGQUIT`,所以它不需要 unit 配合 —— 但手工起来的进程不归 unit 管。反过来,`systemctl restart` 是先 stop 再 start,新进程起来时旧进程早走了,只能冷 bind(实测 16 秒空档,那 15 秒是 `grace_period` 排空上限)。两者拼起来才是零停机且最后仍归 systemd 的顺序:

```bash
install -m 0755 target/release/orbweb /usr/local/bin/orbweb.new && mv -f /usr/local/bin/orbweb.new /usr/local/bin/orbweb
mkdir -p /etc/systemd/system/orbweb.service.d
printf '[Service]\nExecStart=\nExecStart=/usr/local/bin/orbweb run -c /etc/orbweb/orbweb.yaml --upgrade\n' \
  > /etc/systemd/system/orbweb.service.d/upgrade.conf
systemctl daemon-reload
runuser -u orbweb -- setsid /usr/local/bin/orbweb run -c /etc/orbweb/orbweb.yaml --upgrade &   # 先让接棒的人站好
sleep 3
systemctl kill -s QUIT orbweb                                                                  # 在跑的把 fd 推给他
# 现在服务由那个手工进程顶着,unit 是 dead。再交一次,这次接棒的人是 systemd 起的:
systemctl restart orbweb   # unit 是 dead,所以这是 start;它带着 --upgrade,自己会给手工进程发那一枪
sleep 6                    # 手工进程交完棒自己排空退出,不用再动它
rm -f /etc/systemd/system/orbweb.service.d/upgrade.conf && systemctl daemon-reload
```

五个坑,每一个都踩过:

- **`systemctl kill -s QUIT orbweb` 不能单独用**。QUIT 之前必须已经有人在等 fd,否则旧进程重试五次(`Max retry: 5 reached … ENOENT`)就当下班处理,继续排空到退出;而它是**干净退出**,`Restart=on-failure` 不管,服务就这么躺平(部署机上实测:80/443 空了 40 秒)。
- **接棒的手工进程要用服务账号起**(`runuser -u orbweb`)。用 root 起,它期间签出的证与写的状态文件会落在 root 手里,归位之后 unit 里的 `User=orbweb` 反而写不动。
- **`--upgrade` 的 ExecStart 要留到最后一次交接之后再删**。删早了,systemd 那次 start 会当冷启动去 bind,撞上还没排空的旧进程,管理口只能靠 `bind_waiting` 等。
- **最后一次交接之后别再照 pid 文件补一枪 QUIT**。带 `--upgrade` 起来的进程自己会读 pid 文件发 QUIT(日志里那句 `SIGQUIT sent to pid …`),而它一启动就把 pid 文件写成了自己的 pid —— 这时 `kill -QUIT "$(cat /run/orbweb/orbweb.pid)"` 打中的是**刚接棒的新进程**:它发完 fd 就干净退出,`Restart=on-failure` 不管,80/443 从此没人听,直到有人手工 restart。2026-12-25 04:13 在部署机上实测:交接本身是成功的(`upgrading from pid 3030913`、同一个 pid 同时持有 80/443),补的这一枪之后 `SIGQUIT received, sending socks` → `All runtimes exited`,端口空了 40 秒。
- **交接期间从公网打着那几个口**,别只在本机 `curl`:交接动的就是公网那几个监听口,而管理口不在 fd 交接名单里(它要等新进程重新 bind)。`tmp/deploy_probe.sh` 干这个 —— 四条并行循环(80 带 `Host` 头期望 301、80 裸 IP 期望 404、443 期望 200、管理口 `/healthz` 期望 200),结束按「期望 vs 实到」各打一行。要盯的是 `000`(端口空了)与 5xx。裸 IP 那条只能证明「有人回答」:Host 是裸 IP 时对不上任何 `server_names`,落默认站点就是 404,想验 `redirect_https` 得带上 `Host`。
- **接棒的老进程松手之后还要几十秒才退出**,这不是没交接干净,判断标准是 `ss -tlnp`:监听口已经在新 pid 手里,老进程就再也接不到新连接了,别去 `kill` 它。为什么这么久见下面一节。
- 交接之后核对三件事:`systemctl show -p MainPID --value orbweb` 等于 `cat /run/orbweb/orbweb.pid`、`ss -tlnp` 上 80/443/管理口是同一个 pid、`pgrep -a orbweb` 只剩这一个。

### 交接为什么要等这么久

2026-12-28 14:41 在部署机上把旧进程(3245947)的日志逐行对过,从收到 `SIGQUIT` 到进程消失是 **40 秒**,其中 **20 秒是两次无条件睡眠**,与有没有存量请求无关:

| 段 | 用时 | 出处 |
| --- | --- | --- |
| 收到 `SIGQUIT` → `listener sockets sent`(fd 交出去) | 同一秒 | 日志三连,交接本身不花时间 |
| fd 交完 → `Broadcasting graceful shutdown` | **+5s** | pingora 常量 `CLOSE_TIMEOUT = 5`,`server/mod.rs:66,307`,`sleep` 无条件 |
| 广播 shutdown → `grace period ends` | **+15s** | `server.grace_period` 传成的 `grace_period_seconds`,`server/mod.rs:806-811` 是 `thread::sleep`,**睡满为止** |
| 逐个 runtime `shutdown_timeout(graceful_shutdown_timeout_seconds)` | 实测每个 0.25–2.5 ms | 默认 5s 上限;orbweb 没暴露这个键 |
| `All runtimes exited, exiting now` → `process::exit(0)` | — | `server/mod.rs:626-629` |

- 那 15 秒里**没有任何东西在排空**:14:41:27 广播 shutdown 的那一刻,9 个 service 全立刻报 `exited`(`Shutting down 0.0.0.0:80` / `:443` 也在同一秒),后面的 runtime 收尾是 µs–ms 级。
- 所以 `server.grace_period` 的语义是「**至少**等这么久」:它给存量请求让路,但不会因为有请求在跑而延长,也不会因为没请求而缩短。长连接真正能活多久是 `grace_period + graceful_shutdown_timeout_seconds`(默认 5s,未暴露),超过就被 `shutdown_timeout` **abort**,不是优雅关闭。
- 想让交接的尾巴短,就降 `server.grace_period`(静态与 API 请求都在毫秒级,5s 足够);反过来,WebSocket 多的场景放大它才有意义 —— 反正那 15 秒救不了一条比它更长的隧道。`TimeoutStopSec` 要大于 `grace_period + 5s`(unit 里是 `45s`,`grace_period` 若放大到 40s 以上要一起动)。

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
- `KillSignal=SIGTERM` 是优雅停机:pingora 收到 SIGTERM 就停止接受新连接、排空存量请求(等 `server.grace_period`,那是**下限**:固定睡满,见「交接为什么要等这么久」)再退出,只是**不发监听 fd** —— 发 fd 是 SIGQUIT 独有的 graceful upgrade。要让 unit 完成交接就显式发一枪 `systemctl kill -s QUIT orbweb`。`TimeoutStopSec=45s` 必须明显大于 `server.grace_period`(默认 15s),否则 systemd 会在排空中途 `SIGKILL`。
- 降权靠 `User=`/`Group=`(见「前台与 daemon」),不靠 `server.user`/`server.group`。
- `ProtectSystem=strict` 下只有 `ReadWritePaths=/etc/orbweb /var/lib/orbweb /var/log/orbweb /run` 可写:配置(热加载的 probe、Admin API 写回)、证书/ACME 状态、访问日志、pid 与 upgrade socket。
- **`PrivateTmp=true` 与默认 pid 文件的冲突**:默认 `pid_file: /tmp/orbweb.pid` 会落进服务的私有 `/tmp`,宿主机上的 `orbweb reload` 看不到它。要么用 `systemctl reload orbweb`(走 `$MAINPID`,推荐),要么把 `server.pid_file` 指到 `/run` 下对 `User=orbweb` 可写的路径。
- **`ProtectSystem=strict` 与配置目录**:热加载要往入口文件旁边写 probe(见热加载一节),所以 `ReadWritePaths` 必须包含 `/etc/orbweb`,漏了就是每一次 reload 都被拒。入口配置里通常有 admin 密码,建议目录 `0775 root:orbweb`、入口文件 `0640 root:orbweb` —— 组要写成服务账号,否则 `PUT /config` 与 probe 都写不进去。没写 `password` 时每次重启都换一个密码,那是缺省行为(见上面「密码与账号名从哪来,怎么换」),不是权限问题 —— orbweb 不在配置目录写凭据文件,`ReadWritePaths` 少给一格也改变不了它。`daemon: true` + `server.user` 那条路另有一坑:换账号发生在 pingora 的 `daemonize()` 里,发生在建服务之前,于是它建出来的东西(证书目录、日志、pid 文件)属主是 root、服务账号读不动 —— systemd 下保持 `daemon: false`,降权交给 unit 的 `User=`(见「前台与 daemon」)。
- **`ProtectHome=true` 会吃掉 `/home` 下的静态根**:静态 `root`/`alias` 指到 `/home/...` 时(把站点放在用户家目录是很常见的临时做法),`ProtectHome=true` 给服务看到的是空的 `/home`,那些站点**全部 404**。`check` 与启动现在会 warn `site … location #N: /home/… cannot be read (No such file or directory), every request here will 404; under systemd, ProtectHome=true shows the service an empty /home`(根是一个文件时换成 `is not a directory`),但仍然是 warn 不是 error —— 部署还没落文件是合法状态。用 `ProtectHome=read-only`(仓库 unit 已改)。
- **`KillSignal=SIGQUIT` 时普通停机会留下两行 ERROR**(仓库 unit 默认 `SIGTERM`,不会有;显式 `systemctl kill -s QUIT` 才会有):SIGQUIT 同时也是 fd 交接信号,于是停机时进程会试着把监听 fd 发给「等它的新进程」,没人等就重试到上限:

  ```text
  ERROR pingora_core::server::transfer_fd] Max retry: 5 reached. Giving up sending socket to: /run/orbweb/orbweb.sock, error: ENOENT
  ERROR pingora_core::server] Unable to send listener sockets to new process: ENOENT: No such file or directory
  ```

  无害 —— 只有 `orbweb run --upgrade` 才需要这批 fd。这就是 unit 默认 `KillSignal=SIGTERM` 的理由:排空语义一模一样,而停机不会平白多出五秒重试和两行没人认领的 ERROR。
- 部署机上的对照(`grace_period: 15s`,前面是 Cloudflare 这种会长期挂着空闲 keepalive 连接的代理):`KillSignal=SIGQUIT` 的停机先打 `SIGQUIT received, sending socks and gracefully exiting`,五秒之后交不出去,留下上面那两行;换成 SIGTERM 只有 `SIGTERM received, gracefully exiting`,一行 ERROR 都没有。两种信号都要等存量连接排空,所以 `systemctl restart` 实测 16 秒 —— 那 15 秒是排空上限而不是卡住:前置代理的空闲长连接不会自己先走,要快就调小 `server.grace_period`。
- 二进制升级(unit 注释里的两种做法):手工 `orbweb run ... --upgrade` 一条命令就够(新进程自己 `SIGQUIT` 旧进程);交给 unit 管时顺序反过来 —— 先用新二进制带 `--upgrade` 起(它在等 fd),再 `systemctl kill -s QUIT orbweb` 把 fd 发出去。这一步别用 `systemctl stop`:默认信号是 SIGTERM,fd 不发,交接退化成「旧的走了、新的重新 bind」,那一瞬间会掉连接。
- **别给这个 unit 加 `RuntimeDirectory=orbweb`**:systemd 在 stop 时删掉整个 `/run/orbweb`,而 `server.pid_file` 与 `server.upgrade_sock` 就住在那儿(`write_pid_file` 自己会建目录,不必让 unit 代劳)。删掉的后果是下一次 `--upgrade` 在 pid 文件里找不到人,于是「热升级」退化成冷 bind:新进程 warn 一句 `holds no running orbweb`、自己去 bind 80/443、撞上还没排空的旧进程、重试到上限之后 proxy 线程 panic,留下一个只有管理口的半死进程 —— 而它已经把 pid 文件写成了自己的 pid,下一个接手的人更找不着。这条是部署机上连踩两次换来的。
- 手工起的那个进程不归 unit 管:unit 的主进程交接完就干净退出,`Restart=on-failure` 不会补,于是流量在一个 systemd 看不见的进程上。要把它收回 unit 名下,再走一次同样的交接 —— 给 unit 挂一个临时 drop-in 把 `ExecStart` 换成同一行加 `--upgrade`,然后 `systemctl start orbweb`:第三个进程从第二个手里接走 fd,主进程重新是 unit 的,drop-in 删掉就行(放 `/run/systemd/system/` 下的话重启自动消失)。别指望 `systemctl restart` 收尾:那时端口已被手工进程占着,新进程 bind 不上,proxy 线程 panic 之后它只剩一个管理口。

## Docker

`deploy/Dockerfile` 是三阶段构建(node:24-alpine 出前端产物 → rust:1-slim 编译 → debian:trixie-slim 运行,非 root 用户 uid 65500):

```sh
docker build -f deploy/Dockerfile -t orbweb .
docker run --rm -p 8080:8080 -v $PWD/conf:/etc/orbweb:ro orbweb
```

- `ENTRYPOINT ["orbweb"]` + `CMD ["run", "-c", "/etc/orbweb/orbweb.yaml"]`:镜像参数直接接子命令,例如 `docker run --rm orbweb check -c /etc/orbweb/orbweb.yaml`。
- 管理页面是**内嵌在二进制里**的(`src/ui.rs` 的 `include_dir!` 吃 `web/dist`),而检出里根本没有 `web/dist`(`web/.gitignore`),`build.rs` 只把它建成空目录 —— 少了 `web` 那一阶段,镜像照样编译通过、跑得好好的,只有 `/ui/` 回一句「这个二进制里没有管理页面」。所以那一阶段先 `pnpm install --frozen-lockfile` 再 `pnpm build`,后面跟一句 `test -s dist/index.html`:空目录不是编译失败,是一个没页面的二进制。运行阶段不需要 node。
- `.dockerignore` 把 `target/`、`web/node_modules/`、`web/dist/` 挡在构建上下文之外:前两者是白传给 daemon 的一大堆,`web/dist/` 更要挡 —— 宿主机上那份会顶替镜像里刚建出来的那一份。
- 编译阶段装的是 `cmake g++ make perl pkg-config`:`pingora-openssl` 把 OpenSSL **vendored** 进来自己编(要 perl 与 make),`libz-ng-sys` 用 cmake + C++ 编 zlib-ng。原先装的 `libssl-dev` 在这里没用到 —— 链的是 vendored 那份,不是发行版的。
- 依赖预热那一层是先拿一个 `fn main() {}` 把依赖编好,再拷真源码重编。`COPY` 保留文件自己的 mtime,而检出的源码比刚编出来的那个桩还**旧**,cargo 于是认为 crate 是新鲜的:重编那一步 0.1 秒就"完成",镜像里装的是那个 457 KB 的桩 —— 它跑得起来、退出码 0、什么都不打印、也没有页面。所以最后一步先 `find src build.rs web/dist -exec touch {} +` 再 `cargo build`。
- 实建验证过:`docker build -f deploy/Dockerfile -t orbweb .` 出来的二进制 25.8 MB(`orbweb 0.1.0`),容器里 `GET /ui/` 回 200 `text/html`,`/ui/assets/index-<hash>.js` 与宿主机 `web/dist` 那份 **md5 相同**。
- 镜像里的 `/etc/orbweb` 只是仓库的 `conf/` 当默认值,真实配置挂到 `/etc/orbweb`,状态(证书、日志)挂到 `/var/lib/orbweb`。
- `HEALTHCHECK` 只判断「8080 上有人接受连接」,配置正确性由启动时的 `check` 保证;如果你的 listener 不叫 8080,得改这条 HEALTHCHECK。
- 容器里 `--upgrade` 走的是 Linux 路径,但 `upgrade_sock` 默认在 `/tmp`,不在挂载卷里的话新旧两个容器看不见同一个 socket 路径。常规做法是起新容器换掉旧容器,接受端口交接瞬间的少量重连;要真零停机,得把 socket 放到共享卷并让两个进程同时存活。

## pid 文件与 `orbweb reload` 怎么找进程

- 路径来自 `server.pid_file`,默认 `/tmp/orbweb.pid`(`config.rs::DEFAULT_PID_FILE`)。
- **daemon 模式由 pingora 在 daemonize 时写;前景模式由 orbweb 自己写**(`main.rs::write_pid_file`,会顺手建父目录)。原因:`orbweb reload` 两种模式都得找到进程,而 systemd 下进程一直在前景。写不进去只 `warn`(`cannot write …: …; \`orbweb reload\` will not find this process`),不影响启动。
- `orbweb reload` 的动作:读该文件 → `parse::<i32>()` → `kill(pid, SIGHUP)`。失败报文分别是 `<path>: <io 错误>`、`<path> does not hold a pid`、`cannot signal pid <n>: <io 错误>`。
- 它**不检查**这个 pid 是不是 orbweb;pid 被复用时会把 `SIGHUP` 发给别人。前景 + systemd 的环境用 `systemctl reload` 更稳。
- `server.upgrade_sock` 默认 `/tmp/orbweb.sock`,只被 `--upgrade` 用到。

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
| reload 后配置没变 | 结构指纹不匹配,整次被拒 | 看 error log 的 `reload failed, keeping the running configuration: …`,按点名的项走 `orbweb run --upgrade`。 |
| 证书快到期了却没续上,`GET /certs` 的 `pending.error` 是 `… the CA did not answer within 1m` | CA 连上了却不回话:DNS 切过去被黑洞的地址、吞掉 socket 的出口代理、被压垮的私有 CA。每一次 CA 请求都有期限(单发 60s,两个轮询调用 240s) | 超时算一次失败,进退避(60s 起、封顶 6h),旧证继续服务,`pending.retry_in_secs` 说下一轮什么时候试。要查的是出口网络与 `ca` / `ca_root`,不是配置写法,见 [08-tls-acme.md](08-tls-acme.md) |
| 启动卡约 30 秒后 panic | 端口被别的进程占着:pingora 的 `bind_tcp` 对 `EADDRINUSE` 重试 30×1s,然后在服务里 panic,此时别的 listener 已经在收流量 | 先 `orbweb run -c ... --test`,它自己会逐个试绑并报 `listen <id>: bind <addr>: Address already in use`。`check` 不绑端口,查不出这个。 |
| `check` 通过但起不来 | 端口占用、证书文件权限、`pid_file` 目录不可写 | 用 `--test`;`ProtectSystem=strict` 下确认路径在 `ReadWritePaths` 里。 |
| reload 被拒 `cannot write <入口文件>.probe: Read-only file system` 或 `Permission denied` | 配置目录对服务用户不可写:`ProtectSystem=strict` 把 `/etc` 挂成只读,或者目录属主是 root 而进程跑在 `User=orbweb` 下 | 把配置目录加进 `ReadWritePaths` 并让它对服务账号可写(见 systemd 一节)。`check`、启动日志与 `orbweb reload` 的退出码现在都会说出这件事,但测的是**跑这条命令的那个用户**:root 手跑通过,不代表 `User=orbweb` 的服务写得进去 |
| 静态站点全 404,`root` 指向 `/home/...` | unit 的 `ProtectHome=true` 给服务看到的是空的 `/home` | 改 `ProtectHome=read-only`;`check` 会先 warn(见 systemd 一节),确认方式是 `systemctl edit` 加一行 `ProtectHome=false` 再请求一次 |
| 带 `.`/`..` 段的路径 404,而 nginx 回 200 | orbweb 不规范化点段,逐段拼接时直接拒绝 | 让客户端或前面那层代理先规范化;复现方式 `curl --path-as-is`,见 [04-features.md](04-features.md) 的静态文件 |
| journald 里成串 `Fail to proxy: Downstream ConnectionClosed … while reading request headers`、`H2 handshake error`、`Downstream handshake error … TLSHandshake` | 公网扫描器与半开连接:客户端在请求头读完之前就断开,或对着 443 讲非 TLS 的话。pingora 把这些报成 ERROR | 客户端侧行为,与业务无关。按 target 关掉那几路就清静了:`RUST_LOG='info,pingora_proxy=off'`;`H2 handshake error` 在 `pingora_core::apps`、`Downstream handshake error` 在 `pingora_core::services::listening`,写法同理。运行中也能关:`PUT /log/level {"level":"off","target":"pingora_proxy"}`(不写回配置,重启失效)。别调全局级别,那会连真错误一起丢 |
| `cargo` 打印 `failed to auto-clean cache data … Permission denied` | 全局 registry 里有 root 属主的旧目录挡住 cargo 的缓存 GC | 与 orbweb 运行无关,只是构建期告警。彻底消掉:`sudo chown -R "$(whoami)" ~/.cargo/registry/src`。 |
| 启动就一条 `server.error_log only takes effect …` | 前景模式跑,配了 `error_log` | 预期告警。systemd 下让 journald/stderr 收日志,或改 `daemon: true`。 |
| 启动就一条 `server.user/server.group only take effect …` | 前景模式配了降权 | 预期告警。改用 unit 的 `User=`/`Group=`。 |
| 每次重启密码都不一样、`/ui/` 每次都重新要密码 | 没写 `server.admin.password` —— 生成的那一个本来就只活到这个进程 | 在配置里把 `password` 写死;不想写死就每次从 `journalctl -u orbweb -b | grep 管理员` 读当次那个 |
| `curl` 打管理口全 `401`,而页面能登录 | 密码换了(没写 `password`,重启就是另一个),脚本里还是旧密码 | `journalctl -u orbweb -b | grep 管理员` 看现在这个;要脚本稳定就把 `server.admin.password` 写进配置 |
| 改完配置 `orbweb reload` 退出 0 但没生效 | 退出 0 只代表信号送达 | 看 error log 是否 `reload failed`;或看有没有 `listener <id>: reloaded, N site(s) -> M site(s)`。 |

## 调优

默认值都来自 `src/config.rs` 的 `Default` 实现(不是文档编的),`conf/orbweb.yaml` 里写的就是同一批数值。

| 字段 | 默认 | 影响什么 | 生效方式 |
| --- | --- | --- | --- |
| `server.threads` | `4`(`DEFAULT_THREADS`) | **所有 listener 加起来**的工作线程数:写了 `listen[].threads` 的口先扣掉自己的份额,剩下的按口数摊(`Config::worker_shares`,余数给前几个,每人最少 1),后台服务另各占 1 个。各口的活不一样时在这儿点名 —— `:80` 只做 `redirect_https` 给 1,`:443` 拿剩下全部,比让两个口平分预算多出一倍的忙时。写 `0` 不报错,运行期按 `max(1)` 当 1 用。要按**这个进程能跑到的 CPU 数**给:容器里那是 CPU 配额,不是宿主机核数 —— 超配额不会更快,只会让 worker 在调度周期内把配额烧光然后干等(CFS 限流),等的那段落在延迟尾巴上。这一形状在**自己的**容器里量过(`--cpus 2`、同一二进制、只改 `threads`:静态带日志 keepalive 2 线程 68 124 RPS / P99 58.7ms,8 线程 53 306(−21.8%)/ P99 76.9ms,新建连接 −32%,容器 `nr_throttled` 由 0 涨到 +164 次;同轮 nginx 2 worker 两遍都是 18 万上下,所以掉的那 22% 是自己的线程数不是机器在漂,见 [WORKLOG.md](../WORKLOG.md) 6.56),`check` 会 warn。反代新建连接的量也按它加:2 线程 40.9k RPS、4 线程 46.0k、8 线程 42.0k(同机 nginx 2 worker 48.5k,但加到 4 worker 反而掉到 37.6k),所以别照抄 nginx 的 `worker_processes`;每个线程约 1–2 MiB 常驻,见 [11-roadmap.md](11-roadmap.md) 的基准 | `--upgrade` |
| `server.upstream_keepalive_pool_size` | `128` | 上游保活连接池容量,决定同一后端能复用多少条空闲连接。pingora 0.9 起是**所有线程共用的一个全局 LRU**,容量按 `这个值 × server.threads` 算,所以它和线程数是一根绳上的两个刻度。偏小 → 高并发下不断新建 TCP/TLS,`connect_timeout` 更容易触发 504;偏大 → 多吃 fd 与后端连接额度,要和 unit 的 `LimitNOFILE` 一起看。 | `--upgrade` |
| `server.max_retries` | `3` | **总尝试次数(含第一次)**,pingora 的循环是 `while retries < max_retries`;`0` 被 `check` 拒(会导致空回复)。upstream 的 `retries` 超过它时会被全局上限压住并告警。 | `--upgrade` |
| `server.watch_config` | 未设 = 关 | 配置文件轮询周期。开了就不用记得发 `SIGHUP`,代价是每秒/每几秒 `stat` 一遍配置文件、外加每个 `include:` 目录一次 `read_dir` 的开销(可忽略)与「两个写入者」的风险。Linux 上目录事件会提前触发同一次检查,周期只兜底;其它平台的延迟等于周期本身。 | `--upgrade` |
| `server.grace_period` | `15s` | 优雅停机留给存量请求的窗口,**但它是下限不是上限**:pingora 到点之前一路睡满,所以它同时是「交接/停机至少要这么久」的时长。超过它之后再给每个 runtime 5s(`graceful_shutdown_timeout_seconds`,pingora 常量,未暴露),还没跑完的请求与隧道就被 abort。`TimeoutStopSec` 要大于 `grace_period + 5s`。WebSocket 等长连接多的场景要放大,同时放大 `TimeoutStopSec`。 | `--upgrade` |
| `server.cache.max_bytes` | `256m` | 响应缓存的总字节预算,满了按 LRU 淘汰。`0` 全局关掉响应缓存。条目数 ≈ 预算 / 平均对象大小,预算打满时淘汰扫描才成为热点。 | `--upgrade` |
| `server.cache.max_object_size` | `4m` | 超过它的响应照常流式转发,只是不存储。调大它前先确认对象分布,否则只是把预算喂给少数大对象。 | `--upgrade` |
| `limits.rate` / `limits.burst` | `rate` 无(不限);`burst` 默认取 `rate` | 每 key 的令牌桶。`burst` 决定能容忍多大的突发,`rate` 是稳态上限。 | 热加载 |
| `limits.concurrent` | 无(不限) | 每 key 同时在途的请求数,槽位随请求 drop 归还(客户端提前断开也归还)。 | 热加载 |
| `limits.status` / `limits.retry_after` | `429` / 未设时按 refill 估计,最小 1s | 超限的状态码与 `Retry-After`。并发超限用配置值。 | 热加载 |
| `max_body_size` | 未设 = 不限 | 请求体上限,站点级 + location 级,`0` 解除站点上限;声明的长度超了先拒,chunked 在流式转发时逐块量。 | 热加载 |

判断该调哪个的粗略依据:

- 上游连接建立慢、504 集中在突发时刻 → 先 `upstream_keepalive_pool_size`,再看 `connect_timeout`。
- 内存随运行时间涨 → 看 reload 日志里的 `cache: N of M bytes held`;涨到 `max_bytes` 就该停,继续涨说明漏在别处。
- 429 误伤 → 是 `key` 选错(共享出口 IP)而不是 `rate` 太小:先给 listener 配 `real_ip_from` 让转发的地址参与判定,再谈 `rate`。
- fd 不够 → `LimitNOFILE` 与 `upstream_keepalive_pool_size` 成对调整。
