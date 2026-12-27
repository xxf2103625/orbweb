# 证书:SNI 选证与 ACME 签发续期

本文范围:同端口多证书的逐连接选证、ACME(RFC 8555)签发与续期、证书热替换。**首次签发由人下单,续期自动** —— 这条策略在「签发与续期的实际行为」一节说明理由。三件事都已落地:选证与仓库在 `src/tls.rs`,签发/续期/challenge 状态在 `src/acme.rs`,CA 回访的接法在 `proxy.rs::request_filter`。目前只做 HTTP-01;TLS-ALPN-01 与 DNS-01 未实现(见下表与文末)。

## 现状

| 能力 | 状态 | 落点 |
| --- | --- | --- |
| SNI 逐连接选证 | 已实现 | `src/tls.rs` 的 `CertStore` + `SniSelector`,`main.rs::tls_listener` |
| ACME 客户端与账户 | 已实现 | `src/acme.rs`:`instant-acme 0.8.6` 只负责协议与 JWS;账户落 `dir/account.json` |
| challenge handler | 已实现 | `proxy.rs::request_filter` 的第一步(先于站点查找),状态在 `acme::Challenges` |
| 首次签发 | 已实现,**手动触发** | `POST /certs/issue {"site":"…"}` → `acme::Acme::issue_now`;续期之前没有任何自动下单 |
| 续期循环与退避 | 已实现 | `acme::AcmeService` 后台服务,60s 一扫,只处理已经签发过的名字 |
| `GET /certs` | 已实现 | `admin.rs::list_certs`:`sni_unmatched`、每张证的 `not_after`/`seconds_left`,开了 auto_tls 再加 `planned`(含 `awaiting_first_order`/`renewing`)/`pending`/`renew_before_secs` |
| 接手已有证书(certbot 签过的、自购的) | 已实现,**两条入口** | 配置:`sites[].tls` 指两个文件,按这个站点的 `server_names` 进仓库,热加载跟着换;磁盘:把 `fullchain.pem`+`privkey.pem` 放进 `dir/certs/<名字>/`,启动时 `restore()` 一样装进仓库并按 SAN 回答 SNI。见下面的「站点自己的证书」与「预置已有证书」 |
| TLS-ALPN-01 | 已实现 | `server.auto_tls.challenge: alpn01`:自签证与 CSR 在 `src/tlsalpn.rs`,握手侧两个回调在 `src/tls.rs`(选证让位给待验证的名字、ALPN 谈 `acme-tls/1`),见「TLS-ALPN-01」 |
| DNS-01 / 通配符 | 已实现 | `server.auto_tls.challenge: dns01` + `dns_command`,见「DNS-01 与通配符」 |
| OCSP stapling | 不做 | LE 的 OCSP 服务 2025-08-06 关停,签出来的证书里连 OCSP URL 都不写了(本机那张的 AIA 只剩 `CA Issuers`),没有可 stapling 的东西,见 TODO.md 的「待决策」 |

## SNI 逐连接选证

pingora 提供 `TlsAccept` trait(`pingora-core/src/listeners/mod.rs`),`certificate_callback(&self, ssl: &mut TlsRef)` 在握手中被调用,实现者用 `SSL_use_certificate` / `SSL_use_private_key` 换证 —— **只有 openssl 与 boringssl 支持**,本项目 TLS 走 openssl,正好可用。

一个坑要先说清:pingora 0.9.1 里 `TlsSettings::intermediate(cert, key)` 把 `callbacks` 置为 `None`,而 `TlsSettings::with_callbacks(cb)` 建出的 acceptor 不带任何证书,两者没有 setter 可以合并。orbweb 走 `with_callbacks` 并且**让 acceptor 一直空着**,由回调负责所有情况:

```text
握手开始
  ├─ ssl.servername(HOST_NAME) 取 SNI,规范化:小写、去尾点(与 SiteTable 的 Host 归一化同一函数)
  ├─ 精确命中仓库 → 装该证书
  ├─ 否则试通配 `*.example.com`(与站点 `server_names` 同一套匹配语义)
  ├─ 都没有 SNI → 装 listener 自己的 `tls.cert/key` 那张(没有名字可匹配,发它不算撒谎)
  ├─ 有 SNI 但仓库里没有覆盖它的证 → 什么都不装:握手失败,`sni_unmatched` +1
  └─ 仓库是 ArcSwap<BTreeMap<String, Arc<CertPair>>>,回调只 load 一次快照,不加锁
```

