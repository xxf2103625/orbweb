/* 给一棵目录树里的文件操作注入固定延迟:慢盘形状的替身。
 *
 * NFS 这类网络盘的代价是「每个 op 一个往返」,不是「带宽不够」;所以这里按 op 计数,
 * 每个 op 睡 ORBWEB_IO_DELAY_US 微秒。命中规则:路径里含 ORBWEB_SLOW_MARKER,或者
 * 它是从一个已判定为慢的目录 fd 往下打开的(orbweb 的安全打开是按路径分量逐段 openat,
 * 后面的分量都是相对路径,只能靠 dirfd 认)。
 *
 * 只拦 openat / fstat / read 这一族 —— orbweb 的静态热路径每发就是 openat + fstat + read
 * (WORKLOG 6.2 第四轮数过系统调用),页缓存命中时也只有这三个。
 *
 * 编译与用法见 tmp/static_slow_ab.sh。
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

#define MAXFD 8192

static unsigned char slow_fd[MAXFD];
static long delay_us = -1;
static const char *marker = NULL;

static void setup(void) {
    if (delay_us != -1)
        return;
    const char *d = getenv("ORBWEB_IO_DELAY_US");
    delay_us = d ? atol(d) : 0;
    marker = getenv("ORBWEB_SLOW_MARKER");
}

static void nap(void) {
    struct timespec ts;
    ts.tv_sec = delay_us / 1000000;
    ts.tv_nsec = (delay_us % 1000000) * 1000L;
    nanosleep(&ts, NULL);
}

static int slow_here(const char *path, int dirfd) {
    if (delay_us <= 0)
        return 0;
    if (path && marker && strstr(path, marker))
        return 1;
    return dirfd >= 0 && dirfd < MAXFD && slow_fd[dirfd];
}

static int keep(int fd, int slow) {
    if (fd >= 0 && fd < MAXFD)
        slow_fd[fd] = (unsigned char)slow;
    return fd;
}

static void *real(const char *name) {
    void *fn = dlsym(RTLD_NEXT, name);
    return fn;
}

/* open 与 openat 的形状不一样,函数指针也不能共用一份:把 AT_FDCWD 塞给 open(path, flags, mode)
 * 会让参数整体错一格,`cat` 立刻 EFAULT(aarch64 上实测如此)。 */
typedef int (*open_at_fn)(int, const char *, int, ...);
typedef int (*open_fn)(const char *, int, ...);
typedef ssize_t (*read_fn)(int, void *, size_t);

static int open_via_at(int dirfd, const char *path, int flags, mode_t mode, const char *which) {
    open_at_fn fn = (open_at_fn)real(which);
    int slow = slow_here(path, dirfd);
    int fd = fn(dirfd, path, flags, mode);
    if (slow && fd >= 0)
        nap();
    return keep(fd, slow);
}

static int open_via_path(const char *path, int flags, mode_t mode, const char *which) {
    open_fn fn = (open_fn)real(which);
    int slow = slow_here(path, -1);
    int fd = fn(path, flags, mode);
    if (slow && fd >= 0)
        nap();
    return keep(fd, slow);
}

/* mode 只能在变参函数自己那里取(va_start 要认得它所在函数的最后一个具名参数),所以这一小段
 * 在四个入口各写一遍。 */
int openat(int dirfd, const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    setup();
    return open_via_at(dirfd, path, flags, mode, "openat");
}

int openat64(int dirfd, const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    setup();
    return open_via_at(dirfd, path, flags, mode, "openat64");
}

int open(const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    setup();
    return open_via_path(path, flags, mode, "open");
}

int open64(const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    setup();
    return open_via_path(path, flags, mode, "open64");
}

ssize_t read(int fd, void *buf, size_t count) {
    read_fn fn = (read_fn)real("read");
    setup();
    if (fd >= 0 && fd < MAXFD && slow_fd[fd])
        nap();
    return fn(fd, buf, count);
}

ssize_t pread64(int fd, void *buf, size_t count, off_t offset) {
    ssize_t (*fn)(int, void *, size_t, off_t) = real("pread64");
    setup();
    if (fd >= 0 && fd < MAXFD && slow_fd[fd])
        nap();
    return fn(fd, buf, count, offset);
}

ssize_t readv(int fd, const struct iovec *iov, int iovcnt) {
    ssize_t (*fn)(int, const struct iovec *, int) = real("readv");
    setup();
    if (fd >= 0 && fd < MAXFD && slow_fd[fd])
        nap();
    return fn(fd, iov, iovcnt);
}

int fstat(int fd, struct stat *buf) {
    int (*fn)(int, struct stat *) = real("fstat");
    setup();
    if (fd >= 0 && fd < MAXFD && slow_fd[fd])
        nap();
    return fn(fd, buf);
}

int fstat64(int fd, struct stat64 *buf) {
    int (*fn)(int, struct stat64 *) = real("fstat64");
    setup();
    if (fd >= 0 && fd < MAXFD && slow_fd[fd])
        nap();
    return fn(fd, buf);
}

int close(int fd) {
    int (*fn)(int) = real("close");
    if (fd >= 0 && fd < MAXFD)
        slow_fd[fd] = 0;
    return fn(fd);
}
