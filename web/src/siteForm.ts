/**
 * 站点表单 ↔ 文件里那几行。
 *
 * 「编辑」弹窗是一张表单(和「新建站点」同一套字段),但写回走的是条目级接口
 * (`POST /check/site` + `PUT /sites/{name}`,docs/07-admin-api.md),那条接口要的是**整块文本**。
 * 所以这里做的是双向翻译,而且守一条规矩:**只重写真的变了的行** —— 表单只能表达四样东西
 * (`server_names`、`listen`、某一条 location 的 `path` 与它回什么),块里其余的键(`cache:`、
 * `response_headers:`、`index`、`autoindex`、`access:`…)以及注释、键顺序必须一个字都不动。
 * 这与后端 `edit.rs` 的口径一致:按行区间替换,绝不"解析再序列化"(那样注释就没了)。
 */

import { normalizePath, quote } from "./newSite";

/** 这一条 location 拿什么回:转后端、回静态目录、当 AI 网关,还是先回 404(与新建站点同一套) */
export type Serves = "upstream" | "root" | "ai" | "none";

/** `ai_proxy:` 那一块:表单只看得见这三个键,其余(`read_timeout` 之类)块里原样留着 */
export interface AiShape {
  /** 上游网关的根地址,`https://<域名>/<前缀>`;主机必须是域名,证书要能验 */
  baseUrl: string;
  /** 替换模式:发给上游的凭据取哪个环境变量。不给就是透传客户端那一份 */
  upstreamKeyEnv?: string;
  /** 客户端要带哪个环境变量里的密钥才算自家客户。不给就是谁都能用 */
  clientKeyEnv?: string;
}

/** 一条 location 在文件里的样子(表单只看得见这些) */
export interface LocationShape {
  /** 条目里的序号,从 0 起 */
  index: number;
  path: string;
  serves: Serves;
  upstream?: string;
  root?: string;
  ai?: AiShape;
}

/** 从块里读出来的东西:表单初值 + 「有几条 location」这个事实 */
export interface SiteShape {
  serverNames: string[];
  listen: string[];
  locations: LocationShape[];
  /** `- {name: …}` 那种单行写法:没有行可以改,表单用不了(与启停接口同一处口径) */
  flowStyle: boolean;
}

/** 表单的值 */
export interface SiteFormValues {
  serverNames: string[];
  listen: string[];
  /** 表单改的是第几条 location */
  location: number;
  path: string;
  serves: Serves;
  upstream?: string;
  root?: string;
  ai?: AiShape;
}

const KEY_RE = (key: string) => new RegExp(`^(\\s*)${key}:\\s*(.*)$`);

/** 去掉包裹的引号并还原 `\"`(`parseScalar` 的逆操作在 `quote` 里) */
function unquote(raw: string): string {
  const value = raw.trim();
  if (value.length >= 2 && (value.startsWith('"') || value.startsWith("'"))) {
    const last = value.lastIndexOf(value[0]);
    const inner = value.slice(1, last);
    return value.startsWith('"') ? inner.replaceAll('\\"', '"') : inner;
  }
  return value;
}

/** `[a, "b,c", d]` → ["a","b,c","d"];引号里的逗号不算分隔 */
function parseFlow(raw: string): string[] {
  const body = raw.trim().replace(/^\[/, "").replace(/\]$/, "");
  if (body.trim() === "") return [];
  const out: string[] = [];
  let current = "";
  let quoteChar = "";
  for (const ch of body) {
    if (quoteChar) {
      current += ch;
      if (ch === quoteChar) quoteChar = "";
      continue;
    }
    if (ch === '"' || ch === "'") {
      quoteChar = ch;
      current += ch;
      continue;
    }
    if (ch === ",") {
      out.push(unquote(current));
      current = "";
      continue;
    }
    current += ch;
  }
  out.push(unquote(current));
  return out.filter((item) => item !== "");
}

const indentOf = (line: string) => line.length - line.trimStart().length;

/** 列表型键(`server_names` / `listen`)的值:flow 一行,或者缩进下去的 `- xxx` 若干行 */
function readListKey(lines: string[], key: string, fieldIndent: number): string[] {
  const re = KEY_RE(key);
  for (let i = 0; i < lines.length; i += 1) {
    const hit = re.exec(lines[i]);
    if (!hit || hit[1].length !== fieldIndent) continue;
    const inline = hit[2].trim();
    if (inline.startsWith("[")) return parseFlow(inline);
    if (inline !== "") return [unquote(inline)];
    const out: string[] = [];
    for (let j = i + 1; j < lines.length; j += 1) {
      const line = lines[j];
      if (line.trim() === "" || line.trimStart().startsWith("#")) continue;
      if (indentOf(line) <= fieldIndent) break;
      const item = /^\s*-\s*(.*)$/.exec(line);
      if (item) out.push(unquote(item[1]));
    }
    return out;
  }
  return [];
}

