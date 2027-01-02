# 功能语义

本文给出已实现功能的确切行为:匹配规则、状态码、响应头、日志字段。配置字段的类型与默认值见 [03-config-reference.md](03-config-reference.md),请求阶段的整体顺序见 [02-architecture.md](02-architecture.md)。凡「未实现」都指当前代码里没有,不是「配了不生效」。

## 域名分配:兜底在这一步就定死,之后不变

「归谁」只被决定一次。`request_filter`(`src/proxy.rs:619`)里 `:702` 按 host 选站点(`SiteTable::find_match`,exact→wildcard→regex→`*`→`default`,表按**监听口**各建一张),`:752` 把 `ctx.site` 落定 —— **全仓仅此一处赋值**,访问行的 `site=`(`:1745`)读的就是它。整条链路的形状(URI 归一化 → 站点 → `redirect_https` → location → 限速 → basic_auth → acl → 静态/反代 → 访问行)见 [02-architecture.md](02-architecture.md) 的流程图,这里只钉四条事实:

- **兜底是这一步的结果,不是路径或状态码的退路**。命中站点之后,后面任何一步失败都不回头重选:每个站点自带根 location(`router.rs:773`),`match_location` 不会空手而回;全仓没有 `error_page` / `intercept_errors`(命中 0 行),上游回的 4xx/5xx 原样透传。所以已配置的域名,它对应的服务回 `404` 也好回 `500` 也好,访问行仍然是 `site=<那个站点>`,并带 `upstream=` / `backend=`。路径要到 `:781` 才第一次被看,与归属无关。
- **站点之前那三步答的请求根本没有站点** —— 头块字节 `:631`、头字段个数 `:647`、ACME challenge `:664`(challenge 走在站点之前,所以不会被任何站点的 429/401/301/404 挡掉)。它们的访问行是 `site=- location=-` 且落全局 `access.log`(见「访问日志」)。这不是「落到了兜底」,是**还没走到分配那一步**。
- **没配兜底站点时不存在 catchall**:`find_match` 返回 `None` → 边缘直接 `404`(`:743`),`site=-`,正文点名客户端送的那个串(`no site serves host=…`)。
- **兜底只有一个介入入口,就是「这个名字在本口没人配」**:`SiteTable::find_match`(`src/router.rs:358`)按 exact → wildcard → regex → 名字 `*` → `default_site` 走,前三类算「名字自己命中」,只有后两条算「兜底接走」;这个区分存进请求上下文,访问行的 `hostmatch=name|catchall|-` 写的就是它(上面那条「不回头重选」是它的另一面)。以后要加「404 再给一次机会」这类二次兜底,得先越过这一格 —— 别加。
- **只有「按 host 选不中」这一种落法**,`server.unknown_host_action` 就是为它准备的三档答法(取值与校验见 [03-config-reference.md](03-config-reference.md)):
  | 档 | 谁答 | 访问行 |
  | --- | --- | --- |
  | `default_site`(默认) | 本口的兜底站点;本口没配兜底就边缘回 404 | `site=<兜底站点> hostmatch=catchall` / `site=- hostmatch=-` |
  | `reject` | 边缘直接 404,正文 `no site serves host=<客户端送的名字>` | `site=- hostmatch=- upstream=-` |
  | `redirect_https` | 这个名字在**别的监听口**上被认领且那些口**全是 TLS** → 边缘 `301 https://$host$request_uri`;否则退回 `default_site` | `site=- hostmatch=-`(301)/ `site=<兜底站点> hostmatch=catchall` |

  判据是**按提问的监听口**算的:同一个名字在 `:80` 与 `:443` 都服务时,对 `:80` 它是「别处也服务」(不重定向,否则绕圈),对 `:443` 它是「按名字命中」(根本不走这一档)。正则 `server_names` 也算认领。请求本来就在 TLS 上时永不重定向。

## 虚拟主机匹配

Host 取值顺序:`Host` 请求头 → 请求 URI 的 authority(H2 的 `:authority`)→ 空字符串。空字符串仍然走一遍匹配,通常落到兜底站点。

归一化(`router.rs::normalize_host`)按这个顺序做四件事:`trim` → 去端口(`[::1]:8443` 取方括号内的部分;`host:port` 只在冒号后全是数字时才截断,所以 `host:https` 原样保留)→ 转小写 → 去掉结尾的一个 `.`。`API.Example.com:8443` → `api.example.com`。**端口不参与匹配**,同一 Host 在 80 与 443 两个 listener 上命中同名站点(但每个 listener 有自己的路由表,见下)。

匹配按四类依次尝试,第一个命中即返回:

| 顺序 | `server_names` 写法 | 编译成 | 判定 |
| --- | --- | --- | --- |
| 1 | `api.example.com` | 精确名(已归一化) | 哈希表精确查 |
| 2 | `*.example.com` | 后缀 `.example.com` | `host.ends_with(后缀)` 且 `host.len() > 后缀.len()` |
| 3 | `~^api\.` | 正则,强制 `case_insensitive` | `is_match(归一化后的 host)` |
| 4 | `*` | 字面量精确名 | 前三类都没中时,再查一次精确表里的 `*` |
| 5 | `default_site: true` | 兜底站点 | 前四类与 `*` 都没中时用 |

可验证的推论:

- `example.com` **不**匹配 `*.example.com`(长度必须严格大于后缀),`notexample.com` 也不匹配(缺那个点)。
- `sub.example.com` 与 `a.b.example.com` 都匹配 `*.example.com`。
- 多个通配同时命中时后缀更长者胜(建表时按后缀长度降序排),`*.api.example.com` 压过 `*.example.com`。
- 正则站点按声明顺序取第一个匹配,与站点在 YAML 里的先后一致。
- 写了 `~^API\.` 这样带大写的正则也能命中:编译时强制忽略大小写,而待匹配的 host 已经是小写。
- 五类都没中 → **404**(pingora 预生成的错误应答,空 body),不是重定向、也不是默认页。
- 同一 listener 上两个站点声明同一个名字(精确名、通配、`~正则` 三种键各自比较)→ `check` 报 `server name ... is claimed by both A and B`;同一站点写两遍同一个名字不算冲突。
- 站点必须 `listen` 至少一个 listener,且只有绑到该 listener 的站点进入该 listener 的表:站点绑 `web` 就不可能从 `web443` 命中。

## location 优先级

匹配对象是**归一化之后的请求路径**,不含 query。`staticfile::normalize_path` 在查站点之前跑一次,做的是 nginx 在 find-config 之前那一步:percent-decode → 合并重复斜杠(`merge_slashes` 默认开)→ 解 `.`/`..`(`..` 到根就不动)→ 按 URI 规则重新转义写回请求。之后 location 匹配、静态文件映射、`rewrite` 目标、转发给后端的请求行与访问日志读的都是这一份,所以 `//admin/x`、`/%2fadmin/x`、`/x/../admin/x`、`/./admin/x` 全都落在 `/admin/` 那条 location 上,它身上的守卫绕不过去;而 `/admin//` 结尾的那个斜杠会保留下来,因为它决定的是重定向、目录首页还是普通文件。原始拼写不因此丢掉:归一化真的改过路径时,访问行额外补一格 `raw_target=`(见下面的日志格式)。已经长成这个样子的请求(绝大多数)原样不动,不付解码与重新分配的代价;解码出来不是合法 UTF-8 的字节按 `%XX` 写回,所以一个乱码前缀也保不住它的重复斜杠。

编码变体不绕过守卫的另一半原因是两边共用 `staticfile::decode_path`:`/%61dmin/secret.txt` 与 `/admin/…` 是同一条路径。`$uri` 仍是「解码后的路径再转义」(`proxy.rs::routing_path`),转义集合含 `%`,所以 `/a%25b` 走完一圈还叫同一个名字。

优先级(`router.rs::Site::match_location`),高到低:

| 优先级 | `match` | 判定 | 冲突时 |
| --- | --- | --- | --- |
| 1 | `exact` | `loc.path == path` 全等 | 声明靠前的那个生效(扫描中一命中就返回) |
| 2 | `prefix_stop` | 命中的**最长**前缀,且该 location 是 `prefix_stop` | 同长度时声明靠前者生效(长度比较是严格大于) |
| 3 | `regex` | 按声明顺序第一个 `is_match(path)` | 声明靠前者生效 |
| 4 | `prefix` | 最长的普通前缀 | 同长度时声明靠前者生效 |

没有任何 location 命中 → 404。

匹配跑在热加载时编译好的前缀树上(`router.rs::RouteTree`):一条请求走一遍路径的字节就把四档一起判完,代价与 location 条数无关;`regex` 那一档仍然按声明顺序逐条试(nginx 也一样),只是每条先被它「不带上这段就不可能匹配」的字面前缀挡一下(`^/v[0-9]+/` 要求路径以 `/v` 开头),字面前缀挂在同一棵树上,所以没带上那段的路径根本不会去跑那条正则。判定结果与逐条扫描完全一致(等价性由 `router.rs` 的 `the_route_tree_agrees_with_the_precedence_it_replaced` 钉住)。

`prefix_stop` 是 nginx `^~` 的等价物,但写成显式的 `match: prefix_stop` 而不是塞进 `path` 前缀,理由有两个:`path` 保持成真实路径,不必规定「`^~` 和 `=` 是魔法前缀、想匹配以它们开头的路径得转义」;正则也直接写正则,不用先去掉 `~`。代价是配置比 nginx 长一行。取舍记录在 [02-architecture.md](02-architecture.md) 的已知取舍。

可验证的表述:

- `match: prefix_stop` 的 `/assets/` 压过后面的 `match: regex` 的 `\.css$`;把 `prefix_stop` 换成 `prefix`,同一个请求就改由正则接住。
- 最长前缀优先与声明顺序无关:`/a/`(prefix)写在 `/ab/` 之前,`/ab/x` 仍命中 `/ab/`。
- `exact` 与最长前缀同时命中时 `exact` 赢,即使它写在最后。

## 负载均衡

`upstreams.<name>.algorithm` 有四个取值:

| 取值 | 实现 | 权重 |
| --- | --- | --- |
| `round_robin`(默认) | pingora `RoundRobin`(内部是加权实现) | 生效 |
| `random` | pingora `Random`(同样加权) | 生效 |
| `ip_hash` | pingora `Consistent`(ketama 环) | 按 ketama 的虚拟点分布 |
| `least_conn` | 本仓库自己实现(pingora 0.9 的 selection 模块里它还是个 `// TODO`) | 作为除数 |

**没有 `weighted` 这个取值**:权重来自 `servers` 里的 `{addr, weight}`(`weight` 默认 1,合法范围 1..=1000),`round_robin` 与 `random` 都按它分配。

`least_conn` 排的是**在途请求数 ÷ 权重**:一条请求在后端被选中的那一刻计入(连接还没建就计,一个要 500ms 才答应的后端正是该绕开的那个),请求结束(含重试换后端)由 guard 的 `Drop` 归还。计数表每个 upstream 一份,挂在 pool 上而不是挂在 balancer 上 —— reload 会重建 balancer,一张清零的负载图会把整批请求指向新轮换恰好起手的那条后端。并列时按选择键轮转,所以全空闲的池子也不会钉死在一条上。`GET /status` 的每个后端带 `inflight`,配置页面同一列显示,所以「它为什么这么挑」是能对着看出来的。

选择键(`select_key`):

- `ip_hash`:客户端地址(IPv4-mapped 已还原成 IPv4),第 16 字节掺入尝试次数。
- 其它算法:进程内自增计数器,所以每个请求的键都不同。
- 尝试次数参与键是刻意的:ketama 的迭代从 `hash(key)` 重新开始,键不变就会把重试还给刚失败的那个后端。

候选过滤:一次选择只在「主动健康 且 未被被动标记 down」的后端里挑,最多迭代 `池大小 × 4`(至少 8)次,内部去重,所以一趟就能走完整个池。

**全部后端都被排除时**不是直接回 502:改用不过滤的选择(`select_any`)挑一个把请求真发出去,客户端拿到真实的上游错误(连接被拒 → 502,连接超时 → 504),与 nginx 的 "all servers down" 兜底一致。此时 `fallback` 标记置位,**该请求不再重试**(`fail_to_connect` 里 `!ctx.fallback`),否则每个请求都要把同一个连接超时重跑一遍。池里一个后端都没有(理论上只在池构建失败时出现)→ 502。

单后端池没有 failover 对象:`backend_count() > 1` 是 `next_upstream.statuses` 生效的前提之一。

## 主动健康检查

`health_check` 整块缺省 = 没有主动检查(只有被动标记),`check` 会警告 `no active health check, only passive connect-failure marking`。给出该块时 `enabled` 默认 `true`。

| 字段 | 默认 | 语义 |
| --- | --- | --- |
| `type` | `tcp` | `tcp`:能连上(可选 TLS 握手成功)即健康;`http`:`GET path` 拿到响应即健康 |
| `path` | `/` | HTTP 探测的请求目标,必须以 `/` 开头且能作为请求目标解析 |
| `host` | `sni`,再退到第一个后端的主机名(去端口) | HTTP 探测的 `Host` 头;TLS 时同时作为 SNI |
| `interval` | `10s` | 探测周期(下限 100ms),映射到 `health_check_frequency` |
| `fall` | `2` | 连续失败多少次后摘除 |
| `rise` | `1` | 连续成功多少次后恢复 |
| `tls` / `sni` | `false` / 无 | 探测是否走 TLS、用哪个 SNI;`tls: true` 的 tcp 探测不给 `sni` 会有告警 |
| `port` | 无(用后端自身端口) | 探测端口,1..=65535 |

细节:

- HTTP 探测带 `Host: <host>` 与 `User-Agent: orbweb/<版本>`,并复用连接。
- 探测的证书校验跟随 `upstream.verify_cert`。后端用自签证书且 `verify_cert: false` 时,探测也不校验;否则每次探测都 TLS 失败,后端被永久钉在 unhealthy。
- 探测的连接超时用 `connect_timeout`,读超时用 `read_timeout`(HTTP 探测缺省 5s)。
- 即使没有主动检查,每个 upstream 仍注册一个后台服务:它的第一次运行才完成后端集合的填充,不注册池就是空的。
- 摘除只影响 `select` 的过滤,不影响「全死兜底」的候选集合。摘除与恢复都只由连续计数决定,单次抖动不改变状态。

## 被动健康检查与重试

`passive` 默认开启:`fall: 3`、`fail_timeout: 10s`。

| 事件 | 效果 |
| --- | --- |
| 连接上游失败(`fail_to_connect`) | 该后端失败计数 +1 |
| 响应状态命中 `next_upstream.statuses` | 同样计一次失败(nginx 把它算进 `max_fails`) |
| 收到任何响应头 | 清空该后端的计数与冷却期 |
| 计数达到 `fall` | 置 `down_until = now + fail_timeout`,并 `warn` 一条 `backend ... marked down for ... after N connect failures`;计数归零 |
| 冷却期到点 | 自动重新可选,不需要先成功一次 |

`fall` 至少 1(配 0 是配置错误)。被动与主动互相独立:任一判它 down,`select` 就不选它。

`next_upstream.statuses`:上游返回该状态时**丢弃这个响应换一个后端**,客户端只可能看到最后一次尝试的结果(`response_filter` 在响应头刷给客户端之前运行)。生效条件全部满足才换:`statuses` 含该状态、`ctx.attempts <= upstream.retries`、池里多于一个后端、本次不是「全死兜底」挑中的后端。

`retries`(默认 2,0..=10)是每-upstream 的重试预算;`server.max_retries`(默认 3)是 pingora 层的总上限,两者取更严的一侧。`next_upstream.statuses` 非空而 `retries: 0` 时 `check` 警告「has no effect」。

非幂等方法(`POST`/`PATCH`)默认不重试;`next_upstream.non_idempotent: true` 才重试。唯一例外:**请求体缓冲已被截断**时永不重试,否则第二个后端会收到残缺的 body。请求已经发出后才失败(`error_while_proxy`)时,是否复用下游连接由 `client_reused` 决定;`fail_to_proxy` 之后一律不复用下游连接。

## 熔断(`circuit`)

`passive:` 管的是**一台后端**;`circuit:` 管的是**一整组**。后端全 down 的时候,被动那一层会让每条请求都把整组试一遍才回 502 —— 客户端等满超时,后端还在挨打。熔断的用处是「已经知道这一组在失败,就别再联系它」:直接 `503` + `Retry-After`,一次都不试。

| 层 | 判据 | 动作 |
| --- | --- | --- |
| `next_upstream.statuses` | 这一发的状态码 | 丢掉答话换下一台 |
| `passive:` | 单台后端的连错次数 | 冷却 `fail_timeout`,不再选它 |
| `circuit:` | 整组在窗口内的失败占比 | 整组拒答 `503`,到期放探测 |

**什么算一次失败**(按尝试数,一条请求转移过就是两发):连接或写失败(`fail_to_connect`)、请求已发出而回源方向失败(`error_while_proxy` 里 `ErrorSource::Upstream` 那批,含状态码命中 `next_upstream.statuses` 被丢弃的那发)、探测本身失败。**下游方向不算** —— 客户端撤走、我们写不出去,也走 `error_while_proxy`,把它记进去等于让访客刷新页面在给后端记过。后端回了 500 而客户端看见了也不算:那是它在答话(`passive:` 与 `next_upstream` 同理)。

**半开**:`open_for` 到点后放 `probes` 条请求过去,其余照旧拒(不是「全放进来试」)。探测成功 → 合闸、清窗口;探测失败 → 再开 `open_for`。位子由请求结束时归还,客户端掐断、超时、panic 都算结束 —— 所以闸不会因为一条探测被掐断就把探测位永久占着。开闸与合闸都**不重置探测位计数**:那位可能正被一条还活着的请求占着,清零会让它的归还减成回绕的巨数,探测位从此永远占满、闸再也出不来。

拒答的三条口径:

