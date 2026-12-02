#!/usr/bin/env python3
"""Verify on a real ZLMediaKit how the platform answers a CANCEL.

此前 `handle_cancel` 按 Call-ID 找到任何会话都直接终结并关掉收流端口：报着某一路点播的
Call-ID 发一条 CANCEL 就能把它停掉；对不认识的对话也回 200 加 487，而 487 的 CSeq 写的是
CANCEL、To 里没有平台的 tag。这里让模拟器从它自己的端口发出真实的 SIP 报文，核对：

  1. 设备 INVITE 平台，等应答时 CANCEL：CANCEL 得到 200，INVITE 得到 487
     （CSeq 是 INVITE 的，To 带平台在 100 里用过的 tag），ZLM 上不留收流端口。
  2. 同一条 INVITE 重传（487 丢了）：只重发 487，不再开端口；同一条 CANCEL 重传
     （200 丢了）：只重复 200。
  3. 设备 INVITE 被 200 OK 应答之后再 CANCEL：只回 481，对话和它的收流端口都不动；
     随后的 BYE 才把端口收回去。
  4. 抄走平台自己发出的那路点播的 Call-ID 与 Via branch 发 CANCEL：只回 481，
     直播流不受影响。
  5. 不认识的对话：只回 481。
  6. 没在平台登记过的来电方 INVITE（B50）：只回 403，ZLM 上不开收流端口；
     已登记设备的 INVITE 照常（第 1 段）。

模拟器用 `--rx-journal` 记下收到的每条报文，用 `--sip-command-dir` 发出脚本写好的报文。
隔离环境（后端、临时 ZLM 容器、端口）与 `verify_playback_restart_runtime.py` 相同。
固定端口必须空闲；`target/debug/gbserver` 需要事先构建。

用法（仓库根目录）：
    python3 mock/tools/sip-device/verify_inbound_cancel_runtime.py
"""

import argparse
import configparser
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.parse
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_playback_restart_runtime import (  # noqa: E402
    DEVICE_ID, MOCK, REPO, api, bring_device_online, configure_port_range, discover_host_ip,
    login, media_count, psql, start_backend, start_zlm, stop, wait_until, wait_zlm, zlm_request,
)

# 留给应答出错的时间：之后日志里没有新报文，就认为对方不会再回。
SETTLE = 0.8


def listeners(zlm, secret):
    """ZLM 上当前存在的收流监听：流标识 → 端口。"""
    result = zlm_request(zlm, secret, "/index/api/listRtpServer")
    assert result.get("code") == 0, result
    return {item["stream_id"]: item["port"] for item in result.get("data") or []}


def bye_total(path):
    try:
        return json.loads(path.read_text())["total"]
    except (OSError, ValueError, KeyError):
        return 0


def parse(text):
    """一行起始行加头字段（小写名）。"""
    head = text.partition("\r\n\r\n")[0].replace("\r\n", "\n")
    lines = head.split("\n")
    headers = {}
    for line in lines[1:]:
        name, _, value = line.partition(":")
        headers.setdefault(name.strip().lower(), value.strip())
    return lines[0], headers


