import { useEffect, useRef, useState } from "react";
import { App, Button, Card, Popconfirm, Space, Spin, Switch, Tag, Typography } from "antd";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useParams } from "react-router";
import { checkSite, getSites, getSite, putSite, setSiteEnabled } from "../api/orbweb";
import { errorsOf, isConflict } from "../api/http";
import { useApiReady } from "../store/session";
import QueryState from "../components/QueryState";
import ErrorList from "../components/ErrorList";
import YamlEditor, { type YamlEditorHandle } from "../components/YamlEditor";
import { diffLines } from "../components/diff";
import DiffPreview from "../components/DiffPreview";
import NoteInput from "../components/NoteInput";

/**
 * 站点编辑器:改的就是文件里的那几行。
 *
 * 保存不直接生效(docs/09-web-ui.md 的「预览后应用」):先 `POST /check/site` —— 它把这块拼回
 * **运行中的那份配置**再校验,所以 `upstream:` 指不存在的后端会被抓住,单看这一块是看不出来的;
 * 然后给一次 diff;确认才发 `PUT /sites/{name}` + `If-Match`。412 不静默覆盖:停下来让用户选
 * 「重新拉取」还是「明确覆盖」。
 *
 * 编辑器只碰这一块,不解析整份文件 —— 后端 `edit.rs` 是按行区间替换的,注释与键顺序因此留得住
 * (验收标准就是「改一个键之后 git diff 只有那一行」)。
 */
export default function SiteEditor() {
  const { name: raw = "" } = useParams();
  const name = decodeURIComponent(raw);
  const { message } = App.useApp();
  const client = useQueryClient();
  const ready = useApiReady();
  const query = useQuery({ queryKey: ["site", name], queryFn: () => getSite(name), enabled: ready });
  // 开关显示的是**服务端那份**的启停状态(`GET /sites` 的行),不是从编辑器正文里正则出来的:
  // 正文里可能有别的 `enabled:`(注释、嵌套键),而开关管的从来不是草稿,是文件里的那个键。
  const sites = useQuery({ queryKey: ["sites"], queryFn: getSites, enabled: ready, refetchInterval: 15_000 });

  // null = 没有本地改动,显示的就是后端刚给的那份文本
  const [draft, setDraft] = useState<string | null>(null);
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState<"check" | "save" | "toggle" | null>(null);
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
      // 「预览后应用」的第一步(docs/09-web-ui.md):写之前必须过一次校验。放在保存这一刻,而不是
      // 指望用户先点「校验」—— 正文随时会被改,只有此刻这次对得上要写出去的内容。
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

  const toggle = async (enabled: boolean, why?: string) => {
    setBusy("toggle");
    try {
      await setSiteEnabled(name, enabled, query.data?.etag ?? null, why);
      message.success(`已${enabled ? "启用" : "停用"}「${name}」`);
      await query.refetch();
      await client.invalidateQueries({ queryKey: ["sites"] });
    } catch (error) {
      message.error(error instanceof Error ? error.message : String(error));
      await query.refetch();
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
        const row = sites.data?.sites.find((site) => site.name === name);
        const view = diffLines(original, text);
        return (
          <Space direction="vertical" size={12} style={{ width: "100%" }}>
            <Card
              size="small"
              styles={{ body: { padding: "8px 12px" } }}
              title={
                <Space size={8} wrap>
                  <Typography.Text code>{data.file ?? "入口文件"}</Typography.Text>
                  {dirty ? <Tag color="blue">未保存</Tag> : null}
                </Space>
              }
              extra={
                <Space size={8}>
                  <Space size={4}>
                    <Typography.Text type="secondary">启用</Typography.Text>
                    {/* 开关写的是文件,不是运行状态:点一下就落盘,而「凌晨三点把它摘下来」这只手
                        也可能点错。所以确认框点名改的是哪个文件、说清立刻生效,顺手给一行备注。
                        开关是 `checked={…}` 受控的,不确认就不动。 */}
                    <Popconfirm
                      title={`${row?.enabled === false ? "启用" : "停用"}站点「${name}」?`}
                      description={
                        <Space direction="vertical" size={6} style={{ maxWidth: 300 }}>
                          <div>
                            {`改的是定义它的那个文件里的 \`enabled:\` 那一行:${data.file ?? "入口文件"};立刻生效,不用重启。`}
                          </div>
                          {row?.enabled === false ? null : (
                            <div>停用之后,原来由它接的 Host 会落到别的站点上,没人认领就吃 404。</div>
                          )}
                          <NoteInput value={note} onChange={setNote} width={280} />
                        </Space>
                      }
                      okText={row?.enabled === false ? "启用" : "停用"}
                      cancelText="先不动"
                      okButtonProps={{ danger: row?.enabled !== false, loading: busy === "toggle" }}
                      onConfirm={() => void toggle(row?.enabled !== false, note)}
                    >
                      <Switch
                        size="small"
                        checked={row?.enabled ?? true}
                        disabled={busy !== null || !data.text.trim()}
                        loading={busy === "toggle"}
                        aria-label="启用这个站点"
                      />
                    </Popconfirm>
                  </Space>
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
                </Space>
              }
            >
              <YamlEditor
                ref={editor}
                value={text}
                onChange={setDraft}
                onSubmit={dirty ? () => void save(false) : undefined}
                invalid={errors.length > 0}
                rows={22}
                aria-label={`${name} 的 YAML`}
                extra={
                  <>
                    <span>只改这一块;其余行原样写回</span>
                  </>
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
            <Typography.Text type="secondary">
              改名或删站点得动整份文件(<Link to="/config">配置页</Link>):`PUT /sites/{name}` 只替换
              <Typography.Text code>{name}</Typography.Text> 这一块,正文里的 <Typography.Text code>name</Typography.Text>{" "}
              与路径不一致就是 422。
            </Typography.Text>
          </Space>
        );
      }}
    </QueryState>
  );
}
