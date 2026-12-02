// ! CatalogSync — GB28181 目录多包同步与订阅生命周期
//!
//! 功能：
//! 1. Catalog 查询（发送 SIP MESSAGE → 等待多包响应 → 聚合）
//! 2. Catalog 订阅（SUBSCRIBE → NOTIFY 路由 → DB 落库 → WS 广播）
//! 3. 多包聚合（SumNum/Num/SumCount）
//! 4. 订阅自动续期（后台任务）
//!
//! 与 CatalogSubscriptionManager 的关系：
//! - CatalogSubscriptionManager 管理订阅本身的状态（订阅/取消/过期）
//! - CatalogSyncManager 管理目录同步的进度（多包缓冲/完成状态/通道更新）

use std::{collections::HashSet, sync::Arc};

use dashmap::DashMap;

use crate::db::device as db_device;
use crate::db::Pool;

// Read only direct children of Response; an Item's DeviceID is not the
// query target. Reject missing, repeated or malformed correlation fields.
fn response_correlation(xml: &str) -> Option<(u32, String)> {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut root_seen = false;
    let mut current: Option<&str> = None;
    let mut sn: Option<String> = None;
    let mut target: Option<String> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if depth == 0 {
                    if root_seen || e.name().as_ref() != b"Response" {
                        return None;
                    }
                    root_seen = true;
                } else if depth == 1 {
                    match e.name().as_ref() {
                        b"SN" if sn.is_none() => {
                            sn = Some(String::new());
                            current = Some("sn");
                        }
                        b"DeviceID" if target.is_none() => {
                            target = Some(String::new());
                            current = Some("target");
                        }
                        b"SN" | b"DeviceID" => return None,
                        _ => current = None,
                    }
                } else if current.is_some() {
                    return None;
                }
                depth += 1;
            }
            Ok(Event::Text(e)) if depth == 2 && current.is_some() => {
                let value = e.unescape().ok()?;
                match current {
                    Some("sn") => sn.as_mut()?.push_str(&value),
                    Some("target") => target.as_mut()?.push_str(&value),
                    _ => {}
                }
            }
            Ok(Event::End(_)) => {
                if depth == 0 {
                    return None;
                }
                if depth == 2 {
                    current = None;
                }
                depth -= 1;
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }
    if !root_seen || depth != 0 {
        return None;
    }
    let sn = sn?.trim().parse().ok()?;
    let target = target?.trim().to_string();
    if target.is_empty() {
        return None;
    }
    Some((sn, target))
}

pub async fn persist_catalog_item(
    pool: &Pool,
    device_id: &str,
    ch: &crate::sip::gb28181::xml_parser::ChannelInfo,
) -> sqlx::Result<()> {
    if crate::db::catalog_region::is_region_id(&ch.device_id) {
        return crate::db::catalog_region::upsert(pool, device_id, &ch.device_id, &ch.name).await;
    }
    let status = ch.status == "ON" || ch.status.eq_ignore_ascii_case("online");
    let parent_id = ch.parent_id.as_deref().unwrap_or(device_id);
    db_device::upsert_channel_from_catalog_with_point_type(
        pool,
        device_id,
        &ch.device_id,
        &ch.name,
        ch.manufacturer.as_deref(),
        ch.model.as_deref(),
        ch.owner.as_deref().or(ch.management_unit.as_deref()),
        ch.civil_code.as_deref(),
        ch.address.as_deref(),
        Some(parent_id),
        status,
        ch.longitude,
        ch.latitude,
        ch.ptz_type,
        ch.has_audio,
        ch.sub_count,
        ch.secrecy,
        ch.parental,
        ch.point_type,
        ch.install_time.as_deref(),
        ch.contact_info.as_deref(),
        ch.record_save_days,
    )
    .await?;
    Ok(())
}

/// Catalog 同步会话状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncState {
    /// 刚发起查询，等待设备响应
    Waiting,
    /// 接收分页中（SumNum > 已收到数量）
    Receiving,
    /// 收齐所有分页，解析入库
    Done,
    /// 解析或入库失败
    Failed,
}

