import { useEffect, useRef, useState, type ReactNode } from "react";
import { App, Button, Card, Space, Spin, Tag, Typography } from "antd";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { checkSite, getSite, putSite } from "../api/orbweb";
import { errorsOf, isConflict } from "../api/http";
import { useApiReady } from "../store/session";
import { useAtLeast } from "../hooks/useAtLeast";
import QueryState from "./QueryState";
import ErrorList from "./ErrorList";
import YamlEditor, { type YamlEditorHandle } from "./YamlEditor";
import { diffLines } from "./diff";
import DiffPreview from "./DiffPreview";

/** 卡片右上角那些额外的东西(页面在那里放启停开关)要拿的两样东西 */
export interface EditorState {
  /** 打开时拿到的那个 `ETag`;写回要带它,412 之后可以带 `*` 明确覆盖 */
  etag: string | null;
  /** 正在校验还是在写;外面那些按钮这时候都该跟着不动 */
  busy: "check" | "save" | null;
  dirty: boolean;
}

/**
 * 站点编辑的内核:文件里那几行的 YAML + 校验 + diff + 写回,页面与弹窗共用一份。
 *
 * 分成"内核 + 外壳"是因为同一件事有两个入口:列表里的「编辑」开弹窗,「配置」进整屏页。
 * 校验、412 的两条出路、备注、错误定位这些规则只要在一处改了就得两处一起变,所以只留一份实现
 * (`docs/09-web-ui.md` 的「预览后应用」)。
 *
 * 保存不直接生效:先 `POST /check/site` —— 它把这块拼回**运行中的那份配置**再校验,所以
 * `upstream:` 指不存在的后端会被抓住,单看这一块是看不出来的;然后给一次 diff;确认才发
 * `PUT /sites/{name}` + `If-Match`。412 不静默覆盖:停下来让用户选「重新拉取」还是「明确覆盖」。
 *
 * 编辑器只碰这一块,不解析整份文件 —— 后端 `edit.rs` 是按行区间替换的,注释与键顺序因此留得住
 * (验收标准就是「改一个键之后 git diff 只有那一行」)。
 */
