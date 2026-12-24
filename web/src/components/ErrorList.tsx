import { Alert } from "antd";

/**
 * `POST /check`、`POST /check/site`、`PUT` 的 422 正文(`{"ok":false,"errors":[…]}`)列在表单下方。
 *
 * 不进全局 toast:toast 会自己消失,而一份没过校验的配置需要逐条读完才知道改哪儿 ——
 * `api/http.ts` 里这些请求都是 `silent` 的,列表是它们唯一的出口。句子是后端写的中文
 * (`config.rs` 的 validate),这里一字不改,只排版。
 */
export default function ErrorList({
  errors,
  title = "校验未通过,配置没有改动",
}: {
  errors: string[];
  title?: string;
}) {
  if (errors.length === 0) return null;
  return (
    <Alert
      type="error"
      showIcon
      title={title}
      description={
        <ul style={{ margin: "4px 0 0", paddingInlineStart: 20 }}>
          {errors.map((error) => (
            <li key={error} style={{ fontFamily: "ui-monospace, Menlo, monospace", fontSize: 12.5 }}>
              {error}
            </li>
          ))}
        </ul>
      }
    />
  );
}
