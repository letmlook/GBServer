//! 真实库专项（`#[ignore]`，需要 `TEST_POSTGRES_URL` / `TEST_MYSQL_URL`）：
//! 分享令牌表（`gb_play_share`）在 PostgreSQL / MySQL 上的往返。
//!
//! sqlx-postgres 对列类型是严格校验的（MySQL / SQLite 宽松），`cargo test` 默认跑的
//! 是 SQLite —— 这一处只有拿到真实库上才验得出绑定类型对不对。表建成
//! **临时表**，不碰库里的现有数据；列类型照 `database/init-*.sql` 里真实的建法。

fn postgres_url() -> String {
    std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL is required")
}

fn mysql_url() -> String {
    std::env::var("TEST_MYSQL_URL").expect("TEST_MYSQL_URL is required")
}

const SHARE_TABLE: &str = "CREATE TEMPORARY TABLE gb_play_share (\
    token VARCHAR(64) PRIMARY KEY, device_id VARCHAR(128) NOT NULL, \
    channel_id VARCHAR(128) NOT NULL, expires_at BIGINT NOT NULL, created_at BIGINT NOT NULL)";

async fn check_share_tokens(db: gbserver::db::Pool) {
    // 临时表先建好，`ensure_table` 的 `IF NOT EXISTS` 不会重复建、也不报错
    gbserver::db::share_token::ensure_table(&db).await.unwrap();
    gbserver::db::share_token::insert(
        &db,
        "share_live",
        "34020000001320000001",
        "34020000001310000001",
        2_000,
        1_000,
    )
    .await
    .unwrap();
    gbserver::db::share_token::insert(
        &db,
        "share_old",
        "34020000001320000001",
        "34020000001310000001",
        1_500,
        1_000,
    )
    .await
    .unwrap();

    let row = gbserver::db::share_token::find_valid(&db, "share_live", 1_600)
        .await
        .unwrap()
        .expect("still valid");
    assert_eq!(
        (
            row.device_id.as_str(),
            row.channel_id.as_str(),
            row.expires_at,
            row.created_at
        ),
        ("34020000001320000001", "34020000001310000001", 2_000, 1_000)
    );
    assert!(
        gbserver::db::share_token::find_valid(&db, "share_old", 1_500)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        gbserver::db::share_token::find_valid(&db, "share_missing", 1_000)
            .await
            .unwrap()
            .is_none()
    );

    assert_eq!(
        gbserver::db::share_token::delete_expired(&db, 1_600)
            .await
            .unwrap(),
        1
    );
    assert!(
        gbserver::db::share_token::find_valid(&db, "share_live", 1_600)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        gbserver::db::share_token::delete_expired(&db, 1_600)
            .await
            .unwrap(),
        0
    );
}

/// 分享令牌表：PostgreSQL。
#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL and an isolated PostgreSQL database"]
async fn share_tokens_round_trip_on_postgres() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&postgres_url())
        .await
        .unwrap();
    sqlx::query(SHARE_TABLE).execute(&pool).await.unwrap();
    check_share_tokens(gbserver::db::Pool::Postgres(pool)).await;
}

/// 分享令牌表：MySQL。
#[tokio::test]
#[ignore = "requires TEST_MYSQL_URL and an isolated MySQL database"]
async fn share_tokens_round_trip_on_mysql() {
    let pool = sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(1)
        .connect(&mysql_url())
        .await
        .unwrap();
    sqlx::query(SHARE_TABLE).execute(&pool).await.unwrap();
    check_share_tokens(gbserver::db::Pool::MySql(pool)).await;
}
