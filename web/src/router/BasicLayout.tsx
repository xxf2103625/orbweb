import { useEffect, useState } from "react";
import {
  Alert,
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
 * 顶栏的 token 输入框。orbweb 没有登录接口,凭据就是 `server.admin` 里配的 token,
 * 所以「登录」= 把 token 填进来并问一次 `/whoami`(角色决定这一页给不给写按钮)。
 */
function TokenBar() {
  const { setToken, probe } = useSession();
  const client = useQueryClient();
  const [draft, setDraft] = useState("");

  // 打开页面先问一次 `/whoami`:sessionStorage 里可能有上次填的 token,而服务端也可能压根没配
  // 凭据(匿名可读)。问出来的身份决定写按钮,也决定各页面的查询要不要开始跑。
  useEffect(() => {
    void probe();
  }, [probe]);

  const submit = async () => {
    setToken(draft);
    const who = await probe();
    if (who) {
      // 之前被 `enabled: false` 挡住的查询现在该动了(见 store/session.ts 的 useApiReady)
      await client.invalidateQueries();
    }
  };

  return (
    <Space.Compact>
      <Input
        size="small"
        style={{ width: 190 }}
        type="password"
        placeholder="admin token"
        value={draft}
        onChange={(e) => setDraft(e.target.value)}
        onPressEnter={() => void submit()}
        aria-label="admin token"
      />
      <Button size="small" onClick={() => void submit()}>
        用这个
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
            <TokenBar />
            <ThemeToggle />
          </Space>
        </Header>
        <Content style={{ padding: 16 }}>
          {!token && (
            <Alert
              type="info"
              showIcon
              style={{ marginBottom: 16 }}
              message="还没有 token"
              description={
                <>
                  在上方填一个 <Typography.Text code>server.admin</Typography.Text> 里的凭据。
                  <Typography.Text code>{HOME_PATH}</Typography.Text> 之外的每个接口都要它;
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
