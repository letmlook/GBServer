#!/usr/bin/env python3
"""Kill and restart the backend during an active playback and verify its recovery.

复现 2026-11-15 发现的场景，用真实 ZLM 和 SIP 模拟器核对修复：回放进行中 `kill -9`
后端，重启后这条回放的残留要被收尾——残留的收流端口关闭、设备收到原对话内的 BYE、
恢复列表和日志里都不再留有这条记录——之后新的回放照常可用。

分两段：
  1. 媒体节点正常：重启后立即收尾（关端口、发 BYE、删日志行）。
  2. 重启时媒体节点不可达：这一行留在恢复列表里并说明原因；节点恢复后自动收尾。

脚本自己启动并清理一套隔离环境——后端、临时 ZLM 容器、SIP 模拟器，端口与已有部署
错开——不触碰已有的 GBServer / ZLM 实例。固定端口必须空闲；`target/debug/gbserver`
需要事先构建。PostgreSQL 模式会在指定的容器里建一个一次性数据库，结束后删除。

用法（仓库根目录）：
    python3 mock/tools/sip-device/verify_playback_restart_runtime.py
    python3 mock/tools/sip-device/verify_playback_restart_runtime.py --postgres
"""

import argparse
import configparser
import hashlib
import ipaddress
import json
import os
import re
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
MOCK = Path(__file__).with_name("sip_device_mock.py")
DEVICE_ID = "34020000001320000001"
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def api(base, path, token=None, post=False, timeout=35):
    headers = {"access-token": token} if token else {}
    request = urllib.request.Request(base + path, headers=headers, data=b"" if post else None)
    with HTTP.open(request, timeout=timeout) as response:
        return json.load(response)


def login(base):
    query = urllib.parse.urlencode({
        "username": os.environ.get("GBSERVER_TEST_USERNAME", "admin"),
        "password": hashlib.md5(os.environ.get("GBSERVER_TEST_PASSWORD", "admin").encode()).hexdigest(),
    })
    return api(base, "/api/user/login?" + query, post=True)["data"]["accessToken"]


def zlm_request(base, secret, path, **params):
    query = urllib.parse.urlencode({"secret": secret, **params})
    with HTTP.open(urllib.request.Request(base + path + "?" + query), timeout=10) as response:
        return json.load(response)


def rtp_servers(zlm, secret):
    """ZLM 上当前存在的 RTP 收流监听（按流标识）。"""
    result = zlm_request(zlm, secret, "/index/api/listRtpServer")
    assert result.get("code") == 0, result
    return {item["stream_id"] for item in result.get("data") or []}


def media_count(base, token, stream):
    query = urllib.parse.urlencode({"app": "rtp", "stream": stream})
    response = api(base, "/api/media/stream_info_by_app_and_stream?" + query, token)
    assert response["code"] == 0, response
    return response["data"]["count"]


def discover_host_ip(explicit=None):
    """设备与 Docker 容器都能访问到的本机 IPv4。"""
    if explicit is None:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            probe.connect(("192.0.2.1", 9))
            explicit = probe.getsockname()[0]
    address = ipaddress.ip_address(explicit)
    if address.version != 4 or address.is_loopback or address.is_unspecified or address.is_multicast:
        raise ValueError("host IP must be a non-loopback IPv4 address reachable from Docker")
    return str(address)


def configure_port_range(text, old, new):
    if text.count(old) != 1:
        raise ValueError("expected exactly one port range in configuration")
    # 本脚本的后端（以及浏览器）从宿主机经发布端口访问 ZLM；部署文件里的白名单
    # 收紧后不覆盖这条路径 —— macOS Docker Desktop 上容器看到的源地址是网关
    # 192.168.65.1。隔离环境里改回 ZLM 镜像自带配置的默认值（含 192.168.0.0/16）；
    # ACL 本身由部署文档与配置单测覆盖，不在这里测。
    # ZLM 不按 CIDR 解析这一项：写成 0.0.0.0/0 实测整项不命中，API 一律回
    # -100「Your ip is not allowed to access the service」（2026-11-30 实测）。
    # 有 allow_ip_range 行却不是预期的收紧值时直接报错 —— 此前这里是无校验的
    # replace，锚点变了也不会有人发现。后端配置（application.toml）没有这一行，
    # 只换端口范围。
    tightened = "allow_ip_range=::1,127.0.0.1,172.16.0.0-172.31.255.255"
    image_default = ("allow_ip_range=::1,127.0.0.1,172.16.0.0-172.31.255.255,"
                     "192.168.0.0-192.168.255.255,10.0.0.0-10.255.255.255")
    allow = [line for line in text.splitlines() if line.startswith("allow_ip_range=")]
    if allow and allow != [tightened]:
        raise ValueError("unexpected allow_ip_range in configuration: " + repr(allow))
    if allow:
        text = text.replace(tightened + "\n", image_default + "\n")
    return text.replace(old, new)


