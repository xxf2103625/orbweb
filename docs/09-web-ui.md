# Web 配置页面(M5,已实现)

本文范围:管理页面的形态、表单与 YAML 的关系、实时视图的数据来源、认证、静态资源打包。
它依赖的 Admin API 见 [07-admin-api.md](07-admin-api.md);证书那一页背后的机制在 [08-tls-acme.md](08-tls-acme.md)。

## 形态

单二进制内嵌:`web/` 用 pnpm + vite 编出 `web/dist`,`src/ui.rs` 用 `include_dir` 把它编进可执行文件,与 Admin API 同进程、同 listener(`axum`)。

```text
GET  /ui/              → index.html(内嵌,no-store)
GET  /ui/assets/*      → 带内容哈希的前端资源(内嵌,一年 immutable,按 `Accept-Encoding` 回 br/gzip)
GET  /config /status … → Admin API(路径没有 /api 前缀)
GET  /logs/stream      → SSE(日志页的数据源)
```

三条边界:

- **`server.admin.ui: false`** 时 `/ui*` 路由根本不注册,那台机器只有 API。它不是安全开关:页面本身不含配置,摸到这个端口的人都能读到登录屏;真正拦事的是每个 API 调用都要密码,以及**没有效会话时页面只有那一屏登录页**(菜单与其余路由都不渲染,直接敲 `/ui/sites` 也进不去)。
- **`cargo build --no-default-features`** 编出的二进制不带资源(`ui` 是默认 feature)。这时候 `/ui/` 回答一句人话说明这个二进制里没有页面,而不是一个空目录假装是页面;`check` 也会警告「`ui` 开着但这个二进制没有页面」。
- **默认 UI 构建需要 `web/dist`**:先在 `web/` 执行 `pnpm install --frozen-lockfile && pnpm build`;缺少非空页面或 JS 资源时构建失败。只编后端可用 `cargo build --no-default-features`,不需要 node。

页面挂在 admin listener 的 **`/ui/`** 上,`ui: true` 时根路径 `/` 307 到它;`ui: false` 时为 404。默认只监听 `127.0.0.1:18080`,`allow` 未配虽然不限制来源,也不会改变回环绑定。非回环监听需要显式密码并产生安全警告:管理 API 本身是明文 HTTP,跨机访问应放在可信 TLS 前置后,限制来源并确保不能绕过前置。

要让它走 HTTPS,就写一个指回这个端口的站点 —— orbweb 代理自己和代理别人是同一条代码路径,没有什么「内置站点」的特殊形态:一个 TLS listener(证书走 `sites[].tls` 或 `auto_tls: true`),一个 `upstreams` 条目指向 `127.0.0.1:18080`,站点把所有路径转过去。`tmp/m3_check.sh` 最后一段就是这么跑的,过口的每一样都单独断言过:页面本体、带 `immutable` 的资源、h2、`POST /login` 发的两个 cookie(前置说客户端说的是 TLS,于是两条都带 `Secure`)、会话 + CSRF 的写请求(少了 CSRF 头照样 403)、Bearer 密码的调用、日志实时流的第一帧在三秒内到(代理缓冲响应会让这条变红)。只有一件事要另外配:`server.admin.real_ip_from` 写上这个站点的地址,否则登录失败计数按代理记,十次输错口令全公司一起被锁一分钟 —— `/whoami` 的 `address` 显示的是谁,就是这个设置配对没配对。

响应头:`index.html` 与资源都带 CSP(`script-src 'self'`,样式允许 `unsafe-inline` 因为 vite 把关键 CSS 内联进 HTML)、`X-Content-Type-Options: nosniff`;`/assets/` 下一年的 `immutable`,`index.html` 是 `no-store` —— 缓存错了就等于升级之后还在跑旧页面。

资源按 `Accept-Encoding` 压(br 优先,gzip 其次,`identity` 原样),并一律带 `Vary: accept-encoding`。这是管理口唯一一处做压缩的地方:内容站点的压缩在 pingora 的出向流里,而 `/ui/` 是 axum 自己发的。值得做是因为入口那个 bundle 原样 487 KB、gzip 后 161 KB,手机链路上首屏两次踩过 `access_log.slow`。每个资源每个进程只编一次(哈希文件名不可能在一次运行里变,所以按内嵌字节的指针缓存),之后是同一块 buffer 的零拷贝复用。

### 壳在窄屏上

窄屏不是把桌面版挤一挤。断点取 antd 的 `lg`(992px)与 `md`(768px),判定在 `hooks/useAtLeast.ts` —— `Grid.useBreakpoint` 首帧返回空对象,所以它回落到 `window.matchMedia`,否则第一帧会按宽屏渲染再跳一下:

