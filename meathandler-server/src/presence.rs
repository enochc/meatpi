//! Room presence from Raspberry Pi BLE scanners (`POST /api/voice/presence`).
//!
//! Each Pi (the MeatHandler Pi in the office, plus Pi Zeros in other rooms)
//! watches for the phone's iBeacon UUID and posts `(room, rssi)`. This module
//! smooths each room's RSSI, applies hysteresis so doorways don't flicker, and
//! pushes room changes to Home Assistant as `sensor.homevoice_room`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::voice::{authorized, Voice};

/// Ignore a scanner reading older than this when picking the current room.
const STALE_AFTER: Duration = Duration::from_secs(30);
/// Clear the current room to "away" if no scanner has heard the beacon for this long.
const AWAY_AFTER: Duration = Duration::from_secs(90);
/// A challenger room must beat the current room by at least this many dB while
/// the current room is still hearing the beacon.
const HYSTERESIS_DB: f64 = 4.0;
/// Challenger must stay ahead for at least this long before switching rooms.
const HOLD_FOR: Duration = Duration::from_secs(2);
/// Ignore ultra-faint readings below this (dBm).
const MIN_RSSI: f64 = -96.0;
/// Smoothing factor for per-room RSSI EWMA (0..1; higher reacts faster).
const ALPHA: f64 = 0.45;

#[derive(Debug, Clone)]
struct RoomReading {
    rssi: f64,
    seen: Instant,
}

#[derive(Debug, Default)]
struct TrackerState {
    rooms: HashMap<String, RoomReading>,
    current: Option<String>,
    pending: Option<(String, Instant)>,
    last_any: Option<Instant>,
}

/// Thread-safe BLE room presence tracker.
pub struct Presence {
    entity_id: String,
    state: Mutex<TrackerState>,
}

/// Result of recording a scanner reading.
#[derive(Debug, PartialEq)]
pub struct Update {
    pub room: Option<String>,
    pub changed: bool,
    pub scanners: HashMap<String, f64>,
}

impl Presence {
    pub fn from_env() -> Self {
        let entity_id = std::env::var("MH_PRESENCE_ENTITY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "sensor.homevoice_room".to_string());
        Self { entity_id, state: Mutex::new(TrackerState::default()) }
    }

    /// Record one scanner report at `now` and return the resolved room state.
    pub fn record_at(&self, room: &str, rssi: f64, offset: f64, now: Instant) -> Update {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let adjusted = rssi + offset;
        if adjusted >= MIN_RSSI {
            let entry = st.rooms.entry(room.to_string()).or_insert(RoomReading { rssi: adjusted, seen: now });
            if now.saturating_duration_since(entry.seen) > STALE_AFTER {
                entry.rssi = adjusted;
            } else {
                entry.rssi = entry.rssi * (1.0 - ALPHA) + adjusted * ALPHA;
            }
            entry.seen = now;
            st.last_any = Some(now);
        }
        Self::resolve(&mut st, now)
    }

    /// Current resolved room (re-checked for staleness at `now`).
    pub fn current_at(&self, now: Instant) -> Option<String> {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        Self::resolve(&mut st, now).room
    }

    pub fn current_room(&self) -> Option<String> {
        self.current_at(Instant::now())
    }

    /// Snapshot of current room and fresh scanner RSSIs for `GET /api/voice/presence`.
    pub fn snapshot(&self) -> Value {
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let upd = Self::resolve(&mut st, now);
        let scanners: serde_json::Map<String, Value> = st
            .rooms
            .iter()
            .map(|(name, r)| {
                let age_s = now.saturating_duration_since(r.seen).as_secs();
                (
                    name.clone(),
                    json!({
                        "rssi": (r.rssi * 10.0).round() / 10.0,
                        "age_s": age_s,
                        "fresh": now.saturating_duration_since(r.seen) <= STALE_AFTER,
                    }),
                )
            })
            .collect();
        json!({
            "room": upd.room,
            "entity_id": self.entity_id,
            "scanners": scanners,
        })
    }

    fn resolve(st: &mut TrackerState, now: Instant) -> Update {
        let prev = st.current.clone();
        let fresh: HashMap<String, f64> = st
            .rooms
            .iter()
            .filter(|(_, r)| now.saturating_duration_since(r.seen) <= STALE_AFTER)
            .map(|(k, r)| (k.clone(), (r.rssi * 10.0).round() / 10.0))
            .collect();

        if fresh.is_empty() {
            st.pending = None;
            if st.last_any.is_some_and(|t| now.saturating_duration_since(t) > AWAY_AFTER) {
                st.current = None;
            }
            return Update { changed: st.current != prev, room: st.current.clone(), scanners: fresh };
        }

        let (best_room, best_rssi) = fresh
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, v)| (k.clone(), *v))
            .unwrap();

