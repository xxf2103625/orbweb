#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""裸 HTTP/1.x 客户端:专门用来做「正常客户端做不出」的动作,打本地反向代理。

为什么这么写:
- 全部走 socket + ssl,不用 http.client:它会自动读完响应、自动加头、
  不会「读到一半就跑」,而这些正是要测的东西。
- 每个子命令只干一件事,结果按 `key=value` 一行一条打到 stdout,
  服务端断连不算失败(退出码 0),客户端自己出错才非 0。
- 只读 socket 不写解释性文字到 stdout,免得污染 grep。

用法示例:
  python3 clientsim/sim/h1raw.py abort-after --addr 127.0.0.1:18801 --path /big.bin --nbytes 4096
  python3 clientsim/sim/h1raw.py send --addr 127.0.0.1:18801 --raw 'GET / HTTP/1.1\\r\\nHost: x\\r\\n\\r\\n'
"""

import argparse
import ipaddress
import socket
import ssl
import sys
import time

UA = "h1raw/1.0"


def emit(pairs) -> None:
    """一行一条 key=value;value 里允许有空格(如状态行)。"""
    print(" ".join(f"{k}={v}" for k, v in pairs), flush=True)


def es(x: float) -> str:
    return f"{x:.2f}"


def es3(x: float) -> str:
    """回显这类动作是亚毫秒级,两位小数会全糊成 0.00,给三位。"""
    return f"{x:.3f}"


def is_ip(host: str) -> bool:
    try:
        ipaddress.ip_address(host)
        return True
    except ValueError:
        return False


def parse_addr(a: str) -> tuple[str, int]:
    if a.startswith("["):  # [::1]:8080
        host, _, rest = a[1:].partition("]")
        port = rest.lstrip(":")
    else:
        host, _, port = a.rpartition(":")
    if not port:
        raise ValueError(f"addr 需要 host:port 形式,得到 {a!r}")
    return host, int(port)


def connect(args) -> socket.socket:
    """建 TCP(可选 TLS)连接;TLS 默认不校验自签证书,--ca 时走正常校验。"""
    host, port = parse_addr(args.addr)
    try:
        sock = socket.create_connection((host, port), timeout=args.timeout)
    except OSError as e:
        raise SystemExit(_fail(f"connect_failed addr={args.addr} err={type(e).__name__}:{e}"))
    try:
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    except OSError:
        pass
    if not args.tls:
        return sock

    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    if args.ca:
        try:
            ctx.load_verify_locations(args.ca)
        except OSError as e:
            raise SystemExit(_fail(f"ca_failed path={args.ca} err={type(e).__name__}:{e}"))
        ctx.verify_mode = ssl.CERT_REQUIRED
    else:
        # 自签证书:关掉主机名与链校验
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
    # ALPN:h1raw 只说 http/1.1;--alpn h2 用来故意制造 ALPN 不一致
    if args.alpn == "h1":
        ctx.set_alpn_protocols(["http/1.1"])
    elif args.alpn == "h2":
        ctx.set_alpn_protocols(["h2"])
    sni = args.sni or ("" if is_ip(host) else host)
    if ctx.check_hostname and not sni:
        raise SystemExit(_fail("tls_error reason=需要主机名做主机名校验,请用 --sni 指定"))
    try:
        return ctx.wrap_socket(sock, server_hostname=sni or None)
    except OSError as e:
        raise SystemExit(_fail(f"tls_failed addr={args.addr} err={type(e).__name__}:{e}"))


def _fail(msg: str) -> int:
    sys.stderr.write(msg + "\n")
    sys.stderr.flush()
    return 1


def safe_sendall(s: socket.socket, data: bytes) -> str | None:
    """发出去,返回异常名或 None。对端提前关连接是常态,不能让客户端崩
    (退出码约定:服务端断了也算 0)。"""
    try:
        s.sendall(data)
        return None
    except OSError as e:
        return type(e).__name__


def host_header(args) -> str:
    if args.host:
        return args.host
    host, port = parse_addr(args.addr)
    return host if port in (80, 443) else f"{host}:{port}"


def request_bytes(args, method: str, path: str, extra=None) -> bytes:
    """拼一个最小但完整的 h1 请求头;extra 是 [(k, v)] 追加头。"""
    lines = [f"{method} {path} HTTP/1.1", f"Host: {host_header(args)}", f"User-Agent: {UA}", "Accept: */*"]
    for k, v in (extra or []):
        lines.append(f"{k}: {v}")
    return ("\r\n".join(lines) + "\r\n\r\n").encode("latin-1")


def unescape(s: str) -> bytes:
    """把 \\r \\n \\t \\0 \\\\ 还原成真实字节,方便在 shell 里手写报文。"""
    m = {"r": "\r", "n": "\n", "t": "\t", "0": "\0", "\\": "\\"}
    out = bytearray()
    i = 0
    while i < len(s):
        c = s[i]
        if c == "\\" and i + 1 < len(s) and s[i + 1] in m:
            out += m[s[i + 1]].encode("utf-8")
            i += 2
            continue
        out += c.encode("utf-8")
        i += 1
    return bytes(out)


class Reader:
    """带截止时间的读缓冲:pipeline / 响应解析要按帧切,不能一把梭。"""

    def __init__(self, sock: socket.socket):
        self.sock = sock
        self.buf = bytearray()

    def _fill(self, deadline: float) -> bool:
        left = deadline - time.time()
        if left <= 0:
            raise TimeoutError("deadline")
        self.sock.settimeout(left)
        data = self.sock.recv(65536)
        if not data:
            return False
        self.buf += data
        return True

    def line(self, deadline: float, limit: int = 128 * 1024) -> bytes | None:
        while True:
            i = self.buf.find(b"\r\n")
            if i >= 0:
                ln = bytes(self.buf[:i])
                del self.buf[: i + 2]
                return ln
            j = self.buf.find(b"\n")
            if j >= 0:
                ln = bytes(self.buf[:j])
                del self.buf[: j + 1]
                return ln
            if len(self.buf) > limit:
                raise ValueError("line too long")
            if not self._fill(deadline):
                rest = bytes(self.buf)
                self.buf.clear()
                return rest if rest else None

    def exact(self, n: int, deadline: float) -> bytes:
        while len(self.buf) < n:
            if not self._fill(deadline):
                raise ConnectionResetError("eof")
        data = bytes(self.buf[:n])
        del self.buf[:n]
        return data


def read_response(rd: Reader, deadline: float) -> tuple[int, dict, int] | None:
    """读一个完整响应(状态行+头+体,按 CL/chunked 定帧)。None = 对端先关了。"""
    first = rd.line(deadline)
    if first is None:
        return None
    parts = first.split(b" ", 2)
    code = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
    hdrs = {}
    while True:
        ln = rd.line(deadline)
        if ln is None:
            raise ConnectionResetError("eof in headers")
        if not ln.strip():
            break
        k, _, v = ln.decode("latin-1").partition(":")
        hdrs[k.strip().lower()] = v.strip()
    n = 0
    if "chunked" in hdrs.get("transfer-encoding", "").lower():
        while True:
            ln = rd.line(deadline)
            if ln is None:
                raise ConnectionResetError("eof in chunk size")
            sz = int(ln.split(b";")[0].strip() or b"0", 16)
            if sz == 0:
                while True:  # trailer
                    t = rd.line(deadline)
                    if t is None or not t.strip():
                        break
                break
            rd.exact(sz, deadline)
            rd.exact(2, deadline)  # 块尾 CRLF
            n += sz
    elif "content-length" in hdrs and code not in (204, 304):
        n = max(0, int(hdrs["content-length"] or "0"))
        if n:
            rd.exact(n, deadline)
    return code, hdrs, n


# ---------------- 子命令 ----------------
def cmd_abort_after(args) -> int:
    """读到 nbytes 就 close():模拟浏览器取消下载,看代理怎么处理半截流。"""
    t0 = time.time()
    s = connect(args)
    err = "-"
    eof = "no"
    got = 0
    try:
        err = safe_sendall(s, request_bytes(args, "GET", args.path, [("Connection", "keep-alive")])) or "-"
        while err == "-" and got < args.nbytes:
            want = min(65536, args.nbytes - got)
            try:
                data = s.recv(want)
            except (TimeoutError, socket.timeout):
                err = "TimeoutError"
                break
            except OSError as e:
                err = type(e).__name__
                break
            if not data:
                eof = "yes"
                break
            got += len(data)
    finally:
        try:
            s.close()  # 直接关,不发 close_notify、不读完体
        except OSError:
            pass
    emit([("read", got), ("elapsed", es(time.time() - t0)), ("action", "abort_after"),
          ("eof", eof), ("err", err)])
    return 0


def cmd_blackhole(args) -> int:
    """发完头一个字节都不读,睡 hold 秒再关:代理的写缓冲会被顶满。"""
    t0 = time.time()
    s = connect(args)
    try:
        err = safe_sendall(s, request_bytes(args, "GET", args.path, [("Connection", "keep-alive")]))
        time.sleep(args.hold)  # 一个字节都不读
    finally:
        try:
            s.close()
        except OSError:
            pass
    emit([("action", "blackhole"), ("slept", f"{args.hold:.1f}"), ("elapsed", es(time.time() - t0)),
          ("err", err or "-")])
    return 0


def cmd_slow_read(args) -> int:
    """每次读 chunk 字节睡 ms:让代理的下游一直「读不动」。"""
    t0 = time.time()
    s = connect(args)
    got = 0
    chunks = 0
    eof = "no"
    err = "-"
    try:
        err = safe_sendall(s, request_bytes(args, "GET", args.path, [("Connection", "keep-alive")])) or "-"
        while err == "-" and got < args.total:
            want = min(args.chunk, args.total - got)
            try:
                data = s.recv(want)
            except (TimeoutError, socket.timeout):
                err = "TimeoutError"
                break
            except OSError as e:
                err = type(e).__name__
                break
            if not data:
                eof = "yes"
                break
            got += len(data)
            chunks += 1
            if args.ms:
                time.sleep(args.ms / 1000.0)
    finally:
        try:
            s.close()
        except OSError:
            pass
    emit([("read", got), ("elapsed", es(time.time() - t0)), ("chunks", chunks),
          ("eof", eof), ("err", err)])
    return 0


def cmd_send(args) -> int:
    """原样发报文(可分片限速),再把响应读回来。用来喂畸形请求。"""
    if args.stdin:
        payload = sys.stdin.buffer.read()
    elif args.raw is not None:
        payload = unescape(args.raw)
    else:
        sys.stderr.write("send_error reason=需要 --stdin 或 --raw\n")
        return 2
    if not payload:
        sys.stderr.write("send_error reason=空报文\n")
        return 2

    t0 = time.time()
    s = connect(args)
    sent = 0
    send_err = "-"
    resp = bytearray()
    first = "-"
    closed_by = "self"
    err = "-"
    try:
        if args.chunk and args.chunk > 0:
            while sent < len(payload):
                piece = payload[sent:sent + args.chunk]
                try:
                    s.sendall(piece)
                except OSError as e:
                    send_err = type(e).__name__
                    break
                sent += len(piece)
                if args.ms:
                    time.sleep(args.ms / 1000.0)
        else:
            send_err = safe_sendall(s, payload) or "-"
            if send_err == "-":
                sent = len(payload)
        while True:
            if args.expect_bytes and len(resp) >= args.expect_bytes:
                closed_by = "self"  # 读够了自己收手
                break
            try:
                data = s.recv(65536)
            except (TimeoutError, socket.timeout):
                closed_by = "timeout"
                break
            except OSError as e:  # 对端带 RST 走掉也算 peer
                closed_by = "peer"
                err = type(e).__name__
                break
            if not data:
                closed_by = "peer"
                break
            resp += data
        if resp:
            first = resp.split(b"\r\n", 1)[0].split(b"\n", 1)[0].decode("latin-1", "replace")
    finally:
        try:
            s.close()
        except OSError:
            pass
    emit([("sent", sent), ("resp_first_line", first), ("resp_bytes", len(resp)),
          ("elapsed", es(time.time() - t0)), ("closed_by", closed_by),
          ("send_err", send_err), ("err", err)])
    return 0


def cmd_upload_abort(args) -> int:
    """带 Content-Length 按速率发体,发够 stop-after 秒就断连。

    --expect-continue 时发 Expect 并等 1 秒 100;等不到也照发(真实客户端
    超时后就是这么干的)。若服务端提前回最终响应(例如 413),记下来继续发,
    下一次写通常就吃 EPIPE —— 那正是要观察的。
    """
    t0 = time.time()
    s = connect(args)
    extra = [("Content-Type", "application/octet-stream"),
             ("Content-Length", str(args.bytes)),
             ("Connection", "close")]
    if args.expect_continue:
        extra.append(("Expect", "100-continue"))
    head = request_bytes(args, "POST", args.path, extra)

    expect100 = "no"
    resp_first = "-"
    sent = 0            # 只算请求体的字节,头单列
    head_bytes = 0
    write_err = "-"
    body_seconds = "-"
    try:
        e0 = safe_sendall(s, head)
        head_bytes = len(head)
        if e0 is not None:
            write_err = e0
        if args.expect_continue:
            # 只等 1 秒:有回音(100 或最终响应)立刻走,等不到也照发;
            # 体一个字节都不读,继续按 rate 发
            deadline = time.time() + 1.0
            rd = Reader(s)
            while time.time() < deadline:
                try:
                    ln = rd.line(deadline)
                except (TimeoutError, socket.timeout, OSError, ValueError):
                    break
                if ln is None:
                    break
                line = ln.decode("latin-1", "replace")
                parts = line.split(" ", 2)
                if len(parts) >= 2 and parts[0].startswith("HTTP/") and parts[1].isdigit():
                    code = int(parts[1])
                    if code == 100:
                        expect100 = "yes"
                    elif code >= 200:
                        resp_first = line
                    break
            # Reader 为了等 100 改过 socket 超时,发体前恢复成 --timeout
            try:
                s.settimeout(args.timeout)
            except OSError:
                pass
        tb = time.time()  # 发体起点单独算:等 100 的 1 秒不该吃掉 stop-after
        piece = args.piece or max(4096, min(65536, args.rate // 20 if args.rate > 0 else 65536))
        chunk = b"u" * piece
        body_left = args.bytes
        while body_left > 0 and (time.time() - tb) < args.stop_after:
            want = min(piece, body_left)
            try:
                s.sendall(chunk[:want])
            except OSError as e:
                write_err = type(e).__name__
                break
            body_left -= want
            sent += want
            if args.rate > 0:
                # 平均速率限速,允许开头先burst一片,免得小 stop-after 一个字节都发不出
                d = sent / float(args.rate) - (time.time() - tb)
                if d > 0:
                    time.sleep(d)
        body_seconds = es(time.time() - tb)
    finally:
        try:
            s.close()  # 半途中断:体没发完就关
        except OSError:
            pass
    emit([("sent_bytes", sent), ("elapsed", es(time.time() - t0)), ("action", "upload_abort"),
          ("target_bytes", args.bytes), ("head_bytes", head_bytes),
          ("expect_continue", "yes" if args.expect_continue else "no"),
          ("expect100", expect100), ("resp_first_line", resp_first), ("write_err", write_err),
          ("body_seconds", body_seconds)])
    return 0


def cmd_pipeline(args) -> int:
    """一条连接连发 count 个请求再统一读回:测代理的 h1 报文切分与响应配对。"""
    t0 = time.time()
    s = connect(args)
    req = request_bytes(args, "GET", args.path, [("Connection", "keep-alive")])
    codes = []
    err = "-"
    try:
        for i in range(args.count):
            try:
                s.sendall(req)
            except OSError as e:
                err = type(e).__name__
                break
            if args.gap_ms:
                time.sleep(args.gap_ms / 1000.0)
        deadline = time.time() + max(args.timeout, 2.0)
        rd = Reader(s)
        for _ in range(args.count):
            try:
                r = read_response(rd, deadline)
            except (TimeoutError, socket.timeout):
                err = "TimeoutError"
                break
            except (OSError, ValueError, ConnectionResetError) as e:
                err = type(e).__name__
                break
            if r is None:
                err = "eof"
                break
            codes.append(str(r[0]))
    finally:
        try:
            s.close()
        except OSError:
            pass
    emit([("sent", args.count), ("responses", len(codes)), ("codes", ",".join(codes) if codes else "-"),
          ("elapsed", es(time.time() - t0)), ("err", err)])
    return 0


def cmd_upgrade(args) -> int:
    """发 Upgrade: websocket,读 2 秒看代理有没有回 101。

    真回了 101 之后还能验隧道透传:把 --send-after 的文本原样写进这条
    连接,再用 --read-back 最多读回 N 字节;读回来的内容与发出去的一模
    一样才算 echo_ok=yes(对端回显)。
    """
    t0 = time.time()
    payload = args.send_after.encode("utf-8")
    s = connect(args)
    first = "-"
    got = 0
    raw = bytearray()
    echo = bytearray()
    echo_sent = 0
    echo_err: str | None = None
    echo_t0 = echo_t1 = t0
    upgraded = "no"
    try:
        serr = safe_sendall(s, request_bytes(args, "GET", args.path, [
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Key", "AQIDBAUGBwgJCgsMDQ4PEA=="),
        ]))
        s.settimeout(2.0)  # 只给 2 秒
        while serr is None and time.time() - t0 < 2.0:
            try:
                data = s.recv(4096)
            except (TimeoutError, socket.timeout):
                break
            except OSError as e:
                emit([("resp_first_line", first), ("upgraded", "no"),
                      ("err", type(e).__name__), ("elapsed", es(time.time() - t0))])
                return 0
            if not data:
                break
            raw += data
            got += len(data)
            if b"\r\n\r\n" in raw:
                break
        if raw:
            first = raw.split(b"\r\n", 1)[0].split(b"\n", 1)[0].decode("latin-1", "replace")
        upgraded = "yes" if first.split(" ")[1:2] == ["101"] else "no"
        # 只有真回了 101 才值得继续往这条连接里写:没回 101 时它就是个普通
        # 请求,再塞字节没意义。没发东西就不可能有东西回显,读也一并跳过,
        # 免得白等一个 timeout。
        if upgraded == "yes" and payload:
            echo_t0 = time.time()
            # 自己数写出去的字节:对端半路关掉时 echo_sent 才是「实际写出」
            while echo_sent < len(payload):
                try:
                    echo_sent += s.send(payload[echo_sent:])
                except OSError as e:
                    echo_err = type(e).__name__
                    break
            if echo_err is None and args.read_back > 0:
                end = time.time() + min(args.timeout, 2.0)  # 与判 101 同一节奏,最多再等 2 秒
                while len(echo) < args.read_back:
                    left = end - time.time()
                    if left <= 0:
                        break
                    try:
                        s.settimeout(left)
                        data = s.recv(min(4096, args.read_back - len(echo)))
                    except (TimeoutError, socket.timeout):
                        break  # 读不到就算正常结束
                    except OSError as e:
                        echo_err = type(e).__name__
                        break
                    if not data:  # 对端关了:也算正常结束
                        break
                    echo += data
            echo_t1 = time.time()
    finally:
        try:
            s.close()
        except OSError:
            pass
    emit([("resp_first_line", first), ("upgraded", upgraded), ("resp_bytes", got),
          ("elapsed", es(time.time() - t0)), ("err", serr or echo_err or "-"),
          ("echo_sent", echo_sent), ("echo_bytes", len(echo)),
          ("echo_ok", "yes" if len(echo) > 0 and bytes(echo) == payload else "no"),
          ("echo_seconds", es3(echo_t1 - echo_t0))])
    return 0


def build_parser() -> argparse.ArgumentParser:
    common = argparse.ArgumentParser(add_help=False)
    g = common.add_argument_group("通用")
    g.add_argument("--addr", required=True, help="目标 host:port,例如 127.0.0.1:18801")
    g.add_argument("--tls", action="store_true", help="套 TLS;默认不校验自签证书")
    g.add_argument("--sni", help="TLS SNI / 证书主机名")
    g.add_argument("--ca", help="CA 文件路径;给了就走正常证书校验")
    g.add_argument("--timeout", type=float, default=10.0, help="连接与单次读写超时秒数,默认 10")
    g.add_argument("--host", help="Host 头,默认取 --addr")
    g.add_argument("--alpn", choices=("h1", "h2", "none"), default="h1",
                   help="TLS ALPN:h1=只提 http/1.1(默认),h2=故意提 h2,none=不提")

    ap = argparse.ArgumentParser(
        prog="h1raw.py",
        description="裸 HTTP/1.x 客户端:中途跑路、读了不回、慢读、pipeline、假 Upgrade、限速上传后中断。",
    )
    sub = ap.add_subparsers(dest="cmd", required=True, metavar="<子命令>")

    p = sub.add_parser("abort-after", parents=[common], help="读到 nbytes 就关连接")
    p.add_argument("--path", default="/big.bin")
    p.add_argument("--nbytes", type=int, default=4096)
    p.set_defaults(func=cmd_abort_after)

    p = sub.add_parser("blackhole", parents=[common], help="发完头不读一个字节,睡 hold 秒再关")
    p.add_argument("--path", default="/big.bin")
    p.add_argument("--hold", type=float, default=12.0)
    p.set_defaults(func=cmd_blackhole)

    p = sub.add_parser("slow-read", parents=[common], help="每次读 chunk 睡 ms,直到读满 total")
    p.add_argument("--path", default="/big.bin")
    p.add_argument("--chunk", type=int, default=1024)
    p.add_argument("--ms", type=int, default=200)
    p.add_argument("--total", type=int, default=200000)
    p.set_defaults(func=cmd_slow_read)

    p = sub.add_parser("send", parents=[common], help="原样发报文并读回响应")
    p.add_argument("--stdin", action="store_true", help="从 stdin 读要发的报文")
    p.add_argument("--raw", help="直接给报文,支持 \\r \\n \\t \\0 转义")
    p.add_argument("--chunk", type=int, default=0, help="每片字节数,0=一次发完")
    p.add_argument("--ms", type=int, default=0, help="片间隔毫秒")
    p.add_argument("--expect-bytes", type=int, default=0, help="读到这么多字节就自己收手")
    p.set_defaults(func=cmd_send)

    p = sub.add_parser("upload-abort", parents=[common], help="限速上传,发够 stop-after 秒就断")
    p.add_argument("--path", default="/upload")
    p.add_argument("--bytes", type=int, default=4194304)
    p.add_argument("--rate", type=int, default=65536, help="字节/秒,0=不限速")
    p.add_argument("--stop-after", type=float, default=1.0)
    p.add_argument("--piece", type=int, default=0, help="每次写多少字节,0=按 rate 自动")
    p.add_argument("--expect-continue", action="store_true",
                   help="发 Expect: 100-continue 并等 1 秒 100 响应")
    p.set_defaults(func=cmd_upload_abort)

    p = sub.add_parser("pipeline", parents=[common], help="一条连接连发 count 个请求")
    p.add_argument("--path", default="/echo")
    p.add_argument("--count", type=int, default=3)
    p.add_argument("--gap-ms", type=int, default=0)
    p.set_defaults(func=cmd_pipeline)

    p = sub.add_parser("upgrade", parents=[common], help="发 Upgrade: websocket 看有没有 101")
    p.add_argument("--path", default="/ws")
    p.add_argument("--send-after", default="",
                   help="收到 101 后把这串文本作为字节发过去,空=不发(默认)")
    p.add_argument("--read-back", type=int, default=0,
                   help="发完之后最多读回 N 字节,0=不读(默认)")
    p.set_defaults(func=cmd_upgrade)
    return ap


def main(argv=None) -> int:
    args = build_parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
