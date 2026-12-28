#!/usr/bin/env python3
"""Isolated real-process checks for caching, configuration, embedded UI and upgrade."""
import http.client
import json
import os
import re
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

BIN = str(Path(os.environ.get("BIN", "target/debug/orbweb")).resolve())
PASSWORD = "ci-integration-password"
METRICS_TOKEN = "ci-metrics-token-only"


def ports(count):
    held = [socket.socket() for _ in range(count)]
    try:
        for sock in held:
            sock.bind(("127.0.0.1", 0))
        return [sock.getsockname()[1] for sock in held]
    finally:
        for sock in held:
            sock.close()


def request(port, path, method="GET", body=None, headers=None, source=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3, source_address=(source, 0) if source else None)
    try:
        conn.request(method, path, body=body, headers=headers or {})
        response = conn.getresponse()
        raw_headers = response.getheaders()
        fields = {key.lower(): value for key, value in raw_headers}
        cookies = [value.split(";", 1)[0] for key, value in raw_headers if key.lower() == "set-cookie"]
        if cookies:
            fields["set-cookie"] = "; ".join(cookies)
        return response.status, fields, response.read()
    finally:
        conn.close()


def wait_http(port, path="/"):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            return request(port, path)
        except OSError:
            time.sleep(0.1)
    raise AssertionError(f"HTTP listener {port} did not start")


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=12)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


