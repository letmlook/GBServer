//! SQLite 数据库集成测试
//!
//! 验证 GBServer 在 SQLite 默认 feature 下的端到端行为：
//! 1. 内存 SQLite 数据库 schema 初始化成功
//! 2. 默认 admin 用户可登录
//! 3. CRUD 操作（device / user / channel）跨特性兼容
//! 4. 设备数量上限 check_sqlite_device_limit 行为正确
//! 5. PG/MySQL 专属语法未被误用
//!
//! 本测试仅在 `--features sqlite` 下运行；PG/MySQL feature 下会自动跳过。
//!
//! 运行：
//!   cargo test --test integration --features sqlite sqlite_compat
//!   cargo test --test integration --features sqlite -- --nocapture

#![cfg(feature = "sqlite")]

use gbserver::db;

#[tokio::test]
async fn sqlite_in_memory_schema_init_and_default_admin() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;
    use std::time::Duration;

    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));

    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await
        .expect("sqlite in-memory pool");

    // 复用生产 init SQL
    let sql = include_str!("../../database/init-sqlite-2.7.4.sql");
    let cleaned: String = sql
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with("--")
        })
        .collect::<Vec<_>>()
        .join("\n");

    for raw in cleaned.split(';') {
        let stmt = raw.trim();
        if stmt.is_empty() {
            continue;
        }
        let upper = stmt.to_uppercase();
        if !upper.starts_with("CREATE") && !upper.starts_with("INSERT") {
            continue;
        }
        sqlx::query(stmt).execute(&pool).await.unwrap_or_else(|e| {
            panic!(
                "init SQL failed: {} | stmt: {}",
                e,
                &stmt[..80.min(stmt.len())]
            )
        });
    }

    // 验证 gb_device 表存在且有 admin 用户
    let device_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM gb_device")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(device_count, 0, "fresh DB should have no devices");

    let admin_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM gb_user WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(admin_count, 1, "default admin user must be seeded");

    let role_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM gb_user_role")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(role_count, 1, "default admin role must be seeded");

    // 旧版脚本曾缺失、现已补齐的四张表（级联通道/分组/区域授权 + JT1078 通道）
    for tbl in [
        "gb_platform_channel",
        "gb_platform_group",
        "gb_platform_region",
        "gb_jt_channel",
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        )
        .bind(tbl)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(exists, "table {} must exist after schema init", tbl);
    }
    assert_eq!(role_count, 1, "admin role must be seeded");
}

#[tokio::test]
async fn sqlite_device_crud_roundtrip() {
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

    // `db::*` 函数现在接受运行期多态的 `db::Pool`；原生 pool 仍用于直连 sqlx 查询。
    let db_pool = db::Pool::Sqlite(pool.clone());

    let sql = include_str!("../../database/init-sqlite-2.7.4.sql");
    let cleaned: String = sql
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with("--")
        })
        .collect::<Vec<_>>()
        .join("\n");
    for raw in cleaned.split(';') {
        let stmt = raw.trim();
        if stmt.is_empty() {
            continue;
        }
        if !stmt.to_uppercase().starts_with("CREATE") && !stmt.to_uppercase().starts_with("INSERT")
        {
            continue;
        }
        let _ = sqlx::query(stmt).execute(&pool).await;
    }

    // 用 db::device::upsert_device 验证 SQLite 分支可工作
    db::device::upsert_device(
        &db_pool,
        "34020000001110000001",
        Some("测试摄像头-001"),
        Some("海康"),
        Some("DS-2CD"),
        Some("V5.5.0"),
        Some("UDP"),
        Some("passive"),
        Some("192.168.1.10"),
        Some(5060),
        true,
        Some("zlmediakit-1"),
        "2026-06-19 12:00:00",
    )
    .await
    .expect("upsert_device should succeed on SQLite");

    // 重新注册同一 device_id 应更新而非插入新行
    db::device::upsert_device(
        &db_pool,
        "34020000001110000001",
        Some("测试摄像头-001-更新"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        None,
        "2026-06-19 13:00:00",
    )
    .await
    .expect("re-upsert should succeed");

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM gb_device WHERE device_id = ?")
        .bind("34020000001110000001")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "upsert should keep single row per device_id");

    let name: String = sqlx::query_scalar("SELECT name FROM gb_device WHERE device_id = ?")
        .bind("34020000001110000001")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "测试摄像头-001-更新");
}

