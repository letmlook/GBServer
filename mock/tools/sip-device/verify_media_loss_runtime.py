#!/usr/bin/env python3
"""Verify that a dialog whose media stops is ended exactly once: live, playback, download.

设备在直播、回放或下载进行中停止推 RTP（摄像头或编码器出故障），信令与注册都正常。
ZLM 在 `rtp_proxy.timeoutSec` 秒后报 `on_rtp_server_timeout`，同一次丢失还会跟着每种
协议各一条注销事件。平台应当只发一条对话内的 BYE，并且：

  - 直播：ZLM 上的收流监听关闭；
  - 回放：收流监听关闭，恢复日志行随对话删除，回放列表里不再有它；
  - 下载：收流监听关闭，已收到的部分落盘，进度变为「已完成」；下载自 2026-12-01 起
    也写恢复日志，这一行同样随对话删除。

之后新的回放照常可用。隔离环境（后端、临时 ZLM 容器、端口）与
`verify_playback_restart_runtime.py` 相同，这里只多给模拟器加 `--rtp-stop-file`：
每一路流媒体就绪、有观看者之后，脚本才让模拟器停止发 RTP。
固定端口必须空闲；`target/debug/gbserver` 需要事先构建。

用法（仓库根目录）：
    python3 mock/tools/sip-device/verify_media_loss_runtime.py
    python3 mock/tools/sip-device/verify_media_loss_runtime.py --postgres
"""

import argparse
import configparser
import json
import os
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
from verify_playback_restart_runtime import (  # noqa: E402
    DEVICE_ID, MOCK, REPO, api, bring_device_online, configure_port_range, discover_host_ip,
    journal_rows, login, media_count, mock_log, psql, rtp_servers, start_backend, start_zlm,
    stop, wait_until, wait_zlm,
)

PERIOD = urllib.parse.urlencode({"startTime": "2026-10-18T10:00:00", "endTime": "2026-10-18T10:01:00"})
STOP_MARK = "按 --rtp-stop-file 停止推流"
BYE_LOG_MARK = "Sent session BYE to device"
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class Rig:
    """一次运行里不变的那部分：隔离环境、令牌、日志位置。"""

    def __init__(self, args, database, host_ip, zlm, secret, base, token, channel,
                 bye_path, server_log, mock_output, stop_file):
        self.args = args
        self.database = database
        self.host_ip = host_ip
        self.zlm = zlm
        self.secret = secret
        self.base = base
        self.token = token
        self.channel = channel
        self.bye_path = bye_path
        self.server_log = server_log
        self.mock_output = mock_output
        # 这个文件出现时模拟器停止发 RTP（`--rtp-stop-file`）。
        self.stop_file = stop_file


class Viewer:
    """一直挂着的播放连接。没有观看者时 ZLM 会在 `streamNoneReaderDelayMS`（20 秒）之后以
    「无人观看」关流，与 15 秒的收流超时撞在一起，就说不清对话是被谁结束的。"""

    def __init__(self, url):
        self._response = HTTP.open(url, timeout=60)
        assert self._response.read(3) == b"FLV", "viewer did not receive media: " + url
        self._thread = threading.Thread(target=self._drain, daemon=True)
        self._thread.start()

    def _drain(self):
        try:
            while self._response.read(4096):
                pass
        except OSError:
            pass  # 流结束后 ZLM 断开连接。

    def close(self):
        try:
            self._response.close()
        except OSError:
            pass


def start_mock(args, bye_report):
    log_path = bye_report.with_name("mock.log")
    output = log_path.open("wb+")
    process = subprocess.Popen([
        sys.executable, str(MOCK), "--server", f"127.0.0.1:{args.sip_port}",
        "--local-port", str(args.mock_port), "--device-id", DEVICE_ID,
        "--username", DEVICE_ID, "--password", args.sip_password,
        "--channels", "1", "--auto-keepalive", "20", "--auto-bye-secs", "0", "--send-rtp",
        "--rtp-stop-file", str(args.stop_file),
    ], stdout=output, stderr=subprocess.STDOUT,
        env={**os.environ, "SIP_MOCK_BYE_REPORT": str(bye_report)})
    return process, output


def bye_report(path):
    """模拟器收到 BYE 后整份重写报告，不是原子操作：读到写了一半的就稍等再读。"""
    for _ in range(40):
        try:
            return json.loads(path.read_text())
        except FileNotFoundError:
            return {"total": 0, "valid": 0, "invalid": 0, "late": 0}
        except (OSError, ValueError):
            time.sleep(0.05)
    raise AssertionError("BYE report is unreadable: " + str(path))


