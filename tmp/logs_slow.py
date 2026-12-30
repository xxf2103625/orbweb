#!/usr/bin/env python3
"""A backend that is late on purpose: /slow answers after 200ms so `access_log.slow` fires.

Everything else answers immediately, so the same server can serve the fast path of the same site.
"""
import time
from http.server import BaseHTTPRequestHandler, HTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802
        if self.path.startswith("/slow"):
            time.sleep(0.2)
        body = b"slow\n" if self.path.startswith("/slow") else b"fast\n"
        self.send_response(200)
        self.send_header("content-type", "text/plain")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):  # keep the harness's stderr clean
        pass


if __name__ == "__main__":
    HTTPServer(("127.0.0.1", 18097), Handler).serve_forever()
