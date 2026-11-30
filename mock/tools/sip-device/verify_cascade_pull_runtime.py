#!/usr/bin/env python3
"""Verify on a real ZLMediaKit how the platform answers an upstream platform pulling a local channel.

上级平台点播本级通道是一条入站 INVITE（From 是上级的国标 ID，URI 是本级通道）。平台回
100 / 180 之后要等 ZLM 分配发送端口才回 200 OK。核对：

  1. 等发送端口期间上级 CANCEL（ZLM 的 `openRtpServer` 被一个前置代理拖慢，窗口才是确定的）：
     CANCEL 得到 200，INVITE 得到 487（CSeq 是 INVITE 的，To 带平台在 180 里用过的 tag）；
     平台不发 200，拿到端口后把它还回去，ZLM 上不留 `cascade_…` 监听，平台也不去 INVITE 设备。
     此前这条 CANCEL 只得到 481，对话照常应答、端口留着、拉流任务照排（B52）。
  2. 没有 CANCEL 的入站 INVITE：100、180、200 OK，SDP 里的端口就是 ZLM 分配的发送端口；
     应答之后的 CANCEL 只回 481，监听不动；上级的 BYE 把监听收回去。

隔离环境与 `verify_inbound_cancel_runtime.py` 相同（后端、临时 ZLM 容器、SIP 模拟器），
后端到 ZLM 的 HTTP 请求经过本脚本起的一个代理：只拖慢 `openRtpServer`，其余原样转发。
`target/debug/gbserver` 需要事先构建。

用法（仓库根目录）：
    python3 mock/tools/sip-device/verify_cascade_pull_runtime.py
"""

import argparse
import configparser
import json
import os
import re
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_inbound_cancel_runtime import (  # noqa: E402
    Device, parse, settled,
)
from verify_playback_restart_runtime import (  # noqa: E402
    DEVICE_ID, MOCK, REPO, api, bring_device_online, configure_port_range, discover_host_ip,
    login, psql, start_backend, start_zlm, stop, wait_until, wait_zlm, zlm_request,
)

# 上级平台的国标 ID 与它在 SDP 里给的收流地址（本机回环上的一个空闲端口）。
UPSTREAM = "34020000002000000002"
# `openRtpServer` 被拖慢的秒数：CANCEL 要落在这段等待里。
OPEN_DELAY = 3.0
# 两个用例的 Call-ID（`@` 前的部分）：用来区分平台发给设备的 INVITE。
CALL_IDS = {"cascade-waiting", "cascade-answered"}
STARTED = time.monotonic()

HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def listeners(zlm, secret):
    """ZLM 上当前存在的收流监听：流标识 → 端口。"""
    result = zlm_request(zlm, secret, "/index/api/listRtpServer")
    assert result.get("code") == 0, result
    return {item["stream_id"]: item["port"] for item in result.get("data") or []}


def add_platform(base, token, name, server_gb_id):
    body = json.dumps({
        "name": name, "serverGBId": server_gb_id, "serverIp": "127.0.0.1", "serverPort": 15062,
        "transport": "UDP", "enable": False,
    }).encode()
    request = urllib.request.Request(
        base + "/api/platform/add", data=body, method="POST",
        headers={"Content-Type": "application/json", "access-token": token},
    )
    with HTTP.open(request, timeout=20) as response:
        result = json.load(response)
    assert result["code"] == 0, result
    return result


class Reader:
    """按标记或按字节数读一个 socket。一次 `recv` 多读到的东西留在缓冲里：应答头和
    应答体经常同一段到达，丢掉多读的部分，后面按 Content-Length 等的就是永远不来的字节。"""

    def __init__(self, sock):
        self.sock = sock
        self.pending = b""

    def until(self, marker):
        """读到 marker（含）为止；对端先关了就有多少给多少。"""
        while marker not in self.pending:
            chunk = self.sock.recv(65536)
            if not chunk:
                data, self.pending = self.pending, b""
                return data
            self.pending += chunk
        data, _, self.pending = self.pending.partition(marker)
        return data + marker

    def exact(self, count):
        while len(self.pending) < count:
            chunk = self.sock.recv(count - len(self.pending))
            if not chunk:
                break
            self.pending += chunk
        data, self.pending = self.pending[:count], self.pending[count:]
        return data