- 状态码是 **503 不是 502** —— 502 是「我没打通」,503 是「暂时别再来」,后者配 `Retry-After` 才有意义。头里写剩余秒数(向上取整到秒,不足 1 秒写 `1`)。
- 访问行里 `err="circuit breaker open"`,但**不写 ERROR 日志**:闸开着的每一发都是我们主动拒的,再写一行就等于让开闸期间每个访客往日志里落一笔 —— 那正是这一刻最不该发生的事。
- 拒答排在选后端**之前**:被拒的请求不占 `least_conn` 的在途计数,也不在 `attempts` 里留痕,否则「闸拒了多少」和「后端被试了多少次」就分不开了。

观测:`orbweb_upstream_breaker_open`(gauge,开过闸才发样本)、`orbweb_upstream_breaker_transitions_total{to}`、`orbweb_upstream_breaker_shed_total`,见 [10-metrics.md](10-metrics.md);`/status` 的 upstream 条目里有 `circuit_open` 这一格。告警口径写在 docs/10:`orbweb_upstream_breaker_open == 1` 就是要人看,`shed` 涨说明客户端正在被整片拒。

`ai_proxy` 合成的上游**不默认开熔断**(见 [04-features.md](04-features.md) 的 AI 一节):供应商回的 429 是它自己在限流而不是它病了,拿它当开闸依据会把一次配额抖动变成整段拒答。

## 并发上限与重试预算(`max_conns` / `retry_budget`)

熔断回答「这条上游是不是坏了」,这两格回答的是另外两个问题:**一条好端端的后端最多能同时压多少**,以及**一条后端坏了以后,后面的请求还值不值得替它再试一次**。

**`max_conns`:每个后端同时在途的请求数上限**(默认 `0` = 不限)。选路先绕开已经满了的后端;全组都满了,这一发直接 503 配 `Retry-After: 1`,一个字节都不往后端发(`orbweb_upstream_conn_rejected_total`)。**不排队**:网关这一层没有「把请求排在后端门口」这件事,排到队尾的代价最后由客户端的超时付,而那条被压满的连接正是把整组拖垮的元凶。上限在「数在途」那一刻收口 —— 先自增再看有没有越界,越界就退回,所以同时在途不会超过它;只在选路里过滤做不到这一点,两条请求可以同时通过一次读。

**`retry_budget`:最近 100 个尝试里允许有多大占比是重试**(默认 `0` = 不设预算,也就是现状)。一台机器坏了最坏的样子不是它慢,是**每个请求都替它多付一次连接超时**:1000 rps 打在一个两条后端的池上、其中一条死了,`retries: 2` 意味着回源量翻倍。预算按住的就是这种放大,三个会重试的钩子(`next_upstream.statuses`、连接失败、回源中途失败)问同一本账。窗口按**尝试数**而不是时间数:低流量的池里「最近 10 秒」可能只有三发,按比例限制等于随机拒绝。头 10 个尝试免检(一上来就按比例算,第一发失败会连试都不试),窗口滚满两本账一起清零 —— 风暴过去了别把闸门永久焊死。

被按住的请求拿到的是**它自己那一发后端给的答复**(而不是又一条超时),并记 `orbweb_upstream_retry_refusals_total`:这一格涨而 5xx 不涨,说的是「预算在省钱」。

两条都是热加载,与 `circuit:` 同一分工:阈值每次从当前的 options 快照读,改数不重建池,而已经数着的窗口不会因为一次 reload 就清零。

## 对外流量切分(`split`)

`upstreams.*.servers` 的 `weight` 在**一个组内**摊后端;`locations[].split` 在**组与组之间**摊请求。新旧两个版本该是两个 upstream:各有各的健康检查、超时、熔断与指标,回滚就是改一份数字再 reload。

| 想要的效果 | 怎么做 |
| --- | --- |
| 10% 流量给新版本 | `weights: [{upstream: stable, weight: 9}, {upstream: canary, weight: 1}]` |
| 只让 beta 用户进新版本 | `rules: [{when: {cookie: {beta: "on"}}, upstream: canary}]` |
| 按登录用户分,不按 IP | `key: header:X-User-Id`(该头必须由可信来源提供,见下) |
| 全量切到新版本 | 把 `upstream` 改成新版本 —— `split` 整块删掉即可 |
| 让所有人重洗一次桶 | 改 `salt` |

**同一个身份必须一直落在同一个桶**。判据是 `hash(salt + 身份) % 10000`,不是随机数;`key` 决定「身份」是什么(`ip` 是默认,已经过 `real_ip_from` 那道处理)。

**改权重只动边界**。一万个点摊成一条线段,桶按文件里写的顺序首尾相接;把灰度从 10% 加到 20% 只是把边界往左挪,已经在灰度段里的人一个都不动(这一点决定了实现:哈希取模的空间必须**固定**,如果按权重合计取模,加权重会把每个人的点重新映射,实测会赶走 8% 的老灰度用户)。要重洗就换 `salt`。顺序也是口径:调换两桶的先后等于换人。

**切出来才算,切不出来就不切**。`key` 指向的头或 cookie 不在请求上时,这一发走 location 自己的 `upstream`。把无身份的请求哈希成一个空串,会把它们整片灌进同一个桶 —— 上线当天才会看见。

**钉桶的条件只认精确值**,`header` 与 `cookie` 是「与」;同名多头按不命中处理(带两个 `X-Beta` 的请求多半被谁加过料)。而 `key: header:<名>` 用的是客户端自己能写的头时 `check` 会 warn:任何人都能发一个 `X-Beta: 1` 把自己钉进灰度桶,那叫自助上灰度,不叫分流。算数的来源是 mTLS 的 `X-SSL-Client-DN`、`auth_request` 的 `pass_headers` 转来的头、`X-Forwarded-For`,或者干脆 `key: ip`。

**三条容易漏的口径**:

- **缓存按桶分键**。配了 `split` 的 location,缓存键自动带上分到的组名(`bucket=`),否则 canary 的答话会被存成这个 URL 的唯一一份,稳定版的访客拿到它 —— 而且两个版本长得越像越难查,浏览器不会替你报错。
- **在途请求与长连接不动**。桶是在选 location 的那一趟里定的,连接建立之后不再改判;一条 WebSocket 会一直挂在它开头被分到的那个组上,权重改动只影响新连接。
- **谁被分到哪儿看得见**:访问行的 `upstream=` 就是这一发实际去的组,指标里 `upstream` 标签同一件事(`orbweb_requests_total{site=…}` 配 `orbweb_upstream_duration_seconds{upstream=…}`)。没有新的「版本」标签 —— 组名本身就是版本。

`split` 整块在 location 里,所以是**热加载**:调权重、加规则、换盐都不重启。引用的组名必须已经存在(它们是结构性对象,新建组要正常重启)。

## 自定义错误响应(`error_page`)

网关自己写出的错误,默认答话是一句英文加一个请求号。`error_page` 把那份正文换成你写的:

```yaml
error_page:
  - statuses: [500, 502, 503, 504]   # 也收单个码、"4xx" / "5xx" 这种整段
    file: errors/50x.html            # 与 body 二选一
  - statuses: 429
    body: "慢一点再来。\n"
    content_type: text/plain; charset=utf-8
```

**它管哪些答话**:凡是网关自己落笔的那些 —— ACL 的 403、没找到文件的 404、`max_body_size` 的 413、请求头超限的 431、限速与并发上限的 429、`auth_request` 之外各道闸的拒答、后端全死或熔断开闸的 502 / 503。

**两条划线不是遗漏**:

- **后端自己回的码不动**。后端答了一个 404 或 500,那份答话就是它的答案;要换它,后端自己换。这一条与 nginx 默认 `proxy_intercept_errors off` 同侧 —— 网关替后端编一句道歉,通常是排查现场的第一号破坏者。
- **状态码不改写**。nginx 的 `error_page 404 =200` 这里没有:改写之后访问行与指标记的码、和客户端拿到的码会分叉,而「SPA 刷新 404 要回首页」那种真实需求已经有 `fallback` 了。

**网关必须发的头换不掉**:`Retry-After`(429 / 503)、`WWW-Authenticate`(401)、`X-Orbweb-Request-Id`、`Server`、这个 location 的 CORS 头。一份缺了 `WWW-Authenticate` 的 401 不再是 401,而正文换成什么都无损。

**正文在加载时读进内存**,所以改文案要 reload —— 每次错误都去开一次盘的代价不该由请求付。`check` 会真的去读那个文件:打错的文件名、没随配置发过去的目录,在这里就是 error,而不是等第一个 502 到来时回一份空正文。

**作用域**:站点级写一份,location 级写了就**整块替换**它(不叠加,与 nginx 的 location 覆盖 server 同侧)。多条规则按写的顺序第一条接走的算,所以「先具体后一般」:

```yaml
error_page:
  - statuses: 404          # 这一条接走 404
    body: "没这个东西。\n"
  - statuses: 404          # 永远轮不到
    body: "另一句。\n"
```

没认出站点的请求(Host 在这个口上没有对应站点)没有站点级文案可用 —— 它连该用哪份都不知道,回的还是网关那句 `no site serves host=…`。

## rewrite 与内部重匹配

```yaml
rewrite: /internal/path              # 内部重写并重匹配 location
rewrite: {to: "https://$host/new", status: 301}   # 外部跳转,status 缺省 302
```

`status` 只能是 301/302/303/307/308;目标是相对路径时会警告「部分客户端要求绝对 URL」。内部重写的目标若含 `://`(指名了主机)是配置错误 —— 内部重写只改路径,主机名会被丢掉。目标必须 `/` 开头或含 `://`。

变量展开(`expand_vars`),在每次执行 rewrite 时按当前请求展开:

| 变量 | 值 |
| --- | --- |
| `$host` | 归一化后的主机名(小写、去端口、去尾点),与路由用的那个一致 |
| `$scheme` | `https`(该连接走了 TLS)或 `http` |
| `$uri` / `$path` | 解码后的路径,再按 URI 规则重新转义(`$host` 用的小写形式;`/café` → `/caf%C3%A9`) |
| `$query` | 客户端 query,不含 `?` |
| `$request_uri` | **归一化之后**的 `path?query` 拼接。与 nginx 同名变量不同:nginx 的是客户端原样那一份,这里的是各道门禁、文件映射与后端实际读的那一份。所以 `redirect_https` 的 301 会把 `//x//y` 写成 `/x/y`,nginx 会原样带过去 |

未知变量名(`$foo`)**原样留在目标里**,让拼写错误暴露在响应里而不是悄悄消失;结尾一个孤立的 `$` 当字面量。

query 的三条规则(`set_path`):

| 目标写法 | 结果 |
| --- | --- |
| `/new`(无 `?`) | 保留客户端 query |
| `/new?a=1` | 用目标自带的 query,客户端的被替换 |
| `/new?` | 丢掉客户端 query,新 URI 不带 `?` |

内部重匹配的循环:

1. 执行当前 location 的 `rewrite`,改 URI,再对整个站点重做 location 匹配。
2. 落到**不同**的 location → 跳过去,继续执行那个 location 的 `rewrite`(重写可以串链)。
3. 落到**同一个** location,或没有 location 命中 → 停在这里,用它的动作应答(等价 nginx 的 `break`)。
4. 每落到一个新 location 计一跳,**第 10 跳即判 500** 并 `warn` `rewrite chain did not settle after 10 hops`(等价 nginx 的 rewrite cycle)。也就是说最多连续换 9 次 location;两条互指的 location 一定撞到这个上限。

跳转分支立即结束循环:响应是 `status` + `Location: <展开后的目标>` + body `redirecting\n`(`text/plain; charset=utf-8`)。目标里的非 ASCII 字节会被 percent-encode(`GET /café` 重定向后是 `Location: .../caf%C3%A9`),否则 `HeaderValue` 会直接拒掉整个头。

访问日志记的是**重写前**的 `path?query`(nginx 记 `$request`,同样在 rewrite 之前取),`location` 字段则是最终生效的那个 location 的 `path`。

### 整站跳 HTTPS:`redirect_https`

`$scheme` 按**当前连接**是否 TLS 展开,location 上没有任何「只在明文连接上做这件事」的条件。所以一个同时挂明文与 TLS 两个 listener 的站点,写 `rewrite: {to: "https://$host$request_uri", status: 301}` 会在 443 上把自己跳自己(浏览器拿到 `https://host/...`,再命中同一条规则,再拿一个 301)。

站点级开关 `redirect_https: true` 补的就是这一格:明文连接进来先答 `301 https://$host$request_uri`,TLS 连接照常走 `locations`。

```yaml
sites:
  - name: app
    server_names: [app.example.com]
    listen: [web, web-tls]   # 同一个站点挂两个 listener
    redirect_https: true     # 明文那半只负责跳转
    auto_tls: true           # 领证的站点因此自己就有明文 listener
    locations:
      - path: /
        upstream: app
```

跳转跑在 `basic_auth`、`access` 与 location 匹配**之前** —— nginx 的 `return` 也在 access 之前:明文连接上的请求没有先认证一次的道理,`/admin` 的 401 不会挡在 301 前面。方法不挑,`POST` 也跳。`$host` 是归一化后的名字(小写、去端口),所以 `http://host:8080/x` 跳到 `https://host/x`;TLS 不在 443 上时这条跳法目标就是错的,那种部署回去用带 `status` 的 `rewrite` 自己写目标。`auto_tls` 的连带要求也一起没了:站点自己挂着明文 listener,而 challenge 的处理先于站点查找,跳转挡不住签发。

跳转还能按路径挑:location 上同名的 `redirect_https: true` 只管落进这条 location 的明文请求,同站其余路径照旧收明文(见 [03-config-reference.md](03-config-reference.md) 的 location 表)。站点级那一格先跑,两边都写就是站点说了算;同一条 location 上写了带 `status` 的 `rewrite`,那条更具体,以它为准。

还需要两套站点的场景剩两种:明文与 TLS 两侧内容根本不同,或者这个站点的 `server_names` 里有一个签不下名的名字 —— `auto_tls` 一旦跟着搬进内容站点,订单里就是它**全部**可签发的名字,一个没有 A 记录的名字会让整张 order 作废(见 [08-tls-acme.md](08-tls-acme.md)),那种站点在 DNS 修好之前只能继续把领证的那一半单独留在明文口。`check` 会 warn:`listen` 里一个明文 listener 都没有(``site `app`: `redirect_https` has nothing to redirect``),配置写反了通常就是这个。

旧写法仍然有效,而且同一个名字在不同 listener 上由两个站点各自声明时 `check` 不判冲突(冲突只在**同一 listener** 内算,见虚拟主机匹配一节)。

```yaml
sites:
  - name: app-http          # 只在 80:整站跳 https
    server_names: [app.example.com]
    listen: [web]
    auto_tls: true          # 只能写在这里:这个站点才有明文 listener
    locations:
      - path: /
        rewrite: {to: "https://$host$request_uri", status: 301}
  - name: app-https         # 只在 443:真正的内容
    server_names: [app.example.com]
    listen: [web-tls]
    locations:
      - path: /
        upstream: app
```

## 请求头改写

发给上游前,按这个顺序执行(`upstream_request_filter`):

1. `proxy_headers: true`(默认)时追加转发头:`X-Forwarded-For` 把已有的所有头值(可能有多行)用 `, ` 合并后再追加客户端地址(判定见下面的「客户端地址」,配了 `real_ip_from` 时追加的是代理报的那个,不是代理自己);`X-Forwarded-Proto` 按本连接是否 TLS 取 `https`/`http` 并覆盖;`X-Forwarded-Host` 用请求 `Host` 的**原样**(不归一化)覆盖。`proxy_headers: false` 时三个都不发。
2. `clear_request_headers`:按名字删除。
3. `request_headers`:按名字**替换**(`insert`)。
4. `append_request_headers`:按名字**追加**(可以多值)。
5. `host_rewrite`:最后写 `Host`,所以它压过客户端发来的任何 `Host`。

头名与头值在建表时(`router.rs::header_pairs`)就解析成 `HeaderName`/`HeaderValue`,非法值是启动错误而不是运行期丢头。

## 静态文件

`root` 把整个请求路径拼到基目录后面;`alias` 先去掉命中的 location 前缀再拼 —— 剥的是**解码后**的那一段:请求路径是解码后参与匹配与拼文件的,所以 location 写成 `/my%20dir/` 也剥得掉(拿配置里那串原样去比就剥不掉,整条路径连前缀一起拼到基目录后面,结果是发错文件的 200 而不是 404,这个错答案还会在解析缓存里待到窗口结束)。两者互斥。`alias` 配 `match: regex` 是配置错误(正则没有可替换的前缀,请求会保留整条路径然后 404);`exact` 可以,命中的路径就是 location 路径。

方法:只服务 `GET`/`HEAD`,其它一律 **405**。

路径解析:

1. percent-decode(`+` 是字面加号;`%zz` 这类非法转义原样保留)。解码结果是**字节序列**,不要求是合法 UTF-8:磁盘上的文件名本来就不必是,`/%FFx.html` 要的就是名字以 `0xFF` 开头的那个文件(APFS 不允许这样的名字存在,Linux 上才会遇到)。
2. 含 NUL 字节 → 404。
3. 逐段拼接,**任何 `.` 或 `..` 段直接 404**(这一步不做规范化)。走到这里的请求路径通常已经被 `staticfile::normalize_path` 解过点段了(匹配之前那一轮),所以这条是第二层网:直接调 `decide` 的调用方、以及归一化之外进来的路径都由它兜住。以前它是唯一的一道,代价是与 nginx 不一致(它先把 `..` 规范化再找文件,同一个请求那边可能是 200);现在 `/a/../b` 与 `/a/%2e%2e/b` 都按规范化后的结果去找文件,与 nginx 同一个答案。拒绝留着不删的理由不变:让「包含性检查走过的路径」与「真正 open 的路径」始终是同一个字符串。
4. 包含性:先 `symlink_metadata` 证明路径存在,再 `canonicalize` 解析全部软链接,解析结果必须等于或位于**已规范化的基目录**之内。指向根外的链接、悬空链接、基目录本身不存在 → 404。
5. 命中软链接时,大小与 mtime 取**目标文件**(链接自身的 size/mtime 不是要发送的字节)。

实际打开时再次检查规范化后的目标属于根目录,并从文件系统根的描述符逐段使用不跟随软链接的 `openat`;中间组件若被替换为链接,打开失败而非继续跟随。目录枚举使用安全打开的描述符,通过 `fdopendir`、`readdir` 和不跟随链接的 `fstatat` 获取条目。

