import type { ConfigField, ConfigFieldGroup } from "./api/types";

/**
 * 配置说明页的纯函数:行内标记与搜索。
 *
 * 块级结构(章节、表格、列表、代码块)与字段行的锚点都是后端 `src/configdocs.rs` 算好的,
 * 这里只剩两件页面才需要的事:把一句话里的小标记变成元素,以及在字段行里搜。
 */

/** 章节锚点;字段分组的标题也用同一个前缀。 */
export const sectionAnchorId = (id: string): string => `sec-${id}`;

export type Segment =
  | { t: "text"; v: string }
  | { t: "code"; v: string }
  | { t: "strong"; v: string }
  | { t: "link"; v: string; href: string };

/** markdown 的行内标记:反引号、粗体、链接。两篇文档的正文只用到这三种。 */
const INLINE = /`([^`]+)`|\*\*([^*]+)\*\*|\[([^\]]+)\]\(([^)\s]+)\)/g;

/** 浏览器里点得开的链接才算链接。`docs/05-…` 这种仓库内相对路径在管理页里点不开,
 *  与其给一个死链,不如把路径本身显示出来 —— 人要的是知道去哪找那份文档。 */
const WEB_LINK = /^(https?:|mailto:|#)/i;

export function inlineSegments(text: string): Segment[] {
  const out: Segment[] = [];
  let last = 0;
  for (const m of text.matchAll(INLINE)) {
    const at = m.index ?? 0;
    if (at > last) out.push({ t: "text", v: text.slice(last, at) });
    if (m[1] !== undefined) out.push({ t: "code", v: m[1] });
    else if (m[2] !== undefined) out.push({ t: "strong", v: m[2] });
    else if (m[3] !== undefined && m[4] !== undefined) {
      out.push(
        WEB_LINK.test(m[4])
          ? { t: "link", v: m[3], href: m[4] }
          : { t: "code", v: `${m[3]} (${m[4]})` },
      );
    }
    last = at + m[0].length;
  }
  if (last < text.length) out.push({ t: "text", v: text.slice(last) });
  return out.length > 0 ? out : [{ t: "text", v: text }];
}

/** 摊平成一条目录:左栏要按「哪个键」排,而不是按分组排。 */
export interface FieldHit extends ConfigField {
  /** 所属分组,跳过去之前先保证那一段在页面上 */
  groupId: string;
  groupLabel: string;
}

export function flatten(groups: ConfigFieldGroup[]): FieldHit[] {
  const out: FieldHit[] = [];
  for (const g of groups) {
    for (const r of g.rows) {
      out.push({ ...r, groupId: g.id, groupLabel: g.label });
    }
  }
  return out;
}

/** 一条字段行里可以拿来搜的文字:路径、键名、类型、默认、取值、生效方式、所属小节。 */
function haystack(r: FieldHit): string {
  return `${r.path} ${r.key} ${r.kind} ${r.default} ${r.check} ${r.effect} ${r.groupLabel}`.toLowerCase();
}

/**
 * 搜字段。空格分词,全部命中才算命中(`cache max_ttl` 找的是缓存那节的 max_ttl,
 * 不是任一命中)。空查询返回全部 —— 左栏在没打字时就是一份键目录。
 */
export function searchFields(rows: FieldHit[], query: string): FieldHit[] {
  const terms = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (terms.length === 0) return rows;
  const scored: { r: FieldHit; rank: number }[] = [];
  for (const r of rows) {
    const hay = haystack(r);
    if (!terms.every((t) => hay.includes(t))) continue;
    const path = r.path.toLowerCase();
    const key = r.key.toLowerCase();
    const rank = terms.reduce((best, t) => {
      const r2 = path === t ? 0 : path.startsWith(t) ? 1 : key.startsWith(t) ? 2 : path.includes(t) ? 3 : 4;
      return Math.min(best, r2);
    }, 4);
    scored.push({ r, rank });
  }
  scored.sort((a, b) => a.rank - b.rank || a.r.path.localeCompare(b.r.path));
  return scored.map((s) => s.r);
}

/** 去掉 markdown 的反引号,给用户看的键名与路径都不带它。 */
export const plain = (s: string): string => s.replace(/`/g, "");

/** 「完整参考共 N 行(M KB)」那句用得上。 */
export const kilo = (bytes: number): string => `${Math.round(bytes / 1024)} KB`;

/**
 * 「取值与校验」那一列常常连着写论证。默认只给第一句(或前 120 字),其余收起来 ——
 * 这一页要回答的是「能填什么、改了要不要重启」,论证在完整参考里读。
 */
export function clipCheck(text: string, max = 120): { shown: string; rest: string } {
  const stop = text.indexOf("。");
  const edge = stop >= 0 ? stop + 1 : text.length;
  const shown = edge <= max ? edge : max;
  return { shown: text.slice(0, shown), rest: text.slice(shown) };
}

/** 生效方式只有三种,颜色照「要不要动进程」分:原地 / 换进程 / 必须换进程。 */
export const effectTone = (effect: string): "success" | "warning" | "error" => {
  if (effect.includes("热加载")) return "success";
  if (effect.includes("启动")) return "error";
  return "warning";
};
