import { useState } from "react";
import { Alert, Button, Card, Input, Typography } from "antd";
import { LockOutlined, UserOutlined } from "@ant-design/icons";
import { useQueryClient } from "@tanstack/react-query";
import { ApiError } from "../api/http";
import { useSession } from "../store/session";

/** 账号写死在服务端(`src/account.rs` 里的 `ACCOUNT`),页面上没有第二个可填的东西 */
const ACCOUNT = "orbweb";

/**
 * 没有有效会话时整个页面就是这一屏(门在 `router/BasicLayout.tsx`):菜单、面包屑、别的页面都不
 * 渲染,所以「没登录只能看登录页」不靠每个页面自己判断(docs/07-admin-api.md 的「认证」)。
 *
 * 只有一个密码框。密码只出现在 `POST /login` 这一次请求里,之后靠 HttpOnly 的会话 cookie,浏览器
 * 存储里不留凭据。这张卡片也是页面唯一解释「密码从哪来、怎么换」的地方,所以两种来源都要说到:
 * 写了 `server.admin.password` 就以它为准(没有那个文件),没写才是生成一个并记在
 * `admin-account.json` 里(0600)。
 */
export default function LoginScreen() {
  const login = useSession((state) => state.login);
  const probe = useSession((state) => state.probe);
  const probeError = useSession((state) => state.probeError);
  const client = useQueryClient();
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);

  const submit = async () => {
    if (!password || busy) return;
    setBusy(true);
    setProblem(null);
    try {
      // 服务端说了算:401 是密码不对,429 的正文里写着还要等多久,两句都原样给人看
      const who = await login(password);
      if (!who) {
        setProblem("登录成功了,但 `/whoami` 没认出这个会话:再试一次");
        return;
      }
      setPassword("");
      // 上一次会话留下的查询结果不该跟着新会话继续显示
      await client.invalidateQueries();
    } catch (e) {
      setProblem(e instanceof ApiError ? e.message : "登录失败");
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      style={{
        minHeight: "100vh",
        display: "grid",
        placeItems: "center",
        padding: 16,
      }}
    >
      <Card style={{ width: 380 }}>
        <Typography.Title level={4} style={{ marginTop: 0 }}>
          orbweb 管理后台
        </Typography.Title>
        <Typography.Paragraph type="secondary">
          登录后才看得到概览、站点、后端、证书、配置、日志与指标。会话在这个进程里,服务重启就要重新登录。
        </Typography.Paragraph>
        <Input value={ACCOUNT} prefix={<UserOutlined />} readOnly aria-label="账号" />
        <Input.Password
          style={{ marginTop: 8 }}
          placeholder="密码"
          prefix={<LockOutlined />}
          value={password}
          autoFocus
          onChange={(e) => setPassword(e.target.value)}
          onPressEnter={() => void submit()}
          aria-label="密码"
        />
        <Button
          block
          type="primary"
          style={{ marginTop: 12 }}
          loading={busy}
          disabled={!password}
          onClick={() => void submit()}
        >
          登录
        </Button>
        {problem ? <Alert type="error" showIcon style={{ marginTop: 12 }} title={problem} /> : null}
        {/* 问 `/whoami` 没问通(不是 401):会话可能还活着,别让人以为密码错了 */}
        {probeError && !problem ? (
          <Alert
            type="warning"
            showIcon
            style={{ marginTop: 12 }}
            title={`问 \`/whoami\` 没问通:${probeError}`}
            description="这不是密码不对。管理口此刻答不上来,或者这个地址不在 server.admin.allow 里。"
            action={
              <Button size="small" onClick={() => void probe()}>
                再试一次
              </Button>
            }
          />
        ) : null}
        <Typography.Paragraph type="secondary" style={{ marginTop: 12, marginBottom: 0, fontSize: 12 }}>
          没写 <Typography.Text code>server.admin.password</Typography.Text> 时,密码在服务端启动时打到
          console,也记在配置目录的 <Typography.Text code>admin-account.json</Typography.Text>{" "}
          里(0600),删掉那个文件再重启就是换一个密码;写了就以配置为准,那个文件既不读也不写。
        </Typography.Paragraph>
      </Card>
    </div>
  );
}