def wait_until(description, probe, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.25)
    raise AssertionError("timed out waiting for " + description)


def wait_health(process, base, log_path, timeout=60):
    def healthy():
        if process.poll() is not None:
            raise RuntimeError("GBServer exited during startup; last log lines:\n"
                               + log_path.read_text(errors="replace")[-2000:])
        try:
            with HTTP.open(base + "/api/health", timeout=1) as response:
                return response.status == 200
        except OSError:
            return False
    wait_until("GBServer health check", healthy, timeout)


def stop(process):
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def start_backend(args, root, env, log_name):
    log_path = root / log_name
    with log_path.open("w") as log:
        process = subprocess.Popen([str(args.binary)], cwd=root, env=env,
                                   stdout=log, stderr=subprocess.STDOUT)
    base = f"http://127.0.0.1:{args.http_port}"
    wait_health(process, base, log_path)
    return process, base


def start_mock(args, root, name, bye_report):
    log_path = root / f"{name}.log"
    output = log_path.open("wb+")
    process = subprocess.Popen([
        sys.executable, str(MOCK), "--server", f"127.0.0.1:{args.sip_port}",
        "--local-port", str(args.mock_port), "--device-id", DEVICE_ID,
        "--username", DEVICE_ID, "--password", args.sip_password,
        "--channels", "1", "--auto-keepalive", "20", "--auto-bye-secs", "0", "--send-rtp",
    ], stdout=output, stderr=subprocess.STDOUT,
        env={**os.environ, "SIP_MOCK_BYE_REPORT": str(bye_report)})
    return process, output, log_path


def mock_log(output):
    output.flush()
    output.seek(0)
    return output.read().decode(errors="replace")


def bring_device_online(base, token, process, output):
    def online():
        assert process.poll() is None, "SIP Mock exited before registration"
        return api(base, "/api/device/query/sync_status?deviceId=" + DEVICE_ID, token)["data"]["online"]
    wait_until("SIP Mock to register", online, 20)
    assert api(base, f"/api/device/query/devices/{DEVICE_ID}/sync", token)["code"] == 0
    listing = api(base, "/api/common/channel/list?count=100", token)
    return next(row["channelId"] for row in listing["data"]["list"] if row["deviceId"] == DEVICE_ID)


def start_playback(base, token, channel):
    period = urllib.parse.urlencode({"startTime": "2026-10-18T10:00:00", "endTime": "2026-10-18T10:01:00"})
    result = api(base, f"/api/playback/start/{DEVICE_ID}/{channel}?{period}", token, timeout=40)
    assert result["code"] == 0, result
    stream = result["data"]["streamId"]
    assert media_count(base, token, stream) > 0, "playback stream is not registered"
    with HTTP.open(result["data"]["flvUrl"], timeout=10) as response:
        assert response.read(3) == b"FLV", "FLV URL did not return media"
    return stream


def invited_ssrc(log):
    match = re.search(r"y=(\d+)", log)
    assert match, "SIP Mock did not log an INVITE"
    return match.group(1)


def journal_rows(args, database):
    if database:
        result = subprocess.run(["docker", "exec", args.postgres_container, "psql", "-U", "postgres",
                                 "-d", database, "-tAc", "select count(*) from gb_playback_recovery"],
                                check=True, capture_output=True, text=True)
        return int(result.stdout.strip())
    with sqlite3.connect(args.database_path) as db:
        return db.execute("select count(*) from gb_playback_recovery").fetchone()[0]


def psql(args, arguments, data=None):
    subprocess.run(["docker", "exec", "-i", args.postgres_container, "psql", "-U", "postgres",
                    "-v", "ON_ERROR_STOP=1", *arguments],
                   input=data, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)


def start_zlm(args, root, container):
    """临时 ZLM：沿用仓库的 config.ini，只把收流端口池换成隔离的网段。"""
    subprocess.run(["docker", "run", "-d", "--rm", "--name", container,
                    "-p", f"{args.zlm_http_port}:8080",
                    "-p", f"{args.rtp_ports}:{args.rtp_ports}/tcp",
                    "-p", f"{args.rtp_ports}:{args.rtp_ports}/udp",
                    "-v", str(root / "zlm.ini") + ":/opt/media/conf/config.ini:ro",
                    args.zlm_image], check=True, stdout=subprocess.DEVNULL)


def wait_zlm(zlm, secret):
    def ready():
        try:
            rtp_servers(zlm, secret)
            return True
        except (OSError, AssertionError):
            return False
    wait_until("ZLM to answer its API", ready, 90)


