// ! DeviceCommander — 设备命令→响应 完整生命周期
//!
//! 在 PendingRequestManager 基础上，为每种设备查询类型提供：
//! 1. 构造 SIP MESSAGE 查询 XML
//! 2. 注册 PendingRequest
//! 3. 通过 SipServer 发送
//! 4. 等待响应（超时）
//! 5. 解析结构化结果返回
//!
//! 与 PendingRequestManager 的区别：
//! - PendingRequestManager 是底层双向索引
//! - DeviceCommander 是业务层：知道如何 build xml / 如何解析结果 / 如何构造超时错误

use std::sync::Arc;

use crate::sip::gb28181::pending_request::PendingRequest;
use crate::sip::gb28181::PendingCmdType;
use crate::sip::gb28181::PendingRequestManager;
use crate::sip::gb28181::QueryResult;

/// 设备查询配置
#[derive(Debug, Clone)]
pub struct QueryOptions {
    /// 自定义超时秒数（默认 10s）
    pub timeout_secs: u64,
    /// 是否等待设备确认响应（有些命令 fire-and-forget）
    pub wait_response: bool,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            timeout_secs: 10,
            wait_response: true,
        }
    }
}

/// 设备查询结果
#[derive(Debug)]
pub enum DeviceQueryResult {
    /// 查询成功，返回解析结果
    Ok(QueryResult),
    /// 超时无响应
    Timeout,
    /// 设备不在线或无注册地址
    DeviceOffline,
    /// 其他错误
    Error(String),
}

/// 设备命令发送器（业务层，封装 PendingRequest 使用）
pub struct DeviceCommander {
    pending: Arc<PendingRequestManager>,
}

impl DeviceCommander {
    pub fn new(pending: Arc<PendingRequestManager>) -> Self {
        Self { pending }
    }

    /// 查询设备基本信息（DeviceInfo）
    pub fn query_device_info(&self, device_id: &str, sn: u32) -> PendingRequest {
        let call_id = format!("di_{}_{}", device_id, sn);
        self.pending
            .register(device_id, sn, PendingCmdType::DeviceInfo, &call_id, None)
    }

    /// 查询设备运行状态（DeviceStatus）
    pub fn query_device_status(&self, device_id: &str, sn: u32) -> PendingRequest {
        let call_id = format!("ds_{}_{}", device_id, sn);
        self.pending
            .register(device_id, sn, PendingCmdType::DeviceStatus, &call_id, None)
    }

    /// 查询设备配置参数（ConfigDownload）
    #[allow(unused_variables)]
    pub fn query_device_config(
        &self,
        device_id: &str,
        sn: u32,
        config_type: &str,
    ) -> PendingRequest {
        let call_id = format!("dc_{}_{}", device_id, sn);
        self.pending
            .register(device_id, sn, PendingCmdType::DeviceConfig, &call_id, None)
    }

    /// 查询录像信息（RecordInfo）
    pub fn query_record_info(&self, device_id: &str, sn: u32) -> PendingRequest {
        let call_id = format!("ri_{}_{}", device_id, sn);
        self.pending
            .register(device_id, sn, PendingCmdType::RecordInfo, &call_id, None)
    }

    /// 解析 DeviceInfo 响应 XML
    pub fn parse_device_info(&self, xml: &str) -> DeviceInfoResult {
        if query_was_rejected(xml) {
            return DeviceInfoResult::ParseError("device rejected query".to_string());
        }
        let result = self.pending.parse_response(PendingCmdType::DeviceInfo, xml);
        match result {
            QueryResult::DeviceInfo(info) => DeviceInfoResult::Ok(DeviceInfoData {
                device_name: info.device_name,
                manufacturer: info.manufacturer,
                model: info.model,
                firmware: info.firmware,
                channel_count: info.channel_count,
                serial_number: info.serial_number,
            }),
            QueryResult::Raw(raw) => DeviceInfoResult::ParseError(raw),
            _ => DeviceInfoResult::ParseError(xml.to_string()),
        }
    }

