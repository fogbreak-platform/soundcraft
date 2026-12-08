#![cfg(target_arch = "wasm32")]
//! Dedicated `SliceApp` viewport renderers sharing a single `Rc<RefCell<SoundApp>>`.
//! Uses `fogbreak-craft-theme` palette (`#18222F` / `#E8EEF3` / `#087F9C`), `Geist >= 12px`,
//! and strictly two-word `Audio Booth` in audio surface copy.

use crate::fonts::{bold_font, mono_font, sans_font};
use crate::slice_contract::{
    AudioHostState, BOOTH_TITLE, EQ_BAND_IDS, compute_analyzer_bands,
};
use crate::theme::{active_palette, color32};
use egui::{Align2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use fogbreak_craft_mount::{AUDIO_HOST_SAMPLE_RATE_HZ, PanelSlice};
use fogbreak_craft_theme::ThemePalette;
use serde_json::json;
use soundcraft_model::{ClipContent, TrackId, TrackKind};
use soundcraft_ui_egui::SoundApp;

const SYNTH_WAVES: [&str; 4] = ["Saw", "Square", "Sine", "Triangle"];

/// Renders the requested [`PanelSlice`] inside `ui` against the shared `SoundApp`.
pub fn render_slice(
    app: &mut SoundApp,
    ui: &mut Ui,
    slice: PanelSlice,
    embedded_chrome: bool,
    dark: bool,
    audio_host: &AudioHostState,
) {
    app.ui.embedded_chrome = embedded_chrome;
    let pal = active_palette(dark);
    if slice == PanelSlice::Full {
        app.ui(ui);
        return;
    }

    let bg = color32(pal.background);
    ui.painter().rect_filled(ui.max_rect(), 0.0, bg);
    ui.set_style(ui.ctx().global_style());

    match slice {
        PanelSlice::Arrange => {
            if !embedded_chrome {
                draw_slice_header(ui, &pal, "Arrange", "Timeline");
            }
            soundcraft_ui_egui::edit_window::main_area(app, ui);
        }
        PanelSlice::PianoRoll => {
            if !embedded_chrome {
                draw_slice_header(ui, &pal, "Piano Roll", "MIDI Editor");
            }
            soundcraft_ui_egui::panels::midi_editor::show(app, ui);
        }
        PanelSlice::Mixer => {
            if !embedded_chrome {
                draw_slice_header(ui, &pal, "Mixer", "Channel Strips");
            }
            soundcraft_ui_egui::mix_window::content(app, ui);
        }
        PanelSlice::EqStrip => render_eq_strip(app, ui, &pal, embedded_chrome),
        PanelSlice::Analyzer => render_analyzer(app, ui, &pal, embedded_chrome, audio_host),
        PanelSlice::SynthFaceplate => render_synth_faceplate(app, ui, &pal, embedded_chrome),
        PanelSlice::Waveform => render_waveform_slice(app, ui, &pal, embedded_chrome),
        PanelSlice::Full => app.ui(ui),
        _ => {
            draw_slice_header(ui, &pal, BOOTH_TITLE, slice.as_str());
            soundcraft_ui_egui::edit_window::main_area(app, ui);
        }
    }
}

fn draw_slice_header(ui: &mut Ui, pal: &ThemePalette, title: &str, subtitle: &str) {
    let h = 30.0;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, color32(pal.surface));
    ui.painter().line_segment(
        [pos2(rect.min.x, rect.max.y), pos2(rect.max.x, rect.max.y)],
        Stroke::new(1.0, color32(pal.border)),
    );
    ui.painter().text(
        pos2(rect.min.x + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        title,
        bold_font(13.0),
        color32(pal.text),
    );
    ui.painter().text(
        pos2(rect.max.x - 12.0, rect.center().y),
        Align2::RIGHT_CENTER,
        subtitle,
        mono_font(12.0),
        color32(pal.muted_text),
    );
}

fn target_track_id(app: &SoundApp) -> Option<TrackId> {
    let s = app.engine.session();
    s.edit
        .selected_tracks
        .first()
        .copied()
        .or_else(|| s.tracks.iter().find(|t| !t.hidden && t.kind != TrackKind::Video).map(|t| t.id))
}

fn render_eq_strip(app: &mut SoundApp, ui: &mut Ui, pal: &ThemePalette, embedded: bool) {
    if !embedded {
        draw_slice_header(ui, pal, BOOTH_TITLE, "Parametric EQ");
    }
    let Some(tid) = target_track_id(app) else {
        draw_empty_message(ui, pal, "No active track for EQ Strip");
        return;
    };
    let eq_slot = {
        let s = app.engine.session();
        s.track(tid).and_then(|t| {
            t.mixer
                .inserts
                .iter()
                .enumerate()
                .find_map(|(slot, ins)| {
                    let item = ins.as_ref()?;
                    (item.plugin == "eq_7band" || item.plugin == "eq_1band").then_some((slot, item.clone(), t.name.clone()))
                })
        })
    };

    let Some((slot, ins, track_name)) = eq_slot else {
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(egui::RichText::new("No EQ insert on selected track.").font(sans_font(13.0)));
            if ui.button(egui::RichText::new("Insert 7-Band EQ").font(sans_font(12.0))).clicked() {
                let _ = app.run("mix.insert", json!({ "track": tid.0, "slot": 0, "plugin": "eq_7band" }));
            }
        });
        return;
    };

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.label(egui::RichText::new(format!("{track_name} · {}", ins.plugin)).font(bold_font(13.0)));
        let bypass_lbl = if ins.bypass { "Bypassed" } else { "Active" };
        if ui.button(egui::RichText::new(bypass_lbl).font(sans_font(12.0))).clicked() {
            let _ = app.run("mix.insert_bypass", json!({ "track": tid.0, "slot": slot }));
        }
    });

    draw_eq_curve_box(ui, pal, &ins.plugin, &ins.params);
    ui.add_space(8.0);
    egui::ScrollArea::vertical().id_salt("eq_strip_params").show(ui, |ui| {
        for &(param_id, label, default_hz) in EQ_BAND_IDS {
            let is_freq = param_id.ends_with("_freq");
            let current = ins.params.get(param_id).copied().unwrap_or(if is_freq { default_hz } else { 0.0 });
            let mut edited = current;
            let range = if is_freq { 20.0..=20_000.0 } else { -24.0..=24.0 };
            let suffix = if is_freq { " Hz" } else { " dB" };
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.label(egui::RichText::new(label).font(mono_font(12.0)).color(color32(pal.muted_text)));
                let resp = ui.add(egui::Slider::new(&mut edited, range).suffix(suffix).logarithmic(is_freq));
                if resp.changed() {
                    let _ = app.engine.execute_merged(
                        "mix.insert_param",
                        &json!({ "track": tid.0, "slot": slot, "param": param_id, "value": edited }),
                        &format!("eq_slice:{}:{slot}:{param_id}", tid.0),
                    );
                }
                if resp.drag_stopped() {
                    app.engine.end_merge();
                }
            });
        }
    });
}

