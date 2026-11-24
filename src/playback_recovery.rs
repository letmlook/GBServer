//! 回放跨进程恢复。
//!
//! 每条回放在起流前都写一行恢复日志（见 `handlers::playback::start_playback_invite`），
//! 对话结束时删除。进程被终止会留下没删的行：这里在启动时以及之后周期性地把它们
//! 收尾 —— 关掉残留的收流端口、按日志重建对话去通知设备、删除日志行并释放被隔离的
//! SSRC。
//!
//! 自动处理只在单节点模式下进行：多节点模式下无法证明一行日志属于哪个节点，
//! 自动去关端口或发 BYE 可能伤到别的节点正在使用的回放，所以只列出来等管理员重试。
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::db::playback_recovery::{ObservedRoute, RecoveryRecord};
use crate::handlers::playback::PlaybackSession;
use crate::sip::gb28181::device::TransportMode;
use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
use crate::sip::gb28181::recovery_routing::matches_registration_route;
use crate::sip::SipServer;
use crate::AppState;

/// 两次恢复之间的间隔。
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// 重建的对话从日志记录的最大 CSeq 再往后留出的余量。
///
/// 日志不可用期间发出的请求没有落库（见 `SipServer::reserve_durable_playback_cseq`），
/// 设备见过的序号可能比日志里的大。对话内请求只要求序号严格递增，留出余量后
/// 重启后的第一个请求一定排在设备见过的所有请求之后。
const RESTORED_CSEQ_MARGIN: u32 = 64;

/// 正在起流的回放（从写日志行到请求结束）。这些行归各自的请求管，恢复循环不碰。
static STARTING: std::sync::OnceLock<dashmap::DashMap<String, ()>> = std::sync::OnceLock::new();

/// 标记一条正在起流的回放；守卫释放时自动撤销标记。
pub(crate) struct StartingGuard(String);

pub(crate) fn mark_starting(stream_id: &str) -> StartingGuard {
    STARTING
        .get_or_init(dashmap::DashMap::new)
        .insert(stream_id.to_string(), ());
    StartingGuard(stream_id.to_string())
}

impl Drop for StartingGuard {
    fn drop(&mut self) {
        STARTING.get_or_init(dashmap::DashMap::new).remove(&self.0);
    }
}

fn is_starting(stream_id: &str) -> bool {
    STARTING
        .get_or_init(dashmap::DashMap::new)
        .contains_key(stream_id)
}

pub(crate) const CLUSTER_REASON: &str = "多节点模式下归属未知；重试前请确认该回放不属于其他节点";
pub(crate) const TCP_REASON: &str = "TCP 信令对话需设备重新注册后才能重试";
const NO_ROUTE_REASON: &str = "未记录设备的实际信令地址，无法通知设备";
const UNKNOWN_TRANSPORT_REASON: &str = "信令传输方式未知，无法通知设备";

/// 一次恢复尝试的结果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RecoveryOutcome {
    /// 本地已清理，日志行已删除。`device_notified` 表示是否向设备发送了结束对话的 BYE
    /// （设备是否执行未确认）。
    Cleaned { device_notified: bool },
    /// 这一轮没有进展，日志行保留。
    Pending { reason: String },
}

/// 启动即恢复一次，之后周期性地处理没处理完的日志行。
pub async fn run(state: AppState) {
    loop {
        match recover_once(&state).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "已收尾上次进程遗留的回放"),
            Err(error) => tracing::warn!("回放恢复这一轮未完成，稍后重试: {}", error),
        }
        tokio::time::sleep(SWEEP_INTERVAL).await;
    }
}

