# 开发

## 构建与检查

```sh
cargo build                      # debug,端到端脚本用的就是这个二进制
cargo build --release            # lto=thin, codegen-units=1
cargo build --no-default-features # 不带内嵌页面的二进制(只有 API,少 ~3 MB)
cargo test                       # 单元测试(全在 src/ 内的 mod tests)
cargo clippy --all-targets -- -D warnings
rustfmt --edition 2024 --check src/*.rs
cd web && pnpm install           # 前端依赖(只有 `web/` 需要 node)
cd web && pnpm build             # 产出 web/dist,cargo 把它编进二进制
cd web && pnpm test              # 前端单元(vitest,245 项 / 19 个文件,2026-12-30 实测)
cd web && pnpm lint              # oxlint
# 下面这些 ./tmp/*.sh 随仓库分发(`.gitignore` 的 `!tmp/…` 白名单收的是脚本本身与它们调用的桩件);
# 脚本跑起来生成的东西不入库:配置(`m2.yaml`、`m3-live.yaml`、`*.last-good/`、`*.d/`)、日志、
# `.out`、`.png`、htpasswd、生成的 web 根与证书
# 每行后面的条数是**某一次实测**的快照,功能一加就会漂;要对数字,以 WORKLOG.md 最近一条为准
./tmp/m2_check.sh                # 端到端:338 项 curl 断言,约 90 秒(断言里的正则一律用 -E,见 WORKLOG 6.146)
./tmp/cache_check.sh             # 响应缓存:173 项断言,约 70 秒
./tmp/watch_check.sh             # 配置 watcher:31 项断言(Linux 与 macOS 各 31),约 70 秒
./tmp/m3_check.sh                # Admin API、浏览器登录、运行时改后端、站点增删改与启停、页面挂在自己的站点后面:353 项断言,约 3 分钟
./tmp/metrics_check.sh           # /metrics、/readyz、日志级别热调:61 项断言,约 10 秒
./tmp/ws_check.sh                # WebSocket 隧道:45 项断言,约 40 秒
./tmp/h2_check.sh                # 后端 HTTP/2:回源这一跳的 ALPN 与透传,20 项断言,约 20 秒
./tmp/logs_check.sh              # 日志实时流(SSE)、慢请求口径、journald 定级:105 项断言,约 20 秒
./tmp/fb_check.sh                # 「上一次能用的配置」那份缓存:19 项断言,约 50 秒
./tmp/ai_check.sh                # AI API 代理:闸门、凭据替换、前缀映射、流式提前转发、三种失败路径都不重试:36 项断言,约 20 秒
./tmp/aih2_check.sh              # ai_proxy 的回源协议:谈成 h2 与谈不成回退 h1,两边都由源站访问日志作证,10 项断言,约 15 秒
./tmp/dnsrefresh_check.sh        # 域名后端换地址与「解析失败就用上一批地址」:改 /etc/hosts,**只在容器里跑**,9 项断言,约 2 分钟
./tmp/shutdown_check.sh          # 停机窗口里已接手的连接不被切:13 项断言,约 2 分钟(要 restart 十轮)
./tmp/socket_activation_check.py # socket activation 的 fd 认领:16 项断言(含管理口那一发的认领),**只能 Linux**,argv[1] 传二进制路径
./tmp/acme_check.sh              # ACME 首次签发、续期与两个实例共用状态目录,要 pebble + challtestsrv:66 项断言,约 130 秒
./tmp/dns01_check.sh             # ACME DNS-01 与通配符(hook 写 TXT),要 pebble + challtestsrv:32 项断言,约 30 秒

# Linux 基准需要 nginx + ab。容器口径:
#   docker run -d --name orbweb-dev --platform linux/arm64 -v "$PWD":/src:ro \
#     -e CARGO_TARGET_DIR=/target-linux rust:1-bookworm sleep infinity
#   docker exec orbweb-dev bash -c 'apt-get update -qq && apt-get install -y -qq \
#     libssl-dev pkg-config cmake clang nginx apache2-utils wrk strace python3'
#   docker exec orbweb-dev bash -c 'cd /src && cargo build --locked'          # 基准用 --release
#   每个 tmp/*_check.sh 都认 BIN=(默认 target/debug/orbweb),所以整套端到端都能在容器里对着
#   Linux 的二进制跑(容器的端口与宿主隔离,可以和宿主上的回归同时跑):
#   docker exec orbweb-dev bash -c 'tar -C /src -cf - tmp | tar -C /work -xf - ; cd /work && \
#     BIN=/target-linux/release/orbweb bash tmp/cache_check.sh'
# tmp/upgrade_check.sh 的 fd 交接用例仅适用于 Linux;历史结果不代表本次已验证。
./tmp/bench_linux.sh             # 与 nginx 同容器对比吞吐/内存:静态、开着 `file_cache` 的静态、开着 `cache.dir` 的缓存命中、开着访问日志的静态、命中缓存的反代、反代,六格 × 两种连接方式,约 3 分钟;`JOBS="cache cachedisk"` 只跑其中几格(要 Linux + nginx + ab)
./tmp/x_alloc.sh                 # 分配计数(要先给 mimalloc 开 debug feature,见下表)
./tmp/x_cost.sh                  # 每请求成本:CPU 与上下文切换(STRACE=1 再加系统调用表),CASE=orbweb2|orbweb4|nginx2|ret|tiny(要 Linux + nginx + ab)
./tmp/proxy_profile.sh           # 反代剖析:吞吐 + wrk 百分位 + /proc 计时 + RSS 三时刻 + syscall,约 1 分钟(要 Linux + nginx + ab + wrk + strace)
```

