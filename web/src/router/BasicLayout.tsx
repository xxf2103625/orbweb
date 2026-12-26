import { useEffect, useState } from "react";
import {
  Alert,
  App,
  Breadcrumb,
  Button,
  Drawer,
  Input,
  Layout,
  Menu,
  Popover,
  Space,
  Spin,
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
  MenuOutlined,
  ProfileOutlined,
  SettingOutlined,
  WifiOutlined,
} from "@ant-design/icons";
import { useQueryClient } from "@tanstack/react-query";
import { Link, Outlet, useLocation, useNavigate } from "react-router";
import { ApiError } from "../api/http";
import { putAccount } from "../api/orbweb";
import { useSession } from "../store/session";
import { useResolvedTheme } from "../store/theme";
import useHiddenTab from "../hooks/useHiddenTab";
import { useAtLeast } from "../hooks/useAtLeast";
import { useStatus } from "../hooks/useStatus";
import { duration } from "../format";
import { crumbsFor } from "./meta";
import Hint from "../components/Hint";
import LoginScreen from "../components/LoginScreen";
import PageHeader from "../components/PageHeader";
import ThemeToggle from "../components/ThemeToggle";
import { headerBg, siderBg } from "../styles/theme";

const { Header, Sider, Content } = Layout;

/**
 * 断点与形状照 rtemp 那套后台模版(也就是 AdminLTE 4 的出厂设置):≥992px(lg)侧栏常驻、可以
 * 收成 74px 的图标条;以下侧栏**整体离屏**,由顶栏的汉堡拉成左边的抽屉,遮罩一点即关。顶栏自己
 * 始终在(sticky),只是次要内容按档隐藏(≈AdminLTE 的 `d-none d-md-block`)。断点判定见
 * `hooks/useAtLeast.ts`。
 */
/** 侧栏宽度:AdminLTE 的 --lte-sidebar-width;折叠档是它的 4.6rem */
const SIDEBAR_W = 250;
const SIDEBAR_MINI_W = 74;

/** 抽屉的可访问名来源:品牌块(侧栏与抽屉互斥渲染,这个 id 不会重复) */
const NAV_BRAND_ID = "app-nav-brand";

/**
 * 侧栏顶部那块。宽屏折叠态只留字母块(AdminLTE 折叠时也是藏 `.brand-text` 的);侧栏两个模式
 * 下都是深色 navy,标题色必须自己给 —— 亮色模式下继承来的是深色正文色,压在 navy 上看不见。
 */
function brand(compact: boolean, id?: string) {
  return (
    <div
      id={id}
      style={{
        height: 56,
        margin: "4px 8px",
        display: "flex",
        alignItems: "center",
        justifyContent: compact ? "center" : "flex-start",
        gap: 10,
        padding: compact ? 0 : "0 12px",
        fontWeight: 600,
        fontSize: 16,
        whiteSpace: "nowrap",
        overflow: "hidden",
        color: "rgba(255, 255, 255, 0.92)",
      }}
    >
      <span className="app-logo-mark">o</span>
      {compact ? null : "orbweb 管理"}
    </div>
  );
}

