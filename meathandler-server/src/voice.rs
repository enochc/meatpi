//! Voice commands from the phone app: `POST /api/voice` with
//! `Authorization: Bearer $MH_VOICE_TOKEN` and a body of `{"text": "..."}`.
//!
//! The phone does speech-to-text and sends words, not audio. Then:
//!
//! 1. Memory ("remember that ..."), clock, sun and weather questions are
//!    answered directly (house.rs, weather.rs; sunset, sunrise and the
//!    forecast come from Home Assistant's sun.sun and weather entity).
//! 2. A phrase matcher handles "turn on/off <device name>" by itself, so the
//!    common commands never wait on the LLM.
//! 3. Home Assistant's own Assist (its built-in sentence matcher, never an AI
//!    agent) gets the next try: device commands and questions about the house
//!    ("is the porch light on", "what's the weather"). It either understands
//!    a sentence or says it can't, so it never makes things up.
//! 4. Anything else goes to llama-server on the EVK (`MH_LLM_URL`), which is
//!    held to a grammar listing the real Home Assistant entities and the
//!    actions each one supports, so the model cannot invent a device. Its
//!    spoken answers are only used where the answer rules allow (math, unit
//!    conversions, the house facts and small talk by default); other
//!    questions get "I don't know" rather than a guess. The rules are a JSON
//!    file (`MH_ANSWER_RULES`) that can be edited while running.
//! 5. The action becomes a Home Assistant service call (`MH_HA_URL`,
//!    `MH_HA_TOKEN`).
//!
//! The reply is JSON with a short `say` line for the phone to speak, and
//! `can_refresh` when the command looked like it was for a device that isn't
//! in the list; the phone then offers `POST /api/voice/refresh`, which reloads
//! the devices from Home Assistant.
//! Without `MH_HA_TOKEN` the route still works but only answers questions.
//!
//! The device list is read from Home Assistant once at startup (retrying until
//! it answers) and again only on a manual refresh.
//!
//! House facts, the clock and the command log are in house.rs: "remember
//! that ..." and simple clock questions are handled before the model, facts go
//! into the cached prompt, and every command is logged.
//!
//! With `MH_ARBITRATOR_URL` and `MH_ARBITRATOR_TOKEN` set, the pipeline above
//! runs in Home Arbitrator instead (arbitrator.rs): these routes still check
//! the phone's token and work out its room, then hand the request to
//! Arbitrator's `/v1/voice...` routes. MeatHandler then neither loads the
//! device list nor warms the LLM, so the two never fight over its cache.
//!
//! A background thread keeps the LLM warm. On a cold start the EVK takes
//! about 45 s to read the device list before it can answer, so the thread
//! sends one throwaway request whenever llama-server comes up (MeatHandler
//! start, EVK reboot, crash) and after a refresh changes the list. Real
//! commands then only read their own few words.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::arbitrator::Arbitrator;
use crate::house::{self, AnswerRulesFile, CommandLog, Facts};
use crate::weather;

/// Domains worth offering to the model. Everything else in Home Assistant
/// (sensors, updates, persons...) only makes the prompt longer.
const DOMAINS: [&str; 10] =
    ["light", "switch", "fan", "cover", "lock", "climate", "media_player", "scene", "script", "automation"];
/// How often to retry loading the device list while Home Assistant isn't answering.
const ENTITY_RETRY: Duration = Duration::from_secs(30);
/// How often it checks llama-server is up. Restarting llama-server takes at
/// least 6 s (5 s back-off plus loading), so a restart can't slip between checks.
const HEALTH_EVERY: Duration = Duration::from_secs(5);
/// How long a command handed to Arbitrator may take (a cold model is slow).
const VOICE_TIMEOUT: Duration = Duration::from_secs(120);

/// Send one of the phone's voice routes on to Arbitrator, if voice is handed
/// to it. None means MeatHandler handles it itself.
async fn to_arbitrator(v: &Arc<Voice>, method: &'static str, path: &'static str, body: Option<Vec<u8>>) -> Option<Response> {
    v.arbitrator.as_ref()?;
    let v = v.clone();
    Some(
        crate::arbitrator::forward(move || {
            let a = v.arbitrator.as_ref().expect("checked");
            let headers: &[(&str, &str)] = if body.is_some() { &[("Content-Type", "application/json")] } else { &[] };
            a.call(method, path, None, headers, body.as_deref(), VOICE_TIMEOUT)
        })
        .await,
    )
}

