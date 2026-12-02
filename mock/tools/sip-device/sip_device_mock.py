#!/usr/bin/env python3
"""
SIP GB28181 设备模拟器

独立可运行的 Python 进程，模拟 GB/T 28181 国标设备（NVR / IPC / 平台下级）。
无第三方依赖（仅 Python 标准库）。

支持的能力：
  - REGISTER / 401 Digest 鉴权 / 200 OK
  - 周期性 Keepalive (MESSAGE / Notify)
  - 取消注册（Expires: 0）
  - 响应 SUBSCRIBE/MESSAGE Catalog 查询（多包聚合）
  - 响应 DeviceInfo / DeviceStatus 查询
  - 响应 INVITE 实时/回放/对讲 → 200 OK + SDP + ACK + BYE
  - 响应 MANSRTSP PTZ 控制命令

启动示例：
  python3 sip_device_mock.py \
    --server 127.0.0.1:5060 \
    --device-id 34020000001320000001 \
    --username admin \
    --password admin123 \
    --channels 32 \
    --auto-register \
    --auto-keepalive 30

详细文档见 mock/TEST_PLAN.md §5.1
"""

from __future__ import annotations

import argparse
import asyncio
import pathlib
import hashlib
import json
import logging
import os
import random
import re
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
import uuid
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from typing import Optional

# ---------------- 常量 ----------------

DEFAULT_PORT = 15060  # 默认本地监听端口（避开 5060，方便与真实设备同机调试）
DEFAULT_KEEPALIVE = 30
DEFAULT_CHANNELS = 4
SIP_VERSION = "SIP/2.0"
USER_AGENT = "GBServer-MockDevice/1.0"

# ---------------- 日志 ----------------

logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
)
log = logging.getLogger("sip-device-mock")


# ---------------- 配置 ----------------

@dataclass
class DeviceConfig:
    """模拟设备配置"""
    device_id: str = "34020000001320000001"
    device_name: str = "MockCamera-01"
    manufacturer: str = "MockVendor"
    model: str = "MOCK-IPC-100"
    firmware: str = "1.0.0-mock"
    channel_count: int = DEFAULT_CHANNELS
    username: str = "admin"
    password: str = "admin123"
    realm: str = "3402000000"
    expires_secs: int = 3600
    # 语音对讲时设备侧收发音频的 RTP 端口（200 OK 的 m=audio 里上报）
    talk_port: int = 10002
    # 实时/回放/下载时设备**主动发送 PS** 的本地 UDP 端口
    # （200 OK 的 `m=video <port>` 上报；--send-rtp 启动的 ffmpeg 也从这里出）。
    # 必须从平台可达——容器/通配地址场景下推荐显式指定局域网 IP+此端口。
    video_send_port: int = 10000
    # 收到 INVITE 后自动挂断的秒数（0 = 不自动挂断）。
    # 用于模拟"设备主动结束会话"；测试平台侧 BYE 时应设为 0。
    auto_bye_secs: int = 3
    # 目录应答里声明的总包数（0 = 按实际分页数）。
    # 设成比实际发包数更大的值，可验证平台侧"分页不完整"的超时收尾。
    catalog_sum_num_override: int = 0
    # 「预置位查询」应答里返回的预置位个数（0 = 一个都没有）。真实设备按国标
    # 回 PresetQuery 应答，带 SumNum 与若干 PresetsInfo。
    preset_count: int = 2
    # PresetQuery 应答延迟（毫秒），用于验证平台的等待预算
    preset_query_delay_ms: int = 0
    # 收到 PLAY INVITE 后是否**真的推 RTP/PS**到平台宣告的收流端口。
    # 关掉时只做信令，平台会一直等媒体（用于单独验证信令链路的场景）。
    send_rtp: bool = False
    # 这个文件出现时停止发 RTP，对话与注册都保持不变 —— 设备侧断流（摄像头或编码器
    # 出故障）就是这个样子。None = 一直推。
    rtp_stop_file: Optional[str] = None
    # 收到 BYE 后继续推流（照常回 200 OK）：模拟不认 BYE 的设备。平台没能关掉收流端口时，
    # 这个端口会被它一直占着。
    keep_rtp_after_bye: bool = False
    # 把收到的每条 SIP 报文追加到这个文件（每条以 `<<< 毫秒` 起头）：运行脚本据此核对平台回了什么。
    # None = 不记。
    rx_journal: Optional[str] = None
    # 这个目录里出现的 `*.sip` 文件按文件名顺序原样发给平台，发完改名 `.sent`：运行脚本借此
    # 编排设备侧的信令（比如设备主动 INVITE 平台，再 CANCEL 它）。None = 不开。
    sip_command_dir: Optional[str] = None
    # 非 200 时直接拒绝 INVITE，不建立会话或发送媒体。
    invite_status: int = 200
    # 每路流的 RTP 负载类型（GB28181 常用 96 = PS）
    rtp_payload_type: int = 96
    # 应答「移动位置查询」时上报的经纬度（/api/position/realtime 用它验证解析与落库）
    mock_longitude: float = 120.123456
    mock_latitude: float = 30.654321


@dataclass
class DeviceState:
    """模拟设备运行时状态"""
    registered: bool = False
    keepalive_count: int = 0
    catalog_sn: int = 0
    cseq: int = 0
    invite_count: int = 0
    last_keepalive_ts: float = 0.0

    def next_cseq(self) -> int:
        self.cseq += 1
        return self.cseq


# ---------------- 工具函数 ----------------

def realm_from_device_id(device_id: str) -> str:
    """从 20 位设备 ID 中提取域（中间 8 位）"""
    if len(device_id) >= 18:
        return device_id[0:10]
    return "3402000000"


def make_branch() -> str:
    return f"z9hG4bK{uuid.uuid4().hex[:16]}"


def make_call_id(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:12]}"


def compute_digest_response(
    username: str,
    realm: str,
    password: str,
    method: str,
    uri: str,
    nonce: str,
    qop: Optional[str] = None,
    nc: Optional[str] = None,
    cnonce: Optional[str] = None,
) -> str:
    """
    计算 Digest 鉴权 response（RFC 2617）
    HA1 = MD5(username:realm:password)
    HA2 = MD5(method:uri)
    response = MD5(HA1:nonce:nc:cnonce:qop:HA2)  # 有 qop
    或
    response = MD5(HA1:nonce:HA2)                # 无 qop
    """
    ha1 = hashlib.md5(f"{username}:{realm}:{password}".encode()).hexdigest()
    ha2 = hashlib.md5(f"{method}:{uri}".encode()).hexdigest()
    if qop:
        if not nc:
            nc = "00000001"
        if not cnonce:
            cnonce = uuid.uuid4().hex[:8]
        secret = f"{ha1}:{nonce}:{nc}:{cnonce}:{qop}:{ha2}"
    else:
        secret = f"{ha1}:{nonce}:{ha2}"
    return hashlib.md5(secret.encode()).hexdigest()


def parse_authorization(auth_header: str) -> dict:
    """简单解析 Authorization: Digest ... 头部"""
    result = {}
    auth_header = auth_header.strip()
    if auth_header.startswith("Digest "):
        auth_header = auth_header[7:]
    # 用 ; 分隔键值对
    parts = []
    buf = ""
    in_quote = False
    for ch in auth_header:
        if ch == '"':
            in_quote = not in_quote
            buf += ch
        elif ch == ',' and not in_quote:
            parts.append(buf.strip())
            buf = ""
        else:
            buf += ch
    if buf.strip():
        parts.append(buf.strip())
    for part in parts:
        if "=" not in part:
            continue
        k, _, v = part.partition("=")
        v = v.strip()
        if v.startswith('"') and v.endswith('"'):
            v = v[1:-1]
        result[k.strip()] = v
    return result


# 收到的 BYE 的对话校验结果。
#
# 真实国标设备会校验 BYE 是否属于既有对话：
#   * From 的 tag 必须等于 INVITE 的 From tag；
#   * To 必须带 200 OK 里给出的对端 tag；
#   * CSeq 必须严格大于 INVITE 的 CSeq。
# 三条任一不满足，设备回 `481 Call/Transaction Does Not Exist` 并**继续推流**。
#
# 这里把校验结果落盘，任何"停止播放/无人观看自动关流"的验证都能据此证明
# BYE 是真的有效，而不是"发出去了就算成功"。
BYE_REPORT = {"total": 0, "valid": 0, "invalid": 0, "late": 0, "failures": []}


def _report_bye(
    call_id: str,
    errors: list,
    cseq: int,
    invite_cseq: Optional[int],
    late: bool = False,
) -> None:
    BYE_REPORT["total"] += 1
    if errors and late:
        # 设备自己已经主动挂断（mock 的 auto-bye 模拟），平台随后再发 BYE
        # 拿到 481 是正常现象，不算平台缺陷。
        BYE_REPORT["late"] += 1
        log.info("BYE 落在设备主动挂断之后（预期内）call_id=%s", call_id)
        return
    if errors:
        BYE_REPORT["invalid"] += 1
        BYE_REPORT["failures"].append({
            "call_id": call_id, "errors": errors,
            "bye_cseq": cseq, "invite_cseq": invite_cseq,
        })
        log.warning(
            "BYE 对话校验失败 call_id=%s errors=%s (BYE CSeq=%s, INVITE CSeq=%s)",
            call_id, errors, cseq, invite_cseq,
        )
    else:
        BYE_REPORT["valid"] += 1
        log.info("BYE 对话校验通过 call_id=%s", call_id)
    path = os.environ.get("SIP_MOCK_BYE_REPORT")
    if path:
        try:
            with open(path, "w", encoding="utf-8") as fh:
                json.dump(BYE_REPORT, fh, ensure_ascii=False, indent=2)
        except OSError as e:  # pragma: no cover
            log.warning("写 BYE 报告失败: %s", e)


class MalformedCSeq(ValueError):
    """`CSeq` 头不符合 RFC 3261 §20.16 的 `<digits> <method>` 文法。"""


def parse_cseq(msg: str) -> int:
    """解析 `CSeq` 序号。

    **解析失败必须报错，不能兜底成 1。** 此前这里 `except: return 1`，
    于是平台发出的非法 `CSeq: BYE 2`（序号与方法顺序颠倒）被静默当成
    `CSeq=1`，与 INVITE 的 1 相等，只表现为"序号没递增"这种歧义信息 ——
    真正的原因（头本身非法）完全看不到。
    """
    for line in msg.splitlines():
        if line.lower().startswith("cseq:"):
            raw = line.split(":", 1)[1].strip()
            parts = raw.split()
            if len(parts) < 2 or not parts[0].isdigit():
                raise MalformedCSeq(f"CSeq 头非法: {raw!r}（应为 '<序号> <方法>'）")
            return int(parts[0])
    raise MalformedCSeq("缺少 CSeq 头")


# ---------------- 消息构建 ----------------

def build_register(
    cfg: DeviceConfig,
    local_addr: tuple,
    server_addr: tuple,
    cseq: int,
    expires: int,
    authorization_header: Optional[str] = None,
) -> bytes:
    """构造 REGISTER 请求"""
    realm = realm_from_device_id(cfg.device_id)
    branch = make_branch()
    call_id = make_call_id("sim-reg")
    auth_hdr = authorization_header or ""

    msg = (
        f"REGISTER sip:{realm}@{server_addr[0]}:{server_addr[1]} {SIP_VERSION}\r\n"
        f"Via: {SIP_VERSION}/UDP {local_addr[0]}:{local_addr[1]};rport;branch={branch}\r\n"
        f"From: <sip:{cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
        f"To: <sip:{cfg.device_id}@{realm}>\r\n"
        f"Call-ID: {call_id}\r\n"
        f"CSeq: {cseq} REGISTER\r\n"
        f"Contact: <sip:{cfg.device_id}@{local_addr[0]}:{local_addr[1]}>\r\n"
        f"Expires: {expires}\r\n"
        f"Max-Forwards: 70\r\n"
        f"User-Agent: {USER_AGENT}\r\n"
        f"Content-Length: 0\r\n"
    )
    if auth_hdr:
        msg += f"Authorization: {auth_hdr}\r\n"
    msg += "\r\n"
    return msg.encode()


