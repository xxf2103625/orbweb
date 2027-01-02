//! `orbweb from-nginx`: read an nginx configuration, draft the orbweb one, and **name every
//! directive that did not survive the trip**.
//!
//! The second half of that sentence is the whole point. A converter that quietly drops
//! `auth_basic`, `if ($http_x) { … }` or `proxy_ssl_verify off` produces a draft that looks
//! complete and serves the world an open door; the operator finds out from a customer, not from a
//! warning. So every directive we cannot translate becomes a [`Note`] carrying the line it was
//! found on, and `--strict` makes the exit status depend on it.
//!
//! Two kinds of note:
//!
//! - [`Kind::Unsupported`] — nothing in the draft corresponds to it. The text says what to do
//!   instead (usually which orbweb key carries the same idea, or "orbweb 没有这一档").
//! - [`Kind::Differs`] — the draft *does* say something, but the behaviour is not identical.
//!   These are the dangerous ones: `proxy_pass http://x/api/` rewrites the path in nginx and
//!   `upstream:` in orbweb does not.
//!
//! Nothing here touches the network and nothing replays a request: it is a static read of two
//! configuration languages, which is why it can be run against a config whose backends are
//! production.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

// --------------------------------------------------------------------------- parsing

#[derive(Debug, Clone)]
pub struct Dir {
    pub name: String,
    pub args: Vec<String>,
    pub line: usize,
    /// 这一条出自哪个文件。include 是逐块拼进来的,报告里的行号不带上游文件就会指到错的地方 ——
    /// 而真的 nginx 配置九成就是 `include conf.d/*.conf` 那个形状。
    pub file: String,
}

#[derive(Debug, Clone)]
pub struct Blk {
    pub name: String,
    pub args: Vec<String>,
    pub line: usize,
    pub file: String,
    pub kids: Vec<Node>,
}

#[derive(Debug, Clone)]
pub enum Node {
    Dir(Dir),
    Blk(Blk),
}

impl Node {
    pub fn as_block(&self) -> Option<&Blk> {
        match self {
            Node::Blk(b) => Some(b),
            Node::Dir(_) => None,
        }
    }
}

enum Tok {
    Word(String),
    Open,
    Close,
    Semi,
}

/// Split into words, `{`, `}`, `;`. `#` runs to the end of the line; `'` and `"` group only where
/// a word may begin, which is what makes `add_header X "a; b";` one directive and not two.
fn tokenize(text: &str) -> Result<Vec<(Tok, usize)>, String> {
    let c: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    while i < c.len() {
        let ch = c[i];
        match ch {
            '\n' => {
                line += 1;
                i += 1;
            }
            ' ' | '\t' | '\r' => i += 1,
            '#' => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            '{' => {
                out.push((Tok::Open, line));
                i += 1;
            }
            '}' => {
                out.push((Tok::Close, line));
                i += 1;
            }
            ';' => {
                out.push((Tok::Semi, line));
                i += 1;
            }
            _ => {
                let start = line;
                let mut w = String::new();
                loop {
                    if i >= c.len() {
                        return Err(format!("line {start}: a word runs to the end of the file"));
                    }
                    let ch = c[i];
                    match ch {
                        '"' | '\'' => {
                            let q = ch;
                            i += 1;
                            loop {
                                if i >= c.len() {
                                    return Err(format!(
                                        "line {start}: a quoted string is never closed"
                                    ));
                                }
                                let e = c[i];
                                if e == '\n' {
                                    return Err(format!(
                                        "line {start}: a quoted string must not span lines"
                                    ));
                                }
                                if e == '\\' && q == '"' && i + 1 < c.len() {
                                    w.push(c[i + 1]);
                                    i += 2;
                                    continue;
                                }
                                i += 1;
                                if e == q {
                                    break;
                                }
                                w.push(e);
                            }
                        }
                        // `\;` and friends: an escaped delimiter is a literal character.
                        '\\' if i + 1 < c.len()
                            && matches!(c[i + 1], ';' | '{' | '}' | '"' | '\'' | '#' | ' ') =>
                        {
                            w.push(c[i + 1]);
                            i += 2;
                        }
                        _ if ch.is_whitespace()
                            || matches!(ch, ';' | '{' | '}' | '"' | '\'' | '#') =>
                        {
                            break;
                        }
                        _ => {
                            w.push(ch);
                            i += 1;
                        }
                    }
                }
                out.push((Tok::Word(w), start));
            }
        }
    }
    Ok(out)
}

/// `nest` 是块的层数,只用来兜住递归深度。别把它和下面那个数括号的 `depth` 混成一个名字 ——
/// 那个每层都从 1 起,写错一次递归就永远是同一层,栈照旧吃光。
fn build(toks: &[(Tok, usize)], file: &str, top: bool, nest: usize) -> Result<Vec<Node>, String> {
    if nest > MAX_NEST {
        let line = toks.first().map(|t| t.1).unwrap_or(0);
        return Err(format!(
            "{file}:{line}: 嵌套超过 {MAX_NEST} 层,停在这里(真实配置不会这么深,多半是 `{{` 与 `}}` 不配对)"
        ));
    }
    let mut out: Vec<Node> = Vec::new();
    let mut i = 0usize;
    let mut name: Option<(String, usize)> = None;
    let mut args: Vec<String> = Vec::new();
    while i < toks.len() {
        let (tok, line) = (&toks[i].0, toks[i].1);
        match tok {
            Tok::Word(w) => {
                if name.is_none() {
                    name = Some((w.clone(), line));
                } else {
                    args.push(w.clone());
                }
                i += 1;
            }
            Tok::Semi => {
                let (n, l) = name.take().ok_or_else(|| {
                    format!("{file}:{line}: a stray `;` with no directive before it")
                })?;
                out.push(Node::Dir(Dir {
                    name: n,
                    args: std::mem::take(&mut args),
                    line: l,
                    file: file.to_string(),
                }));
                i += 1;
            }
            Tok::Open => {
                let (n, l) = name
                    .take()
                    .ok_or_else(|| format!("{file}:{line}: `{{` with no block name before it"))?;
                i += 1;
                // Consume this block's tokens, counting depth so the recursive call stops at its
                // own closing brace rather than the file's.
                let mut depth = 1usize;
                let start = i;
                while i < toks.len() && depth > 0 {
                    match toks[i].0 {
                        Tok::Open => depth += 1,
                        Tok::Close => depth -= 1,
                        _ => {}
                    }
                    if depth > 0 {
                        i += 1;
                    }
                }
                if depth != 0 {
                    return Err(format!("{file}:{l}: block `{n}` is never closed"));
                }
                // `i` is on this block's own `}`; hand it to the recursion as the terminator, so
                // the callee returns where a `}` is what ends a sequence.
                let kids = build(&toks[start..=i], file, false, nest + 1)?;
                i += 1;
                out.push(Node::Blk(Blk {
                    name: n,
                    args: std::mem::take(&mut args),
                    line: l,
                    file: file.to_string(),
                    kids,
                }));
            }
            Tok::Close => {
                if top {
                    return Err(format!("{file}:{line}: a stray `}}` at the top level"));
                }
                if name.is_some() {
                    return Err(format!(
                        "{file}:{line}: `}}` where a directive was still open"
                    ));
                }
                return Ok(out);
            }
        }
    }
    if let Some((n, l)) = name {
        return Err(format!("{file}:{l}: directive `{n}` is missing its `;`"));
    }
    Ok(out)
}

/// Parse one file's text; `file` only appears in parse errors.
pub fn parse(text: &str, file: &str) -> Result<Vec<Node>, String> {
    let toks = tokenize(text).map_err(|e| format!("{file}: {e}"))?;
    build(&toks, file, true, 0)
}

/// 块嵌套的上限。`build` 是按层递归的,而真实配置不会超过十来层(`http > server > location >
/// if` 也就四层);更深只可能是括号不配对或者有人拿一份机器生成的东西来喂这个命令行。没有上限的
/// 话递归会把栈吃光 —— 一个「读别人的配置出报告」的工具该给出一条报告,不该段错误。
const MAX_NEST: usize = 64;

/// include 展开的层数上限,同一个理由:nginx 自己不设这个上限,自引用的 `include` 会把它的解析器
/// 递归到崩;而环在这里更容易撞见 —— `include conf.d/*.conf;` 里有个文件又写 `include ../conf.d/*.conf;`
/// 就够了一圈。到线就停手并点名,报告里看得见是哪一处。
const MAX_INCLUDE_DEPTH: usize = 24;

/// Splice `include` in place. `load` reads a path we resolved to; `None` (or a parse error) is
/// reported through `problems` and that include is skipped — a config that reads half its vhosts
/// from `conf.d/*.conf` still has to produce a draft for the other half.
pub fn expand_includes(
    nodes: Vec<Node>,
    dir: &Path,
    load: &dyn Fn(&Path) -> Option<String>,
    file: &str,
    problems: &mut Vec<String>,
) -> Vec<Node> {
    // 链上先放正在读的这份文件:自引用的那一句(`include nginx.conf;` 写在 nginx.conf 里)是最
    // 容易打出来的一种环,它必须一眼就被认出来。
    let mut chain = vec![PathBuf::from(file)];
    expand_chain(nodes, dir, load, file, problems, &mut chain, 0)
}

/// `chain` 是当前正在展开的文件链(用来认环),`depth` 是 include 的层数(兜底:通配展开出来的
/// 路径写法可能不同,认不出是同一个文件时靠层数停手)。
fn expand_chain(
    nodes: Vec<Node>,
    dir: &Path,
    load: &dyn Fn(&Path) -> Option<String>,
    file: &str,
    problems: &mut Vec<String>,
    chain: &mut Vec<PathBuf>,
    depth: usize,
) -> Vec<Node> {
    let mut out: Vec<Node> = Vec::new();
    for n in nodes {
        match n {
            Node::Blk(b) => out.push(Node::Blk(Blk {
                file: b.file,
                name: b.name,
                args: b.args,
                line: b.line,
                kids: expand_chain(b.kids, dir, load, file, problems, chain, depth),
            })),
            Node::Dir(d) if d.name == "include" && d.args.len() == 1 => {
                let pat = &d.args[0];
                if depth + 1 > MAX_INCLUDE_DEPTH {
                    problems.push(format!(
                        "{file}:{}: include `{pat}` 已到 {MAX_INCLUDE_DEPTH} 层,停止展开(多半是 include 自引用或环)",
                        d.line
                    ));
                    continue;
                }
                for path in resolve_include(pat, dir) {
                    if chain.iter().any(|c| same_path(c, &path)) {
                        problems.push(format!(
                            "{file}:{}: include `{pat}` 指向正在展开的 `{}`,这一处跳过(include 环)",
                            d.line,
                            path.display()
                        ));
                        continue;
                    }
                    let Some(text) = load(&path) else {
                        problems.push(format!(
                            "{file}:{}: include `{pat}` 读不到 `{}`",
                            d.line,
                            path.display()
                        ));
                        continue;
                    };
                    let label = path.display().to_string();
                    match parse(&text, &label) {
                        Ok(kids) => {
                            let base = path.parent().unwrap_or(dir).to_path_buf();
                            chain.push(path.clone());
                            out.extend(expand_chain(
                                kids,
                                &base,
                                load,
                                &label,
                                problems,
                                chain,
                                depth + 1,
                            ));
                            chain.pop();
                        }
                        Err(e) => {
                            problems.push(format!("{file}:{}: include `{pat}` → {e}", d.line))
                        }
                    }
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// 认环比的是路径,而同一份文件可以有两种写法(`nginx.conf` 与 `./nginx.conf`)。能 canonicalize
/// 就用它比;不能(合成的路径、或者那份文件根本读不到)就退回原样比 —— 那时自引用会在第二层被
/// 认出,层数上限再兜一道,两种情况都不会递归下去。
fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// A plain path, or `dir/*.conf` matched against the directory listing (sorted, so the draft is
/// reproducible).
fn resolve_include(pattern: &str, dir: &Path) -> Vec<PathBuf> {
    let p = PathBuf::from(pattern);
    let joined = if p.is_absolute() { p } else { dir.join(p) };
    if !pattern.contains('*') {
        return vec![joined];
    }
    let Some(stem) = joined.file_name().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let parent = joined.parent().unwrap_or_else(|| Path::new("."));
    let (pre, suf) = match stem.split_once('*') {
        Some((a, b)) => (a, b),
        None => (stem, ""),
    };
    let Ok(rd) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut hits: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|s| s.to_str()).is_some_and(|n| {
                n.starts_with(pre) && n.ends_with(suf) && n.len() >= pre.len() + suf.len()
            })
        })
        .collect();
    hits.sort();
    hits
}

// --------------------------------------------------------------------------- notes

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// The draft has nothing for this.
    Unsupported,
    /// The draft has something, but the behaviour is not identical.
    Differs,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Unsupported => "未支持",
            Kind::Differs => "语义差异",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Note {
    pub kind: Kind,
    /// 报告要指回的那个文件;空 = 用 `Draft::report` 传进来的主文件。
    pub file: String,
    /// The nginx directive this note is about. Notes sharing kind + tag are folded together in
    /// the report, so a config with 200 `gzip` lines stays readable while every line number is
    /// still printed.
    pub tag: String,
    pub text: String,
    pub line: usize,
}

#[derive(Debug, Default)]
pub struct Draft {
    pub yaml: String,
    pub notes: Vec<Note>,
    /// Directives that landed in the draft.
    pub mapped: usize,
    pub sites: usize,
}

impl Draft {
    /// The report: one line per (kind, tag), naming every line number it saw.
    /// 一行一条(同一类、同一个文件的合并行号),按首次出现排序。
    pub fn report(&self, file: &str) -> String {
        let mut order: Vec<(Kind, String, String)> = Vec::new();
        let mut folded: BTreeMap<(Kind, String, String), (String, BTreeSet<usize>)> =
            BTreeMap::new();
        for n in &self.notes {
            let label = if n.file.is_empty() {
                file.to_string()
            } else {
                n.file.clone()
            };
            let key = (n.kind, n.tag.clone(), label);
            let e = folded.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                (n.text.clone(), BTreeSet::new())
            });
            e.1.insert(n.line);
        }
        let mut out = String::new();
        for key in &order {
            let (text, ls) = &folded[key];
            let nums: Vec<String> = ls.iter().map(|l| l.to_string()).collect();
            out.push_str(&format!(
                "{}:{}: {}: {} —— {text}\n",
                key.2,
                nums.join("、"),
                key.0.label(),
                key.1
            ));
        }
        out
    }

    pub fn count(&self, kind: Kind) -> usize {
        self.notes.iter().filter(|n| n.kind == kind).count()
    }
}

