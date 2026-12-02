//! 设备相关接口（增删改查、目录同步、传输模式、订阅、通道配置等）。
//!
//! 注：早期这里大量使用"返回固定 JSON 的兼容实现"，模块头也写着
//! "其余保持兼容空实现（后续可对接 SIP/ZLM）"。经 2026-09 的逐条核对，
//! 本模块**已无空实现**：每个 handler 要么真实落库、要么真的下发 SIP 信令
//! 或调用 ZLM，失败时如实返回错误。
//!
//! ## 角色定位 (Phase 2.5)
//!
//! 本模块部分 handler 已迁移到 `crate::handlers::device_control`：
//! - 报警订阅 (`/api/device/subscribe/alarm`) — 实际由 `device_control::subscribe_alarm` 处理
//! - 移动位置订阅 (`/api/device/subscribe/mobilePosition`) — 由 `device_control::subscribe_mobile_position`
//!
//! 仍有少量兼容路径（如 `/api/device/snap/:id`、`/api/device/record/control`）保留在本模块
//! 以保持前端兼容。

use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde::Deserialize;

use crate::db::{
    delete_device_cascade, get_channel_by_device_and_channel_id, get_device_by_device_id,
    insert_device, list_channels_by_parent, list_channels_for_device, update_channel_has_audio,
    update_channel_stream_identification, update_device,
    update_device_mobile_position_subscription, update_device_stream_mode, DeviceChannel,
};
use crate::error::{AppError, ErrorCode};
use crate::extract::JsonOrEnvelope;
use crate::response::ApiResult;
use crate::state::StreamStateRepository;
use crate::AppState;
use std::time::Duration;
use tokio::time::timeout;

/// GET /api/device/query/sync_status
/// 参数: deviceId - 设备ID (可选)
/// 返回: 同步状态信息
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct SyncStatusQuery {
    /// 设备国标 ID（可选；不传表示查全局同步状态）
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
}