    /// 解析 DeviceStatus 响应 XML
    pub fn parse_device_status(&self, xml: &str) -> DeviceStatusResult {
        if query_was_rejected(xml) {
            return DeviceStatusResult::ParseError("device rejected query".to_string());
        }
        let result = self
            .pending
            .parse_response(PendingCmdType::DeviceStatus, xml);
        match result {
            QueryResult::DeviceStatus(status) => DeviceStatusResult::Ok(DeviceStatusData {
                online: status.online,
                encode: status.encode,
                record: status.record,
                status: status.status,
                reason: status.reason,
                device_time: status.device_time,
                encode_channel_count: status.encode_channel_count,
                decode_channel_count: status.decode_channel_count,
                record_channel_count: status.record_channel_count,
                storage_total: status.storage_space.as_ref().and_then(|s| s.total),
                storage_remain: status.storage_space.as_ref().and_then(|s| s.remain),
            }),
            QueryResult::Raw(raw) => DeviceStatusResult::ParseError(raw),
            _ => DeviceStatusResult::ParseError(xml.to_string()),
        }
    }

    /// 查询设备后是否还有等待中的请求（用于检测超时）
    pub fn has_pending_for(&self, device_id: &str) -> bool {
        self.pending.has_pending_for_device(device_id)
    }

    /// 取消设备的所有等待请求（设备注销时调用）
    pub fn cancel_all_for_device(&self, device_id: &str) -> usize {
        self.pending.cancel_all_for_device(device_id)
    }

    /// 当前等待中的请求数量
    pub fn pending_count(&self) -> usize {
        self.pending.pending_count()
    }

    /// 等待中的请求表。`ResponseRouter` 按设备、SN、命令类型完成等待项时要用
    /// **同一个**实例（`handle_message` 里与本 commander 共用的就是它）。
    /// 只有测试直接拿它（`SipServer` 自己持有同一份），生产代码不走这里。
    #[cfg(test)]
    pub(crate) fn pending_requests(&self) -> Arc<PendingRequestManager> {
        self.pending.clone()
    }

    /// 下发失败时立即移除请求，避免后到回执命中旧等待项。
    pub fn cancel_pending(&self, req: &PendingRequest) -> bool {
        self.pending.cancel(&req.call_id)
    }

    // ========================================================================
    // Phase 2.1: await 响应版本（基于 register_with_receiver）
    //
    // 调用方使用：
    //   let cmd = ...;
    //   let (req, rx) = cmd.register_device_info_with_receiver(device_id, sn);
    //   send_query_via_sip_server(...);  // 调用方自己发送 SIP MESSAGE
    //   match cmd.await_response(req, rx, 15).await {
    //       Ok(xml) => cmd.parse_device_info(&xml),
    //       Err(Timeout) => DeviceOffline,
    //   }
    // ========================================================================

    /// 注册 DeviceInfo 查询并保留 receiver
    pub fn register_device_info_with_receiver(
        &self,
        device_id: &str,
        sn: u32,
    ) -> (PendingRequest, tokio::sync::oneshot::Receiver<String>) {
        let call_id = format!("di_{}_{}", device_id, sn);
        self.pending.register_with_receiver(
            device_id,
            sn,
            PendingCmdType::DeviceInfo,
            &call_id,
            Some(30),
        )
    }

    /// 注册 DeviceStatus 查询并保留 receiver
    pub fn register_device_status_with_receiver(
        &self,
        device_id: &str,
        sn: u32,
    ) -> (PendingRequest, tokio::sync::oneshot::Receiver<String>) {
        let call_id = format!("ds_{}_{}", device_id, sn);
        self.pending.register_with_receiver(
            device_id,
            sn,
            PendingCmdType::DeviceStatus,
            &call_id,
            Some(30),
        )
    }