- **≥992**:左侧常驻 `Sider`(250px,可折叠到 74px,折叠时品牌只剩那个字母块)。按拖窗口宽度自动收起的那一档关掉了(`breakpoint={undefined}`):调 DevTools 时侧栏不该自己玩消失。
- **<992**:整个导航离屏,收进顶栏汉堡后面的抽屉(250px,`destroyOnHidden`,换页或宽度回到宽屏就关)。抽屉的标题就是侧栏顶上那个品牌,靠 `aria-labelledby` 指过去 —— 读屏的人打开它得知道这是哪一块。
- 顶栏 `position: sticky`,滚到页面底下也能切导航;面包屑与「运行 N/3 站点」在 <768 不再显示(窄屏那一行放不下,而且它们是装饰),「没连上」永远留着 —— 那是唯一会说「你现在看到的不是实时值」的地方。
- **表格一律不藏列、不折行,在自己的框里左右滑**:每个 `<Table>` 都带 `scroll={{ x: "max-content" }}`(站点、后端、监听口、证书、概览)。列是配置文件里真有的东西,少一列就少一个可核对的事实;而 `overflow-x: auto` 落在 `.ant-table-content` 上,页面宽度因此不动 —— 页面一旦被表格撑开,弹窗是相对**文档**而不是可视区居中的,会被摆到屏幕外。卡片头(`title` 让位、`extra` 不让的一行 `overflow: hidden` 的 flex)里带长说明的那两处改成 `wrap`,不然说明被裁掉半截且划不动。

### 写之前问一句,写完给下一步

页面上每一处落盘的点击都过一道确认,确认框里都留一行「为什么改」的输入(`components/NoteInput.tsx`):diff 预览、新建/复制站点、新建/编辑后端、新建/改地址监听口、启停开关、删除站点。这一行跟着写请求走 `X-Orbweb-Note` 头,服务端把它记进审计 JSONL 的 `note` 键与错误日志那一行的末尾 —— **配置里没有它**,`GET /config`、diff、`last-good` 快照都看不见它(口径见 [07-admin-api.md](07-admin-api.md) 的「审计」)。留空就整个头都不发,审计行里也就没有 `note` 键。开关那一支的文案点名**改的是哪个文件里的哪一行**并说「立刻生效,不用重启」,停用还补一句后果(「原来由它接的 Host 会落到别的站点上,没人认领就吃 404」);`checked` 由数据控制,不确认就不动 —— 摘错一个站点的人不该在 toast 里发现。

新建与复制成功之后不再是三秒就消失的 toast,而是一条留在屏幕上的通知(`notification`,`duration: false`),写着这条站点现在缺什么,并把下一步做成按钮:**去编辑这一条**(挂 HTTPS 口却没证书时多一个**去签发证书**)。理由与 `components/ErrorList.tsx` 开头那条老规矩同一个:**toast 会自己消失,而要看的东西不该在你读完之前没了**。

## 页面范围

