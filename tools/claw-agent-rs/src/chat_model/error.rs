use std::{fmt, time::Duration};

use chrono::{DateTime, Utc};
use serde_json::Value;

const CONTEXT_OVERFLOW: &str = "模型请求超出上下文窗口";
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

#[derive(Debug)]
enum Kind {
    Permanent,
    Transient(Duration),
    Context,
}

#[derive(Debug)]
pub(crate) struct ModelError {
    kind: Kind,
    message: String,
    code: Option<&'static str>,
}

impl ModelError {
    pub(super) fn transient(message: &str) -> Self {
        Self {
            kind: Kind::Transient(Duration::ZERO),
            message: message.into(),
            code: None,
        }
    }

    pub(super) fn transport(error: reqwest::Error, message: &str) -> Self {
        if error.is_connect() || error.is_timeout() || error.is_body() || error.is_request() {
            Self::transient(message)
        } else {
            message.into()
        }
    }

    pub(super) fn context() -> Self {
        Self {
            kind: Kind::Context,
            message: CONTEXT_OVERFLOW.into(),
            code: None,
        }
    }

    pub(crate) fn code(&self) -> Option<&'static str> {
        self.code
    }

    pub(crate) fn is_context(&self) -> bool {
        matches!(self.kind, Kind::Context)
    }

    pub(crate) fn retry_after(&self) -> Option<Duration> {
        match self.kind {
            Kind::Transient(delay) => Some(delay),
            _ => None,
        }
    }

    pub(super) fn provider(status: Option<u16>, event: &Value, retry_after: Option<&str>) -> Self {
        let error = event
            .get("error")
            .or_else(|| event["response"].get("error"))
            .unwrap_or(event);
        let code = error["code"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let category = error["type"]
            .as_str()
            .or_else(|| error["status"].as_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let diagnostic = error["message"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let codes = [code.as_str(), category.as_str()];

        if status.is_none_or(|status| matches!(status, 400 | 413 | 422))
            && (codes.iter().any(|code| {
                matches!(
                    *code,
                    "context_length_exceeded" | "context_window_exceeded" | "input_too_long"
                )
            }) || [
                "maximum context length",
                "exceeds the context window",
                "exceeds the maximum input token",
                "prompt is too long",
                "input token count exceeds",
                "上下文长度",
                "上下文过长",
                "输入过长",
            ]
            .iter()
            .any(|needle| diagnostic.contains(needle)))
        {
            return Self::context();
        }
        for (code, message) in [
            (
                "api_key_spend_limit_exceeded",
                "API Key 已达到费用上限，请检查供应商的 API Key 额度设置。",
            ),
            (
                "project_spend_limit_exceeded",
                "API 项目已达到费用上限，请检查供应商的项目额度设置。",
            ),
            (
                "organization_spend_limit_exceeded",
                "API 组织已达到费用上限，请检查供应商的组织额度设置。",
            ),
        ] {
            if codes.contains(&code) {
                return Self {
                    kind: Kind::Permanent,
                    message: message.into(),
                    code: Some(code),
                };
            }
        }
        let quota_exhausted = codes.iter().any(|code| {
            matches!(
                *code,
                "insufficient_quota"
                    | "credit_balance_exhausted"
                    | "billing_hard_limit"
                    | "billing_hard_limit_reached"
                    | "insufficient_balance"
                    | "arrearage"
            )
        }) || [
            "exceeded your current quota",
            "insufficient balance",
            "余额不足",
            "欠费",
            "额度已用完",
        ]
        .iter()
        .any(|needle| diagnostic.contains(needle));
        if quota_exhausted {
            return "模型渠道额度不足，请检查供应商的用量和账单。".into();
        }
        let permanent = codes.iter().any(|code| {
            matches!(
                *code,
                "model_not_found"
                    | "invalid_request_error"
                    | "invalid_request"
                    | "invalid_argument"
                    | "authentication_error"
                    | "permission_error"
                    | "permission_denied"
                    | "unauthenticated"
                    | "not_found"
                    | "content_filter"
                    | "content_policy_violation"
                    | "safety_violation"
                    | "invalid_workspace"
                    | "workspace_not_found"
                    | "workspace_access_denied"
                    | "inference_hook_denied"
            )
        });
        let retryable = !permanent
            && if let Some(status) = status {
                matches!(status, 408 | 409 | 429 | 500..=599)
            } else {
                codes.iter().any(|code| {
                    matches!(
                        *code,
                        "server_error"
                            | "internal_error"
                            | "overloaded_error"
                            | "rate_limit_error"
                            | "rate_limit_exceeded"
                            | "internal"
                            | "unavailable"
                            | "resource_exhausted"
                    )
                })
            };
        let message = status.map_or_else(
            || "模型服务返回错误".into(),
            |status| format!("模型服务返回 HTTP {status}"),
        );
        let kind = if retryable {
            Kind::Transient(
                retry_after
                    .and_then(|value| parse_retry_after(value, Utc::now()))
                    .unwrap_or_default(),
            )
        } else {
            Kind::Permanent
        };
        // Provider diagnostics can echo submitted messages or credentials.
        // Only the HTTP status and recognized categories reach the interface.
        Self {
            kind,
            message,
            code: None,
        }
    }
}

impl From<&str> for ModelError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<String> for ModelError {
    fn from(message: String) -> Self {
        Self {
            kind: Kind::Permanent,
            message,
            code: None,
        }
    }
}

impl From<ModelError> for String {
    fn from(error: ModelError) -> Self {
        error.message
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(formatter)
    }
}

fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    let delay = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        let value = value.strip_suffix(" GMT")?;
        let date =
            DateTime::parse_from_str(&format!("{value} +0000"), "%a, %d %b %Y %H:%M:%S %z").ok()?;
        date.signed_duration_since(now).to_std().unwrap_or_default()
    };
    Some(delay.min(MAX_RETRY_AFTER))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_after_accepts_http_dates_and_bounds_upstream_waits() {
        let now = DateTime::parse_from_rfc3339("2026-12-11T09:00:00Z")
            .unwrap()
            .to_utc();
        assert_eq!(
            parse_retry_after("Fri, 11 Dec 2026 09:01:15 GMT", now),
            Some(Duration::from_secs(75))
        );
        assert_eq!(parse_retry_after("900", now), Some(MAX_RETRY_AFTER));
        assert_eq!(
            parse_retry_after("Fri, 11 Dec 2026 08:59:59 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_retry_after("bad", now), None);
    }

    #[test]
    fn separates_quota_context_and_transient_provider_errors() {
        let rejection = |status, code| {
            ModelError::provider(Some(status), &json!({"error":{"code":code}}), Some("2"))
        };
        assert_eq!(
            rejection(429, "rate_limit_exceeded").retry_after(),
            Some(Duration::from_secs(2))
        );
        assert!(rejection(429, "insufficient_quota").retry_after().is_none());
        assert!(rejection(400, "context_length_exceeded").is_context());
        assert!(
            rejection(503, "invalid_request_error")
                .retry_after()
                .is_none()
        );
        assert!(
            ModelError::provider(None, &json!({"error":{"type":"overloaded_error"}}), None)
                .retry_after()
                .is_some()
        );
    }
}
