//! ZLM 收流端口关不掉时的后台重试。
//!
//! 对话结束时要关掉为它开的收流端口（`closeRtpServer`）。ZLM 一时不可达或明确拒绝时，
//! 这次关闭以前只记一条日志就丢了：端口留在监听上，直到 ZLM 自己按超时关掉它 ——
//! 设备还在往里推流的端口不会超时，一直占着。端口池只有一百个，漏几十次就点不了流。
//!
//! 这里按节点（每个 [`ZlmClient`] 一个队列）记下没关掉的流，后台隔一段时间再试；
//! 间隔从 15 秒起逐次翻倍，最长 5 分钟。每次重试前先确认关的确实是那条遗留的监听：
//!
//! * 本机没有未结束的会话在用这个流名（同名的新会话是顶替进来的，不能误关）；
//! * 取得住这条流的条带锁（有人正在启停它就等下一轮）；
//! * 记得端口时，ZLM 上这条流的监听必须还在那个端口上（换端口说明是新开的）。
//!
//! 重启后队列是空的，遗留的监听靠对账：单节点模式下启动时及每 60 秒看一遍
//! `listRtpServer`，关掉名字由平台生成（下载、回放）且本地没有归属的监听。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

use super::client::ZlmClient;
use crate::AppState;

/// 入队后隔这么久做第一次重试，之后逐次翻倍。
pub const FIRST_RETRY: Duration = Duration::from_secs(15);
/// 重试间隔的上限。
pub const MAX_RETRY: Duration = Duration::from_secs(5 * 60);
/// 一个节点最多记这么多条，超出时丢掉最早入队的。
pub const MAX_ENTRIES: usize = 1024;
/// 对账的间隔；一条监听要连续两轮都无主才会被关。
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);

/// 没关掉的原因，显示在恢复列表里。
pub const AFTER_BYE: &str = "对话已结束，收流端口没关掉";
pub const AFTER_FAILED_START: &str = "起流失败或被取消，收流端口没关掉";
pub const AFTER_IDLE_RECLAIM: &str = "无人观看回收，收流端口没关掉";
pub const LEFT_BY_PREVIOUS_RUN: &str = "重启前遗留的收流端口";
const TICK: Duration = Duration::from_secs(1);

/// 一次没关掉的收流服务。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingClose {
    pub stream_id: String,
    /// 这个进程为这条流打开的端口；记不清时为 `None`。
    pub port: Option<u16>,
    pub reason: &'static str,
    /// 已经重试过几次。
    pub attempts: u32,
    pub enqueued_at: Instant,
    pub next_attempt: Instant,
}

impl PendingClose {
    /// 第 `attempts` 次重试失败后再等多久。
    pub fn delay_after(attempts: u32) -> Duration {
        FIRST_RETRY
            .saturating_mul(1_u32 << attempts.saturating_sub(1).min(16))
            .min(MAX_RETRY)
    }
}

/// 一个节点上没关掉的收流服务。见[模块说明](self)。
#[derive(Default)]
pub struct CleanupQueue {
    entries: Mutex<HashMap<String, PendingClose>>,
}