路径与响应头排版有一秒缓存,但每次请求仍需安全打开并检查文件。可选的 `server.file_cache` 在字节预算内缓存小文件及其 metadata;命中也先安全打开、核对当前文件,不会省去全部文件系统调用。旧版无打开检查的性能测量不代表当前实现的吞吐。

目录:

- 请求**不带尾斜杠**的目录 → **301** 到带斜杠形式,且这一步在找 index 之前。`Location` 用客户端发送的原样路径(保留其中的 percent-escape)加一个斜杠,并保留 query。不这么做,页面里的相对链接会解析到上一层。
- 带斜杠 → 依次试 `index`(默认 `index.html`、`index.htm`),第一个「存在且是普通文件」的胜出;`index` 条目含 `.`/`..` 或指向目录的跳过。
- 没有 index 且 `autoindex: true` → 目录列表(见下)。
- 都没有 → 配了 `fallback` 就按写下的顺序试那条链(见下),否则 404。

### 扩展名 → `Content-Type`

类型不看文件内容,只看**扩展名**,而那张表是一个可以拿在手里改的文件:默认 `/etc/orbweb/mime.types`,格式与 nginx 的 `/etc/nginx/mime.types` 一致(一行一个类型,后面跟它的所有扩展名,分号结束;`types { }` 外壳、`#` 注释、`.css` 与 `css` 等价、大小写不敏感都认)。仓库里 `conf/mime.types` 就是编进二进制的那一份,部署时抄到默认路径;改完 `orbweb reload` 就换表,不必 正常重启。三条口径都是刻意的(第一条与 nginx 相同,后两条这里独有):

- 表里没有的扩展名(以及没有扩展名的文件)发 `text/plain`,与 nginx `default_type` 的默认值一致:同一份静态目录在两边发出来的头一样,迁过来不必再对一遍。代价也一样 —— 浏览器会把不认识的字节**当纯文本显示**而不是下载,要那个 location 老实点就加一条 `response_headers: {X-Content-Type-Options: nosniff}`,要某类文件直接下载就在表里写 `application/octet-stream xxx;`。
- 类型串原样进响应头,所以 `text/plain; charset=utf-8 txt;` 直接可用;nginx 要靠另一个指令 `charset` 加 `charset_types` 才做到同一件事,这里没有那两个指令。
- 同一个扩展名写两遍,后面那行赢。

表随配置解析进内存,跟站点表同一次原子替换:一次 reload 里新路由与新表是同一瞬间生效的,不存在「路由已换、类型还是旧的」那一格。解析不过(少个分号也算)是配置错误 —— 整次启动或 reload 被拒、报错点名行号,正在用的那张表原样继续服务。`orbweb check` 打一行用的是哪个文件、多少个扩展名。键与校验见 [03-config-reference.md](03-config-reference.md) 的 `server.mime_types`。

预压缩的替身(`index.html.gz`)按它**代表的那个名字**报类型 —— 客户端解开的是它要的那个文件;而直接下载 `.gz` 那个名字时,类型说的是它自己(`application/gzip`)。

页面自己的资源(`/ui/`)不走这张表:那批文件编在二进制里,类型也编在二进制里,一张被改坏的表不该能让整个管理页面白屏。

### SPA 回退:`fallback`

`fallback: /index.html` 就是 `try_files $uri $uri/ /index.html` 里 SPA 真正需要的那一格:静态 location 在运行期发现「这个路径没有落上任何文件」(文件不存在,或目录里没有 `index`),就改发根目录下的入口文件,答复是 **200** 加上入口文件自己的 `ETag`/`Content-Type`。**哪些 miss 才有这个待遇**由 `fallback_scope` 划,默认只发给「不像要一个文件」的路径,见下。

它也可以是一条**列表**,那就是 `try_files` 的逐级试:`fallback: [/en/index.html, /index.html]` 先试 `/en/index.html`,不在就交给 `/index.html`,第一个存在的文件答复;一个都不在才是原来的 404。多页站、按语言分入口的站、想要占位图的资源目录用的是同一格 —— 顺序就是写下来的顺序,不是「谁存在谁先」。

```yaml
locations:
  - path: /
    root: /srv/app/dist
    fallback: /index.html
    fallback_scope: routes       # 不写就是这个默认:缺掉的资源文件 404,深链才吃外壳
```

规则:相对同一个 `root`/`alias`,只试一次(入口文件自己不在就是原来的 404,不递归),排在 `index` 与 `autoindex` 之后;`index`/`autoindex` 给出的答复不会被它顶掉,真实文件永远优先。回落到哪个路径**不进解析缓存** —— 文件后来落盘,同一个请求路径要立刻是自己的。

`fallback_scope` 划的是「什么样的 miss 才算路由」,只看**路径形状**,不看磁盘也不看 mime 表:最后一个 `/` 之后那一段里有一个**不在段首的点**,就是客户端在要一个文件,缺了由这个站点直接 **404**,不发外壳。

| 请求 | 判定 | 缺文件时的答复 |
| --- | --- | --- |
| `/assets/app-9f3c.js`、`/theme.css`、`/favicon.ico` | 资源 | **404**(2026-12-31 之前:200 + HTML) |
| `/deep/route`、`/user/42`、`/blog/`、`/` | 路由 | 200 + 外壳 |
| `/v1.2/users` | 路由(点不在最后一段) | 200 + 外壳 |
| `/.well-known/x`、`/.hidden` | 路由(点在段首) | 200 + 外壳 |
| `/sub/`(目录无 `index`、未开 `autoindex`) | 路由(最后一段为空) | 200 + 外壳 |

- **为什么默认要改**:浏览器拿到 200 的 HTML 当脚本解析,控制台只有 `Uncaught SyntaxError: Unexpected token '<'`,状态码里根本没有 404 这回事 —— 一个没部署上去的 `.js` 与一个正常页面在日志里长得一样,排障只能一个个猜。
- **代价**:客户端路由里带点的深链(`/user/ye.min` 这种)会从 200 变 404。这一格给整条 location 写 `fallback_scope: all` 就回到旧行为(nginx 的 `try_files` 原样:任何 miss 都吃外壳),热加载生效,不必回滚二进制。
- 不想让某一类路径吃外壳又不想整条 location 改回去,仍然可以用老办法:给资源单独一条不带 `fallback` 的 location(前缀更长,优先级更高)。

要认的还有三条:

- **被拒绝的路径不回落**:`.`/`..` 段是明确拒绝(见上面的路径解析),不是「没找到」,照样 404;`POST` 照样 405;不带斜杠的目录照样先 301。
- 深链拿到的是外壳的字节,搜索引擎与 `curl` 看到的都是同一份 HTML —— 要 SSR/预渲染得换别的办法。
- **外壳不进响应缓存**:静态 location 上配 `cache: true` 也不会把外壳按缺资源的 URL 存住(实测两次都无 `X-Cache` 头),真文件上线后不需要清缓存。

`fallback` 出现之前只能拿 location 优先级近似,用的正是同一条规则 —— 没有点号的路径当前端路由,先内部重写到入口文件,再让它落回静态 location:

```yaml
locations:
  - match: regex
    path: "^[^.]*$"        # 没有点号的路径 = 前端路由
    rewrite: /index.html
  - path: /
    root: /srv/app/dist
```

`rewrite` 之后会重做整个站点的 location 匹配(`index.html` 有点号,不再命中上面那条),于是落到静态 location,`/index.html` 被真正读出来。代价两条,都要认(这两条 `fallback` + `fallback_scope` 都没有,所以别再这么写):

- **根目录下没有扩展名的真实文件会被当成路由**(比如 `/LICENSE`、`/nginx`),拿不到文件本体 —— 静态 location 是 `prefix`,优先级低于 `regex`,没法「先试文件、找不到再回退」。
- `/foo/` 命中不了 `/foo/index.html`:重写把路径整个换掉了,不像 `try_files` 那样逐级试。目录本身仍然能开(请求带斜杠会先走 `index` 查找,见上),丢掉的是「路由路径恰好也是个目录」那种结构。

`rewrite` 不带 `?` 时客户端的 query 原样保留,所以 `/a/b?x=1` 回退之后 `?x=1` 还在。

文件:先 `open`,再从**同一个 fd** 取 metadata,所以大小、校验码与实际字节来自同一个文件。`open` 的 `NotFound` → 404,`PermissionDenied` → **403**(能看目录名不能读文件是禁止,不是坏了),其它 IO 错误 → 500。

前置条件,先问"还是我要动的那一份吗"。它排在新鲜度之前:答案是"不是这份"时,是哪几个字节、客户端那份还能不能用,都不必再谈。

| 客户端发了 | 判定 |
| --- | --- |
| `If-Match`(非空) | **只看它**,强比较:值为 `*` 时通过;静态文件当前只有弱标签,任何具体标签都不能通过 |
| 只有 `If-Unmodified-Since` | 能解析成 HTTP 日期且 `< mtime`(秒)→ 失败;解析不了当作没发 |
| 都没有,或通过 | 进下面的新鲜度判定 |

失败回 **412**,带 `ETag`(告诉他现在这里实际是哪一份)与 `Content-Length: 0`,无 body。`If-Match` 与 `If-Unmodified-Since` 同时出现时只听 `If-Match`(RFC 9110 9.3.13)。

新鲜度,优先级从高到低:

| 客户端发了 | 判定 |
| --- | --- |
| `If-None-Match`(非空) | **只看它**:列表包含 `*` 才返回 304;元数据无法保证字节身份,具体标签当前保守地返回 200/206 |
| 只有 `If-Modified-Since` | 能解析成 HTTP 日期且 `>= mtime`(秒)→ 304;解析不了当作没发 |
| 都没有 | 200 |

即:过期的 `ETag` 不会被一个新鲜的 `If-Modified-Since` 说成 304。304 响应只带 `ETag` 与 `Last-Modified`(加该 location 的 `response_headers`),无 body。

校验码:`ETag` 是弱标签 `W/"<大小>-<mtime 秒数>"`;`Last-Modified` 是 IMF-fixdate(秒级),同一秒内改动文件可能不会产生新校验码,不能拿此标签做强比较。只发送 `If-Modified-Since` 的客户端在同秒修改后仍可能错误收到 304;具体 `If-None-Match` 暂不按弱比较复用 304。`Content-Type` 按配置的 MIME 表映射扩展名,猜不出用 `text/plain`(与 nginx `default_type` 的默认值一致,见下面「扩展名 → `Content-Type`」一节,那里也写了要自己加 `X-Content-Type-Options: nosniff`)。200 响应带 `Accept-Ranges: bytes`。**静态响应不带 `Cache-Control`**,要加就用 `response_headers`。

`Range`:

- 先看 `If-Range`:静态文件的弱 ETag 和秒级日期都不能可靠证明字节身份,因此带此条件时忽略 `Range` 并回整包 200,避免把不同版本拼接起来。
- 认的写法:`bytes=a-b`(`b` 越界钳到最后一个字节)、`bytes=a-`(到文件末尾)、`bytes=-n`(最后 n 个字节)。
- **416**:`a >= 文件大小`,或 `bytes=-0`。响应带 `Content-Range: bytes */<大小>` 与 `Content-Length: 0`。
- **206** 带 `Content-Range: bytes <起>-<止>/<大小>` 与正确的 `Content-Length`。
- **多个区间**(`bytes=0-1,4-5`)也是 **206**,body 换成 `multipart/byteranges`:每段自带 `Content-Type`(文件那一份,不是信封的)与自己的 `Content-Range`,**按客户端列出的顺序**出,重叠不合并 —— 拼接是客户端的事。顶层 `Content-Length` 是整个信封的大小。列表里越界的项丢掉,全都越界才是 416;任何一项语法就不对,整个头按无效忽略,回 200 整包。**区间个数封顶 512**:再多就整个头不理,回 200 整包(RFC 9110 14.2 点名「一堆小区间」是坏客户端或故意刁难的迹象,允许服务端不理;每段信封都要自己那 ~80 字节开销与一次读,不设上限就是几 KiB 请求头换几 MiB 响应。512 是 nginx `max_ranges` 的常用值,超了也是同样地整个忽略)。boundary 是固定串(`orbweb6b6a416f42c`,nginx 同样发固定串:文件里正好含这一串是两种服务器共有的边角)。段是一段一段流出去的,不在内存里攒整个信封。
- 忽略(回 200 整包):单位不是 `bytes`、`b < a`、语法解析不了。

发送:静态路径解析、安全打开、元数据、小文件读取与目录枚举走一条**按实测读耗时选路**的路 —— 近期读得很快(默认阈值:EWMA ≤ 25 µs)就**直接在这个 worker 上做**,不进阻塞池;EWMA ≥ 250 µs 才走 64 槽阻塞任务门禁,槽满直接返回 503。两头各赢一种文件系统:热页缓存的本地根上「进池」这一跳本身要付一次任务交接(同一容器实测 33 615 → 108 690 RPS),而挂载盘/NFS 上「不进池」会把 worker 按每次 open 的时长 parked 住(实测 11 306 → 7 743 RPS),所以这个选择不能在建包时定死,数字见 [WORKLOG.md](../WORKLOG.md) 6.106。当前跑在哪一头与 EWMA 在 `orbweb_static_io_mode` / `orbweb_static_io_read_microseconds` 上。大文件及多区间后续读写使用 Tokio 文件接口,由其阻塞池处理,不占用这 64 槽;连接数和 Tokio 线程池仍需另行限制。`Range` 对小文件切内存字节,大文件按段读取。空文件只写头;发送中被截断则结束响应。`HEAD` 只写头,状态码与 `GET` 一致,多区间 `HEAD` 给出整个信封的 `Content-Length`。目录条目和生成的 HTML 目前没有独立内存上限。

每次请求重新解析基目录,并用安全打开的目标更新所用文件身份,因此 `current -> release-2` 这类部署软链接换向不需要 reload。

`autoindex`:200 + `text/html`,`<pre>` 里每行一条,按名字排序,目录在链接文字与目标后都加 `/`,非根目录多一行 `../`;显示名做 HTML 转义,链接目标按字节 percent-encode(第一个 `/` **之前**的 `:` 也转义掉 —— 一个叫 `http:bugreport.txt` 的文件否则会被浏览器当成绝对 URL,列表里这一条就指到站外去了;`/` 之后的 `:` 是普通字节,照原样),点开也就落在同一个文件上(名字不是合法 UTF-8 也一样,见上面第 1 步);时间 UTC `%Y-%m-%d %H:%M:%S`,大小右对齐 14 位,目录大小列是 `-`。目录读不了 → 403,目录消失 → 404。

## 协议:一个口对外讲什么,对内讲什么

**ALPN 是连接属性,不是站点属性。** 客户端报什么协议写在 ClientHello 的 ALPN 扩展里,这一步早于按 SNI 找站点:`src/main.rs` 的 `AlpnPicker::select(ssl, offered, h2)` 是握手回调,手里只有那条 SSL 连接,还没有站点。所以 `listen[].tls.h2` 只能是口上的键,同一个 TLS 口上挂的所有站点共用同一次协商结果。「这个站点只走 h1」在这套配置里表达不出来 —— 要表达,就给它一个自己的 `tls.h2: false` 的口(按 SNI 改 ALPN 技术上可行,现在没必要)。

实测(本机 `tmp/ui-preview.yaml`,`tls.h2: true` 的 18443 口与明文 18080 口):

| 口 | 客户端 | 协商结果 |
| --- | --- | --- |
| TLS | `curl --http2` | `HTTP/2` |
| TLS | `curl --http1.1` | `HTTP/1.1` |
| 明文 | `curl --http2-prior-knowledge` | `HTTP/1.1 400`(**不收 h2c**) |
| 明文 | `curl` | `HTTP/1.1` |

**明文口只收 h1。** pingora 的 `HttpServerOptions.h2c` 默认关,`src/main.rs` 没有打开它,所以明文口收到 h2
连接预置(`PRI * HTTP/2.0…`)时按坏请求行处理:实测回 `HTTP/1.1 400 Bad Request`(2026-12-30 本地实测,
本地夹具 `clientsim/` 的第 17 条钉住它)。这一条 `tmp/grpc_check.sh` 早就记过,是这里的表先前写错了。要真支持 h2c 得显式 `options.h2c = true` —— 口径见下面「下行 h2c 为什么不开」。
`/status.listeners[].h2` 在明文口上固定 `false` 是对的(没有 ALPN 这回事)。监听口页原先对明文口显示
`h1 + h2c`,那是页面在声称一个监听口不收的能力 —— 已改成 `h1`(`web/src/listeners.ts` 的 `protocolOf`,
测试钉在 `web/src/listeners.test.ts`)。

**下行 h2c 为什么不开(2026-12-31 定)。** pingora 的 h2c 只有 **prior knowledge** 一条路:没有 `Upgrade: h2c`
与 `HTTP2-Settings`,客户端第一字节起就得是完整的 24 字节预置。判定发生在
`vendor/pingora-core/src/apps/mod.rs:348-360`(判定)与 `apps/mod.rs:51-71`(peek 本体):TLS 上强制关掉
(不然 h2c 恒为真,把 h1 客户端硬按进 h2),明文口用 `try_peek(24)` 与预置逐字节比,不等就退回 h1。
三笔账因此而来:

1. **慢客户端的占用没有上界 —— 这一条已经在 2027-01-01 补掉(见 WORKLOG 6.156)。** `try_peek` 的真身在
   `vendor/pingora-core/src/protocols/l4/stream.rs:746-752`,是 `read_exact(buf).await` + `rewind`:
   **等满 24 字节才返回,这一层本来没有超时**,而 `server.downstream_header_timeout` 装在**会话**上
   (h1 走 `set_request_header_timeouts`,h2 走 `H2DeadlineStream`),都在这个 peek 之后。
   实测(本机,夹具把 `downstream_header_timeout` 设成 5 s,明文口连上不作声):
   **h2c 关着(现网口径)5.01 s 被切;peek 没有期限时不返回**(`apps/mod.rs` 的单测
   `an_unbudgeted_peek_waits_on_a_silent_peer` 钉住 300 ms 内不返回);**peek 现在吃同一个期限,开了 h2c
   也是 5.00 s 被切**,同一发上 h1 请求照旧 200、h2c 预置照旧 `200 http/2`。
   期限到点直接结束连接,不退回 h1:退回那一版实测 **10.02 s**(peek 5 s + 会话的头读 5 s)且客户端
   **一个字节都没收到** —— 头读超时且背后没有请求时 pingora 不回 408,只关连接,所以退回 h1 只多等一倍。
   注意这一格今天仍然只在 443 之外的明文口成立:现网没开 h2c,`options.h2c` 没有配置键。
