//! JT1078 部标设备 API /api/jt1078，对应前端 jtDevice.js
//! 包含终端管理、视频播放、录像回放、设备控制等功能

use axum::{
    extract::{Query, State},
    Json,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use sqlx::Row;

use crate::db::jt1078 as jt_db;
use crate::error::{AppError, ErrorCode};
use crate::extract::JsonOrEnvelope;
use crate::response::ApiResult;
use crate::AppState;

/// 兼容"字符串或数字"的字段（`terminalDbId` 既可能是主键数字、也可能是手机号；
/// 车牌颜色前端发数字、省域/市域发字符串）。
///
/// 实现统一放在 [`crate::serde_flex`]，避免每个模块各抄一份（含空值/布尔等边界）。
fn opt_string_flexible<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    crate::serde_flex::de_opt_string(de)
}

/// 去掉首尾空白；空串视作"未提供"（前端 `el-input` 未填写时就是 `""`）。
fn opt_trimmed(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|s| !s.is_empty())
}

/// 车牌颜色：前端可能是数字字符串（GB/T 808 的颜色码）或中文名。
fn parse_plate_color(raw: Option<&str>) -> Option<i32> {
    let v = raw?.trim();
    if v.is_empty() {
        return None;
    }
    if let Ok(n) = v.parse::<i32>() {
        return Some(n);
    }
    Some(match v {
        "蓝" | "蓝色" => 1,
        "黄" | "黄色" => 2,
        "黑" | "黑色" => 3,
        "白" | "白色" => 4,
        _ => 9,
    })
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TerminalListQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub query: Option<String>,
    pub online: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TerminalQuery {
    /// 终端标识（历史字段）；请求参数别名 `deviceId`。
    ///
    /// 这里**不能**再给 `phoneNumber` 做别名：`phone_number` 已经占了它，
    /// serde 的重复别名会让后声明的那个变成不可达分支 —— 结果是
    /// `?phoneNumber=` 落进 `device_id`，而 `phone_number` 恒为 None，
    /// `/api/jt1078/terminal/query` 直接返回 null（静默查不到）。
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    #[serde(alias = "terminalId")]
    pub terminal_id: Option<String>,
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    /// 数据库主键（前端终端列表传的就是 `row.id`）
    pub id: Option<i64>,
}

/// GET /api/jt1078/terminal/one?id=
///
/// 前端 `web/src/api/jtDevice.ts::getJtTerminalOne` 调用该路径，但后端此前
/// 未注册，请求会落到 SPA 兜底并拿到 index.html。
#[utoipa::path(
    get,
    path = "/api/jt1078/terminal/one",
    tag = "jt1078",
    operation_id = "terminal_one",
    summary = "查询单个 JT1078 终端详情",
    params(
        TerminalOneQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_one(
    State(state): State<AppState>,
    Query(q): Query<TerminalOneQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id =
        q.id.ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id 参数"))?;

    let Some(t) = jt_db::get_terminal_by_id(&state.pool, id).await? else {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("终端不存在: {}", id),
        ));
    };

    Ok(Json(ApiResult::success(serde_json::json!({
        "id": t.id,
        "phoneNumber": t.phone_number,
        "terminalId": t.terminal_id,
        "plateNo": t.plate_no,
        "plateColor": t.plate_color,
        "makerId": t.maker_id,
        "model": t.model,
        "status": t.status,
        "longitude": t.longitude,
        "latitude": t.latitude,
        "mediaServerId": t.media_server_id,
        "createTime": t.create_time,
        "updateTime": t.update_time,
    }))))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TerminalOneQuery {
    pub id: Option<i32>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelListQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub query: Option<String>,
    /// 终端手机号（`deviceId` / `phoneNumber` 两种别名都收）
    #[serde(alias = "deviceId", alias = "phoneNumber")]
    pub device_id: Option<String>,
    /// **前端实际传的参数**：终端的数据库主键（`gb_jt_terminal.id`）。
    ///
    /// 此前只认 `device_id`（手机号），而 JT 设备页传的是 `terminalDbId` ——
    /// 参数绑定不上就被当成"没传 device_id"直接返回空列表，
    /// 页面上"终端通道"永远是空的。
    /// 前端传 `terminalDbId`（主键）；但页面的筛选框允许填手机号，
    /// 那个值超出 i32 会让查询串反序列化直接 400。这里收成字符串，
    /// handler 内部再判断是主键还是手机号。
    #[serde(
        alias = "terminalDbId",
        default,
        deserialize_with = "opt_string_flexible"
    )]
    pub terminal_db_id: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct LiveQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub channel_id: Option<i32>,
    pub r#type: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PlaybackQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub channel_id: Option<i32>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub r#type: Option<String>,
    pub rate: Option<i32>,
    pub playback_type: Option<String>,
    pub playback_speed: Option<f64>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct RecordListQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    /// 前端发的是 camelCase：`channelId` / `startTime` / `endTime`。
    /// 此前没有 alias → 三个参数被**静默丢弃**，`channel=0`、时间范围为空，
    /// 于是 `0x8802` 多媒体检索**从未下发过**，接口只能走 ZLM/云录像兜底
    /// （第四十八轮实测：日志 `record list: phone=…, channel=0, -`）。
    #[serde(alias = "channelId")]
    pub channel_id: Option<i32>,
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct DownloadUrlQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub channel_id: Option<i32>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub alarm_sign: Option<String>,
    pub media_type: Option<String>,
    pub stream_type: Option<String>,
    pub storage_type: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ControlQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub channel_id: Option<i32>,
    pub command: Option<String>,
    pub playback_speed: Option<f64>,
    pub time: Option<i64>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PtzQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub channel_id: Option<i32>,
    pub command: Option<String>,
    pub speed: Option<i32>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct WiperQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub channel_id: Option<i32>,
    pub command: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct FillLightQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub channel_id: Option<i32>,
    pub command: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PositionQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct LinkDetectionQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct AttributeQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct DriverInfoQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct TextMsgBody {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TerminalCallbackQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub sign: Option<String>,
    pub dest_phone_number: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct DoorQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub open: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct MediaAttributeQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TalkQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub channel_id: Option<i32>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct TerminalAddBody {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub name: Option<String>,
    /// 终端号。前端（与 `web/src/api/jtDevice.ts::JtTerminal`）叫 `terminalId`，
    /// 历史命名也叫 `deviceId`/`vehicleNo` —— 三个名字都要认，
    /// 否则填了终端号会被静默丢弃（`terminal/add` 写进去的是 NULL）。
    #[serde(alias = "deviceId", alias = "terminalId", alias = "vehicleNo")]
    pub device_id: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub sim: Option<String>,
    pub vehicle_no: Option<String>,
    #[serde(alias = "plateNo")]
    pub plate_no: Option<String>,
    /// 前端车牌颜色是 **el-select 的数字**（0..4），提交上来的也是整数；
    /// 而历史实现把它声明成 `Option<String>`，于是 `plateColor: 0` 直接 422
    /// `invalid type: integer 0, expected a string` —— 前端"新增终端"必然失败。
    /// 这里两种都收（`opt_string_flexible`）。
    #[serde(
        alias = "plateColor",
        deserialize_with = "opt_string_flexible",
        default
    )]
    pub plate_color: Option<String>,
    #[serde(alias = "makerId")]
    pub maker_id: Option<String>,
    /// 省域/市域编码前端是 **文本输入框**（`el-input`，值形如 `"340200"`），
    /// 早期声明成 `Option<i32>` 会 422。两种都收。
    #[serde(
        alias = "provinceId",
        deserialize_with = "opt_string_flexible",
        default
    )]
    pub province_id: Option<String>,
    #[serde(alias = "cityId", deserialize_with = "opt_string_flexible", default)]
    pub city_id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct TerminalUpdateBody {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub name: Option<String>,
    /// 终端号。前端（与 `web/src/api/jtDevice.ts::JtTerminal`）叫 `terminalId`，
    /// 历史命名也叫 `deviceId`/`vehicleNo` —— 三个名字都要认，
    /// 否则填了终端号会被静默丢弃（`terminal/add` 写进去的是 NULL）。
    #[serde(alias = "deviceId", alias = "terminalId", alias = "vehicleNo")]
    pub device_id: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub sim: Option<String>,
    pub vehicle_no: Option<String>,
    #[serde(alias = "plateNo")]
    pub plate_no: Option<String>,
    #[serde(
        alias = "plateColor",
        deserialize_with = "opt_string_flexible",
        default
    )]
    pub plate_color: Option<String>,
    #[serde(alias = "makerId")]
    pub maker_id: Option<String>,
    #[serde(
        alias = "provinceId",
        deserialize_with = "opt_string_flexible",
        default
    )]
    pub province_id: Option<String>,
    #[serde(alias = "cityId", deserialize_with = "opt_string_flexible", default)]
    pub city_id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ChannelUpdateBody {
    pub id: Option<i64>,
    /// 前端字段是 `channelName`，历史字段是 `name`
    #[serde(alias = "channelName")]
    pub name: Option<String>,
    #[serde(alias = "channelId")]
    pub channel_id: Option<i32>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ChannelAddBody {
    /// 终端手机号：前端传 `phoneNumber`，历史字段是 `device_id`/`deviceId`
    #[serde(alias = "phoneNumber", alias = "deviceId")]
    pub device_id: Option<String>,
    /// 前端字段是 `channelName`，历史字段是 `name`
    #[serde(alias = "channelName")]
    pub name: Option<String>,
    #[serde(alias = "channelId")]
    pub channel_id: Option<i32>,
    pub stream_type: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ConfigBody {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub apn: Option<String>,
    pub ip: Option<String>,
    pub port: Option<i32>,
    pub user: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ResetBody {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ConnectionBody {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub ip: Option<String>,
    pub port: Option<i32>,
}

fn build_success(msg: &str) -> serde_json::Value {
    serde_json::json!({ "code": 0, "msg": msg })
}

fn build_error(msg: &str) -> serde_json::Value {
    serde_json::json!({ "code": 1, "msg": msg })
}

/// Helper to get JT1078 manager from state, returning an error JSON if unavailable.
pub(crate) async fn get_jt_manager(
    state: &AppState,
) -> Result<Arc<crate::jt1078::manager::Jt1078Manager>, Json<serde_json::Value>> {
    let guard = state.jt1078_manager.read().await;
    guard
        .clone()
        .ok_or_else(|| Json(build_error("JT1078服务未启动")))
}

// ========== 终端管理 ==========
/// GET /api/jt1078/terminal/list
#[utoipa::path(
    get,
    path = "/api/jt1078/terminal/list",
    tag = "jt1078",
    operation_id = "terminal_list",
    summary = "分页查询 JT1078 终端列表",
    params(
        TerminalListQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_list(
    State(state): State<AppState>,
    Query(q): Query<TerminalListQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(15).min(100);
    let online = match q.online.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };

    let list =
        jt_db::list_terminals_paged(&state.pool, page, count, q.query.as_deref(), online).await?;
    let total = jt_db::count_terminals(&state.pool, q.query.as_deref(), online).await?;

    let rows: Vec<serde_json::Value> = list
        .iter()
        .map(|t| {
            serde_json::json!({
                "id": t.id,
                "phoneNumber": t.phone_number,
                "terminalId": t.terminal_id,
                "plateNo": t.plate_no,
                "plateColor": t.plate_color,
                "makerId": t.maker_id,
                // 省域/市域编码（编辑框里有这两个字段，不返回就等于每次打开都是空的）
                "provinceId": t.province_id,
                "provinceText": t.province_text,
                "cityId": t.city_id,
                "cityText": t.city_text,
                "model": t.model,
                "status": t.status,
                "longitude": t.longitude,
                "latitude": t.latitude,
                "mediaServerId": t.media_server_id,
                "createTime": t.create_time,
                "updateTime": t.update_time,
            })
        })
        .collect();

    Ok(Json(ApiResult::success(serde_json::json!({
        "list": rows,
        "total": total,
    }))))
}

/// GET /api/jt1078/terminal/query
///
/// 查询键依次尝试：`phoneNumber` → `deviceId`（可能是手机号、终端号或主键 id）
/// → `terminalId` → 主键 `id`。此前只读 `phoneNumber`，而旧前端
/// （`web-legacy-vue2/src/api/jtDevice.js::queryDeviceById`）发的是
/// `deviceId` —— 请求能通、永远返回 `null`，"按 ID 查终端"实际不可用。
#[utoipa::path(
    get,
    path = "/api/jt1078/terminal/query",
    tag = "jt1078",
    operation_id = "terminal_query",
    summary = "按手机号/终端号/主键查询终端",
    params(
        TerminalQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_query(
    State(state): State<AppState>,
    Query(q): Query<TerminalQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    // 兼容：`deviceId` 先当手机号，再当终端号，最后当主键。`terminalId` 同理。
    let key = q
        .phone_number
        .clone()
        .or_else(|| q.device_id.clone())
        .or_else(|| q.terminal_id.clone())
        .unwrap_or_default();
    if key.is_empty() && q.id.is_none() {
        return Ok(Json(ApiResult::success(serde_json::Value::Null)));
    }

    let mut terminal = None;
    if !key.is_empty() {
        terminal = jt_db::get_terminal_by_phone(&state.pool, &key).await?;
        if terminal.is_none() {
            terminal = jt_db::get_terminal_by_terminal_id(&state.pool, &key).await?;
        }
        if terminal.is_none() {
            if let Ok(as_id) = key.parse::<i32>() {
                terminal = jt_db::get_terminal_by_id(&state.pool, as_id).await?;
            }
        }
    }
    if terminal.is_none() {
        if let Some(id) = q.id {
            terminal = jt_db::get_terminal_by_id(&state.pool, id as i32).await?;
        }
    }

    let out = terminal.map(|t| {
        serde_json::json!({
            "id": t.id,
            "phoneNumber": t.phone_number,
            "terminalId": t.terminal_id,
            "plateNo": t.plate_no,
            "plateColor": t.plate_color,
            "makerId": t.maker_id,
            // 与 /terminal/list 的行结构保持一致：编辑框依赖这四个字段
            "provinceId": t.province_id,
            "provinceText": t.province_text,
            "cityId": t.city_id,
            "cityText": t.city_text,
            "model": t.model,
            "status": t.status,
            "longitude": t.longitude,
            "latitude": t.latitude,
            "mediaServerId": t.media_server_id,
            "createTime": t.create_time,
            "updateTime": t.update_time,
        })
    });

    Ok(Json(ApiResult::success(
        out.unwrap_or(serde_json::Value::Null),
    )))
}

/// POST /api/jt1078/terminal/add
/// 内部工具 — 按 feature 分发不同 SQL；sqlite 路径下部分参数仅在 cfg(postgres/mysql) 中使用
#[allow(unused_variables)]
#[utoipa::path(
    post,
    path = "/api/jt1078/terminal/add",
    tag = "jt1078",
    operation_id = "terminal_add",
    summary = "新增 JT1078 终端",
    request_body = TerminalAddBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<TerminalAddBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    // 规范化号码：管理员可能带前导 0 手填（"013912345678"），而设备注册
    // 上报的号码解出来不带前导 0（"13912345678"）—— 不统一就是同一个终端
    // 两行、且管理员按自己填的号码查不到。详见 `jt1078::command::canonical_phone`。
    let phone_raw = body.phone_number.as_deref().unwrap_or("").trim();
    let phone = crate::jt1078::command::canonical_phone(phone_raw);
    let phone = phone.as_str();
    if phone.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 phoneNumber"));
    }
    // 3D：先查存在性 —— 同号两行会让在线统计与按号码的查询都不确定。
    if let Some(existing) = jt_db::get_terminal_by_phone(&state.pool, phone).await? {
        let _ = existing;
        return Err(AppError::business(
            ErrorCode::Error400,
            "该手机号的终端已存在，请用终端更新接口",
        ));
    }
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // 前端编辑框的字段（车牌/车牌颜色/厂商/省域/市域）此前后端 DTO 里没有，
    // 填了静默丢弃；现在如实落库。`device_id` 作为 regist 的 terminal_id 保留。
    // 库里 province_id/city_id 是 TEXT 列：前端 `el-input` 给的本来就是字符串，
    // 空串按"未填写"处理（否则会把 '' 写进库、前端显示成空白行）。
    let province_id = opt_trimmed(body.province_id.as_deref());
    let city_id = opt_trimmed(body.city_id.as_deref());
    let fields = jt_db::JtTerminalWrite {
        terminal_id: body.device_id.as_deref().or(body.vehicle_no.as_deref()),
        plate_no: body.plate_no.as_deref().or(body.vehicle_no.as_deref()),
        plate_color: parse_plate_color(body.plate_color.as_deref()),
        maker_id: body.maker_id.as_deref().or(body.manufacturer.as_deref()),
        model: body.model.as_deref(),
        media_server_id: None,
        province_id,
        city_id,
    };
    jt_db::insert_terminal(&state.pool, phone, &fields, &now).await?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/jt1078/terminal/update
/// 内部工具 — 按 feature 分发不同 SQL；sqlite 路径下部分参数仅在 cfg(postgres/mysql) 中使用
#[allow(unused_variables)]
#[utoipa::path(
    post,
    path = "/api/jt1078/terminal/update",
    tag = "jt1078",
    operation_id = "terminal_update",
    summary = "更新 JT1078 终端",
    request_body = TerminalUpdateBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<TerminalUpdateBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    // 规范化号码：管理员可能带前导 0 手填（"013912345678"），而设备注册
    // 上报的号码解出来不带前导 0（"13912345678"）—— 不统一就是同一个终端
    // 两行、且管理员按自己填的号码查不到。详见 `jt1078::command::canonical_phone`。
    let phone_raw = body.phone_number.as_deref().unwrap_or("").trim();
    let phone = crate::jt1078::command::canonical_phone(phone_raw);
    let phone = phone.as_str();
    if phone.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 phoneNumber"));
    }
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let province_id = opt_trimmed(body.province_id.as_deref());
    let city_id = opt_trimmed(body.city_id.as_deref());
    let fields = jt_db::JtTerminalWrite {
        terminal_id: body.device_id.as_deref().or(body.vehicle_no.as_deref()),
        plate_no: body.plate_no.as_deref().or(body.vehicle_no.as_deref()),
        plate_color: parse_plate_color(body.plate_color.as_deref()),
        maker_id: body.maker_id.as_deref().or(body.manufacturer.as_deref()),
        model: body.model.as_deref(),
        media_server_id: None,
        province_id,
        city_id,
    };
    let affected = jt_db::update_terminal(&state.pool, phone, &fields, &now).await?;
    if affected == 0 {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("终端不存在: {phone}"),
        ));
    }
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// DELETE /api/jt1078/terminal/delete
/// 内部工具 — 按 feature 分发不同 SQL；sqlite 路径下部分参数仅在 cfg(postgres/mysql) 中使用
#[allow(unused_variables)]
#[utoipa::path(
    delete,
    path = "/api/jt1078/terminal/delete",
    tag = "jt1078",
    operation_id = "terminal_delete",
    summary = "删除 JT1078 终端",
    params(
        TerminalQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_delete(
    State(state): State<AppState>,
    Query(q): Query<TerminalQuery>,
) -> Result<Json<ApiResult<()>>, AppError> {
    // 前端（JT 设备页）传的是**数据库主键** `id`；接口契约是手机号。
    // 早期只认 phoneNumber → 前端既发 GET（405）又发错参数名，删除必然失败。
    let phone = q
        .phone_number
        .clone()
        .or(q.device_id.clone())
        .unwrap_or_default();
    let phone = phone.trim().to_string();
    if phone.is_empty() {
        if let Some(id) = q.id {
            // 先清掉该终端的通道，否则 `gb_jt_channel` 会留下指向已删终端的孤儿行，
            // 「终端通道」页按 terminal_db_id 仍能查到它们（第四十九轮实测）。
            // `db::jt1078::delete_channels_by_terminal` 此前零调用，就是为此准备的。
            jt_db::delete_channels_by_terminal(&state.pool, id as i32).await?;
            let affected = jt_db::delete_terminal_by_id(&state.pool, id).await?;
            if affected == 0 {
                return Err(AppError::business(
                    ErrorCode::Error404,
                    format!("终端不存在: id={id}"),
                ));
            }
            return Ok(Json(ApiResult::<()>::success_empty()));
        }
        return Err(AppError::business(
            ErrorCode::Error400,
            "缺少 phoneNumber 或 id",
        ));
    }
    // 同上：按手机号删除时也要清通道（先查主键，再按主键清）。
    if let Ok(Some(t)) = jt_db::get_terminal_by_phone(&state.pool, &phone).await {
        jt_db::delete_channels_by_terminal(&state.pool, t.id).await?;
    }
    let affected = jt_db::delete_terminal_by_phone(&state.pool, &phone).await?;
    if affected == 0 {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("终端不存在: {phone}"),
        ));
    }
    Ok(Json(ApiResult::<()>::success_empty()))
}

