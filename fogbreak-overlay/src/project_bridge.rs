//! Song Studio <-> SoundCraft project bridge (`FogbreakSongBridgePayload`, version 1).
//!
//! Song Studio describes a song in beats (quarter notes); SoundCraft keeps a sample-based
//! [`Session`]. [`load_payload`] builds a fresh session from a payload and replaces the engine's
//! document in one step (no undo entries), and [`export_payload`] reads the session back into the
//! same schema. Anything the session cannot hold, or a payload asks for that this host cannot
//! honour, is listed in the report's (or the exported payload's) `warnings`, never dropped silently.
//!
//! Pure model/engine conversion: no UI, so it is unit-tested natively. The wasm host bridge is
//! the only caller, hence the native dead-code allowance below.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use soundcraft_engine::Engine;
use soundcraft_engine::{edit, io};
use soundcraft_model::soundcraft_midi::{Note, Sequence};
use soundcraft_model::{
    AutoParam, BusId, ChannelFormat, Clip, ClipContent, Fade, FadeShape, FileFormat, INSERT_SLOTS, Insert, MarkerKind, Route, SEND_SLOTS, SendSlot,
    Session, SourceId, Track, TrackId, TrackKind,
};
use soundcraft_time::{MAX_POSITION, Samples, TICKS_PER_QUARTER, TempoMap, TimeFormat};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

/// The payload version this bridge reads and writes.
pub const PAYLOAD_VERSION: u64 = 1;

/// Session flags that remember Song Studio's own ids, so an export hands back the ids it was given.
const ID_FLAG: &str = "fogbreak.id.";
/// Most characters of a foreign id kept.
const MAX_ID_CHARS: usize = 200;
/// Largest decoded audio accepted from one source (samples per channel x channels), as imports allow.
const MAX_AUDIO_SAMPLES: f64 = (1u64 << 30) as f64;
/// Most a source may grow when resampled to the session rate (a file lying about its rate).
const MAX_RATE_EXPANSION: u64 = 128;
/// Largest `wavBase64` string accepted (about 256 MiB decoded).
const MAX_BASE64_CHARS: usize = 342 << 20;

// ---- schema ---------------------------------------------------------------------------------

/// The whole Song Studio project. `version` is checked on the raw JSON before parsing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FogbreakSongBridgePayload {
    #[serde(skip_deserializing)]
    pub version: u64,
    #[serde(deserialize_with = "de_id")]
    pub project_id: String,
    pub name: String,
    pub tempo_bpm: Option<f64>,
    pub time_signature: Option<TimeSignaturePayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    pub markers: Vec<MarkerPayload>,
    pub tracks: Vec<TrackPayload>,
    /// Export only: what the session holds that this schema cannot carry.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TimeSignaturePayload {
    pub num: Option<u32>,
    pub den: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MarkerPayload {
    #[serde(deserialize_with = "de_opt_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub beat: Option<f64>,
    /// End of a stored selection (`kind: "selection"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_beat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TrackPayload {
    #[serde(deserialize_with = "de_id")]
    pub id: String,
    pub name: String,
    /// `audio`, `instrument`, `aux`, `master` (and `midi`, which SoundCraft also has).
    pub kind: String,
    /// `[r, g, b]` on export; `[r, g, b]` or `"#RRGGBB"` on input (also read as `colorRgb`).
    #[serde(alias = "colorRgb")]
    pub color_hex_or_rgb: Option<Value>,
    pub volume_db: Option<f64>,
    pub pan: Option<f64>,
    pub mute: Option<bool>,
    pub solo: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub armed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_monitor: Option<bool>,
    /// The instrument plugin of an instrument track.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument: Option<InsertPayload>,
    pub inserts: Vec<InsertPayload>,
    pub sends: Vec<SendPayload>,
    pub automation: Vec<AutomationPayload>,
    pub audio_clips: Vec<AudioClipPayload>,
    pub midi_clips: Vec<MidiClipPayload>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InsertPayload {
    pub slot: Option<u32>,
    #[serde(default, alias = "instrumentId", alias = "pluginId")]
    pub plugin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub bypassed: Option<bool>,
    /// `{name: value}`, or an array of numbers (in the plugin's parameter order) or `{id, value}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SendPayload {
    pub slot: Option<u32>,
    #[serde(deserialize_with = "de_opt_id")]
    pub bus_track_id: Option<String>,
    pub level_db: Option<f64>,
    pub pan: Option<f64>,
    pub pre_fader: Option<bool>,
    pub muted: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutomationPayload {
    /// `volume`, `pan`, `pan2`, `mute`, `send_a_level`, `send_a_pan`, `send_a_mute`, `plugin:a:<param>`.
    pub param: String,
    pub points: Vec<AutomationPointPayload>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutomationPointPayload {
    pub beat: Option<f64>,
    pub value: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AudioClipPayload {
    #[serde(deserialize_with = "de_id")]
    pub id: String,
    pub name: String,
    pub start_beat: Option<f64>,
    pub length_beats: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fade_in_beats: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fade_out_beats: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fade_in_shape: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fade_out_shape: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wav_base64: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MidiClipPayload {
    #[serde(deserialize_with = "de_id")]
    pub id: String,
    pub name: String,
    pub start_beat: Option<f64>,
    pub length_beats: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    pub notes: Vec<NotePayload>,
}

/// A note; `startBeat` is relative to the clip start, `velocity` is MIDI 1..=127.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NotePayload {
    pub pitch: Option<f64>,
    pub start_beat: Option<f64>,
    pub duration_beats: Option<f64>,
    pub velocity: Option<f64>,
}

/// What [`load_payload`] did.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadReport {
    pub tracks: usize,
    pub clips: usize,
    pub notes: usize,
    /// Source keys (or clip ids, for clips naming no source) whose audio could not be found or decoded.
    pub missing_sources: Vec<String>,
    pub warnings: Vec<String>,
}

fn id_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.chars().take(MAX_ID_CHARS).collect()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn de_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(id_text(&Value::deserialize(d)?).unwrap_or_default())
}

fn de_opt_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(id_text(&Value::deserialize(d)?))
}

// ---- source cache ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CachedSource {
    name: String,
    bytes: Arc<Vec<u8>>,
}

/// Audio files Song Studio registered once (`audio.import_source_bytes`) for clips to name by
/// `sourceKey`. Holds the encoded file bytes; they are decoded when a payload uses them.
#[derive(Debug, Clone, Default)]
pub struct SourceCache {
    entries: HashMap<String, CachedSource>,
}

impl SourceCache {
    /// Register (or replace) the file `name` with contents `bytes` under `key`.
    pub fn insert(&mut self, key: String, name: String, bytes: Vec<u8>) {
        self.entries.insert(key, CachedSource { name, bytes: Arc::new(bytes) });
    }
    pub fn remove(&mut self, key: &str) -> bool {
        self.entries.remove(key).is_some()
    }
    pub fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    fn get(&self, key: &str) -> Option<&CachedSource> {
        self.entries.get(key)
    }
}

// ---- time -----------------------------------------------------------------------------------

fn tpq() -> f64 {
    TICKS_PER_QUARTER as f64
}

/// Quarter-note beats from the session start to samples, through the tempo map. Between two
/// ticks the position is interpolated, so sub-tick positions survive a round trip.
pub fn beat_to_samples(session: &Session, beat: f64) -> Samples {
    let ticks = if beat.is_finite() { (beat * tpq()).clamp(0.0, MAX_POSITION as f64) } else { 0.0 };
    let whole = ticks.floor();
    let tick = whole as i64;
    let a = session.tempo.tick_to_samples(tick, session.sample_rate);
    let b = session.tempo.tick_to_samples(tick.saturating_add(1), session.sample_rate);
    let at = a.saturating_add((b.saturating_sub(a) as f64 * (ticks - whole)).round() as i64);
    at.clamp(0, MAX_POSITION)
}