def build_keepalive(cfg: DeviceConfig, local_addr: tuple, server_addr: tuple, cseq: int) -> bytes:
    """构造 Keepalive（MESSAGE / Notify）"""
    realm = realm_from_device_id(cfg.device_id)
    sn = f"{cseq:010d}"
    body = (
        '<?xml version="1.0" encoding="UTF-8"?>\r\n'
        '<Notify>\r\n'
        '<CmdType>Keepalive</CmdType>\r\n'
        f'<SN>{sn}</SN>\r\n'
        f'<DeviceID>{cfg.device_id}</DeviceID>\r\n'
        '<Status>OK</Status>\r\n'
        '</Notify>\r\n'
    )
    branch = make_branch()
    call_id = make_call_id("sim-ka")
    msg = (
        f"MESSAGE sip:{realm}@{server_addr[0]}:{server_addr[1]} {SIP_VERSION}\r\n"
        f"Via: {SIP_VERSION}/UDP {local_addr[0]}:{local_addr[1]};rport;branch={branch}\r\n"
        f"From: <sip:{cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
        f"To: <sip:{realm}@{realm}>\r\n"
        f"Call-ID: {call_id}\r\n"
        f"CSeq: {cseq} MESSAGE\r\n"
        f"Content-Type: Application/MANSCDP+XML\r\n"
        f"Max-Forwards: 70\r\n"
        f"User-Agent: {USER_AGENT}\r\n"
        f"Content-Length: {len(body.encode())}\r\n"
        f"\r\n"
        f"{body}"
    )
    return msg.encode()


def build_alarm_notify(
    cfg: DeviceConfig,
    local_addr: tuple,
    server_addr: tuple,
    cseq: int,
    alarm_type: str = "1",
    alarm_priority: str = "1",
    channel_id: Optional[str] = None,
) -> bytes:
    """构造报警通知（MESSAGE / Notify，GB/T 28181 A.2.6）。

    平台侧应把 Alarm 通知落库并在 /api/alarm/list 可见；
    `--auto-alarm-secs N` 用它周期性造数据，让告警页有真实的端到端数据可测。
    """
    realm = realm_from_device_id(cfg.device_id)
    sn = f"{cseq:010d}"
    channel = channel_id or cfg.device_id
    now = time.strftime("%Y-%m-%d %H:%M:%S")
    body = (
        '<?xml version="1.0" encoding="UTF-8"?>\r\n'
        '<Notify>\r\n'
        '<CmdType>Alarm</CmdType>\r\n'
        f'<SN>{sn}</SN>\r\n'
        f'<DeviceID>{channel}</DeviceID>\r\n'
        f'<AlarmPriority>{alarm_priority}</AlarmPriority>\r\n'
        f'<AlarmMethod>1</AlarmMethod>\r\n'
        f'<AlarmTime>{now}</AlarmTime>\r\n'
        f'<AlarmDescription>mock 报警 {alarm_type}</AlarmDescription>\r\n'
        '<Longitude>116.397128</Longitude>\r\n'
        '<Latitude>39.916527</Latitude>\r\n'
        f'<AlarmType>{alarm_type}</AlarmType>\r\n'
        '</Notify>\r\n'
    )
    branch = make_branch()
    call_id = make_call_id("sim-alarm")
    msg = (
        f"MESSAGE sip:{realm}@{server_addr[0]}:{server_addr[1]} {SIP_VERSION}\r\n"
        f"Via: {SIP_VERSION}/UDP {local_addr[0]}:{local_addr[1]};rport;branch={branch}\r\n"
        f"From: <sip:{cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
        f"To: <sip:{realm}@{realm}>\r\n"
        f"Call-ID: {call_id}\r\n"
        f"CSeq: {cseq} MESSAGE\r\n"
        "Content-Type: Application/MANSCDP+XML\r\n"
        "Max-Forwards: 70\r\n"
        f"User-Agent: {USER_AGENT}\r\n"
        f"Content-Length: {len(body.encode())}\r\n"
        "\r\n"
        f"{body}"
    )
    return msg.encode()


def build_catalog_response(
    cfg: DeviceConfig,
    local_addr: tuple,
    server_addr: tuple,
    cseq: int,
    sn: str,
    sum_num: int,
    chunk: list,
) -> bytes:
    """构造 Catalog 响应（单包；多包逻辑在外层循环）"""
    realm = realm_from_device_id(cfg.device_id)
    items_xml = ""
    for ch in chunk:
        i = ch + 1
        channel_id = f"{cfg.device_id[:-4]}{i:04d}" if len(cfg.device_id) >= 20 else f"{cfg.device_id}{i:02d}"
        items_xml += (
            f'<Item>\r\n'
            f'<DeviceID>{channel_id}</DeviceID>\r\n'
            f'<Name>{cfg.device_name}-通道{i}</Name>\r\n'
            f'<Manufacturer>{cfg.manufacturer}</Manufacturer>\r\n'
            f'<Model>{cfg.model}</Model>\r\n'
            f'<Owner>Admin</Owner>\r\n'
            f'<CivilCode>{realm[:6]}</CivilCode>\r\n'
            f'<Address>Mock-Addr-{i}</Address>\r\n'
            f'<Parental>0</Parental>\r\n'
            f'<ParentID>{cfg.device_id}</ParentID>\r\n'
            f'<SafetyWay>0</SafetyWay>\r\n'
            f'<RegisterWay>1</RegisterWay>\r\n'
            f'<CertNum>CERT{i:06d}</CertNum>\r\n'
            f'<Certifiable>0</Certifiable>\r\n'
            f'<ErrCode>0</ErrCode>\r\n'
            f'<PTZType>2</PTZType>\r\n'
            f'<Status>ON</Status>\r\n'
            f'<Longitude>116.397128</Longitude>\r\n'
            f'<Latitude>39.916527</Latitude>\r\n'
            f'</Item>\r\n'
        )
    body = (
        '<?xml version="1.0" encoding="UTF-8"?>\r\n'
        '<Response>\r\n'
        '<CmdType>Catalog</CmdType>\r\n'
        f'<SN>{sn}</SN>\r\n'
        f'<DeviceID>{cfg.device_id}</DeviceID>\r\n'
        f'<SumNum>{sum_num}</SumNum>\r\n'
        f'<Num>{len(chunk)}</Num>\r\n'
        f'<DeviceList Name="Catalog" Num="{len(chunk)}">\r\n'
        f'{items_xml}'
        '</DeviceList>\r\n'
        '</Response>\r\n'
    )
    branch = make_branch()
    call_id = make_call_id("sim-cat")
    msg = (
        f"MESSAGE sip:{realm}@{server_addr[0]}:{server_addr[1]} {SIP_VERSION}\r\n"
        f"Via: {SIP_VERSION}/UDP {local_addr[0]}:{local_addr[1]};rport;branch={branch}\r\n"
        f"From: <sip:{cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
        f"To: <sip:{realm}@{realm}>\r\n"
        f"Call-ID: {call_id}\r\n"
        f"CSeq: {cseq} MESSAGE\r\n"
        f"Content-Type: Application/MANSCDP+XML\r\n"
        f"Max-Forwards: 70\r\n"
        f"User-Agent: {USER_AGENT}\r\n"
        f"Content-Length: {len(body.encode())}\r\n"
        f"\r\n"
        f"{body}"
    )
    return msg.encode()


def build_device_info_response(cfg: DeviceConfig, local_addr: tuple, server_addr: tuple, cseq: int, sn: str, call_id: str) -> bytes:
    """构造 DeviceInfo 响应"""
    realm = realm_from_device_id(cfg.device_id)
    body = (
        '<?xml version="1.0" encoding="UTF-8"?>\r\n'
        '<Response>\r\n'
        '<CmdType>DeviceInfo</CmdType>\r\n'
        f'<SN>{sn}</SN>\r\n'
        f'<DeviceID>{cfg.device_id}</DeviceID>\r\n'
        f'<DeviceName>{cfg.device_name}</DeviceName>\r\n'
        f'<Manufacturer>{cfg.manufacturer}</Manufacturer>\r\n'
        f'<Model>{cfg.model}</Model>\r\n'
        f'<FirmwareVersion>{cfg.firmware}</FirmwareVersion>\r\n'
        f'<Channel>{cfg.channel_count}</Channel>\r\n'
        '</Response>\r\n'
    )
    branch = make_branch()
    msg = (
        f"MESSAGE sip:{realm}@{server_addr[0]}:{server_addr[1]} {SIP_VERSION}\r\n"
        f"Via: {SIP_VERSION}/UDP {local_addr[0]}:{local_addr[1]};rport;branch={branch}\r\n"
        f"From: <sip:{cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
        f"To: <sip:{realm}@{realm}>\r\n"
        f"Call-ID: {call_id}\r\n"
        f"CSeq: {cseq} MESSAGE\r\n"
        f"Content-Type: Application/MANSCDP+XML\r\n"
        f"Max-Forwards: 70\r\n"
        f"User-Agent: {USER_AGENT}\r\n"
        f"Content-Length: {len(body.encode())}\r\n"
        f"\r\n"
        f"{body}"
        f"\r\n"
        f"{body}"
    )
    return msg.encode()


def build_device_control_response(
    cfg: DeviceConfig, local_addr: tuple, server_addr: tuple,
    cseq: int, sn: str, call_id: str, target_id: str, result: str,
    cmd_type: str = "DeviceControl",
) -> bytes:
    """设备层执行回执；独立于收到 MESSAGE 时的 SIP 200 OK。"""
    if result not in ('OK', 'ERROR') or cmd_type not in ('DeviceControl', 'DeviceConfig'):
        raise ValueError('unsupported DeviceControl result')
    realm = realm_from_device_id(cfg.device_id)
    body = (
        '<?xml version="1.0" encoding="UTF-8"?>\r\n'
        '<Response>\r\n'
        f'<CmdType>{cmd_type}</CmdType>\r\n'
        f'<SN>{sn}</SN>\r\n'
        f'<DeviceID>{target_id}</DeviceID>\r\n'
        f'<Result>{result}</Result>\r\n'
        '</Response>\r\n'
    ).encode()
    message = (
        f'MESSAGE sip:{realm}@{server_addr[0]}:{server_addr[1]} {SIP_VERSION}\r\n'
        f'Via: {SIP_VERSION}/UDP {local_addr[0]}:{local_addr[1]};rport;branch={make_branch()}\r\n'
        f'From: <sip:{cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n'
        f'To: <sip:{realm}@{realm}>\r\n'
        f'Call-ID: {call_id}\r\n'
        f'CSeq: {cseq} MESSAGE\r\n'
        'Content-Type: Application/MANSCDP+XML\r\n'
        f'Content-Length: {len(body)}\r\n'
        '\r\n'
    ).encode()
    return message + body