| 页面 | 内容 | 依赖接口 | 状态 |
| --- | --- | --- | --- |
| 概览 | 需要人看的事(入口文件坏了、正靠上一次能用的配置顶着;未生效的文件;快到期与待签发的证书;被摘除的后端)在最前,其后是运行时长/站点/监听口/缓存与后端健康、证书摘要 | `GET /status`、`GET /sites`、`GET /certs` | 已实现 |
| 站点列表 | 每行一个 `sites:` 条目:Host、监听口、路由数、后端、证书剩余、定义它的文件、启停开关;「新建站点」能选这一条拿什么回(后端 / 静态目录 / 先回 404)、location 的路径前缀、以及要不要一并挂到 HTTPS 监听口上;每行的**编辑**开一个**表单**弹窗改这一条(不离开列表),**配置**开一个弹窗**直接改那几行 YAML**,**复制**(照抄那一条,只换名字与 Host)与**删除**(确认框点名文件,并说清没有撤销)。手机上九列**全在**,表格在自己的框里左右滑(`scroll={{ x: "max-content" }}`):390 视口下页面宽度仍是 390,要划的是表格(1028 宽),不是页面 —— 页面一旦被撑开,弹窗是相对文档居中的,会被摆到屏幕外 | `GET /sites`、`GET/PUT /sites/{name}`、`DELETE /sites/{name}`、`PUT /sites/{name}/enabled`、`PUT /config` | 已实现 |
| 站点表单(列表里的「编辑」) | 字段与「新建站点」同一套:Host(`Select mode=tags`)、监听口多选加「同时挂 HTTPS」(TLS 口从 `/status` 认,勾一下把 TLS 口一并挂上;选项末尾那个「N 线程」是这个口现在有几个 worker 线程,**只读** —— 站点不能给自己要线程,要点名去监听口页)、多于一条 location 时给一个「改哪一条」下拉、路径前缀(框外的 `/` 白给)、这一条回什么(后端 / 静态目录 / 先回 404)。**站点名只读** —— 条目级接口要求正文里的 `name` 与路径上的名字一致,改名走「配置」。写回只重写**真的变了的行**(`siteForm.ts`:表单只拥有 `server_names`、`listen` 与被选中那条 location 的 `path`/`upstream`/`root`/`return`),`cache:`、`response_headers:`、注释、键顺序原样;校验、diff、412 两条出路、备注与「配置」同一套(`DiffPreview`)。两种条目表单用不了,弹窗里点名原因:单行 flow 写法(`- {name: …}`)没有行可替换,没有 `locations:` 的条目没有前缀可改 | `GET/PUT /sites/{name}`、`POST /check/site`、`GET /status` | 已实现 |
| 站点配置(列表里的「配置」) | 该条目在文件里的那几行,YAML 直接编辑;校验、diff 预览、写回;412 给两条出路;表单没有的键(`cache:`、`try_files`、`access:`、限速)与改名都在这里。内核 `SiteEditorCore` 只管正文那一块,校验 / diff / 412 / 备注 / 错误定位的口径与表单弹窗一致。启停开关只在列表那一行(整屏的「站点编辑」那一屏连同 `/ui/site/<名字>` 这条路由一起删了) | `GET/PUT /sites/{name}`、`POST /check/site` | 已实现 |
| 后端视图 | 每个后端的可用性、被动摘除的剩余冷却、失败计数;整组替换 `servers:`(摘除与恢复);「新建后端」写 `upstreams:`(带 `X-Orbweb-Stage`,写完黄条列出还没生效的那几个,并说要 正常重启);**协议**列显示这一组对后端讲什么(`h2 + h1(ALPN)` / 只有 h1),`h2: true` 但后端是明文的那种组合标黄并说明「ALPN 只在 TLS 上存在,这个键不改行为」;「改协议」只写 `upstreams.<name>.h2` 那一个布尔(热加载,不提 正常重启;与「编辑后端」是两条写路径,所以另开一个弹窗) | `GET /status`、`GET /sites`、`PUT /upstreams/{name}/servers`、`PUT /config` | 已实现 |
| 监听口 | `listen:` 段里定义的每一条一行:**在听的地址**与**文件里写的地址**并排(两者不一致就是这次改动没生效)、TLS 与它握的证书、**协议**(明文口是 `h1` —— 没有 ALPN 可谈,而 pingora 的 `h2c` 又没打开;TLS 口显示 ALPN 的实际结果,文件里写的与在听的不一致时标黄)、**线程**(这个口的 runtime **现在实际有**几个 worker 线程,取 `GET /status` 的 `threads` —— 摊法是后端 `Config::worker_shares` 的唯一真相,页面自己算就会在它改动时说谎;文件里点了名而数对不上就标黄)、挂着的站点数、状态(在听 / 只在文件里 / 地址没生效 / 线程数没生效 / 文件里删了);「新建监听口」带 `80端口(明文)`、`443端口(TLS)` 两个快捷项(名字里带端口,中文名可以用),TLS 口默认抄文件里已有 TLS 口的 `cert`/`key`,「线程数」留空就是**不写这一行**(去摊 `server.threads`);「改地址」只替换那一条的 `addr:` 一行;「改协议」只换那一条 `tls:` 块里的 `h2:`(没有就在块尾加一行),明文口这个按钮不出;「改线程」只写那一条的 `threads:`(开关关掉 = 把这一行删掉,回到摊预算;文件里没写就在 `addr:` 之后加一行)—— 为什么要点名:各口线程只服务自己那个口、不跨口漂移,`:80` 只做 `redirect_https` 却和 `:443` 平分预算等于让 443 少一半忙时。全部写入带 `X-Orbweb-Stage`(不带就是 409,一个字节都写不进去),写完提示正常重启后生效。没有空态:一条 `listen:` 都没有的进程起不来(`check` 直接说 `no \`listen\` endpoint defined`),所以表里最少有一行,「文件里删了」那一态就是它的替身 | `GET /status`、`GET/PUT /config`、`POST /check` | 已实现 |
| 配置说明 | 上半是 `docs/17-config-guide.md`(配置文件在哪、怎么改、改了要不要重启、值的写法),中间是 `conf/full-example.yaml` 完整实例(每字段一行注释,可下载),下半是把 `docs/03` 的字段表按小节归并成的字段表(键 / 类型 / 默认 / 取值 / 生效方式,取值那一列默认只给第一句);左侧目录可搜,点一条跳到那一行并高亮。页面里没有第二份说明:字都来自那三份文件 | `GET /docs/config`、`GET /docs/guide.md`、`GET /docs/config.md`、`GET /docs/config.example.yaml` | 已实现 |
| 证书页 | 已签发(到期、剩余、来源、强制续签)、`planned`(首次签发按钮)、`pending`(失败原因与下次重试) | `GET /certs`、`POST /certs/issue` | 已实现 |
| 配置页 | 入口文件原文编辑 + 校验 + diff 写回(带 `X-Orbweb-Stage: 1`:结构性那部分写进文件、点名是哪一项并说要 正常重启,不再回一句 409 就什么都不动)、应用磁盘上的改动、日志级别、清响应缓存;入口文件坏到来不及启动时,顶部挂一条「正用上一次能用的配置顶着」的警告 | `GET/PUT /config`、`POST /reload`、`GET/PUT /log/level`、`POST /cache/purge` | 已实现 |
| 日志页 | 访问/系统两种日志的实时流:种类切换(接口里那个 `kind=error` 在页面上叫**系统日志** —— 那条流装的是 info/warn/error 与慢请求行全部,不只错误)、**按等级筛**(阈值,只在看系统日志时出现:全部·DEBUG·INFO·WARN·ERROR;`kind=access` 时这个参数根本不发出去,后端也不拿它管访问日志的行)、按站点筛、跟随开关、重连、清空,断线补不上时说明丢了几行 | `GET /logs/stream` | 已实现 |
| 指标页 | QPS、P50/P99、错误率、缓存命中率四张图,加活跃请求/后端健康/缓存占用/限速拒绝四个当前值;窗口 5 分钟·15 分钟·1 小时、按站点筛、暂停采样 | 读 `/metrics` 快照([10-metrics.md](10-metrics.md)) | 已实现 |

