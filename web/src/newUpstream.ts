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

/** 表单里的服务器 → 块里的那几行:地址去掉首尾空格,权重只在给了且不是 1 时保留 */
export function toServers(values: NewUpstreamServer[]): NewUpstreamServer[] {
  return values
    .map((server) => ({
      addr: server.addr.trim(),
      weight: server.weight && server.weight > 1 ? server.weight : undefined,
    }))
    .filter((server) => server.addr !== "");
}