每套脚本都绑一批固定端口(`180xx`/`181xx`,acme 用 8080/8443/14000),所以跑之前确认没有别的实例或 ssh 隧道占着:`lsof -nP -iTCP -sTCP:LISTEN | grep -E "18[0-9]{3}|8443"`。端口被占时脚本不会把 bind 失败报给你看 —— 那台实例没起来,你看到的是一条 `run --test` 红加某一段整片的 404。

`bench_linux.sh` 与 `proxy_profile.sh` 实际压测 `/bench.html`,并在打流前检查响应状态和文件内容;两边的反代都启用上游连接复用。`proxy_profile.sh` 的 `ORB_THREADS` 是每个 orbweb 监听口的线程数,不是两个口的总数。以前压 `/` 或 `/bench.html/` 的历史数字不能直接当作同一个文件的对比。

**不用托管 CI**:`.github/workflows/ci.yml` 已在 2026-12-29 删掉,验证全部在本地或真机上跑 —— 上面那一列命令就是完整口径,没有别处会替你跑。

要恢复一套 CI,顺序照旧:`web` 那格 `pnpm install --frozen-lockfile` → `pnpm test` → `pnpm lint` → `pnpm build`,产物 `web/dist` 交给 `rust` 那格(它验的是「真页面嵌得进二进制」这条路径),然后 `cargo fmt --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --all-features`,最后把两条构建路径各编一遍(`--all-features` 与 `--no-default-features`)。端到端脚本仍然不进托管 CI,原因不再是「不入库」(脚本已经入库,里面写的是仓库相对路径),而是它们要真端口、真进程、真文件系统,断言也按本机行为写(macOS 与 Linux 的差别在停机语义与 fd 交接那几套上是硬约束)。要搬进去得先在 Linux 上把每一套跑通,再逐套加进作业。

**没有 node 就编不过带 UI 的默认 feature**:`build.rs` 检查 `web/dist/index.html` 与一个非空 JS 资产,缺了直接
`assert` 编译失败(它**不**建空目录糊过去 —— 空目录会让 `/ui/` 变成一个「有页面但打不开」的二进制)。所以要么先
`cd web && pnpm build`,要么 `cargo build --no-default-features`(纯 API,`/ui/` 回答一句「这个二进制里没有管理页面」)。改过 `web/dist` 会自动重编二进制(`cargo::rerun-if-changed=web/dist`)。前端产物不入库(`web/.gitignore`),所以要带页面的构建必须先 `cd web && pnpm build`(`deploy/Dockerfile` 的 `web` 阶段就是替这一步做的,它跑完还会 `test -s dist/index.html`);`--no-default-features` 那条路不碰 node。

