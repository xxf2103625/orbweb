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


def request(port, path, method="GET", body=None, headers=None, source=None, timeout=3):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout, source_address=(source, 0) if source else None)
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

def stranger_knocks(path, seconds=3.0):
    """Knock on the transfer socket as another account until the handover is over.

    Only ever called in a forked child. Knocking repeatedly rather than once matters: the receiving
    end accepts for as long as it takes the real predecessor to show up, and which of the two
    connections lands first is a race. Refusals cost microseconds, so a knock every few milliseconds
    cannot starve the predecessor out of the queue, while a single knock could simply arrive late.
    """
    try:
        os.setgid(65534)
        os.setuid(65534)
    except OSError:
        return False
    got_in = False
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline and os.path.exists(path):
        try:
            probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            probe.settimeout(0.2)
            probe.connect(path)
            got_in = True
            probe.close()
        except OSError:
            pass
        time.sleep(0.005)
    return got_in


class Origin(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.split("?", 1)[0] == "/slow":
            self.server.inflight.set()
            if self.path == "/slow?upgrade=1":
                self.server.upgrade_release.wait(15)
            else:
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
                server.upgrade_release = threading.Event()
                threading.Thread(target=server.serve_forever, daemon=True).start()
                origins.append(server)
            web_a, web_b, admin = ports(3)
            cfg = run / "orbweb.yaml"
            cfg.write_text(f'''server:
  threads: 2
  pid_file: "{run}/orbweb.pid"
  upgrade_sock: "{run}/orbweb.sock"
  grace_period: 5s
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

            test_args = [BIN, "run", "-c", str(cfg), "--test"]
            busy_test = subprocess.run(test_args, capture_output=True, timeout=10)
            assert busy_test.returncode != 0, "--test did not detect occupied listeners"
            if sys.platform.startswith("linux"):
                preflight = subprocess.run(test_args + ["--upgrade"], capture_output=True, timeout=10)
                assert preflight.returncode == 0, preflight.stderr
                assert old.poll() is None, "--test --upgrade stopped the old process"
                assert (run / "orbweb.pid").read_text().strip() == str(old.pid)
                for port, expected in ((web_a, b"origin-a"), (web_b, b"origin-b")):
                    status, _, body = request(port, "/same", headers=headers)
                    assert (status, body) == (200, expected), (port, status, body)

                inflight = []
                origins[0].inflight.clear()
                def slow_request():
                    try:
                        inflight.append(request(web_a, "/slow?upgrade=1", headers=headers, timeout=20))
                    except Exception as error:
                        inflight.append(error)
                thread = threading.Thread(target=slow_request, daemon=True)
                thread.start()
                assert origins[0].inflight.wait(10), "slow request did not reach origin"
                assert old.poll() is None, "old process exited before handover"

                traffic = {web_a: [], web_b: []}
                ready = {web_a: threading.Event(), web_b: threading.Event()}
                finish = threading.Event()
                def probe(port):
                    while not finish.is_set():
                        try:
                            traffic[port].append(request(port, "/same", headers=headers))
                        except Exception as error:
                            traffic[port].append(error)
                        ready[port].set()
                        finish.wait(0.05)
                probes = [threading.Thread(target=probe, args=(port,), daemon=True) for port in traffic]
                for probe_thread in probes:
                    probe_thread.start()
                try:
                    assert all(event.wait(10) for event in ready.values()), "traffic probes did not start"
                    upgraded = launch(True)
                    deadline = time.monotonic() + 10
                    while time.monotonic() < deadline:
                        if "SIGQUIT received" in Path(logs[0].name).read_text(errors="replace"):
                            break
                        assert old.poll() is None and upgraded.poll() is None, "process exited before SIGQUIT"
                        time.sleep(0.05)
                    else:
                        raise AssertionError("old process did not receive SIGQUIT")
                    assert thread.is_alive(), "slow request finished before handover"
                    origins[0].upgrade_release.set()
                    assert old.wait(timeout=40) == 0, "old process failed during handover"
                    assert upgraded.poll() is None, "upgraded process exited"
                    for port, expected in ((web_a, b"origin-a"), (web_b, b"origin-b")):
                        status, _, body = request(port, "/same", headers=headers)
                        assert (status, body) == (200, expected), (port, status, body)
                finally:
                    origins[0].upgrade_release.set()
                    finish.set()
                    for probe_thread in probes:
                        probe_thread.join(timeout=5)
                for port, expected in ((web_a, b"origin-a"), (web_b, b"origin-b")):
                    assert traffic[port] and all(isinstance(item, tuple) and (item[0], item[2]) == (200, expected) for item in traffic[port]), (port, traffic[port])
                thread.join(timeout=10)
                assert not thread.is_alive() and inflight and isinstance(inflight[0], tuple), inflight
                assert (inflight[0][0], inflight[0][2]) == (200, b"origin-a"), inflight
                assert (run / "orbweb.pid").read_text().strip() == str(upgraded.pid)
                wait_http(admin, "/healthz")
                print("Linux upgrade drains the old process while both listeners and in-flight requests continue")

                # A peer that connects to the transfer socket and says nothing used to stall the
                # handover forever: the receiving end accepted a *blocking* socket and read the
                # descriptors off it, so whoever connected first owned the handover -- and the
                # socket was 0666, so that anyone could be whoever connected first. Now the mode is
                # 0600, the peer's identity is read from the kernel, and a silent peer costs one
                # bounded attempt while the listener keeps waiting for the real predecessor.
                transfer = run / "orbweb.sock"
                before = transfer.stat().st_ino if transfer.exists() else None
                noisy = launch(True)
                deadline = time.monotonic() + 15
                while time.monotonic() < deadline:
                    if transfer.exists() and (before is None or transfer.stat().st_ino != before):
                        break
                    assert noisy.poll() is None, "the successor died before binding the transfer socket"
                    time.sleep(0.001)
                else:
                    raise AssertionError("the successor never bound the transfer socket")
                mode = transfer.stat().st_mode & 0o777
                assert mode == 0o600, f"the transfer socket is reachable by others: {oct(mode)}"

                # Open the name on purpose: SO_PEERCRED has to hold even when the path stops being
                # private, which is the only case where the kernel's word is all that is left.
                os.chmod(run, 0o711)
                os.chmod(transfer, 0o666)
                if os.geteuid() == 0:
                    stranger = os.fork()
                    if stranger == 0:
                        # exit 3 = the foreign account got connections through, which is what the
                        # receiving end has to survive; it keeps knocking alongside the assertions
                        os._exit(3 if stranger_knocks(str(transfer)) else 0)
                    knock = stranger
                else:
                    # No second account to switch to: hold the socket with a silent peer of our own,
                    # which the receiver has to give up on rather than give up the upgrade over.
                    silent = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    silent.connect(str(transfer))

                assert upgraded.wait(timeout=40) == 0, \
                    "the predecessor failed to hand over with a foreign peer in the way"
                assert noisy.poll() is None, "the successor exited"
                wait_http(admin, "/healthz")
                for port, expected in ((web_a, b"origin-a"), (web_b, b"origin-b")):
                    status, _, body = request(port, "/same", headers=headers)
                    assert (status, body) == (200, expected), (port, status, body)
                if os.geteuid() != 0:
                    silent.close()
                else:
                    _, knock_status = os.waitpid(knock, 0)
                    assert os.waitstatus_to_exitcode(knock_status) == 3, \
                        "the fixture never got a foreign peer onto the transfer socket"
                logs[-2].flush()
                predecessor_log = Path(logs[-2].name).read_text(errors="replace")
                assert "listener sockets sent" in predecessor_log, \
                    "the predecessor never got its descriptors through"
                print("hostile peers on the transfer socket do not break the handover")

                # The refusal itself, with the competition out of the way. A `connect()` on a
                # listening socket succeeds as soon as the backlog has room, so in the run above the
                # stranger may never be accepted -- the predecessor can win the queue, which is the
                # right outcome and says nothing about the check. Freeze the predecessor instead:
                # its SIGQUIT stays queued, nothing arrives, and the only connections this receiver
                # can accept are the ones the fixture makes.
                noisy.send_signal(signal.SIGSTOP)
                before = transfer.stat().st_ino if transfer.exists() else None
                frozen = launch(True)
                deadline = time.monotonic() + 15
                while time.monotonic() < deadline:
                    if transfer.exists() and (before is None or transfer.stat().st_ino != before):
                        break
                    assert frozen.poll() is None, "the successor died before binding the transfer socket"
                    time.sleep(0.001)
                else:
                    raise AssertionError("the successor never bound the transfer socket")
                os.chmod(run, 0o711)
                os.chmod(transfer, 0o666)
                if os.geteuid() == 0:
                    stranger = os.fork()
                    if stranger == 0:
                        os._exit(3 if stranger_knocks(str(transfer), seconds=2.0) else 0)
                else:
                    held = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    held.connect(str(transfer))
                # Nobody can send: the wait has to end on its own budget, not hang.
                assert frozen.wait(timeout=40) != 0, \
                    "a receiver with nothing arriving must give up within its budget and exit non-zero"
                if os.geteuid() != 0:
                    held.close()
                else:
                    _, knock_status = os.waitpid(stranger, 0)
                    assert os.waitstatus_to_exitcode(knock_status) == 3, \
                        "the fixture never got a foreign peer onto the transfer socket"
                # Let the frozen predecessor run again before it is signalled: a signal sent to a
                # stopped process stays queued, and `stop()` would wait for a handler that cannot run.
                noisy.send_signal(signal.SIGCONT)
                logs[-1].flush()
                frozen_log = Path(logs[-1].name).read_text(errors="replace")
                assert "No listening fd arrived" in frozen_log, \
                    "the give-up has to say what it waited for: " + frozen_log[-400:]
                if os.geteuid() == 0:
                    assert "Refusing a handover connection" in frozen_log, \
                        "the receiver took a connection from another account"
                    print("a peer of another account is refused by SO_PEERCRED")
                else:
                    assert "Refusing a handover connection" not in frozen_log, \
                        "a peer of our own account is not the one to refuse"
                    print("a silent peer is waited on, then the budget runs out and says so")

                stop(noisy)
                stop(upgraded)
                cold = launch(True)
                wait_http(admin, "/healthz")
                assert cold.poll() is None, "cold --upgrade exited"
                assert (run / "orbweb.pid").read_text().strip() == str(cold.pid)
                for port, expected in ((web_a, b"origin-a"), (web_b, b"origin-b")):
                    status, _, body = request(port, "/same", headers=headers)
                    assert (status, body) == (200, expected), (port, status, body)
                status, _, body = request(admin, "/status", headers=auth)
                assert status == 200 and json.loads(body).get("handover") is None, body
                logs[-1].flush()
                assert "holds no running orbweb" in Path(logs[-1].name).read_text(errors="replace")
                print("cold --upgrade binds fresh; --test --upgrade leaves the running process alone")
            else:
                rejected_upgrade = subprocess.run([BIN, "run", "-c", str(cfg), "--upgrade"], capture_output=True, timeout=10)
                assert rejected_upgrade.returncode != 0 and b"Linux only" in rejected_upgrade.stderr, rejected_upgrade.stderr
                assert old.poll() is None, "rejected upgrade stopped the old process"
                print("--upgrade is rejected on this platform; Linux handover was not tested")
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
