//! Disk-backed response store: the memory store's index, with bodies in files.
//!
//! [`DiskCache`] holds exactly what [`super::MemoryCache`] holds in its entry map -- key, serialized
//! meta, the unhashed URL a purge searches, the LRU clock -- and writes the body to a file instead
//! of to a `Bytes`. That is the whole design: the index stays in memory because it is what every
//! request has to consult (a lookup that starts with an `open()` is a lookup that pays for a
//! syscall before it knows whether the entry is even fresh), and the bodies, which are the bulk of
//! the bytes, live where they survive a restart and where the process's own budget is not the only
//! ceiling.
//!
//! Consequences worth knowing:
//!
//! - `server.cache.max_bytes` becomes a *disk* budget. The index itself (meta plus URL text, a few
//!   kilobytes per entry) is extra, and it is not counted: 10 000 stored responses cost roughly a
//!   few megabytes of RAM on top of the files.
//! - A restart comes back warm: [`DiskCache::open`] reads the tree, rebuilds the index from the
//!   frames, and drops what it cannot parse.
//! - Nothing is fsynced. A power loss can lose the last few responses written, or leave one whose
//!   bytes are stale; it cannot serve a half-written body, because a file appears in its final place
//!   only through a rename and a lookup refuses any file whose size disagrees with the index.