/// 处理本进程没有对应会话的日志行。返回这一轮收尾的行数。
pub(crate) async fn recover_once(state: &AppState) -> sqlx::Result<usize> {
    let Some(sip) = state.sip_server.clone() else {
        return Ok(0);
    };
    let records = crate::db::playback_recovery::list_retained(&state.pool).await?;
    let mut settled = 0;
    for record in &records {
        // 正在起流的请求自己管它的日志行。
        if is_starting(&record.stream_id) {
            continue;
        }
        // 本进程里仍有这条对话或这个流的会话：它归起流请求或待清理列表管。
        if sip
            .invite_session_manager()
            .get(&record.call_id)
            .await
            .is_some()
        {
            continue;
        }
        if let Some(manager) = state.playback_manager.as_ref() {
            if manager.get(&record.stream_id).await.is_some() {
                continue;
            }
        }
        match recover_record(state, &sip, record, false).await {
            Ok(RecoveryOutcome::Cleaned { device_notified }) => {
                settled += 1;
                tracing::info!(
                    stream = %record.stream_id,
                    call_id = %record.call_id,
                    device_notified,
                    "已收尾上次进程遗留的回放"
                );
            }
            Ok(RecoveryOutcome::Pending { reason }) => {
                tracing::debug!(stream = %record.stream_id, "回放恢复暂不能完成：{}", reason);
            }
            Err(error) => {
                tracing::warn!(stream = %record.stream_id, "回放恢复未完成，稍后重试：{}", error);
            }
        }
    }
    Ok(settled)
}

/// 收尾一条回放日志：先做与设备无关的本地清理，再结束设备侧的对话。
///
/// `manual` 为管理员显式重试：不受单节点模式限制，也用于还没过起流宽限的行。
/// 本地清理没有向媒体节点确认成功之前不发 BYE —— BYE 一旦发出会话就结束了，
/// 日志行随之删除，没关掉的收流端口就再也没有记录可循。
pub(crate) async fn recover_record(
    state: &AppState,
    sip: &Arc<SipServer>,
    record: &RecoveryRecord,
    manual: bool,
) -> Result<RecoveryOutcome, String> {
    let single_node = sip.is_single_node_mode();
    if !single_node && !manual {
        return Ok(RecoveryOutcome::Pending {
            reason: CLUSTER_REASON.to_string(),
        });
    }
    let stream_id = record.stream_id.as_str();

    // 1) 本地清理：关掉收流端口与流，并向节点确认端口确实不在了。
    if !ensure_local_cleanup(state, record).await? {
        return Ok(RecoveryOutcome::Pending {
            reason: "媒体节点上的收流端口尚未确认关闭".to_string(),
        });
    }

    // 2) 设备侧还有对话要结束：用内存里仍在的对话，或按日志重建一条。
    let existing = sip
        .invite_session_manager()
        .get(&record.call_id)
        .await
        .filter(|session| session.is_active());
    let call_id = if let Some(existing) = existing {
        existing.call_id
    } else if !dialog_is_complete(record) {
        // 对话从未建立，没有可以通知的设备对话，本地清理完就结束。
        delete_record(state, sip, stream_id).await?;
        return Ok(RecoveryOutcome::Cleaned {
            device_notified: false,
        });
    } else {
        match restore_dialog(state, sip, record).await? {
            Some(call_id) => call_id,
            None => {
                return Ok(RecoveryOutcome::Pending {
                    reason: route_blocker(state, sip, record)
                        .await
                        .unwrap_or(NO_ROUTE_REASON)
                        .to_string(),
                });
            }
        }
    };
    ensure_manager_entry(state, record).await;

    // 3) 通知设备。发送失败时对话与日志行都保留，留在恢复列表里等重试。
    match sip.send_session_bye_by_call_id(&call_id).await {
        Ok(_) => {
            if let Some(manager) = state.playback_manager.as_ref() {
                manager.remove(stream_id).await;
            }
            // 会话终结的回调也会删这一行；这里等它删完再返回，重试的结果才是确定的。
            sip.settle_playback_journal(stream_id).await;
            Ok(RecoveryOutcome::Cleaned {
                device_notified: true,
            })
        }
        Err(error) => Ok(RecoveryOutcome::Pending {
            reason: format!("BYE 未发送，对话已保留供重试：{error}"),
        }),
    }
}

