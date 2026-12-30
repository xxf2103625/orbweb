# clientsim —— 本地 HTTP 请求模拟器

> **这个目录不入库、不推 GitHub**(和 `tmp/` 同一口径,`.gitignore` 里 `/clientsim/*`):整套夹具、
> 裸客户端、用例与它们生成的证书与日志都只留在本机。换机器要拷走它,`docs/06` 里那行只写怎么跑。

一个**故意不规矩**的客户端集合,用来在本地把反向代理逼到那些正常客户端逼不到的地方:读到一半走掉、
只连不读、慢头部、慢请求体、h2 上撤一条流、发畸形帧、假 SNI、自签证书 + 域名。判定不看客户端自己怎么说,
看**访问日志里的状态与 `err=`**、以及**系统日志的级别**(该留 ERROR 的真故障必须留,客户端方向的噪音必须沉到
debug)。

跑法:

```sh
cargo build --offline --locked --bin orbweb     # 默认用 target/debug/orbweb
clientsim/harness.sh                            # 全套用例
clientsim/harness.sh 04 15                      # 只跑编号里含这些片段的
KEEP=1 clientsim/harness.sh 01                  # 跑完不清理,日志留在 clientsim/.state/run/
clientsim/harness.sh --shell                    # 起好夹具给个 shell,手搓
```

## 为什么自己写

现成工具都在**协议一致性**或**滥用压力**这两头,没有覆盖本项目真正要回归的那件事:一次客户端/回源的
失败,在**访问日志与日志级别**上长什么样。分工是这样切的:

