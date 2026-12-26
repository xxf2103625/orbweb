import { Alert, Button, Card, Space, Typography, theme as antdTheme } from "antd";
import type { DiffRow } from "./diff";
import NoteInput from "./NoteInput";

/**
 * 保存前的确认视图:改动清单 + 412 的出口。
 *
 * 「预览后应用」是乐观锁唯一能被用户看见的地方(docs/09-web-ui.md):配置是整块替换,看不见
 * diff 就等于盲改;而 412 必须给两条明确的出路 —— 重新拉取(丢掉自己这份)或者明确覆盖
 * (`If-Match: *`),而不是静默把别人的改动冲掉。站点编辑器与配置页共用它,两边口径一致。
 */
export default function DiffPreview({
  rows,
  added,
  removed,
  conflict,
  busy,
  title = "将写回的改动",
  note,
  onNote,
  onCancel,
  onCheck,
  onConfirm,
  onForce,
  onReload,
}: {
  rows: DiffRow[];
  added: number;
  removed: number;
  conflict: string | null;
  busy: boolean;
  title?: string;
  /** 「为什么改」:给了 `onNote` 就出现在 diff 上面,跟着这次写入一起走 `X-Orbweb-Note` */
  note?: string;
  onNote?: (note: string) => void;
  onCancel: () => void;
  /** 保存前再走一次 `POST /check`:编辑器里改完直接按保存时也有一次校验,这里是第二次机会 */
  onCheck: () => void;
  onConfirm: () => void;
  onForce: () => void;
  onReload: () => void;
}) {
  const { token } = antdTheme.useToken();
  const background = { add: token.colorSuccessBg, del: token.colorErrorBg };
  const ink = { add: token.colorSuccessText, del: token.colorErrorText };
  return (
    <Card
      size="small"
      title={`${title}(+${added} / −${removed})`}
      extra={
        <Space>
          <Button size="small" onClick={onCheck}>
            再校验一次
          </Button>
          <Button size="small" onClick={onCancel}>
            返回编辑
          </Button>
          <Button size="small" type="primary" loading={busy} onClick={onConfirm}>
            确认写回
          </Button>
        </Space>
      }
    >
      {onNote ? (
        <div style={{ marginBottom: 8, maxWidth: 420 }}>
          <NoteInput value={note ?? ""} onChange={onNote} onEnter={onConfirm} />
        </div>
      ) : null}
      {conflict ? (
        <Alert
          type="warning"
          showIcon
          style={{ marginBottom: 8 }}
          title="有人在你读之后改过这份配置"
          description={
            <Space direction="vertical" size={6}>
              <Typography.Text>{conflict}</Typography.Text>
              <Space>
                <Button size="small" onClick={onReload}>
                  重新拉取(放弃我这份)
                </Button>
                <Button size="small" danger onClick={onForce}>
                  用我这份覆盖
                </Button>
              </Space>
            </Space>
          }
        />
      ) : null}
      <div
        style={{
          fontFamily: "ui-monospace, Menlo, monospace",
          fontSize: 12.5,
          maxHeight: 360,
          overflow: "auto",
          whiteSpace: "pre",
        }}
      >
        {rows.length === 0 ? (
          <Typography.Text type="secondary">文本与文件里的一样,没有要写的东西。</Typography.Text>
        ) : null}
        {rows.map((row, index) =>
          row.kind === "gap" ? (
            <div key={index} style={{ color: token.colorTextQuaternary }}>
              {row.text}
            </div>
          ) : (
            <div
              key={index}
              style={{
                background: row.kind === "same" ? undefined : background[row.kind],
                color: row.kind === "same" ? undefined : ink[row.kind],
              }}
            >
              {`${row.kind === "add" ? "+" : row.kind === "del" ? "-" : " "} ${row.text}`}
            </div>
          ),
        )}
      </div>
    </Card>
  );
}
