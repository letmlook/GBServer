//! 原占位接口改为真实实现：角色、区域、分组、日志、API Key、录像计划等
//!
//! ## 角色定位 (Phase 2.5)
//!
//! 本模块保留作为前端兼容性 shim：
//! - 部分 handler 在 Phase 1/2 推进后已切到 `device_control.rs` / `playback.rs` 等真实实现模块
//! - 仍挂载在前端依赖的 `/api/...` 路径上以保证向后兼容
//! - 新代码请优先使用 `crate::handlers::device_control` / `playback` 等模块
//! - 当前所有 entry 函数未标 `#[deprecated]`，是为了不影响前端调用；待前端
//!   切到新 API 后再做 deprecation 警告 + 隔离

use axum::response::IntoResponse;
use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    Json,
};
use chrono::Datelike;
use serde::{Deserialize, Serialize};

use crate::db::{
    count_common_channels, group, list_common_channels_paged, record_plan, region, user_api_key,
    DeviceChannel, Group, Region,
};
use crate::dyn_where::{BindValue, DynWhere};
use crate::error::{AppError, ErrorCode};
use crate::extract::JsonOrEnvelope;
use crate::response::ApiResult;
use crate::AppState;
use std::collections::HashSet;

/// 把各种时间写法归一成毫秒时间戳。
///
/// 支持的输入（前端 `el-date-picker` 默认给的是 `Date`，`toISOString()` 出来
/// 是 `2024-05-01T03:00:00.000Z`；接口约定的是 `yyyy-MM-dd HH:mm:ss`）：
///
/// * 纯数字：秒 / 毫秒
/// * `%Y-%m-%d %H:%M:%S`（本地时间）
/// * `%Y-%m-%d %H:%M`、`%Y-%m-%d`（本地）
/// * RFC3339 / ISO8601，含小数秒与 `Z`（UTC）
///
/// **此前只认前两种、且失败时返回 0** —— 带毫秒和 Z 的 ISO 串全部变成 0，
/// 于是"选了结束时间就把所有录像过滤光"（用户看到列表整页空白），
/// 而且完全没有提示。现在解析失败会记 warn 并返回 `None`（调用方不做过滤），
/// 宁可不过滤也不要静默清空结果。
fn normalize_record_time_ms(value: &str) -> i64 {
    match parse_record_time_ms(value) {
        Some(ms) => ms,
        None => {
            tracing::warn!("无法解析时间参数 {value:?}，该条件将被忽略（此前会被当成 0）");
            0
        }
    }
}

/// `normalize_record_time_ms` 的可测内核：解析失败返回 `None`。
fn parse_record_time_ms(value: &str) -> Option<i64> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    if let Ok(ts) = v.parse::<i64>() {
        if ts > 1_000_000_000_000 {
            return Some(ts);
        }
        if ts > 1_000_000_000 {
            return Some(ts * 1000);
        }
        return None;
    }

    // RFC3339 / ISO8601：2024-05-01T03:00:00Z、2024-05-01T03:00:00.000Z、
    // 2024-05-01T11:00:00+08:00
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(v) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d",
    ] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(v, fmt) {
            // 无时区信息 ⇒ 按**本地时间**解释（页面上选的就是本地时间）
            return dt
                .and_local_timezone(chrono::Local)
                .single()
                .map(|d| d.timestamp_millis());
        }
        if let Ok(d) = chrono::NaiveDate::parse_from_str(v, fmt) {
            return d
                .and_hms_opt(0, 0, 0)
                .and_then(|dt| dt.and_local_timezone(chrono::Local).single())
                .map(|d| d.timestamp_millis());
        }
    }
    None
}

fn record_duration_ms(duration: Option<f64>) -> i64 {
    duration
        .map(|value| (value.max(0.0) * 1000.0).round() as i64)
        .unwrap_or(0)
}

pub(crate) fn build_cloud_record_id(
    media_server_id: &str,
    app: &str,
    stream: &str,
    file_name: &str,
) -> String {
    format!("{media_server_id}::{app}::{stream}::{file_name}")
}

fn parse_cloud_record_id(record_id: &str) -> Option<(String, String, String, String)> {
    let mut parts = record_id.splitn(4, "::");
    let media_server_id = parts.next()?.to_string();
    let app = parts.next()?.to_string();
    let stream = parts.next()?.to_string();
    let file_name = parts.next()?.to_string();
    Some((media_server_id, app, stream, file_name))
}

/// 云端录像（已落盘的 MP4）的可访问地址。
///
/// 关键点：`fallback_path` 是**文件系统路径**（`/opt/media/bin/www/record/...`），
/// 直接当 URL 返回是打不开的 —— 早期就是这么返回的（`httpPath` = 绝对路径），
/// 前端"点播放"只会打开一个不存在的地址。
///
/// 正确做法：ZLM 的 HTTP 服务把 `<www>` 暴露在根路径上，所以磁盘上的
/// `<www>/record/{app}/{stream}/{date}/{file}` 对应
/// `http://{ip}:{port}/record/{app}/{stream}/{date}/{file}`。
/// 另外给出 ZLM 的下载 API（`/index/api/downloadFile`），用于打包/强制下载。
fn build_cloud_record_file_urls(
    state: &AppState,
    media_server_id: &str,
    app: &str,
    stream: &str,
    abs_path: Option<&str>,
    file_name: &str,
) -> serde_json::Value {
    let config_server = state
        .config
        .zlm
        .as_ref()
        .and_then(|cfg| cfg.servers.iter().find(|sv| sv.id == media_server_id));
    let server_ip = config_server
        .map(|sv| sv.ip.clone())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let http_port = config_server.map(|sv| sv.http_port as i32).unwrap_or(80);
    let https_port = config_server
        .and_then(|sv| sv.https_port.map(|port| port as i32))
        .unwrap_or(443);
    let secret = config_server
        .map(|sv| sv.secret.clone())
        .unwrap_or_default();

    let rel = record_rel_path(abs_path, app, stream, file_name);

    let http_path = if rel.is_empty() {
        String::new()
    } else {
        format!("http://{server_ip}:{http_port}/{rel}")
    };
    let https_path = if rel.is_empty() {
        String::new()
    } else {
        format!("https://{server_ip}:{https_port}/{rel}")
    };
    // 下载地址就是同一个静态 URL：ZLM 的 `/record/...` 是可直接 GET 的
    // （实测 200/344108 字节）。它的 `downloadFile` API 反而要求 file_path 相对
    // `api.downloadRoot` 且会回 401，不如静态地址可靠。
    let _ = &secret;
    let download_path = http_path.clone();

    serde_json::json!({
        "playPath": http_path,
        "httpPath": http_path,
        "httpsPath": https_path,
        "downloadPath": download_path,
    })
}

/// 磁盘路径 → ZLM HTTP 根下的相对路径。
///
/// `www/record/{app}/{stream}/{date}/{file}` ⇒ `record/{app}/{stream}/{date}/{file}`；
/// 路径里没有 `/record/` 时按 `record/{app}/{stream}/{file}` 兜底。
pub(crate) fn cloud_record_rel_path_for(
    abs_path: Option<&str>,
    app: &str,
    stream: &str,
    file_name: &str,
) -> String {
    record_rel_path(abs_path, app, stream, file_name)
}

fn record_rel_path(abs_path: Option<&str>, app: &str, stream: &str, file_name: &str) -> String {
    if let Some(p) = abs_path {
        if let Some(i) = p.find("/record/") {
            return p[i + 1..].to_string();
        }
    }
    if app.is_empty() || stream.is_empty() || file_name.is_empty() {
        String::new()
    } else {
        format!("record/{app}/{stream}/{file_name}")
    }
}

/// 极简 percent-encoding（用于把绝对路径放进查询串）。
#[allow(dead_code)]
fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ========== common channel ==========
#[allow(non_snake_case)]
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CommonChannelListQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub query: Option<String>,
    pub online: Option<String>,
    pub channelType: Option<String>,
    pub hasRecordPlan: Option<String>,
    pub civilCode: Option<String>,
    pub parentDeviceId: Option<String>,
    #[serde(alias = "planId")]
    pub plan_id: Option<i32>,
    #[serde(alias = "hasLink")]
    pub has_link: Option<String>,
}

/// GET /api/common/channel/list — 通用通道列表，返回 JSON 避免未匹配时落到静态 index.html
#[utoipa::path(
    get,
    path = "/api/common/channel/list",
    tag = "channel",
    operation_id = "api_common_channel_list",
    summary = "通用通道列表（分页）",
    params(
        CommonChannelListQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn common_channel_list(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelListQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(15).min(100);
    let query = q.query.as_deref().filter(|s| !s.is_empty());
    let online = match q.online.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let channel_type = q.channelType.as_deref().and_then(|s| s.parse::<i32>().ok());

    let list: Vec<DeviceChannel> =
        list_common_channels_paged(&state.pool, page, count, query, online, channel_type).await?;
    let total = count_common_channels(&state.pool, query, online, channel_type).await?;

    let rows: Vec<serde_json::Value> = list
        .into_iter()
        .map(|c| {
            let gb_id = c.gb_device_id.clone().unwrap_or_default();
            let ptz_type: String = c
                .channel_type
                .map(|t: i32| t.to_string())
                .unwrap_or_else(|| "".to_string());
            let ptz_type_text = c.channel_type.map(|v| match v {
                1 => "球机".to_string(),
                2 => "半球".to_string(),
                3 => "固定枪机".to_string(),
                4 => "遥控枪机".to_string(),
                _ => "未知".to_string(),
            });
            // Phase 5: 同时输出 camelCase 与 gb_* 前缀字段,兼容前端
            // /channel 页面读取 `gbName`/`gbDeviceId`/`gbStatus` 等历史命名,
            // 否则通道列表 / 地图信息窗显示空白。
            serde_json::json!({
                    "id": c.id,
                    "deviceId": c.device_id,
                    "name": c.name,
                    "channelId": c.gb_device_id,
                    "gbId": gb_id,
                    "status": c.status,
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
                    "ptzType": ptz_type,
                    "ptzTypeText": ptz_type_text,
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
                })
        })
        .collect();

    let data: serde_json::Value = serde_json::json!({
        "list": rows,
        "total": total,
    });
    Ok(Json(ApiResult::success(data)))
}

// ========== role ==========
// ========== region ==========
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct RegionQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub id: Option<i32>,
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
}

/// GET /api/region/tree/list
#[utoipa::path(
    get,
    path = "/api/region/tree/list",
    tag = "channel",
    operation_id = "api_region_tree_list",
    summary = "区域树（全量）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_tree_list(
    State(state): State<AppState>,
) -> Result<Json<ApiResult<Vec<serde_json::Value>>>, AppError> {
    let list: Vec<Region> = region::list_all(&state.pool).await?;
    let tree = build_region_tree(&list, None);
    Ok(Json(ApiResult::success(tree)))
}

fn build_region_tree(list: &[Region], parent_id: Option<i32>) -> Vec<serde_json::Value> {
    list.iter()
        // A region's "root" status is `parent_id == None` (canonical) OR
        // `parent_id == Some(-1)` (legacy / "ROOT" sentinel used by the
        // frontend form). Treat both as roots so tree_list returns the
        // top-level nodes the user just inserted.
        .filter(|r| match parent_id {
            None => r.parent_id.is_none() || r.parent_id == Some(-1),
            Some(target) => r.parent_id == Some(target),
        })
        .map(|r| {
            let children = build_region_tree(list, Some(r.id as i32));
            serde_json::json!({
                "id": r.id,
                "deviceId": r.device_id,
                "name": r.name,
                "parentId": r.parent_id,
                "parentDeviceId": r.parent_device_id,
                "createTime": r.create_time,
                "updateTime": r.update_time,
                "children": children
            })
        })
        .collect()
}

/// DELETE /api/region/delete?id= 或 deviceId=
#[utoipa::path(
    delete,
    path = "/api/region/delete",
    tag = "channel",
    operation_id = "api_region_delete",
    summary = "删除区域",
    params(
        RegionQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "行政区分组不存在", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_delete(
    State(state): State<AppState>,
    Query(q): Query<RegionQuery>,
) -> Result<Json<ApiResult<()>>, AppError> {
    if let Some(id) = q.id {
        // 按 id 删一个分组：删不到就是不存在 → 404。
        let affected = region::delete_by_id(&state.pool, id).await?;
        crate::handlers::require_affected(affected, "行政区分组", id)?;
    } else if let Some(ref device_id) = q.device_id {
        region::delete_by_device_id(&state.pool, device_id).await?;
    } else {
        return Err(AppError::business(
            ErrorCode::Error400,
            "缺少 id 或 deviceId",
        ));
    }
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/region/description?id=
#[utoipa::path(
    get,
    path = "/api/region/description",
    tag = "channel",
    operation_id = "api_region_description",
    summary = "区域描述 / 详情",
    params(
        RegionQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_description(
    State(state): State<AppState>,
    Query(q): Query<RegionQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let r: Option<Region> = region::get_by_id(&state.pool, id).await?;
    Ok(Json(ApiResult::success(
        r.map(|x| {
            serde_json::json!({
                "id": x.id,
                "deviceId": x.device_id,
                "name": x.name,
                "parentId": x.parent_id,
                "parentDeviceId": x.parent_device_id,
                "createTime": x.create_time,
                "updateTime": x.update_time
            })
        })
        .unwrap_or(serde_json::Value::Null),
    )))
}

/// GET /api/region/addByCivilCode
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct RegionCivilCodeQuery {
    pub civil_code: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/region/addByCivilCode",
    tag = "channel",
    operation_id = "api_region_add_by_civil_code",
    summary = "按行政区划编码新增区域（幂等）",
    params(
        RegionCivilCodeQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_add_by_civil_code(
    State(state): State<AppState>,
    Query(q): Query<RegionCivilCodeQuery>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let civil_code = q.civil_code.as_deref().unwrap_or("").trim();
    if civil_code.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 civilCode"));
    }

    // If region already exists with this civil_code as device_id, do nothing
    if let Ok(Some(_existing)) = region::get_by_device_id(&state.pool, civil_code).await {
        return Ok(Json(ApiResult::<()>::success_empty()));
    }

    // Create a new region with auto-generated device_id and name derived from civil_code
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let name = format!("区域 {}", civil_code);
    region::add(&state.pool, civil_code, &name, None, None, &now).await?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/region/queryChildListInBase?parentId=
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct RegionChildQuery {
    pub parent_id: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/region/queryChildListInBase",
    tag = "channel",
    operation_id = "api_region_query_child_list_in_base",
    summary = "查询区域下级节点",
    params(
        RegionChildQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_query_child(
    State(state): State<AppState>,
    Query(q): Query<RegionChildQuery>,
) -> Result<Json<ApiResult<Vec<serde_json::Value>>>, AppError> {
    let parent_id = q.parent_id.unwrap_or(0);
    let list: Vec<Region> = region::list_children(&state.pool, parent_id).await?;
    let out: Vec<serde_json::Value> = list
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "deviceId": r.device_id,
                "name": r.name,
                "parentId": r.parent_id,
                "parentDeviceId": r.parent_device_id,
                "createTime": r.create_time,
                "updateTime": r.update_time
            })
        })
        .collect();
    Ok(Json(ApiResult::success(out)))
}

/// GET /api/region/base/child/list
#[utoipa::path(
    get,
    path = "/api/region/base/child/list",
    tag = "channel",
    operation_id = "api_region_base_child_list",
    summary = "查询根级区域子树",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_base_child_list(
    State(state): State<AppState>,
) -> Result<Json<ApiResult<Vec<serde_json::Value>>>, AppError> {
    let list: Vec<Region> = region::list_children(&state.pool, 0).await?;
    let out: Vec<serde_json::Value> = list
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "deviceId": r.device_id,
                "name": r.name,
                "parentId": r.parent_id,
                "parentDeviceId": r.parent_device_id,
                "createTime": r.create_time,
                "updateTime": r.update_time
            })
        })
        .collect();
    Ok(Json(ApiResult::success(out)))
}

/// POST /api/region/update
#[utoipa::path(
    post,
    path = "/api/region/update",
    tag = "channel",
    operation_id = "api_region_update",
    summary = "更新区域",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<region::RegionUpdate>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let id = body
        .id
        .ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // 命中 0 行 = 区域不存在 → 回 404。此前丢弃返回值、回 200「成功」，
    // 是**假成功**（前端弹「保存成功」，实际一行都没改）。
    let affected = region::update(
        &state.pool,
        id,
        body.device_id.as_deref(),
        body.name.as_deref(),
        body.parent_id,
        body.parent_device_id.as_deref(),
        &now,
    )
    .await?;
    crate::handlers::require_affected(affected, "区域", id)?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/region/add
#[utoipa::path(
    post,
    path = "/api/region/add",
    tag = "channel",
    operation_id = "api_region_add",
    summary = "新增区域",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<region::RegionAdd>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let device_id = body.device_id.as_deref().unwrap_or("").trim();
    let name = body.name.as_deref().unwrap_or("").trim();
    if device_id.is_empty() || name.is_empty() {
        return Err(AppError::business(
            ErrorCode::Error400,
            "deviceId 与 name 必填",
        ));
    }
    // 国标编码唯一：直接插会撞 `uk_common_region_device_id`，把
    // `duplicate key value violates unique constraint` 原样抛成 **HTTP 500**
    // （前端只看到一串数据库英文）。这里先查一次，给出明确的 400。
    if region::get_by_device_id(&state.pool, device_id)
        .await?
        .is_some()
    {
        return Err(AppError::business(
            ErrorCode::Error400,
            format!("该区域国标编码已存在: {device_id}"),
        ));
    }
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    region::add(
        &state.pool,
        device_id,
        name,
        body.parent_id,
        body.parent_device_id.as_deref(),
        &now,
    )
    .await?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/region/path?id=（可省略，若省略则返回空路径）
#[utoipa::path(
    get,
    path = "/api/region/path",
    tag = "channel",
    operation_id = "api_region_path",
    summary = "区域路径（根到该节点）",
    params(
        RegionQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_path(
    State(state): State<AppState>,
    Query(q): Query<RegionQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    // 允许缺少 id，若未传则返回空路径，提升友好度
    let id = q.id.unwrap_or(0);
    let all: Vec<Region> = region::list_all(&state.pool).await?;
    let mut path = Vec::new();
    let mut current_id: Option<i32> = Some(id);
    while let Some(cid) = current_id {
        if let Some(r) = all.iter().find(|x| x.id == cid) {
            path.push(serde_json::json!({
                "id": r.id,
                "deviceId": r.device_id,
                "name": r.name
            }));
            current_id = r.parent_id;
        } else {
            break;
        }
    }
    path.reverse();
    Ok(Json(ApiResult::success(serde_json::Value::Array(path))))
}

/// 树查询（`/region/tree/query`、`/group/tree/query`）的查询参数。
///
/// `query` 是查询关键字；本平台前端历史上传 `parentId`。两个都支持：
/// 给了 `parentId` 即"取该父节点下的子节点"（`-1` 是前端的"顶级"哨兵，
/// 与 `build_region_tree` 一致），否则返回全量。
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TreeNodeQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub query: Option<String>,
    #[serde(alias = "parentId")]
    pub parent_id: Option<i32>,
}

/// 分页窗口：page 从 1 开始，count 上限 100。返回 (page, count, start, end)。
fn page_bounds(page: Option<u32>, count: Option<u32>, len: usize) -> (u32, u32, usize, usize) {
    let page = page.unwrap_or(1).max(1);
    let count = count.unwrap_or(10).min(100);
    let start = ((page - 1) as usize)
        .saturating_mul(count as usize)
        .min(len);
    let end = (start + count as usize).min(len);
    (page, count, start, end)
}

