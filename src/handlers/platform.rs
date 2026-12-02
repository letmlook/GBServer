//! 级联平台 /api/platform，对应前端 platform.js

use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::db::platform as platform_db;
use crate::db::platform_channel;
use crate::db::{device as db_device, Platform};
use crate::error::{AppError, ErrorCode};
use crate::extract::JsonOrEnvelope;
/// 校验级联平台的信令端口。
///
/// 上限 65535 是硬约束。此前**入库不校验、发包处用 `as u16` 静默回绕**
/// （70000 → 4464、-1 → 65535）—— REGISTER / Keepalive 被打到一个**完全不同
/// 的端口**，而管理页仍回显原始 `serverPort`，现场只能看到「无响应」，
/// 查不到根因。0 同样无效（`SocketAddr::new(ip, 0)` 没有意义）。
fn validate_server_port(port: Option<i32>) -> Result<Option<i32>, AppError> {
    match port {
        None => Ok(None),
        Some(p) if (1..=65535).contains(&p) => Ok(Some(p)),
        Some(p) => Err(AppError::business(
            ErrorCode::Error400,
            format!("信令端口必须在 1..=65535 之间，收到 {p}"),
        )),
    }
}

use crate::response::ApiResult;

/// Deserialize a port field that may be either a JSON number (Vue's default)
/// or a JSON string (some legacy frontend forms). Returns the value as a String.
fn deserialize_port<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde_json::Value;
    let v = Value::deserialize(deserializer)?;
    match v {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        Value::Number(n) => Ok(Some(n.to_string())),
        // Anything else: try to take its raw text representation
        other => Ok(Some(other.to_string())),
    }
}

use crate::AppState;

/// `gb_device_channel` × `gb_device` × `gb_platform_channel` 的联表行。
///
/// **不能用动态行**（`sqlx::query`）：`DB::Row` 是**方言相关**的
/// （`PgRow` / `MySqlRow` / `SqliteRow`），放进 `dispatch_dialect!` 会报
/// 「match arms have incompatible types: expected Vec<PgRow>, found Vec<MySqlRow>」——
/// 必须用 `query_as` 映射到具体结构体（`docs/DB_DIALECT_NOTES.md` 规则 3）。
///
/// id 列按仓库约定读 `i32`：pg 的 `serial` 是 INT4、mysql 是 BIGINT、sqlite 是 INTEGER，
/// 三种方言都解得出来。
#[derive(Debug, FromRow)]
struct PlatformChannelRow {
    /// `gb_device_channel.id`
    id: i32,
    name: Option<String>,
    gb_device_id: Option<String>,
    status: Option<String>,
    channel_type: Option<i32>,
    /// `gb_device.manufacturer`（LEFT JOIN 出来，可能为 NULL）
    manufacturer: Option<String>,
    /// `gb_platform_channel.id`（LEFT JOIN 出来，可能为 NULL）
    platform_channel_id: Option<i32>,
    custom_device_id: Option<String>,
    custom_name: Option<String>,
}

/// `gb_device_channel` 的主键 + 国标 ID。
///
/// 同样不能用动态行（理由见 [`PlatformChannelRow`]）。
#[derive(Debug, FromRow)]
struct DeviceChannelRef {
    /// `gb_device_channel.id`
    id: i32,
    gb_device_id: Option<String>,
}

/// 内部工具 — 更新平台注册状态。
///
/// 三个方言的 SQL **只有占位符不同**，统一写 `?`，由 `pool.sql()` 在运行期改写。
///
/// 此前是 `#[cfg(feature = "postgres")] / #[cfg(feature = "mysql")]` 两份手写 SQL ——
/// 三个驱动同时编进一个二进制后**两份都会执行**：pg 的 `$1` 在 mysql / sqlite 上是
/// 语法错误，mysql 的 `?` 在 pg 上同样是 —— 三方言同开后这已是**静默错误**。
async fn update_platform_status(
    pool: &crate::db::Pool,
    id: i32,
    status: bool,
) -> Result<(), sqlx::Error> {
    let sql = pool.sql("UPDATE gb_platform SET status = ? WHERE id = ?");
    crate::dispatch_exec!(pool, |p| {
        sqlx::query(&sql).bind(status).bind(id).execute(p)
    })?;
    Ok(())
}

async fn sync_platform_registration(
    state: &AppState,
    platform: &Platform,
) -> Result<bool, AppError> {
    let enable = platform.enable.unwrap_or(false);
    let id = platform.id;
    let Some(server_gb_id) = platform.server_gb_id.as_deref() else {
        update_platform_status(&state.pool, id, false).await?;
        return Ok(false);
    };
    let Some(ref sip_server) = state.sip_server else {
        update_platform_status(&state.pool, id, false).await?;
        return Ok(false);
    };

    let sip = &*sip_server;

    // 级联注册的唯一实现是 `CascadeRegistrar`：它持有注册状态、401 挑战、
    // 周期重试与 keepalive。这里只负责"把 DB 变更同步给它 + 立即触发一次"。
    let Some(registrar) = sip.cascade_registrar() else {
        tracing::warn!("级联注册器未就绪，无法同步平台 {} 的注册状态", server_gb_id);
        update_platform_status(&state.pool, id, false).await?;
        return Ok(false);
    };

    let local_device_id = sip.config().device_id.clone();
    let realm = sip.config().realm.clone();

    let result = if enable {
        match registrar
            .upsert_platform_from_db(server_gb_id, &local_device_id, &realm)
            .await
        {
            Ok(()) => registrar
                .register_now(server_gb_id)
                .await
                .map_err(|e| anyhow::anyhow!(e)),
            Err(e) => Err(anyhow::anyhow!(e)),
        }
    } else {
        registrar
            .unregister_and_remove(server_gb_id, 0)
            .await
            .map_err(|e| anyhow::anyhow!(e))
    };

    match result {
        Ok(_) => {
            update_platform_status(&state.pool, id, enable).await?;
            if enable && platform.catalog_with_platform.unwrap_or_default() > 0 {
                let _ = sip.send_platform_catalog(server_gb_id).await;
            }
            Ok(enable)
        }
        Err(err) => {
            tracing::warn!(
                "platform registration sync failed for {}: {}",
                server_gb_id,
                err
            );
            update_platform_status(&state.pool, id, false).await?;
            Ok(false)
        }
    }
}

async fn start_cascade_stream(
    sip: &crate::sip::SipServer,
    zlm: &crate::zlm::ZlmClient,
    platform_id: &str,
    channel_id: &str,
) -> anyhow::Result<()> {
    let stream_id = format!(
        "cascade_pull_{}_{}_{}",
        platform_id,
        channel_id,
        uuid::Uuid::new_v4().simple()
    );
    let (info, mut lease) = crate::zlm::port_guard::open_owned_rtp_server(
        zlm,
        crate::zlm::OpenRtpServerRequest {
            secret: zlm.secret.clone(),
            stream_id: stream_id.clone(),
            port: Some(0),
            use_tcp: Some(false),
            rtp_type: Some(0),
            recv_port: None,
        },
    )
    .await?;
    if let Err(error) = sip
        .send_platform_invite(platform_id, channel_id, info.port, &stream_id)
        .await
    {
        if let Err(cleanup_error) = zlm
            .close_rtp_server_eventually(
                &stream_id,
                Some(info.port),
                crate::zlm::cleanup_queue::AFTER_FAILED_START,
            )
            .await
        {
            tracing::warn!(%stream_id, "级联 INVITE 失败后关闭 RTP 端口失败，稍后重试: {}", cleanup_error);
            return Err(anyhow::anyhow!(
                "{}; RTP 端口清理失败: {}",
                error,
                cleanup_error
            ));
        }
        lease.disarm();
        return Err(error);
    }
    lease.disarm();
    Ok(())
}

async fn push_platform_channels(
    state: &AppState,
    platform: &Platform,
    channel_ids: &[String],
) -> Result<u32, AppError> {
    let Some(server_gb_id) = platform.server_gb_id.as_deref() else {
        return Ok(0);
    };
    let Some(ref sip_server) = state.sip_server else {
        return Ok(0);
    };

    let sip = &*sip_server;
    let mut pushed_count = 0;
    for channel_id in channel_ids {
        let channel_id = channel_id.trim();
        if channel_id.is_empty() {
            continue;
        }
        // 为这一路级联取流分配 ZLM 收流端口，并写进 INVITE 的 m=video。
        // 修正：此前固定传 0，而 SDP 中 m=video 0 表示该媒体流被禁用，
        // 上级平台没有可推流的目标地址，级联取流不可能建立。
        let Some(zlm) = state.zlm_client.as_ref() else {
            tracing::error!("ZLM 未配置，无法为级联取流分配收流端口");
            break;
        };
        match start_cascade_stream(sip, zlm, server_gb_id, channel_id).await {
            Ok(()) => pushed_count += 1,
            Err(error) => {
                tracing::error!(%server_gb_id, %channel_id, "级联取流启动失败: {}", error)
            }
        }
    }
    Ok(pushed_count)
}

async fn refresh_platform_catalog(state: &AppState, platform_id: i64) -> Result<(), AppError> {
    let Some(platform) = platform_db::get_by_id(&state.pool, platform_id).await? else {
        return Ok(());
    };
    if !platform.enable.unwrap_or(false) || !platform.status.unwrap_or(false) {
        return Ok(());
    }
    let Some(server_gb_id) = platform.server_gb_id.as_deref() else {
        return Ok(());
    };
    let Some(ref sip_server) = state.sip_server else {
        return Ok(());
    };
    let sip = &*sip_server;
    let _ = sip.send_platform_catalog(server_gb_id).await;
    Ok(())
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PlatformQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub query: Option<String>,
}

/// GET /api/platform/query
#[utoipa::path(
    get,
    path = "/api/platform/query",
    tag = "platform",
    operation_id = "api_platform_query",
    summary = "分页查询级联平台",
    params(
        PlatformQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_query(
    State(state): State<AppState>,
    Query(q): Query<PlatformQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(10).min(100);
    let search = q.query.as_deref().unwrap_or("").trim().to_string();
    let like = format!("%{}%", search);
    let offset = crate::pagination::offset(page, count);

    // 总数与列表是**两条**查询：多方言迁移时它们被合成了一条 ——
    // `total` 拿到的其实是列表（`Vec<Platform>`），而 `raw_list` 根本不存在。
    //
    // SQL 文本三种方言**只有占位符不同**，统一写 `?`，由 `pool.sql()` 在运行期改写
    // （postgres → `$1..$n`，mysql / sqlite 原样）—— 不必抄三遍。
    let count_sql = state.pool.sql(
        "SELECT COUNT(*) FROM gb_platform \
         WHERE name LIKE ? OR server_gb_id LIKE ? OR device_gb_id LIKE ?",
    );
    let total: i64 = if search.is_empty() {
        crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gb_platform").fetch_one(p)
        })?
    } else {
        crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar::<_, i64>(&count_sql)
                .bind(&like)
                .bind(&like)
                .bind(&like)
                .fetch_one(p)
        })?
    };

    let list_sql = state.pool.sql(
        "SELECT * FROM gb_platform \
         WHERE name LIKE ? OR server_gb_id LIKE ? OR device_gb_id LIKE ? \
         ORDER BY id DESC LIMIT ? OFFSET ?",
    );
    let raw_list: Vec<Platform> = if search.is_empty() {
        crate::dispatch!(&state.pool, |p| {
            sqlx::query_as::<_, Platform>(
                &state
                    .pool
                    .sql("SELECT * FROM gb_platform ORDER BY id DESC LIMIT ? OFFSET ?"),
            )
            .bind(count as i64)
            .bind(offset)
            .fetch_all(p)
        })?
    } else {
        crate::dispatch!(&state.pool, |p| {
            sqlx::query_as::<_, Platform>(&list_sql)
                .bind(&like)
                .bind(&like)
                .bind(&like)
                .bind(count as i64)
                .bind(offset)
                .fetch_all(p)
        })?
    };

    let mut list = Vec::with_capacity(raw_list.len());
    for item in raw_list {
        let channel_count = platform_channel::count_by_platform_id(&state.pool, item.id as i64)
            .await
            .unwrap_or(0);
        list.push(platform_row_json(&item, channel_count));
    }
    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total as u64,
        "list": list,
        "page": page as u64,
        "size": count as u64
    }))))
}