// ========== 通道管理 ==========
/// GET /api/jt1078/terminal/channel/list
/// 内部工具 — 按 feature 分发不同 SQL；sqlite 路径下部分参数仅在 cfg(postgres/mysql) 中使用
#[allow(unused_variables)]
#[utoipa::path(
    get,
    path = "/api/jt1078/terminal/channel/list",
    tag = "jt1078",
    operation_id = "channel_list",
    summary = "查询终端的通道列表",
    params(
        ChannelListQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_list(
    State(state): State<AppState>,
    Query(q): Query<ChannelListQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let device_id = q.device_id.clone().unwrap_or_default();
    let raw_terminal_ref = q.terminal_db_id.clone().unwrap_or_default();
    let raw_terminal_ref = raw_terminal_ref.trim();

    // 终端定位：`terminalDbId` 既可能是主键、也可能是手机号（筛选框允许填手机号）
    let terminal = if let Ok(id) = raw_terminal_ref.parse::<i64>() {
        match jt_db::get_terminal_by_id(&state.pool, id as i32).await? {
            Some(t) => Some(t),
            // 主键查不到时，把纯数字当手机号再试一次
            None => jt_db::get_terminal_by_phone(&state.pool, raw_terminal_ref).await?,
        }
    } else if !raw_terminal_ref.is_empty() {
        jt_db::get_terminal_by_phone(&state.pool, raw_terminal_ref).await?
    } else if !device_id.is_empty() {
        jt_db::get_terminal_by_phone(&state.pool, &device_id).await?
    } else {
        None
    };
    if terminal.is_none() && device_id.is_empty() && raw_terminal_ref.is_empty() {
        return Ok(Json(ApiResult::success(
            serde_json::json!({ "list": [], "total": 0 }),
        )));
    }
    if terminal.is_none() {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!(
                "终端不存在: {}",
                if raw_terminal_ref.is_empty() {
                    &device_id
                } else {
                    raw_terminal_ref
                }
            ),
        ));
    }
    let terminal_id = terminal.as_ref().map(|t| t.id).unwrap_or_default();
    let terminal_phone = terminal
        .as_ref()
        .map(|t| t.phone_number.clone())
        .unwrap_or_default();
    let channels = if terminal.is_some() {
        jt_db::list_channels_by_terminal(&state.pool, terminal_id).await?
    } else {
        vec![]
    };
    let total = channels.len() as u64;

    let online = terminal.as_ref().and_then(|t| t.status).unwrap_or(false);
    let rows: Vec<serde_json::Value> = channels
        .iter()
        .map(|c| {
            serde_json::json!({
                "id": c.id,
                "channelId": c.channel_id,
                // 后端的字段名是 `name`；前端历史代码读 `channelName`，两个都给
                "name": c.name,
                "channelName": c.name,
                // 终端归属与在线状态：此前两个键都没有 → 表格整列空白
                "phoneNumber": terminal_phone,
                "status": online,
                "hasAudio": c.has_audio,
                "createTime": c.create_time,
                "updateTime": c.update_time,
            })
        })
        .collect();

    Ok(Json(ApiResult::success(serde_json::json!({
        "list": rows,
        "total": total,
    }))))
}

