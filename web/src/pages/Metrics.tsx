import { useState } from "react";
import { Alert, Card, Col, Row, Segmented, Select, Space, Statistic, Switch, Typography } from "antd";
import { useQuery } from "@tanstack/react-query";
import { getSites } from "../api/orbweb";
import { useApiReady } from "../store/session";
import useMetricsSeries from "../hooks/useMetricsSeries";
import TrendChart from "../components/TrendChart";
import { QueryError } from "../components/QueryState";
import { bytes, percent, perSec, seconds } from "../format";

/**
 * 指标页:QPS、延迟分位、错误率、缓存命中率。
 *
 * 数据只有 `/metrics` 一个来源(docs/10-metrics.md),它是**累计值**的快照,所以曲线是页面自己
 * 每 5 秒抓一次、相邻两次相减得到的(见 `hooks/useMetricsSeries.ts`)。三条边界在这里说明白,
 * 不假装它是 Prometheus 的图:
 * - 历史存在这个浏览器标签里,刷新就从头积累;长期历史与告警是抓取器的活;
 * - 标签页切走会停采样(与其他页面停轮询同理),回来接着画,中间那段是空的;
 * - 延迟分位由桶边界线性插值,`P99` 落进 `+Inf` 桶(> 10s)时线会断开 —— 直方图只能说「超过
 *   10 秒」,报一个具体数字是假装的。
 */

const WINDOWS = [
  { value: 5 * 60_000, label: "5 分钟" },
  { value: 15 * 60_000, label: "15 分钟" },
  { value: 60 * 60_000, label: "1 小时" },
];