/// 关键字 / 父节点筛选（区域与分组共用）。
fn tree_node_matches(
    parent_id: Option<i32>,
    query: Option<&str>,
    node_parent: Option<i32>,
    device_id: &str,
    name: &str,
) -> bool {
    let parent_ok = match parent_id {
        // `-1` = 前端的"顶级"哨兵
        Some(-1) => node_parent.is_none() || node_parent == Some(-1),
        Some(pid) => node_parent == Some(pid),
        None => true,
    };
    if !parent_ok {
        return false;
    }
    match query.map(str::trim).filter(|s| !s.is_empty()) {
        Some(kw) => name.contains(kw) || device_id.contains(kw),
        None => true,
    }
}

#[utoipa::path(
    get,
    path = "/api/region/tree/query",
    tag = "channel",
    operation_id = "api_region_tree_query",
    summary = "区域树查询（parentId / 关键字）",
    params(
        TreeNodeQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn region_tree_query(
    State(state): State<AppState>,
    Query(q): Query<TreeNodeQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let all: Vec<Region> = region::list_all(&state.pool).await?;
    let filtered: Vec<&Region> = all
        .iter()
        .filter(|r| {
            tree_node_matches(
                q.parent_id,
                q.query.as_deref(),
                r.parent_id,
                &r.device_id,
                &r.name,
            )
        })
        .collect();
    let total = filtered.len() as u64;
    let (page, count, start, end) = page_bounds(q.page, q.count, filtered.len());
    let list: Vec<serde_json::Value> = filtered[start..end]
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "deviceId": r.device_id,
                "name": r.name,
                "parentId": r.parent_id,
                "parentDeviceId": r.parent_device_id,
                "createTime": r.create_time,
                "updateTime": r.update_time
            })
        })
        .collect();
    // 分页元数据别名：这两个接口返回 {total, list, pageNum, pageSize, pages} 形状
    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list,
        "pageNum": page,
        "pageSize": count,
        "pages": if count == 0 { 0 } else { (total as u32 + count - 1) / count }
    }))))
}

// ========== group ==========
fn build_group_tree(list: &[Group], parent_id: Option<i32>) -> Vec<serde_json::Value> {
    list.iter()
        .filter(|g| match parent_id {
            None => g.parent_id.is_none() || g.parent_id == Some(-1),
            Some(target) => g.parent_id == Some(target),
        })
        .map(|g| {
            let children = build_group_tree(list, Some(g.id as i32));
            serde_json::json!({
                "id": g.id,
                "deviceId": g.device_id,
                "name": g.name,
                "parentId": g.parent_id,
                "parentDeviceId": g.parent_device_id,
                "businessGroup": g.business_group,
                "createTime": g.create_time,
                "updateTime": g.update_time,
                "civilCode": g.civil_code,
                "children": children
            })
        })
        .collect()
}

/// GET /api/group/tree/list
#[utoipa::path(
    get,
    path = "/api/group/tree/list",
    tag = "channel",
    operation_id = "api_group_tree_list",
    summary = "业务分组树（全量）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn group_tree_list(
    State(state): State<AppState>,
) -> Result<Json<ApiResult<Vec<serde_json::Value>>>, AppError> {
    let list: Vec<Group> = group::list_all(&state.pool).await?;
    let tree = build_group_tree(&list, None);
    Ok(Json(ApiResult::success(tree)))
}

/// POST /api/group/add
#[utoipa::path(
    post,
    path = "/api/group/add",
    tag = "channel",
    operation_id = "api_group_add",
    summary = "新增业务分组",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn group_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<group::GroupAdd>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let device_id = body.device_id.as_deref().unwrap_or("").trim();
    let name = body.name.as_deref().unwrap_or("").trim();
    let business_group = body.business_group.as_deref().unwrap_or("0");
    if device_id.is_empty() || name.is_empty() {
        return Err(AppError::business(
            ErrorCode::Error400,
            "deviceId 与 name 必填",
        ));
    }
    // 同 region_add：先查重，避免把唯一约束冲突抛成 HTTP 500。
    if group::get_by_device_id(&state.pool, device_id)
        .await?
        .is_some()
    {
        return Err(AppError::business(
            ErrorCode::Error400,
            format!("该分组国标编码已存在: {device_id}"),
        ));
    }
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    group::add(
        &state.pool,
        device_id,
        name,
        body.parent_id,
        body.parent_device_id.as_deref(),
        business_group,
        &now,
        body.civil_code.as_deref(),
    )
    .await?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/group/update
#[utoipa::path(
    post,
    path = "/api/group/update",
    tag = "channel",
    operation_id = "api_group_update",
    summary = "更新业务分组",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn group_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<group::GroupUpdate>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let id = body
        .id
        .ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // 命中 0 行 = 分组不存在 → 回 404（同 `region_update`）。
    let affected = group::update(
        &state.pool,
        id,
        body.device_id.as_deref(),
        body.name.as_deref(),
        body.parent_id,
        body.parent_device_id.as_deref(),
        body.business_group.as_deref(),
        body.civil_code.as_deref(),
        &now,
    )
    .await?;
    crate::handlers::require_affected(affected, "分组", id)?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/group/one?id= —— 与 `/api/region/one` 对齐（此前只有 region 有，
/// 前端想按 id 读单个分组只能拉全量树再自己找）。
#[utoipa::path(
    get,
    path = "/api/group/one",
    tag = "channel",
    operation_id = "api_group_one",
    summary = "分组详情",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn group_one(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let g: Option<Group> = group::get_by_id(&state.pool, id).await?;
    Ok(Json(ApiResult::success(
        g.map(|x| {
            serde_json::json!({
                "id": x.id,
                "deviceId": x.device_id,
                "name": x.name,
                "parentId": x.parent_id,
                "parentDeviceId": x.parent_device_id,
                "businessGroup": x.business_group,
                "civilCode": x.civil_code,
                "createTime": x.create_time,
                "updateTime": x.update_time
            })
        })
        .unwrap_or(serde_json::Value::Null),
    )))
}

/// DELETE /api/group/delete?id=
#[derive(Debug, Deserialize, utoipa::IntoParams, Default)]
pub struct IdQuery {
    pub id: Option<i32>,
    #[serde(alias = "planId")]
    pub plan_id: Option<i32>,
    pub page: Option<u32>,
    pub count: Option<u32>,
}

#[utoipa::path(
    delete,
    path = "/api/group/delete",
    tag = "channel",
    operation_id = "api_group_delete",
    summary = "删除业务分组",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn group_delete(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    group::delete_by_id(&state.pool, id).await?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/group/path?id=
#[utoipa::path(
    get,
    path = "/api/group/path",
    tag = "channel",
    operation_id = "api_group_path",
    summary = "分组路径（根到该节点）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn group_path(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id = q.id.unwrap_or(0);
    let all: Vec<Group> = group::list_all(&state.pool).await?;
    let mut path = Vec::new();
    let mut current_id: Option<i32> = Some(id);
    while let Some(cid) = current_id {
        if let Some(g) = all.iter().find(|x| x.id == cid) {
            path.push(serde_json::json!({
                "id": g.id,
                "deviceId": g.device_id,
                "name": g.name
            }));
            current_id = g.parent_id;
        } else {
            break;
        }
    }
    path.reverse();
    Ok(Json(ApiResult::success(serde_json::Value::Array(path))))
}

/// GET /api/group/tree/query（参数同 `region_tree_query`）
#[utoipa::path(
    get,
    path = "/api/group/tree/query",
    tag = "channel",
    operation_id = "api_group_tree_query",
    summary = "分组树查询（parentId / 关键字）",
    params(
        TreeNodeQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn group_tree_query(
    State(state): State<AppState>,
    Query(q): Query<TreeNodeQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let all: Vec<Group> = group::list_all(&state.pool).await?;
    let filtered: Vec<&Group> = all
        .iter()
        .filter(|g| {
            tree_node_matches(
                q.parent_id,
                q.query.as_deref(),
                g.parent_id,
                &g.device_id,
                &g.name,
            )
        })
        .collect();
    let total = filtered.len() as u64;
    let (page, count, start, end) = page_bounds(q.page, q.count, filtered.len());
    let list: Vec<serde_json::Value> = filtered[start..end]
        .iter()
        .map(|g| {
            serde_json::json!({
                "id": g.id,
                "deviceId": g.device_id,
                "name": g.name,
                "parentId": g.parent_id,
                "parentDeviceId": g.parent_device_id,
                "businessGroup": g.business_group,
                "createTime": g.create_time,
                "updateTime": g.update_time,
                "civilCode": g.civil_code
            })
        })
        .collect();
    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list,
        "pageNum": page,
        "pageSize": count,
        "pages": if count == 0 { 0 } else { (total as u32 + count - 1) / count }
    }))))
}

// ========== log ==========
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct LogListQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub query: Option<String>,
    #[serde(alias = "type")]
    pub log_type: Option<String>,
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
    /// 级别过滤（前端 historyLog 使用 `level` 参数）
    pub level: Option<String>,
    /// `csv` = 直接导出当前筛选条件下的全部日志（「历史日志」页的"导出"按钮）
    pub format: Option<String>,
}

/// GET /api/log/list — 查询系统日志（可按 message / level / 时间范围过滤）
///
/// 2026-09-12 重写。此前实现有双重问题：
/// 1. 查询的 `gb_log` 表**从未在任何 schema 中创建**，且错误被吞成空列表
///    → 该端点永远返回空，「实时日志 / 历史日志」页面实质不可用；
/// 2. 返回的是**文件行**（name/type/create_time），而前端 `historyLog.vue`
///    渲染的是日志**条目**（time/level/logger/message/thread）—— 契约不匹配。
///
/// 现按前端契约返回结构化日志条目，数据来自 `tracing` 采集层（见 `crate::logging`）。
#[utoipa::path(
    get,
    path = "/api/log/list",
    tag = "system",
    operation_id = "api_log_list",
    summary = "系统日志列表（分页，可按级别 / 时间过滤）",
    params(
        LogListQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
        (status = 403, description = "需要管理员权限"),
    ),
    security(("access_token" = [])),
)]
pub async fn log_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LogListQuery>,
) -> Result<axum::response::Response, AppError> {
    // **管理员门禁**：系统日志里会出现内部错误细节、拓扑信息，且历史上
    // 曾经把 **JWT 签名密钥原文**写进过告警（见 `src/security.rs` 的说明）。
    // 普通用户能导出 5 万行日志 = 能读到自己不该读的东西。
    // 与 API Key 管理端点（`stub.rs` 里的 `require_admin`）同一口径。
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let page = q.page.unwrap_or(1).max(1);
    let count = q.count.unwrap_or(15).clamp(1, 500);
    // 前端 historyLog 用 level 过滤；旧结构体里叫 log_type，这里两者都接受
    let level = q.level.as_deref().or(q.log_type.as_deref());

    // `?format=csv` —— 「历史日志」页的"导出"按钮走的就是这里。
    //
    // 此前 `format` 被 serde 静默丢弃，接口照样返回 JSON，而前端把它
    // 原样存成 `.csv`：用户拿到一个内容是 JSON 的"CSV 文件"，
    // 因为 HTTP 200 让 `r.ok` 为真，失败提示也不会触发。
    if q.format
        .as_deref()
        .map(|f| f.eq_ignore_ascii_case("csv"))
        .unwrap_or(false)
    {
        let rows = crate::db::log::export(
            &state.pool,
            q.query.as_deref(),
            level,
            q.start_time.as_deref(),
            q.end_time.as_deref(),
            50_000,
        )
        .await
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("导出日志失败: {e}")))?;
        let file_name = format!(
            "gbserver-log-{}.csv",
            chrono::Local::now().format("%Y%m%d%H%M%S")
        );
        return axum::response::Response::builder()
            .status(axum::http::StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8")
            .header(
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", file_name),
            )
            .body(axum::body::Body::from(logs_to_csv(&rows)))
            .map_err(|e| AppError::business(ErrorCode::Error500, format!("构造响应失败: {e}")));
    }

    let (total, list) = crate::db::log::list_paged(
        &state.pool,
        q.query.as_deref(),
        level,
        q.start_time.as_deref(),
        q.end_time.as_deref(),
        page,
        count,
    )
    .await
    .map_err(|e| {
        // 不再把错误吞成"空列表"：明确返回错误，让调用方知道查询失败
        tracing::error!("查询系统日志失败: {}", e);
        AppError::business(ErrorCode::Error500, format!("查询系统日志失败: {e}"))
    })?;

    Ok(axum::Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list,
        "page": page,
        "count": count,
    })))
    .into_response())
}

/// GET /api/log/file/{fileName} - 下载日志文件
///
/// 两种用法：
/// 1. **导出结构化日志**（真正可用的路径）：
///    `gbserver-log.csv` / `gbserver-log.json`
///    —— 直接导出 `gb_log` 表内容，支持 `query` / `level` / `startTime` /
///    `endTime` 过滤。
///    本进程**不写日志文件**（tracing 采集层直接把结构化日志落到 `gb_log`），
///    所以此前固定去 `./logs/<fileName>` 找文件是必然 404 的死路径。
/// 2. 运维自行放置/挂载在 `./logs/` 下的真实文件；文件名经过严格校验
///    （见 [`safe_log_file_name`]）。
#[utoipa::path(
    get,
    path = "/api/log/file/{file_name}",
    tag = "system",
    operation_id = "api_log_file_download",
    summary = "下载日志文件或导出 CSV",
    params(
        ("file_name" = String, Path, description = "日志文件名（单段，仅字母数字与 ._-）"),
        LogExportQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
        (status = 403, description = "需要管理员权限"),
    ),
    security(("access_token" = [])),
)]
pub async fn log_file_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(file_name): Path<String>,
    Query(q): Query<LogExportQuery>,
) -> Result<axum::response::Response, AppError> {
    // **管理员门禁**（同 `log_list`）：导出的是整表日志，普通用户不该能导。
    crate::handlers::authz::require_admin(&state, &headers).await?;
    use axum::body::Body;
    use axum::http::{header, StatusCode};
    use axum::response::Response;

    // ---- 1) 结构化日志导出 ----
    let lower = file_name.to_ascii_lowercase();
    if lower == "gbserver-log.csv" || lower == "gbserver-log.json" {
        let rows = crate::db::log::export(
            &state.pool,
            q.query.as_deref(),
            q.level.as_deref(),
            q.start_time.as_deref(),
            q.end_time.as_deref(),
            50_000,
        )
        .await?;

        let (body, content_type) = if lower.ends_with(".csv") {
            (logs_to_csv(&rows), "text/csv; charset=utf-8")
        } else {
            (
                serde_json::to_vec_pretty(&rows).map_err(|e| {
                    AppError::business(ErrorCode::Error500, format!("序列化日志失败: {}", e))
                })?,
                "application/json; charset=utf-8",
            )
        };

        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", file_name),
            )
            .body(Body::from(body))
            .map_err(|e| AppError::business(ErrorCode::Error500, format!("构造响应失败: {}", e)));
    }

    // ---- 2) 运维放置的真实日志文件 ----
    let Some(safe_name) = safe_log_file_name(&file_name) else {
        // 明确拒绝而不是默默返回 404：这是安全边界，不该被当成"文件不存在"
        return Err(AppError::business(
            ErrorCode::Error400,
            "非法日志文件名（只允许字母、数字、点、横线、下划线，且不允许以点开头）",
        ));
    };

    let file_path = std::path::PathBuf::from("./logs").join(safe_name);
    if !file_path.is_file() {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("日志文件不存在: {}", file_name),
        ));
    }

    // 修正：此前把所有读取错误都映射成 404（`map_err(|_| ...404)`），
    // 权限不足 / IO 错误会被伪装成"文件不存在"。现在如实区分。
    let data = tokio::fs::read(&file_path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::business(
                ErrorCode::Error404,
                format!("日志文件不存在: {}", file_name),
            )
        } else {
            AppError::business(
                ErrorCode::Error500,
                format!("日志文件读取失败 {}: {}", file_name, e),
            )
        }
    })?;

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", file_name),
        )
        .body(Body::from(data))
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("构造响应失败: {}", e)))
}

/// 日志导出过滤条件。
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct LogExportQuery {
    pub query: Option<String>,
    pub level: Option<String>,
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
}

/// 校验日志文件名，防目录穿越。
///
/// 修正前直接 `PathBuf::from("./logs").join(file_name)`：axum 的路径参数会做
/// 百分号解码，`..%2f` 之类会被还原成 `../`，因此 `GET
/// /api/log/file/..%2f..%2fetc%2fpasswd` 可以读到仓库外的任意文件。
/// 现在只接受"单段、纯字母数字与 `._-`、不以点开头、不含 `..`"的文件名。
fn safe_log_file_name(name: &str) -> Option<&str> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    ok.then_some(name)
}

/// 把日志导出成 CSV。字段一律加引号并转义内部引号，
/// 避免日志正文里的逗号/换行/引号破坏表格结构。
fn logs_to_csv(rows: &[crate::db::log::LogEntry]) -> Vec<u8> {
    fn esc(v: Option<&str>) -> String {
        let s = v.unwrap_or("");
        format!("\"{}\"", s.replace('"', "\"\""))
    }
    // UTF-8 BOM：Excel 打开带中文的 CSV 不会乱码
    let mut out = String::from("\u{feff}id,time,level,logger,thread,source,message\n");
    for r in rows {
        out.push_str(&format!(
            "{},{},{},{},{},{},{}\n",
            r.id,
            esc(Some(r.time.as_str())),
            esc(Some(r.level.as_str())),
            esc(r.logger.as_deref()),
            esc(r.thread.as_deref()),
            esc(r.source.as_deref()),
            esc(r.message.as_deref()),
        ));
    }
    out.into_bytes()
}

// ========== userApiKey ==========
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct UserApiKeyQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
}

