//! 管理页「配置说明」的数据源:两篇文档拼成一页,内容都不在这个文件里写。
//!
//! - `docs/17-config-guide.md` —— 给用户看的那篇:配置文件在哪、怎么改、改完怎么生效、值怎么写。
//! - `docs/03-config-reference.md` —— 字段全表。这里只取它的**表格**,按小节归并成「键 → 类型 /
//!   默认 / 取值 / 生效方式」;正文里的论证与边界讨论不进这一页,要读的人从「完整参考」进去。
//!
//! 之所以只取表格:字段表本身就是归一化的(每行一个键,列的含义固定),而散文会随时间积出
//! 与当前行为无关的叙述。管理页要回答的是「这个键干什么、改了要不要重启」,那正好是表格。

use serde::Serialize;
use std::sync::OnceLock;

/// 完整参考:字段全表的出处,也是页面上「完整参考」链接指向的那份。
pub const MARKDOWN: &str = include_str!("../docs/03-config-reference.md");
/// 页面上方那篇指南。
pub const GUIDE: &str = include_str!("../docs/17-config-guide.md");
/// 完整实例:每个可配字段出现一次,一行一句注释。它同时是 `conf/` 里那份真实文件,
/// 所以能被 `Config::load` 校验 —— 下面的测试就是拿这个防它过期。
pub const EXAMPLE: &str = include_str!("../conf/full-example.yaml");
/// 实例在仓库里的位置,页面上写出来让人知道改哪份。
pub const EXAMPLE_PATH: &str = "conf/full-example.yaml";