/// GET /api/platform/server_config
#[utoipa::path(
    get,
    path = "/api/platform/server_config",
    tag = "platform",
    operation_id = "api_platform_server_config",
    summary = "本平台作为下级平台的接入参数（供上级平台填写）",
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_server_config(
    State(state): State<AppState>,
) -> Json<ApiResult<serde_json::Value>> {
    let sip = state.config.sip.as_ref();
    let device_ip = sip
        .map(|cfg| cfg.ip.clone())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    // `serverGBId` 是**本平台的 20 位国标编码**（sip.device_id），
    // `serverGBDomain` 才是域（sip.realm）。此前两者都填 realm
    // —— 拿它去上级平台登记会用错编号。
    let local_gb_id = sip
        .map(|cfg| cfg.device_id.clone())
        .unwrap_or_else(|| "34020000002000000001".to_string());
    let realm = sip
        .map(|cfg| cfg.realm.clone())
        .unwrap_or_else(|| "3402000000".to_string());
    Json(ApiResult::success(serde_json::json!({
        "id": null,
        "name": "本地平台",
        "serverGBId": local_gb_id,
        "serverGBDomain": realm,
        // 旧前端/旧接口声明的字段名
        "realm": realm,
        "ip": sip.as_ref().map(|cfg| cfg.ip.clone()).unwrap_or_else(|| "127.0.0.1".to_string()),
        "port": sip.as_ref().map(|cfg| cfg.port as i32).unwrap_or(5060),
        "serverHost": device_ip,
        "serverIp": sip.as_ref().map(|cfg| cfg.ip.clone()).unwrap_or_else(|| "127.0.0.1".to_string()),
        "serverPort": sip.as_ref().map(|cfg| cfg.port as i32).unwrap_or(5060),
        "deviceIp": sip.as_ref().map(|cfg| cfg.ip.clone()).unwrap_or_else(|| "127.0.0.1".to_string()),
        "devicePort": sip.as_ref().map(|cfg| cfg.port.to_string()).unwrap_or_else(|| "5060".to_string()),
        "username": sip.as_ref().map(|cfg| cfg.device_id.clone()).unwrap_or_else(|| "34020000001320000001".to_string()),
        "password": "",
        "transport": "UDP",
        "sendStreamIp": sip.as_ref().map(|cfg| cfg.ip.clone()).unwrap_or_else(|| "127.0.0.1".to_string())
    })))
}

// ========== 平台通道相关 ==========

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PlatformChannelQuery {
    pub page: Option<u32>,
    pub count: Option<u32>,
    #[serde(alias = "platformId")]
    pub platform_id: Option<i64>,
    pub query: Option<String>,
    pub online: Option<String>,
    #[serde(alias = "channelType")]
    pub channel_type: Option<String>,
    #[serde(alias = "hasShare")]
    pub has_share: Option<String>,
}

/// GET /api/platform/channel/list
#[utoipa::path(
    get,
    path = "/api/platform/channel/list",
    tag = "platform",
    operation_id = "api_platform_channel_list",
    summary = "级联平台已共享的通道分页列表",
    params(
        PlatformChannelQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_channel_list(
    State(state): State<AppState>,
    Query(q): Query<PlatformChannelQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let page = q.page.unwrap_or(1);
    let count = q.count.unwrap_or(10).min(100);
    let platform_id = q.platform_id.unwrap_or(0);

    if platform_id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "total": 0,
            "list": []
        }))));
    }

    let offset = crate::pagination::offset(page, count);
    let search = q.query.as_deref().unwrap_or("").trim().to_string();
    let like = format!("%{}%", search);
    let online = match q.online.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let channel_type = q
        .channel_type
        .as_deref()
        .and_then(|v| v.parse::<i32>().ok());
    let has_share = q.has_share.as_deref().unwrap_or("false");

    let total = crate::dispatch_dialect!(
        state.pool,
        |p| {
            sqlx::query_scalar::<_, i64>(
                r#"
                    SELECT COUNT(*)
                    FROM gb_device_channel c
                    LEFT JOIN gb_device d ON c.device_id = d.device_id
                    LEFT JOIN gb_platform_channel pc
                           ON pc.device_channel_id = c.id AND pc.platform_id = $1
                    WHERE ($2 = '' OR c.name LIKE $3 OR c.gb_device_id LIKE $3)
                      AND ($4::bool IS NULL OR d.on_line = $4)
                      AND ($5::int IS NULL OR c.channel_type = $5)
                      AND (($6 = 'true' AND pc.id IS NOT NULL) OR ($6 != 'true' AND pc.id IS NULL))
                    "#,
            )
            .bind(platform_id as i32)
            .bind(&search)
            .bind(&like)
            .bind(online)
            .bind(channel_type)
            .bind(has_share)
            .fetch_one(p)
            .await?
        },
        |p| {
            sqlx::query_scalar::<_, i64>(&state.pool.sql(
                r#"
                    SELECT COUNT(*)
                    FROM gb_device_channel c
                    LEFT JOIN gb_device d ON c.device_id = d.device_id
                    LEFT JOIN gb_platform_channel pc
                           ON pc.device_channel_id = c.id AND pc.platform_id = ?
                    WHERE (? = '' OR c.name LIKE ? OR c.gb_device_id LIKE ?)
                      AND (? IS NULL OR d.on_line = ?)
                      AND (? IS NULL OR c.channel_type = ?)
                      AND ((? = 'true' AND pc.id IS NOT NULL) OR (? <> 'true' AND pc.id IS NULL))
                    "#,
            ))
            .bind(platform_id as i32)
            .bind(&search)
            .bind(&like)
            .bind(&like)
            .bind(online)
            .bind(online)
            .bind(channel_type)
            .bind(channel_type)
            .bind(has_share)
            .bind(has_share)
            .fetch_one(p)
            .await?
        },
        |p| {
            sqlx::query_scalar::<_, i64>(&state.pool.sql(
                r#"
                    SELECT COUNT(*)
                    FROM gb_device_channel c
                    LEFT JOIN gb_device d ON c.device_id = d.device_id
                    LEFT JOIN gb_platform_channel pc
                           ON pc.device_channel_id = c.id AND pc.platform_id = ?
                    WHERE (? = '' OR c.name LIKE ? OR c.gb_device_id LIKE ?)
                      AND (? IS NULL OR d.on_line = ?)
                      AND (? IS NULL OR c.channel_type = ?)
                      AND ((? = 'true' AND pc.id IS NOT NULL) OR (? <> 'true' AND pc.id IS NULL))
                    "#,
            ))
            .bind(platform_id as i32)
            .bind(&search)
            .bind(&like)
            .bind(&like)
            .bind(online)
            .bind(online)
            .bind(channel_type)
            .bind(channel_type)
            .bind(has_share)
            .bind(has_share)
            .fetch_one(p)
            .await?
        },
    );

    // 列表是**另一条**查询（迁移时丢了这一条，函数体后面找不到 `rows`）。
    //
    // 必须 `query_as` 到具体结构体：动态行（`sqlx::query`）的返回类型是**方言相关**的
    // （PgRow / MySqlRow / SqliteRow），放进 `dispatch_dialect!` 会报
    // 「match arms have incompatible types: expected Vec<PgRow>, found Vec<MySqlRow>」。
    let rows: Vec<PlatformChannelRow> = crate::dispatch_dialect!(
        state.pool,
        |p| {
            sqlx::query_as::<_, PlatformChannelRow>(
                r#"
                    SELECT c.id, c.device_id, c.name, c.gb_device_id, c.status, c.channel_type,
                           d.manufacturer,
                           pc.id as platform_channel_id, pc.custom_device_id, pc.custom_name
                    FROM gb_device_channel c
                    LEFT JOIN gb_device d ON c.device_id = d.device_id
                    LEFT JOIN gb_platform_channel pc
                           ON pc.device_channel_id = c.id AND pc.platform_id = $1
                    WHERE ($2 = '' OR c.name LIKE $3 OR c.gb_device_id LIKE $3)
                      AND ($4::bool IS NULL OR d.on_line = $4)
                      AND ($5::int IS NULL OR c.channel_type = $5)
                      AND (($6 = 'true' AND pc.id IS NOT NULL) OR ($6 != 'true' AND pc.id IS NULL))
                    ORDER BY c.id DESC
                    LIMIT $7 OFFSET $8
                    "#,
            )
            .bind(platform_id as i32)
            .bind(&search)
            .bind(&like)
            .bind(online)
            .bind(channel_type)
            .bind(has_share)
            .bind(count as i64)
            .bind(offset)
            .fetch_all(p)
            .await?
        },
        |p| {
            sqlx::query_as::<_, PlatformChannelRow>(&state.pool.sql(
                r#"
                    SELECT c.id, c.device_id, c.name, c.gb_device_id, c.status, c.channel_type,
                           d.manufacturer,
                           pc.id as platform_channel_id, pc.custom_device_id, pc.custom_name
                    FROM gb_device_channel c
                    LEFT JOIN gb_device d ON c.device_id = d.device_id
                    LEFT JOIN gb_platform_channel pc
                           ON pc.device_channel_id = c.id AND pc.platform_id = ?
                    WHERE (? = '' OR c.name LIKE ? OR c.gb_device_id LIKE ?)
                      AND (? IS NULL OR d.on_line = ?)
                      AND (? IS NULL OR c.channel_type = ?)
                      AND ((? = 'true' AND pc.id IS NOT NULL) OR (? <> 'true' AND pc.id IS NULL))
                    ORDER BY c.id DESC
                    LIMIT ? OFFSET ?
                    "#,
            ))
            .bind(platform_id as i32)
            .bind(&search)
            .bind(&like)
            .bind(&like)
            .bind(online)
            .bind(online)
            .bind(channel_type)
            .bind(channel_type)
            .bind(has_share)
            .bind(has_share)
            .bind(count as i64)
            .bind(offset)
            .fetch_all(p)
            .await?
        },
        |p| {
            sqlx::query_as::<_, PlatformChannelRow>(&state.pool.sql(
                r#"
                    SELECT c.id, c.device_id, c.name, c.gb_device_id, c.status, c.channel_type,
                           d.manufacturer,
                           pc.id as platform_channel_id, pc.custom_device_id, pc.custom_name
                    FROM gb_device_channel c
                    LEFT JOIN gb_device d ON c.device_id = d.device_id
                    LEFT JOIN gb_platform_channel pc
                           ON pc.device_channel_id = c.id AND pc.platform_id = ?
                    WHERE (? = '' OR c.name LIKE ? OR c.gb_device_id LIKE ?)
                      AND (? IS NULL OR d.on_line = ?)
                      AND (? IS NULL OR c.channel_type = ?)
                      AND ((? = 'true' AND pc.id IS NOT NULL) OR (? <> 'true' AND pc.id IS NULL))
                    ORDER BY c.id DESC
                    LIMIT ? OFFSET ?
                    "#,
            ))
            .bind(platform_id as i32)
            .bind(&search)
            .bind(&like)
            .bind(&like)
            .bind(online)
            .bind(online)
            .bind(channel_type)
            .bind(channel_type)
            .bind(has_share)
            .bind(has_share)
            .bind(count as i64)
            .bind(offset)
            .fetch_all(p)
            .await?
        },
    );

    let list: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.platform_channel_id.unwrap_or_default() as i64,
                "platformId": platform_id,
                "gbId": r.gb_device_id,
                "gbDeviceId": r.gb_device_id,
                "gbName": r.name,
                "gbManufacturer": r.manufacturer,
                "gbStatus": r.status.clone().unwrap_or_else(|| "OFF".to_string()),
                "dataType": r.channel_type.unwrap_or(0),
                "deviceChannelId": r.id as i64,
                "customDeviceId": r.custom_device_id,
                "customName": r.custom_name
            })
        })
        .collect();

    Ok(Json(ApiResult::success(serde_json::json!({
        "total": total,
        "list": list
    }))))
}