def start_stream(kind, rig):
    # 上一路断流时留下的停止文件要清掉，否则模拟器收到 INVITE 后立刻停推。
    rig.stop_file.unlink(missing_ok=True)
    if kind == "live":
        result = api(rig.base, f"/api/play/start/{DEVICE_ID}/{rig.channel}", rig.token, timeout=40)
        assert result["code"] == 0, result
        return f"{DEVICE_ID}_{rig.channel}"
    if kind == "playback":
        result = api(rig.base, f"/api/playback/start/{DEVICE_ID}/{rig.channel}?{PERIOD}", rig.token, timeout=40)
        assert result["code"] == 0, result
        return result["data"]["streamId"]
    result = api(rig.base, f"/api/gb_record/download/start/{DEVICE_ID}/{rig.channel}?{PERIOD}",
                 rig.token, timeout=40)
    assert result["code"] == 0 and result["data"]["status"] == "downloading", result
    return result["data"]["streamId"]


def download_finished(rig, stream):
    progress = api(rig.base, f"/api/gb_record/download/progress/{DEVICE_ID}/{rig.channel}/{stream}", rig.token)
    assert progress["code"] == 0, progress
    data = progress["data"]
    return data.get("status") == "completed" and data.get("currentBytes", 0) > 0


def lose_media(rig, kind, index):
    """起一路流，等设备停推，核对平台只发一条 BYE 并各自收尾。返回从停推到 BYE 的秒数。"""
    before = bye_report(rig.bye_path)
    log_offset = rig.server_log.stat().st_size
    stream = start_stream(kind, rig)
    assert media_count(rig.base, rig.token, stream) > 0, f"{kind} stream is not registered"
    assert stream in rtp_servers(rig.zlm, rig.secret), f"{kind} has no RTP listener"
    # 回放与录像下载在起流前各写一行恢复日志；直播不写。
    assert journal_rows(rig.args, rig.database) == (0 if kind == "live" else 1), \
        "unexpected journal rows while media flows"
    print(f"{kind}: stream={stream} running", flush=True)

    viewer = Viewer(f"http://{rig.host_ip}:{rig.args.zlm_http_port}/rtp/{stream}.live.flv")
    try:
        # 先让它推一阵（下载的录制要收到画面才开始写文件），再让设备断流。
        time.sleep(rig.args.hold)
        rig.stop_file.touch()

        def stopped():
            return time.monotonic() if mock_log(rig.mock_output).count(STOP_MARK) > index else None

        stopped_at = wait_until(f"the device to stop sending RTP for {kind}", stopped, 15)
        assert bye_report(rig.bye_path)["total"] == before["total"], \
            f"{kind}: the dialog ended while media was flowing"

        def bye_arrived():
            if stream in rtp_servers(rig.zlm, rig.secret):
                return None
            return time.monotonic() if bye_report(rig.bye_path)["total"] == before["total"] + 1 else None

        bye_at = wait_until(f"the platform to end the {kind} dialog", bye_arrived, rig.args.loss_timeout)
    finally:
        viewer.close()
    elapsed = bye_at - stopped_at
    assert elapsed >= rig.args.zlm_timeout - 2, (
        f"{kind}: the dialog ended {elapsed:.1f}s after the media stopped; that was not the RTP timeout")

    if kind == "download":
        wait_until("the interrupted download to be written as an MP4",
                   lambda: download_finished(rig, stream), 20)

    # 同一次丢失还会再报几遍（每种协议一条注销事件，投递失败时 ZLM 还会重试）：
    # 再观察一会儿，确认没有第二条 BYE。
    time.sleep(rig.args.observe)
    report = bye_report(rig.bye_path)
    assert report["total"] == before["total"] + 1, f"{kind}: {report}"
    assert report["valid"] == before["valid"] + 1, f"{kind}: {report}"
    assert report["invalid"] == before["invalid"] and report["late"] == before["late"], f"{kind}: {report}"
    with rig.server_log.open("rb") as log:
        log.seek(log_offset)
        section = log.read().decode(errors="replace")
    assert f"RTP server timeout: stream_id={stream} " in section, f"{kind}: no RTP timeout was logged"
    byes = [line for line in section.splitlines() if BYE_LOG_MARK in line]
    assert len(byes) == 1, f"{kind}: {byes}"
    assert media_count(rig.base, rig.token, stream) == 0, f"{kind}: stream still registered"

    if kind in ("playback", "download"):
        assert journal_rows(rig.args, rig.database) == 0, f"ended {kind} still has a journal row"
        # 条目已从回放列表删除：再停一次得到的是「无活动回放会话」，不会再发 BYE。
        again = api(rig.base, f"/api/playback/stop/{DEVICE_ID}/{rig.channel}/{stream}", rig.token)
        assert again["code"] != 0 and "无活动回放会话" in again["msg"], again
    if kind == "download":
        assert download_finished(rig, stream), "download did not finish with a file"
    assert bye_report(rig.bye_path)["total"] == before["total"] + 1, f"{kind}: a second BYE was sent"
    print(f"{kind}: media stopped, BYE sent {elapsed:.1f}s later; exactly one BYE, valid "
          f"(report total={report['total']} valid={report['valid']} invalid={report['invalid']})", flush=True)
    return elapsed