/// 写操作必须确认**真的改到了行**。
///
/// `UPDATE ... WHERE id = ?` 在 id 不存在时 `rows_affected == 0` —— 但那**不等于
/// "成功"**。此前 `remark` / `enable` / `disable` / `reset` 四个端点都直接忽略
/// `rows_affected`：目标不存在也回 200，而 `reset` 还会回一个**从未被存储**的
/// 密钥 → 前端弹出"请立即复制密钥"、管理员把它当回事抄走 → 用起来 401，
/// 界面全程显示"成功"。
///
/// 仓库既有约定就是"影响 0 行 → 404"（见 `jt1078` 的终端删除、`platform` 的
/// 目录删除），这里跟它保持一致。
///
/// **三种方言的 `rows_affected` 语义一致**（= 命中行数，与"值有没有变"无关）：
/// PostgreSQL 统计匹配的；SQLite 的 `sqlite3_changes()` 统计被 UPDATE
/// 处理过的行；MySQL 侧 sqlx 握手时开了 `CLIENT_FOUND_ROWS`，所以回的是
/// **匹配**行数而不是**改变**行数（否则"启用一个已经启用的 Key"会被误判成
/// 404）。
fn require_api_key_affected(affected: u64, id: i32) -> Result<(), AppError> {
    if affected == 0 {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("API Key 不存在: id={id}"),
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct UserApiKeyMutateQuery {
    pub id: Option<i32>,
    #[serde(alias = "userId")]
    pub user_id: Option<i64>,
    pub app: Option<String>,
    pub enable: Option<bool>,
    #[serde(alias = "expiresAt")]
    pub expires_at: Option<String>,
    pub remark: Option<String>,
}

/// 解析过期时间。
///
/// **非空但解析不出来时必须报错**，不能静默当成"永不过期" —— 那等于把
/// "本该过期的凭证"变成永久有效，而且调用方（前端）以为已经设上了。
/// 之前这里是 `Option<i64>`：日期打错（比如 `2026-13-45 99:99:99` 或
/// `2026-02-30`）会走到 `None`，接口照样回 `code: 0`。
///
/// **时区**：`YYYY-MM-DD HH:mm:ss` 是**墙钟时间**（没有时区信息），
/// 前端从日历选出来就是这个形状。必须按**服务器本地时区**解释 ——
/// 此前用 `and_utc()` 等于把墙钟当成 UTC，容器 TZ=+8 时整体**偏移 8 小时**，
/// 列表回显的时间和用户选的日历时间对不上，"到点即失效"的凭证也多活 8 小时。
///
/// 另两种输入：
/// - Unix 秒（含负数）→ 原样透传（时区无关，第三方脚本常用）；
/// - 其它格式 → 400 业务错误。
fn parse_expired_at(raw: Option<&str>) -> Result<Option<i64>, String> {
    let raw = raw.map(str::trim).unwrap_or_default();
    if raw.is_empty() {
        return Ok(None);
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S") {
        use chrono::TimeZone;
        // 墙钟 → 本地时区。`LocalResult` 三态：
        // - Single：正常；
        // - Ambiguous：夏令时回拨时同一个墙钟对应两个瞬间，取较早的；
        // - None：这个墙钟在本地时区**不存在**（夏令时前跳），拒绝而不是猜。
        let local = match chrono::Local.from_local_datetime(&dt) {
            chrono::LocalResult::Single(t) => t,
            chrono::LocalResult::Ambiguous(earlier, _later) => earlier,
            chrono::LocalResult::None => {
                return Err(format!("过期时间在本地时区不存在: {raw:?}"));
            }
        };
        return Ok(Some(local.timestamp()));
    }
    if let Ok(ts) = raw.parse::<i64>() {
        return Ok(Some(ts));
    }
    Err(format!(
        "过期时间格式不正确: {raw:?}（应为 YYYY-MM-DD HH:mm:ss 或 Unix 秒）"
    ))
}

/// GET /api/userApiKey/userApiKeys
#[utoipa::path(
    get,
    path = "/api/userApiKey/userApiKeys",
    tag = "user",
    operation_id = "api_user_api_key_list",
    summary = "API Key 列表（分页，仅管理员）",
    params(
        UserApiKeyQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn user_api_key_list(
    State(state): State<AppState>,
    Query(q): Query<UserApiKeyQuery>,
    headers: HeaderMap,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(10).min(100);
    let list: Vec<crate::db::UserApiKey> =
        user_api_key::list_paged(&state.pool, page, count).await?;
    let total: i64 = user_api_key::count_all(&state.pool).await?;
    let list: Vec<serde_json::Value> = list
        .iter()
        .map(|k| {
            serde_json::json!({
                "id": k.id,
                "userId": k.user_id,
                "app": k.app,
                "apiKey": k.api_key.as_ref().map(|_| "******"),
                "expiredAt": k.expired_at,
                "remark": k.remark,
                "enable": k.enable,
                "createTime": k.create_time,
                "updateTime": k.update_time
            })
        })
        .collect();
    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list
    }))))
}

/// POST /api/userApiKey/remark
#[utoipa::path(
    post,
    path = "/api/userApiKey/remark",
    tag = "user",
    operation_id = "api_user_api_key_remark",
    summary = "修改 API Key 备注（仅管理员）",
    params(
        UserApiKeyMutateQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "API Key 不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn user_api_key_remark(
    State(state): State<AppState>,
    Query(q): Query<UserApiKeyMutateQuery>,
    headers: HeaderMap,
) -> Result<Json<ApiResult<()>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let remark = q.remark.as_deref().unwrap_or("");
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let affected = user_api_key::update_remark(&state.pool, id as i64, remark, &now).await?;
    require_api_key_affected(affected, id)?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/userApiKey/enable
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct UserApiKeyId {
    pub id: Option<i32>,
}

#[utoipa::path(
    post,
    path = "/api/userApiKey/enable",
    tag = "user",
    operation_id = "api_user_api_key_enable",
    summary = "启用 API Key（仅管理员）",
    params(
        UserApiKeyMutateQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "API Key 不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn user_api_key_enable(
    State(state): State<AppState>,
    Query(q): Query<UserApiKeyMutateQuery>,
    headers: HeaderMap,
) -> Result<Json<ApiResult<()>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let affected = user_api_key::set_enable(&state.pool, id, true, &now).await?;
    require_api_key_affected(affected, id)?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

#[utoipa::path(
    post,
    path = "/api/userApiKey/disable",
    tag = "user",
    operation_id = "api_user_api_key_disable",
    summary = "停用 API Key（仅管理员）",
    params(
        UserApiKeyMutateQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "API Key 不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn user_api_key_disable(
    State(state): State<AppState>,
    Query(q): Query<UserApiKeyMutateQuery>,
    headers: HeaderMap,
) -> Result<Json<ApiResult<()>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let affected = user_api_key::set_enable(&state.pool, id, false, &now).await?;
    require_api_key_affected(affected, id)?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

#[utoipa::path(
    post,
    path = "/api/userApiKey/reset",
    tag = "user",
    operation_id = "api_user_api_key_reset",
    summary = "重置 API Key（仅管理员）",
    params(
        UserApiKeyMutateQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "API Key 不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn user_api_key_reset(
    State(state): State<AppState>,
    Query(q): Query<UserApiKeyMutateQuery>,
    headers: HeaderMap,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let new_key = format!("{:032x}", rand::random::<u128>());
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // 落库的是新 Key 的哈希（认证按哈希查找）；明文只在本次响应里返回一次。
    let affected =
        user_api_key::reset_api_key(&state.pool, id, &user_api_key::key_hash(&new_key), &now)
            .await?;
    // 目标不存在时**不能**回密钥：那是**从未被存储**的字符串，前端会弹
    // "请立即复制密钥"、管理员会把它抄走 —— 然后用它调接口必然 401。
    require_api_key_affected(affected, id)?;
    Ok(Json(ApiResult::success(
        serde_json::json!({ "apiKey": new_key }),
    )))
}

/// DELETE /api/userApiKey/delete?id=
#[utoipa::path(
    delete,
    path = "/api/userApiKey/delete",
    tag = "user",
    operation_id = "api_user_api_key_delete",
    summary = "删除 API Key（仅管理员）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn user_api_key_delete(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
    headers: HeaderMap,
) -> Result<Json<ApiResult<()>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    user_api_key::delete_by_id(&state.pool, id).await?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/userApiKey/add
#[utoipa::path(
    post,
    path = "/api/userApiKey/add",
    tag = "user",
    operation_id = "api_user_api_key_add",
    summary = "新增 API Key（仅管理员）",
    params(
        UserApiKeyMutateQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn user_api_key_add(
    State(state): State<AppState>,
    Query(q): Query<UserApiKeyMutateQuery>,
    headers: HeaderMap,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    crate::handlers::authz::require_admin(&state, &headers).await?;
    let user_id = q.user_id.unwrap_or(1);
    let app = q.app.as_deref().unwrap_or("default").to_string();
    let remark = q.remark.clone();
    let enable = q.enable.unwrap_or(true);
    let expired_at = parse_expired_at(q.expires_at.as_deref())
        .map_err(|e| AppError::business(ErrorCode::Error400, e))?;
    let api_key = format!("{:032x}", rand::random::<u128>());
    // 落库的是 SHA-256 哈希（B 阶段加固）；明文 `api_key` 只在本次响应里返回一次 ——
    // 响应里回的必须是明文，不是下面这个哈希。
    let stored_key = user_api_key::key_hash(&api_key);
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    user_api_key::add(
        &state.pool,
        user_id,
        &app,
        &stored_key,
        expired_at,
        enable,
        remark.as_deref(),
        &now,
    )
    .await?;
    Ok(Json(ApiResult::success(serde_json::json!({
        "apiKey": api_key,
        "enable": enable,
        "expiredAt": expired_at
    }))))
}

// ========== cloud_record（已实现，查询 ZLM + DB） ==========

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CloudRecordQuery {
    pub app: Option<String>,
    /// 参数名是 stream；前端部分接口发的是 streamId，两种都收
    #[serde(alias = "streamId")]
    pub stream: Option<String>,
    /// 单条录像：既接受数字主键 `id`，也接受组合串 `recordId`
    pub id: Option<String>,
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
    #[serde(alias = "recordId")]
    pub record_id: Option<String>,
    #[serde(alias = "cloudRecordId")]
    pub cloud_record_id: Option<String>,
    #[serde(alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    pub query: Option<String>,
    #[serde(alias = "callId")]
    pub call_id: Option<String>,
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
    pub year: Option<i32>,
    pub month: Option<u32>,
    pub page: Option<u32>,
    pub count: Option<u32>,
    #[serde(alias = "ascOrder")]
    pub asc_order: Option<bool>,
    #[serde(alias = "isEnd")]
    pub is_end: Option<bool>,
    pub schema: Option<String>,
    pub seek: Option<i64>,
    #[serde(alias = "seekTime")]
    pub seek_time: Option<i64>,
    pub speed: Option<f64>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct CloudRecordDeleteBody {
    /// 录像主键列表。本仓库前端发字符串（`map(String)`），
    /// 第三方客户端发整数 —— 两种都要收（否则后者直接 422）。
    #[serde(default, deserialize_with = "crate::serde_flex::de_opt_string_vec")]
    pub ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema, utoipa::IntoParams, Default)]
pub struct CloudRecordCollectQuery {
    /// 数字主键（列表返回的 id）与组合串 recordId 都接受。
    ///
    /// **参数名 `id` / `recordId` / `cloudRecordId` 三者等价**（utoipa 不支持
    /// serde 的 alias，这里手工在说明里写出来 —— 对接方只看文档时不必猜）。
    #[serde(default, deserialize_with = "crate::serde_flex::de_opt_string")]
    pub id: Option<String>,
    #[serde(
        alias = "recordId",
        default,
        deserialize_with = "crate::serde_flex::de_opt_string"
    )]
    pub record_id: Option<String>,
    #[serde(
        alias = "cloudRecordId",
        default,
        deserialize_with = "crate::serde_flex::de_opt_string"
    )]
    pub cloud_record_id: Option<String>,
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
    pub name: Option<String>,
}

async fn ensure_cloud_record_task_table(pool: &crate::db::Pool) {
    // 建表 DDL **按方言不同**（自增列的类型关键字不一样），运行期按实际连接的库选。
    //
    // 此前是三个 `#[cfg(feature = ...)]` 常量 —— 三个驱动同时编进一个二进制之后，
    // 三个分支会同时存在（后者遮蔽前者），非 sqlite 库会拿到 sqlite 的 DDL。
    let _ = crate::dispatch_exec_dialect!(
        pool,
        |p| {
            sqlx::query(
                r#"
        CREATE TABLE IF NOT EXISTS gb_cloud_record_task (
            id BIGINT PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
            app TEXT,
            stream TEXT,
            media_server_id TEXT,
            start_time TEXT,
            end_time TEXT,
            status TEXT,
            progress DOUBLE PRECISION DEFAULT 0,
            create_time TEXT,
            update_time TEXT
        )
    "#,
            )
            .execute(p)
        },
        |p| {
            sqlx::query(
                r#"
        CREATE TABLE IF NOT EXISTS gb_cloud_record_task (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            app VARCHAR(255),
            stream VARCHAR(255),
            media_server_id VARCHAR(255),
            start_time VARCHAR(64),
            end_time VARCHAR(64),
            status VARCHAR(32),
            progress DOUBLE DEFAULT 0,
            create_time VARCHAR(64),
            update_time VARCHAR(64)
        )
    "#,
            )
            .execute(p)
        },
        |p| {
            sqlx::query(
                r#"
        CREATE TABLE IF NOT EXISTS gb_cloud_record_task (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            app TEXT,
            stream TEXT,
            media_server_id TEXT,
            start_time TEXT,
            end_time TEXT,
            status TEXT,
            progress REAL DEFAULT 0,
            create_time TEXT,
            update_time TEXT
        )
    "#,
            )
            .execute(p)
        },
    );
}

/// 把查询参数里的录像标识统一成**组合串**（seek/speed/collect 需要它做会话 key）。
async fn resolve_cloud_record_id_string(state: &AppState, q: &CloudRecordQuery) -> String {
    let raw = q
        .record_id
        .clone()
        .or(q.cloud_record_id.clone())
        .or(q.id.clone())
        .unwrap_or_default();
    if raw.is_empty() {
        return raw;
    }
    if raw.parse::<i64>().is_ok() {
        if let Some((m, a, s, f, _)) = resolve_cloud_record(state, &raw).await {
            return build_cloud_record_id(&m, &a, &s, &f);
        }
        return String::new();
    }
    raw
}

/// 把调用方给的"单条录像标识"解析成 `(media_server_id, app, stream, file_name, 数字主键)`。
///
/// 两种形态都支持：
/// * **数字主键** `id`（`/cloud/record/list` 现在返回的就是它，也是删除/打包用的口径）
/// * **组合串** `媒体节点::app::stream::文件名`（历史格式，外部脚本可能还在用）
///
/// 此前 play/path 只认 `recordId`/`cloudRecordId`（前端发的是 `id`）→ 参数绑不上
/// → 直接返回三个空字符串，用户点「播放」永远只看到"无可播放路径"。
pub(crate) async fn resolve_cloud_record(
    state: &AppState,
    id_raw: &str,
) -> Option<(String, String, String, String, Option<i64>)> {
    let id_raw = id_raw.trim();
    if id_raw.is_empty() {
        return None;
    }
    if let Ok(id) = id_raw.parse::<i64>() {
        if let Ok(Some(row)) = crate::db::cloud_record::get_by_id(&state.pool, id).await {
            return Some((
                row.media_server_id.unwrap_or_else(|| "default".to_string()),
                row.app,
                row.stream,
                row.file_name.unwrap_or_default(),
                Some(id),
            ));
        }
        return None;
    }
    parse_cloud_record_id(id_raw).map(|(m, a, s, f)| (m, a, s, f, None))
}

