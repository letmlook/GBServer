#![cfg(feature = "sqlite")]

#[tokio::test]
async fn regions_are_scoped_to_the_reporting_device() {
    let raw = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let pool = gbserver::db::Pool::Sqlite(raw);
    gbserver::db::catalog_region::ensure_table(&pool)
        .await
        .unwrap();
    gbserver::db::catalog_region::upsert(&pool, "device-a", "340201", "东区 A")
        .await
        .unwrap();
    gbserver::db::catalog_region::upsert(&pool, "device-b", "340201", "东区 B")
        .await
        .unwrap();
    let a = gbserver::db::catalog_region::list_by_device(&pool, "device-a")
        .await
        .unwrap();
    let b = gbserver::db::catalog_region::list_by_device(&pool, "device-b")
        .await
        .unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    assert_eq!(a[0].name, "东区 A");
    assert_eq!(b[0].name, "东区 B");
    gbserver::db::catalog_region::delete_for_device(&pool, "device-a")
        .await
        .unwrap();
    assert!(
        gbserver::db::catalog_region::list_by_device(&pool, "device-a")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        gbserver::db::catalog_region::list_by_device(&pool, "device-b")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn legacy_regions_are_copied_without_overwriting_newer_values() {
    let raw = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE gb_device_channel (device_id TEXT, gb_device_id TEXT, name TEXT)")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("INSERT INTO gb_device_channel VALUES ('device-a', '340201', '旧名称'), ('device-a', 'bad123', 'not a region'), ('device-a', '34020000001310000001', 'camera')").execute(&raw).await.unwrap();
    let pool = gbserver::db::Pool::Sqlite(raw.clone());
    gbserver::db::catalog_region::ensure_table(&pool)
        .await
        .unwrap();
    gbserver::db::catalog_region::migrate_legacy(&pool)
        .await
        .unwrap();
    let first = gbserver::db::catalog_region::list_by_device(&pool, "device-a")
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].name, "旧名称");
    gbserver::db::catalog_region::upsert(&pool, "device-a", "340201", "新名称")
        .await
        .unwrap();
    gbserver::db::catalog_region::migrate_legacy(&pool)
        .await
        .unwrap();
    assert_eq!(
        gbserver::db::catalog_region::list_by_device(&pool, "device-a")
            .await
            .unwrap()[0]
            .name,
        "新名称"
    );
    let retained: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM gb_device_channel")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(retained, 3);
}

#[tokio::test]
async fn paged_catalog_regions_preserve_both_sources() {
    use gbserver::sip::gb28181::catalog_sync::CatalogSyncManager;
    let raw = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let pool = gbserver::db::Pool::Sqlite(raw);
    gbserver::db::catalog_region::ensure_table(&pool)
        .await
        .unwrap();
    let manager = CatalogSyncManager::new(pool.clone());
    for (owner, name) in [("device-a", "东区 A"), ("device-b", "东区 B")] {
        assert!(manager.try_start_query(owner, 7, "340201"));
        let body = format!("<Response><SN>7</SN><DeviceID>340201</DeviceID><SumNum>1</SumNum><DeviceList Num=\"1\"><Item><DeviceID>340201</DeviceID><Name>{name}</Name></Item></DeviceList></Response>");
        assert!(manager.handle_packet(owner, &body).await.unwrap());
    }
    let a = gbserver::db::catalog_region::list_by_device(&pool, "device-a")
        .await
        .unwrap();
    let b = gbserver::db::catalog_region::list_by_device(&pool, "device-b")
        .await
        .unwrap();
    assert_eq!(
        (a[0].name.as_str(), b[0].name.as_str()),
        ("东区 A", "东区 B")
    );
}

