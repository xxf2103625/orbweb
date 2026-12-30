import { useEffect, useMemo, useState } from "react";
import { Alert, App, Button, Checkbox, Form, Input, Modal, Radio, Select, Space, Typography } from "antd";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { checkSite, getSite, putSite } from "../api/orbweb";
import { errorsOf, isConflict } from "../api/http";
import { useApiReady } from "../store/session";
import { useStatus } from "../hooks/useStatus";
import { applySiteForm, readSiteForm, type SiteFormValues, type SiteShape } from "../siteForm";
import { listenerOption } from "../listeners";
import QueryState from "./QueryState";
import AiProxyFields from "./AiProxyFields";
import ErrorList from "./ErrorList";
import NoteInput from "./NoteInput";
import DiffPreview from "./DiffPreview";
import { diffLines } from "./diff";

/** 框外那个 `/` 是 `addonBefore` 摆的,所以框里放的是**不带前导斜杠**的那半截(与新建站点同一口径);
 *  写回前 `applySiteForm` 会调 `normalizePath` 补回去,整站就是空框 = `/` */
const inField = (path: string | undefined) => (path ?? "").replace(/^\/+/, "");

/** 表单初值:文件里那几行读出来的第一条 location 就是表单默认指着的那条 */
const initialValues = (shape: SiteShape): SiteFormValues => ({
  serverNames: shape.serverNames,
  listen: shape.listen,
  location: 0,
  path: inField(shape.locations[0]?.path),
  serves: shape.locations[0]?.serves ?? "none",
  upstream: shape.locations[0]?.upstream,
  root: shape.locations[0]?.root,
  ai: shape.locations[0]?.ai,
});

/** 换一条 location:前缀与「回什么」跟着换成那一条的,别的字段不动 */
const pickLocation = (shape: SiteShape, index: number): Partial<SiteFormValues> => {
  const item = shape.locations[index];
  return {
    location: index,
    path: inField(item?.path),
    serves: item?.serves ?? "none",
    upstream: item?.upstream,
    root: item?.root,
    ai: item?.ai,
  };
};

/**
 * 「编辑」弹窗:表单改这一条站点,不是直接编辑 YAML。
 *
 * 字段与「新建站点」同一套(Host、监听口、location 前缀、这一条拿什么回),差别在写回:新建走
 * 整份入口文件(`PUT /config`),这里走条目级接口(`POST /check/site` + `PUT /sites/{name}`),
 * 后端按行区间替换,所以注释、`cache:`、键顺序都原样留着 —— 见 `siteForm.ts`。表单表达不了的
 * 东西(`cache:`、`try_files`、`access:`、限速、改名)不在这里塞,路标指向「配置」那个 YAML 弹窗。
 *
 * 一次只改一条 location:多于一条时表单顶上那条下拉就是干这个的,没选中的那条一个字不动。
 * 校验、diff、412 的两条出路、备注与 YAML 弹窗共用 `DiffPreview` 与同一串调用,两处口径一致。
 */
