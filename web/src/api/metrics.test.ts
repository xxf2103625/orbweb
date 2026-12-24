import { describe, expect, it } from "vitest";
import {
  bucketsOf,
  counterDelta,
  deltaPerSec,
  histogramDelta,
  labelsKey,
  parseExposition,
  quantile,
  ratio,
  seriesValues,
  sumOf,
  type Snapshot,
} from "./metrics";

const TEXT = [
  "# HELP orbweb_requests_total Total HTTP requests.",
  "# TYPE orbweb_requests_total counter",
  'orbweb_requests_total{listener="http",site="web",status_class="2xx"} 100',
  'orbweb_requests_total{listener="http",site="web",status_class="5xx"} 4',
  'orbweb_requests_total{listener="http",site="-",status_class="4xx"} 7',
  "# TYPE orbweb_request_duration_seconds histogram",
  'orbweb_request_duration_seconds_bucket{listener="http",site="web",le="0.002"} 10',
  'orbweb_request_duration_seconds_bucket{listener="http",site="web",le="0.005"} 30',
  'orbweb_request_duration_seconds_bucket{listener="http",site="web",le="+Inf"} 40',
  'orbweb_request_duration_seconds_sum{listener="http",site="web"} 1.5',
  'orbweb_request_duration_seconds_count{listener="http",site="web"} 40',
  "# TYPE orbweb_backend_healthy gauge",
  'orbweb_backend_healthy{upstream="up",backend="127.0.0.1:18490"} 1',
  'orbweb_backend_healthy{upstream="up",backend="127.0.0.1:18491"} 0',
  "orbweb_rate_limit_keys NaN",
  "orbweb_cert_expiry_days{domain=\"a\\\"b.example\"} 21",
  "orbweb_build_info{version=\"0.1.0\"} 1",
  "",
  "   ",
  "this line is not a sample",
].join("\r\n");

describe("parseExposition", () => {
  it("reads samples, labels, and the declared type", () => {
    const ex = parseExposition(TEXT);
    expect(sumOf(ex, "orbweb_requests_total")).toBe(111);
    expect(sumOf(ex, "orbweb_requests_total", { status_class: "5xx" })).toBe(4);
    expect(sumOf(ex, "orbweb_requests_total", { site: "web" })).toBe(104);
    // histogram 的样本名带后缀,类型却声明在基名上,继承过来才认得出这是个 histogram
    expect(ex.get("orbweb_request_duration_seconds_bucket")?.type).toBe("histogram");
    expect(ex.get("orbweb_requests_total")?.help).toBe("Total HTTP requests.");
  });

  it("keeps escaped quotes in label values and skips junk lines", () => {
    const ex = parseExposition(TEXT);
    const cert = ex.get("orbweb_cert_expiry_days")?.samples[0];
    expect(cert?.labels.domain).toBe('a"b.example');
    expect(cert?.value).toBe(21);
    expect(ex.has("this")).toBe(false);
    expect(ex.get("orbweb_build_info")?.samples[0].value).toBe(1);
  });

  it("keeps NaN as NaN so it cannot be mistaken for a zero", () => {
    const ex = parseExposition(TEXT);
    expect(Number.isNaN(ex.get("orbweb_rate_limit_keys")?.samples[0].value ?? 0)).toBe(true);
    // 求和时非有限值不参与,否则一个 NaN 能把整张图变成 NaN
    expect(sumOf(ex, "orbweb_rate_limit_keys")).toBe(0);
  });

  it("sorts buckets by bound with +Inf last", () => {
    const ex = parseExposition(TEXT);
    expect(bucketsOf(ex, "orbweb_request_duration_seconds").map((b) => b.le)).toEqual([
      0.002, 0.005, Number.POSITIVE_INFINITY,
    ]);
  });

  it("keys a series by its labels regardless of their order", () => {
    expect(labelsKey({ b: "2", a: "1" })).toBe(labelsKey({ a: "1", b: "2" }));
    const ex = parseExposition(TEXT);
    expect([...seriesValues(ex, "orbweb_backend_healthy").values()]).toEqual([1, 0]);
  });
});