**acceptor 上不许留任何证书**,这是真的踩过才写下来的:openssl 按密钥类型各存一张证书,握手时按客户端的 `signature_algorithms` 从这些里面挑 —— 于是 acceptor 上那张 RSA 的 `tls.cert` 会和仓库里为这个名字选中的 EC 证书竞争,客户端的排序偏好 RSA 时(浏览器正是)赢的那张是错的。表现是「同一个 URL,`openssl s_client` 拿对证、浏览器拿错证」,而且错的那张永远来自另一个站点,读起来像证书发错了或者被中间人换了。生产上第一次遇到就是这个:`www.backrun.cn` 的浏览器拿到 `CN=www.rust-doc.com`。

**没有匹配的证书就让它失败**,也不发兜底证:客户端会得到一次干净的握手失败(alert 40),而 `GET /certs` 的 `sni_unmatched` 会涨。发别的站点的证只是把失败推迟成一句让人去查错地方的话。没有 SNI 的客户端(IP 直连、老客户端、扫描器)仍然拿 `tls.cert`,那里没有名字可比。启动时每个 TLS listener 会 warn 出「哪些站点名字还没有证书」(`auto_tls` 的名字不 warn,它们在等的就是签发),`check` 与日志先说,别让浏览器第一个发现。

## 热替换

新证书写进 `ArcSwap` 的条目即完成替换:存量连接已经握完手,继续用旧证书直到关闭;新连接自然拿到新的。不重启、不断连,也不需要 `reload` —— 续期改的是仓库里的**内容**,而指纹看的是 `(&l.addr, &l.tls)`,即证书**路径**,写回同一路径不会触发「结构变更」拒绝。这也是把证书仓库做成进程内结构、而不是「改配置让 pingora 重建 acceptor」的原因:后者每次续期都要重建 listener 服务。

磁盘形态:`dir/certs/<primary>/fullchain.pem` + `privkey.pem`,都是 0600,先写 `<name>.pem.tmp` 再 `rename`,所以任何读者(本进程重启、或拿 `certbot` 习惯路径的外部工具)看到的都是完整文件。`fullchain.pem` 是 CA 给的整条链(leaf + 中间证书),不是 leaf 单独一份 —— 只发 leaf 的 HTTPS 站点在多数客户端眼里等于坏站。

`server.auto_tls` 本身在结构指纹里(单独一项,拒绝时点名 `server.auto_tls`):CA、contact、`dir` 是 `acme` 服务建立时读一次的东西,reload 改不动它们,要 `orbweb run --upgrade`。

## 站点自己的证书

`listen[].tls` 是一个地址一份证,所以自购证书、企业内部 CA 的证、或者 certbot 续的那张,以前只能当监听口的默认证书 —— 于是它得替这个地址上**所有**名字应答,而 SNI 的规则是「名字没有自己的证就握手失败」,一张默认证书挡不住第二个域名的握手。`sites[].tls` 让一个站点自己带证:

```yaml
sites:
  - name: mail
    server_names: [mail.example.com]
    listen: [tls]
    tls:
      cert: /etc/orbweb/certs/mail.example.com.fullchain.pem   # 整条链:leaf + 中间证书
      key: /etc/orbweb/certs/mail.example.com.privkey.pem
    locations:
      - path: /
        upstream: mail
```

四件事决定了它的行为:

- **进的是同一个仓库**。握手时 SNI 查的还是那张全进程共用的表(`tls::CertStore`),所以站点自己的证与 ACME 签的证、监听口那份证是同一套优先级:精确名 > 覆盖它的通配符 > 没有就握手失败。
- **它是热加载的**。表是握手随时读的东西,不是烤进 acceptor 的材料,所以换一张证、撤一张证都跟着 `reload` 走 —— 与 `listen[].tls`(结构指纹里,要 `--upgrade`)正相反。撤走的意思是**收回**:站点删掉 `tls:` 或者把名字从 `server_names` 里去掉,那张证就不再应答那个名字,而不是留在仓库里继续顶着。
- **一个名字只能有一个主人**。`tls` 与 `auto_tls` 互斥,写在同一个站点上是 error;这个名字被另一个 `auto_tls: true` 站点认领也是 error,错误里两个站点都点名。不拦住的后果是仓库里同一个键被两边轮流覆盖,而续期扫描会一直替一个你已经改成手工的域名下单。
- **续期不归 orbweb**。文件是别人签的、别人续的,orbweb 只在启动与 reload 时读。到期前自己换文件再 `orbweb reload`(或 `orbweb run --upgrade` 之外的任何 reload 通道);想让它自动续,就把 `tls:` 换成 `auto_tls: true`。