#[tokio::test]
async fn sqlite_device_limit_blocks_new_registration() {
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

    let sql = include_str!("../../database/init-sqlite-2.7.4.sql");
    let cleaned: String = sql
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with("--")
        })
        .collect::<Vec<_>>()
        .join("\n");
    for raw in cleaned.split(';') {
        let stmt = raw.trim();
        if stmt.is_empty() {
            continue;
        }
        if !stmt.to_uppercase().starts_with("CREATE") && !stmt.to_uppercase().starts_with("INSERT")
        {
            continue;
        }
        let _ = sqlx::query(stmt).execute(&pool).await;
    }

    // `db::*` 函数现在接受运行期多态的 `db::Pool`；原生 pool 仍用于直连 sqlx 查询。
    let db_pool = db::Pool::Sqlite(pool.clone());

    // 上限 2 设备
    let limit = Some(2usize);

    // 1. 添加第一个设备 → 允许
    db::device::upsert_device(
        &db_pool,
        "device-1",
        Some("d1"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        None,
        "2026-06-19 00:00:00",
    )
    .await
    .unwrap();
    db::device::check_sqlite_device_limit(&db_pool, "device-1", limit)
        .await
        .expect("first device should be allowed");

    // 2. 同一设备重注册（更新） → 允许
    db::device::check_sqlite_device_limit(&db_pool, "device-1", limit)
        .await
        .expect("existing device update should be allowed");

    // 3. 添加第二个设备 → 允许
    db::device::upsert_device(
        &db_pool,
        "device-2",
        Some("d2"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        None,
        "2026-06-19 00:00:01",
    )
    .await
    .unwrap();
    db::device::check_sqlite_device_limit(&db_pool, "device-2", limit)
        .await
        .expect("second device should be allowed");

    // 4. 第三个新设备 → 拒绝（已达上限）
    let err = db::device::check_sqlite_device_limit(&db_pool, "device-3", limit)
        .await
        .expect_err("third new device must be rejected");
    assert_eq!(err.current, 2);
    assert_eq!(err.limit, 2);
    assert!(
        err.to_string().contains("2/2"),
        "error msg should mention limit: {}",
        err
    );
}

#[tokio::test]
async fn sqlite_user_auth_login_succeeds() {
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

    let sql = include_str!("../../database/init-sqlite-2.7.4.sql");
    let cleaned: String = sql
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with("--")
        })
        .collect::<Vec<_>>()
        .join("\n");
    for raw in cleaned.split(';') {
        let stmt = raw.trim();
        if stmt.is_empty() {
            continue;
        }
        if !stmt.to_uppercase().starts_with("CREATE") && !stmt.to_uppercase().starts_with("INSERT")
        {
            continue;
        }
        let _ = sqlx::query(stmt).execute(&pool).await;
    }

    // admin / admin 的 MD5 = 21232f297a57a5a743894a0e4a801fc3
    let row: Option<(String, Option<i32>)> = sqlx::query_as(
        "SELECT u.username, u.role_id FROM gb_user u WHERE u.username = ? AND u.password = ?",
    )
    .bind("admin")
    .bind("21232f297a57a5a743894a0e4a801fc3")
    .fetch_optional(&pool)
    .await
    .unwrap();

    let (username, role_id) = row.expect("admin user should exist with matching password");
    assert_eq!(username, "admin");
    assert_eq!(role_id, Some(1));
}