pub struct Voice {
    token: String,
    llm_url: String,
    ha_url: Option<String>,
    ha_token: Option<String>,
    entities: Mutex<Arc<Vec<Entity>>>,
    /// Bumped each time llama-server comes (back) up: its prompt cache is empty.
    llm_epoch: AtomicU64,
    /// (prompt fingerprint, epoch) the LLM's cache currently holds. Held
    /// while warming, so two warm-ups never run at once.
    warmed: Mutex<Option<(u64, u64)>>,
    facts: Facts,
    log: CommandLog,
    /** Try Home Assistant's Assist before the model (MH_HA_ASSIST, on unless "0"). */
    assist: bool,
    /** Which of the model's spoken answers to use (MH_ANSWER_RULES, see house.rs). */
    rules: AnswerRulesFile,
    /** BLE room presence from Pi scanners (see presence.rs). */
    pub(crate) presence: crate::presence::Presence,
    /** Home Arbitrator, when voice is handed to it (MH_ARBITRATOR_URL and MH_ARBITRATOR_TOKEN). */
    pub(crate) arbitrator: Option<Arbitrator>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entity {
    pub id: String,
    pub name: String,
}

impl Entity {
    fn domain(&self) -> &str {
        self.id.split('.').next().unwrap_or("")
    }
}

/// What the model (or the phrase matcher) decided to do.
#[derive(Debug, Clone, PartialEq)]
pub struct Intent {
    pub action: String,
    pub entity_id: String,
    pub value: Option<f64>,
    pub say: String,
}

impl Voice {
    pub fn from_env() -> Option<Self> {
        let token = std::env::var("MH_VOICE_TOKEN").ok().filter(|t| !t.trim().is_empty())?;
        // No default: the LLM's address lives only in the Pi's env file.
        let Some(llm_url) = std::env::var("MH_LLM_URL").ok().filter(|u| !u.trim().is_empty()) else {
            tracing::warn!("MH_VOICE_TOKEN is set but MH_LLM_URL is not; voice is off");
            return None;
        };
        // Reuse the proxy's upstream when no separate URL is given.
        let ha_url = std::env::var("MH_HA_URL")
            .ok()
            .or_else(|| std::env::var("MH_HA_UPSTREAM").ok().map(|u| format!("http://{u}")))
            .filter(|u| !u.trim().is_empty());
        let ha_token = std::env::var("MH_HA_TOKEN").ok().filter(|t| !t.trim().is_empty());
        if ha_token.is_none() {
            tracing::warn!("MH_HA_TOKEN not set, voice can answer questions but not control devices");
        }
        let arbitrator = Arbitrator::from_env().filter(|a| {
            if !a.has_token() {
                tracing::warn!("MH_ARBITRATOR_URL is set without MH_ARBITRATOR_TOKEN, voice stays in MeatHandler");
            }
            a.has_token()
        });
        match &arbitrator {
            Some(a) => tracing::info!(arbitrator = %a.url(), "voice commands on, handled by Arbitrator"),
            None => tracing::info!(%llm_url, ha = ?ha_url, "voice commands on"),
        }
        Some(Self {
            token: token.trim().to_string(),
            llm_url,
            ha_url,
            ha_token,
            entities: Mutex::new(Arc::new(Vec::new())),
            llm_epoch: AtomicU64::new(0),
            warmed: Mutex::new(None),
            facts: Facts::open(std::env::var("MH_FACTS_FILE").unwrap_or_else(|_| "house-facts.md".into()).into()),
            log: CommandLog::open(std::env::var("MH_VOICE_LOG").unwrap_or_else(|_| "voice-log.jsonl".into()).into()),
            assist: std::env::var("MH_HA_ASSIST").map_or(true, |v| v.trim() != "0"),
            rules: AnswerRulesFile::open(
                std::env::var("MH_ANSWER_RULES").unwrap_or_else(|_| "answer-rules.json".into()).into(),
            ),
            presence: crate::presence::Presence::from_env(),
            arbitrator,
        })
    }
}

/// The voice routes, plus the background thread that keeps the device list
/// fresh and the LLM warm.
pub fn router(voice: Voice) -> Router {
    let voice = Arc::new(voice);
    let bg = voice.clone();
    std::thread::Builder::new()
        .name("voice-warm".into())
        .spawn(move || keep_warm(&bg))
        .expect("spawn voice-warm thread");
    Router::new()
        .route("/api/voice", post(handle))
        .route("/api/voice/refresh", post(refresh))
        .route("/api/voice/rooms", get(get_rooms))
        .route("/api/voice/facts", get(get_facts).put(put_facts))
        .merge(crate::automations::routes())
        .merge(crate::presence::routes())
        .with_state(voice)
}

pub(crate) fn authorized(v: &Voice, headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .is_some_and(|t| t.trim() == v.token)
}

#[derive(Deserialize)]
struct VoiceRequest {
    text: String,
    /// The room the phone thinks it's in, if any.
    #[serde(default)]
    room: Option<String>,
    /// The phone's HomeVoice BLE beacon ID (e.g. "7a3f-19b2"), if any.
    #[serde(default)]
    beacon: Option<String>,
    /// Optional person name configured in the phone app.
    #[serde(default)]
    person: Option<String>,
}

async fn handle(State(v): State<Arc<Voice>>, headers: HeaderMap, Json(req): Json<VoiceRequest>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let text = req.text.trim().to_string();
    if text.is_empty() || text.len() > 500 {
        return (StatusCode::BAD_REQUEST, "text must be 1-500 characters").into_response();
    }
    if let (Some(b), Some(p)) = (req.beacon.as_deref(), req.person.as_deref().filter(|p| !p.trim().is_empty())) {
        v.presence.register_person(b, p);
    }
    // Everything below blocks (ureq), so run it off the async workers.
    // If the phone didn't send a room, look up that phone's BLE presence room.
    let room = req
        .room
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty() && r.len() <= 60)
        .or_else(|| v.presence.room_for(req.beacon.as_deref()));
    if v.arbitrator.is_some() {
        let body = json!({ "text": text, "room": room }).to_string();
        return crate::arbitrator::forward(move || {
            let a = v.arbitrator.as_ref().expect("checked");
            a.call("POST", "/v1/voice", None, &[("Content-Type", "application/json")], Some(body.as_bytes()), VOICE_TIMEOUT)
        })
        .await;
    }
    match tokio::task::spawn_blocking(move || run(&v, &text, room.as_deref())).await {
        Ok(body) => Json(body).into_response(),
        Err(e) => {
            tracing::error!("voice task failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "voice task failed").into_response()
        }
    }
}

/// `POST /api/voice/refresh`: reload the devices from Home Assistant now and,
/// if the list changed, warm the LLM with it before answering, so the retry
/// that usually follows is fast. Can take up to a minute when it warms.
async fn refresh(State(v): State<Arc<Voice>>, headers: HeaderMap) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if let Some(r) = to_arbitrator(&v, "POST", "/v1/voice/refresh", None).await {
        return r;
    }
    let result = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let diff = v.refresh_entities()?;
        let warmed = match v.ensure_warm() {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("voice: warm-up after refresh failed: {e:#}");
                false
            }
        };
        tracing::info!(devices = diff.count, added = ?diff.added, removed = ?diff.removed, warmed, "voice: devices refreshed");
        anyhow::Ok(json!({
            "ok": true,
            "devices": diff.count,
            "added": diff.added,
            "removed": diff.removed,
            "warmed": warmed,
            "ms": started.elapsed().as_millis() as u64,
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, format!("could not read devices from Home Assistant: {e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("refresh failed: {e}")).into_response(),
    }
}

/// `GET /api/voice/rooms`: Home Assistant's area names, so the phone app can
/// import its rooms straight from Home Assistant instead of typing each one.
async fn get_rooms(State(v): State<Arc<Voice>>, headers: HeaderMap) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if let Some(r) = to_arbitrator(&v, "GET", "/v1/voice/rooms", None).await {
        return r;
    }
    let result = tokio::task::spawn_blocking(move || v.fetch_areas()).await;
    match result {
        Ok(Ok(rooms)) => Json(json!({ "rooms": rooms })).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("{e:#}") }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("{e}") }))).into_response(),
    }
}

/// `GET /api/voice/facts`: the house facts file, for the app's editor.
async fn get_facts(State(v): State<Arc<Voice>>, headers: HeaderMap) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if let Some(r) = to_arbitrator(&v, "GET", "/v1/voice/facts", None).await {
        return r;
    }
    Json(json!({ "facts": v.facts.text(), "max_chars": house::MAX_FACTS_CHARS })).into_response()
}

#[derive(Deserialize)]
struct FactsRequest {
    facts: String,
}

/// `PUT /api/voice/facts`: replace the house facts. The background thread
/// notices the change and has the model read the new facts.
async fn put_facts(State(v): State<Arc<Voice>>, headers: HeaderMap, Json(req): Json<FactsRequest>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let body = json!({ "facts": req.facts }).to_string().into_bytes();
    if let Some(r) = to_arbitrator(&v, "PUT", "/v1/voice/facts", Some(body)).await {
        return r;
    }
    match v.facts.set(&req.facts) {
        Ok(()) => Json(json!({ "ok": true, "facts": v.facts.text() })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
    }
}

/// Run a command and log what came of it.
fn run(v: &Voice, heard: &str, room: Option<&str>) -> Value {
    let out = run_inner(v, heard, room);
    v.log.write(out.clone());
    out
}

/// A reply that didn't need a device or the model (memory, clock).
fn direct_reply(heard: &str, source: &str, ok: bool, say: String, started: Instant) -> Value {
    json!({
        "heard": heard, "room": null, "ok": ok, "say": say, "can_refresh": false,
        "source": source, "action": "answer", "entity_id": "", "value": null,
        "ms": started.elapsed().as_millis() as u64,
    })
}

fn run_inner(v: &Voice, heard: &str, room: Option<&str>) -> Value {
    let started = Instant::now();
    if let Some(cmd) = house::memory_command(heard) {
        let (ok, say) = v.facts.handle(&cmd);
        return direct_reply(heard, "memory", ok, say, started);
    }
    if let Some(say) = house::clock_answer(heard, house::now()) {
        return direct_reply(heard, "clock", true, say, started);
    }
    if let Some(q) = house::sun_question(heard) {
        // Never the model's guess: it doesn't know where the house is.
        let (ok, say) = match v.sun_state() {
            Ok(state) => match house::sun_answer(q, &state, &chrono::Local::now()) {
                Some(say) => (true, say),
                None => (false, "Home Assistant doesn't have the sun times.".to_string()),
            },
            Err(e) => {
                tracing::warn!("voice: sun.sun: {e:#}");
                (false, "I can't reach Home Assistant for the sun times right now.".to_string())
            }
        };
        return direct_reply(heard, "sun", ok, say, started);
    }
    if let Some(q) = weather::question(heard).filter(|_| !names_indoor_room(heard)) {
        let (ok, say) = match v.weather_answer(q) {
            Ok(say) => (true, say),
            Err(e) => {
                tracing::warn!("voice: weather: {e:#}");
                (false, format!("I couldn't get the forecast from Home Assistant: {e}"))
            }
        };
        return direct_reply(heard, "weather", ok, say, started);
    }
    let entities = v.entities();
    let facts = v.facts.text();
    // The phrase matcher only ever sees what was said: it matches whole
    // device names, and "in the office" would make it pick the light called
    // "Office" for "turn on the lamp". The model and the guards get the room.
    let (text, room_used) = with_room(heard, room, &entities);
    let text = text.as_str();
    let matched = match_phrase(heard, &entities);
    if matched.is_none() {
        if let Some(a) = v.ask_assist(text) {
            tracing::info!(text, kind = %a.kind, "voice: Home Assistant Assist handled it");
            return json!({
                "heard": heard, "room": room_used, "ok": a.ok, "say": a.say, "can_refresh": false,
                "source": "assist", "action": a.kind, "entity_id": "", "value": null,
                "ms": started.elapsed().as_millis() as u64,
            });
        }
        // A question the model can't be trusted with: don't spend 4 s on a guess.
        if is_question(text) {
            let rules = v.rules.get();
            let (allowed, why) = rules.decide(heard, &facts);
            if !allowed {
                let mut out = direct_reply(heard, "policy", true, rules.dont_know, started);
                out["gate"] = json!(why);
                return out;
            }
        }
    }
    let (intent, source) = match matched {
        Some(i) => (Ok(i), "matcher"),
        None => (ask_llm(v, text, &entities, &facts), "llm"),
    };
    let think_ms = started.elapsed().as_millis() as u64;
    let intent = match intent {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!("voice: llm failed: {e:#}");
            return json!({ "heard": heard, "ok": false, "say": "Sorry, the assistant isn't answering right now.",
                           "error": format!("{e:#}"), "ms": think_ms, "can_refresh": false });
        }
    };
    if source == "llm" {
        // That request read the current prompt, so the cache is warm now.
        v.mark_warm(&entities, &facts);
    }
    let mut intent = intent;
    let mut gate = Value::Null;
    if intent.action == "answer" {
        let rules = v.rules.get();
        let (allowed, why) = rules.decide(heard, &facts);
        if !allowed {
            tracing::info!(text, said = %intent.say, gate = %why, "voice: dropped the model's answer");
            intent.say = if is_question(text) {
                rules.dont_know
            } else {
                // A command it couldn't map to a device.
                "Sorry, I couldn't match that to a device.".into()
            };
        }
        gate = json!(why);
    }
    let out = carry_out(v, &intent, text, &entities);
    tracing::info!(text, source, action = %intent.action, entity = %intent.entity_id, ok = out.ok, think_ms, "voice");
    json!({
        "heard": heard,
        "room": room_used,
        "ok": out.ok,
        "say": out.say,
        "can_refresh": out.can_refresh,
        "source": source,
        "action": intent.action,
        "entity_id": intent.entity_id,
        "value": intent.value,
        "gate": gate,
        "ms": started.elapsed().as_millis() as u64,
    })
}