/// Samples to quarter-note beats from the session start, through the tempo map.
pub fn samples_to_beat(session: &Session, at: Samples) -> f64 {
    session.tempo.samples_to_ticks_f(at, session.sample_rate) / tpq()
}

fn finite(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite())
}

// ---- foreign ids ----------------------------------------------------------------------------

fn remember_id(s: &mut Session, kind: &str, model: u64, foreign: &str) {
    if !foreign.is_empty() && foreign != model.to_string() {
        s.edit.set_flag(&format!("{ID_FLAG}{kind}.{model}={foreign}"), true);
    }
}

/// Song Studio's id for the track with model id `track`, or the model id as text when the track
/// did not come from Song Studio.
pub fn track_external_id(session: &Session, track: u64) -> String {
    ForeignIds::read(session).get("track", track)
}

/// The foreign ids a session remembers, by `(kind, model id)`.
struct ForeignIds(HashMap<(String, u64), String>);

impl ForeignIds {
    fn read(s: &Session) -> Self {
        let mut map = HashMap::new();
        for flag in &s.edit.flags {
            let Some(rest) = flag.strip_prefix(ID_FLAG) else { continue };
            let Some((key, foreign)) = rest.split_once('=') else { continue };
            let Some((kind, model)) = key.split_once('.') else { continue };
            if let Ok(model) = model.parse::<u64>() {
                map.insert((kind.to_string(), model), foreign.to_string());
            }
        }
        ForeignIds(map)
    }
    fn get(&self, kind: &str, model: u64) -> String {
        self.0.get(&(kind.to_string(), model)).cloned().unwrap_or_else(|| model.to_string())
    }
    fn find(&self, kind: &str, model: u64) -> Option<&str> {
        self.0.get(&(kind.to_string(), model)).map(String::as_str)
    }
}

// ---- plugins --------------------------------------------------------------------------------

struct ParamSpec {
    id: String,
    min: f32,
    max: f32,
    default: f32,
}

struct PluginSpec {
    instrument: bool,
    params: Vec<ParamSpec>,
}

/// The built-in plugins, as `engine.plugins` lists them.
struct PluginCatalog {
    known: HashMap<String, PluginSpec>,
    available: bool,
}

impl PluginCatalog {
    fn query(engine: &mut Engine) -> Self {
        let Ok(Value::Array(list)) = engine.execute("engine.plugins", &json!({})) else {
            return PluginCatalog { known: HashMap::new(), available: false };
        };
        let known = list.iter().filter_map(Self::spec).collect();
        PluginCatalog { known, available: true }
    }

    fn spec(v: &Value) -> Option<(String, PluginSpec)> {
        let id = v.get("id")?.as_str()?.to_string();
        let num = |p: &Value, k: &str| p.get(k).and_then(Value::as_f64).map(|x| x as f32);
        let params = v
            .get("params")
            .and_then(Value::as_array)
            .map(|ps| {
                ps.iter()
                    .filter_map(|p| {
                        let id = p.get("id")?.as_str()?.to_string();
                        let (min, max) = (num(p, "min")?, num(p, "max")?);
                        Some(ParamSpec { id, min, max, default: num(p, "default").unwrap_or(min).clamp(min, max) })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let instrument = v.get("instrument").and_then(Value::as_bool).unwrap_or(false);
        Some((id, PluginSpec { instrument, params }))
    }

    /// The model insert for `p`, or `None` (with a warning) when it cannot be honoured.
    fn insert(&self, p: &InsertPayload, at: &str, warnings: &mut Vec<String>) -> Option<Insert> {
        let plugin = if !p.plugin.trim().is_empty() {
            p.plugin.trim()
        } else {
            p.preset.as_deref().unwrap_or("").trim()
        };
        if plugin.is_empty() {
            warnings.push(format!("{at}: no plugin named; the slot was left empty"));
            return None;
        }
        let mut ins = Insert::new(plugin);
        ins.bypass = p.bypassed.unwrap_or(false);
        if let Some(preset) = &p.preset {
            ins.preset = preset.clone();
        }
        if let Some(spec) = self.known.get(plugin) {
            for ps in &spec.params {
                ins.params.insert(ps.id.clone(), ps.default);
            }
            if let Some(params) = &p.params {
                apply_params(&mut ins, Some(spec), params, at, warnings);
            }
            return Some(ins);
        }
        if is_host_managed_plugin(plugin) {
            // Dream Theater / browser-hosted plugin (PolyForge, KitForge, OSS, WAM, Faust, ...):
            // drawn by Song Studio's Rack Drawer, so keep cleanly without an import warning.
            if let Some(params) = &p.params {
                apply_params(&mut ins, None, params, at, warnings);
            }
            return Some(ins);
        }
        if plugin.contains(':') || !self.available {
            // A CLAP/VST3/AU id (or no catalog at all): kept, but this host cannot check it.
            warnings.push(format!("{at}: plugin \"{plugin}\" was kept but could not be verified here; it may not load"));
            if let Some(params) = &p.params {
                apply_params(&mut ins, None, params, at, warnings);
            }
            return Some(ins);
        }
        warnings.push(format!("{at}: unknown plugin \"{plugin}\" was dropped"));
        None
    }
}

fn is_host_managed_plugin(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    soundcraft_ui_egui::panels::DEFAULT_HANDOFF_PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
}

fn apply_params(ins: &mut Insert, spec: Option<&PluginSpec>, params: &Value, at: &str, warnings: &mut Vec<String>) {
    match params {
        Value::Object(map) => map.iter().for_each(|(k, v)| set_param(ins, spec, k, v.as_f64(), at, warnings)),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                if let Some(name) = item.get("id").or_else(|| item.get("name")).and_then(Value::as_str) {
                    set_param(ins, spec, name, item.get("value").and_then(Value::as_f64), at, warnings);
                } else if let Some(ps) = spec.and_then(|s| s.params.get(i)) {
                    set_param(ins, spec, &ps.id, item.as_f64(), at, warnings);
                } else {
                    warnings.push(format!("{at}: parameter #{i} has no name and no matching plugin parameter; ignored"));
                }
            }
        }
        Value::Null => {}
        _ => warnings.push(format!("{at}: `params` must be an object or an array; ignored")),
    }
}

/// Set one parameter: a known plugin's is checked and clamped, an unverified plugin's kept as given.
fn set_param(ins: &mut Insert, spec: Option<&PluginSpec>, name: &str, value: Option<f64>, at: &str, warnings: &mut Vec<String>) {
    let Some(v) = finite(value) else {
        warnings.push(format!("{at}: parameter \"{name}\" is not a number; ignored"));
        return;
    };
    match spec {
        Some(spec) => match spec.params.iter().find(|ps| ps.id == name) {
            Some(ps) => {
                ins.params.insert(ps.id.clone(), (v as f32).clamp(ps.min, ps.max));
            }
            None => warnings.push(format!("{at}: \"{}\" has no parameter \"{name}\"; ignored", ins.plugin)),
        },
        None => {
            ins.params.insert(name.to_string(), v as f32);
        }
    }
}

// ---- load -----------------------------------------------------------------------------------

fn check_version(json: &Value) -> Result<(), String> {
    match json.get("version").and_then(Value::as_f64) {
        Some(v) if v == PAYLOAD_VERSION as f64 => Ok(()),
        Some(v) => Err(format!("Song Studio project version {v} is not supported (expected {PAYLOAD_VERSION})")),
        None => Err("Song Studio project has no numeric `version`".into()),
    }
}

fn parse_color(v: &Value) -> Option<[u8; 3]> {
    match v {
        Value::Array(a) if a.len() == 3 => {
            let mut out = [0u8; 3];
            for (o, x) in out.iter_mut().zip(a) {
                let c = x.as_f64().filter(|c| (0.0..=255.0).contains(c))?;
                *o = c.round() as u8;
            }
            Some(out)
        }
        Value::String(s) => {
            let hex = s.trim().trim_start_matches('#');
            if hex.len() != 6 || !hex.is_ascii() {
                return None;
            }
            let n = u32::from_str_radix(hex, 16).ok()?;
            Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
        }
        _ => None,
    }
}

fn track_kind(p: &TrackPayload, warnings: &mut Vec<String>) -> TrackKind {
    match p.kind.trim().to_ascii_lowercase().as_str() {
        "audio" => TrackKind::Audio,
        "instrument" => TrackKind::Instrument,
        "aux" => TrackKind::Aux,
        "master" => TrackKind::Master,
        "midi" => TrackKind::Midi,
        other => {
            let guess = if p.audio_clips.is_empty() && !p.midi_clips.is_empty() { TrackKind::Instrument } else { TrackKind::Audio };
            warnings.push(format!("track \"{}\": kind \"{other}\" is not supported; loaded as {}", p.name, guess.id()));
            guess
        }
    }
}

fn fade_shape(name: Option<&str>, at: &str, warnings: &mut Vec<String>) -> FadeShape {
    match name.map(str::trim).filter(|n| !n.is_empty()) {
        None => FadeShape::default(),
        Some(n) => FadeShape::from_id(n).unwrap_or_else(|| {
            warnings.push(format!("{at}: fade shape \"{n}\" is not supported; using {}", FadeShape::default().label()));
            FadeShape::default()
        }),
    }
}

/// Decode an audio file for a session at `rate`, refusing files an import would refuse.
fn decode_audio(name: &str, bytes: &[u8], rate: u32) -> Result<(FileFormat, craft_audio::AudioBuffer), String> {
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let (info, buf) = craft_audio::decode(bytes, ext.as_deref()).map_err(|e| e.to_string())?;
    if buf.frames() == 0 {
        return Err("no audio".into());
    }
    let from = buf.sample_rate.max(1);
    if u64::from(rate) > u64::from(from) * MAX_RATE_EXPANSION {
        return Err(format!("its {from} Hz sample rate is too low to convert to {rate} Hz"));
    }
    if buf.frames() as f64 * f64::from(buf.num_channels()) * f64::from(rate) / f64::from(from) > MAX_AUDIO_SAMPLES {
        return Err("file is too large to import".into());
    }
    Ok((FileFormat::of(&info), buf))
}

fn decode_base64(text: &str) -> Result<Vec<u8>, String> {
    let body = text.trim();
    // Accept a data URL (`data:audio/wav;base64,....`).
    let body = match body.strip_prefix("data:").and_then(|rest| rest.split_once(',')) {
        Some((_, data)) => data,
        None => body,
    };
    if body.len() > MAX_BASE64_CHARS {
        return Err("embedded audio is too large".into());
    }
    let compact: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(compact.as_bytes()).map_err(|e| format!("bad base64: {e}"))
}

/// Builds the new session from a payload.
struct Builder<'a> {
    s: Session,
    previous: Arc<Session>,
    cache: &'a SourceCache,
    plugins: PluginCatalog,
    report: LoadReport,
    /// Payload track id -> created track.
    track_ids: HashMap<String, TrackId>,
    /// Aux track -> the bus that feeds it (what sends to it target).
    aux_bus: HashMap<TrackId, BusId>,
    /// Source key -> registered source (None: already reported missing).
    sources: HashMap<String, Option<SourceId>>,
    has_master: bool,
}

impl Builder<'_> {
    fn warn(&mut self, w: String) {
        self.report.warnings.push(w);
    }

