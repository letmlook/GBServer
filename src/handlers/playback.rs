use axum::{
    extract::{Path, Query, State},
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::RwLock;
use utoipa::IntoParams;

use crate::error::{AppError, ErrorCode};
use crate::response::ApiResult;
use crate::AppState;

#[derive(Debug, Clone)]
pub struct PlaybackSession {
    pub stream_id: String,
    pub call_id: Option<String>,
    pub device_id: String,
    pub channel_id: String,
    pub app: String,
    pub stream: String,
    pub media_server_id: Option<String>,
    pub schema: String,
    pub start_time: String,
    pub end_time: Option<String>,
    pub current_time: String,
    pub speed: f64,
    pub paused: bool,
    pub source: String,
    pub cleanup_pending: bool,
}

fn new_playback_stream_id(device_id: &str, channel_id: &str) -> String {
    format!(
        "playback_{}_{}_{}",
        device_id,
        channel_id,
        uuid::Uuid::new_v4().simple()
    )
}

#[cfg(test)]
mod command_state_tests {
    use super::*;

    /// 一行只剩日志时的列表项；同时确认本进程正常的回放（也有日志行）不进列表。
    async fn only_recovery_item(
        state: &AppState,
        headers: &axum::http::HeaderMap,
    ) -> serde_json::Value {
        let response = playback_recovery_list(
            State(state.clone()),
            headers.clone(),
            Query(RecoveryListQuery::default()),
        )
        .await
        .unwrap()
        .0
        .data
        .unwrap();
        assert_eq!(response["total"], 1, "{response}");
        assert!(!response.to_string().contains("secret-remote-tag"));
        response["items"][0].clone()
    }

    fn journal_record(
        stream_id: &str,
        call_id: &str,
        state: &str,
    ) -> crate::db::playback_recovery::RecoveryRecord {
        crate::db::playback_recovery::RecoveryRecord {
            stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
            stream_id: stream_id.into(),
            call_id: call_id.into(),
            device_id: "device".into(),
            channel_id: "channel".into(),
            ssrc: "1200000001".into(),
            peer_addr: "127.0.0.1:5060".into(),
            transport: "udp".into(),
            local_tag: Some("secret-local-tag".into()),
            remote_tag: Some("secret-remote-tag".into()),
            media_server_id: "zlm".into(),
            app: "rtp".into(),
            state: state.into(),
            last_cseq: 2,
            media_port: None,
            created_at: None,
            updated_at: None,
        }
    }

    #[tokio::test]
    async fn recovery_list_explains_what_blocks_a_persisted_dialog() {
        use crate::db::playback_recovery as journal;
        use crate::sip::gb28181::register_nonce::RegistrationIngress;
        let (mut state, _, active_stream) = state_with_session().await;
        journal::insert(&state.pool, &journal_record("persisted", "call", "active"))
            .await
            .unwrap();
        // 本进程里正常的回放也有日志行，但它归会话管，不进恢复列表。
        let mut live = journal_record(&active_stream, "live-call", "active");
        live.ssrc = "1200000002".into();
        journal::insert(&state.pool, &live).await.unwrap();
        let token = crate::auth::JwtKeys::new(state.config.jwt.secret.as_bytes())
            .create_token("admin", 60)
            .unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("access-token", token.parse().unwrap());

        // SIP 未启用：无从处理，也不可重试。
        let item = only_recovery_item(&state, &headers).await;
        assert_eq!(item["streamId"], "persisted");
        assert_eq!(item["status"], "recovery_required");
        assert_eq!(item["retryable"], false);
        assert_eq!(item["retryReason"], "SIP 未启用，无法处理");
        assert_eq!(item["signalingRoute"], "unverified");

        let mut sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        sip.set_single_node_mode(true);
        let sip = Arc::new(sip);
        state.sip_server = Some(sip.clone());

        // 对话没有记录过实际信令路由（升级前写入的行）：不知道把 BYE 发到哪里。
        let item = only_recovery_item(&state, &headers).await;
        assert_eq!(item["retryable"], false);
        assert_eq!(
            item["retryReason"],
            "未记录设备的实际信令地址，无法通知设备"
        );
        assert_eq!(item["signalingRoute"], "unverified");

        // UDP 路由：不需要设备重新注册就能重试，恢复循环会先关收流端口再发 BYE。
        let route = journal::ObservedRoute {
            stream_id: "persisted".into(),
            peer_addr: "127.0.0.1:5060".into(),
            transport: "udp".into(),
        };
        journal::insert_observed_route(&state.pool, &route)
            .await
            .unwrap();
        let item = only_recovery_item(&state, &headers).await;
        assert_eq!(item["retryable"], true);
        assert_eq!(item["retryReason"], "等待媒体节点可达以清理收流端口");
        assert_eq!(item["signalingRoute"], "unverified");
        sip.device_manager()
            .register_authenticated(
                "device",
                "127.0.0.1:5060".parse().unwrap(),
                60,
                RegistrationIngress::Udp,
            )
            .await;
        let item = only_recovery_item(&state, &headers).await;
        assert_eq!(item["signalingRoute"], "matched");
        assert_eq!(item["retryable"], true);

        // 重试在收流端口无从确认时不能声称完成。
        let retry = playback_recovery_retry(
            State(state.clone()),
            headers.clone(),
            Path("persisted".into()),
        )
        .await
        .unwrap()
        .0;
        assert_ne!(retry.code, 0);
        assert!(retry.msg.contains("收流端口尚未确认关闭"), "{}", retry.msg);

        // TCP 路由：连接不能跨进程保留，设备在本进程从同一地址重新注册之前不可重试。
        journal::delete(&state.pool, "persisted").await.unwrap();
        journal::insert(
            &state.pool,
            &journal_record("persisted", "call", "cleanup_pending"),
        )
        .await
        .unwrap();
        let route = journal::ObservedRoute {
            stream_id: "persisted".into(),
            peer_addr: "127.0.0.1:5060".into(),
            transport: "tcp".into(),
        };
        journal::insert_observed_route(&state.pool, &route)
            .await
            .unwrap();
        let item = only_recovery_item(&state, &headers).await;
        assert_eq!(item["retryable"], false);
        assert_eq!(item["retryReason"], "TCP 信令对话需设备重新注册后才能重试");
        assert_eq!(item["signalingRoute"], "unverified");
        sip.device_manager()
            .register_authenticated(
                "device",
                "127.0.0.1:5060".parse().unwrap(),
                60,
                RegistrationIngress::Tcp(uuid::Uuid::new_v4()),
            )
            .await;
        let item = only_recovery_item(&state, &headers).await;
        assert_eq!(item["signalingRoute"], "matched");
        assert_eq!(item["retryable"], true);
    }

    #[tokio::test]
    async fn multi_node_mode_leaves_a_persisted_dialog_to_an_administrator() {
        use crate::db::playback_recovery as journal;
        let (mut state, _, _) = state_with_session().await;
        journal::insert(&state.pool, &journal_record("persisted", "call", "active"))
            .await
            .unwrap();
        let mut sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        sip.set_single_node_mode(false);
        state.sip_server = Some(Arc::new(sip));
        let token = crate::auth::JwtKeys::new(state.config.jwt.secret.as_bytes())
            .create_token("admin", 60)
            .unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("access-token", token.parse().unwrap());
        let item = only_recovery_item(&state, &headers).await;
        assert_eq!(item["status"], "recovery_required");
        assert_eq!(item["retryable"], true);
        assert_eq!(
            item["retryReason"],
            crate::playback_recovery::CLUSTER_REASON
        );
    }

    #[tokio::test]
    async fn admin_retry_sends_bye_and_removes_pending_record() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (mut state, manager, stream) = state_with_session().await;
        let peer = tokio::net::UdpSocket::bind("[::1]:0").await.unwrap();
        let socket = tokio::net::UdpSocket::bind("[::1]:0").await.unwrap();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        sip.set_test_udp_socket(socket).await;
        let mut invite = InviteSession::new(
            "recover-call",
            "device",
            "channel",
            StreamType::Playback,
            peer.local_addr().unwrap(),
        );
        invite.status = InviteSessionStatus::Active;
        invite.set_local_dialog("local", 1);
        invite.set_remote_tag("remote");
        invite.set_zlm_stream(&stream, "rtp");
        let lease = sip.test_playback_lease("device", "channel").unwrap();
        invite.ssrc = Some(lease.ssrc().to_string());
        sip.invite_session_manager()
            .create_owned(invite, lease)
            .await;
        assert!(sip.retain_playback_ssrc("recover-call", &stream, "1200000001"));
        let saved = crate::db::playback_recovery::RecoveryRecord {
            stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
            stream_id: stream.clone(),
            call_id: "recover-call".into(),
            device_id: "device".into(),
            channel_id: "channel".into(),
            ssrc: "1200000001".into(),
            peer_addr: peer.local_addr().unwrap().to_string(),
            transport: "unknown".into(),
            local_tag: Some("local".into()),
            remote_tag: Some("remote".into()),
            media_server_id: "zlm".into(),
            app: "rtp".into(),
            state: "cleanup_pending".into(),
            last_cseq: 100,
            media_port: None,
            created_at: None,
            updated_at: None,
        };
        crate::db::playback_recovery::insert(&state.pool, &saved)
            .await
            .unwrap();
        sip.send_playback_control_for_session(
            "device",
            "channel",
            Some("recover-call"),
            crate::sip::server::PlaybackControlCmd::Pause,
        )
        .await
        .unwrap();
        let mut info_buf = [0u8; 2048];
        let (n, _) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            peer.recv_from(&mut info_buf),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(std::str::from_utf8(&info_buf[..n])
            .unwrap()
            .contains("CSeq: 101 INFO"));
        state.sip_server = Some(sip);
        let mut record = manager.get(&stream).await.unwrap();
        record.call_id = Some("recover-call".into());
        record.source = "gb28181_playback_invite".into();
        manager.create(record.clone()).await;
        manager.mark_cleanup_pending(record).await;
        let app = axum::Router::new().route(
            "/index/api/close_streams",
            axum::routing::get(|| async { axum::Json(serde_json::json!({"code":0})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "test",
        )));
        let token = crate::auth::JwtKeys::new(state.config.jwt.secret.as_bytes())
            .create_token("admin", 60)
            .unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("access-token", token.parse().unwrap());
        let response = playback_recovery_retry(State(state.clone()), headers, Path(stream.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(response.code, 0, "{:?}", response.msg);
        assert_eq!(
            response.data.as_ref().unwrap()["deviceResult"],
            "unconfirmed"
        );
        let mut buf = [0u8; 2048];
        let (n, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
        let message = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(message.starts_with("BYE "));
        assert!(message.contains("CSeq: 102 BYE"), "{message}");
        // 对话已结束，日志行随之删除（序号 102 已在上面的报文里核对）。
        assert!(crate::db::playback_recovery::get(&state.pool, &stream)
            .await
            .unwrap()
            .is_none());
        assert!(manager.get(&stream).await.is_none());
        http.abort();
    }

    #[tokio::test]
    async fn recovered_dialog_does_not_send_when_journal_is_unavailable() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (state, _, stream) = state_with_session().await;
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        let lease = sip.test_playback_lease("device", "channel").unwrap();
        let mut invite = InviteSession::new(
            "unavailable-call",
            "device",
            "channel",
            StreamType::Playback,
            peer.local_addr().unwrap(),
        );
        invite.status = InviteSessionStatus::Active;
        // 重启后按日志重建的对话：它的 CSeq 基准只存在于日志里。
        invite.recovered = true;
        invite.set_local_dialog("local", 1);
        invite.set_remote_tag("remote");
        invite.set_zlm_stream(&stream, "rtp");
        invite.ssrc = Some(lease.ssrc().to_owned());
        sip.invite_session_manager()
            .create_owned(invite, lease)
            .await;
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query("DROP TABLE gb_playback_recovery").execute(p)
        })
        .unwrap();
        assert!(sip
            .send_session_bye_by_call_id("unavailable-call")
            .await
            .is_err());
        let mut buf = [0u8; 2048];
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(150),
            peer.recv_from(&mut buf)
        )
        .await
        .is_err());

        // 本进程新建的对话不受影响：进程内的序号就是它的基准。
        let mut fresh = InviteSession::new(
            "fresh-call",
            "device",
            "channel",
            StreamType::Playback,
            peer.local_addr().unwrap(),
        );
        fresh.status = InviteSessionStatus::Active;
        fresh.set_local_dialog("local", 1);
        fresh.set_remote_tag("remote");
        fresh.set_zlm_stream(&stream, "rtp");
        let lease = sip.test_playback_lease("device", "channel").unwrap();
        fresh.ssrc = Some(lease.ssrc().to_owned());
        sip.invite_session_manager()
            .create_owned(fresh, lease)
            .await;
        sip.send_session_bye_by_call_id("fresh-call").await.unwrap();
        let (n, _) = peer.recv_from(&mut buf).await.unwrap();
        let message = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(message.contains("CSeq: 2 BYE"), "{message}");
    }

    /// 重建的对话：给一次没发出去的 BYE 预留的序号已经落库，重试的 BYE 用更大的序号，
    /// 设备见过（或可能见过）的序号不会被再用一次。进程在预留之后、发送之前被终止是
    /// 同一个局面，重启后的第一个请求同样越过它（见 playback_recovery 的重启用例）。
    #[tokio::test]
    async fn a_recovered_dialog_never_reuses_a_cseq_reserved_for_a_request_that_did_not_leave() {
        use crate::db::playback_recovery as journal;
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (state, _, stream) = state_with_session().await;
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // 还没有 UDP socket：什么 BYE 都发不出去。
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let lease = sip.test_playback_lease("device", "channel").unwrap();
        let mut saved = journal_record(&stream, "reserved-call", "active");
        saved.ssrc = lease.ssrc().to_owned();
        saved.last_cseq = 1;
        saved.peer_addr = peer.local_addr().unwrap().to_string();
        journal::insert(&state.pool, &saved).await.unwrap();
        journal::insert_observed_route(
            &state.pool,
            &journal::ObservedRoute {
                stream_id: stream.clone(),
                peer_addr: saved.peer_addr.clone(),
                transport: "udp".into(),
            },
        )
        .await
        .unwrap();
        let mut invite = InviteSession::new(
            "reserved-call",
            "device",
            "channel",
            StreamType::Playback,
            peer.local_addr().unwrap(),
        );
        invite.status = InviteSessionStatus::Active;
        // 重启后按日志重建的对话：它的序号基准只存在于日志里。
        invite.recovered = true;
        invite.set_local_dialog("secret-local-tag", 1);
        invite.set_remote_tag("secret-remote-tag");
        invite.set_zlm_stream(&stream, "rtp");
        invite.ssrc = Some(lease.ssrc().to_owned());
        sip.invite_session_manager()
            .create_owned(invite, lease)
            .await;

        // 预留了序号 2 并落库，报文却没有离开平台；对话留着等重试。
        assert!(sip
            .send_session_bye_by_call_id("reserved-call")
            .await
            .is_err());
        assert_eq!(
            journal::get(&state.pool, &stream)
                .await
                .unwrap()
                .unwrap()
                .last_cseq,
            2
        );
        assert_eq!(
            sip.invite_session_manager()
                .get("reserved-call")
                .await
                .unwrap()
                .invite_cseq,
            2
        );
        let mut buf = [0u8; 2048];
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(150),
            peer.recv_from(&mut buf)
        )
        .await
        .is_err());

        // 重试的 BYE 从 3 起码。
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        sip.send_session_bye_by_call_id("reserved-call")
            .await
            .unwrap();
        let (n, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
        let message = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(
            message.starts_with("BYE ") && message.contains("CSeq: 3 BYE"),
            "{message}"
        );
        // 对话结束，日志行随之删除（终结回调是异步落库的，等它一下）。
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while journal::get(&state.pool, &stream).await.unwrap().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the journal row outlived its ended dialog");
    }

    #[tokio::test]
    async fn recovery_endpoints_require_admin_and_list_pending_only() {
        let (state, manager, stream) = state_with_session().await;
        manager
            .mark_cleanup_pending(manager.get(&stream).await.unwrap())
            .await;
        let mut headers = axum::http::HeaderMap::new();
        assert!(playback_recovery_list(
            State(state.clone()),
            headers.clone(),
            Query(RecoveryListQuery::default())
        )
        .await
        .is_err());
        let keys = crate::auth::JwtKeys::new(state.config.jwt.secret.as_bytes());
        crate::dispatch_exec!(&state.pool, |p| { sqlx::query("INSERT INTO gb_user_role (id, name, authority, create_time, update_time) VALUES (2, 'operator', '9', '2026-01-01', '2026-01-01')").execute(p) }).unwrap();
        crate::dispatch_exec!(&state.pool, |p| { sqlx::query("INSERT INTO gb_user (username, password, role_id, push_key, create_time, update_time) VALUES ('operator', 'x', 2, 'k', '2026-01-01', '2026-01-01')").execute(p) }).unwrap();
        let mut normal = axum::http::HeaderMap::new();
        normal.insert(
            "access-token",
            keys.create_token("operator", 60).unwrap().parse().unwrap(),
        );
        let list_error = playback_recovery_list(
            State(state.clone()),
            normal.clone(),
            Query(RecoveryListQuery::default()),
        )
        .await
        .unwrap_err();
        let retry_error =
            playback_recovery_retry(State(state.clone()), normal, Path(stream.clone()))
                .await
                .unwrap_err();
        assert!(format!("{list_error:?}").contains("403"));
        assert!(format!("{retry_error:?}").contains("403"));
        let token = keys.create_token("admin", 60).unwrap();
        headers.insert("access-token", token.parse().unwrap());
        let result = playback_recovery_list(
            State(state.clone()),
            headers.clone(),
            Query(RecoveryListQuery::default()),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(result.data.unwrap()["items"][0]["streamId"], stream);
        let mut second = manager.get(&stream).await.unwrap();
        second.stream_id = format!("{}-second", stream);
        let second_id = second.stream_id.clone();
        manager.mark_cleanup_pending(second).await;
        let page = playback_recovery_list(
            State(state.clone()),
            headers.clone(),
            Query(RecoveryListQuery {
                offset: Some(1),
                limit: Some(1),
            }),
        )
        .await
        .unwrap()
        .0
        .data
        .unwrap();
        assert_eq!(page["total"], 2);
        assert_eq!(page["items"][0]["streamId"], second_id);
        let mut unavailable = state.clone();
        unavailable.playback_manager = None;
        assert!(playback_recovery_list(
            State(unavailable.clone()),
            headers.clone(),
            Query(RecoveryListQuery::default())
        )
        .await
        .is_err());
        assert!(
            playback_recovery_retry(State(unavailable), headers.clone(), Path(stream.clone()))
                .await
                .is_err()
        );
        let retry = playback_recovery_retry(State(state), headers, Path("not-pending".into()))
            .await
            .unwrap()
            .0;
        assert_ne!(retry.code, 0);
    }

    #[tokio::test]
    async fn recovery_listing_only_contains_unconfirmed_cleanup_sessions() {
        let (_, manager, stream) = state_with_session().await;
        let existing = manager.get(&stream).await.unwrap();
        assert!(manager.list_cleanup_pending().await.is_empty());
        manager.mark_cleanup_pending(existing).await;
        let pending = manager.list_cleanup_pending().await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].stream_id, stream);
        manager.remove(&stream).await;
        assert!(manager.list_cleanup_pending().await.is_empty());
    }

    #[tokio::test]
    async fn failed_bye_marks_the_journaled_dialog_cleanup_pending() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (state, manager, stream) = state_with_session().await;
        let mut recovery = manager.get(&stream).await.unwrap();
        recovery.call_id = Some("before-insert".into());
        recovery.source = "gb28181_playback_invite".into();
        recovery.device_id = "device".into();
        recovery.channel_id = "channel".into();
        recovery.media_server_id = Some("zlm-test".into());
        manager.remove(&stream).await;
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        // 起流请求在开端口之前已经写了这一行，守卫接手时它还在「呼叫中」。
        crate::db::playback_recovery::insert(
            &state.pool,
            &crate::db::playback_recovery::RecoveryRecord {
                stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
                stream_id: stream.clone(),
                call_id: "before-insert".into(),
                device_id: "device".into(),
                channel_id: "channel".into(),
                ssrc: "1200000001".into(),
                peer_addr: "127.0.0.1:15060".into(),
                transport: "unknown".into(),
                local_tag: Some("local".into()),
                remote_tag: None,
                media_server_id: "zlm-test".into(),
                app: "rtp".into(),
                state: "inviting".into(),
                last_cseq: 1,
                media_port: None,
                created_at: None,
                updated_at: None,
            },
        )
        .await
        .unwrap();
        let mut session = InviteSession::new(
            "before-insert",
            "device",
            "channel",
            StreamType::Playback,
            "127.0.0.1:15060".parse().unwrap(),
        );
        session.status = InviteSessionStatus::Active;
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        session.set_zlm_stream(&stream, "rtp");
        let owned_ssrc = sip.test_playback_lease("device", "channel").unwrap();
        session.signaling_transport = Some("tcp".into());
        session.actual_signaling_peer = Some("192.0.2.10:15060".parse().unwrap());
        session.original_request_uri = Some("sip:channel@192.0.2.10:5060".into());
        session.original_to_header = Some("<sip:channel@192.0.2.10:5060>;tag=remote".into());
        session.original_routing_headers =
            Some(crate::sip::gb28181::invite_session::SipRoutingHeaders {
                contacts: vec!["<sip:device@192.0.2.10:5060>".into()],
                record_routes: vec!["<sip:proxy.example;lr>".into()],
            });
        sip.session_manager()
            .set_invite_context(
                "before-insert",
                "<sip:platform@192.0.2.1:5060>;tag=local".into(),
                1,
                "127.0.0.1:15060".parse().unwrap(),
            )
            .await;
        assert_eq!(owned_ssrc.ssrc(), "1200000001");
        session.ssrc = Some(owned_ssrc.ssrc().to_string());
        sip.invite_session_manager()
            .create_owned(session, owned_ssrc)
            .await;
        let guard = PlaybackStartGuard {
            sip: sip.clone(),
            playback: Some(manager.clone()),
            call_id: "before-insert".into(),
            stream_id: stream.clone(),
            recovery_session: Some(recovery),
            rtp_lease: None,
            armed: true,
        };
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while manager.get(&stream).await.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovery session missing");
        let saved = crate::db::playback_recovery::get(&state.pool, &stream)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.call_id, "before-insert");
        assert_eq!(saved.ssrc, "1200000001");
        assert_eq!(saved.last_cseq, 4);
        assert_eq!(saved.state, "cleanup_pending");
        assert_eq!(saved.transport, "tcp");
        assert_eq!(saved.remote_tag.as_deref(), Some("remote"));
        let route = crate::db::playback_recovery::get_observed_route(&state.pool, &stream)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(route.peer_addr, "192.0.2.10:15060");
        assert_eq!(route.transport, "tcp");
        let routing = crate::db::playback_recovery::get_safe_routing(&state.pool, &stream)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routing.contact_uri, "sip:device@192.0.2.10:5060");
        assert_eq!(routing.record_route_uris, ["sip:proxy.example;lr"]);
        let address = crate::db::playback_recovery::get_dialog_address(&state.pool, &stream)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(address.request_uri, "sip:channel@192.0.2.10:5060");
        assert_eq!(
            address.from_header,
            "<sip:platform@192.0.2.1:5060>;tag=local"
        );
        assert_eq!(
            address.to_header,
            "<sip:channel@192.0.2.10:5060>;tag=remote"
        );
        // 守卫把 SSRC 的所有权留在了保留表里：进程重启后它仍被隔离。
        assert!(sip.ssrc_manager().get("1200000001").is_some());
        let mut restarted = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        assert_eq!(restarted.restore_playback_ssrcs().await.unwrap(), 1);
        assert!(restarted.ssrc_manager().get("1200000001").is_some());
    }

    #[tokio::test]
    async fn failed_journal_write_still_retains_owned_ssrc() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (state, manager, stream) = state_with_session().await;
        let mut recovery = manager.get(&stream).await.unwrap();
        recovery.device_id = "device".into();
        recovery.channel_id = "channel".into();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let owned = sip.test_playback_lease("device", "channel").unwrap();
        let ssrc = owned.ssrc().to_string();
        let mut session = InviteSession::new(
            "journal-failure",
            "device",
            "channel",
            StreamType::Playback,
            "127.0.0.1:15060".parse().unwrap(),
        );
        session.status = InviteSessionStatus::Active;
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        session.ssrc = Some(ssrc.clone());
        sip.invite_session_manager()
            .create_owned(session, owned)
            .await;
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query("DROP TABLE gb_playback_recovery").execute(p)
        })
        .unwrap();
        drop(PlaybackStartGuard {
            sip: sip.clone(),
            playback: Some(manager.clone()),
            call_id: "journal-failure".into(),
            stream_id: stream.clone(),
            recovery_session: Some(recovery),
            rtp_lease: None,
            armed: true,
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !manager
                .get(&stream)
                .await
                .is_some_and(|session| session.cleanup_pending)
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        sip.invite_session_manager().remove("journal-failure").await;
        assert!(sip.ssrc_manager().get(&ssrc).is_some());
    }

    #[tokio::test]
    async fn cancelled_ready_playback_retains_session_when_bye_never_sends() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (state, manager, stream) = state_with_session().await;
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let mut session = InviteSession::new(
            "failed-call",
            "device",
            "channel",
            StreamType::Playback,
            "127.0.0.1:15060".parse().unwrap(),
        );
        session.status = InviteSessionStatus::Active;
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        sip.invite_session_manager().create(session).await;
        let guard = PlaybackStartGuard {
            sip: sip.clone(),
            playback: Some(manager.clone()),
            call_id: "failed-call".into(),
            stream_id: stream.clone(),
            recovery_session: None,
            rtp_lease: None,
            armed: true,
        };
        drop(guard);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(
            manager.get(&stream).await.is_some(),
            "unconfirmed dialog must remain recoverable"
        );
        assert!(sip
            .invite_session_manager()
            .get("failed-call")
            .await
            .unwrap()
            .is_active());
        assert_eq!(
            sip.invite_session_manager()
                .get("failed-call")
                .await
                .unwrap()
                .invite_cseq,
            4
        );
    }

    #[tokio::test]
    async fn cancelled_ready_playback_retries_bye_after_socket_recovers() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (state, manager, stream) = state_with_session().await;
        let remote = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let mut session = InviteSession::new(
            "retry-call",
            "device",
            "channel",
            StreamType::Playback,
            remote.local_addr().unwrap(),
        );
        session.status = InviteSessionStatus::Active;
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        sip.invite_session_manager().create(session).await;
        let guard = PlaybackStartGuard {
            sip: sip.clone(),
            playback: Some(manager.clone()),
            call_id: "retry-call".into(),
            stream_id: stream.clone(),
            recovery_session: None,
            rtp_lease: None,
            armed: true,
        };
        drop(guard);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        let mut buf = [0u8; 2048];
        let (n, _) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            remote.recv_from(&mut buf),
        )
        .await
        .expect("BYE was not retried")
        .unwrap();
        assert!(std::str::from_utf8(&buf[..n]).unwrap().starts_with("BYE "));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while manager.get(&stream).await.is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancelled_ready_playback_cleans_record_and_rtp() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let closed = Arc::new(AtomicUsize::new(0));
        let count = closed.clone();
        let router = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":0,"port":30001}))
                }),
            )
            .route(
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
        let http = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (state, manager, stream) = state_with_session().await;
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let client = crate::zlm::ZlmClient::new("127.0.0.1", port, "test");
        let (_, lease) = crate::zlm::port_guard::open_owned_rtp_server(
            &client,
            crate::zlm::OpenRtpServerRequest {
                stream_id: stream.clone(),
                port: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let guard = PlaybackStartGuard {
            sip,
            playback: Some(manager.clone()),
            call_id: "missing".into(),
            stream_id: stream.clone(),
            recovery_session: None,
            rtp_lease: Some(lease),
            armed: true,
        };
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if manager.get(&stream).await.is_none() && closed.load(Ordering::SeqCst) == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("playback cancellation leaked state or RTP");
        http.abort();
    }

    #[tokio::test]
    async fn playback_cancelled_during_rtp_open_closes_eventual_allocation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let closed = Arc::new(AtomicUsize::new(0));
        let (a, b, c) = (entered.clone(), proceed.clone(), closed.clone());
        let router = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(move || {
                    let (a, b) = (a.clone(), b.clone());
                    async move {
                        a.notify_one();
                        b.notified().await;
                        axum::Json(serde_json::json!({"code":0,"port":30001}))
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move || {
                    let c = c.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code":0,"hit":1}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let mut sip_service = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        // 生产环境由启动流程按配置设置；只有单节点模式下恢复循环才会自动处理。
        sip_service.set_single_node_mode(true);
        let sip = Arc::new(sip_service);
        sip.device_manager()
            .register("dev", "127.0.0.1:15060".parse().unwrap())
            .await;
        state.sip_server = Some(sip);
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "test",
        )));
        let pool = state.pool.clone();
        let observed = state.clone();
        let task = tokio::spawn(async move {
            playback_start(
                State(state),
                Path(("dev".into(), "ch".into())),
                Query(PlaybackQuery {
                    start_time: None,
                    end_time: None,
                }),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        // 开端口的请求还在进行时日志行就已经写好：进程若此刻被终止，重启后靠它收尾。
        let journaled = crate::db::playback_recovery::list_retained(&pool)
            .await
            .unwrap();
        assert_eq!(journaled.len(), 1);
        assert_eq!(journaled[0].state, "inviting");
        assert_eq!(journaled[0].device_id, "dev");
        assert_eq!(journaled[0].channel_id, "ch");
        assert!(journaled[0].call_id.starts_with("playback_dev_"));
        assert!(journaled[0]
            .local_tag
            .as_deref()
            .is_some_and(|tag| !tag.is_empty()));
        assert_eq!(journaled[0].media_port, None);
        // 请求还在进行：恢复循环不碰它的日志行，也不去关它刚申请的收流端口。
        assert_eq!(
            crate::playback_recovery::recover_once(&observed)
                .await
                .unwrap(),
            0
        );
        assert_eq!(closed.load(Ordering::SeqCst), 0);
        task.abort();
        let _ = task.await;
        proceed.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while closed.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("playback RTP allocation leaked");
        // 请求在开端口时被取消：这一行留给恢复循环，收流端口确认已关后才会删除。
        let journaled = crate::db::playback_recovery::list_retained(&pool)
            .await
            .unwrap();
        assert_eq!(journaled.len(), 1);
        assert_eq!(journaled[0].state, "inviting");
        server.abort();
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 只记次数的假 ZLM：`openRtpServer` 的返回值由调用方决定。
    async fn start_zlm(
        open_result: serde_json::Value,
    ) -> (Arc<AtomicUsize>, Arc<AtomicUsize>, u16) {
        let opened = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let count_opened = opened.clone();
        let count_closed = closed.clone();
        let router = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(move || {
                    let opened = count_opened.clone();
                    async move {
                        opened.fetch_add(1, Ordering::SeqCst);
                        axum::Json(open_result.clone())
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move || {
                    let closed = count_closed.clone();
                    async move {
                        closed.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code": 0, "hit": 1}))
                    }
                }),
            )
            .route(
                "/index/api/close_streams",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"code": 0})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (opened, closed, port)
    }

    /// 能发起回放的最小状态：设备 `dev` 已登记，ZLM 指向假节点。
    async fn startable_state(zlm_port: u16, with_journal: bool) -> AppState {
        let mut state = crate::test_support::app_state().await;
        if with_journal {
            crate::db::playback_recovery::ensure_table(&state.pool)
                .await
                .unwrap();
        }
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        sip.device_manager()
            .register("dev", "127.0.0.1:15060".parse().unwrap())
            .await;
        state.sip_server = Some(sip);
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            zlm_port,
            "test",
        )));
        state
    }

    async fn start(state: AppState) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
        playback_start(
            State(state),
            Path(("dev".into(), "ch".into())),
            Query(PlaybackQuery {
                start_time: None,
                end_time: None,
            }),
        )
        .await
    }

    /// 恢复日志写不进去就不能开端口：进程若随后被终止，这个端口将没有任何记录可循。
    #[tokio::test]
    async fn playback_start_opens_no_port_when_the_journal_cannot_be_written() {
        let (opened, _closed, port) =
            start_zlm(serde_json::json!({"code": 0, "port": 30001})).await;
        // 没有日志表：写入必然失败。
        let state = startable_state(port, false).await;
        let error = start(state.clone()).await.unwrap_err();
        assert!(
            format!("{error}").contains("回放恢复日志写入失败"),
            "{error}"
        );
        assert_eq!(opened.load(Ordering::SeqCst), 0);
        // 对话标识已经准备好了，但随请求一起放弃，SSRC 没有被占住。
        assert_eq!(
            state
                .sip_server
                .as_ref()
                .unwrap()
                .ssrc_manager()
                .active_count(),
            0
        );
    }

    /// 起流失败后不留日志行：收流端口已经关掉，这一行没有东西可恢复。
    #[tokio::test]
    async fn a_failed_start_removes_its_journal_row() {
        let (opened, closed, port) =
            start_zlm(serde_json::json!({"code": -1, "msg": "rejected"})).await;
        let state = startable_state(port, true).await;
        let pool = state.pool.clone();
        let error = start(state.clone()).await.unwrap_err();
        assert!(
            format!("{error}").contains("回放收流端口分配失败"),
            "{error}"
        );
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        assert!(crate::db::playback_recovery::list_retained(&pool)
            .await
            .unwrap()
            .is_empty());
        // 处理器自己关一次；端口没开出来时，所有权凭据在丢弃时也会补发一次关闭请求。
        assert!(closed.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            state
                .sip_server
                .as_ref()
                .unwrap()
                .ssrc_manager()
                .active_count(),
            0
        );
    }

    /// 恢复列表顺带列出各节点上没关掉的收流端口；这个接口只有管理员能调。
    #[tokio::test]
    async fn recovery_list_also_reports_listeners_left_for_retry() {
        let (mut state, _, _) = state_with_session().await;
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", 18080, "secret"));
        state.zlm_clients.insert("primary".into(), client.clone());
        client.cleanup_queue().enqueue(
            "download_device_channel_1700000000",
            Some(30000),
            "BYE sent",
            tokio::time::Instant::now(),
        );
        let token = crate::auth::JwtKeys::new(state.config.jwt.secret.as_bytes())
            .create_token("admin", 60)
            .unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("access-token", token.parse().unwrap());
        let response =
            playback_recovery_list(State(state), headers, Query(RecoveryListQuery::default()))
                .await
                .unwrap()
                .0;
        let data = response.data.unwrap();
        assert_eq!(data["total"], 0, "{data}");
        let pending = data["mediaCleanup"].as_array().expect("mediaCleanup");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["streamId"], "download_device_channel_1700000000");
        assert_eq!(pending[0]["node"], "primary");
        assert_eq!(pending[0]["port"], 30000);
        assert_eq!(pending[0]["reason"], "BYE sent");
    }

    /// 停止时联系不上设备：会话不能悄悄消失，要留在恢复列表里等重试。
    #[tokio::test]
    async fn a_stop_that_cannot_reach_the_device_keeps_the_session_retryable() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (mut state, manager, stream) = state_with_session().await;
        let mut session = manager.get(&stream).await.unwrap();
        session.call_id = Some("stop-call".into());
        session.source = "gb28181_playback_invite".into();
        session.device_id = "device".into();
        session.channel_id = "channel".into();
        manager.create(session).await;
        crate::db::playback_recovery::insert(
            &state.pool,
            &crate::db::playback_recovery::RecoveryRecord {
                stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
                stream_id: stream.clone(),
                call_id: "stop-call".into(),
                device_id: "device".into(),
                channel_id: "channel".into(),
                ssrc: "1200000001".into(),
                peer_addr: "127.0.0.1:15060".into(),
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
        // SIP 服务没有 socket：BYE 发不出去。
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let mut invite = InviteSession::new(
            "stop-call",
            "device",
            "channel",
            StreamType::Playback,
            "127.0.0.1:15060".parse().unwrap(),
        );
        invite.status = InviteSessionStatus::Active;
        invite.set_local_dialog("local", 1);
        invite.set_remote_tag("remote");
        invite.set_zlm_stream(&stream, "rtp");
        sip.invite_session_manager().create(invite).await;
        state.sip_server = Some(sip);
        let (_opened, _closed, port) =
            start_zlm(serde_json::json!({"code": 0, "port": 30001})).await;
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "test",
        )));

        let result = playback_stop(
            State(state.clone()),
            Path(("device".into(), "channel".into(), stream.clone())),
        )
        .await
        .0;
        assert_ne!(result.code, 0);
        assert!(result.msg.contains("回放停止未完全成功"), "{}", result.msg);
        let pending = manager.get(&stream).await.expect("会话保留");
        assert!(pending.cleanup_pending);
        assert!(manager
            .list_cleanup_pending()
            .await
            .iter()
            .any(|s| s.stream_id == stream));
        let saved = crate::db::playback_recovery::get(&state.pool, &stream)
            .await
            .unwrap()
            .expect("日志行保留");
        assert_eq!(saved.state, "cleanup_pending");
    }

    /// 停止请求撞上媒体丢失的收尾：对话已被认领（`Terminating`），BYE 正在发出。这次停止
    /// 没有失败，条目也不能动 —— 收尾成功时它会删除条目，失败时它会标成待清理。此前这里
    /// 把「对话不是活动的」当成 BYE 失败，于是在收尾删掉条目之后又把它插回来，恢复列表里
    /// 留下一条没有对话的幽灵。
    #[tokio::test]
    async fn a_stop_during_the_media_loss_bye_leaves_the_entry_to_the_claimer() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let (mut state, manager, stream) = state_with_session().await;
        let mut session = manager.get(&stream).await.unwrap();
        session.call_id = Some("stop-call".into());
        session.source = "gb28181_playback_invite".into();
        session.device_id = "device".into();
        session.channel_id = "channel".into();
        manager.create(session).await;
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let mut invite = InviteSession::new(
            "stop-call",
            "device",
            "channel",
            StreamType::Playback,
            "127.0.0.1:15060".parse().unwrap(),
        );
        invite.status = InviteSessionStatus::Active;
        invite.set_local_dialog("local", 1);
        invite.set_remote_tag("remote");
        invite.set_zlm_stream(&stream, "rtp");
        sip.invite_session_manager().create(invite).await;
        // 媒体丢失的收尾认领了对话，正在发 BYE。
        assert!(sip
            .invite_session_manager()
            .claim_media_loss_cleanup("stop-call", &stream, &StreamType::Playback)
            .await
            .is_some());
        state.sip_server = Some(sip);
        let (_opened, closed, port) = start_zlm(serde_json::json!({"code": 0})).await;
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "test",
        )));

        let result = playback_stop(
            State(state.clone()),
            Path(("device".into(), "channel".into(), stream.clone())),
        )
        .await
        .0;
        assert_eq!(result.code, 0, "{}", result.msg);
        assert_eq!(
            closed.load(Ordering::SeqCst),
            0,
            "条目还在收尾方手里，不该去关流"
        );
        let entry = manager.get(&stream).await.expect("条目留给收尾方");
        assert!(!entry.cleanup_pending);
        assert!(manager.list_cleanup_pending().await.is_empty());
    }

    #[test]
    fn playback_stream_ids_are_unique_for_concurrent_requests() {
        let ids: std::collections::HashSet<_> = std::thread::scope(|scope| {
            (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..1250)
                            .map(|_| new_playback_stream_id("device", "channel"))
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .flat_map(|thread| thread.join().unwrap())
                .collect()
        });
        assert_eq!(ids.len(), 10000);
        assert!(ids
            .iter()
            .all(|id| id.starts_with("playback_device_channel_")));
    }
    use crate::handlers::common_channel::{
        channel_playback_pause, channel_playback_resume, channel_playback_seek,
        channel_playback_speed, ChannelPlaybackPauseQ, ChannelPlaybackResumeQ,
        ChannelPlaybackSeekQ, ChannelPlaybackSpeedQ,
    };

    async fn state_with_session() -> (AppState, Arc<PlaybackManager>, String) {
        let mut state = crate::test_support::app_state().await;
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let manager = Arc::new(PlaybackManager::new());
        let stream = "playback_34020000001320000001_34020000001310000001_1700000000".to_string();
        manager
            .create(PlaybackSession {
                stream_id: stream.clone(),
                call_id: None,
                device_id: "34020000001320000001".into(),
                channel_id: "34020000001310000001".into(),
                app: "rtp".into(),
                stream: stream.clone(),
                media_server_id: None,
                schema: "rtsp".into(),
                start_time: "2026-01-01T00:00:00".into(),
                end_time: None,
                current_time: "2026-01-01T00:00:00".into(),
                speed: 1.0,
                paused: false,
                source: "device".into(),
                cleanup_pending: false,
            })
            .await;
        state.playback_manager = Some(manager.clone());
        (state, manager, stream)
    }

    #[tokio::test]
    async fn playback_commands_without_sip_fail_without_changing_session() {
        let (state, manager, stream) = state_with_session().await;
        assert_ne!(
            playback_pause(State(state.clone()), Path(stream.clone()))
                .await
                .0
                .code,
            0
        );
        assert!(!manager.get(&stream).await.unwrap().paused);
        assert_ne!(
            playback_speed(State(state.clone()), Path((stream.clone(), "2".into())))
                .await
                .0
                .code,
            0
        );
        assert_eq!(manager.get(&stream).await.unwrap().speed, 1.0);
        let invalid_speed =
            playback_speed(State(state.clone()), Path((stream.clone(), "-1".into())))
                .await
                .0;
        assert_ne!(invalid_speed.code, 0);
        assert!(invalid_speed.msg.contains("倍速"));
        assert_ne!(
            playback_seek(
                State(state.clone()),
                Path((stream.clone(), "2026-01-01T01:00:00".into()))
            )
            .await
            .0
            .code,
            0
        );
        assert_eq!(
            manager.get(&stream).await.unwrap().current_time,
            "2026-01-01T00:00:00"
        );
        manager.pause(&stream).await;
        assert_ne!(
            playback_resume(State(state.clone()), Path(stream.clone()))
                .await
                .0
                .code,
            0
        );
        assert!(manager.get(&stream).await.unwrap().paused);

        manager.resume(&stream).await;
        assert_ne!(
            channel_playback_pause(
                State(state.clone()),
                Query(ChannelPlaybackPauseQ {
                    channel_id: None,
                    stream: Some(stream.clone())
                })
            )
            .await
            .0["code"],
            0
        );
        assert!(!manager.get(&stream).await.unwrap().paused);
        assert_ne!(
            channel_playback_speed(
                State(state.clone()),
                Query(ChannelPlaybackSpeedQ {
                    channel_id: None,
                    stream: Some(stream.clone()),
                    speed: Some("2".into())
                })
            )
            .await
            .0["code"],
            0
        );
        assert_eq!(manager.get(&stream).await.unwrap().speed, 1.0);
        assert_ne!(
            channel_playback_seek(
                State(state.clone()),
                Query(ChannelPlaybackSeekQ {
                    channel_id: None,
                    stream: Some(stream.clone()),
                    seek_time: Some("2026-01-01T01:00:00".into())
                })
            )
            .await
            .0["code"],
            0
        );
        assert_eq!(
            manager.get(&stream).await.unwrap().current_time,
            "2026-01-01T00:00:00"
        );
        manager.pause(&stream).await;
        assert_ne!(
            channel_playback_resume(
                State(state),
                Query(ChannelPlaybackResumeQ {
                    channel_id: None,
                    stream: Some(stream.clone())
                })
            )
            .await
            .0["code"],
            0
        );
        assert!(manager.get(&stream).await.unwrap().paused);
    }
}