/// Phase 4.5: list_all_streams unified format 验证（SQLite 路径）
///
/// Verifies that `gb_stream_push` and `gb_stream_proxy` rows are independently
/// queryable and that both contribute to a unified stream list with the expected
/// `stream_status` field — covering the DB layer of `GET /api/server/stream/all`.
#[tokio::test]
async fn test_list_all_streams_unified_format() {
    use gbserver::db::{stream_proxy, stream_push};
    use gbserver::state::{StreamState, StreamStatus};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;
    use std::time::Duration;

    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .create_if_missing(true)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .expect("sqlite in-memory pool");

    // `db::*` 函数现在接受运行期多态的 `db::Pool`；原生 pool 仍用于直连 sqlx 查询。
    let db_pool = db::Pool::Sqlite(pool.clone());

    // Init schema (includes gb_stream_push and gb_stream_proxy with stream_status column)
    let sql = include_str!("../../database/init-sqlite-2.7.4.sql");
    let cleaned: String = sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for stmt in cleaned.split(';') {
        let s = stmt.trim();
        if s.is_empty() {
            continue;
        }
        sqlx::query(s).execute(&pool).await.expect("init schema");
    }

    // Ensure stream_status column exists (defensive — init SQL has it but be safe)
    stream_push::ensure_stream_status_column(&db_pool)
        .await
        .expect("ensure push column");
    stream_proxy::ensure_stream_status_column(&db_pool)
        .await
        .expect("ensure proxy column");

    let now = "2026-06-20 10:00:00";

    // Insert one gb_stream_push row (pushing=true, stream_status='pushing')
    stream_push::add(&db_pool, "live", "push-test", "ms-1", now)
        .await
        .expect("stream_push add");
    // Fetch it back and update stream_status to pushing
    let pushes = stream_push::list_paged(&db_pool, 1, 10, None, None, None)
        .await
        .expect("list_paged push");
    assert!(!pushes.is_empty(), "should have at least one push row");
    let push_id: i64 = pushes[0].id as i64;
    // Update stream_status to 'pushing' so is_active returns true
    sqlx::query("UPDATE gb_stream_push SET stream_status = 'pushing' WHERE id = ?")
        .bind(push_id)
        .execute(&pool)
        .await
        .expect("update push stream_status");

    // Insert one gb_stream_proxy row (pulling=false, stream_status='active')
    let w = stream_proxy::StreamProxyWrite {
        app: Some("live"),
        stream: Some("proxy-test"),
        src_url: Some("rtsp://foo"),
        media_server_id: Some("ms-1"),
        name: Some("ProxyTest"),
        r#type: Some("default"),
        enable: Some(true),
        ..Default::default()
    };
    stream_proxy::add(&db_pool, &w, now)
        .await
        .expect("stream_proxy add");
    // Update stream_status to 'active'
    let proxies = stream_proxy::list_paged(&db_pool, 1, 10, None, None, None)
        .await
        .expect("list_paged proxy");
    assert!(!proxies.is_empty(), "should have at least one proxy row");
    let proxy_id: i64 = proxies[0].id as i64;
    sqlx::query("UPDATE gb_stream_proxy SET stream_status = 'active' WHERE id = ?")
        .bind(proxy_id)
        .execute(&pool)
        .await
        .expect("update proxy stream_status");

    // Re-fetch and verify unified format fields
    let pushes = stream_push::list_paged(&db_pool, 1, 10, None, None, None)
        .await
        .expect("list_paged push re-fetch");
    let proxies = stream_proxy::list_paged(&db_pool, 1, 10, None, None, None)
        .await
        .expect("list_paged proxy re-fetch");

    assert_eq!(pushes.len(), 1, "should have exactly 1 push row");
    assert_eq!(proxies.len(), 1, "should have exactly 1 proxy row");

    let p = &pushes[0];
    assert_eq!(p.app.as_deref(), Some("live"));
    assert_eq!(p.stream.as_deref(), Some("push-test"));
    assert_eq!(p.media_server_id.as_deref(), Some("ms-1"));
    assert_eq!(
        p.status(),
        StreamStatus::Pushing,
        "push row status should be Pushing"
    );
    assert!(p.status().is_active(), "push row is_active should be true");

    let pr = &proxies[0];
    assert_eq!(pr.app.as_deref(), Some("live"));
    assert_eq!(pr.stream.as_deref(), Some("proxy-test"));
    assert_eq!(pr.media_server_id.as_deref(), Some("ms-1"));
    assert_eq!(
        pr.status(),
        StreamStatus::Active,
        "proxy row status should be Active"
    );
    assert!(
        pr.status().is_active(),
        "proxy row is_active should be true"
    );

    // Unified count: push + proxy = 2 total
    let total = pushes.len() + proxies.len();
    let active = pushes.iter().filter(|s| s.status().is_active()).count()
        + proxies.iter().filter(|s| s.status().is_active()).count();
    assert_eq!(total, 2, "unified total should be 2");
    assert_eq!(active, 2, "both streams should be active");
}

