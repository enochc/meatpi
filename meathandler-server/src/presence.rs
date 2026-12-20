//! Multi-person BLE room presence from Raspberry Pi scanners (`POST /api/voice/presence`).
//!
//! Every HomeVoice phone broadcasts the shared HomeVoice iBeacon UUID with its
//! own auto-generated `(major, minor)` ID (`beacon`, e.g. `"7a3f-19b2"`).
//! Raspberry Pi scanners forward all HomeVoice beacons they hear — no UUID env
//! vars needed on any Pi.
//!
//! Nightstand rule: once a person enters a room, they stay in that room
//! indefinitely until another room's scanner hears them OR Home Assistant's
//! `person.*` entity reports them away from `"home"` (or their phone reports
//! leaving home Wi-Fi).
//!
//! Motion gate: the phone app reports whether it is moving (steps or
//! significant motion) with `POST /api/voice/presence/motion`. While the phone
//! says it is still, its room never changes, so small signal swings between two
//! nearby scanners can't flip it back and forth. While it is moving, the usual
//! quick switch applies. A phone that never reports motion (older app, no
//! step sensor) keeps the plain signal-strength behaviour.
//!
//! Floor gate: phones with a barometer also report how far they have climbed
//! (`climb_m`, from air pressure) since they started walking. With each room's
//! floor known (Home Arbitrator, else Home Assistant areas, or
//! `MH_ROOM_FLOORS`), a walking phone that hasn't taken the stairs only moves
//! between rooms on its floor, and one that has only moves to a room on
//! another floor: above it after climbing, below it after going down, when
//! the floors' levels are known.
//!
//! Neither gate can trap a phone in the wrong room: a room that beats the
//! current one by [OVERRIDE_DB] (or is heard while the current room isn't) for
//! [OVERRIDE_FOR] wins anyway, and `POST /api/voice/presence/here` sets the
//! room by hand and restarts the stairs count from there.
//!
//! Only phone names are saved (`MH_BEACONS_FILE`), and only when one is
//! added, changed or forgotten. Rooms, signal readings and when a phone was
//! last heard live in memory, so a restart lists the named phones with no
//! room until scanners hear them again.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::voice::{authorized, Voice};

/// Ignore a scanner reading older than this when comparing live signal strength
/// against a newly heard room; if no other room hears the phone, the person
/// stays in their last room until they enter another room or leave home.
const STALE_AFTER: Duration = Duration::from_secs(30);
/// A challenger room must beat the current room by at least this many dB while
/// the current room is still hearing the beacon.
const HYSTERESIS_DB: f64 = 4.0;
/// Challenger must stay ahead for at least this long before switching rooms.
const HOLD_FOR: Duration = Duration::from_secs(2);
/// Ignore ultra-faint readings below this (dBm).
const MIN_RSSI: f64 = -96.0;
/// Smoothing factor for per-room RSSI EWMA (0..1; higher reacts faster).
const ALPHA: f64 = 0.45;
/// Cap tracked beacons in memory so stray public beacons never grow unbounded.
const MAX_BEACONS: usize = 64;
/// Scanners (by room name) whose last report is kept for `?all=1`.
const MAX_SCANNERS: usize = 32;
/// Recent room changes kept for `?all=1`.
const MAX_CHANGES: usize = 30;
/// A "moving" report counts for this long. The app repeats it about once a
/// minute while the person keeps walking and sends "still" when they stop, so
/// this only matters when that "still" report is lost.
const MOVING_EXPIRES: Duration = Duration::from_secs(150);
/// Climbing at least this far (in metres, either way) counts as taking the
/// stairs. A storey is about 3 m; the phone may miss the first steps.
const FLOOR_CHANGE_M: f64 = 1.8;
/// A room this much louder than the current one (or heard at all while the
/// current room isn't) for [OVERRIDE_FOR] wins even past the motion and floor
/// gates, so a wrong room or floor corrects itself. Far above the few dB of
/// noise that used to flip rooms.
const OVERRIDE_DB: f64 = 12.0;
const OVERRIDE_FOR: Duration = Duration::from_secs(20);
/// Room floors are fetched again after this long (or after an edit passes
/// through to Arbitrator), and only when a phone reports motion, so an idle
/// house sends no requests.
const FLOORS_MAX_AGE: Duration = Duration::from_secs(3600);
/// Rooms whose floor is remembered (scanner room names plus HA area names/ids).
const MAX_FLOOR_ROOMS: usize = 128;

/// Set when a room or floor edit passes through `/v1` to Arbitrator, so the
/// next walk loads the new floors.
pub static FLOORS_EDITED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The floor a room is on: an id to compare, and its level (0 ground, 1 up,
/// -1 basement) when the source knows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FloorInfo {
    pub id: String,
    pub level: Option<i64>,
}

/// What the phone last said about its own motion.
#[derive(Debug, Clone, Copy)]
struct Motion {
    moving: bool,
    at: Instant,
    /// Metres climbed since the phone started walking (barometer), if it has one.
    climb: Option<f64>,
}

impl Motion {
    /// The room may change: the phone is moving, or said so recently enough.
    fn allows_switch(&self, now: Instant) -> bool {
        self.moving && now.saturating_duration_since(self.at) <= MOVING_EXPIRES
    }
}

/// The last report one scanner sent, so a scanner that never reports stands out.
#[derive(Debug, Clone)]
struct ScannerStat {
    last: Instant,
    reports: u64,
    beacon: String,
    rssi: f64,
}

/// One room change, newest kept last.
#[derive(Debug, Clone)]
struct Change {
    at: Instant,
    beacon: String,
    from: Option<String>,
    to: Option<String>,
}

#[derive(Debug, Clone)]
struct RoomReading {
    rssi: f64,
    seen: Instant,
}

#[derive(Debug, Default)]
struct BeaconTracker {
    rooms: HashMap<String, RoomReading>,
    current: Option<String>,
    pending: Option<(String, Instant)>,
    last_any: Option<Instant>,
    /// `None` until the phone reports motion; then room changes need it moving.
    motion: Option<Motion>,
    /// The phone's climb when it entered its current room (0 at walk start), so
    /// stairs are measured from the floor it is on now.
    climb_at_room: f64,
    /// A room far louder than the current one, and since when (see [OVERRIDE_DB]).
    overriding: Option<(String, Instant)>,
}

#[derive(Debug, Default)]
struct StateInner {
    beacons: HashMap<String, BeaconTracker>,
    /// beacon_id -> friendly person name (e.g. "7a3f-19b2" -> "Enoch").
    names: HashMap<String, String>,
    /// Phones whose name was set by hand (People panel). The phone's own
    /// registration no longer changes it.
    custom: HashSet<String>,
    /// scanner room -> its last report.
    scanners: HashMap<String, ScannerStat>,
    /// Lower-case room name -> its floor, and when it was loaded.
    floors: HashMap<String, FloorInfo>,
    floors_at: Option<Instant>,
    /// Arbitrator's ETag for `/v1/home`, so an unchanged home costs a 304.
    floors_etag: Option<String>,
    /// Recent room changes, oldest first.
    changes: VecDeque<Change>,
}

/// Thread-safe multi-person BLE room presence tracker.
pub struct Presence {
    entity_id: String,
    /// Where phone names are saved; `None` in tests.
    names_file: Option<PathBuf>,
    state: Mutex<StateInner>,
    /// Room changes as `GET /api/voice/presence` snapshots, for open app streams.
    events: broadcast::Sender<Value>,
}

/// How often a `live=1` stream (the app's Rooms view) gets a fresh snapshot.
const STREAM_REFRESH: Duration = Duration::from_secs(10);
/// "Still here" comment on an otherwise quiet stream, so the phone notices a
/// dropped connection (it gives up after 40 s of silence).
const STREAM_KEEPALIVE: Duration = Duration::from_secs(25);

#[derive(Debug, PartialEq)]
pub struct Update {
    pub beacon: String,
    pub person: Option<String>,
    pub room: Option<String>,
    pub changed: bool,
    pub scanners: HashMap<String, f64>,
    pub occupants: HashMap<String, String>,
    /// Other tracked phones/people already in `room` (excluding `beacon`).
    pub others_in_room: Vec<String>,
}

