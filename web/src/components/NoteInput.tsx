import { Input } from "antd";

/**
 * 「为什么改」这一行。写请求把它带成 `X-Orbweb-Note`,服务端把它记进审计那一行(`server.admin.audit_log`
 * 的 JSONL)与 stderr 的日志行 —— **只进这两处**:配置里没有它,diff 与回滚都看不见它。所以去处直接
 * 写在占位符里,不另开一层说明文字。
 *
 * 200 字是后端的截断档(`admin.rs` 的备注清洗),这里同步限住,免得有人写了 500 字以为都记下了。
 */
export default function NoteInput({
  value,
  onChange,
  onEnter,
  width,
}: {
  value: string;
  onChange: (value: string) => void;
  /** 回车就是确认(弹窗里少一次鼠标);不给就是普通输入框 */
  onEnter?: () => void;
  width?: number | string;
}) {
  return (
    <Input
      size="small"
      allowClear
      value={value}
      maxLength={200}
      onChange={(event) => onChange(event.target.value)}
      onPressEnter={onEnter}
      placeholder="为什么改(可选,只进审计日志)"
      aria-label="改动备注"
      style={{ width }}
    />
  );
}
