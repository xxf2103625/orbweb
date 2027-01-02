import { useEffect, useState } from "react";
import {
  App,
  Alert,
  Button,
  Card,
  Form,
  Input,
  InputNumber,
  Modal,
  Space,
  Switch,
  Table,
  Tag,
  Typography,
} from "antd";
import { MinusCircleOutlined, PlusOutlined } from "@ant-design/icons";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { checkConfig, etagOf, getConfig, getSites, putConfig, putServers } from "../api/orbweb";
import { errorsOf } from "../api/http";
import { definedEntries } from "../appendEntry";
import {
  appendUpstream,
  setUpstreamH2,
  toServers,
  upstreamBlock,
  type NewUpstream,
  type NewUpstreamServer,
} from "../newUpstream";
import type { BackendRow, UpstreamRow } from "../api/types";
import { useStatus } from "../hooks/useStatus";
import { useApiReady } from "../store/session";
import useHiddenTab from "../hooks/useHiddenTab";
import QueryState from "../components/QueryState";
import HealthDot, { backendNote } from "../components/HealthDot";
import Hint from "../components/Hint";
import ErrorList from "../components/ErrorList";
import NoteInput from "../components/NoteInput";
import RestartNotice from "../components/RestartNotice";
import { duration } from "../format";

/**
 * 后端视图:每个 upstream 一行,展开看它的后端此刻能不能用。
 *
 * 摘除/恢复走 `PUT /upstreams/{name}/servers` —— 它改的是**定义这个 upstream 的那个文件**里的
 * `servers:` 那几行,不是只改内存。这一点必须写明白:摘除会留在磁盘上,重启之后还是摘除状态,
 * 想临时试一台就改回来,别把它当熔断器用(被动摘除 `passive:` 才是自动的那一套)。
 */
interface ServerRow {
  addr: string;
  weight?: number;
}

/**
 * 改后端协议:只换 `upstreams.<name>.h2` 那一个布尔。
 *
 * 与「编辑后端」是两条路,所以另开一个弹窗:那条走 `PUT /upstreams/{name}/servers`,改的是
 * `servers:` 那几行(摘除/恢复);这一条走 `PUT /config`,改的是同一个后端组的协议选项。混在一个
 * 弹窗里就要在一次提交里发两种写,409 与「谁先写」的话都说不清。
 *
 * `h2` 是热加载键(改一个已有后端的选项不是结构性改动),所以写完就生效,不像新建后端那样要点
 * 重启 —— 但 `applied: false` 真出现时仍按原话说,不改口。
 */
