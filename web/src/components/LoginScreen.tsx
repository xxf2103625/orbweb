import { useState } from "react";
import { Alert, Button, Card, Input, Typography } from "antd";
import { LockOutlined } from "@ant-design/icons";
import { useQueryClient } from "@tanstack/react-query";
import { ApiError } from "../api/http";
import { useSession } from "../store/session";

/**
 * 没有有效会话时整个页面就是这一屏(门在 `router/BasicLayout.tsx`):菜单、面包屑、别的页面都不
 * 渲染,所以「没登录只能看登录页」不靠每个页面自己判断(docs/07-admin-api.md 的「认证」)。
 *
 * 只有一个密码框,屏上没有别的字,也没有账号框:登录不要账号名(密码就是全部凭据),账号叫什么是配置里
 * `server.admin.account` 那一行的事,登录后顶栏上就是它。密码从哪来、怎么换、会话活多久是文档的事(docs/07-admin-api.md
 * 的「认证」、docs/05-operations.md 的「密码从哪来,怎么换」),这一屏只负责把密码要到手。密码只出现
 * 在 `POST /login` 这一次请求里,之后靠 HttpOnly 的会话 cookie,浏览器存储里不留凭据。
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
        <Input.Password
          style={{ marginTop: 0 }}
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
      </Card>
    </div>
  );
}