// --------------------------------------------------------------------------- translate

struct Lstn {
    id: String,
    addr: String,
    cert: Option<String>,
    key: Option<String>,
    h2: bool,
    /// 这个口是不是 TLS 口(`listen … ssl`)。只有它缺证书才值得报。
    ssl: bool,
}

/// Everything the two passes share: notes, the listener table, upstream YAML blocks, and the
/// `limit_req_zone` rates that `limit_req` later looks up by name.
#[derive(Default)]
struct Ctx {
    notes: Vec<Note>,
    mapped: usize,
    listeners: Vec<Lstn>,
    upstreams: BTreeMap<String, String>,
    zones: BTreeMap<String, u64>,
    /// 正在翻的那一段出自哪个文件;每进一个 `upstream`/`server`/`location` 就换一次。
    file: String,
}

impl Ctx {
    fn uns(&mut self, tag: &str, line: usize, text: &str) {
        self.notes.push(Note {
            kind: Kind::Unsupported,
            file: self.file.clone(),
            tag: tag.to_string(),
            text: text.to_string(),
            line,
        });
    }

    fn dif(&mut self, tag: &str, line: usize, text: &str) {
        self.notes.push(Note {
            kind: Kind::Differs,
            file: self.file.clone(),
            tag: tag.to_string(),
            text: text.to_string(),
            line,
        });
    }

    /// Find or create the listener for this address. Two `server` blocks on the same port share
    /// one listener, which is also how orbweb wants it.
    fn listener(&mut self, addr: &str, ssl: bool, h2: bool) -> String {
        if let Some(e) = self.listeners.iter_mut().find(|e| e.addr == addr) {
            e.h2 |= h2;
            // 同一个口在另一个 server 块里写了 ssl,那它就得是 TLS 口。
            e.ssl |= ssl;
            return e.id.clone();
        }
        let base = if addr.ends_with(".sock") {
            "unix".to_string()
        } else {
            addr.rsplit(':').next().unwrap_or("0").to_string()
        };
        let mut id = format!("l-{base}{}", if ssl { "-tls" } else { "" });
        let mut n = 2;
        while self.listeners.iter().any(|e| e.id == id) {
            id = format!("l-{base}{}-{n}", if ssl { "-tls" } else { "" });
            n += 1;
        }
        self.listeners.push(Lstn {
            id: id.clone(),
            addr: addr.to_string(),
            cert: None,
            key: None,
            h2,
            ssl,
        });
        id
    }

    /// `proxy_pass http://10.0.0.9:8080` names an address, not an `upstream {}`: build the block.
    fn synth_upstream(&mut self, host: &str, port: &str, tls: bool) -> String {
        let name = format!("up-{}", slug(&format!("{host}-{port}")));
        if self.upstreams.contains_key(&name) {
            return name;
        }
        self.upstreams.insert(
            name.clone(),
            format!(
                "  {name}:\n    servers:\n      - {}\n{}",
                quote(&format!("{host}:{port}")),
                if tls { "    tls: true\n" } else { "" }
            ),
        );
        name
    }
}

/// Ordered scalar keys of one location, plus the blocks that need their own rendering.
#[derive(Default)]
struct Loc {
    matching: &'static str,
    path: String,
    scalars: Vec<(&'static str, String)>,
    req_headers: BTreeMap<String, String>,
    clear_req: Vec<String>,
    res_headers: BTreeMap<String, String>,
    access: Vec<String>,
    error_pages: Vec<String>,
    root: Option<String>,
    alias: Option<String>,
    fallback: Option<String>,
    autoindex: Option<bool>,
    index: Option<Vec<String>>,
}

impl Loc {
    fn set(&mut self, key: &'static str, value: impl Into<String>) {
        if let Some(slot) = self.scalars.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = value.into();
        } else {
            self.scalars.push((key, value.into()));
        }
    }

    fn has(&self, key: &str) -> bool {
        self.scalars.iter().any(|(k, _)| *k == key)
    }

    fn render(&self, out: &mut String) {
        out.push_str(&format!("      - path: {}\n", quote(&self.path)));
        if self.matching != "prefix" {
            out.push_str(&format!("        match: {}\n", self.matching));
        }
        for (k, v) in &self.scalars {
            out.push_str(&format!("        {k}: {v}\n"));
        }
        if let Some(r) = &self.root {
            out.push_str(&format!("        root: {}\n", quote(r)));
        }
        if let Some(a) = &self.alias {
            out.push_str(&format!("        alias: {}\n", quote(a)));
        }
        if let Some(a) = self.autoindex {
            out.push_str(&format!("        autoindex: {a}\n"));
        }
        if let Some(ix) = &self.index {
            out.push_str(&format!("        index: [{}]\n", join_quoted(ix)));
        }
        if let Some(f) = &self.fallback {
            out.push_str(&format!("        fallback: {}\n", quote(f)));
        }
        if !self.access.is_empty() {
            out.push_str("        access:\n");
            for a in &self.access {
                out.push_str(&format!("          - {a}\n"));
            }
        }
        if !self.req_headers.is_empty() {
            out.push_str("        request_headers:\n");
            for (k, v) in &self.req_headers {
                out.push_str(&format!("          {}: {}\n", k, quote(v)));
            }
        }
        if !self.clear_req.is_empty() {
            out.push_str(&format!(
                "        clear_request_headers: [{}]\n",
                join_quoted(&self.clear_req)
            ));
        }
        if !self.res_headers.is_empty() {
            out.push_str("        response_headers:\n");
            for (k, v) in &self.res_headers {
                out.push_str(&format!("          {}: {}\n", k, quote(v)));
            }
        }
        if !self.error_pages.is_empty() {
            out.push_str("        error_page:\n");
            for e in &self.error_pages {
                out.push_str(e);
            }
        }
    }
}

#[derive(Default)]
struct Site {
    file: String,
    name: String,
    names: Vec<String>,
    listeners: Vec<String>,
    default_site: bool,
    max_body: Option<String>,
    access: Vec<String>,
    access_log: Option<bool>,
    error_pages: Vec<String>,
    basic_auth: Option<(String, String)>,
    /// A server-level `return` with no location under it: nginx answers it for every path.
    return_all: Option<String>,
    locs: Vec<Loc>,
    line: usize,
}

/// nginx's size suffixes are orbweb's; `0` means "no limit" in nginx, which orbweb spells by
/// leaving the key out.
fn size(v: &str) -> Option<String> {
    let t = v.trim();
    if t.is_empty() || t == "0" {
        return None;
    }
    Some(t.to_ascii_lowercase())
}

/// Quote a scalar only when YAML would misread it. The list of characters is what makes a draft
/// readable: `/var/www/dist` should not come out as `"/var/www/dist"`.
fn quote(s: &str) -> String {
    let needs = s.is_empty()
        || s.chars().any(|c| {
            matches!(
                c,
                ':' | '#'
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | ','
                    | '&'
                    | '*'
                    | '!'
                    | '|'
                    | '@'
                    | '`'
                    | '"'
                    | '\''
                    | '%'
                    | '<'
                    | '>'
                    | '?'
            )
        })
        || s.starts_with(' ')
        || s.ends_with(' ')
        || s.starts_with('-')
        || s.parse::<f64>().is_ok()
        || matches!(
            s.to_ascii_lowercase().as_str(),
            "y" | "yes" | "no" | "true" | "false" | "on" | "off" | "null" | "~" | "*"
        );
    if needs {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

fn join_quoted(v: &[String]) -> String {
    v.iter().map(|s| quote(s)).collect::<Vec<_>>().join(", ")
}

/// A name orbweb will accept for a site / upstream / listener.
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else if matches!(c, '.' | ':' | '/' | '*' | '~' | '=' | '$') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "x".to_string() } else { out }
}

/// `http://host:port/uri` → (tls, authority, uri). `None` for anything else, including a target
/// built out of variables, which cannot be resolved offline at all.
fn split_target(target: &str) -> Option<(bool, String, String)> {
    let (tls, rest) = match target.strip_prefix("https://") {
        Some(r) => (true, r),
        None => (false, target.strip_prefix("http://")?),
    };
    let (authority, uri) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    Some((tls, authority.to_string(), uri.to_string()))
}

/// `limit_req_zone $binary_remote_addr zone=name:10m rate=10r/s;` → (zone, requests per second).
fn parse_zone(args: &[String]) -> Option<(String, u64, bool)> {
    let key = args.first()?.as_str();
    let zone = args.iter().find_map(|a| a.strip_prefix("zone="))?;
    let rate = args.iter().find_map(|a| a.strip_prefix("rate="))?;
    let name = zone.split(':').next().unwrap_or(zone).to_string();
    let n = rate
        .trim_end_matches("r/s")
        .trim_end_matches("r/m")
        .parse::<u64>()
        .ok()?;
    let per_sec = if rate.ends_with("r/m") {
        (n / 60).max(1)
    } else {
        n
    };
    Some((
        name,
        per_sec,
        matches!(key, "$binary_remote_addr" | "$remote_addr" | "$server_name"),
    ))
}

/// nginx's `listen` argument list → (address, ssl, http2, default_server).
fn parse_listen(args: &[String]) -> (String, bool, bool, bool) {
    let mut addr = String::new();
    let mut ssl = false;
    let mut h2 = false;
    let mut def = false;
    for a in args {
        match a.as_str() {
            "ssl" => ssl = true,
            "http2" => h2 = true,
            "default_server" | "default" => def = true,
            s if s.starts_with("unix:") => addr = s.trim_start_matches("unix:").to_string(),
            s if s.starts_with('[') => addr = s.to_string(),
            s if s.contains(':') => addr = s.to_string(),
            s if s.parse::<u16>().is_ok() => addr = format!("0.0.0.0:{s}"),
            s if s.parse::<std::net::IpAddr>().is_ok() => addr = format!("{s}:80"),
            _ => {}
        }
    }
    if addr.is_empty() {
        addr = "0.0.0.0:80".to_string();
    }
    (addr, ssl, h2, def)
}

