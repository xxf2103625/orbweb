#!/usr/bin/env python3
"""WebSocket client for the round-trip checks: raw sockets, no dependency.

Every mode prints one JSON object on stdout and exits 0 only when what it came to see actually
happened, so a check is `want ... "$(... | jq -r .ok)" "true"`. Modes:

    handshake  the 101 and the headers it carries, plus the frame the backend pushes on its own
    roundtrip  text, binary, oversized and fragmented messages each come back byte for byte
    hold       keep the tunnel open in silence for --hold seconds, then prove bytes still come
               back over it (idle timeouts, reloads, concurrency limits all probe through this)

    python3 tmp/ws_client.py roundtrip --host 127.0.0.1 --port 18501
"""
import argparse
import base64
import hashlib
import json
import os
import socket
import struct
import sys
import time

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def connect(host, port, path, headers, timeout):
    sock = socket.create_connection((host, port), timeout=timeout)
    sock.settimeout(timeout)
    key = base64.b64encode(os.urandom(16)).decode()
    request = [
        "GET %s HTTP/1.1" % path,
        "Upgrade: websocket",
        "Connection: Upgrade",
        "Sec-WebSocket-Key: %s" % key,
        "Sec-WebSocket-Version: 13",
    ]
    # A caller naming its own Host (to pick a vhost) replaces the address one rather than
    # arriving with two, which is a 400 before anything else gets a look in.
    named = [h for h in headers if h.split(":", 1)[0].strip().lower() == "host"]
    request.append(named[-1] if named else "Host: %s:%d" % (host, port))
    request += [h for h in headers if h not in named]
    sock.sendall(("\r\n".join(request) + "\r\n\r\n").encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            raise EOFError("the connection ended before the handshake finished")
        buf += chunk
    head, rest = buf.split(b"\r\n\r\n", 1)
    lines = head.decode("latin-1").split("\r\n")
    status = int(lines[0].split(" ")[1])
    response = {}
    for line in lines[1:]:
        if ":" in line:
            name, value = line.split(":", 1)
            response[name.strip().lower()] = value.strip()
    expect = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
    return sock, status, response, rest, expect


class Reader:
    """Byte stream with the handshake's leftover bytes in front of it."""

    def __init__(self, sock, buf):
        self.sock = sock
        self.buf = buf

    def need(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError("the connection closed mid-frame")
            self.buf += chunk
        take, self.buf = self.buf[:n], self.buf[n:]
        return take

    def frame(self):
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


def send_frame(sock, opcode, payload, fin=True, mask=True):
    out = bytearray([0x80 | opcode if fin else opcode])
    if len(payload) < 126:
        out.append(len(payload) | (0x80 if mask else 0))
    elif len(payload) < 65536:
        out.append(126 | (0x80 if mask else 0))
        out += struct.pack("!H", len(payload))
    else:
        out.append(127 | (0x80 if mask else 0))
        out += struct.pack("!Q", len(payload))
    if mask:
        key = os.urandom(4)
        out += key + bytes(b ^ key[i % 4] for i, b in enumerate(payload))
    else:
        out += payload
    sock.sendall(bytes(out))


def read_message(reader, timeout=None):
    """One whole message: (opcode, payload), continuations joined."""
    if timeout:
        reader.sock.settimeout(timeout)
    opcode, payload, fin = reader.frame()
    while not fin and opcode in (0x0, 0x1, 0x2):
        next_opcode, more, fin = reader.frame()
        payload += more
    return opcode, payload


def close_frame(sock):
    send_frame(sock, 0x8, b"")


def mode_handshake(args):
    sock, status, response, buf, expect = connect(
        args.host, args.port, args.path, args.header_list, args.timeout
    )
    reader = Reader(sock, buf)
    report = {}
    if status == 101:
        opcode, payload = read_message(reader, args.timeout)
        report = json.loads(payload.decode())
    result = {
        "ok": status == 101 and response.get("upgrade", "").lower() == "websocket"
        and response.get("sec-websocket-accept") == expect,
        "status": status,
        "upgrade": response.get("upgrade"),
        "connection": response.get("connection"),
        "server": response.get("server"),
        "accept_ok": response.get("sec-websocket-accept") == expect,
        "backend": report,
    }
    close_frame(sock)
    try:
        read_message(reader, args.timeout)
    except (EOFError, OSError, TimeoutError):
        pass
    sock.close()
    return result


def mode_roundtrip(args):
    sock, status, response, buf, expect = connect(
        args.host, args.port, args.path, args.header_list, args.timeout
    )
    reader = Reader(sock, buf)
    if status != 101:
        return {"ok": False, "status": status}
    opcode, payload = read_message(reader, args.timeout)
    report = json.loads(payload.decode())

    checks = {}
    cases = [
        ("text", "hello orbweb".encode()),
        ("binary", bytes(range(256)) * 2),
        ("oversized", bytes((i % 251) for i in range(66000))),
    ]
    for name, payload_out in cases:
        send_frame(sock, 0x1 if name == "text" else 0x2, payload_out)
        opcode, echoed = read_message(reader, args.timeout)
        checks[name] = echoed == payload_out

    # A message split over two frames has to arrive at the backend as one.
    send_frame(sock, 0x1, b"frag", fin=False)
    send_frame(sock, 0x0, b"mented", fin=True)
    opcode, echoed = read_message(reader, args.timeout)
    checks["fragmented"] = echoed == b"fragmented"

    # A ping on the tunnel is answered by the backend, not by the proxy.
    send_frame(sock, 0x9, b"probe")
    opcode, payload = read_message(reader, args.timeout)
    checks["pong"] = opcode == 0xA and payload == b"probe"

    close_frame(sock)
    opcode, payload = read_message(reader, args.timeout)
    checks["close"] = opcode == 0x8
    sock.close()
    return {"ok": all(checks.values()), "status": status, "checks": checks, "backend": report}


def mode_hold(args):
    started = time.time()
    sock, status, response, buf, expect = connect(
        args.host, args.port, args.path, args.header_list, args.timeout
    )
    reader = Reader(sock, buf)
    if status != 101:
        return {"ok": False, "status": status, "held_ms": 0}
    read_message(reader, args.timeout)  # the backend's opening frame
    # Say nothing for a while: whoever is going to cut this tunnel does it to an idle one.
    closed_by = "self"
    try:
        end = started + args.hold
        while time.time() < end:
            try:
                opcode, payload = read_message(reader, max(end - time.time(), 0.05))
            except TimeoutError:
                break
            if opcode == 0x8:
                closed_by = "backend"
                break
            # Anything else was pushed while we were idle; keep holding.
    except (EOFError, ConnectionResetError) as exc:
        closed_by = "peer"
    held_ms = int((time.time() - started) * 1000)
    # The point of holding: bytes still have to come back afterwards. A tunnel that was cut is
    # only a finding if something tries to use it.
    echo = False
    try:
        send_frame(sock, 0x1, b"after-hold")
        opcode, payload = read_message(reader, args.timeout)
        echo = opcode in (0x1, 0x2) and payload == b"after-hold"
        close_frame(sock)
    except (EOFError, OSError, TimeoutError):
        pass
    sock.close()
    return {
        "ok": echo and closed_by == "self",
        "status": status,
        "held_ms": held_ms,
        "closed_by": closed_by,
        "echo_after_hold": echo,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["handshake", "roundtrip", "hold"])
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--path", default="/ws")
    parser.add_argument("--header", action="append", default=[])
    parser.add_argument("--hold", type=float, default=2.0)
    parser.add_argument("--timeout", type=float, default=8.0)
    args = parser.parse_args()
    args.header_list = args.header
    args.header_list = ["%s" % h for h in args.header]
    mode = {"handshake": mode_handshake, "roundtrip": mode_roundtrip, "hold": mode_hold}[args.mode]
    try:
        result = mode(args)
    except Exception as exc:  # a refused tunnel is a finding, not a traceback
        print(json.dumps({"ok": False, "error": "%s: %s" % (type(exc).__name__, exc)}))
        sys.exit(1)
    print(json.dumps(result, sort_keys=True))
    sys.exit(0 if result.get("ok") else 1)


main()
