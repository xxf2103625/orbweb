#!/usr/bin/env python3
"""Echo backend for the orbweb end-to-end check.

    echo.py PORT NAME

Routes:
  /            JSON describing the request as the backend saw it; `echo_body=1` adds the request
               body it read, so a proxy hop that lost the tail of one is visible
  /healthz     "ok" (health-check target)
  /slow?ms=N   sleep N ms, then answer (concurrency-limit target)
  /size?n=N    N bytes of 'x'
  /dead        answer 500 and hang up (passive failure target)
  /hit?cc=CC   counter that only advances on a real fetch, so a body that repeats proves a hit;
               `cc` is the Cache-Control to answer with, `etag` makes it answer 304 to a matching
               If-None-Match (revalidation target), `expires=N` answers an `Expires` header N
               seconds from now and no Cache-Control (origin-says-freshness-only target),
               `vary=FIELD` answers `Vary: FIELD`
  /vary?...    the same route under another path, so a location can key on `Vary` without sharing
               entries with the plain `/hit` tests
  /sie?...     the same route again, for the location with `cache.stale_if_error`
"""

import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, name = int(sys.argv[1]), sys.argv[2]
# Advances once per origin fetch of /hit or /vary, which is what makes a cache hit observable.
FETCHES = 0


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def read_body(self):
        """The request body, framed either way. A body left unread poisons the next request on a
        reused connection -- that is how a chunked upload turns into a 501 two requests later --
        so every route drains it, and the count of what was drained is what a test asserts on."""
        if "chunked" in (self.headers.get("Transfer-Encoding") or "").lower():
            out = b""
            while True:
                size = int(self.rfile.readline().split(b";")[0].strip() or b"0", 16)
                if size == 0:
                    line = self.rfile.readline()
                    while line not in (b"\r\n", b"\n", b""):  # trailers, then the blank line
                        line = self.rfile.readline()
                    break
                out += self.rfile.read(size)
                self.rfile.readline()  # the CRLF that closes each chunk
            return out
        return self.rfile.read(int(self.headers.get("Content-Length", 0) or 0))

    def answer(self):
        self.body_bytes = self.read_body()
        path = self.path
        query = path.split("?", 1)[1] if "?" in path else ""
        args = dict(p.split("=", 1) for p in query.split("&") if "=" in p)
        ms = int(args.get("ms", 0)) if args.get("ms", "").isdigit() else 0
        if ms:
            time.sleep(ms / 1000.0)
        if path.startswith("/slow"):
            body = f"{name} slow\n".encode()
        elif path.startswith("/size"):
            n = int(path.split("n=")[1].split("&")[0]) if "n=" in path else 1000
            body = b"x" * n
        elif path.startswith(("/hit", "/vary", "/sie", "/coded")):
            global FETCHES
            cc = args.get("cc")
            etag = f'"{name}-{FETCHES}"'
            if args.get("etag") and self.headers.get("If-None-Match") == etag:
                # The body has not changed: a conditional request costs a header exchange only.
                self.send_response(304)
                self.send_header("ETag", etag)
                if cc:
                    self.send_header("Cache-Control", cc)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            FETCHES += 1
            etag = f'"{name}-{FETCHES}"'
            body = json.dumps({"backend": name, "fetches": FETCHES}).encode() + b"\n"
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            if cc:
                self.send_header("Cache-Control", cc)
            if args.get("etag"):
                self.send_header("ETag", etag)
            if args.get("vary"):
                self.send_header("Vary", args["vary"])
            if args.get("expires", "").lstrip("-").isdigit():
                stamp = time.strftime(
                    "%a, %d %b %Y %H:%M:%S GMT", time.gmtime(time.time() + int(args["expires"]))
                )
                self.send_header("Expires", stamp)
            if args.get("reqcc"):
                # Echo what the client asked for, so a test can see the proxy forward it.
                self.send_header("X-Request-CC", self.headers.get("Cache-Control", "-"))
            if args.get("ce"):
                # A backend that negotiates codings itself, and codes the body whatever the client
                # happened to ask for: a cache keyed too coarsely for encodings hands these bytes to
                # the next reader, whoever that was.
                self.send_header("Content-Encoding", args["ce"])
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        elif path == "/healthz":
            body = b"ok\n"
        elif path.startswith("/hang"):
            # Accepts and then says nothing: the client only ever sees the proxy's
            # read timeout. The 30 s sleep outlives the request either way.
            time.sleep(30)
            return
        elif path == "/dead":
            body = b"boom\n"
            self.send_response(500)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            self.close_connection = True
            return
        else:
            described = {
                "backend": name,
                "path": path,
                "host": self.headers.get("Host"),
                "xff": self.headers.get("X-Forwarded-For"),
                # The names exactly as they arrived: a proxy that rewrites a header name's case is
                # invisible to every lookup above, all of which match case-insensitively.
                "names": list(self.headers.keys()),
                "xa": self.headers.get("X-Alpha"),
                # What the front said about a client certificate (`tmp/mtls_check.sh`). The values
                # are the point: a header the proxy strips and rewrites must arrive once, with the
                # proxy's value, not the one the client typed.
                "ssl_dn": self.headers.get("X-SSL-Client-DN"),
                "ssl_vfy": self.headers.get("X-SSL-Client-Verify"),
                # What the front said about the auth service (`tmp/auth_check.sh`): the values are
                # the point, because a `pass_headers` entry that arrives with the client's own copy
                # still in front of it is a forged identity, not a forwarded one.
                "auth_user": self.headers.get("X-Auth-User"),
                "auth_roles": self.headers.get("X-Auth-Roles"),
                "upgrade": self.headers.get("Upgrade"),
                # What the front decided about distributed tracing (`tmp/trace_check.sh`): the
                # point is the id, which has to be the gateway's own span, not the client's.
                "traceparent": self.headers.get("Traceparent"),
            }
            if args.get("echo_body"):
                # What a proxy hop did to the request body, which is the only way to see a tail
                # that went missing: the bytes read are counted, not trusted.
                described["body"] = self.body_bytes.decode("utf-8", "replace")
            # Counted for every request, so a body limit that stops a stream can be told apart
            # from one that eats or duplicates bytes on its way through.
            described["body_bytes"] = len(self.body_bytes)
            body = json.dumps(described).encode() + b"\n"
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = answer
    do_HEAD = answer
    do_POST = answer


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
