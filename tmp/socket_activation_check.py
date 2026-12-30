#!/usr/bin/env python3
"""监听 fd 继承的端到端检查(不入库,约定同 tmp/ 里其余夹具)。

systemd 的 socket activation 在本机没法直接演,但它的物理本质可以在任何 unix 上演:
**监听 socket 由父进程持有,子进程只是拿 fd 3 去 accept**。父进程不退出,端口就一直开着,
所以「老进程没了、新进程还没起来」那一段里,连接不会吃 ConnectionRefused,而是排在
accept 队列里等新进程来收。这个脚本就是那个「父进程」。

跑法:./tmp/socket_activation_check.py [BIN]
"""
import os, socket, ssl, subprocess, sys, tempfile, threading, time, shutil

BIN = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/debug/orbweb")
PORT = int(os.environ.get("SA_PORT", "18044"))
PASS = FAIL = 0


def ok(label):
    global PASS
    PASS += 1
    print(f"  ok   {label}")


def bad(label):
    global FAIL
    FAIL += 1
    print(f"  BAD  {label}")


def want(label, got, exp):
    if got == exp:
        ok(f"{label} ({got})")
    else:
        bad(f"{label}: 期望 {exp},实得 {got}")


def write_conf(dirpath, port, extra="", server_extra=""):
    conf = os.path.join(dirpath, "orbweb.yaml")
    www = os.path.join(dirpath, "www")
    os.makedirs(www, exist_ok=True)
    with open(os.path.join(www, "index.html"), "w") as fh:
        fh.write("hello\n")
    with open(conf, "w") as fh:
        fh.write(f"""server:
  threads: 2
{server_extra}  daemon: false
  pid_file: "{dirpath}/orbweb.pid"
  grace_period: 5s
  shutdown_drain: 1s
  access_log:
    file: "{dirpath}/access.log"
listen:
  - id: web
    addr: "127.0.0.1:{port}"
sites:
  - name: s
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /
        root: "{www}"
        index: [index.html]
{extra}""")
    return conf


def hold_listen_socket(port):
    """扮演 systemd:自己 bind + listen,并且**不交给任何人**。"""
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(1024)
    return s


def spawn(conf, sock):
    """把持有的监听口作为 fd 3 递给子进程,并按 systemd 的约定写好环境变量。"""
    fd = sock.fileno()
    if fd != 3:
        os.dup2(fd, 3)
        fd = 3
    os.set_inheritable(fd, True)
    env = dict(os.environ, LISTEN_FDS="1", LISTEN_FDNAMES="web")
    log = open(os.path.join(os.path.dirname(conf), "run.log"), "w")
    proc = subprocess.Popen([BIN, "run", "-c", conf], stdout=log, stderr=log,
                            pass_fds=(fd,), env=env)
    return proc, log


def wait_ready(port, timeout=20.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), 0.5) as s:
                s.sendall(b"GET / HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n")
                data = s.recv(64)
            if data.startswith(b"HTTP/1.1 200"):
                return True
        except OSError:
            time.sleep(0.05)
    return False


def read_log(dirpath):
    try:
        with open(os.path.join(dirpath, "run.log"), "r", errors="replace") as fh:
            return fh.read()
    except OSError:
        return ""


def probe_once(port, hits, errors):
    """一次完整探测:连上、发、收、关。异常按类型记,因为三种失败是三件不同的事:
    `ConnectionRefused` = 端口没人听(这就是要被消掉的那 0.7 s);`ConnectionReset` = 连上了
    却被硬切(在途请求没排干净);`TimeoutError` = 连上了但排在 accept 队列里等了一会儿
    —— socket activation 之后这是**预期**形状,连接不该被拒,慢一点是排队。"""
    with socket.create_connection(("127.0.0.1", port), 1.5) as s:
        s.sendall(b"GET / HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n")
        body = s.recv(4096)
    if body.startswith(b"HTTP/1.1 200"):
        hits.append(1)
    else:
        errors.append(("bad-status", ""))


