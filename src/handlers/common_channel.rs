//! 通用通道 API /api/common/channel，与前端 commonChannel.js 对应

use axum::{
    extract::{Query, State},
    Json,
};
use serde::Deserialize;

use crate::db::common_channel;
use crate::db::{
    count_common_channels, delete_channel_by_id, list_common_channels_paged, DeviceChannel,
};
use crate::error::{AppError, ErrorCode};
use crate::extract::JsonOrEnvelope;
use crate::response::ApiResult;
use crate::AppState;

pub(crate) async fn lookup_channel_and_send(
    state: &AppState,
    channel_id: i64,
    cmd_builder: impl FnOnce(&DeviceChannel) -> (String, String, String),
) -> Json<serde_json::Value> {
    match common_channel::get_by_id(&state.pool, channel_id).await {
        Ok(Some(ch)) => {
            let device_id = match &ch.device_id {
                Some(id) => id.clone(),
                None => return Json(serde_json::json!({ "code": 1, "msg": "通道无设备ID" })),
            };
            let gb_channel_id = ch.gb_device_id.clone().unwrap_or_default();
            let (cmd_type, body, success_msg) = cmd_builder(&ch);

            if let Some(ref sip_server) = state.sip_server {
                let server = &*sip_server;
                if let Some(device) = server.device_manager().get(&device_id).await {
                    if device.online && device.addr.is_some() {
                        match server
                            .send_device_control(&device_id, &gb_channel_id, &cmd_type, &body)
                            .await
                        {
                            Ok(_) => {
                                return Json(serde_json::json!({
                                    "code": 0,
                                    "msg": success_msg,
                                    "data": {
                                        "sipSent": true,
                                        "deviceResult": {"status": "sent"}
                                    }
                                }))
                            }
                            Err(e) => {
                                return Json(
                                    serde_json::json!({ "code": 1, "msg": format!("SIP发送失败: {}", e) }),
                                )
                            }
                        }
                    }
                }
            }
            Json(serde_json::json!({ "code": 1, "msg": "设备不在线或SIP未初始化" }))
        }
        Ok(None) => Json(serde_json::json!({ "code": 1, "msg": "通道不存在" })),
        Err(e) => Json(serde_json::json!({ "code": 1, "msg": format!("数据库错误: {}", e) })),
    }
}

/// 构造 `<Control>` 子元素（云台/镜头/预置位），与
/// `handlers::device_control` 共用同一实现
/// （`sip::gb28181::front_end_control`）。
///
/// 修正：此前这里与 `device_control` 各写一份 `05 01 00 00 00 ss FF`
/// 的 6 字节 PTZCmd，且聚焦/光圈/预置位一律用 `<PTZCmd>` ——
/// 与国标（8 字节 0xA5 起始 + 累加校验；聚焦/光圈用 `FICmd`；
/// 预置位用 `PresetCmd`+`PresetIndex`）不一致，真实设备无法识别。
fn build_ptz_xml(command: &str, h_speed: u8, _v_speed: u8, _z_speed: u8) -> String {
    front_end_element(command, h_speed, 0)
}

fn build_preset_xml(command: &str, preset_index: u32) -> String {
    front_end_element(command, 1, preset_index)
}

fn checked_preset_index(index: Option<i32>) -> Result<u32, Json<serde_json::Value>> {
    match index {
        Some(index @ 1..=255) => Ok(index as u32),
        _ => Err(Json(serde_json::json!({
            "code": 1,
            "msg": "预置位编号必须在 1-255 之间"
        }))),
    }
}

fn build_fi_xml(cmd_type: &str, command: &str, speed: u8) -> String {
    // 兼容旧的 (类型, on/off) 调用形式
    let cmd = match (cmd_type, command.to_lowercase().as_str()) {
        ("iris", "on" | "open") => "IRIS_IN",
        ("iris", _) => "IRIS_OUT",
        ("focus", "on" | "open") => "FOCUS_IN",
        ("focus", _) => "FOCUS_OUT",
        _ => return String::new(),
    };
    front_end_element(cmd, speed, 0)
}

