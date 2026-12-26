import { api } from "./http";
import type {
  AccountResult,
  ApplyResult,
  CertsStatus,
  Certificate,
  LogLevel,
  PurgeResult,
  SitesList,
  Status,
  Whoami,
} from "./types";
import type { RawText, ReqOpts } from "./http";

/**
 * Admin API 的一层薄封装:路径与正文形状照 docs/07-admin-api.md,不加前缀、不套信封。
 * 需要 `If-Match` 的写接口都把版本号作为最后一个参数,漏传就等着 412 —— 这是特性不是 bug:
 * 静默覆盖别人刚改的站点比多一次 412 贵得多。
 */

/** 后端列表里的一项:纯地址,或带权重 */
export type ServerEntry = string | { addr: string; weight?: number };

const seg = (name: string): string => encodeURIComponent(name);

// ---- 读 ----
export const whoami = (config?: ReqOpts) => api.get<Whoami>("/whoami", config);
export const getStatus = () => api.get<Status>("/status");
export const getSites = () => api.get<SitesList>("/sites");
export const getConfig = () => api.getText("/config");
export const getSite = (name: string): Promise<RawText> => api.getText(`/sites/${seg(name)}`);
export const getCerts = () => api.get<CertsStatus>("/certs");
export const getLogLevel = () => api.get<LogLevel>("/log/level");

/** 全文校验:通过就是 `{"ok":true}`,不通过 422 + `{"errors":[…]}`(由调用方列在表单下) */
export const checkConfig = (text: string) => api.post<{ ok: true }>("/check", text, { silent: true });

/** 只校验一个站点块,但放在运行中的配置里验,所以引用了不存在的 upstream 也会被抓出来 */
export const checkSite = (name: string, text: string) =>
  api.post<{ ok: true }>("/check/site", { name, text }, { silent: true });

// ---- 写 ----
/**
 * 写整份入口文件。`stage` 是给「新建后端」那种改动用的:新增一个 `upstreams:` 条目要一个新服务,
 * 热应用不上,不带这个头就会被 `409` 挡在门外、文件一个字都不动。带上它,校验过就写文件,
 * 响应里 `applied: false` + `structural` 说清哪些东西要 `orbweb run --upgrade`。
 */
/**
 * 「为什么改」.`X-Orbweb-Note`,值是 `encodeURIComponent` 过的文本(HTTP 头只能装 Latin-1,
 * 而备注里必然有中文)。服务端把它贴在审计日志那一行的末尾 —— **只进日志**:配置里没有它,diff
 * 与回滚都看不见它。空文本不发这个头,日志里于是也不出现 ` note=`。
 */
export const noteHeader = (note?: string): Record<string, string> | undefined => {
  const text = note?.trim();
  return text ? { "X-Orbweb-Note": encodeURIComponent(text) } : undefined;
};

/** 把 `If-Match` 与可选的备注并成一个 headers(两个都不给就是 undefined) */
const writeHeaders = (etag: string | null, note?: string) => {
  const headers = { ...(etag ? { "If-Match": etag } : undefined), ...noteHeader(note) };
  return Object.keys(headers).length ? headers : undefined;
};

export const putConfig = (
  text: string,
  etag: string | null,
  opts?: { stage?: boolean; note?: string },
) =>
  api.putText<ApplyResult>("/config", text, etag, {
    headers: { ...(opts?.stage ? { "X-Orbweb-Stage": "1" } : undefined), ...noteHeader(opts?.note) },
  });

export const putSite = (name: string, text: string, etag: string | null, note?: string) =>
  api.putText<ApplyResult>(`/sites/${seg(name)}`, text, etag, { headers: noteHeader(note) });

/**
 * 删掉一个站点:定义它的那个文件里,那一个条目的几行被剪掉,别的一个字不动。
 * 没有撤销 —— 进程只留「上一次能启动的配置」那一份快照,那是给启动失败回退用的,不是撤销。
 */
export const deleteSite = (name: string, etag: string | null, note?: string) =>
  api.del<ApplyResult>(`/sites/${seg(name)}`, etag, { headers: noteHeader(note) });

export const setSiteEnabled = (name: string, enabled: boolean, etag: string | null, note?: string) =>
  api.put<ApplyResult>(`/sites/${seg(name)}/enabled`, { enabled }, { headers: writeHeaders(etag, note) });

/** 后端摘除/恢复:整个集合替换,空数组会被拒(422) */
export const putServers = (name: string, servers: ServerEntry[], etag: string | null, note?: string) =>
  api.put<ApplyResult>(`/upstreams/${seg(name)}/servers`, { servers }, { headers: writeHeaders(etag, note) });

/** 把磁盘上已经改好但没应用的入口文件应用掉(`watch_config` 关着时编辑器的改动就停在那儿) */
export const reload = () => api.post<ApplyResult>("/reload");

/** 首次签发只能从这里下单,续期由后台自动做(docs/08-tls-acme.md) */
export const issueCert = (site: string, force = false) =>
  api.post<Certificate>("/certs/issue", force ? { site, force: true } : { site });

export const setLogLevel = (level: string, target?: string) =>
  api.put<LogLevel>("/log/level", target ? { level, target } : { level });

/**
 * 改账号名(下一个请求就是新名字,不用重启;服务端同时把它写回配置目录的 `admin-account.txt` 第一行)。
 * 登录本身只认密码,这个名字只是启动行、审计与顶栏怎么称呼这个后台。
 */
export const putAccount = (name: string) => api.put<AccountResult>("/account", { name });

export const purge = (
  body: { url: string } | { prefix: string } | { site: string } | { all: true },
) => api.post<PurgeResult>("/cache/purge", body);

/**
 * 写接口的 `If-Match` 只有两个合法来源:`GET /config`/`GET /sites/{name}` 回的那个 `ETag`,
 * 或者 `GET /status` 里的 `version`(同一个计数器)。轮询到的版本号给开关用,读到的 ETag 给编辑器
 * 用,两者都不带就是 412 —— 这里统一加引号,免得每个页面自己拼。
 */
export const etagOf = (version: number): string => `"${version}"`;
