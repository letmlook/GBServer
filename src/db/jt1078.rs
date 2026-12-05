use crate::db::Pool;
use serde::Serialize;
use sqlx::FromRow;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct JtTerminal {
    pub id: i32,
    pub phone_number: String,
    pub terminal_id: Option<String>,
    /// 库里这两列是 **TEXT**（行政区划码按字符串存）。早期结构体声明成 i32:
    /// NULL 还能解码，一旦真写进值（TEXT 存储类）整行解码就失败 ——
    /// `/terminal/list` 会直接 500。改回字符串与库一致。
    pub province_id: Option<String>,
    pub province_text: Option<String>,
    pub city_id: Option<String>,
    pub city_text: Option<String>,
    pub maker_id: Option<String>,
    pub model: Option<String>,
    pub plate_color: Option<i32>,
    pub plate_no: Option<String>,
    pub longitude: Option<f64>,
    pub latitude: Option<f64>,
    pub status: Option<bool>,
    pub register_time: Option<String>,
    pub update_time: Option<String>,
    pub create_time: Option<String>,
    pub geo_coord_sys: Option<String>,
    pub media_server_id: Option<String>,
    pub sdp_ip: Option<String>,
    /// Phase 6.1: authentication code for terminal register response (0x8100).
    /// Read from DB; matched against incoming 0x0100 register body.
    pub auth_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct JtChannel {
    pub id: i32,
    pub terminal_db_id: i32,
    pub channel_id: i32,
    pub has_audio: Option<bool>,
    pub name: Option<String>,
    pub update_time: Option<String>,
    pub create_time: Option<String>,
}

pub async fn list_terminals_paged(
    pool: &Pool,
    page: u32,
    count: u32,
    query: Option<&str>,
    online: Option<bool>,
) -> sqlx::Result<Vec<JtTerminal>> {
    let limit = count.min(100);
    let offset = crate::pagination::offset(page, limit);
    let q = query.unwrap_or("").trim();
    let like = format!("%{q}%");
    let has_query = !q.is_empty();

    crate::dispatch_dialect!(
        pool,
        |p| {
            let sql = if has_query && online.is_some() {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE (phone_number LIKE $1 OR plate_no LIKE $2) AND status = $3 ORDER BY id LIMIT $4 OFFSET $5")
            } else if has_query {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE (phone_number LIKE $1 OR plate_no LIKE $2) ORDER BY id LIMIT $3 OFFSET $4")
            } else if online.is_some() {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE status = $1 ORDER BY id LIMIT $2 OFFSET $3")
            } else {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal ORDER BY id LIMIT $1 OFFSET $2")
            };
            let rows = if has_query && online.is_some() {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(&like)
                    .bind(&like)
                    .bind(online.unwrap())
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else if has_query {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(&like)
                    .bind(&like)
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else if online.is_some() {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(online.unwrap())
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            };
            Ok(rows)
        },
        |p| {
            let sql = if has_query && online.is_some() {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE (phone_number LIKE ? OR plate_no LIKE ?) AND status = ? ORDER BY id LIMIT ? OFFSET ?")
            } else if has_query {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE (phone_number LIKE ? OR plate_no LIKE ?) ORDER BY id LIMIT ? OFFSET ?")
            } else if online.is_some() {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE status = ? ORDER BY id LIMIT ? OFFSET ?")
            } else {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal ORDER BY id LIMIT ? OFFSET ?")
            };
            let rows = if has_query && online.is_some() {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(&like)
                    .bind(&like)
                    .bind(online.unwrap())
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else if has_query {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(&like)
                    .bind(&like)
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else if online.is_some() {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(online.unwrap())
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            };
            Ok(rows)
        },
        |p| {
            let sql = if has_query && online.is_some() {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE (phone_number LIKE ? OR plate_no LIKE ?) AND status = ? ORDER BY id LIMIT ? OFFSET ?")
            } else if has_query {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE (phone_number LIKE ? OR plate_no LIKE ?) ORDER BY id LIMIT ? OFFSET ?")
            } else if online.is_some() {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE status = ? ORDER BY id LIMIT ? OFFSET ?")
            } else {
                pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal ORDER BY id LIMIT ? OFFSET ?")
            };
            let rows = if has_query && online.is_some() {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(&like)
                    .bind(&like)
                    .bind(online.unwrap())
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else if has_query {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(&like)
                    .bind(&like)
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else if online.is_some() {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(online.unwrap())
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            } else {
                sqlx::query_as::<_, JtTerminal>(&sql)
                    .bind(limit as i64)
                    .bind(offset)
                    .fetch_all(p)
                    .await?
            };
            Ok(rows)
        },
    )
}

pub async fn count_terminals(
    pool: &Pool,
    query: Option<&str>,
    online: Option<bool>,
) -> sqlx::Result<i64> {
    let q = query.unwrap_or("").trim();
    let like = format!("%{q}%");
    let has_query = !q.is_empty();

    crate::dispatch_dialect!(
        pool,
        |p| {
            if has_query && online.is_some() {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gb_jt_terminal WHERE (phone_number LIKE $1 OR plate_no LIKE $2) AND status = $3")
                            .bind(&like).bind(&like).bind(online.unwrap()).fetch_one(p).await
            } else if has_query {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gb_jt_terminal WHERE (phone_number LIKE $1 OR plate_no LIKE $2)")
                            .bind(&like).bind(&like).fetch_one(p).await
            } else if online.is_some() {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM gb_jt_terminal WHERE status = $1",
                )
                .bind(online.unwrap())
                .fetch_one(p)
                .await
            } else {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gb_jt_terminal")
                    .fetch_one(p)
                    .await
            }
        },
        |p| {
            if has_query && online.is_some() {
                sqlx::query_scalar::<_, i64>(&pool.sql("SELECT COUNT(*) FROM gb_jt_terminal WHERE (phone_number LIKE ? OR plate_no LIKE ?) AND status = ?"))
                            .bind(&like).bind(&like).bind(online.unwrap()).fetch_one(p).await
            } else if has_query {
                sqlx::query_scalar::<_, i64>(&pool.sql("SELECT COUNT(*) FROM gb_jt_terminal WHERE (phone_number LIKE ? OR plate_no LIKE ?)"))
                            .bind(&like).bind(&like).fetch_one(p).await
            } else if online.is_some() {
                sqlx::query_scalar::<_, i64>(
                    &pool.sql("SELECT COUNT(*) FROM gb_jt_terminal WHERE status = ?"),
                )
                .bind(online.unwrap())
                .fetch_one(p)
                .await
            } else {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gb_jt_terminal")
                    .fetch_one(p)
                    .await
            }
        },
        |p| {
            if has_query && online.is_some() {
                sqlx::query_scalar::<_, i64>(&pool.sql("SELECT COUNT(*) FROM gb_jt_terminal WHERE (phone_number LIKE ? OR plate_no LIKE ?) AND status = ?"))
                            .bind(&like).bind(&like).bind(online.unwrap()).fetch_one(p).await
            } else if has_query {
                sqlx::query_scalar::<_, i64>(&pool.sql("SELECT COUNT(*) FROM gb_jt_terminal WHERE (phone_number LIKE ? OR plate_no LIKE ?)"))
                            .bind(&like).bind(&like).fetch_one(p).await
            } else if online.is_some() {
                sqlx::query_scalar::<_, i64>(
                    &pool.sql("SELECT COUNT(*) FROM gb_jt_terminal WHERE status = ?"),
                )
                .bind(online.unwrap())
                .fetch_one(p)
                .await
            } else {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gb_jt_terminal")
                    .fetch_one(p)
                    .await
            }
        },
    )
}

pub async fn get_terminal_by_phone(pool: &Pool, phone: &str) -> sqlx::Result<Option<JtTerminal>> {
    crate::dispatch_dialect!(
        pool,
        |p| {
            sqlx::query_as::<_, JtTerminal>(
                    &pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, \
                     province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, \
                     plate_color, plate_no, longitude, latitude, status, register_time, update_time, \
                     create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code \
                     FROM gb_jt_terminal WHERE phone_number = $1 ORDER BY id LIMIT 1"),
                )
                .bind(phone)
                .fetch_optional(p)
                .await
        },
        |p| {
            sqlx::query_as::<_, JtTerminal>(
                    &pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, \
                     province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, \
                     plate_color, plate_no, longitude, latitude, status, register_time, update_time, \
                     create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code \
                     FROM gb_jt_terminal WHERE phone_number = ? ORDER BY id LIMIT 1"),
                )
                .bind(phone)
                .fetch_optional(p)
                .await
        },
        |p| {
            sqlx::query_as::<_, JtTerminal>(
                    &pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, \
                     province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, \
                     plate_color, plate_no, longitude, latitude, status, register_time, update_time, \
                     create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code \
                     FROM gb_jt_terminal WHERE phone_number = ? ORDER BY id LIMIT 1"),
                )
                .bind(phone)
                .fetch_optional(p)
                .await
        },
    )
}

/// 根据终端 ID（JT/T 808 终端号，非手机号）查询终端。
///
/// `/api/jt1078/terminal/query?deviceId=` 的历史语义既可能是手机号也可能是
/// 终端号，只按手机号查会静默返回 null。
pub async fn get_terminal_by_terminal_id(
    pool: &Pool,
    terminal_id: &str,
) -> sqlx::Result<Option<JtTerminal>> {
    crate::dispatch_dialect!(
        pool,
        |p| {
            sqlx::query_as::<_, JtTerminal>(
                    &pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, \
                     province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, \
                     plate_color, plate_no, longitude, latitude, status, register_time, update_time, \
                     create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code \
                     FROM gb_jt_terminal WHERE terminal_id = $1"),
                )
                .bind(terminal_id)
                .fetch_optional(p)
                .await
        },
        |p| {
            sqlx::query_as::<_, JtTerminal>(
                    &pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, \
                     province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, \
                     plate_color, plate_no, longitude, latitude, status, register_time, update_time, \
                     create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code \
                     FROM gb_jt_terminal WHERE terminal_id = ?"),
                )
                .bind(terminal_id)
                .fetch_optional(p)
                .await
        },
        |p| {
            sqlx::query_as::<_, JtTerminal>(
                    &pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, \
                     province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, \
                     plate_color, plate_no, longitude, latitude, status, register_time, update_time, \
                     create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code \
                     FROM gb_jt_terminal WHERE terminal_id = ?"),
                )
                .bind(terminal_id)
                .fetch_optional(p)
                .await
        },
    )
}

/// 根据ID查询终端
pub async fn get_terminal_by_id(pool: &Pool, id: i32) -> sqlx::Result<Option<JtTerminal>> {
    crate::dispatch_dialect!(
        pool,
        |p| {
            sqlx::query_as::<_, JtTerminal>(&pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS TEXT) AS province_id, province_text, CAST(city_id AS TEXT) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE id = $1"))
                    .bind(id).fetch_optional(p).await
        },
        |p| {
            sqlx::query_as::<_, JtTerminal>(&pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE id = ?"))
                    .bind(id).fetch_optional(p).await
        },
        |p| {
            sqlx::query_as::<_, JtTerminal>(&pool.sql("SELECT id, phone_number, terminal_id, CAST(province_id AS CHAR) AS province_id, province_text, CAST(city_id AS CHAR) AS city_id, city_text, maker_id, model, plate_color, plate_no, longitude, latitude, status, register_time, update_time, create_time, geo_coord_sys, media_server_id, sdp_ip, auth_code FROM gb_jt_terminal WHERE id = ?"))
                    .bind(id).fetch_optional(p).await
        },
    )
}

/// 根据ID查询通道
pub async fn get_channel_by_id(pool: &Pool, id: i32) -> sqlx::Result<Option<JtChannel>> {
    crate::dispatch_dialect!(
        pool,
        |p| {
            sqlx::query_as::<_, JtChannel>("SELECT * FROM gb_jt_channel WHERE id = $1")
                .bind(id)
                .fetch_optional(p)
                .await
        },
        |p| {
            sqlx::query_as::<_, JtChannel>(&pool.sql("SELECT * FROM gb_jt_channel WHERE id = ?"))
                .bind(id)
                .fetch_optional(p)
                .await
        },
        |p| {
            sqlx::query_as::<_, JtChannel>(&pool.sql("SELECT * FROM gb_jt_channel WHERE id = ?"))
                .bind(id)
                .fetch_optional(p)
                .await
        },
    )
}

/// Insert a new JT1078 channel for a terminal identified by phone_number.
/// Returns number of rows affected.
pub async fn insert_channel(
    pool: &Pool,
    phone_number: &str,
    channel_id: i32,
    name: Option<&str>,
) -> sqlx::Result<u64> {
    // Resolve terminal first
    if let Some(term) = get_terminal_by_phone(pool, phone_number).await? {
        Ok(crate::dispatch_dialect!(
            pool,
            |p| {
                let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
                let r = sqlx::query(
                                "INSERT INTO gb_jt_channel (terminal_db_id, channel_id, name, create_time, update_time) VALUES ($1, $2, $3, $4, $5)",
                            )
                            .bind(term.id)
                            .bind(channel_id)
                            .bind(name)
                            .bind(&now)
                            .bind(&now)
                            .execute(p)
                            .await?;
                Ok::<_, sqlx::Error>(r.rows_affected())
            },
            |p| {
                let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
                let r = sqlx::query(
                                &pool.sql("INSERT INTO gb_jt_channel (terminal_db_id, channel_id, name, create_time, update_time) VALUES (?, ?, ?, ?, ?)"),
                            )
                            .bind(term.id)
                            .bind(channel_id)
                            .bind(name)
                            .bind(&now)
                            .bind(&now)
                            .execute(p)
                            .await?;
                Ok::<_, sqlx::Error>(r.rows_affected())
            },
            |p| {
                let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
                let r = sqlx::query(
                                &pool.sql("INSERT INTO gb_jt_channel (terminal_db_id, channel_id, name, create_time, update_time) VALUES (?, ?, ?, ?, ?)"),
                            )
                            .bind(term.id)
                            .bind(channel_id)
                            .bind(name)
                            .bind(&now)
                            .bind(&now)
                            .execute(p)
                            .await?;
                Ok::<_, sqlx::Error>(r.rows_affected())
            },
        )?)
    } else {
        // Terminal not found, no insert
        Ok(0)
    }
}

/// Update an existing JT1078 channel by its DB id.
/// Allows updating of name and channel_id fields.
pub async fn update_channel(
    pool: &Pool,
    id: i64,
    name: Option<&str>,
    channel_id: Option<i32>,
) -> sqlx::Result<u64> {
    Ok(crate::dispatch_dialect!(
        pool,
        |p| {
            let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
            let r = sqlx::query(
                        "UPDATE gb_jt_channel SET name = COALESCE($1, name), channel_id = COALESCE($2, channel_id), update_time = $3 WHERE id = $4",
                    )
                    .bind(name)
                    .bind(channel_id)
                    .bind(now)
                    .bind(id)
                    .execute(p)
                    .await?;
            Ok::<_, sqlx::Error>(r.rows_affected())
        },
        |p| {
            let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
            let r = sqlx::query(
                        &pool.sql("UPDATE gb_jt_channel SET name = COALESCE(?, name), channel_id = COALESCE(?, channel_id), update_time = ? WHERE id = ?"),
                    )
                    .bind(name)
                    .bind(channel_id)
                    .bind(now)
                    .bind(id as i64)
                    .execute(p)
                    .await?;
            Ok::<_, sqlx::Error>(r.rows_affected())
        },
        |p| {
            let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
            let r = sqlx::query(
                        &pool.sql("UPDATE gb_jt_channel SET name = COALESCE(?, name), channel_id = COALESCE(?, channel_id), update_time = ? WHERE id = ?"),
                    )
                    .bind(name)
                    .bind(channel_id)
                    .bind(now)
                    .bind(id as i64)
                    .execute(p)
                    .await?;
            Ok::<_, sqlx::Error>(r.rows_affected())
        },
    )?)
}

pub async fn list_channels_by_terminal(
    pool: &Pool,
    terminal_db_id: i32,
) -> sqlx::Result<Vec<JtChannel>> {
    crate::dispatch_dialect!(
        pool,
        |p| {
            sqlx::query_as::<_, JtChannel>(
                "SELECT * FROM gb_jt_channel WHERE terminal_db_id = $1 ORDER BY channel_id",
            )
            .bind(terminal_db_id)
            .fetch_all(p)
            .await
        },
        |p| {
            sqlx::query_as::<_, JtChannel>(
                &pool.sql(
                    "SELECT * FROM gb_jt_channel WHERE terminal_db_id = ? ORDER BY channel_id",
                ),
            )
            .bind(terminal_db_id)
            .fetch_all(p)
            .await
        },
        |p| {
            sqlx::query_as::<_, JtChannel>(
                &pool.sql(
                    "SELECT * FROM gb_jt_channel WHERE terminal_db_id = ? ORDER BY channel_id",
                ),
            )
            .bind(terminal_db_id)
            .fetch_all(p)
            .await
        },
    )
}

/// 终端的可写字段。
///
/// 之前是 8 个位置参数、且**没有** province_id/city_id/name 等列 ——
/// 前端编辑框里的省域/市域编码填了也进不来。
#[derive(Debug, Default, Clone)]
pub struct JtTerminalWrite<'a> {
    pub terminal_id: Option<&'a str>,
    pub plate_no: Option<&'a str>,
    pub plate_color: Option<i32>,
    pub maker_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub media_server_id: Option<&'a str>,
    pub province_id: Option<&'a str>,
    pub city_id: Option<&'a str>,
}

pub async fn insert_terminal(
    pool: &Pool,
    phone_number: &str,
    f: &JtTerminalWrite<'_>,
    now: &str,
) -> sqlx::Result<u64> {
    let r = crate::dispatch_exec_dialect!(
        pool,
        |p| {
            sqlx::query(
                    "INSERT INTO gb_jt_terminal (phone_number, terminal_id, plate_no, plate_color, maker_id, model, media_server_id, province_id, city_id, status, create_time, update_time) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, false, $10, $11)",
                )
                .bind(phone_number)
                .bind(f.terminal_id)
                .bind(f.plate_no)
                .bind(f.plate_color)
                .bind(f.maker_id)
                .bind(f.model)
                .bind(f.media_server_id)
                .bind(f.province_id)
                .bind(f.city_id)
                .bind(now)
                .bind(now)
                .execute(p)
        },
        |p| {
            sqlx::query(
                    &pool.sql("INSERT INTO gb_jt_terminal (phone_number, terminal_id, plate_no, plate_color, maker_id, model, media_server_id, province_id, city_id, status, create_time, update_time) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?)"),
                )
                .bind(phone_number)
                .bind(f.terminal_id)
                .bind(f.plate_no)
                .bind(f.plate_color)
                .bind(f.maker_id)
                .bind(f.model)
                .bind(f.media_server_id)
                .bind(f.province_id)
                .bind(f.city_id)
                .bind(now)
                .bind(now)
                .execute(p)
        },
        |p| {
            sqlx::query(
                    &pool.sql("INSERT INTO gb_jt_terminal (phone_number, terminal_id, plate_no, plate_color, maker_id, model, media_server_id, province_id, city_id, status, create_time, update_time) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?)"),
                )
                .bind(phone_number)
                .bind(f.terminal_id)
                .bind(f.plate_no)
                .bind(f.plate_color)
                .bind(f.maker_id)
                .bind(f.model)
                .bind(f.media_server_id)
                .bind(f.province_id)
                .bind(f.city_id)
                .bind(now)
                .bind(now)
                .execute(p)
        },
    );
    Ok(r?.rows_affected())
}

pub async fn update_terminal(
    pool: &Pool,
    phone_number: &str,
    f: &JtTerminalWrite<'_>,
    now: &str,
) -> sqlx::Result<u64> {
    let set =
        "SET terminal_id = COALESCE({p1}, terminal_id), plate_no = COALESCE({p2}, plate_no), \
               plate_color = COALESCE({p3}, plate_color), maker_id = COALESCE({p4}, maker_id), \
               model = COALESCE({p5}, model), media_server_id = COALESCE({p6}, media_server_id), \
               province_id = COALESCE({p7}, province_id), city_id = COALESCE({p8}, city_id), \
               update_time = {p9} WHERE phone_number = {p10}";

    Ok(crate::dispatch_dialect!(
        pool,
        |p| {
            {
                let sql: String = (1..=10).fold(set.to_string(), |acc, i| {
                    acc.replace(&format!("{{p{i}}}"), &format!("${i}"))
                });
                sqlx::query(&format!("UPDATE gb_jt_terminal {sql}"))
                    .bind(f.terminal_id)
                    .bind(f.plate_no)
                    .bind(f.plate_color)
                    .bind(f.maker_id)
                    .bind(f.model)
                    .bind(f.media_server_id)
                    .bind(f.province_id)
                    .bind(f.city_id)
                    .bind(now)
                    .bind(phone_number)
                    .execute(p)
                    .await
                    .map(|r| r.rows_affected())
            }
        },
        |p| {
            {
                let sql: String = (1..=10).fold(set.to_string(), |acc, i| {
                    acc.replace(&format!("{{p{i}}}"), "?")
                });
                sqlx::query(&format!("UPDATE gb_jt_terminal {sql}"))
                    .bind(f.terminal_id)
                    .bind(f.plate_no)
                    .bind(f.plate_color)
                    .bind(f.maker_id)
                    .bind(f.model)
                    .bind(f.media_server_id)
                    .bind(f.province_id)
                    .bind(f.city_id)
                    .bind(now)
                    .bind(phone_number)
                    .execute(p)
                    .await
                    .map(|r| r.rows_affected())
            }
        },
        |p| {
            {
                let sql: String = (1..=10).fold(set.to_string(), |acc, i| {
                    acc.replace(&format!("{{p{i}}}"), "?")
                });
                sqlx::query(&format!("UPDATE gb_jt_terminal {sql}"))
                    .bind(f.terminal_id)
                    .bind(f.plate_no)
                    .bind(f.plate_color)
                    .bind(f.maker_id)
                    .bind(f.model)
                    .bind(f.media_server_id)
                    .bind(f.province_id)
                    .bind(f.city_id)
                    .bind(now)
                    .bind(phone_number)
                    .execute(p)
                    .await
                    .map(|r| r.rows_affected())
            }
        },
    )?)
}

pub async fn delete_terminal_by_phone(pool: &Pool, phone_number: &str) -> sqlx::Result<u64> {
    Ok(crate::dispatch_dialect!(
        pool,
        |p| {
            sqlx::query("DELETE FROM gb_jt_terminal WHERE phone_number = $1")
                .bind(phone_number)
                .execute(p)
                .await
                .map(|r| r.rows_affected())
        },
        |p| {
            sqlx::query(&pool.sql("DELETE FROM gb_jt_terminal WHERE phone_number = ?"))
                .bind(phone_number)
                .execute(p)
                .await
                .map(|r| r.rows_affected())
        },
        |p| {
            sqlx::query(&pool.sql("DELETE FROM gb_jt_terminal WHERE phone_number = ?"))
                .bind(phone_number)
                .execute(p)
                .await
                .map(|r| r.rows_affected())
        },
    )?)
}

/// 按数据库主键删除（前端终端列表传的就是主键）。
pub async fn delete_terminal_by_id(pool: &Pool, id: i64) -> sqlx::Result<u64> {
    Ok(crate::dispatch_dialect!(
        pool,
        |p| {
            sqlx::query("DELETE FROM gb_jt_terminal WHERE id = $1")
                .bind(id)
                .execute(p)
                .await
                .map(|r| r.rows_affected())
        },
        |p| {
            sqlx::query(&pool.sql("DELETE FROM gb_jt_terminal WHERE id = ?"))
                .bind(id)
                .execute(p)
                .await
                .map(|r| r.rows_affected())
        },
        |p| {
            sqlx::query(&pool.sql("DELETE FROM gb_jt_terminal WHERE id = ?"))
                .bind(id)
                .execute(p)
                .await
                .map(|r| r.rows_affected())
        },
    )?)
}

/// 更新终端在线状态
pub async fn update_terminal_status(
    pool: &Pool,
    phone_number: &str,
    status: bool,
) -> sqlx::Result<u64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let r = crate::dispatch_exec_dialect!(
        pool,
        |p| {
            sqlx::query(
                "UPDATE gb_jt_terminal SET status = $1, update_time = $2 WHERE phone_number = $3",
            )
            .bind(status)
            .bind(&now)
            .bind(phone_number)
            .execute(p)
        },
        |p| {
            sqlx::query(&pool.sql(
                "UPDATE gb_jt_terminal SET status = ?, update_time = ? WHERE phone_number = ?",
            ))
            .bind(status)
            .bind(&now)
            .bind(phone_number)
            .execute(p)
        },
        |p| {
            sqlx::query(&pool.sql(
                "UPDATE gb_jt_terminal SET status = ?, update_time = ? WHERE phone_number = ?",
            ))
            .bind(status)
            .bind(&now)
            .bind(phone_number)
            .execute(p)
        },
    );
    Ok(r?.rows_affected())
}

/// 删除终端通道
pub async fn delete_channel(pool: &Pool, id: i64) -> sqlx::Result<u64> {
    let r = crate::dispatch_exec_dialect!(
        pool,
        |p| {
            sqlx::query("DELETE FROM gb_jt_channel WHERE id = $1")
                .bind(id)
                .execute(p)
        },
        |p| {
            sqlx::query(&pool.sql("DELETE FROM gb_jt_channel WHERE id = ?"))
                .bind(id)
                .execute(p)
        },
        |p| {
            sqlx::query(&pool.sql("DELETE FROM gb_jt_channel WHERE id = ?"))
                .bind(id)
                .execute(p)
        },
    );
    Ok(r?.rows_affected())
}

/// 删除终端的所有通道
pub async fn delete_channels_by_terminal(pool: &Pool, terminal_db_id: i32) -> sqlx::Result<u64> {
    let r = crate::dispatch_exec_dialect!(
        pool,
        |p| {
            sqlx::query("DELETE FROM gb_jt_channel WHERE terminal_db_id = $1")
                .bind(terminal_db_id)
                .execute(p)
        },
        |p| {
            sqlx::query(&pool.sql("DELETE FROM gb_jt_channel WHERE terminal_db_id = ?"))
                .bind(terminal_db_id)
                .execute(p)
        },
        |p| {
            sqlx::query(&pool.sql("DELETE FROM gb_jt_channel WHERE terminal_db_id = ?"))
                .bind(terminal_db_id)
                .execute(p)
        },
    );
    Ok(r?.rows_affected())
}

/// 更新终端位置信息
pub async fn update_terminal_position(
    pool: &Pool,
    phone_number: &str,
    longitude: f64,
    latitude: f64,
) -> sqlx::Result<u64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let r = crate::dispatch_exec_dialect!(
        pool,
        |p| {
            sqlx::query("UPDATE gb_jt_terminal SET longitude = $1, latitude = $2, update_time = $3 WHERE phone_number = $4")
                    .bind(longitude)
                    .bind(latitude)
                    .bind(&now)
                    .bind(phone_number)
                    .execute(p)
        },
        |p| {
            sqlx::query(&pool.sql("UPDATE gb_jt_terminal SET longitude = ?, latitude = ?, update_time = ? WHERE phone_number = ?"))
                    .bind(longitude)
                    .bind(latitude)
                    .bind(&now)
                    .bind(phone_number)
                    .execute(p)
        },
        |p| {
            sqlx::query(&pool.sql("UPDATE gb_jt_terminal SET longitude = ?, latitude = ?, update_time = ? WHERE phone_number = ?"))
                    .bind(longitude)
                    .bind(latitude)
                    .bind(&now)
                    .bind(phone_number)
                    .execute(p)
        },
    )?;
    Ok(r.rows_affected())
}

/// Count channels for a terminal by terminal DB id
pub async fn count_channels_by_terminal(pool: &Pool, terminal_db_id: i32) -> sqlx::Result<i64> {
    let count = crate::dispatch_dialect!(
        pool,
        |p| {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM gb_jt_channel WHERE terminal_db_id = $1",
            )
            .bind(terminal_db_id)
            .fetch_one(p)
            .await?
        },
        |p| {
            sqlx::query_scalar::<_, i64>(
                &pool.sql("SELECT COUNT(*) FROM gb_jt_channel WHERE terminal_db_id = ?"),
            )
            .bind(terminal_db_id)
            .fetch_one(p)
            .await?
        },
        |p| {
            sqlx::query_scalar::<_, i64>(
                &pool.sql("SELECT COUNT(*) FROM gb_jt_channel WHERE terminal_db_id = ?"),
            )
            .bind(terminal_db_id)
            .fetch_one(p)
            .await?
        },
    );
    Ok(count)
}

// =================== Phase 6.1: Terminal authentication code lookup ===================

/// Look up the auth_code assigned to a terminal by phone number.
/// Returns None if terminal not found OR if auth_code column is NULL.
pub async fn get_auth_code_by_phone(pool: &Pool, phone: &str) -> sqlx::Result<Option<String>> {
    // `LIMIT 1` + `ORDER BY`：`phone_number` 在三方言里都**没有**唯一约束
    // （唯一索引是 `(id, phone_number)`，而 id 是主键），同一 phone 出现重复行时
    // **取到哪一行是不确定的** —— 三个方言都不保证返回顺序，postgres 返回的是
    // 物理扫描顺序的第一行，而心跳每次都会重写这些行（行版本搬移）→ **取到的行会翻转**。
    //
    // 若恰好取到一条 `auth_code` 为空的行，`stored_auth_code` 就返回 None →
    // `issue_auth_code` 生成随机码 → 而 `update_auth_code` 的 `WHERE phone_number = ?`
    // 会**更新所有**重复行 → 运维配好的码被静默抹掉，终端随后全部鉴权失败。
    //
    // 所以这里**优先取真配了码的那条**（`auth_code` 非空），再按 id 取最早的 ——
    // 重复行是历史脏数据，不该让鉴权彻底失效，也不该让它变得不确定。
    let row: Option<(Option<String>,)> = crate::dispatch!(pool, |p| {
        sqlx::query_as(&pool.sql(
            "SELECT auth_code FROM gb_jt_terminal \
         WHERE phone_number = ? AND auth_code IS NOT NULL AND auth_code <> '' \
         ORDER BY id LIMIT 1",
        ))
        .bind(phone)
        .fetch_optional(p)
    })?;
    Ok(row.and_then(|r| r.0))
}

/// Update the auth_code for a terminal (admin operation).
pub async fn update_auth_code(pool: &Pool, phone: &str, auth_code: &str) -> sqlx::Result<u64> {
    let result =
        crate::dispatch_exec!(pool, |p| {
            sqlx::query(&pool.sql(
                "UPDATE gb_jt_terminal SET auth_code = ?, update_time = ? WHERE phone_number = ?",
            ))
            .bind(auth_code)
            .bind(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string())
            .bind(phone)
            .execute(p)
        })?;
    Ok(result.rows_affected())
}

/// 解析 `gb_jt_terminal.update_time`，返回 **epoch 秒**。
///
/// **必须兼容历史遗留的两种旧格式** —— 这一列历史上被写过三种形状：
/// 1. `%Y-%m-%d %H:%M:%S`（**UTC** 墙钟，当前写入用的就是它）；
/// 2. **RFC3339**（`2026-10-24T04:04:11.123+00:00`，旧版 `update_auth_code` /
///    `update_last_position` 写的）；
/// 3. `%Y-%m-%d %H:%M:%S` 但基准是**本地时间**（旧版 `manager.rs` 用的
///    `chrono::Local::now()`）。
///
/// 1 与 3 **格式相同、基准不同**，无法从字符串区分 —— 本函数按 UTC 解释（与当前
/// 写入一致）。那一批历史行会被读成"未来几小时"，在会话被摘掉的那一刻判不出过期；
/// `jt1078::manager::Jt1078Manager::sweep_stale_online_once` 会在那几个小时过去之后
/// 把它们收掉，所以不需要数据订正，也不需要知道部署时区。
/// 2 则是**确定性**可还原的，这里直接兼容。
///
/// 为什么要在 **Rust 里**解析、而不是在 SQL 里比字符串：
/// RFC3339 的第 10 位是 `'T'`（0x54），纯格式的第 10 位是 `' '`（0x20）——
/// 同一个日历日内，RFC3339 的值**恒大于**纯格式的值。于是"这行比 deadline 新"
/// 这个判断对历史行**恒成立**，条件写等于没写 → 那些终端会**永远显示在线**。
fn parse_update_time(raw: &str) -> Option<i64> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    // ① 纯格式（UTC 墙钟）
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S") {
        return Some(dt.and_utc().timestamp());
    }
    // ② RFC3339（带偏移或 Z）
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp());
    }
    // ③ 再试一次带毫秒的纯格式（部分路径写过 "%Y-%m-%d %H:%M:%S%.3f"）
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(dt.and_utc().timestamp());
    }
    None
}