function UpstreamProtocolModal({
  row,
  onClose,
  configPath,
  version,
}: {
  row: UpstreamRow | null;
  onClose: () => void;
  configPath: string;
  version: number | null;
}) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const [h2, setH2] = useState(false);
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  // 两次打开共用这一个组件,得显式拨回这一行自己的值(与监听口页同一个坑)
  useEffect(() => {
    setH2(row?.h2 ?? false);
    setErrors([]);
    setNote("");
  }, [row?.name, row?.h2]);

  const submit = async () => {
    if (row === null) return;
    setBusy(true);
    setErrors([]);
    try {
      const config = await getConfig();
      const candidate = setUpstreamH2(config.text, row.name, h2);
      await checkConfig(candidate);
      const result = await putConfig(candidate, config.etag ?? etagOf(version ?? 0), { stage: true, note });
      message.success(
        result.applied === false
          ? `已把后端「${row.name}」的协议写进 ${configPath};它要升级或重启服务才生效`
          : h2
            ? row.tls
              ? `已让后端「${row.name}」可以走 h2(ALPN \`h2,http/1.1\`)`
              : `已让后端「${row.name}」按 h2c(预置知识)回源:不协商,也不回退 h1`
            : `已让后端「${row.name}」只走 h1`,
      );
      await client.invalidateQueries({ queryKey: ["status"] });
      await client.invalidateQueries({ queryKey: ["config"] });
      setNote("");
      onClose();
    } catch (error) {
      const list = errorsOf(error);
      setErrors(list ?? [error instanceof Error ? error.message : String(error)]);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open={row !== null}
      title={row ? `改后端「${row.name}」的协议` : "改后端协议"}
      onCancel={onClose}
      onOk={() => void submit()}
      okText="校验并写入文件"
      okButtonProps={{ disabled: version === null || row === null || h2 === (row.h2 ?? false) }}
      confirmLoading={busy}
      width={620}
    >
      {row ? (
        <Space direction="vertical" size={10} style={{ width: "100%" }}>
          {row.tls ? (
            <Alert
              type="info"
              showIcon
              title="这个后端是 TLS 的,所以 h2 有意义"
              description="开着时握手 ALPN 给 `h2,http/1.1`:后端接就走 h2(一条连接上多路复用,少几次往返),不接自己退回 h1。关掉就只用 h1。"
            />
          ) : (
            <Alert
              type="warning"
              showIcon
              title="这个后端是明文的,开着就是 h2c(预置知识)"
              description="明文没有 ALPN 可谈,所以 `h2: true` 是按预置知识直接建 h2 连接:不协商,后端不讲 h2 也不会退回 h1,而是连不上。另外明文回源等于后端不可信 —— 内网里谁都能冒充它,h2 的多路复用还会把多个请求混在同一条连接上。只在受控网段这么用。"
            />
          )}
          <Space size={8}>
            <Switch checked={h2} onChange={setH2} />
            <Typography.Text>{"允许对后端讲 HTTP/2(`upstreams.<name>.h2`)"}</Typography.Text>
          </Space>
          <Typography.Text type="secondary" style={{ display: "block", maxWidth: 520, fontSize: 12.5 }}>
            这一改是热加载的:写进 {configPath} 就生效,不用 重启服务。已经在跑的旧连接不会
            被拆,新连接才用新协议。
          </Typography.Text>
        </Space>
      ) : null}
      <div style={{ marginBottom: 8, marginTop: 12, maxWidth: 360 }}>
        <NoteInput value={note} onChange={setNote} onEnter={() => void submit()} />
      </div>
      {errors.length ? (
        <div style={{ marginBottom: 8 }}>
          <ErrorList errors={errors} title="没写进去" />
        </div>
      ) : null}
    </Modal>
  );
}

const toRows = (backends: BackendRow[]): ServerRow[] =>
  backends.map((backend) => ({ addr: backend.addr, weight: backend.weight === 1 ? undefined : backend.weight }));

/** 摘到一台不剩时 `PUT /upstreams/{name}/servers` 回的那句 422,客户端先替它说出来 */
const EMPTY_POOL =
  "`servers` needs at least one address: an empty pool answers 502 for every request";

