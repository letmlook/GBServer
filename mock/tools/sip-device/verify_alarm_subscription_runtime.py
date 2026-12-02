#!/usr/bin/env python3
"""Verify on an isolated backend that an alarm subscription is renewed and survives a restart.

报警订阅此前是一次性的：`/api/device/query/subscribe/alarm` 只发一条 SUBSCRIBE、不落库，
进程重启后没有人再订阅，到期之后报警就收不到了。现在订阅周期记在设备上
（`gb_device.subscribe_cycle_for_alarm`），续订循环到期自动续订，重启后重新订阅，
`expires=0` 是退订。这里用隔离后端 + SIP 模拟器核对四件事：

  1. 订阅 60 秒：模拟器收到 `Event: Alarm Expires: 60`，库里记下周期 60；
  2. 一个周期内收到续订，续订的 Expires 仍是**配置的周期**（60），不是「剩余秒数」；
  3. 后端被 `kill -9`、设备也一起掉线；平台先空转 40 秒（至少一整轮续订循环，设备
     不在线时不该留下一条「登记了却没订阅」的会话），设备回来后 45 秒内平台自动重新订阅；
  4. `expires=0` 退订：模拟器收到 `Expires: 0`，库里周期清零，之后不再有 SUBSCRIBE。

固定端口必须空闲；`target/debug/gbserver` 需要事先构建。不碰 ZLM（媒体节点指向一个
空闲端口），数据库是临时 SQLite，Redis 用 15 号库。

用法（仓库根目录）：
    python3 mock/tools/sip-device/verify_alarm_subscription_runtime.py
"""

import argparse
import os
import re
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_playback_restart_runtime import (  # noqa: E402
    DEVICE_ID, MOCK, REPO, api, bring_device_online, login, mock_log, start_backend, stop,
    wait_until,
)

CYCLE = 60
# 续订在「周期只剩 1/3」时发生（60 秒的周期按剩 30 秒算），循环 30 秒一轮：
# 第一条续订落在 30 … 60 秒之后
RENEWAL_WINDOW = 75
# 重启后平台先空转这么久（至少一整轮 30 秒的续订循环）再让设备回来
OFFLINE_AFTER_RESTART = 40
# 退订之后观察这么久，确认不再有 SUBSCRIBE（跨过两个循环周期）
SILENCE_WINDOW = 70
SUBSCRIBE_LINE = re.compile(r"SUBSCRIBE 收到: Event=(\S+) Expires=(\S*)")


def subscribes(text):
    """模拟器收到的 SUBSCRIBE，按到达顺序：[(Event, Expires)]。"""
    return SUBSCRIBE_LINE.findall(text)


def stored_cycle(database, device_id):
    with sqlite3.connect(database) as db:
        return db.execute(
            "select subscribe_cycle_for_alarm from gb_device where device_id = ?", (device_id,)
        ).fetchone()