fn draw_eq_curve_box(
    ui: &mut Ui,
    pal: &ThemePalette,
    plugin_id: &str,
    params_map: &std::collections::BTreeMap<String, f32>,
) {
    let w = (ui.available_width() - 24.0).max(160.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 130.0), Sense::hover());
    let rect = rect.translate(vec2(12.0, 0.0));
    ui.painter().rect(rect, CornerRadius::same(4), color32(pal.surface), Stroke::new(1.0, color32(pal.border)), StrokeKind::Inside);

    let n = 128_usize;
    let freqs: Vec<f32> = (0..n).map(|i| 20.0 * 1000.0_f32.powf(i as f32 / (n - 1) as f32)).collect();
    let params: Vec<(&str, f32)> = params_map.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let sr = AUDIO_HOST_SAMPLE_RATE_HZ as f32;
    let resp = if plugin_id == "eq_7band" {
        soundcraft_dsp::eq7_response(&params, &freqs, sr)
    } else {
        soundcraft_dsp::eq1_response(&params, &freqs, sr)
    };
    for db in [-12.0_f32, 0.0, 12.0] {
        let y = rect.center().y - db / 24.0 * rect.height() * 0.8;
        ui.painter().line_segment([pos2(rect.min.x, y), pos2(rect.max.x, y)], Stroke::new(1.0, color32(pal.border)));
    }
    let pts: Vec<egui::Pos2> = resp
        .iter()
        .enumerate()
        .map(|(i, db)| {
            let x = rect.min.x + rect.width() * i as f32 / (n - 1) as f32;
            let y = rect.center().y - db.clamp(-24.0, 24.0) / 24.0 * rect.height() * 0.42;
            pos2(x, y)
        })
        .collect();
    ui.painter().add(egui::Shape::line(pts, Stroke::new(2.0, color32(pal.accent))));
}