export default function Upstreams() {
  const hidden = useHiddenTab();
  const ready = useApiReady();
  const status = useStatus(hidden, 5_000);
  // 「编辑后端」是一张整表的编辑:表单灌的是点开那一刻的那一行,`If-Match` 就得是那一刻的版本号
  // (同一份 `GET /status` 给的)。配一个每次渲染现取的活版本,乐观锁永不触发 —— 别人在点开之后改了
  // 后端,写入照样带着最新版本号成功,把别人的改动悄悄写回去。
  const [editing, setEditing] = useState<{ row: UpstreamRow; etag: string | null } | null>(null);
  const [creating, setCreating] = useState(false);
  const [protocol, setProtocol] = useState<UpstreamRow | null>(null);
  // 文件里写了、还没生效的后端:`GET /sites` 是那个把「文件里有什么」与「正在服务什么」摆在一起的
  // 接口(站点的 `live: false` 就是它报的),所以这里也问它,而不是让页面自己解析入口文件。
  const sites = useQuery({
    queryKey: ["sites"],
    queryFn: getSites,
    enabled: ready,
    refetchInterval: hidden ? false : 5_000,
    refetchIntervalInBackground: false,
  });
  const pending = sites.data?.pending_upstreams ?? [];

  return (
    <>
      <QueryState query={status}>
        {(data) => (
          <Card
            size="small"
            title={`${data.upstreams.length} 个 upstream`}
            extra={
              <Button size="small" type="primary" icon={<PlusOutlined />} onClick={() => setCreating(true)}>
                新建后端
              </Button>
            }
          >
            <Table<UpstreamRow>
              size="small"
              // 手机上让表格在自己的框里左右滑,页面宽度不动(与站点页同一口径:页面被撑开之后,弹窗
              // 是相对文档居中的,会被摆到屏幕外)
              scroll={{ x: "max-content" }}
              rowKey="name"
              pagination={false}
              dataSource={data.upstreams}
              expandable={{
                expandedRowRender: (row) => <Backends row={row} />,
                rowExpandable: (row) => row.backends.length > 0,
              }}
              columns={[
                { title: "名称", dataIndex: "name" },
                { title: "算法", dataIndex: "algorithm", width: 140 },
                {
                  title: "协议",
                  width: 150,
                  render: (_, row) => (
                    <Hint
                      title={
                        !row.tls
                          ? row.h2
                            ? "明文后端直上 h2c(预置知识):没有 ALPN 可谈,所以不协商也不回退 h1 —— 后端不讲 h2 就是连不上。明文回源等于后端不可信,只在受控网段这么用(`upstreams.<name>.h2`)"
                            : "明文后端(`tls` 没开),只能 h1"
                          : row.h2
                            ? "与后端握手时 ALPN 给 `h2,http/1.1`,后端接就走 h2(`upstreams.<name>.h2`)"
                            : "与后端只讲 h1(`h2: false`)"
                      }
                    >
                      <Tag color={!row.tls && row.h2 ? "warning" : row.h2 ? "green" : undefined}>
                        {!row.tls && row.h2 ? "h2c(预置知识)" : row.h2 ? "h2 + h1(ALPN)" : "只有 h1"}
                      </Tag>
                    </Hint>
                  ),
                },
                {
                  // 闸开着的时候旁边那格「N/N 可用」还是绿的:后端确实健康,是网关主动不联系它。
                  // 这一格就是为了把这两种状态在页面上分开 —— 指标要等下一次抓取才说话。
                  title: "熔断",
                  width: 110,
                  render: (_, row) =>
                    row.circuit_open ? (
                      <Hint title="熔断开着:这一组正在被 503 拒答,一发都没联系后端(`upstreams.*.circuit`)。到期放探测过去,探测成功就合闸">
                        <Tag color="warning">拒答中</Tag>
                      </Hint>
                    ) : (
                      "—"
                    ),
                },
                {
                  title: "后端",
                  dataIndex: "backends",
                  render: (_, row) => {
                    const bad = row.backends.filter((backend) => backendNote(backend).tone !== "success");
                    return (
                      <Space size={4} wrap>
                        <Tag color={bad.length ? "red" : "green"}>
                          {row.backends.length - bad.length}/{row.backends.length} 可用
                        </Tag>
                        {row.backends.map((backend) => (
                          <Hint key={backend.addr} title={backendNote(backend).text}>
                            <Typography.Text
                              type={backendNote(backend).tone === "success" ? undefined : "danger"}
                              code
                            >
                              {backend.addr}
                            </Typography.Text>
                          </Hint>
                        ))}
                      </Space>
                    );
                  },
                },
                {
                  title: "",
                  width: 168,
                  render: (_, row) => (
                    <Space size={0}>
                      <Button
                        size="small"
                        type="text"
                        // 行与版本号来自同一份 `GET /status`,一起取下
                        onClick={() => setEditing({ row, etag: etagOf(data.version) })}
                      >
                        编辑后端
                      </Button>
                      <Button size="small" type="text" onClick={() => setProtocol(row)}>
                        改协议
                      </Button>
                    </Space>
                  ),
                },
              ]}
            />
            {pending.length > 0 ? (
              <Alert
                type="warning"
                showIcon
                style={{ marginTop: 12 }}
                title={`文件里还写了 ${pending.length} 个没生效的后端:${pending.join("、")}`}
                description={<><div>一个后端是一个独立服务(带自己的健康检查),热加载建不出它来。应用改动之前站点还不能引用它们,校验会说 unknown upstream。</div><RestartNotice configPath={data.config} /></>}
              />
            ) : null}
          </Card>
        )}
      </QueryState>
      {/* 这一对是点开那一刻一起取下的:版本号没读到就先把写按钮关着,发 `If-Match: "0"` 注定是 412 */}
      <EditServers
        row={editing?.row ?? null}
        onClose={() => setEditing(null)}
        etag={editing?.etag ?? null}
      />
      <NewUpstreamModal
        open={creating}
        onClose={() => setCreating(false)}
        live={(status.data?.upstreams ?? []).map((row) => row.name)}
        configPath={status.data?.config ?? "入口文件"}
        version={status.data?.version ?? null}
      />
      <UpstreamProtocolModal
        row={protocol}
        onClose={() => setProtocol(null)}
        configPath={status.data?.config ?? "入口文件"}
        version={status.data?.version ?? null}
      />
    </>
  );
}

