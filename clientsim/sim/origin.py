#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""可控源站:给反向代理(orbweb)当后端,故意做出「正常后端不会做」的行为。

为什么这么写:
- 每个连接一个线程(ThreadingHTTPServer),这样 /stall 这类故意不回复、
  /stall-read 这类故意不读请求体的端点不会拖垮别的连接。
- 绕开 BaseHTTPRequestHandler 的 rfile/wfile,直接用裸 socket 收发:
  测试里「谁先关连接、写了几个字节」必须精确,缓冲会让 EOF 读不到、
  让写失败晚一拍,代理的行为就观察不准了。
- 读请求头时每次只 recv(4096),尽量不把请求体一起吞进来:
  /early-413 需要「一个体字节都不读」就把连接关掉,客户端下一次写才会看到 RST。
- /ws 升级隧道:回 101 之后这条连接就不再是 HTTP,直接裸 socket 双向透传字节。
  所以回 101 必须绕开 send_head(它总会补一个 Connection 头),回显循环也绝不回头
  再按 HTTP 解析剩余字节;升级判定只看 Upgrade 非空 + Connection 含 upgrade。
- /think 装成「还在算」的源站:睡 secs 秒才回响应,期间每 0.2s 探一次对端。代理在客户端
  撤走时应当把上游这条链路一起掐掉,这一探就能看到 EOF/复位 —— 源站没在写的时候本来察觉不到
  对端走了,所以「客户端走了、上游有没有断」必须靠这一探测才量得到(/drip 那种一直在写的
  端点只能证明「下一次写会失败」)。

