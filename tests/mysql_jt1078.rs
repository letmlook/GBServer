#![cfg(feature = "mysql")]

//! MySQL 专属回归：JT1078「会话超时 ⇒ 终端置离线」在 MySQL 8 上必须真的生效，且只改 `status`。
//!
//! 与 `postgres_jt1078.rs` 是同一条链路（`db::jt1078::mark_terminal_offline_if_stale`）。
//! 2026-11-30 置离线的 UPDATE 去掉了 `update_time = ?`（保留最后一次上报的时刻），
//! 三种方言的语句都变了；此前这条链路只在 sqlite 单测和 postgres 真库里跑过，
//! 这里让 MySQL 的分支也在真实库上跑一遍。
//!
//! ```bash
//! export TEST_MYSQL_URL='mysql://root:rootpw@127.0.0.1:3306/gbserver_test'
//! cargo test --locked --test mysql_jt1078 -- --ignored
//! ```
use std::time::Duration;

use gbserver::db::Pool;

async fn test_pool() -> sqlx::MySqlPool {
    let url = std::env::var("TEST_MYSQL_URL").expect("TEST_MYSQL_URL is required");
    sqlx::MySqlPool::connect(&url).await.expect("connect MySQL")
}

async fn insert_terminal(pool: &sqlx::MySqlPool, phone: &str, update_time: &str) -> i64 {
    sqlx::query(
        "INSERT INTO gb_jt_terminal (phone_number, status, create_time, update_time) \
         VALUES (?, 1, ?, ?)",
    )
    .bind(phone)
    .bind(update_time)
    .bind(update_time)
    .execute(pool)
    .await
    .expect("insert fixture")
    .last_insert_id() as i64
}

/// `(status, update_time)`。
async fn row_of(pool: &sqlx::MySqlPool, id: i64) -> (bool, Option<String>) {
    sqlx::query_as("SELECT status, update_time FROM gb_jt_terminal WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read row")
}

async fn cleanup(pool: &sqlx::MySqlPool, phone: &str) {
    sqlx::query("DELETE FROM gb_jt_terminal WHERE phone_number = ?")
        .bind(phone)
        .execute(pool)
        .await
        .expect("clean fixture");
}

fn plain(ago: Duration) -> String {
    (chrono::Utc::now() - ago)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// 过期的终端被置离线；`update_time` 仍是最后一次上报的时刻。
#[tokio::test]
#[ignore = "requires TEST_MYSQL_URL and an isolated initialized MySQL database"]
async fn stale_terminal_is_marked_offline_on_mysql_without_touching_update_time() {
    let pool = test_pool().await;
    let db_pool = Pool::MySql(pool.clone());
    let phone = "13900000101";
    cleanup(&pool, phone).await;
    // 10 分钟前上报 —— 早于下面的 deadline（用真实量级，不写「此刻」）。
    let old = plain(Duration::from_secs(600));
    let id = insert_terminal(&pool, phone, &old).await;

    let deadline = plain(Duration::ZERO);
    let affected = gbserver::db::jt1078::mark_terminal_offline_if_stale(&db_pool, phone, &deadline)
        .await
        .expect("mark_terminal_offline_if_stale 必须在 MySQL 上成功执行")
        .marked_offline;

    assert_eq!(affected, 1, "过期的终端应当被置离线");
    let (status, update_time) = row_of(&pool, id).await;
    assert!(!status, "status 应当变成离线");
    assert_eq!(
        update_time.as_deref(),
        Some(old.as_str()),
        "置离线不得覆盖最后一次上报的时刻"
    );

    cleanup(&pool, phone).await;
}

/// 活跃的终端（上报不早于 deadline）不能被置离线。
#[tokio::test]
#[ignore = "requires TEST_MYSQL_URL and an isolated initialized MySQL database"]
async fn fresh_terminal_is_not_marked_offline_on_mysql() {
    let pool = test_pool().await;
    let db_pool = Pool::MySql(pool.clone());
    let phone = "13900000102";
    cleanup(&pool, phone).await;
    let fresh = plain(Duration::ZERO);
    let id = insert_terminal(&pool, phone, &fresh).await;

    let deadline = plain(Duration::ZERO);
    let affected = gbserver::db::jt1078::mark_terminal_offline_if_stale(&db_pool, phone, &deadline)
        .await
        .expect("mark_terminal_offline_if_stale 必须在 MySQL 上成功执行")
        .marked_offline;

    assert_eq!(affected, 0, "刚上报过的终端不该被置离线");
    let (status, update_time) = row_of(&pool, id).await;
    assert!(status, "status 应当仍是在线");
    assert_eq!(update_time.as_deref(), Some(fresh.as_str()));

    cleanup(&pool, phone).await;
}

/// 兜底扫描的入口查询在 MySQL 上也要成立（`status` 是 `tinyint(1)`，绑 Rust 的 `true`）。
#[tokio::test]
#[ignore = "requires TEST_MYSQL_URL and an isolated initialized MySQL database"]
async fn listing_online_phones_works_on_mysql() {
    let pool = test_pool().await;
    let db_pool = Pool::MySql(pool.clone());
    const ONLINE: &str = "13900000003";
    const OFFLINE: &str = "13900000004";
    cleanup(&pool, ONLINE).await;
    cleanup(&pool, OFFLINE).await;

    let ts = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    insert_terminal(&pool, ONLINE, &ts).await;
    sqlx::query(
        "INSERT INTO gb_jt_terminal (phone_number, status, create_time, update_time) \
         VALUES (?, 0, ?, ?)",
    )
    .bind(OFFLINE)
    .bind(ts.as_str())
    .bind(ts.as_str())
    .execute(&pool)
    .await
    .expect("insert offline fixture");

    let mut phones = gbserver::db::jt1078::list_online_phones(&db_pool)
        .await
        .expect("list_online_phones 必须在 MySQL 上成功执行");
    phones.retain(|p| p == ONLINE || p == OFFLINE);
    assert_eq!(phones, vec![ONLINE.to_string()]);

    cleanup(&pool, ONLINE).await;
    cleanup(&pool, OFFLINE).await;
}
