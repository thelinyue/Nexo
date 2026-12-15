"""Linux 本机隔离弱网验收：只对新建的 veth 设置 netem，不改宿主机网络。"""
import argparse
import contextlib
import http.cookiejar
import json
import math
import os
import secrets
import socket
import socketserver
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def command(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


def wait_for(check, label):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        try:
            if result := check():
                return result
        except OSError:
            pass
        time.sleep(0.1)
    raise TimeoutError(label)


class Origin(socketserver.BaseRequestHandler):
    """单字节探测与大文件共用同一个穿透服务，模拟下载时并发交互。"""

    def handle(self):
        op = self.request.recv(1)
        if op == b"D":
            block = b"Z" * 65536
            for _ in range(128):
                self.request.sendall(block)
        elif op == b"P":
            self.request.sendall(op)


def measure():
    address = ("10.90.2.1", 22881)

    def download():
        with socket.create_connection(address, timeout=45) as stream:
            stream.sendall(b"D")
            size = 0
            while chunk := stream.recv(65536):
                if chunk != b"Z" * len(chunk):
                    raise ValueError("回源内容错误")
                size += len(chunk)
            if size != 8 * 1024 * 1024:
                raise ValueError(f"大响应不完整：{size}")
            return time.monotonic()

    def probe():
        start = time.monotonic()
        with socket.create_connection(address, timeout=20) as stream:
            stream.sendall(b"P")
            if stream.recv(1) != b"P":
                raise ValueError("探测响应错误")
        return (time.monotonic() - start) * 1000

    # 预热连接池，不把扩容前的第一批流误当作稳定吞吐量。
    with contextlib.ExitStack() as stack:
        for _ in range(4):
            stack.enter_context(socket.create_connection(address, timeout=10))
        time.sleep(1)
    idle = statistics.median(probe() for _ in range(5))
    samples = []
    with ThreadPoolExecutor(max_workers=4) as pool:
        started = time.monotonic()
        jobs = [pool.submit(download) for _ in range(4)]
        while not all(job.done() for job in jobs):
            samples.append(probe())
            time.sleep(0.08)
        elapsed = max(job.result() for job in jobs) - started
    samples.sort()
    print(json.dumps({"mbps": round(32 * 8.388608 / elapsed, 2), "samples": len(samples),
                      "idle_ms": round(idle, 2), "p50_ms": round(statistics.median(samples), 2),
                      "p95_ms": round(samples[math.ceil(len(samples) * 0.95) - 1], 2)}))


def benchmark(args, root, stack):
    # 始终从 unshare 创建的空网络开始。子进程结束后 veth 随命名空间销毁。
    if {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise RuntimeError("请在空的网络命名空间中运行")
    command("ip", "link", "set", "lo", "up")

    def start(label, *argv):
        log = stack.enter_context((root / f"{label}.log").open("wb"))
        process = subprocess.Popen(argv, stdout=log, stderr=subprocess.STDOUT)

        def stop():
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()

        stack.callback(stop)
        return process

    def network(index):
        label = f"ns{index}"
        proc = start(label, "unshare", "-n", "sh", "-c", "ip link set lo up && echo ready && exec sleep 600")
        wait_for(lambda: (root / f"{label}.log").read_text().startswith("ready"), label)
        prefix = ["nsenter", "-t", str(proc.pid), "-n"]
        command("ip", "link", "add", f"s{index}", "type", "veth", "peer", "name", f"p{index}")
        command("ip", "link", "set", f"p{index}", "netns", str(proc.pid))
        for ns, side, host in [([], "s", 1), (prefix, "p", 2)]:
            dev = f"{side}{index}"
            command(*ns, "ip", "addr", "add", f"10.90.{index}.{host}/30", "dev", dev)
            command(*ns, "ip", "link", "set", dev, "up")
        return prefix

    agent, client = network(1), network(2)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                        urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
    csrf = ""

    def api(path, body=None):
        request = urllib.request.Request("http://10.90.1.1:8280/api/v1/" + path,
            data=None if body is None else json.dumps(body).encode(),
            headers={"Content-Type": "application/json", "x-nexo-csrf": csrf})
        with opener.open(request, timeout=10) as response:
            return json.load(response)

    def configure(name, settings):
        directory = root / name
        directory.mkdir(mode=0o700)
        (directory / f"{name}.toml").write_text("\n".join(f"{k}={json.dumps(v)}" for k, v in settings.items()))
        return directory

    password = secrets.token_urlsafe(24)
    server_dir = configure("server", {"http_addr": "10.90.1.1:8280", "control_addr": "10.90.1.1:9890",
        "tunnel_addr": "10.90.1.1:9891", "udp_addr": "10.90.1.1:9891", "tunnel_endpoint": "10.90.1.1:9891",
        "public_bind": "10.90.2.1", "runtime_dir": str(root / "runtime"), "caddy.enabled": False,
        "admin.username": "admin", "admin.password": password})
    start("server", args.server_bin, "--data-dir", server_dir)
    wait_for(lambda: api("auth/status"), "Server 启动")
    csrf = api("auth/login", {"username": "admin", "password": password})["csrf_token"]
    token = api("agent-access-key", {})["token"]
    settings = {"server_url": "http://10.90.1.1:8280", "enrollment_token": token}
    if args.transport:
        settings["stream_transport"] = args.transport
    agent_dir = configure("agent", settings)
    start("origin", *agent, sys.executable, __file__, "origin")
    start("agent", *agent, args.agent_bin, "--data-dir", agent_dir)
    device = wait_for(lambda: next((d["id"] for d in api("devices") if d["status"] == "online"), None), "Agent 入网")
    # 在登记可靠流前模拟弱网，握手和第一轮 RTT 测量也经过同一条链路。
    for ns, dev in [([], "s1"), (agent, "p1")]:
        command(*ns, "tc", "qdisc", "add", "dev", dev, "root", "netem", "limit", "180", "delay",
                f"{args.rtt / 2}ms", "loss", f"{args.loss}%", "rate", "100mbit", "seed", "2799")
    api("tunnels", {"name": "load", "device_id": device, "protocol": "tcp", "public_port": 22881,
                    "local_address": "127.0.0.1", "local_port": 9955, "enabled": True})
    wait_for(lambda: api("tunnels")[0]["apply_status"] == "ready", "隧道就绪")

    def count(message):
        return (root / "server.log").read_bytes().count(message.encode())

    if args.transport == "quic":
        wait_for(lambda: count("QUIC 可靠流已就绪"), "QUIC 登记")
    result = json.loads(command(*client, sys.executable, __file__, "client"))
    used = count("业务流使用 QUIC")
    result["quic_used"] = bool(used)
    if args.transport == "tcp" and count("QUIC 可靠流已就绪"):
        raise RuntimeError("TCP 模式意外启用 QUIC")
    if args.transport == "quic" and not used:
        raise RuntimeError("业务未使用 QUIC")
    if args.failover:
        # 只丢弃隔离 Agent 发往本次测试数据端口的 UDP，保留已有 TCP 控制和数据连接。
        rule = ["OUTPUT", "-o", "p1", "-p", "udp", "--dport", "9891", "-j", "DROP"]
        ready = count("QUIC 可靠流已就绪")
        command(*agent, "iptables", "-A", *rule)
        try:
            time.sleep(9)
            command(*client, sys.executable, __file__, "echo")
        finally:
            command(*agent, "iptables", "-D", *rule)
        wait_for(lambda: count("QUIC 可靠流已就绪") > ready, "QUIC 重新登记")
        command(*client, sys.executable, __file__, "echo")
        if count("业务流使用 QUIC") <= used:
            raise RuntimeError("恢复后未重新使用 QUIC")
        result["tcp_fallback_and_recovery"] = True
    print(json.dumps(result))


if __name__ == "__main__":
    if sys.argv[1:] == ["client"]:
        measure()
    elif sys.argv[1:] == ["echo"]:
        with socket.create_connection(("10.90.2.1", 22881), timeout=3) as stream:
            stream.sendall(b"P")
            if stream.recv(1) != b"P":
                raise RuntimeError("切换后未收到回声")
    elif sys.argv[1:] == ["origin"]:
        with socketserver.ThreadingTCPServer(("127.0.0.1", 9955), Origin) as server:
            server.serve_forever()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("--server-bin", required=True)
        parser.add_argument("--agent-bin", required=True)
        parser.add_argument("--rtt", type=int, default=60)
        parser.add_argument("--loss", type=float, default=0.5)
        parser.add_argument("--transport", choices=["auto", "tcp", "quic"])
        parser.add_argument("--failover", action="store_true")
        args = parser.parse_args()
        if args.failover and args.transport != "quic":
            parser.error("--failover 需要 --transport quic")
        for key in list(os.environ):
            if key.startswith("NEXO_"):
                del os.environ[key]
        with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
            benchmark(args, Path(tmp), stack)