impl Presence {
    pub fn from_env() -> Self {
        let entity_id = std::env::var("MH_PRESENCE_ENTITY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "sensor.homevoice_room".to_string());
        let path: PathBuf = std::env::var("MH_BEACONS_FILE")
            .unwrap_or_else(|_| "presence-beacons.json".into())
            .into();
        Self::load(entity_id, path)
    }

    /// Start with the phone names saved at `path`. Each named phone is listed
    /// (not in a room, never heard) so an old one can be found and removed.
    fn load(entity_id: String, path: PathBuf) -> Self {
        let saved = load_names(&path);
        let beacons = saved.names.keys().take(MAX_BEACONS).map(|b| (b.clone(), BeaconTracker::default())).collect();
        let custom = saved.custom.into_iter().filter(|b| saved.names.contains_key(b)).collect();
        Self {
            entity_id,
            names_file: Some(path),
            state: Mutex::new(StateInner { beacons, names: saved.names, custom, ..Default::default() }),
            events: broadcast::channel(32).0,
        }
    }

    #[cfg(test)]
    pub fn new_for_test() -> Self {
        Self {
            entity_id: "sensor.homevoice_room".into(),
            names_file: None,
            state: Mutex::new(StateInner::default()),
            events: broadcast::channel(32).0,
        }
    }

    /// Associate a `beacon` ID with a person's display name (saved across restarts).
    pub fn register_person(&self, beacon: &str, person: &str) -> Option<Update> {
        let b = norm_beacon(beacon);
        let p = person.trim();
        if b.is_empty() {
            return None;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *st;
        let prev_name = st.names.get(&b).cloned();
        if st.custom.contains(&b) {
            // A name set by hand wins over the one the phone registers.
        } else if p.is_empty() {
            st.names.remove(&b);
        } else {
            st.names.insert(b.clone(), p.chars().take(40).collect());
        }
        if st.names.get(&b) != prev_name.as_ref() {
            self.save_names(st);
        }
        let now = Instant::now();
        let (room, _, scanners) = Self::resolve_beacon(st.beacons.entry(b.clone()).or_default(), &st.floors, now);
        let person_opt = st.names.get(&b).cloned();
        let others_in_room = Self::others_in_room(st, &b, room.as_deref(), now);
        let occupants = Self::occupants(st, now);
        Some(Update {
            beacon: b,
            person: person_opt,
            room,
            changed: true,
            scanners,
            occupants,
            others_in_room,
        })
    }

    /// Record one scanner report for `beacon` at `now`.
    pub fn record_at(&self, beacon: &str, room: &str, rssi: f64, offset: f64, now: Instant) -> Update {
        let b = norm_beacon(beacon);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let st = &mut *st;
        if !st.beacons.contains_key(&b) && st.beacons.len() >= MAX_BEACONS {
            if let Some(evict) = st
                .beacons
                .iter()
                .filter(|(k, _)| !st.names.contains_key(*k))
                .min_by_key(|(_, t)| t.last_any)
                .map(|(k, _)| k.clone())
            {
                st.beacons.remove(&evict);
            }
        }
        let adjusted = rssi + offset;
        if !st.scanners.contains_key(room) && st.scanners.len() >= MAX_SCANNERS {
            if let Some(evict) = st.scanners.iter().min_by_key(|(_, s)| s.last).map(|(k, _)| k.clone()) {
                st.scanners.remove(&evict);
            }
        }
        let stat = st
            .scanners
            .entry(room.to_string())
            .or_insert(ScannerStat { last: now, reports: 0, beacon: String::new(), rssi: adjusted });
        stat.last = now;
        stat.reports += 1;
        stat.beacon = b.clone();
        stat.rssi = adjusted;
        let tracker = st.beacons.entry(b.clone()).or_default();
        let before = tracker.current.clone();
        if adjusted >= MIN_RSSI {
            let entry = tracker.rooms.entry(room.to_string()).or_insert(RoomReading { rssi: adjusted, seen: now });
            if now.saturating_duration_since(entry.seen) > STALE_AFTER {
                entry.rssi = adjusted;
            } else {
                entry.rssi = entry.rssi * (1.0 - ALPHA) + adjusted * ALPHA;
            }
            entry.seen = now;
            tracker.last_any = Some(now);
        }
        let (resolved_room, changed, scanners) = Self::resolve_beacon(tracker, &st.floors, now);
        if resolved_room != before {
            Self::log_change(st, now, &b, before, resolved_room.clone());
        }
        let person = st.names.get(&b).cloned();
        let others_in_room = Self::others_in_room(st, &b, resolved_room.as_deref(), now);
        let occupants = Self::occupants(st, now);
        Update {
            beacon: b,
            person,
            room: resolved_room,
            changed,
            scanners,
            occupants,
            others_in_room,
        }
    }

    /// Record whether `beacon`'s phone is moving. `None` means the phone can't
    /// tell (no step sensor or no permission): back to signal strength alone.
    /// Returns true when that is a change from what it last said.
    pub fn set_motion_at(&self, beacon: &str, moving: Option<bool>, climb: Option<f64>, now: Instant) -> bool {
        let b = norm_beacon(beacon);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !st.beacons.contains_key(&b) && st.beacons.len() >= MAX_BEACONS {
            // Only phones the scanners already hear (or named ones) are tracked.
            if !st.names.contains_key(&b) {
                return false;
            }
        }
        let t = st.beacons.entry(b).or_default();
        let before = t.motion.map(|m| m.moving);
        let was_moving = t.motion.is_some_and(|m| m.allows_switch(now));
        let climb = climb.filter(|c| c.is_finite() && c.abs() < 100.0);
        t.motion = moving.map(|moving| Motion { moving, at: now, climb });
        if moving == Some(true) && !was_moving {
            // A new walk: the phone measures its climb from here.
            t.climb_at_room = climb.unwrap_or(0.0);
        }
        if moving == Some(false) {
            t.pending = None;
        }
        before != moving
    }

    /// Replace the room -> floor map (names matched without case).
    pub fn set_floors(&self, floors: HashMap<String, FloorInfo>, now: Instant) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.floors = floors
            .into_iter()
            .filter(|(r, f)| !r.trim().is_empty() && !f.id.trim().is_empty())
            .take(MAX_FLOOR_ROOMS)
            .map(|(r, f)| (r.trim().to_lowercase(), f))
            .collect();
        st.floors_at = Some(now);
    }

    /// True when the room floors were never loaded, are over an hour old, or
    /// were edited in Arbitrator since.
    pub fn floors_stale(&self, now: Instant) -> bool {
        if FLOORS_EDITED.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.floors_at.is_none_or(|t| now.saturating_duration_since(t) > FLOORS_MAX_AGE)
    }

    fn floors_etag(&self) -> Option<String> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).floors_etag.clone()
    }

    fn set_floors_etag(&self, etag: Option<String>) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).floors_etag = etag;
    }

    /// Mark the floors as just checked without changing them (a failed fetch
    /// shouldn't be retried on every motion report).
    pub fn touch_floors(&self, now: Instant) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).floors_at = Some(now);
    }

    /// Mark `beacon` as away (called when Home Assistant `person.*` leaves home
    /// or the phone disconnects from home Wi-Fi).
    pub fn mark_away(&self, beacon: &str) -> Update {
        let b = norm_beacon(beacon);
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let left = st.beacons.get_mut(&b).and_then(|t| {
            t.pending = None;
            t.rooms.clear();
            t.current.take()
        });
        let changed = left.is_some();
        if changed {
            Self::log_change(&mut st, now, &b, left, None);
        }
        let person = st.names.get(&b).cloned();
        let occupants = Self::occupants(&mut st, now);
        Update {
            beacon: b,
            person,
            room: None,
            changed,
            scanners: HashMap::new(),
            occupants,
            others_in_room: Vec::new(),
        }
    }

    /// True when at least one named person currently occupies a room without
    /// a fresh BLE packet in the last 45s (worth checking HA `person.*` state).
    pub fn needs_ha_person_check(&self, now: Instant) -> bool {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.beacons.iter().any(|(b, t)| {
            t.current.is_some()
                && st.names.contains_key(b)
                && t.last_any.is_none_or(|seen| now.saturating_duration_since(seen) > Duration::from_secs(45))
        })
    }

    /// Given Home Assistant's `/api/states` JSON array, mark any quiet named
    /// beacon away whose matching `person.*` entity in Home Assistant is not `"home"`.
    pub fn apply_ha_states(&self, ha_states: &Value, now: Instant) -> Vec<Update> {
        let Some(arr) = ha_states.as_array() else { return Vec::new() };
        // Build lookup of Away people in Home Assistant (excluding unknown/unavailable).
        let mut away_slugs = std::collections::HashSet::new();
        let mut away_names = Vec::new();
        for item in arr {
            let Some(id) = item.get("entity_id").and_then(Value::as_str) else { continue };
            let Some(slug) = id.strip_prefix("person.") else { continue };
            let Some(state) = item.get("state").and_then(Value::as_str) else { continue };
            if matches!(state, "home" | "unknown" | "unavailable") {
                continue;
            }
            away_slugs.insert(slug.to_lowercase());
            if let Some(fname) = item.pointer("/attributes/friendly_name").and_then(Value::as_str) {
                away_names.push(fname.trim().to_lowercase());
            }
        }
        if away_slugs.is_empty() {
            return Vec::new();
        }

        let to_clear: Vec<String> = {
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.beacons
                .iter()
                .filter(|(_, t)| {
                    t.current.is_some()
                        && t.last_any.is_none_or(|seen| now.saturating_duration_since(seen) > STALE_AFTER)
                })
                .filter_map(|(b, _)| {
                    let person = st.names.get(b)?;
                    let p_slug = slugify(person);
                    let p_lower = person.trim().to_lowercase();
                    let is_away = away_slugs.contains(&p_slug)
                        || away_names.iter().any(|fnm| fnm == &p_lower || fnm.starts_with(&format!("{p_lower} ")));
                    is_away.then(|| b.clone())
                })
                .collect()
        };

        to_clear.into_iter().map(|b| self.mark_away(&b)).filter(|u| u.changed).collect()
    }

    /// Current resolved room for a specific `beacon` (or most recently seen beacon when `None`).
    pub fn room_for_at(&self, beacon: Option<&str>, now: Instant) -> Option<String> {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let st = &mut *st;
        if let Some(b) = beacon.map(norm_beacon).filter(|s| !s.is_empty()) {
            let t = st.beacons.get_mut(&b)?;
            return Self::resolve_beacon(t, &st.floors, now).0;
        }
        let latest_key = st
            .beacons
            .iter()
            .filter_map(|(k, t)| t.last_any.map(|ts| (k.clone(), ts)).or_else(|| t.current.as_ref().map(|_| (k.clone(), now))))
            .max_by_key(|(_, ts)| *ts)
            .map(|(k, _)| k)?;
        let t = st.beacons.get_mut(&latest_key)?;
        Self::resolve_beacon(t, &st.floors, now).0
    }

    pub fn room_for(&self, beacon: Option<&str>) -> Option<String> {
        self.room_for_at(beacon, Instant::now())
    }

    /// JSON snapshot for `GET /api/voice/presence?beacon=...`.
    pub fn snapshot(&self, beacon: Option<&str>) -> Value {
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let st = &mut *st;
        let occupants = Self::occupants(st, now);
        let target_key = beacon
            .map(norm_beacon)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                st.beacons
                    .iter()
                    .filter_map(|(k, t)| t.last_any.map(|ts| (k.clone(), ts)).or_else(|| t.current.as_ref().map(|_| (k.clone(), now))))
                    .max_by_key(|(_, ts)| *ts)
                    .map(|(k, _)| k)
            });

        let (room, scanners, person, motion) = match target_key.as_ref().and_then(|k| st.beacons.get_mut(k).map(|t| (k.clone(), t))) {
            Some((k, t)) => {
                let (rm, _, _) = Self::resolve_beacon(t, &st.floors, now);
                let sc: serde_json::Map<String, Value> = t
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
                let motion = motion_json(t.motion, now);
                (rm, sc, st.names.get(&k).cloned(), motion)
            }
            None => (None, serde_json::Map::new(), target_key.as_ref().and_then(|k| st.names.get(k).cloned()), Value::Null),
        };

        json!({
            "room": room,
            "beacon": target_key,
            "person": person,
            "entity_id": person.as_deref().map(person_entity_id).unwrap_or_else(|| self.entity_id.clone()),
            "scanners": scanners,
            "occupants": occupants,
            "motion": motion,
        })
    }

    /// JSON for `GET /api/voice/presence?all=1`: every tracked phone with its
    /// room and what each scanner last heard from it, so a person can check
    /// that every scanner is reporting. Bounded by [`MAX_BEACONS`].
    pub fn people(&self) -> Value {
        self.people_at(Instant::now())
    }

    fn people_at(&self, now: Instant) -> Value {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let st = &mut *st;
        let mut keys: Vec<String> = st.beacons.keys().cloned().collect();
        keys.sort();
        let mut people = Vec::with_capacity(keys.len());
        for k in keys {
            let person = st.names.get(&k).cloned();
            let Some(t) = st.beacons.get_mut(&k) else { continue };
            let room = Self::resolve_beacon(t, &st.floors, now).0;
            let mut scanners: Vec<(String, f64, u64)> = t
                .rooms
                .iter()
                .map(|(name, r)| (name.clone(), (r.rssi * 10.0).round() / 10.0, now.saturating_duration_since(r.seen).as_secs()))
                .collect();
            scanners.sort_by(|a, b| b.1.total_cmp(&a.1));
            people.push(json!({
                "beacon": k,
                "person": person,
                "custom_name": st.custom.contains(&k),
                "room": room,
                "last_heard_s": t.last_any.map(|ts| now.saturating_duration_since(ts).as_secs()),
                "motion": motion_json(t.motion, now),
                "scanners": scanners
                    .into_iter()
                    .map(|(room, rssi, age_s)| json!({
                        "room": room,
                        "rssi": rssi,
                        "age_s": age_s,
                        "fresh": age_s <= STALE_AFTER.as_secs(),
                    }))
                    .collect::<Vec<_>>(),
            }));
        }
        let mut scanners: Vec<(&String, &ScannerStat)> = st.scanners.iter().collect();
        scanners.sort_by_key(|(room, _)| room.to_lowercase());
        let scanners: Vec<Value> = scanners
            .into_iter()
            .map(|(room, s)| {
                json!({
                    "room": room,
                    "last_report_s": now.saturating_duration_since(s.last).as_secs(),
                    "reports": s.reports,
                    "beacon": s.beacon,
                    "person": st.names.get(&s.beacon),
                    "rssi": (s.rssi * 10.0).round() / 10.0,
                })
            })
            .collect();
        let changes: Vec<Value> = st
            .changes
            .iter()
            .rev()
            .map(|c| {
                json!({
                    "ago_s": now.saturating_duration_since(c.at).as_secs(),
                    "beacon": c.beacon,
                    "person": st.names.get(&c.beacon),
                    "from": c.from,
                    "to": c.to,
                })
            })
            .collect();
        json!({ "people": people, "scanners": scanners, "changes": changes, "floors": st.floors })
    }

    fn log_change(st: &mut StateInner, at: Instant, beacon: &str, from: Option<String>, to: Option<String>) {
        if st.changes.len() >= MAX_CHANGES {
            st.changes.pop_front();
        }
        st.changes.push_back(Change { at, beacon: beacon.to_string(), from, to });
    }

    fn occupants(st: &mut StateInner, now: Instant) -> HashMap<String, String> {
        let keys: Vec<String> = st.beacons.keys().cloned().collect();
        let mut out = HashMap::new();
        for k in keys {
            if let Some(t) = st.beacons.get_mut(&k) {
                if let Some(rm) = Self::resolve_beacon(t, &st.floors, now).0 {
                    let label = st.names.get(&k).cloned().unwrap_or_else(|| k.clone());
                    out.insert(label, rm);
                }
            }
        }
        out
    }

    fn others_in_room(st: &mut StateInner, self_beacon: &str, room: Option<&str>, now: Instant) -> Vec<String> {
        let Some(target_room) = room else { return Vec::new() };
        let keys: Vec<String> = st.beacons.keys().filter(|k| k.as_str() != self_beacon).cloned().collect();
        let mut others = Vec::new();
        for k in keys {
            if let Some(t) = st.beacons.get_mut(&k) {
                if Self::resolve_beacon(t, &st.floors, now).0.as_deref() == Some(target_room) {
                    others.push(st.names.get(&k).cloned().unwrap_or_else(|| k.clone()));
                }
            }
        }
        others.sort();
        others
    }

    fn resolve_beacon(
        st: &mut BeaconTracker,
        floors: &HashMap<String, FloorInfo>,
        now: Instant,
    ) -> (Option<String>, bool, HashMap<String, f64>) {
        let prev = st.current.clone();
        let fresh: HashMap<String, f64> = st
            .rooms
            .iter()
            .filter(|(_, r)| now.saturating_duration_since(r.seen) <= STALE_AFTER)
            .map(|(k, r)| (k.clone(), (r.rssi * 10.0).round() / 10.0))
            .collect();

        // Way out of a wrong room: overwhelming, lasting evidence for another
        // room wins whatever the gates below say.
        let top = fresh.iter().max_by(|a, b| a.1.total_cmp(b.1)).map(|(k, v)| (k.clone(), *v));
        match (st.current.clone(), top) {
            (Some(cur), Some((room, rssi))) if room != cur => {
                let cur_rssi = fresh.get(&cur).copied().unwrap_or(MIN_RSSI);
                if rssi >= cur_rssi + OVERRIDE_DB {
                    match &st.overriding {
                        Some((r, since)) if r == &room && now.saturating_duration_since(*since) >= OVERRIDE_FOR => {
                            st.current = Some(room);
                            st.pending = None;
                            st.overriding = None;
                            return Self::settle(st, prev, fresh);
                        }
                        Some((r, _)) if r == &room => {}
                        _ => st.overriding = Some((room, now)),
                    }
                } else {
                    st.overriding = None;
                }
            }
            _ => st.overriding = None,
        }

        // Floor gate: rooms this phone can't have reached without (or with)
        // the stairs drop out of the running. After the stairs that includes
        // the current room, so the switch to the new floor needs no margin.
        // `fresh` itself is returned unfiltered so every reading still shows.
        let floor_of = |room: &str| floors.get(&room.to_lowercase());
        // Metres climbed since entering the current room, while walking.
        let climbed = match (st.current.as_deref().and_then(floor_of), st.motion.and_then(|m| m.climb)) {
            (Some(_), Some(climb)) if st.motion.is_some_and(|m| m.allows_switch(now)) => Some(climb - st.climb_at_room),
            _ => None,
        };
        let cur_floor = st.current.as_deref().and_then(floor_of);
        let reachable = |room: &str| match (climbed, cur_floor, floor_of(room)) {
            (Some(d), Some(cf), Some(rf)) if d.abs() < FLOOR_CHANGE_M => rf.id == cf.id,
            (Some(d), Some(cf), Some(rf)) => {
                rf.id != cf.id
                    && match (cf.level, rf.level) {
                        (Some(a), Some(b)) => (b > a) == (d > 0.0),
                        _ => true,
                    }
            }
            _ => true,
        };
        let candidates: HashMap<String, f64> =
            fresh.iter().filter(|(k, _)| reachable(k)).map(|(k, v)| (k.clone(), *v)).collect();
        if candidates.is_empty() {
            st.pending = None;
            return (st.current.clone(), st.current != prev, fresh);
        }

        if fresh.is_empty() {
            st.pending = None;
            // Nightstand rule: stay in the last room entered until another room
            // hears this phone or Home Assistant / Wi-Fi marks them away.
            return (st.current.clone(), st.current != prev, fresh);
        }

        let (best_room, best_rssi) = candidates
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, v)| (k.clone(), *v))
            .unwrap();

        // Motion gate: a phone that says it is still keeps its room.
        if st.current.is_some() && st.motion.is_some_and(|m| !m.allows_switch(now)) {
            st.pending = None;
            return (st.current.clone(), st.current != prev, fresh);
        }

        match st.current.clone() {
            None => {
                st.current = Some(best_room);
                st.pending = None;
            }
            Some(ref cur) if cur == &best_room => {
                st.pending = None;
            }
            Some(ref cur) => match candidates.get(cur).copied() {
                None => {
                    st.current = Some(best_room);
                    st.pending = None;
                }
                Some(cur_rssi) if best_rssi >= cur_rssi + HYSTERESIS_DB => match &st.pending {
                    Some((p, since)) if p == &best_room && now.saturating_duration_since(*since) >= HOLD_FOR => {
                        st.current = Some(best_room);
                        st.pending = None;
                    }
                    Some((p, _)) if p == &best_room => {}
                    _ => st.pending = Some((best_room, now)),
                },
                Some(_) => {
                    st.pending = None;
                }
            },
        }

        Self::settle(st, prev, fresh)
    }

    /// After a room change, measure stairs from the new room's floor.
    fn settle(
        st: &mut BeaconTracker,
        prev: Option<String>,
        fresh: HashMap<String, f64>,
    ) -> (Option<String>, bool, HashMap<String, f64>) {
        if st.current != prev {
            st.overriding = None;
            if let Some(climb) = st.motion.and_then(|m| m.climb) {
                st.climb_at_room = climb;
            }
        }
        (st.current.clone(), st.current != prev, fresh)
    }

    /// "I'm here": put `beacon` in `room` now, whatever the scanners say, and
    /// count stairs from here. Returns `None` for an empty room name.
    pub fn set_room_at(&self, beacon: &str, room: &str, now: Instant) -> Option<Update> {
        let b = norm_beacon(beacon);
        let room = room.trim();
        if room.is_empty() || room.len() > 60 {
            return None;
        }
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let st = &mut *st;
        let t = st.beacons.entry(b.clone()).or_default();
        let before = t.current.replace(room.to_string());
        t.pending = None;
        t.overriding = None;
        t.climb_at_room = t.motion.and_then(|m| m.climb).unwrap_or(0.0);
        let changed = before.as_deref() != Some(room);
        if changed {
            Self::log_change(st, now, &b, before, Some(room.to_string()));
        }
        let scanners = st.beacons.get(&b).map(|t| {
            t.rooms
                .iter()
                .filter(|(_, r)| now.saturating_duration_since(r.seen) <= STALE_AFTER)
                .map(|(k, r)| (k.clone(), (r.rssi * 10.0).round() / 10.0))
                .collect()
        });
        let person = st.names.get(&b).cloned();
        let others_in_room = Self::others_in_room(st, &b, Some(room), now);
        let occupants = Self::occupants(st, now);
        Some(Update {
            beacon: b,
            person,
            room: Some(room.to_string()),
            changed,
            scanners: scanners.unwrap_or_default(),
            occupants,
            others_in_room,
        })
    }

    /// Set a phone's name by hand, from the People panel. It sticks: the
    /// phone registering its own name no longer changes it. An empty `name`
    /// hands naming back to the phone (the name stays until it registers).
    /// Returns false for an unknown phone or a name over 40 characters.
    pub fn set_name(&self, beacon: &str, name: &str) -> bool {
        let b = norm_beacon(beacon);
        let name = name.trim();
        if b.is_empty() || name.chars().count() > 40 {
            return false;
        }
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let st = &mut *st;
        if !st.beacons.contains_key(&b) && !st.names.contains_key(&b) {
            return false;
        }
        if name.is_empty() {
            st.custom.remove(&b);
        } else {
            st.names.insert(b.clone(), name.to_string());
            st.custom.insert(b);
        }
        self.save_names(st);
        true
    }

    /// Forget a phone: its saved name, room and recent moves. A
    /// phone that is still around shows up again the next time a scanner
    /// hears it, without its name until it registers again. Returns false
    /// when the phone wasn't known.
    pub fn forget(&self, beacon: &str) -> bool {
        let b = norm_beacon(beacon);
        if b.is_empty() {
            return false;
        }
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let st = &mut *st;
        st.custom.remove(&b);
        let named = st.names.remove(&b).is_some();
        let known = st.beacons.remove(&b).is_some() | named;
        st.changes.retain(|c| c.beacon != b);
        if named {
            self.save_names(st);
        }
        known
    }

    /// Write the phone names, the only presence state kept on disk.
    fn save_names(&self, st: &StateInner) {
        let Some(ref file) = self.names_file else { return };
        let mut custom: Vec<String> = st.custom.iter().cloned().collect();
        custom.sort();
        let data = SavedNames { names: st.names.clone(), custom };
        if let Ok(json) = serde_json::to_string_pretty(&data) {
            if let Err(e) = std::fs::write(file, json) {
                tracing::warn!("presence: can't save phone names to {}: {e}", file.display());
            }
        }
    }

    pub fn entity_id(&self) -> &str {
        &self.entity_id
    }

    /// Tell open app streams that `beacon`'s room changed.
    pub fn notify(&self, beacon: &str) {
        if self.events.receiver_count() > 0 {
            let _ = self.events.send(self.snapshot(Some(beacon)));
        }
    }
}