/// Catalog 同步会话
#[derive(Debug, Clone)]
pub struct CatalogSyncSession {
    /// 关联的设备 ID
    pub device_id: String,
    /// 流水号
    pub sn: u32,
    /// 当前会话的 SumNum（设备声明的目录条目总数）
    pub total_num: i32,
    /// 已收到包数（包括重复包）
    pub received_num: i32,
    /// 已收到的唯一目录条目数
    pub received_items: i32,
    seen_channel_ids: HashSet<String>,
    /// XML 缓冲（多包聚合用）
    pub buffer: String,
    /// 当前同步状态
    pub state: SyncState,
    /// 错误信息（如有）
    pub error: Option<String>,
    /// 开始时间（秒）
    pub started_at: i64,
    expected_target: Option<String>,
    query_transaction: Option<QueryTransaction>,
}

#[derive(Debug, Clone)]
struct QueryTransaction {
    call_id: String,
    branch: String,
    peer: std::net::SocketAddr,
}

impl CatalogSyncSession {
    pub fn new(device_id: String, sn: u32) -> Self {
        Self {
            device_id,
            sn,
            total_num: 0,
            received_num: 0,
            received_items: 0,
            seen_channel_ids: HashSet::new(),
            buffer: String::new(),
            state: SyncState::Waiting,
            error: None,
            started_at: chrono::Utc::now().timestamp(),
            expected_target: None,
            query_transaction: None,
        }
    }

    /// 追加一个 Catalog 分页包
    /// 返回 true 表示声明的目录条目已收齐
    pub fn add_packet(&mut self, xml: &str) -> bool {
        if matches!(self.state, SyncState::Done | SyncState::Failed) {
            return false;
        }
        let (_, channels) = crate::sip::gb28181::XmlParser::parse_catalog_channels(xml);
        // SumNum 是本轮目录的总条目数；DeviceList Num 是当前包条目数。
        let sum_num = Self::extract_tag(xml, "SumNum")
            .and_then(|s| s.parse().ok())
            .unwrap_or(channels.len() as i32);

        if self.state == SyncState::Waiting {
            self.total_num = sum_num.max(0);
        }
        for channel in channels {
            self.seen_channel_ids.insert(channel.device_id);
        }
        self.received_items = self.seen_channel_ids.len() as i32;

        // 追加 DeviceList 内容
        if let Some(start) = xml.find("<DeviceList") {
            if let Some(relative_end) = xml[start..].find("</DeviceList>") {
                let end = start + relative_end;
                self.buffer
                    .push_str(&xml[start..end + "</DeviceList>".len()]);
            }
        }

        // 乱序页不影响完成判定；重复页不增加唯一条目数。
        self.received_num += 1;
        self.state = if self.received_items >= self.total_num {
            SyncState::Done
        } else {
            SyncState::Receiving
        };
        self.state == SyncState::Done
    }

    /// 超时收尾：把会话从"等待/接收中"推进到一个**确定**的终态。
    ///
    /// 每个分页到达时都已**逐包 upsert 入库**，所以少收条目不等于数据全丢；
    /// 但会话若一直停在 `Receiving`，调用方只能永远报"同步进行中"，
    /// 前端无法判断这次同步到底结束没有。
    ///
    /// * 一页都没收到 → `Failed`（设备没响应）
    /// * 收到部分条目   → `Done`，并在 `error` 里说明"声明 N 条、实收 M 条"
    ///
    /// 返回 `true` 表示本次调用确实改写了状态。
    pub fn finalize_partial(&mut self, timeout_secs: u64) -> bool {
        if !matches!(self.state, SyncState::Waiting | SyncState::Receiving) {
            return false;
        }
        if self.received_num == 0 {
            self.state = SyncState::Failed;
            self.error = Some(format!("设备在 {timeout_secs} 秒内未返回任何目录分页"));
        } else {
            self.state = SyncState::Done;
            self.error = Some(format!(
                "设备声明 {} 个目录条目、实收 {} 个；各分页已逐包入库，目录可能不完整",
                self.total_num, self.received_items
            ));
        }
        true
    }

    /// 标记同步失败
    pub fn set_failed(&mut self, err: String) {
        self.state = SyncState::Failed;
        self.error = Some(err);
    }

    /// 从 XML 提取标签值
    fn extract_tag(xml: &str, tag: &str) -> Option<String> {
        let start_tag = format!("<{}>", tag);
        let end_tag = format!("</{}>", tag);
        let start_pos = xml.find(&start_tag)?;
        let end_pos = xml[start_pos..].find(&end_tag)?;
        Some(xml[start_pos + start_tag.len()..start_pos + end_pos].to_string())
    }
}

