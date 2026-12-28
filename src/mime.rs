//! 扩展名 → `Content-Type` 的一张表,和那份可以拿在手里改的文件。
//!
//! 文件格式就是 nginx 的 `mime.types`:一行一个类型,后面跟它的所有扩展名,分号结束,`#` 之后是
//! 注释。选它是因为运维已经认识它,而且 `/etc/nginx/mime.types` 可以直接抄一份过来。三条口径都写进了
//! [`TABLE`] 那份文件的头部注释里(第一条与 nginx 相同,后两条是这里独有的):
//!
//! * 表里没有的扩展名发 [`DEFAULT_TYPE`],它与 nginx `default_type` 的默认值同为 `text/plain` ——
//!   同一份静态目录在两边发出来的头是一样的,迁过来的人不必再对一遍。想改这一条不必改代码:把想管的
//!   扩展名写进表里就行(表里写什么就发什么,包括 `application/octet-stream xxx;`)。
//! * 类型串原样进响应头,所以 `text/plain; charset=utf-8 txt;` 这种带参数的写法直接可用。nginx 把
//!   字符集放在另一个指令 `charset` 里(还配 `charset_types` 决定给哪些类型加),这里没有那两个指令。
//! * 改完 `orbweb reload` 就换表,不必 `--upgrade`。
//!
//! 表跟着配置一起解析([`crate::config::Config::load_with`]),跟着站点表一起原子替换:一次 reload
//! 里「新的路由」和「新的类型表」是同一瞬间生效的,不会出现路由已换、类型还是旧的那一格。解析失败是
//! 配置错误 —— 一张半截的表意味着全站资源都变成下载,那比启动失败难查得多。
//!
//! 页面自己的资源(`/ui/`)不走这张表(见 `ui.rs`):那批文件是编进二进制的,类型也该跟着二进制走,
//! 否则一张被改坏的文件能让整个页面白屏。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

/// 表里没有的扩展名发这个。与 nginx `default_type` 的默认值一致(`text/plain`):同一份静态目录在
/// 两边发出来的头一样,迁过来的人不必再对一遍。代价与 nginx 相同 —— 浏览器会把不认识的字节**当纯文本
/// 显示**而不是下载;要那个 location 老实点,给它加一条
/// `response_headers: {X-Content-Type-Options: nosniff}`。
pub const DEFAULT_TYPE: &str = "text/plain";

/// 随二进制编好的那份表,内容与仓库里的 `conf/mime.types` 是同一个文件。部署机上
/// `/etc/orbweb/mime.types` 不在时用它,所以删掉那个文件不会让全站变成下载。
const TABLE: &str = include_str!("../conf/mime.types");

/// [`DEFAULT_TYPE`] 的 owned 形式,免得每个未知类型的响应都复制一次这串字。
static DEFAULT_TYPE_ARC: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from(DEFAULT_TYPE));

/// 一张表:扩展名(小写)→ 要发出去的 `Content-Type`。
#[derive(Debug, Clone)]
pub struct MimeTable {
    map: HashMap<String, Arc<str>>,
    /// 从哪个文件读来的;`None` = [`TABLE`] 那份编进二进制的。
    pub origin: Option<PathBuf>,
}

impl Default for MimeTable {
    fn default() -> Self {
        builtin().as_ref().clone()
    }
}

/// 编进二进制的那份,只解析一次。
fn builtin() -> &'static Arc<MimeTable> {
    static BUILTIN: LazyLock<Arc<MimeTable>> = LazyLock::new(|| {
        let mut table = parse(TABLE, "conf/mime.types").expect("编进二进制的表解析不过");
        table.origin = None;
        Arc::new(table)
    });
    &BUILTIN
}

impl MimeTable {
    /// 编进二进制的那份(共享同一个 `Arc`,不重复解析)。
    pub fn builtin_arc() -> Arc<Self> {
        Arc::clone(builtin())
    }

    /// 读一个文件并解析。读不到与解析不了都是错误,由调用方并进配置的报错里。
    pub fn load(path: &Path) -> Result<Self, Vec<String>> {
        let text =
            std::fs::read_to_string(path).map_err(|e| vec![format!("{}: {e}", path.display())])?;
        let mut table = parse(&text, &path.display().to_string())?;
        table.origin = Some(path.to_path_buf());
        Ok(table)
    }

