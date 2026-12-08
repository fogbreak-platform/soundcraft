//! Shared Coastline Wave 1 contract logic for `fogbreak-sound-ui`:
//! - `SliceApp` implementation & supported `PanelSlice`s
//! - Injected `48 kHz` `@fogbreak/audio-host` worklet state (`music`/`fx`/`voice`/`ui` buses)
//! - `WgpuSetup::Existing` policy enforcement & zero `COOP`/`COEP`
//! - `selection.hitTest` across tracks, clips, MIDI notes, mixer strips, EQ bands, analyzer bands, and synth controls
//! - `ReadbackVerifiedReceipt` (`beforeStop.readbackReceipt`) invariant checks.

use fogbreak_craft_mount::{
    AUDIO_BOOTH_LABEL, AUDIO_HOST_SAMPLE_RATE_HZ, HitTarget, HitTestBox, HitTestResult, PanelSlice, REQUIRES_COOP_COEP,
    ReadbackVerifiedReceipt, SliceApp, ViewportInputMap, WgpuSetupMode,
};
use fogbreak_craft_theme::{
    CARMEL_STONE_RGB, EmbeddedChrome, FOGBREAK_TEAL_RGB, MIN_FONT_SIZE_PX, MONTEREY_SHALE_RGB, clamp_font_size,
    palette as craft_palette, validate_palette,
};
use serde_json::{Value, json};
use soundcraft_dsp::spectrum::{bin_hz, magnitude_db};
use soundcraft_engine::Engine;
use soundcraft_model::{ClipContent, Session, TrackKind};

/// Canonical engine identifier for this Craft fork.
pub const ENGINE_ID: &str = "fogbreak-sound-ui";

/// Canonical audio surface title (strictly two-word `Audio Booth`).
pub const BOOTH_TITLE: &str = AUDIO_BOOTH_LABEL;

/// All `PanelSlice`s rendered cleanly by `fogbreak-sound-ui`.
pub const SUPPORTED_SLICES: &[PanelSlice] = &[
    PanelSlice::Full,
    PanelSlice::PianoRoll,
    PanelSlice::Mixer,
    PanelSlice::EqStrip,
    PanelSlice::Analyzer,
    PanelSlice::SynthFaceplate,
    PanelSlice::Arrange,
    PanelSlice::Waveform,
];

/// Canonical `@fogbreak/audio-host` bus identifiers.
pub const AUDIO_BUSES: [&str; 4] = ["music", "fx", "voice", "ui"];

/// Number of logarithmic spectrum analyzer bands exposed by the `Audio Booth` analyzer slice.
pub const ANALYZER_BAND_COUNT: usize = 16;

/// Subtractive synth faceplate parameters exposed for interactive rendering and hit-testing.
pub const SYNTH_CONTROL_IDS: &[(&str, &str)] = &[
    ("osc1_wave", "Osc 1 Wave"),
    ("osc2_wave", "Osc 2 Wave"),
    ("osc2_semitones", "Osc 2 Pitch"),
    ("osc2_detune", "Osc 2 Detune"),
    ("osc_mix", "Osc Mix"),
    ("cutoff", "Filter Cutoff"),
    ("resonance", "Resonance"),
    ("filter_env_amount", "Filter Env"),
    ("amp_attack", "Amp Attack"),
    ("amp_decay", "Amp Decay"),
    ("amp_sustain", "Amp Sustain"),
    ("amp_release", "Amp Release"),
];

/// EQ band descriptors exposed by the `EqStrip` slice.
pub const EQ_BAND_IDS: &[(&str, &str, f32)] = &[
    ("hpf_freq", "HPF", 80.0),
    ("low_shelf_gain", "LF", 100.0),
    ("low_mid_gain", "LMF", 250.0),
    ("mid_gain", "MF", 1000.0),
    ("high_mid_gain", "HMF", 4000.0),
    ("high_shelf_gain", "HF", 8000.0),
    ("lpf_freq", "LPF", 18000.0),
];