## 表单与 YAML 的关系

真源是 YAML,不是表单。理由不变:配置字段多且还在增加,表单永远落后于 `config.rs`;更要紧的是 `docs/06-development.md` 的加字段流程不应该因为要加表单项而从六步变成八步。

现在落地的是这条规则的直接形态:**编辑器改的就是文件里的那几行**。

- `GET /sites/{name}` 返回文件里的那几行,`PUT /sites/{name}` 把正文**原样**写回去,只按文件的缩进整体平移(`src/edit.rs::site_text`)。所以在编辑器里加的注释、`server_names: [a.test]` 这种紧凑写法、键顺序,保存之后还在原地;只有你动过的那几行变。早先这里会把正文解析后重新序列化,一次保存把操作员写的注释抹掉,那等于让 UI 反过来惩罚用注释的人。
- 整份入口文件同理:`PUT /config` 写正文,`check` 不过就什么都不动。
- **唯一的表单控件是启停开关**,因为「把这个站点摘下来」是凌晨三点做的事,而为了它把整块从表单重生成一遍会顺手洗掉别人的注释。它走 `PUT /sites/{name}/enabled`,后端只改那一行的 `enabled:` 键(`edit::set_enabled`),没有这个键就写在 `name:` 下面。
- 表单与 YAML 双向(表单 schema 由配置模型元数据生成)未做。要做的字段应该先在后端有 `check` 的说明与默认值,再谈表单。

## 预览后应用

保存不直接生效:

1. 校验。站点编辑器发 `POST /check/site`(把这块拼回**运行中的那份配置**再校验,所以 `upstream:` 指不存在的后端会被抓住);配置页发 `POST /check`。这一步在「确认写回」的那一刻做,而不是指望用户先点一次「校验」—— 正文随时会被改,只有此刻这次对得上要写出去的内容。
2. 本地算 unified diff 展示(公共前后缀先切掉,中间行级 LCS,改动上下各留三行,其余收成 `… 省略 N 行 …`)。
3. 确认按钮发 `PUT` + `If-Match`。412 说明别人在这期间改过:页面停下来给「重新拉取(放弃我这份)」和「用我这份覆盖(`If-Match: *`)」两个按钮,不静默覆盖。
4. 返回体里 `unchanged: true` 就是什么都没写(文件里已经是这个内容),页面说「文件里已经是这个内容,没有改动」而不是报「已生效」。

校验没过时,每条错误前面有一个「第 N 行」:点一下编辑器滚到那一行、整行选上、行号槽把那一行标红(正文一改,标红就失效 —— 旧位置不再是那条错误的位置)。行号是**页面读出来的**,不是后端给的:后端给不出语义错误的行号(`Config` 是 serde 解析出来的结构,不保留 span,它知道「第 1 条 location 的 upstream 不存在」,不知道那行写在第几行)。`locateError.ts` 按错误是哪一类取依据:

| 错误 | 定位依据 |
| --- | --- |
| YAML 自己报的 | 句子里的 `at line N column M`。它是**相对被提交的那份文本**的:站点编辑器里就是正文的行,配置页里就是整份文件的行 —— 与行号槽同一个口径。两个数字取 `while scanning …` 那一个:「找不到冒号」的 N 是扫描器放弃的下一行,`while scanning a simple key` 的 N 才是写坏的那个键 |
| 语义错误带值或字段名 | 正文里第一个成词命中的行(`upstream: nosuch`),没有值命中就找第一个 `键:` 行(注释行不算) |
| 语义错误带序号,而值/键都不在正文里 | `location #1` → `locations:` 段里第 2 个 `- ` 那一行;`sites[2]` → 第 3 个条目的起始行(更深缩进的 `- ` 不算同级条目)。序号是兜底:`location #1` 里真正写坏的是它那条的 `upstream:` 那一行,值命中比条目开头更贴 |
| 只点名条目自己 | 条目开头那一行(`site \`x\`: needs \`server_names\`…` 说的就是这个条目) |
| 都对不上 | 没有按钮。指错行比不指更糟 |

按钮的 title 写清依据是哪一种 —— 按值找到的那一类可能命中第一处而不是唯一一处。`PUT` 失败时错误来自**整份文件**的校验,那个行号可能落在正文之外,越界就不认它,退回按内容找。

乐观锁的另一个入口是版本号来源:`GET /config`/`GET /sites/{name}` 的 `ETag` 给编辑器;启停开关用 `GET /status` 的 `version`(同一个计数器;这个数只在请求里用,页面上不显示,因为「第几版」对看页面的人没有意义 —— 盘上的文件才是真源),所以 `/status` 还没回来之前这些按钮是关着的 —— 发 `If-Match: "0"` 注定是一次 412。

「编辑后端」是整表快照,它那一个**在点「编辑后端」那一刻与表单一起取下**(那一行与版本号来自同一份 `/status`,之后 5s 轮询换了谁都不动这一对):配一个每次渲染现取的活版本,这条写路径上乐观锁永不触发 —— 别人在点开之后改过这个后端,写入照样带着最新版本号成功,把别人摘掉的那台悄悄写回去。

## 实时视图的数据来源

