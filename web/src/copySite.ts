/**
 * 「复制站点」要改的那几行 YAML。
 *
 * 副本不是重新生成的站点,是**原文的一份复印件**:`GET /sites/{name}` 给的就是文件里的那几行,
 * 注释、写法(流式还是块式)、顺序都跟着走,只换 `name:`(和 Host,如果用户填了)。理由与
 * `docs/07-admin-api.md` 里「编辑一个站点不重写整份文件」是同一条:别人写的注释不是我们的注释,
 * 复制的时候不该顺手洗掉。
 *
 * 副本写进的是**入口文件**(`PUT /config` 只写它),原条目可能在 `include` 的分片里 —— 所以块要
 * 按入口文件里 `sites:` 的条目缩进重新对齐,否则 YAML 里同一个序列出现两种缩进,`check` 会拒。
 */

import { appendEntry } from "./appendEntry";
import { quote } from "./newSite";

/** 副本要改的东西 */
export interface SiteCopy {
  /** 新站点的名字;重名由 `POST /check` 说(`duplicate site \`x\``),页面上先自己拦一道 */
  name: string;
  /** 填了才改 Host。不给或空数组就是沿用原条目写的那些 —— 删掉 Host 是「变成兜底站点」,
   *  那是编辑页里要 deliberate 的事,不该是「把框清空」的副作用 */
  serverNames?: string[];
}