use std::any::Any;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use bytes::Bytes;
use pingora::cache::key::CacheKey;
use pingora::cache::storage::{
    HandleHit, HandleMiss, HitHandler, MissFinishType, MissHandler, PurgeOutcome, PurgeTarget,
    PurgeType,
};
use pingora::cache::trace::SpanHandle;
use pingora::cache::{CacheMeta, Storage};
use pingora::prelude::{Error, ErrorType, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{MapKey, MemoryCache, Store, map_key};

/// Magic at the front of every stored file, so a file that wandered into the directory is dropped
/// rather than parsed as a meta.
const MAGIC: &[u8; 4] = b"OWC2";

/// `magic | u32 url | u32 tag | u32 internal | u32 header`, big-endian lengths, then the four
/// sections and then the body. Fixed size so the body offset is one addition.
const FRAME: usize = 4 + 4 * 4;

/// The 256 shard directories, so no single directory holds every object.
const SHARDS: u8 = u8::MAX;

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// FNV-1a over the user tag, only to keep the file name short and filesystem-safe: the tag itself
/// is in the frame, and the index is keyed by the exact `(primary_bin, user_tag)` pair, so a
/// collision here can only ever cost a stored response, never hand one client another's body.
fn tag_hash(tag: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in tag {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The frame around one stored response, up to and including the header section: everything that
/// has to be on disk before a body byte is written, and everything a rebuild has to read.
fn frame(url: &str, tag: &str, meta: &(Vec<u8>, Vec<u8>)) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME + url.len() + tag.len() + meta.0.len() + meta.1.len());
    out.extend_from_slice(MAGIC);
    for len in [url.len(), tag.len(), meta.0.len(), meta.1.len()] {
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(url.as_bytes());
    out.extend_from_slice(tag.as_bytes());
    out.extend_from_slice(&meta.0);
    out.extend_from_slice(&meta.1);
    out
}

/// One stored file, read back: what the frame says plus how big the body inside it is.
struct Frame {
    url: String,
    tag: String,
    meta: (Vec<u8>, Vec<u8>),
    body: usize,
    /// Modification time in microseconds, which is what orders a rebuilt index the way the LRU
    /// index ordered it before the restart.
    mtime: u64,
}

/// Read and parse one stored file's *frame*, and nothing else: the body's length comes from the
/// file size, so rebuilding the index reads a few kilobytes per entry rather than every stored
/// body. `None` means "this is not a stored response, or not a whole one": the caller deletes the
/// file, which is also the repair for a crash between `write` and `rename` of an earlier version.
fn read_frame(path: &Path) -> Option<Frame> {
    let mut file = fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len() as usize;
    if size < FRAME {
        return None;
    }
    let mut head = [0u8; FRAME];
    file.read_exact(&mut head).ok()?;
    if &head[..4] != MAGIC {
        return None;
    }
    let mut lens = [0usize; 4];
    for (i, len) in lens.iter_mut().enumerate() {
        *len = u32::from_be_bytes(head[4 + i * 4..8 + i * 4].try_into().ok()?) as usize;
    }
    let (url_len, tag_len, internal_len, header_len) = (lens[0], lens[1], lens[2], lens[3]);
    let need = FRAME + url_len + tag_len + internal_len + header_len;
    if size < need {
        return None;
    }
    let mut sections = vec![0u8; need - FRAME];
    file.read_exact(&mut sections).ok()?;
    let mut at = 0;
    let url = String::from_utf8(sections[at..at + url_len].to_vec()).ok()?;
    at += url_len;
    let tag = String::from_utf8(sections[at..at + tag_len].to_vec()).ok()?;
    at += tag_len;
    let internal = sections[at..at + internal_len].to_vec();
    at += internal_len;
    let header = sections[at..at + header_len].to_vec();
    let mtime = file
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    Some(Frame {
        url,
        tag,
        meta: (internal, header),
        body: size - need,
        mtime,
    })
}

/// Response bodies on disk, indexed in memory.
pub struct DiskCache {
    /// The index. Its entries carry no body (`Bytes::new()`), and their `bytes` is the size of the
    /// file, so `bytes_held` is the bytes on disk and the budget is enforced against those.
    index: MemoryCache,
    root: PathBuf,
}

/// Every writer of a temporary file numbers it with this, so no two writes -- two misses, two
/// revalidations, or one of each -- can ever name the same file. `DiskCache::open` sweeps `tmp/` at
/// startup, so a number that outlives its process costs nothing.
fn next_tmp_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

struct TempGuard(PathBuf);

impl TempGuard {
    fn into_path(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

async fn create_temp(path: PathBuf) -> Result<(TempGuard, tokio::fs::File)> {
    // The guard is created inside the blocking job. If the caller is cancelled before open
    // finishes, dropping the job's result still removes the newly-created file.
    let (guard, file) = tokio::task::spawn_blocking(move || {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok::<_, std::io::Error>((TempGuard(path), file))
    })
    .await
    .map_err(|e| Error::because(ErrorType::InternalError, "cache create task failed", e))?
    .map_err(|e| Error::because(ErrorType::InternalError, "cannot create cache file", e))?;
    Ok((guard, tokio::fs::File::from_std(file)))
}

impl DiskCache {
    /// Open (creating if missing) the directory `server.cache.dir` names and rebuild the index from
    /// whatever is already in it.
    pub fn open(
        root: &Path,
        budget: usize,
        max_object: usize,
    ) -> std::result::Result<Self, String> {
        let created = !root.exists();
        fs::create_dir_all(root).map_err(|e| {
            format!(
                "server.cache.dir {}: cannot create the cache directory: {e}",
                root.display()
            )
        })?;
        let metadata = fs::symlink_metadata(root)
            .map_err(|e| format!("cache directory {}: {e}", root.display()))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(format!(
                "cache directory {} must be a real directory",
                root.display()
            ));
        }
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot protect cache directory {}: {e}", root.display()))?;
        fs::create_dir_all(root.join("tmp")).map_err(|e| {
            format!(
                "server.cache.dir {}: cannot create the temporary directory: {e}",
                root.display()
            )
        })?;
        // A write that was in flight when the process died left its file here, and nothing will
        // ever rename it.
        if let Ok(entries) = fs::read_dir(root.join("tmp")) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(pid) = name
                    .to_str()
                    .and_then(|name| name.split('.').next())
                    .and_then(|pid| pid.parse::<libc::pid_t>().ok())
                    .filter(|pid| *pid > 0)
                else {
                    continue;
                };
                // An upgrading process may still be writing here. Only a definitely dead owner is
                // swept; unknown legacy names and PIDs we cannot inspect are left alone.
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                if !alive && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let cache = DiskCache {
            index: MemoryCache::new(budget, max_object),
            root: root.to_path_buf(),
        };
        let unreadable = cache.scan()?;
        log::info!(
            "cache: {} stored responses ({} of {} bytes) read from {}{}{}",
            cache.entry_count(),
            cache.bytes_held(),
            cache.budget(),
            root.display(),
            if created { ", directory created" } else { "" },
            // How much of the directory had to be thrown away is the interesting half of a rebuild:
            // it is how an operator can tell a warm start from a cold one.
            if unreadable == 0 {
                String::new()
            } else {
                format!(", {unreadable} unreadable files dropped")
            }
        );
        Ok(cache)
    }

    /// Read every shard directory and put what parses back into the index, oldest file first so the
    /// rebuilt LRU order matches the one the files were written in. Returns how many files could not
    /// be read at all; those are deleted, which is also the repair for a crash mid-write. A warm
    /// directory of tens of thousands of objects costs one small read per object here, which is what
    /// keeps a restart's cold window short.
    fn scan(&self) -> std::result::Result<usize, String> {
        let mut found: Vec<Frame> = Vec::new();
        let mut unreadable = 0;
        for shard in 0..=SHARDS {
            let dir = self.root.join(format!("{shard:02x}"));
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                match read_frame(&path) {
                    Some(frame) => found.push(frame),
                    None => {
                        log::debug!("dropping unreadable cache file {}", path.display());
                        let _ = fs::remove_file(&path);
                        unreadable += 1;
                    }
                }
            }
        }
        // Inserting in mtime order is what gives the rebuilt index its LRU order: `put_with` stamps
        // each entry with the next tick, so the first inserted is the first evicted.
        found.sort_by_key(|frame| frame.mtime);
        for frame in found {
            // The meta is deserialized here for two reasons: a file whose meta pingora cannot read is
            // not an entry, and its `Content-Length` is the only statement in the file about how
            // long the body should be. The frame records the four section lengths exactly, so a body
            // that lost bytes says "500" while the file holds 300 -- and serving that would send a
            // `Content-Length` the body cannot fill. The index keeps the serialized halves, not the
            // deserialized value.
            let key = map_key(&CacheKey::new(
                frame.url.clone().into_bytes(),
                frame.tag.clone(),
            ));
            let meta = match CacheMeta::deserialize(&frame.meta.0, &frame.meta.1) {
                Ok(meta) => meta,
                Err(e) => {
                    // 坏文件本来就要丢掉,而 scan 末尾已经汇总了「丢了多少个」;每文件一条 error 会
                    // 把一个坏目录刷成洪流,所以按消息种类开窗,级别不动。
                    let line = format!("cannot read stored cache meta: {e}");
                    if let Some(note) = pingora::utils::log_window::note("cache:meta-read") {
                        log::error!("{line}{note}");
                    }
                    self.drop_file(&key);
                    unreadable += 1;
                    continue;
                }
            };
            if let Some(claimed) = meta
                .response_header()
                .headers
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                && claimed != frame.body as u64
            {
                // 同上:一条坏文件一行,按消息种类开窗,级别不动。
                let line = format!(
                    "dropping cached {}: `Content-Length` says {claimed} bytes, the file holds {}",
                    self.path_of(&key).display(),
                    frame.body
                );
                if let Some(note) = pingora::utils::log_window::note("cache:drop-frame") {
                    log::warn!("{line}{note}");
                }
                self.drop_file(&key);
                unreadable += 1;
                continue;
            }
            let stored = self.index.put_with(
                key.clone(),
                frame.url,
                frame.meta,
                Bytes::new(),
                FRAME + frame.tag.len() + frame.body,
                &mut |victim| self.drop_file(victim),
            );
            if stored == 0 {
                // It cannot fit the budget at all, and the file is already on disk: take it back.
                self.drop_file(&key);
            }
        }
        Ok(unreadable)
    }

    /// Where the body of `key` lives. Derived from the key, so nothing has to remember it.
    fn path_of(&self, key: &MapKey) -> PathBuf {
        let (primary, tag) = key;
        let name = hex(primary);
        self.root
            .join(&name[..2])
            .join(format!("{name}-{:016x}", tag_hash(tag.as_bytes())))
    }

    /// Forget `key` -- and usually unlink its file -- only while the index still holds the entry the
    /// caller is looking at. A re-admission renames a new file into place and replaces the index entry
    /// between the caller's `peek` and here, and a repair decided from the *old* entry would then
    /// forget the fresh entry and delete the fresh file: the good object disappears and the key is a
    /// miss until somebody fetches it again. `true` means the entry really was ours to drop.
    fn forget(&self, key: &MapKey, entry: &Arc<super::Entry>, unlink: bool) -> bool {
        let Ok(_publish) = self.index.publish_lock.lock() else {
            return false;
        };
        if !self.index.remove_if_same(key, entry) {
            return false;
        }
        if unlink {
            self.drop_file(key);
        }
        true
    }

    fn drop_file(&self, key: &MapKey) {
        let path = self.path_of(key);
        if let Err(e) = fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            // 磁盘故障必须看见,级别不动;但每次驱逐/失效都会再撞同一个删不掉的文件一次,所以按
            // 消息种类开窗:一分钟一条,计数挂在下一条上。
            let line = format!("cannot remove {}: {e}", path.display());
            if let Some(note) = pingora::utils::log_window::note("cache:file-remove") {
                log::warn!("{line}{note}");
            }
        }
    }

    /// The byte offset the body starts at inside the file for `entry`: the frame plus the four
    /// sections, all of which the index already knows the lengths of.
    fn body_off(entry: &Arc<super::Entry>, tag: &str) -> usize {
        FRAME + entry.primary.len() + tag.len() + entry.meta.0.len() + entry.meta.1.len()
    }

    /// The file for `key`, opened, plus where its body starts and how long it is. `None` is a miss,
    /// and the index entry goes with it: a file that is not there, or not the size the index
    /// recorded, is not a body that can be handed to a client.
    fn open_for_read(
        &self,
        key: &MapKey,
        entry: &Arc<super::Entry>,
    ) -> Option<(fs::File, u64, u64)> {
        let path = self.path_of(key);
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    // 打开失败是磁盘状态坏了,级别不动;但每个命中该条目的请求都会再撞一次,所以
                    // 按消息种类开窗,一分钟一条。
                    let line = format!("cannot read {}: {e}", path.display());
                    if let Some(note) = pingora::utils::log_window::note("cache:file-read") {
                        log::warn!("{line}{note}");
                    }
                }
                self.forget(key, entry, false);
                return None;
            }
        };
        let size = match file.metadata() {
            Ok(meta) => meta.len(),
            Err(e) => {
                // 同上:每请求一条的读路径故障,按消息种类开窗,级别不动。
                let line = format!("cannot stat {}: {e}", path.display());
                if let Some(note) = pingora::utils::log_window::note("cache:file-stat") {
                    log::warn!("{line}{note}");
                }
                return None;
            }
        };
        let off = Self::body_off(entry, key.1.as_ref()) as u64;
        // An entry is priced as exactly the file it was written to -- frame, URL, tag, meta, body --
        // so a disagreement about size means the file is not the one the index is describing: cut
        // short by a crash, replaced by something else, or the other half of a name collision.
        if size != entry.bytes as u64 || size < off {
            if self.forget(key, entry, false) {
                // 同一类「扔掉一个对不上的对象」的消息,与 scan/revalidate 里的 `dropping cached`
                // 共用一个键:一分钟一条,不是每请求一条。
                let line = format!(
                    "dropping cached {}: file holds {size} bytes, the index expected {}",
                    path.display(),
                    entry.bytes
                );
                if let Some(note) = pingora::utils::log_window::note("cache:drop-frame") {
                    log::warn!("{line}{note}");
                }
            }
            return None;
        }
        // The hash used in the filename can collide, and another process may replace a same-size
        // object during upgrade. Check the complete frame on the descriptor before serving bytes.
        let expected = frame(&entry.primary, &key.1, &entry.meta);
        let mut actual = vec![0u8; expected.len()];
        if file.read_exact_at(&mut actual, 0).is_err() || actual != expected {
            self.forget(key, entry, false);
            return None;
        }
        Some((file, off, size - off))
    }
}