/// 交给页面的一整页:指南 + 按小节归并的字段表。
#[derive(Debug, Clone, Serialize)]
pub struct Page {
    /// 指南渲染成的章节。
    pub guide: Vec<Section>,
    /// 字段表,按 `docs/03` 的小节分组。
    pub groups: Vec<FieldGroup>,
    pub fields: usize,
    /// 「完整参考共 N 行」那句用的,免得页面里出现一个手写的数。
    pub reference_lines: usize,
    pub reference_bytes: usize,
    /// `conf/full-example.yaml` 的原文与它的路径,页面原样列成代码块。
    pub example: String,
    pub example_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FieldGroup {
    /// 稳定锚点前缀,行锚点由它派生。
    pub id: String,
    /// 小节标题原文,如 `` `server:` ``。
    pub title: String,
    /// 这个标题去掉反引号后的样子,目录里显示它。
    pub label: String,
    pub rows: Vec<FieldRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FieldRow {
    /// 小节补出来的完整路径,如 `server.grace_period`。
    pub path: String,
    /// 表格首列的键名。
    pub key: String,
    /// 类型列。
    pub kind: String,
    pub default: String,
    /// 取值与校验列。
    pub check: String,
    /// 生效方式列:热加载 / 正常重启 / 启动。
    pub effect: String,
    /// 页面里这一行的 DOM id。锚点在这里算好交出去,页面与索引就不会各写一套公式。
    pub anchor: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Section {
    /// 稳定锚点 `s<序号>`。
    pub id: String,
    pub title: String,
    /// `#` 的个数;开头那段没有标题的合成小节是 1。
    pub level: u8,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Block {
    /// 一个自然段(源文件里的换行按 markdown 折叠成一行)。
    Paragraph {
        text: String,
    },
    List {
        items: Vec<String>,
    },
    Code {
        lang: String,
        text: String,
    },
    /// `headers` 与每行 `rows[i]` 一一对应,长度相同(缺列补空,多列丢弃)。
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
}

/// 字段全表里抽出来的一行,分组之前先带着它来自哪一节。
#[derive(Debug, Clone)]
struct Entry {
    key: String,
    path: String,
    section_id: String,
    section_title: String,
    kind: String,
    default: String,
    check: String,
    effect: String,
}

#[derive(Debug, Clone)]
struct Doc {
    sections: Vec<Section>,
    entries: Vec<Entry>,
}

/// 整页数据。内容是编译期就定下来的两份文档,解析一次缓在这里。
pub fn page() -> Page {
    static PAGE: OnceLock<Page> = OnceLock::new();
    PAGE.get_or_init(build_page).clone()
}

fn build_page() -> Page {
    let reference = parse(MARKDOWN);
    let guide = parse(GUIDE);
    let mut groups: Vec<FieldGroup> = Vec::new();
    for entry in reference.entries {
        let position = groups
            .iter()
            .position(|g| g.id == entry.section_id)
            .unwrap_or_else(|| {
                groups.push(FieldGroup {
                    id: entry.section_id.clone(),
                    title: entry.section_title.clone(),
                    label: clean(&entry.section_title),
                    rows: Vec::new(),
                });
                groups.len() - 1
            });
        let group = &mut groups[position];
        let anchor = format!("{}-r{}", group.id, group.rows.len());
        group.rows.push(FieldRow {
            path: entry.path,
            key: entry.key,
            kind: entry.kind,
            default: entry.default,
            check: entry.check,
            effect: entry.effect,
            anchor,
        });
    }
    let fields = groups.iter().map(|g| g.rows.len()).sum();
    Page {
        guide: guide.sections,
        fields,
        groups,
        reference_lines: MARKDOWN.lines().count(),
        reference_bytes: MARKDOWN.len(),
        example: EXAMPLE.to_string(),
        example_path: EXAMPLE_PATH.to_string(),
    }
}

fn parse(md: &str) -> Doc {
    let lines: Vec<&str> = md.lines().collect();
    let mut sections: Vec<Section> = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    // 开头那段(# 标题与它下面的引言)也要有地方放。
    let mut current = Section {
        id: "s0".to_string(),
        title: String::new(),
        level: 1,
        blocks: Vec::new(),
    };
    let mut para: Vec<String> = Vec::new();
    let mut seq = 1usize;
    // 最近的 `##` 小节路径,用来给 `###` 补全前缀(`### locations[].cache` 在
    // `## sites[].locations[]` 底下 → `sites[].locations[].cache`)。
    let mut top_prefix = String::new();
    let mut prefix = String::new();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_end();
        let trimmed = line.trim_start();

        if let Some(lang) = trimmed.strip_prefix("```") {
            flush(&mut para, &mut current.blocks);
            let mut body = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                body.push(lines[i]);
                i += 1;
            }
            // 收尾的 ``` 也要吃掉,否则它会被当成正文。
            if i < lines.len() {
                i += 1;
            }
            current.blocks.push(Block::Code {
                lang: lang.trim().to_string(),
                text: body.join("\n"),
            });
            continue;
        }

        if let Some(hashes) = trimmed.strip_prefix('#') {
            let level = 1 + hashes.chars().take_while(|c| *c == '#').count() as u8;
            let title = trimmed[level as usize..].trim().to_string();
            if level >= 2 {
                flush(&mut para, &mut current.blocks);
                let section = std::mem::replace(
                    &mut current,
                    Section {
                        id: format!("s{seq}"),
                        title: title.clone(),
                        level,
                        blocks: Vec::new(),
                    },
                );
                seq += 1;
                let own = section_prefix(&title);
                if level == 2 {
                    prefix = own.clone();
                    top_prefix = own;
                } else {
                    prefix = join_prefix(&top_prefix, &own);
                }
                if !section.title.is_empty() || !section.blocks.is_empty() {
                    sections.push(section);
                }
            } else {
                // `# 标题` 本身不进正文:页面自己给标题。
                current.title = title;
            }
            i += 1;
            continue;
        }

        if trimmed.is_empty() {
            flush(&mut para, &mut current.blocks);
            i += 1;
            continue;
        }

        if trimmed.starts_with('|') && i + 1 < lines.len() && is_sep(lines[i + 1]) {
            flush(&mut para, &mut current.blocks);
            let headers = split_row(trimmed);
            i += 2;
            let mut rows: Vec<Vec<String>> = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                rows.push(normalize_row(
                    split_row(lines[i].trim_start()),
                    headers.len(),
                ));
                i += 1;
            }
            if headers.first().map(|h| h.as_str()) == Some("字段") {
                collect_entries(
                    &headers,
                    &rows,
                    &prefix,
                    &current.id,
                    &current.title,
                    &mut entries,
                );
            }
            current.blocks.push(Block::Table { headers, rows });
            continue;
        }

        if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            flush(&mut para, &mut current.blocks);
            let mut items: Vec<String> = Vec::new();
            while i < lines.len() {
                let raw = lines[i];
                let t = raw.trim_start();
                if t.starts_with("- ") || t.starts_with("* ") {
                    items.push(t[2..].trim().to_string());
                } else if !t.is_empty() && raw.starts_with(' ') && !items.is_empty() {
                    // 折行的续行:并到上一条,markdown 里它们是一句。
                    let last = items.len() - 1;
                    items[last].push(' ');
                    items[last].push_str(t);
                } else {
                    break;
                }
                i += 1;
            }
            current.blocks.push(Block::List { items });
            continue;
        }

        para.push(trimmed.to_string());
        i += 1;
    }
    flush(&mut para, &mut current.blocks);
    if !(current.title.is_empty() && current.blocks.is_empty()) {
        sections.push(current);
    }
    sections.retain(|s| !(s.title.is_empty() && s.blocks.is_empty()));