    /// Register a channel query against its owning SIP device and exact target.
    pub fn register_channel_query_with_receiver(
        &self,
        device_id: &str,
        target_id: &str,
        sn: u32,
        cmd_type: PendingCmdType,
    ) -> (PendingRequest, tokio::sync::oneshot::Receiver<String>) {
        let call_id = format!("channel_{device_id}_{sn}");
        self.pending.register_with_receiver_for_target(
            device_id,
            sn,
            cmd_type,
            &call_id,
            Some(30),
            target_id,
        )
    }

    /// 注册 DeviceConfig 查询并保留 receiver
    pub fn register_device_config_with_receiver(
        &self,
        device_id: &str,
        sn: u32,
    ) -> (PendingRequest, tokio::sync::oneshot::Receiver<String>) {
        let call_id = format!("dc_{}_{}", device_id, sn);
        self.pending.register_with_receiver(
            device_id,
            sn,
            PendingCmdType::DeviceConfig,
            &call_id,
            Some(15),
        )
    }

    /// 注册 MobilePosition 查询并保留 receiver（`/api/position/realtime/:deviceId`）。
    ///
    /// GB/T 28181 A.2.4.3：设备对「移动位置查询」的应答是一份带
    /// `<Longitude>/<Latitude>/<Speed>/<Direction>` 的 MESSAGE。响应路由
    /// （`PendingResponseRouter::route_message_response`）已支持
    /// `CmdType=MobilePosition`，这里只需按同样的 call_id 规约注册。
    pub fn register_mobile_position_with_receiver(
        &self,
        device_id: &str,
        sn: u32,
    ) -> (PendingRequest, tokio::sync::oneshot::Receiver<String>) {
        let call_id = format!("mp_{}_{}", device_id, sn);
        self.pending.register_with_receiver(
            device_id,
            sn,
            PendingCmdType::MobilePosition,
            &call_id,
            None,
        )
    }

    /// 注册设备报警查询（`<Query><CmdType>Alarm</CmdType>`）并保留 receiver。
    ///
    /// 与其它查询一样，SN 必须"登记即所发"：设备应答里回显的 SN 是
    /// Call-ID 不一致时唯一的关联依据。
    pub fn register_alarm_query_with_receiver(
        &self,
        device_id: &str,
        sn: u32,
    ) -> (PendingRequest, tokio::sync::oneshot::Receiver<String>) {
        let call_id = format!("al_{}_{}", device_id, sn);
        self.pending.register_with_receiver(
            device_id,
            sn,
            PendingCmdType::Alarm,
            &call_id,
            Some(15),
        )
    }

    /// 等待 receiver 响应（带超时）
    pub async fn await_response(
        &self,
        req: PendingRequest,
        rx: tokio::sync::oneshot::Receiver<String>,
        timeout_secs: u64,
    ) -> Result<String, DeviceQueryResult> {
        let result =
            match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx).await {
                Ok(Ok(xml)) => Ok(xml),
                Ok(Err(_recv_cancelled)) => Err(DeviceQueryResult::Timeout),
                Err(_elapsed) => Err(DeviceQueryResult::Timeout),
            };
        if result.is_err() {
            self.cancel_pending(&req);
        }
        result
    }

    /// 一站式：注册 + 等待 + 解析 DeviceInfo
    /// 配合 SipServer.send_device_info_query 一起使用
    pub async fn query_device_info_and_parse(
        &self,
        device_id: &str,
        sn: u32,
        send_fn: impl std::future::Future<Output = Result<(), String>>,
        timeout_secs: u64,
    ) -> DeviceInfoResult {
        let (req, rx) = self.register_device_info_with_receiver(device_id, sn);
        if let Err(e) = send_fn.await {
            self.cancel_pending(&req);
            return DeviceInfoResult::ParseError(format!("send failed: {}", e));
        }
        match self.await_response(req, rx, timeout_secs).await {
            Ok(xml) => self.parse_device_info(&xml),
            Err(DeviceQueryResult::Timeout) => DeviceInfoResult::ParseError("timeout".to_string()),
            Err(_) => DeviceInfoResult::ParseError("error".to_string()),
        }
    }

    /// 一站式：注册 + 等待 + 解析 DeviceStatus
    pub async fn query_device_status_and_parse(
        &self,
        device_id: &str,
        sn: u32,
        send_fn: impl std::future::Future<Output = Result<(), String>>,
        timeout_secs: u64,
    ) -> DeviceStatusResult {
        let (req, rx) = self.register_device_status_with_receiver(device_id, sn);
        if let Err(e) = send_fn.await {
            self.cancel_pending(&req);
            return DeviceStatusResult::ParseError(format!("send failed: {}", e));
        }
        match self.await_response(req, rx, timeout_secs).await {
            Ok(xml) => self.parse_device_status(&xml),
            Err(DeviceQueryResult::Timeout) => {
                DeviceStatusResult::ParseError("timeout".to_string())
            }
            Err(_) => DeviceStatusResult::ParseError("error".to_string()),
        }
    }
}

