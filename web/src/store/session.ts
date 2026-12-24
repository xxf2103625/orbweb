import { create } from "zustand";
import { api, registerAuthHooks } from "../api/http";
import type { Whoami } from "../api/types";

/**
 * 两条路都能用(docs/07-admin-api.md 的「认证」):
 *
 * - **登录**:`POST /login` 拿 `server.admin` 里的一个 token 换本进程的会话 cookie。cookie 是
 *   HttpOnly 的,页面上的脚本读不到它,关掉标签或服务重启就没了 —— 浏览器里不留凭据。
 * - **手填 token**:存 sessionStorage 的 `orbweb.token`,每次请求带 `Authorization: Bearer`。
 *   给 curl 那种用法留的门,也是服务端没配 `server.admin.token` 时唯一的路。
 *
 * 存 sessionStorage 而不是 localStorage:管理端口上借来的凭据不该在自己关掉标签之后还留在这台机器上。
 */
const TOKEN_KEY = "orbweb.token";

const readStored = (): string | null => {
  try {
    return sessionStorage.getItem(TOKEN_KEY);
  } catch {
    // 隐私模式下 sessionStorage 本身会抛:那就当没存过,别白屏
    return null;
  }
};

interface Session {
  token: string | null;
  /** 这把 token 是谁、能不能写;还没问过或问失败了是 null */
  who: Whoami | null;
  setToken: (token: string) => void;
  clear: () => void;
  /**
   * `POST /login`:用 `server.admin` 里的一个 token 换会话。成功就把手填的 token 让位掉(否则
   * 拦截器会一直带 `Authorization`,把会话盖住),然后问一次 `/whoami` 拿权威身份。
   * 失败抛 `ApiError`,401 是「不是这里的 token」,429 的正文里有还要等多久。
   */
  login: (token: string) => Promise<Whoami | null>;
  /** `POST /logout`:服务端忘掉这个会话,两个 cookie 一起过期 */
  logout: () => Promise<void>;
  /** 问一次 /whoami。失败不抛,返回 null:没 token 的页面要先能渲染出来 */
  probe: () => Promise<Whoami | null>;
  /** 能不能开始问别的接口(见 `useApiReady`) */
  ready: () => boolean;
}

export const useSession = create<Session>((set, get) => ({
  token: readStored(),
  who: null,
  setToken: (token) => {
    const trimmed = token.trim();
    try {
      sessionStorage.setItem(TOKEN_KEY, trimmed);
    } catch {
      // 存不下也要能用:这一次会话里的 token 在内存里
    }
    set({ token: trimmed, who: null });
  },
  clear: () => {
    try {
      sessionStorage.removeItem(TOKEN_KEY);
    } catch {
      // 同上
    }
    set({ token: null, who: null });
  },
  login: async (token) => {
    await api.post("/login", { token }, { silent: true });
    // 会话在 cookie 里,`clear()` 顺手把这次会话的旧身份与手填 token 都清掉
    get().clear();
    return await get().probe();
  },
  logout: async () => {
    try {
      await api.post("/logout", undefined, { silent: true });
    } finally {
      // 服务端拒了(比如会话已经先过期)也要把本地清干净
      get().clear();
    }
  },
  ready: () => {
    const { token, who } = get();
    return Boolean(token) || who !== null;
  },
  // 没有 token 也要问一次:服务端可能根本没配凭据(`server.admin` 只有 listen),那时候匿名
  // 就能读,页面不该先要一个不存在的 token。问出来的身份同时决定写按钮给不给。
  probe: async () => {
    try {
      const who = await api.get<Whoami>("/whoami", { silent: true });
      set({ who });
      return who;
    } catch {
      // 401 已经被拦截器清过 token;403/网络错这里只把身份清空,页面自己决定怎么显示
      set({ who: null });
      return null;
    }
  },
}));

/**
 * 这一页现在问得出东西吗?有 token,或者上一次 `/whoami` 匿名也过了(服务端没配凭据)。
 *
 * 所有查询都以它为 `enabled`:不然第一次打开页面就是三个 401、三条一模一样的红条,而那时候
 * 用户连 token 都还没填 —— 失败不是信息,是噪音。填完 token 由顶栏 `invalidateQueries()` 放行。
 */
export const useApiReady = (): boolean => useSession((state) => Boolean(state.token) || state.who !== null);

// http 拦截器要拿 token、要在 401 时清会话,但 store 不能反过来 import http(循环)
registerAuthHooks({
  getToken: () => useSession.getState().token,
  onUnauthorized: () => useSession.getState().clear(),
});

/** 写控件能不能给这个凭据看:`role: viewer` 的 token 读得到、写不动 */
export const canWrite = (who: Whoami | null): boolean => who?.role === "admin";