/// POST /api/platform/channel/push
/// 推送通道到平台（需要对接 SIP 信令）
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PlatformChannelPushQuery {
    #[serde(alias = "id")]
    #[serde(alias = "platformId")]
    pub platform_id: Option<i64>,
    #[serde(alias = "channelIdList")]
    pub channel_id_list: Option<String>,
    #[serde(alias = "deviceIdList")]
    pub device_id_list: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/platform/channel/push",
    tag = "platform",
    operation_id = "api_platform_channel_push",
    summary = "查询通道推送状态",
    params(
        PlatformChannelPushQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_channel_push(
    State(state): State<AppState>,
    Query(q): Query<PlatformChannelPushQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let platform_id = q.platform_id.unwrap_or(0);
    if platform_id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "message": "平台ID无效",
            "code": 1
        }))));
    }

    let platform = match platform_db::get_by_id(&state.pool, platform_id as i64).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            return Ok(Json(ApiResult::success(serde_json::json!({
                "message": "平台不存在",
                "code": 1
            }))));
        }
        Err(e) => {
            tracing::error!("Failed to get platform: {}", e);
            return Ok(Json(ApiResult::error("Database error")));
        }
    };

    let server_gb_id = match platform.server_gb_id.clone() {
        Some(id) => id,
        None => {
            return Ok(Json(ApiResult::success(serde_json::json!({
                "message": "平台国标ID未设置",
                "code": 1
            }))));
        }
    };

    if platform.enable.unwrap_or(false) && !platform.status.unwrap_or(false) {
        let _ = sync_platform_registration(&state, &platform).await?;
    }

    let sip_server = match &state.sip_server {
        Some(s) => s.clone(),
        None => {
            return Ok(Json(ApiResult::success(serde_json::json!({
                "message": "SIP服务器未启动",
                "code": 1
            }))));
        }
    };

    let sip = &*sip_server;

    let mut pushed_count = 0;
    let mut errors = Vec::new();

    let channel_ids = if let Some(channel_id_list) = &q.channel_id_list {
        channel_id_list
            .split(',')
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect::<Vec<_>>()
    } else {
        // 这条 SQL 三方言只有占位符不同 → 一份文本 + `pool.sql()` 改写。
        // 取列用 `query_scalar`（动态行的类型是方言相关的，放进 `dispatch!` 会炸）。
        let sql = state.pool.sql(
            r#"SELECT c.gb_device_id
               FROM gb_platform_channel pc
               INNER JOIN gb_device_channel c ON c.id = pc.device_channel_id
               WHERE pc.platform_id = ?"#,
        );
        let rows: Vec<Option<String>> = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar::<_, Option<String>>(&sql)
                .bind(platform_id as i32)
                .fetch_all(p)
        })?;
        rows.into_iter().flatten().collect::<Vec<_>>()
    };

    for channel_id in channel_ids {
        let channel_id = channel_id.trim();
        if channel_id.is_empty() {
            continue;
        }

        // 同 push_platform_channels：INVITE 里的 m=video 必须是真实可推流端口
        let Some(zlm) = state.zlm_client.as_ref() else {
            errors.push("ZLM 未配置，无法分配收流端口".to_string());
            break;
        };
        match start_cascade_stream(sip, zlm, &server_gb_id, channel_id).await {
            Ok(_) => {
                tracing::info!(
                    "Sent platform INVITE for channel {} to {}",
                    channel_id,
                    server_gb_id
                );
                pushed_count += 1;
            }
            Err(e) => {
                tracing::error!("Failed to send platform INVITE: {}", e);
                errors.push(format!("{}: {}", channel_id, e));
            }
        }
    }

    refresh_platform_catalog(&state, platform_id).await?;

    Ok(Json(ApiResult::success(serde_json::json!({
        "platformId": platform_id,
        "pushedCount": pushed_count,
        "errors": errors,
        "message": if errors.is_empty() { "通道推送成功" } else { "通道推送完成，部分失败" },
        "code": 0
    }))))
}

// ========== 平台 CRUD ==========

/// 数字列（`expires` / `keep_timeout`）在体里可能是 `3600` 也可能是 `"3600"`。
///
/// 成因有两层：Vue3 前端 `el-input-number` 输出的是 **number**，而这两列在库里是
/// **varchar**；此前还有客户端/脚本按字符串下发。只认字符串会在反序列化阶段直接
/// 422（请求根本进不到 handler），只认数字又会让按字符串下发的调用方挂掉。
/// 这里两者都收，统一存成字符串。
fn deserialize_opt_int_string<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // 统一实现见 `crate::serde_flex`（同时接受数字/字符串/null）
    crate::serde_flex::de_opt_string(d)
}

/// 回给前端的数值：能解析成整数就给整数，
/// 否则原样回字符串。
fn int_or_string(v: &Option<String>) -> serde_json::Value {
    match v.as_deref().map(str::trim) {
        None | Some("") => serde_json::Value::Null,
        Some(s) => match s.parse::<i64>() {
            Ok(n) => serde_json::Value::from(n),
            Err(_) => serde_json::Value::from(s),
        },
    }
}

/// 平台行的统一 JSON —— 列表与详情**共用同一份**，避免两处字段漂移
/// （此前 `/info/:id` 只回 10 个字段，`serverGBDomain`/`expires`/`keepTimeout`
/// 等全缺，任何按完整类型取值的调用方都会拿到 undefined）。
fn platform_row_json(item: &Platform, channel_count: i64) -> serde_json::Value {
    serde_json::json!({
        "id": item.id,
        "enable": item.enable.unwrap_or(false),
        "name": item.name,
        "serverGBId": item.server_gb_id,
        "serverGBDomain": item.server_gb_domain,
        "serverIp": item.server_ip,
        "serverPort": item.server_port,
        "deviceGBId": item.device_gb_id,
        "deviceIp": item.device_ip,
        "devicePort": item.device_port,
        "username": item.username,
        "password": item.password,
        "expires": int_or_string(&item.expires),
        // 只回 `keepTimeout`，**不要**再回一个 `heartBeatInterval` 同义键：
        // 前端会把整行原样提交回 /platform/update，而 DTO 两个键都收
        // → serde 报 "duplicate field"，更新稳定 422。
        "keepTimeout": int_or_string(&item.keep_timeout),
        "transport": item.transport,
        "civilCode": item.civil_code,
        "manufacturer": item.manufacturer,
        "model": item.model,
        "address": item.address,
        "characterSet": item.character_set,
        "ptz": item.ptz.unwrap_or(false),
        "rtcp": item.rtcp.unwrap_or(false),
        "status": item.status.unwrap_or(false),
        "catalogGroup": item.catalog_group,
        "registerWay": item.register_way,
        "secrecy": item.secrecy,
        "createTime": item.create_time,
        "updateTime": item.update_time,
        "asMessageChannel": item.as_message_channel.unwrap_or(false),
        "catalogWithPlatform": item.catalog_with_platform.unwrap_or(0),
        "catalogWithGroup": item.catalog_with_group.unwrap_or(0),
        "catalogWithRegion": item.catalog_with_region.unwrap_or(0),
        "autoPushChannel": item.auto_push_channel.unwrap_or(false),
        "sendStreamIp": item.send_stream_ip,
        "serverId": item.server_id,
        "channelCount": channel_count,
        "alarmSubscribe": item.as_message_channel.unwrap_or(false) && item.enable.unwrap_or(false),
        "catalogSubscribe": item.enable.unwrap_or(false)
            && (item.catalog_with_platform.unwrap_or(0) > 0
                || item.catalog_with_group.unwrap_or(0) > 0
                || item.catalog_with_region.unwrap_or(0) > 0),
        "mobilePositionSubscribe": item.enable.unwrap_or(false) && item.status.unwrap_or(false)
    })
}

/// POST /api/platform/add 请求体
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PlatformAddBody {
    pub id: Option<i64>,
    pub name: Option<String>,
    // 前端用的是 `serverGBId`；`serverGbId` 是
    // 本仓库 Vue3 前端历史上的错误拼写，仍然收下，避免旧客户端静默写空串。
    #[serde(alias = "serverGBId", alias = "serverGbId")]
    pub server_gb_id: Option<String>,
    #[serde(alias = "serverIp", alias = "serverHost")]
    pub server_host: Option<String>,
    #[serde(alias = "serverPort")]
    pub server_port: Option<i32>,
    pub transport: Option<String>,
    pub password: Option<String>,
    // 扩展字段
    #[serde(alias = "serverGBDomain", alias = "realm")]
    pub server_gb_domain: Option<String>,
    #[serde(alias = "deviceGBId")]
    pub device_gb_id: Option<String>,
    #[serde(alias = "deviceIp")]
    pub device_ip: Option<String>,
    // `deserialize_with` 会**去掉** `Option<T>` 字段的隐式 default，
    // 于是这个本该可选的字段变成了必填 —— 前端平台表单从不提交
    // `devicePort`，`POST /api/platform/add` 因此必然 422
    // "missing field `device_port`"，新建平台完全不可用。
    #[serde(default, alias = "devicePort", deserialize_with = "deserialize_port")]
    pub device_port: Option<String>,
    pub username: Option<String>,
    #[serde(alias = "civilCode")]
    pub civil_code: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub address: Option<String>,
    pub ptz: Option<bool>,
    pub rtcp: Option<bool>,
    #[serde(alias = "characterSet")]
    pub character_set: Option<String>,
    #[serde(alias = "catalogGroup")]
    pub catalog_group: Option<i32>,
    pub secrecy: Option<i32>,
    #[serde(alias = "asMessageChannel")]
    pub as_message_channel: Option<bool>,
    #[serde(alias = "autoPushChannel")]
    pub auto_push_channel: Option<bool>,
    #[serde(alias = "catalogWithPlatform")]
    pub catalog_with_platform: Option<i32>,
    #[serde(alias = "catalogWithGroup")]
    pub catalog_with_group: Option<i32>,
    #[serde(alias = "catalogWithRegion")]
    pub catalog_with_region: Option<i32>,
    #[serde(alias = "sendStreamIp")]
    pub send_stream_ip: Option<String>,
    pub enable: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_int_string")]
    pub expires: Option<String>,
    // 心跳周期：规范键名是 `keepTimeout`，旧前端叫 `heartBeatInterval`，两者都收
    #[serde(
        default,
        alias = "keepTimeout",
        alias = "heartBeatInterval",
        deserialize_with = "deserialize_opt_int_string"
    )]
    pub keep_timeout: Option<String>,
}

