//! Voice commands from the phone app: `POST /api/voice` with
//! `Authorization: Bearer $MH_VOICE_TOKEN` and a body of `{"text": "..."}`.
//!
//! The phone does speech-to-text and sends words, not audio. Then:
//!
//! 1. A phrase matcher handles "turn on/off <device name>" by itself, so the
//!    common commands never wait on the LLM.
//! 2. Anything else goes to llama-server on the EVK (`MH_LLM_URL`), which is
//!    held to a grammar listing the real Home Assistant entities and the
//!    actions each one supports, so the model cannot invent a device.
//! 3. The action becomes a Home Assistant service call (`MH_HA_URL`,
//!    `MH_HA_TOKEN`).
//!
//! The reply is JSON with a short `say` line for the phone to speak.
//! Without `MH_HA_TOKEN` the route still works but only answers questions.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

/// Domains worth offering to the model. Everything else in Home Assistant
/// (sensors, updates, persons...) only makes the prompt longer.
const DOMAINS: [&str; 9] = ["light", "switch", "fan", "cover", "lock", "climate", "media_player", "scene", "script"];
const ENTITY_TTL: Duration = Duration::from_secs(600);

pub struct Voice {
    token: String,
    llm_url: String,
    ha_url: Option<String>,
    ha_token: Option<String>,
    entities: Mutex<Option<(Instant, Arc<Vec<Entity>>)>>,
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
        let llm_url = std::env::var("MH_LLM_URL").unwrap_or_else(|_| "http://10.43.1.211:8080".into());
        // Reuse the proxy's upstream when no separate URL is given.
        let ha_url = std::env::var("MH_HA_URL")
            .ok()
            .or_else(|| std::env::var("MH_HA_UPSTREAM").ok().map(|u| format!("http://{u}")))
            .filter(|u| !u.trim().is_empty());
        let ha_token = std::env::var("MH_HA_TOKEN").ok().filter(|t| !t.trim().is_empty());
        if ha_token.is_none() {
            tracing::warn!("MH_HA_TOKEN not set, voice can answer questions but not control devices");
        }
        tracing::info!(%llm_url, ha = ?ha_url, "voice commands on");
        Some(Self { token: token.trim().to_string(), llm_url, ha_url, ha_token, entities: Mutex::new(None) })
    }
}

pub fn router(voice: Voice) -> Router {
    Router::new().route("/api/voice", post(handle)).with_state(Arc::new(voice))
}

#[derive(Deserialize)]
struct VoiceRequest {
    text: String,
}