2. **半截连接失败得更静。** `read_exact` 对「发 16 字节就 FIN」返回 `UnexpectedEof`,调用点是
   `.map_err(debug).ok()?` → 直接 `return None`:没有 400、没有访问行,连今天那条 `header-read:ConnectionClosed`
   的 warn 都没有(那条要 h1 会话存在才写得出来)。今天 `curl --http2-prior-knowledge` 打明文口至少拿得到一个 400。
3. **头闸的不对称搬到明文。** h2 没有 h1 的槽位数组,`max_header_list_size`(= 字节闸 + headroom)就是它的字段数
   上限:默认 1 MiB 策略约 34 000 字段,对 h1 的 320 槽;`request_filter` 的 431 在 h2 是「先把 map 建出来再拒」,
   上界是字节闸 × `max_concurrent_streams`(100)—— 算账见 `src/main.rs:815-826` 的注释。今天这些只在 443 的
   ALPN h2 上存在,开 h2c 就是原样搬到明文口。

**要重开下行 h2c 的前置条件**:第一条**已完成**(2027-01-01)—— peek 那一跳吃 `downstream_header_timeout`,
钉住它的是 `apps/mod.rs` 里那 5 条单测(预置命中 / 非预置退回 h1 / 静默客户端在期限内结束 / 没有期限时照旧等 /
对端挂断结束连接)。这一跳没有配置键,所以端到端夹具拿不到它,键要等「开不开」一起定。另外要一起改的还有:访问行 `proto`、
`clientsim` 第 17 条与 `tmp/grpc_check.sh` 钉的那条 400 断言、`web/src/listeners.ts` 的 `protocolOf`(它现在
按事实显示 `h1`)、以及本页上面的协商表。浏览器这一头用不上它(h2c 在浏览器实现里基本不存在,RFC 9113 也只把
h2c 列为可选并劝不要在公网用),它只服务机器客户端。

**后端侧的 `h2` 在两种后端上是两种语义。** TLS 后端上是 ALPN 协商(`h2,h1`),后端不接就退回 h1;明文后端上是 **h2c 预置知识**,没有 ALPN 可谈,也就没有协商与退路。这一格的来龙去脉、要认的信任代价,以及它为什么配一条告警而不是一个新键,写在下一节。

