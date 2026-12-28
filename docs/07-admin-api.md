# Admin API(M3,已实现)

本文覆盖:已实现的接口与语义、配置字段、与热加载代码的接合点、审计与「上一次能用的配置」的实际形态,以及仍停在设计部分的证书视图。[TODO.md](../TODO.md) 第 3 节记录进度。

## 目标

- 不重启、不 `reload` 就能改站点并生效;存量连接不受影响。
- 文件仍是唯一真源:API 写的是入口文件,不是「只改内存」。这样 `orbweb check -c` 与进程内状态永远一致,`--upgrade` 之后不会退回旧配置。
- 每次应用留下版本、时间、操作者;入口文件旁边只留**一份**上一次能正常启动的配置,入口文件坏到来不及启动时,进程拿它顶着继续服务,而不是躺着不动。
- 两个人同时改配置时,后写的人不能静默覆盖先写的人。

## 开关与鉴权

`server.admin` 不存在就没有这个端口 —— 它能改配置、能写文件,默认不开:

```yaml
server:
  admin:
    listen: 0.0.0.0:18080         # 数字 IP:port(与 listen.addr 同形),默认就是它;或 unix:/var/run/orbweb-admin.sock
    account: orbweb               # 账号名,不写就是 orbweb;它是标签不是凭据,登录只输密码
    # password 省略 = 启动时随机生成一个 24 位密码,打到 console,只活到这个进程重启:orbweb 不写任何
    # 凭据文件,下次启动就是另一个。但 listen 不是回环地址时省略它是 error:公网口不能拿一个没人写过的
    # 密码去挡。
    password: "s3cret-enough"
    allow: ["10.0.0.0/8"]         # 来源白名单;省略 = 任何来源(与默认的公网绑定是一对)。注意加引号:裸 `::1/128` 在 YAML 里是隐式键
    audit_log: /var/log/orbweb/audit.jsonl   # 省略则不记审计
```

只有一个账号,名字来自 `server.admin.account`(不写就是 **`orbweb`**),只有一样东西要记:它的密码。没有角色、没有第二把能读的 key —— 鉴权两道,顺序固定:**来源地址 → 密码**。

- **地址**:TCP 上每个连接先看来源在不在 `allow` 里(写法与 `access:` 同源:IP、CIDR 或 `all`)。不在就是 `403`,回答里点名那个地址。这一步排在比对密码之前,所以一台没被列出的机器既问不出这里有没有 API,也试不出密码。`/healthz` 不吃这道闸,监控不必被列进来。`allow: []` 就是「端口开着,但只有健康检查回答」。
- **密码**:除 `/healthz` 外每个请求都要 `Authorization: Bearer <密码>`;比对不做提前退出,错的密码只泄露长度;没带或不对 → `401`。浏览器带不动这个头(它要的是「输一次口令,之后自动带上」),所以它先 `POST /login` 换一对 cookie,见下面「会话与 CSRF」。两种凭据同时在场时 header 说话:把密码粘进页面的人要的就是那个密码,它错了就该报错,不该悄悄退回一个还能用的 cookie。

密码与账号名都只来自配置,盘上没有第二份:

| 情形 | 密码 | console 里那一行(逐字) |
| --- | --- | --- |
| 配置里写了 `password` | 就是它 | `orbweb: 管理员账号 <account>,密码来自配置 server.admin.password` |
| 没写 | 新生成的 24 位(32 字母表,不含 `0`/`o`/`1`/`l`/`i`,120 bit),**只活到这个进程重启**:不写文件,下次启动是另一个,浏览器的会话也随之作废 | `orbweb: 管理员账号 <account>,密码 <密码>(随机的 24 位,只活到这个进程重启;要固定就写 server.admin.password)` |
| 没写,而系统随机数不可用 | 没有密码,每个请求都拒(不裸奔) | `orbweb: 管理员账号 <account> 起不出来:系统随机数不可用,这个进程的管理接口没有密码可用;写 server.admin.password 就能用`,启动行那半句是 `account <account> has no password, every request is refused` |

账号名进四个地方:启动行、`/whoami` 的 `name`、`POST /login` 的 `name`(登录本身不输账号名)、以及登录日志与审计行 —— `account: deploy-bot` 时它们分别长成 `管理员账号 deploy-bot,…`、`account deploy-bot, bearer password required, …`、`admin: \`deploy-bot\` logged in from <地址> (session for <N>s)`。

`orbweb check` 不生成密码,也不在盘上留东西。启动行里凭据那半句会说是哪来的:`admin api on http://127.0.0.1:18080 (account orbweb, bearer password required, password from server.admin.password; sources: …; page at /ui/)`,生成的那种是 `password generated for this process, not written down`。

`server.admin` 是结构性键(见 [03-config-reference.md](03-config-reference.md)),所以**换密码与改账号名都是改那两行再重启**(`--upgrade` 交接也算重启)。没有改名的接口:从前那个 `PUT /account` 与它写的 `admin-account.txt` 一起删了 —— 名字与密码同为配置,不留「运行时改了、重启又回去」的第三种状态。

`listen` 与某个 `listen.addr` 撞口、`allow` 里一项不像地址、`account` 不像账号(`server.admin: \`account\` \`two words\` is not an account name; use 1-64 characters of \`A-Za-z0-9._+-@\`, no spaces`,空串同样)、`password` 写成空串(`server.admin: \`password\` is empty; drop the key to have a random one generated at start-up`),都在 `check` 阶段拒绝;`password` 短于 12 字符只警告(`server.admin: \`password\` is only 8 characters; a generated one is 24`)。监听失败只记 `error`,不把代理带下水。

`unix:/path` 没有端口也没有来源地址:`allow` 用不上(`check` 会警告),访问控制是 socket 文件自己的权限 —— orbweb 建完就 `chmod 0600`。启动时如果那个名字上还有人在听,新进程**不抢**,记一行 error 走开:抢过来会让旧进程在一个已被 `unlink` 的 inode 上继续服务,而路径上换成了新进程,两台机器一台 API。文件在、没人应答(崩溃留下的)就删掉重建,下次启动不必有人登录来 `rm`。**但这条规则在零停机升级时会咬人**:旧进程要排空到 `grace_period + 5s` 才松手,而且退出时不 `unlink`,所以新进程启动时那个名字上必然有人在听 —— 它让开一次就再也不回来,新进程整个进程寿命没有管理 API。TCP 监听有 `admin::bind_waiting` 兜着(等 `grace_period + 5s`),`unix:` 没有。现网因此用 TCP;修法见 [WORKLOG.md](../WORKLOG.md) 6.59。

操作者身份来自可选的 `X-Orbweb-Actor: alice` 头,只进审计,不参与鉴权(写请求另有一个可选的 `X-Orbweb-Note` 头带「为什么」,见「审计」一节);没带这个头时,审计记的是配置里那个账号名(`server.admin.account`,默认 `orbweb`)—— 一个 CI 舰队共用这一个密码时,想分清「哪次是谁」就得带这个头,这是唯一的办法。`SIGHUP` 记 `actor: "sighup"`,审计因此能区分「人从 API 改的」和「磁盘上冒出来的」。cookie 登录的审计记的也是 `orbweb`,不是「某个浏览器」—— session 只是密码的另一种携带方式,审计里不该出现两种身份。

## 会话与 CSRF

`Authorization` 是脚本之间的凭据。页面里存长期密码只有两个去处:`localStorage`(关掉标签还在,这台机器上任何人都能读走)或 `sessionStorage`(关标签就得重填),而且它永不过期 —— 泄露了就是能改配置的那把钥匙本身。所以浏览器走另一条:拿密码换一次会话,之后带上的是这个进程发的、会过期的 cookie。页面因此**不存任何密码**,也只有这一条路。

`POST /login`(body `{"password":"…"}`)成功发两个 cookie:

