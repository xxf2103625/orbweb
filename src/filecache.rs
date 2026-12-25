//! 「小热文件的整份字节」缓存:静态路径上省掉 `open` + `fstat` + `read` + `close`。
//!
//! 静态那一格每请求 23.25 µs,其中 5.05 µs 就是那四个系统调用(TODO 6.15)。`staticfile` 已经把
//! 路径解析与响应头排版各缓存 1 秒,但每个请求仍然自己 `open` 一次、从那个描述符上 `fstat` 一次
//! —— 那是有意的:校验符永远来自这一次请求。这张表把同一个取舍往前推一步:**窗口之内一个系统
//! 调用都不做**,代价是文件在窗口里被就地改写时,发出去的字节与校验符一起最多旧一个窗口。
//!
//! nginx 的同类是 `open_file_cache`:它存描述符与 stat,默认有效期 60 秒,而且不写指令就完全没有
//! 这张表。这里也一样 —— `server.file_cache` 不写就没有,窗口取 1 秒,与 `staticfile` 另外两张表
//! 同一个常数。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::staticfile::FileMeta;

/// 窗口长度:与路径解析、响应头排版那两张表一致(`staticfile::CACHE_TTL`),三张表说的是同一个
/// 「最多旧多久」。
const TTL: Duration = Duration::from_secs(1);

/// 一条最多记多少条。字节预算本来就该挡住它,但一个条目除了字节还有簿记,而几千个 1 字节的
/// 图标能把「预算之内」变成十几兆的额外开销,所以条数也有一道。
const MAX_ENTRIES: usize = 4096;

struct Entry {
    bytes: Bytes,
    meta: FileMeta,
    at: Instant,
}

#[derive(Default)]
struct Table {
    entries: HashMap<Vec<u8>, Entry>,
    /// 表里那些字节一共占多少,插入与淘汰时在写锁里维护。
    held: usize,
}

/// 一张「文件路径 → 整份小文件」的表。
///
/// 读多写少(一秒里同一个文件通常只读一次),所以 `RwLock`:命中的一方只克隆一个 `Bytes`
/// (引用计数),不拷字节。
pub struct FileCache {
    table: RwLock<Table>,
    max_bytes: usize,
    ttl: Duration,
}

impl FileCache {
    pub fn new(max_bytes: usize) -> Self {
        Self::with_ttl(max_bytes, TTL)
    }

    /// 同一个表,窗口另给 —— 单测要在一秒之内把过期走出来。
    pub fn with_ttl(max_bytes: usize, ttl: Duration) -> Self {
        FileCache {
            table: RwLock::new(Table::default()),
            max_bytes,
            ttl,
        }
    }

    /// 命中就把字节与它被读出来时的元信息一起交出去:调用方拿它们同时排响应头与切区间,
    /// 所以「校验符说的是哪份字节」这件事不会自己跟自己不一致。
    pub fn get(&self, path: &Path) -> Option<(Bytes, FileMeta)> {
        let table = self.table.read().ok()?;
        let entry = table.entries.get(&key(path))?;
        if entry.at.elapsed() >= self.ttl {
            return None;
        }
        Some((entry.bytes.clone(), entry.meta))
    }

    /// 记住一份整文件。装不进预算就先扔过期的,还装不下就整表重开 —— 与 `staticfile::TtlTable`
    /// 同一句话:宁可重读一遍,也不让这张表无界地长。
    ///
    /// 调用方只递「一次就读完的整份文件」(比一个读块大的那些根本不走这里),所以这里不再设
    /// 单条上限,免得两个文件里各写一个必须相等的常数。
    pub fn put(&self, path: &Path, bytes: Bytes, meta: FileMeta) {
        let size = bytes.len();
        if size > self.max_bytes {
            return;
        }
        let Ok(mut table) = self.table.write() else {
            return;
        };
        let key = key(path);
        if table.entries.len() >= MAX_ENTRIES || table.held + size > self.max_bytes {
            let ttl = self.ttl;
            let mut kept = 0;
            table.entries.retain(|_, entry| {
                let fresh = entry.at.elapsed() < ttl;
                if fresh {
                    kept += entry.bytes.len();
                }
                fresh
            });
            table.held = kept;
            // Still no room with everything expired thrown out: the table restarts. Same sentence
            // as `staticfile::TtlTable` -- redoing the reads beats growing without bound.
            if table.held + size > self.max_bytes || table.entries.len() >= MAX_ENTRIES {
                table.entries.clear();
                table.held = 0;
            }
        }
        if let Some(old) = table.entries.insert(
            key,
            Entry {
                bytes,
                meta,
                at: Instant::now(),
            },
        ) {
            table.held -= old.bytes.len();
        }
        table.held += size;
    }