const snap = (at: number, text: string): Snapshot => ({ at, ex: parseExposition(text) });

describe("counter deltas", () => {
  const prev = snap(1000, 'x_total{site="a"} 10\nx_total{site="b"} 5\n');
  const next = snap(11000, 'x_total{site="a"} 110\nx_total{site="b"} 5\nx_total{site="c"} 3\n');

  it("subtracts per series, counts a brand-new series whole", () => {
    expect(counterDelta(prev, next, "x_total")).toBe(100 + 0 + 3);
    expect(counterDelta(prev, next, "x_total", { site: "a" })).toBe(100);
  });

  it("treats a process restart as a fresh start, not a negative rate", () => {
    const after = snap(21000, 'x_total{site="a"} 2\nx_total{site="b"} 5\nx_total{site="c"} 3\n');
    expect(counterDelta(next, after, "x_total")).toBe(2);
    expect(deltaPerSec(next, after, "x_total", { site: "a" })).toBeCloseTo(0.2, 5);
  });

  it("is 0 rather than Infinity when the same snapshot is handed over twice", () => {
    expect(deltaPerSec(prev, prev, "x_total")).toBe(0);
  });

  it("divides by the real gap between snapshots", () => {
    expect(deltaPerSec(prev, next, "x_total")).toBeCloseTo(103 / 10, 5);
  });
});

describe("histogram deltas and quantiles", () => {
  const prev = snap(
    0,
    'h_bucket{site="a",le="1"} 10\nh_bucket{site="a",le="2"} 20\nh_bucket{site="a",le="+Inf"} 20\n',
  );
  const next = snap(
    10_000,
    'h_bucket{site="a",le="1"} 15\nh_bucket{site="a",le="2"} 30\nh_bucket{site="a",le="+Inf"} 35\n',
  );

  it("turns cumulative differences into per-bucket counts", () => {
    expect(histogramDelta(prev, next, "h").map((b) => b.count)).toEqual([5, 5, 5]);
  });

  it("zeroes a restarted series per series instead of going negative", () => {
    const restarted = snap(
      20_000,
      'h_bucket{site="a",le="1"} 1\nh_bucket{site="a",le="2"} 2\nh_bucket{site="a",le="+Inf"} 2\n',
    );
    expect(histogramDelta(next, restarted, "h").map((b) => b.count)).toEqual([1, 1, 0]);
  });

  it("interpolates inside the bucket that holds the rank", () => {
    // 90/5/5 累计到 100:rank 99 落在 (2,5] 这一段里,插值 2 + 0.8×3
    const buckets = [
      { le: 1, count: 90 },
      { le: 2, count: 5 },
      { le: 5, count: 5 },
      { le: Number.POSITIVE_INFINITY, count: 0 },
    ];
    expect(quantile(buckets, 0.99)).toBeCloseTo(4.4, 5);
    // 中位数落在第一个桶 (0,1] 里第 50/90 的位置,不是桶的中点
    expect(quantile(buckets, 0.5)).toBeCloseTo(50 / 90, 5);
  });

  it("says nothing rather than a fake number when the rank is past the last bucket", () => {
    expect(
      quantile(
        [
          { le: 10, count: 1 },
          { le: Number.POSITIVE_INFINITY, count: 9 },
        ],
        0.99,
      ),
    ).toBeNull();
  });

  it("is null for an empty window, not 0", () => {
    expect(quantile([{ le: 1, count: 0 }, { le: Number.POSITIVE_INFINITY, count: 0 }], 0.99)).toBeNull();
  });
});

describe("ratio", () => {
  it("has no answer when nothing was asked", () => {
    expect(ratio(3, 0)).toBeNull();
    expect(ratio(3, 12)).toBe(0.25);
  });
});