/// 关掉这条回放在媒体节点上的收流端口与流，并向节点确认端口已经不在。
/// 节点不可达时返回错误，由调用方稍后重试。
async fn ensure_local_cleanup(state: &AppState, record: &RecoveryRecord) -> Result<bool, String> {
    let Some(client) = state
        .get_zlm_client(Some(record.media_server_id.as_str()))
        .or_else(|| state.zlm_client.clone())
    else {
        // 没有可用的媒体节点客户端，无从确认，按未清理处理。
        return Ok(false);
    };
    let node = format!("节点 {}:{}", client.ip, client.http_port);
    let _ = client
        .close_streams(None, Some(&record.app), Some(&record.stream_id), true)
        .await;
    client
        .close_rtp_server(&record.stream_id)
        .await
        .map_err(|error| format!("关闭收流端口失败（{node}）：{error}"))?;
    let listeners = client
        .list_rtp_servers()
        .await
        .map_err(|error| format!("无法确认收流端口状态（{node}）：{error}"))?;
    Ok(!listeners
        .iter()
        .any(|listener| listener.stream_id == record.stream_id))
}

/// 按日志重建一条已建立的回放对话。实际信令路由不可用时返回 `None`。
async fn restore_dialog(
    state: &AppState,
    sip: &Arc<SipServer>,
    record: &RecoveryRecord,
) -> Result<Option<String>, String> {
    if route_blocker(state, sip, record).await.is_some() {
        return Ok(None);
    }
    let route = crate::db::playback_recovery::get_observed_route(&state.pool, &record.stream_id)
        .await
        .map_err(|error| format!("读取回放信令路由失败：{error}"))?
        .ok_or_else(|| NO_ROUTE_REASON.to_string())?;
    let peer: SocketAddr = route
        .peer_addr
        .parse()
        .map_err(|_| format!("记录的信令地址无效：{}", route.peer_addr))?;
    let cseq = u32::try_from(record.last_cseq)
        .ok()
        .filter(|cseq| *cseq >= 1)
        .and_then(|cseq| cseq.checked_add(RESTORED_CSEQ_MARGIN))
        .filter(|cseq| *cseq <= i32::MAX as u32)
        .ok_or_else(|| format!("记录的 CSeq 无效或已耗尽：{}", record.last_cseq))?;

    let mut session = InviteSession::new(
        &record.call_id,
        &record.device_id,
        &record.channel_id,
        StreamType::Playback,
        peer,
    );
    session.status = InviteSessionStatus::Active;
    session.set_device_info(&peer.ip().to_string(), peer.port());
    // 对话标识原样取自日志：tag 与 CSeq 都不能重新生成，否则设备认不出这个对话。
    session.set_local_dialog(record.local_tag.as_deref().unwrap_or_default(), cseq);
    session.set_remote_tag(record.remote_tag.as_deref().unwrap_or_default());
    session.set_zlm_stream(&record.stream_id, &record.app);
    session.media_port = u16::try_from(record.media_port.unwrap_or_default()).unwrap_or_default();
    session.rtp_port = u16::try_from(record.media_port.unwrap_or_default()).ok();
    session.ssrc = Some(record.ssrc.clone());
    session.signaling_transport = Some(route.transport.clone());
    session.actual_signaling_peer = Some(peer);
    Ok(Some(sip.register_restored_playback(session).await))
}

/// 确保这条回放出现在恢复列表里（列表取自 `PlaybackManager`）。
async fn ensure_manager_entry(state: &AppState, record: &RecoveryRecord) {
    let Some(manager) = state.playback_manager.as_ref() else {
        return;
    };
    if manager.get(&record.stream_id).await.is_some() {
        return;
    }
    manager
        .create(PlaybackSession {
            stream_id: record.stream_id.clone(),
            call_id: Some(record.call_id.clone()),
            device_id: record.device_id.clone(),
            channel_id: record.channel_id.clone(),
            app: record.app.clone(),
            stream: record.stream_id.clone(),
            media_server_id: (!record.media_server_id.is_empty())
                .then(|| record.media_server_id.clone()),
            schema: "rtsp".into(),
            // 起止时间没有记进日志；恢复列表与停止流程都不用它们。
            start_time: String::new(),
            end_time: None,
            current_time: String::new(),
            speed: 1.0,
            paused: false,
            source: "gb28181_playback_invite".into(),
            cleanup_pending: true,
        })
        .await;
}