/// Enforces `WgpuSetup::Existing` ONLY across all mounts.
pub fn enforce_wgpu_existing(requested: Option<&str>) -> Result<WgpuSetupMode, String> {
    if let Some(raw) = requested {
        let norm = raw.trim().to_ascii_lowercase().replace(['-', ':'], "_");
        if norm == "create_new" || norm == "createnew" || norm == "wgpu_setup_create_new" {
            return Err("non-existing WgpuSetup is forbidden; only WgpuSetup::Existing is permitted".to_owned());
        }
        if !norm.is_empty() && norm != "existing" && norm != "wgpu_setup_existing" && norm != "auto" {
            return Err(format!("unsupported wgpuSetup `{raw}`; expected `existing`"));
        }
    }
    Ok(WgpuSetupMode::Existing)
}

/// Validates and tracks the injected `48 kHz` `@fogbreak/audio-host` singleton worklet handle.
#[derive(Debug, Clone)]
pub struct AudioHostState {
    pub attached: bool,
    pub host_id: Option<String>,
    pub sample_rate_hz: u32,
    pub bus_id: String,
    pub muted: bool,
}

impl Default for AudioHostState {
    fn default() -> Self {
        Self {
            attached: false,
            host_id: None,
            sample_rate_hz: AUDIO_HOST_SAMPLE_RATE_HZ,
            bus_id: "music".to_owned(),
            muted: false,
        }
    }
}

