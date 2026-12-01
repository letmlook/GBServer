#!/usr/bin/env python3
"""Verify on a real ZLMediaKit that an RTP listener nobody managed to close is not lost.

对话结束后平台要关掉为它开的收流端口。ZLM 一时拒绝时，这个端口以前只记一条日志就丢了。
这里在 ZLM 的 API 前面放一个反向代理，由脚本决定什么时候让关闭类请求
（`closeRtpServer`、`close_streams`）失败，核对三件事：

  1. BYE 发出去了、关端口被拒绝：这条流带着端口号出现在恢复列表的 `mediaCleanup` 里，
     ZLM 上的监听还在；代理恢复后不到半分钟，后台重试把监听关掉，列表清空。
  2. 等待重试期间同一个通道重新点播（流名相同）：重试发现流名已被新会话占用，
     不关新流的端口，也不多发一条 BYE。
  3. 录像下载进行中后端被 `kill -9`：下载与回放一样先写恢复日志。重启后恢复循环
     启动时先处理一次——关掉残留的监听、按原对话向设备发一条 BYE、删掉日志行；对账要
     连续两轮无主（60 秒后）才关，所以收尾的必须是恢复循环而不是对账。INVITE 的
     SDP 会话名是 `s=Download`；之后新的下载照常可用。

模拟器以 `--keep-rtp-after-bye` 运行：收到 BYE 照常应答，但继续推流。真实 ZLM 自己会在
大约 15 秒后关掉不再收流的监听，只有设备还在往端口里推时端口才会一直被占着 —— 这正是
重试队列和对账要收掉的泄漏。

隔离环境（后端、临时 ZLM 容器、端口）与 `verify_playback_restart_runtime.py` 相同。
固定端口必须空闲；`target/debug/gbserver` 需要事先构建。

用法（仓库根目录）：
    python3 mock/tools/sip-device/verify_cleanup_retry_runtime.py
"""

import argparse
import configparser
import json
import os
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_media_loss_runtime import PERIOD, Viewer  # noqa: E402
from verify_playback_restart_runtime import (  # noqa: E402
    DEVICE_ID, MOCK, REPO, api, bring_device_online, configure_port_range, discover_host_ip,
    login, media_count, psql, start_backend, start_zlm, stop, wait_until, wait_zlm,
)

HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))
FIRST_RETRY = 15


def zlm_api(base, secret, path, **params):
    query = urllib.parse.urlencode({"secret": secret, **params})
    with HTTP.open(urllib.request.Request(base + path + "?" + query), timeout=10) as response:
        return json.load(response)


def listeners(zlm, secret):
    """ZLM 上当前存在的收流监听：流标识 → 端口。"""
    result = zlm_api(zlm, secret, "/index/api/listRtpServer")
    assert result.get("code") == 0, result
    return {item["stream_id"]: item["port"] for item in result.get("data") or []}


class ZlmProxy(BaseHTTPRequestHandler):
    """后端与 ZLM 之间的 HTTP 代理：原样转发 API，按脚本的开关让关闭类请求失败。"""

    target = ""
    refuse_close = False
    refused = 0

    def do_GET(self):
        if not self.path.startswith("/index/api/"):
            self._reply(404, b'{"code":-1,"msg":"proxy: API only"}')
            return
        if ZlmProxy.refuse_close and self.path.startswith(
            ("/index/api/closeRtpServer", "/index/api/close_streams")
        ):
            ZlmProxy.refused += 1
            self._reply(200, '{"code":-300,"msg":"injected: close refused"}'.encode())
            return
        try:
            with HTTP.open(ZlmProxy.target + self.path, timeout=20) as response:
                self._reply(response.status, response.read())
        except urllib.error.HTTPError as error:
            self._reply(error.code, error.read())
        except OSError:
            self._reply(502, b'{"code":-1,"msg":"proxy: ZLM unreachable"}')

    def _reply(self, status, body):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def start_proxy(zlm):
    ZlmProxy.target = zlm
    # 后端按节点地址（本机 IPv4）访问 ZLM 的 API，代理要监听在同一个地址上。
    server = ThreadingHTTPServer(("0.0.0.0", 0), ZlmProxy)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, server.server_address[1]


def bye_total(path):
    try:
        return json.loads(path.read_text())["total"]
    except (OSError, ValueError, KeyError):
        return 0


def wait_bye_count(path, count):
    return wait_until(f"BYE number {count}", lambda: bye_total(path) >= count or None, 20)