    fn timing(&mut self, p: &FogbreakSongBridgePayload) {
        let bpm = finite(p.tempo_bpm).unwrap_or(120.0);
        if self.s.tempo.set_tempo(0, bpm).is_err() {
            self.warn(format!("tempo {bpm} BPM is out of range; using {} BPM", self.s.tempo.tempo_at_tick(0)));
        }
        let ts = p.time_signature.clone().unwrap_or_default();
        let (num, den) = (ts.num.unwrap_or(4), ts.den.unwrap_or(4));
        if self.s.tempo.set_meter(0, num, den).is_err() {
            self.warn(format!("time signature {num}/{den} is not supported; using 4/4"));
            self.s.tempo = TempoMap::new(self.s.tempo.tempo_at_tick(0), 4, 4).unwrap_or_default();
        }
        if let Some(key) = p.key_signature.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
            self.s.key_signatures.push((0, key.to_string()));
        }
    }

    fn markers(&mut self, markers: &[MarkerPayload]) {
        for m in markers {
            let start = beat_to_samples(&self.s, finite(m.beat).unwrap_or(0.0));
            let kind = match m.kind.as_deref().map(str::to_ascii_lowercase).as_deref() {
                None | Some("" | "marker") => MarkerKind::Marker,
                Some("selection") => MarkerKind::Selection,
                Some("none") => MarkerKind::None,
                Some(other) => {
                    self.warn(format!("marker \"{}\": kind \"{other}\" is kept as a plain marker", m.name));
                    MarkerKind::Marker
                }
            };
            let end = match (kind, finite(m.end_beat)) {
                (MarkerKind::Selection, Some(e)) => beat_to_samples(&self.s, e),
                _ => start,
            };
            let id = self.s.add_marker(&m.name, kind, start, end);
            if let Some(foreign) = &m.id {
                remember_id(&mut self.s, "marker", id.0, foreign);
            }
        }
    }

    /// Resolve (and register once) the audio a clip plays.
    fn source(&mut self, c: &AudioClipPayload, at: &str) -> Option<SourceId> {
        let key = c.source_key.as_deref().map(str::trim).filter(|k| !k.is_empty()).map(str::to_string);
        if let Some(found) = key.as_ref().and_then(|k| self.sources.get(k)) {
            return *found;
        }
        let label = key.clone().unwrap_or_else(|| format!("clip {}", c.id));
        let result = self.register(c, key.as_deref());
        let id = match result {
            Ok(id) => Some(id),
            Err(why) => {
                self.report.missing_sources.push(label.clone());
                self.warn(format!("{at}: audio \"{label}\" {why}; the clip was not placed"));
                None
            }
        };
        if let Some(k) = key {
            self.sources.insert(k, id);
        }
        id
    }

    fn register(&mut self, c: &AudioClipPayload, key: Option<&str>) -> Result<SourceId, String> {
        let rate = self.s.sample_rate.hz();
        let fallback = || c.source_name.clone().filter(|n| !n.is_empty()).or_else(|| key.map(str::to_string)).unwrap_or_else(|| c.name.clone());
        let (name, bytes) = if let Some(b64) = c.wav_base64.as_deref().filter(|b| !b.trim().is_empty()) {
            (fallback(), Arc::new(decode_base64(b64).map_err(|e| format!("could not be read ({e})"))?))
        } else if let Some(cached) = key.and_then(|k| self.cache.get(k)) {
            (cached.name.clone(), Arc::clone(&cached.bytes))
        } else if let Some(id) = key.and_then(|k| self.reuse_previous(k)) {
            return Ok(id);
        } else {
            return Err(if key.is_some() { "was not registered".into() } else { "has no sourceKey or wavBase64".into() });
        };
        let (format, buf) = decode_audio(&name, &bytes, rate).map_err(|e| format!("could not be decoded ({e})"))?;
        let id = io::add_source(&mut self.s, &name, buf, None, format);
        if let Some(k) = key {
            remember_id(&mut self.s, "source", id.0, k);
        }
        Ok(id)
    }

    /// A source of the document being replaced whose key, path or name is `key` (an exported
    /// payload names its sources so): its decoded audio is shared, not decoded again.
    fn reuse_previous(&mut self, key: &str) -> Option<SourceId> {
        let ids = ForeignIds::read(&self.previous);
        let prev = Arc::clone(&self.previous);
        let src = prev
            .sources
            .iter()
            .find(|x| ids.find("source", x.id.0) == Some(key))
            .or_else(|| prev.sources.iter().find(|x| x.path == key))
            .or_else(|| prev.sources.iter().find(|x| x.name == key))?;
        let audio = prev.pool.get(src.id)?;
        let id = SourceId(self.s.alloc());
        let mut meta = src.clone();
        meta.id = id;
        self.s.sources.push(meta);
        self.s.pool.insert(id, Arc::clone(audio));
        remember_id(&mut self.s, "source", id.0, key);
        Some(id)
    }

    /// Create the track (empty) and return its id, or `None` for a second master.
    fn create_track(&mut self, p: &TrackPayload, sources: &[Option<SourceId>]) -> Option<TrackId> {
        let mut warnings = Vec::new();
        let kind = track_kind(p, &mut warnings);
        self.report.warnings.append(&mut warnings);
        if kind == TrackKind::Master {
            if self.has_master {
                self.warn(format!("track \"{}\": only one master track is supported; this one was dropped", p.name));
                return None;
            }
            self.has_master = true;
        }
        let format = match kind {
            TrackKind::Audio => {
                let widest = sources.iter().flatten().filter_map(|id| self.s.source(*id)).map(|x| usize::from(x.channels)).max();
                widest.map_or(ChannelFormat::Stereo, ChannelFormat::for_channels)
            }
            TrackKind::Master => self.s.main_format(),
            _ => ChannelFormat::Stereo,
        };
        let name = p.name.trim();
        let id = self.s.add_track(kind, format, (!name.is_empty()).then_some(name));
        if let Some(t) = self.s.track(id).filter(|t| !name.is_empty() && t.name != name) {
            let w = format!("track \"{name}\" was renamed \"{}\" (track names must be unique)", t.name);
            self.warn(w);
        }
        if kind == TrackKind::Aux {
            let bus_name = self.s.track(id).map(|t| t.name.clone()).unwrap_or_default();
            let bus = self.s.add_bus(&bus_name, ChannelFormat::Stereo);
            if let Some(t) = self.s.track_mut(id) {
                t.mixer.input = Route::Bus(bus);
            }
            self.aux_bus.insert(id, bus);
        }
        if !p.id.is_empty() {
            if self.track_ids.contains_key(&p.id) {
                self.warn(format!("track id \"{}\" is used twice; sends to it reach the first", p.id));
            } else {
                self.track_ids.insert(p.id.clone(), id);
            }
            remember_id(&mut self.s, "track", id.0, &p.id);
        }
        self.report.tracks += 1;
        Some(id)
    }

    fn mixer(&mut self, id: TrackId, p: &TrackPayload) {
        let at = format!("track \"{}\"", p.name);
        let mut warnings = Vec::new();
        let color = match &p.color_hex_or_rgb {
            None | Some(Value::Null) => None,
            Some(v) => {
                let c = parse_color(v);
                if c.is_none() {
                    warnings.push(format!("{at}: colour {v} is not [r, g, b] or \"#RRGGBB\"; the default was used"));
                }
                c
            }
        };
        let instrument = match (&p.instrument, self.s.track(id).map(|t| t.kind)) {
            (Some(ins), Some(TrackKind::Instrument)) => self.plugins.insert(ins, &format!("{at} instrument"), &mut warnings),
            (None, Some(TrackKind::Instrument)) => self.plugins.known.contains_key("subtractive_synth").then(|| Insert::new("subtractive_synth")),
            (Some(_), _) => {
                warnings.push(format!("{at}: only instrument tracks hold an instrument; it was dropped"));
                None
            }
            (None, _) => None,
        };
        if let Some(ins) = instrument.as_ref().filter(|i| self.plugins.known.get(&i.plugin).is_some_and(|s| !s.instrument)) {
            warnings.push(format!("{at}: \"{}\" is an effect, not an instrument; it makes no sound from MIDI", ins.plugin));
        }
        let inserts = self.inserts(&p.inserts, &at, &mut warnings);
        let Some(t) = self.s.track_mut(id) else { return };
        if let Some(c) = color {
            t.color = c;
        }
        if instrument.is_some() {
            t.instrument = instrument;
        }
        apply_fader(t, p, &at, &mut warnings);
        for (slot, ins) in inserts {
            if let Some(s) = t.mixer.inserts.get_mut(slot) {
                *s = Some(ins);
            }
        }
        self.report.warnings.append(&mut warnings);
    }

    fn inserts(&self, list: &[InsertPayload], at: &str, warnings: &mut Vec<String>) -> Vec<(usize, Insert)> {
        let mut out: Vec<(usize, Insert)> = Vec::new();
        for p in list {
            let slot = match p.slot {
                Some(s) => usize::try_from(s).unwrap_or(usize::MAX),
                None => (0..INSERT_SLOTS).find(|s| !out.iter().any(|(o, _)| o == s)).unwrap_or(usize::MAX),
            };
            let label = format!("{at} insert {}", slot.saturating_add(1));
            if slot >= INSERT_SLOTS {
                warnings.push(format!("{at}: insert \"{}\" has no free slot 1..{INSERT_SLOTS}; dropped", p.plugin));
                continue;
            }
            if out.iter().any(|(o, _)| *o == slot) {
                warnings.push(format!("{label}: slot given twice; \"{}\" replaced the earlier plugin", p.plugin));
                out.retain(|(o, _)| *o != slot);
            }
            if let Some(ins) = self.plugins.insert(p, &label, warnings) {
                out.push((slot, ins));
            }
        }
        out
    }

    fn sends(&mut self, id: TrackId, p: &TrackPayload) {
        let at = format!("track \"{}\"", p.name);
        let mut placed: Vec<(usize, SendSlot)> = Vec::new();
        for (i, sp) in p.sends.iter().enumerate() {
            let target = sp.bus_track_id.as_ref().and_then(|b| self.track_ids.get(b)).copied();
            let Some(bus) = target.and_then(|t| self.aux_bus.get(&t)).copied() else {
                let named = sp.bus_track_id.clone().unwrap_or_else(|| "(none)".into());
                self.warn(format!("{at}: send {} targets \"{named}\", which is not an aux track here; dropped", i + 1));
                continue;
            };
            if target == Some(id) {
                self.warn(format!("{at}: send {} feeds the track itself; dropped", i + 1));
                continue;
            }
            let slot = match sp.slot {
                Some(s) => usize::try_from(s).unwrap_or(usize::MAX),
                None => (0..SEND_SLOTS).find(|s| !placed.iter().any(|(o, _)| o == s)).unwrap_or(usize::MAX),
            };
            if slot >= SEND_SLOTS || placed.iter().any(|(o, _)| *o == slot) {
                self.warn(format!("{at}: send {} has no free slot 1..{SEND_SLOTS}; dropped", i + 1));
                continue;
            }
            let mut send = SendSlot::new(Route::Bus(bus));
            send.level_db = finite(sp.level_db).unwrap_or(0.0) as f32;
            send.pan = finite(sp.pan).unwrap_or(0.0) as f32;
            send.pre_fader = sp.pre_fader.unwrap_or(false);
            send.mute = sp.muted.unwrap_or(false);
            placed.push((slot, send));
        }
        if let Some(t) = self.s.track_mut(id) {
            for (slot, send) in placed {
                if let Some(x) = t.mixer.sends.get_mut(slot) {
                    *x = Some(send);
                }
            }
        }
    }

    fn automation(&mut self, id: TrackId, p: &TrackPayload) {
        for lane in &p.automation {
            let Some(param) = AutoParam::parse(&lane.param) else {
                self.warn(format!("track \"{}\": automation parameter \"{}\" is not supported; dropped", p.name, lane.param));
                continue;
            };
            let points: Vec<(Samples, f32)> =
                lane.points.iter().filter_map(|pt| Some((beat_to_samples(&self.s, finite(pt.beat)?), finite(pt.value)? as f32))).collect();
            if points.len() < lane.points.len() {
                self.warn(format!(
                    "track \"{}\": {} automation point(s) without a beat or value were dropped",
                    p.name,
                    lane.points.len() - points.len()
                ));
            }
            if let Some(t) = self.s.track_mut(id) {
                let l = t.lane_mut(&param);
                for (at, v) in points {
                    l.set_point(at, v);
                }
            }
        }
    }

    /// Place `clip` on `track`, warning when it covers clips placed before it.
    fn place(&mut self, track: TrackId, clip: Clip, foreign: &str, at: &str) {
        let range = clip.range();
        // One sample of overlap is beat/sample rounding between adjacent clips, not a real overlap.
        let covered =
            self.s.track(track).map_or(0, |t| t.clips().iter().filter(|c| c.range().intersect(&range).is_some_and(|r| r.len() > 1)).count());
        if covered > 0 {
            self.warn(format!("{at}: overlaps {covered} earlier clip(s) on the track, which were trimmed"));
        }
        remember_id(&mut self.s, "clip", clip.id.0, foreign);
        edit::place_clip(&mut self.s, track, clip);
        self.report.clips += 1;
    }

    fn audio_clip(&mut self, track: TrackId, c: &AudioClipPayload, source: SourceId, at: &str) {
        let mut warnings = Vec::new();
        let frames = self.s.source(source).map_or(1, |x| i64::try_from(x.frames).unwrap_or(i64::MAX)).max(1);
        let offset = self.s.sample_rate.samples(finite(c.offset_seconds).unwrap_or(0.0).max(0.0)).clamp(0, frames - 1);
        let start_beat = finite(c.start_beat).unwrap_or(0.0).max(0.0);
        let start = beat_to_samples(&self.s, start_beat);
        let length = match finite(c.length_beats).filter(|l| *l > 0.0) {
            Some(len) => beat_to_samples(&self.s, start_beat + len).saturating_sub(start),
            None => frames - offset,
        }
        .max(1);
        let name = if c.name.is_empty() { self.s.source(source).map(|x| x.name.clone()).unwrap_or_default() } else { c.name.clone() };
        let id = self.s.new_clip_id();
        let mut clip = Clip::audio(id, name, source, offset, start, length);
        clip.gain_db = finite(c.gain_db).unwrap_or(0.0).clamp(-144.0, 36.0) as f32;
        clip.muted = c.muted.unwrap_or(false);
        let end_beat = samples_to_beat(&self.s, clip.end());
        if let Some(f) = finite(c.fade_in_beats).filter(|f| *f > 0.0) {
            let len = beat_to_samples(&self.s, start_beat + f).saturating_sub(start).clamp(0, length);
            clip.fade_in = Fade { len, shape: fade_shape(c.fade_in_shape.as_deref(), at, &mut warnings), curvature: 0.0 };
        }
        if let Some(f) = finite(c.fade_out_beats).filter(|f| *f > 0.0) {
            let len = clip.end().saturating_sub(beat_to_samples(&self.s, (end_beat - f).max(0.0))).clamp(0, length);
            clip.fade_out = Fade { len, shape: fade_shape(c.fade_out_shape.as_deref(), at, &mut warnings), curvature: 0.0 };
        }
        self.report.warnings.append(&mut warnings);
        self.place(track, clip, &c.id, at);
    }

    fn midi_clip(&mut self, track: TrackId, c: &MidiClipPayload, at: &str) {
        let mut seq = Sequence::default();
        let mut dropped = 0usize;
        for n in &c.notes {
            let (Some(pitch), Some(start)) = (finite(n.pitch), finite(n.start_beat)) else {
                dropped += 1;
                continue;
            };
            if !(0.0..=127.0).contains(&pitch.round()) || start < 0.0 {
                dropped += 1;
                continue;
            }
            let length = (finite(n.duration_beats).unwrap_or(0.25) * tpq()).round().clamp(1.0, MAX_POSITION as f64) as i64;
            seq.notes.push(Note {
                pitch: pitch.round() as u8,
                velocity: finite(n.velocity).unwrap_or(100.0).round().clamp(1.0, 127.0) as u8,
                release_velocity: 64,
                channel: 0,
                start: (start * tpq()).round().min(MAX_POSITION as f64) as i64,
                length,
            });
        }
        if dropped > 0 {
            self.warn(format!("{at}: {dropped} note(s) without a pitch 0..127 or a start at or after the clip start were dropped"));
        }
        seq.sort();
        let start_beat = finite(c.start_beat).unwrap_or(0.0).max(0.0);
        let notes_end = seq.end_tick() as f64 / tpq();
        let len_beats = finite(c.length_beats).filter(|l| *l > 0.0).unwrap_or_else(|| notes_end.max(1.0));
        let start = beat_to_samples(&self.s, start_beat);
        let length = beat_to_samples(&self.s, start_beat + len_beats).saturating_sub(start).max(1);
        let name = if c.name.is_empty() { self.s.track(track).map(|t| t.name.clone()).unwrap_or_default() } else { c.name.clone() };
        let id = self.s.new_clip_id();
        self.report.notes += seq.notes.len();
        let mut clip = Clip::midi(id, name, start, length, seq);
        clip.muted = c.muted.unwrap_or(false);
        self.place(track, clip, &c.id, at);
    }

    fn clips(&mut self, id: TrackId, p: &TrackPayload, sources: &[Option<SourceId>]) {
        let kind = self.s.track(id).map(|t| t.kind).unwrap_or_default();
        let at = |what: &str, cid: &str| format!("track \"{}\" {what} clip \"{cid}\"", p.name);
        if kind == TrackKind::Audio {
            for (c, src) in p.audio_clips.iter().zip(sources) {
                if let Some(src) = src {
                    self.audio_clip(id, c, *src, &at("audio", &c.id));
                }
            }
        } else if !p.audio_clips.is_empty() {
            self.warn(format!("track \"{}\": {} audio clip(s) on a {} track were dropped", p.name, p.audio_clips.len(), kind.id()));
        }
        if kind.is_midi() {
            for c in &p.midi_clips {
                self.midi_clip(id, c, &at("MIDI", &c.id));
            }
        } else if !p.midi_clips.is_empty() {
            self.warn(format!("track \"{}\": {} MIDI clip(s) on a {} track were dropped", p.name, p.midi_clips.len(), kind.id()));
        }
    }

    fn tracks(&mut self, tracks: &[TrackPayload]) {
        let mut made = Vec::new();
        for p in tracks {
            // Audio is resolved first: an audio track takes the width of its widest source.
            let sources: Vec<Option<SourceId>> = if p.kind.trim().eq_ignore_ascii_case("audio") || p.kind.trim().is_empty() {
                p.audio_clips.iter().enumerate().map(|(i, c)| self.source(c, &format!("track \"{}\" audio clip {}", p.name, i + 1))).collect()
            } else {
                Vec::new()
            };
            if let Some(id) = self.create_track(p, &sources) {
                made.push((id, p, sources));
            }
        }
        // Sends resolve aux tracks by id, so every track exists before any mixer is filled.
        for (id, p, sources) in made {
            self.mixer(id, p);
            self.sends(id, p);
            self.automation(id, p);
            self.clips(id, p, &sources);
        }
    }
}