const MENU: MenuProps["items"] = [
  { key: "/overview", icon: <DashboardOutlined />, label: "概览" },
  { key: "/sites", icon: <ProfileOutlined />, label: "站点" },
  { key: "/upstreams", icon: <CloudServerOutlined />, label: "后端" },
  { key: "/listeners", icon: <WifiOutlined />, label: "监听口" },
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

/**
 * 顶栏的账号,点一下改名(`PUT /account`)。名字只是「这个后台叫什么」——启动行、审计、`/whoami`
 * 跟着它,登录本身只认密码,所以改名不用重启,下一个请求就是新名字。服务端同时把它写回配置目录的
 * `admin-account.txt` 第一行;写不进去(目录只读)时 `persisted: false`,那句话原样显示,重启回到旧名。
 */
function AccountTag({ name }: { name: string }) {
  const probe = useSession((state) => state.probe);
  const { message } = App.useApp();
  const [open, setOpen] = useState(false);
  const [draft, setDraft] = useState(name);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const next = draft.trim();
  const save = async () => {
    setBusy(true);
    setProblem(null);
    try {
      const result = await putAccount(next);
      // 名字是 `/whoami` 报的,问一次让顶栏与后面每个页面的显示跟上。
      await probe();
      if (result.persisted) {
        message.success(`账号改成「${result.name}」,已写进 ${result.file}`);
        setOpen(false);
      } else {
        setProblem(
          `这个后台现在叫「${result.name}」,但没写进 ${result.file}(${result.reason ?? "写不进去"});重启就回到「${result.previous}」。`,
        );
      }
    } catch (e) {
      setProblem(e instanceof ApiError ? e.message : "改不了这个名字");
    } finally {
      setBusy(false);
    }
  };
  return (
    <Popover
      open={open}
      trigger="click"
      title="改这个后台的账号名"
      onOpenChange={(opened) => {
        setOpen(opened);
        if (opened) {
          setDraft(name);
          setProblem(null);
        }
      }}
      content={
        <Space direction="vertical" size={8} style={{ width: 300 }}>
          <Input
            size="small"
            value={draft}
            autoFocus
            onChange={(e) => setDraft(e.target.value)}
            onPressEnter={() => void save()}
            aria-label="账号名"
          />
          <Typography.Text type="secondary" style={{ fontSize: 12 }}>
            1-64 个 <Typography.Text code>A-Za-z0-9._+-@</Typography.Text>,不能有空格。登录只输密码,
            这个名字是启动行、审计日志与顶栏怎么称呼它。
          </Typography.Text>
          <Button
            size="small"
            type="primary"
            loading={busy}
            disabled={!next || next === name}
            onClick={() => void save()}
          >
            保存
          </Button>
          {problem ? <Alert type="warning" showIcon title={problem} /> : null}
        </Space>
      }
    >
      <Tag color="green" style={{ cursor: "pointer" }}>
        {name}
      </Tag>
    </Popover>
  );
}

export default function BasicLayout() {
  const hidden = useHiddenTab();
  const mode = useResolvedTheme();
  const navigate = useNavigate();
  const { pathname } = useLocation();
  const { who, probed, probe } = useSession();
  const status = useStatus(hidden);
  const wide = useAtLeast("lg");
  const medium = useAtLeast("md");
  const [collapsed, setCollapsed] = useState(false); // 宽屏:收成图标条
  const [drawer, setDrawerOpen] = useState(false); // 窄屏:离屏抽屉

  // 换页、或者窗口拉回宽屏,都把抽屉收掉:否则宽屏上会留一层挡内容的遮罩(抽屉那棵树已经不在
  // 渲染里了,关不掉)
  useEffect(() => {
    setDrawerOpen(false);
  }, [pathname, wide]);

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

  const menu = (
    <Menu
      theme="dark"
      mode="inline"
      selectedKeys={[selected]}
      items={MENU}
      style={{ borderInlineEnd: "none" }}
      // 抽屉里点完就地关掉:点的是「当前已经在这」那一项时 pathname 没变,光靠上面那个 effect
      // 不会重跑,遮罩会一直盖在内容上
      onClick={({ key }) => {
        navigate(key);
        setDrawerOpen(false);
      }}
    />
  );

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
      {wide ? (
        <Sider
          theme="dark"
          width={SIDEBAR_W}
          collapsedWidth={SIDEBAR_MINI_W}
          breakpoint={undefined}
          collapsible
          collapsed={collapsed}
          onCollapse={setCollapsed}
          // 折叠开关在顶栏的汉堡上(AdminLTE 的汉堡就是 sidebar toggle),侧栏底部那条不要
          trigger={null}
        >
          {brand(collapsed)}
          {menu}
        </Sider>
      ) : (
        <Drawer
          placement="left"
          open={drawer}
          onClose={() => setDrawerOpen(false)}
          width={SIDEBAR_W}
          closable={false}
          destroyOnHidden
          // 面板是 role=dialog + aria-modal,但 antd 只在有 title 时才生成命名源,没 title 就是
          // 「无名对话框」。这里不想要 header 那条分隔线,所以把品牌块的 id 当命名源传过去。
          aria-labelledby={NAV_BRAND_ID}
          styles={{
            // 菜单的 darkItemBg 是 transparent,底色得由这层给,和常驻侧栏同一份 navy
            body: { padding: 0, background: siderBg(mode) },
            mask: { background: "rgba(0, 0, 0, 0.2)" },
          }}
        >
          {brand(false, NAV_BRAND_ID)}
          {menu}
        </Drawer>
      )}
      <Layout>
        <Header
          style={{
            // AdminLTE 的 .app-header:不透明底 + 一条 border-bottom,滚过去的页面不从顶栏底下透上来
            background: headerBg(mode),
            borderBottom: "1px solid var(--ant-color-border-secondary)",
            padding: wide ? "0 24px" : "0 8px",
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            position: "sticky",
            top: 0,
            zIndex: 10,
          }}
        >
          <Space align="center" size={wide ? 12 : 4}>
            {/* 触屏不挂 Tooltip(Hint),否则点完没有 mouseleave,提示一直挂在屏幕上 */}
            <Hint title={wide ? (collapsed ? "展开导航" : "收起导航") : "打开导航"}>
              <Button
                type="text"
                size="large"
                aria-label="切换导航"
                aria-expanded={wide ? !collapsed : drawer}
                icon={<MenuOutlined />}
                onClick={() => (wide ? setCollapsed((c) => !c) : setDrawerOpen(true))}
              />
            </Hint>
            {/* 面包屑紧跟导航按钮;窄屏不放(≈AdminLTE 顶栏的 d-none d-md-block) */}
            {medium ? (
              <Breadcrumb
                items={(crumbs ?? [{ key: "home", title: "概览" }]).map((c) => ({
                  title: c.href ? <Link to={c.href}>{c.title}</Link> : c.title,
                }))}
              />
            ) : null}
          </Space>
          <Space size="small">
            {/* 「没连上」任何宽度都要看得见;运行多久、几个站点是次要的,窄屏让位 */}
            {status.data ? (
              medium ? (
                <>
                  <Tag>运行 {duration(status.data.uptime_secs)}</Tag>
                  <Tag>{status.data.sites} 站点</Tag>
                </>
              ) : null
            ) : (
              <Tag>没连上</Tag>
            )}
            <AccountTag name={who.name} />
            <LogoutButton />
            <ThemeToggle />
          </Space>
        </Header>
        <Content style={{ margin: wide ? 24 : 12 }}>
          <PageHeader />
          <Outlet />
        </Content>
      </Layout>
    </Layout>
  );
}
