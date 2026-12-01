//! What the voice assistant knows beyond the device list: house facts it
//! has been told to remember, the clock, and a log of every command.
//!
//! House facts live in a plain text file (`MH_FACTS_FILE`, default
//! `house-facts.md` in the service's working directory, /var/lib/meathandler),
//! one fact per line. They can be added and removed by voice ("remember that
//! trash day is Tuesday", "forget that trash day is Tuesday"), edited from the
//! phone app, or edited by hand: a changed file is picked up within seconds.
//! The facts go into the cached part of the model's prompt, so they cost
//! nothing per command, only one re-read after they change.
//!
//! The time never goes into that cached part (it would change every minute
//! and throw the cache away). Simple clock questions are answered here
//! without the model; other questions that mention time get the current time
//! added after the cached part.

use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::SystemTime,
};

use chrono::{Local, NaiveDateTime};
use serde_json::Value;

/// Keep the facts small: every character is read by the EVK after a change.
pub const MAX_FACTS_CHARS: usize = 4000;

pub struct Facts {
    path: PathBuf,
    /// File contents and the modification time they were read at.
    cache: Mutex<(String, Option<SystemTime>)>,
}

impl Facts {
    pub fn open(path: PathBuf) -> Self {
        let f = Self { path, cache: Mutex::new((String::new(), None)) };
        f.text();
        tracing::info!(path = %f.path.display(), chars = f.text().len(), "voice: house facts loaded");
        f
    }

    /// The facts, re-read if the file changed since last time.
    pub fn text(&self) -> String {
        let mtime = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        let mut c = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if mtime != c.1 {
            c.0 = fs::read_to_string(&self.path).unwrap_or_default().trim().to_string();
            c.1 = mtime;
        }
        c.0.clone()
    }