/**
 * 新建后端。
 *
 * 这一步从前只能在文件里做:新增 `upstreams.<name>` 是结构性改动(每个后端有自己的服务与健康检查),
 * 热加载应用不上,而普通的 `PUT /config` 遇到结构性改动是 409 —— 文件一个字都不动,于是页面上永远
 * 建不出后端。所以这里带 `X-Orbweb-Stage: 1`:校验过就写进文件,响应说 `applied: false` 时 toast
 * 与表底下那句黄条一起讲清「写好了,但要 重启 才接流量」。
 */
function NewUpstreamModal({
  open,
  onClose,
  live,
  configPath,
  version,
}: {
  open: boolean;
  onClose: () => void;
  /** 正在服务的后端名;重名在这里先拦一句,文件里的重复由 `POST /check` 说 */
  live: string[];
  configPath: string;
  version: number | null;
}) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const [form] = Form.useForm<{ name: string; servers: NewUpstreamServer[] }>();
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  // 「为什么改」:跟着这次写入走 `X-Orbweb-Note`,只进审计与日志
  const [note, setNote] = useState("");
  const watched = Form.useWatch([], form) as { name?: string; servers?: NewUpstreamServer[] } | undefined;

  const preview = watched?.name
    ? upstreamBlock({ name: watched.name.trim(), servers: toServers(watched.servers ?? []) })
    : "";

  const submit = async () => {
    const values = await form.validateFields();
    const upstream: NewUpstream = { name: values.name.trim(), servers: toServers(values.servers ?? []) };
    setBusy(true);
    setErrors([]);
    try {
      const config = await getConfig();
      const known = new Set([...live, ...definedEntries(config.text, "upstreams")]);
      if (known.has(upstream.name)) {
        setErrors([`已经有一个叫「${upstream.name}」的后端了,换个名字,或者去那张表里编辑它`]);
        return;
      }
      const candidate = appendUpstream(config.text, upstream);
      await checkConfig(candidate);
      const result = await putConfig(candidate, config.etag ?? etagOf(version ?? 0), { stage: true, note });
      message.success(
        result.applied === false
          ? `已把后端「${upstream.name}」写进 ${configPath};它要升级或重启服务才接流量`
          : `已新建后端「${upstream.name}」`,
      );
      await client.invalidateQueries({ queryKey: ["status"] });
      await client.invalidateQueries({ queryKey: ["sites"] });
      setNote("");
      form.resetFields();
      onClose();
    } catch (error) {
      const list = errorsOf(error);
      setErrors(list ?? [error instanceof Error ? error.message : String(error)]);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open={open}
      title="新建后端"
      onCancel={onClose}
      onOk={() => void submit()}
      okText="校验并写入文件"
      okButtonProps={{ disabled: version === null }}
      confirmLoading={busy}
      width={620}
    >
      <Alert
        type="info"
        showIcon
        style={{ marginBottom: 12 }}
        title="新后端要升级或重启才接流量"
        description={<><div>这里写的是 {configPath} 里的 <code>upstreams:</code>。热加载建不出后端,应用改动之前站点还不能引用它。</div><RestartNotice configPath={configPath} /></>}
      />
      <Form form={form} layout="vertical" initialValues={{ servers: [{ addr: "" }] }}>
        <Form.Item
          name="name"
          label="后端名"
          extra="站点编辑器里 `locations[].upstream` 用的就是这个名字"
          rules={[
            { required: true, message: "得有个名字" },
            { pattern: /^[A-Za-z0-9][A-Za-z0-9._-]*$/, message: "字母数字开头,中间可用 . _ -" },
          ]}
        >
          <Input placeholder="shop-api" autoFocus />
        </Form.Item>
        <Form.Item label="服务器" required extra="地址要带端口;权重留空就是 1">
          <Form.List name="servers">
            {(fields, { add, remove }) => (
              <>
                {fields.map((field) => (
                  <Space key={field.key} align="baseline" style={{ display: "flex", marginBottom: 6 }}>
                    <Form.Item
                      {...field}
                      name={[field.name, "addr"]}
                      rules={[{ required: true, message: "地址不能空" }]}
                      style={{ marginBottom: 0, width: 300 }}
                    >
                      <Input placeholder="127.0.0.1:8080" />
                    </Form.Item>
                    <Form.Item {...field} name={[field.name, "weight"]} style={{ marginBottom: 0, width: 96 }}>
                      <InputNumber min={1} placeholder="权重" />
                    </Form.Item>
                    <MinusCircleOutlined onClick={() => remove(field.name)} aria-label="删掉这一台" />
                  </Space>
                ))}
                <Button size="small" icon={<PlusOutlined />} onClick={() => add({ addr: "" })}>
                  加一台
                </Button>
              </>
            )}
          </Form.List>
        </Form.Item>
      </Form>
      <div style={{ marginBottom: 8, maxWidth: 360 }}>
        <NoteInput value={note} onChange={setNote} onEnter={() => void submit()} />
      </div>
      {preview ? (
        <>
          <Typography.Text type="secondary">将写入入口文件的这几行:</Typography.Text>
          <pre
            style={{
              background: "rgba(127,127,127,0.08)",
              padding: 8,
              borderRadius: 4,
              fontSize: 12.5,
              margin: "4px 0 12px",
            }}
          >
            {preview}
          </pre>
        </>
      ) : null}
      {errors.length ? (
        <div style={{ marginBottom: 8 }}>
          <ErrorList errors={errors} title="没写进去" />
        </div>
      ) : null}
    </Modal>
  );
}

