#!/usr/bin/env python3
"""停机竞态夹具(不入库,约定同 tmp/ 里其余夹具)。

要量的东西:SIGTERM 那一瞬老进程**已经接手**的连接,有多少被切成 5xx 或空响应。
机制与方案见 docs/16 §9。

两种跑法:
    ./tmp/shutdown_race_check.py [BIN] --rounds 5              本地:起服务 → 探测 → SIGTERM
    ./tmp/shutdown_race_check.py --systemd --rounds 20 \\
        --port 443 --sni www.example.com --host-header www.example.com    部署机:restart

口径:只统计**进程退出之前发起**的探测(那才是「已接手却被切」的候选人)。之后发起的连接失败
是「端口本来就该关了」—— 那是端口关不关的问题,已由 socket unit 管,单独计数不混进来。
"""
import argparse, os, signal, socket, ssl, subprocess, sys, tempfile, threading, time, shutil

ap = argparse.ArgumentParser()
ap.add_argument("bin", nargs="?", default="target/debug/orbweb")
ap.add_argument("--systemd", action="store_true", help="不起进程,改为 systemctl restart")
ap.add_argument("--unit", default="orbweb")
ap.add_argument("--rounds", type=int, default=5)
ap.add_argument("--port", type=int, default=18046)
ap.add_argument("--host", default="127.0.0.1")
ap.add_argument("--sni", default="")
ap.add_argument("--host-header", default="a.test")
ap.add_argument("--cadence", type=float, default=0.002, help="探测间隔(秒)")
ap.add_argument("--delay-send", type=float, default=0.15, help="连上后隔多久才发请求(打登记延迟)")
ap.add_argument("--slow-parallel", type=int, default=8, help="延迟发送的探测并行几条")
ARGS = ap.parse_args()

CTX = ssl.create_default_context()
CTX.check_hostname = False
CTX.verify_mode = ssl.CERT_NONE
GOOD = ("正常", "301", "302", "200")


def classify(data):
    if not data:
        return "空响应(连上被关)"
    head = data.split(b" ", 2)
    if len(head) > 1 and head[0] in (b"HTTP/1.1", b"HTTP/1.0") and head[1][:1] in (b"2", b"3"):
        return head[1].decode(errors="replace")
    if len(head) > 1 and head[0] in (b"HTTP/1.1", b"HTTP/1.0"):
        return "5xx:" + head[1].decode(errors="replace")
    return "其它:" + data[:16].decode(errors="replace")


def one_probe(delay_send):
    """一条探测:连上 → (可选)等一会儿 → 发 → 收。"""
    try:
        s = socket.create_connection((ARGS.host, ARGS.port), 2.0)
        if ARGS.sni:
            s = CTX.wrap_socket(s, server_hostname=ARGS.sni)
        if delay_send:
            time.sleep(delay_send)
        s.sendall(f"GET / HTTP/1.1\r\nHost: {ARGS.host_header}\r\nConnection: close\r\n\r\n".encode())
        kind = classify(s.recv(4096))
        s.close()
    except Exception as exc:  # noqa: BLE001 - 要数的就是异常种类
        kind = type(exc).__name__
    return kind


def prober(results, delay_send, stop):
    """记的是**发起时刻**;分类留到报告时按窗口做。"""
    while not stop.is_set():
        t0 = time.time()
        kind = one_probe(delay_send)
        results.append((t0, round(time.time() - t0, 3), kind))
        time.sleep(ARGS.cadence)


def start_probers():
    fast, slow, stop = [], [], threading.Event()
    ths = [threading.Thread(target=prober, args=(fast, 0.0, stop), daemon=True)]
    ths += [threading.Thread(target=prober, args=(slow, ARGS.delay_send, stop), daemon=True)
            for _ in range(ARGS.slow_parallel)]
    [t.start() for t in ths]
    return fast, slow, stop, ths


