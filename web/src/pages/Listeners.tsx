import { useEffect, useState } from "react";
import { Link } from "react-router";
import { App, Alert, Button, Card, Form, Input, Modal, Space, Switch, Table, Tag, Typography } from "antd";
import { PlusOutlined } from "@ant-design/icons";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { checkConfig, etagOf, getConfig, putConfig } from "../api/orbweb";
import { errorsOf } from "../api/http";
import {
  appendListen,
  listenBlock,
  parseListeners,
  setListenAddr,
  type ListenerDef,
  type NewListener,
} from "../listeners";
import type { ListenerRow } from "../api/types";
import { useStatus } from "../hooks/useStatus";
import { useApiReady } from "../store/session";
import useHiddenTab from "../hooks/useHiddenTab";
import QueryState from "../components/QueryState";
import Hint from "../components/Hint";
import ErrorList from "../components/ErrorList";
import NoteInput from "../components/NoteInput";

/**
 * 监听口页:`listen:` 段里定义了哪几个口,以及哪几个此刻真的在听。
 *
 * 这一页与别的页有一处根本差别:监听口是**结构性**的。一个 `listen[]` 条目是一个 pingora 服务,
 * `Server::run(self)` 之后进程里再没有登记新服务的入口,所以新建、改地址、开关 TLS 全都不能热应用
 * —— 写进文件之后要 `orbweb run --upgrade`(Linux 上 fd 交接、不掉连接)。因此这里所有的写入都带
 * `X-Orbweb-Stage: 1`(不带就是 409,文件一个字不动),而且写完不是 toast 三秒了事,是把命令原文留在
 * 屏幕上让人复制。
 *
 * 「在听」那一列来自 `GET /status.listeners[].addr`,是本进程正握着的那个 socket;「文件里」那一列是
 * 盘上写的。两者不一样就是这次改动还没生效 —— 这是这一页存在的理由,也是它必须比配置文件多一列的理由。
 */
interface Row {
  id: string;
  file?: ListenerDef;
  live?: ListenerRow;
}

/** 四态里三种都意味着「等重启」,但话要说准:新加的没人听、搬家的还在旧地址听、删掉的还赖着不走 */
const stateOf = (row: Row): { tag: string; tone: "green" | "warning"; note: string } => {
  if (row.file === undefined)
    return { tag: "文件里删了", tone: "warning", note: "socket 还开着,要 `orbweb run --upgrade` 才真的停" };
  if (row.live === undefined)
    return { tag: "只在文件里", tone: "warning", note: `还没有人听 ${row.file.addr},要 \`orbweb run --upgrade\`` };
  if (row.live.addr !== row.file.addr)
    return {
      tag: "地址没生效",
      tone: "warning",
      note: `在听的是 ${row.live.addr},文件里写的是 ${row.file.addr}`,
    };
  return { tag: "在听", tone: "green", note: "文件与 socket 一致" };
};