async fn delete_record(
    state: &AppState,
    sip: &Arc<SipServer>,
    stream_id: &str,
) -> Result<(), String> {
    crate::db::playback_recovery::delete(&state.pool, stream_id)
        .await
        .map_err(|error| format!("删除回放恢复日志失败：{error}"))?;
    sip.release_retained_playback_ssrc(stream_id);
    Ok(())
}

/// 日志里的对话标识足够向设备发送对话内请求。
fn dialog_is_complete(record: &RecoveryRecord) -> bool {
    matches!(record.state.as_str(), "active" | "cleanup_pending")
        && record
            .local_tag
            .as_deref()
            .is_some_and(|tag| !tag.is_empty())
        && record
            .remote_tag
            .as_deref()
            .is_some_and(|tag| !tag.is_empty())
}

/// 重建的对话发往哪里：优先用对话实际使用的信令路由，其次才是设备的注册地址。
async fn observed_route(
    state: &AppState,
    sip: &Arc<SipServer>,
    record: &RecoveryRecord,
) -> Result<Option<ObservedRoute>, String> {
    if let Some(route) =
        crate::db::playback_recovery::get_observed_route(&state.pool, &record.stream_id)
            .await
            .map_err(|error| format!("读取回放信令路由失败：{error}"))?
    {
        return Ok(Some(route));
    }
    // 日志里只有设备的注册地址、没有记录传输方式：仅当设备此刻在本进程登记的地址
    // 与它一致时才使用，并且沿用登记的传输方式。
    let device = sip.device_manager().get(&record.device_id).await;
    let registered = device
        .as_ref()
        .filter(|device| device.online)
        .and_then(|device| device.addr);
    let Ok(peer) = record.peer_addr.parse::<SocketAddr>() else {
        return Ok(None);
    };
    if registered != Some(peer) {
        return Ok(None);
    }
    let transport = match record.transport.as_str() {
        "udp" => record.transport.clone(),
        "tcp" => record.transport.clone(),
        _ => match device.as_ref().map(|device| &device.transport) {
            Some(TransportMode::TCP) => "tcp".to_string(),
            _ => "udp".to_string(),
        },
    };
    Ok(Some(ObservedRoute {
        stream_id: record.stream_id.clone(),
        peer_addr: record.peer_addr.clone(),
        transport,
    }))
}

/// 对话无法按日志通知设备时给出原因。
async fn route_blocker(
    state: &AppState,
    sip: &Arc<SipServer>,
    record: &RecoveryRecord,
) -> Option<&'static str> {
    let Some(route) = observed_route(state, sip, record).await.ok()? else {
        return Some(NO_ROUTE_REASON);
    };
    match route.transport.as_str() {
        "udp" => None,
        "tcp" => {
            // TCP 连接不能跨进程保留：只有设备在本进程从同一地址重新注册过，
            // 才有一条可以发送 BYE 的连接。
            let registration = sip
                .device_manager()
                .authenticated_registration(&record.device_id)
                .await;
            if matches_registration_route(&route.peer_addr, "tcp", registration) {
                None
            } else {
                Some(TCP_REASON)
            }
        }
        _ => Some(UNKNOWN_TRANSPORT_REASON),
    }
}