async fn handle(State(v): State<Arc<Voice>>, headers: HeaderMap, Json(req): Json<VoiceRequest>) -> Response {
    let ok_token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .is_some_and(|t| t.trim() == v.token);
    if !ok_token {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let text = req.text.trim().to_string();
    if text.is_empty() || text.len() > 500 {
        return (StatusCode::BAD_REQUEST, "text must be 1-500 characters").into_response();
    }
    // Everything below blocks (ureq), so run it off the async workers.
    match tokio::task::spawn_blocking(move || run(&v, &text)).await {
        Ok(body) => Json(body).into_response(),
        Err(e) => {
            tracing::error!("voice task failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "voice task failed").into_response()
        }
    }
}

fn run(v: &Voice, text: &str) -> Value {
    let started = Instant::now();
    let entities = v.entities();
    let (intent, source) = match match_phrase(text, &entities) {
        Some(i) => (Ok(i), "matcher"),
        None => (ask_llm(v, text, &entities), "llm"),
    };
    let think_ms = started.elapsed().as_millis() as u64;
    let intent = match intent {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!("voice: llm failed: {e:#}");
            return json!({ "heard": text, "ok": false, "say": "Sorry, the assistant isn't answering right now.",
                           "error": format!("{e:#}"), "ms": think_ms });
        }
    };
    let (ok, say) = carry_out(v, &intent, text, &entities);
    tracing::info!(text, source, action = %intent.action, entity = %intent.entity_id, ok, think_ms, "voice");
    json!({
        "heard": text,
        "ok": ok,
        "say": say,
        "source": source,
        "action": intent.action,
        "entity_id": intent.entity_id,
        "value": intent.value,
        "ms": started.elapsed().as_millis() as u64,
    })
}

// ---------- Home Assistant ----------

impl Voice {
    /// Controllable entities, cached for ten minutes. Empty if Home Assistant
    /// is not configured or not answering.
    fn entities(&self) -> Arc<Vec<Entity>> {
        let mut cache = self.entities.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, list)) = cache.as_ref() {
            if at.elapsed() < ENTITY_TTL {
                return list.clone();
            }
        }
        let list = Arc::new(self.fetch_entities().unwrap_or_else(|e| {
            tracing::warn!("voice: could not list Home Assistant entities: {e:#}");
            Vec::new()
        }));
        // Don't cache a failure for the full TTL; retry on the next command.
        if !list.is_empty() {
            *cache = Some((Instant::now(), list.clone()));
        }
        list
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

fn carry_out(v: &Voice, i: &Intent, text: &str, entities: &[Entity]) -> (bool, String) {
    if i.action == "answer" {
        let say = if i.say.trim().is_empty() { "I'm not sure." } else { i.say.trim() };
        return (true, say.to_string());
    }
    let Some(name) = entities.iter().find(|e| e.id == i.entity_id).map(|e| e.name.clone()) else {
        return (false, "I couldn't tell which device you meant.".into());
    };
    if !plausible(i, text, entities) {
        tracing::warn!(text, entity = %i.entity_id, "voice: model picked a device the words don't mention, not acting");
        return (false, "Sorry, I'm not sure which device you meant.".into());
    }
    let Some((domain, service, data)) = service_for(i, entities) else {
        return (false, format!("I can't do that with {name}."));
    };
    match v.call_service(&domain, service, &data) {
        Ok(()) => (true, confirmation(i, &name)),
        Err(e) => {
            tracing::warn!("voice: {domain}.{service} failed: {e:#}");
            (false, format!("Home Assistant didn't accept that for {name}."))
        }
    }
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
    for e in entities.iter().filter(|e| matches!(e.domain(), "light" | "switch" | "fan")) {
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

/// For thermostats, locks and covers, the sentence has to say something that
/// points at that kind of device, or a word from its name.
pub fn plausible(i: &Intent, text: &str, entities: &[Entity]) -> bool {
    let Some(e) = entities.iter().find(|e| e.id == i.entity_id) else { return false };
    let hints: &[&str] = match e.domain() {
        "climate" => &["temp", "warm", "cool", "cold", "hot", "heat", "degree", "thermostat", "air", "chilly", "freezing"],
        "lock" => &["lock", "door", "deadbolt"],
        "cover" => &["open", "close", "shut", "garage", "shade", "blind", "curtain", "door"],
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

pub fn system_prompt(entities: &[Entity]) -> String {
    let mut p = String::from(
        "You control a smart home. Reply with exactly one line.\n\
         For a device command: <entity_id> <action> [number]\n\
         For anything else (a question, a greeting, small talk, or no matching device): say: <one short sentence>\n\
         Numbers: brightness and volume 0-100, temperature in degrees F.\n\
         The earlier example turns use made-up devices; only use the devices listed here.\n\
         Devices:\n",
    );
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

pub fn messages(entities: &[Entity], text: &str) -> Vec<Value> {
    let mut m = vec![json!({ "role": "system", "content": system_prompt(entities) })];
    for (user, reply) in EXAMPLES {
        m.push(json!({ "role": "user", "content": user }));
        m.push(json!({ "role": "assistant", "content": reply }));
    }
    m.push(json!({ "role": "user", "content": text }));
    m
}

fn ask_llm(v: &Voice, text: &str, entities: &[Entity]) -> anyhow::Result<Intent> {
    let body = json!({
        "messages": messages(entities, text),
        "temperature": 0,
        "max_tokens": 48,
        "cache_prompt": true,
        "grammar": grammar(entities, is_question(text)),
    });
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
        assert!(system_prompt(&house()).contains("lock.front_door = Front Door"));
        let m = messages(&house(), "hi");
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
