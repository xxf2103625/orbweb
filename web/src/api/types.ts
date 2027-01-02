// 与 docs/07-admin-api.md 的接口表严格同步。orbweb 没有响应信封:成功就是那个对象本身,
// 失败是「HTTP 状态码 + `{"error":"…"}`」,句子是写给人看的,前端原样显示,不改写。

/** GET /whoami —— 这个请求是哪个账号、怎么证明的 */
export interface Whoami {
  /** 账号名:一个进程只有一个,来自配置的 `server.admin.account`,不写就是 `orbweb` */
  name: string;
  /**
   * 这次是怎么认出来的:`session` 是 `POST /login` 换来的 cookie(有会话可退),
   * `password` 是请求自己带的 `Authorization: Bearer <密码>`(curl 那种用法,没有会话可退)。
   * 没有「匿名」这一档:没有密码可对的端口什么都不答。
   */
  via: "session" | "password";
  /** 来源地址;`listen: unix:/path` 时没有地址,为 null */
  address: string | null;
}

export interface BackendRow {
  addr: string;
  weight: number;
  /** 主动健康检查的结论;没配主动检查时恒为 true */
  healthy: boolean;
  /** 被动摘除中(连续连接失败累计到 passive.fall) */
  marked_down: boolean;
  /** 距离下次被摘除还差几次失败(成功一次或到达 passive.fall 都清零) */
  passive_fails: number;
  /** 被动摘除的冷却剩余秒数;在轮换里就是 null */
  passive_down_secs_left: number | null;
  /** 此刻在途的请求数(`least_conn` 就是按它挑后端) */
  inflight: number;
}

export interface UpstreamRow {
  name: string;
  algorithm: string;
  /** 与后端讲 TLS(`upstreams.<name>.tls`) */
  tls: boolean;
  /** 允许对后端讲 HTTP/2(`upstreams.<name>.h2`,ALPN `h2,h1`);`tls:false` 时它不改行为 */
  h2: boolean;
  /** 熔断此刻开着吗(`upstreams.*.circuit`)。开着 = 这一组正在被 503 拒答,一发都没联系后端 */
  circuit_open: boolean;
  /** 每台后端同时在途的上限(`upstreams.*.max_conns`);0 是不限 */
  max_conns: number;
  backends: BackendRow[];
}

export interface ListenerRow {
  listen: string;
  /** 这个服务**正在听**的地址。监听口页靠它把「文件里写的 :8080」和「在听的是 :80」分开 ——
   *  差的那一截就是等 重启服务 的那部分 */
  addr: string;
  sites: number;
  /** 这个口是不是 TLS 口(`listen[].tls`);新建站点靠它说「勾 https」是勾哪个口 */
  tls: boolean;
  /**
   * 这个口在 ALPN 里给不给 `h2`(`listen[].tls.h2`)。`tls:false` 时没有意义 —— 明文口没有 ALPN 可谈,
   * 而 pingora 的 `h2c` 又没打开,所以明文口只收 h1(实测收到 h2 连接预置回 `HTTP/1.1 400`)
   */
  h2: boolean;
  /**
   * 这个口的 runtime **现在实际有**几个 worker 线程。文件里写了 `listen[].threads` 就是那个数,没写就是
   * `server.threads` 摊出来的份额 —— 摊法是后端 `Config::worker_shares()` 的唯一真相(写了数的口先从预算
   * 里扣掉自己那份,剩下的按口数摊给没写的口,余数给前几个,每人最少 1),页面不要自己再算一遍。
   * `listen[].threads` 与 `addr`、`tls.h2` 同属结构性项,改了要 重启服务:文件里写的与这里
   * 对不上,就是那一行还没生效。
   */
  threads: number;
}

export interface CacheStatus {
  entries: number;
  bytes_held: number;
  budget: number;
}

/** GET /status */
export interface Status {
  version: number;
  pid: number;
  uptime_secs: number;
  config: string;
  /** 去重后的站点数;`listeners[].sites` 是按 listener 算的,一个站点点两个口就是两次 */
  sites: number;
  listeners: ListenerRow[];
  upstreams: UpstreamRow[];
  cache: CacheStatus | null;
  /** 入口文件(`config`)坏了、进程回退到上一次能正常启动的那份时,这里是那个缓存文件的路径;正常启动为 null */
  fallback: string | null;
}

/** GET /sites 的一行。`live: false` = 文件里有、运行中的配置里没有 */
export interface SiteRow {
  name: string;
  server_names: string[];
  listen: string[];
  default_site: boolean;
  enabled: boolean;
  live: boolean;
  locations: number;
  upstreams: string[];
  auto_tls: boolean;
  max_body_size: string | null;
  /** 定义它的那个文件(入口文件或 conf.d 片段) */
  file: string;
}

export interface SitesList {
  sites: SiteRow[];
  /** 文件里写了、但还没有池在服务它们的后端:新建的后端要 重启服务 才接流量 */
  pending_upstreams: string[];
}