class Device:
    """模拟器那头：它收到的报文（`--rx-journal`）和替它发出的报文（`--sip-command-dir`）。"""

    def __init__(self, root, address, platform):
        self.journal = root / "rx.log"
        self.commands = root / "commands"
        self.commands.mkdir()
        self.address = address  # (ip, port)：模拟器对外的地址
        self.platform = platform  # 平台 SIP 的 (ip, port)
        self.sent = 0

    def received(self):
        """按接收顺序返回模拟器收到的报文。"""
        try:
            text = self.journal.read_text(errors="replace")
        except OSError:
            return []
        messages = []
        for record in text.split("<<< ")[1:]:
            _, _, message = record.partition("\n")
            if message:
                messages.append(message)
        return messages

    def for_call(self, call_id):
        return [
            message for message in self.received()
            if parse(message)[1].get("call-id") == call_id
        ]

    def platform_invite(self):
        """平台发给设备的最新一条 INVITE（设备自己发出的那些 Call-ID 以 `cancel-` 开头）。"""
        return next(
            (
                message for message in reversed(self.received())
                if message.startswith("INVITE ")
                and not parse(message)[1].get("call-id", "").startswith("cancel-")
            ),
            None,
        )

    def responses(self, call_id):
        """这条对话收到的应答：[(状态码, CSeq, To)]。"""
        found = []
        for message in self.for_call(call_id):
            first, headers = parse(message)
            if first.startswith("SIP/2.0 "):
                found.append((int(first.split()[1]), headers["cseq"], headers.get("to", "")))
        return found

    def send(self, name, text):
        """替模拟器发一条报文；文件名带序号，模拟器按序发出。返回时报文已经发出。"""
        self.sent += 1
        path = self.commands / f"{self.sent:03d}-{name}.sip"
        path.write_text(text, encoding="utf-8")
        deadline = time.monotonic() + 10
        while path.exists():
            if time.monotonic() > deadline:
                raise AssertionError(f"the simulator did not send {path.name}")
            time.sleep(0.001)

    def via(self, branch):
        return f"SIP/2.0/UDP {self.address[0]}:{self.address[1]};branch={branch};rport"

    def invite(self, call_id, branch, channel):
        """设备主动 INVITE 平台：把通道的流推给平台开的收流端口。"""
        return self.invite_as(DEVICE_ID, call_id, branch, channel)

    def invite_as(self, caller, call_id, branch, channel):
        """同上，但来电方编号可指定：用来冒充一个没在平台登记过的设备。"""
        device = f"{self.address[0]}:{self.address[1]}"
        body = (
            f"v=0\r\no={caller} 0 0 IN IP4 {self.address[0]}\r\ns=Play\r\n"
            f"c=IN IP4 {self.address[0]}\r\nt=0 0\r\nm=video 10000 RTP/AVP 96\r\n"
            f"a=sendonly\r\na=rtpmap:96 PS/90000\r\ny=0100000001\r\n"
        )
        return (
            f"INVITE sip:{channel}@{self.platform[0]}:{self.platform[1]} SIP/2.0\r\n"
            f"Via: {self.via(branch)}\r\n"
            f"From: <sip:{caller}@{device}>;tag=device-{call_id}\r\n"
            f"To: <sip:{channel}@{self.platform[0]}>\r\n"
            f"Call-ID: {call_id}\r\nCSeq: 1 INVITE\r\n"
            f"Contact: <sip:{caller}@{device}>\r\n"
            f"Content-Type: application/SDP\r\nMax-Forwards: 70\r\n"
            f"Content-Length: {len(body.encode())}\r\n\r\n{body}"
        )

    def cancel(self, call_id, branch, channel):
        device = f"{self.address[0]}:{self.address[1]}"
        return (
            f"CANCEL sip:{channel}@{self.platform[0]}:{self.platform[1]} SIP/2.0\r\n"
            f"Via: {self.via(branch)}\r\n"
            f"From: <sip:{DEVICE_ID}@{device}>;tag=device-{call_id}\r\n"
            f"To: <sip:{channel}@{self.platform[0]}>\r\n"
            f"Call-ID: {call_id}\r\nCSeq: 1 CANCEL\r\nMax-Forwards: 70\r\n"
            f"Content-Length: 0\r\n\r\n"
        )

    def bye(self, call_id, channel, platform_tag):
        device = f"{self.address[0]}:{self.address[1]}"
        return (
            f"BYE sip:{DEVICE_ID}@{self.platform[0]}:{self.platform[1]} SIP/2.0\r\n"
            f"Via: {self.via('bye-' + uuid.uuid4().hex[:10])}\r\n"
            f"From: <sip:{DEVICE_ID}@{device}>;tag=device-{call_id}\r\n"
            f"To: <sip:{channel}@{self.platform[0]}>;tag={platform_tag}\r\n"
            f"Call-ID: {call_id}\r\nCSeq: 2 BYE\r\nMax-Forwards: 70\r\n"
            f"Content-Length: 0\r\n\r\n"
        )


