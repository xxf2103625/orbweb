#!/usr/bin/env python3
"""裸 HTTP/2 客户端:帧自己拼,专门发规矩客户端发不出的东西。

    python3 clientsim/sim/h2raw.py baseline --addr 127.0.0.1:18802 --h2c \
        --host demo.local --path /big.bin --timeout 8 --hold 6

口径:
- 只用 Python 3.11 标准库(容器里没有 pip,也不引 h2 / hpack)。
- prior knowledge:prior knowledge 直连,明文就是 `PRI * HTTP/2.0...` + SETTINGS,
  不做 HTTP/1.1 Upgrade;TLS 走 ALPN "h2"。
- HPACK 编码器只要合法:一律 Literal Header Field without Indexing +
  字面量名字(RFC 7541 §6.2.2 的 `0000 0000` 形式),不 Huffman、不碰动态表。
- HPACK 解码只尽力解 `:status`:认不出(动态表索引、Huffman 值)就报
  `status=unknown`,绝不抛错 —— 对端怎么编码不是我们要管的事。
- 退出码 0 = 客户端按预期走完(服务端断 TCP、回 GOAWAY、完全不理都算走完);
  非 0 = 客户端自己出错(连不上、地址写错、内部异常)。
"""

import argparse
import socket
import ssl
import sys
import time

# ---------------------------------------------------------------- 协议常量

PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"  # 24 字节,RFC 7540 §3.5

(
    DATA,
    HEADERS,
    PRIORITY,
    RST_STREAM,
    SETTINGS,
    PUSH_PROMISE,
    PING,
    GOAWAY,
    WINDOW_UPDATE,
    CONTINUATION,
) = range(10)

FLAG_END_STREAM = 0x1
FLAG_ACK = 0x1  # SETTINGS / PING 复用同一个 bit
FLAG_END_HEADERS = 0x4
FLAG_PADDED = 0x8
FLAG_PRIORITY = 0x20

TYPE_NAMES = {
    DATA: "DATA",
    HEADERS: "HEADERS",
    PRIORITY: "PRIORITY",
    RST_STREAM: "RST_STREAM",
    SETTINGS: "SETTINGS",
    PUSH_PROMISE: "PUSH_PROMISE",
    PING: "PING",
    GOAWAY: "GOAWAY",
    WINDOW_UPDATE: "WINDOW_UPDATE",
    CONTINUATION: "CONTINUATION",
}

# RFC 7540 §7 + RFC 8441 / 9113 里后来补的码
ERROR_NAMES = {
    0x0: "NO_ERROR",
    0x1: "PROTOCOL_ERROR",
    0x2: "INTERNAL_ERROR",
    0x3: "FLOW_CONTROL_ERROR",
    0x4: "SETTINGS_TIMEOUT",
    0x5: "STREAM_CLOSED",
    0x6: "FRAME_SIZE_ERROR",
    0x7: "REFUSED_STREAM",
    0x8: "CANCEL",
    0x9: "COMPRESSION_ERROR",
    0xA: "CONNECT_ERROR",
    0xB: "ENHANCE_YOUR_CALM",
    0xC: "INADEQUATE_SECURITY",
    0xD: "HTTP_1_1_REQUIRED",
}

SET_INIT_WINDOW = 0x4
SET_MAX_FRAME_SIZE = 0x5

DEFAULT_MAX_FRAME = 16384  # 协议默认值,显式通告好让 oversize-data 有对照

# RFC 7541 Appendix A,索引 1..61(只为尽力解 :status,记不准就报 unknown)
STATIC_TABLE = [
    (None, None),  # 占位,让索引从 1 开始
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
]


# ---------------------------------------------------------------- HPACK

def hpack_int(value, prefix_bits, first):
    """HPACK 整数编码(RFC 7541 §5.1):前 prefix_bits 位塞进首字节。"""
    limit = (1 << prefix_bits) - 1
    if value < limit:
        return bytes([first | value])
    out = bytearray([first | limit])
    value -= limit
    while value >= 128:
        out.append((value % 128) + 128)
        value //= 128
    out.append(value)
    return bytes(out)


def hpack_str(s):
    """字面量字符串,不 Huffman:H 位为 0 + 7 位前缀长度 + 原文。"""
    b = s.encode("utf-8")
    return hpack_int(len(b), 7, 0x00) + b