impl CleanupQueue {
    /// 记下一次没关掉的关闭。同一条流再次没关掉时不推迟已经排定的重试。
    pub fn enqueue(&self, stream_id: &str, port: Option<u16>, reason: &'static str, now: Instant) {
        let mut entries = self.entries();
        if let Some(entry) = entries.get_mut(stream_id) {
            entry.port = entry.port.or(port);
            return;
        }
        if entries.len() >= MAX_ENTRIES {
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.enqueued_at)
                .map(|(stream_id, _)| stream_id.clone())
            {
                tracing::warn!(stream = %oldest, "待清理的收流服务太多，丢弃最早的一条");
                entries.remove(&oldest);
            }
        }
        entries.insert(
            stream_id.to_owned(),
            PendingClose {
                stream_id: stream_id.to_owned(),
                port,
                reason,
                attempts: 0,
                enqueued_at: now,
                next_attempt: now + FIRST_RETRY,
            },
        );
    }

    pub fn get(&self, stream_id: &str) -> Option<PendingClose> {
        self.entries().get(stream_id).cloned()
    }

    /// 到了重试时间的条目。
    pub fn due(&self, now: Instant) -> Vec<PendingClose> {
        let mut due: Vec<_> = self
            .entries()
            .values()
            .filter(|entry| entry.next_attempt <= now)
            .cloned()
            .collect();
        due.sort_by_key(|entry| entry.next_attempt);
        due
    }

    pub fn contains(&self, stream_id: &str) -> bool {
        self.entries().contains_key(stream_id)
    }

    pub fn remove(&self, stream_id: &str) -> bool {
        self.entries().remove(stream_id).is_some()
    }

    /// 一次重试又失败了：安排下一次。
    pub fn defer(&self, stream_id: &str, now: Instant) {
        if let Some(entry) = self.entries().get_mut(stream_id) {
            entry.attempts += 1;
            entry.next_attempt = now + PendingClose::delay_after(entry.attempts);
        }
    }

    /// 全部条目，按入队时间排序。
    pub fn snapshot(&self) -> Vec<PendingClose> {
        let mut all: Vec<_> = self.entries().values().cloned().collect();
        all.sort_by_key(|entry| entry.enqueued_at);
        all
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, PendingClose>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 恢复列表里「待清理的媒体」一栏：各节点队列里的条目。
pub fn pending_media_cleanups(state: &AppState) -> Vec<serde_json::Value> {
    let now = Instant::now();
    let primary = state
        .zlm_client
        .iter()
        .map(|client| (state.zlm_server_id(client), client));
    let clients: Vec<_> = if state.zlm_clients.is_empty() {
        primary.collect()
    } else {
        state
            .zlm_clients
            .iter()
            .map(|(id, client)| (Some(id.clone()), client))
            .collect()
    };
    let mut items: Vec<(String, Instant, serde_json::Value)> = Vec::new();
    for (node, client) in clients {
        for entry in client.cleanup_queue().snapshot() {
            // 不足一秒按一秒算：显示「还有 0 秒」却要再等一轮会让人以为卡住了。
            let seconds = |until: Instant| {
                until
                    .saturating_duration_since(now)
                    .as_millis()
                    .div_ceil(1000) as u64
            };
            items.push((
                entry.stream_id.clone(),
                entry.enqueued_at,
                serde_json::json!({
                    "streamId": entry.stream_id,
                    "node": node,
                    "port": entry.port,
                    "reason": entry.reason,
                    "attempts": entry.attempts,
                    "failedForSecs": now.duration_since(entry.enqueued_at).as_secs(),
                    "nextRetryInSecs": seconds(entry.next_attempt),
                }),
            ));
        }
    }
    items.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    items.into_iter().map(|(_, _, item)| item).collect()
}

/// 一次重试的结果。
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Closed,
    /// ZLM 上已经没有这条监听。
    Gone,
    /// 这条流名现在归别的东西用，待清理的记录作废。
    Obsolete(&'static str),
    /// 有人在操作这条流，这一轮不碰。
    Busy,
    Failed(String),
}

/// 本机有没有未结束的会话在用这个流名。
#[derive(Debug, PartialEq, Eq)]
enum Holder {
    /// 没有。
    None,
    /// 有一个对话正在结束（BYE 正在发出）。
    Ending,
    /// 有一个活着的会话：同名的新会话顶替进来了。
    Active,
}

async fn holder(state: &AppState, stream_id: &str) -> Holder {
    let Some(sip) = state.sip_server.as_ref() else {
        return Holder::None;
    };
    match sip
        .invite_session_manager()
        .get_by_zlm_stream_id(stream_id)
        .await
    {
        None => Holder::None,
        Some(session)
            if session.status
                == crate::sip::gb28181::invite_session::InviteSessionStatus::Terminating =>
        {
            Holder::Ending
        }
        Some(_) => Holder::Active,
    }
}

/// 关掉一条遗留的监听，关之前逐项确认它确实是遗留的。
async fn attempt(state: &AppState, client: &ZlmClient, pending: &PendingClose) -> Outcome {
    // 条带锁：这条流的每次启停都要拿它。拿不到说明有人正在操作，这一轮不碰。
    let _guard = match state.sip_server.as_ref() {
        Some(sip) => match sip.live_stream_lock(&pending.stream_id).try_lock() {
            Ok(guard) => Some(guard),
            Err(_) => return Outcome::Busy,
        },
        None => None,
    };
    // 锁内复核：排定重试之后可能已经有新会话用上了这条流名。
    match holder(state, &pending.stream_id).await {
        Holder::Active => return Outcome::Obsolete("本机的新会话在用这条流"),
        Holder::Ending => return Outcome::Busy,
        Holder::None => {}
    }
    let port = pending.port;
    let listeners = match client.list_rtp_servers().await {
        Ok(listeners) => listeners,
        Err(error) => return Outcome::Failed(error.to_string()),
    };
    let mut ports = listeners
        .iter()
        .filter(|listener| listener.stream_id == pending.stream_id)
        .map(|listener| listener.port);
    let Some(first) = ports.next() else {
        return Outcome::Gone;
    };
    if port.is_some_and(|port| port != first || ports.any(|other| other != port)) {
        return Outcome::Obsolete("同名监听已换到别的端口");
    }
    match client.close_rtp_server(&pending.stream_id).await {
        Ok(()) => Outcome::Closed,
        Err(error) => Outcome::Failed(error.to_string()),
    }
}

/// 把到了时间的条目重试一遍，返回这次关掉的数量。
pub async fn retry_due(state: &AppState, client: &ZlmClient, now: Instant) -> usize {
    let queue = client.cleanup_queue();
    let mut closed = 0;
    for pending in queue.due(now) {
        match attempt(state, client, &pending).await {
            Outcome::Closed => {
                queue.remove(&pending.stream_id);
                closed += 1;
                tracing::info!(
                    stream = %pending.stream_id,
                    reason = pending.reason,
                    attempts = pending.attempts,
                    "没关掉的收流服务已关闭"
                );
            }
            Outcome::Gone => {
                queue.remove(&pending.stream_id);
                tracing::info!(stream = %pending.stream_id, "没关掉的收流服务已不在 ZLM 上");
            }
            Outcome::Obsolete(reason) => {
                queue.remove(&pending.stream_id);
                tracing::info!(stream = %pending.stream_id, reason, "不再重试关闭收流服务");
            }
            Outcome::Busy => {}
            Outcome::Failed(error) => {
                queue.defer(&pending.stream_id, now);
                tracing::warn!(
                    stream = %pending.stream_id,
                    attempts = pending.attempts + 1,
                    "关闭收流服务仍失败，稍后重试: {}",
                    error
                );
            }
        }
    }
    closed
}

/// 流名是不是平台为一次 GB28181 录像下载生成的：`download_{设备}_{通道}_{时间戳}`。
fn is_download(stream_id: &str) -> bool {
    let Some(rest) = stream_id.strip_prefix("download_") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('_').collect();
    parts.len() == 3
        && is_gb_id(parts[0])
        && is_gb_id(parts[1])
        && !parts[2].is_empty()
        && parts[2].bytes().all(|byte| byte.is_ascii_digit())
}

/// 流名是不是平台为一次 GB28181 回放生成的：`playback_{设备}_{通道}_{序号}`。
///
/// JT1078 的回放也叫 `playback_` 开头（`playback_{手机号}_{通道}`），要区分开：
/// GB28181 的设备与通道编号都是 20 位数字，手机号不是。序号现在是一段 32 位的
/// 十六进制串，早期版本是时间戳，两种都认。
fn is_gb_playback(stream_id: &str) -> bool {
    let Some(rest) = stream_id.strip_prefix("playback_") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('_').collect();
    parts.len() == 3
        && is_gb_id(parts[0])
        && is_gb_id(parts[1])
        && !parts[2].is_empty()
        && parts[2].len() <= 64
        && parts[2].bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_gb_id(part: &str) -> bool {
    part.len() == 20 && part.bytes().all(|byte| byte.is_ascii_digit())
}

/// 这个流名只会由平台自己生成，手工开的收流端口不会碰巧叫这个名字。
pub fn platform_generated(stream_id: &str) -> bool {
    is_download(stream_id) || is_gb_playback(stream_id)
}

/// 回放或下载的管理器里还有这条流：它的监听归那条流程管。
async fn manager_holds(state: &AppState, stream_id: &str) -> bool {
    if let Some(manager) = state.playback_manager.as_ref() {
        if manager.get(stream_id).await.is_some() {
            return true;
        }
    }
    if let Some(manager) = state.download_manager.as_ref() {
        if let Some(session) = manager.get_by_zlm_stream(stream_id).await {
            if matches!(session.status.as_str(), "inviting" | "downloading") {
                return true;
            }
        }
    }
    false
}

/// 单节点模式下按 ZLM 的监听列表对账，处理重启前遗留的收流端口。
///
/// 一条监听要连续两轮都无主才会被关：刚开的端口，它的管理器条目可能还没登记上。
#[derive(Default)]
pub struct Reconciler {
    seen: HashMap<String, Instant>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub closed: usize,
    pub queued: usize,
}

impl Reconciler {
    pub async fn run_once(
        &mut self,
        state: &AppState,
        client: &ZlmClient,
        now: Instant,
    ) -> ReconcileReport {
        let mut report = ReconcileReport::default();
        // 多节点模式下，别的节点开的监听在这个进程里同样查不到归属，不能关。
        if !state.config.cluster.single_node_mode {
            return report;
        }
        let listeners = match client.list_rtp_servers().await {
            Ok(listeners) => listeners,
            Err(error) => {
                tracing::debug!("读取收流监听列表失败，这一轮不对账: {}", error);
                return report;
            }
        };
        let candidates: Vec<_> = listeners
            .iter()
            .filter(|listener| platform_generated(&listener.stream_id))
            .collect();
        let names: std::collections::HashSet<&str> = candidates
            .iter()
            .map(|listener| listener.stream_id.as_str())
            .collect();
        self.seen
            .retain(|stream_id, _| names.contains(stream_id.as_str()));
        let queue = client.cleanup_queue();
        for listener in candidates {
            let stream_id = listener.stream_id.as_str();
            // 已经在重试队列里，或者归回放恢复循环管（有日志行）。
            if queue.contains(stream_id) {
                continue;
            }
            match crate::db::playback_recovery::get(&state.pool, stream_id).await {
                Ok(None) => {}
                Ok(Some(_)) | Err(_) => {
                    self.seen.remove(stream_id);
                    continue;
                }
            }
            if holder(state, stream_id).await != Holder::None
                || manager_holds(state, stream_id).await
            {
                self.seen.remove(stream_id);
                continue;
            }
            let first_seen = *self.seen.entry(stream_id.to_owned()).or_insert(now);
            if now.duration_since(first_seen) < RECONCILE_INTERVAL {
                continue;
            }
            let pending = PendingClose {
                stream_id: stream_id.to_owned(),
                port: Some(listener.port),
                reason: LEFT_BY_PREVIOUS_RUN,
                attempts: 0,
                enqueued_at: first_seen,
                next_attempt: now,
            };
            match attempt(state, client, &pending).await {
                Outcome::Closed => {
                    report.closed += 1;
                    tracing::info!(
                        stream = %stream_id,
                        port = listener.port,
                        "重启前遗留的收流端口已关闭"
                    );
                }
                Outcome::Failed(error) => {
                    queue.enqueue(stream_id, Some(listener.port), pending.reason, now);
                    report.queued += 1;
                    tracing::warn!(
                        stream = %stream_id,
                        port = listener.port,
                        "重启前遗留的收流端口没关掉，稍后重试: {}",
                        error
                    );
                }
                Outcome::Gone | Outcome::Obsolete(_) | Outcome::Busy => {}
            }
        }
        report
    }
}

/// 后台循环：每秒看一眼重试队列，每分钟对一次账。
pub async fn run(state: AppState) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reconcile_tick = tokio::time::interval(RECONCILE_INTERVAL);
    reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reconciler = Reconciler::default();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if let Some(client) = state.zlm_client.clone() {
                    retry_due(&state, &client, Instant::now()).await;
                }
            }
            _ = reconcile_tick.tick() => {
                if let Some(client) = state.zlm_client.clone() {
                    reconciler.run_once(&state, &client, Instant::now()).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
    use crate::sip::SipServer;

    const DEVICE: &str = "34020000001320000001";
    const CHANNEL: &str = "34020000001310000001";
    const PLAYBACK: &str =
        "playback_34020000001320000001_34020000001310000001_b1f5531cab4a4d79b6211b166de8f2a9";
    const DOWNLOAD: &str = "download_34020000001320000001_34020000001310000001_1795565694";

    /// 假 ZLM：记着哪些收流监听还在、收到过哪些关闭请求。
    struct FakeZlm {
        listeners: Mutex<Vec<(String, u16)>>,
        reject_close: AtomicBool,
        fail_list: AtomicBool,
        closes: Mutex<Vec<String>>,
        lists: AtomicUsize,
    }

    struct Rig {
        state: AppState,
        client: Arc<ZlmClient>,
        zlm: Arc<FakeZlm>,
        _web: tokio::task::JoinHandle<()>,
    }

    impl Rig {
        fn queue(&self) -> &Arc<CleanupQueue> {
            self.client.cleanup_queue()
        }

        fn closes(&self) -> Vec<String> {
            self.zlm.closes.lock().unwrap().clone()
        }

        async fn with_dialog(&mut self, stream_id: &str, status: InviteSessionStatus) {
            let sip = Arc::new(SipServer::new(
                crate::config::SipConfig::default(),
                self.state.pool.clone(),
                None,
            ));
            let mut session = InviteSession::new(
                "call",
                DEVICE,
                CHANNEL,
                StreamType::Play,
                "127.0.0.1:15060".parse().unwrap(),
            );
            session.set_zlm_stream(stream_id, "rtp");
            session.status = status;
            sip.invite_session_manager().create(session).await;
            self.state.sip_server = Some(sip);
        }
    }

    async fn start(listeners: &[(&str, u16)]) -> Rig {
        let zlm = Arc::new(FakeZlm {
            listeners: Mutex::new(
                listeners
                    .iter()
                    .map(|(stream_id, port)| ((*stream_id).to_owned(), *port))
                    .collect(),
            ),
            reject_close: AtomicBool::new(false),
            fail_list: AtomicBool::new(false),
            closes: Mutex::new(Vec::new()),
            lists: AtomicUsize::new(0),
        });
        let listing = zlm.clone();
        let closing = zlm.clone();
        let router = axum::Router::new()
            .route(
                "/index/api/listRtpServer",
                axum::routing::get(move || {
                    let zlm = listing.clone();
                    async move {
                        zlm.lists.fetch_add(1, Ordering::SeqCst);
                        if zlm.fail_list.load(Ordering::SeqCst) {
                            return axum::Json(serde_json::json!({"code": -1, "msg": "node down"}));
                        }
                        let data: Vec<_> = zlm
                            .listeners
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|(stream_id, port)| serde_json::json!({"stream_id": stream_id, "port": port}))
                            .collect();
                        axum::Json(serde_json::json!({"code": 0, "data": data}))
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(
                    move |axum::extract::Query(params): axum::extract::Query<
                        HashMap<String, String>,
                    >| {
                        let zlm = closing.clone();
                        async move {
                            let stream_id = params.get("stream_id").cloned().unwrap_or_default();
                            zlm.closes.lock().unwrap().push(stream_id.clone());
                            if zlm.reject_close.load(Ordering::SeqCst) {
                                return axum::Json(serde_json::json!({"code": -1, "msg": "rejected"}));
                            }
                            let mut listeners = zlm.listeners.lock().unwrap();
                            let hit = listeners.iter().any(|(candidate, _)| *candidate == stream_id);
                            listeners.retain(|(candidate, _)| *candidate != stream_id);
                            axum::Json(serde_json::json!({"code": 0, "hit": usize::from(hit)}))
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        // 对账要查回放恢复日志；生产环境启动时就建好了这张表。
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let client = Arc::new(ZlmClient::new("127.0.0.1", port, "secret"));
        state.zlm_client = Some(client.clone());
        state.zlm_clients.insert("primary".into(), client.clone());
        Rig {
            state,
            client,
            zlm,
            _web: web,
        }
    }

    fn playback_entry(stream_id: &str) -> crate::handlers::playback::PlaybackSession {
        crate::handlers::playback::PlaybackSession {
            stream_id: stream_id.to_owned(),
            call_id: None,
            device_id: DEVICE.to_owned(),
            channel_id: CHANNEL.to_owned(),
            app: "rtp".into(),
            stream: stream_id.to_owned(),
            media_server_id: Some("primary".into()),
            schema: "rtsp".into(),
            start_time: String::new(),
            end_time: None,
            current_time: String::new(),
            speed: 1.0,
            paused: false,
            source: "gb28181_playback_invite".into(),
            cleanup_pending: false,
        }
    }

    fn download_session(
        stream_id: &str,
        status: &str,
    ) -> crate::handlers::playback::DownloadSession {
        crate::handlers::playback::DownloadSession {
            stream_id: stream_id.to_owned(),
            call_id: Some("call".into()),
            device_id: DEVICE.to_owned(),
            channel_id: CHANNEL.to_owned(),
            file_name: "file.mp4".into(),
            start_time: String::new(),
            end_time: String::new(),
            url: "gb28181://device".into(),
            status: status.to_owned(),
            progress: 0.0,
            created_at: chrono::Utc::now(),
            zlm_stream_id: stream_id.to_owned(),
            zlm_app: "rtp".into(),
            current_bytes: 0,
            total_bytes: 0,
            zlm_file_name: None,
            zlm_file_path: None,
            zlm_folder: None,
        }
    }

    #[test]
    fn retries_back_off_from_fifteen_seconds_up_to_five_minutes() {
        assert_eq!(PendingClose::delay_after(1), Duration::from_secs(15));
        assert_eq!(PendingClose::delay_after(2), Duration::from_secs(30));
        assert_eq!(PendingClose::delay_after(3), Duration::from_secs(60));
        assert_eq!(PendingClose::delay_after(5), Duration::from_secs(240));
        assert_eq!(PendingClose::delay_after(6), Duration::from_secs(300));
        assert_eq!(PendingClose::delay_after(400), MAX_RETRY);
    }

    /// 同一条流反复关不掉只占一条；后知道的端口补进去，已经排定的重试不被推迟。
    #[test]
    fn a_repeated_failure_keeps_one_entry_with_the_earliest_retry() {
        let queue = CleanupQueue::default();
        let t0 = Instant::now();
        queue.enqueue(DOWNLOAD, None, "bye", t0);
        assert!(queue.due(t0 + Duration::from_secs(14)).is_empty());
        let due = queue.due(t0 + FIRST_RETRY);
        assert_eq!(due.len(), 1);
        assert_eq!((due[0].port, due[0].attempts), (None, 0));

        queue.enqueue(
            DOWNLOAD,
            Some(30000),
            "bye again",
            t0 + Duration::from_secs(20),
        );
        let entry = queue.get(DOWNLOAD).unwrap();
        assert_eq!(entry.port, Some(30000));
        assert_eq!(entry.next_attempt, t0 + FIRST_RETRY);
        assert_eq!(queue.snapshot().len(), 1);

        queue.defer(DOWNLOAD, t0 + Duration::from_secs(20));
        let entry = queue.get(DOWNLOAD).unwrap();
        assert_eq!(
            (entry.attempts, entry.next_attempt),
            (1, t0 + Duration::from_secs(35))
        );
        assert!(queue.remove(DOWNLOAD));
        assert!(!queue.contains(DOWNLOAD));
    }

    #[test]
    fn the_queue_keeps_at_most_max_entries_and_drops_the_oldest() {
        let queue = CleanupQueue::default();
        let t0 = Instant::now();
        for index in 0..=MAX_ENTRIES {
            queue.enqueue(
                &format!("stream-{index}"),
                None,
                "bye",
                t0 + Duration::from_secs(index as u64),
            );
        }
        let snapshot = queue.snapshot();
        assert_eq!(snapshot.len(), MAX_ENTRIES);
        assert!(!queue.contains("stream-0"));
        assert_eq!(snapshot[0].stream_id, "stream-1");
    }

    /// ZLM 拒绝关闭：留在队列里按间隔重试，直到关掉为止。
    #[tokio::test]
    async fn a_listener_zlm_refused_to_close_is_retried_until_it_closes() {
        let rig = start(&[(DOWNLOAD, 30000)]).await;
        rig.zlm.reject_close.store(true, Ordering::SeqCst);
        assert!(rig
            .client
            .close_rtp_server_eventually(DOWNLOAD, Some(30000), "BYE sent")
            .await
            .is_err());
        let entry = rig.queue().get(DOWNLOAD).expect("queued");
        assert_eq!((entry.port, entry.reason), (Some(30000), "BYE sent"));
        let first_retry = entry.next_attempt;

        // 还没到时间：不重试。
        assert_eq!(
            retry_due(
                &rig.state,
                &rig.client,
                first_retry - Duration::from_millis(1)
            )
            .await,
            0
        );
        assert_eq!(rig.closes(), [DOWNLOAD]);

        // 第一次重试仍被拒绝：次数加一，下次要等得久一点。
        assert_eq!(retry_due(&rig.state, &rig.client, first_retry).await, 0);
        let entry = rig.queue().get(DOWNLOAD).expect("still queued");
        assert_eq!(entry.attempts, 1);
        assert_eq!(entry.next_attempt, first_retry + Duration::from_secs(15));

        // ZLM 恢复：关掉，条目消失。
        rig.zlm.reject_close.store(false, Ordering::SeqCst);
        assert_eq!(
            retry_due(
                &rig.state,
                &rig.client,
                first_retry + Duration::from_secs(15)
            )
            .await,
            1
        );
        assert!(!rig.queue().contains(DOWNLOAD));
        assert_eq!(rig.closes(), [DOWNLOAD, DOWNLOAD, DOWNLOAD]);
        rig._web.abort();
    }

    #[tokio::test]
    async fn a_listener_that_is_already_gone_closes_nothing() {
        let rig = start(&[]).await;
        rig.queue()
            .enqueue(DOWNLOAD, Some(30000), "BYE sent", Instant::now());
        let now = Instant::now() + FIRST_RETRY;
        assert_eq!(retry_due(&rig.state, &rig.client, now).await, 0);
        assert!(rig.closes().is_empty());
        assert!(!rig.queue().contains(DOWNLOAD));
        rig._web.abort();
    }

    /// 同名监听换到了别的端口：那是新开的，不关。
    #[tokio::test]
    async fn a_listener_that_moved_to_another_port_is_left_alone() {
        let rig = start(&[(DOWNLOAD, 30001)]).await;
        rig.queue()
            .enqueue(DOWNLOAD, Some(30000), "BYE sent", Instant::now());
        let now = Instant::now() + FIRST_RETRY;
        assert_eq!(retry_due(&rig.state, &rig.client, now).await, 0);
        assert!(rig.closes().is_empty());
        assert!(!rig.queue().contains(DOWNLOAD), "作废的记录不再重试");
        rig._web.abort();
    }

    /// 流名被本机的新会话用上了（直播的流名每个会话都在复用）：不能关。
    #[tokio::test]
    async fn a_stream_name_taken_by_a_new_local_session_is_left_alone() {
        let mut rig = start(&[(DOWNLOAD, 30000)]).await;
        rig.with_dialog(DOWNLOAD, InviteSessionStatus::Active).await;
        rig.queue()
            .enqueue(DOWNLOAD, None, "BYE sent", Instant::now());
        let now = Instant::now() + FIRST_RETRY;
        assert_eq!(retry_due(&rig.state, &rig.client, now).await, 0);
        assert!(rig.closes().is_empty());
        assert!(!rig.queue().contains(DOWNLOAD));
        rig._web.abort();
    }

    /// 对话正在结束（BYE 还在发出）：这一轮不碰，也不算一次失败。
    #[tokio::test]
    async fn a_stream_whose_dialog_is_being_ended_waits_for_the_next_round() {
        let mut rig = start(&[(DOWNLOAD, 30000)]).await;
        rig.with_dialog(DOWNLOAD, InviteSessionStatus::Terminating)
            .await;
        rig.queue()
            .enqueue(DOWNLOAD, None, "BYE sent", Instant::now());
        let now = Instant::now() + FIRST_RETRY;
        assert_eq!(retry_due(&rig.state, &rig.client, now).await, 0);
        assert_eq!(rig.zlm.lists.load(Ordering::SeqCst), 0);
        let entry = rig.queue().get(DOWNLOAD).expect("still queued");
        assert_eq!(entry.attempts, 0);
        rig._web.abort();
    }

    /// 有人正拿着这条流的锁做启停：不去抢，下一轮再说。
    #[tokio::test]
    async fn a_stream_someone_is_working_on_is_not_touched() {
        let mut rig = start(&[(DOWNLOAD, 30000)]).await;
        rig.with_dialog(DOWNLOAD, InviteSessionStatus::Terminated)
            .await;
        let sip = rig.state.sip_server.clone().unwrap();
        let held = sip.live_stream_lock(DOWNLOAD).lock().await;
        rig.queue()
            .enqueue(DOWNLOAD, None, "BYE sent", Instant::now());
        let now = Instant::now() + FIRST_RETRY;
        assert_eq!(retry_due(&rig.state, &rig.client, now).await, 0);
        assert_eq!(rig.zlm.lists.load(Ordering::SeqCst), 0);
        assert_eq!(rig.queue().get(DOWNLOAD).unwrap().attempts, 0);

        drop(held);
        assert_eq!(retry_due(&rig.state, &rig.client, now).await, 1);
        assert_eq!(rig.closes(), [DOWNLOAD]);
        rig._web.abort();
    }

    #[tokio::test]
    async fn when_zlm_cannot_list_its_listeners_the_entry_waits() {
        let rig = start(&[(DOWNLOAD, 30000)]).await;
        rig.queue()
            .enqueue(DOWNLOAD, None, "BYE sent", Instant::now());
        rig.zlm.fail_list.store(true, Ordering::SeqCst);
        let now = Instant::now() + FIRST_RETRY;
        assert_eq!(retry_due(&rig.state, &rig.client, now).await, 0);
        assert!(rig.closes().is_empty());
        let entry = rig.queue().get(DOWNLOAD).expect("still queued");
        assert_eq!(entry.attempts, 1);
        rig._web.abort();
    }

    /// 只有没关掉的才进队列；关掉了的不占地方。
    #[tokio::test]
    async fn only_failed_closes_are_queued() {
        let rig = start(&[(DOWNLOAD, 30000), (PLAYBACK, 30001)]).await;
        rig.client
            .close_rtp_server_eventually(DOWNLOAD, Some(30000), "BYE sent")
            .await
            .unwrap();
        assert!(!rig.queue().contains(DOWNLOAD));
        rig.zlm.reject_close.store(true, Ordering::SeqCst);
        assert!(rig
            .client
            .close_rtp_server_eventually(PLAYBACK, Some(30001), "BYE sent")
            .await
            .is_err());
        let entry = rig.queue().get(PLAYBACK).expect("queued");
        assert_eq!(entry.port, Some(30001));
        rig._web.abort();
    }

    #[test]
    fn only_names_the_platform_generates_count_as_its_own() {
        assert!(platform_generated(DOWNLOAD));
        assert!(platform_generated(PLAYBACK));
        assert!(platform_generated(
            "playback_34020000001320000001_34020000001310000001_1700000000"
        ));
        for other in [
            format!("{DEVICE}_{CHANNEL}"),
            format!("playback_13800000000_{CHANNEL}"),
            "jt1078_13800000000_1".to_owned(),
            "rtp_recv_1795565694000".to_owned(),
            format!("talk_{DEVICE}_{CHANNEL}"),
            format!("broadcast_{DEVICE}_{CHANNEL}"),
            "cascade_pull_1_2_abc".to_owned(),
            format!("download_{DEVICE}_{CHANNEL}_"),
            format!("download_{DEVICE}_{CHANNEL}_x1"),
            format!("playback_{DEVICE}_{CHANNEL}_zz"),
            format!("playback_13800000000_{CHANNEL}_deadbeef"),
        ] {
            assert!(!platform_generated(&other), "{other}");
        }
    }

    /// 重启后队列是空的：无主的监听连续两轮都在，才关掉。
    #[tokio::test]
    async fn reconciliation_closes_a_leftover_listener_once_it_has_been_seen_twice() {
        let rig = start(&[(DOWNLOAD, 30000), (PLAYBACK, 30001)]).await;
        let mut reconciler = Reconciler::default();
        let t0 = Instant::now();
        assert_eq!(
            reconciler.run_once(&rig.state, &rig.client, t0).await,
            ReconcileReport::default()
        );
        assert!(rig.closes().is_empty(), "刚看到的监听先不动");
        let report = reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL)
            .await;
        assert_eq!(
            report,
            ReconcileReport {
                closed: 2,
                queued: 0
            }
        );
        let mut closed = rig.closes();
        closed.sort();
        assert_eq!(closed, [DOWNLOAD, PLAYBACK]);
        rig._web.abort();
    }

    /// 本进程还在管的流 —— 管理器里有条目、有活动会话、有日志行 —— 不动。
    #[tokio::test]
    async fn reconciliation_spares_what_this_process_still_owns() {
        const JOURNALED: &str = "playback_34020000001320000001_34020000001310000001_1700000000";
        const SECOND_DOWNLOAD: &str =
            "download_34020000001320000001_34020000001310000001_1795565695";
        let mut rig = start(&[
            (DOWNLOAD, 30000),
            (PLAYBACK, 30001),
            (JOURNALED, 30002),
            (SECOND_DOWNLOAD, 30003),
        ])
        .await;
        let playback = Arc::new(crate::handlers::playback::PlaybackManager::new());
        playback.create(playback_entry(PLAYBACK)).await;
        rig.state.playback_manager = Some(playback);
        let download = Arc::new(crate::handlers::playback::DownloadManager::new());
        download
            .create(download_session(DOWNLOAD, "downloading"))
            .await;
        rig.state.download_manager = Some(download);
        // 有日志行的回放归恢复循环管。
        crate::db::playback_recovery::insert(
            &rig.state.pool,
            &crate::db::playback_recovery::RecoveryRecord {
                stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
                stream_id: JOURNALED.into(),
                call_id: "call".into(),
                device_id: DEVICE.into(),
                channel_id: CHANNEL.into(),
                ssrc: "1200000001".into(),
                peer_addr: "127.0.0.1:15060".into(),
                transport: "unknown".into(),
                local_tag: Some("local".into()),
                remote_tag: None,
                media_server_id: "primary".into(),
                app: "rtp".into(),
                state: "inviting".into(),
                last_cseq: 1,
                media_port: Some(30002),
                created_at: None,
                updated_at: None,
            },
        )
        .await
        .unwrap();
        rig.with_dialog(SECOND_DOWNLOAD, InviteSessionStatus::Active)
            .await;
        let mut reconciler = Reconciler::default();
        let t0 = Instant::now();
        reconciler.run_once(&rig.state, &rig.client, t0).await;
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL)
            .await;
        assert!(rig.closes().is_empty());
        assert!(!rig.queue().contains(JOURNALED));
        rig._web.abort();
    }

    /// 中间被本进程接管过一轮：重新计时，连续两轮无主才关。
    #[tokio::test]
    async fn reconciliation_counts_a_listener_afresh_once_it_becomes_unowned() {
        let mut rig = start(&[(PLAYBACK, 30001)]).await;
        let mut reconciler = Reconciler::default();
        let t0 = Instant::now();
        reconciler.run_once(&rig.state, &rig.client, t0).await;
        let playback = Arc::new(crate::handlers::playback::PlaybackManager::new());
        playback.create(playback_entry(PLAYBACK)).await;
        rig.state.playback_manager = Some(playback.clone());
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL)
            .await;
        playback.remove(PLAYBACK).await;
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL * 2)
            .await;
        assert!(rig.closes().is_empty(), "刚变成无主的那一轮就关了");
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL * 3)
            .await;
        assert_eq!(rig.closes(), [PLAYBACK]);
        rig._web.abort();
    }

    /// 中间被本机的一个对话用过一轮：同样重新计时。
    #[tokio::test]
    async fn reconciliation_counts_a_listener_afresh_once_its_dialog_ended() {
        let mut rig = start(&[(DOWNLOAD, 30000)]).await;
        let mut reconciler = Reconciler::default();
        let t0 = Instant::now();
        reconciler.run_once(&rig.state, &rig.client, t0).await;
        rig.with_dialog(DOWNLOAD, InviteSessionStatus::Active).await;
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL)
            .await;
        rig.state
            .sip_server
            .as_ref()
            .unwrap()
            .invite_session_manager()
            .update_status("call", InviteSessionStatus::Terminated)
            .await;
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL * 2)
            .await;
        assert!(rig.closes().is_empty(), "对话刚结束的那一轮就关了");
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL * 3)
            .await;
        assert_eq!(rig.closes(), [DOWNLOAD]);
        rig._web.abort();
    }

    /// 监听消失后又出现同名的新监听：同样重新计时。
    #[tokio::test]
    async fn reconciliation_counts_a_listener_afresh_after_it_disappeared() {
        let rig = start(&[(PLAYBACK, 30001)]).await;
        let mut reconciler = Reconciler::default();
        let t0 = Instant::now();
        reconciler.run_once(&rig.state, &rig.client, t0).await;
        rig.zlm.listeners.lock().unwrap().clear();
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL)
            .await;
        rig.zlm
            .listeners
            .lock()
            .unwrap()
            .push((PLAYBACK.to_owned(), 30002));
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL * 2)
            .await;
        assert!(rig.closes().is_empty(), "新出现的监听第一轮就关了");
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL * 3)
            .await;
        assert_eq!(rig.closes(), [PLAYBACK]);
        rig._web.abort();
    }

    #[tokio::test]
    async fn reconciliation_does_nothing_when_several_nodes_share_the_media() {
        let mut rig = start(&[(DOWNLOAD, 30000)]).await;
        let mut config = (*rig.state.config).clone();
        config.cluster.single_node_mode = false;
        rig.state.config = Arc::new(config);
        let mut reconciler = Reconciler::default();
        let t0 = Instant::now();
        reconciler.run_once(&rig.state, &rig.client, t0).await;
        reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL)
            .await;
        assert!(rig.closes().is_empty());
        rig._web.abort();
    }

    /// 关不掉的遗留监听交给重试队列，端口一起记下。
    #[tokio::test]
    async fn reconciliation_queues_a_leftover_it_cannot_close() {
        let rig = start(&[(DOWNLOAD, 30000)]).await;
        let mut reconciler = Reconciler::default();
        let t0 = Instant::now();
        reconciler.run_once(&rig.state, &rig.client, t0).await;
        rig.zlm.reject_close.store(true, Ordering::SeqCst);
        let report = reconciler
            .run_once(&rig.state, &rig.client, t0 + RECONCILE_INTERVAL)
            .await;
        assert_eq!(
            report,
            ReconcileReport {
                closed: 0,
                queued: 1
            }
        );
        let entry = rig.queue().get(DOWNLOAD).expect("queued");
        assert_eq!(entry.port, Some(30000));
        rig._web.abort();
    }

    #[tokio::test]
    async fn pending_cleanups_are_listed_oldest_first_with_the_node() {
        let mut state = crate::test_support::app_state().await;
        let client = Arc::new(ZlmClient::new("127.0.0.1", 18080, "secret"));
        state.zlm_client = Some(client.clone());
        state.zlm_clients.insert("primary".into(), client.clone());
        let t0 = Instant::now();
        client
            .cleanup_queue()
            .enqueue("a", Some(30001), "BYE sent", t0 + Duration::from_secs(5));
        client.cleanup_queue().enqueue("b", None, "BYE sent", t0);
        let items = pending_media_cleanups(&state);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["streamId"], "b");
        assert_eq!(items[0]["node"], "primary");
        assert_eq!(items[0]["attempts"], 0);
        assert_eq!(items[0]["failedForSecs"], 0);
        assert_eq!(items[0]["nextRetryInSecs"], 15);
        assert_eq!(items[1]["streamId"], "a");
        assert_eq!(items[1]["port"], 30001);
        assert_eq!(items[1]["nextRetryInSecs"], 20);
    }
}