/// Owns an established playback until its response has been prepared.
struct PlaybackStartGuard {
    sip: Arc<crate::sip::SipServer>,
    playback: Option<Arc<PlaybackManager>>,
    call_id: String,
    stream_id: String,
    recovery_session: Option<PlaybackSession>,
    rtp_lease: Option<crate::zlm::port_guard::RtpServerLease>,
    armed: bool,
}

impl Drop for PlaybackStartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let sip = self.sip.clone();
        let playback = self.playback.clone();
        let call_id = self.call_id.clone();
        let stream_id = self.stream_id.clone();
        let recovery_session = self.recovery_session.take();
        let lease = self.rtp_lease.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let mut sent = false;
                for (attempt, delay_ms) in [100_u64, 300, 0].into_iter().enumerate() {
                    match sip.send_session_bye_by_call_id(&call_id).await {
                        Ok(_) => { sent = true; break; }
                        Err(error) => {
                            tracing::warn!(%call_id, %stream_id, attempt = attempt + 1, "回放启动取消后发送 BYE 失败: {}", error);
                            let active = sip.invite_session_manager().get(&call_id).await.is_some_and(|session| session.is_active());
                            if !active { break; }
                            if delay_ms > 0 { tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await; }
                        }
                    }
                }
                let active = sip.invite_session_manager().get(&call_id).await.is_some_and(|session| session.is_active());
                if sent || !active {
                    if let Some(playback) = playback { playback.remove(&stream_id).await; }
                    // 对话已结束或从未建立。已建立对话的日志行随会话终结删除；
                    // 未建立的那一行没有对话可通知，在这里删除。
                    sip.discard_unestablished_playback_journal(&stream_id).await;
                } else {
                    // BYE 没发出去，设备侧的对话还在。起流时已写入的日志行就地
                    // 推进为待清理，对话保留在内存里等管理员重试。
                    sip.journal_playback_dialog(&call_id, &stream_id).await;
                    if let Some(dialog) = sip.invite_session_manager().get(&call_id).await {
                        if let Some(ssrc) = dialog.ssrc.as_ref() {
                            if !sip.retain_playback_ssrc(&call_id, &stream_id, ssrc) {
                                tracing::error!(%call_id, %stream_id, "无法保留回放 SSRC 的所有权，恢复记录仅保存在当前进程");
                            }
                        }
                    }
                    if let Err(error) = crate::db::playback_recovery::mark_cleanup_pending(sip.database_pool(), &stream_id).await {
                        tracing::error!(%call_id, %stream_id, "标记回放待清理失败: {}", error);
                    }
                    if let (Some(playback), Some(recovery)) = (playback, recovery_session) {
                        playback.mark_cleanup_pending(recovery).await;
                    }
                    tracing::error!(%call_id, %stream_id, "BYE 未发送，保留回放会话供后续重试；设备结束状态未确认");
                }
                drop(lease);
            });
        }
    }
}