/// 恢复列表里一行只剩日志时，说明它为什么还在、能不能由管理员重试。
pub(crate) async fn pending_reason(
    state: &AppState,
    sip: &Arc<SipServer>,
    record: &RecoveryRecord,
) -> (bool, String) {
    if sip
        .invite_session_manager()
        .get(&record.call_id)
        .await
        .is_some_and(|session| session.is_active())
    {
        return (true, "BYE 未能发送，对话仍在等待重试".to_string());
    }
    if !sip.is_single_node_mode() {
        return (true, CLUSTER_REASON.to_string());
    }
    if !dialog_is_complete(record) {
        return (true, "对话未建立，等待确认收流端口已关闭".to_string());
    }
    match route_blocker(state, sip, record).await {
        Some(reason) => (false, reason.to_string()),
        None => (true, "等待媒体节点可达以清理收流端口".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn record(state: &str) -> RecoveryRecord {
        RecoveryRecord {
            stream_id: "playback_dev_ch".into(),
            call_id: "playback_dev_call".into(),
            device_id: "dev".into(),
            channel_id: "ch".into(),
            ssrc: "1200000001".into(),
            peer_addr: "127.0.0.1:15060".into(),
            transport: "unknown".into(),
            local_tag: Some("local".into()),
            remote_tag: Some("remote".into()),
            media_server_id: "zlm".into(),
            app: "rtp".into(),
            state: state.into(),
            last_cseq: 1,
            media_port: None,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn dialog_is_complete_only_with_both_tags_in_an_established_state() {
        assert!(dialog_is_complete(&record("active")));
        assert!(dialog_is_complete(&record("cleanup_pending")));
        assert!(!dialog_is_complete(&record("inviting")));
        let mut missing = record("active");
        missing.remote_tag = Some(String::new());
        assert!(!dialog_is_complete(&missing));
        let mut missing = record("active");
        missing.local_tag = None;
        assert!(!dialog_is_complete(&missing));
    }

    #[test]
    fn a_start_marker_only_lives_as_long_as_its_guard() {
        assert!(!is_starting(STREAM));
        let guard = mark_starting(STREAM);
        assert!(is_starting(STREAM));
        drop(guard);
        assert!(!is_starting(STREAM));
    }

    const STREAM: &str = "playback_dev_ch_interrupted";
    const SSRC: &str = "1200000001";

    /// 只实现恢复用到的接口的假 ZLM；`listRtpServer` 如实反映 `closeRtpServer` 的结果。
    struct FakeZlm {
        client: crate::zlm::ZlmClient,
        closed: Arc<AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeZlm {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn fake_zlm(port: Option<u16>, listeners: Vec<String>) -> FakeZlm {
        use axum::extract::Query;
        let open = Arc::new(Mutex::new(
            listeners.into_iter().collect::<HashSet<String>>(),
        ));
        let closed = Arc::new(AtomicUsize::new(0));
        let listed = open.clone();
        let counted = closed.clone();
        let router = axum::Router::new()
            .route(
                "/index/api/listRtpServer",
                axum::routing::get(move || {
                    let listed = listed.clone();
                    async move {
                        let data: Vec<serde_json::Value> = listed
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|id| serde_json::json!({"stream_id": id, "port": 30000}))
                            .collect();
                        axum::Json(serde_json::json!({"code": 0, "data": data}))
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move |query: Query<HashMap<String, String>>| {
                    let open = open.clone();
                    let closed = counted.clone();
                    async move {
                        closed.fetch_add(1, Ordering::SeqCst);
                        let id = query.get("stream_id").cloned().unwrap_or_default();
                        let hit = open.lock().unwrap().remove(&id);
                        axum::Json(serde_json::json!({"code": 0, "hit": u8::from(hit)}))
                    }
                }),
            )
            .route(
                "/index/api/close_streams",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"code": 0})) }),
            );
        let addr: std::net::SocketAddr = port
            .map(|port| std::net::SocketAddr::from(([127, 0, 0, 1], port)))
            .unwrap_or_else(|| "127.0.0.1:0".parse().unwrap());
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        FakeZlm {
            client: crate::zlm::ZlmClient::new("127.0.0.1", port, "test"),
            closed,
            server,
        }
    }

    /// 上个进程在回放进行中被终止后留下的一行：对话已建立，并记录了实际信令路由。
    async fn journal_interrupted_playback(
        pool: &crate::db::Pool,
        peer: std::net::SocketAddr,
        transport: &str,
        stream: &str,
    ) {
        use crate::db::playback_recovery as journal;
        journal::ensure_table(pool).await.unwrap();
        let mut interrupted = record("active");
        interrupted.stream_id = stream.into();
        interrupted.call_id = format!("playback_dev_{stream}");
        interrupted.ssrc = SSRC.into();
        interrupted.local_tag = Some("local-tag".into());
        interrupted.remote_tag = Some("remote-tag".into());
        interrupted.last_cseq = 5;
        interrupted.media_port = Some(30000);
        // 早就过了起流宽限。
        interrupted.created_at = Some("2000-01-01 00:00:00".into());
        journal::insert(pool, &interrupted).await.unwrap();
        journal::insert_observed_route(
            pool,
            &ObservedRoute {
                stream_id: stream.into(),
                peer_addr: peer.to_string(),
                transport: transport.into(),
            },
        )
        .await
        .unwrap();
    }

    /// 模拟进程重启：同一个库，全新的 SIP 服务与回放管理器。
    async fn restarted(
        pool: crate::db::Pool,
        zlm: Option<Arc<crate::zlm::ZlmClient>>,
        single_node: bool,
    ) -> AppState {
        let mut state = crate::test_support::app_state().await;
        state.pool = pool.clone();
        let mut sip = SipServer::new(crate::config::SipConfig::default(), pool, None);
        sip.set_single_node_mode(single_node);
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        sip.restore_playback_ssrcs().await.unwrap();
        state.sip_server = Some(Arc::new(sip));
        state.zlm_client = zlm;
        state.playback_manager = Some(Arc::new(crate::handlers::playback::PlaybackManager::new()));
        state
    }

    fn admin_headers(state: &AppState) -> axum::http::HeaderMap {
        let token = crate::auth::JwtKeys::new(state.config.jwt.secret.as_bytes())
            .create_token("admin", 60)
            .unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("access-token", token.parse().unwrap());
        headers
    }

    async fn receive(buf: &mut [u8], socket: &tokio::net::UdpSocket) -> String {
        let (n, _) = tokio::time::timeout(std::time::Duration::from_secs(2), socket.recv_from(buf))
            .await
            .expect("no SIP request arrived")
            .unwrap();
        std::str::from_utf8(&buf[..n]).unwrap().to_string()
    }

    /// SIP 请求 `CSeq: <n> <METHOD>` 里的序号。
    fn commanded_cseq(message: &str) -> u32 {
        let line = message
            .lines()
            .find(|line| line.starts_with("CSeq:"))
            .expect("request has a CSeq header");
        line.split_whitespace()
            .nth(1)
            .and_then(|number| number.parse().ok())
            .unwrap_or_else(|| panic!("malformed CSeq header: {line}"))
    }

    async fn assert_no_request(socket: &tokio::net::UdpSocket) {
        let mut buf = [0u8; 2048];
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(300),
            socket.recv_from(&mut buf)
        )
        .await
        .is_err());
    }

    /// 复现 2026-11-15 的三个现象并确认都已修复：重启后恢复列表里找不到这条回放、
    /// 收流端口残留、新旧回放拿到同一个 SSRC。
    #[tokio::test]
    async fn restart_lists_closes_and_notifies_an_interrupted_playback() {
        use crate::db::playback_recovery as journal;
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let zlm = fake_zlm(None, vec![STREAM.into()]).await;
        let device = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        journal_interrupted_playback(&pool, device.local_addr().unwrap(), "udp", STREAM).await;
        let state = restarted(pool.clone(), Some(Arc::new(zlm.client.clone())), true).await;

        // 重启后列表里能看到它。
        let listed = crate::handlers::playback::playback_recovery_list(
            axum::extract::State(state.clone()),
            admin_headers(&state),
            axum::extract::Query(crate::handlers::playback::RecoveryListQuery::default()),
        )
        .await
        .unwrap()
        .0
        .data
        .unwrap();
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["items"][0]["streamId"], STREAM);
        assert_eq!(
            listed["items"][0]["callId"],
            format!("playback_dev_{STREAM}")
        );

        // 这一条还没收尾时，新的回放拿不到它占着的 SSRC。
        let sip = state.sip_server.clone().unwrap();
        let fresh = sip.test_playback_lease("dev", "ch").unwrap();
        assert_ne!(fresh.ssrc(), SSRC);

        assert_eq!(recover_once(&state).await.unwrap(), 1);

        // 设备收到的是原对话内的 BYE：标识原样，CSeq 越过日志里记录的最大值。
        let mut buf = [0u8; 4096];
        let message = receive(&mut buf, &device).await;
        assert!(message.starts_with("BYE "), "{message}");
        assert!(
            message.contains(&format!("Call-ID: playback_dev_{STREAM}")),
            "{message}"
        );
        assert!(message.contains(";tag=local-tag"), "{message}");
        assert!(message.contains(";tag=remote-tag"), "{message}");
        // 日志记录的最大序号是 5；重建的对话在它之上留出 64 的余量，下一个请求是 70。
        // 期望值写死：余量本身也是被测行为，引用常量会让改动常量的错误漏过。
        let cseq = commanded_cseq(&message);
        assert_eq!(cseq, 70, "{message}");

        // 收流端口已关，日志行已删。
        assert_eq!(zlm.closed.load(Ordering::SeqCst), 1);
        assert!(zlm.client.list_rtp_servers().await.unwrap().is_empty());
        assert!(journal::get(&pool, STREAM).await.unwrap().is_none());
        assert!(state
            .playback_manager
            .as_ref()
            .unwrap()
            .get(STREAM)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_row_whose_start_is_still_in_flight_is_left_to_its_request() {
        use crate::db::playback_recovery as journal;
        // 「正在起流」标记是进程级的，用例并行执行：这里用一个别的用例不碰的流标识。
        const IN_FLIGHT: &str = "playback_dev_ch_in_flight";
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let zlm = fake_zlm(None, vec![IN_FLIGHT.into()]).await;
        let device = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        journal_interrupted_playback(&pool, device.local_addr().unwrap(), "udp", IN_FLIGHT).await;
        let state = restarted(pool.clone(), Some(Arc::new(zlm.client.clone())), true).await;
        // 起流请求还在进行：它自己管这一行。
        let starting = mark_starting(IN_FLIGHT);
        assert_eq!(recover_once(&state).await.unwrap(), 0);
        assert_eq!(zlm.closed.load(Ordering::SeqCst), 0);
        assert!(journal::get(&pool, IN_FLIGHT).await.unwrap().is_some());
        assert_no_request(&device).await;
        // 请求结束后（无论成败），这一行就归恢复循环管。
        drop(starting);
        assert_eq!(recover_once(&state).await.unwrap(), 1);
        assert!(journal::get(&pool, IN_FLIGHT).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn tcp_dialog_waits_for_the_device_to_register_again() {
        use crate::db::playback_recovery as journal;
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let zlm = fake_zlm(None, vec![STREAM.into()]).await;
        let device = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        journal_interrupted_playback(&pool, device.local_addr().unwrap(), "tcp", STREAM).await;
        let state = restarted(pool.clone(), Some(Arc::new(zlm.client.clone())), true).await;
        assert_eq!(recover_once(&state).await.unwrap(), 0);

        // 与设备无关的本地清理照做：收流端口关掉了。
        assert_eq!(zlm.closed.load(Ordering::SeqCst), 1);
        assert!(zlm.client.list_rtp_servers().await.unwrap().is_empty());
        // 但不通知设备：没有可以发送的连接，也就不重建对话。
        assert_no_request(&device).await;
        let saved = journal::get(&pool, STREAM)
            .await
            .unwrap()
            .expect("日志行保留");
        assert_eq!(saved.state, "active");
        assert!(state
            .playback_manager
            .as_ref()
            .unwrap()
            .get(STREAM)
            .await
            .is_none());
        assert!(state
            .sip_server
            .as_ref()
            .unwrap()
            .invite_session_manager()
            .find_by_call_id(&saved.call_id)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn multi_node_mode_neither_closes_nor_notifies() {
        use crate::db::playback_recovery as journal;
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let zlm = fake_zlm(None, vec![STREAM.into()]).await;
        let device = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        journal_interrupted_playback(&pool, device.local_addr().unwrap(), "udp", STREAM).await;
        let state = restarted(pool.clone(), Some(Arc::new(zlm.client.clone())), false).await;
        assert_eq!(recover_once(&state).await.unwrap(), 0);
        assert_eq!(zlm.closed.load(Ordering::SeqCst), 0);
        assert_no_request(&device).await;
        assert!(journal::get(&pool, STREAM).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn unreachable_media_node_is_retried_on_the_next_round() {
        use crate::db::playback_recovery as journal;
        // 先占住端口再放掉，得到一个此刻没有服务在监听的端口。
        let holder = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = holder.local_addr().unwrap().port();
        drop(holder);
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let device = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        journal_interrupted_playback(&pool, device.local_addr().unwrap(), "udp", STREAM).await;
        let state = restarted(
            pool.clone(),
            Some(Arc::new(crate::zlm::ZlmClient::new(
                "127.0.0.1",
                port,
                "test",
            ))),
            true,
        )
        .await;

        // 节点不可达：这一轮什么都不删，也不去通知设备。
        assert_eq!(recover_once(&state).await.unwrap(), 0);
        assert!(journal::get(&pool, STREAM).await.unwrap().is_some());
        assert_no_request(&device).await;

        // 节点恢复后下一轮补上。
        let _zlm = fake_zlm(Some(port), vec![STREAM.into()]).await;
        assert_eq!(recover_once(&state).await.unwrap(), 1);
        let mut buf = [0u8; 4096];
        let message = receive(&mut buf, &device).await;
        assert_eq!(commanded_cseq(&message), 70, "{message}");
        assert!(journal::get(&pool, STREAM).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_unestablished_row_is_removed_once_its_listener_is_confirmed_closed() {
        use crate::db::playback_recovery as journal;
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let zlm = fake_zlm(None, vec![STREAM.into()]).await;
        let device = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        journal::ensure_table(&pool).await.unwrap();
        // 进程在发出 INVITE 之后、收到应答之前被终止。
        let mut interrupted = record("inviting");
        interrupted.stream_id = STREAM.into();
        interrupted.call_id = format!("playback_dev_{STREAM}");
        interrupted.ssrc = SSRC.into();
        interrupted.remote_tag = None;
        interrupted.media_port = Some(30000);
        interrupted.created_at = Some("2000-01-01 00:00:00".into());
        journal::insert(&pool, &interrupted).await.unwrap();
        let state = restarted(pool.clone(), Some(Arc::new(zlm.client.clone())), true).await;

        assert_eq!(recover_once(&state).await.unwrap(), 1);
        assert_eq!(zlm.closed.load(Ordering::SeqCst), 1);
        // 对话从未建立：设备那一侧没有可以结束的对话，不发 BYE。
        assert_no_request(&device).await;
        assert!(journal::get(&pool, STREAM).await.unwrap().is_none());
    }

    async fn assert_administrator_retry_recovers(single_node: bool) {
        use crate::db::playback_recovery as journal;
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let zlm = fake_zlm(None, vec![STREAM.into()]).await;
        let device = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        journal_interrupted_playback(&pool, device.local_addr().unwrap(), "udp", STREAM).await;
        let state = restarted(
            pool.clone(),
            Some(Arc::new(zlm.client.clone())),
            single_node,
        )
        .await;
        // 这一行的日志刚写不久（没过起流宽限）：自动恢复不会碰它，重试不受宽限限制。
        let fresh = pool.sql("UPDATE gb_playback_recovery SET created_at = ? WHERE stream_id = ?");
        let written = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        crate::dispatch_exec!(&pool, |p| {
            sqlx::query(&fresh).bind(written).bind(STREAM).execute(p)
        })
        .unwrap();

        let result = crate::handlers::playback::playback_recovery_retry(
            axum::extract::State(state.clone()),
            admin_headers(&state),
            axum::extract::Path(STREAM.to_string()),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(result.code, 0, "{}", result.msg);
        let data = result.data.unwrap();
        assert_eq!(data["status"], "local_cleanup_complete");
        assert_eq!(data["deviceResult"], "unconfirmed");
        assert!(data["message"]
            .as_str()
            .unwrap()
            .contains("已按原对话向设备发送 BYE"));
        let mut buf = [0u8; 4096];
        let message = receive(&mut buf, &device).await;
        assert!(
            message.contains(&format!("Call-ID: playback_dev_{STREAM}")),
            "{message}"
        );
        assert_eq!(commanded_cseq(&message), 70, "{message}");
        assert!(zlm.client.list_rtp_servers().await.unwrap().is_empty());
        assert!(journal::get(&pool, STREAM).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_administrator_retry_recovers_a_persisted_dialog() {
        assert_administrator_retry_recovers(true).await;
    }

    /// 多节点模式下自动恢复不做任何事，但管理员的显式重试仍然可以收尾。
    #[tokio::test]
    async fn an_administrator_retry_also_recovers_in_multi_node_mode() {
        assert_administrator_retry_recovers(false).await;
    }
}
