//! Room presence moved to Home Arbitrator (`/v1/presence/*`). MeatHandler
//! still fronts it with TLS, so the BLE room scanners and the older phone app
//! keep posting to the same `/api/voice/presence` routes with
//! `MH_VOICE_TOKEN`: each is checked here and passed on to Arbitrator with
//! `MH_ARBITRATOR_TOKEN`. Nothing about presence is kept or saved here.
//!
//! | MeatHandler route                  | Arbitrator route          |
//! | ---------------------------------- | ------------------------- |
//! | `POST /api/voice/presence`         | `POST /v1/presence/report` (scanners) |
//! | `GET /api/voice/presence?beacon=`  | `GET /v1/presence/phone`  |
//! | `GET /api/voice/presence?all=1`    | `GET /v1/presence`        |
//! | `POST .../register`, `/away`, `/motion`, `/forget`, `/name` | same name |
//! | `POST .../here`                    | `POST /v1/presence/room`  |
//! | `GET .../events`                   | `/v1/presence/phone`, asked every 10 s while the stream is open |
//!
//! Without `MH_ARBITRATOR_URL` and `MH_ARBITRATOR_TOKEN` these answer `503`.

use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::voice::{authorized, Voice};

/// Scanners post often; a stuck Arbitrator should not hang them.
const TIMEOUT: Duration = Duration::from_secs(5);
/// How often an open events stream asks Arbitrator for the phone's room.
const STREAM_REFRESH: Duration = Duration::from_secs(10);
/// "Still here" comment on an otherwise quiet stream, so the phone notices a
/// dropped connection (it gives up after 40 s of silence).
const STREAM_KEEPALIVE: Duration = Duration::from_secs(25);
/// At most one "can't reach Arbitrator" warning this often, since scanners
/// report several times a second and the Pi's log should stay small.
const WARN_EVERY_S: u64 = 60;

pub fn routes() -> Router<Arc<Voice>> {
    Router::new()
        .route("/api/voice/presence", get(get_presence).post(post_report))
        .route("/api/voice/presence/register", post(|s, h, b| pass(s, h, b, "/v1/presence/register")))
        .route("/api/voice/presence/away", post(|s, h, b| pass(s, h, b, "/v1/presence/away")))
        .route("/api/voice/presence/motion", post(|s, h, b| pass(s, h, b, "/v1/presence/motion")))
        .route("/api/voice/presence/here", post(|s, h, b| pass(s, h, b, "/v1/presence/room")))
        .route("/api/voice/presence/forget", post(|s, h, b| pass(s, h, b, "/v1/presence/forget")))
        .route("/api/voice/presence/name", post(|s, h, b| pass(s, h, b, "/v1/presence/name")))
        .route("/api/voice/presence/events", get(events))
}

#[derive(Deserialize, Default)]
struct PresenceQuery {
    beacon: Option<String>,
    person: Option<String>,
    /// Events stream only: send a snapshot every 10 s, not only on changes.
    #[serde(default)]
    live: Option<u8>,
    /// `all=1`: every tracked phone instead of one phone's snapshot.
    #[serde(default)]
    all: Option<u8>,
}

fn moved() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, "room presence runs in Home Arbitrator: set MH_ARBITRATOR_URL and MH_ARBITRATOR_TOKEN")
        .into_response()
}

fn ready(v: &Voice) -> bool {
    v.arbitrator.as_ref().is_some_and(|a| a.has_token())
}

/// One call to Arbitrator, off the async workers.
async fn call(v: &Arc<Voice>, method: &'static str, path: String, body: Option<Bytes>) -> Result<crate::arbitrator::Reply, ()> {
    let v = v.clone();
    let out = tokio::task::spawn_blocking(move || {
        let a = v.arbitrator.as_ref().expect("checked by ready()");
        let headers: &[(&str, &str)] = if body.is_some() { &[("Content-Type", "application/json")] } else { &[] };
        a.call(method, &path, None, headers, body.as_deref(), TIMEOUT)
    })
    .await;
    match out {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => {
            warn_now(&format!("presence: can't reach Arbitrator: {e:#}"));
            Err(())
        }
        Err(e) => {
            tracing::error!("presence: forward task failed: {e}");
            Err(())
        }
    }
}

fn warn_now(msg: &str) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let last = LAST.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= WARN_EVERY_S && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        tracing::warn!("{msg}");
    }
}

