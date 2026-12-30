//! Turn validity classification for agent executions (R-31 + P0/P1 hardening).
//!
//! Distinguishes genuine valid replies from:
//! - `TransientError`: 429 / 502 / 503 / 504 gateway timeout / network jitter (auto-backoff retry -> fallback pool)
//! - `ModelInvalid`: 404 model_not_found / unsupported model / 403 or per-channel quota (skip retry -> try fallback pool)
//! - `AccountError`: 401 / invalid_api_key / authentication failed (immediate stop; never burn fallback pool)
//! - `Timeout`: Agora runner watchdog meltdowns (`连续无响应超时` / `任务总耗时超过上限` / `已自动熔断`)
//! - `Cancelled`: explicit user abort
//!
//! Built with a strict false-positive guard so agents discussing `429` or quoting
//! `"Provider said: HTTP 429"` in normal prose are NEVER misclassified as failed turns.

use crate::models::TurnOutcome;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnClassification {
    pub outcome: TurnOutcome,
    pub retry_after_secs: Option<u64>,
    pub reason: String,
}

/// Parse an integer `retry_after` hint (JSON `"retry_after": 30` or prose `retry after 15s`).
pub fn extract_retry_after_secs(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    for needle in ["\"retry_after\":", "retry_after:", "retry_after=", "retry after "] {
        if let Some(pos) = lower.find(needle) {
            let tail = lower[pos + needle.len()..].trim_start();
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = digits.parse::<u64>() {
                if v > 0 {
                    return Some(v.clamp(2, 60));
                }
            }
        }
    }
    None
}

