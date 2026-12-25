import { useEffect, useState } from "react";
import {
  App,
  Alert,
  Button,
  Card,
  Col,
  Input,
  Popconfirm,
  Row,
  Segmented,
  Select,
  Space,
  Table,
  Tag,
  Typography,
} from "antd";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  checkConfig,
  getConfig,
  getHistory,
  getLogLevel,
  purge,
  putConfig,
  reload,
  rollback,
  setLogLevel,
} from "../api/orbweb";
import { errorsOf, isConflict } from "../api/http";
import { canWrite, useApiReady, useSession } from "../store/session";
import { useStatus } from "../hooks/useStatus";
import QueryState from "../components/QueryState";
import ErrorList from "../components/ErrorList";
import YamlEditor from "../components/YamlEditor";
import DiffPreview from "../components/DiffPreview";
import { diffLines } from "../components/diff";
import { bytes } from "../format";

/**
 * 配置页:入口文件的原文,加三个只动运行状态的小工具。
 *
 * 编辑的是**入口文件**(`GET /config` 给的那一份),`conf.d/` 里的片段这里看不到也改不了 ——
 * 想改片段就用站点/后端那两个页面,它们会自己找到定义那个条目的文件。
 *
 * 「应用磁盘上的改动」(`POST /reload`)是给 `watch_config` 关着时用的:那时候用编辑器或
 * `git pull` 改的文件只会停在磁盘上,`If-Match` 也会因此拒绝写入(412),这个按钮就是那个缺口的出口。
 */
export default function ConfigPage() {
  const { message } = App.useApp();
  const client = useQueryClient();
  const ready = useApiReady();
  const status = useStatus();
  const query = useQuery({ queryKey: ["config"], queryFn: getConfig, enabled: ready });
  const { who } = useSession();
  const writable = canWrite(who);

  const [draft, setDraft] = useState<string | null>(null);
  const [errors, setErrors] = useState<string[]>([]);
  const [busy, setBusy] = useState<"check" | "save" | "reload" | null>(null);
  const [showDiff, setShowDiff] = useState(false);
  const [conflict, setConflict] = useState<string | null>(null);

  const original = query.data?.text ?? "";
  const text = draft ?? original;
  const dirty = draft !== null && draft !== original;
  useEffect(() => {
    setDraft(null);
    setErrors([]);
    setConflict(null);
  }, [original]);

  const refresh = async () => {
    await client.invalidateQueries({ queryKey: ["config"] });
    await client.invalidateQueries({ queryKey: ["sites"] });
    await client.invalidateQueries({ queryKey: ["status"] });
  };

  const runCheck = async (): Promise<boolean> => {
    setBusy("check");
    try {
      await checkConfig(text);
      setErrors([]);
      message.success("整份配置校验通过");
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
      // 先校验再写:整份替换没有"只改这一行"的余地,过不了校验就该停在这里,而不是让后端 422
      await checkConfig(text);
      setErrors([]);
      const result = await putConfig(text, force ? "*" : (query.data?.etag ?? null));
      if (result.unchanged) {
        message.info(result.note ?? "文件里已经是这个内容,没有产生新版本");
      } else {
        message.success(
          `已写回并应用:站点 ${result.sites_before?.length ?? "?"} → ${result.sites_after?.length ?? "?"},版本 v${result.version}`,
        );
      }
      setShowDiff(false);
      setConflict(null);
      await query.refetch();
      await refresh();
      return true;
    } catch (error) {
      if (isConflict(error)) setConflict(error.message);
      else setErrors(errorsOf(error) ?? [error instanceof Error ? error.message : String(error)]);
      return false;
    } finally {
      setBusy(null);
    }
  };

  const applyDisk = async () => {
    setBusy("reload");
    try {
      const result = await reload();
      message.success(`已应用磁盘上的配置,版本 v${result.version}`);
      await query.refetch();
      await refresh();
    } catch (error) {
      const list = errorsOf(error);
      setErrors(list ?? [error instanceof Error ? error.message : String(error)]);
    } finally {
      setBusy(null);
    }
  };

  const view = diffLines(original, text);
  return (
    <Row gutter={[12, 12]}>
      <Col xs={24} xl={16}>
        <Card
          size="small"
          styles={{ body: { padding: "8px 12px" } }}
          title={
            <Space size={8} wrap>
              <Typography.Text code>{status.data?.config ?? "入口文件"}</Typography.Text>
              <Tag>v{status.data?.version ?? "?"}</Tag>
              {dirty ? <Tag color="blue">未保存</Tag> : null}
            </Space>
          }
          extra={
            <Space size={8}>
              <Button size="small" disabled={!dirty || busy !== null} onClick={() => setDraft(null)}>
                放弃修改
              </Button>
              <Button size="small" loading={busy === "check"} disabled={busy !== null} onClick={() => void runCheck()}>
                校验
              </Button>
              <Button
                size="small"
                type="primary"
                disabled={!writable || !dirty || busy !== null}
                onClick={() => {
                  setConflict(null);
                  setShowDiff(true);
                }}
              >
                保存…
              </Button>
            </Space>
          }
        >
          <QueryState
            query={query}
            loading={
              <Card size="small">
                <Typography.Text type="secondary">读取入口文件…</Typography.Text>
              </Card>
            }
          >
            {() => (
              <YamlEditor
                value={text}
                onChange={setDraft}
                onSubmit={writable && dirty ? () => void save(false) : undefined}
                readOnly={!writable}
                invalid={errors.length > 0}
                rows={26}
                aria-label="入口文件"
                extra={
                  <>
                    <span>保存 = 整份替换 + 应用,过不了校验不会写</span>
                    {!writable ? <Tag>只读凭据</Tag> : null}
                  </>
                }
              />
            )}
          </QueryState>
        </Card>
        <div style={{ marginTop: 12 }}>
          {errors.length ? <ErrorList errors={errors} /> : null}
        </div>
        {showDiff ? (
          <div style={{ marginTop: 12 }}>
            <DiffPreview
              rows={view.rows}
              added={view.added}
              removed={view.removed}
              conflict={conflict}
              busy={busy === "save"}
              onCancel={() => setShowDiff(false)}
              onCheck={() => void runCheck()}
              onConfirm={() => void save(false)}
              onForce={() => void save(true)}
              onReload={() => {
                setShowDiff(false);
                void query.refetch();
              }}
            />
          </div>
        ) : null}
        <div style={{ marginTop: 12 }}>
          <Alert
            type="info"
            showIcon
            title="磁盘上有改动但还没应用?"
            description={
              <Space direction="vertical" size={6}>
                <Typography.Text>
                  <Typography.Text code>watch_config</Typography.Text> 关着时(默认),用编辑器或{" "}
                  <Typography.Text code>git pull</Typography.Text> 改的文件不会自己生效,写接口也会用
                  412 拦住你,免得把那份改动冲掉。
                </Typography.Text>
                <Popconfirm
                  title="应用磁盘上的配置?"
                  description="等于 orbweb reload:先校验,过不了就什么都不动。"
                  onConfirm={() => void applyDisk()}
                  okText="应用"
                  cancelText="取消"
                >
                  <Button size="small" loading={busy === "reload"} disabled={!writable || busy !== null}>
                    应用磁盘上的改动
                  </Button>
                </Popconfirm>
              </Space>
            }
          />
        </div>
      </Col>
      <Col xs={24} xl={8}>
        <Space direction="vertical" size={12} style={{ width: "100%" }}>
          <History />
          <LogLevel writable={writable} />
          <Purge writable={writable} />
        </Space>
      </Col>
    </Row>
  );
}

