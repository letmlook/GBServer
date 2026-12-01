//! ZLM Webhook 处理

use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};

/// Phase 4.3: Protocol enable flags synced to ZLM on `on_server_started`.
pub const PROTOCOL_ENABLE_FLAGS: &[(&str, &str)] = &[
    ("protocol.enable_rtsp", "1"),
    ("protocol.enable_rtmp", "1"),
    ("protocol.enable_hls", "1"),
    ("protocol.enable_http", "1"),
    ("protocol.enable_ws", "1"),
    ("protocol.enable_rtp", "1"),
];

use crate::db::cloud_record::{self, CloudRecordInsert};
use crate::db::{stream_proxy, stream_push};
use crate::AppState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebHookRequest {
    pub hook_name: String,
    pub media_server_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "hook_name")]
pub enum WebHookEvent {
    #[serde(rename = "on_stream_changed")]
    StreamChanged(StreamChangedData),
    #[serde(rename = "on_stream_not_found")]
    StreamNotFound(StreamNotFoundData),
    #[serde(rename = "on_record_mp4")]
    RecordMp4(RecordMp4Data),
    #[serde(rename = "on_record_hls")]
    RecordHls(RecordHlsData),
    #[serde(rename = "on_play")]
    Play(PlayData),
    #[serde(rename = "on_publish")]
    Publish(PublishData),
    #[serde(rename = "on_server_started")]
    ServerStarted(ServerStartedData),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChangedData {
    pub schema: String,
    pub app: String,
    pub stream: String,
    pub vhost: String,
    /// 真实 ZLM 的字段名是 **`regist`**（其 wiki 有专门的 commit
    /// "on_stream_changed 注册时添加 regist 字段"），不是 `register`。
    /// 此前只认 `register` → 该事件反序列化失败、被静默丢弃，
    /// 流上下线状态因此永远不同步。
    #[serde(alias = "regist")]
    pub register: bool,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
}

/// `on_stream_none_reader` 的载荷。
///
/// 官方文档里该事件的 body 只有
/// `{mediaServerId, app, stream, schema, vhost}` —— **没有** `regist`/`register`
/// （那是 `on_stream_changed` 的字段）。
///
/// 此前这里复用了 `StreamChangedData`，而它的 `register: bool` 是必填的，
/// 于是该事件的载荷**永远反序列化失败**（"missing field register"），
/// 整个分支被静默跳过 —— 无人观看自动关流从未生效，日志上还看不出原因。
/// 类型必须按事件分开定义，字段缺失一律容忍。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamNoneReaderData {
    #[serde(default)]
    pub schema: String,
    pub app: String,
    pub stream: String,
    #[serde(default)]
    pub vhost: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamNotFoundData {
    pub schema: String,
    pub app: String,
    pub stream: String,
    pub vhost: String,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    pub ssrc: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordMp4Data {
    /// 真实 ZLM 的 `on_record_mp4` 载荷里**没有** `schema` 字段
    /// （见 https://docs.zlmediakit.com/guide/media_server/web_hook_api.html
    /// 的 on_record_mp4 示例 body）。此前声明为必填 `String` → 反序列化必然
    /// 失败 → 整个事件被静默丢弃（连 "MP4 recorded" 都不会打），
    /// 云录像永远不入库。
    #[serde(default)]
    pub schema: Option<String>,
    pub app: String,
    pub stream: String,
    #[serde(default)]
    pub vhost: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    pub file_name: String,
    pub file_path: String,
    #[serde(default)]
    pub folder: Option<String>,
    pub file_size: u64,
    /// 录制时长（秒）。真实 ZLM 的字段名是 **`time_len`**（float）。
    #[serde(default, alias = "time_len")]
    pub file_duration: f64,
    /// 录制开始时间（UNIX 秒）。真实 ZLM 的字段名是 **`start_time`**（整数）。
    #[serde(default, alias = "start_time")]
    pub file_start_time: i64,
    /// 相对播放地址（真实 ZLM 载荷里有，此前未声明）
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordHlsData {
    /// 与 `RecordMp4Data` 同样的问题：ZLM 的录制类 hook 载荷里没有必填的
    /// `schema`，时长字段是 `time_len`、开始时间是 `start_time`（UNIX 秒）。
    /// 声明成必填 `schema`/`file_duration`/`file_create_time` 会让反序列化
    /// 直接失败、整条事件被静默丢弃。
    #[serde(default)]
    pub schema: Option<String>,
    pub app: String,
    pub stream: String,
    #[serde(default)]
    pub vhost: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    pub file_name: String,
    pub file_path: String,
    #[serde(default)]
    pub folder: Option<String>,
    pub file_size: u64,
    #[serde(default, alias = "time_len")]
    pub file_duration: f64,
    #[serde(default, alias = "start_time")]
    pub file_start_time: i64,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayData {
    pub ip: String,
    pub port: u16,
    pub schema: String,
    pub app: String,
    pub stream: String,
    pub vhost: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishData {
    pub ip: String,
    pub port: u16,
    pub schema: String,
    pub app: String,
    pub stream: String,
    pub vhost: String,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerStartedData {
    /// 全部字段都容错。
    ///
    /// 此前六个端口都是**必填**：ZLM 少发任何一个（不同版本/发行版字段集并不
    /// 一致）都会导致 `from_value` 失败 → 整个 `on_server_started` 被静默丢弃
    /// → 节点状态不更新、端口不同步，**最关键的是 hook 重新配置永远不会执行**
    /// （hook 配置只在这一条事件里做），于是整套 webhook 静默失效。
    /// 现在缺字段就用默认值，重要的动作照常执行。
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub hook_port: u16,
    #[serde(default = "default_rtsp_port")]
    pub rtsp_port: u16,
    #[serde(default = "default_rtmp_port")]
    pub rtmp_port: u16,
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    #[serde(default)]
    pub https_port: u16,
}

fn default_rtsp_port() -> u16 {
    554
}
fn default_rtmp_port() -> u16 {
    1935
}
fn default_http_port() -> u16 {
    80
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerKeepaliveData {
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
}

/// `on_send_rtp_stopped`（ZLM 停止向目标推流）的载荷。
///
/// 此前这条事件复用了 `StreamChangedData`，而后者**要求 `schema`** ——
/// 该事件的载荷里没有它，于是反序列化失败、整个分支被静默跳过：
/// 级联推流已停但平台仍以为在推，`SendRtpManager` 里的会话永不清理。
/// 这里所有字段都容错，并保留 `ssrc` 以便按推流标识兜底关闭。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SendRtpStoppedData {
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub stream: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub vhost: Option<String>,
    #[serde(default)]
    pub ssrc: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
}

/// `on_rtp_server_timeout` 的载荷。字段来自 2026-11-25 在真实 ZLM 上抓到的报文：
/// `app` / `hook_index` / `local_port` / `mediaServerId` / `re_use_port` / `ssrc` /
/// `stream_id` / `tcp_mode` / `vhost`——没有 `schema`，所以不能复用要求它的
/// `StreamChangedData`；端口字段叫 `local_port` 而不是 `port`。
///
/// ZLM 在收流端口打开 `rtp_proxy.timeoutSec` 秒还没收到 RTP 时发出，发完自己关掉端口。
/// 投递失败会隔 3 秒重试一次，内容相同；`hook_index` 是全局递增的投递序号，
/// 不是重试次数，不能用来判断是不是首次投递。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RtpServerTimeoutData {
    #[serde(default)]
    pub app: Option<String>,
    /// 收流端口。`port` 是早期手写测试用的名字，作为别名保留。
    #[serde(default, alias = "port")]
    pub local_port: Option<u16>,
    #[serde(default)]
    pub stream_id: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    #[serde(default)]
    pub ssrc: Option<u64>,
    #[serde(default)]
    pub tcp_mode: Option<u8>,
}

// =====================================================================
// ABL 钩子支持（设计文档 §6.3 阶段 0 缺口 1）
//
// ABL（Another Live media Broadcaster）是 ZLMediaKit 兼容的开源分支，
// 暴露额外的 hook 事件用于细粒度控制。生产部署会使用这些事件，
// 本实现补齐 on_rtp_playlist / on_record_progress。
// =====================================================================

/// 宽松数字解析：ZLM 的进度类事件里数值可能是 JSON number，也可能是字符串
/// （例如 `"current_size": "12345"`）。任一字段类型不符都会让**整个**结构体
/// 反序列化失败，从而静默丢掉整条进度事件 —— 所以这些字段统一走宽松解析。
fn lenient_opt_f64<'de, D>(d: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(_) => None,
    })
}

fn lenient_opt_u64<'de, D>(d: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)),
        Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().ok(),
        Some(_) => None,
    })
}

fn lenient_opt_i64<'de, D>(d: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(serde_json::Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(_) => None,
    })
}

/// ABL `on_rtp_playlist` 事件：RTP 推流端开始 / 停止推 playlist 时触发
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtpPlaylistData {
    pub app: Option<String>,
    pub stream: Option<String>,
    pub ssrc: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    /// "start" / "stop"
    pub action: Option<String>,
}

/// ABL `on_record_progress` 事件：MP4 / HLS 录制进度回调（每 N 秒一次）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordProgressData {
    pub app: Option<String>,
    pub stream: Option<String>,
    pub vhost: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    /// 当前累计录制时长（秒）
    #[serde(default, deserialize_with = "lenient_opt_f64")]
    pub current_duration: Option<f64>,
    /// 当前累计文件大小（字节）
    #[serde(default, deserialize_with = "lenient_opt_u64")]
    pub current_size: Option<u64>,
    /// 进度时间戳（毫秒）
    #[serde(default, deserialize_with = "lenient_opt_i64")]
    pub progress_ts: Option<i64>,
}

/// ABL `on_send_rtp_progress` 事件：SendRtp 推流进度（每 N 包一次）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendRtpProgressData {
    pub app: Option<String>,
    pub stream: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt_u64")]
    pub total_sent: Option<u64>,
    #[serde(default, deserialize_with = "lenient_opt_u64")]
    pub bytes_sent: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtpServerStartedData {
    pub stream_id: String,
    pub port: Option<u16>,
    pub app: Option<String>,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChangedByAppData {
    pub schema: String,
    pub app: String,
    pub stream: String,
    pub vhost: String,
    #[serde(default, alias = "mediaServerId")]
    pub media_server_id: Option<String>,
}

// =====================================================================
// ZlmHookEvent 枚举（Phase 4.1）
//
// 所有 ZLM hook 事件以枚举形式表达，便于 dispatcher 严格匹配及前端按需订阅。
// `from_hook_name` 将 ZLM 字符串 hook 名（如 "on_stream_changed"）解析为枚举；
// `default_response` 返回统一的成功响应结构。
// =====================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZlmHookEvent {
    ServerStarted,
    ServerKeepalive,
    StreamChanged,
    StreamNotFound,
    StreamNoneReader,
    StreamStarted,
    Publish,
    Play,
    RtpServerStarted,
    RtpServerTimeout,
    SendRtpStopped,
    RecordMp4,
    RecordProgress,
    FlowReport,
    Unknown,
}

impl ZlmHookEvent {
    pub fn from_hook_name(name: &str) -> Self {
        match name {
            "on_server_started" => Self::ServerStarted,
            "on_server_keepalive" => Self::ServerKeepalive,
            "on_stream_changed" => Self::StreamChanged,
            "on_stream_not_found" => Self::StreamNotFound,
            "on_stream_none_reader" => Self::StreamNoneReader,
            "on_stream_started" => Self::StreamStarted,
            "on_publish" => Self::Publish,
            "on_play" => Self::Play,
            "on_rtp_server_started" => Self::RtpServerStarted,
            "on_rtp_server_timeout" => Self::RtpServerTimeout,
            "on_send_rtp_stopped" => Self::SendRtpStopped,
            "on_record_mp4" | "on_record_file" => Self::RecordMp4,
            "on_record_progress" => Self::RecordProgress,
            "on_flow_report" => Self::FlowReport,
            _ => Self::Unknown,
        }
    }

    /// 统一的默认成功响应：前端只需 `code === 0` 即视为成功。
    pub fn default_response(&self) -> serde_json::Value {
        serde_json::json!({"code": 0, "msg": "success"})
    }
}

/// 把配置里的"单个 hook 地址"归一化成服务器根地址。
///
/// 配置项 `hook_url` 历史上是**一个**地址（默认 `…/api/zlm/hook`），但真实
/// ZLMediaKit 的 hook 请求体里**没有 `hook_name`**，事件类型完全由 URL 决定
/// （见 `hook_routes::handle_hook_event` 的说明与官方文档）。因此必须为每个
/// 事件生成各自的 `/api/hook/<event>` 地址。
pub fn hook_base_url(configured: &str) -> String {
    let trimmed = configured.trim().trim_end_matches('/');
    for suffix in ["/api/zlm/hook", "/api/hook"] {
        if let Some(pos) = trimmed.rfind(suffix) {
            return trimmed[..pos].trim_end_matches('/').to_string();
        }
    }
    trimmed.to_string()
}

/// 某个 hook 事件的回调地址。
pub fn hook_event_url(base: &str, event: &str) -> String {
    format!("{}/api/hook/{}", base.trim_end_matches('/'), event)
}

/// 需要下发配置给 ZLM 的全部 hook 事件。
///
/// 与 `hook_routes::hook_routes()` 暴露的路由**一一对应**：每个事件都有自己的
/// URL，ZLM 才知道自己在触发什么；配了却没人处理的事件（或反之）都会造成
/// "接口回 200 但什么也没发生"。
pub const CONFIGURED_HOOK_EVENTS: &[&str] = &[
    "on_server_started",
    "on_server_keepalive",
    "on_stream_changed",
    "on_stream_not_found",
    "on_stream_none_reader",
    "on_stream_started",
    "on_publish",
    "on_play",
    "on_rtp_server_started",
    "on_rtp_server_timeout",
    "on_send_rtp_stopped",
    "on_record_mp4",
    "on_record_hls",
    "on_flow_report",
    "on_rtp_playlist",
    "on_record_progress",
    "on_send_rtp_progress",
];

/// 构造 `<hook.xxx, url>` 配置项列表（含 `hook.enable` 与 `hook.admin_params`）。
///
/// `secret` 会被写进 `hook.admin_params` —— ZLM 会把该参数**附加到每个 hook
/// 请求的 URL 上**（官方文档：`admin_params=secret=xxx`），而不是放进 body。
/// 不配置它时，ZLM 会用它自己 config.ini 里的默认值，与我们节点的 secret
/// 对不上 → 带鉴权的 `on_publish` / `on_play` 全部被我们拒绝 → ZLM 拒绝一切
/// 推流与播放。
pub fn hook_config_items(configured_hook_url: &str, secret: &str) -> Vec<(String, String)> {
    let base = hook_base_url(configured_hook_url);
    let mut items = vec![
        ("hook.enable".to_string(), "1".to_string()),
        (
            "hook.admin_params".to_string(),
            format!("secret={}", secret),
        ),
        // ZLM 的 hook 超时（秒）：默认 10s，显式收紧到 5s，
        // 避免 ZLM 因为慢回调而长时间阻塞推流/播放鉴权。
        ("hook.timeoutSec".to_string(), "5".to_string()),
    ];
    for event in CONFIGURED_HOOK_EVENTS {
        // secret 直接放进**每个事件 URL** 的查询串。
        //
        // 官方文档里 ZLM 用 `[hook] admin_params` 把 secret 附到 hook 请求上，
        // 但**当前镜像（master, 2026-08）的 config.ini 里没有 admin_params 这个键**
        // —— 下发它会被 ZLM 忽略（回读值为空），于是钩子请求不带 secret，
        // 被后端以 "hook auth: secret mismatch" 拒掉，
        // 表现为"INVITE 200 OK 之后永远等不到媒体就绪"。
        items.push((
            format!("hook.{}", event),
            hook_event_url_with_secret(&base, event, secret),
        ));
    }
    items
}

/// 事件 URL 上带 secret：`<base>/api/hook/<event>?secret=<urlencoded>`。
///
/// 与 `hook_event_url` 分开是为了让"不带鉴权的 URL"仍然可用于日志/测试断言。
pub fn hook_event_url_with_secret(base: &str, event: &str, secret: &str) -> String {
    format!(
        "{}?secret={}",
        hook_event_url(base, event),
        url_encode(secret)
    )
}

/// 极简 percent-encoding（只处理会破坏查询串的字符）。
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 从 stream_id 解析 `(device_id, channel_id)`。
///
/// 转发到 `StreamReconnectManager::parse_stream_id`（唯一实现）——
/// 此前这里另有一份只认 `$` / `/` 的版本，而本平台的流名是
/// `{device}_{channel}`（下划线），导致所有基于它的分支对自家流全部失效。
fn parse_stream_id(stream: &str) -> Option<(String, String)> {
    crate::sip::gb28181::stream_reconnect::StreamReconnectManager::parse_stream_id(stream)
}

fn parse_record_time_ms(value: &str) -> i64 {
    if let Ok(ts) = value.parse::<i64>() {
        if ts > 1_000_000_000_000 {
            return ts;
        }
        if ts > 1_000_000_000 {
            return ts * 1000;
        }
    }

    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S"))
        .map(|dt| dt.and_utc().timestamp_millis())
        .unwrap_or_else(|_| chrono::Utc::now().timestamp_millis())
}

async fn save_record(
    state: &AppState,
    media_server_id: Option<String>,
    app: String,
    stream: String,
    file_name: String,
    folder: Option<String>,
    file_path: String,
    file_size: u64,
    file_duration: f64,
    file_create_time: String,
) {
    let start_time = parse_record_time_ms(&file_create_time);
    let duration_ms = (file_duration.max(0.0) * 1000.0).round() as i64;
    let end_time = start_time + duration_ms;
    let server_id = state
        .config
        .user_settings
        .as_ref()
        .and_then(|settings| settings.server_id.clone());

    let record = CloudRecordInsert {
        app,
        stream,
        call_id: Some(file_name.clone()),
        start_time: Some(start_time),
        end_time: Some(end_time),
        media_server_id,
        server_id,
        file_name: Some(file_name),
        folder,
        file_path: Some(file_path),
        file_size: Some(file_size.min(i64::MAX as u64) as i64),
        time_len: Some(file_duration),
    };

    if let Err(e) = cloud_record::insert(&state.pool, &record).await {
        tracing::warn!("Failed to save cloud record: {}", e);
    }
}

/// 把 ZLM 的**绝对**流数写回 StateStore。
///
/// `absolute = None` 表示**问不到**（ZLM 不可达 / 节点未知）—— 此时**保持原值**
/// （不动 StateStore），绝不用猜的增量去覆盖。
///
/// 写绝对值而不是做增量，是因为增量路径有两个洞：① `regist=true` 无条件 +1
/// （不判断该流是否已计入），重复事件会让计数虚高，而配对的 `regist=false` 只
/// -1 ⇒ 差额**永久留在计数里**；② 减法饱和在 0，多余的注销会**吞掉后续其它流
/// 的减法**。而 `select_least_loaded` 直接按这个计数选节点 ⇒ 计数偏高会让该
/// 节点被长期跳过。
///
/// 返回是否真的写了。
fn apply_absolute_stream_count(
    state_store: &crate::state_store::StateStore,
    media_server_id: &str,
    absolute: Option<i64>,
) -> bool {
    let Some(count) = absolute else {
        return false;
    };
    match state_store.get_media_server(media_server_id) {
        Some(mut s) => {
            s.stream_count = count;
            s.last_keepalive = chrono::Utc::now();
            state_store.set_media_server(media_server_id, s);
        }
        None => {
            state_store.set_media_server(
                media_server_id,
                crate::state_store::MediaServerLoad {
                    server_id: media_server_id.to_string(),
                    stream_count: count,
                    rtp_server_count: 0,
                    online: true,
                    last_keepalive: chrono::Utc::now(),
                },
            );
        }
    }
    true
}

/// Capture the original dialog before scheduling the ZLM check: unregister events
/// carry no generation identifier and can arrive after a replacement stream starts.
async fn schedule_stream_loss_check(state: &AppState, data: &StreamChangedData) {
    if data.register || data.app != "rtp" || data.vhost != "__defaultVhost__" {
        return;
    }
    schedule_media_loss_check(state, &data.stream, None, data.media_server_id.as_deref()).await;
}

// GB SIP media sessions currently allocate their RTP server on the primary
// client. A same-named source on another node cannot confirm media arrival.
fn is_primary_media_node(state: &AppState, server_id: Option<&str>) -> bool {
    let Some(client) = state.zlm_client.as_ref() else {
        return false;
    };
    let Some(server_id) = server_id else {
        return false;
    };
    state.zlm_server_id(client).as_deref() == Some(server_id)
}