- `orbweb_session` —— 凭据本身:`Path=/; HttpOnly; SameSite=Lax; Max-Age=86400`。`HttpOnly` 让页面脚本读不到它,XSS 于是拿不走凭据;值是 32 字节系统随机数的 hex。
- `orbweb_csrf` —— 少了 `HttpOnly`,因为页面要把它读出来放回 `X-CSRF-Token` 头。它不是秘密,作用是「必须同时出现在 cookie 和头里」:跨站的页面能让浏览器带上 cookie(那是 `SameSite=Lax` 已经挡住的 GET 之外的情况),却造不出一个匹配的头。

两条都可能在末尾多一个 `Secure`:请求是从 `server.admin.real_ip_from` 里的对端转来、且那个对端在 `X-Forwarded-Proto` 的**最后一位**写了 `https` 时才加(admin 口自己不发 TLS,唯一可能的 TLS 就是前面那个站点,而 orbweb 自己的站点会写这个头)。不在 `real_ip_from` 里的对端写了也不算——明文口上客户端想写什么就写什么,而一个 `Secure` cookie 浏览器在 http 上既不收也不回送,白得一个「登录不上」的谜。`/logout` 清 cookie 时带同样的属性。

判定与有效期:

- 空闲 8 小时过期(每个用上它的请求都往后推,所以开着页面用不会把自己用超时),但无论多活跃,24 小时一到就作废 —— 滑动使用不该造出一把永生的 cookie。`Max-Age` 只写绝对那一条,空闲窗口是服务端记的。
- 带着 cookie 的写请求(`GET`/`HEAD` 之外)必须有 `X-CSRF-Token`,值等于 `orbweb_csrf`;缺了或不对 → `403`,回答点名那个头。带 `Authorization` 的请求不吃这条:头不会被跨站请求自动带上,这道闸本来就不适用。
- cookie 不认识或已过期 → 与「没带密码」同一个 `401`,页面那一套反应(清掉本地状态、只留登录屏)覆盖两种情况。
- 会话表上限 1024 条(大约一个开着的标签一条),超了先请最早到期的那条让位,所以一个脚本登录一万次也撑不爆它。
- 会话只活在这个进程里:重启(包括 `--upgrade` 的 exec)之后所有 cookie 失效,页面会重新要一次密码。这是不做落盘的代价,也是不用回答「那把签名密钥存在哪、谁有权读、怎么轮换」的代价 —— 密码要么就是配置里那一行,要么是本次进程随机生成的,会话两样都不沾。

`/login` 自己两件事先于比对:

- 它在来源地址闸后面(`allow` 不含你 → `403`),所以一个锁住的 API 不能被拿来试密码。
- 后面紧跟一层按来源地址的失败计数:一分钟内失败满 10 次,之后的**任何**登录先吃 `429`(带 `Retry-After` 头与 `retry_after` 字段),连对的密码也一样 —— 限速要省的是比对这件事本身,而一次成功清零,所以早上输对一次的人永远不会被要求等。unix socket 没有来源地址,那里所有登录共用一个计数器(socket 自己的权限才是闸)。
- 这个计数按**哪个地址**记,由 `server.admin.real_ip_from` 决定。页面挂在自己的站点后面(见 [09-web-ui.md](09-web-ui.md))时,每个浏览器对 API 来说长得都一样 —— 都是那个站点;不把站点地址写进 `real_ip_from`,十次输错就是所有人一起等一分钟。写了之后按 `X-Forwarded-For` 从右往左取第一个不属于本表的地址,`/whoami` 的 `address` 与登录日志都跟着它走,这两个字段就是拿来确认这个设置配对了的。`allow` 不看它:来源闸永远只对端地址,那是客户端唯一伪造不了的东西。
- 这个进程手上没有密码可对时答 `503`(`this process has no admin password to check against: it could not generate one and \`server.admin.password\` is not set`):只有「系统随机数取不到」能走到这里,那时候端口答的是 `401` 而不是谁都放进来。

## 接口