`check` 里能查出来的都在 `check` 里说:文件读不到、key 与证不配对、证已经过期都是 error(与 `listen[].tls` 同一套 `CertPair::from_files`,不会等到启动才炸);站点写了 `server_names` 里某个名字而证上没有,是 warn —— 那个名字会拿到仓库里别的东西,通常是什么都没有。`server.auto_tls` 没配也可以用它,配了也不冲突,只要没有站点同时用两个入口要同一个名字。

## 预置已有证书

上面那条走的是配置,这一条走的是磁盘:`restore()` 只认 `dir/certs/<名字>/` 这个目录形态,不问是谁签的 —— 所以从 nginx/certbot 迁过来时,可以把现成的证**拷进** `dir/certs/<名字>/` 就完成切换,不必等一次签发。与 `sites[].tls` 的分别是续期归谁:这条把证交给了 ACME 那一套(名字算「我们签过的」,到期会替它续),`sites[].tls` 不续:

```text
/var/lib/orbweb/acme/certs/book.example.com/fullchain.pem   # 整条链:leaf + 中间证书
/var/lib/orbweb/acme/certs/book.example.com/privkey.pem     # 0600,服务账号读得到
```

三条要注意的:

- **拷副本,不要软链接到 certbot 的 `live/<域名>/`**。`live/` 下面本来就是一层指向 `archive/` 的软链接,而 orbweb 续期是「写 `<name>.pem.tmp` 再 `rename`」—— 一次续期就会把那层软链接换成普通文件,LE 的 `live/archive` 结构被改掉,`certbot certificates` 从此看不清这个域名的链。
- **`restore()` 只在配了 `server.auto_tls` 时运行**(没有 ACME 服务就没有人装仓库)。所以「只想让 orbweb 按名字发我给的证、续期仍归 certbot」也配 `server.auto_tls`,但**不给任何站点** `auto_tls: true`:仓库照样装满,只是没有站点进续期计划,代价是 `check` 一条 `nothing will be issued` 的 warn。这条路要自己保证磁盘上的文件是新的(certbot 续期之后拷过来并 `orbweb run --upgrade` 或重启,`restore()` 只在启动时读)。
- **目录名只是文件放哪,能服务哪些名字以 SAN 列表为准**;目录名不在 SAN 里会 warn,并且不会替那个名字挡下单。`restore()` 会把恢复回来的名字算作「我们签过的」,所以配了 `auto_tls: true` 的站点从此只续不重签 —— 交接证书等于把续期责任一起接过来,两边都在签就是每周多烧一份 LE 额度。

## 换 CA 与账户

换 CA 不止是改配置:`instant-acme` 用 `dir/account.json` 里存的 `directory` 重建客户端,不看配置里的 `ca`。所以启动时会比对两者,不一致就直接失败并说明怎么办 —— 把 `ca` 指回原来那个,或者挪走 `account.json` 让 orbweb 在新 CA 重新注册。ACME 账户不能在 CA 之间搬,静默地继续用旧 CA、同时在启动日志里打印新 CA,只会让人多查一天。

## challenge 不能被站点规则拦住

`/.well-known/acme-challenge/<token>` 在 `request_filter` 里**先于站点查找**命中内部 handler,因此也先于 `limits`、`basic_auth`、`access:`、`rewrite`、location 匹配。理由与「限速排在认证之前」同源:CA 的探测请求不该被用户配置的 `limits.rate` 打成 429、被 `rewrite` 改走、被整站 `deny` 挡掉,否则签发失败的原因藏在别人的配置里,而 CA 只回一句 `unauthorized`,查起来极慢。

具体语义:

- 答案在 `acme::Challenges`(`ArcSwap<BTreeMap<token, key-auth>`)里,请求路径只做一次前缀剥离 + 查表,不分配、不加锁。
- token 查不到 → orbweb 直接 404,**不落回站点**:让站点自己回答一个 challenge 路径(比如整站 `return 200`)比 404 更难查。
- 前缀后带第二段的(`…/<token>/x`)不算 challenge 请求 —— RFC 8555 在前后缀之间只放一段 —— 原样交回站点,避免我们的路径空间与站点的相撞。
- `server.auto_tls` 没配时这个分支整个不走,`/.well-known/acme-challenge/*` 又属于站点。

HTTP-01 走明文 listener;CA 从公网回来的是 80 端口,所以 `check` 会 warn「验证 listener 在 8080,CA 连的是 80」。TLS-ALPN-01 需要握手期提供一张 `acme-tls/1` 的一次性自签证书,复用的正是上面这套 SNI 回调,见下面「TLS-ALPN-01」。

## 签发与续期的实际行为

