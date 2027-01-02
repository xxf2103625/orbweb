#!/usr/bin/env python3
"""OTLP/HTTP sink for the orbweb end-to-end check.

    collector.py PORT OUTFILE [MODEFILE]

`POST /v1/traces` 的正文一条条追加进 OUTFILE(serde_json 写出来是一行,所以一行就是一次导出)。
MODEFILE 里写一个词决定这一发怎么答,压测途中改它就行:

  200        默认,收下
  500        拒收(导出一侧要计数)
  slow       睡两秒再收下(把导出线程按住,让请求侧的队列堆起来)
  limit:N    正文超过 N 字节就 413(接收端的请求体上限:nginx 反代 OTLP 时
             `client_max_body_size` 默认就是 1 MiB);被拒的那一次**不写进 OUTFILE**,
             因为它根本没被收下 —— 这正是「整批都超」时导出侧看到的全部世界
"""

import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, outfile = int(sys.argv[1]), sys.argv[2]
modefile = sys.argv[3] if len(sys.argv) > 3 else None


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def mode(self):
        if not modefile:
            return "200"
        try:
            with open(modefile) as fh:
                return fh.read().strip() or "200"
        except OSError:
            return "200"

    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0) or 0)
        body = self.rfile.read(n)
        mode = self.mode()
        if mode == "slow":
            time.sleep(2)
        if mode.startswith("limit:"):
            try:
                limit = int(mode.split(":", 1)[1])
            except ValueError:
                limit = -1
            if 0 <= limit < len(body):
                self.send_response(413)
                payload = b'{"error":"too large"}\n'
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
        with open(outfile, "a") as fh:
            fh.write(body.decode("utf-8", "replace") + "\n")
        if mode == "500":
            self.send_response(500)
            payload = b'{"error":"no"}\n'
        else:
            self.send_response(200)
            payload = b'{"partialSuccess":{}}\n'
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