def hpack_encode(pairs):
    """编码 header block:全部 without-indexing + 新名字(首字节 0x00)。

    为什么不用静态表/动态表:我们要的是「合法且可预测」,不是省字节。
    不建动态表也就不会让服务端的状态和我们算出来的不一致。
    """
    out = bytearray()
    for name, value in pairs:
        out += b"\x00"  # 0000 0000 = literal without indexing, new name
        out += hpack_str(name)
        out += hpack_str(value)
    return bytes(out)


class _Cursor:
    """header block 的游标;越界就抛 IndexError,由解码侧当作 unknown。"""

    __slots__ = ("b", "i")

    def __init__(self, b):
        self.b = b
        self.i = 0

    def byte(self):
        v = self.b[self.i]
        self.i += 1
        return v

    def prefixed(self, first, prefix_bits):
        """首字节低 prefix_bits 位是整数前缀;续接字节恒为 7 位(§5.1)。"""
        mask = (1 << prefix_bits) - 1
        value = first & mask
        if value < mask:
            return value
        shift = 0
        while True:
            b = self.byte()
            value += (b & 0x7F) << shift
            if not b & 0x80:
                return value
            shift += 7

    def string(self):
        """字面量字符串,返回 str;碰到 Huffman(H 位=1)直接放弃,不硬猜。"""
        first = self.byte()
        if first & 0x80:
            raise ValueError("huffman-encoded literal")
        n = self.prefixed(first, 7)
        raw = self.b[self.i : self.i + n]
        if len(raw) != n:
            raise IndexError("truncated string literal")
        self.i += n
        return raw.decode("latin-1")


def hpack_find_status(block):
    """尽力解 `:status`,解不出返回 None(不抛错)。

    只认:Indexed(静态表)、literal-with-incremental-index、
    literal-without-indexing / never-indexed 的新名字与静态名字。
    动态表索引、Huffman 值一律放弃 —— 那是「认不出」,不是「出错」。
    """
    try:
        cur = _Cursor(block)
        # 只扫前 64 个条目:响应头再多也轮不到我们审计
        for _ in range(64):
            if cur.i >= len(cur.b):
                break
            first = cur.byte()
            if first & 0x80:  # Indexed Header Field,7 位前缀
                idx = cur.prefixed(first, 7)
                if not 1 <= idx < len(STATIC_TABLE):
                    return None  # 动态表索引:我们没跟状态,放弃
                name, value = STATIC_TABLE[idx]
                if name == ":status":
                    return value
            elif first & 0xC0 == 0x40:  # literal with incremental indexing,6 位
                name = _name_by_index(cur.prefixed(first, 6), cur)
                value = cur.string()
                if name == ":status":
                    return value
            elif first & 0xE0 == 0x20:  # dynamic table size update,5 位
                cur.prefixed(first, 5)
            elif first & 0xF0 in (0x00, 0x10):  # without-indexing / never-indexed,4 位
                name = _name_by_index(cur.prefixed(first, 4), cur)
                value = cur.string()
                if name == ":status":
                    return value
            else:
                return None  # 保留/非法表示:后面没法跟了
        return None
    except (IndexError, ValueError, UnicodeDecodeError):
        return None


def _name_by_index(idx, cur):
    """名字索引 0 = 后面跟字面量名字;静态表命中就取表里的名字。"""
    if idx == 0:
        return cur.string()
    if 1 <= idx < len(STATIC_TABLE):
        return STATIC_TABLE[idx][0]
    raise ValueError("dynamic table name index")


# ---------------------------------------------------------------- 帧层

class Deadline(Exception):
    """到点没等到帧:不是错误。"""


class Eof(Exception):
    """服务端断了 TCP / TLS 关闭通知。"""