fn render_analyzer(
    app: &mut SoundApp,
    ui: &mut Ui,
    pal: &ThemePalette,
    embedded: bool,
    audio_host: &AudioHostState,
) {
    let subtitle = format!("Spectrum Analyzer · {} Hz", audio_host.sample_rate_hz);
    if !embedded {
        draw_slice_header(ui, pal, BOOTH_TITLE, &subtitle);
    } else {
        draw_slice_header(ui, pal, BOOTH_TITLE, "Spectrum Analyzer");
    }

    let bands = compute_analyzer_bands(app.engine.session(), app.position());
    let avail = ui.available_size();
    let pad = 12.0;
    let chart_w = (avail.x - pad * 2.0).max(120.0);
    let chart_h = (avail.y - pad * 2.0 - 24.0).max(100.0);
    let (rect, _) = ui.allocate_exact_size(vec2(chart_w, chart_h), Sense::hover());
    let rect = rect.translate(vec2(pad, pad));

    ui.painter().rect(rect, CornerRadius::same(6), color32(pal.surface), Stroke::new(1.0, color32(pal.border)), StrokeKind::Inside);

    for db in [-72.0_f32, -48.0, -24.0, -6.0] {
        let norm = ((db + 96.0) / 96.0).clamp(0.0, 1.0);
        let y = rect.max.y - norm * rect.height();
        ui.painter().line_segment([pos2(rect.min.x, y), pos2(rect.max.x, y)], Stroke::new(1.0, color32(pal.border)));
        ui.painter().text(
            pos2(rect.min.x + 6.0, y - 2.0),
            Align2::LEFT_BOTTOM,
            format!("{db:.0} dB"),
            mono_font(12.0),
            color32(pal.muted_text),
        );
    }

    let count = bands.len().max(1) as f32;
    let col_w = (rect.width() - 16.0) / count;
    let accent = color32(pal.accent);
    let peak_color = color32(pal.good);
    let mut curve_pts = Vec::with_capacity(bands.len());

    for (idx, &(_, _, db)) in bands.iter().enumerate() {
        let norm = ((db + 96.0) / 96.0).clamp(0.04, 1.0);
        let x0 = rect.min.x + 8.0 + idx as f32 * col_w;
        let bar_w = (col_w - 4.0).max(4.0);
        let top_y = rect.max.y - norm * (rect.height() - 16.0);
        let bar = Rect::from_min_max(pos2(x0, top_y), pos2(x0 + bar_w, rect.max.y - 4.0));
        ui.painter().rect_filled(bar, CornerRadius::same(2), accent.gamma_multiply(0.75));
        ui.painter().line_segment([pos2(x0, top_y), pos2(x0 + bar_w, top_y)], Stroke::new(2.0, peak_color));
        curve_pts.push(pos2(x0 + bar_w * 0.5, top_y));
    }
    if curve_pts.len() >= 2 {
        ui.painter().add(egui::Shape::line(curve_pts, Stroke::new(1.5, color32(pal.text))));
    }

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.add_space(pad);
        for freq_lbl in ["20 Hz", "100 Hz", "500 Hz", "2 kHz", "8 kHz", "20 kHz"] {
            ui.label(egui::RichText::new(freq_lbl).font(mono_font(12.0)).color(color32(pal.muted_text)));
            ui.add_space((chart_w / 7.5).max(8.0));
        }
    });
}