/// Poll Home Assistant's `person.*` states when any quiet beacon is still in a
/// room, clearing anyone Home Assistant says has left `"home"`.
pub fn sync_away_with_ha(v: &Arc<Voice>) {
    let now = Instant::now();
    if !v.presence.needs_ha_person_check(now) {
        return;
    }
    let Ok((200, body)) = v.ha("GET", "/api/states", None) else { return };
    let Ok(states) = serde_json::from_str::<Value>(&body) else { return };
    for upd in v.presence.apply_ha_states(&states, Instant::now()) {
        tracing::info!(beacon = %upd.beacon, person = ?upd.person, "presence: HA person left home -> away");
        push_to_ha(v.clone(), upd);
    }
}

/// Load which floor each room is on, first source that has any:
/// `MH_ROOM_FLOORS` (`Loft=2,Family Room=1,Office=0`; a number is the level),
/// Home Arbitrator's rooms and floors (what the app edits, with levels), then
/// Home Assistant's areas and their floors (no levels), by area name and id.
pub fn refresh_floors(v: &Arc<Voice>) {
    let now = Instant::now();
    if let Some(map) = std::env::var("MH_ROOM_FLOORS").ok().and_then(|s| parse_room_floors(&s)) {
        v.presence.set_floors(map, now);
        return;
    }
    if let Some(a) = v.arbitrator.as_ref().filter(|a| a.has_token()) {
        let etag = v.presence.floors_etag();
        let headers: Vec<(&str, &str)> = etag.as_deref().map(|e| ("If-None-Match", e)).into_iter().collect();
        match a.call("GET", "/v1/home", None, &headers, None, Duration::from_secs(15)) {
            Ok(r) if r.status == 304 => return,
            Ok(r) if r.status == 200 => match serde_json::from_slice::<Value>(&r.body).map(|h| floors_from_home(&h)) {
                Ok(map) if !map.is_empty() => {
                    tracing::info!(rooms = map.len(), "presence: room floors loaded from Arbitrator");
                    v.presence.set_floors(map, now);
                    v.presence.set_floors_etag(r.etag);
                    return;
                }
                Ok(_) => tracing::info!("presence: Arbitrator has no rooms on floors; trying Home Assistant"),
                Err(e) => tracing::warn!("presence: room floors: bad home from Arbitrator: {e}"),
            },
            Ok(r) => tracing::warn!(status = r.status, "presence: room floors: Arbitrator refused /v1/home"),
            Err(e) => tracing::warn!("presence: room floors from Arbitrator: {e:#}"),
        }
    }
    let tpl = json!({ "template": FLOORS_TEMPLATE });
    match v.ha("POST", "/api/template", Some(&tpl)) {
        Ok((200, body)) => match serde_json::from_str::<HashMap<String, Option<String>>>(body.trim()) {
            Ok(raw) => {
                let map: HashMap<String, FloorInfo> =
                    raw.into_iter().filter_map(|(k, f)| Some((k, FloorInfo { id: f?, level: None }))).collect();
                tracing::info!(rooms = map.len(), "presence: room floors loaded from Home Assistant");
                v.presence.set_floors(map, now);
            }
            Err(e) => tracing::warn!("presence: room floors: bad template output: {e}"),
        },
        Ok((status, _)) => tracing::warn!(status, "presence: room floors: Home Assistant refused the template"),
        Err(e) => tracing::warn!("presence: room floors: {e:#}"),
    }
}