    /// Replace the whole file (from the phone app's editor).
    pub fn set(&self, text: &str) -> anyhow::Result<()> {
        let text = text.trim();
        anyhow::ensure!(text.len() <= MAX_FACTS_CHARS, "house facts are limited to {MAX_FACTS_CHARS} characters");
        // Write to a temporary file and rename, so a crash can't leave half a file.
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, format!("{text}\n"))?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Carry out "remember ..." / "forget ..." / "what do you remember".
    pub fn handle(&self, cmd: &MemoryCmd) -> (bool, String) {
        let current = self.text();
        match cmd {
            MemoryCmd::List => {
                let lines: Vec<&str> = fact_lines(&current).collect();
                match lines.len() {
                    0 => (true, "I don't have any house facts yet. Say \"remember that\" and a fact.".into()),
                    n => {
                        let spoken: Vec<&str> = lines.iter().take(5).copied().collect();
                        let more = if n > 5 { format!(" And {} more in the app.", n - 5) } else { String::new() };
                        (true, format!("I remember: {}{more}", spoken.join(" ")))
                    }
                }
            }
            MemoryCmd::Remember(fact) => match add_fact(&current, fact) {
                Ok(new) => match self.set(&new) {
                    Ok(()) => (true, format!("Got it. I'll remember that {}", lower_first(fact))),
                    Err(e) => (false, format!("I couldn't save that: {e}")),
                },
                Err(why) => (false, why.to_string()),
            },
            MemoryCmd::Forget(what) => match remove_fact(&current, what) {
                Some((new, removed)) => match self.set(&new) {
                    Ok(()) => (true, format!("Okay, I forgot that {}", lower_first(&removed))),
                    Err(e) => (false, format!("I couldn't save that: {e}")),
                },
                None => (false, "I don't remember anything like that.".into()),
            },
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum MemoryCmd {
    Remember(String),
    Forget(String),
    List,
}

fn words(s: &str) -> String {
    let cleaned: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' { c } else { ' ' })
        .collect();
    format!(" {} ", cleaned.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Recognize the memory commands. `fact` keeps the speaker's own wording.
pub fn memory_command(text: &str) -> Option<MemoryCmd> {
    let w = words(text);
    for list in [" what do you remember ", " what do you know ", " list the house facts ", " what are the house facts "] {
        if w.starts_with(list) || w == *list {
            return Some(MemoryCmd::List);
        }
    }
    // Drop a polite opening, then look for the verb at the start.
    let mut rest = text.trim();
    for lead in ["please ", "hey ", "okay ", "ok "] {
        if rest.len() >= lead.len() && rest[..lead.len()].eq_ignore_ascii_case(lead) {
            rest = rest[lead.len()..].trim_start();
        }
    }
    let strip = |s: &str, prefixes: &[&str]| -> Option<String> {
        prefixes.iter().find_map(|p| {
            (s.len() > p.len() && s[..p.len()].eq_ignore_ascii_case(p)).then(|| s[p.len()..].trim().to_string())
        })
    };
    let tidy = |s: String| {
        let s = s.trim().trim_end_matches(['.', '!', '?', ',']).trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    if let Some(f) = strip(rest, &["remember that ", "remember "]) {
        return tidy(f).map(MemoryCmd::Remember);
    }
    if let Some(f) = strip(rest, &["forget that ", "forget about ", "forget "]) {
        return tidy(f).map(MemoryCmd::Forget);
    }
    None
}

/// The facts as lines, without list markers.
pub fn fact_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(|l| l.trim().trim_start_matches(['-', '*']).trim()).filter(|l| !l.is_empty() && !l.starts_with('#'))
}

fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn lower_first(s: &str) -> String {
    let s = s.trim_end_matches('.');
    // Keep "I" and acronyms as they are.
    if s.split_whitespace().next().is_some_and(|w| w == "I" || w.chars().filter(|c| c.is_uppercase()).count() > 1) {
        return format!("{s}.");
    }
    let mut c = s.chars();
    c.next().map(|f| f.to_lowercase().collect::<String>() + c.as_str() + ".").unwrap_or_default()
}

/// Add a fact as a new "- Fact." line. Errors are spoken to the user.
pub fn add_fact(current: &str, fact: &str) -> Result<String, &'static str> {
    let line = format!("- {}.", upper_first(fact.trim().trim_end_matches('.')));
    if fact_lines(current).any(|l| words(l) == words(&line)) {
        return Err("I already know that.");
    }
    let new = if current.trim().is_empty() { line } else { format!("{}\n{line}", current.trim_end()) };
    if new.len() > MAX_FACTS_CHARS {
        return Err("My house notes are full. Forget something first, or edit them in the app.");
    }
    Ok(new)
}

const STOP: [&str; 18] = [
    "the", "that", "this", "is", "are", "was", "and", "about", "my", "our", "for", "with", "on", "in", "at", "of", "to", "a",
];

fn content_words(s: &str) -> Vec<String> {
    words(s).split_whitespace().filter(|w| !STOP.contains(w)).map(str::to_string).collect()
}

/// Remove the fact that best matches `what` (at least half its words).
/// Returns the new text and the fact removed.
pub fn remove_fact(current: &str, what: &str) -> Option<(String, String)> {
    let want = content_words(what);
    if want.is_empty() {
        return None;
    }
    let (best, score) = current
        .lines()
        .enumerate()
        .filter(|(_, l)| fact_lines(l).next().is_some())
        .map(|(i, l)| {
            let have = content_words(l);
            (i, want.iter().filter(|w| have.contains(w)).count() as f64 / want.len() as f64)
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    if score < 0.5 {
        return None;
    }
    let removed = fact_lines(current.lines().nth(best)?).next()?.to_string();
    let new = current.lines().enumerate().filter(|(i, _)| *i != best).map(|(_, l)| l).collect::<Vec<_>>().join("\n");
    Some((new, removed))
}

// ---------- Clock ----------

pub fn now() -> NaiveDateTime {
    Local::now().naive_local()
}

/// "Tuesday, December 1, 2026, 3:42 PM"
pub fn now_phrase(now: NaiveDateTime) -> String {
    now.format("%A, %B %-d, %Y, %-I:%M %p").to_string()
}

const CLOCK_WORDS: [&str; 33] = [
    "time", "date", "day", "today", "tonight", "tomorrow", "yesterday", "week", "weekend", "month", "year",
    "morning", "afternoon", "evening", "hour", "hours", "minute", "minutes", "clock", "monday", "tuesday",
    "wednesday", "thursday", "friday", "saturday", "sunday", "christmas", "birthday", "holiday", "season",
    "late", "early", "until",
];

/// Whether a sentence needs to know when "now" is.
pub fn needs_clock(text: &str) -> bool {
    let w = words(text);
    CLOCK_WORDS.iter().any(|c| w.contains(&format!(" {c} ")))
        || ["january", "february", "march", "april", "june", "july", "august", "september", "october", "november", "december"]
            .iter()
            .any(|m| w.contains(&format!(" {m} ")))
}

/// Simple clock questions, answered straight from the Pi's clock.
pub fn clock_answer(text: &str, now: NaiveDateTime) -> Option<String> {
    let w = words(text);
    let has = |phrases: &[&str]| phrases.iter().any(|p| w.contains(p));
    if has(&[" what time is it ", " what s the time ", " what is the time ", " tell me the time ", " do you have the time "]) {
        return Some(format!("It's {}.", now.format("%-I:%M %p")));
    }
    if has(&[" what year is it ", " what year is this "]) {
        return Some(format!("It's {}.", now.format("%Y")));
    }
    if has(&[" what s the date ", " what is the date ", " today s date ", " todays date ", " what s today ", " what is today ",
        " what day is it ", " what day is today ", " what day of the week "])
    {
        return Some(format!("Today is {}.", now.format("%A, %B %-d, %Y")));
    }
    None
}

// ---------- Command log ----------

/// Every command and what came of it, one JSON object per line, for looking
/// back at mistakes and, later, for fine-tuning the model on real commands.
///
/// The log can't grow without bound on the Pi's SD card: when the current
/// file passes `max_bytes` it becomes `.1`, the old `.1` becomes `.2` and so
/// on, and anything past `keep` old files is deleted. Defaults: 5 MB per file,
/// 3 old files, so at most about 20 MB in all (a few hundred thousand
/// commands). Set with MH_VOICE_LOG_MAX_MB and MH_VOICE_LOG_KEEP; a max of 0
/// turns the log off.
pub struct CommandLog {
    path: PathBuf,
    max_bytes: u64,
    keep: u32,
    lock: Mutex<()>,
}

impl CommandLog {
    pub fn open(path: PathBuf) -> Self {
        let num = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let log = Self::with_limits(path, num("MH_VOICE_LOG_MAX_MB", 5) * 1024 * 1024, num("MH_VOICE_LOG_KEEP", 3) as u32);
        tracing::info!(path = %log.path.display(), max_bytes = log.max_bytes, keep = log.keep, "voice: command log");
        log
    }

    pub fn with_limits(path: PathBuf, max_bytes: u64, keep: u32) -> Self {
        Self { path, max_bytes, keep, lock: Mutex::new(()) }
    }

    fn old(&self, n: u32) -> PathBuf {
        let mut p = self.path.clone().into_os_string();
        p.push(format!(".{n}"));
        PathBuf::from(p)
    }

    /// Shift voice-log.jsonl -> .1 -> .2 ... and drop the oldest.
    fn rotate(&self) {
        if self.keep == 0 {
            let _ = fs::remove_file(&self.path);
            return;
        }
        let _ = fs::remove_file(self.old(self.keep));
        for n in (1..self.keep).rev() {
            let _ = fs::rename(self.old(n), self.old(n + 1));
        }
        let _ = fs::rename(&self.path, self.old(1));
    }

    pub fn write(&self, mut entry: Value) {
        if self.max_bytes == 0 {
            return;
        }
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(o) = entry.as_object_mut() {
            o.insert("time".into(), Value::String(Local::now().to_rfc3339()));
        }
        if fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes) {
            self.rotate();
        }
        let result = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut f| writeln!(f, "{entry}"));
        if let Err(e) = result {
            tracing::warn!(path = %self.path.display(), "voice: could not write the command log: {e}");
        }
    }
}

// ---------- Sun ----------
//
// The model doesn't know where the house is, so on Dec 1, 2026 it said
// sunset was "about 6:45" in Provo (it's just after 5). Home Assistant's
// sun.sun knows, from the home location: next_setting, next_rising, and
// whether the sun is above_horizon or below_horizon.

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SunQuestion {
    Sunset,
    Sunrise,
    IsDark,
    IsLight,
}

pub fn sun_question(text: &str) -> Option<SunQuestion> {
    let w = words(text);
    let has = |phrases: &[&str]| phrases.iter().any(|p| w.contains(p));
    if has(&[" is it dark ", " is it night ", " is the sun down ", " has the sun set ", " is it nighttime "]) {
        return Some(SunQuestion::IsDark);
    }
    if has(&[" is it light ", " is the sun up ", " is the sun out ", " is it daytime ", " has the sun come up ", " is it daylight "]) {
        return Some(SunQuestion::IsLight);
    }
    if has(&[" sunset ", " sun set ", " sun go down ", " sun goes down ", " sundown ", " get dark ", " gets dark ", " dusk "]) {
        return Some(SunQuestion::Sunset);
    }
    if has(&[" sunrise ", " sun rise ", " sun come up ", " sun comes up ", " sunup ", " dawn ", " get light ", " gets light "]) {
        return Some(SunQuestion::Sunrise);
    }
    None
}

/// The answer from sun.sun's state, in [now]'s time zone. None if the state
/// doesn't have what's needed.
pub fn sun_answer<Tz: chrono::TimeZone>(q: SunQuestion, state: &Value, now: &chrono::DateTime<Tz>) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let at = |key: &str| -> Option<chrono::DateTime<Tz>> {
        let s = state.pointer(&format!("/attributes/{key}"))?.as_str()?;
        Some(chrono::DateTime::parse_from_rfc3339(s).ok()?.with_timezone(&now.timezone()))
    };
    let when = |t: &chrono::DateTime<Tz>| {
        let time = t.format("%-I:%M %p").to_string();
        let days = (t.date_naive() - now.date_naive()).num_days();
        match days {
            0 => format!("at {time}"),
            1 => format!("tomorrow at {time}"),
            _ => format!("on {} at {time}", t.format("%A")),
        }
    };
    let up = match state.get("state")?.as_str()? {
        "above_horizon" => true,
        "below_horizon" => false,
        _ => return None,
    };
    let set = at("next_setting")?;
    let rise = at("next_rising")?;
    Some(match q {
        SunQuestion::Sunset if up => format!("Sunset is {}.", when(&set)),
        SunQuestion::Sunset => format!("The sun has set. The next sunset is {}.", when(&set)),
        SunQuestion::Sunrise if up => format!("The sun is up. The next sunrise is {}.", when(&rise)),
        SunQuestion::Sunrise => format!("Sunrise is {}.", when(&rise)),
        SunQuestion::IsDark if up => format!("No, the sun is up until {}.", set.format("%-I:%M %p")),
        SunQuestion::IsDark => format!("Yes, the sun is down. It rises {}.", when(&rise)),
        SunQuestion::IsLight if up => format!("Yes, the sun is up until {}.", set.format("%-I:%M %p")),
        SunQuestion::IsLight => format!("No, the sun is down. It rises {}.", when(&rise)),
    })
}

// ---------- What the model may answer ----------
//
// The 1.5B model gets arithmetic, conversions and the house facts right, and
// makes up anything else it doesn't know (the 2026 World Cup, sunset, days to
// Christmas). So a spoken answer from the model is only used when the answer
// rules allow it; otherwise the reply is "I don't know".
//
// The rules live in a JSON file (MH_ANSWER_RULES), written with the defaults
// on first start and re-read whenever it changes, so the gate can be adjusted
// without a rebuild. Every reply logs which rule decided it ("gate").

const NUMBER_WORDS: [&str; 28] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
    "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen", "twenty", "thirty", "forty",
    "fifty", "hundred", "thousand", "million", "half",
];
const MATH_WORDS: [&str; 16] = [
    "plus", "minus", "times", "multiplied", "divided", "percent", "squared", "cubed", "square root", "add", "subtract",
    "sum", "average", "tip", "double", "triple",
];
const UNITS: [&str; 34] = [
    "inch", "inches", "foot", "feet", "yard", "yards", "mile", "miles", "meter", "meters", "kilometer", "kilometers",
    "centimeter", "centimeters", "cup", "cups", "tablespoon", "tablespoons", "teaspoon", "teaspoons", "ounce", "ounces",
    "pound", "pounds", "gram", "grams", "kilogram", "kilograms", "liter", "liters", "gallon", "gallons", "celsius",
    "fahrenheit",
];
const SMALL_TALK: [&str; 16] = [
    "hello", "hi", "hey", "good morning", "good night", "good evening", "good afternoon", "thank you", "thanks",
    "how are you", "who are you", "what can you do", "tell me a joke", "a joke", "goodbye", "what s your name",
];

/// Which of the model's spoken answers to trust. Missing keys take the defaults.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AnswerRules {
    #[serde(rename = "_about")]
    pub about: String,
    /// Trust every answer, as before the gate existed.
    pub general: bool,
    /// Categories the model may answer: "math", "units", "facts", "small_talk".
    pub allow: Vec<String>,
    /// Extra phrases that let the model answer, e.g. "capital of".
    pub allow_phrases: Vec<String>,
    /// Phrases that never get the model's answer; checked first.
    pub deny_phrases: Vec<String>,
    /// What to say instead.
    pub dont_know: String,
}

impl Default for AnswerRules {
    fn default() -> Self {
        Self {
            about: "Which of the LLM's spoken answers MeatHandler uses (voice commands). Saved changes apply to \
                    the next command. general: trust every answer. allow: categories (math, units, facts, \
                    small_talk). allow_phrases / deny_phrases: words or phrases; deny wins. The voice log's \
                    \"gate\" field says which rule decided each reply."
                .into(),
            general: false,
            allow: ["math", "units", "facts", "small_talk"].map(String::from).to_vec(),
            allow_phrases: Vec::new(),
            // Date arithmetic: it said 23 days from Dec 1 to Christmas.
            deny_phrases: ["until", "till", "since", "ago", "from now"].map(String::from).to_vec(),
            dont_know: "Sorry, I don't know that one.".into(),
        }
    }
}

impl AnswerRules {
    /// Whether to use the model's answer to [text], and the rule that decided.
    pub fn decide(&self, text: &str, facts: &str) -> (bool, String) {
        let w = words(text);
        let phrase = |p: &str| {
            let p = words(p);
            !p.trim().is_empty() && w.contains(&p)
        };
        if let Some(p) = self.deny_phrases.iter().find(|p| phrase(p)) {
            return (false, format!("deny: {p}"));
        }
        if self.general {
            return (true, "general".into());
        }
        if let Some(p) = self.allow_phrases.iter().find(|p| phrase(p)) {
            return (true, format!("allow: {p}"));
        }
        let on = |c: &str| self.allow.iter().any(|a| a == c);
        let has_word = |list: &[&str]| list.iter().any(|x| w.contains(&format!(" {x} ")));
        if on("small_talk") && has_word(&SMALL_TALK) {
            return (true, "small_talk".into());
        }
        let numbers = text.chars().any(|c| c.is_ascii_digit()) || has_word(&NUMBER_WORDS);
        let math = has_word(&MATH_WORDS)
            || text.contains(['+', '*', '/', '%', '='])
            || w.split_whitespace().any(|x| x == "x")
            || text.contains(" - ");
        if on("math") && numbers && math {
            return (true, "math".into());
        }
        if on("units") && has_word(&UNITS) && [" how many ", " how much ", " convert ", " in "].iter().any(|p| w.contains(p)) {
            return (true, "units".into());
        }
        if on("facts") && about_a_fact(&w, facts) {
            return (true, "facts".into());
        }
        (false, "no rule".into())
    }
}

/// A question about something in the house facts: shares a real word with one.
fn about_a_fact(w: &str, facts: &str) -> bool {
    const ASKING: [&str; 14] =
        ["what", "whats", "when", "where", "which", "does", "have", "there", "your", "know", "tell", "please", "time", "today"];
    let content: Vec<&str> = w.split_whitespace().filter(|x| x.len() >= 4 && !STOP.contains(x) && !ASKING.contains(x)).collect();
    fact_lines(facts).any(|f| {
        let fw = words(f);
        content.iter().any(|c| {
            fw.contains(&format!(" {c} "))
                || fw.contains(&format!(" {c}s "))
                || (c.ends_with('s') && fw.contains(&format!(" {} ", &c[..c.len() - 1])))
        })
    })
}

/// The answer rules file, re-read when it changes. Written with the defaults
/// if it doesn't exist, so there's a file to edit. A file that doesn't parse
/// is reported in the log and the last good rules stay in force.
pub struct AnswerRulesFile {
    path: PathBuf,
    cache: Mutex<(AnswerRules, Option<SystemTime>)>,
}

impl AnswerRulesFile {
    pub fn open(path: PathBuf) -> Self {
        if !path.exists() {
            match serde_json::to_string_pretty(&AnswerRules::default()) {
                Ok(text) => {
                    if let Err(e) = fs::write(&path, text + "\n") {
                        tracing::warn!(path = %path.display(), "voice: couldn't write default answer rules: {e}");
                    }
                }
                Err(e) => tracing::warn!("voice: answer rules: {e}"),
            }
        }
        let f = Self { path, cache: Mutex::new((AnswerRules::default(), None)) };
        let r = f.get();
        tracing::info!(path = %f.path.display(), general = r.general, allow = ?r.allow, "voice: answer rules loaded");
        f
    }

