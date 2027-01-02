import { defineConfig, loadEnv } from "vite";
import react from "@vitejs/plugin-react";

/**
 * orbweb 的 Admin API 挂在监听口的根路径上(`/status`、`/sites/{name}`……,没有 `/api` 前缀,
 * 见 docs/07-admin-api.md),而这套页面编出来是给 orbweb 内嵌在 `/ui/` 下的。所以:
 * `base` 用 `/ui/`(产物里的资源引用直接带上它),API 路径按白名单代理 —— 不能整段代理,
 * 否则 `/ui/` 自己也被转发走了。
 */
const API_PATHS = [
  "status",
  "config",
  "check",
  "reload",
  "sites",
  "upstreams",
  "certs",
  "log",
  // `/log/level` 与 `/logs`、`/logs/stream` 是两个前缀,少一个就代理不到
  "logs",
  "metrics",
  "cache",
  "whoami",
  // 登录与退出:漏了它们,开发时输密码那一下是 vite 的 404,而不是 admin 的答复。
  // 这份名单要跟 src/admin.rs 的路由表对齐:每加一条根路径的接口就得在这里加一个名字,
  // 少一个只在 `pnpm dev` 下暴露(线上页面与接口同源,不经这个代理)。
  "login",
  "logout",
  "healthz",
  "readyz",
  // 配置说明那页要读 `/docs/config`、`/docs/config.md`、`/docs/guide.md`:漏了它,开发期点「配置说明」
  // 是 vite 的 404,而线上同源看不出问题。`deploy/check_admin_routes.py` 就是拿路由表对这份名单的。
  "docs",
];

export default defineConfig(({ mode }) => ({
  plugins: [react()],
  base: "/ui/",
  server: {
    proxy: {
      // orbweb 不发 CORS 头,所以开发期必须同源代理;默认端口是 server.admin.listen 的 18080,
      // 换端口写进 web/.env 的 ORBWEB_ADMIN。那个 `/` 必须在括号**外面**:写成
      // `/(?:a|b|c)` 才对,写成 `/(?:a|b)|c` 只有第一项带斜杠,而 vite 拿它去比的是以 `/`
      // 开头的路径 —— 除第一项外整份名单静默不匹配,页面表现为一片 404。
      [`^(?:/(?:${API_PATHS.join("|")}))(?:/|\\?|$)`]: {
        target: loadEnv(mode, ".", "ORBWEB_").ORBWEB_ADMIN ?? "http://127.0.0.1:18080",
        changeOrigin: true,
      },
    },
  },
  build: {
    outDir: "dist",
    rollupOptions: {
      output: {
        // react 核单独成 chunk：应用代码改动不会连带失效它的浏览器缓存。
        // antd 故意不并进来——留在各路由 chunk 里,首屏才不必下表格/表单。
        manualChunks: (id) =>
          /node_modules[/\\](react|react-dom|react-router|scheduler)[/\\]/.test(id)
            ? "react-core"
            : undefined,
      },
    },
  },
  test: {
    // jsdom：http.ts 拦截器读写 window.location
    environment: "jsdom",
    // 显式 import { describe, it, expect } —— 不开 globals(与 verbatimModuleSyntax 一致)
    include: ["src/**/*.test.{ts,tsx}"],
  },
}));
