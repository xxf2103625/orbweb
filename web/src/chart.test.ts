import { describe, expect, it } from "vitest";
import { geometry, nearest, niceTicks, type Series } from "./chart";

const SIZE = { width: 600, height: 160 };
const points = (values: (number | null)[]): { t: number; v: number | null }[] =>
  values.map((v, i) => ({ t: 1000 + i * 1000, v }));

describe("geometry", () => {
  it("says it is empty instead of producing a coordinate system out of nothing", () => {
    const g = geometry([], SIZE);
    expect(g.empty).toBe(true);
    expect(g.lines).toEqual([]);
    expect(g.area).toBe("");
  });

  it("has no NaN anywhere when there is exactly one point", () => {
    const g = geometry([{ label: "qps", points: points([7]) }], SIZE);
    expect(g.empty).toBe(false);
    expect(g.lines[0]).not.toContain("NaN");
    expect(g.lines[0]).toMatch(/^M\d/);
    // 单点连不成填充区,画一个面会把「只有一个样本」说成「有一段时间」
    expect(g.area).toBe("");
  });

  it("keeps a flat series off the edge instead of dividing by zero", () => {
    for (const includeZero of [true, false]) {
      const g = geometry([{ label: "err", points: points([0, 0, 0]) }], SIZE, { includeZero });
      expect(g.max).toBeGreaterThan(g.min);
      expect(g.lines[0]).not.toContain("NaN");
      expect(g.yTicks.every((t) => Number.isFinite(t.y))).toBe(true);
    }
  });

  it("puts the baseline at zero for rates but not for latency", () => {
    const series = [{ label: "qps", points: points([100, 120, 110]) }];
    expect(geometry(series, SIZE).min).toBe(0);
    expect(geometry(series, SIZE, { includeZero: false }).min).toBe(100);
  });

  it("breaks the line where a sample is missing rather than dropping to zero", () => {
    const g = geometry([{ label: "p99", points: points([1, null, 3]) }], SIZE, {
      includeZero: false,
    });
    expect((g.lines[0].match(/M/g) ?? []).length).toBe(2);
    expect(g.lines[0]).not.toContain("NaN");
  });

  it("maps time left-to-right and back again", () => {
    const g = geometry([{ label: "qps", points: points([1, 2, 3]) }], SIZE);
    const xs = points([1, 2, 3]).map((p) => g.x(p.t));
    expect(xs).toEqual(xs.toSorted((a, b) => a - b));
    expect(g.x(1000)).toBeLessThan(g.x(3000));
    expect(g.timeAt(g.x(2000))).toBeCloseTo(2000, 3);
    // 值越大越靠上
    expect(g.y(3)).toBeLessThan(g.y(1));
  });

  it("keeps every value inside the labelled band", () => {
    // 123/s 顶在 100/s 那条线上面,读图的人会以为它超出了纵轴;值域该撑到下一条刻度线
    const qps = geometry([{ label: "qps", points: points([100, 123]) }], SIZE);
    expect(qps.max).toBe(150);
    expect(qps.yTicks.map((t) => t.value)).toEqual([0, 50, 100, 150]);
    const latency = geometry([{ label: "p50", points: points([0.001, 0.0035]) }], SIZE, {
      includeZero: false,
    });
    expect(latency.min).toBe(0.001);
    expect(latency.max).toBe(0.004);
    for (const [g, values] of [
      [qps, [100, 123]],
      [latency, [0.001, 0.0035]],
    ] as const) {
      const band = g.yTicks.map((t) => t.y);
      for (const v of values) {
        expect(g.y(v)).toBeGreaterThanOrEqual(Math.min(...band) - 0.05);
        expect(g.y(v)).toBeLessThanOrEqual(Math.max(...band) + 0.05);
      }
    }
  });

  it("survives a zero-width container", () => {
    const g = geometry([{ label: "qps", points: points([1, 2]) }], { width: 0, height: 0 });
    expect(g.lines[0]).not.toContain("NaN");
  });
});

describe("niceTicks", () => {
  it("picks 1/2/2.5/5 steps instead of raw divisions", () => {
    expect(niceTicks(0, 1)).toEqual([0, 0.25, 0.5, 0.75, 1]);
    expect(niceTicks(0, 100)).toEqual([0, 25, 50, 75, 100]);
    expect(niceTicks(0, 3)).toEqual([0, 1, 2, 3]);
  });

  it("does not loop forever on a degenerate range", () => {
    expect(niceTicks(5, 5)).toEqual([5]);
    expect(niceTicks(Number.NaN, 1)).toEqual([Number.NaN]);
  });
});

describe("nearest", () => {
  const series: Series[] = [
    { label: "P50", points: points([1, 2, 3]) },
    { label: "P99", points: points([5, null, 9]) },
  ];

  it("answers with one point per series, the closest to the hovered time", () => {
    const found = nearest(series, 2900);
    expect(found.map((f) => [f.label, f.point.v])).toEqual([
      ["P50", 3],
      ["P99", 9],
    ]);
  });

  it("can hand back a missing value, which the tooltip writes as a dash", () => {
    expect(nearest(series, 2000)[1].point.v).toBeNull();
  });
});