def relay_chunked(upstream, client):
    """逐块转发 chunked 响应，直到结束块。"""
    while True:
        line = upstream.until(b"\r\n")
        client.sendall(line)
        size = int(line.split(b";")[0].strip() or b"0", 16)
        if size == 0:
            client.sendall(upstream.until(b"\r\n"))
            return
        client.sendall(upstream.exact(size + 2))


class SlowOpenProxy:
    """只拖慢 `openRtpServer` 的 HTTP 代理：每个连接处理一个请求，应答完就关。"""

    def __init__(self, target_port):
        self.target_port = target_port
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(32)
        self.port = self.listener.getsockname()[1]
        self.slowed = 0
        # 经手的请求行（排查用）：拖慢了哪一条、转发了哪些接口。
        self.requests = []
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            connection, _ = self.listener.accept()
            threading.Thread(target=self._serve, args=(connection,), daemon=True).start()

    def _serve(self, connection):
        upstream = None
        connection.settimeout(30)
        try:
            client = Reader(connection)
            head = client.until(b"\r\n\r\n")
            if not head.endswith(b"\r\n\r\n"):
                self.requests.append((f"{time.monotonic() - STARTED:7.2f}s eof", "no request head"))
                return
            length = re.search(rb"content-length:\s*(\d+)", head.lower())
            body = client.exact(int(length.group(1))) if length else b""
            request_line = head.split(b"\r\n", 1)[0].decode(errors="replace")
            path = request_line.split(" ")[1].split("?")[0]
            slowed = "openRtpServer" in request_line
            self.requests.append(
                (f"{time.monotonic() - STARTED:7.2f}s {'slow' if slowed else 'pass'}", path))
            if slowed:
                self.slowed += 1
                time.sleep(OPEN_DELAY)
            upstream = socket.create_connection(("127.0.0.1", self.target_port), timeout=20)
            zlm = Reader(upstream)
            upstream.sendall(head + body)
            response_head = zlm.until(b"\r\n\r\n")
            self.requests.append(
                (f"{time.monotonic() - STARTED:7.2f}s resp",
                 response_head.split(b"\r\n", 1)[0].decode(errors="replace")))
            # 本代理一个连接只服务一个请求。ZLM 对 hyper 的长连接请求不会回 `Connection: close`，
            # 后端会把这条连接留在连接池里，紧接着的下一个请求（INVITE 被取消后的
            # closeRtpServer）就撞在本代理已经关掉的连接上。所以明说这条连接到此为止。
            lines = response_head.split(b"\r\n")
            kept = [lines[0]] + [
                line for line in lines[1:-2] if not line.lower().startswith(b"connection:")]
            connection.sendall(b"\r\n".join(kept + [b"Connection: close", b"", b""]))
            lowered = response_head.lower()
            length = re.search(rb"content-length:\s*(\d+)", lowered)
            if length:
                connection.sendall(zlm.exact(int(length.group(1))))
            elif b"transfer-encoding: chunked" in lowered:
                relay_chunked(zlm, connection)
            self.requests.append((f"{time.monotonic() - STARTED:7.2f}s done", path))
        except OSError as error:
            self.requests.append((f"{time.monotonic() - STARTED:7.2f}s FAIL", repr(error)))
        finally:
            for sock in (connection, upstream):
                if sock is not None:
                    try:
                        sock.close()
                    except OSError:
                        pass