fn apply_fader(t: &mut Track, p: &TrackPayload, at: &str, warnings: &mut Vec<String>) {
    t.mixer.volume_db = finite(p.volume_db).unwrap_or(0.0).clamp(-144.0, 12.0) as f32;
    t.mixer.mute = p.mute.unwrap_or(false);
    t.mixer.solo = p.solo.unwrap_or(false);
    t.mixer.record_arm = p.armed.unwrap_or(false);
    t.mixer.input_monitor = p.input_monitor.unwrap_or(false);
    let pan = finite(p.pan).unwrap_or(0.0).clamp(-1.0, 1.0) as f32;
    match t.mixer.pan.len() {
        1 => t.mixer.pan = vec![pan],
        // A stereo track's two pans move together as a balance: 0 is hard left/right.
        2 => t.mixer.pan = vec![(2.0 * pan - 1.0).clamp(-1.0, 1.0), (2.0 * pan + 1.0).clamp(-1.0, 1.0)],
        _ if pan != 0.0 => warnings.push(format!("{at}: pan applies to mono and stereo tracks only; ignored")),
        _ => {}
    }
    if (t.mixer.record_arm || t.mixer.input_monitor) && !t.kind.has_playlist() {
        warnings.push(format!("{at}: only audio, MIDI and instrument tracks record; arm/monitor ignored"));
        t.mixer.record_arm = false;
        t.mixer.input_monitor = false;
    }
}

