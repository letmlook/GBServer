#![recursion_limit = "256"]

pub mod archive;
pub mod auth;
pub mod cascade;
pub mod cluster;
pub mod config;
pub mod db;
#[cfg(test)]
mod dialect_guard;
pub mod dyn_where;
pub mod error;
pub mod extract;
pub mod handlers;
pub mod jt1078;
pub mod logging;
pub mod metrics;
pub mod middleware;
pub mod openapi;
pub mod pagination;
pub mod playback_recovery;
pub mod response;
pub mod router;
pub mod rpc;
pub mod scheduler;
pub mod security;
pub mod serde_flex;
pub mod sip;
pub mod state;
pub mod state_store;
#[cfg(test)]
pub(crate) mod test_support;
pub mod timed_snapshot;
pub mod ws;
pub mod zlm;

use config::AppConfig;
use std::collections::HashMap;
use std::sync::Arc;

/// 启动期建表 / 迁移。**四个阶段严格按序**，顺序搞错了会导致全新库起不来：
///
/// 1. 不依赖任何既有表的幂等建表（`CREATE TABLE IF NOT EXISTS`）。
/// 2. 核心表缺失时按 `database/init-*.sql` 建表（PostgreSQL / MySQL 只重放其中
///    可以安全重放的语句，见 [`db::schema_init`]；SQLite 走自己的增量初始化）。
/// 3. 依赖表已存在的**列级迁移**（`ALTER TABLE ... ADD COLUMN`）。
/// 4. 旧库补表（幂等）。
///
/// 历史缺陷：第 3 步（`alarm` / `common_channel` / `stream_push` / `stream_proxy`
/// 的 `ensure_columns` / `ensure_stream_status_column`）曾被排在第 2 步**之前**。
/// 全新数据库上那些表还不存在，迁移会直接报 `no such table: gb_stream_push`；
/// 旧代码用 `let _ =` 把错误吞掉，所以表面能启动。一旦改为如实传播错误
/// （见「静默失败」修复），全新部署会**直接启动失败** —— 这正是运行时冒烟
/// 测试抓到的第一个问题。
///
/// 历史缺陷二（2026-11-24，`OPEN_ISSUES.md` B48）：PostgreSQL / MySQL 分支自己解析
/// 脚本，筛选区分大小写、跳过以注释开头的语句，还把执行错误吞掉。脚本的语句大多是
/// 小写的，于是全新库上只建出启动早期的 6 张表，打印完「初始化完成」就在第 3 阶段
/// 退出。现在解析只有 [`db::schema_init`] 一份，失败如实传播。
/// 幂等补齐**缺失的表/索引**：把 schema 脚本里所有
/// `CREATE TABLE / CREATE INDEX … IF NOT EXISTS` 重放一遍。
///
/// 为什么需要它：`init-*.sql` 只在**全新**数据库上执行
/// （postgres 的 `docker-entrypoint-initdb.d` 仅在数据目录为空时跑一次），
/// 于是后续版本新增的表在既有部署上**永远不会被创建**。
/// 实测：一个 27 表的 postgres 库缺少 `gb_log` 与 `gb_platform_catalog`，
/// 表现为"日志写不进去、目录接口报错"，而启动日志里毫无提示。
///
/// 其他方言同理（MySQL 的 `CREATE INDEX` 不支持 `IF NOT EXISTS`，
/// 重复时会报 `Duplicate key name`，这类错误按良性处理）。
///
/// **只重放 CREATE**：脚本里有 24 条 `drop table`（重放会清库）、
/// `INSERT`（会重复种子数据）与 `ALTER`（列级迁移有专门的 `ensure_columns`）。
async fn ensure_schema_objects(pool: &db::Pool, kind: db::schema_init::StatementKind) {
    let mut replayed = 0usize;
    for stmt in db::schema_init::split_statements(db::schema_init::init_script(pool.dialect())) {
        if db::schema_init::classify(&stmt) != kind {
            continue;
        }
        replayed += 1;
        let res = crate::dispatch_exec!(pool, |p| { sqlx::query(&stmt).execute(p) });
        if let Err(e) = res {
            // "already exists" / MySQL 的 "Duplicate key name" 都是幂等重放的正常结果
            if !db::schema_init::is_already_exists(&e) {
                tracing::warn!("[schema] 建表/建索引语句执行失败（已跳过）: {}", e);
            }
        }
    }
    tracing::debug!(?kind, replayed, "[schema] 已重放 CREATE 语句");
}

/// 一条"列类型纠正"规则：把 `table.column` 从任意旧类型改成 `target`。
///
/// `using` 是 PostgreSQL `ALTER COLUMN … TYPE … USING <expr>` 的表达式
/// （旧列与目标类型不兼容时必须给；空的表示可隐式转换）。
struct PgColumnFix {
    table: &'static str,
    column: &'static str,
    /// 期望类型（`information_schema.columns.data_type` 的取值，如 `bigint`）。
    target: &'static str,
    /// 旧类型（只有等于它才迁移，避免无谓重写表）。
    from: &'static str,
    using: &'static str,
}

/// PostgreSQL 列类型纠正（幂等）。
///
/// 为什么必须做：三种方言里**只有 postgres 严格校验列宽/列类型**
/// （sqlite 动态类型、mysql 宽进严出），同一个 `i64` 字段在 mysql/sqlite 上
/// 一切正常，在 postgres 上则抛
/// `mismatched types; Rust type i64 (as SQL type INT8) is not compatible with SQL type INT4`。
/// 而 `database/init-postgresql-*.sql` 只在**全新**数据目录上执行一次
/// （docker-entrypoint-initdb.d 的语义），既有部署里这些列会一直是旧类型
/// —— 这正是 2026-09-12 postgres 冒烟测试抓到的：
/// `/api/log/list` 直接 500（`gb_log.id` INT4 vs Rust i64）、
/// `/api/jt1078/terminal/list` 500（`plate_color` VARCHAR vs Rust i32）、
/// JT1078 围栏列表无法解码（`gb_jt_area_*.id` INT4）。
///
/// 列表是**硬编码常量**（不来自用户输入），因此这里的 `format!` 不构成注入面。
async fn ensure_pg_column_types(pool: &db::Pool) -> anyhow::Result<()> {
    // 列宽纠正是 postgres 独有的（只有它严格校验列类型），其它方言直接跳过。
    if !pool.dialect().is_postgres() {
        return Ok(());
    }
    const FIXES: &[PgColumnFix] = &[
        // Rust 侧以 `i64` 解码的 id 列。serial → bigserial。
        PgColumnFix {
            table: "gb_log",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_device_alarm",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_device_mobile_position",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_cloud_record",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_platform_region",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_platform_group",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_platform_catalog",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_jt_area_circle",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_jt_area_polygon",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_jt_area_rectangle",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        PgColumnFix {
            table: "gb_jt_route",
            column: "id",
            target: "bigint",
            from: "integer",
            using: "",
        },
        // `JtTerminal.plate_color` 在 Rust 侧是 `Option<i32>`，三份 schema 里
        // 只有 sqlite 一开始就写成 INTEGER；pg/mysql 的 varchar 会让
        // "读一行非 NULL 数据"就整表 500。
        PgColumnFix {
            table: "gb_jt_terminal",
            column: "plate_color",
            target: "integer",
            from: "character varying",
            using: "USING NULLIF(BTRIM(plate_color), '')::integer",
        },
    ];

    for fix in FIXES {
        let data_type: Option<String> = crate::dispatch!(pool, |p| {
            sqlx::query_scalar::<_, String>(&pool.sql(
                "SELECT data_type FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = ? AND column_name = ?",
            ))
            .bind(fix.table)
            .bind(fix.column)
            .fetch_optional(p)
        })?;

        // 表/列不存在（老版本库）：跳过，`ensure_missing_tables` 负责建表。
        if data_type.as_deref() != Some(fix.from) {
            continue;
        }

        let using = if fix.using.is_empty() {
            String::new()
        } else {
            format!(" {}", fix.using)
        };
        let alter_sql = format!(
            "ALTER TABLE {} ALTER COLUMN {} TYPE {}{}",
            fix.table, fix.column, fix.target, using
        );
        crate::dispatch_exec!(pool, |p| { sqlx::query(&alter_sql).execute(p) })?;

        // 自增序列自身也要提升，否则超过 2^31 时序列先溢出。
        if fix.target == "bigint" {
            let seq = format!("{}_{}_seq", fix.table, fix.column);
            let seq_sql = format!("ALTER SEQUENCE IF EXISTS {seq} AS bigint");
            let res = crate::dispatch_exec!(pool, |p| { sqlx::query(&seq_sql).execute(p) });
            if let Err(e) = res {
                tracing::warn!("[schema][pg] 序列 {seq} 提升为 bigint 失败（已忽略）: {e}");
            }
        }
        tracing::info!(
            "[schema][pg] {}.{} 已由 {} 提升为 {}",
            fix.table,
            fix.column,
            fix.from,
            fix.target
        );
    }
    Ok(())
}

/// MySQL 列类型纠正（幂等）：与 `ensure_pg_column_types` 对应。
///
/// MySQL 的数据类型检查比 postgres 宽松（`i32` 能读 `varchar`），但
/// `COALESCE(int_param, varchar_col)` 同样会报
/// `COALESCE types integer and character varying cannot be matched`
/// （2026-09-12 postgres 冒烟时顺带在 mysql 上复核出来的同源问题），
/// 所以旧库也要把 `plate_color` 收敛成 `int`。
async fn ensure_mysql_column_types(pool: &db::Pool) -> anyhow::Result<()> {
    // 只有 mysql 需要把 `plate_color` 收敛成 int（其余方言该列本来就是整数）。
    if !pool.dialect().is_mysql() {
        return Ok(());
    }
    const FIXES: &[(&str, &str, &str)] = &[("gb_jt_terminal", "plate_color", "int")];

    for (table, column, target) in FIXES {
        let data_type: Option<String> = crate::dispatch!(pool, |p| {
            sqlx::query_scalar::<_, String>(&pool.sql(
                "SELECT data_type FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = ? AND column_name = ?",
            ))
            .bind(table)
            .bind(column)
            .fetch_optional(p)
        })?;

        match data_type.as_deref() {
            None => continue, // 表/列不存在，交由建表阶段处理
            Some(t) if t == "int" => continue,
            Some(t) => {
                let alter_sql = format!("ALTER TABLE {table} MODIFY {column} {target}");
                crate::dispatch_exec!(pool, |p| { sqlx::query(&alter_sql).execute(p) })?;
                tracing::info!("[schema][mysql] {table}.{column} 已由 {t} 改为 {target}");
            }
        }
    }
    Ok(())
}