/// POST /api/jt1078/terminal/channel/update
#[utoipa::path(
    post,
    path = "/api/jt1078/terminal/channel/update",
    tag = "jt1078",
    operation_id = "channel_update",
    summary = "更新终端通道",
    request_body = ChannelUpdateBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelUpdateBody>,
) -> Json<serde_json::Value> {
    let id = body.id.unwrap_or(0);
    tracing::info!("JT1078 channel update: id={}", id);

    if id <= 0 {
        return Json(build_error("缺少通道 id"));
    }

    // 修正：此前 `let _ = update_channel(...)` 吞掉错误并无条件返回"更新成功"，
    // 即使 id 不存在、数据库报错，调用方也以为已保存。
    match jt_db::update_channel(&state.pool, id, body.name.as_deref(), body.channel_id).await {
        Ok(0) => Json(build_error(&format!("通道不存在: {}", id))),
        Ok(_) => Json(build_success("通道更新成功")),
        Err(e) => {
            tracing::error!("JT1078 channel update error id={}: {}", id, e);
            Json(build_error("通道更新失败"))
        }
    }
}

/// POST /api/jt1078/terminal/channel/add
#[utoipa::path(
    post,
    path = "/api/jt1078/terminal/channel/add",
    tag = "jt1078",
    operation_id = "channel_add",
    summary = "新增终端通道",
    request_body = ChannelAddBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelAddBody>,
) -> Json<serde_json::Value> {
    let device_id = body.device_id.clone().unwrap_or_default();
    let channel_id = body.channel_id.unwrap_or(0);

    tracing::info!(
        "JT1078 channel add: device={}, channel={}",
        device_id,
        channel_id
    );

    // Ensure terminal exists, then insert channel
    if let Ok(Some(_term)) = jt_db::get_terminal_by_phone(&state.pool, &device_id).await {
        if let Err(e) =
            jt_db::insert_channel(&state.pool, &device_id, channel_id, body.name.as_deref()).await
        {
            tracing::error!("JT1078 channel insert error: {}", e);
            return Json(build_error("通道添加失败"));
        }
    } else {
        return Json(build_error("终端不存在"));
    }

    Json(build_success("通道添加成功"))
}

// ========== 实时视频 ==========
/// GET /api/jt1078/live/start
#[utoipa::path(
    get,
    path = "/api/jt1078/live/start",
    tag = "jt1078",
    operation_id = "live_start",
    summary = "开始实时视频",
    params(
        LiveQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn live_start(
    State(state): State<AppState>,
    Query(q): Query<LiveQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(1);
    let stream_type_str = q.r#type.clone().unwrap_or_else(|| "main".to_string());

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let stream_type: u8 = match stream_type_str.as_str() {
        "sub" => 1,
        _ => 0,
    };
    tracing::info!(
        "JT1078 live start: phone={}, channel={}, type={}",
        phone,
        channel_id,
        stream_type
    );

    let zlm = match state.zlm_client.as_ref() {
        Some(z) => z,
        None => return Json(build_error("ZLM 未配置")),
    };

    // 1) Open ZLM RTP server (allocates a port for terminal to push to)
    let stream_id = format!("jt1078_{}_{}", phone, channel_id);
    let rtp_info = match zlm
        .open_rtp_server(&crate::zlm::OpenRtpServerRequest {
            secret: zlm.secret.clone(),
            stream_id: stream_id.clone(),
            port: None,
            use_tcp: Some(false),
            rtp_type: Some(0),
            recv_port: None,
        })
        .await
    {
        Ok(i) => i,
        Err(e) => return Json(build_error(&format!("ZLM RTP 失败: {}", e))),
    };

    // 2) Send 0x9101 to terminal + wait for 0x0001 ack (10s timeout)
    let mgr_guard = state.jt1078_manager.read().await;
    let mgr = match mgr_guard.as_ref() {
        Some(m) => m,
        None => {
            let _ = zlm.close_rtp_server(&stream_id).await;
            return Json(build_error("JT1078 manager 未初始化"));
        }
    };
    let result = match mgr
        .send_live_video_and_wait(&phone, channel_id as u8, stream_type, false, 10)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let _ = zlm.close_rtp_server(&stream_id).await;
            return Json(build_error(&format!("实时视频命令失败: {}", e)));
        }
    };
    if result != 0 {
        let _ = zlm.close_rtp_server(&stream_id).await;
        return Json(build_error(&format!("终端拒绝实时视频 result={}", result)));
    }

    // 3) Wait for ZLM on_stream_changed hook to resolve (10s timeout)
    match mgr.wait_for_zlm_media(&phone, channel_id as u8, 10).await {
        Ok(sess) => {
            // Build real URLs from ZLM host/port + resolved stream_id
            let zlm_stream_id = sess
                .zlm_stream_id
                .clone()
                .unwrap_or_else(|| stream_id.clone());
            let host = zlm.ip.clone();
            Json(serde_json::json!({
                "code": 0,
                "msg": "success",
                "data": {
                    "phoneNumber": phone,
                    "channelId": channel_id,
                    "streamType": stream_type,
                    "rtmpUrl": format!("rtmp://{}/live/{}", host, zlm_stream_id),
                    "rtspUrl": format!("rtsp://{}/{}", host, zlm_stream_id),
                    "wsUrl": format!("ws://{}/live/{}", host, zlm_stream_id),
                    "stream_id": zlm_stream_id,
                    "port": rtp_info.port,
                    "session_state": "active",
                }
            }))
        }
        Err(e) => {
            // 清理 ZLM RTP server
            let _ = zlm.close_rtp_server(&stream_id).await;
            Json(build_error(&format!("ZLM 媒体等待失败: {}", e)))
        }
    }
}

/// GET /api/jt1078/live/stop
#[utoipa::path(
    get,
    path = "/api/jt1078/live/stop",
    tag = "jt1078",
    operation_id = "live_stop",
    summary = "停止实时视频",
    params(
        LiveQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn live_stop(
    State(state): State<AppState>,
    Query(q): Query<LiveQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(1) as u8;

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    tracing::info!("JT1078 live stop: phone={}, channel={}", phone, channel_id);
    let mgr_guard = state.jt1078_manager.read().await;
    if let Some(mgr) = mgr_guard.as_ref() {
        // Stop the media session first
        mgr.media_session_manager().stop(&phone, channel_id);
        // Send 0x9102 close + wait for 0x0001 ack
        match mgr
            .send_live_video_control_and_wait(&phone, channel_id, 0, true, 5)
            .await
        {
            Ok(0) => {
                // Close ZLM RTP server
                if let Some(ref zlm) = state.zlm_client {
                    let stream_id = format!("jt1078_{}_{}", phone, channel_id);
                    let _ = zlm.close_rtp_server(&stream_id).await;
                }
                return Json(build_success("停止播放已应答"));
            }
            Ok(result) => return Json(build_error(&format!("终端拒绝停止 result={}", result))),
            Err(e) => return Json(build_error(&format!("停止错误: {}", e))),
        }
    }
    Json(build_error("JT1078 manager 未初始化"))
}

// ========== 录像回放 ==========
/// GET /api/jt1078/playback/start
#[utoipa::path(
    get,
    path = "/api/jt1078/playback/start",
    tag = "jt1078",
    operation_id = "jt1078_playback_start",
    summary = "开始录像回放",
    params(
        PlaybackQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_start(
    State(state): State<AppState>,
    Query(q): Query<PlaybackQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(1);
    let start_time = q.start_time.clone().unwrap_or_default();
    let end_time = q.end_time.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }
    if start_time.is_empty() || end_time.is_empty() {
        return Json(build_error("缺少 startTime / endTime"));
    }

    tracing::info!(
        "JT1078 playback start: phone={}, channel={}, {}-{}",
        phone,
        channel_id,
        start_time,
        end_time
    );

    let zlm = match state.zlm_client.as_ref() {
        Some(z) => z,
        None => return Json(build_error("ZLM 未配置")),
    };

    // 1) Open ZLM RTP server for playback
    let stream_id = format!("playback_{}_{}", phone, channel_id);
    let rtp_info = match zlm
        .open_rtp_server(&crate::zlm::OpenRtpServerRequest {
            secret: zlm.secret.clone(),
            stream_id: stream_id.clone(),
            port: None,
            use_tcp: Some(false),
            rtp_type: Some(0),
            recv_port: None,
        })
        .await
    {
        Ok(i) => i,
        Err(e) => return Json(build_error(&format!("ZLM RTP 失败: {}", e))),
    };

    // 2) Send 0x9201 to terminal + wait for 0x0001 ack
    let mgr_guard = state.jt1078_manager.read().await;
    let mgr = match mgr_guard.as_ref() {
        Some(m) => m,
        None => {
            let _ = zlm.close_rtp_server(&stream_id).await;
            return Json(build_error("JT1078 manager 未初始化"));
        }
    };
    let result = match mgr
        .send_playback_and_wait(
            &phone,
            channel_id as u8,
            0,
            0,
            0,
            &start_time,
            &end_time,
            10,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let _ = zlm.close_rtp_server(&stream_id).await;
            return Json(build_error(&format!("回放命令失败: {}", e)));
        }
    };
    if result != 0 {
        let _ = zlm.close_rtp_server(&stream_id).await;
        return Json(build_error(&format!("终端拒绝回放 result={}", result)));
    }

    // 3) Create playback session + wait for ZLM media
    mgr.media_session_manager()
        .create_playback(&phone, channel_id as u8);
    match mgr.wait_for_zlm_media(&phone, channel_id as u8, 10).await {
        Ok(sess) => Json(serde_json::json!({
            "code": 0,
            "msg": "success",
            "data": {
                "streamId": sess.zlm_stream_id.clone().unwrap_or_else(|| stream_id.clone()),
                "playUrl": format!("rtmp://{}/live/{}", zlm.ip, sess.zlm_stream_id.clone().unwrap_or_else(|| stream_id.clone())),
                "rtpPort": rtp_info.port,
                "sessionState": "active",
            }
        })),
        Err(e) => {
            let _ = zlm.close_rtp_server(&stream_id).await;
            Json(build_error(&format!("回放媒体等待失败: {}", e)))
        }
    }
}