/// `{"Family Room": "main", "family_room": "main", ...}`; areas with no floor map to null.
const FLOORS_TEMPLATE: &str = "{% set ns = namespace(m={}) %}{% for a in areas() %}\
{% set ns.m = dict(ns.m, **{area_name(a): floor_id(a), a: floor_id(a)}) %}{% endfor %}{{ ns.m | tojson }}";

fn parse_room_floors(s: &str) -> Option<HashMap<String, FloorInfo>> {
    let map: HashMap<String, FloorInfo> = s
        .split(',')
        .filter_map(|pair| {
            let (room, floor) = pair.split_once('=')?;
            let (room, floor) = (room.trim(), floor.trim());
            let info = FloorInfo { id: floor.to_string(), level: floor.parse().ok() };
            (!room.is_empty() && !floor.is_empty()).then(|| (room.to_string(), info))
        })
        .collect();
    (!map.is_empty()).then_some(map)
}

/// Rooms (by name and alias) on a floor, from Arbitrator's `GET /v1/home`.
fn floors_from_home(home: &Value) -> HashMap<String, FloorInfo> {
    let floors: HashMap<i64, Option<i64>> = home["floors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| Some((f["id"].as_i64()?, f["level"].as_i64())))
        .collect();
    let mut out = HashMap::new();
    for r in home["rooms"].as_array().into_iter().flatten() {
        let Some(fid) = r["floor_id"].as_i64() else { continue };
        let Some(level) = floors.get(&fid) else { continue };
        let info = FloorInfo { id: fid.to_string(), level: *level };
        let names = r["name"].as_str().into_iter().chain(r["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str));
        for n in names {
            out.insert(n.to_string(), info.clone());
        }
    }
    out
}

/// `"moving"`, `"still"` (a stale "moving" counts as still) or `null` when the
/// phone never reported motion, plus how long ago it last reported.
fn motion_json(m: Option<Motion>, now: Instant) -> Value {
    match m {
        None => Value::Null,
        Some(m) => json!({
            "state": if m.allows_switch(now) { "moving" } else { "still" },
            "age_s": now.saturating_duration_since(m.at).as_secs(),
            "climb_m": m.climb.map(|c| (c * 10.0).round() / 10.0),
        }),
    }
}

fn norm_beacon(s: &str) -> String {
    let t = s.trim().to_lowercase();
    if t.is_empty() { "default".to_string() } else { t.chars().take(48).collect() }
}

fn slugify(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .split('_')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

/// `"Enoch Carter"` -> `"sensor.homevoice_room_enoch_carter"`.
pub fn person_entity_id(person: &str) -> String {
    let slug = slugify(person);
    if slug.is_empty() {
        "sensor.homevoice_room".to_string()
    } else {
        format!("sensor.homevoice_room_{slug}")
    }
}

/// The beacons file: `{"names": {beacon: name}}`. Older files also held
/// rooms, which are ignored now and dropped at the next save.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedNames {
    #[serde(default)]
    names: HashMap<String, String>,
    /// Beacons whose name was set by hand.
    #[serde(default)]
    custom: Vec<String>,
}

fn load_names(path: &PathBuf) -> SavedNames {
    let Ok(s) = std::fs::read_to_string(path) else { return SavedNames::default() };
    match serde_json::from_str::<SavedNames>(&s) {
        Ok(saved) if !saved.names.is_empty() => saved,
        // The oldest files were a bare beacon -> name map.
        _ => SavedNames { names: serde_json::from_str(&s).unwrap_or_default(), custom: Vec::new() },
    }
}

pub fn routes() -> Router<Arc<Voice>> {
    Router::new()
        .route("/api/voice/presence", get(get_presence).post(post_presence))
        .route("/api/voice/presence/register", post(register_presence))
        .route("/api/voice/presence/away", post(post_away))
        .route("/api/voice/presence/motion", post(post_motion))
        .route("/api/voice/presence/here", post(post_here))
        .route("/api/voice/presence/forget", post(post_forget))
        .route("/api/voice/presence/name", post(post_name))
        .route("/api/voice/presence/events", get(presence_events))
}

#[derive(Deserialize, Default)]
struct PresenceQuery {
    beacon: Option<String>,
    person: Option<String>,
    /// Events stream only: also send a snapshot every 10 s (signal readings).
    #[serde(default)]
    live: Option<u8>,
    /// `all=1`: every tracked phone with its scanner readings instead of one
    /// phone's snapshot (Home Arbitrator's "who is where" view).
    #[serde(default)]
    all: Option<u8>,
}

#[derive(Deserialize)]
struct PresenceReport {
    room: String,
    rssi: f64,
    #[serde(default)]
    beacon: String,
    #[serde(default)]
    offset: f64,
}

#[derive(Deserialize)]
struct RegisterRequest {
    beacon: String,
    #[serde(default)]
    person: String,
}

#[derive(Deserialize)]
struct AwayRequest {
    beacon: String,
}

#[derive(Deserialize)]
struct ForgetRequest {
    beacon: String,
}

#[derive(Deserialize)]
struct NameRequest {
    beacon: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct HereRequest {
    beacon: String,
    room: String,
}

#[derive(Deserialize)]
struct MotionRequest {
    beacon: String,
    /// `null`: this phone can't detect motion.
    #[serde(default)]
    moving: Option<bool>,
    /// Metres climbed since the phone started walking; absent without a barometer.
    #[serde(default)]
    climb_m: Option<f64>,
}

async fn get_presence(
    State(v): State<Arc<Voice>>,
    headers: HeaderMap,
    Query(q): Query<PresenceQuery>,
) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if let (Some(b), Some(p)) = (q.beacon.as_deref(), q.person.as_deref().filter(|p| !p.trim().is_empty())) {
        v.presence.register_person(b, p);
    }
    if q.all == Some(1) {
        return Json(v.presence.people()).into_response();
    }
    Json(v.presence.snapshot(q.beacon.as_deref())).into_response()
}

async fn register_presence(
    State(v): State<Arc<Voice>>,
    headers: HeaderMap,
    Json(req): Json<RegisterRequest>,
) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if let Some(upd) = v.presence.register_person(&req.beacon, &req.person) {
        if upd.room.is_some() {
            push_to_ha(v.clone(), upd);
        }
    }
    Json(v.presence.snapshot(Some(&req.beacon))).into_response()
}

async fn post_away(
    State(v): State<Arc<Voice>>,
    headers: HeaderMap,
    Json(req): Json<AwayRequest>,
) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let upd = v.presence.mark_away(&req.beacon);
    let changed = upd.changed;
    if changed {
        tracing::info!(beacon = %upd.beacon, person = ?upd.person, "presence: left home Wi-Fi -> away");
        push_to_ha(v, upd);
    }
    Json(json!({ "ok": true, "changed": changed })).into_response()
}

/// `POST /api/voice/presence/here {beacon, room}`: a person says which room
/// they are in. Corrects a wrong room right away; the stairs count restarts.
async fn post_here(State(v): State<Arc<Voice>>, headers: HeaderMap, Json(req): Json<HereRequest>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let Some(upd) = v.presence.set_room_at(&req.beacon, &req.room, Instant::now()) else {
        return (StatusCode::BAD_REQUEST, "room must be 1-60 characters").into_response();
    };
    let room = upd.room.clone();
    if upd.changed {
        tracing::info!(beacon = %upd.beacon, person = ?upd.person, room = ?upd.room, "presence: room set by hand");
        push_to_ha(v.clone(), upd);
    }
    Json(json!({ "ok": true, "room": room })).into_response()
}

/// `POST /api/voice/presence/forget {beacon}`: drop a phone from the list,
/// such as one from an old app install that will never be heard again.
async fn post_forget(State(v): State<Arc<Voice>>, headers: HeaderMap, Json(req): Json<ForgetRequest>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let removed = v.presence.forget(&req.beacon);
    if removed {
        tracing::info!(beacon = %norm_beacon(&req.beacon), "presence: phone forgotten");
    }
    Json(json!({ "ok": true, "removed": removed })).into_response()
}

/// `POST /api/voice/presence/name {beacon, name}`: rename a phone by hand.
/// The name sticks over the one the phone registers; an empty name hands
/// naming back to the phone.
async fn post_name(State(v): State<Arc<Voice>>, headers: HeaderMap, Json(req): Json<NameRequest>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if !v.presence.set_name(&req.beacon, &req.name) {
        return (StatusCode::BAD_REQUEST, "unknown phone, or name over 40 characters").into_response();
    }
    tracing::info!(beacon = %norm_beacon(&req.beacon), name = %req.name.trim(), "presence: phone renamed by hand");
    Json(json!({ "ok": true })).into_response()
}

/// `POST /api/voice/presence/motion {beacon, moving}`: the phone started or
/// stopped moving (`moving: null` when it can't tell). Sent only on changes (plus about once a minute while still
/// walking), so it costs a few tiny requests per walk between rooms.
async fn post_motion(
    State(v): State<Arc<Voice>>,
    headers: HeaderMap,
    Json(req): Json<MotionRequest>,
) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let now = Instant::now();
    if v.presence.set_motion_at(&req.beacon, req.moving, req.climb_m, now) {
        tracing::debug!(beacon = %norm_beacon(&req.beacon), moving = ?req.moving, climb_m = ?req.climb_m, "presence: motion");
    }
    if req.moving == Some(true) && v.presence.floors_stale(now) {
        // Mark first so a burst of reports starts one fetch, not many.
        v.presence.touch_floors(now);
        let v = v.clone();
        tokio::task::spawn_blocking(move || refresh_floors(&v));
    }
    Json(json!({ "ok": true, "moving": req.moving })).into_response()
}