async fn init_db_tables(pool: &db::Pool) -> anyhow::Result<()> {
    // ---- 阶段 1：与既有表无关的幂等建表 ----
    db::position_history::ensure_table(pool).await?;
    db::audit_log::ensure_table(pool).await?;
    db::catalog_region::ensure_table(pool).await?;

    // 核心表缺失就按脚本建表。三个方言的检测方式不同（information_schema /
    // sqlite_master），运行期按实际连接的库分支。
    let dialect = pool.dialect();
    let mut initialised_from_script = false;
    match dialect {
        db::Dialect::Postgres | db::Dialect::MySql => {
            // 全新的空库，或上一次初始化中途失败的库。两个条件都查：`gb_device` 是
            // 脚本里第一张表，只看它的话，初始化在它之后失败，下次启动就会被跳过，
            // 缺的表永远补不上。
            if core_table_missing(pool, "gb_device").await?
                || core_table_missing(pool, "gb_log").await?
            {
                tracing::info!("Core tables not found, initializing from SQL script...");
                let report =
                    db::schema_init::replay_script(pool, db::schema_init::init_script(dialect))
                        .await?;
                initialised_from_script = true;
                tracing::info!(
                    executed = report.executed,
                    existed = report.existed,
                    seeds_sown = report.seeds_sown,
                    seeds_skipped = report.seeds_skipped,
                    comments_written = report.comments_written,
                    comments_failed = report.comments_failed,
                    not_replayed = report.not_replayed,
                    "Schema initialization complete"
                );
            }
        }
        db::Dialect::Sqlite => {
            // SQLite 用 sqlite_master 检测；Phase 1 仅覆盖核心 6 表最小集合
            // Phase 7.6: 检测多个核心表确保 schema 完整；任一缺失即触发 init。
            let core_tables = [
                "gb_device",
                "gb_common_region",
                "gb_online_user",
                "gb_cluster_node",
            ];
            let mut missing_any = false;
            for tbl in &core_tables {
                let exists: bool = crate::dispatch!(pool, |p| {
                    sqlx::query_scalar::<_, bool>(&pool.sql(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
                    ))
                    .bind(tbl)
                    .fetch_one(p)
                })
                .unwrap_or(false);
                if !exists {
                    missing_any = true;
                    tracing::warn!("[sqlite] missing core table: {}", tbl);
                }
            }

            if missing_any {
                tracing::info!("[sqlite] schema tables missing — running incremental init");
                let sql = include_str!("../database/init-sqlite-2.7.4.sql");
                // 逐行去除 `--` 行注释和空行，然后按 `;` 切分执行
                let cleaned: String = sql
                    .lines()
                    .filter(|line| {
                        let t = line.trim_start();
                        !t.is_empty() && !t.starts_with("--")
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                for (idx, raw_stmt) in cleaned.split(';').enumerate() {
                    let stmt = raw_stmt.trim();
                    if stmt.is_empty() {
                        continue;
                    }
                    let upper = stmt.to_uppercase();
                    if !upper.starts_with("CREATE")
                        && !upper.starts_with("INSERT")
                        && !upper.starts_with("ALTER")
                        && !upper.starts_with("DROP")
                    {
                        continue;
                    }
                    // Only CREATE statements use IF NOT EXISTS so they're safe to
                    // re-run; INSERT statements inside init-sqlite would only apply
                    // to a fresh schema. We accept re-execution since core seeds
                    // are idempotent (use INSERT OR IGNORE equivalent via WHERE NOT EXISTS).
                    match crate::dispatch_exec!(pool, |p| { sqlx::query(stmt).execute(p) }) {
                        Ok(_) => tracing::debug!("[sqlite] stmt #{} OK", idx),
                        Err(e) => tracing::warn!(
                            "[sqlite] stmt #{} SKIP: {} | error: {}",
                            idx,
                            stmt.chars().take(120).collect::<String>(),
                            e
                        ),
                    }
                }
                tracing::info!("[sqlite] schema initialization complete");
            }
        }
    }

    // 核心表存在也可能是半初始化的旧库。先补全表，再执行依赖这些表的迁移。
    ensure_schema_objects(pool, db::schema_init::StatementKind::CreateTable).await;
    if dialect.is_sqlite() {
        ensure_sqlite_upgrade_tables(pool).await?;
    }

    // ---- 阶段 3：依赖表已存在的列级迁移 ----
    db::alarm::ensure_columns(pool).await?;
    db::common_channel::ensure_columns(pool).await?;
    db::device::ensure_catalog_point_type(pool).await?;
    // Phase 4.5: 幂等迁移 —— 流状态统一字段。
    // 这两列是 gb_stream_push / gb_stream_proxy 查询的必需列，建列失败
    // 必须如实传播，否则只会推迟成运行期的 "no such column"。
    db::stream_push::ensure_stream_status_column(pool).await?;
    db::stream_push::ensure_gb_binding_columns(pool).await?;
    db::media_server::ensure_columns(pool).await?;
    db::stream_proxy::ensure_stream_status_column(pool).await?;
    // 3D：合并重复手机号的 JT1078 终端行（幂等），随后建唯一索引。
    // 合并失败（如旧库的脏数据清不掉）不拦启动 —— 只会让唯一索引缺失、
    // terminal/add 的先查判据暂时退化为"尽力而为"。
    match db::jt1078::merge_duplicate_terminals(pool).await {
        Ok((merged, removed)) if merged > 0 || removed > 0 => {
            if let Err(e) = db::jt1078::enforce_unique_phone_number(pool).await {
                tracing::warn!("JT1078 终端唯一索引未建成（终端去重失败）: {e}");
            }
        }
        Ok(_) => {
            if let Err(e) = db::jt1078::enforce_unique_phone_number(pool).await {
                tracing::warn!("JT1078 终端唯一索引未建成: {e}");
            }
        }
        Err(e) => tracing::warn!("JT1078 终端去重迁移失败: {e}"),
    }

    // 索引可能依赖刚补齐的列，列级迁移结束后再补建。
    ensure_schema_objects(pool, db::schema_init::StatementKind::CreateIndex).await;
    db::playback_recovery::ensure_table(pool).await?;
    db::share_token::ensure_table(pool).await?;
    db::catalog_region::migrate_legacy(pool).await?;

    // ---- 阶段 6：**补齐/纠正列宽与列类型**（幂等，绝不删数据） ----
    // 必须放在建表之后：全新库上这些列建出来就已经是目标类型。
    db::platform::ensure_catalog_gb_id(pool).await?;
    ensure_pg_column_types(pool).await?;
    ensure_mysql_column_types(pool).await?;
    db::seq_sync::sync_serial_sequences(pool).await?;

    // 按脚本初始化过的库：列级迁移会补出脚本里靠 ALTER 才有的列，它们的注释
    // 这时才写得进去。
    if initialised_from_script {
        let failed =
            db::schema_init::replay_comments(pool, db::schema_init::init_script(dialect)).await;
        if failed > 0 {
            tracing::warn!("[schema] 有 {failed} 条表/列注释没写上（不影响功能）");
        }
    }

    Ok(())
}

/// PostgreSQL / MySQL 里某张表是否不存在。只用于这两种方言；查询出错如实返回。
async fn core_table_missing(pool: &db::Pool, table: &str) -> anyhow::Result<bool> {
    // 两个方言的写法只差 MySQL 要限定当前库。
    let sql = if pool.dialect().is_mysql() {
        pool.sql("SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?)")
    } else {
        pool.sql("SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_name = ?)")
    };
    let exists: bool = crate::dispatch!(pool, |p| {
        sqlx::query_scalar(&sql).bind(table).fetch_one(p)
    })?;
    Ok(!exists)
}

/// 旧版 SQLite 库升级补建：gb_platform_channel / gb_platform_group /
/// gb_platform_region / gb_jt_channel 曾缺失于 init-sqlite-2.7.4.sql，
/// 已有库因核心表检测通过而跳过全量 init，这里幂等补齐（列定义与
/// PostgreSQL/MySQL 脚本对齐，见 db::platform_channel / db::jt1078）。
async fn ensure_sqlite_upgrade_tables(pool: &db::Pool) -> anyhow::Result<()> {
    if !pool.dialect().is_sqlite() {
        return Ok(());
    }
    const STMTS: &[&str] = &[
        r#"CREATE TABLE IF NOT EXISTS gb_platform_channel (
            id                           INTEGER PRIMARY KEY AUTOINCREMENT,
            platform_id                  INTEGER,
            device_channel_id            INTEGER,
            custom_device_id             VARCHAR(50),
            custom_name                  VARCHAR(255),
            custom_manufacturer          VARCHAR(50),
            custom_model                 VARCHAR(50),
            custom_owner                 VARCHAR(50),
            custom_civil_code            VARCHAR(50),
            custom_block                 VARCHAR(50),
            custom_address               VARCHAR(50),
            custom_parental              INTEGER,
            custom_parent_id             VARCHAR(50),
            custom_safety_way            INTEGER,
            custom_register_way          INTEGER,
            custom_cert_num              VARCHAR(50),
            custom_certifiable           INTEGER,
            custom_err_code              INTEGER,
            custom_end_time              VARCHAR(50),
            custom_secrecy               INTEGER,
            custom_ip_address            VARCHAR(50),
            custom_port                  INTEGER,
            custom_password              VARCHAR(255),
            custom_status                VARCHAR(50),
            custom_longitude             REAL,
            custom_latitude              REAL,
            custom_ptz_type              INTEGER,
            custom_position_type         INTEGER,
            custom_room_type             INTEGER,
            custom_use_type              INTEGER,
            custom_supply_light_type     INTEGER,
            custom_direction_type        INTEGER,
            custom_resolution            VARCHAR(255),
            custom_business_group_id     VARCHAR(255),
            custom_download_speed        VARCHAR(255),
            custom_svc_space_support_mod INTEGER,
            custom_svc_time_support_mode INTEGER
        )"#,
        "CREATE UNIQUE INDEX IF NOT EXISTS uk_platform_gb_channel_platform_device \
         ON gb_platform_channel (platform_id, device_channel_id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uk_platform_gb_channel_custom_device \
         ON gb_platform_channel (custom_device_id)",
        r#"CREATE TABLE IF NOT EXISTS gb_platform_group (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            platform_id INTEGER,
            group_id    INTEGER
        )"#,
        "CREATE UNIQUE INDEX IF NOT EXISTS uk_gb_platform_group_platform_id_group_id \
         ON gb_platform_group (platform_id, group_id)",
        r#"CREATE TABLE IF NOT EXISTS gb_platform_region (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            platform_id INTEGER,
            region_id   INTEGER
        )"#,
        "CREATE UNIQUE INDEX IF NOT EXISTS uk_gb_platform_region_platform_id_region_id \
         ON gb_platform_region (platform_id, region_id)",
        r#"CREATE TABLE IF NOT EXISTS gb_jt_channel (
            id             INTEGER PRIMARY KEY AUTOINCREMENT,
            terminal_db_id INTEGER,
            channel_id     INTEGER,
            has_audio      INTEGER DEFAULT 0,
            name           VARCHAR(255),
            update_time    VARCHAR(50) NOT NULL,
            create_time    VARCHAR(50) NOT NULL
        )"#,
        "CREATE UNIQUE INDEX IF NOT EXISTS uk_jt_channel_terminal_channel \
         ON gb_jt_channel (terminal_db_id, channel_id)",
        // 2026-09-12：以下 5 张表此前只存在于 init-sqlite 的建表脚本里，
        // 而该脚本仅在「gb_device 不存在」时才会执行 —— 于是**已有的旧库**
        // 升级上来始终缺这些表，对应端点运行时报 "no such table"。
        r#"CREATE TABLE IF NOT EXISTS gb_jt_area_circle (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            phone_number TEXT    NOT NULL,
            label        TEXT,
            center_lat   REAL    NOT NULL,
            center_lon   REAL    NOT NULL,
            radius_m     INTEGER NOT NULL,
            create_time  TEXT    NOT NULL,
            update_time  TEXT    NOT NULL
        )"#,
        r#"CREATE TABLE IF NOT EXISTS gb_jt_area_polygon (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            phone_number TEXT NOT NULL,
            label        TEXT,
            points_json  TEXT NOT NULL,
            create_time  TEXT NOT NULL,
            update_time  TEXT NOT NULL
        )"#,
        r#"CREATE TABLE IF NOT EXISTS gb_jt_area_rectangle (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            phone_number      TEXT NOT NULL,
            label             TEXT,
            left_top_lat      REAL NOT NULL,
            left_top_lon      REAL NOT NULL,
            right_bottom_lat  REAL NOT NULL,
            right_bottom_lon  REAL NOT NULL,
            create_time       TEXT NOT NULL,
            update_time       TEXT NOT NULL
        )"#,
        r#"CREATE TABLE IF NOT EXISTS gb_jt_route (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            phone_number    TEXT NOT NULL,
            label           TEXT,
            waypoints_json  TEXT NOT NULL,
            create_time     TEXT NOT NULL,
            update_time     TEXT NOT NULL
        )"#,
        r#"CREATE TABLE IF NOT EXISTS gb_log (
            id      INTEGER PRIMARY KEY AUTOINCREMENT,
            time    VARCHAR(50)  NOT NULL,
            level   VARCHAR(16)  NOT NULL,
            logger  VARCHAR(255),
            thread  VARCHAR(64),
            message TEXT,
            source  VARCHAR(255)
        )"#,
        r#"CREATE TABLE IF NOT EXISTS gb_platform_catalog (
            id             INTEGER PRIMARY KEY AUTOINCREMENT,
            gb_id          VARCHAR(20),
            name           VARCHAR(255),
            parent         VARCHAR(255),
            civil_code     VARCHAR(50),
            business_group VARCHAR(255),
            platform_id    INTEGER,
            create_time    VARCHAR(50),
            update_time    VARCHAR(50)
        )"#,
    ];
    for stmt in STMTS {
        let res = crate::dispatch_exec!(pool, |p| { sqlx::query(stmt).execute(p) });
        if let Err(e) = res {
            // 语句均带 IF NOT EXISTS，唯一可能的失败是磁盘/权限问题，记录后继续
            tracing::warn!("[sqlite] upgrade table stmt skip: {}", e);
        }
    }
    Ok(())
}