impl Store for DiskCache {
    fn generation(&self, fingerprint: &str, force: bool) -> std::result::Result<String, String> {
        let lock_path = self.root.join("generation.lock");
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .map_err(|e| format!("cannot open cache generation lock: {e}"))?;
        lock.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot protect cache generation lock: {e}"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "cannot lock cache generation: {}",
                std::io::Error::last_os_error()
            ));
        }
        let path = self.root.join("generation");
        if !force {
            let mut stored = String::new();
            if let Ok(mut file) = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                && file.read_to_string(&mut stored).is_ok()
                && let Some((old_fingerprint, epoch)) = stored.trim_end().split_once(' ')
                && old_fingerprint == fingerprint
                && epoch.len() == 32
                && epoch.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Ok(epoch.to_owned());
            }
        }
        let epoch = super::random_generation()?;
        let tmp = self.root.join(format!(".generation-{epoch}.tmp"));
        let result = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)?;
            writeln!(file, "{fingerprint} {epoch}")?;
            file.sync_all()?;
            fs::rename(&tmp, &path)?;
            fs::File::open(&self.root)?.sync_all()?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(tmp);
            return Err(format!("cannot persist cache generation: {e}"));
        }
        Ok(epoch)
    }

    fn fill_stats(&self) -> (usize, usize, u64, u64) {
        self.index.fill.stats()
    }

    fn purge_version(&self) -> u64 {
        self.index.purge_version.load(Ordering::Acquire)
    }

    fn bytes_held(&self) -> usize {
        self.index.bytes_held()
    }

    fn budget(&self) -> usize {
        self.index.budget()
    }

    fn entry_count(&self) -> usize {
        self.index.entry_count()
    }

    #[cfg(test)]
    fn purge_matching(&self, matches: &(dyn Fn(&str) -> bool + Sync)) -> (usize, usize) {
        self.index
            .purge_matching_with(matches, &mut |victim| self.drop_file(victim))
    }

    fn purge_matching_scoped(
        &self,
        matches: &(dyn Fn(&str, &str) -> bool + Sync),
    ) -> (usize, usize) {
        self.index
            .purge_scoped_with(matches, &mut |victim| self.drop_file(victim))
    }
}

#[async_trait]
impl Storage for DiskCache {
    async fn lookup(
        &'static self,
        key: &CacheKey,
        _trace: &SpanHandle,
    ) -> Result<Option<(CacheMeta, HitHandler)>> {
        if super::key_version(key)
            .is_some_and(|version| version != self.index.purge_version.load(Ordering::Acquire))
        {
            return Ok(None);
        }
        let key = map_key(key);
        let Some(entry) = self.index.peek(&key) else {
            return Ok(None);
        };
        let meta = match CacheMeta::deserialize(&entry.meta.0, &entry.meta.1) {
            Ok(meta) => meta,
            // We wrote these bytes ourselves, so this can only be an orbweb bug. A miss is the
            // survivable answer: the origin answers and the next response overwrites the entry.
            Err(e) => {
                // 读请求路径上的每请求一条:级别不动,按消息种类开窗。
                let line = format!("cannot read stored cache meta: {e}");
                if let Some(note) = pingora::utils::log_window::note("cache:meta-read") {
                    log::error!("{line}{note}");
                }
                self.index.remove(&key);
                return Ok(None);
            }
        };
        // Opening here rather than in the first `read_body` costs one `open` per hit and keeps the
        // answer honest: a body that cannot be opened is a miss, decided before anything is sent to
        // the client.
        let Some((file, off, body)) = self.open_for_read(&key, &entry) else {
            return Ok(None);
        };
        // A hit is what keeps an object out of eviction, so it has to move in the index too.
        self.index.get(&key);
        Ok(Some((
            meta,
            Box::new(DiskHit {
                file: Arc::new(file),
                body_off: off,
                body,
                start: 0,
                end: body,
                weight: entry.bytes,
            }),
        )))
    }

