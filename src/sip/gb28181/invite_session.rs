use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, PartialEq)]
pub enum StreamType {
    Play,
    Playback,
    Download,
    Talk,
    Broadcast,
}

#[derive(Debug, Clone)]
pub struct SdpInfo {
    pub session_name: String,
    pub connection_info: String,
    pub media_lines: Vec<MediaLine>,
    pub origin: String,
    pub bandwidth: Option<String>,
    pub timing: String,
}

#[derive(Debug, Clone)]
pub struct MediaLine {
    pub media: String,
    pub port: u16,
    pub proto: String,
    pub format: String,
    pub rtpmap: Option<String>,
    pub fmtp: Option<String>,
    pub sendrecv: Option<String>,
    pub track_id: Option<String>,
}

impl SdpInfo {
    pub fn parse(sdp: &str) -> Option<Self> {
        let mut session_name = String::new();
        let mut connection_info = String::new();
        let mut origin = String::new();
        let mut timing = String::new();
        let mut bandwidth = None;
        let mut media_lines = Vec::new();
        let mut current_media: Option<MediaLine> = None;

        for line in sdp.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let (key, value) = if let Some(pos) = line.find('=') {
                (&line[..pos], &line[pos + 1..])
            } else {
                continue;
            };

            match key {
                "v" => {}
                "o" => origin = value.to_string(),
                "s" => session_name = value.to_string(),
                "c" => connection_info = value.to_string(),
                "t" => timing = value.to_string(),
                "b" => bandwidth = Some(value.to_string()),
                "m" => {
                    if let Some(media) = current_media.take() {
                        media_lines.push(media);
                    }
                    let parts: Vec<&str> = value.split_whitespace().collect();
                    if parts.len() >= 3 {
                        current_media = Some(MediaLine {
                            media: parts[0].to_string(),
                            port: parts[1].parse().unwrap_or(0),
                            proto: parts.get(2).unwrap_or(&"").to_string(),
                            format: parts.get(3).unwrap_or(&"").to_string(),
                            rtpmap: None,
                            fmtp: None,
                            sendrecv: None,
                            track_id: None,
                        });
                    }
                }
                "a" => {
                    if let Some(ref mut media) = current_media {
                        if value.starts_with("rtpmap:") {
                            media.rtpmap = Some(value.to_string());
                        } else if value.starts_with("fmtp:") {
                            media.fmtp = Some(value.to_string());
                        } else if value.starts_with("sendonly")
                            || value.starts_with("recvonly")
                            || value.starts_with("sendrecv")
                            || value.starts_with("inactive")
                        {
                            media.sendrecv = Some(value.to_string());
                        } else if value.starts_with("track:") {
                            media.track_id = Some(value.to_string());
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(media) = current_media {
            media_lines.push(media);
        }

        Some(SdpInfo {
            session_name,
            connection_info,
            media_lines,
            origin,
            bandwidth,
            timing,
        })
    }

    pub fn get_video_port(&self) -> Option<u16> {
        self.media_lines
            .iter()
            .find(|m| m.media == "video")
            .map(|m| m.port)
    }

    pub fn get_audio_port(&self) -> Option<u16> {
        self.media_lines
            .iter()
            .find(|m| m.media == "audio")
            .map(|m| m.port)
    }

    pub fn get_ssrc(&self) -> Option<String> {
        for media in &self.media_lines {
            if let Some(ref rtpmap) = media.rtpmap {
                if rtpmap.contains("PS/90000") {
                    return media.track_id.clone();
                }
            }
        }
        None
    }

    pub fn has_video(&self) -> bool {
        self.media_lines.iter().any(|m| m.media == "video")
    }

    pub fn has_audio(&self) -> bool {
        self.media_lines.iter().any(|m| m.media == "audio")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipRoutingHeaders {
    pub contacts: Vec<String>,
    /// Response order; constructing the route set requires SIP route processing.
    pub record_routes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct InviteSession {
    pub call_id: String,
    pub device_id: String,
    pub channel_id: String,
    pub stream_type: StreamType,
    pub ssrc: Option<String>,
    pub device_ip: String,
    pub device_port: u16,
    pub zlm_stream_id: Option<String>,
    pub zlm_app: String,
    pub media_port: u16,
    /// 平台为这个对话在 ZLM 上打开的收流端口，开端口时记下。
    ///
    /// `media_port` 的含义不固定（入站 SDP 里它是设备的端口），所以单独用这一列
    /// 对照回调里的端口：`on_rtp_server_timeout` 报的端口与它不同，这条回调就属于
    /// 之前用同一个流名的对话。
    pub rtp_port: Option<u16>,
    pub audio_port: Option<u16>,
    pub status: InviteSessionStatus,
    pub created_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub peer_addr: SocketAddr,
    /// Actual transport selected for the outbound INVITE; None means unknown.
    pub signaling_transport: Option<String>,
    pub actual_signaling_peer: Option<SocketAddr>,
    /// Raw To header from the INVITE 200 response; never reconstruct it from current configuration.
    pub original_to_header: Option<String>,
    pub original_request_uri: Option<String>,
    pub original_routing_headers: Option<SipRoutingHeaders>,
    pub sdp_request: Option<String>,
    pub sdp_response: Option<String>,
    pub timeout_seconds: u64,
    /// 本端 From 头的 tag。
    ///
    /// 发 BYE 时**必须**与 INVITE 的 From tag 一致（RFC 3261 §12.2.2：
    /// 对话由 Call-ID + 本地 tag + 远端 tag 三元组标识）。此前
    /// `send_session_bye` 每次重新 `generate_tag()`，设备侧匹配不到对话，
    /// 典型响应是 `481 Call/Transaction Does Not Exist` —— 设备不会停止推流。
    pub local_tag: Option<String>,
    /// 对端 To 头的 tag（来自 200 OK 的 `To` 头）。
    ///
    /// 出站 INVITE 的对端 tag 只在 200 OK 里出现，必须回填进会话，
    /// 否则 BYE 的 To 头 missing tag，同样会被设备判为 481。
    pub remote_tag: Option<String>,
    /// 本对话最近一次由平台发出的请求 CSeq 序号，初始值为 INVITE 的 CSeq。
    ///
    /// RFC 3261 §12.2.1.1：对话内请求的 CSeq 必须严格递增，
    /// BYE/INFO 用 `invite_cseq + 1`（此前一律硬编码 `BYE 1`，与
    /// `INVITE 1` 相等 → 设备按乱序请求拒绝）。
    pub invite_cseq: u32,
    /// 对话是否由持久化日志在进程重启后重建。
    ///
    /// 这类对话的 CSeq 基准只存在于日志里：日志不可用时不能发送对话内请求，
    /// 否则可能复用设备已经见过的序号。
    pub recovered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteSessionStatus {
    Pending,
    Inviting,
    Ringing,
    Active,
    Terminating,
    Terminated,
}

/// 对话内请求（回放控制、BYE）发往哪一个对话，按状态区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestTarget {
    /// 活动对话，通常情形。
    ActiveDialog,
    /// 被 [`InviteSessionManager::claim_media_loss_cleanup`] 认领的对话。它已经是
    /// `Terminating` —— 正是这个状态挡住了同时到达的停止请求和回放控制 ——
    /// 所以只有认领者自己的 BYE 可以在它上面预留序号。
    ClaimedDialog,
}

impl RequestTarget {
    fn accepts(self, status: InviteSessionStatus) -> bool {
        match self {
            Self::ActiveDialog => status == InviteSessionStatus::Active,
            Self::ClaimedDialog => status == InviteSessionStatus::Terminating,
        }
    }
}

impl InviteSession {
    pub fn new(
        call_id: &str,
        device_id: &str,
        channel_id: &str,
        stream_type: StreamType,
        peer_addr: SocketAddr,
    ) -> Self {
        let app = Self::default_app_for_stream_type(&stream_type);
        Self {
            call_id: call_id.to_string(),
            device_id: device_id.to_string(),
            channel_id: channel_id.to_string(),
            stream_type,
            ssrc: None,
            device_ip: String::new(),
            device_port: 0,
            zlm_stream_id: None,
            zlm_app: app,
            media_port: 0,
            rtp_port: None,
            audio_port: None,
            status: InviteSessionStatus::Pending,
            created_at: Utc::now(),
            last_activity: Utc::now(),
            peer_addr,
            signaling_transport: None,
            actual_signaling_peer: None,
            original_to_header: None,
            original_request_uri: None,
            original_routing_headers: None,
            sdp_request: None,
            sdp_response: None,
            timeout_seconds: 60,
            local_tag: None,
            remote_tag: None,
            invite_cseq: 1,
            recovered: false,
        }
    }

    fn default_app_for_stream_type(stream_type: &StreamType) -> String {
        match stream_type {
            StreamType::Play => "rtp".to_string(),
            StreamType::Playback => "playback".to_string(),
            StreamType::Download => "download".to_string(),
            StreamType::Talk => "talk".to_string(),
            StreamType::Broadcast => "broadcast".to_string(),
        }
    }

    pub fn set_device_info(&mut self, ip: &str, port: u16) {
        self.device_ip = ip.to_string();
        self.device_port = port;
    }

    pub fn set_sdp(&mut self, sdp: &str) {
        if let Some(sdp_info) = SdpInfo::parse(sdp) {
            self.media_port = sdp_info.get_video_port().unwrap_or(0);
            self.audio_port = sdp_info.get_audio_port();
            self.ssrc = sdp_info.get_ssrc();
        }
        self.sdp_request = Some(sdp.to_string());
    }

    /// 记录设备在 200 OK 里返回的应答 SDP。
    ///
    /// 与 `set_sdp`（记录**请求** SDP）分开：应答里的 `m=` 端口代表设备
    /// 实际推流的目标端口，TCP 被动模式下与请求端口不同，是不能互相覆盖的
    /// 两条信息。
    pub fn set_sdp_response(&mut self, sdp: &str) {
        // 应答 SDP 里的 c=/m= 是设备侧信息；只记录文本，不覆盖请求侧的
        // media_port/ssrc（请求侧是 ZLM 收流端口与 SSRC，二者语义不同）。
        self.sdp_response = Some(sdp.to_string());
    }

    /// 记录平台为这个对话打开的 ZLM 收流端口。
    pub fn set_rtp_port(&mut self, port: u16) {
        self.rtp_port = Some(port);
    }

    pub fn set_zlm_stream(&mut self, stream_id: &str, app: &str) {
        self.zlm_stream_id = Some(stream_id.to_string());
        self.zlm_app = app.to_string();
    }

    /// 记录对话标识（本地 From tag / 对端 To tag / INVITE 的 CSeq 序号）。
    ///
    /// 出站 INVITE 发出后立刻记录本地 tag 与 CSeq；对端 tag 要等 200 OK
    /// 到达时再回填（见 `SipServer::handle_response`）。
    pub fn set_local_dialog(&mut self, local_tag: &str, invite_cseq: u32) {
        self.local_tag = Some(local_tag.to_string());
        self.invite_cseq = invite_cseq;
    }

    pub fn set_remote_tag(&mut self, remote_tag: &str) {
        self.remote_tag = Some(remote_tag.to_string());
    }

    /// 构造 BYE 需要的 CSeq 序号：对话内必须严格递增。
    pub fn bye_cseq(&self) -> u32 {
        self.invite_cseq.saturating_add(1)
    }

    pub fn is_active(&self) -> bool {
        self.status == InviteSessionStatus::Active
    }

    pub fn update_activity(&mut self) {
        self.last_activity = Utc::now();
    }
}

/// The dialog is of the claimed type and owns the claimed ZLM stream.
fn dialog_is_claimable(session: &InviteSession, stream_id: &str, stream_type: &StreamType) -> bool {
    session.stream_type == *stream_type && session.zlm_stream_id.as_deref() == Some(stream_id)
}

impl crate::state::StreamState for InviteSession {
    fn stream_id(&self) -> &str {
        self.zlm_stream_id.as_deref().unwrap_or(&self.call_id)
    }
    fn app(&self) -> &str {
        &self.zlm_app
    }
    fn status(&self) -> crate::state::StreamStatus {
        use InviteSessionStatus::*;
        match self.status {
            Active => crate::state::StreamStatus::Active,
            Pending | Inviting | Ringing => crate::state::StreamStatus::Pushing,
            Terminating | Terminated => crate::state::StreamStatus::Stopped,
        }
    }
    fn set_status(&mut self, status: crate::state::StreamStatus) {
        use crate::state::StreamStatus;
        self.status = match status {
            StreamStatus::Ready | StreamStatus::Pushing => InviteSessionStatus::Inviting,
            StreamStatus::Active => InviteSessionStatus::Active,
            StreamStatus::Stopped | StreamStatus::Failed => InviteSessionStatus::Terminated,
        };
    }
    fn media_server_id(&self) -> Option<&str> {
        None
    }
    fn device_id(&self) -> Option<&str> {
        Some(&self.device_id)
    }
    fn channel_id(&self) -> Option<&str> {
        Some(&self.channel_id)
    }
}

pub struct InviteSessionManager {
    sessions: Arc<RwLock<HashMap<String, InviteSession>>>,
    live_stream_locks: [tokio::sync::Mutex<()>; 256],
    leases: std::sync::Mutex<HashMap<String, super::ssrc::SsrcLease>>,
    /// E1: 可选 StateStore，让活跃会话在多节点之间共享
    state_store: Option<Arc<crate::state_store::StateStore>>,
    /// 会话结束（进入 `Terminated` 或被移除）时的通知；由 SIP 层用来收尾持久化日志。
    termination_sink: std::sync::Mutex<Option<TerminationSink>>,
}

pub type TerminationSink = Arc<dyn Fn(&InviteSession) + Send + Sync>;

impl InviteSessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            live_stream_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            leases: std::sync::Mutex::new(HashMap::new()),
            state_store: None,
            termination_sink: std::sync::Mutex::new(None),
        }
    }

    pub fn set_termination_sink(&self, sink: TerminationSink) {
        *self
            .termination_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    fn notify_terminated(&self, sessions: &[InviteSession]) {
        let sink = self
            .termination_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(sink) = sink else {
            return;
        };
        for session in sessions {
            sink(session);
        }
    }

    pub(crate) fn live_stream_lock(&self, stream_id: &str) -> &tokio::sync::Mutex<()> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        stream_id.hash(&mut hasher);
        &self.live_stream_locks[(hasher.finish() as usize) % self.live_stream_locks.len()]
    }

    /// E1: 注入 StateStore
    pub fn set_state_store(&mut self, store: Arc<crate::state_store::StateStore>) {
        self.state_store = Some(store);
    }

    /// E1: 把单个会话状态同步到 StateStore
    fn sync_to_store(&self, session: &InviteSession) {
        if let Some(ref store) = self.state_store {
            store.set_invite_session(
                &session.call_id,
                crate::state_store::InviteSessionState {
                    call_id: session.call_id.clone(),
                    device_id: session.device_id.clone(),
                    channel_id: session.channel_id.clone(),
                    session_type: format!("{:?}", session.stream_type),
                    zlm_stream_id: session.zlm_stream_id.clone(),
                    status: format!("{:?}", session.status),
                    created_at: session.created_at,
                    last_activity: session.last_activity,
                },
            );
        }
    }

    pub async fn create(&self, session: InviteSession) -> String {
        let call_id = session.call_id.clone();
        // E1: 同步 StateStore
        self.sync_to_store(&session);
        let mut sessions = self.sessions.write().await;
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&call_id);
        sessions.insert(call_id.clone(), session);
        call_id
    }

    pub async fn create_owned(
        &self,
        session: InviteSession,
        lease: super::ssrc::SsrcLease,
    ) -> String {
        let call_id = session.call_id.clone();
        self.sync_to_store(&session);
        let mut sessions = self.sessions.write().await;
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(call_id.clone(), lease);
        sessions.insert(call_id.clone(), session);
        call_id
    }

    pub async fn get(&self, call_id: &str) -> Option<InviteSession> {
        self.sessions.read().await.get(call_id).cloned()
    }

    /// Transfer the allocation out of the dialog before its cleanup drops it.
    pub(crate) fn take_owned_ssrc(&self, call_id: &str) -> Option<super::ssrc::SsrcLease> {
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_id)
    }

    /// 为活动回放对话原子分配下一个本端请求 CSeq。
    /// 发送失败也保留已分配的序号，避免重试与并发请求复用它。
    pub async fn reserve_playback_cseq(
        &self,
        call_id: &str,
        device_id: &str,
        channel_id: &str,
        target: RequestTarget,
    ) -> Option<(InviteSession, u32)> {
        let mut guard = self.sessions.write().await;
        let session = guard.get_mut(call_id)?;
        if session.device_id != device_id
            || session.channel_id != channel_id
            || session.stream_type != StreamType::Playback
            || !target.accepts(session.status)
            || !session
                .local_tag
                .as_deref()
                .is_some_and(|tag| !tag.is_empty())
            || !session
                .remote_tag
                .as_deref()
                .is_some_and(|tag| !tag.is_empty())
        {
            return None;
        }
        let cseq = session.invite_cseq.checked_add(1)?;
        session.invite_cseq = cseq;
        session.update_activity();
        let snapshot = session.clone();
        drop(guard);
        self.sync_to_store(&snapshot);
        Some((snapshot, cseq))
    }

    /// Apply a durable reservation only if the dialog has not left the state the
    /// reservation was made in.
    pub async fn advance_playback_cseq(
        &self,
        call_id: &str,
        expected: u32,
        reserved: u32,
        target: RequestTarget,
    ) -> Option<InviteSession> {
        let mut sessions = self.sessions.write().await;
        let session = sessions.get_mut(call_id)?;
        if session.stream_type != StreamType::Playback
            || !target.accepts(session.status)
            || session.invite_cseq != expected
            || reserved < expected
        {
            return None;
        }
        session.invite_cseq = reserved;
        session.update_activity();
        let snapshot = session.clone();
        drop(sessions);
        self.sync_to_store(&snapshot);
        Some(snapshot)
    }

    pub async fn get_mut(
        &self,
        _call_id: &str,
    ) -> Option<tokio::sync::RwLockWriteGuard<'_, HashMap<String, InviteSession>>> {
        Some(self.sessions.write().await)
    }

    /// Claim exactly one active dialog of the given type for cleanup.
    ///
    /// Media-loss cleanup claims before it acts: the same loss is reported several
    /// times (timeout hook, one unregister per schema, hook retries), and a dialog
    /// must be ended once. The type is part of the claim because live reuses the
    /// stream name `{device}_{channel}`; claiming by type cannot take a playback or
    /// download dialog that happens to share the name.
    pub async fn claim_media_loss_cleanup(
        &self,
        call_id: &str,
        stream_id: &str,
        stream_type: &StreamType,
    ) -> Option<InviteSession> {
        let mut sessions = self.sessions.write().await;
        let session = sessions.get_mut(call_id)?;
        if !dialog_is_claimable(session, stream_id, stream_type)
            || session.status != InviteSessionStatus::Active
        {
            return None;
        }
        session.status = InviteSessionStatus::Terminating;
        session.update_activity();
        self.sync_to_store(session);
        Some(session.clone())
    }

    /// Give a claimed dialog back when its BYE could not be sent.
    ///
    /// A dialog that ended meanwhile (the device sent its own BYE) is left as it is:
    /// releasing must never revive it.
    pub async fn release_media_loss_cleanup(
        &self,
        call_id: &str,
        stream_id: &str,
        stream_type: &StreamType,
    ) {
        let mut sessions = self.sessions.write().await;
        if let Some(session) = sessions.get_mut(call_id) {
            if !dialog_is_claimable(session, stream_id, stream_type)
                || session.status != InviteSessionStatus::Terminating
            {
                return;
            }
            session.status = InviteSessionStatus::Active;
            session.update_activity();
            self.sync_to_store(session);
        }
    }

    pub async fn update(&self, session: &InviteSession) {
        let mut guard = self.sessions.write().await;
        if guard
            .get(&session.call_id)
            .is_some_and(|current| current.status == InviteSessionStatus::Terminated)
        {
            return;
        }
        guard.insert(session.call_id.clone(), session.clone());
        if session.status == InviteSessionStatus::Terminated {
            self.leases
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.call_id);
        }
        // E1: 同步 StateStore
        self.sync_to_store(session);
        drop(guard);
        if session.status == InviteSessionStatus::Terminated {
            self.notify_terminated(std::slice::from_ref(session));
        }
    }