/// [`mark_terminal_offline_if_stale`] 的结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OfflineOutcome {
    /// 被置为离线的行数。
    pub marked_offline: u64,
    /// `update_time` 解析不出来、没法判断过期的行：行 id 与原始值。
    ///
    /// 这些行保持在线。函数自己不记日志 —— 会话摘除那条路径每次遇到都该提示，
    /// 周期性兜底扫描却不能每分钟重复提示同一行，怎么提示由调用方决定。
    pub unjudgeable: Vec<(i32, Option<String>)>,
}

/// **条件**置离线：只有当该终端**所有**行在 `deadline` 之后**都没有**被更新过，
/// 才置 `status = 0`。
///
/// 用于"会话超时 ⇒ 终端离线"这条语义。清理分两段（锁内摘会话、锁外写库），
/// 两段之间存在窗口：终端若在这期间发过心跳，`persist_terminal_online` 会把
/// `update_time` 刷新成更新的值 —— 此时**不能**再把它标成离线，否则活着的终端
/// 在库里被显示成"离线"，而平台其实仍能给它下发命令。
///
/// 返回 [`OfflineOutcome`]：`marked_offline` 是被置为离线的行数（0 = 期间这行被
/// 更新过，没动它），`unjudgeable` 是时间解析不出来、保持在线的行。
///
/// `deadline` 是**会话被摘掉的那一刻**（UTC 墙钟纯格式）。
/// 比较用**严格小于**：`update_time` 是秒级精度，同一秒内到达的心跳其
/// `update_time` 会**等于** deadline —— 用 `<=` 会把活着的终端误置离线。
///
/// **为什么在 Rust 里比较、而不是交给 SQL 比字符串**：
/// - `update_time` 这一列**历史上被写过三种格式**（见 [`parse_update_time`]），
///   其中 RFC3339 的第 10 位是 `'T'`，**恒大于**纯格式的 `' '` → 用 SQL 字符串
///   比较，历史行会被判成"比 deadline 新"，条件恒成立 → 那些终端**永远显示在线**。
/// - 同一 phone 可能有多行（唯一索引建不起来时）；逐行判定会出现
///   "一半置离线、一半仍在线"的**半离线**状态（在线统计仍把死终端算在线）。
///   故这里取全部行、逐行解析，**全部都过期才置离线**（保守方向：宁可晚点离线，
///   也不能把活着的终端标成离线）。
pub async fn mark_terminal_offline_if_stale(
    pool: &Pool,
    phone_number: &str,
    deadline: &str,
) -> sqlx::Result<OfflineOutcome> {
    let deadline_ts = parse_update_time(deadline).unwrap_or(0);

    // 取该 phone 的**所有**行（唯一索引建不起来时可能有重复行）
    //
    // **必须走 `dialect_sql`**：裸 `?` 只在 mysql/sqlite 下合法，postgres 的
    // 预编译语句协议只认 `$1` —— 直接把 `?` 发给 pg 会得到
    // `syntax error at end of input`，**每次会话超时都置不了离线**
    // （错误被 `jt1078::manager::cleanup_once` 吞成一条 warn 日志，
    // 终端于是永远显示在线，平台照样给它下发命令）。
    // 详见 `src/dyn_where.rs` 的说明与 `dialect_guard` 回归测试。
    //
    // **`id` 必须解成 `i32` 而不是 `i64`**：postgres 的 `gb_jt_terminal.id`
    // 是 `serial` → **INT4**，而 sqlx-postgres 的类型检查是**严格**的：
    // 用 `i64`（INT8）去解 INT4 列直接报
    // `mismatched types; Rust type i64 (as SQL type INT8) is not compatible
    //  with SQL type INT4` —— 换了占位符照样在 postgres 上失败。
    // 本文件的其它地方（`JtTerminal.id`）用的就是 `i32`，三方言都通。
    let rows: Vec<(i32, Option<String>)> = crate::dispatch!(pool, |p| {
        sqlx::query_as(
            &pool.sql("SELECT id, update_time FROM gb_jt_terminal WHERE phone_number = ?"),
        )
        .bind(phone_number)
        .fetch_all(p)
    })?;
    if rows.is_empty() {
        return Ok(OfflineOutcome::default());
    }

    // 逐行解析：只要有**任何一行**比 deadline 新（= 这期间有活动），就整体不动。
    //
    // **解析不出来**（历史遗留的未知格式 / 被写坏的值）时按「**还活跃**」处理 ——
    // 方向与整段设计一致：**宁可暂时不置离线，也不能把活着的终端误标成离线**。
    // 代价是那种行永远不会被自动置离线（属于数据问题，需要一次性订正），
    // 所以它必须与「真的还活跃」区分开并留下告警，否则没人知道该去订正哪一行。
    let mut all_stale = true;
    let mut unjudgeable = Vec::new();
    for (id, ts) in &rows {
        match row_staleness(ts.as_deref(), deadline_ts) {
            RowStaleness::Stale => {}
            RowStaleness::Fresh => {
                all_stale = false;
                break;
            }
            RowStaleness::Unknown => {
                // 回报给调用方：这一行需要人工订正，否则该终端一直显示在线。
                all_stale = false;
                unjudgeable.push((*id, ts.clone()));
                break;
            }
        }
    }
    if !all_stale {
        return Ok(OfflineOutcome {
            marked_offline: 0,
            unjudgeable,
        });
    }

    // 全部过期 → 按 **id** 精确置离线（而不是按 phone 批量改）
    //
    // **只改 `status`，不动 `update_time`**：这一列是「最后一次上报」的时刻，管理员
    // 靠它看出一台离线终端是刚掉线还是早就掉了。此前这里顺手写成「清理那一刻」，
    // 所有离线行的时间都变成了各自被清理的时间。
    //
    // **条件写**：`WHERE id = ? AND update_time = ?` —— `update_time` 带上**读到的
    // 原值**。这一条是**原子性**的关键：读（SELECT）与写（UPDATE）之间存在窗口，
    // 终端若在这期间发过心跳，`update_time` 会被刷新成更新的值 —— 此时若不加这条
    // 条件，仍会把它标成离线（**活着的终端被误判离线**）。
    // 加了之后心跳把值改掉了 → 条件不成立 → 影响 0 行 → 终端保持在线。
    //
    // 为什么能拿字符串做等值比较：能走到这里的行，`update_time` 一定**非空且
    // 可解析**（解析不出的一律按「还活跃」提前 return 了），所以不存在
    // `NULL = NULL` 的坑；而这些值都是定长数字时间戳，三方言的 `=` 都是
    // 字节/数字比较（MySQL 的 `utf8mb4_general_ci` 大小写不敏感，但这些值里
    // 只有数字与分隔符，不受影响）。
    let mut affected = 0u64;
    for (id, ts) in &rows {
        let seen = ts.clone().unwrap_or_default();
        let r = crate::dispatch_exec_dialect!(
            pool,
            |p| {
                sqlx::query(
                    "UPDATE gb_jt_terminal SET status = $1 \
                             WHERE id = $2 AND update_time = $3",
                )
                .bind(false)
                .bind(id)
                .bind(&seen)
                .execute(p)
            },
            |p| {
                sqlx::query(&pool.sql(
                    "UPDATE gb_jt_terminal SET status = ? \
                             WHERE id = ? AND update_time = ?",
                ))
                .bind(false)
                .bind(id)
                .bind(&seen)
                .execute(p)
            },
            |p| {
                sqlx::query(&pool.sql(
                    "UPDATE gb_jt_terminal SET status = ? \
                             WHERE id = ? AND update_time = ?",
                ))
                .bind(false)
                .bind(id)
                .bind(&seen)
                .execute(p)
            },
        )?;
        affected += r.rows_affected();
    }
    Ok(OfflineOutcome {
        marked_offline: affected,
        unjudgeable,
    })
}