/// Catalog 同步管理器
pub struct CatalogSyncManager {
    /// 按 device_id 索引的同步会话
    sessions: Arc<DashMap<String, CatalogSyncSession>>,
    /// 数据库连接池
    pool: Pool,
}

impl CatalogSyncManager {
    pub fn new(pool: Pool) -> Self {
        Self {
            sessions: Arc::new(DashMap::new()),
            pool,
        }
    }

    /// 开始一个新的 Catalog 查询会话
    pub fn start_sync(&self, device_id: &str, sn: u32) {
        let key = device_id.to_string();
        let session = CatalogSyncSession::new(device_id.to_string(), sn);
        self.sessions.insert(key, session);
        tracing::info!("Catalog sync started: device={} sn={}", device_id, sn);
    }

    /// Start an automatic query without replacing an in-flight manual query.
    pub fn try_start_automatic(&self, device_id: &str, sn: u32) -> bool {
        self.try_start_with_target(device_id, sn, None)
    }

    pub fn try_start_query(&self, device_id: &str, sn: u32, target: &str) -> bool {
        self.try_start_with_target(device_id, sn, Some(target))
    }

    fn try_start_with_target(&self, device_id: &str, sn: u32, target: Option<&str>) -> bool {
        use dashmap::mapref::entry::Entry;
        let mut session = CatalogSyncSession::new(device_id.to_string(), sn);
        session.expected_target = target.map(str::to_owned);
        match self.sessions.entry(device_id.to_string()) {
            Entry::Vacant(entry) => {
                entry.insert(session);
                true
            }
            Entry::Occupied(mut entry) => {
                if matches!(entry.get().state, SyncState::Waiting | SyncState::Receiving) {
                    return false;
                }
                entry.insert(session);
                true
            }
        }
    }

    /// Mark a failed send only if this is still the same query.
    pub fn fail_for_sn(&self, device_id: &str, sn: u32, error: String) {
        if let Some(mut session) = self.sessions.get_mut(device_id) {
            if session.sn == sn
                && matches!(session.state, SyncState::Waiting | SyncState::Receiving)
            {
                session.set_failed(error);
            }
        }
    }

    pub fn bind_query_transaction(
        &self,
        device_id: &str,
        sn: u32,
        call_id: &str,
        branch: &str,
        peer: std::net::SocketAddr,
    ) -> bool {
        let Some(mut session) = self.sessions.get_mut(device_id) else {
            return false;
        };
        if session.sn != sn || !matches!(session.state, SyncState::Waiting | SyncState::Receiving) {
            return false;
        }
        session.query_transaction = Some(QueryTransaction {
            call_id: call_id.to_string(),
            branch: branch.to_string(),
            peer,
        });
        true
    }

    pub fn reject_query_response(
        &self,
        call_id: &str,
        cseq: &str,
        branch: &str,
        peer: std::net::SocketAddr,
        status: u16,
    ) -> bool {
        if !(300..=699).contains(&status)
            || cseq.split_whitespace().collect::<Vec<_>>() != ["1", "MESSAGE"]
        {
            return false;
        }
        for mut entry in self.sessions.iter_mut() {
            let session = entry.value_mut();
            let matches = session
                .query_transaction
                .as_ref()
                .is_some_and(|tx| tx.call_id == call_id && tx.branch == branch && tx.peer == peer);
            if matches && matches!(session.state, SyncState::Waiting | SyncState::Receiving) {
                session.set_failed(format!("设备拒绝目录查询（SIP {status}）"));
                return true;
            }
        }
        false
    }

    /// 活跃查询存在时，拒绝上一代查询的响应；无查询会话的订阅推送仍可落库。
    pub fn is_stale_packet(&self, device_id: &str, xml: &str) -> bool {
        let Some(session) = self.sessions.get(device_id) else {
            return false;
        };
        if !matches!(session.state, SyncState::Waiting | SyncState::Receiving) {
            return false;
        }
        if let Some(expected) = &session.expected_target {
            return response_correlation(xml)
                .as_ref()
                .is_none_or(|(sn, target)| *sn != session.sn || target != expected);
        }
        crate::sip::gb28181::XmlParser::get_sn(xml).is_some_and(|sn| sn != session.sn)
    }