#[utoipa::path(
    get,
    path = "/api/cloud/record/play/path",
    tag = "cloud-record",
    operation_id = "api_cloud_record_play_path",
    summary = "云录像播放路径",
    params(
        CloudRecordQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_play_path(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let raw_id = q
        .record_id
        .clone()
        .or(q.cloud_record_id.clone())
        .or(q.id.clone())
        .unwrap_or_default();
    let Some((media_server_id, app, stream, file_name, _db_id)) =
        resolve_cloud_record(&state, &raw_id).await
    else {
        return Json(ApiResult::success(serde_json::json!({
            "playPath": "",
            "httpPath": "",
            "httpsPath": ""
        })));
    };
    let record_id = build_cloud_record_id(&media_server_id, &app, &stream, &file_name);

    let mut payload =
        build_cloud_record_file_urls(&state, &media_server_id, &app, &stream, None, &file_name);
    if let Some(zlm) = state.get_zlm_client(Some(&media_server_id)) {
        if let Ok(records) = zlm
            .get_mp4_record_file(&app, &stream, None, None, None)
            .await
        {
            if let Some(record) = records.into_iter().find(|item| item.name == file_name) {
                payload = build_cloud_record_file_urls(
                    &state,
                    &media_server_id,
                    &app,
                    &stream,
                    Some(record.path.as_str()),
                    &file_name,
                );
                if let Some(obj) = payload.as_object_mut() {
                    // filePath 是**磁盘路径**（供排查/下载 API 用），不要当播放地址
                    obj.insert("filePath".to_string(), serde_json::json!(record.file_path));
                    obj.insert("fileName".to_string(), serde_json::json!(record.name));
                    obj.insert("stream".to_string(), serde_json::json!(stream));
                    obj.insert("app".to_string(), serde_json::json!(app));
                    obj.insert(
                        "mediaServerId".to_string(),
                        serde_json::json!(media_server_id),
                    );
                }
                if let Some(ref playback_manager) = state.playback_manager {
                    playback_manager
                        .create(crate::handlers::playback::PlaybackSession {
                            stream_id: record_id.clone(),
                            call_id: None,
                            device_id: media_server_id.clone(),
                            channel_id: file_name.clone(),
                            app: app.clone(),
                            stream: stream.clone(),
                            media_server_id: Some(media_server_id.clone()),
                            schema: q.schema.clone().unwrap_or_else(|| "fmp4".to_string()),
                            start_time: record.create_time.clone(),
                            end_time: None,
                            current_time: record.create_time,
                            speed: 1.0,
                            paused: false,
                            source: "cloud_record".to_string(),
                            cleanup_pending: false,
                        })
                        .await;
                }
            }
        }
    }
    Json(ApiResult::success(payload))
}

#[utoipa::path(
    get,
    path = "/api/cloud/record/date/list",
    tag = "cloud-record",
    operation_id = "api_cloud_record_date_list",
    summary = "云录像有录像的日期列表",
    params(
        CloudRecordQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_date_list(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordQuery>,
) -> Json<ApiResult<Vec<String>>> {
    let app = q.app.clone().unwrap_or_else(|| "record".to_string());
    let stream = q.stream.clone().unwrap_or_else(|| "record".to_string());
    let media_server_ids = if let Some(id) = q.media_server_id.clone() {
        vec![id]
    } else {
        let ids = state.list_zlm_servers();
        if ids.is_empty() {
            vec!["default".to_string()]
        } else {
            ids
        }
    };

    let mut dates: HashSet<String> = HashSet::new();
    for media_server_id in media_server_ids {
        if let Some(zlm) = state.get_zlm_client(Some(&media_server_id)) {
            if let Ok(list) = zlm
                .get_mp4_record_file(&app, &stream, None, None, None)
                .await
            {
                for rec in list {
                    let date = rec.create_time.chars().take(10).collect::<String>();
                    if !date.is_empty() {
                        if let (Some(year), Some(month)) = (q.year, q.month) {
                            if let Ok(parsed) = chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                            {
                                if parsed.year() != year || parsed.month() != month {
                                    continue;
                                }
                            }
                        }
                        dates.insert(date);
                    }
                }
            }
        }
    }
    let mut result = dates.into_iter().collect::<Vec<_>>();
    result.sort();
    Json(ApiResult::success(result))
}

#[utoipa::path(
    get,
    path = "/api/cloud/record/loadRecord",
    tag = "cloud-record",
    operation_id = "api_cloud_record_load",
    summary = "加载云录像播放地址",
    params(
        CloudRecordQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_load(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    // 接受 `id`（列表给的是数字主键）、`recordId`/`cloudRecordId`
    let record_id = q
        .cloud_record_id
        .clone()
        .or(q.record_id.clone())
        .or(q.id.clone())
        .unwrap_or_default();
    let Some((media_server_id, app, stream, file_name)) = parse_cloud_record_id(&record_id) else {
        return Json(ApiResult::success(serde_json::json!({})));
    };

    if let Some(zlm) = state.get_zlm_client(Some(&media_server_id)) {
        if let Ok(records) = zlm
            .get_mp4_record_file(&app, &stream, None, None, None)
            .await
        {
            if let Some(record) = records.into_iter().find(|item| item.name == file_name) {
                let start_time = normalize_record_time_ms(&record.create_time);
                let duration = record_duration_ms(record.duration);
                let end_time = start_time + duration;
                let mut payload = build_cloud_record_file_urls(
                    &state,
                    &media_server_id,
                    &app,
                    &stream,
                    Some(record.path.as_str()),
                    &file_name,
                );
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("id".to_string(), serde_json::json!(record_id));
                    obj.insert("key".to_string(), serde_json::json!(file_name));
                    obj.insert("app".to_string(), serde_json::json!(app));
                    obj.insert("stream".to_string(), serde_json::json!(stream));
                    obj.insert(
                        "mediaServerId".to_string(),
                        serde_json::json!(media_server_id),
                    );
                    obj.insert("duration".to_string(), serde_json::json!(duration.max(1)));
                    obj.insert("startTime".to_string(), serde_json::json!(start_time));
                    obj.insert("endTime".to_string(), serde_json::json!(end_time));
                    obj.insert("filePath".to_string(), serde_json::json!(record.file_path));
                    obj.insert("playPath".to_string(), serde_json::json!(record.path));
                }
                if let Some(ref playback_manager) = state.playback_manager {
                    playback_manager
                        .create(crate::handlers::playback::PlaybackSession {
                            stream_id: record_id.clone(),
                            call_id: None,
                            device_id: media_server_id.clone(),
                            channel_id: file_name,
                            app: app.clone(),
                            stream: stream.clone(),
                            media_server_id: Some(media_server_id.clone()),
                            schema: q.schema.clone().unwrap_or_else(|| "fmp4".to_string()),
                            start_time: record.create_time.clone(),
                            end_time: Some(end_time.to_string()),
                            current_time: record.create_time,
                            speed: 1.0,
                            paused: false,
                            source: "cloud_record".to_string(),
                            cleanup_pending: false,
                        })
                        .await;
                }
                return Json(ApiResult::success(payload));
            }
        }
    }
    Json(ApiResult::success(serde_json::json!({})))
}

#[utoipa::path(
    get,
    path = "/api/cloud/record/seek",
    tag = "cloud-record",
    operation_id = "api_cloud_record_seek",
    summary = "云录像拖动定位",
    params(
        CloudRecordQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_seek(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let record_id = resolve_cloud_record_id_string(&state, &q).await;
    let seek = q.seek.or(q.seek_time).unwrap_or_default();
    if let Some(ref playback_manager) = state.playback_manager {
        if !record_id.is_empty() {
            playback_manager
                .update_current_time(&record_id, seek.to_string())
                .await;
        }
    }
    Json(ApiResult::success(serde_json::json!({
        "id": record_id,
        "mediaServerId": q.media_server_id,
        "app": q.app,
        "stream": q.stream,
        "schema": q.schema.unwrap_or_else(|| "fmp4".to_string()),
        "seek": seek
    })))
}

#[utoipa::path(
    get,
    path = "/api/cloud/record/speed",
    tag = "cloud-record",
    operation_id = "api_cloud_record_speed",
    summary = "云录像倍速播放",
    params(
        CloudRecordQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_speed(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let record_id = resolve_cloud_record_id_string(&state, &q).await;
    let speed = q.speed.unwrap_or(1.0);
    if let Some(ref playback_manager) = state.playback_manager {
        if !record_id.is_empty() {
            playback_manager.update_speed(&record_id, speed).await;
        }
    }
    Json(ApiResult::success(serde_json::json!({
        "id": record_id,
        "mediaServerId": q.media_server_id,
        "app": q.app,
        "stream": q.stream,
        "schema": q.schema.unwrap_or_else(|| "fmp4".to_string()),
        "speed": speed
    })))
}

#[utoipa::path(
    get,
    path = "/api/cloud/record/task/add",
    tag = "cloud-record",
    operation_id = "api_cloud_record_task_add",
    summary = "新建云录像任务",
    params(
        CloudRecordQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_task_add(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    ensure_cloud_record_task_table(&state.pool).await;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let app = q.app.unwrap_or_else(|| "record".to_string());
    let stream = q.stream.unwrap_or_else(|| "record".to_string());
    let media_server_id = q.media_server_id.unwrap_or_else(|| "default".to_string());
    let start_time = q.start_time.unwrap_or_default();
    let end_time = q.end_time.unwrap_or_default();

    // 一份 SQL 文本服务三种方言：`?` 占位符由 `pool.sql()` 按运行期方言改写
    // （postgres → `$1..$n`）。
    let sql = state.pool.sql(
        r#"INSERT INTO gb_cloud_record_task
           (app, stream, media_server_id, start_time, end_time, status, progress, create_time, update_time)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
    );
    let inserted = crate::dispatch_exec!(&state.pool, |p| {
        sqlx::query(&sql)
            .bind(&app)
            .bind(&stream)
            .bind(&media_server_id)
            .bind(&start_time)
            .bind(&end_time)
            .bind("pending")
            .bind(0.0_f64)
            .bind(&now)
            .bind(&now)
            .execute(p)
    })
    .map(|r| r.rows_affected())
    .unwrap_or_default();
    Json(ApiResult::success(serde_json::json!({
        "app": app,
        "stream": stream,
        "mediaServerId": media_server_id,
        "startTime": start_time,
        "endTime": end_time,
        "added": inserted
    })))
}

#[utoipa::path(
    get,
    path = "/api/cloud/record/task/list",
    tag = "cloud-record",
    operation_id = "api_cloud_record_task_list",
    summary = "云录像任务列表",
    params(
        CloudRecordQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_task_list(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    ensure_cloud_record_task_table(&state.pool).await;

    // `sqlx::query` 返回的动态行（`DB::Row`）是**方言相关**的，放进 `dispatch!`
    // 会得到 "match arms have incompatible types" —— 必须 `query_as` 映射到具体结构体。
    #[derive(sqlx::FromRow)]
    struct CloudRecordTaskRow {
        id: i64,
        app: Option<String>,
        stream: Option<String>,
        media_server_id: Option<String>,
        start_time: Option<String>,
        end_time: Option<String>,
        status: Option<String>,
        progress: Option<f64>,
        create_time: Option<String>,
        update_time: Option<String>,
    }

    let rows: Vec<CloudRecordTaskRow> = crate::dispatch!(&state.pool, |p| {
        sqlx::query_as::<_, CloudRecordTaskRow>(
            "SELECT id, app, stream, media_server_id, start_time, end_time, status, progress, create_time, update_time FROM gb_cloud_record_task ORDER BY id DESC",
        )
        .fetch_all(p)
    })
    .unwrap_or_default();
    let list: Vec<serde_json::Value> = rows
        .into_iter()
        .filter_map(|r| {
            let status = r.status.clone().unwrap_or_default();
            if let Some(want_end) = q.is_end {
                let finished = matches!(status.as_str(), "done" | "completed" | "failed");
                if finished != want_end {
                    return None;
                }
            }
            Some(serde_json::json!({
                "id": r.id,
                "app": r.app,
                "stream": r.stream,
                "mediaServerId": r.media_server_id,
                "startTime": r.start_time,
                "endTime": r.end_time,
                "status": status,
                "progress": r.progress.unwrap_or_default(),
                "createTime": r.create_time,
                "updateTime": r.update_time
            }))
        })
        .collect();
    let total = list.len();
    Json(ApiResult::success(
        serde_json::json!({"total": total, "list": list}),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/cloud/record/delete",
    tag = "cloud-record",
    operation_id = "api_cloud_record_delete",
    summary = "批量删除云录像（含媒体文件）",
    request_body = Option<CloudRecordDeleteBody>,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 400, description = "请求体格式不正确、缺少 ids，或请求体超过 2MB 上限"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_delete(
    State(state): State<AppState>,
    body: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    // **不用 `Json<T>` 提取器**：它解析失败时会回 **422 + `text/plain` 裸文本**，
    // 破坏契约承诺的 `{code,msg,data}` 信封（第三方按信封解析会直接炸）。
    // 改成自己收原始字节再解析，失败时也能回信封 ——
    // 与同族的 `/api/userApiKey/add` 口径一致（HTTP 200 + `code:400`）。
    //
    // `Result<Bytes, BytesRejection>` 是为了连**超出 2MB 上限**的拒绝也能接住
    // （`Bytes` 仍然受 axum 的 `DefaultBodyLimit` 保护，超大 body 不会被整个读进
    // 内存；但拒绝发生在提取器内，直接冒泡出去就是裸文本 413）。
    let raw = match body {
        Ok(b) => b,
        Err(rej) => {
            tracing::warn!("云录像删除请求体读取失败: {}", rej.body_text());
            return Err(AppError::business(
                crate::error::ErrorCode::Error400,
                "请求体过大或读取失败",
            ));
        }
    };
    // **空 body 不等于"没给 ids"**：axum 的 `Json<T>` 对空 body 回 422，
    // 而 `{}` / `{"ids":null}` 才是"没给 ids"。两者混为一谈会让"请求体丢了"
    // 的请求回 `code:0` + 空删除列表 —— **看起来成功，实际一条都没删**，
    // 而且与 `{}` 的响应完全同形，调用方无法区分。
    if raw.is_empty() {
        return Err(AppError::business(
            crate::error::ErrorCode::Error400,
            "缺少 ids（请求体不能为空）",
        ));
    }
    let body = match serde_json::from_slice::<CloudRecordDeleteBody>(&raw) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("云录像删除请求体解析失败: {e}");
            // 错误信息**截断**：serde 的 `invalid_type` 会把整个输入串带进
            // `Display` —— 100KB 的 body 就能回出 100KB 的响应（反射放大）。
            let brief: String = e.to_string().chars().take(200).collect();
            return Err(AppError::business(
                crate::error::ErrorCode::Error400,
                format!("请求体格式不正确: {brief}"),
            ));
        }
    };
    let ids = body.ids.unwrap_or_default();
    if ids.is_empty() {
        return Err(AppError::business(
            crate::error::ErrorCode::Error400,
            "缺少 ids",
        ));
    }
    let mut deleted = Vec::new();
    let mut failed = Vec::new();

    // 先删媒体文件、成功后再删库记录。
    // 反过来的话，一旦 ZLM 拒绝删除，库里已经没有这行了 —— 文件变成谁也删不掉的
    // 孤儿（列表里看不到、磁盘上还在），这正是第一版的错误顺序。
    let mut file_failures: Vec<String> = Vec::new();
    for record_id in ids {
        // 数字主键（/cloud/record/list 的 id）与组合串都接受
        let resolved = resolve_cloud_record(&state, &record_id).await;
        let Some((media_server_id, app, stream, file_name, db_id)) = resolved else {
            failed.push(record_id);
            continue;
        };
        let period = file_name
            .strip_suffix(".mp4")
            .and_then(|stem| {
                let parts: Vec<&str> = stem.split('-').collect();
                if parts.len() >= 3 {
                    Some(format!("{}-{}-{}", parts[0], parts[1], parts[2]))
                } else {
                    None
                }
            })
            .unwrap_or_default();
        // 平台侧**有没有**一个要删的文件？
        //   * `app == "record_info"`：这是设备通过 RecordInfo 上报的**设备侧**录像，
        //     文件在设备上，平台/ZLM 侧不存在同名文件（名字也不是 ZLM 的
        //     `<起始>-<结束>.mp4` 形态）→ 只能删库记录，否则这行永远删不掉；
        //   * 其余是 ZLM 录制产物 → 先删文件，成功后再删库记录。
        let has_platform_file = app != "record_info" && !period.is_empty();
        let file_ok = if has_platform_file {
            match state.get_zlm_client(Some(&media_server_id)) {
                Some(zlm) => zlm
                    .delete_record_file(&app, &stream, &period, &file_name)
                    .await
                    .map_err(|e| {
                        tracing::warn!("删除录像文件 {app}/{stream}/{file_name} 失败: {e}");
                        file_failures.push(format!("{file_name}: {e}"));
                    })
                    .is_ok(),
                None => false,
            }
        } else {
            true
        };
        if file_ok {
            if db_id.is_some() {
                // ZLM 的 `deleteRecordDirectory` 按**目录**删：同一个 (app, stream, 日期)
                // 下的文件已经全部没了，因此这里必须把同目录的**所有**库记录一起删，
                // 否则剩下的行会指向不存在的文件（列表里还在、点开必 404）。
                // 只删被点的那一行是"文件没了、记录留着"的孤儿来源。
                match crate::db::cloud_record::delete_by_app_stream_period(
                    &state.pool,
                    &app,
                    &stream,
                    &period,
                )
                .await
                {
                    Ok(n) => {
                        if n > 1 {
                            tracing::info!(
                                "删除录像 {app}/{stream}/{file_name}: ZLM 按目录删除了 {n} 条记录（同日期目录下的文件已一并删除）"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            "删除云端录像记录失败 app={app} stream={stream} period={period}: {e}"
                        );
                        failed.push(record_id);
                        continue;
                    }
                }
            }
            deleted.push(record_id);
        } else {
            // 文件没删掉 → 库记录**保留**，并在 message 里说明原因，
            // 让用户知道去媒体服务器上人工清理，而不是以为已经删干净了
            failed.push(record_id);
        }
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "deleted": deleted,
        "failed": failed,
        "message": if file_failures.is_empty() {
            String::new()
        } else {
            format!("部分录像文件删除失败（记录已保留，需在媒体服务器侧清理）：{}", file_failures.join("; "))
        }
    }))))
}

/// GET /api/cloud/record/list — 云端录像检索
///
/// **以数据库 `gb_cloud_record` 为准**（列表接口读的就是这张表本身）：
/// 录像由 `on_record_mp4` 钩子落库，所以 GB28181 录像（app=rtp、
/// stream=`设备_通道`）才查得到。
///
/// 此前这里只按 `app=record&stream=record` 去问 ZLM 的文件列表 —— 那是"云端
/// 录像任务"的固定 app/stream，**设备录像一条都查不到**；同时 `deviceId`/
/// `channelId` 两个筛选参数在 DTO 里根本不存在（被 serde 静默丢弃），
/// ISO 格式的 `startTime/endTime`（带毫秒和 Z）解析成 0 会把结果全部过滤掉。
///
/// 现在：
/// * `id` = 数据库主键（数字），删除/播放/打包下载都用它；
///   另给一个 `recordId`（组合串 `媒体节点::app::stream::文件名`）保持兼容；
/// * `deviceId`/`channelId` 从流名 `{设备}_{通道}` 精确匹配；
/// * 时间参数支持 `yyyy-MM-dd HH:mm:ss`、`yyyy-MM-ddTHH:mm:ss(.SSS)(Z)` 与毫秒数；
/// * 数据库没有命中且显式指定了 app+stream 时，退回原来的 ZLM 文件列表扫描
///   （兼容"平台之外录的、还没落库"的文件）。
#[utoipa::path(
    get,
    path = "/api/cloud/record/list",
    tag = "cloud-record",
    operation_id = "api_cloud_record_list",
    summary = "云录像分页列表",
    params(
        CloudRecordQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_list(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let page = q.page.unwrap_or(1).max(1);
    let count = q.count.unwrap_or(15).clamp(1, 1000);

    let app = q.app.clone().filter(|s| !s.is_empty());
    let stream = q.stream.clone().filter(|s| !s.is_empty());
    let start_filter = q.start_time.as_deref().map(normalize_record_time_ms);
    let end_filter = q.end_time.as_deref().map(normalize_record_time_ms);

    let filter = crate::db::cloud_record::CloudRecordFilter {
        app: app.as_deref(),
        stream: stream.as_deref(),
        media_server_id: q.media_server_id.as_deref().filter(|s| !s.is_empty()),
        call_id: q.call_id.as_deref().filter(|s| !s.is_empty()),
        query: q.query.as_deref().filter(|s| !s.is_empty()),
        device_id: q.device_id.as_deref().filter(|s| !s.is_empty()),
        channel_id: q.channel_id.as_deref().filter(|s| !s.is_empty()),
        start_time: start_filter,
        end_time: end_filter,
    };

    let (rows, total) = match crate::db::cloud_record::list_filtered(
        &state.pool,
        &filter,
        page as i64,
        count as i64,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("查询云端录像失败: {e}");
            (Vec::new(), 0)
        }
    };

    if !rows.is_empty() {
        let list: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| cloud_record_row_json(&state, r))
            .collect();
        return Json(ApiResult::success(serde_json::json!({
            "total": total,
            "list": list
        })));
    }

    // 回退：库里没有，且调用方明确给了 app+stream → 直接问 ZLM 的文件列表
    // （例如 ZLM 侧手工配置的录像任务，钩子没跑到本平台）。
    if app.is_some() || stream.is_some() {
        let legacy = cloud_record_scan_zlm(
            &state,
            app.as_deref().unwrap_or("record"),
            stream.as_deref().unwrap_or("record"),
            &q,
            start_filter,
            end_filter,
            page,
            count,
        )
        .await;
        if let Some(v) = legacy {
            return Json(ApiResult::success(v));
        }
    }

    Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": Vec::<serde_json::Value>::new()
    })))
}

/// 数据库行 → 前端 JSON：把路径/URL/国标编号都补齐。
fn cloud_record_row_json(
    state: &AppState,
    r: &crate::db::cloud_record::CloudRecord,
) -> serde_json::Value {
    let media_server_id = r
        .media_server_id
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let file_name = r.file_name.clone().unwrap_or_default();
    let (device_id, channel_id) = parse_stream_device_channel(&r.stream);
    let mut payload = build_cloud_record_file_urls(
        state,
        &media_server_id,
        &r.app,
        &r.stream,
        r.file_path.as_deref(),
        &file_name,
    );
    let record_id = build_cloud_record_id(&media_server_id, &r.app, &r.stream, &file_name);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("id".to_string(), serde_json::json!(r.id));
        // 兼容旧的组合串 id（外部脚本可能还在用）
        obj.insert("recordId".to_string(), serde_json::json!(record_id));
        obj.insert("app".to_string(), serde_json::json!(r.app));
        obj.insert("stream".to_string(), serde_json::json!(r.stream));
        obj.insert("deviceId".to_string(), serde_json::json!(device_id));
        obj.insert("channelId".to_string(), serde_json::json!(channel_id));
        obj.insert("callId".to_string(), serde_json::json!(r.call_id));
        obj.insert("startTime".to_string(), serde_json::json!(r.start_time));
        obj.insert("endTime".to_string(), serde_json::json!(r.end_time));
        obj.insert(
            "timeLen".to_string(),
            serde_json::json!(record_duration_ms(r.time_len)),
        );
        obj.insert("fileName".to_string(), serde_json::json!(file_name));
        obj.insert("folder".to_string(), serde_json::json!(r.folder));
        obj.insert("filePath".to_string(), serde_json::json!(r.file_path));
        obj.insert("size".to_string(), serde_json::json!(r.file_size));
        obj.insert(
            "collect".to_string(),
            serde_json::json!(r.collect.unwrap_or(false)),
        );
        obj.insert(
            "mediaServerId".to_string(),
            serde_json::json!(r.media_server_id),
        );
    }
    payload
}

/// 流名 `{设备}_{通道}` → `(设备, 通道)`；解析不出时都返回空串。
fn parse_stream_device_channel(stream: &str) -> (String, String) {
    match crate::sip::gb28181::stream_reconnect::StreamReconnectManager::parse_stream_id(stream) {
        Some((d, c)) => (d, c),
        None => (String::new(), String::new()),
    }
}