    async fn get_miss_handler(
        &'static self,
        key: &CacheKey,
        meta: &CacheMeta,
        _trace: &SpanHandle,
    ) -> Result<MissHandler> {
        let Some(mut lease) = self.index.fill.acquire() else {
            return Ok(Box::new(super::DiscardMiss));
        };
        // Serialised now, while the caller still holds the meta: `finish` only gets `self`.
        let meta = meta.serialize().map_err(|e| {
            Error::because(ErrorType::InternalError, "cannot serialise cache meta", e)
        })?;
        // The key text and the tag are what the frame has to carry: the first is what a purge matches
        // against, the second is what keeps two variants of one URL apart on disk.
        let primary = String::from_utf8_lossy(key.primary_key()).into_owned();
        let version = super::key_version(key)
            .unwrap_or_else(|| self.index.purge_version.load(Ordering::Acquire));
        let key = map_key(key);
        let tag = key.1.to_string();
        let frame = frame(&primary, &tag, &meta);
        if !lease.reserve(frame.len()) {
            return Ok(Box::new(super::DiscardMiss));
        }
        let path = self.path_of(&key);
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(|e| {
                Error::because(ErrorType::InternalError, "cannot open cache dir", e)
            })?;
        }
        // One temporary file per write, so two concurrent misses for the same key cannot write into
        // each other's file: the last one to finish renames its own file over the other's.
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "object".into());
        let tmp = self.root.join("tmp").join(format!(
            "{}.{:08x}.{name}",
            std::process::id(),
            next_tmp_seq()
        ));
        let (guard, mut file) = create_temp(tmp).await?;
        if let Err(e) = file.write_all(&frame).await {
            return Err(Error::because(
                ErrorType::InternalError,
                "cannot write cache meta",
                e,
            ));
        }
        let tmp = guard.into_path();
        Ok(Box::new(DiskMiss {
            lease,
            version,
            key,
            primary,
            tag,
            meta,
            tmp,
            path,
            file,
            written: 0,
            too_big: false,
            store: self,
        }))
    }

    async fn purge(
        &'static self,
        target: PurgeTarget<'_>,
        _purge_type: PurgeType,
        _trace: &SpanHandle,
    ) -> Result<PurgeOutcome> {
        let key = match target {
            PurgeTarget::Active(key) => map_key(key),
            PurgeTarget::Exact(entry) => map_key(entry.key()),
        };
        let Ok(_publish) = self.index.publish_lock.lock() else {
            return Ok(PurgeOutcome::NotFound);
        };
        self.index.purge_version.fetch_add(1, Ordering::AcqRel);
        if self.index.remove(&key) {
            self.drop_file(&key);
            Ok(PurgeOutcome::Purged(None))
        } else {
            Ok(PurgeOutcome::NotFound)
        }
    }

    async fn update_meta(
        &'static self,
        key: &CacheKey,
        meta: &CacheMeta,
        _trace: &SpanHandle,
    ) -> Result<bool> {
        let version = super::key_version(key)
            .unwrap_or_else(|| self.index.purge_version.load(Ordering::Acquire));
        let key = map_key(key);
        // The file has to be rewritten before the index is, because the offsets inside it are
        // derived from the meta the index is about to forget.
        let Some(entry) = self.index.peek(&key) else {
            return Ok(false);
        };
        let new_meta = meta.serialize().map_err(|e| {
            Error::because(ErrorType::InternalError, "cannot serialise cache meta", e)
        })?;
        let path = self.path_of(&key);
        let off = Self::body_off(&entry, key.1.as_ref());
        let Some(mut lease) = self.index.fill.acquire() else {
            return Ok(false);
        };
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(_) => return Ok(false),
        };
        let size = match file.metadata().await {
            Ok(meta) => usize::try_from(meta.len()).unwrap_or(usize::MAX),
            Err(_) => return Ok(false),
        };
        if size != entry.bytes {
            return Ok(false);
        }
        let frame_size = FRAME
            .saturating_add(entry.primary.len())
            .saturating_add(key.1.len())
            .saturating_add(new_meta.0.len())
            .saturating_add(new_meta.1.len());
        let reservation = size
            .saturating_mul(4)
            .saturating_add(frame_size.saturating_mul(3));
        if !lease.reserve(reservation) {
            return Ok(false);
        }
        let mut data = vec![0u8; size];
        if let Err(e) = file.read_exact(&mut data).await {
            // 每次再验证都会再撞一次同一个坏文件,级别不动,按消息种类开窗。
            let line = format!("cannot read {} for revalidation: {e}", path.display());
            if let Some(note) = pingora::utils::log_window::note("cache:revalidate-read") {
                log::warn!("{line}{note}");
            }
            return Ok(false);
        }
        if data.len() < off {
            if self.forget(&key, &entry, true) {
                // 与另外两处 `dropping cached` 同一个键:一分钟一条。
                let line = format!(
                    "dropping cached {}: {} bytes, the frame needs {off}",
                    path.display(),
                    data.len()
                );
                if let Some(note) = pingora::utils::log_window::note("cache:drop-frame") {
                    log::warn!("{line}{note}");
                }
                let _ = tokio::fs::remove_file(&path).await;
            }
            return Ok(false);
        }
        let body = data.len() - off;
        let mut out = frame(&entry.primary, key.1.as_ref(), &new_meta);
        out.extend_from_slice(&data[off..]);
        // The same uniquifier as a miss write: a revalidation racing another revalidation -- or a
        // miss, or a purge -- of the same key must not rename away the file the other is still
        // writing, or the loser ends up pricing the index entry for a frame it never wrote.
        let tmp = self.root.join("tmp").join(format!(
            "{}.{:08x}.{}",
            std::process::id(),
            next_tmp_seq(),
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "object".into())
        ));
        let Ok((_guard, mut output)) = create_temp(tmp.clone()).await else {
            return Ok(false);
        };
        if output.write_all(&out).await.is_err() || output.flush().await.is_err() {
            return Ok(false);
        }
        let Ok(_publish) = self.index.publish_lock.lock() else {
            let _ = fs::remove_file(&tmp);
            return Ok(false);
        };
        if version != self.index.purge_version.load(Ordering::Acquire)
            || !self
                .index
                .peek(&key)
                .is_some_and(|current| Arc::ptr_eq(&current, &entry))
        {
            let _ = fs::remove_file(&tmp);
            return Ok(false);
        }
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
            // 换 meta 的改名失败,级别不动;坏目录会让每次再验证都写一条,所以开窗。
            let line = format!("cannot rewrite {} for revalidation", path.display());
            if let Some(note) = pingora::utils::log_window::note("cache:revalidate-rewrite") {
                log::warn!("{line}{note}");
            }
            return Ok(false);
        }
        // The index entry is re-priced by the meta swap alone, which is why the file's body length
        // never has to be recounted here: it is still `body`, and the file just written is exactly
        // as big as the entry now says.
        let ok = self.index.replace_meta(&key, meta);
        debug_assert_eq!(
            self.index.peek(&key).map(|e| e.bytes),
            Some(
                FRAME
                    + entry.primary.len()
                    + key.1.len()
                    + new_meta.0.len()
                    + new_meta.1.len()
                    + body
            ),
            "the index has to price what was just written"
        );
        Ok(ok)
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

/// Reads one stored body, with the range seeking pingora needs to answer `Range` from cache.
struct DiskHit {
    file: Arc<fs::File>,
    /// Where this body starts inside the file; every read is positioned from it, so there is no
    /// file offset to keep in step with `start`.
    body_off: u64,
    /// Length of the body, which is what `seek` clamps against.
    body: u64,
    start: u64,
    end: u64,
    weight: usize,
}

#[async_trait]
impl HandleHit for DiskHit {
    async fn read_body(&mut self) -> Result<Option<Bytes>> {
        if self.start >= self.end {
            return Ok(None);
        }
        let len = (super::READ_CHUNK.min((self.end - self.start) as usize)) as u64;
        let file = Arc::clone(&self.file);
        let at = self.body_off + self.start;
        self.start += len;
        // The read goes to the blocking pool: a body is up to `max_object_size` of disk I/O, and
        // the runtime's worker threads are what every other request on this core is waiting for.
        let read = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; len as usize];
            let mut done = 0;
            // A single `pread` may come up short; the body is only handed on complete.
            while done < len as usize {
                match file.read_at(&mut buf[done..], at + done as u64) {
                    Ok(0) => break,
                    Ok(n) => done += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            buf.truncate(done);
            Ok::<_, std::io::Error>(buf)
        })
        .await
        .map_err(|e| Error::because(ErrorType::InternalError, "cache read task failed", e))?
        .map_err(|e| Error::because(ErrorType::InternalError, "cannot read a stored body", e))?;
        if read.is_empty() {
            return Ok(None);
        }
        Ok(Some(Bytes::from(read)))
    }

    async fn finish(
        self: Box<Self>,
        _storage: &'static (dyn Storage + Sync),
        _key: &CacheKey,
        _trace: &SpanHandle,
    ) -> Result<()> {
        Ok(())
    }

    fn can_seek(&self) -> bool {
        true
    }

    fn seek(&mut self, start: usize, end: Option<usize>) -> Result<()> {
        self.start = (start as u64).min(self.body);
        self.end = end
            .map(|end| (end as u64).min(self.body))
            .unwrap_or(self.body);
        if self.end < self.start {
            self.end = self.start;
        }
        Ok(())
    }

    fn get_eviction_weight(&self) -> usize {
        self.weight
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }

    fn as_any_mut(&mut self) -> &mut (dyn Any + Send + Sync) {
        self
    }
}

/// Collects one response body into a temporary file; nothing is visible to readers until `finish`
/// renames it into place.
struct DiskMiss {
    lease: super::FillLease,
    version: u64,
    key: MapKey,
    /// The key before hashing, kept so `POST /cache/purge` can find this entry by URL.
    primary: String,
    tag: String,
    meta: (Vec<u8>, Vec<u8>),
    tmp: PathBuf,
    path: PathBuf,
    file: tokio::fs::File,
    written: usize,
    /// Set once the body has passed `max_object_size`: the rest is dropped and the file deleted.
    too_big: bool,
    store: &'static DiskCache,
}

