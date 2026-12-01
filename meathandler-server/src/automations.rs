//! HomeVoice's Home Assistant automations, managed from the phone app.
//!
//! Home Assistant's own automation editor saves through
//! `/api/config/automation/config/<id>`: POST validates the config, writes it
//! to automations.yaml exactly as sent and reloads that automation, GET returns
//! the stored config, DELETE removes it and its entity. It needs an admin
//! user's token. These routes wrap it for the app, with the voice token:
//!
//! - `GET    /api/voice/automations`             installed HomeVoice automations
//! - `POST   /api/voice/automations/:id/compare` `{"yaml"}`: installed? on? same as the app's copy?
//! - `PUT    /api/voice/automations/:id`         `{"yaml"}`: install or replace
//! - `DELETE /api/voice/automations/:id`         remove
//! - `POST   /api/voice/automations/:id/on`, `/off`, `/run`
//!
//! Only ids starting with `homevoice_` are accepted, so the voice token can't
//! read, change or remove any other automation in the house.

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::voice::{authorized, Voice};

/// Largest automation accepted, as YAML text.
const MAX_YAML: usize = 64 * 1024;
const PREFIX: &str = "homevoice_";

pub fn routes() -> Router<Arc<Voice>> {
    Router::new()
        .route("/api/voice/automations", get(list))
        .route("/api/voice/automations/:id", put(install).delete(remove))
        .route("/api/voice/automations/:id/:op", post(operate))
}

/// `homevoice_` plus lowercase letters, digits and underscores, as Home
/// Assistant writes ids into a file and the URL.
pub fn valid_id(id: &str) -> bool {
    id.strip_prefix(PREFIX).is_some_and(|rest| {
        !rest.is_empty() && rest.len() <= 50 && rest.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    })
}

/// The YAML for one automation as the JSON Home Assistant takes. Any `id` in
/// it is dropped: the id is the one in the URL.
pub fn yaml_to_config(yaml: &str) -> Result<Value, String> {
    if yaml.len() > MAX_YAML {
        return Err("automation is too long".into());
    }
    let parsed: serde_yaml::Value = serde_yaml::from_str(yaml).map_err(|e| format!("not valid YAML: {e}"))?;
    let mut v: Value = serde_json::to_value(parsed).map_err(|e| format!("can't convert to JSON: {e}"))?;
    let obj = v.as_object_mut().ok_or("expected one automation (alias, triggers, actions)")?;
    obj.remove("id");
    for (new, old) in [("triggers", "trigger"), ("actions", "action")] {
        if !obj.contains_key(new) && !obj.contains_key(old) {
            return Err(format!("the automation has no {new}"));
        }
    }
    if !obj.get("alias").is_some_and(Value::is_string) {
        return Err("the automation needs an alias (its name)".into());
    }
    Ok(v)
}

/// Whether Home Assistant's stored config is the one the app would install.
/// It stores what was sent plus the id, so any difference is an edit made in
/// Home Assistant (or an older copy in the app).
pub fn same_config(stored: &Value, ours: &Value) -> bool {
    let strip = |v: &Value| {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("id");
        }
        v
    };
    strip(stored) == strip(ours)
}

/// Each automation entity whose config id is a HomeVoice one, from `/api/states`.
pub fn homevoice_states(states: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = states
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s.get("entity_id").and_then(Value::as_str).is_some_and(|e| e.starts_with("automation.")))
        .filter_map(|s| {
            let id = s.pointer("/attributes/id").and_then(Value::as_str)?;
            valid_id(id).then(|| {
                json!({
                    "id": id,
                    "entity_id": s["entity_id"],
                    "name": s.pointer("/attributes/friendly_name").cloned().unwrap_or(Value::Null),
                    "on": s.get("state").and_then(Value::as_str) == Some("on"),
                    "last_triggered": s.pointer("/attributes/last_triggered").cloned().unwrap_or(Value::Null),
                })
            })
        })
        .collect();
    out.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    out
}

/// What Home Assistant said, for errors shown in the app.
fn ha_message(status: u16, body: &str) -> String {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| body.chars().take(300).collect());
    match status {
        401 | 403 => format!(
            "Home Assistant refused ({status}). Editing automations needs MH_HA_TOKEN to belong to an admin user."
        ),
        _ => format!("Home Assistant said ({status}): {msg}"),
    }
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "error": msg.into() }))).into_response()
}

