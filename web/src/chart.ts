/**
 * 折线图的几何:把「时间 + 数值」换算成 SVG 坐标,纯函数。
 *
 * 组件只负责把这里算出来的 path 与刻度画出来,所有会算错的东西(空数据、单点、所有值相等、
 * 时间跨度为零、`null` 造成的断线)都在这一层,所以测这一层就够,不用拿渲染结果反推。
 */

export interface Point {
  /** 本地毫秒 */
  t: number;
  /** 缺一个样本就是 null,折线在这里断开 —— 画成 0 会看起来像「那段时间真的是 0」 */
  v: number | null;
}

export interface Series {
  label: string;
  points: Point[];
}

export interface ChartGeometry {
  width: number;
  height: number;
  /** 有没有可画的东西(全空时组件该显示占位文案而不是空坐标系) */
  empty: boolean;
  /** 折线的值域(已经按 includeZero 扩过),画刻度用 */
  min: number;
  max: number;
  /** 值 → y 像素(值越大越靠上) */
  y: (value: number) => number;
  /** 时间 → x 像素 */
  x: (time: number) => number;
  /** x 像素 → 时间,鼠标悬停找最近的那个点 */
  timeAt: (px: number) => number;
  /** 与传入 series 同序;一条线可能因为 null 断成几段,所以是若干 `M…L…` 拼起来的字符串 */
  lines: string[];
  /** 第一条线的填充区(闭合到底部);没有可填充的连续段就是空串 */
  area: string;
  yTicks: { value: number; y: number }[];
  xTicks: { time: number; x: number }[];
}

const PAD = { top: 8, right: 10, bottom: 18, left: 44 };

function niceStep(min: number, max: number, count: number): number | undefined {
  const raw = (max - min) / Math.max(1, count);
  const magnitude = 10 ** Math.floor(Math.log10(raw));
  return [1, 2, 2.5, 5, 10].map((m) => m * magnitude).find((c) => c >= raw);
}

/**
 * 值域与刻度一起定:步长取 1/2/5 × 10^n,上下各撑到最近的那条刻度线。
 *
 * 直接按 (max-min)/n 等分会出现 0.137 这种刻度标签,读数的人得先做一遍心算;而只把刻度
 * 裁进数据值域里,线会跑到最外面那条网格线之外去(123/s 顶在 100/s 上面),看起来像超出了纵轴。
 */
export function niceScale(
  min: number,
  max: number,
  count = 4,
): { min: number; max: number; ticks: number[] } {
  if (!Number.isFinite(min) || !Number.isFinite(max) || !(max > min)) {
    return { min, max, ticks: [min] };
  }
  const step = niceStep(min, max, count);
  if (!step) return { min, max, ticks: [min, max] };
  const lo = Math.floor(min / step) * step;
  const hi = Math.ceil(max / step) * step;
  const ticks: number[] = [];
  for (let value = lo; value <= hi + step * 1e-9; value += step) {
    // 浮点累加会把 0.30000000000000004 写进标签
    ticks.push(Number(value.toFixed(10)));
  }
  return { min: lo, max: hi, ticks };
}

/** 一组「好看」的刻度值(值域不扩,只看落在 [min,max] 里的) */
export function niceTicks(min: number, max: number, count = 4): number[] {
  return niceScale(min, max, count).ticks;
}

/**
 * 算好一张图的全部坐标。
 *
 * `includeZero` 是给比率与 QPS 用的(基线在 0 才看得出涨跌);延迟不该被强行压到 0 起步,
 * 那会把 1.0 ms 与 1.1 ms 的差别压成一条直线。
 */
export function geometry(
  series: Series[],
  size: { width: number; height: number },
  options: { includeZero?: boolean } = {},
): ChartGeometry {
  const includeZero = options.includeZero ?? true;
  const times: number[] = [];
  const values: number[] = [];
  for (const item of series) {
    for (const point of item.points) {
      times.push(point.t);
      if (point.v !== null && Number.isFinite(point.v)) values.push(point.v);
    }
  }
  const empty = times.length === 0 || values.length === 0;
  let t0 = times.length ? Math.min(...times) : 0;
  let t1 = times.length ? Math.max(...times) : 0;
  if (t1 === t0) t1 = t0 + 1; // 单点也要有横轴,否则 x() 除零
  let min = values.length ? Math.min(...values) : 0;
  let max = values.length ? Math.max(...values) : 1;
  if (includeZero && min > 0) min = 0;
  if (max <= min) max = min + 1; // 所有值相等(包括全 0)时给一点余量,线不至于贴边
  // 值域先按刻度撑开,后面的 y() 与刻度都按撑开后的算
  const scale = niceScale(min, max);
  min = scale.min;
  max = scale.max;
  const inner = {
    left: PAD.left,
    top: PAD.top,
    width: Math.max(1, size.width - PAD.left - PAD.right),
    height: Math.max(1, size.height - PAD.top - PAD.bottom),
  };
  const y = (value: number): number =>
    inner.top + ((max - value) / (max - min)) * inner.height;
  const x = (time: number): number => inner.left + ((time - t0) / (t1 - t0)) * inner.width;
  const timeAt = (px: number): number => t0 + ((px - inner.left) / inner.width) * (t1 - t0);

  const lines = series.map((item) => {
    let d = "";
    let pen = "M";
    for (const point of item.points) {
      if (point.v === null || !Number.isFinite(point.v)) {
        pen = "M"; // 断线:下一个点重新落笔
        continue;
      }
      d += `${pen}${x(point.t).toFixed(1)} ${y(point.v).toFixed(1)}`;
      pen = "L";
    }
    return d;
  });

  let area = "";
  const first = series[0]?.points?.filter((p) => p.v !== null && Number.isFinite(p.v)) ?? [];
  if (first.length > 1) {
    const baseline = y(includeZero ? Math.max(min, 0) : min);
    area = `M${x(first[0].t).toFixed(1)} ${baseline.toFixed(1)}`;
    for (const point of first) area += `L${x(point.t).toFixed(1)} ${y(point.v as number).toFixed(1)}`;
    area += `L${x(first[first.length - 1].t).toFixed(1)} ${baseline.toFixed(1)}Z`;
  }

  return {
    width: size.width,
    height: size.height,
    empty,
    min,
    max,
    y,
    x,
    timeAt,
    lines,
    area,
    yTicks: scale.ticks.map((value) => ({ value, y: y(value) })),
    xTicks: [t0, (t0 + t1) / 2, t1].map((time) => ({ time, x: x(time) })),
  };
}

/** 悬停时该显示哪个样本:按时间找最近的一个,没有点(或全空)返回 null */
export function nearest(series: Series[], time: number): { label: string; point: Point }[] {
  const out: { label: string; point: Point }[] = [];
  for (const item of series) {
    let best: Point | null = null;
    for (const point of item.points) {
      if (!best || Math.abs(point.t - time) < Math.abs(best.t - time)) best = point;
    }
    if (best) out.push({ label: item.label, point: best });
  }
  return out;
}