/// POST /api/platform/add
#[utoipa::path(
    post,
    path = "/api/platform/add",
    tag = "platform",
    operation_id = "api_platform_add",
    summary = "新增级联平台（上级平台）",
    request_body = PlatformAddBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<PlatformAddBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    // 必填校验：此前 `server_gb_id` 绑不上（键名 serverGbId 被忽略）时会写空串，
    // 接口照样回「平台添加成功」，但库里 `server_gb_id` 为空 ⇒ 级联注册、
    // `get_by_server_gb_id` 全部以空串为键，平台**实际不可用**。
    let name = body.name.clone().unwrap_or_default().trim().to_string();
    let server_gb_id = body
        .server_gb_id
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    let server_ip = body
        .server_host
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "平台名称不能为空"));
    }
    if server_gb_id.is_empty() {
        return Err(AppError::business(
            ErrorCode::Error400,
            "国标ID(serverGBId)不能为空",
        ));
    }
    if server_ip.is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "平台 IP 不能为空"));
    }
    if platform_db::get_by_server_gb_id(&state.pool, &server_gb_id)
        .await?
        .is_some()
    {
        return Err(AppError::business(
            ErrorCode::Error400,
            format!("平台国标ID已存在: {server_gb_id}"),
        ));
    }
    let server_port = validate_server_port(body.server_port)?.unwrap_or(5060);
    let device_gb_id = body.device_gb_id.clone().unwrap_or_default();
    let transport = body.transport.clone().unwrap_or_else(|| "TCP".to_string());
    let username = body.username.clone().unwrap_or_default();
    let password = body.password.clone().unwrap_or_default();

    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    platform_db::add(
        &state.pool,
        &name,
        &server_gb_id,
        &server_ip,
        server_port,
        &device_gb_id,
        &transport,
        &username,
        &password,
        &now,
    )
    .await?;

    crate::dispatch_exec_dialect!(
        state.pool,
        |p| {
            sqlx::query(
                r#"UPDATE gb_platform SET
                       server_gb_domain = COALESCE($1, server_gb_domain),
                       device_ip = COALESCE($2, device_ip),
                       device_port = COALESCE($3, device_port),
                       civil_code = COALESCE($4, civil_code),
                       manufacturer = COALESCE($5, manufacturer),
                       model = COALESCE($6, model),
                       address = COALESCE($7, address),
                       ptz = COALESCE($8, ptz),
                       rtcp = COALESCE($9, rtcp),
                       character_set = COALESCE($10, character_set),
                       catalog_group = COALESCE($11, catalog_group),
                       secrecy = COALESCE($12, secrecy),
                       as_message_channel = COALESCE($13, as_message_channel),
                       auto_push_channel = COALESCE($14, auto_push_channel),
                       catalog_with_platform = COALESCE($15, catalog_with_platform),
                       catalog_with_group = COALESCE($16, catalog_with_group),
                       catalog_with_region = COALESCE($17, catalog_with_region),
                       send_stream_ip = COALESCE($18, send_stream_ip),
                       enable = COALESCE($19, enable),
                       expires = COALESCE($20, expires),
                       keep_timeout = COALESCE($21, keep_timeout)
                       WHERE server_gb_id = $22"#,
            )
            .bind(body.server_gb_domain.as_deref())
            .bind(body.device_ip.as_deref())
            .bind(body.device_port.as_deref())
            .bind(body.civil_code.as_deref())
            .bind(body.manufacturer.as_deref())
            .bind(body.model.as_deref())
            .bind(body.address.as_deref())
            .bind(body.ptz)
            .bind(body.rtcp)
            .bind(body.character_set.as_deref())
            .bind(body.catalog_group)
            .bind(body.secrecy)
            .bind(body.as_message_channel)
            .bind(body.auto_push_channel)
            .bind(body.catalog_with_platform)
            .bind(body.catalog_with_group)
            .bind(body.catalog_with_region)
            .bind(body.send_stream_ip.as_deref())
            .bind(body.enable)
            .bind(body.expires.as_deref())
            .bind(body.keep_timeout.as_deref())
            .bind(&server_gb_id)
            .execute(p)
        },
        |p| {
            sqlx::query(&state.pool.sql(
                r#"UPDATE gb_platform SET
                       server_gb_domain = COALESCE(?, server_gb_domain),
                       device_ip = COALESCE(?, device_ip),
                       device_port = COALESCE(?, device_port),
                       civil_code = COALESCE(?, civil_code),
                       manufacturer = COALESCE(?, manufacturer),
                       model = COALESCE(?, model),
                       address = COALESCE(?, address),
                       ptz = COALESCE(?, ptz),
                       rtcp = COALESCE(?, rtcp),
                       character_set = COALESCE(?, character_set),
                       catalog_group = COALESCE(?, catalog_group),
                       secrecy = COALESCE(?, secrecy),
                       as_message_channel = COALESCE(?, as_message_channel),
                       auto_push_channel = COALESCE(?, auto_push_channel),
                       catalog_with_platform = COALESCE(?, catalog_with_platform),
                       catalog_with_group = COALESCE(?, catalog_with_group),
                       catalog_with_region = COALESCE(?, catalog_with_region),
                       send_stream_ip = COALESCE(?, send_stream_ip),
                       enable = COALESCE(?, enable),
                       expires = COALESCE(?, expires),
                       keep_timeout = COALESCE(?, keep_timeout)
                       WHERE server_gb_id = ?"#,
            ))
            .bind(body.server_gb_domain.as_deref())
            .bind(body.device_ip.as_deref())
            .bind(body.device_port.as_deref())
            .bind(body.civil_code.as_deref())
            .bind(body.manufacturer.as_deref())
            .bind(body.model.as_deref())
            .bind(body.address.as_deref())
            .bind(body.ptz)
            .bind(body.rtcp)
            .bind(body.character_set.as_deref())
            .bind(body.catalog_group)
            .bind(body.secrecy)
            .bind(body.as_message_channel)
            .bind(body.auto_push_channel)
            .bind(body.catalog_with_platform)
            .bind(body.catalog_with_group)
            .bind(body.catalog_with_region)
            .bind(body.send_stream_ip.as_deref())
            .bind(body.enable)
            .bind(body.expires.as_deref())
            .bind(body.keep_timeout.as_deref())
            .bind(&server_gb_id)
            .execute(p)
        },
        |p| {
            sqlx::query(&state.pool.sql(
                r#"UPDATE gb_platform SET
                       server_gb_domain = COALESCE(?, server_gb_domain),
                       device_ip = COALESCE(?, device_ip),
                       device_port = COALESCE(?, device_port),
                       civil_code = COALESCE(?, civil_code),
                       manufacturer = COALESCE(?, manufacturer),
                       model = COALESCE(?, model),
                       address = COALESCE(?, address),
                       ptz = COALESCE(?, ptz),
                       rtcp = COALESCE(?, rtcp),
                       character_set = COALESCE(?, character_set),
                       catalog_group = COALESCE(?, catalog_group),
                       secrecy = COALESCE(?, secrecy),
                       as_message_channel = COALESCE(?, as_message_channel),
                       auto_push_channel = COALESCE(?, auto_push_channel),
                       catalog_with_platform = COALESCE(?, catalog_with_platform),
                       catalog_with_group = COALESCE(?, catalog_with_group),
                       catalog_with_region = COALESCE(?, catalog_with_region),
                       send_stream_ip = COALESCE(?, send_stream_ip),
                       enable = COALESCE(?, enable),
                       expires = COALESCE(?, expires),
                       keep_timeout = COALESCE(?, keep_timeout)
                       WHERE server_gb_id = ?"#,
            ))
            .bind(body.server_gb_domain.as_deref())
            .bind(body.device_ip.as_deref())
            .bind(body.device_port.as_deref())
            .bind(body.civil_code.as_deref())
            .bind(body.manufacturer.as_deref())
            .bind(body.model.as_deref())
            .bind(body.address.as_deref())
            .bind(body.ptz)
            .bind(body.rtcp)
            .bind(body.character_set.as_deref())
            .bind(body.catalog_group)
            .bind(body.secrecy)
            .bind(body.as_message_channel)
            .bind(body.auto_push_channel)
            .bind(body.catalog_with_platform)
            .bind(body.catalog_with_group)
            .bind(body.catalog_with_region)
            .bind(body.send_stream_ip.as_deref())
            .bind(body.enable)
            .bind(body.expires.as_deref())
            .bind(body.keep_timeout.as_deref())
            .bind(&server_gb_id)
            .execute(p)
        },
    )?;

    let mut created_id: Option<i32> = None;
    if let Some(platform) = platform_db::get_by_server_gb_id(&state.pool, &server_gb_id).await? {
        created_id = Some(platform.id);
        let registered = sync_platform_registration(&state, &platform).await?;
        if registered && platform.auto_push_channel.unwrap_or(false) {
            refresh_platform_catalog(&state, platform.id as i64).await?;
        }
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        // 回传新建平台的标识：前端拿到后可直接定位/刷新该行，
        // 也便于脚本化验证（此前只回 name）。
        "id": created_id,
        "serverGBId": server_gb_id,
        "name": name,
        "message": "平台添加成功",
        "code": 0
    }))))
}

/// POST /api/platform/update
#[utoipa::path(
    post,
    path = "/api/platform/update",
    tag = "platform",
    operation_id = "api_platform_update",
    summary = "更新级联平台配置",
    request_body = PlatformAddBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<PlatformAddBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id = body.id.unwrap_or(0);
    if id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "message": "平台ID无效",
            "code": 1
        }))));
    }

    let name = body.name.as_deref();
    let server_gb_id = body.server_gb_id.as_deref();
    let server_ip = body.server_host.as_deref();
    let server_port = validate_server_port(body.server_port)?;
    let device_gb_id = body.device_gb_id.as_deref();
    let transport = body.transport.as_deref();
    let username = body.username.as_deref();
    let password = body.password.as_deref();

    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    // 命中 0 行 = 平台不存在 → 回 404。此前丢弃返回值、回 200「平台更新成功」，
    // 是**假成功**：紧接着的 `get_by_id()` 返回 None → `sync_platform_registration`
    // 被跳过，级联注册状态从未被触碰，用户却看到「更新成功」。
    let affected = platform_db::update(
        &state.pool,
        id,
        name,
        server_gb_id,
        server_ip,
        server_port,
        device_gb_id,
        transport,
        username,
        password,
        &now,
    )
    .await?;
    crate::handlers::require_affected(affected, "平台", id)?;

    crate::dispatch_exec_dialect!(
        state.pool,
        |p| {
            sqlx::query(
                r#"UPDATE gb_platform SET
                       server_gb_domain = COALESCE($1, server_gb_domain),
                       device_ip = COALESCE($2, device_ip),
                       device_port = COALESCE($3, device_port),
                       civil_code = COALESCE($4, civil_code),
                       manufacturer = COALESCE($5, manufacturer),
                       model = COALESCE($6, model),
                       address = COALESCE($7, address),
                       ptz = COALESCE($8, ptz),
                       rtcp = COALESCE($9, rtcp),
                       character_set = COALESCE($10, character_set),
                       catalog_group = COALESCE($11, catalog_group),
                       secrecy = COALESCE($12, secrecy),
                       as_message_channel = COALESCE($13, as_message_channel),
                       auto_push_channel = COALESCE($14, auto_push_channel),
                       catalog_with_platform = COALESCE($15, catalog_with_platform),
                       catalog_with_group = COALESCE($16, catalog_with_group),
                       catalog_with_region = COALESCE($17, catalog_with_region),
                       send_stream_ip = COALESCE($18, send_stream_ip),
                       enable = COALESCE($19, enable),
                       expires = COALESCE($20, expires),
                       keep_timeout = COALESCE($21, keep_timeout),
                       update_time = $22
                       WHERE id = $23"#,
            )
            .bind(body.server_gb_domain.as_deref())
            .bind(body.device_ip.as_deref())
            .bind(body.device_port.as_deref())
            .bind(body.civil_code.as_deref())
            .bind(body.manufacturer.as_deref())
            .bind(body.model.as_deref())
            .bind(body.address.as_deref())
            .bind(body.ptz)
            .bind(body.rtcp)
            .bind(body.character_set.as_deref())
            .bind(body.catalog_group)
            .bind(body.secrecy)
            .bind(body.as_message_channel)
            .bind(body.auto_push_channel)
            .bind(body.catalog_with_platform)
            .bind(body.catalog_with_group)
            .bind(body.catalog_with_region)
            .bind(body.send_stream_ip.as_deref())
            .bind(body.enable)
            .bind(body.expires.as_deref())
            .bind(body.keep_timeout.as_deref())
            .bind(&now)
            .bind(id)
            .execute(p)
        },
        |p| {
            sqlx::query(&state.pool.sql(
                r#"UPDATE gb_platform SET
                       server_gb_domain = COALESCE(?, server_gb_domain),
                       device_ip = COALESCE(?, device_ip),
                       device_port = COALESCE(?, device_port),
                       civil_code = COALESCE(?, civil_code),
                       manufacturer = COALESCE(?, manufacturer),
                       model = COALESCE(?, model),
                       address = COALESCE(?, address),
                       ptz = COALESCE(?, ptz),
                       rtcp = COALESCE(?, rtcp),
                       character_set = COALESCE(?, character_set),
                       catalog_group = COALESCE(?, catalog_group),
                       secrecy = COALESCE(?, secrecy),
                       as_message_channel = COALESCE(?, as_message_channel),
                       auto_push_channel = COALESCE(?, auto_push_channel),
                       catalog_with_platform = COALESCE(?, catalog_with_platform),
                       catalog_with_group = COALESCE(?, catalog_with_group),
                       catalog_with_region = COALESCE(?, catalog_with_region),
                       send_stream_ip = COALESCE(?, send_stream_ip),
                       enable = COALESCE(?, enable),
                       expires = COALESCE(?, expires),
                       keep_timeout = COALESCE(?, keep_timeout),
                       update_time = ?
                       WHERE id = ?"#,
            ))
            .bind(body.server_gb_domain.as_deref())
            .bind(body.device_ip.as_deref())
            .bind(body.device_port.as_deref())
            .bind(body.civil_code.as_deref())
            .bind(body.manufacturer.as_deref())
            .bind(body.model.as_deref())
            .bind(body.address.as_deref())
            .bind(body.ptz)
            .bind(body.rtcp)
            .bind(body.character_set.as_deref())
            .bind(body.catalog_group)
            .bind(body.secrecy)
            .bind(body.as_message_channel)
            .bind(body.auto_push_channel)
            .bind(body.catalog_with_platform)
            .bind(body.catalog_with_group)
            .bind(body.catalog_with_region)
            .bind(body.send_stream_ip.as_deref())
            .bind(body.enable)
            .bind(body.expires.as_deref())
            .bind(body.keep_timeout.as_deref())
            .bind(&now)
            .bind(id)
            .execute(p)
        },
        |p| {
            sqlx::query(&state.pool.sql(
                r#"UPDATE gb_platform SET
                       server_gb_domain = COALESCE(?, server_gb_domain),
                       device_ip = COALESCE(?, device_ip),
                       device_port = COALESCE(?, device_port),
                       civil_code = COALESCE(?, civil_code),
                       manufacturer = COALESCE(?, manufacturer),
                       model = COALESCE(?, model),
                       address = COALESCE(?, address),
                       ptz = COALESCE(?, ptz),
                       rtcp = COALESCE(?, rtcp),
                       character_set = COALESCE(?, character_set),
                       catalog_group = COALESCE(?, catalog_group),
                       secrecy = COALESCE(?, secrecy),
                       as_message_channel = COALESCE(?, as_message_channel),
                       auto_push_channel = COALESCE(?, auto_push_channel),
                       catalog_with_platform = COALESCE(?, catalog_with_platform),
                       catalog_with_group = COALESCE(?, catalog_with_group),
                       catalog_with_region = COALESCE(?, catalog_with_region),
                       send_stream_ip = COALESCE(?, send_stream_ip),
                       enable = COALESCE(?, enable),
                       expires = COALESCE(?, expires),
                       keep_timeout = COALESCE(?, keep_timeout),
                       update_time = ?
                       WHERE id = ?"#,
            ))
            .bind(body.server_gb_domain.as_deref())
            .bind(body.device_ip.as_deref())
            .bind(body.device_port.as_deref())
            .bind(body.civil_code.as_deref())
            .bind(body.manufacturer.as_deref())
            .bind(body.model.as_deref())
            .bind(body.address.as_deref())
            .bind(body.ptz)
            .bind(body.rtcp)
            .bind(body.character_set.as_deref())
            .bind(body.catalog_group)
            .bind(body.secrecy)
            .bind(body.as_message_channel)
            .bind(body.auto_push_channel)
            .bind(body.catalog_with_platform)
            .bind(body.catalog_with_group)
            .bind(body.catalog_with_region)
            .bind(body.send_stream_ip.as_deref())
            .bind(body.enable)
            .bind(body.expires.as_deref())
            .bind(body.keep_timeout.as_deref())
            .bind(&now)
            .bind(id)
            .execute(p)
        },
    )?;

    if let Some(platform) = platform_db::get_by_id(&state.pool, id).await? {
        let registered = sync_platform_registration(&state, &platform).await?;
        if registered && platform.auto_push_channel.unwrap_or(false) {
            refresh_platform_catalog(&state, platform.id as i64).await?;
        }
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "message": "平台更新成功",
        "code": 0
    }))))
}