#[async_trait]
impl HandleMiss for DiskMiss {
    async fn write_body(&mut self, data: Bytes, _eof: bool) -> Result<()> {
        if self.too_big {
            return Ok(());
        }
        if self
            .written
            .checked_add(data.len())
            .is_none_or(|n| n > self.store.index.max_object)
            || !self.lease.reserve(data.len())
        {
            self.lease.discard();
            self.too_big = true;
            return Ok(());
        }
        self.file.write_all(&data).await.map_err(|e| {
            Error::because(ErrorType::InternalError, "cannot write a cache body", e)
        })?;
        self.written += data.len();
        Ok(())
    }

    async fn finish(mut self: Box<Self>) -> Result<MissFinishType> {
        // Nothing is moved out of `self` here: `DiskMiss` has a `Drop`, and a partially moved value
        // cannot drop. What this path consumes is taken with `mem::take`; the file handle is closed
        // when this function returns, which is soon enough -- renaming a file another handle still
        // had open is fine on every platform orbweb runs on.
        let store = self.store;
        if self.too_big {
            // `Created(0)` is how this trait says "nothing was admitted"; `Drop` takes the file.
            return Ok(MissFinishType::Created(0));
        }
        self.file.flush().await.map_err(|e| {
            Error::because(ErrorType::InternalError, "cannot flush a cache file", e)
        })?;
        // The rename is what makes the object visible, and it is atomic: a reader either sees the
        // whole body or nothing. No fsync -- see the module comment.
        let Ok(_publish) = store.index.publish_lock.lock() else {
            return Ok(MissFinishType::Created(0));
        };
        if self.version != store.index.purge_version.load(Ordering::Acquire) {
            self.lease.discard();
            return Ok(MissFinishType::Created(0));
        }
        if let Err(e) = fs::rename(&self.tmp, &self.path) {
            // 缓存写不进去是磁盘故障,级别不动;但每个回填请求都会再撞一次,所以按消息种类开窗。
            let line = format!(
                "cannot move a stored response into {}: {e}",
                self.path.display()
            );
            if let Some(note) = pingora::utils::log_window::note("cache:miss-move") {
                log::warn!("{line}{note}");
            }
            return Ok(MissFinishType::Created(0));
        }
        let key = self.key.clone();
        let stored = store.index.put_with(
            std::mem::take(&mut self.key),
            std::mem::take(&mut self.primary),
            std::mem::take(&mut self.meta),
            Bytes::new(),
            FRAME + self.tag.len() + self.written,
            &mut |victim| store.drop_file(victim),
        );
        if stored == 0 {
            // Refused by the budget: the file just renamed into place is the thing that cannot fit.
            store.drop_file(&key);
        }
        Ok(MissFinishType::Created(stored))
    }
}