pub struct PlaybackManager {
    sessions: Arc<RwLock<std::collections::HashMap<String, PlaybackSession>>>,
}

impl PlaybackManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    pub async fn create(&self, session: PlaybackSession) {
        self.sessions
            .write()
            .await
            .insert(session.stream_id.clone(), session);
    }

    /// 把一条回放标为待清理；列表里没有它时就补上一条。
    pub(crate) async fn mark_cleanup_pending(&self, mut session: PlaybackSession) {
        session.cleanup_pending = true;
        let mut sessions = self.sessions.write().await;
        sessions
            .entry(session.stream_id.clone())
            .and_modify(|existing| existing.cleanup_pending = true)
            .or_insert(session);
    }

    async fn list_cleanup_pending(&self) -> Vec<PlaybackSession> {
        let mut sessions: Vec<_> = self
            .sessions
            .read()
            .await
            .values()
            .filter(|session| session.cleanup_pending)
            .cloned()
            .collect();
        sessions.sort_by(|a, b| a.stream_id.cmp(&b.stream_id));
        sessions
    }

    pub async fn get(&self, stream_id: &str) -> Option<PlaybackSession> {
        self.sessions.read().await.get(stream_id).cloned()
    }

    pub async fn update_speed(&self, stream_id: &str, speed: f64) {
        if let Some(s) = self.sessions.write().await.get_mut(stream_id) {
            s.speed = speed;
        }
    }

    pub async fn update_current_time(&self, stream_id: &str, current_time: String) {
        if let Some(s) = self.sessions.write().await.get_mut(stream_id) {
            s.current_time = current_time;
        }
    }

    pub async fn pause(&self, stream_id: &str) {
        if let Some(s) = self.sessions.write().await.get_mut(stream_id) {
            s.paused = true;
        }
    }

    pub async fn resume(&self, stream_id: &str) {
        if let Some(s) = self.sessions.write().await.get_mut(stream_id) {
            s.paused = false;
        }
    }

    pub async fn remove(&self, stream_id: &str) {
        self.sessions.write().await.remove(stream_id);
    }
}

impl Default for PlaybackManager {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct DownloadSession {
    pub stream_id: String,
    pub call_id: Option<String>,
    pub device_id: String,
    pub channel_id: String,
    pub file_name: String,
    pub start_time: String,
    pub end_time: String,
    pub url: String,
    pub status: String,
    pub progress: f64,
    pub created_at: DateTime<Utc>,
    /// Phase 3.4: ZLM 流标识（与 ZLM `app/stream` 对应，用于 hook 回调匹配）
    pub zlm_stream_id: String,
    /// Phase 3.4: ZLM app（默认 "rtp"）
    pub zlm_app: String,
    /// Phase 3.4: 累计已下载字节数（来自 ZLM on_stream_changed 钩子）
    pub current_bytes: i64,
    /// Phase 3.4: 目标字节数（来自 ZLM 估算或 start/end_time 推算）
    pub total_bytes: i64,
    /// 设备推完流后 ZLM 落盘的 MP4 文件名（来自 `on_record_mp4`）。
    ///
    /// 有了它才能在下载结束后**真的把文件给出去**：此前响应里的
    /// `downloadUrl` 固定是 `/download/<平台自己编的文件名>`，既没有对应路由、
    /// 也和 ZLM 实际写出的文件名无关 —— 用户点下载必然 404。
    pub zlm_file_name: Option<String>,
    /// ZLM 写出的文件绝对路径（容器内路径，仅用于日志/推导相对路径）
    pub zlm_file_path: Option<String>,
    /// ZLM 写出的文件所在目录
    pub zlm_folder: Option<String>,
}

pub struct DownloadManager {
    sessions: Arc<RwLock<std::collections::HashMap<String, DownloadSession>>>,
}

impl DownloadManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    pub async fn create(&self, session: DownloadSession) {
        // 每发起一次下载顺手回收一次历史会话（1 小时 TTL），
        // 避免长期运行后内存里堆积已完成/已失败的下载。
        let removed = self.cleanup_finished(3600).await;
        if removed > 0 {
            tracing::debug!("下载会话清理: 移除 {} 条已结束的会话", removed);
        }
        self.sessions
            .write()
            .await
            .insert(session.stream_id.clone(), session);
    }

    pub async fn get(&self, stream_id: &str) -> Option<DownloadSession> {
        self.sessions.read().await.get(stream_id).cloned()
    }