| 方法 | 路径 | 请求 | 响应 |
| --- | --- | --- | --- |
| GET | `/healthz` | — | `200 ok`,不鉴权 |
| GET | `/status` | — | `200` 版本、pid、uptime、配置路径、`fallback`(正常是 `null`;非 `null` 时是那个缓存目录的路径,意思是**盘上那份入口文件起不来,现在跑的是上一次能正常启动的那份**)、`sites`(**去重后**的站点数)、`listeners`(每个 listener 的 `listen`、`addr`、站点数与 `tls` —— `addr` 是**这个进程正握着的那个 socket**,不是盘上写的那个:监听口是结构性项,改了地址之后文件与 socket 会一段时间不一致,监听口页靠这对差值说「等 `orbweb run --upgrade`」;`tls` 是这个口是不是 TLS 口,页面上的「同时挂 HTTPS」靠它,不靠监听口的名字猜;`h2` 是这个口在 ALPN 里给不给 `h2`(来自 `listen[].tls.h2`),**明文口固定 `false`** —— 明文口没有 ALPN 可谈,h1 与 h2c 两种客户端都收且不可配,页面从 `tls:false` 把它显示成「h1 + h2c」而不是「只有 h1」;`threads` 是这个口的 runtime **实际**有几个 worker 线程(`Config::worker_shares()` 给这一口的答案:写了 `listen[].threads` 就是那个数,否则是从 `server.threads` 摊出来的一份)—— 报的是在跑的那个数而不是文件里写的数,所以改了 `listen[].threads` 还没 `--upgrade` 的那段时间里,页面能拿它与文件对出「写了没生效」,与 `addr` 同一套口径;站点数是一个站点点在两个口上就算两次,别拿来当站点总数)、每个 upstream 的 `tls`/`h2`(与后端讲不讲 TLS、允不允许对后端讲 h2;`tls:false` 时 `h2` 不改行为,后端页据此标黄)与后端列表、`marked_down`、`cache`(存储的条目数与字节占用;没开缓存时 `null`)、`handover`(**只有靠 `--upgrade` 接棒的进程才有**,冷启动是 `null`):`from_pid` 是从哪个 pid 手里接的,`phases` 按顺序排,每项是阶段名与**距「决定接棒」那一刻的毫秒数** —— `Bootstrap`(开始接收 fd)、`BootstrapComplete`(fd 到手)、`admin_api`(管理口绑上,`unix:` 与 TCP 都算)、`Running`(开始服务)。一次部署完 curl 一次就有数,不用去 journald 里抄时间戳 |
| GET | `/config` | — | `200` 入口文件原文,`ETag: "<version>"` |
| GET | `/sites/{name}` | — | `200` 那一个站点的 YAML(文件里的那几行),`ETag`、`X-Orbweb-File: <文件>` |
| DELETE | `/sites/{name}` | `If-Match` 必填 | `200 {"ok":true,"version":N,"site":…,"file":…}`;把定义它的那个文件里那一个条目的几行剪掉,别的一个字不动。`422` 见下面「删掉一个条目」 |
| PUT | `/sites/{name}` | 一个站点的 YAML,`If-Match` 必填 | `200 {"ok":true,"version":N,"site":…,"file":…}`;文件本来就是这段文字(不管条目定义在入口文件还是 fragment 里)→ 同一个 `200` 但 `"unchanged":true`、多带 `"note"`,版本不动、不写文件、不重应用 |
| PUT | `/upstreams/{name}/servers` | `{"servers":["127.0.0.1:9001",{"addr":"…","weight":2}]}`,`If-Match` 必填 | `200 {"ok":true,"version":N,"upstream":…,"servers":[…]}`;列表一个字没改 → 同上,`"unchanged":true` + `"note"`,版本不动,条目定义在入口文件里还是 fragment 里都一样 |
| GET | `/sites` | — | `200 {"sites":[…同上…],"pending_upstreams":["probe"]}` —— 文件里定义的每一行,`live:false` 表示定义它的文件比运行中的配置新(改了没应用),`file` 是写回去时会被改的那个文件;`pending_upstreams` 是文件里写了、但还没有池在服务它们的后端(新建的后端在 `--upgrade` 之前一直停在这里) |
| PUT | `/sites/{name}/enabled` | `{"enabled":true}`,`If-Match` 必填 | `200 {"ok":true,"version":N,"site":…,"enabled":true,"file":…}`;文件里本来就是这个值 → 同一个 `200` 但 `"unchanged":true`、版本不动 | 只把那一行的 `enabled:` 键指过去,注释与其余字段原样(`edit::set_enabled`);写成单行 flow 的条目(`- {name: …}`)没有那一行可改 → `422` |
| POST | `/check/site` | `{"name":"…","text":"<一个站点的 YAML>"}` | 通过 `200 {"ok":true}`;不通过 `422 {"ok":false,"errors":[…]}` | 把这块拼回**运行中的那份配置**再校验(站点定义在 fragment 里时,候选是在内存里替换那个文件的内容去走整份配置的,**盘上什么都不写**——文件的字节与 mtime 都不动),所以 `upstream:` 指不存在的后端、`listen:` 写了没有的监听口都会被抓住;正文里的 `name` 与路径不一致 → `422`。正文自己解析不了时是 `{"error":"the body is not a YAML document: …"}`,里面的 `at line N` 是**正文的第 N 行**(不是拼回去那份的行),页面靠它做「第 N 行」跳转;语义错误没有行号,只有 `location #K` 这样的序号(`config.rs` 数出来的第几条) |
| GET | `/whoami` | — | `200 {"name","address","via"}`,`name` 是这一进程的账号名(`server.admin.account`,默认 `orbweb`),`via` 是 `password`/`session` —— 这次是 header 还是 cookie 说服的中间件;`unix:` 监听没有来源地址,`address` 是 `null` | 页面据此决定顶栏挂不挂「退出」,以及整个门:没有效会话时只有登录屏。它答的是鉴权中间件已经做出的判断,不是对密码的猜测 |
| POST | `/login` | `{"password":"…"}`(≤8 KiB) | `200 {"ok":true,"name":"orbweb","via":"session","csrf","expires_in":86400}` + 两个 `Set-Cookie`;body 不是那个形状 → `422`(`expected \`{"password":"<the admin password>"}\``);密码不对 → `401`(`that is not the admin password`,并计入这个地址的失败数);进程手上没密码 → `503`;一分钟内失败满 10 次 → `429` 带 `Retry-After` | 见「会话与 CSRF」 |
| POST | `/logout` | — | `200 {"ok":true,"revoked":true\|false}`,两个 cookie 都被清掉(`Max-Age=0`) | `revoked:false` 只是「这次带来的 cookie 本来就不认识」(过期,或进程换过),对正要关标签的浏览器不必争论 |
| POST | `/check` | 候选 YAML 全文 | 通过 `200 {"ok":true}`;不通过 `422 {"ok":false,"errors":[…]}` |
| PUT | `/config` | 候选 YAML 全文,`If-Match` 必填 | `200 {"ok":true,"sites_after":6,"sites_before":6,"version":N}` —— 那两个是站点**条数**,不是名字表;带 `X-Orbweb-Stage: 1` 时结构性改动不再 409,见「写进去但没生效」 |
| POST | `/reload` | — | 同 `PUT`,但内容取自磁盘上的入口文件 |
| GET | `/certs` | — | `200 {"sni_unmatched":N,"certificates":[{"name","names","issuer","serial","not_after","seconds_left","source"}]}`(`source` = `acme` / `config` / `listener`:谁供的这张证,也就决定谁会换掉它 —— `acme` 归续期扫描,`config` 归 reload,`listener` 要 `--upgrade`),开了 `server.auto_tls` 再加 `"renew_before_secs":N,"pending":{name:{"failures","error","retry_in_secs"}},"planned":[{"site","names","issued","awaiting_first_order","renewing"}]` | 每个 SNI 名当前用哪张证、还剩多久;签发失败的名字在 `certificates` 里根本不存在,所以 `planned` + `pending` 才是「为什么这个域名还是默认证书」的答案 |
| POST | `/certs/issue` | `{"site":"site-a"}`,可选 `"force":true` | `200` 那张证书的 names 与倒计时(与 `/certs` 里 `certificates` 的元素同形状);站点不存在 → `404`,没配 `server.auto_tls`(根本没有 CA 可下单)→ `422`,名字没解析到本机 listener → `422`,已经有一张证且没给 `force` → `409`,同一个名字正有一单在跑 → `409`,共用 `server.auto_tls.dir` 的另一个 orbweb 正拿着下单锁(等 15 秒仍未拿到)→ `409`,消息点名 `acme.lock` | **首次签发只能从这里下单**,续期由后台自动做,见 [08-tls-acme.md](08-tls-acme.md) |
| GET | `/log/level` | — | `200 {"level":"info","targets":{"access":"warn"}}` —— `targets` 是当前生效的按 target 覆盖,来源可能是启动时的 `RUST_LOG`,也可能是之前某次 `PUT` 带过 `target` |
| PUT | `/log/level` | `{"level":"debug"}`,可选 `"target":"access"` | `200` 与 `GET` 同形状(改完立刻读到的就是这个),不需要 `If-Match`(不改配置),非法级别 `422` |
| GET | `/metrics` | — | `200` Prometheus 文本,见 [10-metrics.md](10-metrics.md) |
| GET | `/logs` | `?kind=access\|error\|both`(默认 `access`;页面上 `error` 那一档叫**系统日志** —— 键名不动,因为那条流装的是 `logger.rs` 收下的全部日志而不只是 error 级)、`?tail=N`(每种多少行,默认 100,1..500) | `200 {"kinds":[…],"capacity":500,"held":{"access":N,"error":N},"lines":[{"seq","kind","text"}]}`(按 `seq` 升序);`kind` 认不出来 `400` 并点名可写的三个值 |
| GET | `/logs/stream` | 同上,再加 `?follow=0`(只要尾巴,读完就断);重连带 `Last-Event-ID: <seq>` | `200 text/event-stream`:`hello`(JSON:种类、容量、此刻各留多少、是否续传)→ 需要时一个 `gap`(`{"dropped":N,"since":seq}`)→ 每行一个事件,**事件名就是种类**(`access`/`error`),`id:` 是那行的 `seq`;空闲 15s 一个 `: ping` 注释 |
| POST | `/cache/purge` | `{"url":"https://one.test/img/logo.png"}`、`{"prefix":"https://one.test/img/"}`、`{"site":"one"}` 或 `{"all":true}` | `200 {"ok":true,"purged":N,"bytes_freed":B,"entries_left":N,"bytes_held":B}`;没开缓存 `409`;四个键给多于一或都不给、URL 不像键、站点名没人应答、`all` 写的是 `false` → `422` |

`GET /certs` 的两个时间量是同一个来源:`not_after` 是 unix 秒(不是 RFC3339 串),`seconds_left` 是它减现在;`planned[].renewing` 是「为什么要续期」那句话,没在续期就是 `null`。页面把 `renewing` 当布尔用会丢掉这台机器唯一说得出口的续期理由。

表里 `POST`/`PUT` 那几行与读的那几行认的是同一个密码 —— 没有「读得到写不动」的凭据。`POST /cache/purge` 算写:它改的是运行状态,虽然不进审计也不推进版本。

`GET /status` 的 `marked_down` 是被动摘除的即时状态(连接失败累计到 `passive.fall` 次),不是主动健康检查的历史。
每个后端还带 `inflight`:此刻压在它身上的请求数。`algorithm: least_conn` 就是按它(除以权重)挑后端;别的算法下它只是旁证 —— 但「摘除该不该再等等」看它比看累计计数准。

## 为什么需要版本号

