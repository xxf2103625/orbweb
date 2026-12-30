/**
 * `listen:` 段:读出来、加一条、改一条的地址。
 *
 * 为什么这些在页面里动 YAML 而不是后端开一个 `PUT /listen/{id}`:监听口是**结构性**项 —— 一个口一个
 * pingora 服务,`Server::run(self)` 之后没有再登记服务的入口(`src/reload.rs` 的 `structural_parts`
 * 逐条给 `listen[]` 打指纹就是为了让热加载点名拒它)。所以这里的写必然是「写进文件、等
 * 重启服务」,与「新建后端」同一类 —— 那一个也是页面拼块 + `PUT /config` 带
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
  /**
   * `listen[].tls.h2`。没写就是默认的 `true`;不是 TLS 口就没有这个键(ALPN 是 TLS 的东西,
   * 明文口两种客户端都收),所以这里区分不出来的那一种是「明文口」,由 `tls` 说。
   */
  h2?: boolean;
  /** `h2:` 那一行(0 起);文件里没写就没有 */
  h2Line?: number;
  /**
   * `listen[].threads`:这个口点名要几个 worker 线程。没写就是 `undefined` —— 那**不是** 0,而是「摊
   * `server.threads` 剩下的那份」,摊法只有后端 `Config::worker_shares()` 说得准,所以这里不猜数。
   */
  threads?: number;
  /** `threads:` 那一行(0 起);文件里没写就没有 */
  threadsLine?: number;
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
  /** 只在显式给了数时写 `threads: N`(没写就是摊 `server.threads`,把摊出来的数写死才是噪音) */
  threads?: number;
}