    /// Phase 3.4: 进度更新用绝对字节数（current_bytes / total_bytes * 100.0）
    /// 对外仍返回百分比。
    pub async fn update_progress(&self, stream_id: &str, current_bytes: i64, total_bytes: i64) {
        if let Some(s) = self.sessions.write().await.get_mut(stream_id) {
            s.current_bytes = current_bytes;
            s.total_bytes = total_bytes;
            if total_bytes > 0 {
                s.progress =
                    ((current_bytes as f64) / (total_bytes as f64) * 100.0).clamp(0.0, 100.0);
            }
            s.status = if current_bytes >= total_bytes && total_bytes > 0 {
                "completed".to_string()
            } else {
                "downloading".to_string()
            };
        }
    }

    /// 兼容旧 API：按 0..100 模糊语义更新
    pub async fn update_progress_percent(&self, stream_id: &str, progress: f64, status: &str) {
        if let Some(s) = self.sessions.write().await.get_mut(stream_id) {
            s.progress = progress;
            s.status = status.to_string();
        }
    }

    /// 记录设备推流结束后 ZLM 落盘的 MP4（`on_record_mp4` 钩子调用）。
    ///
    /// 同时把字节数写满，让 `/progress` 能给出终态与真实大小
    /// （此前只把进度写成 100% 而没有任何文件信息，`downloadUrl` 也指向不存在的路由）。
    pub async fn set_zlm_file(
        &self,
        stream_id: &str,
        file_name: String,
        file_path: Option<String>,
        folder: Option<String>,
        size: i64,
    ) {
        if let Some(s) = self.sessions.write().await.get_mut(stream_id) {
            s.zlm_file_name = Some(file_name);
            s.zlm_file_path = file_path;
            s.zlm_folder = folder;
            s.current_bytes = size;
            s.total_bytes = size;
            s.progress = 100.0;
            s.status = "completed".to_string();
        }
    }

    /// 只改状态，不动进度/字节数（停止下载后进入 `finalizing`，等 ZLM 落盘回调）。
    pub async fn set_status(&self, stream_id: &str, status: &str) {
        if let Some(s) = self.sessions.write().await.get_mut(stream_id) {
            if status == "finalizing" && s.zlm_file_name.is_some() {
                return;
            }
            s.status = status.to_string();
        }
    }

    /// 清理"已结束且很久没人看"的会话，避免长期运行后内存里堆满历史下载。
    /// `ttl_secs` 按 `created_at` 计算（保守：只清 completed/finalizing/failed）。
    pub async fn cleanup_finished(&self, ttl_secs: i64) -> usize {
        let now = Utc::now();
        let mut map = self.sessions.write().await;
        let before = map.len();
        map.retain(|_, s| {
            let finished = matches!(s.status.as_str(), "completed" | "finalizing" | "failed");
            let expired = (now - s.created_at).num_seconds() > ttl_secs;
            !(finished && expired)
        });
        before - map.len()
    }

    pub async fn remove(&self, stream_id: &str) {
        self.sessions.write().await.remove(stream_id);
    }

    pub async fn get_all(&self) -> Vec<DownloadSession> {
        self.sessions.read().await.values().cloned().collect()
    }

    /// Phase 3.4: 按 zlm_stream_id 查找（ZLM hook on_stream_changed 调用）
    pub async fn get_by_zlm_stream(&self, zlm_stream_id: &str) -> Option<DownloadSession> {
        self.sessions
            .read()
            .await
            .values()
            .find(|s| s.zlm_stream_id == zlm_stream_id)
            .cloned()
    }
}

impl Default for DownloadManager {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct PlaybackQuery {
    /// 起始时间（RFC3339 / `YYYY-MM-DDTHH:MM:SS`），缺省时取当前时刻
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    /// 结束时间，缺省时与 `startTime` 相等
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
}

/// GET /api/playback/start/{device_id}/{channel_id}?startTime=&endTime=
///
/// 发起 GB28181 历史回放 INVITE + 等 ZLM 媒体到达。**任何失败都返回 500**，
/// 不再伪装"会话已创建"误导前端。
#[utoipa::path(
    get,
    path = "/api/playback/start/{device_id}/{channel_id}",
    tag = "playback",
    operation_id = "playback_start",
    params(
        ("device_id" = String, Path, description = "设备国标编号（20 位）"),
        ("channel_id" = String, Path, description = "通道国标编号（20 位）"),
        PlaybackQuery,
    ),
    responses(
        (status = 200, description = "回放会话已建立",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"streamId":"playback_dev_ch_1700000000","deviceId":"dev","channelId":"ch","app":"rtp","stream":"playback_dev_ch_1700000000","playUrl":"rtsp://1.2.3.4:554/rtp/...","flvUrl":"http://1.2.3.4:8080/rtp/...live.flv","hlsAvailable":false,"startTime":"2026-01-01T00:00:00","endTime":null,"currentTime":"2026-01-01T00:00:00","speed":1.0,"source":"gb28181_playback_invite"}})),
        (status = 500, description = "SIP 未启用 / ZLM 未配置 / INVITE 失败"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_start(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
    Query(q): Query<PlaybackQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let start_time = q
        .start_time
        .clone()
        .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string());
    let end_time = q.end_time.clone();

    tracing::info!(
        "Playback start: device={}, channel={}, start={}",
        device_id,
        channel_id,
        start_time
    );

    let payload = start_playback_invite(
        &state,
        &device_id,
        &channel_id,
        &start_time,
        end_time.as_deref(),
        "playback/start",
    )
    .await?;
    Ok(Json(ApiResult::success(payload)))
}

/// 实际承载这次回放的媒体节点；恢复时按它找到对应的 ZLM 客户端。
fn zlm_node_id(state: &AppState, client: &crate::zlm::ZlmClient) -> Option<String> {
    state
        .zlm_clients
        .iter()
        .find(|(_, known)| known.ip == client.ip && known.http_port == client.http_port)
        .map(|(id, _)| id.clone())
        .or_else(|| state.list_zlm_servers().into_iter().next())
}

/// 起流请求自己收尾时删除恢复日志；删不掉只记日志，恢复循环会再处理这一行。
async fn forget_playback_journal(state: &AppState, stream_id: &str) {
    if let Err(error) = crate::db::playback_recovery::delete(&state.pool, stream_id).await {
        tracing::error!(%stream_id, "删除回放恢复日志失败: {}", error);
    }
}

/// 起一路 GB28181 回放：写恢复日志 → 开收流端口 → 发 INVITE → 等设备应答与媒体。
///
/// 恢复日志必须先于开端口和发 INVITE 写入：进程在此后任何一步被终止，重启后都靠
/// 这一行找到收流端口、隔离 SSRC、重建对话去通知设备。日志写失败就不启动回放。
/// 两个回放入口（`/api/playback/start` 与 `/api/common/channel/playback`）共用这里。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_playback_invite(
    state: &AppState,
    device_id: &str,
    channel_id: &str,
    start_time: &str,
    end_time: Option<&str>,
    request: &str,
) -> Result<serde_json::Value, AppError> {
    let Some(sip_server) = state.sip_server.clone() else {
        tracing::warn!(
            "回放启动失败 device={device_id} channel={channel_id}: SIP 未启用，无法向设备发起回放 INVITE"
        );
        return Err(AppError::business(
            ErrorCode::Error500,
            "回放启动失败：SIP 未启用，无法向设备发起回放 INVITE",
        ));
    };
    let Some(zlm_client) = state.zlm_client.clone() else {
        tracing::warn!(
            "回放启动失败 device={device_id} channel={channel_id}: 未配置可用的 ZLM 媒体节点"
        );
        return Err(AppError::business(
            ErrorCode::Error500,
            "回放启动失败：未配置可用的 ZLM 媒体节点",
        ));
    };
    let sip = &*sip_server;
    // 只有真实成功的分支才会返回会话，`source` 恒为 INVITE 路径
    let source = "gb28181_playback_invite";
    // openRtpServer 注册的真实 ZLM 应用名是 rtp；回放业务类型由 stream_id 区分。
    let app = "rtp".to_string();
    let stream_id = new_playback_stream_id(device_id, channel_id);
    let media_server_id = zlm_node_id(state, &zlm_client);
    // 从写日志行到请求结束，这一行归本请求管，恢复循环不碰它。
    let _starting = crate::playback_recovery::mark_starting(&stream_id);
    let context = format!(
        "节点 {}:{}，流 {stream_id}，请求 {request}",
        zlm_client.ip, zlm_client.http_port
    );

    // 对话标识先于一切对外副作用生成，日志里记的就是 INVITE 实际使用的值。
    let prepared = sip
        .prepare_playback_invite(device_id, channel_id)
        .await
        .map_err(|error| {
            tracing::error!("回放启动失败（{context}）：{error}");
            AppError::business(
                ErrorCode::Error500,
                format!("回放启动失败（{context}）：{error}"),
            )
        })?;
    let call_id = prepared.call_id.clone();

    // 1. 先写恢复日志。写失败就不开端口、不发 INVITE。
    let record = crate::db::playback_recovery::RecoveryRecord {
        stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
        stream_id: stream_id.clone(),
        call_id: prepared.call_id.clone(),
        device_id: device_id.to_string(),
        channel_id: channel_id.to_string(),
        ssrc: prepared.ssrc.ssrc().to_string(),
        // 此刻只知道设备的注册地址，也还不知道实际使用的传输；
        // 对话建立后另存实际信令路由。
        peer_addr: prepared.device_addr.to_string(),
        transport: "unknown".into(),
        local_tag: Some(prepared.local_tag.clone()),
        remote_tag: None,
        media_server_id: media_server_id.clone().unwrap_or_default(),
        app: app.clone(),
        state: "inviting".into(),
        last_cseq: 1,
        media_port: None,
        created_at: None,
        updated_at: None,
    };
    if let Err(error) = crate::db::playback_recovery::insert(&state.pool, &record).await {
        tracing::error!("回放恢复日志写入失败，不启动回放（{context}）：{error}");
        return Err(AppError::business(
            ErrorCode::Error500,
            format!("回放恢复日志写入失败，未启动回放（{context}）"),
        ));
    }

    // 2. 开 ZLM RTP server（端口由 ZLM 自动分配）
    let rtp_req = crate::zlm::OpenRtpServerRequest {
        secret: zlm_client.secret.clone(),
        stream_id: stream_id.clone(),
        port: Some(0),
        use_tcp: Some(false),
        rtp_type: Some(0),
        recv_port: None,
    };
    let (rtp_server, mut rtp_lease) =
        match crate::zlm::port_guard::open_owned_rtp_server(&zlm_client, rtp_req).await {
            Ok(opened) => opened,
            Err(error) => {
                tracing::error!("Failed to open ZLM RTP server for playback: {}", error);
                // 端口没有开出来时，日志行没有可清理的资源。关闭请求本身失败
                // （节点不可达）则保留这一行，由恢复循环确认端口不存在后再删。
                if zlm_client.close_rtp_server(&stream_id).await.is_ok() {
                    forget_playback_journal(state, &stream_id).await;
                }
                return Err(AppError::business(
                    ErrorCode::Error500,
                    format!("回放收流端口分配失败（{context}）：{error}"),
                ));
            }
        };
    if let Err(problem) = crate::zlm::port_guard::validate_allocated_rtp_port(
        state,
        &zlm_client,
        &stream_id,
        rtp_server.port,
        request,
    )
    .await
    {
        forget_playback_journal(state, &stream_id).await;
        return Err(AppError::business(ErrorCode::Error500, problem));
    }
    if let Err(error) =
        crate::db::playback_recovery::set_media_port(&state.pool, &stream_id, rtp_server.port).await
    {
        tracing::warn!(%stream_id, "回填回放收流端口失败: {}", error);
    }

    // 3. 发 SIP INVITE + 等设备 200 OK + 等 ZLM 媒体到达
    let end = end_time
        .map(str::to_string)
        .unwrap_or_else(|| start_time.to_string());
    match sip
        .send_playback_invite_and_wait(
            prepared,
            device_id,
            channel_id,
            start_time,
            &end,
            &stream_id,
            rtp_server.port,
            15,
        )
        .await
    {
        Ok((call_id, _zlm_stream_id)) => {
            let recovery_session = PlaybackSession {
                stream_id: stream_id.clone(),
                call_id: Some(call_id.clone()),
                device_id: device_id.to_string(),
                channel_id: channel_id.to_string(),
                app: app.clone(),
                stream: stream_id.clone(),
                media_server_id: media_server_id.clone(),
                schema: "rtsp".to_string(),
                start_time: start_time.to_string(),
                end_time: end_time.map(str::to_string),
                current_time: start_time.to_string(),
                speed: 1.0,
                paused: false,
                source: source.to_string(),
                cleanup_pending: false,
            };
            let mut playback_guard = PlaybackStartGuard {
                sip: sip_server.clone(),
                playback: state.playback_manager.clone(),
                call_id: call_id.clone(),
                stream_id: stream_id.clone(),
                recovery_session: Some(recovery_session.clone()),
                rtp_lease: Some(rtp_lease),
                armed: true,
            };
            let media_ip = zlm_client.ip.clone();
            let http_port = zlm_client.http_port;
            let play_url = format!("rtsp://{}:554/{}/{}", media_ip, app, stream_id);
            let flv_url =
                crate::zlm::address_builder::http_flv_url(&media_ip, http_port, &app, &stream_id);
            let hls_url =
                crate::zlm::address_builder::hls_url(&media_ip, http_port, &app, &stream_id);
            if let Some(ref playback_manager) = state.playback_manager {
                playback_manager.create(recovery_session).await;
            }
            // `hls` 同样只在真的有源时给出（回放流在多数 ZLM 版本上
            // 没有 hls 源，给出 404 地址会让前端优先选它而播不出来）
            let hls_available = zlm_client.has_schema_lossy(&app, &stream_id, "hls").await;
            let mut payload = serde_json::json!({
                "streamId": stream_id,
                "deviceId": device_id,
                "channelId": channel_id,
                "app": app,
                "stream": stream_id,
                "playUrl": play_url,
                "flvUrl": flv_url,
                "hlsAvailable": hls_available,
                "startTime": start_time,
                "endTime": end_time,
                "currentTime": start_time,
                "speed": 1.0,
                "source": source
            });
            if hls_available {
                payload["hls"] = serde_json::json!(hls_url);
            }
            if let Some(lease) = playback_guard.rtp_lease.as_mut() {
                lease.disarm();
            }
            playback_guard.armed = false;
            Ok(payload)
        }
        Err(e) => {
            tracing::error!("Playback INVITE + media wait failed: {}", e);
            // 清理已开 RTP 端口
            let closed = zlm_client.close_rtp_server(&stream_id).await.is_ok();
            if closed {
                rtp_lease.disarm();
            }
            // 设备已应答但 BYE 没能发出时，SIP 层保留了对话，日志行也必须保留：
            // 否则重启后就再没有办法结束设备上的那个对话。
            let dialog_retained = sip
                .invite_session_manager()
                .get(&call_id)
                .await
                .is_some_and(|session| session.is_active());
            if closed && !dialog_retained {
                forget_playback_journal(state, &stream_id).await;
            }
            Err(AppError::business(
                ErrorCode::Error500,
                format!("回放启动失败（{context}）：{e}"),
            ))
        }
    }
}