export default function Listeners() {
  const hidden = useHiddenTab();
  const ready = useApiReady();
  const status = useStatus(hidden, 5_000);
  // 文件那一侧要自己读:`/status` 只说在听什么,「你刚写进去的那条」它还不知道
  const config = useQuery({
    queryKey: ["config"],
    queryFn: getConfig,
    enabled: ready,
    refetchInterval: hidden ? false : 10_000,
    refetchIntervalInBackground: false,
  });

  const [creating, setCreating] = useState(false);
  const [editing, setEditing] = useState<Row | null>(null);

  return (
    <QueryState query={status}>
      {(data) => {
        const defs = parseListeners(config.data?.text ?? "");
        const live = data.listeners;
        const rows: Row[] = [
          ...defs.map((file) => ({ id: file.id, file, live: live.find((l) => l.listen === file.id) })),
          ...live
            .filter((l) => !defs.some((def) => def.id === l.listen))
            .map((row) => ({ id: row.listen, live: row })),
        ];
        const pending = rows.filter((row) => stateOf(row).tone === "warning");
        const command = `orbweb run --upgrade -c ${data.config}`;
        return (
          <Card
            size="small"
            title={`${rows.length} 个监听口`}
            extra={
              <Button size="small" type="primary" icon={<PlusOutlined />} onClick={() => setCreating(true)}>
                新建监听口
              </Button>
            }
          >
            <Table<Row>
              size="small"
              // 手机上让表格在自己的框里左右滑,页面宽度不动(与站点页同一口径)
              scroll={{ x: "max-content" }}
              rowKey="id"
              pagination={false}
              dataSource={rows}
              columns={[
                { title: "名字", dataIndex: "id", render: (id: string) => <Typography.Text code>{id}</Typography.Text> },
                {
                  title: "在听",
                  render: (_, row) =>
                    row.live ? (
                      <Typography.Text code>{row.live.addr}</Typography.Text>
                    ) : (
                      <Typography.Text type="warning">没人听</Typography.Text>
                    ),
                },
                {
                  title: "文件里写的",
                  render: (_, row) =>
                    row.file ? (
                      <Typography.Text code type={row.live && row.live.addr !== row.file.addr ? "warning" : undefined}>
                        {row.file.addr}
                      </Typography.Text>
                    ) : (
                      <Typography.Text type="secondary">已删掉</Typography.Text>
                    ),
                },
                {
                  title: "TLS",
                  width: 120,
                  render: (_, row) => {
                    const tls = row.file ? row.file.tls : (row.live?.tls ?? false);
                    if (!tls) return <Typography.Text type="secondary">明文</Typography.Text>;
                    const cert = row.file?.cert;
                    return cert ? (
                      <Hint title={`握的是 ${cert}(一个口一张证书,按 SNI 挑站点证书是另一回事)`}>
                        <Tag color="blue">TLS</Tag>
                      </Hint>
                    ) : (
                      <Tag color="blue">TLS</Tag>
                    );
                  },
                },
                {
                  title: "挂着的站点",
                  width: 100,
                  render: (_, row) => (row.live ? row.live.sites : <Typography.Text type="secondary">—</Typography.Text>),
                },
                {
                  title: "状态",
                  width: 150,
                  render: (_, row) => {
                    const state = stateOf(row);
                    return (
                      <Hint title={state.note}>
                        <Tag color={state.tone}>{state.tag}</Tag>
                      </Hint>
                    );
                  },
                },
                {
                  title: "",
                  width: 96,
                  render: (_, row) => (
                    <Button size="small" type="text" disabled={!row.file} onClick={() => setEditing(row)}>
                      改地址
                    </Button>
                  ),
                },
              ]}
            />
            {pending.length > 0 ? (
              <Alert
                type="warning"
                showIcon
                style={{ marginTop: 12 }}
                title={`有 ${pending.length} 个监听口与文件对不上,要重启才生效`}
                description={
                  <Space direction="vertical" size={6}>
                    <div>
                      {pending.map((row) => `${row.id}:${stateOf(row).note}`).join("；")}。
                    </div>
                    <div>
                      一个监听口是一个 pingora 服务,跑起来之后进程里再没有登记新服务的入口 —— 所以热加载
                      建不出也搬不动它。跑这条(Linux 上把监听 socket 交给新进程,不掉连接):
                    </div>
                    <Typography.Text copyable code>
                      {command}
                    </Typography.Text>
                    <Typography.Text type="secondary">
                      非 Linux 上它会在启动前退出并说明原因(pingora 只在 Linux 支持 fd 交接),那时普通重启
                      等效,会掉连接。
                    </Typography.Text>
                  </Space>
                }
              />
            ) : null}
            <Typography.Text type="secondary" style={{ display: "block", marginTop: 12, fontSize: 12.5 }}>
              这一页只新建与改地址。开关 TLS 要写 <Typography.Text code>tls:</Typography.Text> 块和证书路径,
              <Link to="/config">在配置页改那几行</Link>。
            </Typography.Text>
            <NewListenerModal
              open={creating}
              onClose={() => setCreating(false)}
              known={rows.map((row) => row.id)}
              template={defs.find((def) => def.tls && def.cert)}
              configPath={data.config}
              version={data.version}
            />
            <EditAddrModal
              row={editing}
              onClose={() => setEditing(null)}
              configPath={data.config}
              version={data.version}
            />
          </Card>
        );
      }}
    </QueryState>
  );
}

/**
 * 新建监听口。
 *
 * 默认值就是这一页对「一个服务该听哪儿」的回答:明文 80、TLS 443 —— 两个快捷项直接把整条填好,
 * 因为绝大多数人到这里要的也就是这两条。TLS 口要证书材料,所以勾上 TLS 时优先沿用文件里已有 TLS 口
 * 的 `cert`/`key`(一个服务通常就一张证书),没有可沿用的才要求填路径。
 */
