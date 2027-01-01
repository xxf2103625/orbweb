#!/usr/bin/env python3
"""The auth service for `tmp/auth_check.sh`.

    auth-gate.py PORT LOG

The path is the verdict, so a location's `auth_request:` URL picks what it decides:

  /allow     200 + `X-Auth-User`/`X-Auth-Roles` + a body (which the front must throw away)
  /key       200 when the request carries `X-Api-Key: secret`, 403 otherwise -- the way to ask
             whether the client's own headers reached the service, and to flip one location from
             allow to deny without touching the configuration
  /deny      401 + `WWW-Authenticate` + a body
  /redirect  302 + `Location` (a login redirect is the answer a real gate gives most often)
  /huge      503 with a 300 KiB body, for the cap on how much of it is forwarded
  /slow      sleeps 5 s before answering, for `timeout:`

Every request is appended to LOG as one JSON line: what the front asked about, and the handful of
headers that say whether the client's request came through and whether orbweb's own
`X-Forwarded-*` replaced the client's copies.
"""
import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port = int(sys.argv[1])
log = sys.argv[2]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):  # silence the per-request stderr line
        pass

    def note(self):
        row = {
            "path": self.path,
            "method": self.command,
            "host": self.headers.get("Host"),
            "fwd_uri": self.headers.get("X-Forwarded-Uri"),
            "fwd_method": self.headers.get("X-Forwarded-Method"),
            "fwd_proto": self.headers.get("X-Forwarded-Proto"),
            "fwd_host": self.headers.get("X-Forwarded-Host"),
            "xff": self.headers.get("X-Forwarded-For"),
            "cookie": self.headers.get("Cookie"),
            "apikey": self.headers.get("X-Api-Key"),
            "auth": self.headers.get("Authorization"),
            # The three that must not arrive: a `Content-Length` with no body behind it makes the
            # service wait for bytes that are never coming, `Expect` makes it wait for a `100`
            # nobody sends, and `Connection` describes a hop this request is not on.
            "content_length": self.headers.get("Content-Length"),
            "expect": self.headers.get("Expect"),
            "connection": self.headers.get("Connection"),
            # A client that types the header the gate is supposed to hand out.
            "forged_user": self.headers.get("X-Auth-User"),
        }
        with open(log, "a") as fh:
            fh.write(json.dumps(row) + "\n")

    def reply(self, status, headers, body=b""):
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if body:
            self.wfile.write(body)

    def answer(self):
        self.note()
        head = self.path.split("?", 1)[0]
        if head == "/allow":
            self.reply(
                200,
                [
                    ("X-Auth-User", "bob"),
                    ("X-Auth-Roles", "a,b"),
                    ("Set-Cookie", "from_gate=1"),
                ],
                b"welcome\n",
            )
        elif head == "/key":
            if self.headers.get("X-Api-Key") == "secret":
                self.reply(200, [("X-Auth-User", "keyholder")], b"ok\n")
            else:
                self.reply(403, [("X-Auth-Reason", "no key")], b"no key\n")
        elif head == "/deny":
            self.reply(
                401,
                [("WWW-Authenticate", 'Basic realm="gate"'), ("X-Auth-Reason", "nope")],
                b"go away\n",
            )
        elif head == "/redirect":
            self.reply(302, [("Location", "https://login.test/next")])
        elif head == "/huge":
            self.reply(503, [], b"x" * (300 * 1024))
        elif head == "/slow":
            time.sleep(5)
            self.reply(200, [], b"late\n")
        else:
            self.reply(404, [], b"?\n")

    do_GET = answer
    do_HEAD = answer
    do_POST = answer


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
