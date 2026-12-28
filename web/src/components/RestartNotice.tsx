import { Typography } from "antd";

export default function RestartNotice({ changes, configPath }: { changes?: string[]; configPath?: string }) {
  const command = configPath
    ? `orbweb run --upgrade -c '${configPath.replace(/'/g, "'\\''")}'`
    : "orbweb run --upgrade";
  return (
    <div>
      {changes?.length ? <div>{changes.join("；")}。</div> : null}
      <div>结构性改动不能热加载。在 Linux 上可使用以下命令启动新进程并交接监听 socket:</div>
      <Typography.Text copyable code>{command}</Typography.Text>
      <div>交接协议不认证对端,请确保交接 socket 及其目录只对可信用户开放,否则可能遭到冒充或干扰。</div>
      <div>非 Linux 不支持此交接。也可普通重启服务以应用改动,但重启会中断连接。</div>
    </div>
  );
}
