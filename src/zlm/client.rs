use std::sync::Arc;

use anyhow::{anyhow, Result};
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;

use super::types::*;
use crate::config::ZlmServerConfig;

/// A completed ZLM response explicitly rejected an RTP close request.
/// Transport failures are deliberately distinct: the request might have
/// reached ZLM even if its response was lost.
#[derive(Debug, thiserror::Error)]
#[error("ZLM error: {message}")]
pub(crate) struct CloseRtpRejected {
    message: String,
}

fn request_error_kind(error: &reqwest::Error) -> &'static str {
    if error.is_connect() {
        "connect error"
    } else if error.is_timeout() {
        "timeout"
    } else {
        "request error"
    }
}

#[derive(Clone)]
pub struct ZlmClient {
    base_url: String,
    pub secret: String,
    pub ip: String,
    pub http_port: u16,
    http: Client,
    /// 这个节点上每个收流端口最近一次被平台打开的时刻。
    ///
    /// 给 `on_rtp_server_timeout` 判断回调新旧用：ZLM 在端口打开
    /// `rtp_proxy.timeoutSec` 秒之后才发超时，比这更早到的只可能属于之前
    /// 用同一个端口的会话。端口被复用时条目被覆盖成最新的时刻。
    rtp_ports_opened_at: dashmap::DashMap<u16, std::time::Instant>,
    /// 这个节点上没关掉的收流服务，后台重试用（见 `zlm::cleanup_queue`）。
    cleanup_queue: Arc<super::cleanup_queue::CleanupQueue>,
}

/// ZLM `/index/api/openRtpServer` 的真实响应：成功时 `port` / `cookie` 在
/// 从 `isRecording` / `isMediaExist` 的响应里取布尔结论。
///
/// ZLMediaKit 的"简单 API"用 `throw ApiRet("exist", …)` 返回**扁平**结构：
/// `{"code":0,"exist":true}` —— 字段在顶层，不在 `data` 里。此前这两个方法
/// 都用 `ApiResponse<Resp>`（要求 `data.exist`）解析，于是**在真实 ZLM 上
/// 恒为 false**，只有在返回 `data:{exist:...}` 的 mock 上才碰巧正确：
///
/// * `is_media_exist` 恒 false ⇒ "先起流再取地址"等判断全部走错分支；
/// * `is_recording` 恒 false ⇒ 云录像是否在录的判定失真。
///
/// 这里兼容三种已知形态（顶层 `exist` / `data.exist` / 旧 mock 的 `status`）。
/// 解析 `getRtpInfo` 的响应，兼容扁平与嵌套两种形态。
fn parse_rtp_info(stream_id: &str, raw: &serde_json::Value) -> Option<RtpInfo> {
    let get_str = |k: &str| raw.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let get_u16 = |k: &str| raw.get(k).and_then(|v| v.as_u64()).map(|v| v as u16);
    let get_u32 = |k: &str| raw.get(k).and_then(|v| v.as_u64()).map(|v| v as u32);

    // 扁平形态（真实 ZLM master）
    if let Some(exist) = raw.get("exist").and_then(|v| v.as_bool()) {
        if !exist {
            return None;
        }
        return Some(RtpInfo {
            stream_id: get_str("identifier").unwrap_or_else(|| stream_id.to_string()),
            ssrc: get_str("ssrc")
                .or_else(|| raw.get("ssrc").map(|v| v.to_string()))
                .unwrap_or_default(),
            peer_ip: get_str("peer_ip").unwrap_or_default(),
            peer_port: get_u16("peer_port").unwrap_or(0),
            local_port: get_u16("local_port").unwrap_or(0),
            alive_second: get_u32("alive_second").unwrap_or(0),
            rtt: get_u32("rtt").unwrap_or(0),
        });
    }

    // 嵌套形态（部分版本/旧 mock）：{"code":0,"data":{...}}
    let data = raw.get("data").filter(|d| !d.is_null())?;
    serde_json::from_value::<RtpInfo>(data.clone()).ok()
}

fn exist_flag(resp: &serde_json::Value) -> bool {
    let at = |v: &serde_json::Value, key: &str| v.get(key).and_then(|x| x.as_bool());
    if let Some(b) = at(resp, "exist").or_else(|| at(resp, "status")) {
        return b;
    }
    if let Some(data) = resp.get("data") {
        if let Some(b) = at(data, "exist").or_else(|| at(data, "status")) {
            return b;
        }
    }
    false
}

/// 顶层而非 `data` 字段里（ZLM 简单 API 的惯例，区别于 listRtpServer
/// 那种 `data: [...]` 形式）。用扁平结构接收，避免 `data: Some(RtpServerInfo)`
/// 因 `RtpServerInfo.stream_id` 必填而整个反序列化失败、导致调用方
/// 看到 "No RTP server info returned"。
#[derive(Deserialize)]
struct OpenRtpServerResp {
    code: i32,
    #[serde(default)]
    msg: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    // ZLM 响应字段：仅用于反序列化，代码不读取（保留以完整映射 API）
    #[serde(default)]
    #[allow(dead_code)]
    cookie: Option<String>,
}

/// 组装 `openRtpServer` 的查询参数。
///
/// `port` **必须**出现：ZLM（master，2026-09-12 实测）在缺省 `port` 时直接回
/// `-300 Required parameter missed: "port", "stream_id"` —— 即使 `stream_id`
/// 已传也一样。于是所有 `port: None` 的调用（`/api/push/start`、对讲收流、
/// 部分 INVITE）在真实 ZLM 上**全部失败**，而 `port: Some(0)` 的调用正常，
/// 所以问题一直藏在"有些调用能跑通"里。
///
/// `port=0` 的语义正是"由 ZLM 从 `rtp_proxy.port_range` 自动分配"，
/// 与 `None` 想表达的一致，因此统一补 0。
fn open_rtp_server_params(secret: &str, req: &OpenRtpServerRequest) -> Vec<(&'static str, String)> {
    let mut params = vec![
        ("secret", secret.to_string()),
        ("stream_id", req.stream_id.clone()),
        ("port", req.port.unwrap_or(0).to_string()),
    ];
    if let Some(use_tcp) = req.use_tcp {
        params.push(("tcp", if use_tcp { "1" } else { "0" }.to_string()));
    }
    if let Some(rtp_type) = req.rtp_type {
        // openRtpServer 的参数名是 tcp_mode（0=UDP、1=TCP 监听、
        // 2=TCP 主动连接）；rtp_type 属于其它 ZLM 接口，发给这里会被忽略。
        params.push(("tcp_mode", rtp_type.to_string()));
    }
    if let Some(recv_port) = req.recv_port {
        params.push(("recv_port", recv_port.to_string()));
    }
    params
}

/// 从 `getMediaList` 的响应里判断该流是否有某个 schema 的源。
///
/// `Ok(false)` = 确实没有这个 schema 的源；`Err` = **响应结构不符合预期**
/// —— 那不是「没有」，而是「查不到」，两者必须区分（见 [`ZlmClient::has_schema`]）。
fn media_list_has_schema(
    resp: &serde_json::Value,
    app: &str,
    stream: &str,
    schema: &str,
) -> Result<bool, String> {
    let arr = resp.get("data").and_then(|d| d.as_array()).ok_or_else(|| {
        format!(
            "ZLM getMediaList 响应里没有 data 数组（app={app} stream={stream} schema={schema}）"
        )
    })?;
    Ok(arr.iter().any(|m| {
        m.get("app").and_then(|v| v.as_str()) == Some(app)
            && m.get("stream").and_then(|v| v.as_str()) == Some(stream)
            && m.get("schema").and_then(|v| v.as_str()) == Some(schema)
    }))
}

impl ZlmClient {
    pub fn new(ip: &str, port: u16, secret: &str) -> Self {
        Self {
            base_url: format!("http://{}:{}", ip, port),
            secret: secret.to_string(),
            ip: ip.to_string(),
            http_port: port,
            rtp_ports_opened_at: dashmap::DashMap::new(),
            cleanup_queue: Arc::new(super::cleanup_queue::CleanupQueue::default()),
            // ZLM 始终是本机/同网段媒体节点（127.0.0.1 或 LAN IP），永远不应该
            // 走系统 HTTP 代理——本机开发环境的 `http_proxy=192.168.3.88:7892`
            // 会把 127.0.0.1:8080 的调用拦下来并返回 502 Bad Gateway，表现为
            // "play/start 报 'Media Server error: HTTP error: 502 Bad Gateway'"。
            // reqwest 默认会读 env 里的 *_PROXY，因此显式 `.no_proxy()` 关掉。
            http: Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .no_proxy()
                .build()
                .unwrap_or_else(|_| Client::new()),
        }
    }

    pub fn from_config(config: &ZlmServerConfig) -> Self {
        Self::new(&config.ip, config.http_port, &config.secret)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 这个节点上没关掉的收流服务。
    pub fn cleanup_queue(&self) -> &Arc<super::cleanup_queue::CleanupQueue> {
        &self.cleanup_queue
    }

    /// 现在关掉一条收流服务；没关掉就记进这个节点的重试队列，由后台再试。
    ///
    /// `known_port` 是这个进程为这条流打开的端口，重试时用来确认要关的还是原来那个监听。
    pub async fn close_rtp_server_eventually(
        &self,
        stream_id: &str,
        known_port: Option<u16>,
        reason: &'static str,
    ) -> Result<()> {
        let result = self.close_rtp_server(stream_id).await;
        if result.is_err() {
            self.cleanup_queue
                .enqueue(stream_id, known_port, reason, tokio::time::Instant::now());
        }
        result
    }

    async fn request<R: for<'de> serde::Deserialize<'de>>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<R> {
        let url = format!("{}{}", self.base_url, path);
        let mut req = self.http.get(&url);
        for (k, v) in params {
            req = req.query(&[(k, v)]);
        }
        // reqwest 的错误文本包含完整 URL；这里的查询参数有 ZLM secret。
        // 对外及日志只保留接口路径和错误类别。
        let resp = req.send().await.map_err(|error| {
            anyhow!("ZLM request {path} failed: {}", request_error_kind(&error))
        })?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP error: {}", resp.status()));
        }
        let body: R = resp
            .json()
            .await
            .map_err(|_| anyhow!("ZLM request {path} failed: invalid JSON response"))?;
        Ok(body)
    }