function Backends({ row }: { row: UpstreamRow }) {
  return (
    <Table<BackendRow>
      size="small"
      scroll={{ x: "max-content" }}
      rowKey="addr"
      pagination={false}
      dataSource={row.backends}
      columns={[
        { title: "地址", dataIndex: "addr", render: (addr: string) => <Typography.Text code>{addr}</Typography.Text> },
        { title: "权重", dataIndex: "weight", width: 72 },
        {
          title: "在途",
          dataIndex: "inflight",
          width: 72,
          // 配了上限就写成 2/2:光看「在途 2」说不出是闲还是满,而满了是要开始拒客的。
          render: (inflight: number) =>
            row.max_conns > 0
              ? `${inflight}/${row.max_conns}`
              : inflight > 0
                ? inflight
                : "—",
        },
        {
          title: "状态",
          dataIndex: "healthy",
          width: 110,
          render: (_, backend) => <HealthDot row={backend} />,
        },
        {
          title: "说明",
          dataIndex: "passive_fails",
          render: (_, backend) => backendNote(backend).text,
        },
        {
          title: "冷却",
          dataIndex: "passive_down_secs_left",
          width: 90,
          render: (_, backend) =>
            backend.passive_down_secs_left === null ? "—" : duration(backend.passive_down_secs_left),
        },
      ]}
      footer={() => <Typography.Text type="secondary">摘除与恢复用上方「编辑后端」,写回定义它的文件。</Typography.Text>}
    />
  );
}

