/**
 * `/metrics` 的文本解析与派生计算:纯函数,不碰 React 也不碰网络。
 *
 * 页面要的是速率(QPS、错误率、命中率)与分位数,而 `/metrics` 给的是**累计值**——计数器只增
 * 不减,histogram 的桶是累计计数。所以这些数只能由两次快照相减得到,公式照 docs/10-metrics.md
 * 里 Prometheus 侧的写法(`rate(HIT) / rate(all)`、桶之间线性插值),在浏览器里算。
 *
 * 不另开一个 JSON 指标接口:页面读的就是抓取器读的那份文本,两边不会各自演化出一套指标模型。
 */

export interface Sample {
  labels: Record<string, string>;
  value: number;
}

export interface Metric {
  /** 样本名。histogram 的样本落在 `<base>_bucket` / `_sum` / `_count` 上,所以这里存的是样本名 */
  name: string;
  /** `# TYPE` 声明的类型,来自 `<base>` 那一行;`_bucket` 之类的样本自己没有 TYPE */
  type: string;
  help: string;
  samples: Sample[];
}

/** 样本名 → 指标 */
export type Exposition = Map<string, Metric>;

/** `NaN` 与 `±Inf` 是合法样本值(`Number` 认前两个字符串,`+Inf` 要自己换) */
function parseValue(src: string): number {
  if (src === "+Inf") return Number.POSITIVE_INFINITY;
  if (src === "-Inf") return Number.NEGATIVE_INFINITY;
  return Number(src);
}

/**
 * 标签块 `a="1",b="2"`。不用正则:值里允许出现 `}`(证书域名、后端名都是用户写的字符串),
 * 也允许 `\"`、`\\`、`\n` 三种转义,得到 `}` 就停手的解析器会在这种值上把标签截断。
 */
function parseLabels(src: string): Record<string, string> {
  const out: Record<string, string> = {};
  let i = 0;
  while (i < src.length) {
    while (i < src.length && (src[i] === "," || src[i] === " ")) i += 1;
    const eq = src.indexOf("=", i);
    if (eq < 0) break;
    const key = src.slice(i, eq).trim();
    i = eq + 1;
    if (src[i] !== '"') break;
    i += 1;
    let value = "";
    while (i < src.length && src[i] !== '"') {
      if (src[i] === "\\" && i + 1 < src.length) {
        const next = src[i + 1];
        value += next === "n" ? "\n" : next;
        i += 2;
        continue;
      }
      value += src[i];
      i += 1;
    }
    i += 1; // 收尾的引号
    if (key) out[key] = value;
    while (i < src.length && src[i] === " ") i += 1;
  }
  return out;
}