/// Load a Song Studio project into `engine`, replacing its session in one step (no undo entries,
/// history cleared, as opening a session does). Fails only when the payload cannot be read or its
/// version is not 1; anything else that cannot be honoured is listed in the report.
pub fn load_payload(engine: &mut Engine, json: &Value, sources: &SourceCache) -> Result<LoadReport, String> {
    check_version(json)?;
    let payload: FogbreakSongBridgePayload = serde_json::from_value(json.clone()).map_err(|e| format!("Song Studio project: {e}"))?;
    let previous = engine.session_arc();
    let name = if payload.name.trim().is_empty() { "Untitled".to_string() } else { payload.name.trim().to_string() };
    let mut s = Session::new(name, previous.sample_rate);
    s.edit.main_counter = TimeFormat::BarsBeats;
    if !payload.project_id.is_empty() {
        s.edit.set_flag(&format!("{ID_FLAG}project.0={}", payload.project_id), true);
    }
    let plugins = PluginCatalog::query(engine);
    let mut b = Builder {
        s,
        previous,
        cache: sources,
        plugins,
        report: LoadReport::default(),
        track_ids: HashMap::new(),
        aux_bus: HashMap::new(),
        sources: HashMap::new(),
        has_master: false,
    };
    if !b.plugins.available {
        b.warn("the plugin list could not be read; plugins were kept unverified".into());
    }
    b.timing(&payload);
    b.markers(&payload.markers);
    b.tracks(&payload.tracks);
    let Builder { mut s, report, .. } = b;
    s.sanitize();
    engine.replace_session(s);
    // Not a file: a save asks where to write instead of overwriting the previous document's path.
    engine.path = None;
    for m in &report.missing_sources {
        engine.message(format!("missing media: {m}"));
    }
    Ok(report)
}

