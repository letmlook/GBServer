use axum::{extract::Path, extract::Query, extract::State, Json};
use utoipa::IntoParams;

use crate::db::device as db_device;
use crate::response::ApiResult;
use crate::sip::gb28181::media_waiter::MediaWaitResult;
use crate::AppState;

use crate::sip::gb28181::sdp_builder::live_media_mode;

#[cfg(test)]
mod live_media_mode_tests {
    #[test]
    fn stream_mode_overrides_signalling_transport() {
        assert_eq!(
            super::live_media_mode(Some("tcp-active"), Some("UDP")),
            "TCP-ACTIVE"
        );
        assert_eq!(super::live_media_mode(None, Some("TCP")), "TCP");
        assert_eq!(super::live_media_mode(None, None), "UDP");
    }
}

#[cfg(test)]
mod live_cleanup_tests {
    use super::*;

    /// ZLM 没关掉收流端口：响应里如实报告失败，这条流进重试队列。
    #[tokio::test]
    async fn a_live_cleanup_zlm_refused_leaves_the_port_for_retry() {
        let router = axum::Router::new()
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":-300,"msg":"rejected"}))
                }),
            )
            .route(
                "/index/api/close_streams",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"code":0,"hit":1})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = crate::zlm::ZlmClient::new(
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            "secret",
        );
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let report = cleanup_live_media(Some(&client), "device_channel").await;
        assert_eq!(
            (report["rtp"].as_str(), report["streams"].as_str()),
            (Some("failed"), Some("accepted"))
        );
        assert!(
            client.cleanup_queue().get("device_channel").is_some(),
            "the open listener was dropped"
        );
        web.abort();
    }
}

fn media_server_open_error(
    client: &crate::zlm::ZlmClient,
    stream_id: &str,
    error: &anyhow::Error,
) -> String {
    // reqwest 的 Display 会包含完整请求 URL（含 ZLM secret 查询参数）。
    // 只向调用方暴露错误类别；节点和流由当前请求上下文补齐。
    let detail = if let Some(request_error) = error.downcast_ref::<reqwest::Error>() {
        if request_error.is_connect() {
            "连接失败".to_string()
        } else if request_error.is_timeout() {
            "连接超时".to_string()
        } else if let Some(status) = request_error.status() {
            format!("HTTP {status}")
        } else {
            "请求失败".to_string()
        }
    } else {
        error.to_string().replace(&client.secret, "[redacted]")
    };
    format!(
        "打开 RTP 收流端口失败（节点 {}:{}, 流 {}, 请求 play/start）：{}",
        client.ip, client.http_port, stream_id, detail
    )
}

fn play_sip_error(
    client: &crate::zlm::ZlmClient,
    stream_id: &str,
    error: &anyhow::Error,
) -> String {
    format!(
        "点播信令失败（节点 {}:{}, 流 {}, 请求 play/start）：{}",
        client.ip, client.http_port, stream_id, error
    )
}

