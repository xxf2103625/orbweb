import { Alert, Button, Tooltip } from "antd";
import { locateError, spotVia } from "../locateError";

/**
 * `POST /check`、`POST /check/site`、`PUT` 的 422 正文(`{"ok":false,"errors":[…]}`)列在表单下方。
 *
 * 不进全局 toast:toast 会自己消失,而一份没过校验的配置需要逐条读完才知道改哪儿 ——
 * `api/http.ts` 里这些请求都是 `silent` 的,列表是它们唯一的出口。句子是后端写的中文
 * (`config.rs` 的 validate),这里一字不改,只排版。
 *
 * 给了 `text`(编辑器里的正文)与 `onLocate`,每条错误前面多一个「第 N 行」:点了让编辑器滚过去
 * 并把那一行选上。位置是从句子里读出来的(`locateError.ts`),读不出来的那条就没有按钮 ——
 * 而按钮的 title 会写清这个行号是后端给的还是这里按值找到的,后者可能命中第一处。
 */
export default function ErrorList({
  errors,
  title = "校验未通过,配置没有改动",
  text,
  onLocate,
}: {
  errors: string[];
  title?: string;
  /** 编辑器里的当前正文;不给就是不定位(表单弹窗没有正文可指) */
  text?: string;
  onLocate?: (line: number) => void;
}) {
  if (errors.length === 0) return null;
  const spots = text === undefined || !onLocate ? [] : errors.map((error) => locateError(text, error));
  return (
    <Alert
      type="error"
      showIcon
      title={title}
      description={
        <ul style={{ margin: "4px 0 0", paddingInlineStart: 20 }}>
          {errors.map((error, i) => {
            const spot = spots[i];
            return (
              <li key={`${i}-${error}`} style={{ fontFamily: "ui-monospace, Menlo, monospace", fontSize: 12.5 }}>
                {spot ? (
                  <Tooltip title={spotVia(spot.via)}>
                    <Button
                      size="small"
                      type="link"
                      style={{ height: "auto", padding: "0 4px" }}
                      onClick={() => onLocate?.(spot.line)}
                    >
                      第 {spot.line} 行
                    </Button>
                  </Tooltip>
                ) : null}
                {error}
              </li>
            );
          })}
        </ul>
      }
    />
  );
}