export default function SiteFormModal({ name, onClose }: { name: string | null; onClose: () => void }) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const ready = useApiReady();
  const status = useStatus();
  const [form] = Form.useForm<SiteFormValues>();
  const [note, setNote] = useState("");
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState<"check" | "save" | null>(null);
  const [diffOpen, setDiffOpen] = useState(false);
  const [conflict, setConflict] = useState<string | null>(null);
  const siteName = name ?? "";
  const query = useQuery({ queryKey: ["site", siteName], queryFn: () => getSite(siteName), enabled: ready && siteName !== "" });

  const original = query.data?.text ?? "";
  const shape = useMemo(() => (original ? readSiteForm(original) : null), [original]);
  // 换站点、或者服务端那份文本真的变了(别人写过、自己刚写回完),表单就该跟着重填
  useEffect(() => {
    if (!shape) return;
    form.setFieldsValue(initialValues(shape));
    setErrors([]);
    setConflict(null);
    setDiffOpen(false);
  }, [shape, form]);

  // `useWatch([])` 给的是**当前已有值**的那几个键:刚打开、`setFieldsValue` 还没落地时它是半份对象,
  // 所以每个字段都要自己兜住默认值 —— 少兜一个,`applySiteForm` 就在 `undefined.length` 上炸
  const watched = Form.useWatch([], form) as Partial<SiteFormValues> | undefined;
  const values: SiteFormValues = {
    serverNames: watched?.serverNames ?? [],
    listen: watched?.listen ?? [],
    location: watched?.location ?? 0,
    path: watched?.path ?? "",
    serves: watched?.serves ?? "none",
    upstream: watched?.upstream,
    root: watched?.root,
    ai: watched?.ai,
  };
  const next = useMemo(() => (shape && !shape.flowStyle ? applySiteForm(original, values) : original), [shape, original, values]);
  const dirty = next !== original;
  const view = diffLines(original, next);

  const listeners = status.data?.listeners ?? [];
  const tlsIds = listeners.filter((row) => row.tls).map((row) => row.listen);
  const chosen = watched?.listen ?? [];
  const onHttps = tlsIds.length > 0 && tlsIds.every((id) => chosen.includes(id));
  const serves = watched?.serves ?? "upstream";
  const toggleHttps = (on: boolean) => {
    const plain = ((form.getFieldValue("listen") as string[] | undefined) ?? []).filter((id) => !tlsIds.includes(id));
    form.setFieldValue("listen", on ? [...plain, ...tlsIds] : plain);
  };

  const runCheck = async (): Promise<boolean> => {
    setBusy("check");
    try {
      await checkSite(siteName, next);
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
      // 写之前必须过一次校验,而且校验的就是这一刻要写出去的那份:表单随时会被改
      await checkSite(siteName, next);
      setErrors([]);
      const result = await putSite(siteName, next, force ? "*" : (query.data?.etag ?? null), note);
      if (result.unchanged) message.info(result.note ?? "文件里已经是这个内容,没有改动");
      else message.success(`已保存「${siteName}」`);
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

  const close = () => {
    setNote("");
    setErrors([]);
    onClose();
  };

  return (
    <Modal
      open={name !== null}
      title={name ? `编辑站点「${name}」` : "编辑站点"}
      onCancel={close}
      width={640}
      style={{ top: 32 }}
      okText={dirty ? "保存…" : "没有改动"}
      okButtonProps={{ disabled: !dirty || busy !== null || shape?.flowStyle }}
      onOk={() => {
        setConflict(null);
        setDiffOpen(true);
      }}
      cancelText={dirty ? "丢弃并关闭" : "关闭"}
    >
      {name ? (
        <QueryState
          query={query}
          loading={
            <Alert type="info" showIcon title="读文件里的那几行…" />
          }
        >
          {(data) => {
            const locations = shape?.locations ?? [];
            const blocked = shape?.flowStyle
              ? "这一条是 `- {name: …}` 那种单行写法,没有行可以替换,表单用不了(启停接口在同一处也是这么拒绝的)。要改它请用「配置」。"
              : locations.length === 0
                ? "这一条没有 `locations:`,表单没有可改的前缀 —— 它靠别的键回东西,请用「配置」。"
                : null;
            return (
              <Space direction="vertical" size={12} style={{ width: "100%" }}>
                <Alert
                  type="info"
                  showIcon
                  title={
                    <>
                      表单改的是 <Typography.Text code>{data.file}</Typography.Text> 里{" "}
                      <Typography.Text code>{siteName}</Typography.Text> 的这几行:注释、`cache:`、键顺序原样留着,校验通过才写,写完立刻生效、不用重启。
                    </>
                  }
                  description="改名、`cache:`、`try_files`、`access:`、限速这些表单里没有的东西,用「配置」直接改那几行 YAML。"
                />
                {blocked ? <Alert type="warning" showIcon title={blocked} /> : null}
                <Form form={form} layout="vertical" disabled={blocked !== null}>
                  <Form.Item label="站点名" extra="改名请用「配置」:条目级接口要求正文里的 `name` 与路径上的名字一致,不一致会被拒。">
                    <Input value={name} disabled />
                  </Form.Item>
                  <Form.Item
                    name="serverNames"
                    label="Host"
                    extra="回车确认每一个;`*.demo.local` 与 `~^api\\.` 都算一个"
                    rules={[{ required: true, message: "至少要一个 Host" }]}
                  >
                    <Select mode="tags" placeholder="shop.test" open={false} suffixIcon={null} />
                  </Form.Item>
                  <Form.Item
                    name="listen"
                    label="监听口"
                    extra="选项末尾那个「N 线程」是这个口现在有几个 worker 线程,只读 —— 要给它单独点名去监听口页,那是结构性改动,写完要升级或重启服务"
                    rules={[{ required: true, message: "要挂在哪个监听口上" }]}
                  >
                    <Select
                      mode="multiple"
                      placeholder="web"
                      options={listeners.map((listener) => ({
                        value: listener.listen,
                        // 哪个口是 HTTPS、这个口有几个 worker 线程都只能问 `/status`:名字里带不带 `tls`
                        // 是写配置的人的口味,不是事实;线程数页面自己算不出来(摊法是后端 `Config::worker_shares`)
                        label: listenerOption(listener),
                      }))}
                    />
                  </Form.Item>
                  <Form.Item>
                    <Checkbox checked={onHttps} disabled={tlsIds.length === 0} onChange={(e) => toggleHttps(e.target.checked)}>
                      同时挂 HTTPS
                    </Checkbox>
                    <Typography.Text type="secondary" style={{ display: "block", fontSize: 12.5 }}>
                      {tlsIds.length > 0
                        ? `这个实例的 TLS 监听口:${tlsIds.join("、")}。https 还要一张这个 Host 的证书,没有就去证书页点「签发」。`
                        : "这个实例没有配 TLS 监听口(入口文件里 `listen[].tls`),所以勾不了 https。"}
                    </Typography.Text>
                  </Form.Item>
                  {locations.length > 1 ? (
                    <Form.Item
                      name="location"
                      label="改哪一条 location"
                      extra={`这一条站点在文件里有 ${locations.length} 条 location;表单一次只改选中的那条,其余原样。`}
                    >
                      <Select
                        options={locations.map((item) => ({
                          value: item.index,
                          label: `第 ${item.index + 1} 条 ${item.path}(${
                            item.serves === "upstream"
                              ? `转发给 ${item.upstream}`
                              : item.serves === "root"
                                ? `静态目录 ${item.root}`
                                : item.serves === "ai"
                                  ? `AI 网关 ${item.ai?.baseUrl}`
                                  : "先回 404"
                          })`,
                        }))}
                        onChange={(index: number) => form.setFieldsValue(pickLocation(shape as SiteShape, index))}
                      />
                    </Form.Item>
                  ) : null}
                  <Form.Item
                    name="path"
                    label="路径前缀"
                    extra="框外那个 `/` 是白给的:填 `api` 就是文件里的 `path: /api`,只管 `/api` 这一段;留空是整站(`/`)。"
                  >
                    <Input addonBefore="/" placeholder="api" autoComplete="off" />
                  </Form.Item>
                  <Form.Item name="serves" label="这一条回什么">
                    <Radio.Group
                      optionType="button"
                      options={[
                        { value: "upstream", label: "转发给后端" },
                        { value: "root", label: "静态目录" },
                        { value: "ai", label: "AI 网关" },
                        { value: "none", label: "先回 404" },
                      ]}
                    />
                  </Form.Item>
                  {serves === "upstream" ? (
                    <Form.Item
                      name="upstream"
                      label="后端"
                      rules={[{ required: true, message: "要转到哪个后端" }]}
                      extra="下拉里没有的后端是刚在后端页建好、还没升级或重启服务的那个,它这时候还不在路由表里。"
                    >
                      <Select
                        allowClear
                        placeholder="(还没有后端)"
                        options={[...new Set((status.data?.upstreams ?? []).map((row) => row.name))].map((row) => ({ value: row, label: row }))}
                      />
                    </Form.Item>
                  ) : null}
                  {serves === "root" ? (
                    <Form.Item
                      name="root"
                      label="静态目录"
                      rules={[{ required: true, message: "要给个目录" }]}
                      extra="相对路径按入口文件所在目录解析(nginx 同义):`root` 把整条路径接在目录后面。要换成 `alias:` 请用「配置」。"
                    >
                      <Input placeholder="/var/www/shop" autoComplete="off" />
                    </Form.Item>
                  ) : null}
                  {serves === "ai" ? <AiProxyFields /> : null}
                </Form>
                {dirty ? (
                  <>
                    <Typography.Text type="secondary">将写回这几行(整条 {siteName},点「保存…」看逐行对比):</Typography.Text>
                    <pre
                      style={{
                        background: "rgba(127,127,127,0.08)",
                        padding: 8,
                        borderRadius: 4,
                        fontSize: 12.5,
                        margin: "4px 0 0",
                        maxHeight: 200,
                        overflow: "auto",
                      }}
                    >
                      {next}
                    </pre>
                  </>
                ) : null}
                <div style={{ maxWidth: 360 }}>
                  <NoteInput value={note} onChange={setNote} onEnter={() => void runCheck()} />
                  <Button size="small" loading={busy === "check"} disabled={busy !== null || !dirty} onClick={() => void runCheck()}>
                    先校验一次
                  </Button>
                </div>
                {errors.length ? <ErrorList errors={errors} title="校验没过,文件没动" /> : null}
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
      ) : null}
    </Modal>
  );
}