/// 库里仍标在线的终端手机号（去重）。
///
/// 周期性兜底扫描的入口：先取这一小份名单，再由调用方逐个判断本进程有没有它的
/// 活会话，只对没有的调 [`mark_terminal_offline_if_stale`]。
///
/// `status` 在 postgres / mysql 是 `bool`、在 sqlite 是 `INTEGER`，绑 Rust 的 `true`
/// 三方言都成立（与 `count_online_terminals` 的写法一致）。
pub async fn list_online_phones(pool: &Pool) -> sqlx::Result<Vec<String>> {
    let sql = pool.sql("SELECT DISTINCT phone_number FROM gb_jt_terminal WHERE status = ?");
    crate::dispatch!(pool, |p| {
        sqlx::query_scalar::<_, String>(&sql)
            .bind(true)
            .fetch_all(p)
    })
}

/// 一行的 `update_time` 相对 deadline 的新旧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowStaleness {
    /// 比 deadline 早：这段时间没有上报。
    Stale,
    /// 不早于 deadline：这段时间有上报。
    Fresh,
    /// 空值或解析不出来的格式：无从判断。
    Unknown,
}

fn row_staleness(raw: Option<&str>, deadline_ts: i64) -> RowStaleness {
    match raw.and_then(parse_update_time) {
        Some(ts) if ts >= deadline_ts => RowStaleness::Fresh,
        Some(_) => RowStaleness::Stale,
        None => RowStaleness::Unknown,
    }
}

