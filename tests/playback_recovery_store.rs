use gbserver::db::{playback_recovery as journal, Pool};

/// 跑在同一个真实数据库上的用例共用一组表名，其中「旧表升级」用例会删表重建。
/// 这些用例必须串行执行，否则并发时会互相拆台。
async fn real_db_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn sample_record() -> journal::RecoveryRecord {
    let id = uuid::Uuid::new_v4().to_string();
    journal::RecoveryRecord {
        stream_type: gbserver::db::playback_recovery::PLAYBACK.to_string(),
        stream_id: format!("stream_{id}"),
        call_id: format!("call_{id}"),
        device_id: "device".into(),
        channel_id: "channel".into(),
        ssrc: "1200000001".into(),
        peer_addr: "127.0.0.1:5060".into(),
        transport: "udp".into(),
        local_tag: Some("local".into()),
        remote_tag: Some("remote".into()),
        media_server_id: "zlm".into(),
        app: "playback".into(),
        state: "active".into(),
        last_cseq: 1,
        media_port: None,
        created_at: Some("2026-11-24 12:00:00".into()),
        updated_at: Some("2026-11-24 12:00:00".into()),
    }
}

async fn exercise(pool: Pool) {
    journal::ensure_table(&pool).await.unwrap();
    journal::ensure_table(&pool).await.unwrap();
    let record = sample_record();
    journal::insert(&pool, &record).await.unwrap();
    let address = journal::DialogAddress {
        stream_id: record.stream_id.clone(),
        request_uri: "sip:channel@192.0.2.10:5060".into(),
        from_header: "<sip:platform@192.0.2.1:5060>;tag=local".into(),
        to_header: "<sip:channel@192.0.2.10:5060>;tag=remote".into(),
    };
    let mut unsafe_address = address.clone();
    unsafe_address.to_header = "<sip:channel:password@192.0.2.10:5060>;tag=remote".into();
    assert!(journal::insert_dialog_address(&pool, &unsafe_address)
        .await
        .is_err());
    assert!(journal::get_dialog_address(&pool, &record.stream_id)
        .await
        .unwrap()
        .is_none());
    journal::insert_dialog_address(&pool, &address)
        .await
        .unwrap();
    let route = journal::ObservedRoute {
        stream_id: record.stream_id.clone(),
        peer_addr: "192.0.2.10:15060".into(),
        transport: "tcp".into(),
    };
    journal::insert_observed_route(&pool, &route).await.unwrap();
    assert_eq!(
        journal::get_observed_route(&pool, &record.stream_id)
            .await
            .unwrap(),
        Some(route)
    );
    let routing = gbserver::sip::gb28181::recovery_routing::safe_routing(
        &gbserver::sip::gb28181::invite_session::SipRoutingHeaders {
            contacts: vec!["<sip:device@example.test>".into()],
            record_routes: vec![
                "<sip:first.example;lr>".into(),
                "<sip:second.example;lr>".into(),
            ],
        },
    )
    .unwrap();
    let invalid = gbserver::sip::gb28181::recovery_routing::SafeRouting {
        contact_uri: "sip:user:password@example.test".into(),
        record_route_uris: vec![],
    };
    assert!(
        journal::insert_safe_routing(&pool, &record.stream_id, &invalid)
            .await
            .is_err()
    );
    assert!(journal::get_safe_routing(&pool, &record.stream_id)
        .await
        .unwrap()
        .is_none());
    journal::insert_safe_routing(&pool, &record.stream_id, &routing)
        .await
        .unwrap();
    assert_eq!(
        journal::get_safe_routing(&pool, &record.stream_id)
            .await
            .unwrap(),
        Some(routing)
    );
    assert_eq!(
        journal::get_dialog_address(&pool, &record.stream_id)
            .await
            .unwrap(),
        Some(address.clone())
    );
    assert!(journal::insert_dialog_address(&pool, &address)
        .await
        .is_err());
    assert!(journal::list_retained(&pool)
        .await
        .unwrap()
        .contains(&record));
    assert!(journal::insert(&pool, &record).await.is_err());
    assert_eq!(
        journal::get(&pool, &record.stream_id).await.unwrap(),
        Some(record.clone())
    );
    // 下载的日志行带着它的种类往返：启动时的 SSRC 预留与恢复循环按它区分。
    let mut download = sample_record();
    download.stream_type = journal::DOWNLOAD.to_string();
    download.call_id = format!("download_{}", download.call_id);
    journal::insert(&pool, &download).await.unwrap();
    assert_eq!(
        journal::get(&pool, &download.stream_id).await.unwrap(),
        Some(download.clone())
    );
    assert!(journal::list_retained(&pool)
        .await
        .unwrap()
        .contains(&download));
    journal::delete(&pool, &download.stream_id).await.unwrap();
    // 收流端口在开端口之后才回填；行已不存在时不应报告成功。
    assert!(!journal::set_media_port(&pool, "missing-stream", 30002)
        .await
        .unwrap());
    assert!(journal::set_media_port(&pool, &record.stream_id, 30001)
        .await
        .unwrap());
    let stored = journal::get(&pool, &record.stream_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.media_port, Some(30001));
    assert_ne!(stored.updated_at, record.updated_at);
    assert_eq!(stored.created_at, record.created_at);
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let pool = pool.clone();
        let stream_id = record.stream_id.clone();
        tasks.push(tokio::spawn(async move {
            journal::reserve_cseq(&pool, &stream_id)
                .await
                .unwrap()
                .unwrap()
        }));
    }
    let mut values = Vec::new();
    for task in tasks {
        values.push(task.await.unwrap());
    }
    values.sort_unstable();
    assert_eq!(values, (2..=9).collect::<Vec<_>>());
    assert_eq!(
        journal::get(&pool, &record.stream_id)
            .await
            .unwrap()
            .unwrap()
            .last_cseq,
        9
    );
    assert_eq!(journal::reserve_cseq(&pool, "missing").await.unwrap(), None);
    assert_eq!(
        journal::reserve_cseq_at_least(&pool, &record.stream_id, Some("wrong-call"), 20)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        journal::reserve_cseq_at_least(&pool, &record.stream_id, Some(&record.call_id), 20)
            .await
            .unwrap(),
        Some(20)
    );
    assert_eq!(
        journal::reserve_cseq(&pool, &record.stream_id)
            .await
            .unwrap(),
        Some(21)
    );
    journal::delete(&pool, &record.stream_id).await.unwrap();
    assert!(journal::get_dialog_address(&pool, &record.stream_id)
        .await
        .unwrap()
        .is_none());
    assert!(journal::get_observed_route(&pool, &record.stream_id)
        .await
        .unwrap()
        .is_none());
    assert!(journal::get_safe_routing(&pool, &record.stream_id)
        .await
        .unwrap()
        .is_none());
    let mut exhausted = sample_record();
    exhausted.last_cseq = 2_147_483_647;
    journal::insert(&pool, &exhausted).await.unwrap();
    assert_eq!(
        journal::reserve_cseq(&pool, &exhausted.stream_id)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        journal::get(&pool, &exhausted.stream_id)
            .await
            .unwrap()
            .unwrap()
            .last_cseq,
        exhausted.last_cseq
    );
    journal::delete(&pool, &exhausted.stream_id).await.unwrap();
    for (state, local, remote) in [
        ("inviting", Some("local"), Some("remote")),
        ("active", None, Some("remote")),
        ("active", Some("local"), Some("")),
        ("local_cleaned", Some("local"), Some("remote")),
    ] {
        let mut incomplete = sample_record();
        incomplete.state = state.into();
        incomplete.local_tag = local.map(str::to_string);
        incomplete.remote_tag = remote.map(str::to_string);
        journal::insert(&pool, &incomplete).await.unwrap();
        assert_eq!(
            journal::reserve_cseq(&pool, &incomplete.stream_id)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            journal::get(&pool, &incomplete.stream_id)
                .await
                .unwrap()
                .unwrap()
                .last_cseq,
            1
        );
        journal::delete(&pool, &incomplete.stream_id).await.unwrap();
    }
    let mut pending = sample_record();
    pending.state = "cleanup_pending".into();
    journal::insert(&pool, &pending).await.unwrap();
    assert_eq!(
        journal::reserve_cseq(&pool, &pending.stream_id)
            .await
            .unwrap(),
        Some(2)
    );
    journal::delete(&pool, &pending.stream_id).await.unwrap();

    let mut dialog = sample_record();
    dialog.state = "inviting".into();
    dialog.remote_tag = None;
    journal::insert(&pool, &dialog).await.unwrap();
    assert!(!journal::activate_dialog(&pool, &dialog.stream_id, "")
        .await
        .unwrap());
    assert!(
        journal::activate_dialog(&pool, &dialog.stream_id, "device-tag")
            .await
            .unwrap()
    );
    assert!(
        !journal::activate_dialog(&pool, &dialog.stream_id, "different-tag")
            .await
            .unwrap()
    );
    assert_eq!(
        journal::get(&pool, &dialog.stream_id)
            .await
            .unwrap()
            .unwrap()
            .remote_tag
            .as_deref(),
        Some("device-tag")
    );
    assert!(journal::mark_cleanup_pending(&pool, &dialog.stream_id)
        .await
        .unwrap());
    assert!(
        !journal::activate_dialog(&pool, &dialog.stream_id, "late-tag")
            .await
            .unwrap()
    );
    assert_eq!(
        journal::reserve_cseq(&pool, &dialog.stream_id)
            .await
            .unwrap(),
        Some(2)
    );
    journal::delete(&pool, &dialog.stream_id).await.unwrap();
}

