//! 首次启动时初始化空库：重放 `database/init-*.sql` 里**可以安全重放**的语句。
//!
//! 这里的规则与启动期每次都跑的 `ensure_missing_tables`（见 `lib.rs`）一致，
//! 目的是让一次重放**幂等且不删数据**，所以它在三种情况下都安全：
//! 全新的空库、上次初始化中途失败的库、以及只是缺表的旧库。
//!
//! | 语句 | 处理 |
//! |---|---|
//! | `CREATE TABLE` / `CREATE [UNIQUE] INDEX` | 重放；对象已存在视为良性 |
//! | `COMMENT ON` | 尽力而为：失败只告警，不影响启动 |
//! | `INSERT INTO <表>` | 仅当目标表是**空表**时执行（种子数据） |
//! | 其余（`DROP` / `ALTER` / `SET` / `DO` …） | **不重放** |
//!
//! `DROP` 不重放是因为触发重放的库不一定真空：只要核心表不齐就会进来，
//! 重放 `drop table` 会清掉别的表里已有的数据。`ALTER` 不重放是因为列级迁移
//! 有各自的 `ensure_columns`。
//!
//! 失败如实传播：语句执行出错时整个重放返回错误，由调用方让启动失败。
//! 此前 PostgreSQL / MySQL 分支把错误吞掉，于是打印完「初始化完成」就带着
//! 半套表退出了（`OPEN_ISSUES.md` B48）。

use super::{Dialect, Pool};

/// 注释写不上时最多逐条告警的条数，再多只记总数。
const COMMENT_FAILURES_LOGGED: usize = 5;

/// 当前方言的初始化脚本（与 `ensure_missing_tables` 用的是同一份文件）。
pub fn init_script(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => include_str!("../../database/init-postgresql-2.7.4.sql"),
        Dialect::MySql => include_str!("../../database/init-mysql-2.7.4.sql"),
        Dialect::Sqlite => include_str!("../../database/init-sqlite-2.7.4.sql"),
    }
}

/// 一条初始化语句在重放时如何处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementKind {
    CreateTable,
    CreateIndex,
    Comment,
    /// 给某张表播种；目标表解析不出来时为 `None`，由 [`replay_script`] 拒绝执行。
    Insert {
        table: Option<String>,
    },
    /// 不重放。
    NotReplayed,
}

/// 把脚本切成语句：去掉 BOM、块注释与 `--` 注释，再按字符串字面量之外的 `;` 切分。
///
/// 必须先去注释再切分：脚本里有带分号的整行注释（MySQL 脚本 4 处、SQLite 脚本
/// 2 处），先切会把一条语句从注释中间劈开。字符串字面量按单引号配对，`''` 是
/// 转义；脚本里没有反斜杠转义，所以不处理。
pub fn split_statements(sql: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut chars = sql.chars().peekable();
    let mut in_quote = false;
    while let Some(c) = chars.next() {
        if in_quote {
            current.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    current.push(chars.next().unwrap_or_default());
                } else {
                    in_quote = false;
                }
            }
            continue;
        }
        match c {
            '\u{feff}' => {}
            ';' => {
                push_statement(&mut statements, &mut current);
            }
            '\'' => {
                in_quote = true;
                current.push(c);
            }
            // 行注释连同里面的 `;` 一起去掉，到行尾为止。
            '-' if chars.peek() == Some(&'-') => {
                chars.next();
                for next in chars.by_ref() {
                    if next == '\n' {
                        current.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
                current.push(' ');
            }
            _ => current.push(c),
        }
    }
    push_statement(&mut statements, &mut current);
    statements
}

fn push_statement(statements: &mut Vec<String>, current: &mut String) {
    let statement = current.trim();
    if !statement.is_empty() {
        statements.push(statement.to_string());
    }
    current.clear();
}

/// 判断一条（已经切好的）语句重放时如何处理。关键字不区分大小写。
pub fn classify(stmt: &str) -> StatementKind {
    let mut words = stmt.split_whitespace();
    let first = words.next().unwrap_or_default().to_ascii_uppercase();
    let second = words.next().unwrap_or_default().to_ascii_uppercase();
    match (first.as_str(), second.as_str()) {
        ("CREATE", "TABLE") => StatementKind::CreateTable,
        ("CREATE", "INDEX") => StatementKind::CreateIndex,
        ("CREATE", "UNIQUE")
            if words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("index")) =>
        {
            StatementKind::CreateIndex
        }
        ("COMMENT", "ON") => StatementKind::Comment,
        ("INSERT", "INTO") => StatementKind::Insert {
            table: seed_table(after_into(stmt)),
        },
        _ => StatementKind::NotReplayed,
    }
}

/// `INSERT INTO` 之后的部分（关键字不区分大小写）。调用前已确认是这个开头。
fn after_into(stmt: &str) -> &str {
    let text = stmt.trim_start();
    let rest = text.get(6..).unwrap_or_default().trim_start();
    rest.get(4..).unwrap_or_default().trim_start()
}