入口从「一个人 + 一个编辑器」变成「编辑器 + Web UI + CI」之后,`PUT` 全量配置就是 last-writer-wins:甲读出配置、乙在此期间加了站点、甲保存,乙的站点静默消失,而且配置仍然合法,`check` 不会报。所以 `PUT /config` 必须带 `If-Match`:不匹配(或没带)→ `412`,响应里给出当前版本;`If-Match: *` 表示「我知道文件可能已经变了,照写」。版本是进程内单调递增计数,启动为 1,每次应用 +1 —— 回滚同样 +1,不 rewind,这样审计日志读起来就是时间线本身。

上面两道检查都在请求进门时做,而写入要排 `apply` 那把锁 —— 排队期间一个 `SIGHUP`、一轮 watcher、另一个请求的写入都能把版本推走。所以拿到锁之后同一件事**再问一遍**(版本 + 文件指纹),不对就 `412`,而**文件一个字都没动**:条目级写入在碰文件之前就被挡下,入口文件那侧根本没走到写。进门那次只是让明显落后的客户端不必排一次队才知道结果,真正作数的是拿锁之后那次。甲乙同时保存能挡住的,就是这种「甲检查的时候还是新的,等它拿到锁,盘上已经是乙的版本了」。

`If-Match` 比对的版本只在**有东西被应用**时才动,所以它看不见「文件已经改了、但没人应用」这一种状态:`watch_config` 默认是 0,编辑器里存的那次改动会一直躺在磁盘上不被应用。这时带着正确版本号来的 `PUT` 会把那次手工改动删掉,还回答 `200` —— 正是这个端点想挡掉的事故。所以版本号对上之后还要比一次文件指纹(每个配置文件的 size + mtime,与 watcher 用的同一份状态):文件动过 → `412`,回答里说明「磁盘上的改动还没被应用」,让你先 `GET /config` 读现在的内容或 `POST /reload` 把它应用掉;`If-Match: *` 同样是照写。orbweb 自己写的文件不算带外改动 —— 每次成功应用都按新配置重取指纹。

## 写请求的语义:先验后写

`PUT /config` 与 `POST /reload` 走同一条路径,任何一步失败都不碰文件、不碰运行中的表:

1. 重开日志文件(先于一切,理由见 [05-operations.md](05-operations.md) 的轮转一节)。
2. 候选文本写进入口文件旁边的探针文件,`Config::load` 它 —— include 是相对所在文件解析的,所以必须在同一个目录;报错里的探针文件名会换回真文件名,操作员看到的是自己编辑的那个路径。
3. 结构指纹比对(见下),不同 → `409`(带 `X-Orbweb-Stage: 1` 的 `PUT /config` 在这里改为继续往下走,见「写进去但没生效」)。
4. 为每个 listener 编译新 `SiteTable`,任一失败 → `422`。
5. 原子写入口文件,并**把写之前的内容留在手上**:同目录临时文件 + `rename`,`fsync` 之后才换名(崩溃后文件里不会是半个版本);入口文件是符号链接就**穿过链接写目标**(Salt/nix 把入口链到它管的树上,换名会把链接甩断,配置管理器继续写目标而 orbweb 读自己那份);写目标时保留原来的 mode 与 owner(带 admin 密码的配置常是 `0600`,换名会把权限洗成 0644),取不到原属性就用 `0600` 而不是 umask 默认的 0644。缺尾换行则补一个。
6. 后端池与站点证书原地更新。两者都可能拒(池认不下新的 `servers:`,站点 `tls:` 指着的文件读不了),而它们跑在写之后 —— 拒了就把第 5 步留下的那份原文**再写回去**:磁盘上不留一份这个进程拒绝运行的配置,否则下一次启动要么直接起不来、要么从 last-good 快照起来,两个都不是拒绝时告诉你的那件事。退回原样会把文件的 mtime 刷新,所以 watcher 的基准跟着挪,这次退回不会被当成一次带外编辑再应用一遍。退不回去(目录写不下去)时正文点名这个文件现在留着被拒的文本。
7. 换表、推进版本、记审计。

`POST /check` 只跑 2 和 4,不写不换 —— Web UI 的「预览」用的就是它。

## 写进去但没生效:`X-Orbweb-Stage: 1`

`PUT /config` 的默认契约是「写进去的就已经生效」:结构性改动(动 `listen:`、`server:` 里那些一次性的键、新增或删除 `upstreams.<name>`)热应用不上,于是 `409` 点名拒绝,**文件一个字都不动**。

新增一个后端正好落在这个死角里:一个后端是一个独立服务(池 + 它自己的健康检查),热加载建不出它来 —— 写入也被拒的话,页面就永远建不出后端,只能让人去编辑文件。所以 `PUT /config` 认 `X-Orbweb-Stage: 1`:

- 校验(上面 1–4 步)一个字没放松,不过还是 `422`,文件不动;
- 校验过了、而且能热应用 → 与不带这个头完全一样,响应里也不多字段;
- 校验过了、但差的是结构性的东西 → 只走 5(原子写入口文件)+ 版本 +1 + 审计一行,然后回 `200 {"applied":false,"ok":true,"restart_required":true,"sites_after":6,"sites_before":6,"structural":["upstream \`probe\` (added)"],"version":N}`(实测原文,键按字母序)。

三条要紧的取舍:

- **版本会走。**`GET /config` 的 `ETag` 是**那份文件**的代数,不是「已应用」的代数:文件的字节确实动了,标签不动就等于让客户端拿旧标签匹配到新内容。
- **结构指纹、站点表、后端池都不动**,`<入口文件>.last-good/` 也不刷新 —— 这份配置从没被应用过,不能成为下次启动回退的目标。
- **watcher 的基准跟着文件挪。**不挪的话这次写入在 `If-Match` 眼里就成了「盘上有一处没应用的改动」,之后每个写请求都吃 `412`,直到有人重启 —— 那比 409 更难解释。

`applied:false` 不是失败,也不该被页面写成失败:后端页据此说「已写进 <文件>,要 `orbweb run --upgrade` 才接流量」,并把 `GET /sites` 的 `pending_upstreams` 那几个名字挂出来。不带这个头的调用方(脚本)看到的还是原来的 409。

**等待期内其余的写入怎么办。**指纹记的是**已应用**的那份,所以在 `probe` 真的生效之前,任何想「应用」的写入都还是 409(点名 `upstream \`probe\` (added)`),`If-Match` 反倒不会挡 —— 版本跟着文件走了,watcher 的基准也挪了,不会退化成一句「盘上有处没应用的改动」。这不是 bug:热应用不上的东西不该被假装应用。它的实际后果是「建了个等重启的后端之后,页面上别的写也做不了」,所以页面的两个「新建」(站点、后端)都带这个头:文件继续是唯一真源,改动一条条写进去,`--upgrade` 一次全带上。

**配置页的保存也带。**它原来不带,为的是「写进去的就已经生效」这句更严格的话;但那一页编辑的是**入口文件的原文**,在 `upstreams:` 里加一个后端是最寻常的编辑之一,而 409 在那里没有出路 —— 页面不能对着用户自己改出来的原文说一句「去编辑文件」。严格性改由响应保住:`applied:false` 时页面把 `structural` 里后端的原话点名出来,并说清要 `orbweb run --upgrade`,绝不含糊成「已生效」。同理,处在等待窗口里(已经有一个没应用的结构改动)时,这一页还能继续写,不会像以前那样条条吃 409。

错误码:

| 码 | 条件 |
| --- | --- |
| 400 | JSON 请求体语法错(`/upstreams/{name}/servers` 这类接口收 JSON,要带 `Content-Type: application/json`) |
| 401 | 没带密码、scheme 不是 `Bearer`、密码不符 |
| 404 | `/sites/{name}`、`/upstreams/{name}/…` 在运行配置读的那些文件里找不到这个名字(正文把找过的文件列出来) |
| 409 | 变更是结构性的,需要 `orbweb run --upgrade`;正文点名是哪一项(带 `X-Orbweb-Stage: 1` 的 `PUT /config` 不走这条,见下一节) |
| 412 | `If-Match` 缺失或与当前版本不符;或拿到 apply 锁之后版本已经动了、盘上出现没被应用的改动(见「为什么需要版本号」)。三种都是**一个字没写进去** |
| 422 | 配置解析或校验有 error,`error` 字段是 `orbweb check` 同源的那几句话 |
| 500 | 入口文件读不出来;或配置来源文件在 `locate` 期间消失/读不出 |