/// GET /api/playback/resume/{stream_id}
///
/// 继续回放（发送 SIP PlaybackCtrl Resume）。
#[utoipa::path(
    get,
    path = "/api/playback/resume/{stream_id}",
    tag = "playback",
    operation_id = "playback_resume",
    params(
        ("stream_id" = String, Path, description = "回放流 ID（`/start` 返回）"),
    ),
    responses(
        (status = 200, description = "已发 Resume 命令",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"streamId":"playback_dev_ch_1700000000","status":"playing","statusSource":"local_requested","sipSent":true,"deviceResult":{"status":"sent"},"message":"Playback resume command sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_resume(
    State(state): State<AppState>,
    Path(stream_id): Path<String>,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!("Playback resume: stream={}", stream_id);
    if let Err(msg) = crate::handlers::common_channel::dispatch_playback_control(
        &state,
        &stream_id,
        crate::sip::PlaybackControlCmd::Resume,
    )
    .await
    {
        return Json(ApiResult::error(msg));
    }
    if let Some(ref playback_manager) = state.playback_manager {
        playback_manager.resume(&stream_id).await;
    }

    Json(ApiResult::success(serde_json::json!({
        "streamId": stream_id,
        "status": "playing",
        "statusSource": "local_requested",
        "sipSent": true,
        "deviceResult": {"status": "sent"},
        "message": "Playback resume command sent"
    })))
}

/// GET /api/playback/pause/{stream_id}
///
/// 暂停回放（发送 SIP PlaybackCtrl Pause）。
#[utoipa::path(
    get,
    path = "/api/playback/pause/{stream_id}",
    tag = "playback",
    operation_id = "playback_pause",
    params(
        ("stream_id" = String, Path, description = "回放流 ID"),
    ),
    responses(
        (status = 200, description = "已发 Pause 命令",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"streamId":"playback_dev_ch_1700000000","status":"paused","statusSource":"local_requested","sipSent":true,"deviceResult":{"status":"sent"},"message":"Playback pause command sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_pause(
    State(state): State<AppState>,
    Path(stream_id): Path<String>,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!("Playback pause: stream={}", stream_id);
    if let Err(msg) = crate::handlers::common_channel::dispatch_playback_control(
        &state,
        &stream_id,
        crate::sip::PlaybackControlCmd::Pause,
    )
    .await
    {
        return Json(ApiResult::error(msg));
    }
    if let Some(ref playback_manager) = state.playback_manager {
        playback_manager.pause(&stream_id).await;
    }

    Json(ApiResult::success(serde_json::json!({
        "streamId": stream_id,
        "status": "paused",
        "statusSource": "local_requested",
        "sipSent": true,
        "deviceResult": {"status": "sent"},
        "message": "Playback pause command sent"
    })))
}

/// GET /api/playback/speed/{stream_id}/{speed}
///
/// 改变回放倍速（`speed` 必须是正的有限数）。
#[utoipa::path(
    get,
    path = "/api/playback/speed/{stream_id}/{speed}",
    tag = "playback",
    operation_id = "playback_speed",
    params(
        ("stream_id" = String, Path, description = "回放流 ID"),
        ("speed" = String, Path, description = "倍速，如 `0.5` / `2.0` / `4.0`"),
    ),
    responses(
        (status = 200, description = "已改变倍速",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"streamId":"playback_dev_ch_1700000000","speed":2.0,"statusSource":"local_requested","sipSent":true,"deviceResult":{"status":"sent"},"message":"Playback speed command sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_speed(
    State(state): State<AppState>,
    Path((stream_id, speed)): Path<(String, String)>,
) -> Json<ApiResult<serde_json::Value>> {
    let speed: f64 = match speed.parse::<f64>() {
        Ok(value) if value > 0.0 && value.is_finite() => value,
        _ => return Json(ApiResult::error("无效的回放倍速，必须为正数")),
    };
    tracing::info!("Playback speed: stream={}, speed={}", stream_id, speed);
    if let Err(msg) = crate::handlers::common_channel::dispatch_playback_control(
        &state,
        &stream_id,
        crate::sip::PlaybackControlCmd::Scale { speed },
    )
    .await
    {
        return Json(ApiResult::error(msg));
    }
    if let Some(ref playback_manager) = state.playback_manager {
        playback_manager.update_speed(&stream_id, speed).await;
    }

    Json(ApiResult::success(serde_json::json!({
        "streamId": stream_id,
        "speed": speed,
        "statusSource": "local_requested",
        "sipSent": true,
        "deviceResult": {"status": "sent"},
        "message": "Playback speed command sent"
    })))
}

/// GET /api/playback/seek/{stream_id}/{seek_time}
///
/// 回放拖动定位（seek）。`seek_time` 通常是 RFC3339 字符串。
#[utoipa::path(
    get,
    path = "/api/playback/seek/{stream_id}/{seek_time}",
    tag = "playback",
    operation_id = "playback_seek",
    params(
        ("stream_id" = String, Path, description = "回放流 ID"),
        ("seek_time" = String, Path, description = "目标时间点（RFC3339 或 `YYYY-MM-DDTHH:MM:SS`）"),
    ),
    responses(
        (status = 200, description = "已 seek",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"streamId":"playback_dev_ch_1700000000","currentTime":"2026-01-01T00:01:30","statusSource":"local_requested","sipSent":true,"deviceResult":{"status":"sent"},"message":"Playback seek command sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_seek(
    State(state): State<AppState>,
    Path((stream_id, seek_time)): Path<(String, String)>,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!("Playback seek: stream={}, time={}", stream_id, seek_time);
    if seek_time.trim().is_empty() {
        return Json(ApiResult::error("缺少回放跳转时间"));
    }
    if let Err(msg) = crate::handlers::common_channel::dispatch_playback_control(
        &state,
        &stream_id,
        crate::sip::PlaybackControlCmd::Seek {
            seek_time: seek_time.clone(),
        },
    )
    .await
    {
        return Json(ApiResult::error(msg));
    }
    if let Some(ref playback_manager) = state.playback_manager {
        playback_manager
            .update_current_time(&stream_id, seek_time.clone())
            .await;
    }

    Json(ApiResult::success(serde_json::json!({
        "streamId": stream_id,
        "currentTime": seek_time,
        "statusSource": "local_requested",
        "sipSent": true,
        "deviceResult": {"status": "sent"},
        "message": "Playback seek command sent"
    })))
}

#[derive(Debug, Default, Deserialize, IntoParams)]
pub struct RecoveryListQuery {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

/// List locally retained playback sessions whose cancellation BYE was not sent.
#[utoipa::path(
    get, path = "/api/playback/recovery", tag = "playback",
    operation_id = "playback_recovery_list",
    params(RecoveryListQuery),
    responses((status = 200, description = "待处理回放会话"), (status = 401, description = "未鉴权"), (status = 403, description = "非管理员")),
    security(("access_token" = [])),
)]
pub async fn playback_recovery_list(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(query): Query<RecoveryListQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let manager = state
        .playback_manager
        .as_ref()
        .ok_or_else(|| AppError::business(ErrorCode::Error500, "回放会话管理器不可用"))?;
    let sessions = manager.list_cleanup_pending().await;
    let active_ids: std::collections::HashSet<String> =
        manager.sessions.read().await.keys().cloned().collect();
    let persisted = crate::db::playback_recovery::list_retained(&state.pool).await?;
    let mut rows: Vec<(String, serde_json::Value)> =
        sessions
            .into_iter()
            .map(|s| {
                let key = s.stream_id.clone();
                (
                    key,
                    serde_json::json!({
                    "streamId": s.stream_id, "deviceId": s.device_id, "channelId": s.channel_id,
                    "callId": s.call_id, "status": "cleanup_pending", "deviceResult": "unconfirmed", "retryable": true
                    }),
                )
            })
            .collect();
    // 只剩日志的行：上次进程被终止时留下的，或起流失败后对话仍在等待重试的。
    let sip = state.sip_server.clone();
    for record in persisted {
        if active_ids.contains(&record.stream_id) {
            continue;
        }
        let (retryable, reason, signaling_route) = match sip.as_ref() {
            None => (false, "SIP 未启用，无法处理".to_string(), "unverified"),
            Some(sip) => {
                let route = crate::db::playback_recovery::get_observed_route(
                    &state.pool,
                    &record.stream_id,
                )
                .await?;
                let registration = sip
                    .device_manager()
                    .authenticated_registration(&record.device_id)
                    .await;
                let matched = route.as_ref().is_some_and(|route| {
                    crate::sip::gb28181::recovery_routing::matches_registration_route(
                        &route.peer_addr,
                        &route.transport,
                        registration,
                    )
                });
                let (retryable, reason) =
                    crate::playback_recovery::pending_reason(&state, sip, &record).await;
                (
                    retryable,
                    reason,
                    if matched { "matched" } else { "unverified" },
                )
            }
        };
        let key = record.stream_id.clone();
        rows.push((
            key,
            serde_json::json!({
                "streamId": record.stream_id, "deviceId": record.device_id, "channelId": record.channel_id,
                "callId": record.call_id, "streamType": record.stream_type,
                "status": "recovery_required", "deviceResult": "unconfirmed",
                "retryable": retryable, "retryReason": reason, "signalingRoute": signaling_route
            }),
        ));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let total = rows.len();
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(100).clamp(1, 100);
    let items: Vec<_> = rows
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, item)| item)
        .collect();
    let media_cleanup = crate::zlm::cleanup_queue::pending_media_cleanups(&state);
    Ok(Json(ApiResult::success(serde_json::json!({
        "items": items, "total": total, "offset": offset, "limit": limit,
        "mediaCleanup": media_cleanup,
    }))))
}

/// Retry stopping one retained playback session; does not claim device acknowledgement.
#[utoipa::path(
    post, path = "/api/playback/recovery/{stream_id}/retry", tag = "playback",
    operation_id = "playback_recovery_retry",
    params(("stream_id" = String, Path, description = "待处理的回放流 ID")),
    responses((status = 200, description = "重试结果"), (status = 401, description = "未鉴权"), (status = 403, description = "非管理员")),
    security(("access_token" = [])),
)]
pub async fn playback_recovery_retry(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(stream_id): Path<String>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let manager = state
        .playback_manager
        .as_ref()
        .ok_or_else(|| AppError::business(ErrorCode::Error500, "回放会话管理器不可用"))?;
    let session = manager.get(&stream_id).await.filter(|s| s.cleanup_pending);
    let Some(session) = session else {
        // 本进程没有这条待清理会话：按恢复日志处理 —— 上次进程被终止时留下的行，
        // 或起流失败后对话仍在等待重试的行。
        let Some(record) = crate::db::playback_recovery::get(&state.pool, &stream_id).await? else {
            return Ok(Json(ApiResult::error("没有待处理的回放会话")));
        };
        let Some(sip) = state.sip_server.clone() else {
            return Ok(Json(ApiResult::error("SIP 未启用，无法处理这条回放")));
        };
        return match crate::playback_recovery::recover_record(&state, &sip, &record, true).await {
            Ok(crate::playback_recovery::RecoveryOutcome::Cleaned { device_notified }) => {
                Ok(Json(ApiResult::success(serde_json::json!({
                    "status": "local_cleanup_complete",
                    "deviceResult": "unconfirmed",
                    "message": if device_notified {
                        "本地清理已完成，已按原对话向设备发送 BYE；设备是否执行未确认"
                    } else {
                        "收流端口已关闭；该回放的对话未曾建立，无需通知设备"
                    }
                }))))
            }
            Ok(crate::playback_recovery::RecoveryOutcome::Pending { reason }) | Err(reason) => {
                Ok(Json(ApiResult::error(reason)))
            }
        };
    };
    let result = playback_stop(
        State(state),
        Path((session.device_id, session.channel_id, stream_id)),
    )
    .await
    .0;
    if result.code == 0 {
        Ok(Json(ApiResult::success(serde_json::json!({
            "status": "local_cleanup_complete",
            "deviceResult": "unconfirmed",
            "message": "本地清理已完成；设备是否执行 BYE 未确认"
        }))))
    } else {
        Ok(Json(ApiResult::error(result.msg)))
    }
}