    /// 表里现在记了多少字节(与 `server.file_cache` 那个上限一起,是 reload 日志里那一行)。
    pub fn held(&self) -> usize {
        self.table
            .read()
            .map(|table| table.held)
            .unwrap_or_default()
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

fn key(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;

    path.as_os_str().as_bytes().to_vec()
}

static GLOBAL: OnceLock<FileCache> = OnceLock::new();

/// 建起进程唯一的那张表(`server.file_cache` 的字节数);`0` 与没写一样,返回 `None`。
///
/// 与响应缓存(`cache::global`)同一个形状:它是一次性的进程级分配,所以 `--upgrade` 级。
pub fn global(max_bytes: usize) -> Option<&'static FileCache> {
    if max_bytes == 0 {
        return None;
    }
    Some(GLOBAL.get_or_init(|| FileCache::new(max_bytes)))
}

/// 已经建好的那张表;没开就是 `None`,静态路径上就一个原子读。
pub fn handle() -> Option<&'static FileCache> {
    GLOBAL.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;

    fn meta(len: u64) -> FileMeta {
        FileMeta {
            len,
            mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            is_dir: false,
        }
    }

    fn path(name: &str) -> PathBuf {
        PathBuf::from(format!("/srv/{name}"))
    }

    #[test]
    fn a_hit_returns_the_bytes_and_the_metadata_that_came_with_them() {
        let cache = FileCache::new(1024);
        cache.put(&path("a.txt"), Bytes::from_static(b"hello"), meta(5));
        let (bytes, got) = cache.get(&path("a.txt")).expect("the entry is there");
        assert_eq!(bytes, Bytes::from_static(b"hello"));
        assert_eq!(got, meta(5));
        assert_eq!(cache.held(), 5);
    }

    #[test]
    fn a_file_written_after_the_window_is_a_miss() {
        // The window is the whole trade this cache makes, so the test is that the window exists
        // and that it is short: past it the next request reads the file again.
        let cache = FileCache::with_ttl(1024, Duration::from_millis(20));
        cache.put(&path("a.txt"), Bytes::from_static(b"old"), meta(3));
        assert!(cache.get(&path("a.txt")).is_some());
        std::thread::sleep(Duration::from_millis(40));
        assert!(cache.get(&path("a.txt")).is_none());
    }

    #[test]
    fn the_budget_evicts_the_expired_before_it_throws_the_table_away() {
        let cache = FileCache::with_ttl(16, Duration::from_millis(20));
        cache.put(&path("old.txt"), Bytes::from(vec![b'x'; 12]), meta(12));
        std::thread::sleep(Duration::from_millis(40));
        cache.put(&path("new.txt"), Bytes::from(vec![b'y'; 12]), meta(12));
        assert_eq!(cache.held(), 12, "the expired entry paid for the new one");
        assert!(cache.get(&path("new.txt")).is_some());
    }

    #[test]
    fn nothing_in_the_window_gives_the_budget_back_so_the_table_restarts() {
        let cache = FileCache::new(16);
        cache.put(&path("a.txt"), Bytes::from(vec![b'a'; 8]), meta(8));
        cache.put(&path("b.txt"), Bytes::from(vec![b'b'; 8]), meta(8));
        // Full and nothing has aged out: the third file restarts the table rather than growing it.
        cache.put(&path("c.txt"), Bytes::from(vec![b'c'; 8]), meta(8));
        assert_eq!(cache.held(), 8);
        assert!(cache.get(&path("c.txt")).is_some());
        assert!(cache.get(&path("a.txt")).is_none());
    }

    #[test]
    fn one_file_bigger_than_the_whole_budget_is_never_offered() {
        let cache = FileCache::new(4);
        cache.put(&path("big.txt"), Bytes::from(vec![b'x'; 8]), meta(8));
        assert!(cache.get(&path("big.txt")).is_none());
        assert_eq!(cache.held(), 0);
    }

    #[test]
    fn rewriting_an_entry_does_not_double_count_its_bytes() {
        let cache = FileCache::new(16);
        cache.put(&path("a.txt"), Bytes::from(vec![b'a'; 8]), meta(8));
        cache.put(&path("a.txt"), Bytes::from(vec![b'b'; 6]), meta(6));
        assert_eq!(cache.held(), 6);
        assert_eq!(
            cache.get(&path("a.txt")).unwrap().0,
            Bytes::from(vec![b'b'; 6])
        );
    }

    #[test]
    fn a_name_that_is_not_valid_utf8_is_still_a_key() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let cache = FileCache::new(64);
        let odd = PathBuf::from(OsStr::from_bytes(b"/srv/\xff.txt"));
        cache.put(&odd, Bytes::from_static(b"odd"), meta(3));
        assert_eq!(cache.get(&odd).unwrap().0, Bytes::from_static(b"odd"));
    }
}