/// Phase 6.5: Update last reported position (longitude, latitude, time).
pub async fn update_last_position(
    pool: &Pool,
    phone: &str,
    longitude: f64,
    latitude: f64,
    time: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<u64> {
    let result = crate::dispatch_exec!(pool, |p| {
        sqlx::query(
        &pool.sql("UPDATE gb_jt_terminal SET longitude = ?, latitude = ?, register_time = ?, update_time = ? WHERE phone_number = ?")
    )
    .bind(longitude)
    .bind(latitude)
    .bind(time.to_rfc3339())
    .bind(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string())
    .bind(phone)
    .execute(p)
    })?;
    Ok(result.rows_affected())
}

// =================== Phase 6.4: Media item persistence ===================

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct JtMediaItem {
    pub id: i32,
    pub phone_number: String,
    pub channel_id: i32,
    pub media_id: i64,
    pub media_type: Option<i32>,
    pub media_format: Option<i32>,
    pub event_code: Option<i32>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub file_path: Option<String>,
    pub create_time: String,
}

/// Insert a JT/T 1078 media item (returned from 0x8802 media search).
pub async fn insert_media_item(
    pool: &Pool,
    phone: &str,
    channel_id: i32,
    media_id: u32,
    media_type: i32,
    media_format: i32,
    event_code: i32,
    start_time: &str,
    end_time: &str,
) -> sqlx::Result<u64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let result = crate::dispatch_exec!(pool, |p| {
        sqlx::query(
        &pool.sql("INSERT INTO gb_jt_media_item (phone_number, channel_id, media_id, media_type, media_format, event_code, start_time, end_time, create_time) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
    )
    .bind(phone)
    .bind(channel_id)
    .bind(media_id as i64)
    .bind(media_type)
    .bind(media_format)
    .bind(event_code)
    .bind(start_time)
    .bind(end_time)
    .bind(&now)
    .execute(p)
    })?;
    Ok(result.rows_affected())
}

/// List media items for a terminal within optional time range.
pub async fn list_media_items_by_terminal(
    pool: &Pool,
    phone: &str,
    start_time: Option<&str>,
    end_time: Option<&str>,
    limit: i32,
) -> sqlx::Result<Vec<JtMediaItem>> {
    let limit_64 = limit as i64;
    let rows: Vec<JtMediaItem> = match (start_time, end_time) {
        (Some(s), Some(e)) => crate::dispatch!(pool, |p| {
            sqlx::query_as::<_, JtMediaItem>(
                &pool.sql("SELECT * FROM gb_jt_media_item WHERE phone_number = ? AND start_time >= ? AND end_time <= ? ORDER BY start_time DESC LIMIT ?")
            )
            .bind(phone).bind(s).bind(e).bind(limit_64)
            .fetch_all(p)
        })?,
        _ => crate::dispatch!(pool, |p| {
            sqlx::query_as::<_, JtMediaItem>(
                &pool.sql("SELECT * FROM gb_jt_media_item WHERE phone_number = ? ORDER BY start_time DESC LIMIT ?")
            )
            .bind(phone).bind(limit_64)
            .fetch_all(p)
        })?,
    };
    Ok(rows)
}

// ============================================================================
// Phase 6.5: 区域/路线 持久化（GBServer 扩展，JT/T 808/1078 围栏管理）
// ============================================================================

/// 序列化成 **camelCase**：前端读的是 `phoneNumber`/
/// `centerLat`/`radiusM`/`pointsJson` 等，snake_case 会让表格整列空白。
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct JtAreaCircle {
    pub id: i64,
    pub phone_number: String,
    pub label: Option<String>,
    pub center_lat: f64,
    pub center_lon: f64,
    pub radius_m: i32,
    pub create_time: String,
    pub update_time: String,
}

/// 序列化成 **camelCase**：前端读的是 `phoneNumber`/
/// `centerLat`/`radiusM`/`pointsJson` 等，snake_case 会让表格整列空白。
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct JtAreaPolygon {
    pub id: i64,
    pub phone_number: String,
    pub label: Option<String>,
    pub points_json: String,
    pub create_time: String,
    pub update_time: String,
}

/// 序列化成 **camelCase**：前端读的是 `phoneNumber`/
/// `centerLat`/`radiusM`/`pointsJson` 等，snake_case 会让表格整列空白。
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct JtAreaRectangle {
    pub id: i64,
    pub phone_number: String,
    pub label: Option<String>,
    pub left_top_lat: f64,
    pub left_top_lon: f64,
    pub right_bottom_lat: f64,
    pub right_bottom_lon: f64,
    pub create_time: String,
    pub update_time: String,
}

/// 序列化成 **camelCase**：前端读的是 `phoneNumber`/
/// `centerLat`/`radiusM`/`pointsJson` 等，snake_case 会让表格整列空白。
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct JtRoute {
    pub id: i64,
    pub phone_number: String,
    pub label: Option<String>,
    pub waypoints_json: String,
    pub create_time: String,
    pub update_time: String,
}

pub async fn insert_area_circle(
    pool: &Pool,
    phone_number: &str,
    label: Option<&str>,
    center_lat: f64,
    center_lon: f64,
    radius_m: i32,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // `dialect_sql` 在**定义点**就把占位符改写成当前方言需要的形态
    // （postgres → `$1..$7`；mysql / sqlite → 原样 `?`）。
    // 放在定义点而不是只在执行点，是为了让「这段 SQL 文本从哪来、就是哪个方言的形态」
    // —— 下面 mysql 分支与 not(mysql) 分支共用同一个 `sql`，postgres 分支直接拿来用。
    let sql = pool.sql(
        "INSERT INTO gb_jt_area_circle (phone_number, label, center_lat, center_lon, \
         radius_m, create_time, update_time) VALUES (?, ?, ?, ?, ?, ?, ?)",
    );
    // `RETURNING` 只有 PostgreSQL / SQLite(≥3.35) 支持，**MySQL 不支持**
    // （会报 1064 语法错误）—— MySQL 走 `execute` + `last_insert_id()`。
    crate::dispatch_dialect!(
        pool,
        |p| {
            // `sql` 在定义点已经过 `dialect_sql` 处理，postgres 下就是 `$1..$n`，
            // 这里不必（也不应）再改写一次。
            let with_returning = format!("{sql} RETURNING id");
            let row: (i64,) = sqlx::query_as(&with_returning)
                .bind(phone_number)
                .bind(label)
                .bind(center_lat)
                .bind(center_lon)
                .bind(radius_m)
                .bind(&now)
                .bind(&now)
                .fetch_one(p)
                .await?;
            Ok(row.0)
        },
        |p| {
            let r = sqlx::query(&sql)
                .bind(phone_number)
                .bind(label)
                .bind(center_lat)
                .bind(center_lon)
                .bind(radius_m)
                .bind(&now)
                .bind(&now)
                .execute(p)
                .await?;
            return Ok(r.last_insert_id() as i64);
        },
        |p| {
            // `sql` 在定义点已经过 `dialect_sql` 处理，postgres 下就是 `$1..$n`，
            // 这里不必（也不应）再改写一次。
            let with_returning = format!("{sql} RETURNING id");
            let row: (i64,) = sqlx::query_as(&with_returning)
                .bind(phone_number)
                .bind(label)
                .bind(center_lat)
                .bind(center_lon)
                .bind(radius_m)
                .bind(&now)
                .bind(&now)
                .fetch_one(p)
                .await?;
            Ok(row.0)
        },
    )
}

pub async fn update_area_circle(
    pool: &Pool,
    id: i64,
    label: Option<&str>,
    center_lat: f64,
    center_lon: f64,
    radius_m: i32,
) -> sqlx::Result<u64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let n = crate::dispatch_exec!(pool, |p| {
sqlx::query(
        &pool.sql("UPDATE gb_jt_area_circle SET label = ?, center_lat = ?, center_lon = ?, radius_m = ?, update_time = ? WHERE id = ?")
    )
    .bind(label).bind(center_lat).bind(center_lon).bind(radius_m).bind(&now).bind(id)
    .execute(p)
})?
    .rows_affected();
    Ok(n)
}

