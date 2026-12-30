//! One question, answered by the kernel instead of by a clock: *did anything happen in the
//! directories these files live in?*
//!
//! The configuration watcher's correctness comes from polling -- [`Applier::config_changed`] stats
//! the files the running configuration was built from, and a stat cannot miss an edit, an
//! overwrite, or a fragment that appeared in a directory nobody had heard of. What polling cannot
//! do is be both quick and cheap: `watch_config: 30s` means a hand-edited file waits an average of
//! fifteen seconds. An event runs the same stat check immediately, so the wait becomes
//! milliseconds while the poll stays the thing that is right. A missed event therefore costs one
//! interval, never a lost edit -- which is why this module is allowed to be imperfect: the queue can
//! overflow, a watch can die with its directory, and neither is a correctness problem here.
//!
//! Linux gets `inotify`, through `libc` rather than a dependency: a mask, a registration call and a
//! drain are the whole job, and the descriptor is ours to reason about either way.
//!
//! Everything else -- the development machine foremost -- gets no event source and keeps the plain
//! poll, which is what this behaviour was before the module existed. `kqueue` was tried first and
//! dropped: the watches themselves register fine (`EVFILT_VNODE` on a directory descriptor), but
//! tokio's reactor on those platforms *is* a kqueue, and registering a kqueue descriptor with it
//! fails with `EINVAL` -- measured, not inferred. A pipe plus a parked blocking thread would bridge
//! that, and it buys latency on a machine that does not serve traffic.
//!
//! Watches go on directories, never on the files: an editor that saves by writing a temporary file
//! and renaming it over the target moves the inode out from under a watch on the file, while a watch
//! on the directory sees the rename.
//!
//! [`Applier::config_changed`]: crate::reload::Applier::config_changed

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The event source for one set of files. Rebuilding it is cheap, and rebuilding is what the
/// watcher does after an apply pulls in a fragment from a directory nobody was watching.
#[derive(Default)]
pub struct FileEvents {
    backend: Option<Backend>,
}

impl FileEvents {
    /// Watch exactly these directories. Never fails: a kernel that refuses (out of descriptors, out
    /// of watches, a directory that cannot be opened) leaves the caller with no events, which is the
    /// polling behaviour it had before.
    ///
    /// The caller names directories rather than files because the two sets differ: the parents of
    /// the files a configuration reads, and the `include:` entries themselves, which are directories
    /// and would be watched one level too high if their parents were taken.
    /// [`crate::reload::Applier::watch_dirs`] puts both halves together.
    pub fn for_dirs(dirs: &[PathBuf]) -> Self {
        FileEvents {
            backend: Backend::new(dirs),
        }
    }

    /// Resolves after the next change in a watched directory. Never resolves when there is nothing
    /// to wait on, which is what makes the caller's `select!` fall back to its timer.
    pub async fn changed(&self) {
        match &self.backend {
            Some(backend) => backend.changed().await,
            None => std::future::pending::<()>().await,
        }
    }

    /// 内核真的接下的监视数。日志里那句「watching N configuration directories」报的是这个数,不是
    /// 请求数:一个不存在的目录、一个抢不到 watch 的目录,都不该被算成「在盯」。
    pub fn count(&self) -> usize {
        self.backend.as_ref().map_or(0, Backend::watched)
    }
}

