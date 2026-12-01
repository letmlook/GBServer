//! JT1078 区域围栏 / 路线 / 多媒体与车辆控制端点。
//!
//! ## 实现分级
//!
//! - **DB 持久化层**（已实装，2026-08-23）：
//!   圆形 / 多边形 / 矩形 区域围栏 + 路线 的 CRUD，
//!   共 16 个 HTTP 端点写入 `gb_jt_area_circle` / `gb_jt_area_polygon` /
//!   `gb_jt_area_rectangle` / `gb_jt_route` 表。
//!   下发到终端仍依赖 JT/T 808/1078 协议栈通过 SIP 控制信道。
//!
//! - **协议操作层**（2026-09-11 全部接线）：
//!   所有控制类端点均经 `src/jt1078/` 的 `Jt1078Manager` **真实下发**并等待终端通用应答：
//!   - 0x9101 / 0x9102 实时音视频请求与控制（live_switch / live_continue / live_pause）
//!   - 0x8801 摄像头立即拍摄（snap）与**录像开始/停止**（record_start / record_stop，
//!     使用同一原语的「拍摄命令」字段：1=开始录像、0=停止录像）
//!   - 0x8803 存储多媒体数据上传（media_upload_delete）
//!   - 0x8202 临时位置跟踪控制（temp_position_tracking）
//!   - 0x8203 人工确认报警消息（confirmation_alarm）
//!   - 0x9205 文件上传指令（playback_download）
//!   - 终端通道删除落库
//!
//!   2026-09-11 之前 record_start / record_stop / temp_position_tracking /
//!   confirmation_alarm / playback_download 五个端点会显式报「协议原语尚未实现」；
//!   实际核查发现 `command.rs` 已有大部分原语（0x8801/0x8803），仅缺 0x8202/0x8203/0x9205，
//!   现已补齐并全部接线，不再有"未实现"端点。

use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde::Deserialize;

use crate::db::jt1078 as jt_db;
use crate::error::{AppError, ErrorCode};
use crate::extract::JsonOrEnvelope;
use crate::response::ApiResult;
use crate::AppState;

#[derive(Deserialize, Default, Debug, utoipa::IntoParams)]
pub struct IdQuery {
    pub id: Option<String>,
    /// 终端手机号。前端查询页发的是 `phone`，而新增/设置类接口用的是
    /// `phoneNumber` —— 两个名字都接受，
    /// 否则用 `phoneNumber` 调用围栏/路线查询会得到含糊的"phone 必填"。
    #[serde(alias = "phoneNumber")]
    pub phone: Option<String>,
    #[serde(alias = "channelId")]
    pub channel_id: Option<i32>,
}

fn err(msg: &str) -> Json<ApiResult<serde_json::Value>> {
    Json(ApiResult::<serde_json::Value>::error(msg.to_string()))
}

// ============================================================================
// 区域 — circle（圆形围栏）
// ============================================================================

/// 取字符串字段，**同时接受前端的 camelCase 与后端历史 snake_case 名**。
///
/// 前端用的键是 `phoneNumber`/`radiusM`/`pointsJson`/
/// `waypointsJson`/`ltLat`/`ltLon`/`rbLat`/`rbLon`，而后端只读 `phone`/`radius`/
/// `points`/`waypoints`/`leftTopLat`... —— 于是"新增围栏/路线"**必然失败**，
/// 报的还是含糊的"phone 必填"。
fn get_str<'a>(b: &'a serde_json::Value, keys: &[&str]) -> &'a str {
    for k in keys {
        if let Some(v) = b.get(*k).and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                return v;
            }
        }
    }
    ""
}

fn get_f64(b: &serde_json::Value, keys: &[&str]) -> f64 {
    for k in keys {
        if let Some(v) = b.get(*k).and_then(|v| v.as_f64()) {
            return v;
        }
    }
    0.0
}

/// 取"可能是 JSON 值、也可能是 JSON 字符串"的点位/途经点字段。
///
/// 前端发的是 `pointsJson: '[]'`（字符串）或直接数组，两种都要接受；
/// 字符串还会再尝试解析成 JSON，避免把 `"[...]"` 当字符串存进去。
fn get_json_or_str(b: &serde_json::Value, keys: &[&str]) -> serde_json::Value {
    for k in keys {
        match b.get(*k) {
            Some(serde_json::Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return serde_json::json!([]);
                }
                return serde_json::from_str(trimmed).unwrap_or_else(|_| serde_json::json!([]));
            }
            Some(v) if !v.is_null() => return v.clone(),
            _ => {}
        }
    }
    serde_json::json!([])
}