pub async fn delete_area_circle(pool: &Pool, id: i64) -> sqlx::Result<u64> {
    let n = crate::dispatch_exec!(pool, |p| {
        sqlx::query(&pool.sql("DELETE FROM gb_jt_area_circle WHERE id = ?"))
            .bind(id)
            .execute(p)
    })?
    .rows_affected();
    Ok(n)
}

pub async fn list_area_circles_by_phone(
    pool: &Pool,
    phone_number: &str,
) -> sqlx::Result<Vec<JtAreaCircle>> {
    let rows = crate::dispatch!(pool, |p| {
        sqlx::query_as::<_, JtAreaCircle>(
            &pool.sql("SELECT * FROM gb_jt_area_circle WHERE phone_number = ? ORDER BY id DESC"),
        )
        .bind(phone_number)
        .fetch_all(p)
    })?;
    Ok(rows)
}

pub async fn insert_area_polygon(
    pool: &Pool,
    phone_number: &str,
    label: Option<&str>,
    points_json: &str,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let sql = pool.sql(
        "INSERT INTO gb_jt_area_polygon (phone_number, label, points_json, create_time, \
         update_time) VALUES (?, ?, ?, ?, ?)",
    );
    // 同 `insert_area_circle`：MySQL 没有 `RETURNING`。
    crate::dispatch_dialect!(
        pool,
        |p| {
            // `sql` 在定义点已经过 `dialect_sql` 处理，postgres 下就是 `$1..$n`，
            // 这里不必（也不应）再改写一次。
            let with_returning = format!("{sql} RETURNING id");
            let row: (i64,) = sqlx::query_as(&with_returning)
                .bind(phone_number)
                .bind(label)
                .bind(points_json)
                .bind(&now)
                .bind(&now)
                .fetch_one(p)
                .await?;
            Ok(row.0)
        },
        |p| {
            let r = sqlx::query(&sql)
                .bind(phone_number)
                .bind(label)
                .bind(points_json)
                .bind(&now)
                .bind(&now)
                .execute(p)
                .await?;
            return Ok(r.last_insert_id() as i64);
        },
        |p| {
            // `sql` 在定义点已经过 `dialect_sql` 处理，postgres 下就是 `$1..$n`，
            // 这里不必（也不应）再改写一次。
            let with_returning = format!("{sql} RETURNING id");
            let row: (i64,) = sqlx::query_as(&with_returning)
                .bind(phone_number)
                .bind(label)
                .bind(points_json)
                .bind(&now)
                .bind(&now)
                .fetch_one(p)
                .await?;
            Ok(row.0)
        },
    )
}

pub async fn delete_area_polygon(pool: &Pool, id: i64) -> sqlx::Result<u64> {
    let n = crate::dispatch_exec!(pool, |p| {
        sqlx::query(&pool.sql("DELETE FROM gb_jt_area_polygon WHERE id = ?"))
            .bind(id)
            .execute(p)
    })?
    .rows_affected();
    Ok(n)
}

pub async fn list_area_polygons_by_phone(
    pool: &Pool,
    phone_number: &str,
) -> sqlx::Result<Vec<JtAreaPolygon>> {
    let rows = crate::dispatch!(pool, |p| {
        sqlx::query_as::<_, JtAreaPolygon>(
            &pool.sql("SELECT * FROM gb_jt_area_polygon WHERE phone_number = ? ORDER BY id DESC"),
        )
        .bind(phone_number)
        .fetch_all(p)
    })?;
    Ok(rows)
}

