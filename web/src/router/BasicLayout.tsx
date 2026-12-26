import { useEffect, useState } from "react";
import { Breadcrumb, Button, Layout, Menu, Space, Spin, Tag, type MenuProps } from "antd";
import {
  CloudServerOutlined,
  DashboardOutlined,
  FileSearchOutlined,
  KeyOutlined,
  LineChartOutlined,
  ProfileOutlined,
  SettingOutlined,
} from "@ant-design/icons";
import { useQueryClient } from "@tanstack/react-query";
import { Link, Outlet, useLocation, useNavigate } from "react-router";
import { useSession } from "../store/session";
import { useResolvedTheme } from "../store/theme";
import useHiddenTab from "../hooks/useHiddenTab";
import { useStatus } from "../hooks/useStatus";
import { duration } from "../format";
import { crumbsFor } from "./meta";
import LoginScreen from "../components/LoginScreen";
import PageHeader from "../components/PageHeader";
import ThemeToggle from "../components/ThemeToggle";
import { headerBg, siderBg } from "../styles/theme";

const { Header, Sider, Content } = Layout;

/** 侧栏宽度沿用 rtemp 那套(AdminLTE 4 的 --lte-sidebar-width 与折叠档) */
const SIDEBAR_W = 250;
const SIDEBAR_MINI_W = 74;

const MENU: MenuProps["items"] = [
  { key: "/overview", icon: <DashboardOutlined />, label: "概览" },
  { key: "/sites", icon: <ProfileOutlined />, label: "站点" },
  { key: "/upstreams", icon: <CloudServerOutlined />, label: "后端" },
  { key: "/certs", icon: <KeyOutlined />, label: "证书" },
  { key: "/config", icon: <SettingOutlined />, label: "配置" },
  { key: "/logs", icon: <FileSearchOutlined />, label: "日志" },
  { key: "/metrics", icon: <LineChartOutlined />, label: "指标" },
];

/**
 * 顶栏的退出:`POST /logout` 让服务端忘掉这个会话,两个 cookie 一起过期。登录不在这里 —— 没登录
 * 的时候整个页面是 `components/LoginScreen`,这个按钮那时候根本不存在。
 */
function LogoutButton() {
  const logout = useSession((state) => state.logout);
  const client = useQueryClient();
  const [busy, setBusy] = useState(false);
  return (
    <Button
      size="small"
      loading={busy}
      onClick={async () => {
        setBusy(true);
        try {
          await logout();
          await client.invalidateQueries();
        } finally {
          setBusy(false);
        }
      }}
    >
      退出
    </Button>
  );
}

export default function BasicLayout() {
  const hidden = useHiddenTab();
  const mode = useResolvedTheme();
  const navigate = useNavigate();
  const { pathname } = useLocation();
  const { who, probed, probe } = useSession();
  const status = useStatus(hidden);
  const [collapsed, setCollapsed] = useState(false);

  // 打开页面先问一次 `/whoami`:会话 cookie 可能还活着(刷新、重开标签),活着就不该再要一遍密码。
  // 问出来才有页面看,问不出来就是登录屏(下面两道门)。
  useEffect(() => {
    void probe();
  }, [probe]);

  // /site/<名字> 的站点名进面包屑,不然「站点编辑」四个字看不出在改哪一个。这一行在两道门**之前**
  // 跑,而 `decodeURIComponent("/site/%zz")` 抛 URIError —— 抛出去整屏就成了挂在根路由上的
  // RouteError,那是门外的东西(未登录的人于是看得见错误页)。解不开就原样用。
  const rawSite = pathname.startsWith("/site/") ? pathname.slice(6) : "";
  let siteName: string | undefined;
  if (rawSite) {
    try {
      siteName = decodeURIComponent(rawSite);
    } catch {
      siteName = rawSite;
    }
  }
  const crumbs = crumbsFor(pathname, siteName);
  const selected = pathname.startsWith("/site/") ? "/sites" : pathname;

  // 第一次 `/whoami` 还没回来:哪一页都不给,免得菜单先亮一下又换成登录屏,也免得各页的查询在还
  // 不知道有没有会话的时候就开始跑。
  if (!probed) {
    return (
      <Layout style={{ minHeight: "100vh" }}>
        <Content style={{ display: "grid", placeItems: "center" }}>
          <Spin />
        </Content>
      </Layout>
    );
  }
  // 没有效会话:只有登录页。菜单、面包屑、其它路由都不渲染,所以直接敲 /ui/sites 也进不去,
  // 登录成功之后当前这个 URL 就是原本想去的那一页。
  if (!who) return <LoginScreen />;

  return (
    <Layout style={{ minHeight: "100vh" }}>
      <Sider
        width={SIDEBAR_W}
        collapsedWidth={SIDEBAR_MINI_W}
        collapsible
        collapsed={collapsed}
        onCollapse={setCollapsed}
        style={{ background: siderBg(mode) }}
      >
        <div style={{ padding: "16px 12px", color: "#fff", fontWeight: 600 }}>
          {collapsed ? "orb" : "orbweb 管理"}
        </div>
        <Menu
          theme="dark"
          mode="inline"
          selectedKeys={[selected]}
          items={MENU}
          onClick={({ key }) => navigate(key)}
        />
      </Sider>
      <Layout>
        <Header
          style={{
            background: headerBg(mode),
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            paddingInline: 16,
          }}
        >
          <Breadcrumb
            items={(crumbs ?? [{ key: "home", title: "概览" }]).map((c) => ({
              title: c.href ? <Link to={c.href}>{c.title}</Link> : c.title,
            }))}
          />
          <Space size="small">
            {status.data ? (
              <>
                <Tag>v{status.data.version}</Tag>
                <Tag>运行 {duration(status.data.uptime_secs)}</Tag>
                <Tag>{status.data.listeners.reduce((n, l) => n + l.sites, 0)} 站点</Tag>
              </>
            ) : (
              <Tag>没连上</Tag>
            )}
            <Tag color="green">{who.name}</Tag>
            <LogoutButton />
            <ThemeToggle />
          </Space>
        </Header>
        <Content style={{ padding: 16 }}>
          <PageHeader />
          <Outlet />
        </Content>
      </Layout>
    </Layout>
  );
}