impl Drop for DiskMiss {
    fn drop(&mut self) {
        // `HandleMiss`'s own words: a handler dropped without `finish` means the write failed. That
        // is what happens when the upstream dies mid-body, when the client hangs up, and when
        // `write_body` returns an error and pingora gives up on the admission -- and nothing else
        // can reach what is left behind: no index entry points at the temporary, so no purge, no
        // eviction and no budget will, and the sweep of `<dir>/tmp/` runs at start-up only. Without
        // this a long-running proxy keeps one half-body file per abandoned stream until the next
        // restart.
        //
        // After a successful `finish` the file has been renamed away, so this finds nothing; and a
        // temporary's name carries a per-write sequence number, so it cannot find a newer write's
        // file either. Synchronous because it is one unlink of a file this struct just created, on
        // the path where nobody is waiting for the answer.
        let _ = std::fs::remove_file(&self.tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::StatusCode;
    use pingora::cache::trace::Span;
    use pingora::http::ResponseHeader;
    use std::time::{Duration, SystemTime};

    /// A directory of its own per test, removed at the end: these tests write real files, and a
    /// leftover from a failed run must not look like a warm cache to the next one.
    fn dir(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("orbweb-cache-disk-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("a temporary directory");
        path
    }

    fn response(status: u16, headers: &[(&str, &str)]) -> ResponseHeader {
        let mut header = ResponseHeader::build(status, Some(headers.len())).expect("valid status");
        for (name, value) in headers {
            header
                .append_header(name.to_string(), value.to_string())
                .expect("valid header");
        }
        header
    }

    fn meta(status: u16, ttl: u64) -> CacheMeta {
        meta_with(status, ttl, &[])
    }

    fn meta_with(status: u16, ttl: u64, extra: &[(&str, &str)]) -> CacheMeta {
        let mut headers = vec![("cache-control", "max-age=60")];
        headers.extend_from_slice(extra);
        CacheMeta::new(
            SystemTime::now() + Duration::from_secs(ttl),
            SystemTime::now(),
            0,
            0,
            response(status, &headers),
        )
    }

    /// A `SpanHandle` for the no-trace build, which is what lets these tests call `Storage`'s own
    /// methods rather than only the inherent ones beside them.
    fn span() -> SpanHandle {
        Span::inactive().handle()
    }

    /// Store `body` under `url` through the same `get_miss_handler`/`write_body`/`finish` path
    /// pingora uses, and report what the store says it admitted.
    async fn store(cache: &'static DiskCache, url: &str, tag: &str, body: &[u8]) -> Result<usize> {
        store_with(cache, url, tag, body, &[]).await
    }

    /// [`store`] with headers the stored response carries, which is how a test pins what the
    /// rebuild has to believe about the body inside the file.
    async fn store_with(
        cache: &'static DiskCache,
        url: &str,
        tag: &str,
        body: &[u8],
        extra: &[(&str, &str)],
    ) -> Result<usize> {
        let key = CacheKey::new(url.as_bytes().to_vec(), tag);
        let mut miss = cache
            .get_miss_handler(&key, &meta_with(200, 60, extra), &span())
            .await?;
        for chunk in body.chunks(4096) {
            miss.write_body(Bytes::from(chunk.to_vec()), false).await?;
        }
        match miss.finish().await? {
            MissFinishType::Created(bytes) => Ok(bytes),
            // `MissFinishType` has no `Debug`, so the message cannot quote it.
            _ => panic!("expected a created entry, got a revalidation answer"),
        }
    }

    /// Look `url` up and read the body back out of the file.
    async fn read_back(
        cache: &'static DiskCache,
        url: &str,
        tag: &str,
    ) -> Option<(CacheMeta, Vec<u8>)> {
        let key = CacheKey::new(url.as_bytes().to_vec(), tag);
        let (meta, mut hit) = cache.lookup(&key, &span()).await.expect("lookup")?;
        let mut body = Vec::new();
        while let Some(chunk) = hit.read_body().await.expect("read") {
            body.extend_from_slice(&chunk);
        }
        hit.finish(cache, &key, &span()).await.expect("finish");
        Some((meta, body))
    }

    /// The round trip a request takes: miss handler, body chunks, rename, lookup, body read back --
    /// and the meta comes out with its status and freshness intact.
    #[tokio::test]
    async fn a_stored_body_comes_back_from_the_file() {
        let root = dir("round-trip");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        let body = b"the quick brown fox".to_vec();
        let stored = store(cache, "https://a.test/one", "", &body)
            .await
            .expect("store");
        assert!(
            stored > body.len(),
            "the frame and the meta are counted too, got {stored}"
        );
        assert_eq!(cache.bytes_held(), stored);
        assert_eq!(cache.entry_count(), 1);

        let (meta, read) = read_back(cache, "https://a.test/one", "")
            .await
            .expect("a hit");
        assert_eq!(read, body);
        assert_eq!(meta.response_header().status, StatusCode::OK);

        // A file exists, in the shard the key names, and is exactly as big as the index says.
        let path = cache.path_of(&map_key(&CacheKey::new(b"https://a.test/one".to_vec(), "")));
        assert_eq!(fs::metadata(&path).expect("the file").len(), stored as u64);
        assert!(path.starts_with(&root));
        assert_eq!(
            path.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            hex_byte(map_key(&CacheKey::new(b"https://a.test/one".to_vec(), "")).0[0]),
            "the file lives in the shard its key names"
        );

        // Nothing was left behind in the temporary directory.
        assert_eq!(fs::read_dir(root.join("tmp")).expect("tmp").count(), 0);

        // A miss is a miss.
        assert!(
            read_back(cache, "https://a.test/absent", "")
                .await
                .is_none()
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn hex_byte(b: u8) -> String {
        format!("{b:02x}")
    }

    /// The point of the backend: a new `DiskCache` on the same directory sees what the previous one
    /// wrote, with the same bodies, and a purge of the rebuilt store deletes the files.
    #[tokio::test]
    async fn a_restart_reads_what_the_last_process_wrote() {
        let root = dir("restart");
        {
            let cache: &'static DiskCache = Box::leak(Box::new(
                DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
            ));
            store(cache, "https://a.test/a", "", b"first body")
                .await
                .expect("store a");
            store(cache, "https://a.test/b", "gzip", b"second body")
                .await
                .expect("store b");
        }
        // A second open on the same directory: nothing is in memory, everything is on disk.
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("reopen"),
        ));
        assert_eq!(cache.entry_count(), 2, "both files are read back");
        assert_eq!(
            read_back(cache, "https://a.test/a", "")
                .await
                .expect("a survives")
                .1,
            b"first body".to_vec()
        );
        assert_eq!(
            read_back(cache, "https://a.test/b", "gzip")
                .await
                .expect("b survives")
                .1,
            b"second body".to_vec()
        );
        // The user tag survived the frame: the same URL under another tag is still a miss.
        assert!(read_back(cache, "https://a.test/b", "").await.is_none());

        // A purge of the rebuilt store takes the file with it, and reports the bytes it freed.
        let path = cache.path_of(&map_key(&CacheKey::new(b"https://a.test/a".to_vec(), "")));
        let on_disk = fs::metadata(&path).expect("the file").len() as usize;
        let matcher = |url: &str| url == "https://a.test/a";
        let (purged, freed) = cache.purge_matching(&matcher);
        assert_eq!(purged, 1);
        assert_eq!(freed, on_disk, "what the purge freed is what the file cost");
        assert!(!path.exists(), "and the file went with it");
        assert_eq!(cache.entry_count(), 1);
        assert!(read_back(cache, "https://a.test/a", "").await.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    /// Two variants of one URL -- the same path, different `user_tag`, which is how orbweb stores a
    /// coded or varied response beside its sibling -- must not overwrite each other. The file name
    /// hashes the tag, so this is the test that catches a name built from the URL alone.
    #[tokio::test]
    async fn user_tag_variants_keep_their_own_bodies() {
        let root = dir("variants");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        store(cache, "https://a.test/logo.png", "br", b"brotli bytes")
            .await
            .expect("br");
        store(cache, "https://a.test/logo.png", "gzip", b"gzip bytes")
            .await
            .expect("gzip");
        assert_eq!(cache.entry_count(), 2);
        assert_eq!(
            read_back(cache, "https://a.test/logo.png", "br")
                .await
                .expect("br")
                .1,
            b"brotli bytes".to_vec()
        );
        assert_eq!(
            read_back(cache, "https://a.test/logo.png", "gzip")
                .await
                .expect("gzip")
                .1,
            b"gzip bytes".to_vec()
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A body past `max_object_size` is streamed to the client and not stored: no file is left in
    /// the shard directory, and no temporary file is left behind either.
    #[tokio::test]
    async fn an_oversized_body_is_not_left_on_disk() {
        let root = dir("oversized");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1024).expect("open"),
        ));
        let stored = store(cache, "https://a.test/big", "", &vec![b'z'; 4096])
            .await
            .expect("store");
        assert_eq!(stored, 0, "an oversized body is not admitted");
        assert_eq!(cache.bytes_held(), 0);
        assert_eq!(cache.entry_count(), 0);
        assert_eq!(fs::read_dir(root.join("tmp")).expect("tmp").count(), 0);
        let mut shards = 0;
        for shard in 0..=SHARDS {
            if let Ok(entries) = fs::read_dir(root.join(format!("{shard:02x}"))) {
                shards += entries.count();
            }
        }
        assert_eq!(shards, 0, "nothing was written to a shard directory");
        let _ = fs::remove_dir_all(&root);
    }

    /// The byte budget is a disk budget: going over it deletes files, not just index entries.
    #[tokio::test]
    async fn eviction_takes_the_files_with_it() {
        let root = dir("eviction");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 3_000, 1 << 20).expect("open"),
        ));
        let one = store(cache, "https://a.test/one", "", &vec![b'a'; 1_200])
            .await
            .expect("one");
        store(cache, "https://a.test/two", "", &vec![b'b'; 1_200])
            .await
            .expect("two");
        // Touching `one` makes `two` the coldest thing in the store.
        assert!(read_back(cache, "https://a.test/one", "").await.is_some());
        let three = store(cache, "https://a.test/three", "", &vec![b'c'; 1_200])
            .await
            .expect("three");
        assert!(
            cache.bytes_held() <= 3_000,
            "the budget must be honoured, got {}",
            cache.bytes_held()
        );
        assert!(
            read_back(cache, "https://a.test/one", "").await.is_some(),
            "the touched entry must survive"
        );
        assert!(
            read_back(cache, "https://a.test/two", "").await.is_none(),
            "the coldest entry must be gone"
        );
        let cold = cache.path_of(&map_key(&CacheKey::new(b"https://a.test/two".to_vec(), "")));
        assert!(
            !cold.exists(),
            "eviction has to delete the file, not only the index entry"
        );
        assert!(one > 0 && three > 0);
        let _ = fs::remove_dir_all(&root);
    }

    /// A revalidation swaps the meta: the file is rewritten with the new one, the body is carried
    /// over, and the new freshness is what a restart reads back.
    #[tokio::test]
    async fn a_revalidation_rewrites_the_frame_and_keeps_the_body() {
        let root = dir("revalidate");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        let url = "https://a.test/revalidated";
        store(cache, url, "", b"the body stays")
            .await
            .expect("store");
        let key = CacheKey::new(url.as_bytes().to_vec(), "");
        let held_before = cache.bytes_held();
        let fresh = meta(200, 3_600);
        assert!(
            cache
                .update_meta(&key, &fresh, &span())
                .await
                .expect("update_meta"),
            "the entry is there"
        );
        assert!(cache.bytes_held() >= held_before);
        let (meta, body) = read_back(cache, url, "").await.expect("still a hit");
        assert_eq!(body, b"the body stays".to_vec());
        assert!(
            meta.fresh_sec() > 300,
            "the new freshness has to be the one a reader sees, got {} seconds",
            meta.fresh_sec()
        );
        // And it is the new meta that is on disk, not the one that was written first.
        let rebuilt = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("reopen"),
        ));
        let (meta, body) = read_back(rebuilt, url, "")
            .await
            .expect("hit after restart");
        assert_eq!(body, b"the body stays".to_vec());
        assert!(
            meta.fresh_sec() > 300,
            "the rewritten frame carries the new freshness, got {} seconds",
            meta.fresh_sec()
        );
        // A revalidation of something not stored says so.
        assert!(
            !cache
                .update_meta(
                    &CacheKey::new(b"https://a.test/never".to_vec(), ""),
                    &fresh,
                    &span()
                )
                .await
                .expect("update_meta")
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Two revalidations of one key must not fill the same temporary file: `update_meta` rewrites the
    /// whole file, so a shared name means one of them renames a file the other is still writing -- and
    /// then prices the index entry for the meta it *meant* to write, leaving a file whose size the next
    /// reader calls bogus and drops.
    #[tokio::test]
    async fn overlapping_revalidations_do_not_share_a_temporary_file() {
        let root = dir("revalidate-twice");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        let url = "https://a.test/revalidated-twice";
        store(cache, url, "", b"the body stays")
            .await
            .expect("store");
        let key = CacheKey::new(url.as_bytes().to_vec(), "");
        // Two metas of very different sizes: a frame written for one and priced as the other is a
        // size disagreement the store reads as a broken file.
        let long = "l".repeat(4000);
        let small = meta_with(200, 600, &[("x-t", "1")]);
        let large = meta_with(200, 600, &[("x-long", long.as_str())]);
        let trace = span();
        for round in 0..64 {
            let (a, b) = tokio::join!(
                cache.update_meta(&key, &small, &trace),
                cache.update_meta(&key, &large, &trace),
            );
            let a = a.expect("small");
            let b = b.expect("large");
            assert!(a || b, "round {round}: one revalidation must be committed");
            // Whatever won the race, the file has to be the frame the index is pricing.
            let map = map_key(&key);
            let entry = cache.index.peek(&map).expect("still indexed");
            let on_disk = fs::metadata(cache.path_of(&map)).expect("the file").len();
            assert_eq!(
                on_disk, entry.bytes as u64,
                "round {round}: the file holds {on_disk} bytes, the index prices {}",
                entry.bytes
            );
        }
        assert_eq!(
            fs::read_dir(root.join("tmp")).expect("tmp").count(),
            0,
            "every temporary file was renamed or removed"
        );
        let (_, body) = read_back(cache, url, "").await.expect("still a hit");
        assert_eq!(body, b"the body stays".to_vec());
        let _ = fs::remove_dir_all(&root);
    }

    /// A size disagreement has to be settled against the index as it is *now*. A re-admission renames
    /// a new file into place and replaces the index entry; a reader that captured the entry before
    /// that sees a file that does not match it, and deleting on the strength of *its* entry would
    /// unlink the fresh file and forget the fresh entry -- the good object goes away and the next
    /// reader finds a missing file until the key is fetched again.
    #[tokio::test]
    async fn a_stale_read_does_not_delete_the_entry_that_replaced_it() {
        let root = dir("stale-read");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        let url = "https://a.test/resized";
        store(cache, url, "", b"ten bytes.").await.expect("store");
        let map = map_key(&CacheKey::new(url.as_bytes().to_vec(), ""));
        let stale = cache.index.peek(&map).expect("indexed").clone();
        let body = b"a much longer body than the first one, by a good deal";
        store(cache, url, "", body).await.expect("re-store");
        let fresh = cache.index.peek(&map).expect("re-indexed").clone();
        assert_ne!(stale.bytes, fresh.bytes, "the two entries must differ");
        assert!(
            cache.open_for_read(&map, &stale).is_none(),
            "the stale view cannot describe the new file"
        );
        assert!(
            cache.index.peek(&map).is_some(),
            "a read through an old entry cannot forget the entry that replaced it"
        );
        let on_disk = fs::metadata(cache.path_of(&map))
            .expect("the fresh file survives a stale read")
            .len();
        assert_eq!(on_disk, fresh.bytes as u64);
        // And the fresh entry still reads back, which is the whole point of not deleting it.
        let (_, read) = read_back(cache, url, "")
            .await
            .expect("hit after the stale read");
        assert_eq!(read, body.to_vec());
        let _ = fs::remove_dir_all(&root);
    }

    /// `seek` is what lets a `Range` request be answered from cache: the offsets are relative to the
    /// body, not to the file, so a seek must never read the frame.
    #[tokio::test]
    async fn a_seek_reads_the_requested_slice_of_the_body() {
        let root = dir("seek");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        store(cache, "https://a.test/range", "", b"hello world")
            .await
            .expect("store");
        let key = CacheKey::new(b"https://a.test/range".to_vec(), "");
        let (_meta, mut hit) = cache
            .lookup(&key, &span())
            .await
            .expect("lookup")
            .expect("a hit");
        assert!(hit.can_seek(), "a file can be read from anywhere");
        hit.seek(6, None).expect("seek");
        let mut tail = Vec::new();
        while let Some(chunk) = hit.read_body().await.expect("read") {
            tail.extend_from_slice(&chunk);
        }
        assert_eq!(tail, b"world".to_vec());
        // An empty range reads nothing rather than the whole body.
        hit.seek(4, Some(3)).expect("clamped seek");
        assert!(hit.read_body().await.expect("read").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    /// What a crash leaves behind: a file whose body was cut short, a file that is not a stored
    /// response at all, and a temporary file nobody renamed. A rebuild drops all three, and a lookup
    /// of an entry whose file no longer matches the index is a miss rather than a truncated body.
    #[tokio::test]
    async fn a_truncated_file_is_dropped_not_served() {
        let root = dir("truncated");
        {
            let cache: &'static DiskCache = Box::leak(Box::new(
                DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
            ));
            store_with(
                cache,
                "https://a.test/whole",
                "",
                &vec![b'w'; 500],
                &[("content-length", "500")],
            )
            .await
            .expect("store");
        }
        let path = {
            let cache = DiskCache::open(&root, 1 << 20, 1 << 20).expect("open");
            cache.path_of(&map_key(&CacheKey::new(
                b"https://a.test/whole".to_vec(),
                "",
            )))
        };
        // Cut the body short in place, as a crash that lost the last blocks would: the frame still
        // parses, so only the `Content-Length` the response was stored with says anything is missing.
        let bytes = fs::read(&path).expect("the file");
        fs::write(&path, &bytes[..bytes.len() - 200]).expect("truncate");
        // And two things that are not objects: a stray file in a shard directory, and a temporary
        // file from a write that never finished.
        let shard = path.parent().expect("a shard");
        fs::write(shard.join("stray"), b"not an orbweb object").expect("stray");
        fs::write(
            root.join("tmp").join("2147483647.00000001.leftover"),
            b"half a body",
        )
        .expect("leftover");

        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("reopen"),
        ));
        assert_eq!(
            cache.entry_count(),
            0,
            "the truncated file is not indexable"
        );
        assert!(!path.exists(), "and it is taken out of the directory");
        assert!(
            !shard.join("stray").exists(),
            "a file that is not a stored response is dropped"
        );
        assert_eq!(
            fs::read_dir(root.join("tmp")).expect("tmp").count(),
            0,
            "a temporary file from a dead process is gone"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The same cleanup one process lifetime earlier, for a process that never dies: an admission
    /// that is abandoned rather than finished has to take its temporary with it, because the
    /// start-up sweep is the only other thing that ever looks in `<dir>/tmp/`.
    #[tokio::test]
    async fn an_abandoned_body_leaves_no_temporary_behind() {
        let root = dir("abandoned");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        let key = CacheKey::new(b"https://a.test/abandoned".to_vec(), "");
        let mut miss = cache
            .get_miss_handler(&key, &meta(200, 60), &span())
            .await
            .expect("a miss handler");
        miss.write_body(Bytes::from("half a body"), false)
            .await
            .expect("collect a chunk");
        assert_eq!(
            fs::read_dir(root.join("tmp")).expect("tmp").count(),
            1,
            "the body is being collected in the temporary directory"
        );

        // No `finish`: this is the stream that died, or the client that hung up.
        drop(miss);

        assert_eq!(
            fs::read_dir(root.join("tmp")).expect("tmp").count(),
            0,
            "dropping the handler unlinks what it was collecting"
        );
        assert_eq!(cache.entry_count(), 0, "and nothing was indexed");
        assert!(
            read_back(cache, "https://a.test/abandoned", "")
                .await
                .is_none(),
            "and the half body is not readable as a stored response"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A file that vanishes under an entry that is still indexed -- an operator clearing the
    /// directory by hand, the usual way this happens -- answers a miss and forgets the entry, rather
    /// than failing the request.
    #[tokio::test]
    async fn a_deleted_file_falls_back_to_a_miss() {
        let root = dir("deleted");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        store(cache, "https://a.test/gone", "", b"body")
            .await
            .expect("store");
        let path = cache.path_of(&map_key(&CacheKey::new(
            b"https://a.test/gone".to_vec(),
            "",
        )));
        fs::remove_file(&path).expect("delete the file");
        assert_eq!(cache.entry_count(), 1, "the index still believes it");
        assert!(
            read_back(cache, "https://a.test/gone", "").await.is_none(),
            "a missing file is a miss"
        );
        assert_eq!(cache.entry_count(), 0, "and the entry is forgotten");
        assert_eq!(cache.bytes_held(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    /// `purge` through pingora's own path (a key, not a URL pattern) deletes the file too.
    #[tokio::test]
    async fn pingora_purge_deletes_the_file() {
        let root = dir("purge");
        let cache: &'static DiskCache = Box::leak(Box::new(
            DiskCache::open(&root, 1 << 20, 1 << 20).expect("open"),
        ));
        store(cache, "https://a.test/purged", "", b"body")
            .await
            .expect("store");
        let key = CacheKey::new(b"https://a.test/purged".to_vec(), "");
        // What pingora hands `purge` on a live request is the compact key, not the one it was built
        // from, and both are derived from the same pair the index is keyed by.
        let compact = key.to_compact();
        let path = cache.path_of(&map_key(&key));
        assert!(path.exists());
        let outcome = cache
            .purge(
                PurgeTarget::Active(&compact),
                PurgeType::Invalidation,
                &span(),
            )
            .await
            .expect("purge");
        assert!(matches!(outcome, PurgeOutcome::Purged(_)));
        assert!(!path.exists(), "the file goes with the entry");
        assert_eq!(cache.bytes_held(), 0);
        let outcome = cache
            .purge(
                PurgeTarget::Active(&compact),
                PurgeType::Invalidation,
                &span(),
            )
            .await
            .expect("purge again");
        assert!(matches!(outcome, PurgeOutcome::NotFound));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn generation_recovers_only_matching_committed_configuration() {
        let root = dir("generation");
        let cache = DiskCache::open(&root, 1 << 20, 1 << 20).unwrap();
        let first = cache.generation("config-a", false).unwrap();
        assert_eq!(cache.generation("config-a", false).unwrap(), first);
        let second = cache.generation("config-b", true).unwrap();
        assert_ne!(first, second);
        let third = cache.generation("config-a", true).unwrap();
        assert_ne!(first, third);
        drop(cache);
        let reopened = DiskCache::open(&root, 1 << 20, 1 << 20).unwrap();
        assert_eq!(reopened.generation("config-a", false).unwrap(), third);
        assert_ne!(reopened.generation("config-b", false).unwrap(), second);
        let _ = fs::remove_dir_all(root);
    }

    /// The frame is what makes a rebuild possible, so its own round trip is worth pinning: the four
    /// lengths, the four sections, and a body offset that lands on the first body byte.
    #[test]
    fn a_frame_round_trips_through_the_file_it_describes() {
        let root = dir("frame");
        DiskCache::open(&root, 1 << 20, 1 << 20).expect("open");
        let meta = (b"internal bytes".to_vec(), b"header bytes".to_vec());
        let (url, tag) = ("https://a.test/x", "gzip");
        let bytes = frame(url, tag, &meta);
        assert_eq!(&bytes[..4], MAGIC);
        let sections = FRAME + url.len() + tag.len() + meta.0.len() + meta.1.len();
        assert_eq!(
            bytes.len(),
            sections,
            "the frame is its header plus its sections"
        );
        assert_eq!(&bytes[4..8], &(url.len() as u32).to_be_bytes());
        assert_eq!(&bytes[8..12], &(tag.len() as u32).to_be_bytes());
        assert_eq!(&bytes[12..16], &(meta.0.len() as u32).to_be_bytes());
        assert_eq!(&bytes[16..20], &(meta.1.len() as u32).to_be_bytes());

        let path = root.join("frame.bin");
        let mut file = bytes.clone();
        file.extend_from_slice(b"body bytes");
        fs::write(&path, &file).expect("write");
        let frame = read_frame(&path).expect("the frame reads back");
        assert_eq!(frame.url, "https://a.test/x");
        assert_eq!(frame.tag, "gzip");
        assert_eq!(frame.meta, meta);
        assert_eq!(frame.body, b"body bytes".len());

        // The offset the index derives has to land exactly on the body.
        let entry = super::super::Entry {
            meta: frame.meta.clone(),
            primary: frame.url.clone().into_boxed_str(),
            body: Bytes::new(),
            bytes: file.len(),
            used: std::sync::atomic::AtomicU64::new(1),
        };
        assert_eq!(
            DiskCache::body_off(&Arc::new(entry), &frame.tag),
            sections,
            "the offset the index derives has to land on the first body byte"
        );

        // Something that is not a frame is refused: wrong magic, and a frame whose sections are
        // longer than the file.
        fs::write(&path, b"XXXXwhatever").expect("write");
        assert!(read_frame(&path).is_none());
        fs::write(&path, &bytes[..bytes.len() - 6]).expect("write");
        assert!(read_frame(&path).is_none());
        fs::write(&path, b"short").expect("write");
        assert!(read_frame(&path).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    /// The name a key maps to: inside the shard its first byte names, and different for two tags of
    /// one URL (which is what keeps variants apart on disk).
    #[test]
    fn a_key_maps_to_one_shard_and_one_name() {
        let root = dir("names");
        let cache = DiskCache::open(&root, 1 << 20, 1 << 20).expect("open");
        let key = CacheKey::new(b"https://a.test/x".to_vec(), "");
        let map = map_key(&key);
        let path = cache.path_of(&map);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            path.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            hex_byte(map.0[0])
        );
        assert!(name.starts_with(&hex(&map.0)));
        assert_eq!(name.len(), 32 + 1 + 16, "a hex key, a dash, a hashed tag");
        assert_ne!(
            cache.path_of(&map_key(&CacheKey::new(b"https://a.test/x".to_vec(), "br"))),
            path,
            "a different tag is a different file"
        );
        assert_eq!(
            cache.path_of(&map_key(&CacheKey::new(b"https://a.test/x".to_vec(), ""))),
            path,
            "and the same key is the same file, every time"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