/// Translate a parsed nginx tree into an orbweb draft.
pub fn translate(nodes: &[Node], file: &str) -> Draft {
    let mut ctx = Ctx {
        file: file.to_string(),
        ..Default::default()
    };
    let mut d = Draft::default();

    // The `http` block is the interesting one; a file of vhosts included from inside `http` has no
    // wrapper at all, so with no `http` block the top level *is* the http body.
    let http: Vec<&Node> = match nodes.iter().find_map(|n| match n {
        Node::Blk(b) if b.name == "http" => Some(b),
        _ => None,
    }) {
        Some(h) => h.kids.iter().collect(),
        None => nodes.iter().collect(),
    };

    // --- pass 1: upstreams, limit_req zones, http-level inheritables ----------------------
    let mut http_root: Option<String> = None;
    let mut http_body: Option<String> = None;
    for n in &http {
        match n {
            Node::Blk(b) if b.name == "upstream" => translate_upstream(&mut ctx, b),
            Node::Dir(dir) if dir.name == "limit_req_zone" => match parse_zone(&dir.args) {
                Some((name, rate, known_key)) => {
                    if !known_key {
                        ctx.uns(
                            "limit_req_zone",
                            dir.line,
                            "计数的键既不是客户端地址也不是站点名,orbweb 的 limits 没有这一档,引用它的 limit_req 也不会进草稿",
                        );
                    } else {
                        ctx.zones.insert(name, rate);
                        ctx.mapped += 1;
                    }
                }
                None => ctx.uns(
                    "limit_req_zone",
                    dir.line,
                    "这个 zone 的形状没看懂(要 `zone=名:10m rate=10r/s`)",
                ),
            },
            Node::Dir(dir) if dir.name == "root" => http_root = dir.args.first().cloned(),
            Node::Dir(dir) if dir.name == "client_max_body_size" => {
                http_body = dir.args.first().and_then(|a| size(a))
            }
            Node::Dir(dir) if dir.name == "include" => ctx.uns(
                "include",
                dir.line,
                "这个 include 没能读进来(读不到的路径在上面已经逐条报过)",
            ),
            Node::Blk(b) if b.name == "stream" => ctx.uns(
                "stream",
                b.line,
                "四层转发不在 orbweb 的范围里(它是 HTTP 网关),这一段整块没进草稿",
            ),
            Node::Blk(b) if matches!(b.name.as_str(), "map" | "geo" | "split_clients") => ctx.uns(
                &b.name,
                b.line,
                "没有对应的档;按头/cookie 分流看 locations[].split.rules,按名字分流看站点的 server_names",
            ),
            Node::Blk(b) if b.name == "types" => ctx.uns(
                "types",
                b.line,
                "扩展名到 Content-Type 的表在 server.mime_types,整份换一个文件,不是逐条加",
            ),
            // 虚拟主机是第二遍的活,这一遍只管跳过:否则它会在两处各报一次。
            Node::Blk(b) if b.name == "server" => {}
            Node::Blk(b) => ctx.uns(&b.name, b.line, "这一段没有对应的 orbweb 结构,整块没进草稿"),
            Node::Dir(dir) => {
                ctx.file = dir.file.clone();
                ctx.uns(&dir.name, dir.line, global_hint(&dir.name))
            }
        }
    }

    // --- pass 2: servers ------------------------------------------------------------------
    let mut sites: Vec<Site> = Vec::new();
    for n in &http {
        if let Node::Blk(b) = n {
            if b.name == "server" {
                sites.push(translate_server(
                    &mut ctx,
                    b,
                    http_root.as_deref(),
                    http_body.as_deref(),
                ));
            }
        }
    }

    // --- render ---------------------------------------------------------------------------
    let mut yaml = format!(
        "# orbweb 草稿:由 `orbweb from-nginx {file}` 生成。\n\
         # 这是草稿,不是成品:未支持与语义差异逐条列在报告里,上线前逐条对。\n\
         # 路径(证书、root、basic_auth 的口令文件、error_page 的正文)按 nginx 原样抄,\n\
         # 而 orbweb 的相对路径按**配置文件所在目录**解析 —— 搬配置时这些文件要一起搬。\n\
         server:\n  threads: 4\n  daemon: false\n  pid_file: /run/orbweb.pid\n  upgrade_sock: /run/orbweb.sock\n  error_log: /var/log/orbweb/error.log\n"
    );

    if ctx.listeners.is_empty() {
        ctx.uns(
            "没有可用的 listen",
            1,
            "草稿给了一个 0.0.0.0:80 的监听口和每个站点一条引用,上线前改成实际要听的地址",
        );
        ctx.listeners.push(Lstn {
            id: "l-80".to_string(),
            addr: "0.0.0.0:80".to_string(),
            cert: None,
            key: None,
            h2: false,
            ssl: false,
        });
        for s in &mut sites {
            if s.listeners.is_empty() {
                s.listeners.push("l-80".to_string());
            }
        }
    }
    yaml.push_str("listen:\n");
    // 报告要攒着往外写:这个循环借用了 `ctx.listeners`,不能在里头往 `ctx.notes` 塞东西。
    let mut tls_missing: Vec<String> = Vec::new();
    for l in &ctx.listeners {
        yaml.push_str(&format!("  - id: {}\n    addr: {}\n", l.id, quote(&l.addr)));
        match (&l.cert, &l.key) {
            (Some(c), Some(k)) => {
                yaml.push_str("    tls:\n");
                yaml.push_str(&format!(
                    "      cert: {}\n      key: {}\n",
                    quote(c),
                    quote(k)
                ));
                if l.h2 {
                    yaml.push_str("      h2: true\n");
                }
            }
            _ if l.ssl => tls_missing.push(l.id.clone()),
            _ => {}
        }
    }
    for id in tls_missing {
        ctx.uns(
            "listen … ssl 缺证书",
            1,
            &format!("监听口 `{id}` 声明了 TLS 却没有 ssl_certificate/ssl_certificate_key(或者证书写在 http 级,本工具只认 server 级那一对),草稿里它是个明文口"),
        );
    }

    if !ctx.upstreams.is_empty() {
        yaml.push_str("upstreams:\n");
        for y in ctx.upstreams.values() {
            yaml.push_str(y);
        }
    }

    yaml.push_str("sites:\n");
    for (i, s) in sites.iter().enumerate() {
        ctx.file = s.file.clone();
        let name = if s.name.is_empty() {
            format!("site-{}", i + 1)
        } else {
            s.name.clone()
        };
        yaml.push_str(&format!("  - name: {}\n", quote(&name)));
        if s.names.is_empty() {
            // nginx 的 `server_name _`(或没写)是「谁进来都算我」,orbweb 的对应写法是兜底站点。
            yaml.push_str("    server_names: []\n    default_site: true\n");
        } else {
            let names: Vec<String> = s.names.iter().map(|n| quote(n)).collect();
            yaml.push_str(&format!("    server_names: [{}]\n", names.join(", ")));
            if s.default_site {
                yaml.push_str("    default_site: true\n");
            }
        }
        yaml.push_str(&format!("    listen: [{}]\n", join_quoted(&s.listeners)));
        if let Some(m) = &s.max_body {
            yaml.push_str(&format!("    max_body_size: {}\n", quote(m)));
        }
        if let Some(al) = s.access_log {
            yaml.push_str(&format!("    access_log: {al}\n"));
        }
        if let Some((realm, file)) = &s.basic_auth {
            yaml.push_str("    basic_auth:\n");
            yaml.push_str(&format!(
                "      realm: {}\n      file: {}\n",
                quote(realm),
                quote(file)
            ));
        }
        if !s.access.is_empty() {
            yaml.push_str("    access:\n");
            for a in &s.access {
                yaml.push_str(&format!("      - {a}\n"));
            }
        }
        if !s.error_pages.is_empty() {
            yaml.push_str("    error_page:\n");
            for e in &s.error_pages {
                yaml.push_str(e);
            }
        }
        yaml.push_str("    locations:\n");
        if s.locs.is_empty() {
            match &s.return_all {
                Some(r) => yaml.push_str(&format!("      - path: /\n        return: {r}\n")),
                None => {
                    ctx.uns(
                        "server 没有 location",
                        s.line,
                        "这个 server 一条 location 都没翻出来,而 orbweb 的站点至少要有一条,草稿给它一条 404",
                    );
                    yaml.push_str("      - path: /\n        return: 404\n");
                }
            }
        } else {
            for l in &s.locs {
                l.render(&mut yaml);
            }
        }
    }

    d.yaml = yaml;
    d.notes = ctx.notes;
    d.mapped = ctx.mapped;
    d.sites = sites.len();
    d
}

/// 全局(http 级或独立文件里)那些没有对应档的指令,逐条给一句「那是什么、orbweb 的哪一档接近」。
fn global_hint(name: &str) -> &'static str {
    match name {
        "gzip" | "gzip_comp_level" | "gzip_min_length" | "gzip_types" | "gzip_vary"
        | "gzip_proxied" | "brotli" | "brotli_comp_level" | "zstd" => {
            "压缩在 locations[].gzip / brotli / zstd,按 location 开,默认值也不同"
        }
        "sendfile" | "tcp_nopush" | "tcp_nodelay" | "aio" | "directio" | "postpone_output" => {
            "这些是 nginx 的 I/O 开关,orbweb 没有对应的档,行为由它自己定"
        }
        "keepalive_timeout" | "keepalive_requests" => {
            "orbweb 的 server 级另有同名档,但口径不同(连接数与空闲回收),草稿没写"
        }
        "client_header_timeout"
        | "client_body_timeout"
        | "large_client_header_buffers"
        | "client_header_buffer_size"
        | "client_body_buffer_size" => "orbweb 有 server.max_request_headers 等几档,但不是逐条对应",
        "server_tokens" => "藏 Server 头是 locations[].clear_response_headers: [Server]",
        "ssl_protocols"
        | "ssl_ciphers"
        | "ssl_prefer_server_ciphers"
        | "ssl_session_cache"
        | "ssl_session_timeout"
        | "ssl_session_tickets"
        | "ssl_stapling"
        | "ssl_stapling_verify"
        | "ssl_dhparam"
        | "ssl_ecdh_curve" => "TLS 参数的档名与默认值不同(见 docs/08),草稿没写,上线前逐条对",
        "log_format" => "访问行的字段表在 server.access_log.format,变量名不是逐条对应",
        "access_log" => "按站点只能开关(sites[].access_log),文件与格式在 server.access_log 统一配",
        "error_log" => {
            "系统日志在 server.error_log,级别名不同(notice/warn 与 nginx 的 warn/error 不一一对应)"
        }
        "open_file_cache"
        | "open_file_cache_valid"
        | "open_file_cache_min_uses"
        | "open_file_cache_errors" => "orbweb 有 server.file_cache,但参数不是这几个",
        "resolver" | "resolver_timeout" => {
            "域名后端由 orbweb 自己定期解析并上报失败(见 docs/05),没有 resolver 这一档"
        }
        "worker_processes"
        | "worker_cpu_affinity"
        | "worker_rlimit_nofile"
        | "multi_accept"
        | "pid"
        | "user"
        | "daemon"
        | "master_process"
        | "env" => "进程级的档在 server.*(threads、user、pid_file 等),不是逐条对应",
        "worker_shutdown_timeout" => "停止时在途请求的预算是 server.grace_period 与 shutdown_drain",
        "map_hash_max_size"
        | "types_hash_max_size"
        | "server_names_hash_bucket_size"
        | "server_names_hash_max_size" => "nginx 的哈希表调优没有对应档",
        "limit_req_zone" | "limit_conn_zone" => {
            "限速的键与速率见 locations[].limits,zone 这套形状没有对应档"
        }
        "geoip_country" | "geoip_city" => "GeoIP 没有对应的档",
        "include" => "这个 include 没能读进来",
        _ => "orbweb 没有这一档,已忽略",
    }
}