def run(args, root):
    database = root / "alarm.db"
    sip_password = "alarm-local-" + str(os.getpid())
    (root / "config").mkdir()
    (root / "config/application.toml").write_text((REPO / "config/application.toml").read_text())
    (root / "database").symlink_to(REPO / "database", target_is_directory=True)
    env = os.environ.copy()
    env.update({
        "NO_PROXY": "localhost,127.0.0.1,::1",
        "no_proxy": "localhost,127.0.0.1,::1",
        "GBSERVER__DATABASE__URL": "sqlite://" + str(database) + "?mode=rwc",
        "GBSERVER__REDIS__URL": "redis://127.0.0.1:6379/15",
        "GBSERVER__SERVER__PORT": str(args.http_port),
        "GBSERVER__SIP__PORT": str(args.sip_port),
        "GBSERVER__SIP__TCP_PORT": str(args.sip_port + 1),
        "GBSERVER__SIP__IP": "127.0.0.1",
        "GBSERVER__SIP__BIND_IP": "0.0.0.0",
        "GBSERVER__SIP__PASSWORD": sip_password,
        "GBSERVER__JT1078__TCP_PORT": str(args.jt1078_tcp_port),
        "GBSERVER__JT1078__UDP_PORT": str(args.jt1078_udp_port),
        # 媒体节点指向一个没人监听的端口：不碰已有的 ZLM
        "GBSERVER_ZLM_PRIMARY_IP": "127.0.0.1",
        "GBSERVER_ZLM_PRIMARY_HTTP_PORT": str(args.unused_port),
        "GBSERVER_ZLM_PRIMARY_HOOK_URL": f"http://127.0.0.1:{args.http_port}/api/zlm/hook",
        "GBSERVER_ZLM_PRIMARY_RTC_EXTERN_IP": "127.0.0.1",
    })

    backend = None
    mocks = []
    try:
        def start_mock(name):
            output = (root / f"{name}.log").open("wb+")
            process = subprocess.Popen([
                sys.executable, str(MOCK), "--server", f"127.0.0.1:{args.sip_port}",
                "--local-port", str(args.mock_port), "--device-id", DEVICE_ID,
                "--username", DEVICE_ID, "--password", sip_password,
                "--channels", "1", "--auto-keepalive", "20", "--auto-bye-secs", "0",
            ], stdout=output, stderr=subprocess.STDOUT)
            mocks.append((process, output))
            return process, output

        backend, base = start_backend(args, root, env, "server-1.log")
        mock, mock_output = start_mock("mock-1")
        token = login(base)
        bring_device_online(base, token, mock, mock_output)
        before = subscribes(mock_log(mock_output))
        assert all(event != "Alarm" for event, _ in before), before

        # 1. 订阅 60 秒
        query = urllib.parse.urlencode({"id": DEVICE_ID, "expires": CYCLE})
        result = api(base, "/api/device/query/subscribe/alarm?" + query, token)
        assert result["code"] == 0, result
        assert result["data"]["subscribeCycleForAlarm"] == CYCLE, result
        assert result["data"]["persisted"] is True, result
        first_seen = wait_until("the first Alarm SUBSCRIBE",
                                lambda: len(subscribes(mock_log(mock_output))) > len(before), 10)
        assert subscribes(mock_log(mock_output))[len(before)] == ("Alarm", str(CYCLE))
        assert stored_cycle(database, DEVICE_ID) == (CYCLE,), stored_cycle(database, DEVICE_ID)
        print(f"1. subscribed: Alarm Expires={CYCLE} stored in gb_device", flush=True)

        # 2. 续订：Expires 仍是配置的周期
        def renewed():
            return len(subscribes(mock_log(mock_output))) >= len(before) + 2
        wait_until("the Alarm renewal", renewed, RENEWAL_WINDOW)
        renewals = subscribes(mock_log(mock_output))[len(before) + 1:]
        assert all(event == "Alarm" and expires == str(CYCLE) for event, expires in renewals), renewals
        print(f"2. renewed within {RENEWAL_WINDOW}s with Expires={CYCLE} "
              f"(the configured cycle, not the remaining seconds)", flush=True)

        # 3. kill -9，设备也一起掉线；平台空转一整轮续订循环之后设备才回来
        os.kill(backend.pid, signal.SIGKILL)
        backend.wait(timeout=5)
        backend = None
        stop(mock)
        backend, base = start_backend(args, root, env, "server-2.log")
        time.sleep(OFFLINE_AFTER_RESTART)
        mock, mock_output = start_mock("mock-2")
        token = login(base)
        bring_device_online(base, token, mock, mock_output)
        # 不断言「刚上线时还没有 SUBSCRIBE」：续订循环 30 秒一轮，上线与断言之间
        # 本来就可能赶上一次 tick。
        wait_until("the Alarm SUBSCRIBE restored once the device is back",
                   lambda: subscribes(mock_log(mock_output)), 45)
        restored = subscribes(mock_log(mock_output))
        assert all(event == "Alarm" and expires == str(CYCLE) for event, expires in restored), restored
        print(f"3. after kill -9 the platform ran {OFFLINE_AFTER_RESTART}s without the device; "
              f"once it was back the platform re-subscribed (Alarm Expires={CYCLE}) within 45s", flush=True)

        # 4. 退订。先记下当前条数再发请求：退订那条 SUBSCRIBE 到得很快，
        #    等接口返回后再数就会把它自己数进去。
        count_before_removal = len(subscribes(mock_log(mock_output)))
        query = urllib.parse.urlencode({"id": DEVICE_ID, "expires": 0})
        result = api(base, "/api/device/query/subscribe/alarm?" + query, token)
        assert result["code"] == 0, result
        assert result["data"]["message"] == "Alarm subscription removed", result
        wait_until("the unsubscribe (Expires: 0)",
                   lambda: len(subscribes(mock_log(mock_output))) > count_before_removal, 10)
        assert subscribes(mock_log(mock_output))[count_before_removal] == ("Alarm", "0")
        assert stored_cycle(database, DEVICE_ID) == (0,), stored_cycle(database, DEVICE_ID)
        settled = len(subscribes(mock_log(mock_output)))
        time.sleep(SILENCE_WINDOW)
        after = subscribes(mock_log(mock_output))[settled:]
        assert not after, f"still subscribing after the unsubscribe: {after}"
        print(f"4. unsubscribed with Expires: 0, stored cycle cleared, "
              f"no SUBSCRIBE for {SILENCE_WINDOW}s", flush=True)
        print("alarm subscription runtime verification passed", flush=True)
    finally:
        for process, output in mocks:
            stop(process)
            output.close()
        if backend is not None:
            stop(backend)


def main():
    parser = argparse.ArgumentParser(
        description="Renew, restart-restore and unsubscribe an alarm subscription.")
    parser.add_argument("--binary", type=Path, default=REPO / "target/debug/gbserver")
    parser.add_argument("--http-port", type=int, default=18196)
    parser.add_argument("--sip-port", type=int, default=25195)
    parser.add_argument("--mock-port", type=int, default=25197)
    parser.add_argument("--jt1078-tcp-port", type=int, default=26125)
    parser.add_argument("--jt1078-udp-port", type=int, default=26126)
    parser.add_argument("--unused-port", type=int, default=18499,
                        help="一个没人监听的端口，媒体节点指向它（不碰已有的 ZLM）")
    args = parser.parse_args()
    if not args.binary.is_file():
        parser.error(f"backend binary not found: {args.binary}")
    with tempfile.TemporaryDirectory(prefix="gbserver-alarm-subscribe-") as temp:
        try:
            run(args, Path(temp))
        except Exception:
            for log in sorted(Path(temp).glob("*.log")):
                print(f"--- {log.name} (last lines) ---")
                print("\n".join(log.read_text(errors="replace").splitlines()[-25:]))
            raise


if __name__ == "__main__":
    main()