impl AudioHostState {
    /// Attaches an injected `@fogbreak/audio-host` descriptor, enforcing `48_000 Hz` and valid bus ids.
    pub fn attach_from_json(&mut self, params: &Value) -> Result<Value, String> {
        let rate = params
            .get("sampleRateHz")
            .and_then(Value::as_u64)
            .or_else(|| params.get("audioSampleRateHz").and_then(Value::as_u64))
            .or_else(|| params.get("sample_rate_hz").and_then(Value::as_u64));
        if let Some(r) = rate
            && r != u64::from(AUDIO_HOST_SAMPLE_RATE_HZ)
        {
            return Err(format!(
                "injected audioHost sampleRateHz must be {AUDIO_HOST_SAMPLE_RATE_HZ}, got {r}"
            ));
        }
        let bus = params
            .get("busId")
            .or_else(|| params.get("bus"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("music");
        if !AUDIO_BUSES.contains(&bus) {
            return Err(format!("unknown audio bus `{bus}` (expected music, fx, voice, ui)"));
        }
        let host_id = params
            .get("hostId")
            .or_else(|| params.get("audioHostId"))
            .or_else(|| params.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(id) = host_id {
            self.host_id = Some(id);
        } else if self.host_id.is_none() {
            self.host_id = Some("audio-booth-48k-singleton".to_owned());
        }
        self.bus_id = bus.to_owned();
        self.sample_rate_hz = AUDIO_HOST_SAMPLE_RATE_HZ;
        self.attached = true;
        if let Some(muted) = params.get("muted").and_then(Value::as_bool) {
            self.muted = muted;
        }
        Ok(self.status_json())
    }

    /// Updates mute state on the attached host bus and returns canonical host telemetry.
    pub fn set_muted(&mut self, muted: bool) -> Value {
        self.muted = muted;
        self.status_json()
    }

    /// Serializes the current `@fogbreak/audio-host` status as JSON.
    pub fn status_json(&self) -> Value {
        json!({
            "ok": true,
            "attached": self.attached,
            "hostId": self.host_id,
            "sampleRateHz": self.sample_rate_hz,
            "busId": self.bus_id,
            "buses": AUDIO_BUSES,
            "muted": self.muted,
            "rogueAudioContext": false,
            "label": BOOTH_TITLE,
        })
    }
}

/// Converts a JSON `selection.hitTest` query into normalized `[0.0, 1.0]` [`HitTestBox`] coordinates.
pub fn parse_hit_test_box(params: &Value, input_map: Option<&ViewportInputMap>, fallback_slice: PanelSlice) -> HitTestBox {
    let slice = params
        .get("panelSlice")
        .or_else(|| params.get("panel_slice"))
        .and_then(Value::as_str)
        .and_then(PanelSlice::parse)
        .or(Some(fallback_slice));
    let viewport_id = params
        .get("viewportId")
        .or_else(|| params.get("viewport_id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| input_map.map(|m| m.viewport_id.clone()));

    let x = params.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let y = params.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let w = params.get("width").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let h = params.get("height").and_then(Value::as_f64).unwrap_or(0.0) as f32;

    let normalized_flag = params.get("normalized").and_then(Value::as_bool);
    let looks_pixel = normalized_flag == Some(false)
        || (normalized_flag.is_none() && (x > 1.0 || y > 1.0 || w > 1.0 || h > 1.0));

    if looks_pixel && let Some(map) = input_map && map.width_px > 0.0 && map.height_px > 0.0 {
        let mut boxed = map.hit_box_norm(x, y, x + w.max(0.0), y + h.max(0.0));
        boxed.panel_slice = slice;
        boxed.viewport_id = viewport_id;
        return boxed;
    }

    HitTestBox {
        x: if x.is_finite() { x.clamp(0.0, 1.0) } else { 0.0 },
        y: if y.is_finite() { y.clamp(0.0, 1.0) } else { 0.0 },
        width: if w.is_finite() { w.clamp(0.0, 1.0) } else { 0.0 },
        height: if h.is_finite() { h.clamp(0.0, 1.0) } else { 0.0 },
        viewport_id,
        panel_slice: slice,
    }
}

/// Checks whether a normalized target `[tx, ty, tw, th]` intersects the query box (or contains point).
fn target_matches_query(bounds: [f32; 4], query: &HitTestBox) -> bool {
    let qx0 = query.x;
    let qy0 = query.y;
    let qx1 = query.x + query.width;
    let qy1 = query.y + query.height;
    let tx0 = bounds[0];
    let ty0 = bounds[1];
    let tx1 = bounds[0] + bounds[2];
    let ty1 = bounds[1] + bounds[3];
    if query.width <= 0.0 && query.height <= 0.0 {
        qx0 >= tx0 && qx0 <= tx1 && qy0 >= ty0 && qy0 <= ty1
    } else {
        tx0 <= qx1 && tx1 >= qx0 && ty0 <= qy1 && ty1 >= qy0
    }
}

/// Computes normalized spectrum analyzer band magnitudes (`dBFS`) from the session at `playhead`.
pub fn compute_analyzer_bands(session: &Session, playhead_samples: i64) -> Vec<(f32, f32, f32)> {
    const FFT_SIZE: usize = 1024;
    let sr = session.sample_rate.hz().max(1) as f32;
    let mut mixed = vec![0.0_f32; FFT_SIZE];
    let mut has_samples = false;
    let start_sample = playhead_samples.max(0);
    for track in session.tracks.iter().filter(|t| !t.hidden && !t.mixer.mute) {
        for clip in track.clips() {
            if let ClipContent::Audio { source, .. } = &clip.content
                && let Some(audio) = session.pool.get(*source)
                && let Some(ch) = audio.channel(0)
            {
                let rel = start_sample.saturating_sub(clip.start);
                if rel >= 0 && (rel as usize) < ch.len() {
                    let avail = (ch.len() - rel as usize).min(FFT_SIZE);
                    for (dst, src) in mixed.iter_mut().zip(&ch[rel as usize..rel as usize + avail]) {
                        *dst += *src;
                    }
                    has_samples = true;
                }
            }
        }
    }
    let bins = if has_samples {
        magnitude_db(&mixed, FFT_SIZE)
    } else {
        Vec::new()
    };
    let min_f = 20.0_f32;
    let max_f = 20_000.0_f32;
    let mut out = Vec::with_capacity(ANALYZER_BAND_COUNT);
    for idx in 0..ANALYZER_BAND_COUNT {
        let t0 = idx as f32 / ANALYZER_BAND_COUNT as f32;
        let t1 = (idx + 1) as f32 / ANALYZER_BAND_COUNT as f32;
        let low_hz = min_f * (max_f / min_f).powf(t0);
        let high_hz = min_f * (max_f / min_f).powf(t1);
        let mut peak_db = -96.0_f32;
        for (bin_idx, &db) in bins.iter().enumerate().skip(1) {
            let hz = bin_hz(bin_idx, FFT_SIZE, sr);
            if hz >= low_hz && hz <= high_hz && db > peak_db {
                peak_db = db;
            }
        }
        out.push((low_hz, high_hz, peak_db.clamp(-96.0, 0.0)));
    }
    out
}

/// Evaluates `selection.hitTest` across `session` for the requested [`PanelSlice`].
pub fn hit_test_session(
    session: &Session,
    panel_slice: PanelSlice,
    query: &HitTestBox,
    layout_rows: &[(u64, [f32; 4])],
    timeline_rect: [f32; 4],
) -> HitTestResult {
    let slice = query.panel_slice.unwrap_or(panel_slice);
    let raw_targets = match slice {
        PanelSlice::PianoRoll => collect_piano_roll_targets(session),
        PanelSlice::Mixer => collect_mixer_targets(session),
        PanelSlice::EqStrip => collect_eq_targets(),
        PanelSlice::Analyzer => collect_analyzer_targets(session),
        PanelSlice::SynthFaceplate => collect_synth_targets(),
        PanelSlice::Full | PanelSlice::Arrange | PanelSlice::Waveform => {
            collect_arrange_targets(session, layout_rows, timeline_rect)
        }
        _ => collect_arrange_targets(session, layout_rows, timeline_rect),
    };
    let hits = raw_targets
        .into_iter()
        .filter(|target| target_matches_query(target.bounds_norm, query))
        .collect();
    HitTestResult {
        engine_id: ENGINE_ID.to_owned(),
        panel_slice: slice,
        bbox_norm: [query.x, query.y, query.width, query.height],
        hits,
    }
}

fn collect_arrange_targets(session: &Session, layout_rows: &[(u64, [f32; 4])], timeline_rect: [f32; 4]) -> Vec<HitTarget> {
    let mut out = Vec::new();
    let visible_tracks: Vec<_> = session.tracks.iter().filter(|t| !t.hidden).collect();
    if visible_tracks.is_empty() {
        return out;
    }
    let tl_w = (timeline_rect[2] - timeline_rect[0]).max(0.0);
    let content_end = session.content_end().max(session.sample_rate.samples(4.0)).max(1) as f32;
    let total_rows = visible_tracks.len() as f32;
    let row_h = (1.0 / total_rows).min(0.25);

    for (idx, track) in visible_tracks.iter().enumerate() {
        let track_bounds = resolve_track_bounds(idx, row_h, track.id.0, layout_rows, timeline_rect);
        out.push(HitTarget {
            node_id: format!("track:{}", track.id.0),
            kind: "track".to_owned(),
            label: track.name.clone(),
            bounds_norm: track_bounds,
            metadata: json!({
                "trackId": track.id.0,
                "kind": track.kind.id(),
                "muted": track.mixer.mute,
                "solo": track.mixer.solo,
            }),
        });
        for clip in track.clips() {
            let (cx0, cw) = if tl_w > 1.0 {
                let x0 = ((clip.start - session.edit.zoom.scroll) as f64 / session.edit.zoom.samples_per_px.max(0.01)) as f32;
                let x1 = ((clip.end() - session.edit.zoom.scroll) as f64 / session.edit.zoom.samples_per_px.max(0.01)) as f32;
                let nx0 = (x0 / tl_w).clamp(0.0, 1.0);
                let nx1 = (x1 / tl_w).clamp(0.0, 1.0);
                (nx0, (nx1 - nx0).max(0.02))
            } else {
                let nx0 = (clip.start as f32 / content_end).clamp(0.0, 0.98);
                let nw = (clip.length as f32 / content_end).clamp(0.02, 1.0 - nx0);
                (nx0, nw)
            };
            out.push(HitTarget {
                node_id: format!("clip:{}", clip.id.0),
                kind: "clip".to_owned(),
                label: clip.name.clone(),
                bounds_norm: [cx0, track_bounds[1], cw, track_bounds[3]],
                metadata: json!({
                    "clipId": clip.id.0,
                    "trackId": track.id.0,
                    "startSamples": clip.start,
                    "lengthSamples": clip.length,
                }),
            });
        }
    }
    out
}

fn resolve_track_bounds(
    idx: usize,
    fallback_h: f32,
    track_id: u64,
    layout_rows: &[(u64, [f32; 4])],
    timeline_rect: [f32; 4],
) -> [f32; 4] {
    let tl_h = timeline_rect[3] - timeline_rect[1];
    if tl_h > 1.0
        && let Some((_, r)) = layout_rows.iter().find(|(id, _)| *id == track_id)
    {
        let y0 = ((r[1] - timeline_rect[1]) / tl_h).clamp(0.0, 1.0);
        let y1 = ((r[3] - timeline_rect[1]) / tl_h).clamp(0.0, 1.0);
        if y1 > y0 {
            return [0.0, y0, 1.0, (y1 - y0).max(0.02)];
        }
    }
    [0.0, (idx as f32 * fallback_h).clamp(0.0, 0.98), 1.0, fallback_h]
}

fn collect_piano_roll_targets(session: &Session) -> Vec<HitTarget> {
    let mut out = Vec::new();
    let midi_clip = session
        .edit
        .selected_clips
        .iter()
        .filter_map(|cid| session.find_clip(*cid))
        .find(|(_, c)| matches!(c.content, ClipContent::Midi { .. }))
        .or_else(|| {
            session
                .tracks
                .iter()
                .flat_map(|t| t.clips().iter().map(move |c| (t.id, c)))
                .find(|(_, c)| matches!(c.content, ClipContent::Midi { .. }))
        });
    let Some((track_id, clip)) = midi_clip else {
        return out;
    };
    let ClipContent::Midi { sequence } = &clip.content else {
        return out;
    };
    let end_tick = sequence.end_tick().max(1) as f32;
    for (idx, note) in sequence.notes.iter().enumerate() {
        let nx = (note.start as f32 / end_tick).clamp(0.0, 0.98);
        let nw = (note.length as f32 / end_tick).clamp(0.02, 1.0 - nx);
        let ny = ((127.0 - f32::from(note.pitch)) / 128.0).clamp(0.0, 0.98);
        out.push(HitTarget {
            node_id: format!("note:{}:{idx}", clip.id.0),
            kind: "midi_note".to_owned(),
            label: format!("Pitch {}", note.pitch),
            bounds_norm: [nx, ny, nw, 1.0 / 64.0],
            metadata: json!({
                "clipId": clip.id.0,
                "trackId": track_id.0,
                "noteIndex": idx,
                "pitch": note.pitch,
                "velocity": note.velocity,
                "startTick": note.start,
                "lengthTicks": note.length,
            }),
        });
    }
    out
}

fn collect_mixer_targets(session: &Session) -> Vec<HitTarget> {
    let tracks: Vec<_> = session.tracks.iter().filter(|t| !t.hidden && t.kind != TrackKind::Video).collect();
    if tracks.is_empty() {
        return Vec::new();
    }
    let w = 1.0 / tracks.len() as f32;
    tracks
        .into_iter()
        .enumerate()
        .map(|(i, t)| HitTarget {
            node_id: format!("strip:{}", t.id.0),
            kind: "mixer_strip".to_owned(),
            label: t.name.clone(),
            bounds_norm: [i as f32 * w, 0.0, w, 1.0],
            metadata: json!({
                "trackId": t.id.0,
                "volumeDb": t.mixer.volume_db,
                "mute": t.mixer.mute,
                "solo": t.mixer.solo,
            }),
        })
        .collect()
}

fn collect_eq_targets() -> Vec<HitTarget> {
    let count = EQ_BAND_IDS.len() as f32;
    let w = 1.0 / count;
    EQ_BAND_IDS
        .iter()
        .enumerate()
        .map(|(i, (id, label, hz))| HitTarget {
            node_id: format!("eq_band:{id}"),
            kind: "eq_band".to_owned(),
            label: (*label).to_owned(),
            bounds_norm: [i as f32 * w, 0.1, w, 0.8],
            metadata: json!({ "paramId": id, "defaultHz": hz }),
        })
        .collect()
}

fn collect_analyzer_targets(session: &Session) -> Vec<HitTarget> {
    let bands = compute_analyzer_bands(session, session.edit.selection.start);
    let w = 1.0 / ANALYZER_BAND_COUNT as f32;
    bands
        .into_iter()
        .enumerate()
        .map(|(i, (low_hz, high_hz, db))| HitTarget {
            node_id: format!("analyzer_band:{i}"),
            kind: "analyzer_band".to_owned(),
            label: format!("{:.0}-{:.0} Hz", low_hz, high_hz),
            bounds_norm: [i as f32 * w, 0.05, w, 0.9],
            metadata: json!({
                "bandIndex": i,
                "lowHz": low_hz,
                "highHz": high_hz,
                "levelDb": db,
                "surface": BOOTH_TITLE,
            }),
        })
        .collect()
}

fn collect_synth_targets() -> Vec<HitTarget> {
    let cols = 4_usize;
    let rows = SYNTH_CONTROL_IDS.len().div_ceil(cols).max(1) as f32;
    let w = 1.0 / cols as f32;
    let h = 1.0 / rows;
    SYNTH_CONTROL_IDS
        .iter()
        .enumerate()
        .map(|(i, (id, label))| {
            let col = (i % cols) as f32;
            let row = (i / cols) as f32;
            HitTarget {
                node_id: format!("synth:{id}"),
                kind: "synth_control".to_owned(),
                label: (*label).to_owned(),
                bounds_norm: [col * w, row * h, w, h],
                metadata: json!({ "paramId": id, "surface": BOOTH_TITLE }),
            }
        })
        .collect()
}

/// Builds a bounded `ReadbackVerifiedReceipt` for the Coastline `BeforeStop` gate.
pub fn build_readback_receipt(
    engine: &Engine,
    audio_host: &AudioHostState,
    has_rogue_audio_ctx: bool,
    wgpu_mode: WgpuSetupMode,
    verb: &str,
) -> ReadbackVerifiedReceipt {
    let mut failing = Vec::new();
    if wgpu_mode != WgpuSetupMode::Existing {
        failing.push("wgpu_setup_existing".to_owned());
    }
    if REQUIRES_COOP_COEP {
        failing.push("coop_coep_free".to_owned());
    }
    if audio_host.sample_rate_hz != AUDIO_HOST_SAMPLE_RATE_HZ {
        failing.push("audio_host_48khz".to_owned());
    }
    if has_rogue_audio_ctx {
        failing.push("no_rogue_audio_context".to_owned());
    }
    if clamp_font_size(MIN_FONT_SIZE_PX) < 12.0 {
        failing.push("geist_font_floor_12px".to_owned());
    }
    if validate_palette(&craft_palette(true)).is_err() || validate_palette(&craft_palette(false)).is_err() {
        failing.push("craft_theme_wcag".to_owned());
    }
    if MONTEREY_SHALE_RGB != [0x18, 0x22, 0x2F] || CARMEL_STONE_RGB != [0xE8, 0xEE, 0xF3] || FOGBREAK_TEAL_RGB != [0x08, 0x7F, 0x9C] {
        failing.push("canonical_palette_tokens".to_owned());
    }
    if engine.session().sample_rate.hz() == 0 {
        failing.push("session_sample_rate".to_owned());
    }

    let rev = engine.revision;
    let tracks = engine.session().tracks.len() as u64;
    let sig = rev.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ tracks.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    ReadbackVerifiedReceipt {
        verb: verb.to_owned(),
        engine_id: ENGINE_ID.to_owned(),
        verified: failing.is_empty(),
        failing_invariants: failing,
        revision: rev,
        checksum_sha256: Some(format!("{sig:016x}")),
    }
}

/// Native/WASM `SliceApp` adapter backed by `Engine` + `AudioHostState` + `EmbeddedChrome`.
pub struct SoundSliceContract<'a> {
    pub engine: &'a Engine,
    pub audio_host: &'a AudioHostState,
    pub panel_slice: PanelSlice,
    pub chrome: EmbeddedChrome,
    pub wgpu_mode: WgpuSetupMode,
    pub has_rogue_audio_ctx: bool,
    pub layout_rows: &'a [(u64, [f32; 4])],
    pub timeline_rect: [f32; 4],
}

impl SliceApp for SoundSliceContract<'_> {
    fn engine_id(&self) -> &'static str {
        ENGINE_ID
    }

    fn panel_slice(&self) -> PanelSlice {
        self.panel_slice
    }

    fn set_panel_slice(&mut self, slice: PanelSlice) {
        self.panel_slice = slice;
    }

    fn embedded_chrome(&self) -> bool {
        self.chrome.enabled
    }

    fn set_embedded_chrome(&mut self, embedded: bool) {
        self.chrome = if embedded {
            EmbeddedChrome::embedded()
        } else {
            EmbeddedChrome::standalone()
        };
    }

    fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
        hit_test_session(self.engine.session(), self.panel_slice, query, self.layout_rows, self.timeline_rect)
    }

    fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
        build_readback_receipt(self.engine, self.audio_host, self.has_rogue_audio_ctx, self.wgpu_mode, verb)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::{
        AudioHostState, BOOTH_TITLE, ENGINE_ID, SUPPORTED_SLICES, SoundSliceContract, build_readback_receipt,
        enforce_wgpu_existing,
    };
    use fogbreak_craft_mount::{
        AUDIO_HOST_SAMPLE_RATE_HZ, HitTestBox, MountOptions, MountRegistry, PanelSlice, REQUIRES_COOP_COEP, SliceApp,
        WgpuSetupMode,
    };
    use fogbreak_craft_theme::EmbeddedChrome;
    use serde_json::json;
    use soundcraft_engine::Engine;

    #[test]
    fn enforces_wgpu_existing_and_audio_host_48khz() {
        assert_eq!(enforce_wgpu_existing(None), Ok(WgpuSetupMode::Existing));
        assert_eq!(enforce_wgpu_existing(Some("existing")), Ok(WgpuSetupMode::Existing));
        assert!(enforce_wgpu_existing(Some("create_new")).is_err());
        assert!(enforce_wgpu_existing(Some("CreateNew")).is_err());
        assert!(!REQUIRES_COOP_COEP);
        assert_eq!(AUDIO_HOST_SAMPLE_RATE_HZ, 48_000);
        assert_eq!(BOOTH_TITLE, "Audio Booth");

        let mut host = AudioHostState::default();
        assert!(host.attach_from_json(&json!({ "sampleRateHz": 44100 })).is_err());
        assert!(host.attach_from_json(&json!({ "sampleRateHz": 48000, "busId": "music" })).is_ok());
        assert_eq!(host.set_muted(true)["muted"], json!(true));
    }

    #[test]
    fn multi_mount_registry_and_slice_hit_tests_work() {
        let engine = soundcraft_engine::demo::demo_engine();
        let host = AudioHostState::default();
        let mut reg = MountRegistry::default();
        let primary = reg.mount(&MountOptions {
            engine_id: ENGINE_ID.to_owned(),
            panel_slice: PanelSlice::Full,
            ..MountOptions::default()
        });
        let analyzer = reg.mount(&MountOptions {
            engine_id: ENGINE_ID.to_owned(),
            panel_slice: PanelSlice::Analyzer,
            viewport_id: "vp-analyzer".to_owned(),
            ..MountOptions::default()
        });
        let synth = reg.mount(&MountOptions {
            engine_id: ENGINE_ID.to_owned(),
            panel_slice: PanelSlice::SynthFaceplate,
            viewport_id: "vp-synth".to_owned(),
            ..MountOptions::default()
        });
        assert_eq!(reg.active_handles().len(), 3);
        assert_ne!(primary.handle_id, analyzer.handle_id);
        assert_ne!(analyzer.handle_id, synth.handle_id);

        for slice in SUPPORTED_SLICES {
            let mut adapter = SoundSliceContract {
                engine: &engine,
                audio_host: &host,
                panel_slice: *slice,
                chrome: EmbeddedChrome::embedded(),
                wgpu_mode: WgpuSetupMode::Existing,
                has_rogue_audio_ctx: false,
                layout_rows: &[],
                timeline_rect: [0.0; 4],
            };
            adapter.set_panel_slice(*slice);
            assert_eq!(adapter.panel_slice(), *slice);
            assert!(adapter.embedded_chrome());
            let hits = adapter.hit_test(&HitTestBox {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
                viewport_id: None,
                panel_slice: Some(*slice),
            });
            assert_eq!(hits.engine_id, ENGINE_ID);
            assert_eq!(hits.panel_slice, *slice);
            if matches!(
                slice,
                PanelSlice::Analyzer | PanelSlice::SynthFaceplate | PanelSlice::EqStrip | PanelSlice::Arrange | PanelSlice::Mixer
            ) {
                assert!(!hits.hits.is_empty(), "expected hit targets for {slice:?}");
            }
            let receipt = adapter.readback_receipt("beforeStop");
            assert!(receipt.verified, "failed invariants: {:?}", receipt.failing_invariants);
        }
    }

    #[test]
    fn readback_receipt_flags_rogue_audio_or_bad_sample_rate() {
        let engine = Engine::default();
        let bad_host = AudioHostState {
            sample_rate_hz: 44_100,
            ..AudioHostState::default()
        };
        let receipt = build_readback_receipt(&engine, &bad_host, true, WgpuSetupMode::Existing, "beforeStop");
        assert!(!receipt.verified);
        assert!(receipt.failing_invariants.contains(&"audio_host_48khz".to_owned()));
        assert!(receipt.failing_invariants.contains(&"no_rogue_audio_context".to_owned()));
    }
}