    Doc { sections, entries }
}

fn flush(para: &mut Vec<String>, blocks: &mut Vec<Block>) {
    if !para.is_empty() {
        blocks.push(Block::Paragraph {
            text: para.join(" "),
        });
        para.clear();
    }
}

/// 分隔行:`| --- | :-- |`。整行只有竖线、短横、冒号和空白,且至少有一根短横。
fn is_sep(line: &str) -> bool {
    let t = line.trim();
    t.contains('-') && t.starts_with('|') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// 拆一行表格。`\|` 是正文里的竖线(文档里有几处),不当列分隔。
fn split_row(line: &str) -> Vec<String> {
    let body = line.trim().trim_start_matches('|').trim_end_matches('|');
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '|' => {
                cells.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

/// 行列数对齐表头:缺的补空,多的丢掉。页面按列名取值,长度不齐会整列错位。
fn normalize_row(mut row: Vec<String>, width: usize) -> Vec<String> {
    row.truncate(width);
    row.resize(width, String::new());
    row
}

fn clean(cell: &str) -> String {
    cell.replace('`', "").trim().to_string()
}

/// 首列是不是一个键名:ASCII 标识符,允许 `.`、`[]`、`-`。校验规则表的首列是一句话,
/// 那里没有键,不收进索引。
fn is_keyish(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".[]-_".contains(c))
}

/// 小节标题里的路径部分:`### locations[].cache` → `locations[].cache`;
/// 「扩展名 → `Content-Type`」这种没有路径的返回空串。
fn section_prefix(title: &str) -> String {
    let t = clean(title);
    let head = t
        .split([' ', '(', '（', ':', '：'])
        .next()
        .unwrap_or("")
        .trim_end_matches(':')
        .to_string();
    if is_keyish(&head) {
        head
    } else {
        String::new()
    }
}

/// 把 `###` 的路径接到最近的 `##` 上。`## upstreams:` 底下的 `### health_check` 要变成
/// `upstreams.health_check`;而 `## sites[].locations[]` 底下的 `### locations[].cache`
/// 已经把父级最后一段重写了一遍,替掉它,别拼出 `sites[].locations[].locations[].cache`。
fn join_prefix(top: &str, own: &str) -> String {
    if own.is_empty() {
        return String::new();
    }
    if top.is_empty() || own.starts_with(top) {
        return own.to_string();
    }
    if let Some((head, _)) = own.split_once('.') {
        if let Some(base) = top.strip_suffix(head) {
            return format!("{base}{own}");
        }
    }
    format!("{top}.{own}")
}

fn qualify(prefix: &str, key: &str) -> String {
    if prefix.is_empty() || key.starts_with(&format!("{prefix}.")) || key == prefix {
        return key.to_string();
    }
    // 键自己已经带了小节那一段(`locations[].gzip` 表里的 `gzip.level`)就别再接一遍,
    // 否则拼出 `…gzip.gzip.level`。
    if let Some(tail) = prefix.rsplit('.').next() {
        let head = key.split('.').next().unwrap_or(key);
        if tail.trim_end_matches("[]") == head {
            return key.to_string();
        }
    }
    format!("{prefix}.{key}")
}

fn collect_entries(
    headers: &[String],
    rows: &[Vec<String>],
    prefix: &str,
    section_id: &str,
    section_title: &str,
    out: &mut Vec<Entry>,
) {
    // 列名在各张小表里写法不完全一样(`校验` / `校验与取值范围`、`生效` / `生效方式`),
    // 所以按关键词认,不按整串。
    let column = |words: &[&str]| {
        headers
            .iter()
            .position(|h| words.iter().any(|w| h.contains(w)))
    };
    let kind_col = column(&["类型"]);
    let default_col = column(&["默认"]);
    let check_col = column(&["校验", "取值"]);
    let effect_col = column(&["生效"]);
    // 一列都认不出来,这就不是字段表。docs/03 的「`0` 与「不写」」是「同一个键的两种写法怎么读」,
    // 列是「不写 / `0`」两栏;收进来会给每个键加一行四列全空的条目,左侧索引也就多出一个跳到空行的
    // 入口 —— 表名以「字段」开头不代表它在描述字段。
    if kind_col
        .or(default_col)
        .or(check_col)
        .or(effect_col)
        .is_none()
    {
        return;
    }
    let at = |col: Option<usize>, row: &[String]| {
        col.and_then(|c| row.get(c)).cloned().unwrap_or_default()
    };
    for row in rows {
        let key = clean(row.first().map(|s| s.as_str()).unwrap_or(""));
        if !is_keyish(&key) {
            continue;
        }
        out.push(Entry {
            path: qualify(prefix, &key),
            key,
            section_id: section_id.to_string(),
            section_title: section_title.to_string(),
            kind: at(kind_col, row),
            default: at(default_col, row),
            check: at(check_col, row),
            effect: at(effect_col, row),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page_data() -> &'static Page {
        static PAGE: OnceLock<Page> = OnceLock::new();
        PAGE.get_or_init(build_page)
    }

    fn row(path: &str) -> Option<&'static FieldRow> {
        page_data()
            .groups
            .iter()
            .flat_map(|g| &g.rows)
            .find(|r| r.path == path)
    }

    #[test]
    fn 索引里的路径带上所属小节() {
        // `## server:` 表里的 `threads`;`### locations[].cache` 在
        // `## sites[].locations[]` 底下,所以要补成完整路径。
        let threads = row("server.threads").expect("server.threads 不在字段表里");
        assert_eq!(threads.kind, "整数");
        assert!(
            threads.default.contains("DEFAULT_THREADS"),
            "默认列读错了:{}",
            threads.default
        );
        assert!(!threads.effect.is_empty(), "生效方式列是空的");
        assert!(!threads.check.is_empty(), "取值列是空的");
        let ttl = row("sites[].locations[].cache.max_ttl").expect("cache.max_ttl 不在字段表里");
        assert_eq!(ttl.effect, "热加载");
    }

    #[test]
    fn 小节路径不重复父级的最后一段() {
        // `## sites[].locations[]` 底下的 `### locations[].cache` 把父级最后一段重写了一遍,
        // 要替掉而不是接上去。
        assert!(
            page_data()
                .groups
                .iter()
                .flat_map(|g| &g.rows)
                .all(|r| !r.path.contains("locations[].locations[]")),
            "拼出了重复的 locations[]"
        );
        // `## upstreams:` 底下的小节要带上 `upstreams.`。
        assert!(
            page_data()
                .groups
                .iter()
                .flat_map(|g| &g.rows)
                .any(|r| r.path.starts_with("upstreams.health_check.")),
            "health_check 小节没接上 upstreams"
        );
    }

    #[test]
    fn 索引只收字段表不收校验规则表() {
        // 「触发 / 原文」那几张表首列是一句话,不该进字段表。
        assert!(
            page_data()
                .groups
                .iter()
                .flat_map(|g| &g.rows)
                .all(|r| is_keyish(&r.key) && r.key.is_ascii() && !r.key.contains(' '))
        );
        // 真收进来多少:字段全表有 169 个键,少到可疑就是解析坏了。
        assert!(
            page_data().fields > 120,
            "只解析出 {} 个字段",
            page_data().fields
        );
        // 「`0` 与「不写」」那张表的列是「不写 / `0`」——一列字段属性都认不出来,收进来就是每个键多
        // 一行四列全空的条目,左侧索引多一个跳到空行的入口。首列写得像键名,所以 `is_keyish` 拦不住。
        assert!(
            page_data()
                .groups
                .iter()
                .flat_map(|g| &g.rows)
                .all(|r| !(r.kind.is_empty()
                    && r.default.is_empty()
                    && r.check.is_empty()
                    && r.effect.is_empty())),
            "字段索引里出现了四列全空的条目:有一张不是字段表的表被收进来了"
        );
    }

    #[test]
    fn 行锚点唯一且带组前缀() {
        let mut anchors: Vec<&str> = Vec::new();
        for group in &page_data().groups {
            for (n, r) in group.rows.iter().enumerate() {
                assert_eq!(r.anchor, format!("{}-r{}", group.id, n));
                anchors.push(r.anchor.as_str());
            }
        }
        let total = anchors.len();
        anchors.sort_unstable();
        anchors.dedup();
        assert_eq!(anchors.len(), total, "锚点重复");
        assert_eq!(total, page_data().fields);
    }

    #[test]
    fn 行列数与表头对齐() {
        for doc in [parse(MARKDOWN), parse(GUIDE)] {
            for s in doc.sections {
                for b in s.blocks {
                    if let Block::Table { headers, rows } = b {
                        for r in rows {
                            assert_eq!(r.len(), headers.len(), "{} 有一段表格行长度不齐", s.title);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn 转义的竖线不算分列() {
        let d = parse("| 字段 | 说明 |\n| --- | --- |\n| `a` | `x \\| y` |\n");
        let Block::Table { rows, .. } = &d.sections[0].blocks[0] else {
            panic!("没解析出表格");
        };
        assert_eq!(rows[0][1], "`x | y`");
    }

    #[test]
    fn 代码块里的竖线不当表格() {
        let d = parse("```text\n| a | b |\n| --- | --- |\n| c | d |\n```\n");
        assert!(
            matches!(&d.sections[0].blocks[0], Block::Code { lang, text } if lang == "text"
                && text.contains("| a | b |")),
            "代码块被当成表格或吞掉了行: {:?}",
            d.sections[0].blocks
        );
    }

    #[test]
    fn 折行的段落与列表各自成块() {
        let d = parse("第一行\n接着写\n\n- 甲\n  续\n- 乙\n");
        assert!(
            matches!(&d.sections[0].blocks[0], Block::Paragraph { text } if text == "第一行 接着写")
        );
        assert!(
            matches!(&d.sections[0].blocks[1], Block::List { items } if items == &["甲 续".to_string(), "乙".to_string()])
        );
    }

    #[test]
    fn 整份参考解析出章节且锚点唯一() {
        let d = parse(MARKDOWN);
        assert!(d.sections.len() > 20, "章节少了:{}", d.sections.len());
        let mut ids: Vec<&str> = d.sections.iter().map(|s| s.id.as_str()).collect();
        let n = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), n, "锚点重复");
    }

    #[test]
    fn 完整实例通过校验() {
        use crate::config::Config;
        use crate::router::SiteTable;
        use crate::tls::{CertStore, install_site_certs};
        // 实例是仓库里的真文件,测试跑在包根目录,所以里面的相对路径都按仓库根解析。
        let cfg = Config::load(std::path::Path::new(EXAMPLE_PATH))
            .unwrap_or_else(|errors| panic!("{EXAMPLE_PATH} 校验不过:{errors:#?}"));
        let report = cfg.validate();
        assert!(
            report.errors.is_empty(),
            "{EXAMPLE_PATH} 有错误:{:#?}",
            report.errors
        );
        for l in &cfg.listen {
            SiteTable::build(&cfg, &l.id).unwrap_or_else(|errors| {
                panic!("{EXAMPLE_PATH} 建表失败(listener {}):{errors:#?}", l.id)
            });
        }
        install_site_certs(&cfg, &CertStore::empty())
            .unwrap_or_else(|errors| panic!("{EXAMPLE_PATH} 的证书读不出来:{errors:#?}"));
    }

    /// 路径的最后一段才是 YAML 里真正写的那个键(`server.cache.max_bytes` → `max_bytes`)。
    fn yaml_key(path: &str) -> String {
        path.rsplit('.').next().unwrap_or(path).replace("[]", "")
    }

    /// 实例里有没有把这个键当键用:逐行取 `:` 前面那截,去掉缩进与 `- ` 后比对。
    /// 注释行以 `#` 开头,不会被当成键。
    fn example_defines(key: &str) -> bool {
        EXAMPLE.lines().any(|line| {
            let t = line.trim_start().trim_start_matches('-').trim_start();
            match t.split_once(':') {
                Some((k, _)) => k.trim() == key,
                None => false,
            }
        })
    }

    #[test]
    fn 完整实例覆盖字段全表的每一个键() {
        let mut missing: Vec<&str> = Vec::new();
        for group in &page_data().groups {
            for r in &group.rows {
                let key = yaml_key(&r.path);
                if !example_defines(&key) {
                    missing.push(r.path.as_str());
                }
            }
        }
        assert!(
            missing.is_empty(),
            "{EXAMPLE_PATH} 里缺这些字段:{missing:#?}"
        );
    }

    #[test]
    fn 指南只讲用法不写踩坑() {
        // 这一条守的是口径:管理页要短,回答「怎么用、改了什么影响、要不要重启」,
        // 论证与历史留在 docs/03。指南长回去就该有人来把它剪短。
        let prose = GUIDE
            .lines()
            .scan(false, |in_code, line| {
                if line.starts_with("```") {
                    *in_code = !*in_code;
                }
                Some(if *in_code { "" } else { line })
            })
            .filter(|l| !l.is_empty())
            .count();
        assert!(prose <= 70, "指南正文已经 {} 行,该剪了", prose);
        for word in ["坑", "曾经", "实测", "推断"] {
            assert!(
                !GUIDE.contains(word),
                "指南里出现了「{word}」,那是参考文档的活"
            );
        }
        let titles: Vec<&str> = page_data().guide.iter().map(|s| s.title.as_str()).collect();
        assert!(
            titles.contains(&"配置文件在哪") && titles.contains(&"改了要不要重启"),
            "指南的小节不对: {titles:?}"
        );
        // 指南里的表不是字段表,不该混进字段分组。
        assert_eq!(page_data().reference_lines, MARKDOWN.lines().count());
        // 实例与页面同源:页面上那份就是文件里的字节。
        assert_eq!(page_data().example, EXAMPLE);
        assert_eq!(page_data().example_path, EXAMPLE_PATH);
    }
}