    pub async fn get_media_list(
        &self,
        schema: Option<&str>,
        app: Option<&str>,
        stream: Option<&str>,
    ) -> Result<Vec<MediaInfo>> {
        let mut params = vec![("secret", self.secret.clone())];
        if let Some(s) = schema {
            params.push(("schema", s.to_string()));
        }
        if let Some(a) = app {
            params.push(("app", a.to_string()));
        }
        if let Some(s) = stream {
            params.push(("stream", s.to_string()));
        }

        let resp: ApiResponse<Vec<MediaInfo>> =
            self.request("/index/api/getMediaList", &params).await?;
        if resp.code != 0 {
            return Err(anyhow!("getMediaList failed: code={}", resp.code));
        }
        Ok(resp.data.unwrap_or_default())
    }

    /// 获取当前活跃的流数量（用于负载均衡）
    pub async fn get_active_stream_count(&self) -> Result<usize> {
        let list = self.get_media_list(None, None, None).await?;
        Ok(count_distinct_media_streams(&list))
    }

    pub async fn get_media_info(
        &self,
        schema: &str,
        vhost: &str,
        app: &str,
        stream: &str,
    ) -> Result<Option<MediaInfo>> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("schema", schema.to_string()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
        ];

        let mut resp: serde_json::Value = self.request("/index/api/getMediaInfo", &params).await?;
        let code = resp
            .get("code")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("getMediaInfo returned no valid code"))?;
        if code != 0 {
            return Err(anyhow!("getMediaInfo failed: code={}", code));
        }
        if let Some(data) = resp.get("data").filter(|v| !v.is_null()) {
            if data.get("readerCount").and_then(|v| v.as_u64()).is_none()
                || data
                    .get("totalReaderCount")
                    .and_then(|v| v.as_u64())
                    .is_none()
            {
                return Err(anyhow!("getMediaInfo returned no reader counts"));
            }
            let info: MediaInfo = serde_json::from_value(data.clone())?;
            return Ok((info.schema == schema
                && info.app == app
                && info.stream == stream
                && info.vhost == vhost)
                .then_some(info));
        }
        let identity = [
            ("schema", schema),
            ("vhost", vhost),
            ("app", app),
            ("stream", stream),
        ];
        match resp.get("online").and_then(|v| v.as_bool()) {
            Some(false) => return Ok(None),
            Some(true) => {}
            None if identity.iter().all(|(key, expected)| {
                resp.get(*key).and_then(|v| v.as_str()) == Some(*expected)
            }) => {}
            None => {
                return Err(anyhow!(
                    "getMediaInfo returned no verifiable stream identity"
                ))
            }
        }
        if resp.get("readerCount").and_then(|v| v.as_u64()).is_none()
            || resp
                .get("totalReaderCount")
                .and_then(|v| v.as_u64())
                .is_none()
        {
            return Err(anyhow!("getMediaInfo returned no reader counts"));
        }
        let object = resp
            .as_object_mut()
            .ok_or_else(|| anyhow!("invalid getMediaInfo response"))?;
        for (key, value) in identity {
            if object
                .get(key)
                .is_some_and(|existing| existing.as_str() != Some(value))
            {
                return Err(anyhow!("getMediaInfo returned mismatched stream identity"));
            }
            object.insert(key.to_owned(), value.into());
        }
        Ok(Some(serde_json::from_value(resp)?))
    }

    /// 该流当前是否真的有某个 schema 的源（rtsp/rtmp/hls/ts/fmp4…）。
    ///
    /// 用 `getMediaList` 精确查询 app+stream：ZLM 并非对每一路流都生成所有协议
    /// （本仓库实测的镜像上，GB28181 的 RTP/PS 流**没有 hls 源**，而 RTMP 推流有）。
    /// 调用方据此决定要不要把某个播放地址放进响应，避免"给了地址但 404"。
    pub async fn has_schema(&self, app: &str, stream: &str, schema: &str) -> Result<bool, String> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
        ];
        match self
            .request::<serde_json::Value>("/index/api/getMediaList", &params)
            .await
        {
            Ok(resp) => media_list_has_schema(&resp, app, stream, schema),
            Err(e) => Err(format!(
                "查询 ZLM 流 schema 失败（app={app} stream={stream} schema={schema}）: {e}"
            )),
        }
    }

    /// 「该流有没有这个 schema 的源」；**查不到**时按「没有」处理，但留下告警。
    ///
    /// 调用方需要区分两件事：
    /// - `Ok(false)` —— **确实**没有这个 schema 的源（ZLM 答了，只是没有）；
    /// - `Err(_)` —— **查不到**（ZLM 不可达 / secret 不对 / 响应结构异常）。
    ///
    /// 此前两者都塌成 `false`（`Err(_) => false`），于是 ZLM 不可达时
    /// （节点重启、网络抖动、secret 轮换导致 401）播放地址里的 `hlsUrl` 被
    /// **静默摘掉**，前端降级到 flv/playUrl；而整条链路上**没有一行错误日志**
    /// —— 现场无法区分「设备没推 hls」与「ZLM 挂了」。
    pub async fn has_schema_lossy(&self, app: &str, stream: &str, schema: &str) -> bool {
        match self.has_schema(app, stream, schema).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    "{} —— 该流按「无 {schema} 源」处理（播放地址里不会给出 hls）",
                    e
                );
                false
            }
        }
    }

    /// 流是否在线（指定 schema）。
    ///
    /// **真实 ZLM（本仓库 docker 镜像，git fdaec26）没有 `/index/api/isMediaExist`**
    /// —— `getApiList` 里没有它，直接请求返回 404 的 HTML 页面。等价接口是
    /// `/index/api/isMediaOnline`，返回**顶层** `{"code":0,"online":true}`。
    ///
    /// 影响面（实测）：任何依赖它的判断都恒为 false —— 例如启动期"拉流代理
    /// `pulling` 状态对账"会把**正在拉流**的代理也复位成未拉流；
    /// 播放前"流已存在就复用"的分支同样永远走不进去。
    ///
    /// 注：ZLM 要求 `schema` / `vhost` / `app` / `stream` **四个参数都传**，
    /// 少一个会直接 `-300 Required parameter missed`。
    /// 该 `app/stream` 在 ZLM 上是否存在 —— **不关心 schema**。
    ///
    /// 为什么需要它：`isMediaOnline` 要求指定 schema，而 **RTP 收流产生的流
    /// 并没有 `rtp` 这个 schema**（实测它的 schema 是 ts/rtsp/rtmp/fmp4/hls 等）。
    /// 用 `schema="rtp"` 去判断"设备流是否已存在"因此恒为 false，于是
    /// `openRtpServer` 会回 `-300 This stream already exists`（媒体确实还在），
    /// 表现为"上级平台第二次点播必失败"。
    /// 这里改用 `getMediaList(app, stream)`：只要有任何一条返回就算在线。
    pub async fn is_stream_online(&self, app: &str, stream: &str) -> Result<bool> {
        let list = self.get_media_list(None, Some(app), Some(stream)).await?;
        Ok(list.iter().any(|m| m.stream == stream))
    }

    pub async fn is_media_exist(
        &self,
        schema: &str,
        vhost: &str,
        app: &str,
        stream: &str,
    ) -> Result<bool> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("schema", schema.to_string()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
        ];

        let resp: serde_json::Value = self.request("/index/api/isMediaOnline", &params).await?;
        Ok(resp
            .get("online")
            .and_then(|v| v.as_bool())
            .unwrap_or(false))
    }

    pub async fn add_stream_proxy(&self, req: &AddStreamProxyRequest) -> Result<String> {
        let mut params = vec![
            ("secret", self.secret.clone()),
            ("vhost", req.vhost.clone()),
            ("app", req.app.clone()),
            ("stream", req.stream.clone()),
            ("url", req.url.clone()),
        ];
        if let Some(rtp) = req.rtp_type {
            params.push(("rtp_type", rtp.to_string()));
        }
        if let Some(t) = req.timeout_sec {
            params.push(("timeout_sec", t.to_string()));
        }
        if let Some(v) = req.enable_hls {
            params.push(("enable_hls", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_mp4 {
            params.push(("enable_mp4", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_rtsp {
            params.push(("enable_rtsp", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_rtmp {
            params.push(("enable_rtmp", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_fmp4 {
            params.push(("enable_fmp4", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_ts {
            params.push(("enable_ts", if v { "1" } else { "0" }.to_string()));
        }
        // 参数名必须是 `enable_audio`（ZLM 对未知参数静默忽略 → 之前勾了"开启音频"也没用）
        if let Some(v) = req.enable_audio {
            params.push(("enable_audio", if v { "1" } else { "0" }.to_string()));
        }

        #[derive(Deserialize)]
        struct Resp {
            key: String,
        }
        let resp: ApiResponse<Resp> = self.request("/index/api/addStreamProxy", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!(
                "ZLM error: {} - {}",
                resp.code,
                resp.msg.unwrap_or_default()
            ));
        }
        Ok(resp.data.map(|r| r.key).unwrap_or_default())
    }

    pub async fn add_stream_proxy_async(&self, req: &AddStreamProxyRequest) -> Result<String> {
        self.add_stream_proxy(req).await
    }

    pub async fn close_streams(
        &self,
        schema: Option<&str>,
        app: Option<&str>,
        stream: Option<&str>,
        force: bool,
    ) -> Result<CloseStreamsResponse> {
        let mut params = vec![
            ("secret", self.secret.clone()),
            ("force", if force { "1" } else { "0" }.to_string()),
        ];
        if let Some(s) = schema {
            params.push(("schema", s.to_string()));
        }
        if let Some(a) = app {
            params.push(("app", a.to_string()));
        }
        if let Some(s) = stream {
            params.push(("stream", s.to_string()));
        }

        let resp: ApiResponse<CloseStreamsResponse> =
            self.request("/index/api/close_streams", &params).await?;
        if resp.code != 0 {
            return Err(anyhow!("ZLM close_streams failed (code {})", resp.code));
        }
        Ok(resp.data.unwrap_or(CloseStreamsResponse {
            count_hit: 0,
            count_closed: 0,
        }))
    }

    pub async fn close_stream(
        &self,
        vhost: &str,
        app: &str,
        stream: &str,
        force: bool,
    ) -> Result<()> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
            ("force", if force { "1" } else { "0" }.to_string()),
        ];

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Resp {
            code: i32,
        }
        let resp: ApiResponse<Resp> = self.request("/index/api/close_stream", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!("ZLM error: {}", resp.msg.unwrap_or_default()));
        }
        Ok(())
    }

    pub async fn kick_session(
        &self,
        vhost: &str,
        app: &str,
        stream: &str,
        schema: &str,
    ) -> Result<u32> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
            ("schema", schema.to_string()),
        ];

        let resp: ApiResponse<KickSessionResponse> =
            self.request("/index/api/kick_session", &params).await?;
        Ok(resp.data.map(|r| r.hit).unwrap_or(0))
    }

    pub async fn kick_all_sessions(&self, vhost: &str, app: &str, stream: &str) -> Result<u32> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
        ];

        #[derive(Deserialize)]
        struct Resp {
            count: u32,
        }
        let resp: ApiResponse<Resp> = self.request("/index/api/kick_sessions", &params).await?;
        Ok(resp.data.map(|r| r.count).unwrap_or(0))
    }

    pub async fn open_rtp_server(&self, req: &OpenRtpServerRequest) -> Result<RtpServerInfo> {
        // 从发出请求算起：真正的打开时刻不会早于它，所以按它算出的「端口已开多久」
        // 只会长不会短，不会把当前会话自己的超时回调误判成旧的。
        let requested_at = std::time::Instant::now();
        let params = open_rtp_server_params(&self.secret, req);

        let resp: OpenRtpServerResp = self.request("/index/api/openRtpServer", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!(
                "ZLM error: {} - {}",
                resp.code,
                resp.msg.unwrap_or_default()
            ));
        }

        let port = resp
            .port
            .ok_or_else(|| anyhow!("No RTP server info returned"))?;

        // ZLM openRtpServer 不回传 stream_id / ssrc 等字段，从入参回填；
        // 调用方（playback / play / broadcast / cascade）已经持有 stream_id，
        // 这样下游继续用 `RtpServerInfo.stream_id` 不会变 None。
        self.note_rtp_port_opened_at(port, requested_at);

        Ok(RtpServerInfo {
            port,
            stream_id: req.stream_id.clone(),
            app: None,
            vhost: None,
            ssrc: None,
            client_ip: None,
            client_port: None,
            server_port: None,
            selectrtp_conn: None,
        })
    }

    /// 记下某个收流端口的打开时刻。每次打开（包括复用同一端口）都会覆盖。
    pub fn note_rtp_port_opened_at(&self, port: u16, at: std::time::Instant) {
        self.rtp_ports_opened_at.insert(port, at);
    }

    /// 某个收流端口最近一次被打开的时刻；这个进程没打开过它就是 `None`。
    pub fn rtp_port_opened_at(&self, port: u16) -> Option<std::time::Instant> {
        self.rtp_ports_opened_at.get(&port).map(|at| *at)
    }

    /// 关闭 ZLM 上的一路 RTP 收流服务。
    ///
    /// **注意**：ZLM 对"这个 stream_id 根本没有收流服务"返回的是
    /// `{"code":0,"hit":0}` —— 只判 `code` 会把"什么都没关"当成成功。
    /// 需要区分时用 [`Self::close_rtp_server_ex`]（返回 `hit`）。
    pub async fn close_rtp_server(&self, stream_id: &str) -> Result<()> {
        let _ = self.close_rtp_server_ex(stream_id).await?;
        Ok(())
    }

    /// 同上，但返回 ZLM 的 `hit`：`true` 表示确实关掉了一路收流服务。
    pub async fn close_rtp_server_ex(&self, stream_id: &str) -> Result<bool> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("stream_id", stream_id.to_string()),
        ];

        // ZLM 把这个字段放在**顶层**（`{"code":0,"hit":1}`），不是 `data` 里 ——
        // 用 `ApiResponse<T>` 解析会永远拿到 None，从而把"关掉了"误判成"没关掉"。
        #[derive(Deserialize)]
        struct Resp {
            code: i32,
            #[serde(default)]
            msg: Option<String>,
            #[serde(default)]
            hit: i32,
        }
        let resp: Resp = self.request("/index/api/closeRtpServer", &params).await?;

        if resp.code != 0 {
            return Err(CloseRtpRejected {
                message: resp.msg.unwrap_or_default(),
            }
            .into());
        }
        Ok(resp.hit > 0)
    }

    /// 让 ZLM 主动连接远端的 RTP 服务器(`设备` 侧 GB28181 INVITE 200 OK
    /// SDP 里的 m= 端口 —— 设备宣告自己将从该端口发送流)。
    /// 解决了"设备按 200 OK SDP 推流而不是按 INVITE m= 推流"的非标准
    /// gbcpp/1.0 mock 行为;本平台的转码/转推链路同样依赖此机制。
    pub async fn connect_rtp_server(
        &self,
        stream_id: &str,
        dst_url: &str, // 仅主机名/IP，例如 "192.168.3.200"；端口单独传
        dst_port: u16, // ZLM 要求 dst_port 单独传(不是合并在 URL 里)
        app: Option<&str>,
    ) -> Result<()> {
        let mut params = vec![
            ("secret", self.secret.clone()),
            ("stream_id", stream_id.to_string()),
            ("dst_url", dst_url.to_string()),
            ("dst_port", dst_port.to_string()),
        ];
        if let Some(a) = app {
            params.push(("app", a.to_string()));
        }

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Resp {
            code: i32,
        }
        let resp: ApiResponse<Resp> = self.request("/index/api/connectRtpServer", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!("ZLM error: {}", resp.msg.unwrap_or_default()));
        }
        Ok(())
    }

    /// 查询某个 RTP 收流会话。
    ///
    /// 真实 ZLM（master）返回的是**扁平**结构，字段名也和 `RtpInfo` 不同：
    ///
    /// ```json
    /// {"code":0,"exist":true,"identifier":"<stream_id>","local_ip":"::",
    ///  "local_port":30052,"peer_ip":"172.18.0.1","peer_port":65288}
    /// ```
    ///
    /// 此前用 `ApiResponse<RtpInfo>`（要求 `data.stream_id`）解析 ——
    /// 真实 ZLM 上**恒定返回 None**，于是"流已存在就复用"这类判断永远走不通，
    /// 第二个观看者会拿到 `-300 This stream already exists` 而失败。
    pub async fn get_rtp_info(&self, stream_id: &str) -> Result<Option<RtpInfo>> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("stream_id", stream_id.to_string()),
        ];
        // Some ZLM versions close the pooled HTTP connection after reporting
        // a duplicate RTP server. This is a read-only query, so one retry is
        // safe; never use this retry for mutating ZLM requests.
        let raw: serde_json::Value = match self.request("/index/api/getRtpInfo", &params).await {
            Ok(raw) => raw,
            Err(_) => self.request("/index/api/getRtpInfo", &params).await?,
        };
        let code = raw
            .get("code")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("getRtpInfo returned no valid code"))?;
        if code != 0 {
            return Err(anyhow!("getRtpInfo failed: code={}", code));
        }
        if raw.get("exist").and_then(|v| v.as_bool()) == Some(false) {
            return Ok(None);
        }
        parse_rtp_info(stream_id, &raw)
            .map(Some)
            .ok_or_else(|| anyhow!("getRtpInfo returned no valid RTP status"))
    }

    pub async fn list_rtp_servers(&self) -> Result<Vec<RtpServerInfo>> {
        let params = vec![("secret", self.secret.clone())];

        let resp: ApiResponse<Vec<RtpServerInfo>> =
            self.request("/index/api/listRtpServer", &params).await?;
        if resp.code != 0 {
            return Err(anyhow!("listRtpServer failed: code={}", resp.code));
        }
        // ZLM master omits `data` when the RTP server list is empty.
        Ok(resp.data.unwrap_or_default())
    }

    pub async fn start_record(
        &self,
        type_: &str,
        vhost: &str,
        app: &str,
        stream: &str,
    ) -> Result<()> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("type", type_.to_string()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
        ];

        let resp: ApiResponse<serde_json::Value> =
            self.request("/index/api/startRecord", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!("ZLM error: {}", resp.msg.unwrap_or_default()));
        }
        Ok(())
    }

    pub async fn stop_record(
        &self,
        type_: &str,
        vhost: &str,
        app: &str,
        stream: &str,
    ) -> Result<()> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("type", type_.to_string()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
        ];

        let resp: ApiResponse<serde_json::Value> =
            self.request("/index/api/stopRecord", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!("ZLM error: {}", resp.msg.unwrap_or_default()));
        }
        Ok(())
    }

    pub async fn is_recording(&self, vhost: &str, app: &str, stream: &str) -> Result<bool> {
        for recording_type in ["0", "1"] {
            if self
                .is_recording_type(vhost, app, stream, recording_type)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn is_mp4_recording(&self, vhost: &str, app: &str, stream: &str) -> Result<bool> {
        self.is_recording_type(vhost, app, stream, "1").await
    }

    async fn is_recording_type(
        &self,
        vhost: &str,
        app: &str,
        stream: &str,
        recording_type: &str,
    ) -> Result<bool> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("type", recording_type.to_string()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
        ];

        let resp: serde_json::Value = self.request("/index/api/isRecording", &params).await?;
        let code = resp
            .get("code")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("isRecording returned no valid code"))?;
        if code != 0 {
            return Err(anyhow!("isRecording failed: code={}", code));
        }
        if !["exist", "status"].iter().any(|key| {
            resp.get(*key).and_then(|v| v.as_bool()).is_some()
                || resp
                    .get("data")
                    .and_then(|v| v.get(*key))
                    .and_then(|v| v.as_bool())
                    .is_some()
        }) {
            return Err(anyhow!("isRecording returned no recording status"));
        }
        Ok(exist_flag(&resp))
    }

    /// 列出某路流在 ZLM 上的 MP4 录像文件。
    ///
    /// 三个此前的**静默失效点**：
    /// 1. 路径大小写写错：真实 API 是 `/index/api/getMP4RecordFile`（MP4 全大写），
    ///    写成 `getMp4RecordFile` 直接 404 → 永远返回空列表；
    /// 2. 少传 `vhost`：ZLM 会回 `-300 Required parameter missed: "vhost", "app", "stream"`；
    /// 3. 响应结构想当然：真实返回是 `{"code":0,"data":{"rootPath":"<录像目录>","paths":[...]}}`
    ///    —— `paths` 在**不传 period** 时是**日期目录**，传了 period 才是文件名。
    ///    原来按 `data.list[{name,path,...}]` 解析，即使前两点修好也拿不到数据。
    ///
    /// `period`（本函数的 `path` 参数）为空时会先取日期目录再逐个展开成文件列表。
    pub async fn get_mp4_record_file(
        &self,
        app: &str,
        stream: &str,
        period: Option<&str>,
        _start_time: Option<&str>,
        _end_time: Option<&str>,
    ) -> Result<Vec<Mp4RecordFile>> {
        match period {
            Some(p) => self.list_mp4_files(app, stream, p).await,
            None => {
                let mut all = Vec::new();
                for day in self.list_mp4_periods(app, stream).await? {
                    all.extend(self.list_mp4_files(app, stream, &day).await?);
                }
                Ok(all)
            }
        }
    }

    /// 某个流的录像日期目录（`YYYY-MM-DD`）。
    pub async fn list_mp4_periods(&self, app: &str, stream: &str) -> Result<Vec<String>> {
        let resp = self.get_mp4_record_paths(app, stream, None).await?;
        Ok(resp.paths)
    }

    /// 某个日期目录下的录像文件。
    pub async fn list_mp4_files(
        &self,
        app: &str,
        stream: &str,
        period: &str,
    ) -> Result<Vec<Mp4RecordFile>> {
        let resp = self.get_mp4_record_paths(app, stream, Some(period)).await?;
        let root = resp.root_path.clone();
        Ok(resp
            .paths
            .into_iter()
            .map(|name| {
                // 文件名形如 `2026-09-12-22-09-45-0.mp4`，可反推录制起始时间
                let create_time = parse_mp4_file_name_time(&name).unwrap_or_default();
                Mp4RecordFile {
                    name: name.clone(),
                    size: 0,
                    create_time,
                    path: format!("{root}{name}"),
                    file_path: Some(root.clone()),
                    duration: None,
                }
            })
            .collect())
    }

    async fn get_mp4_record_paths(
        &self,
        app: &str,
        stream: &str,
        period: Option<&str>,
    ) -> Result<Mp4RecordPaths> {
        let mut params = vec![
            ("secret", self.secret.clone()),
            ("vhost", "__defaultVhost__".to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
        ];
        if let Some(p) = period {
            params.push(("period", p.to_string()));
        }
        let resp: ApiResponse<Mp4RecordPaths> =
            self.request("/index/api/getMP4RecordFile", &params).await?;
        resp.data.ok_or_else(|| {
            anyhow!(
                "getMP4RecordFile 无数据: code={} msg={}",
                resp.code,
                resp.msg.unwrap_or_default()
            )
        })
    }

    /// 删除一个录像文件。
    ///
    /// 真实 ZLM（master）**没有** `/index/api/deleteRecord`（实测 404），
    /// 正确的是 `/index/api/deleteRecordDirectory`，参数
    /// `vhost/app/stream/period(=日期目录)/file_name`。
    /// 传 `file_name` 时只删该文件；不传则删掉整个日期目录。
    pub async fn delete_record_file(
        &self,
        app: &str,
        stream: &str,
        period: &str,
        file_name: &str,
    ) -> Result<()> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("vhost", "__defaultVhost__".to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
            ("period", period.to_string()),
            ("file_name", file_name.to_string()),
        ];
        #[derive(Deserialize)]
        struct Resp {
            code: i32,
            #[serde(default)]
            msg: Option<String>,
        }
        let resp: Resp = self
            .request("/index/api/deleteRecordDirectory", &params)
            .await?;
        if resp.code != 0 {
            return Err(anyhow!("ZLM error: {}", resp.msg.unwrap_or_default()));
        }
        Ok(())
    }

    /// ZLM `/index/api/getSnap` —— 从一路流里抓一张 JPEG，**直接返回图片字节**。
    ///
    /// 这个接口踩过两个坑，导致前端缩略图长期恒为占位图标：
    ///
    /// 1. **`expire_sec` 是必填**。这个 ZLM build 的 `getSnap` 三个参数
    ///    `url` / `timeout_sec` / `expire_sec` 都没有默认值，缺一个就回
    ///    `Required parameter missed: "url", "timeout_sec", "expire_sec"`。
    /// 2. **返回值不是 JSON，而是 `Content-Type: image/jpeg` 的裸字节**
    ///    （无论传不传 `save_path`）。此前按 `ApiResponse<SnapResponse>` 解析
    ///    JSON 取 `data.path`，在真实 ZLM 上必然反序列化失败 → 抓图永远报错
    ///    → `snapUrl` 恒为 null。
    ///
    /// `expire_sec` 是快照缓存有效期（秒）：同一路流在该窗口内重复抓图
    /// 直接复用已解码的那一帧，列表页批量抓缩略图时能显著降低设备侧压力。
    pub async fn get_snap(&self, url: &str, timeout_sec: Option<f64>) -> Result<Vec<u8>> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("url", url.to_string()),
            ("timeout_sec", timeout_sec.unwrap_or(10.0).to_string()),
            ("expire_sec", "5".to_string()),
        ];

        let req_url = format!("{}{}", self.base_url, "/index/api/getSnap");
        let mut req = self.http.get(&req_url);
        for (k, v) in &params {
            req = req.query(&[(k, v)]);
        }
        let resp = req
            .send()
            .await
            .map_err(|error| anyhow!("ZLM getSnap failed: {}", request_error_kind(&error)))?;
        if !resp.status().is_success() {
            return Err(anyhow!("ZLM getSnap HTTP error: {}", resp.status()));
        }

        // 成功：image/jpeg 裸字节。失败：application/json 的 {"code":-1,"msg":"..."}
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = resp
            .bytes()
            .await
            .map_err(|error| anyhow!("ZLM getSnap body failed: {}", request_error_kind(&error)))?;

        if content_type.contains("json") {
            // 把 ZLM 的错误信息原样带出来，便于定位（"stream not found" 等）
            let msg = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|v| v.get("msg").and_then(|m| m.as_str()).map(str::to_string))
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned());
            return Err(anyhow!("ZLM getSnap 失败: {}", msg));
        }
        if bytes.is_empty() {
            return Err(anyhow!("ZLM getSnap 返回空图片"));
        }
        Ok(bytes.to_vec())
    }

    pub async fn add_ffmpeg_source(&self, req: &AddFFmpegSourceRequest) -> Result<String> {
        let mut params = vec![
            ("secret", self.secret.clone()),
            ("src_url", req.src_url.clone()),
            ("dst_url", req.dst_url.clone()),
        ];

        if let Some(t) = req.timeout_ms {
            params.push(("timeout_ms", t.to_string()));
        }
        if let Some(k) = &req.ffmpeg_cmd_key {
            params.push(("ffmpeg_cmd_key", k.clone()));
        }
        if let Some(v) = req.enable_hls {
            params.push(("enable_hls", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_mp4 {
            params.push(("enable_mp4", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_rtsp {
            params.push(("enable_rtsp", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_rtmp {
            params.push(("enable_rtmp", if v { "1" } else { "0" }.to_string()));
        }
        if let Some(v) = req.enable_fmp4 {
            params.push(("enable_fmp4", if v { "1" } else { "0" }.to_string()));
        }

        #[derive(Deserialize)]
        struct Resp {
            key: String,
        }
        let resp: ApiResponse<Resp> = self.request("/index/api/addFfmpegSource", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!("ZLM error: {}", resp.msg.unwrap_or_default()));
        }
        Ok(resp.data.map(|r| r.key).unwrap_or_default())
    }

    /// 删除一个 ffmpeg 拉流/转码源（ZLM `/index/api/delFFmpegSource`）。
    ///
    /// 本平台的 `POST /api/play/convertStop/{key}` 走的就是它：转码/转推的流停止时
    /// 必须把 ffmpeg 源删掉，否则 ZLM 会一直重试拉流。
    pub async fn del_ffmpeg_source(&self, key: &str) -> Result<()> {
        let params = vec![("secret", self.secret.clone()), ("key", key.to_string())];
        let resp: ApiResponse<serde_json::Value> =
            self.request("/index/api/delFFmpegSource", &params).await?;
        if resp.code != 0 {
            return Err(anyhow!(
                "ZLM error: {} - {}",
                resp.code,
                resp.msg.unwrap_or_default()
            ));
        }
        Ok(())
    }

    /// 下发并**回读验证**：ZLM 各版本键名不同（例如 master 用
    /// `rtp_proxy.port_range`，旧版用 `rtp.port_range`），不存在的键
    /// `setServerConfig` 会返回 `code:0` 但什么也不做 —— 静默无效最难排查。
    ///
    /// 返回 `Ok(true)` 表示回读值已生效；`Ok(false)` 表示 ZLM 未接受该键
    /// （调用方应告警，而不是当成成功）。
    pub async fn set_server_config_verified(
        &self,
        secret: &str,
        key: &str,
        value: &str,
    ) -> Result<bool> {
        self.set_server_config(secret, key, value).await?;
        let cfg = self.get_server_config().await?;
        Ok(cfg
            .get(key)
            .map(|v| v.trim() == value.trim())
            .unwrap_or(false))
    }

    pub async fn get_server_config(&self) -> Result<HashMap<String, String>> {
        let params = vec![("secret", self.secret.clone())];

        #[derive(Deserialize)]
        struct Resp {
            // ZLM 响应字段：仅用于反序列化（保留以完整映射 API）
            #[serde(rename = "api.apiDebug")]
            #[allow(dead_code)]
            api_debug: Option<String>,
            #[serde(flatten)]
            rest: HashMap<String, String>,
        }

        let resp: ApiResponse<Vec<Resp>> =
            self.request("/index/api/getServerConfig", &params).await?;
        let mut result = HashMap::new();
        if let Some(data) = resp.data {
            for item in data {
                result.extend(item.rest);
            }
        }
        Ok(result)
    }

    /// Set a single ZLM server config key-value pair
    /// 并发下发一批 `setServerConfig`，并给整批一个总预算。
    ///
    /// 为什么需要它：ZLM 可达时单次调用是毫秒级，串行循环看不出问题；
    /// 但 ZLM 不可达（或前面挂了反向代理返回 502）时，每次调用都要等满
    /// 客户端超时。实测 `POST /api/server/media_server/save` 在 ZLM 不健康时
    /// **串行**下发 11 个 hook 配置要 33 秒（最坏 30s × 11 = 5 分钟以上），
    /// 而 ZLM 的 `on_server_started` 回调里还有 13 + 2 + N 项配置要下发。
    ///
    /// 行为：并发下发；超出预算后取消剩余任务，并在返回的错误列表里
    /// 明确写出「超时 + 还有多少项未完成」，而不是无限等下去或假装成功。
    ///
    /// 返回：失败/超时项的说明文本（空表示全部成功）。
    pub async fn set_server_configs_batch(
        &self,
        secret: &str,
        items: Vec<(String, String)>,
        budget: std::time::Duration,
    ) -> Vec<String> {
        let mut set = tokio::task::JoinSet::new();
        for (key, value) in items {
            let client = self.clone();
            let secret = secret.to_string();
            set.spawn(async move {
                let r = client.set_server_config(&secret, &key, &value).await;
                (key, r)
            });
        }

        let mut errors = Vec::new();
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            match tokio::time::timeout_at(deadline, set.join_next()).await {
                Err(_) => {
                    let pending = set.len();
                    set.abort_all();
                    errors.push(format!(
                        "下发 ZLM 配置超时（{:?}），仍有 {} 项未完成",
                        budget, pending
                    ));
                    break;
                }
                Ok(None) => break,
                Ok(Some(Ok((key, Err(_))))) => {
                    errors.push(format!("{}: ZLM 配置下发失败", key));
                }
                Ok(Some(Ok((_key, Ok(()))))) => {}
                Ok(Some(Err(join_err))) => {
                    errors.push(format!("ZLM 配置任务异常: {}", join_err));
                }
            }
        }
        errors
    }

    /// 下发一项 ZLM 配置。
    ///
    /// ZLMediaKit 的 `/index/api/setServerConfig` 只认**查询参数/表单**形式的
    /// `键=值`（它内部读的是 URL args），**不认** `{"key":..,"value":..}` 这种
    /// JSON body。此前这里发的就是 `{secret, key, value}` JSON：ZLM 忽略 body、
    /// 因为 secret 合法而返回 `code:0`，于是**所有 autoConfig 都静默无效** ——
    /// hook 地址（收不到任何事件）、`rtp.port_range`、`protocol.*`、
    /// `general.mediaServerId` 全都下发不进去。
    pub async fn set_server_config(&self, secret: &str, key: &str, value: &str) -> Result<()> {
        #[derive(Deserialize)]
        struct Resp {
            code: i32,
            #[serde(default)]
            msg: Option<String>,
        }
        let params = vec![("secret", secret.to_string()), (key, value.to_string())];
        let resp: Resp = self.request("/index/api/setServerConfig", &params).await?;
        if resp.code == 0 {
            Ok(())
        } else {
            Err(anyhow!(
                "setServerConfig {key}={value} failed: code={} msg={}",
                resp.code,
                resp.msg.unwrap_or_default()
            ))
        }
    }

    pub async fn get_server_stats(&self) -> Result<HashMap<String, serde_json::Value>> {
        let params = vec![("secret", self.secret.clone())];
        let resp: ApiResponse<HashMap<String, serde_json::Value>> =
            self.request("/index/api/getServerStats", &params).await?;
        Ok(resp.data.unwrap_or_default())
    }

    pub async fn get_net_work_api(&self) -> Result<HashMap<String, serde_json::Value>> {
        let params = vec![("secret", self.secret.clone())];
        let resp: ApiResponse<HashMap<String, serde_json::Value>> =
            self.request("/index/api/getNetWorkApi", &params).await?;
        Ok(resp.data.unwrap_or_default())
    }

    pub async fn get_media_video_info(&self, url: &str) -> Result<serde_json::Value> {
        let params = vec![("secret", self.secret.clone()), ("url", url.to_string())];
        let resp: ApiResponse<serde_json::Value> =
            self.request("/index/api/getMediaInfo", &params).await?;
        resp.data.ok_or_else(|| anyhow!("No media info"))
    }

    pub async fn restart_server(&self) -> Result<()> {
        let params = vec![("secret", self.secret.clone())];

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Resp {
            code: i32,
        }
        let resp: ApiResponse<Resp> = self.request("/index/api/restartServer", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!("ZLM error: {}", resp.msg.unwrap_or_default()));
        }
        Ok(())
    }

    pub async fn send_rtp_info(
        &self,
        stream_id: &str,
        ssrc: &str,
        client_ip: &str,
        client_port: u16,
    ) -> Result<()> {
        let params = vec![
            ("secret", self.secret.clone()),
            ("stream_id", stream_id.to_string()),
            ("ssrc", ssrc.to_string()),
            ("client_ip", client_ip.to_string()),
            ("client_port", client_port.to_string()),
        ];

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Resp {
            code: i32,
        }
        let resp: ApiResponse<Resp> = self.request("/index/api/sendRtpInfo", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!("ZLM error: {}", resp.msg.unwrap_or_default()));
        }
        Ok(())
    }

    /// B3: 启动 ZLM 将本地 RTP 流推送到上级平台 (startSendRtp)
    ///
    /// 由 SipServer 在收到设备 INVITE 200 OK 后调用，把本级已接收的设备 RTP
    /// 通过 ZLM 转发到上级平台指定的 IP:port。
    pub async fn start_send_rtp(
        &self,
        vhost: &str,
        app: &str,
        stream: &str,
        ssrc: &str,
        dst_url: &str,
        dst_port: u16,
        is_udp: bool,
        src_port: Option<u16>,
        use_ps: bool,
    ) -> Result<()> {
        let mut params = vec![
            ("secret", self.secret.clone()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
            ("stream", stream.to_string()),
            ("ssrc", ssrc.to_string()),
            ("dst_url", dst_url.to_string()),
            ("dst_port", dst_port.to_string()),
            ("is_udp", (if is_udp { 1 } else { 0 }).to_string()),
            ("use_ps", (if use_ps { 1 } else { 0 }).to_string()),
        ];
        // `src_port=0` 表示"未指定"（由 ZLM 自行 bind）；显式传 0 会被 ZLM 当成
        // 真的要求绑定 0 号端口。调用方沿用 `Some(0)` 的历史写法，这里统一过滤。
        if let Some(p) = src_port.filter(|p| *p != 0) {
            params.push(("src_port", p.to_string()));
        }

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Resp {
            code: i32,
        }
        let resp: ApiResponse<Resp> = self.request("/index/api/startSendRtp", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!(
                "ZLM startSendRtp error: {}",
                resp.msg.unwrap_or_default()
            ));
        }
        Ok(())
    }

    /// B3: 停止 ZLM 向某个上级平台的 SendRtp 推送 (stopSendRtp)
    /// 停止一路 SendRtp 推流。
    ///
    /// ZLM 的 `stopSendRtp` 允许用 `stream` **或** `ssrc` 选中会话；
    /// 两者都给最稳妥。此前调用方把 **ssrc** 传进了 `stream` 参数，
    /// ZLM 找不到名为该 ssrc 的流 ⇒ 推流从未真正停止（上游会一直收到 RTP）。
    pub async fn stop_send_rtp(&self, vhost: &str, app: &str, stream: &str) -> Result<()> {
        let _ = self
            .stop_send_rtp_ex(vhost, app, Some(stream), None)
            .await?;
        Ok(())
    }

    /// 同上，但可显式给出 `ssrc`（两者任一即可定位会话）。
    pub async fn stop_send_rtp_ex(
        &self,
        vhost: &str,
        app: &str,
        stream: Option<&str>,
        ssrc: Option<&str>,
    ) -> Result<bool> {
        let mut params = vec![
            ("secret", self.secret.clone()),
            ("vhost", vhost.to_string()),
            ("app", app.to_string()),
        ];
        if let Some(s) = stream.filter(|s| !s.is_empty()) {
            params.push(("stream", s.to_string()));
        }
        if let Some(s) = ssrc.filter(|s| !s.is_empty()) {
            params.push(("ssrc", s.to_string()));
        }
        if stream.map(|s| s.is_empty()).unwrap_or(true) && ssrc.is_none() {
            return Err(anyhow!("stopSendRtp 需要 stream 或 ssrc 之一"));
        }

        // 实测（本仓库用的 ZLM master）`stopSendRtp` 成功时只回
        // `{"code":0}`，**没有** `existed` 字段；找不到流时是
        // `{"code":-500,"msg":"can not find the stream"}`。
        // 因此"是否存在"只能靠 code 判断：code==0 即为真的停掉了一路。
        #[derive(Deserialize)]
        struct Resp {
            code: i32,
            #[serde(default)]
            msg: Option<String>,
        }
        let resp: Resp = self.request("/index/api/stopSendRtp", &params).await?;

        if resp.code != 0 {
            return Err(anyhow!(
                "ZLM stopSendRtp error: {}",
                resp.msg.unwrap_or_default()
            ));
        }
        Ok(true)
    }

    /// ZLM 自带的"下载文件（拉流写盘）"接口族 —— **本仓库使用的 ZLM 版本没有它们**。
    ///
    /// 实测（`getApiList`，2026-09-12）：`/index/api/{createDownload,getDownloadList,
    /// close_download}` 都不存在，直接请求会得到 **404 的 HTML 页面**。
    /// 因此 `/api/playback/download/*` 的"ZLM 本地录像拉流"兜底分支在真实 ZLM 上
    /// **不可能成功**：这里直接返回明确原因（而不是让调用方看到
    /// `HTTP error: 404` 这种无从判断的报错）。GB28181 的录像下载走
    /// **设备侧 INVITE 下载**（`download_sdp` + RTP 收流），那条路径与 ZLM 无关。
    pub async fn create_download(
        &self,
        url: &str,
        file_name: &str,
        save_path: Option<&str>,
    ) -> Result<String> {
        let _ = (url, file_name, save_path);
        Err(anyhow!(
            "当前 ZLM 版本没有 /index/api/createDownload（不在 getApiList 中）；             请使用 GB28181 设备侧录像下载（要求设备在线）"
        ))
    }

    /// 见 [`Self::create_download`]：本 ZLM 版本没有该接口，恒返回空列表
    /// （调用方据此如实报告"进度不可用"，而不是伪造 100%）。
    pub async fn get_download_list(&self) -> Result<Vec<DownloadInfo>> {
        Ok(Vec::new())
    }

    /// 见 [`Self::create_download`]：本 ZLM 版本没有 `close_download` 接口，
    /// 这里如实返回 Ok 但**不假装**停止了一个不存在的下载任务。
    pub async fn stop_download(&self, file_name: &str) -> Result<()> {
        let _ = file_name;
        Ok(())
    }
}

impl std::fmt::Debug for ZlmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZlmClient")
            .field("base_url", &self.base_url)
            .field("secret", &"[hidden]")
            .finish()
    }
}

// ============================================================================
// Phase 4.3: parse_port_range — "start,end" → (u16, u16)
// ============================================================================

/// Parse a port range string in the form `"start,end"` (comma-separated).
///
/// Returns the start and end ports as `(u16, u16)` on success.
/// Returns an error if:
/// - the input does not contain exactly one comma separator (i.e. not 2 parts)
/// - either part fails to parse as a `u16`
///
/// The output format expected by ZLM's `setServerConfig("rtp.port_range", ...)`
/// is `"start-end"` (dash-separated), so callers typically do:
/// `format!("{}-{}", start, end)`.
/// 解析端口范围，**同时接受 ZLM 的 `start-end` 与历史配置的 `start,end`**。
///
/// 此前只认逗号：而 `gb_media_server.rtp_port_range` 里存的是 ZLM 风格的
/// `30000-30100`（与 `getServerConfig` 回读一致），于是下发一律失败。
pub fn parse_port_range(s: &str) -> Result<(u16, u16)> {
    let normalized = s.trim().replace('-', ",");
    let parts: Vec<&str> = normalized.split(',').map(str::trim).collect();
    if parts.len() != 2 {
        return Err(anyhow!(
            "Invalid port range: {} (expected 'start-end' or 'start,end')",
            s
        ));
    }
    let start: u16 = parts[0]
        .parse()
        .map_err(|e| anyhow!("Invalid port range start '{}': {}", parts[0], e))?;
    let end: u16 = parts[1]
        .parse()
        .map_err(|e| anyhow!("Invalid port range end '{}': {}", parts[1], e))?;
    Ok((start, end))
}

/// Set a ZLM RTP port range config key from a raw `"start,end"` string.
///
/// This is a convenience wrapper that calls `parse_port_range`, formats the
/// result as `"start-end"`, and then calls `zlm.set_server_config(secret, key, &value)`.
///
/// Returns `Ok(())` on success; propagates errors from `parse_port_range` or
/// `set_server_config`.
pub async fn set_rtp_port_range(zlm: &ZlmClient, secret: &str, key: &str, raw: &str) -> Result<()> {
    let (start, end) = parse_port_range(raw)?;
    let value = format!("{}-{}", start, end);
    zlm.set_server_config(secret, key, &value).await
}

/// 依次尝试多个候选键名，**回读验证**后返回真正生效的那个键。
///
/// ZLM 各版本端口范围键名不同（`rtp_proxy.port_range` / `rtp.port_range`），
/// 不存在的键会返回 `code:0` 但什么都不做 —— 必须回读才能确认。
pub async fn set_rtp_port_range_verified(
    zlm: &ZlmClient,
    secret: &str,
    candidate_keys: &[&str],
    raw: &str,
) -> Result<String> {
    let (start, end) = parse_port_range(raw)?;
    let value = format!("{}-{}", start, end);
    let mut last_err = anyhow!("没有可用的端口范围配置键");
    for key in candidate_keys {
        match zlm.set_server_config_verified(secret, key, &value).await {
            Ok(true) => return Ok((*key).to_string()),
            Ok(false) => last_err = anyhow!("{key} 下发后回读值不一致（该 ZLM 版本可能不支持）"),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

// ============================================================================
// Phase 4.2: ZLM 媒体节点健康状态扩展
// ============================================================================

/// ZLM 节点健康状态（新增到 ZlmClient）
#[derive(Debug, Clone)]
pub struct ZlmHealthState {
    /// 节点是否在线
    pub online: bool,
    /// 最后心跳时间（秒时间戳）
    pub last_keepalive: i64,
    /// 当前活跃流数量
    pub stream_count: i32,
    /// 当前 RTP Server 数量
    pub rtp_server_count: i32,
    /// 最后查询错误
    pub last_error: Option<String>,
}

impl ZlmClient {
    /// 探测节点是否可达（轻量级 ZLM API 检查）
    pub async fn is_alive(&self) -> bool {
        match self.get_api_version().await {
            Ok(_) => true,
            Err(_) => false,
        }
    }

    /// 获取当前活跃流数量（从 ZLM API 获取）
    pub async fn get_stream_count(&self) -> Result<i32> {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct StreamListResp {
            #[serde(rename = "code")]
            code: i32,
            #[serde(rename = "data")]
            data: Option<Vec<serde_json::Value>>,
        }
        let resp: StreamListResp = self
            .http
            .get(format!("{}/api/stream/list", self.base_url))
            .query(&[("secret", &self.secret)])
            .send()
            .await
            .map_err(|error| anyhow!("ZLM stream list failed: {}", request_error_kind(&error)))?
            .json()
            .await
            .map_err(|_| anyhow!("ZLM stream list failed: invalid JSON response"))?;
        Ok(resp.data.map(|v| v.len() as i32).unwrap_or(0))
    }

    /// 获取 API 版本（用于存活探测）
    pub async fn get_api_version(&self) -> Result<String, reqwest::Error> {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct VersionResp {
            #[serde(rename = "code")]
            code: i32,
            #[serde(rename = "version")]
            version: Option<String>,
        }
        let resp: VersionResp = self
            .http
            .get(format!("{}/api/version", self.base_url))
            .send()
            .await?
            .json()
            .await?;
        Ok(resp.version.unwrap_or_else(|| "unknown".to_string()))
    }

    /// 获取节点健康状态快照
    pub async fn health_snapshot(&self) -> ZlmHealthState {
        ZlmHealthState {
            online: self.is_alive().await,
            last_keepalive: chrono::Utc::now().timestamp(),
            stream_count: self.get_stream_count().await.unwrap_or(-1),
            rtp_server_count: 0, // 可通过 get_rtp_server_list API 获取
            last_error: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rtp_info_retries_a_closed_http_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 4096];
                let n = conn.read(&mut request).await.unwrap();
                assert!(std::str::from_utf8(&request[..n])
                    .unwrap()
                    .starts_with("GET /index/api/getRtpInfo?"));
                if attempt == 1 {
                    let body = r#"{"code":0,"exist":true,"local_port":30000}"#;
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                    conn.write_all(response.as_bytes()).await.unwrap();
                }
            }
        });
        let info = ZlmClient::new("127.0.0.1", port, "secret")
            .get_rtp_info("stream")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.local_port, 30000);
        web.await.unwrap();
    }

    #[tokio::test]
    async fn rtp_info_rejects_business_error_without_exposing_secret() {
        let router = axum::Router::new().route(
            "/index/api/getRtpInfo",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"code":-100,"exist":false,"msg":"private-secret"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let error = ZlmClient::new("127.0.0.1", port, "private-secret")
            .get_rtp_info("stream")
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("private-secret"));
        web.abort();
    }

    #[tokio::test]
    async fn media_info_reads_flat_zlm_response() {
        let router = axum::Router::new().route("/index/api/getMediaInfo", axum::routing::get(|| async {
            axum::Json(serde_json::json!({"code": 0, "schema": "rtsp", "vhost": "__defaultVhost__", "app": "rtp", "stream": "stream", "readerCount": 2, "totalReaderCount": 3}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = ZlmClient::new("127.0.0.1", port, "secret");
        let info = client
            .get_media_info("rtsp", "__defaultVhost__", "rtp", "stream")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((info.reader_count, info.total_reader_count), (2, 3));
        assert_eq!(
            (info.schema.as_str(), info.stream.as_str()),
            ("rtsp", "stream")
        );
        server.abort();
    }

    #[tokio::test]
    async fn recording_check_queries_hls_and_mp4() {
        let types = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = types.clone();
        let router = axum::Router::new().route(
            "/index/api/isRecording",
            axum::routing::get(
                move |axum::extract::Query(query): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let seen = seen.clone();
                    async move {
                        let value = query.get("type").cloned().unwrap_or_default();
                        seen.lock().unwrap().push(value.clone());
                        axum::Json(serde_json::json!({"code": 0, "status": value == "1"}))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = ZlmClient::new("127.0.0.1", port, "secret");
        assert!(client
            .is_recording("__defaultVhost__", "rtp", "stream")
            .await
            .unwrap());
        assert_eq!(*types.lock().unwrap(), vec!["0", "1"]);
        server.abort();
    }

    #[tokio::test]
    async fn idle_checks_reject_zlm_error_responses() {
        let router = axum::Router::new()
            .route(
                "/index/api/getMediaInfo",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": -100, "msg": "private-secret"}))
                }),
            )
            .route(
                "/index/api/isRecording",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code": -100, "msg": "private-secret"}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = ZlmClient::new("127.0.0.1", port, "private-secret");
        let media_error = client
            .get_media_info("rtsp", "__defaultVhost__", "rtp", "stream")
            .await
            .unwrap_err();
        let record_error = client
            .is_recording("__defaultVhost__", "rtp", "stream")
            .await
            .unwrap_err();
        assert!(!media_error.to_string().contains("private-secret"));
        assert!(!record_error.to_string().contains("private-secret"));
        server.abort();
    }

    #[tokio::test]
    async fn list_rtp_servers_rejects_unreliable_results() {
        for (body, success) in [
            (
                serde_json::json!({"code": -100, "msg": "private-zlm-secret"}),
                false,
            ),
            (serde_json::json!({"code": 0}), true),
        ] {
            let router = axum::Router::new().route(
                "/index/api/listRtpServer",
                axum::routing::get(move || {
                    let body = body.clone();
                    async move { axum::Json(body) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let result = ZlmClient::new("127.0.0.1", port, "private-zlm-secret")
                .list_rtp_servers()
                .await;
            if success {
                assert!(result.unwrap().is_empty());
            } else {
                assert!(!result
                    .unwrap_err()
                    .to_string()
                    .contains("private-zlm-secret"));
            }
            server.abort();
        }
    }

    #[test]
    fn rtp_server_list_accepts_numeric_and_string_ssrc() {
        for (value, expected) in [
            (serde_json::json!(0), "0"),
            (serde_json::json!("123456"), "123456"),
        ] {
            let row = serde_json::json!({"stream_id":"device_channel","port":30162,"ssrc":value});
            let info: crate::zlm::RtpServerInfo = serde_json::from_value(row).unwrap();
            assert_eq!(info.ssrc.as_deref(), Some(expected));
        }
    }

    #[tokio::test]
    async fn close_streams_rejects_zlm_business_error() {
        let router = axum::Router::new().route(
            "/index/api/close_streams",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"code": -100, "msg": "secret-test-value"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = ZlmClient::new("127.0.0.1", port, "test");
        let error = client
            .close_streams(None, Some("rtp"), Some("stream"), true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("-100"));
        assert!(!error.to_string().contains("secret-test-value"));
        server.abort();
    }

    #[tokio::test]
    async fn request_failure_never_includes_secret_query() {
        let client = ZlmClient::new("127.0.0.1", 9, "private-zlm-secret");
        let error = client
            .open_rtp_server(&OpenRtpServerRequest {
                secret: client.secret.clone(),
                stream_id: "device_channel".to_string(),
                port: Some(0),
                use_tcp: Some(false),
                rtp_type: Some(0),
                recv_port: None,
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("private-zlm-secret"), "{error}");
        assert!(!error.contains("secret="), "{error}");
    }

    /// 回归：`port` 必须无条件出现在 `openRtpServer` 参数里。
    ///
    /// 真实 ZLM 在缺 `port` 时返回
    /// `-300 Required parameter missed: "port", "stream_id"`，
    /// 因此 `port: None` 必须被翻译成 `port=0`（自动分配），
    /// 而不是"省略该参数"。
    #[test]
    fn open_rtp_server_always_sends_port() {
        let req = OpenRtpServerRequest {
            secret: "s".into(),
            stream_id: "34020000001320000001".into(),
            port: None,
            use_tcp: Some(false),
            rtp_type: Some(0),
            recv_port: None,
        };
        let params = open_rtp_server_params("sec", &req);
        let map: std::collections::HashMap<&str, String> = params.iter().cloned().collect();
        assert_eq!(
            map.get("port").map(String::as_str),
            Some("0"),
            "port 不能省略"
        );
        assert_eq!(
            map.get("stream_id").map(String::as_str),
            Some("34020000001320000001")
        );
        assert_eq!(map.get("tcp").map(String::as_str), Some("0"));
        assert_eq!(map.get("tcp_mode").map(String::as_str), Some("0"));
        assert!(!map.contains_key("rtp_type"));

        // 显式指定端口时按原值传
        let req2 = OpenRtpServerRequest {
            port: Some(30050),
            ..req.clone()
        };
        let map2: std::collections::HashMap<&str, String> =
            open_rtp_server_params("sec", &req2).into_iter().collect();
        assert_eq!(map2.get("port").map(String::as_str), Some("30050"));

        let passive = OpenRtpServerRequest {
            rtp_type: Some(2),
            ..req
        };
        let passive_params: std::collections::HashMap<&str, String> =
            open_rtp_server_params("sec", &passive)
                .into_iter()
                .collect();
        assert_eq!(
            passive_params.get("tcp_mode").map(String::as_str),
            Some("2")
        );
    }

    /// `isRecording` / `isMediaExist`：官方 ZLM 返回**顶层** `exist`，
    /// 不能用"要求 `data.exist`"的结构体去解析 —— 那样在真实 ZLM 上恒为
    /// false，只有 mock 上碰巧正确。
    #[test]
    fn exist_flag_accepts_flat_and_wrapped_shapes() {
        // 官方 ZLM 的扁平形态
        assert!(exist_flag(&serde_json::json!({"code": 0, "exist": true})));
        assert!(!exist_flag(&serde_json::json!({"code": 0, "exist": false})));
        // 部分分支/兼容实现包在 data 里
        assert!(exist_flag(
            &serde_json::json!({"code": 0, "data": {"exist": true}})
        ));
        // 旧 mock 用的 status 字段
        assert!(exist_flag(&serde_json::json!({"code": 0, "status": true})));
        assert!(exist_flag(
            &serde_json::json!({"code": 0, "data": {"status": true}})
        ));
        // 缺字段 / 非布尔 → false，绝不 panic
        assert!(!exist_flag(&serde_json::json!({"code": 0})));
        assert!(!exist_flag(&serde_json::json!({"code": -1})));
        assert!(!exist_flag(&serde_json::json!({"exist": "yes"})));
        assert!(!exist_flag(&serde_json::json!(null)));
    }

    /// 顶层优先：顶层给了结论就不看 data，避免两种形态给出矛盾答案时行为漂移。
    #[test]
    fn exist_flag_prefers_top_level() {
        assert!(!exist_flag(
            &serde_json::json!({"exist": false, "data": {"exist": true}})
        ));
    }

    #[test]
    fn test_parse_port_range_valid() {
        let (start, end) = parse_port_range("30000,30200").expect("valid range should parse");
        assert_eq!(start, 30000);
        assert_eq!(end, 30200);

        // 边界值：u16 min/max
        let (s2, e2) = parse_port_range("0,65535").expect("boundary range should parse");
        assert_eq!(s2, 0);
        assert_eq!(e2, 65535);
    }

    #[test]
    fn test_parse_port_range_invalid_format() {
        // 只有一段（缺逗号）
        assert!(parse_port_range("30000").is_err());
        // 多于两段（多逗号）
        assert!(parse_port_range("30000,30100,30200").is_err());
        // 空字符串
        assert!(parse_port_range("").is_err());
        // 仅逗号
        assert!(parse_port_range(",").is_err());
    }

    #[test]
    fn test_parse_port_range_non_numeric() {
        // 起始非数字
        assert!(parse_port_range("abc,30100").is_err());
        // 结束非数字
        assert!(parse_port_range("30000,xyz").is_err());
        // 超出 u16
        assert!(parse_port_range("30000,99999").is_err());
        // 负数（u16 parse 失败）
        assert!(parse_port_range("-1,30100").is_err());
    }

    // Phase 4.3: wiremock test for set_rtp_port_range
    mod wiremock {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use crate::zlm::types::OpenRtpServerRequest;

        #[tokio::test]
        async fn test_set_rtp_port_range_calls_set_server_config() {
            let mock_server = MockServer::start().await;

            // setServerConfig 走 GET + 查询参数（ZLM 不认 JSON body）
            Mock::given(method("GET"))
                .and(path("/index/api/setServerConfig"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": 0
                })))
                .expect(1)
                .mount(&mock_server)
                .await;

            let uri = mock_server.uri();
            let stripped = uri.trim_start_matches("http://");
            let mut parts = stripped.splitn(2, ':');
            let ip = parts.next().unwrap_or("127.0.0.1").to_string();
            let port: u16 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(80);

            let zlm_client = crate::zlm::ZlmClient::new(&ip, port, "test-secret");

            // "30000,30200" → "30000-30200"
            super::set_rtp_port_range(&zlm_client, "test-secret", "rtp.port_range", "30000,30200")
                .await
                .expect("set_rtp_port_range should succeed");

            let received = mock_server.received_requests().await.unwrap_or_default();
            assert_eq!(received.len(), 1, "expected exactly 1 request");
            // 端口范围走**查询参数**（ZLM 只认 URL args，不认 {key,value} JSON body）
            let url = received[0].url.as_str();
            assert!(
                url.contains("rtp.port_range=30000-30200"),
                "expected rtp.port_range=30000-30200 in query, got: {url}"
            );
        }

        /// 回归：真实 ZLM 在 `openRtpServer` 缺 `port` 参数时回
        /// `-300 Required parameter missed: "port", "stream_id"`。
        /// 这条测试走**真实 HTTP**（wiremock）验证 `port: None` 会被补成 `port=0`。
        #[tokio::test]
        async fn test_open_rtp_server_sends_port_even_when_none() {
            let mock_server = MockServer::start().await;

            Mock::given(method("GET"))
                .and(path("/index/api/openRtpServer"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": 0,
                    "port": 30077
                })))
                .expect(1)
                .mount(&mock_server)
                .await;

            let uri = mock_server.uri();
            let stripped = uri.trim_start_matches("http://");
            let mut parts = stripped.splitn(2, ':');
            let ip = parts.next().unwrap_or("127.0.0.1").to_string();
            let port: u16 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(80);

            let zlm_client = crate::zlm::ZlmClient::new(&ip, port, "test-secret");
            let info = zlm_client
                .open_rtp_server(&OpenRtpServerRequest {
                    secret: "test-secret".into(),
                    stream_id: "push-smoke".into(),
                    port: None,
                    use_tcp: Some(true),
                    rtp_type: Some(0),
                    recv_port: None,
                })
                .await
                .expect("openRtpServer 应成功");
            assert_eq!(info.port, 30077);

            let received = mock_server.received_requests().await.unwrap_or_default();
            assert_eq!(received.len(), 1, "expected exactly 1 request");
            let url = received[0].url.as_str();
            assert!(
                url.contains("port=0"),
                "port 必须出现（0=自动分配），got: {url}"
            );
            assert!(url.contains("stream_id=push-smoke"), "got: {url}");
            assert!(url.contains("tcp=1"), "got: {url}");
        }

        /// 开收流端口时记下打开时刻：超时回调靠它分辨「这个端口自己的超时」和
        /// 「上一个用同一端口的会话迟到的回调」。端口被复用时时刻被覆盖成最新的。
        #[tokio::test]
        async fn opening_an_rtp_server_records_when_the_port_was_opened() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/index/api/openRtpServer"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": 0,
                    "port": 30077
                })))
                .expect(2)
                .mount(&mock_server)
                .await;
            let client = client_for(&mock_server);
            let request = OpenRtpServerRequest {
                secret: "test-secret".into(),
                stream_id: "probe".into(),
                port: None,
                use_tcp: Some(false),
                rtp_type: Some(0),
                recv_port: None,
            };
            assert!(
                client.rtp_port_opened_at(30077).is_none(),
                "没打开过的端口没有记录"
            );

            let before = std::time::Instant::now();
            let opened = client.open_rtp_server(&request).await.unwrap();
            let first = client
                .rtp_port_opened_at(opened.port)
                .expect("打开之后要有记录");
            assert!(
                first >= before && first <= std::time::Instant::now(),
                "记录的是这次请求前后的时刻"
            );
            assert!(client.rtp_port_opened_at(30078).is_none());

            // 端口被复用：以上一次打开为准。
            client
                .note_rtp_port_opened_at(opened.port, before - std::time::Duration::from_secs(60));
            client.open_rtp_server(&request).await.unwrap();
            assert!(client.rtp_port_opened_at(opened.port).unwrap() > before);
        }

        /// `closeRtpServer` 的 `hit` 在**顶层**（`{"code":0,"hit":1}`），
        /// 必须真的解析出来：hit=0 表示"没有这条收流服务"，
        /// 不能当成"已关闭"（假成功）。
        #[tokio::test]
        async fn test_close_rtp_server_reports_hit_flag() {
            for (hit, expected) in [(1, true), (0, false)] {
                let mock_server = MockServer::start().await;
                Mock::given(method("GET"))
                    .and(path("/index/api/closeRtpServer"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "code": 0,
                        "hit": hit
                    })))
                    .expect(1)
                    .mount(&mock_server)
                    .await;
                let client = client_for(&mock_server);
                let got = client
                    .close_rtp_server_ex("s1")
                    .await
                    .expect("closeRtpServer 应成功");
                assert_eq!(got, expected, "hit={hit} 的解析结果不对");
            }
        }

        /// `closeRtpServer` 返回 code!=0 时必须报错（而不是 Ok(false) 静默）。
        #[tokio::test]
        async fn test_close_rtp_server_error_code_is_error() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/index/api/closeRtpServer"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": -1,
                    "msg": "boom"
                })))
                .mount(&mock_server)
                .await;
            let client = client_for(&mock_server);
            assert!(client.close_rtp_server_ex("s1").await.is_err());
        }

        /// `stopSendRtp`：真实 ZLM 成功时只回 `{"code":0}`（**没有** existed 字段），
        /// 找不到流时回 `{"code":-500,"msg":"can not find the stream"}`。
        #[tokio::test]
        async fn test_stop_send_rtp_treats_code_zero_as_stopped() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/index/api/stopSendRtp"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": 0
                })))
                .mount(&mock_server)
                .await;
            let client = client_for(&mock_server);
            assert!(client
                .stop_send_rtp_ex("__defaultVhost__", "rtp", Some("s1"), None)
                .await
                .expect("stopSendRtp 应成功"));

            let mock_server2 = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/index/api/stopSendRtp"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": -500,
                    "msg": "can not find the stream"
                })))
                .mount(&mock_server2)
                .await;
            let client2 = client_for(&mock_server2);
            assert!(
                client2
                    .stop_send_rtp_ex("__defaultVhost__", "rtp", Some("s1"), None)
                    .await
                    .is_err(),
                "code!=0 必须报错"
            );
        }

        fn client_for(server: &MockServer) -> crate::zlm::ZlmClient {
            let uri = server.uri();
            let stripped = uri.trim_start_matches("http://");
            let mut parts = stripped.splitn(2, ':');
            let ip = parts.next().unwrap_or("127.0.0.1").to_string();
            let port: u16 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(80);
            crate::zlm::ZlmClient::new(&ip, port, "test-secret")
        }
    }
}