#[cfg(test)]
mod media_diagnostics_tests {
    #[tokio::test]
    async fn stop_reports_each_media_cleanup_request_independently() {
        use axum::{routing::get, Json, Router};
        let app = Router::new()
            .route(
                "/index/api/closeRtpServer",
                get(|| async { Json(serde_json::json!({"code":0,"hit":1})) }),
            )
            .route(
                "/index/api/close_streams",
                get(|| async { Json(serde_json::json!({"code":-1,"msg":"failed"})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = crate::zlm::ZlmClient::new("127.0.0.1", port, "test-secret");
        let result = super::cleanup_live_media(Some(&client), "device_channel").await;
        assert_eq!(result["rtp"], "accepted");
        assert_eq!(result["streams"], "failed");
        server.abort();
    }

    #[tokio::test]
    async fn stop_reports_unreachable_media_node_without_exposing_secret() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let client = crate::zlm::ZlmClient::new("127.0.0.1", port, "private-zlm-secret");
        let result = super::cleanup_live_media(Some(&client), "device_channel").await;
        assert_eq!(result["rtp"], "failed");
        assert_eq!(result["streams"], "failed");
        assert!(!result.to_string().contains("private-zlm-secret"));
    }

    #[tokio::test]
    async fn stop_reports_missing_media_node() {
        let result = super::cleanup_live_media(None, "device_channel").await;
        assert_eq!(result["rtp"], "unavailable");
        assert_eq!(result["streams"], "unavailable");
    }
    #[test]
    fn open_failure_identifies_node_stream_and_request_without_secret() {
        let client = crate::zlm::ZlmClient::new("127.0.0.1", 8080, "private-zlm-secret");
        let msg = super::media_server_open_error(
            &client,
            "device_channel",
            &anyhow::anyhow!("connection refused"),
        );
        assert!(msg.contains("127.0.0.1:8080"));
        assert!(msg.contains("device_channel"));
        assert!(msg.contains("play/start"));
        assert!(msg.contains("connection refused"));
        assert!(!msg.contains("private-zlm-secret"));
    }

    #[tokio::test]
    async fn connection_error_does_not_expose_zlm_query_secret() {
        let client = crate::zlm::ZlmClient::new("127.0.0.1", 9, "private-zlm-secret");
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get("http://127.0.0.1:9/index/api/openRtpServer?secret=private-zlm-secret")
            .send()
            .await
            .unwrap_err();
        let msg = super::media_server_open_error(&client, "device_channel", &error.into());
        assert!(msg.contains("连接失败"), "{msg}");
        assert!(!msg.contains("private-zlm-secret"));
        assert!(!msg.contains("secret="));
    }
}

async fn wait_for_passive_media(
    media_rx: tokio::sync::oneshot::Receiver<MediaWaitResult>,
    stream_id: &str,
    timeout: std::time::Duration,
) -> Result<(), String> {
    match tokio::time::timeout(timeout, media_rx).await {
        Ok(Ok(MediaWaitResult::MediaReady { zlm_stream_id, app }))
            if zlm_stream_id == stream_id && app == "rtp" =>
        {
            Ok(())
        }
        Ok(Ok(MediaWaitResult::DeviceRejected { status, reason })) => {
            Err(format!("device rejected media: {status} {reason}"))
        }
        Ok(Ok(MediaWaitResult::MediaReady { .. })) => Err("unexpected media stream".to_string()),
        Ok(Ok(MediaWaitResult::Timeout | MediaWaitResult::SessionNotFound)) | Err(_) => {
            Err("ZLM media timeout after TCP-PASSIVE connect".to_string())
        }
        Ok(Err(_)) => Err("media wait channel closed".to_string()),
    }
}

fn media_audio_from_tracks(tracks: &[crate::zlm::TrackInfo]) -> Option<bool> {
    if tracks.is_empty() {
        None
    } else {
        Some(
            tracks
                .iter()
                .any(|track| track.codec_type == 1 && track.ready),
        )
    }
}

/// 直播的音频标志描述本次流；目录字段仅在 ZLM 尚未给出 track 时兜底。
pub(crate) async fn resolve_live_audio(
    zlm_client: &crate::zlm::ZlmClient,
    stream_id: &str,
    catalog_has_audio: bool,
) -> (bool, &'static str) {
    match zlm_client
        .get_media_list(None, Some("rtp"), Some(stream_id))
        .await
    {
        Ok(media) => {
            let matching: Vec<_> = media
                .iter()
                .filter(|m| m.app == "rtp" && m.stream == stream_id && !m.tracks.is_empty())
                .collect();
            if !matching.is_empty() {
                let audio = matching
                    .iter()
                    .any(|m| media_audio_from_tracks(&m.tracks) == Some(true));
                return (audio, "media");
            }
        }
        Err(error) => tracing::debug!(stream = stream_id, "查询 ZLM 音频 track 失败: {error}"),
    }
    (catalog_has_audio, "catalog")
}

/// 统一的"播放地址" JSON：所有成功分支都用它，避免同一组 URL 拼在多处漂移。
///
/// `hls` **只在 ZLM 真的有 hls 源时才给出**：实测本仓库镜像上 GB28181 的
/// RTP/PS 流没有 hls 源（RTMP 推流才有），无条件给出会得到一个 404 地址，
/// 而实时预览页优先用它 → 画面出不来还看不出原因。
async fn play_urls_json(
    zlm_client: &crate::zlm::ZlmClient,
    stream_id: &str,
    device_id: &str,
    channel_id: &str,
    catalog_has_audio: bool,
    ssrc: &str,
    transport: &str,
) -> serde_json::Value {
    let ip = &zlm_client.ip;
    let http = zlm_client.http_port;
    let (hls_available, (has_audio, audio_source)) = tokio::join!(
        zlm_client.has_schema_lossy("rtp", stream_id, "hls"),
        resolve_live_audio(zlm_client, stream_id, catalog_has_audio)
    );
    let mut out = serde_json::json!({
        "app": "rtp",
        "stream": stream_id,
        "playUrl": format!("rtsp://{ip}:554/rtp/{stream_id}"),
        "flvUrl": crate::zlm::address_builder::http_flv_url(ip, http, "rtp", stream_id),
        "wsUrl": crate::zlm::address_builder::ws_flv_url(ip, http, "rtp", stream_id),
        "ws_flv": crate::zlm::address_builder::ws_flv_url(ip, http, "rtp", stream_id),
        "webrtc": format!("webrtc://{ip}:{http}/index/api/webrtc?app=rtp&stream={stream_id}&type=play"),
        "hlsAvailable": hls_available,
        "deviceId": device_id,
        "channelId": channel_id,
        "hasAudio": has_audio,
        "audioSource": audio_source,
        "ssrc": ssrc,
        "transport": transport,
    });
    if hls_available {
        out["hls"] = serde_json::json!(crate::zlm::address_builder::hls_url(
            ip, http, "rtp", stream_id
        ));
    }
    out
}

/// GET /api/play/start/{device_id}/{channel_id}
///
/// 发起 GB28181 实时点播（SIP INVITE + ZLM RTP server），返回 FLV/HLS/WebRTC
/// 等播放地址。**TCP-PASSIVE** 设备会等待 200 OK SDP 后让 ZLM 反向 connect。
#[utoipa::path(
    get,
    path = "/api/play/start/{device_id}/{channel_id}",
    tag = "live",
    operation_id = "play_start",
    params(
        ("device_id" = String, Path, description = "设备国标编号（20 位）"),
        ("channel_id" = String, Path, description = "通道国标编号（20 位）"),
    ),
    responses(
        (status = 200, description = "点播成功，返回多协议播放地址",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"app":"rtp","stream":"dev_ch","playUrl":"rtsp://1.2.3.4:554/rtp/dev_ch","flvUrl":"http://1.2.3.4:8080/live/rtp/dev_ch.live.flv","hlsAvailable":false,"deviceId":"dev","channelId":"ch","hasAudio":true,"ssrc":"0100000001","transport":"UDP"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn play_start(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
) -> Json<ApiResult<serde_json::Value>> {
    // A disconnected HTTP caller must not cancel an in-flight ZLM allocation
    // or SIP transaction. The worker owns the per-stream lock until it either
    // delivers the response or cleans up a newly created, abandoned session.
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let sip = state.sip_server.clone();
        let stream_id = format!("{}_{}", device_id, channel_id);
        let _guard = match sip.as_ref() {
            Some(server) => Some(server.live_stream_lock(&stream_id).lock().await),
            None => None,
        };
        if result_tx.is_closed() {
            return;
        }
        let mut created = false;
        let result = play_start_inner(
            state.clone(),
            device_id.clone(),
            channel_id.clone(),
            &mut created,
        )
        .await;
        let succeeded = result.0.code == 0;
        let (delivered_tx, delivered_rx) = tokio::sync::oneshot::channel();
        let received = result_tx.send((result, delivered_tx)).is_ok() && delivered_rx.await.is_ok();
        if !received && created && succeeded {
            let _ = cleanup_live_media(state.zlm_client.as_deref(), &stream_id).await;
            if let Some(server) = sip.as_ref() {
                if let Err(error) = server
                    .send_session_bye_by_type(
                        &device_id,
                        &channel_id,
                        crate::sip::gb28181::invite_session::StreamType::Play,
                    )
                    .await
                {
                    tracing::warn!(%stream_id, "取消点播后结束会话失败: {error}");
                }
            }
        }
    });
    match result_rx.await {
        Ok((result, delivered)) => {
            let _ = delivered.send(());
            result
        }
        Err(_) => Json(ApiResult::error("直播任务异常结束")),
    }
}

async fn play_start_inner(
    state: AppState,
    device_id: String,
    channel_id: String,
    created: &mut bool,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!("Play request: device={}, channel={}", device_id, channel_id);

    let device = match db_device::get_device_by_device_id(&state.pool, &device_id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            return Json(ApiResult::error("Device not found"));
        }
        Err(e) => {
            tracing::error!("Failed to query device: {}", e);
            return Json(ApiResult::error("Database error"));
        }
    };

    let channel =
        match db_device::get_channel_by_device_and_channel_id(&state.pool, &device_id, &channel_id)
            .await
        {
            Ok(Some(c)) => c,
            Ok(None) => {
                return Json(ApiResult::error("Channel not found"));
            }
            Err(e) => {
                tracing::error!("Failed to query channel: {}", e);
                return Json(ApiResult::error("Database error"));
            }
        };

    if !device.on_line.unwrap_or(false) {
        return Json(ApiResult::error("Device is offline"));
    }

    let sip_server = match &state.sip_server {
        Some(s) => s.clone(),
        None => return Json(ApiResult::error("SIP server not available")),
    };

    let stream_id = format!("{}_{}", device_id, channel_id);

    if let Some(ref zlm_client) = state.zlm_client {
        // 创建 ZLM 的流。stream_id 使用规范格式: 设备ID_通道ID
        sip_server
            .stream_reconnect_manager()
            .clear_manual_stop(&stream_id);
        // 新一轮点播不能消费上一轮留下的流注册通知；本轮真正的媒体
        // Hook 若先于 waiter 注册到达，管理器会重新缓存它。
        sip_server
            .media_waiter_manager()
            .forget_early_ready(&stream_id);
        // 规范 SSRC（10 位：1 位类型 + 5 位域标识 + 4 位序号），
        // 与 SIP 层 `build_play_ssrc` 共用同一实现 —— 两边各算一份时
        // 一旦口径不同，INVITE 的 `y=` 与 ZLM/前端拿到的就不是同一个值。
        let ssrc = crate::sip::server::build_play_ssrc(&device_id);

        let transport_mode =
            live_media_mode(device.stream_mode.as_deref(), device.transport.as_deref());
        let is_tcp_passive = transport_mode == "TCP-PASSIVE";
        let is_tcp = matches!(
            transport_mode.as_str(),
            "TCP" | "TCP-ACTIVE" | "TCP-PASSIVE"
        );

        // 预开 ZLM RTP server —— 标准 GB28181 设备会按 INVITE SDP m= 端口
        // (也就是这个端口) 推流。对于非标准实现(例如 gbcpp/1.0 mock 在
        // 200 OK SDP 里另写 m= 端口),会在收到 200 OK 后用 connectRtpServer
        // 接管。
        //
        // TCP-PASSIVE 例外:设备不在这个端口推流,它在等 ZLM 主动 connect。
        // 这个端口开不开都不影响(下一步会 close),但 openRtpServer 仍要调
        // 才能保证 ZLM 内部流注册成功,后续 connectRtpServer 才能用同一个
        // stream_id 接管。
        let rtp_req = crate::zlm::OpenRtpServerRequest {
            secret: zlm_client.secret.clone(),
            stream_id: stream_id.clone(),
            port: Some(0), // 让 ZLM 随机分配端口
            use_tcp: Some(is_tcp),
            rtp_type: Some(if is_tcp_passive {
                2
            } else if is_tcp {
                1
            } else {
                0
            }),
            recv_port: None,
        };

        // 同一通道可能已经被另一个观看者（或上一次请求）打开：
        // ZLM 的 openRtpServer 会返回 `-300 This stream already exists`。
        // 这是**正常情况**，不是失败 —— 设备已经在推流，直接把已有的
        // 播放地址返回即可（多观看者/页面重进都靠这条路径）。
        // 此前一律按失败返回，导致"第一个看的人正常、第二个看的人报错"。
        //
        // 只有活动 SIP 会话和 RTP 信息同时存在才可复用。查不到媒体但会话
        // 仍存在时保持原服务；查询出错不能推断流不存在。单节点模式且无
        // 对应会话时才在本进程的直播操作锁内清理残留并重建。
        let rtp_server = match zlm_client.open_rtp_server(&rtp_req).await {
            Ok(s) => s,
            Err(e) => {
                let msg = e.to_string();
                let already_exists =
                    msg.contains("-300") || msg.to_lowercase().contains("already exist");
                if already_exists {
                    let owner = sip_server
                        .invite_session_manager()
                        .get_latest_by_device_channel_type(
                            &device_id,
                            &channel_id,
                            crate::sip::gb28181::invite_session::StreamType::Play,
                        )
                        .await
                        .filter(|session| {
                            session.zlm_stream_id.as_deref() == Some(stream_id.as_str())
                        });
                    match zlm_client.get_rtp_info(&stream_id).await {
                        Ok(Some(info))
                            if owner.as_ref().is_some_and(|session| session.is_active()) =>
                        {
                            tracing::info!(
                                "流 {stream_id} 已存在（local_port={} peer={}:{}），复用现有流",
                                info.local_port,
                                info.peer_ip,
                                info.peer_port
                            );
                            // 复用的流也刷新一次缩略图（可能已经播了很久，
                            // 画面早就变了）
                            crate::handlers::device_query::spawn_snapshot_capture(
                                state.clone(),
                                device_id.clone(),
                                channel_id.clone(),
                            );
                            return Json(ApiResult::success(
                                play_urls_json(
                                    zlm_client,
                                    &stream_id,
                                    &device_id,
                                    &channel_id,
                                    channel.has_audio.unwrap_or(false),
                                    &ssrc,
                                    &transport_mode,
                                )
                                .await,
                            ));
                        }
                        Ok(_) if owner.is_some() => {
                            return Json(ApiResult::error(
                                "直播会话存在，但媒体状态尚未就绪，请稍后重试",
                            ));
                        }
                        Ok(_) => {
                            // The local session map and the in-process lock cannot
                            // establish ownership in a multi-node deployment. The
                            // shared store also returns an empty list on failure.
                            if !state.config.cluster.single_node_mode {
                                tracing::warn!(
                                    "无法确认集群 RTP 流的所有权，保留 stream={stream_id}"
                                );
                                return Json(ApiResult::error(
                                    "无法确认集群媒体服务归属，请检查其他节点",
                                ));
                            }
                            tracing::warn!("RTP 流 {stream_id} 无对应直播会话，清理残留后重新点播");
                            if let Err(error) = zlm_client.close_rtp_server(&stream_id).await {
                                tracing::warn!("清理残留 RTP 失败 stream={stream_id}: {error}");
                                return Json(ApiResult::error("无法清理残留媒体服务，请稍后重试"));
                            }
                            match zlm_client.open_rtp_server(&rtp_req).await {
                                Ok(s2) => s2,
                                Err(e2) => {
                                    tracing::error!(
                                        "{}",
                                        media_server_open_error(zlm_client, &stream_id, &e2)
                                    );
                                    return Json(ApiResult::error(media_server_open_error(
                                        zlm_client, &stream_id, &e2,
                                    )));
                                }
                            }
                        }
                        Err(qe) => {
                            tracing::warn!("查询已存在流的 RTP 信息失败 {stream_id}: {qe}");
                            return Json(ApiResult::error("无法确认已有媒体服务状态，请稍后重试"));
                        }
                    }
                } else {
                    tracing::error!("{}", media_server_open_error(zlm_client, &stream_id, &e));
                    return Json(ApiResult::error(media_server_open_error(
                        zlm_client, &stream_id, &e,
                    )));
                }
            }
        };

        *created = true;

        tracing::info!(
            "ZLM RTP server opened on port {} (transport={})",
            rtp_server.port,
            transport_mode
        );

        // RTP 端口池在 ZLM 启动时建立；运行期下发范围不一定重建端口池。
        if let Err(problem) = crate::zlm::port_guard::validate_allocated_rtp_port(
            &state,
            zlm_client,
            &stream_id,
            rtp_server.port,
            "play/start",
        )
        .await
        {
            return Json(ApiResult::error(problem));
        }

        // 调用 SIP Server 真正发送 INVITE，并等待设备回复 200 OK
        let sip = &*sip_server;

        // TCP-PASSIVE 设备先等待 ZLM 主动连接它的监听端口，再等真实媒体注册。
        // 单靠 SIP 200 或 connectRtpServer 成功都不能证明流可播放。
        if is_tcp_passive {
            let (call_id, resp) = match sip
                .send_play_invite_and_wait_for_stream(
                    &device_id,
                    &channel_id,
                    rtp_server.port,
                    Some(&ssrc),
                    &transport_mode,
                    &stream_id,
                )
                .await
            {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::error!("SIP INVITE for TCP-PASSIVE failed: {}", e);
                    let _ = zlm_client.close_rtp_server(&stream_id).await;
                    return Json(ApiResult::error(play_sip_error(zlm_client, &stream_id, &e)));
                }
            };
            tracing::info!(
                "TCP-PASSIVE device: SIP 200 OK received for {}, switching ZLM to connectRtpServer",
                call_id
            );

            let target = crate::sip::gb28181::sdp_builder::parse_passive_video_target(
                resp.body.as_deref().unwrap_or_default(),
                device.ip.as_deref(),
            );

            let (dst, device_port) = match target {
                Ok(target) => target,
                Err(e) => {
                    let _ = zlm_client.close_rtp_server(&stream_id).await;
                    let _ = sip.send_session_bye_by_call_id(&call_id).await;
                    return Json(ApiResult::error(format!(
                        "设备 SDP 媒体地址无效（节点 {}:{}, 流 {}, 请求 play/start）：{}",
                        zlm_client.ip, zlm_client.http_port, stream_id, e
                    )));
                }
            };

            // 让 ZLM 主动 connect 到设备的 TCP 端口。注意:不要先
            // closeRtpServer,那样 ZLM 就找不到 stream_id 对应的流,
            // connectRtpServer 会返回 "can not find the stream"。
            // openRtpServer 已经创建好流,connectRtpServer 接管它做主动
            // connect。
            // ZLM 的 dst_url 只接受主机名/IP；端口由 dst_port 单独传入。
            let media_waiters = sip.media_waiter_manager();
            let (_, media_rx) = media_waiters.register(&call_id, &stream_id, "rtp", 15);
            let first_attempt = zlm_client
                .connect_rtp_server(&stream_id, &dst, device_port, None)
                .await;
            let connection = if first_attempt.is_err() {
                if let Some(fallback) = device
                    .ip
                    .as_deref()
                    .filter(|ip| !ip.is_empty() && *ip != dst)
                {
                    tracing::warn!(%dst, %fallback, "SDP 媒体地址连接失败，尝试设备信令地址");
                    zlm_client
                        .connect_rtp_server(&stream_id, fallback, device_port, None)
                        .await
                } else {
                    first_attempt
                }
            } else {
                first_attempt
            };
            if let Err(e) = connection {
                media_waiters.cancel_by_call_id(&call_id);
                tracing::error!(
                    "connectRtpServer to TCP-PASSIVE device:{} failed: {}",
                    device_port,
                    e
                );
                let _ = zlm_client.close_rtp_server(&stream_id).await;
                let _ = sip.send_session_bye_by_call_id(&call_id).await;
                return Json(ApiResult::error(format!(
                    "ZLM 主动连接失败（节点 {}:{}, 流 {}, 请求 play/start）：{}",
                    zlm_client.ip,
                    zlm_client.http_port,
                    stream_id,
                    e.to_string().replace(&zlm_client.secret, "[redacted]")
                )));
            }
            tracing::info!(
                "ZLM connectRtpServer (TCP-PASSIVE), SDP address {} (stream_id={})",
                dst,
                stream_id
            );

            if let Err(reason) =
                wait_for_passive_media(media_rx, &stream_id, std::time::Duration::from_secs(15))
                    .await
            {
                media_waiters.cancel_by_call_id(&call_id);
                tracing::error!(%stream_id, transport = "TCP-PASSIVE", %reason, "主动连接后媒体未就绪");
                let _ = zlm_client.close_rtp_server(&stream_id).await;
                let _ = sip.send_session_bye_by_call_id(&call_id).await;
                return Json(ApiResult::error(format!(
                    "TCP-PASSIVE 媒体未就绪（节点 {}:{}, 流 {}, 请求 play/start）：{reason}",
                    zlm_client.ip, zlm_client.http_port, stream_id
                )));
            }

            // 复用统一构造器：FLV 后缀 .live.flv、hls 仅在真的有源时给出
            let mut payload = play_urls_json(
                zlm_client,
                &stream_id,
                &device_id,
                &channel_id,
                channel.has_audio.unwrap_or(false),
                &ssrc,
                "TCP-PASSIVE",
            )
            .await;
            payload["playUrl"] =
                serde_json::json!(format!("rtsp://{}:554/rtp/{}", zlm_client.ip, stream_id));
            // TCP-PASSIVE 分支同样是"点播成功"，照样刷新缩略图
            crate::handlers::device_query::spawn_snapshot_capture(
                state.clone(),
                device_id.clone(),
                channel_id.clone(),
            );
            return Json(ApiResult::success(payload));
        }

        match sip
            .send_play_invite_and_wait_media(
                &device_id,
                &channel_id,
                rtp_server.port,
                &stream_id,
                Some(&ssrc),
                15,
                &transport_mode,
            )
            .await
        {
            Ok((_call_id, _zlm_stream_id, invite_resp)) => {
                tracing::info!(
                    "SIP INVITE + ZLM media ready for {}/{}",
                    device_id,
                    channel_id
                );

                // send_play_invite_and_wait_media 已确认 ZLM 收到媒体；端口差异
                // 只作为设备行为诊断，不能再让 ZLM 主动连接设备。
                if let Some(device_port) =
                    crate::sip::gb28181::sdp_builder::media_ready_sdp_port_mismatch(
                        invite_resp.as_ref().and_then(|r| r.body.as_deref()),
                        rtp_server.port,
                    )
                {
                    tracing::info!(
                        %device_id, %channel_id, sdp_media_port = device_port,
                        zlm_rtp_port = rtp_server.port, reason = "media_already_ready",
                        "设备 SDP 端口与 ZLM 收流端口不同，继续使用已就绪媒体"
                    );
                }

                // 构建播放地址返回给前端
                let stream_url = format!("rtp/{}", stream_id);
                // 这里 zlm_client 中尚未获取自身的配置公网 IP/Port
                // 因为播放接口通常提供各个协议的地址，我们可以用 127.0.0.1 或者 media server 配置地址
                let media_ip = zlm_client.ip.clone();
                let http_port = zlm_client.http_port;
                // 注意这里假设了几个默认端口（如果在配置里解析过可以替换），这里为了快速回掉先用通配协议配置

                let _ = (media_ip, http_port, stream_url);
                // 点播成功 → 后台抓一帧存成该通道的缩略图（覆盖上一张）。
                // 不阻塞本次响应；失败只记日志，不影响播放。
                crate::handlers::device_query::spawn_snapshot_capture(
                    state.clone(),
                    device_id.clone(),
                    channel_id.clone(),
                );
                // 与其它成功分支共用同一份 URL（FLV 后缀 .live.flv、hls 需探测）
                return Json(ApiResult::success(
                    play_urls_json(
                        zlm_client,
                        &stream_id,
                        &device_id,
                        &channel_id,
                        channel.has_audio.unwrap_or(false),
                        &ssrc,
                        &transport_mode,
                    )
                    .await,
                ));
            }
            Err(e) => {
                tracing::error!("SIP INVITE or media wait failed: {}", e);
                // 清理已开启的 RTP 端口
                let _ = zlm_client.close_rtp_server(&stream_id).await;
                // SIP 层已按本次 Call-ID 清理；拒绝或超时的 INVITE 没有可用对话。
                return Json(ApiResult::error(play_sip_error(zlm_client, &stream_id, &e)));
            }
        }
    }

    Json(ApiResult::error("未配置 ZLM 媒体节点，无法发起点播"))
}

async fn cleanup_live_media(
    client: Option<&crate::zlm::ZlmClient>,
    stream_id: &str,
) -> serde_json::Value {
    let Some(client) = client else {
        return serde_json::json!({"rtp": "unavailable", "streams": "unavailable"});
    };
    let rtp = if client
        .close_rtp_server_eventually(stream_id, None, crate::zlm::cleanup_queue::AFTER_BYE)
        .await
        .is_ok()
    {
        "accepted"
    } else {
        "failed"
    };
    let streams = if client
        .close_streams(None, Some("rtp"), Some(stream_id), true)
        .await
        .is_ok()
    {
        "accepted"
    } else {
        "failed"
    };
    if rtp == "failed" || streams == "failed" {
        tracing::warn!(node = %client.ip, port = client.http_port, stream = %stream_id, rtp, streams, "ZLM 清理请求失败");
    }
    serde_json::json!({"rtp": rtp, "streams": streams})
}

/// GET /api/play/stop/{device_id}/{channel_id}
///
/// 停止一路实时点播：关 ZLM 收流端口 + 发 SIP BYE。
#[utoipa::path(
    get,
    path = "/api/play/stop/{device_id}/{channel_id}",
    tag = "live",
    operation_id = "play_stop",
    params(
        ("device_id" = String, Path, description = "设备国标编号（20 位）"),
        ("channel_id" = String, Path, description = "通道国标编号（20 位）"),
    ),
    responses(
        (status = 200, description = "成功表示 SIP BYE 已发送；mediaCleanup 分别报告 ZLM 清理请求状态，accepted 不表示流此前存在",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"callId":"abc-123","mediaCleanup":{"rtp":"accepted","streams":"accepted"}}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn play_stop(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!("Stop play: device={}, channel={}", device_id, channel_id);

    let sip_server = match &state.sip_server {
        Some(s) => s.clone(),
        None => return Json(ApiResult::error("SIP server not available")),
    };

    let stream_id = format!("{}_{}", device_id, channel_id);
    let _live_guard = sip_server.live_stream_lock(&stream_id).lock().await;
    sip_server
        .stream_reconnect_manager()
        .mark_manual_stop(&stream_id);

    // 各项只表示 ZLM 是否接受请求，不推断流是否曾存在。
    let media_cleanup = cleanup_live_media(state.zlm_client.as_deref(), &stream_id).await;

    // 2. 发送 SIP BYE 挂断设备的推流（使用 InviteSession 中的 Call-ID）
    // Phase 3.1: 删除 talk BYE fallback —— live 与 talk 是不同 session，
    // talk BYE 走错语义；live 路径 3.1 保证 InviteSession 一定存在。
    let sip = &*sip_server;
    match sip
        .send_session_bye_by_type(
            &device_id,
            &channel_id,
            crate::sip::gb28181::invite_session::StreamType::Play,
        )
        .await
    {
        Ok(call_id) => {
            tracing::info!(
                "Session BYE sent for stream {} call_id={}",
                stream_id,
                call_id
            );
            // 返回 call_id 给调用方以便排查
            return Json(ApiResult::success(
                serde_json::json!({"callId": call_id, "mediaCleanup": media_cleanup}),
            ));
        }
        Err(e) => {
            tracing::warn!("Failed to send session BYE for stream {}: {}", stream_id, e);
            return Json(ApiResult::error(format!(
                "ZLM 清理已尝试，但设备 BYE 未发送：{e}"
            )));
        }
    }
}

/// GET /api/play/broadcast/{device_id}/{channel_id}
///
/// 发起国标语音广播：SIP INVITE + BroadcastManager（与 talk 互不共享）。
#[utoipa::path(
    get,
    path = "/api/play/broadcast/{device_id}/{channel_id}",
    tag = "live",
    operation_id = "play_broadcast_start",
    params(
        ("device_id" = String, Path, description = "设备国标编号（20 位）"),
        ("channel_id" = String, Path, description = "通道国标编号（20 位）"),
    ),
    responses(
        (status = 200, description = "广播 INVITE 已发送",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"deviceId":"dev","channelId":"ch","callId":"bc-1","message":"Broadcast started"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn broadcast_start(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!(
        "Broadcast start: device={}, channel={}",
        device_id,
        channel_id
    );

    let device = match db_device::get_device_by_device_id(&state.pool, &device_id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            return Json(ApiResult::error("Device not found"));
        }
        Err(e) => {
            tracing::error!("Failed to query device: {}", e);
            return Json(ApiResult::error("Database error"));
        }
    };

    if !device.on_line.unwrap_or(false) {
        return Json(ApiResult::error("Device is offline"));
    }

    let sip_server = match &state.sip_server {
        Some(s) => s.clone(),
        None => {
            return Json(ApiResult::error("SIP server not available"));
        }
    };

    let sip = &*sip_server;
    // Phase 3.5: broadcast 走独立 BroadcastManager，不再共享 talk_invite
    match sip.send_broadcast_invite(&device_id, &channel_id).await {
        Ok(call_id) => {
            tracing::info!(
                "Broadcast INVITE sent to {}/{} call_id={}",
                device_id,
                channel_id,
                call_id
            );
            Json(ApiResult::success(serde_json::json!({
                "deviceId": device_id,
                "channelId": channel_id,
                "callId": call_id,
                "message": "Broadcast started"
            })))
        }
        Err(e) => {
            tracing::error!("Failed to send broadcast INVITE: {}", e);
            Json(ApiResult::error(format!("SIP error: {}", e)))
        }
    }
}

/// GET /api/play/broadcast/stop/{device_id}/{channel_id}
///
/// 结束一路语音广播：SIP BYE。
#[utoipa::path(
    get,
    path = "/api/play/broadcast/stop/{device_id}/{channel_id}",
    tag = "live",
    operation_id = "play_broadcast_stop",
    params(
        ("device_id" = String, Path, description = "设备国标编号（20 位）"),
        ("channel_id" = String, Path, description = "通道国标编号（20 位）"),
    ),
    responses(
        (status = 200, description = "广播 BYE 已发送",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"deviceId":"dev","channelId":"ch","message":"Broadcast stopped"}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn broadcast_stop(
    State(state): State<AppState>,
    Path((device_id, channel_id)): Path<(String, String)>,
) -> Json<ApiResult<serde_json::Value>> {
    tracing::info!(
        "Broadcast stop: device={}, channel={}",
        device_id,
        channel_id
    );

    let sip_server = match &state.sip_server {
        Some(s) => s.clone(),
        None => {
            return Json(ApiResult::error("SIP server not available"));
        }
    };

    let sip = &*sip_server;
    // Phase 3.5: broadcast BYE 走 BroadcastManager，与 talk 互不影响
    match sip.send_broadcast_bye(&device_id, &channel_id).await {
        Ok(_) => {
            tracing::info!("Broadcast BYE sent to {}/{}", device_id, channel_id);
            Json(ApiResult::success(serde_json::json!({
                "deviceId": device_id,
                "channelId": channel_id,
                "message": "Broadcast stopped"
            })))
        }
        Err(e) => {
            tracing::error!("Failed to send broadcast BYE: {}", e);
            Json(ApiResult::error(format!("SIP error: {}", e)))
        }
    }
}

// ---------------------------------------------------------------------------
// C6: 分享鉴权 token
// ---------------------------------------------------------------------------

use serde::Deserialize;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Deserialize, IntoParams)]
pub struct ShareCreateQuery {
    /// 设备国标 ID（参数名 `deviceId`）
    #[serde(alias = "deviceId")]
    pub device_id: Option<String>,
    /// 通道国标 ID（参数名 `channelId`）
    #[serde(alias = "channelId")]
    pub channel_id: Option<String>,
    /// 有效期（秒，60 … 86400；缺省 3600）
    pub ttl: Option<i64>,
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 新令牌：`share_` + 128 位随机数的十六进制。
///
/// 此前是「过期时刻（十六进制）+ 32 位随机数」：随机位太少，过期时刻还直接
/// 写在令牌里。令牌是免登录播放的唯一凭据，得按凭据的强度来生成。
fn new_share_token() -> String {
    let bytes: [u8; 16] = rand::random();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("share_{hex}")
}

fn invalid_share_token() -> Json<ApiResult<serde_json::Value>> {
    Json(ApiResult::error("Invalid or expired token"))
}

/// 兑换令牌：从 `gb_play_share` 取仍然有效的那一行。
async fn redeem_share_token(
    state: &AppState,
    token: Option<&str>,
) -> Result<crate::db::share_token::ShareTokenRow, Json<ApiResult<serde_json::Value>>> {
    let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) else {
        return Err(Json(ApiResult::error("token required")));
    };
    crate::db::share_token::find_valid(&state.pool, token, unix_now())
        .await
        .map_err(|error| {
            tracing::error!("读取分享令牌失败: {}", error);
            Json(ApiResult::error("Token store unavailable"))
        })?
        .ok_or_else(invalid_share_token)
}

/// GET /api/play/share?deviceId=...&channelId=...&ttl=3600
///
/// 生成短期分享令牌（默认 1 小时，60 秒 … 24 小时）并落库（`gb_play_share`）：
/// 重启不丢，多实例共认。落地页（`/#/share?token=`）凭它调用
/// [`play_share_info`] / [`play_share_start`] / [`play_share_stop`]。
///
/// **公开端点**（`api_public`）：创建不要求登录（B53 的决定）。
#[utoipa::path(
    get,
    path = "/api/play/share",
    tag = "live",
    operation_id = "play_share_create",
    params(ShareCreateQuery),
    responses(
        (status = 200, description = "分享令牌已生成",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"token":"share_0123456789abcdef0123456789abcdef","deviceId":"34020000001320000001","channelId":"34020000001310000001","expiresAt":1700000000,"ttl":3600}})),
    ),
)]
pub async fn play_share_create(
    State(state): State<AppState>,
    Query(q): Query<ShareCreateQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let device_id = q.device_id.unwrap_or_default();
    let channel_id = q.channel_id.unwrap_or_default();
    if device_id.is_empty() || channel_id.is_empty() {
        return Json(ApiResult::error("deviceId and channelId required"));
    }
    let ttl = q.ttl.unwrap_or(3600).clamp(60, 86400); // 1 min - 24 h
    let now = unix_now();
    let expires_at = now + ttl;
    let token = new_share_token();

    // 落库失败就不发令牌：一张只在某个进程里有效的令牌，不如明确告诉调用方没生成
    if let Err(error) = crate::db::share_token::insert(
        &state.pool,
        &token,
        &device_id,
        &channel_id,
        expires_at,
        now,
    )
    .await
    {
        tracing::error!("分享令牌写入失败 {device_id}/{channel_id}: {}", error);
        return Json(ApiResult::error("分享令牌写入失败"));
    }
    // 过期的行每次生成时顺手清掉（表很小，不值得单开一个后台任务）
    if let Err(error) = crate::db::share_token::delete_expired(&state.pool, now).await {
        tracing::warn!("清理过期分享令牌失败: {}", error);
    }

    Json(ApiResult::success(serde_json::json!({
        "token": token,
        "deviceId": device_id,
        "channelId": channel_id,
        "expiresAt": expires_at,
        "ttl": ttl,
    })))
}

