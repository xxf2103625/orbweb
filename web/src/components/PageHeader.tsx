import { Typography, theme as antdTheme } from "antd";
import { useLocation } from "react-router";
import { titleOf } from "../router/meta";

/**
 * 页面标题区，对齐 AdminLTE 4 的 `.app-content-header`：只剩大标题——面包屑挪到顶栏
 * 导航按钮右侧去了（`components/HeaderBreadcrumb`）。
 *
 * 挂在 `BasicLayout` 的 `<Outlet />` 上方，业务页不用各自写；标题查 `router/meta.ts`
 * （侧栏菜单文案也是那一份）。路径没登记（404、组件预览的 `/dev/*`）就整块不渲染。
 */
export default function PageHeader() {
  const { pathname } = useLocation();
  const { token } = antdTheme.useToken();
  const title = titleOf(pathname);
  if (!title) return null;

  return (
    <header style={{ padding: "4px 0 16px" }}>
      {/*
        每页主标题必须是 h1（AdminLTE 的 .app-content-header 也是 h1），读屏按标题导航时才
        不会整页掉到第三级。字号写回 h3 那一档（fontSizeHeading3），只换语义不动外观。
      */}
      <Typography.Title level={1} style={{ margin: 0, fontSize: token.fontSizeHeading3 }}>
        {title}
      </Typography.Title>
    </header>
  );
}