    /// 处理收到的 Catalog 分页包（来自 handle_message 或 handle_notify）
    /// 返回 true 表示收齐声明的条目并完成入库
    pub async fn handle_packet(&self, device_id: &str, xml: &str) -> Result<bool, String> {
        if self.is_stale_packet(device_id, xml) {
            return Ok(false);
        }
        let key = device_id.to_string();
        let packet_sn =
            CatalogSyncSession::extract_tag(xml, "SN").and_then(|s| s.parse::<u32>().ok());

        // 确保会话存在
        if !self.sessions.contains_key(&key) {
            self.start_sync(device_id, packet_sn.unwrap_or(1));
        } else if let (Some(sn), Some(session)) = (packet_sn, self.get_session(device_id)) {
            if sn != session.sn && matches!(session.state, SyncState::Done | SyncState::Failed) {
                self.start_sync(device_id, sn);
            }
        }

        let mut session = match self.sessions.get_mut(&key) {
            Some(s) => s,
            None => return Err("Session not found".to_string()),
        };
        if packet_sn.is_some_and(|sn| sn != session.sn) {
            tracing::warn!(
                "Ignoring stale Catalog packet: device={} expected_sn={} packet_sn={:?}",
                device_id,
                session.sn,
                packet_sn
            );
            return Ok(false);
        }

        // 追加分页数据
        let done = session.add_packet(xml);
        if !done {
            tracing::debug!(
                "Catalog sync progress: device={} items={}/{} packets={}",
                device_id,
                session.received_items,
                session.total_num,
                session.received_num
            );
            return Ok(false);
        }
        tracing::info!(
            "Catalog sync complete: device={} items={}/{} packets={}",
            device_id,
            session.received_items,
            session.total_num,
            session.received_num
        );
        // 写库期间**不持会话表的写锁**。DashMap 的分片锁是阻塞的：拿着它 await
        // 数据库时，同一分片上的任何读写（同一设备的另一个目录应答、9 秒后的超时
        // 收尾、同步状态查询）都会把各自的工作线程整个卡住，直到写库结束；连接池
        // 一紧张就是整片线程一起停住（2026-12-02 的一次全量端到端里后端就这样整体
        // 没了响应，见 OPEN_ISSUES B68）。这里克隆一份快照，先放锁再写库。
        let snapshot = session.clone();
        drop(session);
        match self.flush_to_db(&snapshot).await {
            Ok(count) => {
                tracing::info!(
                    "Catalog channels upserted: device={} count={}",
                    device_id,
                    count
                );
            }
            Err(e) => {
                tracing::error!("Catalog DB upsert failed: device={} err={}", device_id, e);
                // 放锁期间这一轮可能已经被新一轮查询替换：只给**同一轮**（同 SN）
                // 的会话标失败。
                if let Some(mut current) = self.sessions.get_mut(&key) {
                    if current.sn == snapshot.sn {
                        current.set_failed(e.clone());
                    }
                }
                return Err(e);
            }
        }

        Ok(done)
    }

    /// 将会话缓冲中的通道数据解析并写入 DB
    async fn flush_to_db(&self, session: &CatalogSyncSession) -> Result<i32, String> {
        let device_id = &session.device_id;
        let (_, channels) = crate::sip::gb28181::XmlParser::parse_catalog_channels(&session.buffer);
        let mut count = 0;

        for ch in channels {
            persist_catalog_item(&self.pool, device_id, &ch)
                .await
                .map_err(|e| e.to_string())?;

            count += 1;
        }

        Ok(count)
    }

    /// 超时收尾（见 [`CatalogSyncSession::finalize_partial`]）。
    pub fn finalize_partial(&self, device_id: &str, timeout_secs: u64) -> bool {
        match self.sessions.get_mut(device_id) {
            Some(mut s) => s.value_mut().finalize_partial(timeout_secs),
            None => false,
        }
    }

    pub fn finalize_partial_for_sn(&self, device_id: &str, sn: u32, timeout_secs: u64) -> bool {
        match self.sessions.get_mut(device_id) {
            Some(mut s) if s.sn == sn => s.value_mut().finalize_partial(timeout_secs),
            _ => false,
        }
    }

    /// 获取同步会话状态
    pub fn get_session(&self, device_id: &str) -> Option<CatalogSyncSession> {
        self.sessions.get(device_id).map(|r| r.value().clone())
    }