/// 设备目录同步状态
#[utoipa::path(
    get,
    path = "/api/device/query/sync_status",
    tag = "device",
    operation_id = "device_query_sync_status",
    params(SyncStatusQuery),
    responses(
        (status = 200, description = "目录同步状态（活动订阅数 / 当前同步阶段 / 总条数等）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001",
             "status":"active","activeSubscriptions":1,
             "online":true,"streamMode":"UDP",
             "syncIng":true,"total":4,"current":0,
             "errorMsg":null,"message":"正在同步设备目录"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn sync_status(
    State(state): State<AppState>,
    Query(q): Query<SyncStatusQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let requested_device_id = q.device_id.unwrap_or_default();
    let db_device = if requested_device_id.is_empty() {
        None
    } else {
        get_device_by_device_id(&state.pool, &requested_device_id)
            .await
            .ok()
            .flatten()
    };

    if let Some(ref sip_server) = state.sip_server {
        let server = &*sip_server;
        // Avoid long waits that can cause deadlocks in the catalog subscription query
        let subscriptions = match timeout(
            Duration::from_millis(200),
            server.catalog_subscription_manager().get_all(),
        )
        .await
        {
            Ok(list) => list,
            Err(_) => {
                tracing::warn!("catalog_subscription_manager.get_all timed out");
                Vec::new()
            }
        };
        let active_count = subscriptions.len();
        // `total/current/errorMsg/syncIng` 是同步状态接口的固定键名，
        // 前端（含 legacy 的同步进度弹窗）靠它们算百分比并显示错误。
        // 此前这几个键一个都没有 → 进度条恒为 0/空。
        let total = db_device
            .as_ref()
            .and_then(|item| item.channel_count)
            .unwrap_or(0) as i64;
        let session = if requested_device_id.is_empty() {
            None
        } else {
            server
                .catalog_sync_manager()
                .get_session(&requested_device_id)
        };
        let syncing = session
            .as_ref()
            .map(|session| {
                matches!(
                    session.state,
                    crate::sip::gb28181::catalog_sync::SyncState::Waiting
                        | crate::sip::gb28181::catalog_sync::SyncState::Receiving
                )
            })
            .unwrap_or_else(|| requested_device_id.is_empty() && active_count > 0);
        let total = session
            .as_ref()
            .map(|s| i64::from(s.total_num))
            .unwrap_or(total);
        let current = session
            .as_ref()
            .map(|s| i64::from(s.received_items))
            .unwrap_or(if syncing { 0 } else { total });
        let error = session.as_ref().and_then(|s| s.error.clone());
        Json(ApiResult::success(serde_json::json!({
            "deviceId": if requested_device_id.is_empty() { serde_json::Value::Null } else { serde_json::json!(requested_device_id) },
            "status": if syncing { "active" } else { "idle" },
            "activeSubscriptions": active_count,
            "online": db_device.as_ref().and_then(|item| item.on_line).unwrap_or(false),
            "streamMode": db_device.as_ref().and_then(|item| item.stream_mode.clone()),
            "syncIng": syncing,
            "total": total,
            "current": current,
            "errorMsg": error,
            "message": if syncing { "正在同步设备目录" } else if error.is_some() { "目录同步未完成" } else { "同步完成" }
        })))
    } else {
        Json(ApiResult::success(serde_json::json!({
            "deviceId": if requested_device_id.is_empty() { serde_json::Value::Null } else { serde_json::json!(requested_device_id) },
            "status": "idle",
            "online": db_device.as_ref().and_then(|item| item.on_line).unwrap_or(false),
            "streamMode": db_device.as_ref().and_then(|item| item.stream_mode.clone()),
            "syncIng": false,
            "total": 0,
            "current": 0,
            "errorMsg": "SIP服务未初始化",
            "message": "SIP服务未初始化"
        })))
    }
}

/// DELETE /api/device/query/devices/{device_id}/delete
///
/// 级联删除一台设备（包含它的通道表行 + 进程内的延迟样本）。
#[utoipa::path(
    delete,
    path = "/api/device/query/devices/{device_id}/delete",
    tag = "device",
    operation_id = "device_query_device_delete",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "删除成功",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":null})),
        (status = 401, description = "未鉴权"),
        (status = 404, description = "设备不存在"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_delete(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Result<Json<ApiResult<()>>, AppError> {
    // OpenAPI 早就写着「404 设备不存在」，这里却无论删没删到都回成功。
    let affected = delete_device_cascade(&state.pool, &device_id).await?;
    crate::handlers::require_affected(affected, "设备", &device_id)?;
    // 连带清掉该设备的延迟样本：设备没了，注册表里的历史值再留着只会在
    // 同 ID 重新注册时冒充成"当前延迟"。
    crate::sip::gb28181::latency_registry().forget(&device_id);
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/device/query/devices/{device_id}/sync
/// 触发设备同步
/// 参数: device_id - 设备国标ID
/// 返回: 同步结果
///
/// 触发 SIP `Catalog` 目录查询并等待设备把分页发完（最多 8s），
/// 再统计入库的通道数 —— 不再只是「命令已发送」。
#[utoipa::path(
    get,
    path = "/api/device/query/devices/{device_id}/sync",
    tag = "device",
    operation_id = "device_query_device_sync",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "目录同步进度（waiting/receiving/done/failed + 已收包数/目录条目数/通道数）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","syncState":"done",
             "totalPackets":null,"receivedPackets":2,"totalChannels":4,"receivedChannels":4,"channelCount":4,
             "error":null,"message":"设备目录同步完成","code":0
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_sync(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Json<ApiResult<serde_json::Value>> {
    run_device_sync(state, device_id, None, None, None).await
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
pub struct CatalogTimeRange {
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub target_id: Option<String>,
}

fn valid_catalog_target(target: &str) -> bool {
    matches!(target.len(), 2 | 4 | 6 | 8 | 20) && target.bytes().all(|b| b.is_ascii_digit())
}

fn validate_catalog_time_range(start: Option<&str>, end: Option<&str>) -> Result<(), String> {
    let parse =
        |value: Option<&str>| -> Result<Option<chrono::DateTime<chrono::FixedOffset>>, String> {
            value
                .filter(|v| !v.is_empty())
                .map(|v| {
                    chrono::DateTime::parse_from_rfc3339(v)
                        .map_err(|_| "时间必须使用带时区的 ISO 8601 格式".to_string())
                })
                .transpose()
        };
    let (start, end) = (parse(start)?, parse(end)?);
    if let (Some(start), Some(end)) = (start, end) {
        if start > end {
            return Err("开始时间不能晚于结束时间".to_string());
        }
    }
    Ok(())
}

#[utoipa::path(
    get,
    path = "/api/device/query/devices/{device_id}/sync-range",
    tag = "device",
    operation_id = "device_catalog_sync_range",
    params(("device_id" = String, Path, description = "设备国标 ID"), CatalogTimeRange),
    responses((status = 200, description = "目录筛选同步状态"), (status = 401, description = "未鉴权"), (status = 403, description = "无权限")),
    security(("access_token" = [])),
)]
pub async fn device_sync_range(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(device_id): Path<String>,
    Query(range): Query<CatalogTimeRange>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let start = range
        .start_time
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let end = range
        .end_time
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let target = range
        .target_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if start.is_none() && end.is_none() && target.is_none() {
        return Err(AppError::business(
            ErrorCode::Error400,
            "至少提供查询目标或一个时间边界",
        ));
    }
    if target.is_some_and(|value| !valid_catalog_target(value)) {
        return Err(AppError::business(
            ErrorCode::Error400,
            "查询目标编号格式无效",
        ));
    }
    validate_catalog_time_range(start, end)
        .map_err(|msg| AppError::business(ErrorCode::Error400, msg))?;
    Ok(run_device_sync(state, device_id, target, start, end).await)
}

async fn run_device_sync(
    state: AppState,
    device_id: String,
    target: Option<&str>,
    start: Option<&str>,
    end: Option<&str>,
) -> Json<ApiResult<serde_json::Value>> {
    let filtered = target.is_some() || start.is_some() || end.is_some();
    tracing::info!("Device sync requested for: {}", device_id);

    if let Some(ref sip_server) = state.sip_server {
        let server = &*sip_server;
        if let Some(device) = server.device_manager().get(&device_id).await {
            if device.online {
                match server
                    .send_catalog_query_to_target(&device_id, target, start, end)
                    .await
                {
                    Ok(query_sn) => {
                        // 目录可能分多页返回（SumNum > 1），这里等设备把本次
                        // 同步（同一 device_id + sn）发完再回结果，最多等 8 秒。
                        // 此前只回一句「命令已发送」——前端拿不到任何同步结果，
                        // 也无从判断是否失败（设备若一直不回，界面永远停在"同步中"）。
                        let manager = server.catalog_sync_manager();
                        let deadline =
                            tokio::time::Instant::now() + std::time::Duration::from_secs(8);
                        let (
                            mut sync_state,
                            mut total,
                            mut received,
                            mut received_items,
                            mut error,
                        ) = ("waiting".to_string(), 0_i32, 0_i32, 0_i32, None::<String>);
                        loop {
                            if let Some(sess) = manager
                                .get_session(&device_id)
                                .filter(|sess| sess.sn == query_sn)
                            {
                                total = sess.total_num;
                                received = sess.received_num;
                                received_items = sess.received_items;
                                error = sess.error.clone();
                                sync_state = match sess.state {
                                    crate::sip::gb28181::SyncState::Waiting => "waiting",
                                    crate::sip::gb28181::SyncState::Receiving => "receiving",
                                    crate::sip::gb28181::SyncState::Done => "done",
                                    crate::sip::gb28181::SyncState::Failed => "failed",
                                }
                                .to_string();
                                if matches!(
                                    sess.state,
                                    crate::sip::gb28181::SyncState::Done
                                        | crate::sip::gb28181::SyncState::Failed
                                ) {
                                    break;
                                }
                            }
                            if tokio::time::Instant::now() >= deadline {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        }

                        // 超时后把会话**确定性收尾**：设备声明 SumNum 条目却未发齐
                        // （甚至一页都不发）时，会话不能永远停在 receiving ——
                        // 各分页已逐包入库，这里按"已完成（可能不完整）"或"失败"收尾，
                        // 并把差异写进 error，前端才判断得出结果。
                        if matches!(sync_state.as_str(), "waiting" | "receiving") {
                            manager.finalize_partial_for_sn(&device_id, query_sn, 8);
                            if let Some(sess) = manager
                                .get_session(&device_id)
                                .filter(|sess| sess.sn == query_sn)
                            {
                                total = sess.total_num;
                                received = sess.received_num;
                                received_items = sess.received_items;
                                error = sess.error.clone();
                                sync_state = match sess.state {
                                    crate::sip::gb28181::SyncState::Waiting => "waiting",
                                    crate::sip::gb28181::SyncState::Receiving => "receiving",
                                    crate::sip::gb28181::SyncState::Done => "done",
                                    crate::sip::gb28181::SyncState::Failed => "failed",
                                }
                                .to_string();
                            }
                        }

                        // 统计本次同步后该设备名下的通道数，便于前端直接展示结果
                        let channel_count =
                            crate::db::device::list_channels_for_device(&state.pool, &device_id)
                                .await
                                .map(|v| v.len())
                                .unwrap_or(0);

                        let message = match sync_state.as_str() {
                            "done" if error.is_some() => "设备目录同步完成（分页不完整，见 error）",
                            "done" => "设备目录同步完成",
                            "failed" => "设备目录同步失败",
                            "receiving" => "设备目录同步进行中（未在超时前收齐分页）",
                            _ => "已发送目录查询，设备尚未响应",
                        };

                        return Json(ApiResult::success(serde_json::json!({
                            "deviceId": device_id,
                            "targetId": target.unwrap_or(&device_id),
                            "sn": query_sn,
                            "mode": if filtered { "filtered" } else { "full" },
                            "syncState": sync_state,
                            "totalPackets": null,
                            "receivedPackets": received,
                            "totalChannels": total,
                            "receivedChannels": received_items,
                            "channelCount": channel_count,
                            "error": error,
                            "message": message,
                            "code": 0
                        })));
                    }
                    Err(e) => {
                        tracing::error!("Failed to send catalog query: {}", e);
                        return Json(ApiResult::error(&format!("发送同步命令失败: {}", e)));
                    }
                }
            } else {
                return Json(ApiResult::error("设备不在线"));
            }
        }
    }

    Json(ApiResult::error("设备未注册或SIP服务未初始化"))
}

/// POST /api/device/query/transport/{device_id}/{stream_mode}
/// 设置设备流传输模式
/// 参数: device_id - 设备ID, stream_mode - 流模式 (TCP/UDP/TCP-ACTIVE/TCP-PASSIVE)
/// 返回: 设置结果（同时更新 DB 并向设备下发 SIP Control/Transport 消息）
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct TransportResultQuery {
    /// 等待设备返回 DeviceControl Result，最长 5 秒
    #[serde(default, rename = "waitResult")]
    pub wait_result: bool,
}

#[utoipa::path(
    post,
    path = "/api/device/query/transport/{device_id}/{stream_mode}",
    tag = "device",
    operation_id = "device_query_device_transport",
    params(
        ("device_id" = String, Path, description = "设备国标 ID"),
        ("stream_mode" = String, Path, description = "目标传输模式（TCP/UDP/TCP-ACTIVE/TCP-PASSIVE；大小写不敏感）"),
        TransportResultQuery,
    ),
    responses(
        (status = 200, description = "DB 与 SIP 下发结果",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","streamMode":"TCP-ACTIVE",
             "updated":1,"sipSent":true,"sipError":null,
             "message":"设备流传输模式设置成功","code":0
         }})),
        (status = 400, description = "不支持的 stream_mode"),
        (status = 404, description = "设备不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_transport(
    State(state): State<AppState>,
    Path((device_id, stream_mode)): Path<(String, String)>,
    Query(options): Query<TransportResultQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let normalized_mode = stream_mode.to_uppercase();
    let valid_modes = ["TCP", "UDP", "TCP-ACTIVE", "TCP-PASSIVE"];
    if !valid_modes.contains(&normalized_mode.as_str()) {
        return Ok(Json(ApiResult::error(format!(
            "不支持的传输模式: {}（必须是 TCP/UDP/TCP-ACTIVE/TCP-PASSIVE）",
            stream_mode
        ))));
    }

    // 1) 更新数据库
    //
    // 修正：此前用 `unwrap_or_default()` 吞掉 DB 错误，`updated` 静默变成 0，
    // 而响应仍然回「设备流传输模式设置成功」——设备不存在或写库失败都会被
    // 伪装成成功。现在如实传播，并把"0 行受影响"解释为设备不存在。
    let updated = update_device_stream_mode(&state.pool, &device_id, &normalized_mode)
        .await
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("更新传输模式失败: {}", e)))?;
    if updated == 0 {
        return Ok(Json(ApiResult::error(format!("设备不存在: {}", device_id))));
    }
    tracing::info!(
        "Transport mode change: device={}, mode={}",
        device_id,
        normalized_mode
    );

    // 2) 向设备下发 SIP Control/Transport 消息（设备在线才发；不在线仅 DB 更新也合法）
    let mut sip_sent = false;
    let mut sip_error: Option<String> = None;
    let mut device_result =
        crate::handlers::device_result::CommandOutcome::not_sent().device_result;
    if let Some(ref sip_server) = state.sip_server {
        let server = &*sip_server;
        if server.is_device_online(&device_id).await {
            if options.wait_result {
                let body = format!("<Transport>{}</Transport>", normalized_mode);
                // 等待路径与其它设备命令入口共用同一套"发送 → 等回执 → 解释 Result"逻辑。
                match crate::handlers::device_result::send_command_and_wait(
                    server,
                    &device_id,
                    &device_id,
                    "DeviceControl",
                    &body,
                    "Transport",
                )
                .await
                {
                    Ok(outcome) => {
                        sip_sent = outcome.sip_sent;
                        device_result = outcome.device_result;
                    }
                    Err(e) => {
                        tracing::warn!("Failed to send Transport SIP: {}", e);
                        sip_error = Some(e.to_string());
                    }
                }
            } else {
                match server
                    .send_device_transport(&device_id, &normalized_mode)
                    .await
                {
                    Ok(_) => {
                        sip_sent = true;
                        device_result = serde_json::json!({"status": "sent"});
                    }
                    Err(e) => {
                        tracing::warn!("Failed to send Transport SIP: {}", e);
                        sip_error = Some(e.to_string());
                    }
                }
            }
        }
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "deviceId": device_id,
        "streamMode": normalized_mode,
        "updated": updated,
        "sipSent": sip_sent,
        "sipError": sip_error,
        "deviceResult": device_result,
        "message": "设备流传输模式设置成功",
        "code": 0
    }))))
}

// 注：`GuardQuery` 与 `SubscribeCatalogQuery` 曾在此定义，但对应的 handler
// 已分别迁移到 `device_control::device_guard` / `device_control::subscribe_catalog`，
// 这两个结构体在仓库内已无任何引用（`pub` 使得编译器不会报 dead_code），
// 属于迁移残留，已删除以免误以为本模块还负责这两条路径。

