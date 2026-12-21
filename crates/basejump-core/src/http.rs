use std::sync::Arc;
use std::time::Duration;

use tracing::debug;

/// Builds a Tailscale-tuned `reqwest::Client` with TCP nodelay, keepalive probes, and bounded
/// idle connection pooling so LAN / Tailscale requests avoid stale-socket stalls.
pub fn build_http_client(
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .pool_idle_timeout(Some(Duration::from_secs(90)))
        .pool_max_idle_per_host(6)
        .build()
}

/// Builds a single shared `Arc<reqwest::Client>` reused across Planner, Gate, STT, TTS, and
/// Grounder clients (each call applies its own per-request timeout when shorter than 120s).
pub fn build_shared_tailscale_client() -> Result<Arc<reqwest::Client>, reqwest::Error> {
    build_http_client(Duration::from_secs(5), Duration::from_secs(120)).map(Arc::new)
}

/// Returns true when a `reqwest::Error` looks like a transient connection drop / Tailscale idle
/// socket reset / EOF before a response was received (safe to retry once on idempotent POSTs).
pub fn is_transient_transport_error(err: &reqwest::Error) -> bool {
    if err.is_builder() || err.is_decode() || err.is_redirect() || err.is_status() {
        return false;
    }
    if err.is_timeout() {
        return false;
    }
    err.is_connect() || err.is_request() || err.is_body()
}

/// Sends an idempotent HTTP request with a 1-shot 150ms retry on transient connection/EOF/reset
/// errors (eliminates Tailscale idle/sleep `error sending request for url` blips).
pub async fn send_with_transient_retry<F>(
    url: &str,
    mut build_req: F,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    match build_req().send().await {
        Ok(resp) => Ok(resp),
        Err(first_err) if is_transient_transport_error(&first_err) => {
            debug!(
                url,
                error = %first_err,
                "transient transport error; retrying once after 150ms"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
            build_req().send().await
        }
        Err(err) => Err(err),
    }
}

/// Fallible-builder variant of `send_with_transient_retry` for multipart requests (e.g. STT WAV
/// upload where the multipart `Form` is reconstructed on retry).
pub async fn try_send_with_transient_retry<F, E>(
    url: &str,
    mut build_req: F,
) -> Result<reqwest::Response, RetryOrBuildError<E>>
where
    F: FnMut() -> Result<reqwest::RequestBuilder, E>,
{
    let req = build_req().map_err(RetryOrBuildError::Build)?;
    match req.send().await {
        Ok(resp) => Ok(resp),
        Err(first_err) if is_transient_transport_error(&first_err) => {
            debug!(
                url,
                error = %first_err,
                "transient transport error; retrying once after 150ms"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
            let retry_req = build_req().map_err(RetryOrBuildError::Build)?;
            retry_req.send().await.map_err(RetryOrBuildError::Http)
        }
        Err(err) => Err(RetryOrBuildError::Http(err)),
    }
}

pub enum RetryOrBuildError<E> {
    Build(E),
    Http(reqwest::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_tuned_tailscale_client() {
        let client = build_http_client(Duration::from_secs(3), Duration::from_secs(10));
        assert!(client.is_ok());
        assert!(build_shared_tailscale_client().is_ok());
    }
}