/// DELETE /api/platform/delete
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PlatformDeleteQuery {
    pub id: Option<i64>,
    /// 兼容按国标 ID 删除（本仓库的冒烟脚本/旧调用方会传它）。
    ///
    /// 此前这里只声明了 `id`，传 `serverGBId` 会被 serde 静默忽略，
    /// 而 handler 又无条件回 `{"code":0,"message":"平台删除成功","id":0}`
    /// —— **一个什么都没删的假成功**（实测删前删后 `gb_platform` 行数不变）。
    #[serde(alias = "serverGBId", alias = "serverGbId", alias = "serverGBID")]
    pub server_gb_id: Option<String>,
}

#[utoipa::path(
    delete,
    path = "/api/platform/delete",
    tag = "platform",
    operation_id = "api_platform_delete",
    summary = "删除级联平台",
    params(
        PlatformDeleteQuery,
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_delete(
    State(state): State<AppState>,
    Query(q): Query<PlatformDeleteQuery>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    // 先按主键、再按国标 ID 定位；两者都定位不到就直接报错，
    // 绝不返回"删除成功"。
    let mut platform = None;
    if let Some(id) = q.id.filter(|id| *id > 0) {
        platform = platform_db::get_by_id(&state.pool, id).await?;
    }
    if platform.is_none() {
        if let Some(gb_id) = q
            .server_gb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            platform = platform_db::get_by_server_gb_id(&state.pool, gb_id).await?;
        }
    }
    let platform = platform.ok_or_else(|| {
        AppError::business(
            ErrorCode::Error404,
            format!("平台不存在: id={:?} serverGBId={:?}", q.id, q.server_gb_id),
        )
    })?;
    let id = platform.id as i64;

    if platform.status.unwrap_or(false) {
        let _ = sync_platform_registration(
            &state,
            &Platform {
                enable: Some(false),
                ..platform.clone()
            },
        )
        .await;
    }
    // 修正：级联删除失败被 `let _ =` 吞掉时，平台行会被删掉但 gb_platform_channel
    // 里还留着一批指向不存在平台的孤儿行。必须传播。
    platform_channel::batch_delete_by_platform(&state.pool, id)
        .await
        .map_err(|e| {
            AppError::business(ErrorCode::Error500, format!("删除平台通道关联失败: {}", e))
        })?;
    let affected = platform_db::delete_by_id(&state.pool, id).await?;
    crate::handlers::require_affected(affected, "平台", id)?;
    Ok(Json(ApiResult::success(serde_json::json!({
        "id": id,
        "message": "平台删除成功",
        "code": 0
    }))))
}

/// GET /api/platform/exit/:serverGBId —— 向上级平台发送 **Expires: 0** 的注销 REGISTER
///
/// 此前这里按 `device_gb_id` 查库、只回一个"是否存在"的布尔值，**没有任何注销动作**；
/// 而前端按钮写的是「注销」并始终弹「注销请求已发送」，参数传的又是 `serverGBId`，
/// 两列对不上 ⇒ 恒为 false、功能完全对不上号。
///
/// 早期实现的同名接口确实只做"国标ID是否已存在"的校验（前端用它防重复），但本平台的
/// 按钮语义就是真注销，因此这里做实事：发注销报文 + 把 `enable`/`status` 落成 false
/// —— 只发报文不改 `enable` 的话，下一个注册周期会立刻把它注册回去，
/// 用户看到"注销成功"却仍然在线。
#[utoipa::path(
    get,
    path = "/api/platform/exit/{device_gb_id}",
    tag = "platform",
    operation_id = "api_platform_exit_device_gb_id",
    summary = "向上级平台发送注销 REGISTER（Expires: 0）",
    params(
        ("device_gb_id" = String, Path, description = "路径参数 device_gb_id"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_exit(
    State(state): State<AppState>,
    Path(server_gb_id): Path<String>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let server_gb_id = server_gb_id.trim().to_string();
    let platform = platform_db::get_by_server_gb_id(&state.pool, &server_gb_id)
        .await?
        .ok_or_else(|| {
            AppError::business(ErrorCode::Error404, format!("平台不存在: {server_gb_id}"))
        })?;

    let mut sip_warning: Option<String> = None;
    match state
        .sip_server
        .as_ref()
        .and_then(|sip| sip.cascade_registrar())
    {
        Some(registrar) => {
            if let Err(e) = registrar.unregister_and_remove(&server_gb_id, 0).await {
                tracing::warn!(
                    "向 {} 发送注销 REGISTER 失败（仍置为停用）: {}",
                    server_gb_id,
                    e
                );
                sip_warning = Some(e);
            }
        }
        None => {
            tracing::warn!("级联注册器未就绪，{} 仅置为停用", server_gb_id);
            sip_warning = Some("级联注册器未就绪".to_string());
        }
    }

    // 停用 + 离线：不用 `sync_platform_registration` 是因为它会在 enable=false 时
    // 再调一次 unregister（我们已经发过了），这里只需要落库状态。
    //
    // 查询必须包进 `dispatch_exec!`：`db::Pool` 是运行期多态的枚举，不是 `Executor`。
    let sql = state
        .pool
        .sql("UPDATE gb_platform SET enable = ?, status = ? WHERE id = ?");
    crate::dispatch_exec!(&state.pool, |p| {
        sqlx::query(&sql)
            .bind(false)
            .bind(false)
            .bind(platform.id)
            .execute(p)
    })
    .map_err(|e| AppError::business(ErrorCode::Error500, format!("更新平台状态失败: {e}")))?;

    Ok(Json(ApiResult::success(serde_json::json!({
        "id": platform.id,
        "serverGBId": server_gb_id,
        "exited": true,
        "sipWarning": sip_warning,
        "message": "注销请求已发送，平台已置为停用"
    }))))
}

// ========== 平台通道操作 ==========

/// POST /api/platform/channel/add
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PlatformChannelAddBody {
    #[serde(alias = "platformId")]
    pub platform_id: Option<i64>,
    #[serde(alias = "channelIds")]
    pub channel_ids: Option<Vec<String>>,
    pub all: Option<bool>,
}

#[utoipa::path(
    post,
    path = "/api/platform/channel/add",
    tag = "platform",
    operation_id = "api_platform_channel_add",
    summary = "向级联平台添加（共享）通道",
    request_body = PlatformChannelAddBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_channel_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<PlatformChannelAddBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let platform_id = body.platform_id.unwrap_or(0);
    if platform_id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "message": "平台ID无效",
            "code": 1
        }))));
    }

    let platform = platform_db::get_by_id(&state.pool, platform_id).await?;
    let mut added_count = 0;
    let mut pushed_channels = Vec::new();
    if body.all == Some(true) {
        // 这条 SQL 三方言只有占位符不同 → 一份文本 + `pool.sql()` 改写。
        // 取行用 `query_as`（动态行的类型是方言相关的，放进 `dispatch!` 会炸）。
        let sql = state.pool.sql(
            "SELECT id, gb_device_id FROM gb_device_channel WHERE id NOT IN (SELECT device_channel_id FROM gb_platform_channel WHERE platform_id = ?)",
        );
        let rows: Vec<DeviceChannelRef> = crate::dispatch!(&state.pool, |p| {
            sqlx::query_as::<_, DeviceChannelRef>(&sql)
                .bind(platform_id as i32)
                .fetch_all(p)
        })?;
        for row in rows {
            let channel_db_id = row.id as i64;
            if channel_db_id > 0
                && platform_channel::add(&state.pool, platform_id, channel_db_id)
                    .await
                    .is_ok()
            {
                added_count += 1;
                if let Some(gb_device_id) = row.gb_device_id {
                    pushed_channels.push(gb_device_id);
                }
            }
        }
    } else if let Some(channel_ids) = body.channel_ids.clone() {
        for channel_id_str in channel_ids {
            // `CAST(id AS TEXT)` 在 MySQL 上不认（要用 `CHAR`）→ 方言专属 SQL。
            let row: Option<DeviceChannelRef> = crate::dispatch_dialect!(
                state.pool,
                |p| {
                    sqlx::query_as::<_, DeviceChannelRef>("SELECT id, gb_device_id FROM gb_device_channel WHERE gb_device_id = $1 OR CAST(id AS TEXT) = $1 LIMIT 1")
                                    .bind(&channel_id_str)
                                    .fetch_optional(p)
                                    .await?
                },
                |p| {
                    sqlx::query_as::<_, DeviceChannelRef>(&state.pool.sql("SELECT id, gb_device_id FROM gb_device_channel WHERE gb_device_id = ? OR CAST(id AS CHAR) = ? LIMIT 1"))
                                    .bind(&channel_id_str)
                                    .bind(&channel_id_str)
                                    .fetch_optional(p)
                                    .await?
                },
                |p| {
                    sqlx::query_as::<_, DeviceChannelRef>(&state.pool.sql("SELECT id, gb_device_id FROM gb_device_channel WHERE gb_device_id = ? OR CAST(id AS TEXT) = ? LIMIT 1"))
                                    .bind(&channel_id_str)
                                    .bind(&channel_id_str)
                                    .fetch_optional(p)
                                    .await?
                },
            );
            if let Some(row) = row {
                let channel_db_id = row.id as i64;
                if channel_db_id > 0
                    && platform_channel::add(&state.pool, platform_id, channel_db_id)
                        .await
                        .is_ok()
                {
                    added_count += 1;
                    pushed_channels.push(row.gb_device_id.unwrap_or(channel_id_str));
                }
            }
        }
    }

    if let Some(platform) = platform {
        if platform.enable.unwrap_or(false) && !platform.status.unwrap_or(false) {
            let _ = sync_platform_registration(&state, &platform).await?;
        }
        if platform.auto_push_channel.unwrap_or(false) {
            let _ = push_platform_channels(&state, &platform, &pushed_channels).await?;
        } else if added_count > 0 {
            refresh_platform_catalog(&state, platform_id).await?;
        }
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "platformId": platform_id,
        "addedCount": added_count,
        "message": "通道添加成功",
        "code": 0
    }))))
}

/// POST /api/platform/channel/device/add - 添加设备的所有通道
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PlatformChannelDeviceBody {
    #[serde(alias = "platformId")]
    pub platform_id: Option<i64>,
    #[serde(alias = "deviceIds")]
    pub device_ids: Option<Vec<String>>,
}

#[utoipa::path(
    post,
    path = "/api/platform/channel/device/add",
    tag = "platform",
    operation_id = "api_platform_channel_device_add",
    summary = "批量共享某设备的全部通道",
    request_body = PlatformChannelDeviceBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_channel_device_add(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<PlatformChannelDeviceBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let platform_id = body.platform_id.unwrap_or(0);
    if platform_id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "message": "平台ID无效",
            "code": 1
        }))));
    }

    let device_ids = body.device_ids.unwrap_or_default();
    let platform = platform_db::get_by_id(&state.pool, platform_id).await?;
    let mut added_count = 0;
    let mut pushed_channels = Vec::new();

    for device_id in device_ids {
        let channels = db_device::list_channels_for_device(&state.pool, &device_id).await?;

        for channel in channels {
            let channel_db_id = channel.id as i64;
            if channel_db_id > 0 {
                if platform_channel::add(&state.pool, platform_id, channel_db_id)
                    .await
                    .is_ok()
                {
                    added_count += 1;
                    pushed_channels.push(
                        channel
                            .gb_device_id
                            .clone()
                            .unwrap_or_else(|| channel_db_id.to_string()),
                    );
                }
            }
        }
    }

    if let Some(platform) = platform {
        if platform.enable.unwrap_or(false) && !platform.status.unwrap_or(false) {
            let _ = sync_platform_registration(&state, &platform).await?;
        }
        if platform.auto_push_channel.unwrap_or(false) {
            let _ = push_platform_channels(&state, &platform, &pushed_channels).await?;
        } else if added_count > 0 {
            refresh_platform_catalog(&state, platform_id).await?;
        }
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "platformId": platform_id,
        "addedCount": added_count,
        "message": "设备通道添加成功",
        "code": 0
    }))))
}