class H2:
    """一个裸 h2 连接:发什么帧由 scenario 决定,不做任何「帮你补」的事。"""

    def __init__(self, host, port, use_tls, sni, timeout):
        self.host = host
        self.port = port
        self.use_tls = use_tls
        self.sni = sni
        self.timeout = timeout
        self.sock = None
        self.rbuf = b""
        self.alpn = None

    # ---- 连接 ----

    def connect(self):
        # 先 TCP 再 TLS:prior knowledge 不做 Upgrade,直接当 h2 连接用
        sock = socket.create_connection((self.host, self.port), self.timeout)
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if self.use_tls:
            # 自签证书环境:不校验,只要求 ALPN 选中 h2
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
            ctx.set_alpn_protocols(["h2"])
            sock = ctx.wrap_socket(sock, server_hostname=self.sni or self.host)
            self.alpn = sock.selected_alpn_protocol()
        self.sock = sock

    def close(self):
        if self.sock is not None:
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None

    def shutdown_write(self):
        """半关:让服务端看到 FIN,但还留着读侧看它什么反应。"""
        try:
            self.sock.shutdown(socket.SHUT_WR)
        except OSError:
            pass

    # ---- 发 ----

    def send(self, data):
        try:
            self.sock.sendall(data)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError) as exc:
            # 对端已经断了:这是正常结局,不该算客户端出错
            raise Eof() from exc

    def frame(self, ftype, flags, stream_id, payload=b""):
        """通用编码:24 位长度 + type + flags + 31 位 stream id。"""
        if len(payload) > 0xFFFFFF:
            raise ValueError("payload too large for one frame")
        head = (
            len(payload).to_bytes(3, "big")
            + bytes([ftype & 0xFF, flags & 0xFF])
            + (stream_id & 0x7FFFFFFF).to_bytes(4, "big")
        )
        self.send(head + payload)
        return len(head) + len(payload)

    def settings(self, items, ack=False, payload=None):
        """items=[(id, value)];payload 显式给就能造 ACK 带载荷的非法帧。"""
        if payload is None:
            payload = b"".join(
                i.to_bytes(2, "big") + v.to_bytes(4, "big") for i, v in items
            )
        return self.frame(SETTINGS, FLAG_ACK if ack else 0, 0, payload)

    def handshake(self, items=None):
        """预置 + SETTINGS:合法客户端的最小开场。"""
        self.send(PREFACE)
        if items is None:
            items = [(SET_MAX_FRAME_SIZE, DEFAULT_MAX_FRAME)]
        self.settings(items)

    def headers(self, stream_id, block, end_stream=True, end_headers=True, flags=0):
        f = flags
        if end_stream:
            f |= FLAG_END_STREAM
        if end_headers:
            f |= FLAG_END_HEADERS
        return self.frame(HEADERS, f, stream_id, block)

    def data(self, stream_id, payload, end_stream=False):
        return self.frame(DATA, FLAG_END_STREAM if end_stream else 0, stream_id, payload)

    def rst(self, stream_id, error=0x8):  # 默认 CANCEL
        self.frame(RST_STREAM, 0, stream_id, error.to_bytes(4, "big"))

    def ping(self, payload=b"12345678", ack=False):
        self.frame(PING, FLAG_ACK if ack else 0, 0, payload)

    def window_update(self, stream_id, increment):
        self.frame(WINDOW_UPDATE, 0, stream_id, increment.to_bytes(4, "big"))

    # ---- 收 ----

    def _read_exact(self, n, deadline):
        while len(self.rbuf) < n:
            left = deadline - time.monotonic()
            if left <= 0:
                raise Deadline()
            self.sock.settimeout(min(left, self.timeout))
            try:
                chunk = self.sock.recv(65536)
            except socket.timeout:
                raise Deadline()
            except ssl.SSLError as exc:
                # 阻塞 socket 上的 want-read 不该出现;证书/协议告警交给上层
                if getattr(exc, "errno", None) in (ssl.SSL_ERROR_WANT_READ, ssl.SSL_ERROR_WANT_WRITE):
                    continue
                raise
            if not chunk:
                raise Eof()
            self.rbuf += chunk
        out, self.rbuf = self.rbuf[:n], self.rbuf[n:]
        return out

    def recv_frame(self, deadline):
        """返回 (type, flags, stream_id, payload);EOF 抛 Eof,到点抛 Deadline。"""
        head = self._read_exact(9, deadline)
        length = int.from_bytes(head[:3], "big")
        ftype, flags = head[3], head[4]
        stream_id = int.from_bytes(head[5:9], "big") & 0x7FFFFFFF
        payload = self._read_exact(length, deadline) if length else b""
        return ftype, flags, stream_id, payload


# ---------------------------------------------------------------- 观测

