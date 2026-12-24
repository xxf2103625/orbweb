import { Button, Result, Typography } from "antd";
import { Link } from "react-router";
import { HOME_PATH } from "../router/meta";

export default function NotFound() {
  return (
    <Result
      status="404"
      title="404"
      subTitle="这个地址在 orbweb 管理页面里没有对应的视图。"
      extra={
        <Button type="primary">
          <Link to={HOME_PATH}>回站点列表</Link>
        </Button>
      }
    >
      <Typography.Paragraph type="secondary" style={{ textAlign: "center" }}>
        能走的地址只有 <Typography.Text code>/overview</Typography.Text>、
        <Typography.Text code>/sites</Typography.Text>、
        <Typography.Text code>/site/&lt;名字&gt;</Typography.Text>、
        <Typography.Text code>/upstreams</Typography.Text>、<Typography.Text code>/certs</Typography.Text>
        与 <Typography.Text code>/config</Typography.Text>。
      </Typography.Paragraph>
    </Result>
  );
}
