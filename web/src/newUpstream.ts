/**
 * 「新建后端」往入口文件里插一个 `upstreams:` 条目。
 *
 * 为什么这要走一次特别的写入:一个后端是一个独立服务(带自己的健康检查),`upstreams.<name>` 在
 * `reload.rs` 的结构性指纹里,所以新增一个既不能热应用、又不该被 409 挡在门外 —— 那样页面上就
 * 永远建不出后端了。写入带 `X-Orbweb-Stage: 1`(见 `api/orbweb.ts` 的 `putConfig`),文件写得进去,
 * 生效要 `orbweb run --upgrade`,在那之前 `GET /sites` 会把它列在 `pending_upstreams` 里。
 */

import { appendEntry } from "./appendEntry";
import { quote } from "./newSite";

/** 一台后端;`weight` 不给就是 1(写出去时也不写,免得给文件添一行噪音) */
export interface NewUpstreamServer {
  addr: string;
  weight?: number;
}

export interface NewUpstream {
  name: string;
  servers: NewUpstreamServer[];
}

/**
 * 文件里的那几行(条目 2 空格、字段 4 空格,和 `sites:` 下的写法一样)。
 *
 * 一台都没写权重就收成一行 flow 风格 `servers: ["a", "b"]` —— 那是配置里最常见的形状;一旦有权重
 * 就必须展开成块,没权重的那几台仍用字符串写法(`ServerEntry` 是 untagged 的,两种都收)。
 */
export function upstreamBlock(upstream: NewUpstream): string {
  const lines = [`  ${quote(upstream.name)}:`];
  const weighted = upstream.servers.some((server) => server.weight);
  if (!weighted) {
    lines.push(`    servers: [${upstream.servers.map((server) => quote(server.addr)).join(", ")}]`);
    return `${lines.join("\n")}\n`;
  }
  lines.push("    servers:");
  for (const server of upstream.servers) {
    if (server.weight) {
      lines.push(`      - addr: ${quote(server.addr)}`, `        weight: ${server.weight}`);
    } else {
      lines.push(`      - ${quote(server.addr)}`);
    }
  }
  return `${lines.join("\n")}\n`;
}

/** 接在 `upstreams:` 段末尾;文件里还没有这一段就整段追加 */
export function appendUpstream(config: string, upstream: NewUpstream): string {
  return appendEntry(config, "upstreams", upstreamBlock(upstream));
}

/**
 * 只改那一个后端的 `h2`。`upstreams` 是名字打头的映射,所以条目是 `  <name>:` 那一行,字段在它下面
 * 缩进四格的那几行里 —— 换已有的 `h2:` 或在该条目末尾插一行,别的一个字不动(与
 * `listeners.ts` 的 `setListenH2` 同一套规矩)。
 *
 * 这个键是**热加载**的(不像 `listen[]` 那样要 `--upgrade`),所以写完就能生效;但它只在
 * `upstreams.<name>.tls: true` 时改行为:ALPN 是 TLS 的东西,明文后端走不了 h2。
 */
export function setUpstreamH2(text: string, name: string, h2: boolean): string {
  const lines = text.split("\n");
  const key = lines.findIndex((line) => line.startsWith("upstreams:"));
  if (key < 0) throw new Error("文件里没有 `upstreams:` 段");
  const needle = quote(name);
  const entryAt = lines.findIndex((line, index) => {
    if (index <= key || /^\s/.test(line) === false) return false;
    const body = line.trim();
    return body === `${needle}:` || (needle !== name && body === `${name}:`);
  });
  if (entryAt < 0) throw new Error(`文件里没有名为 \`${name}\` 的后端`);
  const entryIndent = lines[entryAt].length - lines[entryAt].trimStart().length;
  const fieldIndent = " ".repeat(entryIndent + 2);
  let lastField = entryAt; // 插在这个条目的最后一行之后,不把空行隔在中间
  for (let index = entryAt + 1; index < lines.length; index++) {
    const raw = lines[index];
    if (raw.trim() === "" || raw.trimStart().startsWith("#")) continue;
    const indent = raw.length - raw.trimStart().length;
    if (indent <= entryIndent) break;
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

/** 表单里的服务器 → 块里的那几行:地址去掉首尾空格,权重只在给了且不是 1 时保留 */
export function toServers(values: NewUpstreamServer[]): NewUpstreamServer[] {
  return values
    .map((server) => ({
      addr: server.addr.trim(),
      weight: server.weight && server.weight > 1 ? server.weight : undefined,
    }))
    .filter((server) => server.addr !== "");
}