class Origin(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/slow":
            self.server.inflight.set()
            time.sleep(1.5)
        content = self.server.identity.encode()
        self.send_response(200)
        self.send_header("Cache-Control", "public, max-age=120")
        self.send_header("Content-Length", str(len(content)))
        self.end_headers()
        self.wfile.write(content)

    def log_message(self, *_):
        pass


def main():
    origins = []
    children = []
    with tempfile.TemporaryDirectory(prefix="orbweb-ci-") as temp:
        run = Path(temp)
        try:
            for identity in ("origin-a", "origin-b"):
                server = ThreadingHTTPServer(("127.0.0.1", 0), Origin)
                server.identity = identity
                server.inflight = threading.Event()
                threading.Thread(target=server.serve_forever, daemon=True).start()
                origins.append(server)
            web_a, web_b, admin = ports(3)
            cfg = run / "orbweb.yaml"
            cfg.write_text(f'''server:
  threads: 2
  pid_file: "{run}/orbweb.pid"
  upgrade_sock: "{run}/orbweb.sock"
  grace_period: 1s
  cache:
    max_bytes: 8m
    max_object_size: 1m
  admin:
    listen: "127.0.0.1:{admin}"
    account: ci-admin
    password: {PASSWORD}
    metrics_token: {METRICS_TOKEN}
    audit_log: "{run}/audit.jsonl"
listen:
  - id: a
    addr: "127.0.0.1:{web_a}"
  - id: b
    addr: "127.0.0.1:{web_b}"
upstreams:
  a:
    servers: ["127.0.0.1:{origins[0].server_port}"]
  b:
    servers: ["127.0.0.1:{origins[1].server_port}"]
sites:
  - name: a
    server_names: [same.test]
    listen: [a]
    locations:
      - path: /
        upstream: a
        cache: true
  - name: b
    server_names: [same.test]
    listen: [b]
    locations:
      - path: /
        upstream: b
        cache: true
''')
            logs = []
            def launch(upgrade=False):
                log = open(run / f"process-{len(children)}.log", "w+")
                logs.append(log)
                args = [BIN, "run", "-c", str(cfg)] + (["--upgrade"] if upgrade else [])
                proc = subprocess.Popen(args, stdout=log, stderr=subprocess.STDOUT)
                children.append(proc)
                return proc

            old = launch()
            wait_http(admin, "/healthz")
            headers = {"Host": "same.test"}
            for i in range(4):
                for port, expected in ((web_a, b"origin-a"), (web_b, b"origin-b")):
                    status, response_headers, body = request(port, "/same", headers=headers)
                    assert (status, body) == (200, expected), (port, status, body)
                    if i:
                        assert response_headers.get("x-cache", "").upper() == "HIT", response_headers
            print("cold and warm responses are isolated across listeners")

            auth = {"Authorization": f"Bearer {PASSWORD}"}
            status, response_headers, before = request(admin, "/config", headers=auth)
            assert status == 200 and "etag" in response_headers, (status, response_headers)
            etag = response_headers["etag"]
            rejected = before + b"\n  - name: invalid\n    listen: [a]\n    locations:\n      - path: /\n        upstream: missing\n"
            status, _, _ = request(admin, "/config", "PUT", rejected, {**auth, "If-Match": etag})
            assert status == 422, f"invalid config was not rejected: {status}"
            status, new_headers, after = request(admin, "/config", headers=auth)
            assert status == 200 and before == after and new_headers.get("etag") == etag
            assert request(web_a, "/same", headers=headers)[2] == b"origin-a"
            print("rejected configuration leaves running config and traffic unchanged")

            # A request already in flight must finish against its original pool, while both
            # listeners see the new generation immediately after the successful reload.
            inflight_reload = []
            origins[0].inflight.clear()
            def old_request():
                try:
                    inflight_reload.append(request(web_a, "/slow", headers=headers))
                except Exception as error:
                    inflight_reload.append(error)
            thread = threading.Thread(target=old_request, daemon=True)
            thread.start()
            assert origins[0].inflight.wait(3), "slow request did not reach the old backend"
            source = f'servers: ["127.0.0.1:{origins[0].server_port}"]'.encode()
            target = f'servers: ["127.0.0.1:{origins[1].server_port}"]'.encode()
            assert source in before
            updated = before.replace(source, target, 1)
            status, _, _ = request(admin, "/config", "PUT", updated, {**auth, "If-Match": etag})
            assert status == 200, f"backend reload failed: {status}"
            for port in (web_a, web_b):
                status, _, body = request(port, "/fresh-generation", headers=headers)
                assert (status, body) == (200, b"origin-b"), (port, status, body)
            thread.join(timeout=3)
            assert not thread.is_alive() and inflight_reload and isinstance(inflight_reload[0], tuple), inflight_reload
            assert (inflight_reload[0][0], inflight_reload[0][2]) == (200, b"origin-a"), inflight_reload
            status, current_headers, _ = request(admin, "/config", headers=auth)
            assert status == 200
            status, _, _ = request(admin, "/config", "PUT", before, {**auth, "If-Match": current_headers["etag"]})
            assert status == 200, f"restoring original backend failed: {status}"
            status, restored_headers, _ = request(admin, "/config", headers=auth)
            assert status == 200
            etag = restored_headers["etag"]
            origins[0].inflight.clear()
            print("reload keeps in-flight requests on their original backend across listeners")

            status, login_headers, _ = request(admin, "/login", "POST", json.dumps({"password": PASSWORD}), {"Content-Type": "application/json"})
            assert status == 200 and any(k.lower() == "set-cookie" for k in login_headers)
            status, _, html = request(admin, "/ui/")
            if "--no-ui" in sys.argv:
                assert status == 404, f"API-only build unexpectedly serves UI: {status}"
                print("API-only build serves management API without embedded UI")
            else:
                assert status == 200 and html, "embedded UI entry is missing"
                asset = re.search(rb'(?:src|href)="(/ui/assets/[^"\s]+\.js)"', html)
                assert asset, "UI entry does not reference a JavaScript asset"
                status, _, body = request(admin, asset.group(1).decode())
                assert status == 200 and body, "embedded UI asset is missing"
                print("login and embedded UI entry and JavaScript asset are reachable")

            metrics_auth = {"Authorization": f"Bearer {METRICS_TOKEN}"}
            assert request(admin, "/metrics", headers=metrics_auth)[0] == 200
            assert request(admin, "/metrics", "HEAD", headers=metrics_auth)[0] == 200
            assert request(admin, "/config", headers=metrics_auth)[0] == 403
            assert request(admin, "/config", "PUT", before, {**metrics_auth, "If-Match": etag})[0] == 403
            assert request(admin, "/cache/purge", "POST", "{}", metrics_auth)[0] == 403
            print("metrics credential cannot read configuration or perform writes")

            # The claimed actor is evidence supplied by the caller, not an authenticated principal.
            changed = before + b"\n# audit integration change\n"
            update_headers = {**auth, "If-Match": etag, "X-Orbweb-Actor": "forged-admin", "X-Orbweb-Note": "ci-note"}
            status, _, _ = request(admin, "/config", "PUT", changed, update_headers)
            assert status == 200, f"authenticated configuration update failed: {status}"
            audit = run / "audit.jsonl"
            row = json.loads(audit.read_text().splitlines()[-1])
            assert row["actor"] == "ci-admin", row
            assert "forged-admin" in row.get("note", "") and "ci-note" in row["note"], row
            status, current_headers, current = request(admin, "/config", headers=auth)
            assert status == 200
            audit.rename(run / "saved-audit.jsonl")
            audit.mkdir()  # A directory cannot be opened for appending, even as root.
            status, _, _ = request(admin, "/config", "PUT", current + b"\n# audit unavailable\n", {**auth, "If-Match": current_headers["etag"]})
            assert status == 200, f"audit failure must be fail-open, got {status}"
            log_text = Path(logs[0].name).read_text(errors="replace")
            assert f"cannot write {audit}" in log_text and "WARN" in log_text, log_text[-3000:]
            print("audit attributes the authenticated principal and warns on fail-open storage errors")

            if sys.platform.startswith("linux"):
                # Linux routes the entire 127/8 block over loopback, giving two actual source IPs.
                attacker = "127.0.0.2"
                status, session_headers, _ = request(admin, "/login", "POST", json.dumps({"password": PASSWORD}), {"Content-Type": "application/json"}, source=attacker)
                assert status == 200 and "set-cookie" in session_headers
                session = {"Cookie": session_headers["set-cookie"]}
                for attempt in range(10):
                    if attempt % 2:
                        status, _, _ = request(admin, "/login", "POST", json.dumps({"password": "wrong"}), {"Content-Type": "application/json"}, source=attacker)
                    else:
                        status, _, _ = request(admin, "/status", headers={"Authorization": "Bearer wrong"}, source=attacker)
                    assert status == 401, (attempt, status)
                status, blocked, _ = request(admin, "/status", headers={"Authorization": "Bearer wrong"}, source=attacker)
                assert status == 429 and "retry-after" in blocked, (status, blocked)
                status, _, _ = request(admin, "/login", "POST", json.dumps({"password": PASSWORD}), {"Content-Type": "application/json"}, source=attacker)
                assert status == 429, status
                assert request(admin, "/whoami", headers=session, source=attacker)[0] == 200
                assert request(admin, "/whoami", headers=auth, source="127.0.0.1")[0] == 200
                print("login and bearer share the source limit without blocking another source or an existing session")

            if sys.platform.startswith("linux"):
                inflight = []
                def slow_request():
                    try:
                        inflight.append(request(web_a, "/slow", headers=headers))
                    except Exception as error:
                        inflight.append(error)
                thread = threading.Thread(target=slow_request)
                thread.start()
                assert origins[0].inflight.wait(10), "slow request did not reach origin"
                upgraded = launch(True)
                assert upgraded.wait(timeout=10) != 0, "unauthenticated upgrade was accepted"
                logs[-1].flush()
                rejection = Path(logs[-1].name).read_text(errors="replace")
                assert "--upgrade is unavailable" in rejection, rejection
                assert old.poll() is None, "upgrade attempt stopped the old process"
                for port, expected in ((web_a, b"origin-a"), (web_b, b"origin-b")):
                    status, _, body = request(port, "/same", headers=headers)
                    assert (status, body) == (200, expected), (port, status, body)
                old.send_signal(signal.SIGQUIT)
                thread.join(timeout=10)
                assert not thread.is_alive() and inflight and isinstance(inflight[0], tuple), inflight
                assert (inflight[0][0], inflight[0][2]) == (200, b"origin-a"), inflight
                assert old.poll() is None, "SIGQUIT stopped the old process"
                for port, expected in ((web_a, b"origin-a"), (web_b, b"origin-b")):
                    status, _, body = request(port, "/same", headers=headers)
                    assert (status, body) == (200, expected), (port, status, body)
                assert request(admin, "/healthz")[0] == 200
                print("Linux refuses upgrade and keeps serving after SIGQUIT")
        except Exception:
            for log in locals().get("logs", []):
                log.flush()
                print(f"--- {log.name} ---", file=sys.stderr)
                print(Path(log.name).read_text(errors="replace")[-12000:], file=sys.stderr)
            raise
        finally:
            for proc in reversed(children):
                stop(proc)
            for log in locals().get("logs", []):
                log.close()
            for origin in origins:
                origin.shutdown()
                origin.server_close()


if __name__ == "__main__":
    main()