fn translate_upstream(ctx: &mut Ctx, b: &Blk) {
    ctx.file = b.file.clone();
    let Some(name) = b.args.first() else { return };
    let id = slug(name);
    let mut servers = String::new();
    let mut algorithm: Option<&str> = None;
    // nginx 的 `max_conns` 写在每台 server 上,orbweb 的键是整组一个数(每台都是这个数)。
    // 遇到不一致就取最小的那个:宁可少给,也不要让最弱的那台拿到比 nginx 允许的还多。
    let mut max_conns: Option<usize> = None;
    let mut mixed_cap = false;
    let mut passive: Option<(u64, String)> = None;
    for k in &b.kids {
        let dir = match k {
            Node::Dir(d) => d,
            Node::Blk(b2) => {
                ctx.uns(
                    &format!("upstream {} {{}}", b2.name),
                    b2.line,
                    "上游组里没有带块的这一档",
                );
                continue;
            }
        };
        ctx.file = dir.file.clone();
        match dir.name.as_str() {
            "server" => {
                let Some(addr) = dir.args.first() else {
                    continue;
                };
                let mut weight = 1u32;
                let mut down = false;
                let mut backup = false;
                for a in &dir.args[1..] {
                    if let Some(w) = a.strip_prefix("weight=") {
                        weight = w.parse().unwrap_or(1).clamp(1, 1000);
                    } else if a == "down" {
                        down = true;
                    } else if a == "backup" {
                        backup = true;
                    } else if let Some(f) = a.strip_prefix("max_fails=") {
                        let fall = f.parse().unwrap_or(3);
                        passive =
                            Some((fall, passive.map(|p| p.1).unwrap_or_else(|| "10s".into())));
                    } else if let Some(t) = a.strip_prefix("fail_timeout=") {
                        passive = Some((passive.map(|p| p.0).unwrap_or(3), t.to_string()));
                    } else if let Some(c) = a.strip_prefix("max_conns=") {
                        let want = c.parse::<usize>().unwrap_or(0);
                        match max_conns {
                            Some(cur) if cur != want => {
                                mixed_cap = true;
                                max_conns = Some(cur.min(want));
                            }
                            Some(cur) => max_conns = Some(cur),
                            None => max_conns = Some(want),
                        }
                    } else if a.contains('=') {
                        ctx.uns(
                            "upstream server 的参数",
                            dir.line,
                            "这个参数没有对应的档,已忽略它本身(地址仍然进了 servers)",
                        );
                    }
                }
                if addr.starts_with("unix:") || addr.starts_with('/') {
                    ctx.uns(
                        "upstream 的 unix 套接字",
                        dir.line,
                        "orbweb 的后端列表只收 host:port;unix 套接字要么让后端改听 TCP,要么在它前面放一层自己的适配",
                    );
                    continue;
                }
                if down {
                    ctx.uns(
                        "upstream server down",
                        dir.line,
                        "orbweb 没有「留在列表里但永不使用」这一档,要停一台就把它从 servers 里删掉",
                    );
                    continue;
                }
                if backup {
                    ctx.uns(
                        "upstream server backup",
                        dir.line,
                        "orbweb 没有备用后端的档,草稿这台也没收 —— 要「别人都不行才用它」得自己实现",
                    );
                    continue;
                }
                ctx.mapped += 1;
                if weight == 1 {
                    servers.push_str(&format!("      - {}\n", quote(addr)));
                } else {
                    servers.push_str(&format!(
                        "      - addr: {}\n        weight: {weight}\n",
                        quote(addr)
                    ));
                }
            }
            "least_conn" => {
                algorithm = Some("least_conn");
                ctx.mapped += 1;
            }
            "ip_hash" => {
                algorithm = Some("ip_hash");
                ctx.mapped += 1;
                ctx.dif(
                    "ip_hash",
                    dir.line,
                    "orbweb 的 ip_hash 按客户端地址分桶,而 nginx 的 ip_hash 只看前三个八位组;后面有代理时两边都要配 real_ip_from 才准",
                );
            }
            "hash" | "consistent_hash" => ctx.uns(
                &dir.name,
                dir.line,
                "orbweb 只有 ip_hash 这一种一致性口径;按别的键分流是 locations[].split 的活",
            ),
            "keepalive" | "keepalive_requests" | "keepalive_timeout" => ctx.uns(
                &format!("upstream 里的 {}", dir.name),
                dir.line,
                "上游连接池是全局一格:server.upstream_keepalive_pool_size",
            ),
            "health_check" => ctx.uns(
                "health_check",
                dir.line,
                "主动探针是 upstreams.*.health_check(要写 path 与 interval),草稿没写",
            ),
            other => ctx.uns(&format!("upstream {other}"), dir.line, "上游组里没有这一档"),
        }
    }
    if servers.is_empty() {
        ctx.uns(
            "upstream 空列表",
            b.line,
            "这个上游组一台后端都没翻出来,草稿里没有它;引用它的 location 会被 check 拒",
        );
        return;
    }
    // 上游名是 slug 出来的,只含 `[A-Za-z0-9_-]`,不需要引号 —— 加了引号只是让草稿更难读。
    let mut y = format!("  {id}:\n    servers:\n");
    y.push_str(&servers);
    if let Some(a) = algorithm {
        y.push_str(&format!("    algorithm: {a}\n"));
    }
    if let Some(c) = max_conns {
        y.push_str(&format!("    max_conns: {c}\n"));
        if mixed_cap {
            ctx.dif(
                "upstream server max_conns",
                b.line,
                "nginx 的上限是每台 server 一个数,orbweb 是整组一个数;草稿写了其中最小的那个",
            );
        }
    }
    if let Some((fall, ft)) = passive {
        y.push_str("    passive:\n");
        y.push_str(&format!("      fall: {fall}\n"));
        y.push_str(&format!("      fail_timeout: {}\n", quote(&ft)));
    }
    if ctx.upstreams.contains_key(&id) {
        ctx.uns(
            "重名的 upstream",
            b.line,
            &format!("`{name}` 在这份配置里出现了两次,草稿只留了一份"),
        );
        return;
    }
    ctx.upstreams.insert(id, y);
}

#[derive(Default)]
struct Inherit {
    root: Option<String>,
    add_headers: Vec<(String, String)>,
    set_headers: Vec<(String, String)>,
    connect_timeout: Option<String>,
    read_timeout: Option<String>,
    write_timeout: Option<String>,
}

fn translate_server(
    ctx: &mut Ctx,
    b: &Blk,
    http_root: Option<&str>,
    http_body: Option<&str>,
) -> Site {
    ctx.file = b.file.clone();
    let mut s = Site {
        line: b.line,
        file: b.file.clone(),
        max_body: http_body.map(str::to_string),
        ..Default::default()
    };
    let mut cert: Option<String> = None;
    let mut key: Option<String> = None;
    let mut http2_on = false;
    let mut inh = Inherit {
        root: http_root.map(str::to_string),
        ..Default::default()
    };
    let mut listen_args: Vec<(Vec<String>, usize)> = Vec::new();
    let mut realm: Option<String> = None;
    let mut passwd: Option<String> = None;
    let mut server_limits: Option<(u64, u64)> = None;

    for n in &b.kids {
        let dir = match n {
            Node::Dir(d) => d,
            Node::Blk(blk) if blk.name == "location" => continue,
            Node::Blk(blk) if blk.name == "if" => {
                ctx.uns(
                    "if",
                    blk.line,
                    "条件块没有对应的档;按路径分流写多条 location,按头/cookie 分流写 locations[].split.rules",
                );
                continue;
            }
            Node::Blk(blk) if blk.name == "types" => {
                ctx.uns(
                    "types",
                    blk.line,
                    "扩展名到 Content-Type 的表在 server.mime_types",
                );
                continue;
            }
            Node::Blk(blk) => {
                ctx.uns(
                    &blk.name,
                    blk.line,
                    "这一段没有对应的 orbweb 结构,整块没进草稿",
                );
                continue;
            }
        };
        // 指令可能来自被包含的文件(`include` 是逐条拼进来的),报告要指回它真正出自哪。
        ctx.file = dir.file.clone();
        match dir.name.as_str() {
            "server_name" => {
                for a in &dir.args {
                    if a != "_" && a != "*" {
                        s.names.push(a.clone());
                    } else if a == "*" {
                        ctx.uns(
                            "server_name *",
                            dir.line,
                            "字面量 `*` 在 orbweb 里是「兜底站点」,草稿用 default_site: true 表达",
                        );
                    }
                }
                if let Some(first) = s.names.first() {
                    s.name = slug(first);
                }
                ctx.mapped += 1;
            }
            "listen" => listen_args.push((dir.args.clone(), dir.line)),
            "http2" => http2_on = dir.args.first().map(|a| a == "on").unwrap_or(true),
            "ssl_certificate" => cert = dir.args.first().cloned(),
            "ssl_certificate_key" => key = dir.args.first().cloned(),
            "root" => inh.root = dir.args.first().cloned(),
            "client_max_body_size" => s.max_body = dir.args.first().and_then(|a| size(a)),
            "access_log" => {
                let off = dir.args.first().map(|a| a == "off").unwrap_or(false);
                s.access_log = Some(!off);
                ctx.mapped += 1;
                if !off {
                    ctx.dif(
                        "access_log",
                        dir.line,
                        "orbweb 只能按站点开或关,文件与字段表在 server.access_log 统一配",
                    );
                }
            }
            "allow" | "deny" => {
                s.access.push(format!(
                    "{}: {}",
                    dir.name,
                    quote(dir.args.first().map(|a| a.as_str()).unwrap_or("all"))
                ));
                ctx.mapped += 1;
                note_access_order(ctx, dir.line);
            }
            "auth_basic" => {
                realm = Some(
                    dir.args
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "restricted".into()),
                )
            }
            "auth_basic_user_file" => passwd = dir.args.first().cloned(),
            "error_page" => {
                let (codes, target, rewritten) = split_error_page(&dir.args);
                if rewritten {
                    ctx.uns(
                        "error_page 的 =码",
                        dir.line,
                        "orbweb 不改写状态码(改了访问行会与客户端拿到的码分叉),草稿只换正文",
                    );
                }
                if codes.is_empty() || target.is_empty() {
                    ctx.uns(
                        "error_page",
                        dir.line,
                        "这个 error_page 的形状没看懂(要 `error_page 404 /404.html;` 这种),没进草稿",
                    );
                } else if target.starts_with("http://") || target.starts_with("https://") {
                    ctx.uns(
                        "error_page 指向外部 URL",
                        dir.line,
                        "orbweb 的 error_page 只发本地正文或文件,不跳转;这一条没进草稿",
                    );
                } else {
                    s.error_pages.push(render_error_page(
                        ctx,
                        &codes,
                        &target,
                        inh.root.as_deref(),
                        dir.line,
                        false,
                    ));
                    ctx.mapped += 1;
                }
            }
            "add_header" => {
                if dir.args.len() >= 2 {
                    let (k, v) = (dir.args[0].clone(), dir.args[1].clone());
                    if contains_var(&v) {
                        ctx.uns(
                            "响应头里的变量",
                            dir.line,
                            &format!("`{k}: {v}` 里的 `$…` 不会展开:orbweb 只在 rewrite 目标里展开变量,这个值会原样发出去"),
                        );
                    } else {
                        inh.add_headers.push((k, v));
                    }
                }
            }
            "proxy_set_header" => {
                if dir.args.len() == 2 {
                    inh.set_headers
                        .push((dir.args[0].clone(), dir.args[1].clone()));
                }
            }
            "proxy_read_timeout" => inh.read_timeout = dir.args.first().cloned(),
            "proxy_connect_timeout" => inh.connect_timeout = dir.args.first().cloned(),
            "proxy_send_timeout" => inh.write_timeout = dir.args.first().cloned(),
            "return" => {
                let (status, body, target) = split_return(&dir.args);
                match (status, body, target) {
                    (Some(st), None, Some(to)) => {
                        s.return_all = Some(format!("{{to: {}, status: {st}}}", quote(&to)));
                        ctx.mapped += 1;
                    }
                    (Some(st), Some(b), None) => {
                        s.return_all =
                            Some(format!("{{status: {st}, body: {}}}", quote(&b)));
                        ctx.mapped += 1;
                    }
                    (Some(st), None, None) => {
                        if st == 444 {
                            ctx.uns(
                                "return 444",
                                dir.line,
                                "nginx 的 444 是直接断开连接不回响应,orbweb 没有这一档;草稿回 404",
                            );
                            s.return_all = Some("404".to_string());
                        } else {
                            s.return_all = Some(st.to_string());
                        }
                        ctx.mapped += 1;
                    }
                    _ => ctx.uns(
                        "return",
                        dir.line,
                        "这个 return 的形状没看懂(要 `return 404;` 或 `return 301 https://…;`),没进草稿",
                    ),
                }
            }
            "limit_req" => {
                let zone = dir
                    .args
                    .iter()
                    .find_map(|a| a.strip_prefix("zone="))
                    .unwrap_or_default();
                let burst = dir
                    .args
                    .iter()
                    .find_map(|a| a.strip_prefix("burst="))
                    .and_then(|b| b.parse::<u64>().ok())
                    .unwrap_or(0);
                match ctx.zones.get(zone) {
                    Some(rate) => {
                        server_limits = Some((*rate, burst.max(*rate)));
                        ctx.mapped += 1;
                        ctx.dif(
                            "limit_req",
                            dir.line,
                            "server 级的 limit_req 落在草稿的**每一条** location 上(orbweb 的限速只有站点与 location 两级,桶名 = 站点名 + 路径);`nodelay` 的「突发立刻放行」口径不同",
                        );
                    }
                    None => ctx.uns(
                        "limit_req",
                        dir.line,
                        "引用的 limit_req_zone 没找到(或者它的计数键没翻出来),这一条限速没进草稿",
                    ),
                }
            }
            other => ctx.uns(other, dir.line, global_hint(other)),
        }
    }

    match (realm, passwd) {
        (Some(r), Some(f)) => {
            s.basic_auth = Some((r, f));
            ctx.mapped += 1;
            ctx.dif(
                "auth_basic",
                b.line,
                "nginx 的 auth_basic 可以按 location 分别开,orbweb 的 basic_auth 在站点与 location 两级;草稿放在站点级,全站都挡",
            );
        }
        (Some(_), None) | (None, Some(_)) => ctx.uns(
            "auth_basic",
            b.line,
            "realm 与口令文件要一对才有意义,只给了一半,草稿没写 basic_auth",
        ),
        (None, None) => {}
    }

    // listeners
    for (args, line) in &listen_args {
        let (addr, ssl_on, h2, def) = parse_listen(args);
        if addr.ends_with(".sock") {
            ctx.uns(
                "listen unix:",
                *line,
                "orbweb 的配置里只写 IP:port;要 unix 套接字或 systemd 交接,用 socket activation(见 docs/05)",
            );
            continue;
        }
        let id = ctx.listener(&addr, ssl_on, h2 || http2_on);
        if ssl_on {
            match (&cert, &key) {
                (Some(c), Some(k)) => {
                    if let Some(e) = ctx.listeners.iter_mut().find(|e| e.addr == addr) {
                        if e.cert.is_none() {
                            e.cert = Some(c.clone());
                            e.key = Some(k.clone());
                        }
                    }
                }
                _ => ctx.uns(
                    "listen … ssl 缺证书",
                    *line,
                    "这个口声明了 TLS 却没有 ssl_certificate/ssl_certificate_key,草稿里它是个明文口",
                ),
            }
        }
        if !s.listeners.contains(&id) {
            s.listeners.push(id);
        }
        s.default_site |= def;
        ctx.mapped += 1;
    }

    for n in &b.kids {
        let Some(blk) = n.as_block() else { continue };
        if blk.name == "location" {
            s.locs
                .push(translate_location(ctx, blk, &inh, server_limits));
        }
    }

    // server 级的响应头:orbweb 没有站点级响应头,逐条落到每条 location 上(同名不覆盖更具体的那条)。
    if !inh.add_headers.is_empty() && !s.locs.is_empty() {
        for (k, v) in &inh.add_headers {
            for l in &mut s.locs {
                l.res_headers.entry(k.clone()).or_insert_with(|| v.clone());
            }
            ctx.mapped += 1;
            ctx.dif(
                "add_header",
                b.line,
                "响应头落到草稿的每一条 location 上(orbweb 没有站点级响应头);nginx 默认只在 2xx/3xx 加、写了 `always` 才全加,orbweb 是无条件加",
            );
        }
    }
    s
}

