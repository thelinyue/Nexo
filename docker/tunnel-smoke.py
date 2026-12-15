#!/usr/bin/env python3
"""使用独立临时目录和随机回环端口验证真实 Server + Agent + Caddy，不连接公网 CA。"""
import argparse
import base64
import concurrent.futures
import gzip
import hashlib
import http.client
import http.cookiejar
import http.server
import json
import os
from pathlib import Path
import socket
import shutil
import socketserver
import ssl
import sqlite3
import stat
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
import urllib.parse
import uuid


TAIL = b"\x00half-close-complete"


class Echo(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            while chunk := self.request.recv(65536):
                self.request.sendall(chunk)
            self.request.sendall(TAIL)
        except (OSError, ConnectionError):
            pass


class Origin(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    cancelled = threading.Event()

    def handle(self):
        try:
            super().handle()
        except (ConnectionResetError, ConnectionAbortedError):
            pass  # 重启或停用时，既有回源连接会被主动关闭。

    def do_GET(self):
        if self.path == "/logo.svg":
            payload = b"<svg>" + b" " * 4096 + b"</svg>"
            self.send_response(200)
            self.send_header("Cache-Control", "public, max-age=60")
            self.send_header("Content-Type", "image/svg+xml")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        if self.path == "/seek.js" and self.headers.get("Range"):
            # 使用静态资源后缀，确认 Range 优先于压缩及重试分支。
            start, end = map(int, self.headers["Range"].removeprefix("bytes=").split("-"))
            if self.headers.get("If-Range") != '"media"' or end >= 67108864:
                self.send_error(416)
                return
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/67108864")
            self.send_header("Content-Length", str(end - start + 1))
            self.send_header("X-Origin-Port", str(self.client_address[1]))
            self.end_headers()
            try:
                for offset in range(start, end + 1, 65536):
                    block = bytes(range(256)) * 257
                    self.wfile.write(block[offset % 256:offset % 256 + min(65536, end - offset + 1)])
                    if end - start > 65536:
                        time.sleep(0.005)
            except ConnectionError:
                self.cancelled.set()
            return
        if self.headers.get("Upgrade", "").lower() == "websocket":
            accept = base64.b64encode(hashlib.sha1((self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", accept)
            self.end_headers()
            while frame := self.rfile.read(2):
                if len(frame) < 2:
                    break
                mask = self.rfile.read(4)
                payload = self.rfile.read(frame[1] & 127)
                payload = bytes(value ^ mask[i % 4] for i, value in enumerate(payload))
                self.wfile.write(bytes([0x81, len(payload)]) + payload)
                self.wfile.flush()
            self.close_connection = True
            return
        payload = b"nexo-real-origin\n" if urllib.parse.urlsplit(self.path).path != "/large" else bytes(range(256)) * 32768
        self.send_response(200)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *args):
        pass


class EchoServer(socketserver.ThreadingTCPServer):
    daemon_threads = True
    allow_reuse_address = True


class LocalDns(http.server.BaseHTTPRequestHandler):
    """仅供 Rust 测试程序使用的 DNS API；记录保留在内存，重启/备份恢复仍走真实协调。"""
    def do_GET(self):
        self.dispatch()

    do_POST = do_PUT = do_DELETE = do_GET

    def dispatch(self):
        url = urllib.parse.urlsplit(self.path)
        prefix = "/client/v4/zones/zone/dns_records"
        if not (url.path == prefix or url.path.startswith(prefix + "/")) or self.headers.get("Authorization") != "Bearer smoke-only":
            self.send_error(403)
            return
        with self.server.records_lock:
            record_id = url.path.removeprefix(prefix).strip("/")
            if self.command == "GET":
                name = urllib.parse.parse_qs(url.query).get("name", [""])[0]
                result = [r for r in self.server.records.values() if r["name"] == name]
            elif self.command == "DELETE":
                result = self.server.records.pop(record_id)
            else:
                result = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                assert result["name"].endswith(".nexo-smoke.localhost")
                result["id"] = record_id or str(uuid.uuid4())
                self.server.records[result["id"]] = result
            payload = json.dumps({"success": True, "result": result}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *args):
        pass


def port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def wait_for(check, label, timeout=45):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            value = check()
            if value:
                return value
        except (OSError, ValueError, urllib.error.URLError) as error:
            last = str(error)
        time.sleep(0.2)
    raise AssertionError(f"等待超时：{label}；最后结果：{last}")


def exchange(public_port, payload):
    with socket.create_connection(("127.0.0.1", public_port), timeout=20) as stream:
        def write():
            stream.sendall(payload)
            stream.shutdown(socket.SHUT_WR)
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            sending = pool.submit(write)
            received = bytearray()
            while chunk := stream.recv(65536):
                received.extend(chunk)
            sending.result()
        assert received == payload + TAIL, f"TCP 字节不匹配：收到 {len(received)} 字节"


class Harness:
    def __init__(self, args):
        self.args = args
        self.transport = getattr(args, "transport", None)
        self.root = Path(tempfile.mkdtemp(prefix="nexo-e2e-"))
        self.ports = {key: port() for key in ["api", "control", "data", "admin", "http", "https", "https_default", "public"]}
        assert len(set(self.ports.values())) == len(self.ports)
        self.url = f"http://127.0.0.1:{self.ports['api']}"
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
        self.csrf = ""
        self.processes = []
        self.logs = []
        self.checks = []
        self.server = None
        self.agent = None
        self.server_test_bin = getattr(args, "server_test_bin", None) or os.environ.get("NEXO_SMOKE_SERVER_TEST_BIN")
        self.dns = None
        if self.server_test_bin:
            self.dns = http.server.ThreadingHTTPServer(("127.0.0.1", 0), LocalDns)
            self.dns.records = {}
            self.dns.records_lock = threading.Lock()
            threading.Thread(target=self.dns.serve_forever, daemon=True).start()

    def check(self, text):
        self.checks.append(text)
        print("PASS", text, flush=True)

    def before_restart(self, device, tcp, secure):
        """可由证书续签验收复用当前真实转发环境。"""
        pass

    def verify_direct_analytics(self, device, tcp, secure):
        binary = getattr(self.args, "agent_test_bin", None) or os.environ.get("NEXO_SMOKE_AGENT_TEST_BIN")
        if not binary:
            return
        def summary(service):
            return self.api(f"traffic/analytics/summary?range=1h&tunnel_id={service['id']}")["totals"]
        before = summary(secure)
        tcp_before = summary(tcp)
        report = self.root / "direct-observations.json"
        with sqlite3.connect(self.root / "server/nexo.db") as db:
            db.execute("UPDATE tunnels SET ipv6_direct_enabled=1 WHERE id=?", (secure["id"],))
        try:
            environment = dict(os.environ, NEXO_TEST_CADDY_BIN=str(Path(self.args.caddy_bin).resolve()),
                NEXO_TEST_DIRECT_IDENTITY=str(self.root / "agent/identity.json"), NEXO_TEST_DIRECT_SERVICE=secure["id"],
                NEXO_TEST_DIRECT_REJECTED_SERVICE=tcp["id"], NEXO_TEST_DIRECT_ENDPOINT=f"127.0.0.1:{self.ports['data']}",
                NEXO_TEST_DIRECT_REPORT=str(report))
            subprocess.run([str(Path(binary).resolve()), "--ignored", "--exact", "direct::tests::real_caddy_direct_range_upload_upgrade_authorization_and_revoke", "--nocapture"], env=environment, check=True, timeout=90)
            facts = json.loads(report.read_text())
            after = summary(secure)
            assert after["requests"] - before["requests"] == len(facts), "重连重放导致重复计数或漏报"
            for key in ("to_origin", "to_public"):
                assert after[key] - before[key] == sum(e[key] for e in facts), key
            assert summary(tcp) == tcp_before, "非直连服务接受了伪造的直连事件"
            entries = self.api(f"traffic/analytics/requests?tunnel_id={secure['id']}")["items"]
            direct = [e for e in entries if e["node"] == f"direct:{device}"]
            assert len(direct) == len(facts)
            assert all("?" not in e["path"] and "visitor" not in e for e in direct)
            self.check("IPv6 回环 Caddy 事实经真实 Agent mTLS/Yamux 上报，重连重放去重、服务权限和双向字节一致")
        finally:
            with sqlite3.connect(self.root / "server/nexo.db") as db:
                db.execute("UPDATE tunnels SET ipv6_direct_enabled=0 WHERE id=?", (secure["id"],))

    def api(self, path, method="GET", body=None):
        request = urllib.request.Request(self.url + "/api/v1/" + path, data=json.dumps(body).encode() if body is not None else None, method=method, headers={"Content-Type": "application/json", "x-nexo-csrf": self.csrf})
        with self.opener.open(request, timeout=10) as response:
            return json.load(response)

    def launch(self, name, binary, config):
        log = open(self.root / f"{name}-{len(self.logs)}.log", "wb")
        self.logs.append(log)
        directory = Path(config.pop("data_dir"))
        directory.mkdir(parents=True, exist_ok=True)
        component = "agent" if "server_url" in config else "server"
        if component == "server":
            config["runtime_dir"] = str(self.root / "runtime")
        (directory / f"{component}.toml").write_text("\n".join(f"{key} = {json.dumps(value, ensure_ascii=False)}" for key, value in config.items()), encoding="utf-8")
        command = [str(Path(binary).resolve()), "--data-dir", str(directory)]
        environment = os.environ.copy()
        if component == "server" and self.server_test_bin:
            command = [str(Path(self.server_test_bin).resolve()), "--ignored", "--exact", "tests::smoke_server_process", "--nocapture"]
            environment.update(NEXO_TEST_SMOKE_DATA_DIR=str(directory), NEXO_TEST_DNS_ENDPOINT=f"http://127.0.0.1:{self.dns.server_port}")
            environment["NEXO_TEST_SMOKE_CA"] = str(self.root / "server/caddy-storage/pki/authorities/local/root.crt")
        process = subprocess.Popen(command, env=environment, stdout=log, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        self.processes.append(process)
        return process

    def prepare_local_certificates(self):
        # 提前准备主域、泛域及旧具体服务证书，DNS 模式从已有缓存加载，不访问公共 CA。
        storage = self.root / "server/caddy-storage"
        if storage.exists():
            return
        config = self.root / "local-ca.json"
        config.write_text(json.dumps({"admin": {"listen": f"127.0.0.1:{self.ports['admin']}"},
            "storage": {"module": "file_system", "root": str(storage)},
            "apps": {"pki": {"certificate_authorities": {"local": {"install_trust": False}}},
                "tls": {"certificates": {"automate": ["nexo-smoke.localhost", "*.nexo-smoke.localhost", "secure.nexo-smoke.localhost"]},
                    "automation": {"policies": [{"issuers": [{"module": "internal"}]}]}}}}), encoding="utf-8")
        log = open(self.root / "local-ca.log", "wb")
        process = subprocess.Popen([str(Path(self.args.caddy_bin).resolve()), "run", "--config", str(config)], stdout=log, stderr=subprocess.STDOUT,
            creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        try:
            wait_for(lambda: len(list((storage / "certificates/local").glob("*/*.crt"))) == 3, "生成内部 CA 测试证书")
        finally:
            process.terminate()
            process.wait(timeout=10)
            log.close()
        # ACME 模式读取它的存储命名空间；仅在测试目录准备已有证书，不修改生产凭据或签发策略。
        shutil.copytree(storage / "certificates/local", storage / "certificates/acme-v02.api.letsencrypt.org-directory")

    def configure_local_domain(self, domain):
        """归属和证书使用本地夹具；DNS 协调通过测试程序内的替身，禁止假凭据外发。"""
        if not self.dns:
            raise RuntimeError("DNS 冒烟需要 --server-test-bin 或 NEXO_SMOKE_SERVER_TEST_BIN；请先 cargo test -p nexo-server --no-run，不能把假凭据发往公网")
        directory = self.root / "server/secrets/public-domains" / domain["id"]
        directory.mkdir(parents=True, mode=0o700, exist_ok=True)
        credential = f"credential-{uuid.uuid4()}.token"
        path = directory / credential
        path.write_text("cfat_" + "a" * 128, encoding="utf-8")
        path.chmod(0o600)
        with sqlite3.connect(self.root / "server/nexo.db") as db:
            db.execute("UPDATE domain_settings SET verified=1,certificate_mode='cloudflare_dns',credential_file=? WHERE domain_id=?", (credential, domain["id"]))

    def start_server(self):
        self.prepare_local_certificates()
        self.server = self.launch("server", self.args.server_bin, {
            "admin.username": "admin", "admin.password": "Test-tunnel-only-4821!",
            "data_dir": str(self.root / "server"), "http_addr": f"127.0.0.1:{self.ports['api']}",
            "control_addr": f"127.0.0.1:{self.ports['control']}", "tunnel_addr": f"127.0.0.1:{self.ports['data']}",
            "udp_addr": f"127.0.0.1:{self.ports['data']}", "udp_endpoint": f"127.0.0.1:{self.ports['data']}",
            "tunnel_endpoint": f"127.0.0.1:{self.ports['data']}", "public_bind": "127.0.0.1",
            "direct.relay_ipv4": "127.0.0.1",
            "caddy.binary": str(Path(self.args.caddy_bin).resolve()), "caddy.enabled": True,
            "caddy.admin_url": f"http://127.0.0.1:{self.ports['admin']}",
            "caddy.http_listen": f"127.0.0.1:{self.ports['http']}", "caddy.https_listen": f"127.0.0.1:{self.ports['https_default']}",
        })
        def started():
            assert self.server.poll() is None, f"Server 已退出，请查看 {self.logs[-1].name}"
            return self.api("auth/status")
        wait_for(started, "Server 启动")

    def start_agent(self, token="", directory="agent"):
        settings = {
            "server_url": self.url, "data_dir": str(self.root / directory), "enrollment_token": token,
            "control_endpoint": f"127.0.0.1:{self.ports['control']}", "tunnel_endpoint": f"127.0.0.1:{self.ports['data']}",
        }
        if self.transport:
            settings["stream_transport"] = self.transport
        self.agent = self.launch(directory, self.args.agent_bin, settings)
        return self.agent

    def stop_server(self):
        if self.server and self.server.poll() is None:
            self.server.terminate()
            self.server.wait(timeout=10)
            if os.name != "nt":
                assert self.server.returncode == 0, "Server 未正常处理 SIGTERM"
                assert not list((self.root / "runtime/tunnel-sockets").glob("*.sock")), "退出后仍残留 Unix socket"
        # Windows 强制结束父进程不会运行 Rust Drop；只停止本测试独占端口上的 Caddy。
        try:
            request = urllib.request.Request(f"http://127.0.0.1:{self.ports['admin']}/stop", data=b"", method="POST")
            with self.opener.open(request, timeout=3):
                pass
        except (OSError, urllib.error.URLError):
            pass

    def ready(self, tunnel_id):
        return next((t for t in self.api("tunnels") if t["id"] == tunnel_id and t["apply_status"] == "ready"), None)

    def web(self, host, secure=False, path="/"):
        stream = socket.create_connection(("127.0.0.1", self.ports["https" if secure else "http"]), timeout=15)
        if secure:
            ca = self.root / "server/caddy-storage/pki/authorities/local/root.crt"
            stream = ssl.create_default_context(cafile=str(ca)).wrap_socket(stream, server_hostname=host)
        with stream:
            authority = f"{host}:{self.ports['https']}" if secure else host
            stream.sendall(f"GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n".encode())
            response = http.client.HTTPResponse(stream)
            response.begin()
            return response.status, response.read()

    def verify_transport(self, device, tcp):
        path = f"devices/{device}/transport"
        initial = self.api(path)
        assert initial["supported"] and initial["online"] and initial["mode"] is None

        def observed(mode, active=False):
            report = self.api(path).get("report")
            if not report or report["effective_mode"] != mode:
                return False
            for link in report["links"]:
                if link["node_id"] != "local" or not link["tcp_lanes"]:
                    continue
                if link["quic"] != ("ready" if mode == "quic" else "disabled"):
                    continue
                if not active or any(f["service_id"] == tcp["id"] and f["quic"] == (mode == "quic") and f["compressed"] for f in link["flows"]):
                    return True
            return False

        for mode in ["tcp", "quic"]:
            assert self.api(path, "PUT", {"mode": mode})["mode"] == mode
            wait_for(lambda current=mode: observed(current), f"应用 {mode} 设置")
            with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=8) as stream:
                stream.sendall(b"sample")
                assert stream.recv(6) == b"sample"
                wait_for(lambda current=mode: observed(current, True), f"采样 {mode} 业务流")
        assert self.api(path, "PUT", {"mode": "inherit"})["mode"] is None
        self.check("设备策略在线切换 TCP / QUIC、业务流及压缩采样、恢复本机配置")

    def verify_seeks(self):
        def read_range(start, end, cancel=False):
            with socket.create_connection(("127.0.0.1", self.ports["http"]), timeout=8) as stream:
                stream.sendall((f'GET /seek.js HTTP/1.1\r\nHost: web.nexo-smoke.localhost\r\n'
                                f'Range: bytes={start}-{end}\r\nIf-Range: "media"\r\n'
                                'Accept-Encoding: gzip\r\nConnection: close\r\n\r\n').encode())
                with http.client.HTTPResponse(stream) as response:
                    response.begin()
                    if end >= 67108864:
                        assert response.status == 416
                        response.read()
                        return None
                    assert response.status == 206
                    assert response.getheader("Content-Range") == f"bytes {start}-{end}/67108864"
                    assert response.getheader("Content-Encoding") is None
                    size = 1024 if cancel else end - start + 1
                    assert response.read(size) == bytes(i % 256 for i in range(start, start + size))
                    return response.getheader("X-Origin-Port")

        Origin.cancelled.clear()
        read_range(0, 67108863, cancel=True)
        ports = [read_range(i, i + 8191) for i in (1025, 48000003, 17, 321009)]
        assert all(ports) and len(set(ports)) < len(ports), "未复用 Range 回源连接"
        assert Origin.cancelled.wait(4), "客户端取消后源站仍在发送旧视频片段"
        read_range(67108864, 67108865)
        client = http.client.HTTPConnection("127.0.0.1", self.ports["http"], timeout=8)
        try:
            client.request("GET", "/logo.svg", headers={"Host": "web.nexo-smoke.localhost", "Accept-Encoding": "gzip"})
            response = client.getresponse()
            assert response.getheader("Content-Encoding") == "gzip"
            assert gzip.decompress(response.read()) == b"<svg>" + b" " * 4096 + b"</svg>"
        finally:
            client.close()
        self.check("拖动播放位置保留 Range/If-Range、复用回源连接、取消旧下载")

    def run(self):
        started_at = int(time.time())
        echo = EchoServer(("127.0.0.1", 0), Echo)
        origin = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Origin)
        for service in [echo, origin]:
            threading.Thread(target=service.serve_forever, daemon=True).start()
        try:
            self.start_server()
            result = self.api("auth/login", "POST", {"username": "admin", "password": "Test-tunnel-only-4821!"})
            self.csrf = result["csrf_token"]
            assert self.api("auth/status")["authenticated"], "登录后状态查询失败"
            invitation = self.api("agent-access-key", "POST", {})
            self.start_agent(invitation["token"])
            device = wait_for(lambda: next((r["id"] for r in self.api("devices") if r["status"] == "online"), None), "共享密钥接入")
            wait_for(lambda: any(row["id"] == device and row["status"] == "online" for row in self.api("devices")), "mTLS 控制上线")
            self.check("共享密钥注册与 mTLS 控制连接")
            domain = self.api("public-domains", "POST", {"domain": "nexo-smoke.localhost", "https_enabled": True})
            # 归属验证由独立测试覆盖；本地固定夹具不查询公网 DNS、不触发公网 ACME。
            self.configure_local_domain(domain)
            def create(protocol, name, local_port, public_port=None):
                return self.api("tunnels", "POST", {"name": name, "protocol": protocol, "device_id": device, "local_address": "127.0.0.1", "local_port": local_port, "enabled": True, "compression_enabled": protocol in ("https", "tcp"), "public_port": public_port, "https_port": self.ports["https"], "hostname": name if protocol != "tcp" else None, "public_domain_id": domain["id"] if protocol != "tcp" else None})
            tcp = create("tcp", "echo", echo.server_address[1], self.ports["public"])
            web = create("http", "web", origin.server_address[1])
            secure = create("https", "secure", origin.server_address[1])
            assert tcp["public_address"] == f"127.0.0.1:{self.ports['public']}"
            assert web["public_address"] == f"http://web.nexo-smoke.localhost:{self.ports['http']}"
            assert secure["public_address"] == f"https://secure.nexo-smoke.localhost:{self.ports['https']}"
            for tunnel in [tcp, web, secure]:
                wait_for(lambda t=tunnel: self.ready(t["id"]), f"{tunnel['protocol']} 服务就绪")
            if self.transport == "quic":
                wait_for(lambda: any("QUIC 可靠流已就绪".encode() in log.read_bytes() for log in self.root.glob("server-*.log")), "可靠 QUIC 握手")
            if os.name != "nt":
                runtime = self.root / "runtime"
                for directory in [runtime, runtime / "tunnel-sockets"]:
                    assert stat.S_IMODE(directory.stat().st_mode) == 0o700
                for service in [web, secure]:
                    node = runtime / "tunnel-sockets" / f"{service['id']}.sock"
                    assert stat.S_ISSOCK(node.stat().st_mode) and stat.S_IMODE(node.stat().st_mode) == 0o600
                assert not (self.root / "server/tunnel-sockets").exists()
                self.api(f"tunnels/{web['id']}/disable", "POST", {})
                assert not (runtime / "tunnel-sockets" / f"{web['id']}.sock").exists()
                self.api(f"tunnels/{web['id']}/enable", "POST", {})
                wait_for(lambda: self.ready(web["id"]), "Socket 重新启用")
                self.check("Linux Socket 目录 0700、节点 0600，停用清理且不进入持久化目录")
            exchange(self.ports["public"], bytes(range(256)) * 32768)
            self.check("TCP 8 MiB 双向传输、背压与半关闭")
            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
                list(pool.map(lambda i: exchange(self.ports["public"], bytes([i]) * 131072), range(8)))
            if self.transport == "quic":
                assert any("业务流使用 QUIC".encode() in log.read_bytes() for log in self.root.glob("server-*.log"))
            self.check("8 条并发逻辑流互不串流")
            assert self.web("web.nexo-smoke.localhost") == (200, b"nexo-real-origin\n")
            assert self.web("secure.nexo-smoke.localhost", True) == (200, b"nexo-real-origin\n")
            status, body = self.web("secure.nexo-smoke.localhost", True, "/large")
            assert status == 200 and body == bytes(range(256)) * 32768
            assert self.web("unknown.nexo-smoke.localhost")[0] == 404
            self.check("Caddy HTTP / HTTPS → Tunnel → 本地 HTTP；TLS 校验与大响应")
            # 真实转发产生统计；每个协议独立归属，内网直连不会进入 Server 计数。
            def traffic(tunnel=None):
                suffix = f"&tunnel_id={tunnel['id']}" if tunnel else ""
                return self.api(f"traffic/history?range=1h{suffix}")
            wait_for(lambda: all(traffic(item)["total"]["to_origin"] > 0 and traffic(item)["total"]["to_public"] > 0 for item in [tcp, web, secure]), "三个协议均产生流量统计")
            assert traffic(tcp)["total"]["to_origin"] == 9 * 1024 * 1024
            assert traffic(tcp)["total"]["to_public"] == 9 * 1024 * 1024 + len(TAIL) * 9
            def analytics(tunnel):
                return self.api(f"traffic/analytics/summary?range=1h&tunnel_id={tunnel['id']}")
            wait_for(lambda: all(analytics(item)["totals"]["requests"] > 0 for item in [web, secure]), "天眼 HTTP/HTTPS 请求采集")
            wait_for(lambda: analytics(tcp)["totals"]["sessions"] >= 9, "天眼 TCP 会话采集")
            assert analytics(tcp)["totals"]["to_origin"] == 9 * 1024 * 1024
            assert analytics(tcp)["totals"]["to_public"] == 9 * 1024 * 1024 + len(TAIL) * 9
            sessions = self.api(f"traffic/analytics/sessions?tunnel_id={tcp['id']}")["items"]
            assert sessions and all(e["source"] == "127.0.0.0/24" and e["country"] == "未知" for e in sessions)
            assert analytics(tcp)["breakdowns"]["session_country"] == [{"label": "未知", "count": len(sessions)}]
            assert self.web("web.nexo-smoke.localhost", False, "/?private_token=nexo-private-acceptance")[0] == 200
            wait_for(lambda: analytics(web)["totals"]["requests"] >= 2, "带查询参数的请求完成采集")
            entries = self.api(f"traffic/analytics/requests?tunnel_id={web['id']}")["items"]
            assert entries and all("?" not in entry["path"] and "visitor" not in entry for entry in entries)
            assert "nexo-private-acceptance" not in json.dumps(entries)
            self.check("天眼真实 HTTP/HTTPS 请求、TCP 双向精确计数、会话和查询参数脱敏")
            # 分析事件和流量独立批量落库，等最后一次公网请求的流量采样后再取直连基线。
            sent_at = int(time.time())
            wait_for(lambda: (traffic()["sampled_at"] or 0) > sent_at, "公网请求计量完成")
            baseline = traffic()
            direct = http.client.HTTPConnection("127.0.0.1", origin.server_address[1], timeout=10)
            direct.request("GET", "/")
            assert direct.getresponse().read() == b"nexo-real-origin\n"
            direct.close()
            wait_for(lambda: traffic()["sampled_at"] != baseline["sampled_at"], "直连后的采样")
            assert traffic()["total"] == baseline["total"], "直连流量被错误计入隧道"
            with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=10) as active:
                active.sendall(b"live-traffic")
                assert active.recv(100) == b"live-traffic"
                wait_for(lambda: traffic(tcp)["total"]["to_origin"] == 9 * 1024 * 1024 + len(b"live-traffic"), "长连接未结束时流量可见")
                assert self.api(f"traffic/realtime?tunnel_id={tcp['id']}")["rates"]["to_origin"] > 0
                used = self.api("traffic/usage")
                for period in ["today", "week", "month"]:
                    if used[period]["start"] <= started_at:
                        assert used[period]["total"] == traffic()["total"]
                admin_id = self.api("auth/status")["user_id"]
                before_reset = traffic()["total"]
                self.api("admin/traffic/reset", "POST", {"user_id": admin_id})
                assert self.api("traffic/usage")["today"]["total"] == {"to_origin": 0, "to_public": 0}
                assert traffic()["total"] == before_reset, "重置不应清空趋势"
                after_at = int(time.time())
                active.sendall(b"after-reset")
                assert active.recv(100) == b"after-reset", "重置不应中断已有连接"
                def counted_after_reset():
                    used = self.api("traffic/usage")
                    if not used["sampled_at"] or used["sampled_at"] <= after_at:
                        return False
                    # 用量按自然日切换；跨午夜时上一日的传输仍保留在所在周/月。
                    return all(used[period]["total"] == {"to_origin": len(b"after-reset") if used[period]["start"] <= after_at else 0, "to_public": len(b"after-reset") if used[period]["start"] <= after_at else 0} for period in ["today", "week", "month"])
                wait_for(counted_after_reset, "重置后重新累计")
            self.check("日周月用量与真实传输一致，管理员重置保留趋势与长连接并重新累计")
            self.check("TCP 精确双向计数、HTTP/HTTPS 独立统计、长连接实时更新与直连排除")
            # 额度独立计量：三个协议共用预算，达到上限须取消空闲连接，管理 API 仍可用。
            quota_path = f"admin/traffic/quota?user_id={admin_id}"
            def limit_to(value):
                return self.api(quota_path, "PUT", {"monthly_limit_bytes": value})
            def closed(stream):
                try:
                    while stream.recv(4096):
                        pass
                except (ConnectionResetError, ConnectionAbortedError):
                    pass
            for protocol in ["tcp", "http", "https"]:
                with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=5) as idle:
                    idle.sendall(b"quota-idle")
                    assert idle.recv(100) == b"quota-idle"
                    used_before = self.api("traffic/quota")["used_bytes"]
                    cap = used_before + 512
                    limit_to(cap)
                    if protocol == "tcp":
                        with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=5) as active:
                            active.sendall(b"x" * 2048)
                            closed(active)
                    else:
                        try:
                            status, body = self.web(f"{'secure' if protocol == 'https' else 'web'}.nexo-smoke.localhost", protocol == "https", "/large")
                            assert status != 200 or len(body) < 8 * 1024 * 1024, "额度耗尽仍完整传输大响应"
                        except (http.client.HTTPException, ConnectionError):
                            pass
                    wait_for(lambda: self.api("traffic/quota")["exhausted"], f"{protocol} 耗尽月额度")
                    closed(idle)
                    assert self.api("traffic/quota")["used_bytes"] == cap, "并发双向传输超出月额度"
                    with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=5) as rejected_stream:
                        try:
                            rejected_stream.sendall(b"rejected")
                        except (ConnectionResetError, ConnectionAbortedError):
                            pass
                        closed(rejected_stream)
                    self.api("admin/traffic/reset", "POST", {"user_id": admin_id})
                    assert self.api("traffic/quota")["exhausted"], "重置统计意外恢复了额度"
                    assert self.api("traffic/quota")["used_bytes"] == cap
                    assert self.api("auth/status")["authenticated"]
                    assert next(item for item in self.api("devices") if item["id"] == device)["status"] == "online"
                    wait_for(lambda: all("额度已用尽" in (item.get("apply_error") or "") for item in self.api("tunnels") if item["enabled"]), "隧道显示额度耗尽原因")
                    limit_to(cap + 1024 * 1024)
                    exchange(self.ports["public"], b"quota-restored")
                    limit_to(None)
                    wait_for(lambda: self.ready(tcp["id"]), "取消额度限制恢复服务")
                self.check(f"{protocol.upper()} 月额度精确拦截、空闲连接关闭、重置统计不恢复额度、提高额度后重连")
            with socket.create_connection(("127.0.0.1", self.ports["http"]), timeout=10) as stream:
                stream.sendall(b"GET /ws HTTP/1.1\r\nHost: web.nexo-smoke.localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
                response = b""
                while not response.endswith(b"\r\n\r\n"):
                    response += stream.recv(1)
                assert b"101 Switching Protocols" in response
                payload, mask = b"websocket-through-tunnel", b"abcd"
                stream.sendall(bytes([0x81, 0x80 | len(payload)]) + mask + bytes(c ^ mask[i % 4] for i, c in enumerate(payload)))
                response = bytearray()
                while len(response) < len(payload) + 2:
                    response.extend(stream.recv(100))
                assert response[2:] == payload
            self.check("WebSocket Upgrade 与帧转发")
            for protocol in ["http", "https"]:
                self.api(f"tunnels/{secure['id']}", "PUT", {"name": "secure", "protocol": protocol, "device_id": device, "local_address": "127.0.0.1", "local_port": origin.server_address[1], "enabled": True, "hostname": "secure", "public_domain_id": domain["id"], "https_port": self.ports["https"]})
                wait_for(lambda: self.ready(secure["id"]), f"切换公网协议为 {protocol}")
                assert self.web("secure.nexo-smoke.localhost", protocol == "https")[0] == 200
            self.check("HTTP / HTTPS 协议切换后，状态等待 Caddy 新路由加载")
            # 匿名 TLS 和伪造 ID 均不能取得服务配置。
            saved = json.loads((self.root / "agent/identity.json").read_text())
            cert_path, key_path = self.root / "client.crt", self.root / "client.key"
            cert_path.write_text(saved["certificate_pem"])
            key_path.write_text(saved["key_pem"])
            context = ssl.create_default_context(cadata=saved["ca_pem"])
            def rejected(context, claimed):
                try:
                    with socket.create_connection(("127.0.0.1", self.ports["control"]), timeout=5) as raw:
                        with context.wrap_socket(raw, server_hostname="nexo-server") as stream:
                            stream.sendall(json.dumps({"type": "hello", "device_id": claimed, "agent_version": "test"}).encode() + b"\n")
                            assert not stream.recv(4096), "无效身份取得了控制配置"
                except ssl.SSLCertVerificationError:
                    raise  # 服务端证书验证失败不能冒充“无效客户端被拒绝”。
                except (ssl.SSLError, ConnectionError):
                    pass
            rejected(context, device)
            context.load_cert_chain(cert_path, key_path)
            rejected(context, "another-device")
            self.check("无客户端证书与伪造设备 ID 被拒绝")
            # 用本测试设备的有效证书替换数据会话，制造仅数据连接断开，不影响控制连接。
            with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=5) as active:
                active.sendall(b"before-data-reconnect")
                assert active.recv(100) == b"before-data-reconnect"
                with socket.create_connection(("127.0.0.1", self.ports["data"]), timeout=5) as raw:
                    with context.wrap_socket(raw, server_hostname="nexo-server"):
                        try:
                            assert not active.recv(100), "替换数据会话后旧连接未结束"
                        except ConnectionResetError:
                            pass
            def data_reconnected():
                try:
                    exchange(self.ports["public"], b"data-reconnected")
                    return True
                except (OSError, AssertionError):
                    return False
            wait_for(data_reconnected, "数据通道独立重连")
            assert self.agent.poll() is None
            self.check("数据通道独立断线后自动重连，Agent 进程保持运行")

            def update_tcp(local_port):
                return self.api(f"tunnels/{tcp['id']}", "PUT", {"name": "echo", "protocol": "tcp", "device_id": device, "local_address": "127.0.0.1", "local_port": local_port, "enabled": True})
            with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=5) as active:
                active.sendall(b"before-edit")
                assert active.recv(100) == b"before-edit"
                updated = update_tcp(origin.server_address[1])
                assert updated["public_port"] == self.ports["public"]
                assert updated["apply_revision"] > tcp["apply_revision"]
                try:
                    assert not active.recv(100), "修改目标后旧连接未结束"
                except ConnectionResetError:
                    pass
            wait_for(lambda: self.ready(tcp["id"]), "新目标配置应用")
            with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=5) as stream:
                stream.sendall(b"GET / HTTP/1.1\r\nHost: origin\r\nConnection: close\r\n\r\n")
                response = http.client.HTTPResponse(stream)
                response.begin()
                assert response.status == 200 and response.read() == b"nexo-real-origin\n"
            update_tcp(echo.server_address[1])
            wait_for(lambda: self.ready(tcp["id"]), "恢复 Echo 目标")
            self.check("修改目标递增配置版本、关闭旧连接，保留公网端口并转发到新目标")
            with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=5) as active:
                active.sendall(b"before-disable")
                assert active.recv(100) == b"before-disable"
                self.api(f"tunnels/{tcp['id']}/disable", "POST", {})
                try:
                    assert not active.recv(100), "停用后已有连接仍在转发"
                except ConnectionResetError:
                    pass
            try:
                with socket.create_connection(("127.0.0.1", self.ports["public"]), timeout=2):
                    raise AssertionError("停用后端口仍可连接")
            except (ConnectionRefusedError, TimeoutError):
                pass
            self.api(f"tunnels/{tcp['id']}/enable", "POST", {})
            wait_for(lambda: self.ready(tcp["id"]), "重新启用 TCP")
            exchange(self.ports["public"], b"enabled")
            self.check("停用关闭公网监听和已有连接，启用恢复")
            def persisted_traffic():
                with sqlite3.connect(self.root / "server/nexo.db") as db:
                    return db.execute("SELECT COALESCE(SUM(to_origin),0),COALESCE(SUM(to_public),0) FROM traffic_minutes").fetchone()
            # 续签钩子也会重启 Server；在任何强制结束之前等待本轮大流量落库。
            wait_for(lambda: persisted_traffic()[0] >= 9 * 1024 * 1024, "流量分钟批次落库", timeout=75)
            self.verify_seeks()
            if getattr(self.args, "verify_transport", False):
                self.verify_transport(device, tcp)
            self.verify_direct_analytics(device, tcp, secure)
            self.before_restart(device, tcp, secure)
            before = (self.root / "agent/identity.json").read_bytes()
            self.agent.terminate()
            self.agent.wait(timeout=10)
            wait_for(lambda: not self.ready(tcp["id"]), "Agent 离线降级")
            self.start_agent()
            wait_for(lambda: self.ready(tcp["id"]), "Agent 重启恢复")
            assert (self.root / "agent/identity.json").read_bytes() == before
            exchange(self.ports["public"], b"agent-restarted")
            self.check("Agent 无入网 Token 重启，复用原身份并恢复数据连接")
            saved_traffic = persisted_traffic()
            with sqlite3.connect(self.root / "server/nexo.db") as db:
                saved_quota = db.execute("SELECT COALESCE(SUM(used_bytes),0) FROM traffic_quota_months").fetchone()[0]
                saved_analytics = {r[0] for r in db.execute("SELECT id FROM analytics_events")}
                saved_requests = db.execute("SELECT COALESCE(SUM(requests),0) FROM analytics_hours").fetchone()[0]
            analytics_key = (self.root / "server/analytics.key").read_bytes()
            assert saved_quota > 0
            limit_to(saved_quota + 1024 * 1024 * 1024)
            self.stop_server()
            if os.name != "nt":
                # 仅删除本测试的两个空目录，模拟容器重建后运行目录为空。
                (self.root / "runtime/tunnel-sockets").rmdir()
                (self.root / "runtime").rmdir()
            self.agent.terminate()
            self.agent.wait(timeout=10)
            # 两端停止后复制完整持久目录到空目录；运行目录不进入备份。
            restored_root = self.root / "restored"
            shutil.copytree(self.root / "server", restored_root / "server")
            shutil.copytree(self.root / "agent", restored_root / "agent")
            self.root = restored_root
            assert not (self.root / "runtime").exists()
            assert (self.root / "agent/identity.json").read_bytes() == before
            self.start_server()
            self.start_agent()
            wait_for(lambda: self.ready(secure["id"]), "Server 重启后恢复 HTTPS")
            exchange(self.ports["public"], b"server-restarted")
            assert self.web("secure.nexo-smoke.localhost", True)[0] == 200
            assert len(self.api("devices")) == 1
            assert self.api("agent-access-key")["token"] == invitation["token"]
            self.check("完整离线备份恢复到空目录，保留账号、服务、CA、证书、密钥解密和 Agent 身份，重新建立监听")
            restored = self.api("traffic/history?range=1h")["total"]
            assert restored["to_origin"] >= saved_traffic[0] and restored["to_public"] >= saved_traffic[1]
            self.check("Server 重启保留已落库流量历史")
            quota = self.api("traffic/quota")
            assert quota["used_bytes"] >= saved_quota
            assert quota["monthly_limit_bytes"] == saved_quota + 1024 * 1024 * 1024
            self.check("Server 重启恢复独立月额度消耗与配置")
            with sqlite3.connect(self.root / "server/nexo.db") as db:
                assert saved_analytics <= {r[0] for r in db.execute("SELECT id FROM analytics_events")}
                assert db.execute("SELECT COALESCE(SUM(requests),0) FROM analytics_hours").fetchone()[0] >= saved_requests > 0
            assert (self.root / "server/analytics.key").read_bytes() == analytics_key
            self.check("离线备份恢复保留天眼事实、小时聚合和访客隐私密钥")
            self.api(f"tunnels/{web['id']}", "DELETE")
            wait_for(lambda: self.web("web.nexo-smoke.localhost")[0] != 200, "删除 HTTP 撤销路由")
            if os.name != "nt":
                assert not (self.root / "runtime/tunnel-sockets" / f"{web['id']}.sock").exists()
            self.api(f"devices/{device}", "DELETE")
            wait_for(lambda: not self.api("devices"), "删除 Agent")
            rejected(context, device)
            self.check("删除服务撤销入口；删除 Agent 后原证书失效")
        finally:
            echo.shutdown()
            origin.shutdown()
            echo.server_close()
            origin.server_close()

    def close(self):
        for process in self.processes:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=10)
        self.stop_server()
        for log in self.logs:
            log.close()
        if self.dns:
            self.dns.shutdown()
            self.dns.server_close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-bin", required=True)
    parser.add_argument("--server-test-bin", help="cargo test --no-run 生成的 nexo-server 测试程序；仅此程序支持本地 DNS 夹具")
    parser.add_argument("--agent-test-bin", help="可选的 Agent 测试程序，追加 IPv6 回环采集到控制器的跨进程验收")
    parser.add_argument("--agent-bin", required=True)
    parser.add_argument("--transport", choices=["auto", "tcp", "quic"])
    parser.add_argument("--verify-transport", action="store_true", help="在线切换设备模式并校验活跃流上报")
    parser.add_argument("--caddy-bin", required=True)
    parser.add_argument("--report")
    args = parser.parse_args()
    test = Harness(args)
    print("Test directory:", test.root, flush=True)
    try:
        test.run()
        if args.report:
            target = Path(args.report)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(json.dumps({"passed": test.checks, "platform": os.name}, ensure_ascii=False, indent=2), encoding="utf-8")
        print(f"All {len(test.checks)} checks passed.", flush=True)
    finally:
        test.close()


if __name__ == "__main__":
    main()