    /// 这个文件名的 `Content-Type`,表里没有就 [`DEFAULT_TYPE`]。
    ///
    /// 只看扩展名,不碰磁盘 —— 与 nginx 的 `mime.types` 同一口径。注意 `Path::extension()` 取的是
    /// 最后一个点之后的部分,所以 `app.min.js` 走 `js`,而预压缩的 `index.html.gz` 走 `gz`(它自己
    /// 就是 gzip 文件);作为替身发出去时调用方传的是它描述的那个名字。
    pub fn content_type(&self, path: &Path) -> &str {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return DEFAULT_TYPE;
        };
        if let Some(t) = self.map.get(ext) {
            return t;
        }
        // 大小写不敏感,但绝大多数扩展名本来就是小写:先免掉那次 `to_lowercase` 的分配。
        let lowered = ext.to_ascii_lowercase();
        self.map
            .get(&lowered)
            .map(|t| t.as_ref())
            .unwrap_or(DEFAULT_TYPE)
    }

    /// 同 [`Self::content_type`],但给出可以存进缓存的 owned 值(克隆表里的 `Arc`,不复制字符串)。
    pub fn content_type_arc(&self, path: &Path) -> Arc<str> {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return Arc::clone(&DEFAULT_TYPE_ARC);
        };
        if let Some(typed) = self.map.get(ext) {
            return Arc::clone(typed);
        }
        match self.map.get(&ext.to_ascii_lowercase()) {
            Some(typed) => Arc::clone(typed),
            None => Arc::clone(&DEFAULT_TYPE_ARC),
        }
    }

    /// 表里有多少个扩展名(警告与测试用)。
    pub fn count(&self) -> usize {
        self.map.len()
    }
}

/// 解析 nginx `mime.types` 格式。`origin` 只用于错误消息。
///
/// 认的写法:
///
/// * `text/css css;` —— 一行一个类型,后面任意多个扩展名,分号结束;
/// * `text/plain; charset=utf-8 txt;` —— 类型带参数(nginx 办不到,它得用 `charset` 指令);
/// * `.css` 与 `css` 等价(人会顺手写点),大小写不敏感;
/// * 外面套一层 `types { ... }` 也行 —— 那正是发行版里 `/etc/nginx/mime.types` 的样子,直接抄;
/// * 同一个扩展名写两遍,后面那行赢。
pub fn parse(text: &str, origin: &str) -> Result<MimeTable, Vec<String>> {
    let mut map: HashMap<String, Arc<str>> = HashMap::new();
    let mut errors = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let no = idx + 1;
        let line = raw.split('#').next().unwrap_or("").trim();
        // `types {` / `}` 只是外壳(发行版那份文件带着它),没有内容可解析。
        if line.is_empty() || line == "}" || line.ends_with('{') {
            continue;
        }
        let Some(body) = line.strip_suffix(';') else {
            errors.push(format!(
                "{origin}:{no}: missing `;` -- a line is `type ext1 ext2;`, got `{line}`"
            ));
            continue;
        };
        // 类型到哪为止:类型一定带 `/`(`text/plain`),带参数的类型每个片段要么带 `/` 要么带 `=`
        // (`charset=utf-8`),而扩展名两个都没有。第一个不像类型片段的 token 就是第一个扩展名。
        let mut ty: Vec<&str> = Vec::new();
        let mut exts: Vec<&str> = Vec::new();
        for token in body.split_whitespace() {
            if exts.is_empty() && looks_like_type_part(token) {
                ty.push(token);
            } else {
                exts.push(token);
            }
        }
        if ty.is_empty() {
            errors.push(format!(
                "{origin}:{no}: `{body}` has no MIME type before the extensions (write it as `top/sub`)"
            ));
            continue;
        }
        let ty = ty.join(" ");
        if exts.is_empty() {
            errors.push(format!(
                "{origin}:{no}: type `{ty}` has no extensions after it"
            ));
            continue;
        }
        if http::HeaderValue::from_str(&ty).is_err() {
            errors.push(format!(
                "{origin}:{no}: `{ty}` is not a valid header value (control characters?)"
            ));
            continue;
        }
        let value: Arc<str> = Arc::from(ty.as_str());
        for ext in exts {
            let key = ext.trim_start_matches('.').to_ascii_lowercase();
            if key.is_empty()
                || key.contains('/')
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
            {
                errors.push(format!(
                    "{origin}:{no}: `{ext}` is not an extension (letters, digits, `._+-`, no slash, no leading dot needed)"
                ));
                continue;
            }
            map.insert(key, Arc::clone(&value));
        }
    }
    if errors.is_empty() {
        Ok(MimeTable {
            map,
            origin: Some(PathBuf::from(origin)),
        })
    } else {
        Err(errors)
    }
}

