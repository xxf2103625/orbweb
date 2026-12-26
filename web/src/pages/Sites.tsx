import { useMemo, useState } from "react";
import {
  App,
  Button,
  Card,
  Descriptions,
  Input,
  Popconfirm,
  Space,
  Switch,
  Table,
  Tag,
  Typography,
} from "antd";
import type { TableProps } from "antd";
import { PlusOutlined, SearchOutlined } from "@ant-design/icons";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router";
import { deleteSite, etagOf, getCerts, getSites, setSiteEnabled } from "../api/orbweb";
import { isConflict } from "../api/http";
import type { Certificate, CertsStatus, SiteRow } from "../api/types";
import { useApiReady } from "../store/session";
import { useStatus } from "../hooks/useStatus";
import useHiddenTab from "../hooks/useHiddenTab";
import { useAtLeast } from "../hooks/useAtLeast";
import { bytes, duration, expiryTone, unixStamp } from "../format";
import QueryState from "../components/QueryState";
import NewSiteModal from "../components/NewSiteModal";
import CopySiteModal from "../components/CopySiteModal";
import SiteEditModal from "../components/SiteEditModal";
import NoteInput from "../components/NoteInput";
import Hint from "../components/Hint";

/**
 * 站点 → 它那张证:`planned` 里这个站点打算签的名字与 `certificates` 里的名字对得上才算有;
 * 没有 `planned`(手工证书)就拿站点自己的 `server_names` 去撞。
 */
function certOf(certs: CertsStatus | undefined, site: SiteRow): Certificate | undefined {
  const wanted = certs?.planned?.find((p) => p.site === site.name)?.names ?? site.server_names;
  return certs?.certificates.find(
    (cert) => wanted.includes(cert.name) || cert.names.some((host) => wanted.includes(host)),
  );
}

/**
 * 站点列表:每行一个 `sites:` 条目,数据来自 `GET /sites`(文件里定义的)而不是运行中的匹配表,
 * 因为这一页要回答的第一件事是「磁盘上写的和跑着的是不是同一份」—— `live: false` 就是那件事。
 *
 * 开关只发 `PUT /sites/{name}/enabled`:后端只改那一行的 `enabled:` 键,注释与其余字段原样留着
 * (`edit::set_enabled`),所以半夜停掉一个站点不会顺手把别人写的注释洗掉。
 */