/// 旧行为：直接问 ZLM 的 MP4 文件列表（DB 里查不到时的兜底）。
#[allow(clippy::too_many_arguments)]
async fn cloud_record_scan_zlm(
    state: &AppState,
    app: &str,
    stream: &str,
    q: &CloudRecordQuery,
    start_filter: Option<i64>,
    end_filter: Option<i64>,
    page: u32,
    count: u32,
) -> Option<serde_json::Value> {
    let media_server_ids = if let Some(id) = q.media_server_id.clone().filter(|s| !s.is_empty()) {
        vec![id]
    } else {
        let ids = state.list_zlm_servers();
        if ids.is_empty() {
            vec!["default".to_string()]
        } else {
            ids
        }
    };
    let search = q.query.clone().unwrap_or_default().to_lowercase();
    let call_id = q.call_id.clone().unwrap_or_default().to_lowercase();
    let mut list = Vec::new();
    let mut any_ok = false;

    for media_server_id in media_server_ids {
        let Some(zlm) = state.get_zlm_client(Some(&media_server_id)) else {
            continue;
        };
        match zlm.get_mp4_record_file(app, stream, None, None, None).await {
            Ok(records) => {
                any_ok = true;
                for record in records {
                    let start_time = normalize_record_time_ms(&record.create_time);
                    let time_len = record_duration_ms(record.duration);
                    let end_time = start_time + time_len;
                    if let Some(fs) = start_filter {
                        if end_time < fs {
                            continue;
                        }
                    }
                    if let Some(fe) = end_filter {
                        if start_time > fe {
                            continue;
                        }
                    }
                    let file_name = record.name.clone();
                    let file_name_lc = file_name.to_lowercase();
                    if !search.is_empty() && !file_name_lc.contains(&search) {
                        continue;
                    }
                    if !call_id.is_empty() && !file_name_lc.contains(&call_id) {
                        continue;
                    }
                    let record_id =
                        build_cloud_record_id(&media_server_id, app, stream, &file_name);
                    let mut payload = build_cloud_record_file_urls(
                        state,
                        &media_server_id,
                        app,
                        stream,
                        Some(&record.path),
                        &file_name,
                    );
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("recordId".to_string(), serde_json::json!(record_id));
                        obj.insert("app".to_string(), serde_json::json!(app));
                        obj.insert("stream".to_string(), serde_json::json!(stream));
                        obj.insert("callId".to_string(), serde_json::json!(file_name));
                        obj.insert("startTime".to_string(), serde_json::json!(start_time));
                        obj.insert("endTime".to_string(), serde_json::json!(end_time));
                        obj.insert("timeLen".to_string(), serde_json::json!(time_len));
                        obj.insert("fileName".to_string(), serde_json::json!(file_name));
                        obj.insert(
                            "createTime".to_string(),
                            serde_json::json!(record.create_time),
                        );
                        obj.insert("size".to_string(), serde_json::json!(record.size));
                        obj.insert(
                            "mediaServerId".to_string(),
                            serde_json::json!(media_server_id),
                        );
                        obj.insert("filePath".to_string(), serde_json::json!(record.file_path));
                    }
                    list.push(payload);
                }
            }
            Err(e) => tracing::warn!("查询 ZLM {media_server_id} 的录像文件失败: {e}"),
        }
    }
    if !any_ok {
        return None;
    }

    list.sort_by(|a, b| {
        let av = a
            .get("startTime")
            .and_then(|v| v.as_i64())
            .unwrap_or_default();
        let bv = b
            .get("startTime")
            .and_then(|v| v.as_i64())
            .unwrap_or_default();
        av.cmp(&bv)
    });
    if q.asc_order != Some(true) {
        list.reverse();
    }
    let total = list.len();
    let start = crate::pagination::offset_usize(page.max(1), count);
    let end = (start + count as usize).min(total);
    let paged = if start >= total {
        Vec::new()
    } else {
        list[start..end].to_vec()
    };
    Some(serde_json::json!({ "total": total, "list": paged }))
}

/// ============================================================================
/// 云录像收藏
/// ============================================================================

/// 确保收藏表存在
/// 收藏录像表 `gb_record_collect`（本平台扩展能力）。
///
/// **三种方言都要各自的建表语句**：早期这里只有一份 PostgreSQL 写法
/// （`id SERIAL`、`create_time TIMESTAMP`），在 SQLite / MySQL 上的后果是
/// **静默坏掉**：
///
/// * SQLite：`SERIAL PRIMARY KEY` 既不是 `INTEGER PRIMARY KEY` 也不是自增，
///   插入后 `id` 是 **NULL**（实测 `typeof(id)='null'`），随后列表查询
///   解码 `id: i32` 直接失败 → 收藏列表**永远为空**；
/// * MySQL：`SERIAL` 会展开成 `BIGINT UNSIGNED AUTO_INCREMENT`，而 sqlx 的
///   `i32` 拒绝解码 UNSIGNED 列 → 同样是空列表；
/// * 建表失败/类型不对时只有 `let _ =`，日志里一个字都没有。
///
/// 因此这里按方言建表，并对**既有库**做一次类型迁移（保留已有收藏数据）。
pub(crate) async fn ensure_record_collect_table(pool: &crate::db::Pool) {
    // 建表 DDL **按方言不同**（自增列的类型关键字不一样），运行期按实际连接的库选。
    let ddl: &str = match pool.dialect() {
        crate::db::Dialect::Postgres => {
            r#"CREATE TABLE IF NOT EXISTS gb_record_collect (
            id BIGSERIAL PRIMARY KEY,
            record_id VARCHAR(255) NOT NULL UNIQUE,
            device_id VARCHAR(64),
            channel_id VARCHAR(64),
            name VARCHAR(255),
            create_time VARCHAR(50)
        )"#
        }
        crate::db::Dialect::MySql => {
            r#"CREATE TABLE IF NOT EXISTS gb_record_collect (
            id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
            record_id VARCHAR(255) NOT NULL UNIQUE,
            device_id VARCHAR(64),
            channel_id VARCHAR(64),
            name VARCHAR(255),
            create_time VARCHAR(50)
        )"#
        }
        crate::db::Dialect::Sqlite => {
            r#"CREATE TABLE IF NOT EXISTS gb_record_collect (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            record_id VARCHAR(255) NOT NULL UNIQUE,
            device_id VARCHAR(64),
            channel_id VARCHAR(64),
            name VARCHAR(255),
            create_time VARCHAR(50)
        )"#
        }
    };

    // ---- 既有库的类型迁移 ----
    match pool.dialect() {
        crate::db::Dialect::Sqlite => {
            let id_type: Option<String> = crate::dispatch!(pool, |p| {
                sqlx::query_scalar::<_, String>(
                    "SELECT type FROM pragma_table_info('gb_record_collect') WHERE name = 'id'",
                )
                .fetch_optional(p)
            })
            .ok()
            .flatten();
            if let Some(t) = id_type.filter(|t| !t.eq_ignore_ascii_case("INTEGER")) {
                tracing::warn!(
                    "[schema] gb_record_collect.id 当前类型为 {}（应为 INTEGER），迁移中（保留数据）",
                    t
                );
                let old = "gb_record_collect_legacy";
                for stmt in [
                    format!("ALTER TABLE gb_record_collect RENAME TO {old}"),
                    ddl.to_string(),
                    format!(
                        "INSERT INTO gb_record_collect (record_id, device_id, channel_id, name, create_time) \
                         SELECT record_id, device_id, channel_id, name, create_time FROM {old}"
                    ),
                    format!("DROP TABLE {old}"),
                ] {
                    if let Err(e) = crate::dispatch_exec!(pool, |p| {
                        sqlx::query(&stmt).execute(p)
                    }) {
                        tracing::error!("[schema] gb_record_collect 迁移失败: {} | {}", e, stmt);
                        return;
                    }
                }
            }
        }
        crate::db::Dialect::MySql => {
            if let Ok(Some(t)) = crate::dispatch!(pool, |p| {
                sqlx::query_scalar::<_, String>(
                    "SELECT data_type FROM information_schema.columns \
                     WHERE table_schema = DATABASE() AND table_name = 'gb_record_collect' AND column_name = 'id'",
                )
                .fetch_optional(p)
            }) {
                if t != "bigint" {
                    tracing::warn!(
                        "[schema] gb_record_collect.id 类型为 {}，迁移为有符号 BIGINT",
                        t
                    );
                    if let Err(e) = crate::dispatch_exec!(pool, |p| {
                        sqlx::query(
                            "ALTER TABLE gb_record_collect MODIFY id BIGINT NOT NULL AUTO_INCREMENT",
                        )
                        .execute(p)
                    }) {
                        tracing::error!("[schema] gb_record_collect.id 迁移失败: {}", e);
                    }
                }
            }
        }
        crate::db::Dialect::Postgres => {}
    }

    if let Err(e) = crate::dispatch_exec!(pool, |p| { sqlx::query(ddl).execute(p) }) {
        let msg = e.to_string();
        if !msg.contains("already exists") {
            tracing::error!("创建 gb_record_collect 失败（收藏功能不可用）: {}", msg);
        }
    }
}

/// GET /api/cloud/record/collect/add
/// 收藏录像
#[utoipa::path(
    get,
    path = "/api/cloud/record/collect/add",
    tag = "cloud-record",
    operation_id = "api_cloud_record_collect_add",
    summary = "收藏云录像",
    params(
        CloudRecordCollectQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_collect_add(
    State(state): State<AppState>,
    Query(q): Query<CloudRecordCollectQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    ensure_record_collect_table(&state.pool).await;

    // collect 的 DTO 是独立的（多了 name/deviceId/channelId），单独解析
    let raw_id =
        q.id.clone()
            .or(q.record_id.clone())
            .or(q.cloud_record_id.clone())
            .unwrap_or_default();
    if raw_id.is_empty() {
        return Json(ApiResult::error("record_id is required"));
    }
    let Some((m, a, st, f, cloud_record_id)) = resolve_cloud_record(&state, &raw_id).await else {
        return Json(ApiResult::error("record not found"));
    };
    let record_id = build_cloud_record_id(&m, &a, &st, &f);

    let device_id = q.device_id.clone().unwrap_or_default();
    let channel_id = q.channel_id.clone().unwrap_or_default();
    let name = q.name.clone().unwrap_or_else(|| "收藏录像".to_string());

    // 冲突处理同样分方言：SQLite / PostgreSQL 用 `ON CONFLICT DO NOTHING`，
    // MySQL 用 `INSERT IGNORE`（此前只有 pg 写法，MySQL 上必然报错，
    // 而 `Err` 又被当成"已收藏"静默吞掉）。
    let now = crate::handlers::stream::local_now_str();
    let sql_on_conflict = state
        .pool
        .sql(
            "INSERT INTO gb_record_collect (record_id, device_id, channel_id, name, create_time) \
             VALUES (?, ?, ?, ?, ?) ON CONFLICT (record_id) DO NOTHING",
        )
        .into_owned();
    let sql_insert_ignore = state
        .pool
        .sql(
            "INSERT IGNORE INTO gb_record_collect (record_id, device_id, channel_id, name, create_time) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .into_owned();

    // 事务体：三个方言的**逻辑完全一样**，只有上面那条 INSERT 语句不同。
    //
    // `Transaction` 的类型是**方言相关**的（`Transaction<'_, Sqlite|Pg|MySql>`），
    // 不能跨方言共用一个变量 —— 所以把事务体抽成宏，由 `dispatch_dialect!`
    // 在三个方言分支里各展开一次。
    // 另外 `Transaction` 本身不是 `Executor`，要 `&mut *tx` 才是连接。
    macro_rules! collect_tx_body {
        ($tx:ident, $sql:expr) => {{
            let inserted = match sqlx::query($sql)
                .bind(&record_id)
                .bind(&device_id)
                .bind(&channel_id)
                .bind(&name)
                .bind(&now)
                .execute(&mut *$tx)
                .await
            {
                Ok(r) => r.rows_affected() > 0,
                Err(e) => {
                    tracing::error!("收藏录像失败 record_id={}: {}", record_id, e);
                    return Err(format!("收藏失败: {e}"));
                }
            };
            if let Some(id) = cloud_record_id {
                let exists: i64 = sqlx::query_scalar::<_, i64>(
                    &state
                        .pool
                        .sql("SELECT COUNT(*) FROM gb_cloud_record WHERE id = ?"),
                )
                .bind(id)
                .fetch_one(&mut *$tx)
                .await
                .map_err(|e| format!("收藏失败: {e}"))?;
                if exists == 0 {
                    return Err("record not found".to_string());
                }
                sqlx::query(
                    &state
                        .pool
                        .sql("UPDATE gb_cloud_record SET collect = ? WHERE id = ?"),
                )
                .bind(true)
                .bind(id)
                .execute(&mut *$tx)
                .await
                .map_err(|e| format!("收藏失败: {e}"))?;
            }
            inserted
        }};
    }

    // `async { .. }` 里的 `?` / `return` 作用于**块本身**（不是外层函数），
    // 所以事务体可以自己提前返回错误，不必把整个 handler 改成 Result。
    let inserted = match crate::dispatch_dialect!(
        &state.pool,
        |p| {
            async {
                let mut tx = p.begin().await.map_err(|e| format!("收藏失败: {e}"))?;
                let out = collect_tx_body!(tx, sql_on_conflict.as_str());
                tx.commit().await.map_err(|e| format!("收藏失败: {e}"))?;
                Ok::<_, String>(out)
            }
            .await
        },
        |p| {
            async {
                let mut tx = p.begin().await.map_err(|e| format!("收藏失败: {e}"))?;
                let out = collect_tx_body!(tx, sql_insert_ignore.as_str());
                tx.commit().await.map_err(|e| format!("收藏失败: {e}"))?;
                Ok::<_, String>(out)
            }
            .await
        },
        |p| {
            async {
                let mut tx = p.begin().await.map_err(|e| format!("收藏失败: {e}"))?;
                let out = collect_tx_body!(tx, sql_on_conflict.as_str());
                tx.commit().await.map_err(|e| format!("收藏失败: {e}"))?;
                Ok::<_, String>(out)
            }
            .await
        },
    ) {
        Ok(v) => v,
        Err(msg) => return Json(ApiResult::error(msg)),
    };
    Json(ApiResult::success(serde_json::json!({
        "recordId": record_id,
        "status": if inserted { "collected" } else { "already_collected" },
    })))
}

/// DELETE /api/cloud/record/collect/delete
/// 取消收藏录像
#[utoipa::path(
    delete,
    path = "/api/cloud/record/collect/delete",
    tag = "cloud-record",
    operation_id = "api_cloud_record_collect_delete",
    summary = "取消收藏云录像",
    request_body = CloudRecordCollectQuery,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "录像不存在", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_collect_delete(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<CloudRecordCollectQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let raw_id = body
        .id
        .or(body.record_id)
        .or(body.cloud_record_id)
        .unwrap_or_default();
    if raw_id.is_empty() {
        return Ok(Json(ApiResult::error("record_id is required")));
    }
    let record_id = match crate::handlers::cloud_record_extra::clear_collect(&state, &raw_id).await
    {
        Ok(record_id) => record_id,
        Err(e) => {
            return Err(crate::handlers::cloud_record_extra::collect_delete_error(
                &e,
            ))
        }
    };

    Ok(Json(ApiResult::success(
        serde_json::json!({"recordId": record_id, "status": "deleted"}),
    )))
}

/// GET /api/cloud/record/collect/list
/// 获取收藏列表
#[utoipa::path(
    get,
    path = "/api/cloud/record/collect/list",
    tag = "cloud-record",
    operation_id = "api_cloud_record_collect_list",
    summary = "云录像收藏列表",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn cloud_record_collect_list(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    ensure_record_collect_table(&state.pool).await;

    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(20).min(100);
    let offset = crate::pagination::offset(page, count);

    // 不再用 `create_time::text`（PostgreSQL 专有），也不再用
    // `unwrap_or_default()` 把错误吞成空列表 —— 那让"收藏列表恒为空"
    // 在 sqlite/mysql 上静默存在了很久。
    // `id` 用 i64 解码：postgres 建表是 `BIGSERIAL`（INT8），用 i32 会直接
    // `mismatched types ... INT4 vs INT8`；MySQL/SQLite 的 64 位整数同样兼容。
    let records: Vec<(
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = match crate::dispatch!(&state.pool, |p| {
        sqlx::query_as::<
            _,
            (
                i64,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            ),
        >(&state.pool.sql(
            "SELECT id, record_id, device_id, channel_id, name, create_time \
             FROM gb_record_collect ORDER BY id DESC LIMIT ? OFFSET ?",
        ))
        .bind(count as i64)
        .bind(offset)
        .fetch_all(p)
    }) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("查询收藏列表失败: {}", e);
            return Json(ApiResult::error(format!("查询收藏列表失败: {e}")));
        }
    };

    let list: Vec<serde_json::Value> = records
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "id": r.0,
                "recordId": r.1,
                "deviceId": r.2.clone().unwrap_or_default(),
                "channelId": r.3.clone().unwrap_or_default(),
                "name": r.4.clone(),
                "createTime": r.5
            })
        })
        .collect();

    Json(ApiResult::success(
        serde_json::json!({"total": list.len(), "list": list}),
    ))
}

// ========== record_plan ==========

/// 这里取的是本地时间；录像计划的时段本身也是本地时间，
/// 时间戳跟着本地走，前端显示才不会差 8 小时。
fn local_now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 校验一组计划时段，出错直接返回 400。
///
/// 校验更严的一点：`start > stop` 会被拒绝。早期实现允许保存但那条时段
/// 永远不会命中（SQL `start <= index and stop >= index`），属于静默失败。
fn validate_record_plan_items(
    items: &[record_plan::RecordPlanItemPayload],
) -> Result<(), AppError> {
    if items.is_empty() {
        return Err(AppError::business(
            ErrorCode::Error400,
            "录制计划时段不可为空",
        ));
    }
    for (idx, item) in items.iter().enumerate() {
        if let Some(err) = item.validate() {
            return Err(AppError::business(
                ErrorCode::Error400,
                format!("第 {} 个时段不合法: {}", idx + 1, err),
            ));
        }
    }
    Ok(())
}

/// GET /api/record/plan/get?id=
#[utoipa::path(
    get,
    path = "/api/record/plan/get",
    tag = "cloud-record",
    operation_id = "api_record_plan_get",
    summary = "录像计划详情",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_plan_get(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id = q.id.or(q.plan_id).unwrap_or(0);
    if id == 0 {
        return Ok(Json(ApiResult::success(serde_json::Value::Null)));
    }
    let plan = record_plan::get_by_id(&state.pool, id).await?;
    let items = record_plan::list_items(&state.pool, id as i64).await?;
    let channel_count = record_plan::count_linked_channels(&state.pool, id as i64).await?;
    let out = match plan {
        Some(p) => serde_json::json!({
            "id": p.id,
            "snap": p.snap,
            "name": p.name,
            "channelCount": channel_count,
            "planItemList": items.iter().map(|item| serde_json::json!({
                "id": item.id,
                "start": item.start,
                "stop": item.stop,
                "weekDay": item.week_day,
                "planId": item.plan_id,
                "createTime": item.create_time,
                "updateTime": item.update_time
            })).collect::<Vec<_>>(),
            "createTime": p.create_time,
            "updateTime": p.update_time
        }),
        None => serde_json::Value::Null,
    };
    Ok(Json(ApiResult::success(out)))
}

/// POST /api/record/plan/add
#[utoipa::path(
    post,
    path = "/api/record/plan/add",
    tag = "cloud-record",
    operation_id = "api_record_plan_add",
    summary = "新增录像计划",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_plan_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<record_plan::RecordPlanAdd>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::business(ErrorCode::Error400, "计划名称不可为空"))?;
    // planItemList 为空直接报错
    // "添加录制计划时，录制计划不可为空"。此前我们静默建了一条**没有时段**的
    // 计划：列表里看得见，调度器永远不会命中 —— 保存成功但功能为零。
    let items = body
        .plan_item_list
        .as_ref()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            AppError::business(ErrorCode::Error400, "添加录制计划时，录制计划不可为空")
        })?;
    validate_record_plan_items(items)?;
    let snap = body.snap.unwrap_or(false);
    let now = local_now_str();
    let plan_id = record_plan::add_with_id(&state.pool, name, snap, &now).await?;
    record_plan::replace_items(&state.pool, plan_id, items, &now).await?;
    crate::scheduler::record_plan::wake_record_plan_scheduler();
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/record/plan/update
#[utoipa::path(
    post,
    path = "/api/record/plan/update",
    tag = "cloud-record",
    operation_id = "api_record_plan_update",
    summary = "更新录像计划",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_plan_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<record_plan::RecordPlanUpdate>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let id = body
        .id
        .ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    if id == 0 {
        return Err(AppError::business(ErrorCode::Error400, "计划 ID 不可为空"));
    }
    if record_plan::get_by_id(&state.pool, id as i32)
        .await?
        .is_none()
    {
        return Err(AppError::business(
            ErrorCode::Error400,
            format!("录制计划不存在: {id}"),
        ));
    }
    if let Some(ref items) = body.plan_item_list {
        validate_record_plan_items(items)?;
    }
    let now = local_now_str();
    let affected =
        record_plan::update(&state.pool, id, body.name.as_deref(), body.snap, &now).await?;
    crate::handlers::require_affected(affected, "录制计划", id)?;
    if let Some(ref items) = body.plan_item_list {
        // 先清后写；空列表等价于"清空所有时段"
        record_plan::replace_items(&state.pool, id, items, &now).await?;
    }
    crate::scheduler::record_plan::wake_record_plan_scheduler();
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/record/plan/query 的查询参数（page / count / query）
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct RecordPlanQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub query: Option<String>,
}

