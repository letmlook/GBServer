use axum::{extract::State, Json};
use serde::Deserialize;
use utoipa::ToSchema;

use crate::extract::JsonOrEnvelope;
use crate::response::ApiResult;
use crate::AppState;

#[derive(Debug, Deserialize, ToSchema)]
pub struct WebRtcOfferRequest {
    /// ZLM 应用名（缺省 `rtp`）
    pub app: Option<String>,
    /// ZLM 流名（缺省由 `deviceId_channelId` 拼出）
    pub stream: Option<String>,
    /// 流列表返回的媒体节点 ID
    #[serde(alias = "mediaServerId")]
    pub media_server_id: Option<String>,
    /// 流所属虚拟主机
    pub vhost: Option<String>,
    /// 拉流/推流类型：`play`（默认）/ `push`
    #[serde(rename = "type")]
    #[serde(alias = "offerType")]
    pub offer_type: Option<String>,
    /// SDP offer 文本
    pub sdp: Option<String>,
    /// 设备国标 ID（与 channelId 一起用于拼 stream）
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    /// 通道国标 ID
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/play/webrtc",
    tag = "live",
    operation_id = "webrtc_play",
    request_body = WebRtcOfferRequest,
    responses(
        (status = 200, description = "WebRTC 协商成功（返回 SDP answer）",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"sdp":"v=0\\r\\n...","type":"answer","app":"rtp","stream":"34020000001320000001_34020000001310000001","id":"xxx"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn webrtc_play(
    State(state): State<AppState>,
    JsonOrEnvelope(req): JsonOrEnvelope<WebRtcOfferRequest>,
) -> Json<ApiResult<serde_json::Value>> {
    let app = req.app.as_deref().unwrap_or("rtp");
    let stream = req
        .stream
        .clone()
        .unwrap_or_else(|| match (&req.device_id, &req.channel_id) {
            (Some(d), Some(c)) => format!("{}_{}", d, c),
            _ => String::new(),
        });
    if stream.is_empty() {
        return Json(ApiResult::error("缺少 stream（或 deviceId+channelId）"));
    }
    let Some(ref sdp_offer) = req.sdp.clone().filter(|s| !s.trim().is_empty()) else {
        return Json(ApiResult::error("缺少 sdp（WebRTC offer）"));
    };
    // 参数语义：`type=play` 拉流、`type=push` 推流；缺省拉流。
    let offer_type = req
        .offer_type
        .as_deref()
        .map(str::trim)
        .filter(|s| matches!(*s, "play" | "push"))
        .unwrap_or("play");

    let zlm_client = match req.media_server_id.as_deref() {
        Some(id) if !id.is_empty() && id != "auto" => match state.zlm_clients.get(id) {
            Some(client) => Some(client),
            None => return Json(ApiResult::error("指定的媒体节点不存在")),
        },
        _ => state.zlm_client.as_ref(),
    };
    if let Some(zlm_client) = zlm_client {
        // **ZLM 只从 URL 查询参数（或表单）里取 app/stream/type，SDP 必须是请求体**。
        //
        // 此前这里把 `{secret, app, stream, type, sdp}` 整体当 **JSON body** POST 过去，
        // ZLM 一律回 `Required parameter missed: "type"` —— 即 `/api/play/webrtc`
        // **从来没有成功过一次**（实测 2026-09-13）。正确调用形态（实测可用，
        // ZLM 会继续做 SDP 校验）：
        //   POST /index/api/webrtc?secret=..&app=..&stream=..&type=play
        //   Content-Type: application/sdp   body: <offer sdp>
        let mut url =
            match reqwest::Url::parse(&format!("{}/index/api/webrtc", zlm_client.base_url())) {
                Ok(u) => u,
                Err(e) => return Json(ApiResult::error(format!("ZLM 地址非法: {e}"))),
            };
        url.query_pairs_mut()
            .append_pair("secret", &zlm_client.secret)
            .append_pair("app", app)
            .append_pair("stream", &stream)
            .append_pair("type", offer_type);
        if let Some(vhost) = req.vhost.as_deref().filter(|vhost| !vhost.is_empty()) {
            url.query_pairs_mut().append_pair("vhost", vhost);
        }

        match reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
            .post(url)
            .header("Content-Type", "application/sdp")
            .body(sdp_offer.clone())
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => {
                // ZLM 成功时回 JSON：`{"code":0,"sdp":"<answer>","id":"..."}`；
                // 失败时回 `{"code":-xxx,"msg":"..."}`（也可能是纯文本错误）。
                let status = resp.status();
                let raw = resp.text().await.unwrap_or_default();
                match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(body) => {
                        let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                        if code == 0 {
                            let answer_sdp = body.get("sdp").and_then(|v| v.as_str()).unwrap_or("");
                            if answer_sdp.is_empty() {
                                return Json(ApiResult::error("ZLM 返回成功但没有 answer SDP"));
                            }
                            return Json(ApiResult::success(serde_json::json!({
                                "sdp": answer_sdp,
                                "type": "answer",
                                "app": app,
                                "stream": stream,
                                // ZLM 的 webrtc 会话 id，前端断开时可用（delete_webrtc）
                                "id": body.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                            })));
                        }
                        let msg = body
                            .get("msg")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Unknown error");
                        return Json(ApiResult::error(format!("ZLM WebRTC error: {}", msg)));
                    }
                    // 有些 ZLM 版本/接口（whep）直接回 SDP 文本
                    Err(_) if raw.trim_start().starts_with("v=") => {
                        return Json(ApiResult::success(serde_json::json!({
                            "sdp": raw,
                            "type": "answer",
                            "app": app,
                            "stream": stream
                        })));
                    }
                    Err(e) => {
                        return Json(ApiResult::error(format!(
                            "解析 ZLM WebRTC 响应失败（HTTP {status}）: {e}; body={}",
                            raw.chars().take(200).collect::<String>()
                        )));
                    }
                }
            }
            Err(e) => {
                return Json(ApiResult::error(format!("WebRTC request failed: {}", e)));
            }
        }
    }

    Json(ApiResult::error("ZLM not configured"))
}