/// 配置的 ZLM 收流超时；配置里没有 `[zlm]` 段时用默认值。
fn rtp_server_timeout(state: &AppState) -> std::time::Duration {
    std::time::Duration::from_secs(
        state
            .config
            .zlm
            .as_ref()
            .map_or(crate::config::DEFAULT_RTP_SERVER_TIMEOUT_SECS, |zlm| {
                zlm.rtp_server_timeout_secs
            }),
    )
}

/// 这条超时回调是否属于同一个流名上的**上一个**对话；是则给出原因。
///
/// 流名 `{设备}_{通道}` 每个对话都在复用，按流名只会找到新对话。回调里能对上
/// 当前对话的只有收流端口：它是平台自己申请的，而上一个对话的超时报的一定是
/// 上一个对话的端口。端口也有可能被新对话原样拿到（端口池只有一百来个），这时
/// 看时间：ZLM 要在端口打开 `rtp_server_timeout_secs` 秒之后才发超时，更早到的
/// 只可能是上一个对话留下的。
///
/// 判断不了就不拦——回调没带端口，或这个进程没打开过它（比如重启之后）——
/// 交给后面的监听检查。两道闸都过了也不能百分百确定是当前对话的：端口刚被复用、
/// 上一个对话的重试又恰好晚于新对话的窗口时仍然分不出来。
fn stale_rtp_timeout_reason(
    state: &AppState,
    session: &crate::sip::gb28181::invite_session::InviteSession,
    callback_port: Option<u16>,
    media_server_id: Option<&str>,
) -> Option<&'static str> {
    let port = callback_port?;
    if let Some(own_port) = session.rtp_port {
        if own_port != port {
            return Some("回调的收流端口与当前对话的不同");
        }
    }
    let client = state.get_zlm_client(Some(media_server_id?))?;
    let opened_at = client.rtp_port_opened_at(port)?;
    (opened_at + rtp_server_timeout(state) > std::time::Instant::now())
        .then_some("回调到达得比收流超时窗口还早")
}

/// ZLM reports that the media of a GB dialog is gone: `on_rtp_server_timeout`, or
/// `on_stream_changed` with `register=false`. Every dialog type goes through here:
/// live (invited by the platform or pushed by a device), playback and download.
///
/// Until 2026-11-25 only live had the node check and the stale-callback gates; a
/// playback or download was ended by stream name straight from the timeout hook,
/// with no check at all, and an unregister event did not reach it. So a late
/// callback or one from another node could end a healthy dialog.
async fn schedule_media_loss_check(
    state: &AppState,
    stream_id: &str,
    callback_port: Option<u16>,
    media_server_id: Option<&str>,
) {
    use crate::sip::gb28181::invite_session::InviteSessionStatus;
    let (Some(sip), Some(zlm), Some(server_id)) = (
        state.sip_server.as_ref(),
        state.zlm_client.as_ref(),
        media_server_id,
    ) else {
        return;
    };
    // GB SIP media sessions currently allocate their RTP server on the primary
    // client. A same-named source on another node cannot confirm media arrival.
    if state.zlm_server_id(zlm).as_deref() != Some(server_id) {
        return;
    }
    let Some(session) = sip
        .invite_session_manager()
        .get_by_zlm_stream_id(stream_id)
        .await
    else {
        return;
    };
    if session.status != InviteSessionStatus::Active {
        return;
    }
    if let Some(reason) = stale_rtp_timeout_reason(state, &session, callback_port, media_server_id)
    {
        tracing::info!(
            stream = %stream_id,
            callback_port = ?callback_port,
            dialog_port = ?session.rtp_port,
            reason,
            "忽略不属于当前对话的 RTP 超时回调"
        );
        return;
    }
    let sip = sip.clone();
    let zlm = zlm.clone();
    let playback_manager = state.playback_manager.clone();
    let stream = stream_id.to_owned();
    tokio::spawn(async move {
        // ZLM can emit unregister before it removes the associated RTP listener.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        match zlm.list_rtp_servers().await {
            Ok(servers) if !servers.iter().any(|server| server.stream_id == stream) => {
                end_dialog_after_media_loss(&sip, playback_manager.as_deref(), &session, &stream)
                    .await;
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                "Cannot verify RTP listener for stream={}: {}",
                stream,
                error
            ),
        }
    });
}

/// The listener is gone, so the dialog's media really is lost: end the dialog with
/// one BYE. A playback also leaves the playback list, or — when its BYE could not be
/// sent — stays there marked for retry.
async fn end_dialog_after_media_loss(
    sip: &crate::sip::SipServer,
    playback_manager: Option<&crate::handlers::playback::PlaybackManager>,
    session: &crate::sip::gb28181::invite_session::InviteSession,
    stream_id: &str,
) {
    use crate::sip::gb28181::invite_session::StreamType;
    let result = sip
        .end_dialog_for_media_loss(&session.call_id, stream_id, session.stream_type.clone())
        .await;
    if session.stream_type != StreamType::Playback {
        if let Err(error) = result {
            tracing::warn!(
                "Media-loss BYE for {:?} dialog {} could not be sent: {}",
                session.stream_type,
                session.call_id,
                error
            );
        }
        return;
    }
    let Some(manager) = playback_manager else {
        return;
    };
    match result {
        // Somebody else holds the dialog (a stop in progress, or another report of
        // the same loss): they finish it, including the playback list entry.
        Ok(None) => {}
        Ok(Some(_)) => {
            manager.remove(stream_id).await;
        }
        Err(error) => {
            tracing::warn!(
                "Playback {} lost its media but its BYE could not be sent; left for retry: {}",
                session.call_id,
                error
            );
            if let Some(entry) = manager.get(stream_id).await {
                manager.mark_cleanup_pending(entry).await;
            }
        }
    }
}

async fn sync_stream_changed(state: &AppState, data: &StreamChangedData) {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let media_server_id = data.media_server_id.as_deref();

    match stream_push::update_pushing_status_by_app_stream(
        &state.pool,
        &data.app,
        &data.stream,
        media_server_id,
        data.register,
        &now,
    )
    .await
    {
        Ok(affected) if affected > 0 => {
            tracing::debug!(
                "Stream push status synced: {}/{} pushing={}",
                data.app,
                data.stream,
                data.register
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("Failed to sync stream push status: {}", e),
    }

    match stream_proxy::update_pulling_status_by_app_stream(
        &state.pool,
        &data.app,
        &data.stream,
        media_server_id,
        data.register,
        &now,
    )
    .await
    {
        Ok(affected) if affected > 0 => {
            tracing::debug!(
                "Stream proxy status synced: {}/{} pulling={}",
                data.app,
                data.stream,
                data.register
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("Failed to sync stream proxy status: {}", e),
    }

    // Phase 7.1: media_server stream_count now goes through StateStore so it's
    // available to select_least_loaded_server_filtered even on single-node deploys.
    if let Some(media_server_id) = media_server_id {
        // **绝对值覆盖，而不是增量 +1/-1**（修复 B43）。
        //
        // 增量计数有两个洞：
        // ① `regist=true` 无条件 +1（**不判断该流是否已计入**）—— 同一路流
        //    重注册、或事件被投递两次，都会让计数 +1，而配对的 `regist=false`
        //    只 -1 ⇒ 差额**永久留在计数里**；
        // ② 减法饱和在 0 —— 多余的注销会把计数压到 0 并**吞掉后续其它流的
        //    减法**，同样让计数偏高。
        // 唯一的绝对值校正路径（`on_flow_report`）需要**有连接断开事件**才会
        // 发生 —— 长期没有播放器的节点永远得不到校正。计数偏高后
        // `select_least_loaded` 永远把该节点排在最后，新流被持续挤到别处。
        //
        // 改为直接问 ZLM 要**绝对流数**（与 `on_flow_report` 路径同一口径）；
        // 问不到就**保持原值**（不动 StateStore），绝不用猜的增量去覆盖。
        let absolute: Option<i64> = match state.get_zlm_client(Some(media_server_id)) {
            Some(client) => match client.get_media_list(None, None, None).await {
                Ok(list) => Some(crate::zlm::types::count_distinct_media_streams(&list) as i64),
                Err(e) => {
                    tracing::warn!(
                        "stream_changed: getMediaList 失败，保持既有流数量 server={}: {}",
                        media_server_id,
                        e
                    );
                    None
                }
            },
            None => None,
        };
        apply_absolute_stream_count(&state.state_store, media_server_id, absolute);
    }
    // Update global active stream metrics
    if let Some(ref zlm) = state.zlm_client {
        if let Ok(streams) = zlm.get_media_list(None, None, None).await {
            crate::metrics::set_active_streams(crate::zlm::types::count_distinct_media_streams(
                &streams,
            ));
        }
    }

    // Phase 3.1: 当 RTP 流注册时，通知 media_waiter_manager
    // 让 play_start 等媒体到达的 handler 收到 MediaReady 后返回。
    if data.register && data.app == "rtp" && data.vhost == "__defaultVhost__" {
        if let Some(sip_server) = state
            .sip_server
            .as_ref()
            .filter(|_| is_primary_media_node(state, data.media_server_id.as_deref()))
        {
            let sip = sip_server.as_ref();
            let resolved = sip
                .media_waiter_manager()
                .resolve_by_stream(&data.stream, &data.app);
            tracing::debug!(
                "on_stream_changed rtp/{} register=true media_waiter resolved={}",
                data.stream,
                resolved
            );
        }

        // Phase 6.3: 如果 stream 命名以 "jt1078_" 开头，路由到 JtMediaSessionManager
        if data.stream.starts_with("jt1078_") {
            // Format: jt1078_{phone}_{channel_id}
            let rest = data.stream.trim_start_matches("jt1078_");
            let parts: Vec<&str> = rest.splitn(2, '_').collect();
            if parts.len() == 2 {
                let phone = parts[0].to_string();
                let channel_id: u8 = parts[1].parse().unwrap_or(0);
                let mgr_guard = state.jt1078_manager.read().await;
                if let Some(m) = mgr_guard.as_ref() {
                    let resolved =
                        m.media_session_manager()
                            .resolve_waiter(&phone, channel_id, &data.stream);
                    tracing::info!(
                        "6.3 on_stream_changed routed to JtMediaSessionManager: phone={} ch={} resolved={}",
                        phone, channel_id, resolved
                    );
                }
            }
        }
    }

    // 下载会话的状态机：inviting → downloading →（流结束）completed。
    //
    // 通过 stream_id 的 `download_` 前缀识别（与 `gb_record_download_start`
    // 的命名一致）。此前只处理了**上线**：流起来后置为 downloading，
    // 而设备推完流下线（`regist=false`）时什么都不做 —— 下载会话永远停在
    // "downloading"，前端进度条不会结束，用户也不知道文件已经就绪。
    if data.stream.starts_with("download_") {
        if let Some(ref dm) = state.download_manager {
            if let Some(session) = dm.get_by_zlm_stream(&data.stream).await {
                if data.register {
                    tracing::info!(
                        "Download stream ready: session={} stream={}",
                        session.stream_id,
                        data.stream
                    );
                    dm.update_progress_percent(&session.stream_id, 0.0, "downloading")
                        .await;
                } else {
                    // 流注销 == 设备推完。ZLM 侧的 MP4 收尾由
                    // on_record_mp4 回调补齐（此处先把会话标记为完成，
                    // 让 /progress 能给出终态）。
                    tracing::info!(
                        "Download stream finished: session={} stream={}",
                        session.stream_id,
                        data.stream
                    );
                    dm.update_progress_percent(&session.stream_id, 100.0, "completed")
                        .await;
                }
            }
        }
    }
}

fn should_skip_discovered_push(app: &str) -> bool {
    matches!(
        app.to_ascii_lowercase().as_str(),
        "rtp" | "gb_playback" | "playback" | "download"
    )
}

async fn register_published_stream(state: &AppState, data: &PublishData) {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let media_server_id = data.media_server_id.as_deref();

    match stream_proxy::get_by_app_stream(&state.pool, &data.app, &data.stream).await {
        Ok(Some(proxy)) => {
            if let Err(e) = stream_proxy::update_pulling_status_by_app_stream(
                &state.pool,
                &data.app,
                &data.stream,
                media_server_id,
                true,
                &now,
            )
            .await
            {
                tracing::warn!("Failed to mark proxy as pulling: {}", e);
            } else {
                tracing::debug!(
                    "Published stream matched proxy id={} {}/{}",
                    proxy.id,
                    data.app,
                    data.stream
                );
            }
            return;
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("Failed to query stream proxy for publish event: {}", e),
    }

    if should_skip_discovered_push(&data.app) {
        return;
    }

    let server_id = state
        .config
        .user_settings
        .as_ref()
        .and_then(|settings| settings.server_id.as_deref());

    if let Err(e) = stream_push::upsert_discovered(
        &state.pool,
        &data.app,
        &data.stream,
        media_server_id,
        server_id,
        &now,
    )
    .await
    {
        tracing::warn!("Failed to register discovered push stream: {}", e);
    }
}

/// 将 ZLM `on_flow_report` 上报的**权威绝对流数**同步到 `StateStore`。
///
/// `streams` 是绝对计数，因此直接覆盖 `stream_count` —— 除同步外，还能纠正
/// `on_stream_changed` 增减路径可能累积的漂移（例如漏收 unregister 事件）。
///
/// 无人观看关流决策的结果。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IdleStreamDecision {
    /// 是否让 ZLM 关闭该流（即响应里的顶层 `close`）。
    pub close: bool,
    /// 决策原因，写进响应 `msg` 与日志，便于现场排查"为什么没关/为什么关了"。
    pub reason: String,
    pub device_id: Option<String>,
    pub channel_id: Option<String>,
}

impl IdleStreamDecision {
    fn keep(reason: impl Into<String>) -> Self {
        Self {
            close: false,
            reason: reason.into(),
            device_id: None,
            channel_id: None,
        }
    }
}

/// ZLM hook 的成功响应。
///
/// **必须是顶层 `code`**：ZLMediaKit 直接读响应对象的 `code` 字段来决定
/// 是否放行（`on_publish` / `on_play`），包进 `ApiResult` 的 `data` 里它读不到。
pub(crate) fn hook_ok_response() -> serde_json::Value {
    serde_json::json!({ "code": 0, "msg": "success" })
}

/// ZLM hook 的失败响应（鉴权不通过）。非 0 的顶层 `code` 会让 ZLM
/// 拒绝推流 / 拒绝播放。
pub(crate) fn hook_error_response(msg: &str) -> serde_json::Value {
    serde_json::json!({ "code": -1, "msg": msg })
}

/// `on_stream_none_reader` 的响应：`close` 同样必须在**顶层**。
///
/// 官方文档：该事件"可以选择是否关闭无人观看的流"，响应为
/// `{"code":0,"close":true|false}`。此前本项目把它包在
/// `ApiResult.data` 里返回，ZLM 读不到 `close`，按默认 `false` 处理 ——
/// 无人观看自动关流**从未生效**。
pub(crate) fn none_reader_response(decision: &IdleStreamDecision) -> serde_json::Value {
    serde_json::json!({
        "code": 0,
        "close": decision.close,
        "msg": decision.reason,
    })
}

/// 判断一个「无人观看」的流是否应该由 ZLM 关闭。
///
/// 判定顺序（先否决、后放行），全部基于**可观测事实**，不猜：
///
/// 1. 不是国标流（推流/拉流代理）→ 不关。它没有"设备端要停"的语义，
///    由用户在推流/代理页面显式停止。
/// 2. ZLM 报告该流仍有 reader（含 hls/mp4 之类内部消费者）→ 不关。
///    这解决了 hook 与播放器连接之间的竞态：`/api/play/start` 先开流、
///    前端随后才挂播放器，这段时间里 `close=true` 会把刚建好的流掐掉。
/// 3. ZLM 正在对该流录像 → 不关（否则录像被截断）。
/// 4. 正在向级联上级平台推流（SendRtp 会话）→ 不关。
/// 5. 平台下发的 `Record` 云录像指令仍在生效 → 不关。
/// 6. 其余国标流（实时点播 / 回放 / 下载）→ 关闭，并给设备发 BYE。
async fn decide_idle_stream(state: &AppState, data: &StreamNoneReaderData) -> IdleStreamDecision {
    let Some((device_id, channel_id)) = parse_stream_id(&data.stream) else {
        return IdleStreamDecision::keep("非国标流（推流/拉流代理），交由用户停止");
    };

    let Some(client) = data
        .media_server_id
        .as_deref()
        .and_then(|id| state.zlm_clients.get(id))
    else {
        return IdleStreamDecision::keep("无法确定媒体节点，保持直播");
    };

    // 2. ZLM 侧真实 reader 数
    {
        match client
            .get_media_info(&data.schema, "__defaultVhost__", &data.app, &data.stream)
            .await
        {
            Ok(Some(info)) if info.total_reader_count > 0 || info.reader_count > 0 => {
                return IdleStreamDecision::keep(format!(
                    "仍有观看者（reader={}/{}）",
                    info.reader_count, info.total_reader_count
                ));
            }
            Ok(None) => return IdleStreamDecision::keep("媒体流不存在或状态不可确认"),
            Ok(Some(_)) => {}
            Err(e) => {
                // 查不到观看者数量时**不能**当成"没人看"：关流会发 BYE 停掉
                // 设备推流，是破坏性动作。无法确认就保持 —— 宁可让 ZLM
                // 自己按 `general.streamNoneReaderDelayMS` 兜底，也不能误杀
                // 正在播放的流。
                return IdleStreamDecision::keep(format!(
                    "无法确认观看者数量（getMediaInfo 失败: {}）",
                    e
                ));
            }
        }

        // 3. 正在录像
        let protect_hls = state
            .config
            .zlm
            .as_ref()
            .map_or(true, |zlm| zlm.idle_hls_is_recording);
        let recording = if protect_hls {
            client
                .is_recording("__defaultVhost__", &data.app, &data.stream)
                .await
        } else {
            client
                .is_mp4_recording("__defaultVhost__", &data.app, &data.stream)
                .await
        };
        match recording {
            Ok(true) => return IdleStreamDecision::keep("ZLM 正在录像"),
            Ok(false) => {}
            Err(e) => {
                // 同上：确认不了录像状态就不做破坏性操作
                return IdleStreamDecision::keep(format!(
                    "无法确认录像状态（isRecording 失败: {}）",
                    e
                ));
            }
        }
    }

    // 4. 正在向级联平台推流
    //
    // SendRtp 会话按通道索引（`SendRtpSession` 里没有 ZLM stream_id 字段，
    // 级联推的是"这个通道的流"），所以按 channel_id 判定即可覆盖实时与回放。
    if let Some(ref sip_server) = state.sip_server {
        let sip = sip_server.as_ref();
        if !sip
            .send_rtp_manager()
            .get_by_channel(&channel_id)
            .is_empty()
        {
            return IdleStreamDecision::keep("正在向级联上级平台推流");
        }
    }

    // 5. 平台下发的云录像指令（Record/StopRecord）
    if state
        .state_store
        .get_recording(&device_id, &channel_id)
        .is_some()
    {
        return IdleStreamDecision::keep("云录像指令生效中");
    }

    // 6. 可以关
    let mut decision = IdleStreamDecision::keep("无人观看，回收资源");
    decision.close = true;
    decision.device_id = Some(device_id);
    decision.channel_id = Some(channel_id);
    decision
}

/// 真正回收一路无人观看的国标流。
///
/// 必须同时做两件事，缺一不可：
///
/// * **给设备发 BYE**：否则设备会继续往已关闭的端口推 RTP（国标设备不会
///   因为平台关闭了流就自己停）；
/// * **关闭 ZLM 收流端口**（`closeRtpServer`）：`close=true` 只让 ZLM 释放
///   media source，`openRtpServer` 开的那个 UDP/TCP 收流端口仍在监听，
///   不关就会一直占着端口和线程。
async fn close_idle_rtp_with_retry(
    client: &crate::zlm::ZlmClient,
    stream_id: &str,
) -> anyhow::Result<()> {
    for attempt in 0..3 {
        match client.close_rtp_server(stream_id).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt < 2 && error.is::<crate::zlm::client::CloseRtpRejected>() => {
                tracing::warn!(%stream_id, attempt = attempt + 1, %error, "ZLM 明确拒绝关闭 RTP，稍后重试");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("retry loop always returns")
}

async fn close_idle_stream(
    state: &AppState,
    decision: &IdleStreamDecision,
    call_id: &str,
    stream_id: &str,
) -> bool {
    let (Some(device_id), Some(channel_id)) = (
        decision.device_id.as_deref(),
        decision.channel_id.as_deref(),
    ) else {
        return false;
    };

    if let Some(ref sip_server) = state.sip_server {
        let sip = sip_server.as_ref();
        if sip
            .invite_session_manager()
            .get(call_id)
            .await
            .is_some_and(|session| {
                session.stream_type != crate::sip::gb28181::invite_session::StreamType::Play
            })
        {
            return sip.send_session_bye_by_call_id(call_id).await.is_ok();
        }
        match sip.send_bye_for_live_cleanup(call_id, stream_id).await {
            Ok(Some(call_id)) => {
                tracing::info!(
                    "none_reader: 已向设备发 BYE device={} channel={} call_id={}",
                    device_id,
                    channel_id,
                    call_id
                );
                if let Some(client) = state.zlm_client.as_ref() {
                    return match close_idle_rtp_with_retry(client, stream_id).await {
                        Ok(()) => true,
                        Err(error) => {
                            // 三次都被拒绝：留给后台重试队列接着试。
                            client.cleanup_queue().enqueue(
                                stream_id,
                                None,
                                crate::zlm::cleanup_queue::AFTER_IDLE_RECLAIM,
                                tokio::time::Instant::now(),
                            );
                            tracing::warn!(
                                "none_reader: RTP 清理失败，稍后重试 stream={}: {}",
                                stream_id,
                                error
                            );
                            false
                        }
                    };
                }
                return false;
            }
            Ok(None) => tracing::warn!("none_reader: 直播会话已变化 call_id={}", call_id),
            Err(e) => tracing::warn!(
                "none_reader: 设备 BYE 发送失败 device={} channel={}: {}",
                device_id,
                channel_id,
                e
            ),
        }
    } else {
        tracing::warn!(
            "none_reader: SIP server 未就绪，无法给 {}/{} 发 BYE",
            device_id,
            channel_id
        );
    }

    false
}

/// 语义细节：
/// - **已存在**的条目只更新 `stream_count` / `last_keepalive`，不触碰 `online` 与
///   `rtp_server_count`。这一点很重要：内存后端的 filtered 选择会按 `online` 过滤
///   （见 `state_store.rs::media_server_select_least_loaded_filtered`），
///   若在此处强行置 `online = true`，会把已判离线的节点重新变成候选。
/// - **不存在**的条目按「刚上报过即在线」新建，`online: true`。
///
/// 2026-09-11：原先此逻辑写的是 Redis `gb:ms:streams:*` 计数（`cache` 模块）。
/// 该模块已与 StateStore 完全重复并删除，此处为迁移后的唯一状态源。
fn sync_media_server_stream_count(
    store: &crate::state_store::StateStore,
    media_server_id: &str,
    streams: i64,
) {
    let mut load =
        store
            .get_media_server(media_server_id)
            .unwrap_or(crate::state_store::MediaServerLoad {
                server_id: media_server_id.to_string(),
                stream_count: 0,
                rtp_server_count: 0,
                online: true,
                last_keepalive: chrono::Utc::now(),
            });
    load.stream_count = streams;
    load.last_keepalive = chrono::Utc::now();
    store.set_media_server(media_server_id, load);
}

/// ZLM Webhook 的统一入口（单路径 `/api/zlm/hook`）。
///
/// # 响应契约（重要）
///
/// 返回的是**顶层扁平 JSON**，不是 `ApiResult` 信封。
/// 真实 ZLMediaKit 直接读**顶层**字段：
///
/// * `code`：`0` 表示放行（`on_publish` / `on_play` 的鉴权结论）；非 0 拒绝。
/// * `close`：`on_stream_none_reader` 专用，`true` 表示让 ZLM 关闭该无人流。
/// * `auto_close`：`on_publish` 可选，控制该流后续无人观看时是否直接关闭。
///
/// 此前所有 hook 都返回 `{"code":0,"msg":"成功","data":{...}}` —— `code` 恰好在
/// 顶层所以鉴权看着是对的，但 `close` 被埋进 `data` 里，ZLM 读不到，
/// 于是「无人观看自动关流」永远不生效（ZLM 侧取默认 `false`）。
#[utoipa::path(
    post,
    path = "/api/zlm/hook",
    tag = "media-server",
    operation_id = "zlm_hook",
    summary = "ZLMediaKit 事件回调（公开端点，由 ZLM 调用）",
    description = "请求体是 ZLM 的扁平 JSON，`hook_name` 可能缺失（事件类型由各自配置的 URL 决定）。\n响应**不是**统一信封：`code`/`close`/`auto_close` 必须在顶层，ZLM 才读得到。",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "hook 处理结果（顶层 code/close）", body = serde_json::Value),
    ),
)]
pub async fn handle_webhook(
    State(state): State<AppState>,
    raw_query: axum::extract::RawQuery,
    Json(event): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let query = raw_query.0;
    handle_webhook_inner(&state, event, query.as_deref()).await
}

/// 从查询串里取 `secret`。
///
/// 真实 ZLMediaKit 通过 `[hook] admin_params` 把 secret 作为**URL 查询参数**
/// 附带在每个 hook 请求上（默认 `admin_params=secret=xxx`，见官方文档），
/// 而 **body 里没有 `secret` 字段**。此前只从 body 读 → 所有带鉴权的
/// `on_publish` / `on_play` 一律返回 "secret mismatch"，
/// ZLM 因此**拒绝一切推流与播放**。
fn secret_from_query(query: Option<&str>) -> Option<String> {
    let q = query?;
    for kv in q.split('&') {
        let (k, v) = match kv.split_once('=') {
            Some(pair) => pair,
            None => continue,
        };
        if k == "secret" {
            return Some(percent_decode(v));
        }
    }
    None
}

/// 最小化百分号解码（ZLM 的 secret 可能是 base64，含 `+/=`）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn record_authenticated_hook_summary(
    state: &AppState,
    kind: crate::zlm::hook_diagnostics::HookKind,
    event: &serde_json::Value,
    app: &str,
    stream: &str,
    schema: &str,
) {
    // 鉴权放行不等于来源可证：空 secret 的兼容模式不会留下诊断快照。
    let media_server_id = event.get("mediaServerId").and_then(|v| v.as_str());
    let Some(client) = state.get_zlm_client(media_server_id) else {
        return;
    };
    if client.secret.is_empty() {
        return;
    }
    fn without_secret<'a>(value: Option<&'a str>, secret: &str) -> Option<&'a str> {
        value.filter(|text| !text.contains(secret))
    }
    let summary = crate::zlm::hook_diagnostics::HookSummary::new(
        kind,
        without_secret(media_server_id, &client.secret),
        without_secret(Some(app), &client.secret),
        without_secret(Some(stream), &client.secret),
        without_secret(Some(schema), &client.secret),
    );
    state.hook_diagnostics.record(kind, summary);
}