/** 整组替换:`servers` 是集合而不是单点增删,所以编辑框里给的是整张表 */
function EditServers({
  row,
  onClose,
  etag,
}: {
  row: UpstreamRow | null;
  onClose: () => void;
  /** 表单里那份快照所属的配置版本;null = 点开时还没读到版本,写按钮先关着 */
  etag: string | null;
}) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const [form] = Form.useForm<{ servers: ServerRow[] }>();
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  // 「为什么改」:跟着这次写入走 `X-Orbweb-Note`,只进审计与日志
  const [note, setNote] = useState("");

  const open = row !== null;
  // 灌进来的是点开那一刻的那一行,配的也是那一刻的版本号:别人在这期间摘了一台,这次写入就带着
  // 旧版本号撞上 412,而不是把别人摘掉的那台悄悄写回去
  useEffect(() => {
    if (row) {
      form.setFieldsValue({ servers: toRows(row.backends) });
      setErrors([]);
    }
  }, [row, form]);

  const submit = async () => {
    if (!row) return;
    const values = await form.validateFields();
    const servers = values.servers.map((entry) => (entry.weight ? { addr: entry.addr, weight: entry.weight } : entry.addr));
    if (servers.length === 0) {
      setErrors([EMPTY_POOL]);
      return;
    }
    setBusy(true);
    try {
      await putServers(row.name, servers, etag, note);
      message.success(`「${row.name}」现在有 ${servers.length} 个后端`);
      await client.invalidateQueries({ queryKey: ["status"] });
      setNote("");
      onClose();
    } catch (error) {
      const list = errorsOf(error);
      setErrors(list ?? [error instanceof Error ? error.message : String(error)]);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open={open}
      title={`编辑后端:${row?.name ?? ""}`}
      onCancel={onClose}
      onOk={() => void submit()}
      okText="写回文件"
      okButtonProps={{ disabled: etag === null }}
      confirmLoading={busy}
      width={620}
    >
      <Alert
        type="info"
        showIcon
        style={{ marginBottom: 12 }}
        title="这是整组替换"
        description="保存会把这个 upstream 的 servers 换成下面这份,并写进定义它的文件;摘掉的那台重启之后也不会自己回来。"
      />
      <Form form={form} layout="vertical" initialValues={{ servers: [] }}>
        <Form.List name="servers">
          {(fields, { add, remove }) => (
            <>
              {fields.map((field) => (
                <Space key={field.key} align="baseline" style={{ display: "flex", marginBottom: 6 }}>
                  <Form.Item
                    {...field}
                    name={[field.name, "addr"]}
                    rules={[{ required: true, message: "地址不能空" }]}
                    style={{ marginBottom: 0, width: 300 }}
                  >
                    <Input placeholder="127.0.0.1:9001" />
                  </Form.Item>
                  <Form.Item {...field} name={[field.name, "weight"]} style={{ marginBottom: 0, width: 96 }}>
                    <InputNumber min={1} placeholder="权重" />
                  </Form.Item>
                  <MinusCircleOutlined onClick={() => remove(field.name)} aria-label="删掉这一台" />
                </Space>
              ))}
              <Button size="small" icon={<PlusOutlined />} onClick={() => add({ addr: "" })}>
                加一台
              </Button>
            </>
          )}
        </Form.List>
      </Form>
      <div style={{ marginTop: 12, maxWidth: 360 }}>
        <NoteInput value={note} onChange={setNote} onEnter={() => void submit()} />
      </div>
      {errors.length ? (
        <div style={{ marginTop: 12 }}>
          <ErrorList errors={errors} title="没有写回" />
        </div>
      ) : null}
    </Modal>
  );
}
