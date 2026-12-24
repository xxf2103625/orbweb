import { useMemo, useState } from "react";
import { App, Alert, Button, Card, Popconfirm, Space, Table, Tag, Typography } from "antd";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router";
import { getCerts, getSites, issueCert } from "../api/orbweb";
import type { Certificate, CertsStatus, PendingCert, PlannedCert } from "../api/types";
import { canWrite, useApiReady, useSession } from "../store/session";
import useHiddenTab from "../hooks/useHiddenTab";
import QueryState from "../components/QueryState";
import Hint from "../components/Hint";
import { duration, expiryTone, unixStamp } from "../format";

/**
 * 证书页。三块内容对应三个不同的问题:
 *
 * - **已签发**:哪张证在答哪个 SNI、还剩多久(`GET /certs` 的 `certificates`)。
 * - **计划中**:开了 `auto_tls` 的站点打算签什么。**首次签发必须从这里下单** —— 续期是后台自动的,
 *   第一次不是(docs/08-tls-acme.md),所以 `awaiting_first_order` 的那几行必须有按钮。
 * - **失败中**:签不下来的名字在 `certificates` 里根本不存在,只有 `pending` 会告诉你为什么
 *   (域名没解析到本机、CA 拒了、80 端口被站点自己的规则挡住了……)。
 */
export default function Certs() {
  const ready = useApiReady();
  const hidden = useHiddenTab();
  const query = useQuery({
    queryKey: ["certs"],
    queryFn: getCerts,
    enabled: ready,
    refetchInterval: hidden ? false : 15_000,
    refetchIntervalInBackground: false,
  });
  const sites = useQuery({
    queryKey: ["sites"],
    queryFn: getSites,
    enabled: ready,
    refetchInterval: hidden ? false : 60_000,
    refetchIntervalInBackground: false,
  });
  const { who } = useSession();
  const writable = canWrite(who);

  // `POST /certs/issue` 要的是**站点名**,而 `certificates[].name` 是证书上的域名,所以得用
  // `server_names` 反查一次;查不到就是手工配的证书,不归 ACME 管。
  const siteOfHost = useMemo(() => {
    const map = new Map<string, string>();
    for (const site of sites.data?.sites ?? []) {
      for (const host of site.server_names) map.set(host.toLowerCase(), site.name);
    }
    return map;
  }, [sites.data]);

  return (
    <QueryState query={query}>
      {(data: CertsStatus) => (
        <Space direction="vertical" size={12} style={{ width: "100%" }}>
          {data.sni_unmatched > 0 ? (
            <Alert
              type="warning"
              showIcon
              title={`有 ${data.sni_unmatched} 次握手要的名字在这台机器上没有对应证书`}
              description="这些连接拿到了监听口自己的那张证书。通常是站点加了、证书还没签,或者客户端用的 Host 不在任何站点的 server_names 里。"
            />
          ) : null}
          <Issued rows={data.certificates} siteOfHost={siteOfHost} writable={writable} />
          {/*
            `planned`/`pending` 是 `server.auto_tls` 开着才有的字段。缺字段与"开着但一个站点都没
            勾 `auto_tls`"是两件事:前者给一句说明,后者才是空表。渲染成空表会让人以为签发了但
            没生效。
          */}
          {data.planned ? (
            <Planned rows={data.planned} writable={writable} />
          ) : (
            <Card size="small" title="计划中(server.auto_tls)">
              <Typography.Text type="secondary">
                这台没开 <Typography.Text code>server.auto_tls</Typography.Text>:orbweb 不签证书,
                也不续期。「已签发」里那些是 <Typography.Text code>tls.cert</Typography.Text>/
                <Typography.Text code>tls.key</Typography.Text> 手工配的,到期了要自己换文件再 reload。
              </Typography.Text>
            </Card>
          )}
          {data.pending ? <Pending rows={data.pending} renewBefore={data.renew_before_secs} /> : null}
        </Space>
      )}
    </QueryState>
  );
}