/// POST /api/platform/channel/device/remove - 移除设备的所有通道
#[utoipa::path(
    post,
    path = "/api/platform/channel/device/remove",
    tag = "platform",
    operation_id = "api_platform_channel_device_remove",
    summary = "取消共享某设备的全部通道",
    request_body = PlatformChannelDeviceBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_channel_device_remove(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<PlatformChannelDeviceBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let platform_id = body.platform_id.unwrap_or(0);
    if platform_id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "message": "平台ID无效",
            "code": 1
        }))));
    }

    let device_ids = body.device_ids.unwrap_or_default();
    let mut removed_count = 0;

    for device_id in device_ids {
        let channels = db_device::list_channels_for_device(&state.pool, &device_id).await?;

        for channel in channels {
            let channel_db_id = channel.id as i64;
            if channel_db_id > 0
                && platform_channel::delete_by_device_channel_id(
                    &state.pool,
                    platform_id,
                    channel_db_id,
                )
                .await
                .is_ok()
            {
                removed_count += 1;
            }
        }
    }

    if removed_count > 0 {
        refresh_platform_catalog(&state, platform_id).await?;
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "platformId": platform_id,
        "removedCount": removed_count,
        "message": "设备通道移除成功",
        "code": 0
    }))))
}

/// DELETE /api/platform/channel/remove
#[utoipa::path(
    delete,
    path = "/api/platform/channel/remove",
    tag = "platform",
    operation_id = "api_platform_channel_remove",
    summary = "取消共享通道",
    request_body = PlatformChannelAddBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_channel_remove(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<PlatformChannelAddBody>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let platform_id = body.platform_id.unwrap_or(0);
    if platform_id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "message": "平台ID无效",
            "code": 1
        }))));
    }

    let mut removed_count = 0;
    if body.all == Some(true) {
        removed_count =
            platform_channel::batch_delete_by_platform(&state.pool, platform_id).await? as i32;
    } else if let Some(channel_ids) = body.channel_ids {
        for channel_id_str in channel_ids {
            // `CAST(id AS TEXT)` 在 MySQL 上不认（要用 `CHAR`）→ 方言专属 SQL。
            let row: Option<i32> = crate::dispatch_dialect!(
                state.pool,
                |p| {
                    sqlx::query_scalar::<_, i32>("SELECT id FROM gb_device_channel WHERE gb_device_id = $1 OR CAST(id AS TEXT) = $1 LIMIT 1")
                                    .bind(&channel_id_str)
                                    .fetch_optional(p)
                                    .await?
                },
                |p| {
                    sqlx::query_scalar::<_, i32>(&state.pool.sql("SELECT id FROM gb_device_channel WHERE gb_device_id = ? OR CAST(id AS CHAR) = ? LIMIT 1"))
                                    .bind(&channel_id_str)
                                    .bind(&channel_id_str)
                                    .fetch_optional(p)
                                    .await?
                },
                |p| {
                    sqlx::query_scalar::<_, i32>(&state.pool.sql("SELECT id FROM gb_device_channel WHERE gb_device_id = ? OR CAST(id AS TEXT) = ? LIMIT 1"))
                                    .bind(&channel_id_str)
                                    .bind(&channel_id_str)
                                    .fetch_optional(p)
                                    .await?
                },
            );
            if let Some(channel_id) = row {
                removed_count += platform_channel::delete_by_device_channel_id(
                    &state.pool,
                    platform_id,
                    channel_id as i64,
                )
                .await? as i32;
            }
        }
    }

    if removed_count > 0 {
        refresh_platform_catalog(&state, platform_id).await?;
    }

    // 这是批量操作，回计数而不是报错；但文案要如实 —— 一条都没移除时写「移除成功」
    // 会误导没去看 `removedCount` 的调用方。
    let message = if removed_count > 0 {
        "通道移除成功"
    } else {
        "没有通道被移除"
    };
    Ok(Json(ApiResult::success(serde_json::json!({
        "platformId": platform_id,
        "removedCount": removed_count,
        "message": message,
        "code": 0
    }))))
}

/// POST /api/platform/channel/custom/update
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PlatformChannelCustomUpdate {
    pub id: Option<i64>,
    pub name: Option<String>,
    #[serde(alias = "customName")]
    pub custom_name: Option<String>,
    #[serde(alias = "customDeviceId")]
    pub custom_device_id: Option<String>,
    pub custom_info: Option<String>,
}

/// 内部工具 — 按 feature 分发不同 SQL；sqlite 路径下部分参数仅在 cfg(postgres/mysql) 中使用
#[allow(unused_variables)]
#[utoipa::path(
    post,
    path = "/api/platform/channel/custom/update",
    tag = "platform",
    operation_id = "api_platform_channel_custom_update",
    summary = "更新共享通道的自定义字段",
    request_body = PlatformChannelCustomUpdate,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_channel_custom_update(
    State(state): State<AppState>,
    JsonOrEnvelope(body): JsonOrEnvelope<PlatformChannelCustomUpdate>,
) -> Result<Json<ApiResult<serde_json::Value>>, AppError> {
    let id = body.id.unwrap_or(0);
    if id <= 0 {
        return Ok(Json(ApiResult::success(serde_json::json!({
            "message": "通道ID无效",
            "code": 1
        }))));
    }

    let custom_name = body.custom_name.as_deref().or(body.name.as_deref());
    let custom_info = body.custom_info.as_deref();

    let ch = platform_channel::get_by_id(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::business(ErrorCode::Error404, format!("通道不存在: id={id}")))?;

    if custom_name.is_some() || custom_info.is_some() || body.custom_device_id.is_some() {
        platform_channel::update_custom_fields(
            &state.pool,
            id,
            custom_name,
            custom_info,
            body.custom_device_id.as_deref().map(str::trim),
        )
        .await?;
    }
    if let Some(platform_id) = ch.platform_id {
        refresh_platform_catalog(&state, i64::from(platform_id)).await?;
    }

    Ok(Json(ApiResult::success(serde_json::json!({
        "id": id,
        "message": "自定义通道更新成功",
        "code": 0
    }))))
}

fn catalog_gb_id(value: Option<&str>) -> Result<Option<&str>, AppError> {
    let Some(value) = value.map(str::trim) else {
        return Ok(None);
    };
    if value.len() != 20 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AppError::business(
            ErrorCode::Error400,
            "目录国标编码必须为 20 位数字",
        ));
    }
    Ok(Some(value))
}

/// POST /api/platform/catalog/add (used in catalogEdit.vue, commonChannelEditDialog.vue)
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CatalogAddBody {
    pub id: Option<i64>,
    pub gb_id: Option<String>,
    pub name: Option<String>,
    /// 前端（含归档的 legacy 前端）提交的是 `parentId`
    #[serde(alias = "parent")]
    pub parent_id: Option<String>,
    pub civil_code: Option<String>,
    pub business_group: Option<String>,
    pub platform_id: Option<i64>,
}