#[cfg(test)]
mod port_range_tests {
    use super::parse_port_range;

    /// ZLM 自己的格式是 `start-end`，历史配置写过 `start,end`，两种都要认。
    #[test]
    fn test_parse_port_range_accepts_both_separators() {
        assert_eq!(parse_port_range("30000-30100").unwrap(), (30000, 30100));
        assert_eq!(parse_port_range("30000,30100").unwrap(), (30000, 30100));
        assert_eq!(parse_port_range(" 30000 - 30100 ").unwrap(), (30000, 30100));
        assert!(parse_port_range("30000").is_err());
        assert!(parse_port_range("a-b").is_err());
    }
}

#[cfg(test)]
mod rtp_info_tests {
    use super::parse_rtp_info;

    /// 真实 ZLM master 的扁平响应必须能解析出来。
    #[test]
    fn test_parse_rtp_info_flat_response() {
        let raw = serde_json::json!({
            "code": 0,
            "exist": true,
            "identifier": "34020000001320000001_34020000001310000001",
            "local_ip": "::",
            "local_port": 30052,
            "peer_ip": "172.18.0.1",
            "peer_port": 65288
        });
        let info = parse_rtp_info("fallback", &raw).expect("扁平响应应解析出 RTP 信息");
        assert_eq!(info.stream_id, "34020000001320000001_34020000001310000001");
        assert_eq!(info.local_port, 30052);
        assert_eq!(info.peer_ip, "172.18.0.1");
        assert_eq!(info.peer_port, 65288);
    }