/// GET /api/device/query/subscribe/mobile-position
/// 订阅设备移动位置
/// 参数: id - 设备ID, cycle - 订阅周期(秒), interval - 上报间隔(秒)
/// 返回: 订阅结果
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct SubscribePositionQuery {
    /// 设备国标 ID
    pub id: Option<String>,
    /// 订阅周期（秒；默认 5）
    pub cycle: Option<i32>,
    /// 位置上报间隔（秒；默认 5）
    pub interval: Option<i32>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct SubscribeAlarmQuery {
    /// 设备国标 ID
    #[serde(alias = "deviceId")]
    pub id: Option<String>,
    /// 订阅有效期（秒；默认 3600）
    pub expires: Option<i32>,
}

/// GET /api/device/query/subscribe/mobile-position
#[utoipa::path(
    get,
    path = "/api/device/query/subscribe/mobile-position",
    tag = "device",
    operation_id = "device_query_subscribe_mobile_position",
    params(SubscribePositionQuery),
    responses(
        (status = 200, description = "订阅已下发（DB 已更新 + SIP 已发送）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","cycle":5,"interval":5,"updated":1,
             "message":"位置订阅已发送","code":0
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn subscribe_mobile_position(
    State(state): State<AppState>,
    Query(q): Query<SubscribePositionQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let device_id = q.id.clone().unwrap_or_default();
    let cycle = q.cycle.unwrap_or(5) as u32;
    let interval = q.interval.unwrap_or(5);

    tracing::info!(
        "Position subscription: device={}, cycle={}, interval={}",
        device_id,
        cycle,
        interval
    );

    // B29 P2：数据库写失败要如实上报，不能吞成"订阅已发送"。
    let persisted =
        update_device_mobile_position_subscription(&state.pool, &device_id, cycle as i32, interval)
            .await
            .map_err(|e| {
                tracing::error!("位置订阅写库失败 device={device_id}: {e}");
                AppError::Db(e)
            })?;

    if let Some(ref sip_server) = state.sip_server {
        let server = &*sip_server;
        if let Some(device) = server.device_manager().get(&device_id).await {
            if device.online {
                match server
                    .send_subscribe(&device_id, "MobilePosition", cycle)
                    .await
                {
                    Ok(_) => {
                        return Ok(Json(ApiResult::success(serde_json::json!({
                            "deviceId": device_id,
                            "cycle": cycle,
                            "interval": interval,
                            "updated": persisted,
                            "message": "位置订阅已发送",
                            "code": 0
                        }))));
                    }
                    Err(e) => {
                        tracing::error!("Failed to send position subscription: {}", e);
                    }
                }
            }
        }
    }

    Ok(Json(ApiResult::error("设备不在线或订阅失败")))
}

/// GET /api/device/config/query/{device_id}/BasicParam
/// 获取设备基本参数
/// 参数: device_id - 设备ID
/// 从 XML 文本里取某个标签的文本值（字符串匹配，不用 `XmlParser::parse` —— 它对
/// `<Response>` 这类嵌套结构不可靠，见 `pending_request::extract_sn` 的说明）。
fn xml_tag_value(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let v = xml[start..end].trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// GET /api/device/config/query/{device_id}/BasicParam
///
/// 通过 SIP ConfigDownload 拉取并解析设备上报的 BasicParam；设备不在线时回退到 DB。
#[utoipa::path(
    get,
    path = "/api/device/config/query/{device_id}/BasicParam",
    tag = "device",
    operation_id = "device_query_config_basic_param",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "设备 BasicParam（来自设备实时应答 + DB 兜底；带 source 字段标识）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","sn":1700000000000_i64,
             "name":"前门","manufacturer":"MockVendor","model":"IPC-1",
             "firmware":"V2.0","heartBeatInterval":"60","expiration":"3600",
             "transport":"UDP","streamMode":"UDP","xml":"<Response>...</Response>",
             "source":"live","message":"设备基本参数查询完成"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn config_basic_param(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!("Config BasicParam query for: {}", device_id);
    let db_device = get_device_by_device_id(&state.pool, &device_id)
        .await
        .ok()
        .flatten();
    let db_name = db_device.as_ref().and_then(|d| d.name.clone());
    let db_manufacturer = db_device.as_ref().and_then(|d| d.manufacturer.clone());
    let db_model = db_device.as_ref().and_then(|d| d.model.clone());
    let db_transport = db_device
        .as_ref()
        .and_then(|d| d.transport.clone())
        .unwrap_or_else(|| "UDP".to_string());
    let db_stream_mode = db_device
        .as_ref()
        .and_then(|d| d.stream_mode.clone())
        .unwrap_or_else(|| "UDP".to_string());

    // 修正：这里此前只 `send_device_config_query(...)` 发出去就返回 DB 里的旧值，
    // 并标一句"设备配置查询已发送" —— 既没有登记 pending 请求（设备回来的应答
    // 会被当作 unsolicited 丢掉），也从不消费应答，本质是个延迟实现。
    // 现在登记 + 等应答（15s），把设备返回的原始 XML 透传给调用方
    // （ConfigDownload 各 ConfigType 结构差异大，不做强解析，与
    //  /api/device/config/query 的处理保持一致）。
    if let Some(ref sip_server) = state.sip_server {
        let server = &*sip_server;
        if let Some(device) = server.device_manager().get(&device_id).await {
            if device.online {
                let sn = crate::sip::server::next_sip_command_sn();
                let commander = server.device_commander();
                let (req, rx) = commander.register_device_config_with_receiver(&device_id, sn);
                match server
                    .send_device_config_query(&device_id, "BasicParam", sn)
                    .await
                {
                    Ok(_) => match commander.await_response(req, rx, 15).await {
                        Ok(xml) => {
                            // 解析设备上报的基本参数：库里的值可能是注册时写的、
                            // 也可能为空，设备实测值才是权威。用字符串提取而不是
                            // XmlParser（后者处理不了 `<Response>` 嵌套）。
                            let name = xml_tag_value(&xml, "Name").or(db_name);
                            let manufacturer =
                                xml_tag_value(&xml, "Manufacturer").or(db_manufacturer);
                            let model = xml_tag_value(&xml, "Model").or(db_model);
                            let firmware = xml_tag_value(&xml, "Firmware");
                            let heartbeat = xml_tag_value(&xml, "HeartBeatInterval");
                            let expiration = xml_tag_value(&xml, "Expiration");
                            return Json(ApiResult::success(serde_json::json!({
                                "deviceId": device_id,
                                "sn": sn,
                                "name": name,
                                "manufacturer": manufacturer,
                                "model": model,
                                "firmware": firmware,
                                "heartBeatInterval": heartbeat,
                                "expiration": expiration,
                                "transport": db_transport,
                                "streamMode": db_stream_mode,
                                "xml": xml,
                                "source": "live",
                                "message": "设备基本参数查询完成"
                            })));
                        }
                        Err(_) => {
                            tracing::warn!("Config BasicParam 查询超时: {}", device_id);
                            return Json(ApiResult::success(serde_json::json!({
                                "deviceId": device_id,
                                "sn": sn,
                                "name": db_name,
                                "manufacturer": db_manufacturer,
                                "model": db_model,
                                "transport": db_transport,
                                "streamMode": db_stream_mode,
                                "source": "db",
                                "status": "timeout_or_error",
                                "message": "设备未在超时内返回基本参数，以下为库中记录"
                            })));
                        }
                    },
                    Err(e) => {
                        commander.cancel_pending(&req);
                        tracing::error!("Failed to send config query: {}", e);
                        return Json(ApiResult::success(serde_json::json!({
                            "deviceId": device_id,
                            "name": db_name,
                            "manufacturer": db_manufacturer,
                            "model": db_model,
                            "transport": db_transport,
                            "streamMode": db_stream_mode,
                            "source": "db",
                            "status": "send_failed",
                            "message": format!("下发查询失败: {}", e)
                        })));
                    }
                }
            }
        }
    }

    Json(ApiResult::success(serde_json::json!({
        "deviceId": device_id,
        "name": db_name,
        "manufacturer": db_manufacturer,
        "model": db_model,
        "firmware": null,
        "transport": db_transport,
        "streamMode": db_stream_mode,
        "source": "db",
        "status": "device_offline",
        "message": "设备不在线，以下为库中记录"
    })))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelOneQuery {
    /// 设备国标 ID
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    /// 通道国标 ID（同时接受前端 `channelDeviceId` 别名）
    #[serde(alias = "channelId", alias = "channelDeviceId")]
    pub channel_id: Option<String>,
}

/// GET /api/device/query/channel/one
///
/// 按 (deviceId, channelId) 取单条通道详情（含 camelCase + gb_* 兼容字段）。
/// 找不到时 `data` 为 `null`（不报错）。
#[utoipa::path(
    get,
    path = "/api/device/query/channel/one",
    tag = "device",
    operation_id = "device_query_channel_one",
    params(ChannelOneQuery),
    responses(
        (status = 200, description = "通道详情（找不到时 data=null）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "id":1,"deviceId":"34020000001320000001",
             "channelId":"34020000001310000001","name":"通道1","status":"ON"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_one(
    State(state): State<AppState>,
    Query(q): Query<ChannelOneQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let device_id = q.device_id.as_deref().unwrap_or("").trim();
    let channel_id = q.channel_id.as_deref().unwrap_or("").trim();
    if device_id.is_empty() || channel_id.is_empty() {
        return Ok(Json(ApiResult::success(serde_json::Value::Null)));
    }
    let ch = get_channel_by_device_and_channel_id(&state.pool, device_id, channel_id).await?;
    let out = match ch {
        Some(c) => channel_to_json(&c),
        None => serde_json::Value::Null,
    };
    Ok(Json(ApiResult::success(out)))
}

/// GET /api/device/query/streams
///
/// 返回**正在推流**的通道列表（数据源是 ZLM `/index/api/getMediaList`，逐节点汇总）。
///
/// 该接口的响应契约关键点（对齐前端既有调用习惯）：
/// * 每行必须带 `deviceId`/`channelId` —— 前端要靠它跳转到实时预览；此前只把
///   ZLM 的流信息原样透出，`deviceId` 不存在，仪表盘 6 张卡片全是死链；
/// * `mediaServerId` 标注该流属于哪个节点（多节点部署时前端/排查都需要）；
/// * 支持 `page`/`count`/`query`（`query` 匹配设备号/通道号/流名），`total` 是
///   **过滤后**的总数，而不是当前页条数。
#[utoipa::path(
    get,
    path = "/api/device/query/streams",
    tag = "live",
    operation_id = "device_query_streams",
    params(StreamQuery),
    responses(
        (status = 200, description = "正在推流的通道分页列表（含 deviceId/channelId/mediaServerId）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"total":2,"list":[
             {"deviceId":"34020000001320000001","channelId":"34020000001310000001",
              "mediaServerId":"zlmediakit-1","app":"rtp",
              "stream":"34020000001320000001_34020000001310000001",
              "schema":"rtsp","readerCount":3}
         ]}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn query_streams(
    State(state): State<AppState>,
    Query(q): Query<StreamQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let page = q.page.unwrap_or(1).max(1);
    let count = q.count.unwrap_or(50).clamp(1, 1000);
    let keyword = q
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase());

    tracing::info!("Query active streams: page={page} count={count} query={keyword:?}");

    // 多节点：逐节点查询并标注来源；默认节点若不在表里也要带上
    let mut nodes: Vec<(String, std::sync::Arc<crate::zlm::ZlmClient>)> = state
        .zlm_clients
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(ref default_client) = state.zlm_client {
        if !nodes
            .iter()
            .any(|(_, c)| std::sync::Arc::ptr_eq(c, default_client))
        {
            nodes.push(("auto".to_string(), default_client.clone()));
        }
    }

    let mut rows: Vec<serde_json::Value> = Vec::new();
    for (media_server_id, client) in nodes {
        match client.get_media_list(None, None, None).await {
            Ok(streams) => {
                for s in &streams {
                    rows.push(stream_row_json(&media_server_id, s));
                }
            }
            Err(e) => {
                tracing::warn!("查询 ZLM 节点 {media_server_id} 的流列表失败: {e}");
            }
        }
    }

    if let Some(ref kw) = keyword {
        rows.retain(|r| {
            ["deviceId", "channelId", "stream", "app"].iter().any(|k| {
                r.get(k)
                    .and_then(|v| v.as_str())
                    .map(|v| v.to_lowercase().contains(kw))
                    .unwrap_or(false)
            })
        });
    }
    let total = rows.len();
    let offset = crate::pagination::offset_usize(page, count);
    let list: Vec<serde_json::Value> = rows.into_iter().skip(offset).take(count as usize).collect();

    Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list
    })))
}

/// `/api/device/query/streams` 的查询参数
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct StreamQuery {
    /// 页码，从 1 开始（默认 1）
    pub page: Option<u32>,
    /// 每页条数（默认 50，范围 1-1000）
    pub count: Option<u32>,
    /// 关键字（匹配 deviceId/channelId/stream/app）
    pub query: Option<String>,
}

/// 把一路 ZLM 流拼成前端需要的行。
///
/// `deviceId`/`channelId` 从流名里取前两段（`设备ID_通道ID[...]`），
/// 回放流名形如 `设备ID_通道ID_开始_结束`，所以按段取而不是按 `parse_stream_id`
/// 的整段切分。推流/代理（`push_xxx`/`proxy_xxx`）没有国标标识，如实留空。
fn stream_row_json(media_server_id: &str, s: &crate::zlm::types::MediaInfo) -> serde_json::Value {
    let mut parts = s.stream.split('_');
    let (device_id, channel_id) = match (parts.next(), parts.next()) {
        (Some(d), Some(c))
            if !d.is_empty()
                && !c.is_empty()
                && !s.stream.starts_with("push_")
                && !s.stream.starts_with("proxy_") =>
        {
            (d.to_string(), c.to_string())
        }
        _ => (String::new(), String::new()),
    };
    serde_json::json!({
        "deviceId": device_id,
        "channelId": channel_id,
        "mediaServerId": media_server_id,
        "schema": s.schema,
        "app": s.app,
        "stream": s.stream,
        "vhost": s.vhost,
        "readerCount": s.reader_count,
        "totalReaderCount": s.total_reader_count,
        "originType": s.origin_type,
        "aliveSecond": s.alive_second,
        "bytesSpeed": s.bytes_speed
    })
}

/// GET /api/device/control/record
/// 设备远程录像控制
///
/// 参数: deviceId, channelId, recordCmdStr / recordCmd (Record|StopRecord)
/// 返回: 录像控制结果
///
/// 前端（`web/src/api/device.ts` 与 `web-legacy-vue2/src/api/device.js`）发送的是
/// `recordCmdStr=Record|StopRecord`；对外 API 文档里写的参数名是 `recordCmd`。
/// 两种参数名、以及 `start/stop/on/off` 之类的宽松取值都接受，
/// 空值或无法识别的取值直接返回错误（而不是默默按“停止录像”下发）。
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct RecordControlQuery {
    /// 设备国标 ID
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    /// 通道国标 ID
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
    /// 控制命令：`Record` / `StopRecord`（同时接受 `recordCmd`、`cmd`、以及 `start/stop/on/off` 等宽松取值）
    #[serde(alias = "recordCmdStr", alias = "recordCmd", alias = "cmd")]
    pub record_cmd_str: Option<String>,
}

/// 解析远程录像控制取值，返回 `true` 表示开始录像。
fn parse_record_cmd(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "record" | "start" | "startrecord" | "on" | "1" | "true" => Some(true),
        "stoprecord" | "stop" | "off" | "0" | "false" => Some(false),
        _ => None,
    }
}

/// GET /api/device/control/record
///
/// 通过 SIP DeviceControl 下发 `<RecordCmd>Record</RecordCmd>` 或 `StopRecord`，
/// 仅在设备返回 `Result=OK` 后更新 StateStore 并推送 `record_state`。
#[utoipa::path(
    get,
    path = "/api/device/control/record",
    tag = "control",
    operation_id = "device_control_record",
    params(RecordControlQuery),
    responses(
        (status = 200, description = "录像命令下发及设备执行结果",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","channelId":"34020000001310000001",
             "recordCmd":"Record","recording":true,"sipSent":true,
             "deviceResult":{"status":"confirmed","sn":123,"resultCode":"OK"},
             "message":"设备已确认远程录像控制命令"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn control_record(
    State(state): State<AppState>,
    Query(q): Query<RecordControlQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let device_id = q.device_id.clone().unwrap_or_default();
    let channel_id = q.channel_id.clone().unwrap_or_default();
    let record_cmd = q.record_cmd_str.clone().unwrap_or_default();

    if device_id.is_empty() || channel_id.is_empty() {
        return Json(ApiResult::error("device_id and channel_id are required"));
    }

    let is_start = match parse_record_cmd(&record_cmd) {
        Some(v) => v,
        None => return Json(ApiResult::error("recordCmdStr 只能为 Record 或 StopRecord")),
    };

    tracing::info!(
        "Record control: device={}, channel={}, cmd={}, start={}",
        device_id,
        channel_id,
        record_cmd,
        is_start
    );

    let record_cmd_xml = if is_start {
        "<RecordCmd>Record</RecordCmd>".to_string()
    } else {
        "<RecordCmd>StopRecord</RecordCmd>".to_string()
    };

    if let Some(ref sip_server) = state.sip_server {
        let server = &*sip_server;
        if let Some(device) = server.device_manager().get(&device_id).await {
            if device.online && device.addr.is_some() {
                // 录像控制走**同一套**"发送 → 等回执 → 解释 Result"实现
                // （此前这里自己抄了一份：同样的 confirmable + timeout + parse，
                // 状态字面量也各写各的，很容易漂移）。
                match crate::handlers::device_result::send_command_and_wait(
                    server,
                    &device_id,
                    &channel_id,
                    "DeviceControl",
                    &record_cmd_xml,
                    "RecordCmd",
                )
                .await
                {
                    Ok(outcome) => {
                        let status = outcome
                            .device_result
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or(crate::handlers::device_result::STATUS_UNCONFIRMED);
                        let result_code = outcome
                            .device_result
                            .get("resultCode")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let sn = outcome
                            .device_result
                            .get("sn")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let confirmed = status == crate::handlers::device_result::STATUS_CONFIRMED;
                        if confirmed {
                            if is_start {
                                state.state_repo.as_ref().set_recording(
                                    &device_id,
                                    &channel_id,
                                    "Record",
                                );
                            } else {
                                state
                                    .state_repo
                                    .as_ref()
                                    .del_recording(&device_id, &channel_id);
                            }
                            state.ws_state.broadcast("record_state", serde_json::json!({
                                "deviceId": device_id,
                                "channelId": channel_id,
                                "recording": is_start,
                                "recordCmd": record_cmd,
                                "deviceResult": {"status": status, "sn": sn, "resultCode": result_code},
                            })).await;
                        }

                        return Json(ApiResult::success(serde_json::json!({
                            "deviceId": device_id,
                            "channelId": channel_id,
                            "recordCmd": record_cmd,
                            "recording": if confirmed { Some(is_start) } else { None },
                            "sipSent": true,
                            "deviceResult": {"status": status, "sn": sn, "resultCode": result_code},
                            "message": if confirmed { "设备已确认远程录像控制命令" } else { "命令已发送，设备执行结果未确认或已拒绝" },
                        })));
                    }
                    Err(e) => {
                        // 共享实现（device_result::send_command_and_wait）已经记过
                        // 一条带 label 的错误日志，这里不再重复记一条英文的 ——
                        // 同一次失败两条日志只会干扰排查。
                        return Json(ApiResult::error(format!("远程录像控制命令发送失败: {e}")));
                    }
                }
            }
        }
    }

    Json(ApiResult::error("设备不在线或命令发送失败"))
}

/// GET /api/device/query/sub_channels/{device_id}/{parent_channel_id}/channels
///
/// 拉取某设备下指定父通道的所有子通道（前端通道树的二级展开用）。
#[utoipa::path(
    get,
    path = "/api/device/query/sub_channels/{device_id}/{parent_channel_id}/channels",
    tag = "device",
    operation_id = "device_query_sub_channels",
    params(
        ("device_id" = String, Path, description = "设备国标 ID"),
        ("parent_channel_id" = String, Path, description = "父通道国标 ID"),
    ),
    responses(
        (status = 200, description = "子通道列表（每行带 camelCase + gb_* 兼容字段）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"total":2,"list":[
             {"id":1,"deviceId":"34020000001320000001","channelId":"34020000001310000001","name":"通道1"}
         ]}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn sub_channels(
    State(state): State<AppState>,
    Path((device_id, parent_channel_id)): Path<(String, String)>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let list = list_channels_by_parent(&state.pool, &device_id, &parent_channel_id).await?;
    let total = list.len() as u64;
    let list: Vec<serde_json::Value> = list.iter().map(channel_to_json).collect();
    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list
    }))))
}