    pub fn get(&self) -> AnswerRules {
        let mtime = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        let mut c = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if mtime != c.1 {
            c.1 = mtime;
            match fs::read_to_string(&self.path).map(|t| serde_json::from_str::<AnswerRules>(&t)) {
                Ok(Ok(r)) => {
                    if c.0 != r {
                        tracing::info!(general = r.general, allow = ?r.allow, "voice: answer rules changed");
                    }
                    c.0 = r;
                }
                Ok(Err(e)) => tracing::warn!(path = %self.path.display(), "voice: answer rules don't parse, keeping the last good ones: {e}"),
                Err(_) => c.0 = AnswerRules::default(),
            }
        }
        c.0.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 1).unwrap().and_hms_opt(15, 42, 0).unwrap()
    }

    #[test]
    fn sun_questions_are_recognized() {
        use SunQuestion::*;
        assert_eq!(sun_question("What time is sunset?"), Some(Sunset));
        assert_eq!(sun_question("when does the sun go down"), Some(Sunset));
        assert_eq!(sun_question("when will it get dark"), Some(Sunset));
        assert_eq!(sun_question("what time does the sun come up tomorrow"), Some(Sunrise));
        assert_eq!(sun_question("is it dark yet"), Some(IsDark));
        assert_eq!(sun_question("is the sun up"), Some(IsLight));
        assert_eq!(sun_question("turn on the porch light"), None);
        assert_eq!(sun_question("what's the weather"), None);
    }

