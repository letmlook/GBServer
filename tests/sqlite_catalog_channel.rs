#![cfg(feature = "sqlite")]

#[tokio::test]
async fn catalog_point_type_migration_upgrades_existing_database() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE gb_device_channel (id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let db = gbserver::db::Pool::Sqlite(pool.clone());
    gbserver::db::device::ensure_catalog_point_type(&db)
        .await
        .unwrap();
    gbserver::db::device::ensure_catalog_point_type(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO gb_device_channel (id, point_type) VALUES (1, 3)")
        .execute(&pool)
        .await
        .unwrap();
    let value: i32 = sqlx::query_scalar("SELECT point_type FROM gb_device_channel WHERE id = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(value, 3);
    sqlx::query("UPDATE gb_device_channel SET install_time = '2026-01-02T03:04:05Z', contact_info = 'contact', record_save_days = 0 WHERE id = 1")
        .execute(&pool).await.unwrap();
    let details: (String, String, i32) = sqlx::query_as(
        "SELECT install_time, contact_info, record_save_days FROM gb_device_channel WHERE id = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        details,
        ("2026-01-02T03:04:05Z".into(), "contact".into(), 0)
    );
}

#[tokio::test]
async fn catalog_writes_use_production_sqlite_schema() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("open SQLite");
    // `db::device::*` 现在接受运行期多态的 `db::Pool`
    // （原生 SqlitePool 仍用于直连 sqlx 查询）。
    let db_pool = gbserver::db::Pool::Sqlite(pool.clone());
    let schema = include_str!("../database/init-sqlite-2.7.4.sql");
    let cleaned = schema
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for statement in cleaned.split(';') {
        let statement = statement.trim();
        if statement.starts_with("CREATE") || statement.starts_with("INSERT") {
            sqlx::query(statement)
                .execute(&pool)
                .await
                .expect("initialize production schema");
        }
    }
    let device_id = "34020000001320009993";
    sqlx::query("INSERT INTO gb_device (device_id, on_line) VALUES (?, 1)")
        .bind(device_id)
        .execute(&pool)
        .await
        .expect("seed device");
    let parent_id: i64 = sqlx::query_scalar("SELECT id FROM gb_device WHERE device_id = ?")
        .bind(device_id)
        .fetch_one(&pool)
        .await
        .expect("parent id");

    let (_, entries) = gbserver::sip::gb28181::XmlParser::parse_catalog_channels(
        "<Response><DeviceList><Item><DeviceID>hierarchy-test</DeviceID><Name>Parent</Name><Parental>1</Parental><Status>ON</Status><Info><PointType>3</PointType><InstallTime>2026-01-02T03:04:05Z</InstallTime><ContactInfo>A &amp; B</ContactInfo><RecordSaveDays>0</RecordSaveDays></Info></Item></DeviceList></Response>",
    );
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(&db_pool, device_id, &entries[0])
        .await
        .unwrap();
    let stored: (Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT parental, gb_parental FROM gb_device_channel WHERE gb_device_id = ?",
    )
    .bind("hierarchy-test")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, (Some(1), Some(1)));
    let point: Option<i32> =
        sqlx::query_scalar("SELECT point_type FROM gb_device_channel WHERE gb_device_id = ?")
            .bind("hierarchy-test")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(point, Some(3));
    let details: (Option<String>, Option<String>, Option<i32>) = sqlx::query_as("SELECT install_time, contact_info, record_save_days FROM gb_device_channel WHERE gb_device_id = ?")
        .bind("hierarchy-test").fetch_one(&pool).await.unwrap();
    assert_eq!(
        details,
        (
            Some("2026-01-02T03:04:05Z".into()),
            Some("A & B".into()),
            Some(0)
        )
    );
    let channels = gbserver::db::device::list_channels_paged(&db_pool, device_id, 1, 20)
        .await
        .unwrap();
    assert_eq!(
        channels
            .iter()
            .find(|c| c.gb_device_id.as_deref() == Some("hierarchy-test"))
            .unwrap()
            .point_type,
        Some(3)
    );
    let (_, changed) = gbserver::sip::gb28181::XmlParser::parse_catalog_channels(
        "<Response><DeviceList><Item><DeviceID>hierarchy-test</DeviceID><Name>Parent</Name><Parental>0</Parental><Status>ON</Status><Info><PointType>9</PointType></Info></Item></DeviceList></Response>",
    );
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(&db_pool, device_id, &changed[0])
        .await
        .unwrap();
    let point: Option<i32> =
        sqlx::query_scalar("SELECT point_type FROM gb_device_channel WHERE gb_device_id = ?")
            .bind("hierarchy-test")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(point, Some(9));
    let read = || async {
        sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
            "SELECT parental, gb_parental FROM gb_device_channel WHERE gb_device_id = ?",
        )
        .bind("hierarchy-test")
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(read().await, (Some(0), Some(0)));
    sqlx::query("UPDATE gb_device_channel SET parental = 1 WHERE gb_device_id = ?")
        .bind("hierarchy-test")
        .execute(&pool)
        .await
        .unwrap();
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(&db_pool, device_id, &changed[0])
        .await
        .unwrap();
    assert_eq!(read().await, (Some(1), Some(0)));
    let (_, missing) = gbserver::sip::gb28181::XmlParser::parse_catalog_channels("<Response><DeviceList><Item><DeviceID>hierarchy-test</DeviceID><Name>Parent</Name><Status>ON</Status></Item></DeviceList></Response>");
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(&db_pool, device_id, &missing[0])
        .await
        .unwrap();
    assert_eq!(read().await, (Some(1), Some(0)));
    let details_after_missing: (Option<String>, Option<String>, Option<i32>) = sqlx::query_as("SELECT install_time, contact_info, record_save_days FROM gb_device_channel WHERE gb_device_id = ?")
        .bind("hierarchy-test").fetch_one(&pool).await.unwrap();
    assert_eq!(details_after_missing, details);
    sqlx::query("DELETE FROM gb_device_channel WHERE gb_device_id = ?")
        .bind("hierarchy-test")
        .execute(&pool)
        .await
        .unwrap();

    assert!(gbserver::db::device::upsert_channel_from_catalog(
        &db_pool,
        device_id,
        "34020000001310009993",
        "Camera 1",
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        None,
        None,
        None,
        Some(false),
        None,
        Some(0),
    )
    .await
    .expect("single catalog upsert"));
    let channel_id = "34020000001310009993";
    let values: (Option<i32>, Option<i32>) =
        sqlx::query_as("SELECT secrecy, gb_secrecy FROM gb_device_channel WHERE gb_device_id = ?")
            .bind(channel_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(values, (Some(0), Some(0)));
    for (reported, expected) in [(Some(1), (Some(1), Some(1))), (None, (Some(1), Some(1)))] {
        gbserver::db::device::upsert_channel_from_catalog(
            &db_pool, device_id, channel_id, "Camera 1", None, None, None, None, None, None, true,
            None, None, None, None, None, reported,
        )
        .await
        .unwrap();
        let actual: (Option<i32>, Option<i32>) = sqlx::query_as(
            "SELECT secrecy, gb_secrecy FROM gb_device_channel WHERE gb_device_id = ?",
        )
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(actual, expected);
    }
    sqlx::query("UPDATE gb_device_channel SET secrecy = 0 WHERE gb_device_id = ?")
        .bind(channel_id)
        .execute(&pool)
        .await
        .unwrap();
    gbserver::db::device::upsert_channel_from_catalog(
        &db_pool,
        device_id,
        channel_id,
        "Camera 1",
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        None,
        None,
        None,
        None,
        None,
        Some(1),
    )
    .await
    .unwrap();
    let actual: (Option<i32>, Option<i32>) =
        sqlx::query_as("SELECT secrecy, gb_secrecy FROM gb_device_channel WHERE gb_device_id = ?")
            .bind(channel_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(actual, (Some(0), Some(1)));
    let channel = |id: &str| gbserver::db::device::ChannelInsertData {
        name: id.into(),
        gb_device_id: id.into(),
        status: "ON".into(),
        longitude: None,
        latitude: None,
        has_audio: Some(false),
        channel_type: None,
    };
    assert_eq!(
        gbserver::db::device::batch_upsert_channels(
            &db_pool,
            device_id,
            &[channel("34020000001310009992")],
        )
        .await
        .expect("batch catalog upsert"),
        1
    );
    assert_eq!(
        gbserver::db::device::batch_insert_channels(
            &db_pool,
            device_id,
            &[channel("34020000001310009991")],
        )
        .await
        .expect("batch insert"),
        1
    );
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT data_type, data_device_id, channel_type FROM gb_device_channel WHERE device_id = ? ORDER BY gb_device_id",
    )
    .bind(device_id)
    .fetch_all(&pool)
    .await
    .expect("read channels");
    assert_eq!(rows, vec![(0, parent_id, 0); 3]);
}