impl Voice {
    fn automation_states(&self) -> anyhow::Result<Vec<Value>> {
        let (status, body) = self.ha("GET", "/api/states", None)?;
        if status != 200 {
            anyhow::bail!(ha_message(status, &body));
        }
        Ok(homevoice_states(&serde_json::from_str(&body)?))
    }

    fn automation_state(&self, id: &str) -> anyhow::Result<Option<Value>> {
        Ok(self.automation_states()?.into_iter().find(|s| s["id"] == id))
    }

    /// The stored config, or None when it isn't installed.
    fn automation_config(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let (status, body) = self.ha("GET", &format!("/api/config/automation/config/{id}"), None)?;
        match status {
            200 => Ok(Some(serde_json::from_str(&body)?)),
            404 => Ok(None),
            _ => anyhow::bail!(ha_message(status, &body)),
        }
    }

    /// The new automation's entity shows up once Home Assistant has reloaded
    /// it, which it does in the background just after answering.
    fn wait_for_entity(&self, id: &str) -> Option<Value> {
        for _ in 0..10 {
            if let Ok(Some(s)) = self.automation_state(id) {
                return Some(s);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        None
    }

    /// Reload the voice device list so "turn off the ... automation" knows
    /// about the change.
    fn refresh_later(self: &Arc<Self>) {
        let v = self.clone();
        std::thread::spawn(move || {
            if let Err(e) = v.refresh_entities() {
                tracing::warn!("automations: device refresh failed: {e:#}");
            }
        });
    }
}

/// Runs blocking Home Assistant calls off the async workers.
async fn blocking<F>(f: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("task failed: {e}")))
}

async fn list(State(v): State<Arc<Voice>>, headers: HeaderMap) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    blocking(move || match v.automation_states() {
        Ok(list) => Json(json!({ "ok": true, "automations": list })).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
    })
    .await
}

#[derive(Deserialize)]
struct YamlBody {
    yaml: String,
}

async fn install(State(v): State<Arc<Voice>>, Path(id): Path<String>, headers: HeaderMap, Json(b): Json<YamlBody>) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if !valid_id(&id) {
        return err(StatusCode::BAD_REQUEST, "automation ids must start with homevoice_");
    }
    let config = match yaml_to_config(&b.yaml) {
        Ok(c) => c,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    blocking(move || {
        let (status, body) = match v.ha("POST", &format!("/api/config/automation/config/{id}"), Some(&config)) {
            Ok(r) => r,
            Err(e) => return err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
        };
        if status != 200 {
            let code = if status == 400 { StatusCode::BAD_REQUEST } else { StatusCode::BAD_GATEWAY };
            return err(code, ha_message(status, &body));
        }
        let state = v.wait_for_entity(&id);
        v.refresh_later();
        tracing::info!(%id, "automations: installed");
        Json(json!({ "ok": true, "installed": true, "state": state })).into_response()
    })
    .await
}

async fn remove(State(v): State<Arc<Voice>>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if !valid_id(&id) {
        return err(StatusCode::BAD_REQUEST, "automation ids must start with homevoice_");
    }
    blocking(move || {
        match v.automation_config(&id) {
            Ok(Some(_)) => {}
            Ok(None) => return Json(json!({ "ok": true, "installed": false })).into_response(),
            Err(e) => return err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
        }
        match v.ha("DELETE", &format!("/api/config/automation/config/{id}"), None) {
            Ok((200, _)) => {
                v.refresh_later();
                tracing::info!(%id, "automations: removed");
                Json(json!({ "ok": true, "installed": false })).into_response()
            }
            Ok((status, body)) => err(StatusCode::BAD_GATEWAY, ha_message(status, &body)),
            Err(e) => err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
        }
    })
    .await
}