/// 这个 token 是类型的一部分,还是已经是扩展名了?见 [`parse`] 里的说明。斜杠后面什么都没有
/// (`css/`,手滑多打一个)不算类型 —— 它是个人写坏了的扩展名,报错就该说它是扩展名写坏了。
fn looks_like_type_part(token: &str) -> bool {
    match token.split_once('/') {
        Some((_, sub)) => !sub.is_empty(),
        None => token.contains('=') || token.ends_with(';'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> MimeTable {
        parse(text, "test.types").expect("parses")
    }

    #[test]
    fn the_builtin_table_answers_what_a_site_asks_for() {
        let t = MimeTable::builtin_arc();
        // 表里编了多少个扩展名不重要,重要的是这些名字不能掉:掉了它们就退成默认类型,浏览器要么把
        // 脚本当文本显示,要么拒绝执行。
        for (name, want) in [
            ("index.html", "text/html"),
            ("app.min.js", "text/javascript"),
            ("app.mjs", "text/javascript"),
            ("style.css", "text/css"),
            ("data.json", "application/json"),
            ("bundle.js.map", "application/json"),
            ("icon.svg", "image/svg+xml"),
            ("app.wasm", "application/wasm"),
            ("font.woff2", "font/woff2"),
            ("photo.avif", "image/avif"),
            ("page.md", "text/markdown"),
        ] {
            assert_eq!(t.content_type(Path::new(name)), want, "{name}");
        }
        assert!(t.count() > 100, "表不该是空的:{}", t.count());
        assert!(t.origin.is_none(), "编进来的那份没有路径");
    }

    #[test]
    fn an_unlisted_extension_gets_the_default_type() {
        let t = MimeTable::builtin_arc();
        // 与 nginx 的 `default_type` 同一句:不认识的扩展名发 `text/plain`,浏览器当纯文本显示。
        assert_eq!(t.content_type(Path::new("data.qqq")), DEFAULT_TYPE);
        assert_eq!(t.content_type(Path::new("LICENSE")), DEFAULT_TYPE);
        // 隐藏文件:`Path::extension()` 对 `.hidden` 给 `None`(那个点是名字的一部分)。
        assert_eq!(t.content_type(Path::new(".hidden")), DEFAULT_TYPE);
        // 预压缩的边车自己就是 gzip,直接下载它时类型说的是它自己;描述成 `index.html` 的那一路
        // 由调用方换名字再查(见 `staticfile` 的 `header_template_as`)。
        assert_eq!(
            t.content_type(Path::new("index.html.gz")),
            "application/gzip"
        );
    }

    #[test]
    fn the_nginx_file_shape_parses_as_is() {
        // 发行版那份文件带 `types { }` 外壳、带注释、对齐成列,还要能直接抄过来用。
        let t = table(
            "# comment\n\
             types {\n\
             \x20   text/html             html htm shtml;\n\
             \x20   text/css              css;\n\
             \n\
             \x20   # a comment line\n\
             \x20   text/plain; charset=utf-8 TXT .log;\n\
             }\n",
        );
        assert_eq!(t.content_type(Path::new("a.HTML")), "text/html");
        assert_eq!(t.content_type(Path::new("a.Css")), "text/css");
        // 带参数的类型原样发出去,这是 nginx 要另开一个 `charset` 指令才能做到的事。
        assert_eq!(
            t.content_type(Path::new("app.LOG")),
            "text/plain; charset=utf-8"
        );
        assert!(t.origin.is_some());
    }

    #[test]
    fn the_last_line_wins_for_a_repeated_extension() {
        let t = table("text/plain ts;\nvideo/mp2t ts;\n");
        assert_eq!(t.content_type(Path::new("chunk.ts")), "video/mp2t");
    }

    #[test]
    fn a_broken_line_names_its_line_number() {
        // 人改这个文件时唯一能看的是行号:每条错误都要指得出第几行、错在哪。
        let err = |text: &str| {
            let e = parse(text, "mine.types").expect_err("must fail");
            e.join(" | ")
        };
        assert!(err("text/css css\n").contains("mine.types:1: missing `;`"));
        assert!(err("css;\n").contains("has no MIME type"));
        assert!(err("text/css;\n").contains("has no extensions"));
        assert!(err("text/css css/;\n").contains("is not an extension"));
        assert!(err("text/css\u{7} css;\n").contains("not a valid header value"));
    }

    #[test]
    fn a_cached_content_type_clones_the_table_entry() {
        // 响应头模板要把类型存下来(每文件一次),那条路径不能每次复制字符串。
        let t = table("text/css css;\n");
        let owned = t.content_type_arc(Path::new("a.css"));
        assert_eq!(&*owned, "text/css");
        assert_eq!(&*t.content_type_arc(Path::new("a.qqq")), DEFAULT_TYPE);
        assert_eq!(&*t.content_type_arc(Path::new("noext")), DEFAULT_TYPE);
    }
}