// ---------- Home Assistant ----------

impl Voice {
    /// The controllable devices. The background thread keeps this fresh, so
    /// commands don't wait on Home Assistant; only if it's still empty (Home
    /// Assistant was down at start) does a command try to load it.
    fn entities(&self) -> Arc<Vec<Entity>> {
        let list = self.entities.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if list.is_empty() {
            if let Err(e) = self.refresh_entities() {
                tracing::warn!("voice: could not list Home Assistant entities: {e:#}");
            }
            return self.entities.lock().unwrap_or_else(|p| p.into_inner()).clone();
        }
        list
    }

    /// Reload the devices from Home Assistant. An empty answer doesn't replace
    /// a good list (Home Assistant still starting up, or a bad token).
    pub(crate) fn refresh_entities(&self) -> anyhow::Result<EntityDiff> {
        if let Some(a) = &self.arbitrator {
            // Arbitrator owns the device list: have it re-read Home Assistant.
            let r = a.call("POST", "/v1/refresh", None, &[], None, Duration::from_secs(60))?;
            anyhow::ensure!(r.status == 200 || r.status == 409, "Arbitrator said {}", r.status);
            return Ok(EntityDiff { count: 0, added: Vec::new(), removed: Vec::new() });
        }
        let fresh = self.fetch_entities()?;
        let mut cur = self.entities.lock().unwrap_or_else(|p| p.into_inner());
        let diff = diff_entities(&cur, &fresh);
        if !fresh.is_empty() {
            *cur = Arc::new(fresh);
        }
        Ok(diff)
    }

    fn fetch_entities(&self) -> anyhow::Result<Vec<Entity>> {
        let (Some(url), Some(token)) = (&self.ha_url, &self.ha_token) else { return Ok(Vec::new()) };
        let states = ureq::get(&format!("{url}/api/states"))
            .timeout(Duration::from_secs(10))
            .set("Authorization", &format!("Bearer {token}"))
            .call()?
            .into_string()?;
        let states: Value = serde_json::from_str(&states)?;
        Ok(parse_states(&states))
    }

    /// Home Assistant's configured Areas (`Settings > Areas, labels & zones`).
    fn fetch_areas(&self) -> anyhow::Result<Vec<String>> {
        let tpl = json!({ "template": "{{ areas() | map('area_name') | reject('none') | list | tojson }}" });
        let (status, body) = self.ha("POST", "/api/template", Some(&tpl))?;
        if status != 200 {
            anyhow::bail!("Home Assistant said {status}");
        }
        let raw: Vec<String> = serde_json::from_str(body.trim())?;
        let mut out: Vec<String> = raw.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        out.sort_by_key(|s| s.to_lowercase());
        out.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        Ok(out)
    }

    /// Any Home Assistant REST call: (status, body). Unlike call_service, an
    /// error status is returned, not an Err, so callers can explain it.
    pub(crate) fn ha(&self, method: &str, path: &str, body: Option<&Value>) -> anyhow::Result<(u16, String)> {
        let (Some(url), Some(token)) = (&self.ha_url, &self.ha_token) else {
            anyhow::bail!("Home Assistant is not configured (MH_HA_URL, MH_HA_TOKEN)")
        };
        let req = ureq::request(method, &format!("{url}{path}"))
            .timeout(Duration::from_secs(15))
            .set("Authorization", &format!("Bearer {token}"));
        let res = match body {
            Some(b) => req.set("Content-Type", "application/json").send_string(&b.to_string()),
            None => req.call(),
        };
        match res {
            Ok(r) => Ok((r.status(), r.into_string()?)),
            Err(ureq::Error::Status(code, r)) => Ok((code, r.into_string().unwrap_or_default())),
            Err(e) => Err(e.into()),
        }
    }

    /// Home Assistant's sun.sun state.
    fn sun_state(&self) -> anyhow::Result<Value> {
        let (status, body) = self.ha("GET", "/api/states/sun.sun", None)?;
        if status != 200 {
            anyhow::bail!("Home Assistant said {status}");
        }
        Ok(serde_json::from_str(&body)?)
    }

    /// Answer a weather question from Home Assistant's weather entity and
    /// its forecast (weather.rs).
    fn weather_answer(&self, q: weather::Question) -> anyhow::Result<String> {
        let (status, body) = self.ha("GET", "/api/states", None)?;
        anyhow::ensure!(status == 200, "Home Assistant said {status}");
        let wanted = std::env::var("MH_WEATHER_ENTITY").ok().filter(|w| !w.trim().is_empty());
        let Some(state) = weather::pick_entity(&serde_json::from_str(&body)?, wanted.as_deref()) else {
            anyhow::bail!("there's no weather entity (add the Met.no integration)");
        };
        let id = state["entity_id"].as_str().unwrap_or_default().to_string();
        let forecast = |kind: &str| -> Vec<Value> {
            let req = json!({ "entity_id": id, "type": kind });
            match self.ha("POST", "/api/services/weather/get_forecasts?return_response", Some(&req)) {
                Ok((200, b)) => serde_json::from_str(&b).map(|r: Value| weather::forecast_list(&r, &id)).unwrap_or_default(),
                Ok((s, b)) => {
                    tracing::warn!(status = s, kind, "voice: get_forecasts: {}", b.chars().take(200).collect::<String>());
                    Vec::new()
                }
                Err(e) => {
                    tracing::warn!(kind, "voice: get_forecasts: {e:#}");
                    Vec::new()
                }
            }
        };
        let daily = forecast("daily");
        let hourly = if q.needs_hourly() { forecast("hourly") } else { Vec::new() };
        Ok(weather::answer(q, &state, &daily, &hourly, &chrono::Local::now()))
    }