/// `compare` (with `{"yaml"}`), `on`, `off` or `run`.
async fn operate(
    State(v): State<Arc<Voice>>,
    Path((id, op)): Path<(String, String)>,
    headers: HeaderMap,
    body: Option<Json<YamlBody>>,
) -> Response {
    if !authorized(&v, &headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if !valid_id(&id) {
        return err(StatusCode::BAD_REQUEST, "automation ids must start with homevoice_");
    }
    if op == "compare" {
        let Some(Json(b)) = body else { return err(StatusCode::BAD_REQUEST, "compare needs {\"yaml\": ...}") };
        let ours = match yaml_to_config(&b.yaml) {
            Ok(c) => c,
            Err(e) => return err(StatusCode::BAD_REQUEST, e),
        };
        return blocking(move || {
            let stored = match v.automation_config(&id) {
                Ok(s) => s,
                Err(e) => return err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
            };
            let Some(stored) = stored else {
                return Json(json!({ "ok": true, "installed": false })).into_response();
            };
            let state = v.automation_state(&id).ok().flatten();
            Json(json!({
                "ok": true,
                "installed": true,
                "same": same_config(&stored, &ours),
                "state": state,
            }))
            .into_response()
        })
        .await;
    }
    let service = match op.as_str() {
        "on" => "turn_on",
        "off" => "turn_off",
        "run" => "trigger",
        _ => return err(StatusCode::NOT_FOUND, "unknown operation"),
    };
    blocking(move || {
        let state = match v.automation_state(&id) {
            Ok(Some(s)) => s,
            Ok(None) => return err(StatusCode::CONFLICT, "that automation isn't installed"),
            Err(e) => return err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
        };
        let data = json!({ "entity_id": state["entity_id"] });
        match v.ha("POST", &format!("/api/services/automation/{service}"), Some(&data)) {
            Ok((200, _)) => {
                std::thread::sleep(Duration::from_millis(300));
                let state = v.automation_state(&id).ok().flatten().unwrap_or(state);
                Json(json!({ "ok": true, "installed": true, "state": state })).into_response()
            }
            Ok((status, body)) => err(StatusCode::BAD_GATEWAY, ha_message(status, &body)),
            Err(e) => err(StatusCode::BAD_GATEWAY, format!("{e:#}")),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARRIVE: &str = r#"
# a comment
id: homevoice_arriving_home
alias: "Arriving home"
mode: single
triggers:
  - trigger: zone.entered
    target:
      entity_id: person.enoch
    options:
      zone: zone.home
actions:
  - delay: "00:10:00"
  - action: light.turn_off
    target:
      entity_id: light.porch
"#;

    #[test]
    fn only_homevoice_ids() {
        assert!(valid_id("homevoice_arriving_home"));
        assert!(valid_id("homevoice_a1"));
        assert!(!valid_id("homevoice_"));
        assert!(!valid_id("1683921221"));
        assert!(!valid_id("homevoice_../x"));
        assert!(!valid_id("homevoice_Arriving"));
        assert!(!valid_id(&format!("homevoice_{}", "a".repeat(51))));
    }

    #[test]
    fn yaml_becomes_home_assistant_json() {
        let c = yaml_to_config(ARRIVE).unwrap();
        assert!(c.get("id").is_none());
        assert_eq!(c["alias"], "Arriving home");
        assert_eq!(c["triggers"][0]["trigger"], "zone.entered");
        assert_eq!(c["triggers"][0]["options"]["zone"], "zone.home");
        // Quoted times stay strings, not YAML 1.1 sexagesimal numbers.
        assert_eq!(c["actions"][0]["delay"], "00:10:00");
    }

    #[test]
    fn bad_automations_are_refused() {
        assert!(yaml_to_config("alias: x\nactions: []").unwrap_err().contains("triggers"));
        assert!(yaml_to_config("triggers: []\nactions: []").unwrap_err().contains("alias"));
        assert!(yaml_to_config("- a\n- b").is_err());
        assert!(yaml_to_config("alias: [").is_err());
        // The older singular keys still count.
        assert!(yaml_to_config("alias: x\ntrigger: []\naction: []").is_ok());
    }

    #[test]
    fn edits_in_home_assistant_show_as_different() {
        let ours = yaml_to_config(ARRIVE).unwrap();
        let mut stored = ours.clone();
        stored["id"] = json!("homevoice_arriving_home");
        assert!(same_config(&stored, &ours));
        stored["actions"][0]["delay"] = json!("00:05:00");
        assert!(!same_config(&stored, &ours));
    }

    #[test]
    fn lists_only_homevoice_automations() {
        let states = json!([
            {"entity_id": "automation.arriving_home", "state": "on",
             "attributes": {"id": "homevoice_arriving_home", "friendly_name": "Arriving home", "last_triggered": null}},
            {"entity_id": "automation.other", "state": "on", "attributes": {"id": "1700000000"}},
            {"entity_id": "light.porch", "state": "on", "attributes": {"id": "homevoice_x"}},
            {"entity_id": "automation.leaving_home", "state": "off",
             "attributes": {"id": "homevoice_leaving_home", "friendly_name": "Leaving home"}},
        ]);
        let l = homevoice_states(&states);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0]["id"], "homevoice_arriving_home");
        assert_eq!(l[0]["on"], true);
        assert_eq!(l[1]["entity_id"], "automation.leaving_home");
        assert_eq!(l[1]["on"], false);
    }
}