    pub async fn remove(&self, call_id: &str) -> Option<InviteSession> {
        // E1: 同步 StateStore 删除
        if let Some(ref store) = self.state_store {
            store.remove_invite_session(call_id);
        }
        let mut sessions = self.sessions.write().await;
        self.leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_id);
        let removed = sessions.remove(call_id);
        drop(sessions);
        if let Some(session) = removed.as_ref() {
            self.notify_terminated(std::slice::from_ref(session));
        }
        removed
    }

    /// 收到 200 OK 后回填对端 tag / 应答 SDP，并把会话置为 `Active`。
    ///
    /// 对端 tag 只出现在 200 OK 的 `To` 头里，必须在这里落库，
    /// 否则后续 BYE 的 To 头缺 tag，设备按"对话不存在"处理。
    pub async fn mark_answered(
        &self,
        call_id: &str,
        remote_tag: Option<&str>,
        sdp_response: Option<&str>,
    ) -> bool {
        let mut guard = self.sessions.write().await;
        let Some(session) = guard.get_mut(call_id) else {
            return false;
        };
        if session.status == InviteSessionStatus::Terminated {
            return false;
        }
        if let Some(tag) = remote_tag.filter(|t| !t.is_empty()) {
            session.set_remote_tag(tag);
        }
        if let Some(sdp) = sdp_response {
            session.set_sdp_response(sdp);
        }
        session.status = InviteSessionStatus::Active;
        session.update_activity();
        let snapshot = session.clone();
        drop(guard);
        self.sync_to_store(&snapshot);
        true
    }

    /// 按设备/通道回填 ZLM 流标识。
    ///
    /// 出站 INVITE 发出时还不知道 ZLM 会给哪个 stream_id 收流
    /// （要等 `openRtpServer` 之后的媒体到达），因此这条信息在
    /// 媒体就绪后回填，供 BYE 时释放 RTP 端口使用。
    pub async fn set_zlm_stream_by_device_channel(
        &self,
        device_id: &str,
        channel_id: &str,
        stream_id: &str,
        app: &str,
    ) -> bool {
        let mut guard = self.sessions.write().await;
        let Some(session) = guard.values_mut().find(|s| {
            s.device_id == device_id
                && s.channel_id == channel_id
                && s.status != InviteSessionStatus::Terminated
        }) else {
            return false;
        };
        session.set_zlm_stream(stream_id, app);
        let snapshot = session.clone();
        drop(guard);
        self.sync_to_store(&snapshot);
        true
    }

    /// 按 Call-ID 回填 ZLM 流标识。
    ///
    /// 同一设备通道可以同时存在直播、回放和下载会话，因此新的调用路径
    /// 不得再按设备/通道模糊选择会话。
    pub async fn set_zlm_stream_by_call_id(
        &self,
        call_id: &str,
        stream_id: &str,
        app: &str,
    ) -> bool {
        let mut guard = self.sessions.write().await;
        let Some(session) = guard.get_mut(call_id) else {
            return false;
        };
        session.set_zlm_stream(stream_id, app);
        let snapshot = session.clone();
        drop(guard);
        self.sync_to_store(&snapshot);
        true
    }

    pub async fn set_signaling_route(
        &self,
        call_id: &str,
        transport: &str,
        peer: SocketAddr,
    ) -> bool {
        let mut guard = self.sessions.write().await;
        let Some(session) = guard.get_mut(call_id) else {
            return false;
        };
        session.signaling_transport = Some(transport.to_owned());
        session.actual_signaling_peer = Some(peer);
        let snapshot = session.clone();
        drop(guard);
        self.sync_to_store(&snapshot);
        true
    }

    pub async fn set_original_to_header(
        &self,
        call_id: &str,
        to_header: &str,
        remote_tag: Option<&str>,
    ) -> bool {
        let mut guard = self.sessions.write().await;
        let Some(session) = guard.get_mut(call_id) else {
            return false;
        };
        if session.original_to_header.is_some()
            || to_header.is_empty()
            || remote_tag.is_none_or(str::is_empty)
            || session.remote_tag.as_deref() != remote_tag
        {
            return false;
        }
        session.original_to_header = Some(to_header.to_owned());
        true
    }

    pub async fn set_original_request_uri(&self, call_id: &str, uri: &str) -> bool {
        let mut guard = self.sessions.write().await;
        let Some(session) = guard.get_mut(call_id) else {
            return false;
        };
        if session.original_request_uri.is_some() || uri.is_empty() {
            return false;
        }
        session.original_request_uri = Some(uri.to_owned());
        true
    }

    pub async fn set_original_routing_headers(
        &self,
        call_id: &str,
        remote_tag: Option<&str>,
        headers: SipRoutingHeaders,
    ) -> bool {
        let mut guard = self.sessions.write().await;
        let Some(session) = guard.get_mut(call_id) else {
            return false;
        };
        if session.stream_type != StreamType::Playback
            || session.original_routing_headers.is_some()
            || remote_tag.is_none_or(str::is_empty)
            || session.remote_tag.as_deref() != remote_tag
        {
            return false;
        }
        session.original_routing_headers = Some(headers);
        true
    }

    pub async fn get_by_device_channel(
        &self,
        device_id: &str,
        channel_id: &str,
    ) -> Option<InviteSession> {
        let guard = self.sessions.read().await;
        // Consider sessions that are not terminated (Inviting, Ringing, Active)
        guard
            .values()
            .find(|s| {
                s.device_id == device_id
                    && s.channel_id == channel_id
                    && s.status != InviteSessionStatus::Terminated
            })
            .cloned()
    }

    /// 返回指定业务类型中最新的未终止会话。
    pub async fn get_latest_by_device_channel_type(
        &self,
        device_id: &str,
        channel_id: &str,
        stream_type: StreamType,
    ) -> Option<InviteSession> {
        let guard = self.sessions.read().await;
        guard
            .values()
            .filter(|session| {
                session.device_id == device_id
                    && session.channel_id == channel_id
                    && session.stream_type == stream_type
                    && session.status != InviteSessionStatus::Terminated
            })
            .max_by_key(|session| session.created_at)
            .cloned()
    }

    /// 按 ZLM 流标识查找未终止会话，供媒体 hook 精确清理。
    pub async fn get_by_zlm_stream_id(&self, stream_id: &str) -> Option<InviteSession> {
        let guard = self.sessions.read().await;
        guard
            .values()
            .filter(|session| {
                session.zlm_stream_id.as_deref() == Some(stream_id)
                    && session.status != InviteSessionStatus::Terminated
            })
            .max_by_key(|session| session.created_at)
            .cloned()
    }

    pub async fn get_active_sessions(&self) -> Vec<InviteSession> {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| s.is_active())
            .cloned()
            .collect()
    }

    pub async fn get_pending_sessions(&self) -> Vec<InviteSession> {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| {
                s.status == InviteSessionStatus::Pending
                    || s.status == InviteSessionStatus::Inviting
                    || s.status == InviteSessionStatus::Ringing
            })
            .cloned()
            .collect()
    }

    pub async fn cleanup_expired(&self, max_age_secs: i64) -> Vec<String> {
        let now = Utc::now();
        let mut guard = self.sessions.write().await;
        let mut removed = Vec::new();
        let mut ended = Vec::new();

        guard.retain(|call_id, session| {
            let age = (now - session.last_activity).num_seconds();
            if age > max_age_secs && session.status == InviteSessionStatus::Terminated {
                removed.push(call_id.clone());
                ended.push(session.clone());
                return false;
            }
            true
        });
        drop(guard);
        self.notify_terminated(&ended);
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        for call_id in &removed {
            leases.remove(call_id);
        }

        // E1: 同步删除 StateStore 中的过期会话
        if let Some(ref store) = self.state_store {
            for call_id in &removed {
                store.remove_invite_session(call_id);
            }
        }

        removed
    }

    pub async fn update_status(&self, call_id: &str, status: InviteSessionStatus) {
        let mut guard = self.sessions.write().await;
        let mut ended = None;
        if let Some(session) = guard.get_mut(call_id) {
            if session.status == InviteSessionStatus::Terminated {
                return;
            }
            session.status = status;
            if session.status == InviteSessionStatus::Terminated {
                self.leases
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(call_id);
                ended = Some(session.clone());
            }
            session.last_activity = Utc::now();
            // E1: 同步 StateStore
            self.sync_to_store(session);
        }
        drop(guard);
        if let Some(session) = ended.as_ref() {
            self.notify_terminated(std::slice::from_ref(session));
        }
    }

    pub async fn find_by_call_id(&self, call_id: &str) -> Option<InviteSession> {
        self.sessions.read().await.get(call_id).cloned()
    }

    pub async fn is_stream_active(&self, device_id: &str, channel_id: &str) -> bool {
        self.get_by_device_channel(device_id, channel_id)
            .await
            .map(|s| s.is_active())
            .unwrap_or(false)
    }
}