fn note_access_order(ctx: &mut Ctx, line: usize) {
    ctx.dif(
        "allow/deny 的顺序",
        line,
        "nginx 是「最后一条匹配的算」,orbweb 是「自上而下第一条匹配的算」;草稿按原顺序抄,顺序反过来结果就反过来",
    );
}

fn split_error_page(args: &[String]) -> (Vec<String>, String, bool) {
    let mut codes: Vec<String> = Vec::new();
    let mut target = String::new();
    let mut rewritten = false;
    for a in args {
        // `error_page 404 =200 /x.html;` 与 `= /x.html`:`=` 后面紧跟的还是正文位置,只是码被改写过。
        if a.starts_with('=') {
            rewritten = true;
            continue;
        }
        if a.parse::<u16>().is_ok() || (a.len() == 3 && a.ends_with("xx")) {
            codes.push(a.to_ascii_lowercase());
        } else if target.is_empty() {
            target = a.clone();
        }
    }
    (codes, target, rewritten)
}

fn render_error_page(
    ctx: &mut Ctx,
    codes: &[String],
    target: &str,
    root: Option<&str>,
    line: usize,
    at_location: bool,
) -> String {
    // 站点级的 error_page 键在第 4 列,location 级的在第 8 列;条目缩进跟着父键走。
    let pad = if at_location { "          " } else { "      " };
    let mut out = format!("{pad}- statuses: [");
    out.push_str(
        &codes
            .iter()
            .map(|c| quote(c))
            .collect::<Vec<_>>()
            .join(", "),
    );
    out.push_str("]\n");
    let file = match root {
        Some(r) => format!("{}{}", r.trim_end_matches('/'), target),
        None => {
            ctx.uns(
                "error_page 的正文路径",
                line,
                "这条 error_page 没有 root 可以拼出真实文件路径,草稿写的是 URI,要手工改成磁盘路径",
            );
            target.to_string()
        }
    };
    out.push_str(&format!("{}  file: {}\n", pad, quote(&file)));
    ctx.dif(
        if at_location {
            "error_page(location 级)"
        } else {
            "error_page"
        },
        line,
        "orbweb 的 error_page 只换**网关自己落笔**的答话(404/403/405/502/503/504 这些),后端自己回的码不动;正文是加载时读进内存的,改文案要 reload",
    );
    out
}

