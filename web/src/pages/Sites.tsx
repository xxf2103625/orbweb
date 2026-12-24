import { useMemo, useState } from "react";
import { App, Button, Card, Descriptions, Input, Space, Switch, Table, Tag, Typography } from "antd";
import { PlusOutlined, SearchOutlined } from "@ant-design/icons";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router";
import { etagOf, getCerts, getSites, setSiteEnabled } from "../api/orbweb";
import type { Certificate, CertsStatus, SiteRow } from "../api/types";
import { canWrite, useApiReady, useSession } from "../store/session";
import { useStatus } from "../hooks/useStatus";
import useHiddenTab from "../hooks/useHiddenTab";
import { bytes, duration, expiryTone, unixStamp } from "../format";
import QueryState from "../components/QueryState";
import NewSiteModal from "../components/NewSiteModal";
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
  const { who } = useSession();
  const writable = canWrite(who);
  const [keyword, setKeyword] = useState("");
  const [creating, setCreating] = useState(false);
  // 正在写的那个站点名:开关得转圈,不然连点两次会发两个 PUT
  const [pending, setPending] = useState<string | null>(null);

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

  const toggle = async (site: SiteRow, enabled: boolean) => {
    // `If-Match` 得有当前版本号,而版本号只来自 `GET /status`。第一次轮询回来之前点开关,发出去
    // 的会是 `If-Match: "0"` —— 版本从 1 起,那就是一次注定的 412,不如直接不让人点。
    if (status.data === undefined) {
      message.warning("还没读到当前配置版本,稍等一下再点");
      return;
    }
    setPending(site.name);
    try {
      const result = await setSiteEnabled(site.name, enabled, etagOf(status.data.version));
      if (result.unchanged) {
        // 文件里本来就是这个值:没有新版本,报「已启用」是骗人
        message.info(`「${site.name}」本来就是${enabled ? "启用" : "停用"}的,没有改动`);
      } else {
        message.success(`「${site.name}」已${enabled ? "启用" : "停用"},配置版本 v${result.version}`);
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
          {writable ? (
            <Button size="small" type="primary" icon={<PlusOutlined />} onClick={() => setCreating(true)}>
              新建站点
            </Button>
          ) : null}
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
              { key: "version", label: "配置版本", children: `v${data.version}` },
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
                  <Space size={4}>
                    <Link to={`/site/${encodeURIComponent(site.name)}`}>{site.name}</Link>
                    {site.default_site ? <Tag>兜底</Tag> : null}
                    {site.live ? null : (
                      <Hint title="定义它的文件比运行中的配置新:这一条要么还没被应用,要么应用时会改变匹配">
                        <Tag color="gold">未生效</Tag>
                      </Hint>
                    )}
                  </Space>
                ),
              },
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
              {
                title: "启用",
                dataIndex: "enabled",
                width: 72,
                render: (_, site) => (
                  <Switch
                    size="small"
                    checked={site.enabled}
                    loading={pending === site.name}
                    disabled={!writable || pending === site.name || status.data === undefined}
                    onChange={(checked) => void toggle(site, checked)}
                    aria-label={`启用 ${site.name}`}
                  />
                ),
              },
              {
                title: "",
                width: 64,
                render: (_, site) => (
                  <Link to={`/site/${encodeURIComponent(site.name)}`}>
                    <Button size="small" type="text">
                      编辑
                    </Button>
                  </Link>
                ),
              },
            ]}
          />
        )}
      </QueryState>
      <NewSiteModal open={creating} onClose={() => setCreating(false)} />
    </Card>
  );
}
