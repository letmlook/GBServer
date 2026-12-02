//! 设备查询 HTTP API Handler
//!
//! Phase 1 核心功能：提供设备信息、状态、配置查询 API
//! 这些 API 通过 SIP MESSAGE 与设备通信，获取实时信息

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};

use crate::response::ApiResult;
use crate::sip::gb28181::device_query::{DeviceInfoResponse, DeviceStatusResponse};
use crate::AppState;

/// 查询参数
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct DeviceQueryParams {
    /// 设备ID
    #[serde(alias = "deviceId")]
    pub device_id: String,
    /// 超时秒数（默认10）
    #[serde(default = "default_timeout")]
    #[serde(alias = "timeoutSecs")]
    pub timeout_secs: u64,
}

fn default_timeout() -> u64 {
    10
}

/// 设备查询响应
#[derive(Debug, Serialize)]
pub struct DeviceQueryResponse<T> {
    pub device_id: String,
    pub data: T,
    pub sn: u32,
}

/// ============================================================================
/// 设备信息查询
/// ============================================================================

/// GET /api/device/query/info/{device_id}
/// 查询设备基本信息
///
/// 在线时通过 SIP MESSAGE 实时拉取；离线/超时回退到 DB 缓存（`source` 字段标识）。
#[utoipa::path(
    get,
    path = "/api/device/query/info/{device_id}",
    tag = "device",
    operation_id = "device_query_info",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "设备基本信息（live = SIP 应答；cache = DB 兜底）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","sn":1700000000000_i64,
             "data":{"deviceName":"前门","manufacturer":"MockVendor","model":"IPC-1"},
             "source":"live"
         }})),
        (status = 404, description = "设备不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_info(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> impl IntoResponse {
    let sn = crate::sip::server::next_sip_command_sn();

    // 设备在线：注册 + 发送 SIP MESSAGE + 等待响应（带 15s 超时）
    if let Some(ref sip_server) = state.sip_server {
        let server = &*sip_server;
        if server.is_device_online(&device_id).await {
            let commander = server.device_commander();
            let server = &*server;
            return match commander
                .query_device_info_and_parse(
                    &device_id,
                    sn,
                    async {
                        server
                            .send_device_info_query(&device_id, sn)
                            .await
                            .map_err(|e| e.to_string())
                    },
                    15,
                )
                .await
            {
                crate::sip::gb28181::device_commander::DeviceInfoResult::Ok(info) => {
                    Json(ApiResult::success(serde_json::json!({
                        "deviceId": device_id,
                        "sn": sn,
                        "data": info,
                        "source": "live",
                    })))
                    .into_response()
                }
                crate::sip::gb28181::device_commander::DeviceInfoResult::ParseError(msg) => {
                    Json(ApiResult::success(serde_json::json!({
                        "deviceId": device_id,
                        "sn": sn,
                        "status": "timeout_or_error",
                        "message": msg,
                        "source": "live",
                    })))
                    .into_response()
                }
            };
        }
    }

    // 设备离线或未注册，返回数据库缓存数据
    match crate::db::device::get_device_by_device_id(&state.pool, &device_id).await {
        Ok(Some(d)) => {
            let info = DeviceInfoResponse {
                device_name: d.name,
                manufacturer: d.manufacturer,
                model: d.model,
                firmware: None,
                channel_count: None,
                serial_number: None,
            };
            Json(ApiResult::success(serde_json::json!({
                "deviceId": device_id,
                "sn": sn,
                "data": info,
                "source": "cache",
            })))
            .into_response()
        }
        Ok(None) => device_query_not_found(),
        Err(err) => device_query_database_error(err),
    }
}

fn device_query_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ApiResult::<()>::error("Device not found")),
    )
        .into_response()
}

fn device_query_database_error(err: sqlx::Error) -> Response {
    tracing::warn!(error = %err, "device query database lookup failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiResult::<()>::error("查询设备失败")),
    )
        .into_response()
}

/// ============================================================================
/// 设备状态查询
/// ============================================================================