def run(args, root):
    host_ip = discover_host_ip(args.host_ip)
    container = "gbserver-restart-" + uuid.uuid4().hex[:10]
    backend = None
    mock = None
    mock_output = None
    database = None
    sip_password = "restart-local-" + uuid.uuid4().hex[:6]
    args.sip_password = sip_password
    try:
        if args.postgres:
            database = "gbserver_restart_" + uuid.uuid4().hex[:8]
            psql(args, ["-c", f'CREATE DATABASE "{database}"'])
            psql(args, ["-d", database], (REPO / "database/init-postgresql-2.7.4.sql").read_bytes())
            database_url = f"postgres://postgres:{args.postgres_password}@127.0.0.1:5432/{database}"
        else:
            args.database_path = root / "restart.db"
            with sqlite3.connect(args.database_path) as db:
                db.executescript((REPO / "database/init-sqlite-2.7.4.sql").read_text())
            database_url = "sqlite://" + str(args.database_path) + "?mode=rwc"

        # 临时 ZLM 的配置：只换收流端口池。
        zlm_ini = configure_port_range((REPO / "docker/zlm/config.ini").read_text(),
                                       "port_range=30000-30100", f"port_range={args.rtp_ports}")
        (root / "zlm.ini").write_text(zlm_ini)
        parser = configparser.ConfigParser(strict=False, interpolation=None)
        parser.read_string(zlm_ini)
        secret = parser.get("api", "secret")
        zlm = f"http://127.0.0.1:{args.zlm_http_port}"
        start_zlm(args, root, container)
        wait_zlm(zlm, secret)

        # 后端配置：只换收流端口池，其余沿用仓库配置；地址用环境变量覆盖。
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
            # 复用本机 Redis 时用自己的库，不碰已有部署的数据。
            "GBSERVER__REDIS__URL": "redis://127.0.0.1:6379/15",
            "GBSERVER__SERVER__PORT": str(args.http_port),
            "GBSERVER__SIP__PORT": str(args.sip_port),
            "GBSERVER__SIP__TCP_PORT": str(args.sip_port + 1),
            "GBSERVER__SIP__IP": host_ip,
            "GBSERVER__SIP__BIND_IP": "0.0.0.0",
            "GBSERVER__SIP__PASSWORD": sip_password,
            "GBSERVER__JT1078__TCP_PORT": "26101",
            "GBSERVER__JT1078__UDP_PORT": "26102",
            "GBSERVER_ZLM_PRIMARY_IP": host_ip,
            "GBSERVER_ZLM_PRIMARY_HTTP_PORT": str(args.zlm_http_port),
            "GBSERVER_ZLM_PRIMARY_HOOK_URL": f"http://host.docker.internal:{args.http_port}/api/zlm/hook",
            "GBSERVER_ZLM_PRIMARY_RTC_EXTERN_IP": host_ip,
        })

        backend, base = start_backend(args, root, env, "server-1.log")
        bye_report = root / "bye-1.json"
        mock, mock_output, _ = start_mock(args, root, "mock-1", bye_report)
        token = login(base)
        channel = bring_device_online(base, token, mock, mock_output)

        stream = start_playback(base, token, channel)
        first_ssrc = invited_ssrc(mock_log(mock_output))
        assert stream in rtp_servers(zlm, secret), "active playback has no RTP listener"
        assert journal_rows(args, database) == 1, "active playback was not journaled"
        print(f"playback running: stream={stream} ssrc={first_ssrc} (journal has 1 row)", flush=True)

        # 进程被强制终止：它没有机会清理任何东西。
        os.kill(backend.pid, signal.SIGKILL)
        backend.wait(timeout=5)
        backend = None
        assert stream in rtp_servers(zlm, secret), "precondition gone: the RTP listener should survive the kill"
        print("backend killed: the RTP listener is still open on ZLM", flush=True)

        backend, base = start_backend(args, root, env, "server-2.log")
        token = login(base)
        report = {}

        def recovered():
            nonlocal report
            if stream in rtp_servers(zlm, secret):
                return False
            if bye_report.exists():
                report = json.loads(bye_report.read_text())
            listing = api(base, "/api/playback/recovery?offset=0&limit=100", token)
            return listing["code"] == 0 and listing["data"]["total"] == 0 and report.get("valid", 0) >= 1

        started = time.monotonic()
        wait_until("the interrupted playback to be recovered", recovered, args.recover_timeout)
        elapsed = time.monotonic() - started
        assert report["invalid"] == 0 and report["late"] == 0, report
        assert journal_rows(args, database) == 0, "recovered playback still has a journal row"
        recovered_log = (root / "server-2.log").read_text(errors="replace")
        assert "已收尾上次进程遗留的回放" in recovered_log, "backend log does not show the recovery"
        print(f"recovered {elapsed:.1f}s after restart: listener closed, BYE valid={report['valid']} "
              f"invalid={report['invalid']}, recovery list empty, journal empty", flush=True)

        # 设备在本进程还没有注册过：换一个新启动的模拟器，核对恢复之后回放照常可用。
        stop(mock)
        mock_output.close()
        bye_report = root / "bye-2.json"
        mock, mock_output, _ = start_mock(args, root, "mock-2", bye_report)
        channel = bring_device_online(base, token, mock, mock_output)
        second = start_playback(base, token, channel)
        second_ssrc = invited_ssrc(mock_log(mock_output))
        assert rtp_servers(zlm, secret) == {second}, "old listener survived or new listener missing"
        stopped = api(base, f"/api/playback/stop/{DEVICE_ID}/{channel}/{second}", token)
        assert stopped["code"] == 0, stopped
        wait_until("the stopped playback to release its listener",
                   lambda: not rtp_servers(zlm, secret), 15)
        report = json.loads(bye_report.read_text())
        assert report["valid"] >= 1 and report["invalid"] == 0, report
        assert journal_rows(args, database) == 0
        print(f"playback after recovery: stream={second} ssrc={second_ssrc}; stop sent a valid BYE", flush=True)

        # 第二段：重启时媒体节点不可达。这一行清不掉，必须留在恢复列表里并说明原因；
        # 节点恢复后由恢复循环自动收尾。
        third = start_playback(base, token, channel)
        assert journal_rows(args, database) == 1
        os.kill(backend.pid, signal.SIGKILL)
        backend.wait(timeout=5)
        backend = None
        subprocess.run(["docker", "stop", container], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        backend, base = start_backend(args, root, env, "server-3.log")
        token = login(base)
        listing = api(base, "/api/playback/recovery?offset=0&limit=100", token)
        assert listing["code"] == 0 and listing["data"]["total"] == 1, listing
        item = listing["data"]["items"][0]
        assert item["streamId"] == third and item["status"] == "recovery_required", item
        assert item["retryable"] is True, item
        print(f"restart with the media node down: the playback stays in the recovery list "
              f"({item['retryReason']})", flush=True)
        start_zlm(args, root, container)
        wait_zlm(zlm, secret)

        def recovered_again():
            if bye_report.exists():
                report.clear()
                report.update(json.loads(bye_report.read_text()))
            listing = api(base, "/api/playback/recovery?offset=0&limit=100", token)
            return (listing["code"] == 0 and listing["data"]["total"] == 0
                    and report.get("valid", 0) >= 2)

        # 恢复循环每 30 秒一轮：节点恢复后最多再等一轮多一点。
        wait_until("the playback to be recovered once the media node is back", recovered_again,
                   args.recover_timeout + 45)
        assert report["invalid"] == 0 and report["late"] == 0, report
        assert journal_rows(args, database) == 0
        print(f"media node back: the playback was recovered and its BYE is valid "
              f"(report valid={report['valid']} invalid={report['invalid']})", flush=True)
    finally:
        stop(mock)
        if mock_output is not None:
            mock_output.close()
        stop(backend)
        subprocess.run(["docker", "stop", container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if database:
            psql(args, ["-c", f'DROP DATABASE IF EXISTS "{database}" WITH (FORCE)'])
    print("playback restart recovery: verified", flush=True)


def main():
    parser = argparse.ArgumentParser(description="Kill and restart the backend during an active playback.")
    parser.add_argument("--binary", type=Path, default=REPO / "target/debug/gbserver")
    parser.add_argument("--host-ip", help="本机 IPv4（设备与 Docker 可达）；缺省自动探测")
    parser.add_argument("--http-port", type=int, default=18191)
    parser.add_argument("--sip-port", type=int, default=25080)
    parser.add_argument("--mock-port", type=int, default=25160)
    parser.add_argument("--zlm-http-port", type=int, default=18190)
    parser.add_argument("--rtp-ports", default="30250-30299")
    parser.add_argument("--zlm-image", default="zlmediakit/zlmediakit:master_py")
    parser.add_argument("--postgres", action="store_true", help="用一次性的 PostgreSQL 库代替临时 SQLite")
    parser.add_argument("--postgres-container", default="gbserver-postgres")
    parser.add_argument("--postgres-password", default=os.environ.get("GBSERVER_TEST_PG_PASSWORD", "postgrespw"))
    parser.add_argument("--recover-timeout", type=float, default=60.0)
    args = parser.parse_args()
    if not args.binary.is_file():
        parser.error(f"backend binary not found: {args.binary}")
    with tempfile.TemporaryDirectory(prefix="gbserver-restart-") as temp:
        try:
            run(args, Path(temp))
        except Exception:
            for log in sorted(Path(temp).glob("*.log")):
                print(f"--- {log.name} (last lines) ---")
                print("\n".join(log.read_text(errors="replace").splitlines()[-25:]))
            raise


if __name__ == "__main__":
    main()
