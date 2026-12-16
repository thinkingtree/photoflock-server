//! The device's end of the API over iroh (`flock-remote`, as the apps use it), shaped for the tests and the
//! `remote_probe` example: a bearer token or none, and a body sent as JSON. Not part of the helper.
// Each user takes what it needs of it.
#![allow(dead_code)]

pub use flock_remote::Answer;
use iroh::endpoint::Connection;

/// Sends one request on a stream of its own and reads the whole answer (at most `limit` bytes).
pub async fn exchange(connection: &Connection, method: &str, target: &str, token: Option<&str>, body: &[u8], limit: usize) -> Result<Answer, String> {
    let mut headers = Vec::new();
    if let Some(token) = token {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    if !body.is_empty() {
        headers.push(("Content-Type".to_string(), "application/json".to_string()));
    }
    flock_remote::exchange(connection, method, target, &headers, body, limit, std::time::Duration::from_secs(30)).await.map_err(|e| e.to_string())
}