class Upstream:
    """替上级平台发报文（借模拟器的 `--sip-command-dir`），并读它收到的应答。"""

    def __init__(self, device, channel, media_port):
        self.device = device
        self.channel = channel
        self.media_port = media_port
        self.platform_ip = device.platform[0]
        self.platform_port = device.platform[1]
        self.socket = device.address[0] + ":" + str(device.address[1])
        self.sent = 0

    def _branch(self, call_id, kind):
        return f"z9hG4bK{call_id}-{kind}"

    def invite(self, call_id):
        body = (
            f"v=0\r\no={UPSTREAM} 0 0 IN IP4 127.0.0.1\r\ns=Play\r\n"
            f"c=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video {self.media_port} RTP/AVP 96\r\n"
            f"y=0200000001\r\n"
        )
        return (
            f"INVITE sip:{self.channel}@{self.platform_ip}:{self.platform_port} SIP/2.0\r\n"
            f"Via: SIP/2.0/UDP {self.socket};branch={self._branch(call_id, 'invite')};rport\r\n"
            f"From: <sip:{UPSTREAM}@upstream>;tag=upstream-{call_id}\r\n"
            f"To: <sip:{self.channel}@{self.platform_ip}>\r\n"
            f"Call-ID: {call_id}\r\nCSeq: 1 INVITE\r\n"
            f"Contact: <sip:{UPSTREAM}@{self.socket}>\r\n"
            f"Subject: {self.channel}:0200000001,{UPSTREAM}:0\r\n"
            f"Content-Type: application/SDP\r\nMax-Forwards: 70\r\n"
            f"Content-Length: {len(body.encode())}\r\n\r\n{body}"
        )

    def cancel(self, call_id):
        return (
            f"CANCEL sip:{self.channel}@{self.platform_ip}:{self.platform_port} SIP/2.0\r\n"
            f"Via: SIP/2.0/UDP {self.socket};branch={self._branch(call_id, 'invite')};rport\r\n"
            f"From: <sip:{UPSTREAM}@upstream>;tag=upstream-{call_id}\r\n"
            f"To: <sip:{self.channel}@{self.platform_ip}>\r\n"
            f"Call-ID: {call_id}\r\nCSeq: 1 CANCEL\r\nMax-Forwards: 70\r\n"
            f"Content-Length: 0\r\n\r\n"
        )

    def bye(self, call_id, platform_tag):
        return (
            f"BYE sip:{UPSTREAM}@{self.platform_ip}:{self.platform_port} SIP/2.0\r\n"
            f"Via: SIP/2.0/UDP {self.socket};branch={self._branch(call_id, 'bye')};rport\r\n"
            f"From: <sip:{UPSTREAM}@upstream>;tag=upstream-{call_id}\r\n"
            f"To: <sip:{self.channel}@{self.platform_ip}>;tag={platform_tag}\r\n"
            f"Call-ID: {call_id}\r\nCSeq: 2 BYE\r\nMax-Forwards: 70\r\n"
            f"Content-Length: 0\r\n\r\n"
        )

    def send(self, name, text):
        self.sent += 1
        path = self.device.commands / f"{900 + self.sent:03d}-{name}.sip"
        path.write_text(text, encoding="utf-8")
        deadline = time.monotonic() + 10
        while path.exists():
            if time.monotonic() > deadline:
                raise AssertionError(f"the simulator did not send {path.name}")
            time.sleep(0.001)

    def answers(self, call_id):
        found = []
        for message in self.device.for_call(call_id):
            first, headers = parse(message)
            if first.startswith("SIP/2.0 "):
                found.append((int(first.split()[1]), headers["cseq"], headers.get("to", "")))
        return found

    def final(self, call_id):
        """这条对话的 200 OK 全文（取 SDP 用）。"""
        return next(
            (
                message for message in self.device.for_call(call_id)
                if message.startswith("SIP/2.0 200 ")
                and parse(message)[1]["cseq"] == "1 INVITE"
            ),
            None,
        )

    def to_tag(self, call_id):
        message = self.final(call_id)
        if message is None:
            return None
        return parse(message)[1]["to"].partition("tag=")[2].split(";")[0]

    def invited_by_platform(self):
        return sum(
            1 for message in self.device.received()
            if message.startswith("INVITE ")
            and parse(message)[1].get("call-id", "").split("@")[0] not in CALL_IDS
        )

    def wait_codes(self, call_id, count, timeout):
        def ready():
            found = self.answers(call_id)
            return len(found) >= count and found or None
        return wait_until(f"{count} answers for {call_id}", ready, timeout)



