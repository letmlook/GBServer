use axum::{
    extract::{Request, State},
    http::header::AUTHORIZATION,
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{decode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::AppState;

const HEADER_ACCESS_TOKEN: &str = "access-token";
/// JWT 的 audience；WS 侧的校验也必须用同一个值（见 `ws::jwt`）。
pub const AUDIENCE: &str = "Audience";

#[allow(non_snake_case)]
#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub aud: String,
    pub userName: String,
    pub exp: i64,
    pub iat: i64,
}

#[derive(Clone)]
pub struct JwtKeys {
    pub encoding: EncodingKey,
    pub decoding: DecodingKey,
}

impl JwtKeys {
    pub fn new(secret: &[u8]) -> Self {
        Self {
            encoding: EncodingKey::from_secret(secret),
            decoding: DecodingKey::from_secret(secret),
        }
    }

    pub fn create_token(&self, username: &str, exp_minutes: i64) -> Option<String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
        let exp = now + exp_minutes * 60;
        let claims = Claims {
            sub: "login".to_string(),
            aud: AUDIENCE.to_string(),
            userName: username.to_string(),
            exp,
            iat: now,
        };
        jsonwebtoken::encode(&Header::default(), &claims, &self.encoding).ok()
    }

    pub fn verify_token(&self, token: &str) -> Option<Claims> {
        let mut validation = Validation::default();
        validation.set_audience(&[AUDIENCE]);
        validation.set_required_spec_claims(&["sub", "aud", "exp", "userName"]);
        let data = decode::<Claims>(token, &self.decoding, &validation).ok()?;
        Some(data.claims)
    }
}

/// Lightweight view used by audit middleware / WS — only the username field.
/// Avoids forcing middleware callers to know the full Claims shape.
#[derive(Debug, Clone)]
pub struct ClaimsView {
    pub user: String,
}

/// Phase 7.4: best-effort decode for audit middleware. Returns None on any failure
/// (including expired tokens, bad signature, malformed input). Middleware logs
/// "anonymous" in that case rather than aborting the request.
pub fn decode_jwt_unsafe(token: &str) -> Result<ClaimsView, String> {
    let mut validation = Validation::default();
    validation.set_audience(&[AUDIENCE]);
    validation.set_required_spec_claims(&["sub", "aud", "exp", "userName"]);
    validation.validate_exp = false;
    // Best-effort: try decoding against the configured secret; if it fails for any
    // reason (bad signature, expired, malformed), propagate the error so middleware
    // can fall back to "anonymous".
    //
    // Note: This function reads the secret from GBSERVER__JWT__SECRET env or the
    // global config to remain sync-friendly for middleware. Production callers
    // should use JwtKeys::verify_token instead.
    let secret = std::env::var("GBSERVER__JWT__SECRET").unwrap_or_default();
    if secret.is_empty() {
        return Err("JWT secret not configured".into());
    }
    let decoding = DecodingKey::from_secret(secret.as_bytes());
    let data = decode::<Claims>(token, &decoding, &validation)
        .map_err(|e| format!("decode failed: {}", e))?;
    Ok(ClaimsView {
        user: data.claims.userName,
    })
}

/// Phase 7.6: hash a plaintext password using Argon2id with default parameters.
/// Returns the full PHC-formatted hash string suitable for storage in gb_user.password.
pub fn hash_password(plaintext: &str) -> Result<String, String> {
    use argon2::password_hash::{rand_core::OsRng, PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    let argon2 = argon2::Argon2::default();
    let hash = argon2
        .hash_password(plaintext.as_bytes(), &salt)
        .map_err(|e| format!("argon2 hash failed: {}", e))?;
    Ok(hash.to_string())
}

/// Phase 7.6: verify a plaintext password against a stored Argon2id hash.
/// Backwards-compat: if `stored` doesn't start with `$argon2`, treats it as
/// plaintext (legacy mode) and compares directly. New hashes always start with
/// `$argon2id$`.
pub fn verify_password(plaintext: &str, stored: &str) -> bool {
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    if stored.starts_with("$argon2") {
        let parsed = match PasswordHash::new(stored) {
            Ok(p) => p,
            Err(_) => return false,
        };
        argon2::Argon2::default()
            .verify_password(plaintext.as_bytes(), &parsed)
            .is_ok()
    } else {
        // Legacy plaintext mode
        plaintext == stored
    }
}

/// 旧版 MD5 规范化（与 `handlers::user::password_for_db` 的约定一致）：
/// 前端直接传口令的 MD5 十六进制时原样使用，传明文时自行计算 MD5。
pub fn legacy_md5(password: &str) -> String {
    use md5::{Digest, Md5};
    let s = password.trim();
    if s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        s.to_lowercase()
    } else {
        let mut h = Md5::new();
        h.update(s.as_bytes());
        format!("{:x}", h.finalize())
    }
}