pub(crate) fn channel_to_json(c: &DeviceChannel) -> serde_json::Value {
    // 同时输出 camelCase 和 gb_* 前缀字段,兼容前端 /device/channel、
    // /commonChannel、hasStreamChannel 等页面读取 `gbName`/`gbStatus`/
    // `gbManufacturer`/`ptzTypeText` 等字段(Phase 5: 修复通道列表空白)。
    serde_json::json!({
        "id": c.id,
        "deviceId": c.device_id,
        "name": c.name,
        "channelId": c.gb_device_id,
        "gbId": c.gb_device_id.clone().unwrap_or_default(),
        "status": c.status,
        "secrecy": c.secrecy,
        "gbSecrecy": c.gb_secrecy,
        "longitude": c.longitude,
        "latitude": c.latitude,
        "createTime": c.create_time,
        "updateTime": c.update_time,
        "subCount": c.sub_count,
        "hasAudio": c.has_audio,
        "channelType": c.channel_type,
        "pointType": c.point_type,
        "installTime": c.install_time,
        "contactInfo": c.contact_info,
        "recordSaveDays": c.record_save_days,
        "ptzType": c.ptz_type.map(|t| t.to_string()).unwrap_or_default(),
        // —— gb_* 兼容字段 ——
        "gbName": c.name,
        "gbDeviceId": c.gb_device_id,
        "gbManufacturer": c.manufacturer,
        "gbModel": c.model,
        "gbOwner": c.owner,
        "gbCivilCode": c.civil_code,
        "gbAddress": c.address,
        "gbParental": c.gb_parental,
        "gbParentId": c.parent_id,
        "gbStatus": c.status,
        "gbLongitude": c.longitude,
        "gbLatitude": c.latitude,
        "streamId": c.stream_id,
        "streamIdentification": c.stream_identification,
        "manufacturer": c.manufacturer,
        "model": c.model,
        "owner": c.owner,
        "civilCode": c.civil_code,
        "address": c.address,
        "parental": c.parental,
        "parentId": c.parent_id,
        "ptzTypeText": ptz_type_text(c.ptz_type),
    })
}