def settled():
    time.sleep(SETTLE)


def a_cancel_while_the_invite_is_waiting(device, zlm, secret, channel):
    """第 1、2 段：等应答时的 CANCEL，以及 INVITE / CANCEL 各自的重传。"""
    call_id, branch = "cancel-waiting", "z9hG4bKcancel-waiting"
    invite = device.invite(call_id, branch, channel)
    stream = f"{DEVICE_ID}${channel}"
    assert stream not in listeners(zlm, secret), "precondition gone: a listener is already open"

    device.send("invite", invite)
    # 平台回 100 之后先等 50 毫秒才继续（180、开端口、200 OK）：模拟器最迟 20 毫秒后发出
    # 这个 CANCEL，落在这段等待里。
    time.sleep(0.005)
    device.send("cancel", device.cancel(call_id, branch, channel))
    settled()
    answers = device.responses(call_id)
    assert (answers[0][0], answers[0][1]) == (100, "1 INVITE"), answers
    assert sorted((code, cseq) for code, cseq, _ in answers[1:]) == [
        (200, "1 CANCEL"), (487, "1 INVITE"),
    ], answers
    tag = answers[0][2].partition(";tag=")[2]
    assert tag and f";tag={tag}" in answers[2][2], answers
    assert stream not in listeners(zlm, secret), "the port opened for the cancelled INVITE was kept"
    print(f"CANCEL while the INVITE was waiting: 100 then 200 (CANCEL) then 487 (INVITE, To tag {tag}); "
          f"no listener left for {stream}", flush=True)

    # 487 丢了，设备重传同一条 INVITE：只重发 487，不再开端口，也不回 200。
    before = len(device.responses(call_id))
    device.send("invite-retransmit", invite)
    settled()
    retransmitted = device.responses(call_id)[before:]
    assert [(code, cseq) for code, cseq, _ in retransmitted] == [(487, "1 INVITE")], retransmitted
    assert stream not in listeners(zlm, secret), "the retransmitted INVITE opened a port"
    # 200 丢了，设备重传同一条 CANCEL：只重复 200。
    before = len(device.responses(call_id))
    device.send("cancel-retransmit", device.cancel(call_id, branch, channel))
    settled()
    retransmitted = device.responses(call_id)[before:]
    assert [(code, cseq) for code, cseq, _ in retransmitted] == [(200, "1 CANCEL")], retransmitted
    print("retransmissions: the INVITE got its 487 again and opened no port; "
          "the CANCEL got its 200 again", flush=True)


def a_late_cancel_changes_nothing(device, zlm, secret, channel):
    """第 3 段：INVITE 应答之后的 CANCEL。"""
    call_id, branch = "cancel-late", "z9hG4bKcancel-late"
    stream = f"{DEVICE_ID}${channel}"
    device.send("invite", device.invite(call_id, branch, channel))
    answers = wait_until(
        "the platform to answer the INVITE",
        lambda: next(((code, to) for code, _, to in device.responses(call_id) if code == 200), None),
        10,
    )
    tag = answers[1].partition(";tag=")[2]
    port = wait_until("the platform's listener", lambda: listeners(zlm, secret).get(stream), 10)
    time.sleep(0.5)

    device.send("cancel", device.cancel(call_id, branch, channel))
    settled()
    late = [(code, cseq) for code, cseq, _ in device.responses(call_id) if cseq == "1 CANCEL"]
    assert late == [(481, "1 CANCEL")], late
    assert listeners(zlm, secret).get(stream) == port, "a late CANCEL touched the listener"
    print(f"late CANCEL: 481 only; the dialog and its listener (port {port}) are untouched", flush=True)

    # 对话由 BYE 结束：收流端口随之收回。
    device.send("bye", device.bye(call_id, channel, tag))
    wait_until("the listener to be released by the BYE",
               lambda: stream not in listeners(zlm, secret) or None, 10)
    # 平台先关 ZLM 的收流端口、再回 200 OK（`handle_bye` 的顺序）：端口没了不等于
    # 200 已经到了模拟器手里，所以这里要等，不能紧接着断言。
    answered = wait_until("the platform to answer the BYE",
                          lambda: next(((code, cseq) for code, cseq, _ in device.responses(call_id)
                                        if cseq == "2 BYE" and code == 200), None), 10)
    print(f"BYE afterwards: {answered[0]} OK and the listener is closed", flush=True)