pub async fn insert_area_rectangle(
    pool: &Pool,
    phone_number: &str,
    label: Option<&str>,
    lt_lat: f64,
    lt_lon: f64,
    rb_lat: f64,
    rb_lon: f64,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let sql = pool.sql(
        "INSERT INTO gb_jt_area_rectangle (phone_number, label, left_top_lat, left_top_lon, \
         right_bottom_lat, right_bottom_lon, create_time, update_time) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    );
    // 同 `insert_area_circle`：MySQL 没有 `RETURNING`。
    crate::dispatch_dialect!(
        pool,
        |p| {
            // `sql` 在定义点已经过 `dialect_sql` 处理，postgres 下就是 `$1..$n`，
            // 这里不必（也不应）再改写一次。
            let with_returning = format!("{sql} RETURNING id");
            let row: (i64,) = sqlx::query_as(&with_returning)
                .bind(phone_number)
                .bind(label)
                .bind(lt_lat)
                .bind(lt_lon)
                .bind(rb_lat)
                .bind(rb_lon)
                .bind(&now)
                .bind(&now)
                .fetch_one(p)
                .await?;
            Ok(row.0)
        },
        |p| {
            let r = sqlx::query(&sql)
                .bind(phone_number)
                .bind(label)
                .bind(lt_lat)
                .bind(lt_lon)
                .bind(rb_lat)
                .bind(rb_lon)
                .bind(&now)
                .bind(&now)
                .execute(p)
                .await?;
            return Ok(r.last_insert_id() as i64);
        },
        |p| {
            // `sql` 在定义点已经过 `dialect_sql` 处理，postgres 下就是 `$1..$n`，
            // 这里不必（也不应）再改写一次。
            let with_returning = format!("{sql} RETURNING id");
            let row: (i64,) = sqlx::query_as(&with_returning)
                .bind(phone_number)
                .bind(label)
                .bind(lt_lat)
                .bind(lt_lon)
                .bind(rb_lat)
                .bind(rb_lon)
                .bind(&now)
                .bind(&now)
                .fetch_one(p)
                .await?;
            Ok(row.0)
        },
    )
}

pub async fn update_area_rectangle(
    pool: &Pool,
    id: i64,
    label: Option<&str>,
    lt_lat: f64,
    lt_lon: f64,
    rb_lat: f64,
    rb_lon: f64,
) -> sqlx::Result<u64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let n = crate::dispatch_exec!(pool, |p| {
sqlx::query(
        &pool.sql("UPDATE gb_jt_area_rectangle SET label = ?, left_top_lat = ?, left_top_lon = ?, right_bottom_lat = ?, right_bottom_lon = ?, update_time = ? WHERE id = ?")
    )
    .bind(label).bind(lt_lat).bind(lt_lon).bind(rb_lat).bind(rb_lon).bind(&now).bind(id)
    .execute(p)
})?
    .rows_affected();
    Ok(n)
}

pub async fn delete_area_rectangle(pool: &Pool, id: i64) -> sqlx::Result<u64> {
    let n = crate::dispatch_exec!(pool, |p| {
        sqlx::query(&pool.sql("DELETE FROM gb_jt_area_rectangle WHERE id = ?"))
            .bind(id)
            .execute(p)
    })?
    .rows_affected();
    Ok(n)
}

pub async fn list_area_rectangles_by_phone(
    pool: &Pool,
    phone_number: &str,
) -> sqlx::Result<Vec<JtAreaRectangle>> {
    let rows = crate::dispatch!(pool, |p| {
        sqlx::query_as::<_, JtAreaRectangle>(
            &pool.sql("SELECT * FROM gb_jt_area_rectangle WHERE phone_number = ? ORDER BY id DESC"),
        )
        .bind(phone_number)
        .fetch_all(p)
    })?;
    Ok(rows)
}

pub async fn insert_route(
    pool: &Pool,
    phone_number: &str,
    label: Option<&str>,
    waypoints_json: &str,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let sql = pool.sql(
        "INSERT INTO gb_jt_route (phone_number, label, waypoints_json, create_time, \
         update_time) VALUES (?, ?, ?, ?, ?)",
    );
    // 同 `insert_area_circle`：MySQL 没有 `RETURNING`。
    crate::dispatch_dialect!(
        pool,
        |p| {
            // `sql` 在定义点已经过 `dialect_sql` 处理，postgres 下就是 `$1..$n`，
            // 这里不必（也不应）再改写一次。
            let with_returning = format!("{sql} RETURNING id");
            let row: (i64,) = sqlx::query_as(&with_returning)
                .bind(phone_number)
                .bind(label)
                .bind(waypoints_json)
                .bind(&now)
                .bind(&now)
                .fetch_one(p)
                .await?;
            Ok(row.0)
        },
        |p| {
            let r = sqlx::query(&sql)
                .bind(phone_number)
                .bind(label)
                .bind(waypoints_json)
                .bind(&now)
                .bind(&now)
                .execute(p)
                .await?;
            return Ok(r.last_insert_id() as i64);
        },
        |p| {
            // `sql` 在定义点已经过 `dialect_sql` 处理，postgres 下就是 `$1..$n`，
            // 这里不必（也不应）再改写一次。
            let with_returning = format!("{sql} RETURNING id");
            let row: (i64,) = sqlx::query_as(&with_returning)
                .bind(phone_number)
                .bind(label)
                .bind(waypoints_json)
                .bind(&now)
                .bind(&now)
                .fetch_one(p)
                .await?;
            Ok(row.0)
        },
    )
}

pub async fn delete_route(pool: &Pool, id: i64) -> sqlx::Result<u64> {
    let n = crate::dispatch_exec!(pool, |p| {
        sqlx::query(&pool.sql("DELETE FROM gb_jt_route WHERE id = ?"))
            .bind(id)
            .execute(p)
    })?
    .rows_affected();
    Ok(n)
}

pub async fn list_routes_by_phone(pool: &Pool, phone_number: &str) -> sqlx::Result<Vec<JtRoute>> {
    let rows = crate::dispatch!(pool, |p| {
        sqlx::query_as::<_, JtRoute>(
            &pool.sql("SELECT * FROM gb_jt_route WHERE phone_number = ? ORDER BY id DESC"),
        )
        .bind(phone_number)
        .fetch_all(p)
    })?;
    Ok(rows)
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    async fn make_pool() -> crate::db::Pool {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        use std::str::FromStr;
        use std::time::Duration;

        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .unwrap()
            .create_if_missing(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await
            .unwrap();
        // `db::Pool` 是运行期多态的枚举，本测试固定跑 SQLite 分支。
        let db_pool = crate::db::Pool::Sqlite(pool.clone());

        // 初始化本测试关心的 4 张表（不依赖 init-sqlite 的整 schema）
        for sql in [
            "CREATE TABLE gb_jt_area_circle (\
                id INTEGER PRIMARY KEY AUTOINCREMENT, phone_number TEXT NOT NULL, label TEXT, \
                center_lat REAL NOT NULL, center_lon REAL NOT NULL, radius_m INTEGER NOT NULL, \
                create_time TEXT NOT NULL, update_time TEXT NOT NULL)",
            "CREATE TABLE gb_jt_area_polygon (\
                id INTEGER PRIMARY KEY AUTOINCREMENT, phone_number TEXT NOT NULL, label TEXT, \
                points_json TEXT NOT NULL, create_time TEXT NOT NULL, update_time TEXT NOT NULL)",
            "CREATE TABLE gb_jt_area_rectangle (\
                id INTEGER PRIMARY KEY AUTOINCREMENT, phone_number TEXT NOT NULL, label TEXT, \
                left_top_lat REAL NOT NULL, left_top_lon REAL NOT NULL, \
                right_bottom_lat REAL NOT NULL, right_bottom_lon REAL NOT NULL, \
                create_time TEXT NOT NULL, update_time TEXT NOT NULL)",
            "CREATE TABLE gb_jt_route (\
                id INTEGER PRIMARY KEY AUTOINCREMENT, phone_number TEXT NOT NULL, label TEXT, \
                waypoints_json TEXT NOT NULL, create_time TEXT NOT NULL, update_time TEXT NOT NULL)",
        ] {
            crate::dispatch_exec!(&db_pool, |p| { sqlx::query(sql).execute(p) }).unwrap();
        }
        db_pool
    }

    #[tokio::test]
    async fn area_circle_crud_roundtrip() {
        let pool = make_pool().await;
        let id = insert_area_circle(&pool, "13800000001", Some("工厂围栏"), 31.5, 121.4, 500)
            .await
            .unwrap();
        assert!(id > 0);

        let items = list_area_circles_by_phone(&pool, "13800000001")
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].center_lat, 31.5);
        assert_eq!(items[0].center_lon, 121.4);
        assert_eq!(items[0].radius_m, 500);
        assert_eq!(items[0].label.as_deref(), Some("工厂围栏"));

        // update
        let n = update_area_circle(&pool, id, Some("新围栏"), 31.6, 121.5, 800)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let items = list_area_circles_by_phone(&pool, "13800000001")
            .await
            .unwrap();
        assert_eq!(items[0].label.as_deref(), Some("新围栏"));
        assert_eq!(items[0].radius_m, 800);

        // delete
        let n = delete_area_circle(&pool, id).await.unwrap();
        assert_eq!(n, 1);
        let items = list_area_circles_by_phone(&pool, "13800000001")
            .await
            .unwrap();
        assert_eq!(items.len(), 0);
    }

    #[tokio::test]
    async fn area_polygon_crud_roundtrip() {
        let pool = make_pool().await;
        let pts = r#"[{"lat":31.5,"lon":121.4},{"lat":31.6,"lon":121.4}]"#;
        let id = insert_area_polygon(&pool, "13800000002", Some("poly1"), pts)
            .await
            .unwrap();
        assert!(id > 0);

        let items = list_area_polygons_by_phone(&pool, "13800000002")
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].points_json.contains("31.5"));
        assert_eq!(items[0].label.as_deref(), Some("poly1"));

        assert_eq!(delete_area_polygon(&pool, id).await.unwrap(), 1);
        assert_eq!(
            list_area_polygons_by_phone(&pool, "13800000002")
                .await
                .unwrap()
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn area_rectangle_crud_roundtrip() {
        let pool = make_pool().await;
        let id = insert_area_rectangle(
            &pool,
            "13800000003",
            Some("rect1"),
            31.5,
            121.0,
            31.0,
            121.5,
        )
        .await
        .unwrap();
        let items = list_area_rectangles_by_phone(&pool, "13800000003")
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].left_top_lat, 31.5);
        assert_eq!(items[0].right_bottom_lon, 121.5);

        let n = update_area_rectangle(&pool, id, Some("rect1-updated"), 31.6, 121.1, 31.1, 121.6)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let items = list_area_rectangles_by_phone(&pool, "13800000003")
            .await
            .unwrap();
        assert_eq!(items[0].label.as_deref(), Some("rect1-updated"));

        assert_eq!(delete_area_rectangle(&pool, id).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn route_crud_roundtrip() {
        let pool = make_pool().await;
        let wps = r#"[{"lat":31.5,"lon":121.4},{"lat":31.6,"lon":121.5}]"#;
        let id = insert_route(&pool, "13800000004", Some("线路A"), wps)
            .await
            .unwrap();
        let items = list_routes_by_phone(&pool, "13800000004").await.unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].waypoints_json.contains("31.5"));
        assert_eq!(items[0].label.as_deref(), Some("线路A"));

        assert_eq!(delete_route(&pool, id).await.unwrap(), 1);
        assert_eq!(
            list_routes_by_phone(&pool, "13800000004")
                .await
                .unwrap()
                .len(),
            0
        );
    }

    /// 验证不同 phone_number 的围栏互不干扰（边界）
    #[tokio::test]
    async fn areas_are_scoped_by_phone() {
        let pool = make_pool().await;
        insert_area_circle(&pool, "13800000010", None, 1.0, 1.0, 100)
            .await
            .unwrap();
        insert_area_circle(&pool, "13800000011", None, 2.0, 2.0, 200)
            .await
            .unwrap();

        assert_eq!(
            list_area_circles_by_phone(&pool, "13800000010")
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            list_area_circles_by_phone(&pool, "13800000011")
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            list_area_circles_by_phone(&pool, "13800000099")
                .await
                .unwrap()
                .len(),
            0
        );
    }
}