| 项目 | 语言 | 它管什么 | 为什么替不掉 clientsim |
|---|---|---|---|
| [h2spec](https://github.com/summerwind/h2spec) | Go | RFC 9113/7541 逐条一致性,~146 用例 | 判的是「符不符合 RFC」,不看访问日志、不看回源方向、不看自签证书与域名 |
| [h2-client-test-harness](https://github.com/nomadlabsinc/h2-client-test-harness) | Go | 把 h2spec 反过来测**客户端** | 目标是客户端实现,不是代理语义 |
| [http2fuzz](https://github.com/c0nrad/http2fuzz) | Go | 随机变异 h2 帧 | 结果不确定,不落到本项目关心的字段 |
| [h2check](https://github.com/fitzee/h2check) | Modula-2 | 22 条**确定性的**畸形帧场景(帧层/流状态/HPACK 错误) | 明文 only(不实现 TLS)、单连接、不测回源;它的场景清单已被吸收进 `sim/h2raw.py` |
| [slowhttptest](https://github.com/shekyan/slowhttptest) | C++ | Slowloris / slow POST / slow read 低带宽滥用 | 只打压力、只报吞吐,不断言一条访问行 |
| [slowloris-rs](https://github.com/janhohenheim/slowloris-rs) / [lor-axe](https://github.com/ajmwagar/lor-axe) | Rust | 慢连接滥用 | 同上,是攻击工具不是回归夹具 |
| [h2 的 fuzz 目标](https://github.com/hyperium/h2/blob/master/fuzz/fuzz_targets/fuzz_client.rs)(hyperium/h2、[rama](https://github.com/plabayo/rama)) | Rust | 解析器随机鲁棒性 | 崩溃导向,不覆盖时序类(撤流、半途断、超时归属) |
| [smuggler](https://github.com/defparam/smuggler) | Python | 请求走私 / 分帧不一致 | 值得单独接,见下面「待接」 |
| [go-httpbin](https://github.com/mccutchen/go-httpbin) | Go | 回显型测试后端 | 不会滴流、不会半途 close、不会「察觉对端没了并报告时刻」——`sim/origin.py` 就是为这些写的 |
| [mkcert](https://github.com/filosottile/mkcert) | Go | 本地可信 CA 与证书 | 装了就能用;`certs.sh` 用 openssl 走同一条路,免得多一个依赖 |

所以:`h2spec`/`h2check` 那类**可以外挂**做一致性巡检(见 README 末尾),`clientsim/` 管的是「本项目语义 +
访问日志 + 日志级别 + 链路取消」的回归。

## 目录

```
clientsim/
  harness.sh        起夹具(一个 orbweb + 一个可控源站)→ 跑 cases/*.sh → 按访问日志与级别判定
  lib.sh            用例助手:访问行取字段、ERROR/WARN 计数、curl/h1raw/h2raw 包装
  certs.sh          自签 CA + 一张覆盖全部夹具域名的叶子证书(剩余有效期 > 1 天就复用)
  hosts.txt         域名 → 127.0.0.1 的映射块
  hosts_install.sh  把那块装进 /etc/hosts / 摘下来(要 sudo;不装也能跑,见下)
  sim/
    origin.py       可控源站:滴流、不回话、不读请求、半途 close、提前 413、报告「几秒察觉对端没了」
    h1raw.py        裸 HTTP/1.x 客户端:读到一半断、黑洞、慢读、原样发字节、pipeline、慢体、上传半途断
    h2raw.py        裸 HTTP/2 客户端:自拼帧,RST、黑洞、双流撤一条、未知帧、超长 DATA、非法 HPACK……
  cases/            一个文件一个场景,编号即执行顺序
  .state/           跑时生成(证书、访问日志、进程日志、生成的 yaml),不入库
```

## 端口与域名

| 口 | 用途 | 站点名 |
|---|---|---|
| 18801 | 明文 h1(也收 h2c prior-knowledge) | `demo.local`、`h1.demo.local`、`www.demo.local` |
| 18802 | TLS,ALPN 给 `h2` + `http/1.1` | `h2.demo.local` |
| 18803 | 明文 h2c prior-knowledge | `h2c.demo.local` |
| 18811 | 可控源站(`sim/origin.py`) | — |

超时都调小,让时序类用例几秒内出结果:`downstream_header_timeout: 3s`、`downstream_body_timeout: 3s`、
`downstream_write_timeout: 2s`,回源 `read_timeout: 3s` / `write_timeout: 2s`。

**域名两条路,都不要求 root:**

1. 装进 hosts(浏览器、以及任何自己解析域名的程序需要):
   ```sh
   clientsim/hosts_install.sh install     # 追加一个带标记的块
   clientsim/hosts_install.sh status
   clientsim/hosts_install.sh remove
   ```
2. 不装 hosts(默认跑法):curl 一律带 `--resolve <名字>:<端口>:127.0.0.1`,裸客户端直接连
   `127.0.0.1:端口` 并用 `--host` / `--sni` 给出名字。TLS 校验走生成的 CA:
   `curl --cacert clientsim/.state/run/certs/ca.crt https://h2.demo.local:18802/echo`。

## 用例清单

| # | 场景 | 断言(访问日志 / 日志级别) |
|---|---|---|
| 01 | h1 读到一半断 | 状态 200(不是 500),`err=^Downstream …`,ERROR 0 |
| 02 | 只连不读的黑洞 | 状态 200,`err=^Downstream WriteTimedout`,`rt≈2.00`(= write_timeout),ERROR 0 |
| 03 | 慢读者(每 2.4s 读 8 KB) | 完整跑完、无 `err` —— 写超时是「闲」不是「总时长」 |
| 04 | h2 收到响应头后 RST | `err=^Downstream …`,ERROR 0 |
| 05 | h2 打不存在的静态文件 | 客户端 `404 2`、访问行 404、ERROR 0(部署机上那 7 条的形状) |
| 06 | 上传到一半断 | 状态 0(什么都没发出去),源站报告收到过半截字节 |
| 07 | 源站收下但不回话 | 504,`err=^Upstream ReadTimedout`,**必须留 ERROR** |
| 08 | 源站发一半 close | `err=^Upstream …`,**必须留 ERROR** |
| 09 | 源站一个字节请求体都不读 | 504,`err=^Upstream WriteTimedout`;级别实测是 **WARN**(`proxy_h1` 的 send error 那一路就返回了,不再走 `fail_to_proxy` 的 ERROR) |
| 10 | 超大请求头 | 9 KB 正常回;300 KB 原样转发给源站、被源站拒 -> 客户端 502(不是 500)。边缘没有请求头上限,见 TODO |
| 11 | 慢头部(Slowloris 一滴) | 拖到 ≈3s 由代理收口,ERROR 0 |
| 12 | 慢请求体(RUDY 一滴) | 拖到 ≈3s 由代理收口,ERROR 0 |
| 13 | h1 pipeline ×3 | 只回第一条,后续流水线字节不服务、连接被关;不许乱序、不许合并,ERROR 0 |
| 14 | `Expect: 100-continue` + 源站提前 413 | 客户端拿到 413 且没把 4 MiB 体发完,源站 `got_body=0` |
| 15 | h2 未知帧类型 | 要么被忽略(RFC §4.2 要求)请求照常回完,要么被收口;ERROR ≤ 1 |
| 16 | h2 双流撤一条 | 另一条 `sibling_done=yes`,ERROR 0 |
| 17 | 明文口收到 h2 预置(h2c 未开) | 干净的 `HTTP/1.1 400`,ERROR ≤ 1(docs/04 原先写「明文收 h2c」是错的) |
| 18 | 假 SNI(证书没覆盖的名字) | ERROR 0,WARN 按窗口放行 |
| 19 | 静态命中基线 | 200、`upstream=-`、ERROR 0 |
| 20 | `Upgrade` 隧道(后端回 101) | 升级到 101、升级后的字节原样回显、访问行 101、ERROR 0 |
| 21 | TLS 上 ALPN 与报文不一致 | 谈成 h2 却发 h1 -> 被收口不当 h1 服务;不给 ALPN -> 按 h1 回 200;ERROR 0 |
| 22 | 黑洞读端 + 慢源站(响应塞得进发送缓冲) | 写超时永不触发的现状(两平台各自实测):期限只剩「客户端自己的耐心」,用例只钉共同形状 |
| 23 | 源站还在算,客户端先撤 | 上游链路一起终止(源站侧的探测是直接证据),ERROR 0 |
| 24 | `min_send_rate` + 黑洞读端(响应大到塞不进缓冲) | 按 `max(本次字节,速率)/速率` 收口;与 nginx `limit_rate` 的口径差写在用例头 |
| 25 | 请求头**字段个数**上限(夹具设 100) | 正好 100 放行、101 回 431 且 `upstream=-`、`host=` 记着送来的名字;165 个字段越过解析器护栏 → 解析器自己 400 且**没有访问行**;h2 走同一条 |
| 26 | 兜底只由 host 产生 | 已配置的名字回 404 / 回 500 都不改归属;明文口没兜底 → `site=-`;TLS 口名字连证书都不覆盖 → 死在握手、日志零条;`host=` 记的是客户端送的串(超长截到 253、空格写成 `\x20`、都只占一个物理行) |
| 27 | `server.unknown_host_action` 三档 | 进程按 `UNKNOWN_HOST_ACTION` 起:`default_site` 由本口兜底接走 / `reject` 边缘 404 + 正文 `no site serves host=…` / `redirect_https` 只在 TLS 口被认领的名字 → 301(Host 带端口与大写也跳归一化后的名字)。共用:边缘自己作答的响应带 `X-Orbweb-Request-Id`,值 == 访问行的 `rid=`;透传的上游响应不带 |

## 加一个用例

在 `clientsim/cases/` 放一个 `NN-名字.sh`,它被 `source`(不是子进程),所以:

- 不要 `exit`;判定用 `ok "…"` / `bad "…"`(计数在 harness 里)。
- `CASE_URL=<path 片段>` 让失败时能自动打出对应的访问行。
- 现成的:`access` / `afield <path> <status|bytes|rt|ut|err|listener|site|upstream|backend>`、
  `wait_access <path> [秒]`、`errors_since` / `warns_since` / `poll_until <秒> <函数>` /
  `err_class_seen <状态码>`、`curl_h1` / `curl_h2` / `curl_h2c`、`h1raw` / `h2raw` / `raw_field`。
- 断言**钉实测值**:先跑一遍看真实形状,再把期望写死,别留宽松区间。
- 两条会咬人的口径,取值前先想清楚:
  1. **访问行是会话结束才写的** —— 客户端先走的那一类要等下一次写失败才结束会话,`curl` 返回了
     不等于行已经落盘,先 `wait_access` 再 `afield`。
  2. **ERROR 按「状态码 + 窗口」合并**(`vendor/pingora-proxy/src/lib.rs` 的 `log_window`,
     `proxy-final:<status>` 一个窗口一行,计数搭在下一行)—— 同一场里第二条同类故障只有 debug,
     所以「这一发有没有 ERROR」不是好断言,要问 `err_class_seen <状态码>`:这一类整场上没上过 ERROR。

## 已知限制

- `sim/h2raw.py` 的 HPACK 只做**尽力而为**的 `:status` 解析(不实现 Huffman 与动态表),所以 h2 用例的
  判定一律落在访问日志上,`status=` 那一格可能报 `unknown` —— 这是有意的:访问行才是本项目的事实来源。
- 夹具是单实例单进程;多实例(fd 交接、`reload`)不在这里测,走 `tmp/` 那套端到端脚本。
- 端口写死 188xx/18811,同时只能跑一份;`KEEP=1` 时记得先收掉上一份。`harness.sh` 起手会预检这四个
  端口,有人占着就直接退出 —— 占着的进程会让整套「全绿」,其实每一发都打在它身上、日志在别的文件里。
- 同一份夹具在两边的形状可以不一样,已知的一个:用例 09(源站不读请求体)macOS 撞的是 2s 写超时
  (`err="Upstream WriteTimedout"`,级别 WARN),Linux 的 socket 缓冲装得下那 1.5 MB,撞的是 3s 读响应头
  超时(`err="Upstream ReadTimedout"`,级别 ERROR)。用例只钉共同点(504 + 回源方向 + 有日志)。
  两边都跑过:macOS `147 passed / 0 failed`,Linux 容器 release 二进制 `147 passed / 0 failed`。
  第 27 条另按档各跑一遍:`UNKNOWN_HOST_ACTION=reject` 12 条、`=redirect_https` 12 条、缺省 `default_site` 11 条。

## 待接(明确没做)

- 请求走私 / 分帧不一致(CL.TE、TE.CL、h2→h1 转换差异):形状是「前后端对边界的理解不一致」,
  需要一个会故意按另一种规则分帧的后端;可外挂 [smuggler](https://github.com/defparam/smuggler)。
- h2spec / h2check 外挂巡检:它们是外部二进制,装了就顺手跑,不进用例计数(结论随版本变)。
- 并发滥用规模(slowhttptest 那种几十条连接同时滴):这里刻意只测单连接的语义,不打规模。