#[tokio::test]
async fn sqlite_journal_round_trip_and_concurrent_reservation() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    exercise(Pool::Sqlite(pool)).await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL"]
async fn postgres_journal_round_trip_and_concurrent_reservation() {
    let _lock = real_db_lock().await;
    let pool = sqlx::PgPool::connect(&std::env::var("TEST_POSTGRES_URL").unwrap())
        .await
        .unwrap();
    exercise(Pool::Postgres(pool)).await;
}

#[tokio::test]
#[ignore = "requires TEST_MYSQL_URL"]
async fn mysql_journal_round_trip_and_concurrent_reservation() {
    let _lock = real_db_lock().await;
    let pool = sqlx::MySqlPool::connect(&std::env::var("TEST_MYSQL_URL").unwrap())
        .await
        .unwrap();
    exercise(Pool::MySql(pool)).await;
}

#[tokio::test]
async fn sqlite_journal_survives_connection_reopen() {
    let path = std::env::temp_dir().join(format!("gbserver-recovery-{}.db", uuid::Uuid::new_v4()));
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let db = sqlx::SqlitePool::connect_with(options.clone())
        .await
        .unwrap();
    let pool = Pool::Sqlite(db.clone());
    journal::ensure_table(&pool).await.unwrap();
    let record = sample_record();
    journal::insert(&pool, &record).await.unwrap();
    assert_eq!(
        journal::reserve_cseq(&pool, &record.stream_id)
            .await
            .unwrap(),
        Some(2)
    );
    db.close().await;
    let db = sqlx::SqlitePool::connect_with(options).await.unwrap();
    let pool = Pool::Sqlite(db.clone());
    let loaded = journal::get(&pool, &record.stream_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.last_cseq, 2);
    assert_eq!(loaded.call_id, record.call_id);
    assert_eq!(
        journal::reserve_cseq(&pool, &record.stream_id)
            .await
            .unwrap(),
        Some(3)
    );
    db.close().await;
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn sqlite_delete_rolls_back_address_when_record_delete_fails() {
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let pool = Pool::Sqlite(db.clone());
    journal::ensure_table(&pool).await.unwrap();
    let record = sample_record();
    journal::insert(&pool, &record).await.unwrap();
    let address = journal::DialogAddress {
        stream_id: record.stream_id.clone(),
        request_uri: "sip:channel@example.test".into(),
        from_header: "<sip:p@example.test>;tag=a".into(),
        to_header: "<sip:c@example.test>;tag=b".into(),
    };
    journal::insert_dialog_address(&pool, &address)
        .await
        .unwrap();
    let route = journal::ObservedRoute {
        stream_id: record.stream_id.clone(),
        peer_addr: "192.0.2.10:15060".into(),
        transport: "tcp".into(),
    };
    journal::insert_observed_route(&pool, &route).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_record_delete BEFORE DELETE ON gb_playback_recovery BEGIN SELECT RAISE(ABORT, 'injected failure'); END").execute(&db).await.unwrap();
    assert!(journal::delete(&pool, &record.stream_id).await.is_err());
    assert_eq!(
        journal::get_dialog_address(&pool, &record.stream_id)
            .await
            .unwrap(),
        Some(address)
    );
    assert!(journal::get(&pool, &record.stream_id)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        journal::get_observed_route(&pool, &record.stream_id)
            .await
            .unwrap(),
        Some(route)
    );
}

/// 11-08 版日志表没有 `media_port` / `created_at` / `updated_at` 三列。
/// 启动升级必须给这种旧表补列，且不丢已有的行。
async fn upgrades_old_journal(pool: Pool) {
    // 上一次运行可能留下了表；本用例自带建表与清理。
    for table in [
        "gb_playback_safe_routing",
        "gb_playback_dialog_address",
        "gb_playback_observed_route",
        "gb_playback_recovery",
    ] {
        let _ = crate_test_helper::drop_table(&pool, table).await;
    }
    crate_test_helper::create_old_journal(&pool).await;
    let record = sample_record();
    crate_test_helper::insert_old_row(&pool, &record).await;
    journal::ensure_table(&pool).await.unwrap();
    journal::ensure_table(&pool).await.unwrap();
    let mut expected = record.clone();
    expected.created_at = None;
    expected.updated_at = None;
    let loaded = journal::get(&pool, &record.stream_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded, expected);
    assert!(journal::set_media_port(&pool, &record.stream_id, 30500)
        .await
        .unwrap());
    assert_eq!(
        journal::get(&pool, &record.stream_id)
            .await
            .unwrap()
            .unwrap()
            .media_port,
        Some(30500)
    );
    assert!(journal::get_dialog_address(&pool, &record.stream_id)
        .await
        .unwrap()
        .is_none());
    for table in [
        "gb_playback_safe_routing",
        "gb_playback_dialog_address",
        "gb_playback_observed_route",
        "gb_playback_recovery",
    ] {
        crate_test_helper::drop_table(&pool, table).await.unwrap();
    }
}

/// 旧表用的原生 SQL：这里不走被测模块，避免它的写法随实现一起变。
mod crate_test_helper {
    use super::Pool;

    pub async fn create_old_journal(pool: &Pool) {
        let ddl = "CREATE TABLE gb_playback_recovery (stream_id VARCHAR(128) PRIMARY KEY, call_id VARCHAR(128) NOT NULL UNIQUE, device_id VARCHAR(128) NOT NULL, channel_id VARCHAR(128) NOT NULL, ssrc VARCHAR(10) NOT NULL, peer_addr VARCHAR(128) NOT NULL, transport VARCHAR(16) NOT NULL, local_tag VARCHAR(128), remote_tag VARCHAR(128), media_server_id VARCHAR(128) NOT NULL, app VARCHAR(128) NOT NULL, state VARCHAR(32) NOT NULL, last_cseq BIGINT NOT NULL)";
        gbserver::dispatch_exec!(pool, |p| { sqlx::query(ddl).execute(p) }).unwrap();
    }

    pub async fn insert_old_row(
        pool: &Pool,
        record: &gbserver::db::playback_recovery::RecoveryRecord,
    ) {
        let sql = "INSERT INTO gb_playback_recovery (stream_id, call_id, device_id, channel_id, ssrc, peer_addr, transport, local_tag, remote_tag, media_server_id, app, state, last_cseq) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
        let sql = pool.sql(sql);
        gbserver::dispatch_exec!(pool, |p| {
            sqlx::query(&sql)
                .bind(&record.stream_id)
                .bind(&record.call_id)
                .bind(&record.device_id)
                .bind(&record.channel_id)
                .bind(&record.ssrc)
                .bind(&record.peer_addr)
                .bind(&record.transport)
                .bind(&record.local_tag)
                .bind(&record.remote_tag)
                .bind(&record.media_server_id)
                .bind(&record.app)
                .bind(&record.state)
                .bind(record.last_cseq)
                .execute(p)
        })
        .unwrap();
    }

    pub async fn drop_table(pool: &Pool, table: &str) -> sqlx::Result<()> {
        gbserver::dispatch_exec!(pool, |p| {
            sqlx::query(&format!("DROP TABLE IF EXISTS {table}")).execute(p)
        })
        .map(|_| ())
    }
}

#[tokio::test]
async fn sqlite_upgrades_old_journal_without_losing_records() {
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    upgrades_old_journal(Pool::Sqlite(db)).await;
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL"]
async fn postgres_upgrades_old_journal_without_losing_records() {
    let _lock = real_db_lock().await;
    let pool = sqlx::PgPool::connect(&std::env::var("TEST_POSTGRES_URL").unwrap())
        .await
        .unwrap();
    upgrades_old_journal(Pool::Postgres(pool)).await;
}

#[tokio::test]
#[ignore = "requires TEST_MYSQL_URL"]
async fn mysql_upgrades_old_journal_without_losing_records() {
    let _lock = real_db_lock().await;
    let pool = sqlx::MySqlPool::connect(&std::env::var("TEST_MYSQL_URL").unwrap())
        .await
        .unwrap();
    upgrades_old_journal(Pool::MySql(pool)).await;
}