fn translate_location(
    ctx: &mut Ctx,
    blk: &Blk,
    inh: &Inherit,
    server_limits: Option<(u64, u64)>,
) -> Loc {
    ctx.file = blk.file.clone();
    let mut modifier = "";
    let mut pattern = "";
    for a in &blk.args {
        match a.as_str() {
            "=" | "~" | "~*" | "^~" => modifier = a,
            _ if pattern.is_empty() => pattern = a,
            _ => {}
        }
    }
    let mut loc = Loc {
        matching: match modifier {
            "=" => "exact",
            "^~" => "prefix_stop",
            "~" | "~*" => "regex",
            _ => "prefix",
        },
        path: pattern.to_string(),
        ..Default::default()
    };
    if modifier == "~*" {
        loc.path = format!("(?i){pattern}");
        ctx.dif(
            "location ~*",
            blk.line,
            "大小写不敏感靠目标正则自带 `(?i)` 实现;orbweb 用的是 Rust regex 引擎,nginx 的 PCRE 写法里前瞻、后顾、反向引用不支持,这条模式要人看一眼",
        );
    }
    if pattern.starts_with('@') {
        ctx.uns(
            "location @名字",
            blk.line,
            "命名 location 没有对应的档;它通常被 try_files / error_page 引用,那两处要改成直接写路径。草稿给它一条 404 占位,路径是编出来的,要删",
        );
        loc.path = format!("/nginx-named{}", slug(pattern));
        loc.set("return", "404");
        return loc;
    }

    let mut try_files: Option<Vec<String>> = None;
    let mut proxy_target: Option<String> = None;
    let mut has_file_root = false;
    let mut limits: Option<(u64, u64)> = None;

    for n in &blk.kids {
        let dir = match n {
            Node::Dir(d) => d,
            Node::Blk(b2) if b2.name == "if" => {
                ctx.uns(
                    "if",
                    b2.line,
                    "条件块没有对应的档;按路径分流写多条 location,按头/cookie 分流写 locations[].split.rules",
                );
                continue;
            }
            Node::Blk(b2) => {
                ctx.uns(
                    &b2.name,
                    b2.line,
                    "location 里没有带块的这一档,整块没进草稿",
                );
                continue;
            }
        };
        ctx.file = dir.file.clone();
        match dir.name.as_str() {
            "proxy_pass" => proxy_target = dir.args.first().cloned(),
            "root" => {
                loc.root = dir.args.first().cloned();
                has_file_root = true;
                ctx.mapped += 1;
            }
            "alias" => {
                loc.alias = dir.args.first().cloned();
                has_file_root = true;
                ctx.mapped += 1;
                if !loc.path.ends_with('/') && loc.matching == "prefix" {
                    ctx.dif(
                        "alias 与前缀",
                        dir.line,
                        "nginx 的 alias 要 location 以 `/` 结尾才替换得干净(否则是字符串拼接);orbweb 的 alias 是「替换掉 location 前缀」,口径不同,这条路径要核对",
                    );
                }
            }
            "index" => {
                loc.index = Some(dir.args.clone());
                ctx.mapped += 1;
            }
            "autoindex" => {
                loc.autoindex = Some(dir.args.first().map(|a| a == "on").unwrap_or(true));
                ctx.mapped += 1;
            }
            "try_files" => try_files = Some(dir.args.clone()),
            "internal" => ctx.uns(
                "internal",
                dir.line,
                "「只接受内部跳转」没有对应的档;要挡住直接访问,给这条 location 配 access 或 basic_auth",
            ),
            "client_max_body_size" => {
                if let Some(v) = dir.args.first().and_then(|a| size(a)) {
                    loc.set("max_body_size", quote(&v));
                    ctx.mapped += 1;
                }
            }
            "proxy_read_timeout" => {
                if let Some(v) = dir.args.first() {
                    loc.set("read_timeout", quote(v));
                    ctx.mapped += 1;
                }
            }
            "proxy_connect_timeout" => {
                if let Some(v) = dir.args.first() {
                    loc.set("connect_timeout", quote(v));
                    ctx.mapped += 1;
                }
            }
            "proxy_send_timeout" => {
                if let Some(v) = dir.args.first() {
                    loc.set("write_timeout", quote(v));
                    ctx.mapped += 1;
                }
            }
            "allow" | "deny" => {
                loc.access.push(format!(
                    "{}: {}",
                    dir.name,
                    quote(dir.args.first().map(|a| a.as_str()).unwrap_or("all"))
                ));
                ctx.mapped += 1;
                note_access_order(ctx, dir.line);
            }
            "auth_basic" | "auth_basic_user_file" => ctx.uns(
                &dir.name,
                dir.line,
                "location 级的 basic_auth 要 realm 与口令文件成对写在同一条 location 上,草稿只认站点级那一对",
            ),
            "limit_req" => {
                let zone = dir.args.iter().find_map(|a| a.strip_prefix("zone=")).unwrap_or_default();
                let burst = dir
                    .args
                    .iter()
                    .find_map(|a| a.strip_prefix("burst="))
                    .and_then(|b| b.parse::<u64>().ok())
                    .unwrap_or(0);
                match ctx.zones.get(zone) {
                    Some(rate) => {
                        limits = Some((*rate, burst.max(*rate)));
                        ctx.mapped += 1;
                        ctx.dif(
                            "limit_req",
                            dir.line,
                            "nginx 是「秒速率 + 突发桶 + nodelay」,orbweb 的 limits 是 rate/burst 两个数(桶名 = 站点名 + 路径),`nodelay` 的「突发立刻放行」口径不同",
                        );
                    }
                    None => ctx.uns(
                        "limit_req",
                        dir.line,
                        "引用的 limit_req_zone 没找到(或者它的计数键没翻出来),这一条限速没进草稿",
                    ),
                }
            }
            "limit_conn" | "limit_conn_zone" => ctx.uns(
                &dir.name,
                dir.line,
                "并发连接数上限没有对应的档;请求速率用 locations[].limits",
            ),
            "error_page" => {
                let (codes, target, rewritten) = split_error_page(&dir.args);
                if codes.is_empty() || target.is_empty() {
                    ctx.uns(
                        "error_page",
                        dir.line,
                        "这个 error_page 的形状没看懂(要 `error_page 404 /404.html;` 这种),没进草稿",
                    );
                } else if target.starts_with("http://") || target.starts_with("https://") {
                    ctx.uns(
                        "error_page 指向外部 URL",
                        dir.line,
                        "orbweb 的 error_page 只发本地正文或文件,不跳转;这一条没进草稿",
                    );
                } else {
                    if rewritten {
                        ctx.uns(
                            "error_page 的 =码",
                            dir.line,
                            "orbweb 不改写状态码(改了访问行会与客户端拿到的码分叉),草稿只换正文",
                        );
                    }
                    let root = loc.root.clone().or_else(|| loc.alias.clone()).or_else(|| inh.root.clone());
                    loc.error_pages.push(render_error_page(
                        ctx,
                        &codes,
                        &target,
                        root.as_deref(),
                        dir.line,
                        true,
                    ));
                    ctx.mapped += 1;
                }
            }
            "expires" => {
                let v = dir.args.first().cloned().unwrap_or_default();
                let value = match v.as_str() {
                    "off" | "modified" | "-1" => None,
                    "max" => Some("public, max-age=31536000, immutable".to_string()),
                    "epoch" => Some("public, max-age=0".to_string()),
                    _ => Some(format!("public, max-age={v}")),
                };
                match value {
                    Some(val) => {
                        loc.res_headers
                            .insert("Cache-Control".to_string(), val);
                        ctx.mapped += 1;
                        ctx.dif(
                            "expires",
                            dir.line,
                            "翻成了 Cache-Control 响应头;nginx 的 `expires` 还会发 Expires 头并参与条件请求,要真缓存是 locations[].cache 那一档",
                        );
                    }
                    None => ctx.uns(
                        "expires",
                        dir.line,
                        "这个取值(off / modified / -1)没有对应的写法,要缓存语义看 locations[].cache",
                    ),
                }
            }
            "add_header" => {
                if dir.args.len() >= 2 {
                    let (k, v) = (dir.args[0].clone(), dir.args[1].clone());
                    if contains_var(&v) {
                        ctx.uns(
                            "响应头里的变量",
                            dir.line,
                            &format!("`{k}: {v}` 里的 `$…` 不会展开:orbweb 只在 rewrite 目标里展开变量,这个值会原样发出去"),
                        );
                    } else {
                        loc.res_headers.insert(k, v);
                        ctx.mapped += 1;
                    }
                }
            }
            "proxy_set_header" => {
                if dir.args.len() == 2 {
                    req_header(ctx, &mut loc, &dir.args[0], &dir.args[1], dir.line);
                }
            }
            "proxy_hide_header" => {
                for h in &dir.args {
                    loc.res_headers.remove(h);
                }
                ctx.uns(
                    &dir.name,
                    dir.line,
                    "删后端响应头是 locations[].clear_response_headers(要一个列表),草稿没写",
                );
            }
            "proxy_pass_request_headers" => ctx.uns(
                &dir.name,
                dir.line,
                "整批不转发请求头没有对应的档,按名字删是 locations[].clear_request_headers",
            ),
            "proxy_next_upstream" => {
                ctx.mapped += 1;
                ctx.dif(
                    "proxy_next_upstream",
                    dir.line,
                    "换后端的条件在 upstreams.*.next_upstream.statuses / non_idempotent;nginx 默认不重试非幂等请求,orbweb 也是默认不重试",
                );
            }
            "return" => {
                let (status, body, target) = split_return(&dir.args);
                match (status, body, target) {
                    (Some(st), None, Some(to)) => {
                        loc.set("rewrite", format!("{{to: {}, status: {st}}}", quote(&to)));
                        ctx.mapped += 1;
                        let unknown = unknown_vars(&to);
                        if !unknown.is_empty() {
                            ctx.uns(
                                "rewrite 目标里的变量",
                                dir.line,
                                &format!(
                                    "`{}` 不认:orbweb 只展开 $host $scheme $uri $path $query $request_uri",
                                    unknown.join(" ")
                                ),
                            );
                        }
                    }
                    (Some(444), _, _) => ctx.uns(
                        "return 444",
                        dir.line,
                        "nginx 的 444 是直接断开连接不回响应,orbweb 没有这一档;这条 location 没进草稿,自己挑一个码",
                    ),
                    (Some(st), Some(b), None) => {
                        loc.set("return", format!("{{status: {st}, body: {}}}", quote(&b)));
                        ctx.mapped += 1;
                    }
                    (Some(st), None, None) => {
                        loc.set("return", st.to_string());
                        ctx.mapped += 1;
                    }
                    _ => ctx.uns(
                        "return",
                        dir.line,
                        "这个 return 的形状没看懂(要 `return 404;` 或 `return 301 https://…;`),没进草稿",
                    ),
                }
            }
            "rewrite" => {
                let pattern_re = dir.args.first().cloned().unwrap_or_default();
                let target = dir.args.get(1).cloned().unwrap_or_default();
                let flag = dir.args.last().cloned().unwrap_or_default();
                if target.is_empty() || pattern_re == target {
                    ctx.uns(
                        "rewrite",
                        dir.line,
                        "这个 rewrite 的形状没看懂(要 `rewrite ^/a /b last;`),没进草稿",
                    );
                    continue;
                }
                if pattern_re.contains('(') || target.contains('$') {
                    ctx.uns(
                        "rewrite 的捕获组",
                        dir.line,
                        "orbweb 的 rewrite 目标不做正则捕获替换($1 之类),这条没进草稿;要改前缀,让后端听客户端那个前缀,或写静态目标",
                    );
                    continue;
                }
                match flag.as_str() {
                    "permanent" => {
                        loc.set("rewrite", format!("{{to: {}, status: 301}}", quote(&target)));
                        ctx.mapped += 1;
                    }
                    "redirect" => {
                        loc.set("rewrite", format!("{{to: {}, status: 302}}", quote(&target)));
                        ctx.mapped += 1;
                    }
                    "break" | "last" => {
                        loc.set("rewrite", quote(&target));
                        ctx.mapped += 1;
                        ctx.dif(
                            &format!("rewrite … {flag}"),
                            dir.line,
                            "orbweb 的内部重写会重匹配 location(与 `last` 同侧);`break` 的「不再匹配」没有对应档",
                        );
                    }
                    "" => {
                        loc.set("rewrite", format!("{{to: {}, status: 302}}", quote(&target)));
                        ctx.mapped += 1;
                        ctx.dif(
                            "rewrite 没写 flag",
                            dir.line,
                            "nginx 不写 flag 等于 `last`(内部重写),草稿按 302 跳转写了 —— 要内部重写就把 rewrite 改成裸路径",
                        );
                    }
                    other => ctx.uns(
                        "rewrite 的 flag",
                        dir.line,
                        &format!("`{other}` 没有对应的档,这条 rewrite 没进草稿"),
                    ),
                }
            }
            "fastcgi_pass" | "scgi_pass" | "uwsgi_pass" | "memcached_pass" | "cgiwrap_pass" => {
                ctx.uns(
                    &dir.name,
                    dir.line,
                    "orbweb 只转 HTTP:PHP-FPM / uwsgi / memcached 这类协议要前面有一层自己的 HTTP 适配,或者把后端换成听 HTTP 的",
                )
            }
            "grpc_pass" => ctx.uns(
                "grpc_pass",
                dir.line,
                "上游 HTTP/2 已支持,但 gRPC 的端到端兼容还没验收(见 docs/15),这一条没进草稿",
            ),
            "health_check" => ctx.uns(
                "health_check",
                dir.line,
                "主动探针在 upstreams.*.health_check,不在 location 上",
            ),
            "proxy_cache" | "fastcgi_cache" | "proxy_cache_valid" | "proxy_cache_key"
            | "proxy_cache_bypass" | "proxy_cache_path" | "proxy_store" | "mirror" => ctx.uns(
                &dir.name,
                dir.line,
                "响应缓存是 locations[].cache,键、TTL、失效的写法都不同,要重写;这一条没进草稿",
            ),
            "sub_filter" | "sub_filter_once" | "sub_filter_types" => ctx.uns(
                &dir.name,
                dir.line,
                "改写响应正文没有对应的档(那要在请求路径上缓冲并重写,orbweb 不缓冲)",
            ),
            "set" => ctx.uns(
                "set",
                dir.line,
                "`set $x` 没有对应的档;orbweb 只在 rewrite 目标里展开有限的几个变量",
            ),
            "auth_request" => ctx.uns(
                "auth_request",
                dir.line,
                "orbweb 有 locations[].auth_request,但字段不同:要绝对 URL、子请求永远是 GET、不转发请求体",
            ),
            "secure_link" | "secure_link_md5" => ctx.uns(
                &dir.name,
                dir.line,
                "签名 URL 没有对应的档,要自己在后端或 auth_request 服务里做",
            ),
            "dav_methods" | "create_full_put_path" | "dav_access" => ctx.uns(
                &dir.name,
                dir.line,
                "WebDAV 不在 orbweb 的范围里",
            ),
            "mp4" | "flv" | "image_filter" => ctx.uns(
                &dir.name,
                dir.line,
                "媒体假流式与图片变换没有对应的档",
            ),
            other => ctx.uns(other, dir.line, location_hint(other)),
        }
    }

    // proxy_pass → upstream
    if let Some(t) = &proxy_target {
        match split_target(t) {
            None => ctx.uns(
                "proxy_pass",
                blk.line,
                &format!("目标 `{t}` 不是 http(s):// 的形状(多半是变量拼出来的),离线没法定后端,这一条要手工写"),
            ),
            Some((tls, authority, uri)) => {
                let name = if ctx.upstreams.contains_key(&slug(&authority)) {
                    slug(&authority)
                } else {
                    let (host, port) = match authority.rsplit_once(':') {
                        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.to_string()),
                        _ => (
                            authority.clone(),
                            if tls { "443" } else { "80" }.to_string(),
                        ),
                    };
                    let synth = ctx.synth_upstream(&host, &port, tls);
                    ctx.mapped += 1;
                    if tls {
                        ctx.dif(
                            "proxy_pass https 到地址",
                            blk.line,
                            &format!("草稿合成了 upstream `{synth}`(tls: true)。nginx 默认**不校验**后端证书,orbweb 默认校验:连不上先给 upstreams.*.ca_file,别先关 verify_cert"),
                        );
                    } else {
                        ctx.dif(
                            "proxy_pass 写的是地址",
                            blk.line,
                            &format!("`{t}` 不是 upstream 块的名字,草稿按地址合成了 upstream `{synth}`;要加权、健康检查、熔断就把它提成一个 upstream"),
                        );
                    }
                    synth
                };
                loc.set("upstream", quote(&name));
                ctx.mapped += 1;
                if !uri.is_empty() && uri != "/" {
                    ctx.dif(
                        "proxy_pass 带路径",
                        blk.line,
                        &format!(
                            "`{t}` 末尾的 `{uri}` 在 nginx 里会替换掉 location 前缀,orbweb 的 `upstream:` 不改路径 —— 后端会收到客户端原样的路径。要改前缀:让后端听这个前缀,或用 rewrite 静态改写"
                        ),
                    );
                }
                if tls && ctx.upstreams.contains_key(&slug(&authority)) {
                    ctx.dif(
                        "proxy_pass https 到 upstream 名",
                        blk.line,
                        "TLS 连后端要写在 upstream 块上(tls: true、sni、verify_cert),草稿没改那个块 —— 谁说了算以 orbweb 的字段为准",
                    );
                }
            }
        }
    }

    // try_files → fallback
    if let Some(args) = &try_files {
        let last = args.last().cloned().unwrap_or_default();
        let middle: Vec<String> = args[..args.len() - 1]
            .iter()
            .filter(|a| !a.contains('$'))
            .cloned()
            .collect();
        if last.starts_with('=') {
            if last != "=404" {
                ctx.uns(
                    "try_files 的兜底码",
                    blk.line,
                    &format!(
                        "`{last}` 这种自定义兜底状态码没有对应的档(orbweb 找不到文件就是 404)"
                    ),
                );
            } else {
                ctx.mapped += 1;
            }
        } else if last.starts_with('@') {
            ctx.uns(
                "try_files 指向命名 location",
                blk.line,
                "命名 location 没有对应的档;把那个 location 的内容直接写成 fallback,或给它一条 location",
            );
        } else if !last.is_empty() {
            loc.fallback = Some(last);
            ctx.mapped += 1;
            if middle.len() > 1 {
                ctx.dif(
                    "try_files 的多级候选",
                    blk.line,
                    &format!(
                        "nginx 会依次试 {} 这些真实文件;orbweb 的 fallback 是「入口文件 + 逐级父目录」这一条链,与 `$uri/` 那一档近似但不等价",
                        middle.join(" ")
                    ),
                );
            }
            if !has_file_root && inh.root.is_none() {
                ctx.uns(
                    "fallback 没有 root",
                    blk.line,
                    "orbweb 的 fallback 要这条 location 有 root 或 alias,草稿里它没有,`check` 会拒",
                );
            }
            ctx.dif(
                "try_files → fallback",
                blk.line,
                "口径见 docs/18:fallback 只接「没落上任何文件」的请求,而且默认只发给深链(资源 miss 直接 404);要 nginx 那种「什么都发外壳」写 fallback_scope: all",
            );
        }
    }

    // 站点级继承
    if !has_file_root && proxy_target.is_none() && !loc.has("return") {
        loc.root = inh.root.clone();
    }
    // 自己的 limit_req 优先,其次才是 server 级那一份。
    if let Some((rate, burst)) = limits.or(server_limits) {
        loc.set("limits", format!("{{rate: {rate}, burst: {burst}}}"));
    }
    if proxy_target.is_some() {
        for (k, v) in [
            ("connect_timeout", &inh.connect_timeout),
            ("read_timeout", &inh.read_timeout),
            ("write_timeout", &inh.write_timeout),
        ] {
            if let Some(v) = v {
                loc.set(k, quote(v));
                ctx.mapped += 1;
            }
        }
        for (k, v) in &inh.set_headers {
            req_header(ctx, &mut loc, k, v, blk.line);
        }
    }
    // server 级的 add_header 由 `translate_server` 在 location 全建好之后统一落,那里报一次差异。
    // 一条 location 总得有个动作。里面全是翻不动的指令时(fastcgi_pass 那种),不占位就是
    // 一份过不了 `check` 的草稿 —— 而占位必须点名,否则「404 占位」看起来像是原配置的意思。
    if !loc.has("upstream")
        && !loc.has("return")
        && !loc.has("rewrite")
        && loc.root.is_none()
        && loc.alias.is_none()
    {
        loc.set("return", "404");
        ctx.uns(
            "空的 location",
            blk.line,
            "这条 location 里能翻成 orbweb 的动作一个都没有(逐条原因见上面的报告),草稿给它一条 404 占位,否则 `check` 会拒 —— 要保留这条路径得自己写后端",
        );
    }
    loc
}

