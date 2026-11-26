//! Invite 会话管理

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejected_transaction_expires_and_does_not_hold_live_session() {
        let manager = SessionManager::new();
        manager.create("call", "device", "channel", "Play").await;
        let session = manager.get("call").await.unwrap();
        manager
            .remember_rejected_for(session, Duration::from_millis(30))
            .await;
        manager.remove("call").await;
        assert!(manager.get("call").await.is_none());
        assert!(manager.rejected_context("call").await.is_some());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(manager.rejected_context("call").await.is_none());
        assert!(manager.rejected.read().await.is_empty());
    }
}

#[derive(Debug, Clone)]
pub struct InviteSession {
    pub call_id: String,
    pub device_id: String,
    pub channel_id: String,
    pub ssrc: Option<String>,
    pub stream_type: String,
    pub stream_addr: Option<String>,
    pub stream_port: Option<u16>,
    pub created_at: DateTime<Utc>,
    pub status: SessionStatus,
    /// INVITE 时的 From 头（带 server tag），用来发 ACK 时复用，
    /// 保证 ACK 和 INVITE 同一对话（tag 一致）。
    pub from_header: Option<String>,
    /// Original INVITE Via, including transaction branch, for non-2xx ACK.
    pub via_header: Option<String>,
    /// INVITE 时的 CSeq 数字（"INVITE N" 中的 N），ACK 用 "ACK N"。
    pub cseq_num: Option<u32>,
    /// 设备地址（IP:port），发 ACK 时直接用。
    pub device_addr: Option<SocketAddr>,
    /// 入站 INVITE 有没有被应答、有没有被取消（见 [`Answer`]）。
    pub answer: Answer,
    /// 平台在 100/180 的 To 里用过的 tag；给被取消的 INVITE 回 487 时要一致，
    /// 也标明这条 INVITE 是入站的（平台自己发出的对话没有它）。
    pub to_tag: Option<String>,
    /// ACK 是否已发送。handle_response 收到 200 OK 时检查这个标志,
    /// 已发过则跳过——某些 GB28181 设备(gbcpp/1.0 mock 实测)会把每次
    /// ACK 当成新请求重新回 200 OK,造成 ACK 风暴(单 call_id 几十万次
    /// ACK 反复发送,日志爆炸 + CPU 占用 + SIP socket 拥塞)。
    /// RFC 3261 13.3.1.4: 2xx 重传由 UAC 吸收,不应再发 ACK。
    pub ack_sent: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionStatus {
    Pending,
    Inviting,
    Ringing,
    Active,
    Terminated,
}

/// 一条入站 INVITE 有没有被应答、有没有被取消。CANCEL 只对还没应答的那一条有效，
/// 而「应答」和「取消」可能同时发生：两边都只能原子地把 `Open` 改成自己的一方。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Answer {
    /// 还没有发出最终应答。
    #[default]
    Open,
    /// 最终应答已经发出，或马上发出、不再更改。
    Sent,
    /// 等待应答期间收到了 CANCEL，不再应答。
    Cancelled,
}

pub struct SessionManager {
    sessions: Arc<RwLock<HashMap<String, InviteSession>>>,
    rejected: Arc<RwLock<HashMap<String, (Instant, InviteSession, bool)>>>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            rejected: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn create(
        &self,
        call_id: &str,
        device_id: &str,
        channel_id: &str,
        stream_type: &str,
    ) {
        let session = InviteSession {
            call_id: call_id.to_string(),
            device_id: device_id.to_string(),
            channel_id: channel_id.to_string(),
            ssrc: None,
            stream_type: stream_type.to_string(),
            stream_addr: None,
            stream_port: None,
            created_at: Utc::now(),
            status: SessionStatus::Inviting,
            from_header: None,
            via_header: None,
            cseq_num: None,
            device_addr: None,
            answer: Answer::Open,
            to_tag: None,
            ack_sent: false,
        };
        self.sessions
            .write()
            .await
            .insert(call_id.to_string(), session);
    }

    pub async fn get(&self, call_id: &str) -> Option<InviteSession> {
        self.sessions.read().await.get(call_id).cloned()
    }

    /// Retain the transaction context briefly to ACK retransmitted non-2xx finals.
    pub async fn remember_rejected(&self, session: InviteSession) {
        self.remember_rejected_for(session, Duration::from_secs(32))
            .await;
    }

