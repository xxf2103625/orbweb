import { useEffect, useState } from "react";
import { App, Alert, Button, Card, Form, Input, InputNumber, Modal, Space, Table, Tag, Typography } from "antd";
import { MinusCircleOutlined, PlusOutlined } from "@ant-design/icons";
import { useQueryClient } from "@tanstack/react-query";
import { etagOf, putServers } from "../api/orbweb";
import { errorsOf } from "../api/http";
import type { BackendRow, UpstreamRow } from "../api/types";
import { canWrite, useSession } from "../store/session";
import { useStatus } from "../hooks/useStatus";
import useHiddenTab from "../hooks/useHiddenTab";
import QueryState from "../components/QueryState";
import HealthDot, { backendNote } from "../components/HealthDot";
import Hint from "../components/Hint";
import ErrorList from "../components/ErrorList";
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

const toRows = (backends: BackendRow[]): ServerRow[] =>
  backends.map((backend) => ({ addr: backend.addr, weight: backend.weight === 1 ? undefined : backend.weight }));

/** 摘到一台不剩时 `PUT /upstreams/{name}/servers` 回的那句 422,客户端先替它说出来 */
const EMPTY_POOL =
  "`servers` needs at least one address: an empty pool answers 502 for every request";

export default function Upstreams() {
  const hidden = useHiddenTab();
  const status = useStatus(hidden, 5_000);
  const { who } = useSession();
  const writable = canWrite(who);
  const [editing, setEditing] = useState<UpstreamRow | null>(null);

  return (
    <>
      <QueryState query={status}>
        {(data) => (
          <Card size="small" title={`${data.upstreams.length} 个 upstream`}>
            <Table<UpstreamRow>
              size="small"
              rowKey="name"
              pagination={false}
              dataSource={data.upstreams}
              expandable={{
                expandedRowRender: (row) => <Backends row={row} writable={writable} />,
                rowExpandable: (row) => row.backends.length > 0,
              }}
              columns={[
                { title: "名称", dataIndex: "name" },
                { title: "算法", dataIndex: "algorithm", width: 140 },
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
                  width: 96,
                  render: (_, row) =>
                    writable ? (
                      <Button size="small" type="text" onClick={() => setEditing(row)}>
                        编辑后端
                      </Button>
                    ) : null,
                },
              ]}
            />
          </Card>
        )}
      </QueryState>
      {/* 版本号只来自 `GET /status`:没读到就先把写按钮关着,发 `If-Match: "0"` 注定是 412 */}
      <EditServers row={editing} onClose={() => setEditing(null)} etag={status.data ? etagOf(status.data.version) : null} />
    </>
  );
}

function Backends({ row, writable }: { row: UpstreamRow; writable: boolean }) {
  return (
    <Table<BackendRow>
      size="small"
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
          render: (inflight: number) => (inflight > 0 ? inflight : "—"),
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
      footer={writable ? () => <Typography.Text type="secondary">摘除与恢复用上方「编辑后端」,写回定义它的文件。</Typography.Text> : undefined}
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
  /** 当前配置版本的 `ETag`;null = 还没读到版本,写按钮先关着 */
  etag: string | null;
}) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const [form] = Form.useForm<{ servers: ServerRow[] }>();
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);

  const open = row !== null;
  // 每次打开都从最新快照灌一遍:轮询可能已经把后端列表换掉了(别人刚摘了一台),
  // 用打开瞬间的那份会把它写回去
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
      const result = await putServers(row.name, servers, etag);
      message.success(`「${row.name}」现在有 ${servers.length} 个后端,配置版本 v${result.version}`);
      await client.invalidateQueries({ queryKey: ["status"] });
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
      {errors.length ? (
        <div style={{ marginTop: 12 }}>
          <ErrorList errors={errors} title="没有写回" />
        </div>
      ) : null}
    </Modal>
  );
}
