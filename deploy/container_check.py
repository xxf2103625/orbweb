#!/usr/bin/env python3
"""Exercise the built image through published ports, without exposing its admin API."""
import http.client
import os
import subprocess
import tempfile
import time
from pathlib import Path

IMAGE = os.environ.get("ORBWEB_IMAGE", "orbweb:ci")


def docker(*args, check=True):
    return subprocess.run(["docker", *args], check=check, text=True, capture_output=True)


def get(port, path):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
    try:
        conn.request("GET", path)
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def mapped(container, port):
    value = docker("port", container, f"{port}/tcp").stdout.strip().splitlines()[0]
    return int(value.rsplit(":", 1)[1])


def wait_response(port, path):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            return get(port, path)
        except OSError:
            time.sleep(0.1)
    raise AssertionError(f"container port {port} did not start")


def wait_health(container, expected):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        state = docker("inspect", "--format", "{{.State.Health.Status}}", container).stdout.strip()
        if state == expected:
            return
        time.sleep(0.2)
    raise AssertionError(f"container health is {state}, expected {expected}")


def main():
    containers = []
    with tempfile.TemporaryDirectory(prefix="orbweb-container-") as temp:
        run = Path(temp)
        run.chmod(0o755)
        try:
            def start(*args):
                result = docker("run", "-d", "--health-interval=1s", "--health-start-period=0s", "--health-retries=1", *args, IMAGE)
                container = result.stdout.strip()
                containers.append(container)
                return container

            default = start("-p", "127.0.0.1::8080", "-p", "127.0.0.1::18080")
            port = mapped(default, 8080)
            assert wait_response(port, "/") == (200, b"orbweb container\n")
            assert get(port, "/healthz") == (200, b"orbweb ok\n")
            docker("exec", default, "/usr/local/bin/orbweb-healthcheck")
            wait_health(default, "healthy")
            admin_port = mapped(default, 18080)
            try:
                get(admin_port, "/healthz")
            except OSError:
                pass
            else:
                raise AssertionError("the default container unexpectedly exposed admin")
            print("default business site is published; admin stays disabled")

            cfg = run / "orbweb.yaml"
            cfg.write_text('''server:
  threads: 2
  pid_file: /tmp/orbweb.pid
  upgrade_sock: /tmp/orbweb.sock
  grace_period: 1s
listen:
  - id: web
    addr: "0.0.0.0:8123"
upstreams:
  unavailable:
    servers: ["127.0.0.1:9"]
sites:
  - name: test
    server_names: []
    default_site: true
    listen: [web]
    locations:
      - match: exact
        path: /live
        return: {status: 200, body: "custom live"}
      - path: /
        upstream: unavailable
''')
            custom = start("-p", "127.0.0.1::8123", "-v", f"{cfg}:/etc/orbweb/orbweb.yaml:ro", "-e", "ORBWEB_HEALTH_URL=http://127.0.0.1:8123/live", "-e", "ORBWEB_HEALTH_BODY=custom live")
            custom_port = mapped(custom, 8123)
            assert wait_response(custom_port, "/live") == (200, b"custom live")
            status, _ = get(custom_port, "/")
            assert status >= 500, f"unavailable upstream returned {status}"
            docker("exec", custom, "/usr/local/bin/orbweb-healthcheck")
            wait_health(custom, "healthy")
            failed = start("-e", "ORBWEB_HEALTH_BODY=wrong")
            wait_health(failed, "unhealthy")
            print("custom liveness follows its configured port and remains independent of upstream readiness; a wrong body is unhealthy")
        except Exception:
            for container in containers:
                result = docker("logs", container, check=False)
                print(f"--- container {container} ---\n{result.stdout}\n{result.stderr}")
            raise
        finally:
            for container in containers:
                docker("rm", "-f", container, check=False)


if __name__ == "__main__":
    main()