    #[test]
    fn test_parse_rtp_info_absent_stream_is_none() {
        let raw = serde_json::json!({"code": 0, "exist": false});
        assert!(parse_rtp_info("s", &raw).is_none());
        let empty = serde_json::json!({"code": 0, "data": null});
        assert!(parse_rtp_info("s", &empty).is_none());
    }

    #[test]
    fn test_parse_rtp_info_nested_response() {
        let raw = serde_json::json!({
            "code": 0,
            "data": {
                "stream_id": "s", "ssrc": "1", "peer_ip": "1.2.3.4",
                "peer_port": 5, "local_port": 6, "alive_second": 7, "rtt": 8
            }
        });
        let info = parse_rtp_info("fallback", &raw).expect("嵌套响应也要兼容");
        assert_eq!(info.stream_id, "s");
        assert_eq!(info.local_port, 6);
    }
}

#[cfg(test)]
mod has_schema_tests {
    use super::*;

    /// **回归**：「确实没有这个 schema 的源」与「**查不到**」必须能区分。
    ///
    /// 此前 `has_schema` 返回 `bool`，`Err(_) => false` 把**所有**失败
    /// （ZLM 不可达 / secret 不对 / 响应结构异常）都塌成「没有」——
    /// 于是 ZLM 挂掉时播放地址里的 `hlsUrl` 被**静默摘掉**，而整条链路上
    /// **没有一行错误日志**，现场无法区分「设备没推 hls」与「ZLM 挂了」。
    #[test]
    fn media_list_has_schema_distinguishes_absent_from_unreadable() {
        // 正常响应里没有该 schema → 确实没有
        let resp = serde_json::json!({"code": 0, "data": [
            {"app": "rtp", "stream": "s1", "schema": "rtsp"}
        ]});
        assert_eq!(
            media_list_has_schema(&resp, "rtp", "s1", "hls"),
            Ok(false),
            "响应里确实没有 hls 源"
        );

        // 正常响应里有该 schema → 有
        let resp = serde_json::json!({"code": 0, "data": [
            {"app": "rtp", "stream": "s1", "schema": "rtsp"},
            {"app": "rtp", "stream": "s1", "schema": "hls"}
        ]});
        assert_eq!(media_list_has_schema(&resp, "rtp", "s1", "hls"), Ok(true));

        // app/stream 不匹配 → 确实没有
        assert_eq!(
            media_list_has_schema(&resp, "rtp", "other", "hls"),
            Ok(false)
        );

        // 响应结构异常 → **查不到**（Err），不能当成「没有」
        for bad in [
            serde_json::json!({"code": 0}),
            serde_json::json!({"code": -1, "msg": "unauthorized"}),
            serde_json::json!({"data": "not-an-array"}),
        ] {
            assert!(
                media_list_has_schema(&bad, "rtp", "s1", "hls").is_err(),
                "响应结构异常必须报 Err（查不到），不能当成「没有该源」"
            );
        }
    }

    /// **回归**：ZLM 不可达时，宽松版按「没有」处理但**不得**panic，
    /// 严格版必须**报错**（而不是静默返回 false）。
    mod wiremock {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        async fn client_for(server: &MockServer) -> crate::zlm::ZlmClient {
            let uri = server.uri();
            let stripped = uri.trim_start_matches("http://");
            let mut parts = stripped.splitn(2, ':');
            let ip = parts.next().unwrap_or("127.0.0.1").to_string();
            let port: u16 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(80);
            crate::zlm::ZlmClient::new(&ip, port, "test-secret")
        }

        #[tokio::test]
        async fn zlm_unreachable_is_reported_not_swallowed() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/index/api/getMediaList"))
                .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
                .mount(&mock_server)
                .await;

            let client = client_for(&mock_server).await;

            // 严格版：必须报错
            let strict = client.has_schema("rtp", "s1", "hls").await;
            assert!(
                strict.is_err(),
                "ZLM 不可达时严格版必须报错，而不是静默返回 false"
            );

            // 宽松版：按「没有」处理，但不 panic
            assert!(!client.has_schema_lossy("rtp", "s1", "hls").await);
        }
    }
}
