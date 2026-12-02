use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
#[error("Device rejected INVITE: {status} {reason}")]
pub struct InviteRejected {
    pub status: u16,
    pub reason: String,
}

/// 进程随机起点 + 原子递增，避免同秒内并发设备命令复用 SN。
pub(crate) fn next_sip_command_sn() -> u32 {
    static COUNTER: OnceLock<AtomicU32> = OnceLock::new();
    let counter = COUNTER.get_or_init(|| AtomicU32::new(rand::thread_rng().gen_range(1..u32::MAX)));
    loop {
        let sn = counter.fetch_add(1, Ordering::Relaxed);
        if sn != 0 {
            return sn;
        }
    }
}

fn build_device_control_xml(
    device_id: &str,
    channel_id: &str,
    cmd_type: &str,
    body: &str,
    sn: u32,
) -> String {
    let target = if channel_id.is_empty() {
        device_id
    } else {
        channel_id
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Control>
<CmdType>{}</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
{}
</Control>"#,
        cmd_type, sn, target, body
    )
}

#[cfg(test)]
mod device_control_sn_tests {
    use std::collections::HashSet;

    #[test]
    fn generated_command_serials_are_nonzero_and_unique() {
        let serials: HashSet<u32> = (0..10_000).map(|_| super::next_sip_command_sn()).collect();
        assert_eq!(serials.len(), 10_000);
        assert!(!serials.contains(&0));
    }

    #[test]
    fn confirmable_control_xml_keeps_channel_target_and_serial() {
        let xml = super::build_device_control_xml(
            "device-a",
            "channel-b",
            "DeviceControl",
            "<PTZCmd>01</PTZCmd>",
            123,
        );
        assert!(xml.contains("<SN>123</SN>"));
        assert!(xml.contains("<DeviceID>channel-b</DeviceID>"));
        assert!(!xml.contains("<DeviceID>device-a</DeviceID>"));
    }
}

use anyhow::Result;
use chrono::Utc;
use dashmap::DashMap;
use md5::{Digest, Md5};
use rand::Rng;
use tokio::net::UdpSocket;
use tokio::sync::{oneshot, Mutex, RwLock};

use crate::cascade::CascadeRegistrar;
use crate::config::SipConfig;
use crate::db::position_history as ph;
use crate::db::{
    device as db_device, platform as db_platform, platform_channel as db_platform_channel, Pool,
};
use crate::handlers::websocket::WsState;
use crate::sip::core::parser::Parser;
use crate::sip::core::{
    SipMessage, SipMethod, SipRequest, SipResponse, Transaction, TransactionManager, TransportInfo,
};
use crate::sip::gb28181::broadcast::{BroadcastManager, BroadcastSession};
use crate::sip::gb28181::cascade_forward::SendRtpManager;
use crate::sip::gb28181::catalog::{
    build_catalog_notify_body, CatalogSubscription, CatalogSubscriptionManager,
};
use crate::sip::gb28181::invite::SessionStatus;
use crate::sip::gb28181::invite_session::{
    build_invite_sdp, build_playback_sdp, InviteSession, InviteSessionManager, InviteSessionStatus,
    RequestTarget, SdpInfo, StreamType,
};
use crate::sip::gb28181::nat_helper::NatHelper;
use crate::sip::gb28181::ssrc::SsrcManager;
use crate::sip::gb28181::stream_reconnect::StreamReconnectManager;
use crate::sip::gb28181::talk::{build_talk_sdp as build_audio_sdp, TalkManager, TalkStatus};
use crate::sip::gb28181::{DeviceManager, SessionManager, XmlParser};
use crate::sip::transport::tcp::{TcpConnectionManager, TcpListener};
use crate::zlm::cleanup_queue;
use crate::zlm::ZlmClient;

/// CSeq 头 `N CANCEL` 里的序号；不是 CANCEL 或格式不对时为 None。
fn cancel_cseq_number(cseq: &str) -> Option<u32> {
    let mut parts = cseq.split_whitespace();
    let (number, method, rest) = (parts.next()?, parts.next()?, parts.next());
    if rest.is_some() || !method.eq_ignore_ascii_case("CANCEL") {
        return None;
    }
    number.parse().ok()
}

/// CANCEL 与 INVITE 最上层 Via 的 branch 相同，才算同一个事务（RFC 3261 §9.2）。
/// Via 里没有 branch 的老设备按整条 Via 原样比较。
fn same_invite_transaction(invite_via: &str, cancel_via: &str) -> bool {
    let branch = |value: &str| {
        crate::sip::core::header::ViaHeader::parse(value)
            .and_then(|via| via.branch().map(str::to_owned))
    };
    match (branch(invite_via), branch(cancel_via)) {
        (Some(invite), Some(cancel)) => invite == cancel,
        _ => invite_via.trim() == cancel_via.trim(),
    }
}

/// 起流失败后收回为它开的收流端口；ZLM 没关掉就留给后台重试。
async fn release_after_failed_start(zlm: &ZlmClient, stream_id: &str, port: u16) {
    if let Err(error) = zlm
        .close_rtp_server_eventually(stream_id, Some(port), cleanup_queue::AFTER_FAILED_START)
        .await
    {
        tracing::warn!(
            "start_live_stream: ZLM stream {} left open after a failed start, retried later: {}",
            stream_id,
            error
        );
    }
}

/// 新注册设备的默认**流模式**（平台拉媒体流时用的传输模式）。
///
/// GB28181 的默认是 UDP，播放侧也是这么兜底的
/// （`device.transport.or(device.stream_mode).unwrap_or("UDP")`），
/// 所以这里保持一致 —— 「流模式」列显示的就是平台实际会用的模式。
const DEFAULT_STREAM_MODE: &str = "UDP";

/// GB28181 回放控制命令
///
/// SipServer::send_playback_control 的入参类型。
/// 不同命令对应 DeviceControl/PlayBackCtrl 下不同的子字段。
#[derive(Debug, Clone, PartialEq)]
pub enum PlaybackControlCmd {
    /// 启动回放
    Play,
    /// 暂停
    Pause,
    /// 恢复
    Resume,
    /// 停止
    Stop,
    /// 跳转到指定时间（RFC 3339 或 YYYY-MM-DDTHH:MM:SS）
    Seek { seek_time: String },
    /// 倍速（1.0 / 2.0 / 4.0 / 8.0 / 0.5 / 0.25）
    Scale { speed: f64 },
}

/// 按 GB28181 规范构造 PlayBackCtrl 设备控制 XML。
/// 抽出为纯函数便于单测，覆盖 6 种命令的 XML 拼装。
/// 构造 GB28181 **历史视频回放控制**的 MANSRTSP 报文。
///
/// 国标（GB/T 28181-2016 §9.10）规定回放控制走 SIP INFO，`Content-Type`
/// 必须是 `Application/MANSRTSP`，正文是 RTSP 风格的控制命令：
///
/// | 控制 | 方法 | 附加头 |
/// |------|------|--------|
/// | 播放/恢复 | `PLAY` | — |
/// | 暂停 | `PAUSE` | — |
/// | 停止 | `TEARDOWN` | — |
/// | 拖动 | `PLAY` | `Range: npt=<秒>-` |
/// | 倍速 | `PLAY` | `Scale: <倍率>` |
///
/// # 为什么单独抽出来
///
/// 此前回放控制用的是 `build_playback_control_xml`（`<Control><CmdType>DeviceControl`
/// 的 **MANSCDP** 报文）——那是"设备控制"（云台/报警/录像）的报文族，
/// 与回放控制完全不同。设备收到 MANSCDP 的 INFO 只会当作无法识别的控制命令，
/// **暂停/继续/拖动/倍速全都不会生效**，而平台侧返回的是 success。
pub(crate) fn build_playback_control_mansrtsp(
    cmd: &PlaybackControlCmd,
    cseq: u32,
) -> Result<String> {
    let (method, extra) = match cmd {
        PlaybackControlCmd::Play | PlaybackControlCmd::Resume => ("PLAY", String::new()),
        PlaybackControlCmd::Pause => ("PAUSE", String::new()),
        PlaybackControlCmd::Stop => ("TEARDOWN", String::new()),
        PlaybackControlCmd::Seek { seek_time } => {
            // 国标 Range 用 npt（秒）。入参可能是 RFC3339、`HH:MM:SS` 或纯秒数。
            let npt =
                seek_time_to_npt(seek_time).ok_or_else(|| anyhow::anyhow!("无效的回放定位时间"))?;
            ("PLAY", format!("Range: npt={}-\r\n", npt))
        }
        PlaybackControlCmd::Scale { speed } => ("PLAY", format!("Scale: {}\r\n", speed)),
    };
    Ok(format!(
        "{} RTSP/1.0\r\nCSeq: {}\r\n{}",
        method, cseq, extra
    ))
}

/// 把回放定位时间换算成 MANSRTSP `Range: npt=` 需要的秒数。
///
/// 支持：纯秒数、`HH:MM:SS`、`YYYY-MM-DDTHH:MM:SS`（按当日 00:00:00 起算）。
/// 无法识别或不合法时拒绝，避免误跳到开头。
fn seek_time_to_npt(seek_time: &str) -> Option<f64> {
    let t = seek_time.trim();
    if let Ok(secs) = t.parse::<f64>() {
        return (secs.is_finite() && secs >= 0.0).then_some(secs);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        use chrono::Timelike;
        return Some((dt.hour() * 3600 + dt.minute() * 60 + dt.second()) as f64);
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S") {
        use chrono::Timelike;
        return Some((dt.hour() * 3600 + dt.minute() * 60 + dt.second()) as f64);
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S") {
        use chrono::Timelike;
        return Some((dt.hour() * 3600 + dt.minute() * 60 + dt.second()) as f64);
    }
    let parts: Vec<&str> = t.split(':').collect();
    if parts.len() == 3 {
        if let (Ok(h), Ok(m), Ok(s)) = (
            parts[0].parse::<u32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<f64>(),
        ) {
            if m < 60 && s.is_finite() && (0.0..60.0).contains(&s) {
                return Some(h as f64 * 3600.0 + m as f64 * 60.0 + s);
            }
        }
    }
    None
}

/// **遗留参考实现**：回放控制早就不用它了。
///
/// 现在回放控制走 [`build_playback_control_mansrtsp`]（MANSRTSP 报文）——
/// 本函数生成的是 `<Control><CmdType>DeviceControl>` 的 **MANSCDP** 报文，
/// 那是"设备控制"（云台/报警/录像）的报文族，设备收到只会当成无法识别的控制命令，
/// **暂停/继续/拖动/倍速全都不会生效**，而平台侧还返回 success。
///
/// 生产代码已无调用点（`grep` 确认），只被本文件的格式断言测试引用，
/// 因此门在 `cfg(test)` 上 —— 留着它是为了把"当年长什么样"钉住，
/// 同时不让它以死代码的身份进入生产构建（否则会触发 dead_code 警告）。
#[cfg(test)]
pub(crate) fn build_playback_control_xml(
    cmd: &PlaybackControlCmd,
    device_id: &str,
    channel_id: &str,
    sn: i64,
) -> String {
    let (inner, simple) = match cmd {
        PlaybackControlCmd::Play => ("Play".to_string(), true),
        PlaybackControlCmd::Pause => ("Pause".to_string(), true),
        PlaybackControlCmd::Resume => ("Resume".to_string(), true),
        PlaybackControlCmd::Stop => ("Stop".to_string(), true),
        PlaybackControlCmd::Seek { seek_time } => (
            format!(
                r#"<SeekTime>{}</SeekTime><PlayBackCmd>Seek</PlayBackCmd>"#,
                seek_time
            ),
            false,
        ),
        PlaybackControlCmd::Scale { speed } => (
            format!(
                r#"<Scale>{}</Scale><PlayBackCmd>Scale</PlayBackCmd>"#,
                speed
            ),
            false,
        ),
    };

    if simple {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Control>
<CmdType>DeviceControl</CmdType>
<SN>{sn}</SN>
<DeviceID>{device_id}</DeviceID>
<PlayBackCtrl>
<ChannelID>{channel_id}</ChannelID>
<PlayBackCmd>{inner}</PlayBackCmd>
</PlayBackCtrl>
</Control>"#
        )
    } else {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Control>
<CmdType>DeviceControl</CmdType>
<SN>{sn}</SN>
<DeviceID>{device_id}</DeviceID>
<PlayBackCtrl>
<ChannelID>{channel_id}</ChannelID>
{inner}
</PlayBackCtrl>
</Control>"#
        )
    }
}
/// 构造 GB28181 的 10 位 SSRC：`1 位类型 + 5 位域标识 + 4 位序号`。
///
/// 类型前缀（国标）：`0` 实时点播 / `1` 回放 / `2` 下载 / `3` 广播 / `4` 对讲。
/// 域标识取 SIP 域标识的第 4~8 位（即
/// `sipDomain.substring(3, 8)`）。
///
/// **不能**用「类型位 + 设备号前 9 位」：设备号以 `3402` 开头时，类型位 `4`
/// （对讲/广播）会得到 `4340200000` = 4,340,200,000 > `u32::MAX`
/// （4,294,967,295），RTP 头根本装不下 —— 实测 `y=` 发的是 4340200000，
/// 而平台实际发出的 RTP 包里 SSRC 只能是回落值 4000000000，两者不一致。
/// 域标识取第 4~8 位（`3402000000` → `20000`）后，1 位类型 + 5 位域 + 4 位序号
/// 恒小于 2^32（4.2 亿级），`y=`、`Subject`、ZLM `ssrc` 参数与 RTP 包头得以统一。
fn build_ssrc(prefix: u8, device_id: &str) -> String {
    let domain = ssrc_domain_part(device_id);
    // 4 位序号：取设备号后 4 位数字，保证同一设备稳定、不同设备基本不冲突。
    // 需要严格唯一的场景（级联 startSendRtp，ZLM 按 ssrc 选流）走
    // `SsrcManager::try_allocate`（自增计数器 + 占用表）。
    let digits: String = device_id.chars().filter(|c| c.is_ascii_digit()).collect();
    let tail: String = if digits.len() >= 4 {
        digits[digits.len() - 4..].to_string()
    } else {
        format!("{:0>4}", digits)
    };
    let ssrc = format!("{}{}{}", prefix, domain, tail);
    // 防御：任何输入下都必须能被 u32 表示，否则宁可给出确定性的合法值。
    match ssrc.parse::<u32>() {
        Ok(_) => ssrc,
        Err(_) => {
            let fallback = format!("{}{:0<5}{:0>4}", prefix, "0", "0");
            debug_assert!(fallback.parse::<u32>().is_ok());
            fallback
        }
    }
}

/// SSRC 的 5 位域标识：SIP 域标识的第 4~8 位（`sipDomain.substring(3, 8)`）。
///
/// `3402000000` → `20000`；长度不足 8 时退化为前 5 位并按需左补 0。
pub(crate) fn ssrc_domain_part(sip_id: &str) -> String {
    let raw: String = sip_id.chars().filter(|c| c.is_ascii_digit()).collect();
    let part: String = if raw.len() >= 8 {
        raw.chars().skip(3).take(5).collect()
    } else {
        raw.chars().take(5).collect()
    };
    format!("{:0<5}", part)
}

/// 实时点播 SSRC（前缀 0）。
pub(crate) fn build_play_ssrc(device_id: &str) -> String {
    build_ssrc(0, device_id)
}

fn new_playback_call_id(device_id: &str) -> String {
    format!("playback_{}_{}", device_id, uuid::Uuid::new_v4().simple())
}

/// 下载 SSRC（前缀 2）。
pub(crate) fn build_download_ssrc(device_id: &str) -> String {
    build_ssrc(2, device_id)
}

/// 语音广播/对讲 SSRC（前缀 4）。
pub(crate) fn build_audio_ssrc(device_id: &str) -> String {
    build_ssrc(4, device_id)
}

/// 构造下载 INVITE 的 Subject 头：
/// `<local_id>:<channel_id>,<local_id>:<ssrc>`，其中 ssrc 来自 `build_download_ssrc`。
/// **设备侧**邀请（实时/回放/下载/对讲/广播）的 `Subject` 头：
/// `<通道编码>:<SSRC>,<本级编码>:0`。
///
/// 这是唯一实现：`channelId:ssrc,sipConfig.getId():0` 就是这个形态。
/// 此前 6 处各自拼串，其中 4 处把通道与本级写反、SSRC 段放了通道编码。
pub(crate) fn build_device_invite_subject(channel_id: &str, ssrc: &str, local_id: &str) -> String {
    format!("{}:{},{}:0", channel_id, ssrc, local_id)
}

/// **平台侧**（向级联上级发起）邀请的 `Subject` 头：
/// `<本级来源编码>:<SSRC>,<目标通道编码>:0`
/// （即 `sourceId:ssrc,channelId:0`）。
pub(crate) fn build_platform_invite_subject(
    local_source_id: &str,
    ssrc: &str,
    channel_id: &str,
) -> String {
    format!("{}:{},{}:0", local_source_id, ssrc, channel_id)
}

pub(crate) fn build_download_subject(local_id: &str, channel_id: &str) -> String {
    let ssrc = build_download_ssrc(local_id);
    // 与回放/实时一致（下载同样走回放邀请路径）：
    // `<通道编码>:<SSRC>,<本级编码>:0`。
    // 此前是 `<本级>:<通道>,<本级>:<ssrc>`，前两段与国标都不同。
    format!("{}:{},{}:0", channel_id, ssrc, local_id)
}

/// GB28181 RecordInfo 响应里 Item 的解析结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordInfoItem {
    pub device_id: Option<String>,
    pub name: Option<String>,
    pub file_path: Option<String>,
    pub address: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub secrecy: Option<String>,
    pub kind: Option<String>,
}

/// 从单条 `<Item>...</Item>` XML 片段解析字段。
/// 用 `extract_tag` 风格的字符串扫描，避开 XmlParser::parse_fields 的嵌套缺陷。
fn parse_record_item(xml: &str) -> RecordInfoItem {
    RecordInfoItem {
        device_id: extract_tag_text(xml, "DeviceID"),
        name: extract_tag_text(xml, "Name"),
        file_path: extract_tag_text(xml, "FilePath"),
        address: extract_tag_text(xml, "Address"),
        start_time: extract_tag_text(xml, "StartTime"),
        end_time: extract_tag_text(xml, "EndTime"),
        secrecy: extract_tag_text(xml, "Secrecy"),
        kind: extract_tag_text(xml, "Type"),
    }
}

/// 从 RecordInfo 响应 XML 中提取所有 `<Item>...</Item>` 节点。
/// 多包聚合由调用方用 `ResponseRouter::accumulate_record_info` 完成，
/// 这里只负责从单个完整 buffer 里拆 Item。
pub fn parse_record_info_items(xml: &str) -> Vec<RecordInfoItem> {
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some(begin) = xml[cursor..].find("<Item>") {
        let abs = cursor + begin;
        if let Some(end) = xml[abs..].find("</Item>") {
            let item_end = abs + end + "</Item>".len();
            out.push(parse_record_item(&xml[abs..item_end]));
            cursor = item_end;
        } else {
            break;
        }
    }
    out
}

/// 提取 `<TAG>value</TAG>` 文本，找不到返回 None。
fn extract_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)? + s;
    let value = &xml[s..e];
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 从 `To` / `From` 头里取出 `tag=` 参数值。
///
/// 形如 `<sip:34020000001320000001@10.0.0.9:5060>;tag=abc123` → `Some("abc123")`。
/// 参数名大小写不敏感（RFC 3261 头参数名不区分大小写），值允许带引号。
/// 没有 tag 时返回 `None`（首个 200 OK 之前的响应本来就没有对端 tag）。
fn extract_sip_tag(header: &str) -> Option<String> {
    for part in header.split(';').skip(1) {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("tag") {
            continue;
        }
        let v = v.trim().trim_matches('"').trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

use crate::sip::gb28181::catalog_sync::CatalogSyncManager;
use crate::sip::gb28181::device_commander::DeviceCommander;
use crate::sip::gb28181::media_waiter::{MediaWaitResult, MediaWaiterManager};
use crate::sip::gb28181::pending_request::PendingRequestManager;
use crate::sip::gb28181::register_nonce::RegistrationIngress;
use crate::sip::gb28181::subscription_lifecycle::SubscriptionLifecycle;

/// Keep header field boundaries and wire order; do not split quoted commas.
fn playback_response_routing_headers(
    resp: &SipResponse,
) -> Option<crate::sip::gb28181::invite_session::SipRoutingHeaders> {
    if resp.ordered_headers.is_empty() {
        return None;
    }
    let mut contacts = Vec::new();
    let mut record_routes = Vec::new();
    for (name, value) in &resp.ordered_headers {
        match name.as_str() {
            "contact" | "m" => contacts.push(value.clone()),
            "record-route" => record_routes.push(value.clone()),
            _ => {}
        }
    }
    Some(crate::sip::gb28181::invite_session::SipRoutingHeaders {
        contacts,
        record_routes,
    })
}

async fn select_playback_dialog(
    manager: &InviteSessionManager,
    device_id: &str,
    channel_id: &str,
    call_id: Option<&str>,
) -> Result<InviteSession> {
    let session = match call_id {
        Some(id) => manager.get(id).await,
        None => {
            manager
                .get_latest_by_device_channel_type(device_id, channel_id, StreamType::Playback)
                .await
        }
    };
    match session {
        Some(session)
            if session.device_id == device_id
                && session.channel_id == channel_id
                && session.stream_type == StreamType::Playback
                && session.status == InviteSessionStatus::Active
                && session
                    .local_tag
                    .as_deref()
                    .is_some_and(|tag| !tag.is_empty())
                && session
                    .remote_tag
                    .as_deref()
                    .is_some_and(|tag| !tag.is_empty()) =>
        {
            Ok(session)
        }
        _ => Err(anyhow::anyhow!(
            "没有可用的回放 SIP 对话：设备 {} 通道 {} Call-ID {:?}",
            device_id,
            channel_id,
            call_id
        )),
    }
}

/// pending 登记的撤销守卫（作用域内析构即撤销）。
///
/// 用于"登记了回执、但还没等到回执"这段生命周期：函数提前返回或 future 被
/// drop（客户端断开）时，pending 会被撤销，而不是一直挂到过期清理。
struct PendingDropGuard<'a> {
    manager: &'a Arc<PendingRequestManager>,
    call_id: String,
    armed: bool,
}

impl PendingDropGuard<'_> {
    /// 解除武装：pending 的生命周期交给调用方继续负责。
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingDropGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.manager.cancel(&self.call_id);
        }
    }
}

/// 回放 INVITE 的对话标识。它先于开端口、发 INVITE 这些对外副作用生成，
/// 恢复日志因此可以写在它们之前。
pub struct PreparedPlaybackInvite {
    pub call_id: String,
    pub local_tag: String,
    pub device_addr: SocketAddr,
    /// INVITE 的 `y=` 所用的回放 SSRC；登记对话时转交会话持有。
    pub ssrc: crate::sip::gb28181::ssrc::SsrcLease,
}

/// 录像下载对话的标识，由 [`SipServer::prepare_download_invite`] 在任何对外副作用之前
/// 生成，恢复日志里记的就是 INVITE 实际用的值。
pub struct PreparedDownloadInvite {
    pub call_id: String,
    pub local_tag: String,
    pub device_addr: SocketAddr,
    /// INVITE 的 `y=` 所用的下载 SSRC（十进制字符串）。它是按本级编号算出的常量，
    /// 不占编号，所以没有回放那样的租约。
    pub ssrc: String,
}

/// Cleanup owned SIP state if an outbound INVITE future is dropped mid-flight.
struct OutboundInviteGuard {
    call_id: String,
    sessions: Arc<SessionManager>,
    invites: Arc<InviteSessionManager>,
    pending: Arc<DashMap<String, oneshot::Sender<SipResponse>>>,
    media_waiter: Option<Arc<MediaWaiterManager>>,
    socket: Arc<RwLock<Option<Arc<UdpSocket>>>>,
    config: Arc<SipConfig>,
    armed: bool,
}

impl Drop for OutboundInviteGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let call_id = self.call_id.clone();
        let sessions = self.sessions.clone();
        let invites = self.invites.clone();
        let pending = self.pending.clone();
        let media_waiter = self.media_waiter.clone();
        let socket = self.socket.clone();
        let config = self.config.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(ctx) = sessions.get(&call_id).await {
                    if ctx.via_header.is_some() {
                        sessions.remember_rejected(ctx).await;
                    }
                }
                pending.remove(&call_id);
                if let Some(waiter) = media_waiter {
                    waiter.cancel_by_call_id(&call_id);
                }
                if let Some(invite) = invites.get(&call_id).await {
                    if invite.status == InviteSessionStatus::Active {
                        if let (Some(tag), Some(socket)) =
                            (invite.remote_tag.as_deref(), socket.read().await.clone())
                        {
                            let mut response = SipResponse::new(200);
                            response.headers.insert("call-id".into(), call_id.clone());
                            response
                                .headers
                                .insert("cseq".into(), cseq_header(invite.invite_cseq, "INVITE"));
                            response.headers.insert(
                                "to".into(),
                                format!(
                                    "<sip:{}@{}:{}>;tag={}",
                                    invite.channel_id,
                                    invite.peer_addr.ip(),
                                    invite.peer_addr.port(),
                                    tag
                                ),
                            );
                            handle_abandoned_invite_200(&response, &sessions, &socket, &config)
                                .await;
                        }
                    }
                }
                sessions.remove(&call_id).await;
                invites.remove(&call_id).await;
            });
        }
    }
}

async fn handle_abandoned_invite_200(
    resp: &SipResponse,
    sessions: &SessionManager,
    socket: &UdpSocket,
    config: &SipConfig,
) -> bool {
    let call_id = resp
        .headers
        .get("call-id")
        .map(String::as_str)
        .unwrap_or("");
    let Some(ctx) = sessions.rejected_context(call_id).await else {
        return false;
    };
    let (Some(from), Some(number), Some(peer), Some(to)) = (
        ctx.from_header.as_deref(),
        ctx.cseq_num,
        ctx.device_addr,
        resp.headers.get("to"),
    ) else {
        return false;
    };
    if resp.headers.get("cseq") != Some(&cseq_header(number, "INVITE")) {
        return true;
    }
    let uri = format!("sip:{}@{}:{}", ctx.channel_id, peer.ip(), peer.port());
    let via = format!(
        "SIP/2.0/UDP {}:{};branch={};rport",
        config.ip,
        config.port,
        generate_branch()
    );
    let ack = Parser::generate_ack(&uri, &via, from, to, call_id, &cseq_header(number, "ACK"));
    if let Err(error) =
        crate::sip::transport::tcp::send_sip_out(socket, peer, &ack, config.local_sip_address())
            .await
    {
        tracing::warn!(%call_id, "发送迟到应答 ACK 失败: {}", error);
        return true;
    }
    if sessions.claim_late_bye(call_id).await {
        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            config.ip,
            config.port,
            generate_branch()
        );
        let seq = cseq_header(number.saturating_add(1), "BYE");
        let bye = Parser::generate_request(
            "BYE",
            &uri,
            &[
                ("Via", &via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", &seq),
                ("Max-Forwards", "70"),
            ],
            None,
        );
        if let Err(error) =
            crate::sip::transport::tcp::send_sip_out(socket, peer, &bye, config.local_sip_address())
                .await
        {
            tracing::warn!(%call_id, "发送迟到对话 BYE 失败: {}", error);
            sessions.unclaim_late_bye(call_id).await;
        }
    }
    true
}

pub struct SipServer {
    config: Arc<SipConfig>,
    device_manager: Arc<DeviceManager>,
    session_manager: Arc<SessionManager>,
    invite_session_manager: Arc<InviteSessionManager>,
    /// 保证并发回放控制按预留的 CSeq 顺序发出。
    playback_control_send_lock: Mutex<()>,
    talk_manager: Arc<TalkManager>,
    /// Phase 3.5: 语音广播会话管理（设备 → 多个客户端）
    broadcast_manager: Arc<BroadcastManager>,
    catalog_subscription_manager: Arc<CatalogSubscriptionManager>,
    transaction_manager: Arc<TransactionManager>,
    socket: Arc<RwLock<Option<Arc<UdpSocket>>>>,
    tcp_enabled: bool,
    tcp_listener: Arc<RwLock<Option<TcpListener>>>,
    tcp_connection_manager: Arc<TcpConnectionManager>,
    pool: Pool,
    zlm_client: Option<Arc<ZlmClient>>,
    ws_state: Option<Arc<WsState>>,
    pending_invites: Arc<DashMap<String, oneshot::Sender<SipResponse>>>,
    ssrc_manager: Arc<SsrcManager>,
    /// Quarantined playback SSRCs, released when their journal row is deleted.
    restored_playback_ssrcs: RetainedPlaybackSsrcs,
    stream_reconnect_manager: Arc<StreamReconnectManager>,
    nat_helper: Arc<NatHelper>,
    cascade_registrar: Option<Arc<CascadeRegistrar>>,
    pending_request_manager: Arc<PendingRequestManager>,
    /// Phase 1: 业务层命令发送器（query_device_info/status 等），封装 PendingRequest 使用
    device_commander: Arc<DeviceCommander>,
    media_waiter_manager: Arc<MediaWaiterManager>,
    send_rtp_manager: Arc<SendRtpManager>,
    /// 目录同步会话（分页聚合 + 完成状态）。
    /// 此前该模块（331 行）只有 `pub use` 再无任何调用者。
    catalog_sync_manager: Arc<CatalogSyncManager>,
    /// Phase 2 R6: 订阅生命周期（变活代码）— 后台续订 + R3 退避
    subscription_lifecycle: Arc<SubscriptionLifecycle>,
    /// Phase 2 R3: per-device 续订失败计数（dashmap for concurrent access）
    renewal_failures: Arc<DashMap<String, u32>>,
    /// SQLite 模式下设备数量上限；PG/MySQL 后端忽略
    sqlite_max_devices: Option<usize>,
    /// Unowned RTP may only be reclaimed when the operator declares one node.
    single_node_mode: bool,
}

type RetainedPlaybackSsrcs = std::sync::Arc<
    std::sync::Mutex<std::collections::HashMap<String, crate::sip::gb28181::ssrc::SsrcLease>>,
>;

/// Delete the journal row of a playback dialog that is over, and release the
/// SSRC quarantined for it. Returns false when the row is still needed: rows
/// for established dialogs (`active` / `cleanup_pending`) go with the dialog,
/// while a row whose dialog was never established is left to its start request
/// or to the recovery loop, which delete it after local cleanup.
async fn settle_playback_journal(
    pool: &Pool,
    retained: &RetainedPlaybackSsrcs,
    stream_id: &str,
) -> bool {
    let settled = match crate::db::playback_recovery::get(pool, stream_id).await {
        Ok(Some(record)) if matches!(record.state.as_str(), "active" | "cleanup_pending") => {
            match crate::db::playback_recovery::delete(pool, stream_id).await {
                Ok(()) => {
                    tracing::info!(
                        stream = %stream_id,
                        call_id = %record.call_id,
                        "回放对话已结束，恢复日志已删除"
                    );
                    true
                }
                Err(error) => {
                    tracing::error!(%stream_id, "删除回放恢复日志失败，记录保留待恢复循环处理: {}", error);
                    false
                }
            }
        }
        Ok(_) => false,
        Err(error) => {
            tracing::error!(%stream_id, "读取回放恢复日志失败: {}", error);
            false
        }
    };
    if settled {
        retained
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(stream_id);
    }
    settled
}

/// Delete the journal row of a playback whose dialog was never established.
/// Returns false when the row records an established dialog.
async fn discard_unestablished_playback_journal(
    pool: &Pool,
    retained: &RetainedPlaybackSsrcs,
    stream_id: &str,
) -> bool {
    match crate::db::playback_recovery::get(pool, stream_id).await {
        Ok(Some(record)) if record.state == "inviting" => {
            match crate::db::playback_recovery::delete(pool, stream_id).await {
                Ok(()) => {
                    retained
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(stream_id);
                    true
                }
                Err(error) => {
                    tracing::error!(%stream_id, "删除未建立对话的回放恢复日志失败: {}", error);
                    false
                }
            }
        }
        Ok(Some(_)) => false,
        Ok(None) => true,
        Err(error) => {
            tracing::error!(%stream_id, "读取回放恢复日志失败: {}", error);
            false
        }
    }
}

/// 读取这条回放的日志行，并把它推进到对话当前的状态。
///
/// 对话已建立而日志还停在 `inviting`（收到 200 OK 之后、调用方被取消）时先推进
/// 日志：接下来这次请求的 CSeq 才能落库。不属于这条对话的行视为没有。
async fn load_playback_journal(
    pool: &Pool,
    stream_id: &str,
    call_id: &str,
    remote_tag: Option<&str>,
) -> sqlx::Result<Option<crate::db::playback_recovery::RecoveryRecord>> {
    let Some(record) = crate::db::playback_recovery::get(pool, stream_id).await? else {
        return Ok(None);
    };
    if record.call_id != call_id {
        return Ok(None);
    }
    if record.state == "inviting" {
        if let Some(remote_tag) = remote_tag.filter(|tag| !tag.is_empty()) {
            crate::db::playback_recovery::activate_dialog(pool, stream_id, remote_tag).await?;
        }
    }
    Ok(Some(record))
}

impl crate::config::SipConfig {
    /// 本级的 SIP 地址（UDP 与 TCP 端口），出站请求选 TCP 传输时据此改写 Via 与 Contact。
    pub(crate) fn local_sip_address(&self) -> crate::sip::transport::tcp::LocalSipAddress<'_> {
        crate::sip::transport::tcp::LocalSipAddress {
            ip: self.ip.as_str(),
            udp_port: self.port,
            tcp_port: self.tcp_port,
        }
    }
}

/// 处理一个 SIP 包要用到的全部依赖，UDP 与 TCP 两条收包路径共用。
///
/// 此前这 20 项以位置参数逐层透传：`handle_tcp_connection` 25 个、`process_tcp_message`
/// 24 个、`handle_packet` 23 个，再到 `handle_request` / `handle_response`。加一个依赖要改
/// 五处签名与三处调用；几个 `Arc<DashMap<..>>` 挨在一起，顺序错一位编译器也发现不了。
/// 现在每个包任务整体克隆一次上下文（此前是每个包 21 个变量各克隆一次）。
#[derive(Clone)]
struct PacketContext {
    config: Arc<SipConfig>,
    device_manager: Arc<DeviceManager>,
    session_manager: Arc<SessionManager>,
    invite_session_manager: Arc<InviteSessionManager>,
    talk_manager: Arc<TalkManager>,
    catalog_subscription_manager: Arc<CatalogSubscriptionManager>,
    zlm_client: Option<Arc<ZlmClient>>,
    pool: Pool,
    socket: Arc<UdpSocket>,
    ws_state: Option<Arc<WsState>>,
    pending_request_manager: Arc<PendingRequestManager>,
    pending_invites: Arc<DashMap<String, oneshot::Sender<SipResponse>>>,
    cascade_registrar: Option<Arc<CascadeRegistrar>>,
    send_rtp_manager: Arc<SendRtpManager>,
    subscription_lifecycle:
        Option<Arc<crate::sip::gb28181::subscription_lifecycle::SubscriptionLifecycle>>,
    renewal_failures: Arc<DashMap<String, u32>>,
    sqlite_max_devices: Option<usize>,
    media_waiter_manager: Arc<MediaWaiterManager>,
    transaction_manager: Arc<TransactionManager>,
    catalog_sync_manager: Arc<CatalogSyncManager>,
}

impl SipServer {
    #[cfg(test)]
    pub(crate) fn test_playback_lease(
        &self,
        device: &str,
        channel: &str,
    ) -> Option<crate::sip::gb28181::ssrc::SsrcLease> {
        self.ssrc_manager.try_lease(device, channel, "playback")
    }

    pub(crate) fn database_pool(&self) -> &Pool {
        &self.pool
    }

    /// 测试用：不起 SIP 收包循环，直接把设备的最终应答交给还在等待的 INVITE。
    /// 没有在等这条应答的 INVITE 时返回 false。
    #[cfg(test)]
    pub(crate) fn answer_pending_invite(&self, call_id: &str, response: SipResponse) -> bool {
        self.pending_invites
            .remove(call_id)
            .is_some_and(|(_, sender)| sender.send(response).is_ok())
    }

    /// Reserve every journaled playback SSRC before the server accepts new calls.
    ///
    /// A number that cannot be reserved (invalid, or two rows claiming the same
    /// one) is logged and its row kept; the row is still cleaned up by recovery.
    /// Failing startup here would turn one inconsistent row into an unbootable
    /// service now that every playback has a row.
    pub async fn restore_playback_ssrcs(&mut self) -> Result<usize> {
        let records = crate::db::playback_recovery::list_retained(&self.pool).await?;
        let mut leases = std::collections::HashMap::with_capacity(records.len());
        let mut conflicts = Vec::new();
        for record in &records {
            // 下载的 SSRC 是常量，不占编号，没有可预留的。
            if record.stream_type == crate::db::playback_recovery::DOWNLOAD {
                continue;
            }
            match self.ssrc_manager.try_restore_lease(
                &record.ssrc,
                &record.device_id,
                &record.channel_id,
                "playback",
            ) {
                Some(lease) => {
                    leases.insert(record.stream_id.clone(), lease);
                }
                None => conflicts.push(record),
            }
        }
        for record in &conflicts {
            tracing::error!(
                stream = %record.stream_id,
                call_id = %record.call_id,
                ssrc = %record.ssrc,
                "回放 SSRC 无法预留（编号无效或与另一条记录相同）；该记录仍会按日志清理，编号保持隔离"
            );
        }
        if !conflicts.is_empty() {
            tracing::error!(
                conflicts = conflicts.len(),
                "待恢复回放日志中有无法预留的 SSRC，详见上方逐条记录"
            );
        }
        let count = leases.len();
        *self
            .restored_playback_ssrcs
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = leases;
        Ok(count)
    }

    fn install_playback_journal_sink(&self) {
        let pool = self.pool.clone();
        let retained = self.restored_playback_ssrcs.clone();
        self.invite_session_manager
            .set_termination_sink(Arc::new(move |session| {
                // 回放与录像下载都写恢复日志；对话结束时日志行随之删除。
                if !matches!(
                    session.stream_type,
                    StreamType::Playback | StreamType::Download
                ) {
                    return;
                }
                let Some(stream_id) = session.zlm_stream_id.clone() else {
                    return;
                };
                let pool = pool.clone();
                let retained = retained.clone();
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        settle_playback_journal(&pool, &retained, &stream_id).await;
                    });
                }
            }));
    }

    /// Delete the journal row of a playback whose dialog was never established.
    /// Returns false when the row records an established dialog.
    pub(crate) async fn discard_unestablished_playback_journal(&self, stream_id: &str) -> bool {
        let retained = self.restored_playback_ssrcs.clone();
        discard_unestablished_playback_journal(&self.pool, &retained, stream_id).await
    }

    /// Delete the journal row of a playback dialog that is over, and release the
    /// SSRC quarantined for it. Returns false when the row is still needed.
    pub(crate) async fn settle_playback_journal(&self, stream_id: &str) -> bool {
        settle_playback_journal(&self.pool, &self.restored_playback_ssrcs, stream_id).await
    }

    /// Advance a playback's journal to `active` and save what rebuilding the
    /// dialog needs. Called on the 200 OK path and again by the cleanup guard
    /// when the start was cancelled, so every step is safe to repeat.
    pub(crate) async fn journal_playback_dialog(&self, call_id: &str, stream_id: &str) -> bool {
        let Some(dialog) = self.invite_session_manager.get(call_id).await else {
            return false;
        };
        let Some(remote_tag) = dialog.remote_tag.clone().filter(|tag| !tag.is_empty()) else {
            return false;
        };
        let pool = self.database_pool();
        match crate::db::playback_recovery::activate_dialog(pool, stream_id, &remote_tag).await {
            Ok(true) => {
                if let Err(error) =
                    crate::db::playback_recovery::set_media_port(pool, stream_id, dialog.media_port)
                        .await
                {
                    tracing::warn!(%call_id, %stream_id, "回填回放收流端口失败: {}", error);
                }
            }
            Ok(false) => {}
            Err(error) => {
                tracing::error!(%call_id, %stream_id, "推进回放恢复日志失败，该对话重启后可能无法通知设备: {}", error);
            }
        }
        if let Some(headers) = dialog.original_routing_headers.as_ref() {
            if let Some(routing) = crate::sip::gb28181::recovery_routing::safe_routing(headers) {
                match crate::db::playback_recovery::get_safe_routing(pool, stream_id).await {
                    Ok(None) => {
                        if let Err(error) = crate::db::playback_recovery::insert_safe_routing(
                            pool, stream_id, &routing,
                        )
                        .await
                        {
                            tracing::error!(%call_id, %stream_id, "持久化回放路由信息失败: {}", error);
                        }
                    }
                    Ok(Some(_)) => {}
                    Err(error) => {
                        tracing::warn!(%call_id, %stream_id, "读取回放路由信息失败: {}", error);
                    }
                }
            } else {
                tracing::warn!(%call_id, %stream_id, "回放路由包含不支持或不安全的字段，未保存路由信息");
            }
        }
        if let (Some(peer), Some(transport)) = (
            dialog.actual_signaling_peer,
            dialog.signaling_transport.as_ref(),
        ) {
            match crate::db::playback_recovery::get_observed_route(pool, stream_id).await {
                Ok(None) => {
                    let route = crate::db::playback_recovery::ObservedRoute {
                        stream_id: stream_id.to_string(),
                        peer_addr: peer.to_string(),
                        transport: transport.clone(),
                    };
                    if let Err(error) =
                        crate::db::playback_recovery::insert_observed_route(pool, &route).await
                    {
                        tracing::error!(%call_id, %stream_id, "持久化回放实际信令路由失败: {}", error);
                    }
                    if let Err(error) = crate::db::playback_recovery::record_route(
                        pool,
                        stream_id,
                        &route.peer_addr,
                        &route.transport,
                    )
                    .await
                    {
                        tracing::warn!(%call_id, %stream_id, "回填回放信令路由失败: {}", error);
                    }
                }
                Ok(Some(_)) => {}
                Err(error) => {
                    tracing::warn!(%call_id, %stream_id, "读取回放实际信令路由失败: {}", error);
                }
            }
        }
        if let (Some(from_header), Some(to_header), Some(request_uri)) = (
            self.session_manager()
                .get(call_id)
                .await
                .and_then(|ctx| ctx.from_header),
            dialog.original_to_header.clone(),
            dialog.original_request_uri.clone(),
        ) {
            match crate::db::playback_recovery::get_dialog_address(pool, stream_id).await {
                Ok(None) => {
                    let address = crate::db::playback_recovery::DialogAddress {
                        stream_id: stream_id.to_string(),
                        request_uri,
                        from_header,
                        to_header,
                    };
                    if let Err(error) =
                        crate::db::playback_recovery::insert_dialog_address(pool, &address).await
                    {
                        tracing::error!(%call_id, %stream_id, "持久化回放对话地址失败: {}", error);
                    }
                }
                Ok(Some(_)) => {}
                Err(error) => {
                    tracing::warn!(%call_id, %stream_id, "读取回放对话地址失败: {}", error);
                }
            }
        }
        matches!(
            crate::db::playback_recovery::get(pool, stream_id).await,
            Ok(Some(record)) if matches!(record.state.as_str(), "active" | "cleanup_pending")
        )
    }

    /// Register a dialog rebuilt from the journal after a restart (a playback or a
    /// recording download). The SSRC quarantined for its row, when there is one,
    /// becomes owned by the dialog; download rows never have one.
    pub(crate) async fn register_restored_dialog(&self, mut session: InviteSession) -> String {
        let lease = self
            .restored_playback_ssrcs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session.zlm_stream_id.clone().unwrap_or_default());
        session.recovered = true;
        match lease {
            Some(lease) => {
                self.invite_session_manager
                    .create_owned(session, lease)
                    .await
            }
            None => self.invite_session_manager.create(session).await,
        }
    }

    pub(crate) fn release_retained_playback_ssrc(&self, stream_id: &str) {
        self.restored_playback_ssrcs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(stream_id);
    }

    pub(crate) fn is_single_node_mode(&self) -> bool {
        self.single_node_mode
    }

    /// Keep a failed dialog's actual lease until a future recovery resolves it.
    pub(crate) fn retain_playback_ssrc(&self, call_id: &str, stream_id: &str, ssrc: &str) -> bool {
        let Some(lease) = self.invite_session_manager.take_owned_ssrc(call_id) else {
            return false;
        };
        if lease.ssrc() != ssrc {
            tracing::error!(%call_id, %stream_id, "回放 SSRC 与会话持有的编号不一致");
            // Retain even an inconsistent lease rather than releasing an active allocation.
            self.restored_playback_ssrcs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(stream_id.to_owned(), lease);
            return false;
        }
        let mut retained = self
            .restored_playback_ssrcs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if retained.contains_key(stream_id) {
            // Duplicate identifiers must not release either allocation.
            retained.insert(format!("{}:{}", stream_id, uuid::Uuid::new_v4()), lease);
            return false;
        }
        retained.insert(stream_id.to_owned(), lease);
        true
    }

    #[cfg(test)]
    pub(crate) async fn set_test_udp_socket(&self, socket: UdpSocket) {
        *self.socket.write().await = Some(Arc::new(socket));
    }

    /// Test only: take the socket away so that sending a request fails the way it does
    /// while the transport is unavailable.
    #[cfg(test)]
    pub(crate) async fn take_test_udp_socket(&self) {
        *self.socket.write().await = None;
    }

    pub fn new(config: SipConfig, pool: Pool, sqlite_max_devices: Option<usize>) -> Self {
        let ssrc_manager = Arc::new(SsrcManager::new(&config.device_id));
        let nat_helper = Arc::new(NatHelper::new(
            &config.ip,
            config.sdp_ip.as_deref(),
            config.stream_ip.as_deref(),
        ));
        let stream_reconnect = config
            .stream_reconnect
            .as_ref()
            .map(|rc| {
                StreamReconnectManager::new(rc.enabled, rc.max_retries, rc.retry_interval_secs)
            })
            .unwrap_or(StreamReconnectManager::new(false, 3, 5));
        let pending_request_manager = Arc::new(PendingRequestManager::new());
        let catalog_sync_manager = Arc::new(CatalogSyncManager::new(pool.clone()));

        let server = Self {
            config: Arc::new(config),
            device_manager: Arc::new(DeviceManager::new()),
            session_manager: Arc::new(SessionManager::new()),
            invite_session_manager: Arc::new(InviteSessionManager::new()),
            playback_control_send_lock: Mutex::new(()),
            talk_manager: Arc::new(TalkManager::new()),
            broadcast_manager: Arc::new(BroadcastManager::new()),
            catalog_subscription_manager: Arc::new(CatalogSubscriptionManager::new()),
            transaction_manager: Arc::new(TransactionManager::new()),
            socket: Arc::new(RwLock::new(None)),
            // 默认开启（见 SipConfig::tcp_enabled 的说明）：TCP 监听器此前
            // 因为这里硬编码 false 且 set_tcp_enabled 从未被调用而从未启动。
            tcp_enabled: true,
            tcp_listener: Arc::new(RwLock::new(None)),
            tcp_connection_manager: Arc::new(TcpConnectionManager::new()),
            pool,
            zlm_client: None,
            ws_state: None,
            pending_invites: Arc::new(DashMap::new()),
            ssrc_manager,
            restored_playback_ssrcs: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            stream_reconnect_manager: Arc::new(stream_reconnect),
            nat_helper,
            cascade_registrar: None,
            pending_request_manager: pending_request_manager.clone(),
            device_commander: Arc::new(DeviceCommander::new(pending_request_manager.clone())),
            media_waiter_manager: Arc::new(MediaWaiterManager::new()),
            send_rtp_manager: Arc::new(SendRtpManager::new()),
            catalog_sync_manager,
            // Phase 2 R6: 激活 SubscriptionLifecycle（变活代码）
            subscription_lifecycle: Arc::new(SubscriptionLifecycle::new()),
            // Phase 2 R3: per-device 续订失败计数
            renewal_failures: Arc::new(DashMap::new()),
            // SQLite 设备数量上限（PG/MySQL 后端忽略）
            sqlite_max_devices,
            single_node_mode: false,
        };
        server.install_playback_journal_sink();
        server
    }

    /// Phase 2 R6: 暴露 subscription_lifecycle 引用供后台续订循环使用
    pub fn subscription_lifecycle(&self) -> Arc<SubscriptionLifecycle> {
        self.subscription_lifecycle.clone()
    }

    /// Phase 2 R3: 续订失败计数器（用于退避）
    pub fn renewal_failures(&self) -> Arc<DashMap<String, u32>> {
        self.renewal_failures.clone()
    }

    /// B3: 设置 SendRtpManager（让上游级联点播时复用同一个管理器）
    pub fn set_send_rtp_manager(&mut self, manager: Arc<SendRtpManager>) {
        self.send_rtp_manager = manager;
    }

    /// E1: 注入 StateStore 到 SendRtpManager + InviteSessionManager
    pub fn set_state_store(&mut self, store: std::sync::Arc<crate::state_store::StateStore>) {
        // SendRtpManager.set_state_store 需 &mut self，通过 Arc::get_mut
        // 仅当本节点是唯一持有者时有效；多节点场景下由 CascadeRegistrar 持有
        Arc::get_mut(&mut self.send_rtp_manager).map(|m| m.set_state_store(store.clone()));
        // InviteSessionManager 通过 Arc::get_mut 注入
        Arc::get_mut(&mut self.invite_session_manager).map(|m| m.set_state_store(store));
    }

    /// B3: 暴露 SendRtpManager 用于外部（cascade_service / BYE 处理）注册会话
    /// 目录同步管理器（分页聚合状态、完成/失败结果）。
    pub fn catalog_sync_manager(&self) -> Arc<CatalogSyncManager> {
        self.catalog_sync_manager.clone()
    }

    /// 活跃的 GB28181 INVITE 会话（实时/回放/下载/对讲），
    /// 供统一流视图 `/api/server/stream/all` 的 "gb" 分类使用。
    pub fn invite_session_manager(&self) -> Arc<InviteSessionManager> {
        self.invite_session_manager.clone()
    }

    pub(crate) fn live_stream_lock(&self, stream_id: &str) -> &Mutex<()> {
        self.invite_session_manager.live_stream_lock(stream_id)
    }

    pub fn send_rtp_manager(&self) -> Arc<SendRtpManager> {
        self.send_rtp_manager.clone()
    }

    pub async fn set_ws_state(&mut self, ws: Arc<WsState>) {
        self.stream_reconnect_manager.set_ws_state(ws.clone()).await;
        self.ws_state = Some(ws);
    }

    pub fn set_zlm_client(&mut self, client: Option<Arc<ZlmClient>>) {
        self.zlm_client = client;
    }

    pub fn set_cascade_registrar(&mut self, registrar: Arc<CascadeRegistrar>) {
        self.cascade_registrar = Some(registrar);
    }

    /// 处理队列里的级联拉流请求：拉起设备流 + startSendRtp 到上级。
    pub async fn drain_cascade_pulls(&self) {
        let requests: Vec<CascadePullRequest> = {
            let mut q = cascade_pull_queue().lock().await;
            if q.is_empty() {
                return;
            }
            q.drain(..).collect()
        };

        for req in requests {
            // 丢弃长时间排队/重试无效的请求（上级早已超时）
            if req.created_at.elapsed() > Duration::from_secs(60) {
                tracing::warn!(
                    "级联拉流请求已过期（{}s），丢弃: platform={} channel={}",
                    req.created_at.elapsed().as_secs(),
                    req.platform_id,
                    req.channel_id
                );
                self.send_rtp_manager.close_by_channel(&req.channel_id);
                continue;
            }

            let stream_id = match self
                .start_live_stream(&req.device_id, &req.channel_id, 15)
                .await
            {
                Ok(sid) => sid,
                Err(e) => {
                    tracing::error!(
                        "级联拉流失败：无法拉起设备流 device={} channel={}: {}",
                        req.device_id,
                        req.channel_id,
                        e
                    );
                    self.send_rtp_manager.close_by_channel(&req.channel_id);
                    continue;
                }
            };

            if let Some(zlm) = self.zlm_client.as_ref() {
                // ZLM 的 `startSendRtp` 要求 `dst_url` 是**裸主机/IP**：
                // 端口由 `dst_port` 单独传。写成 `rtp://host:port` 时真实 ZLM 会
                // 回 `dns resolution failed: rtp://host:port`（实测），
                // 于是**级联推流从来没有成功过**。
                let dst_url = req.upstream_host.clone();
                // 此前为了"让上级看到的源端口与 200 OK SDP 一致"，先
                // `openRtpServer` 占了一个端口 P 并写进 SDP，再让
                // `startSendRtp(src_port=P)` 用它作源端口 —— 但那个 server
                // **仍然占着 P**，ZLM 会回
                // `open udp active client failed on port: P, err: address already in use`
                // （实测），于是级联推流始终起不来。
                // 正确做法：先把占位 server 关掉释放 P，再让 startSendRtp 以 P 为源端口 bind。
                if req.local_send_port != 0 {
                    let send_stream_id = format!("cascade_{}_{}", req.platform_id, req.channel_id);
                    if let Err(e) = zlm.close_rtp_server(&send_stream_id).await {
                        tracing::warn!(
                            "级联推流：释放发送端口占位 {} 失败（继续尝试）: {}",
                            send_stream_id,
                            e
                        );
                    }
                }
                // 设备刚收到 INVITE，RTP 往往还没到 ZLM：此时 `startSendRtp` 会报
                // `can not find the source stream`（实测约 30~100ms 后才到）。
                // 这里对**这一种**可恢复错误做有限重试（0.5s × 16 ≈ 8s），
                // 其余错误立刻上报。
                let mut attempt = 0u32;
                let send_result = loop {
                    match zlm
                        .start_send_rtp(
                            "__defaultVhost__",
                            "rtp",
                            &stream_id,
                            &req.upstream_ssrc,
                            &dst_url,
                            req.upstream_port,
                            true,
                            Some(req.local_send_port).filter(|p| *p != 0),
                            // 国标级联要求 PS 封装，上级平台按 PS 解复用
                            true,
                        )
                        .await
                    {
                        Ok(()) => break Ok(()),
                        Err(e)
                            if attempt < 16
                                && e.to_string().contains("can not find the source stream") =>
                        {
                            attempt += 1;
                            tracing::info!(
                                "级联推流：源流尚未就绪，500ms 后重试（第 {} 次）",
                                attempt
                            );
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        Err(e) => break Err(e),
                    }
                };
                match send_result {
                    Ok(()) => {
                        self.send_rtp_manager
                            .set_stream_by_channel(&req.channel_id, &stream_id);
                        tracing::info!(
                            "级联拉流：startSendRtp stream={} -> {} ssrc={} src_port={}",
                            stream_id,
                            dst_url,
                            req.upstream_ssrc,
                            req.local_send_port
                        )
                    }
                    Err(e) => {
                        tracing::error!(
                            "级联拉流：startSendRtp 失败 stream={} -> {}: {}",
                            stream_id,
                            dst_url,
                            e
                        );
                        self.send_rtp_manager.close_by_channel(&req.channel_id);
                    }
                }
            }
        }
    }

    /// 取级联注册器（handler 需要它做"立即注册 / 注销"）。
    ///
    /// 平台注册的唯一实现属于 `CascadeRegistrar`（它持有注册状态、401 挑战、
    /// 周期重试与 keepalive）；`SipServer` 只提供传输通道。此前
    /// `SipServer::register_to_platform` 另写了一份"预置假 nonce 的
    /// Proxy-Authenticate + 畸形 Request-URI（`REGISTER sip::5062`）"的实现，
    /// 与注册器的状态机互相矛盾，现已删除。
    pub fn cascade_registrar(&self) -> Option<Arc<CascadeRegistrar>> {
        self.cascade_registrar.clone()
    }

    pub fn config(&self) -> &SipConfig {
        &self.config
    }

    pub fn socket(&self) -> &Arc<RwLock<Option<Arc<UdpSocket>>>> {
        &self.socket
    }

    pub fn ssrc_manager(&self) -> &SsrcManager {
        &self.ssrc_manager
    }

    pub fn nat_helper(&self) -> &NatHelper {
        &self.nat_helper
    }

    pub fn stream_reconnect_manager(&self) -> &StreamReconnectManager {
        &self.stream_reconnect_manager
    }

    pub fn set_single_node_mode(&mut self, enabled: bool) {
        self.single_node_mode = enabled;
    }

    pub async fn is_device_online(&self, device_id: &str) -> bool {
        self.device_manager
            .get(device_id)
            .await
            .map(|d| d.online)
            .unwrap_or(false)
    }

    pub fn set_tcp_enabled(&mut self, enabled: bool) {
        self.tcp_enabled = enabled;
    }

    pub fn talk_manager(&self) -> Arc<TalkManager> {
        self.talk_manager.clone()
    }

    /// Phase 3.5: 公开 BroadcastManager 访问器，让 broadcast_* 走独立 manager
    pub fn broadcast_manager(&self) -> Arc<BroadcastManager> {
        self.broadcast_manager.clone()
    }

    /// Phase 3.1: 公开访问器，让 ZLM hook 能直接 resolve 等待器
    /// (保留 `notify_media_ready_by_stream` async 包装作为外部 API，
    ///  本访问器供 hook 内部用。)
    pub fn media_waiter_manager(&self) -> Arc<MediaWaiterManager> {
        self.media_waiter_manager.clone()
    }

    pub async fn start(&mut self) -> Result<()> {
        let bind_ip = self
            .config
            .bind_ip
            .clone()
            .unwrap_or_else(|| self.config.ip.clone());
        let addr = format!("{}:{}", bind_ip, self.config.port);
        let socket = UdpSocket::bind(&addr).await?;
        tracing::info!("SIP Server UDP listening on {}", addr);
        *self.socket.write().await = Some(Arc::new(socket));

        // ── RFC 3261 §17 事务层接线（2026-09-11）──────────────────────────
        //
        // 事务层本身不持有 socket：这里注入一条出站通道，并启动定时器任务。
        // 两者缺一不可 —— 此前 `TransactionManager` 虽被构造却从未使用，
        // 且 `process_timers` 只自增重传计数、不真正发送。
        //
        // 只对 UDP 生效（TCP 由传输层保证可靠交付）。
        {
            let (tx_sink, mut rx_sink) =
                tokio::sync::mpsc::unbounded_channel::<(SocketAddr, Vec<u8>)>();
            let socket_handle = self.socket.clone();
            tokio::spawn(async move {
                while let Some((dst, raw)) = rx_sink.recv().await {
                    let guard = socket_handle.read().await;
                    match guard.as_ref() {
                        Some(sock) => {
                            if let Err(e) = sock.send_to(&raw, dst).await {
                                tracing::warn!("事务重传发送失败 -> {}: {}", dst, e);
                            }
                        }
                        None => tracing::warn!("事务重传时 UDP socket 尚未就绪 -> {}", dst),
                    }
                }
            });
            self.transaction_manager.set_outbound_sink(tx_sink).await;
            let _timer = self.transaction_manager.clone().start_timer_task();
            tracing::info!("SIP 事务层已启用（UDP 重传按 RFC 3261 §17 指数退避）");
        }

        // 从 DB 恢复 on_line 设备到内存 device_manager —— 设备在跨重启场景
        // 不会主动重新 REGISTER（mock 设备尤其如此），把 DB 里的 ip/port 还原
        // 到内存后 play 流程就能用 device_manager.get_address() 找到目标。
        if let Err(e) = self.restore_online_devices_from_db().await {
            tracing::warn!("Failed to restore online devices from DB: {}", e);
        }

        if self.tcp_enabled {
            let tcp_addr = format!("{}:{}", bind_ip, self.config.tcp_port);
            match TcpListener::bind(&tcp_addr).await {
                Ok(listener) => {
                    let local_addr = listener.local_addr();
                    tracing::info!("SIP Server TCP listening on {}", local_addr);
                    *self.tcp_listener.write().await = Some(listener);
                }
                Err(e) => {
                    tracing::warn!("Failed to bind TCP listener: {}", e);
                }
            }
        }

        let device_manager = self.device_manager.clone();
        let invite_manager = self.invite_session_manager.clone();
        let talk_manager = self.talk_manager.clone();
        let _zlm_client = self.zlm_client.clone();
        let _config = self.config.clone();

        let invite_manager_cleanup = invite_manager.clone();
        tokio::spawn(async move {
            loop {
                device_manager.cleanup_expired(60).await;
                // 已终止的 INVITE 会话此前**没有任何清理调用点** —— BYE 只把
                // 状态置成 `Terminated`（B6 的约定），会话对象在内存里持续
                // 累积。接上 `cleanup_expired`，超过 5 分钟的已终止会话被移除
                // （同时清掉 StateStore 里的对应条目）。
                let removed = invite_manager_cleanup.cleanup_expired(300).await;
                if !removed.is_empty() {
                    tracing::debug!("清理已终止的 INVITE 会话 {} 条", removed.len());
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });

        let zlm_invite = self.zlm_client.clone();
        tokio::spawn(async move {
            loop {
                if let Some(ref zlm) = zlm_invite {
                    let sessions = invite_manager.get_pending_sessions().await;
                    for session in sessions {
                        let elapsed = (Utc::now() - session.last_activity).num_seconds();
                        if elapsed > session.timeout_seconds as i64 {
                            tracing::warn!("Invite session timeout: {}", session.call_id);
                            if let Some(ref stream_id) = session.zlm_stream_id {
                                // best-effort 清理，但失败要留痕：RTP server 未关掉
                                // 会一直占着收流端口
                                if let Err(e) = zlm
                                    .close_rtp_server_eventually(
                                        stream_id,
                                        session.rtp_port,
                                        cleanup_queue::AFTER_BYE,
                                    )
                                    .await
                                {
                                    tracing::warn!(
                                        "会话超时清理 ZLM RTP server 失败，稍后重试 stream={}: {}",
                                        stream_id,
                                        e
                                    );
                                }
                            }
                            invite_manager
                                .update_status(&session.call_id, InviteSessionStatus::Terminated)
                                .await;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });

        let zlm_talk = self.zlm_client.clone();
        tokio::spawn(async move {
            loop {
                if let Some(ref _zlm) = zlm_talk {
                    let removed = talk_manager.cleanup_expired(60).await;
                    for call_id in removed {
                        tracing::info!("Talk session cleaned up: {}", call_id);
                    }
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        // Phase 1.3: PendingRequest 超时清理后台任务
        let pending_mgr = self.pending_request_manager.clone();
        // MediaWaiter 的"早到通知"缓存也需要定期修剪，否则长期运行会无界增长
        let waiter_mgr = self.media_waiter_manager.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let removed = pending_mgr.cleanup_expired();
                for call_id in removed {
                    tracing::warn!("PendingRequest timeout cleaned: {}", call_id);
                }
                waiter_mgr.prune_early_ready();
            }
        });

        dbg_upsert_device(
            &self.pool,
            &self.config.device_id,
            "GBServer",
            Some("Rust"),
            Some("GBServer"),
            None,
            None,
            None,
            None,
            None,
            true,
            "zlmediakit-1".to_string(),
        )
        .await?;

        Ok(())
    }

    /// 启动时从 DB 加载 on_line=1 的设备到 device_manager。
    /// 让 mock / 已 register 但服务重启后不再 REGISTER 的设备
    /// 在 play 流程中可被 device_manager.get_address() 找到。
    async fn restore_online_devices_from_db(&self) -> Result<()> {
        let devices = db_device::list_all_devices(&self.pool).await?;
        let mut count = 0;
        for d in devices.iter().filter(|d| d.on_line.unwrap_or(false)) {
            self.device_manager.restore(d).await;
            count += 1;
            tracing::info!(
                "Restored online device from DB: device_id={} ip={:?}:{:?}",
                d.device_id,
                d.ip,
                d.port
            );
        }
        tracing::info!("Restored {} online devices from DB", count);
        Ok(())
    }

    /// 收包上下文：各项依赖都取自本服务，只有回包用的 socket 与 ZLM 客户端由调用方给出
    /// （`run` 里 socket 来自已启动的监听；测试里给测试 socket 与 `None`）。
    fn packet_context(
        &self,
        socket: Arc<UdpSocket>,
        zlm_client: Option<Arc<ZlmClient>>,
    ) -> PacketContext {
        PacketContext {
            config: self.config.clone(),
            device_manager: self.device_manager.clone(),
            session_manager: self.session_manager.clone(),
            invite_session_manager: self.invite_session_manager.clone(),
            talk_manager: self.talk_manager.clone(),
            catalog_subscription_manager: self.catalog_subscription_manager.clone(),
            zlm_client,
            pool: self.pool.clone(),
            socket,
            ws_state: self.ws_state.clone(),
            pending_request_manager: self.pending_request_manager.clone(),
            pending_invites: self.pending_invites.clone(),
            cascade_registrar: self.cascade_registrar.clone(),
            send_rtp_manager: self.send_rtp_manager.clone(),
            subscription_lifecycle: Some(self.subscription_lifecycle.clone()),
            renewal_failures: self.renewal_failures.clone(),
            sqlite_max_devices: self.sqlite_max_devices,
            media_waiter_manager: self.media_waiter_manager.clone(),
            transaction_manager: self.transaction_manager.clone(),
            catalog_sync_manager: self.catalog_sync_manager.clone(),
        }
    }

    /// Run the SIP server event loops. Takes `&self` so the outer `Arc<SipServer>`
    /// wrapper is NOT held under write-lock for the entire process lifetime
    /// (which would deadlock all `sip_server.read().await` callers).
    /// The two `&mut` operations the original signature needed — taking the
    /// socket and TCP listener OUT of their inner RwLocks — are performed
    /// via `Arc::get_mut` on the (only) inner Arcs, then moved into the spawned
    /// loops by clone.
    pub async fn run(&self) -> Result<()> {
        // 取出共享的 `Arc<UdpSocket>` 用于本循环的 recv_from。
        // `Arc<UdpSocket>` 通过 `Deref<Target=UdpSocket>` 让 17 个发包方法
        // (`self.socket.read().await`) 调 `socket.send_to(...)` 时无需任何
        // 改动 —— 自动 deref 到 `&UdpSocket`。
        let socket: Arc<UdpSocket> = {
            let inner_arc = self.socket.clone();
            let guard = inner_arc.read().await;
            guard.as_ref().expect("Server not started").clone()
        };
        let config = self.config.clone();
        let device_manager = self.device_manager.clone();
        let catalog_subscription_manager = self.catalog_subscription_manager.clone();
        let zlm_client = self.zlm_client.clone();
        let pool = self.pool.clone();
        let tcp_connection_manager = self.tcp_connection_manager.clone();

        let tcp_listener = self.tcp_listener.write().await.take();

        let udp_socket = socket.clone();
        let udp_context = self.packet_context(socket.clone(), zlm_client.clone());

        tokio::spawn(async move {
            loop {
                let mut buf = vec![0u8; 65535];
                let socket_clone = udp_socket.clone();
                match socket_clone.recv_from(&mut buf).await {
                    Ok((len, addr)) => {
                        let data = buf[..len].to_vec();
                        let ctx = udp_context.clone();
                        tokio::spawn(async move {
                            if let Err(e) =
                                Self::handle_packet(&ctx, &data, addr, RegistrationIngress::Udp)
                                    .await
                            {
                                tracing::error!("SIP handler error: {}", e);
                            }
                        });
                    }
                    Err(e) => {
                        tracing::error!("UDP recv error: {}", e);
                    }
                }
            }
        });

        if let Some(mut listener) = tcp_listener {
            let tcp_conn_mgr = tcp_connection_manager.clone();
            // TCP 与 UDP 共用同一条分发路径，也共用同一份依赖；回包仍用同一个 UDP socket
            // 发 ACK（GB28181 允许 INVITE 走 TCP 注册但媒体/ACK 走 UDP）。
            // 此前 TCP 分支用一次性空对象顶替这些句柄，导致 TCP 信令下
            // INVITE 响应无法唤醒 pending_invites、级联注册无法完成等。
            let tcp_context = self.packet_context(socket.clone(), zlm_client.clone());

            tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((reader, write_half, addr)) => {
                            tracing::debug!("TCP connection from: {}", addr);

                            let conn_manager = tcp_conn_mgr.clone();

                            // 写半交给连接管理器（供响应与平台主动请求使用），
                            // 读半留在读循环里 —— 两者不共用锁，避免
                            // "读阻塞"与"写响应"互相顶住。
                            let generation = uuid::Uuid::new_v4();
                            let connection = conn_manager
                                .add_connection_with_generation(addr, write_half, generation)
                                .await;

                            let ctx = tcp_context.clone();
                            tokio::spawn(async move {
                                Self::handle_tcp_connection(
                                    ctx,
                                    addr,
                                    reader,
                                    connection,
                                    generation,
                                    &conn_manager,
                                )
                                .await;
                            });
                        }
                        Err(e) => {
                            tracing::error!("TCP accept error: {}", e);
                        }
                    }
                }
            });
        }

        // Phase 2 R6 + R3: 合并 Catalog / MobilePosition 续订循环为单一
        // subscription_renewal_loop，由 SubscriptionLifecycle::get_needing_renew 驱动，
        // 带 per-device failure_count 退避（>5 次则跳过 5 分钟）。
        let renewal_pool = pool.clone();
        let renewal_catalog_manager = catalog_subscription_manager.clone();
        let renewal_device_manager = device_manager.clone();
        let renewal_config = config.clone();
        let renewal_socket = socket.clone();
        let renewal_lifecycle = self.subscription_lifecycle.clone();
        let renewal_failures = self.renewal_failures.clone();

        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;

                // 1. 先从 DB 加载需要续订的设备（Catalog / MobilePosition / Alarm 三类
                //    同一条路：重启后靠这一步把订阅重新建起来）
                let mut candidates: Vec<(String, String, u32)> = Vec::new();
                if let Ok(devices) = db_device::get_devices_for_catalog_renewal(&renewal_pool).await
                {
                    for (device_id, cycle) in devices {
                        candidates.push((device_id, "Catalog".to_string(), cycle as u32));
                    }
                }
                if let Ok(devices) =
                    db_device::get_devices_for_mobile_position_renewal(&renewal_pool).await
                {
                    for (device_id, cycle) in devices {
                        candidates.push((device_id, "MobilePosition".to_string(), cycle as u32));
                    }
                }
                if let Ok(devices) = db_device::get_devices_for_alarm_renewal(&renewal_pool).await {
                    for (device_id, cycle) in devices {
                        candidates.push((device_id, "Alarm".to_string(), cycle as u32));
                    }
                }

                // 2. 把 candidate 注册到 SubscriptionLifecycle（如尚未注册）
                for (device_id, event, cycle) in &candidates {
                    let sub_type = match event.as_str() {
                        "Catalog" => Some(crate::sip::gb28181::SubscriptionType::Catalog),
                        "MobilePosition" => {
                            Some(crate::sip::gb28181::SubscriptionType::MobilePosition)
                        }
                        "Alarm" => Some(crate::sip::gb28181::SubscriptionType::Alarm),
                        _ => None,
                    };
                    let Some(st) = sub_type else {
                        continue;
                    };
                    let known = renewal_lifecycle
                        .get_for_device(device_id)
                        .iter()
                        .any(|s| s.sub_type == st);
                    if known {
                        continue;
                    }
                    // 这个进程里还没有这条订阅 —— 刚启动，或者刚被配置出来。
                    // 此前只把它登记进生命周期：到期时间从现在起算一个完整周期，
                    // 于是要等「该续订」时才发出第一条 SUBSCRIBE（3600 秒的周期
                    // 就是重启后近一小时没有订阅）。现在记下周期并**立刻订阅一次**。
                    let key = format!("{}_{}", device_id, st.as_str());
                    let online = renewal_device_manager
                        .get(device_id)
                        .await
                        .map(|device| device.online)
                        .unwrap_or(false);
                    // 设备此刻不在线就不登记，下一轮（30 秒后）再试。库里的设备行
                    // 在重启后多半还标着在线，设备却还没重新注册 —— 登记了却没发出去的
                    // 那条会话，要等到「该续订」才会有第一条 SUBSCRIBE。
                    if !online {
                        continue;
                    }
                    renewal_lifecycle.register(device_id, st, &key, *cycle);
                    match send_subscribe_internal(
                        device_id,
                        event,
                        *cycle,
                        &renewal_config,
                        &renewal_device_manager,
                        &renewal_catalog_manager,
                        &renewal_socket,
                    )
                    .await
                    {
                        Ok(_) => {
                            renewal_failures.remove(&key);
                            tracing::info!(
                                "Subscription {} {} restored from the stored cycle ({}s)",
                                device_id,
                                event,
                                cycle
                            );
                        }
                        Err(e) => {
                            // 没发出去就把登记撤掉：否则同样要等「该续订」才会再试
                            renewal_lifecycle.unregister(device_id, st);
                            let mut new_count = renewal_failures.entry(key.clone()).or_insert(0);
                            *new_count += 1;
                            tracing::warn!(
                                "Restoring subscription {} failed: {} (failures={})",
                                key,
                                e,
                                *new_count
                            );
                        }
                    }
                }

                // 3. 用 SubscriptionLifecycle::get_needing_renew 取到期列表
                let needing = renewal_lifecycle.get_needing_renew();
                for session in needing {
                    let key = format!("{}_{}", session.device_id, session.sub_type.as_str());

                    // R3 退避：失败 ≥ 5 次则跳过 5 分钟
                    let fails = renewal_failures.get(&key).map(|v| *v).unwrap_or(0);
                    if fails >= 5 {
                        tracing::warn!(
                            "Subscription {} exceeded failure threshold ({}), skip renewal for 5min",
                            key, fails
                        );
                        continue;
                    }

                    let event_name = match session.sub_type {
                        crate::sip::gb28181::SubscriptionType::Catalog => "Catalog",
                        crate::sip::gb28181::SubscriptionType::MobilePosition => "MobilePosition",
                        crate::sip::gb28181::SubscriptionType::Alarm => "Alarm",
                        crate::sip::gb28181::SubscriptionType::Keepalive => "Keepalive",
                    };
                    // 续订用**配置的周期**做 Expires。此前用的是「剩余秒数」（快到期时
                    // 只剩二三十秒），每次续订只延长一点点，订阅实际每 30 秒重发一次。
                    let expires = session.cycle_secs.max(30);

                    // 检查设备在线
                    if let Some(device) = renewal_device_manager.get(&session.device_id).await {
                        if !device.online {
                            *renewal_failures.entry(key.clone()).or_insert(0) += 1;
                            continue;
                        }
                    } else {
                        *renewal_failures.entry(key.clone()).or_insert(0) += 1;
                        continue;
                    }

                    let result = send_subscribe_internal(
                        &session.device_id,
                        event_name,
                        expires,
                        &renewal_config,
                        &renewal_device_manager,
                        &renewal_catalog_manager,
                        &renewal_socket,
                    )
                    .await;

                    match result {
                        Ok(_) => {
                            // 成功：重置失败计数，并把会话的到期时间往后推一个周期。
                            // 此前只清计数、不推到期时间：会话一直停在「快到期」，
                            // 于是每一轮都再续订一次，直到过期后被清掉再重新注册。
                            renewal_failures.remove(&key);
                            renewal_lifecycle.renew(&session.device_id, session.sub_type, expires);
                        }
                        Err(e) => {
                            // 失败：递增计数
                            let mut new_count = renewal_failures.entry(key.clone()).or_insert(0);
                            *new_count += 1;
                            tracing::warn!(
                                "Renewal failed for {}: {} (failures={})",
                                key,
                                e,
                                *new_count
                            );
                        }
                    }
                }

                // 4. 清理过期订阅
                let _ = renewal_lifecycle.cleanup_expired();
            }
        });

        // Start stream reconnect monitor loop
        let reconnect_mgr = self.stream_reconnect_manager.clone();
        tokio::spawn(async move {
            reconnect_mgr.run_reconnect_loop().await;
        });

        // Active heartbeat: periodically ping online devices to verify liveness
        let heartbeat_config = config.clone();
        let heartbeat_device_manager = device_manager.clone();
        let heartbeat_pool = pool.clone();
        let heartbeat_socket = socket.clone();
        let heartbeat_ws = self.ws_state.clone();

        tokio::spawn(async move {
            let check_interval = heartbeat_config
                .heartbeat
                .as_ref()
                .map(|h| h.check_interval_secs)
                .unwrap_or(30);
            let timeout_multiplier = heartbeat_config
                .heartbeat
                .as_ref()
                .map(|h| h.timeout_multiplier)
                .unwrap_or(3);

            loop {
                tokio::time::sleep(Duration::from_secs(check_interval)).await;

                let devices = heartbeat_device_manager.list_all().await;
                let now = Utc::now();
                let keepalive_timeout = heartbeat_config.keepalive_timeout as i64;

                // Update metrics
                let online_count = devices.iter().filter(|d| d.online).count();
                crate::metrics::set_sip_devices_online(online_count);

                for device in &devices {
                    if !device.online {
                        continue;
                    }
                    let elapsed = now.timestamp() - device.keepalive_time.timestamp();
                    let threshold = keepalive_timeout * timeout_multiplier as i64;

                    if elapsed > threshold {
                        // Device hasn't sent keepalive for too long — mark offline
                        tracing::info!(
                            "Device {} keepalive timeout ({}s > {}s), marking offline",
                            device.device_id,
                            elapsed,
                            threshold
                        );
                        heartbeat_device_manager
                            .set_online(&device.device_id, false)
                            .await;

                        // Update DB：写库失败必须可见，否则库里设备仍显示在线，
                        // 而内存里已经判离线 —— 两处状态长期不一致。
                        let now_str = now.format("%Y-%m-%d %H:%M:%S").to_string();
                        if let Err(e) = crate::db::device::update_device_online(
                            &heartbeat_pool,
                            &device.device_id,
                            false,
                            None,
                            None,
                            &now_str,
                        )
                        .await
                        {
                            tracing::error!(
                                "心跳超时后把设备 {} 置离线失败: {}",
                                device.device_id,
                                e
                            );
                        }

                        // Push WebSocket notification
                        if let Some(ref ws) = heartbeat_ws {
                            ws.broadcast(
                                "device",
                                serde_json::json!({
                                    "deviceId": device.device_id,
                                    "online": false,
                                    "reason": "keepalive_timeout",
                                }),
                            )
                            .await;
                        }
                    } else if elapsed > keepalive_timeout {
                        // Device might need a keepalive ping — send MESSAGE query
                        if let Some(addr) = device.addr {
                            let keepalive_xml = format!(
                                r#"<?xml version="1.0" encoding="UTF-8"?>
<Message>
<CmdType>Keepalive</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Message>"#,
                                Utc::now().timestamp() % 10000,
                                device.device_id
                            );

                            // Build a simple SIP MESSAGE with the keepalive body
                            let branch = format!("z9hG4bK{}", rand::random::<u32>());
                            let call_id = format!(
                                "keepalive_{}_{}",
                                device.device_id,
                                Utc::now().timestamp()
                            );
                            let local_tag = format!("keepalive_{}", rand::random::<u32>());

                            let sip_msg = format!(
                                "MESSAGE sip:{}@{}:{} SIP/2.0\r\n\
                                 Via: SIP/2.0/UDP {}:{};rport;branch={}\r\n\
                                 From: <sip:{}@{}:{}>;tag={}\r\n\
                                 To: <sip:{}@{}:{}>\r\n\
                                 Call-ID: {}\r\n\
                                 CSeq: 1 MESSAGE\r\n\
                                 Max-Forwards: 70\r\n\
                                 Content-Type: Application/MANSCDP+xml\r\n\
                                 Content-Length: {}\r\n\
                                 \r\n\
                                 {}",
                                device.device_id,
                                addr.ip(),
                                addr.port(),
                                heartbeat_config.ip,
                                heartbeat_config.port,
                                branch,
                                heartbeat_config.device_id,
                                heartbeat_config.ip,
                                heartbeat_config.port,
                                local_tag,
                                device.device_id,
                                addr.ip(),
                                addr.port(),
                                call_id,
                                keepalive_xml.len(),
                                keepalive_xml
                            );

                            // 经统一出站口发送：设备以 TCP 注册时，平台心跳
                            // 必须走同一条 TCP 连接（走 UDP 设备收不到，
                            // 会被判定"平台失联"从而注销）。
                            if let Err(e) = crate::sip::transport::tcp::send_sip_out(
                                &heartbeat_socket,
                                addr,
                                &sip_msg,
                                heartbeat_config.local_sip_address(),
                            )
                            .await
                            {
                                tracing::debug!(
                                    "Failed to send keepalive to {} at {}: {}",
                                    device.device_id,
                                    addr,
                                    e
                                );
                            }
                        }
                    }
                }
            }
        });

        // ── 设备延迟探针 ──
        //
        // 周期性向每台在线设备发一条 SIP MESSAGE（Keepalive，与上面心跳
        // 补发同款），用设备回的 200 OK 结算一次 RTT，供「国标设备」列表的
        // 「延迟」列显示"平台 ↔ 设备"的真实往返时间。
        //
        // 独立循环而不是塞进上面的心跳循环：心跳循环 10s 一次且承担
        // 「判离线」职责，往里加随设备数线性增长的发送量会拖慢离线判定。
        let latency_config = config.clone();
        let latency_device_manager = device_manager.clone();
        let latency_socket = socket.clone();
        tokio::spawn(async move {
            let interval_secs = latency_config
                .heartbeat
                .as_ref()
                .map(|h| h.latency_probe_interval_secs)
                .unwrap_or(15);
            let timeout_ms = latency_config
                .heartbeat
                .as_ref()
                .map(|h| h.latency_probe_timeout_ms)
                .unwrap_or(5000);
            let reg = crate::sip::gb28181::latency_registry();
            reg.set_interval_secs(interval_secs);
            if interval_secs == 0 {
                tracing::info!(
                    "设备延迟探针已关闭（sip.heartbeat.latency_probe_interval_secs = 0）"
                );
                return;
            }
            let interval = Duration::from_secs(interval_secs);
            let timeout = Duration::from_millis(timeout_ms);
            tracing::info!(
                "设备延迟探针已启用：每 {}s 探测一轮，单次超时 {}ms",
                interval_secs,
                timeout_ms
            );

            // 先等一个间隔：后端刚起来时设备还没注册上来，立刻探测只会
            // 得到一堆"发送失败/超时"的假丢包。
            tokio::time::sleep(interval).await;
            loop {
                // 先清上一轮没等到响应的探针（计丢包），再发这一轮 ——
                // 否则在途表会随运行时间无限增长。
                let expired = reg.sweep_expired(timeout);
                if expired > 0 {
                    tracing::debug!("延迟探针超时 {} 条（未收到响应）", expired);
                }

                let targets: Vec<(String, SocketAddr)> = latency_device_manager
                    .list_all()
                    .await
                    .into_iter()
                    .filter(|d| d.online)
                    .filter_map(|d| d.addr.map(|addr| (d.device_id.clone(), addr)))
                    .collect();
                if !targets.is_empty() {
                    let sent = crate::sip::gb28181::latency::probe_round(
                        &latency_socket,
                        &latency_config,
                        targets,
                    )
                    .await;
                    tracing::debug!("本轮发出 {} 条延迟探针", sent);
                }

                tokio::time::sleep(interval).await;
            }
        });

        loop {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    }

    async fn handle_tcp_connection(
        ctx: PacketContext,
        addr: SocketAddr,
        mut reader: crate::sip::transport::tcp::TcpReader,
        connection: Arc<tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>>,
        generation: uuid::Uuid,
        conn_manager: &TcpConnectionManager,
    ) {
        let ingress = RegistrationIngress::Tcp(generation);
        let ctx = &ctx;
        let device_manager = &ctx.device_manager;
        // 读循环只持有**读半**，写半在 `conn_manager` 里，两者不共用锁。
        // 此前这里 `conn.write().await` 一直持到循环结束，而回响应的
        // `send_to` 又要拿同一把写锁 —— 直接死锁：设备 REGISTER 后
        // 平台一个字节都回不出来（实测）。
        {
            loop {
                match reader.read_message().await {
                    Ok(Some((_msg, raw))) => {
                        let data_bytes = raw.as_slice();

                        // 响应路由：process_tcp_message 会登记 (对端地址 → TCP 连接)，
                        // send_response 优先经该 TCP 连接返回（RFC 3261 §18.2.2）
                        if let Err(e) = Self::process_tcp_message(
                            ctx,
                            data_bytes,
                            addr,
                            ingress,
                            conn_manager.clone(),
                        )
                        .await
                        {
                            tracing::error!("TCP SIP handler error: {}", e);
                        }
                    }
                    Ok(None) => {
                        tracing::debug!("TCP connection closed: {}", addr);
                        break;
                    }
                    Err(e) => {
                        tracing::error!("TCP read error from {}: {}", addr, e);
                        break;
                    }
                }
            }
            device_manager.invalidate_ingress(addr, ingress).await;
            conn_manager
                .remove_connection_if_current(&addr, &connection)
                .await;
        }
    }

    /// 处理来自 TCP 连接的 SIP 消息。
    ///
    /// RFC 3261 §18.2.2：经 TCP 到达的请求，响应必须经同一 TCP 连接返回，
    /// 因此先登记 (对端地址 → 连接管理器) 供 `send_response` 查表。
    ///
    /// 随后**统一走 `handle_packet`**（与 UDP 完全同一条分发路径）。
    /// 此前 TCP 分支自行调用 `handle_request` / `handle_response`，并且给
    /// `pending_invites`、`cascade_registrar`、`subscription_lifecycle`、
    /// `renewal_failures` 传的是 `Arc::new(DashMap::new())` / `None` 这类
    /// 一次性空对象，导致 TCP 信令下：
    ///   * INVITE 响应永远无法唤醒等待中的 `pending_invites`
    ///     —— 即 `sip.transport = "tcp"` 的部署里实时点播/回放必然超时；
    ///   * 级联向上级注册收到的 200 OK 无法完成注册流程；
    ///   * 订阅续订状态与续订失败计数全部丢失；
    ///   * 客户端事务永不终止，事务表只增不减（RFC 3261 §17）。
    async fn process_tcp_message(
        ctx: &PacketContext,
        data: &[u8],
        addr: SocketAddr,
        ingress: RegistrationIngress,
        conn_manager: TcpConnectionManager,
    ) -> Result<()> {
        crate::sip::transport::tcp::tcp_response_routes().insert(addr, conn_manager);
        Self::handle_packet(ctx, data, addr, ingress).await
    }

    async fn handle_packet(
        ctx: &PacketContext,
        data: &[u8],
        addr: SocketAddr,
        ingress: RegistrationIngress,
    ) -> Result<()> {
        let msg = Parser::parse(data)?;
        match msg {
            SipMessage::Request(req) => {
                if ingress == RegistrationIngress::Udp && req.method != SipMethod::Ack {
                    Self::validate_udp_response_route(&req, addr)?;
                }
                Self::handle_request(req, addr, ingress, ctx).await
            }
            SipMessage::Response(resp) => {
                let catalog_sync_manager = &ctx.catalog_sync_manager;
                let transaction_manager = &ctx.transaction_manager;
                if let (Some(call_id), Some(cseq), Some(branch)) = (
                    resp.header("call-id"),
                    resp.header("cseq"),
                    resp.header("via").and_then(|via| Self::get_branch(via)),
                ) {
                    catalog_sync_manager.reject_query_response(
                        call_id,
                        cseq,
                        &branch,
                        addr,
                        resp.status_code.code(),
                    );
                }
                // 收到响应即终止对应的客户端事务，停止 RFC 3261 §17 的重传。
                // 必须在处理响应之前做，避免响应已到却仍继续重传旧请求。
                if let (Some(call_id), Some(cseq)) = (resp.header("call-id"), resp.header("cseq")) {
                    if let Some(n) = cseq
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u32>().ok())
                    {
                        transaction_manager
                            .handle_response(call_id, n, resp.status_code.code())
                            .await;
                    }
                }
                Self::handle_response(resp, ctx).await
            }
        }
    }

    async fn handle_request(
        req: SipRequest,
        addr: SocketAddr,
        ingress: RegistrationIngress,
        ctx: &PacketContext,
    ) -> Result<()> {
        // 与此前逐个传参时同名的绑定：下面的分发代码不用改。
        let PacketContext {
            config,
            device_manager,
            session_manager,
            invite_session_manager,
            talk_manager,
            catalog_subscription_manager,
            zlm_client,
            pool,
            socket,
            ws_state,
            pending_request_manager,
            send_rtp_manager,
            catalog_sync_manager,
            ..
        } = ctx;
        let sqlite_max_devices = ctx.sqlite_max_devices;
        let method = req.method;
        match method {
            SipMethod::Register => {
                let device_id = req
                    .header("from")
                    .and_then(|v| Self::extract_device_id(v))
                    .or_else(|| req.header("to").and_then(|v| Self::extract_device_id(v)));
                let previously_registered = if let Some(id) = device_id.as_deref() {
                    device_manager
                        .authenticated_registration(id)
                        .await
                        .is_some()
                } else {
                    false
                };
                Self::handle_register(
                    req,
                    addr,
                    ingress,
                    config,
                    device_manager,
                    pool,
                    socket,
                    ws_state,
                    pending_request_manager,
                    sqlite_max_devices,
                )
                .await?;
                if let Some(id) = device_id {
                    if !previously_registered
                        && device_manager
                            .authenticated_registration(&id)
                            .await
                            .is_some()
                    {
                        let sn = next_sip_command_sn();
                        if catalog_sync_manager.try_start_automatic(&id, sn) {
                            spawn_catalog_query_after_register(
                                config.clone(),
                                device_manager.clone(),
                                socket.clone(),
                                id,
                                sn,
                                catalog_sync_manager.clone(),
                            );
                        }
                    }
                }
                Ok(())
            }
            SipMethod::Message => {
                Self::handle_message(
                    req,
                    addr,
                    config,
                    device_manager,
                    pool,
                    socket,
                    ws_state,
                    pending_request_manager,
                    zlm_client,
                    catalog_sync_manager,
                )
                .await
            }
            SipMethod::Invite => {
                Self::handle_invite(
                    req,
                    addr,
                    config,
                    device_manager,
                    session_manager,
                    invite_session_manager,
                    talk_manager,
                    zlm_client,
                    pool,
                    socket,
                    send_rtp_manager,
                )
                .await
            }
            SipMethod::Ack => {
                Self::handle_ack(req, session_manager, invite_session_manager, talk_manager).await
            }
            SipMethod::Bye => {
                Self::handle_bye(
                    req,
                    session_manager,
                    invite_session_manager,
                    talk_manager,
                    zlm_client,
                    socket,
                    addr,
                    send_rtp_manager,
                )
                .await
            }
            SipMethod::Options => Self::handle_options(req, addr, config, socket).await,
            SipMethod::Info => Self::handle_info(req, addr, config, pool, socket).await,
            SipMethod::Cancel => Self::handle_cancel(req, addr, session_manager, socket).await,
            SipMethod::Prack => {
                Self::handle_prack(req, addr, config, session_manager, socket).await
            }
            SipMethod::Update => {
                Self::handle_update(req, addr, config, session_manager, socket).await
            }
            SipMethod::Subscribe => {
                Self::handle_subscribe(
                    req,
                    addr,
                    config,
                    device_manager,
                    catalog_subscription_manager,
                    pool,
                    socket,
                )
                .await
            }
            SipMethod::Notify => {
                Self::handle_notify(req, addr, config, pool, socket, catalog_sync_manager).await
            }
            SipMethod::Refer => Self::handle_refer(req, addr, config, socket).await,
            _ => {
                tracing::warn!("Unhandled SIP method: {}", method.as_str());
                Self::send_error_response(501, "Not Implemented", &req, addr, socket).await
            }
        }
    }

    /// Populate source-address parameters on only the top Via.
    fn response_with_peer_via(response: &str, peer: SocketAddr) -> String {
        if !response.starts_with("SIP/2.0 ") {
            return response.to_owned();
        }
        let Some((head, body)) = response.split_once("\r\n\r\n") else {
            return response.to_owned();
        };
        let mut lines: Vec<&str> = head.split("\r\n").collect();
        for index in 1..lines.len() {
            let Some((name, value)) = lines[index].split_once(':') else {
                continue;
            };
            if !name.trim().eq_ignore_ascii_case("via") && !name.trim().eq_ignore_ascii_case("v") {
                continue;
            }
            let updated = crate::sip::core::header::response_via_for_peer(value.trim(), peer);
            if updated == value.trim() {
                return response.to_owned();
            }
            let line = format!("{}: {}", name, updated);
            lines[index] = &line;
            return format!("{}\r\n\r\n{}", lines.join("\r\n"), body);
        }
        response.to_owned()
    }

    /// Select a UDP response port from the sanitized top Via.  The destination
    /// IP is always the actual peer; never trust an incoming received value.
    fn udp_response_destination(response: &str, peer: SocketAddr) -> Result<SocketAddr> {
        if !response.starts_with("SIP/2.0 ") {
            return Ok(peer);
        }
        let Some((head, _)) = response.split_once("\r\n\r\n") else {
            return Ok(peer);
        };
        let via = head
            .split("\r\n")
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| {
                name.trim().eq_ignore_ascii_case("via") || name.trim().eq_ignore_ascii_case("v")
            })
            .map(|(_, value)| value.trim());
        let Some(via) = via else {
            return Ok(peer);
        };
        let via = crate::sip::core::header::ViaHeader::parse(via)
            .ok_or_else(|| anyhow::anyhow!("invalid response Via"))?;
        if !via.transport.eq_ignore_ascii_case("UDP") {
            return Ok(peer);
        }
        if via.params.contains_key("maddr") {
            anyhow::bail!("UDP Via maddr response routing is not supported");
        }
        let port = if let (Some(received), Some(rport)) =
            (via.params.get("received"), via.params.get("rport"))
        {
            if received.parse::<std::net::IpAddr>().ok() != Some(peer.ip()) {
                anyhow::bail!("response Via received does not match peer");
            }
            let port: u16 = rport
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid response Via rport"))?;
            if port == 0 {
                anyhow::bail!("invalid response Via rport");
            }
            port
        } else {
            via.port
        };
        Ok(SocketAddr::new(peer.ip(), port))
    }

    /// Reject unsupported UDP response routes before handlers mutate state.
    fn validate_udp_response_route(request: &SipRequest, peer: SocketAddr) -> Result<()> {
        let response = format!("SIP/2.0 200 OK\r\nVia: {}\r\n\r\n", request.response_via());
        let response = Self::response_with_peer_via(&response, peer);
        Self::udp_response_destination(&response, peer).map(|_| ())
    }

    async fn send_register_response(
        socket: &Arc<UdpSocket>,
        addr: SocketAddr,
        ingress: RegistrationIngress,
        response: &str,
    ) -> Result<()> {
        let response = Self::response_with_peer_via(response, addr);
        match ingress {
            RegistrationIngress::Udp => {
                let destination = Self::udp_response_destination(&response, addr)?;
                socket.send_to(response.as_bytes(), destination).await?;
                Ok(())
            }
            RegistrationIngress::Tcp(generation) => {
                let manager = crate::sip::transport::tcp::tcp_response_routes()
                    .get(&addr)
                    .map(|entry| entry.value().clone())
                    .ok_or_else(|| anyhow::anyhow!("REGISTER TCP connection unavailable"))?;
                if manager
                    .send_to_generation(&addr, generation, &response)
                    .await?
                {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("REGISTER TCP connection unavailable"))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_register_challenge(
        device_id: &str,
        addr: SocketAddr,
        ingress: RegistrationIngress,
        config: &SipConfig,
        devices: &DeviceManager,
        socket: &Arc<UdpSocket>,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> Result<()> {
        let nonce = generate_nonce();
        devices
            .register_nonces
            .issue_bound(&nonce, device_id, addr, ingress);
        let auth_header = Parser::generate_www_authenticate_response(&config.realm, &nonce, None);
        let response = Parser::generate_response(
            401,
            "Unauthorized",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("WWW-Authenticate", &auth_header),
                ("X-GB-Ver", "3.0"),
            ],
            None,
        );
        Self::send_register_response(socket, addr, ingress, &response).await?;
        tracing::info!("REGISTER from {} - Challenge sent", device_id);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_register(
        req: SipRequest,
        addr: SocketAddr,
        ingress: RegistrationIngress,
        config: &Arc<SipConfig>,
        device_manager: &Arc<DeviceManager>,
        pool: &Pool,
        socket: &Arc<UdpSocket>,
        ws_state: &Option<Arc<WsState>>,
        _pending_request_manager: &Arc<PendingRequestManager>,
        sqlite_max_devices: Option<usize>,
    ) -> Result<()> {
        // `sqlite_max_devices` 只在 SQLite 模式下有意义（配置项的注释也写着
        // "PG/MySQL 后端忽略此字段"），其它方言构建下它是未使用参数 ——
        // 显式吞掉，避免构建告警。
        let _ = sqlite_max_devices;
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let via = req.response_via();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();

        let device_id = Self::extract_device_id(&from)
            .or_else(|| Self::extract_device_id(&to))
            .unwrap_or_default();
        if device_id.is_empty() {
            tracing::warn!(
                "REGISTER: Cannot extract device ID - from={:?} to={:?} cseq={:?}",
                from,
                to,
                cseq
            );
            return Ok(());
        }

        let expires: u64 = req
            .header("expires")
            .and_then(|s| s.parse().ok())
            .unwrap_or(config.register_timeout);

        let auth = req.header("authorization").cloned();

        let nonce = auth
            .as_deref()
            .and_then(|value| Self::parse_digest_params(value).get("nonce").cloned());
        if nonce.as_deref().is_none_or(|nonce| {
            !device_manager
                .register_nonces
                .matches_bound(nonce, &device_id, addr, ingress)
        }) {
            Self::send_register_challenge(
                &device_id,
                addr,
                ingress,
                config,
                device_manager,
                socket,
                &via,
                &from,
                &to,
                &call_id,
                &cseq,
            )
            .await?;
            return Ok(());
        }

        let auth_str = auth.unwrap();
        if !Self::validate_digest(
            &auth_str,
            &device_id,
            &config.password,
            &config.realm,
            &req.uri,
        ) {
            tracing::warn!("REGISTER from {} - Invalid credentials", device_id);
            let response = Parser::generate_response(
                403,
                "Forbidden",
                &[
                    ("Via", &via),
                    ("From", &from),
                    ("To", &to),
                    ("Call-ID", &call_id),
                    ("CSeq", &cseq),
                    ("X-GB-Ver", "3.0"),
                ],
                None,
            );
            Self::send_register_response(socket, addr, ingress, &response).await?;
            return Ok(());
        }

        // Keep exact retransmissions idempotent; a different transaction using
        // the same nonce must obtain a fresh challenge. Length-prefix fields so
        // attacker-controlled separators cannot make distinct requests equal.
        let mut ordered_headers: Vec<_> = req.headers.iter().collect();
        ordered_headers.sort_by(|a, b| a.0.cmp(b.0));
        let total_len = req.uri.len()
            + via.len()
            + req.body.as_ref().map_or(0, String::len)
            + ordered_headers
                .iter()
                .map(|(key, value)| key.len() + value.len() + 32)
                .sum::<usize>();
        let mut fingerprint = String::new();
        if total_len <= 8192 {
            for field in std::iter::once(req.uri.as_str())
                .chain(
                    ordered_headers
                        .iter()
                        .flat_map(|(key, value)| [key.as_str(), value.as_str()]),
                )
                .chain(req.body.as_deref())
                .chain(std::iter::once(via.as_str()))
            {
                fingerprint.push_str(&format!("{}:{}", field.len(), field));
            }
        }
        if fingerprint.is_empty()
            || !device_manager.register_nonces.accept_bound(
                nonce.as_deref().unwrap_or(""),
                &device_id,
                addr,
                ingress,
                &fingerprint,
            )
        {
            Self::send_register_challenge(
                &device_id,
                addr,
                ingress,
                config,
                device_manager,
                socket,
                &via,
                &from,
                &to,
                &call_id,
                &cseq,
            )
            .await?;
            return Ok(());
        }

        let now = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        if expires == 0 {
            db_device::update_device_online(pool, &device_id, false, None, None, &now).await?;
            device_manager.unregister(&device_id).await;
            if let Some(ref ws) = ws_state {
                ws.broadcast(
                    "deviceOffline",
                    serde_json::json!({
                        "deviceId": device_id,
                        "status": "offline",
                    }),
                )
                .await;
            }
            tracing::info!("Device unregistered: {}", device_id);
        } else {
            // SQLite 模式下检查设备数量上限
            if pool.dialect().is_sqlite() {
                if let Err(e) =
                    db_device::check_sqlite_device_limit(pool, &device_id, sqlite_max_devices).await
                {
                    tracing::warn!("REGISTER rejected: {}", e);
                    let response = Parser::generate_response(
                        503,
                        "Service Unavailable",
                        &[
                            ("Via", &via),
                            ("From", &from),
                            ("To", &to),
                            ("Call-ID", &call_id),
                            ("CSeq", &cseq),
                            ("X-GB-Ver", "3.0"),
                        ],
                        None,
                    );
                    Self::send_register_response(socket, addr, ingress, &response).await?;
                    return Ok(());
                }
            }

            let ip_str = addr.ip().to_string();
            // 设备的**真实信令传输方式**从 Via 头取（`SIP/2.0/UDP` / `SIP/2.0/TCP`）。
            //
            // 此前 `upsert_device` 的 transport / stream_mode 两个位置都传 `None`，
            // 于是 gb_device 这两列**永远是 NULL** —— 前端「国标设备」列表的
            // 「信令」「流模式」两列一直显示 "-"。
            //
            // 注意这里仍然传 `None`，真正的写入交给下面的
            // `fill_device_transport_if_missing`（**只在列为空时写**）：
            // `transport` 不只是展示值，它还决定 INVITE 走 UDP 还是 TCP
            // （见 play.rs 里 `device.transport.or(stream_mode)`），
            // 是管理员在设备编辑里可以指定的配置项。每次注册都无条件覆盖的话，
            // 管理员选的 TCP 会被设备的下一次注册（可能一小时后）悄悄改回去。
            let signal_transport = Self::transport_from_via(&via);
            db_device::upsert_device(
                pool,
                &device_id,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&ip_str),
                Some(addr.port() as i32),
                true,
                Some("zlmediakit-1"),
                &now,
            )
            .await?;
            // 补齐空值（新设备首次注册走这里；老设备的历史 NULL 也在这里补）：
            //   * transport  → Via 解析出的真实信令方式
            //   * stream_mode → UDP（GB28181 默认，与播放侧兜底一致）
            // 已有值一律不动，幂等。
            if let Err(e) = db_device::fill_device_transport_if_missing(
                pool,
                &device_id,
                signal_transport,
                Some(DEFAULT_STREAM_MODE),
                &now,
            )
            .await
            {
                tracing::warn!("补齐设备 {} 的信令/流模式失败: {}", device_id, e);
            }
            let versions: Vec<_> = req
                .ordered_headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("x-gb-ver"))
                .map(|(_, value)| value.as_str())
                .collect();
            let gb_version = match versions.as_slice() {
                [version] if version.len() <= 16 => {
                    let mut parts = version.split('.');
                    match (parts.next(), parts.next(), parts.next()) {
                        (Some(a), Some(b), None)
                            if !a.is_empty()
                                && !b.is_empty()
                                && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit()) =>
                        {
                            Some((*version).to_owned())
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            device_manager
                .register_authenticated_with_version(&device_id, addr, expires, ingress, gb_version)
                .await;
            if let Some(ref ws) = ws_state {
                ws.broadcast(
                    "deviceOnline",
                    serde_json::json!({
                        "deviceId": device_id,
                        "status": "online",
                    }),
                )
                .await;
            }
            tracing::info!("Device registered: {} (expires: {})", device_id, expires);

            // 设备刚上线时 manufacturer/model/firmware 全是 NULL，主动下一条
            // DeviceInfo 查询，等应答被 `persist_device_info_response` 落库。
            // 设备拒答/丢包也不影响注册本身。
            let sn = next_sip_command_sn();
            spawn_device_info_query_after_register(
                config.clone(),
                device_manager.clone(),
                socket.clone(),
                device_id.clone(),
                sn,
            );
        }

        let to_tag = generate_tag();
        // GB/T 28181-2022 §9.10.3 specifies unzoned XML time in Beijing time.
        let date = (chrono::Utc::now() + chrono::Duration::hours(8))
            .format("%Y-%m-%dT%H:%M:%S%.3f")
            .to_string();
        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                (
                    "To",
                    &format!("{};tag={}", to.trim_end_matches('>').trim(), to_tag),
                ),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                (
                    "Contact",
                    &format!(
                        "<sip:{}@{}:{}>;expires={}",
                        device_id,
                        addr.ip(),
                        addr.port(),
                        expires
                    ),
                ),
                ("Expires", &expires.to_string()),
                ("Date", &date),
                ("X-GB-Ver", "3.0"),
            ],
            None,
        );
        Self::send_register_response(socket, addr, ingress, &response).await?;

        Ok(())
    }

    /// 入站 INVITE 闸门用的「当前登记地址」（IP）。
    ///
    /// 地址与 `registered_signal_ip` 是同一份（只由带摘要鉴权的 REGISTER 写入），但多一条：
    /// 设备必须**此刻**是在线登记状态。注册过期后 `unregister` 只把内存里的条目标成离线、
    /// 地址还留着 —— Keepalive 闸门据此仍认它的心跳（心跳本来就用于续活），而 INVITE 会
    /// 让平台开收流端口，不该再认一个已经离线的登记。重启后在线设备由
    /// `restore_online_devices_from_db` 恢复成在线条目，所以重启本身不会把它们挡在外面。
    ///
    /// 内存里**没有**这个设备时才查库（且要求库里是在线行）。查不到就返回 `None`，
    /// 调用方据此拒绝这次 INVITE。
    async fn registered_invite_source_ip(
        device_manager: &Arc<DeviceManager>,
        pool: &Pool,
        device_id: &str,
    ) -> Option<String> {
        if let Some(device) = device_manager.get(device_id).await {
            if !device.online {
                return None;
            }
            return device.addr.map(|addr| addr.ip().to_string());
        }
        match db_device::get_device_by_device_id(pool, device_id).await {
            Ok(Some(d)) if d.on_line == Some(true) => d.ip,
            Ok(_) => None,
            Err(e) => {
                tracing::debug!("查询设备 {} 的已登记地址失败: {}", device_id, e);
                None
            }
        }
    }

    /// 取某设备**已登记**的信令地址（IP），用于 Keepalive 的来源校验。
    ///
    /// 「已登记」= 带摘要鉴权的 REGISTER 写下的那个地址：
    /// - 内存里的 `DeviceManager`（REGISTER 时写入；服务重启后由
    ///   `restore_online_devices_from_db` 从库里恢复）；
    /// - 内存没有就查库（设备在本进程启动前就注册过）。
    ///
    /// 查不到就返回 `None` —— 调用方据此**拒绝**这次心跳（无法确认来源身份，
    /// 宁可不心跳，不可错认）。
    async fn registered_signal_ip(
        device_manager: &Arc<DeviceManager>,
        pool: &Pool,
        device_id: &str,
    ) -> Option<String> {
        if let Some(addr) = device_manager.get_address(device_id).await {
            return Some(addr.ip().to_string());
        }
        match db_device::get_device_by_device_id(pool, device_id).await {
            Ok(Some(d)) => d.ip,
            Ok(None) => None,
            Err(e) => {
                tracing::debug!("查询设备 {} 的已登记地址失败: {}", device_id, e);
                None
            }
        }
    }

    async fn handle_message(
        req: SipRequest,
        addr: SocketAddr,
        config: &Arc<SipConfig>,
        device_manager: &Arc<DeviceManager>,
        pool: &Pool,
        socket: &Arc<UdpSocket>,
        ws_state: &Option<Arc<WsState>>,
        pending_request_manager: &Arc<PendingRequestManager>,
        zlm_client: &Option<Arc<ZlmClient>>,
        catalog_sync_manager: &Arc<CatalogSyncManager>,
    ) -> Result<()> {
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let via = req.response_via();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();
        let _content_type = req.header("content-type").cloned().unwrap_or_default();

        let device_id = Self::extract_device_id(&from).unwrap_or_default();
        let sn = req
            .header("cseq")
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(1);

        // Phase 1.3: 路由 MESSAGE 响应到 PendingRequestManager
        // 设备发送的 MESSAGE body 中包含 <Response> 时，调用 complete() 完成等待中的请求
        if let Some(ref body) = req.body {
            let is_response = body.contains("<Response") || body.contains("<Response>");
            if is_response {
                use crate::sip::gb28181::ResponseRouter;
                let router = ResponseRouter::new(pending_request_manager.clone());
                // 传入 device_id：Call-ID 匹配不上时用 (device, SN) 兜底关联。
                // 登记 pending 用的是 `di_/ds_/dc_{device}_{sn}`，而实际发包用的是
                // `msg_{device}_{时间戳}`，设备回显后者 —— 只按 Call-ID 关联时
                // 设备信息/状态查询必然超时（日志会打成 Unsolicited）。
                if let Some((cmd_type, xml)) =
                    router.route_message_response_with_device(body, &call_id, &device_id)
                {
                    tracing::debug!(
                        "PendingRequest completed for CallID {}: {:?}",
                        call_id,
                        cmd_type
                    );
                    // 解析结构化结果（可选：存入 DB 或通过 channel 通知调用方）
                    let _result = pending_request_manager.parse_response(cmd_type, &xml);
                }
            }
        }

        if let Some(body) = &req.body {
            let cmd_type = XmlParser::get_cmd_type(body);
            let sn = XmlParser::get_sn(body).unwrap_or(sn).to_string();
            tracing::debug!("MESSAGE from {} - CmdType: {:?}", device_id, cmd_type);

            // 这条 MESSAGE 是设备对**我们发出的查询**的应答，还是设备发起的查询？
            //
            // 修正：`DeviceInfo` / `DeviceStatus` / `MobilePosition` / `Alarm`
            // 四个分支此前**无条件**按"查询"处理并回一条应答 —— 设备回给我们的
            // `<Response>` 于是被当成新查询、我们再回一条……与真实设备（以及
            // 仓库自带的 SIP 模拟器）形成**无限循环**：日志里会看到同一设备每
            // 1.5~3 秒重复 DeviceInfo/DeviceStatus，既刷爆日志也不断重写 DB。
            // 只有 `Catalog` 分支本来就正确地分别处理 Query 与 Response，
            // 因此这里只对"纯查询型"的分支生效。
            let body_is_response = body.contains("<Response") || body.contains("<Response>");

            /// 对设备的 MESSAGE（无论 Query 还是 Response）都必须回 200 OK。
            macro_rules! ack_message {
                () => {{
                    let response = Parser::generate_response(
                        200,
                        "OK",
                        &[
                            ("Via", &via),
                            ("From", &from),
                            ("To", &to),
                            ("Call-ID", &call_id),
                            ("CSeq", &cseq),
                        ],
                        None,
                    );
                    Self::send_response(socket, addr, &response).await?;
                    return Ok(());
                }};
            }

            // B2: 上级平台用自己的 server_gb_id 发起请求，兼容旧的 device_gb_id 查找方式。
            let upstream_platform = if !body_is_response
                && matches!(
                    cmd_type.as_deref(),
                    Some("Catalog" | "DeviceInfo" | "DeviceStatus" | "RecordInfo")
                ) {
                match db_platform::get_by_server_gb_id(pool, &device_id).await? {
                    Some(platform) => Some(platform),
                    None => db_platform::get_by_device_gb_id(pool, &device_id).await?,
                }
            } else {
                None
            };
            let query_target =
                XmlParser::get_device_id(body).unwrap_or_else(|| config.device_id.clone());
            if let Some(platform) = upstream_platform.filter(|_| query_target == config.device_id) {
                match cmd_type.as_deref() {
                    Some("Catalog") => {
                        return Self::handle_catalog_for_platform(
                            platform.id,
                            config,
                            &device_id,
                            &sn,
                            pool,
                            addr,
                            &from,
                            &to,
                            &via,
                            &call_id,
                            &cseq,
                            socket,
                        )
                        .await;
                    }
                    Some("DeviceInfo") => {
                        return Self::handle_device_info_for_platform(
                            &config.device_id,
                            &sn,
                            addr,
                            &from,
                            &to,
                            &via,
                            &call_id,
                            &cseq,
                            socket,
                        )
                        .await;
                    }
                    Some("DeviceStatus") => {
                        return Self::handle_device_status_for_platform(
                            &config.device_id,
                            &sn,
                            addr,
                            &from,
                            &to,
                            &via,
                            &call_id,
                            &cseq,
                            socket,
                        )
                        .await;
                    }
                    Some("RecordInfo") => {
                        return Self::handle_record_info_for_platform(
                            body,
                            &config.device_id,
                            &sn,
                            addr,
                            &from,
                            &to,
                            &via,
                            &call_id,
                            &cseq,
                            socket,
                            zlm_client,
                        )
                        .await;
                    }
                    _ => {} // fall through to existing routing
                }
            }

            match cmd_type.as_deref() {
                Some("Keepalive") | Some("keepalive") => {
                    let now = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
                    if let Some(dev_id) = XmlParser::get_device_id(body) {
                        // ── 安全闸门：Keepalive 不带鉴权，地址不能由它改写 ──────
                        //
                        // MESSAGE 在 GB28181 里没有摘要认证，平台这条路径上也**没有**
                        // 任何校验，而这里的设备号取自 **XML 正文** —— 正文里的
                        // `<DeviceID>` 可以任意填。
                        //
                        // 修复前这里无条件把「本次的来源地址」写进库（ip/port）与
                        // 内存（`device_manager.update_keepalive`），于是任何能连到
                        // SIP 端口的人发一条 MESSAGE，就能把**任意已注册设备**的
                        // 信令地址改到自己名下 —— 而信令地址正是平台**全部出站
                        // 信令**的目标（19 处 `get_address()` 调用点：点播/回放/
                        // 下载的 INVITE、PTZ、目录查询、SUBSCRIBE、BYE……），
                        // 后果是设备被劫持，且平台变成可探测任意 host:port 的
                        // 出站跳板。
                        //
                        // 现在：**地址只由带摘要鉴权的 REGISTER 写入**
                        // （`handle_register` 写的就是 REGISTER 的源地址），
                        // Keepalive 只在「来源 IP 与已登记地址一致」时刷新存活状态，
                        // 且**不再写地址**。
                        let registered_ip =
                            Self::registered_signal_ip(device_manager, pool, &dev_id).await;
                        if crate::sip::gb28181::device::keepalive_source_allowed(
                            &addr,
                            registered_ip.as_deref(),
                        ) {
                            // 只刷新在线状态；ip/port 传 None → COALESCE 保持原值
                            db_device::update_device_online(pool, &dev_id, true, None, None, &now)
                                .await?;
                            // 顺手补齐「信令 / 流模式」两列的空值。
                            //
                            // 修复前注册流程从没写过这两列，历史设备全是 NULL；
                            // 而设备重新注册可能要等一小时（register_timeout 默认 3600s）。
                            // 心跳是每设备 60s 一次（heart_beat_interval 默认值），
                            // 借它把老数据在**一个心跳周期内**补上，用户不用干等。
                            //
                            // `fill_..._if_missing` 是幂等的（已有值不覆盖），
                            // 所以之后的每次心跳都只是一条 no-op UPDATE。
                            let signal_transport = Self::transport_from_via(&via);
                            if let Err(e) = db_device::fill_device_transport_if_missing(
                                pool,
                                &dev_id,
                                signal_transport,
                                Some(DEFAULT_STREAM_MODE),
                                &now,
                            )
                            .await
                            {
                                tracing::debug!("补齐设备 {} 的信令/流模式失败: {}", dev_id, e);
                            }
                            device_manager.update_keepalive(&dev_id).await;
                        } else {
                            tracing::warn!(
                                "Keepalive 来源 {} 与设备 {} 的已登记地址 {:?} 不一致 —— 已忽略 \
                                 （信令地址只由带摘要鉴权的 REGISTER 改写）",
                                addr,
                                dev_id,
                                registered_ip
                            );
                        }
                    }
                    tracing::debug!("Keepalive from device: {}", device_id);
                }
                Some("Catalog") => {
                    // 上级设备以两种方式与我们通信:
                    // 1. 它查询我们的目录(body 为空或仅 <?xml...?>):当作 Query 处理,
                    //    返回本级目录。
                    // 2. 它响应我们之前发出的 Catalog Query(body 含 <Response> 与
                    //    <DeviceList><Item>...):需要把下级通道 upsert 到
                    //    gb_device_channel,设备列表才能显示通道。
                    if body.contains("<Response") {
                        // Phase 3.x: 与 handle_notify 同路径,把响应里的通道落库。
                        // The body identifies the query target, which can be a
                        // region or child channel. The SIP sender owns the
                        // catalog session and its persisted entries.
                        let device_id_for_catalog = if device_id.is_empty() {
                            XmlParser::get_device_id(body).unwrap_or_default()
                        } else {
                            device_id.clone()
                        };
                        let (sum_num, channels) = XmlParser::parse_catalog_channels(body);
                        tracing::info!(
                            "Catalog RESPONSE from {}: {} channels (SumNum={:?})",
                            device_id_for_catalog,
                            channels.len(),
                            sum_num,
                        );
                        if catalog_sync_manager.is_stale_packet(&device_id_for_catalog, body) {
                            tracing::warn!(
                                "Ignoring stale Catalog RESPONSE before channel upsert: device={}",
                                device_id_for_catalog
                            );
                        } else {
                            for ch in &channels {
                                if let Err(e) =
                                    crate::sip::gb28181::catalog_sync::persist_catalog_item(
                                        pool,
                                        &device_id_for_catalog,
                                        ch,
                                    )
                                    .await
                                {
                                    tracing::warn!("upsert channel {} failed: {}", ch.device_id, e);
                                }
                            }

                            // 分页聚合：设备可能把目录分若干页返回（SumNum 为总条目数），
                            // 这里按 (device_id, sn) 累计唯一条目，收齐后 flush 并记录
                            // 同步完成状态；上面的逐包 upsert 保留作为兜底，
                            // 这样即使设备少发了最后一页也不会丢已收到的通道。
                            match catalog_sync_manager
                                .handle_packet(&device_id_for_catalog, body)
                                .await
                            {
                                Ok(true) => tracing::info!(
                                    "Catalog sync complete for {}",
                                    device_id_for_catalog
                                ),
                                Ok(false) => {}
                                Err(e) => tracing::warn!(
                                    "Catalog sync flush failed for {}: {}",
                                    device_id_for_catalog,
                                    e
                                ),
                            }
                        }

                        // 回复 200 OK(MESSAGE 也要求回复 200)
                        let response = Parser::generate_response(
                            200,
                            "OK",
                            &[
                                ("Via", &via),
                                ("From", &from),
                                ("To", &to),
                                ("Call-ID", &call_id),
                                ("CSeq", &cseq),
                            ],
                            None,
                        );
                        Self::send_response(socket, addr, &response).await?;
                        return Ok(());
                    }

                    // 否则当作 Query 处理
                    Self::handle_catalog(
                        body, &device_id, &sn, pool, addr, &from, &to, &via, &call_id, &cseq,
                        socket,
                    )
                    .await?;
                    return Ok(());
                }
                Some("DeviceInfo") => {
                    // 设备对我们的查询的应答：把厂家/型号/固件等落表，然后只回 200 OK，
                    // 不要把应答再次当成新查询回一条（避免与设备无限循环）。
                    if body_is_response {
                        if device_info_targets_source(&device_id, body) {
                            if let Err(e) =
                                persist_device_info_response(pool, &device_id, body).await
                            {
                                tracing::warn!(
                                    "DeviceInfo 应答落库失败 device={}: {}",
                                    device_id,
                                    e
                                );
                            }
                        }
                        ack_message!();
                    }
                    Self::handle_device_info(
                        body, &device_id, &sn, pool, addr, &from, &to, &via, &call_id, &cseq,
                        socket,
                    )
                    .await?;
                    return Ok(());
                }
                Some("DeviceStatus") => {
                    // 设备对我们的查询的应答：只回 200 OK，**不要**再当成查询回一条
                    if body_is_response {
                        ack_message!();
                    }
                    Self::handle_device_status(
                        body, &device_id, &sn, pool, addr, &from, &to, &via, &call_id, &cseq,
                        socket,
                    )
                    .await?;
                    return Ok(());
                }
                Some("MobilePosition") => {
                    // 设备对我们的查询的应答：只回 200 OK，**不要**再当成查询回一条
                    if body_is_response {
                        ack_message!();
                    }
                    Self::handle_mobile_position(
                        body, &device_id, &sn, pool, addr, &from, &to, &via, &call_id, &cseq,
                        socket,
                    )
                    .await?;
                    return Ok(());
                }
                Some("Alarm") => {
                    // 同上：应答不再当成新告警上报处理
                    if body_is_response {
                        ack_message!();
                    }
                    Self::handle_alarm(
                        body,
                        &device_id,
                        &sn,
                        pool,
                        addr,
                        &from,
                        &to,
                        &via,
                        &call_id,
                        &cseq,
                        socket,
                        ws_state,
                        pending_request_manager,
                    )
                    .await?;
                    return Ok(());
                }
                Some("RecordInfo") => {
                    Self::handle_record_info(
                        body, &device_id, &sn, pool, addr, &from, &to, &via, &call_id, &cseq,
                        socket, zlm_client,
                    )
                    .await?;
                    return Ok(());
                }
                Some("DeviceControl")
                | Some("DeviceConfig")
                | Some("ConfigDownload")
                | Some("PresetQuery")
                    if body_is_response =>
                {
                    // PendingResponseRouter 已按设备、命令类型和 SN 处理结果
                    // （预置位查询还核对应答里的 DeviceID 是不是被查询的通道）。
                    // MESSAGE 本身仍需 200 OK，且不要落入未知报文日志。
                    ack_message!();
                }
                _ => {
                    tracing::debug!("Unhandled MESSAGE body: {}", body);
                }
            }
        }

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_invite(
        req: SipRequest,
        addr: SocketAddr,
        config: &Arc<SipConfig>,
        device_manager: &Arc<DeviceManager>,
        session_manager: &Arc<SessionManager>,
        invite_session_manager: &Arc<InviteSessionManager>,
        talk_manager: &Arc<TalkManager>,
        zlm_client: &Option<Arc<ZlmClient>>,
        pool: &Pool,
        socket: &Arc<UdpSocket>,
        send_rtp_manager: &Arc<SendRtpManager>,
    ) -> Result<()> {
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let via = req.header("via").cloned().unwrap_or_default();
        let response_via = req.response_via();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();
        let _content_type = req.header("content-type").cloned().unwrap_or_default();

        let from_device = Self::extract_device_id(&from).unwrap_or_default();
        let to_device = Self::extract_device_id(&to).unwrap_or_default();

        // ── RFC 3261 §17.2.1：重传的请求必须得到**同一份**响应 ──────────
        //
        // 设备没收到 200 OK 时的**重发 INVITE**是正常行为；攻击者直接重放
        // 同一条 INVITE 也一样。此前这里**不做任何去重**，于是每次重传都会
        // 完整地重新处理一遍：① 新开一个 ZLM RTP 收流端口（200 OK 里通告的
        // `m=` 端口随之改变，而设备仍按**第一次** 200 OK 的端口推流 ⇒ 媒体
        // 落到孤儿端口，表现为「设备在线但一帧 RTP 都没有」）；② 同 Call-ID
        // 的旧会话被直接覆盖，旧端口再也无人回收 ⇒ 端口泄漏。
        //
        // 判据用 **Call-ID + Via + CSeq**（RFC 3261 §17.2.1 规定重传三者
        // 完全相同）；**不能**用 From —— 它在 UDP 上可随意伪造。
        let txn_key = crate::sip::gb28181::invite_txn::InviteTxnKey::new(&call_id, &via, &cseq);
        if let Some(cached) = crate::sip::gb28181::invite_txn::get_fresh_response(
            crate::sip::gb28181::invite_txn::invite_txn_cache(),
            &txn_key,
        ) {
            tracing::info!(
                "入站 INVITE 重传（Call-ID={} CSeq={}）—— 重发同一份响应，不再重开 RTP 端口",
                call_id,
                cseq
            );
            Self::send_response(socket, addr, &cached).await?;
            return Ok(());
        }

        tracing::info!(
            "INVITE from {} to {} - CallID: {}",
            from_device,
            to_device,
            call_id
        );

        // ── B50：来电方身份闸门 ──────────────────────────────────────────────
        //
        // 入站 INVITE 会让平台开收流端口（设备呼入、对讲回呼），或把本级的流推向
        // 对方 SDP 给的地址（上级平台点播本级通道）。此前这里不看来电方是谁：任何能访问
        // SIP 端口的主机报一个设备号、带一段 SDP 发一条 INVITE，平台就给它开端口，
        // 只剩端口池上限和超时清理兜底。
        //
        // 判据与 Keepalive 的安全闸门（B32）同一口径：
        //   * 设备呼入：`registered_invite_source_ip` 给出带摘要鉴权的 REGISTER 写下的地址，
        //     且设备此刻是在线登记状态（注册过期的登记不再算数），来源 IP 与之相同才放行。
        //     只比 IP 不比端口 —— NAT 换源端口很常见，对讲回呼也常用新的源端口。
        //   * 上级平台点播本级通道：来电方是**已配置的上级平台**（按国标 ID），它不是
        //     注册到本级的设备，不适用上面的判据。
        // 不满足时回 403，不开端口、不建会话。`[sip] require_registered_invite = false`
        // 回到旧行为。
        //
        // 局限如实写在这里：UDP 上来源 IP 可以被同网段的主机伪造，这道闸门把「任意主机」
        // 收紧到「知道某台在线设备的编号、并能冒用它的地址」，不是对 INVITE 的鉴权。
        let upstream = if from_device.is_empty() {
            None
        } else {
            db_platform::get_by_server_gb_id(pool, &from_device)
                .await
                .ok()
                .flatten()
        };
        let is_upstream = upstream.is_some();
        if config.require_registered_invite && !is_upstream {
            let registered_ip =
                Self::registered_invite_source_ip(device_manager, pool, &from_device).await;
            if !crate::sip::gb28181::device::keepalive_source_allowed(
                &addr,
                registered_ip.as_deref(),
            ) {
                tracing::warn!(
                    "入站 INVITE 被拒绝：来电方 {} 没有与来源 {} 一致的已登记地址（已登记 {:?}）—— \
                     未开收流端口、未建会话（Call-ID={}）",
                    from_device,
                    addr,
                    registered_ip,
                    call_id
                );
                let response = Parser::generate_response(
                    403,
                    "Forbidden",
                    &[
                        ("Via", &response_via),
                        ("From", &from),
                        ("To", &to),
                        ("Call-ID", &call_id),
                        ("CSeq", &cseq),
                    ],
                    None,
                );
                Self::send_response(socket, addr, &response).await?;
                return Ok(());
            }
        }

        let sdp_request_body = req.body.clone();
        let (stream_type, ssrc, _sdp_info) = if let Some(body) = &req.body {
            let sdp_info = Self::parse_sdp(body);
            let stream_type = sdp_info
                .get("s")
                .cloned()
                .unwrap_or_else(|| "Play".to_string());
            let ssrc = sdp_info.get("y").cloned();
            (stream_type, ssrc, Some(sdp_info))
        } else {
            ("Play".to_string(), None, None)
        };

        // Route to Talk handler for audio-only sessions
        if stream_type == "Talk" || stream_type == "InviteBack" {
            return Self::handle_talk_invite(
                req,
                addr,
                config,
                session_manager,
                talk_manager,
                zlm_client,
                socket,
            )
            .await;
        }

        // ── 级联：来电方是**已配置的上级平台** → 上级点播本级通道 ──
        //
        // 这与"设备呼入平台"语义完全不同：请求 URI 指向的是**本级通道**，
        // 对方 SDP 给的是**它自己的收流地址**，我们要把本级的流推过去。
        // 必须先判定身份，否则会走进下面的"设备呼入"逻辑（去解析设备 SDP、
        // 开 RTP server），既做不成级联，还会污染设备会话表。
        if let Some(upstream) = upstream {
            return Self::handle_cascade_pull_invite(
                &req,
                addr,
                config,
                session_manager,
                pool,
                zlm_client,
                socket,
                send_rtp_manager,
                upstream.id,
                &from_device,
                &from,
                &to,
                &response_via,
                &call_id,
                &cseq,
            )
            .await;
        }

        let channel_id = Self::extract_channel_id(&req.uri);
        if channel_id.is_empty() {
            tracing::warn!("Cannot extract channel ID from URI: {}", req.uri);
            Self::send_error_response(404, "Not Found", &req, addr, socket).await?;
            return Ok(());
        }

        session_manager
            .create(&call_id, &from_device, &channel_id, &stream_type)
            .await;

        let tag = generate_tag();
        session_manager
            .set_inbound_invite(&call_id, &via, &tag)
            .await;

        let response = Parser::generate_response(
            100,
            "Trying",
            &[
                ("Via", &response_via),
                ("From", &from),
                (
                    "To",
                    &format!("{};tag={}", to.trim_end_matches('>').trim(), tag),
                ),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        // 等待期间 CANCEL 到了：200 和 487 已由 handle_cancel 发出，这里不再应答。
        if session_manager.is_cancelled(&call_id).await {
            session_manager.remove(&call_id).await;
            return Ok(());
        }

        let response = Parser::generate_response(
            180,
            "Ringing",
            &[
                ("Via", &response_via),
                ("From", &from),
                (
                    "To",
                    &format!("{};tag={}", to.trim_end_matches('>').trim(), tag),
                ),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                (
                    "Contact",
                    &format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port),
                ),
                ("RSeq", "1"),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;

        let mut media_port = 10000u16;
        let mut zlm_stream_key: Option<String> = None;
        let mut error_occurred = false;

        if let Some(zlm) = zlm_client {
            if let Some(ref body) = sdp_request_body {
                if let Some(info) = SdpInfo::parse(body) {
                    let device_port = info.get_video_port().unwrap_or(5000);

                    let rtp_server = zlm
                        .open_rtp_server(&crate::zlm::OpenRtpServerRequest {
                            secret: zlm.secret.clone(),
                            stream_id: format!("{}${}", from_device, channel_id),
                            port: None,
                            use_tcp: Some(false),
                            rtp_type: Some(0),
                            recv_port: None,
                        })
                        .await;

                    match rtp_server {
                        Ok(rtp_info) => {
                            tracing::info!(
                                "RTP server opened: port={}, stream_id={}",
                                rtp_info.port,
                                rtp_info.stream_id
                            );
                            media_port = rtp_info.port;
                            zlm_stream_key = Some(rtp_info.stream_id);

                            // 修正：这里原本会去 `addStreamProxy` 拉
                            // `rtsp://{device_ip}:{sdp_m_port}/{channel}` ——
                            // 地址是**编造**的：国标设备不在 SDP 的 m= 端口上提供
                            // RTSP 服务（那个端口是它准备推 RTP 的端口），
                            // 设备编号也不是主机名。结果必然是代理失败 →
                            // `error_occurred = true` → 对来电方回 **503**，
                            // 连"设备呼入"这条路径都走不通。
                            //
                            // 正确语义见 RFC/国标：设备 INVITE 平台时是**设备要推流
                            // 给平台**（或上级平台点播本级），平台只需用自己刚开的
                            // RTP 收流端口应答 200 OK 即可，不需要反向拉流。
                            tracing::info!(
                                "入站 INVITE：已开 RTP 收流端口 {}（stream_id={}），直接应答 200 OK",
                                rtp_info.port,
                                zlm_stream_key.as_deref().unwrap_or("")
                            );
                            let _ = device_port; // SDP 中的设备端口仅用于日志/排障
                        }
                        Err(e) => {
                            tracing::error!("Failed to open RTP server: {}", e);
                            error_occurred = true;
                        }
                    }
                }
            }
        }

        if error_occurred {
            if !session_manager.begin_answer(&call_id).await {
                session_manager.remove(&call_id).await;
                return Ok(());
            }
            Self::send_error_response(503, "Service Unavailable", &req, addr, socket).await?;
            return Ok(());
        }

        // 端口开好、马上要发 200 OK 了。等 ZLM 开端口的这段时间里 CANCEL 可能已经到了
        // （对方已经收到 200 和 487）：认领不到应答权就不再应答，把刚开的端口还回去。
        if !session_manager.begin_answer(&call_id).await {
            if let (Some(zlm), Some(stream)) = (zlm_client.as_ref(), zlm_stream_key.as_deref()) {
                if let Err(error) = zlm
                    .close_rtp_server_eventually(
                        stream,
                        Some(media_port),
                        cleanup_queue::AFTER_FAILED_START,
                    )
                    .await
                {
                    tracing::warn!(
                        "入站 INVITE 被取消后收回收流端口失败，稍后重试 stream={}: {}",
                        stream,
                        error
                    );
                }
            }
            session_manager.remove(&call_id).await;
            tracing::info!(
                "入站 INVITE 在等待应答时被取消，不再应答 - CallID: {}",
                call_id
            );
            return Ok(());
        }

        let ssrc_str = ssrc.unwrap_or_else(|| "0100000001".to_string());
        let response_body = build_invite_sdp(&config.ip, media_port, &stream_type, Some(&ssrc_str));

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &response_via),
                ("From", &from),
                (
                    "To",
                    &format!("{};tag={}", to.trim_end_matches('>').trim(), tag),
                ),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                (
                    "Contact",
                    &format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port),
                ),
                ("Content-Type", "Application/SDP"),
            ],
            Some(&response_body),
        );
        Self::send_response(socket, addr, &response).await?;
        // 记下这份响应：后续**同一条**请求的重传必须原样重发它
        // （含同一个 SDP、同一个收流端口），而不是重新处理。
        crate::sip::gb28181::invite_txn::remember_response(
            crate::sip::gb28181::invite_txn::invite_txn_cache(),
            txn_key.clone(),
            response.clone(),
        );

        if let Some(ref stream_key) = zlm_stream_key {
            // 同 Call-ID 的**旧**会话（另一个 branch 的新尝试，不是重传）会被
            // `create()` 直接覆盖 —— 旧会话持有的 ZLM 收流端口随之丢失，
            // 没有任何地方再 `close_rtp_server` ⇒ 收流端口泄漏。
            // 覆盖前先回收旧端口。
            if let Some(old) = invite_session_manager.get(&call_id).await {
                if let Some(old_stream) = old.zlm_stream_id.as_ref() {
                    if zlm_stream_key.as_ref() != Some(old_stream) {
                        if let Some(zlm) = zlm_client.as_ref() {
                            if let Err(e) = zlm
                                .close_rtp_server_eventually(
                                    old_stream,
                                    old.rtp_port,
                                    cleanup_queue::AFTER_BYE,
                                )
                                .await
                            {
                                tracing::warn!(
                                    "回收旧 INVITE 会话的 ZLM 收流端口失败，稍后重试 stream={}: {}",
                                    old_stream,
                                    e
                                );
                            } else {
                                tracing::info!("已回收旧 INVITE 会话的收流端口 {}", old_stream);
                            }
                        }
                    }
                }
            }

            let mut invite_session = crate::sip::gb28181::invite_session::InviteSession::new(
                &call_id,
                &from_device,
                &channel_id,
                crate::sip::gb28181::invite_session::StreamType::Play,
                addr,
            );
            invite_session.set_sdp(sdp_request_body.as_deref().unwrap_or(""));
            invite_session.set_zlm_stream(stream_key, "rtp");
            invite_session.status = InviteSessionStatus::Ringing;
            invite_session_manager.create(invite_session).await;
        }

        // B3: 若本通道存在级联 SendRtp 会话（上级平台点播本级），则触发 ZLM startSendRtp
        // 把本级收到的设备 RTP 转发到上级 IP:port。
        if let (Some(zlm), Some(stream_key)) = (zlm_client.as_ref(), zlm_stream_key.as_ref()) {
            let cascade_sessions = send_rtp_manager.get_by_channel(&channel_id);
            for session in cascade_sessions {
                let channel_id_for_log = channel_id.clone();
                tracing::info!(
                    "B3 cascade startSendRtp: channel={} -> upstream={}:{} ssrc={} stream={}",
                    channel_id_for_log,
                    session.upstream_host,
                    session.upstream_port,
                    session.upstream_ssrc,
                    stream_key,
                );
                let rtp_app = "rtp".to_string();
                let stream_id = stream_key.clone();
                let ssrc = session.upstream_ssrc.clone();
                // 同上：`dst_url` 只放主机，端口走 `dst_port`
                let dst_url = session.upstream_host.clone();
                let dst_port = session.upstream_port;
                let upstream_host = session.upstream_host.clone();
                let upstream_port = session.upstream_port;
                let zlm_clone = zlm.clone();
                let mgr_for_backfill = send_rtp_manager.clone();
                let channel_for_backfill = channel_id.clone();
                let stream_for_backfill = stream_id.clone();
                tokio::spawn(async move {
                    if let Err(e) = zlm_clone
                        .start_send_rtp(
                            "__defaultVhost__",
                            &rtp_app,
                            &stream_id,
                            &ssrc,
                            &dst_url,
                            dst_port,
                            true, // is_udp
                            Some(0),
                            // 国标级联要求 PS 封装（与 drain_cascade_pulls 保持一致）
                            true,
                        )
                        .await
                    {
                        tracing::error!(
                            "B3 startSendRtp failed for channel {} -> {}:{} : {}",
                            channel_id_for_log,
                            upstream_host,
                            upstream_port,
                            e,
                        );
                    } else {
                        // 回填 ZLM 流标识：BYE 时要用它（或 ssrc）才能停掉推流
                        mgr_for_backfill
                            .set_stream_by_channel(&channel_for_backfill, &stream_for_backfill);
                    }
                });
            }
        }

        tracing::info!(
            "INVITE 200 OK sent - stream: {}, port: {}",
            stream_type,
            media_port
        );
        Ok(())
    }

    /// 处理**上级平台点播本级通道**的 INVITE（级联拉流）。
    ///
    /// 与设备呼入的区别：
    /// * 来电方是 `gb_platform` 里已注册的上级平台；
    /// * 通道属于**本级**（要反查它挂在哪个国标设备下）；
    /// * 对方 SDP 是它的收流地址 ⇒ 我们用 `startSendRtp` 把本级流推过去。
    ///
    /// 流程：
    /// 1. 解析上级 SDP（`c=` / `m=video` / `y=`）；
    /// 2. `Subject` 或 URI 取本级通道，反查所属设备；
    /// 3. 为本次级联开一个专用发送端口（应答 SDP 里通告给上级，
    ///    并作为 `startSendRtp` 的 `src_port`，保证上级看到的源端口一致）；
    /// 4. 预登记 SendRtp 会话（`SendRtpManager`）；
    /// 5. 100 → 180 → 200 OK（带本级 SDP）；
    /// 6. 入队 `CascadePullRequest`，由后台任务拉起设备流并 startSendRtp。
    #[allow(clippy::too_many_arguments)]
    async fn handle_cascade_pull_invite(
        req: &SipRequest,
        addr: SocketAddr,
        config: &Arc<SipConfig>,
        session_manager: &Arc<SessionManager>,
        pool: &Pool,
        zlm_client: &Option<Arc<ZlmClient>>,
        socket: &Arc<UdpSocket>,
        send_rtp_manager: &Arc<SendRtpManager>,
        platform_db_id: i32,
        platform_id: &str,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
    ) -> Result<()> {
        let sdp = req.body.clone().unwrap_or_default();
        let (upstream_host, upstream_port, upstream_ssrc) = match parse_cascade_invite_sdp(&sdp) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    "级联 INVITE 的 SDP 无法解析（platform={} call_id={}）: {}",
                    platform_id,
                    call_id,
                    e
                );
                Self::send_error_response(400, "Bad Request", req, addr, socket).await?;
                return Ok(());
            }
        };

        // 通道：优先 Subject 的第 1 段（`<通道>:<ssrc>,<本级>:0`），其次 URI
        let channel_id = Self::extract_channel_from_subject(req)
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| Self::extract_channel_id(&req.uri));
        if channel_id.is_empty() {
            tracing::warn!("级联 INVITE 无法确定本级通道: uri={}", req.uri);
            Self::send_error_response(404, "Not Found", req, addr, socket).await?;
            return Ok(());
        }

        let alias =
            db_device::resolve_platform_channel_alias(pool, platform_db_id, &channel_id).await;
        let mapped = match alias {
            Ok(Some(target)) => Ok(Some(target)),
            Ok(None) => db_device::get_channel_by_channel_id(pool, &channel_id)
                .await
                .map(|row| row.and_then(|row| row.device_id.zip(row.gb_device_id))),
            Err(error) => Err(error),
        };
        let (device_id, channel_id) = match mapped {
            Ok(Some((device, channel))) if !device.is_empty() => (device, channel),
            Ok(_) => {
                tracing::warn!(
                    "级联 INVITE: 未找到上级平台 {} 的通道 {}",
                    platform_id,
                    channel_id
                );
                Self::send_error_response(404, "Not Found", req, addr, socket).await?;
                return Ok(());
            }
            Err(error) => {
                tracing::error!("级联 INVITE 查询通道 {} 失败: {}", channel_id, error);
                Self::send_error_response(500, "Server Internal Error", req, addr, socket).await?;
                return Ok(());
            }
        };

        let to_untagged = to.trim_end_matches('>').trim().to_string();
        let contact = format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port);
        let invite_via = req.header("via").map(String::as_str).unwrap_or_default();

        // 等待应答期间同一事务的 INVITE 重传（200 还没发出去，事务缓存里还没有它）：
        // 只重发 180，沿用第一次的 To tag，不再分配第二个发送端口。
        if let Some(pending) = session_manager.get(call_id).await {
            let same_transaction = pending.to_tag.is_some()
                && pending
                    .via_header
                    .as_deref()
                    .is_some_and(|seen| same_invite_transaction(seen, invite_via));
            if same_transaction {
                let to_tagged = match pending.to_tag.as_deref() {
                    Some(tag) => format!("{to_untagged};tag={tag}"),
                    None => to_untagged.clone(),
                };
                let ringing = Parser::generate_response(
                    180,
                    "Ringing",
                    &[
                        ("Via", via),
                        ("From", from),
                        ("To", &to_tagged),
                        ("Call-ID", call_id),
                        ("CSeq", cseq),
                        ("Contact", &contact),
                    ],
                    None,
                );
                Self::send_response(socket, addr, &ringing).await?;
                return Ok(());
            }
        }

        let tag = generate_tag();
        let to_tagged = format!("{};tag={tag}", to_untagged);
        // 登记成「等应答的入站 INVITE」：100/180 之后、200 之前（等 ZLM 分配发送端口的
        // 那段时间）到的 CANCEL 才有对象可取消，才能回 200 加 487（见 handle_cancel）。
        session_manager
            .create(call_id, platform_id, &channel_id, "CascadePull")
            .await;
        session_manager
            .set_inbound_invite(call_id, invite_via, &tag)
            .await;

        // 100 Trying / 180 Ringing：先稳住上级的事务层
        for (code, reason) in [(100u16, "Trying"), (180, "Ringing")] {
            let r = Parser::generate_response(
                code,
                reason,
                &[
                    ("Via", via),
                    ("From", from),
                    ("To", &to_tagged),
                    ("Call-ID", call_id),
                    ("CSeq", cseq),
                    ("Contact", &contact),
                ],
                None,
            );
            Self::send_response(socket, addr, &r).await?;
        }

        // 专用发送端口：应答 SDP 的 m= 与 startSendRtp 的 src_port 用同一个，
        // 否则上级看到的 RTP 源端口与 SDP 通告的不一致，多数上级平台会丢弃。
        let send_stream_id = format!("cascade_{}_{}", platform_id, channel_id);
        let mut local_send_port = 0u16;
        if let Some(zlm) = zlm_client {
            match zlm
                .open_rtp_server(&crate::zlm::OpenRtpServerRequest {
                    secret: zlm.secret.clone(),
                    stream_id: send_stream_id.clone(),
                    port: Some(0),
                    use_tcp: Some(false),
                    rtp_type: Some(0),
                    recv_port: None,
                })
                .await
            {
                Ok(info) => local_send_port = info.port,
                Err(e) => tracing::warn!(
                    "级联拉流：为 {} 分配发送端口失败（应答 SDP 将以 0 端口回复）: {}",
                    send_stream_id,
                    e
                ),
            }
        }

        // 等端口期间 CANCEL 到了（200 和 487 已由 handle_cancel 发出）：不再应答，
        // 把刚分配的发送端口还回去，也不登记对话、不排拉流任务。
        if !session_manager.begin_answer(call_id).await {
            if let (Some(zlm), true) = (zlm_client.as_ref(), local_send_port != 0) {
                if let Err(error) = zlm
                    .close_rtp_server_eventually(
                        &send_stream_id,
                        Some(local_send_port),
                        cleanup_queue::AFTER_FAILED_START,
                    )
                    .await
                {
                    tracing::warn!(
                        "级联 INVITE 被 CANCEL 后没能收回发送端口 {}（{}）: {}",
                        local_send_port,
                        send_stream_id,
                        error
                    );
                }
            }
            session_manager.remove(call_id).await;
            return Ok(());
        }

        let media_ip = config
            .stream_ip
            .clone()
            .or_else(|| config.sdp_ip.clone())
            .unwrap_or_else(|| config.ip.clone());
        let answer_sdp = build_invite_sdp(&media_ip, local_send_port, "Play", Some(&upstream_ssrc));

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", &to_tagged),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Contact", &contact),
                ("Content-Type", "Application/SDP"),
            ],
            Some(&answer_sdp),
        );
        Self::send_response(socket, addr, &response).await?;
        // 对话此后由 SendRtpManager 跟踪（BYE、媒体丢失都按它走）；事务条目留着会让
        // 迟到的 CANCEL 被当成「还没应答」。
        session_manager.remove(call_id).await;
        // 记下这份 200：之后迟到的 CANCEL 据此知道 INVITE 已经应答（见 handle_cancel）。
        crate::sip::gb28181::invite_txn::remember_response(
            crate::sip::gb28181::invite_txn::invite_txn_cache(),
            crate::sip::gb28181::invite_txn::InviteTxnKey::new(
                call_id,
                req.header("via").map(String::as_str).unwrap_or_default(),
                cseq,
            ),
            response.clone(),
        );

        // 预登记 SendRtp 会话（cascade_call_id 与 BYE 关停逻辑保持一致）
        let cascade_call_id = format!("cascade_{}_{}", platform_id, channel_id);
        send_rtp_manager.handle_upstream_invite(
            cascade_call_id.clone(),
            platform_id.to_string(),
            channel_id.clone(),
            upstream_host.clone(),
            upstream_port,
            upstream_ssrc.clone(),
        );

        send_rtp_manager.bind_sip_dialog(&cascade_call_id, call_id);

        cascade_pull_queue().lock().await.push(CascadePullRequest {
            platform_id: platform_id.to_string(),
            channel_id: channel_id.clone(),
            device_id: device_id.clone(),
            upstream_host: upstream_host.clone(),
            upstream_port,
            upstream_ssrc: upstream_ssrc.clone(),
            local_send_port,
            created_at: std::time::Instant::now(),
        });

        tracing::info!(
            "级联点播：platform={} 通道={} 设备={} → 上级 {}:{} ssrc={} 本端发送端口={}",
            platform_id,
            channel_id,
            device_id,
            upstream_host,
            upstream_port,
            upstream_ssrc,
            local_send_port
        );
        Ok(())
    }

    /// 从 `Subject` 头取本级通道 ID。
    ///
    /// 国标级联的 Subject 形如 `<通道编码>:<发送端序列号>,<接收方编码>:<ssrc>`
    /// （多数设备都按这个形状发）。取第 1 段冒号前的部分。
    fn extract_channel_from_subject(req: &SipRequest) -> Option<String> {
        let subject = req.header("subject")?;
        let first = subject.split(',').next()?.trim();
        let channel = first.split(':').next()?.trim();
        if channel.is_empty() {
            None
        } else {
            Some(channel.to_string())
        }
    }

    async fn handle_talk_invite(
        req: SipRequest,
        addr: SocketAddr,
        config: &Arc<SipConfig>,
        session_manager: &Arc<SessionManager>,
        talk_manager: &Arc<TalkManager>,
        zlm_client: &Option<Arc<ZlmClient>>,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let via = req.response_via();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();

        let from_device = Self::extract_device_id(&from).unwrap_or_default();
        let channel_id = Self::extract_channel_id(&req.uri);

        tracing::info!(
            "TALK INVITE from {} channel {} - CallID: {}",
            from_device,
            channel_id,
            call_id
        );

        let tag = generate_tag();
        // 这里的登记只为应答前的 CANCEL 服务；对话本身由 TalkManager 跟踪。
        session_manager
            .create(&call_id, &from_device, &channel_id, "Talk")
            .await;
        session_manager
            .set_inbound_invite(
                &call_id,
                req.header("via").map(String::as_str).unwrap_or_default(),
                &tag,
            )
            .await;

        let response = Parser::generate_response(
            100,
            "Trying",
            &[
                ("Via", &via),
                ("From", &from),
                (
                    "To",
                    &format!("{};tag={}", to.trim_end_matches('>').trim(), tag),
                ),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        // 等待期间 CANCEL 到了：200 和 487 已由 handle_cancel 发出，这里不再应答。
        if session_manager.is_cancelled(&call_id).await {
            session_manager.remove(&call_id).await;
            return Ok(());
        }

        let mut media_port = 15000u16;
        let mut zlm_stream_id: Option<String> = None;

        if let Some(zlm) = zlm_client {
            let device_ip = if let Some(received) = Self::get_received_from_via(&via) {
                received
            } else {
                addr.ip().to_string()
            };

            let talk_stream_id = format!("talk/{}/{}", from_device, channel_id);

            let rtp_server = zlm
                .open_rtp_server(&crate::zlm::OpenRtpServerRequest {
                    secret: zlm.secret.clone(),
                    stream_id: talk_stream_id.clone(),
                    port: None,
                    use_tcp: Some(false),
                    rtp_type: Some(1),
                    recv_port: None,
                })
                .await;

            match rtp_server {
                Ok(rtp_info) => {
                    tracing::info!(
                        "Talk RTP server opened: port={}, stream_id={}",
                        rtp_info.port,
                        rtp_info.stream_id
                    );
                    media_port = rtp_info.port;
                    zlm_stream_id = Some(rtp_info.stream_id);

                    let add_proxy_req = crate::zlm::AddStreamProxyRequest {
                        secret: zlm.secret.clone(),
                        vhost: "__defaultVhost__".to_string(),
                        app: "rtp".to_string(),
                        stream: talk_stream_id.clone(),
                        url: format!("rtsp://{}:8554/{}", device_ip, channel_id),
                        rtp_type: Some(1),
                        timeout_sec: Some(3600.0),
                        enable_hls: Some(false),
                        enable_mp4: Some(false),
                        enable_rtsp: Some(true),
                        enable_rtmp: Some(false),
                        enable_fmp4: Some(false),
                        enable_ts: Some(false),
                        enable_audio: Some(true),
                    };

                    match zlm.add_stream_proxy(&add_proxy_req).await {
                        Ok(proxy_key) => {
                            tracing::info!("Talk ZLM stream proxy started: {}", proxy_key);
                        }
                        Err(e) => {
                            tracing::error!("Failed to start talk ZLM stream proxy: {}", e);
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to open talk RTP server: {}", e);
                    if !session_manager.begin_answer(&call_id).await {
                        session_manager.remove(&call_id).await;
                        return Ok(());
                    }
                    Self::send_error_response(503, "Service Unavailable", &req, addr, socket)
                        .await?;
                    return Ok(());
                }
            }
        }

        // 马上要发 200 OK 了。等 ZLM 开端口的这段时间里 CANCEL 可能已经到了：
        // 认领不到应答权就不再应答，把刚开的端口还回去。
        if !session_manager.begin_answer(&call_id).await {
            if let (Some(zlm), Some(stream)) = (zlm_client.as_ref(), zlm_stream_id.as_deref()) {
                if let Err(error) = zlm
                    .close_rtp_server_eventually(
                        stream,
                        Some(media_port),
                        cleanup_queue::AFTER_FAILED_START,
                    )
                    .await
                {
                    tracing::warn!(
                        "入站对讲 INVITE 被取消后收回收流端口失败，稍后重试 stream={}: {}",
                        stream,
                        error
                    );
                }
            }
            session_manager.remove(&call_id).await;
            tracing::info!(
                "入站对讲 INVITE 在等待应答时被取消，不再应答 - CallID: {}",
                call_id
            );
            return Ok(());
        }

        let mut talk_session =
            crate::sip::gb28181::talk::TalkSession::new(&call_id, &from_device, &channel_id);
        talk_session.set_device_info(&addr.ip().to_string(), addr.port());
        talk_session.set_local_port(media_port);
        if let Some(ref stream_id) = zlm_stream_id {
            talk_session.set_zlm_stream(stream_id);
        }
        talk_session.status = TalkStatus::Ringing;
        talk_manager
            .create(&call_id, &from_device, &channel_id)
            .await;
        talk_manager.update(&talk_session).await;

        let response_body = build_audio_sdp(&config.ip, media_port);
        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                (
                    "To",
                    &format!("{};tag={}", to.trim_end_matches('>').trim(), tag),
                ),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                (
                    "Contact",
                    &format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port),
                ),
                ("Content-Type", "Application/SDP"),
            ],
            Some(&response_body),
        );
        Self::send_response(socket, addr, &response).await?;
        // 记下这份 200：之后迟到的 CANCEL 据此知道 INVITE 已经应答，重传的 INVITE 原样重发。
        crate::sip::gb28181::invite_txn::remember_response(
            crate::sip::gb28181::invite_txn::invite_txn_cache(),
            crate::sip::gb28181::invite_txn::InviteTxnKey::new(
                &call_id,
                req.header("via").map(String::as_str).unwrap_or_default(),
                &cseq,
            ),
            response.clone(),
        );
        session_manager.remove(&call_id).await;

        tracing::info!("TALK INVITE 200 OK sent - port: {}", media_port);
        Ok(())
    }

    async fn handle_ack(
        req: SipRequest,
        session_manager: &Arc<SessionManager>,
        invite_session_manager: &Arc<InviteSessionManager>,
        talk_manager: &Arc<TalkManager>,
    ) -> Result<()> {
        let call_id = req.call_id().cloned().unwrap_or_default();
        session_manager
            .update_status(&call_id, SessionStatus::Active)
            .await;

        if let Some(mut session) = invite_session_manager.get(&call_id).await {
            session.status = InviteSessionStatus::Active;
            session.update_activity();
            invite_session_manager.update(&session).await;
        }

        if let Some(mut session) = talk_manager.get(&call_id).await {
            session.status = TalkStatus::Active;
            session.update_activity();
            talk_manager.update(&session).await;
        }

        tracing::info!("ACK received - CallID: {}", call_id);
        Ok(())
    }

    async fn handle_bye(
        req: SipRequest,
        session_manager: &Arc<SessionManager>,
        invite_session_manager: &Arc<InviteSessionManager>,
        talk_manager: &Arc<TalkManager>,
        zlm_client: &Option<Arc<ZlmClient>>,
        socket: &Arc<UdpSocket>,
        addr: SocketAddr,
        send_rtp_manager: &Arc<SendRtpManager>,
    ) -> Result<()> {
        let call_id = req.call_id().cloned().unwrap_or_default();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let via = req.response_via();
        let cseq = req.header("cseq").cloned().unwrap_or_default();

        let invite_session = invite_session_manager.get(&call_id).await;
        let known_invite = invite_session.is_some();
        if let Some(mut session) = invite_session {
            if session.stream_type == StreamType::Play {
                if let Some(stream_id) = session.zlm_stream_id.clone() {
                    let _guard = invite_session_manager
                        .live_stream_lock(&stream_id)
                        .lock()
                        .await;
                    let current = invite_session_manager.get(&call_id).await;
                    let owner = invite_session_manager
                        .get_by_zlm_stream_id(&stream_id)
                        .await;
                    if current
                        .as_ref()
                        .is_some_and(|s| s.status != InviteSessionStatus::Terminated)
                        && owner.as_ref().is_some_and(|s| s.call_id == call_id)
                    {
                        if let Some(zlm) = zlm_client.as_ref() {
                            let port = current.as_ref().and_then(|session| session.rtp_port);
                            if let Err(e) = zlm
                                .close_rtp_server_eventually(
                                    &stream_id,
                                    port,
                                    cleanup_queue::AFTER_BYE,
                                )
                                .await
                            {
                                tracing::warn!(
                                    "ZLM stream {} left open after BYE, retried later: {}",
                                    stream_id,
                                    e
                                );
                            } else {
                                tracing::info!("ZLM stream closed: {}", stream_id);
                            }
                        }
                    }
                    if let Some(mut current) = current {
                        current.status = InviteSessionStatus::Terminated;
                        invite_session_manager.update(&current).await;
                    }
                } else {
                    session.status = InviteSessionStatus::Terminated;
                    invite_session_manager.update(&session).await;
                }
            } else {
                if let Some(ref zlm) = zlm_client {
                    if let Some(ref stream_id) = session.zlm_stream_id {
                        if let Err(e) = zlm
                            .close_rtp_server_eventually(
                                stream_id,
                                session.rtp_port,
                                cleanup_queue::AFTER_BYE,
                            )
                            .await
                        {
                            tracing::warn!(
                                "ZLM stream {} left open after BYE, retried later: {}",
                                stream_id,
                                e
                            );
                        } else {
                            tracing::info!("ZLM stream closed: {}", stream_id);
                        }
                    }
                }
                session.status = InviteSessionStatus::Terminated;
                invite_session_manager.update(&session).await;
            }
        }

        if let Some(mut session) = talk_manager.get(&call_id).await {
            if let Some(ref zlm) = zlm_client {
                if let Some(ref stream_id) = session.zlm_stream_id {
                    if let Err(e) = zlm
                        .close_rtp_server_eventually(stream_id, None, cleanup_queue::AFTER_BYE)
                        .await
                    {
                        tracing::warn!(
                            "Talk ZLM stream {} left open after BYE, retried later: {}",
                            stream_id,
                            e
                        );
                    } else {
                        tracing::info!("Talk ZLM stream closed: {}", stream_id);
                    }
                }
            }
            session.status = TalkStatus::Terminated;
            talk_manager.update(&session).await;
        }

        // B3: 上级 BYE → 关闭 SendRtp 会话 + ZLM stopSendRtp
        if let Some(session) = send_rtp_manager
            .get(&call_id)
            .or_else(|| send_rtp_manager.get_by_sip_dialog(&call_id))
        {
            if session.active {
                if let Some(zlm) = zlm_client.as_ref() {
                    let channel_id = session.channel_id.clone();
                    let zlm_clone = zlm.clone();
                    let ssrc = session.upstream_ssrc.clone();
                    let zlm_stream = session.zlm_stream_id.clone();
                    tokio::spawn(async move {
                        // best-effort：ZLM 里没有这条 SendRtp 时返回错误是正常的，
                        // 但仍要记录下来，便于区分"本来就没有"和"关不掉"。
                        // `stream` 与 `ssrc` 都带上：ZLM 允许二者任一选中会话。
                        if let Err(e) = zlm_clone
                            .stop_send_rtp_ex(
                                "__defaultVhost__",
                                "rtp",
                                zlm_stream.as_deref(),
                                Some(&ssrc),
                            )
                            .await
                        {
                            tracing::warn!("B3 级联 BYE 后 stopSendRtp 失败 ssrc={}: {}", ssrc, e);
                        }
                        tracing::info!(
                            "B3 cascade BYE -> ZLM stopSendRtp for channel={}",
                            channel_id
                        );
                    });
                }
                send_rtp_manager.close(&session.cascade_call_id);
                tracing::info!(
                    "B3 cascade BYE: closed SendRtp session for platform={} channel={}",
                    session.platform_id,
                    session.channel_id
                );
            }
        } else if let Some(channel_id) = {
            // 上级平台的 BYE 用的是**它自己的对话 Call-ID**，与我们在
            // `register_cascade_invite` 里登记的 `cascade_{platform}_{channel}`
            // 不一致 —— 只按 call_id 查会漏掉，导致"上级已经挂断，平台还在
            // 往它推流"。这里按 BYE 的 Request-URI 取通道兜底关闭。
            let c = Self::extract_channel_id(&req.uri);
            if known_invite || c.is_empty() {
                None
            } else {
                Some(c)
            }
        } {
            let closed = send_rtp_manager.close_by_channel(&channel_id);
            if !closed.is_empty() {
                if let Some(zlm) = zlm_client.as_ref() {
                    for session in &closed {
                        let ssrc = session.upstream_ssrc.clone();
                        let zlm_stream = session.zlm_stream_id.clone();
                        let zlm = zlm.clone();
                        tokio::spawn(async move {
                            if let Err(e) = zlm
                                .stop_send_rtp_ex(
                                    "__defaultVhost__",
                                    "rtp",
                                    zlm_stream.as_deref(),
                                    Some(&ssrc),
                                )
                                .await
                            {
                                tracing::warn!(
                                    "级联 BYE 兜底 stopSendRtp 失败 ssrc={}: {}",
                                    ssrc,
                                    e
                                );
                            }
                        });
                    }
                }
                tracing::info!(
                    "级联 BYE（按通道兜底）：通道 {} 关闭了 {} 个 SendRtp 会话",
                    channel_id,
                    closed.len()
                );
            }
        }

        session_manager.remove(&call_id).await;

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );

        Self::send_response(socket, addr, &response).await?;
        tracing::info!("BYE received - CallID: {} - Session terminated", call_id);
        Ok(())
    }

    async fn handle_options(
        req: SipRequest,
        addr: SocketAddr,
        config: &Arc<SipConfig>,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();

        let response = Parser::generate_response(200, "OK", &[
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Allow", "INVITE, ACK, OPTIONS, INFO, BYE, CANCEL, NOTIFY, MESSAGE, REFER, PRACK, UPDATE, SUBSCRIBE"),
            ("Accept", "APPLICATION/SDP, APPLICATION/MANSCDP+XML, APPLICATION/MESSAGE+XML, MULTIPART/MIXED"),
            ("Supported", "replaces,100rel,eventlist"),
            ("Contact", &format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port)),
            ("User-Agent", crate::sip::USER_AGENT),
        ], None);
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_info(
        req: SipRequest,
        addr: SocketAddr,
        _config: &Arc<SipConfig>,
        _pool: &Pool,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();

        if let Some(body) = &req.body {
            let cmd_type = XmlParser::get_cmd_type(body);
            tracing::debug!("INFO CmdType: {:?}", cmd_type);

            if cmd_type.as_deref() == Some("DeviceControl") {
                let ptz_cmd = Self::parse_ptz_cmd(body);
                if let Some(cmd) = ptz_cmd {
                    tracing::info!("PTZ Command: {}", cmd);
                }
            }
        }

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    /// RFC 3261 §9.2：CANCEL 只匹配**还在等最终应答**的那一条入站 INVITE。
    ///
    /// 别的情况一律回 481，什么都不动：平台自己发出的对话（它的事务没有 To tag）、已经应答的
    /// 入站 INVITE（事务上标着「已应答」）、对讲（应答后事务登记即删除）、不认识的对话、
    /// branch 对不上的。此前这里按 Call-ID 找到任何会话都直接终结并关掉收流端口 —— 报着
    /// 某一路点播的 Call-ID 发一条 CANCEL 就能把它停掉；对不认识的对话也回 200 加 487，
    /// 而 487 的 CSeq 写的是 CANCEL、To 里没有平台的 tag。
    ///
    /// 取消成功的 INVITE 由它自己的处理流程收尾（收回等待期间开好的端口），这里不碰端口。
    /// 487 同时记进那条 INVITE 的事务缓存：INVITE 重传时原样重发，同一条 CANCEL 重传时
    /// 只重复 200（缓存里的那条过期或被挤掉时，靠事务上的「已取消」标记）。
    async fn handle_cancel(
        req: SipRequest,
        addr: SocketAddr,
        session_manager: &Arc<SessionManager>,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();

        tracing::info!("CANCEL received - CallID: {}", call_id);

        let refused = Parser::generate_response(
            481,
            "Call/Transaction Does Not Exist",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );
        let accepted = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );

        let Some(number) = cancel_cseq_number(&cseq) else {
            return Self::send_response(socket, addr, &refused).await;
        };
        let invite_cseq = format!("{number} INVITE");
        let top_via = req.header("via").map(String::as_str).unwrap_or_default();
        let key =
            crate::sip::gb28181::invite_txn::InviteTxnKey::new(&call_id, top_via, &invite_cseq);
        let cache = crate::sip::gb28181::invite_txn::invite_txn_cache();
        // 这条 INVITE 已经取消过（同一条 CANCEL 重传，比如 200 丢了）：只重复 200。
        if crate::sip::gb28181::invite_txn::cancelled_response(cache, &key).is_some() {
            return Self::send_response(socket, addr, &accepted).await;
        }
        let Some(pending) = session_manager.get(&call_id).await else {
            return Self::send_response(socket, addr, &refused).await;
        };
        // 只认入站的 INVITE（平台自己发出的对话没有 To tag），且 branch 要对得上。
        let same_transaction = pending.to_tag.is_some()
            && pending
                .via_header
                .as_deref()
                .is_some_and(|invite_via| same_invite_transaction(invite_via, top_via));
        if !same_transaction {
            return Self::send_response(socket, addr, &refused).await;
        }

        match session_manager.cancel(&call_id).await {
            Some(pending) => {
                Self::send_response(socket, addr, &accepted).await?;
                // 200 是给 CANCEL 的；487 是给那条 INVITE 的，CSeq 用 INVITE 的，To 带平台的 tag。
                let to_tagged = pending
                    .to_tag
                    .map(|tag| format!("{};tag={}", to.trim_end_matches('>').trim(), tag));
                let terminated = Parser::generate_request_terminated_response(
                    &via,
                    &from,
                    to_tagged.as_deref().unwrap_or(&to),
                    &call_id,
                    &invite_cseq,
                );
                Self::send_response(socket, addr, &terminated).await?;
                crate::sip::gb28181::invite_txn::remember_response(cache, key, terminated);
            }
            // 同一条 CANCEL 的重传：只重复 200（487 属于 INVITE 的事务）。
            None if session_manager.is_cancelled(&call_id).await => {
                Self::send_response(socket, addr, &accepted).await?;
            }
            None => return Self::send_response(socket, addr, &refused).await,
        }
        Ok(())
    }

    async fn handle_prack(
        req: SipRequest,
        addr: SocketAddr,
        _config: &Arc<SipConfig>,
        _session_manager: &Arc<SessionManager>,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();
        let rack = req.header("rack").cloned().unwrap_or_default();

        tracing::info!("PRACK received - CallID: {}, RAck: {}", call_id, rack);

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_update(
        req: SipRequest,
        addr: SocketAddr,
        config: &Arc<SipConfig>,
        _session_manager: &Arc<SessionManager>,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();

        tracing::info!("UPDATE received - CallID: {}", call_id);

        let response_body = if let Some(_body) = &req.body {
            Self::generate_sdp_response(&config.device_id, "Update", None, None)
        } else {
            String::new()
        };

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                (
                    "Contact",
                    &format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port),
                ),
                ("Content-Type", "Application/SDP"),
            ],
            if !response_body.is_empty() {
                Some(&response_body)
            } else {
                None
            },
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_subscribe(
        req: SipRequest,
        addr: SocketAddr,
        config: &Arc<SipConfig>,
        _device_manager: &Arc<DeviceManager>,
        catalog_subscription_manager: &Arc<CatalogSubscriptionManager>,
        pool: &Pool,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let via = req.header("via").cloned().unwrap_or_default();
        let response_via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();
        let event = req.header("event").cloned().unwrap_or_default();
        let expires: u32 = req
            .header("expires")
            .and_then(|s| s.parse().ok())
            .unwrap_or(3600);

        tracing::info!("SUBSCRIBE received - CallID: {}, Event: {}", call_id, event);

        let tag = generate_tag();
        let from_tag = Self::extract_tag_from_header(&from).unwrap_or_else(generate_tag);

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &response_via),
                ("From", &from),
                (
                    "To",
                    &format!("{};tag={}", to.trim_end_matches('>').trim(), tag),
                ),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                (
                    "Contact",
                    &format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port),
                ),
                ("Expires", &expires.to_string()),
                (
                    "Allow-Events",
                    "presence,message-summary,catalog,keep-alive",
                ),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;

        if expires > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;

            let event_lower = event.to_lowercase();
            let notify_body;

            if event_lower.contains("catalog") {
                let device_id = Self::extract_device_id(&from).unwrap_or_default();
                if !device_id.is_empty() {
                    let channels = db_device::list_channels_for_device(pool, &device_id)
                        .await
                        .unwrap_or_default();
                    notify_body = build_catalog_notify_body(&channels, 1, &device_id);

                    let subscription = crate::sip::gb28181::catalog::CatalogSubscription::new(
                        &call_id, &device_id, addr, &via, &from_tag, &tag, expires,
                    );
                    catalog_subscription_manager.subscribe(subscription).await;
                    tracing::info!("Catalog subscription stored for device: {}", device_id);
                } else {
                    notify_body = Self::generate_notify_body(&event);
                }
            } else {
                notify_body = Self::generate_notify_body(&event);
            }

            let notify_response = Parser::generate_notify(
                &format!("sip:{}@{}:{}", config.device_id, addr.ip(), addr.port()),
                &via,
                &format!(
                    "<sip:{}@{}:{}>;tag={}",
                    config.device_id, config.ip, config.port, tag
                ),
                &to,
                &call_id,
                1,
                &event,
                "active;expires=300",
            );
            let notify_with_body = format!("{}\r\n\r\n{}", notify_response.trim_end(), notify_body);
            Self::send_response(socket, addr, &notify_with_body).await?;
        } else {
            catalog_subscription_manager.unsubscribe(&call_id).await;
            tracing::info!("Catalog subscription removed: {}", call_id);
        }

        Ok(())
    }

    async fn handle_notify(
        req: SipRequest,
        addr: SocketAddr,
        _config: &Arc<SipConfig>,
        pool: &Pool,
        socket: &Arc<UdpSocket>,
        catalog_sync_manager: &Arc<CatalogSyncManager>,
    ) -> Result<()> {
        let via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();
        let event = req.header("event").cloned().unwrap_or_default();
        let subscription_state = req
            .header("subscription-state")
            .cloned()
            .unwrap_or_default();

        tracing::info!(
            "NOTIFY received - CallID: {}, Event: {}, State: {}",
            call_id,
            event,
            subscription_state
        );

        if let Some(body) = &req.body {
            let cmd_type = XmlParser::get_cmd_type(body);
            match cmd_type.as_deref() {
                Some("Catalog") => {
                    tracing::debug!("NOTIFY Catalog body: {}", body);
                    let device_id_for_catalog = Self::extract_device_id(&from)
                        .filter(|id| !id.is_empty())
                        .or_else(|| XmlParser::get_device_id(body))
                        .unwrap_or_default();
                    let (sum_num, channels) = XmlParser::parse_catalog_channels(body);
                    tracing::info!(
                        "Catalog NOTIFY from {}: {} channels (SumNum={:?})",
                        device_id_for_catalog,
                        channels.len(),
                        sum_num
                    );

                    // 订阅推送的目录同样可能是分页的，走同一套聚合逻辑
                    match catalog_sync_manager
                        .handle_packet(&device_id_for_catalog, body)
                        .await
                    {
                        Ok(true) => tracing::info!(
                            "Catalog sync complete (NOTIFY) for {}",
                            device_id_for_catalog
                        ),
                        Ok(false) => {}
                        Err(e) => tracing::warn!(
                            "Catalog sync flush failed (NOTIFY) for {}: {}",
                            device_id_for_catalog,
                            e
                        ),
                    }

                    // B2: 检测上级平台 NOTIFY — 若 device_id_for_catalog 是已注册的上级平台
                    // 的 device_gb_id，则把通道列表落库到 gb_platform_channel。
                    let upstream_platform =
                        db_platform::get_by_device_gb_id(pool, &device_id_for_catalog)
                            .await
                            .ok()
                            .flatten();
                    if let Some(platform) = upstream_platform.as_ref() {
                        let platform_id = platform.id as i64;
                        let channel_ids: Vec<String> =
                            channels.iter().map(|c| c.device_id.clone()).collect();
                        match db_platform_channel::batch_add_channels(
                            pool,
                            platform_id,
                            &channel_ids,
                        )
                        .await
                        {
                            Ok(n) => tracing::info!(
                                "B2: 上级平台 {} Catalog → 落库 gb_platform_channel {} 条",
                                device_id_for_catalog,
                                n,
                            ),
                            Err(e) => tracing::warn!(
                                "B2: 落库 gb_platform_channel 失败 platform={}: {}",
                                device_id_for_catalog,
                                e,
                            ),
                        }
                    }

                    for ch in &channels {
                        match crate::sip::gb28181::catalog_sync::persist_catalog_item(
                            pool,
                            &device_id_for_catalog,
                            ch,
                        )
                        .await
                        {
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!("Failed to upsert channel {}: {}", ch.device_id, e)
                            }
                        }
                    }

                    if let (Some(total), false) = (sum_num, channels.is_empty()) {
                        if (channels.len() as i32) < total {
                            tracing::info!(
                                "Partial catalog received: {}/{}, more expected",
                                channels.len(),
                                total
                            );
                        }
                    }
                }
                _ => {
                    tracing::debug!("NOTIFY body: {}", body);
                }
            }
        }

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_refer(
        req: SipRequest,
        addr: SocketAddr,
        config: &Arc<SipConfig>,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();
        let refer_to = req.header("refer-to").cloned().unwrap_or_default();

        tracing::info!(
            "REFER received - CallID: {}, Refer-To: {}",
            call_id,
            refer_to
        );

        let response = Parser::generate_response(
            202,
            "Accepted",
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                (
                    "Contact",
                    &format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port),
                ),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn send_error_response(
        status_code: u16,
        reason: &str,
        req: &SipRequest,
        addr: SocketAddr,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let via = req.response_via();
        let from = req.header("from").cloned().unwrap_or_default();
        let to = req.header("to").cloned().unwrap_or_default();
        let call_id = req.header("call-id").cloned().unwrap_or_default();
        let cseq = req.header("cseq").cloned().unwrap_or_default();

        let response = Parser::generate_response(
            status_code,
            reason,
            &[
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
            ],
            None,
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_response(resp: SipResponse, ctx: &PacketContext) -> Result<()> {
        let PacketContext {
            config,
            session_manager,
            invite_session_manager,
            talk_manager,
            socket,
            pending_request_manager,
            pending_invites,
            cascade_registrar,
            subscription_lifecycle,
            renewal_failures,
            media_waiter_manager,
            ..
        } = ctx;
        let call_id = resp.headers.get("call-id").cloned().unwrap_or_default();
        let cseq = resp.headers.get("cseq").cloned().unwrap_or_default();

        tracing::debug!(
            "SIP Response: {} {} - CallID: {} cseq={}",
            resp.status_code(),
            resp.reason,
            call_id,
            cseq
        );

        if resp.status_code() == 200
            && cseq.ends_with(" INVITE")
            && handle_abandoned_invite_200(&resp, session_manager, socket, config).await
        {
            return Ok(());
        }

        // A non-2xx final INVITE response is acknowledged within the original
        // transaction: preserve the INVITE's Via branch and request URI.
        if (300..=699).contains(&resp.status_code()) && cseq.ends_with(" INVITE") {
            let ctx = match session_manager.get(&call_id).await {
                Some(ctx) => Some(ctx),
                None => session_manager.rejected_context(&call_id).await,
            };
            if let Some(ctx) = ctx {
                if let (Some(via), Some(from), Some(number), Some(peer), Some(to)) = (
                    ctx.via_header.as_deref(),
                    ctx.from_header.as_deref(),
                    ctx.cseq_num,
                    ctx.device_addr,
                    resp.headers.get("to"),
                ) {
                    if cseq != cseq_header(number, "INVITE") {
                        tracing::warn!(%call_id, "忽略序号不匹配的 INVITE 拒绝应答");
                        return Ok(());
                    }
                    session_manager.remember_rejected(ctx.clone()).await;
                    let uri = format!("sip:{}@{}:{}", ctx.channel_id, peer.ip(), peer.port());
                    let ack = Parser::generate_ack(
                        &uri,
                        via,
                        from,
                        to,
                        &call_id,
                        &cseq_header(number, "ACK"),
                    );
                    if let Err(error) = crate::sip::transport::tcp::send_sip_out(
                        socket,
                        peer,
                        &ack,
                        config.local_sip_address(),
                    )
                    .await
                    {
                        tracing::warn!(%call_id, "发送 INVITE 拒绝 ACK 失败: {}", error);
                    }
                }
            }
        }

        // 延迟探针响应：结算一次 RTT 样本。
        // 放在最前面 —— `lat_` 前缀的 Call-ID 只属于延迟注册表，不参与
        // 下面的级联/事务/会话路由（下面各分支按 cseq 或 call_id 前缀匹配，
        // 探针都命中不了，不会有副作用）。
        // 本函数是 UDP 与 TCP 两条收包路径的唯一出口（都经 `handle_packet`），
        // 所以这里挂一次就覆盖两种传输。
        if call_id.starts_with(crate::sip::gb28181::latency::PROBE_CALL_ID_PREFIX) {
            crate::sip::gb28181::latency_registry().on_response(&call_id, resp.status_code());
        }

        // 级联 keepalive 的 200 OK → 刷新该上级的**存活**时间。
        //
        // 此前「keepalive 超时检测」的判据是 `last_register`，而记录双向通信的
        // `note_liveness` 在生产路径上**从未被调用**（只有单测在调）——
        // 于是它实际测的是「距上次 REGISTER 多久」。REGISTER 的正常刷新周期
        // 是 `expires/2`（默认 1800s），超时阈值却只有 `3×60 = 180s`：
        // **健康的上级平台每 3~4 分钟就被误判 Failed**，进而停发 keepalive，
        // 并触发一轮「不带摘要的 REGISTER → 401 → 带摘要重发」。
        //
        // 关联依据是 Call-ID：级联 keepalive 的 Call-ID 形如
        // `cascade_ka_{platform_id}_{sn}`；非级联的 MESSAGE 响应命中不了。
        if let Some(ref registrar) = cascade_registrar {
            registrar.note_liveness_from_response(&call_id);
        }

        // Route REGISTER responses to cascade registrar
        if cseq.contains("REGISTER") {
            if let Some(ref registrar) = cascade_registrar {
                // 由注册器按 Call-ID 反查平台。
                //
                // 修正：此前是 `call_id.strip_prefix("cascade_").rsplit('_').next()`
                // —— 从 `cascade_{platform_id}_{nonce}` 里抠出来的是 **nonce**，
                // 于是 `handle_401_challenge` / `mark_registered` 全都作用在
                // 不存在的平台上，级联注册永远停在挑战阶段（实测日志：
                // `Cascade f3eec4303c372b0a received 401 challenge`，
                // 后面那串是 nonce，不是平台 ID）。
                let platform_id = registrar.resolve_platform_from_call_id(&call_id);

                if let Some(ref pid) = platform_id {
                    if resp.status_code() == 401 || resp.status_code() == 407 {
                        let nonce = resp
                            .headers
                            .get("www-authenticate")
                            .or_else(|| resp.headers.get("proxy-authenticate"))
                            .and_then(|auth| {
                                auth.split("nonce=\"")
                                    .nth(1)
                                    .and_then(|s| s.split('"').next())
                                    .map(|s| s.to_string())
                            })
                            .unwrap_or_default();
                        let opaque = resp
                            .headers
                            .get("www-authenticate")
                            .or_else(|| resp.headers.get("proxy-authenticate"))
                            .and_then(|auth| {
                                auth.split("opaque=\"")
                                    .nth(1)
                                    .and_then(|s| s.split('"').next())
                                    .map(|s| s.to_string())
                            });
                        let realm = resp
                            .headers
                            .get("www-authenticate")
                            .or_else(|| resp.headers.get("proxy-authenticate"))
                            .and_then(|auth| {
                                auth.split("realm=\"")
                                    .nth(1)
                                    .and_then(|s| s.split('"').next())
                                    .map(|s| s.to_string())
                            })
                            .unwrap_or_default();
                        if !nonce.is_empty() {
                            registrar.handle_401_challenge(pid, &nonce, opaque.as_deref(), &realm);
                            tracing::info!(
                                "Cascade {} received 401 challenge, 立即带摘要重发",
                                pid
                            );
                            // **必须立刻重发**：挑战只把状态置为 Challenged，
                            // 而周期注册循环的筛选条件里没有 Challenged ——
                            // 不主动重发的话注册会永远停在挑战阶段。
                            if let Err(e) = registrar.register_now(pid).await {
                                tracing::warn!("Cascade {} 摘要重发失败: {}", pid, e);
                            }
                        }
                    } else if resp.status_code() == 200 {
                        // 服务端**授予**的注册有效期（200 OK 的 `Expires` 头，
                        // 或 `Contact` 头的 `expires` 参数）才是真实有效期 ——
                        // 服务端有权把它压到比请求值更短。不读它，刷新定时器
                        // 就可能长于真实有效期：本级在上游侧已过期（上游停发
                        // INVITE、拒绝目录订阅），而本级自认为在线。
                        let granted = crate::cascade::register::parse_granted_expires(
                            resp.headers.get("contact").map(|s| s.as_str()),
                            resp.headers.get("expires").map(|s| s.as_str()),
                        );
                        if let Some(secs) = granted {
                            tracing::debug!("Cascade {} granted expires = {}s", pid, secs);
                        }
                        registrar.mark_registered(pid, granted);
                    } else if resp.status_code() >= 400 {
                        registrar.mark_failed(pid);
                    }
                }
            }
            return Ok(());
        }

        // ---- 语音对讲：去话 INVITE 的响应 ----
        //
        // 设备的 200 OK SDP 里 `c=` + `m=audio <port>` 是它**收发音频**的
        // 地址与端口，必须回填到 TalkSession，否则平台不知道把麦克风音频
        // 发到哪里（`TalkSession.device_ip/device_port` 一直是 INVITE 时
        // 填的信令地址，不是媒体地址）。
        if call_id.starts_with("talk_") {
            if resp.status_code() == 200 {
                // 对端 To tag 只在这个 200 OK 里出现一次：先落库再解析 SDP，
                // 即使 SDP 解析失败（部分设备不回 SDP）BYE 也仍是合法对话内请求。
                let remote_tag = resp.headers.get("to").and_then(|t| extract_sip_tag(t));
                talk_manager
                    .mark_answered(&call_id, remote_tag.as_deref())
                    .await;
                match resp
                    .body
                    .as_deref()
                    .and_then(|b| crate::sip::gb28181::talk::parse_talk_sdp(b))
                {
                    Some((ip, port)) => {
                        // 设备 SDP 的 c= 常常写成 0.0.0.0（模拟器与部分国标设备都如此），
                        // 那不是可路由地址。此时回退到该设备的 SIP 信令源地址，
                        // 否则平台会把麦克风音频发到 0.0.0.0:port。
                        let media_ip = if ip.trim().is_empty() || ip == "0.0.0.0" || ip == "::" {
                            match session_manager
                                .get(&call_id)
                                .await
                                .and_then(|s| s.device_addr)
                                .map(|a| a.ip().to_string())
                            {
                                Some(f) => {
                                    tracing::warn!(
                                        "Talk 200 OK 的 c= 为 {}，回退使用设备信令地址 {}",
                                        ip,
                                        f
                                    );
                                    f
                                }
                                None => ip.clone(),
                            }
                        } else {
                            ip.clone()
                        };
                        if let Some(mut sess) = talk_manager.get(&call_id).await {
                            sess.set_device_info(&media_ip, port);
                            sess.status = TalkStatus::Active;
                            sess.update_activity();
                            talk_manager.update(&sess).await;
                        }
                        tracing::info!(
                            "Talk session {} 就绪：设备音频地址 {}:{} (local_port 见 /api/talk/list)",
                            call_id,
                            media_ip,
                            port
                        );
                    }
                    None => {
                        tracing::warn!(
                            "Talk 200 OK 的 SDP 未解析出音频地址 call_id={} body={:?}",
                            call_id,
                            resp.body
                        );
                    }
                }
            } else if resp.status_code() >= 400 {
                if let Some(mut sess) = talk_manager.get(&call_id).await {
                    sess.status = TalkStatus::Terminated;
                    talk_manager.update(&sess).await;
                }
                tracing::warn!(
                    "Talk INVITE 被拒绝 call_id={} status={} {}",
                    call_id,
                    resp.status_code(),
                    resp.reason
                );
            }
        }

        if resp.status_code() == 200 {
            // GB28181 设备的 INVITE 200 OK 可能不严格带 CSeq header
            // (gbcpp/1.0 这种 mock 实现就没带)。用 call_id 前缀
            // 替代 cseq.contains("INVITE") 来判断是否 INVITE 响应。
            let is_invite = cseq.contains("INVITE")
                || call_id.starts_with("play_")
                || call_id.starts_with("playback_")
                || call_id.starts_with("download_")
                // 语音对讲 / 广播同样是 INVITE 对话：它们也需要 ACK
                // （缺 ACK 真实设备不推流/不收音）与 200 OK 的对端 tag
                // （BYE 必须带上，否则设备回 481 继续推流）。
                || call_id.starts_with("talk_")
                || call_id.starts_with("bc_");
            if is_invite {
                session_manager
                    .update_status(&call_id, SessionStatus::Ringing)
                    .await;

                // 回填业务会话的「对端 tag + 应答 SDP」并置为 Active。
                //
                // 对端 tag 只存在于这个 200 OK 的 `To` 头里，不落库就永远
                // 补不回来：后续 BYE 的 To 头必须带它，否则设备按"对话不存在"
                // 处理（481），不会停止推流。同时把响应 SDP 存档，供
                // TCP 被动模式判断设备实际推流端口。
                let to_header = resp.headers.get("to").cloned();
                invite_session_manager
                    .mark_answered(
                        &call_id,
                        to_header.as_deref().and_then(extract_sip_tag).as_deref(),
                        resp.body.as_deref(),
                    )
                    .await;
                if let Some(ref to_header) = to_header {
                    invite_session_manager
                        .set_original_to_header(
                            &call_id,
                            to_header,
                            extract_sip_tag(to_header).as_deref(),
                        )
                        .await;
                    if let Some(routing) = playback_response_routing_headers(&resp) {
                        invite_session_manager
                            .set_original_routing_headers(
                                &call_id,
                                extract_sip_tag(to_header).as_deref(),
                                routing,
                            )
                            .await;
                    }
                }
                let mut delivery_failed = false;
                if let Some((_, tx)) = pending_invites.remove(&call_id) {
                    // 把整个 200 OK 响应(含 SDP)发给调用方,
                    // 方便 play/playback 流程解析设备的 m= 端口并调
                    // ZLM connectRtpServer(应对设备 200 OK SDP 报自己
                    // 端口的非标准行为,gbcpp/1.0 mock 即如此)。
                    tracing::debug!(
                        "INVITE 200 OK full body for call_id={}: {:?}",
                        call_id,
                        resp.body
                    );
                    delivery_failed = tx.send(resp.clone()).is_err();
                }
                if call_id.starts_with("plat_") || call_id.starts_with("playback_") {
                    if delivery_failed {
                        if let Some(ctx) = session_manager.get(&call_id).await {
                            session_manager.remember_rejected(ctx).await;
                        }
                    }
                    // Timeout may have archived the transaction after the first
                    // check, or dropped the receiver while this response was processed.
                    if handle_abandoned_invite_200(&resp, session_manager, socket, config).await {
                        return Ok(());
                    }
                }

                // GB28181 三次握手必须完整:INVITE → 200 OK → ACK。
                // 设备收到 200 OK 后等不到 ACK 不会推流。
                // 从 session_manager 拿 INVITE 时的 From (带 server tag) / CSeq / device_addr。
                //
                // 幂等保护:gbcpp/1.0 mock 等非标 GB28181 设备会把每次
                // ACK 当成新请求重新回 200 OK,导致 handle_response 反复
                // 进入这段代码。RFC 3261 13.3.1.4 要求 2xx 重传由 UAC
                // 吸收不再 ACK,所以这里 mark_ack_sent_if_first() 是
                // 整个 call 的"ACK 一次性"闸门。
                if session_manager.mark_ack_sent_if_first(&call_id).await {
                    if let Some(invite_ctx) = session_manager.get(&call_id).await {
                        if let (Some(from_header), Some(cseq_num), Some(device_addr)) = (
                            invite_ctx.from_header.as_ref(),
                            invite_ctx.cseq_num,
                            invite_ctx.device_addr,
                        ) {
                            let to_tagged = resp
                                .headers
                                .get("to")
                                .cloned()
                                .unwrap_or_else(|| "<sip:unknown@unknown>".to_string());
                            let ack_branch = generate_branch();
                            let ack_via = format!(
                                "SIP/2.0/UDP {}:{};branch={};rport",
                                config.ip, config.port, ack_branch
                            );
                            let ack_uri = format!(
                                "sip:{}@{}:{}",
                                invite_ctx.channel_id,
                                device_addr.ip(),
                                device_addr.port()
                            );
                            let ack_cseq = cseq_header(cseq_num, "ACK");
                            let ack = Parser::generate_ack(
                                &ack_uri,
                                &ack_via,
                                from_header,
                                &to_tagged,
                                &call_id,
                                &ack_cseq,
                            );
                            let tcp_ack_via = format!(
                                "SIP/2.0/TCP {}:{};branch={};rport",
                                config.ip, config.tcp_port, ack_branch
                            );
                            let tcp_ack = Parser::generate_ack(
                                &ack_uri,
                                &tcp_ack_via,
                                from_header,
                                &to_tagged,
                                &call_id,
                                &ack_cseq,
                            );
                            if let Err(e) = crate::sip::transport::tcp::send_sip_out_with_variants(
                                socket,
                                device_addr,
                                &ack,
                                &tcp_ack,
                            )
                            .await
                            {
                                tracing::warn!("Failed to send ACK for call_id={}: {}", call_id, e);
                            } else {
                                tracing::info!(
                                    "Sent ACK to device for call_id={} (channel={})",
                                    call_id,
                                    invite_ctx.channel_id
                                );
                            }
                        }
                    }
                } else {
                    tracing::debug!("Skip duplicate ACK for call_id={} (already sent)", call_id);
                }
            } else if cseq.contains("BYE") {
                session_manager.remove(&call_id).await;
            } else if cseq.contains("SUBSCRIBE") {
                // Phase 2.3: SUBSCRIBE 200 响应 → 通知 SubscriptionLifecycle 续期
                let expires_header = resp
                    .headers
                    .get("expires")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(3600);
                // 从 call_id 提取 device_id 和 sub_type
                if let Some(device_id) = call_id
                    .strip_prefix("sub_")
                    .and_then(|s| s.split('_').next())
                {
                    let event = resp.headers.get("event").cloned().unwrap_or_default();
                    if let Some(sub_type) = match event.as_str() {
                        "Catalog" => Some(crate::sip::gb28181::SubscriptionType::Catalog),
                        "MobilePosition" => {
                            Some(crate::sip::gb28181::SubscriptionType::MobilePosition)
                        }
                        "Alarm" => Some(crate::sip::gb28181::SubscriptionType::Alarm),
                        _ => None,
                    } {
                        if let Some(lifecycle) = subscription_lifecycle {
                            lifecycle.renew(device_id, sub_type, expires_header);
                        }
                        renewal_failures.remove(&format!("{}_{}", device_id, sub_type.as_str()));
                        tracing::debug!(
                            "SUBSCRIBE renewed: device={} event={} expires={}s",
                            device_id,
                            event,
                            expires_header
                        );
                    }
                }
            }
        } else if resp.status_code() == 487 {
            session_manager.remove(&call_id).await;
            if let Some((_, tx)) = pending_invites.remove(&call_id) {
                let _ = tx.send(resp.clone());
            }
        } else if resp.status_code() >= 400 {
            // 通知 media_waiter：设备拒绝（避免 15s 干等）。
            // 适用于 INVITE 类的 4xx/5xx(503 Service Unavailable / 486 / 480 等),
            // 让 `send_playback_invite_and_wait` / `send_invite_and_wait` 立即返回
            // DeviceRejected,而不是等到 timeout。
            let is_invite_resp = cseq.contains("INVITE")
                || call_id.starts_with("play_")
                || call_id.starts_with("playback_")
                || call_id.starts_with("download_");
            if is_invite_resp {
                media_waiter_manager.reject_by_call_id(&call_id, resp.status_code(), &resp.reason);
            }
            if let Some((_, tx)) = pending_invites.remove(&call_id) {
                let _ = tx.send(resp.clone());
            }
        }

        // Phase 1.3: 路由 INVITE/BYE/CANCEL 响应到 PendingRequestManager，
        // 任何注册了 cmd_type 的等待方都会按 call_id 收到结构化完成结果。
        if cseq.contains("INVITE") || cseq.contains("BYE") || cseq.contains("CANCEL") {
            let router = crate::sip::gb28181::ResponseRouter::new(pending_request_manager.clone());
            if let Some(cmd_type) = router.route_response(resp.status_code(), &call_id) {
                tracing::debug!(
                    "PendingRequest {} (cmd={:?}) completed by {} {}",
                    call_id,
                    cmd_type,
                    resp.status_code(),
                    cseq
                );
            }
        }

        Ok(())
    }

    async fn handle_catalog(
        _body: &str,
        device_id: &str,
        sn: &str,
        pool: &Pool,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        tracing::info!("Catalog query from {}", device_id);

        let channels = match db_device::list_channels_for_device(pool, device_id).await {
            Ok(chs) => chs,
            Err(e) => {
                tracing::error!("Failed to query channels for {}: {}", device_id, e);
                Vec::new()
            }
        };

        let mut channel_xml = String::new();
        for ch in &channels {
            let name = ch.name.as_deref().unwrap_or("未知通道");
            let gb_id = ch.gb_device_id.as_deref().unwrap_or("");
            let status = ch.status.as_deref().unwrap_or("OFF");
            let has_audio = ch.has_audio.unwrap_or(false);

            channel_xml.push_str(&format!(
                r#"<Item>
<DeviceID>{}</DeviceID>
<Name>{}</Name>
<Status>{}</Status>
<ParentID>{}</ParentID>
<Online>{}</Online>
<Status>{}</Status>
<SubCount>{}</SubCount>
<HasAudio>{}</HasAudio>
</Item>"#,
                gb_id,
                name,
                status,
                device_id,
                if status == "ON" { "true" } else { "false" },
                status,
                ch.sub_count.unwrap_or(0),
                has_audio
            ));
        }

        let num = channels.len();
        let response_body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>Catalog</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
<SumNum>{}</SumNum>
<DeviceList Num="{}">{}</DeviceList>
</Response>"#,
            sn, device_id, num, num, channel_xml
        );

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );

        Self::send_response(socket, addr, &response).await?;
        tracing::info!("Catalog response sent: {} channels for {}", num, device_id);
        Ok(())
    }

    async fn handle_device_info(
        _body: &str,
        device_id: &str,
        sn: &str,
        pool: &Pool,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        tracing::info!("DeviceInfo query from {}", device_id);

        let db_device = db_device::get_device_by_device_id(pool, device_id).await?;
        let (name, manufacturer, model) = if let Some(d) = db_device {
            (
                d.name.unwrap_or_else(|| "Unknown".to_string()),
                d.manufacturer.unwrap_or_else(|| "Unknown".to_string()),
                d.model.unwrap_or_else(|| "Unknown".to_string()),
            )
        } else {
            (
                "Unknown Device".to_string(),
                "Unknown".to_string(),
                "Unknown".to_string(),
            )
        };

        let response_body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Response><CmdType>DeviceInfo</CmdType><SN>{}</SN><DeviceID>{}</DeviceID><Result>OK</Result><DeviceName>{}</DeviceName><Manufacturer>{}</Manufacturer><Model>{}</Model><Channel>1</Channel></Response>"#,
            sn, device_id, name, manufacturer, model
        );

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );

        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_device_status(
        _body: &str,
        device_id: &str,
        sn: &str,
        _pool: &Pool,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        tracing::debug!("DeviceStatus from {}", device_id);

        let response_body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Response><CmdType>DeviceStatus</CmdType><SN>{}</SN><DeviceID>{}</DeviceID><Result>OK</Result><Online>ON</Online><Status>OK</Status><DeviceTime>{}</DeviceTime></Response>"#,
            sn,
            device_id,
            Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string()
        );

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );

        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_mobile_position(
        body: &str,
        device_id: &str,
        sn: &str,
        pool: &Pool,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let parsed = XmlParser::parse(body);
        let time = parsed
            .get("Time")
            .cloned()
            .unwrap_or_else(|| Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string());
        let longitude: f64 = parsed
            .get("Longitude")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let latitude: f64 = parsed
            .get("Latitude")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let speed: f64 = parsed
            .get("Speed")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let direction: f64 = parsed
            .get("Direction")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let altitude: f64 = parsed
            .get("Altitude")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);

        tracing::info!(
            "MobilePosition from {}: {}, {} (speed: {}, direction: {})",
            device_id,
            longitude,
            latitude,
            speed,
            direction
        );
        // Persist position history to DB
        if let Err(e) = ph::insert_position(
            pool, device_id, &time, longitude, latitude, altitude, speed, direction,
        )
        .await
        {
            tracing::error!("设备 {} 的 MobilePosition 历史写库失败: {}", device_id, e);
        }

        // 同一份位置也要写进 `gb_device_mobile_position`：
        // 这条 MESSAGE-响应路径与 SUBSCRIBE 的 NOTIFY 路径此前各写一张表，
        // 而对外接口（`/api/position/*`）读的是后者（`gb_device_mobile_position`）
        // —— 只写 `gb_position_history` 的话，用 MESSAGE 上报位置的设备在 API 上
        // **永远查不到位置**。
        {
            use crate::db::mobile_position as pos_db;
            let record = pos_db::MobilePositionInsert {
                device_id: device_id.to_string(),
                channel_id: device_id.to_string(),
                device_name: None,
                time: Some(time.clone()),
                longitude: Some(longitude),
                latitude: Some(latitude),
                altitude: Some(altitude),
                speed: Some(speed),
                direction: Some(direction),
                report_source: Some("message".to_string()),
                create_time: chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            };
            if let Err(e) = pos_db::insert(pool, &record).await {
                tracing::error!(
                    "设备 {} 的 MobilePosition 写入 gb_device_mobile_position 失败: {}",
                    device_id,
                    e
                );
            }
            // 同步回写通道坐标，让地图/通道列表能看到设备位置（0,0 由函数内部守卫）
            if let Err(e) = pos_db::sync_channel_coords(pool, device_id, longitude, latitude).await
            {
                tracing::warn!("回写通道坐标失败 device={}: {}", device_id, e);
            }
        }

        let response_body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Response><CmdType>MobilePosition</CmdType><SN>{}</SN><DeviceID>{}</DeviceID><Result>OK</Result></Response>"#,
            sn, device_id
        );

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );

        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_alarm(
        body: &str,
        device_id: &str,
        sn: &str,
        pool: &Pool,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
        ws_state: &Option<Arc<WsState>>,
        _pending_request_manager: &Arc<PendingRequestManager>,
    ) -> Result<()> {
        let parsed = XmlParser::parse_fields(body);

        let alarm_type = parsed
            .get("AlarmType")
            .cloned()
            .unwrap_or_else(|| "Unknown".to_string());
        let alarm_priority = parsed.get("AlarmPriority").cloned();
        let alarm_method = parsed.get("AlarmMethod").cloned();
        let alarm_time = parsed.get("AlarmTime").cloned();
        let alarm_description = parsed.get("AlarmDescription").cloned();
        let channel_id = parsed
            .get("DeviceID")
            .cloned()
            .unwrap_or_else(|| device_id.to_string());

        let longitude = parsed.get("Longitude").and_then(|s| s.parse::<f64>().ok());
        let latitude = parsed.get("Latitude").and_then(|s| s.parse::<f64>().ok());

        let create_time = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        tracing::info!(
            "Alarm from {}: type={}, priority={:?}, method={:?}, channel={}",
            device_id,
            alarm_type,
            alarm_priority,
            alarm_method,
            channel_id
        );

        let alarm = crate::db::alarm::AlarmInsert {
            device_id: device_id.to_string(),
            channel_id: channel_id.clone(),
            alarm_priority: alarm_priority.clone(),
            alarm_method: alarm_method.clone(),
            alarm_time: alarm_time.clone(),
            alarm_description: alarm_description.clone(),
            longitude,
            latitude,
            alarm_type: Some(alarm_type.clone()),
            create_time: create_time.clone(),
        };

        if let Err(e) = crate::db::alarm::insert_alarm(pool, &alarm).await {
            tracing::error!("Failed to insert alarm to database: {}", e);
        }

        if let Some(ref ws) = ws_state {
            let alarm_data = serde_json::json!({
                "deviceId": device_id,
                "channelId": channel_id,
                "alarmType": alarm_type,
                "alarmPriority": alarm_priority,
                "alarmMethod": alarm_method,
                "alarmTime": alarm_time,
                "alarmDescription": alarm_description,
                "longitude": longitude,
                "latitude": latitude,
                "createTime": create_time,
            });
            ws.broadcast("alarm", alarm_data).await;
        }

        let response_body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Response><CmdType>Alarm</CmdType><SN>{}</SN><DeviceID>{}</DeviceID><Result>OK</Result></Response>"#,
            sn, device_id
        );

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );

        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    async fn handle_record_info(
        body: &str,
        device_id: &str,
        sn: &str,
        _pool: &Pool,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
        zlm_client: &Option<Arc<ZlmClient>>,
    ) -> Result<()> {
        tracing::debug!("RecordInfo from {}", device_id);

        // 解析 RecordInfo 请求中的参数
        let fields = XmlParser::parse_fields(body);
        let target_device_id = fields
            .get("DeviceID")
            .map(|s| s.as_str())
            .unwrap_or(device_id);
        let start_time = fields.get("StartTime").map(|s| s.as_str());
        let end_time = fields.get("EndTime").map(|s| s.as_str());
        let secrecy = fields.get("Secrecy").map(|s| s.as_str()).unwrap_or("0");
        let _type = fields.get("Type").map(|s| s.as_str()).unwrap_or("all");

        tracing::debug!(
            "RecordInfo query: device={}, start={:?}, end={:?}, type={}",
            target_device_id,
            start_time,
            end_time,
            _type
        );

        // 尝试从 ZLM 查询录像文件
        let mut record_items = Vec::new();
        let mut sum_num = 0;

        if let Some(zlm) = zlm_client {
            // 解析通道ID：target_device_id 可能是通道ID（20位）
            // 录像流的 app 通常是 "rtp"，stream 是 "device_id$channel_id" 格式
            let app = "rtp";

            // 尝试两种 stream 格式：
            // 1. device_id$channel_id (如果 target_device_id 是通道ID)
            // 2. target_device_id (如果 target_device_id 本身就是 stream)
            let stream1 = format!("{}${}", device_id, target_device_id);
            let stream2 = target_device_id.to_string();

            // 转换时间格式：GB28181 使用 "yyyy-MM-dd HH:mm:ss"，ZLM 使用时间戳或相同格式
            let zlm_start = start_time.map(|s| s.replace(" ", "T").replace(":", "-"));
            let zlm_end = end_time.map(|s| s.replace(" ", "T").replace(":", "-"));

            // 尝试查询录像文件
            let files = if let Ok(list) = zlm
                .get_mp4_record_file(
                    app,
                    &stream1,
                    None,
                    zlm_start.as_deref(),
                    zlm_end.as_deref(),
                )
                .await
            {
                list
            } else if let Ok(list) = zlm
                .get_mp4_record_file(
                    app,
                    &stream2,
                    None,
                    zlm_start.as_deref(),
                    zlm_end.as_deref(),
                )
                .await
            {
                list
            } else {
                Vec::new()
            };

            // 转换为 GB28181 RecordItem 格式
            for file in files {
                // 解析文件名获取时间信息
                let name = &file.name;
                let start = file.create_time.clone();
                let duration = file.duration.unwrap_or(0.0) as i64;

                // 计算结束时间
                let end = if duration > 0 {
                    // 简单处理：假设 create_time 是开始时间
                    format!("{}+{}s", start, duration)
                } else {
                    start.clone()
                };

                record_items.push(format!(
                    r#"<Item>
<DeviceID>{}</DeviceID>
<Name>{}</Name>
<FilePath>{}</FilePath>
<Address>{}</Address>
<StartTime>{}</StartTime>
<EndTime>{}</EndTime>
<Secrecy>{}</Secrecy>
<Type>{}</Type>
<RecorderID>{}</RecorderID>
<FileSize>{}</FileSize>
</Item>"#,
                    target_device_id,
                    name,
                    file.path,
                    file.path,
                    start,
                    end,
                    secrecy,
                    _type,
                    device_id,
                    file.size
                ));
                sum_num += 1;
            }
        }

        // 构建响应 XML
        let record_list = if record_items.is_empty() {
            "".to_string()
        } else {
            format!(
                "<RecordList Num=\"{}\">\n{}\n</RecordList>",
                sum_num,
                record_items.join("\n")
            )
        };

        let response_body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>RecordInfo</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
<Name></Name>
<SumNum>{}</SumNum>
{}
</Response>"#,
            sn, target_device_id, sum_num, record_list
        );

        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );

        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    fn generate_notify_body(event: &str) -> String {
        match event.to_lowercase().as_str() {
            "presence" => r#"<?xml version="1.0" encoding="UTF-8"?>
<presence xmlns="urn:ietf:params:xml:ns:pidf" entity="sip:device@example.com">
  <tuple id="device">
    <status><basic>open</basic></status>
  </tuple>
</presence>"#
                .to_string(),
            "catalog" => r#"<?xml version="1.0" encoding="UTF-8"?>
<Notify>
  <CmdType>Catalog</CmdType>
  <SN>1</SN>
  <DeviceID>device001</DeviceID>
  <SumNum>0</SumNum>
  <DeviceList Num="0"></DeviceList>
</Notify>"#
                .to_string(),
            _ => format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
  <CmdType>{}</CmdType>
  <SN>1</SN>
  <DeviceID>device001</DeviceID>
  <Result>OK</Result>
</Response>"#,
                event
            ),
        }
    }

    /// 统一的出站 SIP 请求发送（按设备实际使用的传输方式走 TCP 或 UDP）。
    ///
    /// 详见 `crate::sip::transport::tcp::send_sip_out` 的说明：以 TCP 注册的
    /// 设备只在 TCP 上监听，走 UDP 的出站请求会被静默丢弃 —— 平台"发了
    /// INVITE/BYE/MESSAGE 却没有任何反应"。
    pub async fn send_request_to(&self, addr: SocketAddr, message: &str) -> Result<bool> {
        let socket = self.socket.read().await;
        let socket = socket
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Socket not initialized"))?;
        crate::sip::transport::tcp::send_sip_out(
            socket,
            addr,
            message,
            self.config.local_sip_address(),
        )
        .await
    }

    async fn send_request_to_variants(
        &self,
        addr: SocketAddr,
        udp_message: &str,
        tcp_message: &str,
    ) -> Result<bool> {
        let socket = self.socket.read().await;
        let socket = socket
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Socket not initialized"))?;
        Ok(crate::sip::transport::tcp::send_sip_out_with_variants(
            socket,
            addr,
            udp_message,
            tcp_message,
        )
        .await?
        .over_tcp)
    }

    async fn send_request_to_with_route(
        &self,
        addr: SocketAddr,
        message: &str,
    ) -> Result<crate::sip::transport::tcp::SentSipRoute> {
        let socket = self.socket.read().await;
        let socket = socket
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Socket not initialized"))?;
        crate::sip::transport::tcp::send_sip_out_with_route(
            socket,
            addr,
            message,
            self.config.local_sip_address(),
        )
        .await
    }

    async fn send_response(
        socket: &Arc<UdpSocket>,
        addr: SocketAddr,
        response: &str,
    ) -> Result<()> {
        let response = Self::response_with_peer_via(response, addr);
        // RFC 3261 §18.2.2: 请求经 TCP 到达时，响应经同一 TCP 连接返回；
        // 无 TCP 路由（或 TCP 发送失败）时回落 UDP。
        {
            let routes = crate::sip::transport::tcp::tcp_response_routes();
            if let Some(route) = routes.get(&addr) {
                let mgr = route.value().clone();
                drop(route);
                match mgr.send_to(&addr, &response).await {
                    Ok(true) => return Ok(()),
                    Ok(false) => {
                        // 连接已不在此管理器里（例如刚被清理），走 UDP
                    }
                    Err(e) => {
                        tracing::warn!(
                            "TCP response to {} failed, falling back to UDP: {}",
                            addr,
                            e
                        );
                    }
                }
            }
        }
        let destination = Self::udp_response_destination(&response, addr)?;
        socket.send_to(response.as_bytes(), destination).await?;
        Ok(())
    }

    /// 从 Via 头解析设备的**信令传输方式**（`UDP` / `TCP` / `TLS`）。
    ///
    /// Via 形如 `SIP/2.0/UDP 192.168.3.100:5060;rport;branch=...`，
    /// 中间那段就是设备实际使用的传输层协议。取不到时返回 `None`
    /// （调用方据此跳过写入，不猜）。
    fn transport_from_via(via: &str) -> Option<&'static str> {
        let transport = crate::sip::core::header::ViaHeader::parse(via)?.transport;
        match transport.to_ascii_uppercase().as_str() {
            "UDP" => Some("UDP"),
            "TCP" => Some("TCP"),
            // 国标设备基本只用 UDP/TCP；TLS 等其它值归到 TCP 之外不映射，
            // 避免把不认识的值写进库里污染「信令」列。
            _ => None,
        }
    }

    fn extract_device_id(sip_uri: &str) -> Option<String> {
        let uri = sip_uri.trim();
        // GB28181 标准: <sip:id@host>; 部分厂商(包括 Hikvision iSecure Center、
        // Dahua DSS 等)在国标级联时会用 UUID/Hex 字符串作为 SIP 用户名
        // (例如 32 位的 efc7875677ca4ae586a41e70b6f1103c)。
        // 这里接受任意带 <sip:user@host> 形式的 URI，只要 user 长度 ≥ 8 且全部为
        // 字母/数字，就作为设备 ID 返回；保留 20/22 的快速通道不变。
        let start = uri.find('<').map(|i| i + 1).unwrap_or(0);
        let end = uri.find('>').unwrap_or(uri.len());
        let uri = &uri[start..end];
        let uri = uri.trim_start_matches("sip:");
        let parts: Vec<&str> = uri.split('@').collect();
        let user = parts.first()?.trim();
        if user.is_empty() {
            return None;
        }
        if user.len() == 20 || user.len() == 22 {
            return Some(user.to_string());
        }
        // 兼容非标准 ID：UUID / hex / 任意 alphanumeric (>=8 chars)
        if user.len() >= 8
            && user
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            Some(user.to_string())
        } else {
            None
        }
    }

    fn extract_channel_id(uri: &str) -> String {
        let uri = uri.trim();
        if let Some(pos) = uri.find('@') {
            uri[..pos].trim_start_matches("sip:").to_string()
        } else {
            uri.trim_start_matches("sip:").to_string()
        }
    }

    fn get_branch(via: &str) -> Option<String> {
        crate::sip::core::header::top_via_branch(via).map(str::to_owned)
    }

    fn parse_sdp(sdp: &str) -> std::collections::HashMap<String, String> {
        let mut info = std::collections::HashMap::new();
        for line in sdp.lines() {
            if let Some(pos) = line.find('=') {
                let key = line[..pos].to_string();
                let value = line[pos + 1..].to_string();
                info.insert(key, value);
            }
        }
        info
    }

    fn generate_sdp_response(
        device_id: &str,
        mode: &str,
        video_port: Option<u16>,
        audio_port: Option<u16>,
    ) -> String {
        let v_port = video_port.unwrap_or(10000);
        let _a_port = audio_port.unwrap_or(0);

        format!(
            r#"v=0
o={} 0 0 IN IP4 127.0.0.1
s={}
c=IN IP4 127.0.0.1
t=0 0
m=video {} RTP/AVP 96
a=rtpmap:96 PS/90000
a=sendonly
y=0100000001
f=v/1/96/1/2/1/1/0
"#,
            device_id, mode, v_port
        )
    }

    fn parse_ptz_cmd(body: &str) -> Option<String> {
        let parsed = XmlParser::parse(body);
        parsed.get("PTZCmd").cloned()
    }

    fn parse_digest_params(auth: &str) -> std::collections::HashMap<String, String> {
        // Strip the leading "Digest " scheme keyword (RFC 2617). Without this
        // the parser would split the auth header at the first `,` and assign
        // "Digest username" as a key, causing `params.get("username")` to miss
        // and registration to always fail with 403.
        let auth_body = auth
            .strip_prefix("Digest ")
            .or_else(|| auth.strip_prefix("digest "))
            .unwrap_or(auth);
        let mut params = std::collections::HashMap::new();
        for part in auth_body.split(',') {
            let part = part.trim();
            if let Some(pos) = part.find('=') {
                let key = part[..pos].trim().to_string();
                let mut value = part[pos + 1..].trim().to_string();
                value = value.trim_matches('"').to_string();
                params.insert(key, value);
            }
        }

        params
    }

    fn validate_digest(auth: &str, username: &str, password: &str, realm: &str, uri: &str) -> bool {
        let params = Self::parse_digest_params(auth);
        let username2 = params.get("username").map(|s| s.as_str()).unwrap_or("");
        let response = params.get("response").map(|s| s.as_str()).unwrap_or("");
        let nonce = params.get("nonce").map(|s| s.as_str()).unwrap_or("");
        if username2 != username
            || nonce.is_empty()
            || params.get("realm").map(String::as_str) != Some(realm)
            || params
                .get("algorithm")
                .is_some_and(|a| !a.eq_ignore_ascii_case("MD5"))
        {
            return false;
        }

        let ha1 = format!(
            "{:x}",
            Md5::digest(format!("{}:{}:{}", username, realm, password))
        );
        // The authorization must bind the exact Request-URI on the wire.
        let Some(digest_uri) = params.get("uri").map(String::as_str) else {
            return false;
        };
        if digest_uri != uri {
            return false;
        }
        let ha2 = format!(
            "{:x}",
            Md5::digest(format!("{}:{}", "REGISTER", digest_uri))
        );
        // RFC 2617 §3.2.2: response 取决于客户端是否声明 qop。
        //   - 客户端带 qop="auth"        -> KD1 = MD5(HA1:nonce:nc:cnonce:qop:HA2)
        //   - 客户端未声明 qop (RFC 2069 兼容) -> KD1 = MD5(HA1:nonce:HA2)
        // 历史 bug: 此处把 cnonce 写死为 "00000001"，导致所有走 qop=auth 的设备
        // REGISTER 都会因为 expected != response 被 403 拒绝。
        let expected = match params.get("qop").map(|s| s.as_str()) {
            Some("auth") => {
                let Some(nc) = params.get("nc").map(String::as_str) else {
                    return false;
                };
                let Some(cnonce) = params.get("cnonce").map(String::as_str) else {
                    return false;
                };
                if nc.len() != 8
                    || !nc.bytes().all(|b| b.is_ascii_hexdigit())
                    || nc == "00000000"
                    || cnonce.is_empty()
                {
                    return false;
                }
                format!(
                    "{:x}",
                    Md5::digest(format!("{}:{}:{}:{}:auth:{}", ha1, nonce, nc, cnonce, ha2))
                )
            }
            None => {
                format!("{:x}", Md5::digest(format!("{}:{}:{}", ha1, nonce, ha2)))
            }
            Some(_) => return false,
        };

        expected == response
    }

    pub fn device_manager(&self) -> Arc<DeviceManager> {
        self.device_manager.clone()
    }

    /// Phase 1: 设备命令发送器（query_device_info/status/config）
    pub fn device_commander(&self) -> Arc<DeviceCommander> {
        self.device_commander.clone()
    }

    pub fn session_manager(&self) -> Arc<SessionManager> {
        self.session_manager.clone()
    }

    pub fn catalog_subscription_manager(&self) -> Arc<CatalogSubscriptionManager> {
        self.catalog_subscription_manager.clone()
    }

    pub async fn send_sip_message(&self, addr: SocketAddr, message: &str) -> Result<()> {
        let socket = self.socket.read().await;
        if let Some(ref sock) = *socket {
            sock.send_to(message.as_bytes(), addr).await?;
            tracing::debug!("SIP message sent to {}: {} bytes", addr, message.len());
        }
        Ok(())
    }

    pub async fn send_message_to_device(
        &self,
        device_id: &str,
        method: SipMethod,
        body: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<()> {
        self.send_message_to_device_inner(device_id, method, body, content_type, None)
            .await
    }

    async fn send_message_to_device_inner(
        &self,
        device_id: &str,
        method: SipMethod,
        body: Option<&str>,
        content_type: Option<&str>,
        catalog_sn: Option<u32>,
    ) -> Result<()> {
        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;

        let call_id = format!(
            "msg_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        let branch = generate_branch();
        if let Some(sn) = catalog_sn {
            if !self.catalog_sync_manager.bind_query_transaction(
                device_id,
                sn,
                &call_id,
                &branch,
                device_addr,
            ) {
                anyhow::bail!("设备目录查询会话已结束");
            }
        }
        let cseq = cseq_header(1, method.as_str());

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id,
            self.config.ip,
            self.config.port,
            generate_tag()
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );

        let mut headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
        ];

        if let Some(ct) = content_type {
            headers.push(("Content-Type", ct));
        }

        let uri = format!(
            "sip:{}@{}:{}",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request_from_method(method, &uri, &headers, body);
        let tcp_via = format!(
            "SIP/2.0/TCP {}:{};branch={};rport",
            self.config.ip, self.config.tcp_port, branch
        );
        let tcp_contact = format!(
            "<sip:{}@{}:{};transport=tcp>",
            self.config.device_id, self.config.ip, self.config.tcp_port
        );
        let tcp_headers: Vec<(&str, &str)> = headers
            .iter()
            .map(|&(name, value)| match name {
                "Via" => (name, tcp_via.as_str()),
                "Contact" => (name, tcp_contact.as_str()),
                _ => (name, value),
            })
            .collect();
        let tcp_message = Parser::generate_request_from_method(method, &uri, &tcp_headers, body);
        let sent_over_tcp = {
            let socket = self.socket.read().await;
            let socket = socket
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Socket not initialized"))?;
            crate::sip::transport::tcp::send_sip_out_with_route_hook(
                socket,
                device_addr,
                &message,
                &tcp_message,
                |route| {
                    if let Some(sn) = catalog_sn {
                        if !self
                            .catalog_sync_manager
                            .bind_query_transaction(device_id, sn, &call_id, &branch, route.peer)
                        {
                            anyhow::bail!("设备目录查询会话已结束");
                        }
                    }
                    Ok(())
                },
            )
            .await?
            .over_tcp
        };

        // 登记客户端事务：未收到响应时由事务层按 RFC 3261 §17 指数退避重传。
        //
        // 关键点：重传必须与首次发送**逐字一致**（尤其 Via branch），
        // 因此保存原始字节 `message`，而不是靠重新序列化 `request`。
        // 2026-09-11 之前事务层虽登记了"重传计数"，但 `process_timers`
        // 从不真正发送 —— 该缺陷现已修复（见 `sip/core/transaction.rs`）。
        //
        // **TCP 上不登记重传**：RFC 3261 §17.1.2 规定可靠传输（TCP）不做
        // 定时器重传，重传通道也只有 UDP socket。若在 TCP 发送后仍登记事务，
        // 事务层会把同一个请求再用 UDP 重发一遍 —— 设备会收到一个来自
        // 未知通道的重复请求（甚至触发 481）。
        if sent_over_tcp {
            tracing::debug!(
                "{} 经 TCP 发送到 {}，按 RFC 3261 §17.1.2 不登记重传事务",
                method.as_str(),
                device_id
            );
            return Ok(());
        }

        if let Ok(SipMessage::Request(req)) = Parser::parse(message.as_bytes()) {
            if let Some(ti) = TransportInfo::from_request(&req, &device_addr.to_string()) {
                let timers = self.transaction_manager.timers().clone();
                let txn = if matches!(method, SipMethod::Invite) {
                    Transaction::new_invite_client(req, ti, timers)
                } else {
                    Transaction::new_noninvite_client(req, ti, timers)
                };
                let txn_id = txn.id.clone();
                self.transaction_manager.add(txn).await;
                self.transaction_manager
                    .attach_raw_bytes(&txn_id, message.as_bytes().to_vec())
                    .await;
            }
        }

        tracing::info!(
            "Sent {} to device {} at {}",
            method.as_str(),
            device_id,
            device_addr
        );
        Ok(())
    }

    pub async fn send_catalog_query(&self, device_id: &str) -> Result<()> {
        self.send_catalog_query_with_range(device_id, None, None)
            .await
            .map(|_| ())
    }

    /// Only one catalog query per device may be in flight. Return its SN so
    /// callers cannot mistake a later query's state for their own result.
    pub async fn send_catalog_query_with_range(
        &self,
        device_id: &str,
        start: Option<&str>,
        end: Option<&str>,
    ) -> Result<u32> {
        self.send_catalog_query_to_target(device_id, None, start, end)
            .await
    }

    pub async fn send_catalog_query_to_target(
        &self,
        device_id: &str,
        target: Option<&str>,
        start: Option<&str>,
        end: Option<&str>,
    ) -> Result<u32> {
        let sn = next_sip_command_sn();
        let started = if let Some(target) = target {
            self.catalog_sync_manager
                .try_start_query(device_id, sn, target)
        } else {
            self.catalog_sync_manager.try_start_automatic(device_id, sn)
        };
        if !started {
            anyhow::bail!("设备目录查询正在进行中");
        }
        let body = build_catalog_query_body(target.unwrap_or(device_id), sn, start, end);
        if let Err(err) = self
            .send_message_to_device_inner(
                device_id,
                SipMethod::Message,
                Some(&body),
                Some("Application/MANSCDP+xml"),
                Some(sn),
            )
            .await
        {
            self.catalog_sync_manager
                .fail_for_sn(device_id, sn, "发送目录查询失败".to_string());
            return Err(err);
        }
        let manager = self.catalog_sync_manager.clone();
        let registered_device = device_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(8)).await;
            manager.finalize_partial_for_sn(&registered_device, sn, 8);
        });
        Ok(sn)
    }

    pub async fn send_device_control(
        &self,
        device_id: &str,
        channel_id: &str,
        cmd_type: &str,
        body: &str,
    ) -> Result<()> {
        let sn = next_sip_command_sn();
        // 国标 `DeviceControl` 只有 **一个** `<DeviceID>`，且通道级命令
        // （PTZ/录像/布防…）里它必须填**通道编码**；设备级命令
        // （TeleBoot / DeviceConfig）才填设备编码。此前固定填 device_id
        // 并额外附一个非标 `<ChannelID>`：多通道设备会把 PTZ/录像下发到
        // 设备本身，严格的设备端还会因未知元素直接丢弃报文。
        let xml_body = build_device_control_xml(device_id, channel_id, cmd_type, body, sn);

        self.send_message_to_device(
            device_id,
            SipMethod::Message,
            Some(&xml_body),
            Some("Application/MANSCDP+xml"),
        )
        .await
    }

    /// 发送前登记回执；调用方可等待设备返回的 DeviceControl/DeviceConfig Response。
    pub async fn send_device_control_confirmable(
        &self,
        device_id: &str,
        channel_id: &str,
        cmd_type: &str,
        body: &str,
    ) -> Result<(u32, oneshot::Receiver<String>)> {
        let pending_type = match cmd_type {
            "DeviceControl" => crate::sip::gb28181::PendingCmdType::DeviceControl,
            "DeviceConfig" => crate::sip::gb28181::PendingCmdType::DeviceConfig,
            _ => anyhow::bail!("unsupported confirmable command type"),
        };
        let sn = next_sip_command_sn();
        let pending_call_id = format!("ctl_{}_{}", device_id, sn);
        let target_id = if channel_id.is_empty() {
            device_id
        } else {
            channel_id
        };
        let (_request, receiver) = self
            .pending_request_manager
            .register_with_receiver_for_target(
                device_id,
                sn,
                pending_type,
                &pending_call_id,
                Some(5),
                target_id,
            );
        // 从**登记成功**起，本函数被取消（future 被 drop）时也必须撤掉这条 pending。
        //
        // 此前这个窗口是漏的：登记发生在 `send_message_to_device` 的 await 之前，
        // 而撤销守卫在调用方（handlers 层）才建立 —— 两者之间隔着一次 await，
        // 客户端在这一刻断开就会留下一条 pending，只能等 SIP 层的过期清理
        // （10s）才消失。守卫放在这里就补上了这段窗口。
        let mut guard = PendingDropGuard {
            manager: &self.pending_request_manager,
            call_id: pending_call_id.clone(),
            armed: true,
        };
        let xml_body = build_device_control_xml(device_id, channel_id, cmd_type, body, sn);
        if let Err(error) = self
            .send_message_to_device(
                device_id,
                SipMethod::Message,
                Some(&xml_body),
                Some("Application/MANSCDP+xml"),
            )
            .await
        {
            // guard 在这里析构 → 撤销登记。
            return Err(error);
        }
        // 发送成功：pending 的生命周期交给调用方（由调用方的守卫负责收尾），
        // 这里解除武装，别把刚登记好的 pending 撤掉。
        guard.disarm();
        Ok((sn, receiver))
    }

    pub fn cancel_device_control_pending(&self, device_id: &str, sn: u32) {
        self.pending_request_manager
            .cancel(&format!("ctl_{}_{}", device_id, sn));
    }

    /// 设置设备流传输模式（GB/T 28181 设备控制 — 整设备级，非通道级）
    /// 协议消息体：
    /// ```xml
    /// <Control>
    ///   <CmdType>DeviceControl</CmdType>
    ///   <SN>...</SN>
    ///   <DeviceID>...</DeviceID>
    ///   <Transport>TCP-PASSIVE</Transport>
    /// </Control>
    /// ```
    pub async fn send_device_transport(&self, device_id: &str, transport: &str) -> Result<()> {
        let xml_body = build_device_control_xml(
            device_id,
            device_id,
            "DeviceControl",
            &format!("<Transport>{}</Transport>", transport),
            next_sip_command_sn(),
        );

        self.send_message_to_device(
            device_id,
            SipMethod::Message,
            Some(&xml_body),
            Some("Application/MANSCDP+xml"),
        )
        .await
    }

    /// 发送 ConfigDownload 查询。
    /// `sn` 必须与登记 pending 请求时一致（设备在应答里回显 SN），
    /// 语义同 [`Self::send_device_info_query`]。
    pub async fn send_device_config_query(
        &self,
        device_id: &str,
        config_type: &str,
        sn: u32,
    ) -> Result<()> {
        let sn = if sn == 0 {
            chrono::Utc::now().timestamp() as u32
        } else {
            sn
        };
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>ConfigDownload</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
<ConfigType>{}</ConfigType>
</Query>"#,
            sn, device_id, config_type
        );

        self.send_message_to_device(
            device_id,
            SipMethod::Message,
            Some(&body),
            Some("Application/MANSCDP+xml"),
        )
        .await
    }

    ///发送设备信息查询
    /// 发送 DeviceInfo 查询。
    ///
    /// `sn` 必须由调用方提供，且**与登记 pending 请求时用的是同一个值** ——
    /// 设备会在应答 XML 里回显 SN，这是 Call-ID 对不上时唯一的关联依据。
    /// 此前这里内部另取 `Utc::now().timestamp()`，与调用方登记的 SN 不同，
    /// 于是 `/api/device/query/info` 与 `/status` **必然超时**。
    pub async fn send_device_info_query(&self, device_id: &str, sn: u32) -> Result<()> {
        self.send_device_info_query_to(device_id, device_id, sn)
            .await
    }

    pub async fn send_device_info_query_to(
        &self,
        device_id: &str,
        target_id: &str,
        sn: u32,
    ) -> Result<()> {
        let sn = if sn == 0 {
            chrono::Utc::now().timestamp() as u32
        } else {
            sn
        };
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>DeviceInfo</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Query>"#,
            sn,
            quick_xml::escape::escape(target_id)
        );

        self.send_message_to_device(
            device_id,
            SipMethod::Message,
            Some(&body),
            Some("Application/MANSCDP+xml"),
        )
        .await
    }

    /// 发送「预置位查询」（GB/T 28181：`<Query><CmdType>PresetQuery</CmdType>`）。
    ///
    /// `DeviceID` 填**被查询的通道**；设备用同一 SN 回一份带若干 `<PresetsInfo>` 的
    /// MESSAGE，`PendingResponseRouter` 按 `CmdType=PresetQuery` + SN + 通道命中
    /// `register_channel_query_with_receiver(.., PendingCmdType::PresetQuery)` 登记的
    /// 等待方。`sn` 必须与登记 pending 时是同一个值（语义同
    /// [`Self::send_device_info_query`]）。
    pub async fn send_preset_query(
        &self,
        device_id: &str,
        channel_id: &str,
        sn: u32,
    ) -> Result<()> {
        let sn = if sn == 0 {
            chrono::Utc::now().timestamp() as u32
        } else {
            sn
        };
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>PresetQuery</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Query>"#,
            sn,
            quick_xml::escape::escape(channel_id)
        );

        self.send_message_to_device(
            device_id,
            SipMethod::Message,
            Some(&body),
            Some("Application/MANSCDP+xml"),
        )
        .await
    }

    /// 发送设备状态查询
    /// 发送「移动位置查询」（GB/T 28181 A.2.4.3）。
    ///
    /// 设备会用同一 SN 回一份带 `<Longitude>/<Latitude>/<Speed>/<Direction>` 的
    /// MESSAGE；`PendingResponseRouter` 按 `CmdType=MobilePosition` + SN 命中
    /// `register_mobile_position_with_receiver` 注册的等待方。
    pub async fn send_mobile_position_query(&self, device_id: &str, sn: u32) -> Result<()> {
        let sn = if sn == 0 {
            chrono::Utc::now().timestamp() as u32
        } else {
            sn
        };
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>MobilePosition</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Query>"#,
            sn, device_id
        );

        self.send_message_to_device(
            device_id,
            SipMethod::Message,
            Some(&body),
            Some("Application/MANSCDP+xml"),
        )
        .await
    }

    /// 发送"设备当前报警查询"（GB/T 28181 A.2.4.4）。
    ///
    /// 与 DB 里的 `/api/alarm/list`（历史告警列表）**不是**一回事：这里真的向
    /// 设备下发 `<Query><CmdType>Alarm</CmdType>`，可选携带
    /// 报警级别区间 / 报警方式 / 报警类型 / 时间区间过滤条件，
    /// 设备回的 `Response/AlarmList` 由调用方解析。
    #[allow(clippy::too_many_arguments)]
    pub async fn send_alarm_query(
        &self,
        device_id: &str,
        start_priority: Option<&str>,
        end_priority: Option<&str>,
        alarm_method: Option<&str>,
        alarm_type: Option<&str>,
        start_time: Option<&str>,
        end_time: Option<&str>,
        sn: u32,
    ) -> Result<()> {
        let sn = if sn == 0 {
            chrono::Utc::now().timestamp() as u32
        } else {
            sn
        };
        let mut extra = String::new();
        let mut push = |tag: &str, v: Option<&str>| {
            if let Some(v) = v.map(str::trim).filter(|s| !s.is_empty()) {
                extra.push_str(&format!("<{tag}>{v}</{tag}>\n"));
            }
        };
        push("StartPriority", start_priority);
        push("EndPriority", end_priority);
        push("AlarmMethod", alarm_method);
        push("AlarmType", alarm_type);
        push("StartTime", start_time);
        push("EndTime", end_time);

        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>Alarm</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
{}</Query>"#,
            sn, device_id, extra
        );

        self.send_message_to_device(
            device_id,
            SipMethod::Message,
            Some(&body),
            Some("Application/MANSCDP+xml"),
        )
        .await
    }

    /// 发送 DeviceStatus 查询。`sn` 语义同 [`Self::send_device_info_query`]。
    pub async fn send_device_status_query(&self, device_id: &str, sn: u32) -> Result<()> {
        self.send_device_status_query_to(device_id, device_id, sn)
            .await
    }

    pub async fn send_device_status_query_to(
        &self,
        device_id: &str,
        target_id: &str,
        sn: u32,
    ) -> Result<()> {
        let sn = if sn == 0 {
            chrono::Utc::now().timestamp() as u32
        } else {
            sn
        };
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>DeviceStatus</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Query>"#,
            sn,
            quick_xml::escape::escape(target_id)
        );

        self.send_message_to_device(
            device_id,
            SipMethod::Message,
            Some(&body),
            Some("Application/MANSCDP+xml"),
        )
        .await
    }

    /// Send an Alarm subscription to a device so it pushes alarm notifications
    pub async fn send_alarm_subscribe(&self, device_id: &str, expires: u32) -> Result<()> {
        self.send_subscribe(device_id, "Alarm", expires).await
    }

    pub async fn send_subscribe(&self, device_id: &str, event: &str, expires: u32) -> Result<()> {
        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;

        let sn = chrono::Utc::now().timestamp();
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>{}</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Query>"#,
            event, sn, device_id
        );

        let call_id = format!(
            "sub_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        let branch = generate_branch();
        let cseq = "1 SUBSCRIBE".to_string();
        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id,
            self.config.ip,
            self.config.port,
            generate_tag()
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );
        let expires_header = expires.to_string();

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Expires", &expires_header),
            ("Max-Forwards", "70"),
            ("User-Agent", crate::sip::USER_AGENT),
            ("Event", event),
            ("Accept", "Application/MANSCDP+xml"),
            ("Content-Type", "Application/MANSCDP+xml"),
        ];

        let uri = format!(
            "sip:{}@{}:{}",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let request = Parser::generate_request("SUBSCRIBE", &uri, &headers, Some(&body));
        self.send_request_to(device_addr, &request).await?;

        if event.eq_ignore_ascii_case("Catalog") {
            let subscription = CatalogSubscription::new(
                &call_id,
                device_id,
                device_addr,
                &via,
                &from,
                &to,
                expires,
            );
            self.catalog_subscription_manager
                .subscribe(subscription)
                .await;
        }

        // Phase 2 R6: 注册到 SubscriptionLifecycle（变活代码，让后台 get_needing_renew 能找到）
        if let Some(sub_type) = match event {
            "Catalog" => Some(crate::sip::gb28181::SubscriptionType::Catalog),
            "MobilePosition" => Some(crate::sip::gb28181::SubscriptionType::MobilePosition),
            "Alarm" => Some(crate::sip::gb28181::SubscriptionType::Alarm),
            _ => None,
        } {
            self.subscription_lifecycle
                .register(device_id, sub_type, &call_id, expires);
            // Phase 2 R3: 订阅成功 → 重置失败计数
            self.renewal_failures
                .remove(&format!("{}_{}", device_id, sub_type.as_str()));
        }

        tracing::info!(
            "Sent SUBSCRIBE {} to device {} at {}",
            event,
            device_id,
            device_addr
        );
        Ok(())
    }

    /// 发送语音对讲 INVITE（平台 → 设备）。
    ///
    /// 与 `send_broadcast_invite` 一样，先让 ZLM 开一个收流端口，再把该端口
    /// 写进 `m=audio`。此前 `m=audio` 的端口固定为 0，而 SDP 中端口 0 表示
    /// 该媒体流被禁用，设备没有可推流的目标。
    /// 返回本次对讲的**真实 call_id**，供 handler 回给前端做后续关联
    /// （此前 handler 自己又拼了一个带毫秒时间戳的 callId，
    /// 与 TalkManager 里登记的 call_id 不是同一个，前端无法据此查询/停止对讲）。
    pub async fn send_talk_invite(&self, device_id: &str, channel_id: &str) -> Result<String> {
        // 1. 先开 ZLM RTP server（端口交给 ZLM 自动分配）
        //
        // 修正：此前 `open_rtp_server` 失败只记一条 warn 然后带着 media_port=0
        // 继续发 INVITE —— `m=audio 0` 在 SDP 里表示"该媒体流被禁用"，
        // 设备没有可推流的目标，对讲不可能建立，而接口仍然报"对讲请求已发送"。
        let stream_id = format!("talk_{}_{}", device_id, channel_id);
        let media_port: u16 = match self.zlm_client.as_ref() {
            Some(zlm) => {
                let info = zlm
                    .open_rtp_server(&crate::zlm::OpenRtpServerRequest {
                        secret: zlm.secret.clone(),
                        stream_id: stream_id.clone(),
                        port: Some(0),
                        use_tcp: Some(false),
                        rtp_type: Some(0),
                        recv_port: None,
                    })
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("为对讲申请 ZLM 收流端口失败（{}）: {}", stream_id, e)
                    })?;
                tracing::info!(
                    "ZLM RTP server opened for talk {} on port {}",
                    stream_id,
                    info.port
                );
                info.port
            }
            None => {
                return Err(anyhow::anyhow!("ZLM 未配置，无法为语音对讲分配收流端口"));
            }
        };
        if media_port == 0 {
            return Err(anyhow::anyhow!("ZLM 返回的对讲收流端口为 0"));
        }

        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;

        let call_id = format!(
            "talk_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        let branch = generate_branch();
        let cseq = cseq_header(1, "INVITE");
        let from_tag = generate_tag();

        // 2. 登记去话会话：此前只有「设备主动 INVITE 平台」这条入站路径
        //    会写 TalkManager，去话路径完全不登记，导致 /api/talk/list
        //    与 /api/talk/session 查不到刚发起的对讲，local_port 永远是 0。
        let mut session = self
            .talk_manager
            .create(&call_id, device_id, channel_id)
            .await;
        session.set_device_info(&device_addr.ip().to_string(), device_addr.port());
        session.set_zlm_stream(&stream_id);
        session.set_local_port(media_port);
        // SSRC 前缀 4 = 音频/广播；SDP 的 y= 与后续 RTP 包都用它
        let talk_ssrc = build_audio_ssrc(device_id);
        session.set_ssrc(&talk_ssrc);
        // 对话标识：BYE 必须复用同一个 From tag、且 CSeq 严格递增，
        // 否则真实设备按 481 拒绝，音频不会停。
        session.set_local_dialog(&from_tag, 1);
        session.status = TalkStatus::Inviting;
        self.talk_manager.update(&session).await;

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id, self.config.ip, self.config.port, from_tag
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );

        // 3. 登记 INVITE 上下文。
        //    修正：此前去话对讲完全不写 `session_manager`，而 `handle_response`
        //    发 ACK 依赖 `session_manager.get(&call_id)` 里的
        //    from/cseq/device_addr —— 拿不到就**根本不发 ACK**，
        //    GB28181 三次握手缺 ACK，设备不会推音频。
        self.session_manager
            .create(&call_id, device_id, channel_id, "Talk")
            .await;
        self.session_manager
            .set_invite_context(&call_id, from.clone(), 1, device_addr)
            .await;

        let sdp = crate::sip::gb28181::talk::build_talk_sdp_with_ssrc(
            &self.config.ip,
            media_port,
            &talk_ssrc,
        );

        // 国标的 Subject 形如 `<通道编码>:<SSRC>,<本级编码>:0`
        // （即 `channelId:ssrc,sipConfig.getId():0`）。
        // 此前把"本级编码"与"通道编码"写反了，且 SSRC 段放的是通道编码。
        let subject = build_device_invite_subject(channel_id, &talk_ssrc, &self.config.device_id);

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("User-Agent", crate::sip::USER_AGENT),
            ("Subject", &subject),
            ("Content-Type", "application/sdp"),
        ];

        let uri = format!(
            "sip:{}@{}:{}",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request("INVITE", &uri, &headers, Some(&sdp));

        self.send_request_to(device_addr, &message).await?;
        tracing::info!(
            "Sent TALK INVITE to device {} channel {} at {} (call_id={}, local_port={})",
            device_id,
            channel_id,
            device_addr,
            call_id,
            media_port
        );

        Ok(call_id)
    }

    pub async fn send_talk_bye(&self, device_id: &str, channel_id: &str) -> Result<()> {
        let session = self
            .talk_manager
            .get_by_device_channel(device_id, channel_id)
            .await
            .ok_or_else(|| {
                anyhow::anyhow!("No active talk session for {}/{}", device_id, channel_id)
            })?;

        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;

        let call_id = &session.call_id;
        let branch = generate_branch();
        // 对话内请求（RFC 3261 §12.2.2）：From tag 必须复用 INVITE 的本地 tag，
        // To 必须带 200 OK 给出的对端 tag，CSeq 必须严格大于 INVITE 的 CSeq。
        // 三条任一不满足，真实设备回 481 并**继续发送音频**。
        let cseq = cseq_header(session.bye_cseq(), "BYE").to_string();

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id,
            self.config.ip,
            self.config.port,
            session.local_tag.clone().unwrap_or_else(generate_tag)
        );
        let mut to = format!(
            "<sip:{}@{}:{}>",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        if let Some(remote_tag) = session.remote_tag.as_deref() {
            to = format!("{};tag={}", to, remote_tag);
        }

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", call_id),
            ("CSeq", &cseq),
            ("Max-Forwards", "70"),
        ];

        let uri = format!(
            "sip:{}@{}:{}",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request("BYE", &uri, &headers, None);
        self.send_request_to(device_addr, &message).await?;
        tracing::info!(
            "Sent TALK BYE to device {} channel {}",
            device_id,
            channel_id
        );

        self.talk_manager
            .update_status(call_id, TalkStatus::Terminating)
            .await;

        if let Some(ref stream_id) = session.zlm_stream_id {
            if let Some(ref zlm) = self.zlm_client {
                if let Err(e) = zlm
                    .close_rtp_server_eventually(stream_id, None, cleanup_queue::AFTER_BYE)
                    .await
                {
                    tracing::warn!(
                        "ZLM stream {} left open after BYE, retried later: {}",
                        stream_id,
                        e
                    );
                }
            }
        }

        // 会话生命周期收尾：BYE 已发出、RTP 端口已关，会话必须置为 Terminated
        // 并移出 TalkManager。此前只置 Terminating，而 `cleanup_expired` 只清理
        // Terminated —— 每个结束的对讲都会永久留在内存里，而且
        // `get_any_by_device_channel`（不限状态）可能取到这些僵尸会话。
        self.talk_manager
            .update_status(call_id, TalkStatus::Terminated)
            .await;
        self.talk_manager.remove(call_id).await;

        Ok(())
    }

    /// Phase 3.5: 发送语音广播 INVITE（设备 → 多个客户端方向，SSRC 前缀 4）
    ///
    /// 与 `send_talk_invite` 区别：talk 是客户端 → 设备（一对一），
    /// broadcast 是设备 → 客户端（一对多），SSRC 前缀 4。
    /// 设备推流到 ZLM RTP server（端口由 ZLM 自动分配避免与 talk 9100/9101 冲突）。
    pub async fn send_broadcast_invite(&self, device_id: &str, channel_id: &str) -> Result<String> {
        // 1. 提前开 ZLM RTP server，让设备知道推到哪个端口
        let stream_id = format!("broadcast_{}_{}", device_id, channel_id);
        let mut session = BroadcastSession::new(
            &format!("bc_{}_{}", device_id, chrono::Utc::now().timestamp_millis()),
            device_id,
            channel_id,
        );
        session.set_zlm_stream(&stream_id);

        if let Some(ref zlm) = self.zlm_client {
            let rtp_req = crate::zlm::OpenRtpServerRequest {
                secret: zlm.secret.clone(),
                stream_id: stream_id.clone(),
                port: Some(0), // Phase 3.5 R4 缓解：让 ZLM 自动分配端口避免与 talk 冲突
                use_tcp: Some(false),
                rtp_type: Some(0),
                recv_port: None,
            };
            match zlm.open_rtp_server(&rtp_req).await {
                Ok(rtp_server) => {
                    session.set_local_port(rtp_server.port);
                    tracing::info!(
                        "ZLM RTP server opened for broadcast on port {}",
                        rtp_server.port
                    );
                }
                Err(e) => {
                    tracing::warn!("Failed to open ZLM RTP server for broadcast: {}", e);
                }
            }
        }

        // 2. 发送 SIP INVITE（SSRC 第 4 段前缀 4 表示 Audio/Broadcast）
        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;
        let call_id = session.call_id.clone();
        let branch = generate_branch();
        let cseq = cseq_header(1, "INVITE").to_string();

        // SSRC 前缀 4 = Audio/Broadcast
        // 统一用 10 位 SSRC（此前是 "4" + id9 + "0" 共 11 位，不符合国标）
        let ssrc = build_audio_ssrc(device_id);

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from_tag = generate_tag();
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id, self.config.ip, self.config.port, from_tag
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );
        // Subject：`<通道编码>:<SSRC>,<本级编码>:0`
        let subject = build_device_invite_subject(channel_id, &ssrc, &self.config.device_id);

        // SDP s=Play；端口用刚分配好的 ZLM RTP server 端口
        let sdp = build_invite_sdp(&self.config.ip, session.local_port, "Play", Some(&ssrc));

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("User-Agent", crate::sip::USER_AGENT),
            ("Subject", &subject),
            ("Content-Type", "application/sdp"),
        ];

        let uri = format!(
            "sip:{}@{}:{}",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request("INVITE", &uri, &headers, Some(&sdp));

        // 对话标识 + SIP 事务上下文：
        // * `set_local_dialog`：BYE 复用 From tag、CSeq 递增（否则 481）；
        // * `session_manager`：200 OK 后要发 ACK，缺上下文就不发 ACK，
        //   国标三次握手不完整，设备不会推流。
        session.set_local_dialog(&from_tag, 1);
        self.session_manager
            .create(&call_id, device_id, channel_id, "Broadcast")
            .await;
        self.session_manager
            .set_invite_context(&call_id, from.clone(), 1, device_addr)
            .await;

        // 注册 200 OK 等待通道（必须在发包之前，防止竞态）。
        // 广播是"发完即返回"的接口，因此由后台任务消费这个响应：
        // 只做一件事 —— 把 200 OK 里对端 To tag 回填到 BroadcastSession，
        // 供 BYE 使用（不带 tag 的 BYE 会被设备判为 481 且继续推流）。
        let (tx, rx) = oneshot::channel::<SipResponse>();
        self.pending_invites.insert(call_id.clone(), tx);

        self.send_request_to(device_addr, &message).await?;
        tracing::info!(
            "Sent BROADCAST INVITE to device={} channel={} call_id={}",
            device_id,
            channel_id,
            call_id
        );

        // 3. 注册会话到 BroadcastManager（状态仍为 Pending，等 200 OK 置 Active）
        self.broadcast_manager.create(session.clone()).await;

        {
            let manager = self.broadcast_manager.clone();
            let pending = self.pending_invites.clone();
            let waiter_call_id = call_id.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(Duration::from_secs(15), rx).await {
                    Ok(Ok(resp)) if resp.status_code() == 200 => {
                        let tag = resp.headers.get("to").and_then(|t| extract_sip_tag(t));
                        manager.mark_answered(&waiter_call_id, tag.as_deref()).await;
                        tracing::debug!(
                            "BROADCAST 200 OK call_id={} remote_tag={:?}",
                            waiter_call_id,
                            tag
                        );
                    }
                    Ok(Ok(resp)) => {
                        tracing::warn!(
                            "BROADCAST INVITE 被拒绝 call_id={} status={} {}",
                            waiter_call_id,
                            resp.status_code(),
                            resp.reason
                        );
                    }
                    Ok(Err(_)) => {}
                    Err(_) => {
                        // 超时：没有 200 OK。清掉等待槽位，避免泄漏；
                        // 会话保持 Pending，由调用方/bye 路径处理。
                        pending.remove(&waiter_call_id);
                        tracing::warn!(
                            "BROADCAST INVITE 超时未收到 200 OK call_id={}",
                            waiter_call_id
                        );
                    }
                }
            });
        }

        Ok(call_id)
    }

    /// Phase 3.5: 发送语音广播 BYE（走 BroadcastManager，与 talk BYE 互不影响）
    pub async fn send_broadcast_bye(&self, device_id: &str, channel_id: &str) -> Result<()> {
        let session = self
            .broadcast_manager
            .get_by_device_channel(device_id, channel_id)
            .await
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No active broadcast session for {}/{}",
                    device_id,
                    channel_id
                )
            })?;

        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;
        let call_id = &session.call_id;
        let branch = generate_branch();
        // 与 talk/play 同理：BYE 必须是对话内请求，否则设备回 481 继续推流。
        let cseq = cseq_header(session.bye_cseq(), "BYE").to_string();

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id,
            self.config.ip,
            self.config.port,
            session.local_tag.clone().unwrap_or_else(generate_tag)
        );
        let mut to = format!(
            "<sip:{}@{}:{}>",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        if let Some(remote_tag) = session.remote_tag.as_deref() {
            to = format!("{};tag={}", to, remote_tag);
        }

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", call_id),
            ("CSeq", &cseq),
            ("Max-Forwards", "70"),
        ];

        let uri = format!(
            "sip:{}@{}:{}",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request("BYE", &uri, &headers, None);
        self.send_request_to(device_addr, &message).await?;
        tracing::info!(
            "Sent BROADCAST BYE to device {} channel {}",
            device_id,
            channel_id
        );

        self.broadcast_manager.start_terminating(call_id).await;

        if let Some(ref stream_id) = session.zlm_stream_id {
            if let Some(ref zlm) = self.zlm_client {
                if let Err(e) = zlm
                    .close_rtp_server_eventually(stream_id, None, cleanup_queue::AFTER_BYE)
                    .await
                {
                    tracing::warn!(
                        "ZLM stream {} left open after BYE, retried later: {}",
                        stream_id,
                        e
                    );
                }
            }
        }
        self.broadcast_manager.terminate(call_id).await;
        self.broadcast_manager.remove(call_id).await;

        Ok(())
    }

    /// 根据 InviteSessionManager 中的 active session 发送 BYE
    /// （用于 Play/Playback/Download 停止）。
    ///
    /// # 必须是一个**对话内**请求
    ///
    /// RFC 3261 §12.2.2：对话由 `Call-ID + 本地 tag + 远端 tag` 三元组标识。
    /// BYE 属于对话内请求，因此三样都必须与 INVITE 那次一致：
    ///
    /// * `From` 复用 INVITE 的本地 tag（此前每次 `generate_tag()` 生成新 tag）；
    /// * `To` 必须带上 200 OK 里的远端 tag（此前完全不写）；
    /// * `CSeq` 必须**严格大于** INVITE 的 CSeq（此前硬编码 `BYE 1`，
    ///   与 `INVITE 1` 相等）。
    ///
    /// 三条任一不满足，设备侧都匹配不到对话，典型答复是
    /// `481 Call/Transaction Does Not Exist`，**不会停止推流**。
    /// 按业务类型停止该设备通道最新的未终止会话。
    pub async fn send_session_bye_by_type(
        &self,
        device_id: &str,
        channel_id: &str,
        stream_type: crate::sip::gb28181::invite_session::StreamType,
    ) -> Result<String> {
        let session = self
            .invite_session_manager
            .get_latest_by_device_channel_type(device_id, channel_id, stream_type)
            .await
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No matching invite session for {}/{}",
                    device_id,
                    channel_id
                )
            })?;
        self.send_invite_session_bye(session).await
    }

    /// 仅终止本次 INVITE，避免失败清理误关同通道的另一条会话。
    pub async fn send_session_bye_by_call_id(&self, call_id: &str) -> Result<String> {
        let session = self
            .invite_session_manager
            .get(call_id)
            .await
            .filter(|session| session.is_active())
            .ok_or_else(|| anyhow::anyhow!("No active invite session for {}", call_id))?;
        self.send_invite_session_bye(session).await
    }

    /// Caller holds playback_control_send_lock across reservation and send.
    ///
    /// 每条回放都有日志行，所以对话内请求（INFO / BYE）的序号都先落库再发送，
    /// 重启后重建的对话才能从设备见过的最大序号之后继续。日志不可用时，
    /// 重建的对话拒绝发送（它的序号基准只存在于日志），新对话沿用进程内序号。
    async fn reserve_durable_playback_cseq(
        &self,
        session: &InviteSession,
        target: RequestTarget,
    ) -> Result<(InviteSession, u32)> {
        let (current, reserved) = self
            .invite_session_manager
            .reserve_playback_cseq(
                &session.call_id,
                &session.device_id,
                &session.channel_id,
                target,
            )
            .await
            .ok_or_else(|| anyhow::anyhow!("回放 SIP 对话已结束或 CSeq 已耗尽"))?;
        let Some(stream_id) = current.zlm_stream_id.clone() else {
            return Ok((current, reserved));
        };
        let recovered = current.recovered;
        let record = match load_playback_journal(
            &self.pool,
            &stream_id,
            &current.call_id,
            current.remote_tag.as_deref(),
        )
        .await
        {
            Ok(record) => record,
            Err(error) => {
                if recovered {
                    return Err(anyhow::anyhow!(
                        "回放恢复日志不可用，不能为重建的对话发送 SIP 命令: {}",
                        error
                    ));
                }
                tracing::warn!(%stream_id, "回放恢复日志不可用，沿用进程内 CSeq: {}", error);
                return Ok((current, reserved));
            }
        };
        let Some(record) = record.filter(|record| record.call_id == current.call_id) else {
            return Ok((current, reserved));
        };
        if recovered
            && (record.device_id != current.device_id
                || record.channel_id != current.channel_id
                || record.local_tag != current.local_tag
                || record.remote_tag != current.remote_tag
                || current.ssrc.as_deref() != Some(record.ssrc.as_str()))
        {
            return Err(anyhow::anyhow!("待恢复回放日志与 SIP 对话不匹配"));
        }
        let persisted = match crate::db::playback_recovery::reserve_cseq_at_least(
            &self.pool,
            &stream_id,
            Some(&current.call_id),
            i64::from(reserved),
        )
        .await
        {
            Ok(Some(persisted)) => u32::try_from(persisted)?,
            Ok(None) => {
                if recovered {
                    return Err(anyhow::anyhow!("待恢复回放日志状态无效或 CSeq 已耗尽"));
                }
                return Ok((current, reserved));
            }
            Err(error) => {
                if recovered {
                    return Err(anyhow::anyhow!(
                        "回放恢复日志不可用，不能为重建的对话发送 SIP 命令: {}",
                        error
                    ));
                }
                tracing::warn!(%stream_id, "回放恢复日志不可用，沿用进程内 CSeq: {}", error);
                return Ok((current, reserved));
            }
        };
        let current = self
            .invite_session_manager
            .advance_playback_cseq(&current.call_id, reserved, persisted, target)
            .await
            .ok_or_else(|| anyhow::anyhow!("回放 SIP 对话在预留序号期间发生变化"))?;
        Ok((current, persisted))
    }

    async fn send_invite_session_bye(
        &self,
        session: crate::sip::gb28181::invite_session::InviteSession,
    ) -> Result<String> {
        self.send_invite_session_bye_inner(session, true, RequestTarget::ActiveDialog)
            .await
    }

    /// Claim the dialog and send its BYE once its media is gone.
    ///
    /// Claiming first guarantees one BYE per dialog: the timeout hook, one unregister
    /// per schema and ZLM's own hook retries all report the same loss. `Ok(None)` means
    /// somebody else already holds the dialog. The RTP listener is already gone, so it
    /// is not closed again.
    ///
    /// The claim moves the dialog to `Terminating`, which turns away a stop request or
    /// playback control arriving meanwhile; the BYE goes out as the claimer
    /// ([`RequestTarget::ClaimedDialog`]), the one request allowed on a claimed dialog.
    ///
    /// When the BYE cannot be sent the dialog is given back. A playback dialog is also
    /// journaled as cleanup-pending, so an administrator can retry it with the original
    /// Call-ID — dropping it would lose the only way to end the dialog on the device.
    pub async fn end_dialog_for_media_loss(
        &self,
        call_id: &str,
        stream_id: &str,
        stream_type: StreamType,
    ) -> Result<Option<String>> {
        let Some(session) = self
            .invite_session_manager
            .claim_media_loss_cleanup(call_id, stream_id, &stream_type)
            .await
        else {
            return Ok(None);
        };
        match self
            .send_invite_session_bye_inner(session, false, RequestTarget::ClaimedDialog)
            .await
        {
            Ok(id) => Ok(Some(id)),
            Err(error) => {
                self.invite_session_manager
                    .release_media_loss_cleanup(call_id, stream_id, &stream_type)
                    .await;
                if matches!(stream_type, StreamType::Playback | StreamType::Download) {
                    if let Err(mark_error) =
                        crate::db::playback_recovery::mark_cleanup_pending(&self.pool, stream_id)
                            .await
                    {
                        tracing::error!(%call_id, "流已丢失但 BYE 未发出，标记待清理失败: {}", mark_error);
                    }
                }
                Err(error)
            }
        }
    }

    /// The live variant of [`Self::end_dialog_for_media_loss`].
    pub async fn send_bye_for_live_cleanup(
        &self,
        call_id: &str,
        stream_id: &str,
    ) -> Result<Option<String>> {
        self.end_dialog_for_media_loss(call_id, stream_id, StreamType::Play)
            .await
    }

    async fn send_invite_session_bye_inner(
        &self,
        session: crate::sip::gb28181::invite_session::InviteSession,
        close_rtp: bool,
        target: RequestTarget,
    ) -> Result<String> {
        let playback_send_guard = if session.stream_type == StreamType::Playback {
            Some(self.playback_control_send_lock.lock().await)
        } else {
            None
        };
        let session = if session.stream_type == StreamType::Playback {
            self.reserve_durable_playback_cseq(&session, target)
                .await?
                .0
        } else {
            session
        };
        let device_id = &session.device_id;
        let channel_id = &session.channel_id;

        // 设备可能刚刚掉线（正是要发 BYE 的常见场景），此时内存注册表里
        // 已经没有它 —— 回落到会话记录的对端地址，别让"重发 BYE"失败。
        let device_addr = match self.device_manager.get_address(device_id).await {
            Some(addr) => addr,
            None => session.peer_addr,
        };

        let call_id = session.call_id.clone();
        let branch = generate_branch();
        // 对话内 CSeq 严格递增
        let cseq_num = if session.stream_type == StreamType::Playback {
            session.invite_cseq
        } else {
            session.bye_cseq()
        };
        let cseq = cseq_header(cseq_num, "BYE");

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        // From 必须与 INVITE 逐字一致（含 tag）；老会话没有记录 tag 时
        // 才退回生成一个（否则连发出去的机会都没有）。
        let from_tag = session.local_tag.clone().unwrap_or_else(generate_tag);
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id, self.config.ip, self.config.port, from_tag
        );
        let mut to = format!(
            "<sip:{}@{}:{}>",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        if let Some(remote_tag) = session.remote_tag.as_deref() {
            to = format!("{};tag={}", to, remote_tag);
        }

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Max-Forwards", "70"),
        ];

        let uri = format!(
            "sip:{}@{}:{}",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request("BYE", &uri, &headers, None);
        let tcp_via = format!(
            "SIP/2.0/TCP {}:{};branch={};rport",
            self.config.ip, self.config.tcp_port, branch
        );
        let tcp_headers: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| {
                (
                    *name,
                    if *name == "Via" {
                        tcp_via.as_str()
                    } else {
                        *value
                    },
                )
            })
            .collect();
        let tcp_message = Parser::generate_request("BYE", &uri, &tcp_headers, None);
        self.send_request_to_variants(device_addr, &message, &tcp_message)
            .await?;
        tracing::info!(
            "Sent session BYE to device {} channel {} call_id={}",
            device_id,
            channel_id,
            call_id
        );

        self.invite_session_manager
            .update_status(&call_id, InviteSessionStatus::Terminating)
            .await;
        drop(playback_send_guard);

        if let (true, Some(ref stream_id)) = (close_rtp, &session.zlm_stream_id) {
            if let Some(ref zlm) = self.zlm_client {
                if let Err(e) = zlm
                    .close_rtp_server_eventually(
                        stream_id,
                        session.rtp_port,
                        cleanup_queue::AFTER_BYE,
                    )
                    .await
                {
                    tracing::warn!(
                        "ZLM stream {} left open after BYE, retried later: {}",
                        stream_id,
                        e
                    );
                }
            }
        }

        self.invite_session_manager
            .update_status(&call_id, InviteSessionStatus::Terminated)
            .await;

        Ok(call_id)
    }

    /// 发送 GB28181 回放控制命令（MANSRTSP）。
    ///
    /// 支持：Play / Pause / Resume / Stop / Seek / Scale。
    ///
    /// 两个关键点（此前都不对，导致回放控制**在真实设备上完全无效**）：
    ///
    /// 1. **报文族**：回放控制是 `Application/MANSRTSP`（RTSP 风格的
    ///    `PLAY`/`PAUSE`/`TEARDOWN`），不是设备控制的 MANSCDP XML ——
    ///    见 [`build_playback_control_mansrtsp`]。
    /// 2. **必须是对话内请求**（RFC 3261 §12.2.2）：Call-ID、From tag、To tag
    ///    必须与该路回放的 INVITE 对话一致，CSeq 严格递增。此前走
    ///    `send_message_to_device` 会新建 Call-ID/新 tag，设备无法把它关联到
    ///    正在播放的会话，只能丢弃。
    pub async fn send_playback_control(
        &self,
        device_id: &str,
        channel_id: &str,
        cmd: PlaybackControlCmd,
    ) -> Result<()> {
        self.send_playback_control_for_session(device_id, channel_id, None, cmd)
            .await
    }

    /// 指定 Call-ID 时只控制该回放；未指定时选择该通道最新的有效回放对话。
    pub async fn send_playback_control_for_session(
        &self,
        device_id: &str,
        channel_id: &str,
        call_id: Option<&str>,
        cmd: PlaybackControlCmd,
    ) -> Result<()> {
        if let PlaybackControlCmd::Seek { seek_time } = &cmd {
            if seek_time_to_npt(seek_time).is_none() {
                return Err(anyhow::anyhow!("无效的回放定位时间"));
            }
        }
        let _send_guard = self.playback_control_send_lock.lock().await;
        let session =
            select_playback_dialog(&self.invite_session_manager, device_id, channel_id, call_id)
                .await?;
        let (session, cseq_num) = self
            .reserve_durable_playback_cseq(&session, RequestTarget::ActiveDialog)
            .await?;
        let body = build_playback_control_mansrtsp(&cmd, cseq_num)?;
        let call_id = session.call_id.clone();
        let from_tag = session.local_tag.as_deref().ok_or_else(|| {
            anyhow::anyhow!("Playback dialog {} has no local tag", session.call_id)
        })?;
        let remote_tag = session.remote_tag.as_deref().ok_or_else(|| {
            anyhow::anyhow!("Playback dialog {} has no remote tag", session.call_id)
        })?;

        let addr = session.peer_addr;
        let branch = generate_branch();
        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id, self.config.ip, self.config.port, from_tag
        );
        let to = format!(
            "<sip:{}@{}:{}>;tag={}",
            channel_id,
            addr.ip(),
            addr.port(),
            remote_tag
        );
        let cseq = cseq_header(cseq_num, "INFO");

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Max-Forwards", "70"),
            ("Content-Type", "Application/MANSRTSP"),
        ];
        let uri = format!("sip:{}@{}:{}", channel_id, addr.ip(), addr.port());
        let message = Parser::generate_request("INFO", &uri, &headers, Some(&body));

        self.send_request_to(addr, &message).await?;
        tracing::info!(
            "回放控制已发送 {}/{} call_id={} cseq={} body={:?}",
            device_id,
            channel_id,
            call_id,
            cseq_num,
            body
        );
        Ok(())
    }

    /// 发送 GB28181 RecordInfo 查询请求（设备侧历史录像检索）
    pub async fn send_record_info_query(
        &self,
        device_id: &str,
        channel_id: &str,
        start_time: &str,
        end_time: &str,
        sn: i64,
    ) -> Result<String> {
        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;

        let call_id = format!(
            "recinfo_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        let branch = generate_branch();
        let cseq = cseq_header(1, "MESSAGE").to_string();

        // 注册 PendingRequest，让 A1 路由的 ResponseRouter 收到 RecordInfo
        // 响应时能 complete 此处注册的 entry；多包响应最终会聚合在 buffer 里
        // 由 accumulate_record_info 完成最后一块后写入 QueryResult::Raw(xml)。
        self.pending_request_manager.register(
            device_id,
            sn as u32,
            crate::sip::gb28181::pending_request::PendingCmdType::RecordInfo,
            &call_id,
            Some(15),
        );

        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>RecordInfo</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
<StartTime>{}</StartTime>
<EndTime>{}</EndTime>
</Query>"#,
            sn, channel_id, start_time, end_time
        );

        let content_length = body.len().to_string();

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id,
            self.config.ip,
            self.config.port,
            generate_tag()
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("User-Agent", crate::sip::USER_AGENT),
            ("Content-Type", "Application/MANSCDP+xml"),
            ("Content-Length", &content_length),
        ];

        let uri = format!(
            "sip:{}@{}:{}",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request("MESSAGE", &uri, &headers, Some(&body));

        self.send_request_to(device_addr, &message).await?;
        tracing::info!(
            "Sent RecordInfo query to device {} channel {} [{}-{}]",
            device_id,
            channel_id,
            start_time,
            end_time
        );

        Ok(call_id)
    }

    /// Phase 3.3: 发送 RecordInfo 查询并等待多包响应，返回聚合后的 items
    ///
    /// 与 fire-and-forget 的 `send_record_info_query` 不同：
    /// 1. 使用 `register_record_info_multi_packet` 注册多包缓冲
    /// 2. await 累积完成的 XML（最多 15s）
    /// 3. 解析为 `Vec<RecordInfoItem>` 返回
    ///
    /// 失败时（设备离线 / 超时）返回空 vec，调用方应降级到 ZLM MP4 文件列表。
    pub async fn send_record_info_query_and_wait(
        &self,
        device_id: &str,
        channel_id: &str,
        start_time: &str,
        end_time: &str,
        sn: i64,
    ) -> Result<Vec<RecordInfoItem>> {
        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;

        let call_id = format!(
            "recinfo_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        let branch = generate_branch();
        let cseq = cseq_header(1, "MESSAGE").to_string();

        // 1. 注册多包 RecordInfo 等待
        let (_req, rx) = self
            .pending_request_manager
            .register_record_info_multi_packet(device_id, sn as u32, &call_id, 15);

        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>RecordInfo</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
<StartTime>{}</StartTime>
<EndTime>{}</EndTime>
</Query>"#,
            sn, channel_id, start_time, end_time
        );

        let content_length = body.len().to_string();

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id,
            self.config.ip,
            self.config.port,
            generate_tag()
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("User-Agent", crate::sip::USER_AGENT),
            ("Content-Type", "Application/MANSCDP+xml"),
            ("Content-Length", &content_length),
        ];

        // 2. 发送 SIP MESSAGE
        let uri = format!(
            "sip:{}@{}:{}",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request("MESSAGE", &uri, &headers, Some(&body));
        self.send_request_to(device_addr, &message).await?;
        tracing::info!(
            "Sent RecordInfo query (async) to device {} channel {} [{}-{}]",
            device_id,
            channel_id,
            start_time,
            end_time
        );

        // 3. 等待多包累积完成（15s 超时）
        match tokio::time::timeout(Duration::from_secs(15), rx).await {
            Ok(Ok(xml)) => {
                let items = parse_record_info_items(&xml);
                tracing::info!(
                    "RecordInfo async: device={} channel={} received {} items",
                    device_id,
                    channel_id,
                    items.len()
                );
                // 4. 落库复用 gb_cloud_record（已有三态 cfg，Phase 3.3 严禁新建 record 表）
                if !items.is_empty() {
                    if let Err(e) = crate::db::cloud_record::insert_records(
                        &self.pool, device_id, channel_id, start_time, end_time, &items,
                    )
                    .await
                    {
                        tracing::warn!("Failed to persist RecordInfo to gb_cloud_record: {}", e);
                    }
                }
                Ok(items)
            }
            Ok(Err(_cancelled)) => {
                // 通道被关闭（注册已清理）；降级返回空
                tracing::warn!("RecordInfo wait channel cancelled for {}", call_id);
                self.pending_request_manager.cancel_multi_packet(&call_id);
                Ok(Vec::new())
            }
            Err(_timeout) => {
                tracing::warn!("RecordInfo wait timeout (15s) for {}", call_id);
                self.pending_request_manager.cancel_multi_packet(&call_id);
                Ok(Vec::new())
            }
        }
    }

    /// 出站 INVITE（Play / Playback / Download）的业务会话登记。
    ///
    /// # 为什么必须有这一步
    ///
    /// 项目里有**两张**会话表，职责不同、容易被混淆：
    ///
    /// * `session_manager`（`sip/gb28181/invite.rs`）：SIP 事务层上下文，
    ///   只保存发 ACK 需要的东西（From 头、CSeq、设备地址）。
    /// * `invite_session_manager`（`sip/gb28181/invite_session.rs`）：
    ///   **业务会话表**，记录"谁在拉哪个设备的哪个通道、走哪个 ZLM 流、
    ///   对话的本地/对端 tag"，是 BYE、无人观看自动关流、会话统计与
    ///   清理的共同依据。
    ///
    /// 此前只有**入站** INVITE（设备呼入的 Talk/Broadcast）会写业务表，
    /// 出站 Play/Playback/Download 一律不写。后果是实打实的功能缺失：
    /// `send_session_bye()` 永远返回 "No active invite session"，
    /// 于是 `/api/play/stop`、`/api/playback/stop` 只关掉 ZLM 的 RTP
    /// 端口，**从不给设备发 BYE**，设备会一直往已关闭的端口推流；
    /// 会话列表/统计把这些通道全部漏掉。
    #[allow(clippy::too_many_arguments)]
    async fn register_outbound_invite(
        &self,
        call_id: &str,
        device_id: &str,
        channel_id: &str,
        stream_type: crate::sip::gb28181::invite_session::StreamType,
        device_addr: SocketAddr,
        from_tag: &str,
        invite_cseq: u32,
        media_port: u16,
        ssrc: Option<&str>,
        lease: Option<crate::sip::gb28181::ssrc::SsrcLease>,
    ) {
        let mut session = crate::sip::gb28181::invite_session::InviteSession::new(
            call_id,
            device_id,
            channel_id,
            stream_type,
            device_addr,
        );
        session.set_device_info(&device_addr.ip().to_string(), device_addr.port());
        session.set_local_dialog(from_tag, invite_cseq);
        session.media_port = media_port;
        // 回调里的端口字段要和它对照，见 `zlm::hook::stale_rtp_timeout_reason`。
        session.set_rtp_port(media_port);
        session.ssrc = ssrc.map(|s| s.to_string());
        if let Some(lease) = lease {
            self.invite_session_manager
                .create_owned(session, lease)
                .await;
        } else {
            self.invite_session_manager.create(session).await;
        }
    }

    /// 旧 fire-and-forget 接口（保留兼容）
    pub async fn send_play_invite(&self, device_id: &str, channel_id: &str) -> Result<()> {
        let _ = self
            .send_play_invite_and_wait(device_id, channel_id, 0, None, "UDP")
            .await;
        Ok(())
    }

    /// 完整的 play_start 信令：
    /// 1. 先由调用方分配好 ZLM RTP 端口（media_port）、ssrc
    /// 2. 构建规范 GB28181 SDP（s=Play）
    /// 3. 发送 SIP INVITE 到设备
    /// 4. 等待设备回 200 OK（超时 15s）
    /// 返回: Ok(call_id)  设备接受； Err(e) 超时或设备拒绝
    pub async fn send_play_invite_and_wait(
        &self,
        device_id: &str,
        channel_id: &str,
        media_port: u16,
        ssrc: Option<&str>,
        media_mode: &str,
    ) -> Result<(String, SipResponse)> {
        let call_id = format!(
            "play_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        self.send_play_invite_and_wait_with_call_id(
            device_id, channel_id, media_port, ssrc, call_id, media_mode, None,
        )
        .await
    }

    pub async fn send_play_invite_and_wait_for_stream(
        &self,
        device_id: &str,
        channel_id: &str,
        media_port: u16,
        ssrc: Option<&str>,
        media_mode: &str,
        stream_id: &str,
    ) -> Result<(String, SipResponse)> {
        let call_id = format!(
            "play_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        self.send_play_invite_and_wait_with_call_id(
            device_id,
            channel_id,
            media_port,
            ssrc,
            call_id,
            media_mode,
            Some(stream_id),
        )
        .await
    }

    async fn send_play_invite_and_wait_with_call_id(
        &self,
        device_id: &str,
        channel_id: &str,
        media_port: u16,
        ssrc: Option<&str>,
        call_id: String,
        media_mode: &str,
        zlm_stream_id: Option<&str>,
    ) -> Result<(String, SipResponse)> {
        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;

        let branch = generate_branch();
        let cseq = cseq_header(1, "INVITE").to_string();
        let from_tag = generate_tag();

        // SSRC 统一由 `build_play_ssrc` 生成（10 位：1 位类型 + 设备号前 9 位）。
        // 此处原先是 `format!("0{:0>9}0", …)`，多补了一个尾 0 ⇒ 11 位，
        // 与 SsrcManager 的口径不一致，同一个设备在
        // 不同路径会拿到不同长度的 SSRC。
        let ssrc_str = ssrc
            .map(|s| s.to_string())
            .unwrap_or_else(|| build_play_ssrc(device_id));

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id, self.config.ip, self.config.port, from_tag
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );
        // Subject：`<通道编码>:<SSRC>,<本级编码>:0`
        let subject = build_device_invite_subject(channel_id, &ssrc_str, &self.config.device_id);

        // 规范 SDP – s=Play，使用真实 RTP 端口
        let sdp = crate::sip::gb28181::sdp_builder::live_sdp_for_mode(
            &self.config.ip,
            media_port,
            &ssrc_str,
            media_mode,
        );

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("User-Agent", crate::sip::USER_AGENT),
            ("Subject", &subject),
            ("Content-Type", "application/sdp"),
        ];

        // 注册等待 channel，_必须_ 在发包之前注册，防止竞态
        let (tx, rx) = oneshot::channel::<SipResponse>();
        self.pending_invites.insert(call_id.clone(), tx);

        // 创建 session_manager 条目（如果还不存在）并保存 INVITE 上下文，
        // handle_response 收到 200 OK 时据此发 ACK —— GB28181 三次握手
        // 缺 ACK 设备不推流。
        // 实时播放 stream_type = "Play"
        self.session_manager
            .create(&call_id, device_id, channel_id, "Play")
            .await;
        self.session_manager
            .set_invite_context(&call_id, from.clone(), 1, device_addr)
            .await;
        // 业务会话登记（BYE / 会话统计 / 无人观看关流的依据）
        self.register_outbound_invite(
            &call_id,
            device_id,
            channel_id,
            crate::sip::gb28181::invite_session::StreamType::Play,
            device_addr,
            &from_tag,
            1,
            media_port,
            Some(ssrc_str.as_str()),
            None,
        )
        .await;

        // Bind the exact live session before sending the INVITE, so an RTP
        // timeout hook can locate it without confusing playback/downloads.
        if let Some(stream_id) = zlm_stream_id {
            self.invite_session_manager
                .set_zlm_stream_by_call_id(&call_id, stream_id, "rtp")
                .await;
        }

        let uri = format!(
            "sip:{}@{}:{}",
            channel_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message = Parser::generate_request("INVITE", &uri, &headers, Some(&sdp));
        let tcp_via = format!(
            "SIP/2.0/TCP {}:{};branch={};rport",
            self.config.ip, self.config.tcp_port, branch
        );
        let tcp_contact = format!(
            "<sip:{}@{}:{};transport=tcp>",
            self.config.device_id, self.config.ip, self.config.tcp_port
        );
        let tcp_headers: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| {
                (
                    *name,
                    match *name {
                        "Via" => tcp_via.as_str(),
                        "Contact" => tcp_contact.as_str(),
                        _ => *value,
                    },
                )
            })
            .collect();
        let tcp_message = Parser::generate_request("INVITE", &uri, &tcp_headers, Some(&sdp));
        if let Err(error) = self
            .send_request_to_variants(device_addr, &message, &tcp_message)
            .await
        {
            self.pending_invites.remove(&call_id);
            self.session_manager.remove(&call_id).await;
            self.invite_session_manager.remove(&call_id).await;
            return Err(error);
        }
        tracing::info!(
            "Sent PLAY INVITE to device={} channel={} port={} ssrc={} call_id={}",
            device_id,
            channel_id,
            media_port,
            ssrc_str,
            call_id
        );

        // 等待 200 OK（15 秒超时）。rx 现在带整个 SipResponse(含 SDP),
        // 调用方需要根据设备宣告的 m= 端口调 ZLM connectRtpServer。
        match tokio::time::timeout(Duration::from_secs(15), rx).await {
            Ok(Ok(resp)) => {
                if resp.status_code() != 200 {
                    self.session_manager.remove(&call_id).await;
                    self.invite_session_manager.remove(&call_id).await;
                    return Err(InviteRejected {
                        status: resp.status_code(),
                        reason: resp.reason.clone(),
                    }
                    .into());
                }
                tracing::info!(
                    "INVITE 200 OK received for call_id={} has_body={}",
                    call_id,
                    resp.body.is_some()
                );
                Ok((call_id, resp))
            }
            Ok(Err(_)) => {
                self.pending_invites.remove(&call_id);
                self.session_manager.remove(&call_id).await;
                self.invite_session_manager.remove(&call_id).await;
                Err(anyhow::anyhow!("INVITE cancelled or device rejected"))
            }
            Err(_) => {
                self.pending_invites.remove(&call_id);
                self.session_manager.remove(&call_id).await;
                self.invite_session_manager.remove(&call_id).await;
                Err(anyhow::anyhow!(
                    "INVITE timeout – device did not respond in 15s"
                ))
            }
        }
    }

    /// 增强版播放 INVITE：SIP 200 OK 后等待 ZLM Hook 媒体到达
    ///
    /// 流程：
    ///   1. 注册 MediaWaiter（等待 ZLM Hook 触发）
    ///   2. 发送 SIP INVITE，等待 200 OK（15s）
    ///   3. 等待 ZLM media-arrival hook（15s）
    ///   4. 成功：返回 stream_id 和播放地址；失败：清理资源
    pub async fn send_play_invite_and_wait_media(
        &self,
        device_id: &str,
        channel_id: &str,
        media_port: u16,
        zlm_stream_id: &str,
        ssrc: Option<&str>,
        timeout_secs: u64,
        media_mode: &str,
    ) -> Result<(String, String, Option<SipResponse>)> {
        let call_id = format!(
            "play_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );

        // 1. 注册媒体等待器（早于发包，防止竞态）
        let _waiter_key: String;
        let media_rx: tokio::sync::oneshot::Receiver<MediaWaitResult>;
        {
            let (wk, rx) =
                self.media_waiter_manager
                    .register(&call_id, zlm_stream_id, "rtp", timeout_secs);
            _waiter_key = wk;
            media_rx = rx;
        }

        // 2. 发送 SIP INVITE，等待 200 OK
        let invite_resp = match self
            .send_play_invite_and_wait_with_call_id(
                device_id,
                channel_id,
                media_port,
                ssrc,
                call_id.clone(),
                media_mode,
                Some(zlm_stream_id),
            )
            .await
        {
            Ok((_call_id, resp)) => {
                tracing::info!(
                    "SIP 200 OK for call_id={}, now waiting ZLM media...",
                    call_id
                );
                Some(resp)
            }
            Err(e) => {
                // SIP 失败，清理等待器
                self.media_waiter_manager.cancel_by_call_id(&call_id);
                return Err(e);
            }
        };

        // 3. 等待 ZLM Hook 触发 media-ready
        let result = match tokio::time::timeout(Duration::from_secs(timeout_secs), media_rx).await {
            Ok(Ok(MediaWaitResult::MediaReady {
                zlm_stream_id: zid,
                app,
            })) => {
                tracing::info!("Media ready: stream_id={} app={}", zid, app);
                // 4. 更新 InviteSession 状态为 Active
                self.invite_session_manager.activate(&call_id).await;
                Ok((call_id.clone(), zid, invite_resp))
            }
            Ok(Ok(MediaWaitResult::Timeout)) => {
                let _ = self.media_waiter_manager.cleanup_expired();
                Err(anyhow::anyhow!("Media wait timeout"))
            }
            Ok(Ok(MediaWaitResult::SessionNotFound)) => {
                let _ = self.media_waiter_manager.cleanup_expired();
                Err(anyhow::anyhow!("Media session not found"))
            }
            Ok(Ok(MediaWaitResult::DeviceRejected { status, reason })) => {
                Err(InviteRejected { status, reason }.into())
            }
            Ok(Err(_)) => {
                let _ = self.media_waiter_manager.cleanup_expired();
                Err(anyhow::anyhow!("Media wait channel closed unexpectedly"))
            }
            Err(_) => {
                let _ = self.media_waiter_manager.cleanup_expired();
                Err(anyhow::anyhow!(
                    "ZLM media timeout – stream did not arrive in {}s",
                    timeout_secs
                ))
            }
        };
        if result.is_err() {
            self.media_waiter_manager.cancel_by_call_id(&call_id);
            if let Err(error) = self.send_session_bye_by_call_id(&call_id).await {
                tracing::warn!(%call_id, "媒体未就绪后发送 BYE 失败: {error}");
            }
        }
        result
    }

    /// 通过 stream_id 触发 MediaWaiter（ZLM Hook 调用）
    /// 返回 true 表示等待者被成功唤醒，false 表示没有等待中的请求
    pub async fn notify_media_ready_by_stream(&self, stream_id: &str, app: &str) -> bool {
        self.media_waiter_manager.resolve_by_stream(stream_id, app)
    }

    /// 按需拉起一路实时流（国标设备 → ZLM），返回 ZLM 的 stream_id。
    ///
    /// 供 `on_stream_not_found` hook 的按需拉流与 `StreamReconnectManager`
    /// 的自动重连复用，是与 `/api/play/start` 同一条媒体链路：
    ///
    /// 1. `openRtpServer` 让 ZLM 分配一个真实收流端口；
    /// 2. 用**该端口**发 INVITE（`m=video 0` 等于禁用媒体，设备无处可推）；
    /// 3. 等 SIP 200 OK + ZLM 媒体到达；
    /// 4. 若设备 200 OK 宣告的 `m=` 端口与 ZLM 端口不同（TCP 被动模式的
    ///    典型行为），用 `connectRtpServer` 让 ZLM 主动连过去接管。
    ///
    /// 修正：此前两个调用方都传 `media_port = 0`，SDP 里就是 `m=video 0`，
    /// 于是"重连/按需拉流"永远只是发了一个设备无法使用的 INVITE，
    /// 媒体永远不会到达 —— 功能形同虚设。
    pub async fn start_live_stream(
        &self,
        device_id: &str,
        channel_id: &str,
        timeout_secs: u64,
    ) -> Result<String> {
        self.start_live_stream_inner(device_id, channel_id, timeout_secs, false)
            .await
    }

    pub(crate) async fn start_live_stream_for_on_demand(
        &self,
        device_id: &str,
        channel_id: &str,
        timeout_secs: u64,
    ) -> Result<String> {
        self.start_live_stream_inner(device_id, channel_id, timeout_secs, true)
            .await
    }

    async fn start_live_stream_inner(
        &self,
        device_id: &str,
        channel_id: &str,
        timeout_secs: u64,
        respect_manual_stop: bool,
    ) -> Result<String> {
        let zlm = self
            .zlm_client
            .clone()
            .ok_or_else(|| anyhow::anyhow!("ZLM client not configured"))?;

        let stream_id = format!("{}_{}", device_id, channel_id);
        // Share the same per-stream guard as manual play/stop and cleanup.
        // Concurrent reconnects must not close or replace each other's RTP server.
        let _live_guard = self.live_stream_lock(&stream_id).lock().await;
        // A manual stop can win the lock after the hook scheduled this start.
        if respect_manual_stop && self.stream_reconnect_manager.is_suppressed(&stream_id) {
            return Err(anyhow::anyhow!("直播已由用户停止"));
        }
        let device = self
            .device_manager
            .get(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;
        let stored = db_device::get_device_by_device_id(&self.pool, device_id).await?;
        let fallback_transport = match device.transport {
            crate::sip::gb28181::device::TransportMode::TCP => "TCP",
            crate::sip::gb28181::device::TransportMode::UDP => "UDP",
        };
        let transport_mode = crate::sip::gb28181::sdp_builder::live_media_mode(
            stored.as_ref().and_then(|d| d.stream_mode.as_deref()),
            stored
                .as_ref()
                .and_then(|d| d.transport.as_deref())
                .or(Some(fallback_transport)),
        );
        let passive = transport_mode == "TCP-PASSIVE";
        let is_tcp = matches!(
            transport_mode.as_str(),
            "TCP" | "TCP-ACTIVE" | "TCP-PASSIVE"
        );
        let ssrc = build_play_ssrc(device_id);

        // 该通道的流**已经在 ZLM 上**（上一次点播还没结束、或另一个观看者刚拉起）
        // 时直接复用：否则 `openRtpServer` 会回 `-300 This stream already exists`，
        // 于是「级联点播 / 再次播放」直接失败 —— 实测：上级平台点播一次后，
        // 第二次点播因为上一条流还在而被拒。
        let media = zlm
            .get_media_list(None, Some("rtp"), Some(&stream_id))
            .await
            .map_err(|_| anyhow::anyhow!("无法确认媒体流状态"))?;
        if media.iter().any(|item| {
            item.app == "rtp" && item.stream == stream_id && item.vhost == "__defaultVhost__"
        }) {
            let owner = self
                .invite_session_manager()
                .get_latest_by_device_channel_type(device_id, channel_id, StreamType::Play)
                .await;
            if !owner.as_ref().is_some_and(|session| {
                session.is_active()
                    && session.zlm_stream_id.as_deref() == Some(stream_id.as_str())
                    && session.zlm_app == "rtp"
            }) {
                return Err(anyhow::anyhow!("无法确认已有媒体与活动直播会话的归属"));
            }
            tracing::info!(
                "start_live_stream: {}/{} 的流已存在于 ZLM，直接复用",
                device_id,
                channel_id
            );
            return Ok(stream_id);
        }

        // 媒体没了但 **RTP server 还占着同一个 stream_id**（上一次点播异常结束/
        // 刚被无人观看关流）：`openRtpServer` 同样会回
        // `-300 This stream already exists`，但这次没有任何媒体可复用 ——
        // 必须先把残留的收流 server 关掉再重新申请端口。
        // getRtpInfo only reports RTP sources after packets arrive; a listening
        // server without packets still occupies the stream ID. Inspect the
        // server list instead, and never infer absence if that query fails.
        let existing = zlm
            .list_rtp_servers()
            .await
            .map_err(|_| anyhow::anyhow!("无法确认 RTP 服务状态"))?
            .into_iter()
            .filter(|server| server.stream_id == stream_id)
            .collect::<Vec<_>>();
        if !existing.is_empty() {
            if existing.len() != 1
                || existing[0].app.as_deref() != Some("rtp")
                || existing[0].vhost.as_deref() != Some("__defaultVhost__")
            {
                return Err(anyhow::anyhow!("无法确认 RTP 服务的应用或虚拟主机归属"));
            }
            let info = &existing[0];
            if self
                .invite_session_manager()
                .get_by_zlm_stream_id(&stream_id)
                .await
                .is_some()
            {
                return Err(anyhow::anyhow!("直播会话存在，媒体状态尚未就绪"));
            }
            if !self.single_node_mode {
                return Err(anyhow::anyhow!("无法确认集群媒体服务归属，请检查其他节点"));
            }
            tracing::warn!(
                "start_live_stream: {} 存在残留的 RTP server（端口 {:?}），先关闭再重开",
                stream_id,
                info.port
            );
            zlm.close_rtp_server_eventually(
                &stream_id,
                Some(info.port),
                cleanup_queue::LEFT_BY_PREVIOUS_RUN,
            )
            .await
            .map_err(|_| anyhow::anyhow!("无法关闭残留 RTP 服务"))?;
        }

        // Do not let the previous stream's early notification satisfy this start.
        self.media_waiter_manager().forget_early_ready(&stream_id);
        let rtp_server = zlm
            .open_rtp_server(&crate::zlm::OpenRtpServerRequest {
                secret: zlm.secret.clone(),
                stream_id: stream_id.clone(),
                port: Some(0),
                use_tcp: Some(is_tcp),
                rtp_type: Some(if passive {
                    2
                } else if is_tcp {
                    1
                } else {
                    0
                }),
                recv_port: None,
            })
            .await?;

        tracing::info!(
            "start_live_stream: opened ZLM RTP port {} for {}/{} (tcp={})",
            rtp_server.port,
            device_id,
            channel_id,
            is_tcp
        );

        if passive {
            let (call_id, response) = match self
                .send_play_invite_and_wait_for_stream(
                    device_id,
                    channel_id,
                    rtp_server.port,
                    Some(&ssrc),
                    &transport_mode,
                    &stream_id,
                )
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    release_after_failed_start(zlm.as_ref(), &stream_id, rtp_server.port).await;
                    return Err(error);
                }
            };
            let result: Result<()> = async {
                let (host, port) = crate::sip::gb28181::sdp_builder::parse_passive_video_target(
                    response.body.as_deref().unwrap_or_default(),
                    device.ip.as_deref(),
                )
                .map_err(|error| anyhow::anyhow!(error))?;
                let waiters = self.media_waiter_manager();
                let (_, rx) = waiters.register(&call_id, &stream_id, "rtp", timeout_secs);
                let first = zlm.connect_rtp_server(&stream_id, &host, port, None).await;
                let connected = if first.is_err() {
                    if let Some(fallback) = device
                        .ip
                        .as_deref()
                        .filter(|ip| !ip.is_empty() && *ip != host)
                    {
                        zlm.connect_rtp_server(&stream_id, fallback, port, None)
                            .await
                    } else {
                        first
                    }
                } else {
                    first
                };
                if let Err(error) = connected {
                    waiters.cancel_by_call_id(&call_id);
                    let detail = if zlm.secret.is_empty() {
                        "ZLM connection failed".to_string()
                    } else {
                        error.to_string().replace(&zlm.secret, "[redacted]")
                    };
                    return Err(anyhow::anyhow!(detail));
                }
                match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx).await {
                    Ok(Ok(crate::sip::gb28181::media_waiter::MediaWaitResult::MediaReady {
                        zlm_stream_id,
                        app,
                    })) if zlm_stream_id == stream_id && app == "rtp" => Ok(()),
                    _ => {
                        waiters.cancel_by_call_id(&call_id);
                        Err(anyhow::anyhow!("TCP-PASSIVE media did not become ready"))
                    }
                }
            }
            .await;
            if let Err(error) = result {
                release_after_failed_start(zlm.as_ref(), &stream_id, rtp_server.port).await;
                let _ = self.send_session_bye_by_call_id(&call_id).await;
                return Err(error);
            }
            return Ok(stream_id);
        }

        let result = self
            .send_play_invite_and_wait_media(
                device_id,
                channel_id,
                rtp_server.port,
                &stream_id,
                Some(&ssrc),
                timeout_secs,
                &transport_mode,
            )
            .await;

        match result {
            Ok((_call_id, zlm_stream_id, resp)) => {
                // 此时 ZLM 已收到媒体，SDP 端口差异仅用于诊断。
                if let Some(device_port) =
                    resp.as_ref()
                        .and_then(|r| r.body.as_deref())
                        .and_then(|sdp| {
                            crate::sip::gb28181::sdp_builder::media_ready_sdp_port_mismatch(
                                Some(sdp),
                                rtp_server.port,
                            )
                        })
                {
                    tracing::info!(
                        %device_id, %channel_id, sdp_media_port = device_port,
                        zlm_rtp_port = rtp_server.port, reason = "media_already_ready",
                        "start_live_stream: 继续使用已就绪媒体"
                    );
                }
                Ok(zlm_stream_id)
            }
            Err(e) => {
                // 媒体没到位就把收流端口还回去，避免端口泄漏
                release_after_failed_start(zlm.as_ref(), &stream_id, rtp_server.port).await;
                Err(e)
            }
        }
    }

    /// Identity of an outbound playback dialog, created before any externally
    /// visible side effect so the recovery journal can be written first.
    pub async fn prepare_playback_invite(
        &self,
        device_id: &str,
        channel_id: &str,
    ) -> Result<PreparedPlaybackInvite> {
        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;
        let ssrc = self
            .ssrc_manager
            .try_lease(device_id, channel_id, "playback")
            .ok_or_else(|| anyhow::anyhow!("无法分配回放 SSRC"))?;
        Ok(PreparedPlaybackInvite {
            call_id: new_playback_call_id(device_id),
            local_tag: generate_tag(),
            device_addr,
            ssrc,
        })
    }

    /// Phase 3.2: 发送 Playback INVITE 并等 SIP 200 OK + ZLM 媒体到达
    ///
    /// 流程：
    /// 1. 注册 media waiter（call_id + zlm_stream_id + "rtp"）
    /// 2. 发送 SIP INVITE（用 Subject 第 4 段 SSRC 前缀 1 标识 Playback）
    /// 3. 等 SIP 200 OK
    /// 4. 等 ZLM on_stream_changed 触发 media_waiter resolve
    /// 5. 成功：返回 (call_id, zlm_stream_id)
    ///
    /// 失败/超时：清理 RTP server + media_waiter
    #[allow(clippy::too_many_arguments)]
    pub async fn send_playback_invite_and_wait(
        &self,
        prepared: PreparedPlaybackInvite,
        device_id: &str,
        channel_id: &str,
        start_time: &str,
        end_time: &str,
        zlm_stream_id: &str,
        media_port: u16,
        timeout_secs: u64,
    ) -> Result<(String, String)> {
        let PreparedPlaybackInvite {
            call_id,
            local_tag: from_tag,
            device_addr,
            ssrc: lease,
        } = prepared;

        let mut cleanup = OutboundInviteGuard {
            call_id: call_id.clone(),
            sessions: self.session_manager.clone(),
            invites: self.invite_session_manager.clone(),
            pending: self.pending_invites.clone(),
            media_waiter: Some(self.media_waiter_manager.clone()),
            socket: self.socket.clone(),
            config: self.config.clone(),
            armed: true,
        };
        // 1. 注册 media waiter（早于发包）
        let (_waiter_key, media_rx) =
            self.media_waiter_manager()
                .register(&call_id, zlm_stream_id, "rtp", timeout_secs);
        let (invite_tx, invite_rx) = oneshot::channel::<SipResponse>();
        self.pending_invites.insert(call_id.clone(), invite_tx);

        // 2. 发送 SIP INVITE（自定义 Subject 字段第 4 段 SSRC 前缀 1 表示 Playback）
        {
            let branch = generate_branch();
            let cseq = cseq_header(1, "INVITE").to_string();
            // 统一用 10 位 SSRC（前缀 1 = 回放）；此前这里是 11 位的
            // "1" + id9 + "0"，且算出来后并没有写进 SDP 的 y=
            // （y= 一直是硬编码的 0100000001）。
            let ssrc = lease.ssrc().to_string();
            // 本地 tag 已在 `prepare_playback_invite` 生成并写入恢复日志：
            // BYE 的 From 头必须与 INVITE 完全一致，重启后重建的对话也用它。

            let via = format!(
                "SIP/2.0/UDP {}:{};branch={};rport",
                self.config.ip, self.config.port, branch
            );
            let from = format!(
                "<sip:{}@{}:{}>;tag={}",
                self.config.device_id, self.config.ip, self.config.port, from_tag
            );
            let to = format!(
                "<sip:{}@{}:{}>",
                channel_id,
                device_addr.ip(),
                device_addr.port()
            );
            let contact = format!(
                "<sip:{}@{}:{}>",
                self.config.device_id, self.config.ip, self.config.port
            );
            let sdp = build_playback_sdp(
                &self.config.ip,
                media_port,
                start_time,
                end_time,
                Some(&ssrc),
            );
            let subject = build_device_invite_subject(channel_id, &ssrc, &self.config.device_id);

            let headers: Vec<(&str, &str)> = vec![
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                ("Contact", &contact),
                ("Max-Forwards", "70"),
                ("User-Agent", crate::sip::USER_AGENT),
                ("Subject", &subject),
                ("Content-Type", "application/sdp"),
            ];

            let uri = format!(
                "sip:{}@{}:{}",
                channel_id,
                device_addr.ip(),
                device_addr.port()
            );
            let message = Parser::generate_request("INVITE", &uri, &headers, Some(&sdp));
            // 保存 INVITE 上下文，handle_response 收到 200 OK 时发 ACK。
            // 设备收到 200 OK 后等不到 ACK 不会推流 —— GB28181 三次握手必须完整。
            // 这里直接用 SipServer 自己的 session_manager 字段。
            let cseq_num: u32 = 1;
            self.session_manager
                .create(&call_id, device_id, channel_id, "Playback")
                .await;
            self.session_manager
                .set_invite_context(&call_id, from.clone(), cseq_num, device_addr)
                .await;
            self.session_manager.set_invite_via(&call_id, &via).await;
            // 业务会话登记 + 立刻回填 ZLM 流标识（此处 stream_id 已知），
            // 供 BYE 时释放收流端口、以及无人观看自动关流判定使用。
            self.register_outbound_invite(
                &call_id,
                device_id,
                channel_id,
                crate::sip::gb28181::invite_session::StreamType::Playback,
                device_addr,
                &from_tag,
                cseq_num,
                media_port,
                Some(ssrc.as_str()),
                Some(lease),
            )
            .await;
            self.invite_session_manager
                .set_zlm_stream_by_call_id(&call_id, zlm_stream_id, "rtp")
                .await;
            self.invite_session_manager
                .set_original_request_uri(&call_id, &uri)
                .await;
            match self.send_request_to_with_route(device_addr, &message).await {
                Ok(route) => {
                    let transport = if route.over_tcp { "tcp" } else { "udp" };
                    self.invite_session_manager
                        .set_signaling_route(&call_id, transport, route.peer)
                        .await;
                }
                Err(error) => {
                    self.pending_invites.remove(&call_id);
                    self.media_waiter_manager().cancel_by_call_id(&call_id);
                    self.session_manager.remove(&call_id).await;
                    self.invite_session_manager.remove(&call_id).await;
                    cleanup.armed = false;
                    return Err(error);
                }
            }
            tracing::info!(
                "Sent PLAYBACK INVITE to device={} channel={} stream={} call_id={}",
                device_id,
                channel_id,
                zlm_stream_id,
                call_id
            );
        }

        // SIP 接受和媒体就绪是两个不同的确认，不能只等媒体 Hook。
        let invite_result =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), invite_rx).await {
                Ok(Ok(response)) if response.status_code() == 200 => Ok(()),
                Ok(Ok(response)) => Err(InviteRejected {
                    status: response.status_code(),
                    reason: response.reason,
                }
                .into()),
                Ok(Err(_)) => Err(anyhow::anyhow!("Playback INVITE response channel closed")),
                Err(_) => Err(anyhow::anyhow!("Playback INVITE timeout")),
            };
        if let Err(error) = invite_result {
            if let Some(ctx) = self.session_manager.get(&call_id).await {
                self.session_manager.remember_rejected(ctx).await;
            }
            self.pending_invites.remove(&call_id);
            self.media_waiter_manager().cancel_by_call_id(&call_id);
            self.session_manager.remove(&call_id).await;
            self.invite_session_manager.remove(&call_id).await;
            cleanup.armed = false;
            return Err(error);
        }

        // 对话已建立：把日志推进到 active 并保存重建所需的地址与路由。
        // 必须赶在等待媒体之前 —— 进程若在此后被终止，重启后的清理全靠这一行。
        self.journal_playback_dialog(&call_id, zlm_stream_id).await;

        // 3. 等 ZLM media waiter 触发（ZLM hook on_stream_changed 会 resolve）
        let result = match tokio::time::timeout(Duration::from_secs(timeout_secs), media_rx).await {
            Ok(Ok(MediaWaitResult::MediaReady {
                zlm_stream_id: zid,
                app: _,
            })) => {
                tracing::info!("Playback media ready: stream_id={}", zid);
                Ok((call_id.clone(), zid))
            }
            Ok(Ok(MediaWaitResult::Timeout | MediaWaitResult::SessionNotFound)) => {
                Err(anyhow::anyhow!("Playback media wait failed: not found"))
            }
            Ok(Ok(MediaWaitResult::DeviceRejected { status, reason })) => {
                Err(InviteRejected { status, reason }.into())
            }
            Ok(Err(_cancelled)) => Err(anyhow::anyhow!("Playback media wait channel cancelled")),
            Err(_elapsed) => Err(anyhow::anyhow!(
                "Playback media timeout – stream did not arrive in {}s",
                timeout_secs
            )),
        };
        if result.is_err() {
            self.media_waiter_manager().cancel_by_call_id(&call_id);
            match self.send_session_bye_by_call_id(&call_id).await {
                Ok(_) => {
                    self.session_manager.remove(&call_id).await;
                    self.invite_session_manager.remove(&call_id).await;
                }
                Err(error) => {
                    // BYE 没发出去，设备侧的对话还在。保留会话与恢复日志（标为待清理），
                    // 让恢复列表能按原 Call-ID 重试；删掉会话就再没有途径结束这个对话。
                    tracing::warn!(%call_id, "回放媒体失败后发送 BYE 失败，保留对话待重试: {error}");
                    self.journal_playback_dialog(&call_id, zlm_stream_id).await;
                    if let Err(error) = crate::db::playback_recovery::mark_cleanup_pending(
                        &self.pool,
                        zlm_stream_id,
                    )
                    .await
                    {
                        tracing::error!(%call_id, "标记回放待清理失败: {}", error);
                    }
                }
            }
        }
        cleanup.armed = false;
        result
    }

    /// 备好录像下载对话的标识：先于任何对外副作用生成，恢复日志里记的就是 INVITE 实际
    /// 用的值。与 [`Self::prepare_playback_invite`] 的区别是下载的 SSRC 是按本级编号算出
    /// 的常量，不占编号，也就没有要转交会话持有的租约。
    pub async fn prepare_download_invite(&self, device_id: &str) -> Result<PreparedDownloadInvite> {
        let device_addr = self
            .device_manager
            .get_address(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;
        Ok(PreparedDownloadInvite {
            call_id: format!(
                "download_{}_{}",
                device_id,
                chrono::Utc::now().timestamp_millis()
            ),
            local_tag: generate_tag(),
            device_addr,
            ssrc: build_download_ssrc(&self.config.device_id),
        })
    }

    /// 发送 GB28181 录像下载 INVITE（Subject 第 4 段 SSRC 前缀 2 表示 Download），等
    /// 设备 200 OK，再等 ZLM 媒体到达。
    ///
    /// SDP 里是 `s=Download`，其余（`t=` 时间段、`y=` 的下载 SSRC）与回放相同。
    ///
    /// 与 [`Self::send_playback_invite_and_wait`] 走同一条路：对话标识由
    /// [`Self::prepare_download_invite`] 事先备好，调用方据此先写恢复日志；收到 200 OK
    /// 时把日志推进到 `active` 并保存重建对话要用的路由 —— 必须赶在等媒体之前，进程
    /// 若在此后被终止，重启后的清理全靠这一行。媒体没到位就发 BYE；BYE 发不出去时保留
    /// 对话与日志行，让恢复循环按原 Call-ID 重试。
    ///
    /// `media_port` 必须是 ZLM 已分配好的收流端口。
    pub async fn send_download_invite(
        &self,
        prepared: PreparedDownloadInvite,
        device_id: &str,
        channel_id: &str,
        start_time: &str,
        end_time: &str,
        zlm_stream_id: &str,
        media_port: u16,
        timeout_secs: u64,
    ) -> Result<String> {
        let PreparedDownloadInvite {
            call_id,
            local_tag: from_tag,
            device_addr,
            ssrc,
        } = prepared;

        let mut cleanup = OutboundInviteGuard {
            call_id: call_id.clone(),
            sessions: self.session_manager.clone(),
            invites: self.invite_session_manager.clone(),
            pending: self.pending_invites.clone(),
            media_waiter: Some(self.media_waiter_manager.clone()),
            socket: self.socket.clone(),
            config: self.config.clone(),
            armed: true,
        };
        self.media_waiter_manager()
            .forget_early_ready(zlm_stream_id);
        let (_waiter_key, media_rx) =
            self.media_waiter_manager()
                .register(&call_id, zlm_stream_id, "rtp", timeout_secs);
        let (invite_tx, invite_rx) = oneshot::channel::<SipResponse>();
        self.pending_invites.insert(call_id.clone(), invite_tx);
        {
            let branch = generate_branch();
            let cseq = cseq_header(1, "INVITE").to_string();
            let via = format!(
                "SIP/2.0/UDP {}:{};branch={};rport",
                self.config.ip, self.config.port, branch
            );
            // 本地 tag 由调用方写入恢复日志：BYE 的 From 头必须与 INVITE 一致，
            // 重启后重建的对话也用它。
            let from = format!(
                "<sip:{}@{}:{}>;tag={}",
                self.config.device_id, self.config.ip, self.config.port, from_tag
            );
            let to = format!(
                "<sip:{}@{}:{}>",
                channel_id,
                device_addr.ip(),
                device_addr.port()
            );
            let contact = format!(
                "<sip:{}@{}:{}>",
                self.config.device_id, self.config.ip, self.config.port
            );
            let subject = build_download_subject(&self.config.device_id, channel_id);
            // SDP 的会话名是 `s=Download`（GB/T 28181-2016：回放才是 `s=Playback`）。
            // 此前这里用的是回放的 SDP，会话名写着 Playback，按 `s=` 分流的设备会把
            // 下载当回放处理；与 Subject、`y=` 里的下载 SSRC 也不一致。
            let sdp = crate::sip::gb28181::sdp_builder::download_sdp(
                &self.config.ip,
                media_port,
                &ssrc,
                start_time,
                end_time,
            );
            let headers: Vec<(&str, &str)> = vec![
                ("Via", &via),
                ("From", &from),
                ("To", &to),
                ("Call-ID", &call_id),
                ("CSeq", &cseq),
                ("Contact", &contact),
                ("Max-Forwards", "70"),
                ("User-Agent", crate::sip::USER_AGENT),
                ("Subject", &subject),
                ("Content-Type", "application/sdp"),
            ];
            let uri = format!(
                "sip:{}@{}:{}",
                channel_id,
                device_addr.ip(),
                device_addr.port()
            );
            let message = Parser::generate_request("INVITE", &uri, &headers, Some(&sdp));

            // ACK 上下文 + 业务会话登记。没有这一段，`handle_response` 收到 200 OK 后
            // 查不到上下文而不发 ACK，设备不会推送录像文件。
            let cseq_num: u32 = 1;
            self.session_manager
                .create(&call_id, device_id, channel_id, "Download")
                .await;
            self.session_manager
                .set_invite_context(&call_id, from.clone(), cseq_num, device_addr)
                .await;
            self.session_manager.set_invite_via(&call_id, &via).await;
            self.register_outbound_invite(
                &call_id,
                device_id,
                channel_id,
                crate::sip::gb28181::invite_session::StreamType::Download,
                device_addr,
                &from_tag,
                cseq_num,
                media_port,
                Some(ssrc.as_str()),
                None,
            )
            .await;
            self.invite_session_manager
                .set_zlm_stream_by_call_id(&call_id, zlm_stream_id, "rtp")
                .await;
            self.invite_session_manager
                .set_original_request_uri(&call_id, &uri)
                .await;
            match self.send_request_to_with_route(device_addr, &message).await {
                Ok(route) => {
                    let transport = if route.over_tcp { "tcp" } else { "udp" };
                    self.invite_session_manager
                        .set_signaling_route(&call_id, transport, route.peer)
                        .await;
                }
                Err(error) => {
                    self.pending_invites.remove(&call_id);
                    self.media_waiter_manager().cancel_by_call_id(&call_id);
                    self.session_manager.remove(&call_id).await;
                    self.invite_session_manager.remove(&call_id).await;
                    cleanup.armed = false;
                    return Err(error);
                }
            }
            tracing::info!(
                "Sent DOWNLOAD INVITE to device {} channel {} [{}-{}] ssrc={}",
                device_id,
                channel_id,
                start_time,
                end_time,
                ssrc
            );
        }

        let invite_result =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), invite_rx).await {
                Ok(Ok(response)) if response.status_code() == 200 => Ok(()),
                Ok(Ok(response)) => Err(InviteRejected {
                    status: response.status_code(),
                    reason: response.reason,
                }
                .into()),
                Ok(Err(_)) => Err(anyhow::anyhow!("Download INVITE response channel closed")),
                Err(_) => Err(anyhow::anyhow!("Download INVITE timeout")),
            };
        if let Err(error) = invite_result {
            if let Some(ctx) = self.session_manager.get(&call_id).await {
                self.session_manager.remember_rejected(ctx).await;
            }
            self.pending_invites.remove(&call_id);
            self.media_waiter_manager().cancel_by_call_id(&call_id);
            self.session_manager.remove(&call_id).await;
            self.invite_session_manager.remove(&call_id).await;
            cleanup.armed = false;
            return Err(error);
        }

        // 对话已建立：把日志推进到 active 并保存重建所需的地址与路由。
        self.journal_playback_dialog(&call_id, zlm_stream_id).await;

        let media_result =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), media_rx).await {
                Ok(Ok(MediaWaitResult::MediaReady { .. })) => Ok(()),
                Ok(Ok(MediaWaitResult::DeviceRejected { status, reason })) => {
                    Err(InviteRejected { status, reason }.into())
                }
                Ok(Ok(MediaWaitResult::Timeout | MediaWaitResult::SessionNotFound)) => {
                    Err(anyhow::anyhow!("Download media wait failed: not found"))
                }
                Ok(Err(_)) => Err(anyhow::anyhow!("Download media wait channel closed")),
                Err(_) => Err(anyhow::anyhow!(
                    "Download media timeout after {}s",
                    timeout_secs
                )),
            };
        if let Err(error) = media_result {
            self.media_waiter_manager().cancel_by_call_id(&call_id);
            match self.send_session_bye_by_call_id(&call_id).await {
                Ok(_) => {
                    self.session_manager.remove(&call_id).await;
                    self.invite_session_manager.remove(&call_id).await;
                }
                Err(bye_error) => {
                    // BYE 没发出去，设备侧的对话还在。保留会话与恢复日志（标为待清理），
                    // 让恢复列表能按原 Call-ID 重试。
                    tracing::warn!(%call_id, "下载媒体失败后发送 BYE 失败，保留对话待重试: {bye_error}");
                    self.journal_playback_dialog(&call_id, zlm_stream_id).await;
                    if let Err(error) = crate::db::playback_recovery::mark_cleanup_pending(
                        &self.pool,
                        zlm_stream_id,
                    )
                    .await
                    {
                        tracing::error!(%call_id, "标记下载待清理失败: {}", error);
                    }
                }
            }
            cleanup.armed = false;
            return Err(error);
        }
        cleanup.armed = false;

        Ok(call_id)
    }

    pub async fn send_platform_invite(
        &self,
        platform_gb_id: &str,
        channel_id: &str,
        sdp_port: u16,
        stream_id: &str,
    ) -> Result<()> {
        self.send_platform_invite_with_timeout(
            platform_gb_id,
            channel_id,
            sdp_port,
            stream_id,
            Duration::from_secs(15),
        )
        .await
    }

    async fn send_platform_invite_with_timeout(
        &self,
        platform_gb_id: &str,
        channel_id: &str,
        sdp_port: u16,
        stream_id: &str,
        timeout: Duration,
    ) -> Result<()> {
        let platform = crate::db::platform::get_by_server_gb_id(&self.pool, platform_gb_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Platform {} not found", platform_gb_id))?;

        let server_ip = platform
            .server_ip
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Platform IP not set"))?;
        let server_port = platform.server_port.unwrap_or(5060) as u16;

        let call_id = format!("plat_{}_{}", platform_gb_id, uuid::Uuid::new_v4().simple());
        let branch = generate_branch();
        let cseq = cseq_header(1, "INVITE");
        let from_tag = generate_tag();

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id, self.config.ip, self.config.port, from_tag
        );
        let to = format!("<sip:{}@{}:{}>", channel_id, server_ip, server_port);
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );

        // 这是向级联上级平台发起的**实时**取流请求：s=Play、t=0 0。
        // 此前复用了 build_playback_sdp，生成的是 `s=Playback`，
        // 上级平台会按回放处理，语义不符。
        // SSRC 也改为按会话分配：所有通道共用常量 0100000001 时，
        // 媒体面无法区分同时拉取的多路流。
        let addr: std::net::SocketAddr = format!("{}:{}", server_ip, server_port).parse()?;
        let lease = self
            .ssrc_manager
            .try_lease(platform_gb_id, channel_id, "play")
            .ok_or_else(|| anyhow::anyhow!("无法分配 SSRC：编号已用尽或域标识无效"))?;
        let ssrc = lease.ssrc().to_string();
        let sdp = build_invite_sdp(&self.config.ip, sdp_port, "Play", Some(&ssrc));

        // 平台侧：
        // `<本级来源编码>:<SSRC>,<目标通道编码>:0`
        // （即 `sourceId:ssrc,channelId:0`）
        let subject = build_platform_invite_subject(&self.config.device_id, &ssrc, channel_id);

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("User-Agent", crate::sip::USER_AGENT),
            ("Subject", &subject),
            ("Content-Type", "application/sdp"),
        ];

        let uri = format!("sip:{}@{}:{}", channel_id, server_ip, server_port);
        let message = Parser::generate_request("INVITE", &uri, &headers, Some(&sdp));

        let mut cleanup = OutboundInviteGuard {
            call_id: call_id.clone(),
            sessions: self.session_manager.clone(),
            invites: self.invite_session_manager.clone(),
            pending: self.pending_invites.clone(),
            media_waiter: None,
            socket: self.socket.clone(),
            config: self.config.clone(),
            armed: true,
        };
        self.session_manager
            .create(&call_id, platform_gb_id, channel_id, "Play")
            .await;
        self.session_manager
            .set_invite_context(&call_id, from.clone(), 1, addr)
            .await;
        self.session_manager.set_invite_via(&call_id, &via).await;
        self.register_outbound_invite(
            &call_id,
            platform_gb_id,
            channel_id,
            StreamType::Play,
            addr,
            &from_tag,
            1,
            sdp_port,
            Some(&ssrc),
            Some(lease),
        )
        .await;
        self.invite_session_manager
            .set_zlm_stream_by_call_id(&call_id, stream_id, "rtp")
            .await;
        let (tx, rx) = oneshot::channel();
        self.pending_invites.insert(call_id.clone(), tx);
        let result = match self.send_request_to(addr, &message).await {
            Err(error) => Err(error),
            Ok(_) => match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(response)) if response.status_code() == 200 => Ok(()),
                Ok(Ok(response)) => Err(InviteRejected {
                    status: response.status_code(),
                    reason: response.reason,
                }
                .into()),
                Ok(Err(_)) => Err(anyhow::anyhow!("级联 INVITE 应答通道关闭")),
                Err(_) => Err(anyhow::anyhow!("级联 INVITE 应答超时")),
            },
        };
        if let Err(error) = result {
            if let Some(ctx) = self.session_manager.get(&call_id).await {
                self.session_manager.remember_rejected(ctx).await;
            }
            self.pending_invites.remove(&call_id);
            self.session_manager.remove(&call_id).await;
            self.invite_session_manager.remove(&call_id).await;
            cleanup.armed = false;
            return Err(error);
        }
        cleanup.armed = false;
        tracing::info!(
            "Platform accepted INVITE for channel {} to platform {} at {}",
            channel_id,
            platform_gb_id,
            addr
        );

        Ok(())
    }

    /// Phase 5.3: 上级平台 INVITE → 预登记 SendRtp 会话
    ///
    /// 流程（与设计文档 §7 Phase 5 Task 5.3 对应）：
    /// 1. 解析上级 SDP → 提取 (upstream_host, upstream_port, upstream_ssrc)
    /// 2. 调 `send_rtp_manager.handle_upstream_invite` 预登记 session
    ///    （stream_key 格式：`cascade_{platform_id}_{channel_id}`）
    /// 3. 返回 cascade_call_id 给调用方（handle_invite 后续可观察该 session 状态）
    ///
    /// 调用方责任：解析 + 调 SIP 信令；本方法只负责预登记。
    /// 实际 ZLM startSendRtp 由后续设备 INVITE 200 OK 触发的
    /// `send_rtp_manager.get_by_channel(channel_id)` 循环完成（sip/server.rs:1490）。
    ///
    /// # Arguments
    /// * `platform_id` - 上级平台 GB ID（已通过 `db_platform::get_by_device_gb_id` 验证为已注册平台）
    /// * `channel_id` - 共享通道 ID
    /// * `sdp` - 上级 INVITE 请求的 SDP body
    ///
    /// # Returns
    /// 预登记成功的 `cascade_call_id`
    pub fn register_cascade_invite(
        &self,
        platform_id: &str,
        channel_id: &str,
        sdp: &str,
    ) -> Result<String> {
        let (upstream_host, upstream_port, upstream_ssrc) = parse_cascade_invite_sdp(sdp)
            .map_err(|e| anyhow::anyhow!("Parse upstream SDP failed: {}", e))?;

        let cascade_call_id = format!("cascade_{}_{}", platform_id, channel_id);
        self.send_rtp_manager.handle_upstream_invite(
            cascade_call_id.clone(),
            platform_id.to_string(),
            channel_id.to_string(),
            upstream_host,
            upstream_port,
            upstream_ssrc,
        );

        tracing::info!(
            "5.3 register_cascade_invite: platform={} channel={} cascade_call_id={} upstream={}:{}",
            platform_id,
            channel_id,
            cascade_call_id,
            self.config.ip,
            upstream_port
        );
        Ok(cascade_call_id)
    }

    pub async fn send_platform_message(
        &self,
        platform_gb_id: &str,
        cmd_type: &str,
        sn: i64,
        device_id: &str,
        content: Option<&str>,
    ) -> Result<()> {
        let body = if let Some(c) = content {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<{}>
<CmdType>{}</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
{}</{}>"#,
                cmd_type, cmd_type, sn, device_id, c, cmd_type
            )
        } else {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<{}>
<CmdType>{}</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</{}>"#,
                cmd_type, cmd_type, sn, device_id, cmd_type
            )
        };

        self.send_platform_xml(platform_gb_id, cmd_type, &body)
            .await
    }

    async fn send_platform_xml(
        &self,
        platform_gb_id: &str,
        cmd_type: &str,
        body: &str,
    ) -> Result<()> {
        let platform = crate::db::platform::get_by_server_gb_id(&self.pool, platform_gb_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Platform {} not found", platform_gb_id))?;

        let server_ip = platform
            .server_ip
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Platform IP not set"))?;
        let server_port = platform.server_port.unwrap_or(5060) as u16;

        let call_id = format!(
            "plat_msg_{}_{}",
            platform_gb_id,
            uuid::Uuid::new_v4().simple()
        );
        let branch = generate_branch();
        let cseq = cseq_header(1, "MESSAGE").to_string();

        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            self.config.ip, self.config.port, branch
        );
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            self.config.device_id,
            self.config.ip,
            self.config.port,
            generate_tag()
        );
        let to = format!("<sip:{}@{}:{}>", platform_gb_id, server_ip, server_port);
        let contact = format!(
            "<sip:{}@{}:{}>",
            self.config.device_id, self.config.ip, self.config.port
        );

        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("Content-Type", "Application/MANSCDP+xml"),
        ];

        let addr: std::net::SocketAddr = format!("{}:{}", server_ip, server_port).parse()?;
        let uri = format!("sip:{}@{}:{}", platform_gb_id, server_ip, server_port);
        let message = Parser::generate_request("MESSAGE", &uri, &headers, Some(body));

        self.send_request_to(addr, &message).await?;
        tracing::info!(
            "Sent {} to platform {} at {}",
            cmd_type,
            platform_gb_id,
            addr
        );

        Ok(())
    }

    /// Phase 5.5a: 转发 MobilePosition 上行到所有 Active 级联平台
    ///
    /// 触发位置：`handle_message` 收到设备的 MobilePosition Notify 后
    /// 调用本方法自动广播。
    ///
    /// XML 格式（级联上级普遍按此形状解析）：
    /// ```xml
    /// <?xml version="1.0" encoding="UTF-8"?>
    /// <Notify>
    /// <CmdType>MobilePosition</CmdType>
    /// <SN>...</SN>
    /// <DeviceID>...</DeviceID>
    /// <Time>...</Time>
    /// <Latitude>...</Latitude>
    /// <Longitude>...</Longitude>
    /// <Speed>...</Speed>
    /// <Direction>...</Direction>
    /// </Notify>
    /// ```
    ///
    /// # Arguments
    /// * `device_id` - 设备/通道 GB ID
    /// * `latitude` / `longitude` / `speed` / `direction` / `time` - 位置信息
    ///
    /// # Returns
    /// 成功转发的平台数量（包含失败不中断，0 = 无活跃平台或全部失败）
    pub async fn forward_mobile_position_to_all(
        &self,
        device_id: &str,
        latitude: f64,
        longitude: f64,
        speed: Option<f64>,
        direction: Option<i32>,
        time: &str,
    ) -> Result<usize, String> {
        let platforms = match crate::db::platform::get_all_online_platforms(&self.pool).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    "forward_mobile_position: get_all_online_platforms failed: {}",
                    e
                );
                return Ok(0);
            }
        };
        if platforms.is_empty() {
            return Ok(0);
        }

        let sn = chrono::Utc::now().timestamp();
        let body = format!(
            r#"<Notify>
<CmdType>MobilePosition</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
<Time>{}</Time>
<Latitude>{}</Latitude>
<Longitude>{}</Longitude>
<Speed>{}</Speed>
<Direction>{}</Direction>
</Notify>"#,
            sn,
            device_id,
            time,
            latitude,
            longitude,
            speed.unwrap_or(0.0),
            direction.unwrap_or(0),
        );

        let mut sent = 0;
        for platform in platforms {
            let server_gb_id = match platform.server_gb_id.clone() {
                Some(id) => id,
                None => continue,
            };
            match self
                .send_platform_message(&server_gb_id, "MobilePosition", sn, device_id, Some(&body))
                .await
            {
                Ok(_) => sent += 1,
                Err(e) => {
                    tracing::warn!("forward_mobile_position to {} failed: {}", server_gb_id, e)
                }
            }
        }
        Ok(sent)
    }

    /// Phase 5.5b: 转发 Alarm 上行到所有 Active 级联平台
    ///
    /// 触发位置：`handle_message` 收到设备的 Alarm Notify 后调用。
    ///
    /// XML 格式（级联上级普遍按此形状解析）：
    /// ```xml
    /// <?xml version="1.0" encoding="UTF-8"?>
    /// <Notify>
    /// <CmdType>Alarm</CmdType>
    /// <SN>...</SN>
    /// <DeviceID>...</DeviceID>
    /// <AlarmPriority>...</AlarmPriority>
    /// <AlarmMethod>...</AlarmMethod>
    /// <AlarmTime>...</AlarmTime>
    /// <AlarmDescription>...</AlarmDescription>
    /// </Notify>
    /// ```
    pub async fn forward_alarm_to_all(
        &self,
        device_id: &str,
        alarm_priority: &str,
        alarm_method: i32,
        alarm_time: &str,
        alarm_description: Option<&str>,
    ) -> Result<usize, String> {
        let platforms = match crate::db::platform::get_all_online_platforms(&self.pool).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("forward_alarm: get_all_online_platforms failed: {}", e);
                return Ok(0);
            }
        };
        if platforms.is_empty() {
            return Ok(0);
        }

        let sn = chrono::Utc::now().timestamp();
        let desc = alarm_description.unwrap_or("");
        let body = format!(
            r#"<Notify>
<CmdType>Alarm</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
<AlarmPriority>{}</AlarmPriority>
<AlarmMethod>{}</AlarmMethod>
<AlarmTime>{}</AlarmTime>
<AlarmDescription>{}</AlarmDescription>
</Notify>"#,
            sn, device_id, alarm_priority, alarm_method, alarm_time, desc,
        );

        let mut sent = 0;
        for platform in platforms {
            let server_gb_id = match platform.server_gb_id.clone() {
                Some(id) => id,
                None => continue,
            };
            match self
                .send_platform_message(&server_gb_id, "Alarm", sn, device_id, Some(&body))
                .await
            {
                Ok(_) => sent += 1,
                Err(e) => tracing::warn!("forward_alarm to {} failed: {}", server_gb_id, e),
            }
        }
        Ok(sent)
    }

    pub async fn send_platform_catalog(&self, platform_gb_id: &str) -> Result<()> {
        let sn = chrono::Utc::now().timestamp();

        let Some(platform) = db_platform::get_by_server_gb_id(&self.pool, platform_gb_id).await?
        else {
            anyhow::bail!("上级平台不存在: {platform_gb_id}");
        };
        let channels = load_upstream_catalog(&self.pool, platform.id).await?;

        let pages = upstream_catalog_pages(&channels, |page| {
            build_upstream_catalog_notify(sn, &self.config.device_id, channels.len(), page)
        })?;
        for body in pages {
            self.send_platform_xml(platform_gb_id, "Catalog", &body)
                .await?;
        }
        Ok(())
    }

    fn extract_tag_from_header(header: &str) -> Option<String> {
        for part in header.split(';') {
            let part = part.trim();
            if part.starts_with("tag=") {
                return Some(part.trim_start_matches("tag=").to_string());
            }
        }
        None
    } // ---------------------------------------------------------------------
      // B2: Upstream platform MESSAGE handlers (call pure helpers)
      // ---------------------------------------------------------------------
    /// 上级平台 Catalog 查询 → 返回分配给该平台的通道
    async fn handle_catalog_for_platform(
        platform_id: i32,
        config: &SipConfig,
        upstream_id: &str,
        sn: &str,
        pool: &Pool,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        let channels = load_upstream_catalog(pool, platform_id).await?;
        let response_body = build_upstream_catalog_response(sn, &config.device_id, &channels);
        let headers = [
            ("Via", via),
            ("From", from),
            ("To", to),
            ("Call-ID", call_id),
            ("CSeq", cseq),
            ("Content-Type", "Application/MANSCDP+xml"),
        ];
        if response_body.len() <= UPSTREAM_CATALOG_UDP_BODY_LIMIT
            || matches!(Self::transport_from_via(via), Some("TCP" | "TLS"))
        {
            let response = Parser::generate_response(200, "OK", &headers, Some(&response_body));
            return Self::send_response(socket, addr, &response).await;
        }

        let pages = upstream_catalog_pages(&channels, |page| {
            build_upstream_catalog_response_page(sn, &config.device_id, channels.len(), page)
        })?;
        let response = Parser::generate_response(200, "OK", &headers[..5], None);
        Self::send_response(socket, addr, &response).await?;
        let uri = format!("sip:{upstream_id}@{addr}");
        let local_from = format!(
            "<sip:{}@{}:{}>;tag={}",
            config.device_id,
            config.ip,
            config.port,
            generate_tag()
        );
        let remote_to = format!("<{uri}>");
        for body in pages {
            let via = format!(
                "SIP/2.0/UDP {}:{};branch={};rport",
                config.ip,
                config.port,
                generate_branch()
            );
            let call = uuid::Uuid::new_v4().to_string();
            let request = Parser::generate_request(
                "MESSAGE",
                &uri,
                &[
                    ("Via", &via),
                    ("From", &local_from),
                    ("To", &remote_to),
                    ("Call-ID", &call),
                    ("CSeq", "1 MESSAGE"),
                    ("Max-Forwards", "70"),
                    ("Content-Type", "Application/MANSCDP+xml"),
                ],
                Some(&body),
            );
            socket.send_to(request.as_bytes(), addr).await?;
        }
        Ok(())
    }

    /// 上级平台 DeviceInfo 查询 → 返回本级服务器信息
    async fn handle_device_info_for_platform(
        local_device_id: &str,
        sn: &str,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        tracing::info!(
            "Upstream DeviceInfo query → responding with local server info for {}",
            local_device_id
        );
        let response_body = build_upstream_device_info_response(sn, local_device_id);
        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    /// 上级平台 DeviceStatus 查询 → 返回本级服务器状态
    async fn handle_device_status_for_platform(
        local_device_id: &str,
        sn: &str,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
    ) -> Result<()> {
        tracing::info!(
            "Upstream DeviceStatus query → responding with local server status for {}",
            local_device_id
        );
        let now = Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
        let response_body = build_upstream_device_status_response(sn, local_device_id, &now);
        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    /// Phase 5.2: 上级平台 RecordInfo 查询 → 返回本级 ZLM MP4 录像列表
    ///
    /// 流程：
    /// 1. 解析 SIP MESSAGE body 拿到 (channel_id, start_time, end_time, sn)
    /// 2. 复用 `handle_record_info` 的 ZLM MP4 查询路径（兜底）
    /// 3. 拼装上游 RecordInfo Response XML 并回送
    ///
    /// 设计选择：当前实现用 ZLM MP4 兜底而非设备 SIP RecordInfo 多包等待，
    /// 原因：设备侧 RecordInfo 多包响应需要 SipServer 上下文（`send_record_info_query_and_wait`），
    /// Phase 5.2 优先把上游响应骨架接通，Phase 5.2-followup 可把 `send_record_info_query_and_wait`
    /// 抽成 free function 后再切换为真等待。
    #[allow(clippy::too_many_arguments)]
    async fn handle_record_info_for_platform(
        body: &str,
        local_device_id: &str,
        sn: &str,
        addr: SocketAddr,
        from: &str,
        to: &str,
        via: &str,
        call_id: &str,
        cseq: &str,
        socket: &Arc<UdpSocket>,
        zlm_client: &Option<Arc<ZlmClient>>,
    ) -> Result<()> {
        let _ = local_device_id;
        tracing::info!("Upstream RecordInfo query from upstream → responding with ZLM MP4 list");

        // 解析查询参数
        let fields = XmlParser::parse_fields(body);
        let channel_id = fields.get("DeviceID").cloned().unwrap_or_default();
        let start_time = fields.get("StartTime").cloned();
        let end_time = fields.get("EndTime").cloned();
        let secrecy = fields
            .get("Secrecy")
            .cloned()
            .unwrap_or_else(|| "0".to_string());
        let _type = fields
            .get("Type")
            .cloned()
            .unwrap_or_else(|| "all".to_string());

        // 查询 ZLM MP4（与 handle_record_info 一致）
        let mut record_items: Vec<RecordInfoItem> = Vec::new();
        if let Some(zlm) = zlm_client {
            let app = "rtp";
            let stream1 = format!("{}${}", local_device_id, channel_id);
            let stream2 = channel_id.clone();
            let zlm_start = start_time
                .as_ref()
                .map(|s| s.replace(' ', "T").replace(':', "-"));
            let zlm_end = end_time
                .as_ref()
                .map(|s| s.replace(' ', "T").replace(':', "-"));

            let files = if let Ok(list) = zlm
                .get_mp4_record_file(
                    app,
                    &stream1,
                    None,
                    zlm_start.as_deref(),
                    zlm_end.as_deref(),
                )
                .await
            {
                list
            } else if let Ok(list) = zlm
                .get_mp4_record_file(
                    app,
                    &stream2,
                    None,
                    zlm_start.as_deref(),
                    zlm_end.as_deref(),
                )
                .await
            {
                list
            } else {
                Vec::new()
            };

            for file in files {
                let start = file.create_time.clone();
                let duration = file.duration.unwrap_or(0.0) as i64;
                let end = if duration > 0 {
                    format!("{}+{}s", start, duration)
                } else {
                    start.clone()
                };
                record_items.push(RecordInfoItem {
                    device_id: Some(channel_id.clone()),
                    name: Some(file.name.clone()),
                    file_path: Some(file.path.clone()),
                    address: Some(file.path.clone()),
                    start_time: Some(start),
                    end_time: Some(end),
                    secrecy: Some(secrecy.clone()),
                    kind: Some(_type.clone()),
                });
            }
        }

        let response_body = build_upstream_record_info_response(sn, &channel_id, &record_items);
        let response = Parser::generate_response(
            200,
            "OK",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Content-Type", "Application/MANSCDP+xml"),
            ],
            Some(&response_body),
        );
        Self::send_response(socket, addr, &response).await?;
        Ok(())
    }

    fn get_received_from_via(via: &str) -> Option<String> {
        for part in via.split(';') {
            if part.trim().starts_with("received=") {
                return Some(part.trim_start_matches("received=").to_string());
            }
        }
        None
    }
}

fn generate_nonce() -> String {
    let mut rng = rand::thread_rng();
    (0..32)
        .map(|_| format!("{:02x}", rng.gen::<u8>()))
        .collect()
}

/// 一次"上级平台点播本级"的待处理请求。
///
/// `handle_invite` 是**静态方法**（拿不到 `&self`），而"按需拉起设备流"
/// 必须走 `SipServer::start_live_stream`（需要 device_manager /
/// session_manager / media_waiter 等成员）。用这个队列把两边解耦：
/// 静态信令路径只做"解析 + 预登记 SendRtp 会话 + 应答 200 OK + 入队"，
/// `SipServer` 的后台任务负责真正拉起设备流并 `startSendRtp`。
///
/// 此前 `register_cascade_invite()` 只有测试调用、运行时没有任何调用点，
/// 也没有"判定来电方是已注册上级平台"的分支 —— 上级点播本级只会拿到 200 OK，
/// **永远收不到流**。
#[derive(Debug, Clone)]
pub struct CascadePullRequest {
    pub platform_id: String,
    pub channel_id: String,
    pub device_id: String,
    pub upstream_host: String,
    pub upstream_port: u16,
    pub upstream_ssrc: String,
    /// 应答 SDP 里通告给上级的本端发送端口（`startSendRtp` 的 src_port）
    pub local_send_port: u16,
    pub created_at: std::time::Instant,
}

/// 待处理的级联拉流请求（进程级队列，见 `CascadePullRequest`）。
static CASCADE_PULL_QUEUE: std::sync::OnceLock<tokio::sync::Mutex<Vec<CascadePullRequest>>> =
    std::sync::OnceLock::new();

pub fn cascade_pull_queue() -> &'static tokio::sync::Mutex<Vec<CascadePullRequest>> {
    CASCADE_PULL_QUEUE.get_or_init(|| tokio::sync::Mutex::new(Vec::new()))
}

/// 构造 `CSeq` 头的值：**序号在前、方法在后**。
///
/// RFC 3261 §20.16 的 `CSeq` 文法就是 `<digits> <method>`
/// （例如 `CSeq: 2 BYE`）。此前有 6 处写成 `cseq_header(2, "BYE")` / `cseq_header(1, "INVITE")`，
/// 生成出 `CSeq: BYE 2` 这种**非法**头：宽松的设备/解析器会取不到序号
/// （于是把 BYE 当成 CSeq 不大于 INVITE 的乱序请求，回 481），
/// 严格实现则直接按语法错误丢弃。方法顺序必须用类型化的方式固定下来，
/// 不允许调用方自己拼字符串。
fn cseq_header(num: u32, method: &str) -> String {
    format!("{} {}", num, method)
}

fn generate_tag() -> String {
    let mut rng = rand::thread_rng();
    (0..8).map(|_| format!("{:02x}", rng.gen::<u8>())).collect()
}

fn generate_branch() -> String {
    let mut rng = rand::thread_rng();
    format!("z9hG4bK{:08x}", rng.gen::<u32>())
}

/// Phase 5.3: 解析级联上级的 INVITE SDP，提取媒体端点
///
/// 输入：标准的 GB28181 INVITE SDP body（RFC 4566）
/// 输出：`(upstream_host, upstream_port, upstream_ssrc)` 三元组
///
/// 解析规则（逐行解析，容忍字段顺序差异）：
/// - `c=IN IP4 <ip>` 取 connection address
/// - `m=video <port> RTP/AVP ...` 取首个 m=video 行的端口
/// - `y=<ssrc>` 取 10 位 SSRC（GB28181 规定）
///
/// 失败模式：
/// - 缺 c= 或 m=video → 返回 "SDP missing c= or m=video"
/// - 端口非法 → 返回 "bad port: ..."
/// - 缺 y= → ssrc 默认 0000000000
pub fn parse_cascade_invite_sdp(sdp: &str) -> Result<(String, u16, String), String> {
    let mut media_ip = String::new();
    let mut media_port: u16 = 0;
    let mut ssrc = String::new();

    for line in sdp.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("c=IN IP4 ") {
            media_ip = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if line.starts_with("m=video ") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                media_port = parts[1].parse().map_err(|e| format!("bad port: {}", e))?;
            }
        } else if let Some(rest) = line.strip_prefix("y=") {
            ssrc = rest.chars().take(10).collect();
        }
    }

    if media_port == 0 {
        return Err("SDP missing m=video with valid port".to_string());
    }
    if media_ip.is_empty() {
        return Err("SDP missing c=IN IP4".to_string());
    }
    if ssrc.is_empty() {
        ssrc = "0000000000".to_string();
    }
    Ok((media_ip, media_port, ssrc))
}

async fn dbg_upsert_device(
    pool: &Pool,
    device_id: &str,
    name: &str,
    manufacturer: Option<&str>,
    model: Option<&str>,
    firmware: Option<&str>,
    transport: Option<&str>,
    stream_mode: Option<&str>,
    ip: Option<&str>,
    port: Option<i32>,
    online: bool,
    media_server_id: String,
) -> Result<()> {
    let now = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    db_device::upsert_device(
        pool,
        device_id,
        Some(name),
        manufacturer,
        model,
        firmware,
        transport,
        stream_mode,
        ip,
        port,
        online,
        Some(media_server_id.as_str()),
        &now,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{}", e))?;
    Ok(())
}

/// 通道信息应答不得覆盖所属设备的资料；缺少目标编号时保留旧设备兼容行为。
fn device_info_targets_source(source: &str, body: &str) -> bool {
    crate::sip::gb28181::xml_parser::XmlParser::get_device_id(body)
        .map_or(true, |target| target == source)
}

fn build_catalog_query_body(
    device_id: &str,
    sn: u32,
    start: Option<&str>,
    end: Option<&str>,
) -> String {
    let mut body = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Query><CmdType>Catalog</CmdType><SN>{sn}</SN><DeviceID>{}</DeviceID>", quick_xml::escape::escape(device_id));
    if let Some(value) = start {
        body.push_str(&format!(
            "<StartTime>{}</StartTime>",
            quick_xml::escape::escape(value)
        ));
    }
    if let Some(value) = end {
        body.push_str(&format!(
            "<EndTime>{}</EndTime>",
            quick_xml::escape::escape(value)
        ));
    }
    body.push_str("</Query>");
    body
}

/// 从 DeviceInfo 应答 XML 里取 `<DeviceName>/<Manufacturer>/<Model>/<Firmware>`
/// 写回 `gb_device`，让设备列表在设备下次应答时自动补全。
///
/// 仅在 handle_message 收到**应答**(`<Response>` 节点)时调用；查询方向由
/// `handle_device_info` 负责生成应答体，无需落库。空值/缺字段一律 NULLIF 成
/// NULL → COALESCE 保持原值，绝不把"设备没填的字段"写成空串。
async fn persist_device_info_response(pool: &Pool, device_id: &str, body: &str) -> Result<()> {
    use crate::sip::gb28181::xml_parser::XmlParser;

    let name = XmlParser::find_first_element(body, "DeviceName");
    let manufacturer = XmlParser::find_first_element(body, "Manufacturer");
    let model = XmlParser::find_first_element(body, "Model");
    let firmware = XmlParser::find_first_element(body, "Firmware");

    if name.is_none() && manufacturer.is_none() && model.is_none() && firmware.is_none() {
        return Ok(());
    }

    let now = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    db_device::update_device_info_fields(
        pool,
        device_id,
        name.as_deref(),
        manufacturer.as_deref(),
        model.as_deref(),
        firmware.as_deref(),
        &now,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{}", e))?;

    tracing::info!(
        "DeviceInfo 应答落库 device={} name={:?} manufacturer={:?} model={:?} firmware={:?}",
        device_id,
        name,
        manufacturer,
        model,
        firmware
    );
    Ok(())
}

/// 设备 REGISTER 成功后异步下发一条 DeviceInfo Query，让厂家/型号/固件字段
/// 在注册完成后自动补全。设备未应答 / 网络丢包也不影响注册本身（fire-and-forget）。
///
/// 这里**没有**走 `SipServer::send_device_info_query` 那条路径，因为它需要
/// `&self` 来取 `transaction_manager`（用于 RFC 3261 §17 客户端事务重传）。
/// 注册路径上没有 transaction_manager 的 Arc 句柄，且 DeviceInfo 查询属于
/// "丢了再发下一次心跳" 的轻量操作，不做 UDP 重传是可接受的。
fn spawn_device_info_query_after_register(
    config: Arc<SipConfig>,
    device_manager: Arc<DeviceManager>,
    socket: Arc<UdpSocket>,
    device_id: String,
    sn: u32,
) {
    tokio::spawn(async move {
        let device_addr = match device_manager.get_address(&device_id).await {
            Some(a) => a,
            None => {
                tracing::debug!(
                    "注册后自动 DeviceInfo 查询：设备地址已不可用 device={}",
                    device_id
                );
                return;
            }
        };

        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>DeviceInfo</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Query>"#,
            sn, device_id
        );

        let call_id = format!(
            "msg_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        let branch = generate_branch();
        let cseq = cseq_header(1, "MESSAGE");
        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            config.ip, config.port, branch
        );
        let from_tag = generate_tag();
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            config.device_id, config.ip, config.port, from_tag
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port);
        let content_length = body.len().to_string();
        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("Content-Type", "Application/MANSCDP+xml"),
            ("Content-Length", &content_length),
        ];
        let uri = format!(
            "sip:{}@{}:{}",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message =
            Parser::generate_request_from_method(SipMethod::Message, &uri, &headers, Some(&body));

        let tcp_via = format!(
            "SIP/2.0/TCP {}:{};branch={};rport",
            config.ip, config.tcp_port, branch
        );
        let tcp_contact = format!(
            "<sip:{}@{}:{};transport=tcp>",
            config.device_id, config.ip, config.tcp_port
        );
        let tcp_headers: Vec<(&str, &str)> = headers
            .iter()
            .map(|&(name, value)| match name {
                "Via" => (name, tcp_via.as_str()),
                "Contact" => (name, tcp_contact.as_str()),
                _ => (name, value),
            })
            .collect();
        let tcp_message = Parser::generate_request_from_method(
            SipMethod::Message,
            &uri,
            &tcp_headers,
            Some(&body),
        );
        match crate::sip::transport::tcp::send_sip_out_with_variants(
            &socket,
            device_addr,
            &message,
            &tcp_message,
        )
        .await
        {
            Ok(_) => tracing::info!(
                "注册后自动 DeviceInfo 查询已下发 device={} sn={}",
                device_id,
                sn
            ),
            Err(e) => tracing::warn!(
                "注册后自动 DeviceInfo 查询下发失败 device={}: {}",
                device_id,
                e
            ),
        }
    });
}

fn spawn_catalog_query_after_register(
    config: Arc<SipConfig>,
    device_manager: Arc<DeviceManager>,
    socket: Arc<UdpSocket>,
    device_id: String,
    sn: u32,
    catalog_sync_manager: Arc<CatalogSyncManager>,
) {
    tokio::spawn(async move {
        let timeout_manager = catalog_sync_manager.clone();
        let timeout_device = device_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(9)).await;
            timeout_manager.finalize_partial_for_sn(&timeout_device, sn, 8);
        });
        let device_addr = match device_manager.get_address(&device_id).await {
            Some(a) => a,
            None => {
                tracing::debug!(
                    "注册后自动 Catalog 查询：设备地址已不可用 device={}",
                    device_id
                );
                catalog_sync_manager.fail_for_sn(
                    &device_id,
                    sn,
                    "注册后目录查询的设备地址不可用".to_string(),
                );
                return;
            }
        };

        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>Catalog</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Query>"#,
            sn, device_id
        );

        let call_id = format!(
            "msg_{}_{}",
            device_id,
            chrono::Utc::now().timestamp_millis()
        );
        let branch = generate_branch();
        if !catalog_sync_manager.bind_query_transaction(
            &device_id,
            sn,
            &call_id,
            &branch,
            device_addr,
        ) {
            return;
        }
        let cseq = cseq_header(1, "MESSAGE");
        let via = format!(
            "SIP/2.0/UDP {}:{};branch={};rport",
            config.ip, config.port, branch
        );
        let from_tag = generate_tag();
        let from = format!(
            "<sip:{}@{}:{}>;tag={}",
            config.device_id, config.ip, config.port, from_tag
        );
        let to = format!(
            "<sip:{}@{}:{}>",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let contact = format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port);
        let content_length = body.len().to_string();
        let headers: Vec<(&str, &str)> = vec![
            ("Via", &via),
            ("From", &from),
            ("To", &to),
            ("Call-ID", &call_id),
            ("CSeq", &cseq),
            ("Contact", &contact),
            ("Max-Forwards", "70"),
            ("Content-Type", "Application/MANSCDP+xml"),
            ("Content-Length", &content_length),
        ];
        let uri = format!(
            "sip:{}@{}:{}",
            device_id,
            device_addr.ip(),
            device_addr.port()
        );
        let message =
            Parser::generate_request_from_method(SipMethod::Message, &uri, &headers, Some(&body));

        let tcp_via = format!(
            "SIP/2.0/TCP {}:{};branch={};rport",
            config.ip, config.tcp_port, branch
        );
        let tcp_contact = format!(
            "<sip:{}@{}:{};transport=tcp>",
            config.device_id, config.ip, config.tcp_port
        );
        let tcp_headers: Vec<(&str, &str)> = headers
            .iter()
            .map(|&(name, value)| match name {
                "Via" => (name, tcp_via.as_str()),
                "Contact" => (name, tcp_contact.as_str()),
                _ => (name, value),
            })
            .collect();
        let tcp_message = Parser::generate_request_from_method(
            SipMethod::Message,
            &uri,
            &tcp_headers,
            Some(&body),
        );
        match crate::sip::transport::tcp::send_sip_out_with_route_hook(
            &socket,
            device_addr,
            &message,
            &tcp_message,
            |route| {
                if !catalog_sync_manager
                    .bind_query_transaction(&device_id, sn, &call_id, &branch, route.peer)
                {
                    anyhow::bail!("设备目录查询会话已结束");
                }
                Ok(())
            },
        )
        .await
        {
            Ok(_) => tracing::info!(
                "注册后自动 Catalog 查询已下发 device={} sn={}",
                device_id,
                sn
            ),
            Err(e) => {
                catalog_sync_manager.fail_for_sn(
                    &device_id,
                    sn,
                    "注册后目录查询发送失败".to_string(),
                );
                tracing::warn!(
                    "注册后自动 Catalog 查询下发失败 device={}: {}",
                    device_id,
                    e
                );
            }
        }
    });
}

async fn send_subscribe_internal(
    device_id: &str,
    event: &str,
    expires: u32,
    config: &Arc<SipConfig>,
    device_manager: &Arc<DeviceManager>,
    catalog_subscription_manager: &Arc<CatalogSubscriptionManager>,
    socket: &Arc<UdpSocket>,
) -> Result<()> {
    let device_addr = device_manager
        .get_address(device_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("Device {} not registered", device_id))?;

    let sn = chrono::Utc::now().timestamp();
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Query>
<CmdType>{}</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
</Query>"#,
        event, sn, device_id
    );

    let call_id = format!(
        "sub_{}_{}",
        device_id,
        chrono::Utc::now().timestamp_millis()
    );
    let branch = generate_branch();
    let cseq = cseq_header(1, "SUBSCRIBE");

    let via = format!(
        "SIP/2.0/UDP {}:{};branch={};rport",
        config.ip, config.port, branch
    );
    let from = format!(
        "<sip:{}@{}:{}>;tag={}",
        config.device_id,
        config.ip,
        config.port,
        generate_tag()
    );
    let to = format!(
        "<sip:{}@{}:{}>",
        device_id,
        device_addr.ip(),
        device_addr.port()
    );
    let contact = format!("<sip:{}@{}:{}>", config.device_id, config.ip, config.port);

    let expires_header = expires.to_string();
    let content_length = body.len().to_string();

    let headers: Vec<(&str, &str)> = vec![
        ("Via", &via),
        ("From", &from),
        ("To", &to),
        ("Call-ID", &call_id),
        ("CSeq", &cseq),
        ("Contact", &contact),
        ("Expires", &expires_header),
        ("Max-Forwards", "70"),
        ("User-Agent", crate::sip::USER_AGENT),
        ("Event", event),
        ("Accept", "Application/MANSCDP+xml"),
        ("Content-Type", "Application/MANSCDP+xml"),
        ("Content-Length", &content_length),
    ];

    let request = Parser::generate_request(
        "SUBSCRIBE",
        &format!(
            "sip:{}@{}:{}",
            device_id,
            device_addr.ip(),
            device_addr.port()
        ),
        &headers,
        Some(&body),
    );

    crate::sip::transport::tcp::send_sip_out(
        socket,
        device_addr,
        &request,
        config.local_sip_address(),
    )
    .await?;
    tracing::debug!("SUBSCRIBE sent to {} for event {}", device_id, event);

    let subscription =
        CatalogSubscription::new(&call_id, device_id, device_addr, &via, &from, &to, expires);
    catalog_subscription_manager.subscribe(subscription).await;

    Ok(())
}

async fn load_upstream_catalog(
    pool: &Pool,
    platform_id: i32,
) -> sqlx::Result<Vec<crate::db::DeviceChannel>> {
    let mut items: Vec<_> = db_platform::list_catalogs(pool, platform_id)
        .await?
        .into_iter()
        .filter_map(|node| {
            let gb_id = node.gb_id?;
            Some(crate::db::DeviceChannel {
                gb_device_id: Some(gb_id),
                name: node.name,
                parent_id: node
                    .parent
                    .filter(|value| !value.is_empty() && value != "0"),
                civil_code: node.civil_code,
                parental: Some(1),
                status: Some("ON".to_owned()),
                ..Default::default()
            })
        })
        .collect();
    items.extend(db_device::list_platform_catalog_channels(pool, platform_id).await?);
    Ok(items)
}

fn upstream_catalog_hierarchy(item: &crate::db::DeviceChannel, local_device_id: &str) -> String {
    let parent = item.parent_id.as_deref().unwrap_or(local_device_id);
    let mut xml = format!("<ParentID>{}</ParentID>", quick_xml::escape::escape(parent));
    if let Some(parental) = item.parental {
        xml.push_str(&format!("<Parental>{parental}</Parental>"));
    }
    if let Some(code) = item.civil_code.as_deref().filter(|code| !code.is_empty()) {
        xml.push_str(&format!(
            "<CivilCode>{}</CivilCode>",
            quick_xml::escape::escape(code)
        ));
    }
    xml
}

// macOS 默认 UDP 发送上限为 9216 字节，给 SIP 消息头预留空间。
const UPSTREAM_CATALOG_UDP_BODY_LIMIT: usize = 7 * 1024;

fn upstream_catalog_pages(
    channels: &[crate::db::DeviceChannel],
    render: impl Fn(&[crate::db::DeviceChannel]) -> String,
) -> Result<Vec<String>> {
    if channels.is_empty() {
        return Ok(vec![render(channels)]);
    }

    let mut pages = Vec::new();
    let mut pending: Vec<_> = channels.chunks(32).rev().collect();
    while let Some(page) = pending.pop() {
        let body = render(page);
        if body.len() <= UPSTREAM_CATALOG_UDP_BODY_LIMIT {
            pages.push(body);
        } else if page.len() > 1 {
            let (first, second) = page.split_at(page.len() / 2);
            pending.push(second);
            pending.push(first);
        } else {
            anyhow::bail!("级联目录单项超过 UDP 消息长度限制");
        }
    }
    Ok(pages)
}

fn build_upstream_catalog_notify(
    sn: i64,
    device_id: &str,
    total: usize,
    page: &[crate::db::DeviceChannel],
) -> String {
    let mut items = String::new();
    for channel in page {
        let channel_id = channel.gb_device_id.as_deref().unwrap_or("");
        let name = channel.name.as_deref().unwrap_or("");
        let has_audio = channel.has_audio.unwrap_or(false);
        let has_audio_str = if has_audio { "true" } else { "false" };
        let status = if channel
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("on"))
        {
            "ON"
        } else {
            "OFF"
        };
        let longitude = channel.longitude.unwrap_or(0.0);
        let latitude = channel.latitude.unwrap_or(0.0);

        items.push_str(&format!(
            r#"<Item>
<DeviceID>{}</DeviceID>
<Name>{}</Name>
<HasAudio>{}</HasAudio>
<Status>{}</Status>
<Longitude>{}</Longitude>
<Latitude>{}</Latitude>
{}
</Item>"#,
            quick_xml::escape::escape(channel_id),
            quick_xml::escape::escape(name),
            has_audio_str,
            status,
            longitude,
            latitude,
            upstream_catalog_hierarchy(channel, device_id)
        ));
    }

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Notify>
<CmdType>Catalog</CmdType>
<SN>{}</SN>
<DeviceID>{}</DeviceID>
<SumNum>{}</SumNum>
<DeviceList Num="{}">
{}
</DeviceList>
</Notify>"#,
        sn,
        device_id,
        total,
        page.len(),
        items
    )
}

/// B2: Pure helper — build the upstream Catalog response body.
pub fn build_upstream_catalog_response(
    sn: &str,
    local_device_id: &str,
    channels: &[crate::db::DeviceChannel],
) -> String {
    build_upstream_catalog_response_page(sn, local_device_id, channels.len(), channels)
}

fn build_upstream_catalog_response_page(
    sn: &str,
    local_device_id: &str,
    total: usize,
    channels: &[crate::db::DeviceChannel],
) -> String {
    let mut items = String::new();
    for ch in channels {
        let name = ch.name.as_deref().unwrap_or("未知通道");
        let gb_id = ch.gb_device_id.as_deref().unwrap_or("");
        let status = ch.status.as_deref().unwrap_or("OFF");
        let has_audio = ch.has_audio.unwrap_or(false);
        let sub_count = ch.sub_count.unwrap_or(0);
        items.push_str(&format!(
            "<Item><DeviceID>{}</DeviceID><Name>{}</Name><Status>{}</Status>{}<Online>{}</Online><SubCount>{}</SubCount><HasAudio>{}</HasAudio></Item>",
            quick_xml::escape::escape(gb_id),
            quick_xml::escape::escape(name),
            quick_xml::escape::escape(status),
            upstream_catalog_hierarchy(ch, local_device_id),
            if status == "ON" { "true" } else { "false" },
            sub_count, has_audio
        ));
    }
    let num = channels.len();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><CmdType>Catalog</CmdType><SN>{}</SN><DeviceID>{}</DeviceID><SumNum>{}</SumNum><DeviceList Num="{}">{}</DeviceList></Response>"#,
        sn, local_device_id, total, num, items
    )
}

/// B2: Pure helper — build the upstream DeviceInfo response body.
pub fn build_upstream_device_info_response(sn: &str, local_device_id: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><CmdType>DeviceInfo</CmdType><SN>{}</SN><DeviceID>{}</DeviceID><Result>OK</Result><DeviceName>GBServer</DeviceName><Manufacturer>GBServer</Manufacturer><Model>GBServer 2.0.0</Model><Channel>1</Channel></Response>"#,
        sn, local_device_id
    )
}

/// Phase 5.2: 拼装上游 RecordInfo Response XML
///
/// 格式：
/// ```xml
/// <Response>
///   <CmdType>RecordInfo</CmdType>
///   <SN>...</SN>
///   <DeviceID>...</DeviceID>
///   <Name>...</Name>
///   <SumNum>N</SumNum>
///   <RecordList Num="N">
///     <Item>
///       <DeviceID>...</DeviceID>
///       <Name>...</Name>
///       <FilePath>...</FilePath>
///       <StartTime>...</StartTime>
///       <EndTime>...</EndTime>
///       <Secrecy>0</Secrecy>
///       <Type>time</Type>
///     </Item>
///   </RecordList>
/// </Response>
/// ```
pub fn build_upstream_record_info_response(
    sn: &str,
    channel_id: &str,
    items: &[RecordInfoItem],
) -> String {
    let mut body_items = String::new();
    for item in items {
        let file_path = item.file_path.as_deref().unwrap_or("");
        let name = item.name.as_deref().unwrap_or(channel_id);
        let device_id = item.device_id.as_deref().unwrap_or(channel_id);
        let start = item.start_time.as_deref().unwrap_or("");
        let end = item.end_time.as_deref().unwrap_or("");
        body_items.push_str(&format!(
            "<Item><DeviceID>{}</DeviceID><Name>{}</Name>\
             <FilePath>{}</FilePath>\
             <StartTime>{}</StartTime><EndTime>{}</EndTime>\
             <Secrecy>0</Secrecy><Type>time</Type></Item>",
            device_id, name, file_path, start, end
        ));
    }
    let num = items.len();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><CmdType>RecordInfo</CmdType><SN>{}</SN><DeviceID>{}</DeviceID><Name>{}-records</Name><SumNum>{}</SumNum><RecordList Num="{}">{}</RecordList></Response>"#,
        sn, channel_id, channel_id, num, num, body_items
    )
}

/// B2: Pure helper — build the upstream DeviceStatus response body.
pub fn build_upstream_device_status_response(sn: &str, local_device_id: &str, now: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><CmdType>DeviceStatus</CmdType><SN>{}</SN><DeviceID>{}</DeviceID><Result>OK</Result><Online>ON</Online><Status>OK</Status><DeviceTime>{}</DeviceTime></Response>"#,
        sn, local_device_id, now
    )
}

#[cfg(test)]
mod dialog_tag_tests {
    /// `tcp_response_routes()` 是进程级全局表，模块里用到它的用例并行执行时会互相看到
    /// 对方的连接：一条同 IP 的连接就会让「按 IP 兜底」选中它或被压制。用一把异步锁把
    /// 这些用例串行化。
    fn route_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    use super::*;

    #[tokio::test]
    async fn late_device_bye_does_not_close_replacement_live_stream() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let closes = Arc::new(AtomicUsize::new(0));
        let count = closes.clone();
        let router = axum::Router::new().route(
            "/index/api/closeRtpServer",
            axum::routing::get(move || {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({"code":0,"hit":1}))
                }
            }),
        );
        let web_socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = web_socket.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(web_socket, router).await.unwrap() });
        let state = crate::test_support::app_state().await;
        let mut server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        server.set_zlm_client(Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            web_port,
            "secret",
        ))));
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut old = InviteSession::new(
            "old",
            "device",
            "channel",
            StreamType::Play,
            peer.local_addr().unwrap(),
        );
        old.set_zlm_stream("device_channel", "rtp");
        old.status = InviteSessionStatus::Terminated;
        server.invite_session_manager.create(old).await;
        let mut new = InviteSession::new(
            "new",
            "device",
            "channel",
            StreamType::Play,
            peer.local_addr().unwrap(),
        );
        new.set_zlm_stream("device_channel", "rtp");
        new.status = InviteSessionStatus::Active;
        server.invite_session_manager.create(new).await;
        let raw = format!("BYE sip:channel@127.0.0.1 SIP/2.0\r\nVia: SIP/2.0/UDP {};branch=z9hG4bKlate;rport\r\nFrom: <sip:device@localhost>;tag=remote\r\nTo: <sip:platform@localhost>;tag=local\r\nCall-ID: old\r\nCSeq: 2 BYE\r\nContent-Length: 0\r\n\r\n", peer.local_addr().unwrap());
        let SipMessage::Request(req) = Parser::parse(raw.as_bytes()).unwrap() else {
            panic!("expected request")
        };
        SipServer::handle_bye(
            req,
            &server.session_manager,
            &server.invite_session_manager,
            &server.talk_manager,
            &server.zlm_client,
            &socket,
            peer.local_addr().unwrap(),
            &server.send_rtp_manager,
        )
        .await
        .unwrap();
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "old BYE closed replacement RTP"
        );
        assert_eq!(
            server
                .invite_session_manager
                .get("new")
                .await
                .unwrap()
                .status,
            InviteSessionStatus::Active
        );
        web.abort();
    }

    /// 平台的 BYE 发出去了，ZLM 却没关掉收流端口：这条流进重试队列，端口一起记下。
    #[tokio::test]
    async fn a_bye_whose_listener_stays_open_leaves_it_for_retry() {
        let router = axum::Router::new().route(
            "/index/api/closeRtpServer",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"code":-300, "msg":"rejected"}))
            }),
        );
        let web_socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = web_socket.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(web_socket, router).await.unwrap() });
        let state = crate::test_support::app_state().await;
        let mut server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", web_port, "secret"));
        server.set_zlm_client(Some(client.clone()));
        server
            .set_test_udp_socket(UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut session = InviteSession::new(
            "call",
            "device",
            "channel",
            StreamType::Play,
            peer.local_addr().unwrap(),
        );
        session.set_zlm_stream("device_channel", "rtp");
        session.set_rtp_port(30000);
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        session.status = InviteSessionStatus::Active;
        server.invite_session_manager.create(session).await;

        server.send_session_bye_by_call_id("call").await.unwrap();
        let pending = client
            .cleanup_queue()
            .get("device_channel")
            .expect("the open listener was dropped");
        assert_eq!(pending.port, Some(30000));
        web.abort();
    }

    /// 设备先挂断时同理。
    #[tokio::test]
    async fn a_device_bye_whose_listener_stays_open_leaves_it_for_retry() {
        let router = axum::Router::new().route(
            "/index/api/closeRtpServer",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"code":-300, "msg":"rejected"}))
            }),
        );
        let web_socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = web_socket.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(web_socket, router).await.unwrap() });
        let state = crate::test_support::app_state().await;
        let mut server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", web_port, "secret"));
        server.set_zlm_client(Some(client.clone()));
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut session = InviteSession::new(
            "call",
            "device",
            "channel",
            StreamType::Play,
            peer.local_addr().unwrap(),
        );
        session.set_zlm_stream("device_channel", "rtp");
        session.set_rtp_port(30000);
        session.status = InviteSessionStatus::Active;
        server.invite_session_manager.create(session).await;

        let raw = "BYE sip:channel@127.0.0.1 SIP/2.0\r\n\
            Via: SIP/2.0/UDP device:5060;branch=z9hG4bKbye;rport\r\n\
            From: <sip:device@localhost>;tag=device\r\n\
            To: <sip:server@localhost>;tag=local\r\n\
            Call-ID: call\r\n\
            CSeq: 2 BYE\r\n\
            Max-Forwards: 70\r\n\
            Content-Length: 0\r\n\r\n";
        let SipMessage::Request(req) = Parser::parse(raw.as_bytes()).unwrap() else {
            panic!("expected request")
        };
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        SipServer::handle_bye(
            req,
            &server.session_manager,
            &server.invite_session_manager,
            &server.talk_manager,
            &server.zlm_client,
            &socket,
            peer.local_addr().unwrap(),
            &server.send_rtp_manager,
        )
        .await
        .unwrap();
        let pending = client
            .cleanup_queue()
            .get("device_channel")
            .expect("the open listener was dropped");
        assert_eq!(pending.port, Some(30000));
        web.abort();
    }

    /// 起流没成功（设备不应答 INVITE，等媒体超时）：为它开的收流端口要收回；
    /// ZLM 没关掉就带着端口号进重试队列。
    #[tokio::test]
    async fn a_live_start_that_fails_leaves_an_unclosed_port_for_retry() {
        let router = axum::Router::new()
            .route(
                "/index/api/getMediaList",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":0,"data":[]}))
                }),
            )
            .route(
                "/index/api/listRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":0,"data":[]}))
                }),
            )
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":0,"port":30001}))
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":-300,"msg":"rejected"}))
                }),
            );
        let web_socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = web_socket.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(web_socket, router).await.unwrap() });
        let state = crate::test_support::app_state().await;
        let mut server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", web_port, "secret"));
        server.set_zlm_client(Some(client.clone()));
        server
            .set_test_udp_socket(UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        // 设备在线，但没有人应答 INVITE：等到媒体超时为止（单测里没有收包循环，
        // 设备的应答送不进来）。
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        server
            .device_manager()
            .register("34020000001320000001", peer.local_addr().unwrap())
            .await;
        assert!(server
            .start_live_stream("34020000001320000001", "34020000001310000001", 1)
            .await
            .is_err());

        let pending = client
            .cleanup_queue()
            .get("34020000001320000001_34020000001310000001")
            .expect("the port opened for the failed start was dropped");
        assert_eq!(pending.port, Some(30001));
        assert_eq!(pending.reason, cleanup_queue::AFTER_FAILED_START);
        web.abort();
    }

    #[tokio::test]
    async fn device_bye_waits_for_live_replacement_and_rechecks_owner() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let closes = Arc::new(AtomicUsize::new(0));
        let count = closes.clone();
        let router = axum::Router::new().route(
            "/index/api/closeRtpServer",
            axum::routing::get(move || {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({"code":0,"hit":1}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let state = crate::test_support::app_state().await;
        let mut server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        server.set_zlm_client(Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "secret",
        ))));
        let server = Arc::new(server);
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = peer.local_addr().unwrap();
        let mut old = InviteSession::new("old", "device", "channel", StreamType::Play, addr);
        old.set_zlm_stream("device_channel", "rtp");
        old.status = InviteSessionStatus::Active;
        server.invite_session_manager.create(old).await;
        let guard = server.live_stream_lock("device_channel").lock().await;
        let raw = format!("BYE sip:channel@127.0.0.1 SIP/2.0\r\nVia: SIP/2.0/UDP {addr};branch=z9hG4bKrace;rport\r\nFrom: <sip:device@localhost>;tag=remote\r\nTo: <sip:platform@localhost>;tag=local\r\nCall-ID: old\r\nCSeq: 2 BYE\r\nContent-Length: 0\r\n\r\n");
        let SipMessage::Request(req) = Parser::parse(raw.as_bytes()).unwrap() else {
            panic!("expected request")
        };
        let worker = server.clone();
        let task = tokio::spawn(async move {
            SipServer::handle_bye(
                req,
                &worker.session_manager,
                &worker.invite_session_manager,
                &worker.talk_manager,
                &worker.zlm_client,
                &socket,
                addr,
                &worker.send_rtp_manager,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "BYE bypassed the live stream lock");
        server
            .invite_session_manager
            .update_status("old", InviteSessionStatus::Terminated)
            .await;
        let mut new = InviteSession::new("new", "device", "channel", StreamType::Play, addr);
        new.set_zlm_stream("device_channel", "rtp");
        new.status = InviteSessionStatus::Active;
        server.invite_session_manager.create(new).await;
        drop(guard);
        task.await.unwrap().unwrap();
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "old BYE closed replacement RTP"
        );
        assert_eq!(
            server
                .invite_session_manager
                .get("new")
                .await
                .unwrap()
                .status,
            InviteSessionStatus::Active
        );
        web.abort();
    }

    #[test]
    fn udp_response_destination_rejects_untrusted_or_unsupported_routes() {
        let peer: SocketAddr = "192.0.2.1:40000".parse().unwrap();
        let response =
            |via: &str| format!("SIP/2.0 200 OK\r\nVia: {via}\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(
            SipServer::udp_response_destination(
                &response("SIP/2.0/UDP 192.0.2.1;branch=z9hG4bK1"),
                peer
            )
            .unwrap(),
            "192.0.2.1:5060".parse().unwrap()
        );
        assert!(SipServer::udp_response_destination(
            &response("SIP/2.0/UDP 192.0.2.1;received=198.51.100.2;rport=5000"),
            peer
        )
        .is_err());
        assert!(SipServer::udp_response_destination(
            &response("SIP/2.0/UDP 192.0.2.1;maddr=239.1.2.3"),
            peer
        )
        .is_err());
        let request =
            "NOTIFY sip:x SIP/2.0\r\nVia: SIP/2.0/UDP host;rport\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(SipServer::response_with_peer_via(request, peer), request);
        let unsupported = Parser::parse_request("MESSAGE sip:s SIP/2.0\r\nVia: SIP/2.0/UDP 192.0.2.1;maddr=239.1.2.3\r\nContent-Length: 0\r\n\r\n").unwrap();
        assert!(SipServer::validate_udp_response_route(&unsupported, peer).is_err());
    }

    #[tokio::test]
    async fn udp_response_without_rport_uses_via_sent_by_port() {
        let platform = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let source = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sent_by = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let response = format!("SIP/2.0 200 OK\r\nVia: SIP/2.0/UDP 127.0.0.1:{};branch=z9hG4bKtest\r\nContent-Length: 0\r\n\r\n", sent_by.local_addr().unwrap().port());
        SipServer::send_response(&platform, source.local_addr().unwrap(), &response)
            .await
            .unwrap();
        let mut buf = [0; 1024];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), sent_by.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(buf[..n].starts_with(b"SIP/2.0 200"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), source.recv_from(&mut buf))
                .await
                .is_err()
        );
        SipServer::send_register_response(
            &platform,
            source.local_addr().unwrap(),
            RegistrationIngress::Udp,
            &response,
        )
        .await
        .unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), sent_by.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(buf[..n].starts_with(b"SIP/2.0 200"));
    }

    #[tokio::test]
    async fn udp_response_with_rport_uses_source_port() {
        let platform = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let source = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sent_by = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let response = format!("SIP/2.0 200 OK\r\nVia: SIP/2.0/UDP 127.0.0.1:{};branch=z9hG4bKtest;rport\r\nContent-Length: 0\r\n\r\n", sent_by.local_addr().unwrap().port());
        SipServer::send_register_response(
            &platform,
            source.local_addr().unwrap(),
            RegistrationIngress::Udp,
            &response,
        )
        .await
        .unwrap();
        let mut buf = [0; 1024];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), source.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n]).unwrap().contains(&format!(
            ";rport={};received=127.0.0.1",
            source.local_addr().unwrap().port()
        )));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), sent_by.recv_from(&mut buf))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn talk_invite_responses_preserve_via_chain() {
        let platform = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let raw = b"INVITE sip:34020000001320000001@example SIP/2.0\r\nVia: SIP/2.0/UDP proxy:5060;branch=z9hG4bKproxy;rport\r\nVia: SIP/2.0/UDP device:5060;branch=z9hG4bKdevice\r\nFrom: <sip:34020000001320000002@example>;tag=1\r\nTo: <sip:34020000001320000001@example>\r\nCall-ID: talk-via-chain\r\nCSeq: 1 INVITE\r\nContent-Length: 0\r\n\r\n";
        let SipMessage::Request(request) = Parser::parse(raw).unwrap() else {
            panic!("expected request");
        };
        SipServer::handle_talk_invite(
            request,
            peer.local_addr().unwrap(),
            &Arc::new(SipConfig::default()),
            &Arc::new(SessionManager::new()),
            &Arc::new(TalkManager::new()),
            &None,
            &platform,
        )
        .await
        .unwrap();
        let mut buf = [0; 4096];
        for status in [100, 200] {
            let (n, _) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let SipMessage::Response(response) = Parser::parse(&buf[..n]).unwrap() else {
                panic!("expected response");
            };
            assert_eq!(response.status_code.code(), status);
            let via = response.header("via").unwrap();
            assert_eq!(via.matches("branch=").count(), 2);
            assert!(via.contains("SIP/2.0/UDP device:5060;branch=z9hG4bKdevice"));
            assert!(via.contains(&format!("rport={}", peer.local_addr().unwrap().port())));
        }
    }

    #[tokio::test]
    async fn late_cancel_does_not_end_completed_invite() {
        let platform = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sessions = Arc::new(SessionManager::new());
        let call_id = "late-cancel-completed-test";
        let via = "SIP/2.0/UDP proxy:5060;branch=z9hG4bKlate;rport";
        sessions.create(call_id, "device", "channel", "Play").await;
        let invite_via = format!("{via}, SIP/2.0/UDP device:5060;branch=z9hG4bKdevice");
        let key =
            crate::sip::gb28181::invite_txn::InviteTxnKey::new(call_id, &invite_via, "8 INVITE");
        crate::sip::gb28181::invite_txn::remember_response(
            crate::sip::gb28181::invite_txn::invite_txn_cache(),
            key.clone(),
            "SIP/2.0 200 OK\r\n\r\n".into(),
        );
        let raw = format!("CANCEL sip:server@example SIP/2.0\r\nVia: {via}\r\nFrom: <sip:device@example>;tag=1\r\nTo: <sip:server@example>\r\nCall-ID: {call_id}\r\nCSeq: 8 CANCEL\r\nContent-Length: 0\r\n\r\n");
        let SipMessage::Request(req) = Parser::parse(raw.as_bytes()).unwrap() else {
            panic!("expected request")
        };
        SipServer::handle_cancel(req, peer.local_addr().unwrap(), &sessions, &platform)
            .await
            .unwrap();
        assert!(
            sessions.get(call_id).await.is_some(),
            "late CANCEL removed established session"
        );
        let mut buf = [0; 4096];
        let (n, _) = peer.recv_from(&mut buf).await.unwrap();
        let SipMessage::Response(response) = Parser::parse(&buf[..n]).unwrap() else {
            panic!("expected response")
        };
        // RFC 3261 §9.2：INVITE 已经有了最终应答，CANCEL 匹配不到还在等待的事务。
        assert_eq!(response.status_code.code(), 481);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_from(&mut buf))
                .await
                .is_err(),
            "late CANCEL generated an additional response"
        );
        crate::sip::gb28181::invite_txn::invite_txn_cache().remove(&key);
    }

    #[tokio::test]
    async fn other_request_responses_preserve_via_chain() {
        let state = crate::test_support::app_state().await;
        let platform = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let config = Arc::new(SipConfig::default());
        let sessions = Arc::new(SessionManager::new());
        for method in [
            "INFO",
            "PRACK",
            "UPDATE",
            "SUBSCRIBE",
            "NOTIFY",
            "REFER",
            "CANCEL",
        ] {
            let raw = format!("{method} sip:server@example SIP/2.0\r\nVia: SIP/2.0/UDP proxy:5060;branch=z9hG4bKproxy;rport\r\nVia: SIP/2.0/UDP device:5060;branch=z9hG4bKdevice\r\nFrom: <sip:device@example>;tag=1\r\nTo: <sip:server@example>\r\nCall-ID: via-{method}\r\nCSeq: 1 {method}\r\nExpires: 0\r\nContent-Length: 0\r\n\r\n");
            let SipMessage::Request(req) = Parser::parse(raw.as_bytes()).unwrap() else {
                panic!("expected request")
            };
            let addr = peer.local_addr().unwrap();
            match method {
                "INFO" => SipServer::handle_info(req, addr, &config, &state.pool, &platform).await,
                "PRACK" => SipServer::handle_prack(req, addr, &config, &sessions, &platform).await,
                "UPDATE" => {
                    SipServer::handle_update(req, addr, &config, &sessions, &platform).await
                }
                "SUBSCRIBE" => {
                    SipServer::handle_subscribe(
                        req,
                        addr,
                        &config,
                        &Arc::new(DeviceManager::new()),
                        &Arc::new(CatalogSubscriptionManager::new()),
                        &state.pool,
                        &platform,
                    )
                    .await
                }
                "NOTIFY" => {
                    SipServer::handle_notify(
                        req,
                        addr,
                        &config,
                        &state.pool,
                        &platform,
                        &Arc::new(CatalogSyncManager::new(state.pool.clone())),
                    )
                    .await
                }
                "REFER" => SipServer::handle_refer(req, addr, &config, &platform).await,
                "CANCEL" => SipServer::handle_cancel(req, addr, &sessions, &platform).await,
                _ => unreachable!(),
            }
            .unwrap();
            let mut buf = [0; 4096];
            let (n, _) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let SipMessage::Response(response) = Parser::parse(&buf[..n]).unwrap() else {
                panic!("expected response")
            };
            let via = response.header("via").unwrap();
            assert!(
                via.contains("SIP/2.0/UDP device:5060;branch=z9hG4bKdevice"),
                "{method}: {via}"
            );
            assert!(
                via.contains(&format!("rport={}", addr.port())),
                "{method}: {via}"
            );
        }
    }

    #[tokio::test]
    async fn options_response_preserves_all_request_vias() {
        let platform = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let proxy = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let raw = b"OPTIONS sip:server@example SIP/2.0\r\nv: SIP/2.0/UDP proxy:5060;branch=z9hG4bKproxy;rport\r\nVia: SIP/2.0/UDP device:5060;branch=z9hG4bKdevice\r\nFrom: <sip:device@example>;tag=1\r\nTo: <sip:server@example>\r\nCall-ID: via-chain\r\nCSeq: 1 OPTIONS\r\nContent-Length: 0\r\n\r\n";
        let SipMessage::Request(request) = Parser::parse(raw).unwrap() else {
            panic!("expected request");
        };
        SipServer::handle_options(
            request,
            proxy.local_addr().unwrap(),
            &Arc::new(SipConfig::default()),
            &platform,
        )
        .await
        .unwrap();
        let mut buf = [0; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), proxy.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let SipMessage::Response(response) = Parser::parse(&buf[..n]).unwrap() else {
            panic!("expected response");
        };
        assert_eq!(response.header("via").map(String::as_str), Some(format!("SIP/2.0/UDP proxy:5060;branch=z9hG4bKproxy;rport={};received=127.0.0.1, SIP/2.0/UDP device:5060;branch=z9hG4bKdevice", proxy.local_addr().unwrap().port()).as_str()));
    }

    #[tokio::test]
    async fn live_invite_via_and_contact_match_tcp_signaling_route() {
        use tokio::io::AsyncReadExt;
        let _guard = route_lock().lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut device = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server_conn, peer) = listener.accept().await.unwrap();
        let mut config = SipConfig::default();
        config.ip = "127.0.0.1".into();
        config.port = 40500;
        config.tcp_port = 40501;
        let server = Arc::new(SipServer::new(
            config,
            crate::test_support::sqlite_pool_with_schema().await,
            None,
        ));
        server
            .set_test_udp_socket(UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        server
            .tcp_connection_manager
            .add_connection(peer, server_conn.into_split().1)
            .await;
        crate::sip::transport::tcp::tcp_response_routes()
            .insert(peer, server.tcp_connection_manager.as_ref().clone());
        server.device_manager.register("device", peer).await;
        let worker = server.clone();
        let task = tokio::spawn(async move {
            worker
                .send_play_invite_and_wait("device", "channel", 30000, None, "UDP")
                .await
        });
        let mut bytes = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(1), device.read(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let wire = std::str::from_utf8(&bytes[..n]).unwrap();
        assert!(wire.contains("Via: SIP/2.0/TCP 127.0.0.1:40501;"), "{wire}");
        assert!(wire.contains("@127.0.0.1:40501;transport=tcp>"), "{wire}");
        task.abort();
        crate::sip::transport::tcp::tcp_response_routes().remove(&peer);
    }

    /// 回放 INVITE 经 TCP 发出时，Via 与 Contact 是 TCP 的 —— 与实时 INVITE 同一口径。
    /// 此前两种传输发的是同一条报文，Via 里写着 UDP。
    #[tokio::test]
    async fn playback_invite_via_and_contact_match_tcp_signaling_route() {
        use tokio::io::AsyncReadExt;
        let _guard = route_lock().lock().await;
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut device = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server_conn, peer) = listener.accept().await.unwrap();
        let mut config = SipConfig::default();
        config.ip = "127.0.0.1".into();
        config.port = 40500;
        config.tcp_port = 40501;
        let server = Arc::new(SipServer::new(config, pool, None));
        server
            .set_test_udp_socket(UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        server
            .tcp_connection_manager
            .add_connection(peer, server_conn.into_split().1)
            .await;
        crate::sip::transport::tcp::tcp_response_routes()
            .insert(peer, server.tcp_connection_manager.as_ref().clone());
        server.device_manager.register("device", peer).await;
        let worker = server.clone();
        let task = tokio::spawn(async move {
            let prepared = worker
                .prepare_playback_invite("device", "channel")
                .await
                .unwrap();
            worker
                .send_playback_invite_and_wait(
                    prepared,
                    "device",
                    "channel",
                    "2026-01-01T00:00:00",
                    "2026-01-01T00:01:00",
                    "tcp-playback",
                    30001,
                    30,
                )
                .await
        });
        let mut bytes = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(1), device.read(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let wire = std::str::from_utf8(&bytes[..n]).unwrap();
        assert!(wire.starts_with("INVITE "), "{wire}");
        assert!(wire.contains("Via: SIP/2.0/TCP 127.0.0.1:40501;"), "{wire}");
        assert!(wire.contains("@127.0.0.1:40501;transport=tcp>"), "{wire}");
        assert!(!wire.contains("SIP/2.0/UDP"), "{wire}");
        task.abort();
        let _ = task.await;
        crate::sip::transport::tcp::tcp_response_routes().remove(&peer);
    }

    /// 经单一报文入口（`send_request_to`）发出的请求同样如此：以录像查询为例。
    #[tokio::test]
    async fn a_message_request_routed_over_tcp_carries_the_tcp_via() {
        use tokio::io::AsyncReadExt;
        let _guard = route_lock().lock().await;
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut device = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server_conn, peer) = listener.accept().await.unwrap();
        let mut config = SipConfig::default();
        config.ip = "127.0.0.1".into();
        config.port = 40500;
        config.tcp_port = 40501;
        let server = Arc::new(SipServer::new(config, pool, None));
        server
            .set_test_udp_socket(UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        server
            .tcp_connection_manager
            .add_connection(peer, server_conn.into_split().1)
            .await;
        crate::sip::transport::tcp::tcp_response_routes()
            .insert(peer, server.tcp_connection_manager.as_ref().clone());
        server.device_manager.register("device", peer).await;
        let worker = server.clone();
        let task = tokio::spawn(async move {
            worker
                .send_record_info_query(
                    "device",
                    "channel",
                    "2026-01-01T00:00:00",
                    "2026-01-01T00:01:00",
                    1,
                )
                .await
        });
        let mut bytes = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(1), device.read(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let wire = std::str::from_utf8(&bytes[..n]).unwrap();
        assert!(wire.starts_with("MESSAGE "), "{wire}");
        assert!(wire.contains("Via: SIP/2.0/TCP 127.0.0.1:40501;"), "{wire}");
        assert!(!wire.contains("SIP/2.0/UDP"), "{wire}");
        task.abort();
        let _ = task.await;
        crate::sip::transport::tcp::tcp_response_routes().remove(&peer);
    }

    #[tokio::test]
    async fn live_bye_via_matches_tcp_signaling_route() {
        use tokio::io::AsyncReadExt;
        let _guard = route_lock().lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut device = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server_conn, peer) = listener.accept().await.unwrap();
        let mut config = SipConfig::default();
        config.ip = "127.0.0.1".into();
        config.port = 40500;
        config.tcp_port = 40501;
        let server = SipServer::new(
            config,
            crate::test_support::sqlite_pool_with_schema().await,
            None,
        );
        server
            .set_test_udp_socket(UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        server
            .tcp_connection_manager
            .add_connection(peer, server_conn.into_split().1)
            .await;
        crate::sip::transport::tcp::tcp_response_routes()
            .insert(peer, server.tcp_connection_manager.as_ref().clone());
        let mut session = crate::sip::gb28181::invite_session::InviteSession::new(
            "tcp-call",
            "device",
            "channel",
            StreamType::Play,
            peer,
        );
        session.status = InviteSessionStatus::Active;
        server.invite_session_manager.create(session).await;
        server
            .send_session_bye_by_call_id("tcp-call")
            .await
            .unwrap();
        let mut bytes = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(1), device.read(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let wire = std::str::from_utf8(&bytes[..n]).unwrap();
        assert!(wire.contains("Via: SIP/2.0/TCP 127.0.0.1:40501;"), "{wire}");
        crate::sip::transport::tcp::tcp_response_routes().remove(&peer);
    }

    #[test]
    fn via_branch_accepts_parameter_spacing_and_case() {
        assert_eq!(
            SipServer::get_branch("SIP/2.0/UDP host; Branch = z9hG4bKAbC ;rport"),
            Some("z9hG4bKAbC".into())
        );
        assert_eq!(
            SipServer::get_branch("SIP/2.0/UDP host;branch=z9hG4bKCase"),
            Some("z9hG4bKCase".into())
        );
        assert_eq!(SipServer::get_branch("SIP/2.0/UDP host;other=1"), None);
        assert_eq!(SipServer::get_branch("SIP/2.0/UDP host;branch= "), None);
    }

    #[test]
    fn via_transport_accepts_tab_and_ipv6_sent_by() {
        assert_eq!(
            SipServer::transport_from_via("SIP/2.0/TCP\t[2001:db8::1]:5061;branch=z9hG4bK1"),
            Some("TCP")
        );
        assert_eq!(
            SipServer::transport_from_via("SIP/2.0/UDP host:bad;branch=z9hG4bK1"),
            None
        );
    }

    #[test]
    fn via_branch_uses_only_top_hop_and_ignores_quoted_delimiters() {
        assert_eq!(
            SipServer::get_branch(
                "SIP/2.0/TCP host;branch=z9hG4bKtop, SIP/2.0/TCP next;branch=z9hG4bKnext"
            ),
            Some("z9hG4bKtop".into())
        );
        assert_eq!(SipServer::get_branch("SIP/2.0/TCP host;note=\"x,;branch=fake\";branch=z9hG4bKtop, SIP/2.0/TCP next;branch=z9hG4bKnext"), Some("z9hG4bKtop".into()));
        assert_eq!(
            SipServer::get_branch("SIP/2.0/TCP host;note=\"x\\\";branch=fake\";branch=z9hG4bKtop"),
            Some("z9hG4bKtop".into())
        );
        assert_eq!(
            SipServer::get_branch("SIP/2.0/TCP host;rport, SIP/2.0/TCP next;branch=z9hG4bKnext"),
            None
        );
        assert_eq!(
            SipServer::get_branch("SIP/2.0/TCP host;branch=one;branch=two"),
            None
        );
        assert_eq!(
            SipServer::get_branch("SIP/2.0/TCP host;branch=\"bad\""),
            None
        );
    }

    #[tokio::test]
    async fn automatic_catalog_query_uses_registered_device_and_session_sn() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let manager = Arc::new(CatalogSyncManager::new(pool));
        let devices = Arc::new(DeviceManager::new());
        let peer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        devices
            .register("catalog-test", peer.local_addr().unwrap())
            .await;
        assert!(manager.try_start_automatic("catalog-test", 12345));
        spawn_catalog_query_after_register(
            Arc::new(SipConfig::default()),
            devices,
            sender,
            "catalog-test".into(),
            12345,
            manager.clone(),
        );
        let mut buf = [0; 4096];
        let (size, _) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let message = std::str::from_utf8(&buf[..size]).unwrap();
        assert!(message.contains("<CmdType>Catalog</CmdType>"));
        assert!(message.contains("<SN>12345</SN>"));
        assert_eq!(manager.get_session("catalog-test").unwrap().sn, 12345);
        let SipMessage::Request(request) = Parser::parse(&buf[..size]).unwrap() else {
            panic!("expected request");
        };
        let call_id = request.header("call-id").unwrap();
        let branch = SipServer::get_branch(request.header("via").unwrap()).unwrap();
        assert!(manager.reject_query_response(
            call_id,
            "1 MESSAGE",
            &branch,
            peer.local_addr().unwrap(),
            501
        ));
        assert_eq!(
            manager.get_session("catalog-test").unwrap().state,
            crate::sip::gb28181::catalog_sync::SyncState::Failed
        );
    }

    #[tokio::test]
    async fn automatic_catalog_rejection_matches_reconnected_tcp_peer() {
        use tokio::io::AsyncReadExt;
        let _guard = route_lock().lock().await;
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let client = tokio::net::TcpSocket::new_v6().unwrap();
        client.bind("[::1]:0".parse().unwrap()).unwrap();
        let mut device = client
            .connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (connection, peer) = listener.accept().await.unwrap();
        let old_peer = SocketAddr::new(
            peer.ip(),
            if peer.port() == 1 { 2 } else { peer.port() - 1 },
        );
        let routes = crate::sip::transport::tcp::tcp_response_routes();
        let tcp = crate::sip::transport::tcp::TcpConnectionManager::new();
        tcp.add_connection(peer, connection.into_split().1).await;
        routes.insert(peer, tcp);
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let manager = Arc::new(CatalogSyncManager::new(pool));
        let devices = Arc::new(DeviceManager::new());
        devices.register("reconnected", old_peer).await;
        assert!(manager.try_start_automatic("reconnected", 42));
        spawn_catalog_query_after_register(
            Arc::new(SipConfig::default()),
            devices,
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            "reconnected".into(),
            42,
            manager.clone(),
        );
        let mut buf = [0; 4096];
        let size = tokio::time::timeout(Duration::from_secs(2), device.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let SipMessage::Request(request) = Parser::parse(&buf[..size]).unwrap() else {
            panic!("expected request");
        };
        let call_id = request.header("call-id").unwrap();
        let branch = SipServer::get_branch(request.header("via").unwrap()).unwrap();
        assert!(!manager.reject_query_response(call_id, "1 MESSAGE", &branch, old_peer, 501));
        assert!(manager.reject_query_response(call_id, "1 MESSAGE", &branch, peer, 501));

        let server = SipServer::new(
            SipConfig::default(),
            crate::test_support::sqlite_pool_with_schema().await,
            None,
        );
        server
            .set_test_udp_socket(UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        server.device_manager.register("manual", old_peer).await;
        assert!(server
            .catalog_sync_manager
            .try_start_automatic("manual", 43));
        server
            .send_message_to_device_inner(
                "manual",
                SipMethod::Message,
                Some("<Query/>"),
                None,
                Some(43),
            )
            .await
            .unwrap();
        let size = tokio::time::timeout(Duration::from_secs(2), device.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let SipMessage::Request(request) = Parser::parse(&buf[..size]).unwrap() else {
            panic!("expected request");
        };
        let call_id = request.header("call-id").unwrap();
        let branch = SipServer::get_branch(request.header("via").unwrap()).unwrap();
        assert!(server.catalog_sync_manager.reject_query_response(
            call_id,
            "1 MESSAGE",
            &branch,
            peer,
            501
        ));
        routes.remove(&peer);
    }

    #[tokio::test]
    async fn automatic_catalog_query_fails_if_device_address_disappears() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let manager = Arc::new(CatalogSyncManager::new(pool));
        let devices = Arc::new(DeviceManager::new());
        let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        assert!(manager.try_start_automatic("missing", 77));
        spawn_catalog_query_after_register(
            Arc::new(SipConfig::default()),
            devices,
            sender,
            "missing".into(),
            77,
            manager.clone(),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if manager.get_session("missing").unwrap().state
                    == crate::sip::gb28181::catalog_sync::SyncState::Failed
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("missing address must fail promptly");
    }

    #[tokio::test]
    async fn register_response_rejects_wrong_tcp_generation() {
        use tokio::io::AsyncReadExt;
        let _guard = route_lock().lock().await;
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let old_client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (_old_peer, _) = listener.accept().await.unwrap();
        let manager = TcpConnectionManager::new();
        let old_generation = uuid::Uuid::new_v4();
        manager
            .add_connection_with_generation(addr, old_client.into_split().1, old_generation)
            .await;
        let new_client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut new_peer, _) = listener.accept().await.unwrap();
        let new_generation = uuid::Uuid::new_v4();
        manager
            .add_connection_with_generation(addr, new_client.into_split().1, new_generation)
            .await;
        crate::sip::transport::tcp::tcp_response_routes().insert(addr, manager);
        let udp = Arc::new(UdpSocket::bind("[::1]:0").await.unwrap());
        let result = SipServer::send_register_response(
            &udp,
            addr,
            RegistrationIngress::Tcp(old_generation),
            "old response",
        )
        .await;
        assert!(
            result.is_err(),
            "response must not use a different TCP generation"
        );
        let mut buf = [0u8; 12];
        assert!(
            tokio::time::timeout(Duration::from_millis(100), new_peer.read(&mut buf))
                .await
                .is_err()
        );
        SipServer::send_register_response(
            &udp,
            addr,
            RegistrationIngress::Tcp(new_generation),
            "new response",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), new_peer.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"new response");
        crate::sip::transport::tcp::tcp_response_routes().remove(&addr);
    }

    #[tokio::test]
    async fn udp_registration_response_does_not_use_same_address_tcp_route() {
        use tokio::io::AsyncReadExt;
        let _guard = route_lock().lock().await;
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let udp_peer = UdpSocket::bind(addr).await.unwrap();
        let udp_server = Arc::new(UdpSocket::bind("[::1]:0").await.unwrap());
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (_, write) = client.into_split();
        let manager = TcpConnectionManager::new();
        manager.add_connection(addr, write).await;
        let dummy: SocketAddr = "[::1]:2".parse().unwrap();
        crate::sip::transport::tcp::tcp_response_routes().insert(dummy, manager.clone());
        crate::sip::transport::tcp::tcp_response_routes().insert(addr, manager);
        let (mut tcp_peer, _) = listener.accept().await.unwrap();
        SipServer::send_register_response(
            &udp_server,
            addr,
            RegistrationIngress::Udp,
            "SIP/2.0 401 Unauthorized\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf = [0u8; 256];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), udp_peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n])
            .unwrap()
            .starts_with("SIP/2.0 401"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), tcp_peer.read(&mut buf))
                .await
                .is_err()
        );
        crate::sip::transport::tcp::tcp_response_routes().remove(&addr);
        crate::sip::transport::tcp::tcp_response_routes().remove(&dummy);
    }

    #[test]
    fn register_digest_requires_request_uri_and_rejects_unsupported_qop() {
        let username = "device";
        let realm = "realm";
        let password = "password";
        let uri = "sip:platform@example.test";
        let nonce = "issued-nonce";
        let ha1 = format!(
            "{:x}",
            Md5::digest(format!("{username}:{realm}:{password}"))
        );
        let ha2 = format!("{:x}", Md5::digest(format!("REGISTER:{uri}")));
        let response = format!("{:x}", Md5::digest(format!("{ha1}:{nonce}:{ha2}")));
        let auth = format!("Digest username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\"");
        assert!(SipServer::validate_digest(
            &auth, username, password, realm, uri
        ));
        assert!(!SipServer::validate_digest(
            &auth,
            username,
            password,
            realm,
            "sip:other@example.test"
        ));
        assert!(!SipServer::validate_digest(
            &format!("{auth}, qop=invalid"),
            username,
            password,
            realm,
            uri
        ));
        assert!(!SipServer::validate_digest(
            &auth.replace(&format!(", uri=\"{uri}\""), ""),
            username,
            password,
            realm,
            uri
        ));
    }

    #[tokio::test]
    async fn register_rejects_valid_digest_with_unchallenged_nonce() {
        let state = crate::test_support::app_state().await;
        let config = Arc::new(SipConfig::default());
        let manager = Arc::new(DeviceManager::new());
        let pending = Arc::new(PendingRequestManager::new());
        let platform = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let device = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = device.local_addr().unwrap();
        let device_id = "34020000001320000001";
        let uri = "sip:platform@127.0.0.1:5060";
        let nonce = "attacker-chosen-nonce";
        let ha1 = format!(
            "{:x}",
            Md5::digest(format!(
                "{}:{}:{}",
                device_id, config.realm, config.password
            ))
        );
        let ha2 = format!("{:x}", Md5::digest(format!("REGISTER:{}", uri)));
        let digest = format!("{:x}", Md5::digest(format!("{}:{}:{}", ha1, nonce, ha2)));
        let raw = format!("REGISTER {uri} SIP/2.0\r\nVia: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bKtest;rport\r\nFrom: <sip:{device_id}@example.test>;tag=x\r\nTo: <sip:{device_id}@example.test>\r\nCall-ID: fake-nonce-test\r\nCSeq: 1 REGISTER\r\nAuthorization: Digest username=\"{device_id}\", realm=\"{}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{digest}\"\r\nExpires: 3600\r\nContent-Length: 0\r\n\r\n", config.realm);
        let raw = raw.replacen(
            "From:",
            "Via: SIP/2.0/UDP device:5060;branch=z9hG4bKdevice\r\nFrom:",
            1,
        );
        let request = Parser::parse_request(&raw).unwrap();
        SipServer::handle_register(
            request,
            addr,
            RegistrationIngress::Udp,
            &config,
            &manager,
            &state.pool,
            &platform,
            &None,
            &pending,
            None,
        )
        .await
        .unwrap();
        let mut buf = [0u8; 2048];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), device.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n])
            .unwrap()
            .starts_with("SIP/2.0 401"));
        let SipMessage::Response(challenge) = Parser::parse(&buf[..n]).unwrap() else {
            panic!("expected response");
        };
        assert_eq!(challenge.header("via").map(String::as_str), Some(format!("SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bKtest;rport={};received=127.0.0.1, SIP/2.0/UDP device:5060;branch=z9hG4bKdevice", addr.port()).as_str()));
        assert!(manager.get(device_id).await.is_none());
    }

    #[tokio::test]
    async fn register_challenge_binds_source_and_allows_exact_retransmission() {
        let state = crate::test_support::app_state().await;
        let config = Arc::new(SipConfig::default());
        let manager = Arc::new(DeviceManager::new());
        let pending = Arc::new(PendingRequestManager::new());
        let platform = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let device = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = device.local_addr().unwrap();
        let device_id = "34020000001320000001";
        let uri = "sip:platform@127.0.0.1:5060";
        let base = format!("REGISTER {uri} SIP/2.0\r\nVia: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bKtest;rport\r\nFrom: <sip:{device_id}@example.test>;tag=x\r\nTo: <sip:{device_id}@example.test>\r\nCall-ID: nonce-flow-test\r\nX-GB-Ver: 3.0\r\nCSeq: 1 REGISTER\r\nExpires: 3600\r\nContent-Length: 0\r\n\r\n");
        SipServer::handle_register(
            Parser::parse_request(&base).unwrap(),
            addr,
            RegistrationIngress::Udp,
            &config,
            &manager,
            &state.pool,
            &platform,
            &None,
            &pending,
            None,
        )
        .await
        .unwrap();
        let mut buf = [0u8; 4096];
        let (n, _) = device.recv_from(&mut buf).await.unwrap();
        let challenge = Parser::parse_response(std::str::from_utf8(&buf[..n]).unwrap()).unwrap();
        assert_eq!(challenge.status_code(), 401);
        assert_eq!(
            challenge.header("x-gb-ver").map(String::as_str),
            Some("3.0")
        );
        let nonce =
            SipServer::parse_digest_params(challenge.headers.get("www-authenticate").unwrap())
                .remove("nonce")
                .unwrap();
        let ha1 = format!(
            "{:x}",
            Md5::digest(format!(
                "{}:{}:{}",
                device_id, config.realm, config.password
            ))
        );
        let ha2 = format!("{:x}", Md5::digest(format!("REGISTER:{}", uri)));
        let digest = format!("{:x}", Md5::digest(format!("{}:{}:{}", ha1, nonce, ha2)));
        let auth = format!("Digest username=\"{device_id}\", realm=\"{}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{digest}\"", config.realm);
        let mut request = Parser::parse_request(&base).unwrap();
        request.headers.insert("authorization".into(), auth);
        request.headers.insert("cseq".into(), "2 REGISTER".into());
        for _ in 0..2 {
            SipServer::handle_register(
                request.clone(),
                addr,
                RegistrationIngress::Udp,
                &config,
                &manager,
                &state.pool,
                &platform,
                &None,
                &pending,
                None,
            )
            .await
            .unwrap();
            loop {
                let (n, _) =
                    tokio::time::timeout(Duration::from_secs(2), device.recv_from(&mut buf))
                        .await
                        .unwrap()
                        .unwrap();
                let text = std::str::from_utf8(&buf[..n]).unwrap();
                if text.starts_with("SIP/2.0") {
                    assert!(text.starts_with("SIP/2.0 200"));
                    let SipMessage::Response(response) = Parser::parse(&buf[..n]).unwrap() else {
                        panic!("expected REGISTER response");
                    };
                    assert_eq!(response.header("x-gb-ver").map(String::as_str), Some("3.0"));
                    assert_eq!(
                        manager.get(device_id).await.unwrap().gb_version.as_deref(),
                        Some("3.0")
                    );
                    let date = response.header("date").expect("missing REGISTER Date");
                    let parsed =
                        chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H:%M:%S%.3f")
                            .expect("invalid GB28181 REGISTER Date");
                    let beijing_now = chrono::Utc::now().naive_utc() + chrono::Duration::hours(8);
                    assert!((beijing_now - parsed).num_seconds().abs() < 5);
                    break;
                }
            }
        }
        SipServer::handle_register(
            request.clone(),
            attacker.local_addr().unwrap(),
            RegistrationIngress::Udp,
            &config,
            &manager,
            &state.pool,
            &platform,
            &None,
            &pending,
            None,
        )
        .await
        .unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), attacker.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n])
            .unwrap()
            .starts_with("SIP/2.0 401"));
        assert_eq!(manager.get_address(device_id).await, Some(addr));
        assert_eq!(manager.authenticated_address(device_id).await, Some(addr));
        request.headers.insert("cseq".into(), "3 REGISTER".into());
        SipServer::handle_register(
            request,
            addr,
            RegistrationIngress::Udp,
            &config,
            &manager,
            &state.pool,
            &platform,
            &None,
            &pending,
            None,
        )
        .await
        .unwrap();
        loop {
            let (n, _) = tokio::time::timeout(Duration::from_secs(2), device.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let text = std::str::from_utf8(&buf[..n]).unwrap();
            if text.starts_with("SIP/2.0") {
                assert!(text.starts_with("SIP/2.0 401"));
                break;
            }
        }
    }

    #[test]
    fn playback_response_extracts_all_routing_headers_without_splitting_quoted_commas() {
        let response = Parser::parse_response("SIP/2.0 200 OK\r\nContact: \"north, west\" <sip:device@example.test>\r\nm: <sip:backup@example.test>\r\nRecord-Route: <sip:first.example;lr>\r\nRecord-Route: <sip:second.example;lr>\r\nContent-Length: 0\r\n\r\n").unwrap();
        let headers = playback_response_routing_headers(&response).unwrap();
        assert_eq!(
            headers.contacts,
            [
                "\"north, west\" <sip:device@example.test>",
                "<sip:backup@example.test>"
            ]
        );
        assert_eq!(
            headers.record_routes,
            ["<sip:first.example;lr>", "<sip:second.example;lr>"]
        );
        assert!(playback_response_routing_headers(&SipResponse::new(200)).is_none());
    }

    #[tokio::test]
    async fn playback_invite_records_actual_tcp_transport() {
        use tokio::io::AsyncReadExt;
        let _guard = route_lock().lock().await;
        let state = crate::test_support::app_state().await;
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(address).await.unwrap();
        let (_, write) = client.into_split();
        let manager = TcpConnectionManager::new();
        manager.add_connection(address, write).await;
        let dummy: SocketAddr = "[::1]:1".parse().unwrap();
        // Two entries suppress the by-IP fallback for other parallel IPv6 tests;
        // this test still selects its exact address.
        crate::sip::transport::tcp::tcp_response_routes().insert(dummy, manager.clone());
        crate::sip::transport::tcp::tcp_response_routes().insert(address, manager);
        let server = Arc::new(SipServer::new(
            SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *server.socket.write().await = Some(Arc::new(UdpSocket::bind("[::1]:0").await.unwrap()));
        server.device_manager.register("tcp-device", address).await;
        let worker = server.clone();
        let task = tokio::spawn(async move {
            let prepared = worker
                .prepare_playback_invite("tcp-device", "channel")
                .await
                .unwrap();
            worker
                .send_playback_invite_and_wait(
                    prepared,
                    "tcp-device",
                    "channel",
                    "2026-01-01T00:00:00",
                    "2026-01-01T00:01:00",
                    "tcp-stream",
                    30001,
                    30,
                )
                .await
        });
        let (mut remote, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(2), remote.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let call_id = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("Call-ID: "))
            .unwrap()
            .trim()
            .to_string();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let session = server.invite_session_manager.get(&call_id).await.unwrap();
                if session.signaling_transport.as_deref() == Some("tcp")
                    && session.actual_signaling_peer == Some(address)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual TCP transport was not recorded");
        task.abort();
        let _ = task.await;
        crate::sip::transport::tcp::tcp_response_routes().remove(&address);
        crate::sip::transport::tcp::tcp_response_routes().remove(&dummy);
    }

    #[tokio::test]
    async fn startup_restores_journaled_ssrc_before_new_allocations() {
        let state = crate::test_support::app_state().await;
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let mut server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let old = server
            .ssrc_manager
            .try_lease("device", "channel", "playback")
            .unwrap();
        let ssrc = old.ssrc().to_string();
        drop(old);
        let record = crate::db::playback_recovery::RecoveryRecord {
            stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
            stream_id: "restore-stream".into(),
            call_id: "restore-call".into(),
            device_id: "device".into(),
            channel_id: "channel".into(),
            ssrc: ssrc.clone(),
            peer_addr: "127.0.0.1:5060".into(),
            transport: "udp".into(),
            local_tag: Some("local".into()),
            remote_tag: Some("remote".into()),
            media_server_id: "zlm".into(),
            app: "rtp".into(),
            state: "cleanup_pending".into(),
            last_cseq: 1,
            media_port: None,
            created_at: None,
            updated_at: None,
        };
        crate::db::playback_recovery::insert(&state.pool, &record)
            .await
            .unwrap();
        assert_eq!(server.restore_playback_ssrcs().await.unwrap(), 1);
        assert_eq!(server.ssrc_manager.get(&ssrc).unwrap().device_id, "device");
        assert_ne!(
            server
                .ssrc_manager
                .try_lease("new", "channel", "playback")
                .unwrap()
                .ssrc(),
            ssrc
        );
    }

    #[tokio::test]
    async fn startup_quarantines_a_colliding_journaled_ssrc_without_failing() {
        let state = crate::test_support::app_state().await;
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let mut server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let old = server
            .ssrc_manager
            .try_lease("device", "channel", "playback")
            .unwrap();
        let ssrc = old.ssrc().to_string();
        drop(old);
        for id in ["one", "two"] {
            let record = crate::db::playback_recovery::RecoveryRecord {
                stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
                stream_id: id.into(),
                call_id: id.into(),
                device_id: "device".into(),
                channel_id: "channel".into(),
                ssrc: ssrc.clone(),
                peer_addr: "127.0.0.1:5060".into(),
                transport: "udp".into(),
                local_tag: Some("local".into()),
                remote_tag: Some("remote".into()),
                media_server_id: "zlm".into(),
                app: "rtp".into(),
                state: "cleanup_pending".into(),
                last_cseq: 1,
                media_port: None,
                created_at: None,
                updated_at: None,
            };
            crate::db::playback_recovery::insert(&state.pool, &record)
                .await
                .unwrap();
        }
        // 冲突不能让服务起不来：编号仍被隔离一次，两行都留给恢复循环去清理。
        assert_eq!(server.restore_playback_ssrcs().await.unwrap(), 1);
        assert_eq!(server.ssrc_manager.active_count(), 1);
        let fresh = server
            .ssrc_manager
            .try_lease("other", "channel", "playback")
            .unwrap();
        assert_ne!(fresh.ssrc(), ssrc);
    }

    #[tokio::test]
    async fn cancelled_answered_playback_sends_bye_and_cleans_waiter() {
        let state = crate::test_support::app_state().await;
        let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = Arc::new(SipServer::new(
            SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *server.socket.write().await =
            Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        server
            .device_manager
            .register("device", remote.local_addr().unwrap())
            .await;
        let worker = server.clone();
        let task = tokio::spawn(async move {
            let prepared = worker
                .prepare_playback_invite("device", "channel")
                .await
                .unwrap();
            worker
                .send_playback_invite_and_wait(
                    prepared,
                    "device",
                    "channel",
                    "2026-01-01T00:00:00",
                    "2026-01-01T00:01:00",
                    "stream",
                    30001,
                    30,
                )
                .await
        });
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let call_id = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("Call-ID: "))
            .unwrap()
            .trim()
            .to_string();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let current = server.invite_session_manager.get(&call_id).await.unwrap();
                if current.signaling_transport.as_deref() == Some("udp")
                    && current.actual_signaling_peer == Some(remote.local_addr().unwrap())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual transport was not recorded");
        assert!(
            server
                .invite_session_manager
                .mark_answered(&call_id, Some("remote"), None)
                .await
        );
        task.abort();
        let _ = task.await;
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n]).unwrap().starts_with("ACK "));
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n]).unwrap().starts_with("BYE "));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if server.ssrc_manager.active_count() == 0
                    && server.pending_invites.is_empty()
                    && server.media_waiter_manager.active_count() == 0
                    && server.invite_session_manager.total_count().await == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("answered playback cancellation leaked state");
    }

    /// 录像下载与回放走同一条路：设备接受之后、媒体到达之前，恢复日志就已推进到
    /// `active`，记着本地 tag、远端 tag 与实际信令路由 —— 进程若在此后被终止，重启后
    /// 靠这一行重建对话去通知设备。此前下载根本不写日志。
    #[tokio::test]
    async fn a_download_the_device_accepts_is_journaled_before_the_media_arrives() {
        use crate::db::playback_recovery as journal;
        let state = crate::test_support::app_state().await;
        journal::ensure_table(&state.pool).await.unwrap();
        let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = Arc::new(SipServer::new(
            SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *server.socket.write().await =
            Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        server
            .device_manager
            .register("device", remote.local_addr().unwrap())
            .await;
        let prepared = server.prepare_download_invite("device").await.unwrap();
        let ssrc = prepared.ssrc.clone();
        assert!(ssrc.starts_with('2'), "下载 SSRC 的首位是类型域 2：{ssrc}");
        assert!(prepared.call_id.starts_with("download_device_"));
        journal::insert(
            &state.pool,
            &journal::RecoveryRecord {
                stream_type: journal::DOWNLOAD.to_string(),
                stream_id: "download-stream".into(),
                call_id: prepared.call_id.clone(),
                device_id: "device".into(),
                channel_id: "channel".into(),
                ssrc: ssrc.clone(),
                peer_addr: remote.local_addr().unwrap().to_string(),
                transport: "unknown".into(),
                local_tag: Some(prepared.local_tag.clone()),
                remote_tag: None,
                media_server_id: "zlm".into(),
                app: "rtp".into(),
                state: "inviting".into(),
                last_cseq: 1,
                media_port: Some(30001),
                created_at: None,
                updated_at: None,
            },
        )
        .await
        .unwrap();
        let call_id = prepared.call_id.clone();
        let worker = server.clone();
        let task = tokio::spawn(async move {
            worker
                .send_download_invite(
                    prepared,
                    "device",
                    "channel",
                    "2026-01-01T00:00:00",
                    "2026-01-01T00:01:00",
                    "download-stream",
                    30001,
                    30,
                )
                .await
        });

        // 设备收到 INVITE：对话标识与日志里记的一致。
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let invite = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(invite.starts_with("INVITE "), "{invite}");
        assert!(invite.contains(&format!("Call-ID: {call_id}")), "{invite}");
        let from = invite
            .lines()
            .find(|line| line.starts_with("From: "))
            .unwrap();
        assert!(from.contains(";tag="), "{from}");
        assert!(invite.contains("s=Download"), "{invite}");
        let local_tag = from
            .split(";tag=")
            .nth(1)
            .unwrap()
            .trim_end_matches('>')
            .to_string();
        assert_eq!(
            journal::get(&state.pool, "download-stream")
                .await
                .unwrap()
                .unwrap()
                .local_tag
                .as_deref(),
            Some(local_tag.as_str()),
            "INVITE 的 From tag 必须就是日志里记的那个"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let session = server.invite_session_manager.get(&call_id).await.unwrap();
                if session.signaling_transport.as_deref() == Some("udp")
                    && session.actual_signaling_peer == Some(remote.local_addr().unwrap())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual transport was not recorded");

        // 设备接受；此时媒体还没到，调用方仍在等。
        assert!(
            server
                .invite_session_manager
                .mark_answered(&call_id, Some("remote"), None)
                .await
        );
        server
            .pending_invites
            .remove(&call_id)
            .unwrap()
            .1
            .send(SipResponse::new(200))
            .expect("the INVITE was no longer waiting for the device's answer");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if journal::get(&state.pool, "download-stream")
                    .await
                    .unwrap()
                    .is_some_and(|record| record.state == "active")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the journal was not advanced when the device accepted");
        let saved = journal::get(&state.pool, "download-stream")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.stream_type, journal::DOWNLOAD);
        assert_eq!(saved.local_tag.as_deref(), Some(local_tag.as_str()));
        assert_eq!(saved.remote_tag.as_deref(), Some("remote"));
        assert_eq!(saved.ssrc, ssrc);
        assert_eq!(saved.media_port, Some(30001));
        let route = journal::get_observed_route(&state.pool, "download-stream")
            .await
            .unwrap()
            .expect("the actual signalling route was not recorded");
        assert_eq!(route.peer_addr, remote.local_addr().unwrap().to_string());
        assert_eq!(route.transport, "udp");
        assert!(!task.is_finished(), "media has not arrived yet");

        // 媒体到达：调用返回，日志行仍在，直到对话结束。
        assert!(server
            .media_waiter_manager()
            .resolve_by_stream("download-stream", "rtp"));
        assert_eq!(task.await.unwrap().unwrap(), call_id);
        assert_eq!(
            journal::get(&state.pool, "download-stream")
                .await
                .unwrap()
                .unwrap()
                .state,
            "active"
        );

        // 对话结束：日志行随之删除（终结回调此前只认回放）。
        assert!(
            server
                .invite_session_manager
                .mark_answered(&call_id, None, None)
                .await
        );
        server.send_session_bye_by_call_id(&call_id).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while journal::get(&state.pool, "download-stream")
                .await
                .unwrap()
                .is_some()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a finished download left its journal row behind");
    }

    #[tokio::test]
    async fn cancelled_playback_invite_releases_waiters_and_ssrc() {
        let state = crate::test_support::app_state().await;
        let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = Arc::new(SipServer::new(
            SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *server.socket.write().await =
            Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        server
            .device_manager
            .register("device", remote.local_addr().unwrap())
            .await;
        let worker = server.clone();
        let task = tokio::spawn(async move {
            let prepared = worker
                .prepare_playback_invite("device", "channel")
                .await
                .unwrap();
            worker
                .send_playback_invite_and_wait(
                    prepared,
                    "device",
                    "channel",
                    "2026-01-01T00:00:00",
                    "2026-01-01T00:01:00",
                    "stream",
                    30001,
                    30,
                )
                .await
        });
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let call_id = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("Call-ID: "))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(server.ssrc_manager.active_count(), 1);
        assert_eq!(server.media_waiter_manager.active_count(), 1);
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if server.ssrc_manager.active_count() == 0
                    && server.pending_invites.is_empty()
                    && server.media_waiter_manager.active_count() == 0
                    && server.invite_session_manager.total_count().await == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled playback leaked SIP state");
        assert!(server
            .session_manager
            .rejected_context(&call_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn cancelled_cascade_after_answer_sends_bye() {
        let state = crate::test_support::app_state().await;
        let server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        *server.socket.write().await =
            Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        let peer = remote.local_addr().unwrap();
        let call_id = "plat_cancel_answered";
        server
            .session_manager
            .create(call_id, "platform", "channel", "Play")
            .await;
        server
            .session_manager
            .set_invite_context(call_id, "<sip:local>;tag=local".into(), 1, peer)
            .await;
        server
            .session_manager
            .set_invite_via(
                call_id,
                "SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bKtest;rport",
            )
            .await;
        let mut session =
            InviteSession::new(call_id, "platform", "channel", StreamType::Play, peer);
        session.status = InviteSessionStatus::Active;
        session.set_remote_tag("remote");
        server.invite_session_manager.create(session).await;
        let guard = OutboundInviteGuard {
            call_id: call_id.into(),
            sessions: server.session_manager.clone(),
            invites: server.invite_session_manager.clone(),
            pending: server.pending_invites.clone(),
            media_waiter: None,
            socket: server.socket.clone(),
            config: server.config.clone(),
            armed: true,
        };
        drop(guard);
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .expect("ACK missing")
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n]).unwrap().starts_with("ACK "));
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .expect("BYE missing")
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n]).unwrap().starts_with("BYE "));
    }

    #[tokio::test]
    async fn cancelled_cascade_invite_releases_session_and_preserves_late_context() {
        let state = crate::test_support::app_state().await;
        let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let crate::db::Pool::Sqlite(pool) = &state.pool else {
            panic!("test requires sqlite")
        };
        sqlx::query(
            "INSERT INTO gb_platform (server_gb_id, server_ip, server_port) VALUES (?, ?, ?)",
        )
        .bind("cancel-test")
        .bind("127.0.0.1")
        .bind(i64::from(remote.local_addr().unwrap().port()))
        .execute(pool)
        .await
        .unwrap();
        let server = Arc::new(SipServer::new(
            SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *server.socket.write().await =
            Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        let worker = server.clone();
        let task = tokio::spawn(async move {
            worker
                .send_platform_invite_with_timeout(
                    "cancel-test",
                    "channel",
                    30001,
                    "cascade-test-stream",
                    Duration::from_secs(30),
                )
                .await
        });
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let packet = std::str::from_utf8(&buf[..n]).unwrap();
        let call_id = packet
            .lines()
            .find_map(|line| line.strip_prefix("Call-ID: "))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(server.ssrc_manager().active_count(), 1);
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if server.ssrc_manager().active_count() == 0
                    && server.pending_invites.is_empty()
                    && server.invite_session_manager.total_count().await == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled INVITE leaked state");
        assert!(server
            .session_manager
            .rejected_context(&call_id)
            .await
            .is_some());
        assert!(server.session_manager.get(&call_id).await.is_none());
    }

    #[tokio::test]
    async fn cascade_response_after_waiter_closes_is_acked_and_terminated() {
        let state = crate::test_support::app_state().await;
        let server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        // The TCP transport tests register global routes for 127.0.0.1; use a
        // distinct loopback address so their IP fallback cannot steal this UDP.
        let remote = UdpSocket::bind("[::1]:0").await.unwrap();
        let socket = Arc::new(UdpSocket::bind("[::1]:0").await.unwrap());
        let peer = remote.local_addr().unwrap();
        let call_id = "plat_race_test";
        server
            .session_manager
            .create(call_id, "platform", "channel", "Play")
            .await;
        server
            .session_manager
            .set_invite_context(call_id, "<sip:local>;tag=local".into(), 1, peer)
            .await;
        server
            .session_manager
            .set_invite_via(
                call_id,
                "SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bKtest;rport",
            )
            .await;
        let (tx, rx) = oneshot::channel();
        drop(rx);
        server.pending_invites.insert(call_id.into(), tx);
        let mut response = SipResponse::new(200);
        response.headers.insert("call-id".into(), call_id.into());
        response.headers.insert("cseq".into(), "1 INVITE".into());
        response
            .headers
            .insert("to".into(), "<sip:remote>;tag=remote".into());
        let ctx = server.packet_context(socket.clone(), None);
        SipServer::handle_response(response, &ctx).await.unwrap();
        let mut buf = [0u8; 4096];
        let (length, _) =
            tokio::time::timeout(Duration::from_millis(500), remote.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
        assert!(std::str::from_utf8(&buf[..length])
            .unwrap()
            .starts_with("ACK "));
        let (length, _) =
            tokio::time::timeout(Duration::from_millis(500), remote.recv_from(&mut buf))
                .await
                .expect("BYE missing")
                .unwrap();
        assert!(std::str::from_utf8(&buf[..length])
            .unwrap()
            .starts_with("BYE "));
    }

    #[tokio::test]
    async fn cascade_invite_timeout_releases_session_and_ssrc() {
        let state = crate::test_support::app_state().await;
        let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let remote_port = remote.local_addr().unwrap().port();
        let crate::db::Pool::Sqlite(pool) = &state.pool else {
            panic!("test requires sqlite")
        };
        sqlx::query(
            "INSERT INTO gb_platform (server_gb_id, server_ip, server_port) VALUES (?, ?, ?)",
        )
        .bind("cascade-test")
        .bind("127.0.0.1")
        .bind(i64::from(remote_port))
        .execute(pool)
        .await
        .unwrap();
        let server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        *server.socket.write().await =
            Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        let result = server
            .send_platform_invite_with_timeout(
                "cascade-test",
                "channel",
                30001,
                "cascade-test-stream",
                Duration::from_millis(30),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(server.ssrc_manager().active_count(), 0);
        assert!(server.pending_invites.is_empty());
        assert_eq!(server.invite_session_manager.total_count().await, 0);
    }

    #[test]
    fn playback_call_ids_are_unique_for_concurrent_requests() {
        let ids: std::collections::HashSet<_> = std::thread::scope(|scope| {
            (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..1250)
                            .map(|_| new_playback_call_id("device"))
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .flat_map(|thread| thread.join().unwrap())
                .collect()
        });
        assert_eq!(ids.len(), 10000);
        assert!(ids.iter().all(|id| id.starts_with("playback_device_")));
    }

    #[tokio::test]
    async fn playback_control_selects_only_matching_active_dialog() {
        use crate::sip::gb28181::invite_session::{
            InviteSession, InviteSessionManager, InviteSessionStatus, StreamType,
        };
        let manager = InviteSessionManager::new();
        let addr: SocketAddr = "127.0.0.1:15060".parse().unwrap();
        let mut live = InviteSession::new("live-call", "dev", "ch", StreamType::Play, addr);
        live.status = InviteSessionStatus::Active;
        live.set_local_dialog("live-local", 1);
        live.set_remote_tag("live-remote");
        manager.create(live).await;

        assert!(select_playback_dialog(&manager, "dev", "ch", None)
            .await
            .is_err());
        assert!(
            select_playback_dialog(&manager, "dev", "ch", Some("live-call"))
                .await
                .is_err()
        );

        let mut playback =
            InviteSession::new("playback-call", "dev", "ch", StreamType::Playback, addr);
        playback.status = InviteSessionStatus::Active;
        playback.set_local_dialog("playback-local", 1);
        playback.set_remote_tag("playback-remote");
        manager.create(playback).await;

        assert_eq!(
            select_playback_dialog(&manager, "dev", "ch", None)
                .await
                .unwrap()
                .call_id,
            "playback-call"
        );
        assert_eq!(
            select_playback_dialog(&manager, "dev", "ch", Some("playback-call"))
                .await
                .unwrap()
                .call_id,
            "playback-call"
        );
        assert!(
            select_playback_dialog(&manager, "dev", "ch", Some("other-call"))
                .await
                .is_err()
        );
        assert!(
            select_playback_dialog(&manager, "other-dev", "ch", Some("playback-call"))
                .await
                .is_err()
        );
        manager
            .update_status("playback-call", InviteSessionStatus::Terminated)
            .await;
        assert!(select_playback_dialog(&manager, "dev", "ch", None)
            .await
            .is_err());
    }

    /// 对端 tag 只出现在 200 OK 的 `To` 头里。BYE 的 To 头必须带上它，
    /// 否则设备按"对话不存在"（481）处理，不会停止推流。
    #[test]
    fn extract_sip_tag_reads_to_header_tag() {
        assert_eq!(
            extract_sip_tag("<sip:34020000001320000001@10.0.0.9:5060>;tag=abc123"),
            Some("abc123".to_string())
        );
        // 参数名大小写不敏感
        assert_eq!(
            extract_sip_tag("<sip:a@b:5060>;TAG=xyz"),
            Some("xyz".to_string())
        );
        // 值可以带引号
        assert_eq!(
            extract_sip_tag("<sip:a@b:5060>;tag=\"q-1\""),
            Some("q-1".to_string())
        );
        // 多参数：tag 不一定在第一个
        assert_eq!(
            extract_sip_tag("<sip:a@b:5060>;foo=bar;tag=t9;baz=1"),
            Some("t9".to_string())
        );
        // 首个 200 OK 之前 / 没有 tag
        assert_eq!(extract_sip_tag("<sip:a@b:5060>"), None);
        assert_eq!(extract_sip_tag("<sip:a@b:5060>;tag="), None);
        assert_eq!(extract_sip_tag(""), None);
    }

    /// BYE 的 CSeq 必须严格大于 INVITE 的 CSeq（RFC 3261 §12.2.1.1）。
    /// 此前硬编码 `BYE 1`，与 `INVITE 1` 相等 —— 设备按乱序请求拒绝。
    #[test]
    fn bye_cseq_is_strictly_greater_than_invite_cseq() {
        use crate::sip::gb28181::invite_session::{InviteSession, StreamType};
        let addr: SocketAddr = "127.0.0.1:5060".parse().unwrap();
        let mut s = InviteSession::new(
            "play_dev_ch",
            "34020000001320000001",
            "34020000001320000002",
            StreamType::Play,
            addr,
        );
        assert_eq!(s.invite_cseq, 1, "默认 INVITE CSeq");
        assert_eq!(s.bye_cseq(), 2);
        s.set_local_dialog("tag-local", 7);
        assert_eq!(s.bye_cseq(), 8);
        // 极端值不应溢出 panic
        s.set_local_dialog("tag-local", u32::MAX);
        assert_eq!(s.bye_cseq(), u32::MAX);
    }

    /// 出站对话登记时记下平台为它打开的收流端口：超时回调靠它分辨新旧对话。
    #[tokio::test]
    async fn outbound_dialogs_remember_the_port_opened_for_them() {
        use crate::sip::gb28181::invite_session::StreamType;
        let state = crate::test_support::app_state().await;
        let server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let addr: SocketAddr = "10.1.2.3:5060".parse().unwrap();
        for (index, stream_type) in [StreamType::Play, StreamType::Playback, StreamType::Download]
            .into_iter()
            .enumerate()
        {
            let call_id = format!("outbound-{index}");
            let port = 30000 + index as u16;
            server
                .register_outbound_invite(
                    &call_id,
                    "dev",
                    "ch",
                    stream_type,
                    addr,
                    "local-tag",
                    1,
                    port,
                    None,
                    None,
                )
                .await;
            assert_eq!(
                server
                    .invite_session_manager()
                    .get(&call_id)
                    .await
                    .unwrap()
                    .rtp_port,
                Some(port),
                "{call_id}"
            );
        }
    }

    /// 本地 tag / 对端 tag / 应答 SDP 三者互相独立，不能串味。
    #[test]
    fn invite_session_dialog_fields_are_independent() {
        use crate::sip::gb28181::invite_session::{InviteSession, StreamType};
        let addr: SocketAddr = "10.1.2.3:5060".parse().unwrap();
        let mut s = InviteSession::new("play_dev_ch", "dev", "ch", StreamType::Playback, addr);
        s.set_local_dialog("local-tag", 3);
        s.set_remote_tag("remote-tag");
        s.set_sdp_response("v=0\r\nm=video 11001 RTP/AVP 96\r\n");
        assert_eq!(s.local_tag.as_deref(), Some("local-tag"));
        assert_eq!(s.remote_tag.as_deref(), Some("remote-tag"));
        assert_eq!(
            s.sdp_response.as_deref(),
            Some("v=0\r\nm=video 11001 RTP/AVP 96\r\n")
        );
        // 应答 SDP 不得覆盖请求侧信息
        assert!(s.sdp_request.is_none());
        assert_eq!(s.media_port, 0);
    }

    #[tokio::test]
    async fn mark_answered_backfills_tags_and_activates() {
        use crate::sip::gb28181::invite_session::{
            InviteSession, InviteSessionManager, InviteSessionStatus, StreamType,
        };
        let mgr = InviteSessionManager::new();
        let addr: SocketAddr = "10.1.2.3:5060".parse().unwrap();
        let mut s = InviteSession::new("play_1", "dev", "ch", StreamType::Play, addr);
        s.set_local_dialog("local-tag", 1);
        mgr.create(s).await;

        assert!(mgr.get("play_1").await.unwrap().remote_tag.is_none());
        assert!(
            mgr.mark_answered("play_1", Some("remote-tag"), Some("v=0\r\n"))
                .await
        );
        let got = mgr.get("play_1").await.unwrap();
        assert_eq!(got.remote_tag.as_deref(), Some("remote-tag"));
        assert_eq!(got.sdp_response.as_deref(), Some("v=0\r\n"));
        assert_eq!(got.status, InviteSessionStatus::Active);
        assert_eq!(got.bye_cseq(), 2);

        // 未知 call_id 不应 panic，也不能凭空建会话
        assert!(!mgr.mark_answered("nope", Some("t"), None).await);
        // 空 tag 不应覆盖已有值
        assert!(mgr.mark_answered("play_1", Some(""), None).await);
        assert_eq!(
            mgr.get("play_1").await.unwrap().remote_tag.as_deref(),
            Some("remote-tag")
        );
    }

    /// 出站会话必须能被 `send_session_bye` 的查询找到 ——
    /// 这正是 `/api/play/stop` 此前"只关 ZLM 端口、不发 BYE"的根因。
    #[tokio::test]
    async fn outbound_session_is_visible_to_session_bye_lookup() {
        use crate::sip::gb28181::invite_session::{
            InviteSession, InviteSessionManager, InviteSessionStatus, StreamType,
        };
        let mgr = InviteSessionManager::new();
        let addr: SocketAddr = "10.1.2.3:5060".parse().unwrap();
        let mut s = InviteSession::new("play_dev_ch", "dev", "ch", StreamType::Play, addr);
        s.set_local_dialog("lt", 1);
        s.set_zlm_stream("dev_ch", "rtp");
        mgr.create(s).await;

        let found = mgr.get_by_device_channel("dev", "ch").await;
        assert!(found.is_some(), "出站会话必须能被按 device/channel 查到");
        assert_eq!(found.unwrap().zlm_stream_id.as_deref(), Some("dev_ch"));

        // 终止后不再被查到（避免 BYE 重复发送 / 影响新的拉流）
        mgr.update_status("play_dev_ch", InviteSessionStatus::Terminated)
            .await;
        assert!(mgr.get_by_device_channel("dev", "ch").await.is_none());
    }

    /// 播放中途才知道 ZLM 流名，要能回填（BYE 时用它关收流端口）。
    #[tokio::test]
    async fn live_invite_is_bound_to_zlm_stream_before_send() {
        let state = crate::test_support::app_state().await;
        let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = Arc::new(SipServer::new(
            SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *server.socket.write().await =
            Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        server
            .device_manager
            .register("device", remote.local_addr().unwrap())
            .await;
        let worker = server.clone();
        let task = tokio::spawn(async move {
            worker
                .send_play_invite_and_wait_media(
                    "device",
                    "channel",
                    30001,
                    "device_channel",
                    None,
                    10,
                    "UDP",
                )
                .await
        });
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let call_id = std::str::from_utf8(&buf[..n])
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("Call-ID: "))
            .unwrap()
            .trim();
        let session = server
            .invite_session_manager
            .get_by_zlm_stream_id("device_channel")
            .await
            .expect("live session must be discoverable by ZLM stream before the device replies");
        assert_eq!(session.call_id, call_id);
        task.abort();
    }

    /// 播放中途才知道 ZLM 流名，要能回填（BYE 时用它关收流端口）。
    #[tokio::test]
    async fn zlm_stream_backfill_by_device_channel() {
        use crate::sip::gb28181::invite_session::{
            InviteSession, InviteSessionManager, StreamType,
        };
        let mgr = InviteSessionManager::new();
        let addr: SocketAddr = "10.1.2.3:5060".parse().unwrap();
        let s = InviteSession::new("playback_1", "dev", "ch", StreamType::Playback, addr);
        mgr.create(s).await;

        assert!(
            mgr.set_zlm_stream_by_device_channel("dev", "ch", "dev_ch", "rtp")
                .await
        );
        let got = mgr.get("playback_1").await.unwrap();
        assert_eq!(got.zlm_stream_id.as_deref(), Some("dev_ch"));
        assert_eq!(got.zlm_app, "rtp");
        // 未知设备不应创建/修改任何东西
        assert!(
            !mgr.set_zlm_stream_by_device_channel("other", "ch", "x", "rtp")
                .await
        );
    }

    /// 同一通道的不同业务会话必须按类型和流标识精确定位，不能依赖 HashMap 遍历顺序。
    #[tokio::test]
    async fn precise_invite_session_lookup_excludes_other_stream_types() {
        use crate::sip::gb28181::invite_session::{
            InviteSession, InviteSessionManager, InviteSessionStatus, StreamType,
        };
        use chrono::{Duration, Utc};

        let mgr = InviteSessionManager::new();
        let addr: SocketAddr = "10.1.2.3:5060".parse().unwrap();
        let now = Utc::now();

        let mut old_live = InviteSession::new("play_old", "dev", "ch", StreamType::Play, addr);
        old_live.created_at = now - Duration::seconds(2);
        mgr.create(old_live).await;

        let mut playback =
            InviteSession::new("playback_1", "dev", "ch", StreamType::Playback, addr);
        playback.created_at = now - Duration::seconds(1);
        mgr.create(playback).await;

        let mut live = InviteSession::new("play_new", "dev", "ch", StreamType::Play, addr);
        live.created_at = now;
        mgr.create(live).await;

        mgr.update_status("play_old", InviteSessionStatus::Terminated)
            .await;
        assert!(
            mgr.set_zlm_stream_by_call_id("play_new", "live_stream", "rtp")
                .await
        );
        assert!(
            mgr.set_zlm_stream_by_call_id("playback_1", "playback_stream", "rtp")
                .await
        );

        assert_eq!(
            mgr.get_latest_by_device_channel_type("dev", "ch", StreamType::Play)
                .await
                .unwrap()
                .call_id,
            "play_new"
        );
        assert_eq!(
            mgr.get_latest_by_device_channel_type("dev", "ch", StreamType::Playback)
                .await
                .unwrap()
                .call_id,
            "playback_1"
        );
        assert_eq!(
            mgr.get_by_zlm_stream_id("live_stream")
                .await
                .unwrap()
                .call_id,
            "play_new"
        );
    }

    /// 设备主动结束对话后，这条回放的日志行必须跟着删除；否则它会在下次重启时
    /// 被当成未结束的回放，一直占着 SSRC 并出现在恢复列表里。
    /// 下载的媒体丢了、BYE 又发不出去：与回放一样把日志行标成待清理，恢复列表才能按
    /// 原 Call-ID 重试。此前只有回放这么做，下载的行会一直停在 `active`。
    /// 设备接受了下载 INVITE，媒体却被拒，BYE 又发不出去（发送 socket 没了）：对话与
    /// 日志行都保留，行标成待清理，恢复列表能按原 Call-ID 重试。
    #[tokio::test]
    async fn a_rejected_download_whose_bye_cannot_be_sent_is_left_for_retry() {
        use crate::db::playback_recovery as journal;
        let state = crate::test_support::app_state().await;
        journal::ensure_table(&state.pool).await.unwrap();
        let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = Arc::new(SipServer::new(
            SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *server.socket.write().await =
            Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        server
            .device_manager
            .register("device", remote.local_addr().unwrap())
            .await;
        let prepared = server.prepare_download_invite("device").await.unwrap();
        let call_id = prepared.call_id.clone();
        journal::insert(
            &state.pool,
            &journal::RecoveryRecord {
                stream_type: journal::DOWNLOAD.to_string(),
                stream_id: "rejected-download".into(),
                call_id: call_id.clone(),
                device_id: "device".into(),
                channel_id: "channel".into(),
                ssrc: prepared.ssrc.clone(),
                peer_addr: remote.local_addr().unwrap().to_string(),
                transport: "unknown".into(),
                local_tag: Some(prepared.local_tag.clone()),
                remote_tag: None,
                media_server_id: "zlm".into(),
                app: "rtp".into(),
                state: "inviting".into(),
                last_cseq: 1,
                media_port: Some(30001),
                created_at: None,
                updated_at: None,
            },
        )
        .await
        .unwrap();
        let worker = server.clone();
        let task = tokio::spawn(async move {
            worker
                .send_download_invite(
                    prepared,
                    "device",
                    "channel",
                    "2026-01-01T00:00:00",
                    "2026-01-01T00:01:00",
                    "rejected-download",
                    30001,
                    30,
                )
                .await
        });
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), remote.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let invite = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(invite.contains(&format!("Call-ID: {call_id}")), "{invite}");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if server
                    .invite_session_manager
                    .get(&call_id)
                    .await
                    .is_some_and(|session| session.signaling_transport.is_some())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual transport was not recorded");
        // 设备接受，随后拒绝提供媒体。
        assert!(
            server
                .invite_session_manager
                .mark_answered(&call_id, Some("remote"), None)
                .await
        );
        server
            .pending_invites
            .remove(&call_id)
            .unwrap()
            .1
            .send(SipResponse::new(200))
            .expect("the INVITE was no longer waiting for the device's answer");
        tokio::time::timeout(Duration::from_secs(2), async {
            while journal::get(&state.pool, "rejected-download")
                .await
                .unwrap()
                .is_none_or(|record| record.state != "active")
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the journal was not advanced when the device accepted");
        // 发送 socket 没了：BYE 发不出去。
        *server.socket.write().await = None;
        assert!(server
            .media_waiter_manager()
            .reject_by_call_id(&call_id, 486, "busy here"));
        assert!(task.await.unwrap().is_err());
        let saved = journal::get(&state.pool, "rejected-download")
            .await
            .unwrap()
            .expect("the journal row is kept for retry");
        assert_eq!(saved.state, "cleanup_pending");
        assert_eq!(saved.remote_tag.as_deref(), Some("remote"));
        assert!(
            server
                .invite_session_manager
                .get(&call_id)
                .await
                .is_some_and(|session| session.is_active()),
            "the dialog is kept for retry"
        );
    }

    #[tokio::test]
    async fn download_media_loss_whose_bye_cannot_be_sent_is_left_for_retry() {
        use crate::db::playback_recovery as journal;
        let state = crate::test_support::app_state().await;
        journal::ensure_table(&state.pool).await.unwrap();
        // 没有 socket：BYE 发不出去。
        let server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let mut session = InviteSession::new(
            "download-call",
            "device",
            "channel",
            StreamType::Download,
            "127.0.0.1:15060".parse().unwrap(),
        );
        session.status = InviteSessionStatus::Active;
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        session.set_zlm_stream("download-stream", "rtp");
        server.invite_session_manager.create(session).await;
        let mut record = journal::RecoveryRecord {
            stream_type: journal::DOWNLOAD.to_string(),
            stream_id: "download-stream".into(),
            call_id: "download-call".into(),
            device_id: "device".into(),
            channel_id: "channel".into(),
            ssrc: "2000000001".into(),
            peer_addr: "127.0.0.1:15060".into(),
            transport: "udp".into(),
            local_tag: Some("local".into()),
            remote_tag: Some("remote".into()),
            media_server_id: "zlm".into(),
            app: "rtp".into(),
            state: "active".into(),
            last_cseq: 1,
            media_port: Some(30001),
            created_at: None,
            updated_at: None,
        };
        journal::insert(&state.pool, &record).await.unwrap();

        assert!(server
            .end_dialog_for_media_loss("download-call", "download-stream", StreamType::Download)
            .await
            .is_err());
        record.state = "cleanup_pending".into();
        assert_eq!(
            journal::get(&state.pool, "download-stream")
                .await
                .unwrap()
                .unwrap()
                .state,
            "cleanup_pending"
        );
        assert!(
            server
                .invite_session_manager
                .get("download-call")
                .await
                .is_some_and(|session| session.is_active()),
            "the dialog is handed back for retry"
        );
    }

    #[tokio::test]
    async fn device_bye_ends_the_playback_journal_row() {
        let state = crate::test_support::app_state().await;
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let server = SipServer::new(SipConfig::default(), state.pool.clone(), None);
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let lease = server
            .ssrc_manager
            .try_lease("device", "channel", "playback")
            .unwrap();
        let ssrc = lease.ssrc().to_string();
        let mut session = InviteSession::new(
            "playback-call",
            "device",
            "channel",
            StreamType::Playback,
            peer.local_addr().unwrap(),
        );
        session.set_zlm_stream("playback-stream", "rtp");
        session.status = InviteSessionStatus::Active;
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        session.ssrc = Some(ssrc.clone());
        server
            .invite_session_manager
            .create_owned(session, lease)
            .await;
        crate::db::playback_recovery::insert(
            &state.pool,
            &crate::db::playback_recovery::RecoveryRecord {
                stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
                stream_id: "playback-stream".into(),
                call_id: "playback-call".into(),
                device_id: "device".into(),
                channel_id: "channel".into(),
                ssrc: ssrc.clone(),
                peer_addr: peer.local_addr().unwrap().to_string(),
                transport: "udp".into(),
                local_tag: Some("local".into()),
                remote_tag: Some("remote".into()),
                media_server_id: "zlm".into(),
                app: "rtp".into(),
                state: "active".into(),
                last_cseq: 1,
                media_port: None,
                created_at: None,
                updated_at: None,
            },
        )
        .await
        .unwrap();
        let raw = format!("BYE sip:platform@127.0.0.1 SIP/2.0\r\nVia: SIP/2.0/UDP {};branch=z9hG4bKbye;rport\r\nFrom: <sip:device@localhost>;tag=remote\r\nTo: <sip:platform@localhost>;tag=local\r\nCall-ID: playback-call\r\nCSeq: 1 BYE\r\nContent-Length: 0\r\n\r\n", peer.local_addr().unwrap());
        let SipMessage::Request(req) = Parser::parse(raw.as_bytes()).unwrap() else {
            panic!("expected request")
        };
        SipServer::handle_bye(
            req,
            &server.session_manager,
            &server.invite_session_manager,
            &server.talk_manager,
            &server.zlm_client,
            &socket,
            peer.local_addr().unwrap(),
            &server.send_rtp_manager,
        )
        .await
        .unwrap();
        // 日志行由会话结束时的回调异步收尾。
        tokio::time::timeout(Duration::from_secs(2), async {
            while crate::db::playback_recovery::get(&state.pool, "playback-stream")
                .await
                .unwrap()
                .is_some()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("设备结束对话后日志行应被删除");
        // 对话结束，SSRC 不再被占住。
        assert!(server.ssrc_manager.get(&ssrc).is_none());
    }
}

#[cfg(test)]
mod playback_control_tests {
    use super::*;
    use crate::sip::gb28181::pending_request::PendingRequestManager;
    use crate::sip::gb28181::ResponseRouter;
    use std::sync::Arc;

    /// GB28181 RecordInfo 响应单包解析
    #[test]
    fn parse_record_info_response_extracts_items() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>RecordInfo</CmdType>
<SN>1</SN>
<DeviceID>34020000001320000001</DeviceID>
<Name>channel1</Name>
<SumNum>1</SumNum>
<RecordList Num="1">
<Item>
<DeviceID>34020000001320000002</DeviceID>
<Name>seg-1</Name>
<FilePath>/record/seg-1.mp4</FilePath>
<Address>192.168.1.10</Address>
<StartTime>2026-06-10T10:00:00</StartTime>
<EndTime>2026-06-10T10:30:00</EndTime>
<Secrecy>0</Secrecy>
<Type>time</Type>
</Item>
</RecordList>
</Response>"#;
        let items = parse_record_info_items(xml);
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.device_id.as_deref(), Some("34020000001320000002"));
        assert_eq!(item.name.as_deref(), Some("seg-1"));
        assert_eq!(item.file_path.as_deref(), Some("/record/seg-1.mp4"));
        assert_eq!(item.start_time.as_deref(), Some("2026-06-10T10:00:00"));
        assert_eq!(item.end_time.as_deref(), Some("2026-06-10T10:30:00"));
    }

    /// 多包 RecordInfo 聚合：3 包分片合并后含全部 5 条 Item
    #[test]
    fn parse_record_info_response_merges_multi_packet() {
        let page1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>RecordInfo</CmdType>
<SN>1</SN>
<DeviceID>34020000001320000001</DeviceID>
<SumNum>3</SumNum>
<RecordList>
<Item><DeviceID>ch1</DeviceID><Name>seg-1</Name><FilePath>/r/1.mp4</FilePath></Item>
<Item><DeviceID>ch1</DeviceID><Name>seg-2</Name><FilePath>/r/2.mp4</FilePath></Item>
</RecordList>
</Response>"#;
        let page2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>RecordInfo</CmdType>
<SN>1</SN>
<SumNum>3</SumNum>
<RecordList>
<Item><DeviceID>ch1</DeviceID><Name>seg-3</Name><FilePath>/r/3.mp4</FilePath></Item>
</RecordList>
</Response>"#;
        let page3 = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>RecordInfo</CmdType>
<SN>1</SN>
<SumNum>3</SumNum>
<RecordList>
<Item><DeviceID>ch1</DeviceID><Name>seg-4</Name><FilePath>/r/4.mp4</FilePath></Item>
<Item><DeviceID>ch1</DeviceID><Name>seg-5</Name><FilePath>/r/5.mp4</FilePath></Item>
</RecordList>
</Response>"#;

        let mut buffer = String::new();
        let mut packet_count = 0;
        let router = ResponseRouter::new(Arc::new(PendingRequestManager::new()));
        assert!(!router.accumulate_record_info("c1", page1, &mut buffer, &mut packet_count, 3));
        assert!(!router.accumulate_record_info("c1", page2, &mut buffer, &mut packet_count, 3));
        assert!(router.accumulate_record_info("c1", page3, &mut buffer, &mut packet_count, 3));
        assert_eq!(packet_count, 3);

        let items = parse_record_info_items(&buffer);
        assert_eq!(items.len(), 5);
        let names: Vec<&str> = items.iter().filter_map(|i| i.name.as_deref()).collect();
        assert_eq!(names, vec!["seg-1", "seg-2", "seg-3", "seg-4", "seg-5"]);
    }

    /// 空 RecordList 解析返回 0 items，不 panic
    #[test]
    fn parse_record_info_response_handles_empty_record_list() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>RecordInfo</CmdType>
<SN>1</SN>
<DeviceID>34020000001320000001</DeviceID>
<SumNum>0</SumNum>
<RecordList></RecordList>
</Response>"#;
        let items = parse_record_info_items(xml);
        assert!(items.is_empty());
    }

    #[test]
    fn download_ssrc_uses_type_domain_and_sequence() {
        let ssrc = build_download_ssrc("34020000001320000001");
        // 类型位 "2" + 域标识 "20000"(SIP 域第 4~8 位) + 序号 "0001" = 10 位
        assert_eq!(ssrc.len(), 10);
        assert!(ssrc.starts_with('2'));
        assert_eq!(ssrc, "2200000001");
        // RTP 头只有 32 位，SSRC 必须能被 u32 表示
        assert!(ssrc.parse::<u32>().is_ok(), "{ssrc} 超出 u32");
    }

    /// 四种类型位的 SSRC 都必须落进 u32：类型位 `4`（对讲/广播）用
    /// 「设备号前 9 位」会得到 4340200000 > u32::MAX，RTP 装不下，
    /// 导致 `y=` 与实际 RTP 包 SSRC 不一致。
    #[test]
    fn all_ssrc_types_fit_in_u32() {
        for device in [
            "34020000001320000001",
            "34020000002000000001",
            "34020000001310000099",
        ] {
            for (prefix, _name) in [(0u8, "play"), (1, "playback"), (2, "download"), (4, "talk")] {
                let ssrc = build_ssrc(prefix, device);
                assert_eq!(ssrc.len(), 10, "{device} prefix={prefix} -> {ssrc}");
                // 必须能解析成 u32（SSRC 就是 10 位十进制数）—— 解析失败直接 panic。
                ssrc.parse::<u32>()
                    .unwrap_or_else(|_| panic!("{device} prefix={prefix} -> {ssrc} 不是合法 u32"));
            }
        }
    }

    #[test]
    fn download_ssrc_handles_short_device_id() {
        let ssrc = build_download_ssrc("123");
        assert_eq!(ssrc.len(), 10);
        assert!(ssrc.parse::<u32>().is_ok(), "{ssrc}");
    }

    /// Subject 的形态固定为：`<通道编码>:<SSRC>,<本级编码>:0`。
    ///
    /// 此前是 `<本级>:<通道>,<本级>:<ssrc>` —— 前两段与国标示例都不同。
    #[test]
    fn download_subject_format_matches_reference() {
        let subject = build_download_subject("34020000002000000001", "34020000001320000002");
        let parts: Vec<&str> = subject.split(',').collect();
        assert_eq!(parts.len(), 2, "{subject}");
        // 第 1 段：通道编码 : SSRC
        let (first_id, ssrc) = parts[0].split_once(':').unwrap();
        assert_eq!(first_id, "34020000001320000002");
        assert_eq!(ssrc, build_download_ssrc("34020000002000000001"));
        // 第 2 段：本级编码 : 0
        let (local, tail) = parts[1].split_once(':').unwrap();
        assert_eq!(local, "34020000002000000001");
        assert_eq!(tail, "0");
    }

    /// 设备侧/平台侧 Subject 的唯一构造器：形态固定为
    /// `<通道编码>:<SSRC>,<本级编码>:0`（平台侧为 `<本级>:<SSRC>,<通道>:0`）。
    #[test]
    fn invite_subject_builders_have_fixed_shape() {
        let dev = build_device_invite_subject(
            "34020000001320000002",
            "0100000001",
            "34020000002000000001",
        );
        assert_eq!(
            dev,
            "34020000001320000002:0100000001,34020000002000000001:0"
        );
        let plat = build_platform_invite_subject(
            "34020000002000000001",
            "0100000001",
            "34020000001320000002",
        );
        assert_eq!(
            plat,
            "34020000002000000001:0100000001,34020000001320000002:0"
        );
        // 两段、四个字段、末字段恒为 0
        for s in [&dev, &plat] {
            let parts: Vec<&str> = s.split(',').collect();
            assert_eq!(parts.len(), 2);
            assert!(parts[1].ends_with(":0"), "{s}");
            assert!(parts[0].contains(':'), "{s}");
        }
    }

    #[test]
    fn build_pause_xml_uses_simple_play_back_cmd() {
        let xml = build_playback_control_xml(
            &PlaybackControlCmd::Pause,
            "34020000001320000001",
            "34020000001320000002",
            42,
        );
        assert!(xml.contains("<CmdType>DeviceControl</CmdType>"));
        assert!(xml.contains("<PlayBackCmd>Pause</PlayBackCmd>"));
        assert!(xml.contains("<ChannelID>34020000001320000002</ChannelID>"));
        assert!(xml.contains("<DeviceID>34020000001320000001</DeviceID>"));
        assert!(xml.contains("<SN>42</SN>"));
        // 简单命令不应含 SeekTime / Scale
        assert!(!xml.contains("SeekTime"));
        assert!(!xml.contains("<Scale>"));
    }

    #[test]
    fn build_resume_xml_uses_simple_play_back_cmd() {
        let xml = build_playback_control_xml(&PlaybackControlCmd::Resume, "dev1", "ch1", 7);
        assert!(xml.contains("<PlayBackCmd>Resume</PlayBackCmd>"));
        assert!(!xml.contains("SeekTime"));
        assert!(!xml.contains("<Scale>"));
    }

    #[test]
    fn build_seek_xml_includes_seek_time() {
        let xml = build_playback_control_xml(
            &PlaybackControlCmd::Seek {
                seek_time: "2026-06-10T10:00:00".to_string(),
            },
            "dev1",
            "ch1",
            99,
        );
        assert!(xml.contains("<PlayBackCmd>Seek</PlayBackCmd>"));
        assert!(xml.contains("<SeekTime>2026-06-10T10:00:00</SeekTime>"));
        // 简单命令字段不能混入
        assert!(!xml.contains("<PlayBackCmd>Pause</PlayBackCmd>"));
    }

    #[test]
    fn build_scale_xml_uses_scale_tag() {
        let xml =
            build_playback_control_xml(&PlaybackControlCmd::Scale { speed: 2.0 }, "dev1", "ch1", 1);
        assert!(xml.contains("<PlayBackCmd>Scale</PlayBackCmd>"));
        assert!(xml.contains("<Scale>2</Scale>"));
    }
}

#[cfg(test)]
mod upstream_message_tests {
    use super::*;
    use crate::db::DeviceChannel;

    #[tokio::test]
    async fn upstream_catalog_queries_publish_only_assigned_channels() {
        use crate::db::platform_channel;

        let state = crate::test_support::app_state().await;
        let assigned_id: i32 = crate::dispatch!(&state.pool, |pool| {
            sqlx::query_scalar("INSERT INTO gb_device_channel (device_id, gb_device_id, name, create_time, update_time, data_type, data_device_id) VALUES ('camera', 'assigned', 'Original', '2026-12-02', '2026-12-02', 0, 0) RETURNING id")
                .fetch_one(pool)
        })
        .unwrap();
        let _: i32 = crate::dispatch!(&state.pool, |pool| {
            sqlx::query_scalar("INSERT INTO gb_device_channel (device_id, gb_device_id, name, create_time, update_time, data_type, data_device_id) VALUES ('camera', 'unassigned', 'Unassigned', '2026-12-02', '2026-12-02', 0, 0) RETURNING id")
                .fetch_one(pool)
        })
        .unwrap();
        platform_channel::add(&state.pool, 1, i64::from(assigned_id))
            .await
            .unwrap();
        let channels = db_device::list_platform_catalog_channels(&state.pool, 1)
            .await
            .unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].gb_device_id.as_deref(), Some("assigned"));
        let id: i64 = crate::dispatch!(&state.pool, |pool| {
            sqlx::query_scalar("SELECT id FROM gb_platform_channel WHERE platform_id = 1")
                .fetch_one(pool)
        })
        .unwrap();
        platform_channel::update(&state.pool, id, Some("Custom & name"), None)
            .await
            .unwrap();
        let channels = db_device::list_platform_catalog_channels(&state.pool, 1)
            .await
            .unwrap();
        assert_eq!(channels[0].name.as_deref(), Some("Custom & name"));
        let notify = build_upstream_catalog_notify(1, "platform", 101, &channels);
        assert!(notify.contains("<SumNum>101</SumNum>"));
        assert!(notify.contains(r#"<DeviceList Num="1">"#));
        assert!(notify.contains("<Name>Custom &amp; name</Name>"));
        assert!(db_device::list_platform_catalog_channels(&state.pool, 2)
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn upstream_catalog_pages_fit_udp_budget_and_retain_order() {
        let channels: Vec<_> = (0..75)
            .map(|index| DeviceChannel {
                gb_device_id: Some(format!("340200000013100{index:05}")),
                name: Some("目录".repeat(100)),
                ..Default::default()
            })
            .collect();
        let pages = upstream_catalog_pages(&channels, |page| {
            build_upstream_catalog_response_page("778", "local", channels.len(), page)
        })
        .unwrap();
        assert!(pages.len() > channels.len().div_ceil(32));
        for page in &pages {
            assert!(page.len() <= UPSTREAM_CATALOG_UDP_BODY_LIMIT);
            assert!(page.contains("<SN>778</SN><DeviceID>local</DeviceID><SumNum>75</SumNum>"));
        }
        let published_ids: Vec<_> = pages
            .iter()
            .flat_map(|page| page.split("<Item><DeviceID>").skip(1))
            .map(|item| item.split_once("</DeviceID>").unwrap().0)
            .collect();
        let expected_ids: Vec<_> = channels
            .iter()
            .map(|channel| channel.gb_device_id.as_deref().unwrap())
            .collect();
        assert_eq!(published_ids, expected_ids);
    }

    /// Catalog response uses our local GB-ID as DeviceID, SumNum matches channels len
    #[test]
    fn test_upstream_catalog_response_uses_local_device_id_and_sumnum() {
        let xml = build_upstream_catalog_response("12345", "34020000002000000001", &[]);
        assert!(xml.contains("<DeviceID>34020000002000000001</DeviceID>"));
        assert!(xml.contains("<SN>12345</SN>"));
        assert!(xml.contains("<CmdType>Catalog</CmdType>"));
        assert!(xml.contains("<SumNum>0</SumNum>"));
        assert!(xml.contains(r#"<DeviceList Num="0">"#));
    }

    /// Catalog response with one channel renders that channel as Item
    #[test]
    fn test_upstream_catalog_response_renders_single_channel() {
        let ch = DeviceChannel {
            id: 1,
            device_id: Some("34020000002000000001".to_string()),
            name: Some("Cam 1".to_string()),
            manufacturer: None,
            model: None,
            owner: None,
            civil_code: None,
            address: None,
            parental: None,
            gb_parental: None,
            point_type: None,
            install_time: None,
            contact_info: None,
            record_save_days: None,
            parent_id: Some("34020000002000000001".to_string()),
            gb_device_id: Some("34020000002000000002".to_string()),
            status: Some("ON".to_string()),
            longitude: None,
            latitude: None,
            ptz_type: None,
            create_time: None,
            update_time: None,
            sub_count: Some(0),
            stream_id: None,
            has_audio: Some(true),
            stream_identification: None,
            channel_type: None,
            map_level: None,
            gb_name: None,
            gb_manufacturer: None,
            gb_model: None,
            gb_civil_code: None,
            gb_address: None,
            gb_status: None,
            gb_longitude: None,
            gb_latitude: None,
            record_plan_id: None,
            secrecy: None,
            gb_secrecy: None,
        };
        let xml = build_upstream_catalog_response("99", "34020000002000000001", &[ch]);
        assert!(xml.contains("<SumNum>1</SumNum>"));
        assert!(xml.contains(r#"<DeviceList Num="1">"#));
        assert!(xml.contains("<DeviceID>34020000002000000002</DeviceID>"));
        assert!(xml.contains("<Name>Cam 1</Name>"));
        assert!(xml.contains("<Status>ON</Status>"));
        assert!(xml.contains("<ParentID>34020000002000000001</ParentID>"));
        assert!(xml.contains("<Online>true</Online>"));
        assert!(xml.contains("<HasAudio>true</HasAudio>"));
    }

    /// Catalog response falls back to local_device_id when parent_id missing
    #[test]
    fn test_upstream_catalog_response_parent_id_fallback() {
        let ch = DeviceChannel {
            id: 2,
            device_id: None,
            name: Some("Orphan".to_string()),
            manufacturer: None,
            model: None,
            owner: None,
            civil_code: None,
            address: None,
            parental: None,
            gb_parental: None,
            point_type: None,
            install_time: None,
            contact_info: None,
            record_save_days: None,
            parent_id: None,
            gb_device_id: Some("34020000002000000099".to_string()),
            status: Some("OFF".to_string()),
            longitude: None,
            latitude: None,
            ptz_type: None,
            create_time: None,
            update_time: None,
            sub_count: Some(2),
            stream_id: None,
            has_audio: Some(false),
            stream_identification: None,
            channel_type: None,
            map_level: None,
            gb_name: None,
            gb_manufacturer: None,
            gb_model: None,
            gb_civil_code: None,
            gb_address: None,
            gb_status: None,
            gb_longitude: None,
            gb_latitude: None,
            record_plan_id: None,
            secrecy: None,
            gb_secrecy: None,
        };
        let xml = build_upstream_catalog_response("7", "34020000002000000001", &[ch]);
        assert!(xml.contains("<ParentID>34020000002000000001</ParentID>"));
        assert!(xml.contains("<Online>false</Online>"));
        assert!(xml.contains("<SubCount>2</SubCount>"));
        assert!(xml.contains("<HasAudio>false</HasAudio>"));
    }

    /// DeviceInfo response contains server identity fields
    #[test]
    fn test_upstream_device_info_response_format() {
        let xml = build_upstream_device_info_response("42", "34020000002000000001");
        assert!(xml.contains("<CmdType>DeviceInfo</CmdType>"));
        assert!(xml.contains("<SN>42</SN>"));
        assert!(xml.contains("<DeviceID>34020000002000000001</DeviceID>"));
        assert!(xml.contains("<Result>OK</Result>"));
        assert!(xml.contains("<Manufacturer>GBServer</Manufacturer>"));
        assert!(xml.contains("<Model>GBServer 2.0.0</Model>"));
    }

    /// DeviceStatus response contains OK status and timestamp
    #[test]
    fn test_upstream_device_status_response_format() {
        let xml = build_upstream_device_status_response(
            "55",
            "34020000002000000001",
            "2026-06-10T12:00:00",
        );
        assert!(xml.contains("<CmdType>DeviceStatus</CmdType>"));
        assert!(xml.contains("<SN>55</SN>"));
        assert!(xml.contains("<DeviceID>34020000002000000001</DeviceID>"));
        assert!(xml.contains("<Result>OK</Result>"));
        assert!(xml.contains("<Online>ON</Online>"));
        assert!(xml.contains("<Status>OK</Status>"));
        assert!(xml.contains("<DeviceTime>2026-06-10T12:00:00</DeviceTime>"));
    }

    /// Routing detection: a GB-ID as XML attribute (parsed by XmlParser.parse) is the upstream query target
    #[test]
    fn test_xml_parser_extracts_query_target_device_id() {
        let body = r#"<?xml version="1.0"?><Query CmdType="Catalog" DeviceID="34020000002000000001" SN="10"/>"#;
        let target = crate::sip::gb28181::XmlParser::get_device_id(body);
        assert_eq!(target, Some("34020000002000000001".to_string()));
        let sn = crate::sip::gb28181::XmlParser::get_sn(body);
        assert_eq!(sn, Some(10));
    }

    // ============ Phase 5.3: parse_cascade_invite_sdp 单测 ============

    /// 标准级联上级 INVITE SDP
    #[test]
    fn phase5_parse_cascade_invite_sdp_standard() {
        let sdp = "v=0\r\n\
                   o=34020000002000000001 0 0 IN IP4 192.168.1.100\r\n\
                   s=Play\r\n\
                   c=IN IP4 192.168.1.100\r\n\
                   t=0 0\r\n\
                   m=video 9000 RTP/AVP 96 98 97\r\n\
                   a=rtpmap:96 PS/90000\r\n\
                   a=rtpmap:98 H264/90000\r\n\
                   y=0100000001\r\n";
        let (ip, port, ssrc) = parse_cascade_invite_sdp(sdp).unwrap();
        assert_eq!(ip, "192.168.1.100");
        assert_eq!(port, 9000);
        assert_eq!(ssrc, "0100000001");
    }

    /// 缺 c= 行 → 报错
    #[test]
    fn phase5_parse_cascade_invite_sdp_missing_c() {
        let sdp = "v=0\r\n\
                   m=video 9000 RTP/AVP 96\r\n\
                   y=0100000001\r\n";
        let r = parse_cascade_invite_sdp(sdp);
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("missing c=IN IP4"));
    }

    /// 缺 m=video 行 → 报错
    #[test]
    fn phase5_parse_cascade_invite_sdp_missing_m_video() {
        let sdp = "v=0\r\n\
                   c=IN IP4 10.0.0.1\r\n\
                   y=0100000001\r\n";
        let r = parse_cascade_invite_sdp(sdp);
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("missing m=video"));
    }

    /// 缺 y= 行 → ssrc 默认 0000000000
    #[test]
    fn phase5_parse_cascade_invite_sdp_missing_y_default() {
        let sdp = "v=0\r\n\
                   c=IN IP4 10.0.0.1\r\n\
                   m=video 8000 RTP/AVP 96\r\n";
        let (ip, port, ssrc) = parse_cascade_invite_sdp(sdp).unwrap();
        assert_eq!(ip, "10.0.0.1");
        assert_eq!(port, 8000);
        assert_eq!(ssrc, "0000000000", "缺 y= 时应回退到默认 ssrc");
    }

    /// 端口非法 → 报错
    #[test]
    fn phase5_parse_cascade_invite_sdp_bad_port() {
        let sdp = "v=0\r\n\
                   c=IN IP4 10.0.0.1\r\n\
                   m=video notanumber RTP/AVP 96\r\n";
        let r = parse_cascade_invite_sdp(sdp);
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("bad port"));
    }

    /// SSRC 超过 10 字符 → 截取前 10 位
    #[test]
    fn phase5_parse_cascade_invite_sdp_truncates_ssrc() {
        let sdp = "v=0\r\n\
                   c=IN IP4 10.0.0.1\r\n\
                   m=video 8000 RTP/AVP 96\r\n\
                   y=0100000001ABCDEF\r\n";
        let (_, _, ssrc) = parse_cascade_invite_sdp(sdp).unwrap();
        assert_eq!(ssrc, "0100000001", "SSRC 超过 10 位应截断");
    }

    // ============ Phase 5.3: SipServer::register_cascade_invite 集成测试 ============

    /// 注册上游 INVITE → SendRtpManager 中存在对应 session
    #[tokio::test]
    async fn phase5_register_cascade_invite_creates_session() {
        // 用 lazy pool（与 src/sip/gb28181/cascade_service.rs::dummy_pool 模式一致）
        let pool = {
            if crate::db::dialect::current().is_mysql() {
                crate::db::Pool::MySql(
                    sqlx::mysql::MySqlPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("mysql://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else if crate::db::dialect::current().is_postgres() {
                crate::db::Pool::Postgres(
                    sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("postgres://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else {
                crate::db::Pool::Sqlite(
                    sqlx::sqlite::SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("sqlite::memory:")
                        .unwrap(),
                )
            }
        };

        let config = SipConfig::default();
        let server = SipServer::new(config, pool, None);

        let sdp = "v=0\r\n\
                   c=IN IP4 192.168.1.100\r\n\
                   m=video 9000 RTP/AVP 96\r\n\
                   y=0100000001\r\n";
        let cascade_call_id = server
            .register_cascade_invite("34010000002000000001", "34020000001320000001", sdp)
            .expect("register_cascade_invite should succeed");

        assert_eq!(
            cascade_call_id,
            "cascade_34010000002000000001_34020000001320000001"
        );

        // 验证 SendRtpManager 中有该 session
        let sessions = server
            .send_rtp_manager()
            .get_by_channel("34020000001320000001");
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.platform_id, "34010000002000000001");
        assert_eq!(s.channel_id, "34020000001320000001");
        assert_eq!(s.upstream_host, "192.168.1.100");
        assert_eq!(s.upstream_port, 9000);
        assert_eq!(s.upstream_ssrc, "0100000001");
        assert!(s.active);
    }

    /// 注册上游 INVITE（缺 c=）→ 报错且不应创建 session
    #[tokio::test]
    async fn phase5_register_cascade_invite_bad_sdp_no_session() {
        let pool = {
            if crate::db::dialect::current().is_mysql() {
                crate::db::Pool::MySql(
                    sqlx::mysql::MySqlPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("mysql://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else if crate::db::dialect::current().is_postgres() {
                crate::db::Pool::Postgres(
                    sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("postgres://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else {
                crate::db::Pool::Sqlite(
                    sqlx::sqlite::SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("sqlite::memory:")
                        .unwrap(),
                )
            }
        };

        let config = SipConfig::default();
        let server = SipServer::new(config, pool, None);

        let bad_sdp = "v=0\r\nm=video 9000 RTP/AVP 96\r\n";
        let r = server.register_cascade_invite("plat", "ch", bad_sdp);
        assert!(r.is_err());

        // 不应创建任何 session
        let sessions = server.send_rtp_manager().get_by_channel("ch");
        assert!(sessions.is_empty(), "bad SDP 不应留下 session");
    }

    // ============ Phase 5.5a: forward_mobile_position_to_all 单测 ============

    /// 无活跃平台 → 返回 0 不 panic
    #[tokio::test]
    async fn phase5_forward_mobile_position_no_platforms() {
        let pool = {
            if crate::db::dialect::current().is_mysql() {
                crate::db::Pool::MySql(
                    sqlx::mysql::MySqlPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("mysql://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else if crate::db::dialect::current().is_postgres() {
                crate::db::Pool::Postgres(
                    sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("postgres://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else {
                crate::db::Pool::Sqlite(
                    sqlx::sqlite::SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("sqlite::memory:")
                        .unwrap(),
                )
            }
        };
        let server = SipServer::new(SipConfig::default(), pool, None);

        let count = server
            .forward_mobile_position_to_all(
                "34020000001320000001",
                30.5,
                114.3,
                Some(10.0),
                Some(180),
                "2026-06-20T12:00:00",
            )
            .await
            .expect("无平台时也应成功");
        assert_eq!(count, 0);
    }

    /// 缺省 speed / direction → 仍正常返回
    #[tokio::test]
    async fn phase5_forward_mobile_position_optional_fields() {
        let pool = {
            if crate::db::dialect::current().is_mysql() {
                crate::db::Pool::MySql(
                    sqlx::mysql::MySqlPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("mysql://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else if crate::db::dialect::current().is_postgres() {
                crate::db::Pool::Postgres(
                    sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("postgres://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else {
                crate::db::Pool::Sqlite(
                    sqlx::sqlite::SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("sqlite::memory:")
                        .unwrap(),
                )
            }
        };
        let server = SipServer::new(SipConfig::default(), pool, None);

        let count = server
            .forward_mobile_position_to_all(
                "34020000001320000001",
                0.0,
                0.0,
                None,
                None,
                "2026-06-20T12:00:00",
            )
            .await
            .expect("optional 字段为 None 时也应成功");
        assert_eq!(count, 0);
    }

    // ============ Phase 5.5b: forward_alarm_to_all 单测 ============

    /// 无活跃平台 → 返回 0 不 panic
    #[tokio::test]
    async fn phase5_forward_alarm_no_platforms() {
        let pool = {
            if crate::db::dialect::current().is_mysql() {
                crate::db::Pool::MySql(
                    sqlx::mysql::MySqlPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("mysql://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else if crate::db::dialect::current().is_postgres() {
                crate::db::Pool::Postgres(
                    sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("postgres://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else {
                crate::db::Pool::Sqlite(
                    sqlx::sqlite::SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("sqlite::memory:")
                        .unwrap(),
                )
            }
        };
        let server = SipServer::new(SipConfig::default(), pool, None);

        let count = server
            .forward_alarm_to_all(
                "34020000001320000001",
                "1",
                1,
                "2026-06-20T12:00:00",
                Some("motion detection"),
            )
            .await
            .expect("无平台时也应成功");
        assert_eq!(count, 0);
    }

    /// 缺省 description → 仍正常返回
    #[tokio::test]
    async fn phase5_forward_alarm_no_description() {
        let pool = {
            if crate::db::dialect::current().is_mysql() {
                crate::db::Pool::MySql(
                    sqlx::mysql::MySqlPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("mysql://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else if crate::db::dialect::current().is_postgres() {
                crate::db::Pool::Postgres(
                    sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("postgres://x:x@127.0.0.1/x")
                        .unwrap(),
                )
            } else {
                crate::db::Pool::Sqlite(
                    sqlx::sqlite::SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect_lazy("sqlite::memory:")
                        .unwrap(),
                )
            }
        };
        let server = SipServer::new(SipConfig::default(), pool, None);

        let count = server
            .forward_alarm_to_all("34020000001320000001", "1", 1, "2026-06-20T12:00:00", None)
            .await
            .expect("description 为 None 时也应成功");
        assert_eq!(count, 0);
    }

    // ============ Phase 5.2: build_upstream_record_info_response 单测 ============

    /// 空 items → 仍生成合法 XML（SumNum=0, RecordList 元素 0）
    #[test]
    fn phase5_build_upstream_record_info_response_empty() {
        let xml = build_upstream_record_info_response("42", "34020000001320000001", &[]);
        assert!(xml.contains("<CmdType>RecordInfo</CmdType>"));
        assert!(xml.contains("<SN>42</SN>"));
        assert!(xml.contains("<DeviceID>34020000001320000001</DeviceID>"));
        assert!(xml.contains("<SumNum>0</SumNum>"));
        assert!(xml.contains(r#"<RecordList Num="0">"#));
        assert!(xml.contains("</Response>"));
    }

    /// 含 items → 生成完整的上游兼容 XML
    #[test]
    fn phase5_build_upstream_record_info_response_with_items() {
        let items = vec![
            RecordInfoItem {
                device_id: Some("34020000001320000001".to_string()),
                name: Some("ch01-record1".to_string()),
                file_path: Some("/zlm/record/2026-06-20/ch01-001.mp4".to_string()),
                address: Some("/zlm/record/2026-06-20/ch01-001.mp4".to_string()),
                start_time: Some("2026-06-20T10:00:00".to_string()),
                end_time: Some("2026-06-20T10:30:00+1800s".to_string()),
                secrecy: Some("0".to_string()),
                kind: Some("time".to_string()),
            },
            RecordInfoItem {
                device_id: Some("34020000001320000001".to_string()),
                name: Some("ch01-record2".to_string()),
                file_path: Some("/zlm/record/2026-06-20/ch01-002.mp4".to_string()),
                address: Some("/zlm/record/2026-06-20/ch01-002.mp4".to_string()),
                start_time: Some("2026-06-20T11:00:00".to_string()),
                end_time: Some("2026-06-20T11:30:00+1800s".to_string()),
                secrecy: Some("0".to_string()),
                kind: Some("time".to_string()),
            },
        ];
        let xml = build_upstream_record_info_response("100", "34020000001320000001", &items);
        assert!(xml.contains("<CmdType>RecordInfo</CmdType>"));
        assert!(xml.contains("<SN>100</SN>"));
        assert!(xml.contains("<SumNum>2</SumNum>"));
        assert!(xml.contains(r#"<RecordList Num="2">"#));
        // 两条 record
        assert!(xml.contains("ch01-record1"));
        assert!(xml.contains("ch01-record2"));
        assert!(xml.contains("ch01-001.mp4"));
        assert!(xml.contains("ch01-002.mp4"));
    }

    /// items 中含 None 字段 → 跳过空值用默认值
    #[test]
    fn phase5_build_upstream_record_info_response_none_fields() {
        let items = vec![RecordInfoItem {
            device_id: None,
            name: None,
            file_path: None,
            address: None,
            start_time: None,
            end_time: None,
            secrecy: None,
            kind: None,
        }];
        let xml = build_upstream_record_info_response("1", "fallback_ch", &items);
        // 默认值：name / device_id 落到 channel_id；空字段为空串
        assert!(xml.contains("<SumNum>1</SumNum>"));
        assert!(xml.contains("fallback_ch")); // device_id 兜底
        assert!(xml.contains("fallback_ch-records")); // name 兜底
                                                      // 不应 panic，输出合法
        assert!(xml.contains("</Response>"));
    }
}

#[cfg(test)]
mod cascade_pull_tests {
    use super::*;

    fn req_with_subject(subject: Option<&str>, uri: &str) -> SipRequest {
        let mut req = SipRequest {
            method: crate::sip::SipMethod::Invite,
            uri: uri.to_string(),
            version: "SIP/2.0".to_string(),
            headers: std::collections::HashMap::new(),
            ordered_headers: Vec::new(),
            body: None,
        };
        if let Some(s) = subject {
            req.set_header("subject", s);
        }
        req
    }

    /// 国标级联的 Subject 形如 `<通道>:<ssrc>,<上级>:0`，通道必须能从里面取到。
    #[test]
    fn extract_channel_from_subject_variants() {
        let r = req_with_subject(
            Some("34020000001320000001:0200000001,34020000002000000099:0"),
            "sip:34020000002000000001@10.0.0.1:5060",
        );
        assert_eq!(
            CascadePullHandleChannelProbe::channel(&r).as_deref(),
            Some("34020000001320000001")
        );

        // 只有一段也要能用
        let r = req_with_subject(Some("34020000001320000002"), "sip:x@y");
        assert_eq!(
            CascadePullHandleChannelProbe::channel(&r).as_deref(),
            Some("34020000001320000002")
        );

        // 没有 Subject → None，调用方回落到 URI
        let r = req_with_subject(None, "sip:34020000001320000003@10.0.0.1:5060");
        assert!(CascadePullHandleChannelProbe::channel(&r).is_none());
        assert_eq!(
            crate::sip::SipServer::extract_channel_id(&r.uri),
            "34020000001320000003"
        );

        // 空 Subject 段不能当成通道
        let r = req_with_subject(Some(":0200000001,plat:0"), "sip:x@y");
        assert!(CascadePullHandleChannelProbe::channel(&r).is_none());
    }

    /// 拉流请求队列的出入队语义（跨任务传递，必须无丢失）。
    #[tokio::test]
    async fn cascade_pull_queue_drains_all() {
        let before = cascade_pull_queue().lock().await.len();
        for i in 0..3 {
            cascade_pull_queue().lock().await.push(CascadePullRequest {
                platform_id: format!("plat{}", i),
                channel_id: format!("ch{}", i),
                device_id: format!("dev{}", i),
                upstream_host: "10.0.0.9".into(),
                upstream_port: 20000 + i as u16,
                upstream_ssrc: "0200000001".into(),
                local_send_port: 30000,
                created_at: std::time::Instant::now(),
            });
        }
        let drained: Vec<_> = cascade_pull_queue().lock().await.drain(..).collect();
        assert_eq!(drained.len(), before + 3);
        assert!(cascade_pull_queue().lock().await.is_empty());
        // 字段保真
        let last = drained.last().unwrap();
        assert_eq!(last.upstream_port, 20002);
        assert_eq!(last.created_at.elapsed().as_secs(), 0);
    }
}

/// 仅用于测试访问私有 helper（`extract_channel_from_subject` 是静态私有方法）。
#[cfg(test)]
struct CascadePullHandleChannelProbe;

#[cfg(test)]
impl CascadePullHandleChannelProbe {
    fn channel(req: &SipRequest) -> Option<String> {
        crate::sip::SipServer::extract_channel_from_subject(req)
    }
}

#[cfg(test)]
mod playback_control_mansrtsp_tests {
    use super::*;

    #[test]
    fn rejects_invalid_playback_seek_values() {
        for value in ["坏数据", "-1", "NaN", "inf", "01:60:00", "1:2:99"] {
            assert!(seek_time_to_npt(value).is_none(), "{value}");
        }
        assert_eq!(seek_time_to_npt("0"), Some(0.0));
        assert_eq!(seek_time_to_npt("120.5"), Some(120.5));
        assert_eq!(seek_time_to_npt("2026-09-01T00:01:30Z"), Some(90.0));
        assert!(build_playback_control_mansrtsp(
            &PlaybackControlCmd::Seek {
                seek_time: "坏数据".into()
            },
            2
        )
        .is_err());
    }

    /// 回放控制必须是 MANSRTSP（RTSP 风格），不是 MANSCDP XML。
    #[test]
    fn builds_rtsp_style_commands() {
        let b = build_playback_control_mansrtsp(&PlaybackControlCmd::Pause, 3).unwrap();
        assert!(b.starts_with("PAUSE RTSP/1.0\r\n"), "{}", b);
        assert!(b.contains("CSeq: 3\r\n"), "{}", b);
        assert!(!b.contains("<?xml"), "回放控制不能是 XML：{}", b);

        let b = build_playback_control_mansrtsp(&PlaybackControlCmd::Resume, 4).unwrap();
        assert!(b.starts_with("PLAY RTSP/1.0\r\n"), "{}", b);

        let b = build_playback_control_mansrtsp(&PlaybackControlCmd::Stop, 5).unwrap();
        assert!(b.starts_with("TEARDOWN RTSP/1.0\r\n"), "{}", b);
    }

    /// 倍速用 `Scale`，拖动用 `Range: npt=<秒>-`。
    #[test]
    fn scale_and_seek_use_rtsp_headers() {
        let b =
            build_playback_control_mansrtsp(&PlaybackControlCmd::Scale { speed: 4.0 }, 6).unwrap();
        assert!(b.starts_with("PLAY RTSP/1.0\r\n"), "{}", b);
        assert!(b.contains("Scale: 4\r\n"), "{}", b);

        let b = build_playback_control_mansrtsp(
            &PlaybackControlCmd::Seek {
                seek_time: "120".into(),
            },
            7,
        )
        .unwrap();
        assert!(b.contains("Range: npt=120-\r\n"), "{}", b);

        // 也接受 HH:MM:SS 与日期时间形式
        assert_eq!(seek_time_to_npt("01:02:03"), Some(3723.0));
        assert_eq!(seek_time_to_npt("2026-09-01T00:01:30"), Some(90.0));
        assert_eq!(seek_time_to_npt("坏数据"), None);
    }
    #[test]
    fn channel_info_cannot_overwrite_parent_device_metadata() {
        assert!(!device_info_targets_source(
            "parent",
            "<Response><DeviceID>channel</DeviceID></Response>"
        ));
        assert!(device_info_targets_source(
            "parent",
            "<Response><DeviceID>parent</DeviceID></Response>"
        ));
        assert!(device_info_targets_source(
            "parent",
            "<Response><DeviceName>legacy</DeviceName></Response>"
        ));
    }
    #[test]
    fn filtered_catalog_query_keeps_optional_bounds_and_unique_sn() {
        let xml = build_catalog_query_body(
            "34020000001320000001",
            42,
            Some("2026-01-01T00:00:00Z"),
            Some("2026-01-02T00:00:00+08:00"),
        );
        assert!(xml.contains("<SN>42</SN>"));
        assert!(xml.contains("<DeviceID>34020000001320000001</DeviceID>"));
        assert!(xml.contains("<StartTime>2026-01-01T00:00:00Z</StartTime>"));
        assert!(xml.contains("<EndTime>2026-01-02T00:00:00+08:00</EndTime>"));
        let no_bounds = build_catalog_query_body("device", 43, None, None);
        assert!(!no_bounds.contains("<StartTime>") && !no_bounds.contains("<EndTime>"));
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;

    const DEVICE: &str = "34020000001320000001";
    const CHANNEL: &str = "34020000001310000001";
    const STREAM_KEY: &str = "34020000001320000001$34020000001310000001";
    const BRANCH: &str = "z9hG4bKcancel-tests";

    #[test]
    fn a_cancel_cseq_must_name_the_cancel_method_and_a_number() {
        assert_eq!(cancel_cseq_number("1 CANCEL"), Some(1));
        assert_eq!(cancel_cseq_number("486 cancel"), Some(486));
        for other in ["2 INVITE", "CANCEL", "x CANCEL", "1 CANCEL extra", ""] {
            assert_eq!(cancel_cseq_number(other), None, "{other}");
        }
    }

    fn via(branch: &str) -> String {
        format!("SIP/2.0/UDP device:5060;branch={branch};rport")
    }

    fn codes(responses: &[SipResponse]) -> Vec<u16> {
        responses
            .iter()
            .map(|response| response.status_code.code())
            .collect()
    }

    fn header<'a>(response: &'a SipResponse, name: &str) -> &'a str {
        response
            .header(name)
            .map(String::as_str)
            .unwrap_or_default()
            .trim()
    }

    /// 假 ZLM：`openRtpServer` 可以一直不返回，把 INVITE 卡在「等端口、还没应答」那一步，
    /// 也可以等完之后回失败。
    struct FakeZlm {
        opened: tokio::sync::Notify,
        release: tokio::sync::Notify,
        block: bool,
        /// `openRtpServer` 等完之后回失败，而不是分端口。
        fail_open: bool,
        opens: std::sync::atomic::AtomicUsize,
        closes: std::sync::Mutex<Vec<String>>,
    }

    struct Rig {
        state: crate::AppState,
        config: Arc<SipConfig>,
        devices: Arc<DeviceManager>,
        sessions: Arc<SessionManager>,
        invites: Arc<InviteSessionManager>,
        talks: Arc<TalkManager>,
        client: Arc<crate::zlm::ZlmClient>,
        platform: Arc<UdpSocket>,
        peer: Arc<UdpSocket>,
        zlm: Arc<FakeZlm>,
        _web: tokio::task::JoinHandle<()>,
    }

    impl Rig {
        async fn start(block_open: bool) -> Self {
            Self::start_with(block_open, false).await
        }

        async fn start_with(block_open: bool, fail_open: bool) -> Self {
            Self::build(block_open, fail_open, true).await
        }

        /// 设备管理器里不登记任何设备：闸门用例里「内存里没有这个设备」的形态。
        async fn start_with_no_registered_device(block_open: bool) -> Self {
            Self::build(block_open, false, false).await
        }

        async fn build(block_open: bool, fail_open: bool, register_device: bool) -> Self {
            let zlm = Arc::new(FakeZlm {
                opened: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                block: block_open,
                fail_open,
                opens: std::sync::atomic::AtomicUsize::new(0),
                closes: std::sync::Mutex::new(Vec::new()),
            });
            let opening = zlm.clone();
            let closing = zlm.clone();
            let router = axum::Router::new()
                .route(
                    "/index/api/openRtpServer",
                    axum::routing::get(move || {
                        let zlm = opening.clone();
                        async move {
                            zlm.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            zlm.opened.notify_one();
                            if zlm.block {
                                zlm.release.notified().await;
                            }
                            if zlm.fail_open {
                                return axum::Json(
                                    serde_json::json!({"code": -1, "msg": "injected: open refused"}),
                                );
                            }
                            axum::Json(serde_json::json!({"code":0,"port":30001}))
                        }
                    }),
                )
                .route(
                    "/index/api/closeRtpServer",
                    axum::routing::get(
                        move |axum::extract::Query(params): axum::extract::Query<
                            std::collections::HashMap<String, String>,
                        >| {
                            let zlm = closing.clone();
                            async move {
                                zlm.closes
                                    .lock()
                                    .unwrap()
                                    .push(params.get("stream_id").cloned().unwrap_or_default());
                                axum::Json(serde_json::json!({"code":0,"hit":1}))
                            }
                        },
                    ),
                )
                .route(
                    "/index/api/addStreamProxy",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({"code":0,"data":{"key":"proxy"}}))
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = Arc::new(crate::zlm::ZlmClient::new(
                "127.0.0.1",
                listener.local_addr().unwrap().port(),
                "secret",
            ));
            let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let peer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let devices = Arc::new(DeviceManager::new());
            // 既有的用例都是「已登记设备」的 INVITE：登记在别的端口上，闸门只比 IP。
            if register_device {
                devices
                    .register(DEVICE, "127.0.0.1:5060".parse().unwrap())
                    .await;
            }
            Self {
                state: crate::test_support::app_state().await,
                config: Arc::new(SipConfig::default()),
                devices,
                sessions: Arc::new(SessionManager::new()),
                invites: Arc::new(InviteSessionManager::new()),
                talks: Arc::new(TalkManager::new()),
                client,
                platform: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                peer,
                zlm,
                _web: web,
            }
        }

        fn request(text: &str) -> SipRequest {
            let SipMessage::Request(req) = Parser::parse(text.as_bytes()).unwrap() else {
                panic!("expected a request")
            };
            req
        }

        fn invite(call_id: &str, stream_type: &str) -> String {
            Self::invite_from(DEVICE, call_id, stream_type)
        }

        /// 来电方编号可指定：闸门用例要让没在平台登记过的编号打进来。
        fn invite_from(caller: &str, call_id: &str, stream_type: &str) -> String {
            let body = format!(
                "v=0\r\no={caller} 0 0 IN IP4 127.0.0.1\r\ns={stream_type}\r\n\
                 c=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 10000 RTP/AVP 96\r\n\
                 a=sendonly\r\na=rtpmap:96 PS/90000\r\ny=0100000001\r\n"
            );
            format!(
                "INVITE sip:{CHANNEL}@127.0.0.1 SIP/2.0\r\nVia: {}\r\n\
                 From: <sip:{caller}@device>;tag=device\r\nTo: <sip:{CHANNEL}@platform>\r\n\
                 Call-ID: {call_id}\r\nCSeq: 1 INVITE\r\n\
                 Contact: <sip:{caller}@device:5060>\r\nContent-Type: application/SDP\r\n\
                 Max-Forwards: 70\r\nContent-Length: {}\r\n\r\n{body}",
                via(BRANCH),
                body.len()
            )
        }

        fn cancel(call_id: &str, branch: &str) -> String {
            format!(
                "CANCEL sip:{CHANNEL}@127.0.0.1 SIP/2.0\r\nVia: {}\r\n\
                 From: <sip:{DEVICE}@device>;tag=device\r\nTo: <sip:{CHANNEL}@platform>\r\n\
                 Call-ID: {call_id}\r\nCSeq: 1 CANCEL\r\nMax-Forwards: 70\r\n\
                 Content-Length: 0\r\n\r\n",
                via(branch)
            )
        }

        async fn deliver_cancel(&self, call_id: &str, branch: &str) {
            SipServer::handle_cancel(
                Self::request(&Self::cancel(call_id, branch)),
                self.peer.local_addr().unwrap(),
                &self.sessions,
                &self.platform,
            )
            .await
            .unwrap();
        }

        /// 收下对端到目前为止收到的应答（安静 300 毫秒为止）。
        async fn responses(&self) -> Vec<SipResponse> {
            let mut buf = [0u8; 4096];
            let mut responses = Vec::new();
            while let Ok(Ok((n, _))) =
                tokio::time::timeout(Duration::from_millis(300), self.peer.recv_from(&mut buf))
                    .await
            {
                let SipMessage::Response(response) = Parser::parse(&buf[..n]).unwrap() else {
                    panic!("expected a response")
                };
                responses.push(response);
            }
            responses
        }

        fn closes(&self) -> Vec<String> {
            self.zlm.closes.lock().unwrap().clone()
        }

        fn opens(&self) -> usize {
            self.zlm.opens.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn deliver_invite(&self, text: &str, send_rtp: &Arc<SendRtpManager>) {
            SipServer::handle_invite(
                Self::request(text),
                self.peer.local_addr().unwrap(),
                &self.config,
                &self.devices,
                &self.sessions,
                &self.invites,
                &self.talks,
                &Some(self.client.clone()),
                &self.state.pool,
                &self.platform,
                send_rtp,
            )
            .await
            .unwrap();
        }
    }

    /// 平台自己发出的对话（直播、回放、下载）：报着它 Call-ID 的 CANCEL 什么也结束不了。
    /// 此前这里按 Call-ID 找到会话就直接终结并关掉收流端口。
    #[tokio::test]
    async fn a_cancel_naming_a_dialog_the_platform_invited_ends_nothing() {
        let rig = Rig::start(false).await;
        let mut session = InviteSession::new(
            "play-call",
            DEVICE,
            CHANNEL,
            StreamType::Play,
            rig.peer.local_addr().unwrap(),
        );
        session.set_zlm_stream("device_channel", "rtp");
        session.status = InviteSessionStatus::Active;
        rig.invites.create(session).await;
        // 平台发出的 INVITE 在发出之前就登记了这条事务。
        rig.sessions
            .create("play-call", DEVICE, CHANNEL, "Play")
            .await;

        rig.deliver_cancel("play-call", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [481]);
        assert!(
            rig.closes().is_empty(),
            "the platform's own dialog was torn down"
        );
        assert_eq!(
            rig.invites.get("play-call").await.unwrap().status,
            InviteSessionStatus::Active
        );
        rig._web.abort();
    }

    /// 已经应答的入站 INVITE：对话已登记、最终应答已发出，迟到的 CANCEL 什么都不改。
    #[tokio::test]
    async fn a_late_cancel_for_an_answered_inbound_invite_is_refused() {
        let rig = Rig::start(false).await;
        rig.sessions
            .create("answered", DEVICE, CHANNEL, "Play")
            .await;
        rig.sessions
            .set_inbound_invite("answered", &via(BRANCH), "platform-tag")
            .await;
        assert!(rig.sessions.begin_answer("answered").await);

        rig.deliver_cancel("answered", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [481]);
        assert!(rig.sessions.get("answered").await.is_some());
        assert!(!rig.sessions.is_cancelled("answered").await);
        rig._web.abort();
    }

    /// 对讲对话同样不受影响。
    #[tokio::test]
    async fn a_late_cancel_does_not_end_a_talk_dialog() {
        let rig = Rig::start(false).await;
        rig.talks.create("talk-call", DEVICE, CHANNEL).await;
        rig.deliver_cancel("talk-call", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [481]);
        assert!(rig.talks.get("talk-call").await.is_some());
        rig._web.abort();
    }

    /// 不认识的对话：只回 481，不发 200，也不发 487。
    #[tokio::test]
    async fn a_cancel_for_an_unknown_dialog_is_refused_and_nothing_else_is_sent() {
        let rig = Rig::start(false).await;
        rig.deliver_cancel("nobody-knows", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [481]);
        rig._web.abort();
    }

    /// 还在等最终应答的入站 INVITE：CANCEL 得到 200，INVITE 得到 487 —— 487 用的是
    /// INVITE 的 CSeq，To 带着平台在 100/180 里用过的 tag。
    #[tokio::test]
    async fn a_cancel_of_a_pending_inbound_invite_answers_200_then_487() {
        let rig = Rig::start(false).await;
        rig.sessions
            .create("pending", DEVICE, CHANNEL, "Play")
            .await;
        rig.sessions
            .set_inbound_invite("pending", &via(BRANCH), "platform-tag")
            .await;

        rig.deliver_cancel("pending", BRANCH).await;
        let responses = rig.responses().await;
        assert_eq!(codes(&responses), [200, 487]);
        assert_eq!(header(&responses[0], "cseq"), "1 CANCEL");
        assert_eq!(header(&responses[1], "cseq"), "1 INVITE");
        assert!(header(&responses[1], "to").contains(";tag=platform-tag"));
        assert!(rig.sessions.is_cancelled("pending").await);
        assert!(
            !rig.sessions.begin_answer("pending").await,
            "a cancelled INVITE must not be answered"
        );
        rig._web.abort();
    }

    /// CANCEL 最上层 Via 的 branch 与 INVITE 的不同：不是同一个事务。
    #[tokio::test]
    async fn a_cancel_that_names_another_transaction_is_refused() {
        let rig = Rig::start(false).await;
        rig.sessions.create("other", DEVICE, CHANNEL, "Play").await;
        rig.sessions
            .set_inbound_invite("other", &via(BRANCH), "platform-tag")
            .await;

        rig.deliver_cancel("other", "z9hG4bKanother-branch").await;
        assert_eq!(codes(&rig.responses().await), [481]);
        assert!(!rig.sessions.is_cancelled("other").await);
        rig._web.abort();
    }

    /// 同一条 CANCEL 重传：只重复 200（487 属于 INVITE 的事务）。
    #[tokio::test]
    async fn a_retransmitted_cancel_only_repeats_the_200() {
        let rig = Rig::start(false).await;
        rig.sessions.create("twice", DEVICE, CHANNEL, "Play").await;
        rig.sessions
            .set_inbound_invite("twice", &via(BRANCH), "platform-tag")
            .await;
        rig.deliver_cancel("twice", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [200, 487]);

        rig.deliver_cancel("twice", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [200]);
        rig._web.abort();
    }

    /// INVITE 卡在等 ZLM 开端口时 CANCEL 到了：不再发 200，刚开的端口还回去。
    #[tokio::test]
    async fn a_pending_inbound_invite_cancelled_while_its_port_was_opening_is_not_answered() {
        let rig = Rig::start(true).await;
        let (state, config, devices, sessions, invites, talks, client, platform, peer) = (
            rig.state.clone(),
            rig.config.clone(),
            rig.devices.clone(),
            rig.sessions.clone(),
            rig.invites.clone(),
            rig.talks.clone(),
            rig.client.clone(),
            rig.platform.clone(),
            rig.peer.clone(),
        );
        let inviting = tokio::spawn(async move {
            SipServer::handle_invite(
                Rig::request(&Rig::invite("inbound", "Play")),
                peer.local_addr().unwrap(),
                &config,
                &devices,
                &sessions,
                &invites,
                &talks,
                &Some(client),
                &state.pool,
                &platform,
                &Arc::new(SendRtpManager::new()),
            )
            .await
            .unwrap();
        });
        rig.zlm.opened.notified().await;
        rig.deliver_cancel("inbound", BRANCH).await;
        rig.zlm.release.notify_one();
        inviting.await.unwrap();

        assert_eq!(codes(&rig.responses().await), [100, 180, 200, 487]);
        assert_eq!(
            rig.closes(),
            [STREAM_KEY],
            "the port opened for the cancelled INVITE was kept"
        );
        assert!(rig.invites.get("inbound").await.is_none());
        assert!(rig.sessions.get("inbound").await.is_none());
        rig._web.abort();
    }

    /// 对讲的入站 INVITE 同理。
    #[tokio::test]
    async fn a_pending_talk_invite_cancelled_while_its_port_was_opening_is_not_answered() {
        let rig = Rig::start(true).await;
        let (state, config, devices, sessions, invites, talks, client, platform, peer) = (
            rig.state.clone(),
            rig.config.clone(),
            rig.devices.clone(),
            rig.sessions.clone(),
            rig.invites.clone(),
            rig.talks.clone(),
            rig.client.clone(),
            rig.platform.clone(),
            rig.peer.clone(),
        );
        let inviting = tokio::spawn(async move {
            SipServer::handle_invite(
                Rig::request(&Rig::invite("talk-inbound", "Talk")),
                peer.local_addr().unwrap(),
                &config,
                &devices,
                &sessions,
                &invites,
                &talks,
                &Some(client),
                &state.pool,
                &platform,
                &Arc::new(SendRtpManager::new()),
            )
            .await
            .unwrap();
        });
        rig.zlm.opened.notified().await;
        rig.deliver_cancel("talk-inbound", BRANCH).await;
        rig.zlm.release.notify_one();
        inviting.await.unwrap();

        assert_eq!(codes(&rig.responses().await), [100, 200, 487]);
        assert_eq!(rig.closes(), [format!("talk/{DEVICE}/{CHANNEL}")]);
        assert!(rig.talks.get("talk-inbound").await.is_none());
        rig._web.abort();
    }

    /// 还没发 180 CANCEL 就到了：不再发 180，也不开端口。
    #[tokio::test]
    async fn an_inbound_invite_cancelled_before_ringing_opens_no_port() {
        let rig = Rig::start(false).await;
        let (state, config, devices, sessions, invites, talks, client, platform, peer) = (
            rig.state.clone(),
            rig.config.clone(),
            rig.devices.clone(),
            rig.sessions.clone(),
            rig.invites.clone(),
            rig.talks.clone(),
            rig.client.clone(),
            rig.platform.clone(),
            rig.peer.clone(),
        );
        let inviting = tokio::spawn(async move {
            SipServer::handle_invite(
                Rig::request(&Rig::invite("early", "Play")),
                peer.local_addr().unwrap(),
                &config,
                &devices,
                &sessions,
                &invites,
                &talks,
                &Some(client),
                &state.pool,
                &platform,
                &Arc::new(SendRtpManager::new()),
            )
            .await
            .unwrap();
        });
        // 100 Trying 之后处理流程会先等 50 毫秒再发 180：趁这段时间把 CANCEL 送到。
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), rig.peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let first = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(first.starts_with("SIP/2.0 100 "), "{first}");
        rig.deliver_cancel("early", BRANCH).await;
        inviting.await.unwrap();

        assert_eq!(
            codes(&rig.responses().await),
            [200, 487],
            "CANCEL 之后不应再有 180 或 200 OK"
        );
        assert_eq!(rig.opens(), 0, "a port was opened for a cancelled INVITE");
        assert!(rig.closes().is_empty());
        rig._web.abort();
    }

    /// 对讲 INVITE 的 200 OK 也进缓存：同一条 INVITE 重传时原样重发 200，不再开第二个端口。
    #[tokio::test]
    async fn a_retransmitted_talk_invite_is_answered_again_without_reopening_a_port() {
        let rig = Rig::start(false).await;
        let key = crate::sip::gb28181::invite_txn::InviteTxnKey::new(
            "talk-again",
            &via(BRANCH),
            "1 INVITE",
        );
        crate::sip::gb28181::invite_txn::invite_txn_cache().remove(&key);
        let send_rtp = Arc::new(SendRtpManager::new());
        for attempt in 0..2 {
            rig.deliver_invite(&Rig::invite("talk-again", "Talk"), &send_rtp)
                .await;
            let responses = rig.responses().await;
            let expected: Vec<u16> = if attempt == 0 {
                vec![100, 200]
            } else {
                vec![200]
            };
            assert_eq!(codes(&responses), expected);
        }
        assert_eq!(rig.opens(), 1);
        // 这条登记只为应答前的 CANCEL 服务；对讲对话由 TalkManager 跟踪。
        assert!(
            rig.sessions.get("talk-again").await.is_none(),
            "the entry only serves a CANCEL before the answer"
        );
        crate::sip::gb28181::invite_txn::invite_txn_cache().remove(&key);
        rig._web.abort();
    }

    /// 上级平台点播本级通道的 INVITE：200 OK 同样进缓存，重传不再开第二个发送端口。
    #[tokio::test]
    async fn a_retransmitted_cascade_invite_is_answered_again_without_reopening_a_port() {
        const CHANNEL_ID: &str = "34020000001310009876";
        const ALIAS: &str = "34020000001310009877";
        const UPSTREAM: &str = "34020000002000000001";
        let rig = Rig::start(false).await;
        crate::db::platform::add(
            &rig.state.pool,
            "upstream",
            UPSTREAM,
            "127.0.0.1",
            15062,
            "",
            "UDP",
            "",
            "",
            "2026-01-01 00:00:00",
        )
        .await
        .unwrap();
        crate::dispatch_exec!(&rig.state.pool, |p| {
            sqlx::query("INSERT INTO gb_device_channel (device_id, gb_device_id, name, create_time, update_time, data_type, data_device_id) VALUES ('34020000001320000001', '34020000001310009876', 'Cascade Camera', '2026-01-01', '2026-01-01', 0, 0)")
                .execute(p)
        })
        .unwrap();
        crate::dispatch_exec!(&rig.state.pool, |pool| {
            sqlx::query(
                "INSERT INTO gb_platform_channel (platform_id, device_channel_id, custom_device_id)
                 SELECT p.id, c.id, ? FROM gb_platform p CROSS JOIN gb_device_channel c
                 WHERE p.server_gb_id = ? AND c.gb_device_id = ?",
            )
            .bind(ALIAS)
            .bind(UPSTREAM)
            .bind(CHANNEL_ID)
            .execute(pool)
        })
        .unwrap();
        let body = "v=0\r\no=34020000002000000001 0 0 IN IP4 127.0.0.1\r\ns=Play\r\n\
                    c=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 30000 RTP/AVP 96\r\ny=0200000001\r\n";
        let text = format!(
            "INVITE sip:{ALIAS}@127.0.0.1 SIP/2.0\r\nVia: {}\r\n\
             From: <sip:{UPSTREAM}@upstream>;tag=upstream\r\nTo: <sip:{DEVICE}@platform>\r\n\
             Call-ID: cascade-again\r\nCSeq: 1 INVITE\r\nContact: <sip:{UPSTREAM}@upstream:15062>\r\n\
             Subject: {ALIAS}:0200000001,34020000002000000099:0\r\n\
             Content-Type: application/SDP\r\nMax-Forwards: 70\r\nContent-Length: {}\r\n\r\n{}",
            via(BRANCH),
            body.len(),
            body
        );
        let key = crate::sip::gb28181::invite_txn::InviteTxnKey::new(
            "cascade-again",
            &via(BRANCH),
            "1 INVITE",
        );
        crate::sip::gb28181::invite_txn::invite_txn_cache().remove(&key);
        let send_rtp = Arc::new(SendRtpManager::new());
        for attempt in 0..2 {
            rig.deliver_invite(&text, &send_rtp).await;
            let responses = rig.responses().await;
            let expected: Vec<u16> = if attempt == 0 {
                vec![100, 180, 200]
            } else {
                vec![200]
            };
            assert_eq!(codes(&responses), expected);
        }
        assert_eq!(rig.opens(), 1);
        let dialog = send_rtp.get_by_sip_dialog("cascade-again").unwrap();
        assert_eq!(dialog.channel_id, CHANNEL_ID);
        assert!(send_rtp
            .get(&format!("cascade_{UPSTREAM}_{CHANNEL_ID}"))
            .is_some());
        cascade_pull_queue()
            .lock()
            .await
            .retain(|request| request.channel_id != CHANNEL_ID);
        crate::sip::gb28181::invite_txn::invite_txn_cache().remove(&key);
        rig._web.abort();
    }

    /// INVITE 的处理流程发现被取消后退场（登记随之删除）。之后同一条 CANCEL 重传
    /// （比如它的 200 丢了）：仍然只重复 200，不改口回 481。
    #[tokio::test]
    async fn a_retransmitted_cancel_still_gets_200_after_the_invite_withdrew() {
        let rig = Rig::start(false).await;
        rig.sessions
            .create("withdrawn", DEVICE, CHANNEL, "Play")
            .await;
        rig.sessions
            .set_inbound_invite("withdrawn", &via(BRANCH), "platform-tag")
            .await;
        rig.deliver_cancel("withdrawn", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [200, 487]);
        // INVITE 的处理流程收尾时会删掉自己的登记。
        rig.sessions.remove("withdrawn").await;

        rig.deliver_cancel("withdrawn", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [200]);
        crate::sip::gb28181::invite_txn::invite_txn_cache()
            .retain(|key, _| key.call_id != "withdrawn");
        rig._web.abort();
    }

    /// 被取消的 INVITE 的 487 丢了，对端重传 INVITE：原样重发 487，
    /// 不再开端口，也不回 200（RFC 3261 §9.2）。
    #[tokio::test]
    async fn a_retransmitted_cancelled_invite_is_answered_with_the_same_487() {
        let rig = Rig::start(false).await;
        rig.sessions.create("lost", DEVICE, CHANNEL, "Play").await;
        rig.sessions
            .set_inbound_invite("lost", &via(BRANCH), "platform-tag")
            .await;
        rig.deliver_cancel("lost", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [200, 487]);
        rig.sessions.remove("lost").await;

        let send_rtp = Arc::new(SendRtpManager::new());
        rig.deliver_invite(&Rig::invite("lost", "Play"), &send_rtp)
            .await;
        let responses = rig.responses().await;
        assert_eq!(codes(&responses), [487]);
        assert!(header(&responses[0], "to").contains(";tag=platform-tag"));
        assert_eq!(rig.opens(), 0, "a port was opened for a cancelled INVITE");
        crate::sip::gb28181::invite_txn::invite_txn_cache().retain(|key, _| key.call_id != "lost");
        rig._web.abort();
    }

    /// Via 里没有 branch 的老设备：整条 Via 一样才算同一个事务。
    #[test]
    fn a_cancel_without_a_branch_matches_only_an_identical_via() {
        let legacy = "SIP/2.0/UDP device:5060;rport";
        assert!(same_invite_transaction(legacy, legacy));
        assert!(!same_invite_transaction(
            legacy,
            "SIP/2.0/UDP device:5061;rport"
        ));
        // 一边有 branch、一边没有：无从确认。
        assert!(!same_invite_transaction(legacy, &via(BRANCH)));
    }

    /// 平台自己发出的对话在事务表里也有登记：CANCEL 抄了它的 Via branch 也取消不了。
    #[tokio::test]
    async fn a_cancel_cannot_touch_an_outbound_invite_even_with_its_branch() {
        let rig = Rig::start(false).await;
        rig.sessions
            .create("outbound", DEVICE, CHANNEL, "Play")
            .await;
        rig.sessions.set_invite_via("outbound", &via(BRANCH)).await;

        rig.deliver_cancel("outbound", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [481]);
        assert!(!rig.sessions.is_cancelled("outbound").await);
        rig._web.abort();
    }

    /// 对讲 INVITE 的 100 之后、开端口之前 CANCEL 就到了：不开端口，也不回 200。
    #[tokio::test]
    async fn a_talk_invite_cancelled_before_ringing_opens_no_port() {
        let rig = Rig::start(false).await;
        let (state, config, devices, sessions, invites, talks, client, platform, peer) = (
            rig.state.clone(),
            rig.config.clone(),
            rig.devices.clone(),
            rig.sessions.clone(),
            rig.invites.clone(),
            rig.talks.clone(),
            rig.client.clone(),
            rig.platform.clone(),
            rig.peer.clone(),
        );
        let inviting = tokio::spawn(async move {
            SipServer::handle_invite(
                Rig::request(&Rig::invite("talk-early", "Talk")),
                peer.local_addr().unwrap(),
                &config,
                &devices,
                &sessions,
                &invites,
                &talks,
                &Some(client),
                &state.pool,
                &platform,
                &Arc::new(SendRtpManager::new()),
            )
            .await
            .unwrap();
        });
        // 100 Trying 之后处理流程会先等 50 毫秒：趁这段时间把 CANCEL 送到。
        let mut buf = [0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), rig.peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("SIP/2.0 100 "));
        rig.deliver_cancel("talk-early", BRANCH).await;
        inviting.await.unwrap();

        assert_eq!(
            codes(&rig.responses().await),
            [200, 487],
            "CANCEL 之后对讲 INVITE 不应再被应答"
        );
        assert_eq!(
            rig.opens(),
            0,
            "a port was opened for a cancelled talk INVITE"
        );
        assert!(rig.talks.get("talk-early").await.is_none());
        rig._web.abort();
    }

    /// 等端口的这段时间里 ZLM 开端口失败了，而 CANCEL 已经到过：
    /// 这条 INVITE 的最终应答是 487，不再叠一个 503。
    #[tokio::test]
    async fn a_cancelled_invite_is_not_answered_with_503_when_its_port_failed_to_open() {
        let rig = Rig::start_with(true, true).await;
        let (state, config, devices, sessions, invites, talks, client, platform, peer) = (
            rig.state.clone(),
            rig.config.clone(),
            rig.devices.clone(),
            rig.sessions.clone(),
            rig.invites.clone(),
            rig.talks.clone(),
            rig.client.clone(),
            rig.platform.clone(),
            rig.peer.clone(),
        );
        let inviting = tokio::spawn(async move {
            SipServer::handle_invite(
                Rig::request(&Rig::invite("port-failed", "Play")),
                peer.local_addr().unwrap(),
                &config,
                &devices,
                &sessions,
                &invites,
                &talks,
                &Some(client),
                &state.pool,
                &platform,
                &Arc::new(SendRtpManager::new()),
            )
            .await
            .unwrap();
        });
        rig.zlm.opened.notified().await;
        rig.deliver_cancel("port-failed", BRANCH).await;
        rig.zlm.release.notify_one();
        inviting.await.unwrap();

        assert_eq!(
            codes(&rig.responses().await),
            [100, 180, 200, 487],
            "a cancelled INVITE must not also be answered with 503"
        );
        assert!(rig.closes().is_empty());
        assert!(rig.sessions.get("port-failed").await.is_none());
        rig._web.abort();
    }

    /// 对讲 INVITE 等端口时 ZLM 开端口失败，而 CANCEL 已经到过：最终应答是 487，不叠 503。
    #[tokio::test]
    async fn a_cancelled_talk_invite_is_not_answered_with_503_when_its_port_failed_to_open() {
        let rig = Rig::start_with(true, true).await;
        let (state, config, devices, sessions, invites, talks, client, platform, peer) = (
            rig.state.clone(),
            rig.config.clone(),
            rig.devices.clone(),
            rig.sessions.clone(),
            rig.invites.clone(),
            rig.talks.clone(),
            rig.client.clone(),
            rig.platform.clone(),
            rig.peer.clone(),
        );
        let inviting = tokio::spawn(async move {
            SipServer::handle_invite(
                Rig::request(&Rig::invite("talk-port-failed", "Talk")),
                peer.local_addr().unwrap(),
                &config,
                &devices,
                &sessions,
                &invites,
                &talks,
                &Some(client),
                &state.pool,
                &platform,
                &Arc::new(SendRtpManager::new()),
            )
            .await
            .unwrap();
        });
        rig.zlm.opened.notified().await;
        rig.deliver_cancel("talk-port-failed", BRANCH).await;
        rig.zlm.release.notify_one();
        inviting.await.unwrap();

        assert_eq!(
            codes(&rig.responses().await),
            [100, 200, 487],
            "a cancelled talk INVITE must not also be answered with 503"
        );
        assert!(rig.closes().is_empty());
        assert!(rig.talks.get("talk-port-failed").await.is_none());
        rig._web.abort();
    }

    /// 事务缓存里的 487 过期或被挤掉了，而那条 INVITE 还在等（比如 ZLM 开端口卡住）：
    /// 同一条 CANCEL 重传仍然只重复 200。
    #[tokio::test]
    async fn a_retransmitted_cancel_is_recognised_without_its_cache_entry() {
        let rig = Rig::start(false).await;
        rig.sessions
            .create("still-waiting", DEVICE, CHANNEL, "Play")
            .await;
        rig.sessions
            .set_inbound_invite("still-waiting", &via(BRANCH), "platform-tag")
            .await;
        rig.deliver_cancel("still-waiting", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [200, 487]);
        crate::sip::gb28181::invite_txn::invite_txn_cache()
            .retain(|key, _| key.call_id != "still-waiting");

        rig.deliver_cancel("still-waiting", BRANCH).await;
        assert_eq!(codes(&rig.responses().await), [200]);
        rig._web.abort();
    }

    // ── B50：入站 INVITE 的来电方闸门 ─────────────────────────────────────
    //
    // 此前 handle_invite 不看来电方是谁：任何能访问 SIP 端口的主机报一个设备号、
    // 带一段 SDP 发一条 INVITE，平台就给它开收流端口。

    async fn device_row(pool: &crate::db::Pool, ip: &str) {
        crate::dispatch_exec!(pool, |p| {
            sqlx::query(
                "INSERT INTO gb_device (device_id, ip, port, on_line, create_time, update_time) \
                 VALUES (?, ?, 5060, 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00') \
                 ON CONFLICT(device_id) DO UPDATE SET ip = excluded.ip, on_line = 1",
            )
            .bind(DEVICE)
            .bind(ip)
            .execute(p)
        })
        .unwrap();
    }

    /// 从没在平台登记过的来电方：403，不开端口、不建会话；应答带上原事务的各个头。
    #[tokio::test]
    async fn an_invite_from_a_caller_that_never_registered_is_refused_without_opening_a_port() {
        const STRANGER: &str = "34020000009999000001";
        let rig = Rig::start(false).await;
        rig.deliver_invite(
            &Rig::invite_from(STRANGER, "gate-stranger", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;

        let responses = rig.responses().await;
        assert_eq!(codes(&responses), [403]);
        let refusal = &responses[0];
        assert_eq!(header(refusal, "Call-ID"), "gate-stranger");
        assert_eq!(header(refusal, "CSeq"), "1 INVITE");
        assert_eq!(
            header(refusal, "From"),
            format!("<sip:{STRANGER}@device>;tag=device")
        );
        assert_eq!(
            rig.opens(),
            0,
            "no RTP port may be opened for an unknown caller"
        );
        assert!(
            rig.sessions.get("gate-unregistered").await.is_none(),
            "no session may be created"
        );
        rig._web.abort();
    }

    /// 登记过但注册已过期（`unregister` 只标离线、地址还留着）：不再算已登记，403。
    #[tokio::test]
    async fn an_invite_from_a_device_whose_registration_expired_is_refused() {
        let rig = Rig::start(false).await;
        // 先确认它此刻是被认的，再看登记过期后的差别。
        rig.deliver_invite(
            &Rig::invite("gate-before-expiry", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;
        assert_eq!(codes(&rig.responses().await), [100, 180, 200]);
        assert_eq!(rig.opens(), 1);

        rig.devices.unregister(DEVICE).await;
        rig.deliver_invite(
            &Rig::invite("gate-expired", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;
        assert_eq!(codes(&rig.responses().await), [403]);
        assert_eq!(rig.opens(), 1, "no additional port may be opened");
        assert!(
            rig.sessions.get("gate-expired").await.is_none(),
            "no session may be created"
        );
        rig._web.abort();
    }

    /// 登记地址与来源 IP 不一致（冒用在线设备编号的另一台主机）：403。
    #[tokio::test]
    async fn an_invite_from_another_address_than_the_registered_one_is_refused() {
        let rig = Rig::start(false).await;
        rig.devices
            .register(DEVICE, "192.0.2.10:5060".parse().unwrap())
            .await;
        rig.deliver_invite(
            &Rig::invite("gate-spoofed", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;

        assert_eq!(codes(&rig.responses().await), [403]);
        assert_eq!(rig.opens(), 0);
        rig._web.abort();
    }

    /// 来源 IP 与登记一致（端口不同也算）：照常 100 / 180 / 200，开一个端口。
    /// Rig 把 DEVICE 登记在 127.0.0.1:5060，对端用的是另一个端口。
    #[tokio::test]
    async fn an_invite_from_the_registered_address_is_answered() {
        let rig = Rig::start(false).await;
        rig.deliver_invite(
            &Rig::invite("gate-known", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;

        assert_eq!(codes(&rig.responses().await), [100, 180, 200]);
        assert_eq!(rig.opens(), 1);
        rig._web.abort();
    }

    /// 内存里没有时查库里登记的地址 —— 与 Keepalive 闸门同一口径。
    #[tokio::test]
    async fn an_invite_is_checked_against_the_address_stored_in_the_database_when_memory_has_none()
    {
        let rig = Rig::start_with_no_registered_device(false).await;
        device_row(&rig.state.pool, "192.0.2.10").await;
        rig.deliver_invite(
            &Rig::invite("gate-db-other", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;
        assert_eq!(codes(&rig.responses().await), [403]);

        // 地址对上了但库里是离线行：不认。
        device_row(&rig.state.pool, "127.0.0.1").await;
        crate::dispatch_exec!(&rig.state.pool, |p| {
            sqlx::query("UPDATE gb_device SET on_line = 0 WHERE device_id = ?")
                .bind(DEVICE)
                .execute(p)
        })
        .unwrap();
        rig.deliver_invite(
            &Rig::invite("gate-db-offline", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;
        assert_eq!(codes(&rig.responses().await), [403]);

        crate::dispatch_exec!(&rig.state.pool, |p| {
            sqlx::query("UPDATE gb_device SET on_line = 1 WHERE device_id = ?")
                .bind(DEVICE)
                .execute(p)
        })
        .unwrap();
        rig.deliver_invite(
            &Rig::invite("gate-db-same", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;
        assert_eq!(codes(&rig.responses().await), [100, 180, 200]);
        assert_eq!(rig.opens(), 1);
        rig._web.abort();
    }

    /// 对讲回呼同样过闸门：没登记的来电方拿不到音频端口。
    #[tokio::test]
    async fn a_talk_invite_from_an_unregistered_caller_is_refused() {
        let rig = Rig::start(false).await;
        rig.deliver_invite(
            &Rig::invite_from("34020000009999000002", "gate-talk", "Talk"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;

        assert_eq!(codes(&rig.responses().await), [403]);
        assert_eq!(rig.opens(), 0);
        assert!(
            rig.sessions.get("gate-talk").await.is_none(),
            "no session may be created"
        );
        rig._web.abort();
    }

    /// 上级平台点播本级通道：它不是注册到本级的设备，不按设备判据；
    /// 来电方是已配置的上级平台就放行到级联路径（这里通道不存在，级联路径自己回 404）。
    #[tokio::test]
    async fn an_invite_from_a_configured_upstream_platform_is_not_held_to_the_device_gate() {
        let rig = Rig::start(false).await;
        rig.devices.unregister(DEVICE).await;
        crate::db::platform::add(
            &rig.state.pool,
            "上级",
            DEVICE,
            "192.0.2.20",
            5060,
            "34020000002000000001",
            "UDP",
            "user",
            "password",
            "2026-01-01 00:00:00",
        )
        .await
        .unwrap();
        rig.deliver_invite(
            &Rig::invite("gate-upstream", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;

        let answered = codes(&rig.responses().await);
        assert!(
            !answered.contains(&403),
            "a configured upstream platform must not be refused by the device gate: {answered:?}"
        );
        rig._web.abort();
    }

    /// 来电方没在平台里配置成上级平台时，即使它自称是平台，也按设备判据处理。
    #[tokio::test]
    async fn a_caller_that_only_claims_to_be_an_upstream_platform_is_refused() {
        let rig = Rig::start(false).await;
        rig.devices.unregister(DEVICE).await;
        rig.deliver_invite(
            &Rig::invite("gate-fake-upstream", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;

        assert_eq!(codes(&rig.responses().await), [403]);
        assert_eq!(rig.opens(), 0);
        rig._web.abort();
    }

    /// `[sip] require_registered_invite = false`：回到旧行为，没登记的来电方也被应答。
    #[tokio::test]
    async fn the_invite_gate_can_be_switched_off() {
        let mut rig = Rig::start(false).await;
        Arc::get_mut(&mut rig.config)
            .expect("config is not shared yet")
            .require_registered_invite = false;
        rig.devices.unregister(DEVICE).await;
        rig.deliver_invite(
            &Rig::invite("gate-off", "Play"),
            &Arc::new(SendRtpManager::new()),
        )
        .await;

        assert_eq!(codes(&rig.responses().await), [100, 180, 200]);
        assert_eq!(rig.opens(), 1);
        rig._web.abort();
    }

    // ── B52：级联点播 INVITE 等待应答期间的 CANCEL ─────────────────────────
    //
    // 上级平台点播本级通道时，100/180 之后要等 ZLM 分配发送端口才回 200。这段等待里的
    // CANCEL 此前只得到 481：对话照常应答，端口留着，拉流任务照排。

    // 与 `a_retransmitted_cascade_invite_…` 用例错开编号：拉流队列是进程级的，
    // 并行的两个用例不能拿同一个通道去断言「队列里没有我这一条」。
    const CASCADE_UPSTREAM: &str = "34020000002000000002";
    /// 两个用例各用一个通道：被取消的那条不会入队，正常应答的那条会入队，
    /// 共用一个编号就没法断言「队列里没有我这一条」。
    const CASCADE_CHANNEL: &str = "34020000001310009877";
    const CASCADE_CHANNEL_ANSWERED: &str = "34020000001310009878";
    const CASCADE_CHANNEL_LATE: &str = "34020000001310009879";

    /// 上级平台与它要点播的本级通道。
    async fn seed_upstream_and_channel(rig: &Rig) {
        crate::db::platform::add(
            &rig.state.pool,
            "upstream",
            CASCADE_UPSTREAM,
            "127.0.0.1",
            15062,
            "",
            "UDP",
            "",
            "",
            "2026-01-01 00:00:00",
        )
        .await
        .unwrap();
        crate::dispatch_exec!(&rig.state.pool, |p| {
            sqlx::query(
                "INSERT INTO gb_device_channel (device_id, gb_device_id, name, create_time, update_time, data_type, data_device_id) \
                 VALUES ('34020000001320000001', '34020000001310009877', 'Cascade Camera 2', '2026-01-01', '2026-01-01', 0, 0), \
                 ('34020000001320000001', '34020000001310009878', 'Cascade Camera 3', '2026-01-01', '2026-01-01', 0, 0), \
                 ('34020000001320000001', '34020000001310009879', 'Cascade Camera 4', '2026-01-01', '2026-01-01', 0, 0)",
            )
            .execute(p)
        })
        .unwrap();
    }

    /// 上级平台点播本级通道的 INVITE：From 是上级国标 ID，URI 是本级通道。
    fn cascade_invite(call_id: &str, branch: &str, channel: &'static str) -> String {
        let body = "v=0\r\no=34020000002000000002 0 0 IN IP4 127.0.0.1\r\ns=Play\r\n\
                    c=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 30000 RTP/AVP 96\r\ny=0200000001\r\n";
        format!(
            "INVITE sip:{channel}@127.0.0.1 SIP/2.0\r\nVia: {}\r\n\
             From: <sip:{CASCADE_UPSTREAM}@upstream>;tag=upstream\r\nTo: <sip:{DEVICE}@platform>\r\n\
             Call-ID: {call_id}\r\nCSeq: 1 INVITE\r\n\
             Contact: <sip:{CASCADE_UPSTREAM}@upstream:15062>\r\n\
             Subject: {channel}:0200000001,34020000002000000099:0\r\n\
             Content-Type: application/SDP\r\nMax-Forwards: 70\r\nContent-Length: {}\r\n\r\n{}",
            via(branch),
            body.len(),
            body
        )
    }

    fn cascade_cancel(call_id: &str, branch: &str, channel: &str) -> String {
        format!(
            "CANCEL sip:{channel}@127.0.0.1 SIP/2.0\r\nVia: {}\r\n\
             From: <sip:{CASCADE_UPSTREAM}@upstream>;tag=upstream\r\nTo: <sip:{DEVICE}@platform>\r\n\
             Call-ID: {call_id}\r\nCSeq: 1 CANCEL\r\nMax-Forwards: 70\r\n\
             Content-Length: 0\r\n\r\n",
            via(branch)
        )
    }

    fn cascade_dialog(channel: &str) -> String {
        format!("cascade_{CASCADE_UPSTREAM}_{channel}")
    }

    /// 另一个任务里投递这条 INVITE（它会卡在假 ZLM 的 openRtpServer 上）。
    fn spawn_cascade_invite(
        rig: &Rig,
        call_id: &'static str,
        channel: &'static str,
        send_rtp: Arc<SendRtpManager>,
    ) -> tokio::task::JoinHandle<()> {
        let (state, config, devices, sessions, invites, talks, client, platform, peer) = (
            rig.state.clone(),
            rig.config.clone(),
            rig.devices.clone(),
            rig.sessions.clone(),
            rig.invites.clone(),
            rig.talks.clone(),
            rig.client.clone(),
            rig.platform.clone(),
            rig.peer.clone(),
        );
        tokio::spawn(async move {
            SipServer::handle_invite(
                Rig::request(&cascade_invite(call_id, BRANCH, channel)),
                peer.local_addr().unwrap(),
                &config,
                &devices,
                &sessions,
                &invites,
                &talks,
                &Some(client),
                &state.pool,
                &platform,
                &send_rtp,
            )
            .await
            .unwrap();
        })
    }

    async fn forget_cascade_txn(call_id: &str, channel: &str) {
        let key =
            crate::sip::gb28181::invite_txn::InviteTxnKey::new(call_id, &via(BRANCH), "1 INVITE");
        crate::sip::gb28181::invite_txn::invite_txn_cache().remove(&key);
        cascade_pull_queue()
            .lock()
            .await
            .retain(|request| request.channel_id != channel);
    }

    /// 等发送端口期间的 CANCEL：200（给 CANCEL）加 487（给 INVITE，带平台在 180 里用过的 tag）；
    /// 不发 200，刚分配的端口还回去，不登记对话、不排拉流任务。
    #[tokio::test]
    async fn a_cascade_invite_cancelled_while_its_send_port_was_being_allocated_is_not_answered() {
        let rig = Rig::start(true).await;
        seed_upstream_and_channel(&rig).await;
        forget_cascade_txn("cascade-waiting", CASCADE_CHANNEL).await;
        let send_rtp = Arc::new(SendRtpManager::new());
        let inviting =
            spawn_cascade_invite(&rig, "cascade-waiting", CASCADE_CHANNEL, send_rtp.clone());
        rig.zlm.opened.notified().await;

        SipServer::handle_cancel(
            Rig::request(&cascade_cancel("cascade-waiting", BRANCH, CASCADE_CHANNEL)),
            rig.peer.local_addr().unwrap(),
            &rig.sessions,
            &rig.platform,
        )
        .await
        .unwrap();
        rig.zlm.release.notify_one();
        inviting.await.unwrap();

        let responses = rig.responses().await;
        assert_eq!(codes(&responses), [100, 180, 200, 487]);
        assert_eq!(header(&responses[1], "To"), header(&responses[3], "To"));
        assert_eq!(header(&responses[3], "CSeq"), "1 INVITE");
        assert_eq!(
            rig.closes(),
            [cascade_dialog(CASCADE_CHANNEL)],
            "the send port allocated for the cancelled INVITE was kept"
        );
        assert!(
            send_rtp.get(&cascade_dialog(CASCADE_CHANNEL)).is_none(),
            "a cancelled pull must not be registered as a dialog"
        );
        assert!(
            cascade_pull_queue()
                .lock()
                .await
                .iter()
                .all(|request| request.channel_id != CASCADE_CHANNEL),
            "a cancelled pull must not be queued"
        );
        assert!(rig.sessions.get("cascade-waiting").await.is_none());
        forget_cascade_txn("cascade-waiting", CASCADE_CHANNEL).await;
        rig._web.abort();
    }

    /// 应答之后的迟到 CANCEL：事务条目已经删掉，只回 481；对话仍登记在 SendRtpManager 里。
    #[tokio::test]
    async fn a_late_cancel_for_an_answered_cascade_invite_is_refused() {
        let rig = Rig::start(false).await;
        seed_upstream_and_channel(&rig).await;
        forget_cascade_txn("cascade-answered", CASCADE_CHANNEL_LATE).await;
        let send_rtp = Arc::new(SendRtpManager::new());
        rig.deliver_invite(
            &cascade_invite("cascade-answered", BRANCH, CASCADE_CHANNEL_LATE),
            &send_rtp,
        )
        .await;
        assert_eq!(codes(&rig.responses().await), [100, 180, 200]);
        assert!(send_rtp
            .get(&cascade_dialog(CASCADE_CHANNEL_LATE))
            .is_some());
        // 应答之后 SessionManager 里不留这条事务：对话归 SendRtpManager。留着的话，
        // 等事务缓存过期，上级重传的 INVITE 会被「等待期间的重传」那段当成还没应答，
        // 只得到 180 而不再是 200。
        assert!(
            rig.sessions.get("cascade-answered").await.is_none(),
            "the answered INVITE must not stay registered as pending"
        );

        SipServer::handle_cancel(
            Rig::request(&cascade_cancel(
                "cascade-answered",
                BRANCH,
                CASCADE_CHANNEL_LATE,
            )),
            rig.peer.local_addr().unwrap(),
            &rig.sessions,
            &rig.platform,
        )
        .await
        .unwrap();
        assert_eq!(codes(&rig.responses().await), [481]);
        assert!(
            send_rtp
                .get(&cascade_dialog(CASCADE_CHANNEL_LATE))
                .is_some(),
            "a late CANCEL must not touch the answered dialog"
        );
        assert_eq!(rig.closes(), Vec::<String>::new());
        send_rtp.close(&cascade_dialog(CASCADE_CHANNEL_LATE));
        forget_cascade_txn("cascade-answered", CASCADE_CHANNEL_LATE).await;
        rig._web.abort();
    }

    /// 等待期间同一事务的 INVITE 重传：只重发 180（沿用第一次的 To tag），不再开第二个端口；
    /// 之后第一次处理照常以 200 应答。
    #[tokio::test]
    async fn a_cascade_invite_retransmitted_while_waiting_only_repeats_ringing() {
        let rig = Rig::start(true).await;
        seed_upstream_and_channel(&rig).await;
        forget_cascade_txn("cascade-retransmit", CASCADE_CHANNEL_ANSWERED).await;
        let send_rtp = Arc::new(SendRtpManager::new());
        let inviting = spawn_cascade_invite(
            &rig,
            "cascade-retransmit",
            CASCADE_CHANNEL_ANSWERED,
            send_rtp.clone(),
        );
        rig.zlm.opened.notified().await;

        let retransmitted = spawn_cascade_invite(
            &rig,
            "cascade-retransmit",
            CASCADE_CHANNEL_ANSWERED,
            send_rtp.clone(),
        );
        tokio::time::timeout(Duration::from_secs(3), retransmitted)
            .await
            .expect("the retransmission must not wait for a second port")
            .unwrap();
        assert_eq!(
            rig.opens(),
            1,
            "the retransmission opened another send port"
        );

        rig.zlm.release.notify_one();
        inviting.await.unwrap();
        let responses = rig.responses().await;
        assert_eq!(codes(&responses), [100, 180, 180, 200]);
        assert_eq!(
            header(&responses[1], "To"),
            header(&responses[2], "To"),
            "the repeated 180 must carry the tag the first one used"
        );
        assert_eq!(header(&responses[1], "To"), header(&responses[3], "To"));
        assert!(send_rtp
            .get(&cascade_dialog(CASCADE_CHANNEL_ANSWERED))
            .is_some());
        send_rtp.close(&cascade_dialog(CASCADE_CHANNEL_ANSWERED));
        forget_cascade_txn("cascade-retransmit", CASCADE_CHANNEL_ANSWERED).await;
        rig._web.abort();
    }
}