pub(crate) async fn handle_webhook_inner(
    state: &AppState,
    event: serde_json::Value,
    query: Option<&str>,
) -> Json<serde_json::Value> {
    // B 阶段加固：鉴权对**全部** hook 事件无条件执行（此前只有 on_play / on_publish
    // 有检查，其余事件（改流、超时、无人观看、录像……）任何人都能伪造 —— 拿它们
    // 可以触发平台的自动清理或伪造流状态。真实 ZLM 经 admin_params 给每个事件
    // 都带上 secret；expected 为空时维持向后兼容放行）。
    {
        let client_ip = event.get("ip").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(resp) = check_hook_auth(state, &event, client_ip, query).await {
            return resp;
        }
    }

    let hook_name = event
        .get("hook_name")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    // hook 的响应体可以携带"让 ZLM 做什么"的指令（顶层扁平字段）。
    // 多数事件用默认的成功响应，个别事件（on_publish）需要按流补 `enable_mp4`
    // / `enable_audio` —— 见下面的分支。
    let mut response = hook_ok_response();

    match hook_name {
        "on_stream_changed" => {
            let parsed = event.get("schema").and_then(|_| {
                match serde_json::from_value::<StreamChangedData>(event.clone()) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        tracing::warn!("on_stream_changed 载荷解析失败: {} 原文={}", e, event);
                        None
                    }
                }
            });
            if let Some(data) = parsed {
                tracing::info!(
                    "Stream changed: {}/{}/{} register={}",
                    data.schema,
                    data.app,
                    data.stream,
                    data.register
                );
                schedule_stream_loss_check(&state, &data).await;
                sync_stream_changed(&state, &data).await;

                let ws_msg = serde_json::json!({
                    "type": "streamChanged",
                    "app": data.app,
                    "stream": data.stream,
                    "schema": data.schema,
                    "register": data.register,
                });
                state.ws_state.broadcast("streamChanged", ws_msg).await;
            }
        }
        "on_stream_not_found" => {
            // ZLM 在「有播放器请求了一个不存在的流」时触发本事件，
            // 官方文档说明它**不影响 ZLM 行为**（是个通知），配套
            // `on_stream_none_reader` 可以完成按需拉流。
            //
            // 本平台的按需拉流路径只有一条：**给国标设备发 INVITE**，
            // 让设备把 RTP 推到我们事先 `openRtpServer` 分配好的端口。
            //
            // 修正：此前这里在 INVITE 之后还有一段"自动拉流"兜底，
            // 用 `rtsp://{device_id}:8554/{channel_id}` 调
            // `addStreamProxy`。这是**编造出来的地址**：国标设备不会在
            // 8554 端口提供 RTSP 服务（8554 只是 ZLM 自己的 RTSP 端口），
            // 设备编号也不是主机名。该分支只会稳定地拉流失败，并
            // 掩盖真正的原因；现已删除。
            if let Some(data) = serde_json::from_value::<StreamNotFoundData>(event.clone()).ok() {
                tracing::warn!(
                    "Stream not found: {}/{}/{}",
                    data.schema,
                    data.app,
                    data.stream
                );

                // Only the primary ZLM's default RTP namespace is used by
                // GB live sessions. Other streams can share the same name.
                if data.app != "rtp"
                    || data.vhost != "__defaultVhost__"
                    || !is_primary_media_node(state, data.media_server_id.as_deref())
                {
                    return Json(hook_ok_response());
                }

                if let Some(ref sip_server) = state.sip_server {
                    let sip = sip_server.as_ref();
                    let reconnect_mgr = sip.stream_reconnect_manager();
                    // 登记到重连管理器，按退避策略持续重试
                    let should_pull = reconnect_mgr
                        .on_stream_not_found(&data.app, &data.stream)
                        .is_some();

                    // 立刻做一次按需拉起
                    if should_pull {
                        let parsed = crate::sip::gb28181::stream_reconnect::StreamReconnectManager::parse_stream_id(&data.stream);
                        if let Some((device_id, channel_id)) = parsed {
                            let sip = sip_server.clone();
                            let requested_stream = data.stream.clone();
                            tokio::spawn(async move {
                                let reconnect_mgr = sip.stream_reconnect_manager();
                                if sip.is_device_online(&device_id).await {
                                    if !reconnect_mgr.is_suppressed(&requested_stream) {
                                        match sip
                                            .start_live_stream_for_on_demand(
                                                &device_id,
                                                &channel_id,
                                                15,
                                            )
                                            .await
                                        {
                                            Ok(stream_id) => {
                                                tracing::info!(
                                                "On-demand pull started: stream={} device={} channel={}",
                                                stream_id, device_id, channel_id
                                            );
                                                reconnect_mgr.mark_success(&requested_stream);
                                            }
                                            Err(e) => {
                                                tracing::warn!(
                                                    "On-demand pull failed for {}/{}: {}",
                                                    device_id,
                                                    channel_id,
                                                    e
                                                );
                                            }
                                        }
                                    }
                                } else {
                                    tracing::debug!(
                                        "Device {} offline, skip on-demand pull",
                                        device_id
                                    );
                                }
                            });
                        }
                    }
                }
            }
        }
        "on_record_mp4" => {
            if let Some(data) = serde_json::from_value::<RecordMp4Data>(event.clone()).ok() {
                tracing::info!(
                    "MP4 recorded: {} ({} bytes)",
                    data.file_name,
                    data.file_size
                );
                // 真实 ZLM 给的是 start_time（UNIX 秒），本地格式化成可读时间
                let created = chrono::DateTime::from_timestamp(data.file_start_time, 0)
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|| {
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
                    });
                // GB28181 录像下载的产物：只登记到下载会话（供 /progress 与
                // 下载地址使用），**不进云端录像列表** —— 它是用户要的文件，
                // 不是平台录制的云录像。
                if data.stream.starts_with("download_") {
                    if let Some(ref dm) = state.download_manager {
                        if let Some(session) = dm.get_by_zlm_stream(&data.stream).await {
                            dm.set_zlm_file(
                                &session.stream_id,
                                data.file_name.clone(),
                                Some(data.file_path.clone()).filter(|p| !p.is_empty()),
                                data.folder.clone().filter(|f| !f.is_empty()),
                                data.file_size as i64,
                            )
                            .await;
                            tracing::info!(
                                "下载完成: session={} file={} size={}",
                                session.stream_id,
                                data.file_name,
                                data.file_size
                            );
                        }
                    }
                } else {
                    save_record(
                        &state,
                        data.media_server_id,
                        data.app,
                        data.stream,
                        data.file_name,
                        data.folder,
                        data.file_path,
                        data.file_size,
                        data.file_duration,
                        created,
                    )
                    .await;
                }
            }
        }
        "on_record_hls" => {
            if let Some(data) = serde_json::from_value::<RecordHlsData>(event.clone()).ok() {
                tracing::info!(
                    "HLS recorded: {} ({} bytes)",
                    data.file_name,
                    data.file_size
                );
                // 真实 ZLM 给的是 start_time（UNIX 秒），本地格式化成可读时间
                let created = chrono::DateTime::from_timestamp(data.file_start_time, 0)
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|| {
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
                    });
                save_record(
                    &state,
                    data.media_server_id,
                    data.app,
                    data.stream,
                    data.file_name,
                    data.folder,
                    data.file_path,
                    data.file_size,
                    data.file_duration,
                    created,
                )
                .await;
            }
        }
        "on_play" => {
            // 鉴权必须在**解析 body 之前**无条件执行。
            //
            // 修正：此前 `check_hook_auth` 写在 `if let Some(data) = from_value(...)`
            // 成功分支里 —— 只要 body 少了某个字段导致解析失败，就**完全跳过鉴权**
            // 并返回 {"code":0}（放行）。对一个鉴权型 hook 来说这是 fail-open：
            // 任何我们没预料到的载荷都会在无 secret 的情况下被允许播放。
            // 现在先按 body 里的 ip 字段（尽力而为）做鉴权，失败即拒绝；
            // 解析失败只影响后续的业务处理，不影响鉴权结论。
            if let Some(data) = serde_json::from_value::<PlayData>(event.clone()).ok() {
                record_authenticated_hook_summary(
                    state,
                    crate::zlm::hook_diagnostics::HookKind::Play,
                    &event,
                    &data.app,
                    &data.stream,
                    &data.schema,
                );
                tracing::info!(
                    "on_play: {}/{}/{} from {}",
                    data.schema,
                    data.app,
                    data.stream,
                    data.ip
                );
                // 从 stream_id 解析设备/通道（格式：device_id_channel_id 或 device_id$channel_id）
                if let Some((device_id, channel_id)) = parse_stream_id(&data.stream) {
                    // 播放鉴权（预留）
                    tracing::debug!("on_play: device={} channel={}", device_id, channel_id);
                }
            }
        }
        "on_publish" => {
            // 鉴权必须先做、且与 body 解析无关（理由同 on_play：此前是 fail-open）
            if let Some(data) = serde_json::from_value::<PublishData>(event.clone()).ok() {
                record_authenticated_hook_summary(
                    state,
                    crate::zlm::hook_diagnostics::HookKind::Publish,
                    &event,
                    &data.app,
                    &data.stream,
                    &data.schema,
                );
                tracing::info!(
                    "on_publish: {}/{}/{} from {}",
                    data.schema,
                    data.app,
                    data.stream,
                    data.ip
                );
                // 验证推流来源 IP 是否与注册设备匹配
                if let Some((device_id, _channel_id)) = parse_stream_id(&data.stream) {
                    if let Some(ref sip_server) = state.sip_server {
                        let sip = sip_server.as_ref();
                        if let Some(addr) = sip.device_manager().get_address(&device_id).await {
                            // 如果设备注册了 IP 且不匹配，记录但不拒绝
                            if let Ok(parsed_ip) = data.ip.parse::<std::net::IpAddr>() {
                                if addr.ip() != parsed_ip {
                                    tracing::warn!(
                                        "on_publish IP mismatch: device={} registered={} actual={}",
                                        device_id,
                                        addr.ip(),
                                        data.ip
                                    );
                                }
                            }
                        }
                    }
                }
                // `on_publish` 的响应可以带 `enable_mp4` / `enable_audio`，
                // ZLM 据此决定是否为这一路流录制 MP4 / 转音频。
                //
                //   * `download_` 前缀 = GB28181 录像下载会话 → **必须**录制 MP4，
                //     否则下载目录里永远不会出现文件（进度恒 0，最后却被
                //     on_stream_changed 判成 completed，用户拿到死链）；
                //   * 其余流按代理配置下发（等价于 addStreamProxy 的 enable_mp4
                //     / enable_audio，流被重新发布时同样生效）；
                //   * 对讲/广播不能录音（此处同样显式置 false）。
                if data.stream.starts_with("download_") {
                    response["enable_mp4"] = serde_json::json!(true);
                } else if matches!(data.app.as_str(), "gb_talk" | "gb_broadcast" | "talk") {
                    response["enable_mp4"] = serde_json::json!(false);
                    response["enable_audio"] = serde_json::json!(true);
                } else if let Ok(Some(proxy)) =
                    crate::db::stream_proxy::get_by_app_stream(&state.pool, &data.app, &data.stream)
                        .await
                {
                    response["enable_mp4"] = serde_json::json!(proxy.enable_mp4.unwrap_or(false));
                    response["enable_audio"] =
                        serde_json::json!(proxy.enable_audio.unwrap_or(false));
                }
                register_published_stream(&state, &data).await;
            }
        }
        "on_server_started" => {
            if let Some(data) = serde_json::from_value::<ServerStartedData>(event.clone()).ok() {
                tracing::info!(
                    "ZLM server started: rtsp={} rtmp={} http={} https={}",
                    data.rtsp_port,
                    data.rtmp_port,
                    data.http_port,
                    data.https_port
                );
                // Reset media server status and reconfigure hooks
                let media_server_id = event
                    .get("mediaServerId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("zlmediakit-1");

                // Phase 4.2: 重置节点状态（on_server_started 时）
                //
                // 写库失败必须**可见**：端口写不进去的话，后续按端口拼出来的
                // 播放地址全是错的，而现场只会看到"播放不了"，查不到根因。
                let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
                if let Err(e) = crate::db::media_server::update_ports(
                    &state.pool,
                    media_server_id,
                    data.http_port as i32,
                    Some(data.http_port as i32),
                    Some(data.rtsp_port as i32),
                    Some(data.rtmp_port as i32),
                    &now,
                )
                .await
                {
                    tracing::error!(
                        "on_server_started: 更新媒体节点 {} 的端口失败（播放地址可能不正确）: {}",
                        media_server_id,
                        e
                    );
                }
                // 重置流计数（在 on_server_started 时清零，避免旧数据残留）
                // Phase 7.1: route through StateStore (single source of truth).
                state.state_store.set_media_server(
                    media_server_id,
                    crate::state_store::MediaServerLoad {
                        server_id: media_server_id.to_string(),
                        stream_count: 0,
                        rtp_server_count: 0,
                        online: true,
                        last_keepalive: chrono::Utc::now(),
                    },
                );
                tracing::info!(
                    "ZLM node {} online: http={} rtsp={} rtmp={}",
                    media_server_id,
                    data.http_port,
                    data.rtsp_port,
                    data.rtmp_port
                );

                // Reconfigure ZLM hook URL if zlm_client is available
                if let Some(ref zlm_client) = state.zlm_client {
                    let hook_url = state
                        .config
                        .zlm
                        .as_ref()
                        .and_then(|cfg| cfg.servers.iter().find(|s| s.id == media_server_id))
                        .and_then(|sv| sv.hook_url.clone())
                        .unwrap_or_else(|| {
                            let server_port = state.config.server.port;
                            format!("http://127.0.0.1:{}/api/zlm/hook", server_port)
                        });

                    let secret = zlm_client.secret.clone();
                    // 每个事件用**各自的 URL**（真实 ZLM 靠 URL 区分事件，
                    // body 里没有 hook_name）。此前这里把所有 hook 都指向
                    // 同一个 hook_url，且 on_server_keepalive 缺失 ——
                    // ZLM 收到后无法区分事件，等于整套 hook 都不生效。
                    let config_items = crate::zlm::hook::hook_config_items(&hook_url, &secret);
                    for (key, value) in &config_items {
                        if let Err(e) = zlm_client.set_server_config(&secret, key, value).await {
                            tracing::warn!("Failed to set ZLM config {}={}: {}", key, value, e);
                        }
                    }
                    tracing::info!("ZLM hook URLs reconfigured for server {}", media_server_id);

                    // Phase 4.3: 自动同步 RTP 端口范围 + 协议开关到 ZLM
                    // 与 gb_media_server.rtp_port_range / send_rtp_port_range 对齐
                    match crate::db::media_server::get_media_server_by_id(
                        &state.pool,
                        media_server_id,
                    )
                    .await
                    {
                        Ok(Some(server_config)) => {
                            // 设备→平台收流端口范围。
                            //
                            // 键名必须是 ZLM **实际存在的**那个：master 用
                            // `rtp_proxy.port_range`，旧版才是 `rtp.port_range`。
                            // 不存在的键 setServerConfig 会回 code:0 却什么都不做，
                            // 结果 ZLM 把收流端口开到未映射的端口上 —— 表现就是
                            // "INVITE 200 OK 但永远等不到媒体"。
                            if let Some(ref rtp_range) = server_config.rtp_port_range {
                                match crate::zlm::client::set_rtp_port_range_verified(
                                    zlm_client,
                                    &secret,
                                    &["rtp_proxy.port_range", "rtp.port_range"],
                                    rtp_range,
                                )
                                .await
                                {
                                    Ok(key) => tracing::info!(
                                        "ZLM {key} set to {rtp_range} for server {media_server_id}"
                                    ),
                                    Err(e) => tracing::warn!(
                                        "Failed to set ZLM rtp 端口范围={rtp_range}: {e}"
                                    ),
                                }
                            }
                            // 平台→上级平台推流端口范围。新版 ZLM 已无独立键
                            // （统一走 rtp_proxy.port_range），此时明确告警而不是假装成功。
                            if let Some(ref srtp_range) = server_config.send_rtp_port_range {
                                match crate::zlm::client::set_rtp_port_range_verified(
                                    zlm_client,
                                    &secret,
                                    &["send_rtp.port_range"],
                                    srtp_range,
                                )
                                .await
                                {
                                    Ok(key) => tracing::info!(
                                        "ZLM {key} set to {srtp_range} for server {media_server_id}"
                                    ),
                                    Err(e) => tracing::warn!(
                                        "ZLM 不支持独立的推流端口范围配置（{srtp_range}）: {e}；\
                                         新版 ZLM 把收流与推流端口都放在 rtp_proxy.port_range 里"
                                    ),
                                }
                            }
                            // WebRTC 对外通告 IP：ZLM **重启后**运行期下发的
                            // 值会丢（写在内存里；`setServerConfig` 也会把它写回
                            // config.ini，但那只对同一份文件生效）。
                            // 桥接/容器部署必须重新下发，否则 ZLM 一重启，
                            // 浏览器拿到的 ICE 候选又变回容器内网 IP。
                            if let Some(ip) = server_config
                                .rtc_extern_ip
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                match zlm_client
                                    .set_server_config_verified(&secret, "rtc.externIP", ip)
                                    .await
                                {
                                    Ok(true) => tracing::info!(
                                        "ZLM rtc.externIP set to {ip} for server {media_server_id}"
                                    ),
                                    Ok(false) => tracing::warn!(
                                        "ZLM rtc.externIP 未生效（本版本键名可能不同）: {ip}"
                                    ),
                                    Err(e) => {
                                        tracing::warn!("Failed to set ZLM rtc.externIP={ip}: {e}")
                                    }
                                }
                            }

                            // 协议开关（与 ZLM 默认对齐：全部启用）
                            for (key, value) in PROTOCOL_ENABLE_FLAGS {
                                if let Err(e) =
                                    zlm_client.set_server_config(&secret, key, value).await
                                {
                                    tracing::warn!("Failed to set ZLM {}={}: {}", key, value, e,);
                                }
                            }
                            tracing::info!(
                                "ZLM node {} fully auto-configured (hooks + rtp ranges + protocols)",
                                media_server_id,
                            );
                        }
                        Ok(None) => {
                            tracing::warn!(
                                "Media server {} not found in DB; skipping RTP port range sync",
                                media_server_id,
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Failed to query media_server {} for RTP config: {}",
                                media_server_id,
                                e,
                            );
                        }
                    }
                }
            }
        }
        "on_server_keepalive" => {
            if let Some(data) = serde_json::from_value::<ServerKeepaliveData>(event.clone()).ok() {
                let server_id = data.media_server_id.as_deref().unwrap_or("zlmediakit-1");
                tracing::debug!("ZLM server keepalive: {}", server_id);
                // Update last keepalive time in DB
                // 本地时区：与 create_time/update_time 及健康检查的阈值比较口径一致
                let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
                if let Err(e) =
                    crate::db::media_server::update_last_keepalive(&state.pool, server_id, &now)
                        .await
                {
                    tracing::error!("更新 ZLM 节点 {} 心跳时间失败: {}", server_id, e);
                }
            }
        }
        "on_rtp_server_started" => {
            // 这里只表示监听端口已打开；设备尚未推来 RTP。媒体等待器只能由
            // on_stream_changed/on_stream_started 的真实流注册事件唤醒。
            if let Some(data) = serde_json::from_value::<RtpServerStartedData>(event.clone()).ok() {
                let stream_id = &data.stream_id;
                tracing::info!("ZLM RTP server started: stream_id={}", stream_id);
            }
        }
        "on_stream_started" => {
            // Phase 3.1: 设备推流到达（流正式开始）
            if let Some(data) = serde_json::from_value::<StreamChangedData>(event.clone()).ok() {
                tracing::info!("Stream started: app={} stream={}", data.app, data.stream);
                // 通知 media waiter（通过 call_id 或 stream_id）
                if data.register
                    && data.app == "rtp"
                    && data.vhost == "__defaultVhost__"
                    && is_primary_media_node(state, data.media_server_id.as_deref())
                {
                    if let Some(ref sip_server) = state.sip_server {
                        let sip = sip_server.as_ref();
                        let resolved = sip
                            .notify_media_ready_by_stream(&data.stream, &data.app)
                            .await;
                        if resolved {
                            tracing::info!(
                                "MediaWaiter resolved for stream={}/{}",
                                data.app,
                                data.stream
                            );
                        }
                    }
                }
                // 广播 WebSocket 事件
                state
                    .ws_state
                    .broadcast(
                        "streamStarted",
                        serde_json::json!({
                            "app": data.app,
                            "stream": data.stream,
                            "schema": data.schema,
                        }),
                    )
                    .await;
            }
        }

        "on_rtp_server_timeout" => {
            // 载荷见 `RtpServerTimeoutData`：端口字段是 `local_port`，没有 `schema`。
            // 此前按 `RtpServerStartedData` 解析，端口一直取不到。
            // 所有会话类型走同一条路：节点校验、新旧闸门、一次认领、一次 BYE。
            // 回放与下载此前是按流名直接发 BYE 的。
            let parsed = serde_json::from_value::<RtpServerTimeoutData>(event.clone());
            match parsed {
                Err(error) => {
                    tracing::warn!("RTP server timeout payload unreadable, ignored: {}", error)
                }
                Ok(data) if data.stream_id.as_deref().is_none_or(str::is_empty) => {
                    tracing::warn!("RTP server timeout payload has no stream_id, ignored");
                }
                Ok(data) => {
                    let stream_id = data.stream_id.as_deref().unwrap_or_default();
                    tracing::info!(
                        "RTP server timeout: stream_id={} port={:?} server={}",
                        stream_id,
                        data.local_port,
                        data.media_server_id.as_deref().unwrap_or("unknown")
                    );
                    if state.sip_server.is_some() {
                        schedule_media_loss_check(
                            &state,
                            stream_id,
                            data.local_port,
                            data.media_server_id.as_deref(),
                        )
                        .await;
                    }
                }
            }
        }
        "on_flow_report" => {
            // 流量统计（每个连接断开时触发一次，totalBytes 是该连接的流量）
            let total_traffic = event
                .get("totalBytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let media_server_id = event
                .get("mediaServerId")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");

            // **不要**从载荷里读流数量：真实 ZLM 的 `on_flow_report` body 里
            // 根本没有流数量字段（官方示例只有 mediaServerId/app/duration/
            // params/player/schema/stream/totalBytes/vhost/ip/port/id）。
            // 此前读 `event["streams"]` 恒为 0，于是**每次有播放器或推流端断开**
            // 都会把该节点的流数量写成 0 —— 负载均衡（按 stream_count 选最少负载
            // 节点）因此长期把每个节点都看成空节点。
            //
            // 想拿绝对数量就直接问 ZLM 的 getMediaList；问不到就**保持原值**
            // （不动 StateStore，也不覆盖 DB 列）。
            let streams: Option<i64> = match state.get_zlm_client(Some(media_server_id)) {
                Some(client) => match client.get_media_list(None, None, None).await {
                    Ok(list) => Some(crate::zlm::types::count_distinct_media_streams(&list) as i64),
                    Err(e) => {
                        tracing::warn!(
                            "flow report: getMediaList 失败，保持既有流数量 server={}: {}",
                            media_server_id,
                            e
                        );
                        None
                    }
                },
                None => None,
            };

            tracing::debug!(
                "Flow report: server={} totalBytes={} streams={:?}",
                media_server_id,
                total_traffic,
                streams
            );

            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
            if let Err(e) = crate::db::media_server::update_flow_stats(
                &state.pool,
                media_server_id,
                total_traffic as i64,
                streams.map(|n| n as i32),
                &now,
            )
            .await
            {
                tracing::warn!(
                    "on_flow_report: 更新媒体节点 {} 的流量统计失败: {}",
                    media_server_id,
                    e
                );
            }
            if let Some(n) = streams {
                sync_media_server_stream_count(&state.state_store, media_server_id, n);
            }
        }
        "on_stream_none_reader" => {
            // 这是**唯一**能影响 ZLM 行为的"资源回收"事件：
            // 官方文档 `[hook] on_stream_none_reader` 一节写明
            // 「无人观看流事件，通过该事件，可以选择是否关闭无人观看的流」，
            // 响应体为顶层 `{code:0, close:true|false}`。
            //
            // 此前这里只打日志 + 广播，既不改 ZLM 决策（`close` 压根没返回），
            // 也不向设备发 BYE，注释却写着 "Auto-stop idle streams" ——
            // 等于一个假的资源回收：没人看的国标流会一直占着 ZLM 收流端口，
            // 设备也一直往平台上推。
            match serde_json::from_value::<StreamNoneReaderData>(event.clone()) {
                Ok(data) => {
                    tracing::info!(
                        "Stream no readers: {}/{}/{}",
                        data.schema,
                        data.app,
                        data.stream
                    );

                    // Live RTP servers are created in ZLM's default vhost.
                    // A same-named stream in another (or unknown) vhost is
                    // not evidence that this session has no viewers.
                    if data.vhost.as_deref() != Some("__defaultVhost__") {
                        return Json(none_reader_response(&IdleStreamDecision::keep(
                            "媒体虚拟主机不匹配，保持直播",
                        )));
                    }

                    let Some(sip) = state.sip_server.as_ref() else {
                        return Json(none_reader_response(&IdleStreamDecision::keep(
                            "SIP 服务不可用，保持媒体流",
                        )));
                    };
                    // Never block a ZLM hook behind a start that may itself be
                    // waiting for ZLM; conservatively keep an in-flight stream.
                    let Ok(_live_guard) = sip.live_stream_lock(&data.stream).try_lock() else {
                        return Json(none_reader_response(&IdleStreamDecision::keep(
                            "直播正在切换，保持媒体流",
                        )));
                    };

                    // Capture the dialog before asynchronous ZLM queries so a
                    // replacement cannot be selected by stream name afterwards.
                    let session = if let Some(sip) = state.sip_server.as_ref() {
                        sip.invite_session_manager()
                            .get_by_zlm_stream_id(&data.stream)
                            .await
                    } else {
                        None
                    };
                    if !session.as_ref().is_some_and(|s| s.zlm_app == data.app) {
                        return Json(none_reader_response(&IdleStreamDecision::keep(
                            "媒体应用与直播会话不匹配，保持直播",
                        )));
                    }
                    let mut decision = decide_idle_stream(state, &data).await;
                    if decision.close {
                        let current = if let Some(sip) = state.sip_server.as_ref() {
                            sip.invite_session_manager()
                                .get_by_zlm_stream_id(&data.stream)
                                .await
                        } else {
                            None
                        };
                        let primary = state
                            .zlm_client
                            .as_ref()
                            .and_then(|zlm| state.zlm_server_id(zlm));
                        if !matches!((&session, &current), (Some(old), Some(now)) if old.is_active() && now.is_active() && old.call_id == now.call_id)
                            || primary.as_deref() != data.media_server_id.as_deref()
                            || primary.is_none()
                        {
                            decision = IdleStreamDecision::keep("媒体会话或节点已变化，保持直播");
                        }
                    }
                    if decision.close {
                        if let Some(session) = session.as_ref() {
                            if !close_idle_stream(state, &decision, &session.call_id, &data.stream)
                                .await
                            {
                                decision = IdleStreamDecision::keep("直播回收未完成，保持媒体流");
                            }
                        }
                    }

                    tracing::info!(
                        "on_stream_none_reader {} → close={} ({})",
                        data.stream,
                        decision.close,
                        decision.reason
                    );

                    state
                        .ws_state
                        .broadcast(
                            "streamNoneReader",
                            serde_json::json!({
                                "app": data.app,
                                "stream": data.stream,
                                "schema": data.schema,
                                "close": decision.close,
                                "reason": decision.reason,
                            }),
                        )
                        .await;

                    if decision.close {
                        // We already closed RTP under the live-operation lock;
                        // a delayed ZLM close must not hit a replacement stream.
                        return Json(
                            serde_json::json!({"code":0,"close":false,"msg":"平台已回收无人观看的直播"}),
                        );
                    }
                    return Json(none_reader_response(&decision));
                }
                Err(e) => {
                    // 解析失败必须**可见**：此前静默 `.ok()` + `if let` 的组合
                    // 让"载荷字段名对不上"变成完全无声的功能缺失。
                    tracing::warn!("on_stream_none_reader 载荷解析失败: {} 原文={}", e, event);
                }
            }
        }
        "on_send_rtp_stopped" => {
            // Phase 4.1: SendRtp 停止通知（级联平台关闭推流）
            // Phase 5.4: 按 stream 路由到 SendRtpManager 关闭对应 session
            let data: SendRtpStoppedData =
                serde_json::from_value(event.clone()).unwrap_or_default();
            let stream = data.stream.clone().unwrap_or_default();
            let ssrc = data.ssrc.clone().unwrap_or_default();
            tracing::info!(
                "SendRTP stopped: {}/{} ssrc={}",
                data.app.as_deref().unwrap_or(""),
                stream,
                ssrc
            );
            // 5.4: 关闭 SendRtpManager 中匹配的 cascade session。
            // 先按 stream，再按 ssrc 兜底（载荷字段集随 ZLM 版本而异）。
            if let Some(ref sip_server) = state.sip_server {
                let sip = sip_server.as_ref();
                let closed = if stream.is_empty() {
                    None
                } else {
                    sip.send_rtp_manager().close_by_stream(&stream)
                };
                let closed = match closed {
                    Some(session) => Some(session),
                    None => sip.send_rtp_manager().close_by_ssrc(&ssrc),
                };
                match closed {
                    Some(session) => tracing::info!(
                        "5.4 on_send_rtp_stopped → closed cascade session platform={} channel={} stream={}",
                        session.platform_id,
                        session.channel_id,
                        session.upstream_ssrc
                    ),
                    None => tracing::warn!(
                        "on_send_rtp_stopped: 未找到匹配的级联会话 stream={} ssrc={}（可能已清理）",
                        stream,
                        ssrc
                    ),
                }
            }
            // 广播级联停止事件
            state
                .ws_state
                .broadcast(
                    "sendRtpStopped",
                    serde_json::json!({
                        "app": data.app,
                        "stream": stream,
                        "ssrc": ssrc,
                        "schema": data.schema,
                    }),
                )
                .await;
        }
        "on_record_file" => {
            // Phase 4.1: MP4 录像文件落盘通知
            if let Some(data) = serde_json::from_value::<RecordMp4Data>(event.clone()).ok() {
                tracing::info!(
                    "MP4 recording complete: file={} duration={}s",
                    data.file_path.as_str(),
                    data.file_duration
                );
                // 同步录像文件信息到 DB（cloud_record）。
                //
                // **不能吞错误**：插入失败就意味着"ZLM 录了文件但云端录像列表里没有"，
                // 而此前这里 `let _ =` 把错误丢掉，现场完全看不出原因。
                let duration = data.file_duration as i64;
                match crate::db::cloud_record::insert_from_hook(
                    &state.pool,
                    &data.stream,
                    &data.file_path,
                    duration,
                )
                .await
                {
                    Ok(id) => tracing::info!(
                        "录像已入库: stream={} file={} id={}",
                        data.stream,
                        data.file_path,
                        id
                    ),
                    Err(e) => tracing::error!(
                        "录像入库失败（文件已存在但列表里看不到）: stream={} file={} err={}",
                        data.stream,
                        data.file_path,
                        e
                    ),
                }
            }
        }
        // ============ ABL 钩子（设计文档 §6.3 阶段 0 缺口 1）============
        "on_rtp_playlist" => {
            match serde_json::from_value::<RtpPlaylistData>(event.clone()) {
                Ok(data) => {
                    tracing::info!(
                        "ABL rtp_playlist: app={:?} stream={:?} ssrc={:?} action={:?}",
                        data.app,
                        data.stream,
                        data.ssrc,
                        data.action
                    );
                    // 通知 WS 订阅者（用于前端展示 playlist 状态）
                    state
                        .ws_state
                        .broadcast(
                            "abl_rtp_playlist",
                            serde_json::json!({
                                "app": data.app,
                                "stream": data.stream,
                                "ssrc": data.ssrc,
                                "action": data.action,
                            }),
                        )
                        .await;
                }
                // 解析失败必须可见：此前 `.ok()` + `if let` 让"载荷字段名对不上"
                // 变成完全无声的功能缺失（官方文档没给这几个 ABL 事件的示例载荷）。
                Err(e) => tracing::warn!("on_rtp_playlist 载荷解析失败: {} 原文={}", e, event),
            }
        }
        "on_record_progress" => {
            match serde_json::from_value::<RecordProgressData>(event.clone()) {
                Ok(data) => {
                    tracing::debug!(
                        "ABL record_progress: {}/{} duration={:?}s size={:?}B ts={:?}",
                        data.app.as_deref().unwrap_or(""),
                        data.stream.as_deref().unwrap_or(""),
                        data.current_duration,
                        data.current_size,
                        data.progress_ts
                    );
                    // 更新 DB 中的录像进度（cloud_record），供前端轮询
                    if let (Some(app), Some(stream)) = (data.app.as_deref(), data.stream.as_deref())
                    {
                        if let Err(e) = crate::db::cloud_record::update_recording_progress(
                            &state.pool,
                            stream,
                            app,
                            data.current_duration.unwrap_or(0.0),
                            data.current_size.unwrap_or(0),
                        )
                        .await
                        {
                            tracing::warn!(
                                "on_record_progress: 更新录像进度失败 {app}/{stream}: {e}"
                            );
                        }
                    }
                }
                Err(e) => tracing::warn!("on_record_progress 载荷解析失败: {} 原文={}", e, event),
            }
        }
        "on_send_rtp_progress" => {
            match serde_json::from_value::<SendRtpProgressData>(event.clone()) {
                Ok(data) => {
                    tracing::debug!(
                        "ABL send_rtp_progress: {}/{} total={:?} bytes={:?}",
                        data.app.as_deref().unwrap_or(""),
                        data.stream.as_deref().unwrap_or(""),
                        data.total_sent,
                        data.bytes_sent
                    );
                    // 级联推流进度（如不需要可关闭日志），用于监控推流质量
                    state
                        .ws_state
                        .broadcast(
                            "abl_send_rtp_progress",
                            serde_json::json!({
                                "app": data.app,
                                "stream": data.stream,
                                "total_sent": data.total_sent,
                                "bytes_sent": data.bytes_sent,
                            }),
                        )
                        .await;
                }
                Err(e) => tracing::warn!("on_send_rtp_progress 载荷解析失败: {} 原文={}", e, event),
            }
        }
        _ => {
            tracing::debug!("Unhandled webhook: {}", hook_name);
        }
    }

    Json(response)
}