/// GET /api/jt1078/playback/stop
#[utoipa::path(
    get,
    path = "/api/jt1078/playback/stop",
    tag = "jt1078",
    operation_id = "jt1078_playback_stop",
    summary = "停止录像回放",
    params(
        ControlQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_stop(
    State(state): State<AppState>,
    Query(q): Query<ControlQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(0) as u8;

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    tracing::info!(
        "JT1078 playback stop: phone={}, channel={}",
        phone,
        channel_id
    );
    let mgr_guard = state.jt1078_manager.read().await;
    if let Some(mgr) = mgr_guard.as_ref() {
        mgr.media_session_manager().stop(&phone, channel_id);
        // Send 0x9202 close (control=4) + wait for 0x0001
        match mgr
            .send_playback_control_and_wait(&phone, channel_id, 4, 0, "2000-01-01T00:00:00", 5)
            .await
        {
            Ok(0) => {
                if let Some(ref zlm) = state.zlm_client {
                    let stream_id = format!("playback_{}_{}", phone, channel_id);
                    let _ = zlm.close_rtp_server(&stream_id).await;
                }
                return Json(build_success("停止回放已应答"));
            }
            Ok(result) => return Json(build_error(&format!("终端拒绝停止 result={}", result))),
            Err(e) => return Json(build_error(&format!("停止回放错误: {}", e))),
        }
    }
    Json(build_error("JT1078 manager 未初始化"))
}

/// GET /api/jt1078/playback/control
#[utoipa::path(
    get,
    path = "/api/jt1078/playback/control",
    tag = "jt1078",
    operation_id = "playback_control",
    summary = "录像回放控制（暂停/继续/快进/拖动）",
    params(
        ControlQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_control(
    State(state): State<AppState>,
    Query(q): Query<ControlQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(0) as u8;
    let command = q.command.clone().unwrap_or_default();
    let speed = q.playback_speed.unwrap_or(1.0) as u8;
    let seek_time = q.time.map(|t| t.to_string()).unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    // Map frontend command to JT1078 playback control codes
    let (control, seek) = match command.to_lowercase().as_str() {
        "pause" => (1u8, false),
        "resume" | "play" => (2u8, false),
        "fastforward" | "fast_forward" => (3u8, false),
        "fastrewind" | "fast_rewind" => (4u8, false),
        "seek" | "drag" => (5u8, true),
        "stop" => (0u8, false),
        _ => (2u8, false),
    };

    let result = if seek && !seek_time.is_empty() {
        mgr.send_playback_control_and_wait(&phone, channel_id, control, speed, &seek_time, 5)
            .await
    } else {
        mgr.send_playback_control_and_wait(
            &phone,
            channel_id,
            control,
            speed,
            "2000-01-01T00:00:00",
            5,
        )
        .await
    };

    match result {
        Ok(0) => {
            // Update session state for pause/resume/speed
            match control {
                1 => mgr.media_session_manager().pause(&phone, channel_id),
                2 => mgr.media_session_manager().resume(&phone, channel_id),
                _ => {}
            }
            if control == 3 || control == 4 || (control == 5 && speed > 0) {
                mgr.media_session_manager()
                    .update_speed(&phone, channel_id, speed as f64);
            }
            Json(build_success("回放控制已应答"))
        }
        Ok(result) => Json(build_error(&format!("回放控制失败 result={}", result))),
        Err(e) => Json(build_error(&format!("回放控制错误: {}", e))),
    }
}

/// GET /api/jt1078/playback/downloadUrl
#[utoipa::path(
    get,
    path = "/api/jt1078/playback/downloadUrl",
    tag = "jt1078",
    operation_id = "playback_download_url",
    summary = "获取录像下载地址",
    params(
        DownloadUrlQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_download_url(
    State(state): State<AppState>,
    Query(q): Query<DownloadUrlQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(0);
    let start_time = q.start_time.clone().unwrap_or_default();
    let end_time = q.end_time.clone().unwrap_or_default();

    tracing::info!(
        "JT1078 playback download url: phone={}, channel={}, {}-{}",
        phone,
        channel_id,
        start_time,
        end_time
    );

    // 真给终端发 9201 回放请求，让设备把录像流推到 ZLM
    if !start_time.is_empty() && !end_time.is_empty() {
        if let Some(mgr) = state.jt1078_manager.read().await.as_ref() {
            if let Err(e) = mgr
                .send_playback(&phone, channel_id as u8, 0, 0, 0, &start_time, &end_time)
                .await
            {
                tracing::warn!("JT1078 send_playback(9201) for download failed: {}", e);
            }
        }
    }

    // Try to find existing record in cloud_record DB
    let stream_id = if channel_id > 0 {
        format!("{}_{}", phone, channel_id)
    } else {
        phone.clone()
    };

    if let Some(ref zlm) = state.zlm_client {
        // Check ZLM for existing MP4 records
        if let Ok(files) = zlm
            .get_mp4_record_file("record", &stream_id, None, None, None)
            .await
        {
            if let Some(record) = files.first() {
                let download_url =
                    format!("http://{}:{}/record/{}", zlm.ip, zlm.http_port, record.name);
                return Json(serde_json::json!({
                    "code": 0,
                    "data": {
                        "url": download_url,
                        "fileName": record.name,
                        "filePath": record.path,
                        "fileSize": record.size,
                    }
                }));
            }
        }

        // If no existing file, start a download via ZLM
        let download_file = format!("{}_{}.mp4", phone, chrono::Utc::now().timestamp());
        let source_url = format!("rtsp://127.0.0.1/record/{}", stream_id);
        match zlm
            .create_download(&source_url, &download_file, Some("./downloads"))
            .await
        {
            Ok(path) => {
                let download_url = format!(
                    "http://{}:{}/download/{}",
                    zlm.ip, zlm.http_port, download_file
                );
                return Json(serde_json::json!({
                    "code": 0,
                    "data": {
                        "url": download_url,
                        "fileName": download_file,
                        "savePath": path,
                    }
                }));
            }
            Err(e) => {
                tracing::warn!("JT1078 download start failed: {}", e);
            }
        }
    }

    // Fallback
    Json(serde_json::json!({
        "code": 0,
        "data": {
            "url": format!("http://127.0.0.1:8080/download/{}.mp4", phone)
        }
    }))
}

// ========== 设备控制 ==========
/// GET /api/jt1078/ptz
#[utoipa::path(
    get,
    path = "/api/jt1078/ptz",
    tag = "jt1078",
    operation_id = "ptz",
    summary = "云台控制",
    params(
        PtzQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn ptz(
    State(state): State<AppState>,
    Query(q): Query<PtzQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(1) as u8;
    let command = q.command.clone().unwrap_or_default();
    let speed = q.speed.unwrap_or(1).min(255) as u8;

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr
        .send_ptz_and_wait(&phone, channel_id, &command, speed, 5)
        .await
    {
        Ok(0) => Json(build_success("云台控制命令已应答")),
        Ok(result) => Json(build_error(&format!("云台失败 result={}", result))),
        Err(e) => Json(build_error(&format!("云台错误: {}", e))),
    }
}

/// GET /api/jt1078/wiper
/// 内部工具 — 按 feature 分发不同 SQL；sqlite 路径下部分参数仅在 cfg(postgres/mysql) 中使用
#[allow(unused_variables)]
#[utoipa::path(
    get,
    path = "/api/jt1078/wiper",
    tag = "jt1078",
    operation_id = "wiper",
    summary = "雨刷控制",
    params(
        WiperQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn wiper(
    State(state): State<AppState>,
    Query(q): Query<WiperQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let command = q.command.clone().unwrap_or_default();
    let on = matches!(
        command.to_lowercase().as_str(),
        "on" | "open" | "start" | "1"
    );

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr
        .send_set_params_and_wait(&phone, &[(0x0033u32, &[if on { 1 } else { 0 }])], 5)
        .await
    {
        Ok(0) => Json(build_success("雨刷控制命令已应答")),
        Ok(result) => Json(build_error(&format!("雨刷失败 result={}", result))),
        Err(e) => Json(build_error(&format!("雨刷错误: {}", e))),
    }
}

/// GET /api/jt1078/fill-light
#[utoipa::path(
    get,
    path = "/api/jt1078/fill-light",
    tag = "jt1078",
    operation_id = "fill_light",
    summary = "补光灯控制",
    params(
        FillLightQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn fill_light(
    State(state): State<AppState>,
    Query(q): Query<FillLightQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let command = q.command.clone().unwrap_or_default();
    let on = matches!(
        command.to_lowercase().as_str(),
        "on" | "open" | "start" | "1"
    );

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr
        .send_set_params_and_wait(&phone, &[(0x0016u32, &[if on { 1 } else { 0 }])], 5)
        .await
    {
        Ok(0) => Json(build_success("补光灯控制命令已应答")),
        Ok(result) => Json(build_error(&format!("补光灯失败 result={}", result))),
        Err(e) => Json(build_error(&format!("补光灯错误: {}", e))),
    }
}

/// GET /api/jt1078/record/list
#[utoipa::path(
    get,
    path = "/api/jt1078/record/list",
    tag = "jt1078",
    operation_id = "record_list",
    summary = "查询录像列表（0x8802 多媒体检索）",
    params(
        RecordListQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_list(
    State(state): State<AppState>,
    Query(q): Query<RecordListQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(0) as i32;
    let start_time = q.start_time.clone().unwrap_or_default();
    let end_time = q.end_time.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    tracing::info!(
        "JT1078 record list: phone={}, channel={}, {}-{}",
        phone,
        channel_id,
        start_time,
        end_time
    );

    // Phase 6.4: 真发 0x8802 media search → 等 0x0001 应答 → 落库 → 返回
    if !start_time.is_empty() && !end_time.is_empty() {
        let mgr_guard = state.jt1078_manager.read().await;
        if let Some(mgr) = mgr_guard.as_ref() {
            if mgr.is_terminal_online(&phone).await {
                match mgr
                    .send_media_search_and_wait(
                        &phone,
                        channel_id as u8,
                        &start_time,
                        &end_time,
                        30,
                    )
                    .await
                {
                    Ok(_) => {
                        // 0x8802 的**通用应答**（0x0001）到达后，真正的检索结果
                        // （0x0802）是稍后单独上行的一条消息 —— 它会被解析并落库
                        // （`gb_jt_media_item`）。这里轮询几秒等它落库，避免
                        // "检索其实成功了但接口抢先查库拿到空列表"。
                        drop(mgr_guard);
                        let mut items = Vec::new();
                        for _ in 0..10 {
                            items = jt_db::list_media_items_by_terminal(
                                &state.pool,
                                &phone,
                                Some(&start_time),
                                Some(&end_time),
                                50,
                            )
                            .await
                            .unwrap_or_default();
                            if !items.is_empty() {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                        match Ok::<_, sqlx::Error>(items) {
                            Ok(items) if !items.is_empty() => {
                                let list: Vec<serde_json::Value> = items
                                    .iter()
                                    .map(|i| {
                                        serde_json::json!({
                                            "mediaId": i.media_id,
                                            "phoneNumber": i.phone_number,
                                            "channelId": i.channel_id,
                                            "mediaType": i.media_type,
                                            "mediaFormat": i.media_format,
                                            "eventCode": i.event_code,
                                            "startTime": i.start_time,
                                            "endTime": i.end_time,
                                            "source": "device",
                                        })
                                    })
                                    .collect();
                                return Json(serde_json::json!({
                                    "code": 0,
                                    "data": { "list": list, "total": list.len() }
                                }));
                            }
                            _ => {
                                // DB 还没有 items (0x0801 多包未到达) - 继续兜底
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "JT1078 send_media_search(0x8802) failed for {}: {}",
                            phone,
                            e
                        );
                    }
                }
            }
        }
    }

    // Fallback: ZLM MP4 records
    if let Some(ref zlm) = state.zlm_client {
        let app = "record";
        let stream = if channel_id > 0 {
            format!("{}_{}", phone, channel_id)
        } else {
            phone.clone()
        };
        if let Ok(files) = zlm
            .get_mp4_record_file(app, &stream, None, None, None)
            .await
        {
            let records: Vec<serde_json::Value> = files
                .iter()
                .map(|f| {
                    let start_ms = f.create_time.parse::<i64>().unwrap_or(0);
                    let duration = f.duration.unwrap_or(0.0);
                    serde_json::json!({
                        "fileName": f.name,
                        "filePath": f.path,
                        "fileSize": f.size,
                        "startTime": start_ms,
                        "endTime": start_ms + (duration * 1000.0) as i64,
                        "duration": duration,
                        "downloadUrl": format!("/record/{}", f.name),
                        "source": "zlm",
                    })
                })
                .collect();
            return Json(serde_json::json!({
                "code": 0,
                "data": { "list": records, "total": records.len() }
            }));
        }
    }

    // Final fallback: cloud_record DB
    if let Ok(records) = crate::dispatch!(&state.pool, |p| {
        sqlx::query_as::<_, crate::db::cloud_record::CloudRecord>(&state.pool.sql(
            "SELECT * FROM gb_cloud_record WHERE stream = ? ORDER BY start_time DESC LIMIT 50",
        ))
        .bind(&phone)
        .fetch_all(p)
    }) {
        let list: Vec<serde_json::Value> = records
            .iter()
            .map(|r| {
                serde_json::json!({
                    "fileName": r.file_name,
                    "filePath": r.file_path,
                    "fileSize": r.file_size,
                    "startTime": r.start_time,
                    "endTime": r.end_time,
                    "duration": r.time_len,
                    "source": "cloud_record",
                })
            })
            .collect();
        return Json(serde_json::json!({
            "code": 0,
            "data": { "list": list, "total": list.len() }
        }));
    }

    Json(serde_json::json!({
        "code": 0,
        "data": { "list": [], "total": 0 }
    }))
}

// ========== 配置查询 ==========
/// GET /api/jt1078/config/get
#[utoipa::path(
    get,
    path = "/api/jt1078/config/get",
    tag = "jt1078",
    operation_id = "config_get",
    summary = "查询终端参数配置",
    params(
        PositionQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn config_get(
    State(state): State<AppState>,
    Query(q): Query<PositionQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 phoneNumber" }));
    }

    // Read terminal from DB
    if let Ok(Some(terminal)) = jt_db::get_terminal_by_phone(&state.pool, &phone).await {
        // Use SIP config for server IP/port
        let server_ip = state
            .config
            .sip
            .as_ref()
            .map(|s| s.ip.clone())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let server_port = state.config.sip.as_ref().map(|s| s.port).unwrap_or(5060);
        return Json(serde_json::json!({
            "code": 0,
            "data": {
                "phoneNumber": phone,
                "terminalId": terminal.terminal_id,
                "plateNo": terminal.plate_no,
                "ip": server_ip,
                "port": server_port,
                "apn": "internet",
                "model": terminal.model,
            }
        }));
    }

    Json(serde_json::json!({
        "code": 0,
        "data": { "apn": "internet", "ip": "127.0.0.1", "port": 7070 }
    }))
}

/// POST /api/jt1078/config/set
#[utoipa::path(
    post,
    path = "/api/jt1078/config/set",
    tag = "jt1078",
    operation_id = "config_set",
    summary = "设置终端参数配置",
    request_body = ConfigBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn config_set(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ConfigBody>,
) -> Json<serde_json::Value> {
    let phone = body.phone_number.clone().unwrap_or_default();
    let apn = body.apn.clone().unwrap_or_default();
    let ip = body.ip.clone().unwrap_or_default();
    let port = body.port.unwrap_or(60000) as u16;

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    let mut port_bytes = [0u8; 4];
    port_bytes.copy_from_slice(&port.to_be_bytes());
    let apn_bytes = apn.as_bytes();
    let ip_bytes = ip.as_bytes();
    let params: Vec<(u32, &[u8])> = vec![
        (0x0010u32, apn_bytes),
        (0x0013u32, ip_bytes),
        (0x0018u32, port_bytes.as_slice()),
    ];
    match mgr.send_set_params_and_wait(&phone, &params, 5).await {
        Ok(0) => Json(build_success("配置保存已应答")),
        Ok(result) => Json(build_error(&format!("配置保存失败 result={}", result))),
        Err(e) => Json(build_error(&format!("配置保存错误: {}", e))),
    }
}

/// GET /api/jt1078/attribute
#[utoipa::path(
    get,
    path = "/api/jt1078/attribute",
    tag = "jt1078",
    operation_id = "attribute",
    summary = "查询终端属性",
    params(
        AttributeQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn attribute(
    State(state): State<AppState>,
    Query(q): Query<AttributeQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 phoneNumber" }));
    }

    if let Ok(Some(terminal)) = jt_db::get_terminal_by_phone(&state.pool, &phone).await {
        return Json(serde_json::json!({
            "code": 0,
            "data": {
                "phoneNumber": phone,
                "terminalId": terminal.terminal_id,
                "plateNo": terminal.plate_no,
                "plateColor": terminal.plate_color,
                "makerId": terminal.maker_id,
                "model": terminal.model,
                "manufacturer": terminal.maker_id.unwrap_or_else(|| "默认厂商".to_string()),
                "status": terminal.status,
                "longitude": terminal.longitude,
                "latitude": terminal.latitude,
            }
        }));
    }

    Json(serde_json::json!({
        "code": 0,
        "data": { "phoneNumber": phone, "deviceType": "车载终端", "manufacturer": "默认厂商" }
    }))
}

/// GET /api/jt1078/link-detection
#[utoipa::path(
    get,
    path = "/api/jt1078/link-detection",
    tag = "jt1078",
    operation_id = "link_detection",
    summary = "链路检测",
    params(
        LinkDetectionQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn link_detection(
    State(state): State<AppState>,
    Query(q): Query<LinkDetectionQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    let online = mgr.is_terminal_online(&phone).await;
    // `reachable` 必须反映**真实下发结果**，而不是"内存里认为在线"。
    // 此前这里 `let _ = send_query_location(...)` 丢掉结果，再把 online 直接
    // 当成 reachable 返回 —— 终端离线/无会话时也照样报"可达"。
    let mut reachable = false;
    let mut probe_error: Option<String> = None;
    if online {
        match mgr.send_query_location(&phone).await {
            Ok(()) => reachable = true,
            Err(e) => {
                tracing::warn!("链路检测：向 {} 下发位置查询失败: {}", phone, e);
                probe_error = Some(e);
            }
        }
    } else {
        probe_error = Some("终端不在线".to_string());
    }

    Json(serde_json::json!({
        "code": 0,
        "data": {
            "phoneNumber": phone,
            "online": online,
            "reachable": reachable,
            "error": probe_error,
        }
    }))
}

// ========== 位置信息 ==========
/// GET /api/jt1078/position-info
#[utoipa::path(
    get,
    path = "/api/jt1078/position-info",
    tag = "jt1078",
    operation_id = "position_info",
    summary = "查询终端位置信息",
    params(
        PositionQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn position_info(
    State(state): State<AppState>,
    Query(q): Query<PositionQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 phoneNumber" }));
    }

    // Phase 6.5: 先从 gb_jt_terminal 表读最近位置 (优先)
    if let Ok(Some(terminal)) = jt_db::get_terminal_by_phone(&state.pool, &phone).await {
        if let (Some(lng), Some(lat)) = (terminal.longitude, terminal.latitude) {
            // register_time 字段被复用为 last_position_time
            return Json(serde_json::json!({
                "code": 0,
                "data": {
                    "phoneNumber": phone,
                    "deviceId": terminal.phone_number,
                    "latitude": lat,
                    "longitude": lng,
                    "speed": 0.0,
                    "direction": 0,
                    "altitude": 0,
                    "time": terminal.register_time.unwrap_or_default(),
                    "source": "db",
                }
            }));
        }
    }

    // 兜底：实时查终端 (0x8201 位置查询)
    let mgr_guard = state.jt1078_manager.read().await;
    if let Some(mgr) = mgr_guard.as_ref() {
        if mgr.is_terminal_online(&phone).await {
            if let Ok(loc) = mgr.send_query_location_and_wait(&phone, 10).await {
                // 落库 (异步)
                let pool = state.pool.clone();
                let phone_owned = phone.clone();
                let lng = loc.longitude;
                let lat = loc.latitude;
                let time = loc.time.with_timezone(&chrono::Utc);
                tokio::spawn(async move {
                    if let Err(e) =
                        jt_db::update_last_position(&pool, &phone_owned, lng, lat, time).await
                    {
                        tracing::error!(
                            "JT1078 位置回写失败 phone={} lng={} lat={}: {}",
                            phone_owned,
                            lng,
                            lat,
                            e
                        );
                    }
                });
                return Json(serde_json::json!({
                    "code": 0,
                    "data": {
                        "phoneNumber": phone,
                        "latitude": lat,
                        "longitude": lng,
                        "speed": loc.speed,
                        "direction": loc.direction,
                        "altitude": loc.altitude,
                        "time": loc.time.to_rfc3339(),
                        "source": "device",
                    }
                }));
            }
        }
    }

    // Query from mobile_position table (real-time position)
    //
    // 这一段**只有 postgres 走**（原实现是 `#[cfg(feature = "postgres")]`）——
    // 运行期按实际连接的库判断。pg 分支用的是 pg 专属的**动态行**
    // （`try_get` 读的是 `PgRow`，跨方言不通用），所以这里直接匹配 pg 分支。
    if let crate::db::Pool::Postgres(pg_pool) = &state.pool {
        let row = sqlx::query(
            "SELECT device_id, longitude, latitude, speed, direction, altitude, create_time FROM gb_device_mobile_position WHERE device_id = $1 ORDER BY create_time DESC LIMIT 1"
        )
        .bind(&phone)
        .fetch_optional(pg_pool)
        .await;
        if let Ok(Some(r)) = row {
            let device_id: String = r.try_get("device_id").unwrap_or_default();
            let longitude: f64 = r.try_get("longitude").unwrap_or(0.0);
            let latitude: f64 = r.try_get("latitude").unwrap_or(0.0);
            let speed: f64 = r.try_get("speed").unwrap_or(0.0);
            let direction: f64 = r.try_get("direction").unwrap_or(0.0);
            let altitude: f64 = r.try_get("altitude").unwrap_or(0.0);
            let create_time: Option<String> = r.try_get("create_time").ok();
            return Json(serde_json::json!({
                "code": 0,
                "data": {
                    "phoneNumber": phone,
                    "deviceId": device_id,
                    "latitude": latitude,
                    "longitude": longitude,
                    "speed": speed,
                    "direction": direction,
                    "altitude": altitude,
                    "time": create_time.unwrap_or_default(),
                }
            }));
        }
    }

    // Fallback: query position_history
    if let Ok(positions) =
        crate::db::position_history::list_by_device_and_time(&state.pool, &phone, None, None).await
    {
        if let Some(latest) = positions.first() {
            return Json(serde_json::json!({
                "code": 0,
                "data": {
                    "phoneNumber": phone,
                    "deviceId": latest.device_id,
                    "latitude": latest.latitude,
                    "longitude": latest.longitude,
                    "speed": latest.speed,
                    "direction": latest.direction,
                    "time": latest.timestamp,
                }
            }));
        }
    }

    // Final fallback: check if terminal exists
    if let Ok(Some(terminal)) = jt_db::get_terminal_by_phone(&state.pool, &phone).await {
        return Json(serde_json::json!({
            "code": 0,
            "data": {
                "phoneNumber": phone,
                "latitude": terminal.latitude,
                "longitude": terminal.longitude,
                "speed": 0.0,
                "direction": 0,
                "time": chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
            }
        }));
    }

    Json(serde_json::json!({
        "code": 0,
        "data": {
            "phoneNumber": phone,
            "latitude": 39.9042,
            "longitude": 116.4074,
            "speed": 0.0,
            "direction": 0,
            "time": chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
        }
    }))
}

// ========== 通信 ==========
/// POST /api/jt1078/text-msg
#[utoipa::path(
    post,
    path = "/api/jt1078/text-msg",
    tag = "jt1078",
    operation_id = "text_msg",
    summary = "下发文本消息",
    request_body = TextMsgBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn text_msg(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<TextMsgBody>,
) -> Json<serde_json::Value> {
    let phone = body.phone_number.clone().unwrap_or_default();
    let message = body.message.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr
        .send_text_message_and_wait(&phone, &message, false, 5)
        .await
    {
        Ok(0) => Json(build_success("文本消息已应答")),
        Ok(result) => Json(build_error(&format!("文本消息失败 result={}", result))),
        Err(e) => Json(build_error(&format!("文本消息错误: {}", e))),
    }
}

/// GET /api/jt1078/telephone-callback
#[utoipa::path(
    get,
    path = "/api/jt1078/telephone-callback",
    tag = "jt1078",
    operation_id = "telephone_callback",
    summary = "电话回拨",
    params(
        TerminalCallbackQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn telephone_callback(
    State(state): State<AppState>,
    Query(q): Query<TerminalCallbackQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let dest = q.dest_phone_number.clone().unwrap_or_default();
    let sign: u8 = q.sign.as_deref().and_then(|s| s.parse().ok()).unwrap_or(1);

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr
        .send_phone_callback_and_wait(&phone, sign, &dest, 5)
        .await
    {
        Ok(0) => Json(build_success("回拨指令已应答")),
        Ok(result) => Json(build_error(&format!("回拨失败 result={}", result))),
        Err(e) => Json(build_error(&format!("回拨错误: {}", e))),
    }
}

/// GET /api/jt1078/driver-information
#[utoipa::path(
    get,
    path = "/api/jt1078/driver-information",
    tag = "jt1078",
    operation_id = "driver_info",
    summary = "查询驾驶员信息",
    params(
        DriverInfoQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn driver_info(
    State(state): State<AppState>,
    Query(q): Query<DriverInfoQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    // Query terminal attributes from device if online
    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    let online = mgr.is_terminal_online(&phone).await;
    if online {
        // 尽力刷新终端属性；失败必须可见（否则"刷新过"是假的）
        if let Err(e) = mgr.send_query_attributes_and_wait(&phone, 5).await {
            tracing::warn!("驾驶员信息：刷新终端属性失败 phone={}: {}", phone, e);
        }
    }

    // Read driver info from DB
    if let Ok(Some(terminal)) = jt_db::get_terminal_by_phone(&state.pool, &phone).await {
        return Json(serde_json::json!({
            "code": 0,
            "data": {
                "phoneNumber": phone,
                "driverName": terminal.plate_no.unwrap_or_else(|| "驾驶员".to_string()),
                "licenseNo": terminal.terminal_id.unwrap_or_else(|| "123456789012345678".to_string()),
                "online": online,
            }
        }));
    }

    Json(serde_json::json!({
        "code": 0,
        "data": { "phoneNumber": phone, "driverName": "驾驶员", "licenseNo": "123456789012345678", "online": online }
    }))
}

// ========== 设备控制 ==========
/// POST /api/jt1078/control/factory-reset
#[utoipa::path(
    post,
    path = "/api/jt1078/control/factory-reset",
    tag = "jt1078",
    operation_id = "factory_reset",
    summary = "恢复出厂设置",
    params(
        PositionQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn factory_reset(
    State(state): State<AppState>,
    Query(q): Query<PositionQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr.send_terminal_control_and_wait(&phone, 4, 5).await {
        // 4 = factory reset
        Ok(0) => Json(build_success("恢复出厂设置指令已应答")),
        Ok(result) => Json(build_error(&format!("恢复出厂设置失败 result={}", result))),
        Err(e) => Json(build_error(&format!("恢复出厂设置错误: {}", e))),
    }
}

/// POST /api/jt1078/control/reset
#[utoipa::path(
    post,
    path = "/api/jt1078/control/reset",
    tag = "jt1078",
    operation_id = "reset",
    summary = "终端重启",
    request_body = ResetBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn reset(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ResetBody>,
) -> Json<serde_json::Value> {
    let phone = body.phone_number.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr.send_terminal_control_and_wait(&phone, 2, 5).await {
        // 2 = restart
        Ok(0) => Json(build_success("设备重启指令已应答")),
        Ok(result) => Json(build_error(&format!("设备重启失败 result={}", result))),
        Err(e) => Json(build_error(&format!("设备重启错误: {}", e))),
    }
}

/// POST /api/jt1078/control/connection
/// 内部工具 — 按 feature 分发不同 SQL；sqlite 路径下部分参数仅在 cfg(postgres/mysql) 中使用
#[allow(unused_variables)]
#[utoipa::path(
    post,
    path = "/api/jt1078/control/connection",
    tag = "jt1078",
    operation_id = "connection",
    summary = "连接控制（设置服务器地址与端口）",
    request_body = ConnectionBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn connection(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ConnectionBody>,
) -> Json<serde_json::Value> {
    let phone = body.phone_number.clone().unwrap_or_default();
    let ip = body.ip.clone().unwrap_or_default();
    let port = body.port.unwrap_or(60000) as u16;

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    let mut port_bytes = [0u8; 4];
    port_bytes.copy_from_slice(&port.to_be_bytes());
    let params = vec![(0x0018u32, port_bytes.as_slice())];
    match mgr.send_set_params_and_wait(&phone, &params, 5).await {
        Ok(0) => Json(build_success("连接控制指令已应答")),
        Ok(result) => Json(build_error(&format!("连接控制失败 result={}", result))),
        Err(e) => Json(build_error(&format!("连接控制错误: {}", e))),
    }
}

/// GET /api/jt1078/control/door
#[utoipa::path(
    get,
    path = "/api/jt1078/control/door",
    tag = "jt1078",
    operation_id = "door",
    summary = "车门控制",
    params(
        DoorQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn door(
    State(state): State<AppState>,
    Query(q): Query<DoorQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let open = q.open.unwrap_or(false);

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    let control_type = if open { 1u8 } else { 0u8 }; // 1=unlock, 0=lock
    match mgr
        .send_vehicle_control_and_wait(&phone, control_type, open, 5)
        .await
    {
        Ok(0) => Json(build_success(if open {
            "开门指令已应答"
        } else {
            "关门指令已应答"
        })),
        Ok(result) => Json(build_error(&format!("车门控制失败 result={}", result))),
        Err(e) => Json(build_error(&format!("车门控制错误: {}", e))),
    }
}

// ========== 媒体数据 ==========
/// GET /api/jt1078/media/attribute
#[utoipa::path(
    get,
    path = "/api/jt1078/media/attribute",
    tag = "jt1078",
    operation_id = "media_attribute",
    summary = "查询终端媒体属性",
    params(
        MediaAttributeQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_attribute(
    State(state): State<AppState>,
    Query(q): Query<MediaAttributeQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    let online = mgr.is_terminal_online(&phone).await;
    if online {
        let _ = mgr.send_query_attributes_and_wait(&phone, 5).await;
    }

    // Build response from DB terminal info
    if let Ok(Some(terminal)) = jt_db::get_terminal_by_phone(&state.pool, &phone).await {
        let channel_count = jt_db::count_channels_by_terminal(&state.pool, terminal.id)
            .await
            .unwrap_or(0);
        return Json(serde_json::json!({
            "code": 0,
            "data": {
                "phoneNumber": phone,
                "model": terminal.model,
                "makerId": terminal.maker_id,
                "channels": channel_count.max(1),
                "supportAudio": true,
                "online": online,
            }
        }));
    }

    Json(serde_json::json!({
        "code": 0,
        "data": { "phoneNumber": phone, "channels": 4, "supportAudio": true, "online": online }
    }))
}

/// POST /api/jt1078/media/list
#[utoipa::path(
    post,
    path = "/api/jt1078/media/list",
    tag = "jt1078",
    operation_id = "media_list",
    summary = "检索多媒体数据",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_list(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<serde_json::Value>,
) -> Json<serde_json::Value> {
    let phone = body
        .get("phoneNumber")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    tracing::info!("JT1078 media list: phone={}", phone);

    // If terminal is online, query media from device
    if !phone.is_empty() {
        let mgr = match get_jt_manager(&state).await {
            Ok(m) => m,
            Err(_) => return Json(serde_json::json!({ "code": 0, "data": { "list": [] } })),
        };
        if mgr.is_terminal_online(phone).await {
            let channel_id: u8 = body.get("channelId").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
            let start_time = body
                .get("startTime")
                .and_then(|v| v.as_str())
                .unwrap_or("2000-01-01T00:00:00");
            let end_time = body
                .get("endTime")
                .and_then(|v| v.as_str())
                .unwrap_or("2099-12-31T23:59:59");
            // 下发 0x8802 多媒体数据检索请求。终端检索结果走 0x0802
            // （多媒体数据检索应答）**单独上行**：本平台会解析它、落库
            // （`gb_jt_media_item`）并放进内存缓存，下面 5s 内取缓存返回。
            // 此前注释写的"尚未解析该消息"是过时描述（解析早已实现），
            // 而真正的旧实现是 `let _ =` 吞掉结果后返回 ZLM 流列表，
            // 看起来像"检索成功"—— 已修为如实返回。
            if let Err(e) = mgr
                .send_media_search_and_wait(phone, channel_id, start_time, end_time, 30)
                .await
            {
                tracing::warn!("多媒体检索下发失败 phone={}: {}", phone, e);
                return Json(serde_json::json!({
                    "code": 1,
                    "msg": format!("终端多媒体检索失败: {}", e),
                    "data": { "list": [], "total": 0 }
                }));
            }

            // 检索结果是**另一条**上行消息（0x0802），这里等它到达
            // （最多 5s）。真实终端通常几百毫秒内回。
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if let Some(items) = mgr
                    .take_media_search_result(phone, std::time::Duration::from_secs(30))
                    .await
                {
                    let list: Vec<serde_json::Value> = items
                        .iter()
                        .map(|it| {
                            serde_json::json!({
                                "mediaId": it.media_id,
                                "mediaType": it.media_type,
                                "mediaTypeName": it.media_type_name(),
                                "channelId": it.channel_id,
                                "eventCode": it.event_code,
                                "startTime": it.start_time.format("%Y-%m-%d %H:%M:%S").to_string(),
                                "endTime": it.end_time.format("%Y-%m-%d %H:%M:%S").to_string(),
                                "longitude": it.longitude,
                                "latitude": it.latitude,
                            })
                        })
                        .collect();
                    return Json(serde_json::json!({
                        "code": 0,
                        "data": {
                            "list": list,
                            "total": list.len(),
                            "source": "terminal_media_search"
                        }
                    }));
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            tracing::warn!("等待终端多媒体检索应答超时 phone={}", phone);
            return Json(serde_json::json!({
                "code": 1,
                "msg": "终端未在 5s 内返回多媒体检索应答（0x0802）",
                "data": { "list": [], "total": 0, "source": "terminal_media_search" }
            }));
        }
    }

    // Query ZLM media list as well
    if let Some(ref zlm) = state.zlm_client {
        let schema = body
            .get("schema")
            .and_then(|v| v.as_str())
            .unwrap_or("rtmp");
        let app = body.get("app").and_then(|v| v.as_str());
        let stream = if !phone.is_empty() {
            Some(phone.to_string())
        } else {
            body.get("stream")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        };
        if let Ok(streams) = zlm
            .get_media_list(Some(schema), app, stream.as_deref())
            .await
        {
            let list: Vec<serde_json::Value> = streams.iter().map(|s| {
                serde_json::json!({
                    "app": s.app, "stream": s.stream, "schema": s.schema, "vhost": s.vhost,
                    "readerCount": s.reader_count, "totalReaderCount": s.total_reader_count,
                    "originType": s.origin_type, "aliveSecond": s.alive_second, "bytesSpeed": s.bytes_speed,
                })
            }).collect();
            return Json(
                serde_json::json!({ "code": 0, "data": { "list": list, "total": list.len() } }),
            );
        }
    }

    Json(serde_json::json!({ "code": 0, "data": { "list": [] } }))
}

// ========== 其他功能 ==========
/// POST /api/jt1078/set-phone-book
#[utoipa::path(
    post,
    path = "/api/jt1078/set-phone-book",
    tag = "jt1078",
    operation_id = "set_phone_book",
    summary = "设置电话本",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn set_phone_book(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<serde_json::Value>,
) -> Json<serde_json::Value> {
    let phone = body
        .get("phoneNumber")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    // Parse contacts from body
    let contacts: Vec<(String, String)> = body
        .get("contacts")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let num = c
                        .get("phone")
                        .or(c.get("number"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if name.is_empty() || num.is_empty() {
                        None
                    } else {
                        Some((name.to_string(), num.to_string()))
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr.send_set_phone_book_and_wait(phone, &contacts, 5).await {
        Ok(0) => Json(build_success("电话本设置已应答")),
        Ok(result) => Json(build_error(&format!("电话本设置失败 result={}", result))),
        Err(e) => Json(build_error(&format!("电话本设置错误: {}", e))),
    }
}

/// POST /api/jt1078/shooting
#[utoipa::path(
    post,
    path = "/api/jt1078/shooting",
    tag = "jt1078",
    operation_id = "shooting",
    summary = "终端抓拍",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn shooting(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<serde_json::Value>,
) -> Json<serde_json::Value> {
    let phone = body
        .get("phoneNumber")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let channel_id: u8 = body.get("channelId").and_then(|v| v.as_u64()).unwrap_or(0) as u8;

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr.send_take_photo_and_wait(&phone, channel_id, 5).await {
        Ok(0) => Json(build_success("抓拍指令已应答")),
        Ok(result) => Json(build_error(&format!("抓拍失败 result={}", result))),
        Err(e) => Json(build_error(&format!("抓拍错误: {}", e))),
    }
}

// ========== 对讲 ==========
/// GET /api/jt1078/talk/start
#[utoipa::path(
    get,
    path = "/api/jt1078/talk/start",
    tag = "jt1078",
    operation_id = "talk_start",
    summary = "开始双向对讲",
    params(
        TalkQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn talk_start(
    State(state): State<AppState>,
    Query(q): Query<TalkQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(1) as u8;

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    // Start bidirectional talk: send live video with audio and open bidirectional talk control
    match mgr
        .send_live_video_and_wait(&phone, channel_id, 0, false, 5)
        .await
    {
        Ok(_) => {
            // 0x9102 control=5：开启双向对讲。**失败必须上报** ——
            // 此前 `let _ =` 吞掉结果，即使终端拒绝控制也返回 success，
            // 用户以为对讲已建立。
            match mgr
                .send_live_video_control_and_wait(&phone, channel_id, 5, false, 5)
                .await
            {
                Ok(0) => Json(serde_json::json!({
                    "code": 0,
                    "msg": "success",
                    "data": { "phoneNumber": phone, "channelId": channel_id }
                })),
                Ok(result) => Json(build_error(&format!(
                    "双向对讲开启被终端拒绝 result={}",
                    result
                ))),
                Err(e) => Json(build_error(&format!("双向对讲开启失败: {}", e))),
            }
        }
        Err(e) => Json(build_error(&e)),
    }
}

/// GET /api/jt1078/talk/stop
#[utoipa::path(
    get,
    path = "/api/jt1078/talk/stop",
    tag = "jt1078",
    operation_id = "talk_stop",
    summary = "停止双向对讲",
    params(
        TalkQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn talk_stop(
    State(state): State<AppState>,
    Query(q): Query<TalkQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or(1) as u8;

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(e) => return e,
    };

    match mgr
        .send_live_video_control_and_wait(&phone, channel_id, 5, true, 5)
        .await
    {
        // 5=close bidirectional talk
        Ok(0) => Json(build_success("对讲停止已应答")),
        Ok(result) => Json(build_error(&format!("对讲停止失败 result={}", result))),
        Err(e) => Json(build_error(&format!("对讲停止错误: {}", e))),
    }
}

/// GET /api/jt1078/media/upload/one/upload (used in queryMediaList.vue direct fetch)
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct MediaUploadQuery {
    #[serde(alias = "phoneNumber")]
    pub phone_number: Option<String>,
    pub media_id: Option<String>,
}

/// GET /api/jt1078/media/upload/one/upload
#[utoipa::path(
    get,
    path = "/api/jt1078/media/upload/one/upload",
    tag = "jt1078",
    operation_id = "media_upload_one",
    summary = "单条媒体数据上传",
    params(
        MediaUploadQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_upload_one(
    State(state): State<AppState>,
    Query(q): Query<MediaUploadQuery>,
) -> Json<serde_json::Value> {
    let phone = q.phone_number.clone().unwrap_or_default();
    let media_id_str = q.media_id.clone().unwrap_or_default();
    let media_id: u32 = media_id_str.parse().unwrap_or(0);
    tracing::info!(
        "JT1078 media upload one: phone={}, media_id={}",
        phone,
        media_id
    );

    if phone.is_empty() {
        return Json(build_error("缺少 phoneNumber"));
    }

    if let Some(mgr) = state.jt1078_manager.read().await.as_ref() {
        match mgr.send_media_upload_and_wait(&phone, media_id, 5).await {
            Ok(0) => Json(serde_json::json!({
                "code": 0,
                "msg": "success",
                "data": {
                    "url": format!("/api/jt1078/media/upload/{}", media_id)
                }
            })),
            Ok(result) => Json(build_error(&format!("媒体上传失败 result={}", result))),
            Err(e) => Json(build_error(&format!("媒体上传错误: {}", e))),
        }
    } else {
        Json(build_error("JT1078 manager 未初始化"))
    }
}

#[cfg(test)]
mod channel_dto_tests {
    use super::*;

    /// `terminal/query` 的查询键必须接受旧前端的 `deviceId`
    /// （`web-legacy-vue2/src/api/jtDevice.js::queryDeviceById`），
    /// 也要接受终端号。此前只读 `phoneNumber`，`?deviceId=` 恒返回 null。
    #[test]
    fn terminal_query_accepts_device_id_and_terminal_id() {
        let q: TerminalQuery =
            serde_json::from_value(serde_json::json!({"deviceId": "13912345678"})).unwrap();
        assert_eq!(q.device_id.as_deref(), Some("13912345678"));
        assert!(q.phone_number.is_none());

        let q: TerminalQuery =
            serde_json::from_value(serde_json::json!({"terminalId": "013912345678"})).unwrap();
        assert_eq!(q.terminal_id.as_deref(), Some("013912345678"));

        let q: TerminalQuery =
            serde_json::from_value(serde_json::json!({"phoneNumber": "13912345678"})).unwrap();
        assert_eq!(q.phone_number.as_deref(), Some("13912345678"));

        let q: TerminalQuery = serde_json::from_value(serde_json::json!({"id": 7})).unwrap();
        assert_eq!(q.id, Some(7));
    }

    /// 前端 JT 设备页的字段名必须被接受：
    /// `channel/list` 传 `terminalDbId`，`channel/add` 传 `phoneNumber` + `channelName`。
    ///
    /// 回归：这些 DTO 此前只认 snake_case（`device_id`/`name`），参数绑定不上就被
    /// 当成"没传"，列表恒为空、新增恒报"终端不存在"，而接口一律返回 200 ——
    /// 页面上的终端通道管理因此完全不可用却看不出原因。
    #[test]
    fn channel_list_query_accepts_frontend_and_legacy_names() {
        let q: ChannelListQuery =
            serde_json::from_value(serde_json::json!({"terminalDbId": 7})).unwrap();
        assert_eq!(q.terminal_db_id.as_deref(), Some("7"));

        let q: ChannelListQuery =
            serde_json::from_value(serde_json::json!({"terminal_db_id": 7})).unwrap();
        assert_eq!(q.terminal_db_id.as_deref(), Some("7"));

        // 筛选框里填手机号（超出 i32）也必须能反序列化，不能 400
        let q: ChannelListQuery =
            serde_json::from_value(serde_json::json!({"terminalDbId": "13912345678"})).unwrap();
        assert_eq!(q.terminal_db_id.as_deref(), Some("13912345678"));

        let q: ChannelListQuery =
            serde_json::from_value(serde_json::json!({"phoneNumber": "13912345678"})).unwrap();
        assert_eq!(q.device_id.as_deref(), Some("13912345678"));

        let q: ChannelListQuery =
            serde_json::from_value(serde_json::json!({"deviceId": "13912345678"})).unwrap();
        assert_eq!(q.device_id.as_deref(), Some("13912345678"));

        let q: ChannelListQuery = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(q.device_id.is_none() && q.terminal_db_id.is_none());
    }

    /// `GET /api/jt1078/record/list` 的参数此前没有 camelCase alias →
    /// `channelId`/`startTime`/`endTime` 被静默丢弃（`channel=0`、时间范围为空），
    /// 于是 0x8802 多媒体检索从未下发过。
    #[test]
    fn record_list_query_accepts_camel_case_params() {
        let q: RecordListQuery = serde_json::from_value(serde_json::json!({
            "phoneNumber": "13912345678",
            "channelId": 1,
            "startTime": "2026-09-01 00:00:00",
            "endTime": "2026-09-02 00:00:00"
        }))
        .unwrap();
        assert_eq!(q.phone_number.as_deref(), Some("13912345678"));
        assert_eq!(q.channel_id, Some(1));
        assert_eq!(q.start_time.as_deref(), Some("2026-09-01 00:00:00"));
        assert_eq!(q.end_time.as_deref(), Some("2026-09-02 00:00:00"));

        // 历史 snake_case 仍然可用
        let q: RecordListQuery = serde_json::from_value(serde_json::json!({
            "phone_number": "13912345678", "channel_id": 2
        }))
        .unwrap();
        assert_eq!(q.channel_id, Some(2));
    }

    #[test]
    fn channel_add_body_accepts_frontend_names() {
        let b: ChannelAddBody = serde_json::from_value(serde_json::json!({
            "phoneNumber": "13912345678",
            "channelId": 2,
            "channelName": "模拟通道2",
            "hasAudio": true,
        }))
        .unwrap();
        assert_eq!(b.device_id.as_deref(), Some("13912345678"));
        assert_eq!(b.channel_id, Some(2));
        assert_eq!(b.name.as_deref(), Some("模拟通道2"));

        // 历史字段名依然可用
        let b: ChannelAddBody = serde_json::from_value(serde_json::json!({
            "device_id": "13912345678",
            "channel_id": 3,
            "name": "legacy",
        }))
        .unwrap();
        assert_eq!(b.device_id.as_deref(), Some("13912345678"));
        assert_eq!(b.name.as_deref(), Some("legacy"));
    }

    #[test]
    fn channel_update_body_accepts_frontend_names() {
        let b: ChannelUpdateBody = serde_json::from_value(serde_json::json!({
            "id": 5,
            "channelId": 1,
            "channelName": "改名",
        }))
        .unwrap();
        assert_eq!(b.id, Some(5));
        assert_eq!(b.channel_id, Some(1));
        assert_eq!(b.name.as_deref(), Some("改名"));
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod terminal_write_tests {
    use super::*;
    use crate::test_support::app_state;

    /// `terminal/query?deviceId=` 必须真的查得到终端（此前只读 `phoneNumber`，
    /// 请求 200 但 `data: null`，"按 ID 查终端"静默失效）。
    /// `deviceId` 既可能是手机号，也可能是终端号，两种都要能查到。
    #[tokio::test]
    async fn terminal_query_by_device_id_finds_terminal() {
        let state = app_state().await;
        let phone = format!("139{:08}", std::process::id() % 100_000_000);
        // terminal_id 是设备注册（0x0100）时写入的列，这里直接落库，
        // 以便验证 `?deviceId=<终端号>` 这条查询分支。
        jt_db::insert_terminal(
            &state.pool,
            &phone,
            &jt_db::JtTerminalWrite {
                terminal_id: Some("T-QUERY-1"),
                plate_no: Some("测A00001"),
                plate_color: Some(1),
                ..Default::default()
            },
            "2026-09-13 00:00:00",
        )
        .await
        .expect("insert terminal");

        // 手机号形式
        let by_phone = terminal_query(
            State(state.clone()),
            Query(
                serde_json::from_value::<TerminalQuery>(
                    serde_json::json!({"deviceId": phone.clone()}),
                )
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        let d = by_phone.0.data.clone().unwrap();
        assert_eq!(d["phoneNumber"], phone, "deviceId=手机号 必须能查到: {d}");
        assert_eq!(d["plateNo"], "测A00001");

        // 终端号形式
        let by_terminal_id = terminal_query(
            State(state.clone()),
            Query(
                serde_json::from_value::<TerminalQuery>(
                    serde_json::json!({"deviceId": "T-QUERY-1"}),
                )
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            by_terminal_id.0.data.clone().unwrap()["phoneNumber"],
            phone,
            "deviceId=终端号 也必须能查到"
        );

        let _ = terminal_delete(
            State(state.clone()),
            Query(TerminalQuery {
                device_id: None,
                terminal_id: None,
                phone_number: Some(phone),
                id: None,
            }),
        )
        .await;
    }

    /// 前端编辑框的字段（车牌/颜色/厂商/省域/市域）此前后端 DTO 里没有 →
    /// 填了静默丢弃。这条测试逐字段验证真的落库。
    ///
    /// 入参刻意用**前端真实形状**：车牌颜色是 `el-select` 的**数字**（0..4），
    /// 省域/市域是 `el-input` 的**字符串**。早期 DTO 恰好相反
    /// （颜色要 String、省域要 i32），于是 UI 上"新增终端"必然 422：
    /// `invalid type: integer 0, expected a string`。
    #[tokio::test]
    async fn test_terminal_add_update_persist_edit_form_fields() {
        let state = app_state().await;
        let add: TerminalAddBody = serde_json::from_value(serde_json::json!({
            "phoneNumber": "13912345678",
            "deviceId": "T-1",
            "plateNo": "A12345",
            "plateColor": 2,
            "makerId": "M-9",
            "model": "JT-1",
            "provinceId": "110000",
            "cityId": "110100"
        }))
        .expect("前端形状（数字颜色 + 字符串行政区划码）必须能反序列化");
        let _ = terminal_add(State(state.clone()), JsonOrEnvelope(add))
            .await
            .expect("新增应成功");

        let t = jt_db::get_terminal_by_phone(&state.pool, "13912345678")
            .await
            .unwrap()
            .expect("终端应存在");
        assert_eq!(t.plate_no.as_deref(), Some("A12345"));
        assert_eq!(t.plate_color, Some(2));
        assert_eq!(t.maker_id.as_deref(), Some("M-9"));
        assert_eq!(t.model.as_deref(), Some("JT-1"));
        // 库里这两列是 TEXT，读回来是字符串（写整数会整行解码失败 → 列表 500）
        assert_eq!(t.province_id.as_deref(), Some("110000"));
        assert_eq!(t.city_id.as_deref(), Some("110100"));

        // 列表能正常读出（回归：整数写进 TEXT 列会让 /terminal/list 直接 500）
        let resp = terminal_list(
            State(state.clone()),
            Query(TerminalListQuery {
                page: Some(1),
                count: Some(10),
                query: None,
                online: None,
            }),
        )
        .await
        .expect("列表必须能读");
        assert_eq!(resp.0.data.unwrap()["total"], 1);

        // 更新：只改车牌，其它字段保持
        let upd: TerminalUpdateBody = serde_json::from_value(serde_json::json!({
            "phoneNumber": "13912345678",
            "plateNo": "B54321"
        }))
        .unwrap();
        let _ = terminal_update(State(state.clone()), JsonOrEnvelope(upd))
            .await
            .expect("更新应成功");
        let t = jt_db::get_terminal_by_phone(&state.pool, "13912345678")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.plate_no.as_deref(), Some("B54321"));
        assert_eq!(t.maker_id.as_deref(), Some("M-9"), "未提交的字段保持原值");
        assert_eq!(t.province_id.as_deref(), Some("110000"));
    }

    /// 未填写的省域/市域（`el-input` 给的是空串）必须落成 NULL，
    /// 而不是把 `''` 写进库（列表里会显示成空白行）。
    #[tokio::test]
    async fn test_terminal_add_treats_blank_codes_as_null() {
        let state = app_state().await;
        let add: TerminalAddBody = serde_json::from_value(serde_json::json!({
            "phoneNumber": "13912345000",
            "plateColor": 0,
            "provinceId": "",
            "cityId": "   "
        }))
        .unwrap();
        let _ = terminal_add(State(state.clone()), JsonOrEnvelope(add))
            .await
            .expect("新增应成功");
        let t = jt_db::get_terminal_by_phone(&state.pool, "13912345000")
            .await
            .unwrap()
            .expect("终端应存在");
        assert_eq!(t.province_id, None);
        assert_eq!(t.city_id, None);
        assert_eq!(t.plate_color, Some(0));
    }

    /// 删除：前端传数据库主键（`id`）也要能删；不存在的 id 报 404 而不是成功。
    #[tokio::test]
    async fn test_terminal_delete_by_id() {
        let state = app_state().await;
        let add: TerminalAddBody = serde_json::from_value(serde_json::json!({
            "phoneNumber": "13900000001"
        }))
        .unwrap();
        let _ = terminal_add(State(state.clone()), JsonOrEnvelope(add))
            .await
            .unwrap();

        let err = terminal_delete(
            State(state.clone()),
            Query(TerminalQuery {
                device_id: None,
                terminal_id: None,
                phone_number: None,
                id: Some(999),
            }),
        )
        .await
        .expect_err("不存在的 id 应报错");
        assert!(matches!(err, AppError::Business(_, _)));

        let _ = terminal_delete(
            State(state.clone()),
            Query(TerminalQuery {
                device_id: None,
                terminal_id: None,
                phone_number: None,
                id: Some(1),
            }),
        )
        .await
        .expect("按主键删除应成功");
        assert_eq!(
            jt_db::count_terminals(&state.pool, None, None)
                .await
                .unwrap(),
            0
        );
    }

    /// 删除终端必须连带清掉它的通道：否则 `gb_jt_channel` 会留下指向已删终端的
    /// 孤儿行，「终端通道」页按 terminal_db_id 仍能查到（此前实测 1 → 1）。
    #[tokio::test]
    async fn test_terminal_delete_removes_channels() {
        let state = app_state().await;
        let add: TerminalAddBody = serde_json::from_value(serde_json::json!({
            "phoneNumber": "13900000007"
        }))
        .unwrap();
        let _ = terminal_add(State(state.clone()), JsonOrEnvelope(add))
            .await
            .unwrap();
        let t = jt_db::get_terminal_by_phone(&state.pool, "13900000007")
            .await
            .unwrap()
            .expect("终端应存在");

        let ch: ChannelAddBody = serde_json::from_value(serde_json::json!({
            "phoneNumber": "13900000007",
            "channelId": 1,
            "channelName": "ch-1"
        }))
        .unwrap();
        let _ = channel_add(State(state.clone()), JsonOrEnvelope(ch)).await;
        assert_eq!(
            jt_db::count_channels_by_terminal(&state.pool, t.id)
                .await
                .unwrap(),
            1
        );

        // 按主键删除 → 通道应一并消失
        let _ = terminal_delete(
            State(state.clone()),
            Query(TerminalQuery {
                device_id: None,
                terminal_id: None,
                phone_number: None,
                id: Some(t.id as i64),
            }),
        )
        .await
        .expect("删除应成功");
        assert_eq!(
            jt_db::count_channels_by_terminal(&state.pool, t.id)
                .await
                .unwrap(),
            0,
            "终端删除后不应残留通道"
        );
    }
}

#[cfg(test)]
mod terminal_dedupe_tests {
    use super::*;
    use axum::extract::State;

    fn body(phone: &str) -> TerminalAddBody {
        serde_json::from_value(serde_json::json!({
            "phoneNumber": phone,
        }))
        .unwrap()
    }

    /// 同一个号码加两次：第二次必须报错，库里仍只有一行。
    #[tokio::test]
    async fn adding_the_same_phone_number_twice_is_refused() {
        let state = crate::test_support::app_state().await;
        let _ = terminal_add(State(state.clone()), JsonOrEnvelope(body("13912345678")))
            .await
            .unwrap();

        let second = terminal_add(State(state.clone()), JsonOrEnvelope(body("13912345678")))
            .await
            .unwrap_err();
        assert!(
            second.to_string().contains("已存在"),
            "unexpected error: {second}"
        );

        let count: i64 = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM gb_jt_terminal WHERE phone_number = '13912345678'",
            )
            .fetch_one(p)
        })
        .unwrap();
        assert_eq!(count, 1, "the duplicate insert went through");
    }

    /// 规范化之后相同的号码也算重复（"0139…" 与 "139…"）。
    #[tokio::test]
    async fn a_leading_zero_variant_is_also_refused() {
        let state = crate::test_support::app_state().await;
        let _ = terminal_add(State(state.clone()), JsonOrEnvelope(body("13912345678")))
            .await
            .unwrap();
        let second = terminal_add(State(state.clone()), JsonOrEnvelope(body("013912345678")))
            .await
            .unwrap_err();
        assert!(second.to_string().contains("已存在"), "{second}");
    }
}