/// POST /api/jt1078/area/circle/add
#[utoipa::path(
    post,
    path = "/api/jt1078/area/circle/add",
    tag = "jt1078",
    operation_id = "area_circle_add",
    summary = "新增圆形区域围栏",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_circle_add(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = get_str(&b, &["phoneNumber", "phone", "deviceId"]);
    let label = b.get("label").and_then(|v| v.as_str());
    let lat = get_f64(&b, &["centerLat", "center_lat"]);
    let lon = get_f64(&b, &["centerLon", "center_lon"]);
    let radius = get_f64(&b, &["radiusM", "radius", "radius_m"]) as i32;
    if phone.is_empty() || radius <= 0 {
        return err("phoneNumber / radiusM 必填且 radiusM>0");
    }
    match jt_db::insert_area_circle(&state.pool, phone, label, lat, lon, radius).await {
        Ok(id) => Json(ApiResult::success(serde_json::json!({
            "id": id, "phone": phone, "label": label,
            "centerLat": lat, "centerLon": lon, "radius": radius,
            "msg": "圆形区域已新增"
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// POST /api/jt1078/area/circle/edit  (与 update 同义的别名)
#[utoipa::path(
    post,
    path = "/api/jt1078/area/circle/edit",
    tag = "jt1078",
    operation_id = "area_circle_edit",
    summary = "编辑圆形区域围栏（与 update 同义）",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_circle_edit(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    let id = b.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    let label = b.get("label").and_then(|v| v.as_str());
    let lat = b.get("centerLat").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let lon = b.get("centerLon").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let radius = b.get("radius").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    if id <= 0 {
        return err("id 必填且 >0");
    }
    match jt_db::update_area_circle(&state.pool, id, label, lat, lon, radius).await {
        Ok(n) if n > 0 => Json(ApiResult::success(serde_json::json!({
            "id": id, "updated": n, "msg": "圆形区域已编辑"
        }))),
        Ok(_) => err("未找到该 id"),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// GET /api/jt1078/area/circle/delete?id=<i64>
#[utoipa::path(
    get,
    path = "/api/jt1078/area/circle/delete",
    tag = "jt1078",
    operation_id = "area_circle_delete",
    summary = "删除圆形区域围栏",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_circle_delete(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let id =
        q.id.as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
    if id <= 0 {
        return err("id 必填且 >0");
    }
    match jt_db::delete_area_circle(&state.pool, id).await {
        Ok(n) => Json(ApiResult::success(serde_json::json!({
            "id": id, "deleted": n, "msg": "圆形区域已删除"
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// GET /api/jt1078/area/circle/query?phone=<phone_number>
#[utoipa::path(
    get,
    path = "/api/jt1078/area/circle/query",
    tag = "jt1078",
    operation_id = "area_circle_query",
    summary = "按终端手机号查询圆形区域围栏",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_circle_query(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = q.phone.clone().unwrap_or_default();
    if phone.is_empty() {
        return err("phone 必填");
    }
    match jt_db::list_area_circles_by_phone(&state.pool, &phone).await {
        Ok(items) => Json(ApiResult::success(serde_json::json!({
            "phone": phone, "shape": "circle", "count": items.len(), "items": items,
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// POST /api/jt1078/area/circle/update
#[utoipa::path(
    post,
    path = "/api/jt1078/area/circle/update",
    tag = "jt1078",
    operation_id = "area_circle_update",
    summary = "更新圆形区域围栏（与 edit 同义）",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_circle_update(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    // 与 edit 同义（区分 edit/update 是历史命名差异）
    area_circle_edit(State(state), JsonOrEnvelope(b)).await
}

// ============================================================================
// 区域 — polygon（多边形围栏）
// ============================================================================

/// POST /api/jt1078/area/polygon/set
#[utoipa::path(
    post,
    path = "/api/jt1078/area/polygon/set",
    tag = "jt1078",
    operation_id = "area_polygon_set",
    summary = "设置多边形区域围栏",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_polygon_set(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = get_str(&b, &["phoneNumber", "phone", "deviceId"]);
    let label = b.get("label").and_then(|v| v.as_str());
    let points = get_json_or_str(&b, &["pointsJson", "points", "points_json"]);
    let points_json = serde_json::to_string(&points).unwrap_or_else(|_| "[]".to_string());
    if phone.is_empty() {
        return err("phoneNumber 必填");
    }
    match jt_db::insert_area_polygon(&state.pool, phone, label, &points_json).await {
        Ok(id) => Json(ApiResult::success(serde_json::json!({
            "id": id, "phone": phone, "label": label,
            "msg": "多边形区域已设置"
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// GET /api/jt1078/area/polygon/delete?id=<i64>
#[utoipa::path(
    get,
    path = "/api/jt1078/area/polygon/delete",
    tag = "jt1078",
    operation_id = "area_polygon_delete",
    summary = "删除多边形区域围栏",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_polygon_delete(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let id =
        q.id.as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
    if id <= 0 {
        return err("id 必填且 >0");
    }
    match jt_db::delete_area_polygon(&state.pool, id).await {
        Ok(n) => Json(ApiResult::success(serde_json::json!({
            "id": id, "deleted": n, "msg": "多边形区域已删除"
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// GET /api/jt1078/area/polygon/query?phone=<phone_number>
#[utoipa::path(
    get,
    path = "/api/jt1078/area/polygon/query",
    tag = "jt1078",
    operation_id = "area_polygon_query",
    summary = "按终端手机号查询多边形区域围栏",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_polygon_query(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = q.phone.clone().unwrap_or_default();
    if phone.is_empty() {
        return err("phone 必填");
    }
    match jt_db::list_area_polygons_by_phone(&state.pool, &phone).await {
        Ok(items) => Json(ApiResult::success(serde_json::json!({
            "phone": phone, "shape": "polygon", "count": items.len(), "items": items,
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

// ============================================================================
// 区域 — rectangle（矩形围栏）
// ============================================================================

/// POST /api/jt1078/area/rectangle/add
#[utoipa::path(
    post,
    path = "/api/jt1078/area/rectangle/add",
    tag = "jt1078",
    operation_id = "area_rectangle_add",
    summary = "新增矩形区域围栏",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_rectangle_add(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = get_str(&b, &["phoneNumber", "phone", "deviceId"]);
    let label = b.get("label").and_then(|v| v.as_str());
    let lt_lat = get_f64(&b, &["ltLat", "leftTopLat", "left_top_lat"]);
    let lt_lon = get_f64(&b, &["ltLon", "leftTopLon", "left_top_lon"]);
    let rb_lat = get_f64(&b, &["rbLat", "rightBottomLat", "right_bottom_lat"]);
    let rb_lon = get_f64(&b, &["rbLon", "rightBottomLon", "right_bottom_lon"]);
    if phone.is_empty() {
        return err("phoneNumber 必填");
    }
    match jt_db::insert_area_rectangle(&state.pool, phone, label, lt_lat, lt_lon, rb_lat, rb_lon)
        .await
    {
        Ok(id) => Json(ApiResult::success(serde_json::json!({
            "id": id, "phone": phone, "label": label,
            "leftTopLat": lt_lat, "leftTopLon": lt_lon,
            "rightBottomLat": rb_lat, "rightBottomLon": rb_lon,
            "msg": "矩形区域已新增"
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// POST /api/jt1078/area/rectangle/edit
#[utoipa::path(
    post,
    path = "/api/jt1078/area/rectangle/edit",
    tag = "jt1078",
    operation_id = "area_rectangle_edit",
    summary = "编辑矩形区域围栏",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_rectangle_edit(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    let id = b.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    let label = b.get("label").and_then(|v| v.as_str());
    let lt_lat = b.get("leftTopLat").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let lt_lon = b.get("leftTopLon").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let rb_lat = b
        .get("rightBottomLat")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let rb_lon = b
        .get("rightBottomLon")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if id <= 0 {
        return err("id 必填且 >0");
    }
    match jt_db::update_area_rectangle(&state.pool, id, label, lt_lat, lt_lon, rb_lat, rb_lon).await
    {
        Ok(n) if n > 0 => Json(ApiResult::success(serde_json::json!({
            "id": id, "updated": n, "msg": "矩形区域已编辑"
        }))),
        Ok(_) => err("未找到该 id"),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// GET /api/jt1078/area/rectangle/delete?id=<i64>
#[utoipa::path(
    get,
    path = "/api/jt1078/area/rectangle/delete",
    tag = "jt1078",
    operation_id = "area_rectangle_delete",
    summary = "删除矩形区域围栏",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_rectangle_delete(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let id =
        q.id.as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
    if id <= 0 {
        return err("id 必填且 >0");
    }
    match jt_db::delete_area_rectangle(&state.pool, id).await {
        Ok(n) => Json(ApiResult::success(serde_json::json!({
            "id": id, "deleted": n, "msg": "矩形区域已删除"
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// GET /api/jt1078/area/rectangle/query?phone=<phone_number>
#[utoipa::path(
    get,
    path = "/api/jt1078/area/rectangle/query",
    tag = "jt1078",
    operation_id = "area_rectangle_query",
    summary = "按终端手机号查询矩形区域围栏",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_rectangle_query(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = q.phone.clone().unwrap_or_default();
    if phone.is_empty() {
        return err("phone 必填");
    }
    match jt_db::list_area_rectangles_by_phone(&state.pool, &phone).await {
        Ok(items) => Json(ApiResult::success(serde_json::json!({
            "phone": phone, "shape": "rectangle", "count": items.len(), "items": items,
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// POST /api/jt1078/area/rectangle/update
#[utoipa::path(
    post,
    path = "/api/jt1078/area/rectangle/update",
    tag = "jt1078",
    operation_id = "area_rectangle_update",
    summary = "更新矩形区域围栏（与 edit 同义）",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn area_rectangle_update(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    // 与 edit 同义
    area_rectangle_edit(State(state), JsonOrEnvelope(b)).await
}

// ============================================================================
// 路线（线路）
// ============================================================================

/// POST /api/jt1078/route/set
#[utoipa::path(
    post,
    path = "/api/jt1078/route/set",
    tag = "jt1078",
    operation_id = "route_set",
    summary = "设置路线（途经点）",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn route_set(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = get_str(&b, &["phoneNumber", "phone", "deviceId"]);
    let label = b.get("label").and_then(|v| v.as_str());
    let waypoints = get_json_or_str(&b, &["waypointsJson", "waypoints", "waypoints_json"]);
    let waypoints_json = serde_json::to_string(&waypoints).unwrap_or_else(|_| "[]".to_string());
    if phone.is_empty() {
        return err("phoneNumber 必填");
    }
    match jt_db::insert_route(&state.pool, phone, label, &waypoints_json).await {
        Ok(id) => Json(ApiResult::success(serde_json::json!({
            "id": id, "phone": phone, "label": label,
            "msg": "路线已设置"
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// GET /api/jt1078/route/query?phone=<phone_number>
#[utoipa::path(
    get,
    path = "/api/jt1078/route/query",
    tag = "jt1078",
    operation_id = "route_query",
    summary = "按终端手机号查询路线",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn route_query(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = q.phone.clone().unwrap_or_default();
    if phone.is_empty() {
        return err("phone 必填");
    }
    match jt_db::list_routes_by_phone(&state.pool, &phone).await {
        Ok(items) => Json(ApiResult::success(serde_json::json!({
            "phone": phone, "count": items.len(), "items": items,
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

/// GET /api/jt1078/route/delete?id=<i64>
#[utoipa::path(
    get,
    path = "/api/jt1078/route/delete",
    tag = "jt1078",
    operation_id = "route_delete",
    summary = "删除路线",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn route_delete(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let id =
        q.id.as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
    if id <= 0 {
        return err("id 必填且 >0");
    }
    match jt_db::delete_route(&state.pool, id).await {
        Ok(n) => Json(ApiResult::success(serde_json::json!({
            "id": id, "deleted": n, "msg": "路线已删除"
        }))),
        Err(e) => err(&format!("DB error: {}", e)),
    }
}

// ============================================================================
// 协议操作层 — 有对应 JT/T 协议原语的端点经 Jt1078Manager 真实下发；
// 协议栈尚未提供的原语显式报错（不再伪装"已受理"成功）。
// ============================================================================

use crate::handlers::jt1078::get_jt_manager;

/// 校验 phone 并解析通道号（默认 1）
fn phone_and_channel(q: &IdQuery) -> Result<(String, u8), Json<ApiResult<serde_json::Value>>> {
    let phone = q.phone.clone().unwrap_or_default();
    if phone.trim().is_empty() {
        return Err(err("缺少 phone"));
    }
    Ok((phone, q.channel_id.unwrap_or(1).clamp(1, 255) as u8))
}

/// 直播继续（JT/T1078 0x9102 实时音视频控制，control=0 继续）
#[utoipa::path(
    get,
    path = "/api/jt1078/live/continue",
    tag = "jt1078",
    operation_id = "live_continue",
    summary = "直播继续（0x9102，control=0）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn live_continue(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let (phone, channel) = match phone_and_channel(&q) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    match mgr
        .send_live_video_control_and_wait(&phone, channel, 0x00, false, 5)
        .await
    {
        Ok(0) => Json(ApiResult::success(serde_json::json!({
            "phone": q.phone, "channelId": q.channel_id, "msg": "直播已继续"
        }))),
        Ok(result) => err(&format!("直播继续被终端拒绝 result={}", result)),
        Err(e) => err(&format!("直播继续命令失败: {}", e)),
    }
}

/// 直播暂停（JT/T1078 0x9102，control=1 暂停）
#[utoipa::path(
    get,
    path = "/api/jt1078/live/pause",
    tag = "jt1078",
    operation_id = "live_pause",
    summary = "直播暂停（0x9102，control=1）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn live_pause(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let (phone, channel) = match phone_and_channel(&q) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    match mgr
        .send_live_video_control_and_wait(&phone, channel, 0x01, false, 5)
        .await
    {
        Ok(0) => Json(ApiResult::success(serde_json::json!({
            "phone": q.phone, "channelId": q.channel_id, "msg": "直播已暂停"
        }))),
        Ok(result) => err(&format!("直播暂停被终端拒绝 result={}", result)),
        Err(e) => err(&format!("直播暂停命令失败: {}", e)),
    }
}

/// 直播切换（重新对目标通道发起 0x9101 实时音视频请求，close=false）
#[utoipa::path(
    get,
    path = "/api/jt1078/live/switch",
    tag = "jt1078",
    operation_id = "live_switch",
    summary = "直播切换（重新发起 0x9101）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn live_switch(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let (phone, channel) = match phone_and_channel(&q) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    match mgr
        .send_live_video_and_wait(&phone, channel, 0, false, 5)
        .await
    {
        Ok(0) => Json(ApiResult::success(serde_json::json!({
            "phone": q.phone, "channelId": q.channel_id, "msg": "直播切换命令已下发"
        }))),
        Ok(result) => err(&format!("直播切换被终端拒绝 result={}", result)),
        Err(e) => err(&format!("直播切换命令失败: {}", e)),
    }
}

/// 终端录像控制（开始/停止）—— JT/T808 0x8801「拍摄命令」字段：
/// `1`=开始录像、`0`=停止录像。等待终端通用应答后才返回成功。
async fn record_control(
    state: &AppState,
    q: &IdQuery,
    start: bool,
) -> Json<ApiResult<serde_json::Value>> {
    let (phone, channel) = match phone_and_channel(q) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mgr = match get_jt_manager(state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    // duration=0 → 按终端最小间隔持续录像；save=true 保存到终端存储
    match mgr
        .send_record_control_and_wait(&phone, channel, start, 0, 5)
        .await
    {
        Ok(0) => Json(ApiResult::success(serde_json::json!({
            "phone": q.phone,
            "channelId": q.channel_id,
            "recording": start,
            "msg": if start { "终端录像已开始" } else { "终端录像已停止" }
        }))),
        Ok(result) => err(&format!("录像控制被终端拒绝 result={}", result)),
        Err(e) => err(&format!("录像控制命令失败: {}", e)),
    }
}

/// GET /api/jt1078/record/start — 终端录像开始
#[utoipa::path(
    get,
    path = "/api/jt1078/record/start",
    tag = "jt1078",
    operation_id = "record_start",
    summary = "终端录像开始（0x8801，拍摄命令=1）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_start(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    record_control(&state, &q, true).await
}

/// GET /api/jt1078/record/stop — 终端录像停止
#[utoipa::path(
    get,
    path = "/api/jt1078/record/stop",
    tag = "jt1078",
    operation_id = "record_stop",
    summary = "终端录像停止（0x8801，拍摄命令=0）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn record_stop(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    record_control(&state, &q, false).await
}

/// 抓拍（JT808 0x8801 拍照指令，等待终端通用应答）
#[utoipa::path(
    get,
    path = "/api/jt1078/snap",
    tag = "jt1078",
    operation_id = "snap",
    summary = "抓拍（0x8801 拍照指令）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn snap(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let (phone, channel) = match phone_and_channel(&q) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    match mgr.send_take_photo_and_wait(&phone, channel, 5).await {
        Ok(0) => Json(ApiResult::success(serde_json::json!({
            "phone": q.phone, "channelId": q.channel_id,
            "msg": "抓拍命令已被终端应答，媒体文件将经 0x1200 上报"
        }))),
        Ok(result) => err(&format!("抓拍被终端拒绝 result={}", result)),
        Err(e) => err(&format!("抓拍命令失败: {}", e)),
    }
}

/// 临时位置跟踪查询参数（JT/T808 0x8202）
#[derive(Deserialize, Default, Debug, utoipa::IntoParams)]
pub struct TempPositionTrackingQuery {
    pub phone: Option<String>,
    /// 上报时间间隔（秒），默认 30
    pub interval: Option<u16>,
    /// 跟踪有效期（秒），默认 300；兼容 `validity` / `duration` 别名
    #[serde(alias = "validity", alias = "duration")]
    pub expires: Option<u32>,
}

/// 临时位置跟踪控制 —— JT/T808 0x8202（时间间隔 + 有效期），等待终端通用应答
#[utoipa::path(
    get,
    path = "/api/jt1078/control/temp-position-tracking",
    tag = "jt1078",
    operation_id = "temp_position_tracking",
    summary = "临时位置跟踪控制（0x8202）",
    params(
        TempPositionTrackingQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn temp_position_tracking(
    State(state): State<AppState>,
    Query(q): Query<TempPositionTrackingQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = q.phone.clone().unwrap_or_default().trim().to_string();
    if phone.is_empty() {
        return err("缺少 phone");
    }
    let interval = q.interval.unwrap_or(30).max(1);
    let expires = q.expires.unwrap_or(300).max(1);

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    match mgr
        .send_temp_position_tracking_and_wait(&phone, interval, expires, 5)
        .await
    {
        Ok(0) => Json(ApiResult::success(serde_json::json!({
            "phone": phone,
            "interval": interval,
            "expires": expires,
            "msg": "临时位置跟踪已启用"
        }))),
        Ok(result) => err(&format!("临时位置跟踪被终端拒绝 result={}", result)),
        Err(e) => err(&format!("临时位置跟踪命令失败: {}", e)),
    }
}

/// 人工确认报警消息 —— JT/T808 0x8203（报警流水号 + 确认类型位标志）
#[utoipa::path(
    post,
    path = "/api/jt1078/confirmation-alarm-message",
    tag = "jt1078",
    operation_id = "confirmation_alarm",
    summary = "人工确认报警消息（0x8203）",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn confirmation_alarm(
    State(state): State<AppState>,
    JsonOrEnvelope(b): JsonOrEnvelope<serde_json::Value>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = b
        .get("phone")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if phone.is_empty() {
        return err("缺少 phone");
    }

    fn pick_u64(b: &serde_json::Value, keys: &[&str]) -> Option<u64> {
        keys.iter().find_map(|k| b.get(*k)).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
    }

    // 报警消息流水号：兼容多种字段命名
    let alarm_seq =
        pick_u64(&b, &["alarmId", "alarm_id", "alarmSeq", "serial"]).unwrap_or(0) as u16;
    // 人工确认报警类型位标志：默认全 1（确认全部）
    let alarm_type = pick_u64(&b, &["type", "alarmType", "alarm_type", "confirmType"])
        .unwrap_or(0xFFFF_FFFF) as u32;

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    match mgr
        .send_confirm_alarm_and_wait(&phone, alarm_seq, alarm_type, 5)
        .await
    {
        Ok(0) => Json(ApiResult::success(serde_json::json!({
            "phone": phone,
            "alarmId": alarm_seq,
            "alarmType": alarm_type,
            "msg": "报警人工确认已下发"
        }))),
        Ok(result) => err(&format!("报警确认被终端拒绝 result={}", result)),
        Err(e) => err(&format!("报警确认命令失败: {}", e)),
    }
}

/// 录像下载查询参数（JT/T1078 0x9205 文件上传指令）
#[derive(Deserialize, Default, Debug, utoipa::IntoParams)]
pub struct PlaybackDownloadQuery {
    pub phone: Option<String>,
    pub channel_id: Option<i32>,
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
}

/// 录像下载 —— JT/T1078 0x9205：请求终端把指定时间段的音视频资源上传到平台
#[utoipa::path(
    get,
    path = "/api/jt1078/playback/download",
    tag = "jt1078",
    operation_id = "playback_download",
    summary = "录像下载（0x9205 文件上传指令）",
    params(
        PlaybackDownloadQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn playback_download(
    State(state): State<AppState>,
    Query(q): Query<PlaybackDownloadQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = q.phone.clone().unwrap_or_default().trim().to_string();
    if phone.is_empty() {
        return err("缺少 phone");
    }
    let start = q.start_time.clone().unwrap_or_default();
    let end = q.end_time.clone().unwrap_or_default();
    if start.trim().is_empty() || end.trim().is_empty() {
        return err("缺少 startTime / endTime —— 录像下载必须指定时间段");
    }
    let channel = q.channel_id.unwrap_or(1).clamp(1, 255) as u8;

    // 先本地校验时间可解析，避免把错误时间段下发到终端
    if crate::jt1078::command::try_encode_time_bcd(&start).is_none() {
        return err(&format!("无法解析 startTime: {}", start));
    }
    if crate::jt1078::command::try_encode_time_bcd(&end).is_none() {
        return err(&format!("无法解析 endTime: {}", end));
    }

    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    match mgr
        .send_file_upload_and_wait(&phone, channel, &start, &end, 5)
        .await
    {
        Ok(0) => Json(ApiResult::success(serde_json::json!({
            "phone": phone,
            "channelId": channel,
            "startTime": start,
            "endTime": end,
            "msg": "录像上传指令已被终端应答，文件将经 0x1200/0x9206 上报"
        }))),
        Ok(result) => err(&format!("录像下载被终端拒绝 result={}", result)),
        Err(e) => err(&format!("录像下载命令失败: {}", e)),
    }
}

/// 删除已上传的媒体项（JT808 0x8803 delete_flag=1）
#[utoipa::path(
    get,
    path = "/api/jt1078/media/upload/one/delete",
    tag = "jt1078",
    operation_id = "media_upload_delete",
    summary = "删除已上传的媒体项（0x8803）",
    params(
        IdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn media_upload_delete(
    State(state): State<AppState>,
    Query(q): Query<IdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let phone = match q.phone.clone() {
        Some(p) if !p.trim().is_empty() => p,
        _ => return err("缺少 phone"),
    };
    let media_id = match q.id.as_deref().and_then(|s| s.parse::<u32>().ok()) {
        Some(v) => v,
        None => return err("缺少或非法的媒体 id（数字）"),
    };
    let mgr = match get_jt_manager(&state).await {
        Ok(m) => m,
        Err(_) => return err("JT1078服务未启动"),
    };
    match mgr.send_media_delete(&phone, media_id).await {
        Ok(()) => Json(ApiResult::success(serde_json::json!({
            "phone": q.phone, "mediaId": media_id, "msg": "媒体删除命令已下发"
        }))),
        Err(e) => err(&format!("媒体删除命令失败: {}", e)),
    }
}

/// 终端通道删除（落库删除 gb_jt_channel 记录）
#[utoipa::path(
    delete,
    path = "/api/jt1078/terminal/channel/delete/{id}",
    tag = "jt1078",
    operation_id = "terminal_channel_delete",
    summary = "删除终端通道（路径参数）",
    params(
        ("id" = String, Path, description = "通道 id（gb_jt_channel.id）"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "通道不存在", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_channel_delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let Ok(ch_id) = id.parse::<i64>() else {
        return Ok(err("非法的通道 id"));
    };
    match jt_db::delete_channel(&state.pool, ch_id).await {
        Ok(n) if n > 0 => Ok(Json(ApiResult::success(serde_json::json!({
            "id": id, "msg": "通道已删除"
        })))),
        // 与平台其它单行删除同一口径：HTTP 404 + code 404（此前是 HTTP 200 + code -1）。
        Ok(_) => Err(AppError::business(ErrorCode::Error404, "通道不存在")),
        // 数据库错误的原文不回给调用方（AppError::Db 只回通用文案、细节进日志）。
        Err(e) => Err(AppError::Db(e)),
    }
}

/// GET /api/jt1078/terminal/channel/one/{id}
///
/// 终端通道详情：按 `gb_jt_channel.id` 查库返回。
///
/// 修正：此前不查库，只回一句"请使用主 handler ..."的提示 ——
/// 路由已经指向这里，等于该端点**永远拿不到数据**（提示里指向的
/// "主 handler" 就是它自己）。
#[utoipa::path(
    get,
    path = "/api/jt1078/terminal/channel/one/{id}",
    tag = "jt1078",
    operation_id = "terminal_channel_one",
    summary = "终端通道详情（路径参数）",
    params(
        ("id" = String, Path, description = "通道 id（gb_jt_channel.id）"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_channel_one(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Json<ApiResult<serde_json::Value>> {
    let id_num: i32 = match id.parse() {
        Ok(v) => v,
        Err(_) => return err(&format!("通道 id 非法: {}", id)),
    };
    match jt_db::get_channel_by_id(&state.pool, id_num).await {
        Ok(Some(c)) => Json(ApiResult::success(serde_json::json!({
            "id": c.id,
            "terminalDbId": c.terminal_db_id,
            "channelId": c.channel_id,
            "name": c.name,
            "hasAudio": c.has_audio,
            "createTime": c.create_time,
            "updateTime": c.update_time,
        }))),
        Ok(None) => err(&format!("通道不存在: {}", id_num)),
        Err(e) => err(&format!("查询通道失败: {}", e)),
    }
}
#[cfg(test)]
mod field_alias_tests {
    use super::{get_f64, get_json_or_str, get_str};

    /// 前端用的是 camelCase，后端历史字段是 snake_case——
    /// 只认后者会让"新增围栏/路线"必然失败。
    #[test]
    fn test_accepts_frontend_and_legacy_names() {
        let frontend = serde_json::json!({
            "phoneNumber": "13912345678",
            "radiusM": 100,
            "centerLat": 39.9,
            "centerLon": 116.4,
            "pointsJson": "[{\"lat\":1,\"lon\":2}]",
            "waypointsJson": "[]",
            "ltLat": 1.0, "ltLon": 2.0, "rbLat": 3.0, "rbLon": 4.0
        });
        assert_eq!(get_str(&frontend, &["phoneNumber", "phone"]), "13912345678");
        assert_eq!(get_f64(&frontend, &["radiusM", "radius"]), 100.0);
        assert_eq!(get_f64(&frontend, &["ltLat", "leftTopLat"]), 1.0);
        assert_eq!(
            get_json_or_str(&frontend, &["pointsJson", "points"]),
            serde_json::json!([{"lat":1,"lon":2}]),
            "JSON 字符串要解析成数组，而不是原样存字符串"
        );

        let legacy = serde_json::json!({
            "phone": "13900000000",
            "radius": 50,
            "points": [{"lat": 3, "lon": 4}]
        });
        assert_eq!(get_str(&legacy, &["phoneNumber", "phone"]), "13900000000");
        assert_eq!(get_f64(&legacy, &["radiusM", "radius"]), 50.0);
        assert_eq!(
            get_json_or_str(&legacy, &["pointsJson", "points"]),
            serde_json::json!([{"lat": 3, "lon": 4}])
        );
    }

    #[test]
    fn test_missing_or_empty_falls_back() {
        let empty = serde_json::json!({"phoneNumber": "   "});
        assert_eq!(
            get_str(&empty, &["phoneNumber", "phone"]),
            "",
            "空白视为未填"
        );
        assert_eq!(get_f64(&empty, &["radiusM", "radius"]), 0.0);
        assert_eq!(
            get_json_or_str(&empty, &["pointsJson"]),
            serde_json::json!([])
        );
        assert_eq!(
            get_json_or_str(&serde_json::json!({"pointsJson": ""}), &["pointsJson"]),
            serde_json::json!([])
        );
    }
}

// ============================================================================
// 终端通道接口用查询参数（`?id=`）而不是路径参数
// ============================================================================

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct TerminalChannelIdQuery {
    #[serde(
        alias = "channelId",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub id: Option<i64>,
}

/// `GET /api/jt1078/terminal/channel/one?id=`
#[utoipa::path(
    get,
    path = "/api/jt1078/terminal/channel/one",
    tag = "jt1078",
    operation_id = "terminal_channel_one_query",
    summary = "终端通道详情（查询参数入口）",
    params(
        TerminalChannelIdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_channel_one_query(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<TerminalChannelIdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    match q.id {
        Some(id) => terminal_channel_one(State(state), Path(id.to_string())).await,
        None => err("缺少 id 参数"),
    }
}

/// `DELETE /api/jt1078/terminal/channel/delete?id=`
#[utoipa::path(
    delete,
    path = "/api/jt1078/terminal/channel/delete",
    tag = "jt1078",
    operation_id = "terminal_channel_delete_query",
    summary = "删除终端通道（查询参数入口）",
    params(
        TerminalChannelIdQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 404, description = "通道不存在", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn terminal_channel_delete_query(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<TerminalChannelIdQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    match q.id {
        Some(id) => terminal_channel_delete(State(state), Path(id.to_string())).await,
        None => Ok(err("缺少 id 参数")),
    }
}

#[cfg(test)]
mod channel_delete_not_found_tests {
    use super::*;
    use axum::response::IntoResponse;

    /// 删一个不存在的终端通道必须回 404。此前回的是 HTTP 200 + code 1，
    /// 与平台其它单行删除（HTTP 404 + code 404）不是一个口径。
    #[tokio::test]
    async fn deleting_a_missing_terminal_channel_is_a_404() {
        let state = crate::test_support::app_state().await;
        let error = terminal_channel_delete(State(state), Path("999999".to_string()))
            .await
            .expect_err("a missing channel must not be reported as deleted");
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::NOT_FOUND
        );
    }

    /// 按 id 和按查询串两个入口是同一件事。
    #[tokio::test]
    async fn the_query_entry_reports_a_missing_channel_the_same_way() {
        let state = crate::test_support::app_state().await;
        let error = terminal_channel_delete_query(
            State(state),
            Query(TerminalChannelIdQuery { id: Some(999_999) }),
        )
        .await
        .expect_err("a missing channel must not be reported as deleted");
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::NOT_FOUND
        );
    }

    /// 数据库出错时回 500 + 通用文案，原始错误只进日志、不回给调用方
    /// （此前是把数据库错误原文放进 HTTP 200 的响应里）。
    #[tokio::test]
    async fn a_database_failure_on_channel_delete_is_a_sanitised_500() {
        let state = crate::test_support::app_state().await;
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query("DROP TABLE gb_jt_channel").execute(p)
        })
        .unwrap();
        let error = terminal_channel_delete(State(state), Path("1".to_string()))
            .await
            .expect_err("a failed delete must be reported");
        let response = error.into_response();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("no such table"),
            "the raw database error leaked to the client: {text}"
        );
    }
}