fn unreachable() -> Response {
    (StatusCode::BAD_GATEWAY, Json(json!({ "code": "arbitrator_unreachable" }))).into_response()
}

/// Arbitrator's answer as is, except a bare `204`, which older phone apps
/// read as JSON: they get `{"ok": true}`.
fn relay(r: crate::arbitrator::Reply) -> Response {
    if r.status == 204 {
        return Json(json!({ "ok": true })).into_response();
    }
    r.into_response()
}

async fn pass(State(v): State<Arc<Voice>>, headers: HeaderMap, body: Bytes, path: &'static str) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if !ready(&v) {
        return moved();
    }
    match call(&v, "POST", path.to_string(), Some(body)).await {
        Ok(r) => relay(r),
        Err(()) => unreachable(),
    }
}

/// `POST /api/voice/presence {room, beacon, rssi, offset}` from a scanner.
async fn post_report(State(v): State<Arc<Voice>>, headers: HeaderMap, body: Bytes) -> Response {
    pass(State(v), headers, body, "/v1/presence/report").await
}

/// Percent-encode a query value.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn phone_path(beacon: Option<&str>, person: Option<&str>) -> String {
    let mut q = Vec::new();
    if let Some(b) = beacon.map(str::trim).filter(|b| !b.is_empty()) {
        q.push(format!("beacon={}", enc(b)));
    }
    if let Some(p) = person.map(str::trim).filter(|p| !p.is_empty()) {
        q.push(format!("person={}", enc(p)));
    }
    if q.is_empty() {
        "/v1/presence/phone".to_string()
    } else {
        format!("/v1/presence/phone?{}", q.join("&"))
    }
}

async fn get_presence(State(v): State<Arc<Voice>>, headers: HeaderMap, Query(q): Query<PresenceQuery>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if !ready(&v) {
        return moved();
    }
    let path = if q.all == Some(1) {
        "/v1/presence".to_string()
    } else {
        phone_path(q.beacon.as_deref(), q.person.as_deref())
    };
    match call(&v, "GET", path, None).await {
        Ok(r) => r.into_response(),
        Err(()) => unreachable(),
    }
}

/// `GET /api/voice/presence/events?beacon=...[&live=1]`: Server-Sent Events
/// for the older phone app. Sends the phone's snapshot at once, then asks
/// Arbitrator every [STREAM_REFRESH] and sends it again when the room
/// changed (or every time with `live=1`, the Rooms view). Only while the app
/// holds the stream open.
async fn events(State(v): State<Arc<Voice>>, headers: HeaderMap, Query(q): Query<PresenceQuery>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if !ready(&v) {
        return moved();
    }
    struct Stream {
        v: Arc<Voice>,
        first: Option<String>,
        path: String,
        live: bool,
        last_room: Option<Value>,
        tick: tokio::time::Interval,
    }
    let beacon = q.beacon.clone().unwrap_or_default();
    let st = Stream {
        v,
        // The first ask also registers the person's name.
        first: Some(phone_path(Some(&beacon), q.person.as_deref())),
        path: phone_path(Some(&beacon), None),
        live: q.live == Some(1),
        last_room: None,
        tick: tokio::time::interval_at(tokio::time::Instant::now() + STREAM_REFRESH, STREAM_REFRESH),
    };
    let stream = futures_util::stream::unfold(st, |mut st| async move {
        loop {
            let path = match st.first.take() {
                Some(p) => p,
                None => {
                    st.tick.tick().await;
                    st.path.clone()
                }
            };
            let Ok(r) = call(&st.v, "GET", path, None).await else { continue };
            let Ok(snap) = serde_json::from_slice::<Value>(&r.body) else { continue };
            if r.status != 200 {
                continue;
            }
            let room = snap.get("room").cloned();
            if st.live || st.last_room.as_ref() != Some(&room.clone().unwrap_or(Value::Null)) {
                st.last_room = Some(room.unwrap_or(Value::Null));
                let ev = Ok::<_, Infallible>(Event::default().event("presence").data(snap.to_string()));
                return Some((ev, st));
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(STREAM_KEEPALIVE)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_path_encodes_its_query() {
        assert_eq!(phone_path(None, None), "/v1/presence/phone");
        assert_eq!(phone_path(Some("7a3f-19b2"), Some("Enoch C")), "/v1/presence/phone?beacon=7a3f-19b2&person=Enoch%20C");
        assert_eq!(phone_path(Some(" "), Some("A&B")), "/v1/presence/phone?person=A%26B");
    }
}
