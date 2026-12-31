use std::future::Future;
use std::time::Duration;

use reqwest::{RequestBuilder, Response, StatusCode};

use crate::error::CartridgeError;

pub const DEFAULT_ATTEMPTS: u32 = 3;
pub const BASE_DELAY: Duration = Duration::from_millis(500);

/// Error returned by [`send_with_retry`] once retries are exhausted.
#[derive(Debug)]
pub enum SendError {
    /// Transport-level failure (connection refused, timeout, ...).
    Network(reqwest::Error),
    /// A retryable HTTP status returned on every attempt.
    Http(StatusCode),
}

impl SendError {
    /// Convert into a catalog error with a caller-supplied context prefix.
    pub fn into_catalog(self, context: &str) -> CartridgeError {
        match self {
            SendError::Network(e) => CartridgeError::Catalog(format!("{context}: {e}")),
            SendError::Http(status) => {
                CartridgeError::Catalog(format!("{context}, HTTP status: {status}"))
            }
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::Network(e) => write!(f, "{e}"),
            SendError::Http(status) => write!(f, "HTTP status {status}"),
        }
    }
}

/// HTTP statuses worth retrying: request timeout, rate limiting, and server errors.
pub fn is_transient_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

/// Run `op` up to `attempts` times, sleeping with exponential backoff between
/// failures classified as transient by `is_transient`.
pub async fn with_retries<T, E, F, Fut>(
    attempts: u32,
    base_delay: Duration,
    is_transient: impl Fn(&E) -> bool,
    mut op: F,
) -> std::result::Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, E>>,
{
    let max_attempts = attempts.max(1);
    let mut attempt = 0;
    loop {
        attempt += 1;
        match op().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if attempt >= max_attempts || !is_transient(&err) {
                    return Err(err);
                }
                let delay = base_delay.saturating_mul(2u32.saturating_pow(attempt - 1));
                eprintln!("⚠️  Transient network failure, retrying ({attempt}/{max_attempts})...");
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Send a request built by `make_request`, retrying transient failures.
///
/// Non-transient HTTP statuses (including 404) are returned as `Ok(response)`
/// so callers can inspect them; transient statuses (408, 429, 5xx) are retried
/// and surfaced as [`SendError::Http`] only if every attempt fails that way.
pub async fn send_with_retry(
    mut make_request: impl FnMut() -> RequestBuilder,
) -> std::result::Result<Response, SendError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let err = match make_request().send().await {
            Ok(response) => {
                let status = response.status();
                if !is_transient_status(status) {
                    return Ok(response);
                }
                SendError::Http(status)
            }
            Err(e) => SendError::Network(e),
        };

        let transient = match &err {
            SendError::Network(_) => true,
            SendError::Http(status) => is_transient_status(*status),
        };
        if attempt >= DEFAULT_ATTEMPTS || !transient {
            return Err(err);
        }

        let delay = BASE_DELAY.saturating_mul(2u32.saturating_pow(attempt - 1));
        eprintln!("⚠️  Transient network failure, retrying ({attempt}/{DEFAULT_ATTEMPTS})...");
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn transient_status_classification() {
        assert!(is_transient_status(StatusCode::REQUEST_TIMEOUT));
        assert!(is_transient_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_transient_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(is_transient_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!is_transient_status(StatusCode::NOT_FOUND));
        assert!(!is_transient_status(StatusCode::FORBIDDEN));
        assert!(!is_transient_status(StatusCode::OK));
    }

    #[tokio::test]
    async fn retries_transient_failures_until_success() {
        let calls = AtomicU32::new(0);
        let result: std::result::Result<u32, &str> = with_retries(
            3,
            Duration::ZERO,
            |e: &&str| *e == "transient",
            || async {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n < 3 { Err("transient") } else { Ok(n) }
            },
        )
        .await;

        assert_eq!(result, Ok(3));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retries_exhausted_returns_last_error() {
        let calls = AtomicU32::new(0);
        let result: std::result::Result<(), &str> = with_retries(
            3,
            Duration::ZERO,
            |_: &&str| true,
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err("still down")
            },
        )
        .await;

        assert_eq!(result, Err("still down"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn non_transient_failure_is_not_retried() {
        let calls = AtomicU32::new(0);
        let result: std::result::Result<(), &str> = with_retries(
            3,
            Duration::ZERO,
            |e: &&str| *e == "transient",
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err("fatal")
            },
        )
        .await;

        assert_eq!(result, Err("fatal"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