结构性变更的判定不重写一遍,直接复用 `reload.rs` 的 `structural_parts` / `changed_parts`:线程数、listener 列表、TLS 材料、upstream 拓扑、`server.cache`。409 的文案与 `SIGHUP` 那条通道一字不差。

## 只改一个条目:`/sites/{name}` 与 `/upstreams/{name}/servers`

`PUT /config` 要求调用方拿着整个入口文件。对「把这台后端摘掉」「给这个站点加个域名」这类操作,那意味着 UI 要持有并回写整个文件 —— 顺带把别人刚写的东西一起覆盖掉。这两个端点只碰一个条目:

1. 在**运行配置真正读过的那些文件**里找这个条目(`Applier::files()`:入口文件 + 全部 include 到的 fragment)。判定归属靠解析 YAML,不是文本匹配:别的条目正文里出现的 `name:` 不算定义。同名条目出现在两个文件里 → `409`,让你去文件里改,不猜。
2. 只替换那一个条目占的那几行,文件其余部分一字不动 —— 包括注释。`src/edit.rs` 干这件事:定位 `sites:` 里 `name:` 匹配的那一项、或 `upstreams.<name>.servers` 的值块,连缩进一起按原文件的写法写回。整文件 `serde_yaml` 往返也能改,但那会把操作员写的注释全抹掉,diff 变成「整个文件变了」。
3. 走同一条 `apply`:入口文件被改 → `Source::Text`(探针文件先验后写);fragment 被改 → 先写文件再 `apply`,被拒就把原文写回去(fragment 没法做探针校验:同名的探针会被同一个 `include:` 通配符收进去,配置里就会多出两份那个站点)。写失败与回滚失败都如实报:回滚没成时正文会点名那个文件现在留着被拒的文本。入口文件那一侧也遵守「被拒就退回原文」,只是它退回的是第 6 步那种拒(池或站点证书认不下),不是校验没过 —— 校验没过的时候根本没写过。

`PUT /sites/{name}` 找得到任何写法的条目 —— `- name: one`、单独一个 `-` 把键写在下面、`- name: one  # 注释`、单行 flow 风格 `- {name: one, …}`(跨行的 flow 除外);条目原本带的 `&anchor` 会写回去,指向它的 `*anchor` 不会因此断掉。正文**原样写回**:写出去的就是调用方发来的那几行,只按文件的缩进整体平移(正文没有开头的 `-` 时补一个),所以编辑器里加的注释、`[a.test]` 这种 flow 写法、键顺序都留在文件里 —— 早先这里会把正文解析后重新序列化,结果一次保存把操作员写的注释和紧凑写法一起抹掉,而「只改这一项」的意义就在于别的行不动。`GET /sites/{name}` 返回的也正是文件里那几行,读—改—写一个来回,只有你动过的那几行变。`PUT /upstreams/{name}/servers` 空数组直接 `422`(空池子等于每个请求 502),地址写错由配置校验拒绝,被拒的文本不会留在磁盘上,watcher 也不会把它当成一次新的外部改动再应用一遍。`servers:` 列表两种合法缩进(`- ` 比键深,或与键同列 —— 后者是 YAML 库自己会写出来的形状)都认,换行写的 flow 序列(`servers: [` 起、`]` 单独收口,`yq -i` 把列表写长了就是这个形状)也认:替换的是整个值,不会只吃掉首行再把剩下的 `]` 和几行地址留在原地把文件弄成解析不了。

改名不是 `PUT /sites/{name}` 的职责:正文里的 `name` 与路径不一致就是 `422`,改名 = 写一个新站点 + 删掉旧的(页面上就是「复制」再「删除」这两步)。

**删掉一个条目**:`DELETE /sites/{name}` 走上面同一条定位与 `apply`,剪掉的是那一个条目占的那几行,别的一个字不动 —— 条目**上面**那行注释不算条目的东西,所以它留在文件里(`edit::site_span` 的跨度从 `-` 那行开始,到该条目最后一个更缩进的行为止,后面的空行与注释不在里面)。两种删不掉的情况都是普通的 `422`,文件与运行中的路由都不动:

- 那是文件里最后一个站点:`sites:` 空了,校验直接说 `no \`sites\` defined`。orbweb 不接受零站点的配置,所以「删到什么都不剩」这个状态写进去也活不了 —— 页面的确认框在点之前就把它写在脸上,而不是让人点一下吃一句 422。
- 那个条目里挂着别人在用的 `&anchor`(实测:删掉带 `locations: &loc` 的那条,另一条的 `locations: *loc` 就没了着落):`<文件>: unknown anchor at line 10 column 16`,写不进去。注意是**条目里**的锚点才算 —— 页面上的「复制」会把副本第一行的 `&anchor` 摘掉,一个文件里两个同名锚点是 YAML 错误,而副本不打算冒充原条目。

条目只剩一个空 `sites:` 的分片不影响校验(合并后的配置里还有别的文件供站点),`m3` 里那条实测过。

这里**没有撤销**。唯一的快照是 `<入口文件>.last-good/`,那是「上次能启动的配置」,给启动失败回退用,不是一次 deliberate 删除的回头路。所以页面的确认框把文件路径写在正文里:删错了要手动写回去,得知道写回哪个文件。

**diff 预览**由调用方做:`GET /sites/{name}` 拿旧的那几行,本地拼出新文件全文,`POST /check` 验一遍 —— 与真正应用时同一套校验,预览不会给出应用时不成立的答案。

## 清缓存:`POST /cache/purge`

缓存键是 `scheme://host/path?query`(`proxy.rs::cache_key_callback` 从请求行与 `Host` 拼出来,不含 method 与请求头),存储里真正当键的是它的哈希。所以 purge 的正文要写**完整 URL**,并且和当初存进去的那次请求一致:scheme 要一样(`http://` 与 `https://` 是两个条目)、host 要一样(虚机按 `Host` 分家)、query 要一模一样(`?v=2` 不会命中 `?v=1` 的条目)。location 配了 `cache.vary` 时键还有第二半(变体标签),但 purge 匹配的是前一半:按 URL 清一次就带走这个 URL 的全部变体。

```console
$ curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
    -d '{"url":"https://one.test/img/logo.png"}' http://127.0.0.1:18080/cache/purge
{"ok":true,"purged":1,"bytes_freed":118,"entries_left":41,"bytes_held":1048576}
```

`site` 问的不是存储而是路由表:把每个条目键里的 host 拿去问「这个名字归哪个站点」,答出来是它的就删。于是通配 `server_names: [*.example.com]` 的站点、以及答所有没人认领的 host 的 `default_site`,都能一次清干净 —— 这两种名单是 `prefix` 写不出来的。名字没人应答 → `422`,并告诉你去看 `GET /status`。

- `url` 精确匹配一个键;`prefix` 删掉所有以它开头的键,用于「这次发布改了 `/img/` 下的东西」——写 `{"prefix":"https://one.test/img/"}` 而不是 `{"prefix":"/img/"}`,末尾斜杠决定 `/img.png` 是否被带上。
- 匹配不到就是 `purged: 0`,不是错误:条目可能已经过期被逐出,也可能 URL 写错了,响应里的 `bytes_held` 没变即说明什么都没发生。
- `{"all":true}` 清掉这台进程存的全部,不需要目标:发完新版本不想数有哪些站点、哪些前缀时用它。`all: false` 不算目标,和什么都不给一样被拒。四个目标互斥,一起给 → `422`:

  ```
  give exactly one of `url` (one key), `prefix` (a subtree), `site` (every host that site answers) or `all` (everything this process stores), e.g. `{"url":"https://one.test/logo.png"}`
  ```