/// `INSERT INTO` 后面的表名：可以带库名前缀，可以用反引号或双引号包起来
/// （引号里成对出现的同名引号是转义）。名字后面必须是一个词边界（空白或左括号），
/// 所以 `"gb user"` 是一个带空格的名字，而 `"gb" user` 解析不出来。
///
/// 不做合法性判断——那是 [`replay_script`] 的事。但**必须解析准确**：它查「表是否
/// 为空」用的就是这个名字，查的对象和后面执行播种语句的对象必须是同一张表。
/// 解析不了返回 `None`，调用方拒绝执行。
fn seed_table(rest: &str) -> Option<String> {
    let (first, tail) = take_identifier(rest.trim_start())?;
    let (table, tail) = match tail.strip_prefix('.') {
        Some(rest) => take_identifier(rest.trim_start())?,
        None => (first, tail),
    };
    if table.is_empty() || !(tail.is_empty() || tail.starts_with([' ', '\t', '\n', '\r', '('])) {
        return None;
    }
    Some(table)
}

/// 取开头的一个标识符，返回它和剩余部分。
fn take_identifier(text: &str) -> Option<(String, &str)> {
    let quote = text.chars().next()?;
    if quote != '`' && quote != '"' {
        let end = text
            .find([' ', '\t', '\n', '\r', '(', '.'])
            .unwrap_or(text.len());
        return Some((text[..end].to_string(), &text[end..]));
    }
    let body = &text[quote.len_utf8()..];
    let mut chars = body.char_indices();
    while let Some((at, c)) = chars.next() {
        if c != quote {
            continue;
        }
        let escaped = matches!(chars.clone().next(), Some((next_at, next)) if next == quote && next_at == at + 1);
        if escaped {
            chars.next();
            continue;
        }
        return Some((
            body[..at].replace(&quote.to_string().repeat(2), &quote.to_string()),
            &body[at + quote.len_utf8()..],
        ));
    }
    // 引号没有闭合。
    None
}

/// 数据库报的错是否只是「对象已经存在」。
///
/// 先看错误码（PostgreSQL 的 SQLSTATE、MySQL 的数字码），SQLite 没有错误码，
/// 只能看消息。
pub fn already_exists(code: Option<&str>, message: &str) -> bool {
    const CODES: &[&str] = &["42P07", "42710", "1050", "1061"];
    if code.is_some_and(|code| CODES.contains(&code)) {
        return true;
    }
    let message = message.to_ascii_lowercase();
    message.contains("already exists") || message.contains("duplicate key name")
}

pub fn is_already_exists(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(db) => already_exists(db.code().as_deref(), db.message()),
        _ => false,
    }
}

/// 只由字母、数字、下划线组成且不以数字开头的名字。要拼进 SQL 的表名必须满足。
fn is_plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.len() <= 63
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 一次重放的统计。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReplayReport {
    /// 执行成功的 `CREATE TABLE` / `CREATE INDEX`。
    /// 带 `IF NOT EXISTS` 的语句在对象已有时也算在这里——它确实执行成功了，只是什么都没建。
    pub executed: usize,
    /// 不带 `IF NOT EXISTS`、因对象已存在而跳过的 `CREATE`。
    pub existed: usize,
    pub comments_written: usize,
    pub comments_failed: usize,
    /// 写进空表的种子语句。
    pub seeds_sown: usize,
    /// 因目标表非空而跳过的种子语句。
    pub seeds_skipped: usize,
    /// 不重放的语句数。
    pub not_replayed: usize,
}

/// 按模块开头那张表重放一份初始化脚本。
///
/// 遇到真正的错误立即返回，已经执行过的语句不回滚（MySQL 的 DDL 本来也回滚不了）。
/// 重放是幂等的，所以排除原因后重启会从缺的地方接着补齐。
pub async fn replay_script(pool: &Pool, script: &str) -> anyhow::Result<ReplayReport> {
    let mut report = ReplayReport::default();
    for (index, statement) in split_statements(script).iter().enumerate() {
        let number = index + 1;
        match classify(statement) {
            StatementKind::CreateTable | StatementKind::CreateIndex => {
                match execute(pool, statement).await {
                    Ok(()) => report.executed += 1,
                    Err(error) if is_already_exists(&error) => report.existed += 1,
                    Err(error) => {
                        return Err(anyhow::anyhow!(
                            "初始化脚本第 {number} 条语句执行失败，数据库可能只建了一部分；\
                         排除原因后重启会接着补齐。语句：{}（{error}）",
                            statement_label(statement)
                        ));
                    }
                }
            }
            StatementKind::Comment => {
                if write_comment(pool, statement, report.comments_failed).await {
                    report.comments_written += 1;
                } else {
                    report.comments_failed += 1;
                }
            }
            StatementKind::Insert { table: None } => {
                return Err(anyhow::anyhow!(
                    "初始化脚本第 {number} 条语句是播种语句，但解析不出它的目标表，已拒绝执行"
                ));
            }
            StatementKind::Insert { table: Some(table) } => {
                if !is_plain_identifier(&table) {
                    return Err(anyhow::anyhow!(
                        "初始化脚本第 {number} 条语句要往 {table:?} 播种，表名不是普通标识符，已拒绝执行"
                    ));
                }
                let rows: i64 = crate::dispatch!(pool, |p| {
                    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}")).fetch_one(p)
                })
                .map_err(|error| {
                    anyhow::anyhow!(
                        "初始化脚本第 {number} 条语句要往 {table} 播种，但无法确认该表是否为空：{error}"
                    )
                })?;
                if rows > 0 {
                    report.seeds_skipped += 1;
                    continue;
                }
                execute(pool, statement).await.map_err(|error| {
                    anyhow::anyhow!(
                        "初始化脚本第 {number} 条语句（往 {table} 播种）执行失败：{error}"
                    )
                })?;
                report.seeds_sown += 1;
            }
            StatementKind::NotReplayed => report.not_replayed += 1,
        }
    }
    Ok(report)
}