class Obs:
    def __init__(self):
        self.frames = []  # 服务端发回的帧类型序列
        self.headers = set()  # 收到过 HEADERS 的流
        self.done = set()  # 收到过 END_STREAM 的流
        self.data = {}  # 流 -> DATA 负载字节
        self.status = None
        self.rst = False
        self.rst_err = None
        self.rst_sid = None
        self.goaway = False
        self.goaway_err = None
        self.goaway_last = None
        self.settings_ack = False
        # 对端 SETTINGS 里公告的值,按设置项 id 存(0x6 = MAX_HEADER_LIST_SIZE)。
        self.settings = {}
        self.closed = False
        self.blocks = {}  # 流 -> 未收尾的 header block

    def stream_bytes(self, sid):
        return self.data.get(sid, 0)


def pump(c, obs, deadline, target=1, stop=None, window=True, count=True):
    """读帧到:GOAWAY / EOF / 超时 / stop(obs) 真。

    只有 GOAWAY 与断连是 pump 自己决定的终点:「读够了没」一律由调用方的
    stop 说了算。双流那种「流 1 已经收完,还要接着看流 3」的场景里,pump
    提前收就会把流 3 的响应漏掉。
    window=True 时按消耗补 WINDOW_UPDATE(流级 + 连接级):`--path /big.bin`
    这种大响应不补窗就永远读不完,那会被误记成服务端的问题。
    count=False 用于「已经 RST 掉了 / 故意不读」之后的收尾观察:帧类型照样
    记进 frames,但不再计字节、不再解 :status、不再补窗。
    """
    while time.monotonic() < deadline:
        try:
            ftype, flags, sid, payload = c.recv_frame(deadline)
        except Eof:
            obs.closed = True
            return True
        except Deadline:
            return False
        except (OSError, ssl.SSLError):
            # 连接被重置也算「服务端直接断了」
            obs.closed = True
            return True

        obs.frames.append(TYPE_NAMES.get(ftype, "UNKNOWN_0x%02X" % ftype))

        if ftype == SETTINGS:
            if flags & FLAG_ACK:
                obs.settings_ack = True
            else:
                for i in range(0, len(payload) - 5, 6):
                    ident = int.from_bytes(payload[i:i + 2], "big")
                    obs.settings["0x%02X" % ident] = int.from_bytes(payload[i + 2:i + 6], "big")
                # 合法客户端要 ACK,否则服务端可能卡在 SETTINGS 上
                try:
                    c.settings([], ack=True)
                except (OSError, Eof):
                    obs.closed = True
                    return True
        elif ftype == PING:
            if not flags & FLAG_ACK and len(payload) == 8:
                try:
                    c.ping(payload, ack=True)
                except (OSError, Eof):
                    obs.closed = True
                    return True
        elif ftype == HEADERS:
            if not count:
                continue
            obs.headers.add(sid)
            block = obs.blocks.pop(sid, b"") + payload
            if flags & FLAG_END_HEADERS:
                if sid == target and obs.status is None:
                    obs.status = hpack_find_status(block)
            else:
                obs.blocks[sid] = block
            if flags & FLAG_END_STREAM:
                obs.done.add(sid)
        elif ftype == CONTINUATION:
            if not count:
                continue
            block = obs.blocks.pop(sid, b"") + payload
            if flags & FLAG_END_HEADERS:
                if sid == target and obs.status is None:
                    obs.status = hpack_find_status(block)
            else:
                obs.blocks[sid] = block
        elif ftype == DATA:
            n = len(payload)  # 不剥 padding:尽力而为,不影响结论
            if not count:
                continue
            obs.data[sid] = obs.data.get(sid, 0) + n
            if flags & FLAG_END_STREAM:
                obs.done.add(sid)
            if window and n:
                try:
                    if sid and not flags & FLAG_END_STREAM:
                        c.window_update(sid, n)
                    c.window_update(0, n)
                except (OSError, Eof):
                    obs.closed = True
                    return True
        elif ftype == RST_STREAM:
            obs.rst = True
            obs.rst_sid = sid
            if len(payload) >= 4:
                obs.rst_err = ERROR_NAMES.get(
                    int.from_bytes(payload[:4], "big"), "UNKNOWN"
                )
        elif ftype == GOAWAY:
            obs.goaway = True
            if len(payload) >= 8:
                obs.goaway_last = int.from_bytes(payload[:4], "big")
                obs.goaway_err = ERROR_NAMES.get(
                    int.from_bytes(payload[4:8], "big"), "UNKNOWN"
                )
            return True
        # PRIORITY / PUSH_PROMISE / WINDOW_UPDATE / 未知类型:记进 frames 就够

        if stop is not None and stop(obs):
            return True
    return False