def media_cleanup(base, token):
    listing = api(base, "/api/playback/recovery?offset=0&limit=100", token)
    assert listing["code"] == 0, listing
    return {item["streamId"]: item for item in listing["data"].get("mediaCleanup", [])}


def start_mock(args, bye_report):
    log_path = bye_report.with_name("mock.log")
    output = log_path.open("wb+")
    process = subprocess.Popen([
        sys.executable, str(MOCK), "--server", f"127.0.0.1:{args.sip_port}",
        "--local-port", str(args.mock_port), "--device-id", DEVICE_ID,
        "--username", DEVICE_ID, "--password", args.sip_password,
        "--channels", "1", "--auto-keepalive", "20", "--auto-bye-secs", "0", "--send-rtp",
        "--keep-rtp-after-bye",
    ], stdout=output, stderr=subprocess.STDOUT,
        env={**os.environ, "SIP_MOCK_BYE_REPORT": str(bye_report)})
    return process, output


class Rig:
    """一次运行里不变的那部分：隔离环境、令牌、ZLM 直连地址。"""

    def __init__(self, args, host_ip, zlm, secret, base, bye_path):
        self.args = args
        self.host_ip = host_ip
        self.zlm = zlm
        self.secret = secret
        self.base = base
        self.token = login(base)
        self.bye_path = bye_path

    def flv(self, stream):
        return f"http://{self.host_ip}:{self.args.zlm_http_port}/rtp/{stream}.live.flv"


def refused_close_is_retried(rig, channel):
    """第 1 段：BYE 已发出、ZLM 拒绝关闭。"""
    stream = f"{DEVICE_ID}_{channel}"
    result = api(rig.base, f"/api/play/start/{DEVICE_ID}/{channel}", rig.token, timeout=40)
    assert result["code"] == 0, result
    assert media_count(rig.base, rig.token, stream) > 0, "live stream is not registered"
    port = listeners(rig.zlm, rig.secret)[stream]
    viewer = Viewer(rig.flv(stream))
    byes = bye_total(rig.bye_path)
    ZlmProxy.refused = 0
    ZlmProxy.refuse_close = True
    try:
        stopped = api(rig.base, f"/api/play/stop/{DEVICE_ID}/{channel}", rig.token, timeout=40)
        assert stopped["code"] == 0, stopped
    finally:
        viewer.close()
    wait_bye_count(rig.bye_path, byes + 1)
    assert ZlmProxy.refused >= 2, "the proxy was not asked to close the listener"

    pending = media_cleanup(rig.base, rig.token)
    assert list(pending) == [stream], pending
    assert pending[stream]["port"] == port, pending
    assert pending[stream]["node"] and pending[stream]["attempts"] == 0, pending
    assert pending[stream]["nextRetryInSecs"] > 0, pending
    assert listeners(rig.zlm, rig.secret).get(stream) == port, "the refused listener disappeared"
    print(f"close refused after BYE: queued stream={stream} port={port} "
          f"(next retry in {pending[stream]['nextRetryInSecs']}s), listener still open", flush=True)

    ZlmProxy.refuse_close = False
    refused_before = ZlmProxy.refused
    wait_until("the background retry to close the listener",
               lambda: stream not in listeners(rig.zlm, rig.secret) or None,
               FIRST_RETRY + 25)
    assert media_cleanup(rig.base, rig.token) == {}, media_cleanup(rig.base, rig.token)
    assert ZlmProxy.refused == refused_before, "the retry went through a refusing proxy"
    assert bye_total(rig.bye_path) == byes + 1, "the retry sent another BYE"
    print("proxy restored: the background retry closed the listener and the list is empty", flush=True)


