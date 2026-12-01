//! 请求提取器。
use axum::{
    extract::{FromRequest, Request},
    response::Response,
    Json,
};
use serde::de::DeserializeOwned;

/// 与 [`Json`] 等价的请求体提取器，区别只在失败的时候。
///
/// [`Json`] 解析失败由 axum 直接回**裸文本**（`text/plain`）的 400 / 415 / 422 / 413，
/// 绕过 handler —— 调用方拿到的不是本平台的契约信封 `{code,msg,data}`。这里把它包回信封：
/// HTTP 状态码不变，`code` 就是状态码，`msg` 保留 axum 的说明（截到 200 字）。
///
/// 查询串与路径参数的拒绝没有对应的提取器，由 [`crate::error::envelope_rejection_errors`]
/// 中间件兜住（挂在整棵受保护路由树上）。那个中间件不管 413，所以请求体仍然走这个
/// 提取器：超过 axum 默认 2 MB 上限的请求体靠它回信封。
pub struct JsonOrEnvelope<T>(pub T);

impl<S, T> FromRequest<S> for JsonOrEnvelope<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(crate::error::rejection_envelope(
                rejection.status(),
                &rejection.body_text(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::post, Router};
    use serde::Deserialize;
    use tower::ServiceExt;

    #[derive(Deserialize)]
    struct Body {
        name: String,
    }

    fn app() -> Router {
        Router::new().route(
            "/item",
            post(|JsonOrEnvelope(body): JsonOrEnvelope<Body>| async move {
                Json(serde_json::json!({ "name": body.name }))
            }),
        )
    }

    /// 发一个请求，返回（状态码，解析出来的 JSON 正文）；正文不是 JSON 时直接失败。
    async fn send(content_type: Option<&str>, body: &str) -> (StatusCode, serde_json::Value) {
        let mut builder = axum::http::Request::builder().method("POST").uri("/item");
        if let Some(content_type) = content_type {
            builder = builder.header("content-type", content_type);
        }
        let response = app()
            .oneshot(
                builder
                    .body(axum::body::Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let envelope = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "{error}; content-type {content_type}: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        assert!(
            content_type.starts_with("application/json"),
            "content-type {content_type}"
        );
        (status, envelope)
    }

    #[tokio::test]
    async fn a_valid_body_is_delivered_as_json_would() {
        let (status, body) = send(Some("application/json"), r#"{"name":"camera"}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "name": "camera" }));
    }

    /// 四种拒绝各一种：语法错误 400、字段类型不符与缺字段 422、没带 Content-Type 415。
    /// HTTP 状态码与 axum 一致，正文换成契约信封。
    #[tokio::test]
    async fn every_json_rejection_is_answered_with_the_envelope() {
        for (content_type, body, status, expected) in [
            (
                Some("application/json"),
                r#"{"name":"#,
                StatusCode::BAD_REQUEST,
                "Failed to parse",
            ),
            (
                Some("application/json"),
                r#"{"name":1}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid type",
            ),
            (
                Some("application/json"),
                "{}",
                StatusCode::UNPROCESSABLE_ENTITY,
                "missing field",
            ),
            (
                None,
                "{}",
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type",
            ),
        ] {
            let (got, envelope) = send(content_type, body).await;
            assert_eq!(got, status, "{body}: {envelope}");
            assert_eq!(
                envelope["code"],
                i64::from(status.as_u16()),
                "{body}: {envelope}"
            );
            assert!(
                envelope["msg"].as_str().unwrap_or("").contains(expected),
                "{body}: {envelope}"
            );
            assert!(envelope["data"].is_null(), "{body}: {envelope}");
        }
    }

    /// 超过 axum 默认的 2 MB 上限：413 也是信封（此前是裸文本）。
    #[tokio::test]
    async fn a_body_over_the_limit_is_answered_with_the_envelope() {
        let oversized = format!(r#"{{"name":"{}"}}"#, "x".repeat(2 * 1024 * 1024));
        let (status, envelope) = send(Some("application/json"), &oversized).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{envelope}");
        assert_eq!(envelope["code"], 413, "{envelope}");
        assert!(
            !envelope["msg"].as_str().unwrap_or("").is_empty(),
            "{envelope}"
        );
        assert!(envelope["data"].is_null(), "{envelope}");
    }

    #[tokio::test]
    async fn a_long_or_empty_rejection_text_keeps_the_envelope_readable() {
        let long = crate::error::rejection_envelope(StatusCode::BAD_REQUEST, &"x".repeat(500));
        let bytes = axum::body::to_bytes(long.into_body(), 1 << 20)
            .await
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["code"], 400);
        assert_eq!(envelope["msg"].as_str().unwrap().chars().count(), 200);

        let empty = crate::error::rejection_envelope(StatusCode::BAD_REQUEST, "  ");
        let bytes = axum::body::to_bytes(empty.into_body(), 1 << 20)
            .await
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["msg"], "请求参数格式不正确");
    }
}