#[tokio::test]
async fn deleting_a_device_removes_only_its_region_sources() {
    let raw = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE gb_device (device_id TEXT)")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE gb_device_channel (device_id TEXT)")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("INSERT INTO gb_device VALUES ('device-a'), ('device-b')")
        .execute(&raw)
        .await
        .unwrap();
    let pool = gbserver::db::Pool::Sqlite(raw);
    gbserver::db::catalog_region::ensure_table(&pool)
        .await
        .unwrap();
    gbserver::db::catalog_region::upsert(&pool, "device-a", "340201", "A")
        .await
        .unwrap();
    gbserver::db::catalog_region::upsert(&pool, "device-b", "340201", "B")
        .await
        .unwrap();
    gbserver::db::device::delete_device_cascade(&pool, "device-a")
        .await
        .unwrap();
    assert!(
        gbserver::db::catalog_region::list_by_device(&pool, "device-a")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        gbserver::db::catalog_region::list_by_device(&pool, "device-b")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn legacy_region_is_not_listed_or_counted_as_a_channel() {
    let raw = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let schema = include_str!("../database/init-sqlite-2.7.4.sql")
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for stmt in schema
        .split(';')
        .map(str::trim)
        .filter(|stmt| stmt.starts_with("CREATE") || stmt.starts_with("INSERT"))
    {
        sqlx::query(stmt).execute(&raw).await.unwrap();
    }
    let pool = gbserver::db::Pool::Sqlite(raw.clone());
    sqlx::query("INSERT INTO gb_device (device_id,on_line) VALUES ('device-a',1)")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("INSERT INTO gb_device_channel (device_id,gb_device_id,name,create_time,update_time,data_type,data_device_id) VALUES ('device-a','340201','region','2026','2026',0,0), ('device-a','34020000001310000001','camera','2026','2026',0,0)").execute(&raw).await.unwrap();
    gbserver::db::catalog_region::migrate_legacy(&pool)
        .await
        .unwrap();
    let (rows, total) =
        gbserver::db::device::list_channels_filtered(&pool, "device-a", None, None, None, 1, 10)
            .await
            .unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].gb_device_id.as_deref(),
        Some("34020000001310000001")
    );
    assert_eq!(
        gbserver::db::device::count_channels(&pool, "device-a")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        gbserver::db::device::list_channels_for_device(&pool, "device-a")
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(gbserver::db::device::get_channel_by_device_and_channel_id(
        &pool, "device-a", "340201"
    )
    .await
    .unwrap()
    .is_none());
    for query in [None, Some("camera")] {
        for online in [None, Some(true), Some(false)] {
            for kind in [None, Some(0), Some(1)] {
                let list = gbserver::db::device::list_common_channels_paged(
                    &pool, 1, 10, query, online, kind,
                )
                .await
                .unwrap();
                let count = gbserver::db::device::count_common_channels(&pool, query, online, kind)
                    .await
                    .unwrap();
                let expected = if online == Some(false) || kind == Some(1) {
                    0
                } else {
                    1
                };
                assert_eq!(
                    list.len(),
                    expected,
                    "query={query:?} online={online:?} kind={kind:?}"
                );
                assert_eq!(
                    count, expected as i64,
                    "query={query:?} online={online:?} kind={kind:?}"
                );
            }
        }
    }
    let legacy_id: i64 =
        sqlx::query_scalar("SELECT id FROM gb_device_channel WHERE gb_device_id='340201'")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert!(gbserver::db::common_channel::get_by_id(&pool, legacy_id)
        .await
        .unwrap()
        .is_none());
    assert!(gbserver::db::device::get_channel_by_id(&pool, legacy_id)
        .await
        .unwrap()
        .is_none());
    assert!(
        gbserver::db::device::get_channel_by_channel_id(&pool, "340201")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        gbserver::db::common_channel::count_unusual_civilcode(&pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        gbserver::db::common_channel::count_unusual_parent(&pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        gbserver::db::device::count_all_channels(&pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        gbserver::db::device::count_online_channels(&pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        gbserver::db::device::get_device_by_device_id(&pool, "device-a")
            .await
            .unwrap()
            .unwrap()
            .channel_count,
        Some(1)
    );
    assert_eq!(
        gbserver::db::device::list_devices_paged(&pool, 1, 10, None, None)
            .await
            .unwrap()[0]
            .channel_count,
        Some(1)
    );
    assert_eq!(
        gbserver::db::device::list_all_devices(&pool).await.unwrap()[0].channel_count,
        Some(1)
    );
    assert_eq!(
        gbserver::db::device::list_all_channels(&pool)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        gbserver::db::common_channel::get_unusual_civilcode(&pool, 1, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        gbserver::db::common_channel::get_unusual_parent(&pool, 1, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    sqlx::query("UPDATE gb_device_channel SET longitude=120,latitude=30")
        .execute(&raw)
        .await
        .unwrap();
    assert_eq!(
        gbserver::db::common_channel::get_channels_for_map(&pool, None, None, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        gbserver::db::common_channel::update_device_civil_code(&pool, "device-a", "3402", "2026")
            .await
            .unwrap(),
        1
    );
    let unchanged: Option<String> =
        sqlx::query_scalar("SELECT civil_code FROM gb_device_channel WHERE id=?")
            .bind(legacy_id)
            .fetch_one(&raw)
            .await
            .unwrap();
    assert!(unchanged.is_none());
    assert_eq!(
        gbserver::db::common_channel::update(
            &pool,
            legacy_id,
            &gbserver::db::common_channel::ChannelWriteFields::default(),
            "2026"
        )
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        gbserver::db::device::update_channel_has_audio(&pool, legacy_id, true)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        gbserver::db::device::delete_channel_by_id(&pool, legacy_id)
            .await
            .unwrap(),
        0
    );
    let retained: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM gb_device_channel")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(retained, 2);
}