def run(args, root):
    host_ip = discover_host_ip(args.host_ip)
    container = "gbserver-medialoss-" + uuid.uuid4().hex[:10]
    backend = None
    mock = None
    mock_output = None
    database = None
    args.sip_password = "medialoss-local-" + uuid.uuid4().hex[:6]
    args.stop_file = root / "stop-rtp"
    try:
        if args.postgres:
            database = "gbserver_medialoss_" + uuid.uuid4().hex[:8]
            psql(args, ["-c", f'CREATE DATABASE "{database}"'])
            database_url = f"postgres://postgres:{args.postgres_password}@127.0.0.1:5432/{database}"
        else:
            args.database_path = root / "medialoss.db"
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
            "GBSERVER_ZLM_PRIMARY_IP": host_ip,
            "GBSERVER_ZLM_PRIMARY_HTTP_PORT": str(args.zlm_http_port),
            "GBSERVER_ZLM_PRIMARY_HOOK_URL": f"http://host.docker.internal:{args.http_port}/api/zlm/hook",
            "GBSERVER_ZLM_PRIMARY_RTC_EXTERN_IP": host_ip,
        })
        backend, base = start_backend(args, root, env, "server.log")
        bye_path = root / "bye.json"
        mock, mock_output = start_mock(args, bye_path)
        token = login(base)
        channel = bring_device_online(base, token, mock, mock_output)
        rig = Rig(args, database, host_ip, zlm, secret, base, token, channel,
                  bye_path, root / "server.log", mock_output, args.stop_file)

        for index, kind in enumerate(("live", "playback", "download")):
            lose_media(rig, kind, index)
        assert not rtp_servers(zlm, secret), "a listener survived its dialog"

        # 三次丢失之后平台照常工作：新回放起得来，也能正常停止。
        stream = start_stream("playback", rig)
        before = bye_report(bye_path)["total"]
        stopped = api(rig.base, f"/api/playback/stop/{DEVICE_ID}/{channel}/{stream}", token)
        assert stopped["code"] == 0, stopped
        wait_until("the stopped playback to release its listener", lambda: not rtp_servers(zlm, secret), 15)
        report = bye_report(bye_path)
        assert report["total"] == before + 1 and report["invalid"] == 0, report
        assert journal_rows(args, database) == 0
        print(f"playback afterwards: stream={stream}; stop sent a valid BYE", flush=True)
    finally:
        stop(mock)
        if mock_output is not None:
            mock_output.close()
        stop(backend)
        subprocess.run(["docker", "stop", container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if database:
            psql(args, ["-c", f'DROP DATABASE IF EXISTS "{database}" WITH (FORCE)'])
    print("media loss handling: verified", flush=True)


def main():
    parser = argparse.ArgumentParser(description="End a dialog once when its media stops: live, playback, download.")
    parser.add_argument("--binary", type=Path, default=REPO / "target/debug/gbserver")
    parser.add_argument("--host-ip", help="本机 IPv4（设备与 Docker 可达）；缺省自动探测")
    parser.add_argument("--http-port", type=int, default=18193)
    parser.add_argument("--sip-port", type=int, default=25090)
    parser.add_argument("--mock-port", type=int, default=25170)
    parser.add_argument("--zlm-http-port", type=int, default=18194)
    parser.add_argument("--rtp-ports", default="30350-30399")
    parser.add_argument("--zlm-image", default="zlmediakit/zlmediakit:master_py")
    parser.add_argument("--postgres", action="store_true", help="用一次性的 PostgreSQL 库代替临时 SQLite")
    parser.add_argument("--postgres-container", default="gbserver-postgres")
    parser.add_argument("--postgres-password", default=os.environ.get("GBSERVER_TEST_PG_PASSWORD", "postgrespw"))
    parser.add_argument("--hold", type=float, default=6.0, help="媒体就绪之后再推多少秒才断流")
    parser.add_argument("--zlm-timeout", type=float, default=15.0, help="临时 ZLM 的 rtp_proxy.timeoutSec")
    parser.add_argument("--loss-timeout", type=float, default=50.0, help="停推之后等平台发 BYE 的上限")
    parser.add_argument("--observe", type=float, default=8.0, help="收到 BYE 之后再观察多少秒，确认没有第二条")
    parser.add_argument("--workdir", type=Path, help="把后端与模拟器的日志留在这个目录里（排查用；目录须不存在）")
    args = parser.parse_args()
    if not args.binary.is_file():
        parser.error(f"backend binary not found: {args.binary}")
    if args.workdir:
        args.workdir.mkdir(parents=True)
        run(args, args.workdir.resolve())
        return
    with tempfile.TemporaryDirectory(prefix="gbserver-medialoss-") as temp:
        try:
            run(args, Path(temp))
        except Exception:
            for log in sorted(Path(temp).glob("*.log")):
                print(f"--- {log.name} (last lines) ---")
                print("\n".join(log.read_text(errors="replace").splitlines()[-25:]))
            raise


if __name__ == "__main__":
    main()