export default function Sites() {
  const { message } = App.useApp();
  const client = useQueryClient();
  const ready = useApiReady();
  const hidden = useHiddenTab();
  const query = useQuery({
    queryKey: ["sites"],
    queryFn: getSites,
    enabled: ready,
    refetchInterval: hidden ? false : 5_000,
    refetchIntervalInBackground: false,
  });
  const status = useStatus(hidden, 5_000);
  const certs = useQuery({
    queryKey: ["certs"],
    queryFn: getCerts,
    enabled: ready,
    refetchInterval: hidden ? false : 15_000,
    refetchIntervalInBackground: false,
  });
  // 手机上九列塞不进 390:光固定宽度的那五列(监听口/路由/证书/启用/操作)就已经 538 宽,表格把整
  // 个页面横向撑开,弹窗因此被居中到屏幕外。窄屏只留 站点 / 启用 / 操作,其余折进站点那一格
  const wide = useAtLeast("md");
  const [keyword, setKeyword] = useState("");
  const [creating, setCreating] = useState(false);
  const [copying, setCopying] = useState<SiteRow | null>(null);
  // 「编辑」开的那个弹窗改的就是这一条;「配置」进整屏那一屏,两者共用同一份编辑内核
  const [editing, setEditing] = useState<SiteRow | null>(null);
  // 正在写的那个站点名:开关得转圈,不然连点两次会发两个 PUT
  const [pending, setPending] = useState<string | null>(null);

  const onlyOne = (query.data?.sites.length ?? 0) <= 1;

  const rows = useMemo(() => {
    const all = query.data?.sites ?? [];
    const needle = keyword.trim().toLowerCase();
    if (!needle) return all;
    return all.filter((site) =>
      [site.name, ...site.server_names, ...site.upstreams, ...site.listen, site.file]
        .join(" ")
        .toLowerCase()
        .includes(needle),
    );
  }, [query.data, keyword]);

  // 「为什么改」:确认框里那一行,跟着写请求走 `X-Orbweb-Note`,只进审计与日志。列表上只有一个
  // 输入框,谁打开确认框就归谁 —— 所以每次打开都清空,免得上一行的备注悄悄跟着这一行发出去。
  const [note, setNote] = useState("");
  const openNote = (opened: boolean) => {
    if (opened) setNote("");
  };

  const toggle = async (site: SiteRow, enabled: boolean, why?: string) => {
    // `If-Match` 得有当前版本号,而版本号只来自 `GET /status`。第一次轮询回来之前点开关,发出去
    // 的会是 `If-Match: "0"` —— 版本从 1 起,那就是一次注定的 412,不如直接不让人点。
    if (status.data === undefined) {
      message.warning("还没读到运行中的配置状态,稍等一下再点");
      return;
    }
    setPending(site.name);
    try {
      const result = await setSiteEnabled(site.name, enabled, etagOf(status.data.version), why);
      if (result.unchanged) {
        // 文件里本来就是这个值:没有新版本,报「已启用」是骗人
        message.info(`「${site.name}」本来就是${enabled ? "启用" : "停用"}的,没有改动`);
      } else {
        message.success(`「${site.name}」已${enabled ? "启用" : "停用"}`);
      }
      await query.refetch();
      await client.invalidateQueries({ queryKey: ["status"] });
    } catch (error) {
      // 412 的句子已经把原因说清了(版本号旧 / 磁盘上有没应用的改动),原样贴出来再刷新列表,
      // 让用户拿着最新的版本号重试,而不是静默覆盖别人刚写的东西。
      message.error(error instanceof Error ? error.message : String(error));
      await query.refetch();
    } finally {
      setPending(null);
    }
  };

  /**
   * 删掉一个站点:定义它的那个文件里,那一个条目的几行被剪掉,别的一个字不动。
   *
   * 这里没有撤销 —— 配置历史已经没有了,进程只留「上一次能启动的配置」那一份快照,那是给启动
   * 失败回退用的。所以确认框由 `Popconfirm` 承担,并且把文件路径写在里面:删错了要手动写回去,
   * 得知道写回哪儿。
   */
  const remove = async (site: SiteRow, why?: string) => {
    if (status.data === undefined) {
      message.warning("还没读到运行中的配置状态,稍等一下再删");
      return;
    }
    setPending(site.name);
    try {
      const result = await deleteSite(site.name, etagOf(status.data.version), why);
      message.success(`已删掉站点「${site.name}」,改动在 ${result.file ?? site.file}`);
      await query.refetch();
      await client.invalidateQueries({ queryKey: ["status"] });
    } catch (error) {
      // 412 的意思是「你看到的不是最新的」:贴原话、刷新列表,让用户对着新的版本号再决定一次,
      // 而不是替他删。422 是校验没过(比如那是最后一个站点),文件没动,句子同样照贴。
      message.error(error instanceof Error ? error.message : String(error));
      if (isConflict(error)) await query.refetch();
    } finally {
      setPending(null);
    }
  };

  return (
    <Card
      size="small"
      title={
        <Space>
          <span>{`${rows.length} 个站点`}</span>
          {query.data?.sites.some((site) => !site.live) ? (
            <Hint title="文件里有、运行中的配置里没有:去「配置」页应用磁盘上的改动">
              <Tag color="gold">有未生效的改动</Tag>
            </Hint>
          ) : null}
        </Space>
      }
      extra={
        <Space>
          <Input
            size="small"
            allowClear
            style={{ width: 200 }}
            prefix={<SearchOutlined />}
            placeholder="按名字、Host、后端过滤"
            value={keyword}
            onChange={(event) => setKeyword(event.target.value)}
          />
          <Button size="small" type="primary" icon={<PlusOutlined />} onClick={() => setCreating(true)}>
            新建站点
          </Button>
        </Space>
      }
    >
      <QueryState query={status} loading={null}>
        {(data) => (
          <Descriptions
            size="small"
            bordered
            style={{ marginBottom: 12 }}
            column={{ xs: 1, sm: 2, xl: 4 }}
            items={[
              { key: "pid", label: "进程", children: data.pid },
              { key: "uptime", label: "运行", children: duration(data.uptime_secs) },
              {
                key: "listeners",
                label: "监听口",
                children: data.listeners.length
                  ? data.listeners.map((listener) => `${listener.listen}(${listener.sites})`).join("、")
                  : "没有监听",
              },
              {
                key: "live",
                label: "在跑的路由",
                children: data.listeners.reduce((n, listener) => n + listener.sites, 0),
              },
              {
                key: "cache",
                label: "缓存占用",
                children: data.cache
                  ? `${data.cache.entries} 条 · ${bytes(data.cache.bytes_held)} / ${bytes(data.cache.budget)}`
                  : "没开缓存",
              },
              {
                key: "config",
                label: "入口文件",
                children: <Typography.Text code>{data.config}</Typography.Text>,
              },
            ]}
          />
        )}
      </QueryState>
      <QueryState query={query}>
        {(data) => (
          <Table<SiteRow>
            size="small"
            rowKey="name"
            dataSource={rows}
            pagination={rows.length > 20 ? { pageSize: 20, showSizeChanger: false } : false}
            locale={{ emptyText: data.sites.length ? "没有匹配的站点" : "配置文件里还没有站点" }}
            columns={[
              {
                title: "站点",
                dataIndex: "name",
                render: (_, site) => (
                  <Space direction="vertical" size={0}>
                    <Space size={4} wrap>
                      <Link to={`/site/${encodeURIComponent(site.name)}`}>{site.name}</Link>
                      {site.default_site ? <Tag>兜底</Tag> : null}
                      {site.live ? null : (
                        <Hint title="定义它的文件比运行中的配置新:这一条要么还没被应用,要么应用时会改变匹配">
                          <Tag color="gold">未生效</Tag>
                        </Hint>
                      )}
                    </Space>
                    {/* 窄屏收起来的那几列,值折到这一行:Host 是这一条最要紧的信息,后端与文件是出
                        问题时第一个要看的两样 */}
                    {wide ? null : (
                      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                        {(site.server_names.join(" ") || "不限 Host") +
                          " · " +
                          (site.upstreams.length ? site.upstreams.join(" ") : "只回静态/return") +
                          ` · ${site.locations} 条路由 · ${site.file.split("/").pop() ?? site.file}`}
                      </Typography.Text>
                    )}
                  </Space>
                ),
              },
              // 宽屏才有的六列:整段一起收放,顺序与列宽都跟着上面的口径走
              ...(wide
                ? [
                {
                  title: "Host",
                  dataIndex: "server_names",
                  render: (_, site) => (
                    <Space size={2} wrap>
                      {site.server_names.length === 0 ? (
                        <Typography.Text type="secondary">(不限)</Typography.Text>
                      ) : null}
                      {site.server_names.map((name) => (
                        <Tag key={name}>{name}</Tag>
                      ))}
                    </Space>
                  ),
                },
                {
                  title: "监听口",
                  dataIndex: "listen",
                  width: 110,
                  render: (_, site) => site.listen.join(" "),
                },
                {
                  title: "路由",
                  dataIndex: "locations",
                  width: 70,
                  render: (_, site) => `${site.locations} 条`,
                },
                {
                  title: "后端",
                  dataIndex: "upstreams",
                  render: (_, site) =>
                    site.upstreams.length === 0 ? (
                      <Typography.Text type="secondary">只回静态/return</Typography.Text>
                    ) : (
                      <Space size={2} wrap>
                        {site.upstreams.map((name) => (
                          <Tag key={name}>{name}</Tag>
                        ))}
                      </Space>
                    ),
                },
                {
                  title: "证书",
                  dataIndex: "auto_tls",
                  width: 96,
                  render: (_, site) => {
                    if (!site.auto_tls) return <Typography.Text type="secondary">—</Typography.Text>;
                    const cert = certOf(certs.data, site);
                    const planned = certs.data?.planned?.find((p) => p.site === site.name);
                    if (!cert) {
                      return (
                        <Tag color={planned?.awaiting_first_order ? "gold" : "default"}>
                          {planned?.awaiting_first_order ? "待下单" : "还没签"}
                        </Tag>
                      );
                    }
                    const tone = expiryTone(cert.seconds_left);
                    return (
                      <Hint title={`${cert.name} · ${unixStamp(cert.not_after)} 到期,到期前自动续期`}>
                        <Typography.Text
                          type={tone === "success" ? undefined : tone === "error" ? "danger" : "warning"}
                        >
                          {Math.floor(cert.seconds_left / 86_400)} 天
                        </Typography.Text>
                      </Hint>
                    );
                  },
                },
                {
                  title: "定义在",
                  dataIndex: "file",
                  ellipsis: true,
                  render: (_, site) => (
                    <Hint title={site.file}>
                      <Typography.Text code>{site.file.split("/").pop() ?? site.file}</Typography.Text>
                    </Hint>
                  ),
                },
                ] as NonNullable<TableProps<SiteRow>["columns"]>
                : []),
              {
                title: "启用",
                dataIndex: "enabled",
                width: 72,
                render: (_, site) => (
                  // 开关写的是文件,不是运行状态:点一下就落盘。所以先确认,并且点名改的是哪个文件
                  // —— 摘错了要写回去,得知道写回哪儿。开关是受控的,不确认就不动。
                  <Popconfirm
                    title={`${site.enabled ? "停用" : "启用"}站点「${site.name}」?`}
                    description={
                      <Space direction="vertical" size={6} style={{ maxWidth: 300 }}>
                        <div>{`改的是定义它的那个文件里的 \`enabled:\` 那一行:${site.file};立刻生效,不用重启。`}</div>
                        {site.enabled ? (
                          <div>停用之后,原来由它接的 Host 会落到别的站点上,没人认领就吃 404。</div>
                        ) : null}
                        <NoteInput value={note} onChange={setNote} width={280} />
                      </Space>
                    }
                    okText={site.enabled ? "停用" : "启用"}
                    cancelText="先不动"
                    okButtonProps={{ danger: site.enabled, loading: pending === site.name }}
                    onOpenChange={openNote}
                    onConfirm={() => void toggle(site, !site.enabled, note)}
                  >
                    <Switch
                      size="small"
                      checked={site.enabled}
                      loading={pending === site.name}
                      disabled={pending === site.name || status.data === undefined}
                      aria-label={`启用 ${site.name}`}
                    />
                  </Popconfirm>
                ),
              },
              {
                title: "",
                width: wide ? 190 : 150,
                render: (_, site) => (
                  <Space size={0} wrap>
                    {/* 两个入口一件事:弹窗里改这一条不用离开列表,「配置」给整屏那一屏(要看整段
                        上下文、或者要顺手启停时更舒展)。改的是同一份文件里的同一块。 */}
                    <Button size="small" type="text" onClick={() => setEditing(site)}>
                      编辑
                    </Button>
                    <Link to={`/site/${encodeURIComponent(site.name)}`}>
                      <Button size="small" type="text">
                        配置
                      </Button>
                    </Link>
                    <Button size="small" type="text" onClick={() => setCopying(site)}>
                      复制
                    </Button>
                    {/* 站点列表来自 `GET /sites`,那是**文件里**写的东西:删到零个是过不了校验的,
                        所以判断依据用它,而不是 `/status` 里在跑的那几张表 */}
                    {/* 至少要留一个站点:`sites:` 空了校验直接说 `no \`sites\` defined`。与其让人
                        点一下吃一句 422,不如在确认框里就把「最后这一条删不掉」写在脸上 ——
                        禁用按钮是点不动,确认框里的那句才是能读懂的原因 */}
                    <Popconfirm
                      title={`删掉站点「${site.name}」?`}
                      description={
                        <>
                          <div>{`定义它的那个文件里,这一条的几行会被删掉:${site.file}`}</div>
                          <div>没有撤销 —— 上一次能用的配置只在启动失败时才用。</div>
                          {site.default_site ? (
                            <div>它是兜底站点,删掉之后没人认领的 Host 会吃 404。</div>
                          ) : null}
                          {onlyOne ? (
                            <div>
                              这是文件里最后一个站点:orbweb 至少要有一个站点,所以这一条删不掉。
                            </div>
                          ) : null}
                          <div style={{ marginTop: 6 }}>
                            <NoteInput value={note} onChange={setNote} width={280} />
                          </div>
                        </>
                      }
                      okText="删掉"
                      cancelText="留着"
                      okButtonProps={{ danger: true, disabled: onlyOne, loading: pending === site.name }}
                      onOpenChange={openNote}
                      onConfirm={() => void remove(site, note)}
                    >
                      <Button size="small" type="text" danger loading={pending === site.name}>
                        删除
                      </Button>
                    </Popconfirm>
                  </Space>
                ),
              },
            ]}
          />
        )}
      </QueryState>
      <NewSiteModal open={creating} onClose={() => setCreating(false)} />
      <SiteEditModal site={editing} onClose={() => setEditing(null)} />
      <CopySiteModal
        open={copying !== null}
        site={copying}
        existing={(query.data?.sites ?? []).map((site) => site.name)}
        onClose={() => setCopying(null)}
      />
    </Card>
  );
}
