#![cfg(feature = "postgres")]

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL and an isolated PostgreSQL database"]
async fn catalog_point_type_migrates_old_postgres_table() {
    let url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL is required");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query("CREATE TEMPORARY TABLE gb_device_channel (id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let db = gbserver::db::Pool::Postgres(pool.clone());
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

/// Run against an isolated database initialized from init-postgresql-2.7.4.sql.
#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL and an isolated PostgreSQL database"]
async fn registered_device_can_be_read_with_channel_count() {
    let url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL is required");
    let pool = sqlx::PgPool::connect(&url)
        .await
        .expect("connect PostgreSQL");
    // `db::device::*` 现在接受运行期多态的 `db::Pool`
    // （原生 PgPool 仍用于直连 sqlx 查询）。
    let db_pool = gbserver::db::Pool::Postgres(pool.clone());
    let device_id = "34020000001320009999";
    sqlx::query("DELETE FROM gb_device WHERE device_id = $1")
        .bind(device_id)
        .execute(&pool)
        .await
        .expect("clear fixture");
    sqlx::query("INSERT INTO gb_device (device_id, on_line) VALUES ($1, true)")
        .bind(device_id)
        .execute(&pool)
        .await
        .expect("insert fixture");

    let result = gbserver::db::device::get_device_by_device_id(&db_pool, device_id).await;
    sqlx::query("DELETE FROM gb_device WHERE device_id = $1")
        .bind(device_id)
        .execute(&pool)
        .await
        .expect("clean fixture");
    let device = result
        .expect("registered device must be decodable")
        .expect("device exists");
    assert_eq!(device.on_line, Some(true));
    assert_eq!(device.channel_count, Some(0));
}

#[tokio::test]
#[ignore = "requires TEST_POSTGRES_URL and an isolated PostgreSQL database"]
async fn catalog_channels_satisfy_required_source_columns() {
    let url = std::env::var("TEST_POSTGRES_URL").expect("TEST_POSTGRES_URL is required");
    let pool = sqlx::PgPool::connect(&url)
        .await
        .expect("connect PostgreSQL");
    // `db::device::*` 现在接受运行期多态的 `db::Pool`
    // （原生 PgPool 仍用于直连 sqlx 查询）。
    let db_pool = gbserver::db::Pool::Postgres(pool.clone());
    gbserver::db::device::ensure_catalog_point_type(&db_pool)
        .await
        .unwrap();
    gbserver::db::device::ensure_catalog_point_type(&db_pool)
        .await
        .unwrap();
    let device_id = "34020000001320009998";
    sqlx::query("DELETE FROM gb_device_channel WHERE device_id = $1")
        .bind(device_id)
        .execute(&pool)
        .await
        .expect("clear channels");
    sqlx::query("DELETE FROM gb_device WHERE device_id = $1")
        .bind(device_id)
        .execute(&pool)
        .await
        .expect("clear device");
    let parent_id: i32 = sqlx::query_scalar(
        "INSERT INTO gb_device (device_id, on_line) VALUES ($1, true) RETURNING id",
    )
    .bind(device_id)
    .fetch_one(&pool)
    .await
    .expect("seed device");

    let single = gbserver::db::device::upsert_channel_from_catalog(
        &db_pool,
        device_id,
        "34020000001310009998",
        "Camera",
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
    .await;
    single.as_ref().expect("initial catalog upsert");
    let channel_id = "34020000001310009998";
    let catalog_item = |parental: Option<i32>| gbserver::sip::gb28181::xml_parser::ChannelInfo {
        device_id: channel_id.into(),
        name: "Camera".into(),
        status: "ON".into(),
        parental,
        point_type: parental.map(|value| if value == 1 { 3 } else { 9 }),
        ..Default::default()
    };
    let read_point = || async {
        sqlx::query_scalar::<_, Option<i32>>(
            "SELECT point_type FROM gb_device_channel WHERE gb_device_id = $1",
        )
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let inserted = gbserver::sip::gb28181::xml_parser::ChannelInfo {
        device_id: format!("{}-point", channel_id),
        name: "point".into(),
        status: "ON".into(),
        point_type: Some(3),
        install_time: Some("2026-01-02T03:04:05Z".into()),
        contact_info: Some("A & B".into()),
        record_save_days: Some(0),
        ..Default::default()
    };
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(&db_pool, device_id, &inserted)
        .await
        .unwrap();
    let inserted_value: Option<i32> =
        sqlx::query_scalar("SELECT point_type FROM gb_device_channel WHERE gb_device_id = $1")
            .bind(&inserted.device_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(inserted_value, Some(3));
    let details: (Option<String>, Option<String>, Option<i32>) = sqlx::query_as("SELECT install_time, contact_info, record_save_days FROM gb_device_channel WHERE gb_device_id = $1")
        .bind(&inserted.device_id).fetch_one(&pool).await.unwrap();
    assert_eq!(
        details,
        (
            Some("2026-01-02T03:04:05Z".into()),
            Some("A & B".into()),
            Some(0)
        )
    );
    let changed = gbserver::sip::gb28181::xml_parser::ChannelInfo {
        record_save_days: Some(30),
        contact_info: Some("updated".into()),
        ..inserted.clone()
    };
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(&db_pool, device_id, &changed)
        .await
        .unwrap();
    let updated: (Option<String>, Option<i32>) = sqlx::query_as(
        "SELECT contact_info, record_save_days FROM gb_device_channel WHERE gb_device_id = $1",
    )
    .bind(&inserted.device_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(updated, (Some("updated".into()), Some(30)));
    sqlx::query("DELETE FROM gb_device_channel WHERE gb_device_id = $1")
        .bind(&inserted.device_id)
        .execute(&pool)
        .await
        .unwrap();
    let read_parental = || async {
        sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
            "SELECT parental, gb_parental FROM gb_device_channel WHERE gb_device_id = $1",
        )
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(
        &db_pool,
        device_id,
        &catalog_item(Some(1)),
    )
    .await
    .unwrap();
    assert_eq!(read_parental().await, (Some(1), Some(1)));
    assert_eq!(read_point().await, Some(3));
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(
        &db_pool,
        device_id,
        &catalog_item(Some(0)),
    )
    .await
    .unwrap();
    assert_eq!(read_parental().await, (Some(0), Some(0)));
    assert_eq!(read_point().await, Some(9));
    sqlx::query("UPDATE gb_device_channel SET parental = 1 WHERE gb_device_id = $1")
        .bind(channel_id)
        .execute(&pool)
        .await
        .unwrap();
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(
        &db_pool,
        device_id,
        &catalog_item(Some(0)),
    )
    .await
    .unwrap();
    assert_eq!(read_parental().await, (Some(1), Some(0)));
    gbserver::sip::gb28181::catalog_sync::persist_catalog_item(
        &db_pool,
        device_id,
        &catalog_item(None),
    )
    .await
    .unwrap();
    assert_eq!(read_parental().await, (Some(1), Some(0)));
    assert_eq!(read_point().await, Some(9));
    let read = || async {
        sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
            "SELECT secrecy, gb_secrecy FROM gb_device_channel WHERE gb_device_id = $1",
        )
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(read().await, (Some(0), Some(0)));
    for (reported, expected) in [(Some(1), (Some(1), Some(1))), (None, (Some(1), Some(1)))] {
        gbserver::db::device::upsert_channel_from_catalog(
            &db_pool, device_id, channel_id, "Camera", None, None, None, None, None, None, true,
            None, None, None, None, None, reported,
        )
        .await
        .unwrap();
        assert_eq!(read().await, expected);
    }
    sqlx::query("UPDATE gb_device_channel SET secrecy = 0 WHERE gb_device_id = $1")
        .bind(channel_id)
        .execute(&pool)
        .await
        .unwrap();
    gbserver::db::device::upsert_channel_from_catalog(
        &db_pool,
        device_id,
        channel_id,
        "Camera",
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
    assert_eq!(read().await, (Some(0), Some(1)));
    let batch = if single.is_ok() {
        gbserver::db::device::batch_upsert_channels(
            &db_pool,
            device_id,
            &[gbserver::db::device::ChannelInsertData {
                name: "Camera 2".into(),
                gb_device_id: "34020000001310009997".into(),
                status: "ON".into(),
                longitude: None,
                latitude: None,
                has_audio: Some(false),
                channel_type: None,
            }],
        )
        .await
    } else {
        Ok(0)
    };
    let insert = gbserver::db::device::batch_insert_channels(
        &db_pool,
        device_id,
        &[gbserver::db::device::ChannelInsertData {
            name: "Camera 3".into(),
            gb_device_id: "34020000001310009996".into(),
            status: "ON".into(),
            longitude: None,
            latitude: None,
            has_audio: Some(false),
            channel_type: None,
        }],
    )
    .await;
    let source_columns: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT data_type, data_device_id FROM gb_device_channel WHERE device_id = $1 ORDER BY gb_device_id",
    )
    .bind(device_id)
    .fetch_all(&pool)
    .await
    .expect("read source columns");

    sqlx::query("DELETE FROM gb_device_channel WHERE device_id = $1")
        .bind(device_id)
        .execute(&pool)
        .await
        .expect("clean channels");
    sqlx::query("DELETE FROM gb_device WHERE device_id = $1")
        .bind(device_id)
        .execute(&pool)
        .await
        .expect("clean device");

    assert_eq!(single.expect("single catalog upsert"), true);
    assert_eq!(batch.expect("batch catalog upsert"), 1);
    assert_eq!(insert.expect("batch insert"), 1);
    assert_eq!(source_columns, vec![(0, parent_id); 3]);
}