/** 可回滚的版本:内存环形缓冲里还剩几个就列几个(docs/07-admin-api.md 的审计与回滚一节) */
function History() {
  const { message } = App.useApp();
  const client = useQueryClient();
  const query = useQuery({ queryKey: ["history"], queryFn: getHistory, enabled: useApiReady() });
  const { who } = useSession();
  const writable = canWrite(who);
  const [busy, setBusy] = useState<number | null>(null);

  const back = async (version: number) => {
    setBusy(version);
    try {
      const result = await rollback(version);
      message.success(`已把版本 ${version} 当作一次新的改动应用,现在在 v${result.version}`);
      await client.invalidateQueries({ queryKey: ["config"] });
      await client.invalidateQueries({ queryKey: ["sites"] });
      await client.invalidateQueries({ queryKey: ["status"] });
      await query.refetch();
    } catch (error) {
      message.error(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(null);
    }
  };

  return (
    <Card size="small" title="配置历史">
      <QueryState query={query} loading={null}>
        {(data) => (
          <Table<{ version: number }>
            size="small"
            rowKey="version"
            pagination={false}
            dataSource={data.available.map((version) => ({ version }))}
            locale={{ emptyText: "这次启动以来还没有过通过接口做出的改动" }}
            columns={[
              {
                title: "版本",
                dataIndex: "version",
                render: (version: number) => (
                  <Space size={4}>
                    <span>v{version}</span>
                    {version === data.current ? <Tag color="green">当前</Tag> : null}
                  </Space>
                ),
              },
              {
                title: "",
                width: 72,
                render: (_, row) =>
                  writable && row.version !== data.current ? (
                    <Popconfirm
                      title={`回到 v${row.version}?`}
                      description="不是把版本退回去,而是把那一版的内容当作一次新的改动再应用一次。"
                      onConfirm={() => void back(row.version)}
                      okText="回滚"
                      cancelText="取消"
                    >
                      <Button size="small" type="text" loading={busy === row.version}>
                        回滚
                      </Button>
                    </Popconfirm>
                  ) : null,
              },
            ]}
          />
        )}
      </QueryState>
    </Card>
  );
}

const LEVELS = ["error", "warn", "info", "debug", "trace"];

/** 日志级别:改的是运行中的过滤器,不写文件,所以不需要 `If-Match`,重启后回到配置里的值 */
function LogLevel({ writable }: { writable: boolean }) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const query = useQuery({ queryKey: ["log-level"], queryFn: getLogLevel, enabled: useApiReady() });
  const [level, setLevel] = useState<string>("info");
  const [target, setTarget] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (query.data) setLevel(query.data.level);
  }, [query.data]);

  const apply = async () => {
    setBusy(true);
    try {
      const result = await setLogLevel(level, target.trim() || undefined);
      message.success(`现在的级别:${result.level}${target.trim() ? `(${target.trim()})` : ""}`);
      await client.invalidateQueries({ queryKey: ["log-level"] });
    } catch (error) {
      message.error(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Card size="small" title="日志级别">
      <QueryState query={query} loading={null}>
        {(data) => (
          <Space direction="vertical" size={8} style={{ width: "100%" }}>
            <Space.Compact style={{ width: "100%" }}>
              <Select
                value={level}
                onChange={setLevel}
                options={LEVELS.map((value) => ({ value, label: value }))}
                style={{ width: 110 }}
                aria-label="级别"
              />
              <Input
                value={target}
                onChange={(event) => setTarget(event.target.value)}
                placeholder="target(留空=全部)"
                aria-label="target"
              />
              <Button type="primary" loading={busy} disabled={!writable} onClick={() => void apply()}>
                应用
              </Button>
            </Space.Compact>
            {Object.keys(data.targets).length ? (
              <Space size={4} wrap>
                {Object.entries(data.targets).map(([name, value]) => (
                  <Tag key={name}>
                    {name}:{value}
                  </Tag>
                ))}
              </Space>
            ) : (
              <Typography.Text type="secondary">没有按 target 的覆盖</Typography.Text>
            )}
            <Typography.Text type="secondary">
              只改运行中的过滤器,不写文件;重启后回到 <Typography.Text code>RUST_LOG</Typography.Text>{" "}
              与配置里的值。
            </Typography.Text>
          </Space>
        )}
      </QueryState>
    </Card>
  );
}

/** 清响应缓存:改完静态资源不想等 TTL 到期 */
function Purge({ writable }: { writable: boolean }) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const [mode, setMode] = useState<"url" | "prefix" | "all">("url");
  const [value, setValue] = useState("");
  const [busy, setBusy] = useState(false);

  const run = async () => {
    setBusy(true);
    try {
      const result = await purge(
        mode === "url"
          ? { url: value.trim() }
          : mode === "prefix"
            ? { prefix: value.trim() }
            : { all: true },
      );
      message.success(
        `清掉 ${result.purged} 条、释放 ${bytes(result.bytes_freed)};还剩 ${result.entries_left} 条 / ${bytes(result.bytes_held)}`,
      );
      setValue("");
      await client.invalidateQueries({ queryKey: ["status"] });
    } catch (error) {
      message.error(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Card size="small" title="清理响应缓存">
      <Space direction="vertical" size={8} style={{ width: "100%" }}>
        <Segmented
          value={mode}
          onChange={(next) => setMode(next as "url" | "prefix" | "all")}
          options={[
            { value: "url", label: "一个 URL" },
            { value: "prefix", label: "一个前缀" },
            { value: "all", label: "整个缓存" },
          ]}
        />
        <Space.Compact style={{ width: "100%" }}>
          <Input
            value={value}
            onChange={(event) => setValue(event.target.value)}
            placeholder={mode === "url" ? "https://one.test/img/logo.png" : "https://one.test/img/"}
            aria-label="要清理的目标"
            disabled={mode === "all"}
          />
          <Button
            type="primary"
            loading={busy}
            disabled={!writable || (mode !== "all" && !value.trim())}
            onClick={() => void run()}
          >
            清理
          </Button>
        </Space.Compact>
        <Typography.Text type="secondary">
          要完整 URL(含 scheme 与 Host);「整个缓存」不需要目标。没开缓存会回 409;清掉的是存储的
          响应,不影响后端。
        </Typography.Text>
      </Space>
    </Card>
  );
}