/// orbweb 在 rewrite 目标里只展开这六个;别的一律点名。
fn unknown_vars(t: &str) -> Vec<String> {
    const KNOWN: [&str; 6] = [
        "$request_uri",
        "$scheme",
        "$host",
        "$uri",
        "$path",
        "$query",
    ];
    let mut rest = t.to_string();
    for k in KNOWN {
        rest = rest.replace(k, "");
    }
    let mut out: Vec<String> = Vec::new();
    for seg in rest.split('$').skip(1) {
        if seg.is_empty() {
            continue;
        }
        let name: String = seg
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() && !out.contains(&format!("${name}")) {
            out.push(format!("${name}"));
        }
    }
    out
}

fn contains_var(v: &str) -> bool {
    let mut prev = ' ';
    for c in v.chars() {
        if c == '$' && prev != '\\' {
            return true;
        }
        prev = c;
    }
    false
}

/// nginx 的 `proxy_set_header` → orbweb 的 `request_headers`,但那几条默认行为要认出来:
/// 照着抄会把网关本来就会做的事写成覆盖,或者把不展开的变量原样发到后端。
fn req_header(ctx: &mut Ctx, loc: &mut Loc, name: &str, value: &str, line: usize) {
    let lower = name.to_ascii_lowercase();
    let known = [
        (
            "host",
            "`Host` 不用写:orbweb 保留客户端的 Host 原样发,要改写是 locations[].host_rewrite",
        ),
        (
            "x-forwarded-for",
            "`X-Forwarded-For` 由 locations[].proxy_headers(默认开)追加;要让 XFF 里的地址算数,是 server.real_ip_from",
        ),
        (
            "x-real-ip",
            "orbweb 发 X-Forwarded-For,不发 X-Real-IP;后端读 XFF,或者在 real_ip_from 之后自己加",
        ),
        (
            "x-forwarded-proto",
            "`X-Forwarded-Proto` 由 proxy_headers 发,不用写",
        ),
        (
            "x-forwarded-host",
            "`X-Forwarded-Host` 由 proxy_headers 发,不用写",
        ),
        (
            "connection",
            "`Connection` 是逐跳头,orbweb 自己管,写了也不生效",
        ),
    ];
    if let Some((_, hint)) = known.iter().find(|(n, _)| *n == lower) {
        ctx.dif(&format!("proxy_set_header {name}"), line, hint);
        return;
    }
    // `proxy_set_header X "";` 是 nginx 的「这个头别发」,对应 clear_request_headers。
    if value.is_empty() {
        if !loc.clear_req.iter().any(|h| h == name) {
            loc.clear_req.push(name.to_string());
        }
        ctx.mapped += 1;
        return;
    }
    if contains_var(value) {
        ctx.uns(
            "请求头里的变量",
            line,
            &format!("`{name}: {value}` 里的 `$…` 不会展开:orbweb 只在 rewrite 目标里展开变量,这个值会原样发上去"),
        );
        return;
    }
    loc.req_headers.insert(name.to_string(), value.to_string());
    ctx.mapped += 1;
}

fn split_return(args: &[String]) -> (Option<u16>, Option<String>, Option<String>) {
    let Some(first) = args.first() else {
        return (None, None, None);
    };
    let Ok(status) = first.parse::<u16>() else {
        return (None, None, None);
    };
    if matches!(status, 301 | 302 | 303 | 307 | 308) && args.len() == 2 {
        return (Some(status), None, Some(args[1].clone()));
    }
    if args.len() == 1 {
        return (Some(status), None, None);
    }
    (Some(status), Some(args[1..].join(" ")), None)
}

fn location_hint(name: &str) -> &'static str {
    match name {
        "gzip" | "brotli" | "zstd" => "压缩在 locations[].gzip / brotli / zstd,键名与默认值不同",
        "proxy_buffering" | "proxy_request_buffering" => {
            "orbweb 的转发本来就是流式的,不整包缓冲,这个开关没有对应档"
        }
        "proxy_http_version" => "连后端用 HTTP/1.1 还是 h2 在 upstreams.*.h2,不在 location 上",
        "proxy_ssl_verify" => {
            "orbweb **默认校验**后端证书,要关是 upstreams.*.verify_cert: false(先想清楚为什么)"
        }
        "proxy_ssl_server_name" => "SNI 在 upstreams.*.sni,默认用后端地址",
        "proxy_ssl_session_reuse" | "proxy_redirect" | "proxy_method" | "proxy_bind" => {
            "没有对应的档,已忽略"
        }
        "proxy_next_upstream_tries" => "重试次数在 upstreams.*.retries 与 server.max_retries",
        "send_timeout" => "往客户端写的下限是 locations[].min_send_rate,不是同一个口径",
        "slice" => "分段回源没有对应的档",
        "content_by_lua_block"
        | "access_by_lua_block"
        | "header_filter_by_lua_block"
        | "body_filter_by_lua_block"
        | "init_worker_by_lua_block"
        | "lua_shared_dict" => "Lua 扩展没有对应的档,这段逻辑要搬到后端或 auth_request 服务里",
        "priority" | "log_not_found" | "absolute_redirect" => "没有对应的档,已忽略",
        _ => "orbweb 没有这一档,已忽略",
    }
}