        match st.current.clone() {
            None => {
                st.current = Some(best_room);
                st.pending = None;
            }
            Some(ref cur) if cur == &best_room => {
                st.pending = None;
            }
            Some(ref cur) => match fresh.get(cur).copied() {
                // Current room's scanner hasn't seen the beacon recently: switch right away.
                None => {
                    st.current = Some(best_room);
                    st.pending = None;
                }
                // Both scanners hear the beacon: require margin + brief hold to stop flickering.
                Some(cur_rssi) if best_rssi >= cur_rssi + HYSTERESIS_DB => {
                    match &st.pending {
                        Some((p, since)) if p == &best_room && now.saturating_duration_since(*since) >= HOLD_FOR => {
                            st.current = Some(best_room);
                            st.pending = None;
                        }
                        Some((p, _)) if p == &best_room => {}
                        _ => st.pending = Some((best_room, now)),
                    }
                }
                Some(_) => {
                    st.pending = None;
                }
            },
        }

        Update { changed: st.current != prev, room: st.current.clone(), scanners: fresh }
    }

    pub fn entity_id(&self) -> &str {
        &self.entity_id
    }
}

pub fn routes() -> Router<Arc<Voice>> {
    Router::new().route("/api/voice/presence", get(get_presence).post(post_presence))
}

#[derive(Deserialize)]
struct PresenceReport {
    room: String,
    rssi: f64,
    #[serde(default)]
    offset: f64,
}

async fn get_presence(State(v): State<Arc<Voice>>, headers: HeaderMap) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    Json(v.presence.snapshot()).into_response()
}

async fn post_presence(State(v): State<Arc<Voice>>, headers: HeaderMap, Json(req): Json<PresenceReport>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let room = req.room.trim().to_string();
    if room.is_empty() || room.len() > 60 {
        return (StatusCode::BAD_REQUEST, "room must be 1-60 characters").into_response();
    }
    let upd = v.presence.record_at(&room, req.rssi, req.offset, Instant::now());
    if upd.changed {
        let state_str = upd.room.clone().unwrap_or_else(|| "away".to_string());
        let scanners = upd.scanners.clone();
        let entity = v.presence.entity_id().to_string();
        let v_bg = v.clone();
        tracing::info!(room = %state_str, ?scanners, "presence: room changed");
        // Push to Home Assistant off the async worker without delaying the Pi scanner.
        tokio::task::spawn_blocking(move || {
            let body = json!({
                "state": state_str,
                "attributes": {
                    "friendly_name": "Current Room",
                    "icon": "mdi:floor-plan",
                    "scanners": scanners,
                }
            });
            match v_bg.ha("POST", &format!("/api/states/{entity}"), Some(&body)) {
                Ok((s, _)) if (200..300).contains(&s) => {}
                Ok((s, b)) => tracing::warn!(status = s, "presence: HA state update failed: {}", b.chars().take(200).collect::<String>()),
                Err(e) => tracing::warn!("presence: HA state update error: {e:#}"),
            }
        });
    }
    Json(json!({
        "ok": true,
        "room": upd.room,
        "changed": upd.changed,
        "scanners": upd.scanners,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_first_room_and_requires_hysteresis_plus_hold_to_switch() {
        let p = Presence::from_env();
        let t0 = Instant::now();

        let u1 = p.record_at("Office", -58.0, 0.0, t0);
        assert_eq!(u1.room.as_deref(), Some("Office"));
        assert!(u1.changed);

        // Family Room slightly stronger (+2 dB) is inside hysteresis: stays in Office.
        let u2 = p.record_at("Family Room", -56.0, 0.0, t0 + Duration::from_secs(1));
        assert_eq!(u2.room.as_deref(), Some("Office"));
        assert!(!u2.changed);

        // Family Room beats Office by > 4 dB: starts hold timer, doesn't flip on first packet.
        let u3 = p.record_at("Family Room", -48.0, 0.0, t0 + Duration::from_secs(2));
        assert_eq!(u3.room.as_deref(), Some("Office"));
        assert!(!u3.changed);

        // Still ahead after HOLD_FOR (2s): switches to Family Room.
        let u4 = p.record_at("Family Room", -48.0, 0.0, t0 + Duration::from_secs(5));
        assert_eq!(u4.room.as_deref(), Some("Family Room"));
        assert!(u4.changed);
    }

    #[test]
    fn switches_immediately_when_previous_room_goes_stale_and_clears_when_away() {
        let p = Presence::from_env();
        let t0 = Instant::now();
        p.record_at("Office", -55.0, 0.0, t0);

        // 35s later Office hasn't heard the phone, Kitchen hears it: switches immediately.
        let u = p.record_at("Kitchen", -65.0, 0.0, t0 + Duration::from_secs(35));
        assert_eq!(u.room.as_deref(), Some("Kitchen"));
        assert!(u.changed);

        // 95s after Kitchen's last packet, beacon is away.
        assert_eq!(p.current_at(t0 + Duration::from_secs(135)), None);
    }
}