/// 只重放 `COMMENT ON` 语句，全部尽力而为。返回没写上的条数。
///
/// 给列级迁移之后调用：脚本里有些列是靠后面的 `ALTER TABLE` 才加上的，而 `ALTER`
/// 不重放，所以第一遍重放时这些列的注释写不上，要等迁移把列补出来再写一遍。
pub async fn replay_comments(pool: &Pool, script: &str) -> usize {
    let mut failed = 0;
    for statement in split_statements(script) {
        if classify(&statement) != StatementKind::Comment {
            continue;
        }
        if !write_comment(pool, &statement, failed).await {
            failed += 1;
        }
    }
    failed
}

/// 写一条注释。失败只告警（同类失败最多逐条告警几条），返回是否写上。
async fn write_comment(pool: &Pool, statement: &str, failures_before: usize) -> bool {
    match execute(pool, statement).await {
        Ok(()) => true,
        Err(error) => {
            if failures_before < COMMENT_FAILURES_LOGGED {
                tracing::warn!(
                    "[schema] 表/列注释写入失败（不影响功能，已跳过）: {} | {}",
                    statement_label(statement),
                    error
                );
            }
            false
        }
    }
}

async fn execute(pool: &Pool, statement: &str) -> Result<(), sqlx::Error> {
    crate::dispatch_exec!(pool, |p| { sqlx::query(statement).execute(p) }).map(|_| ())
}