/// GET /api/play/share/info?token=...
///
/// 校验令牌，返回它指向的设备 / 通道与过期时刻（库里查得到名称时一并带上）。
/// **公开端点**（`api_public`）；令牌无效或已过期回业务错误。
#[utoipa::path(
    get,
    path = "/api/play/share/info",
    tag = "live",
    operation_id = "play_share_info",
    params(
        ("token" = Option<String>, Query, description = "分享令牌（`/api/play/share` 生成）"),
    ),
    responses(
        (status = 200, description = "令牌有效，返回目标通道",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"deviceId":"34020000001320000001","channelId":"34020000001310000001","expiresAt":1700000000,"channelName":"东门","deviceName":"NVR-1"}})),
        (status = 400, description = "缺少 token"),
        (status = 401, description = "token 无效或已过期"),
    ),
)]
pub async fn play_share_info(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<ApiResult<serde_json::Value>> {
    let row = match redeem_share_token(&state, q.get("token").map(String::as_str)).await {
        Ok(row) => row,
        Err(response) => return response,
    };
    let channel = db_device::get_channel_by_device_and_channel_id(
        &state.pool,
        &row.device_id,
        &row.channel_id,
    )
    .await
    .ok()
    .flatten();
    let device = db_device::get_device_by_device_id(&state.pool, &row.device_id)
        .await
        .ok()
        .flatten();
    Json(ApiResult::success(serde_json::json!({
        "deviceId": row.device_id,
        "channelId": row.channel_id,
        "expiresAt": row.expires_at,
        "channelName": channel.and_then(|c| c.name),
        "deviceName": device.and_then(|d| d.name),
    })))
}

/// GET /api/play/share/start?token=...
///
/// 凭分享令牌拉起实时点播（不需要登录）。返回与 [`play_start`] 完全相同的播放地址。
///
/// 此前这个接口只回一段写死的 JSON（`ssrc` 固定是 `0100000001`），既不发 INVITE
/// 也没有播放地址 —— 接口在，功能是零。
#[utoipa::path(
    get,
    path = "/api/play/share/start",
    tag = "live",
    operation_id = "play_share_start",
    params(
        ("token" = Option<String>, Query, description = "分享令牌"),
    ),
    responses(
        (status = 200, description = "播放已建立，返回与 `/api/play/start` 相同的地址",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"app":"rtp","stream":"34020000001320000001_34020000001310000001","playUrl":"rtsp://1.2.3.4:554/rtp/34020000001320000001_34020000001310000001","flvUrl":"http://1.2.3.4:8080/rtp/34020000001320000001_34020000001310000001/34020000001320000001_34020000001310000001.live.flv"}})),
        (status = 400, description = "缺少 token"),
        (status = 401, description = "token 无效或已过期"),
    ),
)]
pub async fn play_share_start(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<ApiResult<serde_json::Value>> {
    let row = match redeem_share_token(&state, q.get("token").map(String::as_str)).await {
        Ok(row) => row,
        Err(response) => return response,
    };
    tracing::info!(
        "Share play: device={}, channel={}",
        row.device_id,
        row.channel_id
    );
    play_start(State(state), Path((row.device_id, row.channel_id))).await
}

/// GET /api/play/share/stop?token=...
///
/// 凭分享令牌停止由 [`play_share_start`] 拉起的点播（关收流端口 + SIP BYE），
/// 返回与 [`play_stop`] 相同。**公开端点**（`api_public`）。
#[utoipa::path(
    get,
    path = "/api/play/share/stop",
    tag = "live",
    operation_id = "play_share_stop",
    params(
        ("token" = Option<String>, Query, description = "分享令牌"),
    ),
    responses(
        (status = 200, description = "已停止",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"callId":"abc-123","mediaCleanup":{"rtp":"accepted","streams":"accepted"}}})),
        (status = 400, description = "缺少 token"),
        (status = 401, description = "token 无效或已过期"),
    ),
)]
pub async fn play_share_stop(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<ApiResult<serde_json::Value>> {
    let row = match redeem_share_token(&state, q.get("token").map(String::as_str)).await {
        Ok(row) => row,
        Err(response) => return response,
    };
    play_stop(State(state), Path((row.device_id, row.channel_id))).await
}

#[cfg(test)]
mod share_token_tests {
    use super::*;

    const DEV: &str = "34020000001320000001";
    const CH: &str = "34020000001310000001";

    async fn state() -> AppState {
        let state = crate::test_support::app_state().await;
        crate::db::share_token::ensure_table(&state.pool)
            .await
            .unwrap();
        if let crate::db::Pool::Sqlite(pool) = &state.pool {
            sqlx::query("DELETE FROM gb_play_share")
                .execute(pool)
                .await
                .unwrap();
            // 通道有名字时 info 把名字带出来，落地页才有可读的标题
            sqlx::query(
                "INSERT INTO gb_device_channel (device_id, gb_device_id, name, create_time, update_time, data_type, data_device_id) \
                 VALUES (?, ?, '东门', '2026', '2026', 0, 0)",
            )
            .bind(DEV)
            .bind(CH)
            .execute(pool)
            .await
            .unwrap();
        }
        state
    }

    async fn create(state: &AppState, ttl: Option<i64>) -> (String, serde_json::Value) {
        let response = play_share_create(
            State(state.clone()),
            Query(ShareCreateQuery {
                device_id: Some(DEV.into()),
                channel_id: Some(CH.into()),
                ttl,
            }),
        )
        .await
        .0;
        assert_eq!(response.code, 0, "{}", response.msg);
        let data = response.data.unwrap();
        (data["token"].as_str().unwrap().to_string(), data)
    }

    async fn info(state: &AppState, token: Option<&str>) -> ApiResult<serde_json::Value> {
        let query = HashMap::from([("token".to_string(), token.unwrap_or_default().to_string())]);
        play_share_info(State(state.clone()), Query(query)).await.0
    }

    /// **回归**：令牌此前只存在进程内存里。现在落在表里，`info` 凭令牌取回
    /// 设备、通道与名称。
    #[tokio::test]
    async fn a_created_token_is_stored_and_resolves_to_its_channel() {
        let state = state().await;
        let before = unix_now();
        let (token, data) = create(&state, Some(600)).await;
        assert!(token.starts_with("share_"), "{token}");
        assert_eq!(token.len(), "share_".len() + 32, "128 位随机数的十六进制");
        assert_eq!(data["deviceId"], DEV);
        assert_eq!(data["channelId"], CH);
        assert_eq!(data["ttl"], 600);
        let expires_at = data["expiresAt"].as_i64().unwrap();
        assert!((before + 600..=unix_now() + 600).contains(&expires_at));

        let stored = crate::db::share_token::find_valid(&state.pool, &token, unix_now())
            .await
            .unwrap()
            .expect("令牌已落库");
        assert_eq!(
            (stored.device_id.as_str(), stored.channel_id.as_str()),
            (DEV, CH)
        );

        let info = info(&state, Some(&token)).await;
        assert_eq!(info.code, 0);
        let info = info.data.unwrap();
        assert_eq!(info["deviceId"], DEV);
        assert_eq!(info["channelId"], CH);
        assert_eq!(info["channelName"], "东门");
        assert_eq!(info["expiresAt"], expires_at);
    }

    /// 两次生成的令牌不同；有效期夹在 60 秒 … 24 小时。
    #[tokio::test]
    async fn tokens_are_unique_and_the_ttl_is_clamped() {
        let state = state().await;
        let (first, short) = create(&state, Some(1)).await;
        let (second, long) = create(&state, Some(i64::MAX)).await;
        let (_, default) = create(&state, None).await;
        assert_ne!(first, second);
        assert_eq!(
            (
                short["ttl"].as_i64(),
                long["ttl"].as_i64(),
                default["ttl"].as_i64()
            ),
            (Some(60), Some(86400), Some(3600))
        );
    }

    /// 无效、过期、缺失的令牌一律回业务错误，不泄露它指向谁。
    #[tokio::test]
    async fn invalid_or_expired_tokens_are_refused() {
        let state = state().await;
        for bad in ["", "  ", "share_nope"] {
            let info = info(&state, Some(bad)).await;
            assert_ne!(info.code, 0, "{bad:?}");
            assert!(info.data.is_none());
        }
        let missing = info(&state, None).await;
        assert_ne!(missing.code, 0);

        let stale = "share_stale";
        crate::db::share_token::insert(&state.pool, stale, DEV, CH, unix_now() - 1, 0)
            .await
            .unwrap();
        assert_ne!(info(&state, Some(stale)).await.code, 0);
        // 下一次生成时把过期的行清掉
        create(&state, Some(60)).await;
        let remaining = crate::db::share_token::find_valid(&state.pool, stale, 0)
            .await
            .unwrap();
        assert!(remaining.is_none(), "过期行已被清理");
    }

    /// `share/start` 与 `share/stop` 只是把令牌换成设备 / 通道后转给 `play_start` /
    /// `play_stop`。这里没有 SIP 服务，于是拿到的是那两个接口自己的错误；
    /// 真正起流与停止由端到端用例（真实后端 + SIP Mock + 真实 ZLM）验证。
    #[tokio::test]
    async fn start_and_stop_delegate_to_the_play_handlers() {
        let mut state = state().await;
        state.sip_server = None;
        let (token, _) = create(&state, Some(60)).await;
        let query = HashMap::from([("token".to_string(), token.clone())]);

        let started = play_share_start(State(state.clone()), Query(query.clone()))
            .await
            .0;
        assert_ne!(started.code, 0, "没有 SIP 服务时起不了流");
        assert!(started.data.is_none(), "不再是那段写死的 JSON");
        let stopped = play_share_stop(State(state.clone()), Query(query.clone()))
            .await
            .0;
        assert_ne!(stopped.code, 0);

        let mut bogus = HashMap::new();
        bogus.insert("token".to_string(), "share_nope".to_string());
        let refused = play_share_start(State(state.clone()), Query(bogus.clone()))
            .await
            .0;
        assert_eq!(refused.msg, "Invalid or expired token");
        assert_eq!(
            play_share_stop(State(state), Query(bogus)).await.0.msg,
            "Invalid or expired token"
        );
    }

    /// 创建缺参数时不落库。
    #[tokio::test]
    async fn creating_without_a_channel_is_refused() {
        let state = state().await;
        let response = play_share_create(
            State(state.clone()),
            Query(ShareCreateQuery {
                device_id: Some(DEV.into()),
                channel_id: None,
                ttl: None,
            }),
        )
        .await
        .0;
        assert_ne!(response.code, 0);
        assert_eq!(
            crate::db::share_token::delete_expired(&state.pool, i64::MAX)
                .await
                .unwrap(),
            0,
            "表里没有行"
        );
    }
}

#[cfg(test)]
mod passive_media_tests {
    use super::*;

    #[tokio::test]
    async fn passive_connect_requires_media_registration() {
        let manager = crate::sip::gb28181::media_waiter::MediaWaiterManager::new();
        let (_, rx) = manager.register("passive-timeout", "stream-a", "rtp", 15);
        let reason = wait_for_passive_media(rx, "stream-a", std::time::Duration::from_millis(10))
            .await
            .unwrap_err();
        assert!(reason.contains("media timeout"));
        assert!(manager.cancel_by_call_id("passive-timeout"));
        assert_eq!(manager.active_count(), 0);

        let (_, rx) = manager.register("passive-ready", "stream-a", "rtp", 15);
        assert!(manager.resolve_by_stream("stream-a", "rtp"));
        wait_for_passive_media(rx, "stream-a", std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(manager.active_count(), 0);
    }
}

#[cfg(test)]
mod live_audio_tests {
    #[tokio::test]
    async fn cancelled_started_live_sends_bye_and_closes_rtp() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::sync::{Notify, Semaphore};

        let checking_media = Arc::new(Notify::new());
        let resume = Arc::new(Semaphore::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let (entered, gate, close_count) = (checking_media.clone(), resume.clone(), closed.clone());
        let router = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":0,"port":30001}))
                }),
            )
            .route(
                "/index/api/getMediaList",
                axum::routing::get(move || {
                    let (entered, gate) = (entered.clone(), gate.clone());
                    async move {
                        entered.notify_one();
                        let permit = gate.acquire().await.unwrap();
                        permit.forget();
                        axum::Json(serde_json::json!({"code":0,"data":[]}))
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move || {
                    let count = close_count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code":0,"hit":1}))
                    }
                }),
            )
            .route(
                "/index/api/close_streams",
                axum::routing::get(|| async {
                    axum::Json(
                        serde_json::json!({"code":0,"data":{"count_hit":1,"count_closed":1}}),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let crate::db::Pool::Sqlite(pool) = &state.pool else {
            panic!("expected SQLite")
        };
        sqlx::query("INSERT INTO gb_device (device_id,on_line) VALUES ('device',1)")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO gb_device_channel (device_id,gb_device_id,name,create_time,update_time,data_type,data_device_id) VALUES ('device','channel','camera','2026','2026',0,0)").execute(pool).await.unwrap();
        let remote = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        *sip.socket().write().await = Some(Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        ));
        sip.device_manager()
            .register("device", remote.local_addr().unwrap())
            .await;
        let server = sip.clone();
        let sip_task = tokio::spawn(async move {
            let _ = server.run().await;
        });
        state.sip_server = Some(sip.clone());
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "secret",
        )));
        let operation = tokio::spawn(super::play_start(
            axum::extract::State(state),
            axum::extract::Path(("device".into(), "channel".into())),
        ));
        let mut buf = [0u8; 8192];
        let (n, peer) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            remote.recv_from(&mut buf),
        )
        .await
        .unwrap()
        .unwrap();
        let invite =
            crate::sip::core::Parser::parse_request(std::str::from_utf8(&buf[..n]).unwrap())
                .unwrap();
        let answer = format!("SIP/2.0 200 OK\r\nVia: {}\r\nFrom: {}\r\nTo: {};tag=device\r\nCall-ID: {}\r\nCSeq: {}\r\nContact: <sip:channel@{}>\r\nContent-Length: 0\r\n\r\n", invite.header("via").unwrap(), invite.header("from").unwrap(), invite.header("to").unwrap(), invite.header("call-id").unwrap(), invite.header("cseq").unwrap(), remote.local_addr().unwrap());
        remote.send_to(answer.as_bytes(), peer).await.unwrap();
        assert!(
            sip.notify_media_ready_by_stream("device_channel", "rtp")
                .await
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), checking_media.notified())
            .await
            .unwrap();
        operation.abort();
        resume.add_permits(2);
        let bye = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let (n, _) = remote.recv_from(&mut buf).await.unwrap();
                let message = std::str::from_utf8(&buf[..n]).unwrap();
                if message.starts_with("BYE ") {
                    break message.to_string();
                }
            }
        })
        .await
        .expect("cancelled live did not send BYE");
        assert!(bye.contains(invite.header("call-id").unwrap()));
        assert!(closed.load(Ordering::SeqCst) > 0, "RTP was not closed");
        sip_task.abort();
        web.abort();
    }

    #[tokio::test]
    async fn cancelled_live_start_finishes_allocated_port_cleanup() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::sync::Notify;

        let entered = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let closed = Arc::new(AtomicUsize::new(0));
        let (open_entered, open_proceed, close_count) =
            (entered.clone(), proceed.clone(), closed.clone());
        let router = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(move || {
                    let (entered, proceed) = (open_entered.clone(), open_proceed.clone());
                    async move {
                        entered.notify_one();
                        proceed.notified().await;
                        axum::Json(serde_json::json!({"code":0,"port":30001}))
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move || {
                    let count = close_count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code":0,"hit":1}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let crate::db::Pool::Sqlite(pool) = &state.pool else {
            panic!("expected SQLite")
        };
        sqlx::query("INSERT INTO gb_device (device_id,on_line) VALUES ('device',1)")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO gb_device_channel (device_id,gb_device_id,name,create_time,update_time,data_type,data_device_id) VALUES ('device','channel','camera','2026','2026',0,0)").execute(pool).await.unwrap();
        state.sip_server = Some(Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        )));
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "secret",
        )));
        let operation = tokio::spawn(super::play_start(
            axum::extract::State(state),
            axum::extract::Path(("device".into(), "channel".into())),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
            .await
            .unwrap();
        operation.abort();
        proceed.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while closed.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled start leaked RTP allocation");
        web.abort();
    }

    #[tokio::test]
    async fn existing_rtp_requires_matching_dialog_and_query_failures_do_not_close_it() {
        use crate::sip::gb28181::invite_session::{InviteSession, InviteSessionStatus, StreamType};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let query_state = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        let blocked = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let query_flag = query_state.clone();
        let close_count = closes.clone();
        let (query_blocked, query_resume) = (blocked.clone(), resume.clone());
        let router = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":-300,"msg":"This stream already exists"}))
                }),
            )
            .route(
                "/index/api/getRtpInfo",
                axum::routing::get(move || {
                    let flag = query_flag.clone();
                    let (blocked, resume) = (query_blocked.clone(), query_resume.clone());
                    async move {
                        if flag.load(Ordering::SeqCst) == 3 {
                            blocked.notify_one();
                            resume.notified().await;
                        }
                        if flag.load(Ordering::SeqCst) == 0 {
                            (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                axum::Json(serde_json::json!({})),
                            )
                        } else if flag.load(Ordering::SeqCst) == 1 {
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({"code":0,"exist":false})),
                            )
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(
                                    serde_json::json!({"code":0,"exist":true,"local_port":30000}),
                                ),
                            )
                        }
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move || {
                    let count = close_count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code":0,"hit":1}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut state = crate::test_support::app_state().await;
        let crate::db::Pool::Sqlite(pool) = &state.pool else {
            panic!("expected SQLite")
        };
        sqlx::query("INSERT INTO gb_device (device_id,on_line) VALUES ('device',1)")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO gb_device_channel (device_id,gb_device_id,name,create_time,update_time,data_type,data_device_id) VALUES ('device','channel','camera','2026','2026',0,0)").execute(pool).await.unwrap();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let mut session = InviteSession::new(
            "call",
            "device",
            "channel",
            StreamType::Play,
            "127.0.0.1:5060".parse().unwrap(),
        );
        session.set_zlm_stream("device_channel", "rtp");
        session.status = InviteSessionStatus::Active;
        sip.invite_session_manager().create(session).await;
        state.sip_server = Some(sip.clone());
        state.zlm_client = Some(Arc::new(crate::zlm::ZlmClient::new(
            "127.0.0.1",
            port,
            "secret",
        )));
        let result = super::play_start(
            axum::extract::State(state.clone()),
            axum::extract::Path(("device".into(), "channel".into())),
        )
        .await
        .0;
        assert_ne!(result.code, 0);
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "query failure must preserve active RTP"
        );
        query_state.store(1, Ordering::SeqCst);
        let result = super::play_start(
            axum::extract::State(state.clone()),
            axum::extract::Path(("device".into(), "channel".into())),
        )
        .await
        .0;
        assert_ne!(
            result.code, 0,
            "active dialog without media must not be replaced"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 0);
        query_state.store(2, Ordering::SeqCst);
        let result = super::play_start(
            axum::extract::State(state.clone()),
            axum::extract::Path(("device".into(), "channel".into())),
        )
        .await
        .0;
        assert_eq!(result.code, 0, "active dialog with RTP should be reused");
        assert_eq!(closes.load(Ordering::SeqCst), 0);
        query_state.store(3, Ordering::SeqCst);
        let cancelled = tokio::spawn(super::play_start(
            axum::extract::State(state.clone()),
            axum::extract::Path(("device".into(), "channel".into())),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), blocked.notified())
            .await
            .unwrap();
        cancelled.abort();
        resume.notify_one();
        let _guard = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            sip.live_stream_lock("device_channel").lock(),
        )
        .await
        .expect("cancelled reused stream request did not finish");
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "cancelled viewer closed a reused stream"
        );
        drop(_guard);
        query_state.store(2, Ordering::SeqCst);
        sip.invite_session_manager()
            .update_status("call", InviteSessionStatus::Terminated)
            .await;
        std::sync::Arc::make_mut(&mut state.config)
            .cluster
            .single_node_mode = false;
        let result = super::play_start(
            axum::extract::State(state.clone()),
            axum::extract::Path(("device".into(), "channel".into())),
        )
        .await
        .0;
        assert_ne!(
            result.code, 0,
            "unknown cluster ownership must not be reused"
        );
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "another node may own the RTP server"
        );
        std::sync::Arc::make_mut(&mut state.config)
            .cluster
            .single_node_mode = true;
        let result = super::play_start(
            axum::extract::State(state),
            axum::extract::Path(("device".into(), "channel".into())),
        )
        .await
        .0;
        assert_ne!(
            result.code, 0,
            "stale RTP must not be reported as a live session"
        );
        assert_eq!(
            closes.load(Ordering::SeqCst),
            1,
            "stale RTP should be cleaned before opening again"
        );
        web.abort();
    }

    #[test]
    fn ready_zlm_audio_track_overrides_catalog_flag() {
        let tracks: Vec<crate::zlm::TrackInfo> = serde_json::from_value(serde_json::json!([
            {"codec_id":0,"codec_id_name":"CodecH264","codec_type":0,"ready":true},
            {"codec_id":10,"codec_id_name":"CodecG711A","codec_type":1,"ready":true}
        ]))
        .unwrap();
        assert_eq!(super::media_audio_from_tracks(&tracks), Some(true));
        assert_eq!(super::media_audio_from_tracks(&[]), None);
        let video_only: Vec<crate::zlm::TrackInfo> = serde_json::from_value(serde_json::json!([
            {"codec_id":0,"codec_id_name":"CodecH264","codec_type":0,"ready":true},
            {"codec_id":10,"codec_id_name":"CodecG711A","codec_type":1,"ready":false}
        ]))
        .unwrap();
        assert_eq!(super::media_audio_from_tracks(&video_only), Some(false));
    }
}

