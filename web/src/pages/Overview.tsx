import { Alert, Card, Col, Descriptions, Row, Space, Statistic, Table, Tag, Typography } from "antd";
import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router";
import { getCerts, getSites } from "../api/orbweb";
import type { BackendRow, CertsStatus, SiteRow, UpstreamRow } from "../api/types";
import { useApiReady } from "../store/session";
import { useStatus } from "../hooks/useStatus";
import { bytes, duration, expiryTone } from "../format";
import { backendNote } from "../components/HealthDot";
import FallbackNotice from "../components/FallbackNotice";
import QueryState from "../components/QueryState";

/**
 * 概览:开页面第一眼要回答的是「现在有没有事要我做」,不是重复站点列表。
 *
 * 所以顺序是:先「需要人看的事」(配置回退中、未生效的文件、快到期与待签发的证书、被摘除的后端),
 * 再是数字。数据全来自 `GET /status` + `GET /sites` + `GET /certs` 三个只读接口,
 * 轮询与顶栏共用 `["status"]` 那一份(`hooks/useStatus.ts`),页面切走即停。
 */

interface Attention {
  key: string;
  tone: "error" | "warning" | "info";
  text: string;
  to?: string;
}

function staleSites(sites: SiteRow[]): Attention[] {
  const stale = sites.filter((site) => !site.live);
  if (stale.length === 0) return [];
  return [
    {
      key: "stale",
      tone: "warning",
      text: `${stale.length} 个站点的文件已改但没生效:${stale.map((s) => s.name).join("、")} —— 磁盘上的内容比运行中的新,去「配置」页点「应用磁盘上的改动」`,
      to: "/config",
    },
  ];
}

function certAlerts(certs: CertsStatus): Attention[] {
  const out: Attention[] = [];
  for (const cert of certs.certificates) {
    if (expiryTone(cert.seconds_left) !== "success") {
      out.push({
        key: `expiry-${cert.name}`,
        tone: expiryTone(cert.seconds_left) === "error" ? "error" : "warning",
        text: `证书「${cert.name}」只剩 ${duration(cert.seconds_left)}${cert.names.length > 1 ? `(${cert.names.join("、")})` : ""}`,
        to: "/certs",
      });
    }
  }
  for (const plan of certs.planned ?? []) {
    if (plan.awaiting_first_order) {
      out.push({
        key: `first-${plan.site}`,
        tone: "info",
        text: `站点「${plan.site}」还没下过首次签发单(续期是自动的,第一次必须人来点)`,
        to: "/certs",
      });
    }
  }
  for (const [name, pending] of Object.entries(certs.pending ?? {})) {
    out.push({
      key: `pending-${name}`,
      tone: "error",
      text: `「${name}」签发失败 ${pending.failures} 次:${pending.error}(下次重试还有 ${duration(pending.retry_in_secs)})`,
      to: "/certs",
    });
  }
  if (certs.sni_unmatched > 0) {
    out.push({
      key: "sni",
      tone: "info",
      text: `有 ${certs.sni_unmatched} 次握手要的名字没有对应证书,拿到了监听口自己的那张`,
      to: "/certs",
    });
  }
  return out;
}

function downBackends(upstreams: UpstreamRow[]): Attention[] {
  const rows: { name: string; backend: BackendRow }[] = [];
  for (const upstream of upstreams) {
    for (const backend of upstream.backends) {
      if (backendNote(backend).tone !== "success") rows.push({ name: upstream.name, backend });
    }
  }
  if (rows.length === 0) return [];
  return [
    {
      key: "backends",
      tone: "error",
      text: `${rows.length} 个后端当前不可用:${rows.slice(0, 5).map((r) => `${r.name}→${r.backend.addr}`).join("、")}${rows.length > 5 ? " …" : ""}`,
      to: "/upstreams",
    },
  ];
}

/** 后端摘要:一个 upstream 一行,绿的就只报数量,有红的全列出来 */
function UpstreamSummary({ row }: { row: UpstreamRow }) {
  const bad = row.backends.filter((backend) => backendNote(backend).tone !== "success");
  return (
    <Space size={4} wrap>
      <Typography.Text>{row.name}</Typography.Text>
      <Tag>{row.algorithm}</Tag>
      <Tag color={bad.length ? "red" : "green"}>
        {row.backends.length - bad.length}/{row.backends.length} 可用
      </Tag>
      {bad.slice(0, 3).map((backend) => (
        <Tag key={backend.addr} color="red">
          {backend.addr}
        </Tag>
      ))}
      {bad.length > 3 ? <Typography.Text type="secondary">…</Typography.Text> : null}
    </Space>
  );
}