// ---- export ---------------------------------------------------------------------------------

fn auto_param_id(p: &AutoParam) -> String {
    let letter = |i: u8| char::from(b'a'.saturating_add(i.min(25)));
    match p {
        AutoParam::Volume => "volume".into(),
        AutoParam::Pan(0) => "pan".into(),
        AutoParam::Pan(i) => format!("pan{}", u16::from(*i) + 1),
        AutoParam::Mute => "mute".into(),
        AutoParam::SendLevel(i) => format!("send_{}_level", letter(*i)),
        AutoParam::SendPan(i) => format!("send_{}_pan", letter(*i)),
        AutoParam::SendMute(i) => format!("send_{}_mute", letter(*i)),
        AutoParam::Plugin { slot, param } => format!("plugin:{}:{param}", letter(*slot)),
    }
}

fn export_insert(slot: usize, ins: &Insert) -> InsertPayload {
    let params: serde_json::Map<String, Value> = ins.params.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    InsertPayload {
        slot: u32::try_from(slot).ok(),
        plugin: ins.plugin.clone(),
        preset: (!ins.preset.is_empty()).then(|| ins.preset.clone()),
        bypassed: Some(ins.bypass),
        params: Some(Value::Object(params)),
    }
}

struct Exporter<'a> {
    s: &'a Session,
    ids: ForeignIds,
    /// Bus -> the payload id of the aux track it feeds.
    bus_track: BTreeMap<BusId, String>,
    warnings: Vec<String>,
}