/// `POST /api/play/convertStop/{key}`
///
/// 停止并删除一个 ffmpeg 转码/转推源：`key` 是 `addFFmpegSource` 返回的键。
/// 此前该端点未挂载，转码流停止时 ZLM 会一直重试拉流。
#[utoipa::path(
    post,
    path = "/api/play/convertStop/{key}",
    tag = "live",
    operation_id = "play_convert_stop",
    params(
        ("key" = String, Path, description = "ffmpeg 源 key（addFFmpegSource 返回）"),
        ConvertStopQuery,
    ),
    responses(
        (status = 200, description = "已删除 ffmpeg 源",
         body = ApiResult<serde_json::Value>,
         example = json!({"code":0,"msg":"成功","data":{"key":"key-1","mediaServerId":"zlm-1","deleted":true}})),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn play_convert_stop(
    State(state): State<AppState>,
    axum::extract::Path(key): axum::extract::Path<String>,
    Query(q): Query<ConvertStopQuery>,
) -> Json<ApiResult<serde_json::Value>> {
    let media_server_id = q.media_server_id.clone().unwrap_or_default();
    // 接口要求显式给 mediaServerId；缺省时按"所有节点都试一遍"更实用，
    // 但要在响应里说清楚是哪个节点删掉的。
    let clients: Vec<(String, std::sync::Arc<crate::zlm::ZlmClient>)> =
        if media_server_id.is_empty() {
            state
                .zlm_clients
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        } else {
            match state.zlm_clients.get(&media_server_id) {
                Some(c) => vec![(media_server_id.clone(), c.clone())],
                None => return Json(ApiResult::error(format!("流媒体不存在: {media_server_id}"))),
            }
        };
    if clients.is_empty() {
        return Json(ApiResult::error("没有可用的流媒体节点"));
    }

    let mut errors = Vec::new();
    for (id, client) in &clients {
        match client.del_ffmpeg_source(&key).await {
            Ok(_) => {
                tracing::info!("convertStop: 已删除 ffmpeg 源 key={} node={}", key, id);
                return Json(ApiResult::success(serde_json::json!({
                    "key": key,
                    "mediaServerId": id,
                    "deleted": true,
                })));
            }
            Err(e) => {
                tracing::warn!("convertStop: 节点 {} 删除失败: {}", id, e);
                errors.push(format!("{id}: {e}"));
            }
        }
    }
    Json(ApiResult::error(format!(
        "删除 ffmpeg 源失败: {}",
        errors.join("; ")
    )))
}

#[derive(Debug, Default, serde::Deserialize, IntoParams)]
pub struct ConvertStopQuery {
    /// 目标 ZLM 节点 ID；缺省时尝试所有节点
    #[serde(alias = "mediaServerId")]
    pub media_server_id: Option<String>,
}
