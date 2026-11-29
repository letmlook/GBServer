//! F3: Security helpers — JWT secret validation and sensitive log redaction.
//!
//! `validate_jwt_secret` is called at startup to refuse insecure secrets
//! (empty / too short / well-known defaults). `redact_sensitive` masks
//! password/secret/token fields in any string before logging.

/// Minimum length for a JWT secret (RFC 7518 / OWASP recommends ≥ 256 bits = 32 bytes).
pub const MIN_JWT_SECRET_LEN: usize = 32;

/// `config/application.toml` 中随仓库一起提交的示例密钥。
///
/// 2026-09-11：它长度合规（64 位 hex）且原本不在弱密钥表里，因此**能通过校验** ——
/// 但它已进入公开 Git 历史，任何拿到仓库的人都能用它伪造 JWT。必须视为弱密钥；
/// 生产环境须用 `GBSERVER__JWT__SECRET` 覆盖。
pub const COMMITTED_DEMO_JWT_SECRET: &str =
    "a7f3c9e2b1d84f6a0e8c5b2d9f1a4e7c0b3d6f9a2e5c8b1d4f7a0e3c6b9d2f5";

/// Built-in weak / demo secrets that must never be used in production.
///
/// 每项配一句**说明**（不含密钥值）—— 报错时只说说明，**绝不回显密钥**。
///
/// 为什么这么较真：校验失败的提示会原样进 `gb_log`，而系统日志的导出端点
/// （`/api/log/list`、`/api/log/file/*`）此前对**普通用户**开放 —— 提示里
/// 回显签名密钥，就等于把**管理员身份**白送（拿它伪造一个 HS256 token 即可）。
/// 所以这里连「密钥的前缀」都不能出现。
const WEAK_SECRETS: &[(&str, &str)] = &[
    (
        COMMITTED_DEMO_JWT_SECRET,
        "the demo secret committed in config/application.toml",
    ),
    ("change-me", "a 'change-me' style placeholder"),
    (
        "change-me-in-production",
        "a 'change-me-in-production' style placeholder",
    ),
    ("secret", "a generic placeholder"),
    ("admin", "a default administrator password"),
    ("admin123", "a default administrator password"),
    ("password", "a generic placeholder"),
    ("1234567890", "a short numeric placeholder"),
    ("0123456789abcdef", "a short hex placeholder"),
];

/// 种子 admin 行的口令值（前端登录口径的 `md5("admin")`）。B47：部署必须
/// 通过 `GBSERVER__SECURITY__ADMIN_PASSWORD` 换掉它；STRICT 模式下不换就拒绝启动。
pub const DEFAULT_ADMIN_PASSWORD_MD5: &str = "21232f297a57a5a743894a0e4a801fc3";

/// 存储的口令哈希是否还是默认的 admin 口令（兼容旧 MD5 行与已升级的 Argon2id 行：
/// 登录成功会把种子行机会式升级，但口令本身没换 —— 一样算默认口令）。
pub fn admin_password_is_default(stored: &str) -> bool {
    if stored.eq_ignore_ascii_case(DEFAULT_ADMIN_PASSWORD_MD5) {
        return true;
    }
    // 登录成功会把种子行机会式升级成 Argon2id；口令没换就不算换。
    stored.starts_with("$argon2")
        && crate::auth::verify_password(DEFAULT_ADMIN_PASSWORD_MD5, stored)
}