后端健康视图读 `GET /status`:每个 upstream 的后端、主动健康检查结论、`marked_down`、`passive_fails`、`passive_down_secs_left`。三种红法分开说,因为处置不同:被动摘除会自己回来(冷却 `passive.fail_timeout`),主动检查失败要么后端真挂了要么 `health_check` 配错了路径,只有 `passive_fails` 非零是还在观察。

手动摘除/恢复是**整组替换** `servers:`(`PUT /upstreams/{name}/servers`),写的是定义这个 upstream 的文件,所以摘掉的那台重启之后还是摘着 —— 它不是熔断器,`passive:` 才是自动的那一套。页面上这句话写在弹窗里。

刷新用轮询,不用 WebSocket:健康状态变化本身以 `health_check.interval` 为尺度,推流不会更快,反而要多维护一路连接。`["status"]` 只有一个 query key,顶栏与概览/后端页共用一次往返;标签页切走停止轮询(`hooks/useHiddenTab.ts`)。还没开始读的查询(`enabled: false`,即还没登录)显示「还没开始读」而不是一段永远转不完的骨架屏。

日志页是唯一的例外,它读 `GET /logs/stream`(SSE),因为「刚写了哪一行」这件事轮询答不好:要么每秒问一次(99% 的往返是空的),要么等得比 tail 久。三处决定写在 `hooks/useLogStream.ts`:

- **不用 `EventSource`**:会话 cookie 它也会带,但重连节奏、`Last-Event-ID` 从第几行续、401 时把会话清掉这三件事它都不交出来。把密码挪进 URL 倒是能用别的写法跑,但那样它会出现在访问日志、代理日志和浏览器历史里。所以用 `fetch` 自己读流(`parseFrame`/`splitFrames` 有单测:帧解析最容易犯的错是悄悄吞掉一行)。
- **切走标签页就断开,回来带 `Last-Event-ID` 续上**,而不是继续读一个没人看的流。后台那段时间只要还在环形缓冲里就一行不丢;真被挤掉了,后端发 `gap` 事件,页面说明丢了几行、去文件里看,而不是给一段少了几行却假装连续的列表。
- **等级筛在后端做**:选 `warn` 就是把 `?level=warn` 发下去,由服务端在环形缓冲里筛,`tail=200` 因此是「200 行 WARN 以上」而不是「最新 200 行里剩几行算几行」。换等级与换种类一样重开这条流、清零游标;`hello` 回一行生效的 `level`,页面上看到的就是服务端在用的。
- **贴在底部才跟着新行走**:用户翻上去之后把滚动条还给他,新来的行数进「跳到最新(+N)」。

## 认证

- 只有一条路:登录(语义见 [07-admin-api.md](07-admin-api.md) 的「会话与 CSRF」)。账号名由配置定(`server.admin.account`,默认 `orbweb`,见 [07-admin-api.md](07-admin-api.md)),登录屏上只有一个密码框、没有账号框(登录不要账号名),登录后顶栏显示的就是 `/whoami` 报的那个名字,**它是只读的**:改名 = 改配置里那一行再重启,与改密码同一件事(页面上改不了配置,`server.admin` 是结构性键),`POST /login` 换成本进程的会话 cookie,页面从此不留凭据(`orbweb_session` 是 `HttpOnly` 的,脚本读不到,sessionStorage 里也没有第二个地方存着它)。`Authorization: Bearer <密码>` 服务端照样认,但那是 curl 与脚本的用法,页面自己不产生它。
- 打开页面先问一次 `GET /whoami`,**它就是那道门**:认出来了才渲染菜单和当前这一页,认不出来整屏就是登录页 —— 所以「没权限时进不去别的页面」不是每页各判一次,而是 `router/BasicLayout.tsx` 一处的事。`via` 说这次是 cookie 还是 header 说服的中间件,`session` 才有「退出」可点。登录成功之后当前那个 URL 就是原本想去的那一页(直敲 `/ui/sites` 被拦下,输完密码就落在站点页)。
- 写请求的 `X-CSRF-Token` 由 `api/http.ts` 的请求拦截统一补(值取自可读的 `orbweb_csrf` cookie),所以没有哪个组件需要知道 CSRF 存在;带 `Authorization` 的调用不补,那条路不受 CSRF 管辖。
- 顶栏的「退出」走 `POST /logout`:关标签不等于登出 —— 别人在这台机器上还能拿那个 cookie 用到 24 小时到期,撤销才是明确的动作。
- 会话只活在这个进程里:重启之后页面会重新要一次密码。这是会话不落盘的直接后果,不是 bug —— 密码要么就是配置里那一行,要么是本次进程随机生成的,两样都与会话无关(见 [07-admin-api.md](07-admin-api.md))。
- 没有角色这回事:能登录就等于能写,所以页面上没有「只读凭据」那一套收起写按钮的分支。
- 只有一个管理账号,共用密码时审计不能证明具体个人身份;`X-Orbweb-Actor` 仅是自报备注,不是已认证主体。

## 静态资源内嵌的取舍

| 项 | 内嵌(`include_dir`) | 独立 SPA 部署 |
| --- | --- | --- |
| 部署 | 单文件,和「不装 nginx 也能改配置」的目标一致 | 要再起一个静态站点或第二个 listener |
| 体积 | 二进制 +1~3 MB | 不变 |
| 构建 | `cargo build` 前要先有前端产物;缺 `dist/` 时用一个空目录占位,让没有前端的开发环境照样能编译 | 与 cargo 无关 |
| 运行时路径 | 无外部路径依赖,升级即换 UI | `root` 配错就白屏 |
| 故障域 | UI 与代理同进程,UI 的 bug 可能拖慢代理 | 隔离 |

