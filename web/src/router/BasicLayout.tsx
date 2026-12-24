import { useEffect, useState } from "react";
import {
  Alert,
  App,
  Breadcrumb,
  Button,
  Input,
  Layout,
  Menu,
  Space,
  Tag,
  Typography,
  type MenuProps,
} from "antd";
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
import { canWrite, useSession } from "../store/session";
import { ApiError } from "../api/http";
import { useResolvedTheme } from "../store/theme";
import useHiddenTab from "../hooks/useHiddenTab";
import { useStatus } from "../hooks/useStatus";
import { duration } from "../format";
import { crumbsFor, HOME_PATH } from "./meta";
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
 * 顶栏的登录框与身份区(docs/07-admin-api.md 的「认证」)。默认走 `POST /login`:token 只在这一次
 * 请求里出现,之后靠 HttpOnly 的会话 cookie,浏览器存储里不留凭据。「用 token」是留给 curl 那套的
 * 门 —— 手填的凭据存 sessionStorage,每次请求带 `Authorization`,也是服务端没配凭据时唯一的路。
 */
function AuthBar() {
  const { who, login, logout, setToken, clear, probe } = useSession();
  const { message } = App.useApp();
  const client = useQueryClient();
  const [draft, setDraft] = useState("");
  const [busy, setBusy] = useState(false);
  const [tokenMode, setTokenMode] = useState(false);

  // 打开页面先问一次 `/whoami`:会话 cookie 可能还活着,sessionStorage 里可能有上次填的 token,
  // 而服务端也可能压根没配凭据(匿名可读)。问出来的身份决定写按钮,也决定各页面的查询要不要开始
  // 跑(见 store/session.ts 的 useApiReady)。
  useEffect(() => {
    void probe();
  }, [probe]);

  const submit = async () => {
    const value = draft.trim();
    if (!value) return;
    setBusy(true);
    try {
      if (tokenMode) {
        setToken(value);
        // 401 由拦截器清掉并提示,这里只要问出身份就放行查询
        if (!(await probe())) return;
      } else {
        await login(value);
      }
      setDraft("");
      await client.invalidateQueries();
    } catch (e) {
      // 「不是这里的 token」「一分钟内错太多次,还要等 N 秒」这些句子来自服务端,原样给人看
      message.error(e instanceof ApiError ? e.message : "登录失败");
    } finally {
      setBusy(false);
    }
  };

  const leave = async () => {
    setBusy(true);
    try {
      await logout();
      await client.invalidateQueries();
    } finally {
      setBusy(false);
    }
  };

  if (who?.via === "session") {
    return (
      <Button size="small" loading={busy} onClick={() => void leave()}>
        退出
      </Button>
    );
  }
  if (who?.via === "token") {
    return (
      <Button
        size="small"
        onClick={() => {
          clear();
          void client.invalidateQueries();
        }}
      >
        清除 token
      </Button>
    );
  }
  return (
    <Space.Compact>
      <Input
        size="small"
        style={{ width: 170 }}
        type={tokenMode ? "text" : "password"}
        placeholder={tokenMode ? "admin token" : "token,登录一次"}
        value={draft}
        onChange={(e) => setDraft(e.target.value)}
        onPressEnter={() => void submit()}
        aria-label="admin token"
      />
      <Button size="small" type="primary" loading={busy} onClick={() => void submit()}>
        {tokenMode ? "用这个" : "登录"}
      </Button>
      <Button size="small" type="link" onClick={() => setTokenMode(!tokenMode)}>
        {tokenMode ? "改成登录" : "用 token"}
      </Button>
    </Space.Compact>
  );
}

export default function BasicLayout() {
  const hidden = useHiddenTab();
  const mode = useResolvedTheme();
  const navigate = useNavigate();
  const { pathname } = useLocation();
  const { who, token } = useSession();
  const status = useStatus(hidden);
  const [collapsed, setCollapsed] = useState(false);

  // /site/<名字> 的站点名进面包屑,不然「站点编辑」四个字看不出在改哪一个
  const siteName = pathname.startsWith("/site/") ? decodeURIComponent(pathname.slice(6)) : undefined;
  const crumbs = crumbsFor(pathname, siteName);
  const selected = pathname.startsWith("/site/") ? "/sites" : pathname;
  const writable = canWrite(who);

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
            {who ? (
              <Tag color={writable ? "green" : "gold"}>
                {who.name}·{who.role === "admin" ? "可写" : "只读"}
              </Tag>
            ) : (
              <Tag>未识别</Tag>
            )}
            <AuthBar />
            <ThemeToggle />
          </Space>
        </Header>
        <Content style={{ padding: 16 }}>
          {!token && !who && (
            <Alert
              type="info"
              showIcon
              style={{ marginBottom: 16 }}
              message="还没有登录"
              description={
                <>
                  在上方填一个 <Typography.Text code>server.admin</Typography.Text> 里的 token
                  登录一次;会话在本机进程里,重启服务就要重新登录。
                  <Typography.Text code>{HOME_PATH}</Typography.Text> 之外的每个接口都要凭据;
                  <Typography.Text code>role: viewer</Typography.Text> 的 token 只能读。
                </>
              }
            />
          )}
          {who && !writable && (
            <Alert
              type="warning"
              showIcon
              style={{ marginBottom: 16 }}
              message={`「${who.name}」是只读凭据`}
              description="写请求会被拒(403),所以这里的写按钮都收起来了。要改配置得用 role: admin 的 token。"
            />
          )}
          <PageHeader />
          <Outlet />
        </Content>
      </Layout>
    </Layout>
  );
}