/** 值原来带不带引号,新的就带不带;裸写的名字只在不是「一眼能认出的标量」时加引号 */
function keepStyle(old: string, value: string): string {
  // 调用方已经渲染好的 YAML(`[a, b]`)不能再套引号,那是把列表写成了一个字符串
  if (/^\s*[[{]/.test(value)) return value;
  const trimmed = old.trim();
  if (trimmed.startsWith('"')) return quote(value);
  if (trimmed.startsWith("'")) return `'${value.replaceAll("'", "''")}'`;
  return /^[\w.-]+$/.test(value) ? value : quote(value);
}

/** 值后面那个 `#` 注释从哪儿开始:引号里的 `#` 不算,`\` 转义的引号也不算 */
function commentAt(value: string): number {
  let quoteChar = "";
  for (let i = 0; i < value.length; i += 1) {
    const c = value[i] ?? "";
    if (quoteChar) {
      if (quoteChar === '"' && c === "\\") i += 1;
      else if (c === quoteChar) quoteChar = "";
      continue;
    }
    if (c === '"' || c === "'") quoteChar = c;
    else if (c === "#" && (i === 0 || /\s/.test(value[i - 1] ?? ""))) return i;
  }
  return -1;
}

/** `key:` 在这行的哪儿(认 `- name: x` 与 `- &anc name: x` 那种把 dash、锚点写在键前面的条目),没有就 -1 */
function keyAt(line: string, key: string): number {
  const trimmed = line.trimStart();
  const lead = line.length - trimmed.length;
  const dash = /^-\s+/.exec(trimmed);
  let at = trimmed === "-" ? trimmed.length : dash ? dash[0].length : 0;
  // 锚点是条目自己的前缀,不算键的一部分
  const anchor = /^&\S+\s+/.exec(trimmed.slice(at));
  if (anchor) at += anchor[0].length;
  return trimmed.slice(at).startsWith(`${key}:`) ? lead + at + key.length + 1 : -1;
}

const indentOf = (line: string): number => line.length - line.trimStart().length;

/** 把 `lines[i]` 上那个键的标量值换掉,行尾注释原样留着 */
function setScalar(lines: string[], i: number, key: string, value: string): void {
  const line = lines[i] ?? "";
  const at = keyAt(line, key);
  const head = line.slice(0, at);
  const rest = line.slice(at);
  const comment = commentAt(rest);
  const old = comment < 0 ? rest : rest.slice(0, comment);
  // 注释前面那段空白是原文的,别把它挤成一个空格
  let tail = "";
  if (comment >= 0) {
    let from = comment;
    while (from > 0 && /\s/.test(rest[from - 1] ?? "")) from -= 1;
    tail = rest.slice(from);
  }
  lines[i] = `${head} ${keepStyle(old, value)}${tail}`;
}

const flowRe = (key: string) =>
  new RegExp(`(^|[{,\\s])${key}:[ \\t]*("[^"]*"|'[^']*'|\\[[^\\]]*\\]|[^,}\\s][^,}]*)`);

/** 单行流式条目 `- { name: "one", listen: [web] }` 里换值 */
function setFlow(line: string, key: string, value: string): string {
  const re = flowRe(key);
  if (!re.test(line)) return line;
  return line.replace(re, (_all, lead: string, old: string) => `${lead}${key}: ${keepStyle(old, value)}`);
}

/** 单行流式条目里加一个本来没有的键:追加到 `}` 前面,映射里顺序不说明什么 */
function addFlowKey(line: string, key: string, value: string): string {
  return line.replace(/\s*\}\s*$/, `, ${key}: ${value} }`);
}

const hostsValue = (hosts: string[]): string => `[${hosts.map(quote).join(", ")}]`;

/**
 * 条目里 `server_names:` 占哪几行(块式写法它是可能跨行的:值空着,下面挂 `- host` 若干行)。
 * 找不到就返回 `name:` 那一行的位置与零行宽,调用方据此在它后面插一行。
 */
function hostsSpan(lines: string[], nameIndex: number): { start: number; count: number; indent: number } {
  // 同级字段的缩进 = `name:` 这个键自己所在的列。`- name: one` 与「dash 单独一行、键在下面」
  // 两种写法算出来都是同一列,拿条目 dash 的缩进当基准会在后一种里立刻以为出了条目。
  const fieldIndent = keyAt(lines[nameIndex] ?? "", "name") - "name:".length;
  for (let i = nameIndex + 1; i < lines.length; i += 1) {
    const line = lines[i] ?? "";
    if (line.trim() === "" || line.trimStart().startsWith("#")) continue;
    if (indentOf(line) < fieldIndent) break; // 出了这个条目
    const at = keyAt(line, "server_names");
    if (at < 0) continue;
    const hasValue = line.slice(at).trim() !== "";
    let count = 1;
    if (!hasValue) {
      // 值在下面:那些比这个键更缩进的行(含夹在中间的注释)都是它的,一起换掉
      const keyIndent = indentOf(line);
      while (i + count < lines.length) {
        const next = lines[i + count] ?? "";
        if (next.trim() === "" || indentOf(next) <= keyIndent) break;
        count += 1;
      }
    }
    return { start: i, count, indent: indentOf(line) };
  }
  return { start: nameIndex, count: 0, indent: fieldIndent };
}

/** 条目第一行上的 `&anchor` 要去掉:一个文件里两个同名锚点是 YAML 错误,而副本不打算冒充原条目 */
function dropAnchor(line: string): string {
  return line.replace(/^(\s*-\s+)&\S+\s*/, (_all, dash: string) => dash).replace(/\s+$/, "");
}

/**
 * 复制一个 `sites:` 条目:换名字(和 Host),别的字不动。
 *
 * 抛错只在「这几行里根本没有 `name:`」的时候 —— 那说明拿到的不是一个个条目,静默改一半比报错贵。
 */
export function copyBlock(block: string, copy: SiteCopy): string {
  const body = block.replace(/\n+$/, "");
  const lines = body.split("\n");
  // 先摘锚点再找键:`- &shop name: x` 那种写法,锚点没摘就找不到 `name:`
  lines[0] = dropAnchor(lines[0] ?? "");
  const named = lines.findIndex((line) => keyAt(line, "name") >= 0);
  // 流式条目 `- { name: one, … }`(编辑器爱这么写,也可能跨成几行):键不在行首,按行找键会把
  // 值后面那个逗号一起换掉,写回去就不是 YAML 了。所以整块按流式改。
  const flow = /\{\s/.test(lines[0] ?? "");
  if (!flow && named < 0) throw new Error("这几行里没有 `name:`,不像一个站点条目");
  if (flow) {
    if (!flowRe("name").test(body)) throw new Error("这几行里没有 `name:`,不像一个站点条目");
    let out = setFlow(lines.join("\n"), "name", copy.name);
    const hosts = copy.serverNames ?? [];
    if (hosts.length > 0) {
      out = flowRe("server_names").test(out)
        ? setFlow(out, "server_names", hostsValue(hosts))
        : addFlowKey(out, "server_names", hostsValue(hosts));
    }
    return `${out}\n`;
  }
  setScalar(lines, named, "name", copy.name);
  const hosts = copy.serverNames ?? [];
  if (hosts.length > 0) {
    const span = hostsSpan(lines, named);
    const line = `server_names: ${hostsValue(hosts)}`;
    if (span.count === 0) lines.splice(span.start + 1, 0, `${" ".repeat(span.indent)}${line}`);
    else lines.splice(span.start, span.count, `${" ".repeat(span.indent)}${line}`);
  }
  return `${lines.join("\n")}\n`;
}

/**
 * 入口文件里 `sites:` 的条目缩进(那个 `-` 在第几列)。没有条目就按本项目的写法 2 空格。
 */
export function sitesItemIndent(config: string): number {
  const lines = config.split("\n");
  const key = lines.findIndex((line) => line.startsWith("sites:"));
  if (key < 0) return 2;
  for (const line of lines.slice(key + 1)) {
    if (line.trim() === "" || line.trimStart().startsWith("#")) continue;
    // 条目与 `sites:` 同缩进(YAML 允许)也是条目;顶格的 `-` 之后才是别的键
    if (indentOf(line) > 0 || line.trimStart().startsWith("-")) return indentOf(line);
    break;
  }
  return 2;
}

/** 整块平移缩进:分片里的条目抄进入口文件时,`sites:` 的条目缩进可能不一样 */
export function reindent(block: string, indent: number): string {
  const lines = block.replace(/\n+$/, "").split("\n");
  const first = lines.find((line) => line.trim() !== "");
  const from = indentOf(first ?? "");
  const delta = indent - from;
  const moved = lines.map((line) => {
    if (line.trim() === "") return line;
    if (delta > 0) return `${" ".repeat(delta)}${line}`;
    if (delta < 0) return line.slice(Math.min(-delta, indentOf(line)));
    return line;
  });
  return `${moved.join("\n")}\n`;
}

/** 加了副本的整份入口文件:块按那个文件里 `sites:` 的条目缩进对齐,接在段尾(位置的算法在
 *  `appendEntry.ts`,新建站点与新建后端走的是同一条) */
export function copyInto(config: string, block: string, copy: SiteCopy): string {
  return appendEntry(config, "sites", reindent(copyBlock(block, copy), sitesItemIndent(config)));
}