    /// Hand the sentence to Home Assistant's built-in Assist. None when it's
    /// off, unreachable, or didn't understand (then the model tries).
    fn ask_assist(&self, text: &str) -> Option<AssistReply> {
        if !self.assist || self.ha_token.is_none() {
            return None;
        }
        let body = json!({ "text": text, "language": "en", "agent_id": "conversation.home_assistant" });
        match self.ha("POST", "/api/conversation/process", Some(&body)) {
            Ok((200, reply)) => parse_assist(&reply),
            Ok((status, reply)) => {
                tracing::warn!(status, "voice: Assist refused: {}", reply.chars().take(200).collect::<String>());
                None
            }
            Err(e) => {
                tracing::warn!("voice: Assist unreachable: {e:#}");
                None
            }
        }
    }

    fn call_service(&self, domain: &str, service: &str, data: &Value) -> anyhow::Result<()> {
        let (Some(url), Some(token)) = (&self.ha_url, &self.ha_token) else {
            anyhow::bail!("Home Assistant is not configured")
        };
        ureq::post(&format!("{url}/api/services/{domain}/{service}"))
            .timeout(Duration::from_secs(10))
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json")
            .send_string(&data.to_string())?;
        Ok(())
    }
}

/// What Home Assistant's Assist did with a sentence.
#[derive(Debug, PartialEq)]
pub struct AssistReply {
    pub ok: bool,
    pub say: String,
    /// action_done, query_answer or partial_action_done.
    pub kind: String,
}

/// Assist's answer, or None for an error (didn't understand, no such device),
/// which leaves the sentence to the model.
pub fn parse_assist(body: &str) -> Option<AssistReply> {
    let v: Value = serde_json::from_str(body).ok()?;
    let kind = v.pointer("/response/response_type")?.as_str()?;
    if !matches!(kind, "action_done" | "query_answer" | "partial_action_done") {
        return None;
    }
    let say = v.pointer("/response/speech/plain/speech").and_then(Value::as_str).unwrap_or("Done.").trim().to_string();
    Some(AssistReply { ok: kind != "partial_action_done", say, kind: kind.to_string() })
}

pub fn parse_states(states: &Value) -> Vec<Entity> {
    let mut out: Vec<Entity> = states
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let id = s.get("entity_id")?.as_str()?.to_string();
            let domain = id.split('.').next()?;
            if !DOMAINS.contains(&domain) {
                return None;
            }
            let name = s
                .pointer("/attributes/friendly_name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            Some(Entity { id, name })
        })
        .collect();
    // Stable order keeps the system prompt identical between requests, so
    // llama-server can reuse its cached prompt instead of re-reading it.
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The Home Assistant service for an intent: (domain, service, data).
/// `None` means there is nothing to call (a question, or nonsense).
pub fn service_for(i: &Intent, entities: &[Entity]) -> Option<(String, &'static str, Value)> {
    let e = entities.iter().find(|e| e.id == i.entity_id)?;
    let d = e.domain();
    let id = json!(e.id);
    let (domain, service, data) = match (i.action.as_str(), d) {
        ("turn_on", "lock") => ("lock", "lock", json!({ "entity_id": id })),
        ("turn_off", "lock") => ("lock", "unlock", json!({ "entity_id": id })),
        ("lock", "lock") => ("lock", "lock", json!({ "entity_id": id })),
        ("unlock", "lock") => ("lock", "unlock", json!({ "entity_id": id })),
        ("open", "cover") | ("turn_on", "cover") => ("cover", "open_cover", json!({ "entity_id": id })),
        ("close", "cover") | ("turn_off", "cover") => ("cover", "close_cover", json!({ "entity_id": id })),
        ("set_brightness", "light") => {
            let pct = i.value?.clamp(0.0, 100.0);
            ("light", "turn_on", json!({ "entity_id": id, "brightness_pct": pct }))
        }
        ("set_temperature", "climate") => ("climate", "set_temperature", json!({ "entity_id": id, "temperature": i.value? })),
        ("set_volume", "media_player") => {
            let level = (i.value? / 100.0).clamp(0.0, 1.0);
            ("media_player", "volume_set", json!({ "entity_id": id, "volume_level": level }))
        }
        ("turn_on", "scene") | ("turn_on", "script") => (d, "turn_on", json!({ "entity_id": id })),
        ("trigger", "automation") => ("automation", "trigger", json!({ "entity_id": id })),
        ("turn_on", _) => ("homeassistant", "turn_on", json!({ "entity_id": id })),
        ("turn_off", _) => ("homeassistant", "turn_off", json!({ "entity_id": id })),
        ("toggle", _) => ("homeassistant", "toggle", json!({ "entity_id": id })),
        _ => return None,
    };
    Some((domain.to_string(), service, data))
}

/// Short spoken confirmation, built here so the slow model only has to
/// produce the action, not a sentence.
fn confirmation(i: &Intent, name: &str) -> String {
    let v = i.value.map(|x| format!("{}", x.round() as i64)).unwrap_or_default();
    match i.action.as_str() {
        "turn_on" => format!("Turning on {name}."),
        "turn_off" => format!("Turning off {name}."),
        "toggle" => format!("Toggling {name}."),
        "trigger" => format!("Running {name}."),
        "set_brightness" => format!("Setting {name} to {v} percent."),
        "set_temperature" => format!("Setting {name} to {v} degrees."),
        "set_volume" => format!("Setting {name} volume to {v}."),
        "open" => format!("Opening {name}."),
        "close" => format!("Closing {name}."),
        "lock" => format!("Locking {name}."),
        "unlock" => format!("Unlocking {name}."),
        _ => "Okay.".into(),
    }
}

/// What came of a command. `can_refresh` means it looked like it was meant
/// for a device that isn't in the list, so reloading the list might help.
#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    pub say: String,
    pub can_refresh: bool,
}

fn outcome(ok: bool, say: impl Into<String>, can_refresh: bool) -> Outcome {
    Outcome { ok, say: say.into(), can_refresh }
}

fn carry_out(v: &Voice, i: &Intent, text: &str, entities: &[Entity]) -> Outcome {
    if let Some(o) = check(i, text, entities) {
        return o;
    }
    // check() returned None: the device exists and the action fits it.
    let name = entities.iter().find(|e| e.id == i.entity_id).map(|e| e.name.clone()).unwrap_or_default();
    let (domain, service, data) = service_for(i, entities).expect("checked");
    match v.call_service(&domain, service, &data) {
        Ok(()) => outcome(true, confirmation(i, &name), false),
        Err(e) => {
            tracing::warn!("voice: {domain}.{service} failed: {e:#}");
            outcome(false, format!("Home Assistant didn't accept that for {name}."), false)
        }
    }
}

/// Everything about an intent that can be decided without calling Home
/// Assistant. `None` means go ahead.
pub fn check(i: &Intent, text: &str, entities: &[Entity]) -> Option<Outcome> {
    if i.action == "answer" {
        let say = if i.say.trim().is_empty() { "I'm not sure." } else { i.say.trim() };
        // A spoken answer to something that wasn't a question usually means
        // the model couldn't find the device being asked for.
        return Some(outcome(true, say, !is_question(text)));
    }
    let Some(name) = entities.iter().find(|e| e.id == i.entity_id).map(|e| e.name.clone()) else {
        return Some(outcome(false, "I couldn't find that device.", true));
    };
    if !plausible(i, text, entities) {
        tracing::warn!(text, entity = %i.entity_id, "voice: model picked a device the words don't mention, not acting");
        return Some(outcome(false, "Sorry, I'm not sure which device you meant.", true));
    }
    if service_for(i, entities).is_none() {
        return Some(outcome(false, format!("I can't do that with {name}."), false));
    }
    None
}

