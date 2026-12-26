import { Alert, Space, Typography } from "antd";
import type { Status } from "../api/types";

/**
 * 回退横幅:`GET /status` 的 `fallback` 非 null 时贴在页面顶部。
 *
 * 意思是入口文件现在起不来(解析失败或校验没过),进程正用上一次能正常启动的那份配置顶着 ——
 * 界面看到的站点、后端全是那份旧配置的,磁盘上的入口文件才是「应该的样子」。修好入口文件再
 * `orbweb reload`(或配置页的「应用磁盘上的改动」)就回到正常。
 */
export default function FallbackNotice({ status }: { status?: Status }) {
  const fallback = status?.fallback;
  if (!fallback) return null;
  return (
    <Alert
      type="warning"
      showIcon
      title={
        <>
          配置回退中:<Typography.Text code>{status?.config ?? "入口文件"}</Typography.Text> 现在起不来
        </>
      }
      description={
        <Space direction="vertical" size={6}>
          <Typography.Text>
            进程正用上一次能正常启动的那份配置顶着:<Typography.Text code>{fallback}</Typography.Text>。
            页面上列出的站点与后端就是那份的内容,不一定是入口文件里写的。
          </Typography.Text>
          <Typography.Text>
            把入口文件修好,再 <Typography.Text code>orbweb reload</Typography.Text>(或配置页的
            「应用磁盘上的改动」)就回到正常。
          </Typography.Text>
        </Space>
      }
    />
  );
}