/// GET /api/device/query/status/{device_id}
/// 查询设备运行状态
///
/// 在线时通过 SIP MESSAGE 实时拉取；离线时回退到固定的 OFFLINE 占位。
#[utoipa::path(
    get,
    path = "/api/device/query/status/{device_id}",
    tag = "device",
    operation_id = "device_query_status",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "设备运行状态（online / record / encode/decode/storage 计数）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","sn":1700000000000_i64,
             "data":{"online":"ON","status":"NORMAL","encodeChannelCount":4},
             "source":"live"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_status(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> impl IntoResponse {
    let sn = crate::sip::server::next_sip_command_sn();

    // 设备在线：注册 + 发送 SIP MESSAGE + 等待响应（带 15s 超时）
    if let Some(ref sip_server) = state.sip_server {
        let server = &*sip_server;
        if server.is_device_online(&device_id).await {
            let commander = server.device_commander();
            let server = &*server;
            return match commander
                .query_device_status_and_parse(
                    &device_id,
                    sn,
                    async {
                        server
                            .send_device_status_query(&device_id, sn)
                            .await
                            .map_err(|e| e.to_string())
                    },
                    15,
                )
                .await
            {
                crate::sip::gb28181::device_commander::DeviceStatusResult::Ok(status) => {
                    Json(ApiResult::success(serde_json::json!({
                        "deviceId": device_id,
                        "sn": sn,
                        "data": status,
                        "source": "live",
                    })))
                    .into_response()
                }
                crate::sip::gb28181::device_commander::DeviceStatusResult::ParseError(msg) => {
                    Json(ApiResult::success(serde_json::json!({
                        "deviceId": device_id,
                        "sn": sn,
                        "status": "timeout_or_error",
                        "message": msg,
                        "source": "live",
                    })))
                    .into_response()
                }
            };
        }
    }

    // Only report cached offline status for a device that actually exists.
    match crate::db::device::get_device_by_device_id(&state.pool, &device_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return device_query_not_found(),
        Err(err) => return device_query_database_error(err),
    }
    let status = DeviceStatusResponse {
        online: Some("OFF".to_string()),
        encode: None,
        record: None,
        status: Some("OFFLINE".to_string()),
        reason: None,
        device_time: None,
        encode_channel_count: None,
        decode_channel_count: None,
        record_channel_count: None,
        storage_space: None,
    };

    Json(ApiResult::success(serde_json::json!({
        "deviceId": device_id,
        "sn": sn,
        "data": status,
        "source": "cache",
    })))
    .into_response()
}

/// ============================================================================
/// 设备配置查询
/// ============================================================================

/// GET /api/device/config/query/{device_id}/{config_type}
/// 查询设备配置参数
///
/// 与查询参数版共用 `device_control::query_config_and_wait`：
/// 注册 pending → 发 SIP ConfigDownload → 等应答（15s）。
/// `configType` 是国标 ConfigType（BasicParam / VideoParamOpt 等）。
#[utoipa::path(
    get,
    path = "/api/device/config/query/{device_id}/{config_type}",
    tag = "device",
    operation_id = "device_query_device_config_query",
    params(
        ("device_id" = String, Path, description = "设备国标 ID"),
        ("config_type" = String, Path, description = "国标 ConfigType（如 BasicParam / VideoParamOpt）"),
    ),
    responses(
        (status = 200, description = "设备配置应答（xml 透传 + source / status 标识）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","config_type":"BasicParam",
             "sn":1234567890_u32,"xml":"<Response>...</Response>","source":"live"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_config_query(
    State(state): State<AppState>,
    Path((device_id, config_type)): Path<(String, String)>,
) -> impl IntoResponse {
    // 与查询参数版（`device_control::device_config_query`）共用同一份实现，
    // 避免"同一功能两处实现、且一处只发不等"的重复。
    Json(ApiResult::success(
        crate::handlers::device_control::query_config_and_wait(&state, &device_id, &config_type)
            .await,
    ))
    .into_response()
}

/// GET /api/play/ssrc/{device_id}/{channel_id}
/// 获取播放的 SSRC 信息
///
/// 查询当前活动直播 SIP 会话的 SSRC；没有活动直播时返回业务错误。
#[utoipa::path(
    get,
    path = "/api/play/ssrc/{device_id}/{channel_id}",
    tag = "live",
    operation_id = "device_query_get_ssrc",
    params(
        ("device_id" = String, Path, description = "设备国标 ID"),
        ("channel_id" = String, Path, description = "通道国标 ID"),
    ),
    responses(
        (status = 200, description = "活动直播的 SSRC，未播放时返回业务错误",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","channelId":"34020000001310000001",
             "ssrc":"0200000001"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn get_ssrc(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(ref sip_server) = state.sip_server {
        let session = sip_server
            .invite_session_manager()
            .get_active_session_by_type(
                &device_id,
                &channel_id,
                crate::sip::gb28181::invite_session::StreamType::Play,
            )
            .await;
        let Some(ssrc) = session.and_then(|s| s.ssrc) else {
            return Json(ApiResult::<()>::error("没有可用的活动直播 SSRC")).into_response();
        };
        return Json(ApiResult::success(serde_json::json!({
            "deviceId": device_id,
            "channelId": channel_id,
            "ssrc": ssrc,
        })))
        .into_response();
    }
    Json(ApiResult::<()>::error("SIP server not available")).into_response()
}

/// ============================================================================
/// 通道缩略图 / 抓图
///
/// **本系统自己实现，不依赖 ZLM 的 `getSnap`。**
///
/// 取帧由前端完成：视频在浏览器里本来就已经解码好了（WebRTC 的 MediaStream、
/// hls.js/flv.js 的 MSE 都是同源），`canvas.drawImage(video)` 直接就能拿到
/// 当前帧，零额外开销。相比之下走 ZLM `getSnap` 要它再拉一路流、再解码一次，
/// 而且**流一停就再也抓不到**（GB28181 设备按需推流）。
///
/// 后端只负责两件事：
///   1. `POST /api/play/snapshot/{d}/{c}` —— 把前端传来的 JPEG 落盘（持久化）
///   2. `GET  /api/play/snapshot/{d}/{c}` —— 把存过的图读回来
///
/// 这样页面刷新、流结束、后端重启都不会丢缩略图，也不再受 ZLM 版本/端口/
/// app 名的影响。
/// ============================================================================

/// 缩略图文件名。GB28181 的 device/channel 是 20 位数字，这里再做一次白名单
/// 过滤，防止任何形式的路径穿越（`../`、分隔符、空字节）。
fn snapshot_file_name(device_id: &str, channel_id: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect()
    };
    format!("{}_{}.jpg", clean(device_id), clean(channel_id))
}

fn snapshot_file_path(
    dir: &std::path::Path,
    device_id: &str,
    channel_id: &str,
) -> std::path::PathBuf {
    dir.join(snapshot_file_name(device_id, channel_id))
}

/// 把 JPEG 原子写入缩略图目录（先写 `.tmp` 再 rename，避免读到写了一半的文件）。
fn save_snapshot(
    dir: &std::path::Path,
    device_id: &str,
    channel_id: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = snapshot_file_path(dir, device_id, channel_id);
    let tmp = path.with_extension("jpg.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)
}

/// 读取已落盘的缩略图；同时返回 mtime（秒）用作 URL 版本号，
/// 让浏览器在缩略图更新后重新拉取而不是吃老缓存。
fn load_snapshot(
    dir: &std::path::Path,
    device_id: &str,
    channel_id: &str,
) -> Option<(Vec<u8>, u64)> {
    let path = snapshot_file_path(dir, device_id, channel_id);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let version = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let bytes = std::fs::read(&path).ok()?;
    Some((bytes, version))
}

/// 从该通道**当前正在推的流**里抓一帧，存成本地缩略图（覆盖旧图）。
///
/// 取帧这一步调 ZLM 的 `/index/api/getSnap`（它内部会拉流 + 解码一帧），
/// 但**图片文件由本系统自己保存**：ZLM 返回的是裸 JPEG 字节，我们把它原子
/// 写到 `{snapshot_dir}/{device}_{channel}.jpg`，对外只暴露本系统自己的
/// `/api/play/snapshot/...`。这样与 ZLM 的 www 目录结构、反代、跨域都解耦，
/// 换 ZLM 版本/换节点也不影响缩略图。
///
/// 流不存在时 ZLM 会等关键帧直到超时（默认 10s），所以调用方一般放在
/// 后台任务里，别阻塞 HTTP 响应。
pub async fn capture_snapshot(
    state: &AppState,
    device_id: &str,
    channel_id: &str,
) -> Result<u64, String> {
    let Some(ref zlm_client) = state.zlm_client else {
        return Err("ZLM 未配置".to_string());
    };

    let host = zlm_client.ip.as_str();
    let stream_id = format!("{}_{}", device_id, channel_id);
    // 与 /api/play/start 一致：ZLM 的 RTP server 把国标流建在 app = "rtp" 下。
    let app = "rtp";
    let (rtsp_port, _) = media_server_ports(state, host).await;
    let rtsp_url = format!("rtsp://{}:{}/{}/{}", host, rtsp_port, app, stream_id);

    let bytes = zlm_client
        .get_snap(&rtsp_url, Some(10.0))
        .await
        .map_err(|e| format!("ZLM 抓帧失败: {}", e))?;

    // JPEG SOI 校验：ZLM 异常时可能回一小段错误页，别把垃圾写进缩略图目录。
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("ZLM 返回的不是 JPEG 数据".to_string());
    }

    let dir = state.config.server.effective_snapshot_dir();
    save_snapshot(&dir, device_id, channel_id, &bytes).map_err(|e| {
        tracing::warn!(
            "缩略图落盘失败 {}/{} → {}: {}",
            device_id,
            channel_id,
            dir.display(),
            e
        );
        format!("写入缩略图失败: {}", e)
    })?;

    let version = load_snapshot(&dir, device_id, channel_id)
        .map(|(_, v)| v)
        .unwrap_or(0);
    Ok(version)
}

/// 点播成功后**在后台**抓一帧存成缩略图 —— 不阻塞 `/api/play/start` 的响应。
///
/// 为什么要等一下再抓：`play_start` 返回时设备才刚开始往 ZLM 推 RTP，
/// 此刻流里往往还没有可解码的关键帧，立刻抓会失败（getSnap 会白等到超时）。
/// 这里先等 2s，失败再退避重试两次，覆盖慢设备/首帧来得晚的情况。
///
/// 每次点播都会**覆盖**上一次的缩略图，所以列表里看到的永远是该通道最近
/// 一次被点播时的画面。
pub fn spawn_snapshot_capture(state: AppState, device_id: String, channel_id: String) {
    tokio::spawn(async move {
        // 首次等待：给设备推流 + ZLM 出关键帧留时间
        let delays_ms: [u64; 3] = [2_000, 3_000, 5_000];
        for (i, delay) in delays_ms.iter().enumerate() {
            tokio::time::sleep(std::time::Duration::from_millis(*delay)).await;
            // 用户可能在等待首帧期间已停止点播。继续向 ZLM 请求不存在的流会
            // 触发 on_stream_not_found，反过来再次 INVITE 设备并恢复已停止的播放。
            let Some(ref sip) = state.sip_server else {
                return;
            };
            if sip
                .invite_session_manager()
                .get_latest_by_device_channel_type(
                    &device_id,
                    &channel_id,
                    crate::sip::gb28181::invite_session::StreamType::Play,
                )
                .await
                .is_none()
            {
                tracing::debug!("点播已停止，跳过缩略图抓取 {}/{}", device_id, channel_id);
                return;
            }
            match capture_snapshot(&state, &device_id, &channel_id).await {
                Ok(version) => {
                    tracing::info!(
                        "通道缩略图已更新 {}/{} (v={})",
                        device_id,
                        channel_id,
                        version
                    );
                    return;
                }
                Err(e) => {
                    if i + 1 == delays_ms.len() {
                        // 最后一次也失败：只记日志，不影响点播本身
                        tracing::warn!(
                            "通道缩略图抓取失败（已重试 {} 次）{}/{}: {}",
                            delays_ms.len(),
                            device_id,
                            channel_id,
                            e
                        );
                    } else {
                        tracing::debug!(
                            "通道缩略图第 {} 次抓取失败，稍后重试 {}/{}: {}",
                            i + 1,
                            device_id,
                            channel_id,
                            e
                        );
                    }
                }
            }
        }
    });
}

/// `POST /api/play/snapshot/{device_id}/{channel_id}` —— 立即抓一帧刷新缩略图。
///
/// 供「抓图」按钮使用。要求该通道**当前有活跃的流**（国标设备按需推流，
/// 没在点播时流里没有数据）；没有流会返回明确原因而不是干等超时。
///
/// 鉴权走外层 `auth_middleware`（axios 会带 `access-token` 头）。
pub async fn capture_snapshot_now(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
) -> Response {
    match capture_snapshot(&state, &device_id, &channel_id).await {
        Ok(version) => Json(ApiResult::success(serde_json::json!({
            "deviceId": device_id,
            "channelId": channel_id,
            "version": version,
        })))
        .into_response(),
        Err(e) => snap_error(StatusCode::BAD_GATEWAY, &e),
    }
}

/// `GET /api/play/snapshot/{device_id}/{channel_id}?token=<jwt>`
///
/// 返回**已保存**的通道缩略图。纯读盘：不触发抓图、不碰 ZLM、不等设备 ——
/// 页面加载时批量取缩略图走这里，快且没有副作用。没存过图就 404，
/// 前端保持占位图标。
///
/// **注册在 `api_protected` 之外**：浏览器 `<img src>` 不能带 `access-token`
/// 头，所以鉴权走 `?token=`（与 `/api/talk/audio/:device_id/:channel_id` 同套）。
/// 因此本接口**省略** `security(("access_token" = []))`。
#[utoipa::path(
    get,
    path = "/api/play/snapshot/{device_id}/{channel_id}",
    tag = "live",
    operation_id = "device_query_get_snapshot_file",
    params(
        ("device_id" = String, Path, description = "设备国标 ID"),
        ("channel_id" = String, Path, description = "通道国标 ID"),
        SnapImageQuery,
    ),
    responses(
        (status = 200, description = "JPEG 字节（`image/jpeg`）",
         content_type = "image/jpeg"),
        (status = 401, description = "缺少或失效的 ?token= JWT"),
        (status = 404, description = "该通道还没保存缩略图"),
    ),
)]
pub async fn get_snapshot_file(
    State(state): State<AppState>,
    Query(q): Query<SnapImageQuery>,
    Path((device_id, channel_id)): Path<(String, String)>,
) -> Response {
    let Some(ref token) = q.token else {
        return snap_error(StatusCode::UNAUTHORIZED, "缺少 JWT（请用 ?token=）");
    };
    if let Err(e) = crate::ws::verify_ws_jwt(token, &state.config.jwt.secret) {
        return snap_error(StatusCode::UNAUTHORIZED, &format!("鉴权失败: {}", e));
    }

    let dir = state.config.server.effective_snapshot_dir();
    match load_snapshot(&dir, &device_id, &channel_id) {
        Some((bytes, version)) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            // 缩略图内容只随抓图变化，版本号（mtime）变了 URL 也变 →
            // 可以放心让浏览器缓存，减少重复拉取。
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=300"),
            );
            resp.headers_mut().insert(
                header::ETAG,
                HeaderValue::from_str(&format!("\"{}\"", version))
                    .unwrap_or_else(|_| HeaderValue::from_static("\"0\"")),
            );
            resp
        }
        None => snap_error(StatusCode::NOT_FOUND, "该通道还没有缩略图"),
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct SnapshotListQuery {
    /// 逗号分隔的 `deviceId_channelId` 列表（GB28181 编号是纯数字，`_` 不会歧义）
    pub keys: Option<String>,
    /// 调用方 JWT —— 会原样拼进返回的图片 URL（`<img>` 发不了请求头）
    pub token: Option<String>,
}

/// `GET /api/play/snapshot/list?keys=a_b,c_d` —— 批量查"哪些通道已经有缩略图"。
///
/// 返回 `{ "a_b": "/api/play/snapshot/a/b?token=...&v=<mtime>" }`，
/// 只包含**已落盘**的通道。前端列表页一次请求就能把整页缩略图铺上，
/// 不用为每个通道单独发一次请求。
///
/// 鉴权靠外层 `auth_middleware`（axios 会带 `access-token` 头）。
#[utoipa::path(
    get,
    path = "/api/play/snapshot/list",
    tag = "live",
    operation_id = "device_query_list_snapshots",
    params(SnapshotListQuery),
    responses(
        (status = 200, description = "已落盘的通道 ID → 图片 URL（带 mtime 版本号）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "34020000001320000001_34020000001310000001":
                 "/api/play/snapshot/34020000001320000001/34020000001310000001?token=xxx&v=1700000000"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn list_snapshots(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<SnapshotListQuery>,
) -> impl IntoResponse {
    let dir = state.config.server.effective_snapshot_dir();
    // token 直接用调用方自己的（拿不到就留空，前端会自己补）
    let token = q
        .token
        .clone()
        .or_else(|| crate::auth::extract_token_from_headers(&headers))
        .unwrap_or_default();

    let mut out = serde_json::Map::new();
    if let Some(ref keys) = q.keys {
        for key in keys.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            // key = `{device_id}_{channel_id}`：按**第一个**下划线切分，
            // 这样即使 channel_id 里带下划线也能正确还原。
            let Some((device_id, channel_id)) = key.split_once('_') else {
                continue;
            };
            if let Some((bytes, version)) = load_snapshot(&dir, device_id, channel_id) {
                // 极端情况下读到 0 字节文件（load_snapshot 已挡，双保险）
                if bytes.is_empty() {
                    continue;
                }
                let url = if token.is_empty() {
                    format!(
                        "/api/play/snapshot/{}/{}?v={}",
                        device_id, channel_id, version
                    )
                } else {
                    format!(
                        "/api/play/snapshot/{}/{}?token={}&v={}",
                        device_id, channel_id, token, version
                    )
                };
                out.insert(key.to_string(), serde_json::Value::String(url));
            }
        }
    }

    Json(ApiResult::success(serde_json::Value::Object(out))).into_response()
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct TimedSnapshotListQuery {
    /// 设备国标 ID（必填）
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    /// 通道国标 ID（必填）
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
    /// 哪一天的截图，`YYYY-MM-DD`（本地时间）；缺省为今天
    pub date: Option<String>,
    /// 调用方 JWT —— 会原样拼进返回的图片 URL（`<img>` 发不了请求头）
    pub token: Option<String>,
}

/// 解析 `date` 参数：缺省是今天；格式不严格（如 `2026-12-2`）一律拒绝，
/// 页面传什么就认什么，不做「猜」。
fn parse_snapshot_date(text: Option<&str>) -> Result<chrono::NaiveDate, &'static str> {
    match text.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(chrono::Local::now().date_naive()),
        Some(text) => chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .ok()
            .filter(|date| date.format("%Y-%m-%d").to_string() == text)
            .ok_or("date 必须是 YYYY-MM-DD"),
    }
}

/// `GET /api/play/snapshot/timed/list?deviceId=&channelId=&date=` —— 录像计划的
/// 定时截图按天列出。
///
/// 返回 `{ date, list: [{ time: "HH:mm:ss", url }] }`，按时刻升序；`url` 指向
/// [`get_timed_snapshot_file`]。某天没有截图时 `list` 是空数组，不是 404。
/// 鉴权靠外层 `auth_middleware`（axios 会带 `access-token` 头）。
#[utoipa::path(
    get,
    path = "/api/play/snapshot/timed/list",
    tag = "live",
    operation_id = "device_query_list_timed_snapshots",
    params(TimedSnapshotListQuery),
    responses(
        (status = 200, description = "某通道某天的定时截图（按时刻升序）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","channelId":"34020000001310000001",
             "date":"2026-12-02",
             "list":[{"time":"10:00:03",
                      "url":"/api/play/snapshot/timed/34020000001320000001/34020000001310000001/20261202100003?token=xxx"}]
         }})),
        (status = 400, description = "缺 deviceId / channelId，或 date 不是 YYYY-MM-DD"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn list_timed_snapshots(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<TimedSnapshotListQuery>,
) -> Response {
    fn present(s: &Option<String>) -> Option<&str> {
        s.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    let (Some(device_id), Some(channel_id)) = (present(&q.device_id), present(&q.channel_id))
    else {
        return snap_error(StatusCode::BAD_REQUEST, "缺少 deviceId 或 channelId");
    };
    let date = match parse_snapshot_date(q.date.as_deref()) {
        Ok(date) => date,
        Err(msg) => return snap_error(StatusCode::BAD_REQUEST, msg),
    };
    let dir = state.config.server.effective_snapshot_dir();
    let listed = match crate::timed_snapshot::list_day(&dir, device_id, channel_id, date) {
        Ok(listed) => listed,
        Err(e) => {
            return snap_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("读取截图目录失败: {}", e),
            )
        }
    };
    // token 直接用调用方自己的（拿不到就留空，前端会自己补）
    let token = q
        .token
        .clone()
        .or_else(|| crate::auth::extract_token_from_headers(&headers))
        .unwrap_or_default();
    let base = format!("/api/play/snapshot/timed/{}/{}", device_id, channel_id);
    let list: Vec<serde_json::Value> = listed
        .iter()
        .map(|snap| {
            let stamp = snap.stamp();
            let url = if token.is_empty() {
                format!("{base}/{stamp}")
            } else {
                format!("{base}/{stamp}?token={token}")
            };
            serde_json::json!({ "time": snap.time.format("%H:%M:%S").to_string(), "url": url })
        })
        .collect();
    Json(ApiResult::success(serde_json::json!({
        "deviceId": device_id,
        "channelId": channel_id,
        "date": date.format("%Y-%m-%d").to_string(),
        "list": list,
    })))
    .into_response()
}

/// `GET /api/play/snapshot/timed/{device_id}/{channel_id}/{stamp}?token=<jwt>` ——
/// 读回一张定时截图（`stamp` 是 14 位本地时间 `YYYYMMDDHHMMSS`）。
///
/// 与 [`get_snapshot_file`] 一样注册在鉴权中间件之外（`<img src>` 带不了
/// `access-token` 头），鉴权走 `?token=`；因此省略 `security(...)`。
#[utoipa::path(
    get,
    path = "/api/play/snapshot/timed/{device_id}/{channel_id}/{stamp}",
    tag = "live",
    operation_id = "device_query_get_timed_snapshot_file",
    params(
        ("device_id" = String, Path, description = "设备国标 ID"),
        ("channel_id" = String, Path, description = "通道国标 ID"),
        ("stamp" = String, Path, description = "截图时刻，14 位本地时间 YYYYMMDDHHMMSS"),
        SnapImageQuery,
    ),
    responses(
        (status = 200, description = "JPEG 字节（`image/jpeg`）",
         content_type = "image/jpeg"),
        (status = 400, description = "时刻戳不是 14 位数字"),
        (status = 401, description = "缺少或失效的 ?token= JWT"),
        (status = 404, description = "这个时刻没有截图"),
    ),
)]
pub async fn get_timed_snapshot_file(
    State(state): State<AppState>,
    Query(q): Query<SnapImageQuery>,
    Path((device_id, channel_id, stamp)): Path<(String, String, String)>,
) -> Response {
    let Some(ref token) = q.token else {
        return snap_error(StatusCode::UNAUTHORIZED, "缺少 JWT（请用 ?token=）");
    };
    if let Err(e) = crate::ws::verify_ws_jwt(token, &state.config.jwt.secret) {
        return snap_error(StatusCode::UNAUTHORIZED, &format!("鉴权失败: {}", e));
    }
    if crate::timed_snapshot::parse_stamp(&stamp).is_none() {
        return snap_error(
            StatusCode::BAD_REQUEST,
            "时刻戳必须是 14 位数字 YYYYMMDDHHMMSS",
        );
    }
    let dir = state.config.server.effective_snapshot_dir();
    match crate::timed_snapshot::load(&dir, &device_id, &channel_id, &stamp) {
        Ok(Some(bytes)) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            // 文件名就是时刻，同一 URL 的内容不会再变 → 可以放心缓存
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=86400"),
            );
            resp.headers_mut().insert(
                header::ETAG,
                HeaderValue::from_str(&format!("\"{stamp}\""))
                    .unwrap_or_else(|_| HeaderValue::from_static("\"0\"")),
            );
            resp
        }
        Ok(None) => snap_error(StatusCode::NOT_FOUND, "这个时刻没有截图"),
        Err(e) => snap_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("读取截图失败: {}", e),
        ),
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct SnapImageQuery {
    /// 调用方 JWT（`?token=` 形式鉴权；`<img src>` 发不了请求头）
    pub token: Option<String>,
}