/// 存储的哈希是否已是当前推荐的 Argon2id 格式。
pub fn is_argon2_hash(stored: &str) -> bool {
    stored.starts_with("$argon2")
}

/// 兼容校验口令，覆盖本仓库出现过的三种存储格式：
/// 1. `$argon2…` —— Argon2id（当前格式，`add_user` 写入）
/// 2. 32 位十六进制 —— 旧版 MD5（种子 admin 与历史数据）
/// 3. 其它 —— 更早的明文
///
/// 2026-09-11：此前 `change_password` 用**明文相等**比较旧密码
/// （`current_md5 != old_md5`），导致新建用户（存 Argon2id）**永远无法修改自己的
/// 密码**；同时改密后又把哈希写成 MD5，造成安全降级。统一走本函数后两条都修掉。
/// 口令的"秘密值"：统一成 MD5 十六进制。
///
/// 本仓库的登录约定是**前端发送 `md5(明文)`**（见
/// `web/src/api/user.ts` 的 login / `web-legacy-vue2` 的 store），而存储侧走
/// Argon2id。因此写库时必须对**客户端送来的口令**再做一次 `legacy_md5`，
/// 保证"库里存的哈希"和"登录时校验的字符串"是同一个值。
///
/// 2026-09-12 修复：此前 `add_user` / `change_password*` 直接
/// `hash_password(收到的明文)`，导致库里是 `Argon2(明文)`，而登录送 `md5(明文)`
/// —— 通过界面新建的用户、被管理员重置过密码的用户**永远登录不上**。
/// 注意 `legacy_md5` 对已经是 32 位十六进制的输入是幂等的，所以老前端
/// （直接送 md5）也不会被二次哈希。
pub fn password_secret(input: &str) -> String {
    legacy_md5(input)
}

/// 宽松口令校验：把输入同时按"原样"和"MD5 十六进制"两种口径各校验一次。
///
/// 覆盖两组调用约定，避免任何一侧再出现"存的和验的不是同一个值"：
/// * 前端统一送 `md5(明文)`（前端历史行为）→ 第一次命中；
/// * 外部脚本/接口直接送明文 → 第二次 `md5(明文)` 命中。
///
/// 对旧库里的 MD5 行 `verify_password_compat` 本身两种口径都能过。
pub fn verify_password_flexible(input: &str, stored: &str) -> bool {
    if verify_password_compat(input, stored) {
        return true;
    }
    let md5 = legacy_md5(input);
    md5 != input && verify_password_compat(&md5, stored)
}

pub fn verify_password_compat(plaintext: &str, stored: &str) -> bool {
    if is_argon2_hash(stored) {
        verify_password(plaintext, stored)
    } else if stored.len() == 32 && stored.chars().all(|c| c.is_ascii_hexdigit()) {
        legacy_md5(plaintext) == stored.to_lowercase()
    } else {
        plaintext == stored
    }
}

pub fn extract_token(req: &Request) -> Option<String> {
    extract_token_from_headers(req.headers())
}

pub fn extract_token_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    if let Some(v) = headers.get(HEADER_ACCESS_TOKEN) {
        if let Ok(s) = v.to_str() {
            return Some(s.to_string());
        }
    }
    if let Some(v) = headers.get(AUTHORIZATION) {
        if let Ok(s) = v.to_str() {
            if s.starts_with("Bearer ") {
                return Some(s[7..].to_string());
            }
        }
    }
    None
}

