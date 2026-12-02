//! 真实库专项（`#[ignore]`，需要 `TEST_POSTGRES_URL` / `TEST_MYSQL_URL`）：
//! 报警订阅周期（`gb_device.subscribe_cycle_for_alarm`）在 PostgreSQL / MySQL 上的往返。
//!
//! sqlx-postgres 对列类型是严格校验的（MySQL / SQLite 宽松），`cargo test` 默认跑的
//! 是 SQLite —— 这一处只有拿到真实库上才验得出绑定类型对不对。表建成
//! **临时表**，不碰库里的现有数据；列类型照 `database/init-*.sql` 里真实的建法
//! （`on_line` 两种方言里都是 `bool`，MySQL 即 `tinyint(1)`）。

fn postgres_url() -> String {
    std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL is required")
}

fn mysql_url() -> String {
    std::env::var("TEST_MYSQL_URL").expect("TEST_MYSQL_URL is required")
}

/// 临时设备表里的两台设备：一台在线、一台离线。
async fn insert_two_devices(db: &gbserver::db::Pool) {
    // 占位符随方言走（PostgreSQL 是 `$1`）：`Pool::sql` 负责改写
    let sql = db.sql(
        "INSERT INTO gb_device (device_id, on_line) VALUES \
         ('34020000001320009901', ?), ('34020000001320009902', ?)",
    );
    gbserver::dispatch_exec!(db, |p| {
        sqlx::query(&sql).bind(true).bind(false).execute(p)
    })
    .unwrap();
}

async fn check_alarm_cycle(db: gbserver::db::Pool) {
    let online = "34020000001320009901";
    let offline = "34020000001320009902";
    insert_two_devices(&db).await;
    assert!(gbserver::db::device::get_devices_for_alarm_renewal(&db)
        .await
        .unwrap()
        .is_empty());

    let updated = gbserver::db::device::update_device_alarm_subscription(&db, online, 120)
        .await
        .unwrap();
    assert_eq!(updated, 1);
    assert_eq!(
        gbserver::db::device::get_devices_for_alarm_renewal(&db)
            .await
            .unwrap(),
        vec![(online.to_string(), 120)]
    );

    // 离线的设备即使周期非零也不在续订名单里
    gbserver::db::device::update_device_alarm_subscription(&db, offline, 300)
        .await
        .unwrap();
    assert_eq!(
        gbserver::db::device::get_devices_for_alarm_renewal(&db)
            .await
            .unwrap()
            .len(),
        1
    );

    // 退订：周期清零
    gbserver::db::device::update_device_alarm_subscription(&db, online, 0)
        .await
        .unwrap();
    assert!(gbserver::db::device::get_devices_for_alarm_renewal(&db)
        .await
        .unwrap()
        .is_empty());

    // 库里没有这台设备：更新 0 行，不报错
    assert_eq!(
        gbserver::db::device::update_device_alarm_subscription(&db, "34020000001320009999", 60)
            .await
            .unwrap(),
        0
    );
}

/// 报警订阅周期：PostgreSQL（`on_line` 是 `bool`，续订名单绑定布尔值）。
#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL and an isolated PostgreSQL database"]
async fn alarm_subscription_cycle_on_postgres() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&postgres_url())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TEMPORARY TABLE gb_device (\
         device_id VARCHAR(20) PRIMARY KEY, on_line bool default false, \
         subscribe_cycle_for_alarm integer default 0, update_time timestamp)",
    )
    .execute(&pool)
    .await
    .unwrap();
    check_alarm_cycle(gbserver::db::Pool::Postgres(pool)).await;
}

/// 报警订阅周期：MySQL（`on_line` 是 `bool`，即 `tinyint(1)`）。
#[tokio::test]
#[ignore = "requires TEST_MYSQL_URL and an isolated MySQL database"]
async fn alarm_subscription_cycle_on_mysql() {
    let pool = sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(1)
        .connect(&mysql_url())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TEMPORARY TABLE gb_device (\
         device_id VARCHAR(20) PRIMARY KEY, on_line bool default false, \
         subscribe_cycle_for_alarm integer default 0, update_time datetime)",
    )
    .execute(&pool)
    .await
    .unwrap();
    check_alarm_cycle(gbserver::db::Pool::MySql(pool)).await;
}