/// 把数字 ptz_type 翻译为前端表头用的中文标签。
/// 与 web/src/views/device/channel/index.vue data().ptzTypes 保持一致。
pub(crate) fn ptz_type_text(ptz: Option<i32>) -> Option<String> {
    ptz.map(|v| match v {
        1 => "球机".to_string(),
        2 => "半球".to_string(),
        3 => "固定枪机".to_string(),
        4 => "遥控枪机".to_string(),
        5 => "遥控半球".to_string(),
        6 => "全景通道".to_string(),
        7 => "分割通道".to_string(),
        _ => "未知".to_string(),
    })
}

/// GET /api/device/query/tree/channel/{device_id}
///
/// 取设备下的所有通道，作为树形结构展开的原始列表。
#[utoipa::path(
    get,
    path = "/api/device/query/tree/channel/{device_id}",
    tag = "device",
    operation_id = "device_query_tree_channel",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "该设备下全部通道（数组形式，前端自行组装树）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":[
             {"id":1,"deviceId":"34020000001320000001","channelId":"34020000001310000001","name":"通道1"}
         ]})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn tree_channel(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let list = list_channels_for_device(&state.pool, &device_id).await?;
    let tree: Vec<serde_json::Value> = list.iter().map(channel_to_json).collect();
    Ok(Json(ApiResult::success(serde_json::Value::Array(tree))))
}

/// Catalog administrative regions reported by one device.
#[utoipa::path(
    get,
    path = "/api/device/query/devices/{device_id}/regions",
    tag = "device",
    operation_id = "device_catalog_regions",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses((status = 200, description = "设备上报的区域目录"), (status = 401, description = "未鉴权")),
    security(("access_token" = [])),
)]
pub async fn device_catalog_regions(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Result<Json<ApiResult<Vec<crate::db::catalog_region::CatalogRegion>>>, AppError> {
    Ok(Json(ApiResult::success(
        crate::db::catalog_region::list_by_device(&state.pool, &device_id).await?,
    )))
}

/// POST /api/device/query/channel/audio
/// 修改通道音频状态
/// 参数: channelId, audio (true/false)
/// 返回: 修改结果
///
/// 落库即生效（`<HasAudio>` 在下一次目录上报中体现给上级平台）。
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelAudioQuery {
    /// 通道主键 ID（库表 id，非国标 ID）
    #[serde(alias = "channelId")]
    pub channel_id: Option<i64>,
    /// 是否开启音频（`true` / `false`）
    pub audio: Option<bool>,
}

/// POST /api/device/query/channel/audio
///
/// 落库即生效（`<HasAudio>` 在下一次目录上报中体现给上级平台）。
#[utoipa::path(
    post,
    path = "/api/device/query/channel/audio",
    tag = "device",
    operation_id = "device_query_channel_audio",
    params(ChannelAudioQuery),
    responses(
        (status = 200, description = "音频开关已更新",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "channelId":1,"audio":true,
             "message":"通道音频设置已更新（将在上报上级平台的目录中体现）","code":0
         }})),
        (status = 400, description = "缺少 channelId"),
        (status = 404, description = "通道不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_audio(
    State(state): State<AppState>,
    Query(q): Query<ChannelAudioQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let channel_id = q.channel_id.unwrap_or(0);
    let audio = q.audio.unwrap_or(false);

    if channel_id == 0 {
        return Ok(Json(ApiResult::error("channel_id is required")));
    }

    tracing::info!(
        "Channel audio update: channel_id={}, audio={}",
        channel_id,
        audio
    );

    // 2026-09-12 修正：此前这里对一个**只读查询**（get_media_list）的结果视而不见，
    // 却打印 "ZLM streams updated for audio mode" —— 既没有真的改 ZLM，
    // 又把真正的 DB 写入错误用 `let _ =` 吞掉，然后返回「通道音频设置已更新」。
    //
    // 该设置的真实作用：`gb_device_channel.has_audio` 会被 `sip/gb28181/catalog.rs`
    // 读取并作为 `<HasAudio>` 写入上报给上级平台的目录响应。因此**落库即生效**，
    // 这里只需如实写入并如实报告失败。
    let affected = update_channel_has_audio(&state.pool, channel_id, audio)
        .await
        .map_err(|e| {
            AppError::business(ErrorCode::Error500, format!("通道音频设置写入失败: {}", e))
        })?;
    if affected == 0 {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("通道不存在: id={}", channel_id),
        ));
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "channelId": channel_id,
        "audio": audio,
        "message": "通道音频设置已更新（将在上报上级平台的目录中体现）",
        "code": 0
    }))))
}

/// POST /api/device/query/channel/stream/identification/update/
/// 更新通道流标识
/// 参数: deviceDbId, id, streamIdentification
/// 返回: 更新结果
///
/// 写库表的 `stream_identification` 字段（决定向上级平台上报目录时携带的流标识）。
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct StreamIdentificationUpdate {
    /// 设备库表 id（与 `id` 一起唯一定位通道行）
    #[serde(alias = "deviceDbId")]
    pub device_db_id: Option<i64>,
    /// 通道库表 id（必填）
    pub id: Option<i64>,
    /// 新的流标识（GB28181 `<StreamIdentification>` 字段）
    #[serde(alias = "streamIdentification")]
    pub stream_identification: Option<String>,
}