export interface Certificate {
  name: string;
  names: string[];
  issuer: string;
  serial: string;
  /** 到期时刻:unix 秒(后端 `not_after_unix()`),不是 ISO 串 */
  not_after: number;
  seconds_left: number;
  /** 谁供的这张证:`acme` 会自己续,`config` 跟着 `sites[].tls` 走,`listener` 是监听口那份兜底 */
  source: "acme" | "config" | "listener";
}

/** GET /certs 里 `server.auto_tls` 打开才有的三块 */
export interface PlannedCert {
  site: string;
  names: string[];
  issued: boolean;
  /** 有证但没下过单:首次签发要人按按钮,见 docs/08-tls-acme.md */
  awaiting_first_order: boolean;
  /** 正在续期时后端给的原因(「30d 内到期」这类);没在续期是 null */
  renewing: string | null;
}

export interface PendingCert {
  failures: number;
  error: string;
  retry_in_secs: number;
}

export interface CertsStatus {
  sni_unmatched: number;
  certificates: Certificate[];
  renew_before_secs?: number;
  pending?: Record<string, PendingCert>;
  planned?: PlannedCert[];
}

/** GET /log/level */
export interface LogLevel {
  level: string;
  targets: Record<string, string>;
}

/** 一行日志。`GET /logs` 的 `lines[]` 与 `/logs/stream` 的 `line` 事件是同一个形状 */
export interface LogLine {
  /** 进程内行号;SSE id 还包含进程代际。 */
  seq: number;
  id?: string;
  kind: "access" | "error";
  text: string;
}

/** GET /logs/stream 的第一个事件:这条流从哪儿开始、内存里还留着多少 */
export interface LogHello {
  kinds: string[];
  capacity: number;
  held: { access: number; error: number };
  follow: boolean;
  /** 带了 `Last-Event-ID` 才会是 true:接着上次的地方来,不是从头给 */
  resumed: boolean;
  /**
   * 这条流生效的等级阈值(`all|debug|info|warn|error`)。必有:页面与接口在同一个二进制里,
   * 不存在「新页面连旧接口」这种错配,所以这里没有可选的必要。
   */
  level: string;
}

/** 各写接口成功后的公共部分 */
export interface ApplyResult {
  ok: true;
  version: number;
  /** 文件里已经是这个内容:什么都没写、版本也没动,页面必须说出来而不是报「已生效」 */
  unchanged?: boolean;
  /** 只有带 `X-Orbweb-Stage: 1` 的 `PUT /config` 会给。`false` = 文件写进去了但没生效,要重启 */
  applied?: boolean;
  restart_required?: boolean;
  /** 那些要 重启 的东西,后端原话(`upstream \`shop-api\` (added)`),页面上照抄给用户看 */
  structural?: string[];
  note?: string;
  site?: string;
  file?: string;
  upstream?: string;
  servers?: unknown[];
  enabled?: boolean;
  /** 站点**条数**,不是名字表(后端 `accepted_extra` 发的是 `usize`,见 `docs/07` 的 `PUT /config`) */
  sites_before?: number;
  sites_after?: number;
}

/** POST /check 与 POST /check/site 失败时的正文(422) */
export interface CheckFailure {
  ok: false;
  errors: string[];
}

/** POST /cache/purge */
export interface PurgeResult {
  ok: true;
  purged: number;
  bytes_freed: number;
  entries_left: number;
  bytes_held: number;
}

/**
 * GET /docs/config 的正文(后端 `src/configdocs.rs`):上面那篇指南来自
 * `docs/17-config-guide.md`,下面的字段表是 `docs/03-config-reference.md` 的表格按小节归并
 * 的结果。页面上的字与仓库里那两份是同一份字节,这里只是形状,不是第二份说明。
 */
export type DocBlock =
  | { kind: "paragraph"; text: string }
  | { kind: "list"; items: string[] }
  | { kind: "code"; lang: string; text: string }
  | { kind: "table"; headers: string[]; rows: string[][] };

export interface DocSection {
  /** 稳定锚点 `s<序号>`,索引跳过来用的就是它 */
  id: string;
  title: string;
  level: number;
  blocks: DocBlock[];
}

/** 字段表的一行:五列固定,缺的列是空串。 */
export interface ConfigField {
  /** 小节补出来的完整路径:`server.grace_period` */
  path: string;
  /** 键名本身:`grace_period` */
  key: string;
  kind: string;
  default: string;
  /** 取值与校验 */
  check: string;
  /** 热加载 / 正常重启 / 启动 */
  effect: string;
  /** 这一行在页面里的 DOM id,由后端算好,索引与表格共用它 */
  anchor: string;
}

export interface ConfigFieldGroup {
  id: string;
  /** 小节标题原文(带反引号) */
  title: string;
  /** 去掉反引号的标题,目录与表头显示它 */
  label: string;
  rows: ConfigField[];
}

export interface ConfigDocPage {
  /** 指南渲染成的章节 */
  guide: DocSection[];
  groups: ConfigFieldGroup[];
  fields: number;
  reference_lines: number;
  reference_bytes: number;
  /** `conf/full-example.yaml` 的原文与路径 */
  example: string;
  example_path: string;
}