def a_cancel_naming_the_platforms_own_dialog(device, base, token, zlm, secret, channel, bye_path):
    """第 4 段：抄走平台自己发出的那路点播的 Call-ID 与 branch。"""
    result = api(base, f"/api/play/start/{DEVICE_ID}/{channel}", token, timeout=40)
    assert result["code"] == 0, result
    stream = f"{DEVICE_ID}_{channel}"
    assert media_count(base, token, stream) > 0, "live stream is not registered"
    port = listeners(zlm, secret)[stream]
    invite = wait_until("the platform's INVITE to the device", device.platform_invite, 10)
    _, headers = parse(invite)
    call_id = headers["call-id"]
    branch = headers["via"].partition("branch=")[2].split(";")[0]
    assert call_id and branch, headers
    byes = bye_total(bye_path)

    forged = (
        f"CANCEL {invite.splitlines()[0].split(' ', 1)[1].rsplit(' ', 1)[0]} SIP/2.0\r\n"
        f"Via: {headers['via']}\r\nFrom: {headers['from']}\r\nTo: {headers['to']}\r\n"
        f"Call-ID: {call_id}\r\nCSeq: 1 CANCEL\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n"
    )
    device.send("forged-cancel", forged)
    settled()
    time.sleep(1.0)
    answers = [(code, cseq) for code, cseq, _ in device.responses(call_id) if cseq == "1 CANCEL"]
    assert answers == [(481, "1 CANCEL")], answers
    assert listeners(zlm, secret).get(stream) == port, "the forged CANCEL touched the live listener"
    assert media_count(base, token, stream) > 0, "the live stream is gone"
    assert bye_total(bye_path) == byes, "the forged CANCEL ended the live dialog"
    print(f"CANCEL naming the platform's own live dialog ({call_id}): 481 only; "
          f"the stream and its listener (port {port}) carry on", flush=True)

    stopped = api(base, f"/api/play/stop/{DEVICE_ID}/{channel}", token, timeout=40)
    assert stopped["code"] == 0, stopped
    wait_until("the stopped live stream to release its listener",
               lambda: stream not in listeners(zlm, secret) or None, 15)


def a_cancel_for_an_unknown_dialog(device, channel):
    """第 5 段：不认识的对话。"""
    call_id, branch = "cancel-nobody", "z9hG4bKcancel-nobody"
    device.send("cancel", device.cancel(call_id, branch, channel))
    settled()
    answers = [(code, cseq) for code, cseq, _ in device.responses(call_id)]
    assert answers == [(481, "1 CANCEL")], answers
    print("CANCEL for an unknown dialog: 481 only, nothing else sent", flush=True)


def an_invite_from_an_unregistered_caller(device, zlm, secret, channel):
    """第 6 段：没在平台登记过的来电方 INVITE —— 只回 403，ZLM 上不开端口。"""
    stranger = "34020000009999000001"
    call_id, branch = "invite-stranger", "z9hG4bKinvite-stranger"
    before = listeners(zlm, secret)
    device.send("invite-stranger", device.invite_as(stranger, call_id, branch, channel))
    settled()
    time.sleep(1.0)
    answers = [(code, cseq) for code, cseq, _ in device.responses(call_id)]
    assert answers == [(403, "1 INVITE")], answers
    assert listeners(zlm, secret) == before, "a listener was opened for an unregistered caller"
    print(f"INVITE from an unregistered caller ({stranger}): 403 only; "
          f"listeners unchanged ({len(before)} open)", flush=True)