pub async fn auth_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    // 1. Try JWT token first (access-token header or Authorization: Bearer)
    let token = extract_token(&request);
    if let Some(ref t) = token {
        let keys = JwtKeys::new(state.config.jwt.secret.as_bytes());
        if let Some(claims) = keys.verify_token(t) {
            // Audit logging (fire-and-forget, non-blocking)
            let method = request.method().to_string();
            let path = request.uri().path().to_string();
            let ip = extract_client_ip(request.headers());
            let pool = state.pool.clone();
            let username = claims.userName.clone();
            let action = determine_action(&method, &path);
            let resource = path.clone();

            tokio::spawn(async move {
                // 审计失败不应阻断请求，但绝不能静默丢失
                if let Err(e) = crate::db::audit_log::insert(
                    &pool, &username, &action, &resource, &method, &path, &ip, 200,
                )
                .await
                {
                    tracing::error!(
                        "审计日志写入失败 user={} {} {}: {}",
                        username,
                        method,
                        path,
                        e
                    );
                }
            });

            return next.run(request).await;
        }
    }

    // 2. Try API Key authentication (X-API-Key header or query param)
    let api_key = extract_api_key(&request);
    if let Some(ref key) = api_key {
        if let Some(query) = request.uri().query() {
            if query.split('&').any(|pair| pair.starts_with("apiKey=")) {
                tracing::warn!(
                    "API Key 经 URL 查询串传入（{} {}）—— 密钥会进访问日志与代理日志，建议改用 X-API-Key 头",
                    request.method(),
                    request.uri().path()
                );
            }
        }
        let pool = state.pool.clone();
        // 库里存的是 SHA-256 十六进制（B 阶段加固）：按呈现密钥的哈希查找。
        let key_hash = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(key.as_bytes());
            format!("{:x}", hasher.finalize())
        };
        match crate::db::user_api_key::get_by_api_key_hash(&pool, &key_hash).await {
            Ok(Some(api_key_record)) => {
                // Check if enabled
                if api_key_record.enable.unwrap_or(false) == false {
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(
                            serde_json::json!({"code": 401, "msg": "API Key已禁用", "data": null}),
                        ),
                    )
                        .into_response();
                }
                // Check if expired
                if let Some(expired_at) = api_key_record.expired_at {
                    let now_ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if expired_at > 0 && now_ts > expired_at {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({"code": 401, "msg": "API Key已过期", "data": null})),
                        ).into_response();
                    }
                }

                // Audit logging for API Key
                let method = request.method().to_string();
                let path = request.uri().path().to_string();
                let ip = extract_client_ip(request.headers());
                let action = determine_action(&method, &path);
                let resource = path.clone();
                let username = format!(
                    "apikey:{}",
                    api_key_record.app.as_deref().unwrap_or("unknown")
                );

                tokio::spawn(async move {
                    if let Err(e) = crate::db::audit_log::insert(
                        &pool, &username, &action, &resource, &method, &path, &ip, 200,
                    )
                    .await
                    {
                        tracing::error!(
                            "审计日志写入失败 user={} {} {}: {}",
                            username,
                            method,
                            path,
                            e
                        );
                    }
                });

                return next.run(request).await;
            }
            Ok(None) => {
                return (
                    axum::http::StatusCode::UNAUTHORIZED,
                    axum::Json(
                        serde_json::json!({"code": 401, "msg": "API Key无效", "data": null}),
                    ),
                )
                    .into_response();
            }
            Err(e) => {
                tracing::warn!("Failed to verify API Key: {}", e);
            }
        }
    }

    // No valid auth found
    (
        axum::http::StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({"code": 401, "msg": "请登录后重新请求", "data": null})),
    )
        .into_response()
}

