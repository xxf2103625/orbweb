export default function RestartNotice({ changes }: { changes: string[] }) {
  return (
    <div>
      <div>{changes.join("；")}。</div>
      <div>热加载建不出也搬不动监听口。请重启服务以应用文件中的改动;重启会中断连接。</div>
    </div>
  );
}
