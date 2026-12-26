import { Button, Result, Typography } from "antd";
import { Link } from "react-router";
import { HOME_PATH, ROUTE_META } from "../router/meta";

/**
 * 404:路径没登记(`router/meta.ts` 的 `ROUTE_META` 里查不到)。
 *
 * 底下那份地址清单是从 `ROUTE_META` 现取的,不是手抄的 —— 手抄那份在 `/site/<名字>` 那一屏被删掉
 * 之后还在推荐一个已经不存在的路由,而 `/listeners`、`/logs`、`/metrics` 三个它压根没写。
 */
export default function NotFound() {
  const routes = Object.entries(ROUTE_META);
  return (
    <Result
      status="404"
      title="404"
      subTitle="这个地址在 orbweb 管理页面里没有对应的视图。"
      extra={
        <Button type="primary">
          {/* 按钮去的是 `HOME_PATH`(概览),那就别写「回站点列表」 */}
          <Link to={HOME_PATH}>回概览</Link>
        </Button>
      }
    >
      <Typography.Paragraph type="secondary" style={{ textAlign: "center" }}>
        能走的地址只有
        {routes.map(([path, meta], index) => (
          <span key={path}>
            {index === 0 ? " " : index === routes.length - 1 ? " 与 " : "、"}
            <Typography.Text code>{path}</Typography.Text>({meta.title})
          </span>
        ))}
        。
      </Typography.Paragraph>
    </Result>
  );
}
