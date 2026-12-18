//! Forwarding to Home Arbitrator, the service that now owns the home's
//! database and the voice pipeline (github.com/enochc/HomeArbitrator).
//!
//! Off unless `MH_ARBITRATOR_URL` is set (e.g. `http://127.0.0.1:<port>`). Then:
//!
//! - `/v1/*` is forwarded as-is, so Arbitrator's own clients reach it through
//!   MeatHandler's TLS with their own Arbitrator tokens. Alexa's signature
//!   headers go along too, so Arbitrator's `/v1/alexa` can check that a
//!   request really came from Amazon (it checks the exact body, which is
//!   passed through byte for byte).
//! - The phone's voice routes (`/api/voice`, `/api/voice/refresh`,
//!   `/api/voice/rooms`, `/api/voice/facts`) still check `MH_VOICE_TOKEN`
//!   here, still resolve the room from BLE presence here, and are then sent to
//!   Arbitrator's `/v1/voice...` with `MH_ARBITRATOR_TOKEN`. The phone app
//!   needs no change. See voice.rs.
//!
//! Automations and presence stay in MeatHandler. Unset `MH_ARBITRATOR_URL` to
//! go back to MeatHandler's own voice pipeline.

use std::{io::Read, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
    Router,
};

pub struct Arbitrator {
    url: String,
    /// `MH_ARBITRATOR_TOKEN`: the Arbitrator client token MeatHandler uses for
    /// the phone's voice routes (`arbitrator client add meathandler`).
    token: Option<String>,
}

/// What Arbitrator answered: status, content type, ETag, body.
pub struct Reply {
    pub status: u16,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub body: Vec<u8>,
}

impl Arbitrator {
    pub fn from_env() -> Option<Self> {
        let url = std::env::var("MH_ARBITRATOR_URL").ok().map(|u| u.trim().trim_end_matches('/').to_string());
        let url = url.filter(|u| !u.is_empty())?;
        let token = std::env::var("MH_ARBITRATOR_TOKEN").ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        Some(Self { url, token })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Whether the voice routes can be sent on (they need MeatHandler's own token).
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// One blocking request. `auth` is the whole Authorization value; None
    /// uses MeatHandler's own token.
    pub fn call(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> anyhow::Result<Reply> {
        let mut req = ureq::request(method, &format!("{}{path}", self.url)).timeout(timeout);
        match (auth, &self.token) {
            (Some(a), _) => req = req.set("Authorization", a),
            (None, Some(t)) => req = req.set("Authorization", &format!("Bearer {t}")),
            (None, None) => {}
        }
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let res = match body {
            Some(b) => req.send_bytes(b),
            None => req.call(),
        };
        let r = match res {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(e.into()),
        };
        let status = r.status();
        let content_type = r.header("content-type").map(str::to_string);
        let etag = r.header("etag").map(str::to_string);
        let mut body = Vec::new();
        r.into_reader().take(16 << 20).read_to_end(&mut body)?;
        Ok(Reply { status, content_type, etag, body })
    }
}

impl Reply {
    pub fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::BAD_GATEWAY);
        let mut res = (status, self.body).into_response();
        let h = res.headers_mut();
        if let Some(v) = self.content_type.and_then(|v| HeaderValue::from_str(&v).ok()) {
            h.insert(header::CONTENT_TYPE, v);
        }
        if let Some(v) = self.etag.and_then(|v| HeaderValue::from_str(&v).ok()) {
            h.insert(header::ETAG, v);
        }
        res
    }
}

/// Run a forwarded call off the async workers. Arbitrator not answering is
/// a 502 with Arbitrator's error shape.
pub async fn forward<F>(f: F) -> Response
where
    F: FnOnce() -> anyhow::Result<Reply> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(reply)) => reply.into_response(),
        Ok(Err(e)) => {
            tracing::warn!("arbitrator: {e:#}");
            (StatusCode::BAD_GATEWAY, axum::Json(serde_json::json!({ "code": "arbitrator_unreachable" }))).into_response()
        }
        Err(e) => {
            tracing::error!("arbitrator task failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Headers Alexa signs its requests with (Arbitrator's `/v1/alexa`).
const ALEXA_HEADERS: [&str; 2] = ["SignatureCertChainUrl", "Signature-256"];

/// `/v1/*`, passed through with the caller's own Authorization.
pub fn router(a: Arbitrator) -> Router {
    tracing::info!(url = %a.url, "forwarding /v1 to Arbitrator");
    Router::new().route("/v1/*rest", any(pass_through)).with_state(Arc::new(a))
}

async fn pass_through(
    State(a): State<Arc<Arbitrator>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| uri.path().to_string());
    let get = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    // Without the caller's own token Arbitrator answers 401; MeatHandler's
    // token is never added here.
    let auth = get(header::AUTHORIZATION).unwrap_or_default();
    let content_type = get(header::CONTENT_TYPE);
    let if_none_match = get(header::IF_NONE_MATCH);
    let alexa: Vec<(&'static str, String)> = ALEXA_HEADERS
        .iter()
        .filter_map(|&name| headers.get(name).and_then(|v| v.to_str().ok()).map(|v| (name, v.to_string())))
        .collect();
    // A room or floor edit from the app: room presence reloads floors on the next walk.
    if method != Method::GET && (uri.path().starts_with("/v1/rooms/") || uri.path().starts_with("/v1/floors")) {
        crate::presence::FLOORS_EDITED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    forward(move || {
        let mut extra: Vec<(&str, &str)> = Vec::new();
        if let Some(c) = &content_type {
            extra.push(("Content-Type", c));
        }
        if let Some(e) = &if_none_match {
            extra.push(("If-None-Match", e));
        }
        for (k, v) in &alexa {
            extra.push((k, v));
        }
        let body = (!body.is_empty()).then_some(&body[..]);
        a.call(method.as_str(), &path, Some(&auth), &extra, body, Duration::from_secs(120))
    })
    .await
}