/**
 * 默认两条:明文 80 与 TLS 443。新建弹窗的初值,也是「文件里一条 `listen:` 都没有」时一键建的两条 ——
 * 一个对外服务的监听口通常就这两个,剩下的都是特例。
 *
 * 名字里带端口:`listen[].id` 是站点的 `listen:` 要引用的东西,叫 `web` 看不出它听哪儿,叫 `80端口` 一眼
 * 就知道。中文可以用 —— 后端只查「非空」与「不重名」(`src/config.rs` 的 `duplicate listen id`),没有字符
 * 集限制,pingora 那边的服务名也不含它。唯一要记住的是改名等于换一条监听口(结构性),`sites[].listen:`
 * 里的引用得一起改,而且要 重启服务 才生效。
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
  // `tls:` 自己也可能是一段流式 `{cert: …, key: …, h2: false}`(`setListenH2` 就写这种),所以
  // 证书那几个键要先在里层找一遍 —— 不然页面写完自己就读不出这是个 TLS 口了
  const nested = /\btls:\s*\{([^{}]*)\}/.exec(inner);
  const tlsField = (key: string): string | undefined => {
    if (!nested) return undefined;
    const match = new RegExp(`(?:^|,)\\s*${key}:\\s*([^,]+)`).exec(nested[1]);
    return match ? unquote(match[1]) : undefined;
  };
  const cert = field("cert") ?? tlsField("cert");
  const key = field("key") ?? tlsField("key");
  const h2 = field("h2") ?? tlsField("h2");
  // `threads` 是条目自己的键,不会藏在 `tls:` 那一段里,所以只在外层找
  const threads = field("threads");
  return {
    id: field("id") ?? "",
    addr: field("addr") ?? "",
    tls: cert !== undefined,
    cert,
    key,
    h2: h2 === undefined ? undefined : h2 === "true",
    threads: threads !== undefined && /^\d+$/.test(threads) ? Number(threads) : undefined,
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
      item.h2 = inline.h2;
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
      const h2 = /^h2:\s*(.*)$/.exec(body);
      if (cert) current.cert = unquote(cert[1]);
      if (keyLine) current.key = unquote(keyLine[1]);
      if (h2) {
        current.h2 = h2[1].trim() === "true";
        current.h2Line = index;
      }
      continue;
    }
    if (body.startsWith("addr:")) current.addrLine = index;
    // `threads:` 与 `addr:` 同级(`tls:` 块里的那些行在上面那个分支就被拦下了)
    const threads = /^threads:\s*(\d+)/.exec(body);
    if (threads) {
      current.threads = Number(threads[1]);
      current.threadsLine = index;
    }
    inTls = readField(current, body);
    tlsIndent = indent;
  }
  return items.filter((item) => item.id !== "");
}

/** 那一条要写出去的那几行(条目缩进 2、字段 4,和文件里既有的写法一致) */
export function listenBlock(listener: NewListener): string {
  const lines = [`  - id: ${scalar(listener.id)}`, `    addr: ${scalar(listener.addr)}`];
  // 与 `h2` 同一口径:只有显式给了数才写这一行,没写就是「摊 `server.threads`」
  if (listener.threads !== undefined) lines.push(`    threads: ${listener.threads}`);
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

/**
 * 只改那一条的 `tls.h2`,与 [`setListenAddr`] 同一套规矩:邻居、注释、别的路一个字不动。
 *
 * 块式在 `tls:` 块里换那一行,没有就在块尾插一行(键序无所谓,插在 `cert`/`key` 之后最不打眼);
 * `tls: {cert: …, key: …}` 那种单行流式换的是那一段里的 `h2` 字段。明文口没有这个键,所以也不该
 * 有人来调它 —— 那样直接抛错,让页面上的按钮自己决定出不出。
 */
export function setListenH2(text: string, id: string, h2: boolean): string {
  const lines = text.split("\n");
  const span = spanOf(lines, id);
  if (span === null) throw new Error(`文件里没有 id 为 \`${id}\` 的监听口`);
  const flowAt = lines.findIndex(
    (raw, index) => index >= span.from && index < span.to && /\btls:\s*\{[^{}]*\}/.test(raw),
  );
  if (flowAt >= 0) {
    lines[flowAt] = lines[flowAt].replace(/\btls:\s*\{([^{}]*)\}/, (_all, innerFields: string) => {
      const fields = innerFields
        .split(",")
        .map((field) => field.trim())
        .filter((field) => field !== "" && !field.startsWith("h2:"));
      fields.push(`h2: ${h2}`);
      return `tls: {${fields.join(", ")}}`;
    });
    return lines.join("\n");
  }
  const tlsAt = lines.findIndex(
    (raw, index) => index >= span.from && index < span.to && /^\s*tls:\s*(?:#.*)?$/.test(raw),
  );
  if (tlsAt < 0) throw new Error(`监听口 \`${id}\` 没有 \`tls:\` 块,\`tls.h2\` 只在终止 TLS 的口上有意义`);
  const tlsIndent = lines[tlsAt].length - lines[tlsAt].trimStart().length;
  const fieldIndent = " ".repeat(tlsIndent + 2);
  let lastField = tlsAt; // 插在块的最后一行之后,而不是把空行隔在中间
  for (let index = tlsAt + 1; index < span.to; index++) {
    const raw = lines[index];
    if (raw.trim() === "" || raw.trimStart().startsWith("#")) continue;
    const indent = raw.length - raw.trimStart().length;
    if (indent <= tlsIndent) break;
    const existing = /^(\s*h2:\s*)(\S+)(\s*(?:#.*)?)$/.exec(raw);
    if (existing) {
      lines[index] = `${existing[1]}${h2}${existing[3]}`;
      return lines.join("\n");
    }
    lastField = index;
  }
  lines.splice(lastField + 1, 0, `${fieldIndent}h2: ${h2}`);
  return lines.join("\n");
}

/**
 * 只改那一条的 `threads:`,与 [`setListenAddr`]、[`setListenH2`] 同一套规矩:注释、`tls:` 块、邻居一个
 * 字不动。
 *
 * 块式已有那一行就换掉它(行尾注释留着),没有就插在 `addr:` 那一行之后 —— 那是这一条里唯一一定存在、
 * 缩进又一定算得准的锚点,而 `threads` 是条目自己的键,永远写在 `addr:` 的缩进上(`tls:` 块里那些更深的
 * 行不是这一条的)。流式写法改的是那一段里的字段:已有就换、没有就补在 `addr` 之后。传 `null` 是删掉
 * 这一行,回到「摊 `server.threads`」;本来就没写就一个字不动。
 */
export function setListenThreads(text: string, id: string, threads: number | null): string {
  const lines = text.split("\n");
  const span = spanOf(lines, id);
  if (span === null) throw new Error(`文件里没有 id 为 \`${id}\` 的监听口`);
  const flowAt = lines.findIndex(
    (raw, index) => index >= span.from && index < span.to && /^\s*-\s*\{/.test(raw),
  );
  if (flowAt >= 0) {
    const raw = lines[flowAt];
    // 键前面那段空白原样留着:文件里写的是 `, threads: 2` 就还是 `, threads: 3`,不该挤成 `,threads: 3`
    const field = /([,{])(\s*)threads:\s*[^,}]*/.exec(raw);
    if (field) {
      lines[flowAt] =
        threads === null
          ? raw
              .replace(/,\s*threads:\s*[^,}]*/, "") // `…, threads: 2}` → `…}`
              .replace(/\{\s*threads:\s*[^,}]*,\s*/, "{") // `{threads: 2, …}` → `{…}`:段首那种要连后面那个逗号一起吃掉
          : raw.replace(field[0], `${field[1]}${field[2]}threads: ${threads}`);
      return lines.join("\n");
    }
    if (threads === null) return text; // 没写过这一行,已经是「摊预算」了
    const addr = /\baddr:\s*"?[^",}]*"?/.exec(raw);
    if (addr === null) throw new Error(`监听口 \`${id}\` 没有 \`addr:\` 那一行`);
    lines[flowAt] = `${raw.slice(0, addr.index + addr[0].length)}, threads: ${threads}${raw.slice(addr.index + addr[0].length)}`;
    return lines.join("\n");
  }
  const addrAt = lines.findIndex(
    (raw, index) => index > span.from && index < span.to && /^\s*addr:/.test(raw),
  );
  if (addrAt < 0) throw new Error(`监听口 \`${id}\` 没有 \`addr:\` 那一行`);
  const indent = lines[addrAt].length - lines[addrAt].trimStart().length;
  for (let index = span.from + 1; index < span.to; index++) {
    const raw = lines[index];
    if (raw.length - raw.trimStart().length !== indent) continue; // `tls:` 块里的行比这更深
    const existing = /^(\s*threads:\s*)(\S+)(\s*(?:#.*)?)$/.exec(raw);
    if (existing === null) continue;
    if (threads === null) lines.splice(index, 1);
    else lines[index] = `${existing[1]}${threads}${existing[3]}`;
    return lines.join("\n");
  }
  if (threads === null) return text;
  lines.splice(addrAt + 1, 0, `${" ".repeat(indent)}threads: ${threads}`);
  return lines.join("\n");
}

/**
 * 那一条对外讲什么协议。明文口**只收 h1**:pingora 的 `HttpServerOptions.h2c` 默认关,orbweb 从未
 * 打开它,所以明文口收到 h2 连接预置是按坏请求行处理(实测回 `HTTP/1.1 400 Bad Request`,夹具
 * `clientsim/` 第 17 条钉住)。TLS 口看 `tls.h2`(没写 = 默认开)。
 */
export const protocolOf = (source: { tls: boolean; h2?: boolean }): string =>
  !source.tls ? "h1" : (source.h2 ?? true) ? "h2 + h1" : "只有 h1";

/**
 * 那一条的 worker 线程数该怎么念。摊出来的那个数只有后端知道(`Config::worker_shares`),所以这里
 * 永远说「摊 `server.threads`」而不编一个数 —— 编出来的数会和 `/status` 报的对不上,页面就说谎了。
 */
export const threadsLabel = (threads?: number): string =>
  threads === undefined ? "摊 server.threads" : `${threads} 个线程`;

/** 选监听口的下拉里那一条:名字 + 是不是 HTTPS + 它现在有几个 worker 线程(只读,要改去监听口页) */
export const listenerOption = (row: ListenerRow): string =>
  `${row.listen}${row.tls ? " · HTTPS" : ""} · ${row.threads} 线程`;

/** 文件里写的与此刻在听的对不上的一条 */
export interface PendingListener {
  id: string;
  /**
   * 「只在文件里」= 新加的,还没人听它;「改了地址」= 在听的是旧地址;「改了线程数」= 文件里点了名而
   * 这个口的 runtime 还不是那个数(`threads` 与 `addr` 同一类结构性项)。
   */
  kind: "added" | "moved" | "removed" | "threads";
  file?: string;
  live?: string;
  /** `kind: "threads"`:文件里 `threads:` 写的数 */
  fileThreads?: number;
  /** `kind: "threads"`:`/status` 报的这个口实际有的数 */
  liveThreads?: number;
}

/**
 * 差在哪:`/status.listeners[].addr` 是**这个进程正握着的那个 socket**,`listen:` 段是文件里写的。
 * 两者对不上就是「写了没生效」,要 重启服务。删掉的那一条要等重启才真的停 ——
 * 老 socket 还在听,这是最容易看漏的一条。
 */
export function pendingListeners(defs: ListenerDef[], live: ListenerRow[]): PendingListener[] {
  const out: PendingListener[] = [];
  for (const def of defs) {
    const row = live.find((l) => l.listen === def.id);
    if (row === undefined) {
      out.push({ id: def.id, kind: "added", file: def.addr });
      continue;
    }
    if (row.addr !== def.addr) out.push({ id: def.id, kind: "moved", file: def.addr, live: row.addr });
    // 只有文件里点了名才比得出来:没写 `threads:` 时该摊到几个,是后端 `worker_shares` 的事,这里不猜
    if (def.threads !== undefined && def.threads !== row.threads)
      out.push({ id: def.id, kind: "threads", fileThreads: def.threads, liveThreads: row.threads });
  }
  for (const row of live) {
    if (!defs.some((def) => def.id === row.listen)) out.push({ id: row.listen, kind: "removed", live: row.addr });
  }
  return out;
}
