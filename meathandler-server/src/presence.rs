//! Room scanner reports, passed on to Home Arbitrator, which tracks room
//! presence. The BLE scanners post over plain HTTP on the LAN with
//! `MH_VOICE_TOKEN`; each report is checked here and sent on with
//! `MH_ARBITRATOR_TOKEN`. Nothing about presence is kept or saved here.
//!
//! | MeatHandler route          | Arbitrator route           |
//! | -------------------------- | -------------------------- |
//! | `POST /api/voice/presence` | `POST /v1/presence/report` |
//! | `GET /api/voice/presence`  | `GET /v1/presence` (who is where, for checking a scanner) |
//!
//! Phones talk to Arbitrator's own `/v1/presence/*` (arbitrator.rs).

use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::json;

use crate::arbitrator::Arbitrator;

/// Scanners post often; a stuck Arbitrator should not hang them.
const TIMEOUT: Duration = Duration::from_secs(5);
/// At most one "can't reach Arbitrator" warning this often, since scanners
/// report several times a second and the Pi's log should stay small.
const WARN_EVERY_S: u64 = 60;

pub struct Presence {
    /// `MH_VOICE_TOKEN`, which every scanner already has.
    token: String,
    arbitrator: Arc<Arbitrator>,
}

impl Presence {
    pub fn from_env(arbitrator: Arc<Arbitrator>) -> Option<Self> {
        let token = std::env::var("MH_VOICE_TOKEN").ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        let Some(token) = token else {
            tracing::info!("MH_VOICE_TOKEN not set, room scanner reports are off");
            return None;
        };
        if !arbitrator.has_token() {
            tracing::warn!("MH_ARBITRATOR_TOKEN not set, room scanner reports are off");
            return None;
        }
        tracing::info!("passing room scanner reports to Arbitrator");
        Some(Self { token, arbitrator })
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .is_some_and(|t| t.trim() == self.token)
    }
}

pub fn router(p: Presence) -> Router {
    Router::new().route("/api/voice/presence", get(everyone).post(report)).with_state(Arc::new(p))
}

/// `POST /api/voice/presence {room, beacon, rssi, offset}` from a scanner.
async fn report(State(p): State<Arc<Presence>>, headers: HeaderMap, body: Bytes) -> Response {
    pass(p, headers, "POST", "/v1/presence/report", Some(body)).await
}

async fn everyone(State(p): State<Arc<Presence>>, headers: HeaderMap) -> Response {
    pass(p, headers, "GET", "/v1/presence", None).await
}

/// One call to Arbitrator, off the async workers.
async fn pass(p: Arc<Presence>, headers: HeaderMap, method: &'static str, path: &'static str, body: Option<Bytes>) -> Response {
    if !p.authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let out = tokio::task::spawn_blocking(move || {
        let headers: &[(&str, &str)] = if body.is_some() { &[("Content-Type", "application/json")] } else { &[] };
        p.arbitrator.call(method, path, None, headers, body.as_deref(), TIMEOUT)
    })
    .await;
    match out {
        Ok(Ok(reply)) => return reply.into_response(),
        Ok(Err(e)) => warn_now(&format!("presence: can't reach Arbitrator: {e:#}")),
        Err(e) => tracing::error!("presence: forward task failed: {e}"),
    }
    (StatusCode::BAD_GATEWAY, Json(json!({ "code": "arbitrator_unreachable" }))).into_response()
}

fn warn_now(msg: &str) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = (crate::now_ms() / 1000) as u64;
    let last = LAST.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= WARN_EVERY_S && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        tracing::warn!("{msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, routing::post};
    use tower::ServiceExt;

    async fn send(app: &Router, method: &str, token: &str, body: &str) -> (StatusCode, String) {
        let req = Request::builder()
            .method(method)
            .uri("/api/voice/presence")
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// A stand-in Arbitrator that says which token and body it was sent.
    #[tokio::test]
    async fn passes_scanner_reports_on_with_arbitrators_token() {
        let echo = |headers: HeaderMap, body: String| async move {
            format!("{} {body}", headers[header::AUTHORIZATION].to_str().unwrap())
        };
        let fake = Router::new()
            .route("/v1/presence/report", post(echo))
            .route("/v1/presence", get(|| async { "everyone" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });

        let app = router(Presence { token: "scanner".into(), arbitrator: Arc::new(Arbitrator::new(url, Some("arb".into()))) });
        assert_eq!(send(&app, "POST", "wrong", "{}").await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(send(&app, "POST", "scanner", r#"{"rssi":-60}"#).await, (StatusCode::OK, r#"Bearer arb {"rssi":-60}"#.into()));
        assert_eq!(send(&app, "GET", "scanner", "").await, (StatusCode::OK, "everyone".into()));
    }

    #[tokio::test]
    async fn arbitrator_down_is_a_502() {
        // Bind and drop, so nothing listens on the port.
        let addr = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let app = router(Presence {
            token: "scanner".into(),
            arbitrator: Arc::new(Arbitrator::new(format!("http://{addr}"), Some("arb".into()))),
        });
        assert_eq!(send(&app, "POST", "scanner", "{}").await.0, StatusCode::BAD_GATEWAY);
    }
}