def a_replacement_on_the_same_name_is_spared(rig, channel):
    """第 2 段：等待重试期间同一通道重新点播。"""
    stream = f"{DEVICE_ID}_{channel}"
    result = api(rig.base, f"/api/play/start/{DEVICE_ID}/{channel}", rig.token, timeout=40)
    assert result["code"] == 0, result
    first_port = listeners(rig.zlm, rig.secret)[stream]
    Viewer(rig.flv(stream)).close()
    byes = bye_total(rig.bye_path)
    ZlmProxy.refuse_close = True
    stopped = api(rig.base, f"/api/play/stop/{DEVICE_ID}/{channel}", rig.token, timeout=40)
    ZlmProxy.refuse_close = False
    assert stopped["code"] == 0, stopped
    stopped_at = time.monotonic()
    wait_bye_count(rig.bye_path, byes + 1)
    assert stream in media_cleanup(rig.base, rig.token), "the refused close was not queued"

    # 旧的监听还占着这个流名：点播时先关掉它（这次 ZLM 正常应答），再开新端口。
    result = api(rig.base, f"/api/play/start/{DEVICE_ID}/{channel}", rig.token, timeout=40)
    assert result["code"] == 0, result
    second_port = listeners(rig.zlm, rig.secret).get(stream)
    assert second_port is not None, "the new listener is missing"
    viewer = Viewer(rig.flv(stream))
    try:
        # 过了第一次重试的时间：队列里的那一条发现流名已被新会话占用，应当作废。
        time.sleep(max(0.0, stopped_at + FIRST_RETRY + 10 - time.monotonic()))
        assert listeners(rig.zlm, rig.secret).get(stream) == second_port, "the retry closed the new listener"
        assert media_count(rig.base, rig.token, stream) > 0, "the new stream is gone"
        assert media_cleanup(rig.base, rig.token) == {}, media_cleanup(rig.base, rig.token)
        assert bye_total(rig.bye_path) == byes + 1, "the retry sent a BYE for the new session"
    finally:
        viewer.close()
    print(f"replacement on the same name: old port {first_port} replaced by {second_port}; "
          f"the queued retry left it alone and sent no BYE", flush=True)
    stopped = api(rig.base, f"/api/play/stop/{DEVICE_ID}/{channel}", rig.token, timeout=40)
    assert stopped["code"] == 0, stopped
    wait_until("the stopped stream to release its listener",
               lambda: not listeners(rig.zlm, rig.secret), 15)


def a_leftover_download_is_recovered(args, root, env, rig, backend, channel):
    """第 3 段：下载进行中后端被强制终止，重启后按恢复日志收尾并通知设备。"""
    result = api(rig.base, f"/api/gb_record/download/start/{DEVICE_ID}/{channel}?{PERIOD}",
                 rig.token, timeout=40)
    assert result["code"] == 0 and result["data"]["status"] == "downloading", result
    stream = result["data"]["streamId"]
    port = listeners(rig.zlm, rig.secret)[stream]
    Viewer(rig.flv(stream)).close()
    # 录像下载 INVITE 的会话名是 `s=Download`（GB/T 28181-2016），不是回放的 `s=Playback`。
    mock_log = (root / "mock.log").read_text(errors="replace")
    download_invites = [line for line in mock_log.splitlines() if "INVITE 收到" in line and "s=Download" in line]
    assert download_invites, "the download INVITE did not carry s=Download:\n" + "\n".join(
        line for line in mock_log.splitlines() if "INVITE 收到" in line)[-600:]
    before = json.loads(rig.bye_path.read_text()) if rig.bye_path.exists() else {}
    byes_before, invalid_before = before.get("total", 0), before.get("invalid", 0)
    os.kill(backend.pid, signal.SIGKILL)
    backend.wait(timeout=5)
    assert listeners(rig.zlm, rig.secret).get(stream) == port, "precondition gone: the listener should survive"
    print(f"backend killed during a download: the listener for {stream} (port {port}) is still open "
          f"and the device keeps pushing", flush=True)

    # 模拟器不重启：设备继续往那个端口推流，监听不会自己消失，只能靠平台来关。
    restarted_at = time.monotonic()
    backend, base = start_backend(args, root, env, "server-2.log")
    rig.base, rig.token = base, login(base)

    # 恢复循环启动时先处理一遍上一进程留下的日志行：关端口、按原对话发 BYE、删行。
    # 对账要连续两轮无主（60 秒后）才关：55 秒内收掉的才是恢复循环。
    wait_until("the leftover download listener to be closed by the recovery sweep",
               lambda: stream not in listeners(rig.zlm, rig.secret) or None, 90)
    elapsed = time.monotonic() - restarted_at
    assert elapsed < 55, f"closed only after {elapsed:.0f}s: the journal row was left to the reconciliation"
    wait_bye_count(rig.bye_path, byes_before + 1)
    report = json.loads(rig.bye_path.read_text())
    assert report["invalid"] == invalid_before, ("the device did not recognise the BYE as part of the download dialog",
                                                 report)
    listing = api(rig.base, "/api/playback/recovery?offset=0&limit=100", rig.token)
    assert listing["code"] == 0, listing
    assert listing["data"]["items"] == [], listing["data"]["items"]
    assert listing["data"]["mediaCleanup"] == [], listing["data"]["mediaCleanup"]
    log = (root / "server-2.log").read_text(errors="replace")
    assert "已收尾上次进程遗留的回放或下载" in log, "the backend log does not show the recovery sweep"
    assert "重启前遗留的收流端口已关闭" not in log, "the listener was closed by the reconciliation, not the journal"
    print(f"recovered {elapsed:.0f}s after the restart: listener closed, BYE sent in the download dialog "
          f"(dialog check valid), journal row gone", flush=True)

    result = api(rig.base, f"/api/gb_record/download/start/{DEVICE_ID}/{channel}?{PERIOD}",
                 rig.token, timeout=40)
    assert result["code"] == 0 and result["data"]["status"] == "downloading", result
    again = result["data"]["streamId"]
    stopped = api(rig.base, f"/api/gb_record/download/stop/{DEVICE_ID}/{channel}/{again}", rig.token)
    assert stopped["code"] == 0, stopped
    wait_until("the stopped download to release its listener",
               lambda: again not in listeners(rig.zlm, rig.secret) or None, 15)
    print(f"download afterwards: stream={again}; stop released its listener", flush=True)
    return backend