选了内嵌。独立部署唯一的收益是故障隔离,但代价是配置里出现自指:管理页面自己需要一个站点配置,而这个配置写坏时你得先找到另一个能改文件的地方。

## 开发

```bash
cd web && pnpm install && pnpm dev     # 页面开发;API 按白名单代理到 admin 监听口
cd web && pnpm build                   # 产出 web/dist
cargo build                            # 产物编进二进制;改过 dist 会自动重编
cargo test                             # 含 ui.rs 对资源的解析测试
```

`pnpm dev` 的页面在 `/ui/` 下,接口仍挂在根路径,所以 `web/vite.config.ts` 里有一份**根路径名单**(`API_PATHS`)按前缀代理到 admin 监听口:orbweb 不发 CORS 头,开发期必须同源。`src/admin.rs` 每加一条根路径接口,这里就得同步一个名字;名单漏一个不会报错,那个接口只会在开发期拿到 vite 的 404(线上页面与接口同一个进程同一个口,不经这个代理),所以这类错只在 `pnpm dev` 里暴露。

`web/vite.config.ts` 的 `base` 与 `web/src/router/index.tsx` 的 `basename` 都是 `/ui`,两处必须一致。开发期代理不能整段转发 `/ui`,否则页面自己被代理走。

## 验收标准