- 实现是一次全表扫描(键是哈希,反推不回 URL),用与写入同一把锁。一次发布调几次无所谓,不要拿它当每请求的接口。
- 只清存储,不动配置:不要求 `If-Match`,不产生新版本,不进审计日志(审计记的是配置变更),但会在错误日志里留一行(实测原文;行里那段目标是 `url …`、`prefix …`、`site …` 或 `the whole cache` 四种之一):

  ```
  admin POST /cache/purge the whole cache: 0 entries purged, 0 bytes freed
  ```

  带 `X-Orbweb-Note` 时行尾多一段 ` note="…"`(见「审计」一节)—— 这次清理没有审计行可记,错误日志是唯一留下「为什么清」的地方。
- `server.cache.max_bytes: 0` 时根本没有存储,返回 `409` 而不是 `200 purged:0`,免得脚本以为清干净了。

## 看日志:`/logs` 与 `/logs/stream`

日志页要回答的是「这个进程刚写了什么」,而日志文件答不了这个问题,有两个洞:访问日志没配 `file` 时那些行只出现在 stderr(`log` 的 `access` target),错误日志压根没有自己的文件(前台是 stderr,`daemon: true` 时被重定向进 `server.error_log`)。所以这个接口读的是**进程自己那份环形缓冲**(`live.rs`):每条日志在写出去的同时被 `publish` 进缓冲并广播,和它落在哪个文件、有没有文件无关。

| 事实 | 值 | 为什么 |
| --- | --- | --- |
| 每种日志留多少行 | 500 | 日志页看的是几屏,更早的是文件的事 |
| 每种日志的字节上限 | 1 MiB | 500 行很长的行也不该把内存吃掉 |
| 单行超过 8 KiB | 截断并以 `…` 结尾 | 文件里是完整的一行(实测 9181 字符的 UA 行,流里 8193),流不该为一条超长 UA 挤掉几百行 |
| 广播队列 | 1024,有损 | 一个读不过来的订阅者不该拖慢日志:它得到 `Lagged`,页面收到 `gap` 事件 |
| 并发流条数 | 不限 | 一条流 = 一个 `broadcast` 订阅 + 一个任务 + 一个 64 格通道;浏览器反复重连也堆不出多少 |

三处顺序是承重的:

- **先订阅再读缓冲**。中间那一瞬写出的行会排在订阅者的队列里,再由 `seq` 过滤掉重复,所以「历史」与「实时」之间不漏一行,也不重一行。
- **`seq` 是全局的**,两种日志共用一个计数器。这样一条 `kind=both` 的流才能说清自己跳过了什么;`dropped` 因此是个下界(缓冲知道自己淘汰了几行,不知道你看没看过它们)。
- **续传靠 `Last-Event-ID`**。带上来就给 `seq` 之后还留着的那些行,并说明有几行已经不在了;不带就按 `tail` 给尾巴。`dropped` 只在真丢的时候发,一条没丢的流不该有条红字。

零停机升级期间,老进程带着它自己的缓冲退出:一条跨了升级的流会看到一段 gap,这是实话而不是故障。两个都是 `GET`,拿到密码的人都能读,所以值班的人可以看着一次发布过去。

## 与热加载的接合点

| 真实符号 | 位置 | 用法 |
| --- | --- | --- |
| `Applier::apply(Source, actor)` | `reload.rs` | 两条通道唯一的入口:`Source::File` 给 `SIGHUP`/`POST /reload`,`Source::Text` 给 `PUT /config` |
| `Applier::apply_on(IfMatch, …)` / `apply_or_stage` / `apply_file_edit` | `reload.rs` | 带 `If-Match` 的写入:拿到 apply 锁之后先核版本与文件指纹(`stale`),不对就 `412`,文件不碰 |
| `Applier::check_text` | `reload.rs` | `POST /check` |
| `Applier::files` / `apply_file_edit` | `reload.rs` | 条目级写入:找定义在哪个文件、写进去并应用,被拒则还原 |
| `edit::site_span` / `servers_span` / `splice` | `edit.rs` | 只替换那一个条目的那几行 |
| `Applier::version` | `reload.rs` | `ETag` 与 `If-Match` |
| `last_good_dir` / `write_last_good` / `load_last_good` | `reload.rs` | 上一次能用的配置:缓存目录、每次成功应用后刷新、启动时读回来 |
| `SiteTable::build_all(&cfg)` | `router.rs` | 按 `cfg.listen` 顺序编译全部表,`Applier` 与手里的表 zip,顺序是承重的 |
| `structural_parts` / `changed_parts` | `reload.rs` | 409 判定与文案 |
| `Pools::status()` | `pool.rs` | `/status` 的后端视图 |
| `LogFiles::reopen()` | `logging.rs` | 在 `apply` 的第一行,与 logrotate 同一条路径;`Applier` 自己拿着 `Arc<LogFiles>`,不查全局 |
| `Applier::config_changed()` | `reload.rs` | `If-Match` 的第二道闸:磁盘上的改动还没被应用时拒绝写入 |
| `Acme::issue_now(names, force)` | `acme.rs` | `POST /certs/issue`:同步下单,同名一单互斥(进程内 `in_flight`,跨进程 `dir/acme.lock`;等到锁之后先看磁盘,邻居签好了就不再下单) |
| `Acme::plan()` / `logger::set()` | `acme.rs` / `logger.rs` | `/certs` 的 `planned`(含 `awaiting_first_order`)、`/log/level` |
| `live::publish(kind, line)` | `live.rs` | 日志进环形缓冲与广播的两条路:`logger.rs` 的 `Log::log`(错误日志,以及没有 `file` 的访问日志)与 `proxy.rs` 写完访问日志文件之后 |

`ReloadService` 现在只剩「等 `SIGHUP`,调 `applier.apply(Source::File, "sighup", None)`」(第三个参数是 `X-Orbweb-Note` 的备注,信号没有可问的人,所以是 `None`)。把校验与换表抽成 `Applier` 而不是让 API 直接调 `ReloadableTable::replace`(它仍是私有的),是为了「文件是唯一真源」这条不变量只有一条实现路径:API 改配置与 `SIGHUP` 改配置接受同一套配置、拒绝同一套改动、留同一种日志,不存在「内存新、文件旧」的中间状态。开了 `server.watch_config` 也不会因此多跑一次:每次成功应用都会按新配置重取文件指纹,API 自己写的那次文件变化不算带外编辑。

## 审计

审计是一行一次的 JSONL(`server.admin.audit_log`),只在应用成功后追加。键按**字母序**落盘(serde_json 的 Map 是 `BTreeMap`,不是 `json!` 里的书写顺序),下面是实测原文:

```json
{"actor":"orbweb","from_file":false,"ts":"2026-12-26T10:21:02Z","version":42}
```

`from_file` 分的是「谁动的手」:`true` = 从磁盘上看到的(`SIGHUP`、`POST /reload`、watcher 轮询到的外部编辑),`false` = 有人通过 API 写的。`PUT /sites/{name}` 与 `PUT /upstreams/{name}/servers` 虽然也落到文件里,但它们是 API 写的,记 `false`。

带备注的那次写入多一个 `note` 键(同样是实测原文,`tmp/m3_check.sh` 断言的就是它):

```json
{"actor":"orbweb","from_file":false,"note":"替甲站点换发版","ts":"2026-12-26T10:04:53Z","version":3}
```

