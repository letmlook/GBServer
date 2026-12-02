//! Position history table: gb_position_history
use serde::Serialize;
use sqlx::FromRow;

use crate::db::Pool;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct PositionHistory {
    pub id: i64,
    pub device_id: String,
    pub timestamp: String,
    pub longitude: f64,
    pub latitude: f64,
    pub altitude: f64,
    pub speed: f64,
    pub direction: f64,
}

pub async fn ensure_table(pool: &Pool) -> sqlx::Result<()> {
    // 三个驱动**同时**编进一个二进制之后，编译期 `#[cfg(feature = ...)]`
    // 的三份 CREATE TABLE 会**全部执行** —— 先落地的那份决定表结构，
    // 于是 sqlite 上建出 `id BIGINT AUTO_INCREMENT PRIMARY KEY` 的表
    // （不是 rowid 别名），后续 INSERT 报 "datatype mismatch"。
    // 改成**运行期**按当前方言三选一。
    let sql = match pool.dialect() {
        crate::db::Dialect::MySql => "CREATE TABLE IF NOT EXISTS gb_position_history (\n\n  id BIGINT AUTO_INCREMENT PRIMARY KEY,\n  device_id VARCHAR(50) NOT NULL,\n  timestamp VARCHAR(50) NOT NULL,\n  longitude DOUBLE,\n  latitude DOUBLE,\n  altitude DOUBLE,\n  speed DOUBLE,\n  direction DOUBLE\n)",
        crate::db::Dialect::Postgres => "CREATE TABLE IF NOT EXISTS gb_position_history (\n\n  id BIGSERIAL PRIMARY KEY,\n  device_id VARCHAR(50) NOT NULL,\n  timestamp VARCHAR(50) NOT NULL,\n  longitude DOUBLE PRECISION,\n  latitude DOUBLE PRECISION,\n  altitude DOUBLE PRECISION,\n  speed DOUBLE PRECISION,\n  direction DOUBLE PRECISION\n)",
        crate::db::Dialect::Sqlite => "CREATE TABLE IF NOT EXISTS gb_position_history (\n\n  id INTEGER PRIMARY KEY AUTOINCREMENT,\n  device_id VARCHAR(50) NOT NULL,\n  timestamp VARCHAR(50) NOT NULL,\n  longitude REAL,\n  latitude REAL,\n  altitude REAL,\n  speed REAL,\n  direction REAL\n)",
    };

    crate::dispatch_exec!(pool, |p| { sqlx::query(sql).execute(p) })?;
    Ok(())
}

pub async fn insert_position(
    pool: &Pool,
    device_id: &str,
    timestamp: &str,
    longitude: f64,
    latitude: f64,
    altitude: f64,
    speed: f64,
    direction: f64,
) -> sqlx::Result<u64> {
    let sql = pool.sql("INSERT INTO gb_position_history (device_id, timestamp, longitude, latitude, altitude, speed, direction) VALUES (?, ?, ?, ?, ?, ?, ?)").into_owned();

    let r = crate::dispatch_exec!(pool, |p| {
        sqlx::query(&sql)
            .bind(device_id)
            .bind(timestamp)
            .bind(longitude)
            .bind(latitude)
            .bind(altitude)
            .bind(speed)
            .bind(direction)
            .execute(p)
    })?;

    Ok(r.rows_affected())
}

pub async fn list_by_device_and_time(
    pool: &Pool,
    device_id: &str,
    start: Option<&str>,
    end: Option<&str>,
) -> sqlx::Result<Vec<PositionHistory>> {
    // 旧数据既有 SIP 的 T 分隔，也有平台写入的空格分隔。比较前统一分隔符。
    let time = "REPLACE(timestamp, 'T', ' ')";
    let sql = pool
        .sql(&format!(
            "SELECT id, device_id, timestamp, longitude, latitude, altitude, speed, direction
             FROM gb_position_history WHERE device_id = ? {}
             ORDER BY {time}, id",
            if start.is_some() && end.is_some() {
                "AND REPLACE(timestamp, 'T', ' ') >= ? AND REPLACE(timestamp, 'T', ' ') <= ?"
            } else {
                ""
            }
        ))
        .into_owned();
    if let (Some(start), Some(end)) = (start, end) {
        let start = start.replace('T', " ");
        let end = end.replace('T', " ");
        crate::dispatch!(pool, |p| {
            sqlx::query_as::<_, PositionHistory>(&sql)
                .bind(device_id)
                .bind(&start)
                .bind(&end)
                .fetch_all(p)
        })
    } else {
        crate::dispatch!(pool, |p| {
            sqlx::query_as::<_, PositionHistory>(&sql)
                .bind(device_id)
                .fetch_all(p)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn history_range_includes_both_wire_and_database_timestamps() {
        let state = crate::test_support::app_state().await;
        ensure_table(&state.pool).await.unwrap();
        for time in [
            "2026-12-02T12:00:00",
            "2026-12-02 12:30:00",
            "2026-12-03T12:00:00",
        ] {
            insert_position(&state.pool, "device", time, 116.4, 39.9, 0.0, 0.0, 0.0)
                .await
                .unwrap();
        }
        let rows = list_by_device_and_time(
            &state.pool,
            "device",
            Some("2026-12-02 11:00:00"),
            Some("2026-12-02 13:00:00"),
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].timestamp, "2026-12-02T12:00:00");
        assert_eq!(rows[1].timestamp, "2026-12-02 12:30:00");
    }
}