/// Phase 4.2: hook 鉴权（secret + IP 白名单）
///
/// 返回 `Some(Json)` 表示鉴权失败，调用方应直接 return。
/// 返回 `None` 表示通过（放行或白名单为空）。
async fn check_hook_auth(
    state: &AppState,
    event: &serde_json::Value,
    client_ip_str: &str,
    query: Option<&str>,
) -> Option<Json<serde_json::Value>> {
    use crate::zlm::auth::HookAuthChecker;

    // 优先用 URL 查询参数里的 secret（真实 ZLM 经 `admin_params` 这样传），
    // 其次才看 body 里的 `secret`（兼容手工测试与部分魔改实现）。
    let provided_secret = match secret_from_query(query) {
        Some(s) if !s.is_empty() => s,
        _ => event
            .get("secret")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    };
    let provided_secret = provided_secret.as_str();

    let media_server_id = event
        .get("mediaServerId")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // 节点 expected_secret：优先用 in-memory ZLM client，回退到 DB
    let expected_secret: String = if !media_server_id.is_empty() {
        if let Some(client) = state.get_zlm_client(Some(media_server_id)) {
            client.secret.clone()
        } else {
            // 兜底：从 DB 查 secret
            crate::db::media_server::get_media_server_by_id(&state.pool, media_server_id)
                .await
                .ok()
                .flatten()
                .and_then(|s| s.secret)
                .unwrap_or_default()
        }
    } else {
        // 没有 mediaServerId，尝试用默认节点
        state
            .zlm_client
            .as_ref()
            .map(|c| c.secret.clone())
            .unwrap_or_default()
    };

    // 加载白名单 CIDR（按 media_server_id）
    let cidrs_str: Vec<String> = if !media_server_id.is_empty() {
        crate::db::media_server::get_white_list_cidrs(&state.pool, media_server_id)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // 解析 CIDR 字符串为 IpNetwork，解析失败记 warn 并忽略
    let cidrs: Vec<ipnetwork::IpNetwork> = cidrs_str
        .iter()
        .filter_map(|s| match s.parse::<ipnetwork::IpNetwork>() {
            Ok(net) => Some(net),
            Err(e) => {
                tracing::warn!("Invalid CIDR in whitelist '{}': {}", s, e);
                None
            }
        })
        .collect();

    let checker = HookAuthChecker::new(&expected_secret).with_whitelist(cidrs);

    // 顺序很重要：**先校验 secret，再校验 IP 白名单**。
    //
    // 此前是"解析不出客户端 IP 就直接拒绝"，于是当 body 里没有 `ip` 字段时，
    // 返回的是 "invalid client IP" —— 既掩盖了真正的结论（secret 对不对），
    // 也让"secret 正确但载荷缺 ip"的合法请求被拒。secret 是主控制项，
    // 白名单是附加项：主控制项通过后再看白名单，且只在**拿得到 IP** 时才校验
    // （白名单为空时 `check_ip` 本就返回 true）。
    if !checker.check_secret(provided_secret) {
        tracing::warn!(
            "hook auth: secret mismatch from '{}' (server={})",
            client_ip_str,
            media_server_id
        );
        return Some(Json(hook_error_response("Unauthorized: secret mismatch")));
    }

    if !client_ip_str.is_empty() {
        match client_ip_str.parse::<std::net::IpAddr>() {
            Ok(client_ip) => {
                if !checker.check_ip(&client_ip) {
                    tracing::warn!(
                        "hook auth: IP {} not in whitelist (server={})",
                        client_ip,
                        media_server_id
                    );
                    return Some(Json(hook_error_response("Unauthorized: IP not allowed")));
                }
            }
            Err(_) => {
                tracing::warn!("hook auth: unparseable client IP '{}'", client_ip_str);
                return Some(Json(hook_error_response("Unauthorized: invalid client IP")));
            }
        }
    }

    // 走到这里：secret 通过，且（若有 IP）白名单也通过
    None
}

#[cfg(test)]
mod abl_payload_tests {
    use super::*;

    /// 进度类事件里数值可能是字符串（ZLM 不同版本/不同事件不一致）。
    /// 此前任一字段类型不符都会让**整个**结构体反序列化失败，
    /// 于是 `.ok() + if let` 静默丢掉整条事件。
    #[test]
    fn progress_payloads_accept_string_numbers() {
        let as_numbers: RecordProgressData = serde_json::from_value(serde_json::json!({
            "app": "record", "stream": "ch-1",
            "current_duration": 12.5, "current_size": 4096, "progress_ts": 1700000000000_i64
        }))
        .unwrap();
        assert_eq!(as_numbers.current_duration, Some(12.5));
        assert_eq!(as_numbers.current_size, Some(4096));
        assert_eq!(as_numbers.progress_ts, Some(1700000000000));

        let as_strings: RecordProgressData = serde_json::from_value(serde_json::json!({
            "app": "record", "stream": "ch-1",
            "current_duration": "12.5", "current_size": "4096", "progress_ts": "1700000000000"
        }))
        .expect("字符串数字也要能解析");
        assert_eq!(as_strings.current_duration, Some(12.5));
        assert_eq!(as_strings.current_size, Some(4096));
        assert_eq!(as_strings.progress_ts, Some(1700000000000));

        // null / 缺失字段不报错
        let sparse: RecordProgressData =
            serde_json::from_value(serde_json::json!({"app": "record"})).unwrap();
        assert_eq!(sparse.current_size, None);

        // 推流进度同样宽松
        let send: SendRtpProgressData = serde_json::from_value(serde_json::json!({
            "app": "rtp", "stream": "s1", "total_sent": "120", "bytes_sent": 2048
        }))
        .unwrap();
        assert_eq!(send.total_sent, Some(120));
        assert_eq!(send.bytes_sent, Some(2048));

        // playlist 事件的字段名（媒体节点 id 有两个拼写）
        let pl: RtpPlaylistData = serde_json::from_value(serde_json::json!({
            "app": "rtp", "stream": "s1", "ssrc": "0100000001",
            "action": "start", "mediaServerId": "zlm-1"
        }))
        .unwrap();
        assert_eq!(pl.action.as_deref(), Some("start"));
        assert_eq!(pl.media_server_id.as_deref(), Some("zlm-1"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn idle_rtp_cleanup_retries_explicit_rejection() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let router = axum::Router::new().route(
            "/index/api/closeRtpServer",
            axum::routing::get(
                move |axum::extract::Query(query): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let seen = seen.clone();
                    async move {
                        let n = seen.fetch_add(1, Ordering::SeqCst);
                        axum::Json(
                            if n == 0 || query.get("stream_id").is_some_and(|id| id == "always") {
                                serde_json::json!({"code":-1,"msg":"temporary"})
                            } else {
                                serde_json::json!({"code":0,"hit":1})
                            },
                        )
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = crate::zlm::ZlmClient::new("127.0.0.1", port, "secret");
        assert!(close_idle_rtp_with_retry(&client, "test").await.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        calls.store(0, Ordering::SeqCst);
        assert!(close_idle_rtp_with_retry(&client, "always").await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        server.abort();
    }

    #[tokio::test]
    async fn idle_rtp_cleanup_does_not_retry_ambiguous_response() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let router = axum::Router::new().route(
            "/index/api/closeRtpServer",
            axum::routing::get(move || {
                let seen = seen.clone();
                async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    "not-json"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = crate::zlm::ZlmClient::new("127.0.0.1", port, "secret");
        assert!(close_idle_rtp_with_retry(&client, "test").await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn automatic_live_start_preserves_unconfirmed_or_owned_rtp() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        };
        let fail_query = Arc::new(AtomicBool::new(true));
        let fail_rtp_list = Arc::new(AtomicBool::new(true));
        let closes = Arc::new(AtomicUsize::new(0));
        let opens = Arc::new(AtomicUsize::new(0));
        let namespace = Arc::new(AtomicUsize::new(0));
        let router = axum::Router::new()
            .route(
                "/index/api/getMediaList",
                axum::routing::get({
                    let fail = fail_query.clone();
                    move || {
                        let fail = fail.clone();
                        async move {
                            if fail.load(Ordering::SeqCst) {
                                axum::Json(serde_json::json!({"code":-1,"msg":"unavailable"}))
                            } else {
                                axum::Json(serde_json::json!({"code":0,"data":[]}))
                            }
                        }
                    }
                }),
            )
            .route(
                "/index/api/listRtpServer",
                axum::routing::get({
                    let fail = fail_rtp_list.clone();
                    let namespace = namespace.clone();
                    move || {
                        let fail = fail.clone();
                        let namespace = namespace.clone();
                        async move {
                            if fail.load(Ordering::SeqCst) {
                                axum::Json(serde_json::json!({"code":-1}))
                            } else {
                                let data = match namespace.load(Ordering::SeqCst) {
                                    0 => serde_json::json!([{ "stream_id":"device_channel", "port":30000, "app":"other", "vhost":"__defaultVhost__" }]),
                                    1 => serde_json::json!([{ "stream_id":"device_channel", "port":30000 }]),
                                    2 => serde_json::json!([{ "stream_id":"device_channel", "port":30000, "app":"rtp", "vhost":"__defaultVhost__" }, { "stream_id":"device_channel", "port":30001, "app":"other", "vhost":"__defaultVhost__" }]),
                                    _ => serde_json::json!([{ "stream_id":"device_channel", "port":30000, "app":"rtp", "vhost":"__defaultVhost__" }]),
                                };
                                axum::Json(serde_json::json!({"code":0,"data":data}))
                            }
                        }
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get({
                    let count = closes.clone();
                    move || {
                        let count = count.clone();
                        async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            axum::Json(serde_json::json!({"code":0,"hit":1}))
                        }
                    }
                }),
            )
            .route(
                "/index/api/openRtpServer",
                axum::routing::get({
                    let count = opens.clone();
                    move || {
                        let count = count.clone();
                        async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            axum::Json(serde_json::json!({"code":-1}))
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let state = crate::test_support::app_state().await;
        let mut sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        sip.set_zlm_client(Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "secret",
        ))));
        let peer = "127.0.0.1:5060".parse().unwrap();
        sip.device_manager().register("device", peer).await;
        assert!(sip.start_live_stream("device", "channel", 1).await.is_err());
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "failed media query closed existing RTP"
        );
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "failed media query attempted new RTP"
        );
        fail_query.store(false, Ordering::SeqCst);
        assert!(sip.start_live_stream("device", "channel", 1).await.is_err());
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "failed RTP list closed an unknown listener"
        );
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "failed RTP list attempted replacement"
        );
        fail_rtp_list.store(false, Ordering::SeqCst);
        assert!(sip.start_live_stream("device", "channel", 1).await.is_err());
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "unconfirmed cluster RTP was closed"
        );
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "unconfirmed cluster RTP was replaced"
        );
        let mut session = InviteSession::new("live", "device", "channel", StreamType::Play, peer);
        session.set_zlm_stream("device_channel", "rtp");
        session.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(session).await;
        assert!(sip.start_live_stream("device", "channel", 1).await.is_err());
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "active dialog's RTP was closed"
        );
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "active dialog's RTP was replaced"
        );
        sip.invite_session_manager()
            .update_status("live", InviteSessionStatus::Terminated)
            .await;
        sip.set_single_node_mode(true);
        for case in 0..3 {
            namespace.store(case, Ordering::SeqCst);
            assert!(sip.start_live_stream("device", "channel", 1).await.is_err());
            assert_eq!(
                closes.load(Ordering::SeqCst),
                0,
                "ambiguous RTP namespace was closed, case {case}"
            );
            assert_eq!(
                opens.load(Ordering::SeqCst),
                0,
                "ambiguous RTP namespace was replaced, case {case}"
            );
        }
        namespace.store(3, Ordering::SeqCst);
        assert!(sip.start_live_stream("device", "channel", 1).await.is_err());
        assert_eq!(
            closes.load(Ordering::SeqCst),
            1,
            "single node did not clean stale RTP"
        );
        assert_eq!(
            opens.load(Ordering::SeqCst),
            1,
            "single node did not try reopening RTP"
        );
        web.abort();
    }

    #[tokio::test]
    async fn automatic_live_reuses_media_only_with_matching_active_live_dialog() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let closes = Arc::new(AtomicUsize::new(0));
        let count = closes.clone();
        let router = axum::Router::new()
            .route("/index/api/getMediaList", axum::routing::get(|| async {
                axum::Json(serde_json::json!({"code":0,"data":[{"app":"rtp","stream":"device_channel","schema":"rtsp","vhost":"__defaultVhost__"}]}))
            }))
            .route("/index/api/closeRtpServer", axum::routing::get(move || {
                let count = count.clone();
                async move { count.fetch_add(1, Ordering::SeqCst); axum::Json(serde_json::json!({"code":0,"hit":1})) }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let state = crate::test_support::app_state().await;
        let mut sip =
            crate::sip::SipServer::new(crate::config::SipConfig::default(), state.pool, None);
        sip.set_zlm_client(Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "secret",
        ))));
        let peer = "127.0.0.1:5060".parse().unwrap();
        sip.device_manager().register("device", peer).await;
        assert!(
            sip.start_live_stream("device", "channel", 1).await.is_err(),
            "unowned media was reused"
        );
        let mut playback =
            InviteSession::new("playback", "device", "channel", StreamType::Playback, peer);
        playback.set_zlm_stream("device_channel", "rtp");
        playback.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(playback).await;
        assert!(
            sip.start_live_stream("device", "channel", 1).await.is_err(),
            "playback dialog was mistaken for live"
        );
        let mut live = InviteSession::new("live", "device", "channel", StreamType::Play, peer);
        live.set_zlm_stream("device_channel", "rtp");
        live.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(live).await;
        assert_eq!(
            sip.start_live_stream("device", "channel", 1).await.unwrap(),
            "device_channel"
        );
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "unowned media was modified"
        );
        web.abort();
    }

    #[tokio::test]
    async fn automatic_live_start_uses_configured_tcp_passive_mode() {
        use std::sync::{Arc, Mutex};
        let observed = Arc::new(Mutex::new(None::<String>));
        let capture = observed.clone();
        let router = axum::Router::new()
            .route(
                "/index/api/getMediaList",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":0,"data":[]}))
                }),
            )
            .route(
                "/index/api/listRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":0,"data":[]}))
                }),
            )
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(
                    move |axum::extract::Query(query): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| {
                        let capture = capture.clone();
                        async move {
                            *capture.lock().unwrap() = query.get("tcp_mode").cloned();
                            axum::Json(
                                serde_json::json!({"code":-1,"msg":"stop after checking mode"}),
                            )
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let state = crate::test_support::app_state().await;
        crate::db::device::insert_device(
            &state.pool,
            "device",
            &crate::db::device::DeviceWriteFields {
                stream_mode: Some("TCP-PASSIVE"),
                transport: Some("UDP"),
                ..Default::default()
            },
            "2026-01-01 00:00:00",
        )
        .await
        .unwrap();
        let mut sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        sip.set_zlm_client(Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "secret",
        ))));
        sip.device_manager()
            .register("device", "127.0.0.1:5060".parse().unwrap())
            .await;
        assert!(sip.start_live_stream("device", "channel", 1).await.is_err());
        assert_eq!(observed.lock().unwrap().as_deref(), Some("2"));
        web.abort();
    }

    #[tokio::test]
    async fn automatic_live_start_waits_for_existing_stream_operation() {
        let state = crate::test_support::app_state().await;
        let mut sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        sip.set_zlm_client(Some(std::sync::Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            9,
            "secret",
        ))));
        sip.device_manager()
            .register("device", "127.0.0.1:5060".parse().unwrap())
            .await;
        let guard = sip.live_stream_lock("device_channel").lock().await;
        let start = sip.start_live_stream("device", "channel", 1);
        tokio::pin!(start);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), &mut start)
                .await
                .is_err(),
            "automatic start bypassed live operation lock"
        );
        drop(guard);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), start)
                .await
                .is_ok(),
            "automatic start did not resume"
        );
    }

    #[tokio::test]
    async fn queued_on_demand_start_respects_later_manual_stop() {
        let state = crate::test_support::app_state().await;
        let mut sip =
            crate::sip::SipServer::new(crate::config::SipConfig::default(), state.pool, None);
        sip.set_zlm_client(Some(std::sync::Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            9,
            "secret",
        ))));
        let guard = sip.live_stream_lock("device_channel").lock().await;
        let start = sip.start_live_stream_for_on_demand("device", "channel", 1);
        tokio::pin!(start);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut start)
                .await
                .is_err()
        );
        sip.stream_reconnect_manager()
            .mark_manual_stop("device_channel");
        drop(guard);
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), start)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            error.to_string().contains("已由用户停止"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn on_demand_hook_returns_while_media_start_is_pending() {
        use std::sync::Arc;
        use tokio::sync::Notify;

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (in_handler, proceed) = (entered.clone(), release.clone());
        let router = axum::Router::new().route(
            "/index/api/getMediaList",
            axum::routing::get(move || {
                let (entered, release) = (in_handler.clone(), proceed.clone());
                async move {
                    entered.notify_one();
                    release.notified().await;
                    axum::Json(serde_json::json!({"code":0,"data":[]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let config = crate::config::SipConfig {
            stream_reconnect: Some(crate::config::StreamReconnectConfig::default()),
            ..Default::default()
        };
        let mut server = crate::sip::SipServer::new(config, state.pool.clone(), None);
        let zlm = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", port, "secret"));
        server.set_zlm_client(Some(zlm.clone()));
        let sip = Arc::new(server);
        sip.device_manager()
            .register("dev", "127.0.0.1:5060".parse().unwrap())
            .await;
        state.zlm_client = Some(zlm.clone());
        state.zlm_clients.insert("primary".into(), zlm);
        state.sip_server = Some(sip);
        let event = serde_json::json!({"hook_name":"on_stream_not_found", "schema":"rtsp", "app":"rtp", "stream":"dev_ch", "vhost":"__defaultVhost__", "mediaServerId":"primary"});
        let response = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            handle_webhook_inner(&state, event, Some("secret=secret")),
        )
        .await;
        release.notify_one();
        assert!(
            response.is_ok(),
            "notification waited for pending media startup"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .expect("background media start was not attempted");
        web.abort();
    }

    #[tokio::test]
    async fn on_demand_reconnect_requires_primary_default_rtp_stream() {
        let mut state = crate::test_support::app_state().await;
        let config = crate::config::SipConfig {
            stream_reconnect: Some(crate::config::StreamReconnectConfig::default()),
            ..Default::default()
        };
        let sip = std::sync::Arc::new(crate::sip::SipServer::new(config, state.pool.clone(), None));
        let zlm = std::sync::Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", 9, "secret"));
        state.zlm_client = Some(zlm.clone());
        state.zlm_clients.insert("primary".into(), zlm);
        state.sip_server = Some(sip.clone());

        for (app, vhost, node) in [
            ("other", "__defaultVhost__", Some("primary")),
            ("rtp", "other", Some("primary")),
            ("rtp", "__defaultVhost__", Some("secondary")),
            ("rtp", "__defaultVhost__", None),
        ] {
            let event = serde_json::json!({"hook_name":"on_stream_not_found", "schema":"rtsp", "app":app, "stream":"dev_ch", "vhost":vhost, "mediaServerId":node});
            let _ = handle_webhook_inner(&state, event, Some("secret=secret")).await;
            assert!(
                sip.stream_reconnect_manager()
                    .get_reconnectable()
                    .is_empty(),
                "unexpected reconnect for {app}/{vhost}/{node:?}"
            );
        }
        let event = serde_json::json!({"hook_name":"on_stream_not_found", "schema":"rtsp", "app":"rtp", "stream":"dev_ch", "vhost":"__defaultVhost__", "mediaServerId":"primary"});
        let _ = handle_webhook_inner(&state, event, Some("secret=secret")).await;
        assert_eq!(sip.stream_reconnect_manager().get_reconnectable().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_cleanup_closes_rtp_without_asking_zlm_to_close_later() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let closes = Arc::new(AtomicUsize::new(0));
        let count = closes.clone();
        let router = axum::Router::new()
            .route("/index/api/getMediaInfo", axum::routing::get(|| async { axum::Json(serde_json::json!({"code":0,"online":true,"readerCount":0,"totalReaderCount":0})) }))
            .route("/index/api/isRecording", axum::routing::get(|| async { axum::Json(serde_json::json!({"code":0,"status":false})) }))
            .route("/index/api/closeRtpServer", axum::routing::get(move || { let count = count.clone(); async move { count.fetch_add(1, Ordering::SeqCst); axum::Json(serde_json::json!({"code":0,"hit":1})) } }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let mut server = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", port, "secret"));
        server.set_zlm_client(Some(client.clone()));
        let sip = Arc::new(server);
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        let stream = "34020000001320000001_34020000001310000001";
        let mut session = InviteSession::new(
            "live",
            "34020000001320000001",
            "34020000001310000001",
            StreamType::Play,
            receiver.local_addr().unwrap(),
        );
        session.set_zlm_stream(stream, "rtp");
        session.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(session).await;
        state.zlm_clients.insert("primary".into(), client.clone());
        state.zlm_client = Some(client);
        state.sip_server = Some(sip.clone());
        for (app, vhost) in [
            ("other", Some("__defaultVhost__")),
            ("rtp", Some("other")),
            ("rtp", None),
        ] {
            let event = serde_json::json!({"hook_name":"on_stream_none_reader", "schema":"rtsp", "app":app, "stream":stream, "vhost":vhost, "mediaServerId":"primary"});
            let response = handle_webhook_inner(&state, event, Some("secret=secret")).await;
            assert_eq!(response.0["close"], false);
            assert_eq!(
                closes.load(Ordering::SeqCst),
                0,
                "different or unknown stream identity must not close RTP"
            );
            assert_eq!(
                sip.invite_session_manager()
                    .get("live")
                    .await
                    .unwrap()
                    .status,
                InviteSessionStatus::Active
            );
        }
        let event = serde_json::json!({"hook_name":"on_stream_none_reader", "schema":"rtsp", "app":"rtp", "stream":stream, "vhost":"__defaultVhost__", "mediaServerId":"primary"});
        let response = handle_webhook_inner(&state, event, Some("secret=secret")).await;
        assert_eq!(
            response.0["close"], false,
            "ZLM must not close a later stream after the response"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        let mut buf = [0u8; 2048];
        let n = tokio::time::timeout(std::time::Duration::from_secs(1), receiver.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&buf[..n])
            .unwrap()
            .contains("Call-ID: live"));
        assert_eq!(
            sip.invite_session_manager()
                .get("live")
                .await
                .unwrap()
                .status,
            InviteSessionStatus::Terminated
        );
        web.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_hook_keeps_stream_while_live_operation_is_in_progress() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let called = calls.clone();
        let router = axum::Router::new().route("/index/api/getMediaInfo", axum::routing::get(move || {
            let called = called.clone(); async move { called.fetch_add(1, Ordering::SeqCst); axum::Json(serde_json::json!({"code":0,"online":true,"readerCount":0,"totalReaderCount":0})) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let stream = "34020000001320000001_34020000001310000001";
        let mut session = InviteSession::new(
            "live",
            "34020000001320000001",
            "34020000001310000001",
            StreamType::Play,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.set_zlm_stream(stream, "rtp");
        session.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(session).await;
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", port, "secret"));
        state.zlm_clients.insert("primary".into(), client.clone());
        state.zlm_client = Some(client);
        state.sip_server = Some(sip.clone());
        let _guard = sip.live_stream_lock(stream).lock().await;
        let event = serde_json::json!({"hook_name":"on_stream_none_reader", "schema":"rtsp", "app":"rtp", "stream":stream, "vhost":"__defaultVhost__", "mediaServerId":"primary"});
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            handle_webhook_inner(&state, event, Some("secret=secret")),
        )
        .await
        .unwrap();
        assert_eq!(response.0["close"], false);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "busy hook must not query or close an in-flight stream"
        );
        web.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_hls_policy_preserves_mp4_recording() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mp4 = std::sync::Arc::new(AtomicBool::new(false));
        let flag = mp4.clone();
        let router = axum::Router::new()
            .route("/index/api/getMediaInfo", axum::routing::get(|| async {
                axum::Json(serde_json::json!({"code":0,"online":true,"readerCount":0,"totalReaderCount":0}))
            }))
            .route("/index/api/isRecording", axum::routing::get(move |axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String,String>>| {
                let flag = flag.clone();
                async move { axum::Json(serde_json::json!({"code":0,"status": query.get("type").is_some_and(|t| t == "0") || flag.load(Ordering::SeqCst)})) }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        state.zlm_clients.insert(
            "primary".into(),
            std::sync::Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", port, "secret")),
        );
        let data = StreamNoneReaderData {
            schema: "rtsp".into(),
            app: "rtp".into(),
            stream: "34020000001320000001_34020000001310000001".into(),
            vhost: None,
            media_server_id: Some("primary".into()),
        };
        assert!(!decide_idle_stream(&state, &data).await.close);
        let mut config = crate::config::ZlmConfig::default();
        config.idle_hls_is_recording = false;
        std::sync::Arc::make_mut(&mut state.config).zlm = Some(config);
        assert!(decide_idle_stream(&state, &data).await.close);
        mp4.store(true, Ordering::SeqCst);
        assert!(!decide_idle_stream(&state, &data).await.close);
        web.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_cleanup_fails_closed_if_bye_cannot_be_sent() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let mut state = crate::test_support::app_state().await;
        let sip = std::sync::Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let mut session = InviteSession::new(
            "old",
            "dev",
            "ch",
            StreamType::Play,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.status = InviteSessionStatus::Active;
        session.set_zlm_stream("dev_ch", "rtp");
        sip.invite_session_manager().create(session).await;
        state.sip_server = Some(sip.clone());
        let mut decision = IdleStreamDecision::keep("idle");
        decision.device_id = Some("dev".into());
        decision.channel_id = Some("ch".into());
        assert!(!close_idle_stream(&state, &decision, "old", "dev_ch").await);
        assert_eq!(
            sip.invite_session_manager()
                .get("old")
                .await
                .unwrap()
                .status,
            InviteSessionStatus::Active
        );
    }

    /// 无人观看的回收：设备收到了 BYE，ZLM 却没关掉收流端口。端口交给重试队列。
    #[tokio::test(flavor = "multi_thread")]
    async fn idle_cleanup_whose_rtp_close_fails_leaves_it_for_retry() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let router = axum::Router::new().route(
            "/index/api/closeRtpServer",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"code":-300,"msg":"rejected"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let sip = std::sync::Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        let mut session = InviteSession::new(
            "old",
            "dev",
            "ch",
            StreamType::Play,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.status = InviteSessionStatus::Active;
        session.set_zlm_stream("dev_ch", "rtp");
        sip.invite_session_manager().create(session).await;
        state.sip_server = Some(sip);
        let client = std::sync::Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", port, "secret"));
        state.zlm_client = Some(client.clone());
        let mut decision = IdleStreamDecision::keep("idle");
        decision.device_id = Some("dev".into());
        decision.channel_id = Some("ch".into());
        assert!(!close_idle_stream(&state, &decision, "old", "dev_ch").await);
        assert!(
            client.cleanup_queue().get("dev_ch").is_some(),
            "the open listener was dropped"
        );
        web.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_callback_does_not_close_replacement_during_media_query() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        use std::sync::Arc;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (on_query, wait) = (entered.clone(), release.clone());
        let router = axum::Router::new()
            .route("/index/api/getMediaInfo", axum::routing::get(move || {
                let (entered, release) = (on_query.clone(), wait.clone());
                async move { entered.notify_one(); release.notified().await; axum::Json(serde_json::json!({"code":0,"online":true,"readerCount":0,"totalReaderCount":0})) }
            }))
            .route("/index/api/isRecording", axum::routing::get(|| async { axum::Json(serde_json::json!({"code":0,"status":false})) }))
            .route("/index/api/closeRtpServer", axum::routing::get(|| async { axum::Json(serde_json::json!({"code":0,"hit":1})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        let manager = sip.invite_session_manager();
        let stream = "34020000001320000001_34020000001310000001";
        let make_session = |id| {
            let mut s = InviteSession::new(
                id,
                "34020000001320000001",
                "34020000001310000001",
                StreamType::Play,
                receiver.local_addr().unwrap(),
            );
            s.set_zlm_stream(stream, "rtp");
            s.status = InviteSessionStatus::Active;
            s
        };
        manager.create(make_session("old")).await;
        let client = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", port, "secret"));
        state.zlm_clients.insert("primary".into(), client.clone());
        state.zlm_client = Some(client);
        state.sip_server = Some(sip);
        let event = serde_json::json!({"hook_name":"on_stream_none_reader","schema":"rtsp","app":"rtp","stream":stream,"vhost":"__defaultVhost__","mediaServerId":"primary"});
        let task = tokio::spawn(async move {
            handle_webhook_inner(&state, event, Some("secret=secret"))
                .await
                .0
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        manager
            .update_status("old", InviteSessionStatus::Terminated)
            .await;
        manager.create(make_session("new")).await;
        release.notify_one();
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response["close"], false);
        assert_eq!(
            manager.get("new").await.unwrap().status,
            InviteSessionStatus::Active
        );
        let mut buf = [0u8; 2048];
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(300),
            receiver.recv(&mut buf)
        )
        .await
        .is_err());
        web.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_stream_checks_real_viewer_and_recording_responses() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let has_reader = std::sync::Arc::new(AtomicBool::new(true));
        let reader = has_reader.clone();
        let router = axum::Router::new()
            .route("/index/api/getMediaInfo", axum::routing::get(move || {
                let reader = reader.clone();
                async move {
                    let n = u8::from(reader.load(Ordering::SeqCst));
                    axum::Json(serde_json::json!({"code":0,"online":true,"readerCount":n,"totalReaderCount":n}))
                }
            }))
            .route("/index/api/isRecording", axum::routing::get(|| async {
                axum::Json(serde_json::json!({"code":0,"status":false}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        state.zlm_clients.insert(
            "primary".into(),
            std::sync::Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", port, "secret")),
        );
        let data = StreamNoneReaderData {
            schema: "rtsp".into(),
            app: "rtp".into(),
            stream: "34020000001320000001_34020000001310000001".into(),
            vhost: None,
            media_server_id: Some("primary".into()),
        };
        assert!(!decide_idle_stream(&state, &data).await.close);
        has_reader.store(false, Ordering::SeqCst);
        assert!(decide_idle_stream(&state, &data).await.close);
        web.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_stream_requires_a_known_media_node() {
        let mut state = crate::test_support::app_state().await;
        let mut data = StreamNoneReaderData {
            schema: "rtsp".into(),
            app: "rtp".into(),
            stream: "34020000001320000001_34020000001310000001".into(),
            vhost: None,
            media_server_id: None,
        };
        assert!(!decide_idle_stream(&state, &data).await.close);
        let client = std::sync::Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", 9, "secret"));
        state.zlm_client = Some(client.clone());
        state.zlm_clients.insert("primary".into(), client);
        data.media_server_id = Some("unknown".into());
        assert!(!decide_idle_stream(&state, &data).await.close);
    }

    #[tokio::test]
    async fn live_loss_callbacks_preserve_replacement_and_send_one_bye() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let present = Arc::new(AtomicBool::new(false));
        let flag = present.clone();
        let router = axum::Router::new().route("/index/api/listRtpServer", axum::routing::get(move || {
            let flag = flag.clone();
            async move {
                if flag.load(Ordering::SeqCst) {
                    axum::Json(serde_json::json!({"code":0,"data":[{"port":30000,"stream_id":"dev_ch"}]}))
                } else {
                    axum::Json(serde_json::json!({"code":0}))
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        let manager = sip.invite_session_manager();
        let make_session = |id| {
            let mut session = InviteSession::new(
                id,
                "dev",
                "ch",
                StreamType::Play,
                receiver.local_addr().unwrap(),
            );
            session.set_zlm_stream("dev_ch", "rtp");
            session.status = InviteSessionStatus::Active;
            session
        };
        manager.create(make_session("old")).await;
        let zlm = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", port, "secret"));
        state.zlm_client = Some(zlm.clone());
        state.zlm_clients.insert("primary".into(), zlm);
        state.sip_server = Some(sip);

        let foreign = StreamChangedData {
            schema: "rtsp".into(),
            app: "rtp".into(),
            stream: "dev_ch".into(),
            vhost: "other".into(),
            register: false,
            media_server_id: Some("primary".into()),
        };
        schedule_stream_loss_check(&state, &foreign).await;
        let mut buf = [0u8; 2048];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(800),
                receiver.recv(&mut buf)
            )
            .await
            .is_err(),
            "foreign vhost stopped live dialog"
        );

        schedule_media_loss_check(&state, "dev_ch", None, Some("primary")).await;
        manager
            .update_status("old", InviteSessionStatus::Terminated)
            .await;
        manager.create(make_session("new")).await;
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(800),
            receiver.recv(&mut buf)
        )
        .await
        .is_err());
        assert_eq!(
            manager.get("new").await.unwrap().status,
            InviteSessionStatus::Active
        );

        present.store(true, Ordering::SeqCst);
        schedule_media_loss_check(&state, "dev_ch", None, Some("primary")).await;
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(800),
            receiver.recv(&mut buf)
        )
        .await
        .is_err());
        assert_eq!(
            manager.get("new").await.unwrap().status,
            InviteSessionStatus::Active
        );

        present.store(false, Ordering::SeqCst);
        for _ in 0..4 {
            schedule_media_loss_check(&state, "dev_ch", None, Some("primary")).await;
        }
        let count =
            tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv(&mut buf))
                .await
                .unwrap()
                .unwrap();
        let message = std::str::from_utf8(&buf[..count]).unwrap();
        assert!(message.contains("Call-ID: new"));
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(800),
            receiver.recv(&mut buf)
        )
        .await
        .is_err());
        assert_eq!(
            manager.get("new").await.unwrap().status,
            InviteSessionStatus::Terminated
        );
        web.abort();
    }

    #[tokio::test]
    async fn rtp_timeout_from_unknown_node_does_not_end_live_dialog() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        let mut state = crate::test_support::app_state().await;
        let sip = std::sync::Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
            .await;
        let mut session = InviteSession::new(
            "live-call",
            "dev",
            "ch",
            StreamType::Play,
            receiver.local_addr().unwrap(),
        );
        session.set_zlm_stream("dev_ch", "rtp");
        session.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(session).await;
        let zlm = std::sync::Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", 9, "secret"));
        state.zlm_client = Some(zlm.clone());
        state.zlm_clients.insert("primary".into(), zlm);
        state.sip_server = Some(sip.clone());

        let event = serde_json::json!({"hook_name":"on_rtp_server_timeout", "stream_id":"dev_ch", "port":30000, "mediaServerId":"other"});
        let _ = handle_webhook_inner(&state, event, Some("secret=secret")).await;
        let mut buf = [0u8; 2048];
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(800),
            receiver.recv(&mut buf)
        )
        .await
        .is_err());
        assert_eq!(
            sip.invite_session_manager()
                .get("live-call")
                .await
                .unwrap()
                .status,
            InviteSessionStatus::Active
        );
    }

    /// 一条活动的直播对话（流名 `dev_ch`、Call-ID `live-call`），配一台假 ZLM 和一个
    /// 能收到出站 SIP 的回环 socket。假 ZLM 上**没有**这条流的收流监听，所以只要
    /// 超时回调被放行，半秒后就会发出 BYE。
    struct LiveRig {
        state: crate::AppState,
        sip: std::sync::Arc<crate::sip::SipServer>,
        receiver: tokio::net::UdpSocket,
        /// The text of the BYE received last, if any.
        last_bye: std::sync::Mutex<Option<String>>,
        web: tokio::task::JoinHandle<()>,
    }

    impl LiveRig {
        /// `opened_ago`：这个进程多久之前打开了 `rtp_port`；`None` 表示没打开过。
        async fn new(rtp_port: u16, opened_ago: Option<std::time::Duration>) -> Self {
            Self::build(
                crate::sip::gb28181::invite_session::StreamType::Play,
                Some(rtp_port),
                opened_ago,
                false,
            )
            .await
        }

        /// 换一种会话类型（回放、下载）搭同样的环境。
        async fn for_stream_type(
            stream_type: crate::sip::gb28181::invite_session::StreamType,
            rtp_port: u16,
            opened_ago: Option<std::time::Duration>,
        ) -> Self {
            Self::build(stream_type, Some(rtp_port), opened_ago, false).await
        }

        /// 假 ZLM 上这条流的收流监听**还在**：流只是短暂注销，马上会回来。
        async fn with_listener(
            stream_type: crate::sip::gb28181::invite_session::StreamType,
        ) -> Self {
            Self::build(stream_type, None, None, true).await
        }

        async fn build(
            stream_type: crate::sip::gb28181::invite_session::StreamType,
            rtp_port: Option<u16>,
            opened_ago: Option<std::time::Duration>,
            listener_present: bool,
        ) -> Self {
            use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus};
            let router = axum::Router::new().route(
                "/index/api/listRtpServer",
                axum::routing::get(move || async move {
                    if listener_present {
                        axum::Json(serde_json::json!({"code":0,"data":[{"port":30000,"stream_id":"dev_ch"}]}))
                    } else {
                        axum::Json(serde_json::json!({"code":0}))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let zlm_port = listener.local_addr().unwrap().port();
            let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let mut state = crate::test_support::app_state().await;
            let sip = std::sync::Arc::new(crate::sip::SipServer::new(
                crate::config::SipConfig::default(),
                state.pool.clone(),
                None,
            ));
            let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            sip.set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
                .await;
            let mut session = InviteSession::new(
                "live-call",
                "dev",
                "ch",
                stream_type.clone(),
                receiver.local_addr().unwrap(),
            );
            session.set_zlm_stream("dev_ch", "rtp");
            // 对话内的请求（BYE）要有双方的 tag 和严格递增的序号。
            session.set_local_dialog("local-tag", 1);
            session.set_remote_tag("remote-tag");
            if let Some(port) = rtp_port {
                session.set_rtp_port(port);
            }
            session.status = InviteSessionStatus::Active;
            sip.invite_session_manager().create(session).await;
            let zlm =
                std::sync::Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", zlm_port, "secret"));
            if let (Some(port), Some(ago)) = (rtp_port, opened_ago) {
                zlm.note_rtp_port_opened_at(port, std::time::Instant::now() - ago);
            }
            state.zlm_client = Some(zlm.clone());
            state.zlm_clients.insert("primary".into(), zlm);
            state.sip_server = Some(sip.clone());
            Self {
                state,
                sip,
                receiver,
                last_bye: std::sync::Mutex::new(None),
                web,
            }
        }

        /// 起流成功后回放管理器里会有一条。没有它，媒体丢失后就无处标「待清理」。
        async fn with_playback_entry(mut self) -> Self {
            // 生产环境启动时就会建这张表；测试库只导了 init SQL，没有它。
            crate::db::playback_recovery::ensure_table(&self.state.pool)
                .await
                .unwrap();
            let manager = crate::handlers::playback::PlaybackManager::new();
            manager
                .create(crate::handlers::playback::PlaybackSession {
                    stream_id: "dev_ch".into(),
                    call_id: Some("live-call".into()),
                    device_id: "dev".into(),
                    channel_id: "ch".into(),
                    app: "rtp".into(),
                    stream: "dev_ch".into(),
                    media_server_id: Some("primary".into()),
                    schema: "rtsp".into(),
                    start_time: String::new(),
                    end_time: None,
                    current_time: String::new(),
                    speed: 1.0,
                    paused: false,
                    source: "gb28181_playback_invite".into(),
                    cleanup_pending: false,
                })
                .await;
            self.state.playback_manager = Some(std::sync::Arc::new(manager));
            self
        }

        async fn playback_entry(&self) -> Option<crate::handlers::playback::PlaybackSession> {
            self.state.playback_manager.as_ref()?.get("dev_ch").await
        }

        /// 起流过程的恢复日志行：发 INVITE 之前写入「呼叫中」，收到 200 OK 时推进为
        /// 「活动」并记下远端 tag。序号停在 1。
        async fn journal_playback(&self) {
            crate::db::playback_recovery::insert(
                &self.state.pool,
                &crate::db::playback_recovery::RecoveryRecord {
                    stream_type: crate::db::playback_recovery::PLAYBACK.to_string(),
                    stream_id: "dev_ch".into(),
                    call_id: "live-call".into(),
                    device_id: "dev".into(),
                    channel_id: "ch".into(),
                    ssrc: "1200000001".into(),
                    peer_addr: "127.0.0.1:15060".into(),
                    transport: "unknown".into(),
                    local_tag: Some("local-tag".into()),
                    remote_tag: None,
                    media_server_id: "primary".into(),
                    app: "rtp".into(),
                    state: "inviting".into(),
                    last_cseq: 1,
                    media_port: Some(30000),
                    created_at: None,
                    updated_at: None,
                },
            )
            .await
            .unwrap();
            assert!(
                self.sip
                    .journal_playback_dialog("live-call", "dev_ch")
                    .await,
                "对话缺少远端 tag"
            );
        }

        async fn journal(&self) -> Option<crate::db::playback_recovery::RecoveryRecord> {
            crate::db::playback_recovery::get(&self.state.pool, "dev_ch")
                .await
                .unwrap()
        }

        /// 让这个对话的 BYE 发不出去：信令传输不可用（设备掉线时正是这样）。
        async fn lose_transport(&self) {
            self.sip.take_test_udp_socket().await;
        }

        async fn restore_transport(&self) {
            self.sip
                .set_test_udp_socket(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
                .await;
        }

        /// The CSeq number of the BYE received last.
        fn last_bye_cseq(&self) -> u32 {
            let text = self.last_bye.lock().unwrap().clone().unwrap();
            let line = text
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("cseq:"))
                .unwrap();
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        }

        /// 流注销事件（`on_stream_changed register=false`）。同一次丢失里 ZLM 会按
        /// 每种协议各发一条。
        fn unregister_event(schema: &str) -> serde_json::Value {
            serde_json::json!({
                "hook_name": "on_stream_changed",
                "schema": schema,
                "app": "rtp",
                "stream": "dev_ch",
                "vhost": "__defaultVhost__",
                "register": false,
                "mediaServerId": "primary"
            })
        }

        /// 2026-11-25 在真实 ZLM 上抓到的 `on_rtp_server_timeout` 载荷，逐字段照抄
        /// （`hook_name` 是后端自己按请求路径补进去的）。上游的端口字段叫 `local_port`，
        /// 没有 `port`，也没有 `schema`。
        fn timeout_event(local_port: serde_json::Value) -> serde_json::Value {
            serde_json::json!({
                "hook_name": "on_rtp_server_timeout",
                "app": "rtp",
                "hook_index": 0,
                "local_port": local_port,
                "mediaServerId": "primary",
                "re_use_port": false,
                "ssrc": 0,
                "stream_id": "dev_ch",
                "tcp_mode": 0,
                "vhost": "__defaultVhost__"
            })
        }

        /// 投递一条回调，等延迟检查跑完，返回这期间收到的 BYE 条数。
        async fn deliver(&self, event: serde_json::Value) -> usize {
            // 3B 加固后 hook 全量鉴权：rig 的节点密钥是 "secret"。
            let _ = handle_webhook_inner(&self.state, event, Some("secret=secret")).await;
            let mut buf = [0u8; 2048];
            let mut byes = 0;
            while let Ok(Ok(count)) = tokio::time::timeout(
                std::time::Duration::from_millis(900),
                self.receiver.recv(&mut buf),
            )
            .await
            {
                let text = std::str::from_utf8(&buf[..count]).unwrap().to_owned();
                assert!(text.contains("BYE"), "{text}");
                *self.last_bye.lock().unwrap() = Some(text);
                byes += 1;
            }
            byes
        }

        async fn status(&self) -> crate::sip::gb28181::invite_session::InviteSessionStatus {
            self.sip
                .invite_session_manager()
                .get("live-call")
                .await
                .unwrap()
                .status
        }

        /// ZLM 的收流超时时长，也就是一条回调最早可能在端口打开多久之后到达。
        /// 测试用的配置没有 `[zlm]` 段，后端按默认值处理。
        fn timeout_window() -> std::time::Duration {
            std::time::Duration::from_secs(crate::config::DEFAULT_RTP_SERVER_TIMEOUT_SECS)
        }
    }

    #[tokio::test]
    async fn rtp_timeout_payload_from_real_zlm_ends_the_live_dialog() {
        use crate::sip::gb28181::invite_session::InviteSessionStatus;
        let window = LiveRig::timeout_window();
        let rig = LiveRig::new(30000, Some(window + std::time::Duration::from_secs(1))).await;
        // 端口开了比超时窗口还久：这就是当前对话自己的超时。
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            1
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
        rig.web.abort();
    }

    /// 流名 `{设备}_{通道}` 每个会话都在复用，迟到的回调按流名只会找到新会话。
    /// 端口是回调里唯一由平台决定的身份信息：与当前对话的端口不同，就是上一个对话的。
    #[tokio::test]
    async fn rtp_timeout_for_the_previous_port_spares_the_replacement() {
        use crate::sip::gb28181::invite_session::InviteSessionStatus;
        let window = LiveRig::timeout_window();
        let rig = LiveRig::new(30001, Some(window * 2)).await;
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            0
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Active);
        rig.web.abort();
    }

    /// 端口池只有一百来个端口，新会话完全可能拿到刚被上一个会话用过的端口。这时
    /// 靠时间分辨：ZLM 要在端口打开 `rtp_server_timeout_secs` 秒之后才发超时，
    /// 更早到的只可能是上一个会话留下的。
    #[tokio::test]
    async fn rtp_timeout_on_a_just_reopened_port_is_ignored() {
        use crate::sip::gb28181::invite_session::InviteSessionStatus;
        let window = LiveRig::timeout_window();
        let rig = LiveRig::new(30000, Some(window - std::time::Duration::from_secs(1))).await;
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            0
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Active);
        rig.web.abort();
    }

    /// 过了窗口就放行，否则过度拒绝会让真正断流的直播永远收不到 BYE。
    #[tokio::test]
    async fn rtp_timeout_on_a_reopened_port_after_the_window_ends_the_dialog() {
        use crate::sip::gb28181::invite_session::InviteSessionStatus;
        let window = LiveRig::timeout_window();
        let rig = LiveRig::new(30000, Some(window)).await;
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            1
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
        rig.web.abort();
    }

    /// 载荷里没有端口（或这个进程没打开过它）就无从分辨新旧，退回原有的监听检查。
    #[tokio::test]
    async fn rtp_timeout_without_a_usable_port_falls_back_to_the_listener_check() {
        use crate::sip::gb28181::invite_session::InviteSessionStatus;
        for opened in [Some(std::time::Duration::from_secs(1)), None] {
            let rig = LiveRig::new(30000, opened).await;
            let mut event = LiveRig::timeout_event(serde_json::json!(30000));
            event.as_object_mut().unwrap().remove("local_port");
            assert_eq!(
                rig.deliver(event).await,
                1,
                "载荷不带端口: opened={opened:?}"
            );
            assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
            rig.web.abort();

            let rig = LiveRig::new(30001, None).await;
            // 端口对得上，但这个进程没打开过它（比如重启之后），时间闸不适用。
            assert_eq!(
                rig.deliver(LiveRig::timeout_event(serde_json::json!(30001)))
                    .await,
                1
            );
            assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
            rig.web.abort();
        }
    }

    /// `port` 是早期手写测试用的字段名；真实 ZLM 发的是 `local_port`，两个都认。
    #[tokio::test]
    async fn rtp_timeout_accepts_the_port_field_as_an_alias() {
        use crate::sip::gb28181::invite_session::InviteSessionStatus;
        let window = LiveRig::timeout_window();
        let rig = LiveRig::new(30001, Some(window * 2)).await;
        let alias = |port: u16| {
            let mut event = LiveRig::timeout_event(serde_json::Value::Null);
            event.as_object_mut().unwrap().remove("local_port");
            event["port"] = serde_json::json!(port);
            event
        };
        assert_eq!(rig.deliver(alias(30000)).await, 0);
        assert_eq!(rig.status().await, InviteSessionStatus::Active);
        assert_eq!(rig.deliver(alias(30001)).await, 1);
        assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
        rig.web.abort();
    }

    /// 窗口用的是配置里的 `zlm.rtp_server_timeout_secs`，不是写死的默认值。
    #[tokio::test]
    async fn rtp_timeout_window_follows_the_configured_zlm_timeout() {
        use crate::sip::gb28181::invite_session::InviteSessionStatus;
        let mut rig = LiveRig::new(30000, Some(std::time::Duration::from_secs(20))).await;
        let configured = |timeout_secs: u64| {
            let mut config = crate::test_support::app_config();
            config.zlm = Some(crate::config::ZlmConfig {
                rtp_server_timeout_secs: timeout_secs,
                ..Default::default()
            });
            std::sync::Arc::new(config)
        };
        rig.state.config = configured(60);
        // 按默认的 15 秒，20 秒前打开的端口早过了窗口；按配置的 60 秒还没有。
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            0
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Active);

        rig.state.config = configured(10);
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            1
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
        rig.web.abort();
    }

    /// 回放的流没了（设备停了推流，ZLM 超时后自己关掉收流端口）：对话结束，
    /// 回放列表里也不再留着它。此前回放的收流超时不看节点、不辨新旧，直接按流名发 BYE。
    #[tokio::test]
    async fn playback_media_loss_ends_the_dialog_and_the_playback() {
        use crate::sip::gb28181::invite_session::{InviteSessionStatus, StreamType};
        let window = LiveRig::timeout_window();
        let rig = LiveRig::for_stream_type(
            StreamType::Playback,
            30000,
            Some(window + std::time::Duration::from_secs(1)),
        )
        .await
        .with_playback_entry()
        .await;
        rig.journal_playback().await;
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            1
        );
        assert_eq!(
            rig.last_bye_cseq(),
            2,
            "BYE 是对话内请求，序号在 INVITE 之后"
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
        assert!(
            rig.playback_entry().await.is_none(),
            "回放列表里不应再留着它"
        );
        assert!(rig.journal().await.is_none(), "对话结束，恢复日志随之删除");
        rig.web.abort();
    }

    /// 同一次丢失会报好几遍：超时回调、每种协议各一条的注销事件、hook 的重试。
    /// 下载以超时作为结束信号，对话只能结束一次。
    #[tokio::test]
    async fn download_media_loss_sends_exactly_one_bye_however_often_it_is_reported() {
        use crate::sip::gb28181::invite_session::{InviteSessionStatus, StreamType};
        let window = LiveRig::timeout_window();
        let rig = LiveRig::for_stream_type(
            StreamType::Download,
            30000,
            Some(window + std::time::Duration::from_secs(1)),
        )
        .await;
        let mut byes = 0;
        for _ in 0..2 {
            byes += rig
                .deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await;
        }
        for schema in ["rtsp", "rtmp", "fmp4", "ts"] {
            byes += rig.deliver(LiveRig::unregister_event(schema)).await;
        }
        assert_eq!(byes, 1);
        assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
        rig.web.abort();
    }

    /// 回放的 BYE 发不出去（设备掉了，信令传输不可用）：对话保留为待清理 —— 删掉它
    /// 就再也没有办法结束设备侧的对话 —— 恢复日志和回放列表都标出来等重试。
    /// 预留过的序号不回收。
    #[tokio::test]
    async fn playback_media_loss_whose_bye_cannot_be_sent_is_left_for_retry() {
        use crate::sip::gb28181::invite_session::{InviteSessionStatus, StreamType};
        let window = LiveRig::timeout_window();
        let rig = LiveRig::for_stream_type(
            StreamType::Playback,
            30000,
            Some(window + std::time::Duration::from_secs(1)),
        )
        .await
        .with_playback_entry()
        .await;
        rig.journal_playback().await;
        rig.lose_transport().await;
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            0
        );
        assert_eq!(
            rig.status().await,
            InviteSessionStatus::Active,
            "对话要留着等重试"
        );
        assert!(
            rig.playback_entry()
                .await
                .is_some_and(|entry| entry.cleanup_pending),
            "回放条目应标为待清理"
        );
        let saved = rig.journal().await.unwrap();
        assert_eq!(saved.state, "cleanup_pending");
        assert_eq!(saved.last_cseq, 2, "预留过的序号不回收");

        // hook 会自己重试（默认 3 秒后一次）；传输恢复后这一次上报结束对话，序号是新的。
        rig.restore_transport().await;
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            1
        );
        assert_eq!(rig.last_bye_cseq(), 3);
        assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
        assert!(rig.playback_entry().await.is_none());
        assert!(rig.journal().await.is_none(), "对话结束，恢复日志随之删除");
        rig.web.abort();
    }

    /// 媒体只在主节点上收；别的节点报的丢失与这条对话无关。此前回放和下载不看节点。
    #[tokio::test]
    async fn media_loss_from_another_node_spares_playback_and_download_dialogs() {
        use crate::sip::gb28181::invite_session::{InviteSessionStatus, StreamType};
        for stream_type in [StreamType::Playback, StreamType::Download] {
            let rig = LiveRig::for_stream_type(stream_type.clone(), 30000, None).await;
            let mut event = LiveRig::timeout_event(serde_json::json!(30000));
            event["mediaServerId"] = serde_json::json!("other");
            assert_eq!(rig.deliver(event).await, 0, "{stream_type:?}");
            let mut event = LiveRig::unregister_event("rtsp");
            event["mediaServerId"] = serde_json::json!("other");
            assert_eq!(rig.deliver(event).await, 0, "{stream_type:?}");
            assert_eq!(rig.status().await, InviteSessionStatus::Active);
            rig.web.abort();
        }
    }

    /// 顶替进来的回放用的是新端口；上一个回放的端口报的超时是迟到的，不能伤到它。
    #[tokio::test]
    async fn late_timeout_for_the_previous_port_spares_the_replacement_playback() {
        use crate::sip::gb28181::invite_session::{InviteSessionStatus, StreamType};
        let window = LiveRig::timeout_window();
        let rig = LiveRig::for_stream_type(StreamType::Playback, 30001, Some(window * 2)).await;
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            0
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Active);
        rig.web.abort();
    }

    /// 流注销同样说明流没了：收流监听确实不在了才结束对话。
    #[tokio::test]
    async fn stream_unregister_ends_playback_and_download_dialogs_once_the_listener_is_gone() {
        use crate::sip::gb28181::invite_session::{InviteSessionStatus, StreamType};
        for stream_type in [StreamType::Playback, StreamType::Download] {
            let rig = LiveRig::for_stream_type(stream_type.clone(), 30000, None).await;
            assert_eq!(
                rig.deliver(LiveRig::unregister_event("rtsp")).await,
                1,
                "{stream_type:?}"
            );
            assert_eq!(
                rig.status().await,
                InviteSessionStatus::Terminated,
                "{stream_type:?}"
            );
            rig.web.abort();
        }
    }

    /// 监听还在就不动：流可能只是短暂注销又注册回来。
    #[tokio::test]
    async fn stream_unregister_spares_a_dialog_whose_listener_is_still_there() {
        use crate::sip::gb28181::invite_session::{InviteSessionStatus, StreamType};
        for stream_type in [StreamType::Play, StreamType::Playback, StreamType::Download] {
            let rig = LiveRig::with_listener(stream_type.clone()).await;
            assert_eq!(
                rig.deliver(LiveRig::unregister_event("rtsp")).await,
                0,
                "{stream_type:?}"
            );
            assert_eq!(
                rig.status().await,
                InviteSessionStatus::Active,
                "{stream_type:?}"
            );
            rig.web.abort();
        }
    }

    /// 这个进程没打开过的端口不参与时间闸：别把重启后第一个超时也拦掉。
    #[tokio::test]
    async fn rtp_timeout_for_a_port_opened_before_this_process_is_not_gated_on_time() {
        use crate::sip::gb28181::invite_session::InviteSessionStatus;
        let rig = LiveRig::new(30000, None).await;
        assert_eq!(
            rig.deliver(LiveRig::timeout_event(serde_json::json!(30000)))
                .await,
            1
        );
        assert_eq!(rig.status().await, InviteSessionStatus::Terminated);
        rig.web.abort();
    }

    #[cfg(test)]
    #[tokio::test]
    async fn opening_rtp_port_does_not_confirm_media_arrival() {
        let mut state = crate::test_support::app_state().await;
        let sip = std::sync::Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let waiter = sip.media_waiter_manager();
        state.sip_server = Some(sip);
        let zlm = std::sync::Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", 9, "secret"));
        state.zlm_client = Some(zlm.clone());
        state.zlm_clients.insert("primary".into(), zlm);
        let (_, mut rx) = waiter.register("play-test", "device_channel", "rtp", 10);

        let opened = serde_json::json!({
            "hook_name": "on_rtp_server_started",
            "stream_id": "device_channel",
            "port": 30000
        });
        let _ = handle_webhook_inner(&state, opened, Some("secret=secret")).await;
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(waiter.active_count(), 1);

        for (hook, app, vhost, registered, node) in [
            ("on_stream_started", "rtp", "other", true, Some("primary")),
            (
                "on_stream_started",
                "other",
                "__defaultVhost__",
                true,
                Some("primary"),
            ),
            (
                "on_stream_started",
                "rtp",
                "__defaultVhost__",
                false,
                Some("primary"),
            ),
            ("on_stream_changed", "rtp", "other", true, Some("primary")),
            (
                "on_stream_started",
                "rtp",
                "__defaultVhost__",
                true,
                Some("secondary"),
            ),
            (
                "on_stream_changed",
                "rtp",
                "__defaultVhost__",
                true,
                Some("secondary"),
            ),
            ("on_stream_started", "rtp", "__defaultVhost__", true, None),
            ("on_stream_changed", "rtp", "__defaultVhost__", true, None),
        ] {
            let event = serde_json::json!({
                "hook_name": hook, "schema": "rtsp", "app": app,
                "stream": "device_channel", "vhost": vhost, "regist": registered, "mediaServerId": node
            });
            let _ = handle_webhook_inner(&state, event, Some("secret=secret")).await;
            assert!(
                matches!(
                    rx.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ),
                "wrong stream identity or state woke waiter: {hook} {app} {vhost} {registered}"
            );
        }

        let arrived = serde_json::json!({
            "hook_name": "on_stream_started",
            "schema": "rtsp",
            "app": "rtp",
            "stream": "device_channel",
            "vhost": "__defaultVhost__",
            "mediaServerId": "primary",
            "regist": true
        });
        let _ = handle_webhook_inner(&state, arrived, Some("secret=secret")).await;
        assert!(matches!(
            rx.await,
            Ok(crate::sip::gb28181::media_waiter::MediaWaitResult::MediaReady { .. })
        ));

        let mut event = serde_json::json!({"hook_name":"on_stream_changed", "schema":"rtsp", "app":"rtp", "stream":"early", "vhost":"__defaultVhost__", "regist":true, "mediaServerId":"secondary"});
        let _ = handle_webhook_inner(&state, event.clone(), Some("secret=secret")).await;
        let (_, mut early_rx) = waiter.register("early-call", "early", "rtp", 10);
        assert!(
            matches!(
                early_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "foreign node created early-ready entry"
        );
        event["mediaServerId"] = "primary".into();
        let _ = handle_webhook_inner(&state, event, Some("secret=secret")).await;
        assert!(matches!(
            early_rx.await,
            Ok(crate::sip::gb28181::media_waiter::MediaWaitResult::MediaReady { .. })
        ));
    }

    #[cfg(test)]
    #[tokio::test]
    async fn hook_diagnostics_only_capture_authenticated_play_metadata() {
        let mut state = crate::test_support::app_state().await;
        state.zlm_client = Some(std::sync::Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            8080,
            "configured-secret",
        )));
        let event = serde_json::json!({
            "hook_name": "on_play",
            "ip": "127.0.0.1",
            "port": 1234,
            "schema": "rtsp",
            "app": "rtp",
            "stream": "device_channel",
            "vhost": "__defaultVhost__",
            "secret": "body-secret-must-not-leak"
        });
        let rejected = handle_webhook_inner(&state, event.clone(), Some("secret=wrong")).await;
        assert_ne!(rejected.0["code"], 0);
        assert!(state.hook_diagnostics.list().is_empty());

        let accepted =
            handle_webhook_inner(&state, event.clone(), Some("secret=configured-secret")).await;
        assert_eq!(accepted.0["code"], 0);
        let entries = state.hook_diagnostics.list();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].stream.as_deref(), Some("device_channel"));
        let json = serde_json::to_string(&entries).unwrap();
        assert!(!json.contains("configured-secret"));
        assert!(!json.contains("body-secret"));

        let mut sensitive_event = event;
        sensitive_event["stream"] = serde_json::json!("configured-secret");
        let _ =
            handle_webhook_inner(&state, sensitive_event, Some("secret=configured-secret")).await;
        let redacted = serde_json::to_string(&state.hook_diagnostics.list()).unwrap();
        assert!(!redacted.contains("configured-secret"));
    }

    // ============== ZLM 响应契约 ==============
    //
    // ZLMediaKit 直接读**响应顶层**的字段：
    //   * `code`  —— 0 放行 / 非 0 拒绝（on_publish / on_play 鉴权结论）
    //   * `close` —— on_stream_none_reader 是否关闭该无人流
    //
    // 本项目早期实现把所有 hook 都包成统一信封
    // `{"code":0,"msg":"成功","data":{...}}`：`code` 恰好在顶层所以鉴权
    // 看起来正常，但 `close` 被埋进 `data`，ZLM 永远读不到。

    #[test]
    fn hook_responses_are_flat_for_zlm() {
        let ok = hook_ok_response();
        assert_eq!(ok["code"], 0);
        assert!(
            ok.get("data").is_none(),
            "ZLM 不识统一信封，响应不能带 data 包装"
        );

        let err = hook_error_response("Unauthorized: secret mismatch");
        assert_ne!(err["code"], 0, "鉴权失败必须返回非 0 顶层 code");
        assert!(err.get("data").is_none());
    }

    #[test]
    fn none_reader_response_exposes_close_at_top_level() {
        let mut decision = IdleStreamDecision::keep("无人观看，回收资源");
        decision.close = true;
        let v = none_reader_response(&decision);
        assert_eq!(v["code"], 0);
        assert_eq!(v["close"], true, "close 必须在顶层，ZLM 才读得到");
        assert!(v.get("data").is_none());

        let keep = none_reader_response(&IdleStreamDecision::keep("正在录像"));
        assert_eq!(keep["close"], false);
        assert_eq!(keep["msg"], "正在录像");
    }

    #[test]
    fn idle_decision_keep_never_closes() {
        for reason in ["非国标流（推流/拉流代理），交由用户停止", "ZLM 正在录像"]
        {
            let d = IdleStreamDecision::keep(reason);
            assert!(!d.close);
            assert_eq!(d.reason, reason);
            assert!(d.device_id.is_none() && d.channel_id.is_none());
        }
    }

    /// 本平台自己的流名是 `{device}_{channel}`（下划线），
    /// 解析必须认这个格式 —— 否则按需拉流/无人观看关流对自家流全部失效。
    #[test]
    fn parse_stream_id_handles_platform_stream_names() {
        let (d, c) = parse_stream_id("34020000001320000001_34020000001320000002").unwrap();
        assert_eq!(d, "34020000001320000001");
        assert_eq!(c, "34020000001320000002");
        // 推流/代理流不属于国标流
        assert!(parse_stream_id("push_stream1").is_none());
        assert!(parse_stream_id("proxy_abc").is_none());
        assert!(parse_stream_id("plainstream").is_none());
    }

    #[test]
    fn test_parse_stream_id_dollar() {
        let s = "34020000002000000001$101";
        let res = parse_stream_id(s);
        assert!(res.is_some());
        let (d, c) = res.unwrap();
        assert_eq!(d, "34020000002000000001");
        assert_eq!(c, "101");
    }

    #[test]
    fn test_parse_stream_id_slash() {
        let s = "device/channel";
        let res = parse_stream_id(s);
        assert!(res.is_some());
        let (d, c) = res.unwrap();
        assert_eq!(d, "device");
        assert_eq!(c, "channel");
    }

    #[test]
    fn test_parse_record_time_ms_unix() {
        let v = "1620000000"; // seconds
        let ms = parse_record_time_ms(v);
        assert!(ms >= 1620000000 * 1000);
    }

    // ============== ZlmHookEvent 解析测试（Phase 4.1） ==============

    #[test]
    fn test_zlm_hook_event_parse_stream_changed() {
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_stream_changed"),
            ZlmHookEvent::StreamChanged
        );
    }

    #[test]
    fn test_zlm_hook_event_parse_publish_play() {
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_publish"),
            ZlmHookEvent::Publish
        );
        assert_eq!(ZlmHookEvent::from_hook_name("on_play"), ZlmHookEvent::Play);
    }

    #[test]
    fn test_zlm_hook_event_parse_server_events() {
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_server_started"),
            ZlmHookEvent::ServerStarted
        );
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_server_keepalive"),
            ZlmHookEvent::ServerKeepalive
        );
    }

    #[test]
    fn test_zlm_hook_event_parse_stream_lifecycle() {
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_stream_not_found"),
            ZlmHookEvent::StreamNotFound
        );
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_stream_none_reader"),
            ZlmHookEvent::StreamNoneReader
        );
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_stream_started"),
            ZlmHookEvent::StreamStarted
        );
    }

    #[test]
    fn test_zlm_hook_event_parse_rtp_events() {
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_rtp_server_started"),
            ZlmHookEvent::RtpServerStarted
        );
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_rtp_server_timeout"),
            ZlmHookEvent::RtpServerTimeout
        );
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_send_rtp_stopped"),
            ZlmHookEvent::SendRtpStopped
        );
    }

    #[test]
    fn test_zlm_hook_event_parse_record_aliases() {
        // 兼容两个常见 hook 名
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_record_mp4"),
            ZlmHookEvent::RecordMp4
        );
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_record_file"),
            ZlmHookEvent::RecordMp4
        );
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_record_progress"),
            ZlmHookEvent::RecordProgress
        );
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_flow_report"),
            ZlmHookEvent::FlowReport
        );
    }

    #[test]
    fn test_zlm_hook_event_unknown_and_default_response() {
        // 未知 hook 名称 → Unknown
        assert_eq!(
            ZlmHookEvent::from_hook_name("on_something_made_up"),
            ZlmHookEvent::Unknown
        );
        // default_response 始终是统一的成功结构
        let resp = ZlmHookEvent::StreamChanged.default_response();
        assert_eq!(resp["code"], 0);
        assert_eq!(resp["msg"], "success");
        // 同样适用于 Unknown（保持前端可正常处理）
        let resp_unknown = ZlmHookEvent::Unknown.default_response();
        assert_eq!(resp_unknown["code"], 0);
    }

    // ============== Phase 4.3: set_server_config wiremock 集成测试 ==============
    //
    // 验证 `on_server_started` 自动配置循环中，所有 `set_server_config` 调用
    // （hook.enable / hook.on_* / rtp.port_range / send_rtp.port_range /
    //  protocol.enable_*）实际以正确的 payload 命中 ZLM HTTP API。
    //
    // 由于完整 on_server_started handler 需要 AppState（DB pool / Redis 等），
    // 这里只测底层 `ZlmClient::set_server_config` 的端到端 HTTP 行为，hook.rs
    // 调用端与 client.rs 通过同一方法对接。

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_on_server_started_auto_configures_rtp_port_range() {
        // 1. 启动 wiremock 模拟 ZLM HTTP 服务
        let mock_server = MockServer::start().await;

        // 2. 注册 setServerConfig 端点：返回 code=0
        //    ZLM 只认 GET + 查询参数（`?key=value`），不接受 JSON body
        Mock::given(method("GET"))
            .and(path("/index/api/setServerConfig"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0
            })))
            .expect(1..) // 至少 1 次（实际会更多：hooks + rtp + protocols）
            .mount(&mock_server)
            .await;

        // 3. 构造 ZlmClient，指向 mock server
        let uri = mock_server.uri();
        // uri 形如 "http://127.0.0.1:PORT"
        let stripped = uri.trim_start_matches("http://");
        let mut parts = stripped.splitn(2, ':');
        let ip = parts.next().unwrap_or("127.0.0.1").to_string();
        let port: u16 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(80);

        let zlm_client = crate::zlm::ZlmClient::new(&ip, port, "test-secret");

        // 4. 模拟 on_server_started 中的 3 类 set_server_config 调用
        let secret = "test-secret";

        // (a) hook URL（已有的 Phase 4.1 行为）
        zlm_client
            .set_server_config(secret, "hook.enable", "1")
            .await
            .expect("set_server_config hook.enable");

        // (b) rtp.port_range —— set_rtp_port_range helper handles comma→dash conversion
        crate::zlm::client::set_rtp_port_range(
            &zlm_client,
            secret,
            "rtp.port_range",
            "30000,30200",
        )
        .await
        .expect("set_rtp_port_range rtp.port_range");

        // (c) send_rtp.port_range
        let srtp_value = format!("{}-{}", 40000, 40200);
        zlm_client
            .set_server_config(secret, "send_rtp.port_range", &srtp_value)
            .await
            .expect("set_server_config send_rtp.port_range");

        // (d) 协议开关
        for (key, value) in PROTOCOL_ENABLE_FLAGS {
            zlm_client
                .set_server_config(secret, key, value)
                .await
                .expect("set_server_config protocol flag");
        }

        // 5. 验证 mock server 收到了所有调用（>= 9 次：1 hook + 2 rtp + 6 protocols）
        let received = mock_server.received_requests().await.unwrap_or_default();
        assert!(
            received.len() >= 9,
            "expected at least 9 setServerConfig calls, got {}",
            received.len()
        );

        // 6. 验证每个关键 key 都被正确设置。
        //    注意：ZLM 的 setServerConfig 只认**查询参数**（`?key=value`），
        //    所以这里必须看 URL 而不是 body —— 早先的实现发 JSON body，
        //    ZLM 会返回 code:0 但什么都不改（autoConfig 静默失效）。
        let mut found_rtp_port_range = false;
        let mut found_send_rtp_port_range = false;
        let mut protocol_flags = std::collections::HashSet::new();
        for req in &received {
            let body = req.url.query().unwrap_or_default().to_string();
            if body.contains("rtp.port_range=30000-30200") {
                found_rtp_port_range = true;
            }
            if body.contains("send_rtp.port_range=40000-40200") {
                found_send_rtp_port_range = true;
            }
            for flag in [
                "protocol.enable_rtsp",
                "protocol.enable_rtmp",
                "protocol.enable_hls",
                "protocol.enable_http",
                "protocol.enable_ws",
                "protocol.enable_rtp",
            ] {
                if body.contains(&format!("{flag}=")) {
                    protocol_flags.insert(flag.to_string());
                }
            }
        }
        assert!(
            found_rtp_port_range,
            "rtp.port_range=30000-30200 not seen in requests"
        );
        assert!(
            found_send_rtp_port_range,
            "send_rtp.port_range=40000-40200 not seen in requests"
        );
        assert_eq!(
            protocol_flags.len(),
            6,
            "expected 6 protocol.enable_* flags, saw {:?}",
            protocol_flags
        );
    }

    // ============== on_flow_report → StateStore 同步（2026-09-11 cache 迁移） ==============

    /// 构造一个带 `MediaServerLoad` 的内存 StateStore
    fn store_with(
        id: &str,
        stream_count: i64,
        rtp_server_count: i32,
        online: bool,
    ) -> crate::state_store::StateStore {
        let store = crate::state_store::StateStore::in_memory();
        store.set_media_server(
            id,
            crate::state_store::MediaServerLoad {
                server_id: id.to_string(),
                stream_count,
                rtp_server_count,
                online,
                last_keepalive: chrono::Utc::now(),
            },
        );
        store
    }

    #[test]
    fn test_flow_report_creates_entry_for_unknown_server() {
        let store = crate::state_store::StateStore::in_memory();
        sync_media_server_stream_count(&store, "zlm-new", 7);
        let load = store
            .get_media_server("zlm-new")
            .expect("entry should be created");
        assert_eq!(load.stream_count, 7);
        assert_eq!(load.server_id, "zlm-new");
        assert!(load.online, "刚上报过 flow report 的节点应视为在线");
    }

    #[test]
    fn test_flow_report_overwrites_stream_count_with_absolute_value() {
        // `sync_media_server_stream_count` 的语义是"写入绝对值"（调用方
        // 现在从 ZLM getMediaList 取真实流数，而不是从 flow report 载荷里读）
        let store = store_with("zlm-a", 10, 3, true);
        sync_media_server_stream_count(&store, "zlm-a", 4);
        let load = store.get_media_server("zlm-a").unwrap();
        assert_eq!(load.stream_count, 4, "应被绝对计数覆盖");
        assert_eq!(load.rtp_server_count, 3, "不应触碰 rtp_server_count");
    }

    #[test]
    fn test_flow_report_corrects_drift_downward() {
        // 绝对写入可以纠正 on_stream_changed 增减路径累积的漂移
        // （例如漏收 unregister）
        let store = store_with("zlm-a", 99, 0, true);
        sync_media_server_stream_count(&store, "zlm-a", 0);
        assert_eq!(store.get_media_server("zlm-a").unwrap().stream_count, 0);
    }

    #[test]
    fn test_flow_report_preserves_existing_offline_flag() {
        // 关键回归保护：不能因为收到 flow report 就把已判离线的节点重新置为 online，
        // 否则内存后端的 `media_server_select_least_loaded_filtered`（按 online 过滤）
        // 会重新把该节点纳入候选。
        let store = store_with("zlm-a", 2, 0, false);
        sync_media_server_stream_count(&store, "zlm-a", 5);
        let load = store.get_media_server("zlm-a").unwrap();
        assert_eq!(load.stream_count, 5, "计数仍应更新");
        assert!(!load.online, "已有条目的 online 不应被 flow report 覆盖");
    }
}

