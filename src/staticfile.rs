//! Static file serving for a `root`/`alias` location.
//!
//! The decisions live here, the IO lives in `proxy`: [`StaticSite::decide`] maps a request onto
//! the filesystem, [`response_header`] builds the `200`/`304` response header, [`range_for`]
//! says which bytes of the file the caller should write, and [`render_autoindex`] turns a
//! directory into the bytes of an nginx style listing. Nothing here touches a pingora session,
//! writes a response, or awaits.
//!
//! The caller opens resolved paths component by component beneath the canonical root, refusing
//! symlinks encountered during that descriptor walk. Metadata and bytes come from that descriptor.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime, Utc};
use http::{HeaderMap, StatusCode};
use pingora::http::ResponseHeader;
use regex::Regex;

use crate::mime::MimeTable;

/// File serving settings of one location.
#[derive(Debug)]
pub struct StaticSite {
    /// Base directory the whole request path is appended to.
    pub root: Option<PathBuf>,
    /// Base directory the request path is appended to after the location prefix is removed.
    /// Ignored when `root` is set.
    pub alias: Option<PathBuf>,
    /// List a directory when it has no index file.
    pub autoindex: bool,
    /// Files to try, in order, for a directory request.
    pub index: Vec<String>,
    /// Served when the request names no file: the SPA answer to `/deep/route`.
    ///
    /// Relative to the same base as `index` and already stripped of its leading `/` (the router
    /// does that from the configured `/index.html`). Tried in order, after `index` and `autoindex`,
    /// and only once through the list: 请求没命中文件时按顺序试的那几个名字,空 = 不回落。
    /// 见 [`Self::fallback_decision`]。
    pub fallback: Vec<PathBuf>,
    /// 外壳只发给「像路由」的 miss(`fallback_scope: routes`,默认这一档)。
    ///
    /// `true` 时,最后一段带「不在段首的点」的路径(`/assets/app-9f3c.js`、`/favicon.ico`)缺了就是
    /// 这个站点的 404,不发给入口文件 —— 浏览器拿 200 的 HTML 当脚本解析,控制台只会说
    /// `Unexpected token '<'`,而状态码里根本没有 404 这回事。`false` 是 nginx 的
    /// `try_files $uri $uri/ /index.html`:任何 miss 都吃外壳,留给客户端路由里带点的站点。
    /// 判定只看路径形状,不看磁盘、不看 mime 表,见 [`Self::looks_like_asset`]。
    pub fallback_routes_only: bool,
    /// 这个 location 的「请求路径 → 磁盘上的哪个文件」缓存,见 [`ResolveCache`]。
    pub resolve_cache: ResolveCache,
    /// 同一个文件的响应头排版,见 [`HeaderTemplate`]。
    pub header_cache: HeaderCache,
    /// 扩展名 → `Content-Type` 的表(`server.mime_types` 那个文件读进来的那份)。
    ///
    /// 每个 location 持一份 `Arc` 而不是进程共用一张全局表:它跟着站点表同一次原子替换,所以一次
    /// reload 里新路由和新表是同一瞬间生效的,而 `orbweb check` 与 `POST /check/site` 解析一份候选
    /// 配置时不会顺手把正在服务的那张换掉。
    pub mime: Arc<MimeTable>,
}

/// 一个文件的响应头里那些「要格式化」的值。
///
/// `ETag`、`Last-Modified`、`Content-Length` 是 `(大小, mtime)` 的纯函数,`Content-Type` 是扩展名
/// 的纯函数,而同一个文件每秒可能被问几万次的 —— 每次请求重新格式化一遍(`chrono` 排一次日期、
/// 三次 `format!`、一次 mime 查表)是白做的钱。nginx 在 `open_file_cache` 里连 header 一起存,这
/// 里只存排好版的值:header 本身每请求还是要新造(pingora 拿走所有权,location 的自定义头也要往
/// 上加),但填进去的是现成的字符串。
///
/// 用之前先比 `meta`:对不上就重新格式化,所以校验符永远来自这一次请求的 `fstat`。
#[derive(Debug)]
pub struct HeaderTemplate {
    /// 排版时看到的文件;对不上就不能用
    meta: FileMeta,
    etag: String,
    last_modified: String,
    content_type: Arc<str>,
    length: String,
}

/// The bytes of a precompressed file sit beside the one they stand for, under this name:
/// `index.html` -> `index.html.gz` for gzip, `.br` for brotli, `.zst` for zstd. An extension
/// appended to a path already proven to be inside the root, so it cannot leave it.
///
/// `None` for a coding with no sidecar convention -- `dcb`/`dcz` are names orbweb recognises in a
/// backend's answer but has no encoder for, and no operator ships a file under them either: the
/// answer is then the file the configuration names.
pub fn sidecar(path: &Path, coding: &str) -> Option<PathBuf> {
    let suffix = match coding {
        "gzip" => ".gz",
        "br" => ".br",
        "zstd" => ".zst",
        _ => return None,
    };
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    Some(PathBuf::from(name))
}

/// Whether these bytes are worth compressing -- pingora's gate, restated. Over there
/// (`compression::compressible`) it is private and reads a `ResponseHeader`, and it is the same
/// three rules: the MIME allow-list, a 20-byte floor under which a gzip header and footer cost
/// more than the redundancy saves, and a type that mentions `zip` being taken as already
/// compressed.
///
/// orbweb needs the answer for the response it did *not* compress: `Vary: Accept-Encoding` has to
/// be on the uncompressed variant too, or a cache that never saw the header hands a gzip client the
/// plain bytes it kept for someone else -- and the other way round is worse.
pub fn compressible(content_type: &str, len: u64) -> bool {
    const MIN_COMPRESS_LEN: u64 = 20;
    len >= MIN_COMPRESS_LEN
        && !content_type.contains("zip")
        && COMPRESSIBLE_MIME.is_match(content_type)
}

/// The compressor's allow-list, verbatim: text, application, font, three image types, and
/// `binary/octet-stream`. Anchored at the front only, so `text/html; charset=utf-8` is in.
static COMPRESSIBLE_MIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:text/|application/|font/|image/(?:x-icon|svg\+xml|nd\.microsoft\.icon)|binary/octet-stream)",
    )
    .expect("the compressor's own allow-list compiles")
});

impl HeaderTemplate {
    fn of(path: &Path, meta: &FileMeta, mime: &MimeTable) -> Self {
        Self {
            meta: *meta,
            etag: etag(meta),
            last_modified: last_modified(meta),
            content_type: mime.content_type_arc(path),
            length: meta.len.to_string(),
        }
    }
}

/// 进程内短缓存的有效期:路径解析与响应头排版各一张表,都是 1 秒。
const CACHE_TTL: Duration = Duration::from_secs(1);

/// 一张表最多留多少条:一条是一个请求路径,客户端一人一条就能把表撑大,所以到顶先扔过期的。
const CACHE_MAX: usize = 4096;

/// 表里的一行:值 + 它是什么时候写进来的。
type TtlEntries<V> = HashMap<Vec<u8>, (V, Instant)>;

/// 一张按 TTL 过期的表。
///
/// 读多写少(一秒里同一个键通常只写一次),所以 `RwLock`:读路径不互相排队。
#[derive(Debug)]
pub struct TtlTable<V> {
    entries: OnceLock<RwLock<TtlEntries<V>>>,
}

impl<V: Clone> TtlTable<V> {
    fn get(&self, key: &[u8]) -> Option<V> {
        let table = self.entries.get()?.read().ok()?;
        let (value, at) = table.get(key)?;
        (at.elapsed() < CACHE_TTL).then(|| value.clone())
    }

    fn put(&self, key: Vec<u8>, value: V) {
        let Ok(mut table) = self.entries.get_or_init(Default::default).write() else {
            return;
        };
        if table.len() >= CACHE_MAX && !table.contains_key(&key) {
            table.retain(|_, (_, at)| at.elapsed() < CACHE_TTL);
            // 一条都没过期(全是这一秒里的不同路径)就整表重开:宁可重做一遍,也不让一张表
            // 跟着访问者的想象力无界地长。
            if table.len() >= CACHE_MAX {
                table.clear();
            }
        }
        table.insert(key, (value, Instant::now()));
    }
}

impl<V> Default for TtlTable<V> {
    fn default() -> Self {
        Self {
            entries: OnceLock::new(),
        }
    }
}

/// 「请求路径 → 文件」的短缓存。
///
/// 缓存的是**这一步的走法**,不是文件内容:每个请求仍然自己 `open` 并从那个描述符上 `fstat`,
/// 所以文件改了内容、被删掉、被换成另一个文件,下一个请求就跟着变;`ETag` 与 `Last-Modified`
/// 也就永远来自这一次请求。留窗口的只有路径解析本身 —— 把 `current -> release-1` 换成
/// `release-2`,最多 1 秒里还有请求走旧目标;新建一个文件不受影响(没落上的解析不进缓存)。
///
/// 值得留这一秒的是它省下的系统调用:`inside` 把候选路径一段一段 `readlinkat` 到底(一棵没有
/// 软链接的树,每一段都是 `ENOENT`),目录还要为每个 `index` 候选再来一遍。静态基准里这是每请求
/// 7 次 `readlinkat` + 3 次 `statx`,而同一个 `index.html` 每秒可以被问几万次。nginx 的
/// `open_file_cache` 是同一笔交易,它的默认有效期是 60s,这里取 1s。
pub type ResolveCache = TtlTable<Resolved>;

/// 「文件 → 排好版的响应头」的短缓存,见 [`HeaderTemplate`]。
pub type HeaderCache = TtlTable<Arc<HeaderTemplate>>;

/// 一个请求路径在磁盘上落到哪。
#[derive(Debug, Clone)]
pub enum Resolved {
    /// 打开这个路径(本身就是文件,或者是目录里选出来的 `index` 文件)
    Serve(PathBuf),
    /// 目录,而请求没带尾斜杠:301 到带斜杠的形式
    Redirect,
    /// 目录、没有 `index`、开了 `autoindex`
    Autoindex(PathBuf),
}

impl Resolved {
    fn into_decision(self, request_path: &str) -> Decision {
        match self {
            Resolved::Serve(path) => Decision::Serve { path },
            Resolved::Redirect => Decision::Redirect {
                location: with_trailing_slash(request_path),
            },
            Resolved::Autoindex(dir) => Decision::Autoindex { dir },
        }
    }
}

/// The part of a request the file decisions depend on.
pub struct RequestInfo<'a> {
    /// Percent-encoded request path, without the query (`uri.path()`). Decoded here.
    pub path: &'a str,
    /// Request method, e.g. `GET`.
    pub method: &'a str,
    /// Request headers, used for `If-None-Match`, `If-Modified-Since` and `Range`.
    pub headers: &'a HeaderMap,
}

/// What the filesystem says about a file, taken once so the header and the body agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMeta {
    /// Size in bytes.
    pub len: u64,
    /// Modification time, second resolution when it goes on the wire.
    pub mtime: SystemTime,
    /// Whether the path is a directory.
    pub is_dir: bool,
}

/// Inclusive byte range for a `206` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// First byte to send.
    pub start: u64,
    /// Last byte to send, always `< FileMeta::len`.
    pub end: u64,
}

/// What to do with the request's `Range` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeOutcome {
    /// No `Range` header, or one we do not act on: send the whole file as `200`.
    Full,
    /// Inclusive byte range to send as `206` with `Content-Range: bytes start-end/len`.
    Partial(Range),
    /// Two or more ranges the file can satisfy: a `206` whose body is `multipart/byteranges`,
    /// parts in the order the client asked for them (RFC 9110 14.2.1 leaves the order to the
    /// client, and a resuming client is the one that knows what it still needs).
    Multiple(Vec<Range>),
    /// A syntactically valid `Range` that no byte of the file can satisfy: answer `416` with
    /// `Content-Range: bytes */len`.
    Unsatisfiable,
}

/// Boundary for a `multipart/byteranges` body. One response's parts are the only thing it has to
/// not collide with, and a fixed string is what nginx sends too -- a file that happens to contain
/// it is an edge case both servers share.
pub const MULTIPART_BOUNDARY: &str = "orbweb6b6a416f42c";

/// What to do with a request for a `root`/`alias` location.
#[derive(Debug)]
pub enum Decision {
    /// Send this file. [`response_header`] gives the header, [`range_for`] the bytes.
    Serve {
        /// Path to open, already proven to be a regular file inside the base directory.
        path: PathBuf,
    },
    /// `301` to this absolute path: a directory was requested without its trailing slash, which
    /// is what makes the relative links in a listing work. The caller appends the query string.
    Redirect {
        /// Absolute path, always ending in `/`.
        location: String,
    },
    /// Render [`render_autoindex`] for this directory.
    Autoindex {
        /// Directory to list.
        dir: PathBuf,
    },
    /// Nothing to serve: missing file, a path that tried to escape the base, or a directory with
    /// neither an index file nor `autoindex`.
    NotFound,
    /// The method is neither `GET` nor `HEAD`.
    MethodNotAllowed,
}