/// Phase 3.7: cloud_record 三态 cfg 验证（SQLite 路径）
/// 验证 insert_records 落库后能按设备/通道用生产的 `list_filtered` 查回来，且分页正确
#[tokio::test]
async fn sqlite_cloud_record_insert_and_query_roundtrip() {
    use gbserver::db::cloud_record;
    use gbserver::sip::server::RecordInfoItem;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;
    use std::time::Duration;

    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .create_if_missing(true)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .expect("sqlite in-memory pool");

    // `db::*` 函数现在接受运行期多态的 `db::Pool`；原生 pool 仍用于直连 sqlx 查询。
    let db_pool = db::Pool::Sqlite(pool.clone());

    // 复用生产 init SQL
    let sql = include_str!("../../database/init-sqlite-2.7.4.sql");
    let cleaned: String = sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for stmt in cleaned.split(';') {
        let s = stmt.trim();
        if s.is_empty() {
            continue;
        }
        sqlx::query(s).execute(&pool).await.expect("init schema");
    }

    // 准备几条 mock RecordInfoItem
    let items = vec![
        RecordInfoItem {
            device_id: Some("ch1".to_string()),
            name: Some("seg-1.mp4".to_string()),
            file_path: Some("/record/seg-1.mp4".to_string()),
            address: None,
            start_time: Some("2026-06-10T10:00:00".to_string()),
            end_time: Some("2026-06-10T10:30:00".to_string()),
            secrecy: Some("0".to_string()),
            kind: Some("time".to_string()),
        },
        RecordInfoItem {
            device_id: Some("ch1".to_string()),
            name: Some("seg-2.mp4".to_string()),
            file_path: Some("/record/seg-2.mp4".to_string()),
            address: None,
            start_time: Some("2026-06-10T11:00:00".to_string()),
            end_time: Some("2026-06-10T11:30:00".to_string()),
            secrecy: Some("0".to_string()),
            kind: Some("time".to_string()),
        },
    ];

    // 落库
    let inserted = cloud_record::insert_records(
        &db_pool,
        "dev-1",
        "ch1",
        "2026-06-10T00:00:00",
        "2026-06-10T23:59:59",
        &items,
    )
    .await
    .expect("insert_records should succeed on sqlite");
    assert_eq!(inserted, 2, "应该插入 2 条 record");

    // 查询（page=1&count=10）：走平台列表与 SY list-url 共用的筛选查询。
    let filter = cloud_record::CloudRecordFilter {
        device_id: Some("dev-1"),
        channel_id: Some("ch1"),
        ..Default::default()
    };
    let (queried, total) = cloud_record::list_filtered(&db_pool, &filter, 1, 10)
        .await
        .expect("list_filtered should succeed on sqlite");
    assert_eq!(total, 2);
    assert_eq!(queried.len(), 2);
    let names: Vec<String> = queried.iter().filter_map(|r| r.file_name.clone()).collect();
    assert!(names.contains(&"seg-1.mp4".to_string()));
    assert!(names.contains(&"seg-2.mp4".to_string()));

    // 分页：page=1&count=1
    let (paged, _) = cloud_record::list_filtered(&db_pool, &filter, 1, 1)
        .await
        .expect("paged query should succeed");
    assert_eq!(paged.len(), 1, "page=1&count=1 应只返回 1 条");
}