/** 这个键占了哪几行(键行本身 + 缩进更深的后续行);找不到给 null */
function keyRange(lines: string[], key: string, fieldIndent: number): [number, number] | null {
  const re = KEY_RE(key);
  for (let i = 0; i < lines.length; i += 1) {
    const hit = re.exec(lines[i]);
    if (!hit || hit[1].length !== fieldIndent) continue;
    // 空行与注释不算结束:两条 location 之间常空一行,看见空行就停会把后面那几条丢掉。但**属于下一
    // 个键**的那句注释(缩进回到本层之后写的)不能跟着这个键一起被替换掉,所以记最后一个真内容行
    let end = i + 1;
    let lastContent = i + 1;
    while (end < lines.length) {
      const line = lines[end];
      if (line.trim() === "" || line.trimStart().startsWith("#")) {
        end += 1;
        continue;
      }
      if (indentOf(line) <= fieldIndent) break;
      end += 1;
      lastContent = end;
    }
    return [i, lastContent];
  }
  return null;
}

/** 条目自己的字段缩进:第一行 `- name:` 的缩进 + 2 */
function fieldIndentOf(lines: string[]): number {
  const first = lines.find((line) => line.trim() !== "") ?? "";
  return indentOf(first) + 2;
}

/** 条目从哪一行开始(第一行非空行) */
const entryStart = (lines: string[]) => lines.findIndex((line) => line.trim() !== "");

/** `locations:` 下面每一条 location 占的行区间 */
function locationRanges(lines: string[], fieldIndent: number): [number, number][] {
  const head = keyRange(lines, "locations", fieldIndent);
  if (!head) return [];
  const itemIndent = fieldIndent + 2;
  const out: [number, number][] = [];
  let start = -1;
  for (let i = head[0] + 1; i < head[1]; i += 1) {
    const line = lines[i];
    if (line.trim() === "" || line.trimStart().startsWith("#")) continue;
    if (indentOf(line) === itemIndent && line.trimStart().startsWith("- ")) {
      if (start >= 0) out.push([start, i]);
      start = i;
    }
  }
  if (start >= 0) out.push([start, head[1]]);
  return out;
}

/** 某条 location 里某个键的行(在该条目的行区间内) */
function locationKey(lines: string[], range: [number, number], key: string): { line: number; value: string } | null {
  const re = KEY_RE(key);
  for (let i = range[0]; i < range[1]; i += 1) {
    // 块式 YAML 的第一条键就写在 `- ` 那一行上(`- path: /`),所以那一行要把 `- ` 去掉再认键
    const text = i === range[0] ? lines[i].replace(/^(\s*)-\s+/, "$1  ") : lines[i];
    const hit = re.exec(text);
    if (hit) return { line: i, value: hit[2].trim() };
  }
  return null;
}

/** `parent:` 那个块里的子键(只认缩进比 `parent:` 更深、且还在本条 location 内的行) */
function nestedKey(lines: string[], range: [number, number], parent: string, key: string): string | null {
  const head = locationKey(lines, range, parent);
  if (!head) return null;
  const indent = indentOf(lines[head.line]);
  const re = KEY_RE(key);
  for (let i = head.line + 1; i < range[1]; i += 1) {
    const line = lines[i];
    if (line.trim() === "") continue;
    if (indentOf(line) <= indent) break;
    const hit = re.exec(line);
    if (hit) return hit[2].trim();
  }
  return null;
}

/** 读出 `ai_proxy:` 那一块 */
function readAi(lines: string[], range: [number, number]): AiShape | null {
  const baseUrl = nestedKey(lines, range, "ai_proxy", "base_url");
  if (baseUrl === null) return null;
  const upstreamKeyEnv = nestedKey(lines, range, "ai_proxy", "upstream_api_key_env");
  const clientKeyEnv = nestedKey(lines, range, "ai_proxy", "client_api_key_env");
  return {
    baseUrl: unquote(baseUrl),
    upstreamKeyEnv: upstreamKeyEnv === null ? undefined : unquote(upstreamKeyEnv),
    clientKeyEnv: clientKeyEnv === null ? undefined : unquote(clientKeyEnv),
  };
}