    #[test]
    fn sun_answers_come_from_home_assistant_in_local_time() {
        use chrono::{FixedOffset, TimeZone};
        let mst = FixedOffset::west_opt(7 * 3600).unwrap();
        // Dec 1 in Provo: sets 5:02 PM MST (00:02 UTC Dec 2), rises 7:31 AM.
        let day = serde_json::json!({ "state": "above_horizon", "attributes": {
            "next_setting": "2026-12-02T00:02:11+00:00", "next_rising": "2026-12-02T14:31:40+00:00" } });
        let afternoon = mst.with_ymd_and_hms(2026, 12, 1, 15, 0, 0).unwrap();
        assert_eq!(sun_answer(SunQuestion::Sunset, &day, &afternoon).unwrap(), "Sunset is at 5:02 PM.");
        assert_eq!(sun_answer(SunQuestion::IsDark, &day, &afternoon).unwrap(), "No, the sun is up until 5:02 PM.");
        assert_eq!(sun_answer(SunQuestion::Sunrise, &day, &afternoon).unwrap(), "The sun is up. The next sunrise is tomorrow at 7:31 AM.");
        let night = serde_json::json!({ "state": "below_horizon", "attributes": {
            "next_setting": "2026-12-03T00:02:30+00:00", "next_rising": "2026-12-02T14:31:40+00:00" } });
        let evening = mst.with_ymd_and_hms(2026, 12, 1, 20, 0, 0).unwrap();
        assert_eq!(sun_answer(SunQuestion::Sunrise, &night, &evening).unwrap(), "Sunrise is tomorrow at 7:31 AM.");
        assert_eq!(sun_answer(SunQuestion::Sunset, &night, &evening).unwrap(), "The sun has set. The next sunset is tomorrow at 5:02 PM.");
        assert_eq!(sun_answer(SunQuestion::IsDark, &night, &evening).unwrap(), "Yes, the sun is down. It rises tomorrow at 7:31 AM.");
        assert!(sun_answer(SunQuestion::Sunset, &serde_json::json!({"state": "unavailable"}), &evening).is_none());
    }