def build_invite_ok(
    cfg: DeviceConfig,
    local_addr: tuple,
    server_addr: tuple,
    invite_cseq: int,
    call_id: str,
    branch: str,
    from_tag: str,
    to_tag: str,
    ssrc: str,
    request_body: Optional[str] = None,
    talk_port: int = 10002,
    advertised_ip: Optional[str] = None,
    video_send_port: int = 10000,
) -> bytes:
    """构造 INVITE 200 OK + SDP

    按请求 SDP 里的业务类型回应：
      * `s=Talk` / `m=audio`  → 回 `m=audio`（PCMA）+ `a=sendrecv`
        —— 语音对讲时设备要在自己的端口上**收发**音频，平台据此把
        麦克风音频发到 `c=IN IP4 <device>` + `m=audio <port>`。
      * 其它（实时/回放/下载）→ 回 `m=video`（PS）+ `a=sendonly`
        —— 设备是媒体**发送方**，`c=` 是平台的收流地址，`m=` 是设备
        本地发送端口；SSRC 回显请求里的 y= 以便平台校验 RTP 包。

    关键 bug 修复：此前 `c=IN IP4 {local_addr[0]}` 在绑定通配地址时会
    写 `0.0.0.0`，平台就把收流指向一个无路由地址；`a=recvonly` 把方向
    写反，导致即使 `--send-rtp` 起了 FFmpeg，平台也不知道往哪儿收。
    """
    realm = realm_from_device_id(cfg.device_id)
    req = request_body or ""
    is_talk = ("s=Talk" in req) or ("m=audio" in req)
    # `local_addr[0]` 在绑定 0.0.0.0 时是 "0.0.0.0"——必须用真实出口 IP。
    src_ip = advertised_ip or local_addr[0]
    if is_talk:
        sdp = (
            f"v=0\r\n"
            f"o={cfg.device_id} 0 0 IN IP4 {src_ip}\r\n"
            f"s=Talk\r\n"
            f"c=IN IP4 {src_ip}\r\n"
            f"t=0 0\r\n"
            f"m=audio {talk_port} RTP/AVP 8 0 101\r\n"
            f"a=rtpmap:8 PCMA/8000\r\n"
            f"a=rtpmap:0 PCMU/8000\r\n"
            f"a=rtpmap:101 telephone-event/8000\r\n"
            f"a=sendrecv\r\n"
            f"y={ssrc}\r\n"
        )
    else:
        sdp = (
            f"v=0\r\n"
            f"o={cfg.device_id} 0 0 IN IP4 {src_ip}\r\n"
            f"s=Play\r\n"
            f"c=IN IP4 {src_ip}\r\n"
            f"t=0 0\r\n"
            f"m=video {video_send_port} RTP/AVP 96 97 98\r\n"
            f"a=sendonly\r\n"
            f"a=rtpmap:96 PS/90000\r\n"
            f"a=rtpmap:97 MPEG4/90000\r\n"
            f"a=rtpmap:98 H264/90000\r\n"
            f"y={ssrc}\r\n"
        )
    msg = (
        f"{SIP_VERSION} 200 OK\r\n"
        f"Via: {SIP_VERSION}/UDP {server_addr[0]}:{server_addr[1]};rport;branch={branch}\r\n"
        f"From: <sip:{cfg.device_id}@{realm}>;tag={from_tag}\r\n"
        f"To: <sip:{realm}@{realm}>;tag={to_tag}\r\n"
        f"Call-ID: {call_id}\r\n"
        f"CSeq: {invite_cseq} INVITE\r\n"
        f"Contact: <sip:{cfg.device_id}@{local_addr[0]}:{local_addr[1]}>\r\n"
        f"Content-Type: application/sdp\r\n"
        f"User-Agent: {USER_AGENT}\r\n"
        f"Content-Length: {len(sdp.encode())}\r\n"
        f"\r\n"
        f"{sdp}"
    )
    return msg.encode()


def build_bye(cfg: DeviceConfig, local_addr: tuple, server_addr: tuple, cseq: int, call_id: str, branch: str, from_tag: str, to_tag: str) -> bytes:
    """构造 BYE"""
    realm = realm_from_device_id(cfg.device_id)
    msg = (
        f"BYE sip:{realm}@{server_addr[0]}:{server_addr[1]} {SIP_VERSION}\r\n"
        f"Via: {SIP_VERSION}/UDP {local_addr[0]}:{local_addr[1]};rport;branch={branch}\r\n"
        f"From: <sip:{cfg.device_id}@{realm}>;tag={from_tag}\r\n"
        f"To: <sip:{realm}@{realm}>;tag={to_tag}\r\n"
        f"Call-ID: {call_id}\r\n"
        f"CSeq: {cseq} BYE\r\n"
        f"Max-Forwards: 70\r\n"
        f"User-Agent: {USER_AGENT}\r\n"
        f"Content-Length: 0\r\n"
        f"\r\n"
    )
    return msg.encode()


# ---------------- 主类 ----------------

def choose_h264_encoder(encoder_list: str) -> str:
    """选本机 ffmpeg 实际提供的 H.264 编码器。"""
    available = {
        fields[1]
        for line in encoder_list.splitlines()
        if (fields := line.split()) and len(fields) >= 2 and fields[0].startswith("V")
    }
    for name in ("libopenh264", "libx264"):
        if name in available:
            return name
    raise RuntimeError("ffmpeg 未提供可用的 H.264 编码器（libopenh264/libx264）")


class RtpSender:
    """把 ffmpeg 产出的 MPEG-PS 打成 RTP 包发给平台。

    此前 mock 只回 SIP 200 OK、**一帧媒体都不发**，所以"平台收不到流"这类
    问题在 mock 上永远暴露不出来（只能靠真实摄像头）。这里用 ffmpeg 合成
    H264 → `-f mpeg`(PS) → 本类按 1400 字节切片 + RTP 头发出，
    于是真实 ZLMediaKit 能解析出真正的流，整条
    「INVITE → 设备推流 → ZLM 出流 → hook → 播放地址/录像」链路都能被验证。

    RTP 用独立 socket 发送，避免和 SIP 的 UDP 端口混在一起。
    """

    def __init__(self, cfg: "DeviceConfig") -> None:
        self.cfg = cfg
        self._proc: Optional[subprocess.Popen] = None
        self._sock: Optional[socket.socket] = None
        self._thread: Optional[threading.Thread] = None
        self._stop = threading.Event()
        self.packets_sent = 0
        self.bytes_sent = 0

    def start(self, dst_ip: str, dst_port: int, ssrc: int) -> bool:
        self.stop()
        if dst_port <= 0:
            log.warning("平台宣告的收流端口为 0（m=video 0），不推流")
            return False
        try:
            encoders = subprocess.check_output(
                ["ffmpeg", "-hide_banner", "-encoders"], stderr=subprocess.STDOUT, text=True,
            )
            encoder = choose_h264_encoder(encoders)
        except (FileNotFoundError, subprocess.CalledProcessError, RuntimeError) as error:
            log.error("无法准备 RTP/PS 测试流: %s", error)
            return False
        cmd = [
            "ffmpeg", "-hide_banner", "-loglevel", "error",
            "-re",
            "-f", "lavfi", "-i", "testsrc=size=352x288:rate=25",
            # Fedora 常见 libopenh264；macOS/Homebrew 通常只有 libx264。
            "-c:v", encoder, "-pix_fmt", "yuv420p",
            # 关键帧 1s 且每个 IDR 带 SPS/PPS（ZLM 拿不到就建不了流）。
            "-g", "25",
            "-an",
            # `mpeg` muxer 在 ffmpeg 5+ 改名 `dvd`（MPEG-2 PS），
            # ZLM 把它当作 GB28181 标准的 PS（PT=96）来解。
            "-f", "dvd", "-",
        ]
        try:
            self._proc = subprocess.Popen(
                cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            )
        except FileNotFoundError:
            log.error("找不到 ffmpeg，无法推流（--send-rtp 需要 ffmpeg）")
            return False
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self._stop.clear()
        self._thread = threading.Thread(
            target=self._pump, args=(dst_ip, dst_port, ssrc), daemon=True,
        )
        self._thread.start()
        log.info("开始向 %s:%s 推 RTP/PS（ssrc=%08X）", dst_ip, dst_port, ssrc)
        return True

    def _pump(self, dst_ip: str, dst_port: int, ssrc: int) -> None:
        seq = 0
        ts = 0
        pt = self.cfg.rtp_payload_type
        stop_file = self.cfg.rtp_stop_file
        assert self._proc is not None and self._proc.stdout is not None
        try:
            while not self._stop.is_set():
                chunk = self._proc.stdout.read(1400)
                if not chunk:
                    break
                # 复用器攒够一批才写一次管道（大约每秒一批），所以每读完一批就看一次停止文件。
                if stop_file is not None and os.path.exists(stop_file):
                    log.warning(
                        "按 --rtp-stop-file 停止推流（%s 包 / %s 字节）；对话与注册保持不变",
                        self.packets_sent, self.bytes_sent,
                    )
                    self._release_media()
                    return
                header = struct.pack(
                    "!BBHII", 0x80, pt, seq & 0xFFFF, ts & 0xFFFFFFFF, ssrc & 0xFFFFFFFF,
                )
                assert self._sock is not None
                self._sock.sendto(header + chunk, (dst_ip, dst_port))
                seq += 1
                # 25fps、90kHz：每包推进 144 tick（单调递增即可，ZLM 以 PS PTS 为准）
                ts += 144
                self.packets_sent += 1
                self.bytes_sent += len(chunk)
        except Exception as e:  # noqa: BLE001 - 推流线程不能让 mock 挂掉
            log.warning("RTP 发送线程退出: %s", e)
        finally:
            log.info(
                "RTP 推流结束（%s 包 / %s 字节）",
                self.packets_sent, self.bytes_sent,
            )

    def stop(self) -> None:
        self._stop.set()
        self._release_media()
        if self._thread is not None:
            self._thread.join(timeout=2)
            self._thread = None

    def _release_media(self) -> None:
        """结束 ffmpeg 并关掉发送 socket；可重复调用。"""
        if self._proc is not None:
            try:
                self._proc.terminate()
                self._proc.wait(timeout=3)
            except Exception:  # noqa: BLE001
                try:
                    self._proc.kill()
                except Exception:  # noqa: BLE001
                    pass
            self._proc = None
        if self._sock is not None:
            try:
                self._sock.close()
            except Exception:  # noqa: BLE001
                pass
            self._sock = None


class TalkAudioReceiver(asyncio.DatagramProtocol):
    """接收平台发往设备 `m=audio` 端口的 RTP，验证"对讲音频真的发出去了"。

    此前 mock 只在 200 OK 里上报一个音频端口，**并不监听它**，所以
    「/api/talk/start 返回成功」只能证明信令通了 —— 平台有没有真的把麦克风
    音频编码成 RTP 发到设备完全没被验证。这里绑定该端口、统计 RTP 包，
    并把结果写到 `SIP_MOCK_TALK_REPORT`（含首包解析出的 PT/SSRC/序号），
    于是"对讲可用"有了报文级证据。
    """

    def __init__(self, port: int) -> None:
        self.port = port
        self.packets = 0
        self.bytes = 0
        self.first: Optional[dict] = None
        self.last_seq: Optional[int] = None
        self.out_of_order = 0
        self.report_path = os.environ.get("SIP_MOCK_TALK_REPORT")

    def datagram_received(self, data: bytes, addr: tuple) -> None:
        self.packets += 1
        self.bytes += len(data)
        if len(data) >= 12:
            version = data[0] >> 6
            pt = data[1] & 0x7F
            seq, ts, ssrc = struct.unpack("!HII", data[2:12])
            if self.first is None:
                self.first = {
                    "version": version,
                    "payload_type": pt,
                    "seq": seq,
                    "timestamp": ts,
                    "ssrc": ssrc,
                    "from": f"{addr[0]}:{addr[1]}",
                    "length": len(data),
                }
                log.info(
                    "对讲音频 RTP 首包: from %s:%d PT=%d ssrc=%08X seq=%d len=%d",
                    addr[0], addr[1], pt, ssrc, seq, len(data),
                )
            if self.last_seq is not None and seq < self.last_seq:
                self.out_of_order += 1
            self.last_seq = seq
        if self.packets in (50, 200, 500) or self.packets % 500 == 0:
            log.info("对讲音频 RTP 已收 %d 包 / %d 字节", self.packets, self.bytes)
        self._write_report()

    def _write_report(self) -> None:
        if not self.report_path:
            return
        try:
            with open(self.report_path, "w", encoding="utf-8") as fh:
                json.dump(
                    {
                        "port": self.port,
                        "packets": self.packets,
                        "bytes": self.bytes,
                        "out_of_order": self.out_of_order,
                        "first": self.first,
                    },
                    fh,
                    ensure_ascii=False,
                    indent=2,
                )
        except OSError as e:  # pragma: no cover - 报告写入失败不影响 mock
            log.warning("写对讲音频报告失败: %s", e)