#[cfg(test)]
mod hook_config_tests {
    use super::*;

    #[test]
    fn hook_base_url_normalizes_known_shapes() {
        assert_eq!(
            hook_base_url("http://127.0.0.1:18080/api/zlm/hook"),
            "http://127.0.0.1:18080"
        );
        assert_eq!(
            hook_base_url("http://127.0.0.1:18080/api/hook/on_play"),
            "http://127.0.0.1:18080"
        );
        assert_eq!(
            hook_base_url("http://example.com:9000/"),
            "http://example.com:9000"
        );
        assert_eq!(
            hook_base_url("http://example.com:9000"),
            "http://example.com:9000"
        );
    }

    /// 真实 ZLM 经 `[hook] admin_params` 把 secret 作为 URL 查询参数附加，
    /// body 里没有它。此前只从 body 读 → 所有带鉴权的 on_publish / on_play
    /// 一律 "secret mismatch"，ZLM 因此拒绝一切推流与播放。
    #[test]
    fn secret_is_read_from_query_string() {
        assert_eq!(
            secret_from_query(Some("secret=abc123")).as_deref(),
            Some("abc123")
        );
        // 与其它参数混排
        assert_eq!(
            secret_from_query(Some("foo=1&secret=S%2B%2F%3D&bar=2")).as_deref(),
            Some("S+/=")
        );
        // `+` 视作空格（表单编码习惯）
        assert_eq!(
            secret_from_query(Some("secret=a+b")).as_deref(),
            Some("a b")
        );
        assert_eq!(secret_from_query(Some("other=1")), None);
        assert_eq!(secret_from_query(Some("")), None);
        assert_eq!(secret_from_query(None), None);
        // 键名必须完全匹配，不能把 `mysecret=` 当成 secret
        assert_eq!(secret_from_query(Some("mysecret=x")), None);
    }