impl StaticSite {
    /// Open a resolved path without following any component after the containment check.
    pub fn open_beneath(&self, path: &Path) -> std::io::Result<std::fs::File> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::path::Component;
        let base = self
            .root
            .as_ref()
            .or(self.alias.as_ref())
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        let base = std::fs::canonicalize(base)?;
        let target = std::fs::canonicalize(path)?;
        if !target.starts_with(&base) {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        let mut current = std::fs::File::open("/")?;
        let components: Vec<_> = target
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        for (index, component) in components.iter().enumerate() {
            let name = std::ffi::CString::new(component.as_bytes())
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
            if index + 1 != components.len() {
                flags |= libc::O_DIRECTORY;
            }
            // Each lookup is relative to an already-open directory; no later component can
            // redirect the descriptor through a concurrently replaced symlink.
            let fd = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            current = unsafe { std::fs::File::from_raw_fd(fd) };
        }
        Ok(current)
    }

    /// Map `req` onto the filesystem.
    ///
    /// The request path is percent-decoded (`+` stays a literal plus) and any `.` or `..`
    /// component is rejected instead of normalised away, so `%2e%2e%2f` cannot walk out of the
    /// base. What the joined path names must still be inside the canonicalised base directory
    /// once every symlink is followed: a link that leaves the root, or one that dangles, is a
    /// `NotFound`. The decoded path is bytes, not text: a name that is not valid UTF-8 is still a
    /// name on disk, and an `autoindex` that lists it has to be able to serve the click.
    ///
    /// A directory asked for without its trailing slash is always redirected to the slash form
    /// first; with the slash, `index` candidates are tried, then `autoindex`, then [`fallback`]
    /// (a directory with no index and a missing file both end up there), then `NotFound`.
    /// A path that tried to escape the base is a `NotFound` even with a `fallback`: it is refused,
    /// not missing. Only `GET` and `HEAD` are served.
    ///
    /// [`fallback`]: StaticSite::fallback
    pub fn decide(&self, location_path: &str, req: &RequestInfo) -> Decision {
        if req.method != "GET" && req.method != "HEAD" {
            return Decision::MethodNotAllowed;
        }
        let decoded = decode_path(req.path);
        if decoded.contains(&0) {
            return Decision::NotFound;
        }
        let base = match (&self.root, &self.alias) {
            (Some(base), _) => base,
            (None, Some(base)) => base,
            (None, None) => return Decision::NotFound,
        };
        // The configured base may itself be relative or symlinked; the containment check needs
        // the resolved form, while the path we hand back keeps the configured spelling.
        let Ok(base_canon) = std::fs::canonicalize(base) else {
            return Decision::NotFound;
        };
        let base_canon = base_canon.as_path();

        // `alias` drops the matched location prefix, `root` keeps the whole path. A request the
        // router did not match by prefix keeps its whole path, which is nginx's behaviour too.
        let tail = if self.alias.is_some() {
            // The request path is decoded, so the prefix has to be compared decoded: a location
            // written `/my%20dir/` strips nothing against a request that arrived as `/my dir/…`,
            // and the whole path -- prefix included -- is then looked up under the alias base. That
            // is a 200 with the wrong file rather than a 404, and the resolve cache keeps the wrong
            // answer for the rest of its window. Only a prefix that actually carries escapes pays
            // for the decode.
            let decoded_prefix;
            let prefix: &[u8] = if location_path.contains('%') {
                decoded_prefix = decode_path(location_path);
                &decoded_prefix
            } else {
                location_path.as_bytes()
            };
            decoded.strip_prefix(prefix).unwrap_or(decoded.as_slice())
        } else {
            decoded.as_slice()
        };
        let mut resolve_key = base_canon.as_os_str().as_bytes().to_vec();
        resolve_key.push(0);
        resolve_key.extend_from_slice(tail);
        if let Some(hit) = self.resolve_cache.get(&resolve_key) {
            return hit.into_decision(req.path);
        }
        let mut path = PathBuf::from(base);
        for comp in tail.split(|byte| *byte == b'/') {
            if comp.is_empty() {
                continue;
            }
            if comp == b"." || comp == b".." {
                return Decision::NotFound;
            }
            path.push(OsStr::from_bytes(comp));
        }

        let Some(meta) = inside(base_canon, &path) else {
            return self.fallback_decision(base, base_canon, Self::looks_like_asset(tail));
        };
        let resolved = if !meta.is_dir {
            Resolved::Serve(path)
        } else if !decoded.ends_with(b"/") {
            // nginx redirects before it looks for an index: a directory served at the
            // slashless path resolves every relative link inside it one level too high.
            Resolved::Redirect
        } else if let Some(index) = self.index_file(base_canon, &path) {
            Resolved::Serve(index)
        } else if self.autoindex {
            Resolved::Autoindex(path)
        } else {
            // 目录里没有 index、也没开 autoindex,或者干脆没有这个路径:能回落就回落。
            // 两种答案都不进缓存 —— 新建出来的文件或 index.html 要立刻看得见,
            // 而「回落到的那个文件」记在请求路径名下就会把它盖住。
            // 走到这里的路径必带尾斜杠(`.`/`..` 与无斜杠的目录各有自己的答复),最后一段是空的,
            // `looks_like_asset` 恒为假 —— 传进去只为把规则写全。
            return self.fallback_decision(base, base_canon, Self::looks_like_asset(tail));
        };
        self.resolve_cache.put(resolve_key, resolved.clone());
        resolved.into_decision(req.path)
    }

    /// `fallback` 的那一次尝试:按写下的顺序试,第一个在根目录里的文件就是这个请求的答复。
    ///
    /// 一条链也不递归(回落到的文件自己不会再回落一次)。逃出门外(`.`/`..`)与不是 GET/HEAD
    /// 的请求不走这里:前者是 orbweb 明确拒绝的路径,后者 nginx 也一样回 405。
    ///
    /// `asset` 是调用方从请求路径算出来的「这一段像不像要一个文件」;`fallback_routes_only` 为真时
    /// 它直接就是 404,连链都不试。
    fn fallback_decision(&self, base: &Path, base_canon: &Path, asset: bool) -> Decision {
        if asset && self.fallback_routes_only {
            return Decision::NotFound;
        }
        for rel in &self.fallback {
            let path = base.join(rel);
            if let Some(meta) = inside(base_canon, &path)
                && !meta.is_dir
            {
                return Decision::Serve { path };
            }
        }
        Decision::NotFound
    }

    /// 「这个路径看起来是要一个文件」:`/` 之后那一段里有一个不在段首的点。
    ///
    /// 只看形状,不看磁盘也不看 mime 表:改一张为了 `Content-Type` 的表不该顺带改变路由语义。
    /// 段首的点不算 —— `/.well-known/x`、`/.hidden` 是路由或隐藏文件,不是 `name.ext`;
    /// `/v1.2/users` 的点不在最后一段,也不算。尾斜杠的目录最后一段为空,还是路由。
    /// 传进来的是解码后的字节,所以编码过的点(`%2e`)解码之后才算数。
    fn looks_like_asset(tail: &[u8]) -> bool {
        let last = match tail.iter().rposition(|byte| *byte == b'/') {
            Some(at) => &tail[at + 1..],
            None => tail,
        };
        !last.starts_with(b".") && last.contains(&b'.')
    }

    /// 这份字节的响应头排版:命中就用,对不上(文件换了)就重排并顶掉旧的。
    ///
    /// `meta` 来自调用方这一次 `open` 之后的 `fstat`,所以「命中」的意思是"这个字节数与这个
    /// mtime 已经排过版了",不是"缓存说文件没变"。
    ///
    /// 预压缩的 `index.html.gz` 自带大小与 mtime —— 那才是真正发出去的字节,校验符得按它来;而它
    /// 解开来是 `index.html`,`Content-Type` 说的得是后者。两个名字都要进键:同一个
    /// `index.html.gz` 既可能作为 `index.html` 的替身被发出去,也可能被人直接下载(那时它自己就是
    /// 那个文件,类型是 `application/gzip`)。
    pub fn header_template_as(
        &self,
        served: &Path,
        described_as: &Path,
        meta: &FileMeta,
    ) -> Arc<HeaderTemplate> {
        let key = template_key(served, described_as);
        if let Some(hit) = self.header_cache.get(&key)
            && hit.meta == *meta
        {
            return hit;
        }
        let fresh = Arc::new(HeaderTemplate::of(described_as, meta, &self.mime));
        self.header_cache.put(key, fresh.clone());
        fresh
    }

    /// First `index` entry below `dir` that exists as a regular file. An entry naming a
    /// directory, or spelled with a `..`, is skipped.
    fn index_file(&self, base_canon: &Path, dir: &Path) -> Option<PathBuf> {
        for name in &self.index {
            let mut candidate = dir.to_path_buf();
            let mut usable = true;
            for comp in name.split('/') {
                if comp.is_empty() {
                    continue;
                }
                if comp == "." || comp == ".." {
                    usable = false;
                    break;
                }
                candidate.push(comp);
            }
            if !usable {
                continue;
            }
            if let Some(meta) = inside(base_canon, &candidate)
                && !meta.is_dir
            {
                return Some(candidate);
            }
        }
        None
    }
}

/// `FileMeta` for `candidate`, but only when it exists and stays inside the already
/// canonicalised `base_canon`.
///
/// `symlink_metadata` proves the path exists without following the last link, then
/// `canonicalize` resolves every link in it: a link out of the root lands outside
/// `base_canon`, a dangling one fails to resolve, and both are refused.
fn inside(base_canon: &Path, candidate: &Path) -> Option<FileMeta> {
    let link = std::fs::symlink_metadata(candidate).ok()?;
    let resolved = std::fs::canonicalize(candidate).ok()?;
    if resolved != base_canon && !resolved.starts_with(base_canon) {
        return None;
    }
    // A symlink's own size and time describe the link, not the bytes about to be sent.
    let meta = if link.file_type().is_symlink() {
        std::fs::metadata(&resolved).ok()?
    } else {
        link
    };
    if !meta.is_file() && !meta.is_dir() {
        return None;
    }
    Some(FileMeta {
        len: meta.len(),
        mtime: meta.modified().unwrap_or(UNIX_EPOCH),
        is_dir: meta.is_dir(),
    })
}