impl Exporter<'_> {
    fn beats(&self, at: Samples) -> f64 {
        samples_to_beat(self.s, at)
    }

    fn markers(&self) -> Vec<MarkerPayload> {
        self.s
            .markers
            .iter()
            .filter(|m| m.track.is_none() || m.kind != MarkerKind::None)
            .map(|m| MarkerPayload {
                id: Some(self.ids.get("marker", m.id.0)),
                name: m.name.clone(),
                beat: Some(self.beats(m.start)),
                end_beat: (m.kind == MarkerKind::Selection).then(|| self.beats(m.end)),
                kind: Some(match m.kind {
                    MarkerKind::Marker => "marker".into(),
                    MarkerKind::Selection => "selection".into(),
                    MarkerKind::None => "none".into(),
                }),
            })
            .collect()
    }

    fn audio_clip(&mut self, t: &Track, c: &Clip, source: SourceId, offset: Samples) -> AudioClipPayload {
        if !c.gain_env.is_empty() {
            self.warnings.push(format!("track \"{}\" clip \"{}\": its clip gain line is not exported", t.name, c.name));
        }
        if (c.stretch - 1.0).abs() > f64::EPSILON {
            self.warnings.push(format!("track \"{}\" clip \"{}\": its time stretch is not exported", t.name, c.name));
        }
        let src = self.s.source(source);
        let key = self.ids.find("source", source.0).map(str::to_string).or_else(|| src.map(|x| x.path.clone()));
        let (start, end) = (self.beats(c.start), self.beats(c.end()));
        let fade = |f: &Fade, edge: Samples, inward: Samples| (f.len > 0).then(|| (self.beats(edge) - self.beats(inward)).abs());
        AudioClipPayload {
            id: self.ids.get("clip", c.id.0),
            name: c.name.clone(),
            start_beat: Some(start),
            length_beats: Some(end - start),
            offset_seconds: Some(self.s.sample_rate.seconds(offset)),
            gain_db: Some(f64::from(c.gain_db)),
            muted: Some(c.muted),
            fade_in_beats: fade(&c.fade_in, c.start.saturating_add(c.fade_in.len), c.start),
            fade_out_beats: fade(&c.fade_out, c.end(), c.end().saturating_sub(c.fade_out.len)),
            fade_in_shape: (c.fade_in.len > 0).then(|| c.fade_in.shape.label().to_string()),
            fade_out_shape: (c.fade_out.len > 0).then(|| c.fade_out.shape.label().to_string()),
            source_key: key,
            source_name: src.map(|x| x.name.clone()),
            wav_base64: None,
        }
    }

    fn midi_clip(&mut self, t: &Track, c: &Clip, seq: &Sequence) -> MidiClipPayload {
        if !seq.ctrls.is_empty() || !seq.sysex.is_empty() {
            self.warnings.push(format!("track \"{}\" clip \"{}\": controller and SysEx events are not exported", t.name, c.name));
        }
        let (start, end) = (self.beats(c.start), self.beats(c.end()));
        MidiClipPayload {
            id: self.ids.get("clip", c.id.0),
            name: c.name.clone(),
            start_beat: Some(start),
            length_beats: Some(end - start),
            muted: Some(c.muted),
            notes: seq
                .notes
                .iter()
                .map(|n| NotePayload {
                    pitch: Some(f64::from(n.pitch)),
                    start_beat: Some(n.start as f64 / tpq()),
                    duration_beats: Some(n.length as f64 / tpq()),
                    velocity: Some(f64::from(n.velocity)),
                })
                .collect(),
        }
    }

    fn sends(&mut self, t: &Track) -> Vec<SendPayload> {
        let mut out = Vec::new();
        for (slot, send) in t.mixer.sends.iter().enumerate() {
            let Some(send) = send else { continue };
            let target = match &send.target {
                Route::Bus(b) => self.bus_track.get(b).cloned(),
                _ => None,
            };
            if target.is_none() {
                self.warnings.push(format!("track \"{}\": send {} does not feed an aux track and is not exported", t.name, slot + 1));
                continue;
            }
            out.push(SendPayload {
                slot: u32::try_from(slot).ok(),
                bus_track_id: target,
                level_db: Some(f64::from(send.level_db)),
                pan: Some(f64::from(send.pan)),
                pre_fader: Some(send.pre_fader),
                muted: Some(send.mute),
            });
        }
        out
    }

    fn mixer_warnings(&mut self, t: &Track) {
        let m = &t.mixer;
        let mut lost = Vec::new();
        if t.kind != TrackKind::Master && t.kind != TrackKind::Aux && m.output != Route::Main {
            lost.push("output routing");
        }
        if m.phase_invert {
            lost.push("phase invert");
        }
        if m.trim_db != 0.0 {
            lost.push("trim");
        }
        if t.inactive {
            lost.push("inactive state");
        }
        if !lost.is_empty() {
            self.warnings.push(format!("track \"{}\": {} not exported", t.name, lost.join(", ")));
        }
    }

    fn track(&mut self, t: &Track) -> Option<TrackPayload> {
        let kind = match t.kind {
            TrackKind::Audio | TrackKind::Instrument | TrackKind::Aux | TrackKind::Master | TrackKind::Midi => t.kind.id(),
            TrackKind::Vca | TrackKind::Folder | TrackKind::Video => {
                self.warnings.push(format!("track \"{}\": {} tracks are not exported", t.name, t.kind.label()));
                return None;
            }
        };
        self.mixer_warnings(t);
        let mut audio_clips = Vec::new();
        let mut midi_clips = Vec::new();
        for c in t.clips() {
            match &c.content {
                ClipContent::Audio { source, offset } => audio_clips.push(self.audio_clip(t, c, *source, *offset)),
                ClipContent::Midi { sequence } => midi_clips.push(self.midi_clip(t, c, sequence)),
                ClipContent::Video { .. } => {}
            }
        }
        let pan = if t.mixer.pan.is_empty() { 0.0 } else { t.mixer.pan.iter().map(|p| f64::from(*p)).sum::<f64>() / t.mixer.pan.len() as f64 };
        Some(TrackPayload {
            id: self.ids.get("track", t.id.0),
            name: t.name.clone(),
            kind: kind.to_string(),
            color_hex_or_rgb: Some(json!(t.color)),
            volume_db: Some(f64::from(t.mixer.volume_db)),
            pan: Some(pan),
            mute: Some(t.mixer.mute),
            solo: Some(t.mixer.solo),
            armed: Some(t.mixer.record_arm),
            input_monitor: Some(t.mixer.input_monitor),
            instrument: t.instrument.as_ref().map(|i| export_insert(0, i)),
            inserts: t.mixer.inserts.iter().enumerate().filter_map(|(i, x)| x.as_ref().map(|x| export_insert(i, x))).collect(),
            sends: self.sends(t),
            automation: t
                .automation
                .iter()
                .map(|l| AutomationPayload {
                    param: auto_param_id(&l.param),
                    points: l
                        .points
                        .iter()
                        .map(|p| AutomationPointPayload { beat: Some(self.beats(p.at)), value: Some(f64::from(p.value)) })
                        .collect(),
                })
                .collect(),
            audio_clips,
            midi_clips,
        })
    }
}

