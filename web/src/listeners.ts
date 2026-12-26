/**
 * `listen:` 段:读出来、加一条、改一条的地址。
 *
 * 为什么这些在页面里动 YAML 而不是后端开一个 `PUT /listen/{id}`:监听口是**结构性**项 —— 一个口一个
 * pingora 服务,`Server::run(self)` 之后没有再登记服务的入口(`src/reload.rs` 的 `structural_parts`
 * 逐条给 `listen[]` 打指纹就是为了让热加载点名拒它)。所以这里的写必然是「写进文件、等
 * `orbweb run --upgrade`」,与「新建后端」同一类 —— 那一个也是页面拼块 + `PUT /config` 带
 * `X-Orbweb-Stage`(见 `newUpstream.ts`)。改地址只换那一条的 `addr:` 一行,注释与邻居一个字不动。
 */

import { appendEntry } from "./appendEntry";
import { quote } from "./newSite";
import type { ListenerRow } from "./api/types";

/** 文件里定义的一条监听口 */
export interface ListenerDef {
  id: string;
  addr: string;
  tls: boolean;
  /** `listen[].tls.cert` / `key`;不是 TLS 口就没有 */
  cert?: string;
  key?: string;
  /** 那一条在文件里的第一行(0 起),「去配置页改那几行」滚过去用它 */
  line: number;
  /** `addr:` 那一行(0 起)。改地址动的就是这一行,页面上要说准是哪一行 */
  addrLine?: number;
}

/** 表单要写出去的一条 */
export interface NewListener {
  id: string;
  addr: string;
  tls: boolean;
  cert?: string;
  key?: string;
  /** 只在显式关掉时写 `h2: false`(默认就是 true,写出来是噪音) */
  h2?: boolean;
}

/**
 * 默认两条:明文 80 与 TLS 443。新建弹窗的初值,也是「文件里一条 `listen:` 都没有」时一键建的两条 ——
 * 一个对外服务的监听口通常就这两个,剩下的都是特例。
 *
 * 名字里带端口:`listen[].id` 是站点的 `listen:` 要引用的东西,叫 `web` 看不出它听哪儿,叫 `80端口` 一眼
 * 就知道。中文可以用 —— 后端只查「非空」与「不重名」(`src/config.rs` 的 `duplicate listen id`),没有字符
 * 集限制,pingora 那边的服务名也不含它。唯一要记住的是改名等于换一条监听口(结构性),`sites[].listen:`
 * 里的引用得一起改,而且要 `orbweb run --upgrade` 才生效。
 */
export const DEFAULT_LISTENERS: NewListener[] = [
  { id: "80端口", addr: "0.0.0.0:80", tls: false },
  { id: "443端口", addr: "0.0.0.0:443", tls: true },
];

