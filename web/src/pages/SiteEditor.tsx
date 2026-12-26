import { useState } from "react";
import { App, Popconfirm, Space, Switch, Typography } from "antd";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useParams } from "react-router";
import { getSites, setSiteEnabled } from "../api/orbweb";
import { useApiReady } from "../store/session";
import SiteEditorCore from "../components/SiteEditorCore";
import NoteInput from "../components/NoteInput";

/**
 * 站点列表里「配置」进来的那一屏:整屏改这个站点在文件里的那几行。
 *
 * 编辑内核在 `SiteEditorCore`(列表里的「编辑」开的那个弹窗用的是同一份),这里只多两样东西:
 * 启停开关,以及「改名或删条目得去配置页」那句路标。
 */
export default function SiteEditor() {
  const { name: raw = "" } = useParams();
  const name = decodeURIComponent(raw);
  const { message } = App.useApp();
  const client = useQueryClient();
  const ready = useApiReady();
  // 开关显示的是**服务端那份**的启停状态(`GET /sites` 的行),不是从编辑器正文里正则出来的:
  // 正文里可能有别的 `enabled:`(注释、嵌套键),而开关管的从来不是草稿,是文件里的那个键。
  const sites = useQuery({ queryKey: ["sites"], queryFn: getSites, enabled: ready, refetchInterval: 15_000 });
  const [busy, setBusy] = useState(false);
  // 开关这一笔的备注与编辑器那一笔分开:两次写入,两个理由
  const [note, setNote] = useState("");

  const toggle = async (enabled: boolean) => {
    setBusy(true);
    try {
      await setSiteEnabled(name, enabled, query_etag(), note);
      message.success(`已${enabled ? "启用" : "停用"}「${name}」`);
      setNote("");
      await sites.refetch();
      await client.invalidateQueries({ queryKey: ["site", name] });
    } catch (error) {
      message.error(error instanceof Error ? error.message : String(error));
      await sites.refetch();
    } finally {
      setBusy(false);
    }
  };

  // 开关只在写的那一刻要 ETag,所以现拿:编辑器那份可能已经被 412 换过
  const query_etag = () => client.getQueryData<{ etag: string | null }>(["site", name])?.etag ?? null;

  return (
    <Space direction="vertical" size={12} style={{ width: "100%" }}>
      <SiteEditorCore
        name={name}
        extra={({ busy: editorBusy, etag }) => {
          const row = sites.data?.sites.find((site) => site.name === name);
          const off = row?.enabled === false;
          return (
            <Space size={4}>
              <Typography.Text type="secondary">启用</Typography.Text>
              {/* 开关写的是文件,不是运行状态:点一下就落盘,而「凌晨三点把它摘下来」这只手也可能
                  点错。所以确认框点名改的是哪个文件、说清立刻生效,顺手给一行备注。开关是
                  `checked={…}` 受控的,不确认就不动。 */}
              <Popconfirm
                title={`${off ? "启用" : "停用"}站点「${name}」?`}
                description={
                  <Space direction="vertical" size={6} style={{ maxWidth: 300 }}>
                    <div>{`改的是定义它的那个文件里的 \`enabled:\` 那一行:立刻生效,不用重启。`}</div>
                    {!off && <div>停用之后,原来由它接的 Host 会落到别的站点上,没人认领就吃 404。</div>}
                    <NoteInput value={note} onChange={setNote} width={280} />
                  </Space>
                }
                okText={off ? "启用" : "停用"}
                cancelText="先不动"
                okButtonProps={{ danger: !off, loading: busy, disabled: etag === null }}
                onConfirm={() => void toggle(off)}
              >
                <Switch
                  size="small"
                  checked={row?.enabled ?? true}
                  disabled={busy || editorBusy !== null}
                  loading={busy}
                  aria-label="启用这个站点"
                />
              </Popconfirm>
            </Space>
          );
        }}
      />
      <Typography.Text type="secondary">
        改名或删站点得动整份文件(<Link to="/config">配置页</Link>):`PUT /sites/{name}` 只替换
        <Typography.Text code>{name}</Typography.Text> 这一块,正文里的 <Typography.Text code>name</Typography.Text>{" "}
        与路径不一致就是 422。
      </Typography.Text>
    </Space>
  );
}