def a_cancel_while_the_send_port_is_being_allocated(upstream, zlm, secret):
    """第 1 段：等发送端口期间的 CANCEL。"""
    call_id = "cascade-waiting"
    stream = f"cascade_{UPSTREAM}_{upstream.channel}"
    assert stream not in listeners(zlm, secret), "precondition gone: a listener is already open"
    invites_before = upstream.invited_by_platform()
    slowed_before = STATE["proxy"].slowed
    upstream.send("cascade-invite", upstream.invite(call_id))
    answers = upstream.wait_codes(call_id, 2, 10)
    assert [(code, cseq) for code, cseq, _ in answers[:2]] == [(100, "1 INVITE"), (180, "1 INVITE")], answers
    assert len(answers) == 2, f"the INVITE was answered before the port was allocated: {answers}"
    assert STATE["proxy"].slowed == slowed_before + 1, "the INVITE did not wait behind the delayed openRtpServer"
    ringing_to = answers[1][2]

    upstream.send("cascade-cancel", upstream.cancel(call_id))
    answers = upstream.wait_codes(call_id, 4, 10)
    assert sorted((code, cseq) for code, cseq, _ in answers[2:]) == [(200, "1 CANCEL"), (487, "1 INVITE")], answers
    terminated_to = next(to for code, cseq, to in answers if code == 487)
    assert terminated_to == ringing_to, (ringing_to, terminated_to)

    # 端口是等满了才分配到的：之后平台把它还回去。给足时间再核对，且不能变成 200。
    time.sleep(OPEN_DELAY + 2.0)
    answers = upstream.answers(call_id)
    assert all(code != 200 or cseq == "1 CANCEL" for code, cseq, _ in answers), answers
    assert stream not in listeners(zlm, secret), "the send port allocated for the cancelled INVITE was kept"
    assert upstream.invited_by_platform() == invites_before, "the cancelled pull still reached the device"
    print(f"CANCEL while the upstream INVITE waited for its send port: 100, 180, 200 (CANCEL), "
          f"487 (INVITE, To tag kept); no 200 OK, no listener, the device was not invited", flush=True)


def an_answered_upstream_invite(upstream, zlm, secret):
    """第 2 段：没有 CANCEL 的入站 INVITE，以及应答之后的 CANCEL 与 BYE。"""
    call_id = "cascade-answered"
    stream = f"cascade_{UPSTREAM}_{upstream.channel}"
    slowed_before = STATE["proxy"].slowed
    upstream.send("cascade-invite", upstream.invite(call_id))
    answers = upstream.wait_codes(call_id, 3, OPEN_DELAY + 15)
    assert [(code, cseq) for code, cseq, _ in answers] == [
        (100, "1 INVITE"), (180, "1 INVITE"), (200, "1 INVITE"),
    ], answers
    assert STATE["proxy"].slowed == slowed_before + 1, "this INVITE did not go through the delayed openRtpServer"
    final = upstream.final(call_id)
    assert final is not None, "no 200 OK for the INVITE"
    port = int(re.search(r"m=video (\d+)", final).group(1))
    assert port != 0, "the answer SDP offered port 0 (the send port was not allocated)"
    assert listeners(zlm, secret).get(stream) == port, (port, listeners(zlm, secret))
    tag = upstream.to_tag(call_id)
    assert tag, final

    upstream.send("cascade-cancel-late", upstream.cancel(call_id))
    answers = upstream.wait_codes(call_id, 4, 10)
    assert (answers[3][0], answers[3][1]) == (481, "1 CANCEL"), answers
    assert listeners(zlm, secret).get(stream) == port, "a late CANCEL touched the listener"

    upstream.send("cascade-bye", upstream.bye(call_id, tag))
    answers = upstream.wait_codes(call_id, 5, 10)
    assert (answers[4][0], answers[4][1]) == (200, "2 BYE"), answers
    wait_until("the BYE to release the send port",
               lambda: stream not in listeners(zlm, secret) or None, 15)
    print(f"upstream INVITE answered: 100, 180, 200 OK with the allocated send port ({port}); "
          f"a late CANCEL got 481 and the listener stayed; BYE (200) released it", flush=True)


