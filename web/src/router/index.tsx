import { Suspense, lazy } from "react";
import { createBrowserRouter, Navigate } from "react-router";
import { Skeleton } from "antd";
import BasicLayout from "./BasicLayout";
import RouteError from "./RouteError";
import NotFound from "../pages/NotFound";

/**
 * 页面按需加载。
 *
 * antd 跟着各路由 chunk 走,首屏才不必把表格、表单、代码区一起下下来(`vite.config.ts` 的
 * `manualChunks` 就是按这个前提写的:react 核单独成 chunk,antd 故意不并进去)。管理页面整天
 * 开着,一次导航多等几十毫秒比第一次打开就下 1 MB 划算。
 */
const Overview = lazy(() => import("../pages/Overview"));
const Sites = lazy(() => import("../pages/Sites"));
const Upstreams = lazy(() => import("../pages/Upstreams"));
const Listeners = lazy(() => import("../pages/Listeners"));
const Certs = lazy(() => import("../pages/Certs"));
const ConfigPage = lazy(() => import("../pages/Config"));
const ConfigDocs = lazy(() => import("../pages/ConfigDocs"));
const Logs = lazy(() => import("../pages/Logs"));
const Metrics = lazy(() => import("../pages/Metrics"));

const fallback = (
  <div style={{ padding: 16 }}>
    <Skeleton active paragraph={{ rows: 8 }} />
  </div>
);

/** 每个路由自己包一层 Suspense:换页时只有内容区换骨架,侧栏与顶栏不动 */
const page = (element: React.ReactNode) => <Suspense fallback={fallback}>{element}</Suspense>;

/**
 * `basename` 是 `/ui`:orbweb 把这个应用内嵌在 admin 监听口的 `/ui/` 下(docs/09-web-ui.md),
 * 而 API 在同一个端口的根路径上。vite.config.ts 的 `base` 必须与这里一致,否则产物的资源
 * 引用会指到 `/assets/…` 上去。
 */
export const router = createBrowserRouter(
  [
    {
      path: "/",
      element: <BasicLayout />,
      errorElement: <RouteError />,
      children: [
        { index: true, element: <Navigate to="/overview" replace /> },
        { path: "overview", element: page(<Overview />) },
        // 改某一条站点没有整屏那一屏了:「编辑」是表单弹窗,「配置」是 YAML 弹窗,都在列表里开
        { path: "sites", element: page(<Sites />) },
        { path: "upstreams", element: page(<Upstreams />) },
        { path: "listeners", element: page(<Listeners />) },
        { path: "certs", element: page(<Certs />) },
        { path: "config", element: page(<ConfigPage />) },
        { path: "config-docs", element: page(<ConfigDocs />) },
        { path: "logs", element: page(<Logs />) },
        { path: "metrics", element: page(<Metrics />) },
        { path: "*", element: <NotFound /> },
      ],
    },
  ],
  { basename: "/ui" },
);