const unquote = (raw: string): string => {
  const value = raw.trim();
  if (value.length > 1 && /^["'].*["']$/.test(value)) return value.slice(1, -1);
  return value;
};

/**
 * 路径之类的标量:能裸写就裸写(配置里 `cert: ../conf/certs/example.crt` 是常见形状),
 * 只有会被 YAML 误读的开头才加引号。
 */
const scalar = (value: string): string =>
  /^[-?:,[\]{}#&*!|>%@`"']/.test(value) || value.endsWith(":") || value.includes(": ") || value.includes(" #")
    ? quote(value)
    : value;

/** 单行流式写法 `- {id: web, addr: "127.0.0.1:80"}` */
const parseFlow = (body: string, line: number): ListenerDef => {
  const inner = body.replace(/^\{/, "").replace(/\}$/, "");
  const field = (key: string): string | undefined => {
    const match = new RegExp(`(?:^|,)\\s*${key}:\\s*([^,]+)`).exec(inner);
    return match ? unquote(match[1]) : undefined;
  };
  return {
    id: field("id") ?? "",
    addr: field("addr") ?? "",
    tls: field("cert") !== undefined,
    cert: field("cert"),
    key: field("key"),
    line,
    addrLine: line,
  };
};

/** 那一条里的一个字段。`tls:` 空值意味着材料在下面几行(那才算 TLS 口),写了 `null` 才是不 TLS */
function readField(item: ListenerDef, body: string): boolean {
  const id = /^id:\s*(.*)$/.exec(body);
  const addr = /^addr:\s*(.*)$/.exec(body);
  const tls = /^tls:\s*(.*)$/.exec(body);
  if (id) item.id = unquote(id[1]);
  else if (addr) item.addr = unquote(addr[1]);
  else if (tls) {
    const value = tls[1].trim();
    if (value === "" || value === "null" || value === "~") item.tls = value === "";
    else {
      item.tls = true;
      const inline = value.startsWith("{") ? parseFlow(value, item.line) : parseFlow(`{${value}}`, item.line);
      item.cert = inline.cert;
      item.key = inline.key;
    }
    return item.tls && value === "";
  } else return false;
  return false;
}

/**
 * 顶层 `listen:` 段里定义的每一条,按文件里的顺序。
 *
 * 块式与单行流式两种写法都认;`tls:` 后面跟着块就算 TLS 口,`tls: null` 不算。读不出来的行跳过就行
 * —— 真正的校验是 `POST /check`,这里只负责「页面上先摆出文件里有的东西」和「改的时候别改错行」。
 */
export function parseListeners(text: string): ListenerDef[] {
  const lines = text.split("\n");
  const key = lines.findIndex((line) => line.startsWith("listen:"));
  if (key < 0) return [];
  const items: ListenerDef[] = [];
  let itemIndent = 0;
  let tlsIndent = 0;
  let current: ListenerDef | null = null;
  let inTls = false;
  for (let index = key + 1; index < lines.length; index++) {
    const raw = lines[index];
    if (raw.trim() === "" || raw.trimStart().startsWith("#")) continue;
    if (!/^\s/.test(raw)) break; // 下一个顶层键,段到此为止
    const indent = raw.length - raw.trimStart().length;
    const body = raw.trim();
    if (body === "-" || body.startsWith("- ")) {
      itemIndent = indent;
      inTls = false;
      const inline = body.slice(1).trim();
      current = inline.startsWith("{") ? parseFlow(inline, index) : { id: "", addr: "", tls: false, line: index };
      items.push(current);
      // `- id: web` 是最常见的写法:第一个键就写在条目符那一行上,所以那一行的后半也得当字段读
      if (inline !== "" && !inline.startsWith("{")) {
        inTls = readField(current, inline);
        tlsIndent = indent + 2;
      }
      continue;
    }
    if (current === null) continue;
    if (indent <= itemIndent) continue;
    if (inTls && indent > tlsIndent) {
      const cert = /^cert:\s*(.*)$/.exec(body);
      const keyLine = /^key:\s*(.*)$/.exec(body);
      if (cert) current.cert = unquote(cert[1]);
      if (keyLine) current.key = unquote(keyLine[1]);
      continue;
    }
    if (body.startsWith("addr:")) current.addrLine = index;
    inTls = readField(current, body);
    tlsIndent = indent;
  }
  return items.filter((item) => item.id !== "");
}

/** 那一条要写出去的那几行(条目缩进 2、字段 4,和文件里既有的写法一致) */
export function listenBlock(listener: NewListener): string {
  const lines = [`  - id: ${scalar(listener.id)}`, `    addr: ${scalar(listener.addr)}`];
  if (listener.tls) {
    lines.push("    tls:");
    if (listener.cert) lines.push(`      cert: ${scalar(listener.cert)}`);
    if (listener.key) lines.push(`      key: ${scalar(listener.key)}`);
    if (listener.h2 === false) lines.push("      h2: false");
  }
  return `${lines.join("\n")}\n`;
}

/** 接在 `listen:` 段末尾;文件里还没有这一段就整段建出来 */
export function appendListen(text: string, listener: NewListener): string {
  return appendEntry(text, "listen", listenBlock(listener));
}

/** 那一条从 `- ` 那一行到下一条(或段末)为止的行号区间;找不到返回 null */
const spanOf = (lines: string[], id: string): { from: number; to: number; indent: number } | null => {
  const key = lines.findIndex((line) => line.startsWith("listen:"));
  if (key < 0) return null;
  let from = -1;
  let indent = 0;
  let end = lines.length;
  for (let index = key + 1; index < lines.length; index++) {
    const raw = lines[index];
    if (raw.trim() === "" || raw.trimStart().startsWith("#")) continue;
    if (!/^\s/.test(raw)) {
      end = index;
      break;
    }
    const body = raw.trim();
    if (body !== "-" && !body.startsWith("- ")) continue;
    // 名字可以带中文,也可以带 `.` 这类正则元字符,所以拼进 RegExp 之前先转义
    const needle = id.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const found = new RegExp(`(?:^\\{|[,{]\\s*|\\b)id:\\s*"?${needle}"?\\s*(?:[,}]|$)`).test(body);
    if (found) {
      from = index;
      indent = raw.length - raw.trimStart().length;
    } else if (from >= 0) {
      end = index;
      break;
    }
  }
  return from < 0 ? null : { from, to: end, indent };
};

/**
 * 只换那一条的 `addr:`。
 *
 * 块式换的是那一行本身,流式换的是那一段里的值;两种都保留原来的引号写法(文件里裸写的不会被
 * 改成带引号)。注释、`tls:` 块、邻居一个字不动 —— 与后端 `edit.rs` 同一套规矩。
 */
export function setListenAddr(text: string, id: string, addr: string): string {
  const lines = text.split("\n");
  const span = spanOf(lines, id);
  if (span === null) throw new Error(`文件里没有 id 为 \`${id}\` 的监听口`);
  for (let index = span.from; index < span.to; index++) {
    const raw = lines[index];
    const flow = /^(\s*-\s*\{.*?)(addr:\s*)("?)([^",}]+)\3((?:[,}].*)?)$/.exec(raw);
    if (flow) {
      lines[index] = `${flow[1]}${flow[2]}${flow[3]}${addr}${flow[3]}${flow[5]}`;
      return lines.join("\n");
    }
    const block = /^(\s*addr:\s*)("?)([^"\s#]+)\2(\s*(?:#.*)?)$/.exec(raw);
    if (block && index > span.from) {
      lines[index] = `${block[1]}${block[2]}${addr}${block[2]}${block[4]}`;
      return lines.join("\n");
    }
  }
  throw new Error(`监听口 \`${id}\` 没有 \`addr:\` 那一行`);
}

/** 文件里写的与此刻在听的对不上的一条 */
export interface PendingListener {
  id: string;
  /** 「只在文件里」= 新加的,还没人听它;「改了地址」= 在听的是旧地址 */
  kind: "added" | "moved" | "removed";
  file?: string;
  live?: string;
}

/**
 * 差在哪:`/status.listeners[].addr` 是**这个进程正握着的那个 socket**,`listen:` 段是文件里写的。
 * 两者对不上就是「写了没生效」,要 `orbweb run --upgrade`。删掉的那一条要等重启才真的停 ——
 * 老 socket 还在听,这是最容易看漏的一条。
 */
export function pendingListeners(defs: ListenerDef[], live: ListenerRow[]): PendingListener[] {
  const out: PendingListener[] = [];
  for (const def of defs) {
    const row = live.find((l) => l.listen === def.id);
    if (row === undefined) out.push({ id: def.id, kind: "added", file: def.addr });
    else if (row.addr !== def.addr) out.push({ id: def.id, kind: "moved", file: def.addr, live: row.addr });
  }
  for (const row of live) {
    if (!defs.some((def) => def.id === row.listen)) out.push({ id: row.listen, kind: "removed", live: row.addr });
  }
  return out;
}