    #[test]
    fn percent_decode_handles_malformed_input() {
        assert_eq!(percent_decode("abc"), "abc");
        assert_eq!(percent_decode("%41%42"), "AB");
        // 截断的百分号序列原样保留，不 panic
        assert_eq!(percent_decode("a%4"), "a%4");
        assert_eq!(percent_decode("a%zz"), "a%zz");
    }

    #[test]
    fn hook_event_url_appends_api_hook_path() {
        assert_eq!(
            hook_event_url("http://h:1", "on_play"),
            "http://h:1/api/hook/on_play"
        );
        // 结尾多余斜杠不应产生空段
        assert_eq!(
            hook_event_url("http://h:1/", "on_publish"),
            "http://h:1/api/hook/on_publish"
        );
    }

    /// 每个事件都必须拿到**不同**的 URL —— 真实 ZLM 靠 URL 区分事件，
    /// 共用同一个地址会让 body（无 hook_name）无法判别类型。
    #[test]
    fn hook_config_items_use_distinct_per_event_urls() {
        let items = hook_config_items("http://127.0.0.1:18080/api/zlm/hook", "s3cr3t");
        assert_eq!(items[0], ("hook.enable".to_string(), "1".to_string()));
        // admin_params 必须带上 secret —— ZLM 靠它把 secret 附加到 hook URL 上
        assert!(
            items
                .iter()
                .any(|(k, v)| k == "hook.admin_params" && v == "secret=s3cr3t"),
            "必须配置 hook.admin_params=secret=<node secret>"
        );
        // enable + admin_params + timeoutSec + 每个事件 1 项
        assert_eq!(items.len(), 3 + CONFIGURED_HOOK_EVENTS.len());

        let mut urls: Vec<&String> = items
            .iter()
            .filter(|(k, _)| k.starts_with("hook.on_"))
            .map(|(_, v)| v)
            .collect();
        let total = urls.len();
        urls.sort();
        urls.dedup();
        assert_eq!(urls.len(), total, "每个事件的回调 URL 必须互不相同");

        // 只校验事件项（`hook.on_*`）；enable / admin_params / timeoutSec
        // 不是 URL，不参与该断言。
        for (key, value) in &items {
            if let Some(event) = key.strip_prefix("hook.on_") {
                assert!(
                    value.contains(&format!("/api/hook/on_{}", event)),
                    "{} 的 URL 应以 /api/hook/on_{} 结尾，实际 {}",
                    key,
                    event,
                    value
                );
            }
        }
    }
}