async fn post_presence(
    State(v): State<Arc<Voice>>,
    headers: HeaderMap,
    Json(req): Json<PresenceReport>,
) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let room = req.room.trim().to_string();
    if room.is_empty() || room.len() > 60 {
        return (StatusCode::BAD_REQUEST, "room must be 1-60 characters").into_response();
    }
    let upd = v.presence.record_at(&req.beacon, &room, req.rssi, req.offset, Instant::now());
    let resp = json!({
        "ok": true,
        "beacon": upd.beacon,
        "person": upd.person,
        "room": upd.room,
        "changed": upd.changed,
        "scanners": upd.scanners,
    });
    if upd.changed {
        tracing::info!(
            beacon = %upd.beacon,
            person = ?upd.person,
            room = ?upd.room,
            ?upd.scanners,
            "presence: room changed"
        );
        push_to_ha(v, upd);
    }
    Json(resp).into_response()
}

/// `GET /api/voice/presence/events?beacon=...[&live=1]`: Server-Sent Events
/// for the open app. Sends the current snapshot at once and the new snapshot
/// whenever this phone's room changes. With `live=1` (the Rooms view) it also
/// sends a fresh one every [STREAM_REFRESH]; otherwise the stream stays quiet
/// apart from a tiny keep-alive comment. Each event's data is the same JSON as
/// `GET /api/voice/presence`.
async fn presence_events(
    State(v): State<Arc<Voice>>,
    headers: HeaderMap,
    Query(q): Query<PresenceQuery>,
) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let beacon = norm_beacon(q.beacon.as_deref().unwrap_or_default());
    if let Some(p) = q.person.as_deref().filter(|p| !p.trim().is_empty()) {
        v.presence.register_person(&beacon, p);
    }

    struct Stream {
        v: Arc<Voice>,
        rx: broadcast::Receiver<Value>,
        beacon: String,
        first: bool,
        tick: Option<tokio::time::Interval>,
    }
    let start = tokio::time::Instant::now() + STREAM_REFRESH;
    let st = Stream {
        rx: v.presence.events.subscribe(),
        v,
        beacon,
        first: true,
        tick: (q.live.unwrap_or(0) == 1).then(|| tokio::time::interval_at(start, STREAM_REFRESH)),
    };
    let event = |snap: Value| Ok::<_, Infallible>(Event::default().event("presence").data(snap.to_string()));
    let stream = futures_util::stream::unfold(st, move |mut st| async move {
        if st.first {
            st.first = false;
            let snap = st.v.presence.snapshot(Some(&st.beacon));
            return Some((event(snap), st));
        }
        loop {
            tokio::select! {
                got = st.rx.recv() => match got {
                    Ok(snap) if snap.get("beacon").and_then(Value::as_str) == Some(st.beacon.as_str()) => {
                        return Some((event(snap), st));
                    }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let snap = st.v.presence.snapshot(Some(&st.beacon));
                        return Some((event(snap), st));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                },
                _ = async {
                    match st.tick.as_mut() {
                        Some(t) => { t.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let snap = st.v.presence.snapshot(Some(&st.beacon));
                    return Some((event(snap), st));
                }
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(STREAM_KEEPALIVE)).into_response()
}

pub fn push_to_ha(v: Arc<Voice>, upd: Update) {
    v.presence.notify(&upd.beacon);
    let base_entity = v.presence.entity_id().to_string();
    tokio::task::spawn_blocking(move || {
        let state_str = upd.room.clone().unwrap_or_else(|| "away".to_string());
        let already_occupied = !upd.others_in_room.is_empty();
        if let Some(ref person) = upd.person {
            let person_entity = person_entity_id(person);
            let body = json!({
                "state": state_str,
                "attributes": {
                    "friendly_name": format!("{person} Room"),
                    "icon": "mdi:account-location",
                    "beacon": upd.beacon,
                    "room_already_occupied": already_occupied,
                    "others_in_room": upd.others_in_room,
                    "scanners": upd.scanners,
                }
            });
            if let Err(e) = v.ha("POST", &format!("/api/states/{person_entity}"), Some(&body)) {
                tracing::warn!("presence: HA {person_entity} update error: {e:#}");
            }
        }
        let house_body = json!({
            "state": state_str,
            "attributes": {
                "friendly_name": "Current Room",
                "icon": "mdi:floor-plan",
                "person": upd.person,
                "beacon": upd.beacon,
                "room_already_occupied": already_occupied,
                "others_in_room": upd.others_in_room,
                "scanners": upd.scanners,
                "occupants": upd.occupants,
            }
        });
        match v.ha("POST", &format!("/api/states/{base_entity}"), Some(&house_body)) {
            Ok((s, _)) if (200..300).contains(&s) => {}
            Ok((s, b)) => tracing::warn!(status = s, "presence: HA state update failed: {}", b.chars().take(200).collect::<String>()),
            Err(e) => tracing::warn!("presence: HA state update error: {e:#}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_changes_reach_open_streams_for_that_phone() {
        let p = Presence::new_for_test();
        let mut rx = p.events.subscribe();
        p.record_at("1111-2222", "Loft", -60.0, 0.0, Instant::now());
        p.notify("1111-2222");
        let snap = rx.try_recv().expect("an event");
        assert_eq!(snap["beacon"], "1111-2222");
        assert_eq!(snap["room"], "Loft");
        assert!(snap["scanners"]["Loft"]["fresh"].as_bool().unwrap());
    }

    #[test]
    fn picks_first_room_and_requires_hysteresis_plus_hold_to_switch() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();

        let u1 = p.record_at("7a3f-19b2", "Office", -58.0, 0.0, t0);
        assert_eq!(u1.room.as_deref(), Some("Office"));
        assert!(u1.changed);

        let u2 = p.record_at("7a3f-19b2", "Family Room", -56.0, 0.0, t0 + Duration::from_secs(1));
        assert_eq!(u2.room.as_deref(), Some("Office"));
        assert!(!u2.changed);

        let u3 = p.record_at("7a3f-19b2", "Family Room", -48.0, 0.0, t0 + Duration::from_secs(2));
        assert_eq!(u3.room.as_deref(), Some("Office"));
        assert!(!u3.changed);

        let u4 = p.record_at("7a3f-19b2", "Family Room", -48.0, 0.0, t0 + Duration::from_secs(5));
        assert_eq!(u4.room.as_deref(), Some("Family Room"));
        assert!(u4.changed);
    }

    #[test]
    fn tracks_multiple_family_members_independently() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        p.register_person("1111-2222", "Enoch");
        p.register_person("3333-4444", "Sarah");

        p.record_at("1111-2222", "Office", -54.0, 0.0, t0);
        let u_sarah = p.record_at("3333-4444", "Kitchen", -52.0, 0.0, t0);

        assert_eq!(p.room_for_at(Some("1111-2222"), t0).as_deref(), Some("Office"));
        assert_eq!(p.room_for_at(Some("3333-4444"), t0).as_deref(), Some("Kitchen"));
        assert_eq!(u_sarah.occupants.get("Enoch").map(String::as_str), Some("Office"));
        assert_eq!(u_sarah.occupants.get("Sarah").map(String::as_str), Some("Kitchen"));
        assert_eq!(person_entity_id("Enoch"), "sensor.homevoice_room_enoch");
    }

    #[test]
    fn entering_occupied_bedroom_flags_others_in_room_even_hours_later() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        p.register_person("1111-2222", "Enoch");
        p.register_person("3333-4444", "Sarah");

        // Sarah goes to bed at 10 PM; phone sits quiet on nightstand for 2 hours.
        let u_sarah = p.record_at("3333-4444", "Master Bedroom", -55.0, 0.0, t0);
        assert!(u_sarah.others_in_room.is_empty());

        // Enoch walks in 2 hours later: Sarah is still in Master Bedroom!
        let u_enoch = p.record_at("1111-2222", "Master Bedroom", -52.0, 0.0, t0 + Duration::from_secs(7200));
        assert_eq!(u_enoch.room.as_deref(), Some("Master Bedroom"));
        assert_eq!(u_enoch.others_in_room, vec!["Sarah".to_string()]);
    }

    #[test]
    fn home_assistant_person_leaving_home_clears_their_room() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        p.register_person("1111-2222", "Enoch");
        p.register_person("3333-4444", "Sarah");
        p.record_at("1111-2222", "Office", -54.0, 0.0, t0);
        p.record_at("3333-4444", "Kitchen", -52.0, 0.0, t0);

        // 2 minutes later: Sarah drove away (person.sarah == "not_home"), Enoch is still "home".
        let ha_states = json!([
            { "entity_id": "person.enoch", "state": "home", "attributes": { "friendly_name": "Enoch Carter" } },
            { "entity_id": "person.sarah", "state": "not_home", "attributes": { "friendly_name": "Sarah Carter" } }
        ]);
        let cleared = p.apply_ha_states(&ha_states, t0 + Duration::from_secs(120));
        assert_eq!(cleared.len(), 1);
        assert_eq!(cleared[0].person.as_deref(), Some("Sarah"));
        assert_eq!(p.room_for_at(Some("3333-4444"), t0 + Duration::from_secs(120)), None);
        assert_eq!(p.room_for_at(Some("1111-2222"), t0 + Duration::from_secs(120)).as_deref(), Some("Office"));
    }

    #[test]
    fn only_names_survive_a_restart_and_forget_removes_the_phone() {
        let path = std::env::temp_dir().join(format!("mh-beacons-{}.json", std::process::id()));
        // A file from before: names plus rooms.
        std::fs::write(&path, r#"{"names":{"1111-2222":"Enoch"},"rooms":{"1111-2222":"Office"}}"#).unwrap();
        let p = Presence::load("sensor.x".into(), path.clone());
        let v = p.people();
        assert_eq!(v["people"][0]["person"], "Enoch");
        assert!(v["people"][0]["room"].is_null(), "rooms are not restored");
        assert!(v["people"][0]["last_heard_s"].is_null());

        let t0 = Instant::now();
        p.register_person("3333-4444", "Old phone");
        p.record_at("3333-4444", "Loft", -60.0, 0.0, t0);
        p.register_person("1111-2222", "Enoch C");
        // A name set by hand sticks over the phone's own.
        assert!(p.set_name("1111-2222", "Dad"));
        p.register_person("1111-2222", "Pixel 9");
        assert!(!p.set_name("9999-0000", "Nobody"));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("rooms") && !saved.contains("Loft"), "only names are written: {saved}");

        let p = Presence::load("sensor.x".into(), path.clone());
        assert_eq!(p.people()["people"].as_array().unwrap().len(), 2);
        assert!(p.forget("3333-4444"));
        assert!(!p.forget("3333-4444"));
        assert!(p.people()["changes"].as_array().unwrap().iter().all(|c| c["beacon"] != "3333-4444"));

        let p = Presence::load("sensor.x".into(), path.clone());
        let v = p.people();
        assert_eq!(v["people"].as_array().unwrap().len(), 1);
        assert_eq!(v["people"][0]["person"], "Dad");
        assert_eq!(v["people"][0]["custom_name"], true);
        p.register_person("1111-2222", "Pixel 9");
        assert_eq!(p.people()["people"][0]["person"], "Dad");
        // Handing naming back: the phone's next registration wins again.
        assert!(p.set_name("1111-2222", ""));
        p.register_person("1111-2222", "Enoch");
        assert_eq!(p.people()["people"][0]["person"], "Enoch");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn people_lists_every_phone_with_its_scanners() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        p.register_person("1111-2222", "Enoch");
        p.record_at("1111-2222", "Office", -54.0, 0.0, t0);
        p.record_at("1111-2222", "Loft", -80.0, 0.0, t0);
        p.record_at("3333-4444", "Kitchen", -60.0, 0.0, t0);

        let v = p.people_at(t0 + Duration::from_secs(40));
        let people = v["people"].as_array().unwrap();
        assert_eq!(people.len(), 2);
        assert_eq!(people[0]["person"], "Enoch");
        assert_eq!(people[0]["room"], "Office");
        assert_eq!(people[0]["scanners"][0]["room"], "Office");
        assert_eq!(people[0]["scanners"][1]["room"], "Loft");
        assert_eq!(people[0]["scanners"][0]["fresh"], false);
        assert_eq!(people[0]["last_heard_s"], 40);
        assert!(people[1]["person"].is_null());
        assert_eq!(people[1]["room"], "Kitchen");

        let scanners = v["scanners"].as_array().unwrap();
        let rooms: Vec<&str> = scanners.iter().map(|s| s["room"].as_str().unwrap()).collect();
        assert_eq!(rooms, ["Kitchen", "Loft", "Office"]);
        assert_eq!(scanners[1]["person"], "Enoch");
        assert_eq!(scanners[1]["last_report_s"], 40);
        assert_eq!(scanners[1]["reports"], 1);

        // Newest first: Kitchen's phone arrived after Enoch reached the Office.
        let changes = v["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0]["to"], "Kitchen");
        assert_eq!(changes[1]["person"], "Enoch");
        assert!(changes[1]["from"].is_null());

        p.mark_away("1111-2222");
        let v = p.people_at(t0 + Duration::from_secs(41));
        assert_eq!(v["changes"][0]["from"], "Office");
        assert!(v["changes"][0]["to"].is_null());
    }

    #[test]
    fn still_phone_keeps_its_room_even_when_another_scanner_is_louder() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        let b = "1111-2222";
        p.record_at(b, "Family Room", -60.0, 0.0, t0);
        assert!(p.set_motion_at(b, Some(false), None, t0));
        // Loft is 10 dB louder for a long time, but the phone is sitting still.
        for s in 1..20 {
            let u = p.record_at(b, "Loft", -50.0, 0.0, t0 + Duration::from_secs(s));
            p.record_at(b, "Family Room", -60.0, 0.0, t0 + Duration::from_secs(s));
            assert_eq!(u.room.as_deref(), Some("Family Room"));
        }
        // Even when Family Room stops hearing it (until the override, 20 s on).
        let u = p.record_at(b, "Loft", -50.0, 0.0, t0 + Duration::from_secs(60));
        assert_eq!(u.room.as_deref(), Some("Family Room"));
        assert_eq!(p.people_at(t0 + Duration::from_secs(60))["people"][0]["motion"]["state"], "still");
        // The phone lost its step sensor permission: plain signal strength again.
        assert!(p.set_motion_at(b, None, None, t0 + Duration::from_secs(61)));
        p.record_at(b, "Loft", -50.0, 0.0, t0 + Duration::from_secs(62));
        let u = p.record_at(b, "Loft", -50.0, 0.0, t0 + Duration::from_secs(65));
        assert_eq!(u.room.as_deref(), Some("Loft"));
    }

    #[test]
    fn moving_phone_switches_as_fast_as_before() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        let b = "1111-2222";
        p.record_at(b, "Family Room", -60.0, 0.0, t0);
        p.set_motion_at(b, Some(false), None, t0);
        assert!(p.set_motion_at(b, Some(true), None, t0 + Duration::from_secs(10)));
        assert!(!p.set_motion_at(b, Some(true), None, t0 + Duration::from_secs(10)), "repeat is not a change");
        let u = p.record_at(b, "Loft", -45.0, 0.0, t0 + Duration::from_secs(11));
        assert_eq!(u.room.as_deref(), Some("Family Room"), "hold time still applies");
        let u = p.record_at(b, "Loft", -45.0, 0.0, t0 + Duration::from_secs(13));
        assert_eq!(u.room.as_deref(), Some("Loft"));
        assert!(u.changed);
    }

    #[test]
    fn lost_still_report_expires_moving() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        let b = "1111-2222";
        p.record_at(b, "Family Room", -60.0, 0.0, t0);
        p.set_motion_at(b, Some(true), None, t0);
        let later = t0 + MOVING_EXPIRES + Duration::from_secs(1);
        p.record_at(b, "Loft", -45.0, 0.0, later);
        let u = p.record_at(b, "Loft", -45.0, 0.0, later + Duration::from_secs(5));
        assert_eq!(u.room.as_deref(), Some("Family Room"));
    }

    #[test]
    fn still_phone_with_no_room_yet_still_gets_one() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        p.set_motion_at("1111-2222", Some(false), None, t0);
        let u = p.record_at("1111-2222", "Office", -60.0, 0.0, t0);
        assert_eq!(u.room.as_deref(), Some("Office"));
    }

    fn house(p: &Presence, now: Instant) {
        // No levels, as Home Assistant gives them.
        let floors = [("Loft", "top"), ("Master Bedroom", "top"), ("family room", "main"), ("Office", "basement")];
        p.set_floors(floors.iter().map(|(r, f)| (r.to_string(), FloorInfo { id: f.to_string(), level: None })).collect(), now);
    }

    #[test]
    fn walking_without_stairs_stays_on_the_same_floor() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        house(&p, t0);
        let b = "1111-2222";
        p.record_at(b, "Loft", -60.0, 0.0, t0);
        p.set_motion_at(b, Some(true), Some(0.0), t0);
        // Family Room (a floor down) is much louder, but the phone hasn't climbed.
        for s in 1..6 {
            let u = p.record_at(b, "Family Room", -45.0, 0.0, t0 + Duration::from_secs(s));
            assert_eq!(u.room.as_deref(), Some("Loft"));
        }
        // Master Bedroom is on the same floor, so it can win.
        p.record_at(b, "Master Bedroom", -50.0, 0.0, t0 + Duration::from_secs(6));
        let u = p.record_at(b, "Master Bedroom", -50.0, 0.0, t0 + Duration::from_secs(9));
        assert_eq!(u.room.as_deref(), Some("Master Bedroom"));
    }

    #[test]
    fn taking_the_stairs_allows_only_another_floor() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        house(&p, t0);
        let b = "1111-2222";
        p.record_at(b, "Loft", -55.0, 0.0, t0);
        p.set_motion_at(b, Some(true), Some(0.0), t0);
        // Down the stairs: about 3 m lower.
        p.set_motion_at(b, Some(true), Some(-3.1), t0 + Duration::from_secs(4));
        p.record_at(b, "Master Bedroom", -50.0, 0.0, t0 + Duration::from_secs(5));
        p.record_at(b, "Family Room", -52.0, 0.0, t0 + Duration::from_secs(5));
        let u = p.record_at(b, "Family Room", -52.0, 0.0, t0 + Duration::from_secs(8));
        assert_eq!(u.room.as_deref(), Some("Family Room"), "Master Bedroom is louder but upstairs");
        // Now on the main floor: walking on without stairs keeps it there.
        p.record_at(b, "Loft", -40.0, 0.0, t0 + Duration::from_secs(9));
        let u = p.record_at(b, "Loft", -40.0, 0.0, t0 + Duration::from_secs(12));
        assert_eq!(u.room.as_deref(), Some("Family Room"));
        let v = p.people_at(t0 + Duration::from_secs(12));
        assert_eq!(v["people"][0]["motion"]["climb_m"], -3.1);
        assert_eq!(v["floors"]["office"]["id"], "basement");
    }

    #[test]
    fn rooms_without_a_floor_or_phones_without_a_barometer_are_not_gated() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        house(&p, t0);
        p.record_at("1111-2222", "Loft", -60.0, 0.0, t0);
        p.set_motion_at("1111-2222", Some(true), None, t0);
        p.record_at("1111-2222", "Family Room", -45.0, 0.0, t0 + Duration::from_secs(1));
        let u = p.record_at("1111-2222", "Family Room", -45.0, 0.0, t0 + Duration::from_secs(4));
        assert_eq!(u.room.as_deref(), Some("Family Room"));

        p.record_at("3333-4444", "Loft", -60.0, 0.0, t0);
        p.set_motion_at("3333-4444", Some(true), Some(0.0), t0);
        p.record_at("3333-4444", "Garage", -45.0, 0.0, t0 + Duration::from_secs(1));
        let u = p.record_at("3333-4444", "Garage", -45.0, 0.0, t0 + Duration::from_secs(4));
        assert_eq!(u.room.as_deref(), Some("Garage"));
    }

    #[test]
    fn room_floors_env_parses() {
        let m = parse_room_floors(" Loft = 2 ,Office=basement,bad, =x").unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m["Loft"], FloorInfo { id: "2".into(), level: Some(2) });
        assert_eq!(m["Office"].level, None);
        assert!(parse_room_floors("").is_none());
    }

    #[test]
    fn known_levels_tell_up_from_down() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        p.set_floors(parse_room_floors("Loft=2,Master Bedroom=2,Family Room=1,Office=0").unwrap(), t0);
        let b = "1111-2222";
        p.record_at(b, "Family Room", -55.0, 0.0, t0);
        p.set_motion_at(b, Some(true), Some(0.0), t0);
        // Up the stairs: the basement Office can't be it, even if it is loudest.
        p.set_motion_at(b, Some(true), Some(3.0), t0 + Duration::from_secs(4));
        p.record_at(b, "Office", -45.0, 0.0, t0 + Duration::from_secs(5));
        let u = p.record_at(b, "Loft", -60.0, 0.0, t0 + Duration::from_secs(5));
        assert_eq!(u.room.as_deref(), Some("Loft"));
    }

    #[test]
    fn floors_come_from_arbitrators_home() {
        let home = json!({
            "floors": [{ "id": 1, "level": 0 }, { "id": 2, "level": 1 }],
            "rooms": [
                { "name": "Family Room", "floor_id": 1, "aliases": ["den"] },
                { "name": "Loft", "floor_id": 2, "aliases": [] },
                { "name": "Garage", "floor_id": null },
            ]
        });
        let m = floors_from_home(&home);
        assert_eq!(m.len(), 3);
        assert_eq!(m["den"], FloorInfo { id: "1".into(), level: Some(0) });
        assert_eq!(m["Loft"].level, Some(1));
    }

    #[test]
    fn a_wrong_room_corrects_itself_past_the_gates() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        p.set_floors(parse_room_floors("Loft=2,Family Room=1").unwrap(), t0);
        let b = "1111-2222";
        // Wrongly placed in the Loft while actually sitting in the Family Room.
        p.record_at(b, "Loft", -70.0, 0.0, t0);
        p.set_motion_at(b, Some(false), Some(0.0), t0);
        let mut room = None;
        for s in 1..=25 {
            let at = t0 + Duration::from_secs(s);
            p.record_at(b, "Loft", -85.0, 0.0, at);
            room = p.record_at(b, "Family Room", -55.0, 0.0, at).room;
            if s < 20 {
                assert_eq!(room.as_deref(), Some("Loft"), "not before {OVERRIDE_FOR:?} at {s}s");
            }
        }
        assert_eq!(room.as_deref(), Some("Family Room"));
    }

    #[test]
    fn im_here_sets_the_room_and_restarts_the_stairs_count() {
        let p = Presence::new_for_test();
        let t0 = Instant::now();
        p.set_floors(parse_room_floors("Loft=2,Master Bedroom=2,Family Room=1").unwrap(), t0);
        let b = "1111-2222";
        p.record_at(b, "Loft", -60.0, 0.0, t0);
        p.set_motion_at(b, Some(true), Some(0.0), t0);
        p.set_motion_at(b, Some(true), Some(-3.0), t0 + Duration::from_secs(3));
        let u = p.set_room_at(b, "Family Room", t0 + Duration::from_secs(4)).unwrap();
        assert!(u.changed);
        assert_eq!(u.room.as_deref(), Some("Family Room"));
        // Walking on with no more stairs: only Family Room's floor counts.
        p.record_at(b, "Master Bedroom", -50.0, 0.0, t0 + Duration::from_secs(5));
        let u = p.record_at(b, "Master Bedroom", -50.0, 0.0, t0 + Duration::from_secs(8));
        assert_eq!(u.room.as_deref(), Some("Family Room"));
        assert!(p.set_room_at(b, " ", t0).is_none());
        assert_eq!(p.people_at(t0 + Duration::from_secs(8))["changes"][0]["to"], "Family Room");
    }
}