def normalize_sip_command(text: str) -> bytes:
    """把脚本里按普通文本写的报文整理成线上格式：CRLF 行尾、去掉行尾空白、以空行收尾。"""
    lines = text.replace("\r\n", "\n").strip("\n").split("\n")
    return ("\r\n".join(line.rstrip() for line in lines) + "\r\n\r\n").encode("utf-8")


class SipCommandWatcher:
    """把目录里出现的 `*.sip` 文件按文件名顺序交给 `send`，发完改名 `.sent`。

    目录里别的文件不看；发过的不会再发（--sip-command-dir 的轮询每一轮调一次 `drain`）。
    """

    def __init__(self, directory: str, send) -> None:
        self.directory = directory
        self.send = send

    def drain(self) -> int:
        sent = 0
        for path in sorted(pathlib.Path(self.directory).glob("*.sip")):
            self.send(normalize_sip_command(path.read_text(encoding="utf-8")))
            path.replace(path.with_name(path.name + ".sent"))
            sent += 1
        return sent


def append_rx_journal(path: str, msg: str) -> None:
    """把收到的一条报文追加到日志：`<<< 毫秒` 一行，报文原文，一个空行。"""
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(f"<<< {int(time.monotonic() * 1000)}\n{msg}\n")


class SipDeviceMock:
    """SIP GB28181 设备模拟器"""

    def __init__(
        self,
        cfg: DeviceConfig,
        server_addr: tuple,
        local_port: int = DEFAULT_PORT,
        auto_register: bool = True,
        auto_keepalive: int = 0,
        auto_alarm_secs: int = 0,
        control_result: str = "ok",
        control_result_delay_ms: int = 0,
        control_result_repeats: int = 1,
        config_result_delay_ms: int = 0,
    ):
        self.cfg = cfg
        self.server_addr = server_addr
        self.local_port = local_port
        self.auto_register = auto_register
        self.auto_keepalive_interval = auto_keepalive
        self.auto_alarm_interval = auto_alarm_secs
        self.control_result = control_result
        self.control_result_delay_ms = control_result_delay_ms
        self.control_result_repeats = control_result_repeats
        self.config_result_delay_ms = config_result_delay_ms
        self._alarm_task: Optional[asyncio.Task] = None
        self.alarm_count = 0
        self._rtp_senders: dict[str, RtpSender] = {}

        self.state = DeviceState()
        self.transport: Optional[asyncio.DatagramTransport] = None
        self.server_nonce: Optional[str] = None
        # 服务端 401 里宣告的 qop；为 "auth" 时按 RFC 2617 用 qop 计算 digest
        self.server_qop: Optional[str] = None
        self.server_realm: Optional[str] = None
        self.last_register_ts = 0.0
        self._keepalive_task: Optional[asyncio.Task] = None
        self._register_task: Optional[asyncio.Task] = None
        self._sip_command_task: Optional[asyncio.Task] = None
        self._invite_state: dict = {}  # call_id -> {from_tag, to_tag, branch}
        # 设备自己主动挂断过的 call_id（平台随后再发 BYE 拿到 481 属预期）
        self._ended_by_device: set = set()
        # 对讲音频接收器（收到 Talk INVITE 后按需绑定 m=audio 端口）
        self._talk_receiver: Optional[TalkAudioReceiver] = None

    # ----- UDP 收发 -----

    async def _ensure_talk_receiver(self) -> None:
        """按需把设备 m=audio 端口绑定成 RTP 接收器（幂等）。"""
        if self._talk_receiver is not None:
            return
        loop = asyncio.get_running_loop()
        try:
            _transport, proto = await loop.create_datagram_endpoint(
                lambda: TalkAudioReceiver(self.cfg.talk_port),
                local_addr=("0.0.0.0", self.cfg.talk_port),
            )
        except OSError as e:
            log.error(
                "绑定对讲音频端口 %d 失败：%s（无法验证平台是否真的发音频）",
                self.cfg.talk_port,
                e,
            )
            return
        self._talk_receiver = proto  # type: ignore[assignment]
        log.info("对讲音频接收器已监听 UDP %d，等待平台 RTP", self.cfg.talk_port)

    async def start(self):
        loop = asyncio.get_running_loop()
        transport, _ = await loop.create_datagram_endpoint(
            lambda: self,
            local_addr=("0.0.0.0", self.local_port),
            allow_broadcast=False,
        )
        self.transport = transport
        local = transport.get_extra_info("sockname")
        # `local[0]` 是绑定通配地址时 OS 返回的 "0.0.0.0"——直接放进
        # `c=IN IP4 ...` 会让平台把 RTP 推到一个无路由地址，设备永远收不到
        # 反向流；用"假装连平台让 OS 选路"的标准做法解析出真实出口 IP。
        advertised_ip = self._detect_outbound_ip() or local[0]
        if advertised_ip in ("0.0.0.0", "::"):
            advertised_ip = local[0]
        self.advertised_ip = advertised_ip
        log.info(
            "SIP mock listening on %s:%d (advertised %s), targeting %s:%d",
            local[0], local[1], advertised_ip,
            self.server_addr[0], self.server_addr[1],
        )
        if self.auto_register:
            self._register_task = asyncio.create_task(self._auto_register_loop())
        if self.cfg.sip_command_dir:
            self._sip_command_task = asyncio.create_task(self._sip_command_loop())

    async def _sip_command_loop(self) -> None:
        """每 20 毫秒看一次 --sip-command-dir。"""
        while True:
            try:
                await self._sip_command_loop_once()
            except OSError as error:
                log.warning("读取 --sip-command-dir 里的报文失败: %s", error)
            await asyncio.sleep(0.02)

    async def _sip_command_loop_once(self) -> int:
        """把 --sip-command-dir 里当前积压的报文发出去，返回发了几条。"""
        directory = self.cfg.sip_command_dir
        if not directory or self.transport is None:
            return 0
        return SipCommandWatcher(
            directory, lambda data: self.transport.sendto(data, self.server_addr),
        ).drain()

    def _detect_outbound_ip(self) -> Optional[str]:
        """UDP 假装连平台，让 OS 选路，返回本机出口 IP。失败返回 None。"""
        try:
            s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            try:
                s.connect(self.server_addr)
                return s.getsockname()[0]
            finally:
                s.close()
        except OSError:
            return None

    def connection_made(self, transport):
        pass

    # asyncio 的 DatagramProtocol 在传输关闭/出错时会回调这两个方法。
    # 此前没有实现：一旦 socket 因端口冲突或关闭而断开，asyncio 直接抛
    # `AttributeError: 'SipDeviceMock' object has no attribute 'connection_lost'`，
    # 整个 mock 进程崩溃 —— 表现为"设备还在线（平台内存里），但一帧 RTP 都不发"，
    # 排查时极易误判成平台侧缺陷。
    def connection_lost(self, exc):
        for sender in self._rtp_senders.values():
            sender.stop()
        self._rtp_senders.clear()
        if exc:
            log.warning("SIP mock 传输关闭: %s", exc)

    def error_received(self, exc):
        log.warning("SIP mock 传输错误: %s", exc)

    def datagram_received(self, data: bytes, addr: tuple):
        msg = data.decode(errors="replace")
        first_line = msg.splitlines()[0] if msg else ""
        log.info("RX <- %s:%d: %s", addr[0], addr[1], first_line[:120])
        if self.cfg.rx_journal:
            append_rx_journal(self.cfg.rx_journal, msg)
        # 分发
        if first_line.startswith(SIP_VERSION) and " 401 " in first_line:
            asyncio.create_task(self._on_401(msg, addr))
        elif first_line.startswith(SIP_VERSION) and " 200 " in first_line:
            asyncio.create_task(self._on_200(msg, addr))
        elif first_line.startswith(SIP_VERSION) and " 407 " in first_line:
            asyncio.create_task(self._on_407(msg, addr))
        elif first_line.startswith("MESSAGE "):
            asyncio.create_task(self._on_message(msg, addr))
        elif first_line.startswith("INVITE "):
            asyncio.create_task(self._on_invite(msg, addr))
        elif first_line.startswith("BYE "):
            asyncio.create_task(self._on_bye(msg, addr))
        elif first_line.startswith("INFO "):
            asyncio.create_task(self._on_info(msg, addr))
        elif first_line.startswith("SUBSCRIBE "):
            asyncio.create_task(self._on_subscribe(msg, addr))
        else:
            log.debug("Unhandled: %s", first_line[:200])

    # ----- 处理响应 -----

    async def _on_401(self, msg: str, addr: tuple):
        # 提取 nonce 与 realm，重新发送带 Digest 的 REGISTER
        realm = self._extract_auth_param(msg, "WWW-Authenticate", "realm")
        nonce = self._extract_auth_param(msg, "WWW-Authenticate", "nonce")
        if not realm or not nonce:
            log.warning("401 缺少 realm/nonce，跳过重试")
            return
        self.server_realm = realm
        self.server_nonce = nonce
        # 服务端宣告 qop 时按 RFC 2617 用 qop=auth 计算（覆盖服务端的 qop 分支）
        qop_raw = self._extract_auth_param(msg, "WWW-Authenticate", "qop") or ""
        self.server_qop = "auth" if "auth" in qop_raw.lower() else None
        await asyncio.sleep(0.05)
        await self._send_register_with_digest(addr)

    async def _on_200(self, msg: str, addr: tuple):
        cseq_method = self._extract_header(msg, "CSeq", "")
        log.info("200 OK for %s", cseq_method)
        if "REGISTER" in cseq_method:
            self.state.registered = True
            log.info("设备已注册到 %s", addr)
            if self.auto_keepalive_interval > 0 and self._keepalive_task is None:
                self._keepalive_task = asyncio.create_task(self._keepalive_loop())
            if self.auto_alarm_interval > 0 and self._alarm_task is None:
                self._alarm_task = asyncio.create_task(self._alarm_loop())

    async def _on_407(self, msg: str, addr: tuple):
        # 同 401，代理鉴权
        await self._on_401(msg, addr)

    async def _on_407_proxy(self, msg: str, addr: tuple):
        realm = self._extract_auth_param(msg, "Proxy-Authenticate", "realm")
        nonce = self._extract_auth_param(msg, "Proxy-Authenticate", "nonce")
        if realm and nonce:
            self.server_realm = realm
            self.server_nonce = nonce

    # ----- 处理请求（来自 GBServer） -----

    async def _on_message(self, msg: str, addr: tuple):
        """处理 MESSAGE 请求（GBServer 发来的查询）"""
        body = msg.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in msg else ""
        if "<CmdType>Catalog</CmdType>" in body:
            sn = self._extract_xml_value(body, "SN") or "1"
            channels = self.cfg.channel_count
            # 多包聚合：按 8 个一分包
            chunk_size = 8
            chunks = [list(range(i, min(i + chunk_size, channels))) for i in range(0, channels, chunk_size)]
            # 声明的目录条目总数可以与实际发送条目数**不同**：用于验证平台侧
            # 「设备声明 N 条目录、实收 M 条」的超时收尾逻辑（--catalog-sum-num-override）
            sum_num = self.cfg.catalog_sum_num_override or channels
            for idx, chunk in enumerate(chunks):
                cseq = self.state.next_cseq()
                local = self.transport.get_extra_info("sockname")
                payload = build_catalog_response(
                    self.cfg, local, self.server_addr, cseq, sn, sum_num, chunk
                )
                self.transport.sendto(payload, addr)
                await asyncio.sleep(0.05)
        elif "<CmdType>DeviceInfo</CmdType>" in body:
            sn = self._extract_xml_value(body, "SN") or "1"
            call_id = self._extract_header(msg, "Call-ID", "")
            cseq = self.state.next_cseq()
            local = self.transport.get_extra_info("sockname")
            payload = build_device_info_response(self.cfg, local, self.server_addr, cseq, sn, call_id)
            self.transport.sendto(payload, addr)
        elif "<CmdType>DeviceStatus</CmdType>" in body:
            await self._reply_device_status(msg, addr)
        elif "<CmdType>MobilePosition</CmdType>" in body:
            await self._reply_mobile_position(msg, addr)
        elif "<CmdType>ConfigDownload</CmdType>" in body:
            await self._reply_config_download(msg, addr)
        elif "<CmdType>PresetQuery</CmdType>" in body:
            await self._reply_preset_query(msg, addr)
        elif "<CmdType>RecordInfo</CmdType>" in body:
            await self._reply_record_info(msg, addr)
        elif "<CmdType>Alarm</CmdType>" in body:
            # 设备当前报警查询（A.2.4.4）：回一份带 AlarmList 的 Response，
            # 让 `/api/device/query/alarm` 能被验证。
            await self._reply_alarm_query(msg, addr)
        elif "<CmdType>DeviceConfig</CmdType>" in body:
            # 配置下发（BasicParam / SnapConfig / 通用）：真实设备解析后回 200 OK，
            # 部分还会回一条 DeviceControl 应答。这里把关键字段打出来，
            # 让"平台到底下发了什么"可核对（此前该 CmdType 没有任何分支，
            # 报文被静默丢弃，看不出配置是否有下发）。
            fields = []
            for name in ("SIPServerID", "SIPServerPort", "SIPServerDomain",
                         "Transport", "CharSet", "SnapInterval", "ConfigType",
                         "Name", "Expiration", "HeartBeatInterval", "HeartBeatCount",
                         "Resolution", "DownloadSpeed"):
                value = self._extract_xml_value(body, name)
                if value:
                    fields.append(f"{name}={value}")
            log.info("DeviceConfig 收到: %s", " ".join(fields) or body[:160])
            await self._reply_empty_ok(msg, addr)
            if self.control_result != "silent":
                if self.control_result_delay_ms:
                    await asyncio.sleep(self.control_result_delay_ms / 1000)
                result = "OK" if self.control_result == "ok" else "ERROR"
                payload = build_device_control_response(
                    self.cfg, self.transport.get_extra_info("sockname"), self.server_addr,
                    self.state.next_cseq(), self._extract_xml_value(body, "SN") or "1",
                    self._extract_header(msg, "Call-ID", ""), self.cfg.device_id, result,
                    cmd_type="DeviceConfig",
                )
                for _ in range(self.control_result_repeats):
                    self.transport.sendto(payload, addr)
        elif "<CmdType>DeviceControl</CmdType>" in body:
            # 设备控制（云台/镜头/预置位/录像/布防…）：真实设备按国标解析
            # PTZCmd/FICmd/PresetCmd。这里把控制元素原样打到日志，
            # 让"下发的指令到底是什么"可被外部核对（否则只能看平台自己的日志）。
            #
            # 除元素取值外还要看**报文结构**：`<DeviceID>` 是否填的是通道编码、
            # 有没有出现嵌套的 `<Control>`（平台曾把整份 `<Control>` 文档
            # 又套进一层外壳，报文里于是夹着第二个 XML 声明 —— 非法 XML）。
            # 因此这里把这几个结构点也一并报出来。
            elem = ""
            for name in ("PTZCmd", "FICmd", "PresetCmd", "PresetIndex", "RecordCmd",
                         "GuardCmd", "WiperCmd", "AuxCmd", "AlarmCmd",
                         "TeleBoot", "IFrameCmd", "Enabled", "ResetTime", "Enabled",
                         "DragZoomIn", "DragZoomOut"):
                value = self._extract_xml_value(body, name)
                if value:
                    elem += f"{name}={value} "
            struct = ""
            devid = self._extract_xml_value(body, "DeviceID")
            if devid:
                struct += f"DeviceID={devid} "
            if "ChannelID" in body:
                struct += "含非标<ChannelID> "
            if body.count("<Control>") > 1 or "<?xml" in body.split("<Control>", 1)[-1]:
                struct += "!!嵌套Control/内层XML声明 "
            log.info("DeviceControl 收到: %s| %s", elem or body[:120], struct)
            via_h = self._extract_header(msg, "Via", "")
            call_id = self._extract_header(msg, "Call-ID", "")
            from_h = self._extract_header(msg, "From", "")
            to_h = self._extract_header(msg, "To", "")
            cseq_h = self._extract_header(msg, "CSeq", "")
            sn = self._extract_xml_value(body, "SN") or "1"
            local = self.transport.get_extra_info("sockname")
            resp = (
                f"{SIP_VERSION} 200 OK\r\n"
                f"Via: {via_h}\r\n"
                f"From: {from_h}\r\n"
                f"To: {to_h};tag={uuid.uuid4().hex[:8]}\r\n"
                f"Call-ID: {call_id}\r\n"
                f"CSeq: {cseq_h}\r\n"
                f"Content-Length: 0\r\n\r\n"
            )
            self.transport.sendto(resp.encode(), addr)
            if self.control_result != "silent":
                if self.control_result_delay_ms:
                    await asyncio.sleep(self.control_result_delay_ms / 1000)
                result = "OK" if self.control_result == "ok" else "ERROR"
                payload = build_device_control_response(
                    self.cfg, local, self.server_addr, self.state.next_cseq(),
                    sn, call_id, devid or self.cfg.device_id, result,
                )
                for _ in range(self.control_result_repeats):
                    self.transport.sendto(payload, addr)
                log.info("DeviceControl 执行回执已发送 sn=%s result=%s repeats=%d",
                         sn, result, self.control_result_repeats)
        else:
            log.debug("未识别 MESSAGE body: %s", body[:200])

    async def _reply_empty_ok(self, msg: str, addr: tuple) -> None:
        """对一条 MESSAGE 回 `200 OK`（无正文），用于配置下发这类
        "设备只需确认收到"的命令。"""
        cseq = self.state.next_cseq()
        branch = self._extract_via_branch(msg)
        call_id = self._extract_header(msg, "Call-ID", "")
        from_h = self._extract_header(msg, "From", "")
        to_h = self._extract_header(msg, "To", "")
        local = self.transport.get_extra_info("sockname")
        resp = (
            f"{SIP_VERSION} 200 OK\r\n"
            f"Via: {SIP_VERSION}/UDP {local[0]}:{local[1]};rport;branch={branch}\r\n"
            f"From: {from_h}\r\n"
            f"To: {to_h};tag={uuid.uuid4().hex[:8]}\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} MESSAGE\r\n"
            f"Content-Length: 0\r\n\r\n"
        )
        self.transport.sendto(resp.encode(), addr)

    async def _reply_device_status(self, msg: str, addr: tuple):
        sn = self._extract_xml_value(msg.split("\r\n\r\n", 1)[1], "SN") or "1"
        call_id = self._extract_header(msg, "Call-ID", "")
        cseq = self.state.next_cseq()
        realm = realm_from_device_id(self.cfg.device_id)
        body = (
            '<?xml version="1.0" encoding="UTF-8"?>\r\n'
            '<Response>\r\n'
            '<CmdType>DeviceStatus</CmdType>\r\n'
            f'<SN>{sn}</SN>\r\n'
            f'<DeviceID>{self.cfg.device_id}</DeviceID>\r\n'
            '<Result>OK</Result>\r\n'
            '<Online>ONLINE</Online>\r\n'
            '<Status>OK</Status>\r\n'
            '</Response>\r\n'
        )
        branch = make_branch()
        payload = (
            f"MESSAGE sip:{realm}@{self.server_addr[0]}:{self.server_addr[1]} {SIP_VERSION}\r\n"
            f"Via: {SIP_VERSION}/UDP {self.transport.get_extra_info('sockname')[0]}:{self.transport.get_extra_info('sockname')[1]};rport;branch={branch}\r\n"
            f"From: <sip:{self.cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
            f"To: <sip:{realm}@{realm}>\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} MESSAGE\r\n"
            f"Content-Type: Application/MANSCDP+XML\r\n"
            f"Content-Length: {len(body.encode())}\r\n"
            f"\r\n{body}"
        )
        self.transport.sendto(payload.encode(), addr)

    async def _reply_mobile_position(self, msg: str, addr: tuple):
        """应答「移动位置查询」（GB/T 28181 A.2.4.3）。

        平台侧 /api/position/realtime/:deviceId 会等待这个响应；
        回显 SN 是关键（Call-ID 是平台实际发出的 `msg_...`，平台按 (device, SN)
        兜底关联 pending）。
        """
        body_in = msg.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in msg else ""
        sn = self._extract_xml_value(body_in, "SN") or "1"
        call_id = self._extract_header(msg, "Call-ID", "")
        cseq = self.state.next_cseq()
        realm = realm_from_device_id(self.cfg.device_id)
        local = self.transport.get_extra_info("sockname")
        now = time.strftime("%Y-%m-%d %H:%M:%S")
        body = (
            '<?xml version="1.0" encoding="UTF-8"?>\r\n'
            '<Response>\r\n'
            '<CmdType>MobilePosition</CmdType>\r\n'
            f'<SN>{sn}</SN>\r\n'
            f'<DeviceID>{self.cfg.device_id}</DeviceID>\r\n'
            '<Result>OK</Result>\r\n'
            f'<Time>{now}</Time>\r\n'
            f'<Longitude>{self.cfg.mock_longitude}</Longitude>\r\n'
            f'<Latitude>{self.cfg.mock_latitude}</Latitude>\r\n'
            '<Speed>12.5</Speed>\r\n'
            '<Direction>180.0</Direction>\r\n'
            '<Altitude>15.0</Altitude>\r\n'
            '</Response>\r\n'
        )
        branch = make_branch()
        payload = (
            f"MESSAGE sip:{realm}@{self.server_addr[0]}:{self.server_addr[1]} {SIP_VERSION}\r\n"
            f"Via: {SIP_VERSION}/UDP {local[0]}:{local[1]};rport;branch={branch}\r\n"
            f"From: <sip:{self.cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
            f"To: <sip:{realm}@{realm}>\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} MESSAGE\r\n"
            "Content-Type: Application/MANSCDP+XML\r\n"
            f"Content-Length: {len(body.encode())}\r\n"
            f"\r\n{body}"
        )
        self.transport.sendto(payload.encode(), addr)
        log.info("已应答 MobilePosition 查询（sn=%s）", sn)

    async def _reply_config_download(self, msg: str, addr: tuple):
        """应答 ConfigDownload（基本参数查询）。

        平台侧登记 pending 用的 SN 与它发出去的 SN 现在是同一个，
        且本应答**回显该 SN** —— 这正是平台把响应关联回等待中的请求所依赖的。
        """
        body_in = msg.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in msg else ""
        sn = self._extract_xml_value(body_in, "SN") or "1"
        config_type = self._extract_xml_value(body_in, "ConfigType") or "BasicParam"
        call_id = self._extract_header(msg, "Call-ID", "")
        cseq = self.state.next_cseq()
        realm = realm_from_device_id(self.cfg.device_id)
        local = self.transport.get_extra_info("sockname")
        body = (
            '<?xml version="1.0" encoding="UTF-8"?>\r\n'
            '<Response>\r\n'
            '<CmdType>ConfigDownload</CmdType>\r\n'
            f'<SN>{sn}</SN>\r\n'
            f'<DeviceID>{self.cfg.device_id}</DeviceID>\r\n'
            '<Result>OK</Result>\r\n'
            '<BasicParam>\r\n'
            f'<Name>{self.cfg.device_name}</Name>\r\n'
            f'<Manufacturer>{self.cfg.manufacturer}</Manufacturer>\r\n'
            f'<Model>{self.cfg.model}</Model>\r\n'
            f'<Firmware>{self.cfg.firmware}</Firmware>\r\n'
            '<Expiration>3600</Expiration>\r\n'
            '<HeartBeatInterval>60</HeartBeatInterval>\r\n'
            '<ConfigType>' + config_type + '</ConfigType>\r\n'
            '</BasicParam>\r\n'
            '</Response>\r\n'
        )
        branch = make_branch()
        payload = (
            f"MESSAGE sip:{realm}@{self.server_addr[0]}:{self.server_addr[1]} {SIP_VERSION}\r\n"
            f"Via: {SIP_VERSION}/UDP {local[0]}:{local[1]};rport;branch={branch}\r\n"
            f"From: <sip:{self.cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
            f"To: <sip:{realm}@{realm}>\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} MESSAGE\r\n"
            f"Content-Type: Application/MANSCDP+XML\r\n"
            f"Content-Length: {len(body.encode())}\r\n"
            f"\r\n{body}"
        )
        if self.config_result_delay_ms:
            await asyncio.sleep(self.config_result_delay_ms / 1000)
        self.transport.sendto(payload.encode(), addr)
        log.info("ConfigDownload(%s) 应答已发送 sn=%s", config_type, sn)

    async def _reply_preset_query(self, msg: str, addr: tuple):
        """应答「预置位查询」（GB/T 28181 的 PresetQuery）。

        应答里 `DeviceID` 是**被查询的通道**（不是设备），`SN` 回显查询的 SN，
        `SumNum` 等于 PresetsInfo 的个数；`--preset-count` 控制个数（0 = 没有）。

        与真实设备一致：先对这条 MESSAGE 回 `200 OK`，再单独发一条 MESSAGE 应答。
        不回 200 OK 的话平台会按 RFC 3261 的非 INVITE 定时器重传查询（实测 8 秒内 5 次）。
        """
        await self._reply_empty_ok(msg, addr)
        body_in = msg.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in msg else ""
        sn = self._extract_xml_value(body_in, "SN") or "1"
        target = self._extract_xml_value(body_in, "DeviceID") or self.cfg.device_id
        call_id = self._extract_header(msg, "Call-ID", "")
        cseq = self.state.next_cseq()
        realm = realm_from_device_id(self.cfg.device_id)
        local = self.transport.get_extra_info("sockname")
        items = "".join(
            f"<PresetsInfo><PresetNum>{n}</PresetNum>"
            f"<PresetName>预置位{n}</PresetName><PresetStatus>0</PresetStatus></PresetsInfo>\r\n"
            for n in range(1, self.cfg.preset_count + 1)
        )
        body = (
            '<?xml version="1.0" encoding="UTF-8"?>\r\n'
            '<Response>\r\n'
            '<CmdType>PresetQuery</CmdType>\r\n'
            f'<SN>{sn}</SN>\r\n'
            f'<DeviceID>{target}</DeviceID>\r\n'
            '<Result>OK</Result>\r\n'
            f'<SumNum>{self.cfg.preset_count}</SumNum>\r\n'
            f'{items}'
            '</Response>\r\n'
        )
        branch = make_branch()
        payload = (
            f"MESSAGE sip:{realm}@{self.server_addr[0]}:{self.server_addr[1]} {SIP_VERSION}\r\n"
            f"Via: {SIP_VERSION}/UDP {local[0]}:{local[1]};rport;branch={branch}\r\n"
            f"From: <sip:{self.cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
            f"To: <sip:{realm}@{realm}>\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} MESSAGE\r\n"
            f"Content-Type: Application/MANSCDP+XML\r\n"
            f"Content-Length: {len(body.encode())}\r\n"
            f"\r\n{body}"
        )
        if self.cfg.preset_query_delay_ms:
            await asyncio.sleep(self.cfg.preset_query_delay_ms / 1000)
        self.transport.sendto(payload.encode(), addr)
        log.info("PresetQuery 应答已发送 sn=%s target=%s presets=%d",
                 sn, target, self.cfg.preset_count)

    async def _reply_alarm_query(self, msg: str, addr: tuple):
        """应答「设备当前报警查询」，返回两条报警（覆盖解析与过滤验证）。"""
        body_in = msg.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in msg else ""
        sn = self._extract_xml_value(body_in, "SN") or "1"
        call_id = self._extract_header(msg, "Call-ID", "")
        cseq = self.state.next_cseq()
        realm = realm_from_device_id(self.cfg.device_id)
        local = self.transport.get_extra_info("sockname")
        cid = self.cfg.device_id
        body = (
            '<?xml version="1.0" encoding="UTF-8"?>\r\n'
            '<Response>\r\n'
            '<CmdType>Alarm</CmdType>\r\n'
            f'<SN>{sn}</SN>\r\n'
            f'<DeviceID>{cid}</DeviceID>\r\n'
            '<AlarmList Num="2">\r\n'
            '<Item>\r\n'
            f'<DeviceID>{cid}</DeviceID>\r\n'
            '<AlarmPriority>1</AlarmPriority>\r\n'
            '<AlarmMethod>5</AlarmMethod>\r\n'
            '<AlarmTime>2026-09-13T07:00:00</AlarmTime>\r\n'
            '<AlarmDescription>mock 移动侦测</AlarmDescription>\r\n'
            '</Item>\r\n'
            '<Item>\r\n'
            f'<DeviceID>{cid}</DeviceID>\r\n'
            '<AlarmPriority>2</AlarmPriority>\r\n'
            '<AlarmMethod>2</AlarmMethod>\r\n'
            '<AlarmTime>2026-09-13T07:01:00</AlarmTime>\r\n'
            '<AlarmDescription>mock 设备报警</AlarmDescription>\r\n'
            '</Item>\r\n'
            '</AlarmList>\r\n'
            '</Response>\r\n'
        )
        payload = (
            f"{SIP_VERSION} 200 OK\r\n"
            f"Via: {SIP_VERSION}/UDP {addr[0]}:{addr[1]};rport;branch={self._extract_via_branch(msg)}\r\n"
            f"From: <sip:{cid}@{realm}>;tag={self._extract_from_tag(msg)}\r\n"
            f"To: <sip:{realm}@{realm}>;tag={self._extract_to_tag(msg)}\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} MESSAGE\r\n"
            f"Content-Type: Application/MANSCDP+XML\r\n"
            f"Content-Length: {len(body.encode())}\r\n\r\n{body}"
        )
        # 设备先回 200 OK 给 MESSAGE，再单独发一条 MESSAGE（报警应答）
        self.transport.sendto(payload.encode(), addr)
        ack = (
            f"MESSAGE sip:{realm}@{self.server_addr[0]}:{self.server_addr[1]} {SIP_VERSION}\r\n"
            f"Via: {SIP_VERSION}/UDP {local[0]}:{local[1]};rport;branch={make_branch()}\r\n"
            f"From: <sip:{cid}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
            f"To: <sip:{realm}@{realm}>\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {self.state.next_cseq()} MESSAGE\r\n"
            f"Content-Type: Application/MANSCDP+XML\r\n"
            f"Content-Length: {len(body.encode())}\r\n\r\n{body}"
        )
        self.transport.sendto(ack.encode(), self.server_addr)
        log.info("Alarm 查询应答已发送 sn=%s（2 条）", sn)

    async def _reply_record_info(self, msg: str, addr: tuple, pages: int = 2):
        """应答 RecordInfo（录像查询），**按多包**返回以覆盖平台的分页聚合。

        平台侧 `send_record_info_query_and_wait` 用
        `register_record_info_multi_packet` 累积，SumNum 到齐后才完成；
        每个包都必须回显同一个 SN 与 Call-ID。
        """
        body_in = msg.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in msg else ""
        sn = self._extract_xml_value(body_in, "SN") or "1"
        channel_id = self._extract_xml_value(body_in, "DeviceID") or self.cfg.device_id
        call_id = self._extract_header(msg, "Call-ID", "")
        realm = realm_from_device_id(self.cfg.device_id)
        local = self.transport.get_extra_info("sockname")

        per_page = 2
        for page in range(1, pages + 1):
            items = ""
            for k in range(per_page):
                idx = (page - 1) * per_page + k + 1
                items += (
                    '<Item>\r\n'
                    f'<DeviceID>{channel_id}</DeviceID>\r\n'
                    f'<Name>录像片段{idx}</Name>\r\n'
                    f'<FilePath>/mnt/record/{channel_id}/{idx}.mp4</FilePath>\r\n'
                    '<Address>192.168.1.10</Address>\r\n'
                    '<StartTime>2026-09-01T10:00:00</StartTime>\r\n'
                    '<EndTime>2026-09-01T10:05:00</EndTime>\r\n'
                    '<Secrecy>0</Secrecy>\r\n'
                    '<Type>time</Type>\r\n'
                    '<RecorderID>34020000001320000001</RecorderID>\r\n'
                    '</Item>\r\n'
                )
            body = (
                '<?xml version="1.0" encoding="UTF-8"?>\r\n'
                '<Response>\r\n'
                '<CmdType>RecordInfo</CmdType>\r\n'
                f'<SN>{sn}</SN>\r\n'
                f'<DeviceID>{channel_id}</DeviceID>\r\n'
                f'<SumNum>{pages}</SumNum>\r\n'
                f'<RecordList Num="{per_page}">\r\n{items}</RecordList>\r\n'
                '</Response>\r\n'
            )
            cseq = self.state.next_cseq()
            branch = make_branch()
            payload = (
                f"MESSAGE sip:{realm}@{self.server_addr[0]}:{self.server_addr[1]} {SIP_VERSION}\r\n"
                f"Via: {SIP_VERSION}/UDP {local[0]}:{local[1]};rport;branch={branch}\r\n"
                f"From: <sip:{self.cfg.device_id}@{realm}>;tag={uuid.uuid4().hex[:8]}\r\n"
                f"To: <sip:{realm}@{realm}>\r\n"
                f"Call-ID: {call_id}\r\n"
                f"CSeq: {cseq} MESSAGE\r\n"
                f"Content-Type: Application/MANSCDP+XML\r\n"
                f"Content-Length: {len(body.encode())}\r\n"
                f"\r\n{body}"
            )
            self.transport.sendto(payload.encode(), addr)
        log.info("RecordInfo 应答已发送 sn=%s 共 %d 包", sn, pages)

    async def _on_invite(self, msg: str, addr: tuple):
        """处理 INVITE；默认 200 OK + SDP，可配置直接拒绝。"""
        try:
            invite_cseq = parse_cseq(msg)
        except MalformedCSeq as e:
            log.error("INVITE 的 CSeq 头非法: %s", e)
            invite_cseq = 0
        call_id = self._extract_header(msg, "Call-ID", "") or make_call_id("sim-inv")
        branch = self._extract_via_branch(msg)
        from_tag = self._extract_from_tag(msg)
        to_tag = uuid.uuid4().hex[:8]
        ssrc = str(random.randint(0, 0xFFFFFFFF))
        self._invite_state[call_id] = {
            "from_tag": from_tag, "to_tag": to_tag, "branch": branch,
            "cseq": invite_cseq, "started": time.time(),
        }
        # 记录 INVITE 的 Subject 与 s= 行：Subject 的字段顺序
        # （`<通道编码>:<SSRC>,<本级编码>:0`）是国标契约的一部分，
        # 只有报文层能看到才算验证过。
        subject = self._extract_header(msg, "Subject", "")
        session_name = ""
        ssrc_y = ""
        f_line = ""
        for _line in msg.splitlines():
            _t = _line.strip()
            if _t.startswith("s=") and not session_name:
                session_name = _t[2:]
            elif _t.startswith("y=") and not ssrc_y:
                # `y=` 在 **SDP 正文**里（不是 SIP 头），此前按头去取永远是空
                ssrc_y = _t[2:]
            elif _t.startswith("f=") and not f_line:
                # 媒体描述行（国标附录 A.2.3），与 Subject 一样属于契约的一部分
                f_line = _t
        if ssrc_y.isascii() and ssrc_y.isdigit() and int(ssrc_y) <= 0xFFFFFFFF:
            ssrc = ssrc_y
        log.info(
            "INVITE 收到: Subject=%s s=%s y=%s %s",
            subject or "(无)",
            session_name or "(无)",
            ssrc_y or "(无)",
            f_line or "(无 f=)",
        )
        if self.cfg.invite_status != 200:
            reason = "Busy Here" if self.cfg.invite_status == 486 else "Service Unavailable"
            response = (
                f"{SIP_VERSION} {self.cfg.invite_status} {reason}\r\n"
                f"Via: {self._extract_header(msg, 'Via', '')}\r\n"
                f"From: {self._extract_header(msg, 'From', '')}\r\n"
                f"To: {self._extract_header(msg, 'To', '')};tag={to_tag}\r\n"
                f"Call-ID: {call_id}\r\n"
                f"CSeq: {invite_cseq} INVITE\r\n"
                "Content-Length: 0\r\n\r\n"
            )
            self._invite_state.pop(call_id, None)
            self.transport.sendto(response.encode(), addr)
            log.info("INVITE rejected: call=%s status=%d", call_id, self.cfg.invite_status)
            return
        local = self.transport.get_extra_info("sockname")
        req_body = msg.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in msg else ""
        # advertised_ip 是真实出口 IP（local[0] 在绑定通配地址时是 "0.0.0.0"）；
        # video_send_port 是设备用来给 ZLM 推 PS 的本地端口（必须能从平台
        # 路由过来，否则平台拿到的 SDP 把流指向不可达地址，设备永远等不到
        # 反向媒体，--send-rtp 也白搭）。
        payload = build_invite_ok(
            self.cfg, local, addr, invite_cseq, call_id, branch, from_tag, to_tag, ssrc,
            request_body=req_body,
            talk_port=self.cfg.talk_port,
            advertised_ip=getattr(self, "advertised_ip", local[0]),
            video_send_port=self.cfg.video_send_port,
        )
        self.transport.sendto(payload, addr)
        # 把请求 SDP 的 m= 行打出来：`m=video 0` 表示媒体被禁用
        # （设备无处可推），是"发了 INVITE 但永远收不到流"的典型症状，
        # 必须在测试日志里一眼可见。
        media_lines = [l.strip() for l in req_body.splitlines() if l.strip().startswith("m=")]
        is_talk = ("s=Talk" in req_body or "m=audio" in req_body)
        log.info(
            "INVITE 200 OK sent for call %s, ssrc=%s (%s) 请求SDP: %s",
            call_id, ssrc,
            "audio/Talk" if is_talk else "video/Play",
            media_lines or ["<无 m= 行>"],
        )

        # 真正把媒体推给平台（可选，`--send-rtp`）。
        # 平台在请求 SDP 里宣告了收流地址：`c=IN IP4 <ip>` + `m=video <port>`，
        # ssrc 在 `y=` 行；GB28181 要求设备按这个地址发 RTP。
        if is_talk:
            # 对讲方向相反：平台把麦克风音频发到**设备**的 m=audio 端口，
            # 所以要在这里监听该端口，才能证明音频真的到达设备。
            await self._ensure_talk_receiver()
        if self.cfg.send_rtp and not is_talk:
            dst_ip, dst_port, ssrc_y = self._parse_platform_media(req_body)
            if dst_ip and dst_port:
                if ssrc_y and (not ssrc_y.isascii() or not ssrc_y.isdigit() or int(ssrc_y) > 0xFFFFFFFF):
                    log.warning("无效的 SDP SSRC: %s", ssrc_y)
                    return
                previous = self._rtp_senders.pop(call_id, None)
                if previous:
                    previous.stop()
                sender = RtpSender(self.cfg)
                if sender.start(dst_ip, dst_port, int(ssrc)):
                    self._rtp_senders[call_id] = sender
            else:
                log.warning(
                    "请求 SDP 里没有可用的收流地址（c=/m=），无法推流：%s",
                    media_lines,
                )
        # 模拟设备主动挂断（`--auto-bye-secs`，0 = 不自动挂断）。
        #
        # 之所以可配置：平台侧的 BYE 需要在对话仍然有效时才能被校验，
        # 设备提前挂断会让平台的 BYE 拿到 481（预期内，但会淹没真正的缺陷）。
        delay = self.cfg.auto_bye_secs
        if delay > 0:
            async def delayed_bye():
                await asyncio.sleep(delay)
                state = self._invite_state.get(call_id)
                if not state:
                    return
                cseq = self.state.next_cseq()
                payload = build_bye(self.cfg, local, addr, cseq, call_id, make_branch(), state["from_tag"], state["to_tag"])
                self.transport.sendto(payload, addr)
                self._ended_by_device.add(call_id)
                sender = self._rtp_senders.pop(call_id, None)
                if sender:
                    sender.stop()
                log.info("BYE sent for call %s", call_id)
            asyncio.create_task(delayed_bye())

    async def _on_bye(self, msg: str, addr: tuple):
        """处理 BYE：**先做对话校验**，再决定回 200 OK 还是 481。

        此前这里无条件回 200 OK —— 那是把 BYE 当成孤立请求。真实设备按
        RFC 3261 §12 的对话匹配，任何一条不满足就回 481 并继续推流，
        于是"停止播放"在真机上其实是不生效的，而 mock 全绿掩盖了这一点。
        """
        try:
            cseq = parse_cseq(msg)
        except MalformedCSeq as e:
            log.error("BYE 的 CSeq 头非法: %s", e)
            cseq = 0
        call_id = self._extract_header(msg, "Call-ID", "")
        from_tag = self._extract_from_tag(msg)
        to_tag = self._extract_to_tag(msg)
        state = self._invite_state.get(call_id)

        errors: list = []
        late = False
        if cseq == 0:
            errors.append("malformed-cseq-header")
        if state is None:
            errors.append("unknown-dialog")
            late = call_id in self._ended_by_device
        else:
            if not from_tag or from_tag != state.get("from_tag"):
                errors.append("from-tag-mismatch")
            if not to_tag or to_tag != state.get("to_tag"):
                errors.append("to-tag-mismatch")
            if cseq <= int(state.get("cseq") or 0):
                errors.append("cseq-not-incremented")
        _report_bye(
            call_id, errors, cseq,
            None if state is None else state.get("cseq"),
            late=late,
        )

        branch = make_branch()
        realm = realm_from_device_id(self.cfg.device_id)
        local = self.transport.get_extra_info("sockname")
        if errors:
            # 481：对话不存在 / 无法匹配
            payload = (
                f"{SIP_VERSION} 481 Call/Transaction Does Not Exist\r\n"
                f"Via: {SIP_VERSION}/UDP {addr[0]}:{addr[1]};rport;branch={branch}\r\n"
                f"From: <sip:{self.cfg.device_id}@{realm}>;tag={from_tag}\r\n"
                f"To: <sip:{realm}@{realm}>;tag={to_tag}\r\n"
                f"Call-ID: {call_id}\r\n"
                f"CSeq: {cseq} BYE\r\n"
                f"Content-Length: 0\r\n"
                f"\r\n"
            )
            self.transport.sendto(payload.encode(), addr)
            # 对话无效 ⇒ 设备按"没收到停止指令"继续推流（不清理 invite 状态）
            return

        # 对话有效 ⇒ 停止推流（真实设备收到 BYE 就停发 RTP）。
        # `--keep-rtp-after-bye` 模拟不认 BYE 的设备：照常应答，但继续推流。
        if not self.cfg.keep_rtp_after_bye:
            sender = self._rtp_senders.pop(call_id, None)
            if sender:
                sender.stop()
        payload = (
            f"{SIP_VERSION} 200 OK\r\n"
            f"Via: {SIP_VERSION}/UDP {addr[0]}:{addr[1]};rport;branch={branch}\r\n"
            f"From: <sip:{self.cfg.device_id}@{realm}>;tag={from_tag}\r\n"
            f"To: <sip:{realm}@{realm}>;tag={to_tag}\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} BYE\r\n"
            f"Content-Length: 0\r\n"
            f"\r\n"
        )
        self.transport.sendto(payload.encode(), addr)
        self._invite_state.pop(call_id, None)

    async def _on_info(self, msg: str, addr: tuple):
        """处理 INFO（MANSRTSP PTZ）"""
        cseq = parse_cseq(msg)
        call_id = self._extract_header(msg, "Call-ID", "")
        branch = make_branch()
        from_tag = self._extract_from_tag(msg)
        to_tag = self._extract_to_tag(msg)
        playback = "Application/MANSRTSP" in msg
        state = self._invite_state.get(call_id) if playback else None
        valid = bool(state and state["from_tag"] == from_tag
                     and state["to_tag"] == to_tag
                     and cseq > state["cseq"]) if playback else True
        if playback and valid:
            state["cseq"] = cseq
        realm = realm_from_device_id(self.cfg.device_id)
        local = self.transport.get_extra_info("sockname")
        payload = (
            f"{SIP_VERSION} {'200 OK' if valid else '481 Call/Transaction Does Not Exist'}\r\n"
            f"Via: {SIP_VERSION}/UDP {addr[0]}:{addr[1]};rport;branch={branch}\r\n"
            f"From: <sip:{self.cfg.device_id}@{realm}>;tag={from_tag}\r\n"
            f"To: <sip:{realm}@{realm}>;tag={to_tag}\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} INFO\r\n"
            f"Content-Length: 0\r\n"
            f"\r\n"
        )
        self.transport.sendto(payload.encode(), addr)
        body = msg.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in msg else ""
        if playback:
            log.info("Playback INFO dialog valid=%s call_id=%s cseq=%s body=%s",
                     valid, call_id, cseq, body[:80])
        log.info("PTZ INFO 收到: %s", body[:80])

    async def _on_subscribe(self, msg: str, addr: tuple):
        """处理 SUBSCRIBE（目录订阅等）"""
        cseq = parse_cseq(msg)
        branch = self._extract_via_branch(msg)
        call_id = self._extract_header(msg, "Call-ID", "")
        from_tag = self._extract_from_tag(msg)
        to_tag = uuid.uuid4().hex[:8]
        realm = realm_from_device_id(self.cfg.device_id)
        local = self.transport.get_extra_info("sockname")
        payload = (
            f"{SIP_VERSION} 200 OK\r\n"
            f"Via: {SIP_VERSION}/UDP {addr[0]}:{addr[1]};rport;branch={branch}\r\n"
            f"From: <sip:{self.cfg.device_id}@{realm}>;tag={from_tag}\r\n"
            f"To: <sip:{realm}@{realm}>;tag={to_tag}\r\n"
            f"Call-ID: {call_id}\r\n"
            f"CSeq: {cseq} SUBSCRIBE\r\n"
            f"Expires: 3600\r\n"
            f"Content-Length: 0\r\n"
            f"\r\n"
        )
        self.transport.sendto(payload.encode(), addr)
        # 平台发来的订阅（目录 / 移动位置 / 报警）：把 Event 与 Expires 记下来，
        # 运行脚本据此核对「到期有没有续订、重启后有没有重新订阅、退订是不是 Expires: 0」。
        log.info("SUBSCRIBE 收到: Event=%s Expires=%s Call-ID=%s",
                 self._extract_header(msg, "Event", ""), self._extract_header(msg, "Expires", ""), call_id)

    # ----- REGISTER / Keepalive -----

    async def _auto_register_loop(self):
        """周期性重注册"""
        while True:
            await self._send_register()
            await asyncio.sleep(max(self.cfg.expires_secs - 60, 30))

    async def _send_register(self):
        if not self.transport:
            return
        cseq = self.state.next_cseq()
        local = self.transport.get_extra_info("sockname")
        payload = build_register(
            self.cfg, local, self.server_addr, cseq, self.cfg.expires_secs,
        )
        self.transport.sendto(payload, self.server_addr)
        log.info("REGISTER sent (cseq=%d)", cseq)

    async def _send_register_with_digest(self, addr: tuple):
        if not self.transport:
            return
        cseq = self.state.next_cseq()
        local = self.transport.get_extra_info("sockname")
        # 计算 Digest
        uri = f"sip:{self.server_realm}@{self.server_addr[0]}:{self.server_addr[1]}"
        qop = getattr(self, "server_qop", None)
        nc = "00000001" if qop else None
        cnonce = uuid.uuid4().hex[:16] if qop else None
        resp = compute_digest_response(
            self.cfg.username, self.server_realm, self.cfg.password,
            "REGISTER", uri, self.server_nonce,
            qop=qop, nc=nc, cnonce=cnonce,
        )
        auth = (
            f'Digest username="{self.cfg.username}", '
            f'realm="{self.server_realm}", '
            f'nonce="{self.server_nonce}", '
            f'uri="{uri}", '
            f'response="{resp}", '
            f'algorithm=MD5'
        )
        if qop:
            auth += f', qop={qop}, nc={nc}, cnonce="{cnonce}"'
        payload = build_register(
            self.cfg, local, self.server_addr, cseq, self.cfg.expires_secs,
            authorization_header=auth,
        )
        self.transport.sendto(payload, self.server_addr)
        log.info("REGISTER (with Digest) sent (cseq=%d)", cseq)

    async def _keepalive_loop(self):
        """周期性 Keepalive"""
        while self.state.registered:
            await asyncio.sleep(self.auto_keepalive_interval)
            if not self.transport or not self.state.registered:
                continue
            cseq = self.state.next_cseq()
            local = self.transport.get_extra_info("sockname")
            payload = build_keepalive(self.cfg, local, self.server_addr, cseq)
            self.transport.sendto(payload, self.server_addr)
            self.state.keepalive_count += 1
            log.info("Keepalive #%d sent", self.state.keepalive_count)

    async def _alarm_loop(self):
        """周期性发送报警通知（让告警页有真实数据）。"""
        while self.state.registered:
            await asyncio.sleep(self.auto_alarm_interval)
            if not self.transport or not self.state.registered:
                continue
            cseq = self.state.next_cseq()
            local = self.transport.get_extra_info("sockname")
            # 交替使用不同类型/优先级，方便验证筛选与"级别"显示
            self.alarm_count += 1
            atype = str((self.alarm_count % 3) + 1)
            priority = str((self.alarm_count % 4) + 1)
            payload = build_alarm_notify(
                self.cfg, local, self.server_addr, cseq, atype, priority
            )
            self.transport.sendto(payload, self.server_addr)
            log.info("Alarm #%d sent (type=%s priority=%s)", self.alarm_count, atype, priority)

    @staticmethod
    def _parse_platform_media(sdp: str) -> tuple:
        """从请求 SDP 里取平台收流地址：`c=IN IP4 <ip>` / `m=video <port>` / `y=<ssrc>`。"""
        dst_ip = ""
        dst_port = 0
        ssrc = ""
        for line in sdp.splitlines():
            line = line.strip()
            if line.startswith("c=IN IP4 "):
                dst_ip = line.split("c=IN IP4 ", 1)[1].strip()
            elif line.startswith("m=video ") or line.startswith("m=audio "):
                parts = line.split()
                if len(parts) >= 2 and parts[1].isdigit():
                    dst_port = int(parts[1])
            elif line.startswith("y="):
                ssrc = line[2:].strip()
        return dst_ip, dst_port, ssrc

    # ----- Header / XML 解析辅助 -----

    def _extract_header(self, msg: str, name: str, default: str = "") -> str:
        for line in msg.splitlines():
            if line.lower().startswith(name.lower() + ":"):
                return line.split(":", 1)[1].strip()
        return default

    def _extract_auth_param(self, msg: str, header: str, param: str) -> Optional[str]:
        """从 WWW-Authenticate / Proxy-Authenticate 头里取单个参数。

        历史 bug：调用方写的是
        `self._extract_header(msg, "WWW-Authenticate", "realm")`，
        但 `_extract_header` 的第三个参数是 **default**，没有按键取值的语义，
        于是 realm 与 nonce 都被赋成了**整个头值**
        （'Digest realm="...", nonce="...", algorithm=MD5, qop="auth"'）。
        结果 HA1/HA2 全错，任何 REGISTER 都必然被服务端 403 拒绝
        —— 这个模拟器此前从未成功注册过。
        """
        raw = self._extract_header(msg, header, "")
        if not raw:
            return None
        m = re.search(rf'{re.escape(param)}\s*=\s*"?([^",]+)"?', raw, re.IGNORECASE)
        return m.group(1).strip() if m else None

    def _extract_via_branch(self, msg: str) -> str:
        for line in msg.splitlines():
            if line.lower().startswith("via:"):
                if "branch=" in line:
                    start = line.index("branch=") + 7
                    end = line.find(";", start)
                    if end == -1:
                        end = len(line)
                    return line[start:end]
        return make_branch()

    def _extract_from_tag(self, msg: str) -> str:
        for line in msg.splitlines():
            if line.lower().startswith("from:"):
                if "tag=" in line:
                    start = line.index("tag=") + 4
                    end = line.find(";", start)
                    if end == -1:
                        end = len(line)
                    return line[start:end].strip()
        return uuid.uuid4().hex[:8]

    def _extract_to_tag(self, msg: str) -> str:
        for line in msg.splitlines():
            if line.lower().startswith("to:"):
                if "tag=" in line:
                    start = line.index("tag=") + 4
                    end = line.find(";", start)
                    if end == -1:
                        end = len(line)
                    return line[start:end].strip()
        return ""

    def _extract_xml_value(self, body: str, tag: str) -> Optional[str]:
        try:
            root = ET.fromstring(body)
            for child in root.iter():
                if child.tag == tag:
                    return child.text
        except ET.ParseError:
            pass
        return None


