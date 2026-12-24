import { create } from "zustand";
import { api, registerAuthHooks } from "../api/http";
import type { Whoami } from "../api/types";

/**
 * 凭据就是 `server.admin` 里配的 token(docs/07-admin-api.md),orbweb 现在没有登录接口,
 * 所以这里只有「填 token」这一条路。存 sessionStorage 而不是 localStorage:管理端口上
 * 借来的 token 不该在自己关掉标签之后还留在这台机器上。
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