// --------------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> Draft {
        let nodes = parse(text, "nginx.conf").expect("parses");
        translate(&nodes, "nginx.conf")
    }

    fn tags(d: &Draft, kind: Kind) -> Vec<String> {
        d.notes
            .iter()
            .filter(|n| n.kind == kind)
            .map(|n| n.tag.clone())
            .collect()
    }

    #[test]
    fn a_proxying_server_becomes_a_site_with_an_upstream() {
        let d = t(r#"
            upstream api { server 10.0.0.11:8080; server 10.0.0.12:8080 weight=3; }
            server {
                listen 80;
                server_name api.example.com;
                location / { proxy_pass http://api; }
            }
            "#);
        assert!(d.yaml.contains("\n  api:\n"), "{}", d.yaml);
        assert!(d.yaml.contains("upstream: api"), "{}", d.yaml);
        assert!(d.yaml.contains("weight: 3"), "{}", d.yaml);
        assert!(
            d.yaml.contains("server_names: [api.example.com]"),
            "{}",
            d.yaml
        );
        assert_eq!(d.sites, 1);
        assert_eq!(d.count(Kind::Unsupported), 0, "{:?}", d.notes);
    }

    #[test]
    fn the_server_cap_and_least_conn_come_across() {
        // `max_conns` 写在每台 server 上,`least_conn` 写在 upstream 里:两样都要落地,而且
        // `least_conn` 不再被降级成 random(orbweb 有自己的最少连接,见 `pool::LeastConn`)。
        let d = t(r#"
            upstream api { least_conn; server 10.0.0.11:8080 max_conns=20; server 10.0.0.12:8080 max_conns=20; }
            server { listen 80; server_name a.example.com; location / { proxy_pass http://api; } }
            "#);
        assert!(d.yaml.contains("algorithm: least_conn"), "{}", d.yaml);
        assert!(d.yaml.contains("max_conns: 20"), "{}", d.yaml);
        assert!(
            !tags(&d, Kind::Differs)
                .iter()
                .any(|x| x.contains("max_conns")),
            "两台写的一样就不该报差异: {:?}",
            tags(&d, Kind::Differs)
        );

        // 两台写得不一样:orbweb 的键是整组一个数,草稿取最小的那个,并把这一笔记在账上。
        let m = t(r#"
            upstream api { server 10.0.0.11:8080 max_conns=20; server 10.0.0.12:8080 max_conns=5; }
            server { listen 80; server_name a.example.com; location / { proxy_pass http://api; } }
            "#);
        assert!(m.yaml.contains("max_conns: 5"), "{}", m.yaml);
        assert!(
            tags(&m, Kind::Differs)
                .iter()
                .any(|x| x.contains("max_conns")),
            "压平成一个数这件事必须说出来: {:?}",
            tags(&m, Kind::Differs)
        );
    }

    /// 验收口径浓缩成一条测试:翻不动的指令必须**点名并带行号**,不许悄悄丢掉。
    #[test]
    fn what_it_cannot_translate_is_named_with_its_line() {
        let d = t(r#"
            server {
                listen 80;
                server_name a.example.com;
                gzip on;
                location / {
                    proxy_pass http://a.example.com:9;
                    auth_basic "private";
                    if ($http_x) { set $y 1; }
                    fastcgi_pass unix:/run/php.sock;
                }
            }
            "#);
        let report = d.report("nginx.conf");
        for want in ["gzip", "auth_basic", "if", "fastcgi_pass"] {
            assert!(report.contains(want), "报告里该有 {want}:\n{report}");
        }
        assert!(report.contains(":10:"), "{report}");
        assert!(tags(&d, Kind::Unsupported).contains(&"fastcgi_pass".to_string()));
    }

    /// `proxy_pass http://x/api/` 在 nginx 里改路径,`upstream:` 在 orbweb 里不改。不写清楚
    /// 就是这个模块存在的理由。
    #[test]
    fn a_proxy_pass_with_a_path_is_flagged_as_different() {
        let d = t(r#"
            upstream api { server 10.0.0.11:80; }
            server {
                listen 80;
                server_name a.example.com;
                location /v1/ { proxy_pass http://api/api/; }
            }
            "#);
        let report = d.report("nginx.conf");
        assert!(report.contains("语义差异"), "{report}");
        assert!(report.contains("不改路径"), "{report}");
    }

    #[test]
    fn static_roots_and_try_files_map_onto_fallback() {
        let d = t(r#"
            server {
                listen 80;
                server_name spa.example.com;
                root /var/www/dist;
                location / { try_files $uri $uri/ /index.html; }
            }
            "#);
        assert!(d.yaml.contains("root: /var/www/dist"), "{}", d.yaml);
        assert!(d.yaml.contains("fallback: /index.html"), "{}", d.yaml);
        assert!(
            d.report("nginx.conf").contains("docs/18"),
            "{}",
            d.report("nginx.conf")
        );
    }

    #[test]
    fn redirects_and_returns_survive_and_captures_are_named() {
        let d = t(r#"
            server {
                listen 80;
                server_name a.example.com;
                location /old/ { rewrite ^/old/(.*)$ /new/$1 permanent; }
                location /gone { return 410; }
                location /here { return 200 "ok\n"; }
                location /jump { rewrite ^/jump https://b.example.com permanent; }
            }
            "#);
        assert!(
            d.report("nginx.conf").contains("捕获组"),
            "{}",
            d.report("nginx.conf")
        );
        assert!(d.yaml.contains("return: 410"), "{}", d.yaml);
        assert!(d.yaml.contains("status: 200"), "{}", d.yaml);
        assert!(d.yaml.contains("status: 301"), "{}", d.yaml);
    }

    #[test]
    fn a_tls_listener_carries_the_certificates() {
        let d = t(r#"
            server {
                listen 443 ssl http2;
                server_name a.example.com;
                ssl_certificate /etc/ssl/a.crt;
                ssl_certificate_key /etc/ssl/a.key;
                location / { root /srv/a; }
            }
            "#);
        assert!(d.yaml.contains("l-443-tls"), "{}", d.yaml);
        assert!(d.yaml.contains("cert: /etc/ssl/a.crt"), "{}", d.yaml);
        assert!(d.yaml.contains("h2: true"), "{}", d.yaml);
    }

    #[test]
    fn a_proxied_address_gets_a_synthesized_upstream() {
        let d = t(r#"
            server {
                listen 80;
                server_name a.example.com;
                location / { proxy_pass http://10.0.0.9:8080; }
            }
            "#);
        assert!(d.yaml.contains("upstreams:"), "{}", d.yaml);
        assert!(d.yaml.contains("\"10.0.0.9:8080\""), "{}", d.yaml);
        assert!(d.yaml.contains("upstream: up-10-0-0-9-8080"), "{}", d.yaml);
    }

    /// 写死的文件名读不到必须报出来 —— 那等于少了一批虚拟主机,而草稿看起来是完整的。
    #[test]
    fn an_unreadable_include_is_reported() {
        let nodes = parse(
            "http { include /etc/nginx/conf.d/missing.conf; server { listen 80; } }",
            "nginx.conf",
        )
        .expect("parses");
        let mut problems = Vec::new();
        let out = expand_includes(
            nodes,
            Path::new("/etc/nginx"),
            &|_| None,
            "nginx.conf",
            &mut problems,
        );
        assert!(!problems.is_empty(), "读不到必须报出来: {problems:?}");
        assert!(problems[0].contains("missing.conf"), "{problems:?}");
        assert!(
            out.iter()
                .any(|n| n.as_block().map(|b| b.name == "http").unwrap_or(false))
        );
    }

    /// 通配没匹配上是 nginx 的正常情况(`conf.d/*.conf` 目录是空的),不报。
    #[test]
    fn an_empty_glob_include_is_not_a_problem() {
        let nodes = parse(
            "http { include /no/such/dir/*.conf; server { listen 80; } }",
            "nginx.conf",
        )
        .expect("parses");
        let mut problems = Vec::new();
        expand_includes(
            nodes,
            Path::new("/etc/nginx"),
            &|_| None,
            "nginx.conf",
            &mut problems,
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    /// 自引用的 `include` 是最容易打出来的一种环(`include conf.d/*.conf;` 里有个文件又写回
    /// `../conf.d/*.conf;` 也算)。nginx 自己不设上限,这种配置会把它的解析器递归到崩;这里的
    /// 口径是**停手 + 点名**,报告里要看得见是哪一处。
    #[test]
    fn an_include_cycle_stops_instead_of_recursing() {
        let nodes = parse(
            "http { include nginx.conf; server { listen 80; server_name a.example; } }",
            "nginx.conf",
        )
        .expect("parses");
        let mut problems = Vec::new();
        let out = expand_includes(
            nodes,
            Path::new("."),
            &|_| Some("http { include nginx.conf; }".to_string()),
            "nginx.conf",
            &mut problems,
        );
        let loops = problems.iter().filter(|p| p.contains("include 环")).count();
        assert_eq!(loops, 1, "环要停手并且只点一次名: {problems:?}");
        // 停手之后草稿照出:那一句 include 被跳过,同层的 server 还在。
        let d = translate(&out, "nginx.conf");
        assert!(d.yaml.contains("a.example"), "{}", d.yaml);
    }

    /// 括号不配对(或者有人拿机器生成的深东西来喂)不能变成段错误。
    #[test]
    fn absurd_nesting_is_an_error_not_a_crash() {
        // 要写成 `server {` 一层层套:光是一串 `{` 会先撞上「`{` 前面没有块名」那条,量不到深度。
        let deep = "server { ".repeat(4000) + &" }".repeat(4000);
        let e = parse(&deep, "deep.conf").expect_err("要报错,不能把栈吃光");
        assert!(e.contains("嵌套超过"), "{e}");
    }

    #[test]
    fn an_include_that_exists_is_spliced_in() {
        let nodes = parse("http { include vhosts/a.conf; }", "nginx.conf").expect("parses");
        let mut problems = Vec::new();
        let out = expand_includes(
            nodes,
            Path::new("/etc/nginx"),
            &|p| {
                (p.to_string_lossy() == "/etc/nginx/vhosts/a.conf")
                    .then(|| "server { listen 8080; server_name z.example; }".to_string())
            },
            "nginx.conf",
            &mut problems,
        );
        assert!(problems.is_empty(), "{problems:?}");
        let d = translate(&out, "nginx.conf");
        assert!(d.yaml.contains("z.example"), "{}", d.yaml);
        assert!(d.yaml.contains("l-8080"), "{}", d.yaml);
    }

    #[test]
    fn a_broken_file_names_the_line_and_stops() {
        let e = parse("listen 80\n", "nginx.conf").unwrap_err();
        assert!(e.contains("missing its `;`"), "{e}");
        let e = parse("server { listen 80 \n", "nginx.conf").unwrap_err();
        assert!(e.contains("never closed"), "{e}");
        let e2 = parse("server { listen 80; } }", "nginx.conf").unwrap_err();
        assert!(e2.contains("stray"), "{e2}");
        let e3 = parse("server { listen 80;", "nginx.conf").unwrap_err();
        assert!(e3.contains("never closed"), "{e3}");
    }

    #[test]
    fn quotes_and_comments_do_not_confuse_the_split() {
        let d = t(r#"
            server {
                listen 80;
                server_name a.example.com;   # 注释里有 ; 和 {
                location / {
                    add_header X-Frame "SAMEORIGIN";
                    add_header X-Note "a; b";
                    root /srv/a;
                }
            }
            "#);
        assert!(d.yaml.contains("X-Frame: SAMEORIGIN"), "{}", d.yaml);
        // `;` 在 YAML 的普通标量里不是特殊字符,不需要引号;要紧的是它没被当成两条指令。
        assert!(d.yaml.contains("X-Note: a; b"), "{}", d.yaml);
    }

    #[test]
    fn limit_req_maps_onto_limits_with_the_difference_named() {
        let d = t(r#"
            limit_req_zone $binary_remote_addr zone=one:10m rate=5r/s;
            server {
                listen 80;
                server_name a.example.com;
                location / { limit_req zone=one burst=20 nodelay; proxy_pass http://a.example.com:1; }
            }
            "#);
        assert!(d.yaml.contains("rate: 5"), "{}", d.yaml);
        assert!(d.yaml.contains("burst: 20"), "{}", d.yaml);
        assert!(
            d.report("nginx.conf").contains("nodelay"),
            "{}",
            d.report("nginx.conf")
        );
    }

    /// 一个 zone 的速率来自 `$binary_remote_addr` 之外的键时,限速整条不进草稿并点名 ——
    /// 悄悄放宽限速比不翻更糟。
    #[test]
    fn a_zone_keyed_on_something_else_refuses_to_become_a_limit() {
        let d = t(r#"
            limit_req_zone $http_x_api_key zone=one:10m rate=5r/s;
            server {
                listen 80;
                server_name a.example.com;
                location / { limit_req zone=one; proxy_pass http://a.example.com:1; }
            }
            "#);
        assert!(!d.yaml.contains("limits"), "{}", d.yaml);
        let report = d.report("nginx.conf");
        assert!(report.contains("limit_req_zone"), "{report}");
        assert!(report.contains("limit_req"), "{report}");
    }

    #[test]
    fn a_variable_in_a_header_value_is_not_silently_forwarded() {
        let d = t(r#"
            server {
                listen 80;
                server_name a.example.com;
                location / {
                    add_header X-Req-Id $request_id;
                    proxy_set_header X-Who $remote_addr;
                    proxy_pass http://a.example.com:1;
                }
            }
            "#);
        let report = d.report("nginx.conf");
        assert!(report.contains("请求头里的变量"), "{report}");
        assert!(report.contains("响应头里的变量"), "{report}");
        assert!(!d.yaml.contains("$request_id"), "{}", d.yaml);
        assert!(!d.yaml.contains("$remote_addr"), "{}", d.yaml);
    }

    /// nginx 那几个 `proxy_set_header` 是网关默认就在做的事,照抄会变成覆盖默认行为。
    #[test]
    fn the_forwarding_headers_nginx_always_sets_are_named_not_copied() {
        let d = t(r#"
            server {
                listen 80;
                server_name a.example.com;
                location / {
                    proxy_set_header Host $host;
                    proxy_set_header X-Real-IP $remote_addr;
                    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
                    proxy_set_header X-Custom keep;
                    proxy_pass http://a.example.com:1;
                }
            }
            "#);
        assert!(!d.yaml.contains("X-Real-IP"), "{}", d.yaml);
        assert!(!d.yaml.contains("X-Forwarded-For"), "{}", d.yaml);
        assert!(d.yaml.contains("X-Custom: keep"), "{}", d.yaml);
        let report = d.report("nginx.conf");
        assert!(report.contains("proxy_headers"), "{report}");
    }

    #[test]
    fn the_draft_is_valid_orbweb_configuration() {
        // 这个模块最要紧的一条断言:草稿要能过 orbweb 自己的校验,否则「出草稿」没意义。
        let cert = format!("{}/conf/certs/example.crt", env!("CARGO_MANIFEST_DIR"));
        let key = format!("{}/conf/certs/example.key", env!("CARGO_MANIFEST_DIR"));
        // nginx 的正文里满是 `{}`,所以走 replace 而不是 format!。
        let text = r#"
            upstream api { server 10.0.0.11:8080; server 10.0.0.12:8080 weight=2; least_conn; }
            limit_req_zone $binary_remote_addr zone=one:10m rate=5r/s;
            server {
                listen 80;
                listen 443 ssl http2;
                server_name a.example.com;
                ssl_certificate @@CERT@@;
                ssl_certificate_key @@KEY@@;
                client_max_body_size 20m;
                allow 10.0.0.0/8;
                deny all;
                location / {
                    proxy_pass http://api;
                    proxy_read_timeout 60s;
                    limit_req zone=one burst=20 nodelay;
                }
                location /healthz { return 200 "ok\n"; }
                location = /exact { return 204; }
                location ^~ /stop { proxy_pass http://10.0.0.1:81; }
                location ~ ^/re(gex) { return 200; }
                location /old/ { rewrite ^/old /new last; }
                location /files/ { alias /srv/files/; autoindex on; }
                location /app/ { root /srv/app; try_files $uri /app/index.html; expires 1h; }
                location /jump { rewrite ^/jump https://b.example.com permanent; }
            }
            server {
                listen 80 default_server;
                server_name _;
                return 444;
            }
            "#
        .replace("@@CERT@@", &cert)
        .replace("@@KEY@@", &key);
        let d = t(&text);
        let yaml = d.yaml.clone();
        let path = Path::new("/tmp/draft.yaml");
        // 只有草稿那一份是 YAML;类型表随便给一行,不然默认路径的 /etc/orbweb/mime.types 会被
        // 当成 mime 表逐行解析,报出一堆与草稿无关的错。
        let cfg = crate::config::Config::load_with(path, &|p| {
            if p == path {
                Ok(yaml.clone())
            } else {
                Ok("text/plain txt;\n".to_string())
            }
        })
        .unwrap_or_else(|e| panic!("草稿过不了 check:{e:#?}\n{}", d.yaml));
        assert_eq!(cfg.sites.len(), 2);
        assert_eq!(cfg.listen.len(), 2);
    }
}