def run(args, root):
    host_ip = discover_host_ip(args.host_ip)
    container = "gbserver-cleanup-" + uuid.uuid4().hex[:10]
    backend = None
    mock = None
    mock_output = None
    database = None
    proxy = None
    args.sip_password = "cleanup-local-" + uuid.uuid4().hex[:6]
    try:
        if args.postgres:
            database = "gbserver_cleanup_" + uuid.uuid4().hex[:8]
            psql(args, ["-c", f'CREATE DATABASE "{database}"'])
            database_url = f"postgres://postgres:{args.postgres_password}@127.0.0.1:5432/{database}"
        else:
            args.database_path = root / "cleanup.db"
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
        proxy, proxy_port = start_proxy(zlm)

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
            "GBSERVER__JT1078__TCP_PORT": "26101",
            "GBSERVER__JT1078__UDP_PORT": "26102",
            # 后端只经由代理访问 ZLM 的 API；媒体与 hook 不经过代理。
            "GBSERVER_ZLM_PRIMARY_IP": host_ip,
            "GBSERVER_ZLM_PRIMARY_HTTP_PORT": str(proxy_port),
            "GBSERVER_ZLM_PRIMARY_HOOK_URL": f"http://host.docker.internal:{args.http_port}/api/zlm/hook",
            "GBSERVER_ZLM_PRIMARY_RTC_EXTERN_IP": host_ip,
        })
        backend, base = start_backend(args, root, env, "server-1.log")
        bye_path = root / "bye-1.json"
        mock, mock_output = start_mock(args, bye_path)
        rig = Rig(args, host_ip, zlm, secret, base, bye_path)
        channel = bring_device_online(base, rig.token, mock, mock_output)

        refused_close_is_retried(rig, channel)
        a_replacement_on_the_same_name_is_spared(rig, channel)
        backend = a_leftover_download_is_recovered(args, root, env, rig, backend, channel)
    finally:
        if proxy is not None:
            proxy.shutdown()
        stop(mock)
        if mock_output is not None:
            mock_output.close()
        stop(backend)
        subprocess.run(["docker", "stop", container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if database:
            psql(args, ["-c", f'DROP DATABASE IF EXISTS "{database}" WITH (FORCE)'])
    print("cleanup retry: verified", flush=True)


def main():
    parser = argparse.ArgumentParser(description="Verify that an RTP listener ZLM refused to close is retried.")
    parser.add_argument("--binary", type=Path, default=REPO / "target/debug/gbserver")
    parser.add_argument("--host-ip", help="本机 IPv4（设备与 Docker 可达）；缺省自动探测")
    parser.add_argument("--http-port", type=int, default=18195)
    parser.add_argument("--sip-port", type=int, default=25095)
    parser.add_argument("--mock-port", type=int, default=25175)
    parser.add_argument("--zlm-http-port", type=int, default=18196)
    parser.add_argument("--rtp-ports", default="30450-30499")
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
    with tempfile.TemporaryDirectory(prefix="gbserver-cleanup-") as temp:
        try:
            run(args, Path(temp))
        except Exception:
            for log in sorted(Path(temp).glob("*.log")):
                print(f"--- {log.name} (last lines) ---")
                print("\n".join(log.read_text(errors="replace").splitlines()[-25:]))
            raise


if __name__ == "__main__":
    main()