/// 「会话超时 ⇒ 置离线」的条件写的专项测试。
#[cfg(test)]
mod offline_tests {
    use super::*;
    use chrono::Duration;

    async fn make_pool() -> crate::db::Pool {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        use std::str::FromStr;
        use std::time::Duration as StdDuration;

        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .unwrap()
            .create_if_missing(true)
            .busy_timeout(StdDuration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await
            .unwrap();
        let db_pool = crate::db::Pool::Sqlite(pool.clone());
        crate::dispatch_exec!(&db_pool, |p| {
            sqlx::query(
                "CREATE TABLE gb_jt_terminal (\
                id INTEGER PRIMARY KEY AUTOINCREMENT, phone_number TEXT, status INTEGER, \
                update_time TEXT, create_time TEXT)",
            )
            .execute(p)
        })
        .unwrap();
        db_pool
    }

    async fn insert_row(pool: &crate::db::Pool, phone: &str, status: i64, ts: &str) -> i64 {
        let sql = pool.sql(
            "INSERT INTO gb_jt_terminal (phone_number, status, update_time, create_time) \
             VALUES (?, ?, ?, ?)",
        );
        crate::dispatch_exec!(pool, |p| {
            sqlx::query(&sql)
                .bind(phone)
                .bind(status)
                .bind(ts)
                .bind(ts)
                .execute(p)
        })
        .unwrap();
        let sql = pool.sql("SELECT MAX(id) FROM gb_jt_terminal WHERE phone_number = ?");
        crate::dispatch!(pool, |p| {
            sqlx::query_scalar::<_, i64>(&sql).bind(phone).fetch_one(p)
        })
        .unwrap()
    }

    async fn status_of(pool: &crate::db::Pool, id: i64) -> i64 {
        let sql = pool.sql("SELECT status FROM gb_jt_terminal WHERE id = ?");
        crate::dispatch!(pool, |p| {
            sqlx::query_scalar::<_, i64>(&sql).bind(id).fetch_one(p)
        })
        .unwrap()
    }

    fn plain(ago: Duration) -> String {
        (chrono::Utc::now() - ago)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    }

    async fn update_time_of(pool: &crate::db::Pool, id: i64) -> Option<String> {
        let sql = pool.sql("SELECT update_time FROM gb_jt_terminal WHERE id = ?");
        crate::dispatch!(pool, |p| {
            sqlx::query_scalar::<_, Option<String>>(&sql)
                .bind(id)
                .fetch_one(p)
        })
        .unwrap()
    }

    /// 置离线只改 `status`：`update_time` 仍是**最后一次上报**的时刻。
    ///
    /// 此前置离线时把 `update_time` 写成「清理那一刻」，管理员从离线行看不出
    /// 这台终端到底多久没上报了（刚掉线与掉了一星期长得一样）。
    #[tokio::test]
    async fn marking_offline_keeps_the_last_report_time() {
        let pool = make_pool().await;
        let last_report = plain(Duration::seconds(600));
        let id = insert_row(&pool, "13800000007", 1, &last_report).await;
        let deadline = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        let n = mark_terminal_offline_if_stale(&pool, "13800000007", &deadline)
            .await
            .unwrap()
            .marked_offline;
        assert_eq!(n, 1, "超时的终端应被置离线");
        assert_eq!(status_of(&pool, id).await, 0);
        assert_eq!(
            update_time_of(&pool, id).await.as_deref(),
            Some(last_report.as_str()),
            "置离线不得覆盖最后一次上报的时刻"
        );
    }

    /// `update_time` 解析不出来时保持在线（既有方向），并且这种情况要能与「真的
    /// 还活跃」区分开、**回报给调用方** —— 此前两者混在一起，没有任何提示，这种行
    /// 就永远在线而没人知道该订正哪一行。提示由调用方打：会话摘除那条路径每次都
    /// 提示，周期性兜底扫描每个进程只提示一次，所以函数自己不记日志。
    #[tokio::test]
    async fn an_unparseable_update_time_is_recognised_reported_and_keeps_the_terminal_online() {
        let pool = make_pool().await;
        let id = insert_row(&pool, "13800000008", 1, "not-a-time").await;
        let deadline = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        let outcome = mark_terminal_offline_if_stale(&pool, "13800000008", &deadline)
            .await
            .unwrap();
        assert_eq!(outcome.marked_offline, 0, "解析不出时间的行不置离线");
        assert_eq!(
            outcome.unjudgeable,
            vec![(id as i32, Some("not-a-time".to_string()))],
            "判不了的行要连同原始值回报给调用方"
        );
        assert_eq!(status_of(&pool, id).await, 1);

        let now = chrono::Utc::now().timestamp();
        assert!(matches!(
            row_staleness(Some("not-a-time"), now),
            RowStaleness::Unknown
        ));
        assert!(matches!(row_staleness(None, now), RowStaleness::Unknown));
        assert!(matches!(
            row_staleness(Some(""), now),
            RowStaleness::Unknown
        ));
        assert!(matches!(
            row_staleness(Some(&plain(Duration::seconds(600))), now),
            RowStaleness::Stale
        ));
        assert!(matches!(
            row_staleness(Some(&plain(Duration::seconds(0))), now),
            RowStaleness::Fresh
        ));
    }

    /// 正常形态：**超时的终端**（最后一次上报早于 deadline）必须被置离线。
    #[tokio::test]
    async fn stale_terminal_is_marked_offline() {
        let pool = make_pool().await;
        // 生产超时是 60s，用同量级的时间差（此前测试回拨 2 分钟，绕开了真实形态）
        let id = insert_row(&pool, "13800000001", 1, &plain(Duration::seconds(60))).await;
        let deadline = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        let n = mark_terminal_offline_if_stale(&pool, "13800000001", &deadline)
            .await
            .unwrap()
            .marked_offline;
        assert_eq!(n, 1, "超时的终端应被置离线");
        assert_eq!(status_of(&pool, id).await, 0);
    }

    /// 刚活跃过的终端**不能**被置离线（同一秒也算活跃 → 严格小于）。
    #[tokio::test]
    async fn active_terminal_is_not_marked_offline() {
        let pool = make_pool().await;
        let id = insert_row(&pool, "13800000002", 1, &plain(Duration::seconds(0))).await;
        let deadline = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        let n = mark_terminal_offline_if_stale(&pool, "13800000002", &deadline)
            .await
            .unwrap()
            .marked_offline;
        assert_eq!(n, 0, "刚活跃过的终端不该被置离线");
        assert_eq!(status_of(&pool, id).await, 1);
    }

    /// 回归：**历史遗留的 RFC3339 格式**也必须能正确判过期。
    ///
    /// 这一列历史上被写过 RFC3339（`2026-10-24T04:04:11.123+00:00`）。用 SQL
    /// 直接比字符串时，同一日内 RFC3339 的第 10 位是 `'T'`（0x54）而纯格式是
    /// `' '`（0x20）→ 历史行**恒被判成"比 deadline 新"** → 条件恒成立 →
    /// 那些终端**永远显示在线**。现改为在 Rust 里解析成 epoch 再比。
    #[tokio::test]
    async fn legacy_rfc3339_timestamp_is_parsed_and_can_be_marked_offline() {
        let pool = make_pool().await;
        // 60 秒前的 RFC3339 时刻
        let rfc = (chrono::Utc::now() - Duration::seconds(60)).to_rfc3339();
        let id = insert_row(&pool, "13800000003", 1, &rfc).await;
        let deadline = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        let n = mark_terminal_offline_if_stale(&pool, "13800000003", &deadline)
            .await
            .unwrap()
            .marked_offline;
        assert_eq!(n, 1, "RFC3339 格式的历史行也必须能判出过期");
        assert_eq!(status_of(&pool, id).await, 0);
    }

    /// 回归：**重复行**（同一 phone 多行）不得出现"半离线"。
    ///
    /// `phone_number` 没有唯一约束。逐行判定会把"一行旧、一行新"的 phone 判成
    /// 过期（那一行被置离线），而新行仍在线 → 在线统计仍把死终端算在线。
    /// 现在的语义是：**全部行都过期才置离线**。
    #[tokio::test]
    async fn duplicate_rows_are_not_left_half_offline() {
        let pool = make_pool().await;
        let old_id = insert_row(&pool, "13800000004", 1, &plain(Duration::seconds(600))).await;
        let fresh_id = insert_row(&pool, "13800000004", 1, &plain(Duration::seconds(0))).await;
        assert_ne!(old_id, fresh_id, "应为两行");
        let deadline = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        let n = mark_terminal_offline_if_stale(&pool, "13800000004", &deadline)
            .await
            .unwrap()
            .marked_offline;
        assert_eq!(n, 0, "只要有一行还活跃，整个 phone 都不该被置离线");
        assert_eq!(status_of(&pool, old_id).await, 1, "旧行也不该被单独置离线");
        assert_eq!(status_of(&pool, fresh_id).await, 1);
    }

    /// 回归：重复行**全部**过期时，两行都要被置离线。
    #[tokio::test]
    async fn duplicate_rows_all_stale_are_all_marked_offline() {
        let pool = make_pool().await;
        let a = insert_row(&pool, "13800000005", 1, &plain(Duration::seconds(600))).await;
        let b = insert_row(&pool, "13800000005", 1, &plain(Duration::seconds(300))).await;
        let deadline = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        let n = mark_terminal_offline_if_stale(&pool, "13800000005", &deadline)
            .await
            .unwrap()
            .marked_offline;
        assert_eq!(n, 2, "全部过期的重复行都应被置离线");
        assert_eq!(status_of(&pool, a).await, 0);
        assert_eq!(status_of(&pool, b).await, 0);
    }

    /// 回归：**刚活跃的 RFC3339 历史行**不能被误置离线。
    ///
    /// 这是上面那条的**另一半**：解析不出来时按「还活跃」处理（安全方向），
    /// 所以一个刚活跃的 RFC3339 行必须**解析成功**才能正确判出"活跃" ——
    /// 若解析支被去掉，它会被当成"过期"而误置离线。
    #[tokio::test]
    async fn fresh_legacy_rfc3339_timestamp_is_not_marked_offline() {
        let pool = make_pool().await;
        let rfc = chrono::Utc::now().to_rfc3339();
        let id = insert_row(&pool, "13800000006", 1, &rfc).await;
        let deadline = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        let n = mark_terminal_offline_if_stale(&pool, "13800000006", &deadline)
            .await
            .unwrap()
            .marked_offline;
        assert_eq!(n, 0, "刚活跃的 RFC3339 行不该被置离线");
        assert_eq!(status_of(&pool, id).await, 1);
    }

    /// 兜底扫描的入口查询：只列仍标在线的终端，同一手机号的多行只出现一次。
    #[tokio::test]
    async fn listing_online_phones_returns_each_online_terminal_once() {
        let pool = make_pool().await;
        let now = plain(Duration::seconds(0));
        insert_row(&pool, "13800000010", 1, &now).await;
        insert_row(&pool, "13800000010", 1, &now).await;
        insert_row(&pool, "13800000011", 0, &now).await;

        let phones = list_online_phones(&pool).await.unwrap();
        assert_eq!(phones, vec!["13800000010".to_string()]);
    }

    /// `parse_update_time` 的三种形状：纯格式（UTC 墙钟）、RFC3339、带毫秒的纯格式。
    #[test]
    fn update_time_parser_handles_legacy_formats() {
        let plain_ts = "2026-10-24 04:04:11";
        let parsed = parse_update_time(plain_ts).expect("纯格式应能解析");
        assert_eq!(
            parsed,
            chrono::NaiveDateTime::parse_from_str(plain_ts, "%Y-%m-%d %H:%M:%S")
                .unwrap()
                .and_utc()
                .timestamp()
        );

        let rfc_ts = "2026-10-24T04:04:11.123+00:00";
        assert_eq!(
            parse_update_time(rfc_ts),
            Some(
                chrono::DateTime::parse_from_rfc3339(rfc_ts)
                    .unwrap()
                    .timestamp()
            )
        );

        let millis = "2026-10-24 04:04:11.123";
        assert!(
            parse_update_time(millis).is_some(),
            "带毫秒的纯格式也应能解析"
        );

        assert!(parse_update_time("").is_none());
        assert!(parse_update_time("not-a-time").is_none());
    }
}

/// 启动迁移（3D）：合并重复手机号的终端行 —— 保留配了鉴权码的行，都没配时
/// 保留 id 最小的行；被删行的通道记录迁到保留行名下。返回 (合并组数, 删除行数)。
pub async fn merge_duplicate_terminals(pool: &Pool) -> sqlx::Result<(usize, u64)> {
    // 每个重复组里保留哪一行：配了鉴权码的优先；都没配时 id 最小。
    let select_survivors = "SELECT id, phone_number FROM gb_jt_terminal t \
         WHERE phone_number IN (SELECT phone_number FROM gb_jt_terminal GROUP BY phone_number HAVING COUNT(*) > 1) \
         AND id = COALESCE( \
             (SELECT id FROM gb_jt_terminal t2 \
              WHERE t2.phone_number = t.phone_number AND t2.auth_code IS NOT NULL \
              ORDER BY id LIMIT 1), \
             (SELECT MIN(id) FROM gb_jt_terminal t3 WHERE t3.phone_number = t.phone_number))";
    let channel_id_column = pool.bigint_col("c.id");
    let select_channels = pool
        .sql(&format!(
            "SELECT {channel_id_column}, c.terminal_db_id, c.channel_id FROM gb_jt_channel c \
         JOIN gb_jt_terminal t ON t.id = c.terminal_db_id WHERE t.phone_number = ? \
         ORDER BY CASE WHEN c.terminal_db_id = ? THEN 0 ELSE 1 END, c.id"
        ))
        .into_owned();
    let move_channel = pool.sql("UPDATE gb_jt_channel SET terminal_db_id = ? WHERE id = ?");
    let delete_channel = pool.sql("DELETE FROM gb_jt_channel WHERE id = ?");
    let delete_terminals =
        pool.sql("DELETE FROM gb_jt_terminal WHERE phone_number = ? AND id != ?");

    let (merged, removed) = crate::dispatch!(pool, |p| {
        async {
            let mut tx = p.begin().await?;
            let keep_rows: Vec<(i32, String)> =
                sqlx::query_as(select_survivors).fetch_all(&mut *tx).await?;
            let mut removed = 0;
            for (keep_id, phone) in &keep_rows {
                let channels: Vec<(i64, i32, Option<i32>)> = sqlx::query_as(&select_channels)
                    .bind(phone)
                    .bind(keep_id)
                    .fetch_all(&mut *tx)
                    .await?;
                let mut channel_numbers = std::collections::HashSet::new();
                for (row_id, terminal_id, channel_number) in channels {
                    // 优先保留目标终端已有的通道，其次保留最早的重复通道。
                    // NULL 通道号不受唯一约束，保留原记录。
                    let duplicate =
                        channel_number.is_some_and(|number| !channel_numbers.insert(number));
                    if terminal_id == *keep_id {
                        continue;
                    }
                    if duplicate {
                        sqlx::query(&delete_channel)
                            .bind(row_id)
                            .execute(&mut *tx)
                            .await?;
                    } else {
                        sqlx::query(&move_channel)
                            .bind(keep_id)
                            .bind(row_id)
                            .execute(&mut *tx)
                            .await?;
                    }
                }
                removed += sqlx::query(&delete_terminals)
                    .bind(phone)
                    .bind(keep_id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            }
            tx.commit().await?;
            Ok::<_, sqlx::Error>((keep_rows.len(), removed))
        }
    })?;
    if merged > 0 {
        tracing::info!(merged, removed, "JT1078 终端去重完成");
    }
    Ok((merged, removed))
}

/// 合并完成后建 phone_number 唯一索引（幂等）。仍有重复时报错。
pub async fn enforce_unique_phone_number(pool: &Pool) -> sqlx::Result<()> {
    let remaining: i64 = crate::dispatch!(pool, |p| {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM (SELECT phone_number FROM gb_jt_terminal GROUP BY phone_number HAVING COUNT(*) > 1) AS duplicate_phones",
        )
        .fetch_one(p)
    })?;
    if remaining > 0 {
        return Err(sqlx::Error::Configuration(
            format!("仍有 {remaining} 个手机号存在重复行，唯一索引建不起来").into(),
        ));
    }
    let sql = match pool.dialect() {
        crate::db::Dialect::Postgres => {
            "CREATE UNIQUE INDEX IF NOT EXISTS uk_jt_terminal_phone_number ON gb_jt_terminal (phone_number)"
        }
        crate::db::Dialect::MySql => {
            "CREATE UNIQUE INDEX uk_jt_terminal_phone_number ON gb_jt_terminal (phone_number)"
        }
        crate::db::Dialect::Sqlite => {
            "CREATE UNIQUE INDEX IF NOT EXISTS uk_jt_terminal_phone_number ON gb_jt_terminal (phone_number)"
        }
    };
    match crate::dispatch_exec!(pool, |p| { sqlx::query(sql).execute(p) }) {
        Err(e) if pool.dialect().is_mysql() && crate::db::schema_init::is_already_exists(&e) => {
            Ok(())
        }
        result => result.map(|_| ()),
    }
}

#[cfg(test)]
mod dedupe_tests {
    use super::*;