/** 一行样本:`name{labels} value [时间戳]`。不是样本形状就返回 null(调用方跳过) */
function parseSample(line: string): { name: string; labels: Record<string, string>; value: number } | null {
  const nameEnd = line.search(/[\s{]/);
  const name = nameEnd < 0 ? line : line.slice(0, nameEnd);
  if (!name || !/^[a-zA-Z_:][a-zA-Z0-9_:]*$/.test(name)) return null;
  let rest = nameEnd < 0 ? "" : line.slice(nameEnd);
  let labels: Record<string, string> = {};
  if (rest.startsWith("{")) {
    // 找配对的收尾引号之后的那个 `}`:值里可能有 `}`
    let i = 1;
    let quoted = false;
    while (i < rest.length) {
      const c = rest[i];
      if (c === "\\") i += 2;
      else if (c === '"') {
        quoted = !quoted;
        i += 1;
      } else if (c === "}" && !quoted) break;
      else i += 1;
    }
    if (i >= rest.length) return null;
    labels = parseLabels(rest.slice(1, i));
    rest = rest.slice(i + 1);
  }
  const parts = rest.trim().split(/\s+/);
  if (!parts[0]) return null;
  const value = parseValue(parts[0]);
  if (Number.isNaN(value) && parts[0] !== "NaN") return null;
  return { name, labels, value };
}

/** 解析整篇文本暴露(Prometheus 文本格式 v0.0.4)。认不出的行直接跳过,不整篇作废 */
export function parseExposition(text: string): Exposition {
  const out: Exposition = new Map();
  const ensure = (name: string): Metric => {
    const found = out.get(name);
    if (found) return found;
    const fresh: Metric = { name, type: "", help: "", samples: [] };
    out.set(name, fresh);
    return fresh;
  };
  for (const raw of text.split("\n")) {
    const line = raw.trim();
    if (!line) continue;
    if (line.startsWith("#")) {
      const decl = /^#\s*(HELP|TYPE)\s+([^\s]+)(?:\s+(.*))?$/.exec(line);
      if (!decl) continue;
      const metric = ensure(decl[2]);
      if (decl[1] === "HELP") metric.help = decl[3] ?? "";
      else metric.type = decl[3] ?? "";
      continue;
    }
    const sample = parseSample(line);
    if (!sample) continue;
    const metric = ensure(sample.name);
    // 样本名带 `_bucket` 之类后缀时,类型挂在基名上,新指标继承它,调用方才查得到 histogram
    if (!metric.type) {
      for (const suffix of ["_bucket", "_sum", "_count"]) {
        if (sample.name.endsWith(suffix)) {
          const base = out.get(sample.name.slice(0, -suffix.length));
          if (base?.type) metric.type = base.type;
        }
      }
    }
    metric.samples.push({ labels: sample.labels, value: sample.value });
  }
  return out;
}

/** 标签集合的稳定身份:两次快照之间靠它认出「同一条时间序列」,顺序无关 */
export function labelsKey(labels: Record<string, string>): string {
  return Object.keys(labels)
    .toSorted()
    .map((k) => `${k}=${labels[k]}`)
    .join(",");
}

const matches = (labels: Record<string, string>, match?: Record<string, string>): boolean => {
  if (!match) return true;
  for (const [key, want] of Object.entries(match)) {
    if (want !== undefined && labels[key] !== want) return false;
  }
  return true;
};

/** 匹配到的样本值之和(gauge 用这个;counter 要的是两次之差,见 deltaPerSec) */
export function sumOf(ex: Exposition, name: string, match?: Record<string, string>): number {
  let total = 0;
  for (const sample of ex.get(name)?.samples ?? []) {
    if (!matches(sample.labels, match)) continue;
    if (Number.isFinite(sample.value)) total += sample.value;
  }
  return total;
}

/** 匹配到的每条序列(按标签身份),用于逐序列相减而不是逐序列相加后再相减 */
export function seriesValues(
  ex: Exposition,
  name: string,
  match?: Record<string, string>,
): Map<string, number> {
  const out = new Map<string, number>();
  for (const sample of ex.get(name)?.samples ?? []) {
    if (!matches(sample.labels, match)) continue;
    out.set(labelsKey(sample.labels), sample.value);
  }
  return out;
}

/** `<base>_bucket` 的累计计数,按 `le` 升序(`+Inf` 在最后)。`le` 解析不出来的桶丢掉 */
export function bucketsOf(
  ex: Exposition,
  base: string,
  match?: Record<string, string>,
): { le: number; count: number }[] {
  const found: { le: number; count: number }[] = [];
  for (const sample of ex.get(`${base}_bucket`)?.samples ?? []) {
    if (!matches(sample.labels, match)) continue;
    const le = sample.labels.le;
    if (le === undefined) continue;
    found.push({ le: le === "+Inf" ? Number.POSITIVE_INFINITY : Number(le), count: sample.value });
  }
  return found.toSorted((a, b) => a.le - b.le);
}

/** 一次抓取的快照:`at` 是本地毫秒,速率的分母就是它 */
export interface Snapshot {
  at: number;
  ex: Exposition;
}

/**
 * 一条序列在两次快照之间的增量。
 *
 * 计数器重启归零,所以 `next < prev` 不是错误而是重启:那次增量按 `next` 本身算(把 prev 当 0),
 * 宁可少算也不能算出负数。prev 里根本没有的序列(新站点、reload 之后才有的)同理。
 */
export function counterDelta(prev: Snapshot, next: Snapshot, name: string, match?: Record<string, string>): number {
  const before = seriesValues(prev.ex, name, match);
  let total = 0;
  for (const [key, value] of seriesValues(next.ex, name, match)) {
    if (!Number.isFinite(value)) continue;
    const was = before.get(key);
    total += was === undefined || value < was ? value : value - was;
  }
  return total;
}

/** 每秒增量;两次快照之间没有间隔(同一份数据被喂了两次)就是 0,而不是 Infinity */
export function deltaPerSec(prev: Snapshot, next: Snapshot, name: string, match?: Record<string, string>): number {
  const secs = (next.at - prev.at) / 1000;
  if (!(secs > 0)) return 0;
  return counterDelta(prev, next, name, match) / secs;
}

/**
 * 两次快照之间**落进各桶**的请求数(累计计数相减之后再差分)。
 *
 * 差分必须在相减之后做:桶是累计的,先差分再相减会把重启前那段的计数当成负数扣掉。
 */
export function histogramDelta(
  prev: Snapshot,
  next: Snapshot,
  base: string,
  match?: Record<string, string>,
): { le: number; count: number }[] {
  const secs = (next.at - prev.at) / 1000;
  if (!(secs > 0)) return [];
  // 按序列分别相减:多个站点共享同一组 le,把它们的累计值加起来再差分是对的,
  // 但重启只发生其中一条时得让那一条单独归零,所以逐序列算。
  const totals = new Map<number, number>();
  const prevBySeries = new Map<string, Map<number, number>>();
  for (const sample of prev.ex.get(`${base}_bucket`)?.samples ?? []) {
    if (!matches(sample.labels, match)) continue;
    const le = sample.labels.le;
    if (le === undefined) continue;
    const bound = le === "+Inf" ? Number.POSITIVE_INFINITY : Number(le);
    const key = labelsKey(sample.labels);
    const inner = prevBySeries.get(key) ?? new Map<number, number>();
    inner.set(bound, sample.value);
    prevBySeries.set(key, inner);
  }
  for (const sample of next.ex.get(`${base}_bucket`)?.samples ?? []) {
    if (!matches(sample.labels, match)) continue;
    const le = sample.labels.le;
    if (le === undefined) continue;
    const bound = le === "+Inf" ? Number.POSITIVE_INFINITY : Number(le);
    const was = prevBySeries.get(labelsKey(sample.labels))?.get(bound);
    const value = sample.value;
    const delta = was === undefined || value < was ? value : value - was;
    totals.set(bound, (totals.get(bound) ?? 0) + Math.max(0, delta));
  }
  const cumulative = [...totals.entries()]
    .filter(([bound]) => !Number.isNaN(bound))
    .toSorted((a, b) => a[0] - b[0]);
  const out: { le: number; count: number }[] = [];
  let below = 0;
  for (const [le, count] of cumulative) {
    out.push({ le, count: Math.max(0, count - below) });
    below = Math.max(below, count);
  }
  return out;
}

/**
 * 分位数,桶之间线性插值(Prometheus `histogram_quantile` 的算法)。
 *
 * 落进 `+Inf` 桶就返回 null:这个直方图只能说「超过 10s」,报一个具体数字是假装的。
 * 没有任何样本也返回 null,而不是 0 —— 空档期画 0 会看起来像「全都秒回」。
 */
export function quantile(buckets: { le: number; count: number }[], q: number): number | null {
  let total = 0;
  for (const bucket of buckets) total += Math.max(0, bucket.count);
  if (total <= 0) return null;
  const rank = q * total;
  let below = 0;
  let lower = 0;
  for (const bucket of buckets) {
    const count = Math.max(0, bucket.count);
    if (below + count >= rank) {
      if (!Number.isFinite(bucket.le)) return null;
      const span = bucket.le - lower;
      const inside = count > 0 ? (rank - below) / count : 0;
      return lower + span * inside;
    }
    below += count;
    lower = bucket.le;
  }
  return Number.isFinite(lower) ? lower : null;
}

/** 分母为 0 时返回 null(没有请求就没有比率),而不是 NaN 或 0% */
export function ratio(numerator: number, denominator: number): number | null {
  if (!(denominator > 0)) return null;
  return numerator / denominator;
}

/** 缓存 verdict 的分组:命中率的分母该不该含 BYPASS,在页面上要说清,所以两类分开算 */
export const CACHE_VERDICTS = {
  hit: "HIT",
  /** 参与缓存判断的请求(不含 BYPASS:BYPASS 是压根不该缓存的) */
  eligible: ["HIT", "MISS", "STALE", "REVALIDATED"] as const,
  all: ["HIT", "MISS", "STALE", "REVALIDATED", "BYPASS"] as const,
};