/// 统一把动作名翻成国标元素（`PTZCmd` / `FICmd` / `PresetCmd`）。
fn front_end_element(command: &str, speed: u8, preset_index: u32) -> String {
    use crate::sip::gb28181::front_end_control::{build_ptz_cmd, control_element, PtzAction};
    // `control_element` 现在对云台/聚焦光圈/预置位统一返回 `PTZCmd` 的 8 字节指令串
    match control_element(command, speed, preset_index) {
        Some((_, v)) => format!(r#"<PTZCmd>{}</PTZCmd>"#, v),
        // 未知动作按"停止"下发，避免设备停在不可预期的状态
        None => format!(r#"<PTZCmd>{}</PTZCmd>"#, build_ptz_cmd(PtzAction::Stop, 0)),
    }
}

/// 通用前端指令（`/api/front-end/common/:cmd/:ch` 兼容路径）支持的指令名。
///
/// 只覆盖本模块已有明确 GB28181 控制语义与 XML 构造函数的子集；更细的控制
/// （预置位、巡航、扫描、雨刷速度等）请走 `/api/common/channel/front-end/*` 专用端点。
pub const SUPPORTED_FRONT_END_COMMANDS: &[&str] = &[
    "UP",
    "DOWN",
    "LEFT",
    "RIGHT",
    "ZOOM_IN",
    "ZOOM_OUT",
    "STOP",
    "FOCUS_IN",
    "FOCUS_OUT",
    "IRIS_IN",
    "IRIS_OUT",
    "WIPER_ON",
    "WIPER_OFF",
    "GUARD_SET",
    "GUARD_RESET",
];

/// 把通用前端指令名映射为 `(SIP 控制消息类型, XML 体)`；未知指令返回 `None`。
///
/// 抽出为纯函数便于单测覆盖全部受支持指令。
pub fn front_end_command_body(cmd_upper: &str) -> Option<(String, String)> {
    let body = match cmd_upper {
        // PTZ 平移/缩放/停止：复用既有 PTZCmd 构造（默认中等速度 0x40）
        "UP" | "DOWN" | "LEFT" | "RIGHT" | "ZOOM_IN" | "ZOOM_OUT" | "STOP" => {
            build_ptz_xml(cmd_upper, 0x40, 0x40, 0x40)
        }
        // 聚焦 / 光圈
        "FOCUS_IN" => build_fi_xml("focus", "on", 0x40),
        "FOCUS_OUT" => build_fi_xml("focus", "off", 0x40),
        "IRIS_IN" => build_fi_xml("iris", "on", 0x40),
        "IRIS_OUT" => build_fi_xml("iris", "off", 0x40),
        // 雨刷
        "WIPER_ON" => "<WiperCmd>Open</WiperCmd>".to_string(),
        "WIPER_OFF" => "<WiperCmd>Close</WiperCmd>".to_string(),
        // 布防 / 撤防
        "GUARD_SET" => "<GuardCmd>SetGuard</GuardCmd>".to_string(),
        "GUARD_RESET" => "<GuardCmd>ResetGuard</GuardCmd>".to_string(),
        _ => return None,
    };
    Some(("DeviceControl".to_string(), body))
}

// ========== 查询参数 ==========
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CommonChannelQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub query: Option<String>,
    pub online: Option<String>,
    #[serde(alias = "channelType")]
    pub channel_type: Option<String>,
    #[serde(alias = "hasRecordPlan")]
    pub has_record_plan: Option<String>,
    #[serde(alias = "civilCode")]
    pub civil_code: Option<String>,
    #[serde(alias = "parentDeviceId")]
    pub parent_device_id: Option<String>,
    #[serde(alias = "groupDeviceId")]
    pub group_device_id: Option<String>,
    pub id: Option<i64>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelIdQuery {
    /// 前端（含 legacy）发的都是 `id`；
    /// `channel_id` / `channelId` / `id` 三个名字都接受。
    #[serde(alias = "channelId", alias = "id")]
    pub channel_id: Option<i64>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ClearChannelBody {
    pub all: Option<bool>,
    pub channel_ids: Option<Vec<i64>>,
}

// ========== 通用通道列表 ==========
/// GET /api/common/channel/list
pub async fn channel_list(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(15).min(100);
    let online = match q.online.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let channel_type = q
        .channel_type
        .as_deref()
        .and_then(|s| s.parse::<i32>().ok());

    let list: Vec<DeviceChannel> = list_common_channels_paged(
        &state.pool,
        page,
        count,
        q.query.as_deref(),
        online,
        channel_type,
    )
    .await?;
    let total =
        count_common_channels(&state.pool, q.query.as_deref(), online, channel_type).await?;

    let rows: Vec<serde_json::Value> = list.iter().map(|c| channel_to_json(c)).collect();

    let data = serde_json::json!({
        "list": rows,
        "total": total,
    });
    Ok(Json(ApiResult::success(data)))
}

pub(crate) fn channel_to_json(c: &DeviceChannel) -> serde_json::Value {
    // 把 DeviceChannel 字段同时以 camelCase 和 gb_* 前缀输出,兼容
    // 前端 /channel、/device/channel、/commonChannel 等页面读取 `gbName` /
    // `gbDeviceId` / `gbStatus` / `gbLongitude` / `gbLatitude` 等历史命名。
    // Phase 5: 修复前端通道列表 / 地图信息窗显示空白的问题。
    serde_json::json!({
        "id": c.id,
        "deviceId": c.device_id,
        "name": c.name,
        "channelId": c.gb_device_id,
        "gbId": c.gb_device_id.clone().unwrap_or_default(),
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
fn ptz_type_text(ptz: Option<i32>) -> Option<String> {
    crate::handlers::device_stub::ptz_type_text(ptz)
}

/// GET /api/common/channel/one?id=
#[utoipa::path(
    get,
    path = "/api/common/channel/one",
    tag = "channel",
    operation_id = "common_channel_one",
    params(ChannelIdQuery),
    responses(
        (status = 200, description = "单个通道详情（字段兼容 camelCase + gb_*）；id 缺失或为 0 时 data=null",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"id":1,"deviceId":"34020000001320000001","channelId":"34020000001310000001","name":"前门"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_one(
    State(state): State<AppState>,
    Query(q): Query<ChannelIdQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id = q.channel_id.unwrap_or(0);
    if id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::Value::Null)));
    }
    let ch = common_channel::get_by_id(&state.pool, id).await?;
    let out = match ch {
        Some(c) => channel_to_json(&c),
        None => serde_json::Value::Null,
    };
    Ok(Json(ApiResult::success(out)))
}

/// GET /api/common/channel/industry/list
#[utoipa::path(
    get,
    path = "/api/common/channel/industry/list",
    tag = "channel",
    operation_id = "common_channel_industry_list",
    responses(
        (status = 200, description = "行业列表 `[{name,code,notes}]`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":[{"name":"危险化学品","code":"01","notes":""}]})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn industry_list() -> Json<ApiResult<Vec<serde_json::Value>>> {
    // 返回形状是 `{name, code, notes}`；
    // 前端按 `item.name` 显示、`item.code` 提交。此前返回 `{value,label}`，
    // 前端当成 string[] 用 → 下拉显示 "[object Object]"。
    let industries = vec![
        serde_json::json!({"name": "危险化学品", "code": "01", "notes": ""}),
        serde_json::json!({"name": "煤矿", "code": "02", "notes": ""}),
        serde_json::json!({"name": "非煤矿山", "code": "03", "notes": ""}),
        serde_json::json!({"name": "烟花爆竹", "code": "04", "notes": ""}),
        serde_json::json!({"name": "工贸", "code": "05", "notes": ""}),
        serde_json::json!({"name": "其他", "code": "99", "notes": ""}),
    ];
    Json(ApiResult::success(industries))
}

/// GET /api/common/channel/type/list
#[utoipa::path(
    get,
    path = "/api/common/channel/type/list",
    tag = "channel",
    operation_id = "common_channel_type_list",
    responses(
        (status = 200, description = "通道类型列表 `[{name,code}]`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":[{"name":"摄像机","code":"1"}]})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn type_list() -> Json<ApiResult<Vec<serde_json::Value>>> {
    // 类型项形状 = `{name, code, ownerName}`
    let types = vec![
        serde_json::json!({"name": "摄像机", "code": "1"}),
        serde_json::json!({"name": "半球", "code": "2"}),
        serde_json::json!({"name": "快球", "code": "3"}),
        serde_json::json!({"name": "云台", "code": "4"}),
        serde_json::json!({"name": "红外枪机", "code": "5"}),
        serde_json::json!({"name": "广播", "code": "6"}),
        serde_json::json!({"name": "报警", "code": "7"}),
        serde_json::json!({"name": "存储设备", "code": "8"}),
        serde_json::json!({"name": "移动设备", "code": "9"}),
        serde_json::json!({"name": "门禁", "code": "10"}),
        serde_json::json!({"name": "智能检测", "code": "11"}),
        serde_json::json!({"name": "安全监测", "code": "12"}),
    ];
    Json(ApiResult::success(types))
}

/// GET /api/common/channel/network/identification/list
#[utoipa::path(
    get,
    path = "/api/common/channel/network/identification/list",
    tag = "channel",
    operation_id = "common_channel_network_identification_list",
    responses(
        (status = 200, description = "网络标识列表 `[{name,code}]`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":[{"name":"IP","code":"IP"}]})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn network_identification_list() -> Json<ApiResult<Vec<serde_json::Value>>> {
    // 网络标识项形状 = `{name, code}`
    let list = vec![
        serde_json::json!({"name": "IP", "code": "IP"}),
        serde_json::json!({"name": "MAC", "code": "MAC"}),
        serde_json::json!({"name": "E1", "code": "E1"}),
        serde_json::json!({"name": "ADSL", "code": "ADSL"}),
    ];
    Json(ApiResult::success(list))
}

/// POST /api/common/channel/update
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChannelUpdateBody {
    pub id: Option<i64>,
    pub name: Option<String>,
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
    #[serde(alias = "civilCode")]
    pub civil_code: Option<String>,
    /// 父通道标识（国标父通道编号，**字符串**）。
    ///
    /// `gb_device_channel.parent_id` 是 VARCHAR 列；早先声明成 `Option<i64>`，
    /// postgres 上 `COALESCE(bigint, varchar)` 会直接让整个更新 500。
    #[serde(alias = "parentId")]
    pub parent_id: Option<String>,
    #[serde(alias = "businessGroup")]
    pub business_group: Option<String>,
    #[serde(alias = "ptzType")]
    pub ptz_type: Option<i32>,
    #[serde(alias = "customName")]
    pub custom_name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub owner: Option<String>,
    pub address: Option<String>,
    #[serde(alias = "streamIdentification")]
    pub stream_identification: Option<String>,
    #[serde(alias = "channelType")]
    pub channel_type: Option<i32>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/update",
    tag = "channel",
    operation_id = "common_channel_update",
    request_body = ChannelUpdateBody,
    responses(
        (status = 200, description = "更新成功",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 400, description = "缺少 id"),
        (status = 404, description = "通道不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelUpdateBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let id = body
        .id
        .ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    // 这里只做"必须传 id"，不额外要求"至少改了一个字段"（那会直接报错）；
    // 其余字段一律 COALESCE（None = 保持原值）。
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let fields = common_channel::ChannelWriteFields {
        device_id: "",
        // 只有客户端真的传了才覆盖（COALESCE），否则会把名称清空
        channel_id: body.channel_id.as_deref(),
        name: body.name.as_deref(),
        data_device_id: None,
        civil_code: body.civil_code.as_deref(),
        parent_id: body.parent_id.as_deref(),
        business_group: body.business_group.as_deref(),
        ptz_type: body.ptz_type,
        custom_name: body.custom_name.as_deref(),
        manufacturer: body.manufacturer.as_deref(),
        model: body.model.as_deref(),
        owner: body.owner.as_deref(),
        address: body.address.as_deref(),
        stream_identification: body.stream_identification.as_deref(),
        channel_type: body.channel_type,
    };
    // 命中 0 行 = 通道不存在 → 回 404。此前直接丢弃返回值、回 200「更新成功」，
    // 是**假成功**：前端弹「保存成功」，实际一行都没改。
    let affected = common_channel::update(&state.pool, id, &fields, &now).await?;
    crate::handlers::require_affected(affected, "通道", id)?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/common/channel/reset
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChannelResetBody {
    pub id: Option<i64>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/reset",
    tag = "channel",
    operation_id = "common_channel_reset",
    request_body = ChannelResetBody,
    responses(
        (status = 200, description = "重置成功",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 400, description = "缺少 id"),
        (status = 404, description = "通道不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_reset(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelResetBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let id = body
        .id
        .ok_or_else(|| AppError::business(ErrorCode::Error400, "缺少 id"))?;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // 命中 0 行 = 通道不存在 → 回 404（同 `channel_update`）。
    let affected = common_channel::reset(&state.pool, id, &now).await?;
    crate::handlers::require_affected(affected, "通道", id)?;
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/common/channel/add
///
/// 前端（`web/src/views/channel/EditDialog.vue`）发的是 camelCase；缺 alias 时
/// serde 静默丢字段 → `deviceId`/`channelId` 为空 → 400「必填」，
/// **新增通道 100% 不可用**。
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChannelAddBody {
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    pub name: Option<String>,
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
    #[serde(alias = "civilCode")]
    pub civil_code: Option<String>,
    /// 父通道标识（国标父通道编号，**字符串**）。
    ///
    /// `gb_device_channel.parent_id` 是 VARCHAR 列；早先声明成 `Option<i64>`，
    /// postgres 上 `COALESCE(bigint, varchar)` 会直接让整个更新 500。
    #[serde(alias = "parentId")]
    pub parent_id: Option<String>,
    #[serde(alias = "businessGroup")]
    pub business_group: Option<String>,
    #[serde(alias = "ptzType")]
    pub ptz_type: Option<i32>,
    #[serde(alias = "customName")]
    pub custom_name: Option<String>,
    // --- 编辑框里有、此前后端根本没有的列（改完静默丢失） ---
    /// 厂商（前端「行业」下拉绑定的就是它，字段名是 `manufacturer`）
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub owner: Option<String>,
    /// 安装地址
    pub address: Option<String>,
    #[serde(alias = "streamIdentification")]
    pub stream_identification: Option<String>,
    #[serde(alias = "channelType")]
    pub channel_type: Option<i32>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/add",
    tag = "channel",
    operation_id = "common_channel_add",
    request_body = ChannelAddBody,
    responses(
        (status = 200, description = "新增成功，返回新通道 `id`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"id":1,"message":"通道添加成功"}})),
        (status = 400, description = "deviceId / channelId 必填"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelAddBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let device_id = body.device_id.as_deref().unwrap_or("").trim();
    let channel_id = body.channel_id.as_deref().unwrap_or("").trim();
    let name = body.name.as_deref().unwrap_or("").trim();

    if device_id.is_empty() || channel_id.is_empty() {
        return Err(AppError::business(
            ErrorCode::Error400,
            "deviceId 和 channelId 必填",
        ));
    }

    // 手工新增的通道必须挂到父设备的自增主键上：录像计划的"按设备关联"
    // 与 `channel_ids_by_device_db_id` 都依赖 `data_device_id`。
    // 这里的方言差异**只有占位符**（pg 用 `$1`、其余用 `?`），不必分方言：
    // 一份 SQL 文本交给 `pool.sql()` 按运行期方言改写即可。
    let sql = state
        .pool
        .sql("SELECT id FROM gb_device WHERE device_id = ?");
    let data_device_id: Option<i32> = crate::dispatch!(&state.pool, |p| {
        sqlx::query_scalar::<_, i32>(&sql)
            .bind(device_id)
            .fetch_optional(p)
    })
    .unwrap_or(None);

    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let fields = common_channel::ChannelWriteFields {
        device_id,
        channel_id: Some(channel_id),
        name: Some(name),
        data_device_id,
        civil_code: body.civil_code.as_deref(),
        parent_id: body.parent_id.as_deref(),
        business_group: body.business_group.as_deref(),
        ptz_type: body.ptz_type,
        custom_name: body.custom_name.as_deref(),
        manufacturer: body.manufacturer.as_deref(),
        model: body.model.as_deref(),
        owner: body.owner.as_deref(),
        address: body.address.as_deref(),
        stream_identification: body.stream_identification.as_deref(),
        channel_type: body.channel_type,
    };
    let id = common_channel::add(&state.pool, &fields, &now).await?;

    Ok(Json(ApiResult::success(serde_json::json!({
        "id": id,
        "message": "通道添加成功"
    }))))
}

/// GET /api/common/channel/civilcode/list
#[utoipa::path(
    get,
    path = "/api/common/channel/civilcode/list",
    tag = "channel",
    operation_id = "common_channel_civilcode_list",
    params(CommonChannelQuery),
    responses(
        (status = 200, description = "按行政区划编码过滤的通道分页列表 `{list,total}`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"list":[],"total":0}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn civilcode_list(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(15).min(100);
    let online = match q.online.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let channel_type = q
        .channel_type
        .as_deref()
        .and_then(|s| s.parse::<i32>().ok());

    let list: Vec<DeviceChannel> = list_common_channels_paged(
        &state.pool,
        page,
        count,
        q.query.as_deref(),
        online,
        channel_type,
    )
    .await?;
    let total =
        count_common_channels(&state.pool, q.query.as_deref(), online, channel_type).await?;

    let rows: Vec<serde_json::Value> = list.iter().map(|c| channel_to_json(c)).collect();

    Ok(Json(ApiResult::success(serde_json::json!({
        "list": rows,
        "total": total,
    }))))
}

/// GET /api/common/channel/civilCode/unusual/list
#[utoipa::path(
    get,
    path = "/api/common/channel/civilCode/unusual/list",
    tag = "channel",
    operation_id = "common_channel_unusual_civilcode_list",
    params(CommonChannelQuery),
    responses(
        (status = 200, description = "civiCode 异常（空或非 6/8 位）的通道列表 `{list,total}`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"list":[],"total":0}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn unusual_civilcode_list(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    // 返回 civiCode 为空或异常的通道
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(15).min(100);

    let list: Vec<DeviceChannel> =
        common_channel::get_unusual_civilcode(&state.pool, page, count).await?;
    let total = common_channel::count_unusual_civilcode(&state.pool).await?;

    let rows: Vec<serde_json::Value> = list.iter().map(|c| channel_to_json(c)).collect();

    Ok(Json(ApiResult::success(serde_json::json!({
        "list": rows,
        "total": total,
    }))))
}

/// GET /api/common/channel/parent/unusual/list
#[utoipa::path(
    get,
    path = "/api/common/channel/parent/unusual/list",
    tag = "channel",
    operation_id = "common_channel_unusual_parent_list",
    params(CommonChannelQuery),
    responses(
        (status = 200, description = "parentId 异常的通道列表 `{list,total}`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"list":[],"total":0}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn unusual_parent_list(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(15).min(100);

    let list: Vec<DeviceChannel> =
        common_channel::get_unusual_parent(&state.pool, page, count).await?;
    let total = common_channel::count_unusual_parent(&state.pool).await?;

    let rows: Vec<serde_json::Value> = list.iter().map(|c| channel_to_json(c)).collect();

    Ok(Json(ApiResult::success(serde_json::json!({
        "list": rows,
        "total": total,
    }))))
}

/// POST /api/common/channel/civilCode/unusual/clear
#[utoipa::path(
    post,
    path = "/api/common/channel/civilCode/unusual/clear",
    tag = "channel",
    operation_id = "common_channel_clear_unusual_civilcode",
    request_body = ClearChannelBody,
    responses(
        (status = 200, description = "清空成功",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn clear_unusual_civilcode(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ClearChannelBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let channel_ids = body.channel_ids.unwrap_or_default();
    for id in channel_ids {
        common_channel::clear_unusual_civilcode(&state.pool, id).await?;
    }
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/common/channel/parent/unusual/clear
#[utoipa::path(
    post,
    path = "/api/common/channel/parent/unusual/clear",
    tag = "channel",
    operation_id = "common_channel_clear_unusual_parent",
    request_body = ClearChannelBody,
    responses(
        (status = 200, description = "清空成功",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn clear_unusual_parent(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ClearChannelBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let channel_ids = body.channel_ids.unwrap_or_default();
    for id in channel_ids {
        common_channel::clear_unusual_parent(&state.pool, id).await?;
    }
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/common/channel/parent/list
#[utoipa::path(
    get,
    path = "/api/common/channel/parent/list",
    tag = "channel",
    operation_id = "common_channel_parent_list",
    params(CommonChannelQuery),
    responses(
        (status = 200, description = "父通道（parentId 非空）分页列表 `{list,total}`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"list":[],"total":0}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn parent_list(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(15).min(100);
    let online = match q.online.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let channel_type = q
        .channel_type
        .as_deref()
        .and_then(|s| s.parse::<i32>().ok());

    let list: Vec<DeviceChannel> = common_channel::get_parent_channels(
        &state.pool,
        page,
        count,
        q.query.as_deref(),
        online,
        channel_type,
    )
    .await?;
    let total = common_channel::count_parent_channels(
        &state.pool,
        q.query.as_deref(),
        online,
        channel_type,
    )
    .await?;

    // Phase 6: 同步输出 camelCase + gb_* + ptzTypeText,前端
    // /channel/group、/channel/region 都读取这些字段。
    let rows: Vec<serde_json::Value> = list.iter().map(|c| channel_to_json(c)).collect();

    Ok(Json(ApiResult::success(serde_json::json!({
        "list": rows,
        "total": total,
    }))))
}

// ========== 通道与区域/分组关联 ==========
/// POST /api/common/channel/region/add
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChannelRegionBody {
    pub civil_code: Option<String>,
    pub channel_ids: Option<Vec<i64>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/region/add",
    tag = "channel",
    operation_id = "common_channel_region_add",
    request_body = ChannelRegionBody,
    responses(
        (status = 200, description = "把指定通道划入 `civilCode` 区域",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 400, description = "缺少 civilCode"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_region_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelRegionBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let civil_code = body.civil_code.as_deref().unwrap_or("").trim();
    if civil_code.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 civilCode"));
    }
    let channel_ids = body.channel_ids.unwrap_or_default();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut affected = 0u64;
    for id in channel_ids {
        affected += common_channel::update_civil_code(&state.pool, id, civil_code, &now).await?;
    }
    if affected == 0 {
        return Err(AppError::business(ErrorCode::Error404, "没有通道被更新"));
    }
    Ok(Json(ApiResult::success(
        serde_json::json!({ "affected": affected }),
    )))
}

/// POST /api/common/channel/region/delete
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChannelRegionDeleteBody {
    pub channel_ids: Option<Vec<i64>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/region/delete",
    tag = "channel",
    operation_id = "common_channel_region_delete",
    request_body = ChannelRegionDeleteBody,
    responses(
        (status = 200, description = "把指定通道从所属区域清空",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_region_delete(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelRegionDeleteBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let channel_ids = body.channel_ids.unwrap_or_default();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut affected = 0u64;
    for id in channel_ids {
        affected += common_channel::clear_civil_code(&state.pool, id, &now).await?;
    }
    if affected == 0 {
        return Err(AppError::business(ErrorCode::Error404, "没有通道被清空"));
    }
    Ok(Json(ApiResult::success(
        serde_json::json!({ "affected": affected }),
    )))
}

/// POST /api/common/channel/region/device/add
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DeviceRegionBody {
    pub civil_code: Option<String>,
    pub device_ids: Option<Vec<String>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/region/device/add",
    tag = "channel",
    operation_id = "common_channel_device_region_add",
    request_body = DeviceRegionBody,
    responses(
        (status = 200, description = "把指定设备（带通道）划入 `civilCode` 区域",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 400, description = "缺少 civilCode"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_region_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<DeviceRegionBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let civil_code = body.civil_code.as_deref().unwrap_or("").trim();
    if civil_code.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 civilCode"));
    }
    let device_ids = body.device_ids.unwrap_or_default();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut affected = 0u64;
    for device_id in device_ids {
        affected +=
            common_channel::update_device_civil_code(&state.pool, &device_id, civil_code, &now)
                .await?;
    }
    if affected == 0 {
        return Err(AppError::business(ErrorCode::Error404, "没有设备被更新"));
    }
    Ok(Json(ApiResult::success(
        serde_json::json!({ "affected": affected }),
    )))
}

/// POST /api/common/channel/region/device/delete
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DeviceRegionDeleteBody {
    pub device_ids: Option<Vec<String>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/region/device/delete",
    tag = "channel",
    operation_id = "common_channel_device_region_delete",
    request_body = DeviceRegionDeleteBody,
    responses(
        (status = 200, description = "把指定设备从所属区域清空",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_region_delete(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<DeviceRegionDeleteBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let device_ids = body.device_ids.unwrap_or_default();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut affected = 0u64;
    for device_id in device_ids {
        affected += common_channel::clear_device_civil_code(&state.pool, &device_id, &now).await?;
    }
    if affected == 0 {
        return Err(AppError::business(ErrorCode::Error404, "没有设备被清空"));
    }
    Ok(Json(ApiResult::success(
        serde_json::json!({ "affected": affected }),
    )))
}

/// POST /api/common/channel/group/add
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChannelGroupBody {
    pub parent_id: Option<i64>,
    pub business_group: Option<String>,
    pub channel_ids: Option<Vec<i64>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/group/add",
    tag = "channel",
    operation_id = "common_channel_group_add",
    request_body = ChannelGroupBody,
    responses(
        (status = 200, description = "把指定通道划入 `businessGroup` 业务分组",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_group_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelGroupBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let parent_id = body.parent_id.unwrap_or(0);
    let business_group = body.business_group.as_deref().unwrap_or("0");
    let channel_ids = body.channel_ids.unwrap_or_default();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut affected = 0u64;
    for id in channel_ids {
        affected +=
            common_channel::update_group(&state.pool, id, parent_id, business_group, &now).await?;
    }
    if affected == 0 {
        return Err(AppError::business(ErrorCode::Error404, "没有通道被更新"));
    }
    Ok(Json(ApiResult::success(
        serde_json::json!({ "affected": affected }),
    )))
}

/// POST /api/common/channel/group/delete
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChannelGroupDeleteBody {
    pub channel_ids: Option<Vec<i64>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/group/delete",
    tag = "channel",
    operation_id = "common_channel_group_delete",
    request_body = ChannelGroupDeleteBody,
    responses(
        (status = 200, description = "把指定通道从业务分组中清空",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_group_delete(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<ChannelGroupDeleteBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let channel_ids = body.channel_ids.unwrap_or_default();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut affected = 0u64;
    for id in channel_ids {
        affected += common_channel::clear_group(&state.pool, id, &now).await?;
    }
    if affected == 0 {
        return Err(AppError::business(ErrorCode::Error404, "没有通道被清空"));
    }
    Ok(Json(ApiResult::success(
        serde_json::json!({ "affected": affected }),
    )))
}

/// POST /api/common/channel/group/device/add
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DeviceGroupBody {
    pub parent_id: Option<i64>,
    pub business_group: Option<String>,
    pub device_ids: Option<Vec<String>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/group/device/add",
    tag = "channel",
    operation_id = "common_channel_device_group_add",
    request_body = DeviceGroupBody,
    responses(
        (status = 200, description = "把指定设备（带通道）划入 `businessGroup` 业务分组",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_group_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<DeviceGroupBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let parent_id = body.parent_id.unwrap_or(0);
    let business_group = body.business_group.as_deref().unwrap_or("0");
    let device_ids = body.device_ids.unwrap_or_default();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut affected = 0u64;
    for device_id in device_ids {
        affected += common_channel::update_device_group(
            &state.pool,
            &device_id,
            parent_id,
            business_group,
            &now,
        )
        .await?;
    }
    if affected == 0 {
        return Err(AppError::business(ErrorCode::Error404, "没有设备被更新"));
    }
    Ok(Json(ApiResult::success(
        serde_json::json!({ "affected": affected }),
    )))
}

/// POST /api/common/channel/group/device/delete
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DeviceGroupDeleteBody {
    pub device_ids: Option<Vec<String>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/group/device/delete",
    tag = "channel",
    operation_id = "common_channel_device_group_delete",
    request_body = DeviceGroupDeleteBody,
    responses(
        (status = 200, description = "把指定设备从业务分组中清空",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn device_group_delete(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<DeviceGroupDeleteBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let device_ids = body.device_ids.unwrap_or_default();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut affected = 0u64;
    for device_id in device_ids {
        affected += common_channel::clear_device_group(&state.pool, &device_id, &now).await?;
    }
    if affected == 0 {
        return Err(AppError::business(ErrorCode::Error404, "没有设备被清空"));
    }
    Ok(Json(ApiResult::success(
        serde_json::json!({ "affected": affected }),
    )))
}

/// GET /api/common/channel/play?channelId=
///
/// 真实点播：走 SIP INVITE + ZLM 收流（与 `/api/play/start` 同一条链路）。
///
/// 此前的实现是**伪造**的：拼一个 `rtsp://127.0.0.1:554/<通道主键>` 去
/// `addStreamProxy` —— 那个地址既不是 ZLM 的流也不是设备的地址，
/// 必然拿不到任何媒体，却会返回一组看起来正常的 playUrl/flvUrl。
#[utoipa::path(
    get,
    path = "/api/common/channel/play",
    tag = "live",
    operation_id = "common_channel_play",
    params(ChannelIdQuery),
    responses(
        (status = 200, description = "点播成功，返回 RTSP/FLV/WS-FLV/WebRTC/HLS 等播放地址",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"app":"rtp","stream":"..._...","playUrl":"rtsp://...","flvUrl":"http://.../live.flv","webrtc":"webrtc://...","hlsAvailable":false,"deviceId":"...","channelId":"...","hasAudio":true}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_play(
    State(state): State<AppState>,
    Query(q): Query<ChannelIdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let channel_id = match q.channel_id {
        Some(id) if id > 0 => id,
        _ => return Json(ApiResult::error("缺少 channelId")),
    };
    let ch = match common_channel::get_by_id(&state.pool, channel_id).await {
        Ok(Some(ch)) => ch,
        Ok(None) => return Json(ApiResult::error("通道不存在")),
        Err(e) => return Json(ApiResult::error(format!("数据库错误: {e}"))),
    };
    let device_id = ch.device_id.clone().unwrap_or_default();
    let gb_channel_id = ch.gb_device_id.clone().unwrap_or_default();
    if device_id.is_empty() || gb_channel_id.is_empty() {
        return Json(ApiResult::error("通道缺少设备ID或国标ID"));
    }
    let Some(sip_server) = state.sip_server.clone() else {
        return Json(ApiResult::error("SIP 服务未初始化"));
    };
    let Some(zlm_client) = state.zlm_client.clone() else {
        return Json(ApiResult::error("ZLM 未配置"));
    };

    let stream_id = match sip_server
        .start_live_stream(&device_id, &gb_channel_id, 15)
        .await
    {
        Ok(sid) => sid,
        Err(e) => return Json(ApiResult::error(format!("点播失败: {e}"))),
    };

    let ip = &zlm_client.ip;
    let http = zlm_client.http_port;
    // `hls` 只在 ZLM 真的有 hls 源时才给（RTP/PS 流通常没有），
    // 否则返回的是一个 404 地址，而前端优先用它。
    let (hls_available, (has_audio, audio_source)) = tokio::join!(
        zlm_client.has_schema_lossy("rtp", &stream_id, "hls"),
        crate::handlers::play::resolve_live_audio(
            &zlm_client,
            &stream_id,
            ch.has_audio.unwrap_or(false),
        )
    );
    let mut out = serde_json::json!({
        "app": "rtp",
        "stream": stream_id,
        "playUrl": format!("rtsp://{ip}:554/rtp/{stream_id}"),
        "flvUrl": crate::zlm::address_builder::http_flv_url(ip, http, "rtp", &stream_id),
        "wsUrl": crate::zlm::address_builder::ws_flv_url(ip, http, "rtp", &stream_id),
        "ws_flv": crate::zlm::address_builder::ws_flv_url(ip, http, "rtp", &stream_id),
        "webrtc": format!("webrtc://{ip}:{http}/index/api/webrtc?app=rtp&stream={stream_id}&type=play"),
        "hlsAvailable": hls_available,
        "deviceId": device_id,
        "channelId": gb_channel_id,
        "hasAudio": has_audio,
        "audioSource": audio_source,
    });
    if hls_available {
        out["hls"] = serde_json::json!(crate::zlm::address_builder::hls_url(
            ip, http, "rtp", &stream_id
        ));
    }
    Json(ApiResult::success(out))
}

/// GET /api/common/channel/play/stop?channelId=
///
/// 与 `/api/play/stop` 同一条清理链路：关 ZLM 收流 + 查会话发 BYE。
#[utoipa::path(
    get,
    path = "/api/common/channel/play/stop",
    tag = "live",
    operation_id = "common_channel_play_stop",
    params(ChannelIdQuery),
    responses(
        (status = 200, description = "停止点播结果 `{code,msg,data}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"success","data":{"callId":"...","stream":"..."}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_play_stop(
    State(state): State<AppState>,
    Query(q): Query<ChannelIdQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let channel_id = match q.channel_id {
        Some(id) if id > 0 => id,
        _ => return Json(ApiResult::error("缺少 channelId")),
    };
    let ch = match common_channel::get_by_id(&state.pool, channel_id).await {
        Ok(Some(ch)) => ch,
        Ok(None) => return Json(ApiResult::error("通道不存在")),
        Err(e) => return Json(ApiResult::error(format!("数据库错误: {e}"))),
    };
    let device_id = ch.device_id.clone().unwrap_or_default();
    let gb_channel_id = ch.gb_device_id.clone().unwrap_or_default();
    if device_id.is_empty() || gb_channel_id.is_empty() {
        return Json(ApiResult::error("通道缺少设备ID或国标ID"));
    }
    let stream_id = format!("{device_id}_{gb_channel_id}");

    // 1) 释放 ZLM 侧的收流端口与流
    if let Some((_, client)) = state.get_zlm_client_auto(None).await {
        let _ = client.close_rtp_server(&stream_id).await;
        let _ = client
            .close_streams(None, Some("rtp"), Some(&stream_id), true)
            .await;
    }
    // 2) 给设备发 BYE（不回 BYE 的设备会一直往已关闭的端口推流）
    if let Some(sip_server) = state.sip_server.clone() {
        match sip_server
            .send_session_bye_by_type(
                &device_id,
                &gb_channel_id,
                crate::sip::gb28181::invite_session::StreamType::Play,
            )
            .await
        {
            Ok(call_id) => {
                return Json(ApiResult::success(serde_json::json!({
                    "callId": call_id,
                    "stream": stream_id
                })))
            }
            Err(e) => tracing::warn!("channel_play_stop BYE 失败 {device_id}/{gb_channel_id}: {e}"),
        }
    }
    Json(ApiResult::success(
        serde_json::json!({ "stream": stream_id }),
    ))
}

/// GET /api/common/channel/map/list
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct MapChannelQuery {
    pub query: Option<String>,
    pub online: Option<String>,
    pub has_record_plan: Option<String>,
    pub channel_type: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/map/list",
    tag = "channel",
    operation_id = "common_channel_map_list",
    params(MapChannelQuery),
    responses(
        (status = 200, description = "地图打点用通道列表 `{list,total}`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"list":[],"total":0}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn map_channel_list(
    State(state): State<AppState>,
    Query(q): Query<MapChannelQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let online = match q.online.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let channel_type = q
        .channel_type
        .as_deref()
        .and_then(|s| s.parse::<i32>().ok());

    let list: Vec<DeviceChannel> =
        common_channel::get_channels_for_map(&state.pool, q.query.as_deref(), online, channel_type)
            .await?;

    let rows: Vec<serde_json::Value> = list
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "id": c.id,
                "deviceId": c.device_id,
                "name": c.name,
                "channelId": c.gb_device_id,
                "longitude": c.longitude,
                "latitude": c.latitude,
                "channelType": c.channel_type,
                "status": c.status,
            })
        })
        .collect();

    Ok(Json(ApiResult::success(serde_json::json!({
        "list": rows,
        "total": rows.len(),
    }))))
}

/// POST /api/common/channel/map/save-level
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct MapLevelBody {
    pub level: Option<i32>,
    pub channels: Option<Vec<i64>>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/map/save-level",
    tag = "channel",
    operation_id = "common_channel_map_save_level",
    request_body = MapLevelBody,
    responses(
        (status = 200, description = "更新地图层级",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 500, description = "更新失败"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn map_save_level(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<MapLevelBody>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let level = body.level.unwrap_or(0);
    let channels = body.channels.unwrap_or_default();

    if channels.is_empty() {
        return Ok(Json(ApiResult::<()>::success_empty()));
    }

    let result: sqlx::Result<u64> =
        common_channel::update_map_level(&state.pool, &channels, level).await;
    result
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("更新地图级别失败: {}", e)))?;

    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/common/channel/map/reset-level
#[utoipa::path(
    post,
    path = "/api/common/channel/map/reset-level",
    tag = "channel",
    operation_id = "common_channel_map_reset_level",
    responses(
        (status = 200, description = "重置所有通道的地图层级",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 500, description = "重置失败"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn map_reset_level(
    State(state): State<AppState>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let result: sqlx::Result<u64> = common_channel::reset_map_level(&state.pool).await;
    result
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("重置地图级别失败: {}", e)))?;

    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/common/channel/map/thin/clear?id=
/// 内部工具 — 按 feature 分发不同 SQL；sqlite 路径下部分参数仅在 cfg(postgres/mysql) 中使用
#[utoipa::path(
    get,
    path = "/api/common/channel/map/thin/clear",
    tag = "channel",
    operation_id = "common_channel_map_thin_clear",
    params(ChannelIdQuery),
    responses(
        (status = 200, description = "清除指定通道的稀化轨迹",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 500, description = "清除失败"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
#[allow(unused_variables)]
pub async fn map_thin_clear(
    State(state): State<AppState>,
    Query(q): Query<ChannelIdQuery>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let channel_id = q.channel_id.unwrap_or(0);
    if channel_id > 0 {
        // 只有占位符差异（pg `$1`、其余 `?`），一份 SQL 文本即可；
        // `dispatch_exec!` 的宏体必须是**未 await 的 future**，`?` 写在宏外面。
        let sql = state
            .pool
            .sql("UPDATE gb_device_channel SET geojson = NULL WHERE id = ?");
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(&sql).bind(channel_id).execute(p)
        })
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("清除稀化数据失败: {}", e)))?;
        tracing::info!("Cleared thinned geojson for channel {}", channel_id);
    }
    Ok(Json(ApiResult::<()>::success_empty()))
}

/// GET /api/common/channel/map/thin/progress?id=
#[utoipa::path(
    get,
    path = "/api/common/channel/map/thin/progress",
    tag = "channel",
    operation_id = "common_channel_map_thin_progress",
    params(ChannelIdQuery),
    responses(
        (status = 200, description = "稀化进度 0~100",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"progress":100}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn map_thin_progress(
    State(state): State<AppState>,
    Query(q): Query<ChannelIdQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let channel_id = q.channel_id.unwrap_or(0);
    if channel_id > 0 {
        let has_geojson: bool = crate::dispatch_dialect!(
            state.pool,
            |p| {
                sqlx::query_scalar(
                    "SELECT (geojson IS NOT NULL) FROM gb_device_channel WHERE id = $1",
                )
                .bind(channel_id)
                .fetch_optional(p)
                .await
                .ok()
                .flatten()
                .unwrap_or(false)
            },
            |p| {
                sqlx::query_scalar(
                    &state
                        .pool
                        .sql("SELECT (geojson IS NOT NULL) FROM gb_device_channel WHERE id = ?"),
                )
                .bind(channel_id)
                .fetch_optional(p)
                .await
                .ok()
                .flatten()
                .unwrap_or(false)
            },
            |p| {
                sqlx::query_scalar(
                    &state
                        .pool
                        .sql("SELECT (geojson IS NOT NULL) FROM gb_device_channel WHERE id = ?"),
                )
                .bind(channel_id)
                .fetch_optional(p)
                .await
                .ok()
                .flatten()
                .unwrap_or(false)
            },
        );

        let progress = if has_geojson { 100 } else { 0 };
        return Ok(Json(ApiResult::success(serde_json::json!({
            "progress": progress
        }))));
    }
    Ok(Json(ApiResult::success(serde_json::json!({
        "progress": 0
    }))))
}

/// GET /api/common/channel/map/thin/save?id=
/// Performs Douglas-Peucker thinning on the channel's position history and saves result
#[utoipa::path(
    get,
    path = "/api/common/channel/map/thin/save",
    tag = "channel",
    operation_id = "common_channel_map_thin_save",
    params(ChannelIdQuery),
    responses(
        (status = 200, description = "稀化落库成功",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 404, description = "通道不存在"),
        (status = 500, description = "稀化失败"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn map_thin_save(
    State(state): State<AppState>,
    Query(q): Query<ChannelIdQuery>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let channel_id = q.channel_id.unwrap_or(0);
    if channel_id <= 0 {
        return Ok(Json(ApiResult::<()>::success_empty()));
    }

    // Get channel's device_id and gb_device_id to look up position history
    let channel = common_channel::get_by_id(&state.pool, channel_id)
        .await
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("查询通道失败: {}", e)))?;

    let channel = match channel {
        Some(c) => c,
        None => return Ok(Json(ApiResult::<()>::success_empty())),
    };

    let device_id = match &channel.device_id {
        Some(id) if !id.is_empty() => id.clone(),
        _ => return Ok(Json(ApiResult::<()>::success_empty())),
    };

    // Get position history points
    #[derive(sqlx::FromRow)]
    struct PositionPoint {
        longitude: Option<f64>,
        latitude: Option<f64>,
    }

    let points: Vec<PositionPoint> = crate::dispatch_dialect!(
        state.pool,
        |p| {
            sqlx::query_as(
                    "SELECT longitude, latitude FROM gb_position_history WHERE device_id = $1 ORDER BY time",
                )
                .bind(&device_id)
                .fetch_all(p)
                .await
                .unwrap_or_default()
        },
        |p| {
            sqlx::query_as(
                    &state.pool.sql("SELECT longitude, latitude FROM gb_position_history WHERE device_id = ? ORDER BY time"),
                )
                .bind(&device_id)
                .fetch_all(p)
                .await
                .unwrap_or_default()
        },
        |p| {
            sqlx::query_as(
                    &state.pool.sql("SELECT longitude, latitude FROM gb_position_history WHERE device_id = ? ORDER BY time"),
                )
                .bind(&device_id)
                .fetch_all(p)
                .await
                .unwrap_or_default()
        },
    );

    if points.len() < 2 {
        return Ok(Json(ApiResult::<()>::success_empty()));
    }

    // Douglas-Peucker simplification with epsilon = 0.0001 degrees (~11m)
    let coords: Vec<(f64, f64)> = points
        .iter()
        .filter_map(|p| match (p.longitude, p.latitude) {
            (Some(lng), Some(lat)) if lng != 0.0 && lat != 0.0 => Some((lng, lat)),
            _ => None,
        })
        .collect();

    let simplified = douglas_peucker(&coords, 0.0001);

    // Build GeoJSON LineString
    let coord_arrays: Vec<Vec<f64>> = simplified
        .iter()
        .map(|(lng, lat)| vec![*lng, *lat])
        .collect();
    let geojson = serde_json::json!({
        "type": "Feature",
        "geometry": {
            "type": "LineString",
            "coordinates": coord_arrays
        },
        "properties": {
            "channelId": channel_id,
            "originalPoints": coords.len(),
            "simplifiedPoints": simplified.len()
        }
    });
    let geojson_str = serde_json::to_string(&geojson).unwrap_or_default();

    // Save to channel's geojson field
    // 修正：此前两条分支都用 `let _ =` 吞掉错误，稀化算了半天却可能根本没落库，
    // 接口仍返回成功。现在如实传播。
    //
    // 只有占位符差异（pg `$1/$2`、其余 `?`），一份 SQL 文本即可；
    // `dispatch_exec!` 的宏体必须是**未 await 的 future**，`?` 写在宏外面。
    let sql = state
        .pool
        .sql("UPDATE gb_device_channel SET geojson = ? WHERE id = ?");
    let affected = crate::dispatch_exec!(&state.pool, |p| {
        sqlx::query(&sql)
            .bind(&geojson_str)
            .bind(channel_id)
            .execute(p)
    })
    .map_err(|e| AppError::business(ErrorCode::Error500, format!("保存稀化数据失败: {}", e)))?
    .rows_affected();

    if affected == 0 {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("通道不存在: id={}", channel_id),
        ));
    }

    tracing::info!(
        "Map thin saved for channel {}: {} -> {} points",
        channel_id,
        coords.len(),
        simplified.len()
    );

    Ok(Json(ApiResult::<()>::success_empty()))
}

/// POST /api/common/channel/map/thin/draw
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct MapThinDrawBody {
    pub id: Option<i64>,
    pub geojson: Option<serde_json::Value>,
}

#[utoipa::path(
    post,
    path = "/api/common/channel/map/thin/draw",
    tag = "channel",
    operation_id = "common_channel_map_thin_draw",
    request_body = MapThinDrawBody,
    responses(
        (status = 200, description = "保存或回读 GeoJSON LineString（Feature）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"type":"Feature","geometry":{"type":"LineString","coordinates":[]},"properties":{}}})),
        (status = 404, description = "通道不存在"),
        (status = 500, description = "保存失败"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn map_thin_draw(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<MapThinDrawBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let channel_id = body.id.unwrap_or(0);
    if channel_id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "type": "Feature",
            "geometry": { "type": "LineString", "coordinates": [] },
            "properties": {}
        }))));
    }

    // If geojson provided in request, save it and return
    if let Some(ref geojson) = body.geojson {
        let geojson_str = serde_json::to_string(geojson).unwrap_or_default();
        // 修正：此前写入失败会被静默忽略，但仍把入参回显为“已保存”
        //
        // 只有占位符差异（pg `$1/$2`、其余 `?`），一份 SQL 文本即可；
        // `dispatch_exec!` 的宏体必须是**未 await 的 future**，`?` 写在宏外面。
        let sql = state
            .pool
            .sql("UPDATE gb_device_channel SET geojson = ? WHERE id = ?");
        let affected = crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(&sql)
                .bind(&geojson_str)
                .bind(channel_id)
                .execute(p)
        })
        .map_err(|e| AppError::business(ErrorCode::Error500, format!("保存绘制数据失败: {}", e)))?
        .rows_affected();
        if affected == 0 {
            return Err(AppError::business(
                ErrorCode::Error404,
                format!("通道不存在: id={}", channel_id),
            ));
        }
        return Ok(Json(ApiResult::success(geojson.clone())));
    }

    // Otherwise return stored thinned geojson
    #[derive(sqlx::FromRow)]
    struct GeojsonRow {
        geojson: Option<String>,
    }

    let row: Option<GeojsonRow> = crate::dispatch_dialect!(
        state.pool,
        |p| {
            sqlx::query_as("SELECT geojson FROM gb_device_channel WHERE id = $1")
                .bind(channel_id)
                .fetch_optional(p)
                .await
                .ok()
                .flatten()
        },
        |p| {
            sqlx::query_as(
                &state
                    .pool
                    .sql("SELECT geojson FROM gb_device_channel WHERE id = ?"),
            )
            .bind(channel_id)
            .fetch_optional(p)
            .await
            .ok()
            .flatten()
        },
        |p| {
            sqlx::query_as(
                &state
                    .pool
                    .sql("SELECT geojson FROM gb_device_channel WHERE id = ?"),
            )
            .bind(channel_id)
            .fetch_optional(p)
            .await
            .ok()
            .flatten()
        },
    );

    let geojson = row
        .and_then(|r| r.geojson)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| {
            serde_json::json!({
                "type": "Feature",
                "geometry": { "type": "LineString", "coordinates": [] },
                "properties": {}
            })
        });

    Ok(Json(ApiResult::success(geojson)))
}

/// Douglas-Peucker line simplification algorithm
fn douglas_peucker(points: &[(f64, f64)], epsilon: f64) -> Vec<(f64, f64)> {
    if points.len() <= 2 {
        return points.to_vec();
    }

    let first = points[0];
    let last = points[points.len() - 1];

    let mut max_dist = 0.0;
    let mut max_idx = 0;

    for (i, point) in points.iter().enumerate().skip(1).take(points.len() - 2) {
        let dist = perpendicular_distance(*point, first, last);
        if dist > max_dist {
            max_dist = dist;
            max_idx = i;
        }
    }

    if max_dist > epsilon {
        let mut left = douglas_peucker(&points[..=max_idx], epsilon);
        let right = douglas_peucker(&points[max_idx..], epsilon);
        left.pop();
        left.extend_from_slice(&right);
        left
    } else {
        vec![first, last]
    }
}

/// Calculate perpendicular distance from point to line defined by two endpoints
fn perpendicular_distance(point: (f64, f64), line_start: (f64, f64), line_end: (f64, f64)) -> f64 {
    let (px, py) = point;
    let (x1, y1) = line_start;
    let (x2, y2) = line_end;

    let dx = x2 - x1;
    let dy = y2 - y1;

    let line_len_sq = dx * dx + dy * dy;
    if line_len_sq == 0.0 {
        return ((px - x1).powi(2) + (py - y1).powi(2)).sqrt();
    }

    let t = ((px - x1) * dx + (py - y1) * dy) / line_len_sq;
    let t = t.clamp(0.0, 1.0);

    let proj_x = x1 + t * dx;
    let proj_y = y1 + t * dy;

    ((px - proj_x).powi(2) + (py - proj_y).powi(2)).sqrt()
}

/// GET /api/sy/camera/list/ids (测试接口)
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CameraListQuery {
    // 查询串通常是 camelCase（`deviceIds`）——没有别名时参数不会绑定，
    // 而 handler 会把"没绑定"当成"没传"返回空列表，调用方看到的是
    // "该设备下没有摄像机"，与真实原因（参数名不匹配）完全无关。
    #[serde(alias = "deviceIds", alias = "deviceId")]
    pub device_ids: Option<String>,
    pub geo_coord_sys: Option<String>,
    /// 用 `de_opt_bool`：原生 bool 在查询串里只认 `"true"`/`"false"`，
    /// 第三方传 `traditional=1` 会整个请求 422。详见 `serde_flex::de_opt_bool`。
    #[serde(default, deserialize_with = "crate::serde_flex::de_opt_bool")]
    pub traditional: Option<bool>,
}

/// GET /api/sy/camera/list/ids?deviceIds=a,b,c
///
/// 按设备编号返回该设备下的**真实通道**（名称 + 经纬度）。
///
/// 修正：此前**完全不查库**，对每个入参 deviceId 直接返回
/// `latitude: 39.9042, longitude: 116.4074, name: "Camera-<id>"` ——
/// 天安门坐标 + 编造名称，调用方拿到的是假数据却看不出任何异常。
#[utoipa::path(
    get,
    path = "/api/sy/camera/list/ids",
    tag = "channel",
    operation_id = "sy_camera_list_ids",
    params(CameraListQuery),
    responses(
        (status = 200, description = "按设备返回真实通道 `{list,total}`",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"list":[],"total":0}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn camera_list_ids(
    State(state): State<AppState>,
    Query(q): Query<CameraListQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let device_ids: Vec<String> = q
        .device_ids
        .as_ref()
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut result = Vec::new();
    for device_id in device_ids {
        let channels = crate::db::device::list_channels_for_device(&state.pool, &device_id).await?;
        for ch in channels {
            result.push(serde_json::json!({
                // 通道的业务标识优先用 gb_device_id（国标通道编号），
                // 缺失时退回表主键
                "deviceId": ch.gb_device_id.clone().unwrap_or_else(|| ch.id.to_string()),
                "parentDeviceId": device_id,
                "name": ch.name.clone().unwrap_or_default(),
                "longitude": ch.gb_longitude.or(ch.longitude),
                "latitude": ch.gb_latitude.or(ch.latitude),
                "status": ch.gb_status.clone().unwrap_or(ch.status.clone().unwrap_or_default()),
                "hasAudio": ch.has_audio.unwrap_or(false),
            }));
        }
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "list": result,
        "total": result.len()
    }))))
}

// ========== 前端控制 front-end (commonChannel.js 使用的 channelId 版本) ==========
/// GET /api/common/channel/front-end/ptz
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CommonChannelPtzQuery {
    pub channel_id: Option<i64>,
    pub command: Option<String>,
    pub pan_speed: Option<i32>,
    pub tilt_speed: Option<i32>,
    pub zoom_speed: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/ptz",
    tag = "control",
    operation_id = "common_channel_front_end_ptz",
    params(CommonChannelPtzQuery),
    responses(
        (status = 200, description = "云台命令发送状态 `{code,msg,data}`（非 ApiResult 信封）",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"PTZ控制命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_ptz(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelPtzQuery>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    use crate::sip::gb28181::front_end_control::{build_ptz_cmd, build_ptz_cmd_raw, PtzAction};

    let command = q.command.unwrap_or_default();
    let direction = match command.trim().to_ascii_uppercase().as_str() {
        "UP_LEFT" => Some(0x0A),
        "UP_RIGHT" => Some(0x09),
        "DOWN_LEFT" => Some(0x06),
        "DOWN_RIGHT" => Some(0x05),
        _ => None,
    };
    let action = PtzAction::parse(&command);
    let speeds = [q.pan_speed, q.tilt_speed, q.zoom_speed];
    if speeds
        .iter()
        .flatten()
        .any(|speed| !(0..=255).contains(speed))
    {
        return Json(serde_json::json!({ "code": 1, "msg": "云台速度必须在 0-255 之间" }));
    }
    let h_speed = q.pan_speed.unwrap_or(1) as u8;
    let v_speed = q.tilt_speed.or(q.pan_speed).unwrap_or(1) as u8;
    let z_speed = q.zoom_speed.or(q.pan_speed).unwrap_or(1) as u8;

    tracing::info!(
        "commonChannel PTZ: channel_id={}, cmd={}",
        channel_id,
        command
    );

    let wire_command = if let Some(code) = direction {
        build_ptz_cmd_raw(code, h_speed.max(1), v_speed.max(1), 0)
    } else if let Some(action) = action {
        let speed = match action {
            PtzAction::Up | PtzAction::Down => v_speed,
            PtzAction::ZoomIn | PtzAction::ZoomOut => z_speed,
            _ => h_speed,
        };
        build_ptz_cmd(action, speed)
    } else {
        return Json(serde_json::json!({ "code": 1, "msg": "不支持的云台命令" }));
    };
    let body = format!("<PTZCmd>{wire_command}</PTZCmd>");
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "PTZ控制命令已发送".to_string(),
        )
    })
    .await
}

#[cfg(all(test, feature = "sqlite"))]
mod ptz_validation_tests {
    use super::*;

    #[tokio::test]
    async fn common_channel_ptz_rejects_unknown_command_and_out_of_range_speed() {
        let state = crate::test_support::app_state().await;
        let invalid_command = front_end_ptz(
            State(state.clone()),
            Query(CommonChannelPtzQuery {
                channel_id: Some(1),
                command: Some("INVALID".into()),
                pan_speed: Some(1),
                tilt_speed: None,
                zoom_speed: None,
            }),
        )
        .await
        .0;
        assert_eq!(invalid_command["code"], 1);
        assert_eq!(invalid_command["msg"], "不支持的云台命令");

        let invalid_speed = front_end_ptz(
            State(state),
            Query(CommonChannelPtzQuery {
                channel_id: Some(1),
                command: Some("UP".into()),
                pan_speed: Some(256),
                tilt_speed: None,
                zoom_speed: None,
            }),
        )
        .await
        .0;
        assert_eq!(invalid_speed["code"], 1);
        assert_eq!(invalid_speed["msg"], "云台速度必须在 0-255 之间");
    }

    #[test]
    fn common_channel_fi_uses_requested_speed_and_preset_rejects_truncation() {
        assert_eq!(
            build_fi_xml("focus", "on", 40),
            "<PTZCmd>A50F01422800001F</PTZCmd>"
        );
        assert!(checked_preset_index(None).is_err());
        assert!(checked_preset_index(Some(0)).is_err());
        assert!(checked_preset_index(Some(-1)).is_err());
        assert!(checked_preset_index(Some(256)).is_err());
        assert_eq!(checked_preset_index(Some(255)).unwrap(), 255);
    }

    #[test]
    fn standard_sequences_reuse_the_shared_wire_encoding() {
        use crate::sip::gb28181::front_end_control::{
            build_scan_cmd, build_tour_cmd, ScanAction, TourAction,
        };

        assert_eq!(
            standard_cruise_xml("speed", 1, 2, 30, 0),
            Some(format!(
                "<PTZCmd>{}</PTZCmd>",
                build_tour_cmd(TourAction::SetSpeed, 1, 2, 30)
            ))
        );
        assert_eq!(
            standard_scan_xml("setLeft", 3, 0),
            Some(format!(
                "<PTZCmd>{}</PTZCmd>",
                build_scan_cmd(ScanAction::SetLeft, 3, 0)
            ))
        );
        assert!(standard_cruise_xml("time", 1, 2, 0, 65536).is_none());
        assert!(standard_scan_xml("start", -1, 0).is_none());
    }

    #[tokio::test]
    async fn common_channel_fi_and_preset_reject_invalid_parameters_before_lookup() {
        let state = crate::test_support::app_state().await;
        let iris = front_end_iris(
            State(state.clone()),
            Query(IrisQuery {
                channel_id: Some(1),
                command: Some("INVALID".into()),
                speed: Some(1),
            }),
        )
        .await
        .0;
        assert_eq!(iris["msg"], "不支持的光圈命令");

        let focus = front_end_focus(
            State(state.clone()),
            Query(FocusQuery {
                channel_id: Some(1),
                command: Some("on".into()),
                speed: Some(256),
            }),
        )
        .await
        .0;
        assert_eq!(focus["msg"], "聚焦速度必须在 1-255 之间");

        let preset = front_end_preset_call(
            State(state),
            Query(PresetCallQ {
                channel_id: Some(1),
                preset_id: Some(256),
            }),
        )
        .await
        .0;
        assert_eq!(preset["msg"], "预置位编号必须在 1-255 之间");
    }
}

/// GET /api/common/channel/front-end/auxiliary
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct AuxiliaryQuery {
    pub channel_id: Option<i64>,
    pub command: Option<String>,
    pub auxiliary_id: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/auxiliary",
    tag = "control",
    operation_id = "common_channel_front_end_auxiliary",
    params(AuxiliaryQuery),
    responses(
        (status = 200, description = "辅助开关命令下发",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"辅助开关控制命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_auxiliary(
    State(state): State<AppState>,
    Query(q): Query<AuxiliaryQuery>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let command = q.command.clone().unwrap_or_default();
    let aux_id = q.auxiliary_id.unwrap_or(0) as u32;
    let body = format!(
        r#"<AuxiliaryCmd><cmd>{}</cmd><index>{}</index></AuxiliaryCmd>"#,
        if command.to_lowercase() == "on" {
            "Set"
        } else {
            "Reset"
        },
        aux_id
    );
    tracing::info!(
        "commonChannel auxiliary: channel_id={}, cmd={}",
        channel_id,
        command
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "辅助开关控制命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/wiper
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CommonWiperQuery {
    pub channel_id: Option<i64>,
    pub command: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/wiper",
    tag = "control",
    operation_id = "common_channel_front_end_wiper",
    params(CommonWiperQuery),
    responses(
        (status = 200, description = "雨刷控制下发",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"雨刷控制命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_wiper(
    State(state): State<AppState>,
    Query(q): Query<CommonWiperQuery>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let command = q.command.clone().unwrap_or_default();
    let body = format!(
        r#"<WiperCmd>{}</WiperCmd>"#,
        if command.to_lowercase() == "on" {
            "Open"
        } else {
            "Close"
        }
    );
    tracing::info!(
        "commonChannel wiper: channel_id={}, cmd={}",
        channel_id,
        command
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "雨刷控制命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/fi/iris
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct IrisQuery {
    pub channel_id: Option<i64>,
    pub command: Option<String>,
    pub speed: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/fi/iris",
    tag = "control",
    operation_id = "common_channel_front_end_iris",
    params(IrisQuery),
    responses(
        (status = 200, description = "光圈控制下发",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"光圈控制命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_iris(
    State(state): State<AppState>,
    Query(q): Query<IrisQuery>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let command = q.command.clone().unwrap_or_default();
    if !matches!(
        command.to_ascii_lowercase().as_str(),
        "on" | "off" | "open" | "close"
    ) {
        return Json(serde_json::json!({ "code": 1, "msg": "不支持的光圈命令" }));
    }
    if q.speed.is_some_and(|speed| !(1..=255).contains(&speed)) {
        return Json(serde_json::json!({ "code": 1, "msg": "光圈速度必须在 1-255 之间" }));
    }
    let speed = q.speed.unwrap_or(1) as u8;
    let body = build_fi_xml("iris", &command, speed);
    tracing::info!(
        "commonChannel iris: channel_id={}, cmd={}",
        channel_id,
        command
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "光圈控制命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/fi/focus
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct FocusQuery {
    pub channel_id: Option<i64>,
    pub command: Option<String>,
    pub speed: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/fi/focus",
    tag = "control",
    operation_id = "common_channel_front_end_focus",
    params(FocusQuery),
    responses(
        (status = 200, description = "聚焦控制下发",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"聚焦控制命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_focus(
    State(state): State<AppState>,
    Query(q): Query<FocusQuery>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let command = q.command.clone().unwrap_or_default();
    if !matches!(
        command.to_ascii_lowercase().as_str(),
        "on" | "off" | "open" | "close"
    ) {
        return Json(serde_json::json!({ "code": 1, "msg": "不支持的聚焦命令" }));
    }
    if q.speed.is_some_and(|speed| !(1..=255).contains(&speed)) {
        return Json(serde_json::json!({ "code": 1, "msg": "聚焦速度必须在 1-255 之间" }));
    }
    let speed = q.speed.unwrap_or(1) as u8;
    let body = build_fi_xml("focus", &command, speed);
    tracing::info!(
        "commonChannel focus: channel_id={}, cmd={}",
        channel_id,
        command
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "聚焦控制命令已发送".to_string(),
        )
    })
    .await
}

// ========== 预置位 ==========
/// GET /api/common/channel/front-end/preset/query
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PresetQueryQ {
    pub channel_id: Option<i64>,
    pub wait_result: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/preset/query",
    tag = "control",
    operation_id = "common_channel_front_end_preset_query",
    params(PresetQueryQ),
    responses(
        (status = 200, description = "预置位查询命令下发",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"预置位查询命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_preset_query(
    State(state): State<AppState>,
    Query(q): Query<PresetQueryQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    tracing::info!("commonChannel preset query: channel_id={}", channel_id);
    if q.wait_result == Some(true) {
        let channel = match common_channel::get_by_id(&state.pool, channel_id).await {
            Ok(Some(channel)) => channel,
            Ok(None) => return Json(serde_json::json!({ "code": 1, "msg": "通道不存在" })),
            Err(error) => {
                tracing::error!(channel_id, %error, "读取预置位查询通道失败");
                return Json(serde_json::json!({ "code": 1, "msg": "读取通道失败" }));
            }
        };
        let (Some(device_id), Some(gb_id)) = (channel.device_id, channel.gb_device_id) else {
            return Json(serde_json::json!({ "code": 1, "msg": "缺少国标设备或通道标识" }));
        };
        let Json(result) = super::front_end::preset_query(
            State(state),
            axum::extract::Path((device_id, gb_id)),
            Query(super::front_end::PresetListQuery { timeout_secs: None }),
        )
        .await;
        return Json(serde_json::json!({
            "code": result["code"],
            "msg": result["msg"],
            "data": {
                "presets": result["data"],
                "sipSent": result["sipSent"],
                "deviceResult": result["deviceResult"]
            }
        }));
    }
    let body = r#"<PTZCmd Query="PresetList"/>"#.to_string();
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "预置位查询命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/preset/add
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PresetAddQ {
    pub channel_id: Option<i64>,
    pub preset_id: Option<i32>,
    pub preset_name: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/preset/add",
    tag = "control",
    operation_id = "common_channel_front_end_preset_add",
    params(PresetAddQ),
    responses(
        (status = 200, description = "预置位添加",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"预置位设置命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_preset_add(
    State(state): State<AppState>,
    Query(q): Query<PresetAddQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let preset_id = match checked_preset_index(q.preset_id) {
        Ok(index) => index,
        Err(response) => return response,
    };
    let body = build_preset_xml("SET_PRESET", preset_id);
    tracing::info!(
        "commonChannel preset add: channel_id={}, preset_id={}",
        channel_id,
        preset_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "预置位设置命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/preset/call
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PresetCallQ {
    pub channel_id: Option<i64>,
    pub preset_id: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/preset/call",
    tag = "control",
    operation_id = "common_channel_front_end_preset_call",
    params(PresetCallQ),
    responses(
        (status = 200, description = "预置位调用",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"预置位调用命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_preset_call(
    State(state): State<AppState>,
    Query(q): Query<PresetCallQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let preset_id = match checked_preset_index(q.preset_id) {
        Ok(index) => index,
        Err(response) => return response,
    };
    let body = build_preset_xml("GOTO_PRESET", preset_id);
    tracing::info!(
        "commonChannel preset call: channel_id={}, preset_id={}",
        channel_id,
        preset_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "预置位调用命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/preset/delete
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PresetDeleteQ {
    pub channel_id: Option<i64>,
    pub preset_id: Option<i32>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/preset/delete",
    tag = "control",
    operation_id = "common_channel_front_end_preset_delete",
    params(PresetDeleteQ),
    responses(
        (status = 200, description = "预置位删除",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"预置位删除命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_preset_delete(
    State(state): State<AppState>,
    Query(q): Query<PresetDeleteQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let preset_id = match checked_preset_index(q.preset_id) {
        Ok(index) => index,
        Err(response) => return response,
    };
    let body = build_preset_xml("CLEAR_PRESET", preset_id);
    tracing::info!(
        "commonChannel preset delete: channel_id={}, preset_id={}",
        channel_id,
        preset_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "预置位删除命令已发送".to_string(),
        )
    })
    .await
}

fn invalid_sequence_parameter() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "code": 1, "msg": "巡航或扫描参数超出报文允许范围" }))
}

fn standard_cruise_xml(
    action: &str,
    tour_id: i32,
    preset_id: i32,
    speed: i32,
    time: i32,
) -> Option<String> {
    Some(super::front_end::build_cruise_xml(
        action,
        u8::try_from(tour_id).ok()?.into(),
        u8::try_from(preset_id).ok()?.into(),
        u8::try_from(speed).ok()?,
        u16::try_from(time).ok()?.into(),
    ))
}

fn standard_scan_xml(action: &str, scan_id: i32, speed: i32) -> Option<String> {
    Some(super::front_end::build_scan_xml(
        action,
        u8::try_from(scan_id).ok()?.into(),
        u8::try_from(speed).ok()?,
    ))
}

// ========== 巡航 ==========
/// GET /api/common/channel/front-end/tour/point/add
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TourPointAddQ {
    pub channel_id: Option<i64>,
    pub tour_id: Option<i32>,
    pub preset_id: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/tour/point/add",
    tag = "control",
    operation_id = "common_channel_front_end_tour_point_add",
    params(TourPointAddQ),
    responses(
        (status = 200, description = "巡航点添加",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"巡航点添加命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_tour_point_add(
    State(state): State<AppState>,
    Query(q): Query<TourPointAddQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let tour_id = q.tour_id.unwrap_or(0);
    let preset_id = q.preset_id.unwrap_or(0);
    let body = if q.standard == Some(true) {
        match standard_cruise_xml("addPoint", tour_id, preset_id, 0, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(
            r#"<CruiseCmd id="{}" preset="{}" action="add" />"#,
            tour_id, preset_id
        )
    };
    tracing::info!(
        "commonChannel tour point add: channel_id={}, tour_id={}",
        channel_id,
        tour_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "巡航点添加命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/tour/point/delete
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TourPointDeleteQ {
    pub channel_id: Option<i64>,
    pub tour_id: Option<i32>,
    pub preset_id: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/tour/point/delete",
    tag = "control",
    operation_id = "common_channel_front_end_tour_point_delete",
    params(TourPointDeleteQ),
    responses(
        (status = 200, description = "巡航点删除",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"巡航点删除命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_tour_point_delete(
    State(state): State<AppState>,
    Query(q): Query<TourPointDeleteQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let tour_id = q.tour_id.unwrap_or(0);
    let preset_id = q.preset_id.unwrap_or(0);
    let body = if q.standard == Some(true) {
        match standard_cruise_xml("deletePoint", tour_id, preset_id, 0, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(
            r#"<CruiseCmd id="{}" preset="{}" action="delete" />"#,
            tour_id, preset_id
        )
    };
    tracing::info!(
        "commonChannel tour point delete: channel_id={}, tour_id={}",
        channel_id,
        tour_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "巡航点删除命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/tour/speed
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TourSpeedQ {
    pub channel_id: Option<i64>,
    pub tour_id: Option<i32>,
    pub preset_id: Option<i32>,
    pub speed: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/tour/speed",
    tag = "control",
    operation_id = "common_channel_front_end_tour_speed",
    params(TourSpeedQ),
    responses(
        (status = 200, description = "巡航速度设置",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"巡航速度设置命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_tour_speed(
    State(state): State<AppState>,
    Query(q): Query<TourSpeedQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let tour_id = q.tour_id.unwrap_or(0);
    let speed = q.speed.unwrap_or(1);
    let body = if q.standard == Some(true) {
        match standard_cruise_xml("speed", tour_id, q.preset_id.unwrap_or(0), speed, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<CruiseSpeed id="{}" speed="{}" />"#, tour_id, speed)
    };
    tracing::info!(
        "commonChannel tour speed: channel_id={}, tour_id={}",
        channel_id,
        tour_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "巡航速度设置命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/tour/time
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TourTimeQ {
    pub channel_id: Option<i64>,
    pub tour_id: Option<i32>,
    pub preset_id: Option<i32>,
    pub time: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/tour/time",
    tag = "control",
    operation_id = "common_channel_front_end_tour_time",
    params(TourTimeQ),
    responses(
        (status = 200, description = "巡航停留时间设置",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"巡航停留时间设置命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_tour_time(
    State(state): State<AppState>,
    Query(q): Query<TourTimeQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let tour_id = q.tour_id.unwrap_or(0);
    let time = q.time.unwrap_or(10);
    let body = if q.standard == Some(true) {
        match standard_cruise_xml("time", tour_id, q.preset_id.unwrap_or(0), 0, time) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<CruiseTime id="{}" time="{}" />"#, tour_id, time)
    };
    tracing::info!(
        "commonChannel tour time: channel_id={}, tour_id={}",
        channel_id,
        tour_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "巡航停留时间设置命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/tour/start
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TourStartQ {
    pub channel_id: Option<i64>,
    pub tour_id: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/tour/start",
    tag = "control",
    operation_id = "common_channel_front_end_tour_start",
    params(TourStartQ),
    responses(
        (status = 200, description = "巡航启动",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"巡航启动命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_tour_start(
    State(state): State<AppState>,
    Query(q): Query<TourStartQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let tour_id = q.tour_id.unwrap_or(0);
    let body = if q.standard == Some(true) {
        match standard_cruise_xml("start", tour_id, 0, 0, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<CruiseCmd id="{}" action="start" />"#, tour_id)
    };
    tracing::info!(
        "commonChannel tour start: channel_id={}, tour_id={}",
        channel_id,
        tour_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "巡航启动命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/tour/stop
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct TourStopQ {
    pub channel_id: Option<i64>,
    pub tour_id: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/tour/stop",
    tag = "control",
    operation_id = "common_channel_front_end_tour_stop",
    params(TourStopQ),
    responses(
        (status = 200, description = "巡航停止",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"巡航停止命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_tour_stop(
    State(state): State<AppState>,
    Query(q): Query<TourStopQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let tour_id = q.tour_id.unwrap_or(0);
    let body = if q.standard == Some(true) {
        match standard_cruise_xml("stop", tour_id, 0, 0, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<CruiseCmd id="{}" action="stop" />"#, tour_id)
    };
    tracing::info!(
        "commonChannel tour stop: channel_id={}, tour_id={}",
        channel_id,
        tour_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "巡航停止命令已发送".to_string(),
        )
    })
    .await
}

// ========== 扫描 ==========
/// GET /api/common/channel/front-end/scan/set/speed
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ScanSpeedQ {
    pub channel_id: Option<i64>,
    pub scan_id: Option<i32>,
    pub speed: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/scan/set/speed",
    tag = "control",
    operation_id = "common_channel_front_end_scan_set_speed",
    params(ScanSpeedQ),
    responses(
        (status = 200, description = "扫描速度设置",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"扫描速度设置命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_scan_set_speed(
    State(state): State<AppState>,
    Query(q): Query<ScanSpeedQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let scan_id = q.scan_id.unwrap_or(0);
    let speed = q.speed.unwrap_or(1);
    let body = if q.standard == Some(true) {
        match standard_scan_xml("setSpeed", scan_id, speed) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<ScanSpeed id="{}" speed="{}" />"#, scan_id, speed)
    };
    tracing::info!(
        "commonChannel scan speed: channel_id={}, scan_id={}",
        channel_id,
        scan_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "扫描速度设置命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/scan/set/left
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ScanLeftQ {
    pub channel_id: Option<i64>,
    pub scan_id: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/scan/set/left",
    tag = "control",
    operation_id = "common_channel_front_end_scan_set_left",
    params(ScanLeftQ),
    responses(
        (status = 200, description = "扫描左边界设置",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"扫描左边界设置命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_scan_set_left(
    State(state): State<AppState>,
    Query(q): Query<ScanLeftQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let scan_id = q.scan_id.unwrap_or(0);
    let body = if q.standard == Some(true) {
        match standard_scan_xml("setLeft", scan_id, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<ScanSet id="{}" type="left" />"#, scan_id)
    };
    tracing::info!(
        "commonChannel scan left: channel_id={}, scan_id={}",
        channel_id,
        scan_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "扫描左边界设置命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/scan/set/right
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ScanRightQ {
    pub channel_id: Option<i64>,
    pub scan_id: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/scan/set/right",
    tag = "control",
    operation_id = "common_channel_front_end_scan_set_right",
    params(ScanRightQ),
    responses(
        (status = 200, description = "扫描右边界设置",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"扫描右边界设置命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_scan_set_right(
    State(state): State<AppState>,
    Query(q): Query<ScanRightQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let scan_id = q.scan_id.unwrap_or(0);
    let body = if q.standard == Some(true) {
        match standard_scan_xml("setRight", scan_id, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<ScanSet id="{}" type="right" />"#, scan_id)
    };
    tracing::info!(
        "commonChannel scan right: channel_id={}, scan_id={}",
        channel_id,
        scan_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "扫描右边界设置命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/scan/start
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ScanStartQ {
    pub channel_id: Option<i64>,
    pub scan_id: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/scan/start",
    tag = "control",
    operation_id = "common_channel_front_end_scan_start",
    params(ScanStartQ),
    responses(
        (status = 200, description = "扫描启动",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"扫描启动命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_scan_start(
    State(state): State<AppState>,
    Query(q): Query<ScanStartQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let scan_id = q.scan_id.unwrap_or(0);
    let body = if q.standard == Some(true) {
        match standard_scan_xml("start", scan_id, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<ScanCmd id="{}" action="start" />"#, scan_id)
    };
    tracing::info!(
        "commonChannel scan start: channel_id={}, scan_id={}",
        channel_id,
        scan_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "扫描启动命令已发送".to_string(),
        )
    })
    .await
}

/// GET /api/common/channel/front-end/scan/stop
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ScanStopQ {
    pub channel_id: Option<i64>,
    pub scan_id: Option<i32>,
    /// Opt in to the shared 8-byte PTZ encoding for this command.
    pub standard: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/scan/stop",
    tag = "control",
    operation_id = "common_channel_front_end_scan_stop",
    params(ScanStopQ),
    responses(
        (status = 200, description = "扫描停止",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"扫描停止命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_scan_stop(
    State(state): State<AppState>,
    Query(q): Query<ScanStopQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let scan_id = q.scan_id.unwrap_or(0);
    let body = if q.standard == Some(true) {
        match standard_scan_xml("stop", scan_id, 0) {
            Some(xml) => xml,
            None => return invalid_sequence_parameter(),
        }
    } else {
        format!(r#"<ScanCmd id="{}" action="stop" />"#, scan_id)
    };
    tracing::info!(
        "commonChannel scan stop: channel_id={}, scan_id={}",
        channel_id,
        scan_id
    );
    lookup_channel_and_send(&state, channel_id, |_| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "扫描停止命令已发送".to_string(),
        )
    })
    .await
}

// ========== 通道回放 (commonChannel.js 使用的 channelId 版本) ==========
/// GET /api/common/channel/playback/query
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelPlaybackQueryQ {
    pub channel_id: Option<i64>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/playback/query",
    tag = "playback",
    operation_id = "common_channel_playback_query",
    params(ChannelPlaybackQueryQ),
    responses(
        (status = 200, description = "录像列表 `{code,msg,data}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"查询成功","data":[{"fileName":"...","filePath":"...","fileSize":1234,"startTime":"...","duration":60}]})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_playback_query(
    State(state): State<AppState>,
    Query(q): Query<ChannelPlaybackQueryQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let start_time = q.start_time.clone().unwrap_or_default();
    let end_time = q.end_time.clone().unwrap_or_default();
    tracing::info!(
        "commonChannel playback query: channel_id={}, {}-{}",
        channel_id,
        start_time,
        end_time
    );

    match common_channel::get_by_id(&state.pool, channel_id).await {
        Ok(Some(ch)) => {
            let device_id = ch.device_id.clone().unwrap_or_default();
            let gb_channel_id = ch.gb_device_id.clone().unwrap_or_default();
            tracing::info!(
                "Playback query for device={}, channel={}",
                device_id,
                gb_channel_id
            );

            if let Some(ref zlm_client) = state.zlm_client {
                match zlm_client
                    .get_mp4_record_file("rtp", &gb_channel_id, None, None, None)
                    .await
                {
                    Ok(list) => {
                        let filtered: Vec<serde_json::Value> = list
                            .into_iter()
                            .map(|r| {
                                serde_json::json!({
                                    "fileName": r.name,
                                    "filePath": r.file_path,
                                    "fileSize": r.size,
                                    "startTime": r.create_time,
                                    "duration": r.duration,
                                })
                            })
                            .collect();
                        return Json(serde_json::json!({
                            "code": 0,
                            "msg": "查询成功",
                            "data": filtered
                        }));
                    }
                    Err(e) => tracing::warn!("ZLM record query failed: {}", e),
                }
            }
            Json(serde_json::json!({ "code": 0, "msg": "查询成功", "data": [] }))
        }
        _ => Json(serde_json::json!({ "code": 1, "msg": "通道不存在" })),
    }
}

/// GET /api/common/channel/playback
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelPlaybackStartQ {
    pub channel_id: Option<i64>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/playback",
    tag = "playback",
    operation_id = "common_channel_playback_start",
    params(ChannelPlaybackStartQ),
    responses(
        (status = 200, description = "回放启动结果 `{code,msg,data:{streamId,...}}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"回放启动成功","data":{"streamId":"playback_..._...","deviceId":"34020000001320000001","channelId":"34020000001310000001","startTime":"2026-01-01 00:00:00","endTime":"2026-01-01 23:59:59"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_playback_start(
    State(state): State<AppState>,
    Query(q): Query<ChannelPlaybackStartQ>,
) -> Json<serde_json::Value> {
    let channel_id = q.channel_id.unwrap_or(0);
    let start_time = q.start_time.clone().unwrap_or_default();
    let end_time = q.end_time.clone().unwrap_or_default();
    tracing::info!(
        "commonChannel playback start: channel_id={}, {}-{}",
        channel_id,
        start_time,
        end_time
    );

    match common_channel::get_by_id(&state.pool, channel_id).await {
        Ok(Some(ch)) => {
            let device_id = match &ch.device_id {
                Some(id) => id.clone(),
                None => return Json(serde_json::json!({ "code": 1, "msg": "通道无设备ID" })),
            };
            let gb_channel_id = ch.gb_device_id.clone().unwrap_or_default();
            // 与 `/api/playback/start` 走同一条路径：先写恢复日志，等设备应答与媒体
            // 到达后才返回成功；流标识唯一，会话登记后可以停止。此前这里发的 INVITE
            // 不等结果、不登记会话，流标识每次相同，收流端口也不带所有权凭据。
            let start_time = if start_time.is_empty() {
                chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string()
            } else {
                start_time
            };
            let end_time = (!end_time.is_empty()).then_some(end_time);
            match crate::handlers::playback::start_playback_invite(
                &state,
                &device_id,
                &gb_channel_id,
                &start_time,
                end_time.as_deref(),
                "commonChannel/playback/start",
            )
            .await
            {
                Ok(payload) => Json(serde_json::json!({
                    "code": 0,
                    "msg": "回放启动成功",
                    "data": payload,
                })),
                Err(error) => {
                    let msg = match &error {
                        crate::error::AppError::Business(_, message) => message.clone(),
                        other => other.to_string(),
                    };
                    Json(serde_json::json!({ "code": 1, "msg": msg }))
                }
            }
        }
        Ok(None) => Json(serde_json::json!({ "code": 1, "msg": "通道不存在" })),
        Err(e) => Json(serde_json::json!({ "code": 1, "msg": format!("数据库错误: {}", e) })),
    }
}

// ─────────────────────── 回放控制（GB28181 PlayBackCtrl） ───────────────────────
//
// 2026-09-11：以下端点是 `/api/common/channel/playback/*` 兼容路径。
// 此前 pause / resume / seek / speed 四个端点只 `tracing::info!` 便返回成功
// （形参写成 `State(_state)`，故意不接收 state），属于「编造成功」；
// 现按 GB28181 PlayBackCtrl 规范真正下发 SIP，并同步本地回放会话状态。

/// 纯函数：从 `{prefix}_{deviceId}_{channelId}_{ts}` 解析设备/通道。
///
/// GB28181 回放流名形如 `playback_34020000001320000001_34020000001310000001_1700000000`。
fn parse_playback_stream_id(stream: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = stream.split('_').collect();
    if parts.len() >= 3 && !parts[1].is_empty() && !parts[2].is_empty() {
        Some((parts[1].to_string(), parts[2].to_string()))
    } else {
        None
    }
}

/// 解析回放控制的目标设备/通道。
///
/// 优先级：
/// 1. `playback_manager` 中登记的会话（权威 —— 含真实 `device_id` / `channel_id`）
/// 2. 从 stream 解析 `{prefix}_{deviceId}_{channelId}_{ts}` 形式
async fn resolve_playback_target(state: &AppState, stream: &str) -> Option<(String, String)> {
    if stream.is_empty() {
        return None;
    }
    if let Some(ref pm) = state.playback_manager {
        if let Some(session) = pm.get(stream).await {
            if !session.device_id.is_empty() && !session.channel_id.is_empty() {
                return Some((session.device_id, session.channel_id));
            }
        }
    }
    parse_playback_stream_id(stream)
}

/// 日期时间按 SDP 相同的解析规则转换为相对录像起点的秒数。
/// 数字和 HH:MM:SS 保持原有的相对秒数语义。
fn normalize_playback_seek(seek: &str, start: &str, end: Option<&str>) -> Result<String, String> {
    let seek = seek.trim();
    if !seek.contains('T') && !seek.contains(' ') && !seek.contains('/') {
        return Ok(seek.to_string());
    }
    use crate::sip::gb28181::sdp_builder::to_unix_seconds;
    let target = to_unix_seconds(seek).ok_or_else(|| "无效的回放定位时间".to_string())?;
    let start =
        to_unix_seconds(start).ok_or_else(|| "回放起始时间无效，无法计算定位偏移".to_string())?;
    if target < start {
        return Err("定位时间早于回放起始时间".to_string());
    }
    if let Some(end) = end.filter(|value| !value.trim().is_empty()) {
        let end = to_unix_seconds(end).ok_or_else(|| "回放结束时间无效".to_string())?;
        if target > end {
            return Err("定位时间晚于回放结束时间".to_string());
        }
    }
    target
        .checked_sub(start)
        .map(|offset| offset.to_string())
        .ok_or_else(|| "回放定位偏移超出范围".to_string())
}

/// 解析目标并下发 SIP `PlayBackCtrl`；成功返回 `(device_id, channel_id)`。
pub(crate) async fn dispatch_playback_control(
    state: &AppState,
    stream: &str,
    cmd: crate::sip::PlaybackControlCmd,
) -> Result<(String, String), String> {
    let session = state
        .playback_manager
        .as_ref()
        .ok_or_else(|| "回放会话管理器未启用".to_string())?
        .get(stream)
        .await
        .ok_or_else(|| format!("没有已登记的回放 SIP 对话：stream {}", stream))?;
    let cmd = match cmd {
        crate::sip::PlaybackControlCmd::Seek { seek_time } => {
            crate::sip::PlaybackControlCmd::Seek {
                seek_time: normalize_playback_seek(
                    &seek_time,
                    &session.start_time,
                    session.end_time.as_deref(),
                )?,
            }
        }
        other => other,
    };
    let (device_id, channel_id) = (session.device_id, session.channel_id);
    let call_id = session
        .call_id
        .ok_or_else(|| format!("回放 SIP 对话缺少 Call-ID：stream {}", stream))?;

    let sip_server = state
        .sip_server
        .as_ref()
        .ok_or_else(|| "SIP 服务未启用，回放控制未能下发".to_string())?;
    sip_server
        .send_playback_control_for_session(&device_id, &channel_id, Some(&call_id), cmd)
        .await
        .map_err(|e| format!("SIP 下发失败: {}", e))?;

    Ok((device_id, channel_id))
}

/// 统一发送响应体（保持 commonChannel 既有的 `code` / `msg` 契约）
fn playback_control_ok(
    stream: &str,
    device_id: &str,
    channel_id: &str,
    msg: &str,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "code": 0,
        "msg": msg,
        "stream": stream,
        "deviceId": device_id,
        "channelId": channel_id,
        "sipSent": true,
        "deviceResult": {"status": "sent"},
    }))
}

/// GET /api/common/channel/playback/stop
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelPlaybackStopQ {
    pub channel_id: Option<i64>,
    pub stream: Option<String>,
}

/// 停止回放：解析目标 → 关闭 ZLM 流 → 摘除本地会话 → 下发 SIP BYE。
#[utoipa::path(
    get,
    path = "/api/common/channel/playback/stop",
    tag = "playback",
    operation_id = "common_channel_playback_stop",
    params(ChannelPlaybackStopQ),
    responses(
        (status = 200, description = "回放停止结果 `{code,msg,stream,deviceId,channelId}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"回放停止请求已发送","stream":"playback_...","deviceId":"34020000001320000001","channelId":"34020000001310000001","sipSent":true,"deviceResult":{"status":"sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_playback_stop(
    State(state): State<AppState>,
    Query(q): Query<ChannelPlaybackStopQ>,
) -> Json<serde_json::Value> {
    let stream = q.stream.clone().unwrap_or_default();
    tracing::info!(
        "commonChannel playback stop: channel_id={}, stream={}",
        q.channel_id.unwrap_or(0),
        stream
    );
    if stream.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 stream 参数" }));
    }

    // 已登记的回放会话（由本入口或 `/api/playback/start` 启动）走与 `playback/stop`
    // 相同的停止流程：先 BYE 再关流，没停干净时会话留在恢复列表里供重试。
    if let Some(ref pm) = state.playback_manager {
        if let Some(session) = pm.get(&stream).await {
            let device_id = session.device_id.clone();
            let channel_id = session.channel_id.clone();
            let result = crate::handlers::playback::playback_stop(
                State(state),
                axum::extract::Path((device_id.clone(), channel_id.clone(), stream.clone())),
            )
            .await
            .0;
            return if result.code == 0 {
                playback_control_ok(&stream, &device_id, &channel_id, "回放停止请求已发送")
            } else {
                Json(serde_json::json!({ "code": 1, "msg": result.msg }))
            };
        }
    }

    // 1) 先解析目标（此时会话仍在，可拿到权威 device/channel）
    let target = resolve_playback_target(&state, &stream).await;

    // 2) 关闭 ZLM 流：优先按登记的会话（含 schema/app/stream 与 media_server_id）
    if let Some(ref pm) = state.playback_manager {
        if let Some(session) = pm.get(&stream).await {
            if let Some(zlm_client) = state
                .get_zlm_client(session.media_server_id.as_deref())
                .or_else(|| state.zlm_client.clone())
            {
                let _ = zlm_client
                    .close_streams(
                        Some(&session.schema),
                        Some(&session.app),
                        Some(&session.stream),
                        true,
                    )
                    .await;
            }
            pm.remove(&stream).await;
        }
    }
    // 兜底：无登记会话时按 stream 名关闭
    if let Some(ref zlm_client) = state.zlm_client {
        let _ = zlm_client
            .close_streams(None, None, Some(&stream), true)
            .await;
    }

    // 3) 下发 SIP BYE，真正让设备停止回放推流
    let (device_id, channel_id) = match target {
        Some(v) => v,
        None => {
            return Json(serde_json::json!({
                "code": 1,
                "msg": format!("无法解析 stream '{}' 的设备/通道：ZLM 流已清理，但未能下发 SIP BYE", stream)
            }))
        }
    };
    let Some(ref sip_server) = state.sip_server else {
        return Json(serde_json::json!({
            "code": 1,
            "msg": "SIP 服务未启用：ZLM 流已清理，但未能下发 SIP BYE"
        }));
    };
    if let Err(e) = sip_server
        .send_session_bye_by_type(
            &device_id,
            &channel_id,
            crate::sip::gb28181::invite_session::StreamType::Playback,
        )
        .await
    {
        return Json(serde_json::json!({ "code": 1, "msg": format!("SIP BYE 下发失败: {}", e) }));
    }

    playback_control_ok(&stream, &device_id, &channel_id, "回放停止请求已发送")
}

/// GET /api/common/channel/playback/pause
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelPlaybackPauseQ {
    pub channel_id: Option<i64>,
    pub stream: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/playback/pause",
    tag = "playback",
    operation_id = "common_channel_playback_pause",
    params(ChannelPlaybackPauseQ),
    responses(
        (status = 200, description = "回放暂停结果",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"回放暂停命令已发送","stream":"playback_...","deviceId":"...","channelId":"...","sipSent":true,"deviceResult":{"status":"sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_playback_pause(
    State(state): State<AppState>,
    Query(q): Query<ChannelPlaybackPauseQ>,
) -> Json<serde_json::Value> {
    let stream = q.stream.clone().unwrap_or_default();
    tracing::info!(
        "commonChannel playback pause: channel_id={}, stream={}",
        q.channel_id.unwrap_or(0),
        stream
    );
    if stream.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 stream 参数" }));
    }

    match dispatch_playback_control(&state, &stream, crate::sip::PlaybackControlCmd::Pause).await {
        Ok((device_id, channel_id)) => {
            if let Some(ref pm) = state.playback_manager {
                pm.pause(&stream).await;
            }
            playback_control_ok(&stream, &device_id, &channel_id, "回放暂停命令已发送")
        }
        Err(msg) => Json(serde_json::json!({ "code": 1, "msg": msg })),
    }
}

/// GET /api/common/channel/playback/resume
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelPlaybackResumeQ {
    pub channel_id: Option<i64>,
    pub stream: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/playback/resume",
    tag = "playback",
    operation_id = "common_channel_playback_resume",
    params(ChannelPlaybackResumeQ),
    responses(
        (status = 200, description = "回放恢复结果",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"回放恢复命令已发送","stream":"playback_...","deviceId":"...","channelId":"...","sipSent":true,"deviceResult":{"status":"sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_playback_resume(
    State(state): State<AppState>,
    Query(q): Query<ChannelPlaybackResumeQ>,
) -> Json<serde_json::Value> {
    let stream = q.stream.clone().unwrap_or_default();
    tracing::info!(
        "commonChannel playback resume: channel_id={}, stream={}",
        q.channel_id.unwrap_or(0),
        stream
    );
    if stream.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 stream 参数" }));
    }

    match dispatch_playback_control(&state, &stream, crate::sip::PlaybackControlCmd::Resume).await {
        Ok((device_id, channel_id)) => {
            if let Some(ref pm) = state.playback_manager {
                pm.resume(&stream).await;
            }
            playback_control_ok(&stream, &device_id, &channel_id, "回放恢复命令已发送")
        }
        Err(msg) => Json(serde_json::json!({ "code": 1, "msg": msg })),
    }
}

/// GET /api/common/channel/playback/seek
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelPlaybackSeekQ {
    pub channel_id: Option<i64>,
    pub stream: Option<String>,
    pub seek_time: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/playback/seek",
    tag = "playback",
    operation_id = "common_channel_playback_seek",
    params(ChannelPlaybackSeekQ),
    responses(
        (status = 200, description = "回放跳转结果（带 currentTime）",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"回放跳转命令已发送","stream":"playback_...","deviceId":"...","channelId":"...","currentTime":"2026-01-01 12:00:00","sipSent":true,"deviceResult":{"status":"sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_playback_seek(
    State(state): State<AppState>,
    Query(q): Query<ChannelPlaybackSeekQ>,
) -> Json<serde_json::Value> {
    let stream = q.stream.clone().unwrap_or_default();
    let seek_time = q.seek_time.clone().unwrap_or_default();
    tracing::info!(
        "commonChannel playback seek: channel_id={}, stream={}, seek={}",
        q.channel_id.unwrap_or(0),
        stream,
        seek_time
    );
    if stream.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 stream 参数" }));
    }
    if seek_time.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 seek_time 参数" }));
    }

    let cmd = crate::sip::PlaybackControlCmd::Seek {
        seek_time: seek_time.clone(),
    };
    match dispatch_playback_control(&state, &stream, cmd).await {
        Ok((device_id, channel_id)) => {
            if let Some(ref pm) = state.playback_manager {
                pm.update_current_time(&stream, seek_time.clone()).await;
            }
            let mut body =
                playback_control_ok(&stream, &device_id, &channel_id, "回放跳转命令已发送");
            if let Some(obj) = body.0.as_object_mut() {
                obj.insert(
                    "currentTime".to_string(),
                    serde_json::Value::String(seek_time),
                );
            }
            body
        }
        Err(msg) => Json(serde_json::json!({ "code": 1, "msg": msg })),
    }
}

/// 纯函数：解析回放倍速，要求为正数。
fn parse_playback_speed(raw: &str) -> Option<f64> {
    match raw.trim().parse::<f64>() {
        Ok(v) if v > 0.0 && v.is_finite() => Some(v),
        _ => None,
    }
}

/// GET /api/common/channel/playback/speed
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelPlaybackSpeedQ {
    pub channel_id: Option<i64>,
    pub stream: Option<String>,
    pub speed: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/playback/speed",
    tag = "playback",
    operation_id = "common_channel_playback_speed",
    params(ChannelPlaybackSpeedQ),
    responses(
        (status = 200, description = "回放倍速设置结果",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"回放倍速设置命令已发送","stream":"playback_...","deviceId":"...","channelId":"...","speed":2.0,"sipSent":true,"deviceResult":{"status":"sent"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_playback_speed(
    State(state): State<AppState>,
    Query(q): Query<ChannelPlaybackSpeedQ>,
) -> Json<serde_json::Value> {
    let stream = q.stream.clone().unwrap_or_default();
    let speed_raw = q.speed.clone().unwrap_or_default();
    tracing::info!(
        "commonChannel playback speed: channel_id={}, stream={}, speed={}",
        q.channel_id.unwrap_or(0),
        stream,
        speed_raw
    );
    if stream.is_empty() {
        return Json(serde_json::json!({ "code": 1, "msg": "缺少 stream 参数" }));
    }
    let speed: f64 = match parse_playback_speed(&speed_raw) {
        Some(v) => v,
        None => {
            return Json(serde_json::json!({
                "code": 1,
                "msg": format!("无效的 speed 参数: '{}'（应为正数，如 0.5 / 1 / 2 / 4）", speed_raw)
            }))
        }
    };

    let cmd = crate::sip::PlaybackControlCmd::Scale { speed };
    match dispatch_playback_control(&state, &stream, cmd).await {
        Ok((device_id, channel_id)) => {
            if let Some(ref pm) = state.playback_manager {
                pm.update_speed(&stream, speed).await;
            }
            let mut body =
                playback_control_ok(&stream, &device_id, &channel_id, "回放倍速设置命令已发送");
            if let Some(obj) = body.0.as_object_mut() {
                obj.insert("speed".to_string(), serde_json::json!(speed));
            }
            body
        }
        Err(msg) => Json(serde_json::json!({ "code": 1, "msg": msg })),
    }
}

/// DELETE /api/common/channel/delete?id=<i64>
/// 单条通用通道删除（与 device_id 解耦，仅按内部 id 删）
#[utoipa::path(
    delete,
    path = "/api/common/channel/delete",
    tag = "channel",
    operation_id = "common_channel_delete",
    params(ChannelDeleteQ),
    responses(
        (status = 200, description = "删除成功",
         body = ApiResult<utoipa::TupleUnit>),
        (status = 400, description = "缺少 id 或通道不存在"),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_delete(
    State(state): State<AppState>,
    Query(q): Query<ChannelDeleteQ>,
) -> Result<Json<ApiResult<()>>, AppError> {
    let id = q.id.unwrap_or(0);
    if id <= 0 {
        return Err(AppError::business(ErrorCode::Error400, "缺少通道 id"));
    }
    let n = delete_channel_by_id(&state.pool, id).await?;
    if n == 0 {
        return Err(AppError::business(ErrorCode::Error400, "通道不存在"));
    }
    Ok(Json(ApiResult::<()>::success_empty()))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ChannelDeleteQ {
    pub id: Option<i64>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn camera_type_text_covers_2022_types() {
        for (value, expected) in [(5, "遥控半球"), (6, "全景通道"), (7, "分割通道")] {
            assert_eq!(super::ptz_type_text(Some(value)).as_deref(), Some(expected));
            assert_eq!(
                crate::handlers::device_stub::ptz_type_text(Some(value)).as_deref(),
                Some(expected)
            );
        }
    }
    use super::*;

    #[test]
    fn absolute_playback_seek_is_relative_to_session_start() {
        let start = "2026-10-18T23:59:00Z";
        let end = Some("2026-10-19T00:02:00Z");
        assert_eq!(
            normalize_playback_seek("2026-10-19T00:00:30Z", start, end).unwrap(),
            "90"
        );
        assert_eq!(
            normalize_playback_seek("2026-10-19T08:00:30+08:00", start, end).unwrap(),
            "90"
        );
        assert_eq!(normalize_playback_seek("45", start, end).unwrap(), "45");
        assert!(normalize_playback_seek("2026-10-18T23:58:59Z", start, end).is_err());
        assert!(normalize_playback_seek("2026-10-19T00:02:01Z", start, end).is_err());
        assert!(normalize_playback_seek("2026-10-19T00:00:00Z", "invalid", end).is_err());
    }

    // ============ 回放控制参数解析（2026-09-11 真实实现后补测） ============

    #[test]
    fn test_parse_playback_stream_id_standard_form() {
        // 形如 playback_{deviceId}_{channelId}_{ts}
        let got = parse_playback_stream_id(
            "playback_34020000001320000001_34020000001310000001_1700000000",
        );
        assert_eq!(
            got,
            Some((
                "34020000001320000001".to_string(),
                "34020000001310000001".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_playback_stream_id_without_timestamp() {
        // 只有 3 段也应可解析（部分客户端不带时间戳）
        let got = parse_playback_stream_id("playback_34020000001320000001_34020000001310000001");
        assert_eq!(
            got,
            Some((
                "34020000001320000001".to_string(),
                "34020000001310000001".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_playback_stream_id_rejects_malformed() {
        assert_eq!(parse_playback_stream_id(""), None);
        assert_eq!(parse_playback_stream_id("juststream"), None);
        assert_eq!(parse_playback_stream_id("a_b"), None);
        // 空段必须被拒绝，否则会下发到空 deviceId 的 SIP 消息
        assert_eq!(
            parse_playback_stream_id("playback__34020000001310000001"),
            None
        );
        assert_eq!(
            parse_playback_stream_id("playback_34020000001320000001_"),
            None
        );
    }

    #[test]
    fn test_parse_playback_speed_accepts_valid() {
        assert_eq!(parse_playback_speed("1"), Some(1.0));
        assert_eq!(parse_playback_speed("0.5"), Some(0.5));
        assert_eq!(parse_playback_speed(" 4 "), Some(4.0));
        assert_eq!(parse_playback_speed("2.5"), Some(2.5));
    }

    // ============ 通用前端指令映射（/api/front-end/common/:cmd/:ch） ============

    #[test]
    fn test_front_end_command_body_covers_every_supported_command() {
        for cmd in SUPPORTED_FRONT_END_COMMANDS {
            let got = front_end_command_body(cmd);
            let (ty, body) = got.unwrap_or_else(|| panic!("{} 在受支持列表里却无法映射", cmd));
            assert_eq!(ty, "DeviceControl", "{} 的控制类型应为 DeviceControl", cmd);
            assert!(
                body.starts_with('<') && body.ends_with('>'),
                "{} 的 XML 体异常: {}",
                cmd,
                body
            );
        }
    }

    #[test]
    fn test_front_end_command_body_spot_checks() {
        assert!(front_end_command_body("UP").unwrap().1.contains("PTZCmd"));
        assert!(front_end_command_body("STOP").unwrap().1.contains("PTZCmd"));
        assert_eq!(
            front_end_command_body("WIPER_ON").unwrap().1,
            "<WiperCmd>Open</WiperCmd>"
        );
        assert_eq!(
            front_end_command_body("WIPER_OFF").unwrap().1,
            "<WiperCmd>Close</WiperCmd>"
        );
        assert_eq!(
            front_end_command_body("GUARD_SET").unwrap().1,
            "<GuardCmd>SetGuard</GuardCmd>"
        );
        assert_eq!(
            front_end_command_body("GUARD_RESET").unwrap().1,
            "<GuardCmd>ResetGuard</GuardCmd>"
        );
    }

    #[test]
    fn test_front_end_command_body_is_case_insensitive_via_caller() {
        // 调用方会先 to_ascii_uppercase；小写直达应返回 None，保证契约清晰
        assert!(front_end_command_body("up").is_none());
        assert!(front_end_command_body("NOT_A_COMMAND").is_none());
    }

    #[test]
    fn test_parse_playback_speed_rejects_invalid() {
        // 负数 / 0 / 非数字 / 空 / 非有限值都必须拒绝 —— 否则会下发非法 Scale 指令
        assert_eq!(parse_playback_speed("0"), None);
        assert_eq!(parse_playback_speed("-1"), None);
        assert_eq!(parse_playback_speed("abc"), None);
        assert_eq!(parse_playback_speed(""), None);
        assert_eq!(parse_playback_speed("inf"), None);
        assert_eq!(parse_playback_speed("NaN"), None);
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod channel_crud_contract_tests {
    use super::*;
    use crate::test_support::app_state;

    async fn seed_device(state: &AppState, device_id: &str) -> i32 {
        let sql = state.pool.sql(
            "INSERT INTO gb_device (device_id, name, on_line, create_time, update_time) \
             VALUES (?, 'dev', 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
        );
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(&sql).bind(device_id).execute(p)
        })
        .expect("insert device");
        crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar::<_, i32>(
                &state
                    .pool
                    .sql("SELECT id FROM gb_device WHERE device_id = ?"),
            )
            .bind(device_id)
            .fetch_one(p)
        })
        .unwrap()
    }

    /// 前端 `EditDialog.vue` 发的是 camelCase。缺 alias 时
    /// `deviceId`/`channelId` 全丢 → 400「必填」，**新增通道 100% 失败**。
    #[tokio::test]
    async fn test_channel_add_accepts_frontend_camel_case_and_persists_all_fields() {
        let state = app_state().await;
        let dev_pk = seed_device(&state, "34020000001320000001").await;

        let body: ChannelAddBody = serde_json::from_value(serde_json::json!({
            "deviceId": "34020000001320000001",
            "channelId": "34020000001310000001",
            "name": "前门",
            "civilCode": "340200",
            "manufacturer": "05",
            "streamIdentification": "IP",
            "channelType": 3,
            "address": "1 号楼"
        }))
        .expect("camelCase 必须能反序列化");

        let _ = channel_add(State(state.clone()), JsonOrEnvelope(body))
            .await
            .expect("新增应成功");

        let ch = common_channel::get_by_id(&state.pool, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ch.name.as_deref(), Some("前门"));
        assert_eq!(ch.gb_device_id.as_deref(), Some("34020000001310000001"));
        assert_eq!(ch.civil_code.as_deref(), Some("340200"));
        // 这三列此前后端 DTO 里根本没有，改了静默丢失
        assert_eq!(ch.manufacturer.as_deref(), Some("05"), "行业/厂商必须落库");
        assert_eq!(
            ch.stream_identification.as_deref(),
            Some("IP"),
            "网络标识必须落库"
        );
        assert_eq!(ch.channel_type, Some(3), "类型必须落库");
        assert_eq!(ch.address.as_deref(), Some("1 号楼"), "安装地址必须落库");
        // 手工新增的通道要挂到父设备主键上（录像计划"按设备关联"依赖它）
        let stored_dev_pk: Option<i32> = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar::<_, Option<i32>>(
                "SELECT data_device_id FROM gb_device_channel WHERE id = 1",
            )
            .fetch_one(p)
        })
        .unwrap();
        assert_eq!(
            stored_dev_pk,
            Some(dev_pk),
            "data_device_id 必须是父设备主键"
        );
    }

    /// 编辑：只传要改的字段，其余保持原值（COALESCE），不能把名称清空。
    #[tokio::test]
    async fn test_channel_update_partial_keeps_other_fields() {
        let state = app_state().await;
        seed_device(&state, "34020000001320000001").await;
        let add: ChannelAddBody = serde_json::from_value(serde_json::json!({
            "deviceId": "34020000001320000001",
            "channelId": "34020000001310000001",
            "name": "前门",
            "manufacturer": "05",
            "address": "1 号楼"
        }))
        .unwrap();
        let _ = channel_add(State(state.clone()), JsonOrEnvelope(add))
            .await
            .unwrap();

        let upd: ChannelUpdateBody = serde_json::from_value(serde_json::json!({
            "id": 1,
            "name": "后门",
            "channelType": 4
        }))
        .unwrap();
        let _ = channel_update(State(state.clone()), JsonOrEnvelope(upd))
            .await
            .expect("更新应成功");

        let ch = common_channel::get_by_id(&state.pool, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ch.name.as_deref(), Some("后门"));
        assert_eq!(ch.channel_type, Some(4));
        // 未提交的字段必须保持原值
        assert_eq!(ch.manufacturer.as_deref(), Some("05"));
        assert_eq!(ch.address.as_deref(), Some("1 号楼"));
        assert_eq!(
            ch.gb_device_id.as_deref(),
            Some("34020000001310000001"),
            "未提交时不得清空国标ID"
        );
    }

    /// `id` 是前端的参数名；`channelId` 是后端历史上的名字。两个都要能绑。
    #[test]
    fn test_channel_id_query_accepts_id_and_channel_id() {
        let q: ChannelIdQuery = serde_json::from_value(serde_json::json!({"id": 7})).unwrap();
        assert_eq!(q.channel_id, Some(7), "`id` 必须能绑定");
        let q: ChannelIdQuery =
            serde_json::from_value(serde_json::json!({"channelId": 8})).unwrap();
        assert_eq!(q.channel_id, Some(8));
        let q: ChannelIdQuery =
            serde_json::from_value(serde_json::json!({"channel_id": 9})).unwrap();
        assert_eq!(q.channel_id, Some(9));
    }

    /// 行业/类型/网络标识必须是 `{name, code}` 对象，前端按下拉的
    /// `:label="x.name" :value="x.code"` 渲染。
    #[tokio::test]
    async fn test_code_lists_are_name_code_objects() {
        let industries = industry_list().await.0.data.unwrap();
        assert!(industries
            .iter()
            .all(|i| i.get("name").is_some() && i.get("code").is_some()));
        assert!(industries.iter().any(|i| i["name"] == "危险化学品"));

        let types = type_list().await.0.data.unwrap();
        assert!(types
            .iter()
            .all(|t| t.get("name").is_some() && t.get("code").is_some()));
        assert!(types.iter().any(|t| t["name"] == "摄像机"));

        let networks = network_identification_list().await.0.data.unwrap();
        assert!(networks
            .iter()
            .all(|n| n.get("name").is_some() && n.get("code").is_some()));
    }
}

// ============================================================================
// 其余通道端点
//
// 这组端点用**通道路径 id**（`?channelId=`，即本平台 `gb_device_channel.id`）
// 作为入口，与 `/api/talk/start/{deviceId}/{channelId}`、`/api/device/control/*`
// 那套"国标编码"入口并存。此前只实现了 play/playback/PTZ/预置位等一部分，
// 对讲、喊话、看守位、拉框缩放在通道路径下完全没挂。
// ============================================================================

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct CommonChannelIdQuery {
    #[serde(
        alias = "channelId",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub channel_id: Option<i64>,
}

/// 把通道路径 id 解析成 `(device_id, gb_channel_id)`；失败时返回可直接返回的 JSON。
#[allow(clippy::result_large_err)]
async fn resolve_common_channel(
    state: &AppState,
    channel_id: i64,
) -> Result<(String, String), Json<serde_json::Value>> {
    if channel_id <= 0 {
        return Err(Json(serde_json::json!({
            "code": 1,
            "msg": "参数异常：缺少 channelId",
        })));
    }
    match common_channel::get_by_id(&state.pool, channel_id).await {
        Ok(Some(ch)) => {
            let device_id = ch
                .device_id
                .clone()
                .ok_or_else(|| Json(serde_json::json!({ "code": 1, "msg": "通道无设备ID" })))?;
            let gb_channel_id = ch.gb_device_id.clone().unwrap_or_default();
            Ok((device_id, gb_channel_id))
        }
        Ok(None) => Err(Json(serde_json::json!({ "code": 1, "msg": "通道不存在" }))),
        Err(e) => Err(Json(serde_json::json!({
            "code": 1,
            "msg": format!("数据库错误: {e}"),
        }))),
    }
}

fn sip_for_common_channel(
    state: &AppState,
) -> Result<std::sync::Arc<crate::sip::SipServer>, Json<serde_json::Value>> {
    state
        .sip_server
        .clone()
        .ok_or_else(|| Json(serde_json::json!({ "code": 1, "msg": "SIP服务未启动" })))
}

/// GET /api/common/channel/talk/start?channelId=
#[utoipa::path(
    get,
    path = "/api/common/channel/talk/start",
    tag = "control",
    operation_id = "common_channel_talk_start",
    params(CommonChannelIdQuery),
    responses(
        (status = 200, description = "对讲启动结果 `{code,msg,data}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"对讲已建立，可以发送音频","data":{"callId":"...","deviceId":"...","channelId":"...","status":"active","localPort":0,"deviceIp":"","devicePort":0}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_talk_start(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelIdQuery>,
) -> Json<serde_json::Value> {
    let (device_id, gb_channel_id) =
        match resolve_common_channel(&state, q.channel_id.unwrap_or(0)).await {
            Ok(v) => v,
            Err(e) => return e,
        };
    let sip = match sip_for_common_channel(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };
    match sip.send_talk_invite(&device_id, &gb_channel_id).await {
        Ok(call_id) => {
            // 与 `/api/talk/start` 一致：等设备 200 OK，避免前端紧接着连
            // 语音 WebSocket 时抢在会话激活之前（会吃 404）。
            let session = sip
                .talk_manager()
                .wait_active(&device_id, &gb_channel_id, 8_000)
                .await;
            Json(serde_json::json!({
                "code": 0,
                "msg": "对讲已建立，可以发送音频",
                "data": {
                    "callId": call_id,
                    "deviceId": device_id,
                    "channelId": gb_channel_id,
                    "channelDbId": q.channel_id,
                    "status": if session.is_some() { "active" } else { "inviting" },
                    "localPort": session.as_ref().map(|s| s.local_port).unwrap_or(0),
                    "deviceIp": session.as_ref().map(|s| s.device_ip.clone()).unwrap_or_default(),
                    "devicePort": session.as_ref().map(|s| s.device_port).unwrap_or(0),
                }
            }))
        }
        Err(e) => Json(serde_json::json!({ "code": 1, "msg": format!("对讲请求失败: {e}") })),
    }
}

/// GET /api/common/channel/talk/stop?channelId=
#[utoipa::path(
    get,
    path = "/api/common/channel/talk/stop",
    tag = "control",
    operation_id = "common_channel_talk_stop",
    params(CommonChannelIdQuery),
    responses(
        (status = 200, description = "对讲停止结果 `{code,msg}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"对讲已停止"})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_talk_stop(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelIdQuery>,
) -> Json<serde_json::Value> {
    let (device_id, gb_channel_id) =
        match resolve_common_channel(&state, q.channel_id.unwrap_or(0)).await {
            Ok(v) => v,
            Err(e) => return e,
        };
    let sip = match sip_for_common_channel(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };
    match sip.send_talk_bye(&device_id, &gb_channel_id).await {
        Ok(_) => Json(serde_json::json!({ "code": 0, "msg": "对讲已停止" })),
        Err(e) => {
            // 会话可能已经结束：清掉残留会话并如实说明
            if let Some(stale) = sip
                .talk_manager()
                .get_any_by_device_channel(&device_id, &gb_channel_id)
                .await
            {
                let _ = sip.talk_manager().remove(&stale.call_id).await;
            }
            Json(serde_json::json!({ "code": 1, "msg": format!("停止对讲失败: {e}") }))
        }
    }
}

/// GET /api/common/channel/broadcast/start?channelId=
#[utoipa::path(
    get,
    path = "/api/common/channel/broadcast/start",
    tag = "control",
    operation_id = "common_channel_broadcast_start",
    params(CommonChannelIdQuery),
    responses(
        (status = 200, description = "喊话启动结果 `{code,msg,data}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"喊话已开始","data":{"callId":"...","deviceId":"...","channelId":"...","channelDbId":1}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_broadcast_start(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelIdQuery>,
) -> Json<serde_json::Value> {
    let (device_id, gb_channel_id) =
        match resolve_common_channel(&state, q.channel_id.unwrap_or(0)).await {
            Ok(v) => v,
            Err(e) => return e,
        };
    let sip = match sip_for_common_channel(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };
    match sip.send_broadcast_invite(&device_id, &gb_channel_id).await {
        Ok(call_id) => Json(serde_json::json!({
            "code": 0,
            "msg": "喊话已开始",
            "data": {
                "callId": call_id,
                "deviceId": device_id,
                "channelId": gb_channel_id,
                "channelDbId": q.channel_id,
            }
        })),
        Err(e) => Json(serde_json::json!({ "code": 1, "msg": format!("喊话请求失败: {e}") })),
    }
}

/// GET /api/common/channel/broadcast/stop?channelId=
#[utoipa::path(
    get,
    path = "/api/common/channel/broadcast/stop",
    tag = "control",
    operation_id = "common_channel_broadcast_stop",
    params(CommonChannelIdQuery),
    responses(
        (status = 200, description = "喊话停止结果 `{code,msg}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"喊话已停止"})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn channel_broadcast_stop(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelIdQuery>,
) -> Json<serde_json::Value> {
    let (device_id, gb_channel_id) =
        match resolve_common_channel(&state, q.channel_id.unwrap_or(0)).await {
            Ok(v) => v,
            Err(e) => return e,
        };
    let sip = match sip_for_common_channel(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };
    match sip.send_broadcast_bye(&device_id, &gb_channel_id).await {
        Ok(_) => Json(serde_json::json!({ "code": 0, "msg": "喊话已停止" })),
        Err(e) => Json(serde_json::json!({ "code": 1, "msg": format!("停止喊话失败: {e}") })),
    }
}

/// `GET /api/common/channel/front-end/home_position?channelId=&enabled=&resetTime=&presetIndex=`
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct CommonChannelHomePositionQuery {
    #[serde(
        alias = "channelId",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub channel_id: Option<i64>,
    #[serde(default, deserialize_with = "crate::serde_flex::de_opt_bool")]
    pub enabled: Option<bool>,
    #[serde(
        alias = "resetTime",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub reset_time: Option<i64>,
    #[serde(
        alias = "presetIndex",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub preset_index: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/home_position",
    tag = "control",
    operation_id = "common_channel_front_end_home_position",
    params(CommonChannelHomePositionQuery),
    responses(
        (status = 200, description = "看守位设置结果",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"看守位设置命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_home_position(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelHomePositionQuery>,
) -> Json<serde_json::Value> {
    let body = crate::handlers::device_control::build_home_position_element(
        q.enabled.unwrap_or(false),
        q.reset_time,
        q.preset_index,
    );
    lookup_channel_and_send(&state, q.channel_id.unwrap_or(0), move |_ch| {
        (
            "DeviceControl".to_string(),
            body.clone(),
            "看守位设置命令已发送".to_string(),
        )
    })
    .await
}

/// `GET /api/common/channel/front-end/drag_zoom_{in,out}` 的公共查询参数。
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
pub struct CommonChannelDragZoomQuery {
    #[serde(
        alias = "channelId",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub channel_id: Option<i64>,
    #[serde(default, deserialize_with = "crate::serde_flex::de_opt_i64")]
    pub length: Option<i64>,
    #[serde(default, deserialize_with = "crate::serde_flex::de_opt_i64")]
    pub width: Option<i64>,
    #[serde(
        alias = "midPointX",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub mid_point_x: Option<i64>,
    #[serde(
        alias = "midPointY",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub mid_point_y: Option<i64>,
    #[serde(
        alias = "lengthX",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub length_x: Option<i64>,
    #[serde(
        alias = "lengthY",
        default,
        deserialize_with = "crate::serde_flex::de_opt_i64"
    )]
    pub length_y: Option<i64>,
}

async fn common_channel_drag_zoom(
    state: &AppState,
    q: &CommonChannelDragZoomQuery,
    zoom_in: bool,
) -> Json<serde_json::Value> {
    let missing: Vec<&str> = [
        ("length", q.length),
        ("width", q.width),
        ("midPointX", q.mid_point_x),
        ("midPointY", q.mid_point_y),
        ("lengthX", q.length_x),
        ("lengthY", q.length_y),
    ]
    .iter()
    .filter(|(_, v)| v.is_none())
    .map(|(k, _)| *k)
    .collect();
    if !missing.is_empty() {
        return Json(serde_json::json!({
            "code": 1,
            "msg": format!("缺少参数: {}", missing.join(", ")),
        }));
    }
    let body = crate::handlers::device_control::build_drag_zoom_element(
        zoom_in,
        q.length.unwrap_or(0),
        q.width.unwrap_or(0),
        q.mid_point_x.unwrap_or(0),
        q.mid_point_y.unwrap_or(0),
        q.length_x.unwrap_or(0),
        q.length_y.unwrap_or(0),
    );
    let msg = if zoom_in {
        "拉框放大命令已发送"
    } else {
        "拉框缩小命令已发送"
    };
    lookup_channel_and_send(state, q.channel_id.unwrap_or(0), move |_ch| {
        ("DeviceControl".to_string(), body.clone(), msg.to_string())
    })
    .await
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/drag_zoom_in",
    tag = "control",
    operation_id = "common_channel_front_end_drag_zoom_in",
    params(CommonChannelDragZoomQuery),
    responses(
        (status = 200, description = "拉框放大结果 `{code,msg}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"拉框放大命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_drag_zoom_in(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelDragZoomQuery>,
) -> Json<serde_json::Value> {
    common_channel_drag_zoom(&state, &q, true).await
}

#[utoipa::path(
    get,
    path = "/api/common/channel/front-end/drag_zoom_out",
    tag = "control",
    operation_id = "common_channel_front_end_drag_zoom_out",
    params(CommonChannelDragZoomQuery),
    responses(
        (status = 200, description = "拉框缩小结果 `{code,msg}`",
         body = serde_json::Value,
         example = json!({"code":0,"msg":"拉框缩小命令已发送","data":{"sipSent":true,"deviceResult":{"status":"sent"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn front_end_drag_zoom_out(
    State(state): State<AppState>,
    Query(q): Query<CommonChannelDragZoomQuery>,
) -> Json<serde_json::Value> {
    common_channel_drag_zoom(&state, &q, false).await
}

#[cfg(test)]
mod batch_relation_tests {
    use super::*;
    use axum::extract::State;

    async fn seed(pool: &crate::db::Pool, region: bool) -> Vec<i64> {
        let mut ids = Vec::new();
        for index in 0..3 {
            let device_id = format!("3402000000131000000{index:02}");
            let id: i64 = crate::dispatch!(&pool, |p| {
                sqlx::query_scalar::<_, i64>(
                    "INSERT INTO gb_device_channel (device_id, gb_device_id, civil_code, create_time, update_time, data_type, data_device_id) \
                     VALUES ('34020000001320000001', ?, '', '2026-01-01', '2026-01-01', 0, 0) RETURNING id",
                )
                .bind(&device_id)
                .fetch_one(p)
            })
            .unwrap();
            ids.push(id);
        }
        if region {
            for (index, id) in ids.iter().enumerate() {
                crate::dispatch_exec!(&pool, |p| {
                    sqlx::query("UPDATE gb_device_channel SET civil_code = ? WHERE id = ?")
                        .bind(format!("11010{:02}", index))
                        .bind(id)
                        .execute(p)
                })
                .unwrap();
            }
        }
        ids
    }

    #[tokio::test]
    async fn region_add_reports_its_affected_count() {
        let state = crate::test_support::app_state().await;
        let ids = seed(&state.pool, false).await;
        let response = channel_region_add(
            State(state.clone()),
            JsonOrEnvelope(ChannelRegionBody {
                civil_code: Some("110101".into()),
                channel_ids: Some(ids),
            }),
        )
        .await
        .unwrap();
        let body = serde_json::to_value(&response.0).unwrap();
        assert_eq!(body["data"]["affected"], 3, "{body}");
    }

    #[tokio::test]
    async fn region_add_with_no_matching_channels_is_an_error() {
        let state = crate::test_support::app_state().await;
        seed(&state.pool, false).await;
        let response = channel_region_add(
            State(state),
            JsonOrEnvelope(ChannelRegionBody {
                civil_code: Some("110101".into()),
                channel_ids: Some(vec![999_999_001, 999_999_002]),
            }),
        )
        .await
        .expect_err("all misses must be an error, not a success");
        // Business 错误的信封值可直接从枚举取（HTTP 层由 IntoResponse 序列化）。
        assert!(
            format!("{response:?}").contains("404"),
            "expected 404, got {response:?}"
        );
    }

    #[tokio::test]
    async fn region_delete_reports_its_affected_count() {
        let state = crate::test_support::app_state().await;
        let mut ids = seed(&state.pool, true).await;
        ids.push(999_999_009);
        let response = channel_region_delete(
            State(state.clone()),
            JsonOrEnvelope(ChannelRegionDeleteBody {
                channel_ids: Some(ids),
            }),
        )
        .await
        .unwrap();
        let body = serde_json::to_value(&response.0).unwrap();
        assert_eq!(body["data"]["affected"], 3, "{body}");
        // 清空必须真的发生：三行的 civil_code 都回到空。
        let cleared: i64 = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar("SELECT COUNT(*) FROM gb_device_channel WHERE civil_code IS NULL")
                .fetch_one(p)
        })
        .unwrap();
        assert_eq!(cleared, 3, "the clear did not reach the database");
    }

    #[tokio::test]
    async fn group_add_reports_its_affected_count() {
        let state = crate::test_support::app_state().await;
        let ids = seed(&state.pool, false).await;
        let response = channel_group_add(
            State(state.clone()),
            JsonOrEnvelope(ChannelGroupBody {
                parent_id: Some(1),
                business_group: Some("B".into()),
                channel_ids: Some(vec![ids[0], ids[1], 999_999_003]),
            }),
        )
        .await
        .unwrap();
        let body = serde_json::to_value(&response.0).unwrap();
        assert_eq!(body["data"]["affected"], 2, "{body}");
        // 写入必须真的发生：命中的两行带着新分组，未命中的第三行不受影响。
        let grouped: i64 = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM gb_device_channel WHERE parent_id = '1' AND business_group_id = 'B'",
            )
            .fetch_one(p)
        })
        .unwrap();
        assert_eq!(grouped, 2, "the group update did not reach the database");
    }

    #[tokio::test]
    async fn group_delete_reports_its_affected_count() {
        let state = crate::test_support::app_state().await;
        let ids = seed(&state.pool, false).await;
        // 先把三行都划进分组，再清空。
        for id in &ids {
            crate::dispatch_exec!(&state.pool, |p| {
                sqlx::query("UPDATE gb_device_channel SET parent_id = '9', business_group_id = 'OLD' WHERE id = ?")
                    .bind(id)
                    .execute(p)
            })
            .unwrap();
        }
        let mut ids = ids;
        ids.push(999_999_009);
        let response = channel_group_delete(
            State(state.clone()),
            JsonOrEnvelope(ChannelGroupDeleteBody {
                channel_ids: Some(ids),
            }),
        )
        .await
        .unwrap();
        let body = serde_json::to_value(&response.0).unwrap();
        assert_eq!(body["data"]["affected"], 3, "{body}");
        // 清空必须真的发生：三行的分组字段都回到默认。
        let cleared: i64 = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM gb_device_channel WHERE parent_id = '0' AND business_group_id IS NULL",
            )
            .fetch_one(p)
        })
        .unwrap();
        assert_eq!(cleared, 3, "the group clear did not reach the database");
    }
}
