/**
 * 保存前的 diff 预览。
 *
 * 为什么要它:orbweb 的写接口是「整块替换 + 乐观锁」(docs/07-admin-api.md),表单里动一个键
 * 之后,用户按保存前必须看得见「这次会改掉哪几行」—— 尤其因为 YAML 里注释算内容,一次手滑
 * 把整块重排掉,损失的是别人写的注释。所以这里只算行级差异,不解析 YAML:解析过的东西再序列化
 * 就不是同一份文本了,而「改了哪几行」恰恰要按原文算。
 */

export type DiffKind = "same" | "add" | "del" | "gap";

export interface DiffRow {
  kind: DiffKind;
  text: string;
  /** 1 起的行号;`gap` 两侧都没有 */
  left: number | null;
  right: number | null;
}

export interface DiffView {
  rows: DiffRow[];
  added: number;
  removed: number;
  /** 文本一模一样:保存不会有任何变化,按钮该禁用 */
  unchanged: boolean;
}

/** LCS 的格子数上限:超过就整段当作「删光再加」,免得编辑一个 5000 行的入口文件时卡住 */
const MAX_CELLS = 4_000_000;

/** 末尾少一个换行不算一行的差异:`"a\n"` 与 `"a"` 都拆成 `["a"]`,渲染时按原文显示 */
const split = (text: string): string[] => (text === "" ? [] : text.replace(/\n$/, "").split("\n"));

/** 中间段的编辑序列(经典 LCS 回溯),行号从 0 起、相对各自的中段 */
function editScript(a: string[], b: string[]): DiffRow[] {
  if (a.length * b.length > MAX_CELLS) {
    // 行号照旧给,只是不再找公共子序列:整段当作「删光再加」,宁可啰嗦也别卡住
    return [
      ...a.map((text, i) => ({ kind: "del" as const, text, left: i, right: null })),
      ...b.map((text, j) => ({ kind: "add" as const, text, left: null, right: j })),
    ];
  }
  const n = a.length;
  const m = b.length;
  // dp[i][j] = a[i..] 与 b[j..] 的 LCS 长度。用一维表存不下回溯路径,所以是 (n+1)*(m+1) 的表。
  const dp = new Uint32Array((n + 1) * (m + 1));
  const at = (i: number, j: number) => i * (m + 1) + j;
  for (let i = n - 1; i >= 0; i--) {
    for (let j = m - 1; j >= 0; j--) {
      dp[at(i, j)] =
        a[i] === b[j] ? dp[at(i + 1, j + 1)] + 1 : Math.max(dp[at(i + 1, j)], dp[at(i, j + 1)]);
    }
  }
  const rows: DiffRow[] = [];
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    if (a[i] === b[j]) {
      rows.push({ kind: "same", text: a[i], left: i, right: j });
      i++;
      j++;
    } else if (dp[at(i + 1, j)] >= dp[at(i, j + 1)]) {
      rows.push({ kind: "del", text: a[i], left: i, right: null });
      i++;
    } else {
      rows.push({ kind: "add", text: b[j], left: null, right: j });
      j++;
    }
  }
  while (i < n) rows.push({ kind: "del", text: a[i], left: i++, right: null });
  while (j < m) {
    rows.push({ kind: "add", text: b[j], left: null, right: j });
    j++;
  }
  return rows;
}

/**
 * 行级 unified 视图:公共前后缀先切掉,中间段算 LCS,再只保留改动上下 `context` 行的内容,
 * 中间连续未改的行收成一行 `gap`(标出行号,不然「省略了 200 行」是省略了多少说不清)。
 */
export function diffLines(before: string, after: string, context = 3): DiffView {
  const a = split(before);
  const b = split(after);
  let start = 0;
  while (start < a.length && start < b.length && a[start] === b[start]) start++;
  let endA = a.length;
  let endB = b.length;
  while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) {
    endA--;
    endB--;
  }
  const head: DiffRow[] = a
    .slice(0, start)
    .map((text, i) => ({ kind: "same" as const, text, left: i, right: i }));
  const mid = editScript(a.slice(start, endA), b.slice(start, endB)).map((row) => ({
    ...row,
    left: row.left === null ? null : row.left + start,
    right: row.right === null ? null : row.right + start,
  }));
  const tail: DiffRow[] = a.slice(endA).map((text, i) => ({
    kind: "same" as const,
    text,
    left: endA + i,
    right: endB + i,
  }));
  const all = [...head, ...mid, ...tail];
  const added = all.filter((r) => r.kind === "add").length;
  const removed = all.filter((r) => r.kind === "del").length;
  if (added === 0 && removed === 0) {
    return { rows: [], added: 0, removed: 0, unchanged: true };
  }

  // 标出要留的行,然后按「留 / 不留」分段
  const keep: boolean[] = Array.from({ length: all.length }, () => false);
  all.forEach((row, index) => {
    if (row.kind === "same") return;
    for (let k = Math.max(0, index - context); k <= Math.min(all.length - 1, index + context); k++) {
      keep[k] = true;
    }
  });
  const rows: DiffRow[] = [];
  let skipped = 0;
  for (let index = 0; index < all.length; index++) {
    if (keep[index]) {
      if (skipped) {
        rows.push({ kind: "gap", text: `… 省略 ${skipped} 行 …`, left: null, right: null });
        skipped = 0;
      }
      rows.push(all[index]);
    } else {
      skipped++;
    }
  }
  if (skipped) {
    rows.push({ kind: "gap", text: `… 省略 ${skipped} 行 …`, left: null, right: null });
  }
  return { rows, added, removed, unchanged: false };
}