/// Decode `%XX` escapes, leaving everything else alone: `+` is a literal plus in a path, and an
/// escape that is not hex (`%zz`) stays as the client sent it. Bytes come back rather than text --
/// a name on a filesystem does not have to be valid UTF-8, and the request that names it should
/// still find it -- so the caller decides what to do when the result is not text.
///
/// Location matching and the filesystem lookup both run on this, so `/%61dmin/` cannot slip past
/// a `/admin/` guard the way it would if one side looked at raw bytes.
pub fn decode_path(input: &str) -> Vec<u8> {
    if !input.contains('%') {
        return input.as_bytes().to_vec();
    }
    let raw = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(raw[i + 1]), hex_nibble(raw[i + 2]))
        {
            out.push(hi * 16 + lo);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

/// Value of a hexadecimal digit, `None` for anything else.
fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The bytes a URI path may carry unescaped: the unreserved set, the sub-delimiters, and the
/// `:`/`@`/`[`/`]` a path legitimately holds. `?` and `#` are deliberately *not* in here -- a
/// decoded `?` would otherwise split the rewritten target into a path and a query nobody asked for
/// -- and neither is `%`: this runs on a decoded path, so a `%` that came out of a `%25` has to go
/// back as `%25`, or the next reader (the upstream, or the next hop's own decode) would find an
/// escape where the client sent a percent sign.
const PATH_SAFE: &[u8] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~!$&'()*+,;=:@/[]";

/// Escape what a URI path cannot carry. `$uri` is decoded, so a target of `/v2$uri` for `/café`
/// has to leave as `/v2caf%C3%A9`: `http::Uri` rejects the raw byte, and so would the upstream. The
/// escaping is the inverse of [`decode_path`] over this set, which is what lets a path survive a
/// rewrite without changing what it names: `/a%25b` decodes to `/a%b` and leaves as `/a%25b`.
pub fn encode_uri_path(path: &[u8]) -> String {
    if path.iter().all(|byte| PATH_SAFE.contains(byte)) {
        // Every byte is in the ASCII set above, so there is nothing to fail on this copy.
        return String::from_utf8_lossy(path).into_owned();
    }
    let mut out = String::with_capacity(path.len() + 8);
    for byte in path {
        if PATH_SAFE.contains(byte) {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The pass nginx makes before it looks for a location: merge repeated slashes (`merge_slashes` is
/// on by default) and resolve `.`/`..`, both on the *decoded* path, then re-escape the result so it
/// is a URI path again. `None` says the request already reads this way and nothing has to move.
///
/// Location matching and the file lookup have to run on the same path, and a doubled slash is where
/// they otherwise part company: `//admin/x` does not start with `/admin/`, so a guard written on
/// that prefix -- `basic_auth:`, `access:`, `limits:` -- is skipped, while the file lookup drops
/// the empty component ([`StaticSite::decide`]) and serves `<root>/admin/x` anyway. `%2f` decodes
/// into the same doubled slash, so it opens the same door. A `..` is caught on the file side
/// (`decide` refuses the component) but not on the matching side, which is the other half of what
/// this closes.
///
/// Bytes that survive decoding as something a path cannot hold come back escaped, invalid UTF-8
/// included, so the result is always a target `http::Uri` accepts -- and a path with a stray byte in
/// front of it cannot keep its doubled slash by failing to normalise.
pub fn normalize_path(raw: &str) -> Option<String> {
    // The overwhelmingly common request is already in this shape; it should not pay for a decode, a
    // split and two allocations to be told so.
    if !raw.contains('%')
        && !raw.contains("//")
        && !raw.split('/').any(|part| part == "." || part == "..")
    {
        return None;
    }
    let decoded = decode_path(raw);
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in decoded.split(|byte| *byte == b'/') {
        match part {
            // A doubled slash, and a `.` that says nothing about where the file is.
            b"" | b"." => {}
            // Past the root there is nothing above the root: `nginx` clamps it the same way.
            b".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let mut joined: Vec<u8> = Vec::with_capacity(decoded.len());
    for part in parts {
        joined.push(b'/');
        joined.extend_from_slice(part);
    }
    if joined.is_empty() {
        joined.push(b'/');
    } else if decoded.ends_with(b"/") {
        // `/admin//` is `/admin/`, and the trailing slash is what decides between a redirect, an
        // index file and a plain file -- it has to survive the merge.
        joined.push(b'/');
    }
    let encoded = encode_uri_path(&joined);
    (encoded != raw).then_some(encoded)
}

/// The request path as the client sent it, with exactly one trailing slash and a leading one,
/// so percent-escapes in the names it walked over survive the redirect.
fn with_trailing_slash(raw_path: &str) -> String {
    let trimmed = raw_path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    let mut location = String::with_capacity(trimmed.len() + 2);
    if !trimmed.starts_with('/') {
        location.push('/');
    }
    location.push_str(trimmed);
    location.push('/');
    location
}

/// The gzip variant's own description, for the responses that never reach the encoder.
///
/// A `200` gets this from the encoder itself: `Content-Encoding`, a weakened `ETag`, no
/// `Accept-Ranges`, no `Content-Length`. A `304` has no body to feed it and the encoder would
/// decline it anyway -- its gate reads `Content-Length` and `Content-Type`, and a `304` carries
/// neither -- so without this the same variant is described two ways: a client that stored
/// `W/"..."` with a gzipped body revalidates into a `304` saying strong and uncoded, and updates
/// its stored body with headers that no longer say what the body is. `Transfer-Encoding` is the
/// one change not mirrored: a `304` must not carry it (RFC 9110 §15.4.5).
pub fn describe_variant(header: &mut ResponseHeader, coding: &str) {
    header
        .insert_header(http::header::CONTENT_ENCODING, coding)
        .ok();
    header.remove_header(&http::header::ACCEPT_RANGES);
    let tag = header
        .headers
        .get(http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if let Some(tag) = tag.filter(|tag| !tag.starts_with("W/")) {
        header
            .insert_header(http::header::ETAG, format!("W/{tag}"))
            .ok();
    }
}

/// A template cache key: the bytes being sent and the name they are described by, either one of
/// which can change the header on its own. A path separator cannot appear in an OS string, so the
/// NUL between them cannot be mistaken for part of either name.
fn template_key(served: &Path, described_as: &Path) -> Vec<u8> {
    let served = served.as_os_str().as_bytes();
    let described = described_as.as_os_str().as_bytes();
    let mut key = Vec::with_capacity(served.len() + described.len() + 1);
    key.extend_from_slice(served);
    key.push(0);
    key.extend_from_slice(described);
    key
}

/// A metadata-derived validator is weak: neither size nor mtime proves byte identity.
pub fn etag(meta: &FileMeta) -> String {
    format!("W/\"{}-{}\"", meta.len, epoch_seconds(meta.mtime))
}

/// `Last-Modified` value: the modification time in IMF-fixdate form, which has second
/// resolution, so a file touched within the same second keeps its old validators.
fn last_modified(meta: &FileMeta) -> String {
    http_date(DateTime::<Utc>::from(meta.mtime))
}

fn http_date(at: DateTime<Utc>) -> String {
    at.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn epoch_seconds(at: SystemTime) -> i64 {
    DateTime::<Utc>::from(at).timestamp()
}

/// Response header for the whole file: `200` with `ETag`, `Last-Modified`, `Content-Type` and
/// `Content-Length`, or `304` carrying just the two validators when the client already holds
/// this exact version.
///
/// `Range` is deliberately not applied here: the caller asks [`range_for`] and turns this header
/// into a `206` or a `416` itself. A `HEAD` request needs no special case either, the caller
/// writes the header and drops the body.
///
/// `template` 是 [`StaticSite::header_template`] 排好的那几个值;它对不上 `meta`(或者没给)就
/// 现场格式化,所以少了缓存也只是慢一点,不会给出过期的校验符。
pub fn response_header(
    path: &Path,
    meta: &FileMeta,
    req: &RequestInfo,
    template: Option<&HeaderTemplate>,
    mime: &MimeTable,
) -> ResponseHeader {
    let built;
    let t = match template.filter(|t| t.meta == *meta) {
        Some(t) => t,
        None => {
            built = HeaderTemplate::of(path, meta, mime);
            &built
        }
    };
    let etag = t.etag.as_str();
    // RFC 9110 9.3.12/9.3.13: `If-Match` and `If-Unmodified-Since` ask "is this still the
    // representation I meant?" before anything gets done to it. A failed precondition is `412`,
    // ahead of both freshness answers -- which bytes to send, or whether the client may keep its
    // copy, is moot once the answer is "not this one".
    // Most names below are `http::header` constants: a text spelling is parsed into a `HeaderName`
    // on every call, and the ones past 12 bytes (`Content-Length`, `Accept-Ranges`) allocate on top
    // of that, once per static response. `ETag` and `Last-Modified` stay text: pingora writes a
    // `HeaderName` with the spelling from its own titled table and lowercases every name outside it
    // (`pingora-http/src/case_header_name.rs`), and neither of these two is in that table, so the
    // constant would put `etag:` and `last-modified:` where the wire has always said `ETag:` and
    // `Last-Modified:`.
    if precondition_fails(etag, meta, req) {
        let mut header = new_header(StatusCode::PRECONDITION_FAILED, 2);
        header.append_header("ETag", etag).ok();
        header.append_header(http::header::CONTENT_LENGTH, "0").ok();
        return header;
    }
    if not_modified(etag, meta, req) {
        let mut header = new_header(StatusCode::NOT_MODIFIED, 2);
        header.append_header("ETag", etag).ok();
        header.append_header("Last-Modified", &t.last_modified).ok();
        return header;
    }
    let mut header = new_header(StatusCode::OK, 5);
    header.append_header("ETag", etag).ok();
    header.append_header("Last-Modified", &t.last_modified).ok();
    header
        .append_header(http::header::CONTENT_TYPE, t.content_type.as_ref())
        .ok();
    header
        .append_header(http::header::CONTENT_LENGTH, &t.length)
        .ok();
    header
        .append_header(http::header::ACCEPT_RANGES, "bytes")
        .ok();
    header
}

/// `ResponseHeader::build` only fails on a status code we did not invent here.
fn new_header(status: StatusCode, size_hint: usize) -> ResponseHeader {
    ResponseHeader::build(status, Some(size_hint))
        .expect("the status codes of static responses are always valid")
}

/// Conditional-`GET` answer, with `If-None-Match` in charge whenever the client sent it: a
/// stale `ETag` must not be talked into a `304` by a fresh `If-Modified-Since`.
fn not_modified(_etag: &str, meta: &FileMeta, req: &RequestInfo) -> bool {
    if let Some(given) = condition(req, "if-none-match") {
        // Metadata may be deliberately preserved across replacement. Only the existence
        // precondition can be answered without comparing the actual representation bytes.
        return given.split(',').any(|tag| tag.trim() == "*");
    }
    match condition(req, "if-modified-since").and_then(parse_http_date) {
        Some(since) => since >= epoch_seconds(meta.mtime),
        None => false,
    }
}

/// `true` when a precondition the client set rules this file out. `If-Match` is in charge
/// whenever it is present; `If-Unmodified-Since` only answers when no `If-Match` came along, and
/// fails when the file was modified after its date (nginx answers `412` for any method, so this
/// does too -- a browser resending a stale `Last-Modified` on a plain `GET` is the case to
/// expect, and it is the one that would otherwise get a `200` it did not ask for).
fn precondition_fails(etag: &str, meta: &FileMeta, req: &RequestInfo) -> bool {
    if let Some(given) = condition(req, "if-match") {
        return !etag_matches_strongly(given, etag);
    }
    match condition(req, "if-unmodified-since").and_then(parse_http_date) {
        Some(at) => at < epoch_seconds(meta.mtime),
        None => false,
    }
}

/// `If-Match` uses the strong comparison function: a weak tag (`W/"…"`) never matches, because
/// the client is asking whether it may *act on* this representation, not merely display it.
/// `*` asks only that something be there, and by the time this runs the file is open.
fn etag_matches_strongly(given: &str, etag: &str) -> bool {
    // A weak tag on either side fails the strong comparison, however alike the two look after
    // the prefix comes off: `W/"x"` and `"x"` are deliberately different validators.
    given
        .split(',')
        .map(str::trim)
        .any(|tag| tag == "*" || (!weak(etag) && tag == etag && !weak(tag)))
}

/// A weak validator (`W/"…"`), which is the one spelling the strong comparison rejects.
fn weak(tag: &str) -> bool {
    tag.len() > 2 && tag[..2].eq_ignore_ascii_case("w/")
}

/// Header value for a precondition, dropped when it is absent, opaque, or empty.
fn condition<'a>(req: &'a RequestInfo, name: &str) -> Option<&'a str> {
    let value = req.headers.get(name)?.to_str().ok()?;
    (!value.trim().is_empty()).then_some(value)
}

/// Metadata alone cannot prove the identity required for a resumed range.
fn if_range_matches(_validator: &str, _meta: &FileMeta) -> bool {
    // Neither the weak ETag nor a second-resolution date proves byte identity.
    false
}

/// Parse an HTTP date: the preferred IMF-fixdate plus the obsolete RFC 850 and two-digit-year
/// forms a client may still send. Anything else, the asctime form included, is treated as if
/// the client had not sent it.
fn parse_http_date(value: &str) -> Option<i64> {
    // The two-digit-year forms have to be tried first: chrono's `%Y` reads `26` as the year 26 AD
    // and calls it a match, so a `%Y` format ahead of them swallows the obsolete form and a client
    // resuming from an old `Last-Modified` never gets its `304`. `%y` wants exactly two digits, so
    // a four-digit year falls through to the `%Y` formats below it.
    const FORMATS: [&str; 6] = [
        "%a, %d %b %y %H:%M:%S",
        "%a, %d-%b-%y %H:%M:%S",
        "%A, %d-%b-%y %H:%M:%S",
        "%a, %d %b %Y %H:%M:%S",
        "%a, %d-%b-%Y %H:%M:%S",
        "%A, %d-%b-%Y %H:%M:%S",
    ];
    // A zone name is not something chrono turns into an offset, so take it off by hand: HTTP
    // dates are UTC, and the timestamp is only shifted when the client sent a real offset.
    let (stamp, zone) = value.trim().rsplit_once(' ')?;
    let offset = zone_offset(zone)?;
    FORMATS
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(stamp, format).ok())
        .map(|at| at.and_utc().timestamp() - offset)
}

/// Seconds a `Last-Modified`/`If-Modified-Since` zone token is ahead of UTC. `GMT` is what HTTP
/// asks for; a numeric offset is honoured, an unfamiliar zone name is not understood.
fn zone_offset(zone: &str) -> Option<i64> {
    if zone.eq_ignore_ascii_case("gmt") || zone.eq_ignore_ascii_case("utc") || zone == "Z" {
        return Some(0);
    }
    let (sign, digits) = match zone.as_bytes().first()? {
        b'+' => (1, &zone[1..]),
        b'-' => (-1, &zone[1..]),
        _ => return None,
    };
    let digits = digits.replace(':', "");
    if digits.len() != 4 {
        return None;
    }
    let hours: i64 = digits[..2].parse().ok()?;
    let minutes: i64 = digits[2..].parse().ok()?;
    if minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

/// Which bytes of `meta` the request's `Range` header asks for.
///
/// Only a single range is honoured: `bytes=a-b`, `bytes=a-` and the suffix form `bytes=-n`,
/// with `b` clamped to the last byte. A `Range` we cannot make sense of (another unit, a
/// reversed range, several ranges we would have to send as `multipart/byteranges`) is ignored
/// and the whole file goes out as `200`, as RFC 9110 allows.
pub fn range_for(meta: &FileMeta, req: &RequestInfo) -> RangeOutcome {
    let Some(spec) = condition(req, "range") else {
        return RangeOutcome::Full;
    };
    // RFC 9110 14.2: `If-Range` guards a resumed download. If the validator no longer describes
    // the file the client is resuming from, the bytes it already holds belong to another
    // representation, so the whole file goes out instead of a range cut out of the new one.
    if let Some(validator) = condition(req, "if-range")
        && !if_range_matches(validator, meta)
    {
        return RangeOutcome::Full;
    }
    let Some((unit, items)) = spec.split_once('=') else {
        return RangeOutcome::Full;
    };
    let unit = unit.trim();
    if !unit.eq_ignore_ascii_case("bytes") || items.trim().is_empty() {
        return RangeOutcome::Full;
    }
    // How many range instances one header may ask for. RFC 9110 14.2 names "a set of many small
    // ranges" as the mark of a broken or deliberate client and lets the server ignore the header,
    // and every part of the multipart body costs its own framing (~80 bytes) plus its own read --
    // uncapped, a few KiB of request header becomes megabytes of response. 512 is nginx's
    // `max_ranges` rule of thumb; past it the header is ignored and the whole file goes out, which
    // is what nginx does too.
    const MAX_RANGE_INSTANCES: usize = 512;
    if items.split(',').count() > MAX_RANGE_INSTANCES {
        return RangeOutcome::Full;
    }
    // A list is a list: every item has to parse or the whole header is meaningless (RFC 9110
    // 14.2), but an item that parses and simply lies past the end is dropped, and only a list
    // with nothing satisfiable left in it is a 416.
    let mut ranges = Vec::new();
    let mut unsatisfiable = false;
    for item in items.split(',') {
        match parse_range_item(item.trim(), meta.len) {
            Item::Malformed => return RangeOutcome::Full,
            Item::Unsatisfiable => unsatisfiable = true,
            Item::Range(range) => ranges.push(range),
        }
    }
    match ranges.len() {
        0 if unsatisfiable => RangeOutcome::Unsatisfiable,
        0 => RangeOutcome::Full,
        1 => RangeOutcome::Partial(ranges.remove(0)),
        _ => RangeOutcome::Multiple(ranges),
    }
}

/// One `bytes=` item, parsed against a file of `len` bytes.
enum Item {
    /// Not a range at all (a garbage byte position, an end before a start): the whole header is
    /// to be ignored, which is the safe answer -- a `206` of the wrong bytes is worse than a `200`.
    Malformed,
    /// A well-formed range the file cannot satisfy.
    Unsatisfiable,
    Range(Range),
}

fn parse_range_item(item: &str, len: u64) -> Item {
    let Some((first, last)) = item.split_once('-') else {
        return Item::Malformed;
    };
    let (start, end) = if first.is_empty() {
        // `bytes=-n`: the last n bytes. A suffix of zero bytes matches nothing.
        match last.trim().parse::<u64>() {
            Ok(n) if n > 0 => (len.saturating_sub(n), len.saturating_sub(1)),
            Ok(_) => return Item::Unsatisfiable,
            Err(_) => return Item::Malformed,
        }
    } else {
        let Ok(start) = first.trim().parse::<u64>() else {
            return Item::Malformed;
        };
        // An open-ended range runs to the end of the file; an explicit end that falls before the
        // first byte is malformed, not empty, and so is ignored.
        let end = if last.trim().is_empty() {
            len.saturating_sub(1)
        } else {
            let Ok(end) = last.trim().parse::<u64>() else {
                return Item::Malformed;
            };
            if end < start {
                return Item::Malformed;
            }
            end
        };
        (start, end)
    };
    // First byte at or past the end: nothing to send, whatever the last byte claimed.
    if start >= len {
        return Item::Unsatisfiable;
    }
    Item::Range(Range {
        start,
        end: end.min(len - 1),
    })
}

/// One row of a directory listing.
struct Entry {
    /// Name as displayed, with `/` on directories.
    name: String,
    /// Percent-encoded target of the link, `/`-suffixed for directories.
    href: String,
    /// Modification time, for the second column.
    modified: String,
    /// `None` for a directory, which has no meaningful size.
    size: Option<u64>,
}

/// Owns the descriptor transferred to `fdopendir`.
struct DirectoryStream(*mut libc::DIR);

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // The stream owns its descriptor, including on an early return from enumeration.
        unsafe { libc::closedir(self.0) };
    }
}

/// The platform's thread-local errno slot, used to distinguish EOF from a `readdir` error.
fn errno_slot() -> *mut libc::c_int {
    #[cfg(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "hurd",
        target_os = "emscripten",
        target_os = "redox"
    ))]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    unsafe {
        libc::__error()
    }
    #[cfg(any(
        target_os = "android",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "cygwin",
        target_os = "nuttx"
    ))]
    unsafe {
        libc::__errno()
    }
    #[cfg(any(target_os = "solaris", target_os = "illumos"))]
    unsafe {
        libc::___errno()
    }
    #[cfg(target_os = "aix")]
    unsafe {
        libc::_Errno()
    }
    #[cfg(target_os = "haiku")]
    unsafe {
        libc::_errnop()
    }
}