/// What changed between two device lists.
#[derive(Debug, PartialEq)]
pub struct EntityDiff {
    pub count: usize,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

pub fn diff_entities(old: &[Entity], new: &[Entity]) -> EntityDiff {
    let names = |a: &[Entity], b: &[Entity]| -> Vec<String> {
        a.iter().filter(|e| !b.contains(e)).map(|e| e.name.clone()).collect()
    };
    EntityDiff { count: new.len(), added: names(new, old), removed: names(old, new) }
}

// ---------- Phrase matcher ----------

fn normalize(s: &str) -> String {
    let cleaned: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' { c } else { ' ' })
        .collect();
    format!(" {} ", cleaned.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// "turn off the kitchen lights" style commands, answered without the LLM.
/// Only fires when exactly one verb and one device name are clear; anything
/// fuzzier is left for the model.
pub fn match_phrase(text: &str, entities: &[Entity]) -> Option<Intent> {
    let t = normalize(text);
    if ![" turn ", " switch ", " shut "].iter().any(|v| t.contains(v)) {
        return None;
    }
    let action = match (t.contains(" on "), t.contains(" off ")) {
        (true, false) => "turn_on",
        (false, true) => "turn_off",
        _ => return None,
    };
    // Longest friendly name found in the sentence wins ("kitchen island
    // lights" over "kitchen"). A tie between two different devices is unclear.
    let mut best: Option<(&Entity, usize)> = None;
    let mut tie = false;
    // Automations only when the sentence says so: "turn off the arriving
    // home automation", never "turn off arriving home" by accident.
    let automations = t.contains(" automation") || t.contains(" routine");
    for e in entities
        .iter()
        .filter(|e| matches!(e.domain(), "light" | "switch" | "fan") || (automations && e.domain() == "automation"))
    {
        let n = normalize(&e.name);
        if n.trim().is_empty() || !t.contains(&n) {
            continue;
        }
        match best {
            Some((_, len)) if n.len() < len => {}
            Some((_, len)) if n.len() == len => tie = true,
            _ => {
                best = Some((e, n.len()));
                tie = false;
            }
        }
    }
    let (e, _) = best.filter(|_| !tie)?;
    Some(Intent { action: action.into(), entity_id: e.id.clone(), value: None, say: String::new() })
}

// ---------- Guards ----------
//
// A wrong guess on a light is a nuisance; on a thermostat or a lock it is a
// real problem. On Nov 30, 2026 an older build sent "what's the capital of
// France" to the living room thermostat. So two checks sit around the model.

/// Sentences that open like a question only ever get a spoken answer.
/// "Can you" / "could you" / "will you" open requests, not questions.
pub fn is_question(text: &str) -> bool {
    let t = normalize(text);
    let mut words = t.split_whitespace();
    let first = words.next().unwrap_or("");
    let second = words.next().unwrap_or("");
    const ASK: [&str; 16] = ["what", "whats", "who", "whos", "when", "where", "why", "how", "hows", "is", "are",
        "does", "do", "did", "which", "whose"];
    if matches!(first, "can" | "could" | "will" | "would") && second == "you" {
        return false;
    }
    ASK.contains(&first)
}

/// Add the phone's room to a command that doesn't name one: "turn on the
/// light" in the office becomes "turn on the light in the office", and the
/// room guard then keeps the model to devices there. Only when some device's
/// name or entity id has the room in it; otherwise the room is ignored rather
/// than blocking every command. Returns the text to use and the room used.
pub fn with_room(text: &str, room: Option<&str>, entities: &[Entity]) -> (String, Option<String>) {
    let Some(room) = room else { return (text.to_string(), None) };
    let t = normalize(text);
    if ROOMS.iter().any(|r| t.contains(&format!(" {r} ")) || t.contains(&format!(" {r}s "))) {
        return (text.to_string(), None); // the sentence already says where
    }
    // "Living Room" -> ["living"]; "room" itself says nothing.
    let room_words: Vec<String> = normalize(room)
        .split_whitespace()
        .filter(|w| *w != "room" && w.len() >= 3)
        .map(str::to_string)
        .collect();
    if room_words.is_empty() {
        return (text.to_string(), None);
    }
    let in_room = |e: &Entity| {
        let device = normalize(&format!("{} {}", e.name, e.id.replace(['.', '_'], " ")));
        let words: Vec<&str> = device.split_whitespace().collect();
        room_words.iter().all(|r| words.iter().any(|w| close_enough(r, w)))
    };
    if !entities.iter().any(in_room) {
        return (text.to_string(), None);
    }
    let trimmed = text.trim().trim_end_matches(['.', '!', '?']);
    (format!("{trimmed} in the {}", room.trim().to_lowercase()), Some(room.trim().to_string()))
}

/// "How warm is the loft" is about the thermostat, not the weather. Outdoor
/// places ("will it rain on the patio") still count as weather.
fn names_indoor_room(text: &str) -> bool {
    const OUTDOORS: [&str; 11] =
        ["outside", "outdoor", "yard", "backyard", "frontyard", "garden", "patio", "deck", "driveway", "porch", "pool"];
    let t = normalize(text);
    ROOMS.iter().filter(|r| !OUTDOORS.contains(r)).any(|r| t.contains(&format!(" {r} ")) || t.contains(&format!(" {r}s ")))
}

/// Rooms and places people name when they mean a device there.
const ROOMS: [&str; 40] = [
    "kitchen", "bedroom", "bathroom", "office", "garage", "porch", "patio", "deck", "yard", "backyard",
    "frontyard", "garden", "driveway", "living", "dining", "family", "basement", "attic", "loft", "hallway",
    "hall", "den", "study", "nursery", "guest", "master", "laundry", "pantry", "closet", "foyer",
    "entry", "entryway", "mudroom", "theater", "media", "pool", "upstairs", "downstairs", "outdoor", "outside",
];

/// If the sentence names a room, the device has to be in it. A small model
/// asked for a device that isn't in its list picks the nearest one instead of
/// saying so: on Nov 30, 2026 "turn on the garage lights", with no garage
/// lights in the list, set the kitchen lights to 100%.
///
/// Device names come from people typing in Composer, so a near miss counts:
/// "porch" matches "Pourch" (one letter off), and longer words may be two off.
pub fn room_matches(text: &str, e: &Entity) -> bool {
    let t = normalize(text);
    let device = normalize(&format!("{} {}", e.name, e.id.replace(['.', '_'], " ")));
    let words: Vec<&str> = device.split_whitespace().collect();
    ROOMS
        .iter()
        .filter(|r| t.contains(&format!(" {r} ")) || t.contains(&format!(" {r}s ")))
        .all(|r| words.iter().any(|w| close_enough(r, w)))
}

/// Same word, allowing a typo: one edit for words of 4+ letters, two for 7+.
/// A plural or other ending on the device's word is fine ("bedrooms").
fn close_enough(want: &str, word: &str) -> bool {
    if word.starts_with(want) {
        return true;
    }
    let allowed = match want.len() {
        0..=3 => 0,
        4..=6 => 1,
        _ => 2,
    };
    // Compare against the word cut to about the same length, so endings
    // like "s" or "lights" in "porchlights" don't count against it.
    let cut: String = word.chars().take(want.chars().count() + allowed).collect();
    edit_distance(want, word) <= allowed || edit_distance(want, &cut) <= allowed
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Whether to act on the model's pick. The device has to be in any room the
/// sentence names; for thermostats, locks and covers the sentence also has to
/// say something that points at that kind of device, or a word from its name.
pub fn plausible(i: &Intent, text: &str, entities: &[Entity]) -> bool {
    let Some(e) = entities.iter().find(|e| e.id == i.entity_id) else { return false };
    if !room_matches(text, e) {
        return false;
    }
    let hints: &[&str] = match e.domain() {
        "climate" => &["temp", "warm", "cool", "cold", "hot", "heat", "degree", "thermostat", "air", "chilly", "freezing"],
        "lock" => &["lock", "door", "deadbolt"],
        "cover" => &["open", "close", "shut", "garage", "shade", "blind", "curtain", "door"],
        // Only when asked for by that word: "I'm home" must not run "Arriving home".
        "automation" => {
            let t = normalize(text);
            return t.contains(" automation") || t.contains(" routine");
        }
        _ => return true,
    };
    let t = normalize(text);
    if hints.iter().any(|h| t.contains(h)) {
        return true;
    }
    normalize(&e.name).split_whitespace().filter(|w| w.len() >= 4).any(|w| t.contains(&format!(" {w}")))
}

// ---------- LLM ----------
//
// The model answers with one short line, held to a grammar built from the
// device list:
//
//   light.kitchen set_brightness 30
//   lock.front_door lock
//   say: Paris is the capital of France.
//
// The EVK generates only a few tokens a second, so every token counts: this
// is about a third of the equivalent JSON. The grammar also only offers each
// device the actions that make sense for it, so the model cannot set the
// volume of a light or open a thermostat.

/// Actions per domain. A trailing space means the action takes a number.
fn actions_for(domain: &str) -> &'static [&'static str] {
    match domain {
        "light" => &["turn_on", "turn_off", "toggle", "set_brightness "],
        "switch" | "fan" => &["turn_on", "turn_off", "toggle"],
        "cover" => &["open", "close"],
        "lock" => &["lock", "unlock"],
        "climate" => &["set_temperature ", "turn_on", "turn_off"],
        "media_player" => &["turn_on", "turn_off", "set_volume "],
        "scene" | "script" => &["turn_on"],
        "automation" => &["turn_on", "turn_off", "trigger"],
        _ => &[],
    }
}

fn gbnf_lit(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn grammar(entities: &[Entity], answer_only: bool) -> String {
    if answer_only {
        return "root ::= ans\nans ::= \"say: \" [^\\n]{1,160}\n".into();
    }
    let mut domains: Vec<&str> = entities.iter().map(|e| e.domain()).filter(|d| !actions_for(d).is_empty()).collect();
    domains.dedup();
    let mut g = String::from("root ::= ");
    let mut alts: Vec<String> = domains.iter().map(|d| format!("dev-{}", d.replace('_', "-"))).collect();
    alts.push("ans".into());
    g.push_str(&alts.join(" | "));
    g.push_str("\nans ::= \"say: \" [^\\n]{1,160}\nnum ::= [0-9]{1,3}\n");
    for d in domains {
        let ents: Vec<String> = entities.iter().filter(|e| e.domain() == d).map(|e| gbnf_lit(&e.id)).collect();
        let acts: Vec<String> = actions_for(d)
            .iter()
            .map(|a| if a.ends_with(' ') { format!("{} num", gbnf_lit(a)) } else { gbnf_lit(a) })
            .collect();
        g.push_str(&format!("dev-{} ::= ({}) \" \" ({})\n", d.replace('_', "-"), ents.join(" | "), acts.join(" | ")));
    }
    g
}

/// Turn the model's line back into an intent.
pub fn parse_line(line: &str) -> Option<Intent> {
    let line = line.trim();
    if let Some(say) = line.strip_prefix("say:") {
        return Some(Intent { action: "answer".into(), entity_id: String::new(), value: None, say: say.trim().into() });
    }
    let mut parts = line.split_whitespace();
    let entity_id = parts.next()?.to_string();
    let action = parts.next()?.to_string();
    let value = parts.next().and_then(|v| v.parse().ok());
    Some(Intent { action, entity_id, value, say: String::new() })
}

pub fn system_prompt(entities: &[Entity], facts: &str) -> String {
    let mut p = String::from(
        "You control a smart home. Reply with exactly one line.\n\
         For a device command: <entity_id> <action> [number]\n\
         For anything else (a question, a greeting, small talk, or no matching device): say: <one short sentence>\n\
         Numbers: brightness and volume 0-100, temperature in degrees F.\n\
         The earlier example turns use made-up devices; only use the devices listed here.\n",
    );
    // Facts sit here, in the part llama-server caches: free per command.
    let facts: Vec<&str> = house::fact_lines(facts).collect();
    if !facts.is_empty() {
        p.push_str("House facts (use them to answer questions):\n");
        for f in facts {
            p.push_str("- ");
            p.push_str(f);
            p.push('\n');
        }
    }
    p.push_str("Devices:\n");
    if entities.is_empty() {
        p.push_str("(none available)\n");
    }
    for e in entities {
        p.push_str(&format!("{} = {}\n", e.id, e.name));
    }
    p
}

/// Worked examples, sent as earlier chat turns. A 1.5B model follows these far
/// better than examples written into the system prompt: on the EVK it stopped
/// sending questions to the thermostat. They sit before the user's words, so
/// llama-server's prompt cache covers them too.
const EXAMPLES: [(&str, &str); 8] = [
    ("turn off the bedroom lamp", "light.bedroom_lamp turn_off"),
    ("what's the weather like", "say: Sorry, I can't check the weather yet."),
    ("dim the hallway to 40", "light.hallway set_brightness 40"),
    ("tell me a joke", "say: Why did the light bulb fail school? It wasn't very bright."),
    ("open the shed", "cover.shed_door open"),
    ("good morning", "say: Good morning!"),
    ("make it 70 upstairs", "climate.upstairs set_temperature 70"),
    ("how are you", "say: Doing great, thanks for asking."),
];

pub fn messages(entities: &[Entity], facts: &str, text: &str) -> Vec<Value> {
    let mut m = vec![json!({ "role": "system", "content": system_prompt(entities, facts) })];
    for (user, reply) in EXAMPLES {
        m.push(json!({ "role": "user", "content": user }));
        m.push(json!({ "role": "assistant", "content": reply }));
    }
    // The time goes last, after everything llama-server caches, and only
    // when the sentence is about time: it changes every minute.
    let last = if house::needs_clock(text) {
        format!("(It is now {}.) {text}", house::now_phrase(house::now()))
    } else {
        text.to_string()
    };
    m.push(json!({ "role": "user", "content": last }));
    m
}

fn llm_body(entities: &[Entity], facts: &str, text: &str, max_tokens: u32) -> Value {
    json!({
        "messages": messages(entities, facts, text),
        "temperature": 0,
        "max_tokens": max_tokens,
        "cache_prompt": true,
        "grammar": grammar(entities, is_question(text)),
    })
}

/// Identifies the prompt the LLM has to read: same devices and facts, same prompt.
pub fn fingerprint(entities: &[Entity], facts: &str) -> u64 {
    let mut h = DefaultHasher::new();
    system_prompt(entities, facts).hash(&mut h);
    grammar(entities, false).hash(&mut h);
    h.finish()
}

impl Voice {
    fn llm_healthy(&self) -> bool {
        ureq::get(&format!("{}/health", self.llm_url)).timeout(Duration::from_secs(3)).call().is_ok()
    }

    /// Note that the LLM has read the prompt for `entities` (a real command just did).
    fn mark_warm(&self, entities: &[Entity], facts: &str) {
        if let Ok(mut w) = self.warmed.try_lock() {
            *w = Some((fingerprint(entities, facts), self.llm_epoch.load(Ordering::SeqCst)));
        }
    }

    /// Make sure llama-server's cache holds the current prompt, by sending a
    /// one-token request that reads it. Returns whether it had to warm.
    fn ensure_warm(&self) -> anyhow::Result<bool> {
        let entities = self.entities.lock().unwrap_or_else(|p| p.into_inner()).clone();
        // Re-reads the facts file if it changed, so edits trigger a warm-up.
        let facts = self.facts.text();
        let want = (fingerprint(&entities, &facts), self.llm_epoch.load(Ordering::SeqCst));
        let mut warmed = self.warmed.lock().unwrap_or_else(|p| p.into_inner());
        if *warmed == Some(want) {
            return Ok(false);
        }
        let started = Instant::now();
        // Same system prompt, examples and grammar as a real command; only the
        // last few words differ, and those are re-read every time anyway.
        ureq::post(&format!("{}/v1/chat/completions", self.llm_url))
            .timeout(Duration::from_secs(180))
            .set("Content-Type", "application/json")
            .send_string(&llm_body(&entities, &facts, "turn on the lights", 1).to_string())?
            .into_string()?;
        *warmed = Some(want);
        tracing::info!(devices = entities.len(), secs = started.elapsed().as_secs(), "voice: LLM warmed");
        Ok(true)
    }
}

/// Background loop: load the devices once, keep the LLM warm, and check Home
/// Assistant `person.*` away states for quiet room-presence beacons.
fn keep_warm(v: &Arc<Voice>) {
    let mut last_try: Option<Instant> = None;
    let mut last_person_check: Option<Instant> = None;
    let mut was_up = false;
    loop {
        if v.arbitrator.is_some() {
            // Arbitrator has the devices and warms the LLM; only presence is left here.
            if last_person_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(30)) {
                crate::presence::sync_away_with_ha(v);
                last_person_check = Some(Instant::now());
            }
            std::thread::sleep(HEALTH_EVERY);
            continue;
        }
        let have_devices = !v.entities.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
        if !have_devices && last_try.is_none_or(|t| t.elapsed() >= ENTITY_RETRY) {
            match v.refresh_entities() {
                Ok(d) if d.count > 0 => tracing::info!(devices = d.count, "voice: device list loaded"),
                Ok(_) => tracing::warn!("voice: Home Assistant listed no devices, retrying in 30 s"),
                Err(e) => tracing::warn!("voice: could not list Home Assistant entities, retrying in 30 s: {e:#}"),
            }
            last_try = Some(Instant::now());
        }
        if last_person_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(30)) {
            crate::presence::sync_away_with_ha(v);
            last_person_check = Some(Instant::now());
        }
        let up = v.llm_healthy();
        if up && !was_up {
            v.llm_epoch.fetch_add(1, Ordering::SeqCst);
            tracing::info!("voice: LLM is up");
        } else if !up && was_up {
            tracing::warn!("voice: LLM stopped answering");
        }
        was_up = up;
        if up {
            if let Err(e) = v.ensure_warm() {
                tracing::warn!("voice: warm-up failed: {e:#}");
            }
        }
        std::thread::sleep(HEALTH_EVERY);
    }
}

fn ask_llm(v: &Voice, text: &str, entities: &[Entity], facts: &str) -> anyhow::Result<Intent> {
    let body = llm_body(entities, facts, text, 48);
    // ureq is built without its json feature here, so (de)serialize by hand.
    let reply = ureq::post(&format!("{}/v1/chat/completions", v.llm_url))
        .timeout(Duration::from_secs(90))
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())?
        .into_string()?;
    let reply: Value = serde_json::from_str(&reply)?;
    let content = reply
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("no message in llm reply"))?;
    parse_line(content).ok_or_else(|| anyhow::anyhow!("unreadable llm reply: {content:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn house() -> Vec<Entity> {
        parse_states(&json!([
            { "entity_id": "light.kitchen", "attributes": { "friendly_name": "Kitchen Lights" } },
            { "entity_id": "light.kitchen_island", "attributes": { "friendly_name": "Kitchen Island Lights" } },
            { "entity_id": "switch.porch", "attributes": { "friendly_name": "Porch Light" } },
            { "entity_id": "lock.front_door", "attributes": { "friendly_name": "Front Door" } },
            { "entity_id": "climate.upstairs", "attributes": { "friendly_name": "Upstairs Thermostat" } },
            { "entity_id": "sensor.outside_temp", "attributes": { "friendly_name": "Outside" } }
        ]))
    }

    #[test]
    fn keeps_only_controllable_domains_sorted() {
        let ids: Vec<_> = house().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, ["climate.upstairs", "light.kitchen", "light.kitchen_island", "lock.front_door", "switch.porch"]);
    }