- **计划**:`acme::publish_plan(cfg)` 把配置里的 `auto_tls: true` 站点折算成 `Vec<SitePlan>`(站点名 + 排序去重的可签发名)。启动时算一次,每次 reload 应用成功后再算一次,所以给一个站点新加 `auto_tls: true` 是热生效的:下一次扫描就把它列进「等你下单」。
- **首次签发是人的动作**:一个名字还没有我们签发的证书时,扫描只报告不动手 —— `auto_tls: N site(s) have no certificate of their own yet (…)`,集合变了才再打一次。要下单:`POST /certs/issue {"site":"www"}`(见 [07-admin-api.md](07-admin-api.md))。理由很实在:CA 只认已经指到这台机器的名字,而 Let's Encrypt 按周计 order 数,替操作员猜一个「现在应该试」既容易白烧额度,又会在 DNS 还没切过来时留下一串失败。
  - 判据是「**我们**签过没有」(`dir/certs/<primary>/` 在不在),不是「仓库里有没有东西回答这个名字」:listener 自带的 `tls.cert` 也会被装进仓库并回答 SNI,但它不是这个站点的证书,不该因此把站点切到自动续期。
  - `{"force":true}` 立刻再签一张(换密钥、补 SAN);已经覆盖且没到期的站点不带 `force` 下单会得到 409,回答里写明怎么覆盖。同名 order 正在跑时也是 409,不会有两个进程似地下两单。
- **扫描**:`AcmeService` 每 60s 看一遍计划,只处理 `need()` 说是我们的活的站点:窗口内(`seconds_left < renew_before`)→ 续期;证书不再覆盖站点当前的全部 `server_names`(站点加了名字)→ 重签;其余跳过。扫的代价是一次内存查表,所以不需要每站一个定时器。
- **一站一证**:一个 order 里放该站点全部可签发名,拿到的是带多 SAN 的一张证书;仓库里每个名字都指向同一个 `CertPair`。「覆盖了没有」按 SAN 列表判,不按「主名下面有没有东西」—— 后者会让加了 `server_names` 的站点在旧证的剩余寿命里一直把新名字发成证书不匹配。
- **一个名字验证不了,整单作废**:order 是原子的,站点 `server_names` 里任何一个可签发名验证失败(最常见的是那个名字根本没有 A 记录,或者还指着旧机器),CA 就把整张 order 判 `Invalid`,回答 `order never became ready (status Invalid)`,同单里本来能签的名字也一起签不下来。所以 `auto_tls: true` 的站点里不要放「以后可能用」的名字:先只放真能公网验证的那个,剩下的等 DNS 切过来再加(加了会自动重签,见上条)。失败的回答会点名:验证结果写在各自的 authorization 上,orbweb 在 order 判负之后逐个再问一次,把 CA 认为验证不了的那个名字连它给的原因一起带出来(`order never became ready (status Invalid): www.example.com: API error: …`),`POST /certs/issue` 的 502 与 `GET /certs` 的 `pending` 都是这句话。问不到就只报状态,不因为点不到名而丢掉原因。
- **落盘顺序**:先用 PEM 构造 `CertPair`(密钥与链必须成对),再写 `privkey.pem`、后写 `fullchain.pem`。写坏一半或写进去一对不匹配,`restore()` 会拒绝整目录,站点退回 listener 自带证书 —— 所以宁可在落盘前失败。临时名带 pid:`--upgrade` 的新旧进程会重叠几秒,共用临时名可能拼出一对来自不同 order 的文件。
- **短寿命 CA**:如果 CA 签出的证书寿命本来就短于 `renew_before`(pebble、多数私有 CA),签发成功后不会每分钟重下一单:下一次下单排在 `(剩余寿命 - renew_before)`,已经必然在窗口内时排 `renew_before/4`(最少 60s),并 warn 一次说明这个 CA 满足不了那个窗口。
- **账户**:`dir/account.json` 在就先 `from_credentials`,不在就注册一次并**立刻**落盘(LE 按 IP 统计注册数,注册成功却没存下密钥比重试一次贵得多)。`ca_root` 用来信任 pebble 或私有 ACME 的根。账户相关的错误都带上文件名与 CA 地址,否则「删掉 account.json 重来」这条出路没人知道。
- **退避**:按 primary 名 `60s · 2^(n-1)`,封顶 6h;连续第 3 次失败 `log::error!` **一次**,之后同一个原因不再每小时刷屏;成功即清零,但成功也会把该名字排到上面那条时间。`GET /certs` 的 `pending` 给出 `failures` / `error` / `retry_in_secs`(只列真失败的,成功后排定的复查不算)。
- **CA 不回话不等于一直等**:`instant-acme` 自己的 hyper client 既没有连接超时也没有响应超时,所以一次「TCP 连上了,从此不回话」的 CA(DNS 切过去被黑洞的地址、吞掉 socket 的出口代理、被压垮的私有 CA)会把续期任务钉在那一个 `await` 上:没有错误行、没有退避、不会重试,而 `GET /certs` 一直把那张正在过期的证报成有效。所以每一次 CA 请求都在 orbweb 侧套了期限:单发请求 60s,两个轮询调用(`poll_ready` / `poll_certificate`)240s —— 故意大于库自带的 180s,CA 只是验证得慢时该看到的是库那句(它知道是哪张 order、在等什么),这条外线只管库看不见的那种「一次请求彻底不回话」。超时算一次失败,走上面那条退避,消息点名卡在哪一步(`new order for shop.example.com: the CA did not answer within 1m`)。CA 真回了话就一个字不改:包装只加步骤名,problem document 本身才是诊断。
- **兜底**:失败只更新状态,绝不把仓库里的旧证摘掉;新站在拿到第一张证之前,HTTP 侧一直正常,但 **TLS 握手对它失败**(名字还没有覆盖它的证,见「SNI 逐连接选证」),不是悄悄发一张别的站点的证。
- **重启**:`AcmeService::start` 先 `restore()` 扫 `dir/certs/*` 装回仓库,并打一行 `N issued certificate(s) restored from <dir>`;恢复回来的名字算「已签发」,所以重启后只续期、不重复首签。CA 完全不可达时,重启后的进程仍然服务上个月的证书。目录名只决定文件放哪,**能服务哪些名字以 SAN 列表为准**;目录名不在 SAN 里会 warn,并且不会替那个名字挡下单。