def nap(seconds):
    time.sleep(seconds)


# ---------------------------------------------------------------- scenario

def _done(*sids):
    """读够了:这些流都收到了 END_STREAM。"""

    def stop(o):
        return all(s in o.done for s in sids)

    return stop


def _headers(*sids):
    """这些流都已经收到过 HEADERS。"""

    def stop(o):
        return all(s in o.headers for s in sids)

    return stop


def _body_started(o):
    """目标流开始有 body:够我们「读到一半」了。"""
    return o.stream_bytes(1) > 0


def _block(a):
    scheme = "https" if a.tls else "http"
    pairs = [
        (":method", "GET"),
        (":path", a.path),
        (":scheme", scheme),
        (":authority", a.host),
    ]
    # --header-bytes 加一个那么长的头值:测服务端的请求头上限。用 curl 量不到这条边界 ——
    # curl/nghttp2 自己先在 64 KiB 上把发送掐了(报 (55) Failed sending data),那是客户端的事。
    n = getattr(a, "header_bytes", 0)
    if n:
        pairs.append(("x-big", "a" * n))
    return hpack_encode(pairs)


def sc_baseline(c, obs, a):
    """合法 GET,读完响应:这是「其它 scenario 的异常都是相对它而言」的对照。"""
    c.handshake()
    c.headers(1, _block(a))
    pump(c, obs, time.monotonic() + a.timeout, stop=_done(1))


def sc_big_header(c, obs, a):
    """带 --header-bytes 那个长度的头值,正常读完响应:测服务端的请求头上限落在哪里。"""
    c.handshake()
    c.headers(1, _block(a))
    pump(c, obs, time.monotonic() + a.timeout, stop=_done(1))


def sc_rst_after_headers(c, obs, a):
    """拿到响应 HEADERS 就 CANCEL:测代理会不会把上游也一起撤掉。"""
    c.handshake()
    c.headers(1, _block(a))
    pump(c, obs, time.monotonic() + a.timeout, stop=_headers(1))
    if 1 in obs.headers:
        c.rst(1, 0x8)
        # 撤完之后只看它断不断连 / 会不会顺势 GOAWAY,body 不再计入
        pump(c, obs, time.monotonic() + 1.0, count=False)


def sc_rst_mid_body(c, obs, a):
    """读到部分 DATA 就 CANCEL:测半截 body 上的取消路径。"""
    c.handshake()
    c.headers(1, _block(a))
    pump(c, obs, time.monotonic() + a.timeout, stop=_body_started)
    c.rst(1, 0x8)
    pump(c, obs, time.monotonic() + 1.0, count=False)


def sc_blackhole(c, obs, a):
    """发完请求头一个字节都不读:测代理会不会被写阻塞拖死。"""
    c.handshake()
    c.headers(1, _block(a))
    nap(a.hold)
    # hold 之后再看一眼:滥用已经做完了,这次读只为记录它有没有断连
    pump(c, obs, time.monotonic() + 1.0, count=False)


def sc_half_close(c, obs, a):
    """END_STREAM 后不再读,再半关 TCP:测「流已半闭、响应还没回」的处理。"""
    c.handshake()
    c.headers(1, _block(a), end_stream=True)
    nap(a.hold)
    c.shutdown_write()
    pump(c, obs, time.monotonic() + 1.0, count=False)


def sc_two_streams_cancel_one(c, obs, a):
    """双流:两条都开起来再撤流 1,流 3 必须能跑完(隔离性)。"""
    c.handshake()
    block = _block(a)
    c.headers(1, block)
    c.headers(3, block)
    # 先让服务端把两条流都登记了,取消才有「中途撤一条」的意义
    pump(c, obs, time.monotonic() + min(2.0, a.timeout), stop=_headers(1, 3))
    c.rst(1, 0x8)
    # 流 1 撤掉后接着读:流 3 该照样跑完,pump 不许因为流 1 收完就提前退
    pump(c, obs, time.monotonic() + a.timeout, stop=_done(3))


