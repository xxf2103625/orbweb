/**
 * 「新建站点」往入口文件里插一个 `sites:` 条目。
 *
 * Admin API 没有 `POST /sites`(docs/07-admin-api.md:新建与改名都走 `PUT /config`),所以块的位置
 * 由页面决定 —— 放的规则在 `appendEntry.ts`,与后端 `edit.rs` 一致:按缩进找块尾,不解析再序列化
 * (那会洗掉注释)。
 */

import { appendEntry } from "./appendEntry";
import type { AiShape } from "./siteForm";

/** 一个 `sites:` 条目的最小可用形状:能路由起来的两三个键,其余留给用户在编辑器里加 */
export interface NewSite {
  name: string;
  serverNames: string[];
  listen: string[];
  /** 这条 location 的前缀,不给就是 `/`。`/api` 这种前缀要能填,否则「`/api` 转后端 + `/` 走静态」
   *  这种两行的结构就得建完之后手写 */
  path?: string;
  /** … 或者当 AI 网关(去掉本地前缀,换成 `base_url` 的路径前缀)… */
  ai?: AiShape;
  /** … 回源到这个后端 … */
  upstream?: string;
  /** … 或从这个目录回静态文件(`index` 的默认值就是 `index.html`/`index.htm`,所以不用写)… */
  root?: string;
  /** 都不给就是一个只回 404 的站点 */
}

export const quote = (value: string): string => `"${value.replaceAll('"', '\\"')}"`;

/**
 * 把用户填的前缀写成 YAML 里那个形状:必须有前导 `/`,末尾不留 `/`(`/` 本身除外)。
 * `path: /api/` 与 `path: /api` 在 orbweb 里是一回事,写出来只有一种,免得预览与文件对不上。
 */
export function normalizePath(path?: string): string {
  const trimmed = (path ?? "").trim();
  if (trimmed === "" || trimmed === "/") return "/";
  const withSlash = trimmed.startsWith("/") ? trimmed : `/${trimmed}`;
  // 前导也收一下:输入框把 `/` 摆在框外,手快的人还会再敲一个
  return withSlash.replace(/^\/+/, "/").replace(/\/+$/, "") || "/";
}

/** 生成文件里的那几行(缩进照 `sites:` 下的既有条目:条目 2 空格、字段 4 空格) */
export function siteBlock(site: NewSite): string {
  const lines = [
    `  - name: ${quote(site.name)}`,
    `    server_names: [${site.serverNames.map(quote).join(", ")}]`,
    `    listen: [${site.listen.join(", ")}]`,
    "    locations:",
    `      - path: ${normalizePath(site.path)}`,
  ];
  if (site.ai) {
    // 与站点表单写回的是同一个形状,键的顺序也一致:`ai_proxy` 生效要正常重启,写出来就得能直接读
    lines.push("        ai_proxy:", `          base_url: ${quote(site.ai.baseUrl)}`);
    if (site.ai.upstreamKeyEnv) lines.push(`          upstream_api_key_env: ${quote(site.ai.upstreamKeyEnv)}`);
    if (site.ai.clientKeyEnv) lines.push(`          client_api_key_env: ${quote(site.ai.clientKeyEnv)}`);
  } else if (site.upstream) {
    lines.push(`        upstream: ${quote(site.upstream)}`);
  } else if (site.root) {
    lines.push(`        root: ${quote(site.root)}`);
  } else {
    lines.push("        return:", "          status: 404", '          body: "no route for this path\\n"');
  }
  return `${lines.join("\n")}\n`;
}

/** 这个站点挂的监听口里有没有 TLS 口 —— 决定了「https 能不能用」这件事要不要提醒用户 */
export function hasTlsListener(listeners: { listen: string; tls: boolean }[], listen: string[]): boolean {
  const chosen = new Set(listen);
  return listeners.some((row) => row.tls && chosen.has(row.listen));
}

/** 把块插进 `sites:` 列表的末尾(位置的算法在 `appendEntry.ts`,新建后端走的是同一条) */
export function appendSite(config: string, site: NewSite): string {
  return appendEntry(config, "sites", siteBlock(site));
}