    #[test]
    fn matcher_handles_plain_commands() {
        let h = house();
        let i = match_phrase("Turn off the kitchen lights.", &h).unwrap();
        assert_eq!((i.action.as_str(), i.entity_id.as_str()), ("turn_off", "light.kitchen"));
        let i = match_phrase("turn the kitchen island lights on", &h).unwrap();
        assert_eq!((i.action.as_str(), i.entity_id.as_str()), ("turn_on", "light.kitchen_island"));
        let i = match_phrase("switch on porch light", &h).unwrap();
        assert_eq!(i.entity_id, "switch.porch");
        // Not for the matcher: no clear verb, or a device it shouldn't guess at.
        assert!(match_phrase("it's dark in the kitchen", &h).is_none());
        assert!(match_phrase("turn on the front door", &h).is_none());
        assert!(match_phrase("turn on and off the porch light", &h).is_none());
    }

    #[test]
    fn intents_map_to_services() {
        let h = house();
        let it = |a: &str, e: &str, v: Option<f64>| Intent { action: a.into(), entity_id: e.into(), value: v, say: String::new() };
        let (d, s, data) = service_for(&it("set_brightness", "light.kitchen", Some(140.0)), &h).unwrap();
        assert_eq!((d.as_str(), s), ("light", "turn_on"));
        assert_eq!(data["brightness_pct"], 100.0);
        assert_eq!(service_for(&it("unlock", "lock.front_door", None), &h).unwrap().1, "unlock");
        assert_eq!(service_for(&it("turn_off", "switch.porch", None), &h).unwrap().0, "homeassistant");
        assert_eq!(service_for(&it("set_temperature", "climate.upstairs", Some(70.0)), &h).unwrap().1, "set_temperature");
        // Wrong pairings and unknown devices do nothing.
        assert!(service_for(&it("set_brightness", "lock.front_door", Some(50.0)), &h).is_none());
        assert!(service_for(&it("turn_on", "light.garage", None), &h).is_none());
        assert!(service_for(&it("set_brightness", "light.kitchen", None), &h).is_none());
    }