    /// 删除同步会话
    pub fn remove_session(&self, device_id: &str) {
        self.sessions.remove(device_id);
    }

    /// 取消设备所有同步会话
    pub fn cancel_all(&self) {
        self.sessions
            .retain(|_, s| s.state != SyncState::Waiting && s.state != SyncState::Receiving);
    }

    /// 获取当前所有活跃会话数
    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_completes_by_unique_items_not_packet_count() {
        let mut session = CatalogSyncSession::new("dev-1".to_string(), 8);
        let first = r#"<Response><SN>8</SN><SumNum>3</SumNum><DeviceList Num="2"><Item><DeviceID>ch-1</DeviceID><Name>A</Name></Item><Item><DeviceID>ch-2</DeviceID><Name>B</Name></Item></DeviceList></Response>"#;
        let second = r#"<Response><SN>8</SN><SumNum>3</SumNum><DeviceList Num="1"><Item><DeviceID>ch-3</DeviceID><Name>C</Name></Item></DeviceList></Response>"#;
        assert!(!session.add_packet(first));
        assert!(session.buffer.contains("</DeviceList>"));
        assert!(
            session.add_packet(second),
            "three items arrived in two unique pages"
        );
        assert_eq!(session.state, SyncState::Done);

        let mut duplicate = CatalogSyncSession::new("dev-1".to_string(), 9);
        let one = r#"<Response><SN>9</SN><SumNum>2</SumNum><DeviceList Num="1"><Item><DeviceID>ch-1</DeviceID><Name>A</Name></Item></DeviceList></Response>"#;
        assert!(!duplicate.add_packet(one));
        assert!(
            !duplicate.add_packet(one),
            "duplicate page must not complete sync"
        );
    }

    /// 设备声明 3 页却只发 1 页时，会话必须能被**确定性收尾**：
    /// 收到部分 → Done（并说明差异），一页没收到 → Failed。
    #[test]
    fn finalize_partial_makes_state_deterministic() {
        let mut sess = CatalogSyncSession::new("dev-1".to_string(), 1);
        let page = r#"<?xml version="1.0"?>
<Response><CmdType>Catalog</CmdType><SN>1</SN><SumNum>3</SumNum><Num>1</Num>
<DeviceList Num="1"><Item><DeviceID>ch-1</DeviceID><Name>c1</Name></Item></DeviceList></Response>"#;
        assert!(!sess.add_packet(page), "只收到 1/3 页，不该判定收齐");
        assert_eq!(sess.state, SyncState::Receiving);

        assert!(sess.finalize_partial(8), "应改写成终态");
        assert_eq!(sess.state, SyncState::Done);
        let err = sess.error.clone().unwrap();
        assert!(err.contains("声明 3 个目录条目、实收 1 个"), "{err}");
        // 已经收尾过就不再改写
        assert!(!sess.finalize_partial(8));

        // 一页都没收到 → Failed
        let mut none = CatalogSyncSession::new("dev-2".to_string(), 2);
        assert_eq!(none.state, SyncState::Waiting);
        assert!(none.finalize_partial(8));
        assert_eq!(none.state, SyncState::Failed);
        assert!(none.error.unwrap().contains("未返回任何目录分页"));
    }

    /// 管理器层面的收尾：`finalize_partial` 必须真的改写 map 里的会话状态。
    #[cfg(test)]
    #[tokio::test]
    async fn manager_finalize_partial_rewrites_session() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let mgr = CatalogSyncManager::new(pool);
        mgr.start_sync("dev-x", 7);
        let page = r#"<Response><CmdType>Catalog</CmdType><SN>7</SN><SumNum>9</SumNum><Num>1</Num>
<DeviceList Num="1"><Item><DeviceID>ch-1</DeviceID><Name>c1</Name></Item></DeviceList></Response>"#;
        mgr.handle_packet("dev-x", page).await.unwrap();
        let sess = mgr.get_session("dev-x").unwrap();
        assert_eq!(sess.received_num, 1);
        assert_eq!(sess.state, SyncState::Receiving);