fn find_synth_track(app: &SoundApp) -> Option<(TrackId, String, soundcraft_model::Insert)> {
    let s = app.engine.session();
    let selected = s.edit.selected_tracks.first().copied();
    let candidate = selected
        .and_then(|id| s.track(id))
        .filter(|t| t.instrument.is_some())
        .or_else(|| s.tracks.iter().find(|t| t.kind.is_midi() && t.instrument.is_some()));
    candidate.and_then(|t| t.instrument.as_ref().map(|ins| (t.id, t.name.clone(), ins.clone())))
}

fn render_synth_faceplate(app: &mut SoundApp, ui: &mut Ui, pal: &ThemePalette, embedded: bool) {
    if !embedded {
        draw_slice_header(ui, pal, BOOTH_TITLE, "Synth Faceplate");
    } else {
        draw_slice_header(ui, pal, BOOTH_TITLE, "Synth Faceplate");
    }

    let Some((tid, track_name, ins)) = find_synth_track(app) else {
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(egui::RichText::new(format!("{BOOTH_TITLE}: No instrument track loaded.")).font(sans_font(13.0)));
            if ui.button(egui::RichText::new("Add Synth Track").font(sans_font(12.0))).clicked() {
                let _ = app.run("track.new", json!({ "kind": "instrument", "count": 1 }));
                if let Some(new_tid) = app.engine.session().tracks.last().map(|t| t.id.0) {
                    let _ = app.run("mix.instrument", json!({ "track": new_tid, "plugin": "subtractive_synth" }));
                }
            }
        });
        return;
    };

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.label(egui::RichText::new(format!("{track_name} · {}", ins.plugin)).font(bold_font(13.0)));
    });
    ui.add_space(6.0);

    egui::ScrollArea::vertical().id_salt("synth_faceplate_scroll").show(ui, |ui| {
        render_synth_wave_row(app, ui, tid, &ins, "osc1_wave", "Osc 1 Wave");
        render_synth_wave_row(app, ui, tid, &ins, "osc2_wave", "Osc 2 Wave");
        render_synth_slider(app, ui, tid, &ins, ("osc_mix", "Osc Mix", 50.0, 0.0, 100.0, false));
        render_synth_slider(app, ui, tid, &ins, ("cutoff", "Filter Cutoff", 2000.0, 20.0, 20_000.0, true));
        render_synth_slider(app, ui, tid, &ins, ("resonance", "Resonance", 20.0, 0.0, 100.0, false));
        render_synth_slider(app, ui, tid, &ins, ("filter_env_amount", "Filter Env", 30.0, -100.0, 100.0, false));
        render_synth_slider(app, ui, tid, &ins, ("amp_attack", "Amp Attack (ms)", 5.0, 0.5, 5000.0, true));
        render_synth_slider(app, ui, tid, &ins, ("amp_decay", "Amp Decay (ms)", 200.0, 1.0, 5000.0, true));
        render_synth_slider(app, ui, tid, &ins, ("amp_sustain", "Amp Sustain (%)", 70.0, 0.0, 100.0, false));
        render_synth_slider(app, ui, tid, &ins, ("amp_release", "Amp Release (ms)", 300.0, 1.0, 10_000.0, true));
    });
}