`note` 来自可选的 `X-Orbweb-Note` 头,值是 `encodeURIComponent(文本)`(纯 ASCII 的 percent-encoded UTF-8;`curl -H` 直接发原始 UTF-8 也照收)。后端解码之后:把 `\r` 与 `\n` 换成空格、trim,空串等于没带,超过 **200 个字符**按**字符**截断(按字节切会切坏多字节字符,截出来的那一行就不再是合法 JSON)。中文按原样写进 JSON,不做 `\u` 转义 —— 这一行是给人 `grep` 的。

有备注时,错误日志那一行在**原句末尾**追加 ` note="<文本>"`,原句一个字不动(已有的 grep 靠的就是原句):

```
admin PUT /sites/one: configuration 3 applied by `orbweb` note="替甲站点换发版"
admin PUT /sites/one refused: site `one`: needs `server_names`, or `default_site: true` to catch unmatched hosts; … note="坏配置"
```

被拒的改动也带备注:它不进审计(没有变更可记),但「为什么」正是被拒之后最该留下的一句。

认这个头的是九个写端点。改配置的那六个 —— `PUT /config`、`POST /reload`、`PUT /sites/{name}`、`PUT /sites/{name}/enabled`、`DELETE /sites/{name}`、`PUT /upstreams/{name}/servers` —— 备注进审计行,也进错误日志;改运行状态的那三个 —— `POST /cache/purge`、`PUT /log/level`、`POST /certs/issue` —— 压根没有审计行(审计只记配置变更),备注只在错误日志里。`POST /login` 不认这个头。

**备注只进日志,不进配置**:入口文件里不会多出 `note:`,所以 `GET /config`、配置 diff、`orbweb.yaml.last-good/` 那份快照都看不见它;想知道某一次变更为什么发生,只有审计行与错误日志两处。键是「有就有、没有就没有」,从不写空串:每行都挂一个 `"note":""` 的审计文件答不出「哪些变更带了理由」这句话。`SIGHUP` 与 watcher 没有可问的人,它们的行不带 `note`(`actor` 已经说明了是谁)。

## 上一次能用的配置

没有版本列表,也没有「回到第 N 版」:盘上只留**一份**上一次能正常启动的配置,放在入口文件旁边的目录里 —— 入口文件是 `/etc/orbweb/orbweb.yaml` 时,缓存就是 `/etc/orbweb/orbweb.yaml.last-good/`,里面是入口文件那份副本加上它 include 的每个 fragment(按相对路径摆好,所以那份副本在自己的目录里也能被完整读出来)。副本的权限抄入口文件(配置里可能写着管理密码,新建的副本不能是 0644)。

什么时候刷新:**每一次成功的启动**(入口文件读得出来时才刷;正在靠缓存顶着的进程不会拿坏文件去覆盖救命的缓存)与**每一次应用成功之后**(换表之后才写 —— 一次没应用成功的配置不该变成下次回退的目标)。`orbweb check` 不写它,校验配置不该在盘上多留东西。缓存写不出去只 warn 一句(`上一次能用的配置没写全(…)`),不撤销已经生效的配置。

起不来时怎么办:`Config::load` 读入口文件失败(读不出、解析错、校验不过),而缓存里有,就用缓存启动 —— 走 `Config::load_with` 的读取替换:**读的是缓存的字节,解析路径的仍是真正的入口文件所在目录**,所以配置里写相对路径的证书、静态目录照样指对地方。此时:

- console 打两行中文(`入口配置 … 起不来:…` / `改用上一次能正常启动的配置(缓存 …),先把 … 修好再 orbweb reload`),日志里一条 `error`;
- `GET /status` 的 `fallback` 指向那个缓存目录,页面据此在概览与配置页挂警告条;
- `GET /config` 返回的仍是**盘上那份坏文件** —— 要修的是它,不是缓存;`PUT` 写的也是它;
- 修好之后 `orbweb reload`(或页面上的「应用磁盘上的改动」)一过,`fallback` 回到 `null`,缓存刷成新那份。
- 缓存也没有(从没成功启动过,或目录被删了)就照旧:报错退出,退出码非 0,失败原因里多一行「没有可用的上一次配置」。

取舍说明:只留一份、不做版本列表,是因为「回滚到第 N 版」这件事在文件仍是唯一真源的模型里本来就是改文件重放一遍(见上面第 5 步),而多版历史要在盘上养一份配置的 N 份副本、还要回答「回滚算不算一次新改动」;真正需要的是「别让一个错字把站点全关掉」。想留多版历史交给配置管理工具(git/salt 里那份入口文件就是历史)。

## 还没实现的部分

| 能力 | 状态 | 缺什么 |
| --- | --- | --- |
| 新增 upstream | 未实现 | 改**已有** upstream 的后端集合是 `PUT /upstreams/{name}/servers`,已实现;加一个新 upstream 是结构性变更(`Backends` 池与健康检查服务在建表时创建),`reload` 会 409,要 `orbweb run --upgrade`。TODO.md 第 3 节写的「`Backends` + `Notification`」在 pingora 0.9.1 里对应 `LoadBalancer::update()` 回调 |
| 多个账号 | 未实现 | 登录、cookie、CSRF、限速都已就位,但只有一个账号(`server.admin.account`,默认 `orbweb`)—— 能登录的人 == 能改配置的人,审计里分不清「谁」(要分清就带 `X-Orbweb-Actor`)。要变成每人一个账号,得先回答口令存哪(bcrypt 散列 + 一个不能跟明文一起丢的账号文件)、怎么改口令、谁来建号;`src/account.rs` 现在只管一个名字与一个密码,不是一个用户表 |
| unix socket 的对端身份 | 未实现 | 现在靠文件权限(`0600`)。要区分「哪个用户」得读 `LOCAL_PEERCRED`(macOS)/ `SO_PEERCRED`(Linux)再决定放行,并回答「同一个 uid 里的哪个进程」这种没人问的问题 |
| 文件事件驱动的 watcher | Linux 已实现 | `server.watch_config` 还是那套 size+mtime 轮询(见 [05-operations.md](05-operations.md)),Linux 上另外用 `inotify` 盯着配置所在的目录,事件一到立刻去比一次 —— 周期只兜底,所以 `watch_config: 30s` 也是毫秒级生效,行为不变。其它平台仍是纯轮询:那些平台上 tokio 的驱动本身就是 kqueue,把 kqueue 描述符注册进去返回 `EINVAL`(实测),要接得再加一根管道与一个阻塞线程,而省下的只是开发机的延迟 |
| diff 预览 | 前端已实现 | `POST /check` 只回错误;「改了哪几行」由页面自己按原文算(`web/src/components/diff.ts`,行级 LCS + 上下文折叠),后端不需要知道。要后端给 diff 的话得在这里加,目前没有调用方 |

## 验收标准

已验的(`tmp/m3_check.sh`,350 项断言):