    async fn insert_with_auth(pool: &Pool, phone: &str, auth: Option<&str>) -> i32 {
        crate::dispatch!(pool, |p| {
            sqlx::query_scalar::<_, i32>(
                "INSERT INTO gb_jt_terminal (phone_number, auth_code, status, create_time, update_time) \
                 VALUES (?, ?, 0, '2026-01-01', '2026-01-01') RETURNING id",
            )
            .bind(phone)
            .bind(auth)
            .fetch_one(p)
        })
        .unwrap()
    }

    /// 重复手机号合并：保留配了鉴权码的行；都没配时保留 id 最小的行。
    /// 合并后其余行被删除，终端的通道记录迁到保留行名下。
    #[tokio::test]
    async fn duplicates_merge_into_one_row() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let plain_small = insert_with_auth(&pool, "13912345678", None).await;
        let authed = insert_with_auth(&pool, "13912345678", Some("A1")).await;
        insert_with_auth(&pool, "13912345678", None).await;
        // 给第一行（将被删的行）挂一个通道，合并后要迁到保留行。
        crate::dispatch_exec!(&pool, |p| {
            sqlx::query("INSERT INTO gb_jt_channel (terminal_db_id, channel_id, name, update_time, create_time) VALUES (?, 1, 'ch', '2026-01-01', '2026-01-01')")
                .bind(plain_small)
                .execute(p)
        })
        .unwrap();

        let (merged, removed) = merge_duplicate_terminals(&pool).await.unwrap();
        assert!(merged >= 1, "no rows were merged");
        assert!(removed >= 2, "duplicate rows were not removed");

        let remaining: (i32, Option<String>) = crate::dispatch!(&pool, |p| {
            sqlx::query_as(
                "SELECT id, auth_code FROM gb_jt_terminal WHERE phone_number = '13912345678'",
            )
            .fetch_one(p)
        })
        .unwrap();
        assert_eq!(remaining.0, authed, "the authenticated row must survive");
        let _ = plain_small;
        let total: i64 = crate::dispatch!(&pool, |p| {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM gb_jt_terminal WHERE phone_number = '13912345678'",
            )
            .fetch_one(p)
        })
        .unwrap();
        assert_eq!(total, 1);
        // 通道记录跟着保留行走。
        let channels: i64 = crate::dispatch!(&pool, |p| {
            sqlx::query_scalar("SELECT COUNT(*) FROM gb_jt_channel WHERE terminal_db_id = ?")
                .bind(remaining.0)
                .fetch_one(p)
        })
        .unwrap();
        assert_eq!(channels, 1, "channels were lost in the merge");
    }

    /// 无重复时迁移是幂等的（0 合并、0 删除），且之后唯一索引可建。
    #[tokio::test]
    async fn migration_is_idempotent_and_builds_the_unique_index() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        insert_with_auth(&pool, "13912345678", None).await;
        insert_with_auth(&pool, "13987654321", None).await;
        let (merged, removed) = merge_duplicate_terminals(&pool).await.unwrap();
        assert_eq!((merged, removed), (0, 0));
        enforce_unique_phone_number(&pool).await.unwrap();
        // 唯一索引生效：再插同号会被拒。
        let duplicate = crate::dispatch_exec!(&pool, |p| {
            sqlx::query("INSERT INTO gb_jt_terminal (phone_number, status, create_time, update_time) VALUES ('13912345678', 0, '2026-01-02', '2026-01-02')")
                .execute(p)
        });
        assert!(duplicate.is_err(), "the unique index did not engage");
    }
}