输出约定:信息走 stdout(ready/stopped),访问记录走 --log(默认 stderr),
gone/early413 这类「对端提前离开」的观察行一定写 stderr。
gone/done/upgrade 这类观察行都带 target=<请求目标>:同一个端点连打多发时,断言要能认出
是自己那一发留下的行(/drip?…&k=01 这种带标记的 query 就是为这个)。
"""

import argparse
import os
import signal
import socket
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import unquote_plus

MAX_HEAD = 128 * 1024          # 请求头上限,防止被人拿超长头把内存吃掉
MAX_BIG = 256 * 1024 * 1024    # /big 单次最多给这么多字节
MAX_WS = 64 * 1024             # /ws 升级后最多回显这么多字节


def secs(x: float) -> str:
    """时长统一按小数秒打印。"""
    return f"{x:.2f}"


class Log:
    """访问记录 + 观察行;多线程写,加锁。"""

    def __init__(self, path: str | None):
        self.lock = threading.Lock()
        self.f = None
        if path:
            self.f = open(path, "a", encoding="utf-8", buffering=1)

    def access(self, msg: str) -> None:
        # 有 --log 就进文件,否则进 stderr;只写一份,免得 grep 重复
        with self.lock:
            if self.f is not None:
                self.f.write(msg + "\n")
                self.f.flush()
            else:
                sys.stderr.write(msg + "\n")
                sys.stderr.flush()

    def note(self, msg: str) -> None:
        # gone/early413 这类行主 agent 固定从 stderr 读,所以 stderr 必写;
        # 有 --log 时再往文件补一份,方便事后翻。
        sys.stderr.write(msg + "\n")
        sys.stderr.flush()
        if self.f is not None:
            with self.lock:
                self.f.write(msg + "\n")
                self.f.flush()

    def close(self) -> None:
        if self.f is not None:
            try:
                self.f.close()
            except OSError:
                pass


class Req:
    __slots__ = ("method", "target", "path", "query", "proto", "headers", "prelude", "raw_head")

    def __init__(self):
        self.method = ""
        self.target = ""
        self.path = ""
        self.query = ""
        self.proto = "HTTP/1.1"
        self.headers = {}
        self.prelude = b""      # 读头时多吞进来的体字节,读体时必须先吃掉
        self.raw_head = b""

    def h(self, name: str, default: str = "") -> str:
        return self.headers.get(name.lower(), default)


def parse_query(q: str) -> dict:
    out = {}
    for part in q.split("&"):
        if not part:
            continue
        k, _, v = part.partition("=")
        out[unquote_plus(k)] = unquote_plus(v)
    return out


def pint(qs: dict, name: str, default: int) -> int:
    try:
        return int(qs.get(name, str(default)))
    except ValueError:
        return default


class Body:
    """按需从裸 socket 取字节的缓冲;prelude 优先。"""

    def __init__(self, sock: socket.socket, prelude: bytes):
        self.sock = sock
        self.buf = bytearray(prelude)

    def fill(self, timeout: float) -> bool:
        """读一块数据进缓冲;False = 对端已 EOF。超时/复位等异常抛给调用方。"""
        self.sock.settimeout(timeout)
        data = self.sock.recv(65536)
        if not data:
            return False
        self.buf += data
        return True

    def readline(self, timeout: float, limit: int = 64 * 1024) -> bytes | None:
        """返回不含 CRLF 的一行;None = EOF。"""
        while True:
            i = self.buf.find(b"\r\n")
            if i >= 0:
                line = bytes(self.buf[:i])
                del self.buf[: i + 2]
                return line
            j = self.buf.find(b"\n")
            if j >= 0:  # 容忍裸 LF 分行
                line = bytes(self.buf[:j])
                del self.buf[: j + 1]
                return line
            if len(self.buf) > limit:
                raise ValueError("line too long")
            if not self.fill(timeout):
                rest = bytes(self.buf)
                self.buf.clear()
                return rest if rest else None

    def readn(self, n: int, timeout: float) -> bytes:
        """读满 n 字节;EOF 抛 ConnectionResetError(调用方按「对端走了」处理)。"""
        while len(self.buf) < n:
            if not self.fill(timeout):
                raise ConnectionResetError("eof while reading body")
        data = bytes(self.buf[:n])
        del self.buf[:n]
        return data


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "sim-origin/1.0"
    sys_version = ""
    disable_nagle_algorithm = True  # /drip 的节奏要准,别被 Nagle 攒包

    # 由 main() 注入
    log_obj: Log = None
    idle_timeout = 120.0
    body_timeout = 60.0
    write_timeout = 120.0

    def log_message(self, *args) -> None:  # 关掉默认访问日志,自己写
        pass

    def tag(self, req: Req) -> str:
        """观察行带上请求目标,便于把某一发的 gone/done 认出来。"""
        return f" target={(req.target or req.path or '?')[:96]}"

    def peer_gone(self) -> str:
        """非阻塞看一眼对端:撤了返回 `eof`/异常名,还在返回空串。

        只给「请求体已经读完」的端点用(/think)—— 有体的时候这一眼会把真的体字节吃掉。
        """
        sock = self.request
        try:
            sock.settimeout(0.0)
            data = sock.recv(1)
        except (BlockingIOError, InterruptedError):
            return ""
        except OSError as e:  # noqa: BLE001 - 复位/断连都算「对端走了」
            return type(e).__name__
        finally:
            sock.settimeout(self.idle_timeout)
        return "eof" if data == b"" else ""

    # ---------- 连接主循环 ----------
    def handle(self) -> None:
        sock = self.request
        # 基类只在 parse_request() 里初始化这个标志,我们不走那条路,自己来
        self.close_connection = False
        carry = b""  # 上一个请求没吃完的字节:pipelining 时就是下一条请求
        try:
            while True:
                req = self.read_request(carry)
                if req is None:
                    return
                carry = self.serve_one(req)
                if self.close_connection:
                    return
        finally:
            try:
                sock.close()
            except OSError:
                pass

    def finish(self) -> None:
        # socket 已在 handle() 里关过,基类的 flush 必然失败,吞掉
        try:
            self.wfile.flush()
        except Exception:
            pass

    def read_request(self, carry: bytes = b"") -> Req | None:
        """读请求行+头;None 表示连接该结束了(EOF/空闲超时/坏请求)。
        carry 是上一次读多出来的字节,必须接在前面,否则 pipeline 的后续请求会丢。"""
        sock = self.request
        sock.settimeout(self.idle_timeout)
        buf = bytearray(carry)
        while True:
            i = buf.find(b"\r\n\r\n")
            if i >= 0:
                break
            if len(buf) > MAX_HEAD:
                self.log_obj.note("bad_request reason=head_too_large")
                self.close_connection = True
                return None
            try:
                # 小步读:别把请求体一起吞掉(见文件头说明)
                chunk = sock.recv(4096)
            except (TimeoutError, socket.timeout):
                return None
            except (ConnectionResetError, BrokenPipeError, OSError):
                return None
            if not chunk:
                return None
            buf += chunk
        i = buf.find(b"\r\n\r\n")
        head = bytes(buf[:i])
        req = Req()
        req.prelude = bytes(buf[i + 4:])
        req.raw_head = head
        lines = head.split(b"\r\n")
        while lines and not lines[0].strip():  # 容忍前导空行
            lines.pop(0)
        if not lines:
            self.close_connection = True
            return None
        try:
            m, target, proto = lines[0].decode("latin-1").split(" ", 2)
        except ValueError:
            self.log_obj.note(f"bad_request reason=request_line line={lines[0][:60]!r}")
            self.close_connection = True
            return None
        req.method, req.target, req.proto = m.upper(), target, proto
        path = target
        if path.startswith("http://") or path.startswith("https://"):
            # 绝对形式(代理转发常见),只取 path?query
            rest = path.split("://", 1)[1]
            slash = rest.find("/")
            path = rest[slash:] if slash >= 0 else "/"
        elif path.startswith("/"):
            pass
        # * 或非法形式保持原样,后面按 404 处理
        p, _, q = path.partition("?")
        req.path, req.query = p, q
        for ln in lines[1:]:
            if not ln:
                continue
            k, _, v = ln.decode("latin-1").partition(":")
            k = k.strip().lower()
            v = v.strip()
            if k in req.headers:  # 重复头合并,回显时看得见
                req.headers[k] = req.headers[k] + ", " + v
            else:
                req.headers[k] = v
        # 连接复用判定
        conn = req.h("connection").lower()
        if req.proto == "HTTP/1.0":
            self.close_connection = "keep-alive" not in conn
        else:
            self.close_connection = "close" in conn
        return req

    # ---------- 发送 ----------
    def sock_send(self, data: bytes) -> None:
        self.request.settimeout(self.write_timeout)
        self.request.sendall(data)

    def send_head(self, status: int, reason: str, hdrs, close: bool | None = None) -> None:
        if close is None:
            close = self.close_connection
        out = [f"HTTP/1.1 {status} {reason}".encode("latin-1")]
        for k, v in hdrs:
            out.append(f"{k}: {v}".encode("latin-1"))
        out.append(b"Connection: close" if close else b"Connection: keep-alive")
        self.sock_send(b"\r\n".join(out) + b"\r\n\r\n")

    def send_small(self, status: int, reason: str, body: bytes, ctype: str = "text/plain; charset=utf-8") -> int:
        """定长小响应;HEAD 不发体。返回状态码。"""
        hdrs = [("Content-Type", ctype), ("Content-Length", str(len(body)))]
        self.send_head(status, reason, hdrs)
        if self.request_method_needs_body():
            self.sock_send(body)
        return status

    def request_method_needs_body(self) -> bool:
        return getattr(self, "_method", "") != "HEAD"

    def maybe_100(self, req: Req) -> bool:
        """带 Expect: 100-continue 就先回 100,否则客户端永远等不到发体的许可。"""
        if "100-continue" in req.h("expect").lower():
            self.sock_send(b"HTTP/1.1 100 Continue\r\n\r\n")
            return True
        return False

    # ---------- 读体 ----------
    def read_body(self, req: Req, rd: Body, endpoint: str, t0: float,
                  log_every: int = 0, limit: int = 0) -> tuple[int, str | None]:
        """读完请求体,返回 (got, err);err=None 表示正常读完。

        log_every>0 时每读够这么多字节记一行进度(用来证明「代理确实在转发」)。
        limit>0 时最多读这么多,剩下的不读(测试用)。
        """
        got = 0
        nxt = log_every
        chunked = "chunked" in req.h("transfer-encoding").lower()
        try:
            if chunked:
                while True:
                    line = rd.readline(self.body_timeout, 8192)
                    if line is None:
                        raise ConnectionResetError("eof in chunk header")
                    n = int(line.split(b";")[0].strip() or b"0", 16)
                    if n == 0:
                        while True:  # 吃掉 trailer
                            t = rd.readline(self.body_timeout, 8192)
                            if t is None or not t.strip():
                                break
                        break
                    remaining = n
                    while remaining:
                        take = min(remaining, 65536)
                        if limit and limit > 0 and got >= limit:
                            return got, None
                        data = rd.readn(take, self.body_timeout)
                        got += len(data)
                        remaining -= len(data)
                    rd.readline(self.body_timeout, 8)  # 吃掉块尾 CRLF,否则下一块长度读错
                    if log_every and got >= nxt:
                        nxt = got + log_every
                        self.log_obj.note(f"progress endpoint={endpoint} got={got} elapsed={secs(time.time() - t0)}")
            else:
                try:
                    clen = int(req.h("content-length", "0") or "0")
                except ValueError:
                    raise ValueError("bad content-length")
                while got < clen:
                    if limit and limit > 0 and got >= limit:
                        return got, None
                    data = rd.readn(min(65536, clen - got), self.body_timeout)
                    got += len(data)
                    if log_every and got >= nxt:
                        nxt = got + log_every
                        self.log_obj.note(f"progress endpoint={endpoint} got={got} elapsed={secs(time.time() - t0)}")
            return got, None
        except Exception as e:  # noqa: BLE001 - 需要原样报出异常名给主 agent
            return got, type(e).__name__

    # ---------- 分发 ----------
    def serve_one(self, req: Req) -> bytes:
        """处理一个请求,返回「没吃完的字节」交给下一个请求。"""
        t0 = time.time()
        self._method = req.method
        self._t0 = t0  # 各端点报 elapsed 都用同一个起点
        rd = Body(self.request, req.prelude)
        req.prelude = b""
        qs = parse_query(req.query)
        status = 0
        got = 0
        try:
            status, got = self.dispatch(req, rd, qs)
        except Exception as e:  # noqa: BLE001 - 单连接出错不能带崩服务
            self.log_obj.note(f"handler_error path={req.path} err={type(e).__name__}:{e}")
            if status == 0:
                try:
                    status = self.send_small(500, "Internal Server Error", b"handler error\n")
                except Exception:
                    status = -1
        finally:
            clen = req.h("content-length", "-") or "-"
            self.log_obj.access(
                "method=%s path=%s proto=%s clen=%s got=%d status=%s t_start=%.3f dur=%s"
                % (req.method, req.target, req.proto, clen, got,
                   status if status > 0 else "-", t0, secs(time.time() - t0))
            )
        return bytes(rd.buf)  # 剩下的字节(pipelined 的下一条请求 / 没读的体)交回主循环

    def dispatch(self, req: Req, rd: Body, qs: dict) -> tuple[int, int]:
        p = req.path
        if p == "/echo":
            return self.ep_echo(req, rd)
        if p == "/big":
            return self.ep_big(req, qs)
        # `/driprate` 是同一个处理器,只是挂在另一个 location 上(那个 location 配了
        # `min_send_rate`),这样限速率的用例不会去搅动 /drip 上的其它用例。
        if p in ("/drip", "/driprate"):
            return self.ep_drip(req, qs)
        if p == "/think":
            return self.ep_think(req, qs)
        if p == "/stall":
            return self.ep_stall(req)
        if p == "/stall-read":
            return self.ep_stall_read(req)
        if p == "/close-after-headers":
            return self.ep_close_after_headers(req, qs)
        if p == "/upload":
            return self.ep_upload(req, rd)
        if p == "/early-413":
            return self.ep_early413(req, rd)
        if p == "/slow-body":
            return self.ep_slow_body(req, qs)
        if p == "/ws":
            return self.ep_ws(req, rd)
        if p == "/healthz":
            return self.send_small(200, "OK", b"ok\n"), 0
        if p == "/boom":
            # 第 26 条要一发「服务自己回 500」的靶子:归属在域名分配那一步就定了,状态码不改归属
            return self.send_small(500, "Internal Server Error", b"boom\n"), 0
        return self.send_small(404, "Not Found", b"not found\n"), 0

    # ---------- 端点 ----------
    def ep_echo(self, req: Req, rd: Body) -> tuple[int, int]:
        """回显关键请求头:代理改没改头,一眼能看出来。"""
        self.maybe_100(req)
        got, err = self.read_body(req, rd, "/echo", time.time())
        lines = [f"method={req.method}", f"path={req.path}", f"proto={req.proto}"]
        for h in ("host", "expect", "transfer-encoding", "content-length", "connection", "upgrade"):
            lines.append(f"hdr.{h}={req.h(h, '-') or '-'}")
        lines.append(f"body_bytes={got}")
        if err:
            lines.append(f"body_err={err}")
        body = ("\n".join(lines) + "\n").encode("utf-8")
        st = self.send_small(200, "OK", body)
        return st, got

    def ep_big(self, req: Req, qs: dict) -> tuple[int, int]:
        """一次性写完 n 字节:慢读/中途断开的靶子。"""
        n = max(0, min(pint(qs, "n", 65536), MAX_BIG))
        self.send_head(200, "OK", [("Content-Type", "application/octet-stream"),
                                   ("Content-Length", str(n))])
        try:
            self.sock_send(b"x" * n)  # 一次写完,不分片
        except Exception as e:  # noqa: BLE001
            self.log_obj.note(
                f"gone endpoint=/big elapsed={secs(time.time() - self._t0)} "
                f"err={type(e).__name__}{self.tag(req)}"
            )
            self.close_connection = True
            return 200, 0
        return 200, 0

    def ep_drip(self, req: Req, qs: dict) -> tuple[int, int]:
        """分 n 次每次 size 字节、之间睡 ms;写失败立刻停并记 gone。

        gone 那行是主 agent 判断「代理有没有把客户端离开传到源站」的依据,
        格式必须固定:gone endpoint=/drip chunk=<第几片> elapsed=<秒> err=<异常名> target=<请求目标>
        """
        n = max(1, pint(qs, "n", 8))
        ms = max(0, pint(qs, "ms", 150))
        size = max(1, min(pint(qs, "size", 4096), 1 << 20))
        t0 = time.time()
        self.send_head(200, "OK", [("Content-Type", "application/octet-stream"),
                                   ("Content-Length", str(n * size))])
        payload = b"d" * size
        for i in range(1, n + 1):
            try:
                self.sock_send(payload)
            except Exception as e:  # noqa: BLE001
                self.log_obj.note(
                    f"gone endpoint={req.path} chunk={i} elapsed={secs(time.time() - t0)} "
                    f"err={type(e).__name__}{self.tag(req)}"
                )
                self.close_connection = True
                return 200, 0
            if ms:
                time.sleep(ms / 1000.0)
        self.log_obj.note(
            f"done endpoint={req.path} chunks={n} elapsed={secs(time.time() - t0)}{self.tag(req)}"
        )
        return 200, 0

    def ep_think(self, req: Req, qs: dict) -> tuple[int, int]:
        """装成「还在算」的源站:睡 secs 秒才回响应,期间每 0.2s 探一次对端。

        代理应当在客户端撤走时把上游这条链路一起掐掉,于是这一探就看到 EOF/复位。
        格式必须固定:gone endpoint=/think elapsed=<秒> err=<异常名|eof> target=<请求目标>
        """
        left = float(max(1, min(pint(qs, "secs", 30), 300)))
        t0 = time.time()
        while left > 0:
            step = min(0.2, left)
            why = self.peer_gone()
            if why:
                self.log_obj.note(
                    f"gone endpoint=/think elapsed={secs(time.time() - t0)} err={why}{self.tag(req)}"
                )
                self.close_connection = True
                return 0, 0
            time.sleep(step)
            left -= step
        self.log_obj.note(f"done endpoint=/think elapsed={secs(time.time() - t0)}{self.tag(req)}")
        return self.send_small(200, "OK", b"thought\n"), 0

    def ep_stall(self, req: Req) -> tuple[int, int]:
        """读完请求头后什么都不回,睡 60s:触发代理的读超时。"""
        self.log_obj.note("hold endpoint=/stall seconds=60")
        time.sleep(60)
        self.close_connection = True
        return 0, 0

    def ep_stall_read(self, req: Req) -> tuple[int, int]:
        """不读请求体(路由需要,请求行/头还是读了),睡 60s:
        代理发体发不出去 → 触发代理的写超时。"""
        self.log_obj.note(f"hold endpoint=/stall-read seconds=60 clen={req.h('content-length', '-')}")
        time.sleep(60)
        self.close_connection = True
        return 0, 0

    def ep_close_after_headers(self, req: Req, qs: dict) -> tuple[int, int]:
        """承诺 1MB 只发 n 字节就关连接:代理必须识别「体被截断」。"""
        n = max(0, min(pint(qs, "n", 4096), 1 << 24))
        self.send_head(200, "OK", [("Content-Type", "application/octet-stream"),
                                   ("Content-Length", "1000000")], close=True)
        try:
            if n:
                self.sock_send(b"c" * n)
        except Exception as e:  # noqa: BLE001
            self.log_obj.note(f"gone endpoint=/close-after-headers elapsed={secs(time.time() - self._t0)} err={type(e).__name__}")
        self.close_connection = True
        # handle() 的 finally 立刻 close:Content-Length 没兑现,对端看到截断响应
        return 200, 0

    def ep_upload(self, req: Req, rd: Body) -> tuple[int, int]:
        """边读边每 64KB 记一次;客户端中途走了就记 gone。"""
        t0 = time.time()
        self.maybe_100(req)
        got, err = self.read_body(req, rd, "/upload", t0, log_every=64 * 1024)
        if err:
            self.log_obj.note(f"gone endpoint=/upload got={got} elapsed={secs(time.time() - t0)} err={err}")
            self.close_connection = True
            return 0, got
        st = self.send_small(200, "OK", f"received={got}\n".encode("utf-8"))
        return st, got

    def ep_early413(self, req: Req, rd: Body) -> tuple[int, int]:
        """只要头里有 Expect: 100-continue 就立刻 413 并关连接,绝不读体。

        读头时故意每次只 recv(4096),多吞进来的那点体直接丢掉:
        客户端下一次写才会看到 RST,这才是「提前拒绝」的真实样子。
        """
        expect = "100-continue" in req.h("expect").lower()
        if expect:
            body = b"early413\n"
            self.send_head(413, "Payload Too Large",
                           [("Content-Type", "text/plain; charset=utf-8"),
                            ("Content-Length", str(len(body)))], close=True)
            try:
                self.sock_send(body)
            except Exception:
                pass
            self.log_obj.note("early413 expect=yes got_body=0")
            self.close_connection = True
            return 413, 0
        t0 = time.time()
        got, err = self.read_body(req, rd, "/early-413", t0)
        self.log_obj.note(f"early413 expect=no got_body={got}")
        if err:
            self.log_obj.note(f"gone endpoint=/early-413 got={got} elapsed={secs(time.time() - t0)} err={err}")
            self.close_connection = True
            return 0, got
        st = self.send_small(200, "OK", f"received={got}\n".encode("utf-8"))
        return st, got

    def ep_slow_body(self, req: Req, qs: dict) -> tuple[int, int]:
        ms = max(0, pint(qs, "ms", 300))
        time.sleep(ms / 1000.0)
        return self.send_small(200, "OK", b"ok\n"), 0

    def ep_ws(self, req: Req, rd: Body) -> tuple[int, int]:
        """WebSocket 隧道靶子:满足升级条件就裸 socket 回 101,之后原样回显字节。

        升级判定:Upgrade 头非空 且 Connection 头含 upgrade(均大小写不敏感);
        不满足就回普通 404 并记 ws_reject reason=no_upgrade(代理据此走普通转发)。
        回 101 直接裸 socket 写,绕开 send_head —— 它总会补一个 Connection 头,
        而 101 必须精确到 Upgrade/Connection 两行,不能多出 Content-Length 之类。
        升级后这条连接不再是 HTTP:把对端字节原样 sendall 回去,读满 64KiB /
        对端关闭 / 报错 / 空闲超时即止,结束后绝不再按 HTTP 解析剩余字节。
        观察行格式固定(主 agent 据此断言):upgrade endpoint=/ws bytes=<收到字节> elapsed=<秒>
        """
        up = req.h("upgrade").strip()
        conn = req.h("connection").lower()
        if not up or "upgrade" not in conn:
            self.log_obj.note("ws_reject reason=no_upgrade")
            return self.send_small(404, "Not Found", b"not found\n"), 0
        t0 = time.time()
        echoed = 0
        try:
            # 101 状态行 + 回显客户端 Upgrade 值 + Connection: Upgrade,裸写不追加任何别的头
            self.sock_send(
                b"HTTP/1.1 101 Switching Protocols\r\n"
                + f"Upgrade: {up}\r\n".encode("latin-1")
                + b"Connection: Upgrade\r\n\r\n"
            )
            while echoed < MAX_WS:
                # 先吃掉读头时多吞进来的 prelude(已在 rd.buf),再从裸 socket 续读
                if not rd.buf:
                    if not rd.fill(self.idle_timeout):
                        break  # 对端 EOF
                data = bytes(rd.buf)
                rd.buf.clear()
                if not data:
                    continue
                self.sock_send(data)  # 原样回显
                echoed += len(data)
        except OSError:
            # 空闲超时(TimeoutError)/对端复位/写失败:都按「回显结束」处理
            pass
        self.log_obj.note(f"upgrade endpoint=/ws bytes={echoed} elapsed={secs(time.time() - t0)}{self.tag(req)}")
        # 升级后不能再让主循环把剩余字节当 HTTP 解析:关掉连接收场
        self.close_connection = True
        return 101, echoed


class Server(ThreadingHTTPServer):
    daemon_threads = True   # 主线程收到信号就能退,不等 /stall 睡完
    allow_reuse_address = True

    def handle_error(self, request, client_address) -> None:
        # 默认会打整段 traceback,这里压成一行
        exc = sys.exc_info()[1]
        self.log_obj.note(f"conn_error peer={client_address[0]}:{client_address[1]} err={type(exc).__name__}")


def main() -> int:
    ap = argparse.ArgumentParser(
        prog="origin.py",
        description="可控源站:给反向代理当后端,提供 /echo /big /drip /stall /stall-read "
                    "/close-after-headers /upload /early-413 /slow-body /ws /boom 等故意难缠的端点。",
    )
    ap.add_argument("--port", type=int, required=True, help="监听端口(自测固定用 19711)")
    ap.add_argument("--bind", default="127.0.0.1", help="监听地址,默认 127.0.0.1")
    ap.add_argument("--log", help="访问记录写这个文件;不写则进 stderr")
    ap.add_argument("--ready-file", help="就绪后把 ready 行也写一份到这里")
    ap.add_argument("--idle-timeout", type=float, default=120.0, help="读请求头的空闲超时秒数")
    ap.add_argument("--body-timeout", type=float, default=60.0, help="读请求体的超时秒数")
    ap.add_argument("--write-timeout", type=float, default=120.0, help="写响应的超时秒数(对端不收时兜底)")
    args = ap.parse_args()

    log = Log(args.log)
    Handler.log_obj = log
    Handler.idle_timeout = args.idle_timeout
    Handler.body_timeout = args.body_timeout
    Handler.write_timeout = args.write_timeout
    Server.log_obj = log

    try:
        srv = Server((args.bind, args.port), Handler)
    except OSError as e:
        sys.stderr.write(f"bind_failed addr={args.bind}:{args.port} err={type(e).__name__}:{e}\n")
        return 1
    srv.daemon_threads = True

    port = srv.server_address[1]
    ready = f"ready port={port}"
    print(ready, flush=True)
    if args.ready_file:
        try:
            with open(args.ready_file, "w", encoding="utf-8") as f:
                f.write(ready + "\n")
        except OSError as e:
            sys.stderr.write(f"ready_file_failed path={args.ready_file} err={type(e).__name__}:{e}\n")

    stop = threading.Event()

    def on_signal(signum, _frame):
        # shutdown() 不能从 serve_forever 同一个线程调,丢给临时线程
        stop.set()
        threading.Thread(target=srv.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)

    try:
        srv.serve_forever(poll_interval=0.2)
    finally:
        srv.server_close()
        log.close()
    sys.stderr.write(f"stopped port={port}\n")
    sys.stderr.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