export default function SiteEditorCore({
  name,
  rows = 22,
  extra,
  onDirtyChange,
}: {
  name: string;
  /** 编辑器给几行:整屏页给 22,弹窗里 14 就不嫌挤 */
  rows?: number;
  extra?: (state: EditorState) => ReactNode;
  /** 草稿有无本地改动的变化;弹窗拿它把「关闭」写成「丢弃并关闭」 */
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const ready = useApiReady();
  // 手机上卡片标题那行要和三个按钮挤在 367 里,完整路径会把它们挤成一团 —— 文件名够了,全路径
  // 留给悬停(触屏没有悬停,但触屏上也不会拿它去猜路径)
  const wide = useAtLeast("md");
  const query = useQuery({ queryKey: ["site", name], queryFn: () => getSite(name), enabled: ready });

  // null = 没有本地改动,显示的就是后端刚给的那份文本
  const [draft, setDraft] = useState<string | null>(null);
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState<"check" | "save" | null>(null);
  const [diffOpen, setDiffOpen] = useState(false);
  const [conflict, setConflict] = useState<string | null>(null);
  // 「为什么改」:跟着这次写入走 `X-Orbweb-Note`,只进审计与日志,配置里没有它
  const [note, setNote] = useState("");
  const editor = useRef<YamlEditorHandle>(null);

  const original = query.data?.text ?? "";
  const text = draft ?? original;
  const dirty = draft !== null && draft !== original;
  // 换站点、或者服务端那份文本真的变了(别人写过、自己刚保存完),本地草稿就该让路
  useEffect(() => {
    setDraft(null);
    setErrors([]);
    setConflict(null);
  }, [name, original]);
  useEffect(() => onDirtyChange?.(dirty), [dirty, onDirtyChange]);

  const runCheck = async (): Promise<boolean> => {
    setBusy("check");
    try {
      await checkSite(name, text);
      setErrors([]);
      message.success("校验通过");
      return true;
    } catch (error) {
      setErrors(errorsOf(error) ?? [error instanceof Error ? error.message : String(error)]);
      return false;
    } finally {
      setBusy(null);
    }
  };

  const save = async (force: boolean) => {
    setBusy("save");
    try {
      // 「预览后应用」的第一步:写之前必须过一次校验。放在保存这一刻,而不是指望用户先点
      // 「校验」—— 正文随时会被改,只有此刻这次对得上要写出去的内容。
      await checkSite(name, text);
      setErrors([]);
      const result = await putSite(name, text, force ? "*" : (query.data?.etag ?? null), note);
      // 什么都没写 = 片段里本来就是这份内容,那就说出来,别报「已生效」
      if (result.unchanged) message.info(result.note ?? "文件里已经是这个内容,没有改动");
      else message.success(`已保存「${name}」`);
      setNote("");
      setDiffOpen(false);
      setConflict(null);
      await query.refetch();
      await client.invalidateQueries({ queryKey: ["sites"] });
      await client.invalidateQueries({ queryKey: ["status"] });
      return true;
    } catch (error) {
      if (isConflict(error)) setConflict(error.message);
      else setErrors(errorsOf(error) ?? [error instanceof Error ? error.message : String(error)]);
      return false;
    } finally {
      setBusy(null);
    }
  };

  return (
    <QueryState
      query={query}
      loading={
        <Card size="small">
          <Spin />
        </Card>
      }
    >
      {(data) => {
        const view = diffLines(original, text);
        // 宽屏放卡片头右侧;手机上卡片头那一行是 `title` 让位、`extra` 不让的 flex,四个控件能把
        // 标题挤成「preview-st」,所以窄屏把它们挪到正文顶上,整行都是它们的
        const controls = (
          <>
            {extra?.({ etag: query.data?.etag ?? null, busy, dirty })}
            <Button
              size="small"
              disabled={!dirty || busy !== null}
              onClick={() => {
                // 错误列表说的是那份草稿,草稿丢了它就没有读者了 —— 留着会给一份干净的正文挂红框
                setDraft(null);
                setErrors([]);
              }}
            >
              放弃修改
            </Button>
            <Button size="small" loading={busy === "check"} disabled={busy !== null} onClick={() => void runCheck()}>
              校验
            </Button>
            <Button
              size="small"
              type="primary"
              disabled={!dirty || busy !== null}
              onClick={() => {
                setConflict(null);
                setDiffOpen(true);
              }}
            >
              保存…
            </Button>
          </>
        );
        return (
          <Space direction="vertical" size={12} style={{ width: "100%" }}>
            <Card
              size="small"
              styles={{ body: { padding: "8px 12px" } }}
              // 标题放站点名,文件全路径改到编辑器那一行去说 —— 那里整行都是它的
              title={
                <Space size={8} wrap>
                  <Typography.Text code>{name}</Typography.Text>
                  {dirty ? <Tag color="blue">未保存</Tag> : null}
                </Space>
              }
              extra={wide ? <Space size={8}>{controls}</Space> : null}
            >
              {wide ? null : <Space size={8} wrap style={{ marginBottom: 8 }}>{controls}</Space>}
              <YamlEditor
                ref={editor}
                value={text}
                onChange={setDraft}
                onSubmit={dirty ? () => void save(false) : undefined}
                invalid={errors.length > 0}
                rows={rows}
                aria-label={`${name} 的 YAML`}
                extra={
                  <span>
                    {`只改 ${wide ? (data.file ?? "入口文件") : (data.file?.split("/").pop() ?? "入口文件")} 里这一条;其余行原样写回`}
                  </span>
                }
              />
            </Card>
            {errors.length ? <ErrorList errors={errors} text={text} onLocate={(line) => editor.current?.reveal(line)} /> : null}
            {diffOpen ? (
              <DiffPreview
                rows={view.rows}
                added={view.added}
                removed={view.removed}
                conflict={conflict}
                busy={busy === "save"}
                note={note}
                onNote={setNote}
                onCancel={() => setDiffOpen(false)}
                onCheck={() => void runCheck()}
                onConfirm={() => void save(false)}
                onForce={() => void save(true)}
                onReload={() => {
                  setDiffOpen(false);
                  void query.refetch();
                }}
              />
            ) : null}
          </Space>
        );
      }}
    </QueryState>
  );
}