/// POST /api/device/query/channel/stream/identification/update/
///
/// 写库表的 `stream_identification` 字段（决定向上级平台上报目录时携带的流标识）。
#[utoipa::path(
    post,
    path = "/api/device/query/channel/stream/identification/update/",
    tag = "device",
    operation_id = "device_query_channel_stream_identification_update",
    params(StreamIdentificationUpdate),
    responses(
        (status = 200, description = "流标识已更新",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceDbId":1,"id":1,"streamIdentification":"stream-001",
             "message":"流标识更新成功","code":0
         }})),
        (status = 400, description = "缺少 id"),
        (status = 404, description = "通道不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_stream_identification_update(
    State(state): State<AppState>,
    Query(body): Query<StreamIdentificationUpdate>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let device_db_id = body.device_db_id.unwrap_or(0);
    let id = body.id.unwrap_or(0);
    let stream_identification = body.stream_identification.unwrap_or_default();

    if id == 0 {
        return Ok(Json(ApiResult::error("id is required")));
    }

    tracing::info!(
        "Stream identification update: id={}, stream={}",
        id,
        stream_identification
    );
    // 修正：此前写入错误被 `let _ =` 吞掉后仍返回「更新成功」
    let affected = update_channel_stream_identification(&state.pool, id, &stream_identification)
        .await
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("流标识写入失败: {}", e)))?;
    if affected == 0 {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("通道不存在: id={}", id),
        ));
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "deviceDbId": device_db_id,
        "id": id,
        "streamIdentification": stream_identification,
        "message": "流标识更新成功",
        "code": 0
    }))))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DeviceAddBody {
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    pub name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub transport: Option<String>,
    #[serde(alias = "streamMode")]
    pub stream_mode: Option<String>,
    #[serde(alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    #[serde(alias = "customName")]
    pub custom_name: Option<String>,
    /// 设备 IP / 端口 / 密码 / 注册有效期 / 心跳参数。
    /// 这些列**一直存在**，但后端 DTO 里没有 → 前端填了也静默丢弃（接口还回成功）。
    pub ip: Option<String>,
    pub port: Option<i32>,
    pub password: Option<String>,
    pub expires: Option<i32>,
    #[serde(alias = "heartBeatInterval")]
    pub heart_beat_interval: Option<i32>,
    #[serde(alias = "heartBeatCount")]
    pub heart_beat_count: Option<i32>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DeviceUpdateBody {
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    pub name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub transport: Option<String>,
    #[serde(alias = "streamMode")]
    pub stream_mode: Option<String>,
    #[serde(alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    #[serde(alias = "customName")]
    pub custom_name: Option<String>,
    pub ip: Option<String>,
    pub port: Option<i32>,
    pub password: Option<String>,
    pub expires: Option<i32>,
    #[serde(alias = "heartBeatInterval")]
    pub heart_beat_interval: Option<i32>,
    #[serde(alias = "heartBeatCount")]
    pub heart_beat_count: Option<i32>,
}

/// POST /api/device/query/device/add
///
/// 新增一台设备到 `gb_device` 表。
#[utoipa::path(
    post,
    path = "/api/device/query/device/add",
    tag = "device",
    operation_id = "device_query_device_add",
    request_body = DeviceAddBody,
    responses(
        (status = 200, description = "新增成功",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":null})),
        (status = 400, description = "缺少 deviceId"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<DeviceAddBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let device_id = body.device_id.as_deref().unwrap_or("").trim();
    if device_id.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 deviceId"));
    }
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let fields = crate::db::device::DeviceWriteFields {
        name: body.name.as_deref(),
        manufacturer: body.manufacturer.as_deref(),
        model: body.model.as_deref(),
        transport: body.transport.as_deref(),
        stream_mode: body.stream_mode.as_deref(),
        media_server_id: body.media_server_id.as_deref(),
        custom_name: body.custom_name.as_deref(),
        ip: body.ip.as_deref(),
        port: body.port,
        // 空密码视为"未填写"，不要写空串
        password: body.password.as_deref().filter(|s| !s.is_empty()),
        expires: body.expires,
        heart_beat_interval: body.heart_beat_interval,
        heart_beat_count: body.heart_beat_count,
    };
    insert_device(&state.pool, device_id, &fields, &now).await?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/device/query/device/update
///
/// 按 deviceId 更新 `gb_device` 行（空密码视为"不修改"）。
#[utoipa::path(
    post,
    path = "/api/device/query/device/update",
    tag = "device",
    operation_id = "device_query_device_update",
    request_body = DeviceUpdateBody,
    responses(
        (status = 200, description = "更新成功",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":null})),
        (status = 400, description = "缺少 deviceId"),
        (status = 404, description = "设备不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<DeviceUpdateBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let device_id = body.device_id.as_deref().unwrap_or("").trim();
    if device_id.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 deviceId"));
    }
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let fields = crate::db::device::DeviceWriteFields {
        name: body.name.as_deref(),
        manufacturer: body.manufacturer.as_deref(),
        model: body.model.as_deref(),
        transport: body.transport.as_deref(),
        stream_mode: body.stream_mode.as_deref(),
        media_server_id: body.media_server_id.as_deref(),
        custom_name: body.custom_name.as_deref(),
        ip: body.ip.as_deref(),
        port: body.port,
        // 前端编辑时不回填密码（传空串）→ 必须视为"不修改"
        password: body.password.as_deref().filter(|s| !s.is_empty()),
        expires: body.expires,
        heart_beat_interval: body.heart_beat_interval,
        heart_beat_count: body.heart_beat_count,
    };
    let affected = update_device(&state.pool, device_id, &fields, &now).await?;
    if affected == 0 {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("设备不存在: {device_id}"),
        ));
    }
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/device/query/devices/{device_id}
///
/// 取单台设备的完整行（含 `id` 等编辑表单需要的所有字段）。
#[utoipa::path(
    get,
    path = "/api/device/query/devices/{device_id}",
    tag = "device",
    operation_id = "device_query_device_one",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "设备完整行（找不到时 data=null）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "id":1,"deviceId":"34020000001320000001","name":"前门",
             "manufacturer":"MockVendor","model":"IPC-1","onLine":true,
             "expires":3600,"heartBeatInterval":60,"heartBeatCount":3
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_one(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Json<ApiResult<serde_json::Value>> {
    // 直接序列化 `Device`（`#[serde(rename_all = "camelCase")]`），
    // 与列表接口**同源**：此前手写了一份只有 12 个键的 JSON，缺
    // `id/firmware/expires/heartBeat*/registerTime/channelCount` 等，
    // 编辑弹窗靠 `props.device?.id` 判断"新增还是编辑"，缺 id 会把编辑变成新增。
    match get_device_by_device_id(&state.pool, &device_id).await {
        Ok(Some(d)) => Json(ApiResult::success(
            serde_json::to_value(&d).unwrap_or(serde_json::Value::Null),
        )),
        Ok(None) => Json(ApiResult::success(serde_json::json!(null))),
        Err(e) => {
            tracing::warn!("查询设备 {device_id} 失败: {e}");
            Json(ApiResult::error(format!("查询设备失败: {e}")))
        }
    }
}

/// GET /api/device/query/tree/{device_id}
///
/// 取某设备下所有通道（`{total, list[]}`，列表里每行带 camelCase + gb_* 字段）。
#[utoipa::path(
    get,
    path = "/api/device/query/tree/{device_id}",
    tag = "device",
    operation_id = "device_query_device_tree",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "该设备下的全部通道",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"total":2,"list":[
             {"id":1,"deviceId":"34020000001320000001","channelId":"34020000001310000001","name":"通道1"}
         ]}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_tree(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let channels = list_channels_for_device(&state.pool, &device_id).await?;
    let total = channels.len() as u64;
    let list: Vec<serde_json::Value> = channels.iter().map(channel_to_json).collect();
    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list
    }))))
}

