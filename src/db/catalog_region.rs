//! Administrative catalog entries, scoped to their reporting device.
use serde::Serialize;
use sqlx::FromRow;

use crate::db::{Dialect, Pool};

#[derive(Debug, Clone, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct CatalogRegion {
    pub device_id: String,
    pub region_id: String,
    pub name: String,
    pub update_time: String,
}

pub fn is_region_id(id: &str) -> bool {
    matches!(id.len(), 2 | 4 | 6 | 8) && id.bytes().all(|b| b.is_ascii_digit())
}

pub async fn ensure_table(pool: &Pool) -> sqlx::Result<()> {
    let sql = "CREATE TABLE IF NOT EXISTS gb_catalog_region (device_id VARCHAR(50) NOT NULL, region_id VARCHAR(8) NOT NULL, name VARCHAR(255) NOT NULL, update_time VARCHAR(50) NOT NULL, PRIMARY KEY (device_id, region_id))";
    crate::dispatch_exec!(pool, |p| { sqlx::query(sql).execute(p) })?;
    Ok(())
}

pub async fn upsert(pool: &Pool, device_id: &str, region_id: &str, name: &str) -> sqlx::Result<()> {
    let sql = match pool.dialect() {
        Dialect::MySql => pool.sql("INSERT INTO gb_catalog_region (device_id, region_id, name, update_time) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE name=VALUES(name), update_time=VALUES(update_time)"),
        _ => pool.sql("INSERT INTO gb_catalog_region (device_id, region_id, name, update_time) VALUES (?, ?, ?, ?) ON CONFLICT (device_id, region_id) DO UPDATE SET name=excluded.name, update_time=excluded.update_time"),
    };
    let sql = sql.into_owned();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    crate::dispatch_exec!(pool, |p| {
        sqlx::query(&sql)
            .bind(device_id)
            .bind(region_id)
            .bind(name)
            .bind(&now)
            .execute(p)
    })?;
    Ok(())
}

pub async fn list_by_device(pool: &Pool, device_id: &str) -> sqlx::Result<Vec<CatalogRegion>> {
    let sql = pool.sql("SELECT device_id, region_id, name, update_time FROM gb_catalog_region WHERE device_id = ? ORDER BY region_id").into_owned();
    crate::dispatch!(pool, |p| {
        sqlx::query_as::<_, CatalogRegion>(&sql)
            .bind(device_id)
            .fetch_all(p)
    })
}

pub async fn delete_for_device(pool: &Pool, device_id: &str) -> sqlx::Result<()> {
    let sql = pool
        .sql("DELETE FROM gb_catalog_region WHERE device_id = ?")
        .into_owned();
    crate::dispatch_exec!(pool, |p| { sqlx::query(&sql).bind(device_id).execute(p) })?;
    Ok(())
}

/// Copy old region-shaped channel rows without removing references to them or
/// overwriting a newer region update. Safe to repeat on every startup.
pub async fn migrate_legacy(pool: &Pool) -> sqlx::Result<()> {
    #[derive(FromRow)]
    struct Legacy {
        device_id: Option<String>,
        gb_device_id: Option<String>,
        name: Option<String>,
    }
    let rows = crate::dispatch!(pool, |p| {
        sqlx::query_as::<_, Legacy>("SELECT device_id, gb_device_id, name FROM gb_device_channel WHERE LENGTH(gb_device_id) IN (2, 4, 6, 8)").fetch_all(p)
    })?;
    let sql = match pool.dialect() {
        Dialect::MySql => pool.sql("INSERT INTO gb_catalog_region (device_id, region_id, name, update_time) VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE region_id=VALUES(region_id)"),
        _ => pool.sql("INSERT INTO gb_catalog_region (device_id, region_id, name, update_time) VALUES (?, ?, ?, ?) ON CONFLICT (device_id, region_id) DO NOTHING"),
    };
    let sql = sql.into_owned();
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    for row in rows {
        let (Some(device), Some(region)) = (row.device_id, row.gb_device_id) else {
            continue;
        };
        if device.is_empty() || !is_region_id(&region) {
            continue;
        }
        let name = row.name.unwrap_or_default();
        crate::dispatch_exec!(pool, |p| {
            sqlx::query(&sql)
                .bind(&device)
                .bind(&region)
                .bind(&name)
                .bind(&now)
                .execute(p)
        })?;
    }
    Ok(())
}