/// The engine's session as a Song Studio project. Audio clips name their source (`sourceKey`,
/// the key it was loaded under or its session path) but carry no audio bytes.
pub fn export_payload(engine: &Engine) -> Value {
    let s = engine.session();
    let ids = ForeignIds::read(s);
    let bus_track = s
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Aux)
        .filter_map(|t| match t.mixer.input {
            Route::Bus(b) => Some((b, ids.get("track", t.id.0))),
            _ => None,
        })
        .collect();
    let mut x = Exporter { s, ids, bus_track, warnings: Vec::new() };
    if s.tempo.tempos().len() > 1 || s.tempo.meters().len() > 1 {
        x.warnings.push("only the first tempo and time signature are exported".into());
    }
    if s.key_signatures.len() > 1 {
        x.warnings.push("only the first key signature is exported".into());
    }
    let tracks = s.tracks.iter().filter_map(|t| x.track(t)).collect();
    let meter = s.tempo.meter_at_tick(0);
    let payload = FogbreakSongBridgePayload {
        version: PAYLOAD_VERSION,
        project_id: x.ids.find("project", 0).map(str::to_string).unwrap_or_default(),
        name: s.name.clone(),
        tempo_bpm: Some(s.tempo.tempo_at_tick(0)),
        time_signature: Some(TimeSignaturePayload { num: Some(meter.numerator), den: Some(meter.denominator) }),
        key_signature: s.key_signatures.first().map(|(_, k)| k.clone()),
        rev: Some(engine.revision),
        markers: x.markers(),
        tracks,
        warnings: x.warnings,
    };
    serde_json::to_value(payload).unwrap_or_else(|e| json!({"version": PAYLOAD_VERSION, "error": e.to_string()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_audio::{AudioBuffer, EncodeOptions, encode};

    fn tracks(v: &Value) -> &Vec<Value> {
        v["tracks"].as_array().unwrap()
    }

    fn count(v: &Value, key: &str) -> usize {
        tracks(v).iter().map(|t| t[key].as_array().map_or(0, Vec::len)).sum()
    }

    fn notes(v: &Value) -> usize {
        tracks(v).iter().flat_map(|t| t["midiClips"].as_array().unwrap()).map(|c| c["notes"].as_array().unwrap().len()).sum()
    }

    fn field(v: &Value, key: &str) -> Vec<Value> {
        tracks(v).iter().map(|t| t[key].clone()).collect()
    }

    #[test]
    fn demo_round_trips_through_the_payload() {
        let mut e = soundcraft_engine::demo::demo_engine();
        let first = export_payload(&e);
        let report = load_payload(&mut e, &first, &SourceCache::default()).unwrap();
        assert!(report.missing_sources.is_empty(), "{report:?}");
        assert!(!e.can_undo());
        let second = export_payload(&e);
        assert_eq!(tracks(&second).len(), tracks(&first).len());
        for key in ["name", "kind", "colorHexOrRgb", "mute", "solo", "id"] {
            assert_eq!(field(&second, key), field(&first, key), "{key}");
        }
        assert!(count(&first, "audioClips") > 0 && count(&first, "midiClips") > 0);
        assert_eq!(count(&second, "audioClips"), count(&first, "audioClips"));
        assert_eq!(count(&second, "midiClips"), count(&first, "midiClips"));
        assert!(notes(&first) > 0);
        assert_eq!(notes(&second), notes(&first));
        assert_eq!(second["markers"].as_array().map(Vec::len), first["markers"].as_array().map(Vec::len));
        let names = |v: &Value| v["markers"].as_array().unwrap().iter().map(|m| m["name"].clone()).collect::<Vec<_>>();
        assert_eq!(names(&second), names(&first));
        assert!((second["tempoBpm"].as_f64().unwrap() - first["tempoBpm"].as_f64().unwrap()).abs() < 1e-6);
        // Sends still reach the aux track they named, and clip positions survive within a sample.
        assert_eq!(count(&second, "sends"), count(&first, "sends"));
        let starts = |v: &Value| {
            tracks(v).iter().flat_map(|t| t["audioClips"].as_array().unwrap().iter().map(|c| c["startBeat"].as_f64().unwrap())).collect::<Vec<_>>()
        };
        let beat_per_sample = 104.0 / 60.0 / 48_000.0;
        for (a, b) in starts(&first).iter().zip(starts(&second)) {
            assert!((a - b).abs() <= beat_per_sample, "{a} vs {b}");
        }
    }

    fn wav_base64() -> String {
        let mut buf = AudioBuffer::new(48_000, 1, 4_800);
        buf.channels[0].iter_mut().enumerate().for_each(|(i, x)| *x = (i as f32 * 0.05).sin() * 0.5);
        base64::engine::general_purpose::STANDARD.encode(encode(&buf, &EncodeOptions::default()).unwrap())
    }

    #[test]
    fn a_song_studio_project_loads_without_undo_steps() {
        let payload = json!({
            "version": 1, "projectId": "p1", "name": "Sketch", "tempoBpm": 90, "timeSignature": {"num": 3, "den": 4},
            "markers": [{"id": "m1", "name": "Verse", "beat": 4}],
            "tracks": [
                {"id": "keys", "name": "Keys", "kind": "instrument", "colorHexOrRgb": "#3366CC", "volumeDb": -6,
                 "midiClips": [{"id": "c1", "name": "Chords", "startBeat": 0, "lengthBeats": 4,
                   "notes": [{"pitch": 60, "startBeat": 0, "durationBeats": 1, "velocity": 100},
                             {"pitch": 64, "startBeat": 1, "durationBeats": 1, "velocity": 90},
                             {"pitch": 67, "startBeat": 2, "durationBeats": 1, "velocity": 80}]}]},
                {"id": "vox", "name": "Vox", "kind": "audio", "colorHexOrRgb": [200, 10, 10], "pan": -0.5,
                 "sends": [{"slot": 0, "busTrackId": "verb", "levelDb": -12}],
                 "audioClips": [{"id": "a1", "name": "Take", "startBeat": 2, "lengthBeats": 0.5, "fadeInBeats": 0.1, "wavBase64": wav_base64()}]},
                {"id": "verb", "name": "Verb", "kind": "aux", "inserts": [{"slot": 0, "plugin": "plate_reverb"}]}
            ]
        });
        let mut e = Engine::default();
        let report = load_payload(&mut e, &payload, &SourceCache::default()).unwrap();
        assert_eq!(report.tracks, 3);
        assert_eq!(report.clips, 2);
        assert_eq!(report.notes, 3);
        assert!(report.missing_sources.is_empty(), "{report:?}");
        assert!(!e.can_undo());
        let s = e.session();
        let vox = s.track_by_name("Vox").unwrap();
        assert_eq!(vox.color, [200, 10, 10]);
        let clip = &vox.clips()[0];
        assert!(clip.source().is_some_and(|id| s.pool.contains(id)));
        assert!(clip.fade_in.len > 0 && clip.fade_in.len < clip.length);
        // The send reaches the aux track through the bus feeding it.
        let verb = s.track_by_name("Verb").unwrap();
        assert_eq!(vox.mixer.sends[0].as_ref().map(|x| &x.target), Some(&verb.mixer.input));
        // Song Studio's ids come back on export.
        let out = export_payload(&e);
        assert_eq!(out["projectId"], "p1");
        assert_eq!(field(&out, "id"), vec![json!("keys"), json!("vox"), json!("verb")]);
        assert_eq!(out["tracks"][1]["sends"][0]["busTrackId"], "verb");
    }

    #[test]
    fn only_version_one_is_read() {
        let mut e = soundcraft_engine::demo::demo_engine();
        let before = e.session().tracks.len();
        for bad in [json!({"version": 2, "tracks": []}), json!({"tracks": []}), json!({"version": "1"})] {
            assert!(load_payload(&mut e, &bad, &SourceCache::default()).is_err(), "{bad}");
        }
        assert_eq!(e.session().tracks.len(), before);
    }

    #[test]
    fn a_missing_source_is_reported_and_the_rest_loads() {
        let mut cache = SourceCache::default();
        let wav = base64::engine::general_purpose::STANDARD.decode(wav_base64()).unwrap();
        cache.insert("shared".into(), "shared.wav".into(), wav);
        let payload = json!({"version": 1, "tracks": [{"id": "t", "name": "Drums", "kind": "audio", "audioClips": [
            {"id": "a", "startBeat": 0, "lengthBeats": 1, "sourceKey": "nope"},
            {"id": "b", "startBeat": 2, "lengthBeats": 1, "sourceKey": "shared"},
            {"id": "c", "startBeat": 4, "lengthBeats": 1, "sourceKey": "shared"}
        ]}]});
        let mut e = Engine::default();
        let report = load_payload(&mut e, &payload, &cache).unwrap();
        assert_eq!(report.missing_sources, vec!["nope".to_string()]);
        assert!(report.warnings.iter().any(|w| w.contains("nope")));
        assert_eq!(report.clips, 2);
        // Clips naming one key share one decoded source.
        assert_eq!(e.session().sources.len(), 1);
    }

    #[test]
    fn color_rgb_alias_loads_and_track_ids_come_back_as_song_studio_ids() {
        let mut e = Engine::default();
        let payload = json!({
            "version": 1,
            "projectId": "p-alias",
            "name": "Alias",
            "tempoBpm": 120.0,
            "tracks": [{ "id": "drums-1", "name": "Drums", "kind": "audio", "colorRgb": [239, 90, 75] }]
        });
        load_payload(&mut e, &payload, &SourceCache::default()).unwrap();
        let s = e.session();
        let track = s.tracks.iter().find(|t| t.name == "Drums").unwrap();
        assert_eq!(track.color, [239, 90, 75], "colorRgb is read like colorHexOrRgb");
        assert_eq!(track_external_id(s, track.id.0), "drums-1");
        let other = s.tracks.iter().find(|t| t.id != track.id).map(|t| t.id.0);
        if let Some(other) = other {
            assert_eq!(track_external_id(s, other), other.to_string(), "tracks without a Song Studio id fall back to the model id");
        }
    }
}