## 多个实例共用一个状态目录

`dir` 可以放在两个进程看得见同一个目录的地方 —— 同一台机器上的两个实例、共享文件系统上的一对机器、或者 `--upgrade` 那几十秒里新旧两个进程(同一个目录、同一个账户)。这个形状不需要额外配置,但也不能假装看不见它:

- **`dir/acme.lock`**:下单之前先 `flock(2)` 它 —— 排他、非阻塞轮询,最多等 15 秒。没有这把锁,两个进程会各自注册账户(LE 按 IP 统计注册数)、各自为同一个名字下单(LE 按注册名每周计数)。进程内的 `in_flight` 只知道自己这个进程,管不到这些。
- **锁的持有者就是那个 fd**:`flock` 属于打开文件描述,进程崩了锁就没了,没有陈锁要清。命令行 `flock` 用的是同一把锁,所以运维想手动冻住这个目录,`flock -x /var/lib/orbweb/acme/acme.lock -c '...'` 就够了。
- **等完先看磁盘**:拿到锁之后先读 `dir/certs/<primary>/`,那对文件若已覆盖站点要的全部名字、又不在续期窗口里,就直接装进仓库、返回,不下单。这一步不是锦上添花 —— 证书仓库在每个进程自己内存里,邻居续了期,这边只有磁盘知道,否则每个共用目录的进程都会为同一张证再花一次额度。
- **拿不到锁**:`POST /certs/issue` 回 `409`,消息点名 `acme.lock`;后台续期这一轮跳过,下一轮再来。上限 15 秒是有意的:一个卡死的邻居不该把每轮扫描都拖住。
- 文件系统得答理 advisory lock。`ENOLCK`/`EINVAL` 让启动当场失败并带上路径(NFS 要 `lockd` 在跑)—— 与其两个月后续期时才发现两个进程都在裸奔,不如启动就说。

## 依赖选型

`pingora-acme` 未发布,自己接一个库。库的职责边界已划清并落实:**只负责 ACME 协议(RFC 8555)与 JWS**,challenge 的 HTTP handler、证书仓库、续期节奏、退避与兜底都在 orbweb 侧,换库不动请求路径。

| 候选 | 结论 |
| --- | --- |
| `instant-acme 0.8.6` | **已采用**:纯 Rust、维护活跃、API 面小(`Account` / `NewOrder` / `authorizations()` / `finalize()` / `poll_certificate()`) |
| `acme-lib 0.9.1` | 退路:功能更全但抽象重 |
| `rustls-acme 0.15.4` | 不可用:绑定 rustls,而本项目 TLS 走 openssl(见 TODO.md 待决策) |

多实例共享同一账户需要外部锁,列为后续。

## DNS-01 与通配符