前端工具链的版本要求写死在 `web/package.json`:`engines.node >=22.22.0` 与 `packageManager: pnpm@<版本>`。Ubuntu 24.04 这类发行版的仓库里还是 node 18,连依赖都装不上,要先换源升 node(NodeSource 或 nvm)。pnpm 走 corepack(`corepack enable pnpm`),它按 `packageManager` 那一行下载指定版本 —— `corepack enable` 自己先下到的那个版本被回掉是正常的,不是装错。`web/` 下如果躺着 `package-lock.json`,那是 npm 的历史遗留:项目只用 pnpm,入库的锁文件是 `pnpm-lock.yaml`,`npm ci` 会装出另一棵树。

`cargo` 每次都会打印 `failed to auto-clean cache data … Permission denied`:全局 registry 里有几个 root 属主的旧目录挡住 cargo 的缓存 GC,与本项目无关。彻底消掉:`sudo chown -R "$(whoami)" ~/.cargo/registry/src`。

## 测试分层

| 层 | 位置 | 覆盖什么 |
| --- | --- | --- |
| 前端 | `web/src/**/*.test.{ts,tsx}`(vitest,245 项 / 19 个文件,2026-12-30 实测) | diff 的切分与上下文折叠(编辑器里「改了哪几行」全靠它)、新建站点的 YAML 骨架(含静态目录 `root:`、路径前缀的规范化、TLS 监听口的判定)、新建后端的 `upstreams:` 块(带不带权重的两种写法)与它插进文件的位置、段里已有名字的识别、复制站点时那几行的改写(块式与单行流式、跨行写的 `server_names:`、`&anchor` 要摘、从 fragment 抄进入口文件时的缩进平移)、校验错误落到第几行(后端给的 `at line`、`while scanning` 那个数字优先、`location #K` 的序号是兜底、值要成词才命中、认不出来就什么都不指)、主题切换的持久化与跟随系统、`QueryState` 的四种查询状态、样式常量的成对性、日志流的 SSE 帧解析与断线续传、写请求的 `X-Orbweb-Note`(`noteHeader`:没填就整个头不发、中文必须 percent-encode 否则请求根本发不出去、粘进来的换行被编码而不是留在头里) |
| 单元 | 各 `src/*.rs` 的 `mod tests`(384 项,2026-12-30 实测,Linux 上 387) | 纯函数语义:路径解码与包含性、条件请求(含 412 前置条件)与 Range(含多区间)、限速桶、日志行格式、htpasswd 解析、`real_ip_from` 的 `X-Forwarded-For` 链判定、location/Host 匹配、缓存准入判定与存储淘汰、配置解析与校验、`RUST_LOG` 指令解析、Prometheus 文本与直方图累积、日志环形缓冲(溢出留最新、按 id 续传要说清丢了什么、超长行只为流截断);并发下的读-改-写(「这张证是我们签的」名单与两张验证答题表,32 个线程各写一个键,一个都不许丢 —— 去掉锁这三条都会红);备注的清洗(`note_text`:percent-decode 之后中文原样、`%0A` 与 `\r\n` 换成空格、纯空白等于没带、按**字符**截到 200 而不是按字节切坏多字节、日志尾巴 ` note="…"` 的格式与「没备注就没有这一段」) |
| 端到端 | `tmp/m2_check.sh` | 起真进程 + 4 个 echo 后端 + 静态目录 + htpasswd + 自签证书,断言 HTTP 行为与落盘日志 |
| 端到端 | `tmp/cache_check.sh` | 起真进程 + 1 个可计数后端,断言缓存准入、回源校验、键、单对象上限、淘汰与按 URL/前缀/站点清理;另起一个 `server.cache.dir` 的进程,断言 body 落成文件、重启读回(含 gzip 变体)、被读不懂的文件当场丢掉。缓存的语义几乎全在「第几次请求看到什么」,只能这么验 |
| 端到端 | `tmp/watch_check.sh` | 起真进程 + `watch_config: 1s`(31 项,Linux 与 macOS 各 31:断言的是各自平台该发生的事),断言 fragment 改动无信号生效、坏文件被拒一次且不重复刷、修好后继续应用;再起一个 `watch_config: 20s` 的进程量一次编辑多久生效(Linux 断言它等不到周期就被目录事件叫醒,macOS 断言它确实只能等周期,并且日志里不声称自己在盯目录);另有五轮「被 API 拒掉的写入」,断言那笔写入的还原不会被 watcher 当成「没人做的一次改动」再应用一遍(版本与审计都不该为一次空改动花掉) |
| 端到端 | `tmp/m3_check.sh` | 起真进程 + Admin API(另有 `allow: []` 与 `unix:` 两个小实例),断言鉴权、`ETag`/`If-Match`(含「磁盘上有一次没应用的编辑」那道闸)、先验后写、API 与 `SIGHUP` 共用一条应用路径、上一次能用的配置与坏文件回退(`/config/history`、`/config/rollback` 已删,两个路径断言 404)、审计行、状态视图、行级视图与启停(`GET /sites` 的 `live`/`file`、`PUT /sites/{name}/enabled` 的只改一行与 `unchanged`、`POST /check/site` 拼回运行配置校验(含「校验不落盘」:fragment 的字节与 mtime 都不动)、`GET /whoami` 的角色与地址)、条目级写入(只改那一个条目,注释与邻居不动;`DELETE /sites/{name}` 剪掉那一个条目的几行 —— 条目上面的注释与隔壁那条流式写法的站点都留着、定义在 fragment 里的从 fragment 里剪、剪空的分片照样解析、最后一个站点删不掉且文件/版本/运行中的路由都不动;换行写的 flow 序列也认;站点定义在 `tmp/m3-live.d/10-site.yaml` 这个 fragment 里时也走一遍,含被拒编辑的还原、以及 fragment 写入与 `SIGHUP` 并发六轮)、写入穿过符号链接且不洗掉 `0600`、`ui: false` 的实例上页面路由不存在而 API 照答、兜底站点被关掉时 `check` 的 warn;`X-Orbweb-Note` 的落点(中文备注按原样进审计行的 `note` 键、备注里的 `%0A` 变成空格所以一次变更仍只多一行 —— 断言的是审计文件的行数、不带这个头时那一行里没有 `note` 键、250 字截到 200 字、被拒的写带着备注回 `422` 且日志行尾照样有备注但不多审计行,而**原句一个字不许动** —— 已有的 grep 靠它);配置写在 `tmp/m3-live.yaml` 与 `tmp/m3-live.d/`(每次从 `tmp/m3.yaml` 与 `tmp/m3.d/` 复制,API 只改副本) |
| 端到端 | `tmp/fb_check.sh` | 起真进程 + 一个静态站点(19 项),验「上一次能用的配置」这一份缓存:启动后缓存目录里那份与盘上的一致、权限抄入口文件;把入口文件改坏再启动 —— console 两行中文说清为什么起不来、改用了哪份缓存,站点照样命中(缓存里的相对 `root` 仍解析到配置目录,这是走 `Config::load_with` 读取替换而不是去缓存目录里 load 的原因)、`/status` 的 `fallback` 指向缓存目录、`GET /config` 给的是盘上那份坏文件;修好后 `POST /reload` 让 `fallback` 回到 `null` 并把缓存刷成新那份;删掉缓存再改坏 = 照旧启动失败并说明没有可用缓存;`check` 不写缓存 |
| 端到端 | `tmp/ai_check.sh` | 起真进程 + 一个按路径分四种形态的流式上游(正常 / 静默 / 半途中断 / 慢慢流),断言被拒的请求上游零请求、上游收到的是网关的凭据而不是客户端的、路径按 `base_url` 的前缀映射(不写就原样)且 query 不动、SSE 第一个字节不等第二个事件、静默到 `read_timeout` 回 504 且只尝试一次、断流之后客户端只拿到上游真发过的那点(不伪造结尾)、客户端取消后进程与站点都还在、`upstream_attempts_total` 与到达上游的请求数相等(整轮零重试)、日志里 grep 不到两把密钥的值 |
| 端到端 | `tmp/aih2_check.sh` | 客户端 → orbweb(`ai_proxy`)→ 源站 orbweb(TLS)→ 流式上游;两个源站监听口只差 `h2`,断言源站访问日志里分别是 `HTTP/2.0` 与 `HTTP/1.1`、两跳的 SSE 都完整且第一个事件不等第二个(10 项) |
| 端到端 | `tmp/dnsrefresh_check.sh` | 改 `/etc/hosts` 让一个域名后端换到另一个地址,等一拍(60 s)断言池跟着换、`orbweb_dns_address_age_seconds` 归零;再把名字删掉,断言解析失败计进 `orbweb_dns_failures_total` 而旧地址继续在用(9 项,**只在容器里跑**:它改 `/etc/hosts`) |
| 端到端 | `tmp/ws_check.sh` | 起真进程 + 一个自己写的 RFC 6455 echo 后端(`tmp/ws_echo.py`)与裸 socket 客户端(`tmp/ws_client.py`),断言 101 握手与它转发的头、切换之后双向字节(小帧、66000 字节这种一帧装不下的、分片的、ping/pong、close)、`concurrent` 的许可在隧道结束时归还、`access:` 在握手前就拒、`cache:` 的位置不缓存 101、热加载不断已有隧道、`read_timeout` 会掐掉空闲隧道、TLS 上 h1 隧道而 h2 不隧道。帧的编解码自己写,所以「过了代理」是真的过了代理 |
| 端到端 | `tmp/grpc_check.sh`(需要 node) | 真 gRPC 帧穿过代理:后端是 node 的 h2 服务(`allowHTTP1: false`,所以「请求到达了」就等于「这一跳是 h2」),客户端同一套九项分别打「直连后端」与「经 orbweb」,两边结果必须逐格相同 —— unary、服务端流的到达间隔(代理不缓冲)、客户端流、双向流锁步(请求体流式)、`grpc-status`/`grpc-message` 透传、`grpc-timeout` 透传、4 MiB 消息、挂断在后端记成 reset、`retries: 2` 不重放。同一套用例还有一组走**明文 h2c** 后端(`tls: false` + `h2: true`,预置知识,没有 ALPN 可谈),那是这一路唯一的正向证据;另外钉住三条边界:明文 h2c 全绿、`h2: false` 会丢 trailer 而响应照旧 200、明文**监听口**对 h2 前缀回 `HTTP/1.1 400`(下行不开 h2c) |
| 端到端 | `tmp/h2_check.sh` | 起真进程,一个站点当前端、另一个站点当前端用 TLS 回源到自己:前端只听明文,所以后端日志里的 `HTTP/2.0` 只可能来自回源那一跳。断言 `upstreams.*.h2` 真的换了回源协议(TLS 后端:`h2: true` 记 `HTTP/2.0`,`h2: false` 记 `HTTP/1.1`)、**明文后端 + `h2: true` 对上一个只讲 h1 的后端必须失败而不是退回 h1**(同一个地址 `h2: false` 时照常 200,那是控制组)、监听口对要求 h2 的客户端给出 h2、头与 `Host` 与 80 KB 请求体(五个 h2 帧)原样到达、后端的 500 原样回来;明文 h2c 的**正向**证据在 `tmp/grpc_check.sh`(后端拒绝 h1,到达即 h2c) |
| 端到端 | `tmp/metrics_check.sh` | 起真进程 + 可计数后端,断言一次抓取与真实流量自洽(请求计数 = 发出的请求数、直方图 `_count` 同数、缓存命中记成 HIT、限速拒绝记成拒绝、后端全挂时 `/readyz` 下去而 `/healthz` 不动)、`cert_expiry_days`、`PUT /log/level` 之后 debug 行真的出现 |
| 端到端 | `tmp/upgrade_check.sh`(Linux) | 验证 fd 交接期间打流;历史版本曾通过 55 项断言,不代表本次已验证。对端身份那一半改由入库的 `deploy/ci_e2e.py` 覆盖:邻居敲门搅不黄交接,冻住前手之后邻居必须被 `SO_PEERCRED` 拒掉而接收端仍等满预算退非零(靠 `SIGSTOP` 去掉竞争者,否则「谁先被 accept」是竞态,见 WORKLOG 6.101) |
| 端到端(随仓库分发) | `clientsim/harness.sh` | 不规矩客户端的回归:一个 orbweb + 一个可控源站(`clientsim/sim/origin.py`:滴流、不回话、不读请求体、发一半 close、提前 413、报告「几秒察觉对端没了」),客户端是 `clientsim/sim/h1raw.py`(读到一半断、黑洞读端、慢读、慢头部、慢请求体、pipeline、`Expect: 100-continue`、原样发字节)与 `clientsim/sim/h2raw.py`(自己拼 h2 帧:RST、双流撤一条、未知帧类型、非法 HPACK、超长 DATA)。27 个场景断言的是**访问行的状态与 `err=` 的方向**(客户端方向 0 行 ERROR、回源故障必须留 ERROR、静态未命中记 404 而不是 500)、**日志级别**,以及**源站侧的结局** —— 源站的 `gone/done/upgrade` 观察行都带 `target=`,第 22、23 条靠它钉住「客户端撤走时上游这条链路也一起终止」(`/think` 那个端点装成还在算、每 0.2s 探一次对端,量的就是这一件);自签 CA 与夹具域名由 `clientsim/certs.sh`、`clientsim/hosts.txt` 提供,curl 一律 `--resolve`,所以不要求 root。分工见 `clientsim/README.md`(h2spec/h2check/slowhttptest 那类管一致性与压力,这里管本项目语义) |
| 基准 | `tmp/bench_linux.sh`(Linux) | 同一容器比较静态文件、文件缓存、磁盘响应缓存命中、访问日志、内存响应缓存命中和反代六格,分别测新建连接与 keepalive;打流前验证 `/bench.html` 的状态和内容,反代两侧均复用上游连接。报告 RPS、延迟、RSS 与线程数;历史不同路径或复用配置的结果不可直接比较 |
| 分配计数 | `tmp/x_alloc.sh`(Linux) | 把 `Cargo.toml` 里 `mimalloc` 那行临时加上 `features = ["debug"]` 重编,压完基准的静态 keepalive 那一格(200 000 请求,日志关),退出时 `MIMALLOC_SHOW_STATS=1` 打逐 size-class 的分配次数与字节 —— 用来把「少一次分配」这类说法变成两个可比的数,而不是推断。feature 要手动开、量完手动关,常态构建不带它 |
| 每请求成本 | `tmp/x_cost.sh`(Linux) | 基准里静态 keepalive 那一格按**整次请求数**取数(4 × 50 000,`ab -c 50`),报每请求 CPU(进程树里所有线程的 utime+stime 差 ÷ 请求数)、占用核数、上下文切换次数;`STRACE=1` 再附每请求的系统调用表(要挂到每个**已存在**的线程,ptrace 期间的吞吐不算数;seize 需要 `CAP_SYS_PTRACE`,`docker run` 默认不给,挂不上时脚本明说)。`CASE=ret`/`tiny` 用 `return:` 站点(4688 / 3 字节)把固定成本与响应体、文件分开量,`XAA` 塞 20 个请求头就量出每个请求头的价钱。数字进 TODO 6.15;这是持续压的口径,比 `bench_linux.sh` 一段一段压低约 15%,两种口径别对撞 |
| 反代剖析 | `tmp/proxy_profile.sh`(Linux) | 反代专用:同一个后端起 nginx 与 orbweb 两个口,再加第三个 orbweb 口 `proxy_headers: false` 做对照。报三轮中位 RPS(新建连接 / keepalive)、`wrk` 的 P50/P99、`/proc` 的 on-cpu 与 runqueue 毫秒、上下文切换、三个时刻的 RSS(启动、压完、静置 2 秒)、以及两种连接方式下的 syscall 计数。`ORB_THREADS` / `NGINX_WORKERS` 一起改就是扩容测试。它拒绝在容器里还有上一轮残留进程时读数 |
| 端到端 | `tmp/acme_check.sh` | pebble(本地 CA,配成签 120 秒证)+ challtestsrv,断言首次签发**不自动发生**、`POST /certs/issue` 之后 order → HTTP-01 → 安装 → 握手验证通过、续期窗口打开后自动换证、challenge 路径不被站点限速挡住、CA 不可达时从磁盘恢复;证书选择:没有覆盖某名字的证就握手失败、无 SNI 与自有名字拿 `tls.cert`、TLS1.2 在空 acceptor 上也能握手、偏向 RSA 的 `signature_algorithms` 不许把别的站点的证顶上来 |