fn render_synth_wave_row(
    app: &mut SoundApp,
    ui: &mut Ui,
    tid: TrackId,
    ins: &soundcraft_model::Insert,
    param_id: &str,
    label: &str,
) {
    let cur = ins.params.get(param_id).copied().unwrap_or(0.0).round().clamp(0.0, 3.0) as usize;
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.label(egui::RichText::new(label).font(sans_font(12.0)));
        for (idx, wave_name) in SYNTH_WAVES.iter().enumerate() {
            let selected = idx == cur;
            if ui.selectable_label(selected, egui::RichText::new(*wave_name).font(sans_font(12.0))).clicked() {
                let _ = app.run(
                    "mix.instrument_param",
                    json!({ "track": tid.0, "param": param_id, "value": idx as f32 }),
                );
            }
        }
    });
}

fn render_synth_slider(
    app: &mut SoundApp,
    ui: &mut Ui,
    tid: TrackId,
    ins: &soundcraft_model::Insert,
    spec: (&str, &str, f32, f32, f32, bool),
) {
    let (param_id, label, default_val, min_val, max_val, is_log) = spec;
    let current = ins.params.get(param_id).copied().unwrap_or(default_val);
    let mut edited = current;
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.label(egui::RichText::new(label).font(sans_font(12.0)));
        let resp = ui.add(egui::Slider::new(&mut edited, min_val..=max_val).logarithmic(is_log));
        if resp.changed() {
            let _ = app.engine.execute_merged(
                "mix.instrument_param",
                &json!({ "track": tid.0, "param": param_id, "value": edited }),
                &format!("synth_slice:{}:{param_id}", tid.0),
            );
        }
        if resp.drag_stopped() {
            app.engine.end_merge();
        }
    });
}

fn render_waveform_slice(app: &mut SoundApp, ui: &mut Ui, pal: &ThemePalette, embedded: bool) {
    if !embedded {
        draw_slice_header(ui, pal, BOOTH_TITLE, "Waveform");
    }
    let session = app.engine.session();
    let audio_clip = session
        .edit
        .selected_clips
        .iter()
        .filter_map(|cid| session.find_clip(*cid))
        .find(|(_, c)| matches!(c.content, ClipContent::Audio { .. }))
        .or_else(|| {
            session
                .tracks
                .iter()
                .flat_map(|t| t.clips().iter().map(move |c| (t.id, c)))
                .find(|(_, c)| matches!(c.content, ClipContent::Audio { .. }))
        });
    let Some((_, clip)) = audio_clip else {
        draw_empty_message(ui, pal, "No audio clip selected for Waveform view");
        return;
    };
    let ClipContent::Audio { source, .. } = &clip.content else {
        return;
    };
    let Some(audio) = session.pool.get(*source) else {
        draw_empty_message(ui, pal, "Audio clip source offline");
        return;
    };
    let pad = 12.0;
    let w = (ui.available_width() - pad * 2.0).max(120.0);
    let h = (ui.available_height() - pad * 2.0 - 24.0).max(80.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let rect = rect.translate(vec2(pad, pad));
    ui.painter().rect(rect, CornerRadius::same(6), color32(pal.surface), Stroke::new(1.0, color32(pal.border)), StrokeKind::Inside);

    let canvas = soundcraft_ui_egui::waveform::Canvas {
        painter: ui.painter(),
        s: session,
        tl: rect,
    };
    let channels = audio.peaks.len().max(1);
    soundcraft_ui_egui::waveform::draw(canvas, clip, audio, channels, rect.shrink(6.0), color32(pal.accent));
    ui.painter().text(
        pos2(rect.min.x + 10.0, rect.min.y + 8.0),
        Align2::LEFT_TOP,
        &clip.name,
        bold_font(12.0),
        color32(pal.text),
    );
}

fn draw_empty_message(ui: &mut Ui, pal: &ThemePalette, msg: &str) {
    let rect = ui.available_rect_before_wrap();
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        msg,
        sans_font(13.0),
        Color32::from_rgb(pal.muted_text[0], pal.muted_text[1], pal.muted_text[2]),
    );
}