def start_mock(args, root, device):
    log_path = root / "mock.log"
    output = log_path.open("wb+")
    process = subprocess.Popen([
        sys.executable, str(MOCK), "--server", f"127.0.0.1:{args.sip_port}",
        "--local-port", str(args.mock_port), "--device-id", DEVICE_ID,
        "--username", DEVICE_ID, "--password", args.sip_password,
        "--channels", "1", "--auto-keepalive", "20", "--auto-bye-secs", "0", "--send-rtp",
        "--rx-journal", str(device.journal), "--sip-command-dir", str(device.commands),
    ], stdout=output, stderr=subprocess.STDOUT)
    return process, output


STATE = {}


def run(args, root):
    host_ip = discover_host_ip(args.host_ip)
    container = "gbserver-cascade-" + uuid.uuid4().hex[:10]
    backend = None
    mock = None
    mock_output = None
    database = None
    proxy = None
    args.sip_password = "cascade-local-" + uuid.uuid4().hex[:6]
    try:
        if args.postgres:
            database = "gbserver_cascade_" + uuid.uuid4().hex[:8]
            psql(args, ["-c", f'CREATE DATABASE "{database}"'])
            database_url = f"postgres://postgres:{args.postgres_password}@127.0.0.1:5432/{database}"
        else:
            args.database_path = root / "cascade.db"
            with sqlite3.connect(args.database_path) as db:
                db.executescript((REPO / "database/init-sqlite-2.7.4.sql").read_text())
            database_url = "sqlite://" + str(args.database_path) + "?mode=rwc"

        zlm_ini = configure_port_range((REPO / "docker/zlm/config.ini").read_text(),
                                       "port_range=30000-30100", f"port_range={args.rtp_ports}")
        (root / "zlm.ini").write_text(zlm_ini)
        parser = configparser.ConfigParser(strict=False, interpolation=None)
        parser.read_string(zlm_ini)
        secret = parser.get("api", "secret")
        zlm = f"http://127.0.0.1:{args.zlm_http_port}"
        start_zlm(args, root, container)
        wait_zlm(zlm, secret)
        proxy = SlowOpenProxy(args.zlm_http_port)
        STATE["proxy"] = proxy

        (root / "config").mkdir()
        (root / "config/application.toml").write_text(configure_port_range(
            (REPO / "config/application.toml").read_text(),
            'rtp_port_range = "30000-30100"', f'rtp_port_range = "{args.rtp_ports}"'))
        (root / "database").symlink_to(REPO / "database", target_is_directory=True)
        env = os.environ.copy()
        env.update({
            "NO_PROXY": f"localhost,127.0.0.1,::1,{host_ip}",
            "no_proxy": f"localhost,127.0.0.1,::1,{host_ip}",
            "GBSERVER__DATABASE__URL": database_url,
            "GBSERVER__REDIS__URL": "redis://127.0.0.1:6379/15",
            "GBSERVER__SERVER__PORT": str(args.http_port),
            "GBSERVER__SIP__PORT": str(args.sip_port),
            "GBSERVER__SIP__TCP_PORT": str(args.sip_port + 1),
            "GBSERVER__SIP__IP": host_ip,
            "GBSERVER__SIP__BIND_IP": "0.0.0.0",
            "GBSERVER__SIP__PASSWORD": args.sip_password,
            "GBSERVER__JT1078__TCP_PORT": "26121",
            "GBSERVER__JT1078__UDP_PORT": "26122",
            "GBSERVER_ZLM_PRIMARY_IP": "127.0.0.1",
            "GBSERVER_ZLM_PRIMARY_HTTP_PORT": str(proxy.port),
            "GBSERVER_ZLM_PRIMARY_HOOK_URL": f"http://host.docker.internal:{args.http_port}/api/zlm/hook",
            "GBSERVER_ZLM_PRIMARY_RTC_EXTERN_IP": host_ip,
        })
        backend, base = start_backend(args, root, env, "server.log")
        device = Device(root, (host_ip, args.mock_port), (host_ip, args.sip_port))
        mock, mock_output = start_mock(args, root, device)
        token = login(base)
        channel = bring_device_online(base, token, mock, mock_output)
        add_platform(base, token, "upstream", UPSTREAM)

        # 上级在 SDP 里给的收流端口：本机回环上的一个空闲端口（占着它，免得被别的进程用走）。
        holder = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        holder.bind(("127.0.0.1", 0))
        upstream = Upstream(device, channel, holder.getsockname()[1])
        try:
            a_cancel_while_the_send_port_is_being_allocated(upstream, zlm, secret)
            an_answered_upstream_invite(upstream, zlm, secret)
        finally:
            holder.close()
    finally:
        stop(mock)
        if mock_output is not None:
            mock_output.close()
        stop(backend)
        subprocess.run(["docker", "stop", container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if database:
            psql(args, ["-c", f'DROP DATABASE IF EXISTS "{database}" WITH (FORCE)'])
    print(f"upstream pull: verified ({proxy.slowed} openRtpServer delayed {OPEN_DELAY:.0f}s by the proxy)", flush=True)


def main():
    parser = argparse.ArgumentParser(description="Verify how the platform answers an upstream pull INVITE.")
    parser.add_argument("--binary", type=Path, default=REPO / "target/debug/gbserver")
    parser.add_argument("--host-ip", help="本机 IPv4（设备与 Docker 可达）；缺省自动探测")
    parser.add_argument("--http-port", type=int, default=18199)
    parser.add_argument("--sip-port", type=int, default=25099)
    parser.add_argument("--mock-port", type=int, default=25179)
    parser.add_argument("--zlm-http-port", type=int, default=18196)
    parser.add_argument("--rtp-ports", default="30550-30599")
    parser.add_argument("--zlm-image", default="zlmediakit/zlmediakit:master_py")
    parser.add_argument("--postgres", action="store_true", help="用一次性的 PostgreSQL 库代替临时 SQLite")
    parser.add_argument("--postgres-container", default="gbserver-postgres")
    parser.add_argument("--postgres-password", default=os.environ.get("GBSERVER_TEST_PG_PASSWORD", "postgrespw"))
    parser.add_argument("--workdir", type=Path, help="把后端与模拟器的日志留在这个目录里（排查用；目录须不存在）")
    args = parser.parse_args()
    if not args.binary.is_file():
        parser.error(f"backend binary not found: {args.binary}")
    if args.workdir:
        args.workdir.mkdir(parents=True)
        run(args, args.workdir.resolve())
        return
    with tempfile.TemporaryDirectory(prefix="gbserver-cascade-") as temp:
        try:
            run(args, Path(temp))
        except Exception:
            proxy = STATE.get("proxy")
            if proxy is not None:
                print("--- proxy requests ---")
                for kind, path in proxy.requests:
                    print(f"{kind}  {path}")
            for log in sorted(Path(temp).glob("*.log")):
                print(f"--- {log.name} (last lines) ---")
                print("\n".join(log.read_text(errors="replace").splitlines()[-25:]))
            raise


if __name__ == "__main__":
    main()