#[cfg(test)]
mod stream_count_tests {
    use super::*;
    use crate::state_store::StateStore;

    /// **回归**：流计数必须由**绝对值**决定 —— 重复的 register 事件不得让它虚高。
    ///
    /// 修复前是增量计数：`regist=true` 无条件 +1（不判断该流是否已计入），
    /// 同一路流重注册 / 事件被投递两次都会 +1，而配对的 `regist=false` 只 -1
    /// ⇒ 差额**永久留在计数里**；减法又饱和在 0，多余的注销会吞掉后续其它流
    /// 的减法。而 `select_least_loaded` 直接按这个计数选节点 ⇒ 计数偏高会让
    /// 该节点被长期跳过。
    #[test]
    fn absolute_count_overwrite_is_idempotent() {
        let store = StateStore::in_memory();

        // 第一次：ZLM 报 2 路流
        assert!(apply_absolute_stream_count(&store, "zlm-a", Some(2)));
        assert_eq!(
            store.get_media_server("zlm-a").unwrap().stream_count,
            2,
            "首次应写入绝对值"
        );

        // 重复的 register 事件 —— ZLM 仍然报 2 路流 → 计数必须仍是 2
        // （增量路径在这里会变成 3、4、5…）
        for _ in 0..5 {
            apply_absolute_stream_count(&store, "zlm-a", Some(2));
        }
        assert_eq!(
            store.get_media_server("zlm-a").unwrap().stream_count,
            2,
            "重复事件不得让计数虚高"
        );

        // 流真的少了一路 → 绝对值跟着降
        apply_absolute_stream_count(&store, "zlm-a", Some(1));
        assert_eq!(store.get_media_server("zlm-a").unwrap().stream_count, 1);
    }