# ---------------- CLI ----------------

def main():
    parser = argparse.ArgumentParser(
        description="GB28181 SIP Device Mock",
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--server", default="127.0.0.1:5060", help="GBServer SIP address (host:port)")
    parser.add_argument("--local-port", type=int, default=DEFAULT_PORT, help="local UDP port")
    parser.add_argument("--device-id", default="34020000001320000001", help="20-digit device ID")
    parser.add_argument("--device-name", default="MockCamera-01")
    parser.add_argument("--manufacturer", default="MockVendor")
    parser.add_argument("--model", default="MOCK-IPC-100")
    parser.add_argument("--firmware", default="1.0.0-mock")
    parser.add_argument("--channels", type=int, default=DEFAULT_CHANNELS)
    parser.add_argument("--username", default="admin")
    parser.add_argument("--password", default="admin123")
    parser.add_argument("--realm", default=None)
    parser.add_argument("--expires", type=int, default=3600)
    parser.add_argument("--auto-register", action="store_true", default=True)
    parser.add_argument("--no-auto-register", dest="auto_register", action="store_false")
    parser.add_argument("--auto-keepalive", type=int, default=30, help="keepalive interval seconds (0=off)")
    parser.add_argument(
        "--auto-alarm-secs", type=int, default=0,
        help="periodically send Alarm notifications every N seconds (0=off)",
    )
    parser.add_argument(
        "--send-rtp", action="store_true",
        help="收到 PLAY INVITE 后用 ffmpeg 合成 H264/PS 并按 RTP 推给平台"
             "（需要 ffmpeg；用于对真实 ZLMediaKit 做端到端媒体验证）",
    )
    parser.add_argument(
        "--video-send-port", type=int, default=10000,
        help="实时/回放/下载时设备发送 PS 流的本地 UDP 端口（200 OK 的 m=video 上报）",
    )
    parser.add_argument(
        "--auto-bye-secs", type=int, default=3,
        help="收到 INVITE 后自动挂断的秒数（0=不自动挂断，用于测试平台侧 BYE）",
    )
    parser.add_argument(
        "--keep-rtp-after-bye", action="store_true",
        help="收到 BYE 后继续推流（照常回 200 OK），模拟不认 BYE 的设备（需要 --send-rtp）",
    )
    parser.add_argument(
        "--rtp-stop-file", default=None,
        help="这个文件出现时停止发 RTP，对话与注册保持不变，模拟设备侧断流"
             "（用于验证平台的媒体丢失处理；需要 --send-rtp）",
    )
    parser.add_argument(
        "--rx-journal", default=None,
        help="把收到的每条 SIP 报文追加到这个文件（每条以 `<<< 毫秒` 起头），供运行脚本核对平台的应答",
    )
    parser.add_argument(
        "--sip-command-dir", default=None,
        help="这个目录里出现的 `*.sip` 文件按文件名顺序原样发给平台，发完改名 `.sent`"
             "（运行脚本借此编排设备侧的信令）",
    )
    parser.add_argument("--invite-status", type=int, default=200, choices=[200, 486, 503],
                        help="INVITE 的 SIP 应答状态；486/503 模拟设备拒绝")
    parser.add_argument(
        "--catalog-sum-num-override",
        type=int,
        default=0,
        help="目录应答里声明的总包数（0=按实际分页数）。"
        "设成比实际更大的值可验证平台侧「分页不完整」的超时收尾逻辑",
    )
    parser.add_argument("--log-level", default="INFO", choices=["DEBUG", "INFO", "WARNING", "ERROR"])
    parser.add_argument("--control-result", default="ok", choices=["ok", "reject", "silent"],
                        help="DeviceControl 设备层执行回执；silent 仍返回 SIP 200")
    parser.add_argument("--control-result-delay-ms", type=int, default=0,
                        help="发送设备层回执前延迟的毫秒数；超过平台等待预算可测试迟到回执")
    parser.add_argument("--control-result-repeats", type=int, default=1,
                        help="发送同一设备层回执的次数，用于重复回执测试")
    parser.add_argument("--config-result-delay-ms", type=int, default=0,
                        help="ConfigDownload 回执延迟，11000 可测试 15 秒等待预算")
    parser.add_argument("--preset-count", type=int, default=2,
                        help="PresetQuery 应答里的预置位个数（0 = 一个都没有）")
    parser.add_argument("--preset-query-delay-ms", type=int, default=0,
                        help="PresetQuery 应答延迟的毫秒数，可测试平台的等待预算")
    args = parser.parse_args()

    if args.control_result_delay_ms < 0 or args.config_result_delay_ms < 0 or not 1 <= args.control_result_repeats <= 3:
        parser.error("result delays must be >= 0 and control result repeats must be 1..3")

    log.setLevel(args.log_level)

    server_host, _, server_port = args.server.partition(":")
    server_addr = (server_host, int(server_port))

    cfg = DeviceConfig(
        device_id=args.device_id,
        device_name=args.device_name,
        manufacturer=args.manufacturer,
        model=args.model,
        firmware=args.firmware,
        channel_count=args.channels,
        username=args.username,
        password=args.password,
        realm=args.realm or realm_from_device_id(args.device_id),
        expires_secs=args.expires,
        auto_bye_secs=args.auto_bye_secs,
        catalog_sum_num_override=args.catalog_sum_num_override,
        invite_status=args.invite_status,
    )

    cfg.preset_count = args.preset_count
    cfg.preset_query_delay_ms = args.preset_query_delay_ms
    cfg.send_rtp = args.send_rtp
    cfg.rtp_stop_file = args.rtp_stop_file
    cfg.keep_rtp_after_bye = args.keep_rtp_after_bye
    cfg.rx_journal = args.rx_journal
    cfg.sip_command_dir = args.sip_command_dir
    cfg.video_send_port = args.video_send_port
    mock = SipDeviceMock(
        cfg, server_addr, args.local_port, args.auto_register, args.auto_keepalive,
        args.auto_alarm_secs,
        args.control_result, args.control_result_delay_ms, args.control_result_repeats,
        args.config_result_delay_ms,
    )

    async def run():
        await mock.start()
        stop = asyncio.Event()
        loop = asyncio.get_running_loop()
        for sig in (signal.SIGINT, signal.SIGTERM):
            loop.add_signal_handler(sig, stop.set)
        await stop.wait()
        log.info("Shutting down...")
        if mock.transport:
            mock.transport.close()

    try:
        asyncio.run(run())
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
