import { useEffect, useMemo, useRef, useState } from "react";
import { useQuery, type UseQueryResult } from "@tanstack/react-query";
import { api } from "../api/http";
import {
  counterDelta,
  deltaPerSec,
  histogramDelta,
  parseExposition,
  quantile,
  ratio,
  sumOf,
  type Snapshot,
} from "../api/metrics";
import { useApiReady } from "../store/session";
import useHiddenTab from "./useHiddenTab";

/**
 * 指标页的数据:每 5 秒抓一次 `/metrics`,把累计值差分成速率与分位数。
 *
 * 时序**存在浏览器里**(最近 1 小时),服务端不留历史:orbweb 只负责暴露当前状态,长窗口是
 * 抓取器与 TSDB 的活(docs/10-metrics.md)。所以刷新页面会从头开始积累,这是这个页面的边界,
 * 页面上也这么写,不假装是历史曲线。
 *
 * 两个必须算对的地方:
 * - 计数器重启归零:`metrics.ts` 的差分会把归零那次按新值本身算,不会给出一个巨大的负数;
 * - 只有速率需要两次快照,所以第一个样本只能用来打底,页面在那之前说「刚开始采样」。
 */

const SAMPLE_MS = 5_000;
/** 5s × 720 = 一小时;再多这条曲线也看不出新东西,内存倒是先涨 */
const KEEP = 720;

export interface Point {
  t: number;
  v: number | null;
}

export interface MetricsSeries {
  /** 最近一次快照;当前值(活跃请求、缓存占用)从这里读 */
  latest: Snapshot | null;
  /** 已采到的样本数,少于 2 个还算不出任何速率 */
  samples: number;
  /** 采样间隔,页面上要写明窗口是怎么来的 */
  sampleMs: number;
  qps: Point[];
  p50: Point[];
  p99: Point[];
  /** 5xx + `err`(pingora 没走完的请求)占全部请求 */
  errorRate: Point[];
  /** 4xx:客户端问题,和错误率分开画,否则一个刷 404 的爬虫会把「错误率」顶上去 */
  client4xx: Point[];
  /** HIT / 全部 verdict,与 docs/10 给 Prometheus 的公式一致 */
  cacheHit: Point[];
  /** HIT / 可缓存的那部分(不含 BYPASS):缓存本身工作得好不好,看这条 */
  cacheHitEligible: Point[];
  active: number;
  cache: { held: number; budget: number } | null;
  backends: { healthy: number; total: number };
  /** 限速挡掉多少(速率 + 并发),窗口内的合计 */
  limitRejected: number;
}

const getMetrics = async (): Promise<Snapshot> => {
  const { text } = await api.getText("/metrics", { silent: true });
  return { at: Date.now(), ex: parseExposition(text) };
};

export default function useMetricsSeries(options: {
  windowMs: number;
  /** 站点过滤;空串 = 全部站点 */
  site?: string;
  paused?: boolean;
  enabled?: boolean;
}): { series: MetricsSeries; query: UseQueryResult<Snapshot> } {
  const { windowMs, site = "", paused = false, enabled = true } = options;
  const ready = useApiReady();
  const hidden = useHiddenTab();
  const query = useQuery({
    queryKey: ["metrics"],
    queryFn: getMetrics,
    enabled: ready && enabled,
    refetchInterval: paused || hidden ? false : SAMPLE_MS,
    refetchIntervalInBackground: false,
  });

  const [snapshots, setSnapshots] = useState<Snapshot[]>([]);
  const lastAt = useRef(0);
  useEffect(() => {
    const snap = query.data;
    // react-query 会把同一份 data 交给多次渲染,按时间戳认,一次抓取只入一次
    if (!snap || snap.at === lastAt.current) return;
    lastAt.current = snap.at;
    setSnapshots((prev) => [...prev.slice(Math.max(0, prev.length - KEEP + 1)), snap]);
  }, [query.data]);

  return {
    query,
    series: useMemo(
      () => derive(snapshots, windowMs, site),
      [snapshots, windowMs, site],
    ),
  };
}

