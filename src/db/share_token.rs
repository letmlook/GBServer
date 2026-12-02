//! 免登录分享播放的令牌。
//!
//! 此前令牌只存在进程内存里（`handlers/play.rs` 里一个 `Mutex<Vec<_>>`）：
//! 重启即失效，多实例各不相认，令牌里还带着过期时刻、随机位只有 32 位。
//! 现在落在 `gb_play_share` 表里：三个方言、多个实例看到的是同一份。
use super::Pool;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ShareTokenRow {
    pub token: String,
    pub device_id: String,
    pub channel_id: String,
    /// 过期时刻（Unix 秒）
    pub expires_at: i64,
    /// 创建时刻（Unix 秒）
    pub created_at: i64,
}

/// 时间一律存 Unix 秒：三种方言的日期时间类型与格式各不相同，比较却只需要大小。
const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS gb_play_share (\
    token VARCHAR(64) PRIMARY KEY, device_id VARCHAR(128) NOT NULL,\
    channel_id VARCHAR(128) NOT NULL, expires_at BIGINT NOT NULL, created_at BIGINT NOT NULL)";

/// 建表（幂等）。这张表不写进三个 init SQL，只由启动时的这一步建。
pub async fn ensure_table(pool: &Pool) -> sqlx::Result<()> {
    crate::dispatch_exec!(pool, |p| { sqlx::query(CREATE_TABLE).execute(p) })?;
    Ok(())
}

pub async fn insert(
    pool: &Pool,
    token: &str,
    device_id: &str,
    channel_id: &str,
    expires_at: i64,
    created_at: i64,
) -> sqlx::Result<()> {
    crate::dispatch_exec!(pool, |p| {
        sqlx::query(&pool.sql(
            "INSERT INTO gb_play_share (token, device_id, channel_id, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        ))
        .bind(token)
        .bind(device_id)
        .bind(channel_id)
        .bind(expires_at)
        .bind(created_at)
        .execute(p)
    })?;
    Ok(())
}

/// 按令牌取仍然有效的那一行；过期或不存在都是 `None`。
pub async fn find_valid(pool: &Pool, token: &str, now: i64) -> sqlx::Result<Option<ShareTokenRow>> {
    let row: Option<ShareTokenRow> = crate::dispatch!(pool, |p| {
        sqlx::query_as::<_, ShareTokenRow>(&pool.sql(
            "SELECT token, device_id, channel_id, expires_at, created_at FROM gb_play_share \
             WHERE token = ? AND expires_at > ?",
        ))
        .bind(token)
        .bind(now)
        .fetch_optional(p)
    })?;
    Ok(row)
}

/// 删掉已过期的行，返回删掉的条数。
pub async fn delete_expired(pool: &Pool, now: i64) -> sqlx::Result<u64> {
    let result = crate::dispatch_exec!(pool, |p| {
        sqlx::query(&pool.sql("DELETE FROM gb_play_share WHERE expires_at <= ?"))
            .bind(now)
            .execute(p)
    })?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> Pool {
        let pool = match crate::test_support::sqlite_pool_with_schema().await {
            Pool::Sqlite(pool) => pool,
            other => panic!("expected SQLite, got {other:?}"),
        };
        ensure_table(&Pool::Sqlite(pool.clone())).await.unwrap();
        // 每个用例从空表开始
        sqlx::query("DELETE FROM gb_play_share")
            .execute(&pool)
            .await
            .unwrap();
        Pool::Sqlite(pool)
    }

    async fn insert_sample(pool: &Pool, token: &str, expires_at: i64) {
        insert(
            pool,
            token,
            "34020000001320000001",
            "34020000001310000001",
            expires_at,
            1_000,
        )
        .await
        .unwrap();
    }

    /// 令牌能按原样取回，带设备与通道；过期之后取不到。
    #[tokio::test]
    async fn a_valid_token_is_found_and_an_expired_one_is_not() {
        let pool = pool().await;
        insert_sample(&pool, "share_alive", 2_000).await;
        insert_sample(&pool, "share_dead", 1_500).await;

        let row = find_valid(&pool, "share_alive", 1_600)
            .await
            .unwrap()
            .expect("still valid");
        assert_eq!(
            (
                row.device_id.as_str(),
                row.channel_id.as_str(),
                row.expires_at
            ),
            ("34020000001320000001", "34020000001310000001", 2_000)
        );
        // 恰好在到期那一刻已经无效
        assert!(find_valid(&pool, "share_dead", 1_500)
            .await
            .unwrap()
            .is_none());
        assert!(find_valid(&pool, "share_alive", 2_000)
            .await
            .unwrap()
            .is_none());
        assert!(find_valid(&pool, "share_missing", 1_000)
            .await
            .unwrap()
            .is_none());
        // 令牌是整串精确匹配，不做前缀或大小写折叠
        assert!(find_valid(&pool, "share_aliv", 1_000)
            .await
            .unwrap()
            .is_none());
        assert!(find_valid(&pool, "SHARE_ALIVE", 1_000)
            .await
            .unwrap()
            .is_none());
    }

    /// 过期清理只删该删的。
    #[tokio::test]
    async fn expired_rows_are_deleted_and_live_ones_kept() {
        let pool = pool().await;
        insert_sample(&pool, "share_old", 1_000).await;
        insert_sample(&pool, "share_edge", 1_500).await;
        insert_sample(&pool, "share_new", 2_500).await;
        assert_eq!(delete_expired(&pool, 1_500).await.unwrap(), 2);
        assert!(find_valid(&pool, "share_new", 1_500)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            delete_expired(&pool, 1_500).await.unwrap(),
            0,
            "再清一次没有可删的"
        );
    }

    /// 建表幂等：重复启动不会报错。
    #[tokio::test]
    async fn ensure_table_can_run_twice() {
        let pool = pool().await;
        ensure_table(&pool).await.unwrap();
        ensure_table(&pool).await.unwrap();
    }
}