export default function Overview() {
  const ready = useApiReady();
  const status = useStatus();
  const sites = useQuery({ queryKey: ["sites"], queryFn: getSites, enabled: ready, refetchInterval: 15_000 });
  const certs = useQuery({ queryKey: ["certs"], queryFn: getCerts, enabled: ready, refetchInterval: 60_000 });

  const attention: Attention[] = [
    ...staleSites(sites.data?.sites ?? []),
    ...certAlerts(certs.data ?? { sni_unmatched: 0, certificates: [] }),
    ...downBackends(status.data?.upstreams ?? []),
  ];

  return (
    <Row gutter={[16, 16]}>
      <Col xs={24}>
        <Space direction="vertical" style={{ width: "100%" }} size={8}>
          <FallbackNotice status={status.data} />
          {attention.map((item) => (
            <Alert
              key={item.key}
              type={item.tone}
              showIcon
              title={item.to ? <Link to={item.to}>{item.text}</Link> : item.text}
            />
          ))}
          {attention.length === 0 && status.data && !status.data.fallback ? (
            <Alert type="success" showIcon title="没有待处理的事:站点都生效、证书充裕、后端可用" />
          ) : null}
        </Space>
      </Col>
      <Col xs={24} md={12} lg={6}>
        <Card size="small">
          <QueryState query={status} loading={null}>
            {(data) => (
              <Statistic
                title="运行时长"
                value={duration(data.uptime_secs)}
                suffix={<Typography.Text type="secondary">进程 {data.pid}</Typography.Text>}
              />
            )}
          </QueryState>
        </Card>
      </Col>
      <Col xs={24} md={12} lg={6}>
        <Card size="small">
          <Statistic
            title="站点"
            value={(sites.data?.sites ?? []).length}
            suffix={
              <Typography.Text type="secondary">
                启用 {(sites.data?.sites ?? []).filter((site) => site.enabled).length}
              </Typography.Text>
            }
          />
        </Card>
      </Col>
      <Col xs={24} md={12} lg={6}>
        <Card size="small">
          <QueryState query={status} loading={null}>
            {(data) => (
              <Statistic
                title="监听口"
                value={data.listeners.length}
                suffix={
                  <Typography.Text type="secondary">
                    {data.listeners.map((listener) => listener.listen).join(" ")}
                  </Typography.Text>
                }
              />
            )}
          </QueryState>
        </Card>
      </Col>
      <Col xs={24} md={12} lg={6}>
        <Card size="small">
          <QueryState query={status} loading={null}>
            {(data) =>
              data.cache ? (
                <Statistic
                  title="响应缓存"
                  value={data.cache.entries}
                  suffix={
                    <Typography.Text type="secondary">
                      {bytes(data.cache.bytes_held)} / {bytes(data.cache.budget)}
                    </Typography.Text>
                  }
                />
              ) : (
                <Statistic title="响应缓存" value="未启用" />
              )
            }
          </QueryState>
        </Card>
      </Col>
      <Col xs={24} lg={12}>
        <Card size="small" title="后端健康">
          <QueryState query={status} loading={null}>
            {(data) => (
              <Table
                size="small"
                // 手机上让表格在自己的框里左右滑,页面宽度不动(与站点页同一口径)
                scroll={{ x: "max-content" }}
                rowKey="name"
                pagination={false}
                dataSource={data.upstreams}
                columns={[{ render: (_, row: UpstreamRow) => <UpstreamSummary row={row} /> }]}
              />
            )}
          </QueryState>
        </Card>
      </Col>
      <Col xs={24} lg={12}>
        <Card size="small" title="证书">
          <QueryState query={certs} loading={null}>
            {(data) =>
              data.certificates.length === 0 ? (
                <Typography.Text type="secondary">
                  {data.planned ? (
                    <>
                      没有已签发的证书。开了 <Typography.Text code>server.auto_tls</Typography.Text>{" "}
                      的站点在「证书」页下单首次签发。
                    </>
                  ) : (
                    <>
                      没有已签发的证书,这台也没开{" "}
                      <Typography.Text code>server.auto_tls</Typography.Text>:证书由{" "}
                      <Typography.Text code>tls.cert</Typography.Text>/<Typography.Text code>tls.key</Typography.Text>{" "}
                      手工配,到期了自己换文件。
                    </>
                  )}
                </Typography.Text>
              ) : (
                <Descriptions
                  size="small"
                  column={1}
                  items={data.certificates.map((cert) => ({
                    key: cert.name,
                    label: cert.name,
                    children: (
                      <Tag color={expiryTone(cert.seconds_left)}>
                        剩 {duration(cert.seconds_left)}
                      </Tag>
                    ),
                  }))}
                />
              )
            }
          </QueryState>
        </Card>
      </Col>
    </Row>
  );
}