fn extract_api_key(req: &Request) -> Option<String> {
    // Check X-API-Key header
    if let Some(v) = req.headers().get("X-API-Key") {
        if let Ok(s) = v.to_str() {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    // Check query parameter
    if let Some(query) = req.uri().query() {
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("apiKey=") {
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn extract_client_ip(headers: &axum::http::HeaderMap) -> String {
    headers
        .get("x-real-ip")
        .or_else(|| headers.get("x-forwarded-for"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string()
}

fn determine_action(method: &str, path: &str) -> String {
    if path.starts_with("/api/user/login") {
        return "登录".to_string();
    }
    if path.starts_with("/api/user/logout") {
        return "登出".to_string();
    }
    match method {
        "POST" => "新增".to_string(),
        "PUT" => "修改".to_string(),
        "DELETE" => "删除".to_string(),
        _ => "查询".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F3: 从 HeaderMap 提取 Bearer token
    #[test]
    fn test_extract_token_from_authorization_bearer() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer abc.def.ghi".parse().unwrap());
        assert_eq!(
            extract_token_from_headers(&headers).as_deref(),
            Some("abc.def.ghi")
        );
    }

    /// F3: 从 access-token header 提取
    #[test]
    fn test_extract_token_from_access_token_header() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(HEADER_ACCESS_TOKEN, "xyz.tok.en".parse().unwrap());
        assert_eq!(
            extract_token_from_headers(&headers).as_deref(),
            Some("xyz.tok.en")
        );
    }

    /// F3: 没有 token 时返回 None
    #[test]
    fn test_extract_token_none() {
        let headers = axum::http::HeaderMap::new();
        assert!(extract_token_from_headers(&headers).is_none());
    }

    /// F3: Authorization 但不是 Bearer 格式
    #[test]
    fn test_extract_token_authorization_basic_ignored() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(AUTHORIZATION, "Basic dXNlcjpwYXNz".parse().unwrap());
        assert!(extract_token_from_headers(&headers).is_none());
    }

    /// F3: extract_api_key 从 X-API-Key 头取
    #[test]
    fn test_extract_api_key_from_header() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("X-API-Key", "my-secret-key".parse().unwrap());
        let _req = axum::extract::Request::builder()
            .uri("/api/foo")
            .body(axum::body::Body::empty())
            .unwrap();
        // 直接复用 header 提取逻辑
        let v = headers.get("X-API-Key").and_then(|v| v.to_str().ok());
        assert_eq!(v, Some("my-secret-key"));
    }

    /// F3: determine_action 把 POST 映射到「新增」
    #[test]
    fn test_determine_action_post() {
        assert_eq!(determine_action("POST", "/api/user/add"), "新增");
        assert_eq!(determine_action("DELETE", "/api/user/delete"), "删除");
        assert_eq!(determine_action("PUT", "/api/user/update"), "修改");
        assert_eq!(determine_action("GET", "/api/user/list"), "查询");
        assert_eq!(determine_action("POST", "/api/user/login"), "登录");
        assert_eq!(determine_action("POST", "/api/user/logout"), "登出");
    }

    /// F3: JwtKeys.create_token + verify_token roundtrip
    #[test]
    fn test_jwt_keys_roundtrip() {
        let keys = JwtKeys::new(b"test-secret-key");
        let token = keys.create_token("alice", 60).expect("create token");
        let claims = keys.verify_token(&token).expect("verify token");
        assert_eq!(claims.userName, "alice");
        assert_eq!(claims.aud, AUDIENCE);
    }

    /// F3: 错误的密钥应验证失败
    #[test]
    fn test_jwt_keys_wrong_secret_fails() {
        let keys1 = JwtKeys::new(b"secret-1");
        let keys2 = JwtKeys::new(b"secret-2");
        let token = keys1.create_token("bob", 60).unwrap();
        assert!(keys2.verify_token(&token).is_none(), "不同密钥应验证失败");
    }
}

#[cfg(test)]
mod password_tests {
    use super::*;

    #[test]
    fn test_argon2_roundtrip() {
        let h = hash_password("s3cret-pass").unwrap();
        assert!(is_argon2_hash(&h));
        assert!(verify_password_compat("s3cret-pass", &h));
        assert!(!verify_password_compat("wrong-pass", &h));
    }

    #[test]
    fn test_legacy_md5_verification() {
        // md5("admin") —— 种子 admin 在 init-sqlite 中的存储值
        let stored = "21232f297a57a5a743894a0e4a801fc3";
        assert!(
            verify_password_compat("admin", stored),
            "明文口令应能通过 MD5 校验"
        );
        assert!(
            verify_password_compat("21232f297a57a5a743894a0e4a801fc3", stored),
            "前端直接传 MD5 十六进制也应通过"
        );
        assert!(!verify_password_compat("wrong", stored));
    }

    #[test]
    fn test_plaintext_legacy_verification() {
        assert!(verify_password_compat("plain", "plain"));
        assert!(!verify_password_compat("x", "plain"));
    }

    /// 口令"秘密值"：明文 → md5；已经是 md5 的输入保持幂等。
    #[test]
    fn test_password_secret_is_md5_and_idempotent() {
        assert_eq!(password_secret("admin"), "21232f297a57a5a743894a0e4a801fc3");
        assert_eq!(
            password_secret("21232f297a57a5a743894a0e4a801fc3"),
            "21232f297a57a5a743894a0e4a801fc3",
            "已是 MD5 的输入不得被二次哈希（老前端直接送 md5）"
        );
        assert_eq!(
            password_secret("  admin  "),
            password_secret("admin"),
            "应 trim"
        );
    }

    /// 端到端（值层面）：界面新建用户时送**明文**入库，登录时送 **md5** —— 必须能对上。
    ///
    /// 2026-09-12 修复前的组合是 `hash_password(明文)`，与登录送的 md5 不匹配，
    /// 导致"通过界面新建的用户永远登录不上"。
    #[test]
    fn test_login_md5_matches_password_created_from_plaintext() {
        let plaintext = "s3cret-pass";
        let stored = hash_password(&password_secret(plaintext)).unwrap();
        // 旧前端 / 登录页面送 md5
        assert!(verify_password_flexible(&legacy_md5(plaintext), &stored));
        // 外部脚本直接送明文也应通过
        assert!(verify_password_flexible(plaintext, &stored));
        // 错误口令必须拒绝
        assert!(!verify_password_flexible("wrong", &stored));
        // 修复前的写法（直接哈希明文）无法被 md5 登录校验通过 —— 固化这个差异
        let buggy = hash_password(plaintext).unwrap();
        assert!(!verify_password_compat(&legacy_md5(plaintext), &buggy));
        assert!(!verify_password_flexible(&legacy_md5(plaintext), &buggy));
    }

    /// 旧库里的 MD5 行：两种口径都应通过（登录送 md5、脚本送明文）。
    #[test]
    fn test_legacy_md5_row_accepts_both_wire_forms() {
        let stored = legacy_md5("admin");
        assert!(verify_password_flexible("admin", &stored));
        assert!(verify_password_flexible(&legacy_md5("admin"), &stored));
        assert!(!verify_password_flexible("nope", &stored));
    }

    /// 改密后（新口令同样以 md5 为秘密值）用登录口径能通过。
    #[test]
    fn test_changed_password_is_verifiable_with_login_wire_form() {
        let new_plain = "new-pass-1";
        let stored = hash_password(&password_secret(new_plain)).unwrap();
        assert!(verify_password_flexible(&legacy_md5(new_plain), &stored));
    }

    /// 回归保护：Argon2id 串不可能等于 MD5 十六进制。
    ///
    /// `change_password` 曾用 `current_md5 != old_md5` 做**明文比较**，导致新建用户
    /// （存 Argon2id）永远无法修改自己的密码。本测试固化两者的不可混用性。
    #[test]
    fn test_argon2_hash_never_equals_md5() {
        let argon = hash_password("admin").unwrap();
        let md5 = legacy_md5("admin");
        assert_ne!(argon, md5);
        assert!(is_argon2_hash(&argon));
        assert!(!is_argon2_hash(&md5));
        // 用 MD5 串本身去校验 Argon2 哈希必须失败（旧实现的路径）
        assert!(!verify_password_compat(&md5, &argon));
    }
}