    /// **回归**：问不到 ZLM 时**保持原值**，不得用猜的增量去覆盖。
    #[test]
    fn keeps_previous_value_when_zlm_is_unreachable() {
        let store = StateStore::in_memory();
        apply_absolute_stream_count(&store, "zlm-b", Some(7));
        assert_eq!(store.get_media_server("zlm-b").unwrap().stream_count, 7);

        // 问不到 → 不写
        assert!(
            !apply_absolute_stream_count(&store, "zlm-b", None),
            "问不到 ZLM 时不应写入"
        );
        assert_eq!(
            store.get_media_server("zlm-b").unwrap().stream_count,
            7,
            "问不到 ZLM 时必须保持原值"
        );
    }

    /// **回归**：节点首次出现在 StateStore 时也能正确落绝对值。
    #[test]
    fn creates_entry_for_unknown_node() {
        let store = StateStore::in_memory();
        assert!(store.get_media_server("zlm-new").is_none());
        assert!(apply_absolute_stream_count(&store, "zlm-new", Some(3)));
        let s = store.get_media_server("zlm-new").expect("entry created");
        assert_eq!(s.stream_count, 3);
        assert_eq!(s.server_id, "zlm-new");
    }
}

#[cfg(test)]
mod universal_auth_tests {
    use super::*;
    use std::sync::Arc;

    /// 带节点密钥的 state + 一个 on_stream_none_reader 事件：
    /// 错 secret / 缺 secret 被拒，对 secret 才被处理。
    async fn state_with_node_secret() -> AppState {
        let mut state = crate::test_support::app_state().await;
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            9,
            "configured-secret",
        )));
        state
    }

    fn none_reader_event(stream: &str) -> serde_json::Value {
        serde_json::json!({
            "hook_name": "on_stream_none_reader",
            "schema": "rtp", "app": "rtp", "stream": stream,
            "vhost": "__defaultVhost__", "mediaServerId": "primary",
            "secret": {"present": false}
        })
    }

    #[tokio::test]
    async fn a_none_reader_event_with_the_wrong_secret_is_refused() {
        let state = state_with_node_secret().await;
        let event = none_reader_event("auth-wrong");
        let response = handle_webhook_inner(&state, event, Some("secret=wrong")).await;
        assert_ne!(
            response.0["code"], 0,
            "a wrong secret was processed: {}",
            response.0
        );
    }

    #[tokio::test]
    async fn a_none_reader_event_without_a_secret_is_refused() {
        let state = state_with_node_secret().await;
        let event = none_reader_event("auth-missing");
        let response = handle_webhook_inner(&state, event, None).await;
        assert_ne!(
            response.0["code"], 0,
            "a missing secret was processed: {}",
            response.0
        );
    }

    #[tokio::test]
    async fn a_none_reader_event_with_the_right_secret_is_processed() {
        let state = state_with_node_secret().await;
        let event = none_reader_event("auth-right");
        let response = handle_webhook_inner(&state, event, Some("secret=configured-secret")).await;
        assert_eq!(response.0["code"], 0, "{}", response.0);
    }

    /// 节点没配密钥（expected 为空）：维持向后兼容，放行。
    #[tokio::test]
    async fn events_pass_when_no_node_secret_is_configured() {
        let state = crate::test_support::app_state().await;
        let event = none_reader_event("auth-empty");
        let response = handle_webhook_inner(&state, event, None).await;
        assert_eq!(response.0["code"], 0, "{}", response.0);
    }
}