impl Default for InviteSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// INVITE SDP 构造统一委托给 `sdp_builder`。
//
// 这里曾经有一份手写实现，与 `sdp_builder.rs`（同样存在但当时无人调用）
// 以及 `talk.rs::build_talk_sdp` 三者并存，且互相矛盾：
//   * 方向：本文件写死 `a=sendonly`，`sdp_builder` 对点播用 `a=recvonly`；
//     按 GB/T 28181-2016 附录示例，平台发出的取流 INVITE 应为 recvonly
//     （平台收、设备发），设备 200 OK 才是 sendonly。
//   * 回放 `y=`：写死 `0100000001`，所有回放会话共用一个 SSRC。
//   * 回放 `t=`：直接把 ISO 时间串写进去，而国标要求 UNIX 秒。
//   * 对讲会话名大小写：本文件 `s=TALK`，`talk.rs` `s=Talk`。
//
// 现在只有 `sdp_builder` 一处实现，下面三个函数只做参数适配。
// ---------------------------------------------------------------------------

pub fn build_invite_sdp(
    local_ip: &str,
    media_port: u16,
    stream_type: &str,
    ssrc: Option<&str>,
) -> String {
    super::sdp_builder::SdpBuilder::new(
        local_ip,
        media_port,
        super::sdp_builder::stream_type_from_str(stream_type),
        ssrc.unwrap_or(super::sdp_builder::DEFAULT_SSRC),
    )
    .build()
}