/// 写进错误信息的语句描述：只取第一行。播种语句不走这里——里面有种子账号的口令散列。
fn statement_label(statement: &str) -> &str {
    let first_line = statement.lines().next().unwrap_or_default().trim();
    &first_line[..first_line
        .char_indices()
        .nth(100)
        .map_or(first_line.len(), |(i, _)| i)]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 缩微版的初始化脚本：小写关键字、BOM、块注释、注释里的分号、
    /// 混在其中的 DROP / ALTER / SET，以及一条种子语句。
    const MINI_SCRIPT: &str = "\u{feff}/*建表；分号在块注释里*/\n\
        -- 注释里也有分号; 这里不是语句边界\n\
        set names utf8mb4;\n\
        drop table if exists t_device;\n\
        create TABLE IF NOT EXISTS t_device (id integer primary key, name text);\n\
        /*用户表*/\n\
        create table if not exists t_user (id integer primary key, name text); -- 行尾注释; 同样不是边界\n\
        -- 初始数据\n\
        insert into t_user values (1, 'admin');\n\
        create unique index if not exists uk_device_name on t_device (name);\n\
        create index ix_user_name on t_user (name);\n\
        alter table t_device add column extra text;\n\
        comment on column t_device.name is '设备名称';\n";

    async fn memory_pool() -> Pool {
        use std::str::FromStr;
        let options = sqlx::sqlite::SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        Pool::Sqlite(pool)
    }

    async fn exec(pool: &Pool, sql: &str) {
        crate::dispatch_exec!(pool, |p| { sqlx::query(sql).execute(p) }).unwrap();
    }

    async fn scalar(pool: &Pool, sql: &str) -> i64 {
        crate::dispatch!(pool, |p| { sqlx::query_scalar::<_, i64>(sql).fetch_one(p) }).unwrap()
    }

    // ---------------------------------------------------------------- 纯函数

    #[test]
    fn statements_are_split_outside_comments_and_string_literals() {
        let sql = "\u{feff}/*块注释; 不是边界*/\n\
                   -- 整行注释; 不是边界\n\
                     create table a (x text); -- 行尾注释; 不是边界\n\
                   insert into a values ('a;b');\n\
                   /*多行\n\
                     注释*/ update a set x = 'it''s';\n";
        assert_eq!(
            split_statements(sql),
            vec![
                "create table a (x text)",
                "insert into a values ('a;b')",
                "update a set x = 'it''s'",
            ]
        );
        assert!(split_statements("-- 只有注释;\n/* 以及块注释 */\n\n").is_empty());
    }

    #[test]
    fn statement_kind_ignores_case() {
        assert_eq!(
            classify("CREATE TABLE t (x int)"),
            StatementKind::CreateTable
        );
        assert_eq!(
            classify("create table if not exists t (x int)"),
            StatementKind::CreateTable
        );
        assert_eq!(
            classify("create unique index ix on t (x)"),
            StatementKind::CreateIndex
        );
        assert_eq!(
            classify("CREATE INDEX ix ON t (x)"),
            StatementKind::CreateIndex
        );
        assert_eq!(
            classify("comment on column t.x is '说明'"),
            StatementKind::Comment
        );
        assert_eq!(
            classify("INSERT INTO `db`.`gb_user` VALUES (1)"),
            StatementKind::Insert {
                table: Some("gb_user".into())
            }
        );
        assert_eq!(
            classify("insert into \"gb_user_role\" values (1)"),
            StatementKind::Insert {
                table: Some("gb_user_role".into())
            }
        );
    }

    /// 播种的目标表必须解析准确：查「表是否为空」用的就是这个名字。
    #[test]
    fn the_seed_table_is_parsed_the_way_sql_reads_it() {
        let table = |statement: &str| match classify(statement) {
            StatementKind::Insert { table } => table,
            other => panic!("{statement:?} 不是播种语句: {other:?}"),
        };
        assert_eq!(
            table("insert into gb_user(id, name) VALUES (1, 'a')").as_deref(),
            Some("gb_user")
        );
        assert_eq!(
            table("insert into gb_user select * from t").as_deref(),
            Some("gb_user")
        );
        assert_eq!(
            table("insert into db.gb_user values (1)").as_deref(),
            Some("gb_user")
        );
        assert_eq!(
            table("insert into `db`.`gb_user` values (1)").as_deref(),
            Some("gb_user")
        );
        assert_eq!(
            table("insert into \"db\".\"gb_user\" values (1)").as_deref(),
            Some("gb_user")
        );
        // 带空格的名字是一个整体，不能只取到前半个再当成合法表名。
        assert_eq!(
            table("insert into \"gb user\" (a) values (1)").as_deref(),
            Some("gb user")
        );
        assert_eq!(
            table("insert into `gb``user` (a) values (1)").as_deref(),
            Some("gb`user")
        );
        // 解析不了的一律不给出表名。
        assert_eq!(table("insert into \"gb user (a) values (1)"), None);
        assert_eq!(table("insert into \"gb\"user (a) values (1)"), None);
        assert_eq!(table("insert into"), None);
        // 连 INSERT INTO 都算不上的，根本不是播种语句。
        assert_eq!(classify("insert into."), StatementKind::NotReplayed);
    }

    #[test]
    fn destructive_and_unrelated_statements_are_never_replayed() {
        for statement in [
            "DROP TABLE IF EXISTS t",
            "drop table t",
            "ALTER TABLE t ADD COLUMN x int",
            "SET NAMES utf8mb4",
            "DO $$ BEGIN END $$",
            "CREATE OR REPLACE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END $$ LANGUAGE plpgsql",
            "CREATE TRIGGER trg AFTER INSERT ON t FOR EACH ROW EXECUTE PROCEDURE f()",
            "",
        ] {
            assert_eq!(classify(statement), StatementKind::NotReplayed, "{statement}");
        }
    }

    /// 独立的逐行扫描：去掉行首的块注释后，以 `prefix` 开头的行数。
    fn lines_starting_with(script: &str, prefix: &str) -> usize {
        script
            .lines()
            .filter(|line| {
                let mut rest = line.trim_start_matches('\u{feff}').trim_start();
                if rest.starts_with("/*") {
                    rest = rest.split_once("*/").map(|(_, after)| after).unwrap_or("");
                }
                rest.trim_start().to_ascii_lowercase().starts_with(prefix)
            })
            .count()
    }

    #[test]
    fn every_statement_of_the_bundled_scripts_is_accounted_for() {
        for dialect in [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite] {
            let script = init_script(dialect);
            let statements = split_statements(script);
            let by_kind = |kind: fn(&StatementKind) -> bool| {
                statements.iter().filter(|s| kind(&classify(s))).count()
            };

            // 没有一条语句带着注释或 BOM 开头——那说明切分或去注释出了错。
            for statement in &statements {
                let head = statement.trim_start();
                assert!(
                    !head.starts_with("--")
                        && !head.starts_with("/*")
                        && !head.starts_with('\u{feff}'),
                    "{dialect:?}: 语句以注释开头: {}",
                    &statement[..statement.len().min(80)]
                );
                assert!(!head.is_empty(), "{dialect:?}: 空语句");
            }

            assert_eq!(
                by_kind(|k| *k == StatementKind::CreateTable),
                lines_starting_with(script, "create table"),
                "{dialect:?}: CREATE TABLE"
            );
            assert_eq!(
                by_kind(|k| *k == StatementKind::CreateIndex),
                lines_starting_with(script, "create index")
                    + lines_starting_with(script, "create unique index"),
                "{dialect:?}: CREATE INDEX"
            );
            assert_eq!(
                by_kind(|k| matches!(k, StatementKind::Insert { .. })),
                lines_starting_with(script, "insert into"),
                "{dialect:?}: INSERT"
            );
            assert_eq!(
                by_kind(|k| *k == StatementKind::Comment),
                lines_starting_with(script, "comment on"),
                "{dialect:?}: COMMENT"
            );
            // 被跳过的只有这些已知的类别，没有别的东西被悄悄丢掉。
            let skipped = ["drop table", "alter table", "set ", "do "]
                .iter()
                .map(|prefix| lines_starting_with(script, prefix))
                .sum::<usize>();
            assert_eq!(
                by_kind(|k| *k == StatementKind::NotReplayed),
                skipped,
                "{dialect:?}: 不重放的语句"
            );
        }
    }

    #[test]
    fn every_seed_names_a_plain_table() {
        for dialect in [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite] {
            for statement in split_statements(init_script(dialect)) {
                if let StatementKind::Insert { table } = classify(&statement) {
                    let table =
                        table.unwrap_or_else(|| panic!("{dialect:?}: 解析不出播种的目标表"));
                    assert!(is_plain_identifier(&table), "{dialect:?}: {table}");
                }
            }
        }
    }

    #[test]
    fn existing_objects_are_told_apart_from_real_failures() {
        for (code, message) in [
            (Some("42P07"), "relation \"gb_device\" already exists"),
            (Some("42710"), "relation \"ix_device\" already exists"),
            (None, "Table 'gb.gb_device' already exists"),
            (None, "Duplicate key name 'ix_device'"),
            (None, "table `gb_device` already exists"),
            (None, "index `ix_device` already exists"),
        ] {
            assert!(already_exists(code, message), "{message}");
        }
        for (code, message) in [
            (Some("42601"), "syntax error at or near \"(\""),
            (
                Some("42P01"),
                "relation \"gb_device_channel\" does not exist",
            ),
            (
                Some("23505"),
                "duplicate key value violates unique constraint \"gb_user_pkey\"",
            ),
            (Some("1064"), "You have an error in your SQL syntax"),
            (None, "Unknown database 'gbserver'"),
        ] {
            assert!(!already_exists(code, message), "{message}");
        }
    }

    // ------------------------------------------------------------ 重放规则（内存 SQLite）

    #[tokio::test]
    async fn a_fresh_database_gets_its_tables_indexes_and_seed_rows() {
        let pool = memory_pool().await;
        let report = replay_script(&pool, MINI_SCRIPT).await.unwrap();
        assert_eq!(
            report,
            ReplayReport {
                executed: 4,
                existed: 0,
                comments_written: 0,
                // SQLite 没有 COMMENT ON：尽力而为，不算失败。
                comments_failed: 1,
                seeds_sown: 1,
                seeds_skipped: 0,
                not_replayed: 3,
            }
        );
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('t_device', 't_user')").await,
            2
        );
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN ('uk_device_name', 'ix_user_name')").await,
            2
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM t_user WHERE id = 1 AND name = 'admin'"
            )
            .await,
            1
        );
        // 没有被重放的语句确实没有执行。
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM pragma_table_info('t_device') WHERE name = 'extra'"
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn replaying_again_keeps_data_and_does_not_duplicate_seeds() {
        let pool = memory_pool().await;
        replay_script(&pool, MINI_SCRIPT).await.unwrap();
        exec(&pool, "INSERT INTO t_device (id, name) VALUES (7, 'kept')").await;
        exec(
            &pool,
            "INSERT INTO t_user (id, name) VALUES (2, 'operator')",
        )
        .await;

        let report = replay_script(&pool, MINI_SCRIPT).await.unwrap();
        assert_eq!(
            report,
            ReplayReport {
                executed: 3,
                existed: 1,
                comments_written: 0,
                comments_failed: 1,
                seeds_sown: 0,
                seeds_skipped: 1,
                not_replayed: 3,
            }
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM t_device WHERE id = 7 AND name = 'kept'"
            )
            .await,
            1
        );
        assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM t_user").await, 2);
    }

    #[tokio::test]
    async fn a_failing_statement_fails_the_replay_and_stops_it() {
        let pool = memory_pool().await;
        let error = replay_script(
            &pool,
            "create table fine (x text);\ncreate table broken (\n;\ncreate table never (x text);\n",
        )
        .await
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("create table broken"), "{message}");
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('fine', 'never')"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn an_existing_table_is_kept_when_the_script_creates_it_unconditionally() {
        let pool = memory_pool().await;
        exec(
            &pool,
            "CREATE TABLE t_device (id integer primary key, name text)",
        )
        .await;
        exec(
            &pool,
            "INSERT INTO t_device (id, name) VALUES (1, 'existing')",
        )
        .await;

        let report = replay_script(
            &pool,
            "create table t_device (id integer primary key, other text);\n\
             create index ix_device_name on t_device (name);\n\
             insert into t_device (id) values (2);\n",
        )
        .await
        .unwrap();
        assert_eq!(
            report,
            ReplayReport {
                executed: 1,
                existed: 1,
                comments_written: 0,
                comments_failed: 0,
                seeds_sown: 0,
                seeds_skipped: 1,
                not_replayed: 0,
            }
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM t_device WHERE id = 1 AND name = 'existing'"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn replaying_only_comments_leaves_everything_else_alone() {
        let pool = memory_pool().await;
        // SQLite 没有 COMMENT ON：这一条写不上，如实返回；脚本里其余语句一概不碰。
        let failed = replay_comments(&pool, MINI_SCRIPT).await;
        assert_eq!(failed, 1);
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('t_device', 't_user')"
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn a_seed_for_a_missing_table_fails_instead_of_being_dropped() {
        let pool = memory_pool().await;
        let error = replay_script(&pool, "insert into no_such_table values (1);\n")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no_such_table"), "{error}");
    }

    #[tokio::test]
    async fn a_seed_for_a_table_that_is_not_a_plain_name_is_refused() {
        // 表名来自脚本，要拼进 SQL；不是普通标识符就拒绝，而不是交给数据库去报错。
        let pool = memory_pool().await;
        for script in [
            "insert into 1t (a) values (1);",
            "insert into \"gb user\" (a) values (1);",
            "insert into gb_user) (a) values (1);",
            // 前半个名字 `gb` 本身是合法的：绝不能拿它去查「表是否为空」再往真表里播种。
            "create table \"gb user\" (a int);\ninsert into \"gb user\" (a) values (1);",
        ] {
            let error = match replay_script(&pool, &format!("{script}\n")).await {
                Err(error) => error.to_string(),
                Ok(report) => panic!("{script:?}: 没有被拒绝，返回 {report:?}"),
            };
            assert!(error.contains("表名不是普通标识符"), "{script:?}: {error}");
        }
    }

    #[tokio::test]
    async fn a_seed_whose_table_cannot_be_parsed_is_refused() {
        let pool = memory_pool().await;
        let error = replay_script(&pool, "insert into \"gb user (a) values (1);\n")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("解析不出它的目标表"), "{error}");
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'"
            )
            .await,
            0
        );
    }

    // ------------------------------------------------------------ 真实库（PostgreSQL / MySQL）

    /// 一次性的空库：从 `TEST_POSTGRES_URL` / `TEST_MYSQL_URL` 推出维护库的地址，建一个
    /// 新库，用完删掉。需要能建库的角色。开头的清理会删掉上次没删干净的同类库。
    struct TempDatabase {
        admin: Pool,
        name: String,
        url: String,
    }

    impl TempDatabase {
        async fn create(base_url: &str, dialect: Dialect, purpose: &str) -> Self {
            let name = format!("gbserver_fresh_init_{}_{purpose}", std::process::id());
            let maintenance = if dialect.is_postgres() {
                "postgres"
            } else {
                "mysql"
            };
            let admin_url = database_url(base_url, maintenance);
            let admin = match dialect {
                Dialect::Postgres => {
                    Pool::Postgres(sqlx::PgPool::connect(&admin_url).await.unwrap())
                }
                Dialect::MySql => Pool::MySql(sqlx::MySqlPool::connect(&admin_url).await.unwrap()),
                Dialect::Sqlite => unreachable!("only used for real servers"),
            };
            let stale = if dialect.is_postgres() {
                "SELECT datname FROM pg_database WHERE datname LIKE 'gbserver\\_fresh\\_init\\_%'"
            } else {
                "SHOW DATABASES LIKE 'gbserver\\_fresh\\_init\\_%'"
            };
            let leftovers: Vec<String> =
                crate::dispatch!(admin, |p| { sqlx::query_scalar(stale).fetch_all(p) }).unwrap();
            for leftover in leftovers {
                let drop = if dialect.is_postgres() {
                    format!("DROP DATABASE IF EXISTS \"{leftover}\" WITH (FORCE)")
                } else {
                    format!("DROP DATABASE IF EXISTS `{leftover}`")
                };
                exec(&admin, &drop).await;
            }
            exec(&admin, &format!("CREATE DATABASE {name}")).await;
            let url = database_url(base_url, &name);
            Self { admin, name, url }
        }

        async fn connect(&self) -> Pool {
            match self.admin.dialect() {
                Dialect::Postgres => {
                    Pool::Postgres(sqlx::PgPool::connect(&self.url).await.unwrap())
                }
                Dialect::MySql => Pool::MySql(sqlx::MySqlPool::connect(&self.url).await.unwrap()),
                Dialect::Sqlite => unreachable!("only used for real servers"),
            }
        }

        async fn drop(&self) {
            let drop = if self.admin.dialect().is_postgres() {
                format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.name)
            } else {
                format!("DROP DATABASE IF EXISTS `{}`", self.name)
            };
            exec(&self.admin, &drop).await;
        }
    }

    /// 把连接地址里的库名换掉，其余（认证、主机、参数）原样保留。
    fn database_url(base_url: &str, database: &str) -> String {
        let authority = base_url.find("://").expect("url with scheme") + 3;
        let rest = &base_url[authority..];
        let path_start = rest.find(['/', '?']).unwrap_or(rest.len());
        let query = rest[path_start..]
            .find('?')
            .map(|i| &rest[path_start + i..])
            .unwrap_or("");
        format!(
            "{}{}/{database}{query}",
            &base_url[..authority],
            &rest[..path_start]
        )
    }

    /// `CREATE TABLE` / `CREATE [UNIQUE] INDEX` 语句里的对象名。
    fn object_name(statement: &str, keyword: &str) -> String {
        let words: Vec<&str> = statement.split_whitespace().collect();
        let at = words
            .iter()
            .position(|w| w.eq_ignore_ascii_case(keyword))
            .unwrap();
        let mut index = at + 1;
        if words[index].eq_ignore_ascii_case("if") {
            index += 3;
        }
        words[index]
            .split('(')
            .next()
            .unwrap()
            .trim_matches(|c| c == '"' || c == '`')
            .to_string()
    }

    async fn table_exists(pool: &Pool, table: &str) -> bool {
        // MySQL 的 information_schema.tables 列出整个服务器上所有库的表：不限定当前库的话，
        // 同一台服务器上别的已初始化的库会让刚建的空库看起来不空。
        let sql = if pool.dialect().is_mysql() {
            pool.sql("SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?)")
        } else {
            pool.sql("SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_name = ?)")
        };
        crate::dispatch!(pool, |p| {
            sqlx::query_scalar(&sql).bind(table).fetch_one(p)
        })
        .unwrap()
    }

    async fn index_exists(pool: &Pool, index: &str) -> bool {
        let sql = if pool.dialect().is_postgres() {
            pool.sql("SELECT EXISTS(SELECT 1 FROM pg_indexes WHERE indexname = ?)")
        } else {
            pool.sql("SELECT EXISTS(SELECT 1 FROM information_schema.statistics WHERE table_schema = DATABASE() AND index_name = ?)")
        };
        crate::dispatch!(pool, |p| {
            sqlx::query_scalar(&sql).bind(index).fetch_one(p)
        })
        .unwrap()
    }

    /// 脚本里 `COMMENT ON` 指向的对象，去重（同一列写两次注释只算一个）。
    fn comment_targets(script: &str) -> std::collections::BTreeSet<String> {
        split_statements(script)
            .into_iter()
            .filter(|statement| classify(statement) == StatementKind::Comment)
            .map(|statement| {
                statement
                    .split_whitespace()
                    .skip(2)
                    .take(2)
                    .map(|word| {
                        word.trim_matches(|c| c == '"' || c == '`')
                            .to_ascii_lowercase()
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    /// PostgreSQL 的表 / 列注释来自脚本里的 `COMMENT ON`：每个目标都要有注释。
    async fn assert_comments_written(pool: &Pool) {
        let comments = scalar(pool, "SELECT COUNT(*) FROM pg_description JOIN pg_class ON pg_class.oid = pg_description.objoid WHERE objsubid >= 0").await;
        let expected = comment_targets(init_script(Dialect::Postgres)).len();
        assert_eq!(comments, expected as i64, "脚本里有 {expected} 个注释目标");
    }

    async fn text(pool: &Pool, sql: &str) -> String {
        crate::dispatch!(pool, |p| {
            sqlx::query_scalar::<_, String>(sql).fetch_one(p)
        })
        .unwrap()
    }

    /// 脚本里的每张表、每个索引都在，管理员与其角色各只有一份，新记录的编号排在种子之后。
    async fn assert_fully_initialized(pool: &Pool, dialect: Dialect) {
        let statements = split_statements(init_script(dialect));
        let mut tables = 0;
        let mut indexes = 0;
        for statement in &statements {
            match classify(statement) {
                StatementKind::CreateTable => {
                    let table = object_name(statement, "table");
                    assert!(
                        table_exists(pool, &table).await,
                        "{dialect:?}: 缺表 {table}"
                    );
                    tables += 1;
                }
                StatementKind::CreateIndex => {
                    let index = object_name(statement, "index");
                    assert!(
                        index_exists(pool, &index).await,
                        "{dialect:?}: 缺索引 {index}"
                    );
                    indexes += 1;
                }
                _ => {}
            }
        }
        assert!(
            tables >= 30 && indexes >= 10,
            "{dialect:?}: {tables} 表 {indexes} 索引"
        );

        assert_eq!(scalar(pool, "SELECT COUNT(*) FROM gb_user").await, 1);
        assert_eq!(
            scalar(
                pool,
                "SELECT COUNT(*) FROM gb_user WHERE id = 1 AND username = 'admin' AND role_id = 1"
            )
            .await,
            1
        );
        assert_eq!(
            text(pool, "SELECT password FROM gb_user WHERE id = 1").await,
            "21232f297a57a5a743894a0e4a801fc3"
        );
        assert_eq!(scalar(pool, "SELECT COUNT(*) FROM gb_user_role WHERE id = 1 AND name = 'admin' AND authority = '0'").await, 1);

        // 种子用的是显式编号 1；之后新增的记录不能撞上它（PostgreSQL 靠启动时同步序列）。
        let next = if dialect.is_postgres() {
            // `serial` 是 INT4，sqlx-postgres 不会把它解成 i64，所以显式转成 bigint。
            scalar(pool, "INSERT INTO gb_user_role (name, authority) VALUES ('fresh-init-test', '1') RETURNING id::bigint").await
        } else {
            exec(
                pool,
                "INSERT INTO gb_user_role (name, authority) VALUES ('fresh-init-test', '1')",
            )
            .await;
            scalar(
                pool,
                "SELECT id FROM gb_user_role WHERE name = 'fresh-init-test'",
            )
            .await
        };
        assert!(next > 1, "{dialect:?}: 新角色编号 {next}");
    }

    fn real_server_url(dialect: Dialect) -> String {
        let (variable, kind) = if dialect.is_postgres() {
            ("TEST_POSTGRES_URL", "PostgreSQL 16")
        } else {
            ("TEST_MYSQL_URL", "MySQL 8")
        };
        std::env::var(variable).unwrap_or_else(|_| {
            panic!(
                "需要 {variable} 指向一个真实的 {kind}，且角色能建库（测试自己建空库、跑完即删）"
            )
        })
    }

    async fn startup_initializes_an_empty_database(dialect: Dialect) {
        let temp = TempDatabase::create(&real_server_url(dialect), dialect, "empty").await;
        let pool = temp.connect().await;
        assert!(
            !table_exists(&pool, "gb_device").await,
            "前提：这是一个空库"
        );

        // 全新的空库：启动期的建表与迁移必须能自己走完。此前在这里退出
        // （`gb_device_channel does not exist`），见 OPEN_ISSUES B48。
        crate::init_db_tables(&pool).await.unwrap();
        assert_fully_initialized(&pool, dialect).await;

        // 再启动一次：不删数据，不重复播种。
        exec(
            &pool,
            "INSERT INTO gb_device (device_id, name) VALUES ('34020000001320000001', 'kept')",
        )
        .await;
        crate::init_db_tables(&pool).await.unwrap();
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM gb_device WHERE device_id = '34020000001320000001'"
            )
            .await,
            1
        );
        assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM gb_user").await, 1);
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM gb_user_role WHERE name = 'fresh-init-test'"
            )
            .await,
            1
        );

        if dialect.is_postgres() {
            assert_comments_written(&pool).await;
        }
        temp.drop().await;
    }

    async fn startup_resumes_an_interrupted_initialization(dialect: Dialect) {
        let temp = TempDatabase::create(&real_server_url(dialect), dialect, "resume").await;
        let pool = temp.connect().await;
        // 上一次初始化在第一张表之后中断：`gb_device` 已存在（带着数据），其余都没有。
        exec(&pool, "CREATE TABLE gb_device (id integer primary key, device_id varchar(50), name varchar(255))").await;
        exec(&pool, "INSERT INTO gb_device (id, device_id, name) VALUES (1, '34020000001320000001', 'kept')").await;
        assert!(!table_exists(&pool, "gb_log").await);

        // 这次启动必须接着补齐，而不是因为 `gb_device` 在就跳过。
        crate::init_db_tables(&pool).await.unwrap();
        assert!(
            table_exists(&pool, "gb_log").await,
            "{dialect:?}: 没有接着补齐"
        );
        // 脚本里的 DROP 没有被重放：已有的数据还在。
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM gb_device WHERE id = 1 AND name = 'kept'"
            )
            .await,
            1
        );
        assert_eq!(
            scalar(
                &pool,
                "SELECT COUNT(*) FROM gb_user WHERE username = 'admin'"
            )
            .await,
            1
        );
        assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM gb_user").await, 1);

        // 脚本里的每张表、每个索引都补齐了。这里不核对注释：上面手工建的 `gb_device`
        // 只有三列，脚本里针对它其余各列的注释本来就写不上。
        for statement in &split_statements(init_script(dialect)) {
            match classify(statement) {
                StatementKind::CreateTable => {
                    let table = object_name(statement, "table");
                    assert!(
                        table_exists(&pool, &table).await,
                        "{dialect:?}: 缺表 {table}"
                    );
                }
                StatementKind::CreateIndex => {
                    let index = object_name(statement, "index");
                    assert!(
                        index_exists(&pool, &index).await,
                        "{dialect:?}: 缺索引 {index}"
                    );
                }
                _ => {}
            }
        }
        temp.drop().await;
    }

    async fn startup_repairs_legacy_tables_and_duplicate_terminals(dialect: Dialect) {
        let temp = TempDatabase::create(&real_server_url(dialect), dialect, "legacy").await;
        let pool = temp.connect().await;
        replay_script(&pool, init_script(dialect)).await.unwrap();
        exec(&pool, "DROP TABLE gb_stream_proxy").await;
        exec(&pool, "INSERT INTO gb_jt_terminal (id, phone_number, auth_code, create_time, update_time) VALUES (1, '13912345678', NULL, '2026-01-01', '2026-01-01'), (2, '13912345678', 'kept', '2026-01-01', '2026-01-01')").await;
        exec(&pool, "INSERT INTO gb_jt_channel (terminal_db_id, channel_id, name, create_time, update_time) VALUES (1, 1, 'duplicate', '2026-01-01', '2026-01-01'), (2, 1, 'kept', '2026-01-01', '2026-01-01'), (1, 2, 'moved', '2026-01-01', '2026-01-01')").await;

        for _ in 0..2 {
            crate::init_db_tables(&pool).await.unwrap();
            assert_eq!(
                scalar(
                    &pool,
                    "SELECT COUNT(*) FROM gb_stream_proxy WHERE stream_status = 'ready'"
                )
                .await,
                0
            );
            assert_eq!(
                scalar(
                    &pool,
                    "SELECT COUNT(*) FROM gb_jt_terminal WHERE phone_number = '13912345678'"
                )
                .await,
                1
            );
            assert_eq!(
                scalar(
                    &pool,
                    "SELECT COUNT(*) FROM gb_jt_terminal WHERE id = 2 AND auth_code = 'kept'"
                )
                .await,
                1
            );
            assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM gb_jt_channel WHERE terminal_db_id = 2 AND ((channel_id = 1 AND name = 'kept') OR (channel_id = 2 AND name = 'moved'))").await, 2);
            assert_eq!(
                scalar(
                    &pool,
                    "SELECT COUNT(*) FROM gb_jt_channel WHERE terminal_db_id = 1"
                )
                .await,
                0
            );
            assert!(index_exists(&pool, "uk_jt_terminal_phone_number").await);
        }
        temp.drop().await;
    }

    #[tokio::test]
    #[ignore = "需要 TEST_POSTGRES_URL，测试使用独立临时库"]
    async fn startup_repairs_legacy_postgres_tables_and_duplicate_terminals() {
        startup_repairs_legacy_tables_and_duplicate_terminals(Dialect::Postgres).await;
    }

    #[tokio::test]
    #[ignore = "需要 TEST_MYSQL_URL，测试使用独立临时库"]
    async fn startup_repairs_legacy_mysql_tables_and_duplicate_terminals() {
        startup_repairs_legacy_tables_and_duplicate_terminals(Dialect::MySql).await;
    }

    #[tokio::test]
    #[ignore = "需要 TEST_POSTGRES_URL（真实 PostgreSQL），且角色能建库；测试自己建空库、跑完即删"]
    async fn startup_initializes_an_empty_postgres_database() {
        startup_initializes_an_empty_database(Dialect::Postgres).await;
    }

    #[tokio::test]
    #[ignore = "需要 TEST_POSTGRES_URL（真实 PostgreSQL），且角色能建库；测试自己建空库、跑完即删"]
    async fn startup_resumes_an_interrupted_postgres_initialization() {
        startup_resumes_an_interrupted_initialization(Dialect::Postgres).await;
    }

    #[tokio::test]
    #[ignore = "需要 TEST_MYSQL_URL（真实 MySQL 8），且角色能建库；测试自己建空库、跑完即删"]
    async fn startup_initializes_an_empty_mysql_database() {
        startup_initializes_an_empty_database(Dialect::MySql).await;
    }

    #[tokio::test]
    #[ignore = "需要 TEST_MYSQL_URL（真实 MySQL 8），且角色能建库；测试自己建空库、跑完即删"]
    async fn startup_resumes_an_interrupted_mysql_initialization() {
        startup_resumes_an_interrupted_initialization(Dialect::MySql).await;
    }
}