export default function Metrics() {
  const ready = useApiReady();
  const [windowMs, setWindowMs] = useState(15 * 60_000);
  const [site, setSite] = useState("");
  const [paused, setPaused] = useState(false);
  const sites = useQuery({ queryKey: ["sites"], queryFn: getSites, enabled: ready, refetchInterval: 60_000 });
  const { series, query } = useMetricsSeries({ windowMs, site, paused, enabled: ready });

  const waiting = series.samples < 2;
  const siteOptions = [
    { value: "", label: "全部站点" },
    ...(sites.data?.sites ?? []).map((row) => ({ value: row.name, label: row.name })),
  ];

  return (
    <Row gutter={[16, 16]}>
      <Col xs={24}>
        <Space wrap size={12} align="center">
          <Segmented
            value={windowMs}
            onChange={(value) => setWindowMs(Number(value))}
            options={WINDOWS}
          />
          <Select
            value={site}
            onChange={setSite}
            options={siteOptions}
            style={{ minWidth: 180 }}
            disabled={siteOptions.length === 1}
          />
          <Space size={6}>
            {/* onChange 给回的是「开关现在开着吗」,而这里存的是它的反面:直接递给 setPaused
                会把 false 又写成 false,这个开关就永远关不下去 */}
            <Switch checked={!paused} onChange={(on) => setPaused(!on)} size="small" />
            <Typography.Text type="secondary">
              {paused ? "已暂停" : `每 ${(series.sampleMs / 1000).toFixed(0)} 秒采一次`}
            </Typography.Text>
          </Space>
        </Space>
      </Col>
      {query.isError ? (
        <Col xs={24}>
          <QueryError query={query} title="读不到 /metrics" impact="下面的曲线停在最后一次成功的采样上。" />
        </Col>
      ) : null}
      {waiting && !query.isError ? (
        <Col xs={24}>
          <Alert
            type="info"
            showIcon
            title="刚开始采样"
            description={
              <span>
                计数器是累计值,速率要两次快照相减才算得出。每 {(series.sampleMs / 1000).toFixed(0)}{" "}
                秒一次,再等一会儿就有曲线了。
              </span>
            }
          />
        </Col>
      ) : null}
      <Col xs={24} md={12} lg={6}>
        <Card size="small">
          <Statistic title="正在处理" value={series.active} suffix={<Typography.Text type="secondary">个请求</Typography.Text>} />
        </Card>
      </Col>
      <Col xs={24} md={12} lg={6}>
        <Card size="small">
          <Statistic
            title="后端健康"
            value={series.backends.total ? series.backends.healthy : "—"}
            suffix={
              series.backends.total ? (
                <Typography.Text type="secondary">/ {series.backends.total}</Typography.Text>
              ) : (
                <Typography.Text type="secondary">没有配 upstream</Typography.Text>
              )
            }
          />
        </Card>
      </Col>
      <Col xs={24} md={12} lg={6}>
        <Card size="small">
          <Statistic
            title="响应缓存"
            value={series.cache ? bytes(series.cache.held) : "未启用"}
            suffix={
              series.cache ? (
                <Typography.Text type="secondary">/ {bytes(series.cache.budget)}</Typography.Text>
              ) : (
                <Typography.Text type="secondary">配置里没有 cache 块</Typography.Text>
              )
            }
          />
        </Card>
      </Col>
      <Col xs={24} md={12} lg={6}>
        <Card size="small">
          <Statistic
            title="限速拒绝"
            value={Math.round(series.limitRejected)}
            suffix={<Typography.Text type="secondary">次(窗口内)</Typography.Text>}
          />
        </Card>
      </Col>
      <Col xs={24} lg={12}>
        <Card size="small" title="请求速率">
          <TrendChart
            series={[{ label: "请求", points: series.qps }]}
            format={perSec}
            emptyText="还没有可相减的两次快照"
          />
        </Card>
      </Col>
      <Col xs={24} lg={12}>
        <Card
          size="small"
          title={
            <Space size={6} wrap>
              <span>响应延迟分位</span>
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                从收到请求头到写完响应;超过 10s 时线断开
              </Typography.Text>
            </Space>
          }
        >
          <TrendChart
            series={[
              { label: "P50", points: series.p50 },
              { label: "P99", points: series.p99 },
            ]}
            format={seconds}
            includeZero={false}
            emptyText="这段时间没有请求进来,分位数无从算起"
          />
        </Card>
      </Col>
      <Col xs={24} lg={12}>
        <Card size="small" title="错误率">
          <TrendChart
            series={[
              { label: "5xx + 未完成", points: series.errorRate },
              { label: "4xx", points: series.client4xx },
            ]}
            format={(v) => percent(v, 0)}
            emptyText="这段时间没有请求进来"
          />
        </Card>
      </Col>
      <Col xs={24} lg={12}>
        <Card
          size="small"
          title={
            // 卡片头是 overflow: hidden 的一行:不 wrap 的话那句说明会被裁掉半截,手机上连划都划不动
            <Space size={6} wrap>
              <span>缓存命中率</span>
              <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                分母含 BYPASS 的那条与 docs/10 给 Prometheus 的算法一致
              </Typography.Text>
            </Space>
          }
        >
          {series.cache === null ? (
            <Typography.Text type="secondary">
              这台没开响应缓存:配置里给 location 写 <Typography.Text code>cache</Typography.Text>{" "}
              之后,这里才有 verdict 可算。
            </Typography.Text>
          ) : (
            <TrendChart
              series={[
                { label: "HIT / 全部", points: series.cacheHit },
                { label: "HIT / 可缓存", points: series.cacheHitEligible },
              ]}
              format={(v) => percent(v, 0)}
              emptyText="这段时间没有可缓存的请求"
            />
          )}
        </Card>
      </Col>
      <Col xs={24}>
        <Typography.Paragraph type="secondary" style={{ fontSize: 12, marginBottom: 0 }}>
          曲线是这一页每 {(series.sampleMs / 1000).toFixed(0)} 秒抓一次 <Typography.Text code>/metrics</Typography.Text>{" "}
          相减得到的,历史存在浏览器里:刷新页面就重新开始,标签页切走会停采样(回来接着画,中间那段是空的)。
          长期历史、告警、跨进程的窗口交给 Prometheus 抓同一份文本(见{" "}
          <Typography.Text code>docs/10-metrics.md</Typography.Text>),orbweb 自己不存时间序列。
        </Typography.Paragraph>
      </Col>
    </Row>
  );
}