def main():
    dirpath = tempfile.mkdtemp(prefix="orbweb-sa-")
    conf = write_conf(dirpath, PORT)
    held = hold_listen_socket(PORT)

    print(f"\n== 1) 用继承来的 fd 起进程(端口由父进程持有:{PORT})")
    proc, _ = spawn(conf, held)
    if wait_ready(PORT):
        ok("进程用递进来的 fd 服务上了")
    else:
        bad("进程没在服务")
    log = read_log(dirpath)
    if "socket activation: listening on 1 socket(s) held by the supervisor" in log:
        ok("日志说明用的是 supervisor 递来的 socket")
    else:
        bad("日志里没提继承的 socket:" + log[-200:])
    if "Address already in use" in log or "EADDRINUSE" in log:
        bad("它又 bind 了一次(端口已被父进程持有)")
    else:
        ok("没有重复 bind")

    print("\n== 2) 换进程(老进程 SIGTERM → 新进程接手),探测端口")
    hits, errors = [], []
    stop = threading.Event()

    def prober():
        while not stop.is_set():
            try:
                probe_once(PORT, hits, errors)
            except Exception as exc:  # noqa: BLE001 - 要数的就是异常种类
                errors.append((type(exc).__name__, ""))
            time.sleep(0.02)

    th = threading.Thread(target=prober, daemon=True)
    th.start()
    time.sleep(0.5)
    t0 = time.time()
    proc.terminate()          # systemd 的 stop
    proc.wait()
    t_stop = time.time() - t0
    proc2, _ = spawn(conf, held)   # systemd 的 start(同一个持有 socket 的父进程)
    ready2 = wait_ready(PORT, 20.0)
    time.sleep(0.5)
    stop.set()
    th.join(2)
    t_total = time.time() - t0
    print(f"  stop {t_stop:.2f}s,换完进程共 {t_total:.2f}s,探测成功 {len(hits)} 次")
    if ready2:
        ok("新进程接手后继续服务")
    else:
        bad("新进程没接手")
    kinds = {}
    for kind, _ in errors:
        kinds[kind] = kinds.get(kind, 0) + 1
    refused = kinds.get("ConnectionRefusedError", 0)
    reset = kinds.get("ConnectionResetError", 0)
    stalled = kinds.get("TimeoutError", 0) + kinds.get("bad-status", 0)
    want("端口没人听(连接被拒)次数", refused, 0)
    want("连上又被硬切的次数", reset, 0)
    print(f"  排队等到超时的探测 {stalled} 次(空窗里排队是预期,被拒不是);"
          f"其它异常 {sorted((k, v) for k, v in kinds.items() if k not in ('ConnectionRefusedError', 'ConnectionResetError', 'TimeoutError', 'bad-status'))}")

    print("\n== 3) --upgrade 与继承的 fd 同时出现要拒绝")
    proc2.terminate()
    proc2.wait()
    log3 = os.path.join(dirpath, "run3.log")
    fd = held.fileno()
    if fd != 3:
        os.dup2(fd, 3)
    os.set_inheritable(3, True)
    with open(log3, "w") as fh:
        rc = subprocess.call([BIN, "run", "-c", conf, "--upgrade"], stdout=fh, stderr=fh,
                             pass_fds=(3,), env=dict(os.environ, LISTEN_FDS="1"))
    text = open(log3, errors="replace").read()
    want("--upgrade + 继承 fd 的退出码", rc, 1)
    if "supervisor already passed this process its own" in text:
        ok("拒绝的话说清了为什么")
    else:
        bad("没说清:" + text[-200:])

    print("\n== 4) 管理口由 supervisor 持有时要认领它")
    # 管理口不在 listen[] 里,pingora 从不问它要 fd。少认这一发有两种坏法:orbweb 自己再 bind
    # 一次(端口被 supervisor 占着,EADDRINUSE,管理 API 永远起不来),或者把它当没人认领的关掉
    # 再 bind(同样起不来)。现网要的是第三种:直接服那一发,所以 systemctl restart 期间
    # 18080 一直有人听 —— 这就是 docs/05 里那条「管理页吃一发 502」的来由。
    admin_port = PORT + 7
    web5 = PORT + 2
    conf5 = write_conf(dirpath, web5, server_extra=(
        f'  admin:\n    listen: "127.0.0.1:{admin_port}"\n'
        '    account: "orbweb"\n    password: "fixture-password-24-chars"\n'))
    web_held = hold_listen_socket(web5)
    admin_held = hold_listen_socket(admin_port)
    os.dup2(web_held.fileno(), 3)
    os.dup2(admin_held.fileno(), 4)
    os.set_inheritable(3, True)
    os.set_inheritable(4, True)
    log5 = os.path.join(dirpath, "run5.log")
    proc5 = subprocess.Popen([BIN, "run", "-c", conf5], stdout=open(log5, "w"),
                             stderr=subprocess.STDOUT, pass_fds=(3, 4),
                             env=dict(os.environ, LISTEN_FDS="2", LISTEN_FDNAMES="web:admin"))
    ready5 = wait_ready(web5, 20.0)
    text5 = open(log5, errors="replace").read()
    if ready5:
        ok("业务口照常起来")
    else:
        bad("没起来:" + text5[-300:])
    code = ""
    deadline = time.time() + 20.0
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", admin_port), 0.5) as s:
                s.sendall(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                code = s.recv(64).split(b" ")[1].decode(errors="replace")
            break
        except (OSError, IndexError):
            time.sleep(0.1)
    want("管理口 /healthz 的状态码", code, "200")
    if "the admin api takes socket admin" in text5:
        ok("日志说明管理口那一发被认领了")
    else:
        bad("没认领:" + text5[-300:])
    if "reuses the listening socket held by the supervisor" in text5:
        ok("AdminService 服的是递进来的那一发")
    else:
        bad("没服它:" + text5[-300:])
    if "closing inherited socket admin" in text5:
        bad("管理口被当成没人认领的关掉了")
    else:
        ok("没有被当成多余的那一发关掉")
    if "Address already in use" in text5 or "EADDRINUSE" in text5:
        bad("管理口又 bind 了一次")
    else:
        ok("管理口没有重复 bind")
    proc5.terminate()
    proc5.wait()
    web_held.close()
    admin_held.close()

    print("\n== 5) 递了没人认领的 socket 要关掉并说明")
    extra = hold_listen_socket(PORT + 1)
    # fd 3 = 配置里没有的口(不该被认领),fd 4 = 配置里那个
    os.dup2(held.fileno(), 3)
    os.dup2(extra.fileno(), 4)
    os.set_inheritable(3, True)
    os.set_inheritable(4, True)
    conf4 = write_conf(dirpath, PORT + 1)
    log4 = os.path.join(dirpath, "run4.log")
    proc4 = subprocess.Popen([BIN, "run", "-c", conf4], stdout=open(log4, "w"),
                             stderr=subprocess.STDOUT, pass_fds=(3, 4),
                             env=dict(os.environ, LISTEN_FDS="2", LISTEN_FDNAMES="spare:web"))
    ok4 = wait_ready(PORT + 1, 20.0)
    proc4.terminate()
    proc4.wait()
    text4 = open(log4, errors="replace").read()
    if ok4:
        ok("只认领一个口也能起来")
    else:
        bad("没起来:" + text4[-200:])
    if "closing inherited socket spare" in text4:
        ok("没人认领的那个口被点名关掉了")
    else:
        bad("没关掉:" + text4[-300:])

    held.close()
    extra.close()
    shutil.rmtree(dirpath, ignore_errors=True)
    print(f"\n== 合计:{PASS} 条通过,{FAIL} 条失败")
    return 1 if FAIL else 0


sys.exit(main())