/// POST /api/platform/catalog/add
///
/// 2026-09-12 修复（此前有三重缺陷，等于**必然失败却报告成功**）：
/// 1. `gb_platform_catalog` 表在**三份 schema 中都不存在**
/// 2. **没有 `sqlite` 分支** —— 默认 SQLite 部署下该端点什么都不做
/// 3. INSERT 的错误被 `let _ =` 忽略，却始终返回「目录添加成功」
#[utoipa::path(
    post,
    path = "/api/platform/catalog/add",
    tag = "platform",
    operation_id = "api_platform_catalog_add",
    summary = "向级联平台添加目录节点",
    request_body = CatalogAddBody,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn catalog_add(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    JsonOrEnvelope(body): JsonOrEnvelope<CatalogAddBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    let gb_id = catalog_gb_id(body.gb_id.as_deref())?;
    if gb_id.is_some() {
        super::authz::require_admin(&state, &headers).await?;
    }
    let name = body.name.clone().unwrap_or_default();
    let parent = body.parent_id.clone().unwrap_or_default();
    let civil_code = body.civil_code.clone().unwrap_or_default();
    let business_group = body.business_group.clone().unwrap_or_default();
    let platform_id = body.platform_id.unwrap_or(0);
    if name.trim().is_empty() {
        return Err(AppError::business(ErrorCode::Error400, "缺少 name"));
    }
    tracing::info!(
        "platform catalog add: name={:?}, parent={}, civil_code={}, platform_id={}",
        name,
        parent,
        civil_code,
        platform_id
    );
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

    // `pool.sql()` 在**运行期**改写占位符：postgres → `$1..$7`，mysql / sqlite → 原样 `?`。
    // 此前是 `cfg!(feature = "postgres")` 的 if/else **两份手写 SQL** —— 两份必须同步改，
    // 漏改一份就在某个方言上炸；现在只有一份文本，占位符由 `pool.sql()` 统一处理。
    let sql = state.pool.sql(
        "INSERT INTO gb_platform_catalog (gb_id, name, parent, civil_code, business_group, platform_id, create_time, update_time) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    );
    let affected = crate::dispatch_exec!(&state.pool, |p| {
        sqlx::query(&sql)
            .bind(gb_id)
            .bind(&name)
            .bind(&parent)
            .bind(&civil_code)
            .bind(&business_group)
            .bind(platform_id)
            .bind(&now)
            .bind(&now)
            .execute(p)
    })
    .map_err(|error| {
        if error
            .as_database_error()
            .is_some_and(|e| e.is_unique_violation())
        {
            AppError::business(ErrorCode::Error400, "该平台已使用此目录国标编码")
        } else {
            AppError::from(error)
        }
    })?
    .rows_affected();

    // 推送上级平台属尽力而为：本地已落库，推送失败只告警不失败
    if platform_id > 0 {
        if let Err(e) = refresh_platform_catalog(&state, platform_id).await {
            tracing::warn!("目录已写入，但刷新上级平台目录失败: {}", e);
        }
    }
    Ok(Json(serde_json::json!({
        "code": 0,
        "msg": "目录添加成功",
        "affected": affected,
    })))
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CatalogAddBodyEdit {
    pub id: Option<i64>,
    pub gb_id: Option<String>,
    pub name: Option<String>,
    #[serde(alias = "parent")]
    pub parent_id: Option<String>,
    pub civil_code: Option<String>,
    pub business_group: Option<String>,
    pub platform_id: Option<i64>,
}

/// POST /api/platform/catalog/edit (used in catalogEdit.vue, commonChannelEditDialog.vue)
///
/// 与 `catalog_add` 同样的问题已一并修复：补 sqlite 分支、传播错误、不再空转报成功。
#[allow(unused_variables)]
#[utoipa::path(
    post,
    path = "/api/platform/catalog/edit",
    tag = "platform",
    operation_id = "api_platform_catalog_edit",
    summary = "修改级联平台目录节点",
    request_body = CatalogAddBodyEdit,
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn catalog_edit(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    JsonOrEnvelope(body): JsonOrEnvelope<CatalogAddBodyEdit>,
) -> Result<Json<serde_json::Value>, AppError> {
    let id = body.id.unwrap_or(0);
    if id <= 0 {
        // 无 id 时退化为新增（保持既有语义），但**必须传播错误**
        let add_body = CatalogAddBody {
            id: None,
            gb_id: body.gb_id.clone(),
            name: body.name.clone(),
            parent_id: body.parent_id.clone(),
            civil_code: body.civil_code.clone(),
            business_group: body.business_group.clone(),
            platform_id: body.platform_id,
        };
        let Json(_) = catalog_add(State(state.clone()), headers, JsonOrEnvelope(add_body)).await?;
        return Ok(Json(
            serde_json::json!({ "code": 0, "msg": "目录编辑成功" }),
        ));
    }
    // 保留 Option：`unwrap_or_default()` 会把没传的字段变成**空串**，而空串不是
    // NULL —— `COALESCE(?, col)` 于是把库里已有的值清空（编辑弹窗只要没带
    // `parentId` 就把上级目录清掉）。
    let gb_id = catalog_gb_id(body.gb_id.as_deref())?;
    if gb_id.is_some() {
        super::authz::require_admin(&state, &headers).await?;
    }
    let name = body.name.clone();
    let parent = body.parent_id.clone();
    let civil_code = body.civil_code.clone();
    let business_group = body.business_group.clone();
    let platform_id = body.platform_id;
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

    // 同上：`pool.sql()` 在运行期统一改写占位符，不再手写两份 SQL。
    let sql = state.pool.sql(
        "UPDATE gb_platform_catalog SET gb_id = COALESCE(?, gb_id), name = COALESCE(?, name), parent = COALESCE(?, parent), \
         civil_code = COALESCE(?, civil_code), business_group = COALESCE(?, business_group), \
         platform_id = COALESCE(?, platform_id), update_time = ? WHERE id = ?",
    );
    let affected = crate::dispatch_exec!(&state.pool, |p| {
        sqlx::query(&sql)
            .bind(gb_id)
            .bind(name.as_deref())
            .bind(parent.as_deref())
            .bind(civil_code.as_deref())
            .bind(business_group.as_deref())
            .bind(platform_id)
            .bind(&now)
            .bind(id)
            .execute(p)
    })
    .map_err(|error| {
        if error
            .as_database_error()
            .is_some_and(|e| e.is_unique_violation())
        {
            AppError::business(ErrorCode::Error400, "该平台已使用此目录国标编码")
        } else {
            AppError::from(error)
        }
    })?
    .rows_affected();

    if affected == 0 {
        return Err(AppError::business(
            ErrorCode::Error404,
            format!("目录不存在: id={}", id),
        ));
    }
    if let Some(pid) = platform_id.filter(|v| *v > 0) {
        if let Err(e) = refresh_platform_catalog(&state, pid).await {
            tracing::warn!("目录已更新，但刷新上级平台目录失败: {}", e);
        }
    }
    Ok(Json(serde_json::json!({
        "code": 0,
        "msg": "目录编辑成功",
        "affected": affected,
    })))
}

/// GET /api/platform/info/:id
#[utoipa::path(
    get,
    path = "/api/platform/info/{id}",
    tag = "platform",
    operation_id = "api_platform_info_id",
    summary = "查看单个级联平台详情",
    params(
        ("id" = String, Path, description = "路径参数 id"),
    ),
    responses(
        (status = 200, description = "成功", body = ApiResult<serde_json::Value>),
        (status = 401, description = "未鉴权"),
    ),
    security(("access_token" = [])),
)]
pub async fn platform_info(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Json<ApiResult<serde_json::Value>> {
    let pid = id.parse::<i64>().unwrap_or(0);
    match crate::db::platform::get_by_id(&state.pool, pid).await {
        // 与列表共用同一份 JSON（此前只回 10 个字段，编辑弹窗按完整类型取值时
        // serverGBDomain / expires / keepTimeout 等全是 undefined）
        Ok(Some(p)) => {
            let channel_count = platform_channel::count_by_platform_id(&state.pool, p.id as i64)
                .await
                .unwrap_or(0);
            match platform_db::list_catalogs(&state.pool, p.id).await {
                Ok(catalogs) => {
                    let mut details = platform_row_json(&p, channel_count);
                    details["catalogs"] = serde_json::json!(catalogs);
                    Json(ApiResult::success(details))
                }
                Err(error) => {
                    tracing::error!(platform_id = p.id, %error, "读取平台目录失败");
                    Json(ApiResult::error("读取平台目录失败"))
                }
            }
        }
        Ok(None) => Json(ApiResult::error("Platform not found")),
        Err(e) => Json(ApiResult::error(format!("DB error: {}", e))),
    }
}

#[cfg(test)]
mod platform_contract_tests {
    use super::*;
    use crate::test_support::app_state;

    #[tokio::test]
    async fn malformed_rtp_open_response_closes_only_unique_requested_stream() {
        use std::sync::{Arc, Mutex};
        let opened = Arc::new(Mutex::new(Vec::<String>::new()));
        let closed = Arc::new(Mutex::new(Vec::<String>::new()));
        let (opens, closes) = (opened.clone(), closed.clone());
        let app = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(
                    move |Query(q): Query<std::collections::HashMap<String, String>>| {
                        let opens = opens.clone();
                        async move {
                            opens.lock().unwrap().push(q["stream_id"].clone());
                            axum::Json(serde_json::json!({"code":0}))
                        }
                    },
                ),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(
                    move |Query(q): Query<std::collections::HashMap<String, String>>| {
                        let closes = closes.clone();
                        async move {
                            closes.lock().unwrap().push(q["stream_id"].clone());
                            axum::Json(serde_json::json!({"code":0,"hit":1}))
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let http_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = app_state().await;
        let sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        let zlm = crate::zlm::ZlmClient::new("127.0.0.1", addr.port(), "test");
        for _ in 0..2 {
            assert!(start_cascade_stream(&sip, &zlm, "platform", "channel")
                .await
                .is_err());
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while closed.lock().unwrap().len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ambiguous open result leaked RTP servers");
        let open = opened.lock().unwrap().clone();
        let close = closed.lock().unwrap().clone();
        assert_ne!(open[0], open[1]);
        assert_eq!(
            open.iter()
                .cloned()
                .collect::<std::collections::HashSet<_>>(),
            close.into_iter().collect()
        );
        http_task.abort();
    }

    #[tokio::test]
    async fn cancelled_after_rtp_open_closes_allocation() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let opened = Arc::new(tokio::sync::Notify::new());
        let closed = Arc::new(AtomicUsize::new(0));
        let (signal, count) = (opened.clone(), closed.clone());
        let app = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(move || {
                    let signal = signal.clone();
                    async move {
                        signal.notify_one();
                        axum::Json(serde_json::json!({"code":0,"port":30001}))
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move || {
                    let count = count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code":0,"hit":1}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let http_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = app_state().await;
        let crate::db::Pool::Sqlite(pool) = &state.pool else {
            panic!("test requires sqlite")
        };
        let connection = pool.acquire().await.unwrap();
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let zlm = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", addr.port(), "test"));
        let request =
            tokio::spawn(
                async move { start_cascade_stream(&sip, &zlm, "platform", "channel").await },
            );
        tokio::time::timeout(std::time::Duration::from_secs(2), opened.notified())
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !request.is_finished(),
            "SIP database lookup must still be waiting"
        );
        request.abort();
        let _ = request.await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while closed.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("allocated RTP server leaked");
        drop(connection);
        http_task.abort();
    }

    #[tokio::test]
    async fn cancelled_during_rtp_open_closes_eventual_allocation() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let started = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let closed = Arc::new(AtomicUsize::new(0));
        let (s, p, c) = (started.clone(), proceed.clone(), closed.clone());
        let app = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(move || {
                    let (s, p) = (s.clone(), p.clone());
                    async move {
                        s.notify_one();
                        p.notified().await;
                        axum::Json(serde_json::json!({"code":0,"port":30001}))
                    }
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move || {
                    let c = c.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code":0,"hit":1}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let http_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = app_state().await;
        let sip = Arc::new(crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        ));
        let zlm = Arc::new(crate::zlm::ZlmClient::new("127.0.0.1", addr.port(), "test"));
        let request =
            tokio::spawn(
                async move { start_cascade_stream(&sip, &zlm, "platform", "channel").await },
            );
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        request.abort();
        let _ = request.await;
        proceed.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while closed.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("allocated RTP server leaked");
        http_task.abort();
    }

    #[tokio::test]
    async fn failed_cascade_invite_closes_allocated_rtp_server() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let closes = Arc::new(AtomicUsize::new(0));
        let observed = closes.clone();
        let app = axum::Router::new()
            .route(
                "/index/api/openRtpServer",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"code":0,"port":30001}))
                }),
            )
            .route(
                "/index/api/closeRtpServer",
                axum::routing::get(move || {
                    let observed = observed.clone();
                    async move {
                        observed.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({"code":0,"hit":1}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = app_state().await;
        let sip = crate::sip::SipServer::new(
            crate::config::SipConfig::default(),
            state.pool.clone(),
            None,
        );
        let zlm = crate::zlm::ZlmClient::new("127.0.0.1", addr.port(), "test");
        assert!(
            start_cascade_stream(&sip, &zlm, "missing-platform", "channel")
                .await
                .is_err()
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        task.abort();
    }

    /// **回归**：越界端口在**入库前**就必须被拒，不能靠发包处的 `as u16` 回绕。
    /// **回归（端点级）**：越界端口必须被**拒绝入库**。
    ///
    /// 修复前 `serverPort: 70000` 会原样入库，发包处再 `as u16` 静默回绕到
    /// **4464** —— REGISTER 打到一个完全不同的端口，而管理页仍回显 70000，
    /// 现场只能看到「无响应」，查不到根因。
    #[tokio::test]
    async fn platform_add_rejects_out_of_range_server_port() {
        let state = app_state().await;

        for bad in [70000, 65536, 0, -1] {
            let err = platform_add(
                State(state.clone()),
                JsonOrEnvelope(add_body(serde_json::json!({
                    "name": "越界端口", "serverGBId": "34020000002000000123",
                    "serverIp": "10.0.0.9", "serverPort": bad,
                }))),
            )
            .await
            .expect_err("越界端口必须被拒");
            assert!(
                matches!(err, AppError::Business(_, _)),
                "端口 {bad} 应回业务错误，实际 {err:?}"
            );
        }

        // 库里的确没有留下这些行
        let row = platform_db::get_by_server_gb_id(&state.pool, "34020000002000000123")
            .await
            .unwrap();
        assert!(row.is_none(), "越界端口不得入库");

        // 合法端口仍然可以正常新增（不能把功能改没了）
        let ok = platform_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(serde_json::json!({
                "name": "合法端口", "serverGBId": "34020000002000000124",
                "serverIp": "10.0.0.9", "serverPort": 5060,
            }))),
        )
        .await
        .expect("合法端口应能新增");
        assert_eq!(ok.0.code, 0, "msg={}", ok.0.msg);
    }

    #[test]
    fn server_port_range_is_validated_before_persisting() {
        assert_eq!(validate_server_port(None).unwrap(), None);
        assert_eq!(validate_server_port(Some(5060)).unwrap(), Some(5060));
        assert_eq!(validate_server_port(Some(1)).unwrap(), Some(1));
        assert_eq!(validate_server_port(Some(65535)).unwrap(), Some(65535));
        // 越界 → 400 业务错误
        for bad in [0, -1, 65536, 70000, i32::MAX] {
            assert!(
                validate_server_port(Some(bad)).is_err(),
                "端口 {bad} 必须被拒"
            );
        }
    }

    fn add_body(v: serde_json::Value) -> PlatformAddBody {
        serde_json::from_value(v).expect("PlatformAddBody 反序列化")
    }

    /// 前端用的是 `serverGBId`；历史上还出现过 `serverGbId` 的错误拼写。
    /// 三种写法都必须能绑上，否则库里写的是空串 —— 接口报成功、平台却不可用。
    #[test]
    fn add_body_binds_server_gb_id_and_realm_and_heartbeat() {
        let b = add_body(serde_json::json!({
            "name": "上级", "serverGBId": "34020000002000000009",
            "serverGBDomain": "3402000000", "serverIp": "10.0.0.9", "serverPort": 5060
        }));
        assert_eq!(b.server_gb_id.as_deref(), Some("34020000002000000009"));
        assert_eq!(b.server_gb_domain.as_deref(), Some("3402000000"));

        // 旧错误拼写仍然收下
        let legacy = add_body(serde_json::json!({
            "name": "x", "serverGbId": "34020000002000000008", "realm": "3402000001"
        }));
        assert_eq!(legacy.server_gb_id.as_deref(), Some("34020000002000000008"));
        assert_eq!(legacy.server_gb_domain.as_deref(), Some("3402000001"));

        // 心跳周期：`keepTimeout` 与旧前端的 `heartBeatInterval` 都要认
        let hb = add_body(serde_json::json!({"name": "x", "heartBeatInterval": 45}));
        assert_eq!(hb.keep_timeout.as_deref(), Some("45"));
        let kt = add_body(serde_json::json!({"name": "x", "keepTimeout": "90"}));
        assert_eq!(kt.keep_timeout.as_deref(), Some("90"));
    }

    /// `expires` 在请求体里可能是 int，Vue3 的 el-input-number 输出 number，
    /// 而这一列是 varchar —— 只认字符串会 422（请求进不到 handler）。
    #[test]
    fn add_body_accepts_numeric_and_string_expires() {
        let numeric = add_body(serde_json::json!({"name": "x", "expires": 3600}));
        assert_eq!(numeric.expires.as_deref(), Some("3600"));
        let stringy = add_body(serde_json::json!({"name": "x", "expires": "1800"}));
        assert_eq!(stringy.expires.as_deref(), Some("1800"));
        let missing = add_body(serde_json::json!({"name": "x"}));
        assert_eq!(missing.expires, None);

        let bad = serde_json::from_value::<PlatformAddBody>(serde_json::json!({
            "name": "x", "expires": {"nope": 1}
        }));
        assert!(
            bad.is_err(),
            "对象既不是数字也不是字符串，应报错而不是静默丢弃"
        );
    }

    #[test]
    fn int_or_string_emits_numbers_for_numeric_columns() {
        assert_eq!(
            int_or_string(&Some("3600".to_string())),
            serde_json::json!(3600)
        );
        assert_eq!(
            int_or_string(&Some("weird".to_string())),
            serde_json::json!("weird")
        );
        assert_eq!(int_or_string(&None), serde_json::Value::Null);
    }

    /// 新增：必填校验 + 重复国标ID 拒绝（此前空 server_gb_id 也回"成功"）。
    #[tokio::test]
    async fn platform_add_validates_and_persists_real_fields() {
        let state = app_state().await;

        let missing_gb = platform_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(
                serde_json::json!({"name": "没有国标ID", "serverIp": "10.0.0.1"}),
            )),
        )
        .await
        .expect_err("缺国标ID 应报错");
        assert!(matches!(missing_gb, AppError::Business(_, _)));

        let missing_ip = platform_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(serde_json::json!({
                "name": "x", "serverGBId": "34020000002000000009"
            }))),
        )
        .await
        .expect_err("缺 IP 应报错");
        assert!(matches!(missing_ip, AppError::Business(_, _)));

        let created = platform_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(serde_json::json!({
                "name": "上级平台", "serverGBId": "34020000002000000009",
                "serverGBDomain": "3402000000", "serverIp": "10.0.0.9", "serverPort": 5060,
                "deviceGBId": "34020000001320000001", "username": "u", "password": "p",
                "transport": "TCP", "expires": 1800, "keepTimeout": 45,
                "civilCode": "340200", "enable": true, "autoPushChannel": true
            }))),
        )
        .await
        .expect("新增平台");
        assert_eq!(created.0.code, 0, "msg={}", created.0.msg);

        let row = platform_db::get_by_server_gb_id(&state.pool, "34020000002000000009")
            .await
            .unwrap()
            .expect("库里有行");
        assert_eq!(row.server_gb_domain.as_deref(), Some("3402000000"));
        assert_eq!(row.server_ip.as_deref(), Some("10.0.0.9"));
        assert_eq!(row.device_gb_id.as_deref(), Some("34020000001320000001"));
        assert_eq!(row.transport.as_deref(), Some("TCP"));
        assert_eq!(row.expires.as_deref(), Some("1800"));
        assert_eq!(row.keep_timeout.as_deref(), Some("45"));
        assert_eq!(row.civil_code.as_deref(), Some("340200"));
        assert_eq!(row.enable, Some(true));

        let dup = platform_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(serde_json::json!({
                "name": "重复", "serverGBId": "34020000002000000009", "serverIp": "10.0.0.2"
            }))),
        )
        .await
        .expect_err("重复国标ID 应报错");
        assert!(matches!(dup, AppError::Business(_, _)));
    }

    /// 列表与详情必须给出同一套 camelCase 键（此前详情只有 10 个字段）。
    #[tokio::test]
    async fn platform_list_and_info_share_the_same_keys() {
        let state = app_state().await;
        let _ = platform_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(serde_json::json!({
                "name": "p1", "serverGBId": "34020000002000000007",
                "serverGBDomain": "3402000000", "serverIp": "10.0.0.7",
                "expires": 900, "keepTimeout": 30
            }))),
        )
        .await
        .unwrap();

        let id = platform_db::get_by_server_gb_id(&state.pool, "34020000002000000007")
            .await
            .unwrap()
            .unwrap()
            .id;
        let info = platform_info(State(state.clone()), Path(id.to_string())).await;
        let data = info.0.data.expect("info data");
        assert_eq!(data["serverGBId"], "34020000002000000007");
        assert_eq!(data["serverGBDomain"], "3402000000");
        // expires / keepTimeout 回的是数字（不是字符串）
        assert_eq!(data["expires"], 900);
        assert_eq!(data["keepTimeout"], 30);
        // 不能同时回同义键，否则前端回提交时会 "duplicate field" 422
        assert!(data.get("heartBeatInterval").is_none());
        assert!(data.get("channelCount").is_some());

        let list = platform_query(
            State(state.clone()),
            Query(PlatformQuery {
                page: Some(1),
                count: Some(10),
                query: None,
            }),
        )
        .await
        .unwrap();
        let body = list.0.data.unwrap();
        let first = &body["list"][0];
        for key in [
            "serverGBId",
            "serverGBDomain",
            "expires",
            "keepTimeout",
            "channelCount",
            "civilCode",
            "autoPushChannel",
        ] {
            assert_eq!(first.get(key), data.get(key), "列表与详情的 {key} 应一致");
        }

        // 回提交护栏：编辑弹窗会把整行原样 POST 回 /platform/update。
        // 只要响应用了两个互为别名的键（例如 keepTimeout + heartBeatInterval），
        // serde 就会报 "duplicate field" → 更新稳定 422。
        serde_json::from_value::<PlatformAddBody>(first.clone())
            .expect("列表行必须能原样反序列化成 PlatformAddBody（否则编辑保存必 422）");
    }

    /// 注销：按 serverGBId 定位（此前按 device_gb_id 查、只回布尔，且无任何动作）。
    #[tokio::test]
    async fn platform_exit_unregisters_by_server_gb_id() {
        let state = app_state().await;
        let _ = platform_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(serde_json::json!({
                "name": "p2", "serverGBId": "34020000002000000006",
                "serverIp": "10.0.0.6", "enable": true
            }))),
        )
        .await
        .unwrap();

        let missing = platform_exit(
            State(state.clone()),
            Path("99999999999999999999".to_string()),
        )
        .await
        .expect_err("不存在的平台应 404");
        assert!(matches!(missing, AppError::Business(_, _)));

        let exited = platform_exit(
            State(state.clone()),
            Path("34020000002000000006".to_string()),
        )
        .await
        .expect("注销");
        let data = exited.0.data.unwrap();
        assert_eq!(data["exited"], true);
        assert_eq!(data["serverGBId"], "34020000002000000006");

        let row = platform_db::get_by_server_gb_id(&state.pool, "34020000002000000006")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.enable,
            Some(false),
            "注销后必须停用，否则下一个周期会注册回来"
        );
        assert_eq!(row.status, Some(false));
    }

    /// 目录：前端提交的是 `platformId`/`parentId`/`civilCode`/`businessGroup`；
    /// 编辑时**未提供的字段不能被空串清掉**。
    #[tokio::test]
    async fn catalog_add_edit_use_frontend_field_names_without_clobbering() {
        let state = app_state().await;
        let add: CatalogAddBody = serde_json::from_value(serde_json::json!({
            "platformId": 7, "name": "目录A", "parentId": "0",
            "civilCode": "340200", "businessGroup": "1"
        }))
        .unwrap();
        assert_eq!(add.platform_id, Some(7));
        assert_eq!(add.parent_id.as_deref(), Some("0"));
        assert_eq!(add.civil_code.as_deref(), Some("340200"));
        assert_eq!(add.business_group.as_deref(), Some("1"));

        let _ = catalog_add(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            JsonOrEnvelope(add),
        )
        .await
        .unwrap();
        let catalog_id: i64 = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar::<_, i64>("SELECT id FROM gb_platform_catalog LIMIT 1").fetch_one(p)
        })
        .unwrap();

        // 只改名字：parent / civil_code / business_group 应保持原值
        let edit: CatalogAddBodyEdit = serde_json::from_value(serde_json::json!({
            "id": catalog_id, "name": "目录A-改名"
        }))
        .unwrap();
        assert_eq!(edit.parent_id, None);
        let _ = catalog_edit(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            JsonOrEnvelope(edit),
        )
        .await
        .unwrap();

        let (name, parent, civil): (String, String, String) = crate::dispatch!(&state.pool, |p| {
            sqlx::query_as::<_, (String, String, String)>(
                &state
                    .pool
                    .sql("SELECT name, parent, civil_code FROM gb_platform_catalog WHERE id = ?"),
            )
            .bind(catalog_id)
            .fetch_one(p)
        })
        .unwrap();
        assert_eq!(name, "目录A-改名");
        assert_eq!(parent, "0", "未提供的 parent 不能被空串覆盖");
        assert_eq!(civil, "340200", "未提供的 civil_code 不能被空串覆盖");
        let rows = platform_db::list_catalogs(&state.pool, 7).await.unwrap();
        let rows = serde_json::to_value(rows).unwrap();
        assert_eq!(rows[0]["name"], "目录A-改名");
        assert_eq!(rows[0]["parentId"], "0");
        assert!(platform_db::list_catalogs(&state.pool, 8)
            .await
            .unwrap()
            .is_empty());
    }

    /// `platform/delete` 必须真的删掉行，并且**删不到时不能报成功**。
    ///
    /// 回归：此前 DTO 只认 `id`，`?serverGBId=` 被静默忽略，handler 却无条件回
    /// `{"code":0,"message":"平台删除成功","id":0}` —— 行数一点没变。
    #[tokio::test]
    async fn platform_delete_by_server_gb_id_really_deletes() {
        let state = app_state().await;
        let body = add_body(serde_json::json!({
            "name": "待删平台",
            "serverGBId": "34020000002000000777",
            "serverIp": "127.0.0.1",
            "serverPort": 5060
        }));
        let _ = platform_add(State(state.clone()), JsonOrEnvelope(body))
            .await
            .unwrap();
        let created = platform_db::get_by_server_gb_id(&state.pool, "34020000002000000777")
            .await
            .unwrap()
            .expect("平台应已创建");

        // 按国标 ID 删除
        let resp = platform_delete(
            State(state.clone()),
            Query(PlatformDeleteQuery {
                id: None,
                server_gb_id: Some("34020000002000000777".into()),
            }),
        )
        .await
        .expect("按 serverGBId 删除应成功");
        assert_eq!(
            resp.0.data.clone().unwrap()["id"],
            created.id as i64,
            "返回的 id 必须是被删的那一行"
        );
        assert!(
            platform_db::get_by_id(&state.pool, created.id as i64)
                .await
                .unwrap()
                .is_none(),
            "行必须真的被删掉"
        );

        // 删不存在的平台 → 报错，而不是假成功
        let err = platform_delete(
            State(state.clone()),
            Query(PlatformDeleteQuery {
                id: Some(999_999),
                server_gb_id: None,
            }),
        )
        .await
        .expect_err("不存在的平台必须报错");
        assert!(matches!(err, AppError::Business(_, _)));
    }
}

