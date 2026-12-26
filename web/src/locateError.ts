/**
 * 「这条校验错误在编辑器的第几行」。
 *
 * 后端不给行号:`Config` 是 serde 解析出来的结构,不保留 span,所以语义错误(`config.rs` 的
 * `validate`)只知道「哪个站点的第几条 location」「哪个值重复」,不知道它写在第几行。能定位的
 * 素材只有两种,都在句子里:
 *
 * - YAML 自己报的 `at line N column M`(实测:相对**被提交的那份文本** —— 站点编辑器里就是正文,
 *   配置页里就是整份文件,两处都与编辑器的行号槽一致)
 * - 结构路径与值:`site \`x\` location #0: unknown upstream \`nosuch\``、`sites[2]: duplicate field
 *   \`server_names\``、`upstream \`y\`: duplicate server \`127.0.0.1:9001\``
 *
 * 所以这里做的是**读句子 + 在正文里找行**。认不出来就返回 `null`,页面上那条错误不挂「第 N 行」
 * 按钮 —— 指错行比不指更糟,所以宁可不说。
 */

/** 一条错误在正文里的位置(行 1-based,列可能没有) */
export interface ErrorSpot {
  line: number;
  column?: number;
  /** 这个位置是怎么来的。`line` 是后端说的,其余是这里按句子在正文里找到的 —— 找到的可能是第一处
   *  而不是唯一一处,所以页面上要把依据写出来,不假装精确 */
  via: "line" | "path" | "value" | "key" | "subject";
}

