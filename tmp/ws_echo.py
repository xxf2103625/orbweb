#!/usr/bin/env python3
"""Smallest RFC 6455 echo server, for the WebSocket round-trip checks.

Only what the checks need: complete the handshake, push one frame that reports the headers the
handshake arrived with (so a test can see what the proxy forwarded without a second channel),
then echo every frame back until the client closes. Frames are parsed to the end of the payload,
including the 16- and 64-bit length forms and continuation frames, because a proxy that loses a
byte mid-frame is the failure this exists to find.

    python3 tmp/ws_echo.py PORT [ID]
"""
import base64
import hashlib
import socket
import struct
import sys
import threading

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def read_until_headers(conn):
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = conn.recv(4096)
        if not chunk:
            raise EOFError("handshake ended mid-header")
        buf += chunk
    head, rest = buf.split(b"\r\n\r\n", 1)
    lines = head.decode("latin-1").split("\r\n")
    request = lines[0]
    headers = {}
    for line in lines[1:]:
        if ":" in line:
            name, value = line.split(":", 1)
            headers[name.strip().lower()] = value.strip()
    return request, headers, rest


class Stream:
    """Bytes off the socket, with what a frame did not use kept for the next one.

    Two frames sent back to back -- a fragmented message, a ping right after a body -- arrive in
    one segment. A reader that hands its leftover bytes back and forgets them loses the second
    frame, which is a hang, not an error.
    """

    def __init__(self, conn, buf=b""):
        self.conn = conn
        self.buf = buf

    def need(self, n):
        while len(self.buf) < n:
            chunk = self.conn.recv(65536)
            if not chunk:
                raise EOFError("connection closed mid-frame")
            self.buf += chunk
        take, self.buf = self.buf[:n], self.buf[n:]
        return take

    def frame(self):
        """One frame as (opcode, payload, fin)."""
        first = self.need(2)
        fin = first[0] & 0x80 != 0
        opcode = first[0] & 0x0F
        masked = first[1] & 0x80 != 0
        length = first[1] & 0x7F
        if length == 126:
            length = struct.unpack("!H", self.need(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", self.need(8))[0]
        mask = self.need(4) if masked else None
        payload = self.need(length)
        if mask:
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        return opcode, payload, fin

def frame(opcode, payload, fin=True):
    out = bytearray([0x80 | (opcode if fin else opcode)])
    if len(payload) < 126:
        out.append(len(payload))
    elif len(payload) < 65536:
        out.append(126)
        out += struct.pack("!H", len(payload))
    else:
        out.append(127)
        out += struct.pack("!Q", len(payload))
    out += payload
    return bytes(out)


def serve(conn, name):
    request, headers, buf = read_until_headers(conn)
    stream = Stream(conn, buf)
    method, target, _version = request.split(" ", 2)
    if headers.get("upgrade", "").lower() != "websocket":
        # Not an upgrade: answer like the plain backends do, so a mis-forwarded request is
        # visible as one instead of a hung connection.
        body = ('{"backend": "%s", "handshake": false, "method": "%s", "path": "%s"}'
                % (name, method, target)).encode()
        conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                     + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        conn.close()
        return

    key = headers.get("sec-websocket-key", "")
    accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
    conn.sendall(
        ("HTTP/1.1 101 Switching Protocols\r\n"
         "Upgrade: websocket\r\n"
         "Connection: Upgrade\r\n"
         "Sec-WebSocket-Accept: %s\r\n\r\n" % accept).encode()
    )
    # Report the handshake as it arrived. A proxy that drops `Upgrade`, rewrites `Connection` or
    # appends its own XFF shows up here, in the stream the client is about to read.
    report = {"backend": name, "handshake": True, "path": target}
    for field in ("upgrade", "connection", "sec-websocket-version", "x-forwarded-for",
                  "x-forwarded-proto", "authorization"):
        report[field.replace("-", "_")] = headers.get(field)
    import json
    conn.sendall(frame(0x1, json.dumps(report, sort_keys=True).encode()))

    echoed = bytearray()
    while True:
        opcode, payload, fin = stream.frame()
        if opcode == 0x8:  # close: mirror it and stop
            conn.sendall(frame(0x8, payload))
            break
        if opcode == 0x9:  # ping -> pong
            conn.sendall(frame(0xA, payload))
            continue
        if opcode == 0xA:  # pong: nothing to do
            continue
        if opcode == 0x0:  # continuation: the echo is the whole message
            echoed += payload
            if fin:
                conn.sendall(frame(0x2, bytes(echoed)))
                echoed = bytearray()
            continue
        if not fin:  # first fragment of a split message
            echoed += payload
            continue
        conn.sendall(frame(opcode, payload))
    conn.shutdown(socket.SHUT_RDWR)
    conn.close()


def main():
    port = int(sys.argv[1])
    name = sys.argv[2] if len(sys.argv) > 2 else "ws-a"
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", port))
    srv.listen(16)
    while True:
        conn, _ = srv.accept()
        threading.Thread(target=serve, args=(conn, name), daemon=True).start()


main()