fn snap_error(status: StatusCode, msg: &str) -> Response {
    let body = serde_json::json!({ "code": -1, "msg": msg, "data": null }).to_string();
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

/// ============================================================================
/// 播放 URL
/// ============================================================================

/// GET /api/media/getPlayUrl
/// 获取播放地址
///
/// 给出一个通道的播放 URL（rtsp/rtmp/hls/flv/ws_flv/webrtc 之一）。
/// 调用前会先确认该流已在 ZLM 存在；不存在时明确报错，不会给前端一个永远转圈的 URL。
#[utoipa::path(
    get,
    path = "/api/media/getPlayUrl",
    tag = "live",
    operation_id = "device_query_get_play_url",
    params(
        ("deviceId" = String, Query, description = "设备国标 ID"),
        ("channelId" = String, Query, description = "通道国标 ID；缺省回落为 deviceId"),
        ("protocol" = String, Query, description = "协议：rtsp/rtmp/hls/flv/ws_flv/webrtc（默认 rtsp）"),
    ),
    responses(
        (status = 200, description = "URL 及配套端口",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","channelId":"34020000001310000001",
             "streamId":"34020000001320000001_34020000001310000001","app":"rtp",
             "url":"rtsp://192.168.1.10:554/rtp/34020000001320000001_34020000001310000001",
             "protocol":"rtsp","rtspPort":554,"rtmpPort":1935,"httpPort":8080
         }})),
        (status = 400, description = "不支持的 protocol"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn get_play_url(
    State(state): State<AppState>,
    Query(params): Query<serde_json::Value>,
) -> impl IntoResponse {
    let device_id = params
        .get("deviceId")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let channel_id = params
        .get("channelId")
        .and_then(|v| v.as_str())
        .unwrap_or(device_id);
    let protocol = params
        .get("protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("rtsp");

    let Some(ref zlm_client) = state.zlm_client else {
        return Json(ApiResult::<()>::error("ZLM not configured")).into_response();
    };

    let host = zlm_client.ip.as_str();
    let http_port = zlm_client.http_port;
    // 流 ID 与 /api/play/start 保持一致：`{deviceId}_{channelId}`，
    // 且 ZLM 的 RTP server 把流建在 **app = "rtp"** 下。
    let stream_id = format!("{}_{}", device_id, channel_id);
    let app = "rtp";

    // RTSP / RTMP 端口优先取该媒体服务器在库里的配置，取不到再用协议默认值。
    // 此前 RTSP URL 直接用了 **http_port**（8080），生成的是连不上的地址。
    let (rtsp_port, rtmp_port) = media_server_ports(&state, host).await;

    // 诚实性：这个接口只是"给出某个通道的播放地址"，它**不会**去拉起流。
    // 若流尚未建立（没人调用 /api/play/start），返回的地址其实是播不出来的 ——
    // 因此这里先向 ZLM 确认该流是否存在，不存在就明确报错并指路，
    // 而不是给前端一个永远转圈的 URL。
    match zlm_client
        .is_media_exist("rtsp", "__defaultVhost__", app, &stream_id)
        .await
    {
        Ok(false) => {
            return Json(ApiResult::<()>::error(format!(
                "流 {} 尚未建立：请先调用 /api/play/start/{}/{} 拉起实时流，再取播放地址",
                stream_id, device_id, channel_id
            )))
            .into_response();
        }
        Err(e) => {
            tracing::warn!("查询 ZLM 流是否存在失败（按已存在处理）: {}", e);
        }
        Ok(true) => {}
    }

    let url = match protocol {
        "rtsp" => format!("rtsp://{}:{}/{}/{}", host, rtsp_port, app, stream_id),
        "rtmp" => format!("rtmp://{}:{}/{}/{}", host, rtmp_port, app, stream_id),
        "hls" => format!(
            "http://{}:{}/{}/{}/hls.m3u8",
            host, http_port, app, stream_id
        ),
        "flv" => crate::zlm::address_builder::http_flv_url(&host, http_port, &app, &stream_id),
        "ws_flv" => crate::zlm::address_builder::ws_flv_url(&host, http_port, &app, &stream_id),
        "webrtc" => format!(
            "webrtc://{}:{}/index/api/webrtc?app={}&stream={}&type=play",
            host, http_port, app, stream_id
        ),
        other => {
            return Json(ApiResult::<()>::error(format!(
                "不支持的 protocol: {}（可选 rtsp/rtmp/hls/flv/ws_flv/webrtc）",
                other
            )))
            .into_response();
        }
    };

    Json(ApiResult::success(serde_json::json!({
        "deviceId": device_id,
        "channelId": channel_id,
        "streamId": stream_id,
        "app": app,
        "url": url,
        "protocol": protocol,
        "rtspPort": rtsp_port,
        "rtmpPort": rtmp_port,
        "httpPort": http_port,
    })))
    .into_response()
}

/// 取某台媒体服务器的 RTSP / RTMP 端口：按 IP 在库中匹配，取不到用协议默认值。
async fn media_server_ports(state: &AppState, host: &str) -> (u16, u16) {
    const DEFAULT_RTSP: u16 = 554;
    const DEFAULT_RTMP: u16 = 1935;
    match crate::db::media_server::list_media_servers(&state.pool).await {
        Ok(list) => {
            if let Some(row) = list.into_iter().find(|m| m.ip.as_deref() == Some(host)) {
                let rtsp = row
                    .rtsp_port
                    .and_then(|p| u16::try_from(p).ok())
                    .unwrap_or(DEFAULT_RTSP);
                let rtmp = row
                    .rtmp_port
                    .and_then(|p| u16::try_from(p).ok())
                    .unwrap_or(DEFAULT_RTMP);
                return (rtsp, rtmp);
            }
        }
        Err(e) => tracing::warn!("读取媒体服务器端口配置失败: {}", e),
    }
    (DEFAULT_RTSP, DEFAULT_RTMP)
}

/// GET /api/media/stream_info_by_app_and_stream
/// 获取流信息
///
/// 按 app + stream 查 ZLM 上的流详情（`getMediaList` 透传）。
#[utoipa::path(
    get,
    path = "/api/media/stream_info_by_app_and_stream",
    tag = "live",
    operation_id = "device_query_stream_info",
    params(
        ("app" = String, Query, description = "ZLM app（默认 `live`）"),
        ("stream" = String, Query, description = "流 ID（必填）"),
    ),
    responses(
        (status = 200, description = "匹配到的流列表 + 总数",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "app":"rtp","stream":"34020000001320000001_34020000001310000001",
             "count":1,"streams":[{"app":"rtp","stream":"...","readerCount":3}]
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn stream_info(
    State(state): State<AppState>,
    Query(params): Query<serde_json::Value>,
) -> impl IntoResponse {
    let app = params.get("app").and_then(|v| v.as_str()).unwrap_or("live");
    let stream = params
        .get("stream")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    if let Some(ref zlm_client) = state.zlm_client {
        match zlm_client
            .get_media_list(None, Some(app), Some(stream))
            .await
        {
            Ok(list) => {
                return Json(ApiResult::success(serde_json::json!({
                    "app": app,
                    "stream": stream,
                    "count": list.len(),
                    "streams": list,
                })))
                .into_response();
            }
            Err(e) => {
                return Json(ApiResult::<()>::error(format!("ZLM error: {}", e))).into_response();
            }
        }
    }

    Json(ApiResult::<()>::error("ZLM not configured")).into_response()
}
// ============================================================================
// 设备查询兼容入口
//
// 这里用的是混合风格（部分路径参数、部分查询参数），与本平台早期的
// `/api/device/query/info/{id}` 形式不同。以下兼容路径接上这套路径/参数风格，
// 复用同一批真实实现（同样是"注册 pending → 发 SIP → 等应答"）。
// ============================================================================

/// `GET /api/device/query/info?deviceId=` → 同 `device_info`（路径参数版）。
///
/// 兼容入口：与 `/api/device/query/info/{device_id}` 行为一致，调用同一函数。
#[utoipa::path(
    get,
    path = "/api/device/query/info",
    tag = "device",
    operation_id = "device_query_info_query",
    params(DeviceIdQuery),
    responses(
        (status = 200, description = "同 `device_info`（live/cache）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","sn":1700000000000_i64,
             "data":{"deviceName":"前门"},"source":"live"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_info_query(
    State(state): State<AppState>,
    Query(q): Query<DeviceIdQuery>,
) -> impl IntoResponse {
    device_info(State(state), Path(q.device_id.unwrap_or_default())).await
}

/// `GET /api/device/query/devices/{device_id}/status` → 同 `device_status`。
///
/// 兼容入口：与 `/api/device/query/status/{device_id}` 行为一致。
#[utoipa::path(
    get,
    path = "/api/device/query/devices/{device_id}/status",
    tag = "device",
    operation_id = "device_query_status_path",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "同 `device_status`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","sn":1700000000000_i64,
             "data":{"online":"ON","status":"NORMAL"},"source":"live"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_status_path(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> impl IntoResponse {
    device_status(State(state), Path(device_id)).await
}

/// `GET /api/device/query/{deviceId}/sync_status` → 同 `device_stub::sync_status`。
///
/// 兼容入口：把路径参数装成 `SyncStatusQuery` 再调原函数。
#[utoipa::path(
    get,
    path = "/api/device/query/{device_id}/sync_status",
    tag = "device",
    operation_id = "device_query_sync_status_path",
    params(("device_id" = String, Path, description = "设备国标 ID")),
    responses(
        (status = 200, description = "同 `device_stub::sync_status`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","status":"active",
             "activeSubscriptions":1,"online":true,"streamMode":"UDP",
             "syncIng":true,"total":4,"current":0,"errorMsg":null,"message":"正在同步设备目录"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn sync_status_path(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> impl IntoResponse {
    crate::handlers::device_stub::sync_status(
        State(state),
        Query(crate::handlers::device_stub::SyncStatusQuery {
            device_id: Some(device_id),
        }),
    )
    .await
}

/// `POST /api/device/query/snap/{deviceId}/{channelId}` → 同
/// `POST /api/play/snapshot/{d}/{c}`（立即抓帧刷新缩略图）。
///
/// 兼容入口：仅做透传。`/api/device/query/snap/{device_id}/{channel_id}` 同时接受
/// GET 和 POST（老前端用 GET、新前端用 POST；handler 本身忽略 method）。
#[utoipa::path(
    get,
    path = "/api/device/query/snap/{device_id}/{channel_id}",
    tag = "live",
    operation_id = "device_query_snap_path",
    params(
        ("device_id" = String, Path, description = "设备国标 ID"),
        ("channel_id" = String, Path, description = "通道国标 ID"),
    ),
    responses(
        (status = 200, description = "抓帧结果（新缩略图的 mtime 秒）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","channelId":"34020000001310000001",
             "version":1700000000_u64
         }})),
        (status = 502, description = "ZLM 抓帧失败 / 流尚未建立"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn snap_path(
    state: State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
) -> Response {
    capture_snapshot_now(state, Path((device_id, channel_id))).await
}

/// `GET /api/play/ssrc?deviceId=&channelId=` → 同 `/api/play/ssrc/{d}/{c}`。
///
/// 兼容入口：把查询参数装成 Path 再调原函数。
#[utoipa::path(
    get,
    path = "/api/play/ssrc",
    tag = "live",
    operation_id = "device_query_ssrc_query",
    params(DeviceChannelQuery),
    responses(
        (status = 200, description = "同 `get_ssrc`（返回当前活动直播的 SSRC）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","channelId":"34020000001310000001",
             "ssrc":"0200000001"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn ssrc_query(
    State(state): State<AppState>,
    Query(q): Query<DeviceChannelQuery>,
) -> impl IntoResponse {
    get_ssrc(
        State(state),
        Path((
            q.device_id.unwrap_or_default(),
            q.channel_id.unwrap_or_default(),
        )),
    )
    .await
}

/// `POST /api/play/snap?deviceId=&channelId=` → 同
/// `POST /api/play/snapshot/{d}/{c}`。
///
/// 兼容入口：把查询参数装成 Path 再调原函数。
/// `/api/play/snap` 同时接受 GET 和 POST（handler 本身忽略 method）。
#[utoipa::path(
    get,
    path = "/api/play/snap",
    tag = "live",
    operation_id = "device_query_snap_query",
    params(DeviceChannelQuery),
    responses(
        (status = 200, description = "抓帧结果",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","channelId":"34020000001310000001",
             "version":1700000000_u64
         }})),
        (status = 502, description = "ZLM 抓帧失败 / 流尚未建立"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn snap_query(state: State<AppState>, Query(q): Query<DeviceChannelQuery>) -> Response {
    capture_snapshot_now(
        state,
        Path((
            q.device_id.unwrap_or_default(),
            q.channel_id.unwrap_or_default(),
        )),
    )
    .await
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct DeviceIdQuery {
    /// 设备国标 ID
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct DeviceChannelQuery {
    /// 设备国标 ID
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    /// 通道国标 ID
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
}

/// `GET /api/device/query/channel/raw?id=` —— 国标通道编辑时的原始行回显。
///
/// 返回同源的通道行（含 gb_* 兼容字段）。
#[utoipa::path(
    get,
    path = "/api/device/query/channel/raw",
    tag = "device",
    operation_id = "device_query_channel_raw",
    params(ChannelRawQuery),
    responses(
        (status = 200, description = "通道原始行（找不到时 data=null）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "id":1,"deviceId":"34020000001320000001",
             "channelId":"34020000001310000001","name":"通道1","status":"ON"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_raw(
    State(state): State<AppState>,
    Query(q): Query<ChannelRawQuery>,
) -> impl IntoResponse {
    let Some(id) = q.id else {
        return Json(ApiResult::<serde_json::Value>::error("缺少 id 参数")).into_response();
    };
    match crate::db::device::get_channel_by_id(&state.pool, id).await {
        Ok(Some(ch)) => Json(ApiResult::success(
            crate::handlers::device_stub::channel_to_json(&ch),
        ))
        .into_response(),
        Ok(None) => Json(ApiResult::<serde_json::Value>::error(format!(
            "通道不存在: {id}"
        )))
        .into_response(),
        Err(e) => {
            tracing::error!("channel/raw 查询失败 id={}: {}", id, e);
            Json(ApiResult::<serde_json::Value>::error(format!(
                "查询通道失败: {e}"
            )))
            .into_response()
        }
    }
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct ChannelRawQuery {
    /// 通道库表 id（必填；接受字符串或数字）
    #[serde(default, deserialize_with = "crate::serde_flex::de_opt_i64")]
    pub id: Option<i64>,
}

/// `GET /api/device/query/alarm` —— **向设备查询当前报警**（不是 DB 历史列表）。
///
/// 支持全部过滤条件：报警级别区间 / 报警方式 / 报警类型 / 时间区间。
/// 通过 SIP Alarm 下发并等应答（15s）。
#[utoipa::path(
    get,
    path = "/api/device/query/alarm",
    tag = "alarm",
    operation_id = "device_query_alarm",
    params(DeviceAlarmQuery),
    responses(
        (status = 200, description = "设备当前报警（解析后的 alarms[] + 原始 xml）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{
             "deviceId":"34020000001320000001","sn":1700000000000_i64,
             "xml":"<Response>...</Response>",
             "alarms":[{"AlarmPriority":"1","AlarmMethod":"5","AlarmTime":"2026-09-13T07:00:00"}],
             "source":"live"
         }})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_alarm_query(
    State(state): State<AppState>,
    Query(q): Query<DeviceAlarmQuery>,
) -> impl IntoResponse {
    let device_id = q.device_id.clone().unwrap_or_default();
    if device_id.is_empty() {
        return Json(ApiResult::<serde_json::Value>::error("deviceId 必须存在")).into_response();
    }
    let Some(ref sip_server) = state.sip_server else {
        return Json(ApiResult::<serde_json::Value>::error(
            "SIP server not available",
        ))
        .into_response();
    };
    let server = &**sip_server;
    if !server.is_device_online(&device_id).await {
        return Json(ApiResult::<serde_json::Value>::error(format!(
            "设备不在线: {device_id}"
        )))
        .into_response();
    }

    let sn = crate::sip::server::next_sip_command_sn();
    let commander = server.device_commander();
    let (req, rx) = commander.register_alarm_query_with_receiver(&device_id, sn);
    if let Err(e) = server
        .send_alarm_query(
            &device_id,
            q.start_priority.as_deref(),
            q.end_priority.as_deref(),
            q.alarm_method.as_deref(),
            q.alarm_type.as_deref(),
            q.start_time.as_deref(),
            q.end_time.as_deref(),
            sn,
        )
        .await
    {
        commander.cancel_pending(&req);
        tracing::error!("报警查询下发失败 device={}: {}", device_id, e);
        return Json(ApiResult::<serde_json::Value>::error(format!(
            "下发报警查询失败: {e}"
        )))
        .into_response();
    }

    match commander.await_response(req, rx, 15).await {
        Ok(xml) => Json(ApiResult::success(serde_json::json!({
            "deviceId": device_id,
            "sn": sn,
            "xml": xml,
            "alarms": parse_alarm_list(&xml),
            "source": "live",
        })))
        .into_response(),
        Err(_) => Json(ApiResult::<serde_json::Value>::error(
            "设备未在 15 秒内应答报警查询",
        ))
        .into_response(),
    }
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct DeviceAlarmQuery {
    /// 设备国标 ID（必填）
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    /// 报警级别下限（GB/T 28181 A.2.4.4）
    #[serde(alias = "startPriority")]
    pub start_priority: Option<String>,
    /// 报警级别上限
    #[serde(alias = "endPriority")]
    pub end_priority: Option<String>,
    /// 报警方式
    #[serde(alias = "alarmMethod")]
    pub alarm_method: Option<String>,
    /// 报警类型
    #[serde(alias = "alarmType")]
    pub alarm_type: Option<String>,
    /// 起始时间（ISO8601 字符串）
    #[serde(alias = "startTime")]
    pub start_time: Option<String>,
    /// 截止时间（ISO8601 字符串）
    #[serde(alias = "endTime")]
    pub end_time: Option<String>,
}

/// 解析设备应答里的 `<AlarmList>` 各 `<Item>`（GB/T 28181 A.2.4.4）。
pub fn parse_alarm_list(xml: &str) -> Vec<serde_json::Value> {
    use crate::sip::gb28181::xml_parser::XmlParser;
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Item>") {
        let after = &rest[start + "<Item>".len()..];
        let Some(end) = after.find("</Item>") else {
            break;
        };
        let item = &after[..end];
        let mut obj = serde_json::Map::new();
        for tag in [
            "DeviceID",
            "AlarmPriority",
            "AlarmMethod",
            "AlarmTime",
            "AlarmDescription",
            "Longitude",
            "Latitude",
        ] {
            if let Some(v) = XmlParser::find_first_element(item, tag) {
                obj.insert(tag.to_string(), serde_json::Value::String(v));
            }
        }
        out.push(serde_json::Value::Object(obj));
        rest = &after[end + "</Item>".len()..];
    }
    out
}

#[cfg(test)]
mod compat_tests {
    use super::*;

    #[tokio::test]
    async fn offline_device_queries_do_not_invent_or_hide_database_errors() {
        use axum::{body::to_bytes, http::StatusCode};
        let state = crate::test_support::app_state().await;
        let unknown = device_status(State(state.clone()), Path("missing".into()))
            .await
            .into_response();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        if let crate::db::Pool::Sqlite(pool) = &state.pool {
            sqlx::query("INSERT INTO gb_device (device_id, on_line) VALUES ('device', 0)")
                .execute(pool)
                .await
                .unwrap();
        } else {
            panic!("expected SQLite");
        }
        let offline = device_status(State(state.clone()), Path("device".into()))
            .await
            .into_response();
        assert_eq!(offline.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(offline.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["data"]["source"], "cache");
        if let crate::db::Pool::Sqlite(pool) = &state.pool {
            sqlx::query("DROP TABLE gb_device")
                .execute(pool)
                .await
                .unwrap();
        }
        let status = device_status(State(state.clone()), Path("device".into()))
            .await
            .into_response();
        let info = device_info(State(state), Path("device".into()))
            .await
            .into_response();
        assert_eq!(status.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(info.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn ssrc_query_reads_active_live_session_without_allocating() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        use axum::body::to_bytes;
        let mut state = crate::test_support::app_state().await;
        let sip = std::sync::Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        state.sip_server = Some(sip.clone());
        let query = || get_ssrc(State(state.clone()), Path(("dev".into(), "ch".into())));
        let response = query().await.into_response();
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_ne!(body["code"], 0);
        assert_eq!(sip.ssrc_manager().active_count(), 0);
        let mut session = InviteSession::new(
            "call",
            "dev",
            "ch",
            StreamType::Play,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.status = InviteSessionStatus::Active;
        session.ssrc = Some("0123456789".into());
        sip.invite_session_manager().create(session).await;
        for _ in 0..3 {
            let response = query().await.into_response();
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(body["data"]["ssrc"], "0123456789");
        }
        assert_eq!(sip.ssrc_manager().active_count(), 0);
    }

    /// 设备应答里的 AlarmList 必须逐条解析出来。
    #[test]
    fn parse_alarm_list_extracts_items() {
        let xml = r#"<?xml version="1.0"?>
<Response>
<CmdType>Alarm</CmdType>
<SN>123</SN>
<DeviceID>34020000001320000001</DeviceID>
<AlarmList Num="2">
<Item>
<DeviceID>34020000001320000001</DeviceID>
<AlarmPriority>1</AlarmPriority>
<AlarmMethod>5</AlarmMethod>
<AlarmTime>2026-09-13T07:00:00</AlarmTime>
<AlarmDescription>移动侦测</AlarmDescription>
</Item>
<Item>
<AlarmPriority>2</AlarmPriority>
<AlarmMethod>2</AlarmMethod>
<AlarmTime>2026-09-13T07:01:00</AlarmTime>
</Item>
</AlarmList>
</Response>"#;
        let items = parse_alarm_list(xml);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0]["AlarmPriority"], "1");
        assert_eq!(items[0]["AlarmMethod"], "5");
        assert_eq!(items[0]["AlarmDescription"], "移动侦测");
        assert_eq!(items[1]["AlarmPriority"], "2");
        // 第二条没写 DeviceID，不应凭空造一个
        assert!(items[1].get("DeviceID").is_none(), "{:?}", items[1]);
    }

    #[test]
    fn parse_alarm_list_empty_is_empty() {
        assert!(parse_alarm_list("<Response></Response>").is_empty());
        assert!(parse_alarm_list("").is_empty());
    }

    /// 查询参数风格 DTO（camelCase + 数字型 id）都必须能反序列化。
    #[test]
    fn query_dtos_accept_frontend_shapes() {
        let q: DeviceIdQuery =
            serde_json::from_value(serde_json::json!({"deviceId": "d"})).unwrap();
        assert_eq!(q.device_id.as_deref(), Some("d"));

        let q: DeviceChannelQuery =
            serde_json::from_value(serde_json::json!({"deviceId": "d", "channelId": "c"})).unwrap();
        assert_eq!(q.device_id.as_deref(), Some("d"));
        assert_eq!(q.channel_id.as_deref(), Some("c"));

        let q: ChannelRawQuery = serde_json::from_value(serde_json::json!({"id": 7})).unwrap();
        assert_eq!(q.id, Some(7));
        let q: ChannelRawQuery = serde_json::from_value(serde_json::json!({"id": "7"})).unwrap();
        assert_eq!(q.id, Some(7));

        let q: DeviceAlarmQuery = serde_json::from_value(serde_json::json!({
            "deviceId": "d", "startPriority": "1", "endPriority": "4",
            "alarmMethod": "5", "alarmType": "1",
            "startTime": "2026-09-13T00:00:00", "endTime": "2026-09-13T23:59:59"
        }))
        .unwrap();
        assert_eq!(q.start_priority.as_deref(), Some("1"));
        assert_eq!(q.alarm_method.as_deref(), Some("5"));
        assert_eq!(q.end_time.as_deref(), Some("2026-09-13T23:59:59"));
    }
}

/// Query a channel through its owning registered device.
#[utoipa::path(
    get,
    path = "/api/device/query/devices/{device_id}/channels/{channel_id}/{query_type}",
    tag = "device",
    operation_id = "device_channel_live_query",
    params(
        ("device_id" = String, Path, description = "所属设备国标 ID"),
        ("channel_id" = String, Path, description = "通道国标 ID"),
        ("query_type" = String, Path, description = "info 或 status"),
    ),
    responses((status = 200, description = "通道实时查询结果"), (status = 401, description = "未鉴权")),
    security(("access_token" = [])),
)]
pub async fn channel_live_query(
    State(state): State<AppState>,
    Path((device_id, channel_id, query_type)): Path<(String, String, String)>,
) -> Result<Json<ApiResult<serde_json::Value>>, crate::error::AppError> {
    use crate::error::{AppError, ErrorCode};
    use crate::sip::gb28181::device_commander::{DeviceInfoResult, DeviceStatusResult};
    use crate::sip::gb28181::PendingCmdType;

    let kind = match query_type.as_str() {
        "info" => PendingCmdType::DeviceInfo,
        "status" => PendingCmdType::DeviceStatus,
        _ => {
            return Err(AppError::business(
                ErrorCode::Error400,
                "查询类型必须为 info 或 status",
            ))
        }
    };
    let channel = crate::db::device::get_channel_by_device_and_channel_id(
        &state.pool,
        &device_id,
        &channel_id,
    )
    .await?;
    if channel.as_ref().and_then(|c| c.gb_device_id.as_deref()) != Some(channel_id.as_str()) {
        return Err(AppError::business(
            ErrorCode::Error404,
            "设备下未找到该通道",
        ));
    }
    let server = state
        .sip_server
        .as_ref()
        .ok_or_else(|| AppError::business(ErrorCode::Error500, "SIP 服务不可用"))?;
    if !server.is_device_online(&device_id).await {
        return Err(AppError::business(ErrorCode::Error400, "所属设备不在线"));
    }
    let sn = crate::sip::server::next_sip_command_sn();
    let commander = server.device_commander();
    let (req, rx) =
        commander.register_channel_query_with_receiver(&device_id, &channel_id, sn, kind);
    let sent = match kind {
        PendingCmdType::DeviceInfo => {
            server
                .send_device_info_query_to(&device_id, &channel_id, sn)
                .await
        }
        PendingCmdType::DeviceStatus => {
            server
                .send_device_status_query_to(&device_id, &channel_id, sn)
                .await
        }
        _ => unreachable!(),
    };
    if let Err(err) = sent {
        commander.cancel_pending(&req);
        tracing::warn!("通道查询发送失败: {}", err);
        return Err(AppError::business(ErrorCode::Error500, "发送通道查询失败"));
    }
    let xml = commander
        .await_response(req, rx, 15)
        .await
        .map_err(|_| AppError::business(ErrorCode::Error408, "通道查询超时"))?;
    if crate::sip::gb28181::xml_parser::XmlParser::find_first_element(&xml, "Result").as_deref()
        != Some("OK")
    {
        return Err(AppError::business(
            ErrorCode::Error100,
            "设备未确认通道查询成功",
        ));
    }
    let data = match kind {
        PendingCmdType::DeviceInfo => match commander.parse_device_info(&xml) {
            DeviceInfoResult::Ok(info) => serde_json::to_value(info),
            _ => return Err(AppError::business(ErrorCode::Error500, "通道信息应答无效")),
        },
        PendingCmdType::DeviceStatus => match commander.parse_device_status(&xml) {
            DeviceStatusResult::Ok(status) => serde_json::to_value(status),
            _ => return Err(AppError::business(ErrorCode::Error500, "通道状态应答无效")),
        },
        _ => unreachable!(),
    }
    .map_err(|_| AppError::business(ErrorCode::Error500, "通道查询结果编码失败"))?;
    Ok(Json(ApiResult::success(serde_json::json!({
        "deviceId": device_id, "channelId": channel_id, "sn": sn, "source": "live", "data": data
    }))))
}

#[cfg(test)]
mod timed_snapshot_handler_tests {
    use super::*;
    use chrono::TimeZone;

    const DEV: &str = "34020000001320000001";
    const CH: &str = "34020000001310000001";

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gbserver-timed-snap-handler-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 截图目录指向临时目录的 AppState，外加一枚该配置签发的合法 JWT。
    async fn state_with(dir: std::path::PathBuf) -> (AppState, String) {
        let mut state = crate::test_support::app_state().await;
        let mut cfg = (*state.config).clone();
        cfg.server.snapshot_dir = Some(dir.to_string_lossy().to_string());
        let secret = cfg.jwt.secret.clone();
        state.config = std::sync::Arc::new(cfg);
        let token = crate::auth::JwtKeys::new(secret.as_bytes())
            .create_token("admin", 60)
            .unwrap();
        (state, token)
    }

    fn at(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> chrono::DateTime<chrono::Local> {
        chrono::Local.with_ymd_and_hms(y, m, d, h, mi, s).unwrap()
    }

    async fn body(resp: Response) -> Vec<u8> {
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    async fn list(state: AppState, token: Option<String>, date: Option<&str>) -> Response {
        let q = TimedSnapshotListQuery {
            device_id: Some(DEV.into()),
            channel_id: Some(CH.into()),
            date: date.map(str::to_string),
            token,
        };
        list_timed_snapshots(State(state), axum::http::HeaderMap::new(), Query(q)).await
    }

    #[tokio::test]
    async fn lists_a_day_in_time_order_and_serves_each_picture() {
        let dir = scratch("list");
        let (state, token) = state_with(dir.clone()).await;
        crate::timed_snapshot::save(&dir, DEV, CH, at(2026, 12, 2, 10, 5, 0), b"second").unwrap();
        crate::timed_snapshot::save(&dir, DEV, CH, at(2026, 12, 2, 10, 0, 3), b"first").unwrap();

        let resp = list(state.clone(), Some(token.clone()), Some("2026-12-02")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body(resp).await).unwrap();
        assert_eq!(json["code"], 0);
        let data = &json["data"];
        assert_eq!(data["date"], "2026-12-02");
        let items = data["list"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["time"], "10:00:03");
        assert_eq!(
            items[0]["url"],
            format!("/api/play/snapshot/timed/{DEV}/{CH}/20261202100003?token={token}")
        );
        assert_eq!(items[1]["time"], "10:05:00");

        // 列表里的 URL 能原样取回那张图
        let resp = get_timed_snapshot_file(
            State(state.clone()),
            Query(SnapImageQuery {
                token: Some(token.clone()),
            }),
            Path((DEV.into(), CH.into(), "20261202100003".into())),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/jpeg"
        );
        assert_eq!(body(resp).await, b"first");
    }

    #[tokio::test]
    async fn the_token_falls_back_to_the_caller_header() {
        let dir = scratch("header-token");
        let (state, token) = state_with(dir.clone()).await;
        crate::timed_snapshot::save(&dir, DEV, CH, at(2026, 12, 2, 10, 0, 3), b"x").unwrap();
        let q = TimedSnapshotListQuery {
            device_id: Some(DEV.into()),
            channel_id: Some(CH.into()),
            date: Some("2026-12-02".into()),
            token: None,
        };
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("access-token", token.parse().unwrap());
        let json: serde_json::Value = serde_json::from_slice(
            &body(list_timed_snapshots(State(state), headers, Query(q)).await).await,
        )
        .unwrap();
        assert_eq!(
            json["data"]["list"][0]["url"],
            format!("/api/play/snapshot/timed/{DEV}/{CH}/20261202100003?token={token}")
        );
    }

    #[tokio::test]
    async fn a_day_without_snapshots_is_an_empty_list_not_an_error() {
        let (state, token) = state_with(scratch("empty")).await;
        let resp = list(state, Some(token), Some("2026-12-02")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body(resp).await).unwrap();
        assert_eq!(json["data"]["list"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn malformed_list_requests_are_rejected() {
        let (state, token) = state_with(scratch("bad-list")).await;
        for date in ["2026-12-2", "abc", "2026/12/02"] {
            let resp = list(state.clone(), Some(token.clone()), Some(date)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "date={date}");
        }
        let q = TimedSnapshotListQuery {
            device_id: Some(" ".into()),
            channel_id: Some(CH.into()),
            date: None,
            token: Some(token.clone()),
        };
        let resp =
            list_timed_snapshots(State(state.clone()), axum::http::HeaderMap::new(), Query(q))
                .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "deviceId 只有空格等于没给"
        );
        let q = TimedSnapshotListQuery {
            device_id: Some(DEV.into()),
            channel_id: None,
            date: None,
            token: Some(token),
        };
        let resp = list_timed_snapshots(State(state), axum::http::HeaderMap::new(), Query(q)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "缺 channelId");
    }

    #[tokio::test]
    async fn the_picture_needs_a_valid_token_and_a_well_formed_stamp() {
        let dir = scratch("file-guard");
        let (state, token) = state_with(dir.clone()).await;
        crate::timed_snapshot::save(&dir, DEV, CH, at(2026, 12, 2, 10, 0, 3), b"x").unwrap();
        let stamp = "20261202100003".to_string();
        // `Path<T>` 没有 Clone：`.clone()` 会经 Deref 落到里面的元组上，每次重新构造
        let path = || axum::extract::Path((DEV.to_string(), CH.to_string(), stamp.clone()));

        let no_token = get_timed_snapshot_file(
            State(state.clone()),
            Query(SnapImageQuery { token: None }),
            path(),
        )
        .await;
        assert_eq!(no_token.status(), StatusCode::UNAUTHORIZED);

        let forged = crate::auth::JwtKeys::new(b"another-secret-another-secret-1234".as_slice())
            .create_token("admin", 60)
            .unwrap();
        let bad_token = get_timed_snapshot_file(
            State(state.clone()),
            Query(SnapImageQuery {
                token: Some(forged),
            }),
            path(),
        )
        .await;
        assert_eq!(
            bad_token.status(),
            StatusCode::UNAUTHORIZED,
            "别的密钥签的 token 不认"
        );

        for bad in [
            "2026120212000",
            "../20261202",
            "20261202/../../x",
            "abcdefghijklmn",
        ] {
            let resp = get_timed_snapshot_file(
                State(state.clone()),
                Query(SnapImageQuery {
                    token: Some(token.clone()),
                }),
                Path((DEV.to_string(), CH.to_string(), bad.to_string())),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "stamp={bad}");
        }

        let missing = get_timed_snapshot_file(
            State(state.clone()),
            Query(SnapImageQuery {
                token: Some(token.clone()),
            }),
            Path((
                DEV.to_string(),
                CH.to_string(),
                "20261202100400".to_string(),
            )),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND, "没抓过的时刻");
    }
}