/// The directories a set of configuration files lives in -- one step of what
/// [`crate::reload::Applier::watch_dirs`] assembles, which it compares against what it armed last to
/// notice that the file list itself grew.
pub fn directories(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut dirs = Vec::new();
    for path in paths {
        // `orbweb.yaml` has `Some("")` as its parent, not `None`: an empty parent is the current
        // directory, which is what a relative `-c orbweb.yaml` actually lives in.
        let dir = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        if seen.insert(dir.to_path_buf()) {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

#[cfg(target_os = "linux")]
mod imp {
    use super::PathBuf;
    use std::ffi::CString;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use tokio::io::unix::AsyncFd;

    /// One `inotify` event is 16 bytes plus the name, so 4 KiB is about a hundred of them; the loop
    /// in [`Backend::changed`] comes back for more when the queue has it.
    const READ_BUF: usize = 4096;

    pub(super) struct Backend {
        fd: AsyncFd<OwnedFd>,
        /// 内核**真的**接下的监视数,不是「我们想盯几个」。不存在的目录(比如没建过的默认 include)
        /// 在 `inotify_add_watch` 那里是要命的,把它算进「watching N configuration directories」那句
        /// 就是报一个做不到的数。
        watched: usize,
    }

    impl Backend {
        /// Everything that can change what a directory holds or what a file in it is, plus the two
        /// signs that the queue itself is in trouble (`Q_OVERFLOW`) or that a watch is gone
        /// (`IGNORED`) -- both of which the caller treats as "check now", because checking is a
        /// handful of `stat`s.
        const MASK: u32 = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_CLOSE_WRITE
            | libc::IN_ATTRIB
            | libc::IN_Q_OVERFLOW
            | libc::IN_IGNORED;

        pub(super) fn new(dirs: &[PathBuf]) -> Option<Self> {
            // SAFETY: `inotify_init1` takes only flags and reports failure as -1.
            let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if raw < 0 {
                log::debug!(
                    "cannot open a configuration watch: {}",
                    io::Error::last_os_error()
                );
                return None;
            }
            // Owned from here, so any failure below closes it.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let mut watched = 0;
            for dir in dirs {
                let Ok(name) = CString::new(dir.as_os_str().as_bytes()) else {
                    // An embedded NUL cannot be a path this process itself opened.
                    continue;
                };
                // SAFETY: a valid descriptor and a NUL-terminated path; a bad pair is a -1.
                if unsafe { libc::inotify_add_watch(fd.as_raw_fd(), name.as_ptr(), Self::MASK) } < 0
                {
                    log::debug!(
                        "cannot watch {} for configuration changes: {}",
                        dir.display(),
                        io::Error::last_os_error()
                    );
                } else {
                    watched += 1;
                }
            }
            if watched == 0 {
                return None;
            }
            // SAFETY: `fd` is moved in and owns the descriptor, so it stays open and keeps the same
            // number for as long as the `AsyncFd` lives. Registering needs a tokio runtime with an
            // IO driver, which is what pingora builds every service runtime with (`enable_all`), and
            // the watcher only ever runs there.
            match unsafe { AsyncFd::register(fd) } {
                Ok(fd) => Some(Backend { fd, watched }),
                Err(error) => {
                    log::debug!("cannot watch the configuration directories: {error}");
                    None
                }
            }
        }

        /// How many of the requested directories the kernel accepted.
        pub(super) fn watched(&self) -> usize {
            self.watched
        }

        pub(super) async fn changed(&self) {
            let mut buf = [0u8; READ_BUF];
            loop {
                let Ok(mut guard) = self.fd.readable().await else {
                    return;
                };
                // SAFETY: reading into a buffer of this length from a non-blocking descriptor.
                let read =
                    unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if read > 0 {
                    guard.clear_ready();
                    return;
                }
                if read == 0 {
                    // Nothing queued although the descriptor said otherwise: wait again.
                    guard.clear_ready();
                    continue;
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EAGAIN) {
                    guard.clear_ready();
                    continue;
                }
                // The queue is done (closed under us, or the per-user limit moved). Stop waiting for
                // events; the poll behind this still reloads.
                log::debug!("configuration watch stopped: {error}");
                return;
            }
        }
    }
}

#[cfg(target_os = "linux")]
use imp::Backend;

#[cfg(not(target_os = "linux"))]
#[derive(Default)]
struct Backend;

#[cfg(not(target_os = "linux"))]
impl Backend {
    fn new(_dirs: &[PathBuf]) -> Option<Self> {
        None
    }

    fn watched(&self) -> usize {
        0
    }

    async fn changed(&self) {
        std::future::pending::<()>().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 一个不存在的目录不该被算成「在盯」:日志里那个数是运维判断「编辑会不会被立刻看见」的依据。
    #[test]
    #[cfg(target_os = "linux")]
    fn a_directory_the_kernel_refuses_is_not_counted_as_watched() {
        let dir = std::env::temp_dir().join(format!("orbweb-fswatch-count-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the directory");
        let missing = dir.join("never-created");
        // 挂监视要 tokio 的 reactor,所以这一步得在 runtime 里跑(和上面那条唤醒测试同样的理由)。
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let events = FileEvents::for_dirs(&[dir.clone(), missing]);
            assert_eq!(events.count(), 1, "两个目录里只有一个存在,内核只会接下一个");
        });
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_directory_is_watched_once_however_many_files_live_in_it() {
        let paths = [
            PathBuf::from("/etc/orbweb/orbweb.yaml"),
            PathBuf::from("/etc/orbweb/conf.d/10-site.yaml"),
            PathBuf::from("/etc/orbweb/conf.d/20-upstreams.yaml"),
            PathBuf::from("/etc/other/fragment.yaml"),
            PathBuf::from("orbweb.yaml"),
        ];
        assert_eq!(
            directories(&paths),
            vec![
                PathBuf::from("/etc/orbweb"),
                PathBuf::from("/etc/orbweb/conf.d"),
                PathBuf::from("/etc/other"),
                PathBuf::from("."),
            ]
        );
    }

    /// A directory nobody can watch leaves the caller with no events, and `changed()` then never
    /// resolves -- which is the caller's signal to fall back to its timer, not an error.
    #[test]
    fn watching_nothing_leaves_the_waiter_asleep() {
        let missing = PathBuf::from("/nonexistent-directory-for-orbweb-tests/orbweb.yaml");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let events = FileEvents::for_dirs(std::slice::from_ref(&missing));
            assert_eq!(events.count(), 0);
            let asleep =
                tokio::time::timeout(std::time::Duration::from_millis(50), events.changed())
                    .await
                    .is_err();
            assert!(asleep, "an empty watch reported a change");
        });
    }

    /// The point of the whole module, on the platform that has the event source: a write that lands
    /// after the watch is up wakes the waiter instead of waiting for the next interval.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_in_a_watched_directory_wakes_the_waiter() {
        let dir = std::env::temp_dir().join(format!("orbweb-fswatch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("orbweb.yaml");
        std::fs::write(&file, "server: {}\n").expect("write");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            // Registering needs the reactor, so the watch goes up inside the runtime -- and before
            // the write, which is the whole point of the test. The watch is on the directory, because
            // that is what the caller hands the backend: `IN_CLOSE_WRITE` for a file in it is what
            // wakes this (`for_paths` was the pre-directory API, and this test is the only thing that
            // still named it -- which it could do unnoticed, since it compiles on Linux only).
            let events = FileEvents::for_dirs(std::slice::from_ref(&dir));
            assert!(
                events.count() > 0,
                "the kernel refused to watch {}",
                dir.display()
            );
            std::fs::write(&file, "server: {threads: 2}\n").expect("rewrite");
            tokio::time::timeout(std::time::Duration::from_secs(10), events.changed())
                .await
                .expect("no wake-up inside 10 seconds");
        });

        std::fs::remove_dir_all(&dir).ok();
    }
}