/// GET /api/device/query/subscribe/alarm?id=&expires=
///
/// 通过 SIP SUBSCRIBE 订阅设备报警事件，并把订阅周期记在设备上
/// （`gb_device.subscribe_cycle_for_alarm`）：续订循环到期会自动续订，进程重启后
/// 也会重新订阅。`expires=0` 是退订（SUBSCRIBE `Expires: 0`），同时清掉周期。
///
/// 此前只发一次命令、不落库：到期或重启之后报警就再也收不到了。
#[utoipa::path(
    get,
    path = "/api/device/query/subscribe/alarm",
    tag = "control",
    operation_id = "device_query_subscribe_alarm",
    params(SubscribeAlarmQuery),
    responses(
        (status = 200, description = "订阅已下发并记下周期（`expires=0` 为退订）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","expires":3600,"subscribeCycleForAlarm":3600,
             "persisted":true,"message":"Alarm subscription sent"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn subscribe_alarm(
    State(state): State<AppState>,
    Query(q): Query<crate::handlers::device_stub::SubscribeAlarmQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let device_id = q.id.clone().unwrap_or_default();
    // 负数此前经 `as u32` 回绕成一个几十亿秒的 Expires
    let expires = match q.expires.unwrap_or(3600) {
        value if value < 0 => {
            return Json(ApiResult::error("expires 不能为负数（0 表示退订）"));
        }
        value => value as u32,
    };
    if device_id.is_empty() {
        return Json(ApiResult::error("device_id is required"));
    }
    let sip_server = match state.sip_server.as_ref() {
        Some(s) => s,
        None => return Json(ApiResult::error("SIP server not initialized")),
    };
    let server = &**sip_server;
    if let Err(e) = server.send_alarm_subscribe(&device_id, expires).await {
        return Json(ApiResult::error(format!("SIP error: {}", e)));
    }

    // 周期落库（0 = 退订）。写失败时订阅本身已经生效，只是不会被续订、重启后也
    // 不会重建 —— 如实告诉调用方，别把「只发了一次」说成「已订阅」。
    let cycle = i32::try_from(expires).unwrap_or(i32::MAX);
    let persisted =
        match crate::db::device::update_device_alarm_subscription(&state.pool, &device_id, cycle)
            .await
        {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!("报警订阅已下发，但周期落库失败 {device_id}: {e}");
                false
            }
        };
    Json(ApiResult::success(serde_json::json!({
        "deviceId": device_id,
        "expires": expires,
        "subscribeCycleForAlarm": cycle,
        "persisted": persisted,
        "message": if expires == 0 {
            "Alarm subscription removed"
        } else {
            "Alarm subscription sent"
        }
    })))
}

#[cfg(test)]
mod alarm_subscription_tests {
    use super::*;
    use axum::extract::{Query, State};
    use axum::Json;
    use std::sync::Arc;
    use tokio::net::UdpSocket;

    const DEV: &str = "34020000001320000001";

    /// 一台已注册的假设备 + 平台 SIP 服务端（socket 真的在监听，订阅真的发出去）。
    async fn state_with_device() -> (AppState, Arc<UdpSocket>) {
        let mut state = crate::test_support::app_state().await;
        // 真实注册的设备在库里有在线的行；续订名单按 `gb_device.on_line` 过滤
        let crate::db::Pool::Sqlite(pool) = &state.pool else {
            panic!("expected SQLite")
        };
        sqlx::query("INSERT INTO gb_device (device_id, on_line) VALUES (?, 1)")
            .bind(DEV)
            .execute(pool)
            .await
            .unwrap();
        let device = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *sip.socket().write().await = Some(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        sip.device_manager()
            .register(DEV, device.local_addr().unwrap())
            .await;
        state.sip_server = Some(sip);
        (state, device)
    }

    async fn call(
        state: AppState,
        id: &str,
        expires: Option<i32>,
    ) -> Json<ApiResult<serde_json::Value>> {
        subscribe_alarm(
            State(state),
            Query(SubscribeAlarmQuery {
                id: Some(id.to_string()),
                expires,
            }),
        )
        .await
    }

    /// 读到平台发出的 SUBSCRIBE，返回 `Event` 与 `Expires` 头。
    async fn read_subscribe(device: &UdpSocket) -> (String, String) {
        let mut buf = vec![0u8; 4096];
        let (n, _) = tokio::time::timeout(Duration::from_secs(5), device.recv_from(&mut buf))
            .await
            .expect("平台应在 5 秒内发出 SUBSCRIBE")
            .unwrap();
        let text = String::from_utf8_lossy(&buf[..n]).to_string();
        let header = |name: &str| {
            text.lines()
                .find(|l| l.starts_with(&format!("{name}:")))
                .map(|l| l[name.len() + 1..].trim().to_string())
                .unwrap_or_default()
        };
        (header("Event"), header("Expires"))
    }

    fn data(json: &Json<ApiResult<serde_json::Value>>) -> &serde_json::Value {
        json.0.data.as_ref().expect("成功响应应带 data")
    }

    async fn stored_cycle(state: &AppState) -> Vec<(String, i32)> {
        crate::db::device::get_devices_for_alarm_renewal(&state.pool)
            .await
            .unwrap()
    }

    /// **回归**：订阅此前只发一次、不落库，到期或重启后就不会再续订。
    /// 现在周期记在设备上，续订循环靠这份名单工作。
    #[tokio::test]
    async fn subscribing_stores_the_cycle_for_renewal() {
        let (state, device) = state_with_device().await;
        assert!(stored_cycle(&state).await.is_empty(), "订之前名单里没有它");

        let json = call(state.clone(), DEV, Some(120)).await;
        assert_eq!(json.0.code, 0);
        assert_eq!(data(&json)["subscribeCycleForAlarm"], 120);
        assert_eq!(data(&json)["persisted"], true);
        assert_eq!(data(&json)["message"], "Alarm subscription sent");

        let (event, expires) = read_subscribe(&device).await;
        assert_eq!(event, "Alarm");
        assert_eq!(expires, "120");
        assert_eq!(stored_cycle(&state).await, vec![(DEV.to_string(), 120)]);
    }

    /// 缺省 3600 秒。
    #[tokio::test]
    async fn the_default_cycle_is_an_hour() {
        let (state, device) = state_with_device().await;
        let json = call(state.clone(), DEV, None).await;
        assert_eq!(data(&json)["expires"], 3600);
        assert_eq!(
            read_subscribe(&device).await,
            ("Alarm".to_string(), "3600".to_string())
        );
        assert_eq!(stored_cycle(&state).await, vec![(DEV.to_string(), 3600)]);
    }

    /// `expires=0` 是退订：发 `Expires: 0`，并把设备从续订名单里去掉。
    #[tokio::test]
    async fn zero_expires_unsubscribes() {
        let (state, device) = state_with_device().await;
        let _ = call(state.clone(), DEV, Some(120)).await;
        let _ = read_subscribe(&device).await;
        assert_eq!(stored_cycle(&state).await.len(), 1);

        let json = call(state.clone(), DEV, Some(0)).await;
        assert_eq!(json.0.code, 0);
        assert_eq!(data(&json)["message"], "Alarm subscription removed");
        assert_eq!(
            read_subscribe(&device).await,
            ("Alarm".to_string(), "0".to_string())
        );
        assert!(stored_cycle(&state).await.is_empty(), "退订后不再续订");
    }

    /// 负数此前经 `as u32` 回绕成一个几十亿秒的 Expires；现在直接拒绝。
    #[tokio::test]
    async fn a_negative_expires_is_rejected_without_sending() {
        let (state, _device) = state_with_device().await;
        let json = call(state.clone(), DEV, Some(-1)).await;
        assert_ne!(json.0.code, 0);
        assert!(stored_cycle(&state).await.is_empty());
        // 没有发出任何 SUBSCRIBE
        let mut buf = [0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(300), _device.recv_from(&mut buf))
                .await
                .is_err()
        );
    }

    /// 设备没注册：SIP 发不出去，也不落库。
    #[tokio::test]
    async fn an_unknown_device_is_not_recorded() {
        let (state, _device) = state_with_device().await;
        let json = call(state.clone(), "34020000009999999999", Some(120)).await;
        assert_ne!(json.0.code, 0);
        assert!(stored_cycle(&state).await.is_empty());
    }
}

#[cfg(test)]
mod stream_row_tests {
    use super::*;
    use crate::zlm::types::MediaInfo;

    fn info(stream: &str) -> MediaInfo {
        MediaInfo {
            app: "rtp".to_string(),
            stream: stream.to_string(),
            schema: "rtsp".to_string(),
            vhost: "__defaultVhost__".to_string(),
            reader_count: 0,
            total_reader_count: 0,
            origin_type: 0,
            origin_url: None,
            create_stamp: 0,
            alive_second: 0,
            bytes_speed: 0,
            tracks: Vec::new(),
        }
    }

    /// 实时流 `设备ID_通道ID` 必须解析出国标标识（前端靠它跳转直播页）。
    #[test]
    fn test_live_stream_row_has_device_and_channel() {
        let row = stream_row_json(
            "zlmediakit-1",
            &info("34020000001320000001_34020000001310000001"),
        );
        assert_eq!(row["deviceId"], "34020000001320000001");
        assert_eq!(row["channelId"], "34020000001310000001");
        assert_eq!(row["mediaServerId"], "zlmediakit-1");
        assert_eq!(row["stream"], "34020000001320000001_34020000001310000001");
    }

    /// 回放流名多两段（开始/结束时间），通道号仍是第二段。
    #[test]
    fn test_playback_stream_row_takes_second_segment() {
        let row = stream_row_json(
            "auto",
            &info("34020000001320000001_34020000001310000001_1700000000_1700003600"),
        );
        assert_eq!(row["deviceId"], "34020000001320000001");
        assert_eq!(row["channelId"], "34020000001310000001");
    }

    /// 推流/代理没有国标标识，如实留空（前端据此跳过，而不是跳转到不存在的通道）。
    #[test]
    fn test_push_and_proxy_streams_have_no_gb_ids() {
        for name in ["push_live1", "proxy_camera1", "single"] {
            let row = stream_row_json("auto", &info(name));
            assert_eq!(row["deviceId"], "", "{name} 不应有 deviceId");
            assert_eq!(row["channelId"], "", "{name} 不应有 channelId");
        }
    }
}

#[cfg(test)]
mod device_result_tests {
    #[test]
    fn device_result_distinguishes_ok_rejection_and_missing_result() {
        assert_eq!(
            crate::handlers::device_result::parse_device_control_result(
                "<Response><Result>OK</Result></Response>"
            ),
            ("confirmed", Some("OK".to_string()))
        );
        assert_eq!(
            crate::handlers::device_result::parse_device_control_result(
                "<Response><Result>ERROR</Result></Response>"
            ),
            ("rejected", Some("ERROR".to_string()))
        );
        assert_eq!(
            crate::handlers::device_result::parse_device_control_result(
                "<Response><SN>1</SN></Response>"
            ),
            ("unconfirmed", None)
        );
    }
}

#[cfg(test)]
mod transport_result_handler_tests {
    use super::*;

    #[tokio::test]
    async fn offline_transport_change_saves_platform_config_without_claiming_device_success() {
        let state = crate::test_support::app_state().await;
        crate::db::device::upsert_device(
            &state.pool,
            "offline-device",
            Some("offline"),
            None,
            None,
            None,
            Some("UDP"),
            Some("UDP"),
            None,
            None,
            false,
            None,
            "2026-10-17 00:00:00",
        )
        .await
        .unwrap();
        let response = device_transport(
            State(state.clone()),
            Path(("offline-device".to_string(), "TCP-PASSIVE".to_string())),
            Query(TransportResultQuery { wait_result: true }),
        )
        .await
        .unwrap()
        .0;
        let data = response.data.unwrap();
        assert_eq!(data["deviceResult"]["status"], "not_sent");
        assert_eq!(data["sipSent"], false);
        assert_eq!(data["streamMode"], "TCP-PASSIVE");
        let saved = crate::db::device::get_device_by_device_id(&state.pool, "offline-device")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.stream_mode.as_deref(), Some("TCP-PASSIVE"));
    }
}

