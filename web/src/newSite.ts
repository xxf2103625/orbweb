/**
 * 「新建站点」往入口文件里插一个 `sites:` 条目。
 *
 * Admin API 没有 `POST /sites`(docs/07-admin-api.md:新建与改名都走 `PUT /config`),所以页面
 * 必须自己把新块放到正确的位置 —— 直接 `text += block` 只在 `sites:` 恰好是文件最后一段时对,
 * 一旦后面还有别的顶层键就插错地方;而 YAML 里同一文档写两次 `sites:` 是重复字段,`check` 会拒。
 * 规则与后端 `edit.rs` 一致:按缩进找块尾,不解析再序列化(那会洗掉注释)。
 */

/** 一个 `sites:` 条目的最小可用形状:能路由起来的两三个键,其余留给用户在编辑器里加 */
export interface NewSite {
  name: string;
  serverNames: string[];
  listen: string[];
  /** 不给就是一个只回 404 的站点 */
  upstream?: string;
}

const quote = (value: string): string => `"${value.replaceAll('"', '\\"')}"`;

/** 生成文件里的那几行(缩进照 `sites:` 下的既有条目:条目 2 空格、字段 4 空格) */
export function siteBlock(site: NewSite): string {
  const lines = [
    `  - name: ${quote(site.name)}`,
    `    server_names: [${site.serverNames.map(quote).join(", ")}]`,
    `    listen: [${site.listen.join(", ")}]`,
    "    locations:",
    "      - path: /",
  ];
  if (site.upstream) {
    lines.push(`        upstream: ${quote(site.upstream)}`);
  } else {
    lines.push("        return:", "          status: 404", '          body: "no route for this path\\n"');
  }
  return `${lines.join("\n")}\n`;
}

/**
 * 把块插进 `sites:` 列表的末尾。
 *
 * 块尾 = `sites:` 之后第一个「顶格且不是注释/空行」的行(也就是下一个顶层键),插在它前面;
 * 文件里没有 `sites:` 就整段追加到末尾。
 */
export function appendSite(config: string, site: NewSite): string {
  const block = siteBlock(site);
  const lines = config.split("\n");
  const key = lines.findIndex((line) => line.startsWith("sites:"));
  if (key < 0) {
    const head = config === "" || config.endsWith("\n") ? config : `${config}\n`;
    return `${head}${head.trim() === "" ? "" : "\n"}sites:\n${block}`;
  }
  let end = lines.length;
  for (let i = key + 1; i < lines.length; i++) {
    const line = lines[i];
    if (line.trim() === "" || line.trimStart().startsWith("#")) continue;
    if (!/^\s/.test(line)) {
      end = i;
      break;
    }
  }
  // 回退掉块尾那些空行:新条目接在最后一个条目后面,段落之间的空行留给下一段
  while (end > key + 1 && lines[end - 1].trim() === "") end--;
  const tail = lines.slice(end);
  const rest = tail.length === 0 || tail[0].trim() === "" ? tail : ["", ...tail];
  const body = block.replace(/\n$/, "").split("\n");
  return [...lines.slice(0, end), ...body, ...rest].join("\n");
}
