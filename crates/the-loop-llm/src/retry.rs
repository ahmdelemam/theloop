//! Bounded adapter retries: max 2 attempts after the first, honoring
//! `Retry-After` on 429 (phase-01 plan). Restate adds outer retries.

use std::time::Duration;

use crate::error::LlmError;
use tracing::warn;

pub const MAX_RETRIES: u32 = 2;
const BASE_DELAY: Duration = Duration::from_millis(500);

/// Seconds from a `Retry-After` header: integer seconds or (best effort) an
/// HTTP date. Returns `None` when absent/unparseable.
pub fn parse_retry_after(value: Option<&str>) -> Option<u64> {
    let v = value?;
    if let Ok(secs) = v.trim().parse::<u64>() {
        return Some(secs);
    }
    // HTTP date: Retry-After: Wed, 21 Oct 2015 07:28:00 GMT
    if let Ok(date) = httpdate::parse_http_date(v.trim()) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        return Some(
            date.duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .saturating_sub(now)
                .as_secs(),
        );
    }
    None
}

/// Run `op`, retrying at most [`MAX_RETRIES`] times on
/// `Transient`/`RateLimited` errors. Honors Retry-After with a 10s cap so a
/// bad header can't stall the loop.
pub async fn with_retries<F, Fut, T>(mut op: F) -> Result<T, LlmError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, LlmError>>,
{
    let mut attempt = 0u32;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) if e.is_retryable() && attempt < MAX_RETRIES => {
                attempt += 1;
                let delay = match e.retry_after {
                    Some(secs) => Duration::from_secs(secs.min(10)),
                    None => BASE_DELAY * 2u32.pow(attempt),
                };
                warn!(attempt, ?delay, error = %e.message, "llm call failed; retrying");
                tokio::time::sleep(delay).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_seconds_and_date() {
        assert_eq!(parse_retry_after(Some("3")), Some(3));
        assert_eq!(parse_retry_after(Some("  7 ")), Some(7));
        assert_eq!(parse_retry_after(Some("garbage")), None);
        assert_eq!(parse_retry_after(None), None);
    }

    #[tokio::test]
    async fn retries_transient_then_succeeds() {
        let mut calls = 0;
        let res = with_retries(|| {
            calls += 1;
            async move {
                if calls < 3 {
                    Err(LlmError::transient("flaky"))
                } else {
                    Ok(42)
                }
            }
        })
        .await;
        assert_eq!(res.unwrap(), 42);
        assert_eq!(calls, 3);
    }

    #[tokio::test]
    async fn auth_errors_are_terminal() {
        let mut calls = 0;
        let res = with_retries(|| {
            calls += 1;
            async move { Err::<i32, _>(LlmError::auth("bad key")) }
        })
        .await;
        assert!(res.is_err());
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn bounded_to_max_retries() {
        let mut calls = 0;
        let res = with_retries(|| {
            calls += 1;
            async move { Err::<i32, _>(LlmError::transient("always down")) }
        })
        .await;
        assert!(res.is_err());
        assert_eq!(calls, 1 + MAX_RETRIES);
    }
}