`server.auto_tls.challenge: dns01` 把证明方式从「CA 来连你」换成「你在 DNS 里放一条 TXT」。它买到的东西有两样:`*.example.com` 这种通配证(HTTP-01 永远签不出来,因为 CA 要抓的是一个 URL,而通配不是一个主机),以及一个**不需要被 CA 连上**的部署 —— 站点可以只挂在 443 上,可以在防火墙后面,可以压根还没有 A 记录。

orbweb 不认识任何 DNS provider。它只跑一个程序,契约全在环境变量里:

| 变量 | 内容 |
| --- | --- |
| `ORBWEB_ACME_ACTION` | `present`(下单前放记录)或 `cleanup`(order 结束后撤记录) |
| `ORBWEB_ACME_NAME` | 这个 order 问 CA 要的那个标识符,通配就是 `*.example.com` |
| `ORBWEB_ACME_DOMAIN` | 要写的 TXT 记录名。通配的授权在去掉 `*.` 的名字上,所以记录也是 `_acme-challenge.example.com` —— 一条记录管这一层下所有子域 |
| `ORBWEB_ACME_VALUE` | 记录内容,`base64url(sha256(keyAuthorization))`,instant-acme 算好的 |

退出码非 0 就是失败,order 直接作废,orbweb 把 hook **stderr 的最后一行**写进失败消息与 `GET /certs` 的 `pending.error` —— provider CLI 的真实原因就在最后一行,前面都是进度噪音。没有超时以外的宽容:`present` 卡住 10 分钟(600s)就被杀掉并记一次失败。

三条容易踩的:

- **同一个记录名会有多个值**。一张同时含 `example.com` 与 `*.example.com` 的证有两个 authorization,两个不同的 token,都写 `_acme-challenge.example.com`。DNS 允许一个名字多条 TXT,CA 只看有没有自己要的那条,所以 `present` 必须**追加**而不是覆盖,`cleanup` 只删自己那条值。用「set 记录」语义的 provider 接口(以及 pebble 的 challtestsrv)会覆盖掉前一条,把第一个 authorization 验死。
- **`present` 返回不等于记录可查**。权威服务器通常几秒内就有,CA 的递归解析器未必。`dns_propagate`(默认 30s)是 order 级别的**一次**等待,不是每个名字等一次;如果 hook 自己会轮询到记录生效,就把它设成 `0s`。
- **撤记录要真的撤**。`dns_cleanup` 默认开,失败的 order 也撤(它已经 present 成功的那些)。留在区里的一条 TXT 不会让谁报错,只会让人半年后对着一堆 `_acme-challenge` 猜哪条还有用。

通配证落地之后,SNI 那条规则没有特例:`*.example.com` 是一张普通的证,按 SAN 进仓库(`dir/certs/*.example.com/`,目录名里那个星号在 shell 里要引号),`a.example.com` 命中它,`deep.a.example.com` 不命中(通配只吃一层),于是那个握手失败 —— 与「名字压根没有证」是同一条路径,见「SNI 逐连接选证」。

## TLS-ALPN-01

`server.auto_tls.challenge: alpn01` 让 CA 在 443 的 TLS 握手裡读答案(RFC 8737)。它买到的东西只有一样:站点**不需要明文 listener** —— 80 端口可以给别的程序、被 NAT 挡住、或者压根没开。它换不来的是通配符:握手里的答案是按主机名给的,`*.example.com` 在这里仍然签不出来,那仍是 DNS-01 独占的能力。

一个 order 里发生的事:

1. orbweb 为这个 order 生成一对临时密钥(CSR 用它,握手也用它),把每个标识符的 `keyAuthorization` 摘要挂到一张内存表上(`src/tlsalpn.rs` 的 `Answers`),order 一结束就撤 —— 磁盘上不留东西,它只活几十秒。
2. 摘要写进一张自签证的 `acmeIdentifier` 扩展(OID `1.3.6.1.5.5.7.1.31`,`critical`,值就是那 32 字节 `sha256(keyAuthorization)`),证的主人与使用者都是这个主机名,有效期一天足够。
3. CA 拨 `<名字>:443`,ALPN 里带 `acme-tls/1`;服务端选中它并发出上面那张自签证。CA 自己算一遍摘要,对上了就把证签给你。
4. 签回来的证进 `CertStore`,下一次握手按 SNI 拿到真证,`Answers` 里那条同时撤掉。

握手侧要改两处,都不在 ACME 模块里(`src/tls.rs`):