    #[test]
    fn the_model_only_answers_what_it_knows() {
        let r = AnswerRules::default();
        let facts = "Trash day is Tuesday\nThe guest Wi-Fi password is on the fridge";
        for (q, why) in [("what's 17 times 23", "math"), ("what is 15% of 80", "math"), ("what's two plus two", "math"),
            ("how many cups in a gallon", "units"), ("convert 30 celsius to fahrenheit", "units"),
            ("when is trash day", "facts"), ("what's the guest wifi password", "facts"), ("good morning", "small_talk"),
            ("tell me a joke", "small_talk")] {
            assert_eq!(r.decide(q, facts), (true, why.to_string()), "{q}");
        }
        for q in ["what time is sunset", "who won the world cup", "what's the capital of France", "what's the weather like"] {
            assert_eq!(r.decide(q, facts), (false, "no rule".to_string()), "{q}");
        }
        assert_eq!(r.decide("how many days until Christmas", facts), (false, "deny: until".to_string()));
    }

    #[test]
    fn answer_rules_can_be_adjusted() {
        let facts = "Trash day is Tuesday";
        let mut r = AnswerRules { allow_phrases: vec!["capital of".into()], ..Default::default() };
        assert_eq!(r.decide("what's the capital of France", facts), (true, "allow: capital of".to_string()));
        r.allow.retain(|c| c != "facts");
        assert!(!r.decide("when is trash day", facts).0);
        r.deny_phrases.push("joke".into());
        assert_eq!(r.decide("tell me a joke", facts), (false, "deny: joke".to_string()));
        r.general = true;
        assert!(r.decide("who won the world cup", facts).0);
        // Deny still wins over general.
        assert!(!r.decide("how many days until Christmas", facts).0);
    }