function derive(snapshots: Snapshot[], windowMs: number, site: string): MetricsSeries {
  const latest = snapshots[snapshots.length - 1] ?? null;
  const since = (latest?.at ?? Date.now()) - windowMs;
  // 每个点都是「两次快照之差」,所以第 i 个点用第 i-1 次快照打底 —— 窗口最左边那个点需要的
  // 打底样本在窗口外,因此差分对整段算,画之前才按时间切。
  const pairs = snapshots.slice(1).map((next, i) => [snapshots[i], next] as const);

  const match = site ? { site } : undefined;
  const qps: Point[] = [];
  const p50: Point[] = [];
  const p99: Point[] = [];
  const errorRate: Point[] = [];
  const client4xx: Point[] = [];
  const cacheHit: Point[] = [];
  const cacheHitEligible: Point[] = [];

  for (const [prev, next] of pairs) {
    const total = deltaPerSec(prev, next, "orbweb_requests_total", match);
    qps.push({ t: next.at, v: total > 0 ? total : 0 });
    const buckets = histogramDelta(prev, next, "orbweb_request_duration_seconds", match);
    p50.push({ t: next.at, v: quantile(buckets, 0.5) });
    p99.push({ t: next.at, v: quantile(buckets, 0.99) });
    const bad =
      deltaPerSec(prev, next, "orbweb_requests_total", { ...match, status_class: "5xx" }) +
      deltaPerSec(prev, next, "orbweb_requests_total", { ...match, status_class: "err" });
    const client = deltaPerSec(prev, next, "orbweb_requests_total", {
      ...match,
      status_class: "4xx",
    });
    errorRate.push({ t: next.at, v: ratio(bad, total) });
    client4xx.push({ t: next.at, v: ratio(client, total) });

    const verdictRate = (verdict: string): number =>
      deltaPerSec(prev, next, "orbweb_cache_responses_total", { ...match, verdict });
    const hit = verdictRate("HIT");
    const all = ["HIT", "MISS", "STALE", "REVALIDATED", "BYPASS"].reduce(
      (sum, verdict) => sum + verdictRate(verdict),
      0,
    );
    const eligible = all - verdictRate("BYPASS");
    cacheHit.push({ t: next.at, v: ratio(hit, all) });
    cacheHitEligible.push({ t: next.at, v: ratio(hit, eligible) });
  }

  const healthy = latest ? latest.ex.get("orbweb_backend_healthy")?.samples ?? [] : [];
  const budget = latest ? sumOf(latest.ex, "orbweb_cache_budget_bytes") : 0;
  // 窗口内的「次数」用两次快照之差,不是速率乘时间:速率乘回来会把窗口最左边那段抹平
  const from = snapshots.find((snap) => snap.at >= since) ?? snapshots[0];
  const rejectedInWindow =
    from && latest && from !== latest
      ? (["rate", "concurrent"] as const).reduce(
          (sum, kind) =>
            sum + counterDelta(from, latest, "orbweb_limit_rejected_total", { ...match, kind }),
          0,
        )
      : 0;

  return {
    latest,
    samples: snapshots.length,
    sampleMs: SAMPLE_MS,
    qps: qps.filter((p) => p.t >= since),
    p50: p50.filter((p) => p.t >= since),
    p99: p99.filter((p) => p.t >= since),
    errorRate: errorRate.filter((p) => p.t >= since),
    client4xx: client4xx.filter((p) => p.t >= since),
    cacheHit: cacheHit.filter((p) => p.t >= since),
    cacheHitEligible: cacheHitEligible.filter((p) => p.t >= since),
    active: latest ? sumOf(latest.ex, "orbweb_requests_active") : 0,
    cache: latest && budget > 0 ? { held: sumOf(latest.ex, "orbweb_cache_bytes_held"), budget } : null,
    backends: {
      healthy: healthy.filter((sample) => sample.value === 1).length,
      total: healthy.length,
    },
    limitRejected: rejectedInWindow,
  };
}