约定:

- 能在单元层验的语义(状态码选择、解析、边界值)就写单元;需要真 HTTP/真文件权限(000 文件、并发、超时)才进端到端。
- 端到端脚本每次重建 `tmp/web` 文档根、重建日志文件,跑完自清理,可以在干净 clone 上直接跑。加断言就加在这个脚本里,并在 `WORKLOG.md` 的验证记录里同步条数。
- 断言写成 `want "名字" "$(实际)" "期望"` / `has "名字" "$输出" "子串"`,失败会打印实际值;不要用 `set -e` 让脚本静默中断。
- 平台限制:macOS 上 APFS 拒绝非法 UTF-8 文件名(`EILSEQ`),fd 继承只在 Linux 可用 —— 这两类行为只能单元验或标注「仅 Linux 验」。

## 加一个配置字段

按这个顺序改,漏一项就会出现「配置能写但行为不对」:

1. `config.rs`:在对应 struct 加字段,`#[serde(default)]` 结构里给默认值,同步 `Default` 实现。
2. `config.rs::validate` / `validate_features`:能静态判定的错误(取值范围、互斥、路径存在、正则可编译)在这里报错,不要让运行期才发现。文案格式沿用现有的 `{位置}: `字段名` 说明`,`位置`由外层拼好。
3. `router.rs::build_site` / `build_location`:解析成运行期形态(数值、`HeaderName`、`Regex`),放进 `Site`/`Location`;匹配用的形态另走一层 `RouteTree::build`(前缀树 + `exact` 终点 + 带字面量前缀的 regex 候选)。请求路径只读这两个形态,不再解析字符串,也不按 location 条数扫描。
4. `proxy.rs` / `staticfile.rs` / 相应模块:实现行为。
5. `conf/conf.d/example.yaml`:给一个能跑的示例;`docs/03-config-reference.md` 与 `docs/04-features.md` 补字段与语义;`TODO.md` 第 2/3/4/5 节勾掉对应项。
6. 页面要显示或编辑它:`web/src/api/types.ts` 加字段,再到对应页面(`web/src/pages/`)接线。真源是 YAML,所以「不加也不坏」是常态 —— 只有运维真的要在浏览器里改它才值得动前端。
7. 测试:单元一条(边界值)+ 端到端一条(真 HTTP 行为)。
8. `cargo clippy --all-targets -- -D warnings`、`rustfmt --edition 2024 --check src/*.rs`、`cargo test`、`./tmp/m2_check.sh` 全绿再提交;动过 `web/` 就再加 `pnpm lint`、`pnpm test`、`pnpm build`。

## 约定

- **错误信息写给运维看**:说清哪个位置、什么值、为什么不行、怎么改。`check` 一次列出所有错误,不要 fail-fast。
- **不静默丢配置**:值合法但语义会被忽略的组合(如 `retries` 被 `max_retries` 压制、`error_log` 在前景模式无效)必须 `log::warn!`;值不合法就 `check` 报错。
- **nginx 语义优先**:与 nginx 不一致的地方要在文档里写明理由(例如压缩不做、`$uri` 的处理)。
- **注释写「为什么」**:每个非显然的判断旁边注明它防的是什么,评审记录里已经踩过的那些坑(见 `TODO.md` 的修复表)直接写进注释。
- **提交粒度**:一个小任务一个提交,信息用祈使句说清改了什么行为(不是「update」「fix」);一个里程碑完成后做一次 review,评审发现连同复验方式追加到 `TODO.md` 的修复表。

## 评审记录怎么写

`TODO.md` 每个里程碑下有一张「发现 / 修法 / 复验」表。三列都必填:

- 发现:现象 + 触发输入,不写「可能有问题」。
- 修法:改了什么、为什么这样改。
- 复验:哪条测试或哪条命令能证明它现在是对的。没有复验方式的发现不要往表里放。