def write_conf(dirpath):
    www = os.path.join(dirpath, "www")
    os.makedirs(www, exist_ok=True)
    with open(os.path.join(www, "index.html"), "w") as fh:
        fh.write("hello\n")
    conf = os.path.join(dirpath, "orbweb.yaml")
    with open(conf, "w") as fh:
        fh.write(f"""server:
  threads: 2
  daemon: false
  pid_file: "{dirpath}/orbweb.pid"
  grace_period: 5s
  shutdown_drain: 1s
listen:
  - id: web
    addr: "127.0.0.1:{ARGS.port}"
sites:
  - name: s
    server_names: [a.test]
    listen: [web]
    locations:
      - path: /
        root: "{www}"
        index: [index.html]
""")
    return conf


def wait_ready(timeout=20.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if one_probe(0.0) in GOOD:
            return True
        time.sleep(0.05)
    return False


def run_round_local():
    """本地一轮:起进程 → 探测 → SIGTERM → 统计到进程退出。返回 (快探, 慢探, 停机耗时, 退出时刻)。"""
    dirpath = tempfile.mkdtemp(prefix="orbweb-race-")
    conf = write_conf(dirpath)
    log = open(os.path.join(dirpath, "run.log"), "w")
    proc = subprocess.Popen([os.path.abspath(ARGS.bin), "run", "-c", conf], stdout=log, stderr=log)
    if not wait_ready():
        text = open(os.path.join(dirpath, "run.log"), errors="replace").read()
        log.close()
        shutil.rmtree(dirpath, ignore_errors=True)
        raise SystemExit("服务没起来:\n" + text[-600:])
    fast, slow, stop, ths = start_probers()
    time.sleep(0.4)
    t0 = time.time()
    proc.send_signal(signal.SIGTERM)
    proc.wait()
    stop_cost = time.time() - t0
    time.sleep(0.3)
    stop.set()
    [t.join(2) for t in ths]
    log.close()
    shutil.rmtree(dirpath, ignore_errors=True)
    return fast, slow, stop_cost, t0 + stop_cost


def run_round_systemd():
    """部署机一轮:探测中跑 systemctl restart。端口全程开着,窗口取 restart 本身。"""
    fast, slow, stop, ths = start_probers()
    time.sleep(0.3)
    t0 = time.time()
    subprocess.run(["systemctl", "restart", ARGS.unit], capture_output=True)
    cost = time.time() - t0
    time.sleep(0.4)
    stop.set()
    [t.join(2) for t in ths]
    return fast, slow, cost, t0 + cost


def merge(dst, src):
    for k, v in src.items():
        dst[k] = dst.get(k, 0) + v
    return dst


def report(name, rows, exit_at):
    counts, window = {}, 0
    for t0, _cost, kind in rows:
        if t0 < exit_at:
            window += 1
            k = kind
            if k == "ConnectionRefusedError":
                k = "窗口内端口没人接"
            elif k == "TimeoutError":
                k = "窗口内无响应(超时)"
        else:
            k = "退出后才发起(不计)"
        merge(counts, {k: 1})
    # 「窗口内端口没人接」在本地模式下是必然的(没 socket unit,端口真关了),它是另一件事;
    # systemd 模式下装了 socket unit,这一项必须是 0,所以留作失败。
    ignore = ("不计", ) if ARGS.systemd else ("不计", "窗口内端口没人接")
    bad = {k: v for k, v in counts.items() if k not in GOOD and not any(w in k for w in ignore)}
    print(f"  {name}:窗口内 {window} 次 → {counts}")
    return bad


def main():
    all_bad, stop_costs = {}, []
    for i in range(1, ARGS.rounds + 1):
        fast, slow, cost, exit_at = run_round_systemd() if ARGS.systemd else run_round_local()
        stop_costs.append(cost)
        merge(all_bad, report(f"第 {i} 轮 停机 {cost:.2f}s · 连上就发", fast, exit_at))
        merge(all_bad, report(f"           · 连上停 {ARGS.delay_send*1000:.0f}ms 再发 ×{ARGS.slow_parallel}",
                              slow, exit_at))
    print(f"\n== 合计 {ARGS.rounds} 轮,停机中位 {sorted(stop_costs)[len(stop_costs)//2]:.2f}s")
    if all_bad:
        print(f"   窗口内失败合计:{all_bad}")
        print(f"   平均每轮 {sum(all_bad.values())/ARGS.rounds:.2f} 次")
    else:
        print("   窗口内失败合计:{} —— 没有一条已接手的连接被切")
    return 0


sys.exit(main())