/// nginx style directory listing: one row per entry with a relative link, the modification time
/// in UTC and the size in bytes, names HTML-escaped, directories suffixed with `/` in both the
/// link text and the target, rows sorted by name, a `../` row above them all, and the page
/// closed by a footer naming the request path's listing.
///
/// `dir` is the already-authorized directory descriptor and is consumed by this function.
/// `request_path` is only used for the title and to decide whether the `../` row belongs there
/// (not at the site root). A directory that cannot be read returns its `io::Error` for the
/// caller to map onto a status; only an entry that vanishes while the listing is built is
/// skipped.
pub fn render_autoindex(dir: std::fs::File, request_path: &str) -> std::io::Result<Vec<u8>> {
    use std::os::fd::{AsRawFd, IntoRawFd};

    // On failure `dir` retains ownership; on success the stream owns the descriptor.
    let stream = unsafe { libc::fdopendir(dir.as_raw_fd()) };
    if stream.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let _ = dir.into_raw_fd();
    let stream = DirectoryStream(stream);
    let fd = unsafe { libc::dirfd(stream.0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let mut entries: Vec<Entry> = Vec::new();
    loop {
        // POSIX leaves errno unchanged at EOF; clear it before every call.
        let errno = errno_slot();
        unsafe { *errno = 0 };
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let error = unsafe { *errno };
            if error != 0 {
                return Err(std::io::Error::from_raw_os_error(error));
            }
            break;
        }
        // `d_name` is NUL-terminated and remains valid until the next `readdir` call.
        let raw = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = raw.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let mut meta = std::mem::MaybeUninit::<libc::stat>::uninit();
        // Look up the entry relative to the open directory without following a symlink.
        if unsafe {
            libc::fstatat(
                fd,
                raw.as_ptr(),
                meta.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                continue;
            }
            return Err(error);
        }
        let meta = unsafe { meta.assume_init() };
        let is_dir = meta.st_mode & libc::S_IFMT == libc::S_IFDIR;
        // The link uses the actual bytes; the display may use U+FFFD for invalid UTF-8.
        let href = format!("{}{}", href_encode(bytes), if is_dir { "/" } else { "" });
        let name = String::from_utf8_lossy(bytes).into_owned();
        // libc's time_t is narrower than i64 on some supported Unix targets.
        #[allow(clippy::unnecessary_cast)]
        let modified = meta.st_mtime as i64;
        entries.push(Entry {
            name: if is_dir { format!("{name}/") } else { name },
            modified: DateTime::<Utc>::from_timestamp(modified, 0)
                .unwrap_or_else(|| DateTime::<Utc>::from(UNIX_EPOCH))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            size: (!is_dir).then_some(meta.st_size as u64),
            href,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    let width = entries
        .iter()
        .map(|entry| entry.name.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(16, 64);
    let title = html_escape(request_path);
    let mut out = String::with_capacity(256 + entries.len() * (width + 48));
    out.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head><title>Index of ");
    out.push_str(&title);
    out.push_str("</title><meta charset=\"utf-8\"></head>\n<body>\n<h1>Index of ");
    out.push_str(&title);
    out.push_str("</h1>\n<pre>");
    if request_path != "/" {
        out.push_str("<a href=\"../\">../</a>\n");
    }
    for entry in &entries {
        let href = html_escape(&entry.href);
        let name = html_escape(&entry.name);
        let link = format!("<a href=\"{href}\" title=\"{href}\">{name}</a>");
        let pad = " ".repeat(width.saturating_sub(entry.name.chars().count()) + 2);
        let size = match entry.size {
            Some(size) => format!("{size:>14}"),
            None => "             -".to_string(),
        };
        out.push_str(&link);
        out.push_str(&pad);
        out.push_str(&entry.modified);
        out.push_str(&size);
        out.push('\n');
    }
    out.push_str("</pre>\n<hr><center>Index of ");
    out.push_str(&title);
    out.push_str("</center>\n</body>\n</html>\n");
    Ok(out.into_bytes())
}

/// Escape the characters that could end the surrounding element or attribute.
fn html_escape(text: &str) -> Cow<'_, str> {
    if !text
        .bytes()
        .any(|b| matches!(b, b'&' | b'<' | b'>' | b'"' | b'\''))
    {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

/// Percent-encode a file name for use as a relative link target. `/`, `%`, `#`, `?` and `&` have
/// to go, spaces become `%20`, and so does every byte above 0x7F: a name that is not valid UTF-8
/// still links to the file it is actually called, not to the replacement character shown beside
/// the link.
fn href_encode(name: &[u8]) -> String {
    let mut out = String::with_capacity(name.len() + 8);
    // A colon before the first slash turns the href into a scheme: a document root holding
    // `http:bugreport.txt` would otherwise list a link that leaves the site. RFC 3986 4.2 allows a
    // literal colon anywhere after the first slash, so only the part in front of it is escaped --
    // and `%3A` comes back through the request path's percent-decoding as the same name on disk.
    let mut before_first_slash = true;
    for byte in name {
        if *byte == b'/' {
            before_first_slash = false;
        }
        let keep = href_safe(*byte) || (*byte == b':' && !before_first_slash);
        if keep {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn href_safe(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b'@'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use http::{HeaderName, HeaderValue};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// Fresh sub-directory of the temp dir, removed again when the test ends.
    struct Sandbox {
        dir: PathBuf,
    }

    impl Sandbox {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "orbweb-staticfile-{name}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create sandbox");
            Sandbox { dir }
        }

        /// Write `rel`, creating its parent directories.
        fn write(&self, rel: &str, body: &str) -> PathBuf {
            let path = self.dir.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create parent directory");
            }
            fs::write(&path, body).expect("write file");
            path
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn indexed(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    fn site_at(base: &Path, autoindex: bool, index: &[&str]) -> StaticSite {
        StaticSite {
            root: Some(base.to_path_buf()),
            alias: None,
            autoindex,
            index: indexed(index),
            fallback: Vec::new(),
            // 生产默认那一档:`fallback_scope` 不写就是资源缺了 404。
            fallback_routes_only: true,
            resolve_cache: ResolveCache::default(),
            header_cache: Default::default(),
            mime: MimeTable::builtin_arc(),
        }
    }

    /// 测试用的 [`response_header`]:类型表用编进二进制的那份,断言才只写它们真正在查的那四样。
    fn header_for(
        path: &Path,
        meta: &FileMeta,
        req: &RequestInfo<'_>,
        template: Option<&HeaderTemplate>,
    ) -> ResponseHeader {
        response_header(path, meta, req, template, &MimeTable::default())
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            let name = HeaderName::from_bytes(name.as_bytes()).expect("valid header name");
            map.insert(
                name,
                HeaderValue::from_str(value).expect("valid header value"),
            );
        }
        map
    }

    fn request<'a>(path: &'a str, headers: &'a HeaderMap) -> RequestInfo<'a> {
        RequestInfo {
            path,
            method: "GET",
            headers,
        }
    }

    fn meta_of(path: &Path) -> FileMeta {
        inside(
            &std::fs::canonicalize(path.parent().unwrap()).unwrap(),
            path,
        )
        .expect("file inside its own directory")
    }

    fn header_of<'a>(resp: &'a ResponseHeader, name: &str) -> Option<&'a str> {
        resp.headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn fixed_meta() -> FileMeta {
        FileMeta {
            len: 5,
            mtime: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            is_dir: false,
        }
    }

    /// A listing has to link to the name the file actually has. Displaying U+FFFD is fine;
    /// pointing at it is not, because no file is called that. (macOS cannot even create such a
    /// name, so this stays a unit test.)
    #[test]
    fn autoindex_links_a_name_by_its_bytes() {
        let raw = *b"bad\xffname.txt";
        assert_eq!(href_encode(&raw), "bad%FFname.txt");
        // `/` goes too: a link segment must stay one path element.
        assert_eq!(href_encode(b"sub dir/a#b"), "sub%20dir%2Fa%23b");
        assert_eq!(href_encode(b"plain.css"), "plain.css");
        // A colon in the first segment is a scheme to the browser: `http:bugreport.txt` has to be
        // escaped or the listing's own link leaves the site. After a slash it is just a byte.
        assert_eq!(href_encode(b"http:bugreport.txt"), "http%3Abugreport.txt");
        assert_eq!(href_encode(b"sub/a:b.txt"), "sub%2Fa:b.txt");
    }

    /// A resumed `Range` is honoured only while `If-Range` still describes the file: the bytes the
    /// client already holds have to belong to the representation being cut up.
    #[test]
    fn if_range_has_to_describe_the_file() {
        let meta = fixed_meta();
        let asked = |if_range: &str| {
            let map = headers(&[("range", "bytes=1-"), ("if-range", if_range)]);
            range_for(&meta, &request("/f", &map))
        };
        let part = RangeOutcome::Partial(Range { start: 1, end: 4 });
        assert_eq!(asked(&etag(&meta)), RangeOutcome::Full);
        assert_eq!(
            asked(&http_date(DateTime::<Utc>::from(meta.mtime))),
            RangeOutcome::Full,
            "a date with second resolution cannot prove byte identity"
        );
        assert_eq!(asked("\"1-1\""), RangeOutcome::Full);
        assert_eq!(
            asked(&http_date(DateTime::<Utc>::from(
                meta.mtime + Duration::from_secs(1)
            ))),
            RangeOutcome::Full
        );
        let weak = etag(&meta);
        assert_eq!(
            asked(weak.strip_prefix("W/").expect("metadata validator is weak")),
            RangeOutcome::Full,
            "even the same opaque value spelled as a strong tag cannot match the weak validator"
        );
        assert_eq!(asked("not a validator"), RangeOutcome::Full);
        // Without `If-Range` the range stands on its own.
        let map = headers(&[("range", "bytes=1-")]);
        assert_eq!(range_for(&meta, &request("/f", &map)), part);
    }

    fn date_of(seconds: u64) -> String {
        http_date(Utc.timestamp_opt(seconds as i64, 0).unwrap())
    }

    #[test]
    fn root_and_alias_map_onto_their_base() {
        let sandbox = Sandbox::new("map");
        sandbox.write("a.txt", "hello");
        let none = HeaderMap::new();

        let root = site_at(&sandbox.dir, false, &[]);
        let decision = root.decide("/docs", &request("/a.txt", &none));
        assert!(
            matches!(&decision, Decision::Serve { path } if *path == sandbox.dir.join("a.txt")),
            "{decision:?}"
        );

        let alias = StaticSite {
            root: None,
            alias: Some(sandbox.dir.clone()),
            autoindex: false,
            index: Vec::new(),
            fallback: Vec::new(),
            fallback_routes_only: true,
            resolve_cache: ResolveCache::default(),
            header_cache: Default::default(),
            mime: MimeTable::builtin_arc(),
        };
        // The location prefix is replaced by the base, not looked for inside it.
        let decision = alias.decide("/static", &request("/static/a.txt", &none));
        assert!(
            matches!(&decision, Decision::Serve { path } if *path == sandbox.dir.join("a.txt")),
            "{decision:?}"
        );
        // nginx replaces the prefix text, so a longer path segment keeps its tail.
        assert!(matches!(
            alias.decide("/static", &request("/statics/a.txt", &none)),
            Decision::NotFound
        ));
        // A location matching the whole path serves the base itself.
        assert!(matches!(
            alias.decide("/", &request("/a.txt", &none)),
            Decision::Serve { .. }
        ));
    }

    /// An `alias` location whose own path carries percent-escapes has to be stripped in its decoded
    /// form, because the request path arrives decoded. Undecoded, the strip fails and the whole path
    /// -- prefix included -- is looked up under the base, which serves the wrong file (200, not 404)
    /// and caches that answer under the tail it did manage to name.
    #[test]
    fn an_escaped_alias_prefix_is_stripped_decoded() {
        let sandbox = Sandbox::new("alias-escape");
        sandbox.write("a.txt", "what the location names");
        sandbox.write("my dir/a.txt", "what the undecoded strip finds");
        let none = HeaderMap::new();
        let alias = StaticSite {
            root: None,
            alias: Some(sandbox.dir.clone()),
            autoindex: false,
            index: Vec::new(),
            fallback: Vec::new(),
            fallback_routes_only: true,
            resolve_cache: ResolveCache::default(),
            header_cache: Default::default(),
            mime: MimeTable::builtin_arc(),
        };
        let decision = alias.decide("/my%20dir", &request("/my%20dir/a.txt", &none));
        assert!(
            matches!(&decision, Decision::Serve { path } if *path == sandbox.dir.join("a.txt")),
            "{decision:?}"
        );
    }

    /// A path that walks out of the base is refused, not resolved: `decide` never has to learn where
    /// the base's parent lives. The proxy resolves `.`/`..` before it matches a location
    /// ([`normalize_path`]), so these spellings reach it already merged -- what is pinned here is the
    /// second net, and the only one for a caller that hands `decide` a path of its own.
    #[test]
    fn traversal_is_rejected_not_normalised() {
        let sandbox = Sandbox::new("traversal");
        let base = sandbox.dir.join("www");
        fs::create_dir_all(&base).expect("create base");
        fs::write(base.join("a.txt"), "served").expect("write file");
        fs::write(sandbox.dir.join("secret.txt"), "top secret").expect("write file");

        let site = site_at(&base, true, &[]);
        let none = HeaderMap::new();
        for path in [
            "/../secret.txt",
            "/..%2fsecret.txt",
            "/..%2Fsecret.txt",
            "/%2e%2e/secret.txt",
            "/%2E%2E%2Fsecret.txt",
            "/a.txt/../../secret.txt",
            "/./a.txt",
            "/a%00.txt",
            "/%ff%fe.txt",
        ] {
            assert!(
                matches!(site.decide("/x", &request(path, &none)), Decision::NotFound),
                "{path} should not be served"
            );
        }
        assert!(matches!(
            site.decide("/x", &request("/a.txt", &none)),
            Decision::Serve { .. }
        ));
        // A base that does not exist, or is not configured at all, serves nothing.
        let missing_base = site_at(&sandbox.dir.join("nope"), true, &[]);
        assert!(matches!(
            missing_base.decide("/x", &request("/a.txt", &none)),
            Decision::NotFound
        ));
        let no_base = StaticSite {
            root: None,
            alias: None,
            autoindex: true,
            index: Vec::new(),
            fallback: Vec::new(),
            fallback_routes_only: true,
            resolve_cache: ResolveCache::default(),
            header_cache: Default::default(),
            mime: MimeTable::builtin_arc(),
        };
        assert!(matches!(
            no_base.decide("/x", &request("/a.txt", &none)),
            Decision::NotFound
        ));
    }

    /// The pass nginx runs before it looks for a location: slashes merged, dot segments resolved,
    /// and the result escaped again so it is still a URI path.
    #[test]
    fn a_request_path_normalises_to_the_shape_locations_are_matched_on() {
        for (raw, want) in [
            ("//admin/secret.txt", "/admin/secret.txt"),
            // `%2f` decodes into the doubled slash, so it opened the same hole.
            ("/%2fadmin/secret.txt", "/admin/secret.txt"),
            ("/admin//", "/admin/"),
            ("/./admin/secret.txt", "/admin/secret.txt"),
            ("/public/../admin/secret.txt", "/admin/secret.txt"),
            ("/%2e%2e/admin/x", "/admin/x"),
            ("/a/b/../../c", "/c"),
            ("/a/..", "/"),
            ("/..", "/"),
            ("//", "/"),
            // A stray byte in front of a doubled slash cannot keep that slash by failing to decode:
            // what comes back out is the escaped spelling.
            ("/%ff//x", "/%FF/x"),
        ] {
            assert_eq!(
                normalize_path(raw).as_deref(),
                Some(want),
                "normalising {raw}"
            );
        }
    }

    /// The ordinary request is left byte for byte as the client sent it -- including an escape that
    /// decodes to something a path cannot hold, since rewriting it would be a change nobody asked
    /// for.
    #[test]
    fn an_already_normalised_path_is_left_alone() {
        for raw in [
            "/admin/secret.txt",
            "/",
            "/a+b",
            "/café",
            "/v1/users/42",
            "/a%25b",
            "*",
        ] {
            assert_eq!(normalize_path(raw), None, "{raw} needs no work");
        }
        // The two halves are each other's inverse over the safe set, which is the reason `/a%25b`
        // needs no work above: decoding then re-escaping it has to land back on the same bytes.
        assert_eq!(encode_uri_path(b"/a%b"), "/a%25b");
    }

    #[test]
    fn escapes_are_decoded_and_plus_stays_literal() {
        let sandbox = Sandbox::new("escape");
        sandbox.write("my file.txt", "x");
        sandbox.write("a+b.txt", "x");
        sandbox.write("sub/inner.txt", "x");
        let site = site_at(&sandbox.dir, false, &[]);
        let none = HeaderMap::new();

        assert!(matches!(
            site.decide("/x", &request("/my%20file.txt", &none)),
            Decision::Serve { .. }
        ));
        assert!(matches!(
            site.decide("/x", &request("/a+b.txt", &none)),
            Decision::Serve { .. }
        ));
        assert!(matches!(
            site.decide("/x", &request("/my+file.txt", &none)),
            Decision::NotFound
        ));
        // An escaped separator is a separator once decoded, still inside the base.
        let decision = site.decide("/x", &request("/sub%2finner.txt", &none));
        assert!(
            matches!(&decision, Decision::Serve { path } if *path == sandbox.dir.join("sub/inner.txt")),
            "{decision:?}"
        );
    }

    #[test]
    fn directories_redirect_then_pick_index_then_list() {
        let sandbox = Sandbox::new("directory");
        sandbox.write("d/index.htm", "index");
        sandbox.write("empty/thing.txt", "x");
        let index = ["index.html", "index.htm"];
        let listed = site_at(&sandbox.dir, true, &index);
        let plain = site_at(&sandbox.dir, false, &index);
        let none = HeaderMap::new();

        // The second index candidate is the one that exists.
        let decision = listed.decide("/x", &request("/d/", &none));
        assert!(
            matches!(&decision, Decision::Serve { path } if *path == sandbox.dir.join("d/index.htm")),
            "{decision:?}"
        );
        // Without the trailing slash the redirect wins over the index, so the relative links
        // inside the index file keep resolving against the directory.
        let decision = listed.decide("/x", &request("/d", &none));
        assert!(
            matches!(&decision, Decision::Redirect { location } if location == "/d/"),
            "{decision:?}"
        );
        // A directory with no index file is redirected to the absolute path with the slash.
        let decision = listed.decide("/x", &request("/empty", &none));
        assert!(
            matches!(&decision, Decision::Redirect { location } if location == "/empty/"),
            "{decision:?}"
        );
        // With `alias` the redirect keeps the location prefix the client asked for.
        let aliased = StaticSite {
            root: None,
            alias: Some(sandbox.dir.clone()),
            autoindex: true,
            index: indexed(&index),
            fallback: Vec::new(),
            fallback_routes_only: true,
            resolve_cache: ResolveCache::default(),
            header_cache: Default::default(),
            mime: MimeTable::builtin_arc(),
        };
        let decision = aliased.decide("/static", &request("/static/empty", &none));
        assert!(
            matches!(&decision, Decision::Redirect { location } if location == "/static/empty/"),
            "{decision:?}"
        );
        // No index file: listed when `autoindex` is on, 404 when it is off.
        let decision = listed.decide("/x", &request("/empty/", &none));
        assert!(
            matches!(&decision, Decision::Autoindex { dir } if *dir == sandbox.dir.join("empty")),
            "{decision:?}"
        );
        assert!(matches!(
            plain.decide("/x", &request("/empty/", &none)),
            Decision::NotFound
        ));
        // The site root is a directory like any other.
        assert!(matches!(
            listed.decide("/x", &request("/", &none)),
            Decision::Autoindex { .. }
        ));
    }

    #[test]
    fn missing_file_is_not_found() {
        let sandbox = Sandbox::new("missing");
        sandbox.write("a.txt", "hello");
        let site = site_at(&sandbox.dir, true, &["index.html"]);
        let none = HeaderMap::new();
        for path in ["/nope.txt", "/d/nope.txt", "/a.txt/b"] {
            assert!(
                matches!(site.decide("/x", &request(path, &none)), Decision::NotFound),
                "{path}"
            );
        }
    }

    #[test]
    fn fallback_answers_a_miss_with_the_entry_file() {
        let sandbox = Sandbox::new("fallback");
        sandbox.write("index.html", "<html>shell</html>");
        sandbox.write("real.css", "body{}");
        fs::create_dir_all(sandbox.dir.join("empty")).expect("create directory");
        let none = HeaderMap::new();
        let entry = sandbox.dir.join("index.html");
        let site = StaticSite {
            fallback: vec![PathBuf::from("index.html")],
            ..site_at(&sandbox.dir, false, &["index.html"])
        };
        // 深链与空目录落到入口文件,存在的文件仍然优先。
        for path in ["/deep/route", "/empty/"] {
            assert!(
                matches!(&site.decide("/x", &request(path, &none)), Decision::Serve { path: hit } if *hit == entry),
                "{path}"
            );
        }
        // 默认那一档:看着像要一个文件的 miss 不吃外壳,就是这个站点的 404。
        for path in [
            "/assets/missing.css",
            "/theme.css",
            "/favicon.ico",
            "/user/ye.min",
        ] {
            assert!(
                matches!(site.decide("/x", &request(path, &none)), Decision::NotFound),
                "{path} must 404, not wear the shell"
            );
        }
        // `fallback_scope: all` 是旧行为:任何 miss 都吃外壳(nginx 的 try_files 原样)。
        let everything = StaticSite {
            fallback: vec![PathBuf::from("index.html")],
            fallback_routes_only: false,
            ..site_at(&sandbox.dir, false, &["index.html"])
        };
        for path in ["/assets/missing.css", "/user/ye.min"] {
            assert!(
                matches!(&everything.decide("/x", &request(path, &none)), Decision::Serve { path: hit } if *hit == entry),
                "{path}"
            );
        }
        assert!(matches!(
            &site.decide("/x", &request("/real.css", &none)),
            Decision::Serve { path } if *path == sandbox.dir.join("real.css")
        ));
        // 入口文件自己不在就是原来的 404,回落不递归。
        let gone = StaticSite {
            fallback: vec![PathBuf::from("nope.html")],
            ..site_at(&sandbox.dir, false, &["index.html"])
        };
        assert!(matches!(
            gone.decide("/x", &request("/deep/route", &none)),
            Decision::NotFound
        ));
        // 被拒绝的路径不回落:`.`/`..` 是明确不要的,POST 与目录缺斜杠各有自己的答复。
        assert!(matches!(
            site.decide("/x", &request("/../index.html", &none)),
            Decision::NotFound
        ));
        let post = RequestInfo {
            path: "/deep/route",
            method: "POST",
            headers: &none,
        };
        assert!(matches!(
            site.decide("/x", &post),
            Decision::MethodNotAllowed
        ));
        assert!(matches!(
            &site.decide("/x", &request("/empty", &none)),
            Decision::Redirect { .. }
        ));
    }

    /// 一条链就是 nginx 的 `try_files` 列表:先命中的赢,缺的那环让给下一环,一个都不在才是 404。
    /// 顺序是写下来的顺序,不是谁存在谁先。
    #[test]
    fn fallback_chain_hands_over_to_the_next_candidate() {
        let sandbox = Sandbox::new("fallback-chain");
        let shared = sandbox.write("index.html", "<html>shared</html>");
        let english = sandbox.write("en/index.html", "<html>english</html>");
        fs::create_dir_all(sandbox.dir.join("empty")).expect("create directory");
        let none = HeaderMap::new();

        let both = StaticSite {
            fallback: vec![PathBuf::from("en/index.html"), PathBuf::from("index.html")],
            ..site_at(&sandbox.dir, false, &["index.html"])
        };
        // 两环都在:第一环答复,和它后面那环是谁无关。
        assert!(
            matches!(&both.decide("/x", &request("/en/deep", &none)), Decision::Serve { path: hit } if *hit == english),
            "the first candidate must answer while it exists"
        );
        // 第一环不在:第二环接住,深链与空目录一样。
        let second = StaticSite {
            fallback: vec![PathBuf::from("de/index.html"), PathBuf::from("index.html")],
            ..site_at(&sandbox.dir, false, &["index.html"])
        };
        for path in ["/de/deep", "/empty/"] {
            assert!(
                matches!(&second.decide("/x", &request(path, &none)), Decision::Serve { path: hit } if *hit == shared),
                "{path}"
            );
        }
        // 一个都不在就是原来的 404;目录也不算「在」——回落只发文件。
        let none_of_them = StaticSite {
            fallback: vec![PathBuf::from("de/index.html"), PathBuf::from("empty")],
            ..site_at(&sandbox.dir, false, &["index.html"])
        };
        assert!(matches!(
            none_of_them.decide("/x", &request("/deep/route", &none)),
            Decision::NotFound
        ));
    }

    /// 边界只看最后一段:段首的点不算,点不在最后一段也不算,尾斜杠的目录还是路由。
    #[test]
    fn only_a_dot_inside_the_last_segment_makes_a_path_look_like_a_file() {
        for path in [
            "/assets/app-9f3c.js",
            "/theme.CSS",
            "/favicon.ico",
            "/a.b/c.d",
            "/%65.x",
        ] {
            assert!(StaticSite::looks_like_asset(path.as_bytes()), "{path}");
        }
        for path in [
            "/",
            "/deep/route",
            "/sub/",
            "/.well-known/acme-challenge/tok",
            "/.hidden",
            "/v1.2/users",
            "/a.b/c",
            "",
        ] {
            assert!(!StaticSite::looks_like_asset(path.as_bytes()), "{path}");
        }
    }

    #[test]
    fn fallback_never_shadows_a_file_that_shows_up_later() {
        let sandbox = Sandbox::new("fallback-late");
        sandbox.write("index.html", "<html>shell</html>");
        let none = HeaderMap::new();
        let site = StaticSite {
            fallback: vec![PathBuf::from("index.html")],
            // 这一条要验的是「回落的答案不进 resolve_cache」,与外壳发给谁无关;`/app.js` 在默认
            // 那一档根本不吃外壳,所以这一格显式写 `all`。
            fallback_routes_only: false,
            ..site_at(&sandbox.dir, false, &["index.html"])
        };
        let entry = sandbox.dir.join("index.html");
        assert!(matches!(
            &site.decide("/x", &request("/app.js", &none)),
            Decision::Serve { path: hit } if *hit == entry
        ));
        // 回落的答案不进 resolve_cache:文件落盘之后同一个路径要立刻是自己的。
        sandbox.write("app.js", "console.log(1)");
        assert!(matches!(
            &site.decide("/x", &request("/app.js", &none)),
            Decision::Serve { path } if *path == sandbox.dir.join("app.js")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_must_not_leave_the_base() {
        use std::os::unix::fs::symlink;

        let sandbox = Sandbox::new("symlink");
        let base = sandbox.dir.join("www");
        fs::create_dir_all(base.join("real")).expect("create directories");
        fs::write(base.join("plain.txt"), "ok").expect("write file");
        fs::write(base.join("real/index.html"), "inside").expect("write file");
        fs::write(sandbox.dir.join("secret.txt"), "top secret").expect("write file");
        sandbox.write("outside/index.html", "outside");
        symlink(sandbox.dir.join("secret.txt"), base.join("out.txt")).expect("symlink");
        symlink("plain.txt", base.join("in.txt")).expect("symlink");
        symlink("nowhere.txt", base.join("dangling.txt")).expect("symlink");
        symlink(sandbox.dir.join("outside"), base.join("linkdir")).expect("symlink");

        let site = site_at(&base, true, &["index.html"]);
        let none = HeaderMap::new();
        // A link to a file inside the base is served, with the target's size and time.
        let decision = site.decide("/x", &request("/in.txt", &none));
        let Decision::Serve { path } = decision else {
            panic!("in.txt should be served: {decision:?}");
        };
        let meta = meta_of(&path);
        assert_eq!(meta.len, 2);
        // A link out of the base, a dangling one, and a listed symlinked directory are not.
        assert!(matches!(
            site.decide("/x", &request("/out.txt", &none)),
            Decision::NotFound
        ));
        assert!(matches!(
            site.decide("/x", &request("/dangling.txt", &none)),
            Decision::NotFound
        ));
        assert!(matches!(
            site.decide("/x", &request("/linkdir/index.html", &none)),
            Decision::NotFound
        ));
        // An escaping directory is refused before it can be listed or indexed, while a directory
        // that stays inside still serves its index.
        assert!(matches!(
            site.decide("/x", &request("/linkdir/", &none)),
            Decision::NotFound
        ));
        let inside = site.decide("/x", &request("/real/", &none));
        assert!(
            matches!(&inside, Decision::Serve { path } if *path == base.join("real/index.html")),
            "{inside:?}"
        );
    }

    #[test]
    fn fifo_is_not_a_servable_file() {
        let sandbox = Sandbox::new("fifo");
        let fifo = sandbox.dir.join("pipe");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let site = site_at(&sandbox.dir, false, &[]);
        assert!(matches!(
            site.decide("/", &request("/pipe", &HeaderMap::new())),
            Decision::NotFound
        ));
    }

    #[test]
    fn a_checked_path_cannot_be_swapped_for_an_outside_symlink() {
        use std::os::unix::fs::symlink;
        let sandbox = Sandbox::new("swap-link");
        let base = sandbox.dir.join("root");
        fs::create_dir_all(&base).unwrap();
        let path = base.join("file");
        fs::write(&path, "inside").unwrap();
        let secret = sandbox.write("secret", "outside");
        let site = site_at(&base, false, &[]);
        assert!(matches!(
            site.decide("/", &request("/file", &HeaderMap::new())),
            Decision::Serve { .. }
        ));
        fs::remove_file(&path).unwrap();
        symlink(secret, &path).unwrap();
        assert!(site.open_beneath(&path).is_err());
    }

    #[test]
    fn switching_root_updates_direct_index_and_fallback() {
        use std::io::Read;
        use std::os::unix::fs::symlink;
        let sandbox = Sandbox::new("root-switch");
        sandbox.write("a/direct.txt", "old direct");
        sandbox.write("a/dir/index.html", "old index");
        sandbox.write("a/index.html", "old fallback");
        sandbox.write("b/direct.txt", "new direct");
        sandbox.write("b/dir/index.html", "new index");
        sandbox.write("b/index.html", "new fallback");
        sandbox.write("secret", "outside");
        symlink(sandbox.dir.join("secret"), sandbox.dir.join("b/outside")).unwrap();
        let current = sandbox.dir.join("current");
        symlink(sandbox.dir.join("a"), &current).unwrap();
        let mut site = site_at(&current, false, &["index.html"]);
        site.fallback.push(PathBuf::from("index.html"));
        let none = HeaderMap::new();
        let read = |path: &str| {
            let Decision::Serve { path } = site.decide("/", &request(path, &none)) else {
                panic!("missing path");
            };
            let mut result = String::new();
            site.open_beneath(&path)
                .unwrap()
                .read_to_string(&mut result)
                .unwrap();
            result
        };
        assert_eq!(read("/direct.txt"), "old direct");
        assert_eq!(read("/dir/"), "old index");
        assert_eq!(read("/missing"), "old fallback");
        let next = sandbox.dir.join("next");
        symlink(sandbox.dir.join("b"), &next).unwrap();
        fs::rename(next, &current).unwrap();
        assert_eq!(read("/direct.txt"), "new direct");
        assert_eq!(read("/dir/"), "new index");
        assert_eq!(read("/missing"), "new fallback");
        assert!(site.open_beneath(&current.join("outside")).is_err());
    }

    #[test]
    fn same_timestamp_replacement_cannot_validate_or_resume() {
        let sandbox = Sandbox::new("same-time");
        let path = sandbox.write("data.txt", "first");
        let when = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let set_time = || {
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(when))
                .unwrap()
        };
        set_time();
        let old_tag = etag(&meta_of(&path));
        fs::write(&path, "other").unwrap();
        set_time();
        let meta = meta_of(&path);
        let conditions = headers(&[("if-none-match", &old_tag)]);
        assert_eq!(
            header_for(&path, &meta, &request("/data.txt", &conditions), None).status,
            StatusCode::OK
        );
        let conditions = headers(&[("if-match", &old_tag)]);
        assert_eq!(
            header_for(&path, &meta, &request("/data.txt", &conditions), None).status,
            StatusCode::PRECONDITION_FAILED
        );
        let conditions = headers(&[("range", "bytes=1-"), ("if-range", &old_tag)]);
        assert_eq!(
            range_for(&meta, &request("/data.txt", &conditions)),
            RangeOutcome::Full
        );
    }

    #[test]
    fn only_get_and_head_are_served() {
        let sandbox = Sandbox::new("method");
        sandbox.write("a.txt", "hello");
        let site = site_at(&sandbox.dir, false, &[]);
        let none = HeaderMap::new();
        for method in ["POST", "PUT", "OPTIONS", "post", "DELETE"] {
            let info = RequestInfo {
                path: "/a.txt",
                method,
                headers: &none,
            };
            assert!(
                matches!(site.decide("/x", &info), Decision::MethodNotAllowed),
                "{method}"
            );
        }
        for method in ["GET", "HEAD"] {
            let info = RequestInfo {
                path: "/a.txt",
                method,
                headers: &none,
            };
            assert!(
                matches!(site.decide("/x", &info), Decision::Serve { .. }),
                "{method}"
            );
        }
    }

    #[test]
    fn response_header_carries_validators_and_type() {
        let sandbox = Sandbox::new("header");
        let html = sandbox.write("page.html", "hello");
        let meta = meta_of(&html);
        assert_eq!(meta.len, 5);
        let none = HeaderMap::new();

        let resp = header_for(&html, &meta, &request("/page.html", &none), None);
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(header_of(&resp, "ETag"), Some(etag(&meta).as_str()));
        assert_eq!(header_of(&resp, "Content-Length"), Some("5"));
        assert_eq!(header_of(&resp, "Content-Type"), Some("text/html"));
        assert_eq!(header_of(&resp, "Accept-Ranges"), Some("bytes"));
        assert!(header_of(&resp, "Last-Modified").is_some());

        for (name, want) in [
            ("style.css", "text/css"),
            ("notes.txt", "text/plain"),
            ("archive.tar.gz", "application/gzip"),
            // 表里没有的名字退成默认类型,与 nginx 的 `default_type` 同一句。
            ("mystery.qqqzzz", "text/plain"),
            ("noextension", "text/plain"),
        ] {
            let path = sandbox.write(name, "x");
            let resp = header_for(&path, &meta_of(&path), &request("/x", &none), None);
            assert_eq!(header_of(&resp, "Content-Type"), Some(want), "{name}");
        }

        // A `Range` never changes this header; the caller turns it into a 206 or a 416.
        let ranged = headers(&[("range", "bytes=0-2")]);
        let resp = header_for(&html, &meta, &request("/page.html", &ranged), None);
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(header_of(&resp, "Content-Length"), Some("5"));
        assert!(resp.headers.get("Content-Range").is_none());
    }

    /// 类型来自那张可以改的表,不是编译期猜的:换一张表,同一个文件名的响应头就跟着换。这是
    /// 「改完 `/etc/orbweb/mime.types`,`orbweb reload` 就生效」在代码里的落点 —— 连每文件那份
    /// 响应头排版缓存(`header_template_as`)也得跟着新表走,不然改了文件却仍是旧类型。
    #[test]
    fn an_edited_table_changes_what_a_file_is_served_as() {
        let sandbox = Sandbox::new("mime-table");
        let css = sandbox.write("style.css", "a{}");
        let meta = meta_of(&css);
        let none = HeaderMap::new();
        let ask = |mime: &MimeTable| {
            let resp = response_header(&css, &meta, &request("/style.css", &none), None, mime);
            header_of(&resp, "Content-Type")
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(ask(&MimeTable::default()), "text/css");

        // 有人把 css 改成 `text/plain`(比如想让浏览器把样式表当文本显示而不是渲染)。
        let edited = crate::mime::parse("text/plain css;\n", "edited.types").expect("parses");
        assert_eq!(ask(&edited), "text/plain");

        let mut site = site_at(&sandbox.dir, false, &[]);
        site.mime = Arc::new(edited);
        let tpl = site.header_template_as(&css, &css, &meta);
        assert_eq!(&*tpl.content_type, "text/plain");
        // 同一个 site 再问一次走的是缓存,答案还得是同一条。
        let again = site.header_template_as(&css, &css, &meta);
        assert!(Arc::ptr_eq(&tpl, &again), "排版缓存要命中");
        assert_eq!(&*again.content_type, "text/plain");
    }

    /// `If-Match` and `If-Unmodified-Since` are the preconditions that decide whether a request
    /// may be acted on at all: a failed one is `412` with no body, and it is answered ahead of the
    /// freshness questions, which are about a request that got to run.
    #[test]
    fn a_failed_precondition_is_412() {
        let sandbox = Sandbox::new("precondition");
        let html = sandbox.write("page.html", "hello");
        let meta = meta_of(&html);
        let ours = etag(&meta);
        let ask = |pairs: &[(&str, &str)]| {
            header_for(&html, &meta, &request("/page.html", &headers(pairs)), None)
        };

        assert_eq!(
            ask(&[("if-match", &ours)]).status,
            StatusCode::PRECONDITION_FAILED,
            "a weak metadata tag cannot satisfy a strong precondition"
        );
        assert_eq!(
            ask(&[("if-match", "*")]).status,
            StatusCode::OK,
            "`*` asks only that something be here, and the file is"
        );

        let gone = ask(&[("if-match", "\"999-0\"")]);
        assert_eq!(gone.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            header_of(&gone, "Content-Length"),
            Some("0"),
            "a 412 has no body to argue with"
        );
        assert_eq!(
            header_of(&gone, "ETag"),
            Some(ours.as_str()),
            "and it says what is actually here"
        );

        // Even a strong request tag with the same opaque value cannot match a weak validator.
        let strong = ours.strip_prefix("W/").expect("metadata validator is weak");
        assert_eq!(
            ask(&[("if-match", strong)]).status,
            StatusCode::PRECONDITION_FAILED
        );

        // Ahead of freshness, not after it: the client that would have been told 304 still
        // learns its precondition failed.
        assert_eq!(
            ask(&[("if-match", "\"999-0\""), ("if-none-match", &ours)]).status,
            StatusCode::PRECONDITION_FAILED
        );

        let since = {
            let whole = header_for(&html, &meta, &request("/page.html", &headers(&[])), None);
            header_of(&whole, "Last-Modified")
                .expect("the whole-file answer carries Last-Modified")
                .to_string()
        };
        assert_eq!(
            ask(&[("if-unmodified-since", "Thu, 01 Jan 1970 00:00:00 GMT")]).status,
            StatusCode::PRECONDITION_FAILED,
            "the file has been modified since 1970"
        );
        assert_eq!(
            ask(&[("if-unmodified-since", &since)]).status,
            StatusCode::OK,
            "its own `Last-Modified` is not 'modified since'"
        );
        // `If-Match` is in charge when both are sent, so a failing `If-Unmodified-Since` under a
        // matching `If-Match` does not fail anything.
        assert_eq!(
            ask(&[
                ("if-match", "*"),
                ("if-unmodified-since", "Thu, 01 Jan 1970 00:00:00 GMT")
            ])
            .status,
            StatusCode::OK
        );
    }

    #[test]
    fn an_obsolete_two_digit_year_date_still_decides() {
        // A client holding a `Last-Modified` from before 2000 has to get its `304`; if the
        // two-digit-year formats are tried after the four-digit ones, chrono reads `26` as the year
        // 26 AD, calls that a match, and the client re-pulls the body forever.
        let at = parse_http_date("Wed, 23 Dec 2026 22:21:51 GMT").expect("imf-fixdate");
        assert_eq!(parse_http_date("Wed, 23 Dec 26 22:21:51 GMT"), Some(at));
        assert_eq!(
            parse_http_date("Wednesday, 23-Dec-26 22:21:51 GMT"),
            Some(at)
        );
        assert_eq!(
            parse_http_date("Wednesday, 23-Dec-2026 22:21:51 GMT"),
            Some(at)
        );
        assert_eq!(
            parse_http_date("Wed, 23 Dec 2026 22:21:51"),
            None,
            "no zone"
        );
    }

    #[test]
    fn a_name_that_is_not_valid_utf8_is_still_served() {
        let sandbox = Sandbox::new("non-utf8-name");
        let base = sandbox.dir.join("www");
        fs::create_dir_all(&base).expect("create base");
        // The request path is decoded to bytes, so `/%FF...` asks for the file whose name starts
        // with the byte 0xFF -- a name no UTF-8 string can spell.
        assert_eq!(decode_path("/%FFbad.html"), b"/\xffbad.html".to_vec());
        if let Err(e) = fs::write(base.join(OsStr::from_bytes(b"\xffbad.html")), "served") {
            // APFS refuses to hold a name that is not valid UTF-8 (`Illegal byte sequence`), so
            // this platform cannot produce the file at all; on Linux, where it can, the lookup
            // below is what runs.
            assert_eq!(e.raw_os_error(), Some(92), "unexpected failure: {e}");
            return;
        }
        let site = site_at(&base, true, &[]);
        let none = HeaderMap::new();
        // The listing links to it; the click has to arrive at the same file.
        assert!(
            matches!(
                site.decide("/x", &request("/%FFbad.html", &none)),
                Decision::Serve { .. }
            ),
            "the escaped name must reach the file it names"
        );
    }

    #[test]
    fn etag_format_and_freshness() {
        let meta = fixed_meta();
        assert_eq!(etag(&meta), "W/\"5-1700000000\"");
        let path = Path::new("/x/page.html");

        let star = headers(&[("if-none-match", "*")]);
        let resp = header_for(path, &meta, &request("/x/page.html", &star), None);
        assert_eq!(resp.status, StatusCode::NOT_MODIFIED);
        assert!(resp.headers.get("Content-Length").is_none());
        assert_eq!(header_of(&resp, "ETag"), Some("W/\"5-1700000000\""));
        for given in ["\"5-1700000000\"", "W/\"5-1700000000\""] {
            let headers = headers(&[("if-none-match", given)]);
            let resp = header_for(path, &meta, &request("/x/page.html", &headers), None);
            assert_eq!(resp.status, StatusCode::OK, "{given}");
        }
        for given in [
            "\"5-1699999999\"",
            "W/\"5-1699999999\"",
            "\"\"",
            "5-1700000000",
        ] {
            let headers = headers(&[("if-none-match", given)]);
            let resp = header_for(path, &meta, &request("/x/page.html", &headers), None);
            assert_eq!(resp.status, StatusCode::OK, "{given}");
        }

        // `Last-Modified` round-trips, so a client echoing it back gets a 304.
        let fresh = headers(&[("if-modified-since", &date_of(1_700_000_000))]);
        assert_eq!(
            header_for(path, &meta, &request("/x/page.html", &fresh), None).status,
            StatusCode::NOT_MODIFIED
        );
        let newer = headers(&[("if-modified-since", &date_of(1_700_000_042))]);
        assert_eq!(
            header_for(path, &meta, &request("/x/page.html", &newer), None).status,
            StatusCode::NOT_MODIFIED
        );
        let stale = headers(&[("if-modified-since", &date_of(1_699_999_999))]);
        assert_eq!(
            header_for(path, &meta, &request("/x/page.html", &stale), None).status,
            StatusCode::OK
        );
        // Unparseable dates are ignored rather than answered with a 304.
        for value in ["nonsense", "0", "Wed, 32 Dec 2026 99:99:99 GMT"] {
            let headers = headers(&[("if-modified-since", value)]);
            assert_eq!(
                header_for(path, &meta, &request("/x/page.html", &headers), None).status,
                StatusCode::OK,
                "{value}"
            );
        }
        // The obsolete RFC 850 and two-digit-year forms are understood, and a numeric offset is
        // applied rather than ignored.
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-1994 08:49:37 GMT"),
            Some(784111777)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784111777)
        );
        assert_eq!(
            parse_http_date("Sun, 06-Nov-94 08:49:37 GMT"),
            Some(784111777)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 10:49:37 +0200"),
            Some(784111777)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 03:49:37 -0500"),
            Some(784111777)
        );
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 EST"), None);
        assert_eq!(parse_http_date("Sun Nov  6 08:49:37 1994"), None);

        // A stale `ETag` outranks a fresh `If-Modified-Since`.
        let both = headers(&[
            ("if-none-match", "\"5-1600000000\""),
            ("if-modified-since", &date_of(1_700_000_000)),
        ]);
        assert_eq!(
            header_for(path, &meta, &request("/x/page.html", &both), None).status,
            StatusCode::OK
        );
    }

    #[test]
    fn ranges_are_parsed_or_refused() {
        let meta = FileMeta {
            len: 1000,
            mtime: UNIX_EPOCH,
            is_dir: false,
        };
        let outcome = |spec: &str| {
            let headers = headers(&[("range", spec)]);
            range_for(&meta, &request("/f", &headers))
        };
        let partial = |start: u64, end: u64| RangeOutcome::Partial(Range { start, end });

        assert_eq!(outcome("bytes=0-49"), partial(0, 49));
        assert_eq!(outcome("bytes=950-"), partial(950, 999));
        assert_eq!(outcome("bytes=-50"), partial(950, 999));
        assert_eq!(outcome("bytes=0-"), partial(0, 999));
        assert_eq!(outcome("bytes=100-2000"), partial(100, 999));
        assert_eq!(outcome("bytes=999-999"), partial(999, 999));
        assert_eq!(outcome("BYTES=0-9"), partial(0, 9));
        assert_eq!(outcome(" bytes=0-9 "), partial(0, 9));
        assert_eq!(outcome("bytes = 0-9"), partial(0, 9));
        assert_eq!(outcome("bytes=1000-"), RangeOutcome::Unsatisfiable);
        assert_eq!(outcome("bytes=2000-3000"), RangeOutcome::Unsatisfiable);
        assert_eq!(outcome("bytes=-0"), RangeOutcome::Unsatisfiable);
        // Several satisfiable ranges are one multipart body, in the order the client listed them.
        assert_eq!(
            outcome("bytes=0-1,4-5"),
            RangeOutcome::Multiple(vec![Range { start: 0, end: 1 }, Range { start: 4, end: 5 },])
        );
        // Overlaps are the client's business, not ours to second-guess.
        assert_eq!(
            outcome("bytes=0-9,5-14"),
            RangeOutcome::Multiple(vec![
                Range { start: 0, end: 9 },
                Range { start: 5, end: 14 },
            ])
        );
        // The list is capped: past 512 instances the header is ignored and the whole file goes out,
        // which is RFC 9110 14.2's answer to "a set of many small ranges" and nginx's `max_ranges`.
        // Uncapped, a few KiB of header buys megabytes of multipart framing and one read per part.
        let at_the_cap = format!("bytes={}", "0-0,".repeat(511) + "0-1");
        let mut at_the_cap_wanted = vec![Range { start: 0, end: 0 }; 511];
        at_the_cap_wanted.push(Range { start: 0, end: 1 });
        assert_eq!(
            outcome(&at_the_cap),
            RangeOutcome::Multiple(at_the_cap_wanted)
        );
        assert_eq!(
            outcome(&format!("bytes={}", "0-0,".repeat(512) + "0-1")),
            RangeOutcome::Full,
            "one instance past the cap and the header is not acted on at all"
        );
        // An item past the end is dropped and the rest still goes out; a list where nothing is
        // left is the 416.
        assert_eq!(outcome("bytes=0-1,2000-3000"), partial(0, 1));
        assert_eq!(
            outcome("bytes=2000-3000,4000-5000"),
            RangeOutcome::Unsatisfiable
        );
        // One item that is not a range at all makes the whole header meaningless.
        assert_eq!(outcome("bytes=0-1,abc"), RangeOutcome::Full);
        // Ignored forms: the whole file goes out as 200.
        for spec in [
            "items=0-9",
            "bytes=5-2",
            "bytes=abc",
            "bytes=",
            "bytes=-",
            "bytes",
            "bytes=0-9x",
            "bytes=x-",
            "bytes=--",
        ] {
            assert_eq!(outcome(spec), RangeOutcome::Full, "{spec}");
        }
        assert_eq!(
            range_for(&meta, &request("/f", &HeaderMap::new())),
            RangeOutcome::Full
        );

        // Nothing can be cut out of an empty file.
        let empty = FileMeta {
            len: 0,
            mtime: UNIX_EPOCH,
            is_dir: false,
        };
        let headers = headers(&[("range", "bytes=0-")]);
        assert_eq!(
            range_for(&empty, &request("/f", &headers)),
            RangeOutcome::Unsatisfiable
        );
    }

    /// A link to a target that is gone is the only visible sign that a deploy left a dead link in
    /// the doc root, so the listing has to show it; hiding it makes the breakage invisible until
    /// someone wonders where the file went.
    #[test]
    fn a_dangling_symlink_is_listed_not_hidden() {
        use std::os::unix::fs::symlink;
        let sandbox = Sandbox::new("dangling");
        sandbox.write("real.txt", "x");
        symlink("gone.txt", sandbox.dir.join("broken.txt")).expect("symlink");

        let dir = fs::File::open(&sandbox.dir).expect("open directory");
        let listing =
            String::from_utf8(render_autoindex(dir, "/f/").expect("list")).expect("utf-8 listing");
        assert!(
            listing.contains("broken.txt"),
            "the dead link is listed: {listing}"
        );
        assert!(listing.contains("real.txt"), "and so is the file beside it");
    }

    #[test]
    fn autoindex_escapes_and_sorts() {
        let sandbox = Sandbox::new("listing");
        sandbox.write("beta.txt", "12345");
        sandbox.write("<script>.html", "x");
        fs::create_dir_all(sandbox.dir.join("sub dir")).expect("create directory");

        let dir = fs::File::open(&sandbox.dir).expect("open directory");
        let listing = String::from_utf8(render_autoindex(dir, "/files/").expect("list"))
            .expect("utf-8 listing");
        assert!(listing.contains("Index of /files/"));
        assert!(listing.contains("&lt;script&gt;.html"));
        assert!(!listing.contains("<script>"));
        assert!(listing.contains("<a href=\"sub%20dir/\" title=\"sub%20dir/\">sub dir/</a>"));
        assert!(listing.contains("<a href=\"../\">../</a>"));
        // Sorted by name, and the escaping keeps the row order check meaningful.
        let script_at = listing.find("script&gt;").expect("script row");
        let beta_at = listing.find("beta.txt").expect("beta row");
        let sub_at = listing.find("sub dir/").expect("sub row");
        assert!(script_at < beta_at && beta_at < sub_at, "{listing}");
        // The size column is right-aligned; a directory row has no size to show.
        let beta_row = listing
            .lines()
            .find(|line| line.contains("beta.txt"))
            .expect("beta row");
        assert!(beta_row.ends_with(&format!("{:>14}", 5u64)), "{beta_row}");
        let sub_row = listing
            .lines()
            .find(|line| line.contains("sub dir/"))
            .expect("sub row");
        assert!(sub_row.ends_with(&format!("{:>14}", "-")), "{sub_row}");

        // At the site root there is nothing above to link to.
        let dir = fs::File::open(&sandbox.dir).expect("open directory");
        let root =
            String::from_utf8(render_autoindex(dir, "/").expect("list")).expect("utf-8 listing");
        assert!(!root.contains("<a href=\"../\">../</a>"));

        // Names that would break the link or the markup are encoded.
        sandbox.write("a&b c?q#d", "x");
        sandbox.write("100%.txt", "x");
        let dir = fs::File::open(&sandbox.dir).expect("open directory");
        let listing =
            String::from_utf8(render_autoindex(dir, "/f/").expect("list")).expect("utf-8");
        assert!(listing.contains("a%26b%20c%3Fq%23d"));
        assert!(listing.contains("100%25.txt"));
    }

    #[test]
    fn autoindex_uses_open_directory_after_path_replacement() {
        use std::os::unix::fs::symlink;

        let sandbox = Sandbox::new("listing-replaced");
        fs::create_dir(sandbox.dir.join("listed")).unwrap();
        fs::write(sandbox.dir.join("listed/original.txt"), b"original").unwrap();
        fs::create_dir(sandbox.dir.join("outside")).unwrap();
        fs::write(sandbox.dir.join("outside/replacement.txt"), b"replacement").unwrap();
        symlink("../outside", sandbox.dir.join("listed/link")).unwrap();
        let site = site_at(&sandbox.dir, true, &[]);
        let dir = site.open_beneath(&sandbox.dir.join("listed")).unwrap();
        fs::rename(sandbox.dir.join("listed"), sandbox.dir.join("moved")).unwrap();
        symlink("outside", sandbox.dir.join("listed")).unwrap();

        let listing = String::from_utf8(render_autoindex(dir, "/listed/").unwrap()).unwrap();
        assert!(listing.contains("original.txt"), "{listing}");
        assert!(!listing.contains("replacement.txt"), "{listing}");
        assert!(
            listing.contains("<a href=\"link\" title=\"link\">link</a>"),
            "{listing}"
        );
        assert!(!listing.contains("<a href=\"link/\""), "{listing}");
        assert!(!listing.contains("<a href=\".\""), "{listing}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn autoindex_links_invalid_utf8_filename() {
        use std::os::unix::ffi::OsStrExt;

        let sandbox = Sandbox::new("listing-bytes");
        fs::write(
            sandbox.dir.join(OsStr::from_bytes(b"bad\xffname.txt")),
            b"x",
        )
        .unwrap();
        let dir = fs::File::open(&sandbox.dir).unwrap();
        let listing = String::from_utf8(render_autoindex(dir, "/").unwrap()).unwrap();
        assert!(listing.contains("href=\"bad%FFname.txt\""), "{listing}");
        assert!(listing.contains("bad\u{fffd}name.txt"), "{listing}");
    }

    /// 没落上的解析不进缓存,所以部署新建的文件下一个请求就看得见。
    #[test]
    fn a_file_created_after_a_miss_is_served_at_once() {
        let sandbox = Sandbox::new("resolve-miss");
        let site = site_at(&sandbox.dir, false, &["index.html"]);
        let none = HeaderMap::new();
        assert!(matches!(
            site.decide("/x", &request("/fresh.txt", &none)),
            Decision::NotFound
        ));
        sandbox.write("fresh.txt", "hello");
        assert!(matches!(
            site.decide("/x", &request("/fresh.txt", &none)),
            Decision::Serve { .. }
        ));
    }

    /// 压缩门槛要跟压缩器自己那一份一模一样:它压的东西 orbweb 没标 `Vary`,或者 orbweb 标了
    /// `Vary` 而它压根不压,缓存都会把一种字节发给要另一种的人。
    #[test]
    fn compressible_matches_the_compressor_s_own_gate() {
        // 类型在名单上,长度过线
        assert!(compressible("text/html", 20));
        assert!(compressible("text/html; charset=utf-8", 4096));
        assert!(compressible("application/json", 20));
        assert!(compressible("font/woff", 20));
        assert!(compressible("image/svg+xml", 20));
        assert!(compressible("binary/octet-stream", 20));
        // 太短:gzip 的头与尾比省下来的还多
        assert!(!compressible("text/html", 19));
        // 名单外
        assert!(!compressible("image/png", 4096));
        assert!(!compressible("", 4096));
        // 名字里带 zip 就当它已经是压好的
        assert!(!compressible("application/zip", 4096));
        assert!(!compressible("text/html+zip", 4096));
    }

    /// 替身名跟着编码走:gzip 是 `.gz`、brotli 是 `.br`、zstd 是 `.zst`。没有替身约定的编码
    /// (`dcb`/`dcz`,orbweb 对它们也没有编码器)不给名字,答案就是配置点名的那个文件。
    #[test]
    fn a_sidecar_name_follows_the_coding_it_carries() {
        let page = Path::new("/srv/page.html");
        assert_eq!(
            sidecar(page, "gzip").unwrap(),
            Path::new("/srv/page.html.gz")
        );
        assert_eq!(sidecar(page, "br").unwrap(), Path::new("/srv/page.html.br"));
        assert_eq!(
            sidecar(page, "zstd").unwrap(),
            Path::new("/srv/page.html.zst")
        );
        assert_eq!(sidecar(page, "dcb"), None);
        assert_eq!(sidecar(page, "identity"), None);
    }

    /// 替身文件带的是自己的大小与 mtime(那才是真发出去的字节),类型得说它代表的那个文件。
    /// 而同一个 `.gz` 被人直接下载时,它自己就是那个文件 —— 两次排版不能共用表里一行。
    #[test]
    fn a_sidecar_is_described_by_the_file_it_stands_for() {
        let sandbox = Sandbox::new("sidecar-template");
        let site = site_at(&sandbox.dir, false, &["index.html"]);
        let none = HeaderMap::new();

        let html = sandbox.write("page.html", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let gz = sandbox.write(
            "page.html.gz",
            "not really gzipped, just the bytes beside it",
        );
        assert_eq!(sidecar(&html, "gzip").as_deref(), Some(gz.as_path()));

        let gz_meta = meta_of(&gz);
        let as_html = site.header_template_as(&gz, &html, &gz_meta);
        assert_eq!(&*as_html.content_type, "text/html");
        assert_eq!(as_html.length, gz_meta.len.to_string());
        // 校验符来自 sidecar:发出去的就是这些字节
        let resp = header_for(
            &html,
            &gz_meta,
            &request("/page.html", &none),
            Some(&as_html),
        );
        assert_eq!(header_of(&resp, "ETag"), Some(etag(&gz_meta).as_str()));
        assert_eq!(
            header_of(&resp, "Content-Length"),
            Some(gz_meta.len.to_string().as_str())
        );

        // 直接下载 `/page.html.gz`:同一个键的另一半换了,类型也就不能是上一份的
        let as_self = site.header_template_as(&gz, &gz, &gz_meta);
        assert_eq!(&*as_self.content_type, "application/gzip");
        assert_ne!(&*as_html.content_type, &*as_self.content_type);
    }

    /// 排好的版对不上文件就必须重排:校验符不能来自上一次排版。
    #[test]
    fn a_rewritten_file_gets_new_validators_within_the_window() {
        let sandbox = Sandbox::new("header-template");
        let site = site_at(&sandbox.dir, false, &["index.html"]);
        let none = HeaderMap::new();

        let path = sandbox.write("page.html", "one");
        let first = meta_of(&path);
        let stale = site.header_template_as(&path, &path, &first);
        let resp = header_for(&path, &first, &request("/page.html", &none), Some(&stale));
        assert_eq!(header_of(&resp, "ETag"), Some(etag(&first).as_str()));
        assert_eq!(header_of(&resp, "Content-Length"), Some("3"));

        sandbox.write("page.html", "much longer body");
        let second = meta_of(&path);
        assert_ne!(second, first);
        let resp = header_for(&path, &second, &request("/page.html", &none), Some(&stale));
        assert_eq!(header_of(&resp, "ETag"), Some(etag(&second).as_str()));
        assert_eq!(header_of(&resp, "Content-Length"), Some("16"));

        // 而文件没变时,拿到的就是表里那份排版,没有重新格式化
        let fresh = site.header_template_as(&path, &path, &second);
        assert_eq!(fresh.etag, etag(&second));
        assert_eq!(fresh.length, "16");
        assert!(std::ptr::eq(
            &*fresh,
            &*site.header_template_as(&path, &path, &second)
        ));
    }

    /// 缓存的那一秒属于「这个路径是哪类东西」:软链接换向之后,旧的决定最多再用一秒。
    #[cfg(unix)]
    #[test]
    fn a_repointed_symlink_waits_out_the_window() {
        use std::os::unix::fs::symlink;

        let sandbox = Sandbox::new("resolve-symlink");
        sandbox.write("release-1/index.html", "one");
        sandbox.write("release-2/readme", "two"); // 新目标没有 index
        symlink(sandbox.dir.join("release-1"), sandbox.dir.join("current")).expect("symlink");

        let site = site_at(&sandbox.dir, true, &["index.html"]);
        let none = HeaderMap::new();
        assert!(matches!(
            site.decide("/x", &request("/current/", &none)),
            Decision::Serve { .. }
        ));

        std::fs::remove_file(sandbox.dir.join("current")).expect("remove link");
        symlink(sandbox.dir.join("release-2"), sandbox.dir.join("current")).expect("symlink");
        // 还在窗口里:沿用「这里有 index」那个决定,而不是重新看一眼目录
        assert!(matches!(
            site.decide("/x", &request("/current/", &none)),
            Decision::Serve { .. }
        ));

        // 让这一条过期(等一秒太慢,直接把它写旧),然后就是新的决定了
        {
            let mut table = site
                .resolve_cache
                .entries
                .get()
                .expect("cached")
                .write()
                .unwrap();
            // The canonical root is part of the key so switching the configured root misses.
            let mut key = sandbox
                .dir
                .canonicalize()
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec();
            key.push(0);
            key.extend_from_slice(b"/current/");
            let entry = table.get_mut(&key).expect("one entry");
            entry.1 = Instant::now() - CACHE_TTL;
        }
        assert!(matches!(
            site.decide("/x", &request("/current/", &none)),
            Decision::Autoindex { .. }
        ));
    }
}