def sc_partial_preface(c, obs, a):
    """只发 23 字节预置然后睡 2s:预置超时该断连,不该挂。"""
    c.send(PREFACE[:23])
    nap(2.0)
    pump(c, obs, time.monotonic() + 1.0, count=False)


def sc_bad_preface(c, obs, a):
    """预置差一个字节(SM -> SN):必须被拒,不能被当成 h2 会话。"""
    c.send(b"PRI * HTTP/2.0\r\n\r\nSN\r\n\r\n")
    pump(c, obs, time.monotonic() + a.timeout)


def sc_non_settings_first(c, obs, a):
    """预置后直接 HEADERS:SETTINGS 必须是第一个帧。"""
    c.send(PREFACE)
    c.headers(1, _block(a))
    pump(c, obs, time.monotonic() + a.timeout)


def sc_unknown_frame(c, obs, a):
    """type=0x99:未知帧类型必须被忽略,响应照常回。"""
    c.handshake()
    c.headers(1, _block(a))
    c.frame(0x99, 0, 0, b"ignr")
    # 未知帧该被忽略:响应必须照样跑完
    pump(c, obs, time.monotonic() + a.timeout, stop=_done(1))


def sc_oversize_data(c, obs, a):
    """DATA 长度超过我们自己通告的 MAX_FRAME_SIZE:FRAME_SIZE_ERROR。"""
    c.handshake([(SET_MAX_FRAME_SIZE, DEFAULT_MAX_FRAME)])
    c.headers(1, _block(a), end_stream=False)
    c.data(1, b"\x00" * (DEFAULT_MAX_FRAME + 1))
    pump(c, obs, time.monotonic() + a.timeout)


def sc_settings_ack_payload(c, obs, a):
    """SETTINGS+ACK 却带 6 字节载荷:ACK 帧必须空。"""
    c.send(PREFACE)
    c.settings([(SET_MAX_FRAME_SIZE, DEFAULT_MAX_FRAME)])
    c.settings([], ack=True, payload=(0x0005).to_bytes(2, "big") + (16384).to_bytes(4, "big"))
    pump(c, obs, time.monotonic() + a.timeout)


def sc_data_on_idle(c, obs, a):
    """没 HEADERS 直接往流 5 发 DATA:向 idle 流发 DATA 是 PROTOCOL_ERROR。"""
    c.handshake()
    c.data(5, b"hello")
    pump(c, obs, time.monotonic() + a.timeout)


def sc_data_on_zero(c, obs, a):
    """DATA 落在流 0:连接级流不许带 DATA。"""
    c.handshake()
    c.data(0, b"hello")
    pump(c, obs, time.monotonic() + a.timeout)


def sc_headers_on_zero(c, obs, a):
    """HEADERS 落在流 0:同上。"""
    c.handshake()
    c.headers(0, _block(a))
    pump(c, obs, time.monotonic() + a.timeout)


def sc_window_update_zero(c, obs, a):
    """WINDOW_UPDATE 增量 0:0 增量非法(RFC 7540 §6.9.1)。"""
    c.handshake()
    c.headers(1, _block(a))
    c.window_update(1, 0)
    pump(c, obs, time.monotonic() + a.timeout)


def sc_ping_invalid_length(c, obs, a):
    """PING 带 4 字节载荷:长度必须是 8。"""
    c.handshake()
    c.ping(b"1234")
    pump(c, obs, time.monotonic() + a.timeout)


def sc_continuation_without_headers(c, obs, a):
    """没有前置 HEADERS 就来 CONTINUATION:状态机外帧。"""
    c.handshake()
    c.frame(CONTINUATION, FLAG_END_HEADERS, 1, b"\x00")
    pump(c, obs, time.monotonic() + a.timeout)


def sc_headers_after_end_stream(c, obs, a):
    """END_STREAM 之后再发一个 HEADERS:半闭流上再来 HEADERS = STREAM_CLOSED。"""
    c.handshake()
    block = _block(a)
    c.headers(1, block, end_stream=True)
    c.headers(1, block, end_stream=False)
    pump(c, obs, time.monotonic() + a.timeout)


