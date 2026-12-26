import { create } from "zustand";
import { ApiError, api, registerAuthHooks } from "../api/http";
import type { Whoami } from "../api/types";

/**
 * 只有一条路(docs/07-admin-api.md 的「认证」):`POST /login` 拿账号 `orbweb` 的密码换本进程的
 * 会话 cookie。cookie 是 HttpOnly 的,页面上的脚本读不到它,关掉标签或服务重启就没了 —— 浏览器里
 * 不留凭据,浏览器存储里也就没有值得保护的东西。
 *
 * `Authorization: Bearer <密码>` 服务端照样认,但那是 curl 与脚本的用法:页面不再提供「手填凭据」
 * 的输入框,所以这里不存任何密码。
 */
interface Session {
  /** 是哪个账号、怎么认出来的;还没问过或问失败了是 null,那意味着「没登录」 */
  who: Whoami | null;
  /** 第一次 `/whoami` 问完了吗(成功失败都算):没问完之前既不给页面也不亮登录页 */
  probed: boolean;
  /**
   * 问 `/whoami` 失败的**非 401** 原因(连不上、403、5xx、正文不是那个形状)。
   * 401 就是「没登录」,登录屏不必解释;其余那些要说出来 —— 会话可能还活着,那时候让人把 24 位
   * 密码重输一遍是折磨人。
   */
  probeError: string | null;
  clear: () => void;
  /**
   * `POST /login`:用管理员密码换会话,然后问一次 `/whoami` 拿权威身份(账号名也在那里,它由
   * `admin-account.txt` 的第一行决定,不是页面写死的)。
   * 失败抛 `ApiError`,401 的正文是「that is not the admin password」,429 的正文里有还要等多久。
   */
  login: (password: string) => Promise<Whoami | null>;
  /** `POST /logout`:服务端忘掉这个会话,两个 cookie 一起过期 */
  logout: () => Promise<void>;
  /** 问一次 /whoami。失败不抛,返回 null:没登录的页面要先能渲染出登录屏 */
  probe: () => Promise<Whoami | null>;
}

export const useSession = create<Session>((set, get) => ({
  who: null,
  probed: false,
  probeError: null,
  clear: () => set({ who: null }),
  login: async (password) => {
    await api.post("/login", { password }, { silent: true });
    // 会话在 cookie 里;先把手上的旧身份清掉,再让 `/whoami` 说这次是谁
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
  // 打开页面先问一次:会话 cookie 可能还活着(刷新、重开标签),活着就不该再要一遍密码。
  // 问出来的身份就是门的条件:有它才有页面,没它就是登录屏(见 router/BasicLayout.tsx)。
  probe: async () => {
    try {
      const who = await api.get<Whoami>("/whoami", { silent: true });
      set({ who, probed: true, probeError: null });
      return who;
    } catch (e) {
      // 401 已经被拦截器清过会话;这里只把身份落成「没登录」,登录屏由门渲染。其余的失败不是
      // 「没登录」,那句话得留在屏上,并留一条再问一次的路(门只在挂载时问一次)。
      const reason =
        e instanceof ApiError && e.status !== 401
          ? e.message
          : e instanceof ApiError
            ? null
            : "网络异常,orbweb 没有应答";
      set({ who: null, probed: true, probeError: reason });
      return null;
    }
  },
}));

/**
 * 这一页现在问得出东西吗?只有 `/whoami` 认出来了才问得出。
 *
 * 所有查询都以它为 `enabled`:不然第一次打开页面就是三个 401、三条一模一样的红条,而那时候用户
 * 连密码都还没输 —— 失败不是信息,是噪音。门读的是同一个条件,所以页面挂载时它必然已经是 true;
 * 留着是给直接在测试里挂载的组件兜底的。
 */
export const useApiReady = (): boolean => useSession((state) => state.who !== null);

// http 拦截器要在 401 时清会话,但 store 不能反过来 import http(循环)
registerAuthHooks({ onUnauthorized: () => useSession.getState().clear() });