pub async fn run(cfg: AppConfig) -> anyhow::Result<()> {
    // F3: validate JWT secret at startup
    // 默认仅 warn；如果设置了 GBSERVER__SECURITY__STRICT=1 则 fail-fast 退出
    match crate::security::validate_jwt_secret(&cfg.jwt.secret) {
        Ok(()) => tracing::info!("JWT secret OK (len={})", cfg.jwt.secret.len()),
        Err(e) => {
            let strict = crate::security::strict_mode();
            if strict {
                tracing::error!("❌ JWT secret validation failed (STRICT mode): {}", e);
                tracing::error!("Generate a fresh secret with: openssl rand -hex 32");
                return Err(anyhow::anyhow!("JWT secret rejected in STRICT mode"));
            }
            tracing::warn!("⚠️  JWT secret validation failed: {}", e);
            tracing::warn!(
                "Set GBSERVER__JWT__SECRET to a ≥32-char random hex string before production."
            );
        }
    }
    let pool = db::create_pool(&cfg).await?;

    // B 阶段加固：安全配置检查。STRICT 模式下 rpc.secret 留空 → 拒绝启动
    // （/api/rpc 是集群管理面）；非 STRICT 只告警。这步不查库，放在建表之前。
    let strict = crate::security::strict_mode();
    crate::security::validate_security_config(&cfg, strict)?;

    // ── 系统日志采集落库（2026-09-12）────────────────────────────────────
    // tracing 事件由 `logging::CaptureLayer` 采集进内存队列，这里每秒批量落库。
    // 队列有界且 `drain()` 用 try_lock，不会阻塞日志热路径。
    // 落库失败用 eprintln（而非 tracing），避免重新进入采集层造成递归。
    {
        let log_pool = pool.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                ticker.tick().await;
                let batch = crate::logging::drain();
                if batch.is_empty() {
                    continue;
                }
                if let Err(e) = db::log::insert_batch(&log_pool, &batch).await {
                    eprintln!(
                        "[gb_log] 写入系统日志失败（本轮 {} 条）: {}",
                        batch.len(),
                        e
                    );
                }
            }
        });
    }

    // ── 日志保留策略（2026-10-25，第九轮）────────────────────────────────
    //
    // 此前 `audit.retention_days`（默认 90）是一个**死配置**：定义了却没有任何
    // 代码读取 —— `gb_audit_log` / `gb_log` 两张表**无限增长**（实测 e2e 共享库：
    // 审计 19 万行 + 系统日志 6.8 万行，库文件 49MB；`db::log::delete_before`
    // 函数在、测试在，就是**没有调用点**）。
    //
    // 这里把它接上：审计日志按 `audit.retention_days`、系统日志按
    // `log.system_retention_days`、定时截图按 `server.timed_snapshot_retention_days`，
    // 每隔 `log.cleanup_interval_hours` 跑一次。
    // `tokio::time::interval` 的第一次 tick **立即触发** → 启动时清一次，
    // 把历史遗留的老数据一并收掉。
    {
        let cleanup_pool = pool.clone();
        let audit_days = cfg.audit.retention_days;
        let system_days = cfg.log.system_retention_days;
        let snapshot_days = cfg.server.effective_timed_snapshot_retention_days();
        let snapshot_dir = cfg.server.effective_snapshot_dir();
        let interval_hours = cfg.log.cleanup_interval_hours;
        if interval_hours > 0 {
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(
                    interval_hours.saturating_mul(3600),
                ));
                loop {
                    ticker.tick().await;
                    if audit_days > 0 {
                        match db::audit_log::delete_before(&cleanup_pool, audit_days).await {
                            Ok(n) if n > 0 => {
                                tracing::info!("清理过期审计日志 {n} 行（保留 {audit_days} 天）")
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!("清理过期审计日志失败: {e}"),
                        }
                    }
                    if system_days > 0 {
                        match db::log::delete_older_than(&cleanup_pool, system_days).await {
                            Ok(n) if n > 0 => {
                                tracing::info!("清理过期系统日志 {n} 行（保留 {system_days} 天）")
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!("清理过期系统日志失败: {e}"),
                        }
                    }
                    // 定时截图是文件：按目录名里的日期整目录删
                    if snapshot_days > 0 {
                        match crate::timed_snapshot::delete_older_than(
                            &snapshot_dir,
                            chrono::Local::now().date_naive(),
                            snapshot_days,
                        ) {
                            Ok(n) if n > 0 => {
                                tracing::info!("清理过期定时截图 {n} 张（保留 {snapshot_days} 天）")
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!("清理过期定时截图失败: {e}"),
                        }
                    }
                }
            });
        } else {
            tracing::warn!("日志保留清理任务已禁用（log.cleanup_interval_hours = 0）");
        }
    }

    let ws_state = Arc::new(crate::handlers::websocket::WsState::new());

    // SQLite 启动期设备数检查
    if let Some(limit) = cfg
        .database
        .sqlite_max_devices
        .filter(|_| pool.dialect().is_sqlite())
    {
        match db::device::count_devices(&pool, None, None).await {
            Ok(current) => {
                let cur = current as usize;
                if cur >= limit {
                    tracing::error!(
                        "🚨 SQLite 设备数量已达上限 ({}/{}); 新设备注册将被拒绝。请迁移到 PostgreSQL。",
                        cur, limit
                    );
                } else if cur * 5 >= limit * 4 {
                    tracing::warn!(
                        "⚠️  SQLite 设备数量已用 {}% ({}/{}); 接近上限，请规划迁移到 PostgreSQL。",
                        cur * 100 / limit,
                        cur,
                        limit
                    );
                } else {
                    tracing::info!("SQLite device count: {}/{}", cur, limit);
                }
            }
            Err(e) => tracing::warn!("启动期设备数检查失败: {}", e),
        }
    }

    // Initialize required DB tables on startup
    init_db_tables(&pool).await?;

    // B 阶段加固：这两步都要查库（gb_user / gb_user_api_key），必须排在建表
    // 之后 —— 全新 SQLite 库上此前排在建表之前，启动即崩（冒烟抓出）。
    // 存量明文 API Key 迁移为哈希存储（幂等；失败不拦启动，只告警 ——
    // 认证路径在迁移完成前仍按哈希查找，未迁移的明文行将失效）。
    if let Err(e) = db::user_api_key::migrate_hash_stored_keys(&pool).await {
        tracing::warn!("API Key 哈希迁移失败（未迁移的明文 Key 将无法认证）: {e}");
    }
    // B47：管理员口令对齐（见 security::apply_admin_password）。
    crate::security::apply_admin_password(&pool, cfg.security.admin_password.as_deref(), strict)
        .await?;
    // 解析 SIP 对外通告 IP。
    //
    // `sip.ip` 常配成 `0.0.0.0`（"绑定所有网卡"）—— 用它**监听**没问题，
    // 但把它写进 Via / From / Contact / SDP 的 `c=` 就是**对外通告 0.0.0.0**：
    // 设备与上级平台都无处回包/无处收流（实测级联应答 SDP 就是
    // `c=IN IP4 0.0.0.0`，上级拿不到可用的收流地址）。
    //
    // 因此当 `sip.ip` 是通配地址且没有显式配 `sdp_ip`/`stream_ip` 时，
    // 用"假装连外网让 OS 选路"的标准做法（RFC 6724 思路，与
    // `handlers::server::detect_outbound_ip` 一致）解析出真实出口 IP，
    // 既用于绑定也用于通告；解析失败则保持原值并告警。
    let mut cfg = cfg;
    if let Some(ref mut sip_cfg) = cfg.sip {
        let wildcard = sip_cfg.ip.is_empty() || sip_cfg.ip == "0.0.0.0" || sip_cfg.ip == "::";
        let no_explicit_advertise = sip_cfg.sdp_ip.is_none() && sip_cfg.stream_ip.is_none();
        if wildcard && no_explicit_advertise {
            match detect_sip_local_ip() {
                Some(ip) => {
                    tracing::info!(
                        "sip.ip={} 是通配地址：对外通告用 {}（Via/Contact/SDP），                         仍绑定 0.0.0.0 以服务所有网卡",
                        sip_cfg.ip,
                        ip
                    );
                    sip_cfg.bind_ip = Some(sip_cfg.ip.clone());
                    sip_cfg.ip = ip;
                }
                None => tracing::warn!(
                    "sip.ip={} 是通配地址且无法解析本机出口 IP：Via/Contact/SDP 将通告 0.0.0.0，                     请在 config/application.toml 显式设置 sip.ip / sip.sdp_ip",
                    sip_cfg.ip
                ),
            }
        }
    }

    let mut sip_server = if let Some(ref sip_config) = cfg.sip {
        if sip_config.enabled {
            let mut server = sip::SipServer::new(
                sip_config.clone(),
                pool.clone(),
                cfg.database.sqlite_max_devices,
            );
            server.set_single_node_mode(cfg.cluster.single_node_mode);
            let restored = server.restore_playback_ssrcs().await?;
            if restored > 0 {
                tracing::warn!(restored, "已保留待恢复回放的 SSRC；设备状态仍未确认");
            }
            server.set_ws_state(ws_state.clone()).await;
            // **必须显式接线**：`SipServer::tcp_enabled` 与 `sip.tcp_enabled`
            // 之间此前没有任何连接点，`set_tcp_enabled` 是死代码 ——
            // TCP 监听器从未启动，TCP 设备无法注册。
            server.set_tcp_enabled(sip_config.tcp_enabled);
            tracing::info!(
                "SIP 传输：UDP {}:{}，TCP {}:{}（tcp_enabled={}）",
                sip_config.ip,
                sip_config.port,
                sip_config.ip,
                sip_config.tcp_port,
                sip_config.tcp_enabled
            );
            Some(Arc::new(server))
        } else {
            None
        }
    } else {
        None
    };

    // Construct ZLM clients FIRST so we can wire them into the SipServer
    // before any other Arc clones of SipServer exist.
    let mut zlm_clients: HashMap<String, Arc<zlm::ZlmClient>> = HashMap::new();
    let mut zlm_client: Option<Arc<zlm::ZlmClient>> = None;

    if let Some(ref zlm_config) = cfg.zlm {
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        for server in &zlm_config.servers {
            if server.enabled {
                let client = Arc::new(zlm::ZlmClient::from_config(server));
                zlm_clients.insert(server.id.clone(), client.clone());
                tracing::info!(
                    "ZLM client initialized: {} ({}:{})",
                    server.id,
                    server.ip,
                    server.http_port
                );

                // 写库失败要可见：节点行同步不进去的话，媒体节点页 / 节点选择
                // 都会少一个节点，而启动日志里什么异常都看不到。
                if let Err(e) = db::media_server::sync_from_config_full(
                    &pool,
                    &server.id,
                    &server.ip,
                    server.http_port as i32,
                    Some(server.secret.as_str()),
                    server.rtp_port_range.as_deref(),
                    server.send_rtp_port_range.as_deref(),
                    server.rtc_extern_ip.as_deref(),
                    &now,
                )
                .await
                {
                    tracing::error!("同步媒体节点 {} 到数据库失败: {}", server.id, e);
                }

                if zlm_client.is_none() {
                    zlm_client = Some(client);
                }
            }
        }
    }

    // Start ZLM health checker and register clients
    if !zlm_clients.is_empty() {
        let mut health_checker = zlm::ZlmHealthChecker::new(30);
        health_checker.set_pool(pool.clone());
        health_checker.set_rtp_server_timeout_secs(
            cfg.zlm
                .as_ref()
                .map_or(crate::config::DEFAULT_RTP_SERVER_TIMEOUT_SECS, |zcfg| {
                    zcfg.rtp_server_timeout_secs
                }),
        );
        // 每个节点的 hook 回调地址：优先用配置里的 hook_url，否则回落到本机地址
        // （容器化部署必须配成容器可达的地址，如 http://host.docker.internal:18080/...）。
        {
            let mut urls = std::collections::HashMap::new();
            if let Some(ref zcfg) = cfg.zlm {
                for server in &zcfg.servers {
                    let url = server.hook_url.clone().unwrap_or_else(|| {
                        format!("http://127.0.0.1:{}/api/zlm/hook", cfg.server.port)
                    });
                    urls.insert(server.id.clone(), url);
                }
            }
            health_checker.set_hook_urls(urls);
        }
        for (id, client) in zlm_clients.iter() {
            health_checker.add_client(id, client.clone()).await;
        }
        tokio::spawn(async move {
            health_checker.run_health_check_loop().await;
        });
    }

    // Phase 4.4 + follow-up: 媒体节点 keepalive 超时检测 — 每 N 秒扫描一次，
    // 把超过 timeout_secs 秒无 keepalive 的节点切 offline
    // (timeout_secs / grace_count / check_interval_secs 来自 [zlm.keepalive])
    {
        let health_pool = pool.clone();
        let keepalive_cfg = cfg
            .zlm
            .as_ref()
            .map(|z| z.keepalive.clone())
            .unwrap_or_default();
        let health_config = zlm::media_node::HealthCheckConfig {
            timeout_secs: keepalive_cfg.timeout_secs,
            grace_count: keepalive_cfg.grace_count,
            check_interval_secs: keepalive_cfg.check_interval_secs,
        };
        tracing::info!(
            "MediaNode health check started: timeout={}s, grace={}, interval={}s",
            health_config.timeout_secs,
            health_config.grace_count,
            health_config.check_interval_secs
        );
        tokio::spawn(async move {
            zlm::media_node::health_check_loop(health_pool, health_config).await;
        });
    }

    // Wire cascade registrar, ZLM client, start, and spawn run() task ALL
    // here, before sip_server is cloned into AppState. We need every mutator
    // to run while Arc::strong_count(&sip_server) == 1.
    {
        let registrar = Arc::new(crate::cascade::CascadeRegistrar::new());
        let local_device_id = cfg
            .sip
            .as_ref()
            .map(|s| s.device_id.clone())
            .unwrap_or_else(|| "local_device".to_string());
        let realm = cfg
            .sip
            .as_ref()
            .map(|s| s.realm.clone())
            .unwrap_or_else(|| "GBServerRealm".to_string());

        if let Some(sip_srv) = sip_server.as_mut() {
            let sip_mut = Arc::get_mut(sip_srv)
                .expect("SipServer Arc must be unique at this point (no clones yet)");
            // set_cascade_registrar
            sip_mut.set_cascade_registrar(registrar.clone());
            // set_zlm_client (uses selected zlm_client)
            sip_mut.set_zlm_client(zlm_client.clone());
            // start() binds UDP/TCP listeners; safe to call now
            sip_mut.start().await?;
        }
        registrar.set_pool(pool.clone()).await;

        // Clone the Arc into the registrar — this bumps strong count to 2,
        // but no further mutators run on the SipServer.
        if let Some(sip_srv) = sip_server.as_ref() {
            registrar.set_sip_server(sip_srv.clone()).await;
        }

        // Spawn the SIP server run() task. Strong count is now 3 (binding +
        // registrar + spawned task). All future operations are reads.
        if let Some(srv) = sip_server.as_ref() {
            let srv_clone = srv.clone();
            tokio::spawn(async move {
                if let Err(e) = srv_clone.run().await {
                    tracing::error!("SIP Server error: {}", e);
                }
            });
        }

        // 级联拉流：`handle_invite`（静态方法）只把"上级点播本级"的请求入队，
        // 这里用 `Arc<SipServer>` 的后台任务真正拉起设备流并 startSendRtp。
        if let Some(srv) = sip_server.as_ref() {
            let pull_srv = srv.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
                loop {
                    tick.tick().await;
                    pull_srv.drain_cascade_pulls().await;
                }
            });
        }

        // Spawn the cascade periodic tasks and registration loop.
        let reg = registrar.clone();
        let local_device_id_for_reg = local_device_id.clone();
        let realm_for_reg = realm.clone();
        let pool_clone = pool.clone();
        tokio::spawn(async move {
            reg.load_platforms_from_db(&pool_clone, &local_device_id_for_reg, &realm_for_reg)
                .await;
            reg.run_registration_loop().await;
        });

        let periodic_reg = registrar.clone();
        let local_device_id_for_periodic = local_device_id.clone();
        let realm_for_periodic = realm.clone();
        tokio::spawn(async move {
            crate::cascade::register::cascade_periodic_tasks(
                periodic_reg,
                local_device_id_for_periodic,
                realm_for_periodic,
            )
            .await;
        });
    }

    let download_manager = Arc::new(crate::handlers::playback::DownloadManager::new());
    let playback_manager = Arc::new(crate::handlers::playback::PlaybackManager::new());
    let jt1078_manager: Arc<
        tokio::sync::RwLock<Option<Arc<crate::jt1078::manager::Jt1078Manager>>>,
    > = Arc::new(tokio::sync::RwLock::new(None));

    // Initialize Redis (optional)
    let redis_conn = if let Some(ref redis_cfg) = cfg.redis {
        match redis::Client::open(redis_cfg.url.as_str()) {
            Ok(client) => match redis::aio::ConnectionManager::new(client).await {
                Ok(cm) => {
                    tracing::info!("Redis 连接成功: {}", redis_cfg.url);
                    Some(cm)
                }
                Err(e) => {
                    tracing::warn!("Redis 连接失败，将以无缓存模式运行: {}", e);
                    None
                }
            },
            Err(e) => {
                tracing::warn!("Redis 客户端创建失败: {}", e);
                None
            }
        }
    } else {
        tracing::info!("未配置 Redis，以无缓存模式运行");
        None
    };

    let mut state = AppState {
        config: Arc::new(cfg.clone()),
        pool: pool.clone(),
        sip_server: sip_server.clone(),
        zlm_client,
        zlm_clients,
        playback_manager: Some(playback_manager),
        download_manager: Some(download_manager),
        ws_state,
        // Phase 7.3: cluster-aware WS hub. Receives RPC `ws_broadcast` from
        // sibling nodes and fans out to local clients.
        // (constructed below with the router reference)
        ws_hub: Arc::new(crate::ws::WsHub::new(cfg.cluster.node_id.clone(), None)),
        redis: redis_conn.clone(),
        hook_diagnostics: Arc::new(crate::zlm::hook_diagnostics::HookDiagnostics::default()),
        // Phase 4.6: construct StateStore — Redis backend if available, else in-memory.
        state_store: {
            let store = match &cfg.redis {
                Some(rc) => crate::state_store::StateStore::redis(&rc.url),
                None => crate::state_store::StateStore::in_memory(),
            };
            Arc::new(store)
        },
        // Phase 7.1: business-level repository facade over StateStore.
        state_repo: {
            let store = match &cfg.redis {
                Some(rc) => crate::state_store::StateStore::redis(&rc.url),
                None => crate::state_store::StateStore::in_memory(),
            };
            Arc::new(crate::state::StateStoreRepository::new(Arc::new(store)))
        },
        jt1078_manager: jt1078_manager.clone(),
        rpc_router: Some(Arc::new(crate::rpc::RpcRouter::new())),
        // Phase 7.2: cluster registry. In single_node_mode without Redis, returns
        // only the local node from list_active(); otherwise reads from Redis SET/ZSET.
        cluster_registry: {
            let redis_conn = redis_conn.clone();
            let cluster_cfg = crate::cluster::ClusterConfig {
                enabled: cfg.cluster.enabled,
                single_node_mode: cfg.cluster.single_node_mode,
                node_id: cfg.cluster.node_id.clone(),
                addr: cfg.cluster.addr.clone(),
                role: cfg.cluster.role.clone(),
                heartbeat_interval: cfg.cluster.heartbeat_interval(),
                heartbeat_ttl: cfg.cluster.heartbeat_ttl(),
            };
            let redis_arc = redis_conn.map(|c| Arc::new(tokio::sync::Mutex::new(c)));
            Arc::new(crate::cluster::ClusterRegistry::new(cluster_cfg, redis_arc))
        },
    };

    // Phase 7.3: 注册 ws_broadcast RPC handler — 接收其他节点 fanout 来的
    // WS 事件并分发到本节点客户端（出站方向由 WsHub::broadcast_event 经
    // outbound 传输完成；from_node == 本节点时忽略，防回环）。
    if let Some(ref router) = state.rpc_router {
        let hub_clone = state.ws_hub.clone();
        let self_node = state.cluster_registry.config().node_id.clone();
        struct WsBroadcastHandler {
            hub: Arc<crate::ws::WsHub>,
            self_node: String,
        }
        impl crate::rpc::RpcHandler for WsBroadcastHandler {
            fn name(&self) -> &str {
                "ws_broadcast"
            }
            fn handle(&self, payload: serde_json::Value) -> crate::rpc::RpcResponse {
                if payload.get("from_node").and_then(|v| v.as_str()) == Some(&self.self_node) {
                    return crate::rpc::RpcResponse {
                        ok: true,
                        result: None,
                        error: None,
                    };
                }
                let hub = self.hub.clone();
                // Spawn async dispatch — RpcHandler is sync; use tokio::spawn.
                tokio::spawn(async move {
                    hub.handle_rpc_broadcast(payload).await;
                });
                crate::rpc::RpcResponse {
                    ok: true,
                    result: None,
                    error: None,
                }
            }
        }
        router
            .register(WsBroadcastHandler {
                hub: hub_clone,
                self_node,
            })
            .await;
    }

    // Phase 7.3: 把 state.rpc_router 注入 ws_hub（让 hub 能 cluster 广播）
    // WsHub::set_router 只能通过 Arc::get_mut 调用（要求 strong_count==1）；
    // run() 是唯一构造 ws_hub 的地方，所以此处一定为 1。
    if let Some(router) = state.rpc_router.clone() {
        if let Some(hub_mut) = Arc::get_mut(&mut state.ws_hub) {
            hub_mut.set_router(Some(router));
        }
    }

    // Phase 7.3+: WsState 广播统一委托给 WsHub（事件过滤 + 集群外发）。
    // 生产方（sip/zlm/jt1078 等）保持调用 ws_state.broadcast 不变。
    state.ws_state.set_hub(state.ws_hub.clone()).await;

    // E2: [rpc].peer_endpoints 非空时启用 HttpRpc 出站传输（POST 对端 /api/rpc）
    if let Some(ref router) = state.rpc_router {
        if !cfg.rpc.peer_endpoints.is_empty() {
            let node_id = cfg
                .rpc
                .node_id
                .clone()
                .unwrap_or_else(|| state.cluster_registry.config().node_id.clone());
            let http_rpc = crate::rpc::HttpRpc::new(
                &node_id,
                crate::rpc::HttpRpcConfig {
                    peer_endpoints: cfg.rpc.peer_endpoints.clone(),
                    timeout_secs: cfg.rpc.timeout_secs.unwrap_or(5),
                    secret: cfg.rpc.secret.clone(),
                },
            );
            router.register_outbound(Arc::new(http_rpc)).await;
            if cfg
                .rpc
                .secret
                .as_deref()
                .map(|s| s.is_empty())
                .unwrap_or(true)
            {
                tracing::warn!(
                    "多节点 RPC 已启用（{} 个对端）但未配置 [rpc].secret —— 入站 /api/rpc 将不校验来源，                     建议设置共享密钥",
                    cfg.rpc.peer_endpoints.len()
                );
            }
            tracing::info!(
                "HttpRpc outbound enabled: {} peers",
                cfg.rpc.peer_endpoints.len()
            );
        }
    }

    // Phase 7.2: 启动 cluster heartbeat task（自动 evict 过期节点）
    {
        let registry = state.cluster_registry.clone();
        let _hb = registry.start_heartbeat_task();
    }

    // Phase 7.2: 启动 Redis RPC（如果 Redis 已配置）——同时作为入站 subscriber
    // 和出站 broadcast 传输
    if let (Some(ref router), Some(redis_manager)) = (&state.rpc_router, &state.redis) {
        let cfg_url = state.config.redis.as_ref().map(|r| r.url.clone());
        if let Some(url) = cfg_url {
            let client = match redis::Client::open(url.as_str()) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("RedisRpcTransport: cannot open client: {}", e);
                    return Ok(());
                }
            };
            let transport = Arc::new(crate::rpc::RedisRpcTransport::new(
                state.cluster_registry.config().node_id.clone(),
                Arc::new(tokio::sync::Mutex::new(redis_manager.clone())),
                client,
            ));
            let transport_clone = transport.clone();
            let router_clone = router.clone();
            let _sub = transport.clone().start_subscriber().await;
            tokio::spawn(async move {
                use crate::rpc::RpcTransport;
                let mut rx = transport_clone.receive();
                while let Ok(req) = rx.recv().await {
                    let _ = router_clone.route(&req).await;
                }
            });
            router
                .register_outbound(transport as Arc<dyn crate::rpc::RpcTransport>)
                .await;
            tracing::info!("RedisRpcTransport subscriber started (inbound + outbound)");
        }
    }

    // Defer the SIP server run() spawn until AFTER the cascade registrar
    // is wired up, so the run() task is the second Arc clone (and after
    // cascade init, no other mutators run on the SipServer).

    // ---- 回放跨进程恢复 ----
    // 每条回放起流前都写一行恢复日志、结束时删除。进程被终止会留下没删的行：
    // 启动即把上个进程遗留的回放收尾（关收流端口、重建对话去通知设备），之后
    // 周期性地处理没处理完的行。
    tokio::spawn(playback_recovery::run(state.clone()));
    tokio::spawn(zlm::cleanup_queue::run(state.clone()));

    // ---- 拉流代理的 `pulling` 状态对账（启动一次） ----
    // `pulling` 是**运行期状态**，但库里是持久化的：后端重启（或 ZLM 重启）后
    // 它可能仍是 1，而 ZLM 上那条流早已不存在 —— 界面显示"拉流中"、
    // `pulling=true` 的筛选也多出幽灵行。本平台不做开机自动拉起，
    // 因此这里只做**保守对账**：流还在 → 保持 pulling=1；不在 → 复位为
    // pulling=0 / stream_status=ready 并记一条日志。
    {
        let proxy_pool = state.pool.clone();
        let proxy_clients = state.zlm_clients.clone();
        let proxy_default = state.zlm_client.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let rows = match db::stream_proxy::get_all_pulling_proxies(&proxy_pool).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("拉流代理状态对账：读取 pulling=1 记录失败: {}", e);
                    return;
                }
            };
            if rows.is_empty() {
                return;
            }
            let mut reset = 0usize;
            for rec in rows {
                let app = rec.app.clone().unwrap_or_default();
                let stream = rec.stream.clone().unwrap_or_default();
                if app.is_empty() || stream.is_empty() {
                    continue;
                }
                let client = rec
                    .media_server_id
                    .as_deref()
                    .and_then(|id| proxy_clients.get(id).cloned())
                    .or_else(|| proxy_default.clone());
                let Some(client) = client else { continue };
                let alive = client
                    .is_media_exist("rtsp", "__defaultVhost__", &app, &stream)
                    .await
                    .unwrap_or(false);
                if !alive {
                    if let Err(e) = db::stream_proxy::update_play_state(
                        &proxy_pool,
                        rec.id as i64,
                        false,
                        "ready",
                    )
                    .await
                    {
                        tracing::warn!("拉流代理 {}/{} 状态复位失败: {}", app, stream, e);
                    } else {
                        reset += 1;
                    }
                }
            }
            if reset > 0 {
                tracing::info!(
                    "拉流代理状态对账：{} 条记录在 ZLM 上已不存在，pulling 已复位为 0",
                    reset
                );
            }
        });
    }

    // Start RecordPlanScheduler
    {
        let scheduler_pool = state.pool.clone();
        let scheduler_zlm = state.zlm_client.clone();
        let scheduler_clients = state.zlm_clients.clone();
        let scheduler_sip = state.sip_server.clone();
        // 定时截图的目录与间隔取自 `[server]`
        let timed_snapshots = crate::scheduler::record_plan::TimedSnapshotSettings {
            dir: cfg.server.effective_snapshot_dir(),
            interval_secs: cfg.server.effective_timed_snapshot_interval_secs(),
        };
        tokio::spawn(async move {
            let mut scheduler = crate::scheduler::record_plan::RecordPlanScheduler::new(
                scheduler_pool,
                scheduler_zlm,
            );
            scheduler.set_zlm_clients(scheduler_clients);
            scheduler.set_timed_snapshots(timed_snapshots);
            // 录像计划要能自己拉起设备流（否则没人观看时永远录不到）
            if let Some(sip) = scheduler_sip {
                scheduler.set_sip_server(sip);
            }
            scheduler.run().await;
        });
    }

    // ---- 过期 API Key 记录清理（C4）----
    //
    // 鉴权侧已经会拒绝过期 Key，但**表里的记录不会自己消失** —— 每签发一张
    // 带有效期的 Key，过期后就永久留下一行。`db::user_api_key::delete_expired_keys`
    // 一直没人调用。这里按固定周期清一次，并记录删掉的条数。
    {
        let api_key_pool = state.pool.clone();
        tokio::spawn(async move {
            // 启动后先等一会儿，避免和启动期的建表/初始化抢库。
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            loop {
                let now_ts = chrono::Utc::now().timestamp();
                match db::user_api_key::delete_expired_keys(&api_key_pool, now_ts).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("清理过期 API Key 记录 {} 条", n),
                    Err(e) => tracing::warn!("清理过期 API Key 记录失败: {}", e),
                }
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
    }

    // Start JT1078 server in background
    {
        if let Some(jcfg) = cfg.jt1078.as_ref() {
            if let Some(timeout_ms) = jcfg.timeout_ms {
                std::env::set_var("GBSERVER__JT1078__TIMEOUT_MS", timeout_ms.to_string());
            }
            if let Some(rw) = jcfg.retransmit_wait_ms {
                std::env::set_var("GBSERVER__JT1078__RETRANSMIT_WAIT_MS", rw.to_string());
            }
            if let Some(ref hook) = jcfg.retransmit_hook_url {
                std::env::set_var("GBSERVER__JT1078__RETRANSMIT_HOOK", hook.clone());
            }
        }

        let jt = crate::jt1078::Jt1078Server::with_pool(pool.clone());
        let jcfg = cfg.jt1078.clone();
        let jt_mgr_for_state = jt1078_manager.clone();
        tokio::spawn(async move {
            if let Err(e) = jt.start(jcfg).await {
                tracing::warn!("JT1078 server failed to start: {}", e);
            }
            // After start, copy manager from server to AppState so handlers can access it
            if let Some(mgr) = jt.get_manager().await {
                *jt_mgr_for_state.write().await = Some(mgr);
            }
        });
    }

    let port = cfg.server.port;
    let app = router::app(state.clone()).with_state(state);
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("GBServer 启动: http://{}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    // ConnectInfo：登录限流要按来源 IP 计数。
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub pool: db::Pool,
    pub sip_server: Option<Arc<sip::SipServer>>,
    pub zlm_client: Option<Arc<zlm::ZlmClient>>,
    pub zlm_clients: HashMap<String, Arc<zlm::ZlmClient>>,
    pub playback_manager: Option<Arc<crate::handlers::playback::PlaybackManager>>,
    pub download_manager: Option<Arc<crate::handlers::playback::DownloadManager>>,
    pub ws_state: Arc<crate::handlers::websocket::WsState>,
    /// Phase 7.3: cluster-aware WebSocket fanout hub.
    pub ws_hub: Arc<crate::ws::WsHub>,
    pub redis: Option<redis::aio::ConnectionManager>,
    pub hook_diagnostics: Arc<crate::zlm::hook_diagnostics::HookDiagnostics>,
    /// Phase 4.6: unified state store (Redis or in-memory). Drives
    /// `select_least_loaded_server_filtered` so offline nodes are skipped
    /// even when the Redis stream-count cache is empty.
    pub state_store: Arc<crate::state_store::StateStore>,
    /// Phase 7.1: business-level repository facade over StateStore.
    pub state_repo: Arc<crate::state::StateStoreRepository>,
    pub jt1078_manager:
        Arc<tokio::sync::RwLock<Option<Arc<crate::jt1078::manager::Jt1078Manager>>>>,
    pub rpc_router: Option<Arc<crate::rpc::RpcRouter>>,
    /// Phase 7.2: cluster registry (Redis-backed node discovery).
    pub cluster_registry: Arc<crate::cluster::ClusterRegistry>,
}

impl AppState {
    /// 获取 ZLM 客户端。media_server_id 为 None 或 "auto" 时自动选择负载最低的节点。
    pub async fn get_zlm_client_auto(
        &self,
        media_server_id: Option<&str>,
    ) -> Option<(String, Arc<zlm::ZlmClient>)> {
        match media_server_id {
            Some(id) if id != "auto" && !id.is_empty() => self
                .zlm_clients
                .get(id)
                .map(|c| (id.to_string(), c.clone())),
            _ => self.select_least_loaded().await,
        }
    }

    /// 按 `mediaServerId` 取 ZLM 客户端；未知 id 回落到默认节点。
    ///
    /// 修正：此前未知 id 直接 `return None`。而 hook 载荷里的
    /// `mediaServerId` 是 **ZLM 自己的 `general.mediaServerId`**，它与本平台
    /// 数据库里的节点主键/配置键并不保证一致（默认值就是 `your_server_id`
    /// 或随机串）。于是真实环境下 `get_zlm_client(Some(未知id))` 恒为
    /// `None`，所有依赖它的逻辑（无人观看判定的 reader/录像校验、
    /// flow report 的流数量、健康检查）都**静默退化成"没有媒体服务器"**，
    /// 而日志上只会看到"保持既有值"这种看不出问题的记录。
    ///
    /// 语义应为"优先精确匹配，匹配不到就用默认节点"，与
    /// `get_zlm_client_auto` 的兜底思路一致。
    pub fn get_zlm_client(&self, media_server_id: Option<&str>) -> Option<Arc<zlm::ZlmClient>> {
        if let Some(id) = media_server_id {
            if id != "auto" && !id.is_empty() {
                match self.zlm_clients.get(id) {
                    Some(client) => return Some(client.clone()),
                    None => tracing::debug!(
                        "未知 mediaServerId '{}'，回落到默认 ZLM 节点（已知节点: {:?}）",
                        id,
                        self.zlm_clients.keys().collect::<Vec<_>>()
                    ),
                }
            }
        }
        self.zlm_client.clone()
    }

    pub fn list_zlm_servers(&self) -> Vec<String> {
        self.zlm_clients.keys().cloned().collect()
    }

    /// 反查某个 ZLM 客户端对应的节点 ID（按 `ip:http_port` 匹配配置）。
    ///
    /// `ZlmClient` 自身不持有节点 ID，而 `get_zlm_client(None/"auto")` 会回落到
    /// 默认节点 —— 调用方想知道"最终落到哪个节点"只能反查，否则只能把入参
    /// 原样回显（入参是 "auto" 时回显出来的就是假的节点名）。
    pub fn zlm_server_id(&self, client: &zlm::ZlmClient) -> Option<String> {
        self.zlm_clients
            .iter()
            .find(|(_, c)| c.ip == client.ip && c.http_port == client.http_port)
            .map(|(id, _)| id.clone())
    }

    /// 选择流数量最少的 ZLM 节点（最少连接数策略）
    ///
    /// 回退链（从优到次）：
    /// 1. 优先过滤 offline 节点（基于 `gb_media_server.status`），再用 `StateStore`
    ///    的流计数（Redis zset 或 in-memory）选最少负载的；
    /// 2. state_store 无流计数 / 选择失败 → 取 online 列表的第一个；
    /// 3. DB 拿不到 online 列表 → 用 ZLM 实时 `get_active_stream_count` 选最少负载的；
    /// 4. 全部信号失败 → 兜底取 `zlm_clients.iter().next()` 兼容。
    async fn select_least_loaded(&self) -> Option<(String, Arc<zlm::ZlmClient>)> {
        if self.zlm_clients.is_empty() {
            return None;
        }
        if self.zlm_clients.len() == 1 {
            let (id, client) = self.zlm_clients.iter().next()?;
            return Some((id.clone(), client.clone()));
        }

        // Phase 4.6: 优先过滤 online 节点（last_keepalive < 30s → status=0）。
        // 若 DB 拿不到 online 列表（schema 未扩展 / DB 不可用），退化为不过滤。
        let online_ids: Vec<String> =
            match crate::db::media_server::list_online_servers(&self.pool).await {
                Ok(rows) => rows.into_iter().map(|s| s.id).collect(),
                Err(e) => {
                    tracing::warn!(
                        "list_online_servers failed, falling back to unfiltered: {}",
                        e
                    );
                    self.zlm_clients.keys().cloned().collect()
                }
            };

        // Step A: state_store 选 least-load among online
        if !online_ids.is_empty() {
            if let Some(id) = self
                .state_store
                .select_least_loaded_server_filtered(&online_ids)
            {
                if let Some(client) = self.zlm_clients.get(&id) {
                    return Some((id, client.clone()));
                }
            }

            // Step B: state_store 不可用 / 全部节点都没有流计数 → 取 online 列表第一个
            for id in &online_ids {
                if let Some(client) = self.zlm_clients.get(id) {
                    return Some((id.clone(), client.clone()));
                }
            }
        }

        // Step C: 查询 ZLM API 获取实际流数（最终 tie-breaker）
        // 设计取舍：offline 过滤在 Step A/B 完成；仅当 DB 拿不到 online 列表
        // （online_ids 为空）时才走到这里，用 ZLM 实时 `get_active_stream_count`
        // 选最少负载的节点。如果某个被检测 offline 但 ZLM 实际可达的节点在此处胜出，
        // 也不会造成数据/连接错误（业务上只是把流推到该节点），并且会被
        // `health_check_loop`（media_node.rs）10s 内重新标记为 online / offline
        // 收敛到 Step A 的路径。Safety net 在所有上游信号失败时仍会兜底返回首个节点。
        //
        // 历史：此处原有一步「读 Redis `gb:ms:streams:*` 计数」的次级 fallback。
        // 该计数由 `zlm/hook.rs` 维护，与 StateStore 完全重复（Phase 7.1 起 hook
        // 已同时写 StateStore），且 Step A 的 StateStore 查询已覆盖它；删除后
        // 唯一状态源收敛为 StateStore，本步用 ZLM 实时数据兜底。
        // 停用的节点（`enabled = false`）即使在 ZLM 侧可达也不能被选中 ——
        // 否则"暂时下线一个节点"在它仍在线时完全没有效果。
        let enabled_ids: Option<std::collections::HashSet<String>> =
            match crate::db::media_server::list_media_servers(&self.pool).await {
                Ok(rows) => Some(
                    rows.into_iter()
                        .filter(|m| m.enabled.unwrap_or(true))
                        .map(|m| m.id)
                        .collect(),
                ),
                Err(e) => {
                    tracing::warn!("list_media_servers failed, 无法过滤停用节点: {}", e);
                    None
                }
            };

        let mut min_count = usize::MAX;
        let mut best: Option<(String, Arc<zlm::ZlmClient>)> = None;
        for (id, client) in &self.zlm_clients {
            if let Some(ref ids) = enabled_ids {
                if !ids.contains(id) {
                    continue;
                }
            }
            let count = client.get_active_stream_count().await.unwrap_or(usize::MAX);
            if count < min_count {
                min_count = count;
                best = Some((id.clone(), client.clone()));
            }
        }
        if best.is_some() {
            return best;
        }

        // Safety net: if all upstream signals fail (ZLM unreachable or all offline in DB),
        // return the first configured client rather than leaving callers with None.
        // 仍优先挑未被停用的节点。
        if let Some(ref ids) = enabled_ids {
            if let Some((id, c)) = self.zlm_clients.iter().find(|(id, _)| ids.contains(*id)) {
                return Some((id.clone(), c.clone()));
            }
        }
        self.zlm_clients
            .iter()
            .next()
            .map(|(id, c)| (id.clone(), c.clone()))
    }
}

// Phase 5.6: 这些测试是 SQLite-specific（使用 SqlitePoolOptions / SQLite DDL），
// 在 --features postgres / mysql 下编译会失败。整组测试 cfg-gate。
#[cfg(test)]
mod tests {
    //! Phase 4.6 — `select_least_loaded` integration with `state_store` +
    //! `db::media_server::list_online_servers`.
    //!
    //! Three SQLite-backed tests cover:
    //! - offline node is skipped, least-loaded online is picked
    //! - the actual least-loaded (smallest stream_count) wins
    //! - when all are offline, falls through to iter().next() safety net (not None)
    // Phase 5.6: 修复 PG/MySQL 编译失败 — 该测试仅在 sqlite feature 下有意义
    use super::*;
    use crate::config::{DatabaseConfig, JwtConfig, ServerConfig};
    use chrono::Utc;
    use sqlx::sqlite::SqlitePoolOptions;

    #[tokio::test]
    #[ignore = "requires an isolated TEST_POSTGRES_URL initialized with the production schema"]
    async fn sequence_sync_waits_for_concurrent_insert() {
        let pg = sqlx::PgPool::connect(&std::env::var("TEST_POSTGRES_URL").unwrap())
            .await
            .unwrap();
        sqlx::query("SELECT setval('gb_user_id_seq', 1, false)")
            .execute(&pg)
            .await
            .unwrap();
        let mut tx = pg.begin().await.unwrap();
        sqlx::query("INSERT INTO gb_user (id, username) VALUES (2, 'concurrent-sequence-test')")
            .execute(&mut *tx)
            .await
            .unwrap();
        let pool = db::Pool::Postgres(pg.clone());
        let mut sync =
            tokio::spawn(async move { db::seq_sync::sync_serial_sequences(&pool).await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut sync)
                .await
                .is_err()
        );
        tx.commit().await.unwrap();
        sync.await.unwrap().unwrap();
        let id: i32 = sqlx::query_scalar(
            "INSERT INTO gb_user (username) VALUES ('after-sequence-test') RETURNING id",
        )
        .fetch_one(&pg)
        .await
        .unwrap();
        assert!(id > 2);
        sqlx::query("DELETE FROM gb_user WHERE username IN ('concurrent-sequence-test', 'after-sequence-test')").execute(&pg).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an isolated TEST_POSTGRES_URL initialized with the production schema"]
    async fn startup_synchronizes_postgres_seed_sequences() {
        let pg = sqlx::PgPool::connect(&std::env::var("TEST_POSTGRES_URL").unwrap())
            .await
            .unwrap();
        let pool = db::Pool::Postgres(pg.clone());
        init_db_tables(&pool).await.unwrap();
        let role_id: i32 = sqlx::query_scalar(
            "INSERT INTO gb_user_role (name, authority) VALUES ('sequence-test', '1') RETURNING id",
        )
        .fetch_one(&pg)
        .await
        .unwrap();
        let user_id: i32 = sqlx::query_scalar(
            "INSERT INTO gb_user (username) VALUES ('sequence-test') RETURNING id",
        )
        .fetch_one(&pg)
        .await
        .unwrap();
        assert!(role_id > 1 && user_id > 1);
        sqlx::query("DELETE FROM gb_user WHERE id = $1")
            .bind(user_id)
            .execute(&pg)
            .await
            .unwrap();
        sqlx::query("DELETE FROM gb_user_role WHERE id = $1")
            .bind(role_id)
            .execute(&pg)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn startup_repairs_missing_stream_proxy_before_altering_it() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let db::Pool::Sqlite(sqlite) = &pool else {
            unreachable!();
        };
        sqlx::query("DROP TABLE gb_stream_proxy")
            .execute(sqlite)
            .await
            .unwrap();

        init_db_tables(&pool).await.unwrap();
        init_db_tables(&pool).await.unwrap();

        let status: String = sqlx::query_scalar(
            "INSERT INTO gb_stream_proxy (app, stream) VALUES ('live', 'after-upgrade') RETURNING stream_status",
        )
        .fetch_one(sqlite)
        .await
        .unwrap();
        assert_eq!(status, "ready");
    }

    /// Build a minimal `gb_media_server` table on an in-memory SQLite pool.
    /// Returns the pool and a `status=1`/`status=0` inserter closure.
    async fn make_pool_with_servers(rows: &[(&str, i32)], // (id, status 0/1)
    ) -> db::Pool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_lazy("sqlite::memory:")
            .expect("lazy pool");

        // Minimal schema covering list_online_servers columns.
        crate::dispatch_exec!(&db::Pool::Sqlite(pool.clone()), |p| {
            sqlx::query(
                r#"CREATE TABLE IF NOT EXISTS gb_media_server (
                id VARCHAR(255) PRIMARY KEY,
                ip VARCHAR(50),
                hook_ip VARCHAR(50),
                sdp_ip VARCHAR(50),
                stream_ip VARCHAR(50),
                http_port INTEGER,
                http_ssl_port INTEGER,
                rtmp_port INTEGER,
                rtmp_ssl_port INTEGER,
                rtp_proxy_port INTEGER,
                rtsp_port INTEGER,
                rtsp_ssl_port INTEGER,
                flv_port INTEGER,
                flv_ssl_port INTEGER,
                mp4_port INTEGER,
                mp4_ssl_port INTEGER,
                ws_flv_port INTEGER,
                ws_flv_ssl_port INTEGER,
                jtt_proxy_port INTEGER,
                auto_config INTEGER,
                secret VARCHAR(255),
                type VARCHAR(50),
                rtp_enable INTEGER,
                rtp_port_range VARCHAR(50),
                send_rtp_port_range VARCHAR(50),
                rtc_extern_ip VARCHAR(100),
                record_assist_port INTEGER,
                default_server INTEGER,
                create_time VARCHAR(50),
                update_time VARCHAR(50),
                hook_alive_interval INTEGER,
                record_path VARCHAR(255),
                record_day INTEGER,
                transcode_suffix VARCHAR(50),
                server_id VARCHAR(255),
                ws_port INTEGER,
                wss_port INTEGER,
                record_transcode INTEGER,
                status INTEGER NOT NULL DEFAULT 0,
                last_keepalive_time VARCHAR(50),
                total_bytes BIGINT,
                active_stream_count INTEGER
            )"#,
            )
            .execute(p)
        })
        .expect("create table");

        for (id, status) in rows {
            crate::dispatch_exec!(&db::Pool::Sqlite(pool.clone()), |p| {
                // 明确是 SQLite pool（`db::Pool::Sqlite`），SQL 本就是 `?` 风格，
                // 不需要任何方言改写。
                sqlx::query("INSERT INTO gb_media_server (id, status) VALUES (?, ?)")
                    .bind(id)
                    .bind(status)
                    .execute(p)
            })
            .expect("insert");
        }
        db::Pool::Sqlite(pool)
    }

    /// Build a minimal `AppConfig` for tests. Only fields used by
    /// `select_least_loaded` are populated.
    fn make_app_config() -> AppConfig {
        AppConfig {
            server: ServerConfig {
                port: 18080,
                download_dir: None,
                snapshot_dir: None,
                record_root: None,
                timed_snapshot_interval_secs: None,
                timed_snapshot_retention_days: None,
            },
            database: DatabaseConfig {
                url: "sqlite::memory:".into(),
                sqlite_max_devices: None,
            },
            redis: None,
            jwt: JwtConfig {
                secret: "test-secret-test-secret-test-secret-1234".into(),
                expiration_minutes: 60,
                remember_expiration_minutes: 7 * 24 * 60,
            },
            static_dir: None,
            user_settings: None,
            sip: None,
            zlm: None,
            map: None,
            jt1078: None,
            cluster: crate::config::ClusterAppConfig::default(),
            audit: crate::config::AuditConfig::default(),
            log: crate::config::LogConfig::default(),
            rpc: crate::config::RpcAppConfig::default(),
            security: crate::config::SecurityConfig::default(),
        }
    }

    /// Build an AppState with only the fields `select_least_loaded` reads.
    fn make_app_state(
        pool: db::Pool,
        state_store: Arc<crate::state_store::StateStore>,
        zlm_clients: HashMap<String, Arc<zlm::ZlmClient>>,
    ) -> AppState {
        AppState {
            config: Arc::new(make_app_config()),
            pool,
            sip_server: None,
            zlm_client: None,
            zlm_clients,
            playback_manager: None,
            download_manager: None,
            ws_state: Arc::new(crate::handlers::websocket::WsState::new()),
            ws_hub: Arc::new(crate::ws::WsHub::new("node-test".to_string(), None)),
            redis: None,
            hook_diagnostics: Arc::new(crate::zlm::hook_diagnostics::HookDiagnostics::default()),
            state_store: state_store.clone(),
            state_repo: Arc::new(crate::state::StateStoreRepository::new(state_store)),
            jt1078_manager: Arc::new(tokio::sync::RwLock::new(None)),
            rpc_router: None,
            cluster_registry: Arc::new(crate::cluster::ClusterRegistry::new(
                crate::cluster::ClusterConfig::default(),
                None,
            )),
        }
    }

    #[test]
    fn test_select_least_loaded_skips_offline() {
        // 3 zlm_clients; zlm-c is offline in DB.
        // state_store sets a=10, b=3, c=1 (c is offline → must be skipped).
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let pool = rt.block_on(make_pool_with_servers(&[
            ("zlm-a", 1),
            ("zlm-b", 1),
            ("zlm-c", 0), // offline
        ]));
        let store = Arc::new(crate::state_store::StateStore::in_memory());
        // Stream counts: a=10, b=3 → state_store should pick b.
        store.set_media_server(
            "zlm-a",
            crate::state_store::MediaServerLoad {
                server_id: "zlm-a".into(),
                stream_count: 10,
                rtp_server_count: 0,
                online: true,
                last_keepalive: Utc::now(),
            },
        );
        store.set_media_server(
            "zlm-b",
            crate::state_store::MediaServerLoad {
                server_id: "zlm-b".into(),
                stream_count: 3,
                rtp_server_count: 0,
                online: true,
                last_keepalive: Utc::now(),
            },
        );
        // zlm-c has stream_count but is offline; should be skipped.
        store.set_media_server(
            "zlm-c",
            crate::state_store::MediaServerLoad {
                server_id: "zlm-c".into(),
                stream_count: 1,
                rtp_server_count: 0,
                online: false,
                last_keepalive: Utc::now() - chrono::Duration::seconds(120),
            },
        );

        let mut zlm_clients = HashMap::new();
        for id in ["zlm-a", "zlm-b", "zlm-c"] {
            zlm_clients.insert(
                id.to_string(),
                Arc::new(zlm::ZlmClient::new("127.0.0.1", 80, "")),
            );
        }
        let state = make_app_state(pool, store, zlm_clients);

        let (picked_id, _) = rt
            .block_on(state.select_least_loaded())
            .expect("should pick one");
        assert_eq!(picked_id, "zlm-b", "must skip offline zlm-c (lowest count)");
    }

    #[test]
    fn test_select_least_loaded_picks_least_loaded() {
        // 3 online servers; stream counts 5 / 3 / 10. Expect zlm-b (count=3).
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let pool = rt.block_on(make_pool_with_servers(&[
            ("zlm-a", 1),
            ("zlm-b", 1),
            ("zlm-c", 1),
        ]));
        let store = Arc::new(crate::state_store::StateStore::in_memory());
        for (id, count) in [("zlm-a", 5_i64), ("zlm-b", 3_i64), ("zlm-c", 10_i64)] {
            store.set_media_server(
                id,
                crate::state_store::MediaServerLoad {
                    server_id: id.into(),
                    stream_count: count,
                    rtp_server_count: 0,
                    online: true,
                    last_keepalive: Utc::now(),
                },
            );
        }

        let mut zlm_clients = HashMap::new();
        for id in ["zlm-a", "zlm-b", "zlm-c"] {
            zlm_clients.insert(
                id.to_string(),
                Arc::new(zlm::ZlmClient::new("127.0.0.1", 80, "")),
            );
        }
        let state = make_app_state(pool, store, zlm_clients);

        let (picked_id, _) = rt
            .block_on(state.select_least_loaded())
            .expect("should pick one");
        assert_eq!(picked_id, "zlm-b", "zlm-b has lowest stream_count=3");
    }

    #[test]
    fn test_select_least_loaded_iter_fallback_when_filter_exhausted() {
        // All servers are offline in the DB, so list_online_servers returns [].
        // Steps A-D all fail (no Redis, ZLM API unreachable).
        // The implementation falls through to the iter().next() safety net
        // rather than returning None — this preserves backward compatibility
        // with single-node deployments and multi-node setups where the DB
        // keepalive status may lag behind actual reachability.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let pool = rt.block_on(make_pool_with_servers(&[("zlm-a", 0), ("zlm-b", 0)]));
        let store = Arc::new(crate::state_store::StateStore::in_memory());

        let mut zlm_clients = HashMap::new();
        for id in ["zlm-a", "zlm-b"] {
            zlm_clients.insert(
                id.to_string(),
                Arc::new(zlm::ZlmClient::new("127.0.0.1", 80, "")),
            );
        }
        let state = make_app_state(pool, store, zlm_clients);

        let picked = rt.block_on(state.select_least_loaded());
        // iter().next() safety net always returns Some when at least one
        // client is configured, even when all are DB-offline and upstream
        // signals are unreachable.
        assert!(
            picked.is_some(),
            "fallback should still return a configured zlm_client"
        );
        let (picked_id, _) = picked.unwrap();
        assert!(
            picked_id == "zlm-a" || picked_id == "zlm-b",
            "picked id must be one of the registered clients (got {})",
            picked_id
        );
    }
}

/// 解析本机用于 SIP 对外通告的 IPv4 地址。
///
/// UDP `connect` 不实际发包，但会让内核按路由表选出出口接口，
/// 再用 `local_addr()` 读回该接口的地址。跨 Linux/macOS 行为一致，
/// 不需要解析 `ifconfig`。
fn detect_sip_local_ip() -> Option<String> {
    use std::net::UdpSocket;
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    let local = socket.local_addr().ok()?;
    if local.ip().is_unspecified() {
        return None;
    }
    Some(local.ip().to_string())
}