- 没有 `server.admin` 就没有端口;配了它就一定有密码可查(写的或生成的),没有「不配凭据就匿名可读」这一档。
- 没写 `password` 时:启动打印一个生成的 24 位并说明它只活到这个进程;重启就是另一个(新的能进、旧的 `401`);配置目录里不出现任何凭据文件,`check` 也不留东西;写了 `account: deploy-bot` 时启动行、`/whoami`、`POST /login`、登录日志都跟着叫那个名;`account` 带空格或写成空串 → `check` error;`PUT /account` 随那个文件一起没了 → `404`。`tmp/m3_check.sh` 逐条断言。
- 没带密码 / 密码不对 / 少了 `Bearer ` 前缀都 401;`/healthz` 不要密码。
- `POST /login` 换到两个 cookie:session 那条 `HttpOnly`、CSRF 那条读得到,两条都 `SameSite=Lax`,经过 `real_ip_from` 里的 TLS 前置时两条都带 `Secure`(明文口上直连、以及明文口上收到伪造的 `X-Forwarded-Proto: https` 都不带);cookie 能读、`/whoami` 报 `via:session`;写请求少了 `X-CSRF-Token` → `403` 且点名该头,补上就 `200`;错的 CSRF 值等同没带;`/logout` 之后同一个 cookie 变 `401`;带 `Authorization` 的调用全程不受影响(它也不吃 CSRF)。
- 一分钟内第 11 次失败登录 `429`,`Retry-After` 在 1–60 之间,窗口没走完之前**对的**密码也等着;`allow: []` 时 `/login` 与其余 API 一样 `403`,而 `/healthz` 照旧 `200`。
- `GET /config` 带 `ETag`;`PUT` 不带 `If-Match` 或版本旧 → 412;版本对 → 200,新站点立刻可访问,文件已落盘,`ETag` 推进。
- `POST /check` 通过与否都不动文件、不动运行状态;坏站点被点名。
- 结构性改动 → 409 且点名 `server`,文件保持原样,版本不动。
- API 与 `SIGHUP` 共用一条路径:`POST /reload` 吃到一次带外编辑,`orbweb reload` 随后能撤掉它,两者都进审计。
- `GET /config/history` 与 `POST /config/rollback` 已经删掉,两个路径都是 `404`;缓存目录里那份副本与盘上正在服务的一致。
- 入口文件改坏之后重启:console 说清为什么起不来、改用了哪份缓存,站点照样回得来(缓存里的相对 `root` 仍解析到配置目录),`/status` 的 `fallback` 指向缓存目录,`GET /config` 给的是那份坏文件;修好后 `POST /reload` 通过,`fallback` 回到 `null`,缓存刷成新那份。没有缓存时同样一份坏文件就是启动失败,原因里说明没有可用的上一次配置;`check` 不写缓存。
- `GET /status` 里死掉的后端 `marked_down: true`,活着的 `false`。
- 被拒绝的 `PUT` 不留半成品:校验阶段拒的根本没写;写进去之后才被后端池或站点证书拒下的,写入之前的原文被写回去(`ETag` 也不动),文件里没有那段文本,代理照常服务 —— 后一种在 `cargo test` 的 `a_refused_write_puts_the_entry_file_back` 里钉住,m3 覆盖的是前一种。
- 版本号对得上但磁盘上还有一次没应用的手工改动 → `412` 并说明原因,那次改动仍在文件里;`POST /reload` 之后同一笔写入就通了。
- 写入排到 apply 锁之后版本被别的变更推走 → `412`,一个字没写进去(锁内那次复查由 `cargo test` 的 `a_version_that_moved_while_the_write_queued_refuses_it`、`an_unapplied_edit_on_disk_refuses_a_write_that_expected_the_current_version`、`a_fragment_edit_that_queued_behind_another_change_writes_nothing` 钉住)。
- 换行写的 flow 序列 `servers:` 能被 `PUT /upstreams/{name}/servers` 整段替换,文件仍解析,池子就是写进去的那一个。
- 入口文件是符号链接时写入穿过链接落到目标,链接没被甩断;目标原本的 `0600` 没被洗成 `0644`。
- 定义在 fragment 里的站点:`GET/PUT /sites/{name}` 点名那个 fragment(`X-Orbweb-File`)、入口文件一个字节不动、被拒的编辑把原文放回(不留被拒文本、站点继续服务),六轮「fragment 写入与 `SIGHUP` 同时打」之后文件仍然解析、只有一份定义 —— 这条覆盖的是 fragment 写与 reload 共用一把锁(`apply_inner`)那件事。
- `POST /cache/purge` 的 `url`/`prefix` 语义与没开缓存时的 `409`(断言在 `tmp/cache_check.sh`,173 项里含 `url` 精确、`prefix` 前缀、没开缓存 409 三种)。
- 一个密码读写通吃:`GET /status`、`/metrics`、`PUT /config` 用的是同一个 `Authorization` 头;不带与不对都是 `401`(`403` 只留给来源地址与 CSRF 两件事)。
- `allow: []` 的那个实例:API 回 `403` 并点名这条设置,`/healthz` 仍 `200`,启动日志写明「没有来源地址被允许」。
- `unix:` 那个实例:socket 是 `0600`,对的密码在上面读得到 `/metrics`、错的密码一样 `401`,第二个进程遇到有人在听的名字不抢、崩溃留下的文件下次启动清掉。
- `check`:`unix:/path` 通过;`unix:` 后面没路径、`allow` 项不像地址、`password` 写成空串都被拒绝;`password` 短于 12 字符只警告。旧的 `token:`/`tokens:` 现在是 `unknown field \`token\`, expected one of \`listen\`, \`account\`, \`password\`, \`allow\`, \`real_ip_from\`, \`audit_log\`, \`ui\``。
- 审计的 `actor`:带了 `X-Orbweb-Actor` 取那个值,没带就是配置里那个账号名(默认 `orbweb`;cookie 登录也是它,不是「某个浏览器」)。
- 审计的 `note` 与日志行尾的 ` note="…"`(`tmp/m3_check.sh` 逐条断言):中文备注按原样进审计行;备注里的 `%0A` 变成空格,所以一次变更仍只多一行(断言审计行数);不带这个头时那一行里没有 `note` 键;250 字的备注截到 200 字;被拒的写带着备注回 `422`,日志行尾照样有 ` note="…"`,但不多审计行。
- 日志的两种读法(`tmp/logs_check.sh`,39 项):只进 stderr 的访问行与进文件的访问行出现在同一条流里;`slow` 行归 `error`;`kind=both` 按 `seq` 有序;认不出的 `kind` 是 `400`;密码读得到、错密码与不带都是 `401`;`follow=0` 读完即断;订阅之后写的行自己到达并带数字 id;按 id 续传不重不漏;环形缓冲写满后续传得到 `gap` 并报出丢了几行;超过 8 KiB 的行在流里截断、在文件里完整。
- 后端集合运行期增删:`GET /status` 里池子跟着 `PUT` 变,新池子立刻接流量。
- `GET /sites`:文件里定义的每一行都在(`name`/`server_names`/`listen`/`enabled`/`live`/`locations`/`upstreams`/`file`),定义在 fragment 里的那一行点名那个 fragment;有人改了 fragment 还没应用 → 那几行 `live: false`,`POST /reload` 之后回到 `true`。
- `PUT /sites/{name}/enabled`:不带 `If-Match` → 412,错密码 → 401,未知站点 → 404,正文缺 `enabled` → 422;关掉站点 → 版本 +1、文件里多出 `enabled: false` 那一行(邻居的注释不动)、那个名字得到 orbweb 自己的 404;再关一次 → `200` 但 `unchanged: true` 且版本不动;关一个单行 flow 写法的站点 → 422 并说明「没有那一行可改」,文件保持原样。
- `POST /check/site`:合法的块 `200`;`upstream:` 指不存在的后端、`listen:` 写了没有的监听口都是 `422` 并点名;正文的 `name` 与路径不一致 → 422;站点不存在 → 404;校验完运行状态没动(那个站点还在服务原来那个后端)。
- `GET /whoami`:Bearer 是 `{"name":"orbweb","via":"password","address":"127.0.0.1"}`,cookie 是 `via:"session"`;不带密码是 `401`;unix socket 上没有来源地址可报,`address` 是 `null`。
- 页面路由:`ui: false` 的实例上 `/ui/` 与它下面的任何路径都是 `404` 而 `/status` 仍 `200`,启动日志写「page off (server.admin.ui: false)」;`ui` 开着的实例上 `/ui/` 要么给 HTML(带 `script-src 'self'`),要么给一句「这个二进制没带页面」的 404 —— 取决于构建,两种都算对。
- `check`:某个 listener 唯一的兜底站点被 `enabled: false` 关掉 → warn 并点名那些站点,退出码仍是 0;被关掉的是普通站点则不 warn。

未验的:配置目录不可写时缓存写不出去(代码只 warn,端到端没跑过这个形状)、unix socket 上按对端 uid 放行(功能未做)、重启之后旧 cookie 全部失效(会话在进程内存里,端到端跑的是同一个进程)。