#[cfg(test)]
mod affected_rows_guard_tests {
    use super::*;
    use crate::test_support::app_state;

    /// 批量移除回计数：一条都没移除时文案不得写「移除成功」。
    ///
    /// 此前无论移除了几条都回「通道移除成功」，调用方只能靠 `removedCount` 自己
    /// 发现什么都没发生。
    #[tokio::test]
    async fn channel_remove_says_so_when_nothing_was_removed() {
        let state = app_state().await;
        let body = |ids: Vec<String>| PlatformChannelAddBody {
            platform_id: Some(999_999),
            channel_ids: Some(ids),
            all: None,
        };

        let none = platform_channel_remove(
            State(state.clone()),
            JsonOrEnvelope(body(vec!["34020000001320009999".into()])),
        )
        .await
        .unwrap();
        let none = none.0.data.unwrap();
        assert_eq!(none["removedCount"], 0, "{none}");
        assert_eq!(none["message"], "没有通道被移除", "{none}");

        let id: i64 = crate::dispatch!(&state.pool, |p| {
            sqlx::query_scalar(
                "INSERT INTO gb_device_channel (device_id, gb_device_id, civil_code, create_time, update_time, data_type, data_device_id) \
                 VALUES ('34020000001320000001', '34020000001320000077', '', '2026-01-01', '2026-01-01', 0, 0) RETURNING id",
            )
            .fetch_one(p)
        })
        .unwrap();
        platform_channel::add(&state.pool, 999_999, id)
            .await
            .unwrap();

        let some = platform_channel_remove(
            State(state),
            JsonOrEnvelope(body(vec!["34020000001320000077".into()])),
        )
        .await
        .unwrap();
        let some = some.0.data.unwrap();
        assert_eq!(some["removedCount"], 1, "{some}");
        assert_eq!(some["message"], "通道移除成功", "{some}");
    }

    fn add_body(v: serde_json::Value) -> PlatformAddBody {
        serde_json::from_value(v).expect("PlatformAddBody 反序列化")
    }

    /// platform/delete：定位之后行被并发删掉（DELETE 影响 0 行）→ 必须报错，
    /// 不能回「平台删除成功」。RAISE(IGNORE) 确定性复现。
    #[tokio::test]
    async fn platform_delete_that_misses_the_row_is_an_error() {
        let state = app_state().await;
        let _ = platform_add(
            State(state.clone()),
            JsonOrEnvelope(add_body(serde_json::json!({
                "name": "守护平台",
                "serverGBId": "34020000002000000901",
                "serverIp": "127.0.0.1",
                "serverPort": 5060
            }))),
        )
        .await
        .unwrap();
        let created = platform_db::get_by_server_gb_id(&state.pool, "34020000002000000901")
            .await
            .unwrap()
            .expect("平台应已创建");
        crate::dispatch_exec!(&state.pool, |p| {
            sqlx::query(
                "CREATE TRIGGER block_platform_delete BEFORE DELETE ON gb_platform \
                 FOR EACH ROW BEGIN SELECT RAISE(IGNORE); END",
            )
            .execute(p)
        })
        .unwrap();

        let err = platform_delete(
            State(state),
            Query(PlatformDeleteQuery {
                id: Some(created.id as i64),
                server_gb_id: None,
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, AppError::Business(_, _)),
            "影响 0 行被当成了成功"
        );
    }
}