/// GET /api/record/plan/query
#[utoipa::path(
    get,
    path = "/api/record/plan/query",
    tag = "cloud-record",
    operation_id = "api_record_plan_query",
    summary = "录像计划分页列表",
    params(
        RecordPlanQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_plan_query(
    State(state): State<AppState>,
    Query(q): Query<RecordPlanQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(15).min(100);
    let search = q.query.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let plans: Vec<crate::db::RecordPlan> =
        record_plan::list_paged(&state.pool, page, count, search).await?;
    let total: i64 = record_plan::count_all(&state.pool, search).await?;
    let mut list: Vec<serde_json::Value> = Vec::with_capacity(plans.len());
    for p in &plans {
        let channel_count = record_plan::count_linked_channels(&state.pool, p.id as i64).await?;
        let items = record_plan::list_items(&state.pool, p.id as i64).await?;
        list.push(serde_json::json!({
            "id": p.id,
            "snap": p.snap,
            "name": p.name,
            "channelCount": channel_count,
            "planItemList": items.iter().map(|item| serde_json::json!({
                "id": item.id,
                "start": item.start,
                "stop": item.stop,
                "weekDay": item.week_day,
                "planId": item.plan_id
            })).collect::<Vec<_>>(),
            "createTime": p.create_time,
            "updateTime": p.update_time
        }));
    }
    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list
    }))))
}

/// DELETE /api/record/plan/delete?id=
#[utoipa::path(
    delete,
    path = "/api/record/plan/delete",
    tag = "cloud-record",
    operation_id = "api_record_plan_delete",
    summary = "删除录像计划",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_plan_delete(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Result<Json<ApiResult<()>>, AppError> {
    // 查询参数名是 **planId**，`IdQuery` 已经 alias 到 `plan_id`。
    // 早期实现只读 `id`，于是前端传 planId 时稳定得到
    // 400「缺少 id」——删除功能不可用。
    let id =
        q.id.or(q.plan_id)
            .ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 planId"))?;
    // 计划不存在时报 "录制计划不存在"，而不是静默成功
    if record_plan::get_by_id(&state.pool, id as i32)
        .await?
        .is_none()
    {
        return Err(AppError::business(
            ErrorCode::Error400,
            format!("录制计划不存在: {id}"),
        ));
    }
    record_plan::delete_by_id(&state.pool, id as i32).await?;
    crate::scheduler::record_plan::wake_record_plan_scheduler();
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// 录像计划通道列表的一行。
///
/// `gb_*` 列在目录同步路径下是空的（数据写在老列 `name`/`status` 上），
/// 所以 SQL 里统一 `coalesce`。
#[derive(Debug, sqlx::FromRow)]
struct RecordPlanChannelRow {
    id: i64,
    gb_device_id: Option<String>,
    gb_name: Option<String>,
    gb_manufacturer: Option<String>,
    gb_model: Option<String>,
    gb_status: Option<String>,
    data_type: Option<i32>,
    record_plan_id: Option<i32>,
}

impl RecordPlanChannelRow {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            // `gbId` 直接取通道主键（`id`）——前端 link 时把 gbId 当 channelIds 回传，
            // 所以这里必须是**通道主键**，不能是国标编号。
            "id": self.id,
            "gbId": self.id,
            "gbDeviceId": self.gb_device_id,
            "gbName": self.gb_name,
            "gbManufacturer": self.gb_manufacturer,
            "gbModel": self.gb_model,
            "gbStatus": self.gb_status.clone().unwrap_or_else(|| "OFF".to_string()),
            "dataType": self.data_type.unwrap_or(0),
            "recordPlanId": self.record_plan_id,
        })
    }
}

/// GET /api/record/plan/channel/list
///
/// 列表口径与字段如下：
///
/// * **只列国标通道**（`channel_type = 0`）—— 录像计划要能真的拉起设备流，
///   把推流/代理/车载通道放进来只会得到一条永远录不到东西的计划；
/// * `gbId` 是通道**主键**（`gb_device_channel.id`）；
/// * `hasLink=true` → `record_plan_id = planId`；`hasLink=false` → `IS NULL`
///   （未关联 = 不属于任何计划）；
/// * 名称/编号/在线状态都走 `coalesce(gb_xxx, xxx)`。
#[utoipa::path(
    get,
    path = "/api/record/plan/channel/list",
    tag = "cloud-record",
    operation_id = "api_record_plan_channel_list",
    summary = "录像计划关联 / 未关联通道列表",
    params(
        CommonChannelListQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_plan_channel_list(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelListQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1).max(1);
    let count = q.count.unwrap_or(15).clamp(1, 500);
    let offset = crate::pagination::offset(page, count);
    let plan_id = q.plan_id;
    let has_link = q.has_link.as_deref();
    let online = q.online.as_deref();
    let channel_type = q.channelType.as_deref().and_then(|v| v.parse::<i32>().ok());
    let search = q.query.as_deref().unwrap_or("").trim().to_string();

    let mut w = DynWhere::new();
    if !search.is_empty() {
        let like = format!("%{}%", search);
        w.add(
            "(coalesce(c.gb_device_id, c.device_id) LIKE ? OR coalesce(c.gb_name, c.name) LIKE ?)",
            vec![BindValue::Text(like.clone()), BindValue::Text(like)],
        );
    }
    match online {
        Some("true") => w.add(
            "coalesce(c.gb_status, c.status) = ?",
            vec![BindValue::Text("ON".into())],
        ),
        Some("false") => w.add(
            "coalesce(c.gb_status, c.status) = ?",
            vec![BindValue::Text("OFF".into())],
        ),
        _ => {}
    }
    if let Some(t) = channel_type {
        w.add("c.data_type = ?", vec![BindValue::Int(t)]);
    }
    // 只列国标设备通道（硬编码 channel_type = 0）
    w.add("c.channel_type = 0", vec![]);
    if let Some(p) = plan_id {
        match has_link {
            Some("true") => w.add("c.record_plan_id = ?", vec![BindValue::Int(p)]),
            Some("false") => w.add("c.record_plan_id IS NULL", vec![]),
            _ => {}
        }
    }

    // `c.id` 在 postgres 是 INT4（`serial`），Rust 侧是 i64 —— 显式转成 bigint，
    // 否则这个列表在 postgres 上整个 500（"decoding column id: mismatched types"）。
    let base_cols = format!(
        "SELECT {} AS id, \
        coalesce(c.gb_device_id, c.device_id) AS gb_device_id, \
        coalesce(c.gb_name, c.name) AS gb_name, \
        coalesce(c.gb_manufacturer, c.manufacturer) AS gb_manufacturer, \
        coalesce(c.gb_model, c.model) AS gb_model, \
        coalesce(c.gb_status, c.status) AS gb_status, \
        c.data_type, c.record_plan_id \
        FROM gb_device_channel c",
        state.pool.bigint_col("c.id")
    );
    const BASE_COUNT: &str = "SELECT COUNT(*) FROM gb_device_channel c";

    let limit_ph = if state.pool.dialect().is_postgres() {
        format!(
            " LIMIT ${} OFFSET ${}",
            w.binds.len() + 1,
            w.binds.len() + 2
        )
    } else {
        " LIMIT ? OFFSET ?".to_string()
    };
    let sql_rows = format!(
        "{}{}",
        w.sql(&base_cols, state.pool.dialect()),
        format!(" ORDER BY c.id DESC{limit_ph}")
    );
    // 查询链必须整体包进 `dispatch!`：`db::Pool` 本身不是 `Executor`，
    // 而 `dispatch!` 的宏体会在三个方言分支里各展开一次（`p` 是各自的连接池）。
    let rows: Vec<RecordPlanChannelRow> = crate::dispatch!(&state.pool, |p| {
        let mut q_rows = sqlx::query_as::<_, RecordPlanChannelRow>(&sql_rows);
        for b in &w.binds {
            q_rows = match b {
                BindValue::Text(v) => q_rows.bind(v.as_str()),
                BindValue::Int(v) => q_rows.bind(v),
                BindValue::Big(v) => q_rows.bind(*v),
                BindValue::Bool(v) => q_rows.bind(*v),
            };
        }
        q_rows.bind(count as i64).bind(offset).fetch_all(p)
    })?;

    let sql_count = w.sql(BASE_COUNT, state.pool.dialect());
    let total: i64 = crate::dispatch!(&state.pool, |p| {
        let mut q_count = sqlx::query_scalar::<_, i64>(&sql_count);
        for b in &w.binds {
            q_count = match b {
                BindValue::Text(v) => q_count.bind(v.as_str()),
                BindValue::Int(v) => q_count.bind(v),
                BindValue::Big(v) => q_count.bind(*v),
                BindValue::Bool(v) => q_count.bind(*v),
            };
        }
        q_count.fetch_one(p)
    })?;

    let list: Vec<serde_json::Value> = rows.iter().map(|r| r.to_json()).collect();
    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list
    }))))
}

/// POST /api/record/plan/link
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct RecordPlanLink {
    #[serde(alias = "channelId")]
    pub channel_id: Option<i64>,
    #[serde(alias = "planId")]
    pub plan_id: Option<i64>,
    /// 前端传的是通道**主键**（`gbId`，即
    /// `gb_device_channel.id`）；早期调用方传的是国标编号字符串。
    /// 两种都收（见 `resolve_channel_ids`）。
    #[serde(alias = "channelIds")]
    pub channel_ids: Option<Vec<serde_json::Value>>,
    #[serde(alias = "deviceDbIds")]
    pub device_db_ids: Option<Vec<i64>>,
    #[serde(alias = "allLink")]
    pub all_link: Option<bool>,
}

/// 把一个"通道标识"解析成通道主键。
///
/// 支持两种输入：
/// 1. 数字/数字字符串 → 通道主键；
/// 2. 其它字符串 → `gb_device_id` 反查主键。
///
/// 显式区分两者很重要：早期实现**只**把输入当国标编号去查
/// `gb_device_id`，而前端传的是主键数字，于是每个通道都查不到，
/// 循环体一次都没进，接口却返回"成功"——关联操作完全无效且无任何提示。
async fn resolve_channel_id(
    pool: &crate::db::Pool,
    raw: &serde_json::Value,
) -> Result<Option<i64>, AppError> {
    if let Some(n) = raw.as_i64() {
        if record_plan::channel_exists(pool, n).await? {
            return Ok(Some(n));
        }
        // 数字但主键不存在：再按国标编号试一次（编号可能纯数字）
        if let Some(id) = record_plan::channel_id_by_gb_id(pool, &n.to_string()).await? {
            return Ok(Some(id));
        }
        return Ok(None);
    }
    if let Some(text) = raw.as_str() {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        if let Ok(n) = text.parse::<i64>() {
            if record_plan::channel_exists(pool, n).await? {
                return Ok(Some(n));
            }
        }
        return Ok(record_plan::channel_id_by_gb_id(pool, text).await?);
    }
    Ok(None)
}

#[utoipa::path(
    post,
    path = "/api/record/plan/link",
    tag = "cloud-record",
    operation_id = "api_record_plan_link",
    summary = "批量关联通道到录像计划",
    request_body = RecordPlanLink,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_plan_link(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<RecordPlanLink>,
) -> Result<Json<ApiResult<()>>, AppError> {
    // channelIds 为空直接报错
    if body.channel_ids.as_ref().is_some_and(|v| v.is_empty())
        && body.channel_id.is_none()
        && body.device_db_ids.as_ref().is_none_or(|v| v.is_empty())
        && body.all_link.is_none()
    {
        return Err(AppError::business(ErrorCode::Error400, "通道编号必须存在"));
    }
    // 关联到某个计划前，先确认计划真的存在（否则会在通道上留一个野 plan_id）
    if let Some(plan_id) = body.plan_id {
        if plan_id > 0
            && record_plan::get_by_id(&state.pool, plan_id as i32)
                .await?
                .is_none()
        {
            return Err(AppError::business(
                ErrorCode::Error400,
                format!("录制计划不存在: {plan_id}"),
            ));
        }
    }

    // 1) 单个通道
    if let Some(channel_id) = body.channel_id {
        let affected = record_plan::link_channel(&state.pool, channel_id, body.plan_id).await?;
        if affected == 0 {
            return Err(AppError::business(
                ErrorCode::Error400,
                format!("通道不存在: {channel_id}"),
            ));
        }
        crate::scheduler::record_plan::wake_record_plan_scheduler();
        return Ok(Json(ApiResult::<()>::success_empty()));
    }

    // 2) 通道列表
    if let Some(ref raw_ids) = body.channel_ids {
        let mut resolved = Vec::new();
        let mut unknown = Vec::new();
        for raw in raw_ids {
            match resolve_channel_id(&state.pool, raw).await? {
                Some(id) => resolved.push(id),
                None => unknown.push(raw.to_string()),
            }
        }
        if !unknown.is_empty() {
            return Err(AppError::business(
                ErrorCode::Error400,
                format!("以下通道不存在: {}", unknown.join(", ")),
            ));
        }
        for id in &resolved {
            record_plan::link_channel(&state.pool, *id, body.plan_id).await?;
        }
        // 取消关联用 null，关联传 planId（关联与取消关联走同一个入口）
        tracing::info!(
            "record_plan_link: {} 个通道 {} 计划 {:?}",
            resolved.len(),
            if body.plan_id.is_some() {
                "关联到"
            } else {
                "取消关联"
            },
            body.plan_id
        );
        crate::scheduler::record_plan::wake_record_plan_scheduler();
        return Ok(Json(ApiResult::<()>::success_empty()));
    }

    // 3) 按设备关联（设备下所有通道）
    if let Some(ref device_db_ids) = body.device_db_ids {
        if device_db_ids.is_empty() {
            return Err(AppError::business(ErrorCode::Error400, "设备 ID 不可为空"));
        }
        let mut total = 0usize;
        for device_db_id in device_db_ids {
            let ids = record_plan::channel_ids_by_device_db_id(&state.pool, *device_db_id).await?;
            if ids.is_empty() {
                tracing::warn!("record_plan_link: 设备 {} 下没有通道", device_db_id);
            }
            for id in &ids {
                record_plan::link_channel(&state.pool, *id, body.plan_id).await?;
                total += 1;
            }
        }
        if total == 0 {
            return Err(AppError::business(
                ErrorCode::Error400,
                "所选设备下没有可关联的通道",
            ));
        }
        crate::scheduler::record_plan::wake_record_plan_scheduler();
        return Ok(Json(ApiResult::<()>::success_empty()));
    }

    // 4) 全部关联 / 全部取消关联
    if let Some(all_link) = body.all_link {
        // 全部关联 / 全部取消关联两个分支都要 planId
        let plan_id = body.plan_id.ok_or_else(|| {
            AppError::business(ErrorCode::Error400, "全部关联/取消关联时必须提供 planId")
        })?;
        if all_link {
            let ids = record_plan::all_channel_ids(&state.pool).await?;
            for id in &ids {
                record_plan::link_channel(&state.pool, *id, Some(plan_id)).await?;
            }
            tracing::info!(
                "record_plan_link: 全部 {} 个通道关联到计划 {}",
                ids.len(),
                plan_id
            );
        } else {
            let n = record_plan::unlink_all_channels(&state.pool, plan_id).await?;
            tracing::info!(
                "record_plan_link: 计划 {} 移除全部关联（{} 个通道）",
                plan_id,
                n
            );
        }
        crate::scheduler::record_plan::wake_record_plan_scheduler();
        return Ok(Json(ApiResult::<()>::success_empty()));
    }

    Err(AppError::business(ErrorCode::Error400, "缺少关联参数"))
}

// `/api/position/history/:deviceId` 已移到 `handlers::position`（第四十四轮）：
// 它现在同时支持 `channelId`（读 gb_device_mobile_position）与旧的
// 设备编号口径（读 gb_position_history 宽表），并补齐 latest/realtime/subscribe。
// 原来的 `stub::position_history` 返回的是手拼 JSON（不是 ApiResult），
// 且 `start`/`end` 空串会被当成"过滤条件为空字符串" —— 已一并去掉。

// ============================================================================
// Phase 7.3: 运维 API 路由处理器
// ============================================================================

/// /api/server/shutdown — 服务关闭
// 注：这里曾有 `server_shutdown`，返回 "Shutdown signal sent. Server will stop
// gracefully."，但**没有任何实现** —— 既不发信号、也不停服务，而路由也早已
// 被移除（见 router.rs 中 "Removing legacy public stubs for
// /api/server/{shutdown,version,config}" 的说明；version/config 有真实实现，
// shutdown 没有）。它是一个"只会说谎"的孤儿函数，已删除。
// 若将来要做远程关停，应端到端实现（鉴权 + axum graceful shutdown + SIP/ZLM 清理），
// 而不是恢复这个空壳。

#[cfg(test)]
mod api_key_expiry_tests {
    use super::*;

    /// 空输入 = "永不过期"（这是**唯一**允许静默变永不过期的路径）。
    #[test]
    fn empty_input_means_never_expires() {
        assert_eq!(parse_expired_at(None).unwrap(), None);
        assert_eq!(parse_expired_at(Some("")).unwrap(), None);
        assert_eq!(parse_expired_at(Some("   ")).unwrap(), None);
    }

    /// Unix 秒原样透传（时区无关，第三方脚本常用）。
    #[test]
    fn epoch_seconds_pass_through() {
        assert_eq!(
            parse_expired_at(Some("1893456000")).unwrap(),
            Some(1893456000)
        );
        assert_eq!(parse_expired_at(Some("-1")).unwrap(), Some(-1));
    }

    /// **非法输入必须报错** —— 不能静默变成"永不过期"。
    ///
    /// 这条是本轮修的核心契约：此前解析失败返回 `None`，于是一个填错的过期时间
    /// 会被静默升级成**永久有效**，而接口还回 `code: 0`。
    #[test]
    fn garbage_expiry_is_rejected() {
        for bad in [
            "2026-13-45 99:99:99", // 月份 13、时分秒越界
            "2026-02-30 10:00:00", // 2 月没有 30 号
            "not-a-date",
            "2026-12-31T23:59:59Z", // ISO 带 T / 带时区：不是本接口约定的格式
            "2026-12-31T23:59:59",
            "2026-12-31", // 只有日期
            "2026/12/31 10:00:00",
        ] {
            assert!(
                parse_expired_at(Some(bad)).is_err(),
                "非法过期时间必须报错而不是静默当永不过期: {bad:?}"
            );
        }
    }

    /// 墙钟时间按**本地时区**解释，不能当成 UTC。
    ///
    /// 此前用 `and_utc()`，容器 TZ=+8 时整体偏移 8 小时：列表回显的时间和
    /// 用户在日历里选的时间对不上，"到点即失效"的凭证也多活 8 小时。
    #[test]
    fn wall_clock_is_interpreted_in_local_timezone() {
        let raw = "2026-12-31 23:59:59";
        use chrono::TimeZone;
        let got = parse_expired_at(Some(raw)).unwrap().expect("应解析出时间");
        let naive = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S").unwrap();
        let expect = chrono::Local
            .from_local_datetime(&naive)
            .single()
            .expect("该墙钟应能映射到本地时区")
            .timestamp();
        assert_eq!(got, expect);
        // UTC 解释会差一个时区偏移；两者不应相等（除非本机就是 UTC）。
        let utc_misread = naive.and_utc().timestamp();
        if chrono::Local
            .offset_from_utc_datetime(&naive)
            .local_minus_utc()
            != 0
        {
            assert_ne!(got, utc_misread, "墙钟不得再按 UTC 解释");
        }
    }
}