    #[test]
    fn the_answer_rules_file_is_created_reloaded_and_survives_typos() {
        let dir = std::env::temp_dir().join(format!("mh-rules-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("answer-rules.json");
        let _ = fs::remove_file(&path);
        let f = AnswerRulesFile::open(path.clone());
        assert!(path.exists());
        assert_eq!(f.get(), AnswerRules::default());
        // Only the keys you change need to be there.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, r#"{"general": true}"#).unwrap();
        bump(&path);
        assert!(f.get().general);
        assert_eq!(f.get().allow, AnswerRules::default().allow);
        // A broken edit keeps the last good rules.
        fs::write(&path, r#"{"general": tru"#).unwrap();
        bump(&path);
        assert!(f.get().general);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Some file systems keep whole-second mtimes; make sure a rewrite shows.
    fn bump(path: &std::path::Path) {
        let t = SystemTime::now() + std::time::Duration::from_secs(fs::read_dir(path.parent().unwrap()).unwrap().count() as u64 + 2);
        fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn memory_commands_are_recognized() {
        assert_eq!(memory_command("Remember that trash day is Tuesday."), Some(MemoryCmd::Remember("trash day is Tuesday".into())));
        assert_eq!(memory_command("please remember the wifi password is on the fridge"), Some(MemoryCmd::Remember("the wifi password is on the fridge".into())));
        assert_eq!(memory_command("Forget about trash day"), Some(MemoryCmd::Forget("trash day".into())));
        assert_eq!(memory_command("what do you remember"), Some(MemoryCmd::List));
        assert_eq!(memory_command("remember"), None);
        assert_eq!(memory_command("turn on the light"), None);
        assert_eq!(memory_command("do you remember the porch light"), None);
    }

    #[test]
    fn facts_are_added_and_removed() {
        let f = add_fact("", "trash day is Tuesday").unwrap();
        assert_eq!(f, "- Trash day is Tuesday.");
        let f = add_fact(&f, "the dog's name is Biscuit").unwrap();
        assert_eq!(f, "- Trash day is Tuesday.\n- The dog's name is Biscuit.");
        assert!(add_fact(&f, "Trash day is Tuesday").is_err());
        assert!(add_fact(&f, &"x".repeat(MAX_FACTS_CHARS)).is_err());
        let (f2, removed) = remove_fact(&f, "trash day").unwrap();
        assert_eq!(removed, "Trash day is Tuesday.");
        assert_eq!(f2, "- The dog's name is Biscuit.");
        assert!(remove_fact(&f2, "the garage code").is_none());
        // Hand-written files work too: headings and plain lines.
        let hand = "# House\nGuest wifi is HomeGuest\n- Trash day is Tuesday.";
        assert_eq!(fact_lines(hand).collect::<Vec<_>>(), ["Guest wifi is HomeGuest", "Trash day is Tuesday."]);
        assert_eq!(remove_fact(hand, "guest wifi").unwrap().0, "# House\n- Trash day is Tuesday.");
    }

    #[test]
    fn replies_read_naturally() {
        assert_eq!(lower_first("Trash day is Tuesday."), "trash day is Tuesday.");
        assert_eq!(lower_first("I park on the left"), "I park on the left.");
        assert_eq!(lower_first("HOA dues are monthly"), "HOA dues are monthly.");
    }

    #[test]
    fn clock_questions_are_answered_from_the_clock() {
        assert_eq!(clock_answer("What time is it?", at()).unwrap(), "It's 3:42 PM.");
        assert_eq!(clock_answer("what's the date", at()).unwrap(), "Today is Tuesday, December 1, 2026.");
        assert_eq!(clock_answer("what day is it", at()).unwrap(), "Today is Tuesday, December 1, 2026.");
        assert_eq!(clock_answer("what year is it", at()).unwrap(), "It's 2026.");
        assert!(clock_answer("what time does the store close", at()).is_none());
        assert!(clock_answer("turn on the light", at()).is_none());
        assert_eq!(now_phrase(at()), "Tuesday, December 1, 2026, 3:42 PM");
    }

    #[test]
    fn only_time_related_sentences_get_the_clock() {
        assert!(needs_clock("how many days until Christmas"));
        assert!(needs_clock("is it too late to run the dishwasher"));
        assert!(needs_clock("what should I do this weekend"));
        assert!(!needs_clock("turn on the kitchen lights"));
        assert!(!needs_clock("what's the capital of France"));
    }

    #[test]
    fn the_command_log_rotates_and_drops_the_oldest() {
        let dir = std::env::temp_dir().join(format!("mh-log-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("voice-log.jsonl");
        // Tiny limits: every entry is ~100 bytes, so each write after the
        // first two starts a new file. Keep 2 old files.
        let log = CommandLog::with_limits(path.clone(), 150, 2);
        for i in 0..20 {
            log.write(serde_json::json!({ "heard": format!("command {i}") }));
        }
        let mut files: Vec<String> =
            fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        files.sort();
        assert_eq!(files, ["voice-log.jsonl", "voice-log.jsonl.1", "voice-log.jsonl.2"]);
        // The newest command is in the current file, the oldest ones are gone.
        assert!(fs::read_to_string(&path).unwrap().contains("command 19"));
        let all: String = files.iter().map(|f| fs::read_to_string(dir.join(f)).unwrap()).collect();
        assert!(!all.contains("\"command 0\""));
        let total: u64 = files.iter().map(|f| fs::metadata(dir.join(f)).unwrap().len()).sum();
        assert!(total <= 3 * 300, "total {total}");
        // Max 0 turns logging off.
        let off = CommandLog::with_limits(dir.join("off.jsonl"), 0, 3);
        off.write(serde_json::json!({ "heard": "x" }));
        assert!(!dir.join("off.jsonl").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_facts_file_round_trips_and_reloads() {
        let dir = std::env::temp_dir().join(format!("mh-facts-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("house-facts.md");
        let facts = Facts::open(path.clone());
        assert_eq!(facts.text(), "");
        assert!(facts.handle(&MemoryCmd::Remember("trash day is Tuesday".into())).0);
        assert_eq!(facts.text(), "- Trash day is Tuesday.");
        // A hand edit is picked up (bump the mtime so the change is visible).
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "- Trash day is Wednesday.\n").unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(2);
        fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        assert_eq!(facts.text(), "- Trash day is Wednesday.");
        let (ok, say) = facts.handle(&MemoryCmd::List);
        assert!(ok && say.contains("Wednesday"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