pub fn build_talk_sdp(local_ip: &str, audio_port: u16) -> String {
    super::sdp_builder::talk_sdp(local_ip, audio_port, super::sdp_builder::DEFAULT_SSRC)
}

/// 回放 SDP。`ssrc` 由调用方提供（回放流的 SSRC 需与 Subject/`y=` 一致）。
pub fn build_playback_sdp(
    local_ip: &str,
    media_port: u16,
    start_time: &str,
    end_time: &str,
    ssrc: Option<&str>,
) -> String {
    super::sdp_builder::SdpBuilder::new(
        local_ip,
        media_port,
        StreamType::Playback,
        ssrc.unwrap_or(super::sdp_builder::DEFAULT_SSRC),
    )
    .time_range(start_time, end_time)
    .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn media_loss_claim_is_exact_and_single_use() {
        let manager = InviteSessionManager::new();
        let mut session = InviteSession::new(
            "old",
            "dev",
            "channel",
            StreamType::Play,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.set_zlm_stream("dev_channel", "rtp");
        session.status = InviteSessionStatus::Active;
        manager.create(session).await;
        assert!(manager
            .claim_media_loss_cleanup("old", "wrong", &StreamType::Play)
            .await
            .is_none());
        let (first, second) = tokio::join!(
            manager.claim_media_loss_cleanup("old", "dev_channel", &StreamType::Play),
            manager.claim_media_loss_cleanup("old", "dev_channel", &StreamType::Play)
        );
        assert_eq!(
            usize::from(first.is_some()) + usize::from(second.is_some()),
            1
        );
        assert_eq!(
            manager.get("old").await.unwrap().status,
            InviteSessionStatus::Terminating
        );
        assert!(manager
            .claim_media_loss_cleanup("missing", "dev_channel", &StreamType::Play)
            .await
            .is_none());
    }

    /// 认领绑定会话类型：同一条流名上，按直播认领不会拿走一个回放或下载对话，
    /// 按别的类型也放不开它。流名 `{设备}_{通道}` 直播一直在复用，认错就会误停。
    #[tokio::test]
    async fn media_loss_claim_is_bound_to_the_dialog_type() {
        for (owned, other) in [
            (StreamType::Playback, StreamType::Download),
            (StreamType::Download, StreamType::Playback),
            (StreamType::Playback, StreamType::Play),
            (StreamType::Play, StreamType::Playback),
        ] {
            let manager = InviteSessionManager::new();
            let mut session = InviteSession::new(
                "call",
                "dev",
                "channel",
                owned.clone(),
                "127.0.0.1:5060".parse().unwrap(),
            );
            session.set_zlm_stream("dev_channel", "rtp");
            session.status = InviteSessionStatus::Active;
            manager.create(session).await;

            assert!(
                manager
                    .claim_media_loss_cleanup("call", "dev_channel", &other)
                    .await
                    .is_none(),
                "{owned:?} 不该被按 {other:?} 认领"
            );
            assert_eq!(
                manager.get("call").await.unwrap().status,
                InviteSessionStatus::Active
            );

            assert!(manager
                .claim_media_loss_cleanup("call", "dev_channel", &owned)
                .await
                .is_some());
            assert_eq!(
                manager.get("call").await.unwrap().status,
                InviteSessionStatus::Terminating
            );

            manager
                .release_media_loss_cleanup("call", "dev_channel", &other)
                .await;
            assert_eq!(
                manager.get("call").await.unwrap().status,
                InviteSessionStatus::Terminating,
                "{owned:?} 不该被按 {other:?} 放开"
            );
            manager
                .release_media_loss_cleanup("call", "dev_channel", &owned)
                .await;
            assert_eq!(
                manager.get("call").await.unwrap().status,
                InviteSessionStatus::Active
            );
        }
    }

    /// 认领把对话置为 `Terminating`，同时到达的停止请求和回放控制因此被挡住；
    /// 认领者自己的 BYE 仍要能预留序号，否则回放的 BYE 永远发不出去。
    #[tokio::test]
    async fn a_claimed_playback_dialog_reserves_cseq_only_for_the_claimer() {
        let manager = InviteSessionManager::new();
        let mut session = InviteSession::new(
            "call",
            "dev",
            "channel",
            StreamType::Playback,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.set_zlm_stream("dev_channel", "rtp");
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        session.status = InviteSessionStatus::Active;
        manager.create(session).await;

        // 没有认领时，这个身份不适用。
        assert!(manager
            .reserve_playback_cseq("call", "dev", "channel", RequestTarget::ClaimedDialog)
            .await
            .is_none());
        assert!(manager
            .reserve_playback_cseq("call", "dev", "channel", RequestTarget::ActiveDialog)
            .await
            .is_some());
        assert_eq!(manager.get("call").await.unwrap().invite_cseq, 2);

        assert!(manager
            .claim_media_loss_cleanup("call", "dev_channel", &StreamType::Playback)
            .await
            .is_some());
        // 别的对话内请求进不来。
        assert!(manager
            .reserve_playback_cseq("call", "dev", "channel", RequestTarget::ActiveDialog)
            .await
            .is_none());
        assert!(manager
            .advance_playback_cseq("call", 2, 7, RequestTarget::ActiveDialog)
            .await
            .is_none());
        // 认领者的 BYE 可以。
        assert_eq!(
            manager
                .reserve_playback_cseq("call", "dev", "channel", RequestTarget::ClaimedDialog)
                .await
                .map(|(_, cseq)| cseq),
            Some(3)
        );
        assert!(manager
            .advance_playback_cseq("call", 3, 7, RequestTarget::ClaimedDialog)
            .await
            .is_some());
        assert_eq!(manager.get("call").await.unwrap().invite_cseq, 7);
    }

    /// 认领期间对话被别处结束（设备先发来 BYE）：放开不能把它救活，否则设备侧早已
    /// 结束的对话又变回活动状态，下一次上报还会为它再发一条 BYE。
    #[tokio::test]
    async fn releasing_never_revives_a_dialog_that_ended_meanwhile() {
        let manager = InviteSessionManager::new();
        let mut session = InviteSession::new(
            "call",
            "dev",
            "channel",
            StreamType::Playback,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.set_zlm_stream("dev_channel", "rtp");
        session.status = InviteSessionStatus::Active;
        manager.create(session).await;

        assert!(manager
            .claim_media_loss_cleanup("call", "dev_channel", &StreamType::Playback)
            .await
            .is_some());
        manager
            .update_status("call", InviteSessionStatus::Terminated)
            .await;
        manager
            .release_media_loss_cleanup("call", "dev_channel", &StreamType::Playback)
            .await;
        assert_eq!(
            manager.get("call").await.unwrap().status,
            InviteSessionStatus::Terminated
        );
    }

    #[tokio::test]
    async fn original_to_header_requires_matching_tag_and_is_immutable() {
        let manager = InviteSessionManager::new();
        let mut session = InviteSession::new(
            "call",
            "device",
            "channel",
            StreamType::Playback,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.set_remote_tag("remote");
        manager.create(session).await;
        assert!(
            !manager
                .set_original_to_header("call", "<sip:x>;tag=other", Some("other"))
                .await
        );
        assert!(
            !manager
                .set_original_to_header("call", "<sip:x>", None)
                .await
        );
        assert!(
            manager
                .set_original_to_header("call", "<sip:x>;tag=remote", Some("remote"))
                .await
        );
        assert!(
            !manager
                .set_original_to_header("call", "replacement", Some("remote"))
                .await
        );
        let routing = SipRoutingHeaders {
            contacts: vec!["<sip:device@example.test>".into()],
            record_routes: vec!["<sip:proxy;lr>".into()],
        };
        assert!(
            !manager
                .set_original_routing_headers("call", Some("other"), routing.clone())
                .await
        );
        assert!(
            manager
                .set_original_routing_headers("call", Some("remote"), routing.clone())
                .await
        );
        assert!(
            !manager
                .set_original_routing_headers(
                    "call",
                    Some("remote"),
                    SipRoutingHeaders {
                        contacts: vec![],
                        record_routes: vec![]
                    }
                )
                .await
        );
        assert_eq!(
            manager.get("call").await.unwrap().original_routing_headers,
            Some(routing)
        );
        assert_eq!(
            manager
                .get("call")
                .await
                .unwrap()
                .original_to_header
                .as_deref(),
            Some("<sip:x>;tag=remote")
        );
    }

    #[tokio::test]
    async fn owned_ssrc_is_released_on_termination_and_removal() {
        let allocator = Arc::new(super::super::ssrc::SsrcManager::new("34020000002000000001"));
        let manager = InviteSessionManager::new();
        let peer = "127.0.0.1:15060".parse().unwrap();
        for call_id in ["terminated", "removed"] {
            let lease = allocator
                .try_lease("device", "channel", "playback")
                .unwrap();
            let session =
                InviteSession::new(call_id, "device", "channel", StreamType::Playback, peer);
            manager.create_owned(session, lease).await;
        }
        assert_eq!(allocator.active_count(), 2);
        manager
            .update_status("terminated", InviteSessionStatus::Terminated)
            .await;
        assert_eq!(allocator.active_count(), 1);
        manager.remove("removed").await;
        assert_eq!(allocator.active_count(), 0);
    }

    #[tokio::test]
    async fn session_snapshot_does_not_keep_lease_after_terminal_update() {
        let allocator = Arc::new(super::super::ssrc::SsrcManager::new("34020000002000000001"));
        let manager = InviteSessionManager::new();
        let lease = allocator
            .try_lease("device", "channel", "playback")
            .unwrap();
        let session = InviteSession::new(
            "call",
            "device",
            "channel",
            StreamType::Playback,
            "127.0.0.1:5060".parse().unwrap(),
        );
        manager.create_owned(session, lease).await;
        let snapshot = manager.get("call").await.unwrap();
        let mut ended = snapshot.clone();
        ended.status = InviteSessionStatus::Terminated;
        manager.update(&ended).await;
        assert_eq!(allocator.active_count(), 0);
        assert_eq!(snapshot.call_id, "call");
    }

    #[tokio::test]
    async fn terminate_and_purge_release_owned_ssrc() {
        let allocator = Arc::new(super::super::ssrc::SsrcManager::new("34020000002000000001"));
        let manager = InviteSessionManager::new();
        for call_id in ["terminate", "purge"] {
            let lease = allocator
                .try_lease("device", "channel", "playback")
                .unwrap();
            let mut session = InviteSession::new(
                call_id,
                "device",
                "channel",
                StreamType::Playback,
                "127.0.0.1:5060".parse().unwrap(),
            );
            if call_id == "purge" {
                session.status = InviteSessionStatus::Terminating;
            }
            manager.create_owned(session, lease).await;
        }
        manager.terminate("terminate").await;
        assert_eq!(allocator.active_count(), 1);
        manager.purge_expired(-1).await;
        assert_eq!(allocator.active_count(), 0);
    }

    #[tokio::test]
    async fn playback_cseq_reservation_is_unique_and_rejects_closed_dialog() {
        let manager = InviteSessionManager::new();
        let peer = "127.0.0.1:15060".parse().unwrap();
        let mut session = InviteSession::new(
            "playback-call",
            "device",
            "channel",
            StreamType::Playback,
            peer,
        );
        session.status = InviteSessionStatus::Active;
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        manager.create(session).await;

        let (first, second) = tokio::join!(
            manager.reserve_playback_cseq(
                "playback-call",
                "device",
                "channel",
                RequestTarget::ActiveDialog
            ),
            manager.reserve_playback_cseq(
                "playback-call",
                "device",
                "channel",
                RequestTarget::ActiveDialog
            )
        );
        let mut numbers = [first.unwrap().1, second.unwrap().1];
        numbers.sort();
        assert_eq!(numbers, [2, 3]);
        assert_eq!(manager.get("playback-call").await.unwrap().invite_cseq, 3);
        assert!(manager
            .reserve_playback_cseq(
                "playback-call",
                "wrong-device",
                "channel",
                RequestTarget::ActiveDialog
            )
            .await
            .is_none());

        manager
            .update_status("playback-call", InviteSessionStatus::Terminating)
            .await;
        assert!(manager
            .reserve_playback_cseq(
                "playback-call",
                "device",
                "channel",
                RequestTarget::ActiveDialog
            )
            .await
            .is_none());
    }

    #[tokio::test]
    async fn terminated_session_cannot_be_reactivated_by_late_updates() {
        let manager = InviteSessionManager::new();
        let peer = "127.0.0.1:15060".parse().unwrap();
        let mut stale = InviteSession::new("play_1", "device", "channel", StreamType::Play, peer);
        manager.create(stale.clone()).await;
        manager
            .update_status("play_1", InviteSessionStatus::Terminated)
            .await;

        stale.status = InviteSessionStatus::Active;
        manager.update(&stale).await;
        manager
            .update_status("play_1", InviteSessionStatus::Active)
            .await;
        assert!(!manager.mark_answered("play_1", Some("late"), None).await);
        assert!(manager
            .get_latest_by_device_channel_type("device", "channel", StreamType::Play)
            .await
            .is_none());
        assert_eq!(
            manager.get("play_1").await.unwrap().status,
            InviteSessionStatus::Terminated
        );
    }

    #[test]
    fn test_sdp_parse() {
        let sdp = r#"v=0
o=- 0 0 IN IP4 192.168.1.100
s=Play
c=IN IP4 192.168.1.100
t=0 0
m=video 50000 RTP/AVP 96
a=rtpmap:96 PS/90000
a=sendonly
y=0100000001
f=v/1/96/1/2/1/1/0
"#;

        let info = SdpInfo::parse(sdp).unwrap();
        assert_eq!(info.session_name, "Play");
        assert_eq!(info.get_video_port(), Some(50000));
        assert!(info.has_video());
    }
}

// ============================================================================
// 增强：生产级 InviteSessionStore
// 新增方法（兼容原有接口，仅扩展）
// ============================================================================

impl InviteSession {
    /// 按会话类型判断是否应关闭 ZLM 流
    pub fn should_close_zlm_on_stop(&self) -> bool {
        matches!(
            self.stream_type,
            StreamType::Play | StreamType::Playback | StreamType::Download
        )
    }

    /// 判断是否可以接受媒体到达
    pub fn can_accept_media(&self) -> bool {
        matches!(
            self.status,
            InviteSessionStatus::Inviting | InviteSessionStatus::Ringing
        )
    }

    /// 会话是否已完成使命（可清理）
    pub fn is_resolved(&self) -> bool {
        matches!(
            self.status,
            InviteSessionStatus::Terminated | InviteSessionStatus::Terminating
        )
    }

    /// 获取会话存活时长（秒）
    pub fn age_seconds(&self) -> i64 {
        (Utc::now() - self.last_activity).num_seconds()
    }
}

impl InviteSessionManager {
    /// 按会话类型查找设备的活跃会话
    pub async fn get_active_session_by_type(
        &self,
        device_id: &str,
        channel_id: &str,
        stream_type: StreamType,
    ) -> Option<InviteSession> {
        let guard = self.sessions.read().await;
        guard
            .values()
            .find(|s| {
                s.device_id == device_id
                    && s.channel_id == channel_id
                    && s.stream_type == stream_type
                    && s.is_active()
            })
            .cloned()
    }

    /// 获取设备的全部会话
    pub async fn get_sessions_by_device(&self, device_id: &str) -> Vec<InviteSession> {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| s.device_id == device_id)
            .cloned()
            .collect()
    }

    /// 获取设备的活跃通道数（用于资源限制）
    pub async fn active_channel_count(&self, device_id: &str) -> usize {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| s.device_id == device_id && s.is_active())
            .count()
    }

    /// 按媒体服务器 ID 查找活跃会话（用于 ZLM 节点下线时清理）
    pub async fn get_sessions_by_zlm(&self, _media_server_id: &str) -> Vec<InviteSession> {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| s.is_active())
            .cloned()
            .collect()
    }

    /// 将会话转入 Terminating 状态（优雅关闭中）
    pub async fn mark_terminating(&self, call_id: &str) {
        let mut guard = self.sessions.write().await;
        if let Some(session) = guard.get_mut(call_id) {
            session.status = InviteSessionStatus::Terminating;
            session.last_activity = Utc::now();
        }
    }

    /// 将会话标记为终止，并返回被终止的会话信息（用于通知清理 ZLM）
    pub async fn terminate(&self, call_id: &str) -> Option<InviteSession> {
        let mut guard = self.sessions.write().await;
        if let Some(session) = guard.get_mut(call_id) {
            let old = session.clone();
            session.status = InviteSessionStatus::Terminated;
            session.last_activity = Utc::now();
            self.leases
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(call_id);
            return Some(old);
        }
        None
    }

    /// 将会话激活（收到 200 OK 后调用）
    pub async fn activate(&self, call_id: &str) {
        self.update_status(call_id, InviteSessionStatus::Active)
            .await;
    }

    /// 批量清理所有已终止且超过 max_age 秒的会话
    /// 返回被清理的 call_id 列表
    pub async fn purge_expired(&self, max_age_secs: i64) -> Vec<String> {
        let now = Utc::now();
        let mut guard = self.sessions.write().await;
        let mut removed = Vec::new();

        guard.retain(|call_id, session| {
            let age = (now - session.last_activity).num_seconds();
            if age > max_age_secs && session.is_resolved() {
                removed.push(call_id.clone());
                return false;
            }
            true
        });

        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        for call_id in &removed {
            leases.remove(call_id);
        }

        removed
    }

    /// 获取总会话数（用于监控）
    pub async fn total_count(&self) -> usize {
        self.sessions.read().await.len()
    }

    /// 获取按状态分组的会话统计
    pub async fn stats(&self) -> SessionStats {
        let guard = self.sessions.read().await;
        let mut stats = SessionStats::default();
        for s in guard.values() {
            match s.status {
                InviteSessionStatus::Pending => stats.pending += 1,
                InviteSessionStatus::Inviting => stats.inviting += 1,
                InviteSessionStatus::Ringing => stats.ringing += 1,
                InviteSessionStatus::Active => stats.active += 1,
                InviteSessionStatus::Terminating => stats.terminating += 1,
                InviteSessionStatus::Terminated => stats.terminated += 1,
            }
        }
        stats
    }
}

/// 会话统计（用于监控和告警）
#[derive(Debug, Clone, Default)]
pub struct SessionStats {
    pub pending: usize,
    pub inviting: usize,
    pub ringing: usize,
    pub active: usize,
    pub terminating: usize,
    pub terminated: usize,
}
