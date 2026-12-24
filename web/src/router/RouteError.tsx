import { Button, Result, Typography } from "antd";
import { isRouteErrorResponse, useRouteError } from "react-router";

/**
 * 懒加载 chunk 拉不到：多半是刚部署过，浏览器里那份 index.html 还引用着旧 hash 的
 * chunk（或这次请求的 chunk 网络失败）。这种错重试渲染没用——文件已经不在原地，
 * 必须整页重载去拿新的 index.html。
 */
function isChunkError(message: string): boolean {
  return /dynamically imported module|Loading chunk [\w-]+ failed|Importing a module script failed|error loading dynamically imported module/i.test(
    message,
  );
}

/**
 * 路由级错误兜底（挂在 router 根路由的 errorElement）。
 * 没有它，任何页面 render 抛错都会卸载整棵 React 树——只剩白屏，用户只能强刷，
 * 也不知道该干什么。这里给出处置：资源过期就重载，其余给回首页与重试。
 */
export default function RouteError() {
  const error = useRouteError();
  const response = isRouteErrorResponse(error) ? error : null;
  const message = response
    ? `${response.status} ${response.statusText}`
    : error instanceof Error
      ? error.message
      : String(error);

  if (isChunkError(message)) {
    return (
      <Result
        status="warning"
        title="页面资源已更新"
        subTitle="新版本已发布，本地还引用着旧的页面文件。重新加载即可，登录状态不会丢。"
        extra={
          <Button type="primary" onClick={() => window.location.replace(window.location.href)}>
            重新加载
          </Button>
        }
      />
    );
  }

  return (
    <Result
      status="error"
      title="页面出错了"
      subTitle="这个页面渲染时抛了异常，其它页面通常仍然可用。"
      extra={
        <>
          <Button type="primary" onClick={() => window.location.replace(window.location.href)}>
            重新加载
          </Button>
          <Button
            style={{ marginInlineStart: 8 }}
            onClick={() => window.location.replace("/dashboard")}
          >
            回首页
          </Button>
        </>
      }
    >
      <Typography.Paragraph type="secondary" style={{ marginBottom: 0 }}>
        <Typography.Text code>{message}</Typography.Text>
      </Typography.Paragraph>
    </Result>
  );
}