function Issued({
  rows,
  siteOfHost,
  writable,
}: {
  rows: Certificate[];
  siteOfHost: Map<string, string>;
  writable: boolean;
}) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const [busy, setBusy] = useState<string | null>(null);

  const reissue = async (site: string) => {
    setBusy(site);
    try {
      const cert = await issueCert(site, true);
      message.success(`「${site}」已重新下单,新证书覆盖 ${cert.names.join("、")}`);
      await client.invalidateQueries({ queryKey: ["certs"] });
    } catch (error) {
      message.error(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(null);
    }
  };

  return (
    <Card size="small" title={`已签发 ${rows.length} 张`}>
      <Table<Certificate>
        size="small"
        rowKey="name"
        pagination={false}
        dataSource={rows}
        locale={{ emptyText: "还没有已签发的证书" }}
        columns={[
          { title: "SNI", dataIndex: "name", render: (name: string) => <Typography.Text code>{name}</Typography.Text> },
          {
            title: "覆盖",
            dataIndex: "names",
            render: (_, row) => (
              <Space size={2} wrap>
                {row.names.map((name) => (
                  <Tag key={name}>{name}</Tag>
                ))}
              </Space>
            ),
          },
          { title: "签发者", dataIndex: "issuer", ellipsis: true },
          {
            title: "来源",
            dataIndex: "source",
            width: 110,
            render: (source: Certificate["source"]) => (
              <Hint
                title={
                  source === "acme"
                    ? "server.auto_tls 签发,到期前自动续"
                    : source === "config"
                      ? "sites[].tls 指的文件,热加载跟着配置换"
                      : "listen[].tls 那份,没有名字的握手才用它"
                }
              >
                <Tag color={source === "acme" ? "green" : source === "config" ? "blue" : undefined}>
                  {source === "acme" ? "ACME" : source === "config" ? "配置" : "监听口"}
                </Tag>
              </Hint>
            ),
          },
          {
            title: "到期",
            dataIndex: "not_after",
            width: 150,
            render: (_, row) => (
              <Hint title={`序列号 ${row.serial}`}>
                <Tag color={expiryTone(row.seconds_left)}>{unixStamp(row.not_after)}</Tag>
              </Hint>
            ),
          },
          {
            title: "剩余",
            dataIndex: "seconds_left",
            width: 90,
            render: (_, row) => (
              <Typography.Text type={expiryTone(row.seconds_left) === "success" ? undefined : "danger"}>
                {duration(row.seconds_left)}
              </Typography.Text>
            ),
          },
          {
            title: "",
            width: 96,
            render: (_, row) => {
              const site = siteOfHost.get(row.name.toLowerCase());
              if (!writable) return null;
              if (row.source !== "acme") {
                // 不是 ACME 签的就没有「重签」这回事:`config` 那张是站点指的文件,换文件之后 reload
                // 就换证;`listener` 那张要 `--upgrade`。按钮放在这儿只会点出一个 404。
                return (
                  <Hint
                    title={
                      row.source === "config"
                        ? "sites[].tls 指的文件:orbweb 不续它,换掉文件再 reload 就是换证"
                        : "listen[].tls 那份:换它要 orbweb run --upgrade"
                    }
                  >
                    <Typography.Text type="secondary">手工</Typography.Text>
                  </Hint>
                );
              }
              if (!site) {
                return (
                  <Hint title="这个名字不在任何站点的 server_names 里:证书是手工配的,续签不走 ACME">
                    <Typography.Text type="secondary">手工</Typography.Text>
                  </Hint>
                );
              }
              return (
                <Popconfirm
                  title="现在就重签一次?"
                  description="续期本来就会自动做;强制重签会立刻向 CA 下一次单,有频率限制。"
                  onConfirm={() => void reissue(site)}
                  okText="重签"
                  cancelText="算了"
                >
                  <Button size="small" type="text" loading={busy === site}>
                    强制续签
                  </Button>
                </Popconfirm>
              );
            },
          },
        ]}
      />
    </Card>
  );
}

function Planned({ rows, writable }: { rows: PlannedCert[]; writable: boolean }) {
  const { message } = App.useApp();
  const client = useQueryClient();
  const [busy, setBusy] = useState<string | null>(null);

  const issue = async (site: string) => {
    setBusy(site);
    try {
      const cert = await issueCert(site);
      message.success(`「${site}」的证书已签发,覆盖 ${cert.names.join("、")}`);
      await client.invalidateQueries({ queryKey: ["certs"] });
    } catch (error) {
      message.error(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(null);
    }
  };

  return (
    <Card size="small" title="计划中(server.auto_tls)">
      <Table<PlannedCert>
        size="small"
        rowKey="site"
        pagination={false}
        dataSource={rows}
        locale={{
          emptyText: (
            <>
              没有开了 <Typography.Text code>auto_tls</Typography.Text> 的站点。
            </>
          ),
        }}
        columns={[
          {
            title: "站点",
            dataIndex: "site",
            render: (site: string) => <Link to={`/site/${encodeURIComponent(site)}`}>{site}</Link>,
          },
          {
            title: "要签的名字",
            dataIndex: "names",
            render: (_, row) => (
              <Space size={2} wrap>
                {row.names.map((name) => (
                  <Tag key={name}>{name}</Tag>
                ))}
              </Space>
            ),
          },
          {
            title: "状态",
            dataIndex: "issued",
            width: 140,
            render: (_, row) =>
              row.renewing !== null ? (
                <Hint title={row.renewing}>
                  <Tag color="blue">正在续期</Tag>
                </Hint>
              ) : row.issued ? (
                <Tag color="green">已有证书</Tag>
              ) : (
                <Tag color="gold">等待首次签发</Tag>
              ),
          },
          {
            title: "",
            width: 120,
            render: (_, row) =>
              writable && row.awaiting_first_order ? (
                <Button
                  size="small"
                  type="primary"
                  loading={busy === row.site}
                  onClick={() => void issue(row.site)}
                >
                  首次签发
                </Button>
              ) : null,
          },
        ]}
      />
    </Card>
  );
}

function Pending({ rows, renewBefore }: { rows: Record<string, PendingCert>; renewBefore?: number }) {
  const entries = Object.entries(rows);
  return (
    <Card
      size="small"
      title="签发失败"
      extra={
        renewBefore ? (
          <Typography.Text type="secondary">
            到期前 {duration(renewBefore)} 自动开始续期
          </Typography.Text>
        ) : null
      }
    >
      <Table<{ name: string } & PendingCert>
        size="small"
        rowKey="name"
        pagination={false}
        dataSource={entries.map(([name, value]) => ({ name, ...value }))}
        locale={{ emptyText: "没有正在重试的签发:要么都签到了,要么还没下单" }}
        columns={[
          { title: "名字", dataIndex: "name", render: (name: string) => <Typography.Text code>{name}</Typography.Text> },
          { title: "已失败", dataIndex: "failures", width: 80, render: (n: number) => `${n} 次` },
          { title: "原因", dataIndex: "error" },
          {
            title: "下次重试",
            dataIndex: "retry_in_secs",
            width: 110,
            render: (secs: number) => duration(secs),
          },
        ]}
      />
    </Card>
  );
}
