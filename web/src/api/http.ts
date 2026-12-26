import axios, { AxiosError, type AxiosRequestConfig, type AxiosResponse } from "axios";
import { message as staticMessage } from "antd";
import type { MessageInstance } from "antd/es/message/interface";

/** orbweb 的错误:HTTP 状态码 + `{"error":"…"}`。句子来自后端,原样给用户看 */
export class ApiError extends Error {
  status: number;
  /** 失败正文原样留着:`{"errors":[…]}`(422 的校验列表)要列在表单下面,不进 toast */
  body: unknown;

  constructor(status: number, message: string, body: unknown = null) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.body = body;
  }
}

// ---- message 桥：优先用 antd <App> 上下文的实例，兜底静态方法 ----
let messageApi: MessageInstance | null = null;
export const setMessageApi = (api: MessageInstance | null) => {
  messageApi = api;
};
const notifyError = (content: string) => {
  (messageApi ?? staticMessage).error(content);
};

// ---- 与 session store 的接线（避免模块循环依赖）----
let unauthorizedHandler: () => void = () => undefined;
export const registerAuthHooks = (hooks: { onUnauthorized: () => void }) => {
  unauthorizedHandler = hooks.onUnauthorized;
};

/**
 * 同源、根路径:orbweb 的 Admin API 不带 `/api` 前缀(docs/07-admin-api.md),页面内嵌在
 * `/ui/` 下,所以两者的公共前缀是空的。开发期由 vite 代理到 admin 监听口。
 */
const http = axios.create({ timeout: 15000 });

/** 网络层错误的中文口径,页面级兜底(components/QueryState)与全局 toast 共用这一份 */
export function transportErrorText(status?: number): string {
  if (!status) return "网络异常,orbweb 没有应答";
  if (status === 401) return "没登录,或者会话已经过期:用管理员密码重新登录一次";
  if (status === 403) return "请求被拒(HTTP 403):跨站写请求没过 CSRF 校验也是这个码";
  return `请求失败(HTTP ${status})`;
}

/** axios 配置 + 一个请求级标记:`silent` 的请求失败不弹全局提示 */
export type ReqOpts = AxiosRequestConfig & { silent?: boolean };

const silentOf = (config: unknown): boolean =>
  Boolean((config as ReqOpts | undefined)?.silent);

/**
 * `orbweb_csrf` 是登录时发的**可读** cookie。写请求要把它原样放进 `X-CSRF-Token`:cookie 会自己
 * 跟着请求走,所以第三方页面能让浏览器带着它发一个 PUT;这个头它设不了(docs/07-admin-api.md 的
 * 「会话与 CSRF」)。
 */
export function csrfFromCookie(): string | null {
  const pair = document.cookie
    .split(";")
    .map((entry) => entry.trim())
    .find((entry) => entry.startsWith("orbweb_csrf="));
  if (!pair) return null;
  const value = pair.slice("orbweb_csrf=".length);
  return value ? decodeURIComponent(value) : null;
}

/** 改不了任何东西的方法;服务端也不向它们要 CSRF 证明 */
const READ_ONLY: Record<string, true> = { get: true, head: true };

/**
 * 请求拦截:页面只有会话这一条路(cookie 由浏览器自己带),所以这里只补写请求的 CSRF 头。
 * `Authorization: Bearer <密码>` 留给 curl:那是服务端认的另一种凭据,页面自己不产生它。
 */
http.interceptors.request.use((config) => {
  if (!READ_ONLY[(config.method ?? "get").toLowerCase()]) {
    const csrf = csrfFromCookie();
    if (csrf) config.headers["X-CSRF-Token"] = csrf;
  }
  return config;
});

/** `{"error":"…"}` 里那句话;不是那个形状(HTML 错误页、空正文)就退回按状态码措辞 */
function errorSentence(body: unknown, status?: number): string {
  if (body && typeof body === "object" && "error" in body) {
    const sentence = body.error;
    if (typeof sentence === "string" && sentence.trim()) return sentence;
  }
  return transportErrorText(status);
}

