// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#[cfg(target_os = "linux")]
use log::{debug, error, info, warn};
use nix::errno::Errno;
#[cfg(target_os = "linux")]
use nix::sys::socket::{self, AddressFamily, Backlog, SockFlag, SockType, UnixAddr};
#[cfg(target_os = "linux")]
use nix::sys::stat;
use nix::{Error, NixPath};
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::io::IoSlice;
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::io::{FromRawFd, IntoRawFd, OwnedFd, RawFd};
#[cfg(target_os = "linux")]
use std::{thread, time};

// Utilities to transfer file descriptors between sockets, e.g. during graceful upgrades.

const MAX_TRANSFER_FDS: usize = 32;

/// Container for open file descriptors and their associated bind addresses.
pub struct Fds {
    map: HashMap<String, RawFd>,
}

impl Fds {
    pub fn new() -> Self {
        Fds {
            map: HashMap::new(),
        }
    }

    pub fn add(&mut self, bind: String, fd: RawFd) {
        self.map.insert(bind, fd);
    }

    pub fn get(&self, bind: &str) -> Option<&RawFd> {
        self.map.get(bind)
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn serialize(&self) -> (Vec<String>, Vec<RawFd>) {
        self.map.iter().map(|(key, val)| (key.clone(), val)).unzip()
    }

    pub fn deserialize(&mut self, binds: Vec<String>, fds: Vec<RawFd>) {
        assert_eq!(binds.len(), fds.len());
        for (bind, fd) in binds.into_iter().zip(fds) {
            self.map.insert(bind, fd);
        }
    }

    pub fn send_to_sock<P>(&self, path: &P) -> Result<usize, Error>
    where
        P: ?Sized + NixPath + std::fmt::Display,
    {
        let (vec_key, vec_fds) = self.serialize();
        let mut ser_buf: [u8; 2048] = [0; 2048];
        let key_bytes =
            vec_key.iter().map(String::len).sum::<usize>() + vec_key.len().saturating_sub(1);
        if vec_fds.len() > MAX_TRANSFER_FDS
            || key_bytes > ser_buf.len()
            || vec_key
                .iter()
                .any(|key| key.is_empty() || key.bytes().any(|b| b.is_ascii_whitespace()))
        {
            return Err(Errno::EMSGSIZE);
        }
        let ser_key_size = serialize_vec_string(&vec_key, &mut ser_buf);
        send_fds_to(vec_fds, &ser_buf[..ser_key_size], path, None)
    }

    pub fn get_from_sock<P>(&mut self, path: &P) -> Result<(), Error>
    where
        P: ?Sized + NixPath + std::fmt::Display,
    {
        let mut de_buf: [u8; 2048] = [0; 2048];
        let (fds, bytes) = get_fds_from(path, &mut de_buf, None)?;
        // SCM_RIGHTS installed these descriptors in this process. Own them before parsing
        // anything, so malformed payloads and mismatched counts cannot leak them.
        let fds = fds
            .into_iter()
            .map(|fd| {
                // SAFETY: each fd was just received and has no other owner here.
                unsafe { OwnedFd::from_raw_fd(fd) }
            })
            .collect();
        self.store_received_fds(fds, &de_buf[..bytes])
    }

    fn store_received_fds(&mut self, fds: Vec<OwnedFd>, payload: &[u8]) -> Result<(), Error> {
        let keys = deserialize_vec_string(payload)?;
        if fds.is_empty() || keys.len() != fds.len() {
            return Err(Errno::EINVAL);
        }
        let mut unique = HashSet::with_capacity(keys.len());
        if keys
            .iter()
            .any(|key| self.map.contains_key(key) || !unique.insert(key))
        {
            return Err(Errno::EINVAL);
        }
        self.deserialize(keys, fds.into_iter().map(IntoRawFd::into_raw_fd).collect());
        Ok(())
    }

    /// Close and remove inherited listening fds whose bind addresses are absent from `keep`.
    ///
    /// An unclaimed `SO_REUSEPORT` socket remains active without an acceptor and can black-hole
    /// connections. Removing it also prevents it from being transferred to the next process.
    /// Returns the addresses removed from the table.
    #[cfg(unix)]
    pub fn close_unclaimed(&mut self, keep: &HashSet<String>) -> Vec<String> {
        let mut closed = Vec::new();
        self.map.retain(|bind, fd| {
            if keep.contains(bind) {
                return true;
            }
            if let Err(e) = nix::unistd::close(*fd) {
                log::warn!(
                    "Failed to close orphaned inherited listening socket fd {fd} ({bind}): {e}"
                );
            }
            closed.push(bind.clone());
            false
        });
        closed
    }
}

fn serialize_vec_string(vec_string: &[String], mut buf: &mut [u8]) -> usize {
    // There are many ways to do this. Serde is probably the way to go
    // But let's start with something simple: space separated strings
    let joined = vec_string.join(" ");
    // TODO: check the buf is large enough
    buf.write(joined.as_bytes()).unwrap()
}

fn deserialize_vec_string(buf: &[u8]) -> Result<Vec<String>, Error> {
    let joined = std::str::from_utf8(buf).map_err(|_| Error::EINVAL)?;
    Ok(joined.split_ascii_whitespace().map(String::from).collect())
}

#[cfg(target_os = "linux")]
pub fn get_fds_from<P>(
    path: &P,
    payload: &mut [u8],
    max_retry: Option<usize>,
) -> Result<(Vec<RawFd>, usize), Error>
where
    P: ?Sized + NixPath + std::fmt::Display,
{
    let max_retry = max_retry.unwrap_or(MAX_RETRY);
    let listen_fd = socket::socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    let unix_addr = UnixAddr::new(path)?;
    // clean up old sock
    match nix::unistd::unlink(path) {
        Ok(()) => {
            debug!("unlink {} done", path);
        }
        Err(e) => {
            // Normal if file does not exist
            debug!("unlink {} failed: {}", path, e);
            // TODO: warn if exist but not able to unlink
        }
    };
    socket::bind(listen_fd.as_raw_fd(), &unix_addr)?;

    // Once bound, remove the socket on every outcome, not only after a successful receive.
    let result = (|| {
        /* sock is created before we change user, need to give permission */
        stat::fchmodat(
            // SAFETY: AT_FDCWD is the POSIX current-directory sentinel, not an owned fd.
            unsafe { BorrowedFd::borrow_raw(libc::AT_FDCWD) },
            path,
            stat::Mode::from_bits_truncate(0o666),
            stat::FchmodatFlags::FollowSymlink,
        )?;

        socket::listen(
            &listen_fd,
            Backlog::new(8).expect("8 is well within SOMAXCONN"),
        )?;

        // One line for the wait itself, so the seconds of silence between `Bootstrap starting` and
        // the outcome belong to something: the retry line inside the loop is `debug` (a successful
        // upgrade waits here too), and without this the operator sees nothing at all while the
        // predecessor is being waited for.
        let budget = RETRY_INTERVAL * (max_retry as u32 + 1);
        info!("Waiting up to {budget:?} for the listening fds from the previous process on {path}");
        let fd = accept_with_retry_timeout(listen_fd.as_raw_fd(), max_retry).map_err(|e| {
            // `Bootstrap failed on error: EAGAIN` was the whole story: an errno that names neither
            // who failed nor doing what. The predecessor *is* alive -- orbweb's own preflight read
            // the pid file and sent it SIGQUIT -- and it sent nothing. A stopped process (SIGSTOP
            // or SIGTSTP) queues that SIGQUIT instead of running its handler, a predecessor still
            // draining sends late, and one told to leave by any signal other than SIGQUIT never
            // sends at all. All three look like this from here, and all three keep serving traffic
            // while this process refuses to start -- which is the fact to say out loud, once.
            error!(
                "No listening fd arrived on {path} within {budget:?} of waiting: {e} -- the \
                 previous process is alive but is not sending: stopped (SIGSTOP/SIGTSTP queues the \
                 SIGQUIT it was sent), still draining, or told to leave with a signal other than \
                 SIGQUIT. It keeps serving meanwhile; this process will not start."
            );
            e
        })?;
        // SAFETY: accept returned a new descriptor with no other owner.
        let conn = unsafe { OwnedFd::from_raw_fd(fd) };

        receive_rights(conn.as_raw_fd(), payload)
    })();
    drop(listen_fd);
    if let Err(e) = nix::unistd::unlink(path) {
        warn!("Failed to remove transfer socket {path}: {e}");
    }
    result
}

#[cfg(target_os = "linux")]
fn receive_rights(conn: RawFd, payload: &mut [u8]) -> Result<(Vec<RawFd>, usize), Error> {
    // usize alignment is sufficient for Linux cmsghdr and SCM_RIGHTS data.
    const WORDS: usize = std::mem::size_of::<libc::cmsghdr>()
        .div_ceil(std::mem::size_of::<usize>())
        + (MAX_TRANSFER_FDS * std::mem::size_of::<RawFd>()).div_ceil(std::mem::size_of::<usize>());
    let mut control = [0usize; WORDS];
    let mut iov = libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: payload.len(),
    };
    // SAFETY: a zeroed msghdr is valid, and the pointers below refer to live, writable buffers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&control);
    // SAFETY: msg and its buffers remain valid for the duration of recvmsg.
    let bytes = unsafe { libc::recvmsg(conn, &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if bytes < 0 {
        return Err(Errno::last());
    }

    // Linux may install some rights even with MSG_CTRUNC. nix's cmsgs() refuses to
    // iterate such a message, so walk the kernel-produced headers to own every fd
    // before checking the flags. The kernel supplies aligned, complete headers here.
    let mut fds = Vec::new();
    // SAFETY: the kernel filled msg and control through recvmsg; CMSG_FIRSTHDR checks
    // the available header length. CMSG_NXTHDR checks the next header against it.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    while !header.is_null() {
        // SAFETY: header is a complete, aligned header returned by CMSG_FIRSTHDR/NXTHDR.
        let cmsg = unsafe { &*header };
        let header_len = unsafe { libc::CMSG_LEN(0) } as usize;
        let offset = header as usize - control.as_ptr() as usize;
        let length = cmsg.cmsg_len as usize;
        if length < header_len || length > msg.msg_controllen - offset {
            return Err(Errno::EINVAL);
        }
        if cmsg.cmsg_level == libc::SOL_SOCKET && cmsg.cmsg_type == libc::SCM_RIGHTS {
            let data_len = length - header_len;
            if data_len % std::mem::size_of::<RawFd>() != 0 {
                return Err(Errno::EINVAL);
            }
            // SAFETY: validated cmsg length bounds the rights array; the kernel has
            // installed each distinct descriptor and no other owner exists here.
            let data = unsafe { libc::CMSG_DATA(header).cast::<RawFd>() };
            for i in 0..data_len / std::mem::size_of::<RawFd>() {
                let fd = unsafe { data.add(i).read_unaligned() };
                fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
        header = unsafe { libc::CMSG_NXTHDR(&msg, header) };
    }
    if msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0 {
        return Err(Errno::EMSGSIZE);
    }
    Ok((
        fds.into_iter().map(IntoRawFd::into_raw_fd).collect(),
        bytes as usize,
    ))
}

#[cfg(not(target_os = "linux"))]
pub fn get_fds_from<P>(
    _path: &P,
    _payload: &mut [u8],
    _max_retry: Option<usize>,
) -> Result<(Vec<RawFd>, usize), Error>
where
    P: ?Sized + NixPath + std::fmt::Display,
{
    log::error!("Upgrade is not currently supported outside of Linux platforms");
    Err(Errno::ECONNREFUSED)
}

#[cfg(target_os = "linux")]
const MAX_RETRY: usize = 5;
#[cfg(target_os = "linux")]
const RETRY_INTERVAL: time::Duration = time::Duration::from_secs(1);

#[cfg(target_os = "linux")]
fn accept_with_retry_timeout(listen_fd: i32, max_retry: usize) -> Result<i32, Error> {
    let mut retried = 0;
    loop {
        match socket::accept4(listen_fd, SockFlag::SOCK_CLOEXEC) {
            Ok(fd) => return Ok(fd),
            Err(e) => {
                if retried > max_retry {
                    return Err(e);
                }
                match e {
                    Errno::EAGAIN => {
                        // The normal state of this listener while the old process has not handed
                        // over yet: `--upgrade` binds and accepts before the predecessor is told to
                        // send, so "nothing arrived this second" is what waiting looks like, and it
                        // is said once per second for five seconds on every successful upgrade. The
                        // failure an operator needs is the terminal one, and it is not lost: giving
                        // up returns `Err`, which `load_fds`' caller writes as
                        // `Bootstrap failed on error: …, exiting.` before `exit(1)`
                        // (`bootstrap_services.rs`). Measured: 16 of these in 24 hours on a host
                        // whose upgrades all succeeded.
                        debug!("No incoming socket transfer, sleep {RETRY_INTERVAL:?} and try again");
                        retried += 1;
                        thread::sleep(RETRY_INTERVAL);
                    }
                    _ => {
                        // A real error on the handover socket, and this attempt is the last one
                        // this arm will make: `Err` goes to `load_fds`, which reports and exits.
                        error!("Error accepting socket transfer: {e}");
                        return Err(e);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub fn send_fds_to<P>(
    fds: Vec<RawFd>,
    payload: &[u8],
    path: &P,
    max_retry: Option<usize>,
) -> Result<usize, Error>
where
    P: ?Sized + NixPath + std::fmt::Display,
{
    let max_retry = max_retry.unwrap_or(MAX_RETRY);
    const MAX_NONBLOCKING_POLLS: usize = 20;
    const NONBLOCKING_POLL_INTERVAL: time::Duration = time::Duration::from_millis(500);

    let send_fd = socket::socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    let unix_addr = UnixAddr::new(path)?;
    let mut retried = 0;
    let mut nonblocking_polls = 0;

    let conn_result: Result<usize, Error> = loop {
        match socket::connect(send_fd.as_raw_fd(), &unix_addr) {
            Ok(_) => break Ok(0),
            Err(e) => match e {
                /* If the new process hasn't created the upgrade sock we'll get an ENOENT.
                ECONNREFUSED may happen if the sock wasn't cleaned up
                and the old process tries sending before the new one is listening.
                EACCES may happen if connect() happen before the correct permission is set */
                Errno::ENOENT | Errno::ECONNREFUSED | Errno::EACCES => {
                    /*the server is not ready yet*/
                    retried += 1;
                    if retried > max_retry {
                        error!(
                            "Max retry: {} reached. Giving up sending socket to: {}, error: {:?}",
                            max_retry, path, e
                        );
                        break Err(e);
                    }
                    warn!("server not ready, will try again in {RETRY_INTERVAL:?}");
                    thread::sleep(RETRY_INTERVAL);
                }
                /* handle nonblocking IO */
                Errno::EINPROGRESS => {
                    nonblocking_polls += 1;
                    if nonblocking_polls >= MAX_NONBLOCKING_POLLS {
                        error!("Connect() not ready after retries when sending socket to: {path}",);
                        break Err(e);
                    }
                    warn!("Connect() not ready, will try again in {NONBLOCKING_POLL_INTERVAL:?}",);
                    thread::sleep(NONBLOCKING_POLL_INTERVAL);
                }
                _ => {
                    error!("Error sending socket to: {path}, error: {e:?}");
                    break Err(e);
                }
            },
        }
    };

    let result = match conn_result {
        Ok(_) => {
            let io_vec = [IoSlice::new(payload); 1];
            let scm = socket::ControlMessage::ScmRights(fds.as_slice());
            let cmsg = [scm; 1];
            loop {
                match socket::sendmsg(
                    send_fd.as_raw_fd(),
                    &io_vec,
                    &cmsg,
                    socket::MsgFlags::empty(),
                    None::<&UnixAddr>,
                ) {
                    Ok(result) if result == payload.len() => break Ok(result),
                    Ok(_) => break Err(Errno::EMSGSIZE),
                    Err(e) => match e {
                        /* handle nonblocking IO */
                        Errno::EAGAIN => {
                            nonblocking_polls += 1;
                            if nonblocking_polls >= MAX_NONBLOCKING_POLLS {
                                error!(
                                    "Sendmsg() not ready after retries when sending socket to: {}",
                                    path
                                );
                                break Err(e);
                            }
                            warn!(
                                "Sendmsg() not ready, will try again in {:?}",
                                NONBLOCKING_POLL_INTERVAL
                            );
                            thread::sleep(NONBLOCKING_POLL_INTERVAL);
                        }
                        _ => break Err(e),
                    },
                }
            }
        }
        Err(_) => conn_result,
    };

    drop(send_fd);
    result
}

#[cfg(not(target_os = "linux"))]
pub fn send_fds_to<P>(
    _fds: Vec<RawFd>,
    _payload: &[u8],
    _path: &P,
    _max_retry: Option<usize>,
) -> Result<usize, Error>
where
    P: ?Sized + NixPath + std::fmt::Display,
{
    Ok(0)
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;
    use log::{debug, error};
    use nix::fcntl;

    fn init_log() {
        let _ = env_logger::builder().is_test(true).try_init();
    }

    #[test]
    fn test_add_get() {
        init_log();
        let mut fds = Fds::new();
        let key = "1.1.1.1:80".to_string();
        fds.add(key.clone(), 128);
        assert_eq!(128, *fds.get(&key).unwrap());
    }

    #[test]
    fn test_table_serde() {
        init_log();
        let mut fds = Fds::new();
        let key1 = "1.1.1.1:80".to_string();
        fds.add(key1.clone(), 128);
        let key2 = "1.1.1.1:443".to_string();
        fds.add(key2.clone(), 129);

        let (k, v) = fds.serialize();
        let mut fds2 = Fds::new();
        fds2.deserialize(k, v);

        assert_eq!(128, *fds2.get(&key1).unwrap());
        assert_eq!(129, *fds2.get(&key2).unwrap());
    }

    #[test]
    fn test_vec_string_serde() {
        init_log();
        let vec_str: Vec<String> = vec!["aaaa".to_string(), "bbb".to_string()];
        let mut ser_buf: [u8; 1024] = [0; 1024];
        let size = serialize_vec_string(&vec_str, &mut ser_buf);
        let de_vec_string = deserialize_vec_string(&ser_buf[..size]).unwrap();
        assert_eq!(de_vec_string.len(), 2);
        assert_eq!(de_vec_string[0], "aaaa");
        assert_eq!(de_vec_string[1], "bbb");
    }

    #[test]
    fn oversized_transfer_is_rejected_before_connecting() {
        let mut fds = Fds::new();
        fds.add("x".repeat(2049), 0);
        assert_eq!(fds.send_to_sock("/unused"), Err(Errno::EMSGSIZE));

        let mut fds = Fds::new();
        for n in 0..=MAX_TRANSFER_FDS {
            fds.add(n.to_string(), 0);
        }
        assert_eq!(fds.send_to_sock("/unused"), Err(Errno::EMSGSIZE));
    }

    #[test]
    fn duplicate_existing_key_leaves_original_open() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        let (mut original_peer, original) = UnixStream::pair().unwrap();
        let (mut received_peer, received) = UnixStream::pair().unwrap();
        original_peer.set_nonblocking(true).unwrap();
        received_peer.set_nonblocking(true).unwrap();
        let mut fds = Fds::new();
        fds.add("same".into(), original.into_raw_fd());
        assert_eq!(
            fds.store_received_fds(vec![OwnedFd::from(received)], b"same"),
            Err(Errno::EINVAL)
        );
        assert_eq!(received_peer.read(&mut [0u8; 1]).unwrap(), 0);
        assert!(
            matches!(original_peer.read(&mut [0u8; 1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
        );
        fds.close_unclaimed(&HashSet::new());
        assert_eq!(original_peer.read(&mut [0u8; 1]).unwrap(), 0);
    }

    #[test]
    fn invalid_received_metadata_closes_all_descriptors() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        for payload in [&b"\xff"[..], &b"one"[..], &b"same same"[..]] {
            let (mut peer_a, fd_a) = UnixStream::pair().unwrap();
            let (mut peer_b, fd_b) = UnixStream::pair().unwrap();
            peer_a.set_nonblocking(true).unwrap();
            peer_b.set_nonblocking(true).unwrap();
            let fds = vec![OwnedFd::from(fd_a), OwnedFd::from(fd_b)];
            let mut table = Fds::new();
            assert_eq!(table.store_received_fds(fds, payload), Err(Errno::EINVAL));
            assert!(table.is_empty());
            assert_eq!(peer_a.read(&mut [0u8; 1]).unwrap(), 0);
            assert_eq!(peer_b.read(&mut [0u8; 1]).unwrap(), 0);
        }
        assert_eq!(
            Fds::new().store_received_fds(Vec::new(), b""),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn truncated_control_message_closes_received_descriptors() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        let (sender, receiver) = UnixStream::pair().unwrap();
        let mut peers = Vec::new();
        let mut originals = Vec::new();
        for _ in 0..33 {
            let (peer, original) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            peers.push(peer);
            originals.push(original);
        }
        let raw: Vec<_> = originals.iter().map(AsRawFd::as_raw_fd).collect();
        socket::sendmsg::<UnixAddr>(
            sender.as_raw_fd(),
            &[IoSlice::new(b"x")],
            &[socket::ControlMessage::ScmRights(&raw)],
            socket::MsgFlags::empty(),
            None,
        )
        .unwrap();
        drop(originals);
        assert_eq!(
            receive_rights(receiver.as_raw_fd(), &mut [0u8; 1]),
            Err(Errno::EMSGSIZE)
        );
        for mut peer in peers {
            assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0);
        }
    }

    #[test]
    fn test_send_receive_fds() {
        init_log();
        let dumb_fd = socket::socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )
        .unwrap();

        // receiver need to start in another thread since it is blocking
        let child = thread::spawn(move || {
            let mut buf: [u8; 32] = [0; 32];
            let (fds, bytes) =
                get_fds_from("/tmp/pingora_fds_receive.sock", &mut buf, None).unwrap();
            debug!("{:?}", fds);
            assert_eq!(1, fds.len());
            assert_eq!(32, bytes);
            assert_eq!(1, buf[0]);
            assert_eq!(1, buf[31]);
        });

        let fds = vec![dumb_fd.as_raw_fd()];
        let buf: [u8; 128] = [1; 128];
        match send_fds_to(fds, &buf, "/tmp/pingora_fds_receive.sock", None) {
            Ok(sent) => {
                assert!(sent > 0);
            }
            Err(e) => {
                error!("{:?}", e);
                panic!()
            }
        }

        child.join().unwrap();
    }

    /// How many fds in this process refer to a unix socket bound to `path`.
    ///
    /// Reads the socket inodes bound to `path` from /proc/net/unix, then scans
    /// /proc/self/fd for descriptors pointing at them. Filtering by path keeps this
    /// unaffected by unrelated descriptors opened by tests running in parallel.
    fn unix_socket_fds_bound_to(path: &str) -> usize {
        let unix = std::fs::read_to_string("/proc/net/unix").unwrap();
        let inodes: HashSet<&str> = unix
            .lines()
            .filter_map(|line| {
                let mut cols = line.split_whitespace();
                let inode = cols.nth(6)?;
                (cols.next() == Some(path)).then_some(inode)
            })
            .collect();
        if inodes.is_empty() {
            return 0;
        }
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| {
                target
                    .to_str()
                    .and_then(|t| t.strip_prefix("socket:["))
                    .and_then(|t| t.strip_suffix(']'))
                    .is_some_and(|inode| inodes.contains(inode))
            })
            .count()
    }

    #[test]
    fn test_receive_does_not_leak_fds() {
        init_log();
        const SOCK: &str = "/tmp/pingora_fds_receive3.sock";

        let dumb_fd = socket::socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )
        .unwrap();

        // receiver need to start in another thread since it is blocking
        let child = thread::spawn(move || {
            let mut buf: [u8; 32] = [0; 32];
            let (fds, _) = get_fds_from(SOCK, &mut buf, None).unwrap();
            assert_eq!(1, fds.len());

            // The received listener is kept for the lifetime of the process, so it must
            // not be inherited by unrelated children across exec().
            let flags = fcntl::fcntl(
                // SAFETY: the fd was just received and stays open for this call.
                unsafe { BorrowedFd::borrow_raw(fds[0]) },
                fcntl::FcntlArg::F_GETFD,
            )
            .unwrap();
            assert!(
                fcntl::FdFlag::from_bits_truncate(flags).contains(fcntl::FdFlag::FD_CLOEXEC),
                "fd received over SCM_RIGHTS is missing FD_CLOEXEC"
            );

            // The accepted connection is only needed during the transfer itself.
            assert_eq!(
                0,
                unix_socket_fds_bound_to(SOCK),
                "the accepted transfer socket was left open"
            );

            // Don't leak the descriptors this test just received.
            for fd in fds {
                // SAFETY: received over SCM_RIGHTS just above and not owned anywhere else.
                drop(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        });

        let fds = vec![dumb_fd.as_raw_fd()];
        let buf: [u8; 32] = [1; 32];
        send_fds_to(fds, &buf, SOCK, None).unwrap();

        child.join().unwrap();
    }

    #[test]
    fn test_serde_via_socket() {
        init_log();
        let mut fds = Fds::new();
        let key1 = "1.1.1.1:80".to_string();
        let dumb_fd1 = socket::socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )
        .unwrap();
        fds.add(key1.clone(), dumb_fd1.as_raw_fd());
        let key2 = "1.1.1.1:443".to_string();
        let dumb_fd2 = socket::socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )
        .unwrap();
        fds.add(key2.clone(), dumb_fd2.as_raw_fd());

        let child = thread::spawn(move || {
            let mut fds2 = Fds::new();
            fds2.get_from_sock("/tmp/pingora_fds_receive2.sock")
                .unwrap();
            assert!(*fds2.get(&key1).unwrap() > 0);
            assert!(*fds2.get(&key2).unwrap() > 0);
        });

        fds.send_to_sock("/tmp/pingora_fds_receive2.sock").unwrap();
        child.join().unwrap();
    }

    #[test]
    fn test_send_fds_to_respects_configurable_timeout() {
        init_log();
        use std::time::Instant;

        let dumb_fd = socket::socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )
        .unwrap();

        let fds = vec![dumb_fd.as_raw_fd()];
        let buf: [u8; 32] = [1; 32];

        // Try to send with a custom max_retries of 2
        let start = Instant::now();
        let result = send_fds_to(fds, &buf, "/tmp/pingora_test_config_send.sock", Some(2));
        let elapsed = start.elapsed();

        // Should fail after 2 retries with RETRY_INTERVAL (1 second) between each
        // Total time should be approximately 2 seconds
        assert!(result.is_err());
        assert!(
            elapsed.as_secs() >= 2,
            "Expected at least 2 seconds, got {:?}",
            elapsed
        );
        assert!(
            elapsed.as_secs() < 4,
            "Expected less than 4 seconds, got {:?}",
            elapsed
        );
    }

    #[test]
    fn test_get_fds_from_respects_configurable_timeout() {
        init_log();
        use std::time::Instant;

        let mut buf: [u8; 32] = [0; 32];

        // Try to receive with a custom max_retries of 2
        let start = Instant::now();
        let result = get_fds_from("/tmp/pingora_test_config_receive.sock", &mut buf, Some(2));
        let elapsed = start.elapsed();

        // Should fail after 2 retries with RETRY_INTERVAL (1 second) between each
        // Total time should be approximately 2 seconds
        assert!(result.is_err());
        assert!(
            elapsed.as_secs() >= 2,
            "Expected at least 2 seconds, got {:?}",
            elapsed
        );
        assert!(
            elapsed.as_secs() < 4,
            "Expected less than 4 seconds, got {:?}",
            elapsed
        );
    }
}

#[cfg(all(test, unix))]
mod close_unclaimed_tests {
    use super::Fds;
    use std::collections::HashSet;
    use std::io::{ErrorKind, Read};
    use std::os::unix::io::{FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    // Closure is observed by reading the other end of a socket pair, which
    // reports end-of-file exactly when its peer is gone. Checking the descriptor
    // *number* would be racy: numbers are process-wide and reassigned
    // lowest-free-first, so a concurrent test in this binary can be handed the
    // number just closed and make it valid again first. Observing ends are
    // non-blocking, so a descriptor that wrongly stayed open fails an assertion
    // rather than hanging.
    //
    // A second owning handle would turn a wrongly closed descriptor into an I/O
    // safety abort of the whole binary, so `Fds` gets raw numbers.

    #[test]
    fn closes_only_unclaimed_fds() {
        let (mut keep_peer, keep_local) = UnixStream::pair().unwrap();
        let (mut drop_peer, drop_local) = UnixStream::pair().unwrap();
        keep_peer.set_nonblocking(true).unwrap();
        drop_peer.set_nonblocking(true).unwrap();
        let keep_fd = keep_local.into_raw_fd();

        let mut fds = Fds::new();
        fds.add("127.0.0.1:80".to_string(), keep_fd);
        fds.add("127.0.0.1:9090".to_string(), drop_local.into_raw_fd());

        let keep: HashSet<String> = ["127.0.0.1:80".to_string()].into_iter().collect();
        let closed = fds.close_unclaimed(&keep);

        assert_eq!(closed, vec!["127.0.0.1:9090".to_string()]);
        assert_eq!(*fds.get("127.0.0.1:80").unwrap(), keep_fd);
        assert!(fds.get("127.0.0.1:9090").is_none());

        // Dropping the map entry is not enough: the descriptor itself has to be
        // closed, which is the leak this function exists to prevent.
        assert!(
            matches!(drop_peer.read(&mut [0u8; 1]), Ok(0)),
            "the unclaimed descriptor was not closed"
        );
        assert!(
            matches!(keep_peer.read(&mut [0u8; 1]), Err(e) if e.kind() == ErrorKind::WouldBlock),
            "the claimed descriptor was closed"
        );

        // `Fds` does not close on drop.
        // SAFETY: asserted open just above, and no other owner remains.
        drop(unsafe { OwnedFd::from_raw_fd(keep_fd) });
    }

    #[test]
    fn empty_keep_set_closes_everything() {
        let (mut peer, local) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();

        let mut fds = Fds::new();
        fds.add("127.0.0.1:9090".to_string(), local.into_raw_fd());

        let closed = fds.close_unclaimed(&HashSet::new());

        assert_eq!(closed, vec!["127.0.0.1:9090".to_string()]);
        assert!(fds.is_empty());
        assert!(
            matches!(peer.read(&mut [0u8; 1]), Ok(0)),
            "the unclaimed descriptor was not closed"
        );
    }
}