def start_mock(args, root, bye_report, device):
    log_path = root / "mock.log"
    output = log_path.open("wb+")
    process = subprocess.Popen([
        sys.executable, str(MOCK), "--server", f"127.0.0.1:{args.sip_port}",
        "--local-port", str(args.mock_port), "--device-id", DEVICE_ID,
        "--username", DEVICE_ID, "--password", args.sip_password,
        "--channels", "1", "--auto-keepalive", "20", "--auto-bye-secs", "0", "--send-rtp",
        "--rx-journal", str(device.journal), "--sip-command-dir", str(device.commands),
    ], stdout=output, stderr=subprocess.STDOUT,
        env={**os.environ, "SIP_MOCK_BYE_REPORT": str(bye_report)})
    return process, output


def run(args, root):
    host_ip = discover_host_ip(args.host_ip)
    container = "gbserver-cancel-" + uuid.uuid4().hex[:10]
    backend = None
    mock = None
    mock_output = None
    database = None
    args.sip_password = "cancel-local-" + uuid.uuid4().hex[:6]
    try:
        if args.postgres:
            database = "gbserver_cancel_" + uuid.uuid4().hex[:8]
            psql(args, ["-c", f'CREATE DATABASE "{database}"'])
            database_url = f"postgres://postgres:{args.postgres_password}@127.0.0.1:5432/{database}"
        else:
            args.database_path = root / "cancel.db"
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
            "GBSERVER__JT1078__TCP_PORT": "26111",
            "GBSERVER__JT1078__UDP_PORT": "26112",
            "GBSERVER_ZLM_PRIMARY_IP": host_ip,
            "GBSERVER_ZLM_PRIMARY_HTTP_PORT": str(args.zlm_http_port),
            "GBSERVER_ZLM_PRIMARY_HOOK_URL": f"http://host.docker.internal:{args.http_port}/api/zlm/hook",
            "GBSERVER_ZLM_PRIMARY_RTC_EXTERN_IP": host_ip,
        })
        backend, base = start_backend(args, root, env, "server-1.log")
        bye_path = root / "bye.json"
        device = Device(root, (host_ip, args.mock_port), (host_ip, args.sip_port))
        mock, mock_output = start_mock(args, root, bye_path, device)
        token = login(base)
        channel = bring_device_online(base, token, mock, mock_output)

        a_cancel_while_the_invite_is_waiting(device, zlm, secret, channel)
        a_late_cancel_changes_nothing(device, zlm, secret, channel)
        a_cancel_naming_the_platforms_own_dialog(device, base, token, zlm, secret, channel, bye_path)
        a_cancel_for_an_unknown_dialog(device, channel)
        an_invite_from_an_unregistered_caller(device, zlm, secret, channel)
    finally:
        stop(mock)
        if mock_output is not None:
            mock_output.close()
        stop(backend)
        subprocess.run(["docker", "stop", container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if database:
            psql(args, ["-c", f'DROP DATABASE IF EXISTS "{database}" WITH (FORCE)'])
    print("inbound CANCEL: verified", flush=True)


def main():
    parser = argparse.ArgumentParser(description="Verify how the platform answers a CANCEL.")
    parser.add_argument("--binary", type=Path, default=REPO / "target/debug/gbserver")
    parser.add_argument("--host-ip", help="本机 IPv4（设备与 Docker 可达）；缺省自动探测")
    parser.add_argument("--http-port", type=int, default=18197)
    parser.add_argument("--sip-port", type=int, default=25097)
    parser.add_argument("--mock-port", type=int, default=25177)
    parser.add_argument("--zlm-http-port", type=int, default=18198)
    parser.add_argument("--rtp-ports", default="30500-30549")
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
    with tempfile.TemporaryDirectory(prefix="gbserver-cancel-") as temp:
        try:
            run(args, Path(temp))
        except Exception:
            for log in sorted(Path(temp).glob("*.log")):
                print(f"--- {log.name} (last lines) ---")
                print("\n".join(log.read_text(errors="replace").splitlines()[-25:]))
            raise


if __name__ == "__main__":
    main()