/** 读:文件里那几行 → 表单初值 */
export function readSiteForm(block: string): SiteShape {
  const lines = block.split("\n");
  const first = lines.find((line) => line.trim() !== "") ?? "";
  const flowStyle = /^\s*-\s*\{/.test(first);
  const fieldIndent = fieldIndentOf(lines);
  const locations = locationRanges(lines, fieldIndent).map((range, index) => {
    const path = locationKey(lines, range, "path");
    const upstream = locationKey(lines, range, "upstream");
    const root = locationKey(lines, range, "root");
    const ai = locationKey(lines, range, "ai_proxy") ? readAi(lines, range) : null;
    // 四条都没有的 location 也算 `none`(表单显示成「先回 404」),但只有真的改了才动它的行 ——
    // 它可能靠 `fallback`/`try_files` 之类的键回东西,那些表单看不见
    const serves: Serves = upstream ? "upstream" : root ? "root" : ai ? "ai" : "none";
    return {
      index,
      path: path ? unquote(path.value) : "/",
      serves,
      upstream: upstream ? unquote(upstream.value) : undefined,
      root: root ? unquote(root.value) : undefined,
      ai: ai ?? undefined,
    };
  });
  return { serverNames: readListKey(lines, "server_names", fieldIndent), listen: readListKey(lines, "listen", fieldIndent), locations, flowStyle };
}

/** 只重写真的变了的行:值一样就连引号写法一起留着 */
function setListKey(lines: string[], key: string, fieldIndent: string, next: string[], render: (items: string[]) => string): string[] {
  const current = readListKey(lines, key, fieldIndent.length);
  const same = current.length === next.length && current.every((item, i) => item === next[i]);
  const re = KEY_RE(key);
  const at = lines.findIndex((line) => {
    const hit = re.exec(line);
    return hit !== null && hit[1].length === fieldIndent.length;
  });
  if (same && at >= 0) {
    // 值没变:但如果原来是一行一个 `- x` 的写法,而表单把它读成同样的列表,也别去动它
    return lines;
  }
  const line = `${fieldIndent}${key}: ${render(next)}`.trimEnd();
  if (at < 0) {
    // 没有这个键:插在 `name:` 之后(有 `name:` 就插它下面,否则插在条目第一行之后)
    const nameAt = lines.findIndex((entry) => KEY_RE("name").test(entry));
    const insertAt = nameAt >= 0 ? nameAt + 1 : entryStart(lines) + 1;
    return [...lines.slice(0, insertAt), line, ...lines.slice(insertAt)];
  }
  const range = keyRange(lines, key, fieldIndent.length);
  if (!range) return lines;
  return [...lines.slice(0, range[0]), line, ...lines.slice(range[1])];
}

/** 把一条 location 的「回什么」换成 `upstream:` / `root:` / `ai_proxy:` / `return:` 那几行 */
function renderServes(indent: string, values: Pick<SiteFormValues, "serves" | "upstream" | "root" | "ai">): string[] {
  if (values.serves === "upstream") return [`${indent}upstream: ${quote(values.upstream ?? "")}`];
  if (values.serves === "root") return [`${indent}root: ${quote(values.root ?? "")}`];
  if (values.serves === "ai") return renderAi(indent, values.ai ?? { baseUrl: "" });
  return [`${indent}return:`, `${indent}  status: 404`, `${indent}  body: "no route for this path\\n"`];
}

/** 三个键逐个比。空串与「没这个键」算同一个意思:表单里清空了就是不再写那一行 */
function sameAi(a: AiShape | null, b: AiShape | null): boolean {
  if (a === null || b === null) return a === b;
  return (
    a.baseUrl === b.baseUrl &&
    (a.upstreamKeyEnv ?? "") === (b.upstreamKeyEnv ?? "") &&
    (a.clientKeyEnv ?? "") === (b.clientKeyEnv ?? "")
  );
}

/** 键的顺序与 `conf/full-example.yaml` 一致;两个环境变量名不给就不写那一行 */
function renderAi(indent: string, ai: AiShape): string[] {
  const lines = [`${indent}ai_proxy:`, `${indent}  base_url: ${quote(ai.baseUrl)}`];
  if (ai.upstreamKeyEnv) lines.push(`${indent}  upstream_api_key_env: ${quote(ai.upstreamKeyEnv)}`);
  if (ai.clientKeyEnv) lines.push(`${indent}  client_api_key_env: ${quote(ai.clientKeyEnv)}`);
  return lines;
}

/** 这一条 location 里属于「回什么」的行:`upstream:`、`root:`、`return:`/`ai_proxy:` 以及它们的子行 */
function servesLines(lines: string[], range: [number, number]): number[] {
  const drop: number[] = [];
  let inBlock = false;
  let blockIndent = 0;
  for (let i = range[0]; i < range[1]; i += 1) {
    const line = lines[i];
    if (line.trim() === "") continue;
    const indent = indentOf(line);
    if (inBlock) {
      if (indent > blockIndent) {
        drop.push(i);
        continue;
      }
      inBlock = false;
    }
    if (KEY_RE("upstream").test(line) || KEY_RE("root").test(line)) drop.push(i);
    else if (KEY_RE("return").test(line) || KEY_RE("ai_proxy").test(line)) {
      drop.push(i);
      inBlock = true;
      blockIndent = indent;
    }
  }
  return drop;
}

/** 写:表单值 → 新的那几行(只动 `server_names`、`listen`、被选中的那条 location) */
export function applySiteForm(block: string, values: SiteFormValues): string {
  const lines = block.split("\n");
  const fieldIndent = fieldIndentOf(lines);
  const pad = " ".repeat(fieldIndent);
  let next = setListKey(lines, "server_names", pad, values.serverNames, (items) => `[${items.map(quote).join(", ")}]`);
  next = setListKey(next, "listen", pad, values.listen, (items) => `[${items.join(", ")}]`);

  const ranges = locationRanges(next, fieldIndent);
  const range = ranges[Math.min(values.location, ranges.length - 1)];
  if (range) {
    const pathAt = locationKey(next, range, "path");
    // `- path: /` 那一行的 `- ` 占一格,和 `path` 对齐的键在 itemIndent + 2
    const keyIndent = " ".repeat(indentOf(next[range[0]]) + 2);
    const wantedPath = normalizePath(values.path);
    const currentServes: Serves = locationKey(next, range, "upstream")
      ? "upstream"
      : locationKey(next, range, "root")
        ? "root"
        : locationKey(next, range, "ai_proxy")
          ? "ai"
          : "none";
    const currentServesValue = currentServes === "upstream" ? unquote(locationKey(next, range, "upstream")!.value) : currentServes === "root" ? unquote(locationKey(next, range, "root")!.value) : "";
    const wantedValue = values.serves === "upstream" ? (values.upstream ?? "") : values.serves === "root" ? (values.root ?? "") : "";
    // AI 网关比的是三个键的值,逐个比:表单字段的顺序与文件里的键序不必一致,而没变就连引号写法
    // 一起留着(文件里 `base_url: https://…` 不带引号,渲染出来带,值相同就不该动它)
    const currentAi = currentServes === "ai" ? readAi(next, range) : null;
    const wantedAi = values.serves === "ai" && (values.ai?.baseUrl ?? "") !== "" ? (values.ai ?? null) : null;
    const aiChanged = !sameAi(currentAi, wantedAi);
    // 「回什么」没变就一个字都不动:换成 404 才需要写整块 `return:`,而那时才动行
    const servesChanged =
      currentServes !== values.serves ||
      (values.serves === "ai" ? aiChanged : values.serves !== "none" && currentServesValue !== wantedValue);
    // 「回什么」没变就一行都不许掉:`root:`/`upstream:`/`return:` 只有在真的要换掉时才删
    const drop = new Set(servesChanged ? servesLines(next, range) : []);
    const kept: string[] = [];
    for (let i = range[0]; i < range[1]; i += 1) {
      if (drop.has(i)) continue;
      const line = next[i];
      if (pathAt && i === pathAt.line) {
        // 前缀没变就原样留着这一行(连原来的引号写法与 `- ` 前缀一起)
        const hit = /(.*path:\s*)(.*)$/.exec(line)!;
        kept.push(unquote(hit[2]) === wantedPath ? line : `${hit[1]}${wantedPath}`);
        continue;
      }
      kept.push(line);
    }
    if (servesChanged) {
      // 新的「回什么」紧跟在 `path:` 之后 —— 与新建站点生成的顺序一致
      // `path` 常和 `- ` 写在同一行,认键时要允许那个前缀
      const pathIndex = kept.findIndex((line) => /^\s*(?:-\s+)?path:/.test(line));
      kept.splice(pathIndex + 1, 0, ...renderServes(keyIndent, values));
    }
    next = [...next.slice(0, range[0]), ...kept, ...next.slice(range[1])];
  }
  return next.join("\n");
}

/** 表单值与文件里那份是否等价(决定「写入」按钮亮不亮) */
export function siteFormUnchanged(block: string, values: SiteFormValues): boolean {
  const before = block.endsWith("\n") ? block : `${block}\n`;
  const after = applySiteForm(block, values);
  return (after.endsWith("\n") ? after : `${after}\n`) === before;
}