function NewListenerModal({
  open,
  onClose,
  known,
  template,
  configPath,
  version,
}: {
  open: boolean;
  onClose: () => void;
  /** 文件里与在听的全部 id:重名在这里先拦一句,真正的重复由 `POST /check` 说 */
  known: string[];
  /** 文件里已有的一个 TLS 口,新建 TLS 口时抄它的证书路径 */
  template?: ListenerDef;
  configPath: string;
  version: number | null;
}) {
  const { notification } = App.useApp();
  const client = useQueryClient();
  const [form] = Form.useForm<{ id: string; addr: string; tls: boolean; cert?: string; key?: string }>();
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const watched = Form.useWatch([], form) as
    | { id?: string; addr?: string; tls?: boolean; cert?: string; key?: string }
    | undefined;

  const preset = (listener: NewListener) => {
    form.setFieldsValue({
      id: listener.id,
      addr: listener.addr,
      tls: listener.tls,
      cert: listener.tls ? (template?.cert ?? "") : "",
      key: listener.tls ? (template?.key ?? "") : "",
    });
  };

  const submit = async () => {
    const values = await form.validateFields();
    const listener: NewListener = {
      id: values.id.trim(),
      addr: values.addr.trim(),
      tls: values.tls,
      cert: values.tls ? values.cert?.trim() : undefined,
      key: values.tls ? values.key?.trim() : undefined,
    };
    setBusy(true);
    setErrors([]);
    try {
      const config = await getConfig();
      if (known.includes(listener.id)) {
        setErrors([`已经有一个叫「${listener.id}」的监听口了,换个名字,或者在表里改它的地址`]);
        return;
      }
      const candidate = appendListen(config.text, listener);
      await checkConfig(candidate);
      await putConfig(candidate, config.etag ?? etagOf(version ?? 0), { stage: true, note });
      await client.invalidateQueries({ queryKey: ["status"] });
      await client.invalidateQueries({ queryKey: ["config"] });
      setNote("");
      form.resetFields();
      onClose();
      notification.success({
        message: `已把监听口「${listener.id}」写进 ${configPath}`,
        description: (
          <Space direction="vertical" size={6}>
            <div>
              监听口建不出来也搬不动:它得由一个新进程去 bind。现在跑这条,在那之前 {listener.addr} 上没人听。
            </div>
            <Typography.Text copyable code>
              {`orbweb run --upgrade -c ${configPath}`}
            </Typography.Text>
          </Space>
        ),
        duration: 0,
        placement: "bottomRight",
      });
    } catch (error) {
      setErrors(errorsOf(error) ?? [error instanceof Error ? error.message : String(error)]);
    } finally {
      setBusy(false);
    }
  };

  const preview = watched?.id
    ? listenBlock({
        id: watched.id.trim(),
        addr: (watched.addr ?? "").trim(),
        tls: !!watched.tls,
        cert: watched.cert?.trim(),
        key: watched.key?.trim(),
      })
    : "";

  return (
    <Modal
      open={open}
      title="新建监听口"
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
        title="新监听口要重启才接流量"
        description={`这里写的是 ${configPath} 里的 \`listen:\`。写完要点 \`orbweb run --upgrade\`(Linux 上把监听 socket 交给新进程,不掉连接)。`}
      />
      <Space size={8} style={{ marginBottom: 12 }}>
        <Typography.Text type="secondary">常用:</Typography.Text>
        <Button size="small" onClick={() => preset({ id: "80端口", addr: "0.0.0.0:80", tls: false })}>
          80端口(明文)
        </Button>
        <Button size="small" onClick={() => preset({ id: "443端口", addr: "0.0.0.0:443", tls: true })}>
          443端口(TLS)
        </Button>
      </Space>
      <Form
        form={form}
        layout="vertical"
        initialValues={{
          id: "80端口",
          addr: "0.0.0.0:80",
          tls: false,
          cert: template?.cert ?? "",
          key: template?.key ?? "",
        }}
      >
        <Form.Item
          name="id"
          label="名字"
          extra="站点的 `listen:` 用的就是这个名字;带个端口号最好认,中文名也可以"
          rules={[
            { required: true, message: "得有个名字" },
            {
              pattern: /^[A-Za-z0-9\u4e00-\u9fff][A-Za-z0-9._\-\u4e00-\u9fff]*$/,
              message: "字母、数字或中文开头,中间可用 . _ - 和中文",
            },
          ]}
        >
          <Input placeholder="80端口" autoFocus />
        </Form.Item>
        <Form.Item
          name="addr"
          label="地址"
          extra="要带端口。1024 以下的端口要 root,或者给进程 CAP_NET_BIND_SERVICE"
          rules={[{ required: true, message: "地址不能空" }]}
        >
          <Input placeholder="0.0.0.0:80" />
        </Form.Item>
        <Form.Item name="tls" label="终止 TLS" valuePropName="checked">
          <Switch />
        </Form.Item>
        {watched?.tls ? (
          <>
            <Form.Item
              name="cert"
              label="证书"
              extra={template ? `抄自监听口「${template.id}」,改成别的路径也行` : "这个文件里没有别的 TLS 口可抄,得自己填"}
              rules={[{ required: true, message: "TLS 口得有一张证书" }]}
            >
              <Input placeholder="conf/certs/example.crt" />
            </Form.Item>
            <Form.Item name="key" label="私钥" rules={[{ required: true, message: "TLS 口得有私钥" }]}>
              <Input placeholder="conf/certs/example.key" />
            </Form.Item>
          </>
        ) : null}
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

/**
 * 改地址:只换那一条的 `addr:` 一行,注释与邻居一个字不动(与后端 `edit.rs` 同一套规矩)。
 *
 * TLS 与别的键在这里是只读的 —— 开关 TLS 要写整块 `tls:` 并涉及证书路径,那是配置页的活。
 */
function EditAddrModal({
  row,
  onClose,
  configPath,
  version,
}: {
  row: Row | null;
  onClose: () => void;
  configPath: string;
  version: number | null;
}) {
  const { notification } = App.useApp();
  const client = useQueryClient();
  const [form] = Form.useForm<{ addr: string }>();
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const watched = Form.useWatch("addr", form);
  // `form` 这个实例在两次打开之间是同一个,`initialValues` 只在第一次挂载时生效(resetFields 也只回到
  // 那一份),所以换一行打开时**显式**把地址写成这一行的 —— 不这么做,给 A 改过地址再打开 B,B 的框里
  // 躺着的是 A 的地址,而它会被写进 B 那一行
  useEffect(() => {
    form.setFieldsValue({ addr: row?.file?.addr ?? "" });
    setErrors([]);
    setNote("");
  }, [row?.id, row?.file?.addr, form]);

  const from = row?.file?.addr ?? "";
  const to = (watched ?? from).trim();

  const submit = async () => {
    if (row === null || row.file === undefined) return;
    const values = await form.validateFields();
    setBusy(true);
    setErrors([]);
    try {
      const config = await getConfig();
      const candidate = setListenAddr(config.text, row.file.id, values.addr.trim());
      await checkConfig(candidate);
      await putConfig(candidate, config.etag ?? etagOf(version ?? 0), { stage: true, note });
      await client.invalidateQueries({ queryKey: ["status"] });
      await client.invalidateQueries({ queryKey: ["config"] });
      setNote("");
      onClose();
      notification.success({
        message: `已把监听口「${row.file.id}」的地址写成 ${values.addr.trim()}`,
        description: (
          <Space direction="vertical" size={6}>
            <div>
              在听的还是 {row.live?.addr ?? "(没人听)"} —— 移动一个 socket 只能由新进程去 bind。现在跑这条:
            </div>
            <Typography.Text copyable code>
              {`orbweb run --upgrade -c ${configPath}`}
            </Typography.Text>
          </Space>
        ),
        duration: 0,
        placement: "bottomRight",
      });
    } catch (error) {
      setErrors(errorsOf(error) ?? [error instanceof Error ? error.message : String(error)]);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open={row !== null}
      title={row ? `改监听口「${row.id}」的地址` : "改监听口地址"}
      onCancel={onClose}
      onOk={() => void submit()}
      okText="校验并写入文件"
      okButtonProps={{ disabled: version === null || to === from }}
      confirmLoading={busy}
      width={560}
      destroyOnHidden
    >
      {row?.live ? (
        <Alert
          type="info"
          showIcon
          style={{ marginBottom: 12 }}
          title={`此刻在听的是 ${row.live.addr}`}
          description="改完写的是文件;要 `orbweb run --upgrade` 才会换成新地址。"
        />
      ) : null}
      <Form form={form} layout="vertical" initialValues={{ addr: from }}>
        <Form.Item
          name="addr"
          label="地址"
          extra={
            row?.file ? (
              <>
                只替换文件第 {(row.file.addrLine ?? row.file.line) + 1} 行的 `addr:`;TLS 与别的键不动 —— 要开关 TLS 去
                <Link to="/config">配置页</Link>改那几行。
              </>
            ) : undefined
          }
          rules={[{ required: true, message: "地址不能空" }]}
        >
          <Input placeholder="0.0.0.0:80" autoFocus />
        </Form.Item>
      </Form>
      {from !== "" && to !== from ? (
        <Typography.Text code style={{ display: "block", marginBottom: 8 }}>
          {`addr: ${from}`} → {`addr: ${to}`}
        </Typography.Text>
      ) : null}
      <div style={{ marginBottom: 8, maxWidth: 360 }}>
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