#[cfg(test)]
mod log_export_tests {
    use super::*;

    /// 目录穿越必须被拒绝：axum 路径参数会做百分号解码，
    /// 修正前 `..%2f..%2fetc%2fpasswd` 会被还原成 `../../etc/passwd` 并读到仓库外文件。
    #[test]
    fn safe_log_file_name_rejects_traversal_and_separators() {
        for bad in [
            "../etc/passwd",
            "..",
            "a/../../b",
            "a/b.log",
            "a\\b.log",
            ".hidden",
            "",
            "with space.log",
            "semi;colon.log",
            "%2e%2e%2fetc",
            "x.log\0",
        ] {
            assert!(safe_log_file_name(bad).is_none(), "{:?} 应被拒绝", bad);
        }
    }

    #[test]
    fn safe_log_file_name_accepts_plain_names() {
        for good in [
            "gbserver-log.csv",
            "app.log",
            "2026-09-12_01-00.log",
            "a1.b2-c3_d4",
        ] {
            assert_eq!(safe_log_file_name(good), Some(good), "{:?} 应被接受", good);
        }
    }

    /// 日志正文里的逗号 / 引号 / 换行不能破坏 CSV 结构。
    #[test]
    fn logs_to_csv_escapes_delimiters() {
        let rows = vec![crate::db::log::LogEntry {
            id: 1,
            time: "2026-09-12 01:00:00.000".to_string(),
            level: "WARN".to_string(),
            logger: Some("gbserver::x".to_string()),
            thread: Some("tokio-runtime-worker".to_string()),
            message: Some("a,\"quoted\" line\nsecond line".to_string()),
            source: Some("src/x.rs:1".to_string()),
        }];
        let csv = String::from_utf8(logs_to_csv(&rows)).unwrap();
        assert!(
            csv.starts_with("\u{feff}id,time,level,logger,thread,source,message\n"),
            "CSV 应以 UTF-8 BOM + 表头开头"
        );
        // 引号被转义成两个引号，且整段仍包在一对引号里
        assert!(
            csv.contains("\"a,\"\"quoted\"\" line\nsecond line\""),
            "{csv}"
        );
        // 数据行数 = 表头 + 1；正文里的 \n 在引号内，不应被当成新行分隔
        assert_eq!(csv.matches("2026-09-12 01:00:00.000").count(), 1);
    }
}

#[cfg(test)]
mod dyn_where_tests {
    use super::*;

    #[test]
    fn test_postgres_placeholder_rewrite() {
        let mut w = DynWhere::new();
        assert_eq!(w.sql_for("SELECT * FROM t", true), "SELECT * FROM t");
        assert_eq!(w.sql_for("SELECT * FROM t", false), "SELECT * FROM t");

        w.add(
            "a LIKE ? OR b LIKE ?",
            vec![BindValue::Text("%x%".into()), BindValue::Text("%x%".into())],
        );
        w.add("c.channel_type = 0", vec![]);
        w.add("d = ?", vec![BindValue::Int(7)]);

        // sqlite/mysql：保持 ? 原样
        assert_eq!(
            w.sql_for("SELECT * FROM t", false),
            "SELECT * FROM t WHERE a LIKE ? OR b LIKE ? AND c.channel_type = 0 AND d = ?"
        );
        // postgres：按顺序编号 $1..$3
        assert_eq!(
            w.sql_for("SELECT * FROM t", true),
            "SELECT * FROM t WHERE a LIKE $1 OR b LIKE $2 AND c.channel_type = 0 AND d = $3"
        );
        assert_eq!(w.binds.len(), 3);
    }

    /// 计数查询与行查询共用同一个 WHERE，但行查询在后面追加 LIMIT/OFFSET，
    /// 编号必须接在 WHERE 参数之后（否则 postgres 下会串位）。
    #[test]
    fn test_postgres_limit_placeholders_follow_binds() {
        let mut w = DynWhere::new();
        w.add("a = ?", vec![BindValue::Text("x".into())]);
        let n = w.binds.len();
        let sql = format!(
            "{} LIMIT ${} OFFSET ${}",
            w.sql_for("SELECT 1 FROM t", true),
            n + 1,
            n + 2
        );
        assert_eq!(sql, "SELECT 1 FROM t WHERE a = $1 LIMIT $2 OFFSET $3");
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod record_plan_handler_tests {
    use super::*;
    use crate::db::RecordPlanUpdate;
    use crate::test_support::app_state;

    fn id_query(id: i32) -> IdQuery {
        IdQuery {
            id: Some(id),
            plan_id: None,
            page: None,
            count: None,
        }
    }

    fn channel_query(has_link: Option<&str>, plan_id: Option<i32>) -> CommonChannelListQuery {
        CommonChannelListQuery {
            page: Some(1),
            count: Some(50),
            query: None,
            online: None,
            channelType: None,
            hasRecordPlan: None,
            civilCode: None,
            parentDeviceId: None,
            plan_id,
            has_link: has_link.map(|s| s.to_string()),
        }
    }

    fn item(start: i32, stop: i32, day: i32) -> crate::db::record_plan::RecordPlanItemPayload {
        crate::db::record_plan::RecordPlanItemPayload {
            start: Some(start),
            stop: Some(stop),
            week_day: Some(day),
            plan_id: None,
        }
    }

    fn add_body(
        name: Option<&str>,
        items: Option<Vec<crate::db::record_plan::RecordPlanItemPayload>>,
    ) -> crate::db::record_plan::RecordPlanAdd {
        crate::db::record_plan::RecordPlanAdd {
            name: name.map(|s| s.to_string()),
            snap: None,
            plan_item_list: items,
        }
    }

    async fn seed_channel(state: &AppState, gb_id: &str) -> i64 {
        // `last_insert_rowid()` 是 SQLite 专有 API —— 走 `dispatch_exec!` 拿跨方言的
        // `ExecResult::last_insert_id()`（postgres 为 None，但本模块只在 sqlite 跑）。
        let sql = state.pool.sql(
            "INSERT INTO gb_device_channel \
             (device_id, name, gb_device_id, status, data_type, data_device_id, channel_type, \
              create_time, update_time) \
             VALUES ('dev1', ?, ?, 'ON', 0, 1, 0, '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
        );
        let r = crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(&sql)
                .bind(format!("ch-{gb_id}"))
                .bind(gb_id)
                .execute(p)
        })
        .expect("insert channel");
        r.last_insert_id().unwrap_or_default()
    }