- **发证**:证书回调先问 `Answers` 有没有这个名的待验证答案,有、且这条握手已经谈定的 ALPN 没有指向别处,才发那张自签证;否则走正常的 SNI 查表。「名字没有证 → 握手失败」那条规则在这里必须让一步:验证进行中的名字此刻确实还没有证,但它必须能握手。为什么多了半个条件:openssl 在 TLS 1.2 及以下是**先**证书回调、**后**谈 ALPN,在 TLS 1.3 恰好相反 —— ClientHello 的扩展一次性处理完就谈定了 ALPN,证书回调在其后(`ssl/statem/statem_srvr.c` 里那句 "In TLSv1.3 we already did this")。所以 TLS 1.3 上回调看得见「已谈成 `h2`/`http/1.1`」= 来的是浏览器不是 CA,发挑战证就是一次证书名不匹配;TLS 1.2 上此刻什么都还没谈,只能先按名字发出去、由下一条的 ALPN 回调换回来。两条回调问的是同一个 `Answers`,不会各说各话。这个先后不是推测:`src/tls.rs` 里有一条握手测试把两个版本里两个回调的顺序钉住了,openssl 改了顺序就得跟着改这里。
- **谈 ALPN**:pingora 的回调只认 `h2`/`http/1.1`,orbweb 整个换掉它(`AlpnPicker`):有待验证答案的名字优先 `acme-tls/1`,否则回到原来的偏好顺序。TLS 1.2 及以下它还负责收尾:上一条按名字发出去的自签挑战证,来者不是 CA 就要换回这个名该有的真证(TLS 1.3 不用,上一条已经判过)。这条路径从此是 orbweb 的代码,所以 `h2`、`http/1.1` 照常协商,以及「order 结束就不再提供 `acme-tls/1`」,在 `tmp/acme_check.sh` 里各有一项断言。

`check` 跟着改:alpn01 的站点要的是 **TLS listener**(CA 拨的是 443),只有明文口 → error;HTTP-01 那条「验证 listener 不在 80」的 warn 在 alpn01 下不再说。

## 验证方式

`tmp/acme_check.sh`(需要 pebble 与 pebble-challtestsrv,脚本头部有取法)。它把 pebble 配成「验证端口 8080、签 120 秒证书」,于是续期窗口在签发后约一分钟打开,续期与热替换在同一次运行里可观测。66 项断言全绿:

- `check` 接受这份 auto_tls 配置,并 warn 验证 listener 不在 80。
- 仓库为空时:`acme.test` 的握手**失败**(没有覆盖这个名字的证),不带 SNI 的握手与 `fallback.test` 的握手都拿到 listener 自带的 `tls.cert`,`-tls1_2` 在空 acceptor 上也能握手(1.2 的密码套件选择比 1.3 更早需要证书),`/certs` 的 `sni_unmatched` 已经 +1。
- 站点起来足够一轮扫描之后:`/certs` 说它 `awaiting_first_order`,日志里有「等你下单」那行,并且**一条 `ordering` 都没有** —— 没有任何自动下单。
- `POST /certs/issue {"site":"nosuch"}` → 404;`{"site":"acme"}` → 200 并回一张证书的 names 与倒计时,日志写明这单是 API 要求的;`awaiting_first_order` 转 false。再下一单不带 force → 409 且回答里给出 force;带 `force:true` → 200 且序列号变化(顺带证明同名 order 的闸门会释放)。
- 几秒内走完 order → HTTP-01(两个名字各一次,由 pebble 的 VA 打到 `[::1]:8080`)→ 安装;`account.json` 落盘;`dir/certs/acme.test/` 两个文件、私钥 0600;一张证书两个 SAN;链是 leaf + intermediate 两段。
- `openssl s_client -CAfile <pebble 签发根证书>` 对 `acme.test` 与 `www.acme.test` 都是 `Verify return code: 0`,TLS 站点返回预期 body。`/certs` 里能看到这张证与倒计时。
- 签发之后,一条**偏向 RSA 的 `signature_algorithms`**(`RSA-PSS+SHA256:…:ECDSA+SHA256:…`)对 `acme.test` 仍然拿到 pebble 那张 SAN 里有 `acme.test` 的证,对 `fallback.test` 仍然拿到自己那张 —— 这条断言就是「acceptor 上不许留证书」的守门人:留了就会在这里红(它当初让浏览器拿到的是 `fallback.test`)。
- 续期在窗口打开后的下一轮扫描落地(约一分钟,日志里那条是 `(inside the renewal window)`),序列号变化,新链同样验证通过 —— 没重启、没断连,也没有人再下单。
- 连打 30 次 challenge 路径全是 404,一次 429/301/200 都没有;而同一个站点的 `limits.rate: 1` 对普通路径确实会 429。这条断言防的就是「用户配置挡住签发」的回归。
- 一个名字验证不了整单作废:清空 challtestsrv 的默认地址、只给 `acme.test` 留记录,`POST /certs/issue {"force":true}` → 502,回答里点得出 `www.acme.test`,`GET /certs` 的 pending 里留着同一句话与 `failures`。pebble 把原因挂在 order 上,`poll_ready` 直接报错,所以这条走的是「CA 已经点名、orbweb 只补没点到的」那一半;LE 那一半(`Ok(Invalid)`,名字要从 authorization 里挖)只能对生产 CA 验,见下面两条。
- 杀掉 pebble 再重启 orbweb:证书从磁盘恢复并继续通过验证,启动日志说明恢复了几张。
- 真实域名(生产 Let's Encrypt、域名在 Cloudflare 后面)签过一张:`POST /certs/issue {"site":…,"force":true}` 之后 8 秒拿到证,`GET /certs` 与 `openssl s_client -servername` 都对得上新证;同一轮里带一个没有 A 记录的名字下单得到 `order never became ready (status Invalid)`,去掉那个名字之后立刻签成 —— 上面那条「整单作废」就是这么数出来的,只是那时候整句话里没有名字。自动续期要等到窗口打开,记录在 WORKLOG.md 的 6.3。
- `tmp/dns01_check.sh`(32 项,同样要 pebble + challtestsrv):`challenge: dns01` 的配置在**没有任何明文 listener** 的情况下被 `check` 接受、也不再 warn 80 端口;缺 `dns_command` / 相对路径 / 没有可执行位各报各的;只有通配名的站点在 http01 下被拒、在 dns01 下进计划;hook 被要求写 `_acme-challenge.dns01.test`,一个 order 只写一条、只等一次传播窗口;签出来的证 SAN 是 `*.dns01.test`,`a.dns01.test` 拿它、`deep.a.dns01.test` 握手失败,精确名的站点拿自己的证而不是通配那张;两个 order 都撤了记录;hook 非 0 退出时 order 带着它最后一行失败,`GET /certs` 的 pending 里留着同一句话。
- `tmp/acme_check.sh` 的最后一段换一份配置重启实例(`challenge: alpn01`、站点只挂 TLS 口):签出来的证对 pebble 根可验、内容从这张证上取走、`h2`/`http/1.1` 照旧协商、order 结束后 `acme-tls/1` 不再被选中;`check` 拒绝没有 TLS listener 的 alpn01 站点,也不再对它说 80 端口。
- 2026-12-25 在部署机上用真 LE 走了一遍 TLS-ALPN-01:`server.auto_tls.challenge: alpn01` + 一个只挂 443 的站点(`alpn-check.backrun.cn`,靠 `*.backrun.cn` 的通配 A 记录指过来),`POST /certs/issue` 12.9 秒拿到证 —— 颁发者 `Let's Encrypt YE1`、SAN 只有那一个名字、对系统根 `Verify return code: 0`,内容从这张证上取走;同一个监听口上 `h2` 照旧协商,order 结束之后同一个名字再问 `acme-tls/1` 得到 `No ALPN negotiated`。两处坑:①`challenge` 是启动时读的,改它要重启而不是 reload;②切到 alpn01 之后,那两个只为领证存在的明文跳转站点(`backrun-http`、`rust-doc-http`)会被 `check` 判 error —— 它们没有 TLS listener,这正是该有的行为,但切换当天得先把它们的 `auto_tls: true` 摘掉,测完还原。测完撤掉临时站点与它落盘的证(LE 那张证没撤销,90 天自己过期)。
- 2026-12-25 在部署机上用 `backrun.cn` 复验点名(生产 LE):把 NXDOMAIN 的 `orbweb-check-7q9k.com` 临时加进 `server_names`,`POST /certs/issue` → 502 `order never became ready (status Invalid): orbweb-check-7q9k.com: API error: DNS problem: NXDOMAIN looking up A … (urn:ietf:params:acme:error:dns)`,`GET /certs` 的 pending 里留着同一句话。摘掉它重签,15 秒拿到 `backrun.cn`+`www.backrun.cn`(notAfter 2027-03-24)。两个坑:`.invalid` 结尾的名字 LE 在下单时就拒(`rejectedIdentifier`),走不到「验证后判 Invalid」;通配 A 记录会把随便编的子域都指到本机,演不出「没有 A 记录」。

真实域名的签发 + 自动续期是 M4 的退出标准(见 [11-roadmap.md](11-roadmap.md)),pebble 只证明协议与热替换正确,不证明速率限制处理正确。