        assert!(mgr.finalize_partial("dev-x", 8), "应收尾成功");
        let sess = mgr.get_session("dev-x").unwrap();
        assert_eq!(sess.state, SyncState::Done, "必须真的落成 Done");
        assert!(sess.error.unwrap().contains("声明 9 个目录条目、实收 1 个"));
        // 不存在的设备不做任何事
        assert!(!mgr.finalize_partial("nope", 8));
    }

    #[tokio::test]
    async fn automatic_query_does_not_replace_active_sync() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let mgr = CatalogSyncManager::new(pool);
        assert!(mgr.try_start_automatic("dev", 11));
        assert!(!mgr.try_start_automatic("dev", 12));
        assert_eq!(mgr.get_session("dev").unwrap().sn, 11);
        mgr.start_sync("dev", 13);
        assert!(!mgr.try_start_automatic("dev", 14));
        assert_eq!(mgr.get_session("dev").unwrap().sn, 13);
    }

    #[tokio::test]
    async fn targeted_catalog_ignores_wrong_response_target() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let manager = CatalogSyncManager::new(pool);
        assert!(manager.try_start_query("source", 77, "3402"));
        let wrong = "<Response><CmdType>Catalog</CmdType><SN>77</SN><DeviceID>3403</DeviceID><SumNum>0</SumNum><DeviceList Num=\"0\"></DeviceList></Response>";
        assert!(manager.is_stale_packet("source", wrong));
        assert!(!manager.handle_packet("source", wrong).await.unwrap());
        let missing_sn = "<Response><CmdType>Catalog</CmdType><DeviceID>3402</DeviceID><SumNum>0</SumNum><DeviceList Num=\"0\"></DeviceList></Response>";
        assert!(manager.is_stale_packet("source", missing_sn));
        let nested_only = "<Response><SN>77</SN><SumNum>1</SumNum><DeviceList Num=\"1\"><Item><DeviceID>3402</DeviceID></Item></DeviceList></Response>";
        assert!(manager.is_stale_packet("source", nested_only));
        let repeated = "<Response><SN>77</SN><DeviceID>3402</DeviceID><DeviceID>3402</DeviceID><SumNum>0</SumNum><DeviceList Num=\"0\"></DeviceList></Response>";
        assert!(manager.is_stale_packet("source", repeated));
        assert_eq!(
            manager.get_session("source").unwrap().state,
            SyncState::Waiting
        );
        let correct = "<Response><CmdType>Catalog</CmdType><SN>77</SN><DeviceID>3402</DeviceID><SumNum>0</SumNum><DeviceList Num=\"0\"></DeviceList></Response>";
        assert!(!manager.is_stale_packet("source", correct));
        assert!(manager.handle_packet("source", correct).await.unwrap());
    }

    #[tokio::test]
    async fn sip_rejection_requires_matching_transaction_and_peer() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let mgr = CatalogSyncManager::new(pool);
        let peer = "127.0.0.1:5060".parse().unwrap();
        assert!(mgr.try_start_automatic("dev", 11));
        assert!(mgr.bind_query_transaction("dev", 11, "call-a", "branch-a", peer));
        for (call, cseq, branch, from, status) in [
            ("other", "1 MESSAGE", "branch-a", peer, 501),
            ("call-a", "2 MESSAGE", "branch-a", peer, 501),
            ("call-a", "1 MESSAGE", "other", peer, 501),
            (
                "call-a",
                "1 MESSAGE",
                "branch-a",
                "127.0.0.1:5061".parse().unwrap(),
                501,
            ),
            ("call-a", "1 MESSAGE", "branch-a", peer, 200),
        ] {
            assert!(!mgr.reject_query_response(call, cseq, branch, from, status));
        }
        assert_eq!(mgr.get_session("dev").unwrap().state, SyncState::Waiting);
        assert!(mgr.reject_query_response("call-a", "1 MESSAGE", "branch-a", peer, 501));
        let failed = mgr.get_session("dev").unwrap();
        assert_eq!(failed.state, SyncState::Failed);
        assert!(failed.error.unwrap().contains("501"));
        assert!(mgr.try_start_automatic("dev", 12));
        assert!(!mgr.reject_query_response("call-a", "1 MESSAGE", "branch-a", peer, 501));
        assert_eq!(mgr.get_session("dev").unwrap().state, SyncState::Waiting);
    }

    #[tokio::test]
    async fn old_query_failure_and_timeout_do_not_affect_new_session() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let mgr = CatalogSyncManager::new(pool);
        assert!(mgr.try_start_automatic("dev", 11));
        mgr.fail_for_sn("dev", 12, "stale".into());
        assert_eq!(mgr.get_session("dev").unwrap().state, SyncState::Waiting);
        mgr.fail_for_sn("dev", 11, "send failed".into());
        assert_eq!(mgr.get_session("dev").unwrap().state, SyncState::Failed);
        assert!(mgr.try_start_automatic("dev", 12));
        assert!(!mgr.finalize_partial_for_sn("dev", 11, 8));
        assert_eq!(mgr.get_session("dev").unwrap().state, SyncState::Waiting);
    }

    #[cfg(test)]
    #[tokio::test]
    async fn manager_ignores_catalog_packet_from_previous_sn() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let manager = CatalogSyncManager::new(pool);
        manager.start_sync("dev-x", 10);
        let stale = r#"<Response><SN>9</SN><SumNum>1</SumNum><DeviceList Num="1"><Item><DeviceID>old</DeviceID><Name>Old</Name></Item></DeviceList></Response>"#;
        assert!(manager.is_stale_packet("dev-x", stale));
        assert!(!manager.handle_packet("dev-x", stale).await.unwrap());
        let session = manager.get_session("dev-x").unwrap();
        assert_eq!(session.state, SyncState::Waiting);
        assert_eq!(session.received_num, 0);
        assert_eq!(session.received_items, 0);
        assert!(manager.finalize_partial("dev-x", 8));
        let next = r#"<Response><SN>11</SN><SumNum>2</SumNum><DeviceList Num="1"><Item><DeviceID>new</DeviceID><Name>New</Name></Item></DeviceList></Response>"#;
        assert!(!manager.is_stale_packet("dev-x", next));
        assert!(!manager.handle_packet("dev-x", next).await.unwrap());
        let session = manager.get_session("dev-x").unwrap();
        assert_eq!(session.sn, 11);
        assert_eq!(session.state, SyncState::Receiving);
        assert_eq!(session.received_items, 1);
    }

    #[test]
    fn test_catalog_sync_two_packets() {
        let _session = CatalogSyncSession::new("34020000001320000001".to_string(), 1);

        let page1 = r#"<?xml version="1.0"?>
<Response>
<CmdType>Catalog</CmdType>
<SN>1</SN>
<DeviceID>34020000001320000001</DeviceID>
<SumNum>4</SumNum>
<Num>2</Num>
<DeviceList>
<Item><DeviceID>34020000001320000001001</DeviceID><Name>Cam001</Name><Status>ON</Status></Item>
<Item><DeviceID>34020000001320000001002</DeviceID><Name>Cam002</Name><Status>ON</Status></Item>
</DeviceList>
</Response>"#;

        let page2 = r#"<?xml version="1.0"?>
<Response>
<SumNum>4</SumNum>
<Num>1</Num>
<DeviceList>
<Item><DeviceID>34020000001320000001003</DeviceID><Name>Cam003</Name><Status>OFF</Status></Item>
</DeviceList>
</Response>"#;

        let page3 = r#"<?xml version="1.0"?>
<DeviceList>
<Item><DeviceID>34020000001320000001004</DeviceID><Name>Cam004</Name><Status>ON</Status></Item>
</DeviceList>
</Response>"#;

        // 两个独立 DashMap 引用模拟两包场景
        let mut s = CatalogSyncSession::new("dev1".to_string(), 1);
        assert_eq!(s.state, SyncState::Waiting);

        let done1 = s.add_packet(page1);
        assert!(!done1);
        assert_eq!(s.total_num, 4);
        assert_eq!(s.received_num, 1);
        assert_eq!(s.state, SyncState::Receiving);

        let done2 = s.add_packet(page2);
        assert!(!done2);
        assert_eq!(s.received_num, 2);
        assert_eq!(s.state, SyncState::Receiving);

        let done3 = s.add_packet(page3);
        assert!(done3);
        assert_eq!(s.received_num, 3);
        assert_eq!(s.state, SyncState::Done);
    }

    #[test]
    fn test_catalog_sync_single_packet() {
        let mut s = CatalogSyncSession::new("dev1".to_string(), 1);
        let single = r#"<?xml version="1.0"?>
<Response>
<SumNum>1</SumNum>
<Num>1</Num>
<DeviceList><Item><DeviceID>ch1</DeviceID><Name>Ch-1</Name></Item></DeviceList>
</Response>"#;

        let done = s.add_packet(single);
        assert!(done);
        assert_eq!(s.state, SyncState::Done);
    }

    #[test]
    fn test_sync_session_failed() {
        let mut s = CatalogSyncSession::new("dev1".to_string(), 1);
        s.set_failed("Network error".to_string());
        assert_eq!(s.state, SyncState::Failed);
        assert_eq!(s.error.as_deref(), Some("Network error"));
    }

    fn one_channel_page(sn: u32) -> String {
        format!(
            r#"<Response><CmdType>Catalog</CmdType><SN>{sn}</SN><DeviceID>dev</DeviceID><SumNum>1</SumNum><DeviceList Num="1"><Item><DeviceID>ch-1</DeviceID><Name>c1</Name></Item></DeviceList></Response>"#
        )
    }

    /// 写库期间不能拿着会话表的写锁 await。DashMap 的分片锁是阻塞的：同一分片上的读
    /// （同一设备的另一个目录应答、超时收尾、同步状态查询）会把工作线程整个卡住，
    /// 直到写库结束。这里把唯一的数据库连接占住，让写库等在取连接上，同时从另一个
    /// 任务读会话——必须马上读到，而不是等写库结束。
    ///
    /// 读会话不能放在测试线程上做：旧实现里这一步会连测试线程一起卡住，
    /// 所以读放在另一个任务里，用超时来判定。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_session_stays_readable_while_the_flush_waits_for_a_connection() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let crate::db::Pool::Sqlite(sqlite) = &pool else {
            panic!("the test pool is SQLite");
        };
        let held = sqlite.acquire().await.expect("the only connection");

        let manager = std::sync::Arc::new(CatalogSyncManager::new(pool));
        manager.start_sync("dev", 5);
        let flushing = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.handle_packet("dev", &one_channel_page(5)).await })
        };
        // 写库走到「取连接」之前没有任何让出点：给它一点时间确实等在那里
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!flushing.is_finished(), "前提：写库在等连接");

        let reader = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.get_session("dev") })
        };
        let read = tokio::time::timeout(std::time::Duration::from_secs(2), reader).await;
        let session = read
            .expect("读会话被写库卡住了：写库拿着会话表的锁在等数据库连接")
            .expect("the reader task panics");
        assert_eq!(session.map(|s| s.sn), Some(5));
        assert!(!flushing.is_finished(), "此刻写库仍在等连接");

        drop(held);
        assert!(flushing.await.unwrap().unwrap());
        assert!(matches!(
            manager.get_session("dev").map(|s| s.state),
            Some(SyncState::Done)
        ));
    }

    /// 放锁写库期间，这一轮可能已经被新一轮查询替换：写库失败只给**同一轮**
    /// （同 SN）的会话标失败；没有新一轮时照常标。
    #[tokio::test]
    async fn a_failed_flush_marks_only_its_own_round() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let crate::db::Pool::Sqlite(sqlite) = &pool else {
            panic!("the test pool is SQLite");
        };
        let mut held = sqlite.acquire().await.expect("the only connection");
        // 让写库必然失败：通道表不在了
        sqlx::query("DROP TABLE gb_device_channel")
            .execute(&mut *held)
            .await
            .unwrap();

        let manager = std::sync::Arc::new(CatalogSyncManager::new(pool));
        manager.start_sync("dev", 5);
        let flushing = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.handle_packet("dev", &one_channel_page(5)).await })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !manager
            .get_session("dev")
            .is_some_and(|s| s.state == SyncState::Done)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the flush never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // 旧的一轮还在写库，新一轮已经开始
        manager.start_sync("dev", 6);
        drop(held);
        assert!(flushing.await.unwrap().is_err(), "通道表没了，写库必须失败");
        let current = manager
            .get_session("dev")
            .expect("the new round keeps its session");
        assert_eq!((current.sn, current.state), (6, SyncState::Waiting));

        // 没有新一轮时，失败的那一轮照常标失败
        manager.start_sync("dev", 7);
        assert!(manager
            .handle_packet("dev", &one_channel_page(7))
            .await
            .is_err());
        let current = manager
            .get_session("dev")
            .expect("the failed round keeps its session");
        assert_eq!((current.sn, current.state), (7, SyncState::Failed));
    }
}