**上行 h2c 已做(2027-01-01),而且没有下行那三笔账里的第 1、2 条。** 回源的 h2 连接是我们主动建的,直接发
预置,不需要 peek(`vendor/pingora-core/src/connectors/http/v2.rs:350-373`:明文 + `min_http_version == 1`
退回 h1;只有 `PeerOptions.alpn` 的最小版本 = 2 才对明文后端直接上 h2c,注释原话 "we trust the caller that the
server speaks h2c")。所以口径就是**让 `upstreams.<name>.h2` 在明文后端上从「忽略」变成「h2c 预置知识」**:
`src/pool.rs::upstream_alpn` 按 `(tls, h2)` 给三个值 —— `(true, true)` 是 `ALPN::H2H1`(min 1,后端可退回 h1),
`(false, true)` 是 `ALPN::H2`(min 2,这正是 pingora 要的开关:连接器把 min=2 的 peer 交给 h2 池并跳过 h1
复用池,`connectors/http/mod.rs:106-133`),`h2: false` 是 `ALPN::H1`。

**「受控网段」的口径是让它直接生效并 warn,不是加一个新键。** `tls: false` + `h2: true` 就是「我知道这是明文,
我要 h2c」,`check` 与启动都会为它出一条告警(`src/config.rs` 的 upstream 校验),内容是三件事:预置知识、
**不协商也不回退**、后端在明文里不可信,结论是只在受控网段用。为什么不再加一个开关:能写出 `tls: false` +
`h2: true` 的人已经表了态,再加一层只会让人以为默认那一层是安全的。

**代价要认全**:明文回源意味着内网谁都能冒充那个后端,而 h2 的多路复用会把多个请求混在同一条连接上,
`proxy_set_header` 那类注入面也跟着混。另一面是**没有退路**:后端不讲 h2 就是连接层失败(访问行里 502),
不是悄悄退回 h1 —— 这是好事(明文 h1 与 h2c 混在一个后端池里才是没法查的状态),但把 `h2: true` 从
「不改行为」改成「会改行为」意味着旧配置里那些白写的 `h2: true` 从此有意义,升级配置时要看告警。
并发流数沿用 pingora 的 `max_h2_streams` 默认 **1**(一条连接同一时刻一个流,不够就再建连接,
`vendor/pingora-core/src/upstreams/peer.rs:599`),这一条本轮没动,TLS h2 回源一直是这个口径。

验到哪儿:`tmp/grpc_check.sh` 里整套 gRPC 用例(unary、服务端流、双向流、trailer、4 MiB、取消、重试预算)
走的是明文 h2c 这一跳,后端是一个只讲 h2 的 Node origin —— 它拒绝 h1,所以到达即 h2c;`tmp/h2_check.sh`
钉住反面:同一个 h1-only 后端,`h2: true` 失败、`h2: false` 正常。单测两条:`src/pool.rs` 断三个版本号,
`src/config.rs` 断这条告警只落在 `tls: false` + `h2: true` 那一格。

**没有 HTTP/3。** `grep -c quinn Cargo.lock` 是 0,依赖树里没有 QUIC,`HttpServerOptions` 也没开 h3:只有 TCP。

**WebSocket 只能走 h1。** 隧道靠 `Upgrade` 头,h2 上要它得用 EXTENDED_CONNECT(RFC 8441),orbweb 的 h2 下游不认,浏览器自己退回 h1 建 WS 连接。

线上两种协议都在跑(部署机,2026-12-26 全天的 `*.log.1.gz`,`format: text` 里协议写在请求行的第三个字段):

| 日志文件 | `HTTP/1.1` | `HTTP/2.0` |
| --- | --- | --- |
| `rust-doc.log` | 3 | 1934 |
| `book.log` | 434 | 940 |
| `rust_ws.log` | 67 | 461 |
| `access.log`(全局那份:没单独配日志的站点 + 不带 SNI 的扫描流量) | 6123 | 27 |

最后一行是关掉 h2 的代价所在:扫描器与 IP 直连基本不做 ALPN,而浏览器侧 h2 是多数。`format: text` 不带 Host 字段,所以混在同一份日志里的多个站点没法按名字分开算 —— 要按站点看协议分布,给那个站点单独配 `access_log.file`。

## 请求体上限

`max_body_size` 站点级,location 级覆盖站点级,`0` = 不限(location 的 `0` 可以解除站点设的上限)。声明的长度与没声明的长度各有各的查法,与 nginx 的 `client_max_body_size` 同语义:

| 请求 | 查法 | 结果 |
| --- | --- | --- |
| 声明了 `Content-Length` | 在 `request_filter` 里比一下,一个 body 字节都不读就能拒 | **413**,空 body |
| `Transfer-Encoding: chunked`,或两个头都没有 | 没有长度可查,只能在流式转发的路上量:`request_body_filter` 每块累加一个 `u64`,越过上限就断 | **413**,这条连接随即收尾 |

h2 上没有 `Transfer-Encoding: chunked` 这个头,「没声明长度」就是请求不带 `content-length`,量的换成 DATA 帧 —— 同一个计数器,同一条断法。实测(上限 1k,`tmp/m2.yaml` 的 `tls.test`):8 MiB 无长度身体 → **这一条流拿到 413**,**整条连接不受影响**(同一条连接上紧接着的 GET 照常 200,没有 GOAWAY,客户端没有流错误);900 字节的无长度身体原样送到后端(后端报 `body_bytes: 900`)。h1 上断在中间要关连接(半截身体还挂在读缓冲里),h2 是流级别的断,别的流不受牵连。

自己选出来的应答状态**不进错误日志**:`suppress_error_log` 只放过来源不是后端的 4xx/5xx —— 访问日志与站点指标里已经有它了,被拒的客户端不该每被拒一次就白拿一行 ERROR,否则日志文件就成了攻击者填的第二样东西。`next_upstream.statuses` 那种「后端回了 502,换一台」也是 `HTTPStatus`,来源是后端,照旧进日志 —— 一台总回 502 的后端值得看见。

**为什么不先收完再量**:上限的意义就是别提前把内存花掉。代价是每个 chunk 一次加法 —— 1 GiB/s 的 body 按 16 KiB 一块是 6.5 万块/秒,约 0.3 ms/s CPU;没有上限的位置(`body_cap` 为 `0`)直接返回,连这次加法都不做。声明了长度的位置也不计数:长度已经查过,剩下的由分帧保证(h1 的分帧、h2 的 `content-length` 校验)。

两处边界:

- **越线之前那一段可能已经送到后端**。流式转发不等收完就发,所以断在中途时后端可能收到半截请求。这个 413 标成**不可重试**:换一台后端只会再收一遍同样的身体。
- **不回源的位置量不到 chunked**。`return:` 与静态文件根本不读请求体,`request_body_filter` 不会被调用;但声明了长度的在那里照样先被拒。nginx 同形:它的声明长度检查在内容阶段(`ngx_http_core_module.c` 里比 `client_max_body_size` 与 `content_length_n`),chunked 的检查在读体的路上(`ngx_http_request_body.c` 的 `client_max_body_size - content_length_n < rb->chunked->size`),而 `return:` 根本不读体。

## 限速与并发

顺序:**location 匹配(含 `rewrite` 落点)→ 限速 → Basic Auth → `access:`**(nginx 的 preaccess 早于 access)。这样不带凭据的洪水请求不会每个都过一次 bcrypt。

门禁排在 location 落点之后,是因为「用哪一份门禁」本身就是 location 决定的:`rewrite: /private/x` 从一条开放的 location 跳进一条要证词的 location,落到哪儿就按哪儿的门禁问。什么都没落上的路径先用**站点**的门禁过一遍再 404,所以藏在 `basic_auth` 后面的站点不会把「哪些路径存在」说出去。

键(`limit_key`):

| `limits.key` | 键 | 说明 |
| --- | --- | --- |
| `client_ip`(默认) | `<门禁名>:<客户端地址>`(地址判定见下面的「客户端地址」:配了 `real_ip_from` 就是代理转发的地址) | 拿不到地址(unix 监听等)时退化为**门禁名** |
| `server_name` | 门禁名 | — |

「门禁名」= 站点名,location 自己写了 `limits` 时再加上它的路径(如 `shop /strict`)。

客户端地址是 IPv4-mapped 还原后的地址:`[::]:80` 上 IPv4 客户端以 `::ffff:a.b.c.d` 到达,还原后与直接用 IPv4 进来共用同一个桶。

`Limiters` 是**进程内共享**的一份存储(一张桶表、一套分片),但桶的**键**带门禁名,所以 A 站点与 B 站点、站点自己与某条写了 `limits` 的 location 各有各的桶 —— 存储共享,计数不共享。

令牌桶(`limits.rate` + `limits.burst`):

- 首次见到的键直接给满 `burst` 个令牌(默认 `burst = rate`),所以一开始能连过 `burst` 个,之后按 `rate` 个/秒补充,最多攒到 `burst`。
- 补充是惰性的:只在有请求查这个桶时按经过的时间结算,单次最多累计 24 小时。
- 桶表分 64 个独立加锁的分片。
- 后台服务每分钟回收「十分钟没请求且已经回满」的桶;还欠着补充量的桶留着,否则高速大桶会被误删成「每轮都发满」。
- 桶表另有**条数上限**:每个分片 4096 条,全进程 262144 条(一条连键带桶约一百字节,最坏几十 MB)。这条是给「键能被客户端左右」的场景兜底的:`key: client_ip` 配上宽泛的 `real_ip_from`,每个请求都是新键、新桶,而上一条回收只收「回满且十分钟没动静」的桶 —— 花掉过令牌就还欠着补充,于是这类桶在两轮回收之间只增不减。到顶之后新键挤掉本分片里**最久没被碰**的那个:正在被服务的客户端恰好是最近被碰的那批,洪水只会跟自己的键互相挤;被提前挤掉的桶下次请求拿回一个满桶,后果与回收删掉它一样。挤的只是存储,不改变判定 —— 每个请求仍按自己的桶算。上限不是旋钮,`limits` 里没有对应的键;到了顶,每分钟那条回收日志会多一句 `at the bucket cap of 262144 (new keys are evicting cold ones)`。

超限响应:状态码 `limits.status`(默认 429,合法范围 400..=599),body `rate limit exceeded\n`。`Retry-After` 的取值:`limits.retry_after` 配了就用它;否则按「还差多少令牌 ÷ rate」向上取整秒;最少 1 秒。

并发(`limits.concurrent`):`try_acquire` 拿槽位,槽位随请求结束(drop)归还,客户端提前断开也归还。超限同样用 `limits.status`,body `too many concurrent requests\n`,`Retry-After` = `retry_after` 或 1 秒(并发拒绝没有「再等多久有空位」可估)。`rate` 与 `concurrent` 同时配时先查 rate,被 rate 拒掉的请求不占并发槽。

并发表基于 count-min sketch(为了键数量无界):与别的键哈希冲突只会**提前**拒绝;多线程同时回滚时可能短暂超出上限一两个请求,但用于判定上限的计数本身不会超过 `max`。

`limits` 需要至少给 `rate` 或 `concurrent` 之一,两者配 0 都是配置错误。

### 门禁写在 location 上

`access:`、`basic_auth:`、`limits:` 三个都能写在 location 上,写了就是**替换**站点的那一份而不是叠加:

| 字段 | location 写了 | location 没写 |
| --- | --- | --- |
| `access:` | 用它这一份**完整**名单(站点名单一个字都不参与 —— 合并会让站点的 `deny all` 站在一条明摆着要开门的 location 上) | 用站点的名单 |
| `basic_auth:` | 换一份 htpasswd、换一个 realm(同样是启动与 reload 时读进内存) | 用站点的那份;没有「本站点要证词、这一条不要」的写法,那是要拆站点 |
| `limits:` | 自己的桶:这里打爆不花站点那份预算,站点那份也不花它的 | 用站点的 `limits`,花站点的桶 |

合并发生在 `check`/编译期(`router::build_location`),请求路径上只有「这条 location 的门禁」一处可读,不存在「到底算谁的」两种解释。典型形状:整站要证词、`/metrics` 换一份只读口令、`/api` 用更狠的 `rate`。

## 抗流量攻击:默认值、实测边界与方案

下表中具体数字是旧版本的本地预览测量,不代表下游超时补丁后的性能或重新验证结果:

| 攻击 | 实测 | 判定 |
| --- | --- | --- |
| 慢请求头(slowloris) | 旧版本每 2 秒发一个字节时连接持续打开 | 现有限期覆盖 HTTP/1 头及 h2 前言;活跃 h2 兄弟流的部分头帧仍有缺口 |
| 空闲连接不放手 | 旧版本完整请求后空闲 100 秒仍不关 | 现有可配置下游空闲期限 |
| 超大请求头(h1) | 默认限额 1 MiB:700 KiB 单头 → **`502`**(在限内,转发出去了,是源站自己的 128 KiB 上限拒的);1 MiB 与 1 MiB+64 KiB 单头 → **`431`** 并留访问行;2 MiB → `400`(超护栏,没有访问行)。头数量 254 个(加 `Host` 共 255)通过、**255 个 → `400`** | **有**,而且是自己旋钮(`server.max_request_header_size`);头数量那条仍是 pingora 的常量 |
| 超大请求头(h2) | 服务端公告 `SETTINGS_MAX_HEADER_LIST_SIZE` = 限额 + 64 KiB(实测公告 81920 / 1114112);限额 `16k` 时 40 KB 单头 → **`431`** 并留访问行 | **有**,跟着同一条旋钮。curl/nghttp2 自己在 64 KiB 上就停止发送(客户端的事),那条边界要用能分 CONTINUATION 的客户端才量得到 |
| 超大请求体 | `max_body_size: 1m` 时 2 MiB 带 `Content-Length` → **`413`**;同一份走 chunked → 改之前是 200,现在也是 **`413`**(在流式路径上量到) | **有** |
| 流量放大 | 404 = 151 B 响应头 + **0 B body**(请求 36 B);8 MiB 请求体流式转发,内存不涨 | 放大倍数低 |
| HTTP/2 Rapid Reset | 4 条连接打出 **775,000 条流 / 6 秒(12.9 万流每秒)**:RSS 40,048 → 40,928 KiB,四条连接全被切 | **已防住** |

切断那一枪在日志里(不是 orbweb 打的,是 h2 crate 的默认限额):

```text
WARN h2::proto::streams::recv] recv_reset; remotely-reset pending-accept streams reached limit (20)
```

### 默认就有的防御

| 参数 | 默认 | 可配 | 对应 nginx |
| --- | --- | --- | --- |
| 请求头字段数上限 | `server.max_request_headers` = `256`(含 `Host`,同名重复各算一个);超了边缘回 **`431`** 并留访问行,**不转发** | **是**(vendor 加了 `HttpServerOptions.max_request_headers`;槽位数组超过内联上限就改走堆上) | `max_headers 1000`(**1.29.8 才有**)。nginx 那个 1000 是策略上限,这里的 256 是沿用解析器的槽位数,不改边界 |
| h1 字段数护栏 | 限额 + 64 格(`HEADER_COUNT_HEADROOM`);再超 → 解析器 `400` 且没有访问行(实测限额 `192` 时 256 个字段仍解析得出、257 个解析不出) | 跟着上一条走 | — |
| 请求头上限 | `server.max_request_header_size` = `1m`;超了边缘回 **`431`** 并留访问行,**不转发** | **是** | `large_client_header_buffers 4 8k`(nginx 那是缓冲上限,这一条是策略上限) |
| h1 解析器护栏 | 限额 + 64 KiB(`HEADER_PARSE_HEADROOM`);再超 → `400` 且没有访问行 | 跟着上一条走(vendor 的 `HttpServerOptions.max_header_size`) | — |
| h2 解析器护栏 | 公告 `SETTINGS_MAX_HEADER_LIST_SIZE` = 限额 + 64 KiB(实测:限额 `16k` 时公告 81920,默认时公告 1114112) | 跟着上一条走(`h2_options`) | 同量级 |
| h2 并发流 | `server.h2_max_concurrent_streams` = `100`(公告的 `SETTINGS_MAX_CONCURRENT_STREAMS`;2027-01-01 起有键,默认就是 pingora 广播的那个数,不写不改线上) | **是** | `http2_max_concurrent_streams 128` |
| h2 待接流被 RST 上限 | 20 条,超出断连 | 否 | 1.25.3 的每迭代新流上限 + 拒绝计数 |
| h2 畸形流预算 | 32 条/连接,有效流不重置计数 | 否 | 1.15.6 的控制帧上限 |
| `keepalive_requests` | 1000 | 是 | 同名同义 |
| `keepalive_time` | 1h | 是 | 同名同义 |
| `max_body_size` | `None` = 不限 | 是(站点 / location) | `client_max_body_size 1m` |
| `limits.rate` / `limits.concurrent` | `None` = 完全不限速(**已定:保持**) | 是(站点 / location) | `limit_req` / `limit_conn` 默认也是关 |
| `real_ip_from` | 未配 = 谁都不信 | 是 | 默认下限速桶无法被 `X-Forwarded-For` 伪造绕过 |
| `connection_read_buffer` | 16 KiB/连接 | 是 | 实测每条空闲连接 43.2 KiB(64 KiB 时 91.3 KiB) |
| 后端 `connect/read/write_timeout` | 3s / 30s / 30s | 是 | `proxy_*_timeout` |
| 主动健康检查 | 未配 = 没有(warn) | 是 | `health_check` |

两条上限(个数与字节)的 `431` 都发生在 `request_filter`,选站之前:访问行落在**全局** `access.log`,`site=- location=- upstream=- attempts=0`(部署机实测:个数超限与 1.1 MB 单头各留一行,站点自己的 `access_log.file` 里 `431` 是 0 条)。找这类请求要在监听口的日志里找,别在站点日志里找。

下游 header/body/write/idle 期限分别默认 30s、60s、60s、60s,是启动期配置。TLS 握手、HTTP/1 请求头和 HTTP/2 不完整头帧受绝对期限约束;请求体与下游写入按无进展计时,HTTP/2 共享 socket 写入也受限。公网部署仍应配置可信前置代理与连接限额。

**已定:默认不限速。** `limits` 未配就是没有 per-IP 速率与并发限制,不给它塞一个默认值。三条理由:①它是行为变化而不是补漏 —— 默认值会误伤合法的重客户端(打包机、健康检查打点、爬虫白名单),而误伤的表现是 503,比被攻击更难查;②nginx 的 `limit_req`/`limit_conn` 默认也是关,写配置的人预期如此;③实现早就在(`src/limits.rs`,64 分片、一次短锁),要限按站点或 location 显式配一句就够,不需要一个全局默认。所以「默认配置下没有任何 per-IP 防御」是**选择**,不是漏 —— 上线对外站点时按站点配。

**为什么「上限」比「超时」更值**:慢客户端真正消耗的是内存与 fd,不是 CPU。每条空闲连接 43.2 KiB,而一条正在慢慢发头的连接最坏能把解析缓冲涨到 1 MiB(pingora 的注释写明第一次大读放行、第二次读才拦)—— 1 万条这样的连接就是 GB 级。所以把 1 MiB 变成可配、把连接数封顶,比加四个定时器更直接:超时是拿时间换资源,上限是直接把资源圈住。

### 往客户端写:慢客户端与黑洞读端

`server.downstream_write_timeout`(默认 60s)是**单次写**的期限,而「写成功」只意味着字节进了内核发送缓冲 —— 客户端一个字节都不读、连接又不关时,只要响应塞得进那块缓冲,就没有任何一次写会卡住,期限根本不触发。实测(夹具第 22 条:1.6 MB 滴流 + 黑洞读端,夹具把该项设成 2s):

| 平台 | 会话 rt | 谁收的口 |
| --- | --- | --- |
| macOS 本机 | 12.53 s | 回环缓冲 ~536 KB 填满后写才卡住,再等满 `downstream_write_timeout` |
| Linux 容器 | 25.005 s | 客户端自己 close —— `tcp_wmem` 上限 4 MB,1.6 MB 全塞得下,25s 里一次写都没卡住 |

`location.min_send_rate` 压的是「卡住写」那一段:单次写的期限变成 `max(本次字节, 速率)/速率` 秒(下限 1s)。它借了 nginx `limit_rate` 的键名,**口径不是 nginx 那个** —— nginx 按整条响应累计 `已发字节/速率`,而 pingora 的 `IdleWriter` 在每一次有进展的写之后把预算重置(`vendor/pingora-core/src/protocols/http/idle_write.rs` 的 `progress()` → `restart(limit)`),所以它是「单次写最多卡这么久」。实测(夹具第 24 条:6.4 MB 响应 + `min_send_rate: 256k` + 黑洞读端):macOS **2.612 s**、Linux **8.884 s** 由代理自己收场,源站同时被掐。也就是说它只在**响应大于发送缓冲**时看得见效果;缓冲吃得下的那一段,它和 `downstream_write_timeout` 都切不动。

**已定:不做「响应投递总期限」。** 一个总时长上限能把黑洞压成一个确定的数,代价是同样砍掉「慢但合法」的大下载(2 MB 的慢链路下载在 10s 期限下必死),而 nginx 刻意只有 per-write `send_timeout` 与 `limit_rate`,没有这个口径。所以黑洞的期限就是客户端自己的耐心:要收紧就调小 `downstream_write_timeout`(它管卡写那一段),或把大文件挂在设了 `min_send_rate` 的 location 上。h2 不需要这一套 —— 流控让写立刻停住,实测通告窗口=1 之后 **2.04 s** 就掐断源站(同一夹具的 2s 口径)。

### 哪些 nginx 的洞与我们无关

- **HTTP/3 与 QUIC 那一整批**(CVE-2024-24989/24990、2024-31079/32760/34161/35200、CVE-2026-42530/90439/141135/121810,以及 CVE-2026-95101「未知帧被当成请求体,绕过 `client_max_body_size`」、CVE-2026-40460「连接迁移的地址验证」)——没有 QUIC(`grep -c quinn Cargo.lock` = 0)。将来上 H3 时,`quic_retry` 那类地址验证要默认开,别照 nginx 的 `quic_retry off` 抄。
- **模块特有的**(mp4、rewrite、map、charset、slice、SSI、dav、mail、stream `ssl_preread`、PROXY protocol v2)——没有这些模块。
- **resolver 那一串**(CVE-2021-23017 off-by-one、CVE-2026-123634)——后端地址不走 nginx 那套 resolver;将来做「按域名动态解析上游」时,DNS 报文边界与 CNAME 链上限要自己兜。
- **TLS 会话复用跨 vhost**(CVE-2014-3616、CVE-2025-23419)——一个 listener 一套 SSL context,路由在 HTTP 层按 SNI 做,复用会话不改变路由,所以结构上不适用;将来若做 per-site TLS 设置要重看这一格。
- **0-RTT / early data**(CVE-2026-132779 CPU 耗尽)——没开 early data。
- **已防住的解析类**:畸形 `Range`(`-1-`、`0-99999999999999999999`、`5-3`、`-99999999999999`、多区间)五种实测全安全(200/206,无溢出无泄露,对照 CVE-2017-7529);`Content-Length` 与 `Transfer-Encoding` 同时出现时转发**丢掉 `Content-Length`**,后端只看到 `Transfer-Encoding`(实测),CL.TE 走私面因此收窄;但 `Transfer-Encoding: chunked, chunked` 与重复的 `Transfer-Encoding: chunked` 仍照收(实测 200),后端若按不同规则解读仍可能不一致。日志注入与目录穿越分别由「压平换行 + 按字符截断」和静态路径的 percent-encode/`..` 处理挡住。

## 客户端地址:对端与 `X-Forwarded-For`

默认一切按**套接字对端**判定 —— 客户端在 `X-Forwarded-For` 里写什么都不算数,这正是直接暴露的 listener 想要的。

前面有代理时对端就是代理:每个访客在 `access:` 眼里是同一个地址,`key: client_ip` 把所有人装进同一个令牌桶。`listen[].real_ip_from` 用来点名「哪些对端可以替客户端报名」:

| 对端 | 判定用的地址 |
| --- | --- |
| 不在名单里(或字段没配) | 套接字对端,`X-Forwarded-For` 一个字都不信 |
| 在名单里 | `X-Forwarded-For` 里**最右**一个不在名单里的地址 |
| 在,且整条链都在名单里 | 最左那个(整条链都是自己人写的,最左就是真客户端) |
| 在,但没有这个头(或整行都不是地址) | 套接字对端 |

从右往左而不是从左往右:最左那一格是客户端自己写的,谁都能往上填一个白名单里的地址来冒充。名单里写 `all` = 任何对端都能报名(合法配置,`check` 不为此提醒:谁算代理、信任面铺到多大是运维的决定,上面那张表就是后果所在)。

一次判定,六处共用同一个地址:`sites[].access` 的 `allow`/`deny`、`limits` 的 `key: client_ip` 桶、`ip_hash` 的一致性哈希键、追加给后端的 `X-Forwarded-For`(原链保留,末尾追加这个地址)、访问日志的 `client` 字段、控制口的 `POST /login` 失败计数与登录日志(还有会话 cookie 的 `Secure`,它看的是同一个对端在 `X-Forwarded-Proto` 最后一位写的话)。后两处用的是 `server.admin.real_ip_from` —— 那是**连到控制口**的代理名单,与 `listen[].real_ip_from` 是两份名单、同一份实现(同一个编译器、同一套取值口径,包括上面那张表的整条链都在名单里时取最左那个)。`server.admin.allow` 不看它 —— 控制口的来源白名单管的是连上控制口的那个进程。

写法与 `access:` 完全一致(IP、CIDR、`all`,裸 IP 是 `/32` 或 `/128`);`::ffff:1.2.3.4` 与 `1.2.3.4` 算同一个地址,双栈 listener 上两种拼法都会出现。链里不是地址的条目跳过,`X-Forwarded-For: me, 1.2.3.4` 不会把真那一格挤掉。改这个字段是热加载。

## 访问控制与 Basic Auth

比较用的地址见上面的「客户端地址」。`access:` 可以写在站点上,也可以写在任何一条 location 上(写了就整份替换站点那份,见「门禁写在 location 上」)。`access:` 自上而下,**第一条**网络匹配的规则决定结果。没有任何规则匹配 → **允许**(这就是 nginx 需要显式 `deny all` 的原因);`access:` 为空 → 全允许。`all`/`any` 展开成 `0.0.0.0/0` 与 `::/0` 两条规则(保留声明顺序,后面的更具体规则仍可覆盖单一族)。裸 IP 变成 `/32` 或 `/128`。被拒 → **403**。拿不到客户端地址的连接(unix 套接字)跳过 ACL,与 nginx 对 `unix:` 的处理一致。

`basic_auth` 在被拒时是 **401** + `WWW-Authenticate: Basic realm="..."`(realm 里的 `"` 与 `\` 用反斜杠转义)+ body `authentication required\n`。因为限速在前,401 之前不会先跑 bcrypt。

bcrypt 那一次比较不在 listener 的 worker 线程上做:它按设计要烧 50–100 ms CPU,一条 worker 占住就谁也服务不了,而洪水请求每一条都会走到它前面(限速只挡超出配额的)。所以 bcrypt 条目交给 blocking 线程池,`{SHA}` 与明文(微秒级)仍当场比完,不付这一跳的代价。

htpasswd 在**启动与 reload 时**读进内存,所以 `orbweb reload` 也会读到口令变更。解析规则:

| 存储形式 | 处理 |
| --- | --- |
| `$2a$` / `$2b$` / `$2y$` | bcrypt 校验;只比前 72 字节(与 Apache 一致) |
| `{SHA}<base64>` | SHA-1 摘要,定长时间比较 |
| 其它不以 `$`/`{` 开头 | 明文,定长时间比较 |
| `$apr1$` / `$6$` / `{MD5}` / `{CRYPT}` | **加载错误**,报出行号(不是「密码不对」) |

`#` 开头的行与空行跳过;第一个 `:` 之后整体当口令(保留空格);用户名为空或行里没有 `:` 是加载错误;重名后者覆盖前者;bcrypt 哈希本身畸形(截断、cost 越界)也是加载错误 —— 否则它会永远验证失败而没有任何提示。

`Authorization` 解析:scheme 大小写不敏感,必须是 `basic`;base64 非法、解出来没有 `:`、用户名不存在、口令不符 → 一律 401。认证成功时用户名进访问日志的 `user` / `user` 字段。

401/403/429 这些「还没选 location 就拒掉」的响应**不带**该 location 的 `response_headers`。

## 客户端证书(mTLS)

只有 TLS 口能问客户端要证书,所以这两把键在 `listen[].tls` 上,不在站点上:一个口的握手发生在「这是哪个站点」之前。

```yaml
listen:
  - id: internal
    addr: "127.0.0.1:8443"
    tls:
      cert: certs/internal.crt
      key: certs/internal.key
      client_ca: certs/client-ca.pem    # 谁可以给客户端证书作保
      client_auth: required             # off | optional | required
```

三档的差别只有 openssl 的两个位:

| `client_auth` | 发 `CertificateRequest` | 客户端不给证书 | 客户端给了证书 |
| --- | --- | --- | --- |
| `off`(默认) | 不发 | 正常服务 | —— 不看,也不验 |
| `optional` | 发(`SSL_VERIFY_PEER`) | 正常服务,访问行 `mtls=none` | **必须验链通过** |
| `required` | 发(`SSL_VERIFY_PEER \| SSL_VERIFY_FAIL_IF_NO_PEER_CERT`) | 握手失败 | **必须验链通过** |

- **验链失败不会变成一个请求。** openssl 在握手阶段就结束了连接,所以访问行里没有这一发,`mtls=` 也就没有 `fail` 这一格 —— 现场要看 error log(`SSL routines` 那句里带着原因),或者数 `GET /status` 的握手失败。这一条与 nginx 一致。
- **`client_ca` 是两个东西**:验链的 trust store,以及 `CertificateRequest` 里发出去的那串 CA 名字。后者决定「我手里三张证,该出示哪张」,少了它,握着多张客户端证书的一方只能瞎猜。
- **没有 nginx 的 `optional_no_ca`。** 那一档的用途是「放一个不验的证书过去,好读它的 subject」,而 orbweb 把 subject 转成 `X-SSL-Client-DN` 交给后端当身份 —— 把一份客户端自己填的身份递给后端,比不给这个头更糟。真要收下一张来历不明的证,把那张证自己写进 `client_ca`:那是一个写在文件里、名字说明了信谁的决定。
- **`X-SSL-Client-DN` 与 `X-SSL-Client-Verify` 归 orbweb 所有。** 只要这个口在问客户端要证书,入站的两份同名头**先删掉**再写我们这份(所以它不受 `proxy_headers` 开关影响:开了 `client_auth` 就是要这个身份,而客户端地址是另一件事)。客户端没给证书时只发 `X-SSL-Client-Verify: NONE`,让后端能分清「没问」与「问了没给」—— 后者是 `off` 的口,两个头都不发。subject 用 openssl 的 RFC 2253 打印(和 nginx `$ssl_client_s_dn` 同一套 flag):最具体的字段在前、短字段名(`CN=bot,O=lab`),值里的 `,+"\<>;`、控制字节(包括换行)都转义,非 ASCII 字节写成 `\E4\B8\AD` 这样的 `\XX` —— 所以它一定是合法的 header 值。真遇到写不进 header 的值(不该发生)会 warn 一句,访问行里的 `mdn=` 仍然带着那个 subject。
- **只收十种签名。** 问客户端要证书时,`CertificateRequest` 里会写「我接受哪些签名」。链进来的 openssl 4.1 默认会塞 33 项(末尾十二项是 SLH-DSA),而 **LibreSSL 对签名算法表有个 32 项的硬上限**:超了直接回 `decode_error`,连接死在握手里,一个字节 HTTP 都不会发 —— 撞上它的是 macOS 自带的 `curl`(TLS 栈是 LibreSSL,见 [libressl/portable#1446](https://github.com/libressl/portable/issues/1446)、[egao1980/http-server-protocol#91](https://github.com/egao1980/http-server-protocol/issues/91))。所以这个口自己声明一份:RSA / RSA-PSS / ECDSA × SHA-256/384/512,加 ED25519,共十项。后量子客户端证书是**故意不收**的(现在没有 CA 在签这种客户端证书;真要收,得把这份表加宽,并等客户端追上来)。`client_auth: off` 的口不发这个请求,它自己的握手照旧用 openssl 的默认表。
- **一条连接一个身份。** 证书是连接上的东西,h2 上多路复用的每条流读到的都是同一份,所以「同一连接的不同请求换身份」这件事在这里不存在。
- **会话复用绕不过这道门。** 复用的握手确实不再问一次,但这个口给不出可复用的会话:`server` 侧 `set_num_tickets(0)`(TLS 1.3 没有票可发),而 openssl 默认不替服务端开 session cache(没有 id 可复用)。`tmp/mtls_check.sh` 里连打两次连接验的是这一条。
- 静态站点同样记 `mtls=` / `mdn=`(日志与握手无关),只是没有后端可转那两个头。

## 外部鉴权(`auth_request`)

一道闸:每个请求先问一个外部服务,它回 2xx 才放行。键写在 location 上,值是一个绝对 URL,或者带 `url:` 的一小段。

```yaml
locations:
  - path: /app/
    upstream: app
    auth_request: http://127.0.0.1:9000/verify        # 简写
  - path: /admin/
    upstream: admin
    auth_request:
      url: https://auth.internal/verify
      timeout: 2s                                     # 默认 1s
      pass_headers: [X-Auth-User, X-Auth-Roles]       # 鉴权服务说的「这是谁」,转给后端
      ca_file: pki/auth-ca.pem                        # 仅 https:只信这份根
```

- **它排在四道本地闸之后,是第五道。** 顺序是 `limits.rate`/`limits.concurrent` → `ai_proxy` 的客户端密钥 → `basic_auth` → `access:`,最后才是 `auth_request`。理由很直白:前四道全在本地(查表、bcrypt、前缀树、内存里比密钥),本地能答的请求不该为它花一次网络往返;而被 `access:` 挡掉的地址,更不该替它去敲鉴权服务的门。
- **缓存绕不过它。** 这道闸跑在 `request_filter` 里,而响应缓存的读取在 pingora 的回源路径上(在此之后),所以存着的答话不能替这道闸背书:`tmp/auth_check.sh` 里先把一发 200 存成 `HIT`,再撤掉 `X-Api-Key` 让鉴权服务改口,客户端读到的是那个 403,不是存着的 200。
- **连不上必拒。** 连接失败、超时、读到一半断了 → 客户端看到 **502**,原因写 error log,访问行 `auth=502`。这道闸的全部作用是让「没过鉴权」成为拿不到后端答案的唯一原因;超时放行等于把鉴权服务挂掉变成一次全站开放。`timeout:` 是**每一段**(连接、写请求、读响应)的上限,默认 1 秒 —— 它站在所有后端前面,它慢整站就跟着慢。
- **非 2xx 是鉴权服务在说话,所以原样透传**:它的状态码、它的头、它的体一起出去(`WWW-Authenticate`、`Location`、`Set-Cookie`、解释拒绝原因的那个 body 都是要客户端看得见的)。只有逐跳头与 framing 归 orbweb:`Connection`/`Keep-Alive`/`Transfer-Encoding`/`Upgrade`/`Content-Length` 按实际转出的字节重写,`Server` 与 `Date` 由 orbweb 盖自己的。体最多转 **64 KiB**,超出的部分不读也不转(否则一个跑飞的鉴权服务能让每个请求替它缓冲一整条流),并 warn 一句。
- **问它的是 `GET`,不带请求体。** 客户端的体一个字节都不转:转发体要先把整个体收下来(或者把流拆开喂两处),而这个闸前面就是流式回源与 `max_body_size`。方法、路径、头够它判断「这条请求能不能进」了。
- **它看见的是原请求的头,除了逐跳那几格**(`Connection`、`Keep-Alive`、`Proxy-Connection`、`TE`、`Trailer`、`Transfer-Encoding`、`Upgrade`、`Expect`、`Content-Length`、`Host`)。`Content-Length` 与 `Expect` 不是洁癖:带着一个「说有一个体而这里没有」的头过去,鉴权服务会等一批永远不来的字节。`Host` 换成鉴权服务自己的 authority。要收窄就在鉴权服务自己那边收,配置里不给白名单 —— 鉴权服务读什么头不是这里能穷举的,白名单会让一半真实部署配不起来。
- **`X-Forwarded-Method` / `-Uri` / `-Proto` / `-Host` 一律改写**,客户端送来的同名头先丢掉。子请求问的是 `/verify`,所以鉴权服务只能靠这四格知道真实的方法、路径、是不是 TLS、客户端要的是哪个名字;让客户端自己声明这些,这道闸就白装了。判定地址(经 `real_ip_from` 之后)照 `proxy_headers` 的规矩追加进 `X-Forwarded-For`。这四格与 `proxy_headers` 开关无关。
- **`pass_headers` 是鉴权服务 → 后端的请求头**(相当于 nginx 的 `auth_request_set` + `proxy_set_header`,不需要写变量)。列在里面的名字**无条件先删**入站的同名头,再写鉴权服务给的值 —— 它没回这个头的时候,留着客户端那份比一个都没有更糟:那等于允许客户端自报身份。没有后端的 location(静态、`return`)上没有东西可转,这一格在那里只是惰性。
- **地址在每次新建连接时解析**(`X-Forwarded-*` 之外唯一可能出网的一步),不做缓存:池里命中时根本走不到这一步,而缓存 DNS 就得自己决定 TTL —— 鉴权服务换地址时宁可慢这一跳。`orbweb check` 不查 DNS(预检不能依赖外网)。
- **`https` 上必须写域名**,证书按名字校验,IP 字面量没有可校验的名字;`http` 上写 `127.0.0.1`、`[::1]` 是正经写法(sidecar 就长这样)。默认用系统信任库;私有 CA 上的鉴权服务写 `ca_file`,它同时是校验用的根列表(和 `upstreams.*.ca_file` 一样在加载时读进内存,所以 reload 会读到换掉的根)。**没有** `verify_cert: false` 这种开关:自签的根直接写进 `ca_file` 就够了。
- 只有 location 级,没有站点级:要整站就写在 `path: /` 那一条 location 上(location 是按前缀匹配的,那一条就是全站)。它是一道闸,不是一个动作 —— 光有它的 location 仍然要写 `upstream`/`return`/`root` 之一。

和两个比较对象的差别值得写清:nginx 的 `auth_request` 打的是**站内**的一条 location(`auth_request /_auth`),要问外部服务得再写一条 location 指过去;orbweb 直接写绝对 URL,不做站内 subrequest,也就没有「鉴权 location 自己也配了 `auth_request`」这种递归。Traefik 的 `forwardAuth.authResponseHeaders` 把鉴权响应头转给**客户端**,这里的 `pass_headers` 转给**后端**。

## 跨源请求(`cors`)

键在 location 上(`locations[].cors`),没有站点级 —— 和 `auth_request` 同一条理由:要整站就写在 `path: /` 那一条上。整块不写就是**一个 CORS 头都不盖**,预检也不在这里答(照旧当成一个普通的 OPTIONS 回源)。

- **预检由 orbweb 答 204,不回源。** 形状是 `OPTIONS` + `Origin` + `Access-Control-Request-Method`,三样齐全才算预检;少了后两者的 `OPTIONS` 是一个真想问 OPTIONS 的请求,该回源由后端答。答话里 `Allow-Methods` / `Allow-Headers` / `Max-Age` / `Allow-Credentials` 按配置与它报上来的名字给,体是空的。
- **预检排在凭据类闸之前,这是功能不是省事。** `basic_auth`、`ai_proxy` 的客户端密钥、`auth_request` 都要凭据,而浏览器发预检时**不带** `Authorization`,也不带它打算发的自定义头(只在 `Access-Control-Request-Headers` 里报名字)—— 让预检过那道门,等于每次跨源调用先撞一次 401。限速与准入照算:预检是真实请求,花真实算力,而被封的地址也不该白拿一份答话。
- **源、方法或报上来的头名有一样不在表里 → 403,且不盖任何 CORS 头。** 浏览器那边看到的是「预检被拒」,访问行上是一个能对上的 403;回一份 204 再让它自己猜为什么没有 `Access-Control-Allow-Origin`,是给自己找案子查。
- **实际请求只在源被允许时盖头**,而且**状态码不参与判断**:401、403、502 上也照盖。少了这一条,一个跨源的前端在 401 上只看得见「CORS 错」,永远读不到「要登录」这个答案。源不在表里就一个头都不盖,状态码也不变 —— 让浏览器去拒,拒的理由写在它的控制台里。
- **回具体源时必带 `Vary: Origin`,而且缓存键自动带上 `Origin`。** 缓存键本来是 `scheme://host/path?query`,里面没有 Origin:存下 A 源的那份就会发给 B 源,浏览器把 B 拒掉,而日志里一切正常。所以配了具体源的 location 会自动按 Origin 分份(不需要再写 `cache.vary: [Origin]`);配 `*` 的所有源同一份答话,既不 Vary 也不分份。
- **`credentials: true` 与 `origins: ["*"]` 在 `check` 里就互斥**,不是运行期 warn:浏览器见到 `Allow-Origin: *` 又带凭证会直接判失败,那种配置写出来就是死的。同理拦:带尾斜杠或带路径的源(浏览器发来的 `Origin` 永远没有,写了就永远匹配不上)、`*` 与具体项并列(留着一个具体项只会让人以为它在收窄)、空列表、不是 token 的方法名或头名。
- **`headers` 空表就是「预检不许任何自定义头」**,不是「不管」;要放开写 `headers: ["*"]`,那时答话回的是客户端报上来的写法。
- 没有 `expose_headers`:要让前端读后端自己的响应头,直接写 `response_headers`(那一格管的是所有出站答话,不需要为跨源再开一条平行通道)。

本地夹具 `tmp/cors_check.sh`(50 项,2027-01-02):预检的六种答法(同意、源不在表、方法不在表、头名没报过、通配方法、通配头)、`basic_auth` 之后预检仍是 204 而 401 上仍有 `Allow-Origin`、两个源各自 MISS 而同一源第二次才 HIT(这条是缓存键的证据)、预检也吃限速、被封地址拿不到答话。

## WebSocket 与其它 `Upgrade` 隧道

没有开关:请求带 `Connection: Upgrade` + `Upgrade: <协议>`,后端回 **101**,orbweb 之后把这条连接双向原样搬过去。
本地夹具 `clientsim/` 第 20 条钉住这一条(2026-12-30 实测):后端裸写 `HTTP/1.1 101 Switching Protocols` 之后,
升级再发的字节原样回显、访问行 `status=101`、不刷 ERROR;后端不回 101 时就是一次普通请求(实测 404,
不会有半个 101)。所以 WebSocket 之外,任何走 `Upgrade` 的协议都是同一条路。

orbweb **不解析帧** —— 不看 opcode、不解掩码、不重组分片,它搬的是字节。帧的规矩是客户端与后端之间的事;代价是 orbweb 也就不用懂某个具体版本的 WebSocket。

握手之前,站点规则一条不少地照常跑:`access:`(拒绝就是普通 403,不会先给一个 101)、`limits`(含 `concurrent`:许可在**隧道结束**时归还,不是 101 写出去时 —— 否则一条长连接就把额度吃干)、Basic Auth、`real_ip_from`、`request_headers` 与 `proxy_headers`(转发的 `X-Forwarded-For` 照追加)。

握手之后:

- **日志与指标**:隧道没有响应体,`101` 就是这次会话的全部 HTTP,所以访问日志的 `status` 是 101,指标落在 `status_class="upgrade"` 而不是 `err`(见 [10-metrics.md](10-metrics.md))。`sent`/`recv` 是隧道字节数,`total_ms` 是整条隧道的长度 —— 这一行在隧道结束时才写,不是握手时。
- **空闲会被 `read_timeout` 掐断**:后端方向的空闲就是一次不来的读,所以 `upstreams.*.read_timeout`(默认 30s)对隧道生效。WebSocket 站点的这个值必须大于客户端的 ping 间隔,否则一条安静的连接会在 30 秒被拆掉。同一批后端上隧道与 API 想要两个值时,给隧道那条 location 写 `read_timeout` 就行(它盖过 upstream 的那一份),不必再挂一个指向同一批后端的 upstream 名字。
- **热加载不断已有隧道**:站点改动 reload 之后,旧隧道继续搬字节,新请求用新表。正常重启会中断长连接;超过停机等待时间的隧道会被 abort。
- `cache:` 的位置照常隧道:1xx 不可缓存,握手不会被当成一个可以复用的响应。

**HTTP/2 上没有这件事**:`Connection` 与 `Upgrade` 是连接专用头,h2 里不允许出现,所以 h2 连接上一个写着 `Upgrade: websocket` 的请求就是普通 GET(后端看到什么就回什么,orbweb 不报错也不隧道)。浏览器为 `wss://` 在 ALPN 里给的是 `http/1.1`,orbweb 的 ALPN 是 `h2, http/1.1`,所以 wss 落在 HTTP/1.1 上正常工作;在 h2 上跑 WebSocket 的 RFC 8441(extended CONNECT)未实现,列在 [11-roadmap.md](11-roadmap.md)。

端到端断言在 `tmp/ws_check.sh`(45 项):握手与转发头、101 之后双向字节(含 66000 字节这种一帧装不下的、分片的、ping/pong)、`concurrent` 的归还、ACL 拒绝、reload 前后、`read_timeout` 掐断、TLS 上 h1 隧道与 h2 不隧道。

## AI API 代理(`ai_proxy`)

把「转发到某个 OpenAI 兼容网关」这件事收进一条 location,而不是让运维自己拼 `upstream:` + `rewrite:` + 头改写。字段的权威口径见 [03-config-reference.md](03-config-reference.md) 的 `locations[].ai_proxy`,方案与逐项实测见 [14-ai-api-proxy.md](14-ai-api-proxy.md)。

```yaml
locations:
  - path: /openai
    ai_proxy:
      base_url: https://gateway.example.com/v1   # 主机必须是域名(要验证书)
      upstream_api_key_env: AI_UPSTREAM_KEY      # 发给上游的凭据在哪个环境变量里
      client_api_key_env: AI_CLIENT_KEY          # 客户端要带哪个变量的值才算自家客户
```

- 一条字段做三件事:**客户端闸门**(Bearer 不对就 401,响应体是 OpenAI 的 `error` 形状;上游一个字节都收不到,因此不产生计费)、**凭据替换**(上游看到的是网关自己的那一份,客户端那一份不会替它带上去)、**前缀映射**(`base_url` 写了前缀才改写:`/openai/chat/completions?x=1` + `…/v1` → `/v1/chat/completions?x=1`,接缝处恰好一个 `/`,query 原样;`base_url` 不带前缀就原样转发,访问日志留客户端打的那一条)。
- 两把密钥都只写**环境变量名**,配置文件里没有密钥;值在 orbweb 进程的环境里,启动时读一次。替换模式缺值 → 503,绝不退化成透传(那等于把「谁都能用」当成配置意图)。`client_api_key_env` 不给就是透传站点:谁连上都能用,客户端那一份原样发上去。
- 回源池由 `base_url` 编译出来,几件事由构造保证:**只尝试一次**(不重试,POST 不会被重放到第二个网关)、必须验证书、SNI 取 `base_url` 的主机、`read_timeout` 默认 5 分钟(推理模型能在第一个字节之前静默一分钟以上;location 上写了就覆盖)。
- 流式响应提前转发:第一个事件不等第二个(实测 `starttransfer` 毫秒级而整条流跑满上游节奏)。上游途中掐断时客户端看到的就是截断本身 —— 网关不补 `data: [DONE]` 那样的成功结尾,也不在半个流后面接一个 JSON 错误体,真实原因写在访问日志的 `err=` 里。
- 生效方式与 `upstream:` 同级(见 `docs/03` 的字段表):这一条 location 的增删与 `ai_proxy` 的改动要正常重启,因为回源池的名字是 `ai#<站点>#<下标>`,热加载不接受新的上游名。
- 失败路径的实测数字(静默到 `read_timeout`、流到一半断、客户端提前取消)在 [14-ai-api-proxy.md](14-ai-api-proxy.md) 的「第 5 步的落地进度」;端到端夹具是 `tmp/ai_check.sh`(31 项断言,macOS 与 Linux 各跑过一遍)。

## 响应缓存

开关两层:`server.cache.max_bytes`(`256m`,`0` 关掉整个缓存)+ location 的 `cache: true` 或映射形式(`default_ttl` / `max_ttl` / `stale_while_revalidate` / `vary`)。只有 `upstream` location 有缓存策略:`return` 或 `root`/`alias` location 上写 `cache` 会被 `check` 警告 `cache has no effect here`,并在建表时丢弃。`cache.default_ttl > cache.max_ttl` 是配置错误。

请求侧准入(`cache_eligible`):方法必须是 `GET`/`HEAD`,且请求**没有** `Authorization`。不满足时连查找都不做。带凭据的请求整体排除是刻意的:匿名请求存下的条目不该交给一个上游本来会不同应答的客户端。

缓存键:`{scheme}://{Host}{path}?{query}`。query 参与身份且不做任何规范化(`?a=1` 与 `?a=1&b=2` 是两条);`Host` 不同是两条;同一后端同时挂 http 与 https 时,scheme 让两者不串。

配了 `cache.vary` 的 location 在这半截之后再接一半:本请求在这些头上的取值(`名字=值`,用 `\x01` 分隔,没发这个头记成 `-`,所以「不带 `Origin`」自己是一档而不是空值那一档)。同一 URL 的不同变体因此各存各的,互不覆盖;purge 匹配的是前一半,一次调用带走这个 URL 的全部变体。

响应准入(`cache::decide`),按顺序判:

| 条件 | 结果 |
| --- | --- |
| 请求带 `Authorization` | 不存 |
| 状态不在 `200 203 301 302 304 307 308 404 410` | 不存(RFC 9111 可启发缓存的集合,去掉 204/206,加上常用重定向) |
| 有 `Vary` | 它点名的头全在 `cache.vary` 里 → 存;否则不存。`Vary: *`、空 `Vary`、非 ASCII 的值都算点名的头没被覆盖 → 不存 |
| `Cache-Control: no-store` 或 `private` | 不存 |
| `s-maxage`/`max-age`/`Expires`/`default_ttl` 四者皆无 | 不存(`OriginNotCache`):没有任何东西说过这份响应能放多久 |
| `no-cache` 或 `must-revalidate` | **存**,但新鲜期为 0,每次复用都回源校验(校验命中就是 304,省的是 body 不是往返) |
| 有 `s-maxage` | 用 `s-maxage`(共享缓存的生命期,压过 `max-age`) |
| 只有 `max-age` | 用 `max-age` |
| `max-age`/`s-maxage` 都没说,但有 `Expires` | `Expires` **单独**决定新鲜度,`default_ttl` 不参与 —— 所以它既能抬高也能压低。已过期或解析不出来按 RFC 9111 当「已过期」→ 不存。`Cache-Control` 说过话时 `Expires` 完全不参与 |

新鲜度取 `s-maxage` → `max-age` → `Expires` → `default_ttl` 的第一个存在者,最终新鲜期 = `min(ttl, max_ttl)`;`no-cache`/`must-revalidate` 时强制为 0。

两个过期窗口分开算,数值都是「上游说了听上游的,没说用 location 的」,再 `min(max_ttl)`(条目本来就不会比 `max_ttl` 更老):

- `stale-while-revalidate`:过期之后照发旧体,同时有一个请求在后台重新拉。上游慢,客户端不等。
- `stale-if-error`:上游报错(连不上、超时、5xx)时发旧体,而不是把故障转给客户端。窗口从**过期那一刻**起算,不是从写入那一刻(两个窗口都是),所以 `max-age=1h, stale-if-error=1d` 的对象在写进去 25 小时之内都还能替一个挂掉的上游答话。

响应里的 `must-revalidate`、`proxy-revalidate`、`s-maxage` 是覆盖指令,两个窗口一起关(RFC 9111 §4.2.4:发过期体就是没跟上游核对过;§5.2.2.9:给了 `s-maxage` 的共享缓存不许用这两个扩展)。

大小与淘汰:body 超过 `server.cache.max_object_size`(`4m`)→ 照常流给客户端但不存(每次都 MISS);单条超过 `server.cache.max_bytes` → 拒收;预算满 → 插入**之前**淘汰最久未用的条目(所以刚写进去的那条不会立刻被自己挤掉)。整存整取:最后一个字节到齐才可见,第一个读者承担完整回源。

`X-Cache` 只在开了 `cache` 的 location 的**上游响应**上出现,五种取值:

| 值 | 什么时候 |
| --- | --- |
| `HIT` | 命中且新鲜,直接发存量 |
| `MISS` | 查了没有;或上游在回程把它判成不可缓存;或条目过期后重新取到全量 |
| `STALE` | 命中的是过期条目,直接把过期体发给客户端:在 stale-while-revalidate 窗口内、后台正在刷新,或上游报错而条目还在 stale-if-error 窗口里 |
| `REVALIDATED` | 命中的是过期条目,回源校验拿到 304 |
| `BYPASS` | location 开了缓存,但这个请求没资格用:方法不是 GET/HEAD,带了 `Authorization`,或请求自己说 `Cache-Control: no-cache` / `max-age=0`(浏览器刷新就是后者,RFC 9111 要求回源确认) |

可验证的表述:

- 上游回 `Cache-Control: max-age=60`,同一 URL 第一次 `X-Cache: MISS`,第二次 `X-Cache: HIT` 且带 `Age`(秒,存量年龄),后端侧的请求计数不再增加。
- `no-store` / `private` / `max-age=0`(无 `default_ttl`)/ 带 location 没覆盖的 `Vary` / 状态 500:每次都 `MISS`。
- 上游回 `Vary: Origin`、location 写 `cache: {vary: [origin]}`:`https://a.test`、`https://b.test`、不带 `Origin` 三档各自 `MISS` 一次再各自 `HIT`,后端一共只被取了三次,每档 HIT 时拿到的是自己那份 body。同一个响应换成 location 没写的 `Accept-Encoding`,或换成 `Vary: *`:每次都 `MISS`。
- 上游回 `no-cache` + `ETag`:第二次 `X-Cache: REVALIDATED`,后端计数 +1 但 `fetches` 不变(证明是 304 而非重新取体)。
- 上游回 `max-age=2`、随后整个进程停掉:location 写了 `cache: {stale_if_error: 600s}` 的那条得到 `X-Cache: STALE`(旧 body、带 `Age`);上游自己说 `stale-if-error=600` 的那条,即使所在 location 没配窗口也得到 `STALE`;同一条响应再加 `proxy-revalidate` 就变 502,两个窗口都没配的 location 也是 502,没存过东西的 URL 同样是 502。
- 带 `Authorization` 或 `POST`:每次都 `BYPASS`,且不会污染缓存(随后匿名请求仍 `MISS`)。
- 请求带 `Cache-Control: no-cache` 或 `max-age=0`:即使有新鲜条目也 `BYPASS` 回源,条目本身留着,下一个普通请求照样 `HIT`。
- 没开 `cache` 的 location、`return` location、静态文件响应:根本没有 `X-Cache` 头。
- `clear_response_headers: [x-cache]` 能去掉它 —— `X-Cache` 在头改写**之前**写入,就是为了让改写能删掉它。

命中响应由 pingora 生成:插入 `Age`,响应版本按存储时的 h1.1 处理,缺 `Content-Length` 时补 `Transfer-Encoding: chunked`。`response_headers` / `clear_response_headers` 对命中响应同样生效(`response_filter` 在命中路径上也会跑)。

存储有两个后端。`server.cache.dir` 没配就整份在内存里,重启即空;配了则 body 落成该目录下的文件(键、meta、URL 文本仍在内存的索引里,所以命中判定不多花一次系统调用),重启读回来 —— 启动日志里那条 `cache: N stored responses (B of M bytes) read from <dir>` 说的就是读回了几条。落成文件的写入是「临时文件写完再改名」,而临时文件是**一次写一个名字**(收集中与回源校验改写整份文件时都从同一个发号器取号):同一个键的两次写不会挤进同一个临时文件,也就不会有一个写者把另一个还没写完的那份改名走、再按自己没写出去的那份给索引定价 —— 那种文件下一个读者只会当成坏文件丢掉。所以读者要么看到完整的 body、要么什么都看不到;没写完就被放弃的那一次(上游中途断了、客户端挂断、`write_body` 报错)由这个写入句柄的 `Drop` 当场把临时文件删掉 —— 索引里没有它,purge、淘汰、预算都碰不到它,而 `<dir>/tmp/` 的清扫只在新进程启动时跑一次,不删就得攒到下次重启。不做 fsync,掉电可能丢最后写入的几条。读回时解析不了的文件、以及存储的 `Content-Length` 与文件里 body 长度不符的文件,当场删掉(启动日志末尾的 `N unreadable files dropped`)。

开不开这个键,吞吐上看不出来:同一个 4 KiB 对象、同一个上游、同一个预算,`cache`(内存)与 `cache.dir`(文件)两格同轮对比,keepalive 52 110 对 49 877 RPS(−4.3%),而这一格自己的轮间散布是 ±8%(同一格三次独立跑 48 144 / 51 616 / 52 110),百分位两行一样 —— 见 [WORKLOG.md](../WORKLOG.md) 6.2 的第六轮。**这句话只对跑基准的那台机器成立**:换到部署机(4 核云机,同一格同一夹具只换存储)就拉开了,keepalive 5 938 → 4 113、新建 3 420 → 2 361,都约 −31%(6.2 的第七轮)。容器里量不出来是因为那台机器的页缓存全热,读那个文件基本不要钱。

重建索引只读每个文件的帧(几 KB),不读 body —— body 的长度就是文件大小。2000 个对象、381 MiB 的目录,`open`(扫描 + 反序列化 meta + 建索引 + 预算核对)37.4 ms(release 构建、页缓存已热、macOS/APFS;对照:逐个读整个文件要 58.9 ms,冷缓存下读的是 3 MiB 而不是 381 MiB)。

主动失效有:`POST /cache/purge` 按完整 URL、前缀、站点名,或 `{"all":true}` 清掉这台进程存的全部,见 [07-admin-api.md](07-admin-api.md)。

## 响应压缩

`locations[].gzip` / `brotli` / `zstd` 打开后,回源和静态响应可流式压缩。客户端的 `Accept-Encoding` 质量值、`q=0`、通配符与 `identity` 一起参与协商;只有质量相同的可用编码才按 `br`、`zstd`、`gzip` 顺序选择。缺少该请求头时不主动压缩,非法质量值保守视为不可用。客户端显式排除所有可用表示时返回 406。

压缩发生在写缓存之前。缓存键保存完整的原始 `Accept-Encoding` 字段,包括多行、质量值与缺失状态,避免后端自行选择编码时把不同客户端错误合并;原字段仍原样发往后端。同一语义但拼写不同的请求可以各占一个条目,不以提高命中率牺牲表示隔离。

- 压不压还受压缩器规则约束:内容类型需可压、body 至少 20 字节且所选编码已启用。客户端拒绝的编码不会发送。
- 压过的响应去掉 `Content-Length` 与 `Accept-Ranges`、加 `Transfer-Encoding: chunked`,强 `ETag` 削弱成 `W/"..."`(RFC 9110 §8.8.1,nginx 同样做法),`Vary: Accept-Encoding` 由压缩器加上。
- 因此开了 `gzip` 的 location 认得 `Accept-Encoding` 这个 `Vary` 字段:键里本来就有这一维。否则压缩器给每份可压响应都加上这个 `Vary`,会让压缩 location 一份响应都存不下。
- 后端已经压过的响应原样透传(客户端要的就是那层编码时不再动它)。回源的 `HEAD` 不压:那份响应头是后端自己写的,它说的是什么体就是什么体。`204`/`304` 没有 body,压缩器自己就不接(它的门槛要看 `Content-Length` 与 `Content-Type`,两者都没有)。
- 静态文件(`root`/`alias`)吃同样这三个键,形态有两种。旁边有替身就直接发那一份字节:替身名跟着编码走 —— gzip 是 `index.html.gz`、brotli 是 `index.html.br`、zstd 是 `index.html.zst`,代表 `index.html`。校验符、`Content-Length`、`Range` 全按替身自己算(区间是替身的字节区间,总数也是它的大小),`Content-Type` 说的却是解开来的那个文件,另加 `Content-Encoding: <那一种编码>` —— 这条路不压也不缓冲,构建产物里带上替身就够了。替身是运维自己生成的,orbweb 不比对它和明文谁新:明文换了而替身没重生成,发出去的还是旧的。
- 替身得是个**普通文件**才用:目录(能打开,读到一半才说不,那时长度已经发出去了)、软链接(根目录的包含性是对配置文件点名的那个文件证明的,链接指向哪儿这里没证明过)、设备文件都当作没有,回配置文件本身。一段以上的区间(`Range: bytes=0-1,4-5`)碰上替身也整个发出去(200):编码流拆成 multipart 之后每段都解不开,而信封本身是明文。
- 找哪一种替身由「这个客户端会拿到哪一种编码」定:orbweb 先按三个键与客户端的 `Accept-Encoding` 算出这一档的编码,再去要那个名字的替身。所以三种编码都开的 location 上,旁边只放了 `.gz` 时,brotli 客户端拿当场压的 brotli,`.gz` 与它无关(校验符也是配置文件自己的,不是 `.gz` 的);放了 `.br` 才轮到它。`dcb`/`dcz` 没有替身约定(orbweb 对它们也没有编码器)。
- 没有替身就当场压:同一个压缩器,所以头的变化与回源那条一模一样(chunked、强 `ETag` 削弱成 `W/"..."`、`Vary`),`Range` 仍是明文的区间,压的是那一段。压缩器自己嫌短的片段(那条 20 字节的线在两边是同一条)原样发出去,不为压而压。
- `Vary: Accept-Encoding` 在每一份响应上,包括没压的那一份:缓存看不见这个头,就会把压过的字节发给没要的人。
- `autoindex` 生成的目录列表也压。`return` 的正文不压:那是配置里写的几十字节,压它省不出什么,写在它上面是 warning 并在建表时丢掉。
- 同一个变体的三种形状说同一份话:`200`、`HEAD`、`304` 上的 `Content-Encoding` 与 `ETag` 强弱一致。`HEAD` 走同一个压缩器(它只改头,没有 body 可喂);`304` 压缩器不接(它的门槛看 `Content-Length` 与 `Content-Type`,而 304 两个都没有),所以 orbweb 自己补上同样的 `Content-Encoding` 与弱校验符 —— 缓存拿 304 的头部字段更新存量,说法一变就等于给 gzip 的 body 换上一身明文的说明。`Accept-Ranges` 在压过的响应上被去掉(区间压的是那一段),`.gz` 直发的响应留着它(区间就是 `.gz` 的字节)。回源那条不同:`HEAD` 的响应头由后端自己写,orbweb 不代它改。

可验证的表述(`tmp/cache_check.sh` 的 gzip 一节是回源那条,`tmp/m2_check.sh` 的静态压缩一节是文件这条):

- `Accept-Encoding: gzip` 拿到 `Content-Encoding: gzip`、`Vary: Accept-Encoding`、`Transfer-Encoding: chunked`,没有 `Content-Length`;`curl --compressed` 解出来就是后端写的 JSON(页脚没写完的 gzip 流 curl 会直接报错)。
- 同一 URL 第二次带 gzip 请求 → `X-Cache: HIT`,后端计数不动,解出来还是那份 body。
- `Accept-Encoding: br` → 没有 `Content-Encoding`,而且 `X-Cache: MISS`(它有自己的条目)。
- 后端自己压成 gzip 的那一份被 `Accept-Encoding: br, gzip` 存下之后,只写 `br` 的客户端不会命中它;`gzip, br` 与 `br, gzip` 的原始字段不同,各有缓存条目。
- `deflate, gzip;q=1.0` → `Content-Encoding: gzip`。
- 上游给强 `ETag` → 压缩响应里是 `etag: W/"..."`。
- `gzip: {level: 0}` → `check` error;`return` location 上写 `gzip: true` → warn。
- 静态文件:`Accept-Encoding: gzip` 的 `text/plain` 得到压缩体,解开就是文件本身;`Accept-Encoding: br` 拿到明文的 100 字节,两份都带 `Vary`;旁边有 `side.txt.gz` 时 `/side.txt` 直发那一份(`content-type: text/plain`、`Content-Length` 是 `.gz` 的、`Range: bytes=0-1` 是 `.gz` 的头两字节),两份变体的 `ETag` 互不顶替(明文那份的 tag 换不来 gzip 的 304);直接下载 `/side.txt.gz` 不会被压第二次;2 字节的文件不压也不带 `Vary`;目录列表压;压缩器嫌短的那一段原样到达。
- 没配 `gzip` 的静态 location 一个 `Vary` 都不写。

## 响应头改写与 `clear_*`

所有响应先带上 `Server: orbweb` —— 回源的响应本来带的是后端的名字(`gunicorn/21.2`,后端爱写什么写什么),pingora 自己那几张错误页本来写 `Server: Pingora`,orbweb 生成的那些本来一个字都不写。写在头改写**之前**,所以 `clear_response_headers: [server]` 能把它整个去掉,`response_headers: {server: ...}` 能换成别的名字。管理口的每一个响应(包括 `/ui/` 与没匹配上的 404)带同一个头。

**orbweb 自己作答的响应带 `X-Orbweb-Request-Id`**(拒绝、跳转、`return`、认证挑战、pingora 那几张错误页),值就是访问行的 `rid=`(16 位十六进制)。名字故意不叫通用的 `X-Request-Id`:后端自己写的那个不该被我们顶掉,两个 id 并存才有用。透传的上游响应与静态文件的字节体**不带**它 —— 那些不是 orbweb 写的响应。所以「这一发是我们自己答的」在日志里读 `rid=`、在客户端读这个头,两边说的是同一发请求:对方报一个 500 过来,拿这个号 `grep` 访问行就够了,不必再靠「时间 + IP + UA」猜是哪一行。

上游响应(`response_filter`,1xx 响应头不参与):

1. 开了缓存的 location 写 `X-Cache`。
2. `clear_response_headers`:按名字删除。
3. `response_headers`:按名字替换。

所以 `clear_response_headers: [server]` 与 `response_headers: {server: "edge-1"}` 同时写,结果是 `server: edge-1`;只写 `clear` 就是一个 `Server` 都不发。

orbweb 自己生成的响应(`return`、静态文件、autoindex、目录补斜杠 301、rewrite 跳转)走 `apply_location_headers`,因为 `response_filter` 只看得到上游响应。它带 nginx 的状态过滤:只在 `200 201 204 206 301 302 303 304 307 308` 上应用,其它状态一个都不加 —— 但 `Server` 在状态过滤之前写,所以 403、429、404 也带。

改不到的三处,都发生在 orbweb 的钩子跑起来之前:

- 请求头解析不出来(最常见的是拿 TLS 客户端连明文口:`curl https://host:80`)→ pingora 自己写 400,带 `Server: Pingora`。
- `CONNECT` → pingora 自己写 405(`allow_connect_method_proxying` 没开),同样带 `Server: Pingora`。它的 `SERVER_NAME` 是编译期常量,没有配置入口。
- 管理口上同样的解析失败由 hyper 兜底,那张响应**一个头都不带**,自然也没有 `Server`。

`101 Switching Protocols` 带 `Server: orbweb`(隧道上客户端只看得到这一份头,不盖就等于把后端的名字带满一整条连接),但它不吃 `clear_response_headers` / `response_headers` —— 那套改写针对的是响应,这是一次握手。

`respond_with` 自己拼的头(`Location`、`WWW-Authenticate`、`Retry-After`)若含非 ASCII 字节会被 percent-encode;值非法到无法构造头时响应照样发出,并 `warn` 一条 `response header ... rejected`。

## 错误码对照

| 触发 | 状态 | 备注 |
| --- | --- | --- |
| Host 没命中任何站点 | 404 | 无站点可记,用 `server.access_log`;正文 `no site serves host=<客户端送的名字>`。`server.unknown_host_action` 可改成 `reject` / `redirect_https`,见「域名分配」 |
| 没有 location 命中 | 404 | |
| 只写 `rewrite` 的 location,重写链回到原地 | 404 | 没有任何内容处理器会答它 |
| rewrite 链第 10 跳未收敛 | 500 | 并 `warn` |
| location 的 `upstream` 名字没有对应的池 | 500 | 理论上只在池构建失败时出现 |
| 池里一个后端都没有 | 502 | |
| `limits.rate` 超限 | `limits.status`(默认 429) | 带 `Retry-After`,body `rate limit exceeded\n` |
| `limits.concurrent` 超限 | `limits.status`(默认 429) | 带 `Retry-After`,body `too many concurrent requests\n` |
| Basic Auth 缺凭据或口令错 | 401 | 带 `WWW-Authenticate` |
| `access:` 拒绝 | 403 | |
| 静态文件能 stat 不能读;autoindex 目录不可读 | 403 | |
| 静态 location 收到非 GET/HEAD | 405 | |
| `Content-Length` 超过 `max_body_size` | 413 | chunked 不拦 |
| 静态文件前置条件失败(`If-Match` 不匹配、`If-Unmodified-Since` 早于 mtime) | 412 | 带当前 `ETag` 与 `Content-Length: 0` |
| `Range` 无解 | 416 | 带 `Content-Range: bytes */<大小>` |
| 上游连接超时、TLS 握手超时、上游读/写超时 | 504 | |
| 其它上游侧失败(连接被拒、TLS 错误、非法上游响应、`next_upstream.statuses` 重试用尽) | 502 | |
| 上游正常返回的状态(含它自己的 500/503) | 原样透传 | orbweb 不改写上游状态 |
| 下游写错误、读错误、连接被关闭 | 不发响应 | 日志里状态取已写出的响应头,否则取上下文值 |
| 下游读超时、下游**写**超时 | 408 | 写超时(响应头或体写不出去)不补发第二条响应:对端刚证明它不读,再写一遍只会把写超时再耗满一次 |
| 其它下游侧错误 | 400 | |
| 内部/未分类错误 | 500 | |

映射在 `fail_to_proxy`:先认 `HTTPStatus(code)`(即 `next_upstream.statuses` 丢弃后重试用尽的那条路,原码回给客户端),否则按错误来源(Upstream / Downstream / Internal)分类。所有 5xx 与 4xx 都由 pingora 预生成的错误应答给出(空 body、`Content-Length: 0`),不带 location 的 `response_headers`。

## 访问日志

写在 `logging` 阶段,**每个请求一行**(每种格式各一行),包括还没命中站点就被拒的请求。状态码取「已经写给客户端的响应头」(忽略 1xx),没有才取流水线内部记录的值 —— 上游中途断流时客户端已收到 200,日志就写 200。

站点用 `site.access_log`,没命中站点时用 `server.access_log`;`enabled: false` 时整条日志跳过。

### text 格式

```text
[2026-12-23 10:11:12 +0800] 203.0.113.7:52413 - alice "GET /a?b=1 HTTP/1.1" 200 1043 "https://ref/" "curl/8.9" rid=0123456789abcdef listener=web host=app.example.com hostmatch=name site=app location=/api upstream=app backend=10.0.0.11:8080 rt=0.014 ut=0.011 recv=17 attempts=1 mtls=-
```

**时间在最前面,而且写成 `2026-12-23 10:11:12 +0800`**,这两处是这一行偏离 nginx `combined` 的地方:JSON 格式的第一个键也是 `time`(RFC 3339,同样是年月日在前),两种格式同一个口径;而日志文件是按时间读、`tail`、`sort` 的,时间打头之后 `cut -d' ' -f1-3` 和裸 `sort` 都不用先算字段位置,月份名也不用去查那张只有英文的表。其余前段仍是 `combined` 的形状,后段是 `key=value` 尾巴:

| 字段 | 含义 |
| --- | --- |
| `[time]` | **请求结束时**取的时间,`2026-12-23 10:11:12 +0800` 这种年月日时分秒的写法(不是 nginx `$time_local` 的 `23/Dec/2026:10:11:12 +0800` —— 月份名只有英文的,而且裸 `sort` 排不了) |
| `client` | 客户端地址,与 ACL/限速看到的地址一致(IPv4-mapped 已还原)。直连时带端口(`ip:port`);`real_ip_from` 报来的地址**不带端口** —— 那个端口是前置自己那条连接的源端口,跟报来的地址配不成一对 |
| `-` | 固定占位 |
| `user` | Basic Auth 用户名,未认证是 `-` |
| `"METHOD path proto"` | 请求方法、`path?query`(**rewrite 前**)、协议版本 |
| `status` | 实际发给客户端的状态码。**客户端在响应写出去之前就撤走 ⇒ `0`**:一个字节的响应都没发出去,不该记成 400 或 500。h1 的 `ConnectionClosed`/`ReadError`/`WriteError` 与 h2 的撤流(`H2Error`,pingora 的 catch-all)都归这一条;真的 h2 帧违规在 `err=` 里仍然看得见 |
| `sent` | 发给客户端的 body 字节数(不含响应头) |
| `"referer"` `"user_agent"` | 请求头原值,缺失是 `-` |
| `rid=` | 这一发请求的编号,16 位十六进制,写在 `key=value` 尾巴的最前面。我们自己答的响应同值写在 `X-Orbweb-Request-Id` 里(见「响应头改写」),所以对方报一个错就能直接 `grep` 到那一行。号是**进程内单调计数**混出来的,不是连续号,读不出流量;升级期间新老进程写同一份日志,号里带上进程自己的一半,所以两边不会撞 |
| `raw_target=` | **只在归一化改过请求路径时出现**:客户端原样发的 `path?query`(`//admin`、`/%2e/admin` 这类)。正文里引号那一格是归一化之后、rewrite 之前的形式,那才是门禁、文件映射与后端真正读到的;这一格保留原样,免得排障时看不见客户端到底发了什么 |
| `listener=` | listener 的 `id` |
| `host=` | **客户端要的那个名字**:`Host` 头原值(h2 没有 `Host` 时取绝对 URI 的 authority),不折叠大小写、不去端口,超过 253 字节截断;两者都没有是 `-`。站点是按它选的,所以 `site=catchall` 只有配上这一列才知道是谁要的。值里的**空格写成 `\x20`** —— `Host: a b` 是合法报文,而空格是这一行的分隔符,原样写出去会把后面每一格都往后挪一位 |
| `hostmatch=` | 站点是**怎么**选中的:`name` = `server_names` 里 exact/wildcard/regex 命中;`catchall` = 本口的 `default_site`(或名字写成 `*` 的站点)接走;`-` = 根本没有站点答这一发(站点之前就被答掉,或 `unknown_host_action: reject` 在边缘拒了)。兜底站点的职责是「没人认领的名字」,所以「已配置的域名自己回了 404」与「这个名字根本没人配」必须分得开 —— 光看 `site=` 分不开 |
| `site=` | 站点名,未命中站点是 `-` |
| `location=` | 生效 location 的 `path`(**配置里的模式本身**,不是命中后的路径),未选是 `-`;与 `host=` 同一条:空格写成 `\x20`,配置里写 `path: /sub dir/` 也不会多占一列 |
| `upstream=` | upstream 组名,没走上游是 `-` |
| `backend=` | 最后一次尝试的后端 `ip:port`,没走上游是 `-` |
| `rt=` | 总耗时,秒、毫秒精度(nginx `$request_time`) |
| `ut=` | 所有后端尝试累计的耗时,秒(包括没产生响应头的尝试) |
| `recv=` | 客户端发来的 body 字节数 |
| `attempts=` | 后端选择次数(含被 `next_upstream` 丢弃的重试),没走上游是 `0` |
| `auth=` | **只在配了 `auth_request` 的 location 上出现**:`ok` = 鉴权服务回了 2xx;数字 = 它回的那个非 2xx(也就是客户端读到的那个状态码);`502` = 没问到(连不上、超时、读到一半断了)。`status` 已经带着那个数字,这一格说的是**哪一道闸**给的:`auth=ok` 配一个 200 是别处读不出来的信息 —— 有一方看过这条请求并为它作保 |
| `mtls=` | 这一发的**客户端证书**结果:`-` = 这个口根本不问(`listen[].tls.client_auth: off`,绝大多数流量都是这格);`none` = 问了、客户端没给;`ok` = 给了且验链通过。**没有 `fail` 这一格**:验不过的证书由 openssl 当场结束握手,那一发根本不会成为请求,现场只在 error log。见「客户端证书(mTLS)」 |
| `mdn="…"` | **只在 `mtls=ok` 时出现**:那张证书的 subject,RFC 2253 一行(`CN=bot,O=lab`),即转给后端的 `X-SSL-Client-DN` 那一串。DN 里天然有逗号与空格,所以整值加引号并按上面那条规则转义 |
| `err="…"` | 仅出错时出现,错误详情。方向写在最前(`Downstream` / `Upstream` / `Internal`);**`Downstream` 的错误不带「哪个后端」那层上下文**(`backend=` 字段本来就写着它,挂着反而像后端的毛病),`Upstream` 的带 `Peer: …` |

引号字段与 `err` 的转义按 nginx:`"` `\` → `\"` `\\`,`CR`/`LF`/`TAB` → `\r` `\n` `\t`,其它 ASCII 控制字节 → `\xHH`。一行永远只有一个物理行。`key=value` 尾巴里的值同样转义,分隔符保持可见。

### JSON 格式

一个对象,无缩进,固定 26 个键;可选字段缺失时是 `null`(每行形状一致,便于采集端建映射)。

| 键 | 类型 | 含义 |
| --- | --- | --- |
| `time` | string | 请求结束时间,RFC 3339 带本地时区偏移 |
| `rid` | string | 这一发请求的编号,16 位十六进制的**字符串**(定宽,前导零不丢) |
| `listener` | string | listener `id` |
| `host` | string | 客户端要的域名(`Host` 头原值)或 `-` |
| `client` | string | 客户端地址;直连带端口,前置报来的地址不带(见上面的文本格式那一表) |
| `site` | string | 站点名或 `-` |
| `location` | string | 生效 location 的 `path` 或 `-` |
| `method` | string | 请求方法 |
| `path` | string | `path?query`,rewrite 前 |
| `raw_target` | string\|null | 客户端原样发的 `path?query`,仅归一化改过时非 `null` |
| `proto` | string | `HTTP/1.1`、`HTTP/2.0` 等 |
| `status` | number | 发给客户端的状态码 |
| `upstream` | string | upstream 组名或 `-` |
| `backend` | string | 后端 `ip:port` 或 `-` |
| `upstream_ms` | number | 后端累计耗时(毫秒) |
| `total_ms` | number | 总耗时(毫秒) |
| `sent` | number | 发出的 body 字节数 |
| `recv` | number | 收到的 body 字节数 |
| `attempts` | number | 后端尝试次数 |
| `user` | string\|null | Basic Auth 用户名 |
| `auth` | string\|null | `auth_request` 的结果:`ok` / 那个非 2xx 状态码 / `502`;这条 location 没问任何人时是 `null`(同文本格式 `auth=`,那一格为什么省略而不是写 `-` 也同) |
| `mtls` | string | 客户端证书结果:`-` / `none` / `ok`(同文本格式 `mtls=`,那一格为什么没有 `fail` 也同) |
| `client_dn` | string\|null | 那张证书的 subject(RFC 2253);没问、或问了没给,都是 `null` —— 采集端 `client_dn is null` 就是「这一发没有被证书认出来」 |
| `referer` | string\|null | 请求头原值,空串当缺失 |
| `user_agent` | string\|null | 请求头原值,空串当缺失 |
| `err` | string\|null | 错误详情 |

转义交给 `serde_json`。站点只有一个 `format`,不是列表。

### 落地与 `slow`

| 配置 | 行为 |
| --- | --- |
| `access_log.file` 未配 | 每行以 `log::info!(target: "access")` 进错误日志 |
| `access_log.file` 配了 | 专用写线程代劳:每路径缓冲 64 KiB 后交给 OS,队列每排空一次就无条件 flush 一次(所以下面那行「滞后的上界」实际是 0);`server.log_flush`(默认 1 s)只是写线程空闲时的唤醒节拍,不是滞留上限;停机/升级前由 `onexit` 排空队列再退出(见 [12-async-log-writer.md](12-async-log-writer.md)) |
| `access_log.slow` | 某请求 `total_ms >= slow` 时,**同一行**额外用 `log::warn!(target: "slow")` 再打一次到错误日志;`101` 与 `text/event-stream` 除外 —— 这两种情况下 `total_ms` 是连接/流的寿命,不是延迟 |

`101` 为什么除外:WebSocket 握手成功就是 101,`rt` 量的是这条连接活了多久,不是这一笔请求有多慢(`ut=0.000`、`attempts=1` 的后端瞬间应答,配上 `rt=1.025` 是「客户端 1 秒后断了」)。阈值抓的是慢请求,不除外就成了「每个开得比阈值久的房间都告警一次」—— 一台真跑 WebSocket 的机器上实测 3 条 `slow` 全是 101、0 条是真慢请求,信噪比为零。指标那边早就把它单独归类了(`status_class="upgrade"`),这里跟上。`text/event-stream` 现在也除外,理由与 `101` 同一个:它的 `rt` 是这条流活了多久,不是哪一步慢。信号就是响应头里的这个 content type(`proxy.rs::is_event_stream`,带 `; charset=` 参数与大小写都认),代价是一行 header 读取。为什么值得做:同一台机器 48 小时里 50 条 `slow` 有 **44 条是管理页自己的日志流**,剩下 6 条才是真慢的传输 —— 阈值的全部价值在少数那边。**没有长度(`Transfer-Encoding: chunked`)的普通响应不除外**:一个 20 MB 的 chunked 下载花 25 秒就是慢请求,`rt` 在那儿说的是真话;除外的标准是「这个 content type 自己声明了说不完」,目前只有这一个。

`slow` 那一行的前缀与别的行**一模一样**,都是 `[ISO 时间 等级 target]` —— 被复读的那一行自己打头的 `[本地时间]` 在复读时去掉(`logging::line_repeat`),因为 logger 给每一行都盖了自己的时钟,同一秒用两种形状写两遍只是让读的人多剥一层。JSON 格式没有这个重复(`time` 只是众多键里的一个),复读时原样带过去。

`slow` 与 `file` 无关:配了 `file` 时慢请求行既进文件也进错误日志,便于 `RUST_LOG=warn` 只盯慢请求。`kill -9` 丢的是写线程队列里没处理的行加每文件缓冲区里没落盘的 ≤ 64 KiB;没有 `fsync`,内核崩溃会丢掉 OS 还没回写的内容。写不进盘的行只丢不堵请求,计数在 `orbweb_log_dropped_total` 上(见 [12-async-log-writer.md](12-async-log-writer.md))。

写日志失败不影响请求:失败的路径 1 秒内不再重试(期间的行丢弃并计入 `orbweb_log_dropped_total`),同一文件两次告警至少间隔 10 秒(`log write failed`,同时进 live ring,盘满时 `GET /logs` 仍能看到)。logrotate 移走文件后要重开句柄(对应 nginx 的 `USR1`):`orbweb reload` 与 `SIGHUP` 的处理第一步就是重开全部日志文件,**即使这次变更随后被拒绝**也会重开,否则轮转会把日志永久留在旧 inode 上。

## 未实现

| 项 | 状态 | 说明 |
| --- | --- | --- |
| 外部鉴权(forward-auth) | 已实现 | location 级 `auth_request`:2xx 放行、非 2xx 把鉴权服务的状态/头/体原样透传、连不上必拒(502)。见「外部鉴权」一节 |
| location 级 `limits` / `basic_auth` / `access` | 已实现 | 写了就是替换站点的那一份(`access:` 是整份名单替换),没写就用站点的;自己的 `limits` 用自己的桶。见「限速与并发」 |
| 静态替身的 `.br` / `.zstd` 形态 | 已实现 | 替身名跟着编码走:`.gz` / `.br` / `.zst`,找哪一种由这个客户端会拿到的编码定,见「响应压缩」 |
| 多区间 `Range` | 已实现 | `206` + `multipart/byteranges`,见「静态文件」 |
| `If-Match` / `If-Unmodified-Since` | 已实现 | 前置条件失败回 412,排在 304 判定之前,见「静态文件」 |
| 缓存磁盘后端 | 已实现 | `server.cache.dir`:body 落成文件,重启读回;`max_bytes` 变成磁盘预算。见响应缓存一节 |
| `stale-if-error` | 已实现 | 上游报错时按窗口发过期体,`X-Cache: STALE`;上游的 `Cache-Control` 优先,location 的 `cache.stale_if_error` 兜底,`must-revalidate`/`proxy-revalidate`/`s-maxage` 关掉它。见响应缓存一节 |
| `Vary` 变体键 | 已实现 | location 用 `cache.vary` 声明它按哪些请求头分档:声明齐了才存带 `Vary` 的响应,键里带上这些头的取值,同一 URL 的各变体互不覆盖;`Vary: *` 与没覆盖到的字段仍不存。见响应缓存一节 |
| 按站点配证书路径 | 已实现 | `sites[].tls: {cert, key}` 把一个站点自己的证按 `server_names` 装进 SNI 仓库,热加载跟着换、撤掉就收回;`listen.tls.cert/key` 退回它该有的角色(这个地址的默认那一份)。已有证书也可以按 `server.auto_tls.dir` 的目录形态预置,区别是续期归谁,见 [08-tls-acme.md](08-tls-acme.md) |
| `try_files` | 候选列表有了,`$uri/` 没有(`=404` 不需要写) | `fallback: /index.html` 或 `fallback: [/en/index.html, /index.html]`:文件没落上就按顺序试候选(顺序 `index` → `autoindex` → `fallback`),见「SPA 回退」一节。`fallback_scope: routes`(默认)比 nginx 严:资源路径缺文件回 404,`fallback_scope: all` 才是 nginx 那条 `try_files`。没有的是 nginx 的 `$uri/`(把请求路径当目录再试)与 `@named` 收尾 —— `=404` 在这里是**链的默认收尾**,一个候选都不在就是 404,写它等于不写 |
| location 级超时 | 已实现 | `connect_timeout`/`read_timeout`/`write_timeout` 写在 location 上就盖过 upstream 的那一份,没写的仍用 upstream 的;`0s` 被 `check` 拒,写在 `return`/静态 location 上 warn(不会被花掉)。见 [03-config-reference.md](03-config-reference.md) 的 location 表 |
| scheme / 协议条件 | 整站与按路径都有 | 站点级 `redirect_https: true` 顶掉「明文/TLS 两个站点各写一遍」;location 级同名的键只管落进那条 location 的明文请求,按路径挑跳转不必再拆站点,见 rewrite 一节。别的「仅当…」条件(按方法、按头)仍没有 |
| OCSP stapling | M4 | 取决于 TLS 后端能力 |
| HTTP/3 | 未开始 | |

里程碑状态见 [11-roadmap.md](11-roadmap.md),验证记录见 [WORKLOG.md](../WORKLOG.md)。