def sc_bad_hpack(c, obs, a):
    """HEADERS 里放非法 HPACK:Indexed index=64(静态表只到 61,动态表空)。"""
    c.handshake()
    c.headers(1, bytes([0x80 | 64]))
    pump(c, obs, time.monotonic() + a.timeout)


def sc_truncated_headers(c, obs, a):
    """HEADERS 不带 END_HEADERS,紧接着发 DATA 而不是 CONTINUATION。"""
    c.handshake()
    c.headers(1, _block(a), end_headers=False)
    c.data(1, b"x")
    pump(c, obs, time.monotonic() + a.timeout)


def sc_tiny_window(c, obs, a):
    """通告 INITIAL_WINDOW_SIZE=1:收 1 字节就不再补窗,服务端该卡住或报错。"""
    c.handshake(
        [(SET_INIT_WINDOW, 1), (SET_MAX_FRAME_SIZE, DEFAULT_MAX_FRAME)]
    )
    c.headers(1, _block(a))
    # 不补窗:window=False,只等到看见第一字节为止
    pump(c, obs, time.monotonic() + min(2.0, a.timeout),
         window=False, stop=_body_started)
    nap(a.hold)
    # 卡住期间不补窗,只看它会不会撑不住报错
    pump(c, obs, time.monotonic() + 1.0, count=False)


SCENARIOS = {
    "baseline": sc_baseline,
    "big-header": sc_big_header,
    "rst-after-headers": sc_rst_after_headers,
    "rst-mid-body": sc_rst_mid_body,
    "blackhole": sc_blackhole,
    "half-close": sc_half_close,
    "two-streams-cancel-one": sc_two_streams_cancel_one,
    "partial-preface": sc_partial_preface,
    "bad-preface": sc_bad_preface,
    "non-settings-first": sc_non_settings_first,
    "unknown-frame": sc_unknown_frame,
    "oversize-data": sc_oversize_data,
    "settings-ack-payload": sc_settings_ack_payload,
    "data-on-idle": sc_data_on_idle,
    "data-on-zero": sc_data_on_zero,
    "headers-on-zero": sc_headers_on_zero,
    "window-update-zero": sc_window_update_zero,
    "ping-invalid-length": sc_ping_invalid_length,
    "continuation-without-headers": sc_continuation_without_headers,
    "headers-after-end-stream": sc_headers_after_end_stream,
    "bad-hpack": sc_bad_hpack,
    "truncated-headers": sc_truncated_headers,
    "tiny-window": sc_tiny_window,
}

SCENARIO_DOC = """scenario(目标流 = 流 1;two-streams-cancel-one 的流 3 走 sibling_* 键):
  baseline                     合法 GET,读完响应
  rst-after-headers            收到响应 HEADERS 立刻 RST_STREAM CANCEL
  rst-mid-body                 收到部分 DATA 后 RST_STREAM CANCEL
  blackhole                    发完请求头一个字节都不读,睡 --hold
  half-close                   END_STREAM 后不再读,再半关 TCP
  two-streams-cancel-one       流 1/流 3 各一个 GET,撤流 1,看流 3 能不能跑完
  partial-preface              只发 23 字节预置,睡 2s
  bad-preface                  预置改一个字节(SM -> SN)
  non-settings-first           预置后直接 HEADERS
  unknown-frame                type=0x99 未知帧(应被忽略)
  oversize-data                DATA 长度超过我们通告的 MAX_FRAME_SIZE
  settings-ack-payload         SETTINGS+ACK 带 6 字节载荷
  data-on-idle                 无 HEADERS 直接往流 5 发 DATA
  data-on-zero                 DATA 落在流 0
  headers-on-zero              HEADERS 落在流 0
  window-update-zero           WINDOW_UPDATE 增量 0
  ping-invalid-length          PING 带 4 字节载荷
  continuation-without-headers 无前置 HEADERS 的 CONTINUATION
  headers-after-end-stream     END_STREAM 之后再发 HEADERS
  bad-hpack                    HEADERS 里 Indexed index=64(越界)
  truncated-headers            HEADERS 无 END_HEADERS,紧跟 DATA
  tiny-window                  通告 INITIAL_WINDOW_SIZE=1,收 1 字节就不补窗
"""

