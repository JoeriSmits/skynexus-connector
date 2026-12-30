//! Sends the uploads of a flight. Late or lost is fine: nothing waits for it.

use std::time::Duration;

use serde_json::Value;

use crate::api::{ApiClient, ApiError};

/// The waits before trying again.
pub const RETRIES: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
];

/// Whether trying again can help. A refusal, an older server and a switch
/// that is off are final.
fn again(e: &ApiError) -> bool {
    !matches!(
        e,
        ApiError::Unauthorized
            | ApiError::NotEnabled
            | ApiError::Disabled
            | ApiError::NotFound
            | ApiError::NotConfigured { .. }
            | ApiError::InvalidBody { .. }
    )
}

pub async fn send(api: ApiClient, credential: String, body: Value, retries: &[Duration]) -> bool {
    let kind = body.get("kind").and_then(Value::as_str).unwrap_or("?").to_string();
    let mut waits = retries.iter();
    loop {
        match api.post_flight_log(&credential, &body).await {
            Ok(()) => {
                log::info!("flight log: {kind} sent");
                return true;
            }
            Err(e) if again(&e) => match waits.next() {
                Some(w) => {
                    log::debug!("flight log: {kind}: {e}; again in {} s", w.as_secs());
                    tokio::time::sleep(*w).await;
                }
                None => {
                    log::info!("flight log: {kind} not sent: {e}");
                    return false;
                }
            },
            Err(e) => {
                log::info!("flight log: {kind} not sent: {e}");
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn server(first: u16, then: u16) -> MockServer {
        let s = MockServer::start().await;
        let on = || {
            Mock::given(method("POST"))
                .and(path("/api/connector/flight-log"))
                .and(header("authorization", "Bearer c"))
        };
        on().respond_with(ResponseTemplate::new(first))
            .up_to_n_times(1)
            .mount(&s)
            .await;
        on().respond_with(ResponseTemplate::new(then)).mount(&s).await;
        s
    }

    async fn sent(first: u16, then: u16) -> (bool, usize) {
        let s = server(first, then).await;
        let waits = [Duration::from_millis(1); 2];
        let ok = send(ApiClient::new(&s.uri()), "c".into(), json!({ "kind": "log" }), &waits).await;
        (ok, s.received_requests().await.unwrap().len())
    }

    #[tokio::test]
    async fn tries_again_only_where_it_can_help() {
        assert_eq!(sent(204, 204).await, (true, 1));
        assert_eq!(sent(500, 204).await, (true, 2));
        assert_eq!(sent(500, 500).await, (false, 3));
        for refused in [400, 401, 404, 413] {
            assert_eq!(sent(refused, 204).await, (false, 1), "{refused}");
        }
    }
}