// Preserve compatibility with older devices that omit Result, while treating an
// explicit failure as a query error. Status=ERROR is a valid device state.
fn query_was_rejected(xml: &str) -> bool {
    crate::sip::gb28181::xml_parser::XmlParser::find_first_element(xml, "Result")
        .is_some_and(|result| result.trim() != "OK")
}

// ---------------------------------------------------------------------------
// 解析结果结构（对外暴露的干净类型，不泄露内部实现）
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum DeviceInfoResult {
    Ok(DeviceInfoData),
    ParseError(String),
}

#[derive(Debug)]
pub enum DeviceStatusResult {
    Ok(DeviceStatusData),
    ParseError(String),
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceInfoData {
    pub device_name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub channel_count: Option<i32>,
    pub serial_number: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceStatusData {
    pub reason: Option<String>,
    pub online: Option<String>,
    pub encode: Option<String>,
    pub record: Option<String>,
    pub status: Option<String>,
    pub device_time: Option<String>,
    pub encode_channel_count: Option<i32>,
    pub decode_channel_count: Option<i32>,
    pub record_channel_count: Option<i32>,
    pub storage_total: Option<i64>,
    pub storage_remain: Option<i64>,
}

// ---------------------------------------------------------------------------
// Re-export for internal use
// ---------------------------------------------------------------------------
pub use crate::sip::gb28181::device_query::{DeviceInfoResponse, DeviceStatusResponse};

#[cfg(test)]
mod tests {
    use super::*;

    fn make_commander() -> DeviceCommander {
        DeviceCommander::new(Arc::new(PendingRequestManager::new()))
    }

    #[test]
    fn test_register_and_parse_device_info() {
        let cmd = make_commander();
        let _req = cmd.query_device_info("34020000001320000001", 100);
        assert_eq!(cmd.pending_count(), 1);
        assert!(cmd.has_pending_for("34020000001320000001"));

        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>DeviceInfo</CmdType>
<SN>100</SN>
<DeviceID>34020000001320000001</DeviceID>
<DeviceName>FrontDoorCam</DeviceName>
<Manufacturer>Dahua</Manufacturer>
<Model>IPC-HDW-4431C</Model>
<FirmwareVersion>V5.1.0</FirmwareVersion>
<Channel>4</Channel>
</Response>"#;

        let result = cmd.parse_device_info(xml);
        match result {
            DeviceInfoResult::Ok(data) => {
                assert_eq!(data.device_name.as_deref(), Some("FrontDoorCam"));
                assert_eq!(data.manufacturer.as_deref(), Some("Dahua"));
                assert_eq!(data.channel_count, Some(4));
            }
            _ => panic!("Expected Ok"),
        }
    }

    #[test]
    fn test_register_and_parse_device_status() {
        let cmd = make_commander();
        cmd.query_device_status("34020000001320000001", 101);

        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>DeviceStatus</CmdType>
<SN>101</SN>
<DeviceID>34020000001320000001</DeviceID>
<Online>ONLINE</Online>
<Status>OK</Status>
<Record>OFF</Record>
<DeviceTime>2026-01-01T12:00:00</DeviceTime>
<EncodeChannel>4</EncodeChannel>
<RecordChannel>2</RecordChannel>
</Response>"#;

        let result = cmd.parse_device_status(xml);
        match result {
            DeviceStatusResult::Ok(data) => {
                assert_eq!(data.online.as_deref(), Some("ONLINE"));
                assert_eq!(data.status.as_deref(), Some("OK"));
                assert_eq!(data.record.as_deref(), Some("OFF"));
                assert_eq!(data.encode_channel_count, Some(4));
                assert_eq!(data.record_channel_count, Some(2));
            }
            _ => panic!("Expected Ok"),
        }
    }

    #[test]
    fn device_query_explicit_failure_is_not_success() {
        let cmd = make_commander();
        let info = "<Response><CmdType>DeviceInfo</CmdType><Result>ERROR</Result></Response>";
        let status = "<Response><CmdType>DeviceStatus</CmdType><Result>ERROR</Result></Response>";
        assert!(matches!(
            cmd.parse_device_info(info),
            DeviceInfoResult::ParseError(_)
        ));
        assert!(matches!(
            cmd.parse_device_status(status),
            DeviceStatusResult::ParseError(_)
        ));
        let unhealthy = "<Response><CmdType>DeviceStatus</CmdType><Result>OK</Result><Online>OFFLINE</Online><Status>ERROR</Status></Response>";
        match cmd.parse_device_status(unhealthy) {
            DeviceStatusResult::Ok(data) => {
                assert_eq!(data.online.as_deref(), Some("OFFLINE"));
                assert_eq!(data.status.as_deref(), Some("ERROR"));
            }
            other => panic!("valid fault status was rejected: {:?}", other),
        }
    }

    #[test]
    fn test_cancel_all_on_unregister() {
        let cmd = make_commander();
        cmd.query_device_info("34020000001110000001", 1);
        cmd.query_device_status("34020000001110000001", 2);
        cmd.query_device_info("34020000002220000002", 1);
        assert_eq!(cmd.pending_count(), 3);

        let cancelled = cmd.cancel_all_for_device("34020000001110000001");
        assert_eq!(cancelled, 2);
        assert_eq!(cmd.pending_count(), 1);
        assert!(!cmd.has_pending_for("34020000001110000001"));
        assert!(cmd.has_pending_for("34020000002220000002"));
    }

    /// register_with_receiver → 上游完成 → oneshot 收到原始 XML
    /// 端到端测试设备查询 / P1 修复所依赖的"等待 SIP 响应"通路
    #[tokio::test]
    async fn test_register_with_receiver_resolves_on_complete() {
        let mgr = Arc::new(PendingRequestManager::new());
        let cmd = DeviceCommander::new(mgr.clone());

        let (_req, rx) = cmd.register_device_info_with_receiver("34020000001320000001", 200);
        assert_eq!(cmd.pending_count(), 1);

        // 模拟 SIP MESSAGE 响应到达（PendingRequestManager::complete 会调用 oneshot）
        let response_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
<CmdType>DeviceInfo</CmdType><SN>200</SN><DeviceID>34020000001320000001</DeviceID>
<DeviceName>Cam-A</DeviceName><Manufacturer>Hikvision</Manufacturer><Model>DS-2CD</Model>
<Channel>2</Channel>
</Response>"#;
        let returned = mgr.complete("di_34020000001320000001_200", response_xml);
        assert!(returned.is_some(), "complete 应返回原始 XML");

        // 收 oneshot
        let xml = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
            .await
            .expect("不应超时")
            .expect("oneshot 不应被取消");
        assert!(xml.contains("<DeviceName>Cam-A</DeviceName>"));
        assert!(xml.contains("<Channel>2</Channel>"));
    }

    /// 设备无响应：await_response 应返回 DeviceQueryResult::Timeout
    /// 验证 P1 实装中 15s 超时分支所依赖的 API
    #[tokio::test]
    async fn test_await_response_returns_timeout_when_no_reply() {
        let cmd = make_commander();
        let (_req, rx) = cmd.register_device_info_with_receiver("34020000001320000002", 201);

        // 用 0.2s 超时替代真实 15s，加快测试
        match cmd.await_response(_req, rx, 0).await {
            Err(DeviceQueryResult::Timeout) => {} // 预期
            other => panic!("预期 Timeout，实际 {:?}", other),
        }
        assert_eq!(
            cmd.pending_count(),
            0,
            "超时后不应保留可被迟到回执命中的 pending"
        );
    }

    #[test]
    fn config_pending_lives_for_the_full_wait_and_can_be_cancelled() {
        let cmd = make_commander();
        let (req, _rx) = cmd.register_device_config_with_receiver("device-a", 42);
        assert_eq!(req.timeout_secs, 15);
        assert_eq!(cmd.pending_count(), 1);
        assert!(cmd.cancel_pending(&req));
        assert_eq!(cmd.pending_count(), 0);
    }

    /// query_device_info_and_parse：注册 → 发送 → 完成 → 解析，整链路
    /// 验证 P1 实装的 device_info handler 端到端行为
    #[tokio::test]
    async fn test_query_device_info_and_parse_end_to_end() {
        let mgr = Arc::new(PendingRequestManager::new());
        let cmd = DeviceCommander::new(mgr.clone());

        // 在另一个 task 中"模拟设备响应"：等 send 触发后 50ms 调用 complete
        let mgr_for_reply = mgr.clone();
        let reply_task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            mgr_for_reply.complete(
                "di_34020000001320000003_202",
                r#"<?xml version="1.0"?>
<Response><CmdType>DeviceInfo</CmdType><SN>202</SN>
<DeviceID>34020000001320000003</DeviceID>
<DeviceName>Cam-B</DeviceName><Manufacturer>Uniview</Manufacturer><Channel>8</Channel>
</Response>"#,
            );
        });

        // 模拟发送：立即成功
        let result = cmd
            .query_device_info_and_parse("34020000001320000003", 202, async { Ok(()) }, 5)
            .await;

        match result {
            DeviceInfoResult::Ok(data) => {
                assert_eq!(data.device_name.as_deref(), Some("Cam-B"));
                assert_eq!(data.manufacturer.as_deref(), Some("Uniview"));
                assert_eq!(data.channel_count, Some(8));
            }
            other => panic!("预期 Ok，实际 {:?}", other),
        }
        reply_task.await.unwrap();
    }

    /// 设备发送失败：query_device_info_and_parse 应返回 ParseError
    #[tokio::test]
    async fn test_query_device_info_and_parse_send_failure() {
        let cmd = make_commander();
        let result = cmd
            .query_device_info_and_parse(
                "34020000001320000004",
                203,
                async { Err("network down".to_string()) },
                5,
            )
            .await;
        match result {
            DeviceInfoResult::ParseError(msg) => assert!(msg.contains("network down")),
            other => panic!("预期 ParseError，实际 {:?}", other),
        }
        assert_eq!(cmd.pending_count(), 0, "发送失败不能留下 pending");
    }

    /// 设备发送成功但超时：应返回 ParseError("timeout")
    #[tokio::test]
    async fn test_query_device_info_and_parse_timeout() {
        let cmd = make_commander();
        // 不调用 complete，触发 0s 超时
        let result = cmd
            .query_device_info_and_parse("34020000001320000005", 204, async { Ok(()) }, 0)
            .await;
        match result {
            DeviceInfoResult::ParseError(msg) => assert!(msg.contains("timeout")),
            other => panic!("预期 ParseError(timeout)，实际 {:?}", other),
        }
        assert_eq!(cmd.pending_count(), 0, "等待超时不能留下 pending");
    }
}