OUTPUT_DOC = """stdout(一行一条 key=value):
  scenario / frames / headers_frame / status / data_bytes / rst_stream /
  goaway / goaway_error / goaway_last_stream / conn_closed / sibling_done /
  elapsed
  另附:h2_settings_ack、rst_error、sibling_end_stream、alpn、stream_done
"""


# ---------------------------------------------------------------- 主程

def parse_addr(text):
    # 只支持 IPv4:port,代理都在 127.0.0.1
    host, sep, port = text.rpartition(":")
    if not sep or not host:
        raise ValueError("地址要写成 host:port,得到 %r" % text)
    return host, int(port)


def build_parser():
    p = argparse.ArgumentParser(
        prog="h2raw.py",
        description="裸 HTTP/2 客户端:自己拼帧,发规矩客户端发不出的东西。",
        epilog=SCENARIO_DOC + "\n" + OUTPUT_DOC,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    p.add_argument("scenario", choices=sorted(SCENARIOS), help="要跑的 scenario")
    p.add_argument("--addr", default="127.0.0.1:18802", help="目标 host:port")
    g = p.add_mutually_exclusive_group()
    g.add_argument("--h2c", action="store_true", help="明文直连(prior knowledge,不做 Upgrade)")
    g.add_argument("--tls", action="store_true", help="TLS + ALPN h2(不校验证书)")
    p.add_argument("--sni", default="", help="TLS server_hostname,默认取 --addr 的 host")
    p.add_argument("--host", default="demo.local", help=":authority")
    p.add_argument("--path", default="/big.bin", help=":path")
    p.add_argument("--timeout", type=float, default=8.0, help="整轮读帧预算(秒)")
    p.add_argument("--header-bytes", type=int, default=0, help="发一个那么长的头值(测请求头上限)")
    p.add_argument("--hold", type=float, default=6.0, help="blackhole/half-close/tiny-window 的静默时长(秒)")
    return p


def emit(out):
    for key, value in out:
        sys.stdout.write("%s=%s\n" % (key, value))
    sys.stdout.flush()


def main(argv=None):
    args = build_parser().parse_args(argv)
    obs = Obs()
    code = 0
    t0 = time.monotonic()
    try:
        host, port = parse_addr(args.addr)
        c = H2(host, port, args.tls, args.sni, args.timeout)
        try:
            c.connect()
            SCENARIOS[args.scenario](c, obs, args)
        finally:
            c.close()
    except Eof:
        # 发帧时才发现服务端断了:按「正常走完」收场
        obs.closed = True
    except (OSError, ssl.SSLError, ValueError) as exc:
        # 连不上 / 地址写错 / 帧长度离谱:算客户端自己的错
        sys.stderr.write("h2raw: %s: %s\n" % (args.scenario, exc))
        code = 2
    alpn = c.alpn if "c" in locals() else None

    out = [
        ("scenario", args.scenario),
        ("settings", ",".join(f"{k}={v}" for k, v in sorted(obs.settings.items())) or "-"),
        ("frames", ",".join(obs.frames)),
        ("headers_frame", "yes" if 1 in obs.headers else "no"),
        ("status", obs.status if obs.status else "unknown"),
        ("data_bytes", obs.stream_bytes(1)),
        ("rst_stream", "yes" if obs.rst else "no"),
        ("goaway", "yes" if obs.goaway else "no"),
        ("goaway_error", obs.goaway_err or "-"),
        ("goaway_last_stream", "-" if obs.goaway_last is None else obs.goaway_last),
        ("conn_closed", "yes" if obs.closed else "no"),
        (
            "sibling_done",
            "-"
            if args.scenario != "two-streams-cancel-one"
            else ("yes" if 3 in obs.headers else "no"),
        ),
        ("elapsed", "%.3f" % (time.monotonic() - t0)),
        # 附加键:不影响上面的约定,只是把细节摊开
        ("stream_done", "yes" if 1 in obs.done else "no"),
        ("h2_settings_ack", "yes" if obs.settings_ack else "no"),
        ("rst_error", obs.rst_err or "-"),
        ("sibling_end_stream", "yes" if 3 in obs.done else "no"),
        ("alpn", alpn or "-"),
    ]
    emit(out)
    return code


if __name__ == "__main__":
    sys.exit(main())