#[cfg(test)]
mod device_write_tests {
    use super::*;
    use crate::test_support::app_state;

    /// 前端编辑框里的 IP / 端口 / 密码 / 注册有效期 / 心跳参数此前**后端 DTO 里
    /// 根本没有**（接口回成功、库里仍为空）。这条测试逐字段验证真的落库。
    #[tokio::test]
    async fn test_device_add_and_update_persist_all_form_fields() {
        let state = app_state().await;

        let add: DeviceAddBody = serde_json::from_value(serde_json::json!({
            "deviceId": "34020000001320000001",
            "name": "前门",
            "manufacturer": "MockVendor",
            "model": "IPC-1",
            "transport": "UDP",
            "streamMode": "TCP-PASSIVE",
            "ip": "192.168.1.10",
            "port": 5060,
            "password": "admin123",
            "expires": 3600,
            "heartBeatInterval": 60,
            "heartBeatCount": 3
        }))
        .expect("camelCase 必须能反序列化");

        let _ = device_add(State(state.clone()), JsonOrEnvelope(add))
            .await
            .expect("新增应成功");

        let d = crate::db::device::get_device_by_device_id(&state.pool, "34020000001320000001")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.ip.as_deref(), Some("192.168.1.10"));
        assert_eq!(d.port, Some(5060));
        assert_eq!(d.password.as_deref(), Some("admin123"));
        assert_eq!(d.expires, Some(3600));
        assert_eq!(d.heart_beat_interval, Some(60));
        assert_eq!(d.heart_beat_count, Some(3));
        assert_eq!(d.stream_mode.as_deref(), Some("TCP-PASSIVE"));

        // 编辑：改 IP/端口，且**空密码不能把已有密码清掉**
        let upd: DeviceUpdateBody = serde_json::from_value(serde_json::json!({
            "deviceId": "34020000001320000001",
            "name": "后门",
            "ip": "10.0.0.5",
            "port": 5070,
            "password": ""
        }))
        .unwrap();
        let _ = device_update(State(state.clone()), JsonOrEnvelope(upd))
            .await
            .expect("更新应成功");

        let d = crate::db::device::get_device_by_device_id(&state.pool, "34020000001320000001")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.name.as_deref(), Some("后门"));
        assert_eq!(d.ip.as_deref(), Some("10.0.0.5"));
        assert_eq!(d.port, Some(5070));
        assert_eq!(d.password.as_deref(), Some("admin123"), "空密码表示不修改");
        assert_eq!(d.expires, Some(3600), "未提交的字段保持原值");
        assert_eq!(d.heart_beat_count, Some(3));
    }

    /// 设备详情必须返回**完整行**（含 id）：编辑弹窗靠 `id` 判断新增/编辑。
    #[tokio::test]
    async fn test_device_one_returns_full_row() {
        let state = app_state().await;
        let add: DeviceAddBody = serde_json::from_value(serde_json::json!({
            "deviceId": "34020000001320000002",
            "name": "设备2",
            "expires": 1800
        }))
        .unwrap();
        let _ = device_add(State(state.clone()), JsonOrEnvelope(add))
            .await
            .unwrap();

        let resp = device_one(
            State(state.clone()),
            axum::extract::Path("34020000001320000002".to_string()),
        )
        .await;
        let d = resp.0.data.unwrap();
        assert!(
            d.get("id").and_then(|v| v.as_i64()).unwrap_or(0) > 0,
            "必须带 id: {d}"
        );
        assert_eq!(d["deviceId"], "34020000001320000002");
        assert_eq!(d["expires"], 1800);
        assert!(d.get("onLine").is_some(), "在线状态键名是 onLine");
    }

    /// 远程录像控制取值解析：前端发 `recordCmdStr=Record|StopRecord`，
    /// 旧实现只认小写 `start`，导致“开始录像”按钮实际下发 StopRecord。
    #[test]
    fn test_parse_record_cmd_accepts_frontend_values() {
        assert_eq!(parse_record_cmd("Record"), Some(true));
        assert_eq!(parse_record_cmd("StopRecord"), Some(false));
        // 宽松取值
        assert_eq!(parse_record_cmd(" start "), Some(true));
        assert_eq!(parse_record_cmd("stop"), Some(false));
        assert_eq!(parse_record_cmd("On"), Some(true));
        assert_eq!(parse_record_cmd("off"), Some(false));
        // 无法识别的取值必须被拒绝，而不是退化成 StopRecord
        assert_eq!(parse_record_cmd(""), None);
        assert_eq!(parse_record_cmd("bogus"), None);
    }

    /// `sync_status` 必须有 total/current/errorMsg 这组同步状态键，
    /// 否则同步进度弹窗算不出百分比、也看不到错误。
    #[tokio::test]
    async fn test_sync_status_exposes_compat_fields() {
        let state = app_state().await;
        let resp = sync_status(
            State(state.clone()),
            Query(SyncStatusQuery {
                device_id: Some("34020000001320000001".into()),
            }),
        )
        .await;
        let d = resp.0.data.unwrap();
        assert!(d.get("total").is_some(), "缺 total: {d}");
        assert!(d.get("current").is_some(), "缺 current: {d}");
        assert!(d.get("errorMsg").is_some(), "缺 errorMsg: {d}");
    }
    #[test]
    fn catalog_time_range_requires_valid_ordered_offsets() {
        assert!(validate_catalog_time_range(
            Some("2026-01-01T00:00:00+08:00"),
            Some("2026-01-01T00:00:00Z")
        )
        .is_ok());
        assert!(validate_catalog_time_range(None, Some("2026-01-01T00:00:00Z")).is_ok());
        assert!(validate_catalog_time_range(
            Some("2026-01-02T00:00:00Z"),
            Some("2026-01-01T00:00:00Z")
        )
        .is_err());
        assert!(validate_catalog_time_range(Some("2026-01-01T00:00:00"), None).is_err());
        assert!(validate_catalog_time_range(Some("bad"), None).is_err());
    }

    #[test]
    fn catalog_target_requires_region_or_device_number() {
        for id in ["34", "3402", "340201", "34020101", "34020000001310000001"] {
            assert!(valid_catalog_target(id));
        }
        for id in ["", "3", "340", "34020x", "3402000000131000000x"] {
            assert!(!valid_catalog_target(id));
        }
    }
}

#[cfg(test)]
mod position_subscription_tests {
    use super::*;
    use axum::extract::{Query, State};

    /// DB 写失败（比如列缺失）不能被吞成"订阅已发送"—— 那会把静默失败
    /// 伪装成成功。此前 `unwrap_or_default()` 正是这样。
    #[tokio::test]
    async fn a_database_failure_on_position_subscription_is_reported() {
        let mut state = crate::test_support::app_state().await;
        // 设备在线，让 handler 走到"写库 + 发订阅"的主路径。
        use crate::sip::gb28181::register_nonce::RegistrationIngress;
        let sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        sip.device_manager()
            .register_authenticated(
                "34020000001320000001",
                "127.0.0.1:51000".parse().unwrap(),
                60,
                RegistrationIngress::Udp,
            )
            .await;
        state.sip_server = Some(std::sync::Arc::new(sip));
        // 把订阅写库要用的列弄没：UPDATE 会真的报错（而不是命中 0 行）。
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query("ALTER TABLE gb_device DROP COLUMN subscribe_cycle_for_mobile_position")
                .execute(p)
        })
        .unwrap();

        // DB 写失败要以 Err 形式浮上来，而不是被吞成"订阅已发送"。
        let response = subscribe_mobile_position(
            State(state),
            Query(SubscribePositionQuery {
                id: Some("34020000001320000001".into()),
                cycle: Some(5),
                interval: Some(5),
            }),
        )
        .await;
        let problem = response.expect_err("the DB failure was swallowed into a success");
        assert!(
            problem.to_string().contains("no such column"),
            "unexpected error: {problem}"
        );
    }
}

#[cfg(test)]
mod delete_not_found_tests {
    use super::*;
    use axum::extract::{Path, State};
    use axum::response::IntoResponse;

    const MISSING: &str = "34020000001329999999";

    /// 删一台不存在的设备必须回 404。此前无论删没删到都回「成功」，调用方分不出
    /// 「已删掉」和「本来就没有 / 已被别人删了」。
    #[tokio::test]
    async fn deleting_a_missing_device_is_a_404() {
        let state = crate::test_support::app_state().await;
        let error = device_delete(State(state), Path(MISSING.to_string()))
            .await
            .expect_err("a missing device must not be reported as deleted");
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::NOT_FOUND
        );
    }

    /// 删一台真实存在的设备仍是成功，并且行真的没了。
    #[tokio::test]
    async fn deleting_an_existing_device_succeeds() {
        let state = crate::test_support::app_state().await;
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(
                "INSERT INTO gb_device (device_id, name, create_time, update_time) \
                 VALUES ('34020000001320000123', '待删', '2026-01-01', '2026-01-01')",
            )
            .execute(p)
        })
        .unwrap();
        let removed = device_delete(
            State(state.clone()),
            Path("34020000001320000123".to_string()),
        )
        .await
        .unwrap();
        assert_eq!(removed.0.code, 0);
        let left: i64 = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM gb_device WHERE device_id = '34020000001320000123'",
            )
            .fetch_one(p)
        })
        .unwrap();
        assert_eq!(left, 0);
    }
}