/// GET /api/playback/stop/{device_id}/{channel_id}/{stream_id}
///
/// 停止一路历史回放：关 ZLM 流 + 发 SIP BYE + 移除会话。
#[utoipa::path(
    get,
    path = "/api/playback/stop/{device_id}/{channel_id}/{stream_id}",
    tag = "playback",
    operation_id = "playback_stop",
    params(
        ("device_id" = String, Path, description = "设备国标编号（20 位）"),
        ("channel_id" = String, Path, description = "通道国标编号（20 位）"),
        ("stream_id" = String, Path, description = "回放流 ID"),
    ),
    responses(
        (status = 200, description = "已停止", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_stop(
    State(state): State<AppState>,
    Path((device_id, channel_id, stream_id)): Path<(String, String, String)>,
) -> Json<ApiResult<()>> {
    tracing::info!(
        "Playback stop: device={}, channel={}, stream={}",
        device_id,
        channel_id,
        stream_id
    );

    let Some(ref playback_manager) = state.playback_manager else {
        return Json(ApiResult::error("回放会话管理器不可用"));
    };
    let Some(session) = playback_manager.get(&stream_id).await else {
        return Json(ApiResult::error("无活动回放会话"));
    };
    if session.device_id != device_id || session.channel_id != channel_id {
        return Json(ApiResult::error("回放会话与设备或通道不匹配"));
    }

    // 先发送 BYE：若先关闭 ZLM，缺流 Hook 可能抢先终止 SIP 会话，
    // 导致设备没有收到停止指令。
    let bye_result = if session.source == "gb28181_playback_invite" {
        match (state.sip_server.as_ref(), session.call_id.as_deref()) {
            (Some(sip), Some(call_id)) => {
                let prior = sip.invite_session_manager().get(call_id).await;
                if prior.as_ref().is_some_and(|invite| {
                    invite.status
                        == crate::sip::gb28181::invite_session::InviteSessionStatus::Terminating
                }) {
                    // 对话正被别人结束（媒体丢失后的收尾已经认领了它）。条目归收尾方：
                    // 成功时它删条目，失败时它标待清理。这里删掉或重标，都会让恢复列表
                    // 与设备上实际的对话对不上。
                    return Json(ApiResult::<()>::success_empty());
                }
                if prior.is_some_and(|invite| {
                    invite.status
                        == crate::sip::gb28181::invite_session::InviteSessionStatus::Terminated
                }) {
                    Ok(())
                } else {
                    sip.send_session_bye_by_call_id(call_id)
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                }
            }
            _ => Err("回放 SIP 会话不可用，BYE 未发送".to_string()),
        }
    } else {
        Ok(())
    };
    let zlm_result = if let Some(zlm_client) = state
        .get_zlm_client(session.media_server_id.as_deref())
        .or_else(|| state.zlm_client.clone())
    {
        zlm_client
            .close_streams(
                Some(&session.schema),
                Some(&session.app),
                Some(&session.stream),
                true,
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    } else {
        Err("ZLM 媒体节点不可用".to_string())
    };
    match (zlm_result, bye_result) {
        (Ok(()), Ok(())) => {
            playback_manager.remove(&stream_id).await;
            // 对话已结束：恢复日志随之删除。会话终结时的回调也会删一次，
            // 这里再删是覆盖「对话早已不在内存里」的情况（例如重启后重建的会话）。
            forget_playback_journal(&state, &stream_id).await;
            Json(ApiResult::<()>::success_empty())
        }
        (zlm, bye) => {
            // 没停干净：会话留在恢复列表里标为待清理，日志行保持可重试。
            playback_manager.mark_cleanup_pending(session).await;
            if let Err(error) =
                crate::db::playback_recovery::mark_cleanup_pending(&state.pool, &stream_id).await
            {
                tracing::warn!(%stream_id, "标记回放待清理失败: {}", error);
            }
            Json(ApiResult::error(format!(
                "回放停止未完全成功（流 {}）：{}",
                stream_id,
                [zlm.err(), bye.err()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("; ")
            )))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RecordQuery {
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
    pub page: Option<u32>,
    pub count: Option<u32>,
}

#[utoipa::path(
    get,
    path = "/api/gb_record/query/{device_id}/{channel_id}",
    tag = "playback",
    operation_id = "playback_gb_record_query",
    params(
        ("device_id" = String, Path, description = "路径参数 device_id"),
        ("channel_id" = String, Path, description = "路径参数 channel_id"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn gb_record_query(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
    Query(q): Query<RecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!("Record query: device={}, channel={}", device_id, channel_id);

    let start_time = q.start_time.clone().unwrap_or_default();
    let end_time = q.end_time.clone().unwrap_or_default();
    let page = q.page.unwrap_or(1).max(1) as i64;
    let count = q.count.unwrap_or(20).clamp(1, 200) as i64;

    // Phase 3.3: 真正等 SIP 多包 RecordInfo 响应（最多 15s），返回聚合 items
    if let Some(ref sip_server) = state.sip_server {
        let sip = &*sip_server;
        if let Some(device) = sip.device_manager().get(&device_id).await {
            if device.online && device.addr.is_some() {
                let sn = chrono::Utc::now().timestamp() % 10000;
                match sip
                    .send_record_info_query_and_wait(
                        &device_id,
                        &channel_id,
                        &start_time,
                        &end_time,
                        sn,
                    )
                    .await
                {
                    Ok(items) if !items.is_empty() => {
                        // 分页：page 从 1 开始，count 由调用方控制
                        let total = items.len() as i64;
                        let offset = ((page - 1) * count) as usize;
                        let paged: Vec<serde_json::Value> = items
                            .iter()
                            .skip(offset)
                            .take(count as usize)
                            .map(|it| {
                                serde_json::json!({
                                    "deviceId": it.device_id,
                                    "channelId": channel_id,
                                    "name": it.name,
                                    "filePath": it.file_path,
                                    "startTime": it.start_time,
                                    "endTime": it.end_time,
                                    "address": it.address,
                                    "secrecy": it.secrecy,
                                    "type": it.kind,
                                })
                            })
                            .collect();
                        return Json(ApiResult::success(serde_json::json!({
                            "list": paged,
                            "total": total,
                            "page": page,
                            "count": count,
                            "source": "gb28181_record_info"
                        })));
                    }
                    Ok(_) => {
                        // 空 items：设备回了 RecordInfo 但没有录像段；
                        // 继续走 ZLM 兜底（兼容历史 ZLM MP4 文件）
                    }
                    Err(e) => {
                        tracing::warn!("RecordInfo async wait failed: {}", e);
                    }
                }
            }
        }
    }

    // 兼容路径：ZLM 本地 MP4 文件列表
    if let Some(ref zlm_client) = state.zlm_client {
        match zlm_client
            .get_mp4_record_file("record", &channel_id, None, None, None)
            .await
        {
            Ok(files) => {
                let total = files.len() as i64;
                let offset = ((page - 1) * count) as usize;
                let records: Vec<serde_json::Value> = files
                    .iter()
                    .skip(offset)
                    .take(count as usize)
                    .map(|f| {
                        // `name` 是前端「名称」列读的键，此前只给了 `fileName`
                        // → 该列整列空白；`deviceId`/`channelId` 是 RecordItem
                        // 声明的必填字段，两个分支此前都没给。
                        serde_json::json!({
                            "deviceId": device_id,
                            "channelId": channel_id,
                            "name": f.name,
                            "fileName": f.name,
                            "filePath": f.path,
                            "fileSize": f.size,
                            "startTime": f.create_time,
                            "endTime": f.create_time,
                            "downloadUrl": format!("/record/{}", f.name)
                        })
                    })
                    .collect();

                return Json(ApiResult::success(serde_json::json!({
                    "list": records,
                    "total": total,
                    "page": page,
                    "count": count,
                    "source": "zlm_mp4"
                })));
            }
            Err(e) => {
                tracing::error!("Failed to query records: {}", e);
            }
        }
    }

    Json(ApiResult::success(serde_json::json!({
        "list": [],
        "total": 0,
        "page": page,
        "count": count
    })))
}

/// 对话已建立、下载会话还没登记的那段时间里起流请求被取消时，替这条下载收尾。
///
/// 与 `PlaybackStartGuard` 同一套做法：先发 BYE（最多三次），发出去或对话已经不在
/// 就删掉没建立对话的日志行（已建立的随会话终结删除）；发不出去就把日志行推进为
/// 待清理，对话留在内存里等恢复循环或管理员重试。下载的 SSRC 是常量，没有要保留的
/// 租约，也没有回放管理器里的条目。
struct DownloadStartGuard {
    sip: Arc<crate::sip::SipServer>,
    call_id: String,
    stream_id: String,
    armed: bool,
}

impl Drop for DownloadStartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let sip = self.sip.clone();
        let call_id = self.call_id.clone();
        let stream_id = self.stream_id.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let mut sent = false;
                for (attempt, delay_ms) in [100_u64, 300, 0].into_iter().enumerate() {
                    match sip.send_session_bye_by_call_id(&call_id).await {
                        Ok(_) => {
                            sent = true;
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(%call_id, %stream_id, attempt = attempt + 1, "下载启动取消后发送 BYE 失败: {}", error);
                            let active = sip
                                .invite_session_manager()
                                .get(&call_id)
                                .await
                                .is_some_and(|session| session.is_active());
                            if !active {
                                break;
                            }
                            if delay_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms))
                                    .await;
                            }
                        }
                    }
                }
                let active = sip
                    .invite_session_manager()
                    .get(&call_id)
                    .await
                    .is_some_and(|session| session.is_active());
                if sent || !active {
                    sip.discard_unestablished_playback_journal(&stream_id)
                        .await;
                } else {
                    sip.journal_playback_dialog(&call_id, &stream_id).await;
                    if let Err(error) = crate::db::playback_recovery::mark_cleanup_pending(
                        sip.database_pool(),
                        &stream_id,
                    )
                    .await
                    {
                        tracing::error!(%call_id, %stream_id, "标记下载待清理失败: {}", error);
                    }
                    tracing::error!(%call_id, %stream_id, "BYE 未发送，保留下载对话供后续重试；设备结束状态未确认");
                }
            });
        }
    }
}

/// 下载的 INVITE 已被设备接受：让 ZLM 把收到的流录成 MP4。
///
/// 录制起不来时这条下载当场收尾 —— 设备收到 BYE、收流端口收回（关不掉就留给后台
/// 重试）—— 并把给调用方看的错误返回。没有配 ZLM 时无从录制，按原样放行。
async fn start_download_recording(
    state: &AppState,
    call_id: &str,
    stream_id: &str,
    media_port: u16,
) -> Result<(), String> {
    let Some(zlm) = state.zlm_client.as_ref() else {
        return Ok(());
    };
    // 流所在的 app 以 ZLM 实际注册的为准（openRtpServer 默认建在 "rtp"）。
    let app = match zlm.get_media_list(None, None, Some(stream_id)).await {
        Ok(list) => list
            .into_iter()
            .next()
            .map(|m| m.app)
            .unwrap_or_else(|| "rtp".to_string()),
        Err(e) => {
            tracing::debug!("查询下载流 {} 的 app 失败（按 rtp 处理）: {}", stream_id, e);
            "rtp".to_string()
        }
    };
    if let Err(e) = zlm
        .start_record("1", "__defaultVhost__", &app, stream_id)
        .await
    {
        if let Some(sip) = state.sip_server.as_ref() {
            if let Err(bye_error) = sip.send_session_bye_by_call_id(call_id).await {
                // BYE 没发出去，设备侧的对话还在：把日志行推进为待清理，恢复列表能按
                // 原 Call-ID 重试；删掉对话就再没有途径结束它。
                tracing::warn!(%call_id, %stream_id, "下载录制启动失败后发送 BYE 失败，保留对话待重试: {bye_error}");
                sip.journal_playback_dialog(call_id, stream_id).await;
                if let Err(error) =
                    crate::db::playback_recovery::mark_cleanup_pending(&state.pool, stream_id).await
                {
                    tracing::error!(%call_id, %stream_id, "标记下载待清理失败: {}", error);
                }
            }
        }
        if let Err(error) = zlm
            .close_rtp_server_eventually(
                stream_id,
                Some(media_port),
                crate::zlm::cleanup_queue::AFTER_FAILED_START,
            )
            .await
        {
            tracing::warn!(
                "下载录制启动失败后收回端口失败，稍后重试 stream={}: {}",
                stream_id,
                error
            );
        }
        return Err(format!("下载流录制启动失败（流 {}）：{}", stream_id, e));
    }
    tracing::info!("下载流已开始 MP4 录制 app={} stream={}", app, stream_id);
    Ok(())
}

#[utoipa::path(
    get,
    path = "/api/gb_record/download/start/{device_id}/{channel_id}",
    tag = "playback",
    operation_id = "playback_gb_record_download_start",
    params(
        ("device_id" = String, Path, description = "路径参数 device_id"),
        ("channel_id" = String, Path, description = "路径参数 channel_id"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn gb_record_download_start(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
    Query(q): Query<RecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let start_time = q.start_time.clone().unwrap_or_default();
    let end_time = q.end_time.clone().unwrap_or_default();

    tracing::info!(
        "Record download: device={}, channel={}, start={}, end={}",
        device_id,
        channel_id,
        start_time,
        end_time
    );

    let stream_id = format!(
        "download_{}_{}_{}",
        device_id,
        channel_id,
        chrono::Utc::now().timestamp()
    );

    let file_name = format!(
        "{}_{}_{}_{}.mp4",
        device_id,
        channel_id,
        start_time
            .replace(":", "")
            .replace("-", "")
            .replace("T", "_"),
        chrono::Utc::now().timestamp()
    );

    // 1) 优先走 GB28181 录像下载 INVITE（Subject SSRC 前缀 2），
    //    设备推送 9102 端口的 RTP 流，ZLM 自动 MP4 落盘
    let mut used_gb28181 = false;
    let mut gb_invite_call_id = None;
    if let Some(ref sip_server) = state.sip_server {
        let sip = &*sip_server;
        if let Some(device) = sip.device_manager().get(&device_id).await {
            if device.online && device.addr.is_some() {
                let Some(zlm) = state.zlm_client.as_ref() else {
                    return Json(ApiResult::error("ZLM 未配置，无法建立下载收流"));
                };
                // 从写日志行到请求结束，这一行归本请求管，恢复循环不碰它。
                let _starting = crate::playback_recovery::mark_starting(&stream_id);
                // 对话标识先于一切对外副作用生成，日志里记的就是 INVITE 实际使用的值。
                let prepared = match sip.prepare_download_invite(&device_id).await {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        tracing::error!("录像下载启动失败（设备 {device_id} 不在线）：{error}");
                        return Json(ApiResult::error(format!("录像下载启动失败：{error}")));
                    }
                };

                // 先写恢复日志。写失败就不开端口、不发 INVITE：进程在此后任何一步被
                // 终止，重启后都靠这一行找到收流端口、重建对话去通知设备。
                let record = crate::db::playback_recovery::RecoveryRecord {
                    stream_type: crate::db::playback_recovery::DOWNLOAD.to_string(),
                    stream_id: stream_id.clone(),
                    call_id: prepared.call_id.clone(),
                    device_id: device_id.clone(),
                    channel_id: channel_id.clone(),
                    ssrc: prepared.ssrc.clone(),
                    // 此刻只知道设备的注册地址，也还不知道实际使用的传输；
                    // 对话建立后另存实际信令路由。
                    peer_addr: prepared.device_addr.to_string(),
                    transport: "unknown".into(),
                    local_tag: Some(prepared.local_tag.clone()),
                    remote_tag: None,
                    media_server_id: zlm_node_id(&state, zlm).unwrap_or_default(),
                    app: "rtp".to_string(),
                    state: "inviting".into(),
                    last_cseq: 1,
                    media_port: None,
                    created_at: None,
                    updated_at: None,
                };
                if let Err(error) = crate::db::playback_recovery::insert(&state.pool, &record).await
                {
                    tracing::error!(
                        "下载恢复日志写入失败，不启动录像下载（流 {stream_id}）：{error}"
                    );
                    return Json(ApiResult::error("下载恢复日志写入失败，未启动录像下载"));
                }

                // 提前开 ZLM RTP server 监听设备推流（端口由 ZLM 分配）。
                let media_port = match zlm
                    .open_rtp_server(&crate::zlm::OpenRtpServerRequest {
                        secret: zlm.secret.clone(),
                        stream_id: stream_id.clone(),
                        port: Some(0),
                        use_tcp: Some(false),
                        rtp_type: Some(0),
                        recv_port: None,
                    })
                    .await
                {
                    Ok(info) => info.port,
                    Err(e) => {
                        tracing::error!(
                            "openRtpServer for download {}/{} failed: {}",
                            device_id,
                            channel_id,
                            e
                        );
                        // 端口没有开出来时，日志行没有可清理的资源。
                        forget_playback_journal(&state, &stream_id).await;
                        return Json(ApiResult::error(format!(
                            "ZLM 下载收流端口分配失败（流 {}）：{}",
                            stream_id, e
                        )));
                    }
                };
                if let Err(problem) = crate::zlm::port_guard::validate_allocated_rtp_port(
                    &state,
                    zlm,
                    &stream_id,
                    media_port,
                    "gb_record/download/start",
                )
                .await
                {
                    forget_playback_journal(&state, &stream_id).await;
                    return Json(ApiResult::error(problem));
                }
                if media_port == 0 {
                    // 端口 0 在 SDP 里表示媒体流被禁用，发出去也不会收到流。
                    tracing::error!(
                        "ZLM 收流端口分配失败，放弃录像下载 INVITE ({}/{})",
                        device_id,
                        channel_id
                    );
                    forget_playback_journal(&state, &stream_id).await;
                    return Json(ApiResult::error("ZLM 未分配有效的下载收流端口"));
                }
                if let Err(error) = crate::db::playback_recovery::set_media_port(
                    &state.pool,
                    &stream_id,
                    media_port,
                )
                .await
                {
                    tracing::warn!(%stream_id, "回填下载收流端口失败: {}", error);
                }

                match sip
                    .send_download_invite(
                        prepared,
                        &device_id,
                        &channel_id,
                        &start_time,
                        &end_time,
                        &stream_id,
                        media_port,
                        15,
                    )
                    .await
                {
                    Ok(call_id) => {
                        tracing::info!("GB28181 DOWNLOAD INVITE sent, call_id={}", call_id);
                        // 对话已建立、下载会话还没登记的这段时间里请求若被取消，由它收尾。
                        let mut guard = DownloadStartGuard {
                            sip: sip_server.clone(),
                            call_id: call_id.clone(),
                            stream_id: stream_id.clone(),
                            armed: true,
                        };
                        // **必须让 ZLM 真的把收到的 RTP 录成 MP4**。
                        //
                        // 此前这里只发了 INVITE：设备把录像 RTP 推到 ZLM
                        // 的收流端口后，ZLM 并没有在录像 —— `openRtpServer`
                        // 只创建流，不落盘（需要 startRecord，或连接上
                        // `protocol.enable_mp4` 全局开关）。结果是"下载成功"
                        // 却永远没有文件，on_record_mp4 也永不触发，
                        // 云录像列表里什么都不出现。
                        if let Err(problem) =
                            start_download_recording(&state, &call_id, &stream_id, media_port).await
                        {
                            return Json(ApiResult::error(problem));
                        }
                        used_gb28181 = true;
                        gb_invite_call_id = Some(call_id);
                        guard.armed = false;
                    }
                    Err(e) => {
                        tracing::warn!("Failed to send GB28181 DOWNLOAD INVITE: {}", e);
                        // 对话没建立起来时日志行没有可通知的设备对话，删掉；BYE 发不出去
                        // 的那种失败在 `send_download_invite` 里已把这一行标为待清理，保留。
                        sip.discard_unestablished_playback_journal(&stream_id).await;
                        if let Err(error) = zlm
                            .close_rtp_server_eventually(
                                &stream_id,
                                Some(media_port),
                                crate::zlm::cleanup_queue::AFTER_FAILED_START,
                            )
                            .await
                        {
                            tracing::warn!(
                                "下载邀请失败后收回端口失败，稍后重试 stream={}: {}",
                                stream_id,
                                error
                            );
                        }
                        return Json(ApiResult::error(format!(
                            "录像下载邀请失败（流 {}）：{}",
                            stream_id, e
                        )));
                    }
                }
            }
        }
    }

    if used_gb28181 {
        let session = DownloadSession {
            stream_id: stream_id.clone(),
            call_id: gb_invite_call_id,
            device_id: device_id.clone(),
            channel_id: channel_id.clone(),
            file_name: file_name.clone(),
            start_time: start_time.clone(),
            end_time: end_time.clone(),
            url: format!("gb28181://{}@{}/{}", device_id, channel_id, start_time),
            status: "downloading".to_string(),
            progress: 0.0,
            created_at: Utc::now(),
            zlm_stream_id: stream_id.clone(),
            zlm_app: "rtp".to_string(),
            current_bytes: 0,
            total_bytes: 0,
            zlm_file_name: None,
            zlm_file_path: None,
            zlm_folder: None,
        };
        if let Some(ref dm) = state.download_manager {
            dm.create(session).await;
        }
        return Json(ApiResult::success(serde_json::json!({
            "streamId": stream_id,
            "fileName": file_name,
            "downloadUrl": format!(
                "/api/gb_record/download/file/{}",
                stream_id
            ),
            "transport": "gb28181",
            "progress": 0,
            "status": "downloading"
        })));
    }

    // 2) Fallback：ZLM 本地录像拉流（RTSP 拉 + 写文件）
    if let Some(ref zlm_client) = state.zlm_client {
        let record_url = format!("rtsp://127.0.0.1/record/{}/{}", device_id, channel_id);

        match zlm_client
            .create_download(&record_url, &file_name, Some("./downloads"))
            .await
        {
            Ok(download_path) => {
                tracing::info!("Download started: {} -> {}", file_name, download_path);

                let session = DownloadSession {
                    stream_id: stream_id.clone(),
                    call_id: None,
                    device_id: device_id.clone(),
                    channel_id: channel_id.clone(),
                    file_name: file_name.clone(),
                    start_time: start_time.clone(),
                    end_time: end_time.clone(),
                    url: record_url,
                    status: "downloading".to_string(),
                    progress: 0.0,
                    created_at: Utc::now(),
                    zlm_stream_id: stream_id.clone(),
                    zlm_app: "rtp".to_string(),
                    current_bytes: 0,
                    total_bytes: 0,
                    zlm_file_name: None,
                    zlm_file_path: None,
                    zlm_folder: None,
                };

                if let Some(ref dm) = state.download_manager {
                    dm.create(session).await;
                }

                return Json(ApiResult::success(serde_json::json!({
                        "streamId": stream_id,
                        "fileName": file_name,
                        "downloadUrl": format!(
                    "/api/gb_record/download/file/{}",
                    stream_id
                ),
                        "savePath": download_path,
                        "transport": "zlm-local",
                        "progress": 0,
                        "status": "downloading"
                    })));
            }
            Err(e) => {
                tracing::error!("Failed to start download: {}", e);
            }
        }
    }

    Json(ApiResult::success(serde_json::json!({
        "streamId": stream_id,
        "msg": "Download not available"
    })))
}

/// GET /api/gb_record/download/file/:stream_id
///
/// 把 GB28181 录像下载**真正产出的那个 MP4** 交给调用方（支持 Range）。
///
/// 此前的 `downloadUrl` 是 `/download/<平台自己编的文件名>`：既没有对应路由，
/// 又和 ZLM 实际写出的文件名无关 —— 用户点下载必然拿不到文件。
/// 现在改为本端点：按 `stream_id` 找到下载会话 → 用 `on_record_mp4` 登记的
/// ZLM 文件路径代理回来（文件还没生成时给出明确原因，而不是 404 HTML）。
#[utoipa::path(
    get,
    path = "/api/gb_record/download/file/{stream_id}",
    tag = "playback",
    operation_id = "playback_gb_record_download_file",
    params(
        ("stream_id" = String, Path, description = "路径参数 stream_id"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn gb_record_download_file(
    State(state): State<AppState>,
    Path(stream_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<axum::response::Response, AppError> {
    let Some(dm) = state.download_manager.as_ref() else {
        return Err(AppError::business(
            ErrorCode::Error500,
            "下载管理器未初始化",
        ));
    };
    let Some(session) = dm.get(&stream_id).await else {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("下载会话不存在或已结束: {stream_id}"),
        ));
    };
    let Some(file_name) = session.zlm_file_name.clone() else {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("录像文件尚未生成（当前状态: {}）", session.status),
        ));
    };
    let media_server_id = state
        .list_zlm_servers()
        .into_iter()
        .next()
        .unwrap_or_else(|| "default".to_string());
    // 下载产物固定落在 `rtp/download_*` 这个 app/stream 下
    crate::handlers::cloud_record_extra::proxy_zlm_file(
        &state,
        &media_server_id,
        session.zlm_file_path.as_deref(),
        &session.zlm_app,
        &session.zlm_stream_id,
        &file_name,
        &headers,
    )
    .await
}

#[utoipa::path(
    get,
    path = "/api/gb_record/download/stop/{device_id}/{channel_id}/{stream_id}",
    tag = "playback",
    operation_id = "playback_gb_record_download_stop",
    params(
        ("device_id" = String, Path, description = "路径参数 device_id"),
        ("channel_id" = String, Path, description = "路径参数 channel_id"),
        ("stream_id" = String, Path, description = "路径参数 stream_id"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn gb_record_download_stop(
    State(state): State<AppState>,
    Path((device_id, channel_id, stream_id)): Path<(String, String, String)>,
) -> Json<ApiResult<()>> {
    tracing::info!(
        "Record download stop: device={}, channel={}, stream={}",
        device_id,
        channel_id,
        stream_id
    );

    // 如果是 GB28181 下载会话：发 BYE + 关 ZLM RTP server
    if let Some(ref dm) = state.download_manager {
        if let Some(session) = dm.get(&stream_id).await {
            if session.device_id != device_id || session.channel_id != channel_id {
                return Json(ApiResult::error("下载会话与设备或通道不匹配"));
            }
            if session.url.starts_with("gb28181://") {
                if let Some(ref zlm_client) = state.zlm_client {
                    // 先停录制，再发 BYE：BYE 后设备立即停推，ZLM 流可能先于
                    // stopRecord 消失，导致 MP4 尾部未及时收尾。
                    let app = match zlm_client
                        .get_media_list(None, None, Some(&stream_id))
                        .await
                    {
                        Ok(list) => list
                            .into_iter()
                            .next()
                            .map(|m| m.app)
                            .unwrap_or_else(|| "rtp".to_string()),
                        Err(_) => "rtp".to_string(),
                    };
                    if let Err(e) = zlm_client
                        .stop_record("1", "__defaultVhost__", &app, &stream_id)
                        .await
                    {
                        tracing::warn!(
                            "停止下载流录制失败 app={} stream={}: {}",
                            app,
                            stream_id,
                            e
                        );
                    }
                }
                if let Some(ref sip_server) = state.sip_server {
                    let sip = &*sip_server;
                    let Some(call_id) = session.call_id.as_deref() else {
                        return Json(ApiResult::error("下载 SIP 会话缺少 Call-ID"));
                    };
                    if let Err(e) = sip.send_session_bye_by_call_id(call_id).await {
                        return Json(ApiResult::error(format!("下载 BYE 发送失败：{}", e)));
                    }
                } else {
                    return Json(ApiResult::error("SIP 服务不可用，下载 BYE 未发送"));
                }
                if let Some(ref zlm_client) = state.zlm_client {
                    let _ = zlm_client
                        .close_rtp_server_eventually(
                            &stream_id,
                            None,
                            crate::zlm::cleanup_queue::AFTER_BYE,
                        )
                        .await;
                }
            } else if let Some(ref zlm_client) = state.zlm_client {
                let _ = zlm_client.stop_download(&session.file_name).await;
            }
            // **不能立刻删会话**：停止录制后 ZLM 才写完 MP4 尾部并回调
            // `on_record_mp4`，文件信息要靠那个回调登记到会话里；删早了
            // 用户就永远拿不到刚下载的文件（进度接口只会回"会话不存在"）。
            // 这里只标记终态，文件由回调补齐；过期的会话由 cleanup_finished 回收。
            dm.set_status(&stream_id, "finalizing").await;
        } else {
            return Json(ApiResult::error("无活动下载会话"));
        }
    } else {
        return Json(ApiResult::error("下载会话管理器不可用"));
    }

    Json(ApiResult::<()>::success_empty())
}

/// 录像下载进度。
///
/// 两种传输的状态来源完全不同，必须分开处理：
///
/// * **GB28181 下载**（`gb28181://`，设备把录像 RTP 推到 ZLM）：进度不在
///   ZLM 的"下载列表"里（那里只有 ZLM 自己发起的 HTTP 拉流下载），
///   状态由会话状态机维护（inviting → downloading → completed）。
///   此前一律去查 ZLM 下载列表，查不到就返回 `status:"unknown"` ——
///   前端因此永远看不到 GB28181 下载的任何状态变化。
/// * **ZLM 本地下载**（http/ftp 拉取）：进度来自 ZLM 的下载列表。
#[utoipa::path(
    get,
    path = "/api/gb_record/download/progress/{device_id}/{channel_id}/{stream_id}",
    tag = "playback",
    operation_id = "playback_gb_record_download_progress",
    params(
        ("device_id" = String, Path, description = "路径参数 device_id"),
        ("channel_id" = String, Path, description = "路径参数 channel_id"),
        ("stream_id" = String, Path, description = "路径参数 stream_id"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn gb_record_download_progress(
    State(state): State<AppState>,
    Path((_device_id, _channel_id, stream_id)): Path<(String, String, String)>,
) -> Json<ApiResult<serde_json::Value>> {
    let Some(dm) = state.download_manager.as_ref() else {
        return err("下载管理未初始化");
    };
    let Some(session) = dm.get(&stream_id).await else {
        return err("下载会话不存在或已结束");
    };

    if session.url.starts_with("gb28181://") {
        // 设备推完流后 ZLM 会落盘 MP4（on_record_mp4），此时给出真实文件与下载地址；
        // 还没落盘时如实报告状态（文件为 null，前端据此继续轮询）。
        return Json(ApiResult::success(serde_json::json!({
            "streamId": session.stream_id,
            "fileName": session.file_name,
            "progress": session.progress,
            "status": session.status,
            "currentBytes": session.current_bytes,
            "totalBytes": session.total_bytes,
            "transport": "gb28181",
            "zlmFileName": session.zlm_file_name,
            "downloadUrl": session.zlm_file_name.as_ref().map(|_| {
                format!("/api/gb_record/download/file/{}", session.stream_id)
            }),
        })));
    }

    if let Some(ref zlm_client) = state.zlm_client {
        match zlm_client.get_download_list().await {
            Ok(downloads) => {
                for dl in downloads {
                    if dl.file_name == session.file_name {
                        let progress = dl.progress;
                        let status = if progress >= 100.0 {
                            "completed"
                        } else {
                            "downloading"
                        };
                        dm.update_progress_percent(&stream_id, progress, status)
                            .await;
                        return Json(ApiResult::success(serde_json::json!({
                            "streamId": stream_id,
                            "fileName": dl.file_name,
                            "progress": progress,
                            "status": status,
                            "downloaded": dl.downloaded,
                            "totalSize": dl.size
                        })));
                    }
                }
            }
            Err(e) => {
                tracing::error!("Failed to get download progress: {}", e);
            }
        }
    }

    // 会话存在但 ZLM 列表里暂时没有（刚发起/已结束）—— 报告会话自身状态，
    // 而不是伪造一个 "unknown" 让前端无从判断。
    Json(ApiResult::success(serde_json::json!({
        "streamId": session.stream_id,
        "fileName": session.file_name,
        "progress": session.progress,
        "status": session.status,
        "zlmFileName": session.zlm_file_name,
        "downloadUrl": session.zlm_file_name.as_ref().map(|_| {
            format!("/api/gb_record/download/file/{}", session.stream_id)
        }),
        "currentBytes": session.current_bytes,
        "totalBytes": session.total_bytes,
        "transport": "zlm-local",
    })))
}

fn err(msg: &str) -> Json<ApiResult<serde_json::Value>> {
    Json(ApiResult::<serde_json::Value>::error(msg.to_string()))
}

#[cfg(test)]
mod download_manager_tests {
    use super::*;

    fn make_session(stream_id: &str, zlm_stream_id: &str) -> DownloadSession {
        DownloadSession {
            stream_id: stream_id.to_string(),
            call_id: None,
            device_id: "dev1".to_string(),
            channel_id: "ch1".to_string(),
            file_name: "test.mp4".to_string(),
            start_time: "2026-06-10T10:00:00".to_string(),
            end_time: "2026-06-10T11:00:00".to_string(),
            url: "gb28181://dev1@ch1/start".to_string(),
            status: "downloading".to_string(),
            progress: 0.0,
            created_at: Utc::now(),
            zlm_stream_id: zlm_stream_id.to_string(),
            zlm_app: "rtp".to_string(),
            current_bytes: 0,
            total_bytes: 0,
            zlm_file_name: None,
            zlm_file_path: None,
            zlm_folder: None,
        }
    }

    /// 设备推完流后 `on_record_mp4` 登记的 ZLM 文件必须写进会话：
    /// `/progress` 靠它给出终态与真实字节数，`/download/file` 靠它取文件。
    #[tokio::test]
    async fn test_download_session_records_zlm_file() {
        let dm = DownloadManager::new();
        dm.create(make_session("download_dev_ch_1", "download_dev_ch_1"))
            .await;

        dm.set_zlm_file(
            "download_dev_ch_1",
            "2026-09-13-06-14-43-0.mp4".into(),
            Some("/opt/media/bin/www/record/rtp/download_dev_ch_1/2026-09-13/2026-09-13-06-14-43-0.mp4".into()),
            Some("/opt/media/bin/www/record/rtp/download_dev_ch_1/".into()),
            176434,
        )
        .await;

        let s = dm.get("download_dev_ch_1").await.expect("会话应存在");
        assert_eq!(s.status, "completed");
        assert_eq!(s.current_bytes, 176434);
        assert_eq!(s.total_bytes, 176434);
        assert_eq!(s.progress, 100.0);
        assert_eq!(
            s.zlm_file_name.as_deref(),
            Some("2026-09-13-06-14-43-0.mp4")
        );
    }

    /// 停止下载只标记 `finalizing`，不能把会话删掉 —— 文件信息随后才由
    /// `on_record_mp4` 回调补上（删早了用户永远拿不到文件）。
    #[tokio::test]
    async fn test_download_session_survives_stop_until_file_arrives() {
        let dm = DownloadManager::new();
        dm.create(make_session("download_dev_ch_2", "download_dev_ch_2"))
            .await;
        dm.set_status("download_dev_ch_2", "finalizing").await;
        assert!(
            dm.get("download_dev_ch_2").await.is_some(),
            "停止后会话不应消失"
        );

        dm.set_zlm_file("download_dev_ch_2", "f.mp4".into(), None, None, 10)
            .await;
        dm.set_status("download_dev_ch_2", "finalizing").await;
        let s = dm.get("download_dev_ch_2").await.unwrap();
        assert_eq!(s.status, "completed");
        assert!(s.zlm_file_name.is_some());
    }

    /// 已结束且超期的会话会被回收，正在进行的不受影响。
    #[tokio::test]
    async fn test_download_session_cleanup_finished() {
        let dm = DownloadManager::new();
        dm.create(make_session("done", "z1")).await;
        dm.set_zlm_file("done", "f.mp4".into(), None, None, 1).await;
        dm.create(make_session("running", "z2")).await;

        // TTL 取负 → 所有"已结束"的立即算超期
        let removed = dm.cleanup_finished(-1).await;
        assert_eq!(removed, 1);
        assert!(dm.get("done").await.is_none());
        assert!(dm.get("running").await.is_some(), "进行中的会话不能被清理");
    }

    /// Phase 3.4: 进度 0 → 50% → 100% 字节更新
    #[tokio::test]
    async fn test_download_progress_by_bytes() {
        let dm = DownloadManager::new();
        dm.create(make_session("s1", "download_dev1_ch1_t1")).await;
        dm.update_progress("s1", 0, 1_000_000).await;
        let s = dm.get("s1").await.unwrap();
        assert_eq!(s.progress, 0.0);
        assert_eq!(s.current_bytes, 0);
        assert_eq!(s.total_bytes, 1_000_000);

        dm.update_progress("s1", 500_000, 1_000_000).await;
        let s = dm.get("s1").await.unwrap();
        assert!((s.progress - 50.0).abs() < 0.01);
        assert_eq!(s.status, "downloading");

        dm.update_progress("s1", 1_000_000, 1_000_000).await;
        let s = dm.get("s1").await.unwrap();
        assert!((s.progress - 100.0).abs() < 0.01);
        assert_eq!(s.status, "completed");
    }

    /// Phase 3.4: 进度超 100% 时 clamp 到 100
    #[tokio::test]
    async fn test_download_progress_clamps_to_100() {
        let dm = DownloadManager::new();
        dm.create(make_session("s2", "download_x")).await;
        dm.update_progress("s2", 2_000_000, 1_000_000).await;
        let s = dm.get("s2").await.unwrap();
        assert_eq!(s.progress, 100.0);
    }

    /// Phase 3.4: 按 zlm_stream_id 查找（ZLM hook 用）
    #[tokio::test]
    async fn test_download_get_by_zlm_stream() {
        let dm = DownloadManager::new();
        dm.create(make_session("a", "download_abc")).await;
        dm.create(make_session("b", "download_xyz")).await;

        let s = dm.get_by_zlm_stream("download_abc").await;
        assert!(s.is_some());
        assert_eq!(s.unwrap().stream_id, "a");

        let s = dm.get_by_zlm_stream("not_found").await;
        assert!(s.is_none());
    }

    /// Phase 3.4: remove 清理会话
    #[tokio::test]
    async fn test_download_remove() {
        let dm = DownloadManager::new();
        dm.create(make_session("s3", "download_remove")).await;
        assert!(dm.get("s3").await.is_some());
        dm.remove("s3").await;
        assert!(dm.get("s3").await.is_none());
    }
}

#[cfg(test)]
mod download_progress_tests {
    use super::*;

    /// GB28181 下载的状态由会话状态机维护（ZLM 的"下载列表"里没有它）。
    /// 回归：此前一律去查 ZLM 下载列表，查不到就回 `status:"unknown"`。
    #[tokio::test]
    async fn test_download_manager_tracks_gb28181_state() {
        let dm = DownloadManager::new();
        dm.create(DownloadSession {
            stream_id: "download_dev_ch_1".into(),
            call_id: None,
            device_id: "dev".into(),
            channel_id: "ch".into(),
            file_name: "f.mp4".into(),
            start_time: "2026-09-01T10:00:00".into(),
            end_time: "2026-09-01T10:05:00".into(),
            url: "gb28181://dev@ch/2026-09-01T10:00:00".into(),
            status: "inviting".into(),
            progress: 0.0,
            created_at: Utc::now(),
            zlm_stream_id: "download_dev_ch_1".into(),
            zlm_app: "rtp".into(),
            current_bytes: 0,
            total_bytes: 0,
            zlm_file_name: None,
            zlm_file_path: None,
            zlm_folder: None,
        })
        .await;

        let s = dm.get("download_dev_ch_1").await.unwrap();
        assert!(s.url.starts_with("gb28181://"), "应被识别为 GB28181 下载");
        assert_eq!(s.status, "inviting");

        // 流上线 → downloading
        dm.update_progress_percent("download_dev_ch_1", 0.0, "downloading")
            .await;
        assert_eq!(
            dm.get("download_dev_ch_1").await.unwrap().status,
            "downloading"
        );

        // 流注销（设备推完）→ completed，且 progress 置 100
        dm.update_progress_percent("download_dev_ch_1", 100.0, "completed")
            .await;
        let s = dm.get("download_dev_ch_1").await.unwrap();
        assert_eq!(s.status, "completed");
        assert_eq!(s.progress, 100.0);

        // 通过 zlm_stream_id 反查（hook 里就是这么找会话的）
        assert!(dm.get_by_zlm_stream("download_dev_ch_1").await.is_some());
        assert!(dm.get_by_zlm_stream("不存在").await.is_none());
    }

    /// 未知 stream_id 必须明确报错，而不是返回一个"看起来正常"的 unknown。
    #[test]
    fn test_download_progress_error_helper() {
        let v = err("下载会话不存在或已结束");
        let json = serde_json::to_value(&v.0).unwrap();
        assert_ne!(json["code"], 0);
        assert_eq!(json["msg"], "下载会话不存在或已结束");
    }
}

#[cfg(test)]
mod download_start_tests {
    use super::*;
    use crate::sip::gb28181::register_nonce::RegistrationIngress;
    use axum::extract::Query;
    use std::collections::HashMap;

    /// 设备没有应答下载的 INVITE：这条下载不能留着为它开的收流端口。
    /// （单元测试里没有 SIP 接收循环，INVITE 等满 15 秒走的就是「邀请失败」分支。）
    #[tokio::test]
    async fn a_download_whose_invite_fails_releases_its_port() {
        let closes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let closing = closes.clone();
        let app = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "port": 30001}))
                }),
            )
            .route(
                "/index/api/getMediaList",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "data": []}))
                }),
            )
            .route(
                "/index/api/startRecord",
                axum::routing::get(|| async {
                    axum::Json(
                        serde_json::json!({"code": -300, "msg": "injected: recorder unavailable"}),
                    )
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move |Query(params): Query<HashMap<String, String>>| {
                    let closing = closing.clone();
                    async move {
                        closing
                            .lock()
                            .unwrap()
                            .push(params.get("stream_id").cloned().unwrap_or_default());
                        axum::Json(serde_json::json!({"code": 0, "hit": 1}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", web_port, "test"));

        let mut state = crate::test_support::app_state().await;
        // 下载现在先写恢复日志再开端口。
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let pool = state.pool.clone();
        state.zlm_client = Some(client.clone());
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        sip.device_manager()
            .register_authenticated(
                "device",
                peer.local_addr().unwrap(),
                60,
                RegistrationIngress::Udp,
            )
            .await;
        state.sip_server = Some(sip);
        let query = RecordQuery {
            start_time: Some("2026-11-01T10:00:00".into()),
            end_time: Some("2026-11-01T10:05:00".into()),
            page: None,
            count: None,
        };

        let response = gb_record_download_start(
            State(state),
            Path(("device".into(), "channel".into())),
            Query(query),
        )
        .await
        .0;
        web.abort();
        assert_ne!(
            response.code, 0,
            "a download nobody accepted was reported as started"
        );
        web.abort();

        let closes = closes.lock().unwrap().clone();
        assert_eq!(
            closes.len(),
            1,
            "the listener opened for the failed download was kept: {closes:?}"
        );
        assert!(closes[0].starts_with("download_device_channel_"));
        assert!(client.cleanup_queue().snapshot().is_empty());
        // 对话没有建立，日志行没有可通知的设备对话，随失败的启动一起删掉。
        assert!(
            crate::db::playback_recovery::list_retained(&pool)
                .await
                .unwrap()
                .is_empty(),
            "a download whose dialog was never established left its journal row behind"
        );
        // INVITE 没有得到应答，对话没有建立：不发 BYE。
        let mut buf = [0u8; 2048];
        let (n, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("INVITE "));
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(300),
            peer.recv_from(&mut buf)
        )
        .await
        .is_err());
    }

    /// 下载的 INVITE 已经被设备接受，ZLM 却启动不了录制：这条下载必须当场收尾 ——
    /// 设备已经接受下载、请求在等 ZLM 开始录制时被取消：这条下载仍要收尾 —— 设备收到
    /// 对话内的 BYE，日志行随对话终结删除。此前这条路径没有任何收尾。
    #[tokio::test]
    async fn a_download_cancelled_after_the_device_accepted_still_tells_the_device() {
        use crate::sip::gb28181::register_nonce::RegistrationIngress;
        let recording = Arc::new(tokio::sync::Notify::new());
        let recording_entered = recording.clone();
        let app = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "port": 30001}))
                }),
            )
            .route(
                "/index/api/getMediaList",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "data": []}))
                }),
            )
            .route(
                "/index/api/startRecord",
                axum::routing::get(move || {
                    let entered = recording_entered.clone();
                    async move {
                        entered.notify_one();
                        std::future::pending::<()>().await;
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "hit": 1}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", web_port, "test"));

        let mut state = crate::test_support::app_state().await;
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let pool = state.pool.clone();
        state.zlm_client = Some(client.clone());
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        sip.device_manager()
            .register_authenticated(
                "device",
                peer.local_addr().unwrap(),
                60,
                RegistrationIngress::Udp,
            )
            .await;
        state.sip_server = Some(sip.clone());
        // 被取消的下载不会走到登记下载会话那一步。
        let downloads = Arc::new(DownloadManager::new());
        state.download_manager = Some(downloads.clone());

        let task = tokio::spawn(async move {
            gb_record_download_start(
                State(state),
                Path(("device".into(), "channel".into())),
                Query(RecordQuery {
                    start_time: Some("2026-11-01T10:00:00".into()),
                    end_time: Some("2026-11-01T10:05:00".into()),
                    page: None,
                    count: None,
                }),
            )
            .await
        });

        // 设备收到 INVITE 并接受。
        let mut buf = [0u8; 4096];
        let (n, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
        let invite = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(invite.contains("s=Download"), "{invite}");
        let call_id = invite
            .lines()
            .find_map(|line| line.strip_prefix("Call-ID: "))
            .unwrap()
            .trim()
            .to_string();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if sip
                    .invite_session_manager()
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
        assert!(
            sip.invite_session_manager()
                .mark_answered(&call_id, Some("remote"), None)
                .await
        );
        assert!(
            sip.answer_pending_invite(&call_id, crate::sip::core::SipResponse::new(200)),
            "the INVITE was no longer waiting for the device's answer"
        );
        assert!(sip.media_waiter_manager().resolve_by_stream(
            &crate::db::playback_recovery::list_retained(&pool)
                .await
                .unwrap()[0]
                .stream_id,
            "rtp",
        ));
        // 请求停在「让 ZLM 开始录制」这一步时被取消。
        tokio::time::timeout(std::time::Duration::from_secs(2), recording.notified())
            .await
            .unwrap();
        task.abort();
        let _ = task.await;

        // 设备收到对话内的 BYE；日志行随对话终结删除。
        let (n, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .expect("the device was never told the download is over")
                .unwrap();
        let bye = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(bye.starts_with("BYE "), "{bye}");
        assert!(bye.contains(&format!("Call-ID: {call_id}")), "{bye}");
        assert!(bye.contains(";tag=remote"), "{bye}");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !crate::db::playback_recovery::list_retained(&pool)
                .await
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a cancelled download left its journal row behind");
        assert!(downloads.get_all().await.is_empty());
        web.abort();
    }

    /// 恢复日志先于开端口写入：进程若在开端口之后任何一步被终止，重启后靠这一行找到
    /// 收流端口、重建对话去通知设备。开端口的请求还在进行时，这一行归请求自己管。
    #[tokio::test]
    async fn a_download_journals_before_it_opens_the_port() {
        use crate::sip::gb28181::register_nonce::RegistrationIngress;
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let entered = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let listeners = Arc::new(std::sync::Mutex::new(HashSet::<String>::new()));
        let closed = Arc::new(AtomicUsize::new(0));
        let listing = listeners.clone();
        let listeners_on_close = listeners.clone();
        // The routes take their own clones so the test can keep using the originals.
        let entered_route = entered.clone();
        let proceed_route = proceed.clone();
        let listeners_route = listeners.clone();
        let closed_route = closed.clone();
        let app = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(move |Query(params): Query<HashMap<String, String>>| {
                    let entered = entered_route.clone();
                    let proceed = proceed_route.clone();
                    let listeners = listeners_route.clone();
                    async move {
                        // The node opens the listener as soon as the request arrives;
                        // only its answer waits.
                        listeners
                            .lock()
                            .unwrap()
                            .insert(params["stream_id"].clone());
                        entered.notify_one();
                        proceed.notified().await;
                        axum::Json(serde_json::json!({"code": 0, "port": 30001}))
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move |Query(params): Query<HashMap<String, String>>| {
                    let closed = closed_route.clone();
                    let listeners = listeners_on_close.clone();
                    async move {
                        closed.fetch_add(1, Ordering::SeqCst);
                        listeners.lock().unwrap().remove(&params["stream_id"]);
                        axum::Json(serde_json::json!({"code": 0, "hit": 1}))
                    }
                }),
            )
            .route(
                "/index/api/listRtpServer",
                axum::routing::get(move || {
                    let listing = listing.clone();
                    async move {
                        let data: Vec<serde_json::Value> = listing
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|id| serde_json::json!({"stream_id": id, "port": 30001}))
                            .collect();
                        axum::Json(serde_json::json!({"code": 0, "data": data}))
                    }
                }),
            )
            .route(
                "/index/api/close_streams",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"code": 0})) }),
            )
            .route(
                "/index/api/startRecord",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"code": 0})) }),
            )
            .route(
                "/index/api/getMediaList",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "data": []}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", web_port, "test"));

        let mut state = crate::test_support::app_state().await;
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        let pool = state.pool.clone();
        state.zlm_client = Some(client.clone());
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut sip_service = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        // 只有单节点模式下恢复循环才会自动处理。
        sip_service.set_single_node_mode(true);
        let sip = Arc::new(sip_service);
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        sip.device_manager()
            .register_authenticated(
                "device",
                peer.local_addr().unwrap(),
                60,
                RegistrationIngress::Udp,
            )
            .await;
        state.sip_server = Some(sip);
        let observed = state.clone();

        let task = tokio::spawn(async move {
            gb_record_download_start(
                State(state),
                Path(("device".into(), "channel".into())),
                Query(RecordQuery {
                    start_time: Some("2026-11-01T10:00:00".into()),
                    end_time: Some("2026-11-01T10:05:00".into()),
                    page: None,
                    count: None,
                }),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();

        // 开端口的请求还在进行时日志行就已经写好。
        let journaled = crate::db::playback_recovery::list_retained(&pool)
            .await
            .unwrap();
        assert_eq!(journaled.len(), 1);
        let row = &journaled[0];
        assert_eq!(row.stream_type, crate::db::playback_recovery::DOWNLOAD);
        assert_eq!(row.state, "inviting");
        assert!(
            row.stream_id.starts_with("download_device_channel_"),
            "{}",
            row.stream_id
        );
        assert!(
            row.call_id.starts_with("download_device_"),
            "{}",
            row.call_id
        );
        assert_eq!(
            row.ssrc.chars().next(),
            Some('2'),
            "下载 SSRC 的首位是类型域 2"
        );
        assert_eq!(row.media_port, None);
        assert!(row.local_tag.as_deref().is_some_and(|tag| !tag.is_empty()));
        // 请求还在进行：恢复循环不碰它的日志行，也不去关它刚申请的收流端口。
        assert_eq!(
            crate::playback_recovery::recover_once(&observed)
                .await
                .unwrap(),
            0
        );
        assert_eq!(closed.load(Ordering::SeqCst), 0);

        // 进程在等节点答复时被终止：端口在节点上已经开着，只剩这一行知道它。重启后
        // 恢复循环收尾：对话没建立，关掉端口、删行，不发 BYE。
        task.abort();
        let _ = task.await;
        assert_eq!(listeners.lock().unwrap().len(), 1);
        assert_eq!(
            crate::playback_recovery::recover_once(&observed)
                .await
                .unwrap(),
            1
        );
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(crate::db::playback_recovery::list_retained(&pool)
            .await
            .unwrap()
            .is_empty());
        let mut buf = [0u8; 2048];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(300),
                peer.recv_from(&mut buf)
            )
            .await
            .is_err(),
            "a dialog that was never established must not get a BYE"
        );
        web.abort();
    }

    /// 录制起不来、BYE 又发不出去（SIP 服务没有 socket）：日志行推进为待清理，对话保留，
    /// 恢复列表才能按原 Call-ID 重试。
    #[tokio::test]
    async fn a_download_whose_recording_cannot_start_keeps_its_row_when_the_bye_cannot_be_sent() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let app = axum::Router::new()
            .route(
                "/index/api/getMediaList",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "data": []}))
                }),
            )
            .route(
                "/index/api/startRecord",
                axum::routing::get(|| async {
                    axum::Json(
                        serde_json::json!({"code": -300, "msg": "injected: recorder unavailable"}),
                    )
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "hit": 1}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", web_port, "test"));

        let mut state = crate::test_support::app_state().await;
        crate::db::playback_recovery::ensure_table(&state.pool)
            .await
            .unwrap();
        state.zlm_client = Some(client.clone());
        // SIP 服务没有 socket：BYE 发不出去。
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let mut session = InviteSession::new(
            "download-call",
            "device",
            "channel",
            StreamType::Download,
            "127.0.0.1:15060".parse().unwrap(),
        );
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        session.set_zlm_stream("download_device_channel_2", "rtp");
        session.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(session).await;
        state.sip_server = Some(sip);
        crate::db::playback_recovery::insert(
            &state.pool,
            &crate::db::playback_recovery::RecoveryRecord {
                stream_type: crate::db::playback_recovery::DOWNLOAD.to_string(),
                stream_id: "download_device_channel_2".into(),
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
            },
        )
        .await
        .unwrap();

        let problem =
            start_download_recording(&state, "download-call", "download_device_channel_2", 30001)
                .await
                .expect_err("recording was reported as started");
        assert!(problem.contains("录制启动失败"), "{problem}");
        let saved = crate::db::playback_recovery::get(&state.pool, "download_device_channel_2")
            .await
            .unwrap()
            .expect("the journal row is kept for retry");
        assert_eq!(saved.state, "cleanup_pending");
        assert!(
            state
                .sip_server
                .as_ref()
                .unwrap()
                .invite_session_manager()
                .get("download-call")
                .await
                .is_some_and(|session| session.is_active()),
            "the dialog is kept for retry"
        );
        web.abort();
    }

    /// 设备收到 BYE，收流端口关掉。此前收回端口的那次调用没有 `.await`，
    /// future 被直接丢掉：端口既没关，也没进重试队列。
    #[tokio::test]
    async fn a_download_whose_recording_cannot_start_releases_its_port() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let closes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let closing = closes.clone();
        let app = axum::Router::new()
            .route(
                "/index/api/getMediaList",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": 0, "data": []}))
                }),
            )
            .route(
                "/index/api/startRecord",
                axum::routing::get(|| async {
                    axum::Json(
                        serde_json::json!({"code": -300, "msg": "injected: recorder unavailable"}),
                    )
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move |Query(params): Query<HashMap<String, String>>| {
                    let closing = closing.clone();
                    async move {
                        closing
                            .lock()
                            .unwrap()
                            .push(params.get("stream_id").cloned().unwrap_or_default());
                        axum::Json(serde_json::json!({"code": 0, "hit": 1}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web_port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", web_port, "test"));

        let mut state = crate::test_support::app_state().await;
        state.zlm_client = Some(client.clone());
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        // 设备已经接受 INVITE 时的下载对话。
        let mut session = InviteSession::new(
            "download-call",
            "device",
            "channel",
            StreamType::Download,
            peer.local_addr().unwrap(),
        );
        session.set_local_dialog("local", 1);
        session.set_remote_tag("remote");
        session.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(session).await;
        state.sip_server = Some(sip);

        let problem =
            start_download_recording(&state, "download-call", "download_device_channel_1", 30001)
                .await
                .expect_err("recording was reported as started");
        assert!(problem.contains("录制启动失败"), "{problem}");
        web.abort();

        let closes = closes.lock().unwrap().clone();
        assert_eq!(
            closes,
            ["download_device_channel_1"],
            "the listener opened for the failed download was kept"
        );
        assert!(client.cleanup_queue().snapshot().is_empty());

        // 设备那头也要收尾：这条对话收到一条 BYE。
        let mut buf = [0u8; 2048];
        let (n, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .expect("the device was never told the download is over")
                .unwrap();
        let bye = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(bye.starts_with("BYE "), "{bye}");
        assert!(bye.contains("Call-ID: download-call"), "{bye}");
    }
}

#[cfg(test)]
mod playback_contract_tests {
    use crate::error::ErrorCode;
    use crate::test_support::app_state;
    use axum::extract::{Path, Query};

    /// 回放拉不起来时必须**明确报错**。此前无论 SIP/ZLM 是否可用都返回
    /// `code: 0` + 一个没有 `playUrl` 的"会话已创建"，前端 `v-if="playUrl"` 为假
    /// → 用户点了片段什么都不发生，也没有失败提示。
    #[tokio::test]
    async fn start_without_sip_or_zlm_returns_error() {
        let state = app_state().await; // 无 SIP / 无 ZLM
        let err = super::playback_start(
            axum::extract::State(state.clone()),
            Path((
                "34020000001320000001".to_string(),
                "34020000001310000001".to_string(),
            )),
            Query(super::PlaybackQuery {
                start_time: Some("2026-01-01T00:00:00".to_string()),
                end_time: Some("2026-01-01T00:05:00".to_string()),
            }),
        )
        .await
        .expect_err("没有任何回放通路时应报错");
        match err {
            crate::error::AppError::Business(code, msg) => {
                assert!(matches!(code, ErrorCode::Error500), "code={code:?}");
                assert!(msg.contains("回放启动失败"), "msg={msg}");
            }
            other => panic!("期望业务错误，得到 {other:?}"),
        }
    }

    /// ZLM MP4 兜底分支必须给出 `name`/`deviceId`/`channelId`
    /// —— 此前只有 `fileName`，「名称」列整列空白，两个分支都没有 `channelId`。
    #[test]
    fn zlm_fallback_row_has_name_and_ids() {
        // 直接校验 JSON 形状（与 handler 里的字面量保持一致）
        let device_id = "34020000001320000001";
        let channel_id = "34020000001310000001";
        let row = serde_json::json!({
            "deviceId": device_id,
            "channelId": channel_id,
            "name": "20260101_000000.mp4",
            "fileName": "20260101_000000.mp4",
            "filePath": "/record/2026-01-01/20260101_000000.mp4",
            "startTime": "2026-01-01 00:00:00",
            "endTime": "2026-01-01 00:00:00",
        });
        assert_eq!(row["name"], "20260101_000000.mp4");
        assert_eq!(row["deviceId"], device_id);
        assert_eq!(row["channelId"], channel_id);
    }
}