- 浏览器完成「新建站点 → 填名字/Host/监听口(HTTPS 口标出来了,勾一下一并挂上)/路径前缀/回什么 → 看到要写进文件的几行 → 校验并创建 → 立刻出现在列表里」,不发信号不重启。静态目录那一支写出来是 `root:`(默认 `index` 就是 `index.html`,所以不写第二行),HTTPS 那一支要求 `/status` 报的那个口真的是 TLS 口 —— 不靠监听口的名字猜。已验。
- 站点列表点「复制」→ 看到那一条**原文的复印件**(条目里夹着的注释、`cache:`、`response_headers:` 都跟着过来,只换名字;Host 填了才换)→ 校验并创建副本 → 文件里是纯新增的 13 行、`curl -H 'Host: app2.demo.local' :18080/` 命中后端、原来那条一个字不动。Host 不改时弹窗先警告「Host 和原站点一样 / 副本接不到流量:同一个监听口上,先定义的那条站点说话」。已验(浏览器实走,含「填好的 Host 等一轮 5 秒轮询还在」)。
- 点「删除」→ 确认框点名定义它的那个文件并写「没有撤销 —— 上一次能用的配置只在启动失败时才用」→ 删掉 → 文件与提交前**逐字节相同**(建了又删,`git diff` 空)、那个 Host 的请求变 404、列表少一行、toast 是 `已删掉站点「x」,改动在 <文件>`;只剩一个站点时确认框里多一句「这是文件里最后一个站点:orbweb 至少要有一个站点,所以这一条删不掉」,并且「删掉」按钮点不动。已验(浏览器实走)。
- 后端页新建后端后,文件已写入但后端尚未生效,`GET /sites` 将其列在 `pending_upstreams`;正常重启后才会生效。
- 监听口页可新增监听口并写入配置;结构性变更需要正常重启才能生效,预留停机窗口。
- 「配置」弹窗里把第 8 行的 `upstream: echo` 改成 `upstream: nosuch` → 保存 → 确认写回 → 错误列表里那条前面是「第 8 行」(不是 `location #1` 的条目开头),点它 → 那一行整行选中、焦点回到编辑器、行号 8 变红加粗(`rgb(190,48,62)`,隔壁第 7 行还是灰的);悬停按钮写着 `按错误里点名的值找到,可能是第一次出现的那一处`;改一个字,标红自己失效。把冒号删掉 → 那条语法错指的是写坏的键那一行(`while scanning a simple key at line 8 column 9`),不是扫描器放弃的第 9 行。「放弃修改」把错误列表与红框一起撤掉 —— 它们说的是刚被丢掉的那份草稿。配置页同理:整份文件里插一个重复的 `server_names` → `sites[2]: duplicate field ... at line 91 column 5` → 按钮「第 91 行」,点它选中 `  - name: "demo-shop"` 并滚过去(scrollTop 60)。已验(浏览器实走)。
- 列表里的「配置」弹窗里加一行注释再保存,`git diff` 只有 `+    # 配置弹窗实测` 一行;同一条目里别人写的注释与紧凑写法(`server_names: ["shop.demo.local"]`)原样保留。已验(浏览器实走)。
- 站点列表点「编辑」→ 弹窗标题 `编辑站点「preview-static」`,顶上写着 `表单改的是 tmp/ui-preview.yaml 里 preview-static 的这几行:注释、\`cache:\`、键顺序原样留着,校验通过才写,写完立刻生效、不用重启`,下面一句 `改名、\`cache:\`、\`try_files\`、\`access:\`、限速这些表单里没有的东西,用「配置」直接改那几行 YAML`。表单是从文件里读出来的:站点名 `preview-static` 灰着(路标写着改名请用「配置」)、Host 里是 `demo.local`、监听口是 `18080端口` + `18443端口 · HTTPS`、「同时挂 HTTPS」自己勾上、前缀框空着(框外白给一个 `/` = 整站)、「这一条回什么」停在「静态目录」、目录框里是 `../conf/conf.d/htdocs`。加一个 Host `www.demo.local` → 底部按钮变成 `丢弃并关闭 / 保存…`、正文出现「将写回这几行(整条 preview-static,点「保存…」看逐行对比)」→ 保存… → diff 标题 `将写回的改动(+1 / −1)` → 备注填 `表单编辑实测` → 确认写回 → `git diff` 只有 `-    server_names: [demo.local]` / `+    server_names: ["demo.local", "www.demo.local"]`,条目上面那句中文注释与 `listen:`、`index:`、`gzip:` 一个字没动;服务端那一行是 `admin PUT /sites/preview-static: configuration 2 applied by \`orbweb\` note="表单编辑实测"`;写完表单按文件重填、按钮回到 `关闭 / 没有改动`(后者点不动)。已验(浏览器实走)。
- 两条 location 的站点(`preview-app`)表单多出一格「改哪一条 location」,选项是 `第 1 条 /down(转发给 down)`、`第 2 条 /(转发给 echo)`,extra 写「这一条站点在文件里有 2 条 location;表单一次只改选中的那条,其余原样」。选第 2 条 → 前缀与「回什么」跟着换成那一条;把「回什么」改成静态目录、填 `../conf/conf.d/htdocs` → 预览里第二条的 `upstream: echo` 换成 `root: "../conf/conf.d/htdocs"`,紧跟其后的 `cache:`(连里面那句中文注释)与 `response_headers:` 原样,第一条 `/down` 一个字不动 → 确认写回 → diff `+1 / −1`,`git diff` 只有那一行。已验(浏览器实走)。
- 表单弹窗点「确认写回」之前,用 curl 从另一头把同一条站点写一次(版本 1 → 2)→ 页面给 `有人在你读之后改过这份配置` 与后端原句 `this write needs \`If-Match\` with the current version (now 2); GET /config first, or send \`If-Match: *\` to overwrite regardless`,两条出路都在:`重新拉取(放弃我这份)` / `用我这份覆盖`。点前者 → diff 关掉、表单按文件重填(刚敲进去的那个 Host 没了)、按钮回到 `没有改动`。与「配置」弹窗同一份 `DiffPreview`,所以句子与出路逐字相同。已验(浏览器实走)。
- `/ui/site/<名字>` 这条路由删了:直链它落到 404 那一屏,正文 `这个地址在 orbweb 管理页面里没有对应的视图。`,下面那份地址清单是从 `router/meta.ts` 现取的 —— `/overview(概览)、/sites(站点)、/upstreams(后端)、/listeners(监听口)、/certs(证书)、/config(配置)、/logs(日志) 与 /metrics(指标)`,按钮写 `回概览`(它去的就是 `HOME_PATH`;以前写「回站点列表」而指的是概览)。已验(浏览器实走)。
- 手机上(390×844、360×800、320×568 各一遍)站点页 `documentElement.scrollWidth` 与视口同宽(390 / 360 / 320),九列全在:表格 1028 宽,`.ant-table-content` 是 `overflow-x: auto` 的那个框(可视 340),手指往左划实测把它从 0 推到 225(划多少走多少),划到底 `启用` 开关与 编辑/配置/复制/删除 都进到可视区并点得动 —— 点「编辑」开表单弹窗:弹窗 374 宽、左右各留 8,页面宽度仍是 390,字段一格一行排下来(监听口 / 同时挂 HTTPS / 改哪一条 location / 路径前缀 / 这一条回什么 / 后端 / 备注 / 先校验一次),`.ant-modal-wrap` 是 `overflow-y: auto` 的那个框(可视 844、内容 1377、要划 533),划到底 `关闭` 与 `没有改动` 完整进屏、点得到。768 视口下表格还要划 310,1440 下 `需要滑` 是 0(没有滚动条,列自己铺满)。已验(浏览器实走)。
- 新建站点(名字 `form-check`、Host `check.demo.local`、只挂 `18080端口`、先回 404)→ 屏幕上留着 `已新建站点「form-check」` + `在 18080端口 上,现在就能用。` + 按钮 `去编辑这一条` → 点它 → 通知自己让路(可见的通知数从 1 变 0),开的是**表单**弹窗:标题 `编辑站点「form-check」`、站点名框里是 `form-check`(灰的)、Host / 监听口 / 「先回 404」都按文件里那一块填好。回列表删掉它 → `已删掉站点「form-check」,改动在 tmp/ui-preview.yaml`,行数回到 3。已验(浏览器实走)。
- 手机上八个页面逐个走一遍(390×844,`isMobile`/`hasTouch`):`documentElement.scrollWidth` 全是 **390**,没有一处「比屏幕宽却被 `overflow: hidden` 裁掉」的元素。表格该滑的都能滑:站点 688、证书 625、监听口 497、后端 199(`.ant-table-content` 可视 340、`overflow-x: auto`),概览 0(本来就放得下)。后端页那个 `127.0.0.1:18090` 不再被折成两行(元素高 20 = 一行行高 19)—— 表格不再被挤扁之后它自己就直了。回到 1440:四个表格页「需要滑」全是 0,没有多出滚动条。指标页两处卡片头的长说明改成 `wrap` 之后不再被裁。已验(浏览器实走)。
- 两个人同时打开同一站点,后保存者看到 412 说明与「重新拉取 / 明确覆盖」,谁的改动都不丢。已验。
- 「编辑后端」弹窗打开之后,从另一头 `PUT /upstreams/app-b/servers` 写一次(版本 1 → 2),再点弹窗里的「写回文件」→ 弹窗里是 `没有写回` + 后端原句 `this write needs \`If-Match\` with the current version (now 2); GET /config first, or send \`If-Match: *\` to overwrite regardless`,那次 `PUT /upstreams/app-a/servers` 是 412;关掉重开(版本号跟着表单一起是新读的那一份)再写 → 200 与 toast `「app-a」现在有 2 个后端`。已验(浏览器实走)。
- 启停开关只改 `enabled:` 那一行;文件里本来就是这个值时页面说「文件里已经是这个内容,没有改动」。已验。
- 未登录:只有登录屏,菜单零项;直敲 `/ui/sites`、`/ui/config` 也一样;密码错 → 屏上原样显示服务端那句 `that is not the admin password`;登录成功落在被拦下的那个 URL;刷新仍在(会话 cookie);「退出」之后又只剩登录屏。已验(浏览器实走)。
- 未鉴权访问任何接口(读也一样)回 401 —— 服务端行为,见 [07-admin-api.md](07-admin-api.md) 的验收。
- 后端摘掉一台后在 `health_check.interval` 内变红并给出原因;冷却剩余时间显示出来。已验(主动检查失败那一类)。
- 日志页:浏览器里看到「先给尾巴 → 新写的行自己出现 → 关掉跟随再打开,断线期间那几百行补回来并说明丢了 103 行 → 翻到顶部时新行不抢滚动条 → 清空之后只来新行」。已验。
- 指标页:浏览器里看到「曲线随流量走 → 悬停读出那一刻的 QPS 与延迟 → 切到 5 分钟窗口 → 按站点筛 → 暂停之后曲线停住、再点接着走」。已验(本地实例打 127/s 流量,P50 1.00ms / P99 1.99ms / 4xx 12% / 命中率 100%,与 `/metrics` 文本对得上)。
- 窄屏(390×844,`isMobile`/`hasTouch`):没有 `.ant-layout-sider`,抽屉没开时它**根本不在 DOM** 里;汉堡 `aria-expanded=false`;面包屑与「运行 N/3 站点」不显示,顶栏只剩账号标签;页面无横向溢出(内容宽 366)。点开抽屉:面板 250px、`role=dialog` 的 `aria-labelledby` 指着侧栏那个品牌、7 个菜单项、遮罩 `rgba(0,0,0,0.2)` 点一下就关、点「后端」换页的同时抽屉自己关掉、触屏没有留在原地的 tooltip。1440 宽:侧栏 250px,折叠后 74px 且品牌只剩「o」;860 宽:没有侧栏,但面包屑与标签还在。顶栏 computed `position: sticky`。已验(浏览器实走)。
- 开关点下去先弹确认:文案是 `改的是定义它的那个文件里的 \`enabled:\` 那一行:tmp/ui-preview.yaml;立刻生效,不用重启。` 停用那一支多一句「原来由它接的 Host 会落到别的站点上,没人认领就吃 404」,启用那一支没有;确认之前 `aria-checked` 还是原值。点「先不动」→ 开关与文件都原样;点「停用」→ 文件里那一行变 `enabled: false`、toast `「demo-shop」已停用`;再点一次「启用」→ 文件回到 `enabled: true`,走完一圈 `git diff` 是空的。已验(浏览器实走,列表与编辑器两处同一个组件行为)。
- 「为什么改」:站点编辑器里加一行注释 → 保存 → diff 上面那行填 `实测:浏览器里写一句为什么` → 确认写回 → 文件里**只多那一行注释**(`git diff` 就一行,配置里没有 `note:` 这个东西),而服务端那一行是 `admin PUT /sites/demo-shop: configuration 2 applied by \`orbweb\` note="实测:浏览器里写一句为什么"` —— 原句一个字没动,备注挂在末尾。`PUT /account` 那四个不进审计的写端点同样挂得上(`admin: account renamed from \`note-bot\` to \`orbweb\` over the Admin API note="把后台名字还回 orbweb"`)。curl 侧的口径由 `tmp/m3_check.sh` 钉住:中文按原样进审计行的 `note` 键、备注里的 `%0A` 变成空格所以一次变更仍只多一行、不带这个头时那一行里没有 `note` 键、250 字截到 200 字、被拒的写带着备注回 `422` 且日志行尾照样有备注。已验(浏览器实走 + 集成 354 项)。
- 复制站点 → 换 Host → 校验并创建副本 → 屏幕上留着一条 `已复制出站点「preview-copy-test」`,正文 `Host 换过了,现在就能用它打到这个副本。`,点「去编辑这一条」直接落在 `/ui/site/preview-copy-test`;Host 不改时校验先挡下(`server name \`shop.demo.local\` is claimed by both …`),弹窗里那句警告也在。已验(浏览器实走)。