/// Endpoint-wide authentication failure (401 / invalid API key): switching models on the
/// same endpoint is guaranteed to fail, so stop immediately instead of burning fallbacks.
fn looks_like_account_auth_error(lower: &str) -> bool {
    [
        "http 401",
        "401 unauthorized",
        "invalid api key",
        "invalid_api_key",
        "incorrect api key",
        "authentication failed",
        "authentication_error",
        "invalid x-api-key",
        "api key expired",
        "密钥无效",
        "认证失败",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// Model-level or channel-quota error: skipping transient retries and trying a fallback model
/// often succeeds (especially on multi-channel / aggregated providers where 403/quota is per-model).
fn looks_like_model_invalid(lower: &str) -> bool {
    [
        "model not found",
        "model_not_found",
        "invalid model",
        "does not exist",
        "unknown model",
        "unsupported model",
        "decommissioned",
        "deprecated model",
        "no such model",
        "http 403",
        "insufficient_quota",
        "insufficient balance",
        "insufficient_balance",
        "billing_not_active",
        "payment required",
        "http 402",
        "模型失效",
        "模型不存在",
        "余额不足",
        "配额已耗尽",
    ]
    .iter()
    .any(|k| lower.contains(k))
        || (lower.contains("http 404") && lower.contains("model"))
}

fn looks_like_transient_error(lower: &str) -> bool {
    [
        "http 429",
        "429:",
        "status 429",
        "rate-limited",
        "rate_limit",
        "rate limit",
        "too many requests",
        "model busy",
        "overloaded",
        "temporarily unavailable",
        "http 502",
        "http 503",
        "http 504",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "gateway time-out",
        "connection timed out",
        "request timed out",
        "connection reset",
        "connection refused",
        "broken pipe",
        "econnreset",
        "etimedout",
        "模型繁忙",
        "请更换模型或稍后重试",
        "请求过于频繁",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// Matches Agora's own runner watchdog timeout messages ONLY — never vendor/gateway 504 timeouts!
fn looks_like_runner_watchdog_timeout(trimmed: &str) -> bool {
    trimmed.contains("连续无响应超时")
        || trimmed.contains("任务总耗时超过上限")
        || trimmed.contains("已自动熔断")
}

/// Classify an explicit `AgentEvent::Error` message into a `TurnOutcome`.
pub fn classify_error_message(message: &str) -> TurnClassification {
    let trimmed = message.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains("中止")
        || lower.contains("cancelled")
        || lower.contains("canceled")
        || lower.contains("aborted")
    {
        return TurnClassification {
            outcome: TurnOutcome::Cancelled,
            retry_after_secs: None,
            reason: trimmed.to_string(),
        };
    }
    // Check runner watchdog timeout FIRST, before transient network/gateway timeouts.
    if looks_like_runner_watchdog_timeout(trimmed) {
        return TurnClassification {
            outcome: TurnOutcome::Timeout,
            retry_after_secs: None,
            reason: trimmed.to_string(),
        };
    }
    if looks_like_account_auth_error(&lower) {
        return TurnClassification {
            outcome: TurnOutcome::AccountError,
            retry_after_secs: None,
            reason: trimmed.to_string(),
        };
    }
    if looks_like_model_invalid(&lower) {
        return TurnClassification {
            outcome: TurnOutcome::ModelInvalid,
            retry_after_secs: None,
            reason: trimmed.to_string(),
        };
    }
    if looks_like_transient_error(&lower) {
        return TurnClassification {
            outcome: TurnOutcome::TransientError,
            retry_after_secs: extract_retry_after_secs(trimmed),
            reason: trimmed.to_string(),
        };
    }
    if lower.contains("timed out") || lower.contains("timeout") || trimmed.contains("超时") {
        // Non-watchdog network/provider timeouts are transient and eligible for automatic backoff retry!
        return TurnClassification {
            outcome: TurnOutcome::TransientError,
            retry_after_secs: extract_retry_after_secs(trimmed),
            reason: trimmed.to_string(),
        };
    }
    TurnClassification {
        outcome: TurnOutcome::TransientError,
        retry_after_secs: extract_retry_after_secs(trimmed),
        reason: trimmed.to_string(),
    }
}

/// Inspect an `exit 0` `FinalReply` summary to catch vendor error dumps disguised as normal text.
///
/// Returns `Some(TurnClassification)` ONLY when strict vendor-wrapper error fingerprints match
/// so normal agent replies discussing `429` or quoting `"Provider said: HTTP 429"` never misfire.
pub fn classify_final_reply_text(summary: &str) -> Option<TurnClassification> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Some(TurnClassification {
            outcome: TurnOutcome::TransientError,
            retry_after_secs: None,
            reason: "成员未返回有效内容（空回复）".to_string(),
        });
    }
    let char_len = trimmed.chars().count();
    let lower = trimmed.to_ascii_lowercase();
    let has_code_fence = trimmed.contains("```");
    let has_markdown_heading = trimmed.lines().any(|l| l.trim_start().starts_with('#'));

    // Fingerprint 0: Raw HTML gateway error page (Cloudflare / Nginx 502/503/504 can exceed 1400 chars!)
    let is_html_error_page = !has_code_fence
        && (lower.starts_with("<!doctype html") || lower.starts_with("<html"))
        && (looks_like_transient_error(&lower)
            || looks_like_account_auth_error(&lower)
            || looks_like_model_invalid(&lower));
    if is_html_error_page {
        return Some(TurnClassification {
            outcome: if looks_like_account_auth_error(&lower) {
                TurnOutcome::AccountError
            } else if looks_like_model_invalid(&lower) {
                TurnOutcome::ModelInvalid
            } else {
                TurnOutcome::TransientError
            },
            retry_after_secs: extract_retry_after_secs(trimmed),
            reason: trimmed.chars().take(400).collect(),
        });
    }

    // Fingerprint A: Hermes / CLI explicit incomplete-turn wrapper (allowed up to 3000 chars
    // for verbose upstream JSON payloads, but `provider said:` ALONE is guarded against prose!)
    let has_strong_hermes_marker =
        lower.contains("this turn did not complete") || lower.contains("rate-limited every one of");
    let starts_with_provider_line = trimmed
        .lines()
        .any(|l| l.trim_start().to_ascii_lowercase().starts_with("provider said:"));
    let is_hermes_wrapper = (has_strong_hermes_marker && char_len <= 3000)
        || (starts_with_provider_line
            && !has_code_fence
            && !has_markdown_heading
            && char_len <= 900
            && (looks_like_transient_error(&lower)
                || looks_like_account_auth_error(&lower)
                || looks_like_model_invalid(&lower)));

    // Fingerprint B: Short raw vendor error payload without code blocks or normal multi-section prose
    let is_raw_error_wrapper = !has_code_fence
        && !has_markdown_heading
        && char_len <= 1200
        && (lower.starts_with("error:")
            || lower.starts_with("api error")
            || lower.starts_with("provider error")
            || lower.starts_with("http 429")
            || lower.starts_with("http 503")
            || lower.starts_with("http 502")
            || lower.starts_with("http 504")
            || lower.starts_with("http 404")
            || lower.starts_with("http 403")
            || lower.starts_with("http 402")
            || lower.starts_with("http 401")
            || lower.contains("\"retry_policy\"")
            || lower.contains("\"error\":{\"message\"")
            || lower.contains("\"type\":\"overloaded_error\"")
            || lower.contains("\"type\":\"rate_limit_error\"")
            || lower.contains("模型繁忙，请更换模型或稍后重试"));

    if !is_hermes_wrapper && !is_raw_error_wrapper {
        return None;
    }

    if looks_like_account_auth_error(&lower) {
        Some(TurnClassification {
            outcome: TurnOutcome::AccountError,
            retry_after_secs: None,
            reason: trimmed.to_string(),
        })
    } else if looks_like_model_invalid(&lower) {
        Some(TurnClassification {
            outcome: TurnOutcome::ModelInvalid,
            retry_after_secs: None,
            reason: trimmed.to_string(),
        })
    } else if looks_like_transient_error(&lower) || has_strong_hermes_marker {
        Some(TurnClassification {
            outcome: TurnOutcome::TransientError,
            retry_after_secs: extract_retry_after_secs(trimmed),
            reason: trimmed.to_string(),
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_hermes_exit0_429_dump_with_retry_after() {
        let hermes_dump = r#"custom rate-limited every one of 3 attempts — it looks temporarily unavailable. Wait a minute and send /retry, or switch models with /model.

Provider said: HTTP 429: {"code":14003,"msg":"too many requests","retry_policy":{"retry":true,"retry_after":30},"displayMsg":{"en":"Model busy. Please switch models or retry later","zh":"模型繁忙，请更换模型或稍后重试"}}

This turn did not complete. Some actions may already have run; verify their effects before resending."#;
        let cls = classify_final_reply_text(hermes_dump).expect("must classify Hermes 429 dump");
        assert_eq!(cls.outcome, TurnOutcome::TransientError);
        assert_eq!(cls.retry_after_secs, Some(30));
    }

    #[test]
    fn catches_model_invalid_and_account_auth_and_long_html_504() {
        let dump_404 = "Provider said: HTTP 404: {\"error\":{\"code\":\"model_not_found\",\"message\":\"The model foo-v9 does not exist\"}}\nThis turn did not complete.";
        assert_eq!(
            classify_final_reply_text(dump_404).unwrap().outcome,
            TurnOutcome::ModelInvalid
        );

        let dump_401 = "Provider said: HTTP 401: {\"error\":{\"code\":\"invalid_api_key\",\"message\":\"Authentication failed\"}}\nThis turn did not complete.";
        assert_eq!(
            classify_final_reply_text(dump_401).unwrap().outcome,
            TurnOutcome::AccountError
        );

        let html_504 = format!(
            "<!DOCTYPE html><html><head><title>504 Gateway Time-out</title></head><body>{}</body></html>",
            "x".repeat(2000)
        );
        assert_eq!(
            classify_final_reply_text(&html_504).unwrap().outcome,
            TurnOutcome::TransientError
        );
    }

    #[test]
    fn does_not_misclassify_normal_discussion_or_inline_provider_quote() {
        let prose_with_code = "我排查了 HTTP 429 Model busy 的问题，建议在 hub.rs 里增加退避重试与备用模型池：\n```rust\nif msg.contains(\"HTTP 429\") { retry(); }\n```\n方案已对齐，无新增异议。";
        assert!(classify_final_reply_text(prose_with_code).is_none());

        // Regression test for Hermes Finding #2: normal prose quoting "Provider said: HTTP 429"
        // without code fences must NOT be falsely flagged as failed!
        let prose_quoting_provider = "刚才看到日志里报了 Provider said: HTTP 429 Model busy，我已经把模型切换到 glm-5.4 并验证通过，当前无遗留风险。";
        assert!(
            classify_final_reply_text(prose_quoting_provider).is_none(),
            "normal prose quoting Provider said: HTTP 429 must remain valid"
        );
    }

    #[test]
    fn gateway_504_is_transient_while_watchdog_is_timeout_and_401_vs_403_split() {
        // Runner watchdog -> Timeout
        assert_eq!(
            classify_error_message("连续无响应超时 (300s)，已自动熔断").outcome,
            TurnOutcome::Timeout
        );
        // Vendor 504 Gateway Timeout / network timed out -> TransientError (eligible for auto retry!)
        assert_eq!(
            classify_error_message("HTTP 504 Gateway Timeout while calling upstream").outcome,
            TurnOutcome::TransientError
        );
        assert_eq!(
            classify_error_message("connection timed out (ETIMEDOUT)").outcome,
            TurnOutcome::TransientError
        );
        // 401 -> AccountError (stop immediately); 403/quota -> ModelInvalid (try fallback pool!)
        assert_eq!(
            classify_error_message("HTTP 401 Unauthorized: invalid api key").outcome,
            TurnOutcome::AccountError
        );
        assert_eq!(
            classify_error_message("HTTP 403: insufficient_quota for this model").outcome,
            TurnOutcome::ModelInvalid
        );
        assert_eq!(
            classify_error_message("任务已被用户中止").outcome,
            TurnOutcome::Cancelled
        );
    }
}
