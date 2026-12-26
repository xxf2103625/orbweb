/**
 * 往入口文件的某个顶层段里加一个条目。
 *
 * Admin API 没有「加一个站点」或「加一个后端」这种接口(`docs/07-admin-api.md`:新建走
 * `PUT /config`),所以页面必须自己把新块放到正确的位置 —— 直接 `text += block` 只在「那个段恰好
 * 是文件最后一段」时对,一旦后面还有别的顶层键就插错地方;而 YAML 里同一文档写两次 `sites:` 是
 * 重复字段,`check` 会拒。规则与后端 `edit.rs` 一致:按缩进找块尾,不解析再序列化(那会洗掉注释)。
 */

/**
 * 把 `block`(缩进照该段里的既有条目)接在 `section:` 段的末尾。
 *
 * 段尾 = `section:` 之后第一个「顶格且不是注释/空行」的行(也就是下一个顶层键),插在它前面;
 * 文件里没有这个段就整段追加到文件末尾。
 */
export function appendEntry(config: string, section: string, block: string): string {
  const lines = config.split("\n");
  const key = lines.findIndex((line) => line.startsWith(`${section}:`));
  if (key < 0) {
    const head = config === "" || config.endsWith("\n") ? config : `${config}\n`;
    return `${head}${head.trim() === "" ? "" : "\n"}${section}:\n${block}`;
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
  // 回退掉段尾那些空行:新条目接在最后一个条目后面,段落之间的空行留给下一段
  while (end > key + 1 && lines[end - 1].trim() === "") end--;
  const tail = lines.slice(end);
  const rest = tail.length === 0 || tail[0].trim() === "" ? tail : ["", ...tail];
  const body = block.replace(/\n$/, "").split("\n");
  return [...lines.slice(0, end), ...body, ...rest].join("\n");
}

/**
 * `section:` 段里已经写了哪些名字。
 *
 * 只认段里那些「缩进两格、`名字:`」的行 —— `upstreams:` 的键就是名字本身。这是给页面上「这名字已经
 * 有了」那句提示用的,不是校验:真正的重复由 `POST /check` 说(`duplicate upstream \`x\``)。
 * 引号包起来的键也算。
 */
export function definedEntries(config: string, section: string): string[] {
  const lines = config.split("\n");
  const key = lines.findIndex((line) => line.startsWith(`${section}:`));
  if (key < 0) return [];
  const names: string[] = [];
  for (const line of lines.slice(key + 1)) {
    if (line.trim() === "" || line.trimStart().startsWith("#")) continue;
    if (!/^\s/.test(line)) break;
    const match = /^ {2}("?)([^":#]+)\1:\s*(#.*)?$/.exec(line);
    if (match) names.push(match[2].trim());
  }
  return names;
}