    #[test]
    fn grammar_offers_each_device_only_its_actions() {
        let g = grammar(&house(), false);
        assert!(g.contains(r#"dev-light ::= ("light.kitchen" | "light.kitchen_island") " " ("turn_on" | "turn_off" | "toggle" | "set_brightness " num)"#), "{g}");
        assert!(g.contains(r#"dev-lock ::= ("lock.front_door") " " ("lock" | "unlock")"#), "{g}");
        assert!(g.starts_with("root ::= dev-climate | dev-light | dev-lock | dev-switch | ans\n"), "{g}");
        assert!(system_prompt(&house(), "").contains("lock.front_door = Front Door"));
        let m = messages(&house(), "", "hi");
        assert_eq!(m.len(), 2 + 2 * EXAMPLES.len());
        assert_eq!(m.last().unwrap()["content"], "hi");
    }

    #[test]
    fn questions_only_get_answers() {
        assert!(is_question("What's the capital of France?"));
        assert!(is_question("is the porch light on"));
        assert!(!is_question("can you turn on the porch light"));
        assert!(!is_question("turn off the kitchen lights"));
        assert!(!is_question("it's too dark in here"));
        assert_eq!(grammar(&house(), true), "root ::= ans\nans ::= \"say: \" [^\\n]{1,160}\n");
    }

    #[test]
    fn thermostat_and_lock_need_a_matching_word() {
        let h = house();
        let it = |a: &str, e: &str| Intent { action: a.into(), entity_id: e.into(), value: Some(72.0), say: String::new() };
        // The Nov 30 mistake: a question routed to the thermostat.
        assert!(!plausible(&it("set_temperature", "climate.upstairs"), "what's the capital of France", &h));
        assert!(plausible(&it("set_temperature", "climate.upstairs"), "make it warmer", &h));
        assert!(plausible(&it("set_temperature", "climate.upstairs"), "set upstairs to 70", &h));
        assert!(!plausible(&it("unlock", "lock.front_door"), "I'm home", &h));
        assert!(plausible(&it("unlock", "lock.front_door"), "unlock the front door", &h));
        // Lights are not second-guessed.
        assert!(plausible(&it("turn_on", "light.kitchen"), "it's dark", &h));
    }

    #[test]
    fn a_named_room_has_to_match_the_device() {
        let h = house();
        let kitchen = h.iter().find(|e| e.id == "light.kitchen").unwrap();
        let porch = h.iter().find(|e| e.id == "switch.porch").unwrap();
        // The Nov 30 mistake: garage lights asked for, kitchen lights picked.
        assert!(!room_matches("turn on the garage lights", kitchen));
        assert!(room_matches("turn on the kitchen lights", kitchen));
        assert!(room_matches("it's too dark in here", kitchen));
        assert!(room_matches("porch light off", porch));
        assert!(!room_matches("turn off the kitchen and porch lights", porch));
        // A typo in the device's name still matches (the real porch light is "Pourch Lights").
        let pourch = Entity {
            id: "light.outdoor_plug_in_outlet_switch_pourch_lights".into(),
            name: "Outdoor Plug-In Outlet Switch Pourch Lights".into(),
        };
        assert!(room_matches("turn on the porch lights", &pourch));
        assert!(room_matches("bedroom lamp on", &Entity { id: "light.x".into(), name: "Master Bedrom Lamp".into() }));
        // But a different room is still a different room.
        assert!(!room_matches("turn on the garage lights", &pourch));
        assert!(!room_matches("den lights on", &Entity { id: "light.x".into(), name: "Kitchen Lights".into() }));
        // Rooms that are spelled alike stay apart.
        let named = |n: &str| Entity { id: "light.x".into(), name: n.into() };
        assert!(!room_matches("bedroom light", &named("Bathroom Light")));
        assert!(!room_matches("garage light", &named("Garden Light")));
        assert!(!room_matches("living room lamp", &named("Dining Room Lamp")));
        // Room in the entity id counts too (light.office_color_lamp is "Color lamp").
        let lamp = Entity { id: "light.office_color_lamp".into(), name: "Color lamp".into() };
        assert!(room_matches("dim the office lamp", &lamp));
        let it = Intent { action: "turn_on".into(), entity_id: "light.kitchen".into(), value: None, say: String::new() };
        let o = check(&it, "turn on the garage lights", &h).unwrap();
        assert!(!o.ok && o.can_refresh);
    }

    #[test]
    fn the_phones_room_fills_in_when_the_sentence_names_none() {
        let mut h = house();
        h.push(Entity { id: "light.office_color_lamp".into(), name: "Color lamp".into() });
        let (t, r) = with_room("Turn on the light.", Some("Kitchen"), &h);
        assert_eq!((t.as_str(), r.as_deref()), ("Turn on the light in the kitchen", Some("Kitchen")));
        // Room found through the entity id.
        assert_eq!(with_room("dim the lamp", Some("Office"), &h).1.as_deref(), Some("Office"));
        // The sentence's own room wins.
        assert_eq!(with_room("turn on the porch light", Some("Kitchen"), &h).0, "turn on the porch light");
        // A room with no devices, or none at all, changes nothing.
        assert_eq!(with_room("turn on the light", Some("Garage"), &h), ("turn on the light".into(), None));
        assert_eq!(with_room("turn on the light", None, &h), ("turn on the light".into(), None));
        // With the room added, the guard keeps the model to that room.
        let (t, _) = with_room("turn on the light", Some("Kitchen"), &h);
        let porch = Intent { action: "turn_on".into(), entity_id: "switch.porch".into(), value: None, say: String::new() };
        assert!(check(&porch, &t, &h).is_some_and(|o| !o.ok));
    }

    #[test]
    fn refresh_is_offered_when_the_device_seems_missing() {
        let h = house();
        let it = |a: &str, e: &str| Intent { action: a.into(), entity_id: e.into(), value: None, say: "Sorry.".into() };
        // The model answered a command instead of acting: maybe a new device.
        assert!(check(&it("answer", ""), "turn on the garage lights", &h).unwrap().can_refresh);
        // A plain question answered is just an answer.
        assert!(!check(&it("answer", ""), "what's the capital of France", &h).unwrap().can_refresh);
        // Unknown device, or a guard that stopped a guess.
        assert!(check(&it("turn_on", "light.garage"), "turn on the garage", &h).unwrap().can_refresh);
        assert!(check(&it("unlock", "lock.front_door"), "I'm home", &h).unwrap().can_refresh);
        // Known device, impossible action: reloading won't help.
        let o = check(&it("set_brightness", "lock.front_door"), "dim the front door lock", &h).unwrap();
        assert!(!o.can_refresh && !o.ok);
        // A good command goes ahead.
        assert!(check(&it("turn_on", "light.kitchen"), "kitchen lights on", &h).is_none());
    }

    #[test]
    fn device_list_changes_are_reported_and_change_the_fingerprint() {
        let old = house();
        let mut new = house();
        new.retain(|e| e.id != "switch.porch");
        new.push(Entity { id: "light.garage".into(), name: "Garage Lights".into() });
        let d = diff_entities(&old, &new);
        assert_eq!(d.added, ["Garage Lights"]);
        assert_eq!(d.removed, ["Porch Light"]);
        assert_eq!(d.count, 5);
        assert_eq!(fingerprint(&old, ""), fingerprint(&house(), ""));
        assert_ne!(fingerprint(&old, ""), fingerprint(&new, ""));
        // A new house fact changes it too, so the model re-reads.
        assert_ne!(fingerprint(&old, ""), fingerprint(&old, "- Trash day is Tuesday."));
    }

    #[test]
    fn facts_are_cached_and_the_clock_is_not() {
        let facts = "# notes\n- Trash day is Tuesday.\nGuest wifi is HomeGuest";
        let p = system_prompt(&house(), facts);
        assert!(p.contains("House facts (use them to answer questions):\n- Trash day is Tuesday.\n- Guest wifi is HomeGuest\nDevices:"));
        assert!(!system_prompt(&house(), "").contains("House facts"));
        // The time is only in the last message, and only when it matters.
        let m = messages(&house(), facts, "how many days until Christmas");
        assert!(m.last().unwrap()["content"].as_str().unwrap().starts_with("(It is now "));
        assert!(!m[0]["content"].as_str().unwrap().contains("It is now"));
        let m = messages(&house(), facts, "turn on the kitchen lights");
        assert_eq!(m.last().unwrap()["content"], "turn on the kitchen lights");
    }

    #[test]
    fn automations_only_when_the_word_is_said() {
        let mut h = house();
        h.push(Entity { id: "automation.arriving_home".into(), name: "Arriving home".into() });
        let i = match_phrase("turn off the arriving home automation", &h).unwrap();
        assert_eq!((i.action.as_str(), i.entity_id.as_str()), ("turn_off", "automation.arriving_home"));
        assert!(match_phrase("turn off arriving home", &h).is_none());
        let run = Intent { action: "trigger".into(), entity_id: "automation.arriving_home".into(), value: None, say: String::new() };
        assert!(plausible(&run, "run the arriving home routine", &h));
        assert!(!plausible(&run, "I'm home", &h));
        let (d, s, _) = service_for(&run, &h).unwrap();
        assert_eq!((d.as_str(), s), ("automation", "trigger"));
        assert!(grammar(&h, false).contains("\"trigger\""));
    }

    #[test]
    fn assist_answers_are_used_and_errors_fall_through() {
        let done = r#"{"response":{"speech":{"plain":{"speech":"Turned on the light","extra_data":null}},"card":{},
            "language":"en","response_type":"action_done","data":{"success":[],"failed":[]}},"conversation_id":"x"}"#;
        assert_eq!(
            parse_assist(done),
            Some(AssistReply { ok: true, say: "Turned on the light".into(), kind: "action_done".into() })
        );
        let query = r#"{"response":{"speech":{"plain":{"speech":"Porch light is on"}},"response_type":"query_answer","data":{}}}"#;
        assert_eq!(parse_assist(query).unwrap().say, "Porch light is on");
        let err = r#"{"response":{"speech":{"plain":{"speech":"Sorry, I couldn't understand that"}},"response_type":"error",
            "data":{"code":"no_intent_match"}}}"#;
        assert_eq!(parse_assist(err), None);
        assert_eq!(parse_assist("not json"), None);
    }

    #[test]
    fn model_lines_parse() {
        assert_eq!(
            parse_line("light.kitchen set_brightness 30\n").unwrap(),
            Intent { action: "set_brightness".into(), entity_id: "light.kitchen".into(), value: Some(30.0), say: String::new() }
        );
        assert_eq!(parse_line("lock.front_door lock").unwrap().value, None);
        let a = parse_line("say: Paris is the capital of France.").unwrap();
        assert_eq!((a.action.as_str(), a.say.as_str()), ("answer", "Paris is the capital of France."));
        assert!(parse_line("").is_none());
    }
}