/**
 * 401 只清会话,不跳登录页:清掉之后门会渲染整屏登录页(见 router/BasicLayout)。会话过期、服务
 * 重启、密码换过了,在这里都是同一件事 —— 服务端说了算。
 */
http.interceptors.response.use(
  (resp) => resp,
  (error: AxiosError<unknown>) => {
    const status = error.response?.status;
    const body = error.response?.data;
    if (status === 401) unauthorizedHandler();
    if (!silentOf(error.config)) {
      notifyError(error.response ? errorSentence(body, status) : transportErrorText());
    }
    return Promise.reject(
      new ApiError(status ?? 0, error.response ? errorSentence(body, status) : transportErrorText(), body),
    );
  },
);

/** 文本端点(`GET /config`、`GET /sites/{name}`)要的三样:正文、版本号、定义它的文件 */
export interface RawText {
  text: string;
  /** `ETag: "<version>"`,写请求原样回填 `If-Match` */
  etag: string | null;
  /** `X-Orbweb-File`:站点或 upstream 定义在哪个文件里 */
  file: string | null;
}

const headerOf = (headers: AxiosResponse["headers"], name: string): string | null => {
  const v = (headers as Record<string, unknown>)[name];
  return typeof v === "string" && v ? v : null;
};

/** 业务调用入口:成功时直接返回那个对象本身(没有 `.data` 一层) */
export const api = {
  get: async <T>(url: string, config?: ReqOpts): Promise<T> => {
    const resp = await http.get<T>(url, config);
    return resp.data;
  },
  post: async <T>(url: string, data?: unknown, config?: ReqOpts): Promise<T> => {
    const resp = await http.post<T>(url, data, config);
    return resp.data;
  },
  put: async <T>(url: string, data?: unknown, config?: ReqOpts): Promise<T> => {
    const resp = await http.put<T>(url, data, config);
    return resp.data;
  },

  /** 删一个条目(现在只有站点)。`If-Match` 与写一样必填:删的是别人也可能在改的东西 */
  del: async <T>(url: string, etag: string | null, config?: ReqOpts): Promise<T> => {
    const resp = await http.delete<T>(url, {
      ...config,
      headers: { ...(etag ? { "If-Match": etag } : undefined), ...config?.headers },
    });
    return resp.data;
  },

  /** 读 YAML 原文。`Accept: text/yaml` 只是说明意图:orbweb 本来就按原文回 */
  getText: async (url: string, config?: ReqOpts): Promise<RawText> => {
    const resp = await http.get<string>(url, { ...config, responseType: "text", transformResponse: (d) => d });
    return {
      text: resp.data,
      etag: headerOf(resp.headers, "etag"),
      file: headerOf(resp.headers, "x-orbweb-file"),
    };
  },

  /** 写 YAML 原文。`If-Match` 必填,漏了 orbweb 直接 412 */
  putText: async <T>(url: string, text: string, etag: string | null, config?: ReqOpts): Promise<T> => {
    const resp = await http.put<T>(url, text, {
      ...config,
      headers: {
        "Content-Type": "text/yaml",
        ...(etag ? { "If-Match": etag } : undefined),
        ...config?.headers,
      },
      transformRequest: [(d) => d],
    });
    return resp.data;
  },
};

/**
 * 412 的判据:别人在你读之后写过。页面据此走「重新拉取 + 让用户选」而不是静默覆盖。
 * 写成类型守卫,调用方 `if (isConflict(error))` 之后就能直接读 `error.message` 那句话。
 */
export const isConflict = (e: unknown): e is ApiError => e instanceof ApiError && e.status === 412;

/** 422 的正文:校验错误列表,就地列在表单下面,不进 toast */
export const errorsOf = (e: unknown): string[] | null => {
  if (!(e instanceof ApiError) || e.status !== 422) return null;
  const body = e.body;
  if (body && typeof body === "object" && "errors" in body && Array.isArray(body.errors)) {
    return body.errors.filter((x): x is string => typeof x === "string");
  }
  return null;
};

export default http;