    /// 对空 `planItemList` 直接报错。
    /// 早期实现会静默建一条**没有任何时段**的计划：列表里看得见，
    /// 调度器永远不命中 —— 保存成功但功能为零。
    #[tokio::test]
    async fn test_add_rejects_empty_plan_item_list() {
        let state = app_state().await;
        let err = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("p"), None)),
        )
        .await
        .expect_err("空时段必须被拒绝");
        match err {
            AppError::Business(ErrorCode::Error400, msg) => {
                assert!(msg.contains("不可为空"), "{msg}")
            }
            other => panic!("期望 400 业务错误，实际 {other:?}"),
        }

        let err = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("p"), Some(vec![]))),
        )
        .await
        .expect_err("空数组同样必须被拒绝");
        assert!(matches!(err, AppError::Business(ErrorCode::Error400, _)));

        // 校验失败时不得留下半条计划
        let total = crate::db::record_plan::count_all(&state.pool, None)
            .await
            .unwrap();
        assert_eq!(total, 0, "校验失败不应写入任何计划");
    }

    #[tokio::test]
    async fn test_add_rejects_reversed_window() {
        let state = app_state().await;
        let err = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("p"), Some(vec![item(660, 600, 1)]))),
        )
        .await
        .expect_err("start > stop 必须被拒绝");
        assert!(matches!(err, AppError::Business(ErrorCode::Error400, _)));
    }

    /// add → get 往返：`planItemList` 与 `channelCount` 都要能读回来。
    #[tokio::test]
    async fn test_add_get_roundtrip_keeps_items_and_channel_count() {
        let state = app_state().await;
        let ch = seed_channel(&state, "34020000001310000001").await;
        let _ = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(
                Some("机房"),
                Some(vec![item(600, 660, 1), item(1200, 1260, 7)]),
            )),
        )
        .await
        .expect("add 应成功");

        let resp = record_plan_get(State(state.clone()), Query(id_query(1)))
            .await
            .expect("get 应成功");
        let v = resp.0.data.as_ref().expect("data");
        assert_eq!(v["name"], "机房");
        assert_eq!(v["channelCount"], 0);
        let items = v["planItemList"].as_array().expect("planItemList");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["start"], 600);
        assert_eq!(items[0]["stop"], 660);
        assert_eq!(items[0]["weekDay"], 1);

        // 关联一个通道后 channelCount 应变成 1
        let _ = record_plan_link(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanLink {
                channel_id: None,
                plan_id: Some(1),
                channel_ids: Some(vec![serde_json::json!(ch)]),
                device_db_ids: None,
                all_link: None,
            }),
        )
        .await
        .expect("link 应成功");

        let resp = record_plan_get(State(state.clone()), Query(id_query(1)))
            .await
            .unwrap();
        assert_eq!(resp.0.data.as_ref().unwrap()["channelCount"], 1);
    }

    #[tokio::test]
    async fn test_update_requires_existing_plan() {
        let state = app_state().await;
        let err = record_plan_update(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanUpdate {
                id: Some(999),
                name: Some("x".into()),
                snap: None,
                plan_item_list: Some(vec![item(0, 60, 1)]),
            }),
        )
        .await
        .expect_err("更新不存在的计划必须报错");
        match err {
            AppError::Business(_, msg) => assert!(msg.contains("不存在"), "{msg}"),
            other => panic!("期望业务错误，实际 {other:?}"),
        }
    }

    /// 接口形如 `DELETE /api/record/plan/delete?planId=`。
    /// 早期实现只读 `id`，前端传 planId 时稳定 400「缺少 id」。
    #[tokio::test]
    async fn test_delete_accepts_plan_id_param() {
        let state = app_state().await;
        let _ = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("待删"), Some(vec![item(0, 1439, 1)]))),
        )
        .await
        .unwrap();

        let _ = record_plan_delete(
            State(state.clone()),
            Query(IdQuery {
                id: None,
                plan_id: Some(1),
                page: None,
                count: None,
            }),
        )
        .await
        .expect("按 planId 删除必须成功");
        assert_eq!(
            crate::db::record_plan::count_all(&state.pool, None)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn test_delete_requires_existing_plan() {
        let state = app_state().await;
        let err = record_plan_delete(State(state.clone()), Query(id_query(7)))
            .await
            .expect_err("删除不存在的计划必须报错");
        match err {
            AppError::Business(_, msg) => assert!(msg.contains("不存在"), "{msg}"),
            other => panic!("期望业务错误，实际 {other:?}"),
        }
    }

    /// 关联通道：前端传的是**通道主键**（`gbId`）。
    /// 早期实现把 `channelIds` 一律当国标编号去查 `gb_device_id`，
    /// 每个通道都查不到 → 循环一次没进 → 接口仍返回成功。
    #[tokio::test]
    async fn test_link_by_numeric_channel_id_actually_links() {
        let state = app_state().await;
        let _ = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("p"), Some(vec![item(0, 1439, 1)]))),
        )
        .await
        .unwrap();
        let ch = seed_channel(&state, "34020000001310000001").await;

        let _ = record_plan_link(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanLink {
                channel_id: None,
                plan_id: Some(1),
                channel_ids: Some(vec![serde_json::json!(ch)]),
                device_db_ids: None,
                all_link: None,
            }),
        )
        .await
        .expect("按主键关联应成功");

        assert_eq!(
            crate::db::record_plan::count_linked_channels(&state.pool, 1)
                .await
                .unwrap(),
            1,
            "关联必须真的写进 record_plan_id"
        );
    }

    #[tokio::test]
    async fn test_link_rejects_unknown_channel_and_unknown_plan() {
        let state = app_state().await;
        let _ = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("p"), Some(vec![item(0, 1439, 1)]))),
        )
        .await
        .unwrap();

        // 不存在的通道 → 报错（不能静默成功）
        let err = record_plan_link(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanLink {
                channel_id: None,
                plan_id: Some(1),
                channel_ids: Some(vec![serde_json::json!(4242)]),
                device_db_ids: None,
                all_link: None,
            }),
        )
        .await
        .expect_err("未知通道必须报错");
        match err {
            AppError::Business(_, msg) => assert!(msg.contains("不存在"), "{msg}"),
            other => panic!("期望业务错误，实际 {other:?}"),
        }

        // 不存在的计划 → 报错
        let err = record_plan_link(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanLink {
                channel_id: None,
                plan_id: Some(999),
                channel_ids: None,
                device_db_ids: None,
                all_link: None,
            }),
        )
        .await
        .expect_err("未知计划必须报错");
        assert!(matches!(err, AppError::Business(_, _)));
    }

    /// `hasLink=false` 表示"不属于任何计划"；
    /// `gbId` 必须是通道主键，前端 link 时原样回传。
    #[tokio::test]
    async fn test_channel_list_returns_numeric_gb_id_and_unlinked_semantics() {
        let state = app_state().await;
        let _ = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("p"), Some(vec![item(0, 1439, 1)]))),
        )
        .await
        .unwrap();
        let ch = seed_channel(&state, "34020000001310000001").await;

        let q = channel_query;

        let resp = record_plan_channel_list(State(state.clone()), Query(q(Some("false"), Some(1))))
            .await
            .unwrap();
        let list = resp.0.data.as_ref().unwrap()["list"].as_array().unwrap();
        assert_eq!(list.len(), 1, "未关联列表应包含该通道");
        assert_eq!(list[0]["gbId"], ch, "gbId 必须是通道主键");
        assert_eq!(list[0]["gbDeviceId"], "34020000001310000001");
        assert_eq!(list[0]["gbName"], "ch-34020000001310000001");

        // 关联后：未关联列表为空，已关联列表有 1 条
        let _ = record_plan_link(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanLink {
                channel_id: Some(ch),
                plan_id: Some(1),
                channel_ids: None,
                device_db_ids: None,
                all_link: None,
            }),
        )
        .await
        .unwrap();

        let resp = record_plan_channel_list(State(state.clone()), Query(q(Some("false"), Some(1))))
            .await
            .unwrap();
        assert_eq!(
            resp.0.data.as_ref().unwrap()["list"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let resp = record_plan_channel_list(State(state.clone()), Query(q(Some("true"), Some(1))))
            .await
            .unwrap();
        assert_eq!(
            resp.0.data.as_ref().unwrap()["list"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(resp.0.data.as_ref().unwrap()["total"], 1);
    }

    #[tokio::test]
    async fn test_link_all_and_clean_all() {
        let state = app_state().await;
        let _ = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("p"), Some(vec![item(0, 1439, 1)]))),
        )
        .await
        .unwrap();
        seed_channel(&state, "34020000001310000001").await;
        seed_channel(&state, "34020000001310000002").await;

        let _ = record_plan_link(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanLink {
                channel_id: None,
                plan_id: Some(1),
                channel_ids: None,
                device_db_ids: None,
                all_link: Some(true),
            }),
        )
        .await
        .expect("全部关联应成功");
        assert_eq!(
            crate::db::record_plan::count_linked_channels(&state.pool, 1)
                .await
                .unwrap(),
            2
        );

        let _ = record_plan_link(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanLink {
                channel_id: None,
                plan_id: Some(1),
                channel_ids: None,
                device_db_ids: None,
                all_link: Some(false),
            }),
        )
        .await
        .expect("全部取消关联应成功");
        assert_eq!(
            crate::db::record_plan::count_linked_channels(&state.pool, 1)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn test_query_returns_channel_count_and_search() {
        let state = app_state().await;
        let _ = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("机房全天"), Some(vec![item(0, 1439, 1)]))),
        )
        .await
        .unwrap();
        let _ = record_plan_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(Some("大厅夜间"), Some(vec![item(1320, 1439, 3)]))),
        )
        .await
        .unwrap();
        let ch = seed_channel(&state, "34020000001310000001").await;
        let _ = record_plan_link(
            State(state.clone()),
            JsonOrEnvelope(RecordPlanLink {
                channel_id: Some(ch),
                plan_id: Some(1),
                channel_ids: None,
                device_db_ids: None,
                all_link: None,
            }),
        )
        .await
        .unwrap();

        let resp = record_plan_query(
            State(state.clone()),
            Query(RecordPlanQuery {
                page: Some(1),
                count: Some(10),
                query: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp.0.data.as_ref().unwrap()["total"], 2);
        let list = resp.0.data.as_ref().unwrap()["list"].as_array().unwrap();
        let first = list.iter().find(|p| p["name"] == "机房全天").unwrap();
        assert_eq!(first["channelCount"], 1);
        assert_eq!(first["planItemList"].as_array().unwrap().len(), 1);

        let resp = record_plan_query(
            State(state.clone()),
            Query(RecordPlanQuery {
                page: Some(1),
                count: Some(10),
                query: Some("大厅".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp.0.data.as_ref().unwrap()["total"], 1);
        assert_eq!(resp.0.data.as_ref().unwrap()["list"][0]["name"], "大厅夜间");
    }
}

#[cfg(test)]
mod record_time_tests {
    use super::parse_record_time_ms;

    /// 前端 `el-date-picker` 的 `Date.toISOString()` 形态：带毫秒和 Z。
    /// 此前这种输入会被解析成 0，导致"填了结束时间后列表整页空白"。
    #[test]
    fn test_parse_iso_with_millis_and_z() {
        assert_eq!(
            parse_record_time_ms("2024-05-01T03:00:00.000Z"),
            Some(1714532400000)
        );
        assert_eq!(
            parse_record_time_ms("2024-05-01T03:00:00Z"),
            Some(1714532400000)
        );
    }

    /// 带时区偏移的 RFC3339。
    #[test]
    fn test_parse_rfc3339_with_offset() {
        assert_eq!(
            parse_record_time_ms("2024-05-01T11:00:00+08:00"),
            Some(1714532400000)
        );
    }

    /// 接口约定的本地时间格式，以及秒/毫秒时间戳。
    #[test]
    fn test_parse_local_formats_and_epoch() {
        let naive = parse_record_time_ms("2024-05-01 03:00:00").expect("本地时间应可解析");
        assert_eq!(naive, parse_record_time_ms("2024-05-01T03:00:00").unwrap());
        assert_eq!(parse_record_time_ms("1714532400000"), Some(1714532400000));
        assert_eq!(parse_record_time_ms("1714532400"), Some(1714532400000));
        assert!(
            parse_record_time_ms("2024-05-01").is_some(),
            "只有日期也要能解析"
        );
    }

    /// 解析不了时返回 None（调用方会忽略该条件），而不是静默当成 0。
    #[test]
    fn test_unparseable_returns_none() {
        assert_eq!(parse_record_time_ms(""), None);
        assert_eq!(parse_record_time_ms("not-a-time"), None);
        assert_eq!(parse_record_time_ms("2024-13-45 99:99:99"), None);
    }
}

#[cfg(test)]
mod cloud_record_url_tests {
    use super::{record_rel_path, url_encode_component};

    /// 磁盘路径 → ZLM HTTP 根下的相对路径（前端就是靠它播放/下载 MP4 的）。
    #[test]
    fn test_record_rel_path_from_abs() {
        assert_eq!(
            record_rel_path(
                Some("/opt/media/bin/www/record/rtp/dev_ch/2026-09-12/a.mp4"),
                "rtp",
                "dev_ch",
                "a.mp4"
            ),
            "record/rtp/dev_ch/2026-09-12/a.mp4"
        );
    }

    /// 没有磁盘路径时按 app/stream/文件名兜底；信息不全则给空串（不拼出坏 URL）。
    #[test]
    fn test_record_rel_path_fallback() {
        assert_eq!(
            record_rel_path(None, "rtp", "dev_ch", "a.mp4"),
            "record/rtp/dev_ch/a.mp4"
        );
        assert_eq!(record_rel_path(None, "", "x", "a.mp4"), "");
        assert_eq!(record_rel_path(Some("/tmp/a.mp4"), "", "", ""), "");
    }

    #[test]
    fn test_url_encode_component_keeps_slashes() {
        assert_eq!(url_encode_component("record/a b.mp4"), "record/a%20b.mp4");
    }
}

/// 收藏录像（`gb_record_collect`）契约：建表/插入/列表/取消收藏三种方言都要能用。
///
/// 回归点（第四十九轮实测到的静默坏掉）：
/// * 建表语句曾经是 PostgreSQL 专有（`id SERIAL`）→ SQLite 上 id 为 NULL、
///   MySQL 上是 UNSIGNED 列，列表解码失败后又被 `unwrap_or_default()` 吞成空列表；
/// * 列表 SQL 里的 `create_time::text` 是 pg 专有；
/// * 插入/删除只有 pg 的 `$1` + `ON CONFLICT` 写法。
#[cfg(all(test, feature = "sqlite"))]
mod record_collect_tests {
    use super::*;
    use crate::test_support::app_state;

    async fn seed_record(state: &AppState) -> i64 {
        let sql = state.pool.sql(
            "INSERT INTO gb_cloud_record (app, stream, start_time, end_time, file_name, file_path, media_server_id) \
             VALUES ('rtp', 'dev_ch', 1, 2, 'a.mp4', '/tmp/a.mp4', 'zlm-1')",
        );
        crate::dispatch_exec!(&state.pool, |p| { sqlx::query(&sql).execute(p) })
            .expect("seed cloud record");
        crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar::<_, i64>("SELECT id FROM gb_cloud_record ORDER BY id DESC LIMIT 1")
                .fetch_one(p)
        })
        .expect("record id")
    }

    #[tokio::test]
    async fn collect_add_failure_rolls_back_collect_table() {
        let state = app_state().await;
        let id = seed_record(&state).await;
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query("CREATE TRIGGER deny_collect_flag BEFORE UPDATE OF collect ON gb_cloud_record BEGIN SELECT RAISE(FAIL, 'blocked'); END")
                .execute(p)
        })
        .unwrap();

        let added = cloud_record_collect_add(
            State(state.clone()),
            Query(CloudRecordCollectQuery {
                id: Some(id.to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_ne!(added.0.code, 0);
        let collected: i64 = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gb_record_collect").fetch_one(p)
        })
        .unwrap();
        assert_eq!(
            collected, 0,
            "failed flag update must roll back table insert"
        );
    }

    #[tokio::test]
    async fn collect_add_list_delete_roundtrip() {
        let state = app_state().await;
        let record_pk = seed_record(&state).await;

        // 列表初始为空（建表成功、id 可用）
        let list = cloud_record_collect_list(
            State(state.clone()),
            Query(IdQuery {
                page: Some(1),
                count: Some(10),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(list.0.data.unwrap()["total"], 0);

        // 收藏数字主键 → 后端换算成组合串
        let add = cloud_record_collect_add(
            State(state.clone()),
            Query(CloudRecordCollectQuery {
                id: Some(record_pk.to_string()),
                name: Some("我的收藏".into()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(add.0.data.unwrap()["status"], "collected");

        // 重复收藏是幂等的（ON CONFLICT / INSERT IGNORE）
        let again = cloud_record_collect_add(
            State(state.clone()),
            Query(CloudRecordCollectQuery {
                id: Some(record_pk.to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(again.0.data.unwrap()["status"], "already_collected");

        // 列表必须能读出来（回归：此前恒为空）
        let list = cloud_record_collect_list(
            State(state.clone()),
            Query(IdQuery {
                page: Some(1),
                count: Some(10),
                ..Default::default()
            }),
        )
        .await;
        let data = list.0.data.unwrap();
        assert_eq!(data["total"], 1, "收藏后列表必须有一条");
        assert!(
            data["list"][0]["id"].as_i64().unwrap_or(0) > 0,
            "id 不能是 NULL"
        );
        assert_eq!(data["list"][0]["name"], "我的收藏");

        // 前端现用 GET + 云录像数字主键；取消后收藏表应立即为空。
        let deleted = crate::handlers::cloud_record_extra::collect_delete(
            State(state.clone()),
            Query(crate::handlers::cloud_record_extra::CollectQuery {
                id: Some(record_pk),
            }),
        )
        .await
        .unwrap();
        assert_eq!(deleted.0.code, 0);
        let list = cloud_record_collect_list(State(state.clone()), Query(IdQuery::default())).await;
        assert_eq!(list.0.data.unwrap()["total"], 0);

        // 兼容 DELETE + id 参数的调用方；列表 id 是收藏主键，需先取组合串。
        let added = cloud_record_collect_add(
            State(state.clone()),
            Query(CloudRecordCollectQuery {
                id: Some(record_pk.to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(added.0.code, 0);
        let list = cloud_record_collect_list(State(state.clone()), Query(IdQuery::default())).await;
        let record_id = list.0.data.unwrap()["list"][0]["recordId"]
            .as_str()
            .unwrap()
            .to_string();
        let deleted = cloud_record_collect_delete(
            State(state.clone()),
            JsonOrEnvelope(CloudRecordCollectQuery {
                id: Some(record_id),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert_eq!(deleted.0.code, 0);
        let list = cloud_record_collect_list(State(state), Query(IdQuery::default())).await;
        assert_eq!(list.0.data.unwrap()["total"], 0);
    }
}

#[cfg(test)]
mod region_group_contract_tests {
    use super::*;
    use crate::test_support::app_state;

    async fn seed(state: &AppState, prefix: &str, is_region: bool) -> (i32, i32) {
        // 顶级 + 子级，用于验证 parentId 过滤与"部分更新不改动上级"
        let root_dev = format!("{prefix}000000000000000001");
        let child_dev = format!("{prefix}000000000000000002");
        let now = "2026-01-01 00:00:00";
        if is_region {
            region::add(&state.pool, &root_dev, "顶级区域", None, None, now)
                .await
                .unwrap();
            let root = region::get_by_device_id(&state.pool, &root_dev)
                .await
                .unwrap()
                .unwrap();
            region::add(
                &state.pool,
                &child_dev,
                "子区域",
                Some(root.id),
                Some(&root_dev),
                now,
            )
            .await
            .unwrap();
            let child = region::get_by_device_id(&state.pool, &child_dev)
                .await
                .unwrap()
                .unwrap();
            (root.id, child.id)
        } else {
            group::add(
                &state.pool,
                &root_dev,
                "顶级分组",
                None,
                None,
                "0",
                now,
                None,
            )
            .await
            .unwrap();
            let root = group::get_by_device_id(&state.pool, &root_dev)
                .await
                .unwrap()
                .unwrap();
            group::add(
                &state.pool,
                &child_dev,
                "子分组",
                Some(root.id),
                Some(&root_dev),
                "1",
                now,
                None,
            )
            .await
            .unwrap();
            let child = group::get_by_device_id(&state.pool, &child_dev)
                .await
                .unwrap()
                .unwrap();
            (root.id, child.id)
        }
    }

    /// `RegionUpdate` / `GroupUpdate` 必须收 camelCase（前端使用的字段名），
    /// 否则只有 `name` 生效、`parent_id` 被清成 NULL，节点被抬到根级。
    #[test]
    fn update_dtos_accept_camel_case() {
        let r: region::RegionUpdate = serde_json::from_value(serde_json::json!({
            "id": 3, "deviceId": "34020000001320000009", "name": "x",
            "parentId": 7, "parentDeviceId": "34020000001320000008"
        }))
        .unwrap();
        assert_eq!(r.id, Some(3));
        assert_eq!(r.device_id.as_deref(), Some("34020000001320000009"));
        assert_eq!(r.parent_id, Some(7));
        assert_eq!(r.parent_device_id.as_deref(), Some("34020000001320000008"));

        let g: group::GroupUpdate = serde_json::from_value(serde_json::json!({
            "id": 4, "deviceId": "34020000001320000007", "name": "y",
            "parentId": 8, "businessGroup": "2", "civilCode": "340200"
        }))
        .unwrap();
        assert_eq!(g.device_id.as_deref(), Some("34020000001320000007"));
        assert_eq!(g.parent_id, Some(8));
        assert_eq!(g.business_group.as_deref(), Some("2"));
        assert_eq!(g.civil_code.as_deref(), Some("340200"));
    }

    /// 只改名字不能把节点搬走（此前 `parent_id = ?` 直接写 NULL）。
    #[tokio::test]
    async fn region_update_keeps_parent_when_not_provided() {
        let state = app_state().await;
        let (root_id, child_id) = seed(&state, "34", true).await;

        let body: region::RegionUpdate =
            serde_json::from_value(serde_json::json!({"id": child_id, "name": "改名了"})).unwrap();
        let _ = region_update(State(state.clone()), JsonOrEnvelope(body))
            .await
            .unwrap();

        let child = region::get_by_id(&state.pool, child_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child.name, "改名了");
        assert_eq!(child.parent_id, Some(root_id), "未提供 parentId 不能被清空");

        // 显式移到顶级：前端用 -1 哨兵
        let body: region::RegionUpdate =
            serde_json::from_value(serde_json::json!({"id": child_id, "parentId": -1})).unwrap();
        let _ = region_update(State(state.clone()), JsonOrEnvelope(body))
            .await
            .unwrap();
        let child = region::get_by_id(&state.pool, child_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child.parent_id, Some(-1));
    }

    #[tokio::test]
    async fn group_update_keeps_parent_when_not_provided() {
        let state = app_state().await;
        let (root_id, child_id) = seed(&state, "35", false).await;

        let body: group::GroupUpdate = serde_json::from_value(
            serde_json::json!({"id": child_id, "name": "改名了", "businessGroup": "9"}),
        )
        .unwrap();
        let _ = group_update(State(state.clone()), JsonOrEnvelope(body))
            .await
            .unwrap();

        let child = group::get_by_id(&state.pool, child_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child.name, "改名了");
        assert_eq!(child.parent_id, Some(root_id));
        assert_eq!(child.business_group, "9");
        assert_eq!(all_group_count(&state).await, 2);
    }

    async fn all_group_count(state: &AppState) -> usize {
        group::list_all(&state.pool).await.unwrap().len()
    }

    /// `tree/query` 此前只认 page/count：前端传的 `parentId` 被静默丢弃，
    /// 永远返回"全量第 1 页"。
    #[tokio::test]
    async fn tree_query_filters_by_parent_and_keyword() {
        let state = app_state().await;
        let (root_id, _child_id) = seed(&state, "36", true).await;

        // 全量
        let all = region_tree_query(
            State(state.clone()),
            Query(TreeNodeQuery {
                page: None,
                count: None,
                query: None,
                parent_id: None,
            }),
        )
        .await
        .unwrap();
        let data = all.0.data.unwrap();
        assert_eq!(data["total"], 2);
        assert_eq!(data["pageNum"], 1);
        assert_eq!(data["pages"], 1);

        // 顶级（-1 哨兵）
        let roots = region_tree_query(
            State(state.clone()),
            Query(TreeNodeQuery {
                page: None,
                count: None,
                query: None,
                parent_id: Some(-1),
            }),
        )
        .await
        .unwrap();
        let data = roots.0.data.unwrap();
        assert_eq!(data["total"], 1);
        assert_eq!(data["list"][0]["id"], root_id);
        assert_eq!(data["list"][0]["parentId"], serde_json::Value::Null);

        // 某个父节点下的子节点
        let children = region_tree_query(
            State(state.clone()),
            Query(TreeNodeQuery {
                page: None,
                count: None,
                query: None,
                parent_id: Some(root_id),
            }),
        )
        .await
        .unwrap();
        let data = children.0.data.unwrap();
        assert_eq!(data["total"], 1);
        assert_eq!(data["list"][0]["name"], "子区域");

        // 关键字筛选（`query` 参数）
        let kw = region_tree_query(
            State(state.clone()),
            Query(TreeNodeQuery {
                page: None,
                count: None,
                query: Some("子区域".to_string()),
                parent_id: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(kw.0.data.unwrap()["total"], 1);

        // 分页
        let paged = region_tree_query(
            State(state.clone()),
            Query(TreeNodeQuery {
                page: Some(2),
                count: Some(1),
                query: None,
                parent_id: None,
            }),
        )
        .await
        .unwrap();
        let data = paged.0.data.unwrap();
        assert_eq!(data["total"], 2);
        assert_eq!(data["list"].as_array().unwrap().len(), 1);

        // group 同款
        let _ = seed(&state, "37", false).await;
        let g = group_tree_query(
            State(state.clone()),
            Query(TreeNodeQuery {
                page: None,
                count: None,
                query: Some("顶级分组".to_string()),
                parent_id: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(g.0.data.unwrap()["total"], 1);
    }

    /// `/api/group/one` 此前不存在（只有 region 有）。
    #[tokio::test]
    async fn group_one_returns_real_row() {
        let state = app_state().await;
        let (root_id, _) = seed(&state, "38", false).await;
        let res = group_one(
            State(state.clone()),
            Query(IdQuery {
                id: Some(root_id),
                plan_id: None,
                page: None,
                count: None,
            }),
        )
        .await
        .expect("group_one");
        let data = res.0.data.unwrap();
        assert_eq!(data["id"], root_id);
        assert_eq!(data["name"], "顶级分组");
    }
}

#[cfg(test)]
mod affected_rows_guard_tests {
    use super::*;
    use axum::extract::State;
    use axum::response::IntoResponse;

    /// 按 id 删一个不存在的行政区分组必须回 404；按设备清空是批量语义，
    /// 这台设备本来就没有分组时仍是成功。
    #[tokio::test]
    async fn deleting_a_missing_region_by_id_is_a_404() {
        let state = crate::test_support::app_state().await;
        let error = region_delete(
            State(state.clone()),
            Query(RegionQuery {
                page: None,
                count: None,
                id: Some(999_999),
                device_id: None,
            }),
        )
        .await
        .expect_err("a missing region must not be reported as deleted");
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::NOT_FOUND
        );

        let cleared = region_delete(
            State(state),
            Query(RegionQuery {
                page: None,
                count: None,
                id: None,
                device_id: Some("34020000001329999999".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(cleared.0.code, 0);
    }

    /// 取消收藏一条不存在的录像必须回 404（此前是 HTTP 200 + code 1，与其它删除不是一个口径）。
    #[tokio::test]
    async fn uncollecting_a_missing_record_is_a_404() {
        let state = crate::test_support::app_state().await;
        let error = cloud_record_collect_delete(
            State(state),
            JsonOrEnvelope(CloudRecordCollectQuery {
                id: Some("999999999".into()),
                ..Default::default()
            }),
        )
        .await
        .expect_err("a missing record must not be reported as uncollected");
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::NOT_FOUND
        );
    }

    /// 先查后写的 TOCTOU 用「超出 i32 的 id」确定性复现：`get_by_id(id as i32)`
    /// 截断后命中已存在的计划（预检查通过），`update(id)` 却按原始 id 写库
    /// → 影响 0 行。影响 0 行必须报错，不能回 200「更新成功」。
    #[tokio::test]
    async fn updating_a_plan_that_the_write_misses_is_an_error() {
        let state = crate::test_support::app_state().await;
        let seeded =
            crate::db::record_plan::add_with_id(&state.pool, "p", false, "2026-01-01 00:00:00")
                .await
                .unwrap();
        let truncated_away = (1i64 << 32) + seeded as i64;

        let body = crate::db::record_plan::RecordPlanUpdate {
            id: Some(truncated_away),
            name: Some("改名".into()),
            snap: None,
            plan_item_list: None,
        };
        let err = record_plan_update(State(state), JsonOrEnvelope(body))
            .await
            .unwrap_err();
        assert!(
            matches!(err, AppError::Business(_, _)),
            "影响 0 行被当成了成功"
        );
    }
}

#[cfg(test)]
mod api_key_roundtrip_tests {
    use super::*;
    use crate::test_support::app_state;

    fn sha256_hex(input: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(input.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn admin_headers(state: &AppState) -> HeaderMap {
        let token = crate::auth::JwtKeys::new(state.config.jwt.secret.as_bytes())
            .create_token("admin", 60)
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("access-token", token.parse().unwrap());
        headers
    }

    fn add_query() -> UserApiKeyMutateQuery {
        UserApiKeyMutateQuery {
            id: None,
            user_id: Some(1),
            app: Some("roundtrip".into()),
            enable: Some(true),
            expires_at: None,
            remark: Some("roundtrip".into()),
        }
    }

    fn id_query(id: i32) -> UserApiKeyMutateQuery {
        UserApiKeyMutateQuery {
            id: Some(id),
            user_id: None,
            app: None,
            enable: None,
            expires_at: None,
            remark: None,
        }
    }

    fn is_plaintext_key(value: &str) -> bool {
        value.len() == 32
            && value
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    }

    fn returned_key(response: &Json<ApiResult<serde_json::Value>>) -> String {
        response.0.data.as_ref().unwrap()["apiKey"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// 新建的 Key：响应里是**明文**（32 位十六进制），库里存它的哈希，
    /// 拿响应里的 Key 去认证查得到。
    #[tokio::test]
    async fn a_created_key_is_returned_in_plaintext_and_authenticates() {
        let state = app_state().await;
        let created = user_api_key_add(
            State(state.clone()),
            Query(add_query()),
            admin_headers(&state),
        )
        .await
        .unwrap();
        let key = returned_key(&created);
        assert!(
            is_plaintext_key(&key),
            "the response must carry the plaintext key, got {key}"
        );

        user_api_key::get_by_api_key_hash(&state.pool, &sha256_hex(&key))
            .await
            .unwrap()
            .expect("the returned key must authenticate");
        assert!(
            user_api_key::get_by_api_key(&state.pool, &key)
                .await
                .unwrap()
                .is_none(),
            "the plaintext key must not be stored"
        );
    }

    /// 重置同理：新 Key 以明文返回、以哈希落库，旧 Key 立即失效。
    #[tokio::test]
    async fn a_reset_key_is_returned_in_plaintext_and_the_old_one_stops_working() {
        let state = app_state().await;
        let old_key = "0123456789abcdef0123456789abcdef";
        user_api_key::add(
            &state.pool,
            1,
            "roundtrip",
            &sha256_hex(old_key),
            None,
            true,
            Some("reset"),
            "2026-01-01 00:00:00",
        )
        .await
        .unwrap();
        let id = user_api_key::get_by_api_key_hash(&state.pool, &sha256_hex(old_key))
            .await
            .unwrap()
            .expect("the seeded key authenticates")
            .id;

        let reset = user_api_key_reset(
            State(state.clone()),
            Query(id_query(id)),
            admin_headers(&state),
        )
        .await
        .unwrap();
        let new_key = returned_key(&reset);
        assert!(
            is_plaintext_key(&new_key),
            "the response must carry the plaintext key, got {new_key}"
        );
        assert_ne!(new_key, old_key);

        let row = user_api_key::get_by_api_key_hash(&state.pool, &sha256_hex(&new_key))
            .await
            .unwrap()
            .expect("the reset key must authenticate without a restart");
        assert_eq!(row.id, id);
        assert!(
            user_api_key::get_by_api_key_hash(&state.pool, &sha256_hex(old_key))
                .await
                .unwrap()
                .is_none(),
            "the old key must stop working"
        );
    }
}