    async fn remember_rejected_for(&self, session: InviteSession, ttl: Duration) {
        let expires = Instant::now() + ttl;
        let call_id = session.call_id.clone();
        let mut rejected = self.rejected.write().await;
        rejected.retain(|_, (until, _, _)| *until > Instant::now());
        if !rejected.contains_key(&call_id) && rejected.len() >= 4096 {
            if let Some(oldest) = rejected
                .iter()
                .min_by_key(|(_, (until, _, _))| *until)
                .map(|(key, _)| key.clone())
            {
                rejected.remove(&oldest);
            }
        }
        if rejected.contains_key(&call_id) {
            return;
        }
        rejected.insert(call_id.clone(), (expires, session, false));
        drop(rejected);
        let rejected = self.rejected.clone();
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            let mut entries = rejected.write().await;
            if entries
                .get(&call_id)
                .is_some_and(|(until, _, _)| *until == expires)
            {
                entries.remove(&call_id);
            }
        });
    }

    pub async fn rejected_context(&self, call_id: &str) -> Option<InviteSession> {
        self.rejected
            .read()
            .await
            .get(call_id)
            .filter(|(expires, _, _)| *expires > Instant::now())
            .map(|(_, session, _)| session.clone())
    }

    pub async fn claim_late_bye(&self, call_id: &str) -> bool {
        let mut rejected = self.rejected.write().await;
        match rejected.get_mut(call_id) {
            Some((expires, _, sent)) if *expires > Instant::now() && !*sent => {
                *sent = true;
                true
            }
            _ => false,
        }
    }

    pub async fn unclaim_late_bye(&self, call_id: &str) {
        if let Some((_, _, sent)) = self.rejected.write().await.get_mut(call_id) {
            *sent = false;
        }
    }

    pub async fn update_status(&self, call_id: &str, status: SessionStatus) {
        let mut guard = self.sessions.write().await;
        if let Some(s) = guard.get_mut(call_id) {
            s.status = status;
        }
    }

    /// 标记该 call_id 的 INVITE 200 OK 已被 ACK 回应过。handle_response
    /// 在重新收到 200 OK（设备重传/gbcpp mock 误把 ACK 当新请求）时
    /// 检查此标志,跳过再次发送 ACK——RFC 3261 13.3.1.4 要求 2xx 重传
    /// 由 UAC 吸收不再 ACK。返回 true 表示本次是首次（实际应发 ACK）,
    /// false 表示已经发过（应跳过）。
    pub async fn mark_ack_sent_if_first(&self, call_id: &str) -> bool {
        let mut guard = self.sessions.write().await;
        if let Some(s) = guard.get_mut(call_id) {
            if s.ack_sent {
                false
            } else {
                s.ack_sent = true;
                true
            }
        } else {
            // 没有 session 记录（理论上不应发生,但保险起见允许 ACK）
            true
        }
    }

    /// 在发 INVITE 后回填 session 的 From / CSeq / device_addr，
    /// 供后续 `handle_response` 收到 200 OK 时构造 ACK。
    /// 如果 session 不存在则先用 device_id="" 占位 create（之后 handle_response
    /// 实际只需要 from/cseq/addr 三个字段）。
    pub async fn set_invite_context(
        &self,
        call_id: &str,
        from_header: String,
        cseq_num: u32,
        device_addr: SocketAddr,
    ) {
        // 先确保 session 存在(占位 create,字段后续被回填)
        {
            let guard = self.sessions.read().await;
            if !guard.contains_key(call_id) {
                drop(guard);
                self.create(call_id, "", "", "Unknown").await;
            }
        }
        let mut guard = self.sessions.write().await;
        if let Some(s) = guard.get_mut(call_id) {
            s.from_header = Some(from_header);
            s.cseq_num = Some(cseq_num);
            s.device_addr = Some(device_addr);
        }
    }

    /// 记下一条入站 INVITE 的 Via 和平台在 100/180 里用过的 To tag：之后 CANCEL 的
    /// 应答靠前者认出是同一个事务，靠后者与前面的应答对得上。
    pub async fn set_inbound_invite(&self, call_id: &str, via: &str, to_tag: &str) {
        let mut guard = self.sessions.write().await;
        if let Some(session) = guard.get_mut(call_id) {
            session.via_header = Some(via.to_owned());
            session.to_tag = Some(to_tag.to_owned());
        }
    }

    /// 平台就要发出最终应答。已被 CANCEL 的返回 false：对话不能再应答。
    pub async fn begin_answer(&self, call_id: &str) -> bool {
        let mut guard = self.sessions.write().await;
        match guard.get_mut(call_id) {
            Some(session) if session.answer == Answer::Open => {
                session.answer = Answer::Sent;
                true
            }
            // 没有登记就没有人能取消它。
            None => true,
            Some(_) => false,
        }
    }

    /// 取消一条还在等应答的入站 INVITE；已经应答或已被取消时返回 None。
    pub async fn cancel(&self, call_id: &str) -> Option<InviteSession> {
        let mut guard = self.sessions.write().await;
        let session = guard.get_mut(call_id)?;
        if session.answer != Answer::Open {
            return None;
        }
        session.answer = Answer::Cancelled;
        Some(session.clone())
    }

    pub async fn is_cancelled(&self, call_id: &str) -> bool {
        self.sessions
            .read()
            .await
            .get(call_id)
            .is_some_and(|session| session.answer == Answer::Cancelled)
    }

    pub async fn set_invite_via(&self, call_id: &str, via: &str) {
        if let Some(session) = self.sessions.write().await.get_mut(call_id) {
            session.via_header = Some(via.to_string());
        }
    }

    pub async fn set_stream_info(&self, call_id: &str, addr: &str, port: u16) {
        let mut guard = self.sessions.write().await;
        if let Some(s) = guard.get_mut(call_id) {
            s.stream_addr = Some(addr.to_string());
            s.stream_port = Some(port);
            s.status = SessionStatus::Active;
        }
    }

    pub async fn remove(&self, call_id: &str) {
        self.sessions.write().await.remove(call_id);
    }

    pub async fn get_by_device_channel(
        &self,
        device_id: &str,
        channel_id: &str,
    ) -> Option<InviteSession> {
        let guard = self.sessions.read().await;
        guard
            .values()
            .find(|s| {
                s.device_id == device_id
                    && s.channel_id == channel_id
                    && s.status == SessionStatus::Active
            })
            .cloned()
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}