/** 句子开头那个 `site \`x\`` / `upstream \`y\``:它是被说的东西,不是出错的那个字段 */
const SUBJECT = /^(?:site|upstream|listener|listen|server|cache)\s+`([^`]+)`/;

const backticked = (message: string): string[] => message.match(/`([^`\n]+)`/g)?.map((t) => t.slice(1, -1)) ?? [];

/** 像字段名(`server_names`),不像值(`echo`、`shop.test`、`127.0.0.1:9001`) */
const isKey = (token: string): boolean => /^[a-z_][a-z0-9_]*$/.test(token);

const lineStart = (lines: string[], line: number): number =>
  lines.slice(0, Math.max(0, line - 1)).reduce((n, text) => n + text.length + 1, 0);

const indentOf = (line: string): number => line.length - line.trimStart().length;

/** 值出现在哪一行:`upstream: nosuch`、`- 127.0.0.1:9001`、`[a.test, b.test]` 里的 `b.test` 都算 */
function findValue(lines: string[], value: string): number | null {
  // 值前后必须是边界(或引号、括号、逗号),否则 `api` 会命中 `path: /api` 这种无关行
  const re = new RegExp(`(?:^|[\\s["'{,])${value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}(?:$|[\\s"')\\]},])`);
  const at = lines.findIndex((line) => re.test(line));
  return at < 0 ? null : at + 1;
}

/** 键出现在哪一行:第一个 `key:` 开头的行(注释行不算) */
function findKey(lines: string[], key: string): number | null {
  const at = lines.findIndex((line) => {
    const trimmed = line.trimStart();
    return !trimmed.startsWith("#") && (trimmed.startsWith(`${key}:`) || trimmed.startsWith(`"${key}":`));
  });
  return at < 0 ? null : at + 1;
}

/**
 * `locations:` 段里第 K 个条目(0-based)的那一行。段不存在或 K 越界就是找不到。
 *
 * 只数比 `locations:` 更缩进的 `- ` 行,所以 location 自己写的 `cache:`、`access:` 里那些更深的
 * `- ` 不会被算进去(它们比这一条 location 的 dash 更深,而下一条 location 的 dash 恰好是基准)。
 */
export function nthListItem(lines: string[], key: string, index: number): number | null {
  const keyAt = lines.findIndex((line) => line.trimStart().startsWith(`${key}:`));
  if (keyAt < 0) return null;
  const keyIndent = indentOf(lines[keyAt] ?? "");
  let seen = 0;
  for (let i = keyAt + 1; i < lines.length; i += 1) {
    const line = lines[i] ?? "";
    if (line.trim() === "" || line.trimStart().startsWith("#")) continue;
    if (indentOf(line) <= keyIndent) break;
    if (!line.trimStart().startsWith("-")) continue;
    if (seen === index) return i + 1;
    seen += 1;
    // 进入这一条之后,更深缩进的 `- `(比如 `cache:` 下面的)不算同级的条目
    const itemIndent = indentOf(line);
    for (; i + 1 < lines.length; ) {
      const next = lines[i + 1] ?? "";
      if (next.trim() === "" || indentOf(next) > itemIndent) {
        i += 1;
        continue;
      }
      break;
    }
  }
  return null;
}

/**
 * 这条错误说的是正文的哪一行。
 *
 * `wholeFile` 只影响一件事:`at line N` 这个数字指的是「被提交的那份文本」。站点编辑器提交的是
 * 一个条目,配置页提交的是整份文件 —— 两边都等于编辑器里的行号。但保存(`PUT /sites/{name}`)失败
 * 时错误来自**整份文件**的校验,那个 N 可能落在正文之外,所以越界就不认它。
 */
export function locateError(text: string, message: string): ErrorSpot | null {
  const lines = text.replace(/\n$/, "").split("\n");
  if (lines.length === 0) return null;

  // libyaml 的两个数字不是一回事:`could not find expected ':' at line 8 column 1, while scanning
  // a simple key at line 7 column 1` —— 8 是扫描器放弃的地方(下一行),7 才是那个没写冒号的键。
  // 所以带 `while scanning …` 的那一句优先;它说的就是用户写坏的那一处。
  const at = /while scanning [^,]*?at line (\d+)(?: column (\d+))?/.exec(message) ?? /at line (\d+)(?: column (\d+))?/.exec(message);
  if (at) {
    const line = Number(at[1]);
    if (line >= 1 && line <= lines.length) {
      return { line, column: at[2] ? Number(at[2]) : undefined, via: "line" };
    }
    // 数字来自别的文本(比如保存时校验的是整份文件):不拿它骗人,继续按内容找
  }

  const tokens = backticked(message);
  const subject = SUBJECT.exec(message)?.[1];
  const rest = subject ? tokens.filter((t) => t !== subject) : tokens;

  // 每个 token 先当值找、再当键找,按句子里出现的顺序。不能先分两批:回源池的名字(`echo`)长得
  // 就像字段名,先按键找会漏掉 `upstream: echo` 那一行 —— 而那正是错误说的那一行。
  for (const token of rest) {
    const value = findValue(lines, token);
    if (value) return { line: value, via: "value" };
    if (isKey(token)) {
      const key = findKey(lines, token);
      if (key) return { line: key, via: "key" };
    }
  }
  // 值与键都找不到才用序号:`location #1` 说的是第 2 条 location,但那条里真正写坏的是它的
  // `upstream:` 那一行 —— 值命中更贴,所以序号是兜底(值找不到时才轮到它)。
  const location = /location #(\d+)/.exec(message);
  if (location) {
    const line = nthListItem(lines, "locations", Number(location[1]));
    if (line) return { line, via: "path" };
  }
  const indexed = /sites\[(\d+)\]/.exec(message);
  if (indexed) {
    const line = nthListItem(lines, "sites", Number(indexed[1]));
    if (line) return { line, via: "path" };
  }

  // 句子只点名了条目自己(`site \`x\`: needs \`server_names\`…`),那就指到它开头那一行
  if (subject) {
    const line = findValue(lines, subject);
    if (line) return { line, via: "subject" };
  }
  return null;
}

/** 那一行在正文里的字符区间,给 `setSelectionRange` 用 */
export function lineRange(text: string, line: number): { start: number; end: number } {
  const lines = text.replace(/\n$/, "").split("\n");
  const at = Math.min(Math.max(line, 1), Math.max(lines.length, 1));
  const start = lineStart(lines, at);
  return { start, end: start + (lines[at - 1] ?? "").length };
}

/** 定位依据的中文说法,挂在按钮的 title 上:依据不同,可信度不同 */
export const spotVia = (via: ErrorSpot["via"]): string =>
  ({
    line: "后端给了行号",
    path: "按错误里的序号(第几条 location / 第几个站点)找到",
    value: "按错误里点名的值找到,可能是第一次出现的那一处",
    key: "按错误里点名的字段找到",
    subject: "错误只点名了条目自己,指到它开头那一行",
  })[via];