/// `GBSERVER__SECURITY__STRICT` 是否开启（与 JWT 弱密钥检查同一开关）。
pub fn strict_mode() -> bool {
    std::env::var("GBSERVER__SECURITY__STRICT")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// 启动时对齐管理员口令（B47）：
///
/// * 配置了口令（`GBSERVER__SECURITY__ADMIN_PASSWORD`）→ 把种子 admin 行换成它
///   （哈希口径与登录一致：Argon2id(md5(口令))）；已是同一个口令时不重写；
/// * 没配置而库里还是默认口令 → STRICT 模式拒绝启动，否则告警。
///
/// 错误与日志都不回显口令本身。
pub async fn apply_admin_password(
    pool: &crate::db::Pool,
    configured: Option<&str>,
    strict: bool,
) -> anyhow::Result<()> {
    let Some(user) = crate::db::find_by_username(pool, "admin").await? else {
        // 没有管理员账号就没有可登录的面，谈不上默认口令；如实记录即可。
        tracing::warn!("gb_user 里没有 admin 行，跳过管理员口令检查");
        return Ok(());
    };
    let stored = user.password.clone().unwrap_or_default();

    match configured {
        Some(password) => {
            let secret = crate::auth::password_secret(password);
            // 已是同一口令（重写的哈希带随机盐，重启时没必要动它）。
            if !admin_password_is_default(&stored) && crate::auth::verify_password(&secret, &stored)
            {
                tracing::info!("管理员口令与 GBSERVER__SECURITY__ADMIN_PASSWORD 一致，无需更新");
                return Ok(());
            }
            let hash = crate::auth::hash_password(&secret)
                .map_err(|e| anyhow::anyhow!("生成管理员口令哈希失败: {e}"))?;
            crate::db::change_password(pool, user.id, &hash).await?;
            tracing::info!("已按 GBSERVER__SECURITY__ADMIN_PASSWORD 更新 admin 的口令");
            Ok(())
        }
        None => {
            if admin_password_is_default(&stored) {
                if strict {
                    return Err(anyhow::anyhow!(
                        "管理员仍是默认口令，STRICT 模式拒绝启动 —— 用环境变量 \
                         GBSERVER__SECURITY__ADMIN_PASSWORD 设置初始口令后重试"
                    ));
                }
                tracing::warn!(
                    "管理员仍是默认口令（admin/admin）。生产部署请设置 \
                     GBSERVER__SECURITY__ADMIN_PASSWORD，或登录后立即修改"
                );
            }
            Ok(())
        }
    }
}

/// 启动期安全配置检查（B 阶段加固）：STRICT 模式下除 JWT 密钥外，
/// 跨节点 RPC 的共享密钥也不允许留空 —— `/api/rpc` 是一个能操纵集群状态的面。
/// 非 STRICT 模式只由调用方告警。错误信息不回显密钥值。
pub fn validate_security_config(
    cfg: &crate::config::AppConfig,
    strict: bool,
) -> anyhow::Result<()> {
    let secret = cfg.rpc.secret.as_deref().unwrap_or("").trim();
    if !secret.is_empty() {
        return Ok(());
    }
    if strict {
        return Err(anyhow::anyhow!(
            "跨节点 RPC 密钥未配置（rpc.secret 为空），STRICT 模式拒绝启动 —— \
             /api/rpc 是能操纵集群状态的管理面，请设置环境变量 GBSERVER__RPC__SECRET"
        ));
    }
    tracing::warn!(
        "rpc.secret 未配置：/api/rpc 不做鉴权（仅适用于单节点/受信内网）。\"
        生产部署请设置 GBSERVER__RPC__SECRET"
    );
    Ok(())
}

/// Returns Ok(()) if `secret` is acceptable for a production JWT signing key.
/// Returns Err with a human-readable reason otherwise.
pub fn validate_jwt_secret(secret: &str) -> Result<(), String> {
    if secret.is_empty() {
        return Err("JWT secret is empty — set GBSERVER__JWT__SECRET".into());
    }
    if secret.len() < MIN_JWT_SECRET_LEN {
        return Err(format!(
            "JWT secret too short ({} < {} chars); use a random ≥32-char string",
            secret.len(),
            MIN_JWT_SECRET_LEN
        ));
    }
    let lower = secret.to_ascii_lowercase();
    for (weak, label) in WEAK_SECRETS {
        if lower == *weak || lower.starts_with(weak) {
            // **不回显密钥值**（连前缀也不回）—— 见 `WEAK_SECRETS` 的说明。
            return Err(format!(
                "JWT secret matches a known weak/default value ({label}); \
                 generate a fresh secret with `openssl rand -hex 32`"
            ));
        }
    }
    Ok(())
}

/// Mask any `<key>=<value>` / `"<key>":"<value>"` / `<key>: <value>` occurrence
/// of a sensitive key in `text`. Sensitive keys are case-insensitive.
const SENSITIVE_KEYS: &[&str] = &[
    // URL / body 字段
    "password",
    "passwd",
    "secret",
    "token",
    "jwt",
    "apikey",
    "api_key",
    "authorization",
    "access_token",
    "refresh_token",
    "private",
    // HTTP header 名（to_ascii_lowercase 已做大小写无关匹配，所以这里写小写即可）
    "x-api-key",
    "x-api-token",
    "x-auth-token",
    "x-access-token",
];

/// Returns `text` with sensitive values replaced by `***`.
pub fn redact_sensitive(text: &str) -> String {
    let mut out = text.to_string();
    for key in SENSITIVE_KEYS {
        // 值终止符：, } ) ] 空白 / \n（结构/字段分隔），
        // 以及 & 和 ;（URL query string 中常见的参数分隔符）。
        // 不加 & 会导致 `password=hunter2&user=alice` 的值一路扫到末尾
        // 把 `&user=alice` 也吞掉。
        let is_term = |b: u8| matches!(b, b',' | b'}' | b')' | b']' | b' ' | b'\n' | b'&' | b';');

        // =value
        let eq_pat = format!("{}=", key);
        if let Some(idx) = out.to_ascii_lowercase().find(&eq_pat) {
            let start = idx + eq_pat.len();
            let bytes = out.as_bytes();
            let mut end = start;
            while end < bytes.len() && !is_term(bytes[end]) {
                end += 1;
            }
            // 防 start==end 时 replace_range 退化为插入（String::replace_range
            // 对空区间会插入 replace_with），避免 "password=" → "password=***"
            if start < end {
                out.replace_range(start..end, "***");
            }
        }
        // "key":"value" or "key": "value"
        let colon_pat = format!("\"{}\":", key);
        if let Some(idx) = out.to_ascii_lowercase().find(&colon_pat) {
            let after_colon = idx + colon_pat.len();
            let bytes = out.as_bytes();
            let mut start = after_colon;
            while start < bytes.len() && bytes[start] == b' ' {
                start += 1;
            }
            if start < bytes.len() && bytes[start] == b'"' {
                let mut end = start + 1;
                while end < bytes.len() && bytes[end] != b'"' {
                    if bytes[end] == b'\\' {
                        end += 2;
                        continue;
                    }
                    end += 1;
                }
                if end < bytes.len() && start + 1 < end {
                    out.replace_range(start + 1..end, "***");
                }
            }
        }
        // key: value (yaml / HTTP header style)
        let colon_space_pat = format!("{}: ", key);
        if let Some(idx) = out.to_ascii_lowercase().find(&colon_space_pat) {
            let start = idx + colon_space_pat.len();
            let bytes = out.as_bytes();
            let mut end = start;
            while end < bytes.len() && !is_term(bytes[end]) {
                end += 1;
            }
            if start < end {
                out.replace_range(start..end, "***");
            }
        }
    }
    out
}

/// F3: 便捷宏 — 把任意 Display 值先 redact 再写入日志。
/// 用法：`info_redacted!("received {}", payload);` 等价 `info!("received {}", redact_sensitive(&payload.to_string()));`
#[macro_export]
macro_rules! info_redacted {
    ($($arg:tt)+) => {{
        let formatted = format!($($arg)+);
        tracing::info!("{}", $crate::security::redact_sensitive(&formatted));
    }};
}

#[macro_export]
macro_rules! warn_redacted {
    ($($arg:tt)+) => {{
        let formatted = format!($($arg)+);
        tracing::warn!("{}", $crate::security::redact_sensitive(&formatted));
    }};
}

#[macro_export]
macro_rules! debug_redacted {
    ($($arg:tt)+) => {{
        let formatted = format!($($arg)+);
        tracing::debug!("{}", $crate::security::redact_sensitive(&formatted));
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_jwt_secret_rejects_empty() {
        assert!(validate_jwt_secret("").is_err());
    }

    #[test]
    fn test_validate_jwt_secret_rejects_too_short() {
        assert!(validate_jwt_secret("short").is_err());
    }

    /// 回归保护：随仓库提交的示例密钥必须被判为弱密钥。
    ///
    /// 它 64 位、长度合规，若不显式列入弱密钥表就会**静默通过**校验 ——
    /// 而它已在公开 Git 历史中，等于人尽皆知的签名密钥。
    #[test]
    fn test_validate_jwt_secret_rejects_committed_demo_secret() {
        // 关键点：它**长度合规**（≥32），仅靠长度校验抓不到（实际是 63 位 hex，
        // 说明是手打而非真随机 32 字节）
        assert!(
            COMMITTED_DEMO_JWT_SECRET.len() >= MIN_JWT_SECRET_LEN,
            "示例密钥长度合规，正是它会被静默放行的原因"
        );
        let err = validate_jwt_secret(COMMITTED_DEMO_JWT_SECRET)
            .expect_err("随仓库提交的示例密钥必须被拒绝");
        assert!(
            err.contains("weak") || err.contains("default"),
            "错误信息: {}",
            err
        );
    }

    /// 配置文件里的实际取值也必须被拦下（防止示例密钥被改回）
    #[test]
    fn test_config_file_jwt_secret_is_rejected() {
        let cfg = crate::config::load_config().expect("load application.toml");
        assert!(
            validate_jwt_secret(&cfg.jwt.secret).is_err(),
            "仓库默认配置中的 JWT 密钥应被判为弱密钥，请改用 GBSERVER__JWT__SECRET 覆盖"
        );
    }

    #[test]
    fn test_validate_jwt_secret_rejects_known_weak() {
        assert!(validate_jwt_secret("password1234567890123456789012345").is_err());
        assert!(validate_jwt_secret("change-me-in-production-32-chars-lo").is_err());
    }

    #[test]
    fn test_validate_jwt_secret_accepts_strong_random() {
        // 必须是**不在**仓库中的随机值。
        // 注意：本测试原先用的正是 config/application.toml 里那个已提交的密钥，
        // 于是把「已公开的密钥」当成了正面样例 —— 现已改掉。
        let secret = "9f1c4b7e2a5d8c0f3b6e9a2d5c8f1b4e7a0d3c6f9b2e5a8d1c4f7b0e3a6d9c2f";
        assert!(validate_jwt_secret(secret).is_ok());
    }

    #[test]
    fn test_redact_sensitive_equals_form() {
        let s = "password=admin123&user=foo";
        let r = redact_sensitive(s);
        assert!(r.contains("password=***"));
        assert!(!r.contains("admin123"));
    }

    #[test]
    fn test_redact_sensitive_json_form() {
        let s = "{\"password\":\"hunter2\",\"name\":\"x\"}";
        let r = redact_sensitive(s);
        assert!(r.contains("\"password\":\"***\""));
        assert!(!r.contains("hunter2"));
    }

    #[test]
    fn test_redact_sensitive_case_insensitive() {
        let s = "PASSWORD=foo JWT=hunter2";
        let r = redact_sensitive(s);
        assert!(r.contains("PASSWORD=***"));
        assert!(r.contains("JWT=***") || r.contains("jwt=***"));
        assert!(!r.contains("hunter2"));
    }

    #[test]
    fn test_redact_sensitive_yaml_form() {
        let s = "password: hunter2\nuser: foo";
        let r = redact_sensitive(s);
        assert!(r.contains("password: ***"));
        assert!(!r.contains("hunter2"));
    }

    #[test]
    fn test_redact_sensitive_preserves_non_sensitive() {
        let s = "user=alice&role=admin";
        let r = redact_sensitive(s);
        assert_eq!(r, "user=alice&role=admin");
    }

    #[test]
    fn test_min_jwt_secret_len_is_32() {
        assert_eq!(MIN_JWT_SECRET_LEN, 32);
    }

    // ── B47：管理员口令 ────────────────────────────────────────────────────

    /// 默认口令的两种存储形态都要认出来：种子行是旧 MD5，登录过一次后会
    /// 被机会式升级成 Argon2id —— 口令没换就不算换。
    #[test]
    fn the_default_admin_password_is_recognised_in_both_storage_forms() {
        assert!(admin_password_is_default(DEFAULT_ADMIN_PASSWORD_MD5));
        assert!(admin_password_is_default(
            DEFAULT_ADMIN_PASSWORD_MD5.to_uppercase().as_str()
        ));
        let upgraded = crate::auth::hash_password(DEFAULT_ADMIN_PASSWORD_MD5).unwrap();
        assert!(crate::auth::is_argon2_hash(&upgraded));
        assert!(admin_password_is_default(&upgraded));
        // 真正换过的口令不算默认。
        let changed =
            crate::auth::hash_password(&crate::auth::password_secret("s3cret-days")).unwrap();
        assert!(!admin_password_is_default(&changed));
        assert!(!admin_password_is_default(""));
        assert!(!admin_password_is_default("not-a-hash"));
    }

    /// 配置了 `GBSERVER__SECURITY__ADMIN_PASSWORD`：种子的 admin 行被换成该口令，
    /// 且与登录完全同一口径 —— 前端送 `md5(口令)` 要能过，脚本送明文也要能过。
    #[tokio::test]
    async fn a_configured_admin_password_replaces_the_seed_password() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        apply_admin_password(&pool, Some("s3cret-days"), false)
            .await
            .expect("apply admin password");
        let user = crate::db::find_by_username(&pool, "admin")
            .await
            .unwrap()
            .expect("seed admin row");
        let stored = user.password.expect("password set");
        assert!(
            crate::auth::is_argon2_hash(&stored),
            "seed MD5 row was left in place: {stored}"
        );
        assert!(!admin_password_is_default(&stored));
        assert!(crate::auth::verify_password_flexible(
            crate::auth::password_secret("s3cret-days").as_str(),
            &stored
        ));
        assert!(crate::auth::verify_password_flexible(
            "s3cret-days",
            &stored
        ));
        assert!(!crate::auth::verify_password_flexible("admin", &stored));
    }

    /// 重启时口令已是配置的那个：不再重写（哈希带随机盐，重写会让审计里
    /// 每次重启都多一条无意义的改密）。
    #[tokio::test]
    async fn applying_the_configured_password_again_changes_nothing() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        apply_admin_password(&pool, Some("s3cret-days"), false)
            .await
            .unwrap();
        let before = crate::db::find_by_username(&pool, "admin")
            .await
            .unwrap()
            .unwrap()
            .password;
        apply_admin_password(&pool, Some("s3cret-days"), false)
            .await
            .unwrap();
        let after = crate::db::find_by_username(&pool, "admin")
            .await
            .unwrap()
            .unwrap()
            .password;
        assert_eq!(before, after, "the hash was rewritten on a no-op restart");
    }

    /// STRICT 模式 + 默认口令 + 没配置：拒绝启动，并指明要设哪个变量。
    #[tokio::test]
    async fn strict_mode_refuses_the_default_admin_password() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        let error = apply_admin_password(&pool, None, true)
            .await
            .expect_err("STRICT mode must refuse the default admin password");
        assert!(
            error
                .to_string()
                .contains("GBSERVER__SECURITY__ADMIN_PASSWORD"),
            "{error}"
        );
    }

    /// STRICT 模式 + 口令已换过：正常通过。
    #[tokio::test]
    async fn strict_mode_accepts_a_changed_admin_password() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        apply_admin_password(&pool, Some("s3cret-days"), true)
            .await
            .expect("apply before the strict check");
        apply_admin_password(&pool, None, true)
            .await
            .expect("STRICT mode passes once the password was changed");
    }

    /// 非 STRICT 模式 + 默认口令 + 没配置：只告警，不拦启动（本地 `cargo run` 的路径）。
    #[tokio::test]
    async fn without_strict_mode_the_default_password_is_only_a_warning() {
        let pool = crate::test_support::sqlite_pool_with_schema().await;
        apply_admin_password(&pool, None, false)
            .await
            .expect("non-STRICT mode must not fail");
    }

    // ── rpc secret：STRICT 模式拒绝留空 ────────────────────────────────────

    fn config_with_rpc(secret: &str, peers: &[&str]) -> crate::config::AppConfig {
        let mut cfg = crate::test_support::app_config();
        cfg.rpc.secret = Some(secret.to_string());
        cfg.rpc.peer_endpoints = peers.iter().map(|s| s.to_string()).collect();
        cfg
    }

    #[tokio::test]
    async fn strict_mode_refuses_an_empty_rpc_secret() {
        let cfg = config_with_rpc("", &["http://node2:18080"]);
        let error = validate_security_config(&cfg, true)
            .expect_err("STRICT mode must refuse an empty rpc secret");
        assert!(error.to_string().contains("rpc.secret"), "{error}");
    }

    #[tokio::test]
    async fn strict_mode_accepts_a_configured_rpc_secret() {
        let cfg = config_with_rpc("cluster-secret", &["http://node2:18080"]);
        validate_security_config(&cfg, true).expect("configured rpc secret must pass");
    }

    /// 没有配置任何对端的单节点部署：rpc 面仍暴露，但 STRICT 下留空同样拒绝 ——
    /// 生产路径（compose）默认 STRICT，所以 compose 也把密钥设为必填。
    #[tokio::test]
    async fn strict_mode_refuses_an_empty_rpc_secret_even_without_peers() {
        let cfg = config_with_rpc("", &[]);
        let error = validate_security_config(&cfg, true)
            .expect_err("STRICT mode must refuse an empty rpc secret without peers");
        assert!(error.to_string().contains("rpc.secret"), "{error}");
    }

    #[tokio::test]
    async fn without_strict_mode_an_empty_rpc_secret_is_only_a_warning() {
        let cfg = config_with_rpc("", &[]);
        validate_security_config(&cfg, false).expect("non-STRICT must not fail");
    }

    /// F3: redact_sensitive 对 query-string 形式也生效
    #[test]
    fn test_redact_sensitive_query_string() {
        let s = "/api/login?password=hunter2&user=alice";
        let r = redact_sensitive(s);
        assert!(r.contains("password=***"));
        assert!(!r.contains("hunter2"));
        assert!(r.contains("user=alice"));
    }

    /// F3: redact_sensitive 对 apikey 头生效
    #[test]
    fn test_redact_sensitive_apikey_header() {
        let s = "X-API-Key: secret-key-abc-123";
        let r = redact_sensitive(s);
        assert!(r.contains("X-API-Key: ***"));
        assert!(!r.contains("secret-key-abc-123"));
    }

    /// F3: 边界 — 仅敏感键出现，无值，不应 panic
    #[test]
    fn test_redact_sensitive_no_value_after_key() {
        let s = "password=";
        let r = redact_sensitive(s);
        // 不 panic，内容不变
        assert_eq!(r, "password=");
    }

    /// F3: 多敏感字段同时脱敏
    #[test]
    fn test_redact_sensitive_multiple_fields() {
        let s = r#"password=foo&token=bar&user=baz"#;
        let r = redact_sensitive(s);
        assert!(r.contains("password=***"));
        assert!(r.contains("token=***"));
        assert!(r.contains("user=baz"));
    }
}
